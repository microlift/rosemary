use super::*;

pub(super) unsafe extern "C" fn new_command_buffer(receiver: Id, _sel: Sel) -> Id {
    // SAFETY: a command queue of this crate's.
    let queue = unsafe { object::body_ref::<CommandQueue>(receiver) };
    let gpu = queue.gpu;
    let context = match gpu.acquire_context() {
        Ok(context) => context,
        Err(reason) => {
            gpu::trace(reason);
            return std::ptr::null_mut();
        }
    };
    let CommandContext {
        pool,
        command_buffer,
        fence,
    } = context;
    let begin =
        vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
    // SAFETY: the command buffer is fresh or was reset with its pool.
    if let Err(error) = unsafe { gpu.device.begin_command_buffer(command_buffer, &begin) } {
        gpu::trace(format!("vkBeginCommandBuffer failed with {error:?}"));
        gpu.release_context(CommandContext {
            pool,
            command_buffer,
            fence,
        });
        return std::ptr::null_mut();
    }
    let timestamps = gpu.timestamp_pool();
    if timestamps != vk::QueryPool::null() {
        // SAFETY: recording into the command buffer opened above.
        unsafe {
            gpu.device
                .cmd_reset_query_pool(command_buffer, timestamps, 0, 2);
            gpu.device.cmd_write_timestamp(
                command_buffer,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                timestamps,
                0,
            );
        }
    }
    let profile = crate::profile::Profile::begin(gpu, command_buffer);
    stats::count(Counter::CommandBuffers);
    // `-commandBuffer` owns nothing it hands back: Metal vends an autoreleased
    // command buffer, and a guest which keeps one retains it itself.
    objc::arc::autorelease(object::make(
        c"RosemaryMTLCommandBuffer",
        CommandObject::new(CommandBuffer {
            gpu,
            timestamps,
            queue: receiver,
            pool,
            command_buffer,
            fence,
            batches: Vec::new(),
            waits: Vec::new(),
            descriptor_pools: Vec::new(),
            written_sets: Default::default(),
            hazards: Hazards::default(),
            retained: Vec::new(),
            retained_set: AddressSet::default(),
            arena: UploadArena::default(),
            snapshots: Vec::new(),
            surface_writes: Vec::new(),
            framebuffers: Vec::new(),
            secondaries: Vec::new(),
            secondary: false,
            secondary_closed: false,
            captures: Vec::new(),
            completion: Arc::new(CommandCompletion::new()),
            recording: true,
            encoder: None,
            profile,
            occlusion: Occlusion::default(),
        }),
    ))
}

/// `-[MTLCommandBuffer dealloc]`.
///
/// A committed command buffer gave everything it held to its [`Submission`],
/// which retires it; what is left here belongs to one which was never
/// committed, and to the queue every command buffer retains.
pub(super) unsafe extern "C" fn command_buffer_dealloc(receiver: Id, _sel: Sel) {
    // SAFETY: a command buffer of this crate's. Ops handed over hold a
    // reference to it, so with none left both halves are this thread's.
    let (handle, command) = unsafe { (CommandHandle::of(receiver), CommandBuffer::of(receiver)) };
    let gpu = command.gpu;
    if command.recording {
        command.recording = false;
        for framebuffer in std::mem::take(&mut command.framebuffers) {
            // SAFETY: nothing was submitted, so nothing refers to it.
            unsafe { gpu.device.destroy_framebuffer(framebuffer, None) };
        }
        for capture in std::mem::take(&mut command.captures) {
            gpu.destroy_buffer(capture.buffer);
        }
        command.written_sets.clear();
        for pool in std::mem::take(&mut command.descriptor_pools) {
            gpu.release_descriptor_pool(pool);
        }
        command.snapshots.clear();
        command.arena.release(gpu);
        handle.arena.release(gpu);
        for secondary in std::mem::take(&mut command.secondaries) {
            gpu.release_secondary(secondary);
        }
        // Never submitted, so nothing allocated from the pool is pending.
        if let Some(first) = command.batches.first().map(|batch| batch.command_buffer) {
            let mut split: Vec<_> = command
                .batches
                .drain(1..)
                .map(|batch| batch.command_buffer)
                .collect();
            split.push(std::mem::replace(&mut command.command_buffer, first));
            command.batches.clear();
            // SAFETY: as above; all were allocated from this pool.
            unsafe { gpu.device.free_command_buffers(command.pool, &split) };
        }
        if command.secondary {
            gpu.release_secondary(gpu::SecondaryContext {
                pool: command.pool,
                command_buffer: command.command_buffer,
            });
        } else {
            gpu.release_context(CommandContext {
                pool: command.pool,
                command_buffer: command.command_buffer,
                fence: command.fence,
            });
        }
        gpu.release_timestamp_pool(std::mem::replace(
            &mut command.timestamps,
            vk::QueryPool::null(),
        ));
        for pool in command.occlusion.take_pools() {
            gpu.release_occlusion_pool(pool);
        }
        command.retained.clear();
        for drawable in handle.presents.drain(..) {
            crate::present::complete(drawable.as_id());
        }
        handle.kept.clear();
        handle.scheduled_handlers.clear();
        handle.completed_handlers.clear();
    }
    objc::arc::release(std::mem::replace(&mut handle.queue, std::ptr::null_mut()));
    // The `Arc` in the body is Rust's, and nothing else here owns memory.
    // SAFETY: the body was established by `object::make` and is not read again.
    unsafe { std::ptr::drop_in_place(object::body_ptr::<CommandObject>(receiver)) };
    objc::arc::finalize(receiver);
}

