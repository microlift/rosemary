//! Libraries this SDK carries a link stub for and nothing else: no
//! declarations here describe them, so there are no headers to generate.
//!
//! A base SDK describes the libraries its own system builds. These are the ones
//! a program also links on macOS that the base lacks: libSystem members and
//! frameworks Rosemary answers for at run time, and host frameworks its own
//! macOS build imports. Every symbol listed is one macOS's library exports, but
//! no list is that library's whole surface: a link that fails for want of a
//! symbol is answered by adding it here, once checked against macOS.

/// The architectures a stub answers for.
pub const BOTH: &str = "[ x86_64-macos, arm64-macos ]";
/// Hypervisor.framework's arm64 API, which its x86-64 one does not share.
pub const ARM64: &str = "[ arm64-macos ]";

pub struct StubOnly {
    pub install_name: &'static str,
    /// Where the stub goes, relative to the SDK root: what `-l` or
    /// `-framework` finds.
    pub path: &'static str,
    /// Current and compatibility version, where the library's is above 1.0.
    pub version: Option<&'static str>,
    pub targets: &'static str,
    /// Mach-O spelling.
    pub symbols: &'static [&'static str],
}

impl StubOnly {
    pub fn render(&self) -> String {
        crate::Stub {
            install_name: self.install_name,
            version: self.version,
            targets: self.targets,
            symbols: self.symbols,
        }
        .render()
    }
}

const LIBSYSTEM_M: StubOnly = StubOnly {
    install_name: "/usr/lib/system/libsystem_m.dylib",
    path: "usr/lib/system/libsystem_m.tbd",
    version: None,
    targets: BOTH,
    #[rustfmt::skip]
    symbols: &[
        "___cospi", "___cospif", "___exp10", "___exp10f", "___sincos_stret",
        "___sincosf_stret", "___sincospi_stret", "___sincospif_stret", "___sinpi",
        "___sinpif", "___tanpi", "___tanpif",
        "_acos", "_acosf", "_acosl", "_acosh", "_acoshf", "_acoshl",
        "_asin", "_asinf", "_asinl", "_asinh", "_asinhf", "_asinhl",
        "_atan", "_atanf", "_atanl", "_atan2", "_atan2f", "_atan2l",
        "_atanh", "_atanhf", "_atanhl", "_cbrt", "_cbrtf", "_cbrtl",
        "_ceil", "_ceilf", "_ceill", "_copysign", "_copysignf", "_copysignl",
        "_cos", "_cosf", "_cosl", "_cosh", "_coshf", "_coshl",
        "_erf", "_erff", "_erfl", "_erfc", "_erfcf", "_erfcl",
        "_exp", "_expf", "_expl", "_exp2", "_exp2f", "_exp2l",
        "_expm1", "_expm1f", "_expm1l", "_fabs", "_fabsf", "_fabsl",
        "_fdim", "_fdimf", "_fdiml", "_floor", "_floorf", "_floorl",
        "_fma", "_fmaf", "_fmal", "_fmax", "_fmaxf", "_fmaxl",
        "_fmin", "_fminf", "_fminl", "_fmod", "_fmodf", "_fmodl",
        "_frexp", "_frexpf", "_frexpl", "_hypot", "_hypotf", "_hypotl",
        "_ilogb", "_ilogbf", "_ilogbl", "_ldexp", "_ldexpf", "_ldexpl",
        "_lgamma", "_lgammaf", "_lgammal", "_llrint", "_llrintf", "_llrintl",
        "_llround", "_llroundf", "_llroundl", "_log", "_logf", "_logl",
        "_log10", "_log10f", "_log10l", "_log1p", "_log1pf", "_log1pl",
        "_log2", "_log2f", "_log2l", "_logb", "_logbf", "_logbl",
        "_lrint", "_lrintf", "_lrintl", "_lround", "_lroundf", "_lroundl",
        "_modf", "_modff", "_modfl", "_nan", "_nanf", "_nanl",
        "_nearbyint", "_nearbyintf", "_nearbyintl", "_nextafter", "_nextafterf", "_nextafterl",
        "_nexttoward", "_nexttowardf", "_nexttowardl", "_pow", "_powf", "_powl",
        "_remainder", "_remainderf", "_remainderl", "_remquo", "_remquof", "_remquol",
        "_rint", "_rintf", "_rintl", "_round", "_roundf", "_roundl",
        "_scalbln", "_scalblnf", "_scalblnl", "_scalbn", "_scalbnf", "_scalbnl",
        "_sin", "_sinf", "_sinl", "_sinh", "_sinhf", "_sinhl",
        "_sqrt", "_sqrtf", "_sqrtl", "_tan", "_tanf", "_tanl",
        "_tanh", "_tanhf", "_tanhl", "_tgamma", "_tgammaf", "_tgammal",
        "_trunc", "_truncf", "_truncl",
    ],
};

