//! System V semaphore control. `semget` and `semop` take the same words on
//! every host; `semctl`'s commands and `struct semid_ds` do not.

use std::ffi::c_int;

/// `semctl`'s commands, from `<sys/ipc.h>` and `<sys/sem.h>`.
pub mod command {
    use std::ffi::c_int;

    pub const IPC_RMID: c_int = 0;
    pub const IPC_SET: c_int = 1;
    pub const IPC_STAT: c_int = 2;
    pub const GETNCNT: c_int = 3;
    pub const GETPID: c_int = 4;
    pub const GETVAL: c_int = 5;
    pub const GETALL: c_int = 6;
    pub const GETZCNT: c_int = 7;
    pub const SETVAL: c_int = 8;
    pub const SETALL: c_int = 9;
}

/// Whether `cmd` reads the `union semun` argument.
fn takes_argument(cmd: c_int) -> bool {
    use command::*;
    matches!(cmd, IPC_STAT | IPC_SET | GETALL | SETALL | SETVAL)
}

/// `int semctl(int semid, int semnum, int cmd, ...)`, the optional argument
/// being a word that is only read for the commands that take one.
///
/// # Safety
///
/// `arg` is what `cmd` asks for: a value, or a pointer to Darwin's structure.
pub unsafe extern "C" fn semctl(semid: c_int, semnum: c_int, cmd: c_int, arg: usize) -> c_int {
    let arg = if takes_argument(cmd) { arg } else { 0 };
    // SAFETY: by contract.
    unsafe { host::semctl(semid, semnum, cmd, arg) }
}

/// Darwin's numbers and structures are this host's own.
#[cfg(target_os = "macos")]
mod host {
    pub use libc::semctl;
}

/// Windows has no such semaphores; the call says so.
#[cfg(windows)]
mod host {
    pub use libc::semctl;
}

#[cfg(not(any(target_os = "macos", windows)))]
mod host {
    use std::ffi::c_int;

    use super::command;

    /// `struct ipc_perm`
    #[repr(C, packed(4))]
    #[derive(Clone, Copy, Default)]
    pub struct IpcPerm {
        pub uid: u32,
        pub gid: u32,
        pub cuid: u32,
        pub cgid: u32,
        pub mode: u16,
        pub seq: u16,
        pub key: i32,
    }

    /// `struct __semid_ds_new`
    #[repr(C, packed(4))]
    #[derive(Clone, Copy, Default)]
    pub struct SemidDs {
        pub perm: IpcPerm,
        pub base: i32,
        pub nsems: u16,
        pub otime: i64,
        pub pad1: i32,
        pub ctime: i64,
        pub pad2: i32,
        pub pad3: [i32; 4],
    }

    const _: () = assert!(size_of::<SemidDs>() == 72);

    /// The commands `libc` declares on Linux and not on FreeBSD, whose numbers
    /// are 4.4BSD's and so Darwin's.
    #[cfg(target_os = "freebsd")]
    use super::command as sem;
    #[cfg(not(target_os = "freebsd"))]
    use libc as sem;

    fn to_host_command(cmd: c_int) -> Option<c_int> {
        Some(match cmd {
            command::IPC_RMID => libc::IPC_RMID,
            command::IPC_SET => libc::IPC_SET,
            command::IPC_STAT => libc::IPC_STAT,
            command::GETNCNT => sem::GETNCNT,
            command::GETPID => sem::GETPID,
            command::GETVAL => sem::GETVAL,
            command::GETALL => sem::GETALL,
            command::GETZCNT => sem::GETZCNT,
            command::SETVAL => sem::SETVAL,
            command::SETALL => sem::SETALL,
            _ => return None,
        })
    }

    fn to_darwin(host: &libc::semid_ds) -> SemidDs {
        let perm = &host.sem_perm;
        #[cfg(target_os = "freebsd")]
        let (seq, key) = (perm.seq, perm.key);
        #[cfg(not(target_os = "freebsd"))]
        let (seq, key) = (perm.__seq, perm.__key);
        SemidDs {
            perm: IpcPerm {
                uid: perm.uid,
                gid: perm.gid,
                cuid: perm.cuid,
                cgid: perm.cgid,
                mode: perm.mode as u16,
                seq: seq as u16,
                key: key as i32,
            },
            nsems: host.sem_nsems as u16,
            otime: host.sem_otime as i64,
            ctime: host.sem_ctime as i64,
            ..SemidDs::default()
        }
    }