pub(super) unsafe extern "C" fn command_buffer_queue(receiver: Id, _sel: Sel) -> Id {
    // SAFETY: a command buffer of this crate's.
    unsafe { CommandHandle::of(receiver) }.queue
}

pub(super) unsafe extern "C" fn command_buffer_status(receiver: Id, _sel: Sel) -> u64 {
    unsafe { CommandHandle::of(receiver) }.completion.get()
}

/// `-error`: why a command buffer failed, or nil when it has not.
pub(super) unsafe extern "C" fn command_buffer_error(receiver: Id, sel: Sel) -> Id {
    /// `MTLCommandBufferStatusError`.
    const ERROR: u64 = 5;
    /// `MTLCommandBufferErrorInternal`.
    const INTERNAL: i64 = 1;
    // SAFETY: a command buffer of this crate's.
    if unsafe { command_buffer_status(receiver, sel) } != ERROR {
        return std::ptr::null_mut();
    }
    foundation::error::make(
        "MTLCommandBufferErrorDomain",
        INTERNAL,
        "The command buffer could not be executed.",
    )
}

pub(super) unsafe extern "C" fn set_threadgroup_memory(
    _receiver: Id,
    _sel: Sel,
    _length: u64,
    _index: u64,
) {
}

pub(super) unsafe extern "C" fn command_buffer_gpu_start_time(receiver: Id, _sel: Sel) -> f64 {
    unsafe { CommandHandle::of(receiver) }
        .completion
        .gpu_time(false)
}

pub(super) unsafe extern "C" fn command_buffer_gpu_end_time(receiver: Id, _sel: Sel) -> f64 {
    unsafe { CommandHandle::of(receiver) }
        .completion
        .gpu_time(true)
}

pub(super) unsafe extern "C" fn add_handler(receiver: Id, sel: Sel, block: Id) {
    let command = unsafe { CommandHandle::of(receiver) };
    // SAFETY: the guest passed a block.
    let retained = unsafe { objc::shorthand::objc_retainBlock(block) };
    if retained.is_null() {
        return;
    }
    // SAFETY: a selector the runtime owns.
    let scheduled = unsafe { std::ffi::CStr::from_ptr(sel) }.to_bytes() == b"addScheduledHandler:";
    match scheduled {
        true => command
            .scheduled_handlers
            .push(OwnedBlock::from_retained(retained)),
        false => command
            .completed_handlers
            .push(OwnedBlock::from_retained(retained)),
    }
}

/// Bytes the CPU wrote to a managed buffer, on their way to its device copy.
pub(super) struct Carried {
    from: vk::Buffer,
    at: u64,
    to: vk::Buffer,
    start: u64,
    length: u64,
}

/// Copy what the CPU wrote to managed buffers since the last commit into
/// upload memory. Taken as the guest commits: what it writes afterwards is for
/// the next command buffer.
fn carry_modified(handle: &mut CommandHandle) -> Vec<Carried> {
    let mut carried = Vec::new();
    for object in crate::resource::take_modified(handle.gpu) {
        // SAFETY: the reference taken when the buffer was marked.
        let body = unsafe { object::body_ref::<Buffer>(object) };
        let (to, stale) = body.take_stale().expect("only managed buffers are marked");
        for &(start, end) in stale.as_slice() {
            let length = end - start;
            let Some((from, at, target)) = handle.arena.reserve_snapshot(handle.gpu, length) else {
                gpu::trace("managed buffer upload memory failed");
                continue;
            };
            // SAFETY: the stale range lies inside the buffer's contents, and
            // the reservation holds `length` bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    body.inner.contents.add(start as usize),
                    target,
                    length as usize,
                )
            };
            stats::add(Counter::CarriedBytes, length);
            carried.push(Carried {
                from,
                at,
                to,
                start,
                length,
            });
        }
        handle.keep(object);
        objc::arc::release(object);
    }
    carried
}

