use exports::Exports;
use machish::resolve::{NativeDylibProvider, SyntheticDylib};

use crate::dyld::Links;
use crate::objc::host::{Backend, backend};

pub fn using_builtin() -> bool {
    backend() == Backend::Builtin
}

/// Tell `darwin` where to find these, so that a `dlsym` and the loader agree.
///
/// Called from everything below rather than from start-up: `darwin::symbol` is
/// asked during linking, which happens before `startup::run`, and a registration
/// that lands after the first question is a registration that did not happen.
fn install() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        darwin::register_provider(symbol);
        darwin::register_host_symbol_filter(|name| !crate::gl::owns(name));
        register_dlopen_names();
        crate::dyld::install_image_hooks();
        install_block_runtime();
        push_main_pool();
    });
}

/// Tell `darwin`'s libdispatch which block runtime this process is using.
///
/// `dispatch_async` has to copy the block it is given, because the block outlives its
/// caller's frame - but a block carries its runtime's `_NSConcreteMallocBlock` in its
/// `isa`, so whichever runtime copies it has to be the one that later releases it.
/// `darwin` therefore implements neither and asks here, where the selection that
/// [`crate::objc::host`] already made is known.
fn install_block_runtime() {
    let (Some(copy), Some(release)) = (
        crate::objc::host::symbol("_Block_copy"),
        crate::objc::host::symbol("_Block_release"),
    ) else {
        return;
    };
    darwin::dispatch::block::set_runtime(copy, release);
}

struct Framework {
    leaf: &'static str,
    version: char,
    umbrellas: &'static [&'static str],
    provide: Option<fn(&mut dyn exports::Exports)>,
    data: Option<fn() -> Vec<(String, u64)>>,
    symbol: Option<fn(&str) -> Option<u64>>,
    links: Links,
}

/// The install name of the framework `leaf` names.
macro_rules! framework {
    ($leaf:literal) => {
        concat!("/System/Library/Frameworks/", $leaf, ".framework/", $leaf)
    };
}

const LIBSYSTEM: &str = "/usr/lib/libSystem.B.dylib";
pub(crate) const LIBOBJC: &str = "/usr/lib/libobjc.A.dylib";
const LIBOBJC_NAMES: &[&str] = &[LIBOBJC, "/usr/lib/libobjc.dylib"];
/// Foundation's Swift half, which Apple links into the framework itself and a
/// Darwin base builds from swift-foundation as an image of its own.
const SWIFT_FOUNDATION: &str = "/usr/lib/swift/libswiftFoundation.dylib";

// FIXME (ACCURACY): each row's `links` is a recollection of that framework's
// `otool -L` on macOS, cut to libraries this runtime provides, and not checked
// against a real install. A row standing for several frameworks - AppKit with
// CoreGraphics - answers for all of them wherever any one is linked.

/// A framework of the `unavailable` crate. Its few functions are published with
/// each, all under names of their own.
macro_rules! unavailable {
    ($leaf:literal) => {
        Framework {
            leaf: $leaf,
            version: 'A',
            umbrellas: &[],
            provide: Some(unavailable::provide),
            data: Some(|| unavailable::constants::of($leaf)),
            symbol: Some(unavailable::symbol),
            links: Links {
                reexports: &[],
                dependencies: &[
                    framework!("Foundation"),
                    framework!("CoreFoundation"),
                    LIBOBJC,
                    LIBSYSTEM,
                ],
            },
        }
    };
}

