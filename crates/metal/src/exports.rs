use super::*;

pub(super) fn devices() -> &'static [usize] {
    #[cfg(not(target_os = "macos"))]
    if std::env::var("ROSEMARY_METAL_BACKEND").as_deref() == Ok("native") {
        eprintln!("rosemary: native Metal backend requires macOS");
        return &[];
    }
    #[cfg(target_os = "macos")]
    if native::enabled() {
        return native::devices();
    }
    static DEVICES: OnceLock<Vec<usize>> = OnceLock::new();
    DEVICES.get_or_init(|| {
        bootstrap();
        let adapters = match vulkan::adapters() {
            Ok(adapters) => adapters,
            Err(reason) => {
                eprintln!("rosemary: Metal: {reason}");
                return Vec::new();
            }
        };
        adapters
            .iter()
            .enumerate()
            .map(|(ordinal, adapter)| {
                let gpu = match adapter.gpu() {
                    Ok(gpu) => Some(gpu),
                    Err(reason) => {
                        eprintln!(
                            "rosemary: Metal: {} has no logical device: {reason}",
                            adapter.name
                        );
                        None
                    }
                };
                object::make(
                    c"RosemaryMTLDevice",
                    Device {
                        ordinal: ordinal as u64 + 1,
                        name: foundation::string::from_str(&adapter.name),
                        recommended_working_set: adapter.recommended_working_set,
                        target: &adapter.target,
                        gpu,
                    },
                ) as usize
            })
            .filter(|device| *device != 0)
            // Cached and handed out at +0, so a guest that releases what
            // `MTLCreateSystemDefaultDevice` returned must not free it.
            .inspect(|device| objc::arc::make_immortal(*device as Id))
            .collect()
    })
}

/// Return the first Vulkan-backed Metal device, or nil when Vulkan is unavailable.
///
/// # Safety
///
/// Called through the Metal framework ABI.
pub unsafe extern "C" fn MTLCreateSystemDefaultDevice() -> Id {
    #[cfg(target_os = "macos")]
    if native::enabled() {
        return native::default_device();
    }
    devices()
        .first()
        .copied()
        .map_or(std::ptr::null_mut(), |device| device as Id)
}

/// Return a retained array containing every Vulkan-backed Metal device.
///
/// # Safety
///
/// Called through the Metal framework ABI.
pub unsafe extern "C" fn MTLCopyAllDevices() -> Id {
    bootstrap();
    let values = devices()
        .iter()
        .map(|device| *device as CFTypeRef)
        .collect::<Vec<_>>();
    corefoundation::collections::new_array(
        &values,
        corefoundation::callbacks::Policy::from_type_callbacks(),
        false,
    ) as Id
}

/// Return a retained device for the requested display.
///
/// # Safety
///
/// Called through the CoreGraphics framework ABI.
pub unsafe extern "C" fn CGDirectDisplayCopyCurrentMetalDevice(_display: u32) -> Id {
    // SAFETY: called through the framework ABI.
    let device = unsafe { MTLCreateSystemDefaultDevice() };
    objc::arc::retain(device)
}

