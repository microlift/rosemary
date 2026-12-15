use std::sync::LazyLock;

use super::*;

/// A surface format to present in.
///
/// Prefer matching the channel order of default CAMetalLayer drawables and
/// carrying display-encoded pixels in the surface's sRGB nonlinear color space.
pub(super) fn choose_format(formats: &[vk::SurfaceFormatKHR]) -> Option<vk::SurfaceFormatKHR> {
    let wanted = |format: vk::Format| {
        formats.iter().copied().find(|candidate| {
            candidate.format == format && candidate.color_space == vk::ColorSpaceKHR::SRGB_NONLINEAR
        })
    };
    wanted(vk::Format::B8G8R8A8_UNORM)
        .or_else(|| wanted(vk::Format::R8G8B8A8_UNORM))
        .or_else(|| formats.first().copied())
}

/// Prefer low-latency, tear-free presentation where the surface supports it.
///
/// `FIFO` is required by Vulkan, so it is the safe fallback even if a broken
/// implementation returns an empty list.
pub(super) fn choose_present_mode(modes: &[vk::PresentModeKHR]) -> vk::PresentModeKHR {
    static USER_PRESENTATION_MODE: LazyLock<Option<vk::PresentModeKHR>> = LazyLock::new(|| {
        match std::env::var("ROSEMARY_METAL_PRESENTATION_MODE").as_deref() {
            Ok("immediate") => Some(vk::PresentModeKHR::IMMEDIATE),
            Ok("mailbox") => Some(vk::PresentModeKHR::MAILBOX),
            Ok("fifo") => Some(vk::PresentModeKHR::FIFO),
            Ok("fifo_relaxed") => Some(vk::PresentModeKHR::FIFO_RELAXED),
            Ok(other) => {
                eprintln!(
                    "rosemary: invalid metal presentation mode {other} - ignoring and using default."
                );
                None
            }
            Err(_) => None,
        }
    });

    let mode = pick_present_mode(*USER_PRESENTATION_MODE, modes);
    if let Some(wanted) = *USER_PRESENTATION_MODE
        && mode != wanted
    {
        eprintln!(
            "rosemary: tried to use user specified presentation mode {wanted:?} but the compositor didn't support it. falling back to {mode:?}."
        );
    }
    mode
}

/// The mode `requested` names, or `MAILBOX` when nothing is requested, where
/// the surface offers it.
///
/// A `MAILBOX` that was asked for by name and is missing falls back to
/// `IMMEDIATE` before `FIFO`: the request says "do not wait for vblank", and
/// `FIFO` is exactly that wait. Some surfaces offer `IMMEDIATE` but no
/// `MAILBOX` (X11 on the NVIDIA driver, for one), and there the request used
/// to end up vsynced. Without a request, the default `MAILBOX` still falls
/// back to the tear-free `FIFO`.
pub(super) fn pick_present_mode(
    requested: Option<vk::PresentModeKHR>,
    modes: &[vk::PresentModeKHR],
) -> vk::PresentModeKHR {
    let wanted = requested.unwrap_or(vk::PresentModeKHR::MAILBOX);
    if modes.contains(&wanted) {
        return wanted;
    }
    if requested == Some(vk::PresentModeKHR::MAILBOX)
        && modes.contains(&vk::PresentModeKHR::IMMEDIATE)
    {
        return vk::PresentModeKHR::IMMEDIATE;
    }
    vk::PresentModeKHR::FIFO
}

/// Match DXVK's Presenter::pickImageCount: IMMEDIATE uses the surface
/// minimum, and queued modes request one more, subject to the WSI maximum.
/// Rosemary does not expose DXVK's separate caller-requested image count.
pub(super) fn desired_image_count(mode: vk::PresentModeKHR, minimum: u32, maximum: u32) -> u32 {
    // DXVK Presenter::pickImageCount: IMMEDIATE needs no extra queued image.
    let requested = if mode == vk::PresentModeKHR::IMMEDIATE {
        minimum
    } else {
        minimum.saturating_add(1)
    };
    if maximum == 0 {
        requested
    } else {
        requested.min(maximum)
    }
}

