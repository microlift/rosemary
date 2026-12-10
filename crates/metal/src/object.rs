use std::ffi::CStr;

use objc::class::Class;
use objc::object::Id;

#[repr(C)]
pub(crate) struct Object<T> {
    isa: *const Class,
    body: T,
}

/// Declare a Metal class whose instances carry a `T`, and keep each one's
/// reference count in a word after it: a frame retains and releases Metal
/// objects by the thousand, and the runtime's shared table locks for each.
pub(crate) fn register<T>(name: &CStr) -> &'static Class {
    corefoundation::base::register_counted_inline(name, None, size_of::<Object<T>>(), false)
}

/// Allocate one instance of a declared class and install its body. Never
/// null: see [`make_with`].
pub(crate) fn make<T>(name: &CStr, body: T) -> Id {
    make_with(name, move || body)
}

/// [`make`] with a body built only once its memory exists, so that a large one,
/// such as an encoder's kilobytes of binding tables, is written straight into the
/// instance rather than built elsewhere and copied in.
///
/// A failed allocation aborts, as Apple's `+alloc` does through its bad-alloc
/// handler: a body often holds Vulkan objects and references only its class's
/// `-dealloc` knows how to give back, so it cannot simply be dropped.
pub(crate) fn make_with<T>(name: &CStr, body: impl FnOnce() -> T) -> Id {
    let class = objc::class::lookup(name).expect("Metal is bootstrapped");
    assert!(
        class.instance_size() >= size_of::<Object<T>>(),
        "{} was registered smaller than its body",
        class.name_str()
    );
    // Not zeroed first: the body is written whole below.
    let object = objc::object::create_instance_unzeroed(class) as *mut Object<T>;
    if object.is_null() {
        std::alloc::handle_alloc_error(
            std::alloc::Layout::from_size_align(class.instance_size(), align_of::<Object<T>>())
                .expect("an instance size the runtime accepted"),
        );
    }
    // SAFETY: a fresh instance of the layout `register::<T>` declared, whose
    // body is uninitialized memory this call establishes without dropping.
    unsafe { std::ptr::addr_of_mut!((*object).body).write(body()) };
    object as Id
}

/// Install the body of an instance the Objective-C runtime allocated, which
/// is how a class a guest makes with `+alloc` and `-init` gets one.
///
/// # Safety
///
/// `receiver` must be an instance of a class declared for this `T` whose body
/// has not been established, or has been dropped since.
pub(crate) unsafe fn init<T>(receiver: Id, body: T) {
    // SAFETY: the caller guarantees the layout; the old body is not dropped,
    // because there is none.
    unsafe { std::ptr::addr_of_mut!((*(receiver as *mut Object<T>)).body).write(body) };
}

/// The body of an object of a class declared with `register::<T>`.
///
/// # Safety
///
/// `receiver` must be an instance of a class declared for this `T`. Every
/// caller is a method implementation registered on exactly that class.
pub(crate) unsafe fn body<'a, T>(receiver: Id) -> &'a mut T {
    // SAFETY: the caller guarantees the receiver's layout.
    unsafe { &mut (*(receiver as *mut Object<T>)).body }
}

/// Where the body of an object is, for one whose parts different threads use.
///
/// # Safety
/// As [`body`]'s, without claiming access to any of it.
pub(crate) unsafe fn body_ptr<T>(receiver: Id) -> *mut T {
    // SAFETY: the caller guarantees the receiver's layout.
    unsafe { std::ptr::addr_of_mut!((*(receiver as *mut Object<T>)).body) }
}

/// Read a live body's fields without claiming exclusive access.
///
/// # Safety
/// `receiver` has this layout; concurrent mutation must use interior mutability.
pub(crate) unsafe fn body_ref<'a, T>(receiver: Id) -> &'a T {
    unsafe { &(*(receiver as *const Object<T>)).body }
}

/// Whether `object` is an instance of `name` or one of its subclasses.
pub(crate) fn is_kind(object: Id, name: &CStr) -> bool {
    let Some(class) = objc::class::lookup(name) else {
        return false;
    };
    // SAFETY: null, or an object this runtime allocated.
    unsafe { objc::object::class_of(object) }.is_some_and(|actual| {
        actual
            .chain()
            .any(|candidate| std::ptr::eq(candidate, class))
    })
}

macro_rules! methods {
    ($class:expr, { $( $sel:literal => $imp:expr, $types:literal );* $(;)? }) => {{
        let class: &'static objc::class::Class = $class;
        $(
            class.replace_method(
                objc::sel::get($sel),
                $imp as *const std::ffi::c_void,
                $types,
            );
        )*
    }};
}

pub(crate) use methods;
