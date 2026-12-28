//! Overlays drawn straight from dma-bufs: a web view's page or an OpenGL
//! view's frame, rendered on the GPU by its producer, blended over the
//! window's store without coming back to the CPU.
//!
//! The store is blitted into an image the pass can write, and each overlay
//! is sampled and blended over it, source-over and premultiplied, as
//! `appkit::backing` blends pixel overlays on the CPU. It is a compute pass
//! because every device can write an RGBA8 storage image, and a blit can
//! neither blend nor scale with filtering into one channel order from
//! another.

use libc::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex, Weak};

use appkit::backing::{
    Canvas, DRM_FORMAT_ABGR8888, DRM_FORMAT_ARGB8888, DRM_FORMAT_MOD_INVALID,
    DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_XBGR8888, DRM_FORMAT_XRGB8888, Dmabuf, DmabufPlane, DriverId,
    GpuOverlay, GpuPicture, Importer,
};
use ash::vk;
use rspirv::binary::Assemble;
use rspirv::dr::{Builder, Operand};
use rspirv::spirv;

use crate::gpu::{self, Gpu, GpuImage, ImageDescription};

/// The shader's workgroup edge.
const GROUP: u32 = 8;

/// The most overlays in one blend pass; one descriptor set each.
const MOST: usize = 8;

pub(crate) const fn overlay_batch_capacity() -> usize {
    MOST
}

pub(crate) fn check_overlay_capacity(count: usize) -> Result<(), String> {
    if count > MOST {
        return Err(format!(
            "DMA blend requires {count} overlays, but this pass supports {MOST}"
        ));
    }
    Ok(())
}

/// DRM fourccs the pass can sample, the Vulkan format each is read as, and
/// whether its fourth byte is padding rather than alpha.
const FORMATS: [(u32, vk::Format, bool); 4] = [
    (DRM_FORMAT_ARGB8888, vk::Format::B8G8R8A8_UNORM, false),
    (DRM_FORMAT_XRGB8888, vk::Format::B8G8R8A8_UNORM, true),
    (DRM_FORMAT_ABGR8888, vk::Format::R8G8B8A8_UNORM, false),
    (DRM_FORMAT_XBGR8888, vk::Format::R8G8B8A8_UNORM, true),
];

/// The format a dma-buf of `fourcc` is read as, and the view components that
/// take a padding fourth byte as opaque alpha.
pub(crate) fn sampled_as(fourcc: u32) -> Option<(vk::Format, vk::ComponentMapping)> {
    let &(_, format, opaque) = FORMATS.iter().find(|(code, _, _)| *code == fourcc)?;
    let alpha = match opaque {
        true => vk::ComponentSwizzle::ONE,
        false => vk::ComponentSwizzle::IDENTITY,
    };
    Some((format, vk::ComponentMapping::default().a(alpha)))
}

/// The GPU windows are presented with, and the dma-bufs it can sample: see
/// `appkit::backing::set_importer`.
pub(crate) fn importer() -> Option<Importer> {
    // SAFETY: the Metal framework's exported constructor, which has no
    // preconditions.
    let device = unsafe { crate::MTLCreateSystemDefaultDevice() };
    let gpu = crate::gpu_of_device(device)?;
    let support = gpu.dmabuf.as_ref()?;
    let device = support.render_node?;
    let instance = crate::vulkan::instance()?;
    let mut formats = Vec::new();
    for (code, format, _) in FORMATS {
        for modifier in modifiers(instance, gpu.physical, format) {
            formats.push((code, modifier));
        }
    }
    let mut id = vk::PhysicalDeviceIDProperties::default();
    let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut id);
    // SAFETY: a device of this instance, and structures that live across the
    // query.
    unsafe { instance.get_physical_device_properties2(gpu.physical, &mut properties) };
    (!formats.is_empty()).then_some(Importer {
        device,
        formats,
        allocate,
        driver: DriverId {
            device: id.device_uuid,
            driver: id.driver_uuid,
        },
        share,
    })
}

/// The modifiers `format` can be imported and sampled with.
fn modifiers(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    format: vk::Format,
) -> Vec<u64> {
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
    let mut properties = vk::FormatProperties2::default().push_next(&mut list);
    // SAFETY: the device has the modifier extension, and both structures
    // live across the query.
    unsafe { instance.get_physical_device_format_properties2(physical, format, &mut properties) };
    let count = list.drm_format_modifier_count as usize;
    if count == 0 {
        return Vec::new();
    }
    let mut entries = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
        .drm_format_modifier_properties(&mut entries);
    let mut properties = vk::FormatProperties2::default().push_next(&mut list);
    // SAFETY: as above, with room for every entry the first query counted.
    unsafe { instance.get_physical_device_format_properties2(physical, format, &mut properties) };
    let filled = list.drm_format_modifier_count as usize;
    entries.truncate(filled);
    entries
        .iter()
        .filter(|entry| {
            entry
                .drm_format_modifier_tiling_features
                .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE)
        })
        .map(|entry| entry.drm_format_modifier)
        .filter(|&modifier| {
            shareable(
                instance,
                physical,
                format,
                modifier,
                vk::ImageUsageFlags::SAMPLED,
                vk::ExternalMemoryFeatureFlags::IMPORTABLE,
            )
        })
        .collect()
}

/// Whether an image of `format` and `modifier` for `usage` can be shared as a
/// dma-buf in the way `feature` names.
fn shareable(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    format: vk::Format,
    modifier: u64,
    usage: vk::ImageUsageFlags,
    feature: vk::ExternalMemoryFeatureFlags,
) -> bool {
    let mut drm = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
        .drm_format_modifier(modifier)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(format)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(usage)
        .push_next(&mut drm)
        .push_next(&mut external);
    has_external(instance, physical, &info, feature)
}

/// Whether the device has `feature` for the external image `info` describes.
fn has_external(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    info: &vk::PhysicalDeviceImageFormatInfo2,
    feature: vk::ExternalMemoryFeatureFlags,
) -> bool {
    let mut answer = vk::ExternalImageFormatProperties::default();
    let mut properties = vk::ImageFormatProperties2::default().push_next(&mut answer);
    // SAFETY: every structure lives across the query.
    let supported = unsafe {
        instance.get_physical_device_image_format_properties2(physical, info, &mut properties)
    };
    supported.is_ok()
        && answer
            .external_memory_properties
            .external_memory_features
            .contains(feature)
}

/// What a picture another API draws and this one samples is made for.
const PRODUCED: vk::ImageUsageFlags = vk::ImageUsageFlags::from_raw(
    vk::ImageUsageFlags::COLOR_ATTACHMENT.as_raw() | vk::ImageUsageFlags::SAMPLED.as_raw(),
);

/// The GPU windows are presented with.
fn presenter() -> Result<&'static Gpu, String> {
    // SAFETY: the Metal framework's exported constructor, which has no
    // preconditions.
    let device = unsafe { crate::MTLCreateSystemDefaultDevice() };
    crate::gpu_of_device(device).ok_or_else(|| "no GPU".into())
}

/// See [`Importer::allocate`]. The descriptor keeps the memory alive, so the
/// image that chose its layout goes; [`import`] makes one to sample.
fn allocate(width: u32, height: u32, fourcc: u32, modifiers: &[u64]) -> Result<Dmabuf, String> {
    let gpu = presenter()?;
    let instance = crate::vulkan::instance().ok_or("no Vulkan instance")?;
    let support = gpu.dmabuf.as_ref().ok_or("the device shares no dma-bufs")?;
    let (format, _) = sampled_as(fourcc).ok_or("a fourcc the pass does not sample")?;
    let modifiers: Vec<u64> = modifiers
        .iter()
        .copied()
        .filter(|&modifier| {
            shareable(
                instance,
                gpu.physical,
                format,
                modifier,
                PRODUCED,
                vk::ExternalMemoryFeatureFlags::EXPORTABLE,
            )
        })
        .collect();
    if modifiers.is_empty() {
        return Err("no modifier the device can export".into());
    }
    let failed = |what: &'static str| move |error: vk::Result| format!("{what}: {error:?}");
    let mut list =
        vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&modifiers);
    let mut external = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let handle = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
    let info = picture_info((width, height), format, PRODUCED)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .push_next(&mut external)
        .push_next(&mut list);
    let device = &gpu.device;
    let (image, memory, _) = shared_image(gpu, &info, handle)?;
    let fd = export_fd(support, *memory, handle)?;
    let mut chosen = vk::ImageDrmFormatModifierPropertiesEXT::default();
    // SAFETY: an image made with a list of modifiers.
    unsafe {
        ash::ext::image_drm_format_modifier::Device::new(instance, device)
            .get_image_drm_format_modifier_properties(*image, &mut chosen)
    }
    .map_err(failed("vkGetImageDrmFormatModifierPropertiesEXT"))?;
    let modifier = chosen.drm_format_modifier;
    const PLANES: [vk::ImageAspectFlags; 4] = [
        vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
        vk::ImageAspectFlags::MEMORY_PLANE_1_EXT,
        vk::ImageAspectFlags::MEMORY_PLANE_2_EXT,
        vk::ImageAspectFlags::MEMORY_PLANE_3_EXT,
    ];
    let count = modifier_plane_count(instance, gpu.physical, format, modifier)
        .ok_or("the chosen modifier is not listed")?;
    let planes = PLANES
        .into_iter()
        .take(count as usize)
        .map(|aspect| {
            let plane = vk::ImageSubresource::default().aspect_mask(aspect);
            // SAFETY: a memory plane the image's modifier has.
            let layout = unsafe { device.get_image_subresource_layout(*image, plane) };
            Ok(DmabufPlane {
                fd: fd.try_clone().map_err(|error| error.to_string())?,
                offset: u32::try_from(layout.offset).map_err(|error| error.to_string())?,
                stride: u32::try_from(layout.row_pitch).map_err(|error| error.to_string())?,
            })
        })
        .collect::<Result<_, String>>()?;
    Ok(Dmabuf {
        width,
        height,
        fourcc,
        modifier,
        planes,
        surface: None,
    })
}

