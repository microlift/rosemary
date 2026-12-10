use super::*;

// Each setter below notes the call on the guest's thread; the methods of
// [`Encoder`] under them are what the recorder runs.

pub(super) const COMPUTE: usize = 0;

pub(super) const VERTEX: usize = 1;

pub(super) const FRAGMENT: usize = 2;

pub(super) unsafe extern "C" fn set_compute_pipeline(receiver: Id, _sel: Sel, pipeline: Id) {
    // SAFETY: an encoder of this crate's.
    let encoder = unsafe { EncoderHandle::of(receiver) };
    encoder.keep(pipeline);
    if !pipeline.is_null() {
        // SAFETY: only a pipeline of this crate's is ever set.
        encoder.record_indirect_here(
            &unsafe { object::body_ref::<ComputePipeline>(pipeline) }.layouts,
        );
    }
    encoder.call(move |encoder| encoder.compute_pipeline = pipeline);
}

pub(super) unsafe extern "C" fn set_render_pipeline(receiver: Id, _sel: Sel, pipeline: Id) {
    // SAFETY: an encoder of this crate's.
    unsafe { EncoderHandle::of(receiver) }.set_render_pipeline(pipeline);
}

pub(super) unsafe extern "C" fn set_depth_stencil_state(receiver: Id, _sel: Sel, state: Id) {
    // SAFETY: an encoder of this crate's.
    unsafe { EncoderHandle::of(receiver) }.set_depth_stencil(state);
}

pub(super) unsafe extern "C" fn set_buffer<const STAGE: usize>(
    receiver: Id,
    _sel: Sel,
    buffer: Id,
    offset: u64,
    index: u64,
) {
    // SAFETY: an encoder of this crate's.
    unsafe { EncoderHandle::of(receiver) }.set_buffer(STAGE, index, buffer, offset);
}

/// `-setBytes:length:atIndex:` and its per-stage spellings.
///
/// Metal's small inline constants, which have no `MTLBuffer` of their own. The
/// bytes are copied into the command buffer's upload chunks, which outlive the
/// recording exactly as a bound buffer does. Metal's own limit is four
/// kilobytes; a larger one is refused rather than quietly turned into an
/// allocation the guest never asked for.
///
/// A game calls this for nearly every draw, so it must not make an object: a
/// whole `MTLBuffer` here was a heap lock, a `VkBuffer`, a memory bind and two
/// trips through the Objective-C runtime's global retain table per call.
pub(super) unsafe extern "C" fn set_bytes<const STAGE: usize>(
    receiver: Id,
    _sel: Sel,
    bytes: *const u8,
    length: u64,
    index: u64,
) {
    const LIMIT: u64 = 4096;
    // SAFETY: an encoder of this crate's.
    let encoder = unsafe { EncoderHandle::of(receiver) };
    if bytes.is_null() || length == 0 || length > LIMIT {
        gpu::trace(format!("setBytes:length:atIndex: refused {length} byte(s)"));
        return;
    }
    stats::count(Counter::SetBytesCalls);
    stats::add(Counter::SetBytesBytes, length);
    // SAFETY: the guest promised `length` readable bytes.
    let source = unsafe { std::slice::from_raw_parts(bytes, length as usize) };
    let Some(copy) = encoder.upload(source) else {
        return;
    };
    encoder.forget_buffer(STAGE, index);
    encoder.emit(Op::SetUpload {
        stage: STAGE as u8,
        index: index.min(u64::from(u32::MAX)) as u32,
        buffer: copy.0,
        offset: copy.1,
        length: length as u32,
    });
}

pub(super) unsafe extern "C" fn set_buffer_offset<const STAGE: usize>(
    receiver: Id,
    _sel: Sel,
    offset: u64,
    index: u64,
) {
    // SAFETY: an encoder of this crate's.
    unsafe { EncoderHandle::of(receiver) }.set_buffer_offset(STAGE, index, offset);
}

pub(super) unsafe extern "C" fn set_texture<const STAGE: usize>(
    receiver: Id,
    _sel: Sel,
    texture: Id,
    index: u64,
) {
    // SAFETY: an encoder of this crate's.
    unsafe { EncoderHandle::of(receiver) }.set_texture(STAGE, index, texture);
}

/// `-waitForFence:`, `-useResource:` and `-useHeap:` and their forms with
/// stages: an encoder reads what earlier work wrote through a resource it
/// does not name, so it waits for all the work before it. A compute encoder
/// already does.
pub(super) unsafe extern "C" fn order_after_earlier_passes(receiver: Id, _sel: Sel) {
    // SAFETY: an encoder of this crate's.
    unsafe { EncoderHandle::of(receiver) }.call(|encoder| match encoder.kind {
        // A blit's copies wait as they are recorded, so this one waits now.
        Kind::Blit => {
            if encoder.command().flush_hazards() {
                encoder.copy_accesses.clear();
            }
        }
        Kind::Compute | Kind::Render => encoder.writes_elsewhere = true,
    });
}

