use static_init::dynamic;
use std::sync::atomic::{AtomicU32, Ordering};

use darwin::signal::{Disposition, flag, flag::SA_SIGINFO, signum};

use crate::abi::{AbiError, Callbacks, GuestMemory, Result};
use crate::guest::GuestContext;
use crate::shims::bind;
use crate::siginfo::AltStack;

/// The dispositions that are not addresses.
fn is_sentinel(value: u64) -> bool {
    value == 0 || value == 1 || value as i64 == -1
}

/// `struct sigaction` as both of *Darwin's* architectures lay it out.
///
/// Not the host's: under glibc a `struct sigaction` is 152 bytes with a 128-byte
/// `sigset_t` in the middle, so these sixteen are a value to convert rather than
/// a structure to hand along. [`darwin::signal::sigaction`] does the converting,
/// on both hosts, so there is one path and it is tested on the one where the
/// answers can be checked.
#[derive(Clone, Copy, Default)]
struct SigAction {
    handler: u64,
    mask: u32,
    flags: u32,
}

impl From<SigAction> for darwin::signal::Disposition {
    fn from(a: SigAction) -> Self {
        darwin::signal::Disposition {
            handler: a.handler,
            mask: a.mask,
            flags: a.flags,
        }
    }
}

impl From<darwin::signal::Disposition> for SigAction {
    fn from(d: darwin::signal::Disposition) -> Self {
        SigAction {
            handler: d.handler,
            mask: d.mask,
            flags: d.flags,
        }
    }
}

impl SigAction {
    const SIZE: usize = 16;

    fn from_bytes(b: [u8; Self::SIZE]) -> Self {
        SigAction {
            handler: u64::from_le_bytes(b[0..8].try_into().unwrap_or_default()),
            mask: u32::from_le_bytes(b[8..12].try_into().unwrap_or_default()),
            flags: u32::from_le_bytes(b[12..16].try_into().unwrap_or_default()),
        }
    }

    fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..8].copy_from_slice(&self.handler.to_le_bytes());
        out[8..12].copy_from_slice(&self.mask.to_le_bytes());
        out[12..16].copy_from_slice(&self.flags.to_le_bytes());
        out
    }
}

/// The `SA_SIGINFO` dispositions this runtime accepted and did not install.
///
/// Keyed by signal number, holding the guest's *own* struct - the handler field
/// as the guest wrote it, never a thunk - because the only thing this map is for
/// is answering `oldact` with what the guest last said. See the module note.
fn recorded() -> &'static std::sync::Mutex<std::collections::HashMap<i32, SigAction>> {
    #[dynamic]
    static MAP: std::sync::Mutex<std::collections::HashMap<i32, SigAction>> = Default::default();
    &MAP
}

/// Darwin's `SIGSEGV` and `SIGBUS`, a bit each, while the guest has a handler for
/// them. Read by a signal handler, so not behind [`recorded`]'s lock.
static FAULT_HANDLERS: AtomicU32 = AtomicU32::new(0);

/// Note what the guest installed for `signum`, its own address for `handler`.
fn note_handler(signum: i32, handler: u64) {
    if !matches!(signum, signum::SIGSEGV | signum::SIGBUS) {
        return;
    }
    match is_sentinel(handler) {
        true => FAULT_HANDLERS.fetch_and(!(1 << signum), Ordering::AcqRel),
        false => FAULT_HANDLERS.fetch_or(1 << signum, Ordering::AcqRel),
    };
}

/// Whether the guest has a handler for the memory fault `signum`. Async-signal-safe.
pub(crate) fn handles_fault(signum: i32) -> bool {
    FAULT_HANDLERS.load(Ordering::Acquire) & (1 << signum) != 0
}

/// Whether the guest has a handler for either memory fault. One load.
#[inline(always)]
pub(crate) fn handles_faults() -> bool {
    FAULT_HANDLERS.load(Ordering::Relaxed) != 0
}