static FRAMEWORKS: &[Framework] = &[
    Framework {
        leaf: "CoreFoundation",
        version: 'A',
        umbrellas: &[],
        provide: Some(corefoundation::provide),
        data: Some(corefoundation_data),
        symbol: Some(corefoundation::symbol),
        links: Links {
            reexports: &[],
            dependencies: &[LIBOBJC, LIBSYSTEM],
        },
    },
    Framework {
        leaf: "Foundation",
        version: 'C',
        umbrellas: &[],
        provide: Some(foundation::provide),
        data: Some(foundation::data_symbols),
        symbol: Some(foundation::symbol),
        links: Links {
            reexports: &[SWIFT_FOUNDATION],
            dependencies: &[
                framework!("CoreFoundation"),
                LIBOBJC,
                framework!("Security"),
                framework!("IOKit"),
                framework!("CoreServices"),
                LIBSYSTEM,
            ],
        },
    },
    Framework {
        leaf: "IOKit",
        version: 'A',
        umbrellas: &[],
        provide: Some(iokit::provide),
        data: Some(iokit::data_symbols),
        symbol: Some(iokit::symbol),
        links: Links {
            reexports: &[],
            dependencies: &[framework!("CoreFoundation"), LIBSYSTEM],
        },
    },
    Framework {
        leaf: "ForceFeedback",
        version: 'A',
        umbrellas: &[],
        provide: Some(forcefeedback::provide),
        data: None,
        symbol: Some(forcefeedback::symbol),
        links: Links {
            reexports: &[],
            dependencies: &[framework!("IOKit"), framework!("CoreFoundation"), LIBSYSTEM],
        },
    },
    Framework {
        leaf: "CoreAnalytics",
        version: 'A',
        umbrellas: &[],
        provide: Some(coreanalytics::provide),
        data: None,
        symbol: Some(coreanalytics::symbol),
        links: Links {
            reexports: &[],
            dependencies: &[LIBSYSTEM],
        },
    },
    Framework {
        leaf: "CoreMIDI",
        version: 'A',
        umbrellas: &[],
        provide: Some(coremidi::provide),
        data: Some(coremidi::data_symbols),
        symbol: Some(coremidi::symbol),
        links: Links {
            reexports: &[],
            dependencies: &[framework!("CoreFoundation"), LIBSYSTEM],
        },
    },
    Framework {
        leaf: "Network",
        version: 'A',
        umbrellas: &[],
        provide: Some(network::provide),
        data: None,
        symbol: Some(network::symbol),
        links: Links {
            reexports: &[],
            dependencies: &[
                framework!("CoreFoundation"),
                framework!("Security"),
                LIBOBJC,
                LIBSYSTEM,
            ],
        },
    },
    Framework {
        leaf: "OpenCL",
        version: 'A',
        umbrellas: &[],
        provide: Some(opencl::provide),
        data: None,
        symbol: Some(opencl::symbol),
        links: Links {
            reexports: &[],
            dependencies: &[
                framework!("CoreFoundation"),
                framework!("IOSurface"),
                LIBSYSTEM,
            ],
        },
    },
    Framework {
        leaf: "AppKit",
        version: 'C',
        // The Carbon keyboard symbols are implemented by AppKit.
        umbrellas: &[
            "Cocoa",
            "CoreGraphics",
            "Carbon.framework/Versions/A/Frameworks/HIToolbox",
        ],
        provide: Some(appkit::provide),
        data: Some(appkit::data_symbols),
        symbol: Some(appkit::symbol),
        links: Links {
            reexports: &[],
            dependencies: &[
                framework!("Foundation"),
                framework!("CoreFoundation"),
                framework!("ApplicationServices"),
                framework!("CoreText"),
                framework!("CoreServices"),
                framework!("IOKit"),
                framework!("IOSurface"),
                framework!("CoreVideo"),
                framework!("Metal"),
                framework!("Security"),
                framework!("UniformTypeIdentifiers"),
                framework!("OpenGL"),
                LIBOBJC,
                LIBSYSTEM,
            ],
        },
    },
    Framework {
        leaf: "CoreText",
        version: 'A',
        umbrellas: &[],
        provide: Some(coretext::provide),
        data: Some(coretext::data_symbols),
        symbol: Some(coretext::symbol),
        links: Links {
            reexports: &[],
            dependencies: &[
                framework!("CoreFoundation"),
                framework!("CoreGraphics"),
                LIBSYSTEM,
            ],
        },
    },
    Framework {
        leaf: "ApplicationServices",
        version: 'A',
        umbrellas: &[],
        provide: Some(applicationservices::provide),
        data: None,
        symbol: Some(applicationservices::symbol),
        links: Links {
            reexports: &[framework!("CoreGraphics"), framework!("CoreText")],
            dependencies: &[
                framework!("CoreFoundation"),
                framework!("CoreServices"),
                LIBSYSTEM,
            ],
        },
    },
    Framework {
        leaf: "CoreServices",
        version: 'A',
        umbrellas: &["Carbon"],
        provide: Some(coreservices::provide),
        data: Some(coreservices::launch::data_symbols),
        symbol: Some(coreservices::symbol),
        links: Links {
            reexports: &[],
            dependencies: &[
                framework!("CoreFoundation"),
                framework!("IOKit"),
                framework!("Security"),
                LIBOBJC,
                LIBSYSTEM,
            ],
        },
    },
    Framework {
        leaf: "AudioToolbox",
        version: 'A',
        umbrellas: &[],
        provide: Some(audiotoolbox::provide),
        data: None,
        symbol: Some(audiotoolbox::symbol),
        links: Links {
            reexports: &[],
            dependencies: &[
                framework!("CoreAudio"),
                framework!("CoreFoundation"),
                framework!("Foundation"),
                LIBOBJC,
                LIBSYSTEM,
            ],
        },
    },
    Framework {
        leaf: "CoreMedia",
        version: 'A',
        umbrellas: &[],
        provide: Some(coremedia::provide),
        data: Some(coremedia_data),
        symbol: Some(coremedia::symbol),
        links: Links {
            reexports: &[],
            dependencies: &[
                framework!("CoreFoundation"),
                framework!("CoreAudio"),
                framework!("CoreVideo"),
                LIBOBJC,
                LIBSYSTEM,
            ],
        },
    },
    Framework {
        leaf: "CoreVideo",
        version: 'A',
        umbrellas: &[],
        provide: Some(corevideo::provide),
        data: Some(corevideo_data),
        symbol: Some(corevideo::symbol),
        links: Links {
            reexports: &[],
            dependencies: &[
                framework!("CoreFoundation"),
                framework!("IOSurface"),
                framework!("Metal"),
                framework!("CoreGraphics"),
                framework!("OpenGL"),
                LIBOBJC,
                LIBSYSTEM,
            ],
        },
    },
    Framework {
        leaf: "VideoToolbox",
        version: 'A',
        umbrellas: &[],
        provide: Some(videotoolbox::provide),
        data: Some(videotoolbox::data_symbols),
        symbol: Some(videotoolbox::symbol),
        links: Links {
            reexports: &[],
            dependencies: &[
                framework!("CoreMedia"),
                framework!("CoreVideo"),
                framework!("CoreFoundation"),
                framework!("IOSurface"),
                LIBSYSTEM,
            ],
        },
    },
    Framework {
        leaf: "IOSurface",
        version: 'A',
        umbrellas: &[],
        provide: Some(iosurface::provide),
        data: Some(iosurface::data_symbols),
        symbol: Some(iosurface::symbol),
        links: Links {
            reexports: &[],
            dependencies: &[
                framework!("IOKit"),
                framework!("CoreFoundation"),
                LIBOBJC,
                LIBSYSTEM,
            ],
        },
    },
    Framework {
        leaf: "CoreAudio",
        version: 'A',
        umbrellas: &[],
        provide: Some(coreaudio::provide),
        data: None,
        symbol: Some(coreaudio::symbol),
        links: Links {
            reexports: &[],
            dependencies: &[
                framework!("CoreFoundation"),
                framework!("IOKit"),
                LIBOBJC,
                LIBSYSTEM,
            ],
        },
    },
    Framework {
        leaf: "UniformTypeIdentifiers",
        version: 'A',
        umbrellas: &[],
        provide: None,
        data: Some(coreservices::uttype::data_symbols),
        symbol: None,
        links: Links {
            reexports: &[],
            dependencies: &[
                framework!("Foundation"),
                framework!("CoreFoundation"),
                framework!("CoreServices"),
                LIBOBJC,
                LIBSYSTEM,
            ],
        },
    },
    Framework {
        leaf: "Contacts",
        version: 'A',
        umbrellas: &[],
        provide: None,
        data: Some(contacts::data_symbols),
        symbol: None,
        links: Links {
            reexports: &[],
            dependencies: &[
                framework!("Foundation"),
                framework!("CoreFoundation"),
                LIBOBJC,
                LIBSYSTEM,
            ],
        },
    },
    Framework {
        leaf: "AVFoundation",
        version: 'A',
        umbrellas: &[],
        provide: None,
        data: Some(avfoundation_data),
        symbol: None,
        links: Links {
            reexports: &[],
            dependencies: &[
                framework!("CoreMedia"),
                framework!("CoreVideo"),
                framework!("CoreAudio"),
                framework!("AudioToolbox"),
                framework!("Foundation"),
                framework!("CoreFoundation"),
                framework!("IOSurface"),
                LIBOBJC,
                LIBSYSTEM,
            ],
        },
    },
    Framework {
        leaf: "Security",
        version: 'A',
        umbrellas: &[],
        provide: Some(security::provide),
        data: Some(security::data_symbols),
        symbol: Some(security::symbol),
        links: Links {
            reexports: &[],
            dependencies: &[
                framework!("CoreFoundation"),
                framework!("Foundation"),
                framework!("IOKit"),
                LIBOBJC,
                LIBSYSTEM,
            ],
        },
    },
    Framework {
        leaf: "GameController",
        version: 'A',
        umbrellas: &[],
        provide: None,
        data: Some(gamecontroller::data_symbols),
        symbol: Some(gamecontroller::symbol),
        links: Links {
            reexports: &[],
            dependencies: &[
                framework!("Foundation"),
                framework!("CoreFoundation"),
                framework!("IOKit"),
                LIBOBJC,
                LIBSYSTEM,
            ],
        },
    },
    Framework {
        leaf: "WebKit",
        version: 'A',
        umbrellas: &[],
        provide: None,
        data: Some(webkit::data_symbols),
        symbol: Some(webkit::symbol),
        links: Links {
            reexports: &[],
            dependencies: &[
                framework!("AppKit"),
                framework!("Foundation"),
                framework!("CoreFoundation"),
                LIBOBJC,
                LIBSYSTEM,
            ],
        },
    },
    Framework {
        leaf: "Metal",
        version: 'A',
        umbrellas: &[],
        provide: Some(metal::provide),
        data: Some(metal::data_symbols),
        symbol: Some(metal::symbol),
        links: Links {
            reexports: &[],
            dependencies: &[
                framework!("Foundation"),
                framework!("CoreFoundation"),
                framework!("IOSurface"),
                framework!("IOKit"),
                LIBOBJC,
                LIBSYSTEM,
            ],
        },
    },
    unavailable!("Accessibility"),
    unavailable!("ScreenCaptureKit"),
    unavailable!("AVFAudio"),
    unavailable!("AuthenticationServices"),
    unavailable!("CoreBluetooth"),
    unavailable!("CoreHaptics"),
    unavailable!("CoreImage"),
    unavailable!("CoreLocation"),
    unavailable!("IOBluetooth"),
    unavailable!("MediaAccessibility"),
    unavailable!("MediaPlayer"),
    unavailable!("NetworkExtension"),
    unavailable!("OpenDirectory"),
    unavailable!("ServiceManagement"),
    unavailable!("UserNotifications"),
    unavailable!("Vision"),
];