pub(super) unsafe extern "C" fn set_sampler<const STAGE: usize>(
    receiver: Id,
    _sel: Sel,
    sampler: Id,
    index: u64,
) {
    // SAFETY: an encoder of this crate's.
    unsafe { EncoderHandle::of(receiver) }.set_sampler(STAGE, index, sampler);
}

/// `-setSamplerState:lodMinClamp:lodMaxClamp:atIndex:` and its per-stage
/// spellings.
pub(super) unsafe extern "C" fn set_sampler_clamped<const STAGE: usize>(
    receiver: Id,
    sel: Sel,
    sampler: Id,
    min: f32,
    max: f32,
    index: u64,
) {
    let sampler = match sampler.is_null() {
        true => sampler,
        // SAFETY: a sampler state of this crate's, which only this crate makes.
        false => {
            unsafe { object::body_ref::<SamplerState>(sampler) }.with_clamps(sampler, min, max)
        }
    };
    // SAFETY: the plain setter's own arguments.
    unsafe { set_sampler::<STAGE>(receiver, sel, sampler, index) };
}

pub(super) unsafe extern "C" fn set_stencil_reference(receiver: Id, _sel: Sel, value: u32) {
    // SAFETY: an encoder of this crate's.
    unsafe { EncoderHandle::of(receiver) }.emit(Op::SetStencilReference(value));
}

/// The raster states a draw's pipeline variant is chosen by. One function
/// each rather than one which reads the selector's name: a game sets them
/// for nearly every draw.
macro_rules! raster_setter {
    ($name:ident, $op:ident, $field:ident) => {
        pub(super) unsafe extern "C" fn $name(receiver: Id, _sel: Sel, value: u64) {
            // SAFETY: an encoder of this crate's.
            unsafe { EncoderHandle::of(receiver) }.emit(Op::$op(value));
        }

        impl Encoder {
            pub(super) fn $name(&mut self, value: u64) {
                if self.$field != value {
                    self.$field = value;
                    self.variant_stale = true;
                }
            }
        }
    };
}

raster_setter!(set_cull_mode, SetCullMode, cull_mode);
raster_setter!(set_front_facing_winding, SetWinding, winding);
raster_setter!(set_triangle_fill_mode, SetFillMode, fill_mode);
raster_setter!(set_depth_clip_mode, SetDepthClip, depth_clip);

pub(super) unsafe extern "C" fn set_depth_bias(
    receiver: Id,
    _sel: Sel,
    bias: f32,
    slope_scale: f32,
    clamp: f32,
) {
    // SAFETY: an encoder of this crate's.
    unsafe { EncoderHandle::of(receiver) }.emit(Op::SetDepthBias(DepthBias {
        bias,
        slope_scale,
        clamp,
    }));
}

pub(super) unsafe extern "C" fn set_blend_color(
    receiver: Id,
    _sel: Sel,
    red: f32,
    green: f32,
    blue: f32,
    alpha: f32,
) {
    // SAFETY: an encoder of this crate's.
    unsafe { EncoderHandle::of(receiver) }.call(move |encoder| {
        let command = encoder.command();
        // SAFETY: recording into this command buffer.
        unsafe {
            command
                .gpu
                .device
                .cmd_set_blend_constants(command.command_buffer, &[red, green, blue, alpha])
        };
    });
}

/// `-setBuffers:offsets:withRange:` and its per-stage spellings: one
/// `-setBuffer:offset:atIndex:` per element of the range.
pub(super) unsafe extern "C" fn set_buffers<const STAGE: usize>(
    receiver: Id,
    sel: Sel,
    buffers: *const Id,
    offsets: *const u64,
    range: NsRange,
) {
    if buffers.is_null() || offsets.is_null() {
        return;
    }
    for at in 0..range.length as usize {
        // SAFETY: the guest passed `range.length` buffers and offsets.
        let (buffer, offset) = unsafe { (*buffers.add(at), *offsets.add(at)) };
        unsafe { set_buffer::<STAGE>(receiver, sel, buffer, offset, range.location + at as u64) };
    }
}

/// `-setTextures:withRange:` and its per-stage spellings.
pub(super) unsafe extern "C" fn set_textures<const STAGE: usize>(
    receiver: Id,
    sel: Sel,
    textures: *const Id,
    range: NsRange,
) {
    if textures.is_null() {
        return;
    }
    for at in 0..range.length as usize {
        // SAFETY: the guest passed `range.length` textures.
        let texture = unsafe { *textures.add(at) };
        unsafe { set_texture::<STAGE>(receiver, sel, texture, range.location + at as u64) };
    }
}

