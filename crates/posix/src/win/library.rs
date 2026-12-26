//! Whether a fault in a system library is one the library means to handle.

use windows_sys::Win32::System::Diagnostics::Debug::{
    CONTEXT, IMAGE_RUNTIME_FUNCTION_ENTRY, RtlLookupFunctionEntry, RtlVirtualUnwind,
    UNW_FLAG_EHANDLER,
};
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleHandleExW, GetModuleHandleW,
};

/// Whether `pc` is in a loaded library, and not in the program.
pub(super) fn contains(pc: u64) -> bool {
    const FLAGS: u32 =
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
    let mut module = std::ptr::null_mut();
    // SAFETY: an address that is only looked up; null names the program.
    unsafe {
        GetModuleHandleExW(FLAGS, pc as *const u16, &mut module) != 0
            && module != GetModuleHandleW(std::ptr::null())
    }
}

/// One `__try` block of a function, as offsets from its module.
#[repr(C)]
struct Scope {
    begin: u32,
    end: u32,
    filter: u32,
    /// Where the `__except` block is, or 0 for a `__finally`.
    target: u32,
}

/// Whether the handler data of `function` has an `__except` around `pc`.
///
/// Which handler a function names does not say what its data is, as each library has
/// copies of some of its own. Blocks that lie within the function do.
///
/// # Safety
/// `data` must be what `RtlVirtualUnwind` gave for `function`.
unsafe fn has_except(data: *const u32, function: &IMAGE_RUNTIME_FUNCTION_ENTRY, pc: u32) -> bool {
    let body = function.BeginAddress..=function.EndAddress;
    // SAFETY: a count and as many blocks, or other data at least that of one block long;
    // reading ends with the first that is none.
    unsafe {
        let blocks = data.add(1).cast::<Scope>();
        (0..*data as usize)
            .map(|at| blocks.add(at).read_unaligned())
            .take_while(|scope| {
                scope.begin < scope.end && body.contains(&scope.begin) && body.contains(&scope.end)
            })
            .any(|scope| scope.target != 0 && (scope.begin..scope.end).contains(&pc))
    }
}

/// Whether Wine's own `__try` is among the frames from `from` to `to`. It keeps a list
/// of them where 32-bit Windows does, which on 64-bit Windows is empty.
fn has_listed_frame(from: u64, to: u64) -> bool {
    let first: u64;
    // SAFETY: the thread's own block, by the pointer to itself it has at 0x30, and its
    // first word.
    unsafe {
        std::arch::asm!(
            "mov {0}, gs:[0x30]",
            "mov {0}, [{0}]",
            out(reg) first,
            options(nostack, readonly, preserves_flags)
        );
    }
    (from..to).contains(&first)
}

/// Whether a library is ready for a fault in its code at `context`: it, or one that
/// called it, has an exception handler around the call.
///
/// FIXME (ACCURACY): the handler may still turn the fault down, which then ends the
/// program without the program's own being asked.
///
/// # Safety
/// `context` must be where a stopped or faulting thread is, whose stack can be read.
pub(super) unsafe fn is_ready(context: &CONTEXT) -> bool {
    const FRAMES: usize = 64;
    let mut at = *context;
    // SAFETY: the caller's promise; the unwinding is of libraries' code alone, all of
    // which Windows has descriptions of.
    unsafe {
        for _ in 0..FRAMES {
            if !contains(at.Rip) {
                break;
            }
            let pc = at.Rip;
            let mut base = 0;
            let function = RtlLookupFunctionEntry(pc, &mut base, std::ptr::null_mut());
            let Some(function) = function.as_ref() else {
                // A function that calls none and has no frame.
                at.Rip = *(at.Rsp as *const u64);
                at.Rsp += size_of::<u64>() as u64;
                continue;
            };
            let (mut data, mut frame) = (std::ptr::null_mut(), 0);
            let handler = RtlVirtualUnwind(
                UNW_FLAG_EHANDLER,
                base,
                pc,
                function,
                &mut at,
                &mut data,
                &mut frame,
                std::ptr::null_mut(),
            );
            if handler.is_some() && has_except(data.cast(), function, (pc - base) as u32) {
                return true;
            }
        }
    }
    has_listed_frame(context.Rsp, at.Rsp)
}
