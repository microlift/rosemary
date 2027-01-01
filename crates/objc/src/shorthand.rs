// The C spellings are the interface; renaming them would only hide it.
#![allow(non_snake_case)]

use std::ffi::c_void;
use std::mem::size_of;

use crate::object::Id;
use crate::sel::Sel;

/// Send `receiver` a nullary message returning an object.
///
/// # Safety
///
/// `receiver` must be null or a live object.
unsafe fn send0(receiver: Id, sel: Sel) -> Id {
    let Some(class) = (unsafe { crate::object::class_of(receiver) }) else {
        return std::ptr::null_mut();
    };
    crate::class::ensure_initialized(class);
    let Some(imp) = class.method(sel) else {
        return std::ptr::null_mut();
    };
    // SAFETY: a nullary message returning an object is `id (*)(id, SEL)`.
    let f: unsafe extern "C" fn(Id, Sel) -> Id =
        unsafe { std::mem::transmute(imp.implementation()) };
    unsafe { f(receiver, sel) }
}

/// Send `receiver` a one-argument message returning a `BOOL`.
///
/// # Safety
///
/// As [`send0`], and the method must take one word and return a `BOOL`.
unsafe fn send1_bool(receiver: Id, sel: Sel, argument: usize) -> bool {
    let Some(class) = (unsafe { crate::object::class_of(receiver) }) else {
        return false;
    };
    crate::class::ensure_initialized(class);
    let Some(imp) = class.method(sel) else {
        return false;
    };
    let f: unsafe extern "C" fn(Id, Sel, usize) -> bool =
        unsafe { std::mem::transmute(imp.implementation()) };
    unsafe { f(receiver, sel, argument) }
}

/// Stop on a `cls` this runtime did not build.
///
/// The usual one is a guest `class_t` whose registration was refused, which
/// the guest still holds in its class references. Read as a class, its
/// garbage method-table lock hangs the first lookup instead of failing.
fn expect_class(cls: Id, function: &str) {
    if crate::debug::enabled()
        && !cls.is_null()
        && !crate::class::is_known(cls as *const crate::class::Class)
    {
        crate::fail!(
            "{function}({cls:p}): not a class this runtime built; a guest class whose \
             registration was refused (see the refusals logged at load) is the usual cause"
        );
    }
}

pub unsafe extern "C" fn objc_alloc(cls: Id) -> Id {
    expect_class(cls, "objc_alloc");
    // SAFETY: a class is an object.
    unsafe { send0(cls, crate::sel::get("alloc")) }
}

pub unsafe extern "C" fn objc_allocWithZone(cls: Id) -> Id {
    expect_class(cls, "objc_allocWithZone");
    unsafe { send0(cls, crate::sel::get("allocWithZone:")) }
}

pub unsafe extern "C" fn objc_alloc_init(cls: Id) -> Id {
    expect_class(cls, "objc_alloc_init");
    // SAFETY: checked a class above.
    let object = unsafe { send0(cls, crate::sel::get("alloc")) };
    // SAFETY: a freshly allocated object.
    unsafe { send0(object, crate::sel::get("init")) }
}

pub unsafe extern "C" fn objc_opt_new(cls: Id) -> Id {
    expect_class(cls, "objc_opt_new");
    // SAFETY: a class is an object.
    unsafe { send0(cls, crate::sel::get("new")) }
}

pub unsafe extern "C" fn objc_opt_self(object: Id) -> Id {
    crate::debug::validate(object, "objc_opt_self");
    object
}

pub unsafe extern "C" fn objc_opt_class(object: Id) -> *mut c_void {
    if object.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: a live object.
    let Some(class) = (unsafe { crate::object::class_of(object) }) else {
        return std::ptr::null_mut();
    };
    // A class answers `-class` with itself, not with its metaclass, so the
    // metaclass hop `object_getClass` would take has to be undone here.
    match class.is_meta() {
        true => object,
        false => crate::class::ptr(class) as *mut c_void,
    }
}

