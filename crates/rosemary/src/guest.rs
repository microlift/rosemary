//! The processor an emulated guest runs on, as the rest of the runtime sees it.
//!
//! [`GuestContext`] is everything a shim, the marshaller or the VM needs of a guest's
//! registers without knowing which processor they belong to. Code that does depend on
//! the processor asks for the concrete context by name.

use std::sync::atomic::{AtomicU8, Ordering};

use microlift::arch::aarch64::context::{Aarch64RegisterContext, FP_ENVIRONMENT};
use microlift::arch::x86_64::context::RegisterContext;
use microlift::runtime::LinkContext;

use crate::abi::{AbiError, GuestMemory, Result};

pub use darwin::sysctl::GuestArch as Arch;

/// Integer argument registers of the convention that has the most.
pub const MAX_INT_ARGS: usize = 8;
/// Vector argument registers, which both conventions have eight of.
pub const VECTOR_ARGS: usize = 8;

const WORD: u64 = size_of::<u64>() as u64;

/// Zero is x86-64, which a test that loads no program runs as.
static ARCH: AtomicU8 = AtomicU8::new(0);
const ARM64: u8 = 1;

/// The processor this process emulates.
///
/// Not [`darwin::sysctl::guest_arch`], which answers for a native guest too.
pub fn arch() -> Arch {
    match ARCH.load(Ordering::Relaxed) {
        ARM64 => Arch::Arm64,
        _ => Arch::X86_64,
    }
}

/// Record which processor to emulate, before any guest code is lifted.
pub fn set_arch(arch: Arch) {
    ARCH.store(u8::from(arch == Arch::Arm64), Ordering::Relaxed);
}

/// A guest thread's registers, whichever processor they belong to.
pub trait GuestContext: LinkContext {
    fn arch(&self) -> Arch;

    /// How many integer arguments go in registers.
    fn int_arg_count(&self) -> usize;
    /// The integer argument registers, with zeros past [`int_arg_count`](Self::int_arg_count).
    fn int_args(&self) -> [u64; MAX_INT_ARGS];
    /// Integer argument register `n`.
    fn arg(&self, n: usize) -> u64;
    fn set_arg(&mut self, n: usize, value: u64);
    /// Set the first of them to `args`. A callback sets them all, and one at a time costs.
    fn set_args(&mut self, args: &[u64]);

    /// Vector register `n`, which holds floating-point argument and result `n`.
    fn vector(&self, n: usize) -> [u64; 2];
    fn set_vector(&mut self, n: usize, value: [u64; 2]);

    /// Integer result register `n`, of the two there are.
    fn result(&self, n: usize) -> u64;
    fn set_result(&mut self, n: usize, value: u64);
    /// The answer to a message sent to `nil`: every result register is zero.
    fn clear_results(&mut self) {
        (0..2).for_each(|n| self.set_result(n, 0));
        (0..4).for_each(|n| self.set_vector(n, [0; 2]));
    }

    fn sp(&self) -> u64;
    fn set_sp(&mut self, sp: u64);
    fn set_pc(&mut self, pc: u64);
    /// The register that names this thread's data to guest code.
    fn set_thread_pointer(&mut self, base: u64);
    /// Where a caller leaves the address of a result it wants in memory.
    fn indirect_result(&self) -> u64;
    fn set_indirect_result(&mut self, at: u64);

    /// Bytes a call puts on the stack below the outgoing arguments.
    fn call_frame(&self) -> u64;
    /// Where the callee that is about to run, or is about to return, returns to.
    fn return_address(&self, symbol: &str, mem: &dyn GuestMemory) -> Result<u64>;
    /// Make the callee entered next return to `to`. `to` must also be stored at the
    /// address this answers with, if any.
    #[must_use]
    fn begin_call(&mut self, to: u64) -> Option<u64>;
    /// Drop the frame [`begin_call`](Self::begin_call) made, as a return does.
    fn end_call(&mut self);

    /// Returns that went where the host side stack predicted, and those that did not.
    fn predicted_returns(&self) -> (u64, u64);

    fn ret(&self) -> u64 {
        self.result(0)
    }

    fn set_ret(&mut self, value: u64) {
        self.set_result(0, value);
    }

    /// Leave an `int` as the result, extended as a caller that takes more of it expects.
    fn set_int_ret(&mut self, value: i32) {
        self.set_ret(value as i64 as u64);
    }

