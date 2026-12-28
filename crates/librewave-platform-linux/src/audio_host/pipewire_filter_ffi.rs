use pipewire as pw;
use std::cell::UnsafeCell;
use std::ffi::{CString, c_char, c_int, c_void};
use std::num::NonZeroU32;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::ptr::NonNull;
use std::slice;
use std::sync::Arc;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};

const PORT_COUNT: usize = 28;
const _: () = assert!(PORT_COUNT == MAX_SOFTWARE_INPUTS * 2 + 6);
pub(super) const MAX_SOFTWARE_INPUTS: usize = librewave_core::MAX_MIXER_SOURCES - 1;
const FAULT_CAPACITY: usize = 16;
const FILTER_STATE_OTHER: i32 = 0;
pub(super) const FILTER_STATE_PAUSED: i32 = 1;
pub(super) const FILTER_STATE_STREAMING: i32 = 2;
const FILTER_STATE_ERROR: i32 = 3;

#[repr(C)]
struct NativeFilter {
    _private: [u8; 0],
}

#[cfg(test)]
#[repr(C)]
struct NativeTestPeer {
    _private: [u8; 0],
}

type NativeProcessCallback =
    unsafe extern "C" fn(*mut c_void, u32, u32, u32, u64, u64, u32, *mut *mut f32, u32) -> c_int;
type NativeStateCallback = unsafe extern "C" fn(*mut c_void, c_int, c_int);
#[cfg(test)]
type NativeTestProcessCallback =
    unsafe extern "C" fn(*mut c_void, u32, u32, u32, u64, u32, *mut *mut f32, u32);

