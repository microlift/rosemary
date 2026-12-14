use core::ffi::c_void;

use microlift::arch::x86_64::context::RegisterContext;

use crate::abi::{Callbacks, GuestMemory, Result};

use super::host::builtin_or_host;
use super::set_int_return;
use crate::shims::bind;

/// `kern_return_t IOServiceAddMatchingNotification( IONotificationPortRef, const
/// io_name_t, CFDictionaryRef, IOServiceMatchingCallback, void *, io_iterator_t *)`
type AddMatchingNotificationFn = unsafe extern "C" fn(
    *mut c_void,
    *const c_void,
    *const c_void,
    *mut c_void,
    *mut c_void,
    *mut u32,
) -> i32;

fn add_matching_notification(
    symbol: &str,
    ctx: &mut RegisterContext,
    _mem: &mut dyn GuestMemory,
    callbacks: &dyn Callbacks,
) -> Result<()> {
    let address = builtin_or_host(symbol)?;
    // SAFETY: the declaration from IOKitLib.h, resolved by name.
    let host = unsafe { core::mem::transmute::<u64, AddMatchingNotificationFn>(address) };

    // The callback is the fourth argument.
    let callback = callbacks.substitute(symbol, ctx.rcx)?;
    let status = unsafe {
        host(
            ctx.rdi as *mut c_void,
            ctx.rsi as *const c_void,
            ctx.rdx as *const c_void,
            callback as *mut c_void,
            ctx.r8 as *mut c_void,
            ctx.r9 as *mut u32,
        )
    };
    set_int_return(ctx, status);
    Ok(())
}

/// `kOSNotificationMessageID`, the only message the host acts on.
const NOTIFICATION_MESSAGE_ID: u32 = 53;
const MACH_MSGH_BITS_COMPLEX: u32 = 0x8000_0000;
/// `mach_msg_header_t`'s size, and its `msgh_size` and `msgh_id`.
const HEADER_SIZE: usize = 24;
const MSGH_SIZE: usize = 4;
const MSGH_ID: usize = 20;
const BODY_SIZE: usize = 4;
const PORT_DESCRIPTOR_SIZE: usize = 12;
/// `OSNotificationHeader64.reference[kIOAsyncCalloutFuncIndex]`.
const CALLOUT_FUNCTION: usize = 16;

/// Where a notification message keeps the function it is to be dispatched to, if it
/// is one and is long enough to have it.
fn callout_slot(message: &[u8]) -> Option<core::ops::Range<usize>> {
    let word = |at: usize| {
        let bytes = message.get(at..at + 4)?;
        Some(u32::from_le_bytes(bytes.try_into().unwrap()))
    };
    if word(MSGH_ID)? != NOTIFICATION_MESSAGE_ID {
        return None;
    }
    let mut notification = HEADER_SIZE;
    if word(0)? & MACH_MSGH_BITS_COMPLEX != 0 {
        let descriptors = word(HEADER_SIZE)? as usize;
        notification += BODY_SIZE + descriptors.checked_mul(PORT_DESCRIPTOR_SIZE)?;
    }
    let at = notification + CALLOUT_FUNCTION;
    (at + size_of::<u64>() <= message.len()).then_some(at..at + size_of::<u64>())
}

type DispatchCalloutFn = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void);

/// `void IODispatchCalloutFromMessage(void *unused, mach_msg_header_t *msg, void *reference)`
///
/// The host calls the function the message names, so it is given a copy that names
/// something it can call.
fn dispatch_callout_from_message(
    symbol: &str,
    ctx: &mut RegisterContext,
    mem: &mut dyn GuestMemory,
    callbacks: &dyn Callbacks,
) -> Result<()> {
    let address = builtin_or_host(symbol)?;
    // SAFETY: the declaration from IOKitLib.h, resolved by name.
    let host = unsafe { core::mem::transmute::<u64, DispatchCalloutFn>(address) };

    let size = mem.read_u32(ctx.rsi + MSGH_SIZE as u64, symbol)? as usize;
    let mut message = mem.read_bytes(ctx.rsi, size.max(HEADER_SIZE), symbol)?;
    let Some(slot) = callout_slot(&message) else {
        return Ok(());
    };
    let function = u64::from_le_bytes(message[slot.clone()].try_into().unwrap());
    let callable = callbacks.substitute(symbol, function)?;
    message[slot].copy_from_slice(&callable.to_le_bytes());
    // SAFETY: a whole message, which the host reads and does not keep.
    unsafe {
        host(
            ctx.rdi as *mut c_void,
            message.as_mut_ptr().cast(),
            ctx.rdx as *mut c_void,
        )
    };
    Ok(())
}

pub type Shim = crate::signal::Shim;

pub fn shim_for(name: &str) -> Option<Shim> {
    match name {
        "IOServiceAddMatchingNotification" => {
            Some(bind!(callback "IOServiceAddMatchingNotification" => add_matching_notification))
        }
        "IODispatchCalloutFromMessage" => {
            Some(bind!(callback "IODispatchCalloutFromMessage" => dispatch_callout_from_message))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(bits: u32, id: u32, len: usize) -> Vec<u8> {
        let mut m = vec![0; len];
        m[0..4].copy_from_slice(&bits.to_le_bytes());
        m[MSGH_ID..MSGH_ID + 4].copy_from_slice(&id.to_le_bytes());
        m
    }

    #[test]
    fn a_callout_is_found_past_the_messages_descriptors() {
        let simple = message(0, NOTIFICATION_MESSAGE_ID, 128);
        assert_eq!(callout_slot(&simple), Some(40..48));

        let mut complex = message(MACH_MSGH_BITS_COMPLEX, NOTIFICATION_MESSAGE_ID, 128);
        complex[HEADER_SIZE] = 1;
        assert_eq!(callout_slot(&complex), Some(56..64));
    }

    #[test]
    fn a_message_with_no_callout_has_no_slot() {
        assert_eq!(callout_slot(&message(0, 70, 128)), None);
        assert_eq!(callout_slot(&message(0, NOTIFICATION_MESSAGE_ID, 47)), None);
        let mut endless = message(MACH_MSGH_BITS_COMPLEX, NOTIFICATION_MESSAGE_ID, 128);
        endless[HEADER_SIZE..HEADER_SIZE + 4].fill(0xff);
        assert_eq!(callout_slot(&endless), None);
    }
}