/// `OPAQUE` where the surface offers it, which is what a game's window is -
/// unless the window's corners are to be `see_through`, which takes
/// `PRE_MULTIPLIED` wherever it is offered.
pub(super) fn composite_alpha(
    capabilities: &vk::SurfaceCapabilitiesKHR,
    see_through: bool,
) -> vk::CompositeAlphaFlagsKHR {
    let wanted = see_through.then_some(vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED);
    for candidate in wanted.into_iter().chain([
        vk::CompositeAlphaFlagsKHR::OPAQUE,
        vk::CompositeAlphaFlagsKHR::INHERIT,
        vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED,
        vk::CompositeAlphaFlagsKHR::POST_MULTIPLIED,
    ]) {
        if capabilities.supported_composite_alpha.contains(candidate) {
            return candidate;
        }
    }
    vk::CompositeAlphaFlagsKHR::OPAQUE
}

/// A view's frame as two offsets into an image of `extent`, clipped to it.
///
/// A view may hang off the edge of its window - AppKit clips it to the
/// superview - and a blit whose destination leaves the image is invalid
/// rather than clipped, so the clipping happens here. `None` is a frame
/// wholly outside the window, which has no pixels to blit rather than a
/// rectangle to blit into: a scrolled-away view is the ordinary way to get
/// one, and Vulkan has no empty blit region.
pub(super) fn clamp(
    frame: &appkit::view::Frame,
    extent: vk::Extent2D,
) -> Option<[vk::Offset3D; 2]> {
    let allowed = appkit::window::presentation_clip(frame.window);
    clamp_to(frame, extent, allowed)
}

/// The intersection of the layer rectangle, the physical image and the
/// accepted AppKit logical window. Keep the original Frame so source_of()
/// samples the original texels instead of stretching a cropped image.
pub(super) fn clamp_to(
    frame: &appkit::view::Frame,
    extent: vk::Extent2D,
    allowed: Option<sdl3::Rect>,
) -> Option<[vk::Offset3D; 2]> {
    let clip = allowed.unwrap_or(sdl3::Rect {
        x: 0,
        y: 0,
        w: extent.width as i32,
        h: extent.height as i32,
    });
    let x0 = clip.x.clamp(0, extent.width as i32);
    let y0 = clip.y.clamp(0, extent.height as i32);
    let x1 = clip.x.saturating_add(clip.w).clamp(x0, extent.width as i32);
    let y1 = clip
        .y
        .saturating_add(clip.h)
        .clamp(y0, extent.height as i32);
    let left = frame.x.clamp(x0, x1);
    let top = frame.y.clamp(y0, y1);
    let right = frame.x.saturating_add(frame.width as i32).clamp(x0, x1);
    let bottom = frame.y.saturating_add(frame.height as i32).clamp(y0, y1);
    (right > left && bottom > top).then_some([
        vk::Offset3D {
            x: left,
            y: top,
            z: 0,
        },
        vk::Offset3D {
            x: right,
            y: bottom,
            z: 1,
        },
    ])
}

/// Physical swapchain bounds intersected with the logical NSWindow.
/// The accumulator may contain DMA-BUF overlay pixels beyond this area;
/// only this region is transferred into the final presented image.
pub(super) fn logical_image_clip(
    window: sdl3::Window,
    extent: vk::Extent2D,
) -> Option<[vk::Offset3D; 2]> {
    let full = appkit::view::Frame {
        window,
        x: 0,
        y: 0,
        width: extent.width,
        height: extent.height,
        window_width: extent.width,
        window_height: extent.height,
    };
    clamp(&full, extent)
}

/// The part of a `width` by `height` source, which is scaled over the whole
/// of `frame`, that lands on `into`, a rectangle of window pixels inside
/// `frame`.
pub(super) fn source_of(
    into: [vk::Offset3D; 2],
    frame: &appkit::view::Frame,
    (width, height): (u32, u32),
) -> [vk::Offset3D; 2] {
    let scale_x = f64::from(width.max(1)) / f64::from(frame.width.max(1));
    let scale_y = f64::from(height.max(1)) / f64::from(frame.height.max(1));
    let map = |at: vk::Offset3D| vk::Offset3D {
        x: (f64::from(at.x - frame.x) * scale_x).round() as i32,
        y: (f64::from(at.y - frame.y) * scale_y).round() as i32,
        z: at.z,
    };
    [map(into[0]), map(into[1])]
}