unsafe extern "C" {
    fn lw_pw_filter_new(
        core: *mut c_void,
        name: *const c_char,
        properties: *mut c_void,
        port_count: u32,
        process: NativeProcessCallback,
        state_changed: NativeStateCallback,
        data: *mut c_void,
    ) -> *mut NativeFilter;
    fn lw_pw_filter_add_port(
        filter: *mut NativeFilter,
        index: u32,
        output: bool,
        properties: *mut c_void,
    ) -> c_int;
    fn lw_pw_filter_connect_inactive_rt(filter: *mut NativeFilter) -> c_int;
    fn lw_pw_filter_node_id(filter: *const NativeFilter) -> u32;
    fn lw_pw_filter_set_active(filter: *mut NativeFilter, active: bool) -> c_int;
    fn lw_pw_filter_disconnect(filter: *mut NativeFilter) -> c_int;
    fn lw_pw_filter_destroy(filter: *mut NativeFilter);
    #[cfg(test)]
    fn lw_pw_filter_semantic_paused() -> c_int;
    #[cfg(test)]
    fn lw_pw_filter_semantic_streaming() -> c_int;
    #[cfg(test)]
    fn lw_pw_filter_semantic_error() -> c_int;
    #[cfg(test)]
    fn lw_pw_test_peer_new(
        core: *mut c_void,
        name: *const c_char,
        properties: *mut c_void,
        port_count: u32,
        process: NativeTestProcessCallback,
        data: *mut c_void,
    ) -> *mut NativeTestPeer;
    #[cfg(test)]
    fn lw_pw_test_peer_add_port(
        peer: *mut NativeTestPeer,
        index: u32,
        output: bool,
        properties: *mut c_void,
    ) -> c_int;
    #[cfg(test)]
    fn lw_pw_test_peer_connect_inactive_rt(peer: *mut NativeTestPeer) -> c_int;
    #[cfg(test)]
    fn lw_pw_test_peer_node_id(peer: *const NativeTestPeer) -> u32;
    #[cfg(test)]
    fn lw_pw_test_peer_set_active(peer: *mut NativeTestPeer, active: bool) -> c_int;
    #[cfg(test)]
    fn lw_pw_test_peer_destroy(peer: *mut NativeTestPeer);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(super) enum ProcessFault {
    MissingBuffer = 1,
    InvalidQuantum = 2,
    RateChanged = 3,
    DriverChanged = 4,
    PositionDiscontinuity = 5,
    AliasedBuffer = 6,
    MisalignedBuffer = 7,
    Processor = 8,
    Panic = 9,
    Pause = 10,
    SystemPriming = 12,
    SystemDrain = 13,
    SystemLatency = 14,
    BufferExtentOverflow = 15,
    FilterError = 16,
    UnexpectedFilterState = 17,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct FaultRecord {
    pub(super) fault: ProcessFault,
    pub(super) driver_id: u32,
    pub(super) position: u64,
    pub(super) expected_position: u64,
    pub(super) quantum: u32,
    pub(super) missing_mask: u32,
}

struct FaultSlot {
    fault: AtomicU8,
    driver_id: AtomicU32,
    position: AtomicU64,
    expected_position: AtomicU64,
    quantum: AtomicU32,
    missing_mask: AtomicU32,
}

impl FaultSlot {
    fn new() -> Self {
        Self {
            fault: AtomicU8::new(0),
            driver_id: AtomicU32::new(0),
            position: AtomicU64::new(0),
            expected_position: AtomicU64::new(0),
            quantum: AtomicU32::new(0),
            missing_mask: AtomicU32::new(0),
        }
    }

    fn store(&self, record: FaultRecord) {
        self.driver_id.store(record.driver_id, Ordering::Relaxed);
        self.position.store(record.position, Ordering::Relaxed);
        self.expected_position.store(record.expected_position, Ordering::Relaxed);
        self.quantum.store(record.quantum, Ordering::Relaxed);
        self.missing_mask.store(record.missing_mask, Ordering::Relaxed);
        self.fault.store(record.fault as u8, Ordering::Release);
    }

    fn load(&self) -> Option<FaultRecord> {
        let fault = match self.fault.load(Ordering::Acquire) {
            1 => ProcessFault::MissingBuffer,
            2 => ProcessFault::InvalidQuantum,
            3 => ProcessFault::RateChanged,
            4 => ProcessFault::DriverChanged,
            5 => ProcessFault::PositionDiscontinuity,
            6 => ProcessFault::AliasedBuffer,
            7 => ProcessFault::MisalignedBuffer,
            8 => ProcessFault::Processor,
            9 => ProcessFault::Panic,
            10 => ProcessFault::Pause,
            12 => ProcessFault::SystemPriming,
            13 => ProcessFault::SystemDrain,
            14 => ProcessFault::SystemLatency,
            15 => ProcessFault::BufferExtentOverflow,
            16 => ProcessFault::FilterError,
            17 => ProcessFault::UnexpectedFilterState,
            _ => return None,
        };
        Some(FaultRecord {
            fault,
            driver_id: self.driver_id.load(Ordering::Relaxed),
            position: self.position.load(Ordering::Relaxed),
            expected_position: self.expected_position.load(Ordering::Relaxed),
            quantum: self.quantum.load(Ordering::Relaxed),
            missing_mask: self.missing_mask.load(Ordering::Relaxed),
        })
    }
}

struct FaultRecords {
    next: AtomicUsize,
    dropped: AtomicU64,
    slots: [FaultSlot; FAULT_CAPACITY],
}

impl FaultRecords {
    fn new() -> Self {
        Self {
            next: AtomicUsize::new(0),
            dropped: AtomicU64::new(0),
            slots: std::array::from_fn(|_| FaultSlot::new()),
        }
    }

    fn push(&self, record: FaultRecord) {
        let index = self.next.fetch_add(1, Ordering::Relaxed);
        if let Some(slot) = self.slots.get(index) {
            slot.store(record);
        } else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn snapshot(&self) -> ([Option<FaultRecord>; FAULT_CAPACITY], u64) {
        (
            std::array::from_fn(|index| self.slots[index].load()),
            self.dropped.load(Ordering::Relaxed),
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SystemCycleState {
    Idle,
    Priming,
    Active,
    Draining,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ProcessTiming {
    pub(super) driver_id: u32,
    pub(super) rate: u32,
    pub(super) position: u64,
    pub(super) monotonic_nsec: u64,
    pub(super) quantum: u32,
}

#[derive(Clone, Copy)]
pub(super) struct StereoInput<'a> {
    pub(super) left: &'a [f32],
    pub(super) right: &'a [f32],
}

pub(super) struct StereoOutput<'a> {
    pub(super) left: &'a mut [f32],
    pub(super) right: &'a mut [f32],
}

#[derive(Clone, Copy)]
pub(super) struct SoftwareBlock<'a> {
    pub(super) source: librewave_core::SourceId,
    pub(super) state: SystemCycleState,
    pub(super) signal: StereoInput<'a>,
}

pub(super) struct ProcessBlock<'a> {
    pub(super) additional: &'a [SoftwareBlock<'a>],
    pub(super) timing: ProcessTiming,
    pub(super) system_state: SystemCycleState,
    pub(super) system: StereoInput<'a>,
    pub(super) microphone: StereoOutput<'a>,
    pub(super) monitor: StereoOutput<'a>,
    pub(super) stream: StereoOutput<'a>,
}

pub(super) trait GraphProcessor: Send + 'static {
    fn can_bridge_gap(&self, _next: ProcessTiming) -> bool {
        false
    }

    fn process(&mut self, block: ProcessBlock<'_>) -> Result<(), ProcessFault>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Cycle {
    Advance,
    Duplicate,
}

#[derive(Clone, Copy)]
struct CycleValidator {
    expected_driver: u32,
    expected_quantum: NonZeroU32,
    previous: Option<ProcessTiming>,
}

impl CycleValidator {
    fn validate(
        &mut self,
        timing: ProcessTiming,
        processor: &impl GraphProcessor,
    ) -> Result<Cycle, (ProcessFault, u64)> {
        if timing.driver_id != self.expected_driver {
            return Err((ProcessFault::DriverChanged, self.expected_driver.into()));
        }
        if timing.rate != 48_000 {
            return Err((ProcessFault::RateChanged, 48_000));
        }
        if timing.quantum != self.expected_quantum.get() {
            return Err((ProcessFault::InvalidQuantum, self.expected_quantum.get().into()));
        }
        if let Some(previous) = self.previous {
            let quantum = u64::from(timing.quantum);
            let expected = previous
                .position
                .checked_add(quantum)
                .ok_or((ProcessFault::PositionDiscontinuity, previous.position))?;
            if timing.position != expected {
                if timing == previous {
                    return Ok(Cycle::Duplicate);
                }
                if timing.position < expected || !processor.can_bridge_gap(timing) {
                    return Err((ProcessFault::PositionDiscontinuity, expected));
                }
            }
        }
        self.previous = Some(timing);
        Ok(Cycle::Advance)
    }
}

const LEFT_LINK: u64 = 0b01;
const RIGHT_LINK: u64 = 0b10;
const STEREO_LINKS: u64 = LEFT_LINK | RIGHT_LINK;

pub(super) fn publish_input_channels(word: &AtomicU64, [left, right]: [bool; 2]) {
    let previous = word.load(Ordering::Relaxed);
    let channels = u64::from(left) | (u64::from(right) << 1);
    if previous & STEREO_LINKS != channels {
        let generation = (previous >> 2) + 1;
        word.store((generation << 2) | channels, Ordering::Release);
    }
}

impl<'a> StereoInput<'a> {
    fn linked(self, word: u64, silence: &'a [f32]) -> Self {
        Self {
            left: if word & LEFT_LINK != 0 { self.left } else { silence },
            right: if word & RIGHT_LINK != 0 { self.right } else { silence },
        }
    }
}

#[derive(Clone, Copy)]
struct SystemTracker {
    observed_word: u64,
    state: SystemCycleState,
}

impl SystemTracker {
    fn advance(&mut self, link_word: u64) -> SystemCycleState {
        if link_word != self.observed_word {
            let was_present = self.observed_word & STEREO_LINKS != 0;
            let is_present = link_word & STEREO_LINKS != 0;
            self.observed_word = link_word;
            self.state = match (was_present, is_present) {
                (false, true) => SystemCycleState::Priming,
                (true, false) => SystemCycleState::Draining,
                (_, true) => SystemCycleState::Active,
                (_, false) => SystemCycleState::Idle,
            };
        }
        let current = self.state;
        self.state = match current {
            SystemCycleState::Priming => SystemCycleState::Active,
            SystemCycleState::Draining => SystemCycleState::Idle,
            other => other,
        };
        current
    }
}

struct RealtimeState<P> {
    processor: P,
    validator: CycleValidator,
    input_trackers: [SystemTracker; MAX_SOFTWARE_INPUTS],
    silent_inputs: Box<[f32]>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BufferRangeError {
    Null,
    Misaligned,
    ExtentOverflow,
    Overlap,
}

fn buffer_range_fault(error: BufferRangeError) -> ProcessFault {
    match error {
        BufferRangeError::Null => ProcessFault::MissingBuffer,
        BufferRangeError::Misaligned => ProcessFault::MisalignedBuffer,
        BufferRangeError::ExtentOverflow => ProcessFault::BufferExtentOverflow,
        BufferRangeError::Overlap => ProcessFault::AliasedBuffer,
    }
}

fn validate_buffer_ranges(pointers: &[*mut f32], frames: usize) -> Result<(), BufferRangeError> {
    if pointers.len() > PORT_COUNT {
        return Err(BufferRangeError::ExtentOverflow);
    }
    let extent = frames
        .checked_mul(size_of::<f32>())
        .filter(|extent| isize::try_from(*extent).is_ok())
        .ok_or(BufferRangeError::ExtentOverflow)?;
    let mut starts = [0_usize; PORT_COUNT];
    let mut ends = [0_usize; PORT_COUNT];
    for (index, pointer) in pointers.iter().copied().enumerate() {
        if pointer.is_null() {
            return Err(BufferRangeError::Null);
        }
        let start = pointer as usize;
        if !start.is_multiple_of(align_of::<f32>()) {
            return Err(BufferRangeError::Misaligned);
        }
        starts[index] = start;
        ends[index] = start.checked_add(extent).ok_or(BufferRangeError::ExtentOverflow)?;
    }
    for left in 0..pointers.len() {
        for right in (left + 1)..pointers.len() {
            if starts[left] < ends[right] && starts[right] < ends[left] {
                return Err(BufferRangeError::Overlap);
            }
        }
    }
    Ok(())
}

struct CallbackState<P> {
    realtime: UnsafeCell<RealtimeState<P>>,
    faults: FaultRecords,
    link_words: Arc<[AtomicU64; MAX_SOFTWARE_INPUTS]>,
    source_ids: Vec<librewave_core::SourceId>,
    active_inputs: Arc<InputActivation>,
    parked: AtomicBool,
    failed: AtomicBool,
    callbacks_in_flight: AtomicU32,
    process_cycles: AtomicU64,
    startup_incomplete_cycles: AtomicU64,
    startup_missing_mask: AtomicU32,
    startup_quantum: AtomicU32,
    startup_driver: AtomicU32,
    filter_state: AtomicI32,
    has_streamed: AtomicBool,
    stopping: AtomicBool,
}

impl<P> CallbackState<P> {
    fn record(&self, record: FaultRecord) {
        self.faults.push(record);
        self.failed.store(true, Ordering::Release);
    }
}

pub(super) struct InputActivation {
    pub(super) requested: AtomicU64,
    pub(super) applied: AtomicU64,
}

impl InputActivation {
    pub(super) fn new(mask: u32) -> Self {
        Self { requested: AtomicU64::new(u64::from(mask) | 1), applied: AtomicU64::new(0) }
    }
}

pub(super) struct SoftwareLayout {
    pub(super) sources: Vec<librewave_core::SourceId>,
    pub(super) links: Arc<[AtomicU64; MAX_SOFTWARE_INPUTS]>,
    pub(super) active: Arc<InputActivation>,
}

pub(super) struct FilterDiagnostics {
    pub(super) process_cycles: u64,
    pub(super) system_link_word: u64,
    pub(super) startup_incomplete_cycles: u64,
    pub(super) startup_missing_mask: u32,
    pub(super) startup_quantum: u32,
    pub(super) startup_driver: u32,
    pub(super) filter_state: i32,
    pub(super) failed: bool,
    pub(super) faults: [Option<FaultRecord>; FAULT_CAPACITY],
    pub(super) dropped_faults: u64,
}

pub(super) struct FilterHandle<P: GraphProcessor> {
    native: Option<NonNull<NativeFilter>>,
    callbacks: Pin<Box<CallbackState<P>>>,
    disconnected: bool,
    added_mask: u32,
}

impl<P: GraphProcessor> FilterHandle<P> {
    pub(super) fn new(
        core: &pw::core::Core,
        name: &str,
        properties: pw::properties::PropertiesBox,
        expected_driver: u32,
        expected_quantum: NonZeroU32,
        processor: P,
        software: SoftwareLayout,
    ) -> Result<Self, String> {
        let SoftwareLayout { sources: source_ids, links: link_words, active: active_inputs } =
            software;
        if source_ids.is_empty()
            || source_ids.len() > MAX_SOFTWARE_INPUTS
            || source_ids[0] != librewave_core::SYSTEM_SOURCE_ID
        {
            return Err("invalid software input layout".to_owned());
        }
        let port_count = u32::try_from(source_ids.len() * 2 + 6)
            .map_err(|_| "filter port count overflow".to_owned())?;
        let silence_samples = source_ids
            .len()
            .checked_mul(2)
            .and_then(|ports| ports.checked_mul(expected_quantum.get() as usize))
            .ok_or_else(|| "reserved input capacity overflow".to_owned())?;
        let callbacks = Box::pin(CallbackState {
            realtime: UnsafeCell::new(RealtimeState {
                processor,
                silent_inputs: vec![0.0; silence_samples].into_boxed_slice(),
                validator: CycleValidator { expected_driver, expected_quantum, previous: None },
                input_trackers: [SystemTracker { observed_word: 0, state: SystemCycleState::Idle };
                    MAX_SOFTWARE_INPUTS],
            }),
            faults: FaultRecords::new(),
            link_words,
            active_inputs,
            source_ids,
            parked: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            callbacks_in_flight: AtomicU32::new(0),
            process_cycles: AtomicU64::new(0),
            startup_incomplete_cycles: AtomicU64::new(0),
            startup_missing_mask: AtomicU32::new(0),
            startup_quantum: AtomicU32::new(0),
            startup_driver: AtomicU32::new(0),
            filter_state: AtomicI32::new(0),
            has_streamed: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
        });
        let name = CString::new(name).map_err(|_| "filter name contains a NUL byte".to_owned())?;
        let data = std::ptr::from_ref(&*callbacks).cast_mut().cast::<c_void>();
        // SAFETY: core and callbacks outlive the native filter. The shim consumes
        // properties on every return path and retains data only until destroy.
        let native = unsafe {
            lw_pw_filter_new(
                core.as_raw_ptr().cast(),
                name.as_ptr(),
                properties.into_raw().cast(),
                port_count,
                process_callback::<P>,
                state_callback::<P>,
                data,
            )
        };
        let native = NonNull::new(native).ok_or_else(last_os_error)?;
        Ok(Self { native: Some(native), callbacks, disconnected: false, added_mask: 0 })
    }

    pub(super) fn add_port(
        &mut self,
        index: usize,
        output: bool,
        properties: pw::properties::PropertiesBox,
    ) -> Result<(), String> {
        let native = self.native.ok_or_else(|| "filter is destroyed".to_owned())?;
        if index >= self.callbacks.source_ids.len() * 2 + 6 {
            return Err("filter port index is out of range".to_owned());
        }
        let bit = 1_u32 << index;
        if self.added_mask & bit != 0 {
            return Err("filter port index is already present".to_owned());
        }
        let index = u32::try_from(index).map_err(|_| "filter port index overflow".to_owned())?;
        // SAFETY: native is owned by self. The shim consumes properties.
        let result = unsafe {
            lw_pw_filter_add_port(native.as_ptr(), index, output, properties.into_raw().cast())
        };
        result_code(result, "add filter port")?;
        self.added_mask |= bit;
        Ok(())
    }

    pub(super) fn connect_inactive(&mut self) -> Result<(), String> {
        let native = self.native.ok_or_else(|| "filter is destroyed".to_owned())?;
        if self.added_mask != (1_u32 << (self.callbacks.source_ids.len() * 2 + 6)) - 1 {
            return Err("filter does not own its complete port layout".to_owned());
        }
        // SAFETY: native is owned by self and every declared port was added.
        result_code(unsafe { lw_pw_filter_connect_inactive_rt(native.as_ptr()) }, "connect filter")
    }

    pub(super) fn node_id(&self) -> Option<u32> {
        self.native.map(|native| {
            // SAFETY: native remains valid while present in self.
            unsafe { lw_pw_filter_node_id(native.as_ptr()) }
        })
    }

    pub(super) fn set_active(&mut self, active: bool) -> Result<(), String> {
        let native = self.native.ok_or_else(|| "filter is destroyed".to_owned())?;
        if !active {
            self.callbacks.stopping.store(true, Ordering::Release);
        }
        // SAFETY: native is owned by self. Calls occur on the graph control thread.
        result_code(
            unsafe { lw_pw_filter_set_active(native.as_ptr(), active) },
            if active { "activate filter" } else { "deactivate filter" },
        )
    }

    pub(super) fn park(&self) -> bool {
        self.callbacks.parked.store(true, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while self.callbacks_in_flight() != 0 {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::yield_now();
        }
        true
    }

    pub(super) fn resume(&mut self, processor: P) -> Result<(), String> {
        let callbacks = &self.callbacks;
        if !callbacks.parked.load(Ordering::SeqCst)
            || callbacks.filter_state.load(Ordering::Acquire) != FILTER_STATE_STREAMING
            || !self.park()
        {
            return Err("filter is not parked and streaming".into());
        }
        // SAFETY: park and the in-flight check are sequentially consistent with
        // callback entry. All prior users have left, and parked callbacks only
        // access the native buffers. State events run on this control thread.
        let realtime = unsafe { &mut *callbacks.realtime.get() };
        realtime.processor = processor;
        realtime.validator.previous = None;
        for slot in &callbacks.faults.slots {
            slot.fault.store(0, Ordering::Relaxed);
        }
        callbacks.faults.next.store(0, Ordering::Relaxed);
        callbacks.faults.dropped.store(0, Ordering::Relaxed);
        callbacks.process_cycles.store(0, Ordering::Relaxed);
        callbacks.startup_incomplete_cycles.store(0, Ordering::Relaxed);
        callbacks.failed.store(false, Ordering::Release);
        callbacks.parked.store(false, Ordering::SeqCst);
        Ok(())
    }

    pub(super) fn diagnostics(&self) -> FilterDiagnostics {
        let (faults, dropped_faults) = self.callbacks.faults.snapshot();
        FilterDiagnostics {
            process_cycles: self.callbacks.process_cycles.load(Ordering::Relaxed),
            system_link_word: self.callbacks.link_words[0].load(Ordering::Acquire),
            startup_incomplete_cycles: self
                .callbacks
                .startup_incomplete_cycles
                .load(Ordering::Relaxed),
            startup_missing_mask: self.callbacks.startup_missing_mask.load(Ordering::Relaxed),
            startup_quantum: self.callbacks.startup_quantum.load(Ordering::Relaxed),
            startup_driver: self.callbacks.startup_driver.load(Ordering::Relaxed),
            filter_state: self.callbacks.filter_state.load(Ordering::Acquire),
            failed: self.callbacks.failed.load(Ordering::Acquire),
            faults,
            dropped_faults,
        }
    }

    #[cfg(test)]
    pub(super) fn callback_counter(&self) -> &AtomicU32 {
        &self.callbacks.callbacks_in_flight
    }

    pub(super) fn callbacks_in_flight(&self) -> u32 {
        self.callbacks.callbacks_in_flight.load(Ordering::SeqCst)
    }

    pub(super) fn disconnect(&mut self) -> Result<(), String> {
        if self.disconnected {
            return Ok(());
        }
        let native = self.native.ok_or_else(|| "filter is destroyed".to_owned())?;
        // SAFETY: native is owned by self. PipeWire disconnects the data-loop
        // node before this control-thread call returns.
        result_code(unsafe { lw_pw_filter_disconnect(native.as_ptr()) }, "disconnect filter")?;
        self.disconnected = true;
        Ok(())
    }

    pub(super) fn destroy(&mut self) -> Result<(), String> {
        let disconnect = self.disconnect();
        let Some(native) = self.native.take() else {
            return disconnect;
        };
        // SAFETY: native is consumed exactly once and no callback may use data
        // after the listener is removed and filter destruction completes.
        unsafe { lw_pw_filter_destroy(native.as_ptr()) };
        disconnect
    }
}

impl<P: GraphProcessor> Drop for FilterHandle<P> {
    fn drop(&mut self) {
        if let Some(native) = self.native.take() {
            // SAFETY: callbacks still point at the pinned state retained in
            // self. Native destruction quiesces them before self is released.
            let _ = unsafe { lw_pw_filter_disconnect(native.as_ptr()) };
            // SAFETY: take transferred sole ownership and the callback state is still pinned.
            unsafe { lw_pw_filter_destroy(native.as_ptr()) };
        }
    }
}

unsafe extern "C" fn state_callback<P: GraphProcessor>(
    data: *mut c_void,
    old: c_int,
    state: c_int,
) {
    // SAFETY: the native bridge retains the pinned CallbackState pointer only
    // between FilterHandle construction and native destruction.
    let callbacks = unsafe { &*data.cast::<CallbackState<P>>() };
    callbacks.filter_state.store(state, Ordering::Release);
    if state == FILTER_STATE_STREAMING {
        callbacks.has_streamed.store(true, Ordering::Release);
        return;
    }
    let has_streamed = callbacks.has_streamed.load(Ordering::Acquire);
    let stopping = callbacks.stopping.load(Ordering::Acquire);
    if let Some(fault) = filter_state_fault(old, state, has_streamed, stopping) {
        callbacks.record(FaultRecord {
            fault,
            driver_id: 0,
            position: 0,
            expected_position: 0,
            quantum: 0,
            missing_mask: 0,
        });
    }
}

fn filter_state_fault(
    old: i32,
    state: i32,
    has_streamed: bool,
    stopping: bool,
) -> Option<ProcessFault> {
    if stopping {
        return None;
    }
    if state == FILTER_STATE_ERROR {
        return Some(ProcessFault::FilterError);
    }
    if has_streamed && old == FILTER_STATE_STREAMING && state != FILTER_STATE_STREAMING {
        return Some(if state == FILTER_STATE_PAUSED {
            ProcessFault::Pause
        } else {
            ProcessFault::UnexpectedFilterState
        });
    }
    None
}

// SAFETY: every non-null port must cover the native quantum.
unsafe fn silence_cycle(
    ports: &[*mut f32],
    outputs: usize,
    frames: usize,
) -> Result<(), BufferRangeError> {
    let mut mapped = [std::ptr::null_mut(); PORT_COUNT];
    let mut count = 0;
    for p in ports.iter().copied().filter(|p| !p.is_null()) {
        mapped[count] = p;
        count += 1;
    }
    validate_buffer_ranges(&mapped[..count], frames)?;
    for p in ports[outputs..].iter().copied().filter(|p| !p.is_null()) {
        // SAFETY: each mapped output spans the native quantum and is disjoint.
        unsafe { slice::from_raw_parts_mut(p, frames) }.fill(0.0);
    }
    Ok(())
}

unsafe extern "C" fn process_callback<P: GraphProcessor>(
    data: *mut c_void,
    driver_id: u32,
    rate_num: u32,
    rate_denom: u32,
    position: u64,
    monotonic_nsec: u64,
    quantum: u32,
    buffers: *mut *mut f32,
    missing_mask: u32,
) -> c_int {
    // SAFETY: the bridge provides its pinned CallbackState for the complete
    // native filter lifetime.
    let callbacks = unsafe { &*data.cast::<CallbackState<P>>() };
    callbacks.callbacks_in_flight.fetch_add(1, Ordering::SeqCst);
    let muted = callbacks.parked.load(Ordering::SeqCst) || callbacks.failed.load(Ordering::Acquire);
    let faulted = !muted
        && catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: PipeWire invokes one process callback at a time for this
            // filter. No control-thread code accesses realtime while active.
            let realtime = unsafe { &mut *callbacks.realtime.get() };
            process_cycle(
                callbacks,
                realtime,
                driver_id,
                rate_num,
                rate_denom,
                position,
                monotonic_nsec,
                quantum,
                buffers,
                missing_mask,
            )
        }))
        .unwrap_or_else(|_| {
            callbacks.record(FaultRecord {
                fault: ProcessFault::Panic,
                driver_id,
                position,
                expected_position: 0,
                quantum,
                missing_mask,
            });
            true
        });
    let silence_failed = (muted || faulted) && {
        let outputs = callbacks.source_ids.len() * 2;
        if buffers.is_null() || quantum == 0 {
            true
        } else {
            // SAFETY: the shim maps all ports with the same native quantum for this callback.
            unsafe {
                silence_cycle(
                    slice::from_raw_parts(buffers, outputs + 6),
                    outputs,
                    quantum as usize,
                )
                .is_err()
            }
        }
    };
    callbacks.callbacks_in_flight.fetch_sub(1, Ordering::Release);
    c_int::from(faulted || silence_failed)
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "keep the validated buffer lifetimes in one graph boundary"
)]
fn process_cycle<P: GraphProcessor>(
    callbacks: &CallbackState<P>,
    realtime: &mut RealtimeState<P>,
    driver_id: u32,
    rate_num: u32,
    rate_denom: u32,
    position: u64,
    monotonic_nsec: u64,
    quantum: u32,
    buffers: *mut *mut f32,
    missing_mask: u32,
) -> bool {
    let timing = ProcessTiming {
        driver_id,
        rate: if rate_num == 1 { rate_denom } else { 0 },
        position,
        monotonic_nsec,
        quantum,
    };
    let fail = |fault, expected_position| {
        callbacks.record(FaultRecord {
            fault,
            driver_id,
            position,
            expected_position,
            quantum,
            missing_mask,
        });
        true
    };
    let input_count = callbacks.source_ids.len();
    let output_start = input_count * 2;
    let port_count = output_start + 6;
    if buffers.is_null() {
        return fail(ProcessFault::MissingBuffer, 0);
    }
    let activation = callbacks.active_inputs.requested.load(Ordering::Acquire);
    let applied = callbacks.active_inputs.applied.load(Ordering::Relaxed);
    let starting = activation & !applied;
    let awaiting_buffers = applied != 0
        && activation != applied
        && (1..input_count)
            .any(|input| starting & (1 << input) != 0 && missing_mask & (0b11 << (input * 2)) != 0);
    let active = if awaiting_buffers { activation & applied } else { activation } | 1;
    let mut mapped = [std::ptr::null_mut(); PORT_COUNT];
    // SAFETY: construction gives the C shim and callback the same bounded
    // port count. The caller retains this pointer array for the callback.
    mapped[..port_count].copy_from_slice(unsafe { slice::from_raw_parts(buffers, port_count) });
    let mut effective_missing = missing_mask;
    let capacity = realtime.validator.expected_quantum.get() as usize;
    if quantum as usize > capacity {
        return fail(ProcessFault::InvalidQuantum, 0);
    }
    for input in 1..input_count {
        if active & (1 << input) == 0 {
            for channel in 0..2 {
                let port = input * 2 + channel;
                mapped[port] = realtime.silent_inputs[port * capacity..].as_ptr().cast_mut();
                effective_missing &= !(1 << port);
            }
        }
    }
    let buffers = mapped.as_mut_ptr();
    let missing_mask = effective_missing;
    if missing_mask != 0 && callbacks.process_cycles.load(Ordering::Relaxed) == 0 {
        callbacks.startup_missing_mask.store(missing_mask, Ordering::Relaxed);
        callbacks.startup_quantum.store(quantum, Ordering::Relaxed);
        callbacks.startup_driver.store(driver_id, Ordering::Relaxed);
        callbacks.startup_incomplete_cycles.fetch_add(1, Ordering::Relaxed);
        if buffers.is_null() {
            return fail(ProcessFault::MissingBuffer, 0);
        }
        if quantum == 0 {
            return fail(ProcessFault::InvalidQuantum, 0);
        }
        // SAFETY: construction gives the shim and callback the same bounded port count.
        let pointers = unsafe { slice::from_raw_parts(buffers, port_count) };
        // SAFETY: each mapped port is valid for the checked native quantum.
        if let Err(error) = unsafe { silence_cycle(pointers, output_start, quantum as usize) } {
            return fail(buffer_range_fault(error), 0);
        }
        return false;
    }
    if missing_mask != 0 || buffers.is_null() {
        return fail(ProcessFault::MissingBuffer, 0);
    }
    if quantum == 0 {
        return fail(ProcessFault::InvalidQuantum, 0);
    }
    let cycle = match realtime.validator.validate(timing, &realtime.processor) {
        Ok(cycle) => cycle,
        Err((fault, expected)) => return fail(fault, expected),
    };
    // SAFETY: construction fixes the same bounded port count in the shim and callback.
    let pointers = unsafe { slice::from_raw_parts(buffers, port_count) };
    if let Err(error) = validate_buffer_ranges(pointers, quantum as usize) {
        return fail(buffer_range_fault(error), 0);
    }
    let frames = quantum as usize;
    // SAFETY: pointer validity, alignment, checked byte extents, and pairwise
    // range non-overlap were checked above. PipeWire guarantees `quantum`
    // mapped F32 samples.
    let system_left = unsafe { slice::from_raw_parts(pointers[0], frames) };
    // SAFETY: same checked-range invariant as system_left.
    let system_right = unsafe { slice::from_raw_parts(pointers[1], frames) };
    let system = StereoInput { left: system_left, right: system_right };

    // SAFETY: all six output ranges are non-null, aligned, fully mapped, and
    // non-overlapping with every input and output range.
    let microphone_left = unsafe { slice::from_raw_parts_mut(pointers[output_start], frames) };
    // SAFETY: this range was validated as non-overlapping above.
    let microphone_right = unsafe { slice::from_raw_parts_mut(pointers[output_start + 1], frames) };
    // SAFETY: this range was validated as non-overlapping above.
    let monitor_left = unsafe { slice::from_raw_parts_mut(pointers[output_start + 2], frames) };
    // SAFETY: this range was validated as non-overlapping above.
    let monitor_right = unsafe { slice::from_raw_parts_mut(pointers[output_start + 3], frames) };
    // SAFETY: this range was validated as non-overlapping above.
    let stream_left = unsafe { slice::from_raw_parts_mut(pointers[output_start + 4], frames) };
    // SAFETY: this range was validated as non-overlapping above.
    let stream_right = unsafe { slice::from_raw_parts_mut(pointers[output_start + 5], frames) };
    if cycle == Cycle::Duplicate {
        for output in [
            microphone_left,
            microphone_right,
            monitor_left,
            monitor_right,
            stream_left,
            stream_right,
        ] {
            output.fill(0.0);
        }
        return false;
    }
    let link_word = callbacks.link_words[0].load(Ordering::Acquire);
    let silence = &realtime.silent_inputs[..frames];
    let system = system.linked(link_word, silence);
    let system_state = realtime.input_trackers[0].advance(link_word);
    let empty = StereoInput { left: &[], right: &[] };
    let mut additional = [SoftwareBlock {
        source: librewave_core::SourceId::new(0),
        state: SystemCycleState::Idle,
        signal: empty,
    }; MAX_SOFTWARE_INPUTS - 1];
    for index in 1..input_count {
        // SAFETY: every source pair is inside the fixed input layout and the
        // complete non-overlapping buffer extents were checked above.
        let left = unsafe { slice::from_raw_parts(pointers[index * 2], frames) };
        // SAFETY: the same checked buffer invariant applies to the right channel.
        let right = unsafe { slice::from_raw_parts(pointers[index * 2 + 1], frames) };
        let signal = StereoInput { left, right };
        let word = if active & (1 << index) == 0 {
            realtime.input_trackers[index] =
                SystemTracker { observed_word: 0, state: SystemCycleState::Idle };
            0
        } else {
            callbacks.link_words[index].load(Ordering::Acquire)
        };
        let signal = signal.linked(word, silence);
        let state = realtime.input_trackers[index].advance(word);
        additional[index - 1] =
            SoftwareBlock { source: callbacks.source_ids[index], state, signal };
    }
    let block = ProcessBlock {
        additional: &additional[..input_count - 1],
        timing,
        system_state,
        system,
        microphone: StereoOutput { left: microphone_left, right: microphone_right },
        monitor: StereoOutput { left: monitor_left, right: monitor_right },
        stream: StereoOutput { left: stream_left, right: stream_right },
    };
    if let Err(fault) = realtime.processor.process(block) {
        return fail(fault, 0);
    }
    if !awaiting_buffers && activation != applied {
        callbacks.active_inputs.applied.store(activation, Ordering::Release);
    }
    callbacks.process_cycles.fetch_add(1, Ordering::Relaxed);
    false
}

