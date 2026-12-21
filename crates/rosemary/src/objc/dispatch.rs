use machish::resolve::SyntheticDylib;

/// A runtime entry point the guest may call, in [`RUNTIME`].
pub(super) struct Runtime {
    /// The C name, as `dlsym` spells it: no leading underscore.
    pub(super) name: &'static str,
}

/// The runtime surface a guest reaches, **sorted by name**.
pub(super) static RUNTIME: &[Runtime] = &[
    Runtime {
        name: "_objc_realizeClassFromSwift",
    },
    Runtime {
        name: "_objc_rootAutorelease",
    },
    Runtime {
        name: "class_addIvar",
    },
    Runtime {
        name: "class_addMethod",
    },
    Runtime {
        name: "class_addProperty",
    },
    Runtime {
        name: "class_addProtocol",
    },
    Runtime {
        name: "class_conformsToProtocol",
    },
    Runtime {
        name: "class_copyIvarList",
    },
    Runtime {
        name: "class_copyMethodList",
    },
    Runtime {
        name: "class_copyPropertyList",
    },
    Runtime {
        name: "class_copyProtocolList",
    },
    Runtime {
        name: "class_createInstance",
    },
    Runtime {
        name: "class_getClassMethod",
    },
    Runtime {
        name: "class_getImageName",
    },
    Runtime {
        name: "class_getInstanceMethod",
    },
    Runtime {
        name: "class_getInstanceSize",
    },
    Runtime {
        name: "class_getInstanceVariable",
    },
    Runtime {
        name: "class_getIvarLayout",
    },
    Runtime {
        name: "class_getMethodImplementation",
    },
    Runtime {
        name: "class_getName",
    },
    Runtime {
        name: "class_getProperty",
    },
    Runtime {
        name: "class_getSuperclass",
    },
    Runtime {
        name: "class_getVersion",
    },
    Runtime {
        name: "class_isMetaClass",
    },
    Runtime {
        name: "class_replaceMethod",
    },
    Runtime {
        name: "class_replaceProperty",
    },
    Runtime {
        name: "class_respondsToSelector",
    },
    Runtime {
        name: "class_setSuperclass",
    },
    Runtime {
        name: "class_setVersion",
    },
    Runtime {
        name: "ivar_getName",
    },
    Runtime {
        name: "ivar_getOffset",
    },
    Runtime {
        name: "method_exchangeImplementations",
    },
    Runtime {
        name: "method_getImplementation",
    },
    Runtime {
        name: "method_getTypeEncoding",
    },
    Runtime {
        name: "method_setImplementation",
    },
    Runtime { name: "objc_alloc" },
    Runtime {
        name: "objc_allocWithZone",
    },
    Runtime {
        name: "objc_alloc_init",
    },
    Runtime {
        name: "objc_allocateClassPair",
    },
    Runtime {
        name: "objc_allocateProtocol",
    },
    Runtime {
        name: "objc_autorelease",
    },
    Runtime {
        name: "objc_autoreleasePoolPop",
    },
    Runtime {
        name: "objc_autoreleasePoolPush",
    },
    Runtime {
        name: "objc_autoreleaseReturnValue",
    },
    Runtime {
        name: "objc_constructInstance",
    },
    Runtime {
        name: "objc_copyClassNamesForImage",
    },
    Runtime {
        name: "objc_copyProtocolList",
    },
    Runtime {
        name: "objc_copyStruct",
    },
    Runtime {
        name: "objc_copyWeak",
    },
    Runtime {
        name: "objc_destroyWeak",
    },
    Runtime {
        name: "objc_destructInstance",
    },
    Runtime {
        name: "objc_disposeClassPair",
    },
    Runtime {
        name: "objc_enumerationMutation",
    },
    Runtime {
        name: "objc_getClass",
    },
    Runtime {
        name: "objc_getClassList",
    },
    Runtime {
        name: "objc_getMetaClass",
    },
    Runtime {
        name: "objc_getProperty",
    },
    Runtime {
        name: "objc_getProtocol",
    },
    Runtime {
        name: "objc_getRequiredClass",
    },
    Runtime {
        name: "objc_initWeak",
    },
    Runtime {
        name: "objc_loadClassref",
    },
    Runtime {
        name: "objc_loadWeak",
    },
    Runtime {
        name: "objc_loadWeakRetained",
    },
    Runtime {
        name: "objc_lookUpClass",
    },
    Runtime {
        name: "objc_moveWeak",
    },
    Runtime {
        name: "objc_opt_class",
    },
    Runtime {
        name: "objc_opt_isKindOfClass",
    },
    Runtime {
        name: "objc_opt_new",
    },
    Runtime {
        name: "objc_opt_respondsToSelector",
    },
    Runtime {
        name: "objc_opt_self",
    },
    Runtime {
        name: "objc_readClassPair",
    },
    Runtime {
        name: "objc_registerClassPair",
    },
    Runtime {
        name: "objc_registerProtocol",
    },
    Runtime {
        name: "objc_release",
    },
    Runtime {
        name: "objc_retain",
    },
    Runtime {
        name: "objc_retainAutorelease",
    },
    Runtime {
        name: "objc_retainAutoreleaseReturnValue",
    },
    Runtime {
        name: "objc_retainAutoreleasedReturnValue",
    },
    Runtime {
        name: "objc_retainBlock",
    },
    Runtime {
        name: "objc_setHook_getClass",
    },
    Runtime {
        name: "objc_setHook_getImageName",
    },
    Runtime {
        name: "objc_setHook_lazyClassNamer",
    },
    Runtime {
        name: "objc_setProperty",
    },
    Runtime {
        name: "objc_setProperty_atomic",
    },
    Runtime {
        name: "objc_setProperty_atomic_copy",
    },
    Runtime {
        name: "objc_setProperty_nonatomic",
    },
    Runtime {
        name: "objc_setProperty_nonatomic_copy",
    },
    Runtime {
        name: "objc_storeStrong",
    },
    Runtime {
        name: "objc_storeWeak",
    },
    Runtime {
        name: "objc_sync_enter",
    },
    Runtime {
        name: "objc_sync_exit",
    },
    Runtime {
        name: "objc_terminate",
    },
    Runtime {
        name: "objc_unsafeClaimAutoreleasedReturnValue",
    },
    Runtime {
        name: "object_dispose",
    },
    Runtime {
        name: "object_getClass",
    },
    Runtime {
        name: "object_getClassName",
    },
    Runtime {
        name: "object_getIndexedIvars",
    },
    Runtime {
        name: "object_getInstanceVariable",
    },
    Runtime {
        name: "object_getIvar",
    },
    Runtime {
        name: "object_setClass",
    },
    Runtime {
        name: "object_setIvar",
    },
    Runtime {
        name: "property_copyAttributeList",
    },
    Runtime {
        name: "property_copyAttributeValue",
    },
    Runtime {
        name: "property_getAttributes",
    },
    Runtime {
        name: "property_getName",
    },
    Runtime {
        name: "protocol_addMethodDescription",
    },
    Runtime {
        name: "protocol_addProtocol",
    },
    Runtime {
        name: "protocol_conformsToProtocol",
    },
    Runtime {
        name: "protocol_copyMethodDescriptionList",
    },
    Runtime {
        name: "protocol_getMethodDescription",
    },
    Runtime {
        name: "protocol_getName",
    },
    Runtime {
        name: "sel_getName",
    },
    Runtime { name: "sel_getUid" },
    Runtime {
        name: "sel_isEqual",
    },
    Runtime {
        name: "sel_registerName",
    },
];

