//! Experimental guest-object bridge to the host macOS Metal framework.
//! Host Objective-C objects never cross into the built-in guest runtime.

use super::*;

pub(super) mod argument;
mod blit;
mod callback;
mod compute;
pub(crate) use compute::default_language_version;
mod depth;
mod layer;
mod render;
mod sampler;
mod texture;
use std::ffi::{CStr, c_char, c_void};
use std::sync::Arc;

type HostId = *mut c_void;
type HostSel = *const c_void;

const MTL_TEXTURE_TYPE_1D: u64 = 0;
const MTL_TEXTURE_TYPE_1D_ARRAY: u64 = 1;
const MTL_TEXTURE_TYPE_2D_ARRAY: u64 = 3;
const MTL_TEXTURE_TYPE_2D_MULTISAMPLE: u64 = 4;
const MTL_TEXTURE_TYPE_CUBE_ARRAY: u64 = 6;
const MTL_TEXTURE_TYPE_3D: u64 = 7;
const MTL_TEXTURE_TYPE_2D_MULTISAMPLE_ARRAY: u64 = 8;

// Apple Metal setters raise an Objective-C exception, which cannot unwind
// into the guest, for an unknown enumerator. Guest values are checked
// against the last enumerator of each enum before they reach the host.
const MTL_COMPARE_FUNCTION_ALWAYS: u64 = 7;
const MTL_STENCIL_OPERATION_DECREMENT_WRAP: u64 = 7;
const MTL_VERTEX_FORMAT_INVALID: u64 = 0;
const MTL_VERTEX_STEP_FUNCTION_PER_PATCH_CONTROL_POINT: u64 = 4;
const MTL_BLEND_FACTOR_ONE_MINUS_SOURCE1_ALPHA: u64 = 18;
const MTL_BLEND_OPERATION_MAX: u64 = 4;
const MTL_PRIMITIVE_TOPOLOGY_CLASS_TRIANGLE: u64 = 3;
const MTL_LOAD_ACTION_CLEAR: u64 = 2;
const MTL_STORE_ACTION_CUSTOM_SAMPLE_DEPTH_STORE: u64 = 5;
const MTL_MULTISAMPLE_DEPTH_RESOLVE_FILTER_MAX: u64 = 2;
const MTL_MULTISAMPLE_STENCIL_RESOLVE_FILTER_DEPTH_RESOLVED_SAMPLE: u64 = 1;
const MTL_CULL_MODE_BACK: u64 = 2;
const MTL_WINDING_COUNTER_CLOCKWISE: u64 = 1;
const MTL_TRIANGLE_FILL_MODE_LINES: u64 = 1;
const MTL_INDEX_TYPE_UINT16: u64 = 0;
const MTL_INDEX_TYPE_UINT32: u64 = 1;
const MTL_SAMPLER_MIN_MAG_FILTER_LINEAR: u64 = 1;
const MTL_SAMPLER_MIP_FILTER_LINEAR: u64 = 2;
const MTL_SAMPLER_ADDRESS_MODE_CLAMP_TO_BORDER_COLOR: u64 = 5;
const MTL_SAMPLER_BORDER_COLOR_OPAQUE_WHITE: u64 = 2;
const MTL_COMMAND_BUFFER_ERROR_OPTION_ENCODER_EXECUTION_STATUS: u64 = 1;
const MTL_LIBRARY_ERROR_UNSUPPORTED: i64 = 1;
const MTL_RENDER_PIPELINE_ERROR_INTERNAL: i64 = 1;

/// The most `setBytes:` and its vertex/fragment forms accept.
const MAX_INLINE_BYTES: u64 = 4096;
const MAX_SAMPLER_ANISOTROPY: u64 = 16;
const MAX_RASTER_SAMPLE_COUNT: u64 = 16;

#[link(name = "Metal", kind = "framework")]
unsafe extern "C" {
    #[link_name = "MTLCopyAllDevices"]
    fn host_copy_all_devices() -> HostId;
    #[link_name = "MTLCreateSystemDefaultDevice"]
    fn host_create_default_device() -> HostId;
}

// Native host libdispatch, not the guest's reimplemented dispatch_data_t.
// A NULL destructor requests a fully owned copy of the input buffer.
unsafe extern "C" {
    #[link_name = "dispatch_data_create"]
    fn host_dispatch_data_create(
        bytes: *const c_void,
        length: usize,
        queue: *mut c_void,
        destructor: *mut c_void,
    ) -> HostId;
    #[link_name = "dispatch_release"]
    fn host_dispatch_release(data: HostId);
}

#[link(name = "objc")]
unsafe extern "C" {
    #[link_name = "objc_getClass"]
    fn host_get_class(name: *const c_char) -> HostId;
    #[link_name = "sel_registerName"]
    fn host_sel_register_name(name: *const c_char) -> HostSel;
    #[link_name = "objc_msgSend"]
    fn host_msg_send();
    #[link_name = "objc_retain"]
    fn host_retain(object: HostId) -> HostId;
    #[link_name = "objc_release"]
    fn host_release(object: HostId);
    #[link_name = "objc_autoreleasePoolPush"]
    fn host_pool_push() -> *mut c_void;
    #[link_name = "objc_autoreleasePoolPop"]
    fn host_pool_pop(token: *mut c_void);
}

// Each selector is dispatched with its declared Objective-C method ABI.
// A single symbol declaration avoids conflicting extern signatures.
macro_rules! native_send {
    ($name:ident($($arg:ident: $ty:ty),* $(,)?) -> $ret:ty) => {
        unsafe fn $name(receiver: HostId, selector: HostSel, $($arg: $ty),*) -> $ret {
            let send: unsafe extern "C" fn(HostId, HostSel, $($ty),*) -> $ret =
                unsafe { std::mem::transmute(host_msg_send as unsafe extern "C" fn()) };
            unsafe { send(receiver, selector, $($arg),*) }
        }
    };
}

native_send!(host_send_id() -> HostId);
native_send!(host_send_id_id(argument: HostId) -> HostId);
native_send!(host_send_id_ptr(argument: *const c_void) -> HostId);
native_send!(host_send_id_id_ptr(argument: HostId, error: *mut HostId) -> HostId);
native_send!(host_send_id_id_id_ptr(source: HostId, options: HostId, error: *mut HostId) -> HostId);
native_send!(host_send_id_u64(value: u64) -> HostId);
native_send!(host_send_id_u64_u64(first: u64, second: u64) -> HostId);
native_send!(host_send_id_ptr_u64_u64(bytes: *const u8, length: u64, options: u64) -> HostId);
native_send!(host_send_u64() -> u64);
native_send!(host_send_bool() -> bool);
native_send!(host_send_bool_u64(value: u64) -> bool);
native_send!(host_send_bool_sel(value: HostSel) -> bool);
native_send!(host_send_ptr() -> *mut c_void);
native_send!(host_constant(index: u64) -> *mut u8);
native_send!(host_send_void() -> ());
native_send!(host_send_void_u64(value: u64) -> ());
native_send!(host_send_void_f32(value: f32) -> ());
native_send!(host_send_void_f64(value: f64) -> ());
native_send!(host_send_void_f32_f32_f32(first: f32, second: f32, third: f32) -> ());
native_send!(
    host_send_void_f32_f32_f32_f32(first: f32, second: f32, third: f32, fourth: f32) -> ()
);
native_send!(host_send_void_id_u64(argument: HostId, index: u64) -> ());
native_send!(host_send_void_id_f64(argument: HostId, value: f64) -> ());
native_send!(host_send_void_u64_u64_u64(first: u64, second: u64, third: u64) -> ());
native_send!(host_send_void_u64_u64(first: u64, second: u64) -> ());
native_send!(
    host_send_void_u64_u64_u64_u64(first: u64, second: u64, third: u64, fourth: u64) -> ()
);
native_send!(
    host_send_void_u64_u64_u64_u64_u64(
        first: u64,
        second: u64,
        third: u64,
        fourth: u64,
        fifth: u64,
    ) -> ()
);
native_send!(
    host_send_void_indexed_once(
        primitive: u64,
        index_count: u64,
        index_type: u64,
        index_buffer: HostId,
        index_offset: u64,
    ) -> ()
);
native_send!(
    host_send_void_indexed(
        primitive: u64,
        index_count: u64,
        index_type: u64,
        index_buffer: HostId,
        index_offset: u64,
        instance_count: u64,
    ) -> ()
);
native_send!(
    host_send_void_indexed_base(
        primitive: u64,
        index_count: u64,
        index_type: u64,
        index_buffer: HostId,
        index_offset: u64,
        instance_count: u64,
        base_vertex: i64,
        base_instance: u64,
    ) -> ()
);
native_send!(host_send_void_clear_color(color: encoder::ClearColor) -> ());
native_send!(host_send_void_viewport(viewport: encoder::Viewport) -> ());
native_send!(host_send_void_scissor(rect: encoder::ScissorRect) -> ());
native_send!(host_send_void_id(argument: HostId) -> ());
native_send!(host_send_void_id_id(first: HostId, second: HostId) -> ());
native_send!(host_send_void_size(size: foundation::geometry::NSSize) -> ());
native_send!(host_send_void_rect(rect: foundation::geometry::NSRect) -> ());
native_send!(host_send_void_bool(value: bool) -> ());
native_send!(host_send_void_id_u64_u64(argument: HostId, offset: u64, index: u64) -> ());
native_send!(host_send_void_ptr_u64_u64(bytes: *const c_void, length: u64, index: u64) -> ());
native_send!(host_send_void_size_size(groups: encoder::MtlSize, threads: encoder::MtlSize) -> ());
native_send!(
    host_send_void_region_u64_ptr_u64(
        region: texture::Region,
        mip_level: u64,
        bytes: *const c_void,
        bytes_per_row: u64,
    ) -> ()
);
native_send!(
    host_send_void_region_u64_u64_ptr_u64_u64(
        region: texture::Region,
        mip_level: u64,
        slice: u64,
        bytes: *const c_void,
        bytes_per_row: u64,
        bytes_per_image: u64,
    ) -> ()
);
native_send!(
    host_send_void_ptr_u64_u64_region_u64_u64(
        bytes: *mut c_void,
        bytes_per_row: u64,
        bytes_per_image: u64,
        region: texture::Region,
        mip_level: u64,
        slice: u64,
    ) -> ()
);
native_send!(
    host_send_void_ptr_u64_region_u64(
        bytes: *mut c_void,
        bytes_per_row: u64,
        region: texture::Region,
        mip_level: u64,
    ) -> ()
);
native_send!(
    host_send_void_id_u64_id_u64_u64(
        source: HostId,
        source_offset: u64,
        destination: HostId,
        destination_offset: u64,
        size: u64,
    ) -> ()
);
native_send!(
    host_send_void_texture_to_texture(
        source: HostId,
        source_slice: u64,
        source_level: u64,
        source_origin: encoder::MtlOrigin,
        size: encoder::MtlSize,
        destination: HostId,
        destination_slice: u64,
        destination_level: u64,
        destination_origin: encoder::MtlOrigin,
    ) -> ()
);
native_send!(
    host_send_void_buffer_to_texture(
        buffer: HostId,
        offset: u64,
        bytes_per_row: u64,
        bytes_per_image: u64,
        size: encoder::MtlSize,
        texture: HostId,
        slice: u64,
        mip_level: u64,
        origin: encoder::MtlOrigin,
    ) -> ()
);
native_send!(
    host_send_void_texture_to_buffer(
        texture: HostId,
        slice: u64,
        mip_level: u64,
        origin: encoder::MtlOrigin,
        size: encoder::MtlSize,
        buffer: HostId,
        offset: u64,
        bytes_per_row: u64,
        bytes_per_image: u64,
    ) -> ()
);

struct HostPool(*mut c_void);

impl HostPool {
    fn new() -> Self {
        Self(unsafe { host_pool_push() })
    }
}

impl Drop for HostPool {
    fn drop(&mut self) {
        unsafe { host_pool_pop(self.0) };
    }
}

fn sel(name: &CStr) -> HostSel {
    unsafe { host_sel_register_name(name.as_ptr()) }
}

struct NativeDevice {
    host: HostId,
    name: Id,
}

struct NativeQueue {
    host: HostId,
    device: Id,
}

struct NativeBuffer {
    host: HostId,
    device: Id,
}

struct NativeCommandBuffer {
    host: HostId,
    queue: Id,
    scheduled_handlers: Vec<usize>,
    completed_handlers: Vec<usize>,
    progress: Arc<crate::completion::CallbackProgress>,
}

/// Whether a native Metal test should run its body in this process. Native
/// mode replaces CAMetalLayer methods process-wide, so it must never share a
/// process with the Vulkan-backed tests: outside a native-mode process, the
/// test runs again in a child of its own with the mode selected.
#[cfg(test)]
fn run_native_test_here() -> bool {
    enabled() || sdl3::isolated::run_here_with_env(&[("ROSEMARY_METAL_BACKEND", "native")])
}

pub(super) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("ROSEMARY_METAL_BACKEND").as_deref() == Ok("native"))
}

fn bootstrap() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        crate::bootstrap();
        let device = object::register::<NativeDevice>(c"RosemaryNativeMTLDevice");
        let queue = object::register::<NativeQueue>(c"RosemaryNativeMTLCommandQueue");
        let buffer = object::register::<NativeBuffer>(c"RosemaryNativeMTLBuffer");
        let command = object::register::<NativeCommandBuffer>(c"RosemaryNativeMTLCommandBuffer");
        methods!(device, {
            "name" => device_name, c"@16@0:8";
            "registryID" => device_registry_id, c"Q16@0:8";
            "hasUnifiedMemory" => device_unified, c"B16@0:8";
            "isLowPower" => device_low_power, c"B16@0:8";
            "isHeadless" => device_headless, c"B16@0:8";
            "recommendedMaxWorkingSetSize" => device_working_set, c"Q16@0:8";
            "maxBufferLength" => device_max_buffer_length, c"Q16@0:8";
            "maxThreadgroupMemoryLength" => device_max_threadgroup_memory, c"Q16@0:8";
            "isRemovable" => device_removable, c"B16@0:8";
            "supportsFamily:" => device_supports_family, c"B24@0:8Q16";
            "supportsFeatureSet:" => device_supports_feature_set, c"B24@0:8Q16";
            "supportsTextureSampleCount:" => device_supports_texture_sample_count, c"B24@0:8Q16";
            "supportsVertexAmplificationCount:" => crate::device::supports_vertex_amplification, c"B24@0:8Q16";
            "newArgumentEncoderWithArguments:" => crate::argument::new_encoder, c"@24@0:8@16";
            "argumentBuffersSupport" => device_argument_buffers_support, c"Q16@0:8";
            "currentAllocatedSize" => current_allocated_size, c"Q16@0:8";
            "isDepth24Stencil8PixelFormatSupported" => device_depth24_stencil8_supported, c"B16@0:8";
            "newCommandQueue" => new_queue, c"@16@0:8";
            "newCommandQueueWithMaxCommandBufferCount:" => new_queue_with_count, c"@24@0:8Q16";
            "newBufferWithLength:options:" => new_buffer, c"@32@0:8Q16Q24";
            "newBufferWithBytes:length:options:" => new_buffer_with_bytes, c"@40@0:8^v16Q24Q32";
            "newTextureWithDescriptor:" => texture::new_texture, c"@24@0:8@16";
            "newSamplerStateWithDescriptor:" => sampler::new_sampler, c"@24@0:8@16";
            "newDepthStencilStateWithDescriptor:" => depth::new_state, c"@24@0:8@16";
            "newLibraryWithSource:options:error:" => compute::new_library_with_source,
                c"@40@0:8@16@24^@32";
            "newDefaultLibrary" => compute::new_default_library, c"@16@0:8";
            "newLibraryWithData:error:" => compute::new_library_with_data, c"@32@0:8@16^@24";

            "newComputePipelineStateWithFunction:error:" => compute::new_compute_pipeline,
                c"@32@0:8@16^@24";
            "newRenderPipelineStateWithDescriptor:error:" => render::new_render_pipeline,
                c"@32@0:8@16^@24";
            "dealloc" => device_dealloc, c"v16@0:8";
        });
        methods!(queue, {
            "device" => queue_device, c"@16@0:8";
            "commandBuffer" => new_command_buffer, c"@16@0:8";
            "commandBufferWithUnretainedReferences" => new_command_buffer_with_unretained_references, c"@16@0:8";
            "commandBufferWithDescriptor:" => new_command_buffer_with_descriptor, c"@24@0:8@16";
            "dealloc" => queue_dealloc, c"v16@0:8";
        });
        methods!(buffer, {
            "device" => buffer_device, c"@16@0:8";
            "contents" => buffer_contents, c"^v16@0:8";
            "length" => buffer_length, c"Q16@0:8";
            "storageMode" => buffer_storage_mode, c"Q16@0:8";
            "dealloc" => buffer_dealloc, c"v16@0:8";
        });
        blit::install();
        compute::install();
        render::install();
        depth::install();
        sampler::install();
        texture::install();
        layer::install();
        methods!(command, {
            "device" => command_device, c"@16@0:8";
            "commandQueue" => command_queue, c"@16@0:8";
            "commit" => command_commit, c"v16@0:8";
            "enqueue" => command_enqueue, c"v16@0:8";
            "waitUntilScheduled" => command_wait_scheduled, c"v16@0:8";
            "waitUntilCompleted" => command_wait, c"v16@0:8";
            "addCompletedHandler:" => add_command_handler, c"v24@0:8@?16";
            "addScheduledHandler:" => add_command_handler, c"v24@0:8@?16";
            "status" => command_status, c"Q16@0:8";
            "presentDrawable:" => layer::present_drawable, c"v24@0:8@16";
            "presentDrawable:atTime:" => layer::present_drawable_at_time, c"v32@0:8@16d24";
            "presentDrawable:afterMinimumDuration:" => layer::present_drawable_after_minimum_duration, c"v32@0:8@16d24";
            "blitCommandEncoder" => blit::new_blit_encoder, c"@16@0:8";
            "computeCommandEncoder" => compute::new_compute_encoder, c"@16@0:8";
            "renderCommandEncoderWithDescriptor:" => render::new_render_encoder, c"@24@0:8@16";
            "pushDebugGroup:" => crate::no_op, c"v24@0:8@16";
            "popDebugGroup" => crate::no_op, c"v16@0:8";
            "dealloc" => command_dealloc, c"v16@0:8";
        });
        for name in ENCODER_CLASSES {
            let class = objc::class::lookup(name).expect("native encoders are registered");
            methods!(class, {
                "pushDebugGroup:" => crate::no_op, c"v24@0:8@16";
                "popDebugGroup" => crate::no_op, c"v16@0:8";
                "insertDebugSignpost:" => crate::no_op, c"v24@0:8@16";
            });
        }
        crate::add_labels(&LABELED_CLASSES);
    });
}

