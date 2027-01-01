//! `MTLParallelRenderCommandEncoder`: one render pass whose draws several
//! threads record at once.
//!
//! The pass is begun on the command buffer for secondary command buffers.
//! Each sub-encoder records into a secondary command buffer of its own, owned
//! by an internal command buffer object of its own - so its descriptor pools,
//! upload chunks and retained objects are touched by its thread alone. The
//! parallel encoder executes them in the order they were made, which is
//! Metal's order, ends the pass, and adopts everything they hold so it
//! retires with the submission.

use super::*;

pub(crate) struct ParallelEncoder {
    /// The ordinary render encoder that began the pass on the primary command
    /// buffer, and ends it.
    inner: OwnedObjcRef,
    /// Each sub-encoder's internal command buffer, in creation order.
    children: Vec<OwnedObjcRef>,
}

pub(super) unsafe extern "C" fn new_parallel_encoder(
    receiver: Id,
    _sel: Sel,
    descriptor: Id,
) -> Id {
    if descriptor.is_null() {
        return std::ptr::null_mut();
    }
    // Several guest threads record into this pass at once, each into a command
    // buffer of its own, so none of it is left to the recorder thread.
    record_here(receiver);
    // SAFETY: `MTLRenderPassDescriptor` is this crate's class.
    let described = unsafe { object::body_ref::<RenderPassDescriptor>(descriptor) };
    // SAFETY: a command buffer of this crate's.
    let pass = unsafe { CommandHandle::of(receiver) }.keep_pass(described);
    let inner = EncoderHandle::vend(receiver, Op::BeginParallel(pass));
    objc::arc::autorelease(object::make(
        c"RosemaryMTLParallelRenderCommandEncoder",
        ParallelEncoder {
            inner: OwnedObjcRef::retain(inner),
            children: Vec::new(),
        },
    ))
}

/// `-[MTLParallelRenderCommandEncoder renderCommandEncoder]`.
pub(super) unsafe extern "C" fn new_sub_encoder(receiver: Id, _sel: Sel) -> Id {
    // SAFETY: a parallel encoder of this crate's.
    let parallel = unsafe { object::body::<ParallelEncoder>(receiver) };
    // SAFETY: the inner encoder is a render encoder of this crate's.
    let inner = unsafe { EncoderHandle::of(parallel.inner.as_id()) };
    let Some((encoder, child)) = inner.here(begin_sub_encoder).flatten() else {
        // The pass never began, or has ended.
        return std::ptr::null_mut();
    };
    parallel.children.push(child);
    encoder
}

/// A sub-encoder of the pass `inner` began, and its internal command buffer.
fn begin_sub_encoder(inner: &mut Encoder) -> Option<(Id, OwnedObjcRef)> {
    let (inheritance, area) = inner.inheritance.as_ref()?;
    let parent = inner.command();
    let gpu = parent.gpu;
    let context = match gpu.acquire_secondary() {
        Ok(context) => context,
        Err(reason) => {
            gpu::trace(reason);
            return None;
        }
    };
    let context = CommandContext {
        pool: context.pool,
        command_buffer: context.command_buffer,
        fence: vk::Fence::null(),
    };
    let mut command = CommandBuffer::new(gpu, Arc::clone(&parent.order), context);
    command.secondary = true;
    command.profile = parent.profile.clone();
    let command_buffer = command.command_buffer;
    if let Err(error) = inheritance.begin_secondary(&gpu.device, command_buffer) {
        gpu::trace(format!(
            "vkBeginCommandBuffer (secondary) failed with {error:?}"
        ));
        return None;
    }
    // SAFETY: the command buffer `inner` is an encoder of.
    let queue = unsafe { CommandObject::queue(inner.command_buffer) };
    let child = OwnedObjcRef::from_retained(object::make(
        c"RosemaryMTLCommandBuffer",
        CommandObject::new(queue, command),
    ));
    let encoder = EncoderHandle::vend(
        child.as_id(),
        Op::Begin {
            kind: Kind::Render,
            concurrent: false,
        },
    );
    // SAFETY: the encoder just made.
    unsafe { EncoderHandle::of(encoder) }.here(|sub| {
        sub.sub_encoder = true;
        sub.in_render_pass = true;
        sub.resolve_mask = inner.resolve_mask;
        sub.depth_resolve = inner.depth_resolve;
        sub.visibility = inner.visibility;
        record_pass_defaults(
            &gpu.device,
            command_buffer,
            *area,
            &mut sub.depth_bias,
            &mut sub.viewports,
        );
    });
    Some((encoder, child))
}