#[cfg(test)]
#[derive(Clone, Copy)]
pub(super) enum TestPeerMode {
    Producer,
    Consumer,
}

#[cfg(test)]
struct TestPeerState {
    mode: TestPeerMode,
    expected_driver: u32,
    expected_quantum: u32,
    cycles: AtomicU64,
    startup_missing: AtomicU64,
    missing: AtomicU64,
    timing_errors: AtomicU64,
    vector_errors: AtomicU64,
    route_errors: AtomicU64,
    panic: AtomicBool,
    output_latency_min: AtomicU32,
    output_latency_max: AtomicU32,
    system_latency_min: AtomicU32,
    system_latency_max: AtomicU32,
    silent_system_cycles: AtomicU64,
    active_system_cycles: AtomicU64,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(super) struct TestPeerDiagnostics {
    pub(super) cycles: u64,
    pub(super) startup_missing: u64,
    pub(super) missing: u64,
    pub(super) timing_errors: u64,
    pub(super) vector_errors: u64,
    pub(super) route_errors: u64,
    pub(super) panic: bool,
    pub(super) output_latency_min: u32,
    pub(super) output_latency_max: u32,
    pub(super) system_latency_min: u32,
    pub(super) system_latency_max: u32,
    pub(super) silent_system_cycles: u64,
    pub(super) active_system_cycles: u64,
}

#[cfg(test)]
pub(super) struct TestPeer {
    native: Option<NonNull<NativeTestPeer>>,
    callbacks: Pin<Box<TestPeerState>>,
    port_count: usize,
}

#[cfg(test)]
impl TestPeer {
    pub(super) fn new(
        core: &pw::core::Core,
        name: &str,
        properties: pw::properties::PropertiesBox,
        mode: TestPeerMode,
        expected_driver: u32,
        expected_quantum: NonZeroU32,
    ) -> Result<Self, String> {
        let port_count = match mode {
            TestPeerMode::Producer => 2,
            TestPeerMode::Consumer => 6,
        };
        let callbacks = Box::pin(TestPeerState {
            mode,
            expected_driver,
            expected_quantum: expected_quantum.get(),
            cycles: AtomicU64::new(0),
            startup_missing: AtomicU64::new(0),
            missing: AtomicU64::new(0),
            timing_errors: AtomicU64::new(0),
            vector_errors: AtomicU64::new(0),
            route_errors: AtomicU64::new(0),
            panic: AtomicBool::new(false),
            output_latency_min: AtomicU32::new(u32::MAX),
            output_latency_max: AtomicU32::new(0),
            system_latency_min: AtomicU32::new(u32::MAX),
            system_latency_max: AtomicU32::new(0),
            silent_system_cycles: AtomicU64::new(0),
            active_system_cycles: AtomicU64::new(0),
        });
        let name =
            CString::new(name).map_err(|_| "test peer name contains a NUL byte".to_owned())?;
        let data = std::ptr::from_ref(&*callbacks).cast_mut().cast::<c_void>();
        // SAFETY: callbacks is pinned and outlives the peer. The C bridge
        // consumes properties and retains data only until destroy.
        let native = unsafe {
            lw_pw_test_peer_new(
                core.as_raw_ptr().cast(),
                name.as_ptr(),
                properties.into_raw().cast(),
                u32::try_from(port_count).expect("test peer port count fits u32"),
                test_peer_callback,
                data,
            )
        };
        let native = NonNull::new(native).ok_or_else(last_os_error)?;
        Ok(Self { native: Some(native), callbacks, port_count })
    }