/// Fill the upload memory of every snapshotted blit source. Where the device
/// may have written the source since the copy was encoded, or an event wait
/// queued since may hold this work until the CPU writes more, the device
/// copies the bytes instead, in the command buffer this returns.
/// What the guest's commit [`carried`](Carried) goes to the device copies
/// first, in the same one.
fn resolve_snapshots(
    command: &mut CommandBuffer,
    carried: Vec<Carried>,
) -> Option<vk::CommandBuffer> {
    let snapshots = std::mem::take(&mut command.snapshots);
    if snapshots.is_empty() && carried.is_empty() {
        return None;
    }
    let gpu = command.gpu;
    let behind_event = gpu.event_waits_in_flight.load(Ordering::Acquire) != 0;
    let mut on_device = Vec::new();
    for snapshot in snapshots {
        // SAFETY: the command buffer retained the buffer with the copy.
        let source = unsafe { object::body_ref::<Buffer>(snapshot.source) };
        let pages = source
            .host_pages()
            .expect("only host pages are snapshotted");
        if behind_event || pages.imported() {
            on_device.push(snapshot);
            continue;
        }
        // SAFETY: the range was checked against the buffer when the copy was
        // encoded, and the reservation holds `length` bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                pages.contents().add(snapshot.offset as usize),
                snapshot.target,
                snapshot.length as usize,
            )
        };
    }
    if on_device.is_empty() && carried.is_empty() {
        return None;
    }
    let allocate = vk::CommandBufferAllocateInfo::default()
        .command_pool(command.pool)
        .level(vk::CommandBufferLevel::PRIMARY)
        .command_buffer_count(1);
    let begin =
        vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
    // SAFETY: the pool belongs to this command buffer, which is not recording
    // into it on any other thread.
    let prelude = match unsafe { gpu.device.allocate_command_buffers(&allocate) } {
        Ok(buffers) => buffers[0],
        Err(error) => {
            gpu::trace(format!(
                "vkAllocateCommandBuffers for blit sources failed with {error:?}"
            ));
            return None;
        }
    };
    // SAFETY: freshly allocated from this pool.
    if let Err(error) = unsafe { gpu.device.begin_command_buffer(prelude, &begin) } {
        gpu::trace(format!(
            "vkBeginCommandBuffer for blit sources failed with {error:?}"
        ));
        unsafe { gpu.device.free_command_buffers(command.pool, &[prelude]) };
        return None;
    }
    if !carried.is_empty() {
        // Earlier work may still read or write the device copies.
        let before = vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
            .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE);
        // SAFETY: recording into the prelude.
        unsafe {
            gpu.device.cmd_pipeline_barrier(
                prelude,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[before],
                &[],
                &[],
            )
        };
    }
    for carried in carried {
        let region = vk::BufferCopy::default()
            .src_offset(carried.at)
            .dst_offset(carried.start)
            .size(carried.length);
        // SAFETY: recording into the prelude; the command buffer holds the
        // upload memory and the managed buffer until the work completes.
        unsafe {
            gpu.device
                .cmd_copy_buffer(prelude, carried.from, carried.to, &[region])
        };
    }
    for snapshot in on_device {
        // SAFETY: as above.
        let source = unsafe { object::body_ref::<Buffer>(snapshot.source) };
        let (from, offset) = source.device_range(snapshot.offset, snapshot.length);
        let region = vk::BufferCopy::default()
            .src_offset(offset)
            .dst_offset(snapshot.at)
            .size(snapshot.length);
        // SAFETY: recording into the prelude; both buffers outlive the work.
        unsafe {
            gpu.device
                .cmd_copy_buffer(prelude, from, snapshot.buffer, &[region])
        };
    }
    let memory = vk::MemoryBarrier::default()
        .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
        .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE);
    // SAFETY: recording into the prelude.
    let ended = unsafe {
        gpu.device.cmd_pipeline_barrier(
            prelude,
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::DependencyFlags::empty(),
            &[memory],
            &[],
            &[],
        );
        gpu.device.end_command_buffer(prelude)
    };
    if let Err(error) = ended {
        gpu::trace(format!(
            "vkEndCommandBuffer for blit sources failed with {error:?}"
        ));
        // SAFETY: never submitted.
        unsafe { gpu.device.free_command_buffers(command.pool, &[prelude]) };
        return None;
    }
    Some(prelude)
}

