//! Blocks handed from one runtime's code to the other's.
//!
//! Each crosses as a new block of the receiving runtime's that holds a
//! reference to the original and converts a call's arguments on its way there.

use std::ffi::{CStr, c_char, c_void};
use std::sync::{Arc, OnceLock};

use objc::object::Id;

use super::call::{self, Reply, entry_point};
use super::encoding::{Signature, Type};
use super::host::{self, HostId, Retained};
use crate::guest::warn_once;

/// `Block_private.h`'s flags.
const HAS_SMALL_DESCRIPTOR: i32 = 1 << 22;
const HAS_COPY_DISPOSE: i32 = 1 << 25;
const HAS_SIGNATURE: i32 = 1 << 30;

/// A block literal, in either runtime, that captures an `Arc<T>`.
#[repr(C)]
struct Literal<T> {
    isa: *const c_void,
    flags: i32,
    reserved: i32,
    invoke: *const c_void,
    descriptor: *const Descriptor<T>,
    capture: *const T,
}

#[repr(C)]
struct Descriptor<T> {
    reserved: usize,
    size: usize,
    copy: unsafe extern "C" fn(*mut Literal<T>, *const Literal<T>),
    dispose: unsafe extern "C" fn(*mut Literal<T>),
    signature: *const c_char,
}

impl<T> Descriptor<T> {
    const fn new(signature: *const c_char) -> Descriptor<T> {
        Descriptor {
            reserved: 0,
            size: size_of::<Literal<T>>(),
            copy: copy_capture::<T>,
            dispose: dispose_capture::<T>,
            signature,
        }
    }
}

unsafe extern "C" fn copy_capture<T>(_to: *mut Literal<T>, from: *const Literal<T>) {
    // SAFETY: a literal made here, whose capture came from `Arc::into_raw`.
    unsafe { Arc::increment_strong_count((*from).capture) };
}

unsafe extern "C" fn dispose_capture<T>(block: *mut Literal<T>) {
    // SAFETY: as above; the reference the copy took.
    unsafe { Arc::decrement_strong_count((*block).capture) };
}

/// A reference to `block`, which is moved off the stack if it is there.
fn host_copy(block: HostId) -> Retained {
    // SAFETY: nil or a live block of the host's.
    Retained::owned(unsafe { host::retain_block(block) })
}

/// Call `literal`'s `invoke` with `registers`.
///
/// # Safety
///
/// `literal` must be a block of the signature the registers were made for.
unsafe fn invoke(literal: usize, registers: &call::Registers, returns: &Type) -> Reply {
    // SAFETY: the two runtimes' literals begin alike.
    unsafe {
        let function = (*(literal as *const Literal<()>)).invoke;
        call::block(function, literal, registers, returns)
    }
}

// -- The host calling a guest's block ----------------------------------------

struct GuestBlock {
    /// A copy the guest's runtime made.
    block: usize,
    signature: Signature,
}

impl Drop for GuestBlock {
    fn drop(&mut self) {
        let block = self.block;
        // The guest's dispose helpers are its code, and its captures are
        // views and delegates as often as not.
        host::on_main(move || call::in_guest(|| objc::block::release(block as Id)));
    }
}

/// The signature the compiler left in a block's descriptor.
///
/// # Safety
///
/// `block` must be a live block.
unsafe fn signature_of(block: Id) -> Option<Signature> {
    // SAFETY: the flags say which of the descriptor's fields exist.
    unsafe {
        let literal = block as *const Literal<()>;
        let flags = (*literal).flags;
        if flags & HAS_SIGNATURE == 0 || flags & HAS_SMALL_DESCRIPTOR != 0 {
            return None;
        }
        let descriptor = (*literal).descriptor;
        let signature = match flags & HAS_COPY_DISPOSE {
            // Without helpers, the signature is where the first would be.
            0 => *(&raw const (*descriptor).copy).cast::<*const c_char>(),
            _ => (*descriptor).signature,
        };
        (!signature.is_null())
            .then(|| CStr::from_ptr(signature))
            .and_then(|signature| Signature::block(signature.to_bytes()))
    }
}

