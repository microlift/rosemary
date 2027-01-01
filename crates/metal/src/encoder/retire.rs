use super::*;

/// One owned Objective-C reference represented by its transferable address.
/// The wrapper releases exactly once unless ownership is explicitly handed to
/// another executor with [`Self::into_raw`].
pub(super) struct OwnedObjcRef(usize);

// SAFETY: Objective-C reference counts are thread-safe, and uses of the
// pointee still obey each framework object's own synchronization contract.
unsafe impl Send for OwnedObjcRef {}

impl OwnedObjcRef {
    pub(super) fn retain(object: Id) -> Self {
        Self(objc::arc::retain(object) as usize)
    }

    /// Take over a reference the caller owns.
    pub(super) fn from_retained(object: Id) -> Self {
        Self(object as usize)
    }

    pub(super) fn as_id(&self) -> Id {
        self.0 as Id
    }

    pub(super) fn into_raw(self) -> Id {
        let object = self.as_id();
        std::mem::forget(self);
        object
    }
}

impl Drop for OwnedObjcRef {
    fn drop(&mut self) {
        objc::arc::release(self.as_id());
    }
}

/// One owned Objective-C block reference.
pub(super) struct OwnedBlock(usize);

// SAFETY: copied Objective-C blocks may be transferred to the handler worker.
unsafe impl Send for OwnedBlock {}

impl OwnedBlock {
    pub(super) fn from_retained(block: Id) -> Self {
        Self(block as usize)
    }

    pub(super) fn into_raw(self) -> Id {
        let block = self.0 as Id;
        std::mem::forget(self);
        block
    }
}

impl Drop for OwnedBlock {
    fn drop(&mut self) {
        objc::block::release(self.0 as Id);
    }
}

/// A drawable a command buffer presents, back in its layer's ring without
/// having been shown unless it is handed to the presentation thread. Empty
/// once it has been.
pub(super) struct PendingPresent(Option<OwnedObjcRef>);

impl PendingPresent {
    /// Claim `drawable`, or `None` where it is null, not vended, or already
    /// submitted.
    pub(super) fn claim(drawable: Id, timing: Option<crate::present::Timing>) -> Option<Self> {
        let claimed = !drawable.is_null()
            && match timing {
                Some(timing) => crate::present::submit_timed(drawable, timing),
                None => crate::present::submit(drawable),
            };
        claimed.then(|| Self(Some(OwnedObjcRef::retain(drawable))))
    }

    fn schedule(mut self) {
        if let Some(drawable) = self.0.take() {
            crate::present::enqueue(drawable.into_raw());
        }
    }
}

impl Drop for PendingPresent {
    fn drop(&mut self) {
        if let Some(drawable) = &self.0 {
            crate::present::complete(drawable.as_id());
        }
    }
}

/// `MTLCommandBufferStatus`.
pub(super) const COMMAND_BUFFER_NOT_ENQUEUED: u64 = 0;
pub(super) const COMMAND_BUFFER_ENQUEUED: u64 = 1;
pub(super) const COMMAND_BUFFER_COMMITTED: u64 = 2;
pub(super) const COMMAND_BUFFER_SCHEDULED: u64 = 3;
pub(super) const COMMAND_BUFFER_COMPLETED: u64 = 4;
pub(super) const COMMAND_BUFFER_ERROR: u64 = 5;

pub(super) struct CommandCompletion {
    state: Mutex<CommandState>,
    changed: Condvar,
}

