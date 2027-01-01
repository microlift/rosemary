use super::*;

/// A place in a queue's order, which holds its command buffer until the
/// command buffer's submission does.
struct PendingCommand {
    object: OwnedObjcRef,
    commit: Option<gpu::Commit>,
}

/// The order a queue's command buffers reach the device in. Shared by the
/// queue and its command buffers, so that the recorder needs neither object.
pub(super) struct CommitOrder {
    gpu: &'static Gpu,
    pending: Mutex<std::collections::VecDeque<PendingCommand>>,
}

impl CommitOrder {
    /// Publish only the committed prefix, preserving reservations across threads.
    pub(super) fn submit_ready(&self, command: Id, commit: gpu::Commit) {
        let mut pending = self.pending.lock().expect("Metal command queue");
        pending
            .iter_mut()
            .find(|entry| entry.object.as_id() == command)
            .expect("a committed buffer was enqueued")
            .commit = Some(commit);
        while let Some(entry) = pending.pop_front_if(|entry| entry.commit.is_some()) {
            // Before the commit, whose submission holds another reference, so
            // that this one is never the last.
            drop(entry.object);
            // Keep the queue locked until GPU submission order is reserved.
            self.gpu.commit(entry.commit.expect("checked above"));
        }
    }
}

pub(super) unsafe extern "C" fn enqueue(receiver: Id, _sel: Sel) {
    // SAFETY: a live command buffer and the queue it retains.
    let (completion, queue) = unsafe {
        (
            CommandObject::completion(receiver),
            object::body_ref::<CommandQueue>(CommandObject::queue(receiver)),
        )
    };
    if completion.get() != COMMAND_BUFFER_NOT_ENQUEUED {
        return;
    }
    let mut pending = queue.order.pending.lock().expect("Metal command queue");
    pending.push_back(PendingCommand {
        object: OwnedObjcRef::retain(receiver),
        commit: None,
    });
    completion.set(COMMAND_BUFFER_ENQUEUED);
}

pub(crate) fn new_command_queue(gpu: &'static Gpu, device: Id) -> Id {
    object::make(
        c"RosemaryMTLCommandQueue",
        CommandQueue {
            gpu,
            device: OwnedObjcRef::retain(device),
            order: Arc::new(CommitOrder {
                gpu,
                pending: Mutex::default(),
            }),
        },
    )
}

/// `-[MTLCommandQueue dealloc]`.
pub(super) unsafe extern "C" fn queue_dealloc(receiver: Id, _sel: Sel) {
    // SAFETY: its command buffers no longer retain this queue, and the body is
    // not read again.
    unsafe { std::ptr::drop_in_place(object::body_ptr::<CommandQueue>(receiver)) };
    objc::arc::finalize(receiver);
}

pub(super) unsafe extern "C" fn queue_device(receiver: Id, _sel: Sel) -> Id {
    // SAFETY: a command queue of this crate's.
    unsafe { object::body_ref::<CommandQueue>(receiver) }
        .device
        .as_id()
}

/// `MTLCommandQueueDescriptor`.
pub(super) struct CommandQueueDescriptor {
    max_command_buffers: u64,
}

pub(super) unsafe extern "C" fn queue_descriptor_init(receiver: Id, _sel: Sel) -> Id {
    /// How many uncompleted command buffers a queue has room for by default.
    const DEFAULT: u64 = 64;
    let descriptor = CommandQueueDescriptor {
        max_command_buffers: DEFAULT,
    };
    // SAFETY: a descriptor straight from `+alloc`.
    unsafe { object::init(receiver, descriptor) };
    receiver
}

pub(super) unsafe extern "C" fn max_command_buffers(receiver: Id, _sel: Sel) -> u64 {
    // SAFETY: a descriptor of this crate's.
    unsafe { object::body::<CommandQueueDescriptor>(receiver) }.max_command_buffers
}

pub(super) unsafe extern "C" fn set_max_command_buffers(receiver: Id, _sel: Sel, count: u64) {
    // SAFETY: as above.
    unsafe { object::body::<CommandQueueDescriptor>(receiver) }.max_command_buffers = count;
}

/// `MTLCommandBufferDescriptor`.
pub(super) struct CommandBufferDescriptor {
    retained_references: bool,
    error_options: u64,
}

pub(super) unsafe extern "C" fn command_buffer_descriptor_init(receiver: Id, _sel: Sel) -> Id {
    // SAFETY: a descriptor straight from `+alloc`.
    unsafe {
        object::init(
            receiver,
            CommandBufferDescriptor {
                retained_references: true,
                error_options: 0,
            },
        )
    };
    receiver
}

pub(super) unsafe extern "C" fn retained_references(receiver: Id, _sel: Sel) -> bool {
    // SAFETY: a descriptor of this crate's.
    unsafe { object::body::<CommandBufferDescriptor>(receiver) }.retained_references
}

pub(super) unsafe extern "C" fn set_retained_references(receiver: Id, _sel: Sel, value: bool) {
    // SAFETY: as above.
    unsafe { object::body::<CommandBufferDescriptor>(receiver) }.retained_references = value;
}

pub(super) unsafe extern "C" fn error_options(receiver: Id, _sel: Sel) -> u64 {
    // SAFETY: as above.
    unsafe { object::body::<CommandBufferDescriptor>(receiver) }.error_options
}

pub(super) unsafe extern "C" fn set_error_options(receiver: Id, _sel: Sel, value: u64) {
    // SAFETY: as above.
    unsafe { object::body::<CommandBufferDescriptor>(receiver) }.error_options = value;
}

/// `-commandBufferWithDescriptor:`. Every command buffer retains what it
/// uses, which unretained references allow; per-encoder execution status
/// is not reported, so `errorOptions` adds nothing to a failure's error.
pub(super) unsafe extern "C" fn new_command_buffer_with_descriptor(
    receiver: Id,
    sel: Sel,
    _descriptor: Id,
) -> Id {
    // SAFETY: forwards to the plain form on the same queue.
    unsafe { new_command_buffer(receiver, sel) }
}