const ENCODER_CLASSES: [&CStr; 3] = [
    c"RosemaryNativeMTLBlitCommandEncoder",
    c"RosemaryNativeMTLComputeCommandEncoder",
    c"RosemaryNativeMTLRenderCommandEncoder",
];

/// Every guest-visible native Metal object answers `-label`/`-setLabel:`.
const LABELED_CLASSES: [&CStr; 15] = [
    c"RosemaryNativeMTLDevice",
    c"RosemaryNativeMTLCommandQueue",
    c"RosemaryNativeMTLBuffer",
    c"RosemaryNativeMTLCommandBuffer",
    c"RosemaryNativeMTLBlitCommandEncoder",
    c"RosemaryNativeMTLComputeCommandEncoder",
    c"RosemaryNativeMTLRenderCommandEncoder",
    c"RosemaryNativeMTLLibrary",
    c"RosemaryNativeMTLFunction",
    c"RosemaryNativeMTLComputePipelineState",
    c"RosemaryNativeMTLRenderPipelineState",
    c"RosemaryNativeMTLDepthStencilState",
    c"RosemaryNativeMTLSamplerState",
    c"RosemaryNativeMTLTexture",
    c"RosemaryNativeCAMetalDrawable",
];

// The caller transfers one host retain to the guest-facing wrapper.
fn wrap_device(host: HostId) -> Id {
    if host.is_null() {
        return std::ptr::null_mut();
    }
    let _pool = HostPool::new();
    let native_name = unsafe { host_send_id(host, sel(c"name")) };
    let name = if native_name.is_null() {
        std::ptr::null_mut()
    } else {
        let utf8 = unsafe { host_send_ptr(native_name, sel(c"UTF8String")) };
        if utf8.is_null() {
            std::ptr::null_mut()
        } else {
            let name = unsafe { CStr::from_ptr(utf8.cast()) };
            foundation::string::from_str(&name.to_string_lossy())
        }
    };
    object::make(c"RosemaryNativeMTLDevice", NativeDevice { host, name })
}

fn wrap_queue(host: HostId, device: Id) -> Id {
    if host.is_null() {
        return std::ptr::null_mut();
    }
    objc::arc::retain(device);
    object::make(
        c"RosemaryNativeMTLCommandQueue",
        NativeQueue { host, device },
    )
}

fn wrap_buffer(host: HostId, device: Id) -> Id {
    if host.is_null() {
        return std::ptr::null_mut();
    }
    objc::arc::retain(device);
    object::make(c"RosemaryNativeMTLBuffer", NativeBuffer { host, device })
}

pub(super) fn devices() -> &'static [usize] {
    static DEVICES: OnceLock<Vec<usize>> = OnceLock::new();
    DEVICES.get_or_init(|| {
        bootstrap();
        let _pool = HostPool::new();
        let array = unsafe { host_copy_all_devices() };
        if array.is_null() {
            return Vec::new();
        }
        let count = unsafe { host_send_u64(array, sel(c"count")) };
        let mut devices = Vec::with_capacity(count as usize);
        for i in 0..count {
            let host = unsafe { host_send_id_u64(array, sel(c"objectAtIndex:"), i) };
            if !host.is_null() {
                let retained = unsafe { host_retain(host) };
                let guest = wrap_device(retained);
                if !guest.is_null() {
                    // Cached and handed out at +0; see `default_device`.
                    objc::arc::make_immortal(guest);
                    devices.push(guest as usize);
                }
            }
        }
        unsafe { host_release(array) };
        devices
    })
}

/// The device `MTLCreateSystemDefaultDevice` returns. Every device wrapper
/// is cached and handed out at +0, so each is pinned: a guest releasing its
/// create-rule reference must not free the host device under the cache.
pub(super) fn default_device() -> Id {
    static DEFAULT: OnceLock<usize> = OnceLock::new();
    *DEFAULT.get_or_init(|| {
        bootstrap();
        let _pool = HostPool::new();
        let default = unsafe { host_create_default_device() };
        if default.is_null() {
            return 0;
        }
        if let Some(&guest) = devices().iter().find(|&&guest| {
            let wrapped = unsafe { object::body::<NativeDevice>(guest as Id) };
            wrapped.host == default
        }) {
            unsafe { host_release(default) };
            guest
        } else {
            let guest = wrap_device(default);
            objc::arc::make_immortal(guest);
            guest as usize
        }
    }) as Id
}

unsafe extern "C" fn device_name(receiver: Id, _sel: Sel) -> Id {
    unsafe { object::body::<NativeDevice>(receiver) }.name
}

unsafe extern "C" fn device_registry_id(receiver: Id, _sel: Sel) -> u64 {
    let _pool = HostPool::new();
    unsafe {
        host_send_u64(
            object::body::<NativeDevice>(receiver).host,
            sel(c"registryID"),
        )
    }
}
unsafe extern "C" fn device_working_set(receiver: Id, _sel: Sel) -> u64 {
    let _pool = HostPool::new();
    unsafe {
        host_send_u64(
            object::body::<NativeDevice>(receiver).host,
            sel(c"recommendedMaxWorkingSetSize"),
        )
    }
}
unsafe extern "C" fn device_max_buffer_length(receiver: Id, _sel: Sel) -> u64 {
    let _pool = HostPool::new();
    unsafe {
        host_send_u64(
            object::body::<NativeDevice>(receiver).host,
            sel(c"maxBufferLength"),
        )
    }
}
unsafe extern "C" fn device_max_threadgroup_memory(receiver: Id, _sel: Sel) -> u64 {
    let _pool = HostPool::new();
    unsafe {
        host_send_u64(
            object::body::<NativeDevice>(receiver).host,
            sel(c"maxThreadgroupMemoryLength"),
        )
    }
}
unsafe extern "C" fn device_removable(receiver: Id, _sel: Sel) -> bool {
    let _pool = HostPool::new();
    unsafe {
        host_send_bool(
            object::body::<NativeDevice>(receiver).host,
            sel(c"isRemovable"),
        )
    }
}
unsafe extern "C" fn device_unified(receiver: Id, _sel: Sel) -> bool {
    let _pool = HostPool::new();
    unsafe {
        host_send_bool(
            object::body::<NativeDevice>(receiver).host,
            sel(c"hasUnifiedMemory"),
        )
    }
}
unsafe extern "C" fn device_low_power(receiver: Id, _sel: Sel) -> bool {
    let _pool = HostPool::new();
    unsafe {
        host_send_bool(
            object::body::<NativeDevice>(receiver).host,
            sel(c"isLowPower"),
        )
    }
}
unsafe extern "C" fn device_headless(receiver: Id, _sel: Sel) -> bool {
    let _pool = HostPool::new();
    unsafe {
        host_send_bool(
            object::body::<NativeDevice>(receiver).host,
            sel(c"isHeadless"),
        )
    }
}

/// The deprecated MTLFeatureSet check is still used by older Metal clients
/// such as Roblox. Ask the host driver directly; it may report a different
/// capability set on each supported device generation.
unsafe extern "C" fn device_supports_feature_set(receiver: Id, _sel: Sel, feature: u64) -> bool {
    let _pool = HostPool::new();
    let host = unsafe { object::body::<NativeDevice>(receiver) }.host;
    let query = sel(c"supportsFeatureSet:");
    if !unsafe { host_send_bool_sel(host, sel(c"respondsToSelector:"), query) } {
        gpu::trace("native Metal driver does not implement supportsFeatureSet:".to_string());
        return false;
    }
    unsafe { host_send_bool_u64(host, query, feature) }
}

unsafe extern "C" fn device_supports_texture_sample_count(
    receiver: Id,
    _sel: Sel,
    count: u64,
) -> bool {
    let _pool = HostPool::new();
    let host = unsafe { object::body::<NativeDevice>(receiver) }.host;
    unsafe { host_send_bool_u64(host, sel(c"supportsTextureSampleCount:"), count) }
}

unsafe extern "C" fn device_depth24_stencil8_supported(receiver: Id, _sel: Sel) -> bool {
    let _pool = HostPool::new();
    let host = unsafe { object::body::<NativeDevice>(receiver) }.host;
    let query = sel(c"isDepth24Stencil8PixelFormatSupported");
    if !unsafe { host_send_bool_sel(host, sel(c"respondsToSelector:"), query) } {
        gpu::trace("native Metal driver lacks depth24/stencil8 capability query".to_string());
        return false;
    }
    unsafe { host_send_bool(host, query) }
}

unsafe extern "C" fn device_argument_buffers_support(receiver: Id, _sel: Sel) -> u64 {
    let _pool = HostPool::new();
    let host = unsafe { object::body::<NativeDevice>(receiver) }.host;
    unsafe { host_send_u64(host, sel(c"argumentBuffersSupport")) }
}

unsafe extern "C" fn device_supports_family(receiver: Id, _sel: Sel, family: u64) -> bool {
    let _pool = HostPool::new();
    unsafe {
        host_send_bool_u64(
            object::body::<NativeDevice>(receiver).host,
            sel(c"supportsFamily:"),
            family,
        )
    }
}
unsafe extern "C" fn device_dealloc(receiver: Id, _sel: Sel) {
    let device = unsafe { object::body::<NativeDevice>(receiver) };
    objc::arc::release(device.name);
    unsafe { host_release(device.host) };
    objc::arc::finalize(receiver);
}
unsafe extern "C" fn new_queue(receiver: Id, _sel: Sel) -> Id {
    let _pool = HostPool::new();
    let host = unsafe {
        host_send_id(
            object::body::<NativeDevice>(receiver).host,
            sel(c"newCommandQueue"),
        )
    };
    wrap_queue(host, receiver)
}
unsafe extern "C" fn new_queue_with_count(receiver: Id, _sel: Sel, count: u64) -> Id {
    let _pool = HostPool::new();
    let host = unsafe {
        host_send_id_u64(
            object::body::<NativeDevice>(receiver).host,
            sel(c"newCommandQueueWithMaxCommandBufferCount:"),
            count,
        )
    };
    wrap_queue(host, receiver)
}
unsafe extern "C" fn new_buffer(receiver: Id, _sel: Sel, length: usize, options: u64) -> Id {
    let _pool = HostPool::new();
    let host = unsafe {
        host_send_id_u64_u64(
            object::body::<NativeDevice>(receiver).host,
            sel(c"newBufferWithLength:options:"),
            length as u64,
            options,
        )
    };
    wrap_buffer(host, receiver)
}
unsafe extern "C" fn new_buffer_with_bytes(
    receiver: Id,
    _sel: Sel,
    bytes: *const u8,
    length: usize,
    options: u64,
) -> Id {
    if bytes.is_null() && length != 0 {
        return std::ptr::null_mut();
    }
    let _pool = HostPool::new();
    let host = unsafe {
        host_send_id_ptr_u64_u64(
            object::body::<NativeDevice>(receiver).host,
            sel(c"newBufferWithBytes:length:options:"),
            bytes,
            length as u64,
            options,
        )
    };
    wrap_buffer(host, receiver)
}
unsafe extern "C" fn queue_device(receiver: Id, _sel: Sel) -> Id {
    unsafe { object::body::<NativeQueue>(receiver) }.device
}
unsafe extern "C" fn queue_dealloc(receiver: Id, _sel: Sel) {
    let queue = unsafe { object::body::<NativeQueue>(receiver) };
    unsafe { host_release(queue.host) };
    objc::arc::release(queue.device);
    objc::arc::finalize(receiver);
}
unsafe extern "C" fn new_command_buffer(receiver: Id, _sel: Sel) -> Id {
    make_command_buffer(receiver, c"commandBuffer")
}

unsafe extern "C" fn new_command_buffer_with_unretained_references(receiver: Id, _sel: Sel) -> Id {
    let queue = unsafe { object::body::<NativeQueue>(receiver) };
    let requested = sel(c"commandBufferWithUnretainedReferences");
    let _pool = HostPool::new();
    if !unsafe { host_send_bool_sel(queue.host, sel(c"respondsToSelector:"), requested) } {
        // Older host Metal implementations can lack the unretained variant.
        // Retaining instead is safe, at the cost of a longer resource lifetime.
        return make_command_buffer(receiver, c"commandBuffer");
    }
    make_command_buffer(receiver, c"commandBufferWithUnretainedReferences")
}

unsafe extern "C" fn new_command_buffer_with_descriptor(
    receiver: Id,
    _sel: Sel,
    descriptor: Id,
) -> Id {
    if !object::is_kind(descriptor, c"MTLCommandBufferDescriptor") {
        gpu::trace("native Metal command buffer requires a valid descriptor".to_string());
        return std::ptr::null_mut();
    }
    let guest_bool: unsafe extern "C" fn(Id, Sel) -> bool =
        unsafe { std::mem::transmute(objc::msg::entry()) };
    let guest_number: unsafe extern "C" fn(Id, Sel) -> u64 =
        unsafe { std::mem::transmute(objc::msg::entry()) };
    let retained = unsafe { guest_bool(descriptor, objc::sel::get("retainedReferences")) };
    let errors = unsafe { guest_number(descriptor, objc::sel::get("errorOptions")) };
    // The sole public option bit; never pass arbitrary guest bits to Metal.
    if errors & !MTL_COMMAND_BUFFER_ERROR_OPTION_ENCODER_EXECUTION_STATUS != 0 {
        gpu::trace(
            "native Metal command buffer descriptor has unsupported errorOptions".to_string(),
        );
        return std::ptr::null_mut();
    }
    let _pool = HostPool::new();
    let queue = unsafe { object::body::<NativeQueue>(receiver) };
    let selector = sel(c"commandBufferWithDescriptor:");
    if !unsafe { host_send_bool_sel(queue.host, sel(c"respondsToSelector:"), selector) } {
        // Older host devices support only the legacy creation entrypoints.
        if errors != 0 {
            return std::ptr::null_mut();
        }
        return if retained {
            make_command_buffer(receiver, c"commandBuffer")
        } else {
            unsafe { new_command_buffer_with_unretained_references(receiver, std::ptr::null()) }
        };
    }
    let host_class = unsafe { host_get_class(c"MTLCommandBufferDescriptor".as_ptr()) };
    if host_class.is_null() {
        return std::ptr::null_mut();
    }
    let host_descriptor = unsafe { host_send_id(host_class, sel(c"new")) };
    if host_descriptor.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        host_send_void_bool(host_descriptor, sel(c"setRetainedReferences:"), retained);
        host_send_void_u64(host_descriptor, sel(c"setErrorOptions:"), errors);
    }
    let host = unsafe { host_send_id_id(queue.host, selector, host_descriptor) };
    unsafe { host_release(host_descriptor) };
    wrap_command_buffer(receiver, host)
}

fn make_command_buffer(receiver: Id, selector: &CStr) -> Id {
    let _pool = HostPool::new();
    let queue = unsafe { object::body::<NativeQueue>(receiver) };
    let host = unsafe { host_send_id(queue.host, sel(selector)) };
    wrap_command_buffer(receiver, host)
}

fn wrap_command_buffer(receiver: Id, host: HostId) -> Id {
    if host.is_null() {
        return std::ptr::null_mut();
    }
    let host = unsafe { host_retain(host) };
    objc::arc::retain(receiver);
    let guest = object::make(
        c"RosemaryNativeMTLCommandBuffer",
        NativeCommandBuffer {
            host,
            queue: receiver,
            scheduled_handlers: Vec::new(),
            completed_handlers: Vec::new(),
            progress: Arc::new(crate::completion::CallbackProgress::new()),
        },
    );
    objc::arc::autorelease(guest)
}
unsafe extern "C" fn buffer_device(receiver: Id, _sel: Sel) -> Id {
    unsafe { object::body::<NativeBuffer>(receiver) }.device
}
unsafe extern "C" fn buffer_length(receiver: Id, _sel: Sel) -> u64 {
    let _pool = HostPool::new();
    unsafe { host_send_u64(object::body::<NativeBuffer>(receiver).host, sel(c"length")) }
}
unsafe extern "C" fn buffer_storage_mode(receiver: Id, _sel: Sel) -> u64 {
    let _pool = HostPool::new();
    unsafe {
        host_send_u64(
            object::body::<NativeBuffer>(receiver).host,
            sel(c"storageMode"),
        )
    }
}
unsafe extern "C" fn buffer_contents(receiver: Id, _sel: Sel) -> *mut c_void {
    let _pool = HostPool::new();
    unsafe {
        host_send_ptr(
            object::body::<NativeBuffer>(receiver).host,
            sel(c"contents"),
        )
    }
}
unsafe extern "C" fn buffer_dealloc(receiver: Id, _sel: Sel) {
    let buffer = unsafe { object::body::<NativeBuffer>(receiver) };
    unsafe { host_release(buffer.host) };
    objc::arc::release(buffer.device);
    objc::arc::finalize(receiver);
}
unsafe extern "C" fn command_queue(receiver: Id, _sel: Sel) -> Id {
    unsafe { object::body::<NativeCommandBuffer>(receiver) }.queue
}
unsafe extern "C" fn command_device(receiver: Id, _sel: Sel) -> Id {
    let queue = unsafe { object::body::<NativeCommandBuffer>(receiver) }.queue;
    unsafe { object::body::<NativeQueue>(queue) }.device
}
unsafe extern "C" fn add_command_handler(receiver: Id, method: Sel, block: Id) {
    if block.is_null() {
        return;
    }
    let copied = objc::block::copy(block);
    if copied.is_null() {
        return;
    }
    let scheduled = unsafe { CStr::from_ptr(method) }.to_bytes() == b"addScheduledHandler:";
    let command = unsafe { object::body::<NativeCommandBuffer>(receiver) };
    if scheduled {
        command.scheduled_handlers.push(copied as usize);
    } else {
        command.completed_handlers.push(copied as usize);
    }
}