/// Frameworks that macOS keeps in `/System/Library/PrivateFrameworks`.
const PRIVATE_FRAMEWORKS: &[&str] = &["CoreAnalytics"];

/// The directory `leaf`'s framework is installed in.
fn framework_dir(leaf: &str) -> &'static str {
    match PRIVATE_FRAMEWORKS.contains(&leaf) {
        true => "/System/Library/PrivateFrameworks",
        false => "/System/Library/Frameworks",
    }
}

fn paths_of(framework: &Framework) -> Vec<String> {
    let mut out = Vec::new();
    for name in std::iter::once(framework.leaf).chain(framework.umbrellas.iter().copied()) {
        let leaf = name.rsplit('/').next().expect("a framework name");
        let version = if name == framework.leaf {
            framework.version
        } else {
            'A'
        };
        let dir = framework_dir(leaf);
        out.push(format!("{dir}/{name}.framework/Versions/{version}/{leaf}"));
        out.push(format!("{dir}/{name}.framework/{leaf}"));
        out.push(leaf.to_string());
    }
    out
}

fn register_dlopen_names() {
    if !using_builtin() {
        return;
    }
    for (row, framework) in FRAMEWORKS.iter().enumerate() {
        let paths = paths_of(framework);
        let borrowed: Vec<&str> = paths.iter().map(String::as_str).collect();
        crate::dyld::register_synthetic(
            &borrowed,
            move |name| framework_symbol(row, name),
            framework.links,
        );
    }
    register_opengl_framework();
    register_openal_framework();
    register_system_libraries();
}

fn register_system_libraries() {
    let (sublibraries, umbrella): (Vec<&str>, Vec<&str>) = darwin::LIBRARY_NAMES
        .iter()
        .partition(|name| name.starts_with(SUBLIBRARY_DIRECTORY));
    crate::dyld::register_synthetic(
        &umbrella,
        libsystem_symbol,
        Links {
            reexports: darwin::reexports(),
            dependencies: &[],
        },
    );
    // Each is its own image, so a handle opened with `RTLD_FIRST` finds only
    // what that library really exports.
    // FIXME (ACCURACY): a search without `RTLD_FIRST` follows a sublibrary's
    // links only into those `darwin::LIBRARY_NAMES` stands in for, so names it
    // records under another (`libsystem_m`, `libsystem_info`) are not found.
    for library in sublibraries {
        crate::dyld::register_synthetic(
            &[library],
            move |name| {
                (system_library_of(name) == Some(library))
                    .then(|| libsystem_symbol(name))
                    .flatten()
            },
            Links {
                reexports: &[],
                dependencies: darwin::library::links(library),
            },
        );
    }
    crate::dyld::register_synthetic(
        LIBOBJC_NAMES,
        crate::objc::host::symbol,
        Links {
            reexports: &[],
            dependencies: &[LIBSYSTEM],
        },
    );
}

/// Where the libraries libSystem re-exports are installed.
const SUBLIBRARY_DIRECTORY: &str = "/usr/lib/system/";

/// The library re-exported by libSystem that really exports the C identifier
/// `name`, for a name [`libsystem_symbol`] implements, in the same order.
pub(crate) fn system_library_of(name: &str) -> Option<&'static str> {
    crate::dyld::library_of(name)
        .or_else(|| crate::shims::runtime::library_of(name))
        .or_else(|| darwin::library_of(&format!("_{name}")))
        .or_else(|| objc::block::symbol(name).map(|_| darwin::library::SYSTEM_BLOCKS))
}

/// What libSystem's own image exports: `darwin`, and libclosure, which is
/// `libsystem_blocks` and which nothing on a host off Darwin defines.
fn libsystem_symbol(name: &str) -> Option<u64> {
    // libdyld is re-exported by libSystem, and its names must not fall through
    // to the host's.
    crate::dyld::provided(name)
        .or_else(|| crate::dyld::libsystem_symbol(name))
        .or_else(|| objc::block::symbol(name))
}

fn register_opengl_framework() {
    if !crate::gl::interposed() {
        return;
    }
    crate::dyld::register_synthetic(
        opengl::INSTALL_PATHS,
        crate::gl::symbol,
        Links {
            reexports: &[opengl::LIBGLU],
            dependencies: &[framework!("CoreFoundation"), framework!("IOKit"), LIBSYSTEM],
        },
    );
}