/// Say once, per signal, that a disposition was taken and will not be delivered.
fn say_undeliverable(signum: i32) {
    // A fault in translated code reaches them; see [`crate::recover`].
    if matches!(signum, signum::SIGSEGV | signum::SIGBUS) && crate::jit::fault_states() {
        return;
    }
    static SAID: std::sync::Mutex<Vec<i32>> = std::sync::Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.contains(&signum) {
        return;
    }
    said.push(signum);
    eprintln!(
        "rosemary: sigaction(signal {signum}): SA_SIGINFO handler recorded but not installed \
         - a ucontext_t would need the guest's registers at an interrupted PC, which the \
         recompiler reports only for an instruction that traps; raised any other way, the \
         signal keeps its previous disposition"
    );
}

/// A guest handler on its way *out*: a thunk, unless it is a sentinel.
fn outbound(symbol: &str, handler: u64, callbacks: &dyn Callbacks) -> Result<u64> {
    if is_sentinel(handler) {
        return Ok(handler);
    }
    callbacks.substitute(symbol, handler)
}

/// A handler on its way *back in*: the guest address behind a thunk, if it is
/// one of ours.
///
/// A disposition the guest never installed - one this process set up before the
/// guest ran - is returned unchanged, because it is what the kernel will really
/// call and the guest can only ever pass it back.
fn inbound(handler: u64, callbacks: &dyn Callbacks) -> u64 {
    if is_sentinel(handler) {
        return handler;
    }
    callbacks.unsubstitute(handler)
}

fn take_recorded(signum: i32) -> Option<SigAction> {
    let mut recorded = recorded().lock().unwrap_or_else(|e| e.into_inner());
    recorded.remove(&signum)
}

/// What the guest last installed for `signum`, with its own address for the handler.
pub(crate) fn disposition(signum: i32, callbacks: &dyn Callbacks) -> Disposition {
    let recorded = recorded().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(action) = recorded.get(&signum) {
        return (*action).into();
    }
    let mut now = Disposition::default();
    // SAFETY: a query.
    unsafe { darwin::signal::sigaction(signum, None, Some(&mut now)) };
    now.handler = inbound(now.handler, callbacks);
    now
}

/// Put the default back for a handler installed to run once, which Darwin disregards
/// for `SIGILL` and `SIGTRAP`.
pub(crate) fn reset_if_one_shot(signum: i32, action: &Disposition) {
    let one_shot = action.flags & flag::SA_RESETHAND != 0;
    if !one_shot || matches!(signum, signum::SIGILL | signum::SIGTRAP) {
        return;
    }
    note_handler(signum, 0);
    if take_recorded(signum).is_none() {
        // SAFETY: the default disposition.
        unsafe { darwin::signal::sigaction(signum, Some(Disposition::default()), None) };
    }
}

/// A normal callback thunk would enter the VM at the instruction interrupted,
/// which may still hold a runtime lock. Host handlers need no VM entry.
fn install_async(
    signum: i32,
    mut action: Disposition,
    callbacks: &dyn Callbacks,
) -> Option<Disposition> {
    if !(1..32).contains(&signum)
        || is_sentinel(action.handler)
        || !crate::siginfo::deliverable(signum)
    {
        return None;
    }
    if action.flags & SA_SIGINFO == 0 {
        action.handler = callbacks.guest_target(action.handler)?;
    }
    Some(crate::siginfo::install(signum, action))
}

