//! The message trampolines in Windows' convention.
//!
//! The caller of a function leaves room above the return address for its first four
//! arguments, which is where these keep them. The buffer for a value returned through
//! memory takes the first argument's place, as it does in System V's.

use super::{
    ALIAS_HI, ALIAS_LO, lookup, lookup_stret, lookup_super, lookup_super2, sends, unalias_class_c,
};

/// Calls `$call` with the arguments `$before` leaves, and enters what it answers with
/// the ones the trampoline was given, but for what `$after` changes.
///
/// `$start` runs first, and may leave without the call.
macro_rules! trampoline {
    (
        $(#[$meta:meta])*
        $visibility:vis fn $name:ident($($operand:ident = $kind:ident $value:path),*);
        start: [$($start:expr),* $(,)?],
        before: [$($before:expr),* $(,)?],
        call: $call:ident,
        after: [$($after:expr),* $(,)?],
        end: [$($end:expr),* $(,)?] $(,)?
    ) => {
        $(#[$meta])*
        #[unsafe(naked)]
        $visibility unsafe extern "C" fn $name() {
            core::arch::naked_asm!(
                ".seh_proc {name}",
                "push    rbp",
                ".seh_pushreg rbp",
                "mov     rbp, rsp",
                ".seh_setframe rbp, 0",
                "sub     rsp, 96",
                ".seh_stackalloc 96",
                ".seh_endprologue",
                $($start,)*
                "mov     [rbp + 16], rcx",
                "mov     [rbp + 24], rdx",
                "mov     [rbp + 32], r8",
                "mov     [rbp + 40], r9",
                "movaps  [rsp + 32], xmm0",
                "movaps  [rsp + 48], xmm1",
                "movaps  [rsp + 64], xmm2",
                "movaps  [rsp + 80], xmm3",
                $($before,)*
                "call    {call}",
                "mov     r11, rax",
                "movaps  xmm0, [rsp + 32]",
                "movaps  xmm1, [rsp + 48]",
                "movaps  xmm2, [rsp + 64]",
                "movaps  xmm3, [rsp + 80]",
                "mov     rcx, [rbp + 16]",
                "mov     rdx, [rbp + 24]",
                "mov     r8, [rbp + 32]",
                "mov     r9, [rbp + 40]",
                $($after,)*
                "7:",
                "lea     rsp, [rbp]",
                "pop     rbp",
                "jmp     r11",
                "9:",
                $($end,)*
                "lea     rsp, [rbp]",
                "pop     rbp",
                "ret",
                ".seh_endproc",
                name = sym $name,
                call = sym $call,
                $($operand = $kind $value,)*
            )
        }
    };
}

/// [`super::entry`]'s, for x86-64 Windows.
#[unsafe(naked)]
pub(super) unsafe extern "C" fn msg_send() {
    core::arch::naked_asm!(
        "test    rcx, rcx",
        "je      9f",
        // The cached send, probed with the registers no argument is in.
        "mov     rax, [rcx]",
        // A forgotten or empty entry's class is zero.
        "test    rax, rax",
        "jz      {uncached}",
        "mov     r11, rax",
        "shl     r11, 7",
        "xor     r11, rdx",
        "movabs  r10, {multiplier}",
        "imul    r11, r10",
        "shr     r11, {shift}",
        "shl     r11, 5",
        "lea     r10, [rip + {table}]",
        "add     r10, r11",
        "mov     r11, [r10]",
        "test    r11, 1",
        "jnz     {uncached}",
        "cmp     rax, [r10 + 8]",
        "jne     {uncached}",
        "cmp     rdx, [r10 + 16]",
        "jne     {uncached}",
        "mov     rax, [r10 + 24]",
        "cmp     r11, [r10]",
        "jne     {uncached}",
        "jmp     rax",
        "9:",
        "xor     eax, eax",
        "xorps   xmm0, xmm0",
        "ret",
        uncached = sym msg_send_uncached,
        table = sym sends::TABLE,
        multiplier = const sends::MULTIPLIER as i64,
        shift = const 64 - sends::BITS,
    )
}

trampoline! {
    fn msg_send_uncached();
    start: [],
    before: ["lea     r8, [rbp + 16]"],
    call: lookup,
    after: [],
    end: [],
}

trampoline! {
    /// The caller is owed the buffer's address, and a message to nil leaves the buffer
    /// alone: its size is not something this is told.
    pub(super) fn msg_send_stret();
    start: ["test    rdx, rdx", "je      9f"],
    before: ["mov     rcx, rdx", "mov     rdx, r8", "lea     r8, [rbp + 24]"],
    call: lookup_stret,
    after: [],
    end: ["mov     rax, rcx"],
}

/// The callee of a `super` send is entered on the receiver in its `objc_super`.
macro_rules! super_trampolines {
    ($name:ident, $stret:ident, $lookup:ident) => {
        trampoline! {
            pub(super) fn $name();
            start: [
                "test    rcx, rcx",
                "je      9f",
                "cmp     qword ptr [rcx], 0",
                "je      9f",
            ],
            before: [],
            call: $lookup,
            after: ["mov     rcx, [rcx]"],
            end: ["xor     eax, eax", "xorps   xmm0, xmm0"],
        }

        trampoline! {
            pub(super) fn $stret();
            start: [
                "test    rdx, rdx",
                "je      9f",
                "cmp     qword ptr [rdx], 0",
                "je      9f",
            ],
            before: ["mov     rcx, rdx", "mov     rdx, r8"],
            call: $lookup,
            after: ["mov     rdx, [rdx]"],
            end: ["mov     rax, rcx"],
        }
    };
}

super_trampolines!(msg_send_super, msg_send_super_stret, lookup_super);
super_trampolines!(msg_send_super2, msg_send_super2_stret, lookup_super2);

/// As the System V ones: a `message_ref_t` is in the selector's place, and `$class`
/// may be an alias.
macro_rules! fixup_trampoline {
    ($name:ident, $sel:literal, $class:literal, $target:ident) => {
        trampoline! {
            pub(crate) fn $name(lo = sym ALIAS_LO, hi = sym ALIAS_HI, target = sym $target);
            start: [
                concat!("mov     ", $sel, ", [", $sel, " + 8]"),
                concat!("mov     r11, ", $class),
                "cmp     r11, [rip + {lo}]",
                "jb      8f",
                "cmp     r11, [rip + {hi}]",
                "jb      6f",
                "8:",
                "lea     r11, [rip + {target}]",
                "jmp     7f",
                "6:",
            ],
            before: ["mov     rcx, r11"],
            call: unalias_class_c,
            after: [
                concat!("mov     ", $class, ", r11"),
                "lea     r11, [rip + {target}]",
            ],
            end: [],
        }
    };
}

fixup_trampoline!(msg_send_fixup, "rdx", "rcx", msg_send);
fixup_trampoline!(msg_send_stret_fixup, "r8", "rdx", msg_send_stret);
fixup_trampoline!(
    msg_send_super2_fixup,
    "rdx",
    "qword ptr [rcx + 8]",
    msg_send_super2
);
fixup_trampoline!(
    msg_send_super2_stret_fixup,
    "r8",
    "qword ptr [rdx + 8]",
    msg_send_super2_stret
);

#[unsafe(naked)]
pub(super) unsafe extern "C" fn forward_to_first_word() {
    core::arch::naked_asm!(
        "mov rcx, [rcx + 8]",
        "jmp {send}",
        send = sym msg_send,
    )
}
