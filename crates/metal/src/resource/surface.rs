//! Textures over an `IOSurface`: `-newTextureWithDescriptor:iosurface:plane:`.
//!
//! On a Mac the surface's memory is the texture's. A Vulkan image cannot alias
//! shared memory on every host, so the textures of one surface share an image
//! kept in step with it where Metal programs already synchronize:
//!
//! - a command buffer that uses the image copies the surface in when it is
//!   committed, if someone else has written the surface since;
//! - one that writes the image copies it out when it completes, before its
//!   completion handlers run.
//!
//! FIXME (ACCURACY): a reader ordered only by an event the command buffer
//! signals can see the surface before the copy out, and the copy out advances
//! the surface's seed, which a Mac's GPU writes do not.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, Weak};

use corefoundation::api::{CFRelease, CFRetain};
use corefoundation::base::CFTypeRef;
use iosurface::{
    IOSurfaceGetBaseAddress, IOSurfaceGetBytesPerElement, IOSurfaceGetBytesPerRow,
    IOSurfaceGetElementHeight, IOSurfaceGetElementWidth, IOSurfaceGetHeight, IOSurfaceGetID,
    IOSurfaceGetSeed, IOSurfaceGetWidth, IOSurfaceLock, IOSurfaceUnlock,
};

use super::*;
use crate::constants::MTL_TEXTURE_TYPE_2D;

/// `kIOSurfaceLockReadOnly`.
const LOCK_READ_ONLY: u32 = 1;

/// The image every texture of one surface on one device is a view of.
pub(crate) struct SurfaceImage {
    gpu: &'static Gpu,
    pub(super) image: GpuImage,
    /// What the image was made for, as `MTLTextureUsage`.
    usage: u64,
    /// Retained.
    surface: usize,
    id: u32,
    bytes_per_row: usize,
    /// The surface's seed when the image last held its contents.
    seen: Mutex<Option<u32>>,
}

type Images = HashMap<(usize, u32), Weak<SurfaceImage>>;

static IMAGES: LazyLock<Mutex<Images>> = LazyLock::new(Mutex::default);

impl Drop for SurfaceImage {
    fn drop(&mut self) {
        let key = (std::ptr::from_ref(self.gpu) as usize, self.id);
        let mut images = IMAGES.lock().unwrap_or_else(|e| e.into_inner());
        // Another image may have taken the place of this one already.
        if images
            .get(&key)
            .is_some_and(|image| image.strong_count() == 0)
        {
            images.remove(&key);
        }
        drop(images);
        if !leaking() {
            self.gpu
                .destroy_image(std::mem::replace(&mut self.image, GpuImage::none()));
        }
        // SAFETY: the reference taken when the image was made.
        unsafe { CFRelease(self.surface()) };
    }
}

impl SurfaceImage {
    pub(super) fn surface(&self) -> CFTypeRef {
        self.surface as CFTypeRef
    }

    /// The image of `surface`, made for the first texture of it.
    fn of(
        gpu: &'static Gpu,
        surface: CFTypeRef,
        descriptor: &TextureDescriptor,
    ) -> Result<Arc<Self>, String> {
        let mut description = texture::image_description(descriptor).ok_or_else(|| {
            format!(
                "no Vulkan form for MTLPixelFormat {}",
                descriptor.pixel_format
            )
        })?;
        // SAFETY: the caller checked that this is a surface.
        let (element, width, height, bytes_per_row, id) = unsafe {
            (
                [
                    IOSurfaceGetBytesPerElement(surface),
                    IOSurfaceGetElementWidth(surface),
                    IOSurfaceGetElementHeight(surface),
                ],
                IOSurfaceGetWidth(surface),
                IOSurfaceGetHeight(surface),
                IOSurfaceGetBytesPerRow(surface),
                IOSurfaceGetID(surface),
            )
        };
        let texel = gpu::texel_size(description.format) as usize;
        if element != [texel, 1, 1] || gpu::block_extent(description.format) != (1, 1) {
            return Err(format!(
                "MTLPixelFormat {} over a surface of {element:?} elements",
                descriptor.pixel_format
            ));
        }
        if (description.width as usize, description.height as usize) != (width, height)
            || !bytes_per_row.is_multiple_of(texel)
        {
            return Err(format!(
                "a {}x{} texture of a {width}x{height} surface with {bytes_per_row} bytes a row",
                description.width, description.height
            ));
        }
        if descriptor.texture_type != MTL_TEXTURE_TYPE_2D
            || description.levels != 1
            || descriptor.sample_count > 1
        {
            return Err("a surface has one plain two-dimensional level".to_owned());
        }
        let key = (std::ptr::from_ref(gpu) as usize, id);
        let mut images = IMAGES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(image) = images.get(&key).and_then(Weak::upgrade) {
            drop(images);
            return match descriptor.usage & !image.usage {
                0 => Ok(image),
                missing => Err(format!(
                    "usage {missing:#x} of a surface whose image was made without it"
                )),
            };
        }
        // The next texture of this surface may be of the sRGB twin, or used
        // for something else. An sRGB format is never a storage format.
        if gpu::is_srgb(description.format) {
            description.format = gpu::srgb_twin(description.format).unwrap_or(description.format);
        }
        description.components = Default::default();
        let wanted = descriptor.usage
            | gpu::USAGE_SHADER_READ
            | gpu::USAGE_RENDER_TARGET
            | gpu::USAGE_PIXEL_FORMAT_VIEW;
        let mut made = Err(String::new());
        for usage in [wanted | gpu::USAGE_SHADER_WRITE, wanted] {
            description.usage = usage;
            made = gpu.create_image(&description);
            if made.is_ok() {
                break;
            }
        }
        let image = Arc::new(Self {
            gpu,
            image: made?,
            usage: description.usage,
            // SAFETY: a live surface; released when the image goes.
            surface: unsafe { CFRetain(surface) } as usize,
            id,
            bytes_per_row,
            seen: Mutex::new(None),
        });
        images.insert(key, Arc::downgrade(&image));
        Ok(image)
    }