/// The `objc_msgSend` family.
static MESSAGES: &[&str] = &[
    "objc_msgSend",
    "objc_msgSendSuper",
    "objc_msgSendSuper2",
    "objc_msgSend_stret",
    "objc_msgSendSuper_stret",
    "objc_msgSendSuper2_stret",
    "objc_msgSend_fixup",
    "objc_msgSend_stret_fixup",
    "objc_msgSendSuper2_fixup",
    "objc_msgSendSuper2_stret_fixup",
];

/// Spellings that exist and are refused, with the reason attached.
static REFUSED: &[(&str, &str)] = &[
    (
        "objc_msgSend_fpret",
        "a long double return lives in st0, which has no arm64 counterpart",
    ),
    // The Objective-C exception entry points, refused *here* and served
    // elsewhere. Under the builtin runtime `crate::objcexc` rebinds
    // `objc_end_catch` and `objc_exception_rethrow` to the vendored `libc++abi`
    // after linking, and [`exception_shim`] answers the other two - so reaching
    // one of these refusals means either no C++ runtime to bind to, or the host's
    // libobjc, whose `objc_exception_throw` raises a *host* C++ exception with no
    // guest frame to unwind to.
    (
        "objc_end_catch",
        "an Objective-C exception is a C++ one, and there is no vendored \
         libc++abi in this program to bind it to",
    ),
    ("objc_exception_rethrow", "as objc_end_catch"),
    ("objc_begin_catch", "as objc_end_catch"),
    (
        "objc_exception_throw",
        "an Objective-C exception is a C++ one, and this program has no \
         vendored libc++abi to throw it through - or is running on the host's \
         libobjc, whose throw raises a host exception with no guest frame to \
         unwind to",
    ),
    // Associated objects key host storage by the object's address, which would
    // work - but the *policy* argument decides whether the value is copied, and
    // copying sends `copyWithZone:` from inside the runtime with none of this
    // runtime's state on the stack. Named rather than half-supported.
    (
        "objc_setAssociatedObject",
        "associated objects may copy their value, which messages from \
                                  inside the host runtime (M6)",
    ),
    ("objc_getAssociatedObject", "as objc_setAssociatedObject"),
    (
        "objc_removeAssociatedObjects",
        "as objc_setAssociatedObject",
    ),
    // A native guest binds these straight to the builtin runtime's stubs, which
    // jump into the block's `invoke`. Translated, that `invoke` is guest code
    // the host stub cannot jump to.
    (
        "imp_implementationWithBlock",
        "a block IMP jumps straight into the block's invoke, which is guest code",
    ),
    ("imp_getBlock", "as imp_implementationWithBlock"),
    ("imp_removeBlock", "as imp_implementationWithBlock"),
];