impl CommandCompletion {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(CommandState::default()),
            changed: Condvar::new(),
        }
    }

    pub(super) fn get(&self) -> u64 {
        self.state.lock().expect("Metal command state").status
    }

    pub(super) fn set(&self, status: u64) {
        self.state.lock().expect("Metal command state").status = status;
        self.changed.notify_all();
    }

    pub(super) fn finish(&self, status: u64, gpu_times: Option<(f64, f64)>) {
        let mut state = self.state.lock().expect("Metal command state");
        if let Some((start, end)) = gpu_times {
            state.gpu_start_time = start;
            state.gpu_end_time = end;
        }
        state.status = status;
        self.changed.notify_all();
    }

    pub(super) fn gpu_time(&self, end: bool) -> f64 {
        let state = self.state.lock().expect("Metal command state");
        if end {
            state.gpu_end_time
        } else {
            state.gpu_start_time
        }
    }

    pub(super) fn wait_for(&self, predicate: impl Fn(u64) -> bool) {
        let mut state = self.state.lock().expect("Metal command state");
        while !predicate(state.status) {
            state = self.changed.wait(state).expect("Metal command state");
        }
    }
}

#[derive(Default)]
pub(super) struct CommandState {
    status: u64,
    gpu_start_time: f64,
    gpu_end_time: f64,
}

/// Everything whose lifetime is tied to one Vulkan submission.
pub(crate) struct Submission {
    pub(super) gpu: &'static Gpu,
    pub(super) timestamps: vk::QueryPool,
    pub(super) occlusion_pools: Vec<vk::QueryPool>,
    pub(super) pool: vk::CommandPool,
    /// The context's command buffer, and those an encoded event split off.
    pub(super) command_buffer: vk::CommandBuffer,
    pub(super) split_buffers: Vec<vk::CommandBuffer>,
    pub(crate) fence: vk::Fence,
    pub(super) descriptor_pools: Vec<vk::DescriptorPool>,
    pub(super) retained: Vec<OwnedObjcRef>,
    pub(super) arena: UploadArena,
    /// Surfaces this work wrote, and the copies of them to publish.
    pub(super) surface_copies: Vec<(Arc<SurfaceImage>, GpuBuffer)>,
    pub(super) framebuffers: Vec<vk::Framebuffer>,
    /// The parallel render sub-encoders' command buffers this one executed.
    pub(super) secondaries: Vec<gpu::SecondaryContext>,
    pub(super) captures: Vec<crate::capture::Capture>,
    pub(super) completed_handlers: Vec<OwnedBlock>,
    pub(super) presents: Vec<PendingPresent>,
    pub(super) object: OwnedObjcRef,
    pub(crate) serial: u64,
    pub(super) completion: Arc<CommandCompletion>,
    /// Host time when Vulkan accepted this submission, used if this queue has
    /// no device timestamps or reading them fails.
    pub(super) scheduled_time: f64,
    pub(super) profile: Option<Arc<crate::profile::Profile>>,
    /// Counted in `Gpu::event_waits_in_flight` until it finishes.
    pub(super) waits_for_event: bool,
    /// Why the batches never reached the queue, so the fence never signals.
    pub(crate) failure: Option<String>,
    /// Why there were no batches to submit. The fence still signals, in order.
    pub(super) unrecorded: Option<String>,
    /// The fence which signals once this work is done: `fence`, or that of
    /// a later submission it reached the queue together with.
    pub(crate) signal: vk::Fence,
}

