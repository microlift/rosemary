//! What the host kernel says, in host-neutral terms.
//!
//! Linux keeps this in `/proc` and `/sys`, FreeBSD behind `sysctl(KERN_PROC)`,
//! macOS behind `libproc` and Mach. Everything above this crate asks the same
//! questions and gets the same types back; the per-host spelling lives in
//! [`sys`] and nowhere else.
//!
//! The rule every backend keeps: never invent a measurement. A host that cannot
//! say something leaves it zero or `None`, and one that cannot see a process at
//! all answers `None` for it.
//!
//! * [`process`] - another process's record, usage and threads, and this
//!   process's own descriptors, mappings, audit ids and name.
//! * [`system`] - the machine: memory, CPU ticks, cores, the CPU's name.
//! * [`files`] - what a process has open, mapped and works in.
//! * [`socket`] - who is on the other end of a Unix socket.
//! * [`net`] - network interfaces, their link types, and the route out.
//! * [`errno`] - this thread's `errno` slot.
//! * [`xattr`] - extended attributes by descriptor or path.
//! * [`fd`] - a path that reaches what a descriptor has open.
//! * [`sandbox`] - confining a process by a sandbox profile.
//! * [`signal`] - what the kernel hands a signal handler.
//! * [`fp`] - this thread's floating-point modes and sticky exception flags.
//! * [`memory`] - copies of this process's memory that fail instead of faulting,
//!   and anonymous shared-memory objects.
//! * [`ordering`] - whether this thread runs under x86's memory model in hardware.

pub mod errno;
pub mod fd;
pub mod files;
pub mod fp;
pub mod fs;
pub mod memory;
pub mod net;
pub mod ordering;
pub mod process;
pub mod sandbox;
pub mod signal;
pub mod socket;
pub mod system;
pub mod xattr;

mod sys;