    fn texel(&self) -> usize {
        gpu::texel_size(self.image.format) as usize
    }

    fn size(&self) -> (usize, usize) {
        (self.image.width as usize, self.image.height as usize)
    }

    /// Bring the image up to date ahead of the next submission, if the
    /// surface was written by anyone but this image.
    pub(crate) fn refresh(&self) -> Result<(), String> {
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: a surface this image retains.
        if *seen == Some(unsafe { IOSurfaceGetSeed(self.surface()) }) {
            return Ok(());
        }
        let (width, height) = self.size();
        let mut pixels = vec![0; width * self.texel() * height];
        let seed = self.read([0, 0], [width, height], &mut pixels, width * self.texel());
        let copy = self.whole();
        let alignment = (self.texel() as u64).next_multiple_of(16);
        self.gpu.defer(|gpu, batch| {
            let (buffer, offset) = batch.stage(gpu, &pixels, alignment)?;
            batch.touch_image(gpu, self.image.image);
            // SAFETY: recording into the batch, which the batch lock gives this
            // thread alone; the image is in GENERAL from creation.
            unsafe {
                gpu.device.cmd_copy_buffer_to_image(
                    batch.command_buffer(),
                    buffer,
                    self.image.image,
                    vk::ImageLayout::GENERAL,
                    &[copy.buffer_offset(offset)],
                )
            };
            Ok(())
        })?;
        *seen = Some(seed);
        Ok(())
    }

    /// A tightly packed copy of the whole image.
    fn whole(&self) -> vk::BufferImageCopy {
        vk::BufferImageCopy::default()
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: self.image.aspect,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(vk::Extent3D {
                width: self.image.width,
                height: self.image.height,
                depth: 1,
            })
    }

    /// Record a copy of the image into memory [`Self::publish`] reads. The
    /// caller made the image's writes available to the whole device.
    pub(crate) fn record_copy_out(
        &self,
        command_buffer: vk::CommandBuffer,
    ) -> Result<GpuBuffer, String> {
        let (width, height) = self.size();
        let staging = self
            .gpu
            .acquire_staging_buffer((width * self.texel() * height) as u64)?;
        // SAFETY: recording outside a render pass; the submission keeps the
        // image and the staging memory until it completes.
        unsafe {
            self.gpu.device.cmd_copy_image_to_buffer(
                command_buffer,
                self.image.image,
                vk::ImageLayout::GENERAL,
                staging.buffer,
                &[self.whole()],
            )
        };
        Ok(staging)
    }

    /// Write what [`Self::record_copy_out`] copied to the surface.
    pub(crate) fn publish(&self, staging: &GpuBuffer) {
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        let (width, height) = self.size();
        let row = width * self.texel();
        // SAFETY: the copy completed into `row * height` coherent bytes.
        let pixels = unsafe { std::slice::from_raw_parts(staging.contents, row * height) };
        *seen = Some(self.write([0, 0], [width, height], pixels, row));
    }