    /// Floating-point argument `n`, as bits.
    fn fp_arg(&self, n: usize) -> u64 {
        self.vector(n)[0]
    }

    /// Leave `bits` as the floating-point result, with the rest of the register clear.
    fn set_fp_ret(&mut self, bits: u64) {
        self.set_vector(0, [bits, 0]);
    }

    /// The registers of [`arch`](Self::arch), which only one of the next two answers with.
    fn x86_64(&self) -> Option<&RegisterContext> {
        None
    }
    fn x86_64_mut(&mut self) -> Option<&mut RegisterContext> {
        None
    }
    fn aarch64(&self) -> Option<&Aarch64RegisterContext> {
        None
    }
    fn aarch64_mut(&mut self) -> Option<&mut Aarch64RegisterContext> {
        None
    }
}

impl dyn GuestContext + '_ {
    /// Integer argument `n` of a call to `symbol`, in a register or on the stack.
    pub fn call_arg(&self, n: usize, symbol: &str, mem: &dyn GuestMemory) -> Result<u64> {
        match n.checked_sub(self.int_arg_count()) {
            None => Ok(self.arg(n)),
            Some(past) => mem.read_u64(self.stack_args().wrapping_add(past as u64 * WORD), symbol),
        }
    }

    /// Argument `n` of a call to variadic `symbol`, which names the first `named`.
    pub fn variadic_arg(
        &self,
        n: usize,
        named: usize,
        symbol: &str,
        mem: &dyn GuestMemory,
    ) -> Result<u64> {
        match self.arch() {
            Arch::X86_64 => self.call_arg(n, symbol, mem),
            // Apple's convention has every anonymous argument on the stack.
            Arch::Arm64 => {
                let named_past = named.saturating_sub(self.int_arg_count());
                let slot = (named_past + n - named) as u64;
                mem.read_u64(self.stack_args().wrapping_add(slot * WORD), symbol)
            }
        }
    }

    /// Where the call being serviced left its stack arguments.
    ///
    /// An exit at a call has not pushed a return address yet; a jump to an import
    /// arrives with the caller's still in place.
    pub fn stack_args(&self) -> u64 {
        match crate::thread::current() {
            Some(state) if state.entered_by_jump() => self.sp().wrapping_add(self.call_frame()),
            _ => self.sp(),
        }
    }

    /// Where the call being serviced returns to: its resume point, unless a jump to the
    /// import left the caller's return address in place.
    pub fn import_return(&self, symbol: &str, mem: &dyn GuestMemory) -> Result<u64> {
        match crate::thread::current() {
            Some(state) if state.entered_by_jump() => self.return_address(symbol, mem),
            _ => Ok(self.pc()),
        }
    }

    /// The x86-64 registers, for a call only that processor's guests can make.
    pub fn require_x86_64(&mut self, symbol: &str) -> Result<&mut RegisterContext> {
        self.x86_64_mut().ok_or_else(|| AbiError::Refused {
            symbol: symbol.to_string(),
            reason: "implemented for x86-64 guests only",
        })
    }
}

/// A [`GuestContext`] by its own type, for what lifts, enters or allocates one.
pub trait Guest: GuestContext + Copy + 'static {
    /// The processor as Microlift knows it.
    type Isa: microlift::core::GuestArch;
    type Machine: crate::mcontext::MachineContext<Context = Self>;
    /// The flavor of Mach-O that holds its code.
    type Spec: machish::spec::MachSpec;
    const SPEC: Self::Spec;

    fn new() -> Self;
    fn of(ctx: &dyn GuestContext) -> &Self;
    fn of_mut(ctx: &mut dyn GuestContext) -> &mut Self;
    /// Have lifted code reach this runtime's syscall handler and interpreter.
    fn set_callbacks(&mut self);
}

/// Run `$body` with `$guest` the context type of the processor being emulated.
macro_rules! with_guest {
    ($guest:ident => $body:expr) => {
        match $crate::guest::arch() {
            $crate::guest::Arch::X86_64 => {
                type $guest = ::microlift::arch::x86_64::context::RegisterContext;
                $body
            }
            $crate::guest::Arch::Arm64 => {
                type $guest = ::microlift::arch::aarch64::context::Aarch64RegisterContext;
                $body
            }
        }
    };
}
pub(crate) use with_guest;

