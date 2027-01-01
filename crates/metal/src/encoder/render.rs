use super::*;

pub(super) unsafe extern "C" fn draw_primitives(
    receiver: Id,
    sel: Sel,
    primitive: u64,
    vertex_start: u64,
    vertex_count: u64,
    instance_count: u64,
) {
    // SAFETY: as for the form with a base instance.
    unsafe {
        draw_primitives_base(
            receiver,
            sel,
            primitive,
            vertex_start,
            vertex_count,
            instance_count,
            0,
        )
    };
}

pub(super) unsafe extern "C" fn draw_primitives_base(
    receiver: Id,
    _sel: Sel,
    primitive: u64,
    vertex_start: u64,
    vertex_count: u64,
    instance_count: u64,
    base_instance: u64,
) {
    // SAFETY: an encoder of this crate's.
    unsafe { EncoderHandle::of(receiver) }.emit(Op::Draw {
        primitive: primitive.min(u64::from(u8::MAX)) as u8,
        first: vertex_start as u32,
        count: vertex_count as u32,
        instances: instance_count.max(1) as u32,
        base_instance: base_instance as u32,
    });
}

#[allow(clippy::too_many_arguments)]
pub(super) unsafe extern "C" fn draw_indexed_primitives(
    receiver: Id,
    sel: Sel,
    primitive: u64,
    index_count: u64,
    index_type: u64,
    index_buffer: Id,
    index_offset: u64,
    instance_count: u64,
) {
    // SAFETY: as for the form with a base vertex.
    unsafe {
        draw_indexed_primitives_base(
            receiver,
            sel,
            primitive,
            index_count,
            index_type,
            index_buffer,
            index_offset,
            instance_count,
            0,
            0,
        )
    };
}

#[allow(clippy::too_many_arguments)]
pub(super) unsafe extern "C" fn draw_indexed_primitives_base(
    receiver: Id,
    _sel: Sel,
    primitive: u64,
    index_count: u64,
    index_type: u64,
    index_buffer: Id,
    index_offset: u64,
    instance_count: u64,
    base_vertex: i64,
    base_instance: u64,
) {
    if index_buffer.is_null() {
        return;
    }
    // SAFETY: an encoder of this crate's.
    let encoder = unsafe { EncoderHandle::of(receiver) };
    let buffer = encoder.keep_index_buffer(index_buffer);
    encoder.emit(Op::DrawIndexed(DrawIndexed {
        buffer,
        offset: index_offset,
        count: index_count as u32,
        instances: instance_count.max(1) as u32,
        base_vertex: base_vertex as i32,
        base_instance: base_instance as u32,
        primitive: primitive.min(u64::from(u8::MAX)) as u8,
        index_type: index_type as u8,
    }));
}

/// `-drawPrimitives:vertexStart:vertexCount:`, one instance.
pub(super) unsafe extern "C" fn draw_primitives_once(
    receiver: Id,
    sel: Sel,
    primitive: u64,
    vertex_start: u64,
    vertex_count: u64,
) {
    unsafe { draw_primitives(receiver, sel, primitive, vertex_start, vertex_count, 1) };
}

/// `-drawIndexedPrimitives:indexCount:indexType:indexBuffer:indexBufferOffset:`,
/// one instance.
pub(super) unsafe extern "C" fn draw_indexed_primitives_once(
    receiver: Id,
    sel: Sel,
    primitive: u64,
    index_count: u64,
    index_type: u64,
    index_buffer: Id,
    index_offset: u64,
) {
    unsafe {
        draw_indexed_primitives(
            receiver,
            sel,
            primitive,
            index_count,
            index_type,
            index_buffer,
            index_offset,
            1,
        )
    };
}

/// `-drawPrimitives:indirectBuffer:indirectBufferOffset:`.
///
/// `MTLDrawPrimitivesIndirectArguments` is `VkDrawIndirectCommand` field for
/// field, so the guest's buffer is read by the device as it is.
pub(super) unsafe extern "C" fn draw_primitives_indirect(
    receiver: Id,
    _sel: Sel,
    primitive: u64,
    indirect: Id,
    offset: u64,
) {
    if indirect.is_null() {
        return;
    }
    // SAFETY: an encoder of this crate's.
    let encoder = unsafe { EncoderHandle::of(receiver) };
    let indirect = encoder.keep(indirect);
    encoder.call(move |encoder| {
        // FIXME (ACCURACY): the base instance is in device memory, so the
        // check a stepped vertex layout needs on it is made against zero.
        let Some((device, command)) = encoder.prepare_draw(primitive, 0) else {
            return;
        };
        // SAFETY: only a buffer of this crate's is ever bound.
        let buffer = unsafe { object::body_ref::<Buffer>(indirect.id()) }.device_buffer();
        // SAFETY: recording into this command buffer.
        encoder.record(|| unsafe { device.cmd_draw_indirect(command, buffer, offset, 1, 16) });
    });
}