    /// `(surface address, bytes a row)` of the region's row `y`.
    fn row(&self, base: *mut u8, origin: [usize; 2], y: usize) -> *mut u8 {
        base.wrapping_add((origin[1] + y) * self.bytes_per_row + origin[0] * self.texel())
    }

    /// Copy a region of the surface, which the caller checked is inside it,
    /// into rows `stride` apart. Answers the seed it was read at.
    pub(super) fn read(
        &self,
        origin: [usize; 2],
        size: [usize; 2],
        to: &mut [u8],
        stride: usize,
    ) -> u32 {
        let mut seed = 0;
        let length = size[0] * self.texel();
        // SAFETY: a surface this image retains, mapped while it lives.
        unsafe {
            IOSurfaceLock(self.surface(), LOCK_READ_ONLY, &mut seed);
            let base = IOSurfaceGetBaseAddress(self.surface()).cast::<u8>();
            for (y, row) in to.chunks_mut(stride).take(size[1]).enumerate() {
                std::ptr::copy_nonoverlapping(
                    self.row(base, origin, y),
                    row[..length].as_mut_ptr(),
                    length,
                );
            }
            IOSurfaceUnlock(self.surface(), LOCK_READ_ONLY, std::ptr::null_mut());
        }
        seed
    }

    /// Copy rows `stride` apart into a region of the surface, which the
    /// caller checked is inside it. Answers the seed after the write.
    pub(super) fn write(
        &self,
        origin: [usize; 2],
        size: [usize; 2],
        from: &[u8],
        stride: usize,
    ) -> u32 {
        let mut seed = 0;
        let length = size[0] * self.texel();
        // SAFETY: as in `read`.
        unsafe {
            IOSurfaceLock(self.surface(), 0, std::ptr::null_mut());
            let base = IOSurfaceGetBaseAddress(self.surface()).cast::<u8>();
            for (y, row) in from.chunks(stride).take(size[1]).enumerate() {
                std::ptr::copy_nonoverlapping(
                    row[..length].as_ptr(),
                    self.row(base, origin, y),
                    length,
                );
            }
            IOSurfaceUnlock(self.surface(), 0, &mut seed);
        }
        seed
    }
}

/// The surface image a texture, or the texture a view sees into, is of.
pub(crate) fn of_texture(texture: Id) -> Option<Arc<SurfaceImage>> {
    // SAFETY: a texture of this crate's; a view retains the one it sees into.
    let mut body = unsafe { object::body_ref::<Texture>(texture) };
    if !body.parent.is_null() {
        body = unsafe { object::body_ref::<Texture>(body.parent) };
    }
    body.surface.clone()
}

/// Whether any surface has an image, so that a commit in a program that uses
/// none need not look for one.
pub(crate) fn any() -> bool {
    !IMAGES.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
}

/// `-newTextureWithDescriptor:iosurface:plane:`.
pub(crate) unsafe extern "C" fn new_surface_texture(
    receiver: Id,
    _sel: Sel,
    descriptor: Id,
    surface: CFTypeRef,
    plane: u64,
) -> Id {
    const WHAT: &str = "newTextureWithDescriptor:iosurface:plane:";
    let Some(gpu) = crate::gpu_of(receiver) else {
        return std::ptr::null_mut();
    };
    if descriptor.is_null() || !iosurface::is_surface(surface) || plane != 0 {
        gpu::trace(format!("{WHAT} refused plane {plane} of {surface:p}"));
        return std::ptr::null_mut();
    }
    // SAFETY: `MTLTextureDescriptor` is this crate's class.
    let descriptor = *unsafe { object::body::<TextureDescriptor>(descriptor) };
    let made = SurfaceImage::of(gpu, surface, &descriptor).and_then(|shared| {
        let view = gpu.create_texture_view(
            &shared.image,
            gpu::pixel_format(descriptor.pixel_format),
            vk::ImageViewType::TYPE_2D,
            0..1,
            0..1,
            gpu::pixel_format_components(descriptor.pixel_format),
            gpu::shader_aspect(descriptor.pixel_format),
        )?;
        Ok((shared, view))
    });
    match made {
        Ok((shared, view)) => texture::of_surface(gpu, descriptor, view, shared),
        Err(reason) => {
            gpu::trace(format!("{WHAT} failed: {reason}"));
            std::ptr::null_mut()
        }
    }
}

/// `-[MTLTexture iosurface]`.
pub(super) unsafe extern "C" fn texture_surface(receiver: Id, _sel: Sel) -> CFTypeRef {
    of_texture(receiver).map_or(std::ptr::null(), |image| image.surface())
}