/// `-[MTLCommandBuffer commit]`: settle what the guest is owed now, and leave
/// the end of the recording and its submission to the recorder.
pub(super) unsafe extern "C" fn commit(receiver: Id, _sel: Sel) {
    // SAFETY: commit implicitly reserves a place if enqueue was not called.
    unsafe { enqueue(receiver, _sel) };
    // SAFETY: a command buffer of this crate's.
    let handle = unsafe { CommandHandle::of(receiver) };
    if !std::mem::take(&mut handle.recording) {
        return;
    }
    // Before the recorder has it, which moves the status on from here.
    handle.completion.set(2); // MTLCommandBufferStatusCommitted
    let packet = CommitPacket {
        carried: carry_modified(handle),
        kept: std::mem::take(&mut handle.kept),
        arena: std::mem::take(&mut handle.arena),
        scheduled_handlers: std::mem::take(&mut handle.scheduled_handlers),
        completed_handlers: std::mem::take(&mut handle.completed_handlers),
        presents: std::mem::take(&mut handle.presents),
    };
    handle.commit(receiver, packet);
}

/// End the recording of a command buffer the guest committed, and submit it.
pub(super) fn finish_recording(receiver: Id, packet: CommitPacket) {
    // SAFETY: the caller has this command buffer's recorder half.
    let command = unsafe { CommandBuffer::of(receiver) };
    let CommitPacket {
        mut kept,
        mut arena,
        carried,
        scheduled_handlers,
        completed_handlers,
        presents,
    } = packet;
    command.recording = false;
    // An encoder the guest never ended records nothing more.
    command.encoder = None;
    let gpu = command.gpu;
    // Later submissions, and the presentation of what this one drew, see
    // everything it wrote.
    command.flush_hazards();
    let surface_copies = command.synchronize_surfaces(&kept);
    command.make_writes_host_visible();
    if command.timestamps != vk::QueryPool::null() {
        // SAFETY: recording into this command buffer, which has not ended.
        unsafe {
            gpu.device.cmd_write_timestamp(
                command.command_buffer,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                command.timestamps,
                1,
            )
        };
    }
    // Everything the command buffer holds moves into the submission before
    // recording is ended, because a `Submission` is the only thing which knows
    // how to give it all back: `dealloc` cleans up only a command buffer which
    // is still recording, so a failure between the two would otherwise strand
    // the pool, the fence, the descriptor pools, the retained objects and
    // every handler for good.
    let prelude = resolve_snapshots(command, carried);
    kept.append(&mut command.retained);
    arena.adopt(&mut command.arena);
    let mut batches = std::mem::take(&mut command.batches);
    batches.push(gpu::Batch {
        waits: std::mem::take(&mut command.waits),
        command_buffer: command.command_buffer,
        signals: Vec::new(),
    });
    let waits_for_event = batches.iter().any(|batch| !batch.waits.is_empty());
    let mut submission = Some(Submission {
        gpu,
        timestamps: std::mem::replace(&mut command.timestamps, vk::QueryPool::null()),
        occlusion_pools: command.occlusion.take_pools(),
        pool: command.pool,
        command_buffer: batches[0].command_buffer,
        split_buffers: batches[1..]
            .iter()
            .map(|batch| batch.command_buffer)
            .collect(),
        fence: command.fence,
        descriptor_pools: {
            command.written_sets.clear();
            std::mem::take(&mut command.descriptor_pools)
        },
        retained: {
            command.retained_set.clear();
            kept
        },
        uploads: arena.chunks,
        staging: arena.staging,
        surface_copies,
        framebuffers: std::mem::take(&mut command.framebuffers),
        secondaries: std::mem::take(&mut command.secondaries),
        captures: std::mem::take(&mut command.captures),
        completed_handlers,
        presents,
        object: OwnedObjcRef::retain(receiver),
        serial: 0,
        completion: Arc::clone(&command.completion),
        scheduled_time: 0.0,
        profile: command.profile.take(),
        waits_for_event: false,
        failure: None,
        signal: command.fence,
    });
    if waits_for_event {
        submission
            .as_mut()
            .expect("pending submission")
            .begin_event_wait();
    }
    if let Some(prelude) = prelude {
        // Ahead of everything this command buffer recorded, which has no
        // event wait before its snapshotted copies.
        batches.insert(0, gpu::Batch::plain(prelude));
        submission
            .as_mut()
            .expect("pending submission")
            .split_buffers
            .push(prelude);
    }
    // SAFETY: recording began when the command buffer was made.
    if let Err(error) = unsafe { gpu.device.end_command_buffer(command.command_buffer) } {
        gpu::trace(format!("vkEndCommandBuffer failed with {error:?}"));
        command.completion.set(5); // MTLCommandBufferStatusError
        for block in scheduled_handlers {
            // SAFETY: the retained block reference is transferred to the
            // handler worker, and `receiver` is live during this call.
            unsafe { crate::completion::deliver(block.into_raw(), receiver) };
        }
        // Nothing reached the queue, so the fence never signals: `finish`
        // returns every resource and delivers the completion handlers with
        // the error status.
        submission
            .take()
            .expect("unrecorded command")
            .finish(Err(format!("vkEndCommandBuffer failed with {error:?}")));
        // SAFETY: the command buffer retains its queue.
        unsafe { object::body_ref::<CommandQueue>(command.queue) }.submit_ready(receiver, None);
        return;
    }
    gpu.submissions.start(gpu);
    let mut submission = submission.take().expect("pending submission");
    let commit = gpu::Commit {
        batches,
        fence: command.fence,
        submitted: Box::new(move |serial, result, signal| {
            let object = submission.object.as_id();
            submission.serial = serial;
            submission.signal = signal;
            match result {
                Ok(()) => {
                    submission.scheduled_time = darwin::mach::media_time();
                    submission.completion.set(3); // MTLCommandBufferStatusScheduled
                }
                Err(reason) => {
                    gpu::trace(format!("command buffer submission failed: {reason}"));
                    submission.completion.set(5); // MTLCommandBufferStatusError
                    // Finished by the completion worker, in order and with no
                    // lock held; the error status is installed then.
                    submission.failure = Some(reason);
                }
            }
            for block in scheduled_handlers {
                // SAFETY: the retained block reference is transferred to the
                // handler worker, and the submission retains `object`.
                unsafe { crate::completion::deliver(block.into_raw(), object) };
            }
            if submission.failure.is_none() {
                submission.schedule_presents();
            }
            gpu.submissions.push(submission);
        }),
    };
    // SAFETY: the command buffer retains its queue.
    unsafe { object::body_ref::<CommandQueue>(command.queue) }.submit_ready(receiver, Some(commit));
}