pub unsafe extern "C" fn objc_opt_isKindOfClass(object: Id, cls: *const c_void) -> bool {
    // SAFETY: a live object, and a class pointer.
    unsafe { send1_bool(object, crate::sel::get("isKindOfClass:"), cls as usize) }
}

pub unsafe extern "C" fn objc_opt_respondsToSelector(object: Id, sel: Sel) -> bool {
    // SAFETY: a live object, and a selector.
    unsafe { send1_bool(object, crate::sel::get("respondsToSelector:"), sel as usize) }
}

/// `@property` accessors the compiler folds, for a property whose ivar it names
/// by byte offset.
///
/// The atomic spellings are not atomic here. Making them so needs a per-property
/// lock, and nothing in this tree has yet produced a program that races a
/// property; when one does, the fix belongs here and not at the call site.
pub unsafe extern "C" fn objc_getProperty(
    receiver: Id,
    _sel: Sel,
    offset: isize,
    _atomic: bool,
) -> Id {
    if receiver.is_null() {
        return std::ptr::null_mut();
    }
    crate::debug::validate_range(receiver, offset, size_of::<Id>(), "objc_getProperty");
    // SAFETY: the compiler computed `offset` against this object's own class.
    let value = unsafe { *((receiver as *const u8).offset(offset) as *const Id) };
    crate::arc::autorelease(crate::arc::retain(value))
}

/// `objc_setProperty`'s `shouldCopy` for a property that takes a mutable copy.
const MUTABLE_COPY: i8 = 2;

pub unsafe extern "C" fn objc_setProperty(
    receiver: Id,
    _sel: Sel,
    offset: isize,
    value: Id,
    _atomic: bool,
    copy: i8,
) {
    // SAFETY: as `objc_getProperty`.
    unsafe {
        match copy {
            0 => store_property(receiver, offset, value),
            MUTABLE_COPY => store_property_copy(receiver, offset, value, "mutableCopy"),
            _ => store_property_copy(receiver, offset, value, "copy"),
        }
    }
}

/// The specialized spellings, whose arguments are in a different order from
/// [`objc_setProperty`]'s: no `atomic` or `copy`, because the name says both.
pub unsafe extern "C" fn objc_setProperty_atomic(
    receiver: Id,
    _sel: Sel,
    value: Id,
    offset: isize,
) {
    unsafe { store_property(receiver, offset, value) }
}

pub unsafe extern "C" fn objc_setProperty_nonatomic(
    receiver: Id,
    _sel: Sel,
    value: Id,
    offset: isize,
) {
    unsafe { store_property(receiver, offset, value) }
}

pub unsafe extern "C" fn objc_setProperty_atomic_copy(
    receiver: Id,
    _sel: Sel,
    value: Id,
    offset: isize,
) {
    unsafe { store_property_copy(receiver, offset, value, "copy") }
}

pub unsafe extern "C" fn objc_setProperty_nonatomic_copy(
    receiver: Id,
    _sel: Sel,
    value: Id,
    offset: isize,
) {
    unsafe { store_property_copy(receiver, offset, value, "copy") }
}

/// The getter and setter of a struct-typed property. Not atomic, for the
/// reason the object accessors above are not; `has_strong` only matters to a
/// garbage collector.
pub unsafe extern "C" fn objc_copyStruct(
    dest: *mut c_void,
    src: *const c_void,
    size: isize,
    _atomic: bool,
    _has_strong: bool,
) {
    if size <= 0 {
        return;
    }
    // SAFETY: the compiler passes an ivar and a local of `size` bytes each.
    unsafe { std::ptr::copy(src as *const u8, dest as *mut u8, size as usize) };
}

/// `void (*)(void *dest, const void *src)`: a C++ copy assignment.
type CopyHelper = unsafe extern "C" fn(*mut c_void, *const c_void);