/// `void (*signal(int sig, void (*handler)(int)))(int)`
pub fn signal(
    symbol: &str,
    ctx: &mut dyn GuestContext,
    _mem: &mut dyn GuestMemory,
    callbacks: &dyn Callbacks,
) -> Result<()> {
    let signum = ctx.arg(0) as u32 as i32;
    let handler = ctx.arg(1);
    let installed = (1..32)
        .contains(&signum)
        .then(|| crate::siginfo::installed(signum));

    // Darwin signal() installs an empty mask and restarts interrupted calls.
    let action = Disposition {
        handler,
        mask: 0,
        flags: flag::SA_RESTART,
    };
    let previous = if let Some(action) = install_async(signum, action, callbacks) {
        let mut old = Disposition::default();
        // SAFETY: install supplies the runtime's three-argument handler.
        match unsafe { darwin::signal::sigaction(signum, Some(action), Some(&mut old)) } {
            0 => old.handler,
            _ => u64::MAX,
        }
    } else {
        let handler = outbound(symbol, handler, callbacks)?;
        // SAFETY: a sentinel or a host-callable handler.
        unsafe { darwin::signal::signal(signum, handler) }
    };
    if previous != u64::MAX {
        note_handler(signum, handler);
    }
    ctx.set_ret(if previous == u64::MAX {
        previous
    } else if let Some(recorded) = take_recorded(signum) {
        recorded.handler
    } else if crate::siginfo::is_ours(previous) {
        installed.map_or(previous, |action| action.handler)
    } else {
        inbound(previous, callbacks)
    });
    Ok(())
}

/// `int sigaction(int sig, const struct sigaction *act, struct sigaction *oldact)`
pub fn sigaction(
    symbol: &str,
    ctx: &mut dyn GuestContext,
    mem: &mut dyn GuestMemory,
    callbacks: &dyn Callbacks,
) -> Result<()> {
    let signum = ctx.arg(0) as u32 as i32;
    let (act_va, old_va) = (ctx.arg(1), ctx.arg(2));

    // The guest's own struct is never rewritten.
    let mut act = None;
    let mut guest_handler = None;
    if act_va != 0 {
        let mut bytes = [0u8; SigAction::SIZE];
        mem.read(act_va, &mut bytes).map_err(|_| AbiError::Memory {
            symbol: symbol.to_string(),
            addr: act_va,
        })?;
        let a = SigAction::from_bytes(bytes);
        guest_handler = Some(a.handler);
        let siginfo = a.flags & SA_SIGINFO != 0 && !is_sentinel(a.handler);
        if siginfo && !crate::siginfo::deliverable(signum) {
            // Accepted, recorded, and never installed. See the module note: the
            // installation is honest, the delivery would not be.
            say_undeliverable(signum);
            note_handler(signum, a.handler);
            let previous = recorded()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(signum, a);
            if old_va != 0 {
                let old = previous.unwrap_or_default();
                mem.write(old_va, &old.to_bytes())
                    .map_err(|_| AbiError::Memory {
                        symbol: symbol.to_string(),
                        addr: old_va,
                    })?;
            }
            ctx.set_int_ret(0);
            return Ok(());
        }
        act = Some(a);
    }
    let installed = (1..32)
        .contains(&signum)
        .then(|| crate::siginfo::installed(signum));
    if let Some(a) = &mut act {
        if let Some(action) = install_async(signum, (*a).into(), callbacks) {
            *a = action.into();
        } else {
            a.handler = outbound(symbol, a.handler, callbacks)?;
        }
    }

    // A query - or an ordinary installation - for a signal whose last
    // disposition this runtime took rather than installed.
    let previous = match act {
        Some(_) => take_recorded(signum),
        None => {
            let recorded = recorded().lock().unwrap_or_else(|e| e.into_inner());
            recorded.get(&signum).copied()
        }
    };
    if let Some(previous) = previous {
        if old_va != 0 {
            mem.write(old_va, &previous.to_bytes())
                .map_err(|_| AbiError::Memory {
                    symbol: symbol.to_string(),
                    addr: old_va,
                })?;
        }
        let rc = match act {
            None => 0,
            // SAFETY: as the call below - `a.handler` is a sentinel or a
            // trampoline this runtime compiled.
            Some(a) => unsafe { darwin::signal::sigaction(signum, Some(a.into()), None) },
        };
        if let (0, Some(handler)) = (rc, guest_handler) {
            note_handler(signum, handler);
        }
        ctx.set_int_ret(rc);
        return Ok(());
    }

    let mut old = darwin::signal::Disposition::default();
    // SAFETY: `act`'s handler is a sentinel or a trampoline this runtime
    // compiled and keeps mapped. Everything about the host's own structure -
    // its size, its field order, its flag values, the width of its mask - is
    // `darwin::signal`'s business and not this shim's.
    let rc = unsafe {
        darwin::signal::sigaction(
            signum,
            act.map(Into::into),
            (old_va != 0).then_some(&mut old),
        )
    };

    if let (0, Some(handler)) = (rc, guest_handler) {
        note_handler(signum, handler);
    }
    if rc == 0 && old_va != 0 {
        let mut old = SigAction::from(old);
        match installed {
            Some(guest) if crate::siginfo::is_ours(old.handler) => old = guest.into(),
            _ => old.handler = inbound(old.handler, callbacks),
        }
        mem.write(old_va, &old.to_bytes())
            .map_err(|_| AbiError::Memory {
                symbol: symbol.to_string(),
                addr: old_va,
            })?;
    }
    ctx.set_int_ret(rc);
    Ok(())
}