const DATA: &[&str] = &["objc_ehtype_vtable", "_objc_empty_cache"];

/// Symbols this runtime answers for, resolved to the host's own implementations.
pub fn provider() -> SyntheticDylib {
    let mut lib = SyntheticDylib::new("<rosemary objc runtime>");
    // Flat, for the same reason the rest of the runtime's shims are: which
    // library an image thinks `objc_msgSend` comes from is not the question.
    lib.flat(true);
    // But it is the runtime, so a prefix's own libobjc is never loaded beside it.
    lib.alias("/usr/lib/libobjc.A.dylib")
        .alias("/usr/lib/libobjc.dylib");
    let names = RUNTIME
        .iter()
        .map(|r| r.name)
        .chain(MESSAGES.iter().copied())
        .chain(REFUSED.iter().map(|(n, _)| *n))
        // libclosure. Published here rather than beside the frameworks because
        // it is the runtime that answers for it: `objc_retainBlock` and
        // `_Block_copy` are one function, and whichever runtime has one has the
        // other.
        .chain(objc::block::names());
    for name in names {
        // Never dropped. A name this provider does not define falls through to
        // the native provider - or, on a host that denies the family, goes
        // unresolved - and either way the guest gets an address or a silence
        // instead of the refusal `serve` would have named it with.
        let addr = host_symbol(name)
            .or_else(|| absent(name))
            .unwrap_or_else(unintercepted);
        lib.define_fn(&format!("_{name}"), addr as usize as *const ());
    }
    for name in DATA {
        if let Some(addr) = host_symbol(name) {
            lib.define_data(&format!("_{name}"), addr);
        }
    }
    // The class objects, which are data and which only the builtin runtime has
    // to publish. See [`super::host::class_data`].
    for (name, addr) in super::host::class_data() {
        lib.define_data(&name, addr);
    }
    for (name, addr) in super::host::block_data() {
        lib.define_data(&name, addr);
    }
    for (name, addr) in super::host::default_hooks() {
        crate::dyld::describe_host_function(addr, name);
    }
    super::host::set_compiled_class_realizer(super::realize_compiled_class);
    // Null on purpose under either runtime: Apple's libobjc exports these as
    // absolute zeros too.
    for name in ::objc::null_data() {
        lib.define_absent(name);
    }
    lib
}