/// End a sub-encoder's secondary command buffer, once.
pub(super) fn close_secondary(command: &mut CommandBuffer) {
    if !command.secondary || command.command_buffer == vk::CommandBuffer::null() {
        return;
    }
    command
        .occlusion
        .end(&command.gpu.device, command.command_buffer);
    // SAFETY: recording began when the sub-encoder was made.
    if let Err(error) = unsafe {
        command
            .gpu
            .device
            .end_command_buffer(command.command_buffer)
    } {
        gpu::trace(format!(
            "vkEndCommandBuffer (secondary) failed with {error:?}"
        ));
    }
}

/// `-[MTLParallelRenderCommandEncoder endEncoding]`.
pub(super) unsafe extern "C" fn end_parallel_encoding(receiver: Id, _sel: Sel) {
    // SAFETY: a parallel encoder of this crate's.
    unsafe { object::body::<ParallelEncoder>(receiver) }.end();
}

impl ParallelEncoder {
    fn end(&mut self) {
        let children = std::mem::take(&mut self.children);
        // SAFETY: the inner encoder is a render encoder of this crate's.
        let inner = unsafe { EncoderHandle::of(self.inner.as_id()) };
        // Committed with this encoder still open, which Metal calls an error,
        // nothing can be recorded into the parent any more: each child is left
        // recording, and gives back what it holds as it goes.
        inner.here(|inner| execute(inner, &children));
        inner.end();
    }
}

impl Drop for ParallelEncoder {
    /// Never ended: end it now, so the pass is closed before the command
    /// buffer is committed or dropped.
    fn drop(&mut self) {
        self.end();
    }
}

/// Execute what each sub-encoder recorded in the pass `inner` began, and take
/// over what it holds.
fn execute(inner: &mut Encoder, children: &[OwnedObjcRef]) {
    let parent = inner.command();
    // SAFETY: the command buffer the inner encoder was made by.
    let parent_handle = unsafe { CommandHandle::of(inner.command_buffer) };
    let mut executed = Vec::with_capacity(children.len());
    for child in children {
        // A sub-encoder the guest never ended. Metal calls that an error; its
        // recording so far is kept.
        run(child.as_id(), std::iter::once(Op::End));
        // SAFETY: an internal command buffer this encoder made, whose
        // sub-encoder has ended.
        let (command, handle) = unsafe {
            (
                CommandBuffer::of(child.as_id()),
                CommandHandle::of(child.as_id()),
            )
        };
        command.recording = false;
        handle.close();
        executed.push(command.command_buffer);
        parent
            .descriptor_pools
            .append(&mut command.descriptor_pools);
        parent.snapshots.append(&mut command.snapshots);
        parent.arena.adopt(&mut command.arena);
        parent.arena.adopt(&mut handle.arena);
        parent.occlusion.adopt(&mut command.occlusion);
        parent.retained.append(&mut command.retained);
        parent_handle.kept.append(&mut handle.kept);
        parent.secondaries.push(gpu::SecondaryContext {
            pool: command.pool,
            command_buffer: command.command_buffer,
        });
    }
    if inner.in_render_pass && !executed.is_empty() {
        // SAFETY: recording into the primary, inside the pass it began for
        // secondary command buffers; each one has ended.
        unsafe {
            parent
                .gpu
                .device
                .cmd_execute_commands(parent.command_buffer, &executed)
        };
    }
}

pub(super) unsafe extern "C" fn parallel_dealloc(receiver: Id, _sel: Sel) {
    // SAFETY: the body was established by `object::make` and is not read again.
    unsafe { std::ptr::drop_in_place(object::body_ptr::<ParallelEncoder>(receiver)) };
    objc::arc::finalize(receiver);
}

pub(super) fn install() {
    let parallel = object::register::<ParallelEncoder>(c"RosemaryMTLParallelRenderCommandEncoder");
    methods!(parallel, {
        "renderCommandEncoder" => new_sub_encoder, c"@16@0:8";
        "endEncoding" => end_parallel_encoding, c"v16@0:8";
        "dealloc" => parallel_dealloc, c"v16@0:8";
        // Every attachment is stored whatever the pass named.
        "setColorStoreAction:atIndex:" => crate::no_op, c"v32@0:8Q16Q24";
        "setDepthStoreAction:" => crate::no_op, c"v24@0:8Q16";
        "setStencilStoreAction:" => crate::no_op, c"v24@0:8Q16";
        "pushDebugGroup:" => crate::no_op, c"v24@0:8@16";
        "popDebugGroup" => crate::no_op, c"v16@0:8";
        "insertDebugSignpost:" => crate::no_op, c"v24@0:8@16";
        "label" => crate::nil, c"@16@0:8";
        "setLabel:" => crate::no_op, c"v24@0:8@16";
    });
}