    pub unsafe fn semctl(semid: c_int, semnum: c_int, cmd: c_int, arg: usize) -> c_int {
        let Some(host_cmd) = to_host_command(cmd) else {
            crate::errno::set(libc::EINVAL);
            return -1;
        };
        if !matches!(cmd, command::IPC_STAT | command::IPC_SET) {
            // SAFETY: a value, or an array of `unsigned short` on every host.
            return unsafe { libc::semctl(semid, semnum, host_cmd, arg) };
        }
        if arg == 0 {
            crate::errno::set(libc::EFAULT);
            return -1;
        }
        // SAFETY: every field is an integer.
        let mut host: libc::semid_ds = unsafe { std::mem::zeroed() };
        if cmd == command::IPC_SET {
            // SAFETY: the caller's structure. The kernel reads these three only.
            let guest = unsafe { (arg as *const SemidDs).read_unaligned() };
            host.sem_perm.uid = guest.perm.uid;
            host.sem_perm.gid = guest.perm.gid;
            host.sem_perm.mode = guest.perm.mode as _;
        }
        // SAFETY: a live structure of this host's own.
        let result = unsafe { libc::semctl(semid, semnum, host_cmd, &raw mut host) };
        if result >= 0 && cmd == command::IPC_STAT {
            // SAFETY: the caller's structure, to be filled in.
            unsafe { (arg as *mut SemidDs).write_unaligned(to_darwin(&host)) };
        }
        result
    }
}

#[cfg(not(target_os = "macos"))]
crate::stack_args! {
    darwin_semctl = semctl, 3, 1;
}

#[cfg(not(target_os = "macos"))]
exports::exports! {
    functions in crate::library::SYSTEM_KERNEL {
        "semctl" => darwin_semctl,
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::command::*;
    use super::*;

    /// A set of one semaphore, removed when dropped.
    struct Set(c_int);

    impl Set {
        /// `None` where the sandbox refuses System V semaphores.
        fn new() -> Option<Self> {
            // SAFETY: no pointers.
            let id = unsafe { libc::semget(libc::IPC_PRIVATE, 1, libc::IPC_CREAT | 0o600) };
            let set = (id >= 0).then_some(Self(id))?;
            (set.control(SETVAL, 0) == 0).then_some(set)
        }

        fn control(&self, cmd: c_int, arg: usize) -> c_int {
            // SAFETY: the tests pass what each command takes.
            unsafe { semctl(self.0, 0, cmd, arg) }
        }
    }

    impl Drop for Set {
        fn drop(&mut self) {
            self.control(IPC_RMID, 0);
        }
    }

    #[test]
    fn darwin_commands_set_and_read_a_semaphore() {
        let Some(set) = Set::new() else { return };
        assert_eq!(set.control(SETVAL, 7), 0);
        assert_eq!(set.control(GETVAL, 0), 7);
        assert_eq!(set.control(GETNCNT, 0), 0);
        assert_eq!(set.control(GETZCNT, 0), 0);
        let mut values = [3u16];
        assert_eq!(set.control(SETALL, values.as_ptr() as usize), 0);
        values = [0];
        assert_eq!(set.control(GETALL, values.as_mut_ptr() as usize), 0);
        assert_eq!(values, [3]);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_set_is_described_in_darwins_layout() {
        let Some(set) = Set::new() else { return };
        let mut ds = host::SemidDs::default();
        let at = &raw mut ds as usize;
        assert_eq!(set.control(IPC_STAT, at), 0);
        assert_eq!({ ds.nsems }, 1);
        assert_eq!({ ds.perm.mode } & 0o777, 0o600);
        // SAFETY: no arguments.
        assert_eq!({ ds.perm.uid }, unsafe { libc::geteuid() });

        ds.perm.mode = 0o640;
        assert_eq!(set.control(IPC_SET, at), 0);
        assert_eq!(set.control(IPC_STAT, at), 0);
        assert_eq!({ ds.perm.mode } & 0o777, 0o640);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_command_darwin_lacks_is_refused() {
        let Some(set) = Set::new() else { return };
        assert_eq!(set.control(SETALL + 1, 0), -1);
    }
}