unsafe extern "C" fn command_commit(receiver: Id, _sel: Sel) {
    let _pool = HostPool::new();
    let command = unsafe { object::body::<NativeCommandBuffer>(receiver) };
    let host = command.host;
    for block in std::mem::take(&mut command.scheduled_handlers) {
        callback::register(host, receiver, block as Id, true);
    }
    for block in std::mem::take(&mut command.completed_handlers) {
        callback::register(host, receiver, block as Id, false);
    }
    unsafe { host_send_void(host, sel(c"commit")) };
}
unsafe extern "C" fn command_enqueue(receiver: Id, _sel: Sel) {
    let _pool = HostPool::new();
    let host = unsafe { object::body::<NativeCommandBuffer>(receiver) }.host;
    unsafe { host_send_void(host, sel(c"enqueue")) };
}
unsafe extern "C" fn command_wait_scheduled(receiver: Id, _sel: Sel) {
    let _pool = HostPool::new();
    let command = unsafe { object::body::<NativeCommandBuffer>(receiver) };
    unsafe { host_send_void(command.host, sel(c"waitUntilScheduled")) };
    command.progress.wait(true);
}
unsafe extern "C" fn command_wait(receiver: Id, _sel: Sel) {
    let _pool = HostPool::new();
    unsafe {
        host_send_void(
            object::body::<NativeCommandBuffer>(receiver).host,
            sel(c"waitUntilCompleted"),
        )
    };
    unsafe { object::body::<NativeCommandBuffer>(receiver) }
        .progress
        .wait(false);
}
unsafe extern "C" fn command_status(receiver: Id, _sel: Sel) -> u64 {
    let _pool = HostPool::new();
    unsafe {
        host_send_u64(
            object::body::<NativeCommandBuffer>(receiver).host,
            sel(c"status"),
        )
    }
}
unsafe extern "C" fn command_dealloc(receiver: Id, _sel: Sel) {
    let command = unsafe { object::body::<NativeCommandBuffer>(receiver) };
    for block in command
        .scheduled_handlers
        .drain(..)
        .chain(command.completed_handlers.drain(..))
    {
        objc::block::release(block as Id);
    }
    unsafe { host_release(command.host) };
    objc::arc::release(command.queue);
    unsafe { std::ptr::drop_in_place(command as *mut NativeCommandBuffer) };
    objc::arc::finalize(receiver);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn require_native_opt_in() -> bool {
        run_native_test_here()
    }

    #[test]
    fn host_metal_queue_and_shared_buffer_roundtrip() {
        if !require_native_opt_in() {
            return;
        }
        const MTL_RESOURCE_STORAGE_MODE_SHARED: u64 = 0;
        const MTL_COMMAND_BUFFER_STATUS_COMPLETED: u64 = 4;
        let device = *devices()
            .first()
            .expect("macOS must provide a Metal device") as Id;
        assert!(!default_device().is_null());
        assert!(!unsafe { device_name(device, std::ptr::null()) }.is_null());
        let buffer = unsafe {
            new_buffer(
                device,
                std::ptr::null(),
                32,
                MTL_RESOURCE_STORAGE_MODE_SHARED,
            )
        };
        assert!(!buffer.is_null());
        assert_eq!(unsafe { buffer_length(buffer, std::ptr::null()) }, 32);
        let contents = unsafe { buffer_contents(buffer, std::ptr::null()) } as *mut u32;
        assert!(!contents.is_null());
        unsafe { *contents = 0x1234_abcd };
        assert_eq!(unsafe { *contents }, 0x1234_abcd);
        let queue = unsafe { new_queue(device, std::ptr::null()) };
        assert!(!queue.is_null());
        let guest_pool = objc::arc::pool_push();
        let command = unsafe { new_command_buffer(queue, std::ptr::null()) };
        assert!(!command.is_null());
        unsafe {
            command_commit(command, std::ptr::null());
            command_wait(command, std::ptr::null());
        }
        assert_eq!(
            unsafe { command_status(command, std::ptr::null()) },
            MTL_COMMAND_BUFFER_STATUS_COMPLETED
        );
        objc::arc::pool_pop(guest_pool);
        objc::arc::release(queue);
        objc::arc::release(buffer);
    }

    // Exercise the built-in objc_msgSend trampoline, not the Rust method
    // implementations, so this catches missing registrations and ABI mismatches.
    #[test]
    fn builtin_objc_dispatches_to_host_metal() {
        if !require_native_opt_in() {
            return;
        }
        const MTL_RESOURCE_STORAGE_MODE_SHARED: u64 = 0;
        const MTL_COMMAND_BUFFER_STATUS_COMPLETED: u64 = 4;
        let device = if enabled() {
            unsafe { crate::MTLCreateSystemDefaultDevice() }
        } else {
            default_device()
        };
        assert!(!device.is_null());
        assert!(object::is_kind(device, c"RosemaryNativeMTLDevice"));

        let guest_id: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let guest_u64: unsafe extern "C" fn(Id, Sel) -> u64 =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let guest_ptr: unsafe extern "C" fn(Id, Sel) -> *mut c_void =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let guest_void: unsafe extern "C" fn(Id, Sel) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let guest_buffer: unsafe extern "C" fn(Id, Sel, u64, u64) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let guest_buffer_bytes: unsafe extern "C" fn(Id, Sel, *const u32, u64, u64) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };

        let pool = objc::arc::pool_push();
        let name = unsafe { guest_id(device, objc::sel::get("name")) };
        assert!(!name.is_null());
        assert!(object::is_kind(name, c"NSString"));

        let queue = unsafe { guest_id(device, objc::sel::get("newCommandQueue")) };
        assert!(!queue.is_null());
        assert!(object::is_kind(queue, c"RosemaryNativeMTLCommandQueue"));
        assert_eq!(unsafe { guest_id(queue, objc::sel::get("device")) }, device);

        let buffer = unsafe {
            guest_buffer(
                device,
                objc::sel::get("newBufferWithLength:options:"),
                64,
                MTL_RESOURCE_STORAGE_MODE_SHARED,
            )
        };
        assert!(!buffer.is_null());
        assert_eq!(unsafe { guest_u64(buffer, objc::sel::get("length")) }, 64);
        let contents = unsafe { guest_ptr(buffer, objc::sel::get("contents")) } as *mut u32;
        assert!(!contents.is_null());
        unsafe { *contents = 0xdec0_1234 };
        assert_eq!(unsafe { *contents }, 0xdec0_1234);

        let initial = [0x0102_0304_u32, 0x0506_0708_u32, 0x090a_0b0c_u32];
        let copied = unsafe {
            guest_buffer_bytes(
                device,
                objc::sel::get("newBufferWithBytes:length:options:"),
                initial.as_ptr(),
                std::mem::size_of_val(&initial) as u64,
                MTL_RESOURCE_STORAGE_MODE_SHARED,
            )
        };
        assert!(!copied.is_null());
        let mapped = unsafe { guest_ptr(copied, objc::sel::get("contents")) } as *const u32;
        assert!(!mapped.is_null());
        assert_eq!(
            unsafe { std::slice::from_raw_parts(mapped, initial.len()) },
            &initial
        );

        let command = unsafe { guest_id(queue, objc::sel::get("commandBuffer")) };
        assert!(!command.is_null());
        assert_eq!(
            unsafe { guest_id(command, objc::sel::get("device")) },
            device
        );
        assert_eq!(
            unsafe { guest_id(command, objc::sel::get("commandQueue")) },
            queue
        );
        unsafe {
            guest_void(command, objc::sel::get("commit"));
            guest_void(command, objc::sel::get("waitUntilCompleted"));
        }
        assert_eq!(
            unsafe { guest_u64(command, objc::sel::get("status")) },
            MTL_COMMAND_BUFFER_STATUS_COMPLETED
        );

        objc::arc::pool_pop(pool);
        objc::arc::release(copied);
        objc::arc::release(buffer);
        objc::arc::release(queue);
    }

    #[test]
    fn builtin_blit_encoder_copies_bytes_on_host_gpu() {
        if !require_native_opt_in() {
            return;
        }
        let device = default_device();
        assert!(!device.is_null());
        let pool = objc::arc::pool_push();
        let source_data = [0x63_u8; 256];
        let source = unsafe {
            new_buffer_with_bytes(
                device,
                std::ptr::null(),
                source_data.as_ptr(),
                source_data.len(),
                0,
            )
        };
        let target = unsafe { new_buffer(device, std::ptr::null(), source_data.len(), 0) };
        assert!(!source.is_null() && !target.is_null());
        let queue = unsafe { new_queue(device, std::ptr::null()) };
        let command = unsafe { new_command_buffer(queue, std::ptr::null()) };
        let guest_id: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let guest_blit_copy: unsafe extern "C" fn(Id, Sel, Id, u64, Id, u64, u64) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let guest_void: unsafe extern "C" fn(Id, Sel) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let blit = unsafe { guest_id(command, objc::sel::get("blitCommandEncoder")) };
        assert!(!blit.is_null());
        assert!(object::is_kind(
            blit,
            c"RosemaryNativeMTLBlitCommandEncoder"
        ));
        let source_ptr = unsafe { buffer_contents(source, std::ptr::null()) } as *const u8;
        let target_ptr = unsafe { buffer_contents(target, std::ptr::null()) } as *const u8;
        assert!(!source_ptr.is_null() && !target_ptr.is_null());
        unsafe {
            guest_blit_copy(
                blit,
                objc::sel::get("copyFromBuffer:sourceOffset:toBuffer:destinationOffset:size:"),
                source,
                64,
                target,
                16,
                80,
            );
            guest_void(blit, objc::sel::get("endEncoding"));
            guest_void(command, objc::sel::get("commit"));
            guest_void(command, objc::sel::get("waitUntilCompleted"));
        }
        assert_eq!(
            unsafe { std::slice::from_raw_parts(target_ptr.add(16), 80) },
            &source_data[64..144]
        );
        objc::arc::pool_pop(pool);
        objc::arc::release(queue);
        objc::arc::release(source);
        objc::arc::release(target);
    }

    #[test]
    fn builtin_texture_roundtrip_uses_native_metal() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        let device = default_device();
        let pool = objc::arc::pool_push();
        let descriptor = object::make(
            c"MTLTextureDescriptor",
            resource::TextureDescriptor {
                texture_type: MTL_TEXTURE_TYPE_2D,
                pixel_format: MTL_PIXEL_FORMAT_RGBA8_UNORM,
                width: 2,
                height: 2,
                depth: 1,
                mipmap_level_count: 1,
                sample_count: 1,
                array_length: 1,
                storage_mode: 0,
                usage: 3,
            },
        );
        let texture = unsafe { texture::new_texture(device, std::ptr::null(), descriptor) };
        assert!(!texture.is_null());
        assert!(object::is_kind(texture, c"RosemaryNativeMTLTexture"));
        let region = texture::Region {
            origin: [0, 0, 0],
            size: [2, 2, 1],
        };
        let pixels = [
            255_u8, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let mut output = [0_u8; 16];
        unsafe {
            texture::replace_region(
                texture,
                std::ptr::null(),
                region,
                0,
                pixels.as_ptr().cast(),
                8,
            );
            texture::get_bytes(
                texture,
                std::ptr::null(),
                output.as_mut_ptr().cast(),
                8,
                region,
                0,
            );
        }
        assert_eq!(output, pixels);
        let getter: unsafe extern "C" fn(Id, Sel) -> u64 =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        assert_eq!(unsafe { getter(texture, objc::sel::get("width")) }, 2);
        assert_eq!(unsafe { getter(texture, objc::sel::get("height")) }, 2);
        let allocated = unsafe { getter(texture, objc::sel::get("allocatedSize")) };
        assert!(allocated >= pixels.len() as u64);
        objc::arc::pool_pop(pool);
        objc::arc::release(texture);
        objc::arc::release(descriptor);
    }

    #[test]
    fn builtin_texture_layer_upload_and_readback() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        let device = default_device();
        let pool = objc::arc::pool_push();
        let descriptor = object::make(
            c"MTLTextureDescriptor",
            resource::TextureDescriptor {
                texture_type: 3, // MTLTextureType2DArray
                pixel_format: MTL_PIXEL_FORMAT_RGBA8_UNORM,
                width: 2,
                height: 2,
                depth: 1,
                mipmap_level_count: 1,
                sample_count: 1,
                array_length: 2,
                storage_mode: 0,
                usage: 3,
            },
        );
        let guest = unsafe { texture::new_texture(device, std::ptr::null(), descriptor) };
        assert!(!guest.is_null());
        let source = [
            11_u8, 22, 33, 255, 44, 55, 66, 255, 77, 88, 99, 255, 111, 122, 133, 255,
        ];
        let region = texture::Region {
            origin: [0, 0, 0],
            size: [2, 2, 1],
        };
        let set: unsafe extern "C" fn(Id, Sel, texture::Region, u64, u64, *const c_void, u64, u64) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let get: unsafe extern "C" fn(Id, Sel, *mut c_void, u64, u64, texture::Region, u64, u64) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let mut result = [0u8; 16];
        unsafe {
            set(
                guest,
                objc::sel::get(
                    "replaceRegion:mipmapLevel:slice:withBytes:bytesPerRow:bytesPerImage:",
                ),
                region,
                0,
                1,
                source.as_ptr().cast(),
                8,
                0, // A single slice does not need bytesPerImage.
            );
            get(
                guest,
                objc::sel::get("getBytes:bytesPerRow:bytesPerImage:fromRegion:mipmapLevel:slice:"),
                result.as_mut_ptr().cast(),
                8,
                0, // A single slice does not need bytesPerImage.
                region,
                0,
                1,
            );
        }
        assert_eq!(result, source);
        objc::arc::pool_pop(pool);
        objc::arc::release(guest);
        objc::arc::release(descriptor);
    }

    #[test]
    fn native_texture_rejects_impossible_guest_dimensions_before_apple_validation() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        let device = default_device();
        let pool = objc::arc::pool_push();
        let original = resource::TextureDescriptor {
            texture_type: MTL_TEXTURE_TYPE_2D,
            pixel_format: MTL_PIXEL_FORMAT_RGBA8_UNORM,
            width: 16,
            height: 16,
            depth: 1,
            mipmap_level_count: 1,
            sample_count: 1,
            array_length: 1,
            storage_mode: 0,
            usage: 3,
        };
        for (width, height, depth) in [
            (u32::MAX as u64, u32::MAX as u64, 1),
            (u64::MAX, 16, 1),
            (0, 16, 1),
            (16, 0, 1),
            (16, 16, 0),
        ] {
            let descriptor = object::make(
                c"MTLTextureDescriptor",
                resource::TextureDescriptor {
                    width,
                    height,
                    depth,
                    ..original
                },
            );
            let texture = unsafe { texture::new_texture(device, std::ptr::null(), descriptor) };
            assert!(
                texture.is_null(),
                "invalid dimensions {width}x{height}x{depth} reached Apple Metal"
            );
            objc::arc::release(descriptor);
        }
        let valid = object::make(c"MTLTextureDescriptor", original);
        let texture = unsafe { texture::new_texture(device, std::ptr::null(), valid) };
        assert!(
            !texture.is_null(),
            "the size guard rejected a valid Metal texture"
        );
        objc::arc::release(texture);
        objc::arc::release(valid);
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn builtin_block_compressed_mip_tail_copies_reach_host_gpu() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        let device = default_device();
        let pool = objc::arc::pool_push();
        let send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void: unsafe extern "C" fn(Id, Sel) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_copy: unsafe extern "C" fn(
            Id,
            Sel,
            Id,
            u64,
            u64,
            encoder::MtlOrigin,
            encoder::MtlSize,
            Id,
            u64,
            u64,
            encoder::MtlOrigin,
        ) = unsafe { std::mem::transmute(objc::msg::entry()) };

        // Both compressed mip-tail cases occurred in the DOORS live trace.
        // A copy must be allowed to cover complete 4x4 BC blocks even when
        // the smaller mip's logical dimensions are not block-aligned.
        for (format, block_bytes) in [(130, 8usize), (134, 16usize)] {
            for (
                from_width,
                from_height,
                from_level,
                to_width,
                to_height,
                to_level,
                copy_width,
                copy_height,
            ) in [(48, 24, 2, 96, 48, 3, 12, 8), (32, 32, 4, 64, 64, 5, 4, 4)]
            {
                let make_texture = |width: u64, height: u64| -> Id {
                    let levels = u64::from(64 - width.max(height).leading_zeros());
                    let descriptor = object::make(
                        c"MTLTextureDescriptor",
                        resource::TextureDescriptor {
                            texture_type: MTL_TEXTURE_TYPE_2D,
                            pixel_format: format,
                            width,
                            height,
                            depth: 1,
                            mipmap_level_count: levels,
                            sample_count: 1,
                            array_length: 1,
                            storage_mode: 0,
                            usage: 3,
                        },
                    );
                    assert!(!descriptor.is_null());
                    let tex = unsafe { texture::new_texture(device, std::ptr::null(), descriptor) };
                    objc::arc::release(descriptor);
                    assert!(!tex.is_null(), "host lacks BC texture format {format}");
                    tex
                };
                let source = make_texture(from_width, from_height);
                let target = make_texture(to_width, to_height);
                let row_bytes = (copy_width / 4 * block_bytes as u64) as usize;
                let bytes = row_bytes * (copy_height / 4) as usize;
                let data: Vec<u8> = (0..bytes)
                    .map(|i| (i as u8).wrapping_mul(17).wrapping_add(23))
                    .collect();
                let region = texture::Region {
                    origin: [0, 0, 0],
                    size: [copy_width, copy_height, 1],
                };
                unsafe {
                    texture::replace_region(
                        source,
                        std::ptr::null(),
                        region,
                        from_level,
                        data.as_ptr().cast(),
                        row_bytes as u64,
                    );
                }
                let queue = unsafe { send_id(device, objc::sel::get("newCommandQueue")) };
                let command = unsafe { send_id(queue, objc::sel::get("commandBuffer")) };
                let blit = unsafe { send_id(command, objc::sel::get("blitCommandEncoder")) };
                assert!(!blit.is_null());
                unsafe {
                    send_copy(
                        blit,
                        objc::sel::get(
                            "copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:",
                        ),
                        source,
                        0,
                        from_level,
                        encoder::MtlOrigin { x: 0, y: 0, z: 0 },
                        encoder::MtlSize {
                            width: copy_width,
                            height: copy_height,
                            depth: 1,
                        },
                        target,
                        0,
                        to_level,
                        encoder::MtlOrigin { x: 0, y: 0, z: 0 },
                    );
                    send_void(blit, objc::sel::get("endEncoding"));
                    send_void(command, objc::sel::get("commit"));
                    send_void(command, objc::sel::get("waitUntilCompleted"));
                }
                assert_eq!(
                    unsafe { command_status(command, std::ptr::null()) },
                    4,
                    "BC format {format} source level {from_level} to destination level {to_level}"
                );
                let mut result = vec![0_u8; bytes];
                unsafe {
                    texture::get_bytes(
                        target,
                        std::ptr::null(),
                        result.as_mut_ptr().cast(),
                        row_bytes as u64,
                        region,
                        to_level,
                    );
                }
                assert_eq!(
                    result, data,
                    "native BC format {format} mip {from_level}->{to_level} failed to copy the entire padded block"
                );
                for item in [target, source, queue] {
                    objc::arc::release(item);
                }
            }
        }
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn builtin_texture_to_texture_blit_and_mipmaps_reach_host_gpu() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        let device = default_device();
        let pool = objc::arc::pool_push();
        let desc = object::make(
            c"MTLTextureDescriptor",
            resource::TextureDescriptor {
                texture_type: MTL_TEXTURE_TYPE_2D,
                pixel_format: MTL_PIXEL_FORMAT_RGBA8_UNORM,
                width: 4,
                height: 4,
                depth: 1,
                mipmap_level_count: 3,
                sample_count: 1,
                array_length: 1,
                storage_mode: 0,
                usage: 3,
            },
        );
        let source = unsafe { texture::new_texture(device, std::ptr::null(), desc) };
        let target = unsafe { texture::new_texture(device, std::ptr::null(), desc) };
        assert!(!source.is_null() && !target.is_null());
        let pixels = [32u8, 64, 128, 255].repeat(16);
        unsafe {
            texture::replace_region(
                source,
                std::ptr::null(),
                texture::Region {
                    origin: [0, 0, 0],
                    size: [4, 4, 1],
                },
                0,
                pixels.as_ptr().cast(),
                16,
            );
        }
        let queue = unsafe { new_queue(device, std::ptr::null()) };
        let command = unsafe { new_command_buffer(queue, std::ptr::null()) };
        let send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_id_arg: unsafe extern "C" fn(Id, Sel, Id) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void: unsafe extern "C" fn(Id, Sel) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let copy: unsafe extern "C" fn(
            Id,
            Sel,
            Id,
            u64,
            u64,
            encoder::MtlOrigin,
            encoder::MtlSize,
            Id,
            u64,
            u64,
            encoder::MtlOrigin,
        ) = unsafe { std::mem::transmute(objc::msg::entry()) };
        let blit = unsafe { send_id(command, objc::sel::get("blitCommandEncoder")) };
        assert!(!blit.is_null());
        unsafe {
            send_id_arg(blit, objc::sel::get("generateMipmapsForTexture:"), source);
            copy(
                blit,
                objc::sel::get(
                    "copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:",
                ),
                source,
                0,
                1,
                encoder::MtlOrigin { x: 0, y: 0, z: 0 },
                encoder::MtlSize {
                    width: 2,
                    height: 2,
                    depth: 1,
                },
                target,
                0,
                1,
                encoder::MtlOrigin { x: 0, y: 0, z: 0 },
            );
            send_void(blit, objc::sel::get("endEncoding"));
            send_void(command, objc::sel::get("commit"));
            send_void(command, objc::sel::get("waitUntilCompleted"));
        }
        assert_eq!(unsafe { command_status(command, std::ptr::null()) }, 4);
        let mut output = [0u8; 16];
        unsafe {
            texture::get_bytes(
                target,
                std::ptr::null(),
                output.as_mut_ptr().cast(),
                8,
                texture::Region {
                    origin: [0, 0, 0],
                    size: [2, 2, 1],
                },
                1,
            )
        };
        assert_eq!(output.as_slice(), [32, 64, 128, 255].repeat(4).as_slice());
        objc::arc::pool_pop(pool);
        for object in [target, source, desc, queue] {
            objc::arc::release(object);
        }
    }

    #[test]
    fn native_compute_vertex_and_fragment_bindings_support_nil_unbind() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        let device = default_device();
        let pool = objc::arc::pool_push();
        let send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_id_arg: unsafe extern "C" fn(Id, Sel, Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_buffer: unsafe extern "C" fn(Id, Sel, Id, u64, u64) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void: unsafe extern "C" fn(Id, Sel) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let queue = unsafe { new_queue(device, std::ptr::null()) };
        let buffer = unsafe { new_buffer(device, std::ptr::null(), 128, 0) };
        assert!(!queue.is_null() && !buffer.is_null());

        // Compute encoder: bind then clear the identical argument index.
        let compute_command = unsafe { new_command_buffer(queue, std::ptr::null()) };
        let compute = unsafe { send_id(compute_command, objc::sel::get("computeCommandEncoder")) };
        assert!(!compute.is_null());
        unsafe {
            for guest_buffer in [buffer, std::ptr::null_mut()] {
                send_buffer(
                    compute,
                    objc::sel::get("setBuffer:offset:atIndex:"),
                    guest_buffer,
                    0,
                    3,
                );
            }
            send_void(compute, objc::sel::get("endEncoding"));
            send_void(compute_command, objc::sel::get("commit"));
            send_void(compute_command, objc::sel::get("waitUntilCompleted"));
        }
        assert_eq!(
            unsafe { command_status(compute_command, std::ptr::null()) },
            4
        );

        // Vertex and fragment slots on the same render encoder must be
        // independently clearable without invalidating a render pass.
        let descriptor = object::make(
            c"MTLTextureDescriptor",
            resource::TextureDescriptor {
                texture_type: MTL_TEXTURE_TYPE_2D,
                pixel_format: MTL_PIXEL_FORMAT_RGBA8_UNORM,
                width: 4,
                height: 4,
                depth: 1,
                mipmap_level_count: 1,
                sample_count: 1,
                array_length: 1,
                storage_mode: 0,
                usage: 4,
            },
        );
        let texture = unsafe { texture::new_texture(device, std::ptr::null(), descriptor) };
        assert!(!texture.is_null());
        let mut pass_body = encoder::RenderPassDescriptor::default();
        pass_body.colors[0].texture = objc::arc::retain(texture);
        pass_body.colors[0].load_action = 2;
        pass_body.colors[0].store_action = 1;
        let pass = object::make(c"MTLRenderPassDescriptor", pass_body);
        let render_command = unsafe { new_command_buffer(queue, std::ptr::null()) };
        let render = unsafe {
            send_id_arg(
                render_command,
                objc::sel::get("renderCommandEncoderWithDescriptor:"),
                pass,
            )
        };
        assert!(!render.is_null());
        unsafe {
            for method in [
                "setVertexBuffer:offset:atIndex:",
                "setFragmentBuffer:offset:atIndex:",
            ] {
                send_buffer(render, objc::sel::get(method), buffer, 0, 3);
                send_buffer(render, objc::sel::get(method), std::ptr::null_mut(), 0, 3);
            }
            send_void(render, objc::sel::get("endEncoding"));
            send_void(render_command, objc::sel::get("commit"));
            send_void(render_command, objc::sel::get("waitUntilCompleted"));
        }
        assert_eq!(
            unsafe { command_status(render_command, std::ptr::null()) },
            4
        );
        objc::arc::pool_pop(pool);
        for object in [pass, texture, descriptor, buffer, queue] {
            objc::arc::release(object);
        }
    }

    #[test]
    fn builtin_texture_to_buffer_blit_verifies_gpu_copy() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        let device = default_device();
        let pool = objc::arc::pool_push();
        let desc = object::make(
            c"MTLTextureDescriptor",
            resource::TextureDescriptor {
                texture_type: MTL_TEXTURE_TYPE_2D,
                pixel_format: MTL_PIXEL_FORMAT_RGBA8_UNORM,
                width: 2,
                height: 2,
                depth: 1,
                mipmap_level_count: 1,
                sample_count: 1,
                array_length: 1,
                storage_mode: 0,
                usage: 3,
            },
        );
        let texture = unsafe { texture::new_texture(device, std::ptr::null(), desc) };
        assert!(!texture.is_null());
        let pixels = [
            11_u8, 22, 33, 255, 44, 55, 66, 255, 77, 88, 99, 255, 111, 122, 133, 255,
        ];
        unsafe {
            texture::replace_region(
                texture,
                std::ptr::null(),
                texture::Region {
                    origin: [0, 0, 0],
                    size: [2, 2, 1],
                },
                0,
                pixels.as_ptr().cast(),
                8,
            );
        }
        let output = unsafe { new_buffer(device, std::ptr::null(), 512, 0) };
        let queue = unsafe { new_queue(device, std::ptr::null()) };
        let command = unsafe { new_command_buffer(queue, std::ptr::null()) };
        let send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void: unsafe extern "C" fn(Id, Sel) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_copy: unsafe extern "C" fn(
            Id,
            Sel,
            Id,
            u64,
            u64,
            encoder::MtlOrigin,
            encoder::MtlSize,
            Id,
            u64,
            u64,
            u64,
        ) = unsafe { std::mem::transmute(objc::msg::entry()) };
        let blit = unsafe { send_id(command, objc::sel::get("blitCommandEncoder")) };
        assert!(!blit.is_null());
        unsafe {
            send_copy(
                blit,
                objc::sel::get(
                    "copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toBuffer:destinationOffset:destinationBytesPerRow:destinationBytesPerImage:",
                ),
                texture,
                0,
                0,
                encoder::MtlOrigin { x: 0, y: 0, z: 0 },
                encoder::MtlSize {
                    width: 2,
                    height: 2,
                    depth: 1,
                },
                output,
                0,
                256,
                512,
            );
            send_void(blit, objc::sel::get("endEncoding"));
            send_void(command, objc::sel::get("commit"));
            send_void(command, objc::sel::get("waitUntilCompleted"));
        }
        assert_eq!(unsafe { command_status(command, std::ptr::null()) }, 4);
        let memory = unsafe { buffer_contents(output, std::ptr::null()) } as *const u8;
        assert!(!memory.is_null());
        assert_eq!(
            unsafe { std::slice::from_raw_parts(memory, 8) },
            &pixels[..8]
        );
        assert_eq!(
            unsafe { std::slice::from_raw_parts(memory.add(256), 8) },
            &pixels[8..]
        );
        // Metal ignores destinationBytesPerImage for a single 2D image.
        // Zero and a nonzero inter-image stride smaller than the copied data
        // are both valid for one 2D image. Check both rows and guard bytes.
        for image_stride in [0, 1] {
            let output_zero = unsafe { new_buffer(device, std::ptr::null(), 544, 0) };
            let zero_memory = unsafe { buffer_contents(output_zero, std::ptr::null()) } as *mut u8;
            assert!(!zero_memory.is_null());
            unsafe { std::ptr::write_bytes(zero_memory, 0xA5, 544) };
            let zero_command = unsafe { new_command_buffer(queue, std::ptr::null()) };
            let zero_blit = unsafe { send_id(zero_command, objc::sel::get("blitCommandEncoder")) };
            assert!(!zero_blit.is_null());
            unsafe {
                send_copy(
                    zero_blit,
                    objc::sel::get(
                        "copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toBuffer:destinationOffset:destinationBytesPerRow:destinationBytesPerImage:",
                    ),
                    texture,
                    0,
                    0,
                    encoder::MtlOrigin { x: 0, y: 0, z: 0 },
                    encoder::MtlSize {
                        width: 2,
                        height: 2,
                        depth: 1,
                    },
                    output_zero,
                    16,
                    256,
                    image_stride,
                );
                send_void(zero_blit, objc::sel::get("endEncoding"));
                send_void(zero_command, objc::sel::get("commit"));
                send_void(zero_command, objc::sel::get("waitUntilCompleted"));
            }
            assert_eq!(unsafe { command_status(zero_command, std::ptr::null()) }, 4);
            assert_eq!(
                unsafe { std::slice::from_raw_parts(zero_memory.add(16), 8) },
                &pixels[..8]
            );
            assert_eq!(
                unsafe { std::slice::from_raw_parts(zero_memory.add(272), 8) },
                &pixels[8..]
            );
            assert_eq!(
                unsafe { std::slice::from_raw_parts(zero_memory, 16) },
                &[0xA5; 16]
            );
            assert_eq!(unsafe { *zero_memory.add(543) }, 0xA5);
            objc::arc::release(output_zero);
        }
        objc::arc::pool_pop(pool);
        for object in [output, texture, desc, queue] {
            objc::arc::release(object);
        }
    }

    #[test]
    fn builtin_source_shader_dispatches_on_native_gpu() {
        if !require_native_opt_in() {
            return;
        }
        let device = default_device();
        assert!(!device.is_null());
        let pool = objc::arc::pool_push();
        let source = foundation::string::from_str(
            "#include <metal_stdlib>\nusing namespace metal;\n\
             kernel void fill_words(device uint* out [[buffer(0)]], uint id [[thread_position_in_grid]]) { out[id] = id * 3 + 1; }",
        );
        let function_name = foundation::string::from_str("fill_words");
        let send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_id_arg: unsafe extern "C" fn(Id, Sel, Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_library: unsafe extern "C" fn(Id, Sel, Id, Id, *mut Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_pipeline: unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void_id: unsafe extern "C" fn(Id, Sel, Id) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void_buffer: unsafe extern "C" fn(Id, Sel, Id, u64, u64) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void_sizes: unsafe extern "C" fn(Id, Sel, encoder::MtlSize, encoder::MtlSize) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void: unsafe extern "C" fn(Id, Sel) =
            unsafe { std::mem::transmute(objc::msg::entry()) };

        let mut error = std::ptr::null_mut();
        let library = unsafe {
            send_library(
                device,
                objc::sel::get("newLibraryWithSource:options:error:"),
                source,
                std::ptr::null_mut(),
                &mut error,
            )
        };
        assert!(
            !library.is_null(),
            "native MSL compilation failed: {error:p}"
        );
        assert!(error.is_null());
        let function = unsafe {
            send_id_arg(
                library,
                objc::sel::get("newFunctionWithName:"),
                function_name,
            )
        };
        assert!(!function.is_null());
        let pipeline = unsafe {
            send_pipeline(
                device,
                objc::sel::get("newComputePipelineStateWithFunction:error:"),
                function,
                &mut error,
            )
        };
        assert!(
            !pipeline.is_null(),
            "native compute pipeline creation failed: {error:p}"
        );
        assert!(error.is_null());

        const WORD_COUNT: usize = 16;
        let buffer = unsafe { new_buffer(device, std::ptr::null(), WORD_COUNT * 4, 0) };
        assert!(!buffer.is_null());
        let queue = unsafe { send_id(device, objc::sel::get("newCommandQueue")) };
        let command = unsafe { send_id(queue, objc::sel::get("commandBuffer")) };
        let compute = unsafe { send_id(command, objc::sel::get("computeCommandEncoder")) };
        assert!(!compute.is_null());
        unsafe {
            send_void_id(
                compute,
                objc::sel::get("setComputePipelineState:"),
                pipeline,
            );
            send_void_buffer(
                compute,
                objc::sel::get("setBuffer:offset:atIndex:"),
                buffer,
                0,
                0,
            );
            send_void_sizes(
                compute,
                objc::sel::get("dispatchThreadgroups:threadsPerThreadgroup:"),
                encoder::MtlSize {
                    width: 1,
                    height: 1,
                    depth: 1,
                },
                encoder::MtlSize {
                    width: WORD_COUNT as u64,
                    height: 1,
                    depth: 1,
                },
            );
            send_void(compute, objc::sel::get("endEncoding"));
            send_void(command, objc::sel::get("commit"));
            send_void(command, objc::sel::get("waitUntilCompleted"));
        }
        let output = unsafe { buffer_contents(buffer, std::ptr::null()) } as *const u32;
        assert!(!output.is_null());
        for index in 0..WORD_COUNT {
            assert_eq!(
                unsafe { *output.add(index) },
                index as u32 * 3 + 1,
                "word {index}"
            );
        }

        objc::arc::pool_pop(pool);
        objc::arc::release(buffer);
        objc::arc::release(queue);
        objc::arc::release(pipeline);
        objc::arc::release(function);
        objc::arc::release(library);
        objc::arc::release(function_name);
        objc::arc::release(source);
    }

    #[test]
    fn native_command_callbacks_run_guest_blocks_after_host_submission() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SCHEDULED: AtomicUsize = AtomicUsize::new(0);
        static COMPLETED: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn did_schedule(_block: Id, _command: Id) {
            SCHEDULED.fetch_add(1, Ordering::SeqCst);
        }
        unsafe extern "C" fn did_complete(_block: Id, _command: Id) {
            COMPLETED.fetch_add(1, Ordering::SeqCst);
        }
        #[repr(C)]
        struct GlobalBlock {
            isa: *const c_void,
            flags: i32,
            reserved: i32,
            invoke: unsafe extern "C" fn(Id, Id),
            descriptor: *const [u64; 2],
        }
        static DESCRIPTOR: [u64; 2] = [0, std::mem::size_of::<GlobalBlock>() as u64];
        let class = objc::class::lookup(c"__NSGlobalBlock__").expect("guest global block class");
        let isa = objc::class::ptr(class) as *const c_void;
        let scheduled_block = GlobalBlock {
            isa,
            flags: 1 << 28,
            reserved: 0,
            invoke: did_schedule,
            descriptor: &DESCRIPTOR,
        };
        let completed_block = GlobalBlock {
            isa,
            flags: 1 << 28,
            reserved: 0,
            invoke: did_complete,
            descriptor: &DESCRIPTOR,
        };
        SCHEDULED.store(0, Ordering::SeqCst);
        COMPLETED.store(0, Ordering::SeqCst);
        let guest_pool = objc::arc::pool_push();
        let device = default_device();
        let queue = unsafe { new_queue(device, std::ptr::null()) };
        let command = unsafe { new_command_buffer(queue, std::ptr::null()) };
        assert!(!command.is_null());
        let send_block: unsafe extern "C" fn(Id, Sel, Id) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        unsafe {
            send_block(
                command,
                objc::sel::get("addScheduledHandler:"),
                &scheduled_block as *const _ as Id,
            );
            send_block(
                command,
                objc::sel::get("addCompletedHandler:"),
                &completed_block as *const _ as Id,
            );
            command_commit(command, std::ptr::null());
            command_wait(command, std::ptr::null());
        }
        for _ in 0..200 {
            if SCHEDULED.load(Ordering::SeqCst) == 1 && COMPLETED.load(Ordering::SeqCst) == 1 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            SCHEDULED.load(Ordering::SeqCst),
            1,
            "native scheduled callback did not reach guest"
        );
        assert_eq!(
            COMPLETED.load(Ordering::SeqCst),
            1,
            "native completed callback did not reach guest"
        );
        objc::arc::pool_pop(guest_pool);
        objc::arc::release(queue);
    }

    #[test]
    fn wait_scheduled_and_completed_include_blocked_guest_handlers() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        use std::sync::mpsc;
        use std::sync::{Condvar, Mutex, OnceLock};
        use std::time::Duration;

        static GATE: OnceLock<(Mutex<(bool, bool)>, Condvar)> = OnceLock::new();
        unsafe extern "C" fn blocked_handler(_block: Id, _command: Id) {
            let (mutex, ready) = GATE.get().unwrap();
            let mut guard = mutex.lock().unwrap();
            guard.0 = true;
            ready.notify_all();
            while !guard.1 {
                guard = ready.wait(guard).unwrap();
            }
        }
        #[repr(C)]
        struct GlobalBlock {
            isa: *const c_void,
            flags: i32,
            reserved: i32,
            invoke: unsafe extern "C" fn(Id, Id),
            descriptor: *const [u64; 2],
        }
        static DESCRIPTOR: [u64; 2] = [0, std::mem::size_of::<GlobalBlock>() as u64];
        let class = objc::class::lookup(c"__NSGlobalBlock__").unwrap();
        let handler = GlobalBlock {
            isa: objc::class::ptr(class).cast(),
            flags: 1 << 28,
            reserved: 0,
            invoke: blocked_handler,
            descriptor: &DESCRIPTOR,
        };
        let (mutex, ready) = GATE.get_or_init(|| (Mutex::new((false, false)), Condvar::new()));
        let device = default_device();
        let pool = objc::arc::pool_push();
        let send_block: unsafe extern "C" fn(Id, Sel, Id) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        for scheduled in [true, false] {
            *mutex.lock().unwrap() = (false, false);
            let queue = unsafe { new_queue(device, std::ptr::null()) };
            let command = unsafe { new_command_buffer(queue, std::ptr::null()) };
            let selector = if scheduled {
                "addScheduledHandler:"
            } else {
                "addCompletedHandler:"
            };
            unsafe {
                send_block(
                    command,
                    objc::sel::get(selector),
                    (&raw const handler).cast_mut().cast(),
                );
                command_commit(command, std::ptr::null());
            }
            let command_address = command as usize;
            let (tx, rx) = mpsc::channel();
            let waiter = std::thread::spawn(move || {
                let _darwin = darwin::tls::DarwinThread::enter();
                if scheduled {
                    unsafe {
                        command_wait_scheduled(command_address as Id, std::ptr::null());
                    }
                } else {
                    unsafe {
                        command_wait(command_address as Id, std::ptr::null());
                    }
                }
                tx.send(()).unwrap();
            });
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let mut locked = mutex.lock().unwrap();
            while !locked.0 && std::time::Instant::now() < deadline {
                let (state, _) = ready
                    .wait_timeout(locked, Duration::from_millis(20))
                    .unwrap();
                locked = state;
            }
            let started = locked.0;
            drop(locked);
            // Once the handler has entered the guest worker it is blocked on
            // the gate. Host completion is already delivered, but wait must
            // not return before the guest callback finishes.
            let premature = rx.recv_timeout(Duration::from_millis(120)).is_ok();
            {
                let mut locked = mutex.lock().unwrap();
                locked.1 = true;
                ready.notify_all();
            }
            assert!(started, "Metal guest handler was not delivered");
            assert!(
                !premature,
                "waitUntil{} returned before guest handler finished",
                if scheduled { "Scheduled" } else { "Completed" }
            );
            assert!(
                rx.recv_timeout(Duration::from_secs(3)).is_ok(),
                "waiter did not return after guest handler released"
            );
            waiter.join().unwrap();
            objc::arc::release(queue);
        }
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn completion_handler_waiting_on_its_own_buffer_does_not_deadlock() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        use std::sync::atomic::{AtomicBool, Ordering};
        static CALLBACK_RETURNED: AtomicBool = AtomicBool::new(false);
        unsafe extern "C" fn nested_own_wait(_block: Id, command: Id) {
            unsafe { command_wait(command, std::ptr::null()) };
            CALLBACK_RETURNED.store(true, Ordering::SeqCst);
        }
        #[repr(C)]
        struct GlobalBlock {
            isa: *const c_void,
            flags: i32,
            reserved: i32,
            invoke: unsafe extern "C" fn(Id, Id),
            descriptor: *const [u64; 2],
        }
        static DESCRIPTOR: [u64; 2] = [0, std::mem::size_of::<GlobalBlock>() as u64];
        let cls = objc::class::lookup(c"__NSGlobalBlock__").unwrap();
        let block = GlobalBlock {
            isa: objc::class::ptr(cls).cast(),
            flags: 1 << 28,
            reserved: 0,
            invoke: nested_own_wait,
            descriptor: &DESCRIPTOR,
        };
        let pool = objc::arc::pool_push();
        let queue = unsafe { new_queue(default_device(), std::ptr::null()) };
        let command = unsafe { new_command_buffer(queue, std::ptr::null()) };
        CALLBACK_RETURNED.store(false, Ordering::SeqCst);
        let add: unsafe extern "C" fn(Id, Sel, Id) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        unsafe {
            add(
                command,
                objc::sel::get("addCompletedHandler:"),
                (&raw const block).cast_mut().cast(),
            );
            command_commit(command, std::ptr::null());
            command_wait(command, std::ptr::null());
        }
        assert!(
            CALLBACK_RETURNED.load(Ordering::SeqCst),
            "completion callback waiting for its own host command buffer deadlocked"
        );
        objc::arc::pool_pop(pool);
        objc::arc::release(queue);
    }

    #[test]
    fn completion_callback_can_wait_for_a_different_command_without_early_return() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::time::{Duration, Instant};
        static SECOND_COMMAND: AtomicUsize = AtomicUsize::new(0);
        static FIRST_ENTERED: AtomicBool = AtomicBool::new(false);
        static SECOND_COMMITTED: AtomicBool = AtomicBool::new(false);
        static SECOND_CALLBACK_DONE: AtomicBool = AtomicBool::new(false);
        static FIRST_SAW_SECOND_COMPLETE: AtomicBool = AtomicBool::new(false);
        unsafe extern "C" fn first_handler(_block: Id, _command: Id) {
            FIRST_ENTERED.store(true, Ordering::SeqCst);
            while !SECOND_COMMITTED.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            let second = SECOND_COMMAND.load(Ordering::SeqCst) as Id;
            unsafe { command_wait(second, std::ptr::null()) };
            FIRST_SAW_SECOND_COMPLETE.store(
                SECOND_CALLBACK_DONE.load(Ordering::SeqCst),
                Ordering::SeqCst,
            );
        }
        unsafe extern "C" fn second_handler(_block: Id, _command: Id) {
            SECOND_CALLBACK_DONE.store(true, Ordering::SeqCst);
        }
        #[repr(C)]
        struct GlobalBlock {
            isa: *const c_void,
            flags: i32,
            reserved: i32,
            invoke: unsafe extern "C" fn(Id, Id),
            descriptor: *const [u64; 2],
        }
        static DESC: [u64; 2] = [0, std::mem::size_of::<GlobalBlock>() as u64];
        let cls = objc::class::lookup(c"__NSGlobalBlock__").unwrap();
        let make = |invoke| GlobalBlock {
            isa: objc::class::ptr(cls).cast(),
            flags: 1 << 28,
            reserved: 0,
            invoke,
            descriptor: &DESC,
        };
        let first_block = make(first_handler);
        let second_block = make(second_handler);
        FIRST_ENTERED.store(false, Ordering::SeqCst);
        SECOND_COMMITTED.store(false, Ordering::SeqCst);
        SECOND_CALLBACK_DONE.store(false, Ordering::SeqCst);
        FIRST_SAW_SECOND_COMPLETE.store(false, Ordering::SeqCst);
        let pool = objc::arc::pool_push();
        let device = default_device();
        let queue = unsafe { new_queue(device, std::ptr::null()) };
        let first = unsafe { new_command_buffer(queue, std::ptr::null()) };
        let second = unsafe { new_command_buffer(queue, std::ptr::null()) };
        let add: unsafe extern "C" fn(Id, Sel, Id) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        SECOND_COMMAND.store(second as usize, Ordering::SeqCst);
        unsafe {
            add(
                first,
                objc::sel::get("addCompletedHandler:"),
                (&raw const first_block).cast_mut().cast(),
            );
            add(
                second,
                objc::sel::get("addCompletedHandler:"),
                (&raw const second_block).cast_mut().cast(),
            );
            command_commit(first, std::ptr::null());
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while !FIRST_ENTERED.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            FIRST_ENTERED.load(Ordering::SeqCst),
            "first handler did not start"
        );
        unsafe { command_commit(second, std::ptr::null()) };
        SECOND_COMMITTED.store(true, Ordering::SeqCst);
        unsafe { command_wait(first, std::ptr::null()) };
        assert!(SECOND_CALLBACK_DONE.load(Ordering::SeqCst));
        assert!(
            FIRST_SAW_SECOND_COMPLETE.load(Ordering::SeqCst),
            "a nested wait on another command returned before its guest completion callback"
        );
        objc::arc::pool_pop(pool);
        objc::arc::release(queue);
    }

    #[test]
    fn native_blit_rejects_buffers_owned_by_another_gpu() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        let all = devices();
        if all.len() < 2 {
            eprintln!("skipped: multi-GPU blit regression requires two Metal devices");
            return;
        }
        let pool = objc::arc::pool_push();
        let gpu_a = all[0] as Id;
        let gpu_b = all[1] as Id;
        let source = unsafe { new_buffer(gpu_b, std::ptr::null(), 64, 0) };
        let destination = unsafe { new_buffer(gpu_b, std::ptr::null(), 64, 0) };
        assert!(!source.is_null() && !destination.is_null());
        let src = unsafe { buffer_contents(source, std::ptr::null()) } as *mut u8;
        let dst = unsafe { buffer_contents(destination, std::ptr::null()) } as *mut u8;
        assert!(!src.is_null() && !dst.is_null());
        unsafe {
            std::ptr::write_bytes(src, 0xAB, 64);
            std::ptr::write_bytes(dst, 0x62, 64);
        }
        let queue = unsafe { new_queue(gpu_a, std::ptr::null()) };
        let command = unsafe { new_command_buffer(queue, std::ptr::null()) };
        let send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_blit: unsafe extern "C" fn(Id, Sel, Id, u64, Id, u64, u64) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void: unsafe extern "C" fn(Id, Sel) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let blit = unsafe { send_id(command, objc::sel::get("blitCommandEncoder")) };
        assert!(!blit.is_null());
        unsafe {
            send_blit(
                blit,
                objc::sel::get("copyFromBuffer:sourceOffset:toBuffer:destinationOffset:size:"),
                source,
                0,
                destination,
                0,
                64,
            );
            send_void(blit, objc::sel::get("endEncoding"));
            send_void(command, objc::sel::get("commit"));
            send_void(command, objc::sel::get("waitUntilCompleted"));
        }
        assert_eq!(
            unsafe { command_status(command, std::ptr::null()) },
            4,
            "a cross-device copy must be rejected before native Metal validation"
        );
        assert_eq!(
            unsafe { std::slice::from_raw_parts(dst, 64) },
            &[0x62; 64],
            "a rejected cross-GPU transfer changed destination memory"
        );
        objc::arc::pool_pop(pool);
        for item in [queue, source, destination] {
            objc::arc::release(item)
        }
    }

    #[test]
    fn native_queue_descriptor_enqueue_and_scheduled_wait_use_guest_selectors() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        let device = default_device();
        let pool = objc::arc::pool_push();
        let class = objc::class::lookup(c"MTLCommandBufferDescriptor").unwrap();
        let send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_with_id: unsafe extern "C" fn(Id, Sel, Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_bool: unsafe extern "C" fn(Id, Sel, bool) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_number: unsafe extern "C" fn(Id, Sel, u64) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void: unsafe extern "C" fn(Id, Sel) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let queue = unsafe { new_queue(device, std::ptr::null()) };
        for (retained, errors) in [(true, 0), (false, 0), (true, 1)] {
            let descriptor =
                unsafe { send_id(objc::class::ptr(class) as Id, objc::sel::get("alloc")) };
            assert!(!descriptor.is_null());
            let initialized = unsafe { send_id(descriptor, objc::sel::get("init")) };
            assert_eq!(initialized, descriptor);
            unsafe {
                send_bool(
                    descriptor,
                    objc::sel::get("setRetainedReferences:"),
                    retained,
                );
                send_number(descriptor, objc::sel::get("setErrorOptions:"), errors);
            }
            let command = unsafe {
                send_with_id(
                    queue,
                    objc::sel::get("commandBufferWithDescriptor:"),
                    descriptor,
                )
            };
            assert!(
                !command.is_null(),
                "descriptor retained={retained} errors={errors}"
            );
            assert!(object::is_kind(command, c"RosemaryNativeMTLCommandBuffer"));
            unsafe {
                send_void(command, objc::sel::get("enqueue"));
                send_void(command, objc::sel::get("commit"));
                send_void(command, objc::sel::get("waitUntilScheduled"));
                send_void(command, objc::sel::get("waitUntilCompleted"));
            }
            assert_eq!(unsafe { command_status(command, std::ptr::null()) }, 4);
            objc::arc::release(descriptor);
        }
        objc::arc::pool_pop(pool);
        objc::arc::release(queue);
    }

    #[test]
    fn native_depth_stencil_guest_descriptor_creates_apple_state() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        let device = default_device();
        let guest_pool = objc::arc::pool_push();
        let send_id_arg: unsafe extern "C" fn(Id, Sel, Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let state = resource::DepthStencilState {
            depth_compare: 1,
            depth_write: true,
            front: resource::StencilState {
                compare: 2,
                fail: 1,
                depth_fail: 2,
                pass: 3,
                read_mask: 0x0f,
                write_mask: 0xf0,
            },
            back: resource::StencilState {
                compare: 6,
                fail: 4,
                depth_fail: 5,
                pass: 6,
                read_mask: 0xff,
                write_mask: 0xaa,
            },
            stencil_enabled: true,
        };
        let descriptor = object::make(c"MTLDepthStencilDescriptor", state);
        assert!(!descriptor.is_null());
        let guest = unsafe {
            send_id_arg(
                device,
                objc::sel::get("newDepthStencilStateWithDescriptor:"),
                descriptor,
            )
        };
        assert!(object::is_kind(
            guest,
            c"RosemaryNativeMTLDepthStencilState"
        ));
        assert_eq!(unsafe { send_id(guest, objc::sel::get("device")) }, device);
        let host = unsafe { object::body::<depth::NativeDepthStencilState>(guest) }.host;
        assert!(!host.is_null());
        let host_device = unsafe { host_send_id(host, sel(c"device")) };
        assert_eq!(
            host_device,
            unsafe { object::body::<NativeDevice>(device) }.host
        );
        objc::arc::release(guest);
        objc::arc::release(descriptor);
        objc::arc::pool_pop(guest_pool);
    }

    #[test]
    fn builtin_unretained_command_buffer_submits_to_host() {
        if !require_native_opt_in() {
            return;
        }
        let device = default_device();
        let pool = objc::arc::pool_push();
        let send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void: unsafe extern "C" fn(Id, Sel) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let queue = unsafe { send_id(device, objc::sel::get("newCommandQueue")) };
        assert!(!queue.is_null());
        let command = unsafe {
            send_id(
                queue,
                objc::sel::get("commandBufferWithUnretainedReferences"),
            )
        };
        assert!(object::is_kind(command, c"RosemaryNativeMTLCommandBuffer"));
        unsafe {
            send_void(command, objc::sel::get("commit"));
            send_void(command, objc::sel::get("waitUntilCompleted"));
        }
        assert_eq!(unsafe { command_status(command, std::ptr::null()) }, 4);
        objc::arc::pool_pop(pool);
        objc::arc::release(queue);
    }

    #[test]
    fn native_device_capabilities_match_host_metal() {
        if !require_native_opt_in() {
            return;
        }
        let guest = default_device();
        assert!(!guest.is_null());
        let host = unsafe { object::body::<NativeDevice>(guest) }.host;
        let send_bool: unsafe extern "C" fn(Id, Sel, u64) -> bool =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_u64: unsafe extern "C" fn(Id, Sel) -> u64 =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let _pool = HostPool::new();
        for count in [1_u64, 2, 4, 8, 16] {
            assert_eq!(
                unsafe { send_bool(guest, objc::sel::get("supportsTextureSampleCount:"), count) },
                unsafe { host_send_bool_u64(host, sel(c"supportsTextureSampleCount:"), count) },
            );
        }
        let host_supports_depth = unsafe {
            host_send_bool_sel(
                host,
                sel(c"respondsToSelector:"),
                sel(c"isDepth24Stencil8PixelFormatSupported"),
            )
        };
        let send_bool_no_arg: unsafe extern "C" fn(Id, Sel) -> bool =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        assert_eq!(
            unsafe {
                send_bool_no_arg(
                    guest,
                    objc::sel::get("isDepth24Stencil8PixelFormatSupported"),
                )
            },
            if host_supports_depth {
                unsafe { host_send_bool(host, sel(c"isDepth24Stencil8PixelFormatSupported")) }
            } else {
                false
            },
        );
        assert_eq!(
            unsafe { send_u64(guest, objc::sel::get("argumentBuffersSupport")) },
            unsafe { host_send_u64(host, sel(c"argumentBuffersSupport")) },
        );
        if unsafe {
            host_send_bool_sel(
                host,
                sel(c"respondsToSelector:"),
                sel(c"supportsFeatureSet:"),
            )
        } {
            for feature in [0_u64, 10000, 10001, 10002] {
                assert_eq!(
                    unsafe { send_bool(guest, objc::sel::get("supportsFeatureSet:"), feature) },
                    unsafe { host_send_bool_u64(host, sel(c"supportsFeatureSet:"), feature) },
                );
            }
        }
    }

    #[test]
    fn builtin_compute_inline_bytes_reach_host_shader() {
        if !require_native_opt_in() {
            return;
        }
        let device = default_device();
        let pool = objc::arc::pool_push();
        let source = foundation::string::from_str(
            "#include <metal_stdlib>\nusing namespace metal;\n\
             kernel void add_inline(constant uint &input [[buffer(0)]],\n\
                                    device uint* output [[buffer(1)]]) { output[0] = input + 7; }",
        );
        let name = foundation::string::from_str("add_inline");
        let send_library: unsafe extern "C" fn(Id, Sel, Id, Id, *mut Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_id_arg: unsafe extern "C" fn(Id, Sel, Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_pipeline: unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_id_void: unsafe extern "C" fn(Id, Sel, Id) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_buffer: unsafe extern "C" fn(Id, Sel, Id, u64, u64) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_bytes: unsafe extern "C" fn(Id, Sel, *const c_void, u64, u64) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_dispatch: unsafe extern "C" fn(Id, Sel, encoder::MtlSize, encoder::MtlSize) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void: unsafe extern "C" fn(Id, Sel) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let mut error = std::ptr::null_mut();
        let library = unsafe {
            send_library(
                device,
                objc::sel::get("newLibraryWithSource:options:error:"),
                source,
                std::ptr::null_mut(),
                &mut error,
            )
        };
        assert!(!library.is_null(), "inline shader compilation: {error:p}");
        let function =
            unsafe { send_id_arg(library, objc::sel::get("newFunctionWithName:"), name) };
        assert!(!function.is_null());
        let pipeline = unsafe {
            send_pipeline(
                device,
                objc::sel::get("newComputePipelineStateWithFunction:error:"),
                function,
                &mut error,
            )
        };
        assert!(!pipeline.is_null(), "inline compute pipeline: {error:p}");
        let buffer = unsafe { new_buffer(device, std::ptr::null(), 4, 0) };
        assert!(!buffer.is_null());
        let queue = unsafe { send_id(device, objc::sel::get("newCommandQueue")) };
        let command = unsafe { send_id(queue, objc::sel::get("commandBuffer")) };
        let encoder = unsafe { send_id(command, objc::sel::get("computeCommandEncoder")) };
        let value = 35u32;
        unsafe {
            send_id_void(
                encoder,
                objc::sel::get("setComputePipelineState:"),
                pipeline,
            );
            send_bytes(
                encoder,
                objc::sel::get("setBytes:length:atIndex:"),
                (&raw const value).cast(),
                4,
                0,
            );
            send_buffer(
                encoder,
                objc::sel::get("setBuffer:offset:atIndex:"),
                buffer,
                0,
                1,
            );
            send_dispatch(
                encoder,
                objc::sel::get("dispatchThreadgroups:threadsPerThreadgroup:"),
                encoder::MtlSize {
                    width: 1,
                    height: 1,
                    depth: 1,
                },
                encoder::MtlSize {
                    width: 1,
                    height: 1,
                    depth: 1,
                },
            );
            send_void(encoder, objc::sel::get("endEncoding"));
            send_void(command, objc::sel::get("commit"));
            send_void(command, objc::sel::get("waitUntilCompleted"));
        }
        assert_eq!(unsafe { command_status(command, std::ptr::null()) }, 4);
        let output = unsafe { buffer_contents(buffer, std::ptr::null()) } as *const u32;
        assert!(!output.is_null());
        assert_eq!(unsafe { *output }, 42);
        objc::arc::pool_pop(pool);
        for obj in [queue, buffer, pipeline, function, library, name, source] {
            objc::arc::release(obj);
        }
    }

    #[test]
    fn builtin_source_compile_options_and_function_names() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        let device = default_device();
        let pool = objc::arc::pool_push();
        let opts = object::make(
            c"MTLCompileOptions",
            pipeline::CompileOptions {
                macros: vec![("WANT_SECOND".into(), "1".into())],
                math_mode: Some(pipeline::math_mode::SAFE),
                math_functions: None,
                preserve_invariance: Some(false),
                language_version: None,
            },
        );
        assert!(!opts.is_null());
        let source = foundation::string::from_str(
            "#include <metal_stdlib>\nusing namespace metal;\n\
             kernel void basic_kernel(device uint* output [[buffer(0)]]) { output[0] = 1; }\n\
             #if WANT_SECOND\n\
             kernel void second_kernel(device uint* output [[buffer(0)]]) { output[0] = 2; }\n\
             #endif",
        );
        let send_compile: unsafe extern "C" fn(Id, Sel, Id, Id, *mut Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_count: unsafe extern "C" fn(Id, Sel) -> usize =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_index: unsafe extern "C" fn(Id, Sel, usize) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let mut error = std::ptr::null_mut();
        let library = unsafe {
            send_compile(
                device,
                objc::sel::get("newLibraryWithSource:options:error:"),
                source,
                opts,
                &mut error,
            )
        };
        assert!(
            !library.is_null(),
            "native source compilation with guest options failed: {error:p}"
        );
        assert!(error.is_null());
        let names = unsafe { send_id(library, objc::sel::get("functionNames")) };
        assert!(!names.is_null());
        let count = unsafe { send_count(names, objc::sel::get("count")) };
        assert_eq!(count, 2, "expected both compiled Metal kernels");
        let mut found = Vec::new();
        for i in 0..count {
            let item = unsafe { send_index(names, objc::sel::get("objectAtIndex:"), i) };
            assert!(object::is_kind(item, c"NSString"));
            found.push(
                String::from_utf8_lossy(&unsafe { foundation::string::bytes(item) }).into_owned(),
            );
        }
        found.sort();
        assert_eq!(found, ["basic_kernel", "second_kernel"]);
        objc::arc::pool_pop(pool);
        for obj in [library, source, opts] {
            objc::arc::release(obj);
        }
    }

    #[test]
    fn builtin_compute_samples_guest_texture_and_sampler() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        let device = default_device();
        let pool = objc::arc::pool_push();
        let tex_desc = object::make(
            c"MTLTextureDescriptor",
            resource::TextureDescriptor {
                texture_type: MTL_TEXTURE_TYPE_2D,
                pixel_format: MTL_PIXEL_FORMAT_RGBA8_UNORM,
                width: 2,
                height: 2,
                depth: 1,
                mipmap_level_count: 1,
                sample_count: 1,
                array_length: 1,
                storage_mode: 0,
                usage: 1,
            },
        );
        let texture = unsafe { texture::new_texture(device, std::ptr::null(), tex_desc) };
        assert!(!texture.is_null());
        let colors = [
            255_u8, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        unsafe {
            texture::replace_region(
                texture,
                std::ptr::null(),
                texture::Region {
                    origin: [0, 0, 0],
                    size: [2, 2, 1],
                },
                0,
                colors.as_ptr().cast(),
                8,
            );
        }
        let samp_desc = object::make(
            c"MTLSamplerDescriptor",
            resource::SamplerDescriptor::default(),
        );
        let sampler = unsafe { sampler::new_sampler(device, std::ptr::null(), samp_desc) };
        assert!(!sampler.is_null());
        assert!(object::is_kind(sampler, c"RosemaryNativeMTLSamplerState"));

        let source = foundation::string::from_str(
            "#include <metal_stdlib>\nusing namespace metal;\n\
             kernel void fetch_tex(texture2d<float, access::sample> tex [[texture(0)]],\n\
                                   sampler sampling [[sampler(0)]],\n\
                                   device uint4* output [[buffer(0)]],\n\
                                   uint index [[thread_position_in_grid]]) {\n\
                 output[index] = uint4(round(tex.sample(sampling, float2(0.75, 0.25)) * 255.0));\n\
             }",
        );
        let name = foundation::string::from_str("fetch_tex");
        let send_library: unsafe extern "C" fn(Id, Sel, Id, Id, *mut Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_id_arg: unsafe extern "C" fn(Id, Sel, Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_pipeline: unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_buffer: unsafe extern "C" fn(Id, Sel, Id, u64, u64) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_resource: unsafe extern "C" fn(Id, Sel, Id, u64) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_id_void: unsafe extern "C" fn(Id, Sel, Id) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_dispatch: unsafe extern "C" fn(Id, Sel, encoder::MtlSize, encoder::MtlSize) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void: unsafe extern "C" fn(Id, Sel) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let mut error = std::ptr::null_mut();
        let library = unsafe {
            send_library(
                device,
                objc::sel::get("newLibraryWithSource:options:error:"),
                source,
                std::ptr::null_mut(),
                &mut error,
            )
        };
        assert!(
            !library.is_null(),
            "sampling shader compilation failed: {error:p}"
        );
        let function =
            unsafe { send_id_arg(library, objc::sel::get("newFunctionWithName:"), name) };
        assert!(!function.is_null());
        let pipeline = unsafe {
            send_pipeline(
                device,
                objc::sel::get("newComputePipelineStateWithFunction:error:"),
                function,
                &mut error,
            )
        };
        assert!(
            !pipeline.is_null(),
            "sampling shader pipeline failed: {error:p}"
        );

        let output = unsafe { new_buffer(device, std::ptr::null(), 16, 0) };
        assert!(!output.is_null());
        let queue = unsafe { send_id(device, objc::sel::get("newCommandQueue")) };
        let command = unsafe { send_id(queue, objc::sel::get("commandBuffer")) };
        let encoder = unsafe { send_id(command, objc::sel::get("computeCommandEncoder")) };
        assert!(!encoder.is_null());
        unsafe {
            send_id_void(
                encoder,
                objc::sel::get("setComputePipelineState:"),
                pipeline,
            );
            send_buffer(
                encoder,
                objc::sel::get("setBuffer:offset:atIndex:"),
                output,
                0,
                0,
            );
            send_resource(encoder, objc::sel::get("setTexture:atIndex:"), texture, 0);
            send_resource(
                encoder,
                objc::sel::get("setSamplerState:atIndex:"),
                sampler,
                0,
            );
            send_dispatch(
                encoder,
                objc::sel::get("dispatchThreadgroups:threadsPerThreadgroup:"),
                encoder::MtlSize {
                    width: 1,
                    height: 1,
                    depth: 1,
                },
                encoder::MtlSize {
                    width: 1,
                    height: 1,
                    depth: 1,
                },
            );
            send_void(encoder, objc::sel::get("endEncoding"));
            send_void(command, objc::sel::get("commit"));
            send_void(command, objc::sel::get("waitUntilCompleted"));
        }
        assert_eq!(unsafe { command_status(command, std::ptr::null()) }, 4);
        let result = unsafe { buffer_contents(output, std::ptr::null()) } as *const u32;
        assert!(!result.is_null());
        assert_eq!(
            unsafe { std::slice::from_raw_parts(result, 4) },
            &[0, 255, 0, 255]
        );
        objc::arc::pool_pop(pool);
        for object in [
            output, queue, pipeline, function, library, name, source, sampler, samp_desc, texture,
            tex_desc,
        ] {
            objc::arc::release(object);
        }
    }

    #[test]
    fn builtin_mrt_and_depth_render_pass_draws_to_two_color_targets() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        let device = default_device();
        let pool = objc::arc::pool_push();
        let source = foundation::string::from_str(
            "#include <metal_stdlib>\nusing namespace metal;\n\
             struct Vout { float4 position [[position]]; };\n\
             vertex Vout mrt_vertex(uint index [[vertex_id]]) {\n\
                float2 points[3] = {float2(-1,-1), float2(3,-1), float2(-1,3)};\n\
                Vout result; result.position = float4(points[index], 0, 1); return result;\n\
             }\n\
             struct Fout { float4 a [[color(0)]]; float4 b [[color(1)]]; };\n\
             fragment Fout mrt_fragment() {\n\
                Fout r; r.a = float4(0.6, 0.1, 0.2, 1); r.b = float4(0.2, 0.6, 0.8, 1); return r;\n\
             }",
        );
        let vertex_name = foundation::string::from_str("mrt_vertex");
        let fragment_name = foundation::string::from_str("mrt_fragment");
        let send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_id_arg: unsafe extern "C" fn(Id, Sel, Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_library: unsafe extern "C" fn(Id, Sel, Id, Id, *mut Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_pipeline: unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void_id: unsafe extern "C" fn(Id, Sel, Id) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void: unsafe extern "C" fn(Id, Sel) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let draw: unsafe extern "C" fn(Id, Sel, u64, u64, u64) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let mut error = std::ptr::null_mut();
        let library = unsafe {
            send_library(
                device,
                objc::sel::get("newLibraryWithSource:options:error:"),
                source,
                std::ptr::null_mut(),
                &mut error,
            )
        };
        assert!(
            !library.is_null(),
            "MRT shader compilation failed: {error:p}"
        );
        let vertex =
            unsafe { send_id_arg(library, objc::sel::get("newFunctionWithName:"), vertex_name) };
        let fragment = unsafe {
            send_id_arg(
                library,
                objc::sel::get("newFunctionWithName:"),
                fragment_name,
            )
        };
        assert!(!vertex.is_null() && !fragment.is_null());
        let mut colors = [pipeline::ColorAttachment::fresh(); pipeline::COLOR_ATTACHMENTS];
        colors[0].pixel_format = MTL_PIXEL_FORMAT_RGBA8_UNORM;
        colors[1].pixel_format = MTL_PIXEL_FORMAT_RGBA8_UNORM;
        let descriptor = object::make(
            c"MTLRenderPipelineDescriptor",
            pipeline::RenderPipelineDescriptor {
                vertex_buffers: std::ptr::null_mut(),
                fragment_buffers: std::ptr::null_mut(),
                vertex_function: objc::arc::retain(vertex),
                fragment_function: objc::arc::retain(fragment),
                vertex_descriptor: std::ptr::null_mut(),
                colors,
                depth_format: 252, // MTLPixelFormatDepth32Float
                stencil_format: 0,
                sample_count: 1,
                alpha_to_coverage: false,
                alpha_to_one: false,
                rasterization: true,
                input_topology: 3,
                color_objects: std::ptr::null_mut(),
            },
        );
        let pipeline = unsafe {
            send_pipeline(
                device,
                objc::sel::get("newRenderPipelineStateWithDescriptor:error:"),
                descriptor,
                &mut error,
            )
        };
        assert!(!pipeline.is_null(), "MRT/depth pipeline failed: {error:p}");
        const SIDE: usize = 16;
        let make_texture = |format: u64, storage: u64| {
            let desc = object::make(
                c"MTLTextureDescriptor",
                resource::TextureDescriptor {
                    texture_type: MTL_TEXTURE_TYPE_2D,
                    pixel_format: format,
                    width: SIDE as u64,
                    height: SIDE as u64,
                    depth: 1,
                    mipmap_level_count: 1,
                    sample_count: 1,
                    array_length: 1,
                    storage_mode: storage,
                    usage: 4,
                },
            );
            let tex = unsafe { texture::new_texture(device, std::ptr::null(), desc) };
            objc::arc::release(desc);
            assert!(!tex.is_null());
            tex
        };
        let output_a = make_texture(MTL_PIXEL_FORMAT_RGBA8_UNORM, 0);
        let output_b = make_texture(MTL_PIXEL_FORMAT_RGBA8_UNORM, 0);
        let depth_tex = make_texture(252, 2);
        let mut pass_body = encoder::RenderPassDescriptor::default();
        for (index, tex) in [output_a, output_b].into_iter().enumerate() {
            let attachment = &mut pass_body.colors[index];
            attachment.texture = objc::arc::retain(tex);
            attachment.load_action = 2;
            attachment.store_action = 1;
        }
        pass_body.depth.texture = objc::arc::retain(depth_tex);
        pass_body.depth.load_action = 2;
        pass_body.depth.store_action = 1;
        pass_body.depth.clear_depth = 1.0;
        let pass = object::make(c"MTLRenderPassDescriptor", pass_body);
        let queue = unsafe { send_id(device, objc::sel::get("newCommandQueue")) };
        let command = unsafe { send_id(queue, objc::sel::get("commandBuffer")) };
        let encoder = unsafe {
            send_id_arg(
                command,
                objc::sel::get("renderCommandEncoderWithDescriptor:"),
                pass,
            )
        };
        assert!(
            !encoder.is_null(),
            "host Metal failed MRT plus depth encoder creation"
        );
        let state = resource::DepthStencilState {
            depth_compare: 7,
            depth_write: true,
            ..resource::DepthStencilState::default()
        };
        let depth_descriptor = object::make(c"MTLDepthStencilDescriptor", state);
        let depth_state = unsafe {
            send_id_arg(
                device,
                objc::sel::get("newDepthStencilStateWithDescriptor:"),
                depth_descriptor,
            )
        };
        assert!(!depth_state.is_null());
        unsafe {
            send_void_id(encoder, objc::sel::get("setRenderPipelineState:"), pipeline);
            send_void_id(
                encoder,
                objc::sel::get("setDepthStencilState:"),
                depth_state,
            );
            draw(
                encoder,
                objc::sel::get("drawPrimitives:vertexStart:vertexCount:"),
                3,
                0,
                3,
            );
            send_void(encoder, objc::sel::get("endEncoding"));
            send_void(command, objc::sel::get("commit"));
            send_void(command, objc::sel::get("waitUntilCompleted"));
        }
        assert_eq!(unsafe { command_status(command, std::ptr::null()) }, 4);
        for (tex, expected) in [(output_a, [153, 26, 51]), (output_b, [51, 153, 204])] {
            let mut pixels = [0u8; SIDE * SIDE * 4];
            unsafe {
                texture::get_bytes(
                    tex,
                    std::ptr::null(),
                    pixels.as_mut_ptr().cast(),
                    (SIDE * 4) as u64,
                    texture::Region {
                        origin: [0, 0, 0],
                        size: [SIDE as u64, SIDE as u64, 1],
                    },
                    0,
                )
            };
            let middle = (SIDE / 2 * SIDE + SIDE / 2) * 4;
            for c in 0..3 {
                assert!(
                    (pixels[middle + c] as i32 - expected[c]).abs() <= 3,
                    "MRT target {:?} output {:?}",
                    expected,
                    &pixels[middle..middle + 4]
                );
            }
            assert_eq!(pixels[middle + 3], 255);
        }
        objc::arc::pool_pop(pool);
        for obj in [
            depth_state,
            depth_descriptor,
            pass,
            depth_tex,
            output_b,
            output_a,
            pipeline,
            descriptor,
            vertex,
            fragment,
            vertex_name,
            fragment_name,
            library,
            source,
            queue,
        ] {
            objc::arc::release(obj);
        }
    }

    #[test]
    fn builtin_vertex_layout_and_blend_pipeline_draws_native_gpu() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        let device = default_device();
        let pool = objc::arc::pool_push();
        let source = foundation::string::from_str(
            "#include <metal_stdlib>\nusing namespace metal;\n\
             struct Vin { float2 p [[attribute(0)]]; };\n\
             struct Vout { float4 p [[position]]; };\n\
             vertex Vout vertex_attrib(Vin in [[stage_in]]) {\n\
                 Vout out; out.p = float4(in.p, 0, 1); return out;\n\
             }\n\
             fragment float4 fragment_half_red() { return float4(1, 0, 0, 0.5); }",
        );
        let vertex_name = foundation::string::from_str("vertex_attrib");
        let fragment_name = foundation::string::from_str("fragment_half_red");
        let send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_id_arg: unsafe extern "C" fn(Id, Sel, Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_library: unsafe extern "C" fn(Id, Sel, Id, Id, *mut Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_pipeline: unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_buffer: unsafe extern "C" fn(Id, Sel, Id, u64, u64) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void_id: unsafe extern "C" fn(Id, Sel, Id) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_draw: unsafe extern "C" fn(Id, Sel, u64, u64, u64) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void: unsafe extern "C" fn(Id, Sel) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let mut error = std::ptr::null_mut();
        let library = unsafe {
            send_library(
                device,
                objc::sel::get("newLibraryWithSource:options:error:"),
                source,
                std::ptr::null_mut(),
                &mut error,
            )
        };
        assert!(
            !library.is_null(),
            "vertex attribute shader compilation failed: {error:p}"
        );
        let vertex =
            unsafe { send_id_arg(library, objc::sel::get("newFunctionWithName:"), vertex_name) };
        let fragment = unsafe {
            send_id_arg(
                library,
                objc::sel::get("newFunctionWithName:"),
                fragment_name,
            )
        };
        assert!(!vertex.is_null() && !fragment.is_null());
        let vertex_desc = resource::new_empty_vertex_descriptor();
        assert!(!vertex_desc.is_null());
        {
            let body = unsafe { object::body::<resource::VertexDescriptor>(vertex_desc) };
            body.attributes[0] = resource::VertexAttribute {
                format: 29,
                offset: 0,
                buffer_index: 0,
            }; // MTLVertexFormatFloat2
            body.layouts[0] = resource::VertexLayout {
                stride: 8,
                step_function: 1,
                step_rate: 1,
            };
        }
        let mut colors = [pipeline::ColorAttachment::fresh(); pipeline::COLOR_ATTACHMENTS];
        colors[0].pixel_format = MTL_PIXEL_FORMAT_RGBA8_UNORM;
        colors[0].blending = true;
        colors[0].source_rgb = 4; // MTLBlendFactorSourceAlpha
        colors[0].destination_rgb = 5; // OneMinusSourceAlpha
        let descriptor = object::make(
            c"MTLRenderPipelineDescriptor",
            pipeline::RenderPipelineDescriptor {
                vertex_buffers: std::ptr::null_mut(),
                fragment_buffers: std::ptr::null_mut(),
                vertex_function: objc::arc::retain(vertex),
                fragment_function: objc::arc::retain(fragment),
                vertex_descriptor: vertex_desc,
                colors,
                depth_format: 0,
                stencil_format: 0,
                sample_count: 1,
                alpha_to_coverage: false,
                alpha_to_one: false,
                rasterization: true,
                input_topology: 3, // Triangle
                color_objects: std::ptr::null_mut(),
            },
        );
        let pipeline = unsafe {
            send_pipeline(
                device,
                objc::sel::get("newRenderPipelineStateWithDescriptor:error:"),
                descriptor,
                &mut error,
            )
        };
        assert!(
            !pipeline.is_null(),
            "native vertex/blend pipeline failed: {error:p}"
        );
        const SIDE: usize = 16;
        let tex_desc = object::make(
            c"MTLTextureDescriptor",
            resource::TextureDescriptor {
                texture_type: MTL_TEXTURE_TYPE_2D,
                pixel_format: MTL_PIXEL_FORMAT_RGBA8_UNORM,
                width: SIDE as u64,
                height: SIDE as u64,
                depth: 1,
                mipmap_level_count: 1,
                sample_count: 1,
                array_length: 1,
                storage_mode: 0,
                usage: 4,
            },
        );
        let target = unsafe { texture::new_texture(device, std::ptr::null(), tex_desc) };
        assert!(!target.is_null());
        let mut pass_body = encoder::RenderPassDescriptor::default();
        pass_body.colors[0].texture = objc::arc::retain(target);
        pass_body.colors[0].load_action = 2;
        pass_body.colors[0].store_action = 1;
        pass_body.colors[0].clear_color = [0.0, 0.0, 0.0, 0.0];
        let pass = object::make(c"MTLRenderPassDescriptor", pass_body);
        let vertices = [-1.0f32, -1.0, 3.0, -1.0, -1.0, 3.0];
        let vertex_buffer = unsafe {
            new_buffer_with_bytes(
                device,
                std::ptr::null(),
                vertices.as_ptr().cast(),
                std::mem::size_of_val(&vertices),
                0,
            )
        };
        assert!(!vertex_buffer.is_null());
        let queue = unsafe { send_id(device, objc::sel::get("newCommandQueue")) };
        let command = unsafe { send_id(queue, objc::sel::get("commandBuffer")) };
        let encoder = unsafe {
            send_id_arg(
                command,
                objc::sel::get("renderCommandEncoderWithDescriptor:"),
                pass,
            )
        };
        assert!(!encoder.is_null());
        unsafe {
            send_void_id(encoder, objc::sel::get("setRenderPipelineState:"), pipeline);
            send_buffer(
                encoder,
                objc::sel::get("setVertexBuffer:offset:atIndex:"),
                vertex_buffer,
                0,
                0,
            );
            send_draw(
                encoder,
                objc::sel::get("drawPrimitives:vertexStart:vertexCount:"),
                3,
                0,
                3,
            );
            send_void(encoder, objc::sel::get("endEncoding"));
            send_void(command, objc::sel::get("commit"));
            send_void(command, objc::sel::get("waitUntilCompleted"));
        }
        assert_eq!(unsafe { command_status(command, std::ptr::null()) }, 4);
        let mut pixels = [0u8; SIDE * SIDE * 4];
        unsafe {
            texture::get_bytes(
                target,
                std::ptr::null(),
                pixels.as_mut_ptr().cast(),
                (SIDE * 4) as u64,
                texture::Region {
                    origin: [0, 0, 0],
                    size: [SIDE as u64, SIDE as u64, 1],
                },
                0,
            )
        };
        let center = (SIDE / 2 * SIDE + SIDE / 2) * 4;
        assert!(
            (110..145).contains(&pixels[center]),
            "expected source-alpha blend, got {:?}",
            &pixels[center..center + 4]
        );
        objc::arc::pool_pop(pool);
        for object in [
            vertex_buffer,
            pass,
            target,
            tex_desc,
            pipeline,
            descriptor,
            vertex,
            fragment,
            vertex_name,
            fragment_name,
            library,
            source,
            queue,
        ] {
            objc::arc::release(object);
        }
    }

    const MTL_TEXTURE_USAGE_SHADER_READ: u64 = 1;
    const MTL_TEXTURE_USAGE_RENDER_TARGET: u64 = 4;
    const MTL_STORE_ACTION_STORE: u64 = 1;
    const MTL_PRIMITIVE_TYPE_TRIANGLE: u64 = 3;
    const MTL_COMMAND_BUFFER_STATUS_COMPLETED: u64 = 4;

    /// A 16x16 RGBA8 render target cleared to opaque black each pass, a
    /// vertex function whose one triangle covers it, and three indices.
    struct OffscreenTarget {
        device: Id,
        queue: Id,
        library: Id,
        vertex: Id,
        target: Id,
        pass: Id,
        indices: Id,
    }

    impl OffscreenTarget {
        const SIDE: usize = 16;
        const SHADERS: &str = "#include <metal_stdlib>\nusing namespace metal;\n\
             struct TriangleVertex { float4 position [[position]]; };\n\
             vertex TriangleVertex triangle_vertex(uint i [[vertex_id]]) {\n\
               float2 p[3] = {float2(-1,-1), float2(3,-1), float2(-1,3)};\n\
               TriangleVertex v; v.position = float4(p[i], 0, 1); return v;\n\
             }\n\
             fragment float4 triangle_fragment() { return float4(0.9, 0.15, 0.25, 1); }\n\
             fragment float4 sample_fragment(texture2d<float, access::sample> image [[texture(0)]],\n\
                                             sampler sampling [[sampler(0)]]) {\n\
                 return image.sample(sampling, float2(0.75, 0.25));\n\
             }";

        fn new() -> Self {
            crate::bootstrap();
            let device = default_device();
            let source = foundation::string::from_str(Self::SHADERS);
            let mut error = std::ptr::null_mut();
            let library = unsafe {
                compute::new_library_with_source(
                    device,
                    std::ptr::null(),
                    source,
                    std::ptr::null_mut(),
                    &mut error,
                )
            };
            objc::arc::release(source);
            assert!(
                !library.is_null(),
                "native shader library failed: {error:p}"
            );
            let vertex = Self::function(library, "triangle_vertex");
            let descriptor = object::make(
                c"MTLTextureDescriptor",
                resource::TextureDescriptor {
                    texture_type: MTL_TEXTURE_TYPE_2D,
                    pixel_format: MTL_PIXEL_FORMAT_RGBA8_UNORM,
                    width: Self::SIDE as u64,
                    height: Self::SIDE as u64,
                    depth: 1,
                    mipmap_level_count: 1,
                    sample_count: 1,
                    array_length: 1,
                    storage_mode: 0,
                    usage: MTL_TEXTURE_USAGE_RENDER_TARGET,
                },
            );
            let target = unsafe { texture::new_texture(device, std::ptr::null(), descriptor) };
            objc::arc::release(descriptor);
            assert!(!target.is_null());
            let mut pass = encoder::RenderPassDescriptor::default();
            pass.colors[0].texture = objc::arc::retain(target);
            pass.colors[0].load_action = MTL_LOAD_ACTION_CLEAR;
            pass.colors[0].store_action = MTL_STORE_ACTION_STORE;
            let indices = [0u16, 1, 2];
            let indices = unsafe {
                new_buffer_with_bytes(
                    device,
                    std::ptr::null(),
                    indices.as_ptr().cast(),
                    std::mem::size_of_val(&indices),
                    0,
                )
            };
            assert!(!indices.is_null());
            Self {
                device,
                queue: unsafe { new_queue(device, std::ptr::null()) },
                library,
                vertex,
                target,
                pass: object::make(c"MTLRenderPassDescriptor", pass),
                indices,
            }
        }

        fn function(library: Id, name: &str) -> Id {
            let name = foundation::string::from_str(name);
            let new_function: unsafe extern "C" fn(Id, Sel, Id) -> Id =
                unsafe { std::mem::transmute(objc::msg::entry()) };
            let function =
                unsafe { new_function(library, objc::sel::get("newFunctionWithName:"), name) };
            objc::arc::release(name);
            assert!(!function.is_null());
            function
        }

        /// A pipeline drawing this target's triangle with `fragment`.
        fn pipeline(&self, fragment: &str) -> Id {
            let fragment = Self::function(self.library, fragment);
            let mut colors = [pipeline::ColorAttachment::fresh(); pipeline::COLOR_ATTACHMENTS];
            colors[0].pixel_format = MTL_PIXEL_FORMAT_RGBA8_UNORM;
            let descriptor = object::make(
                c"MTLRenderPipelineDescriptor",
                pipeline::RenderPipelineDescriptor {
                    vertex_buffers: std::ptr::null_mut(),
                    fragment_buffers: std::ptr::null_mut(),
                    vertex_function: objc::arc::retain(self.vertex),
                    fragment_function: fragment,
                    vertex_descriptor: std::ptr::null_mut(),
                    colors,
                    depth_format: 0,
                    stencil_format: 0,
                    sample_count: 1,
                    alpha_to_coverage: false,
                    alpha_to_one: false,
                    rasterization: true,
                    input_topology: 0,
                    color_objects: std::ptr::null_mut(),
                },
            );
            let mut error = std::ptr::null_mut();
            let pipeline = unsafe {
                render::new_render_pipeline(self.device, std::ptr::null(), descriptor, &mut error)
            };
            objc::arc::release(descriptor);
            assert!(
                !pipeline.is_null(),
                "native render pipeline failed: {error:p}"
            );
            pipeline
        }

        /// Run one pass: `encode` gets the render encoder with `pipeline` set.
        fn render(&self, pipeline: Id, encode: impl FnOnce(Id)) {
            let send_id: unsafe extern "C" fn(Id, Sel) -> Id =
                unsafe { std::mem::transmute(objc::msg::entry()) };
            let send_id_arg: unsafe extern "C" fn(Id, Sel, Id) -> Id =
                unsafe { std::mem::transmute(objc::msg::entry()) };
            let send_void: unsafe extern "C" fn(Id, Sel) =
                unsafe { std::mem::transmute(objc::msg::entry()) };
            let pool = objc::arc::pool_push();
            let command = unsafe { send_id(self.queue, objc::sel::get("commandBuffer")) };
            let render = unsafe {
                send_id_arg(
                    command,
                    objc::sel::get("renderCommandEncoderWithDescriptor:"),
                    self.pass,
                )
            };
            assert!(object::is_kind(
                render,
                c"RosemaryNativeMTLRenderCommandEncoder"
            ));
            unsafe {
                send_id_arg(render, objc::sel::get("setRenderPipelineState:"), pipeline);
            }
            encode(render);
            unsafe {
                send_void(render, objc::sel::get("endEncoding"));
                send_void(command, objc::sel::get("commit"));
                send_void(command, objc::sel::get("waitUntilCompleted"));
            }
            assert_eq!(
                unsafe { command_status(command, std::ptr::null()) },
                MTL_COMMAND_BUFFER_STATUS_COMPLETED
            );
            objc::arc::pool_pop(pool);
        }

        fn draw_indexed(&self, render: Id) {
            let draw: unsafe extern "C" fn(Id, Sel, u64, u64, u64, Id, u64, u64) =
                unsafe { std::mem::transmute(objc::msg::entry()) };
            unsafe {
                draw(
                    render,
                    objc::sel::get(
                        "drawIndexedPrimitives:indexCount:indexType:indexBuffer:indexBufferOffset:instanceCount:",
                    ),
                    MTL_PRIMITIVE_TYPE_TRIANGLE,
                    3,
                    MTL_INDEX_TYPE_UINT16,
                    self.indices,
                    0,
                    1,
                )
            };
        }

        fn pixel(&self, x: usize, y: usize) -> [u8; 4] {
            let mut pixels = [0_u8; Self::SIDE * Self::SIDE * 4];
            let region = texture::Region {
                origin: [0, 0, 0],
                size: [Self::SIDE as u64, Self::SIDE as u64, 1],
            };
            unsafe {
                texture::get_bytes(
                    self.target,
                    std::ptr::null(),
                    pixels.as_mut_ptr().cast(),
                    (Self::SIDE * 4) as u64,
                    region,
                    0,
                );
            }
            let at = (y * Self::SIDE + x) * 4;
            pixels[at..at + 4].try_into().unwrap()
        }

        fn center(&self) -> [u8; 4] {
            self.pixel(Self::SIDE / 2, Self::SIDE / 2)
        }
    }

    impl Drop for OffscreenTarget {
        fn drop(&mut self) {
            for object in [
                self.indices,
                self.pass,
                self.target,
                self.vertex,
                self.library,
                self.queue,
            ] {
                objc::arc::release(object);
            }
        }
    }

    fn assert_triangle_color(pixel: [u8; 4]) {
        assert!(pixel[0] > 200, "red {pixel:?}");
        assert!((20..70).contains(&pixel[1]), "green {pixel:?}");
        assert!((35..95).contains(&pixel[2]), "blue {pixel:?}");
        assert_eq!(pixel[3], 255);
    }

    #[test]
    fn empty_scissor_discards_fragments_and_a_later_scissor_still_clips() {
        if !require_native_opt_in() {
            return;
        }
        let target = OffscreenTarget::new();
        let pipeline = target.pipeline("triangle_fragment");
        let send_scissor: unsafe extern "C" fn(Id, Sel, encoder::ScissorRect) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        target.render(pipeline, |render| {
            // Zero-area scissors are valid and must discard every fragment.
            for (width, height) in [(8, 0), (0, 8)] {
                let empty = encoder::ScissorRect {
                    x: 5,
                    y: 6,
                    width,
                    height,
                };
                unsafe { send_scissor(render, objc::sel::get("setScissorRect:"), empty) };
                target.draw_indexed(render);
            }
            let lower_right = encoder::ScissorRect {
                x: 8,
                y: 8,
                width: 8,
                height: 8,
            };
            unsafe { send_scissor(render, objc::sel::get("setScissorRect:"), lower_right) };
            target.draw_indexed(render);
        });
        assert_triangle_color(target.center());
        assert_eq!(
            target.pixel(0, 0),
            [0, 0, 0, 255],
            "empty scissors must not render outside the later clipped region"
        );
        objc::arc::release(pipeline);
    }

    #[test]
    fn indexed_draw_without_instance_count_reaches_the_gpu() {
        if !require_native_opt_in() {
            return;
        }
        let target = OffscreenTarget::new();
        let pipeline = target.pipeline("triangle_fragment");
        let draw: unsafe extern "C" fn(Id, Sel, u64, u64, u64, Id, u64) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        target.render(pipeline, |render| unsafe {
            draw(
                render,
                objc::sel::get(
                    "drawIndexedPrimitives:indexCount:indexType:indexBuffer:indexBufferOffset:",
                ),
                MTL_PRIMITIVE_TYPE_TRIANGLE,
                3,
                MTL_INDEX_TYPE_UINT16,
                target.indices,
                0,
            )
        });
        assert_triangle_color(target.center());
        objc::arc::release(pipeline);
    }

    #[test]
    fn fragment_texture_and_sampler_bindings_reach_the_gpu() {
        if !require_native_opt_in() {
            return;
        }
        let target = OffscreenTarget::new();
        let pipeline = target.pipeline("sample_fragment");
        let descriptor = object::make(
            c"MTLTextureDescriptor",
            resource::TextureDescriptor {
                texture_type: MTL_TEXTURE_TYPE_2D,
                pixel_format: MTL_PIXEL_FORMAT_RGBA8_UNORM,
                width: 2,
                height: 2,
                depth: 1,
                mipmap_level_count: 1,
                sample_count: 1,
                array_length: 1,
                storage_mode: 0,
                usage: MTL_TEXTURE_USAGE_SHADER_READ,
            },
        );
        let image = unsafe { texture::new_texture(target.device, std::ptr::null(), descriptor) };
        assert!(!image.is_null());
        // Red, green / blue, white: the shader samples the green texel.
        let texels = [
            255_u8, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        unsafe {
            texture::replace_region(
                image,
                std::ptr::null(),
                texture::Region {
                    origin: [0, 0, 0],
                    size: [2, 2, 1],
                },
                0,
                texels.as_ptr().cast(),
                8,
            );
        }
        let sampler_descriptor = object::make(
            c"MTLSamplerDescriptor",
            resource::SamplerDescriptor::default(),
        );
        let sampler =
            unsafe { sampler::new_sampler(target.device, std::ptr::null(), sampler_descriptor) };
        assert!(!sampler.is_null());
        let bind: unsafe extern "C" fn(Id, Sel, Id, u64) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let draw_base: unsafe extern "C" fn(Id, Sel, u64, u64, u64, Id, u64, u64, i64, u64) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        target.render(pipeline, |render| unsafe {
            bind(render, objc::sel::get("setFragmentTexture:atIndex:"), image, 0);
            bind(
                render,
                objc::sel::get("setFragmentSamplerState:atIndex:"),
                sampler,
                0,
            );
            draw_base(
                render,
                objc::sel::get(
                    "drawIndexedPrimitives:indexCount:indexType:indexBuffer:indexBufferOffset:instanceCount:baseVertex:baseInstance:",
                ),
                MTL_PRIMITIVE_TYPE_TRIANGLE,
                3,
                MTL_INDEX_TYPE_UINT16,
                target.indices,
                0,
                1,
                0,
                0,
            );
        });
        assert_eq!(
            target.center(),
            [0, 255, 0, 255],
            "native fragment texture and sampler binding did not reach the GPU",
        );
        for object in [sampler, sampler_descriptor, image, descriptor, pipeline] {
            objc::arc::release(object);
        }
    }

    /// A guest global block whose invoke is `void (^)(id<MTLCommandBuffer>)`.
    #[repr(C)]
    struct HandlerBlock {
        isa: *const c_void,
        flags: i32,
        reserved: i32,
        invoke: unsafe extern "C" fn(Id, Id),
        descriptor: *const [u64; 2],
    }

    fn handler_block(invoke: unsafe extern "C" fn(Id, Id)) -> HandlerBlock {
        const BLOCK_IS_GLOBAL: i32 = 1 << 28;
        static DESCRIPTOR: [u64; 2] = [0, std::mem::size_of::<HandlerBlock>() as u64];
        let class = objc::class::lookup(c"__NSGlobalBlock__").expect("guest global block class");
        HandlerBlock {
            isa: objc::class::ptr(class).cast(),
            flags: BLOCK_IS_GLOBAL,
            reserved: 0,
            invoke,
            descriptor: &DESCRIPTOR,
        }
    }

    #[test]
    fn native_objects_answer_label_and_debug_group_selectors() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        assert!(!default_device().is_null());
        for name in LABELED_CLASSES {
            let class = objc::class::lookup(name).expect("native class registered");
            for selector in ["label", "setLabel:"] {
                assert!(
                    class.method(objc::sel::get(selector)).is_some(),
                    "{name:?} lacks -{selector}"
                );
            }
        }
        let pool = objc::arc::pool_push();
        let send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_id_arg: unsafe extern "C" fn(Id, Sel, Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void: unsafe extern "C" fn(Id, Sel) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let label = foundation::string::from_str("labelled");
        let device = default_device();
        let queue = unsafe { new_queue(device, std::ptr::null()) };
        let command = unsafe { send_id(queue, objc::sel::get("commandBuffer")) };
        for object in [device, queue, command] {
            unsafe { send_id_arg(object, objc::sel::get("setLabel:"), label) };
        }
        unsafe {
            send_id_arg(command, objc::sel::get("pushDebugGroup:"), label);
            send_void(command, objc::sel::get("popDebugGroup"));
        }
        for factory in ["blitCommandEncoder", "computeCommandEncoder"] {
            let encoder = unsafe { send_id(command, objc::sel::get(factory)) };
            assert!(!encoder.is_null());
            unsafe {
                send_id_arg(encoder, objc::sel::get("setLabel:"), label);
                send_id_arg(encoder, objc::sel::get("pushDebugGroup:"), label);
                send_id_arg(encoder, objc::sel::get("insertDebugSignpost:"), label);
                send_void(encoder, objc::sel::get("popDebugGroup"));
                send_void(encoder, objc::sel::get("endEncoding"));
            }
        }
        objc::arc::pool_pop(pool);
        objc::arc::release(label);
        objc::arc::release(queue);
    }

    #[test]
    fn released_create_rule_device_stays_cached_and_usable() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        // Create-rule callers own what they get and release it.
        let first = unsafe { crate::MTLCreateSystemDefaultDevice() };
        assert!(!first.is_null());
        objc::arc::release(first);
        objc::arc::release(first);
        let second = unsafe { crate::MTLCreateSystemDefaultDevice() };
        assert_eq!(first, second);
        assert!(!unsafe { device_name(second, std::ptr::null()) }.is_null());
        let queue = unsafe { new_queue(second, std::ptr::null()) };
        assert!(!queue.is_null());
        objc::arc::release(queue);
    }

    #[test]
    fn sampler_rejects_an_address_mode_past_clamp_to_border_color() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        let device = default_device();
        for (mode, accepted) in [
            (MTL_SAMPLER_ADDRESS_MODE_CLAMP_TO_BORDER_COLOR, true),
            (MTL_SAMPLER_ADDRESS_MODE_CLAMP_TO_BORDER_COLOR + 1, false),
        ] {
            let values = resource::SamplerDescriptor {
                address: [mode; 3],
                ..Default::default()
            };
            let descriptor = object::make(c"MTLSamplerDescriptor", values);
            let state = unsafe { sampler::new_sampler(device, std::ptr::null(), descriptor) };
            assert_eq!(!state.is_null(), accepted, "address mode {mode}");
            objc::arc::release(state);
            objc::arc::release(descriptor);
        }
    }

    #[test]
    fn buffer_texture_blits_use_metal_linear_layout_for_any_format_and_mip() {
        if !require_native_opt_in() {
            return;
        }
        const MTL_PIXEL_FORMAT_R32_FLOAT: u64 = 55;
        const ROW_STRIDE: u64 = 256;
        const TEXEL: usize = size_of::<f32>();
        crate::bootstrap();
        let device = default_device();
        let pool = objc::arc::pool_push();
        let descriptor = object::make(
            c"MTLTextureDescriptor",
            resource::TextureDescriptor {
                texture_type: MTL_TEXTURE_TYPE_2D,
                pixel_format: MTL_PIXEL_FORMAT_R32_FLOAT,
                width: 4,
                height: 4,
                depth: 1,
                mipmap_level_count: 2,
                sample_count: 1,
                array_length: 1,
                storage_mode: 0,
                usage: MTL_TEXTURE_USAGE_SHADER_READ,
            },
        );
        let image = unsafe { texture::new_texture(device, std::ptr::null(), descriptor) };
        assert!(!image.is_null());
        // Padded rows, and buffers holding only the last row's own bytes:
        // Metal needs (rows - 1) * bytesPerRow + width * texelSize.
        let mip = encoder::MtlSize {
            width: 2,
            height: 2,
            depth: 1,
        };
        let tight = ROW_STRIDE as usize + 2 * TEXEL;
        let upload = unsafe { new_buffer(device, std::ptr::null(), tight, 0) };
        let readback = unsafe { new_buffer(device, std::ptr::null(), tight, 0) };
        let values = [1.5_f32, -2.0, 3.25, 4.0];
        let source = unsafe { buffer_contents(upload, std::ptr::null()) } as *mut u8;
        unsafe {
            std::ptr::copy_nonoverlapping(values[..2].as_ptr().cast(), source, 2 * TEXEL);
            std::ptr::copy_nonoverlapping(
                values[2..].as_ptr().cast(),
                source.add(ROW_STRIDE as usize),
                2 * TEXEL,
            );
        }
        let origin = encoder::MtlOrigin { x: 0, y: 0, z: 0 };
        let upload_copy: unsafe extern "C" fn(
            Id,
            Sel,
            Id,
            u64,
            u64,
            u64,
            encoder::MtlSize,
            Id,
            u64,
            u64,
            encoder::MtlOrigin,
        ) = unsafe { std::mem::transmute(objc::msg::entry()) };
        let readback_copy: unsafe extern "C" fn(
            Id,
            Sel,
            Id,
            u64,
            u64,
            encoder::MtlOrigin,
            encoder::MtlSize,
            Id,
            u64,
            u64,
            u64,
        ) = unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void: unsafe extern "C" fn(Id, Sel) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let queue = unsafe { new_queue(device, std::ptr::null()) };
        let command = unsafe { send_id(queue, objc::sel::get("commandBuffer")) };
        let blit = unsafe { send_id(command, objc::sel::get("blitCommandEncoder")) };
        unsafe {
            upload_copy(
                blit,
                objc::sel::get(
                    "copyFromBuffer:sourceOffset:sourceBytesPerRow:sourceBytesPerImage:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:",
                ),
                upload,
                0,
                ROW_STRIDE,
                0,
                mip,
                image,
                0,
                1,
                origin,
            );
            readback_copy(
                blit,
                objc::sel::get(
                    "copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toBuffer:destinationOffset:destinationBytesPerRow:destinationBytesPerImage:",
                ),
                image,
                0,
                1,
                origin,
                mip,
                readback,
                0,
                ROW_STRIDE,
                0,
            );
            send_void(blit, objc::sel::get("endEncoding"));
            send_void(command, objc::sel::get("commit"));
            send_void(command, objc::sel::get("waitUntilCompleted"));
        }
        let read = unsafe { buffer_contents(readback, std::ptr::null()) } as *const f32;
        let row = |start: usize| unsafe { std::slice::from_raw_parts(read.byte_add(start), 2) };
        assert_eq!(row(0), &values[..2]);
        assert_eq!(row(ROW_STRIDE as usize), &values[2..]);
        objc::arc::pool_pop(pool);
        for object in [queue, readback, upload, image, descriptor] {
            objc::arc::release(object);
        }
    }

    #[test]
    fn dispatch_threads_runs_a_grid_that_is_not_a_threadgroup_multiple() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        let device = default_device();
        let pool = objc::arc::pool_push();
        let source = foundation::string::from_str(
            "#include <metal_stdlib>\nusing namespace metal;\n\
             kernel void ids(device uint *out [[buffer(0)]], uint id [[thread_position_in_grid]]) {\n\
                 out[id] = id + 1;\n\
             }",
        );
        let mut error = std::ptr::null_mut();
        let library = unsafe {
            compute::new_library_with_source(
                device,
                std::ptr::null(),
                source,
                std::ptr::null_mut(),
                &mut error,
            )
        };
        assert!(!library.is_null(), "kernel library failed: {error:p}");
        let send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_id_arg: unsafe extern "C" fn(Id, Sel, Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_pipeline: unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_buffer: unsafe extern "C" fn(Id, Sel, Id, u64, u64) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_dispatch: unsafe extern "C" fn(Id, Sel, encoder::MtlSize, encoder::MtlSize) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void: unsafe extern "C" fn(Id, Sel) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let name = foundation::string::from_str("ids");
        let function =
            unsafe { send_id_arg(library, objc::sel::get("newFunctionWithName:"), name) };
        let pipeline = unsafe {
            send_pipeline(
                device,
                objc::sel::get("newComputePipelineStateWithFunction:error:"),
                function,
                &mut error,
            )
        };
        assert!(!pipeline.is_null(), "compute pipeline failed: {error:p}");
        const SLOTS: usize = 8;
        let output = unsafe { new_buffer(device, std::ptr::null(), SLOTS * size_of::<u32>(), 0) };
        let queue = unsafe { new_queue(device, std::ptr::null()) };
        let command = unsafe { send_id(queue, objc::sel::get("commandBuffer")) };
        let compute = unsafe { send_id(command, objc::sel::get("computeCommandEncoder")) };
        unsafe {
            send_id_arg(
                compute,
                objc::sel::get("setComputePipelineState:"),
                pipeline,
            );
            send_buffer(
                compute,
                objc::sel::get("setBuffer:offset:atIndex:"),
                output,
                0,
                0,
            );
            send_dispatch(
                compute,
                objc::sel::get("dispatchThreads:threadsPerThreadgroup:"),
                encoder::MtlSize {
                    width: 5,
                    height: 1,
                    depth: 1,
                },
                encoder::MtlSize {
                    width: 4,
                    height: 1,
                    depth: 1,
                },
            );
            send_void(compute, objc::sel::get("endEncoding"));
            send_void(command, objc::sel::get("commit"));
            send_void(command, objc::sel::get("waitUntilCompleted"));
        }
        let written = unsafe {
            std::slice::from_raw_parts(
                buffer_contents(output, std::ptr::null()) as *const u32,
                SLOTS,
            )
        };
        assert_eq!(written, &[1, 2, 3, 4, 5, 0, 0, 0]);
        objc::arc::pool_pop(pool);
        for object in [queue, output, pipeline, function, name, library, source] {
            objc::arc::release(object);
        }
    }

    #[test]
    fn nested_wait_delivers_earlier_queued_handlers_first() {
        if !require_native_opt_in() {
            return;
        }
        crate::bootstrap();
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::time::{Duration, Instant};
        static ORDER: Mutex<Vec<&str>> = Mutex::new(Vec::new());
        static WAITER_ENTERED: AtomicBool = AtomicBool::new(false);
        static OTHERS_COMMITTED: AtomicBool = AtomicBool::new(false);
        static LATER: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn waiter(_block: Id, _command: Id) {
            WAITER_ENTERED.store(true, Ordering::SeqCst);
            while !OTHERS_COMMITTED.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            unsafe { command_wait(LATER.load(Ordering::SeqCst) as Id, std::ptr::null()) };
            ORDER.lock().unwrap().push("waiter");
        }
        unsafe extern "C" fn earlier(_block: Id, _command: Id) {
            ORDER.lock().unwrap().push("earlier");
        }
        unsafe extern "C" fn later(_block: Id, _command: Id) {
            ORDER.lock().unwrap().push("later");
        }
        let blocks = [
            handler_block(waiter),
            handler_block(earlier),
            handler_block(later),
        ];
        let pool = objc::arc::pool_push();
        let queue = unsafe { new_queue(default_device(), std::ptr::null()) };
        let commands = blocks.each_ref().map(|block| {
            let command = unsafe { new_command_buffer(queue, std::ptr::null()) };
            let add: unsafe extern "C" fn(Id, Sel, Id) =
                unsafe { std::mem::transmute(objc::msg::entry()) };
            unsafe {
                add(
                    command,
                    objc::sel::get("addCompletedHandler:"),
                    (&raw const *block).cast_mut().cast(),
                )
            };
            command
        });
        LATER.store(commands[2] as usize, Ordering::SeqCst);
        unsafe { command_commit(commands[0], std::ptr::null()) };
        let deadline = Instant::now() + Duration::from_secs(3);
        while !WAITER_ENTERED.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            WAITER_ENTERED.load(Ordering::SeqCst),
            "waiting handler did not start"
        );
        // Commit order on one queue is completion order, so the earlier
        // buffer's handler is queued ahead of the one the waiter waits for.
        unsafe {
            command_commit(commands[1], std::ptr::null());
            command_commit(commands[2], std::ptr::null());
        }
        OTHERS_COMMITTED.store(true, Ordering::SeqCst);
        unsafe { command_wait(commands[0], std::ptr::null()) };
        unsafe { command_wait(commands[1], std::ptr::null()) };
        assert_eq!(*ORDER.lock().unwrap(), ["earlier", "later", "waiter"]);
        objc::arc::pool_pop(pool);
        objc::arc::release(queue);
    }

    #[test]
    fn builtin_metal_layer_vends_native_drawable_and_accepts_presentation() {
        if !require_native_opt_in() {
            return;
        }
        verify_native_presentation("presentDrawable:", None);
        verify_native_presentation(
            "presentDrawable:atTime:",
            Some(darwin::mach::media_time() + 0.1),
        );
        verify_native_presentation("presentDrawable:afterMinimumDuration:", Some(0.02));
    }

    fn verify_native_presentation(selector: &str, timing: Option<f64>) {
        crate::bootstrap();
        let device = default_device();
        assert!(!device.is_null());
        let pool = objc::arc::pool_push();
        let send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_id_arg: unsafe extern "C" fn(Id, Sel, Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void: unsafe extern "C" fn(Id, Sel) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void_id: unsafe extern "C" fn(Id, Sel, Id) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void_id_f64: unsafe extern "C" fn(Id, Sel, Id, f64) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let send_void_size: unsafe extern "C" fn(Id, Sel, foundation::geometry::NSSize) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let cls = objc::class::lookup(c"CAMetalLayer").expect("guest CAMetalLayer class");
        let guest_layer = unsafe { send_id(objc::class::ptr(cls) as Id, objc::sel::get("layer")) };
        assert!(!guest_layer.is_null());
        unsafe {
            send_void_id(guest_layer, objc::sel::get("setDevice:"), device);
            send_void_size(
                guest_layer,
                objc::sel::get("setDrawableSize:"),
                foundation::geometry::NSSize {
                    width: 48.0,
                    height: 32.0,
                },
            );
        }
        let drawable = unsafe { send_id(guest_layer, objc::sel::get("nextDrawable")) };
        assert!(
            !drawable.is_null(),
            "host CAMetalLayer did not vend a drawable without a window"
        );
        assert!(object::is_kind(drawable, c"RosemaryNativeCAMetalDrawable"));
        assert_eq!(
            unsafe { send_id(drawable, objc::sel::get("layer")) },
            guest_layer
        );
        let texture = unsafe { send_id(drawable, objc::sel::get("texture")) };
        assert!(object::is_kind(texture, c"RosemaryNativeMTLTexture"));
        let texture_width: unsafe extern "C" fn(Id, Sel) -> u64 =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        assert_eq!(
            unsafe { texture_width(texture, objc::sel::get("width")) },
            48
        );
        assert_eq!(
            unsafe { texture_width(texture, objc::sel::get("height")) },
            32
        );
        let queue = unsafe { send_id(device, objc::sel::get("newCommandQueue")) };
        let command = unsafe { send_id(queue, objc::sel::get("commandBuffer")) };
        let mut described = encoder::RenderPassDescriptor::default();
        described.colors[0].texture = objc::arc::retain(texture);
        described.colors[0].load_action = 2;
        described.colors[0].store_action = 1;
        described.colors[0].clear_color = [0.1, 0.5, 0.7, 1.0];
        let pass = object::make(c"MTLRenderPassDescriptor", described);
        let render = unsafe {
            send_id_arg(
                command,
                objc::sel::get("renderCommandEncoderWithDescriptor:"),
                pass,
            )
        };
        assert!(!render.is_null());
        unsafe {
            send_void(render, objc::sel::get("endEncoding"));
            let method = objc::sel::get(selector);
            if let Some(timing) = timing {
                send_void_id_f64(command, method, drawable, timing);
            } else {
                send_void_id(command, method, drawable);
            }
            send_void(command, objc::sel::get("commit"));
            send_void(command, objc::sel::get("waitUntilCompleted"));
        }
        assert_eq!(
            unsafe { command_status(command, std::ptr::null()) },
            4,
            "{selector}"
        );
        objc::arc::pool_pop(pool);
        objc::arc::release(pass);
        objc::arc::release(queue);
        assert_eq!(
            layer::tracked_layer_count(),
            0,
            "guest CAMetalLayer destruction did not release native host layer"
        );
    }

    #[test]
    fn precompiled_library_rejects_invalid_guest_dispatch_data() {
        if !require_native_opt_in() {
            return;
        }
        let device = default_device();
        assert!(!device.is_null());
        let pool = objc::arc::pool_push();
        let invalid = b"this is not a valid compiled metallib";
        let data =
            unsafe { darwin::dispatch::data::create(invalid.as_ptr().cast(), invalid.len(), 0, 0) };
        assert_ne!(data, 0);
        let send_library: unsafe extern "C" fn(Id, Sel, u64, *mut Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let mut error = std::ptr::null_mut();
        let library = unsafe {
            send_library(
                device,
                objc::sel::get("newLibraryWithData:error:"),
                data,
                &mut error,
            )
        };
        assert!(
            library.is_null(),
            "Apple Metal unexpectedly accepted corrupt metallib data"
        );
        assert!(
            !error.is_null(),
            "rejected guest metallib must receive an NSError"
        );
        unsafe { darwin::dispatch::object::release_entry(data) };
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn precompiled_library_accepts_macos_framework_metallib() {
        if !require_native_opt_in() {
            return;
        }
        // macOS provides a signed precompiled Metal library with a stable
        // metallib header; use it as a test fixture without modifying it.
        let path =
            "/System/Library/Frameworks/Metal.framework/Versions/A/Resources/default.metallib";
        let Ok(bytes) = std::fs::read(path) else {
            eprintln!("skipped: macOS Metal framework has no default.metallib");
            return;
        };
        let device = default_device();
        assert!(!device.is_null());
        let pool = objc::arc::pool_push();
        let data =
            unsafe { darwin::dispatch::data::create(bytes.as_ptr().cast(), bytes.len(), 0, 0) };
        assert_ne!(data, 0);
        let send_library: unsafe extern "C" fn(Id, Sel, u64, *mut Id) -> Id =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        let mut error = std::ptr::null_mut();
        let library = unsafe {
            send_library(
                device,
                objc::sel::get("newLibraryWithData:error:"),
                data,
                &mut error,
            )
        };
        assert!(
            !library.is_null(),
            "native Metal rejected macOS default.metallib (guest error: {error:p})"
        );
        assert!(error.is_null());
        assert!(object::is_kind(library, c"RosemaryNativeMTLLibrary"));
        objc::arc::release(library);
        unsafe { darwin::dispatch::object::release_entry(data) };
        objc::arc::pool_pop(pool);
    }
}
