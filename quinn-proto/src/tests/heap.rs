//! What a test's thread holds on the heap

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

/// What the test's thread holds on the heap, compared to when the value was made
pub(super) struct Held(usize);

impl Held {
    pub(super) fn now() -> Self {
        Self(HELD.get())
    }

    pub(super) fn since(&self) -> usize {
        HELD.get().saturating_sub(self.0)
    }
}

thread_local! {
    /// Bytes the thread has allocated and not released, with what the allocator adds to each
    /// allocation
    static HELD: Cell<usize> = const { Cell::new(0) };
}

/// What an allocation of `size` bytes takes with glibc on a 64-bit target: a header of 8 bytes,
/// rounded up to a multiple of 16, and 32 bytes at the least
fn cost(size: usize) -> usize {
    ((size + 8 + 15) & !15).max(32)
}

fn allocated(size: usize) {
    // Fails once the thread is on its way out, when nothing is measured anymore
    let _ = HELD.try_with(|held| held.set(held.get() + cost(size)));
}

fn released(size: usize) {
    let _ = HELD.try_with(|held| held.set(held.get().saturating_sub(cost(size))));
}

/// Counts what each thread holds on the heap
struct Counting;

// SAFETY: forwards to the system allocator
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            allocated(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        released(layout.size());
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new = unsafe { System.realloc(ptr, layout, new_size) };
        if !new.is_null() {
            released(layout.size());
            allocated(new_size);
        }
        new
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;
