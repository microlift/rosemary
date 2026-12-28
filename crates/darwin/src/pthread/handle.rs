//! The `pthread_t` a guest holds.
//!
//! A Darwin `pthread_t` points at a `struct _opaque_pthread_t`, and guest code
//! writes into it inline: `pthread_cleanup_push` is a macro that stores its
//! handler record at offset 8, `__cleanup_stack`. The host's own `pthread_t` is
//! glibc's thread control block, whose offset 8 is the DTV pointer, so handing
//! that out lets a cleanup handler replace it - and the next dynamic TLS access
//! on the thread (a GL driver's, say) reads through a stack frame. Each host
//! thread therefore gets a block of Darwin's size for the guest to hold, and
//! every call that takes a `pthread_t` maps it back first.
//!
//! As in libpthread, the block also holds the thread's TSD array, the one its
//! thread pointer addresses: Mono, for one, reads another thread's
//! thread-specific data at `pthread_t + TSD_OFFSET + key * 8`.

#[cfg(not(target_os = "macos"))]
mod imp {
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, LazyLock, Mutex};

    /// `sizeof(struct _opaque_pthread_t)`.
    pub const SIZE: usize = 8192;

    /// `_PTHREAD_STRUCT_DIRECT_TSD_OFFSET`: where `struct _pthread` keeps `tsd`.
    pub const TSD_OFFSET: usize = 0xe0;

    const WORDS: usize = SIZE / 8;

    /// `_PTHREAD_SIG`, which `__sig` holds for a live thread.
    const SIG: u64 = 0x5448_5244;

    /// `__cleanup_stack`, the word the cleanup macros write.
    const CLEANUP_STACK: usize = 1;

    struct Block {
        guest: u64,
        canceled: Arc<AtomicBool>,
    }

    #[derive(Default)]
    struct Maps {
        /// Host `pthread_t` to the block issued for it.
        by_host: HashMap<u64, Block>,
        /// The reverse.
        by_guest: HashMap<u64, u64>,
    }

    static MAPS: LazyLock<Mutex<Maps>> = LazyLock::new(Mutex::default);

    thread_local! {
        /// This thread's block, so `pthread_self` takes no lock once it is known:
        /// a guest calls it from signal handlers too.
        static SELF: Cell<u64> = const { Cell::new(0) };
    }

    /// The block standing for `host`, issued on first sight.
    ///
    /// Blocks are never freed. glibc reuses a finished thread's control block for
    /// a new thread, so the set of hosts - and of blocks - stays as small as the
    /// number of threads ever alive at once.
    pub fn for_host(host: u64) -> u64 {
        let mut maps = MAPS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(block) = maps.by_host.get(&host) {
            return block.guest;
        }
        let mut block = vec![0u64; WORDS].into_boxed_slice();
        block[0] = SIG;
        let guest = Box::leak(block).as_mut_ptr() as u64;
        maps.by_host.insert(
            host,
            Block {
                guest,
                canceled: Arc::default(),
            },
        );
        maps.by_guest.insert(guest, host);
        guest
    }

    /// The host thread `guest` stands for. A value this module never issued is
    /// taken to be a host handle already, which is what one from before this
    /// module existed - or from a host library - is.
    pub fn host_of(guest: u64) -> u64 {
        let maps = MAPS.lock().unwrap_or_else(|e| e.into_inner());
        maps.by_guest.get(&guest).copied().unwrap_or(guest)
    }

    /// Calls `f` with every block issued so far, live thread or not, while no new
    /// block can be issued.
    pub fn for_each_block(mut f: impl FnMut(u64)) {
        let maps = MAPS.lock().unwrap_or_else(|e| e.into_inner());
        maps.by_guest.keys().for_each(|&guest| f(guest));
    }

    /// The calling thread's block.
    pub fn current() -> u64 {
        let cached = SELF.with(Cell::get);
        if cached != 0 {
            return cached;
        }
        // SAFETY: always callable; the handle is pointer-sized.
        let host: u64 = unsafe { core::mem::transmute_copy(&libc::pthread_self()) };
        let guest = for_host(host);
        SELF.with(|s| s.set(guest));
        guest
    }

    /// Start the calling thread with a clean block. A reused block still holds
    /// the last thread's handler chain if that thread exited inside one.
    pub fn begin() {
        let guest = current();
        let host = super::super::thread_bits(unsafe { libc::pthread_self() });
        let mut maps = MAPS.lock().unwrap_or_else(|e| e.into_inner());
        let block = maps.by_host.get_mut(&host).unwrap();
        // A joiner may still hold the previous occupant's result.
        if let Some(flag) = Arc::get_mut(&mut block.canceled) {
            *flag.get_mut() = false;
        } else {
            block.canceled = Arc::default();
        }
        // SAFETY: a block `for_host` leaked, `WORDS` long.
        unsafe { (guest as *mut u64).add(CLEANUP_STACK).write(0) };
    }

    pub fn cancellation(host: u64) -> Option<Arc<AtomicBool>> {
        let maps = MAPS.lock().unwrap_or_else(|e| e.into_inner());
        maps.by_host
            .get(&host)
            .map(|block| Arc::clone(&block.canceled))
    }

    pub unsafe extern "C" fn cancel_cleanup(_: *mut libc::c_void) {
        let host = super::super::thread_bits(unsafe { libc::pthread_self() });
        if let Some(flag) = cancellation(host) {
            flag.store(true, Ordering::Release);
        }
        // The Darwin cleanup macros link records in the synthetic pthread_t.
        #[repr(C)]
        struct Handler {
            routine: unsafe extern "C" fn(*mut libc::c_void),
            arg: *mut libc::c_void,
            next: *mut Handler,
        }
        let head = unsafe { (current() as *mut *mut Handler).add(CLEANUP_STACK) };
        unsafe {
            while let Some(handler) = head.read().as_ref() {
                head.write(handler.next);
                crate::call_as_darwin!((handler.routine)(handler.arg));
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub use imp::{SIZE, TSD_OFFSET, for_each_block};
#[cfg(not(target_os = "macos"))]
pub(super) use imp::{cancel_cleanup, cancellation};

#[cfg(target_os = "macos")]
mod imp {
    pub fn for_host(host: u64) -> u64 {
        host
    }

    pub fn host_of(guest: u64) -> u64 {
        guest
    }

    pub fn current() -> u64 {
        // SAFETY: always callable; the handle is pointer-sized.
        unsafe { core::mem::transmute_copy(&libc::pthread_self()) }
    }

    pub fn begin() {}
}

pub use imp::{begin, current, for_host, host_of};

/// `pthread_t pthread_self(void)`.
pub unsafe extern "C" fn pthread_self() -> u64 {
    super::register_current();
    current()
}

/// `int pthread_equal(pthread_t, pthread_t)`, over the threads the two stand for
/// so a host handle and the block issued for it agree.
pub unsafe extern "C" fn pthread_equal(a: u64, b: u64) -> i32 {
    i32::from(host_of(a) == host_of(b))
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::*;

    /// Windows' handle is a number and not a pointer to anything.
    #[test]
    #[cfg(unix)]
    fn a_cleanup_push_through_pthread_self_leaves_the_host_thread_alone() {
        // SAFETY: always callable; the handle is pointer-sized.
        let host: u64 = unsafe { core::mem::transmute_copy(&libc::pthread_self()) };
        // SAFETY: plain calls.
        let guest = unsafe { pthread_self() };
        assert_ne!(guest, host, "the guest must not hold glibc's control block");
        let dtv = unsafe { (host as *const u64).add(1).read() };
        // What `pthread_cleanup_push` expands to.
        let mut record = [0u64; 3];
        unsafe { (guest as *mut u64).add(1).write(record.as_mut_ptr() as u64) };
        assert_eq!(unsafe { (host as *const u64).add(1).read() }, dtv);
        unsafe { (guest as *mut u64).add(1).write(0) };
    }

    #[test]
    fn a_block_maps_back_to_its_thread() {
        let guest = current();
        // SAFETY: always callable; the handle is pointer-sized.
        let host: u64 = unsafe { core::mem::transmute_copy(&libc::pthread_self()) };
        assert_eq!(host_of(guest), host);
        assert_eq!(for_host(host), guest);
        assert_eq!(unsafe { pthread_equal(guest, host) }, 1);
        let other = std::thread::spawn(current)
            .join()
            .expect("the thread finishes");
        assert_eq!(unsafe { pthread_equal(guest, other) }, 0);
    }
}
