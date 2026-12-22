//! Memory EL1 and the host share: each guest thread's registers while it is
//! out of guest code, and how many TLB invalidations are in flight.
//!
//! The vectors store every register EL0 can see here before they exit and
//! load them again on the way back, so the host reads and writes plain
//! memory where Hypervisor.framework takes a call per register.

use core::cell::Cell;
use core::mem::{offset_of, size_of};
use core::ptr::NonNull;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;

use crate::arm::kernel_half;
use crate::hvf::HV_SIMD_FP_REGS;
use crate::space::{Fault, GuestSpace, KERNEL_BASE, StaleTlb};

/// Past this many pages, invalidating the whole TLB is cheaper.
pub const MAX_PAGE_INVALIDATIONS: usize = 64;
/// [`Frame::invalidate`]: drop every translation rather than listed pages.
/// Negative, which is how the vectors tell it from a count.
const INVALIDATE_ALL: i64 = -1;

/// Where frames start in the kernel half, after the vectors. [`Shared`] takes the
/// first one's place.
const SHARED_VA: u64 = KERNEL_BASE + kernel_half::PAGE_SIZE;
const FRAMES_PER_PAGE: u64 = kernel_half::PAGE_SIZE / size_of::<Frame>() as u64;

/// One guest thread's frame. `SP_EL1` points at it whenever its vCPU is in EL0.
/// The vectors know this layout.
#[repr(C, align(2048))]
pub struct Frame {
    pub x: [Cell<u64>; 31],
    pub sp: Cell<u64>,
    pub pc: Cell<u64>,
    pub cpsr: Cell<u64>,
    pub esr: Cell<u64>,
    pub far: Cell<u64>,
    pub fpsr: Cell<u64>,
    pub fpcr: Cell<u64>,
    pub tpidr: Cell<u64>,
    pub tpidrro: Cell<u64>,
    pub q: [Cell<u128>; HV_SIMD_FP_REGS as usize],
    /// What EL1 invalidates before it returns to EL0: a number of `pages`,
    /// [`INVALIDATE_ALL`], or 0. EL1 clears it once every vCPU is done.
    invalidate: Cell<i64>,
    /// Nonzero to exit to the host after `invalidate`, not return to EL0.
    exit_after: Cell<u64>,
    /// Where EL1 finds [`Shared`].
    shared: Cell<u64>,
    /// `tlbi` operands.
    pages: [Cell<u64>; MAX_PAGE_INVALIDATIONS],
}

/// x30, with SP after it.
pub const LR: usize = offset_of!(Frame, x) + 30 * 8;
pub const PC: usize = offset_of!(Frame, pc);
pub const ESR: usize = offset_of!(Frame, esr);
pub const FPSR: usize = offset_of!(Frame, fpsr);
pub const TPIDR: usize = offset_of!(Frame, tpidr);
pub const Q: usize = offset_of!(Frame, q);
pub const INVALIDATE: usize = offset_of!(Frame, invalidate);
pub const EXIT_AFTER: usize = offset_of!(Frame, exit_after);
pub const SHARED: usize = offset_of!(Frame, shared);
pub const PAGES: usize = offset_of!(Frame, pages);

// The vectors store and load these in pairs.
const _: () = {
    assert!(offset_of!(Frame, x) == 0);
    assert!(offset_of!(Frame, sp) == LR + 8);
    assert!(offset_of!(Frame, cpsr) == PC + 8);
    assert!(offset_of!(Frame, far) == ESR + 8);
    assert!(offset_of!(Frame, fpcr) == FPSR + 8);
    assert!(offset_of!(Frame, tpidrro) == TPIDR + 8);
    assert!(kernel_half::PAGE_SIZE.is_multiple_of(size_of::<Frame>() as u64));
};

