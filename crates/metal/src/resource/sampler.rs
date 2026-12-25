use std::sync::Mutex;

use super::*;

pub(crate) struct SamplerState {
    pub argument: crate::argument::Token,
    pub gpu: &'static Gpu,
    pub sampler: vk::Sampler,
    descriptor: SamplerDescriptor,
    /// This sampler with other LOD clamps, by the clamps' bits: what the
    /// `lodMinClamp:lodMaxClamp:` setters bound it with, each owned.
    clamped: Mutex<Vec<([u32; 2], usize)>>,
}

impl SamplerState {
    /// `receiver`, whose state this is, with its LOD range replaced. Nil when
    /// the device cannot make one.
    pub(crate) fn with_clamps(&self, receiver: Id, min: f32, max: f32) -> Id {
        let own = &self.descriptor;
        if own.lod_min_clamp == min && own.lod_max_clamp == max {
            return receiver;
        }
        let key = [min.to_bits(), max.to_bits()];
        let mut clamped = self.clamped.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, made)) = clamped.iter().find(|(clamps, _)| *clamps == key) {
            return *made as Id;
        }
        let made = new_sampler(
            self.gpu,
            &SamplerDescriptor {
                lod_min_clamp: min,
                lod_max_clamp: max,
                ..*own
            },
        );
        if !made.is_null() {
            clamped.push((key, made as usize));
        }
        made
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SamplerDescriptor {
    pub support_argument_buffers: bool,
    pub min_filter: u64,
    pub mag_filter: u64,
    pub mip_filter: u64,
    pub address: [u64; 3],
    pub max_anisotropy: u64,
    pub compare_function: u64,
    pub lod_min_clamp: f32,
    pub lod_max_clamp: f32,
    pub normalized_coordinates: bool,
    pub border_color: u64,
}

pub(crate) fn filter(metal: u64) -> vk::Filter {
    match metal {
        1 => vk::Filter::LINEAR,
        _ => vk::Filter::NEAREST,
    }
}

pub(super) fn mip_mode(metal: u64) -> vk::SamplerMipmapMode {
    match metal {
        2 => vk::SamplerMipmapMode::LINEAR,
        _ => vk::SamplerMipmapMode::NEAREST,
    }
}

pub(super) fn address_mode(metal: u64) -> vk::SamplerAddressMode {
    match metal {
        1 => vk::SamplerAddressMode::MIRROR_CLAMP_TO_EDGE,
        2 => vk::SamplerAddressMode::REPEAT,
        3 => vk::SamplerAddressMode::MIRRORED_REPEAT,
        // MTLSamplerAddressModeClampToZero has no Vulkan address mode; a
        // transparent-black border is the same result for a colour texture.
        4 | 5 => vk::SamplerAddressMode::CLAMP_TO_BORDER,
        _ => vk::SamplerAddressMode::CLAMP_TO_EDGE,
    }
}

pub(crate) fn compare_op(metal: u64) -> vk::CompareOp {
    match metal {
        0 => vk::CompareOp::NEVER,
        1 => vk::CompareOp::LESS,
        2 => vk::CompareOp::EQUAL,
        3 => vk::CompareOp::LESS_OR_EQUAL,
        4 => vk::CompareOp::GREATER,
        5 => vk::CompareOp::NOT_EQUAL,
        6 => vk::CompareOp::GREATER_OR_EQUAL,
        _ => vk::CompareOp::ALWAYS,
    }
}

pub(crate) fn new_sampler(gpu: &'static Gpu, descriptor: &SamplerDescriptor) -> Id {
    match create(gpu, descriptor) {
        Some(sampler) => object::make(
            c"RosemaryMTLSamplerState",
            SamplerState {
                gpu,
                sampler,
                argument: Default::default(),
                descriptor: *descriptor,
                clamped: Mutex::default(),
            },
        ),
        None => std::ptr::null_mut(),
    }
}