/// Where a layer covering its window goes in an image of `extent`, and the
/// part of a `source`-sized drawable that lands there.
pub(super) fn direct_blit_to(
    frame: &appkit::view::Frame,
    extent: vk::Extent2D,
    allowed: Option<sdl3::Rect>,
    source: (u32, u32),
) -> Option<([vk::Offset3D; 2], [vk::Offset3D; 2])> {
    // The frame and clip are in window pixels; the image may not be yet.
    let sx = f64::from(extent.width) / f64::from(frame.window_width.max(1));
    let sy = f64::from(extent.height) / f64::from(frame.window_height.max(1));
    let x = |v: i32| (f64::from(v) * sx).round() as i32;
    let y = |v: i32| (f64::from(v) * sy).round() as i32;
    let scaled = appkit::view::Frame {
        window: frame.window,
        x: x(frame.x),
        y: y(frame.y),
        width: (x(frame.x.saturating_add(frame.width as i32)) - x(frame.x)).max(0) as u32,
        height: (y(frame.y.saturating_add(frame.height as i32)) - y(frame.y)).max(0) as u32,
        window_width: extent.width,
        window_height: extent.height,
    };
    let allowed = allowed.map(|clip| sdl3::Rect {
        x: x(clip.x),
        y: y(clip.y),
        w: x(clip.x.saturating_add(clip.w)) - x(clip.x),
        h: y(clip.y.saturating_add(clip.h)) - y(clip.y),
    });
    let into = clamp_to(&scaled, extent, allowed)?;
    Some((source_of(into, &scaled, source), into))
}

/// One colour mip level, which is all any image here has.
pub(super) fn whole_color() -> vk::ImageSubresourceLayers {
    vk::ImageSubresourceLayers {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        mip_level: 0,
        base_array_layer: 0,
        layer_count: 1,
    }
}

fn display_8bit(format: vk::Format) -> bool {
    matches!(
        format,
        vk::Format::B8G8R8A8_UNORM
            | vk::Format::B8G8R8A8_SRGB
            | vk::Format::R8G8B8A8_UNORM
            | vk::Format::R8G8B8A8_SRGB
    )
}

/// Image copies preserve display-encoded texels across sRGB and UNORM twins.
/// Scaling, flipping and channel swizzles still need a blit.
pub(super) fn copy_extent(
    source_format: vk::Format,
    from: [vk::Offset3D; 2],
    target_format: vk::Format,
    to: [vk::Offset3D; 2],
) -> Option<vk::Extent3D> {
    let dimensions = |[a, b]: [vk::Offset3D; 2]| {
        Some((
            b.x.checked_sub(a.x)?,
            b.y.checked_sub(a.y)?,
            b.z.checked_sub(a.z)?,
        ))
    };
    let (width, height, depth) = dimensions(from)?;
    let same_texel_layout = source_format == target_format
        || (display_8bit(source_format) && gpu::srgb_twin(source_format) == Some(target_format));
    if !same_texel_layout
        || dimensions(to) != Some((width, height, depth))
        || width <= 0
        || height <= 0
        || depth != 1
    {
        return None;
    }
    Some(vk::Extent3D {
        width: width as u32,
        height: height as u32,
        depth: 1,
    })
}

/// # Safety
///
/// Recording into `command_buffer`, with both images belonging to `device`
/// and in the layouts named. The images are distinct single-sample 2D colour
/// images with transfer source and destination usage, respectively.
pub(super) unsafe fn copy_or_blit(
    device: &ash::Device,
    command_buffer: vk::CommandBuffer,
    source: (vk::Image, vk::Format),
    from: [vk::Offset3D; 2],
    target: (vk::Image, vk::Format),
    target_layout: vk::ImageLayout,
    to: [vk::Offset3D; 2],
) {
    if let Some(extent) = copy_extent(source.1, from, target.1, to) {
        let region = vk::ImageCopy::default()
            .src_subresource(whole_color())
            .src_offset(from[0])
            .dst_subresource(whole_color())
            .dst_offset(to[0])
            .extent(extent);
        unsafe {
            device.cmd_copy_image(
                command_buffer,
                source.0,
                vk::ImageLayout::GENERAL,
                target.0,
                target_layout,
                &[region],
            );
        }
        crate::stats::count(crate::stats::Counter::PresentImageCopies);
    } else {
        unsafe {
            blit(
                device,
                command_buffer,
                source.0,
                from,
                target.0,
                target_layout,
                to,
            )
        };
    }
}

/// A source rectangle and the destination rectangle it lands on.
pub(super) type TransferRects = ([vk::Offset3D; 2], [vk::Offset3D; 2]);