/// See [`Importer::share`]. The picture is what [`import`] finds the canvas's
/// image by.
fn share(width: u32, height: u32) -> Result<(Arc<Dmabuf>, Canvas), String> {
    const FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;
    const HANDLE: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD;
    // The other API may use the image in any of these ways.
    let usage = vk::ImageUsageFlags::COLOR_ATTACHMENT
        | vk::ImageUsageFlags::SAMPLED
        | vk::ImageUsageFlags::TRANSFER_SRC
        | vk::ImageUsageFlags::TRANSFER_DST;
    let gpu = presenter()?;
    let instance = crate::vulkan::instance().ok_or("no Vulkan instance")?;
    let support = gpu.dmabuf.as_ref().ok_or("the device shares no memory")?;
    let semaphore_fd = support
        .semaphore_fd
        .as_ref()
        .ok_or("the device shares no semaphores")?;
    let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default().handle_type(HANDLE);
    let info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(FORMAT)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(usage)
        .push_next(&mut external);
    if !has_external(
        instance,
        gpu.physical,
        &info,
        vk::ExternalMemoryFeatureFlags::EXPORTABLE,
    ) {
        return Err("the device shares no images".into());
    }
    let info = vk::PhysicalDeviceExternalSemaphoreInfo::default().handle_type(SEMAPHORE_HANDLE);
    let mut answer = vk::ExternalSemaphoreProperties::default();
    // SAFETY: a device of this instance, and structures that live across the
    // query.
    unsafe {
        instance.get_physical_device_external_semaphore_properties(gpu.physical, &info, &mut answer)
    };
    if !answer
        .external_semaphore_features
        .contains(vk::ExternalSemaphoreFeatureFlags::EXPORTABLE)
    {
        return Err("the device shares no semaphores".into());
    }
    let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(HANDLE);
    let info = picture_info((width, height), FORMAT, usage)
        .tiling(vk::ImageTiling::OPTIMAL)
        .push_next(&mut external);
    let (image, memory, size) = shared_image(gpu, &info, HANDLE)?;
    let memory_fd = export_fd(support, *memory, HANDLE)?;
    let (ready, ready_fd) = shared_semaphore(gpu, semaphore_fd)?;
    let (drawn, drawn_fd) = shared_semaphore(gpu, semaphore_fd)?;
    // A Mac's GL view hides what is behind it whatever alpha it drew.
    let fourcc = DRM_FORMAT_XBGR8888;
    let (_, components) = sampled_as(fourcc).ok_or("a fourcc the pass does not sample")?;
    let view = color_view(gpu, *image, FORMAT, components)?;
    let device = &gpu.device;
    let view = gpu::Guard::new(view, |view| {
        // SAFETY: a view of this device's no work refers to.
        unsafe { device.destroy_image_view(view, None) };
    });
    let canvas = Arc::new(CanvasImage {
        gpu,
        image: image.take(),
        memory: memory.take(),
        view: view.take(),
        ready: ready.take(),
        drawn: drawn.take(),
    });
    // The first frame waits for `ready` as every other does.
    gpu.one_shot_synchronized(Arc::clone(&canvas), &[], &[canvas.ready], |_, _, _| {})?;
    let picture = Arc::new(Dmabuf {
        width,
        height,
        fourcc,
        modifier: DRM_FORMAT_MOD_INVALID,
        planes: Vec::new(),
        surface: None,
    });
    IMPORTED.lock().expect("imported dma-bufs").push(Imported {
        gpu,
        picture: Arc::downgrade(&picture),
        source: Source {
            image: canvas.image,
            view: canvas.view,
            foreign: false,
        },
        memory: ImportedMemory::Canvas(Arc::clone(&canvas)),
    });
    Ok((
        picture,
        Canvas {
            memory: memory_fd,
            size,
            ready: ready_fd,
            drawn: drawn_fd,
            publish: Box::new(move || canvas.publish()),
        },
    ))
}

/// An image another API of the driver's draws on, which stays this device's.
struct CanvasImage {
    gpu: &'static Gpu,
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    ready: vk::Semaphore,
    drawn: vk::Semaphore,
}

impl CanvasImage {
    /// See [`Canvas::publish`]. Takes the image over from the API that drew it,
    /// for every later command to sample. Nothing gives it back: what it holds
    /// is not wanted again.
    fn publish(self: &Arc<Self>) -> Result<(), String> {
        let gpu = self.gpu;
        let taken = vk::ImageMemoryBarrier::default()
            .old_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .dst_access_mask(vk::AccessFlags::SHADER_READ)
            .src_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
            .dst_queue_family_index(gpu.queue_family)
            .image(self.image)
            .subresource_range(color_range());
        // `ready` comes before the blends that read the image, but it is not
        // drawn on again until they have let go of its picture.
        gpu.one_shot_synchronized(
            Arc::clone(self),
            &[(self.drawn, vk::PipelineStageFlags::COMPUTE_SHADER)],
            &[self.ready],
            |device, commands, _| {
                // SAFETY: commands the call owns, and an image of this device's.
                unsafe {
                    device.cmd_pipeline_barrier(
                        commands,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &[taken],
                    )
                };
            },
        )
    }
}

impl Drop for CanvasImage {
    fn drop(&mut self) {
        let device = &self.gpu.device;
        // SAFETY: objects of this device's, which every submission that names
        // them keeps until it has finished.
        unsafe {
            device.destroy_semaphore(self.ready, None);
            device.destroy_semaphore(self.drawn, None);
            device.destroy_image_view(self.view, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.memory, None);
        }
    }
}

const SEMAPHORE_HANDLE: vk::ExternalSemaphoreHandleTypeFlags =
    vk::ExternalSemaphoreHandleTypeFlags::OPAQUE_FD;

/// A semaphore, and the opaque handle another API knows it by.
fn shared_semaphore(
    gpu: &'static Gpu,
    api: &ash::khr::external_semaphore_fd::Device,
) -> Result<
    (
        gpu::Guard<vk::Semaphore, impl FnOnce(vk::Semaphore) + use<>>,
        OwnedFd,
    ),
    String,
