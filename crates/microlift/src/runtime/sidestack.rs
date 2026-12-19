//! Per-thread side stack pushed and popped by lifted code.

use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};
use std::ptr::NonNull;

use crate::core::sidestack::{PAIR_SIZE, SideStackConfig, SideStackEntry};

/// One guest thread's side stack, aligned to its size so that its top can wrap.
pub struct SideStack {
    pairs: NonNull<SideStackEntry>,
    config: SideStackConfig,
}

// SAFETY: it owns its pairs, and only `&mut self` writes them.
unsafe impl Send for SideStack {}

impl SideStack {
    /// `config` must equal the one every region on this thread was lifted under.
    pub fn new(config: SideStackConfig) -> Self {
        let layout = Self::layout(config);
        // SAFETY: the layout is not empty, as a stack has at least one pair.
        let memory = unsafe { alloc(layout) };
        let pairs = NonNull::new(memory.cast()).unwrap_or_else(|| handle_alloc_error(layout));
        let mut stack = Self { pairs, config };
        stack.clear();
        stack
    }

    fn layout(config: SideStackConfig) -> Layout {
        let bytes = config.bytes() as usize;
        Layout::from_size_align(bytes, bytes).expect("a power of two of 32-bit count fits")
    }

    pub fn config(&self) -> SideStackConfig {
        self.config
    }

    /// For `ctx.side_stack`, on a thread's outermost entry. Any pair would do.
    pub fn start(&self) -> u64 {
        self.pairs.as_ptr() as u64
    }

    /// Forgets every pair, so nothing here leads to code about to be unmapped. Call it on
    /// the owning thread, outside lifted code.
    pub fn clear(&mut self) {
        for i in 0..self.config.entries as usize {
            // SAFETY: `i` is in bounds, and the owner is not in lifted code.
            unsafe { self.pairs.add(i).write(SideStackEntry::EMPTY) };
        }
    }

    /// The pair at `top`.
    ///
    /// # Panics
    ///
    /// If `top` is not a pair of this stack.
    pub fn pair_at(&self, top: u64) -> SideStackEntry {
        let offset = top.wrapping_sub(self.start());
        assert!(
            offset < self.config.bytes() && offset.is_multiple_of(PAIR_SIZE),
            "{top:#x} is not a pair of this side stack"
        );
        // SAFETY: in bounds, and initialized by `new`.
        unsafe { self.pairs.add((offset / PAIR_SIZE) as usize).read() }
    }

    /// Records in `top` a call the host performed for the guest.
    pub fn push_empty(&mut self, top: &mut u64) {
        *top = self.config.step(*top, -(PAIR_SIZE as i64));
        let offset = top.wrapping_sub(self.start());
        assert!(offset < self.config.bytes(), "the top is in another stack");
        // SAFETY: in bounds.
        unsafe {
            self.pairs
                .add((offset / PAIR_SIZE) as usize)
                .write(SideStackEntry::EMPTY)
        };
    }

    /// Records in `top` a return the host performed for the guest.
    pub fn pop(&self, top: &mut u64) {
        *top = self.config.step(*top, PAIR_SIZE as i64);
    }
}

impl Drop for SideStack {
    fn drop(&mut self) {
        // SAFETY: allocated by `new` with the same layout.
        unsafe { dealloc(self.pairs.as_ptr().cast(), Self::layout(self.config)) };
    }
}