    pub(super) fn add_port(
        &mut self,
        index: usize,
        output: bool,
        name: &str,
        channel: &str,
    ) -> Result<(), String> {
        if index >= self.port_count {
            return Err("test peer port index is out of range".to_owned());
        }
        let native = self.native.ok_or_else(|| "test peer is destroyed".to_owned())?;
        let properties = pw::properties::properties! {
            *pw::keys::FORMAT_DSP => "32 bit float mono audio",
            *pw::keys::PORT_NAME => name,
            *pw::keys::AUDIO_CHANNEL => channel
        };
        // SAFETY: native is owned by self. The C bridge consumes properties.
        result_code(
            unsafe {
                lw_pw_test_peer_add_port(
                    native.as_ptr(),
                    u32::try_from(index).expect("test peer index fits u32"),
                    output,
                    properties.into_raw().cast(),
                )
            },
            "add test peer port",
        )
    }

    pub(super) fn connect_inactive(&mut self) -> Result<(), String> {
        let native = self.native.ok_or_else(|| "test peer is destroyed".to_owned())?;
        // SAFETY: native is owned by self and all planned ports were added.
        result_code(
            unsafe { lw_pw_test_peer_connect_inactive_rt(native.as_ptr()) },
            "connect test peer",
        )
    }

    pub(super) fn node_id(&self) -> u32 {
        let native = self.native.expect("test peer is live");
        // SAFETY: native remains valid while present in self.
        unsafe { lw_pw_test_peer_node_id(native.as_ptr()) }
    }