/// `int sigaltstack(const stack_t *ss, stack_t *oss)`
///
/// Kept, and used for the handlers [`crate::siginfo`] runs. The host is not told: its
/// own frames must not go on a stack the guest sized for its own.
pub fn sigaltstack(
    symbol: &str,
    ctx: &mut dyn GuestContext,
    mem: &mut dyn GuestMemory,
    _callbacks: &dyn Callbacks,
) -> Result<()> {
    const STACK_T_SIZE: usize = size_of::<AltStack>();
    let unreadable = |addr| AbiError::Memory {
        symbol: symbol.to_string(),
        addr,
    };
    let (new_va, old_va) = (ctx.arg(0), ctx.arg(1));
    let mut new = None;
    if new_va != 0 {
        let mut bytes = [0u8; STACK_T_SIZE];
        mem.read(new_va, &mut bytes)
            .map_err(|_| unreadable(new_va))?;
        new = Some(AltStack {
            sp: u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
            size: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
            flags: i32::from_le_bytes(bytes[16..20].try_into().unwrap()),
        });
    }
    let Some(state) = crate::thread::current() else {
        return Err(AbiError::Refused {
            symbol: symbol.to_string(),
            reason: "an alternate signal stack outside a running guest thread",
        });
    };
    let old = match state.signals().set_altstack(ctx.sp(), new) {
        Ok(old) => old,
        Err(errno) => {
            darwin::errno::set(errno);
            ctx.set_int_ret(-1);
            return Ok(());
        }
    };
    if old_va != 0 {
        let mut bytes = [0u8; STACK_T_SIZE];
        bytes[0..8].copy_from_slice(&old.sp.to_le_bytes());
        bytes[8..16].copy_from_slice(&old.size.to_le_bytes());
        bytes[16..20].copy_from_slice(&old.flags.to_le_bytes());
        mem.write(old_va, &bytes).map_err(|_| unreadable(old_va))?;
    }
    ctx.set_int_ret(0);
    Ok(())
}

/// `kern_return_t task_set_exception_ports(task, mask, port, behavior, flavor)`
pub fn task_set_exception_ports(
    _symbol: &str,
    ctx: &mut dyn GuestContext,
    _mem: &mut dyn GuestMemory,
    _callbacks: &dyn Callbacks,
) -> Result<()> {
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
        eprintln!(
            "rosemary: task_set_exception_ports(mask {:#x}) accepted but not honoured - a Mach \
             exception message carries this CPU's thread state for a fault inside a translation, \
             not the guest's registers",
            ctx.arg(1) as u32
        );
    }
    // KERN_SUCCESS. The guest asked to be told about faults and will not be.
    ctx.set_ret(0);
    Ok(())
}

/// Say the exception-port sentence once, whichever entry point reached it.
fn announce_exception_ports(symbol: &str, mask: u32) {
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
        eprintln!(
            "rosemary: {symbol}(mask {mask:#x}) accepted but not honoured - a Mach exception \
             message carries this CPU's thread state for a fault inside a translation, not the \
             guest's registers",
        );
    }
}