impl Frame {
    /// Have EL1 broadcast `stale` on the way back to guest code, or, with
    /// `exit_after`, exit once it has.
    pub fn owe(&self, stale: &StaleTlb, exit_after: bool) {
        for (slot, &page) in self.pages.iter().zip(&stale.pages) {
            slot.set(page);
        }
        self.invalidate.set(if stale.all {
            INVALIDATE_ALL
        } else {
            stale.pages.len() as i64
        });
        self.exit_after.set(u64::from(exit_after));
    }

    /// Whether an invalidation EL1 was given is still to be done.
    pub fn owes(&self) -> bool {
        self.invalidate.get() != 0
    }

    /// Drop the invalidation EL1 was given and did not do.
    pub fn forget(&self) {
        self.invalidate.set(0);
        self.exit_after.set(0);
    }

    pub fn set_exit_after(&self, exit: bool) {
        self.exit_after.set(u64::from(exit));
    }
}

/// What every vCPU shares.
#[repr(C)]
struct Shared {
    /// Invalidations taken from a space and not finished. EL1 returns no vCPU
    /// to EL0 while there are any, since one may be for a change it relies on.
    in_flight: AtomicU64,
}

/// Mapped frames no thread uses, by EL1's address and the host's, and where
/// the next page of them goes.
struct Frames {
    free: Vec<(u64, usize)>,
    next: u64,
    shared: Option<&'static Shared>,
}

static FRAMES: Mutex<Frames> = Mutex::new(Frames {
    free: Vec::new(),
    next: SHARED_VA,
    shared: None,
});

impl Frames {
    /// Take a free frame's memory, mapping another page if there is none.
    fn take(&mut self, space: &mut GuestSpace) -> Result<(u64, NonNull<Frame>), Fault> {
        if self.free.is_empty() {
            let host = space.map_kernel_data(self.next)?.as_ptr() as usize;
            // The lowest is taken first.
            for at in (0..FRAMES_PER_PAGE)
                .rev()
                .map(|i| i * size_of::<Frame>() as u64)
            {
                self.free.push((self.next + at, host + at as usize));
            }
            self.next += kernel_half::PAGE_SIZE;
        }
        let (va, at) = self.free.pop().unwrap();
        Ok((va, NonNull::new(at as *mut Frame).unwrap()))
    }
}

/// A thread's own [`Frame`], which stays mapped for the next thread.
pub struct OwnFrame {
    va: u64,
    at: NonNull<Frame>,
    shared: &'static Shared,
}

impl OwnFrame {
    /// A zeroed frame. Every space shares the kernel half, so any will do.
    pub fn new(space: &mut GuestSpace) -> Result<Self, Fault> {
        let mut frames = FRAMES.lock().unwrap();
        let shared = match frames.shared {
            Some(shared) => shared,
            None => {
                let (va, at) = frames.take(space)?;
                assert_eq!(va, SHARED_VA);
                // SAFETY: zeroed pool memory that is never freed or moved, and
                // is reached only through atomics.
                *frames
                    .shared
                    .insert(unsafe { at.cast::<Shared>().as_ref() })
            }
        };
        let (va, at) = frames.take(space)?;
        // SAFETY: pool memory no other thread has; all zero is a valid frame.
        let frame = unsafe {
            at.write_bytes(0, 1);
            at.as_ref()
        };
        frame.shared.set(SHARED_VA);
        Ok(OwnFrame { va, at, shared })
    }

    /// Where EL1 finds it.
    pub fn va(&self) -> u64 {
        self.va
    }

    /// Invalidations in flight on any vCPU.
    pub fn in_flight(&self) -> &'static AtomicU64 {
        &self.shared.in_flight
    }
}

impl core::ops::Deref for OwnFrame {
    type Target = Frame;

    fn deref(&self) -> &Frame {
        // SAFETY: this thread's alone. EL1 accesses it only while the
        // thread itself is inside `hv_vcpu_run`.
        unsafe { self.at.as_ref() }
    }
}

impl Drop for OwnFrame {
    fn drop(&mut self) {
        FRAMES
            .lock()
            .unwrap()
            .free
            .push((self.va, self.at.as_ptr() as usize));
    }
}
