//! Keeping this runtime's own state usable in the child of a guest's `fork`.
//!
//! The child has only the thread that forked. A lock any other thread held at that
//! moment stays held in the child for ever, and Darwin's libdispatch, which parks a
//! contended Rust lock, traps outright when one is waited on there. So before the
//! fork the forking thread takes every lock this runtime's background work and code
//! cache take, waiting for whatever holds them to finish, and lets them go on both
//! sides afterwards.
//!
//! The child also stays on its one thread as far as this runtime is concerned: any
//! contended lock there would trap in libdispatch for the same reason, so it starts
//! no workers of its own.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

use microlift::runtime::arena::{self, CodeArena};

/// Set in the child of a fork.
static IN_CHILD: AtomicBool = AtomicBool::new(false);

/// Whether this process is the child of a fork, where this runtime starts no thread.
pub fn in_child() -> bool {
    IN_CHILD.load(Ordering::Relaxed)
}

/// What the forking thread holds from just before the fork to just after it.
struct Held {
    prelift: crate::prelift::ForkHold,
    cache: Option<crate::cache::ForkHold>,
    fault: crate::fault::ForkHold,
    mapping: std::sync::RwLockWriteGuard<'static, ()>,
    profile: crate::aot::profile::ForkHold,
    arena: arena::ForkHold<'static>,
}

thread_local! {
    static HELD: RefCell<Option<Held>> = const { RefCell::new(None) };
}

extern "C" fn before_fork() {
    // Workers first: a job they finish may need the cache's locks.
    let prelift = crate::prelift::hold_for_fork();
    let cache = crate::thunk::published().map(|vm| vm.hold_cache_for_fork());
    let fault = crate::fault::hold_for_fork();
    let mapping = crate::aot::hold_for_fork();
    let profile = crate::aot::profile::hold_for_fork();
    // Last: whatever compiles takes this under the locks above.
    let arena = CodeArena::global().hold_for_fork();
    HELD.with(|held| {
        *held.borrow_mut() = Some(Held {
            prelift,
            cache,
            fault,
            mapping,
            profile,
            arena,
        })
    });
}

fn release(in_child: bool) {
    let Some(held) = HELD.with(|held| held.borrow_mut().take()) else {
        return;
    };
    held.arena.release(in_child);
    drop(held.profile);
    drop(held.mapping);
    drop(held.fault);
    if let Some(cache) = held.cache {
        cache.release(in_child);
    }
    held.prelift.release(in_child);
}

extern "C" fn after_fork_in_parent() {
    release(false);
}

extern "C" fn after_fork_in_child() {
    IN_CHILD.store(true, Ordering::Relaxed);
    release(true);
}

/// Registers the fork handlers, once.
pub fn guard() {
    static REGISTERED: std::sync::Once = std::sync::Once::new();
    REGISTERED.call_once(|| {
        // SAFETY: three functions that live as long as the process.
        unsafe {
            libc::pthread_atfork(
                Some(before_fork),
                Some(after_fork_in_parent),
                Some(after_fork_in_child),
            )
        };
    });
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn code_a_child_writes_stays_out_of_its_parent() {
        const LEN: usize = 64;
        const CHILDS: u8 = 0xcc;
        guard();
        let arena = CodeArena::global();
        arena.code(LEN, LEN).unwrap();
        // SAFETY: the child only writes code memory and exits.
        let child = unsafe { libc::fork() };
        if child == 0 {
            let written = arena
                .code(LEN, LEN)
                .map(|span| arena.write(span, |bytes| bytes.fill(CHILDS)));
            // SAFETY: ends the child without running the test harness's exit handlers.
            unsafe { libc::_exit(i32::from(written.is_err())) };
        }
        assert!(child > 0);
        let mut status = 0;
        // SAFETY: waits for the child just forked.
        assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
        assert_eq!(status, 0);
        let span = arena.code(LEN, LEN).unwrap();
        // SAFETY: the arena's readable memory, handed to this test alone.
        let bytes = unsafe { std::slice::from_raw_parts(span.exec, LEN) };
        assert!(bytes.iter().all(|&byte| byte != CHILDS));
    }
}