pub(super) unsafe extern "C" fn wait_until_completed(receiver: Id, _sel: Sel) {
    // SAFETY: a command buffer of this crate's.
    unsafe { CommandHandle::of(receiver) }
        .completion
        .wait_for(|status| status >= 4);
}

pub(super) unsafe extern "C" fn wait_until_scheduled(receiver: Id, _sel: Sel) {
    // SAFETY: as above. Error is also terminal and must release the waiter.
    unsafe { CommandHandle::of(receiver) }
        .completion
        .wait_for(|status| status >= 3);
}

pub(super) unsafe extern "C" fn present_drawable(receiver: Id, _sel: Sel, drawable: Id) {
    if drawable.is_null() {
        return;
    }
    // SAFETY: a command buffer of this crate's.
    let command = unsafe { CommandHandle::of(receiver) };
    if crate::present::submit(drawable) {
        command.presents.push(OwnedObjcRef::retain(drawable));
    }
}

fn present_drawable_timed(receiver: Id, drawable: Id, timing: crate::present::Timing) {
    if drawable.is_null() {
        return;
    }
    // SAFETY: a command buffer of this crate's.
    let command = unsafe { CommandHandle::of(receiver) };
    if crate::present::submit_timed(drawable, timing) {
        command.presents.push(OwnedObjcRef::retain(drawable));
    }
}

pub(super) unsafe extern "C" fn present_drawable_at_time(
    receiver: Id,
    _sel: Sel,
    drawable: Id,
    time: f64,
) {
    present_drawable_timed(receiver, drawable, crate::present::Timing::At(time));
}