fn register_openal_framework() {
    if !crate::openal::interposed() {
        return;
    }
    crate::dyld::register_synthetic(
        crate::openal::INSTALL_PATHS,
        crate::openal::symbol,
        Links {
            reexports: &[],
            dependencies: &[
                framework!("CoreAudio"),
                framework!("AudioToolbox"),
                framework!("CoreFoundation"),
                LIBSYSTEM,
            ],
        },
    );
}

fn push_main_pool() {
    if !using_builtin() {
        return;
    }
    objc::arc::pool_push();
}

fn withheld(name: &str) -> bool {
    #[static_init::dynamic]
    static NAMES: Vec<String> = std::env::var("ROSEMARY_WITHHOLD")
        .unwrap_or_default()
        .split(',')
        .map(|n| n.trim().trim_start_matches('_').to_string())
        .filter(|n| !n.is_empty())
        .collect();

    let bare = name.trim_start_matches('_');
    let out = NAMES.iter().any(|n| n == bare);
    if out {
        eprintln!("rosemary: {name}: withheld (ROSEMARY_WITHHOLD names it)");
    }
    out
}

/// Whether `install_name` is one of the frameworks [`FRAMEWORKS`] stands for.
fn is_row(install_name: &str) -> bool {
    FRAMEWORKS
        .iter()
        .any(|framework| paths_of(framework).iter().any(|p| p == install_name))
}

/// A stand-in for each framework that re-exports an image of the Darwin base,
/// which the loader then fetches: an import of the framework that this tree
/// does not define is looked for there.
pub fn base_reexports() -> Vec<SyntheticDylib> {
    install();
    if !using_builtin() {
        return Vec::new();
    }
    let opengl = crate::gl::interposed().then(|| {
        let mut lib = SyntheticDylib::new(opengl::INSTALL_PATHS[0]);
        for path in &opengl::INSTALL_PATHS[1..] {
            lib.alias(path);
        }
        lib.reexport(opengl::LIBGLU);
        lib
    });
    FRAMEWORKS
        .iter()
        .filter_map(|framework| {
            let images: Vec<&str> = framework
                .links
                .reexports
                .iter()
                .copied()
                .filter(|image| !is_row(image))
                .collect();
            if images.is_empty() {
                return None;
            }
            let paths = paths_of(framework);
            let mut lib = SyntheticDylib::new(&paths[0]);
            for path in &paths[1..] {
                lib.alias(path);
            }
            for image in images {
                lib.reexport(image);
            }
            Some(lib)
        })
        .chain(opengl)
        .collect()
}

pub fn provider() -> SyntheticDylib {
    install();
    let mut lib = SyntheticDylib::new("<rosemary frameworks>");
    lib.flat(true);
    if !using_builtin() {
        return lib;
    }
    // Before anything is published: `kCFNull` is the `NSNull` singleton, and
    // `NSNull` is Foundation's class.
    foundation::bootstrap();
    let out = &mut exports::Denying {
        inner: &mut lib,
        deny: withheld,
    };
    for framework in FRAMEWORKS {
        if let Some(provide) = framework.provide {
            provide(out);
        }
        if let Some(data) = framework.data {
            for (name, addr) in data() {
                out.data(&name, addr);
            }
        }
    }
    for (name, addr) in shimmed() {
        out.function(&format!("_{name}"), addr as usize as u64);
    }
    lib
}

/// AVFoundation's string constants.
const AV_CONSTANTS: &[(&str, &str)] = &[
    (
        "_AVCaptureDeviceWasConnectedNotification",
        "AVCaptureDeviceWasConnectedNotification",
    ),
    (
        "_AVCaptureDeviceWasDisconnectedNotification",
        "AVCaptureDeviceWasDisconnectedNotification",
    ),
    (
        "_AVCaptureSessionDidStartRunningNotification",
        "AVCaptureSessionDidStartRunningNotification",
    ),
    (
        "_AVCaptureSessionDidStopRunningNotification",
        "AVCaptureSessionDidStopRunningNotification",
    ),
    (
        "_AVCaptureSessionRuntimeErrorNotification",
        "AVCaptureSessionRuntimeErrorNotification",
    ),
    ("_AVCaptureSessionErrorKey", "AVCaptureSessionErrorKey"),
    (
        "_AVCaptureDeviceTypeContinuityCamera",
        "AVCaptureDeviceTypeContinuityCamera",
    ),
    (
        "_AVCaptureDeviceTypeMicrophone",
        "AVCaptureDeviceTypeMicrophone",
    ),
    ("_AVMediaTypeVideo", "vide"),
    ("_AVMediaTypeAudio", "soun"),
    ("_AVMediaTypeText", "text"),
];