const LIBDYLD: StubOnly = StubOnly {
    install_name: "/usr/lib/system/libdyld.dylib",
    path: "usr/lib/system/libdyld.tbd",
    version: None,
    targets: BOTH,
    symbols: &[
        "_NSVersionOfLinkTimeLibrary",
        "_NSVersionOfRunTimeLibrary",
        "__NSGetExecutablePath",
        "__dyld_get_image_header",
        "__dyld_get_image_name",
        "__dyld_get_image_vmaddr_slide",
        "__dyld_get_shared_cache_range",
        "__dyld_image_count",
        "__dyld_register_func_for_add_image",
        "__dyld_register_func_for_remove_image",
        "__tlv_atexit",
        "__tlv_bootstrap",
        "_dladdr",
        "_dlclose",
        "_dlerror",
        "_dlopen",
        "_dlopen_preflight",
        "_dlsym",
        "dyld_stub_binder",
    ],
};

const LIBSYSTEM_INFO: StubOnly = StubOnly {
    install_name: "/usr/lib/system/libsystem_info.dylib",
    path: "usr/lib/system/libsystem_info.tbd",
    version: None,
    targets: BOTH,
    symbols: &[
        "_endgrent",
        "_endpwent",
        "_freeaddrinfo",
        "_freeifaddrs",
        "_gai_strerror",
        "_getaddrinfo",
        "_getgrent",
        "_getgrgid",
        "_getgrgid_r",
        "_getgrnam",
        "_getgrnam_r",
        "_getgrouplist",
        "_gethostbyaddr",
        "_gethostbyname",
        "_gethostbyname2",
        "_getifaddrs",
        "_getnameinfo",
        "_getprotobyname",
        "_getprotobynumber",
        "_getpwent",
        "_getpwnam",
        "_getpwnam_r",
        "_getpwuid",
        "_getpwuid_r",
        "_getservbyname",
        "_getservbyport",
        "_if_freenameindex",
        "_if_indextoname",
        "_if_nameindex",
        "_if_nametoindex",
        "_setgrent",
        "_setpwent",
    ],
};

const LIBCOPYFILE: StubOnly = StubOnly {
    install_name: "/usr/lib/system/libcopyfile.dylib",
    path: "usr/lib/system/libcopyfile.tbd",
    version: None,
    targets: BOTH,
    symbols: &[
        "_copyfile",
        "_copyfile_state_alloc",
        "_copyfile_state_free",
        "_copyfile_state_get",
        "_copyfile_state_set",
        "_fcopyfile",
        "_xattr_flags_from_name",
        "_xattr_intent_with_flags",
        "_xattr_name_with_flags",
        "_xattr_name_without_flags",
        "_xattr_preserve_for_intent",
    ],
};

const LIBSYSTEM_ASL: StubOnly = StubOnly {
    install_name: "/usr/lib/system/libsystem_asl.dylib",
    path: "usr/lib/system/libsystem_asl.tbd",
    version: None,
    targets: BOTH,
    symbols: &[
        "_closelog",
        "_openlog",
        "_setlogmask",
        "_syslog",
        "_syslog$DARWIN_EXTSN",
        "_vsyslog",
    ],
};