    pub(super) fn set_active(&mut self, active: bool) -> Result<(), String> {
        let native = self.native.ok_or_else(|| "test peer is destroyed".to_owned())?;
        // SAFETY: native is owned by self and the call is on the control thread.
        result_code(
            unsafe { lw_pw_test_peer_set_active(native.as_ptr(), active) },
            if active { "activate test peer" } else { "deactivate test peer" },
        )
    }

    pub(super) fn diagnostics(&self) -> TestPeerDiagnostics {
        let minimum = |value: &AtomicU32| match value.load(Ordering::Relaxed) {
            u32::MAX => 0,
            value => value,
        };
        TestPeerDiagnostics {
            cycles: self.callbacks.cycles.load(Ordering::Relaxed),
            startup_missing: self.callbacks.startup_missing.load(Ordering::Relaxed),
            missing: self.callbacks.missing.load(Ordering::Relaxed),
            timing_errors: self.callbacks.timing_errors.load(Ordering::Relaxed),
            vector_errors: self.callbacks.vector_errors.load(Ordering::Relaxed),
            route_errors: self.callbacks.route_errors.load(Ordering::Relaxed),
            panic: self.callbacks.panic.load(Ordering::Relaxed),
            output_latency_min: minimum(&self.callbacks.output_latency_min),
            output_latency_max: self.callbacks.output_latency_max.load(Ordering::Relaxed),
            system_latency_min: minimum(&self.callbacks.system_latency_min),
            system_latency_max: self.callbacks.system_latency_max.load(Ordering::Relaxed),
            silent_system_cycles: self.callbacks.silent_system_cycles.load(Ordering::Relaxed),
            active_system_cycles: self.callbacks.active_system_cycles.load(Ordering::Relaxed),
        }
    }