/// CoreVideo's pixel buffer, attachment and pool keys. The texts are Apple's,
/// as a guest may compare against a CFSTR.
const CV_CONSTANTS: &[(&str, &str)] = &[
    ("_kCVPixelBufferPixelFormatTypeKey", "PixelFormatType"),
    ("_kCVPixelBufferWidthKey", "Width"),
    ("_kCVPixelBufferHeightKey", "Height"),
    ("_kCVPixelBufferMemoryAllocatorKey", "MemoryAllocator"),
    (
        "_kCVPixelBufferBytesPerRowAlignmentKey",
        "BytesPerRowAlignment",
    ),
    ("_kCVPixelBufferPlaneAlignmentKey", "PlaneAlignment"),
    (
        "_kCVPixelBufferIOSurfacePropertiesKey",
        "IOSurfaceProperties",
    ),
    (
        "_kCVPixelBufferOpenGLCompatibilityKey",
        "OpenGLCompatibility",
    ),
    ("_kCVPixelBufferMetalCompatibilityKey", "MetalCompatibility"),
    (
        "_kCVPixelBufferOpenGLESCompatibilityKey",
        "OpenGLESCompatibility",
    ),
    (
        "_kCVPixelBufferOpenGLESTextureCacheCompatibilityKey",
        "OpenGLESTextureCacheCompatibility",
    ),
    (
        "_kCVPixelBufferIOSurfaceCoreAnimationCompatibilityKey",
        "IOSurfaceCoreAnimationCompatibility",
    ),
    (
        "_kCVPixelBufferIOSurfaceOpenGLFBOCompatibilityKey",
        "IOSurfaceOpenGLFBOCompatibility",
    ),
    (
        "_kCVPixelBufferIOSurfaceOpenGLESFBOCompatibilityKey",
        "IOSurfaceOpenGLESFBOCompatibility",
    ),
    (
        "_kCVPixelBufferIOSurfaceOpenGLTextureCompatibilityKey",
        "IOSurfaceOpenGLTextureCompatibility",
    ),
    (
        "_kCVPixelBufferIOSurfaceOpenGLESTextureCompatibilityKey",
        "IOSurfaceOpenGLESTextureCompatibility",
    ),
    ("_kCVPixelBufferIOSurfacePurgeableKey", "IOSurfacePurgeable"),
    (
        "_kCVPixelBufferOpenGLTextureCacheCompatibilityKey",
        "OpenGLTextureCacheCompatibility",
    ),
    (
        "_kCVPixelBufferCGBitmapContextCompatibilityKey",
        "CGBitmapContextCompatibility",
    ),
    (
        "_kCVPixelBufferCGImageCompatibilityKey",
        "CGImageCompatibility",
    ),
    ("_kCVPixelBufferExtendedPixelsLeftKey", "ExtendedPixelsLeft"),
    ("_kCVPixelBufferExtendedPixelsTopKey", "ExtendedPixelsTop"),
    (
        "_kCVPixelBufferExtendedPixelsRightKey",
        "ExtendedPixelsRight",
    ),
    (
        "_kCVPixelBufferExtendedPixelsBottomKey",
        "ExtendedPixelsBottom",
    ),
    (
        "_kCVBufferPropagatedAttachmentsKey",
        "PropagatedAttachments",
    ),
    (
        "_kCVBufferNonPropagatedAttachmentsKey",
        "NonPropagatedAttachments",
    ),
    (
        "_kCVImageBufferCGColorSpaceKey",
        "CVImageBufferCGColorSpace",
    ),
    ("_kCVImageBufferCleanApertureKey", "CVCleanAperture"),
    ("_kCVImageBufferPixelAspectRatioKey", "CVPixelAspectRatio"),
    (
        "_kCVImageBufferPixelAspectRatioHorizontalSpacingKey",
        "HorizontalSpacing",
    ),
    (
        "_kCVImageBufferPixelAspectRatioVerticalSpacingKey",
        "VerticalSpacing",
    ),
    ("_kCVImageBufferFieldCountKey", "CVFieldCount"),
    ("_kCVImageBufferFieldDetailKey", "CVFieldDetail"),
    ("_kCVImageBufferYCbCrMatrixKey", "CVImageBufferYCbCrMatrix"),
    ("_kCVImageBufferYCbCrMatrix_ITU_R_709_2", "ITU_R_709_2"),
    ("_kCVImageBufferYCbCrMatrix_ITU_R_601_4", "ITU_R_601_4"),
    (
        "_kCVImageBufferYCbCrMatrix_SMPTE_240M_1995",
        "SMPTE_240M_1995",
    ),
    ("_kCVImageBufferYCbCrMatrix_ITU_R_2020", "ITU_R_2020"),
    (
        "_kCVImageBufferColorPrimariesKey",
        "CVImageBufferColorPrimaries",
    ),
    ("_kCVImageBufferColorPrimaries_ITU_R_709_2", "ITU_R_709_2"),
    ("_kCVImageBufferColorPrimaries_EBU_3213", "EBU_3213"),
    ("_kCVImageBufferColorPrimaries_SMPTE_C", "SMPTE_C"),
    ("_kCVImageBufferColorPrimaries_ITU_R_2020", "ITU_R_2020"),
    (
        "_kCVImageBufferTransferFunctionKey",
        "CVImageBufferTransferFunction",
    ),
    ("_kCVImageBufferTransferFunction_ITU_R_709_2", "ITU_R_709_2"),
    (
        "_kCVImageBufferTransferFunction_SMPTE_240M_1995",
        "SMPTE_240M_1995",
    ),
    ("_kCVImageBufferTransferFunction_ITU_R_2020", "ITU_R_2020"),
    (
        "_kCVImageBufferChromaLocationTopFieldKey",
        "CVImageBufferChromaLocationTopField",
    ),
    (
        "_kCVImageBufferChromaLocationBottomFieldKey",
        "CVImageBufferChromaLocationBottomField",
    ),
    ("_kCVImageBufferChromaLocation_Left", "Left"),
    ("_kCVImageBufferChromaLocation_Center", "Center"),
    ("_kCVImageBufferChromaLocation_TopLeft", "TopLeft"),
    ("_kCVImageBufferChromaLocation_Top", "Top"),
    ("_kCVImageBufferChromaLocation_BottomLeft", "BottomLeft"),
    ("_kCVImageBufferChromaLocation_Bottom", "Bottom"),
    (
        "_kCVPixelBufferPoolMinimumBufferCountKey",
        "MinimumBufferCount",
    ),
    ("_kCVPixelBufferPoolMaximumBufferAgeKey", "MaximumBufferAge"),
    (
        "_kCVPixelBufferPoolAllocationThresholdKey",
        "kCVPixelBufferPoolAllocationThresholdKey",
    ),
    // Clean aperture, colour and pixel-format keys.
    (
        "_kCVImageBufferAmbientViewingEnvironmentKey",
        "AmbientViewingEnvironment",
    ),
    ("_kCVImageBufferCleanApertureHeightKey", "Height"),
    (
        "_kCVImageBufferCleanApertureHorizontalOffsetKey",
        "HorizontalOffset",
    ),
    (
        "_kCVImageBufferCleanApertureVerticalOffsetKey",
        "VerticalOffset",
    ),
    ("_kCVImageBufferCleanApertureWidthKey", "Width"),
    ("_kCVImageBufferColorPrimaries_DCI_P3", "DCI_P3"),
    ("_kCVImageBufferColorPrimaries_P3_D65", "P3_D65"),
    (
        "_kCVImageBufferContentLightLevelInfoKey",
        "ContentLightLevelInfo",
    ),
    ("_kCVImageBufferGammaLevelKey", "CVImageBufferGammaLevel"),
    (
        "_kCVImageBufferMasteringDisplayColorVolumeKey",
        "MasteringDisplayColorVolume",
    ),
    (
        "_kCVImageBufferTransferFunction_ITU_R_2100_HLG",
        "ITU_R_2100_HLG",
    ),
    ("_kCVImageBufferTransferFunction_Linear", "Linear"),
    (
        "_kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ",
        "SMPTE_ST_2084_PQ",
    ),
    (
        "_kCVImageBufferTransferFunction_SMPTE_ST_428_1",
        "SMPTE_ST_428_1",
    ),
    ("_kCVImageBufferTransferFunction_UseGamma", "UseGamma"),
    ("_kCVImageBufferTransferFunction_sRGB", "IEC_sRGB"),
    ("_kCVPixelFormatComponentRange", "ComponentRange"),
    ("_kCVPixelFormatComponentRange_FullRange", "FullRange"),
];