/// `-setSamplerStates:withRange:` and its per-stage spellings.
pub(super) unsafe extern "C" fn set_samplers<const STAGE: usize>(
    receiver: Id,
    sel: Sel,
    samplers: *const Id,
    range: NsRange,
) {
    if samplers.is_null() {
        return;
    }
    for at in 0..range.length as usize {
        // SAFETY: the guest passed `range.length` samplers.
        let sampler = unsafe { *samplers.add(at) };
        unsafe { set_sampler::<STAGE>(receiver, sel, sampler, range.location + at as u64) };
    }
}

/// `-setStencilFrontReferenceValue:backReferenceValue:`.
pub(super) unsafe extern "C" fn set_stencil_references(
    receiver: Id,
    _sel: Sel,
    front: u32,
    back: u32,
) {
    // SAFETY: an encoder of this crate's.
    unsafe { EncoderHandle::of(receiver) }
        .call(move |encoder| encoder.set_stencil_references(front, back));
}

// The objects these name are kept by the command buffer's handle.
impl Encoder {
    pub(super) fn set_render_pipeline(&mut self, pipeline: Id) {
        self.render_pipeline = pipeline;
        self.variant_stale = true;
    }

    pub(super) fn set_depth_stencil(&mut self, state: Id) {
        self.depth_state = state;
        self.variant_stale = true;
    }

    pub(super) fn set_buffer(&mut self, stage: usize, index: usize, buffer: Id, offset: u64) {
        self.dirty.insert(Table::Buffers, stage, index);
        self.buffers[stage][index] = if buffer.is_null() {
            BufferBinding::default()
        } else {
            // SAFETY: only a buffer of this crate's is ever bound.
            let body = unsafe { object::body_ref::<Buffer>(buffer) };
            BufferBinding {
                buffer: body.device_buffer(),
                offset,
                end: body.inner.length,
                range: vk::WHOLE_SIZE,
                uploaded: false,
                object: buffer,
            }
        };
    }

    pub(super) fn set_buffer_offset(&mut self, stage: usize, index: usize, offset: u64) {
        self.dirty.insert(Table::Buffers, stage, index);
        let slot = &mut self.buffers[stage][index];
        slot.offset = offset;
        // Metal allows this only on a buffer set with `-setBuffer:`. On a
        // `-setBytes:` copy it would move a dynamic offset past the bytes the
        // chunk was written with, so it stays an ordinary descriptor.
        slot.uploaded = false;
    }

    /// Bind `length` bytes copied to `offset` of an upload chunk.
    pub(super) fn set_upload(
        &mut self,
        stage: usize,
        index: usize,
        buffer: vk::Buffer,
        offset: u64,
        length: u64,
    ) {
        self.dirty.insert(Table::Buffers, stage, index);
        if let Some(slot) = self.buffers[stage].get_mut(index) {
            *slot = BufferBinding {
                buffer,
                offset,
                end: offset + length,
                range: length,
                uploaded: true,
                object: std::ptr::null_mut(),
            };
        }
    }

    pub(super) fn set_texture(&mut self, stage: usize, index: usize, texture: Id) {
        if let Some(slot) = self.textures[stage].get_mut(index) {
            *slot = texture;
            self.dirty.insert(Table::Textures, stage, index);
        }
        self.note_read(texture);
    }

    pub(super) fn set_sampler(&mut self, stage: usize, index: usize, sampler: Id) {
        if let Some(slot) = self.samplers[stage].get_mut(index) {
            *slot = sampler;
            self.dirty.insert(Table::Samplers, stage, index);
        }
    }

    pub(super) fn set_depth_bias(&mut self, bias: DepthBias) {
        let command = self.command();
        self.depth_bias
            .record(&command.gpu.device, command.command_buffer, bias);
    }

    pub(super) fn set_stencil_references(&mut self, front: u32, back: u32) {
        self.stencil_reference = front;
        let command = self.command();
        let device = &command.gpu.device;
        // SAFETY: recording into this command buffer.
        unsafe {
            if front == back {
                device.cmd_set_stencil_reference(
                    command.command_buffer,
                    vk::StencilFaceFlags::FRONT_AND_BACK,
                    front,
                );
                return;
            }
            device.cmd_set_stencil_reference(
                command.command_buffer,
                vk::StencilFaceFlags::FRONT,
                front,
            );
            device.cmd_set_stencil_reference(
                command.command_buffer,
                vk::StencilFaceFlags::BACK,
                back,
            );
        };
    }
}