/// The sampler a shader's `constexpr sampler` describes, made on first use.
/// Null when the device cannot make it, which binds as an unbound sampler.
pub(crate) fn inline(gpu: &Gpu, sampler: &metal_translate::ir::InlineSampler) -> vk::Sampler {
    let mut made = gpu
        .inline_samplers
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *made.entry(*sampler).or_insert_with(|| {
        let descriptor = SamplerDescriptor {
            support_argument_buffers: false,
            min_filter: sampler.min_filter.into(),
            mag_filter: sampler.mag_filter.into(),
            mip_filter: sampler.mip_filter.into(),
            address: sampler.address.map(u64::from),
            max_anisotropy: sampler.max_anisotropy.into(),
            compare_function: sampler.compare_function.into(),
            lod_min_clamp: f32::from_bits(sampler.lod_min_clamp),
            lod_max_clamp: f32::from_bits(sampler.lod_max_clamp),
            normalized_coordinates: sampler.normalized_coordinates,
            border_color: sampler.border_color.into(),
        };
        create(gpu, &descriptor).unwrap_or(vk::Sampler::null())
    })
}

fn create(gpu: &Gpu, descriptor: &SamplerDescriptor) -> Option<vk::Sampler> {
    let border = match descriptor.border_color {
        1 => vk::BorderColor::FLOAT_OPAQUE_BLACK,
        2 => vk::BorderColor::FLOAT_OPAQUE_WHITE,
        _ => vk::BorderColor::FLOAT_TRANSPARENT_BLACK,
    };
    let anisotropy = descriptor.max_anisotropy.clamp(1, 16) as f32;
    let address = descriptor.address.map(address_mode);
    // Mirror-clamp is the one Metal wrap mode Vulkan makes conditional, and
    // no other mode is close enough to stand in for it: clamping instead
    // would mirror nothing and repeating would not clamp.
    if !gpu.sampler_mirror_clamp_to_edge
        && address.contains(&vk::SamplerAddressMode::MIRROR_CLAMP_TO_EDGE)
    {
        gpu::trace_once(
            "rejecting a sampler using MTLSamplerAddressModeMirrorClampToEdge: the Vulkan \
             device has neither the samplerMirrorClampToEdge feature nor \
             VK_KHR_sampler_mirror_clamp_to_edge",
        );
        return None;
    }
    // Vulkan's unnormalized coordinates sample level zero only, and say so
    // with a zero LOD range.
    let (min_lod, max_lod) = match descriptor.normalized_coordinates {
        false => (0.0, 0.0),
        // Metal's "not mipmapped" samples level zero whatever the texture
        // has; Vulkan spells that as a zero LOD clamp.
        true if descriptor.mip_filter == 0 => (descriptor.lod_min_clamp, 0.25),
        true => (descriptor.lod_min_clamp, descriptor.lod_max_clamp),
    };
    let info = vk::SamplerCreateInfo::default()
        .mag_filter(filter(descriptor.mag_filter))
        .min_filter(filter(descriptor.min_filter))
        .mipmap_mode(mip_mode(descriptor.mip_filter))
        .address_mode_u(address[0])
        .address_mode_v(address[1])
        .address_mode_w(address[2])
        .anisotropy_enable(anisotropy > 1.0)
        .max_anisotropy(anisotropy)
        .compare_enable(descriptor.compare_function != 0)
        .compare_op(compare_op(descriptor.compare_function))
        .min_lod(min_lod)
        .max_lod(max_lod)
        .border_color(border)
        .unnormalized_coordinates(!descriptor.normalized_coordinates);
    // SAFETY: a well-formed create info on this live device.
    match unsafe { gpu.device.create_sampler(&info, None) } {
        Ok(sampler) => Some(sampler),
        Err(error) => {
            gpu::trace(format!("vkCreateSampler failed with {error:?}"));
            None
        }
    }
}

pub(super) unsafe extern "C" fn sampler_descriptor_init(receiver: Id, _sel: Sel) -> Id {
    // SAFETY: a freshly allocated sampler descriptor.
    *unsafe { object::body::<SamplerDescriptor>(receiver) } = SamplerDescriptor::default();
    receiver
}