/// `-drawIndexedPrimitives:indexType:indexBuffer:indexBufferOffset:indirectBuffer:indirectBufferOffset:`.
///
/// `MTLDrawIndexedPrimitivesIndirectArguments` is likewise
/// `VkDrawIndexedIndirectCommand`.
#[allow(clippy::too_many_arguments)]
pub(super) unsafe extern "C" fn draw_indexed_primitives_indirect(
    receiver: Id,
    _sel: Sel,
    primitive: u64,
    index_type: u64,
    index_buffer: Id,
    index_offset: u64,
    indirect: Id,
    offset: u64,
) {
    if index_buffer.is_null() || indirect.is_null() {
        return;
    }
    // SAFETY: an encoder of this crate's.
    let encoder = unsafe { EncoderHandle::of(receiver) };
    let index_buffer = encoder.keep(index_buffer);
    let indirect = encoder.keep(indirect);
    encoder.call(move |encoder| {
        // FIXME (ACCURACY): as for `-drawPrimitives:indirectBuffer:`.
        let Some((device, command)) = encoder.prepare_draw(primitive, 0) else {
            return;
        };
        // An indirect draw's first index is in the argument buffer.
        let (index_type, _) = index_format(index_type);
        encoder.bind_index_buffer(device, command, index_type, index_buffer, index_offset);
        // SAFETY: only a buffer of this crate's is ever bound.
        let buffer = unsafe { object::body_ref::<Buffer>(indirect.id()) }.device_buffer();
        // SAFETY: recording into this command buffer.
        encoder
            .record(|| unsafe { device.cmd_draw_indexed_indirect(command, buffer, offset, 1, 20) });
    });
}

fn index_format(index_type: u64) -> (vk::IndexType, u64) {
    const UINT32: u64 = 1; // MTLIndexTypeUInt32
    match index_type {
        UINT32 => (vk::IndexType::UINT32, size_of::<u32>() as u64),
        _ => (vk::IndexType::UINT16, size_of::<u16>() as u64),
    }
}

impl Encoder {
    pub(super) fn draw(
        &mut self,
        primitive: u64,
        first: u32,
        count: u32,
        instances: u32,
        base_instance: u32,
    ) {
        let Some((device, command)) = self.prepare_draw(primitive, u64::from(base_instance)) else {
            return;
        };
        // SAFETY: recording into this command buffer.
        self.record(|| unsafe {
            device.cmd_draw(command, count, instances, first, base_instance);
        });
    }

    pub(super) fn draw_indexed(&mut self, draw: DrawIndexed) {
        let Some((device, command)) =
            self.prepare_draw(u64::from(draw.primitive), u64::from(draw.base_instance))
        else {
            return;
        };
        // Keep the index buffer bound across draws at different offsets.
        // Vulkan's firstIndex counts whole indices and is only 32 bits.
        let (index_type, stride) = index_format(u64::from(draw.index_type));
        let (index_offset, first_index) = if draw.offset != 0
            && draw.offset.is_multiple_of(stride)
            && let Ok(first) = u32::try_from(draw.offset / stride)
        {
            (0, first)
        } else {
            (draw.offset, 0)
        };
        self.bind_index_buffer(device, command, index_type, draw.buffer, index_offset);
        // SAFETY: recording into this command buffer.
        self.record(|| unsafe {
            device.cmd_draw_indexed(
                command,
                draw.count,
                draw.instances,
                first_index,
                draw.base_vertex,
                draw.base_instance,
            );
        });
    }

    fn bind_index_buffer(
        &mut self,
        device: &ash::Device,
        command: vk::CommandBuffer,
        index_type: vk::IndexType,
        index_buffer: Kept,
        index_offset: u64,
    ) {
        // SAFETY: only a buffer of this crate's is ever bound.
        let buffer = unsafe { object::body_ref::<Buffer>(index_buffer.id()) };
        let binding = (buffer.device_buffer(), index_offset, index_type);
        if self.index_buffer != binding {
            self.index_buffer = binding;
            // SAFETY: recording into this command buffer.
            unsafe { device.cmd_bind_index_buffer(command, binding.0, binding.1, binding.2) };
        }
    }
}