> {
    let device = &gpu.device;
    let mut export = vk::ExportSemaphoreCreateInfo::default().handle_types(SEMAPHORE_HANDLE);
    let info = vk::SemaphoreCreateInfo::default().push_next(&mut export);
    // SAFETY: a well-formed create info on this live device.
    let semaphore = unsafe { device.create_semaphore(&info, None) }
        .map_err(|error| format!("vkCreateSemaphore: {error:?}"))?;
    let semaphore = gpu::Guard::new(semaphore, |semaphore| {
        // SAFETY: a semaphore of this device's no work refers to.
        unsafe { device.destroy_semaphore(semaphore, None) };
    });
    let info = vk::SemaphoreGetFdInfoKHR::default()
        .semaphore(*semaphore)
        .handle_type(SEMAPHORE_HANDLE);
    // SAFETY: a semaphore made for export as such a handle.
    let fd = unsafe { api.get_semaphore_fd(&info) }
        .map_err(|error| format!("vkGetSemaphoreFdKHR: {error:?}"))?;
    // SAFETY: a new descriptor, which is the caller's.
    Ok((semaphore, unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// The queue family dma-bufs come from and go back to.
fn producers(gpu: &Gpu) -> u32 {
    match gpu.dmabuf.as_ref().is_some_and(|support| support.foreign) {
        true => vk::QUEUE_FAMILY_FOREIGN_EXT,
        false => vk::QUEUE_FAMILY_EXTERNAL,
    }
}

/// A 2D image of one level, layer and sample; the caller names its tiling.
fn picture_info(
    (width, height): (u32, u32),
    format: vk::Format,
    usage: vk::ImageUsageFlags,
) -> vk::ImageCreateInfo<'static> {
    vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D {
            width,
            height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
}

/// An image in video memory of its own to export as `handle`, and the size of
/// that.
#[allow(clippy::type_complexity)]
fn shared_image(
    gpu: &'static Gpu,
    info: &vk::ImageCreateInfo,
    handle: vk::ExternalMemoryHandleTypeFlags,
) -> Result<
    (
        gpu::Guard<vk::Image, impl FnOnce(vk::Image) + use<>>,
        gpu::Guard<vk::DeviceMemory, impl FnOnce(vk::DeviceMemory) + use<>>,
        u64,
    ),
    String,
> {
    let failed = |what: &'static str| move |error: vk::Result| format!("{what}: {error:?}");
    let device = &gpu.device;
    // SAFETY: a well-formed create info on this live device.
    let image = unsafe { device.create_image(info, None) }.map_err(failed("vkCreateImage"))?;
    let image = gpu::Guard::new(image, |image| {
        // SAFETY: an image of this device's no work refers to.
        unsafe { device.destroy_image(image, None) };
    });
    // SAFETY: the image was just created by this device.
    let requirements = unsafe { device.get_image_memory_requirements(*image) };
    let kind = gpu
        .private_memory_type(requirements.memory_type_bits)
        .ok_or("no memory type the image allows")?;
    let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(handle);
    let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(*image);
    let info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(kind)
        .push_next(&mut export)
        .push_next(&mut dedicated);
    // SAFETY: a well-formed allocate info for the image above.
    let memory =
        unsafe { device.allocate_memory(&info, None) }.map_err(failed("vkAllocateMemory"))?;
    let memory = gpu::Guard::new(memory, |memory| {
        // SAFETY: memory of this device's no work refers to.
        unsafe { device.free_memory(memory, None) };
    });
    // SAFETY: fresh, unbound image and memory from this device.
    unsafe { device.bind_image_memory(*image, *memory, 0) }.map_err(failed("vkBindImageMemory"))?;
    Ok((image, memory, requirements.size))
}

fn export_fd(
    support: &gpu::DmabufImport,
    memory: vk::DeviceMemory,
    handle: vk::ExternalMemoryHandleTypeFlags,
) -> Result<OwnedFd, String> {
    let info = vk::MemoryGetFdInfoKHR::default()
        .memory(memory)
        .handle_type(handle);
    // SAFETY: memory allocated for export as such a handle.
    let fd = unsafe { support.memory_fd.get_memory_fd(&info) }
        .map_err(|error| format!("vkGetMemoryFdKHR: {error:?}"))?;
    // SAFETY: a new descriptor, which is the caller's.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// What a blend samples a picture from.
#[derive(Clone, Copy)]
struct Source {
    image: vk::Image,
    view: vk::ImageView,
    /// Whether another device or API holds it but for the length of a blend.
    foreign: bool,
}

/// A picture as an image, for as long as the picture lives.
struct Imported {
    gpu: &'static Gpu,
    picture: Weak<Dmabuf>,
    source: Source,
    memory: ImportedMemory,
}

enum ImportedMemory {
    Dmabuf(vk::DeviceMemory),
    /// Which owns the image and its view as well.
    Canvas(Arc<CanvasImage>),
}

impl Imported {
    /// The caller has waited for every use of it.
    fn destroy(self) {
        let device = &self.gpu.device;
        match self.memory {
            // SAFETY: objects of this device's that no pending work refers to.
            ImportedMemory::Dmabuf(memory) => unsafe {
                device.destroy_image_view(self.source.view, None);
                device.destroy_image(self.source.image, None);
                device.free_memory(memory, None);
            },
            ImportedMemory::Canvas(canvas) => drop(canvas),
        }
    }
}

// SAFETY: Vulkan handles, used under `IMPORTED`.
unsafe impl Send for Imported {}

/// Keyed by the picture's address; an entry whose picture has gone is
/// destroyed at the next blend, once the one that used it last has finished.
static IMPORTED: Mutex<Vec<Imported>> = Mutex::new(Vec::new());

#[cfg(test)]
static TEST_IMPORT_ATTEMPTS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn import_attempts_for_test() -> usize {
    TEST_IMPORT_ATTEMPTS.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
static TEST_MEMORY_IMPORTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(all(test, not(target_os = "macos")))]
pub(crate) fn memory_imports_for_test() -> usize {
    TEST_MEMORY_IMPORTS.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
static INJECT_IMPORT_FAILURE_ONCE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(test)]
static INJECT_UNSUPPORTED_IMPORT_ONCE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn fail_next_dma_import_for_test() {
    INJECT_IMPORT_FAILURE_ONCE.store(true, std::sync::atomic::Ordering::Release);
}
#[cfg(all(test, not(target_os = "macos")))]
pub(crate) fn fail_next_unsupported_dma_import_for_test() {
    INJECT_UNSUPPORTED_IMPORT_ONCE.store(true, std::sync::atomic::Ordering::Release);
}

fn import(gpu: &'static Gpu, picture: &Arc<Dmabuf>) -> Result<Source, (ImportFailureKind, String)> {
    #[cfg(test)]
    TEST_IMPORT_ATTEMPTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    #[cfg(test)]
    if INJECT_IMPORT_FAILURE_ONCE.swap(false, std::sync::atomic::Ordering::AcqRel) {
        return Err((
            ImportFailureKind::Retryable,
            "injected temporary DMA allocation failure".into(),
        ));
    }
    #[cfg(test)]
    if INJECT_UNSUPPORTED_IMPORT_ONCE.swap(false, std::sync::atomic::Ordering::AcqRel) {
        return Err((
            ImportFailureKind::UnsupportedProducer,
            "injected unsupported DMA producer".into(),
        ));
    }
    let mut imported = IMPORTED.lock().expect("imported dma-bufs");
    if let Some(found) = imported
        .iter()
        .find(|entry| std::ptr::eq(entry.picture.as_ptr(), Arc::as_ptr(picture)))
    {
        return Ok(found.source);
    }
    let made = make(gpu, picture).map_err(|error| {
        let kind = if error.kind == ImportFailureKind::UnsupportedProducer {
            error.kind
        } else {
            import_failure_kind(gpu, picture, &error.reason)
        };
        (kind, error.reason)
    })?;
    let source = made.source;
    imported.push(made);
    Ok(source)
}

/// An IOSurface's memory imported as a buffer, for as long as the surface
/// lives: the scene copies the surface's pixels out of it on the GPU.
struct SurfaceBuffer {
    gpu: &'static Gpu,
    memory_of: Weak<iosurface::GpuMemory>,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    /// What `memory` is imported from, mapped until it is freed.
    _pages: Arc<iosurface::Pages>,
}

// SAFETY: Vulkan handles, used under `SURFACE_BUFFERS`.
unsafe impl Send for SurfaceBuffer {}

/// Keyed by the surface memory's address, which the surface's pictures with
/// and without alpha share. Every copy out of a buffer is waited for, so one
/// whose surface has gone is destroyed at the next scene or import.
static SURFACE_BUFFERS: Mutex<Vec<SurfaceBuffer>> = Mutex::new(Vec::new());

/// Destroy the buffers of surfaces which have gone, which hold their memory.
pub(crate) fn release_gone_surface_buffers() {
    release_gone(&mut SURFACE_BUFFERS.lock().expect("surface buffers"));
}

fn release_gone(buffers: &mut Vec<SurfaceBuffer>) {
    buffers.retain(|entry| {
        let gone = entry.memory_of.strong_count() == 0;
        if gone {
            // SAFETY: objects of that device's which no pending work refers to.
            unsafe {
                entry.gpu.device.destroy_buffer(entry.buffer, None);
                entry.gpu.device.free_memory(entry.memory, None);
            }
        }
        !gone
    });
}

/// An IOSurface's memory as a buffer the GPU copies from, its bytes laid out
/// as `surface` says.
pub(crate) fn surface_buffer(
    gpu: &'static Gpu,
    surface: &Arc<iosurface::GpuMemory>,
) -> Result<vk::Buffer, ImportMakeError> {
    #[cfg(test)]
    if INJECT_UNSUPPORTED_IMPORT_ONCE.swap(false, std::sync::atomic::Ordering::AcqRel) {
        return Err(ImportMakeError::unsupported(
            "injected unsupported DMA producer",
        ));
    }
    let mut buffers = SURFACE_BUFFERS.lock().expect("surface buffers");
    release_gone(&mut buffers);
    if let Some(found) = buffers.iter().find(|entry| {
        std::ptr::eq(entry.gpu, gpu) && std::ptr::eq(entry.memory_of.as_ptr(), Arc::as_ptr(surface))
    }) {
        return Ok(found.buffer);
    }
    let (buffer, memory) = import_surface_memory(gpu, surface)?;
    buffers.push(SurfaceBuffer {
        gpu,
        memory_of: Arc::downgrade(surface),
        buffer,
        memory,
        _pages: Arc::clone(&surface.pages),
    });
    Ok(buffer)
}

/// The CPU writes these pages through its caches, so only memory the device
/// keeps coherent with them will do. A dma-buf import does not have to be:
/// NVIDIA's reads stale cache lines. Host memory imported as such is.
fn import_surface_memory(
    gpu: &'static Gpu,
    surface: &iosurface::GpuMemory,
) -> Result<(vk::Buffer, vk::DeviceMemory), ImportMakeError> {
    let usage = vk::BufferUsageFlags::TRANSFER_SRC;
    let pages = &surface.pages;
    // SAFETY: the caller keeps the pages mapped for as long as the import.
    match unsafe { gpu.import_host_memory(pages.as_ptr(), pages.len() as u64, usage) } {
        Ok(imported) => {
            #[cfg(test)]
            TEST_MEMORY_IMPORTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Ok(imported);
        }
        // RADV, for one, refuses shared mappings.
        Err(reason) => gpu::trace(format!("surface host import failed: {reason}")),
    }
    let support = gpu
        .dmabuf
        .as_ref()
        .ok_or_else(|| ImportMakeError::unsupported("the device cannot import dma-bufs"))?;
    let size = surface.offset + surface.bytes_per_row * u64::from(surface.height);
    let mut external = vk::ExternalMemoryBufferCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let info = vk::BufferCreateInfo::default()
        .size(size)
        .usage(usage)
        .push_next(&mut external);
    let device = &gpu.device;
    // SAFETY: a well-formed create info on this live device.
    let buffer = unsafe { device.create_buffer(&info, None) }
        .map_err(|error| vk_import_error("vkCreateBuffer for a dma-buf", error))?;
    let buffer = gpu::Guard::new(buffer, |buffer| {
        // SAFETY: a buffer of this device's, bound to nothing which survives.
        unsafe { device.destroy_buffer(buffer, None) };
    });
    // SAFETY: the buffer was just created by this device.
    let requirements = unsafe { device.get_buffer_memory_requirements(*buffer) };
    // FIXME (ACCURACY): the pages change hands without the foreign queue
    // ownership transfer Vulkan asks for; coherent memory is relied on instead.
    let coherent = vk::MemoryPropertyFlags::HOST_VISIBLE
        | vk::MemoryPropertyFlags::HOST_COHERENT
        | vk::MemoryPropertyFlags::HOST_CACHED;
    let fd = surface.dma_buf.as_fd();
    let memory = import_memory(gpu, support, fd, requirements, coherent, None)?;
    // SAFETY: a fresh, unbound buffer and memory from this device.
    unsafe { device.bind_buffer_memory(*buffer, *memory, 0) }
        .map_err(|error| vk_import_error("vkBindBufferMemory for a dma-buf", error))?;
    Ok((buffer.take(), memory.take()))
}

/// `fd`'s memory imported as a type with the `wanted` properties for an
/// object which needs `requirements`, and which it is dedicated to when that
/// is an image.
fn import_memory(
    gpu: &'static Gpu,
    support: &gpu::DmabufImport,
    fd: BorrowedFd<'_>,
    requirements: vk::MemoryRequirements,
    wanted: vk::MemoryPropertyFlags,
    dedicated_to: Option<vk::Image>,
) -> Result<gpu::Guard<vk::DeviceMemory, impl FnOnce(vk::DeviceMemory) + use<>>, ImportMakeError> {
    // The import takes a descriptor of its own, which it owns on success.
    let fd = fd
        .try_clone_to_owned()
        .map_err(|_| "the dma-buf could not be duplicated")?;
    let mut accepted = vk::MemoryFdPropertiesKHR::default();
    // SAFETY: a valid dma-buf descriptor and a structure for the answer.
    unsafe {
        support.memory_fd.get_memory_fd_properties(
            vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
            fd.as_raw_fd(),
            &mut accepted,
        )
    }
    .map_err(|error| vk_import_error("vkGetMemoryFdPropertiesKHR", error))?;
    let types = requirements.memory_type_bits & accepted.memory_type_bits;
    let memory_type = gpu.memory_type(types, wanted).ok_or_else(|| {
        ImportMakeError::unsupported("no memory type both the dma-buf and what it backs allow")
    })?;
    let mut import = vk::ImportMemoryFdInfoKHR::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
        .fd(fd.as_raw_fd());
    let mut dedicated =
        dedicated_to.map(|image| vk::MemoryDedicatedAllocateInfo::default().image(image));
    let mut allocate = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type)
        .push_next(&mut import);
    if let Some(dedicated) = dedicated.as_mut() {
        allocate = allocate.push_next(dedicated);
    }
    let device = &gpu.device;
    // SAFETY: a well-formed allocate info importing a live descriptor.
    let memory = unsafe { device.allocate_memory(&allocate, None) }
        .map_err(|error| vk_import_error("importing a dma-buf", error))?;
    // The allocation owns the descriptor now.
    std::mem::forget(fd);
    #[cfg(test)]
    TEST_MEMORY_IMPORTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Ok(gpu::Guard::new(memory, |memory| {
        // SAFETY: memory of this device's, bound to nothing which survives.
        unsafe { device.free_memory(memory, None) };
    }))
}

pub(crate) struct ImportMakeError {
    pub(crate) kind: ImportFailureKind,
    pub(crate) reason: String,
}

impl ImportMakeError {
    fn unsupported(reason: impl Into<String>) -> Self {
        Self {
            kind: ImportFailureKind::UnsupportedProducer,
            reason: reason.into(),
        }
    }
    fn retryable(reason: impl Into<String>) -> Self {
        Self {
            kind: ImportFailureKind::Retryable,
            reason: reason.into(),
        }
    }
}

impl From<String> for ImportMakeError {
    fn from(reason: String) -> Self {
        Self::retryable(reason)
    }
}
impl From<&str> for ImportMakeError {
    fn from(reason: &str) -> Self {
        Self::retryable(reason)
    }
}

fn permanent_vk_import_error(error: vk::Result) -> bool {
    matches!(
        error,
        vk::Result::ERROR_FORMAT_NOT_SUPPORTED
            | vk::Result::ERROR_FEATURE_NOT_PRESENT
            | vk::Result::ERROR_INVALID_DRM_FORMAT_MODIFIER_PLANE_LAYOUT_EXT
            | vk::Result::ERROR_INVALID_EXTERNAL_HANDLE
    )
}

fn vk_import_error(stage: &str, error: vk::Result) -> ImportMakeError {
    let reason = format!("{stage} failed with {error:?}");
    if permanent_vk_import_error(error) {
        ImportMakeError::unsupported(reason)
    } else {
        ImportMakeError::retryable(reason)
    }
}

fn modifier_plane_count(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    format: vk::Format,
    modifier: u64,
) -> Option<u32> {
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
    let mut properties = vk::FormatProperties2::default().push_next(&mut list);
    unsafe { instance.get_physical_device_format_properties2(physical, format, &mut properties) };
    let mut entries = vec![
        vk::DrmFormatModifierPropertiesEXT::default();
        list.drm_format_modifier_count as usize
    ];
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
        .drm_format_modifier_properties(&mut entries);
    let mut properties = vk::FormatProperties2::default().push_next(&mut list);
    unsafe { instance.get_physical_device_format_properties2(physical, format, &mut properties) };
    let filled = list.drm_format_modifier_count as usize;
    entries.truncate(filled);
    entries
        .iter()
        .find(|entry| entry.drm_format_modifier == modifier)
        .map(|entry| entry.drm_format_modifier_plane_count)
}

fn make(gpu: &'static Gpu, picture: &Arc<Dmabuf>) -> Result<Imported, ImportMakeError> {
    let support = gpu
        .dmabuf
        .as_ref()
        .ok_or_else(|| ImportMakeError::unsupported("the device cannot import dma-bufs"))?;
    let (format, components) = sampled_as(picture.fourcc).ok_or_else(|| {
        ImportMakeError::unsupported(format!(
            "fourcc {:#x} is not one the pass samples",
            picture.fourcc
        ))
    })?;
    // The advertised modifier list already verifies sampled-image features
    // AND external DMA_BUF importability for the selected physical device.
    // An unsupported tuple cannot become valid through retrying allocations.
    if let Some(instance) = crate::vulkan::instance()
        && !modifiers(instance, gpu.physical, format).contains(&picture.modifier)
    {
        return Err(ImportMakeError::unsupported(
            "the device cannot sample this DRM format/modifier as an external DMA-BUF",
        ));
    }
    if let Some(instance) = crate::vulkan::instance()
        && let Some(planes) = modifier_plane_count(instance, gpu.physical, format, picture.modifier)
        && picture.planes.len() != planes as usize
    {
        return Err(ImportMakeError::unsupported(format!(
            "DRM modifier requires {planes} planes, producer supplied {}",
            picture.planes.len()
        )));
    }
    if picture.planes.iter().any(|plane| plane.stride == 0) {
        return Err(ImportMakeError::unsupported("zero DMA-BUF plane stride"));
    }
    if picture.modifier == DRM_FORMAT_MOD_LINEAR
        && picture
            .planes
            .iter()
            .any(|plane| plane.stride < picture.width.saturating_mul(4))
    {
        return Err(ImportMakeError::unsupported(
            "linear DMA-BUF stride shorter than one row",
        ));
    }
    let first = picture
        .planes
        .first()
        .ok_or_else(|| ImportMakeError::unsupported("a dma-buf with no planes"))?;
    // One allocation holds every plane; planes in separate buffers would
    // need a disjoint image.
    if picture
        .planes
        .iter()
        .any(|plane| !same_file(plane.fd.as_raw_fd(), first.fd.as_raw_fd()))
    {
        return Err(ImportMakeError::unsupported(
            "a dma-buf whose planes are in separate buffers",
        ));
    }
    let layouts: Vec<vk::SubresourceLayout> = picture
        .planes
        .iter()
        .map(|plane| vk::SubresourceLayout {
            offset: u64::from(plane.offset),
            row_pitch: u64::from(plane.stride),
            ..Default::default()
        })
        .collect();
    let mut explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
        .drm_format_modifier(picture.modifier)
        .plane_layouts(&layouts);
    let mut external = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D {
            width: picture.width.max(1),
            height: picture.height.max(1),
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(vk::ImageUsageFlags::SAMPLED)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .push_next(&mut external)
        .push_next(&mut explicit);
    let device = &gpu.device;
    // SAFETY: a well-formed create info on this live device.
    let image = unsafe { device.create_image(&info, None) }
        .map_err(|error| vk_import_error("vkCreateImage for a dma-buf", error))?;
    let image = gpu::Guard::new(image, |image| {
        // SAFETY: an image of this device's, referred to by nothing.
        unsafe { device.destroy_image(image, None) };
    });
    // SAFETY: the image was just created by this device.
    let requirements = unsafe { device.get_image_memory_requirements(*image) };
    let memory = import_memory(
        gpu,
        support,
        first.fd.as_fd(),
        requirements,
        vk::MemoryPropertyFlags::empty(),
        Some(*image),
    )?;
    // SAFETY: fresh, unbound image and memory from this device.
    unsafe { device.bind_image_memory(*image, *memory, 0) }
        .map_err(|error| vk_import_error("vkBindImageMemory for a dma-buf", error))?;
    let view = color_view(gpu, *image, format, components)?;
    Ok(Imported {
        gpu,
        picture: Arc::downgrade(picture),
        source: Source {
            image: image.take(),
            view,
            foreign: true,
        },
        memory: ImportedMemory::Dmabuf(memory.take()),
    })
}

fn color_view(
    gpu: &Gpu,
    image: vk::Image,
    format: vk::Format,
    components: vk::ComponentMapping,
) -> Result<vk::ImageView, String> {
    let info = vk::ImageViewCreateInfo::default()
        .image(image)
        .view_type(vk::ImageViewType::TYPE_2D)
        .format(format)
        .components(components)
        .subresource_range(color_range());
    // SAFETY: a view of an image of this device's, bound to memory.
    unsafe { gpu.device.create_image_view(&info, None) }
        .map_err(|error| format!("vkCreateImageView for a picture failed with {error:?}"))
}

/// Whether two descriptors name the same buffer.
fn same_file(a: i32, b: i32) -> bool {
    let identity = |fd| {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: a descriptor the caller holds open, and room for the answer.
        (unsafe { libc::fstat(fd, stat.as_mut_ptr()) } == 0).then(|| {
            // SAFETY: filled in by the successful call.
            let stat = unsafe { stat.assume_init() };
            (stat.st_dev, stat.st_ino)
        })
    };
    a == b || identity(a).is_some_and(|found| identity(b) == Some(found))
}

fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
    }
}

/// Where one overlay goes, as the shader's push constants.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Placement {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub target_width: u32,
    pub target_height: u32,
    /// The dispatched region of the placement, in window pixels. The source
    /// UV stays relative to the *full* placement even when clipped.
    pub clip_x: i32,
    pub clip_y: i32,
    pub clip_width: u32,
    pub clip_height: u32,
    /// Core Animation opacity multiplies the entire premultiplied source.
    pub opacity: f32,
    /// Only the scene compositor uses this to clear a damaged subrectangle.
    /// The DMA-BUF overlay path always uses source-over (false).
    pub clear: bool,
    /// Index and length of consecutive rounded CA ancestor masks in the
    /// scene's per-frame GPU clip buffer (zero for ordinary overlays).
    pub round_start: u32,
    pub round_count: u32,
    /// The sampled source has Vulkan's implicit sRGB-to-linear decode, but
    /// the scene accumulator stores display-referred RGBA8 bytes.
    pub sampled_srgb: u32,
}

impl Placement {
    pub(crate) fn bytes(&self) -> [u8; 60] {
        let words = [
            self.x as u32,
            self.y as u32,
            self.width,
            self.height,
            self.target_width,
            self.target_height,
            self.clip_x as u32,
            self.clip_y as u32,
            self.clip_width,
            self.clip_height,
            self.opacity.to_bits(),
            u32::from(self.clear),
            self.round_start,
            self.round_count,
            self.sampled_srgb,
        ];
        let mut bytes = [0; 60];
        for (at, word) in words.into_iter().enumerate() {
            bytes[at * 4..at * 4 + 4].copy_from_slice(&word.to_ne_bytes());
        }
        bytes
    }
}

struct Pass {
    gpu: &'static Gpu,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    sampler: vk::Sampler,
    sets: Vec<vk::DescriptorSet>,
    _pool: vk::DescriptorPool,
}

// SAFETY: Vulkan handles, used under `PASSES`.
unsafe impl Send for Pass {}

/// Free descriptor/pipeline passes. A pass is exclusively leased through its
/// final GPU completion fence: no other window can modify its descriptor sets
/// while a previous command buffer still uses them. The registry mutex is
/// held only while checking out or returning a pass, never during GPU waits.
static PASSES: Mutex<Vec<Pass>> = Mutex::new(Vec::new());

struct PassLease(Option<Pass>);

impl std::ops::Deref for PassLease {
    type Target = Pass;
    fn deref(&self) -> &Pass {
        self.0.as_ref().expect("owned overlay pass")
    }
}

impl Drop for PassLease {
    fn drop(&mut self) {
        if let Some(pass) = self.0.take() {
            PASSES.lock().expect("overlay passes").push(pass);
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn available_passes_for_test(gpu: &'static Gpu) -> usize {
    PASSES
        .lock()
        .unwrap()
        .iter()
        .filter(|pass| std::ptr::eq(pass.gpu, gpu))
        .count()
}

fn lease_pass(gpu: &'static Gpu) -> Result<PassLease, String> {
    let cached = {
        let mut registry = PASSES.lock().expect("overlay passes");
        registry
            .iter()
            .position(|pass| std::ptr::eq(pass.gpu, gpu))
            .map(|i| registry.swap_remove(i))
    };
    // A second worker obtains independent Vulkan descriptor resources. The
    // expensive first-time Pass::new is also outside the shared registry lock.
    Ok(PassLease(Some(match cached {
        Some(pass) => pass,
        None => Pass::new(gpu)?,
    })))
}

impl Pass {
    fn new(gpu: &'static Gpu) -> Result<Self, String> {
        let device = &gpu.device;
        let set_layout = gpu.descriptor_set_layout(
            &[
                (0, vk::DescriptorType::COMBINED_IMAGE_SAMPLER),
                (1, vk::DescriptorType::STORAGE_IMAGE),
            ],
            vk::ShaderStageFlags::COMPUTE,
            false,
        )?;
        let push = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::COMPUTE)
            .size(std::mem::size_of::<Placement>() as u32)];
        let set_layouts = [set_layout];
        let info = vk::PipelineLayoutCreateInfo::default()
            .set_layouts(&set_layouts)
            .push_constant_ranges(&push);
        // SAFETY: a well-formed create info on this live device.
        let pipeline_layout = unsafe { device.create_pipeline_layout(&info, None) }
            .map_err(|error| format!("vkCreatePipelineLayout failed with {error:?}"))?;
        let pipeline_layout = gpu::Guard::new(pipeline_layout, |layout| {
            // SAFETY: a layout of this device's that nothing uses yet.
            unsafe { device.destroy_pipeline_layout(layout, None) };
        });
        let words = shader();
        let module = gpu.create_shader_module(&words, "rosemary_overlay_blend")?;
        let stage = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::COMPUTE)
            .module(module)
            .name(c"main");
        let info = vk::ComputePipelineCreateInfo::default()
            .stage(stage)
            .layout(*pipeline_layout);
        // SAFETY: every borrowed structure lives across the call.
        let pipeline =
            unsafe { device.create_compute_pipelines(gpu.pipeline_cache(), &[info], None) };
        // SAFETY: a pipeline keeps nothing of the module it was made from.
        unsafe { device.destroy_shader_module(module, None) };
        let pipeline = pipeline
            .map_err(|(_, error)| format!("vkCreateComputePipelines failed with {error:?}"))?[0];
        let pipeline = gpu::Guard::new(pipeline, |pipeline| {
            // SAFETY: a pipeline of this device's, never bound.
            unsafe { device.destroy_pipeline(pipeline, None) };
        });
        let info = vk::SamplerCreateInfo::default()
            .mag_filter(vk::Filter::LINEAR)
            .min_filter(vk::Filter::LINEAR)
            .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE);
        // SAFETY: a well-formed create info on this live device.
        let sampler = unsafe { device.create_sampler(&info, None) }
            .map_err(|error| format!("vkCreateSampler failed with {error:?}"))?;
        let sampler = gpu::Guard::new(sampler, |sampler| {
            // SAFETY: a sampler of this device's, never used.
            unsafe { device.destroy_sampler(sampler, None) };
        });
        let sizes = [
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(MOST as u32),
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::STORAGE_IMAGE)
                .descriptor_count(MOST as u32),
        ];
        let info = vk::DescriptorPoolCreateInfo::default()
            .max_sets(MOST as u32)
            .pool_sizes(&sizes);
        // SAFETY: a well-formed create info on this live device.
        let pool = unsafe { device.create_descriptor_pool(&info, None) }
            .map_err(|error| format!("vkCreateDescriptorPool failed with {error:?}"))?;
        let pool = gpu::Guard::new(pool, |pool| {
            // SAFETY: a pool of this device's; its sets go with it.
            unsafe { device.destroy_descriptor_pool(pool, None) };
        });
        let layouts = [set_layout; MOST];
        let allocate = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(*pool)
            .set_layouts(&layouts);
        // SAFETY: the pool was sized for exactly these sets.
        let sets = unsafe { device.allocate_descriptor_sets(&allocate) }
            .map_err(|error| format!("vkAllocateDescriptorSets failed with {error:?}"))?;
        Ok(Self {
            gpu,
            pipeline_layout: pipeline_layout.take(),
            pipeline: pipeline.take(),
            sampler: sampler.take(),
            sets,
            _pool: pool.take(),
        })
    }
}