/// The `..._get_exception_ports` half of the family: `task`, `host`.
fn get_exception_ports(
    symbol: &str,
    ctx: &mut dyn GuestContext,
    mem: &mut dyn GuestMemory,
    _callbacks: &dyn Callbacks,
) -> Result<()> {
    // `masksCnt` is the fourth parameter.
    write_port_count(symbol, ctx.arg(3), mem)?;
    ctx.set_int_ret(0);
    Ok(())
}

/// The `..._swap_exception_ports` half: `task`, `host`, `thread`.
///
/// Ten parameters, of which `masksCnt` is the seventh.
fn swap_exception_ports(
    symbol: &str,
    ctx: &mut dyn GuestContext,
    mem: &mut dyn GuestMemory,
    _callbacks: &dyn Callbacks,
) -> Result<()> {
    announce_exception_ports(symbol, ctx.arg(1) as u32);
    let masks_count = ctx.call_arg(6, symbol, mem)?;
    write_port_count(symbol, masks_count, mem)?;
    ctx.set_int_ret(0);
    Ok(())
}

/// `host_set_exception_ports`, which is [`task_set_exception_ports`] with a
/// `host_priv_t` in front - and which a program without host privileges could
/// not have used anyway.
fn set_exception_ports(
    symbol: &str,
    ctx: &mut dyn GuestContext,
    _mem: &mut dyn GuestMemory,
    _callbacks: &dyn Callbacks,
) -> Result<()> {
    announce_exception_ports(symbol, ctx.arg(1) as u32);
    ctx.set_int_ret(0);
    Ok(())
}

/// Write "no exception ports" through a `mach_msg_type_number_t *`.
fn write_port_count(symbol: &str, at: u64, mem: &mut dyn GuestMemory) -> Result<()> {
    if at == 0 {
        return Ok(());
    }
    // `mach_msg_type_number_t` is `natural_t`, a 32-bit unsigned integer on
    // both architectures.
    mem.write(at, &0u32.to_le_bytes())
        .map_err(|_| AbiError::Memory {
            symbol: symbol.to_string(),
            addr: at,
        })
}

/// One of this module's implementations, in the shape [`crate::shims`] wants.
pub type Shim = crate::shims::CallbackShim;