pub(super) unsafe extern "C" fn present_drawable_after_minimum_duration(
    receiver: Id,
    _sel: Sel,
    drawable: Id,
    duration: f64,
) {
    present_drawable_timed(
        receiver,
        drawable,
        crate::present::Timing::AfterMinimumDuration(duration),
    );
}

/// `-encodeSignalEvent:value:`: the event reaches `value` once everything
/// encoded before it has completed.
pub(super) unsafe extern "C" fn encode_signal_event(
    receiver: Id,
    _sel: Sel,
    event: Id,
    value: u64,
) {
    // SAFETY: a command buffer of this crate's.
    let command = unsafe { here(receiver) };
    if let Some(semaphore) = event_semaphore(command, event) {
        // SAFETY: event_semaphore checked the class and retained its live body.
        let submitted_value = unsafe { object::body_ref::<crate::event::Event>(event) }
            .submitted_value
            .clone();
        split(
            command,
            vec![gpu::EventSignal {
                semaphore,
                value,
                submitted_value,
            }],
            Vec::new(),
        );
    }
}

/// `-encodeWaitForEvent:value:`: nothing encoded after this starts until the
/// event reaches `value`.
pub(super) unsafe extern "C" fn encode_wait_for_event(
    receiver: Id,
    _sel: Sel,
    event: Id,
    value: u64,
) {
    // SAFETY: a command buffer of this crate's.
    let command = unsafe { here(receiver) };
    if let Some(semaphore) = event_semaphore(command, event) {
        split(command, Vec::new(), vec![(semaphore, value)]);
    }
}

/// The command buffer itself, for an event which splits it.
///
/// # Safety
/// `receiver` is a command buffer of this crate's, called by the guest.
unsafe fn here<'a>(receiver: Id) -> &'a mut CommandBuffer {
    record_here(receiver);
    // SAFETY: the caller guarantees the class, and nothing is outstanding.
    unsafe { CommandBuffer::of(receiver) }
}

/// The timeline behind `event`, which the command buffer keeps alive until
/// its work is done.
fn event_semaphore(command: &mut CommandBuffer, event: Id) -> Option<vk::Semaphore> {
    if !command.recording || command.secondary {
        return None;
    }
    if !object::is_kind(event, c"RosemaryMTLEvent")
        && !object::is_kind(event, c"RosemaryMTLSharedEvent")
    {
        gpu::trace("an event encoded into a command buffer is not an MTLEvent of this device");
        return None;
    }
    command.retain(event);
    // SAFETY: an event of this crate's, checked above.
    Some(unsafe { object::body_ref::<crate::event::Event>(event) }.semaphore)
}

/// End the recording so far as one batch, signalling `signals` once it is
/// done, and continue in a new command buffer that first waits for `waits`.
/// Vulkan waits and signals only between submitted batches, and Metal allows
/// either between any two encoders.
fn split(
    command: &mut CommandBuffer,
    signals: Vec<gpu::EventSignal>,
    waits: Vec<(vk::Semaphore, u64)>,
) {
    let gpu = command.gpu;
    // Work on another queue waiting for the signal, or the CPU waiting on a
    // shared event, reads what came before.
    command.flush_hazards();
    command.make_writes_host_visible();
    let allocate = vk::CommandBufferAllocateInfo::default()
        .command_pool(command.pool)
        .level(vk::CommandBufferLevel::PRIMARY)
        .command_buffer_count(1);
    // SAFETY: the pool belongs to this recording command buffer.
    let next = match unsafe { gpu.device.allocate_command_buffers(&allocate) } {
        Ok(buffers) => buffers[0],
        Err(error) => {
            gpu::trace(format!(
                "vkAllocateCommandBuffers for an event failed with {error:?}"
            ));
            return;
        }
    };
    let begin =
        vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
    // SAFETY: freshly allocated; the current one is still recording, and no
    // encoder is open, which Metal requires around an event.
    let switched = unsafe { gpu.device.begin_command_buffer(next, &begin) }
        .and_then(|()| unsafe { gpu.device.end_command_buffer(command.command_buffer) });
    if let Err(error) = switched {
        gpu::trace(format!(
            "splitting a command buffer at an event failed with {error:?}"
        ));
        // SAFETY: never submitted.
        unsafe { gpu.device.free_command_buffers(command.pool, &[next]) };
        return;
    }
    command.batches.push(gpu::Batch {
        waits: std::mem::replace(&mut command.waits, waits),
        command_buffer: std::mem::replace(&mut command.command_buffer, next),
        signals,
    });
}