const LIBSYSTEM_TRACE: StubOnly = StubOnly {
    install_name: "/usr/lib/system/libsystem_trace.dylib",
    path: "usr/lib/system/libsystem_trace.tbd",
    version: None,
    targets: BOTH,
    symbols: &["_amfi_check_dyld_policy_self"],
};

const LIBSYSTEM_SANDBOX: StubOnly = StubOnly {
    install_name: "/usr/lib/system/libsystem_sandbox.dylib",
    path: "usr/lib/system/libsystem_sandbox.tbd",
    version: None,
    targets: BOTH,
    symbols: &[
        "_sandbox_check",
        "_sandbox_extension_consume",
        "_sandbox_extension_issue_file",
        "_sandbox_extension_release",
        "_sandbox_free_error",
    ],
};

const LIBOBJC: StubOnly = StubOnly {
    install_name: "/usr/lib/libobjc.A.dylib",
    path: "usr/lib/libobjc.tbd",
    version: None,
    targets: BOTH,
    symbols: &[
        "__objc_load_image",
        "__objc_map_images",
        "__objc_msgForward",
        "__protocol_getMethodTypeEncoding",
        "_class_addMethod",
        "_class_copyMethodList",
        "_class_getInstanceMethod",
        "_class_getName",
        "_class_getSuperclass",
        "_method_getImplementation",
        "_method_getName",
        "_method_getTypeEncoding",
        "_objc_allocateClassPair",
        "_objc_autorelease",
        "_objc_autoreleasePoolPop",
        "_objc_autoreleasePoolPush",
        "_objc_getClass",
        "_objc_getProtocol",
        "_objc_msgSend",
        "_objc_registerClassPair",
        "_objc_release",
        "_objc_retain",
        "_objc_retainBlock",
        "_object_getClass",
        "_object_getClassName",
        "_protocol_getMethodDescription",
        "_sel_getName",
        "_sel_registerName",
    ],
};

const HYPERVISOR: StubOnly = StubOnly {
    install_name: "/System/Library/Frameworks/Hypervisor.framework/Versions/A/Hypervisor",
    path: "System/Library/Frameworks/Hypervisor.framework/Hypervisor.tbd",
    version: None,
    targets: ARM64,
    symbols: &[
        "_hv_vcpu_create",
        "_hv_vcpu_destroy",
        "_hv_vcpu_get_reg",
        "_hv_vcpu_get_simd_fp_reg",
        "_hv_vcpu_get_sys_reg",
        "_hv_vcpu_run",
        "_hv_vcpu_set_reg",
        "_hv_vcpu_set_simd_fp_reg",
        "_hv_vcpu_set_sys_reg",
        "_hv_vcpu_set_vtimer_offset",
        "_hv_vcpus_exit",
        "_hv_vm_config_create",
        "_hv_vm_config_get_max_ipa_size",
        "_hv_vm_config_set_ipa_granule",
        "_hv_vm_config_set_ipa_size",
        "_hv_vm_create",
        "_hv_vm_destroy",
        "_hv_vm_get_max_vcpu_count",
        "_hv_vm_map",
        "_hv_vm_unmap",
    ],
};

const IOKIT: StubOnly = StubOnly {
    install_name: "/System/Library/Frameworks/IOKit.framework/Versions/A/IOKit",
    path: "System/Library/Frameworks/IOKit.framework/IOKit.tbd",
    version: None,
    targets: BOTH,
    symbols: &["_IOObjectConformsTo"],
};

const METAL: StubOnly = StubOnly {
    install_name: "/System/Library/Frameworks/Metal.framework/Versions/A/Metal",
    path: "System/Library/Frameworks/Metal.framework/Metal.tbd",
    version: None,
    targets: BOTH,
    symbols: &["_MTLCopyAllDevices", "_MTLCreateSystemDefaultDevice"],
};

pub const STUBS: &[StubOnly] = &[
    LIBSYSTEM_M,
    LIBDYLD,
    LIBSYSTEM_INFO,
    LIBCOPYFILE,
    LIBSYSTEM_ASL,
    LIBSYSTEM_TRACE,
    LIBSYSTEM_SANDBOX,
    LIBOBJC,
    HYPERVISOR,
    IOKIT,
    METAL,
];