/// Whether `name` (underscore already stripped) is one of this module's.
pub fn shim_for(name: &str) -> Option<Shim> {
    Some(match name {
        "signal" => bind!(callback "signal" => signal),
        "sigaction" => bind!(callback "sigaction" => sigaction),
        "sigaltstack" => bind!(callback "sigaltstack" => sigaltstack),
        "task_set_exception_ports" => {
            bind!(callback "task_set_exception_ports" => task_set_exception_ports)
        }
        "host_set_exception_ports" => {
            bind!(callback "host_set_exception_ports" => set_exception_ports)
        }
        "task_get_exception_ports" => {
            bind!(callback "task_get_exception_ports" => get_exception_ports)
        }
        "host_get_exception_ports" => {
            bind!(callback "host_get_exception_ports" => get_exception_ports)
        }
        "task_swap_exception_ports" => {
            bind!(callback "task_swap_exception_ports" => swap_exception_ports)
        }
        "host_swap_exception_ports" => {
            bind!(callback "host_swap_exception_ports" => swap_exception_ports)
        }
        "thread_swap_exception_ports" => {
            bind!(callback "thread_swap_exception_ports" => swap_exception_ports)
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use microlift::arch::x86_64::context::RegisterContext;

    /// Records what crossed, and pretends a thunk is the guest address with its
    /// top bit set - enough to tell the two directions apart in an assertion.
    struct Wrapping;

    const WRAP: u64 = 0x8000_0000_0000_0000;

    impl Callbacks for Wrapping {
        fn substitute(&self, _symbol: &str, va: u64) -> Result<u64> {
            Ok(va | WRAP)
        }

        fn unsubstitute(&self, va: u64) -> u64 {
            va & !WRAP
        }
    }

    struct Bytes {
        base: u64,
        bytes: Vec<u8>,
    }

    impl GuestMemory for Bytes {
        fn read(&self, va: u64, out: &mut [u8]) -> core::result::Result<(), machish::Error> {
            let off = (va.wrapping_sub(self.base)) as usize;
            let end = off.checked_add(out.len());
            match end.filter(|e| *e <= self.bytes.len()) {
                Some(e) => {
                    out.copy_from_slice(&self.bytes[off..e]);
                    Ok(())
                }
                None => Err(machish::Error::OutOfBounds {
                    addr: va,
                    len: out.len(),
                }),
            }
        }

        fn write(&mut self, va: u64, data: &[u8]) -> core::result::Result<(), machish::Error> {
            let off = (va.wrapping_sub(self.base)) as usize;
            let end = off.checked_add(data.len());
            match end.filter(|e| *e <= self.bytes.len()) {
                Some(e) => {
                    self.bytes[off..e].copy_from_slice(data);
                    Ok(())
                }
                None => Err(machish::Error::OutOfBounds {
                    addr: va,
                    len: data.len(),
                }),
            }
        }
    }

    fn guest_memory() -> Bytes {
        Bytes {
            base: 0x3_0000_0000,
            bytes: vec![0; 64],
        }
    }

    #[test]
    fn the_struct_is_sixteen_bytes_of_the_shape_both_architectures_use() {
        assert_eq!(std::mem::size_of::<SigAction>(), SigAction::SIZE);
        // The guest's `struct sigaction` is Darwin's, so this is a cross-check against
        // the host's declaration only where the host is a Mac. Under glibc and musl
        // the host's is 152 bytes of a different shape, which is why this shim
        // converts through [`darwin::signal::sigaction`] rather than passing the
        // guest's sixteen bytes along. `darwin::divergent` refuses the name too,
        // but that is not the thing standing between the guest and the host: a
        // shim runs before the divergence check, unconditionally.
        #[cfg(target_os = "macos")]
        assert_eq!(
            std::mem::size_of::<SigAction>(),
            std::mem::size_of::<libc::sigaction>()
        );
        // Round-tripping is what the shim relies on when it rewrites one field
        // and leaves the mask and flags exactly as the guest wrote them.
        let a = SigAction {
            handler: 0x1_0000_1234,
            mask: 0xdead_beef,
            flags: 0x1234_5678,
        };
        let b = SigAction::from_bytes(a.to_bytes());
        assert_eq!((b.handler, b.mask, b.flags), (a.handler, a.mask, a.flags));
    }

    #[test]
    fn the_kernels_sentinels_are_never_wrapped_in_a_thunk() {
        // `SIG_DFL`, `SIG_IGN` and `SIG_ERR` are dispositions, not addresses.
        for sentinel in [0u64, 1, u64::MAX] {
            assert_eq!(outbound("_signal", sentinel, &Wrapping).unwrap(), sentinel);
            assert_eq!(inbound(sentinel, &Wrapping), sentinel);
        }
        assert_eq!(
            outbound("_signal", 0x1_0000_1234, &Wrapping).unwrap(),
            0x1_0000_1234 | WRAP
        );
    }

    #[test]
    fn a_handler_crosses_out_as_a_thunk_and_back_as_the_guests_own_pointer() {
        // The direction that is easy to forget.
        let mut mem = guest_memory();
        let act = SigAction {
            handler: 0x1_0000_1234,
            mask: 0,
            flags: 0,
        };
        mem.write(mem.base, &act.to_bytes()).unwrap();

        let mut ctx = RegisterContext::new();
        ctx.rdi = darwin::signal::signum::SIGUSR1 as u64;
        ctx.rsi = mem.base;
        ctx.rdx = mem.base + 16;
        sigaction("_sigaction", &mut ctx, &mut mem, &Wrapping).expect("install");
        assert_eq!(ctx.rax as i32, 0);

        // Install again, asking for the previous disposition: what comes back
        // must be the guest's own address.
        let mut ctx = RegisterContext::new();
        ctx.rdi = darwin::signal::signum::SIGUSR1 as u64;
        ctx.rsi = 0;
        ctx.rdx = mem.base + 16;
        sigaction("_sigaction", &mut ctx, &mut mem, &Wrapping).expect("query");

        let mut back = [0u8; SigAction::SIZE];
        mem.read(mem.base + 16, &mut back).unwrap();
        assert_eq!(SigAction::from_bytes(back).handler, 0x1_0000_1234);

        // Leave the process as it was found.
        // SAFETY: restoring the default disposition for the signal this test
        // installed a handler for.
        unsafe { darwin::signal::signal(darwin::signal::signum::SIGUSR1, 0) };
    }

    #[test]
    fn a_synchronous_sa_siginfo_handler_is_recorded_and_never_installed() {
        let mut mem = guest_memory();
        let act = SigAction {
            handler: 0x1_0000_1234,
            mask: 0,
            flags: SA_SIGINFO,
        };
        mem.write(mem.base, &act.to_bytes()).unwrap();

        let host = || {
            let mut current = darwin::signal::Disposition::default();
            // SAFETY: a query, which installs nothing.
            unsafe {
                darwin::signal::sigaction(darwin::signal::signum::SIGSEGV, None, Some(&mut current))
            };
            current.handler
        };
        let before = host();
        let mut ctx = RegisterContext::new();
        ctx.rdi = darwin::signal::signum::SIGSEGV as u64;
        ctx.rsi = mem.base;
        sigaction("_sigaction", &mut ctx, &mut mem, &Wrapping).expect("accepted");
        assert_eq!(ctx.rax as i32, 0, "the guest must be told it succeeded");

        // Asked through `darwin`, whose job it is to know that the host's
        // structure is not this one.
        assert_eq!(host(), before, "a disposition was installed anyway");
    }

    #[test]
    fn a_recorded_sa_siginfo_disposition_comes_back_through_oldact() {
        // A program that saves a disposition and restores it later must see what
        // it wrote, not what the host would report - which is the disposition
        // from before the guest ever spoke.
        let mut mem = guest_memory();
        let first = SigAction {
            handler: 0x1_0000_1234,
            mask: 0,
            flags: SA_SIGINFO,
        };
        mem.write(mem.base, &first.to_bytes()).unwrap();

        let mut ctx = RegisterContext::new();
        ctx.rdi = darwin::signal::signum::SIGSEGV as u64;
        ctx.rsi = mem.base;
        sigaction("_sigaction", &mut ctx, &mut mem, &Wrapping).expect("first");

        let second = SigAction {
            handler: 0x1_0000_5678,
            mask: 0,
            flags: SA_SIGINFO,
        };
        mem.write(mem.base, &second.to_bytes()).unwrap();
        let mut ctx = RegisterContext::new();
        ctx.rdi = darwin::signal::signum::SIGSEGV as u64;
        ctx.rsi = mem.base;
        ctx.rdx = mem.base + 16;
        sigaction("_sigaction", &mut ctx, &mut mem, &Wrapping).expect("second");

        let mut back = [0u8; SigAction::SIZE];
        mem.read(mem.base + 16, &mut back).unwrap();
        let back = SigAction::from_bytes(back);
        assert_eq!(
            back.handler, 0x1_0000_1234,
            "the guest's own address, unwrapped"
        );
        assert_eq!(back.flags, SA_SIGINFO);
    }

    #[test]
    fn a_handler_pointer_outside_guest_memory_fails_by_address() {
        let mut mem = guest_memory();
        let mut ctx = RegisterContext::new();
        ctx.rdi = darwin::signal::signum::SIGUSR1 as u64;
        ctx.rsi = 0x9_0000_0000;
        let err = sigaction("_sigaction", &mut ctx, &mut mem, &Wrapping).expect_err("fail");
        assert_eq!(
            err,
            AbiError::Memory {
                symbol: "_sigaction".into(),
                addr: 0x9_0000_0000
            }
        );
    }
}