/// The intermediate encoding a display transfer goes through, if any. A
/// blit decodes sRGB inputs and encodes sRGB outputs, so when only one image
/// is sRGB and a copy cannot be used, scale or swizzle into the target's
/// twin first and let the copy carry the encoded texels across.
pub(super) fn display_scratch_format(
    source: vk::Format,
    from: [vk::Offset3D; 2],
    target: vk::Format,
    to: [vk::Offset3D; 2],
) -> Option<vk::Format> {
    // FIXME (ACCURACY): a surface without an 8-bit format (10-bit, half
    // float) still gets a plain blit, which decodes an sRGB source to linear
    // values that are then shown as if display-encoded, darkening midtones.
    let needed = display_8bit(source)
        && display_8bit(target)
        && gpu::is_srgb(source) != gpu::is_srgb(target)
        && copy_extent(source, from, target, to).is_none();
    needed.then(|| gpu::srgb_twin(target).expect("8-bit display format has an sRGB twin"))
}

/// Where each visible part of a layer lands in an image of `extent`, and the
/// part of `source` that fills it.
pub(super) fn layer_transfers(
    source: PresentSource,
    frame: &appkit::view::Frame,
    regions: Option<&[Region]>,
    extent: vk::Extent2D,
) -> Vec<TransferRects> {
    let parts: Vec<appkit::view::Frame> = match regions {
        Some(regions) => regions
            .iter()
            .map(|region| appkit::view::Frame {
                x: region.x,
                y: region.y,
                width: region.width.max(0) as u32,
                height: region.height.max(0) as u32,
                ..*frame
            })
            .collect(),
        None => vec![*frame],
    };
    parts
        .iter()
        .filter_map(|part| clamp(part, extent))
        .map(|into| (source_of(into, frame, (source.width, source.height)), into))
        .collect()
}

impl Swapchain {
    /// # Safety
    ///
    /// The distinct images belong to this device and have transfer usage.
    /// The source is in GENERAL, and the destination offsets describe a
    /// nonempty, non-inverted rectangle within `self.extent`.
    pub(super) unsafe fn transfer_for_display(
        &mut self,
        command_buffer: vk::CommandBuffer,
        source: (vk::Image, vk::Format),
        from: [vk::Offset3D; 2],
        target: (vk::Image, vk::Format),
        target_layout: vk::ImageLayout,
        to: [vk::Offset3D; 2],
    ) -> Result<(), String> {
        let (source, from) = match display_scratch_format(source.1, from, target.1, to) {
            Some(format) => {
                let scratch = self.display_blit_scratch(format)?;
                let device = &self.gpu.device;
                let layout = vk::ImageLayout::GENERAL;
                // SAFETY: this queue serializes use of the shared scratch image.
                unsafe {
                    barrier(
                        device,
                        command_buffer,
                        scratch,
                        layout,
                        layout,
                        vk::AccessFlags::TRANSFER_READ | vk::AccessFlags::TRANSFER_WRITE,
                        vk::AccessFlags::TRANSFER_WRITE,
                    );
                    blit(device, command_buffer, source.0, from, scratch, layout, to);
                    barrier(
                        device,
                        command_buffer,
                        scratch,
                        layout,
                        layout,
                        vk::AccessFlags::TRANSFER_WRITE,
                        vk::AccessFlags::TRANSFER_READ,
                    );
                }
                ((scratch, format), to)
            }
            None => (source, from),
        };
        // SAFETY: layouts, distinct images and the contained regions are
        // guaranteed by the caller or the scratch allocation above.
        unsafe {
            copy_or_blit(
                &self.gpu.device,
                command_buffer,
                source,
                from,
                target,
                target_layout,
                to,
            );
        }
        Ok(())
    }

    /// Allocate the scratch image a later `transfer_for_display` with these
    /// arguments needs, while a failure can still abandon the frame cheaply.
    pub(super) fn reserve_display_scratch(
        &mut self,
        source: vk::Format,
        from: [vk::Offset3D; 2],
        target: vk::Format,
        to: [vk::Offset3D; 2],
    ) -> Result<(), String> {
        if let Some(format) = display_scratch_format(source, from, target, to) {
            self.display_blit_scratch(format)?;
        }
        Ok(())
    }

    fn display_blit_scratch(&mut self, format: vk::Format) -> Result<vk::Image, String> {
        if let Some(lease) = self
            .display_blit_images
            .iter()
            .find(|image| image.format == format)
        {
            return Ok(lease.image.image);
        }
        let lease = BackingImageLease::create_for_window(
            self.gpu,
            self.window,
            &ImageDescription {
                image_type: vk::ImageType::TYPE_2D,
                view_type: vk::ImageViewType::TYPE_2D,
                format,
                width: self.extent.width,
                height: self.extent.height,
                depth: 1,
                levels: 1,
                layers: 1,
                samples: 1,
                usage: gpu::USAGE_SHADER_READ,
                cube: false,
                components: vk::ComponentMapping::default(),
            },
        )?;
        let image = lease.image.image;
        self.display_blit_images.push(lease);
        Ok(image)
    }