    pub(super) fn destroy(&mut self) {
        if let Some(native) = self.native.take() {
            // SAFETY: peer callbacks are quiescent after deactivation and graph
            // synchronization in the integration owner.
            unsafe { lw_pw_test_peer_destroy(native.as_ptr()) };
        }
    }
}

#[cfg(test)]
impl Drop for TestPeer {
    fn drop(&mut self) {
        self.destroy();
    }
}

#[cfg(test)]
unsafe extern "C" fn test_peer_callback(
    data: *mut c_void,
    driver_id: u32,
    rate_num: u32,
    rate_denom: u32,
    position: u64,
    quantum: u32,
    buffers: *mut *mut f32,
    missing_mask: u32,
) {
    // SAFETY: the test bridge retains this pinned state only until destroy.
    let state = unsafe { &*data.cast::<TestPeerState>() };
    if catch_unwind(AssertUnwindSafe(|| {
        test_peer_cycle(
            state,
            driver_id,
            rate_num,
            rate_denom,
            position,
            quantum,
            buffers,
            missing_mask,
        );
    }))
    .is_err()
    {
        state.panic.store(true, Ordering::Release);
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
#[allow(clippy::cast_precision_loss)]
fn test_peer_cycle(
    state: &TestPeerState,
    driver_id: u32,
    rate_num: u32,
    rate_denom: u32,
    position: u64,
    quantum: u32,
    buffers: *mut *mut f32,
    missing_mask: u32,
) {
    let port_count = match state.mode {
        TestPeerMode::Producer => 2,
        TestPeerMode::Consumer => 6,
    };
    if missing_mask != 0 || buffers.is_null() {
        record_test_peer_missing(state);
        return;
    }
    if driver_id != state.expected_driver
        || rate_num != 1
        || rate_denom != 48_000
        || quantum != state.expected_quantum
        || quantum == 0
    {
        state.timing_errors.fetch_add(1, Ordering::Relaxed);
        return;
    }
    // SAFETY: the C bridge supplies the mode's fixed number of mapped ports.
    let pointers = unsafe { slice::from_raw_parts(buffers, port_count) };
    if let Err(error) = validate_buffer_ranges(pointers, quantum as usize) {
        if error == BufferRangeError::Null {
            record_test_peer_missing(state);
        } else {
            state.vector_errors.fetch_add(1, Ordering::Relaxed);
        }
        return;
    }
    let frames = quantum as usize;
    match state.mode {
        TestPeerMode::Producer => {
            // SAFETY: both checked ranges are non-overlapping and contain
            // `frames` writable F32 samples for this callback.
            let left = unsafe { slice::from_raw_parts_mut(pointers[0], frames) };
            // SAFETY: the right range passed the same validation.
            let right = unsafe { slice::from_raw_parts_mut(pointers[1], frames) };
            for (index, (left, right)) in left.iter_mut().zip(right.iter_mut()).enumerate() {
                let frame = position + index as u64;
                *left = 0.25 + (frame % 4093) as f32 / 16_384.0;
                *right = 0.375 + (frame % 4091) as f32 / 16_384.0;
            }
        }
        TestPeerMode::Consumer => consume_test_vectors(state, pointers, frames, position),
    }
    state.cycles.fetch_add(1, Ordering::Relaxed);
}

#[cfg(test)]
fn record_test_peer_missing(state: &TestPeerState) {
    let counter = if state.cycles.load(Ordering::Relaxed) == 0 {
        &state.startup_missing
    } else {
        &state.missing
    };
    counter.fetch_add(1, Ordering::Relaxed);
}

#[cfg(test)]
#[allow(clippy::cast_possible_truncation, clippy::float_cmp, clippy::needless_range_loop)]
fn consume_test_vectors(
    state: &TestPeerState,
    pointers: &[*mut f32],
    frames: usize,
    position: u64,
) {
    // SAFETY: all six ranges were checked before this function was called and
    // are mapped input buffers with `frames` samples.
    let buffers: [&[f32]; 6] =
        std::array::from_fn(|index| unsafe { slice::from_raw_parts(pointers[index], frames) });
    let mut active_system = false;
    for index in 0..frames {
        let mic_left_code = ((buffers[0][index] - 0.125) * 8192.0).round() as i32;
        let mic_right_code = ((buffers[1][index] - 0.1875) * 8192.0).round() as i32;
        let Some(dsp_position) = decode_position(mic_left_code, mic_right_code, 997, 991, 826)
        else {
            state.vector_errors.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        let consumer_position = ((position + index as u64) % 988_027) as u32;
        let output_latency = (consumer_position + 988_027 - dsp_position) % 988_027;
        state.output_latency_min.fetch_min(output_latency, Ordering::Relaxed);
        state.output_latency_max.fetch_max(output_latency, Ordering::Relaxed);
        if buffers[2][index] != buffers[4][index] || buffers[3][index] != buffers[5][index] {
            state.route_errors.fetch_add(1, Ordering::Relaxed);
        }
        let system_left = buffers[2][index] - buffers[0][index];
        let system_right = buffers[3][index] - buffers[1][index];
        if system_left != 0.0 || system_right != 0.0 {
            active_system = true;
            let left_code = ((system_left - 0.25) * 16_384.0).round() as i32;
            let right_code = ((system_right - 0.375) * 16_384.0).round() as i32;
            let valid = u32::try_from(left_code)
                .ok()
                .filter(|value| *value < 4093)
                .zip(u32::try_from(right_code).ok().filter(|value| *value < 4091));
            if let Some((left_code, right_code)) = valid {
                let sample_position = position + index as u64;
                let left_latency = ((sample_position % 4093) as u32 + 4093 - left_code) % 4093;
                let right_latency = ((sample_position % 4091) as u32 + 4091 - right_code) % 4091;
                state
                    .system_latency_min
                    .fetch_min(left_latency.min(right_latency), Ordering::Relaxed);
                state
                    .system_latency_max
                    .fetch_max(left_latency.max(right_latency), Ordering::Relaxed);
                if left_latency != right_latency || left_latency > 2 * state.expected_quantum {
                    state.vector_errors.fetch_add(1, Ordering::Relaxed);
                }
            } else {
                state.vector_errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    if active_system {
        state.active_system_cycles.fetch_add(1, Ordering::Relaxed);
    } else {
        state.silent_system_cycles.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
fn decode_position(
    left: i32,
    right: i32,
    left_mod: u32,
    right_mod: u32,
    inverse: u32,
) -> Option<u32> {
    let left_limit = i32::try_from(left_mod).ok()?;
    let right_limit = i32::try_from(right_mod).ok()?;
    if left < 0 || right < 0 || left >= left_limit || right >= right_limit {
        return None;
    }
    let difference = u32::try_from((right - left).rem_euclid(right_limit)).ok()?;
    Some(u32::try_from(left).ok()? + left_mod * ((difference * inverse) % right_mod))
}

pub(super) fn result_code(result: c_int, operation: &str) -> Result<(), String> {
    if result < 0 {
        Err(format!("{operation} failed with PipeWire result {result}"))
    } else {
        Ok(())
    }
}

fn last_os_error() -> String {
    std::io::Error::last_os_error().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn microphone_codes_identify_every_frame_in_a_full_cycle() {
        for frame in 0..988_027 {
            let left = i32::try_from(frame % 997).expect("left code");
            let right = i32::try_from(frame % 991).expect("right code");
            assert_eq!(decode_position(left, right, 997, 991, 826), Some(frame));
        }
    }

    struct StartupProcessor(Arc<AtomicU32>, usize);

    impl GraphProcessor for StartupProcessor {
        fn process(&mut self, block: ProcessBlock<'_>) -> Result<(), ProcessFault> {
            if block.additional.len() + 1 != self.1 {
                return Err(ProcessFault::Processor);
            }
            self.0.fetch_add(1, Ordering::Relaxed);
            block.microphone.left.fill(0.0);
            block.microphone.right.fill(0.0);
            block.monitor.left.copy_from_slice(block.system.left);
            block.monitor.right.copy_from_slice(block.system.right);
            for input in block.additional {
                for (out, sample) in block.monitor.left.iter_mut().zip(input.signal.left) {
                    *out += sample;
                }
                for (out, sample) in block.monitor.right.iter_mut().zip(input.signal.right) {
                    *out += sample;
                }
            }
            block.stream.left.fill(0.0);
            block.stream.right.fill(0.0);
            Ok(())
        }
    }

    fn startup_callbacks(
        processed: &Arc<AtomicU32>,
        source_ids: Vec<librewave_core::SourceId>,
    ) -> CallbackState<StartupProcessor> {
        test_callbacks(
            StartupProcessor(Arc::clone(processed), source_ids.len()),
            source_ids,
            NonZeroU32::new(4).expect("quantum"),
        )
    }

    fn test_callbacks<P: GraphProcessor>(
        processor: P,
        source_ids: Vec<librewave_core::SourceId>,
        quantum: NonZeroU32,
    ) -> CallbackState<P> {
        CallbackState {
            realtime: UnsafeCell::new(RealtimeState {
                processor,
                silent_inputs: vec![0.0; source_ids.len() * 2 * quantum.get() as usize]
                    .into_boxed_slice(),
                validator: CycleValidator {
                    expected_driver: 25,
                    expected_quantum: quantum,
                    previous: None,
                },
                input_trackers: [SystemTracker { observed_word: 0, state: SystemCycleState::Idle };
                    MAX_SOFTWARE_INPUTS],
            }),
            faults: FaultRecords::new(),
            link_words: Arc::new(std::array::from_fn(|_| AtomicU64::new(STEREO_LINKS))),
            active_inputs: Arc::new(InputActivation::new((1 << source_ids.len()) - 1)),
            source_ids,
            parked: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            callbacks_in_flight: AtomicU32::new(0),
            process_cycles: AtomicU64::new(0),
            startup_incomplete_cycles: AtomicU64::new(0),
            startup_missing_mask: AtomicU32::new(0),
            startup_quantum: AtomicU32::new(0),
            startup_driver: AtomicU32::new(0),
            filter_state: AtomicI32::new(FILTER_STATE_STREAMING),
            has_streamed: AtomicBool::new(true),
            stopping: AtomicBool::new(false),
        }
    }

    #[test]
    fn single_channel_links_mix_only_the_connected_side() {
        use crate::audio_host::clock_bridge::tests::primed_worker_fixture;
        use crate::audio_host::graph_bridge::ClockBridgeGraphProcessor;
        let mut fixture = primed_worker_fixture();
        fixture.parts.control.activate().expect("activate primed graph");
        let processor = ClockBridgeGraphProcessor::new(
            librewave_engine::ClockAttemptEpoch::try_new(7).expect("epoch"),
            fixture.parts.graph,
        );
        let callbacks = test_callbacks(
            processor,
            vec![librewave_core::SYSTEM_SOURCE_ID],
            NonZeroU32::new(256).expect("quantum"),
        );
        for (cycle, linked) in
            [[true, false], [false, true], [false, false], [true, true]].into_iter().enumerate()
        {
            publish_input_channels(&callbacks.link_words[0], linked);
            let mut samples = [[0.0_f32; 256]; 8];
            for (side, connected) in linked.iter().enumerate() {
                samples[side].fill(if *connected { 0.125 } else { f32::NAN });
            }
            let mut pointers = samples.each_mut().map(|s| s.as_mut_ptr());
            let (faulted, allocations) =
                crate::audio_host::worker::tests::count_allocations(|| {
                    // SAFETY: The live callback state and eight disjoint 256-frame buffers outlive this call.
                    unsafe {
                        process_callback::<ClockBridgeGraphProcessor>(
                            std::ptr::from_ref(&callbacks).cast_mut().cast(),
                            25,
                            1,
                            48_000,
                            fixture.graph_position + cycle as u64 * 256,
                            fixture.graph_time + cycle as u64 * 5_333_333,
                            256,
                            pointers.as_mut_ptr(),
                            0,
                        )
                    }
                });
            assert_eq!(faulted, 0);
            assert_eq!(allocations, 0);
            for (side, connected) in linked.iter().enumerate() {
                let added = if *connected { 0.125 } else { 0.0 };
                for output in [4, 6] {
                    for (mixed, microphone) in samples[output + side].iter().zip(&samples[2 + side])
                    {
                        assert!((mixed - microphone - added).abs() < 1e-6);
                    }
                }
            }
        }
    }

    #[test]
    fn parked_callback_clears_all_outputs_without_consuming_the_previous_processor() {
        let processed = Arc::new(AtomicU32::new(0));
        let callbacks = startup_callbacks(&processed, vec![librewave_core::SYSTEM_SOURCE_ID]);
        callbacks.parked.store(true, Ordering::SeqCst);
        let mut samples = [[0.25f32; 4]; 8];
        let mut pointers = samples.each_mut().map(|s| s.as_mut_ptr());
        // SAFETY: eight disjoint four-frame buffers and a live callback state.
        let result = unsafe {
            process_callback::<StartupProcessor>(
                std::ptr::from_ref(&callbacks).cast_mut().cast(),
                25,
                1,
                48000,
                512,
                0,
                4,
                pointers.as_mut_ptr(),
                0,
            )
        };
        assert_eq!(result, 0);
        assert_eq!(processed.load(Ordering::Relaxed), 0);
        assert!(samples[..2].iter().flatten().all(|s| s.to_bits() == 0.25f32.to_bits()));
        assert!(samples[2..].iter().flatten().all(|s| s.to_bits() == 0));
    }

    #[test]
    fn the_first_failed_callback_silences_mapped_outputs_and_keeps_the_fault() {
        let processed = Arc::new(AtomicU32::new(0));
        let callbacks = startup_callbacks(&processed, vec![librewave_core::SYSTEM_SOURCE_ID]);
        let mut samples = [[0.25_f32; 4]; 8];
        let mut pointers = samples.each_mut().map(|s| s.as_mut_ptr());
        let (result, allocations) = crate::audio_host::worker::tests::count_allocations(|| {
            // SAFETY: the callback state and eight disjoint four-frame buffers outlive this call.
            unsafe {
                process_callback::<StartupProcessor>(
                    std::ptr::from_ref(&callbacks).cast_mut().cast(),
                    26,
                    1,
                    48_000,
                    512,
                    0,
                    4,
                    pointers.as_mut_ptr(),
                    0,
                )
            }
        });
        assert_eq!(result, 1);
        assert_eq!(allocations, 0);
        assert!(callbacks.failed.load(Ordering::Acquire));
        assert_eq!(
            callbacks.faults.snapshot().0[0].expect("fault").fault,
            ProcessFault::DriverChanged
        );
        assert_eq!(processed.load(Ordering::Relaxed), 0);
        assert!(samples[..2].iter().flatten().all(|s| s.to_bits() == 0.25_f32.to_bits()));
        assert!(samples[2..].iter().flatten().all(|s| s.to_bits() == 0));
    }

    #[test]
    fn reserved_slots_are_silent_but_missing_active_buffers_remain_faults() {
        let processed = Arc::new(AtomicU32::new(0));
        let callbacks =
            startup_callbacks(&processed, (2..=4).map(librewave_core::SourceId::new).collect());
        callbacks.active_inputs.requested.store(0b011, Ordering::Release);
        let mut samples = [[0.0_f32; 4]; 12];
        samples[0].fill(0.125);
        samples[1].fill(0.125);
        samples[2].fill(0.25);
        samples[3].fill(0.25);
        let mut pointers: [*mut f32; 12] = std::array::from_fn(|i| samples[i].as_mut_ptr());
        pointers[4] = std::ptr::null_mut();
        pointers[5] = std::ptr::null_mut();
        // SAFETY: the test owns this callback and its declared buffer layout.
        let realtime = unsafe { &mut *callbacks.realtime.get() };
        let mut process = |cycle, pointers: &mut [*mut f32; 12], missing| {
            process_cycle(
                &callbacks,
                realtime,
                25,
                1,
                48_000,
                cycle * 4,
                cycle + 1,
                4,
                pointers.as_mut_ptr(),
                missing,
            )
        };
        let (faulted, allocations) = crate::audio_host::worker::tests::count_allocations(|| {
            for cycle in 0..1024 {
                callbacks.active_inputs.requested.store(
                    ((cycle + 1) << 32) | if cycle % 2 == 0 { 0b011 } else { 0b001 },
                    Ordering::Release,
                );
                if process(cycle, &mut pointers, 0b11_0000) {
                    return true;
                }
                let expected: f32 = if cycle % 2 == 0 { 0.375 } else { 0.125 };
                if samples[8..10]
                    .iter()
                    .flatten()
                    .any(|sample| sample.to_bits() != expected.to_bits())
                {
                    return true;
                }
            }
            false
        });
        assert!(!faulted);
        assert_eq!(allocations, 0, "the callback must not allocate, reallocate, or free");
        assert_eq!(processed.load(Ordering::Relaxed), 1024);
        let applied = callbacks.active_inputs.applied.load(Ordering::Acquire);
        assert_eq!(applied, (1024 << 32) | 0b001);
        let request = (1025 << 32) | 0b111;
        callbacks.active_inputs.requested.store(request, Ordering::Release);
        let (faulted, allocations) = crate::audio_host::worker::tests::count_allocations(|| {
            process(1024, &mut pointers, 0b11_0000)
        });
        assert!(!faulted);
        assert_eq!(allocations, 0);
        assert_eq!(callbacks.active_inputs.applied.load(Ordering::Acquire), applied);
        assert!(samples[8..10].iter().flatten().all(|s| s.to_bits() == 0.125_f32.to_bits()));

        samples[4].fill(0.5);
        samples[5].fill(0.5);
        pointers[4] = samples[4].as_mut_ptr();
        assert!(!process(1025, &mut pointers, 0b10_0000));
        assert_eq!(callbacks.active_inputs.applied.load(Ordering::Acquire), applied);
        assert!(samples[8..10].iter().flatten().all(|s| s.to_bits() == 0.125_f32.to_bits()));

        pointers[5] = samples[5].as_mut_ptr();
        assert!(!process(1026, &mut pointers, 0));
        assert_eq!(callbacks.active_inputs.applied.load(Ordering::Acquire), request);
        assert!(samples[8..10].iter().flatten().all(|s| s.to_bits() == 0.875_f32.to_bits()));
        pointers[4] = std::ptr::null_mut();
        pointers[5] = std::ptr::null_mut();
        assert!(process(1027, &mut pointers, 0b11_0000));
        assert_eq!(callbacks.active_inputs.applied.load(Ordering::Acquire), request);
        assert_eq!(
            callbacks.faults.snapshot().0[0].expect("active buffer fault").fault,
            ProcessFault::MissingBuffer
        );
    }

    #[test]
    fn maximum_layout_maps_all_inputs_and_silences_only_its_six_outputs() {
        let processed = Arc::new(AtomicU32::new(0));
        let callbacks =
            startup_callbacks(&processed, (2..=12).map(librewave_core::SourceId::new).collect());
        let mut samples = [[0.0_f32; 4]; PORT_COUNT];
        for output in &mut samples[22..] {
            output.fill(0.5);
        }
        let mut pointers: [*mut f32; PORT_COUNT] =
            std::array::from_fn(|index| samples[index].as_mut_ptr());
        pointers[0] = std::ptr::null_mut();
        // SAFETY: this test owns the callback state and the complete declared layout.
        let realtime = unsafe { &mut *callbacks.realtime.get() };
        assert!(!process_cycle(
            &callbacks,
            realtime,
            25,
            1,
            48_000,
            0,
            1,
            4,
            pointers.as_mut_ptr(),
            1
        ));
        assert!(samples[22..].iter().flatten().all(|value| *value == 0.0));
        assert_eq!(processed.load(Ordering::Relaxed), 0);
        pointers[0] = samples[0].as_mut_ptr();
        assert!(!process_cycle(
            &callbacks,
            realtime,
            25,
            1,
            48_000,
            4,
            2,
            4,
            pointers.as_mut_ptr(),
            0
        ));
        assert_eq!(processed.load(Ordering::Relaxed), 1);
        assert_eq!(callbacks.process_cycles.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn partial_port_mapping_waits_only_until_the_first_complete_cycle() {
        let processed = Arc::new(AtomicU32::new(0));
        let callbacks = startup_callbacks(&processed, vec![librewave_core::SYSTEM_SOURCE_ID]);
        let mut samples = [[0.0_f32; 4]; 8];
        for output in &mut samples[2..] {
            output.fill(0.5);
        }
        let mut pointers: [*mut f32; 8] = std::array::from_fn(|index| samples[index].as_mut_ptr());
        pointers[0] = std::ptr::null_mut();
        pointers[1] = std::ptr::null_mut();
        // SAFETY: the test is single-threaded and owns the callback state.
        let realtime = unsafe { &mut *callbacks.realtime.get() };
        assert!(!process_cycle(
            &callbacks,
            realtime,
            25,
            1,
            48_000,
            0,
            1,
            4,
            pointers.as_mut_ptr(),
            0b11,
        ));
        assert_eq!(callbacks.process_cycles.load(Ordering::Relaxed), 0);
        assert_eq!(processed.load(Ordering::Relaxed), 0);
        assert!(callbacks.faults.snapshot().0.iter().all(Option::is_none));
        assert!(samples[2..].iter().flatten().all(|sample| *sample == 0.0));

        pointers[0] = samples[0].as_mut_ptr();
        pointers[1] = samples[1].as_mut_ptr();
        assert!(!process_cycle(
            &callbacks,
            realtime,
            25,
            1,
            48_000,
            4,
            2,
            4,
            pointers.as_mut_ptr(),
            0,
        ));
        assert_eq!(callbacks.process_cycles.load(Ordering::Relaxed), 1);
        assert_eq!(processed.load(Ordering::Relaxed), 1);

        pointers[0] = std::ptr::null_mut();
        pointers[1] = std::ptr::null_mut();
        assert!(process_cycle(
            &callbacks,
            realtime,
            25,
            1,
            48_000,
            8,
            3,
            4,
            pointers.as_mut_ptr(),
            0b11,
        ));
        assert_eq!(callbacks.process_cycles.load(Ordering::Relaxed), 1);
        assert_eq!(
            callbacks.faults.snapshot().0[0].expect("missing buffer fault").fault,
            ProcessFault::MissingBuffer
        );
    }

    #[test]
    fn c_shim_owns_pipewire_state_mapping() {
        // SAFETY: these pure functions return the C shim's semantic constants.
        let paused = unsafe { lw_pw_filter_semantic_paused() };
        // SAFETY: same invariant as the paused mapping query.
        let streaming = unsafe { lw_pw_filter_semantic_streaming() };
        // SAFETY: same invariant as the paused mapping query.
        let error = unsafe { lw_pw_filter_semantic_error() };

        assert_eq!(paused, FILTER_STATE_PAUSED);
        assert_eq!(streaming, FILTER_STATE_STREAMING);
        assert_eq!(error, FILTER_STATE_ERROR);
        assert_ne!(FILTER_STATE_OTHER, FILTER_STATE_ERROR);
    }

    #[test]
    fn filter_state_errors_and_unexpected_departures_are_attempt_faults() {
        assert_eq!(filter_state_fault(FILTER_STATE_OTHER, FILTER_STATE_PAUSED, false, false), None);
        assert_eq!(
            filter_state_fault(FILTER_STATE_OTHER, FILTER_STATE_ERROR, false, false),
            Some(ProcessFault::FilterError)
        );
        assert_eq!(
            filter_state_fault(FILTER_STATE_STREAMING, FILTER_STATE_PAUSED, true, false,),
            Some(ProcessFault::Pause)
        );
        assert_eq!(
            filter_state_fault(FILTER_STATE_STREAMING, FILTER_STATE_OTHER, true, false),
            Some(ProcessFault::UnexpectedFilterState)
        );
        assert_eq!(
            filter_state_fault(FILTER_STATE_STREAMING, FILTER_STATE_ERROR, true, true),
            None
        );
    }

    #[test]
    fn buffer_ranges_reject_shifted_overlap() {
        let mut samples = [0.0_f32; 8];
        let base = samples.as_mut_ptr();
        // SAFETY: the pointer remains within `samples` and is not dereferenced.
        let shifted = unsafe { base.add(1) };

        assert_eq!(validate_buffer_ranges(&[base, shifted], 4), Err(BufferRangeError::Overlap));
    }

    #[test]
    fn buffer_ranges_reject_address_extent_overflow() {
        let aligned_max = usize::MAX & !(align_of::<f32>() - 1);
        let pointer = aligned_max as *mut f32;

        assert_eq!(validate_buffer_ranges(&[pointer], 1), Err(BufferRangeError::ExtentOverflow));
    }

    #[test]
    fn buffer_ranges_accept_adjacent_allocations() {
        let mut samples = [0.0_f32; 8];
        let first = samples.as_mut_ptr();
        // SAFETY: the pointer selects the adjacent second half of `samples`
        // and is not dereferenced by the validator.
        let second = unsafe { first.add(4) };

        assert_eq!(validate_buffer_ranges(&[first, second], 4), Ok(()));
    }

    #[test]
    fn a_duplicate_notification_cannot_advance_audio_or_acknowledge_an_input_edit() {
        let processed = Arc::new(AtomicU32::new(0));
        let callbacks = startup_callbacks(&processed, vec![librewave_core::SYSTEM_SOURCE_ID]);
        let mut samples = [[0.25_f32; 4]; 8];
        let mut pointers = samples.each_mut().map(|s| s.as_mut_ptr());
        let mut process = |position, time| {
            // SAFETY: this test is the sole caller and owns the complete buffer layout.
            let realtime = unsafe { &mut *callbacks.realtime.get() };
            process_cycle(
                &callbacks,
                realtime,
                25,
                1,
                48_000,
                position,
                time,
                4,
                pointers.as_mut_ptr(),
                0,
            )
        };
        assert!(!process(64, 100_000));
        assert_eq!(processed.load(Ordering::Relaxed), 1);
        assert!(samples[4..6].iter().flatten().all(|s| s.to_bits() == 0.25_f32.to_bits()));
        let pending = (1 << 32) | 1;
        callbacks.active_inputs.requested.store(pending, Ordering::Release);
        let (faulted, allocations) =
            crate::audio_host::worker::tests::count_allocations(|| process(64, 100_000));
        assert!(!faulted);
        assert_eq!(allocations, 0);
        assert_eq!(processed.load(Ordering::Relaxed), 1);
        assert_eq!(callbacks.process_cycles.load(Ordering::Relaxed), 1);
        assert_eq!(callbacks.active_inputs.applied.load(Ordering::Acquire), 1);
        assert!(samples[2..].iter().flatten().all(|s| s.to_bits() == 0));
        assert!(!process(68, 183_333));
        assert_eq!(processed.load(Ordering::Relaxed), 2);
        assert_eq!(callbacks.active_inputs.applied.load(Ordering::Acquire), pending);
        assert!(samples[4..6].iter().flatten().all(|s| s.to_bits() == 0.25_f32.to_bits()));
        assert!(process(68, 266_666));
        assert_eq!(
            callbacks.faults.snapshot().0[0].expect("regression").fault,
            ProcessFault::PositionDiscontinuity
        );
    }

    #[test]
    fn only_an_active_bridge_can_span_a_bounded_driver_gap() {
        use crate::audio_host::clock_bridge::tests::primed_worker_fixture;
        use crate::audio_host::graph_bridge::ClockBridgeGraphProcessor;
        let mut fixture = primed_worker_fixture();
        let processor = ClockBridgeGraphProcessor::new(
            librewave_engine::ClockAttemptEpoch::try_new(7).expect("epoch"),
            fixture.parts.graph,
        );
        let mut validator = CycleValidator {
            expected_driver: 25,
            expected_quantum: NonZeroU32::new(256).expect("nonzero"),
            previous: Some(ProcessTiming {
                driver_id: 25,
                rate: 48_000,
                position: fixture.graph_position - 256,
                monotonic_nsec: fixture.graph_time - 5_333_333,
                quantum: 256,
            }),
        };
        let next = ProcessTiming {
            driver_id: 25,
            rate: 48_000,
            position: fixture.graph_position + 256,
            monotonic_nsec: fixture.graph_time + 5_333_333,
            quantum: 256,
        };
        let rejected = Err((ProcessFault::PositionDiscontinuity, fixture.graph_position));
        assert_eq!(validator.validate(next, &processor), rejected);
        fixture.parts.control.activate().expect("activate");
        assert_eq!(
            validator
                .validate(ProcessTiming { monotonic_nsec: fixture.graph_time, ..next }, &processor),
            rejected
        );
        assert_eq!(
            validator.validate(
                ProcessTiming {
                    position: next.position + 1024,
                    monotonic_nsec: next.monotonic_nsec + 21_333_333,
                    ..next
                },
                &processor
            ),
            rejected
        );
        assert_eq!(
            validator.validate(ProcessTiming { driver_id: 24, ..next }, &processor),
            Err((ProcessFault::DriverChanged, 25))
        );
        let burst = ProcessTiming {
            position: next.position + 512,
            monotonic_nsec: next.monotonic_nsec + 10_666_667,
            ..next
        };
        let mut burst_validator = validator;
        assert_eq!(burst_validator.validate(burst, &processor), Ok(Cycle::Advance));
        assert_eq!(validator.validate(next, &processor), Ok(Cycle::Advance));
        assert_eq!(validator.previous, Some(next));
    }

    #[test]
    fn timing_rejects_quantum_and_position_changes() {
        let processor = StartupProcessor(Arc::default(), 1);
        let mut validator = CycleValidator {
            expected_driver: 25,
            expected_quantum: NonZeroU32::new(128).expect("nonzero"),
            previous: None,
        };
        assert_eq!(
            validator.validate(
                ProcessTiming {
                    driver_id: 25,
                    rate: 48_000,
                    position: 256,
                    monotonic_nsec: 5_333_333,
                    quantum: 128,
                },
                &processor
            ),
            Ok(Cycle::Advance)
        );
        assert_eq!(
            validator.validate(
                ProcessTiming {
                    driver_id: 25,
                    rate: 48_000,
                    position: 384,
                    monotonic_nsec: 8_000_000,
                    quantum: 64,
                },
                &processor
            ),
            Err((ProcessFault::InvalidQuantum, 128))
        );
        assert_eq!(
            validator.validate(
                ProcessTiming {
                    driver_id: 25,
                    rate: 48_000,
                    position: 512,
                    monotonic_nsec: 10_666_667,
                    quantum: 128,
                },
                &processor
            ),
            Err((ProcessFault::PositionDiscontinuity, 384))
        );
    }

    #[test]
    fn system_link_generation_has_one_priming_and_drain_cycle() {
        let mut tracker = SystemTracker { observed_word: 0, state: SystemCycleState::Idle };
        assert_eq!(tracker.advance(0), SystemCycleState::Idle);
        assert_eq!(tracker.advance(3), SystemCycleState::Priming);
        assert_eq!(tracker.advance(3), SystemCycleState::Active);
        assert_eq!(tracker.advance(4), SystemCycleState::Draining);
        assert_eq!(tracker.advance(4), SystemCycleState::Idle);
        assert_eq!(tracker.advance(4), SystemCycleState::Idle);
        assert_eq!(tracker.advance(7), SystemCycleState::Priming);
    }

    #[test]
    fn fault_records_are_fixed_capacity() {
        let records = FaultRecords::new();
        let record = FaultRecord {
            fault: ProcessFault::MissingBuffer,
            driver_id: 25,
            position: 128,
            expected_position: 0,
            quantum: 128,
            missing_mask: 1,
        };
        for _ in 0..FAULT_CAPACITY + 2 {
            records.push(record);
        }
        let (snapshot, dropped) = records.snapshot();
        assert!(snapshot.iter().all(Option::is_some));
        assert_eq!(dropped, 2);
    }
}