/// CoreFoundation's `CFUserNotification` keys.
const CF_USER_NOTIFICATION_CONSTANTS: &[(&str, &str)] = &[
    ("_kCFUserNotificationAlertHeaderKey", "AlertHeader"),
    ("_kCFUserNotificationAlertMessageKey", "AlertMessage"),
    (
        "_kCFUserNotificationDefaultButtonTitleKey",
        "DefaultButtonTitle",
    ),
];

/// `CMTimeFlags`, from CMTime.h.
const CM_TIME_VALID: u32 = 1;
const CM_TIME_POSITIVE_INFINITY: u32 = 1 << 2;
const CM_TIME_NEGATIVE_INFINITY: u32 = 1 << 3;

/// `(symbol, value, timescale, flags)` for the `CMTime` globals, which are
/// structs rather than objects: the symbol is the struct's own address.
const CM_TIME_CONSTANTS: &[(&str, i64, i32, u32)] = &[
    ("_kCMTimeInvalid", 0, 0, 0),
    ("_kCMTimeZero", 0, 1, CM_TIME_VALID),
    (
        "_kCMTimePositiveInfinity",
        0,
        0,
        CM_TIME_VALID | CM_TIME_POSITIVE_INFINITY,
    ),
    (
        "_kCMTimeNegativeInfinity",
        0,
        0,
        CM_TIME_VALID | CM_TIME_NEGATIVE_INFINITY,
    ),
];

fn cm_time_constants() -> Vec<(String, u64)> {
    // Built once, so the same call answers the same addresses.
    static TIMES: std::sync::OnceLock<Vec<(String, u64)>> = std::sync::OnceLock::new();
    TIMES
        .get_or_init(|| {
            CM_TIME_CONSTANTS
                .iter()
                .map(|&(symbol, value, timescale, flags)| {
                    // Leaked: the guest holds the address for the life of the process.
                    let words: &'static mut [u64; 3] = Box::leak(Box::new([
                        value as u64,
                        u64::from(timescale as u32) | u64::from(flags) << 32,
                        0,
                    ]));
                    (symbol.to_string(), words.as_ptr() as u64)
                })
                .collect()
        })
        .clone()
}

fn corefoundation_data() -> Vec<(String, u64)> {
    let mut out = corefoundation::data_symbols();
    out.extend(corefoundation::base::string_globals(
        CF_USER_NOTIFICATION_CONSTANTS,
    ));
    out
}

fn coremedia_data() -> Vec<(String, u64)> {
    let mut out = coremedia::data_symbols();
    out.extend(cm_time_constants());
    out
}

fn corevideo_data() -> Vec<(String, u64)> {
    corefoundation::base::string_globals(CV_CONSTANTS)
}

fn avfoundation_data() -> Vec<(String, u64)> {
    let mut out = avfoundation::data_symbols();
    out.extend(corefoundation::base::string_globals(AV_CONSTANTS));
    out
}

fn shimmed() -> Vec<(&'static str, *const ())> {
    vec![
        ("NSLog", crate::shims::nslog::native::nslog() as *const ()),
        ("NSLogv", crate::shims::nslog::native::nslogv() as *const ()),
        (
            "NSRunAlertPanel",
            crate::shims::nslog::native::run_alert_panel() as *const (),
        ),
        (
            "CFStringCreateWithFormat",
            crate::shims::nslog::native::cfstring_create_with_format() as *const (),
        ),
        (
            "CFStringCreateWithFormatAndArguments",
            crate::shims::nslog::native::cfstring_create_with_format_and_arguments() as *const (),
        ),
    ]
}

pub fn symbol(name: &str) -> Option<u64> {
    if !using_builtin() {
        return None;
    }
    foundation::bootstrap();
    // A dlsym answer must be the same address the flat provider binds, which is
    // why both come from `FRAMEWORKS`.
    FRAMEWORKS
        .iter()
        .filter_map(|f| f.symbol)
        .find_map(|symbol| symbol(name))
        // libclosure, which a shim forwards to by name - see
        // `crate::shims::block`. Nothing on a host off Darwin defines it, and it
        // has no framework of its own to be a row.
        .or_else(|| objc::block::symbol(name))
        // OpenGL, whose driver half is reached by `dlsym` rather than
        // enumerated - see `crate::gl`, which publishes it lazily.
        .or_else(|| crate::gl::symbol(name))
        .or_else(|| crate::openal::symbol(name))
}

/// What `dlsym` on the framework at `row` answers: its functions, and then its
/// variables - `CFBundleGetDataPointerForName` asks for `kCFTypeArrayCallBacks`
/// this way, and has to be handed the address the guest's own bind got.
fn framework_symbol(row: usize, name: &str) -> Option<u64> {
    foundation::bootstrap();
    FRAMEWORKS[row]
        .symbol
        .and_then(|symbol| symbol(name))
        .or_else(|| data_symbol(row, name))
}

/// A variable the flat provider publishes for the framework at `row`, by its C
/// name.
fn data_symbol(row: usize, name: &str) -> Option<u64> {
    published_data(name)
        .filter(|(owner, _)| *owner == row)
        .map(|(_, addr)| addr)
}

/// A variable any of these frameworks publishes, by its C name: what
/// `dlsym(RTLD_DEFAULT)` answers before it looks at the host's libraries.
pub fn data(name: &str) -> Option<u64> {
    if !using_builtin() {
        return None;
    }
    published_data(name).map(|(_, addr)| addr)
}

/// `(row, address)` of the variable `name`, unless it is withheld.
fn published_data(name: &str) -> Option<(usize, u64)> {
    // Built once: the tables allocate their objects on first use and answer
    // the same addresses after, which is what makes a cache of them correct.
    static DATA: std::sync::OnceLock<std::collections::HashMap<String, (usize, u64)>> =
        std::sync::OnceLock::new();
    let data = DATA.get_or_init(|| {
        foundation::bootstrap();
        FRAMEWORKS
            .iter()
            .enumerate()
            .filter_map(|(row, f)| Some((row, f.data?)))
            .flat_map(|(row, data)| data().into_iter().map(move |(n, a)| (n, (row, a))))
            .collect()
    });
    let mangled = format!("_{name}");
    if withheld(&mangled) {
        return None;
    }
    data.get(&mangled).copied()
}