/// An image [`blend`] writes: RGBA8, which every device can store to.
pub(crate) fn target_description(width: u32, height: u32) -> ImageDescription {
    ImageDescription {
        image_type: vk::ImageType::TYPE_2D,
        view_type: vk::ImageViewType::TYPE_2D,
        format: vk::Format::R8G8B8A8_UNORM,
        width,
        height,
        depth: 1,
        levels: 1,
        layers: 1,
        samples: 1,
        usage: gpu::USAGE_SHADER_WRITE,
        cube: false,
        components: vk::ComponentMapping::default(),
    }
}

/// An AppKit native base can be initialized inside the *same* synchronous
/// GPU submission as its DMA overlay blend. Staging buffers remain owned by
/// the caller until this operation has completed its GPU fence.
#[derive(Clone, Copy)]
pub(crate) enum StoreInit {
    Transparent,
    Upload(vk::Buffer),
    UploadRegion {
        buffer: vk::Buffer,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImportFailureKind {
    // No path through this import backend can represent this producer on the
    // current device. Other producers may still be supported.
    UnsupportedProducer,
    // Vulkan allocation, fd availability, descriptor pressure or a driver
    // error may recover; retry this producer on a future transaction.
    Retryable,
}

#[derive(Debug)]
pub(crate) struct ImportRefusal {
    pub kind: ImportFailureKind,
    pub reason: String,
    pub producer_view: usize,
}

fn import_failure_kind(gpu: &'static Gpu, picture: &Dmabuf, reason: &str) -> ImportFailureKind {
    let format = FORMATS.iter().find(|(code, _, _)| *code == picture.fourcc);
    let static_mismatch = reason.contains("ERROR_FORMAT_NOT_SUPPORTED")
        || reason.contains("ERROR_FEATURE_NOT_PRESENT")
        || gpu.dmabuf.is_none()
        || format.is_none()
        || picture.planes.first().is_none_or(|first| {
            picture
                .planes
                .iter()
                .any(|plane| !same_file(plane.fd.as_raw_fd(), first.fd.as_raw_fd()))
        })
        || format.is_some_and(|(_, format, _)| {
            crate::vulkan::instance().is_some_and(|instance| {
                !modifiers(instance, gpu.physical, *format).contains(&picture.modifier)
            })
        });
    if static_mismatch {
        ImportFailureKind::UnsupportedProducer
    } else {
        ImportFailureKind::Retryable
    }
}

/// Copy a retained source into a target and blend DMA overlays in order.
/// The caller owns any image/upload leases touched by this blend. The pass,
/// producer pictures and these leases retire together on the submission fence.
pub(crate) fn blend_with_store_init_owned<R: Send + 'static>(
    gpu: &'static Gpu,
    store: &GpuImage,
    target: &GpuImage,
    overlays: &[GpuOverlay],
    base: Option<StoreInit>,
    initialize_target: bool,
    retained: R,
) -> Result<Vec<ImportRefusal>, String> {
    // Never accept a partial scene: descriptor sets only cover MOST sources.
    check_overlay_capacity(overlays.len())?;
    let pass = lease_pass(gpu)?;
    prune(gpu);

    let mut refused = Vec::new();
    let mut placed = Vec::new();
    let mut uploads = Vec::new();
    for overlay in overlays {
        let picture = match &overlay.picture {
            GpuPicture::Dmabuf(picture) => picture,
            GpuPicture::Pixels(bgra) => {
                let width =
                    u32::try_from(overlay.rect.width).map_err(|_| "invalid overlay width")?;
                let height =
                    u32::try_from(overlay.rect.height).map_err(|_| "invalid overlay height")?;
                if width == 0
                    || height == 0
                    || bgra.len() % 4 != 0
                    || u64::from(width) * u64::from(height) != (bgra.len() / 4) as u64
                {
                    return Err("invalid BGRA overlay size".into());
                }
                let description = ImageDescription {
                    format: vk::Format::B8G8R8A8_UNORM,
                    usage: gpu::USAGE_SHADER_READ,
                    ..target_description(width, height)
                };
                let image = gpu::Guard::new(gpu.create_image(&description)?, move |image| {
                    gpu.destroy_image(image)
                });
                let staging =
                    gpu::Guard::new(gpu.create_buffer(bgra.len() as u64)?, move |buffer| {
                        gpu.destroy_buffer(buffer)
                    });
                // SAFETY: the fresh mapping and source both hold the full BGRA image.
                unsafe {
                    std::ptr::copy_nonoverlapping(bgra.as_ptr(), staging.contents, bgra.len())
                };
                placed.push((
                    overlay,
                    Source {
                        image: image.image,
                        view: image.view,
                        foreign: false,
                    },
                ));
                uploads.push((image, staging));
                continue;
            }
        };
        match import(gpu, picture) {
            Ok(source) => placed.push((overlay, source)),
            Err((kind, reason)) => {
                gpu::trace_once(format!(
                    "a dma-buf overlay was not imported ({kind:?}): {reason}"
                ));
                refused.push(ImportRefusal {
                    kind,
                    reason,
                    producer_view: overlay.view,
                });
            }
        }
    }
    let device = &gpu.device;
    for (at, (_, source)) in placed.iter().enumerate() {
        let sampled = [vk::DescriptorImageInfo::default()
            .sampler(pass.sampler)
            .image_view(source.view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let written = [vk::DescriptorImageInfo::default()
            .image_view(target.view)
            .image_layout(vk::ImageLayout::GENERAL)];
        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(pass.sets[at])
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&sampled),
            vk::WriteDescriptorSet::default()
                .dst_set(pass.sets[at])
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .image_info(&written),
        ];
        // SAFETY: the last blend waited for its submission, so no set is in
        // use.
        unsafe { device.update_descriptor_sets(&writes, &[]) };
    }
    let external = producers(gpu);
    let (width, height) = (store.width, store.height);
    let producer_leases = placed
        .iter()
        .filter_map(|(overlay, _)| match &overlay.picture {
            GpuPicture::Dmabuf(picture) => Some(Arc::clone(picture)),
            GpuPicture::Pixels(_) => None,
        })
        .collect::<Vec<_>>();
    gpu.one_shot_owned(
        (pass, producer_leases, retained, uploads),
        |device, command_buffer, resources| {
            let pass = &resources.0;
            // SAFETY: recording into the call's command buffer; the store and
            // target are in GENERAL from creation, and each imported image is
            // taken from its producer and handed back around its read.
            unsafe {
                for (image, staging) in &resources.3 {
                    let region = vk::BufferImageCopy::default()
                        .image_subresource(
                            vk::ImageSubresourceLayers::default()
                                .aspect_mask(vk::ImageAspectFlags::COLOR)
                                .layer_count(1),
                        )
                        .image_extent(vk::Extent3D {
                            width: image.width,
                            height: image.height,
                            depth: 1,
                        });
                    device.cmd_copy_buffer_to_image(
                        command_buffer,
                        staging.buffer,
                        image.image,
                        vk::ImageLayout::GENERAL,
                        &[region],
                    );
                    let sampled = vk::ImageMemoryBarrier::default()
                        .image(image.image)
                        .subresource_range(color_range())
                        .old_layout(vk::ImageLayout::GENERAL)
                        .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .dst_access_mask(vk::AccessFlags::SHADER_READ);
                    device.cmd_pipeline_barrier(
                        command_buffer,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &[sampled],
                    );
                }
                // A native scene's CPU base initialization and imported DMA
                // blend share one command buffer and one completed GPU fence.
                // A transfer-write -> transfer-read barrier below orders this
                // upload before the store-to-target blit.
                if let Some(init) = base {
                    match init {
                        StoreInit::Transparent => device.cmd_clear_color_image(
                            command_buffer,
                            store.image,
                            vk::ImageLayout::GENERAL,
                            &vk::ClearColorValue {
                                float32: [0.0, 0.0, 0.0, 0.0],
                            },
                            &[vk::ImageSubresourceRange {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                base_mip_level: 0,
                                level_count: 1,
                                base_array_layer: 0,
                                layer_count: 1,
                            }],
                        ),
                        StoreInit::UploadRegion {
                            buffer,
                            x,
                            y,
                            width,
                            height,
                        } => device.cmd_copy_buffer_to_image(
                            command_buffer,
                            buffer,
                            store.image,
                            vk::ImageLayout::GENERAL,
                            &[vk::BufferImageCopy::default()
                                .image_subresource(vk::ImageSubresourceLayers {
                                    aspect_mask: vk::ImageAspectFlags::COLOR,
                                    mip_level: 0,
                                    base_array_layer: 0,
                                    layer_count: 1,
                                })
                                .image_offset(vk::Offset3D {
                                    x: x as i32,
                                    y: y as i32,
                                    z: 0,
                                })
                                .image_extent(vk::Extent3D {
                                    width,
                                    height,
                                    depth: 1,
                                })],
                        ),
                        StoreInit::Upload(buffer) => device.cmd_copy_buffer_to_image(
                            command_buffer,
                            buffer,
                            store.image,
                            vk::ImageLayout::GENERAL,
                            &[vk::BufferImageCopy::default()
                                .image_subresource(vk::ImageSubresourceLayers {
                                    aspect_mask: vk::ImageAspectFlags::COLOR,
                                    mip_level: 0,
                                    base_array_layer: 0,
                                    layer_count: 1,
                                })
                                .image_extent(vk::Extent3D {
                                    width: store.width,
                                    height: store.height,
                                    depth: 1,
                                })],
                        ),
                    }
                }
                // Each later descriptor batch continues blending into the
                // already completed target; recopying the CPU store here
                // would erase all prior overlays.
                if initialize_target {
                    // The store's upload lands before the target copy.
                    general_barrier(
                        device,
                        command_buffer,
                        vk::PipelineStageFlags::ALL_COMMANDS,
                        vk::PipelineStageFlags::TRANSFER,
                        &[
                            (
                                store.image,
                                vk::AccessFlags::MEMORY_WRITE,
                                vk::AccessFlags::TRANSFER_READ,
                            ),
                            (
                                target.image,
                                vk::AccessFlags::empty(),
                                vk::AccessFlags::TRANSFER_WRITE,
                            ),
                        ],
                    );
                    let whole = vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    };
                    let corner = vk::Offset3D {
                        x: width as i32,
                        y: height as i32,
                        z: 1,
                    };
                    let region = vk::ImageBlit::default()
                        .src_subresource(whole)
                        .src_offsets([vk::Offset3D::default(), corner])
                        .dst_subresource(whole)
                        .dst_offsets([vk::Offset3D::default(), corner]);
                    device.cmd_blit_image(
                        command_buffer,
                        store.image,
                        vk::ImageLayout::GENERAL,
                        target.image,
                        vk::ImageLayout::GENERAL,
                        &[region],
                        vk::Filter::NEAREST,
                    );
                    general_barrier(
                        device,
                        command_buffer,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        &[(
                            target.image,
                            vk::AccessFlags::TRANSFER_WRITE,
                            vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE,
                        )],
                    );
                } else {
                    general_barrier(
                        device,
                        command_buffer,
                        vk::PipelineStageFlags::ALL_COMMANDS,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        &[(
                            target.image,
                            vk::AccessFlags::MEMORY_WRITE,
                            vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE,
                        )],
                    );
                }
                let foreign = || placed.iter().filter(|(_, source)| source.foreign);
                let acquire: Vec<_> = foreign()
                    .map(|(_, source)| ownership(source.image, external, gpu.queue_family, true))
                    .collect();
                device.cmd_pipeline_barrier(
                    command_buffer,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &acquire,
                );
                device.cmd_bind_pipeline(
                    command_buffer,
                    vk::PipelineBindPoint::COMPUTE,
                    pass.pipeline,
                );
                for (at, (overlay, _)) in placed.iter().enumerate() {
                    let rect = overlay.rect;
                    // The imported DMA allocation keeps its original dimensions
                    // and UV transform. Dispatch only the intersection with the
                    // destination: an offscreen 6K producer over a 160x120 window
                    // must not dispatch millions of out-of-bounds invocations.
                    let left = rect.x.max(0).min(i64::from(width));
                    let top = rect.y.max(0).min(i64::from(height));
                    let right = rect
                        .x
                        .saturating_add(rect.width)
                        .max(left)
                        .min(i64::from(width));
                    let bottom = rect
                        .y
                        .saturating_add(rect.height)
                        .max(top)
                        .min(i64::from(height));
                    let placement = Placement {
                        x: rect.x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
                        y: rect.y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
                        width: rect.width.clamp(0, i64::from(u32::MAX)) as u32,
                        height: rect.height.clamp(0, i64::from(u32::MAX)) as u32,
                        target_width: width,
                        target_height: height,
                        clip_x: left as i32,
                        clip_y: top as i32,
                        clip_width: (right - left) as u32,
                        clip_height: (bottom - top) as u32,
                        opacity: 1.0,
                        clear: false,
                        round_start: 0,
                        round_count: 0,
                        sampled_srgb: 0,
                    };
                    if placement.clip_width == 0 || placement.clip_height == 0 {
                        continue;
                    }
                    device.cmd_bind_descriptor_sets(
                        command_buffer,
                        vk::PipelineBindPoint::COMPUTE,
                        pass.pipeline_layout,
                        0,
                        &[pass.sets[at]],
                        &[],
                    );
                    device.cmd_push_constants(
                        command_buffer,
                        pass.pipeline_layout,
                        vk::ShaderStageFlags::COMPUTE,
                        0,
                        &placement.bytes(),
                    );
                    device.cmd_dispatch(
                        command_buffer,
                        placement.clip_width.div_ceil(GROUP),
                        placement.clip_height.div_ceil(GROUP),
                        1,
                    );
                    // Overlapping overlays blend in order.
                    general_barrier(
                        device,
                        command_buffer,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        &[(
                            target.image,
                            vk::AccessFlags::SHADER_WRITE,
                            vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE,
                        )],
                    );
                }
                let release: Vec<_> = foreign()
                    .map(|(_, source)| ownership(source.image, gpu.queue_family, external, false))
                    .collect();
                device.cmd_pipeline_barrier(
                    command_buffer,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &release,
                );
                // The swapchain blits the target next.
                general_barrier(
                    device,
                    command_buffer,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::PipelineStageFlags::TRANSFER,
                    &[(
                        target.image,
                        vk::AccessFlags::SHADER_WRITE,
                        vk::AccessFlags::TRANSFER_READ,
                    )],
                );
            }
        },
    )?;
    Ok(refused)
}

