//! The stacks of threads that run on another than the one the host started them on.
//!
//! Looked up without a lock: a collector asks for these with every other thread
//! suspended, wherever each happened to be.

use std::ops::Range;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

/// No `pthread_t` is either of these.
const FREE: u64 = 0;
const CLAIMED: u64 = u64::MAX;

struct Entry {
    /// Changes whenever another thread or range moves in.
    tenancy: AtomicU64,
    thread: AtomicU64,
    start: AtomicU64,
    end: AtomicU64,
    next: *const Entry,
}

/// Entries are reused but never freed, so following the list needs no lock.
pub(super) struct Stacks {
    first: AtomicPtr<Entry>,
    /// How often a thread has gone from one entry to another. A lookup may pass the new
    /// one too early and the old one too late, and this tells it so.
    moves: AtomicU64,
}

impl Stacks {
    pub(super) const fn new() -> Self {
        Self {
            first: AtomicPtr::new(std::ptr::null_mut()),
            moves: AtomicU64::new(0),
        }
    }

    fn entries(&self) -> impl Iterator<Item = &Entry> {
        // SAFETY: every pointer in the list is a leaked entry's, or null.
        let mut at = unsafe { self.first.load(Ordering::Acquire).as_ref() };
        std::iter::from_fn(move || {
            let entry = at?;
            // SAFETY: as above.
            at = unsafe { entry.next.as_ref() };
            Some(entry)
        })
    }

    fn claim(&self) -> &Entry {
        let free = self.entries().find(|entry| {
            entry
                .thread
                .compare_exchange(FREE, CLAIMED, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        });
        if let Some(entry) = free {
            return entry;
        }
        let entry = Box::leak(Box::new(Entry {
            tenancy: AtomicU64::new(0),
            thread: AtomicU64::new(CLAIMED),
            start: AtomicU64::new(0),
            end: AtomicU64::new(0),
            next: std::ptr::null(),
        }));
        let mut head = self.first.load(Ordering::Acquire);
        loop {
            entry.next = head;
            match self
                .first
                .compare_exchange(head, entry, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return entry,
                Err(now) => head = now,
            }
        }
    }

    /// Record `stack` as `thread`'s. Only `thread` itself may call this.
    pub(super) fn set(&self, thread: u64, stack: Range<u64>) {
        let entry = self.claim();
        entry.tenancy.fetch_add(1, Ordering::AcqRel);
        entry.start.store(stack.start, Ordering::Release);
        entry.end.store(stack.end, Ordering::Release);
        // Published before the old one goes, and counted in between: a lookup that finds
        // neither then finds this changed.
        entry.thread.store(thread, Ordering::Release);
        self.moves.fetch_add(1, Ordering::AcqRel);
        self.retire(thread, Some(entry));
    }

    /// Undo [`Self::set`]. Only `thread` itself may call this.
    pub(super) fn forget(&self, thread: u64) {
        self.retire(thread, None);
    }

    fn retire(&self, thread: u64, kept: Option<&Entry>) {
        for entry in self.entries() {
            if entry.thread.load(Ordering::Acquire) == thread
                && !kept.is_some_and(|kept| std::ptr::eq(kept, entry))
            {
                entry.thread.store(FREE, Ordering::Release);
            }
        }
    }

    pub(super) fn get(&self, thread: u64) -> Option<Range<u64>> {
        'again: loop {
            let moves = self.moves.load(Ordering::Acquire);
            for entry in self.entries() {
                // Read before the thread, so that a match belongs to this tenancy.
                let tenancy = entry.tenancy.load(Ordering::Acquire);
                if entry.thread.load(Ordering::Acquire) != thread {
                    continue;
                }
                let stack = entry.start.load(Ordering::Acquire)..entry.end.load(Ordering::Acquire);
                if entry.tenancy.load(Ordering::Acquire) != tenancy {
                    // Somebody else made progress, so this ends.
                    continue 'again;
                }
                return Some(stack);
            }
            if self.moves.load(Ordering::Acquire) == moves {
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stack_is_found_until_it_is_forgotten() {
        let stacks = Stacks::new();
        assert_eq!(stacks.get(1), None);
        stacks.set(1, 10..20);
        stacks.set(2, 30..40);
        stacks.set(1, 50..60);
        assert_eq!(stacks.get(1), Some(50..60));
        assert_eq!(stacks.get(2), Some(30..40));
        stacks.forget(1);
        assert_eq!(stacks.get(1), None);
        assert_eq!(stacks.get(2), Some(30..40));
    }

    #[test]
    fn a_thread_stopped_while_it_records_a_stack_holds_up_no_lookup() {
        let stacks = Stacks::new();
        stacks.set(1, 10..20);
        // What a thread suspended half way through `set` leaves.
        stacks.claim();
        assert_eq!(stacks.get(1), Some(10..20));
        stacks.set(2, 30..40);
        assert_eq!(stacks.get(2), Some(30..40));
    }

    #[test]
    fn a_lookup_never_mixes_two_stacks() {
        const ROUNDS: u64 = 200_000;
        let stacks = Stacks::new();
        stacks.set(1, 0..1);
        std::thread::scope(|scope| {
            scope.spawn(|| (0..ROUNDS).for_each(|n| stacks.set(1, n..n + 1)));
            for _ in 0..ROUNDS {
                let stack = stacks.get(1).expect("always recorded");
                assert_eq!(stack.end - stack.start, 1);
            }
        });
    }
}
