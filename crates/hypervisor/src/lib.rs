//! An experimental Hypervisor.framework companion for Rosemary.
//!
//! A thin XNU-like kernel runs guest code at EL0 in a VM whose address space
//! it owns, forwarding most syscalls to the host. Owning the address space
//! frees the low 4 GiB for 32-bit guests and lets the vCPU run with a TSO
//! memory model and a 4 KiB granule. See `docs/design/hypervisor-companion.md`.
//!
//! Only arm64 macOS hosts have Hypervisor.framework; elsewhere this crate is empty.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

pub mod amfi;
pub mod arm;
mod dtrace;
pub mod exec;
pub mod fd;
mod forward;
mod frame;
pub mod hvf;
mod iokit;
pub mod kernel;
mod kevent;
mod locks;
mod mac;
mod mach_msg;
#[allow(dead_code)]
#[path = "../../darwin/src/syscall/numbers.rs"]
mod numbers;
pub mod phys;
mod pool;
pub mod process;
mod reclaim;
pub mod relay;
mod signal;
mod slide;
pub mod space;
mod stacks;
mod stats;
pub mod stub;
mod suspend;
mod sync;
mod syscall;
mod sysv;
mod task_port;
mod thread;
pub mod vcpu;
mod vectors;
mod vm;
mod watch;
mod workloop;
pub mod workq;