/// Destroy the imports whose pictures are gone. The last blend that used
/// them has finished: every blend waits for its own.
fn prune(gpu: &'static Gpu) {
    let mut imported = IMPORTED.lock().expect("imported dma-bufs");
    let (gone, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut *imported)
        .into_iter()
        .partition(|entry| std::ptr::eq(entry.gpu, gpu) && entry.picture.strong_count() == 0);
    *imported = kept;
    drop(imported);
    for entry in gone {
        entry.destroy();
    }
}

/// A barrier taking an imported image from its producer for sampling, or
/// giving it back. The producer keeps it in `GENERAL`.
fn ownership(
    image: vk::Image,
    from: u32,
    to: u32,
    acquire: bool,
) -> vk::ImageMemoryBarrier<'static> {
    let (old, new, source, target) = match acquire {
        true => (
            vk::ImageLayout::GENERAL,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            vk::AccessFlags::empty(),
            vk::AccessFlags::SHADER_READ,
        ),
        false => (
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            vk::ImageLayout::GENERAL,
            vk::AccessFlags::SHADER_READ,
            vk::AccessFlags::empty(),
        ),
    };
    vk::ImageMemoryBarrier::default()
        .old_layout(old)
        .new_layout(new)
        .src_access_mask(source)
        .dst_access_mask(target)
        .src_queue_family_index(from)
        .dst_queue_family_index(to)
        .image(image)
        .subresource_range(color_range())
}