const WRONG_GUEST: &str = "a context of the processor this process emulates";

impl Guest for RegisterContext {
    type Isa = microlift::arch::x86_64::X86_64;
    type Machine = crate::mcontext::x86::Mcontext;
    type Spec = machish::spec::arch::X86_64;
    const SPEC: Self::Spec = machish::spec::arch::X86_64;

    fn new() -> Self {
        RegisterContext::new()
    }

    fn of(ctx: &dyn GuestContext) -> &Self {
        ctx.x86_64().expect(WRONG_GUEST)
    }

    fn of_mut(ctx: &mut dyn GuestContext) -> &mut Self {
        ctx.x86_64_mut().expect(WRONG_GUEST)
    }

    fn set_callbacks(&mut self) {
        self.callbacks = crate::bridge::x86_64_callbacks();
    }
}

impl Guest for Aarch64RegisterContext {
    type Isa = microlift::arch::aarch64::Aarch64;
    type Machine = crate::mcontext::arm::Mcontext;
    // Its `arm64e` images run with their pointers stored plain: the lifter has pointer
    // authentication behave as it does in a process given no keys.
    type Spec = machish::spec::arch::Arm64;
    const SPEC: Self::Spec = machish::spec::arch::Arm64;

    fn new() -> Self {
        Aarch64RegisterContext::new()
    }

    fn of(ctx: &dyn GuestContext) -> &Self {
        ctx.aarch64().expect(WRONG_GUEST)
    }

    fn of_mut(ctx: &mut dyn GuestContext) -> &mut Self {
        ctx.aarch64_mut().expect(WRONG_GUEST)
    }

    fn set_callbacks(&mut self) {
        self.callbacks = crate::bridge::aarch64_callbacks();
    }
}

/// Set `FPCR` as the guest's own `MSR` would, dropping the bits it cannot change.
pub fn set_fpcr(ctx: &mut Aarch64RegisterContext, value: u32) {
    ctx.fpcr = FP_ENVIRONMENT.host_control(value) as u32;
}

impl GuestContext for RegisterContext {
    #[inline]
    fn arch(&self) -> Arch {
        Arch::X86_64
    }

    #[inline]
    fn int_arg_count(&self) -> usize {
        6
    }

    #[inline]
    fn int_args(&self) -> [u64; MAX_INT_ARGS] {
        [
            self.rdi, self.rsi, self.rdx, self.rcx, self.r8, self.r9, 0, 0,
        ]
    }

    #[inline]
    fn arg(&self, n: usize) -> u64 {
        self.int_args()[n]
    }

    #[inline]
    fn set_args(&mut self, args: &[u64]) {
        match *args {
            [rdi, rsi, rdx, rcx, r8, r9] => {
                (self.rdi, self.rsi, self.rdx) = (rdi, rsi, rdx);
                (self.rcx, self.r8, self.r9) = (rcx, r8, r9);
            }
            _ => (0..).zip(args).for_each(|(n, &arg)| self.set_arg(n, arg)),
        }
    }

    #[inline]
    fn set_arg(&mut self, n: usize, value: u64) {
        let register = match n {
            0 => &mut self.rdi,
            1 => &mut self.rsi,
            2 => &mut self.rdx,
            3 => &mut self.rcx,
            4 => &mut self.r8,
            5 => &mut self.r9,
            _ => panic!("x86-64 has no integer argument register {n}"),
        };
        *register = value;
    }

    #[inline]
    fn vector(&self, n: usize) -> [u64; 2] {
        self.xmm[n]
    }

    #[inline]
    fn set_vector(&mut self, n: usize, value: [u64; 2]) {
        self.xmm[n] = value;
    }

    #[inline]
    fn result(&self, n: usize) -> u64 {
        [self.rax, self.rdx][n]
    }

    #[inline]
    fn set_result(&mut self, n: usize, value: u64) {
        *[&mut self.rax, &mut self.rdx][n] = value;
    }

    #[inline]
    fn sp(&self) -> u64 {
        self.rsp
    }

    #[inline]
    fn set_sp(&mut self, sp: u64) {
        self.rsp = sp;
    }

    #[inline]
    fn set_pc(&mut self, pc: u64) {
        self.rip = pc;
    }