/// A host block that calls a guest's, in the current host pool.
pub fn to_host(block: Id) -> Result<HostId, String> {
    if block.is_null() {
        return Ok(std::ptr::null_mut());
    }
    // SAFETY: an argument the guest passed for a block.
    let signature =
        unsafe { signature_of(block) }.ok_or("a block that does not carry its signature")?;
    if let Some(what) = signature.unsupported() {
        return Err(format!("a block that takes or returns {what}"));
    }
    if signature.returns == Type::Double {
        return Err("a block that returns a double".to_string());
    }
    struct Shared(Descriptor<GuestBlock>);
    // SAFETY: immutable.
    unsafe impl Sync for Shared {}
    static DESCRIPTOR: Shared = Shared(Descriptor::new(std::ptr::null()));
    let capture = Arc::new(GuestBlock {
        block: objc::block::copy(block) as usize,
        signature,
    });
    let literal = Literal {
        isa: stack_block_class(),
        flags: HAS_COPY_DISPOSE,
        reserved: 0,
        invoke: call_guest as *const c_void,
        descriptor: &DESCRIPTOR.0,
        capture: Arc::as_ptr(&capture),
    };
    let copy = host_copy((&raw const literal).cast_mut().cast());
    Ok(host::autorelease(copy.into_raw()))
}

fn stack_block_class() -> *const c_void {
    static CLASS: OnceLock<usize> = OnceLock::new();
    *CLASS.get_or_init(|| host::class(c"__NSStackBlock__") as usize) as *const c_void
}

entry_point!(
    call_guest(literal: *const Literal<GuestBlock>) -> usize,
    |registers| {
        // The guest may release the block, by way of the host, while it runs.
        let guest = unsafe {
            Arc::increment_strong_count((*literal).capture);
            Arc::from_raw((*literal).capture)
        };
        call::in_guest(|| {
            let mut blocks = Vec::new();
            let result = call::to_guest(&guest.signature, &registers, &mut blocks).and_then(|to| {
                // SAFETY: the guest's block, and arguments of its own signature.
                let reply = unsafe { invoke(guest.block, &to, &guest.signature.returns) };
                call::result_to_host(reply, &guest.signature.returns)
            });
            result.map_or_else(
                |why| {
                    warn_once(&format!(
                        "a completion handler was not called: {why} is not forwarded"
                    ));
                    0
                },
                |reply| reply.word,
            )
        })
    }
);

// -- The guest calling a host's block ----------------------------------------

struct HostBlock {
    block: Retained,
    signature: Signature,
}

// SAFETY: a block is called on whichever thread its holder chooses.
unsafe impl Sync for HostBlock {}

/// A guest block this holds a reference to.
pub struct Guest(Id);

impl Guest {
    pub fn get(&self) -> Id {
        self.0
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        objc::block::release(self.0);
    }
}

/// A guest block that calls a host's of signature `signature`.
pub fn to_guest(block: HostId, signature: &Signature) -> Guest {
    let capture = Arc::new(HostBlock {
        block: host_copy(block),
        signature: signature.clone(),
    });
    let class = objc::class::lookup(c"__NSStackBlock__").expect("registered by `objc::block`");
    let literal = Literal {
        isa: objc::class::ptr(class).cast(),
        flags: HAS_COPY_DISPOSE | HAS_SIGNATURE,
        reserved: 0,
        invoke: call_host as *const c_void,
        descriptor: descriptor_for(signature),
        capture: Arc::as_ptr(&capture),
    };
    Guest(objc::block::copy((&raw const literal).cast_mut().cast()))
}

/// The descriptor of blocks with `signature`, which the guest's runtime may
/// read for as long as the process runs.
fn descriptor_for(signature: &Signature) -> *const Descriptor<HostBlock> {
    static MADE: std::sync::Mutex<Vec<(Signature, usize)>> = std::sync::Mutex::new(Vec::new());
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, descriptor)) = made.iter().find(|(known, _)| known == signature) {
        return *descriptor as *const _;
    }
    let encoding = std::ffi::CString::new(signature.encode_block()).expect("no NUL in an encoding");
    let descriptor = Box::leak(Box::new(Descriptor::new(encoding.into_raw())));
    made.push((signature.clone(), std::ptr::from_ref(descriptor) as usize));
    descriptor
}

entry_point!(
    call_host(literal: *const Literal<HostBlock>) -> usize,
    |registers| {
        // SAFETY: the literal made above, kept alive by its caller.
        let host = unsafe {
            Arc::increment_strong_count((*literal).capture);
            Arc::from_raw((*literal).capture)
        };
        let _pool = host::Pool::new();
        let result = call::to_host(&host.signature, &registers, |_, object| {
            super::value::to_host(object)
        })
        .and_then(|to| {
            // SAFETY: the host's block, and arguments of its own signature.
            let reply = unsafe { invoke(host.block.get() as usize, &to, &host.signature.returns) };
            call::result_to_guest(reply, &host.signature.returns)
        });
        result.map_or_else(
            |why| {
                warn_once(&format!(
                    "WebKit's handler was not called: {why} is not forwarded"
                ));
                0
            },
            |reply| reply.word,
        )
    }
);