/// # Safety
///
/// Recording into `command_buffer`; every image belongs to `device` and is
/// in `GENERAL`.
unsafe fn general_barrier(
    device: &ash::Device,
    command_buffer: vk::CommandBuffer,
    from: vk::PipelineStageFlags,
    to: vk::PipelineStageFlags,
    images: &[(vk::Image, vk::AccessFlags, vk::AccessFlags)],
) {
    let barriers: Vec<_> = images
        .iter()
        .map(|&(image, source, target)| {
            vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::GENERAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_access_mask(source)
                .dst_access_mask(target)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(image)
                .subresource_range(color_range())
        })
        .collect();
    // SAFETY: as the caller promises.
    unsafe {
        device.cmd_pipeline_barrier(
            command_buffer,
            from,
            to,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &barriers,
        )
    };
}

/// The pass, as SPIR-V. In GLSL:
///
/// ```glsl
/// layout(local_size_x = 8, local_size_y = 8) in;
/// layout(binding = 0) uniform sampler2D overlay;
/// layout(binding = 1, rgba8) uniform image2D target;
/// layout(push_constant) uniform Placement {
///     int x, y; uint width, height, target_width, target_height;
/// };
/// void main() {
///     uvec2 id = gl_GlobalInvocationID.xy;
///     ivec2 at = ivec2(x, y) + ivec2(id);
///     if (id.x < width && id.y < height && at.x >= 0 && at.y >= 0
///             && at.x < int(target_width) && at.y < int(target_height)) {
///         vec4 over = textureLod(overlay, (vec2(id) + 0.5) / vec2(width, height), 0.0);
///         vec4 under = imageLoad(target, at);
///         imageStore(target, at, over + under * (1.0 - over.a));
///     }
/// }
/// ```
pub(crate) fn shader() -> Vec<u32> {
    build_shader(false).expect("the overlay shader is well formed")
}

/// The scene shader additionally reads variable-length rounded masks. The
/// ordinary DMA-BUF overlay shader keeps the original two bindings.
///
/// It also takes `PICK_WORDS` more push constants. Where the placed width is
/// not 0, each pixel fetches the source pixel `coreanimation::source_pixel`
/// picks, in integers: a sampler rounds by the device's sub-texel precision.
pub(crate) fn scene_shader() -> Vec<u32> {
    build_shader(true).expect("the rounded scene shader is well formed")
}

/// The scene shader's push constants after its target origin.
pub(crate) const PICK_WORDS: usize = 6;