/// The address of a runtime entry point the selected runtime does not define.
///
/// Never called: every name in the three tables is intercepted by name before
/// its address is read. It exists so that the *slot* resolves here rather than
/// somewhere else, which is what keeps the refusal named.
fn unintercepted() -> u64 {
    unsafe extern "C" fn stub() -> u64 {
        unreachable!("an Objective-C runtime entry point was called rather than intercepted")
    }
    stub as *const () as usize as u64
}

/// An address for a trampoline the *host* does not have.
///
/// The three `_stret` spellings exist only on x86-64.
fn absent(name: &str) -> Option<u64> {
    unsafe extern "C" fn stret() -> u64 {
        unreachable!("objc_msgSend_stret was called rather than intercepted")
    }
    unsafe extern "C" fn super_stret() -> u64 {
        unreachable!("objc_msgSendSuper_stret was called rather than intercepted")
    }
    unsafe extern "C" fn super2_stret() -> u64 {
        unreachable!("objc_msgSendSuper2_stret was called rather than intercepted")
    }
    let f: unsafe extern "C" fn() -> u64 = match name {
        "objc_msgSend_stret" => stret,
        "objc_msgSendSuper_stret" => super_stret,
        "objc_msgSendSuper2_stret" => super2_stret,
        "objc_exception_throw" => return Some(unthrowable as *const () as usize as u64),
        _ => return None,
    };
    Some(f as *const () as usize as u64)
}

/// `objc_exception_throw` reached natively under the builtin runtime, which
/// cannot throw through native frames: stop, naming what was thrown, since an
/// exception's reason is often all that says what went wrong (PyObjC puts the
/// Python error there).
unsafe extern "C" fn unthrowable(exception: objc::object::Id) -> ! {
    let text = |path: &str| {
        // SAFETY: `id (id, SEL)` along a key path; nil answers nil.
        let value = path.split('.').fold(exception, |object, sel| unsafe {
            let f: unsafe extern "C" fn(objc::object::Id, objc::sel::Sel) -> objc::object::Id =
                std::mem::transmute(objc::msg::entry());
            f(object, objc::sel::get(sel))
        });
        // SAFETY: an `NSString` or nil.
        String::from_utf8_lossy(&unsafe { foundation::string::bytes(value) }).into_owned()
    };
    let is_exception = objc::class::lookup(c"NSException").is_some_and(|class| {
        // SAFETY: a live object or nil.
        !exception.is_null() && unsafe { corefoundation::base::is_kind_of(exception.cast(), class) }
    });
    match is_exception {
        true => objc::fail!(
            "objc_exception_throw cannot unwind native frames; it threw {}: {} {}",
            text("name"),
            text("reason"),
            text("userInfo.description")
        ),
        false => objc::fail!(
            "objc_exception_throw cannot unwind native frames; it threw a {}",
            text("className")
        ),
    }
}

/// The selected runtime's own implementation of `name`, if it has one.
pub(super) fn host_symbol(name: &str) -> Option<u64> {
    super::host::symbol(name)
}