/// The getter and setter of an atomic property whose type is a C++ class: the
/// compiler's copy, with no other atomic copy running.
pub unsafe extern "C" fn objc_copyCppObjectAtomic(
    dest: *mut c_void,
    src: *const c_void,
    copy: CopyHelper,
) {
    // One lock where Apple's stripes them by address, since nothing says which
    // side is the property. Reentrant: a copy may read another such property.
    static COPYING: u64 = 0;
    let lock = (&raw const COPYING).cast_mut().cast();
    crate::arc::sync_enter(lock);
    // SAFETY: the compiler's helper for the type of both.
    unsafe { copy(dest, src) };
    crate::arc::sync_exit(lock);
}

/// `id (*objc_exception_preprocessor)(id exception)`.
type ExceptionPreprocessor = unsafe extern "C" fn(Id) -> Id;

unsafe extern "C" fn keep_exception(exception: Id) -> Id {
    exception
}

/// One pointer, for the reason [`crate::api::DEFAULT_GET_CLASS_HOOK`] is.
pub(crate) static DEFAULT_EXCEPTION_PREPROCESSOR: ExceptionPreprocessor = keep_exception;

static PREPROCESSOR: std::sync::Mutex<ExceptionPreprocessor> =
    std::sync::Mutex::new(DEFAULT_EXCEPTION_PREPROCESSOR);

/// Install what sees every exception as it is thrown, answering with what did.
pub unsafe extern "C" fn objc_setExceptionPreprocessor(
    preprocessor: ExceptionPreprocessor,
) -> ExceptionPreprocessor {
    let mut installed = PREPROCESSOR.lock().unwrap_or_else(|e| e.into_inner());
    std::mem::replace(&mut *installed, preprocessor)
}

/// The exception to throw for `exception`, once the preprocessor has seen it.
///
/// # Safety
///
/// `exception` is a live object about to be thrown.
pub unsafe fn preprocess_exception(exception: Id) -> Id {
    let preprocessor = *PREPROCESSOR.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: a preprocessor, given what one takes.
    unsafe { preprocessor(exception) }
}

/// # Safety
///
/// `offset` must be an ivar offset of `receiver`'s own class.
unsafe fn store_property(receiver: Id, offset: isize, value: Id) {
    if receiver.is_null() {
        return;
    }
    crate::debug::validate_range(receiver, offset, size_of::<Id>(), "objc_setProperty");
    let slot = unsafe { (receiver as *mut u8).offset(offset) as *mut Id };
    unsafe { crate::api::objc_storeStrong(slot, value) };
}

/// Store what `value` answers to `copy`, or `value` itself where its class does
/// not implement that.
///
/// # Safety
///
/// As [`store_property`], and `copy` names a nullary message returning an object
/// the sender owns.
unsafe fn store_property_copy(receiver: Id, offset: isize, value: Id, copy: &str) {
    // SAFETY: a live object or null.
    let copied = unsafe { send0(value, crate::sel::get(copy)) };
    if copied.is_null() {
        return unsafe { store_property(receiver, offset, value) };
    }
    unsafe { store_property(receiver, offset, copied) };
    // The property holds its own reference now.
    crate::arc::release(copied);
}

/// `objc_retainBlock` is `_Block_copy` under another name.
///
/// A stack block has to be *copied*, not retained: retaining without copying
/// would hand back a pointer into a frame that is about to go away. See
/// [`crate::block`], which is this tree's libclosure.
pub unsafe extern "C" fn objc_retainBlock(block: Id) -> Id {
    crate::block::copy(block)
}