    #[inline]
    fn set_thread_pointer(&mut self, base: u64) {
        self.gs_base = base;
    }

    #[inline]
    fn indirect_result(&self) -> u64 {
        self.rdi
    }

    #[inline]
    fn set_indirect_result(&mut self, at: u64) {
        self.rdi = at;
    }

    #[inline]
    fn call_frame(&self) -> u64 {
        WORD
    }

    #[inline]
    fn return_address(&self, symbol: &str, mem: &dyn GuestMemory) -> Result<u64> {
        mem.read_u64(self.rsp, symbol)
    }

    #[inline]
    fn begin_call(&mut self, _to: u64) -> Option<u64> {
        self.rsp = self.rsp.wrapping_sub(WORD);
        Some(self.rsp)
    }

    #[inline]
    fn end_call(&mut self) {
        self.rsp = self.rsp.wrapping_add(WORD);
    }

    #[inline]
    fn predicted_returns(&self) -> (u64, u64) {
        (self.matched_returns, self.missed_returns)
    }

    #[inline]
    fn x86_64(&self) -> Option<&RegisterContext> {
        Some(self)
    }

    #[inline]
    fn x86_64_mut(&mut self) -> Option<&mut RegisterContext> {
        Some(self)
    }
}

/// `X30`, where a call leaves its return address.
const LR: usize = 30;
/// `X8`, where a call leaves the address of an indirect result.
const INDIRECT_RESULT: usize = 8;

impl GuestContext for Aarch64RegisterContext {
    #[inline]
    fn arch(&self) -> Arch {
        Arch::Arm64
    }

    #[inline]
    fn int_arg_count(&self) -> usize {
        MAX_INT_ARGS
    }

    #[inline]
    fn int_args(&self) -> [u64; MAX_INT_ARGS] {
        *self.x.first_chunk().expect("thirty-one registers")
    }

    #[inline]
    fn arg(&self, n: usize) -> u64 {
        self.x[..MAX_INT_ARGS][n]
    }

    #[inline]
    fn set_args(&mut self, args: &[u64]) {
        (0..).zip(args).for_each(|(n, &arg)| self.set_arg(n, arg));
    }

    #[inline]
    fn set_arg(&mut self, n: usize, value: u64) {
        self.x[..MAX_INT_ARGS][n] = value;
    }

    #[inline]
    fn vector(&self, n: usize) -> [u64; 2] {
        self.v[n]
    }

    #[inline]
    fn set_vector(&mut self, n: usize, value: [u64; 2]) {
        self.v[n] = value;
    }

    #[inline]
    fn result(&self, n: usize) -> u64 {
        self.x[..2][n]
    }

    #[inline]
    fn set_result(&mut self, n: usize, value: u64) {
        self.x[..2][n] = value;
    }

    #[inline]
    fn sp(&self) -> u64 {
        self.sp
    }

    #[inline]
    fn set_sp(&mut self, sp: u64) {
        self.sp = sp;
    }

    #[inline]
    fn set_pc(&mut self, pc: u64) {
        self.pc = pc;
    }

    #[inline]
    fn set_thread_pointer(&mut self, base: u64) {
        self.tpidrro_el0 = base;
    }

    #[inline]
    fn indirect_result(&self) -> u64 {
        self.x[INDIRECT_RESULT]
    }

    #[inline]
    fn set_indirect_result(&mut self, at: u64) {
        self.x[INDIRECT_RESULT] = at;
    }

    #[inline]
    fn call_frame(&self) -> u64 {
        0
    }

    #[inline]
    fn return_address(&self, _symbol: &str, _mem: &dyn GuestMemory) -> Result<u64> {
        Ok(self.x[LR])
    }

    #[inline]
    fn begin_call(&mut self, to: u64) -> Option<u64> {
        self.x[LR] = to;
        None
    }

    #[inline]
    fn end_call(&mut self) {}

    #[inline]
    fn predicted_returns(&self) -> (u64, u64) {
        (self.matched_returns, self.missed_returns)
    }

    #[inline]
    fn aarch64(&self) -> Option<&Aarch64RegisterContext> {
        Some(self)
    }

    #[inline]
    fn aarch64_mut(&mut self) -> Option<&mut Aarch64RegisterContext> {
        Some(self)
    }
}
