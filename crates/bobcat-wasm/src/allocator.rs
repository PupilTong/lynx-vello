//! The browser build's global allocator: the standard library's own for this
//! target, `dlmalloc` behind one spin lock, except that linear memory grows
//! by at least `GROWTH_STEP` at a time where the standard library grows it by
//! the 64 KiB page an allocation needs.
//!
//! Linear memory starts at the module's static data and grows with the heap;
//! it never shrinks. Measured on the showcase cards on 2026-12-08, growing a
//! page at a time, while every other allocating thread spins on the lock,
//! delayed first paint by 3–6% on the cards that grow the heap by tens of
//! megabytes (about 1,300 grows for 80 MB); with a 2 MiB step first paint was
//! the same as with a fixed 128 MiB memory. The step leaves at most 2 MiB
//! unused above the heap.
//!
//! The standard library's allocator over a 32 MiB initial memory was measured
//! instead: every page then held 32 MiB, against 14–22 MB for most cards here,
//! and the first paint of a 10,000-item list was 2.9% slower. The user kept
//! this allocator (ruling of 2026-12-08).

#![expect(unsafe_code, reason = "a global allocator over linear memory")]

use std::alloc::{GlobalAlloc, Layout};
use std::arch::wasm32;
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{hint, ptr};

const PAGE_BYTES: usize = 64 * 1024;
const GROWTH_STEP: usize = 2 * 1024 * 1024;

struct LinearMemory;

// SAFETY: `alloc` returns only memory `memory.grow` has just added, which is
// zeroed and part of no other region; the other methods report that nothing
// can be moved or released, which linear memory cannot do.
unsafe impl dlmalloc::Allocator for LinearMemory {
    fn alloc(&self, size: usize) -> (*mut u8, usize, u32) {
        let exact = size.div_ceil(PAGE_BYTES);
        for pages in [exact.max(GROWTH_STEP / PAGE_BYTES), exact] {
            let previous = wasm32::memory_grow::<0>(pages);
            if previous != usize::MAX {
                let base = ptr::with_exposed_provenance_mut(previous * PAGE_BYTES);
                return (base, pages * PAGE_BYTES, 0);
            }
        }
        (ptr::null_mut(), 0, 0)
    }

    fn remap(&self, _: *mut u8, _: usize, _: usize, _: bool) -> *mut u8 {
        ptr::null_mut()
    }

    fn free_part(&self, _: *mut u8, _: usize, _: usize) -> bool {
        false
    }

    fn free(&self, _: *mut u8, _: usize) -> bool {
        false
    }

    fn can_release_part(&self, _: u32) -> bool {
        false
    }

    fn allocates_zeros(&self) -> bool {
        true
    }

    fn page_size(&self) -> usize {
        PAGE_BYTES
    }
}

struct Heap {
    locked: AtomicBool,
    dlmalloc: UnsafeCell<dlmalloc::Dlmalloc<LinearMemory>>,
}

// SAFETY: `dlmalloc` is reached only through `Heap::with_lock`, which admits one
// thread at a time.
unsafe impl Sync for Heap {}

impl Heap {
    fn with_lock<T>(
        &self,
        operation: impl FnOnce(&mut dlmalloc::Dlmalloc<LinearMemory>) -> T,
    ) -> T {
        while self.locked.swap(true, Ordering::Acquire) {
            hint::spin_loop();
        }
        // SAFETY: this thread set `locked`, so no other reference to the
        // allocator exists until it clears it below.
        let result = operation(unsafe { &mut *self.dlmalloc.get() });
        self.locked.store(false, Ordering::Release);
        result
    }
}

// SAFETY: each method is the `dlmalloc` operation with the same contract,
// called with the layout's size and alignment, as the standard library's
// allocator for this target calls it.
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `GlobalAlloc::alloc`'s contract is `malloc`'s.
        self.with_lock(|heap| unsafe { heap.malloc(layout.size(), layout.align()) })
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `GlobalAlloc::alloc_zeroed`'s contract is `calloc`'s.
        self.with_lock(|heap| unsafe { heap.calloc(layout.size(), layout.align()) })
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: the caller passes a block this allocator returned, with the
        // layout it was allocated with.
        self.with_lock(|heap| unsafe { heap.free(pointer, layout.size(), layout.align()) });
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller passes a block this allocator returned, with the
        // layout it was allocated with, and a valid new size.
        self.with_lock(|heap| unsafe {
            heap.realloc(pointer, layout.size(), layout.align(), new_size)
        })
    }
}

#[global_allocator]
static HEAP: Heap = Heap {
    locked: AtomicBool::new(false),
    dlmalloc: UnsafeCell::new(dlmalloc::Dlmalloc::new_with_allocator(LinearMemory)),
};