    /// # Safety
    ///
    /// Both images are distinct transfer images in GENERAL on this GPU.
    pub(super) unsafe fn record_layer_transfer(
        &mut self,
        command_buffer: vk::CommandBuffer,
        source: PresentSource,
        transfers: &[TransferRects],
        target: (vk::Image, vk::Format),
    ) -> Result<(), String> {
        for &(from, into) in transfers {
            // SAFETY: layer_transfers clamps to the frame and swapchain extent.
            unsafe {
                self.transfer_for_display(
                    command_buffer,
                    (source.image, source.format),
                    from,
                    target,
                    vk::ImageLayout::GENERAL,
                    into,
                )?;
            }
        }
        Ok(())
    }
}

/// # Safety
///
/// Recording into `command_buffer`, with both images belonging to `device`
/// and in the layouts named.
pub(super) unsafe fn blit(
    device: &ash::Device,
    command_buffer: vk::CommandBuffer,
    source: vk::Image,
    from: [vk::Offset3D; 2],
    target: vk::Image,
    target_layout: vk::ImageLayout,
    to: [vk::Offset3D; 2],
) {
    let region = vk::ImageBlit::default()
        .src_subresource(whole_color())
        .src_offsets(from)
        .dst_subresource(whole_color())
        .dst_offsets(to);
    // Linear, because a drawable is not always the size of the rectangle it
    // lands in: a layer whose `drawableSize` disagrees with its view is
    // scaled here rather than rejected, which is what Core Animation does
    // with a layer's `contentsGravity` left at its default.
    unsafe {
        device.cmd_blit_image(
            command_buffer,
            source,
            vk::ImageLayout::GENERAL,
            target,
            target_layout,
            &[region],
            vk::Filter::LINEAR,
        )
    };
}

/// # Safety
///
/// Recording into `command_buffer`, with `image` belonging to `device`.
pub(super) unsafe fn barrier(
    device: &ash::Device,
    command_buffer: vk::CommandBuffer,
    image: vk::Image,
    from: vk::ImageLayout,
    to: vk::ImageLayout,
    source_access: vk::AccessFlags,
    target_access: vk::AccessFlags,
) {
    let barrier = vk::ImageMemoryBarrier::default()
        .old_layout(from)
        .new_layout(to)
        .src_access_mask(source_access)
        .dst_access_mask(target_access)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        });
    unsafe {
        device.cmd_pipeline_barrier(
            command_buffer,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::TRANSFER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[barrier],
        )
    };
}

/// Put a freshly acquired swapchain image where a blit can write it.
///
/// From `UNDEFINED` rather than from `PRESENT_SRC_KHR`: whatever the image
/// held is the frame before last and every pixel of it is about to be
/// overwritten, and discarding it is what lets a tiler avoid reloading the
/// old contents.
///
/// # Safety
///
/// As [`barrier`].
pub(super) unsafe fn transition_to_transfer_dst(
    device: &ash::Device,
    command_buffer: vk::CommandBuffer,
    image: vk::Image,
) {
    unsafe {
        barrier(
            device,
            command_buffer,
            image,
            vk::ImageLayout::UNDEFINED,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::AccessFlags::empty(),
            vk::AccessFlags::TRANSFER_WRITE,
        )
    };
}

/// Make writes performed by the guest submission visible to the following
/// presentation command buffer's transfer read.
///
/// # Safety
///
/// As [`barrier`].
pub(super) unsafe fn prepare_source(
    device: &ash::Device,
    command_buffer: vk::CommandBuffer,
    image: vk::Image,
) {
    let barrier = vk::ImageMemoryBarrier::default()
        .old_layout(vk::ImageLayout::GENERAL)
        .new_layout(vk::ImageLayout::GENERAL)
        .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
        .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        });
    unsafe {
        device.cmd_pipeline_barrier(
            command_buffer,
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::PipelineStageFlags::TRANSFER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[barrier],
        )
    };
}

/// # Safety
///
/// As [`barrier`].
pub(super) unsafe fn transition_to_present(
    device: &ash::Device,
    command_buffer: vk::CommandBuffer,
    image: vk::Image,
) {
    unsafe {
        barrier(
            device,
            command_buffer,
            image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::PRESENT_SRC_KHR,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::empty(),
        )
    };
}
