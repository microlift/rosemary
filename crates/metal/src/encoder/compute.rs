use super::*;

pub(super) unsafe extern "C" fn dispatch_threadgroups(
    receiver: Id,
    _sel: Sel,
    groups: MtlSize,
    per_group: MtlSize,
) {
    let counts = [
        groups.width as u32,
        groups.height as u32,
        groups.depth as u32,
    ];
    // SAFETY: an encoder of this crate's.
    unsafe { EncoderHandle::of(receiver) }
        .call(move |encoder| dispatch(encoder, per_group, Groups::Counted(counts)));
}

/// `-dispatchThreads:threadsPerThreadgroup:`, whose grid counts threads. Metal
/// rounds it up to whole threadgroups.
pub(super) unsafe extern "C" fn dispatch_threads(
    receiver: Id,
    _sel: Sel,
    threads: MtlSize,
    per_group: MtlSize,
) {
    let counts = [
        threads.width.div_ceil(per_group.width.max(1)) as u32,
        threads.height.div_ceil(per_group.height.max(1)) as u32,
        threads.depth.div_ceil(per_group.depth.max(1)) as u32,
    ];
    // SAFETY: an encoder of this crate's.
    unsafe { EncoderHandle::of(receiver) }
        .call(move |encoder| dispatch(encoder, per_group, Groups::Counted(counts)));
}

/// `-dispatchThreadgroupsWithIndirectBuffer:indirectBufferOffset:threadsPerThreadgroup:`.
///
/// `MTLDispatchThreadgroupsIndirectArguments` is `VkDispatchIndirectCommand`.
pub(super) unsafe extern "C" fn dispatch_threadgroups_indirect(
    receiver: Id,
    _sel: Sel,
    indirect: Id,
    offset: u64,
    per_group: MtlSize,
) {
    if indirect.is_null() {
        return;
    }
    // SAFETY: an encoder of this crate's.
    let encoder = unsafe { EncoderHandle::of(receiver) };
    let indirect = encoder.keep(indirect);
    encoder.call(move |encoder| {
        // SAFETY: only a buffer of this crate's is ever passed.
        let buffer = unsafe { object::body_ref::<Buffer>(indirect.id()) }.device_buffer();
        dispatch(encoder, per_group, Groups::Indirect(buffer, offset));
    });
}

/// How many threadgroups a dispatch runs.
enum Groups {
    Counted([u32; 3]),
    /// Three words the device reads from a buffer at an offset.
    Indirect(vk::Buffer, u64),
}

fn dispatch(encoder: &mut Encoder, per_group: MtlSize, groups: Groups) {
    if encoder.kind != Kind::Compute || encoder.compute_pipeline.is_null() {
        return;
    }
    // SAFETY: only a compute pipeline state of this crate's is ever bound.
    let state = unsafe { object::body_ref::<ComputePipeline>(encoder.compute_pipeline) };
    let size = [
        per_group.width.max(1) as u32,
        per_group.height.max(1) as u32,
        per_group.depth.max(1) as u32,
    ];
    let pipeline = match encoder.compute_variant {
        Some((object, cached, pipeline))
            if object == encoder.compute_pipeline && cached == size =>
        {
            pipeline
        }
        _ => match state.variant(size) {
            Ok(pipeline) => {
                encoder.compute_variant = Some((encoder.compute_pipeline, size, pipeline));
                pipeline
            }
            Err(reason) => {
                return gpu::trace(format!("compute pipeline creation failed: {reason}"));
            }
        },
    };
    encoder.bind_pipeline(vk::PipelineBindPoint::COMPUTE, pipeline);
    if !encoder.bind_resources(
        &state.resources,
        &state.inline_samplers,
        &state.layouts,
        vk::PipelineBindPoint::COMPUTE,
    ) {
        return;
    }
    gpu::milestone("compute dispatch");
    stats::count(Counter::Dispatches);
    let command = encoder.command();
    // SAFETY: recording into this command buffer.
    let label = state.profile_label.as_ref().map(|label| {
        let count = match groups {
            Groups::Counted([x, y, z]) => format!("{x}x{y}x{z}"),
            Groups::Indirect(..) => "indirect".to_owned(),
        };
        let [x, y, z] = size;
        format!("{label} [{count} groups of {x}x{y}x{z}]").into()
    });
    encoder.order_dispatches();
    encoder.record_as(label, || unsafe {
        let device = &command.gpu.device;
        match groups {
            Groups::Counted([x, y, z]) => device.cmd_dispatch(command.command_buffer, x, y, z),
            Groups::Indirect(buffer, offset) => {
                device.cmd_dispatch_indirect(command.command_buffer, buffer, offset)
            }
        }
    });
    // A serial encoder's next dispatch sees everything this one wrote.
    if !encoder.concurrent {
        encoder.ordered.set(Ordered::DispatchesOwed);
    }
}

/// `-memoryBarrierWithScope:`, and the forms which name resources or stages.
///
/// Only a compute encoder orders work here: a render encoder's barrier falls
/// inside a Vulkan render pass, where this runtime records none.
pub(super) unsafe extern "C" fn memory_barrier(receiver: Id, _sel: Sel) {
    // SAFETY: an encoder of this crate's.
    unsafe { EncoderHandle::of(receiver) }.call(|encoder| {
        if encoder.kind == Kind::Compute && encoder.ordered.get() == Ordered::Not {
            encoder.ordered.set(Ordered::DispatchesOwed);
        }
    });
}

impl Encoder {
    /// Order the next dispatch after the ones before it, where it must wait
    /// for them. The barrier is recorded only once another dispatch follows,
    /// so the encoder's last one is ordered by the full barrier at
    /// `endEncoding` alone. A compute encoder records nothing but dispatches,
    /// so only compute work waits.
    fn order_dispatches(&self) {
        if self.ordered.get() != Ordered::DispatchesOwed {
            return;
        }
        let command = self.command();
        let memory = vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
            .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE);
        // SAFETY: recording into this command buffer, outside a render pass.
        unsafe {
            command.gpu.device.cmd_pipeline_barrier(
                command.command_buffer,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::COMPUTE_SHADER | vk::PipelineStageFlags::DRAW_INDIRECT,
                vk::DependencyFlags::empty(),
                &[memory],
                &[],
                &[],
            )
        };
        self.ordered.set(Ordered::Dispatches);
        count_barrier();
    }
}