pub fn set_main_bundle(executable: &std::path::Path) {
    install();
    if !using_builtin() {
        return;
    }
    let found = foundation::bundle::set_main(executable);
    appkit::metadata::publish(executable);
    if !found && std::env::var_os("ROSEMARY_TRACE_VM").is_some() {
        eprintln!(
            "rosemary: bundle: {} is not inside a .app",
            executable.display()
        );
    }
}

/// Whether `ROSEMARY_NO_FOREIGN` forbids the host's own frameworks on macOS: neither
/// opened by a `dlopen` nor answering an import.
pub fn no_host_frameworks() -> bool {
    #[static_init::dynamic]
    static ON: bool =
        cfg!(target_os = "macos") && std::env::var_os("ROSEMARY_NO_FOREIGN").is_some();
    *ON
}

/// Whether `path` names a framework that is part of the system.
pub fn is_system_framework_path(path: &str) -> bool {
    path.starts_with("/System/Library/")
}

/// Whether `path` names a library inside a host framework directory.
pub fn is_host_framework_path(path: &str) -> bool {
    const DIRS: [&str; 3] = [
        "/System/Library/Frameworks/",
        "/System/Library/PrivateFrameworks/",
        "/Library/Frameworks/",
    ];
    DIRS.iter().any(|d| path.starts_with(d)) || path.contains(".framework/")
}

pub fn deny_host_frameworks(provider: &mut NativeDylibProvider) {
    install();
    if no_host_frameworks() {
        for dir in [
            "/System/Library/Frameworks/",
            "/System/Library/PrivateFrameworks/",
            "/Library/Frameworks/",
        ] {
            provider.deny_library_prefix(dir);
        }
    }
    if !using_builtin() {
        return;
    }
    for prefix in [
        "_CF", "_NS", "_kCF", "_kNS", "_SC", "_kSC", "_CN", "_kCN", "_GC", "_kGC", "_Web",
    ] {
        provider.deny_prefix(prefix);
    }
    deny_window_server_spaces(provider);
    for name in HOST_STATE.iter().chain(&HOST_DESCRIPTORS) {
        provider.deny(name);
    }
}

/// Calls that fill or read an `AEDesc`. The host's would put its own handle in
/// one that `foundation::appleevent` later reads and releases as an object.
const HOST_DESCRIPTORS: [&str; 3] = ["_AECreateAppleEvent", "_AEGetParamDesc", "_AEPutParamDesc"];

/// Calls that change the user's own Mac: its files, disks, launchd jobs or
/// input. The host's would do it to what a guest path or name means there.
const HOST_STATE: [&str; 22] = [
    "_AuthorizationExecuteWithPrivileges",
    "_DADiskClaim",
    "_DADiskEject",
    "_DADiskMount",
    "_DADiskMountWithArguments",
    "_DADiskRename",
    "_DADiskSetOptions",
    "_DADiskUnclaim",
    "_DADiskUnmount",
    "_FSMoveObjectToTrashAsync",
    "_FSMoveObjectToTrashSync",
    "_FSPathMoveObjectToTrashAsync",
    "_FSPathMoveObjectToTrashSync",
    "_RegisterEventHotKey",
    "_SMJobBless",
    "_SMJobRemove",
    "_SMJobSubmit",
    "_SMLoginItemSetEnabled",
    "_bootstrap_create_server",
    "_bootstrap_create_service",
    "_bootstrap_subset",
    "_bootstrap_unprivileged",
];

/// The window server's private Spaces calls, which a program finds with
/// `dlsym` and does without when it cannot. They take this runtime's window
/// numbers in this runtime's `CFArray`s, which the host's window server cannot
/// read; it crashes reading them.
const WINDOW_SERVER_SPACES: [&str; 5] = [
    "_CGSGetActiveSpace",
    "_CGSCopyManagedDisplaySpaces",
    "_CGSCopySpacesForWindows",
    "_CGSAddWindowsToSpaces",
    "_CGSRemoveWindowsFromSpaces",
];

