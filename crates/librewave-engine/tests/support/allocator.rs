use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::thread::LocalKey;

struct CountingAllocator;

thread_local! {
    static COUNTING_ENABLED: Cell<bool> = const { Cell::new(false) };
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    static REALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    static DEALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

// SAFETY: Counting does not allocate. System receives the original pointers, sizes and layouts.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(&ALLOCATIONS);
        // SAFETY: the system allocator receives the unchanged valid layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(&ALLOCATIONS);
        // SAFETY: the system allocator receives the unchanged valid layout.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        record(&DEALLOCATIONS);
        // SAFETY: the pointer and layout came from the system allocator.
        unsafe { System.dealloc(pointer, layout) };
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(&REALLOCATIONS);
        // SAFETY: the original allocation, layout and new size are forwarded unchanged.
        unsafe { System.realloc(pointer, layout, size) }
    }
}

fn record(counter: &'static LocalKey<Cell<usize>>) {
    if COUNTING_ENABLED.try_with(Cell::get).unwrap_or(false) {
        let _ = counter.try_with(|count| count.set(count.get() + 1));
    }
}

pub(super) fn count_operations<T>(operation: impl FnOnce() -> T) -> (T, (usize, usize, usize)) {
    ALLOCATIONS.with(|count| count.set(0));
    REALLOCATIONS.with(|count| count.set(0));
    DEALLOCATIONS.with(|count| count.set(0));
    COUNTING_ENABLED.with(|enabled| enabled.set(true));
    let result = operation();
    COUNTING_ENABLED.with(|enabled| enabled.set(false));
    let counts =
        (ALLOCATIONS.with(Cell::get), REALLOCATIONS.with(Cell::get), DEALLOCATIONS.with(Cell::get));
    (result, counts)
}

pub(super) fn assert_no_operations(counts: (usize, usize, usize)) {
    assert_eq!(counts.0, 0, "path must not allocate");
    assert_eq!(counts.1, 0, "path must not reallocate");
    assert_eq!(counts.2, 0, "path must not deallocate");
}