impl Submission {
    pub(super) fn begin_event_wait(&mut self) {
        self.waits_for_event = true;
        self.gpu
            .event_waits_in_flight
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    pub(crate) fn transient_bytes(&self) -> u64 {
        self.arena
            .buffers()
            .chain(self.surface_copies.iter().map(|(_, copy)| copy))
            .map(|buffer| buffer.length)
            .chain(self.captures.iter().map(|capture| capture.buffer.length))
            .sum()
    }

    /// Hand the drawables this command buffer presents to the device's
    /// presentation thread, in submission order. Called once the guest work
    /// is on the queue, so the presentation copies land behind it.
    pub(super) fn schedule_presents(&mut self) {
        for drawable in self.presents.drain(..) {
            drawable.schedule();
        }
    }

    pub(crate) fn wait_and_finish(mut self) {
        if let Some(reason) = self.failure.take() {
            return self.finish(Err(reason));
        }
        let result = self.gpu.wait(self.signal);
        stats::timed(Counter::FenceWakeToRetiredMicros, || self.finish(result));
    }

    pub(crate) fn finish(mut self, result: Result<(), String>) {
        // The last reference to a retained object or to the command buffer
        // may run the guest's `dealloc`, which makes guest syscalls.
        let _darwin = darwin::tls::DarwinThread::enter();
        let result = self.unrecorded.take().map_or(result, Err);
        if let Err(reason) = &result {
            gpu::trace(format!("command buffer completion failed: {reason}"));
        }
        let mut gpu_times = None;
        if result.is_ok() && self.timestamps != vk::QueryPool::null() {
            let mut ticks = [0u64; 2];
            // SAFETY: the submission completed, so both queries have results.
            let read = unsafe {
                self.gpu.device.get_query_pool_results(
                    self.timestamps,
                    0,
                    &mut ticks,
                    vk::QueryResultFlags::TYPE_64,
                )
            };
            if read.is_ok() {
                let elapsed = timestamp_delta(ticks[0], ticks[1], self.gpu.timestamp_valid_bits())
                    as f64
                    * self.gpu.timestamp_period()
                    / 1e9;
                let end = darwin::mach::media_time();
                gpu_times = Some((end - elapsed, end));
                if stats::enabled() {
                    stats::add(Counter::GpuMicros, (elapsed * 1e6) as u64);
                }
            }
        }
        if result.is_ok() && gpu_times.is_none() {
            let end = darwin::mach::media_time();
            gpu_times = Some((self.scheduled_time.min(end), end));
        }
        self.gpu.release_timestamp_pool(self.timestamps);
        for pool in self.occlusion_pools.drain(..) {
            self.gpu.release_occlusion_pool(pool);
        }
        if let Some(profile) = self.profile.take() {
            profile.finish(self.gpu, result.is_ok());
        }
        // Only a command buffer which never reached the queue still holds
        // drawables here; its frames are never shown.
        self.presents.clear();
        // The work has completed, so everything the recording referred to and every
        // transient object it created can go.
        crate::capture::finish(self.gpu, std::mem::take(&mut self.captures));
        for framebuffer in self.framebuffers.drain(..) {
            // SAFETY: the submission finished before this point.
            unsafe { self.gpu.device.destroy_framebuffer(framebuffer, None) };
        }
        for pool in self.descriptor_pools.drain(..) {
            // The sets allocated from it are no longer in use.
            self.gpu.release_descriptor_pool(pool);
        }
        self.arena.release();
        for (image, copy) in self.surface_copies.drain(..) {
            if result.is_ok() {
                image.publish(&copy);
            }
            self.gpu.release_staging_buffer(copy);
        }
        for secondary in self.secondaries.drain(..) {
            self.gpu.release_secondary(secondary);
        }
        if std::mem::take(&mut self.waits_for_event) {
            self.gpu
                .event_waits_in_flight
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        }
        self.retained.clear();
        if !self.split_buffers.is_empty() {
            // SAFETY: the submission finished, or never reached the queue,
            // and these were allocated from this pool.
            unsafe {
                self.gpu
                    .device
                    .free_command_buffers(self.pool, &self.split_buffers)
            };
        }
        // The submission finished, or never reached the queue.
        self.gpu.release_context(CommandContext {
            pool: self.pool,
            command_buffer: self.command_buffer,
            fence: self.fence,
        });
        let status = match result {
            Ok(()) => COMMAND_BUFFER_COMPLETED,
            Err(_) => COMMAND_BUFFER_ERROR,
        };
        self.completion.finish(status, gpu_times);
        let object = self.object.as_id();
        for block in self.completed_handlers.drain(..) {
            // SAFETY: `objc_retainBlock` returned a live block, whose reference this
            // gives away, and `object` is retained by this submission.
            unsafe { crate::completion::deliver(block.into_raw(), object) };
        }
        // Released before the scope above ends.
        drop(self);
    }
}

pub(super) fn timestamp_delta(start: u64, end: u64, valid_bits: u32) -> u64 {
    let mask = match valid_bits {
        64.. => u64::MAX,
        bits => (1u64 << bits) - 1,
    };
    end.wrapping_sub(start) & mask
}