fn deny_window_server_spaces(provider: &mut NativeDylibProvider) {
    for name in WINDOW_SERVER_SPACES {
        provider.deny(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Mac's window server answers these, so the host has them to refuse.
    #[test]
    #[cfg(target_os = "macos")]
    fn the_window_servers_spaces_calls_are_not_the_hosts() {
        use machish::fixups::{LibraryRef, SymbolRef};
        use machish::resolve::SymbolProvider;
        let reference = |name| SymbolRef {
            name,
            library: LibraryRef::Flat,
            weak_import: false,
        };
        let mut host = NativeDylibProvider::system();
        host.allow_everything();
        let name = "_CGSCopySpacesForWindows";
        assert!(host.resolve(&reference(name)).is_some());
        deny_window_server_spaces(&mut host);
        assert!(host.resolve(&reference(name)).is_none());
    }

    /// `symbol -> install name` for every library a `libSystem.B.tbd` stub
    /// describes, from `ROSEMARY_SDK_TBD` or the installed macOS SDK.
    fn sdk_system_owners() -> Option<std::collections::HashMap<String, String>> {
        let path = match std::env::var("ROSEMARY_SDK_TBD") {
            Ok(path) => path,
            Err(_) => {
                let sdk = std::process::Command::new("xcrun")
                    .args(["--sdk", "macosx", "--show-sdk-path"])
                    .output()
                    .ok()?;
                let sdk = String::from_utf8(sdk.stdout).ok()?;
                format!("{}/usr/lib/libSystem.B.tbd", sdk.trim())
            }
        };
        let text = std::fs::read_to_string(path).ok()?;
        let mut owners = std::collections::HashMap::new();
        for document in text.split("--- !tapi-tbd").skip(1) {
            let Some(library) = document
                .lines()
                .find_map(|line| line.trim().strip_prefix("install-name:"))
                .map(|name| name.trim().trim_matches('\'').to_string())
            else {
                continue;
            };
            for list in ["symbols:", "weak-symbols:", "thread-local-symbols:"] {
                for (_, rest) in document
                    .match_indices(list)
                    .map(|(at, _)| ((), &document[at + list.len()..]))
                {
                    let Some(body) = rest.trim_start().strip_prefix('[') else {
                        continue;
                    };
                    let body = &body[..body.find(']').unwrap_or(body.len())];
                    for symbol in body.split(',') {
                        let symbol = symbol.trim().trim_matches('\'');
                        if !symbol.is_empty() {
                            owners
                                .entry(symbol.to_string())
                                .or_insert_with(|| library.clone());
                        }
                    }
                }
            }
        }
        Some(owners)
    }

    /// Every name libSystem's stand-in implements names the library the SDK
    /// says really exports it, so a sublibrary handle answers what Apple's
    /// does. Skipped without an SDK, which is not coverage: point
    /// `ROSEMARY_SDK_TBD` at a copy of `libSystem.B.tbd` off macOS.
    #[test]
    fn every_system_name_records_the_library_the_sdk_does() {
        let Some(owners) = sdk_system_owners() else {
            eprintln!("skipped: no macOS SDK and no ROSEMARY_SDK_TBD");
            return;
        };
        let mut names: Vec<String> = darwin::implemented_names()
            .into_iter()
            .map(String::from)
            .collect();
        machish::resolve::SymbolProvider::enumerate(&crate::dyld::provider(), &mut |symbol, _| {
            names.extend(symbol.strip_prefix('_').map(String::from))
        });
        machish::resolve::SymbolProvider::enumerate(
            &crate::shims::runtime::provider(),
            &mut |symbol, _| names.extend(symbol.strip_prefix('_').map(String::from)),
        );
        names.extend(objc::block::names().into_iter().map(String::from));
        let wrong: Vec<String> = names
            .iter()
            .filter_map(|name| {
                let sdk = owners.get(&format!("_{name}"))?;
                let recorded = system_library_of(name);
                (recorded != Some(sdk.as_str())).then(|| format!("{name}: {recorded:?}, SDK {sdk}"))
            })
            .collect();
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    fn published() -> exports::Recording {
        let mut out = exports::Recording::default();
        foundation::bootstrap();
        for framework in FRAMEWORKS {
            if let Some(provide) = framework.provide {
                provide(&mut out);
            }
            if let Some(data) = framework.data {
                for (name, addr) in data() {
                    out.data(&name, addr);
                }
            }
        }
        out
    }

    #[test]
    fn no_framework_defines_a_symbol_another_one_does() {
        if !using_builtin() {
            return;
        }
        let out = published();
        let mut seen: Vec<&str> = Vec::new();
        let mut twice: Vec<&str> = Vec::new();
        for name in out.symbols() {
            if seen.contains(&name) {
                twice.push(name);
            } else {
                seen.push(name);
            }
        }
        assert!(twice.is_empty(), "defined more than once: {twice:?}");
    }

    /// Foundation's Swift half is an image of the base; AppKit's re-exports
    /// are frameworks of this table, which need no stand-in to be fetched.
    #[test]
    fn foundation_stands_in_for_its_swift_half_alone() {
        use machish::resolve::SymbolProvider;
        if !using_builtin() {
            return;
        }
        let stand_ins = base_reexports();
        let foundation = framework!("Foundation");
        let found: Vec<_> = stand_ins
            .iter()
            .filter(|s| s.stands_for(foundation))
            .collect();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].reexports(foundation), [SWIFT_FOUNDATION]);
        assert!(
            found[0].stands_for(
                "/System/Library/Frameworks/Foundation.framework/Versions/C/Foundation"
            )
        );
        assert!(
            !stand_ins
                .iter()
                .any(|s| s.stands_for(framework!("ApplicationServices")))
        );
    }

    #[test]
    fn every_framework_answers_a_dlopen_by_its_leaf() {
        for framework in FRAMEWORKS {
            let paths = paths_of(framework);
            for name in std::iter::once(framework.leaf).chain(framework.umbrellas.iter().copied()) {
                let leaf = name.rsplit('/').next().unwrap();
                assert!(paths.iter().any(|p| p == leaf), "{leaf}");
                assert!(
                    paths
                        .iter()
                        .any(|p| p == &format!("{}/{name}.framework/{leaf}", framework_dir(leaf))),
                    "{leaf}: the install name"
                );
            }
        }
    }

    #[test]
    fn hitoolbox_bundle_resolves_keyboard_functions_and_data() {
        if !using_builtin() {
            return;
        }
        install();
        foundation::bootstrap();
        let identifier = foundation::string::from_str("com.apple.HIToolbox");
        // SAFETY: CoreFoundation's registered signatures and live CFString arguments.
        unsafe {
            let lookup: unsafe extern "C" fn(objc::object::Id) -> objc::object::Id =
                std::mem::transmute(
                    foundation::symbol("CFBundleGetBundleWithIdentifier").unwrap() as usize,
                );
            let function: unsafe extern "C" fn(
                objc::object::Id,
                objc::object::Id,
            ) -> *mut std::ffi::c_void = std::mem::transmute(
                foundation::symbol("CFBundleGetFunctionPointerForName").unwrap() as usize,
            );
            let data: unsafe extern "C" fn(
                objc::object::Id,
                objc::object::Id,
            ) -> *mut std::ffi::c_void = std::mem::transmute(
                foundation::symbol("CFBundleGetDataPointerForName").unwrap() as usize,
            );
            let bundle = lookup(identifier);
            assert!(!bundle.is_null());
            assert_eq!(bundle, lookup(identifier));
            let handle = darwin::images::open(Some("HIToolbox")).expect("the registered framework");
            for name in [
                "TISCopyCurrentKeyboardLayoutInputSource",
                "TISGetInputSourceProperty",
                "LMGetKbdType",
            ] {
                assert_eq!(
                    function(bundle, foundation::string::from_str(name)) as usize as u64,
                    darwin::images::symbol(handle, name).unwrap()
                );
            }
            let key = data(
                bundle,
                foundation::string::from_str("kTISPropertyUnicodeKeyLayoutData"),
            );
            assert!(!key.is_null());
            assert!(!key.cast::<objc::object::Id>().read().is_null());
            assert!(
                function(
                    bundle,
                    foundation::string::from_str("RosemaryMissingFunction")
                )
                .is_null()
            );
            assert!(
                lookup(foundation::string::from_str(
                    "com.example.RosemaryMissingBundle"
                ))
                .is_null()
            );
        }
    }

    #[test]
    fn a_published_function_is_the_one_dlsym_answers() {
        if !using_builtin() {
            return;
        }
        for framework in FRAMEWORKS {
            let (Some(provide), Some(answer)) = (framework.provide, framework.symbol) else {
                continue;
            };
            let mut out = exports::Recording::default();
            provide(&mut out);
            for (mach_o, address) in &out.functions {
                let bare = mach_o.strip_prefix('_').expect("the Mach-O underscore");
                assert_eq!(answer(bare), Some(*address), "{}: {mach_o}", framework.leaf);
            }
        }
    }
}
