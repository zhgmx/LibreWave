use crate::BlockMeters;
use std::cell::UnsafeCell;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

const EMPTY: u8 = 0;
const WRITING: u8 = 1;
const FULL: u8 = 2;

#[derive(Debug)]
pub struct MeterPublisher {
    slots: Arc<[MeterSlot]>,
    next: usize,
}

impl MeterPublisher {
    #[must_use]
    pub fn channel() -> (Self, MeterReader) {
        Self::window(NonZeroUsize::MIN)
    }

    #[must_use]
    pub fn window(blocks: NonZeroUsize) -> (Self, MeterReader) {
        let slots: Arc<[MeterSlot]> = (0..blocks.get())
            .map(|_| MeterSlot { state: AtomicU8::new(EMPTY), value: UnsafeCell::new(None) })
            .collect();
        (Self { slots: Arc::clone(&slots), next: 0 }, MeterReader { slots, next: 0 })
    }

    #[must_use]
    pub fn try_publish(&mut self, meters: BlockMeters) -> bool {
        let slot = &self.slots[self.next];
        if slot
            .state
            .compare_exchange(EMPTY, WRITING, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return false;
        }

        // SAFETY: the successful EMPTY-to-WRITING transition gives this sole
        // producer exclusive access. The consumer reads only after FULL is
        // published with Release ordering.
        unsafe { *slot.value.get() = Some(meters) };
        slot.state.store(FULL, Ordering::Release);
        self.next = (self.next + 1) % self.slots.len();
        true
    }
}

#[derive(Debug)]
pub struct MeterReader {
    slots: Arc<[MeterSlot]>,
    next: usize,
}

impl MeterReader {
    pub fn try_take(&mut self) -> Option<BlockMeters> {
        let mut first = self.take_block()?;
        for _ in 1..self.slots.len() {
            let Some(block) = self.take_block() else { break };
            first.include(&block);
        }
        Some(first)
    }

    fn take_block(&mut self) -> Option<BlockMeters> {
        let slot = &self.slots[self.next];
        if slot.state.load(Ordering::Acquire) != FULL {
            return None;
        }

        // SAFETY: the Acquire load observes the producer's complete write.
        // The producer cannot write again until this sole consumer publishes
        // EMPTY after taking the Copy value.
        let meters = unsafe { (*slot.value.get()).take() };
        slot.state.store(EMPTY, Ordering::Release);
        self.next = (self.next + 1) % self.slots.len();
        meters
    }
}

#[derive(Debug)]
struct MeterSlot {
    state: AtomicU8,
    value: UnsafeCell<Option<BlockMeters>>,
}

// SAFETY: the SPSC state machine gives the producer and consumer exclusive
// access to value in WRITING and FULL states respectively.
unsafe impl Sync for MeterSlot {}