fn build_shader(scene: bool) -> Result<Vec<u32>, rspirv::dr::Error> {
    use spirv::{Decoration, StorageClass};
    let mut b = Builder::new();
    // SPIR-V 1.3 makes the StorageBuffer class core; Vulkan 1.1 is our floor.
    b.set_version(1, 3);
    b.capability(spirv::Capability::Shader);
    let glsl = b.ext_inst_import("GLSL.std.450");
    b.memory_model(spirv::AddressingModel::Logical, spirv::MemoryModel::GLSL450);

    let void = b.type_void();
    let boolean = b.type_bool();
    let uint = b.type_int(32, 0);
    let int = b.type_int(32, 1);
    let float = b.type_float(32, None);
    let uvec3 = b.type_vector(uint, 3);
    let ivec2 = b.type_vector(int, 2);
    let vec2 = b.type_vector(float, 2);
    let vec4 = b.type_vector(float, 4);
    let texture = b.type_image(
        float,
        spirv::Dim::Dim2D,
        0,
        0,
        0,
        1,
        spirv::ImageFormat::Unknown,
        None,
    );
    let sampled = b.type_sampled_image(texture);
    let storage = b.type_image(
        float,
        spirv::Dim::Dim2D,
        0,
        0,
        0,
        2,
        spirv::ImageFormat::Rgba8,
        None,
    );
    let sampled_pointer = b.type_pointer(None, StorageClass::UniformConstant, sampled);
    let storage_pointer = b.type_pointer(None, StorageClass::UniformConstant, storage);
    let overlay = b.variable(sampled_pointer, None, StorageClass::UniformConstant, None);
    let target = b.variable(storage_pointer, None, StorageClass::UniformConstant, None);
    let rounded = if scene {
        // A runtime array of pairs of vec4: (left,top,right,bottom) and
        // (radius,0,0,0). The GPU loop handles any number of ancestor masks.
        let array = b.type_runtime_array(vec4);
        b.decorate(array, Decoration::ArrayStride, [Operand::LiteralBit32(16)]);
        let block = b.type_struct([array]);
        b.decorate(block, Decoration::Block, []);
        b.member_decorate(block, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
        let ptr = b.type_pointer(None, StorageClass::StorageBuffer, block);
        let variable = b.variable(ptr, None, StorageClass::StorageBuffer, None);
        b.decorate(
            variable,
            Decoration::DescriptorSet,
            [Operand::LiteralBit32(0)],
        );
        b.decorate(variable, Decoration::Binding, [Operand::LiteralBit32(2)]);
        Some(variable)
    } else {
        None
    };
    let rounded_vec_pointer = if scene {
        Some(b.type_pointer(None, StorageClass::StorageBuffer, vec4))
    } else {
        None
    };
    for (variable, binding) in [(overlay, 0), (target, 1)] {
        b.decorate(
            variable,
            Decoration::DescriptorSet,
            [Operand::LiteralBit32(0)],
        );
        b.decorate(
            variable,
            Decoration::Binding,
            [Operand::LiteralBit32(binding)],
        );
    }

    let mut placement_types = vec![
        int, int, uint, uint, uint, uint, int, int, uint, uint, float, uint, uint, uint, uint,
    ];
    if scene {
        placement_types.extend_from_slice(&[int, int]);
        placement_types.extend_from_slice(&[uint; PICK_WORDS]);
    }
    let members = placement_types.len() as u32;
    let placement = b.type_struct(placement_types);
    b.decorate(placement, Decoration::Block, []);
    for member in 0..members {
        b.member_decorate(
            placement,
            member,
            Decoration::Offset,
            [Operand::LiteralBit32(member * 4)],
        );
    }
    let placement_pointer = b.type_pointer(None, StorageClass::PushConstant, placement);
    let placement = b.variable(placement_pointer, None, StorageClass::PushConstant, None);
    let int_pointer = b.type_pointer(None, StorageClass::PushConstant, int);
    let uint_pointer = b.type_pointer(None, StorageClass::PushConstant, uint);

    let id_pointer = b.type_pointer(None, StorageClass::Input, uvec3);
    let id = b.variable(id_pointer, None, StorageClass::Input, None);
    b.decorate(
        id,
        Decoration::BuiltIn,
        [Operand::BuiltIn(spirv::BuiltIn::GlobalInvocationId)],
    );

    let zero_int = b.constant_bit32(int, 0);
    let zero = b.constant_bit32(float, 0f32.to_bits());
    let half = b.constant_bit32(float, 0.5f32.to_bits());
    let one = b.constant_bit32(float, 1f32.to_bits());

    let function = b.type_function(void, []);
    let main = b.begin_function(void, None, spirv::FunctionControl::NONE, function)?;
    b.begin_block(None)?;
    let encoded_source = if scene {
        let ptr = b.type_pointer(None, StorageClass::Function, vec4);
        Some(b.variable(ptr, None, StorageClass::Function, None))
    } else {
        None
    };
    let (round_index, coverage) = if scene {
        let uint_var = b.type_pointer(None, StorageClass::Function, uint);
        let float_var = b.type_pointer(None, StorageClass::Function, float);
        (
            Some(b.variable(uint_var, None, StorageClass::Function, None)),
            Some(b.variable(float_var, None, StorageClass::Function, None)),
        )
    } else {
        (None, None)
    };
    let member = |b: &mut Builder, at: u32, pointer: u32, ty: u32| {
        let at = b.constant_bit32(int, at);
        let address = b.access_chain(pointer, None, placement, [at])?;
        b.load(ty, None, address, None, [])
    };
    let x = member(&mut b, 0, int_pointer, int)?;
    let y = member(&mut b, 1, int_pointer, int)?;
    let width = member(&mut b, 2, uint_pointer, uint)?;
    let height = member(&mut b, 3, uint_pointer, uint)?;
    let target_width = member(&mut b, 4, uint_pointer, uint)?;
    let target_height = member(&mut b, 5, uint_pointer, uint)?;
    let clip_x = member(&mut b, 6, int_pointer, int)?;
    let clip_y = member(&mut b, 7, int_pointer, int)?;
    let clip_width = member(&mut b, 8, uint_pointer, uint)?;
    let clip_height = member(&mut b, 9, uint_pointer, uint)?;
    let float_pointer = b.type_pointer(None, StorageClass::PushConstant, float);
    let opacity = member(&mut b, 10, float_pointer, float)?;
    let clear = member(&mut b, 11, uint_pointer, uint)?;
    let round_start = member(&mut b, 12, uint_pointer, uint)?;
    let round_count = member(&mut b, 13, uint_pointer, uint)?;
    let sampled_srgb = member(&mut b, 14, uint_pointer, uint)?;
    let target_origin = if scene {
        (
            member(&mut b, 15, int_pointer, int)?,
            member(&mut b, 16, int_pointer, int)?,
        )
    } else {
        (zero_int, zero_int)
    };
    let pick = if scene {
        let mut words = [0; PICK_WORDS];
        for (at, word) in words.iter_mut().enumerate() {
            *word = member(&mut b, 17 + at as u32, uint_pointer, uint)?;
        }
        Some(words)
    } else {
        None
    };
    let target_width = b.bitcast(int, None, target_width)?;
    let target_height = b.bitcast(int, None, target_height)?;
    let global = b.load(uvec3, None, id, None, [])?;
    let column = b.composite_extract(uint, None, global, [0])?;
    let row = b.composite_extract(uint, None, global, [1])?;
    let at_x = b.bitcast(int, None, column)?;
    let at_x = b.i_add(int, None, clip_x, at_x)?;
    let at_y = b.bitcast(int, None, row)?;
    let at_y = b.i_add(int, None, clip_y, at_y)?;
    let target_x = b.i_sub(int, None, at_x, target_origin.0)?;
    let target_y = b.i_sub(int, None, at_y, target_origin.1)?;
    let mut inside = b.u_less_than(boolean, None, column, clip_width)?;
    for condition in [
        b.u_less_than(boolean, None, row, clip_height)?,
        b.s_greater_than_equal(boolean, None, target_x, zero_int)?,
        b.s_greater_than_equal(boolean, None, target_y, zero_int)?,
        b.s_less_than(boolean, None, target_x, target_width)?,
        b.s_less_than(boolean, None, target_y, target_height)?,
    ] {
        inside = b.logical_and(boolean, None, inside, condition)?;
    }
    let body = b.id();
    let merge = b.id();
    b.selection_merge(merge, spirv::SelectionControl::NONE)?;
    b.branch_conditional(inside, body, merge, [])?;

    b.begin_block(Some(body))?;
    // The damaged-area clear uses this same storage image and deliberately
    // skips texture sampling. It does not need a separate Vulkan render pass.
    let zero_uint = b.constant_bit32(uint, 0);
    let is_clear = b.i_not_equal(boolean, None, clear, zero_uint)?;
    let clearing = b.id();
    let blending = b.id();
    let complete = b.id();
    b.selection_merge(complete, spirv::SelectionControl::NONE)?;
    b.branch_conditional(is_clear, clearing, blending, [])?;
    b.begin_block(Some(clearing))?;
    let at = b.composite_construct(ivec2, None, [target_x, target_y])?;
    let image = b.load(storage, None, target, None, [])?;
    let transparent = b.constant_composite(vec4, [zero, zero, zero, zero]);
    b.image_write(image, at, transparent, None, [])?;
    b.branch(complete)?;
    b.begin_block(Some(blending))?;
    let source_x = b.i_sub(int, None, at_x, x)?;
    let source_y = b.i_sub(int, None, at_y, y)?;
    let u = b.convert_s_to_f(float, None, source_x)?;
    let v = b.convert_s_to_f(float, None, source_y)?;
    let u = b.f_add(float, None, u, half)?;
    let v = b.f_add(float, None, v, half)?;
    let across = b.convert_u_to_f(float, None, width)?;
    let down = b.convert_u_to_f(float, None, height)?;
    let u = b.f_div(float, None, u, across)?;
    let v = b.f_div(float, None, v, down)?;
    let coordinate = b.composite_construct(vec2, None, [u, v])?;
    let loaded = b.load(sampled, None, overlay, None, [])?;
    let sample = |b: &mut Builder| {
        b.image_sample_explicit_lod(
            vec4,
            None,
            loaded,
            coordinate,
            spirv::ImageOperands::LOD,
            [Operand::IdRef(zero)],
        )
    };
    let over = match pick {
        Some(
            [
                source_width,
                source_height,
                placed_width,
                placed_height,
                crop_x,
                crop_y,
            ],
        ) => {
            let zero_uint = b.constant_bit32(uint, 0);
            let one_uint = b.constant_bit32(uint, 1);
            let two_uint = b.constant_bit32(uint, 2);
            let picking = b.i_not_equal(boolean, None, placed_width, zero_uint)?;
            let (fetching, sampling, picked) = (b.id(), b.id(), b.id());
            b.selection_merge(picked, spirv::SelectionControl::NONE)?;
            b.branch_conditional(picking, fetching, sampling, [])?;
            b.begin_block(Some(fetching))?;
            let pick = |b: &mut Builder, at: u32, crop: u32, count: u32, placed: u32| {
                let at = b.bitcast(uint, None, at)?;
                let at = b.i_add(uint, None, crop, at)?;
                let doubled = b.i_mul(uint, None, at, two_uint)?;
                let centre = b.i_add(uint, None, doubled, one_uint)?;
                let scaled = b.i_mul(uint, None, centre, count)?;
                let across = b.i_mul(uint, None, placed, two_uint)?;
                let index = b.u_div(uint, None, scaled, across)?;
                let last = b.i_sub(uint, None, count, one_uint)?;
                let index = b.ext_inst(
                    uint,
                    None,
                    glsl,
                    spirv::GlslStd450Op::UMin as u32,
                    [Operand::IdRef(index), Operand::IdRef(last)],
                )?;
                b.bitcast(int, None, index)
            };
            let from_x = pick(&mut b, source_x, crop_x, source_width, placed_width)?;
            let from_y = pick(&mut b, source_y, crop_y, source_height, placed_height)?;
            let from = b.composite_construct(ivec2, None, [from_x, from_y])?;
            let image = b.image(texture, None, loaded)?;
            let fetched = b.image_fetch(
                vec4,
                None,
                image,
                from,
                Some(spirv::ImageOperands::LOD),
                [Operand::IdRef(zero_int)],
            )?;
            b.branch(picked)?;
            b.begin_block(Some(sampling))?;
            let sampled = sample(&mut b)?;
            b.branch(picked)?;
            b.begin_block(Some(picked))?;
            b.phi(vec4, None, [(fetched, fetching), (sampled, sampling)])?
        }
        None => sample(&mut b)?,
    };
    // Vulkan sampled-image reads decode R8/B8G8R8A8_SRGB RGB to linear.
    // Rosemary's AppKit backing and RGBA8_UNORM scene accumulator currently
    // use display-referred (encoded) sRGB bytes for source-over composition.
    // Restore that encoding exactly once for explicitly sRGB Metal sources;
    // UNORM sources remain numerically unchanged. Alpha is never gamma-coded.
    let over = if let Some(encoded_source) = encoded_source {
        b.store(encoded_source, over, None, [])?;
        let zero_uint = b.constant_bit32(uint, 0);
        let nonzero = b.i_not_equal(boolean, None, sampled_srgb, zero_uint)?;
        let encode = b.id();
        let done = b.id();
        b.selection_merge(done, spirv::SelectionControl::NONE)?;
        b.branch_conditional(nonzero, encode, done, [])?;
        b.begin_block(Some(encode))?;
        let threshold = b.constant_bit32(float, 0.0031308f32.to_bits());
        let factor = b.constant_bit32(float, 12.92f32.to_bits());
        let offset = b.constant_bit32(float, 0.055f32.to_bits());
        let one055 = b.constant_bit32(float, 1.055f32.to_bits());
        let exponent = b.constant_bit32(float, (1.0f32 / 2.4).to_bits());
        let mut channels = Vec::with_capacity(4);
        for index in 0..3 {
            let input = b.composite_extract(float, None, over, [index])?;
            let low = b.f_mul(float, None, input, factor)?;
            let pow = b.ext_inst(
                float,
                None,
                glsl,
                26,
                [Operand::IdRef(input), Operand::IdRef(exponent)],
            )?;
            let high = b.f_mul(float, None, pow, one055)?;
            let high = b.f_sub(float, None, high, offset)?;
            let near_zero = b.f_ord_less_than_equal(boolean, None, input, threshold)?;
            let encoded = b.select(float, None, near_zero, low, high)?;
            channels.push(encoded);
        }
        channels.push(b.composite_extract(float, None, over, [3])?);
        let corrected = b.composite_construct(vec4, None, channels)?;
        b.store(encoded_source, corrected, None, [])?;
        b.branch(done)?;
        b.begin_block(Some(done))?;
        b.load(vec4, None, encoded_source, None, [])?
    } else {
        over
    };
    let over = b.vector_times_scalar(vec4, None, over, opacity)?;
    let over = if let (Some(buffer), Some(ptr), Some(index_var), Some(coverage_var)) =
        (rounded, rounded_vec_pointer, round_index, coverage)
    {
        let zero_uint = b.constant_bit32(uint, 0);
        let one_uint = b.constant_bit32(uint, 1);
        let two_uint = b.constant_bit32(uint, 2);
        let zero_int = b.constant_bit32(int, 0);
        b.store(index_var, zero_uint, None, [])?;
        b.store(coverage_var, one, None, [])?;
        let header = b.id();
        let body = b.id();
        let repeat = b.id();
        let end = b.id();
        b.branch(header)?;
        b.begin_block(Some(header))?;
        let index = b.load(uint, None, index_var, None, [])?;
        let inside = b.u_less_than(boolean, None, index, round_count)?;
        b.loop_merge(end, repeat, spirv::LoopControl::NONE, [])?;
        b.branch_conditional(inside, body, end, [])?;
        b.begin_block(Some(body))?;
        let offset = b.i_add(uint, None, round_start, index)?;
        let offset = b.i_mul(uint, None, offset, two_uint)?;
        let next = b.i_add(uint, None, offset, one_uint)?;
        let bounds_ptr = b.access_chain(ptr, None, buffer, [zero_int, offset])?;
        let params_ptr = b.access_chain(ptr, None, buffer, [zero_int, next])?;
        let bounds = b.load(vec4, None, bounds_ptr, None, [])?;
        let params = b.load(vec4, None, params_ptr, None, [])?;
        let left = b.composite_extract(float, None, bounds, [0])?;
        let top = b.composite_extract(float, None, bounds, [1])?;
        let right = b.composite_extract(float, None, bounds, [2])?;
        let bottom = b.composite_extract(float, None, bounds, [3])?;
        let radius = b.composite_extract(float, None, params, [0])?;
        let cx = b.convert_s_to_f(float, None, at_x)?;
        let cy = b.convert_s_to_f(float, None, at_y)?;
        let cx = b.f_add(float, None, cx, half)?;
        let cy = b.f_add(float, None, cy, half)?;
        let left_radius = b.f_add(float, None, left, radius)?;
        let right_radius = b.f_sub(float, None, right, radius)?;
        let top_radius = b.f_add(float, None, top, radius)?;
        let bottom_radius = b.f_sub(float, None, bottom, radius)?;
        let dx1 = b.f_sub(float, None, left_radius, cx)?;
        let dx2 = b.f_sub(float, None, cx, right_radius)?;
        let dy1 = b.f_sub(float, None, top_radius, cy)?;
        let dy2 = b.f_sub(float, None, cy, bottom_radius)?;
        let dx = b.ext_inst(
            float,
            None,
            glsl,
            40,
            [Operand::IdRef(dx1), Operand::IdRef(dx2)],
        )?;
        let dy = b.ext_inst(
            float,
            None,
            glsl,
            40,
            [Operand::IdRef(dy1), Operand::IdRef(dy2)],
        )?;
        let dx = b.ext_inst(
            float,
            None,
            glsl,
            40,
            [Operand::IdRef(dx), Operand::IdRef(zero)],
        )?;
        let dy = b.ext_inst(
            float,
            None,
            glsl,
            40,
            [Operand::IdRef(dy), Operand::IdRef(zero)],
        )?;
        let delta = b.composite_construct(vec2, None, [dx, dy])?;
        let distance = b.ext_inst(float, None, glsl, 66, [Operand::IdRef(delta)])?;
        // Match appkit::coreanimation::rounded_coverage in window pixels:
        // an unbounded radius and SQRT_2-wide fractional edge transition.
        let inv_sqrt2 = b.constant_bit32(float, std::f32::consts::FRAC_1_SQRT_2.to_bits());
        let cov = b.f_sub(float, None, radius, distance)?;
        let cov = b.f_mul(float, None, cov, inv_sqrt2)?;
        let cov = b.f_add(float, None, cov, half)?;
        let cov = b.ext_inst(
            float,
            None,
            glsl,
            43,
            [
                Operand::IdRef(cov),
                Operand::IdRef(zero),
                Operand::IdRef(one),
            ],
        )?;
        let two = b.constant_bit32(float, 2f32.to_bits());
        let width = b.f_sub(float, None, right, left)?;
        let half_width = b.f_div(float, None, width, two)?;
        let radius_fits = b.f_ord_less_than_equal(boolean, None, radius, half_width)?;
        let strip_left = b.f_sub(float, None, left_radius, one)?;
        let strip_right = b.f_add(float, None, right_radius, one)?;
        let past_left = b.f_ord_greater_than_equal(boolean, None, cx, strip_left)?;
        let before_right = b.f_ord_less_than_equal(boolean, None, cx, strip_right)?;
        let strip = b.logical_and(boolean, None, past_left, before_right)?;
        let strip = b.logical_and(boolean, None, radius_fits, strip)?;
        let vertical_center_band = b.f_ord_less_than_equal(boolean, None, dy, zero)?;
        let smaller_than_pixel = b.f_ord_less_than(boolean, None, radius, half)?;
        let full_strip = b.logical_or(boolean, None, strip, vertical_center_band)?;
        let fully_covered = b.logical_or(boolean, None, full_strip, smaller_than_pixel)?;
        let cov = b.select(float, None, fully_covered, one, cov)?;
        let aggregate = b.load(float, None, coverage_var, None, [])?;
        let aggregate = b.f_mul(float, None, aggregate, cov)?;
        b.store(coverage_var, aggregate, None, [])?;
        b.branch(repeat)?;
        b.begin_block(Some(repeat))?;
        let next = b.i_add(uint, None, index, one_uint)?;
        b.store(index_var, next, None, [])?;
        b.branch(header)?;
        b.begin_block(Some(end))?;
        let aggregate = b.load(float, None, coverage_var, None, [])?;
        b.vector_times_scalar(vec4, None, over, aggregate)?
    } else {
        over
    };
    let at = b.composite_construct(ivec2, None, [target_x, target_y])?;
    let image = b.load(storage, None, target, None, [])?;
    let under = b.image_read(vec4, None, image, at, None, [])?;
    let alpha = b.composite_extract(float, None, over, [3])?;
    let keep = b.f_sub(float, None, one, alpha)?;
    let under = b.vector_times_scalar(vec4, None, under, keep)?;
    let blended = b.f_add(vec4, None, over, under)?;
    b.image_write(image, at, blended, None, [])?;
    b.branch(complete)?;
    b.begin_block(Some(complete))?;
    b.branch(merge)?;

    b.begin_block(Some(merge))?;
    b.ret()?;
    b.end_function()?;
    b.entry_point(spirv::ExecutionModel::GLCompute, main, "main", [id]);
    b.execution_mode(main, spirv::ExecutionMode::LocalSize, [GROUP, GROUP, 1]);
    Ok(b.module().assemble())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_surface_buffer_shows_every_cpu_rewrite() {
        const SIDE: usize = 512;
        const REWRITES: u8 = 16;
        if std::env::var_os("ROSEMARY_TEST_VULKAN").is_none() {
            return;
        }
        let gpu = crate::vulkan::adapters().unwrap()[0].gpu().unwrap();
        use corefoundation::callbacks::Policy;
        use corefoundation::collections::{Number, new_dictionary, new_number};
        let entry = |name: &str, value: i64| {
            let key = corefoundation::base::interned_name(name) as usize;
            (key as _, new_number(Number::Integer(value)))
        };
        let properties = new_dictionary(
            &[
                entry("IOSurfaceWidth", SIDE as i64),
                entry("IOSurfaceHeight", SIDE as i64),
                entry("IOSurfaceBytesPerElement", 4),
                entry(
                    "IOSurfacePixelFormat",
                    i64::from(iosurface::PIXEL_FORMAT_BGRA),
                ),
            ],
            Policy::from_key_callbacks(),
            Policy::from_type_callbacks(),
            false,
        );
        // SAFETY: a dictionary of the properties a surface takes.
        let surface = unsafe { iosurface::IOSurfaceCreate(properties) };
        let Some(memory) = iosurface::gpu_picture(surface, Some) else {
            eprintln!("skipped: this host cannot share surface memory with a device");
            return;
        };
        let buffer = match surface_buffer(gpu, &memory) {
            Ok(buffer) => buffer,
            Err(error) => {
                eprintln!("skipped: {}", error.reason);
                return;
            }
        };
        let size = memory.bytes_per_row * SIDE as u64;
        let shown = gpu.create_buffer(size).unwrap();
        for shade in 1..=REWRITES {
            // SAFETY: the surface is locked while its `size` bytes are written,
            // and `shown` holds as many, which the finished copy wrote.
            let stale = unsafe {
                iosurface::IOSurfaceLock(surface, 0, std::ptr::null_mut());
                iosurface::IOSurfaceGetBaseAddress(surface)
                    .cast::<u8>()
                    .write_bytes(shade, size as usize);
                iosurface::IOSurfaceUnlock(surface, 0, std::ptr::null_mut());
                let region = vk::BufferCopy::default()
                    .src_offset(memory.offset)
                    .size(size);
                gpu.one_shot(|device, cb| {
                    device.cmd_copy_buffer(cb, buffer, shown.buffer, &[region])
                })
                .unwrap();
                std::slice::from_raw_parts(shown.contents, size as usize)
                    .iter()
                    .filter(|&&byte| byte != shade)
                    .count()
            };
            assert_eq!(stale, 0, "stale bytes after rewrite {shade}");
        }
        gpu.destroy_buffer(shown);
        // SAFETY: the test's own surface.
        unsafe { corefoundation::api::CFRelease(surface) };
    }

    #[test]
    fn overlay_modules_pass_spirv_validation_when_available() {
        for (name, words) in [("dma", shader()), ("scene", scene_shader())] {
            let file = std::env::temp_dir().join(format!(
                "rosemary-overlay-{}-{name}.spv",
                std::process::id()
            ));
            let bytes: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
            std::fs::write(&file, bytes).unwrap();
            let result = std::process::Command::new("spirv-val")
                .args(["--target-env", "vulkan1.3"])
                .arg(&file)
                .output();
            std::fs::remove_file(file).unwrap();
            match result {
                Ok(output) => {
                    assert!(
                        output.status.success(),
                        "{name}: {}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                    eprintln!("validated {name} overlay with spirv-val");
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    eprintln!("spirv-val unavailable; {name} validation skipped")
                }
                Err(error) => panic!("spirv-val failed: {error}"),
            }
        }
    }

    #[test]
    fn the_overlay_shader_is_one_compute_entry_point() {
        let words = shader();
        let module = rspirv::dr::load_words(&words).expect("SPIR-V that loads back");
        assert_eq!(module.entry_points.len(), 1);
        assert_eq!(words[0], spirv::MAGIC_NUMBER);
    }

    #[test]
    fn the_scene_shader_targets_a_version_with_core_storage_buffers() {
        let module = rspirv::dr::load_words(scene_shader()).expect("SPIR-V that loads back");
        let header = module.header.expect("a module header");
        assert!(header.version() >= (1, 3));
    }

    #[test]
    fn a_placement_is_laid_out_as_the_shader_reads_it() {
        let placement = Placement {
            x: -3,
            y: 4,
            width: 5,
            height: 6,
            target_width: 7,
            target_height: 8,
            clip_x: -2,
            clip_y: 5,
            clip_width: 3,
            clip_height: 4,
            opacity: 0.5,
            clear: false,
            round_start: 0,
            round_count: 0,
            sampled_srgb: 0,
        };
        let bytes = placement.bytes();
        assert_eq!(&bytes[0..4], &(-3i32).to_ne_bytes());
        assert_eq!(&bytes[20..24], &8u32.to_ne_bytes());
        assert_eq!(&bytes[24..28], &(-2i32).to_ne_bytes());
        assert_eq!(&bytes[40..44], &0.5f32.to_ne_bytes());
        assert_eq!(&bytes[56..60], &0u32.to_ne_bytes());
    }

    /// Two windows on the same GPU must not share a descriptor set while the
    /// first one's GPU command is still in flight. The second checkout must
    /// succeed without waiting for the first lease to return its pass.
    #[test]
    fn independent_overlay_pass_leases_do_not_hold_registry_across_gpu_waits() {
        if std::env::var_os("ROSEMARY_TEST_VULKAN").is_none() {
            return;
        }
        let gpu = crate::vulkan::adapters()
            .unwrap()
            .first()
            .unwrap()
            .gpu()
            .unwrap();
        let first = lease_pass(gpu).expect("first window descriptor resources");
        let original_set = first.sets[0];
        let second = std::thread::spawn(move || {
            let leased = lease_pass(gpu).expect("independent second window descriptor resources");
            leased.sets[0]
        })
        .join()
        .unwrap();
        assert_ne!(
            original_set, second,
            "one window reused a descriptor set still leased by another window"
        );
    }
}