/// The handler `objc_setEnumerationMutationHandler` installed, or zero.
static MUTATION_HANDLER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Mutating a collection while enumerating it: the program's handler if it set
/// one, otherwise a named abort, as on Apple's.
pub unsafe extern "C" fn objc_enumerationMutation(object: Id) {
    let handler = MUTATION_HANDLER.load(std::sync::atomic::Ordering::Acquire);
    if handler != 0 {
        // SAFETY: only `objc_setEnumerationMutationHandler` stores here, and it
        // stores a `void (*)(id)`.
        let handler: unsafe extern "C" fn(Id) = unsafe { std::mem::transmute(handler) };
        return unsafe { handler(object) };
    }
    // SAFETY: a live object.
    let class = unsafe { crate::object::class_of(object) };
    crate::fail!(
        "collection was mutated while being enumerated: {}",
        class.map_or("nil", |c| c.name_str())
    );
}

pub unsafe extern "C" fn objc_setEnumerationMutationHandler(
    handler: Option<unsafe extern "C" fn(Id)>,
) {
    let handler = handler.map_or(0, |h| h as usize);
    MUTATION_HANDLER.store(handler, std::sync::atomic::Ordering::Release);
}

/// The `std::terminate` an uncaught Objective-C exception reaches.
pub unsafe extern "C" fn objc_terminate() -> ! {
    crate::fail!("objc_terminate");
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHILD: &str = "ROSEMARY_OBJC_ALLOC_CHILD";

    #[test]
    fn allocating_from_a_pointer_that_is_not_a_class_stops_with_its_name() {
        if std::env::var(CHILD).is_ok() {
            // The class check is one of the `--objc-debug` checks.
            crate::debug::enable();
            crate::bootstrap();
            // Shaped like a guest `class_t` that never registered: an `isa`
            // word and nothing this runtime made.
            let raw = [0usize; 8];
            // SAFETY: the call is expected to stop before using it.
            unsafe { objc_alloc(raw.as_ptr() as Id) };
            return;
        }
        crate::bootstrap();
        let class = crate::class::lookup(c"NSObject").expect("the runtime's own");
        // SAFETY: a registered class.
        let object = unsafe { objc_alloc(crate::class::ptr(class) as Id) };
        assert!(!object.is_null());
        crate::arc::release(object);

        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "shorthand::tests::allocating_from_a_pointer_that_is_not_a_class_stops_with_its_name",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .expect("run child");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "survived: {stderr}");
        assert!(
            stderr.contains("objc_alloc(") && stderr.contains("not a class"),
            "{stderr}"
        );
    }

    /// A `copy` property holds the one reference `-copy` answered with.
    #[test]
    fn a_copy_property_owns_its_copy_once() {
        unsafe extern "C" fn copy(receiver: Id, _sel: Sel) -> Id {
            // SAFETY: a live instance, whose class makes another.
            let class = unsafe { crate::object::class_of(receiver) }.expect("a class");
            crate::object::create_instance(class, 0)
        }
        crate::bootstrap();
        let root = crate::class::lookup(c"NSObject");
        let class = crate::class::allocate_pair(root, c"RosemaryTestCopied", 0).expect("new");
        class.replace_method(
            crate::sel::get("copy"),
            copy as crate::class::Imp,
            c"@16@0:8",
        );
        crate::class::register_pair(class);
        let value = crate::object::create_instance(class, 0);
        let owner = crate::object::create_instance(root.expect("the root class"), size_of::<Id>());
        let offset = size_of::<Id>() as isize;
        // SAFETY: the extra bytes of `owner` are one slot at `offset`.
        let slot = || unsafe { *((owner as *const u8).offset(offset) as *const Id) };

        // SAFETY: as above.
        unsafe { objc_setProperty(owner, std::ptr::null(), offset, value, false, 0) };
        assert_eq!(slot(), value);
        // SAFETY: as above.
        unsafe { objc_setProperty(owner, std::ptr::null(), offset, value, false, 1) };
        assert_ne!(slot(), value);
        assert_eq!(crate::arc::retain_count(slot()), 1);
        assert_eq!(crate::arc::retain_count(value), 1);

        crate::arc::release(slot());
        crate::arc::release(value);
        crate::arc::release(owner);
    }
}
