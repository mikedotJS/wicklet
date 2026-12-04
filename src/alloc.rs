//! Per-runtime heap accounting and limit.
//!
//! `JS_SetMemoryLimit` turns exhaustion into an ordinary JS exception that
//! application code (Hono's `onError`, for one) happily catches, so the host
//! would never learn about it. Enforcing the limit in the allocator lets us
//! record that it was hit and discard the runtime afterwards.

use rquickjs::allocator::{Allocator, RustAllocator};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    Arc,
};

#[derive(Default)]
pub struct HeapStats {
    pub used: AtomicUsize,
    pub exhausted: AtomicBool,
}

pub struct LimitedAllocator {
    inner: RustAllocator,
    limit: usize,
    stats: Arc<HeapStats>,
}

impl LimitedAllocator {
    pub fn new(limit: usize, stats: Arc<HeapStats>) -> Self {
        stats.used.store(0, Relaxed);
        stats.exhausted.store(false, Relaxed);
        Self {
            inner: RustAllocator,
            limit,
            stats,
        }
    }

    fn admit(&self, extra: usize) -> bool {
        let ok = self.stats.used.load(Relaxed).saturating_add(extra) <= self.limit;
        if !ok {
            self.stats.exhausted.store(true, Relaxed);
        }
        ok
    }

    fn account(&self, ptr: *mut u8) -> *mut u8 {
        if !ptr.is_null() {
            // SAFETY: `ptr` was just returned by `inner`.
            let size = unsafe { RustAllocator::usable_size(ptr) };
            self.stats.used.fetch_add(size, Relaxed);
        }
        ptr
    }
}

// SAFETY: every pointer comes from and goes back to `RustAllocator`; this type
// only counts bytes and may refuse by returning null, which the trait allows.
unsafe impl Allocator for LimitedAllocator {
    fn alloc(&mut self, size: usize) -> *mut u8 {
        if !self.admit(size) {
            return std::ptr::null_mut();
        }
        let ptr = self.inner.alloc(size);
        self.account(ptr)
    }

    fn calloc(&mut self, count: usize, size: usize) -> *mut u8 {
        if !self.admit(count.saturating_mul(size)) {
            return std::ptr::null_mut();
        }
        let ptr = self.inner.calloc(count, size);
        self.account(ptr)
    }

    unsafe fn dealloc(&mut self, ptr: *mut u8) {
        let size = RustAllocator::usable_size(ptr);
        self.stats.used.fetch_sub(size, Relaxed);
        self.inner.dealloc(ptr);
    }

    unsafe fn realloc(&mut self, ptr: *mut u8, new_size: usize) -> *mut u8 {
        let old = if ptr.is_null() {
            0
        } else {
            RustAllocator::usable_size(ptr)
        };
        if new_size > old && !self.admit(new_size - old) {
            return std::ptr::null_mut();
        }
        let new = self.inner.realloc(ptr, new_size);
        // A null result with a non-zero size leaves the old block in place.
        if !new.is_null() || new_size == 0 {
            self.stats.used.fetch_sub(old, Relaxed);
        }
        self.account(new)
    }

    unsafe fn usable_size(ptr: *mut u8) -> usize {
        RustAllocator::usable_size(ptr)
    }
}
