//! The guest entries live on a thread, and how `longjmp` leaves the inner ones.
//!
//! A callback the host called, or a signal handler that interrupted a host call, runs in
//! an entry of its own, with host frames between it and the guest code further out. A
//! jump to that code abandons them, as it does on Darwin: the comparator's `qsort`, or
//! the `read` a handler interrupted, never returns.
//!
//! The runtime's own frames among them do not unwind either. What they own is leaked, and
//! [`run`] puts back the thread's state that they would have.
//!
//! FIXME (ACCURACY): floating-point exceptions an arm64 guest raised in translated code
//! that called the host inline, and had not published yet, are lost with it. So are those
//! of the code further out, if the jump lands in the first region the entry ran.

use std::cell::Cell;

use crate::guest::{Guest, GuestContext};
use crate::landing::{self, Point};
use crate::thread::ThreadState;

/// One entry into guest code, for as long as it runs.
pub(crate) struct Entry {
    point: Point,
    id: u64,
    ctx: *mut dyn GuestContext,
    /// The entry this one is nested in, or null.
    outer: *mut Entry,
}

/// The innermost live [`Entry`] on a thread.
pub(crate) struct Entries(Cell<*mut Entry>);

/// Withdraws an entry however it ends.
struct Withdraw<'a> {
    entries: &'a Entries,
    outer: *mut Entry,
}

impl Drop for Withdraw<'_> {
    fn drop(&mut self) {
        self.entries.0.set(self.outer);
    }
}

impl Entries {
    pub const fn new() -> Self {
        Entries(Cell::new(std::ptr::null_mut()))
    }

    /// The live entry whose identity ends in `id`, of which a `jmp_buf` keeps the low half.
    fn find(&self, id: u32) -> Option<*mut Entry> {
        let mut at = self.0.get();
        while !at.is_null() {
            // SAFETY: an entry is withdrawn before its frame ends.
            let entry = unsafe { &*at };
            if entry.id as u32 == id {
                return Some(at);
            }
            at = entry.outer;
        }
        None
    }

    /// Leave every entry inside the one `id` names, which continues from what `load`
    /// makes of its registers. Returns only if there is no such entry.
    pub fn jump(&self, id: u32, load: impl FnOnce(&mut dyn GuestContext)) {
        let Some(entry) = self.find(id) else {
            return;
        };
        // SAFETY: the entry is live, and suspended in a host call that will not return, so
        // nothing else uses its context. It is on this thread, as `Entries` is.
        unsafe {
            load(&mut *(*entry).ctx);
            landing::landed(&raw mut (*entry).point)
        }
    }
}

/// Run `body` on `ctx` as the innermost entry of `state`, and again each time a
/// [`jump`](Entries::jump) ends it early.
pub(crate) fn run<C: Guest, R>(
    state: &ThreadState,
    ctx: &mut C,
    mut body: impl FnMut(&mut C) -> R,
) -> R {
    let ctx: *mut C = ctx;
    let entries = state.entries();
    let withdraw = Withdraw {
        entries,
        outer: entries.0.get(),
    };
    let mut entry = Entry {
        point: Point::new(),
        id: state.entry(),
        ctx,
        outer: withdraw.outer,
    };
    let entry = &raw mut entry;
    let (depth, fault) = (state.depth.get(), state.landing.get());
    loop {
        entries.0.set(entry);
        let mut result = None;
        // SAFETY: `entry` outlives the call and is withdrawn after it. The frames skipped
        // are those of a host call the guest made: see the module's note.
        unsafe {
            landing::returns(&raw mut (*entry).point, || result = Some(body(&mut *ctx)));
        }
        if let Some(result) = result {
            return result;
        }
        // SAFETY: as above.
        state.leave(unsafe { (*entry).id });
        state.restore_context(ctx as usize as u64);
        state.depth.set(depth);
        state.landing.set(fault);
        // The host call it was in is over.
        state.signals().enter_guest();
        // SAFETY: nothing else uses the context until the next `body`.
        state.rsp.set(unsafe { (*ctx).sp() });
    }
}