pub fn data_symbols() -> Vec<(String, u64)> {
    bootstrap();
    [
        "MTLArgumentDescriptor",
        "MTLTextureDescriptor",
        "MTLVertexDescriptor",
        "MTLVertexAttributeDescriptor",
        "MTLVertexBufferLayoutDescriptor",
        "MTLSamplerDescriptor",
        "MTLHeapDescriptor",
        "MTLDepthStencilDescriptor",
        "MTLStencilDescriptor",
        "MTLRenderPipelineDescriptor",
        "MTLRenderPipelineColorAttachmentDescriptor",
        "MTLRenderPassDescriptor",
        "MTLRenderPassAttachmentDescriptor",
        "MTLRenderPassColorAttachmentDescriptor",
        "MTLRenderPassDepthAttachmentDescriptor",
        "MTLRenderPassStencilAttachmentDescriptor",
        "MTLCompileOptions",
        "MTLComputePipelineDescriptor",
        "MTLPipelineBufferDescriptor",
        "MTLPipelineBufferDescriptorArray",
        "MTLFunctionConstantValues",
        "MTLStageInputOutputDescriptor",
        "MTLSharedEventListener",
        "MTLCommandBufferDescriptor",
        "MTLCommandQueueDescriptor",
    ]
    .into_iter()
    .filter_map(|name| {
        let name_c = std::ffi::CString::new(name).ok()?;
        let class = objc::class::lookup(&name_c)?;
        Some((
            format!("_OBJC_CLASS_$_{name}"),
            objc::class::ptr(class) as usize as u64,
        ))
    })
    .chain(corefoundation::base::string_globals(CONSTANTS))
    .collect()
}

/// Metal's string constants, with the values macOS has.
const CONSTANTS: &[(&str, &str)] = &[
    ("_MTLCommonCounterTimestamp", "GPUTimestamp"),
    ("_MTLCommonCounterSetTimestamp", "timestamp"),
    ("_MTLCommonCounterSetStageUtilization", "stageutilization"),
    ("_MTLCommonCounterSetStatistic", "statistic"),
    ("_MTLCounterErrorDomain", "MTLCounterErrorDomain"),
    ("_MTLDeviceWasAddedNotification", "MTLDeviceWasAdded"),
    ("_MTLDeviceWasRemovedNotification", "MTLDeviceWasRemoved"),
    (
        "_MTLDeviceRemovalRequestedNotification",
        "MTLDeviceRemovalRequested",
    ),
];

/// `NSArray *MTLCopyAllDevicesWithObserver(id *observer,
/// void (^)(id<MTLDevice>, NSString *))`: the observer is a token to give back,
/// as no device comes or goes while the guest runs.
///
/// # Safety
///
/// Called through the Metal framework ABI.
pub unsafe extern "C" fn MTLCopyAllDevicesWithObserver(observer: *mut Id, _handler: Id) -> Id {
    bootstrap();
    if !observer.is_null() {
        let class = objc::class::lookup(c"NSObject").expect("the runtime's own NSObject");
        // SAFETY: the caller's out-parameter.
        unsafe {
            observer.write(objc::arc::autorelease(objc::object::create_instance(
                class, 0,
            )))
        };
    }
    // SAFETY: the same framework ABI.
    unsafe { MTLCopyAllDevices() }
}

/// `void MTLRemoveDeviceObserver(id)`.
pub extern "C" fn MTLRemoveDeviceObserver(_observer: Id) {}

/// Metal's entry points.
///
/// The crate has a module of this name too, so the macro is spelled absolutely.
mod entries {
    use super::{
        CGDirectDisplayCopyCurrentMetalDevice, MTLCopyAllDevices, MTLCopyAllDevicesWithObserver,
        MTLCreateSystemDefaultDevice, MTLRemoveDeviceObserver,
    };

    ::exports::exports! {
        functions {
            "MTLCreateSystemDefaultDevice" => MTLCreateSystemDefaultDevice,
            "MTLCopyAllDevices" => MTLCopyAllDevices,
            "MTLCopyAllDevicesWithObserver" => MTLCopyAllDevicesWithObserver,
            "MTLRemoveDeviceObserver" => MTLRemoveDeviceObserver,
            "CGDirectDisplayCopyCurrentMetalDevice" => CGDirectDisplayCopyCurrentMetalDevice,
        }
    }
}

#[allow(unused_imports)]
pub use entries::{MODULE, names, provide};

/// The address `name` has here, in either spelling.
///
/// Both, unlike every other crate's: a caller that has not stripped the Mach-O
/// underscore gets the same answer as one that has.
pub fn symbol(name: &str) -> Option<u64> {
    entries::symbol(name.trim_start_matches('_'))
}
