//! Calls in Windows' x86-64 convention, with arguments known only as they are made.
//!
//! Every argument has a slot of eight bytes by its position, whatever its type: the
//! first four in registers, an integer's or a vector's, and the rest on the stack. So a
//! caller that puts each of the four in both need not know which it is.

/// What a function left where a result goes, by its type.
#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
pub struct Returned {
    pub integer: u64,
    pub vector: [u64; 2],
}

unsafe extern "C" {
    fn rosemary_call_win64(function: u64, slots: *const u64, count: usize, out: *mut Returned);
}

// The stack holds a multiple of 16 bytes, and room for the first four slots even when
// there are fewer: the function called may write there.
core::arch::global_asm!(
    ".globl rosemary_call_win64",
    ".def rosemary_call_win64",
    ".scl 2",
    ".type 32",
    ".endef",
    ".seh_proc rosemary_call_win64",
    "rosemary_call_win64:",
    "push rbp",
    ".seh_pushreg rbp",
    "push rsi",
    ".seh_pushreg rsi",
    "push rdi",
    ".seh_pushreg rdi",
    "push rbx",
    ".seh_pushreg rbx",
    "sub rsp, 8",
    ".seh_stackalloc 8",
    "mov rbp, rsp",
    ".seh_setframe rbp, 0",
    ".seh_endprologue",
    "mov rbx, r9",
    "mov r10, rcx",
    "mov rsi, rdx",
    "mov eax, 4",
    "cmp r8, rax",
    "cmova rax, r8",
    "lea rax, [rax*8 + 8]",
    "and rax, -16",
    "sub rsp, rax",
    "mov rdi, rsp",
    "mov rcx, r8",
    "rep movsq",
    "mov rcx, [rsp]",
    "mov rdx, [rsp + 8]",
    "mov r8, [rsp + 16]",
    "mov r9, [rsp + 24]",
    "movq xmm0, rcx",
    "movq xmm1, rdx",
    "movq xmm2, r8",
    "movq xmm3, r9",
    "call r10",
    "mov [rbx], rax",
    "movups [rbx + 8], xmm0",
    "lea rsp, [rbp + 8]",
    "pop rbx",
    "pop rdi",
    "pop rsi",
    "pop rbp",
    "ret",
    ".seh_endproc",
);

/// Calls `function` with `slots` as its arguments.
///
/// An `f32` is its bits in the low half of its slot, and anything larger than eight
/// bytes the address of a copy of it.
///
/// # Safety
///
/// `function` is a host function that takes no more arguments than there are slots, or
/// ignores the others, each of the type its slot holds.
pub unsafe fn call(function: u64, slots: &[u64]) -> Returned {
    let mut out = Returned::default();
    // SAFETY: the caller's obligation.
    unsafe { rosemary_call_win64(function, slots.as_ptr(), slots.len(), &mut out) };
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    extern "C" fn mixed(a: u64, b: f64, c: u32, d: f32, e: f64, f: i64, g: f32) -> f64 {
        a as f64 + b * 10.0 + f64::from(c) * 100.0 + f64::from(d) * 1000.0 + e * 1e4
            - f as f64 * 1e5
            + f64::from(g) * 1e6
    }

    extern "C" fn pair(a: u64) -> u64 {
        a + 1
    }

    #[test]
    fn integers_and_floats_arrive_by_position() {
        let slots = [
            1,
            2f64.to_bits(),
            3,
            u64::from(4f32.to_bits()),
            5f64.to_bits(),
            -6i64 as u64,
            u64::from(7f32.to_bits()),
        ];
        // SAFETY: the arguments `mixed` takes.
        let out = unsafe { call(mixed as *const () as u64, &slots) };
        assert_eq!(f64::from_bits(out.vector[0]), 7_654_321.0);
        // SAFETY: as above.
        assert_eq!(unsafe { call(pair as *const () as u64, &[41]) }.integer, 42);
    }
}