pub(super) unsafe extern "C" fn supports_arguments(receiver: Id, _: Sel) -> bool {
    unsafe { object::body_ref::<SamplerDescriptor>(receiver) }.support_argument_buffers
}

pub(super) unsafe extern "C" fn set_support_arguments(receiver: Id, _: Sel, value: bool) {
    unsafe { object::body::<SamplerDescriptor>(receiver) }.support_argument_buffers = value;
}

pub(super) unsafe extern "C" fn set_sampler_value(receiver: Id, sel: Sel, value: u64) {
    // SAFETY: a sampler descriptor of this crate's.
    let descriptor = unsafe { object::body::<SamplerDescriptor>(receiver) };
    // SAFETY: a selector the runtime owns.
    match unsafe { std::ffi::CStr::from_ptr(sel) }.to_bytes() {
        b"setMinFilter:" => descriptor.min_filter = value,
        b"setMagFilter:" => descriptor.mag_filter = value,
        b"setMipFilter:" => descriptor.mip_filter = value,
        b"setSAddressMode:" => descriptor.address[0] = value,
        b"setTAddressMode:" => descriptor.address[1] = value,
        b"setRAddressMode:" => descriptor.address[2] = value,
        b"setMaxAnisotropy:" => descriptor.max_anisotropy = value,
        b"setCompareFunction:" => descriptor.compare_function = value,
        b"setBorderColor:" => descriptor.border_color = value,
        b"setNormalizedCoordinates:" => descriptor.normalized_coordinates = value & 0xff != 0,
        _ => unreachable!("only registered sampler setters reach this method"),
    }
}

pub(super) unsafe extern "C" fn set_sampler_clamp(receiver: Id, sel: Sel, value: f32) {
    // SAFETY: a sampler descriptor of this crate's.
    let descriptor = unsafe { object::body::<SamplerDescriptor>(receiver) };
    // SAFETY: a selector the runtime owns.
    match unsafe { std::ffi::CStr::from_ptr(sel) }.to_bytes() {
        b"setLodMinClamp:" => descriptor.lod_min_clamp = value,
        b"setLodMaxClamp:" => descriptor.lod_max_clamp = value,
        _ => unreachable!("only registered clamp setters reach this method"),
    }
}

/// `-[MTLSamplerState dealloc]`.
///
/// An encoder which bound this sampler retained it, and releases it when its
/// submission retires, so the last reference to go is never one the device is
/// still reading.
pub(super) unsafe extern "C" fn sampler_state_dealloc(receiver: Id, _sel: Sel) {
    // SAFETY: a sampler state of this crate's.
    unsafe { object::body_ref::<SamplerState>(receiver) }
        .argument
        .unregister();
    let state = unsafe { object::body::<SamplerState>(receiver) };
    let clamped = std::mem::take(&mut state.clamped);
    for (_, made) in clamped.into_inner().unwrap_or_else(|e| e.into_inner()) {
        objc::arc::release(made as Id);
    }
    if !leaking() {
        // SAFETY: the last reference is gone, so nothing can bind it again.
        unsafe {
            state.gpu.device.destroy_sampler(
                std::mem::replace(&mut state.sampler, vk::Sampler::null()),
                None,
            )
        };
    }
    objc::arc::finalize(receiver);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_clamp_to_edge_is_the_conditional_address_mode() {
        // The rejection in `new_sampler` recognises the mode by this value,
        // so the two must agree on which Metal wrap needs the feature.
        assert_eq!(
            address_mode(1),
            vk::SamplerAddressMode::MIRROR_CLAMP_TO_EDGE
        );
        for metal in [0, 2, 3, 4, 5, 6] {
            assert_ne!(
                address_mode(metal),
                vk::SamplerAddressMode::MIRROR_CLAMP_TO_EDGE
            );
        }
    }
}
