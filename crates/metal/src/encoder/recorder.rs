//! Recording Vulkan commands on a thread of their own.
//!
//! A program calls its encoders from the thread which also builds its frame,
//! and turning those calls into Vulkan commands is a large share of that
//! thread's time. An encoder's method therefore only notes what was asked as
//! an [`Op`]; the device's recorder thread runs the ops, in the order the
//! guest made them, against the [`Encoder`] which records them.
//!
//! A command buffer object has two halves. The [`CommandHandle`] is the
//! guest's: its handlers, its drawables, the objects it keeps alive and the
//! ops not yet handed over. The [`CommandBuffer`] is the recorder's, and only
//! one thread has it at a time: the recorder thread while ops of this command
//! buffer are outstanding, and afterwards whichever thread [`record_here`]
//! gave it back to. What the guest is owed before a method returns - a copy of
//! bytes it passed, a reference to an object it named - is settled on its own
//! thread, when the op is made.

use super::*;
use std::collections::VecDeque;
use std::sync::Once;
use std::sync::atomic::AtomicU64;

/// Ops handed over at a time. Large enough that the queue's lock is rare,
/// small enough that the recorder starts while the guest is still encoding.
const CHUNK_OPS: usize = 512;

/// Chunks which may wait for the recorder before the guest waits for it.
const BACKLOG: usize = 256;

/// Emptied op buffers kept for the next chunks.
const SPARE_CHUNKS: usize = 64;

/// How many times an idle recorder looks for more work before it sleeps. The
/// guest's next chunk is usually microseconds away, and waking a sleeping
/// thread costs the guest a system call.
const IDLE_SPINS: u32 = 2000;

/// `ROSEMARY_METAL_RECORDER_THREAD`: whether encoders record on a thread of
/// their own. On unless it is `0`, or the host has too few processors for the
/// thread not to take the guest's own.
fn enabled() -> bool {
    const FEWEST_PROCESSORS: usize = 4;
    #[static_init::dynamic]
    static ON: bool = match std::env::var("ROSEMARY_METAL_RECORDER_THREAD") {
        Ok(value) => value != "0",
        Err(_) => std::thread::available_parallelism()
            .is_ok_and(|processors| processors.get() >= FEWEST_PROCESSORS),
    };
    *ON
}

/// One encoder call. The frequent ones have a variant; the rest are closures.
pub(super) enum Op {
    /// Begin a compute or blit encoder.
    Begin {
        kind: Kind,
        concurrent: bool,
    },
    /// Begin a render encoder over this pass, copied from the guest's
    /// descriptor, which it may change as soon as the encoder is made.
    BeginRender(Box<RenderPassDescriptor>),
    /// The same for a parallel encoder's pass, begun for its sub-encoders.
    BeginParallel(Box<RenderPassDescriptor>),
    End,
    SetBuffer {
        stage: u8,
        index: u32,
        buffer: Id,
        offset: u64,
    },
    SetBufferOffset {
        stage: u8,
        index: u32,
        offset: u64,
    },
    /// `-setBytes:`, its bytes already in upload memory.
    SetUpload {
        stage: u8,
        index: u32,
        buffer: vk::Buffer,
        offset: u64,
        length: u32,
    },
    SetTexture {
        stage: u8,
        index: u32,
        texture: Id,
    },
    SetSampler {
        stage: u8,
        index: u32,
        sampler: Id,
    },
    SetRenderPipeline(Id),
    SetDepthStencil(Id),
    SetCullMode(u64),
    SetWinding(u64),
    SetFillMode(u64),
    SetDepthClip(u64),
    SetDepthBias(DepthBias),
    SetStencilReference(u32),
    SetViewport(vk::Viewport),
    SetScissor(vk::Rect2D),
    Draw {
        primitive: u8,
        first: u32,
        count: u32,
        instances: u32,
        base_instance: u32,
    },
    DrawIndexed(DrawIndexed),
    Call(Box<dyn FnOnce(&mut Encoder)>),
}

const _: () = assert!(size_of::<Op>() <= 48);

// SAFETY: the objects ops name are kept by the command buffer's handle until
// its work is done, and an op's closure owns everything else it uses.
unsafe impl Send for Op {}

#[derive(Clone, Copy)]
pub(super) struct DrawIndexed {
    pub buffer: Id,
    pub offset: u64,
    pub count: u32,
    pub instances: u32,
    pub base_vertex: i32,
    pub base_instance: u32,
    pub primitive: u8,
    pub index_type: u8,
}

impl Op {
    /// Run one op on the encoder it was called on.
    fn run(self, encoder: &mut Encoder) {
        match self {
            Op::Begin { .. } | Op::BeginRender(_) | Op::BeginParallel(_) => {
                unreachable!("makes an encoder")
            }
            Op::End => encoder.end(),
            Op::SetBuffer {
                stage,
                index,
                buffer,
                offset,
            } => encoder.set_buffer(stage as usize, index as usize, buffer, offset),
            Op::SetBufferOffset {
                stage,
                index,
                offset,
            } => encoder.set_buffer_offset(stage as usize, index as usize, offset),
            Op::SetUpload {
                stage,
                index,
                buffer,
                offset,
                length,
            } => encoder.set_upload(
                stage as usize,
                index as usize,
                buffer,
                offset,
                u64::from(length),
            ),
            Op::SetTexture {
                stage,
                index,
                texture,
            } => encoder.set_texture(stage as usize, index as usize, texture),
            Op::SetSampler {
                stage,
                index,
                sampler,
            } => encoder.set_sampler(stage as usize, index as usize, sampler),
            Op::SetRenderPipeline(pipeline) => encoder.set_render_pipeline(pipeline),
            Op::SetDepthStencil(state) => encoder.set_depth_stencil(state),
            Op::SetCullMode(value) => encoder.set_cull_mode(value),
            Op::SetWinding(value) => encoder.set_front_facing_winding(value),
            Op::SetFillMode(value) => encoder.set_triangle_fill_mode(value),
            Op::SetDepthClip(value) => encoder.set_depth_clip_mode(value),
            Op::SetDepthBias(bias) => encoder.set_depth_bias(bias),
            Op::SetStencilReference(value) => encoder.set_stencil_references(value, value),
            Op::SetViewport(viewport) => encoder.viewports.set_one(viewport),
            Op::SetScissor(rectangle) => encoder.viewports.set_scissor(rectangle),
            Op::Draw {
                primitive,
                first,
                count,
                instances,
                base_instance,
            } => encoder.draw(u64::from(primitive), first, count, instances, base_instance),
            Op::DrawIndexed(draw) => encoder.draw_indexed(draw),
            Op::Call(call) => call(encoder),
        }
    }
}

/// What a guest thread did at `-commit` for the recorder to finish with.
pub(super) struct CommitPacket {
    pub kept: Vec<OwnedObjcRef>,
    pub arena: UploadArena,
    pub carried: Vec<Carried>,
    pub scheduled_handlers: Vec<OwnedBlock>,
    pub completed_handlers: Vec<OwnedBlock>,
    pub presents: Vec<OwnedObjcRef>,
}

/// Ops of one command buffer, and its commit if they end with it.
struct Chunk {
    command: OwnedObjcRef,
    ops: Vec<Op>,
    commit: Option<Box<CommitPacket>>,
}

/// The device's recorder thread and the chunks it has yet to run.
#[derive(Default)]
pub(crate) struct Recorder {
    state: Mutex<State>,
    ready: Condvar,
    settled: Condvar,
    /// Tickets of the chunks handed over, for an idle recorder to watch.
    published: AtomicU64,
    started: Once,
}

#[derive(Default)]
struct State {
    chunks: VecDeque<Chunk>,
    spare: Vec<Vec<Op>>,
    published: u64,
    done: u64,
    /// The ticket of the last chunk which ended with a commit.
    last_commit: u64,
    sleeping: bool,
    waiting: usize,
    /// The process is exiting, and nothing more is recorded.
    closed: bool,
}

/// How long exit waits for what was handed over to be recorded.
const EXIT_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

std::thread_local! {
    static IS_RECORDER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl Recorder {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("Metal recorder")
    }

    fn fresh_ops(&self) -> Vec<Op> {
        let spare = self.lock().spare.pop();
        spare.unwrap_or_else(|| Vec::with_capacity(CHUNK_OPS))
    }

    /// Hand `chunk` over, answering its ticket.
    fn publish(&'static self, chunk: Chunk) -> u64 {
        self.started.call_once(|| {
            std::thread::Builder::new()
                .name("metal:record".to_string())
                .spawn(move || self.work())
                .expect("a thread for Metal recording");
            close_at_exit();
        });
        let mut state = self.lock();
        while state.chunks.len() >= BACKLOG && !IS_RECORDER.get() {
            stats::count(Counter::RecorderBacklogWaits);
            state.waiting += 1;
            state = self.settled.wait(state).expect("Metal recorder");
            state.waiting -= 1;
        }
        if state.closed {
            // Its objects are the exiting process's to reclaim.
            std::mem::forget(chunk);
            return state.published;
        }
        state.published += 1;
        let ticket = state.published;
        if chunk.commit.is_some() {
            state.last_commit = ticket;
        }
        state.chunks.push_back(chunk);
        stats::peak(Counter::RecorderBacklog, state.chunks.len() as u64);
        let sleeping = state.sleeping;
        drop(state);
        self.published.store(ticket, Ordering::Release);
        if sleeping {
            self.ready.notify_one();
        }
        ticket
    }

    /// Wait until the chunk with `ticket` has been recorded.
    fn wait(&self, ticket: u64) {
        if IS_RECORDER.get() {
            return;
        }
        let mut state = self.lock();
        while state.done < ticket {
            state.waiting += 1;
            state = self.settled.wait(state).expect("Metal recorder");
            state.waiting -= 1;
        }
    }

    /// Wait until everything committed so far has reached its queue. Work
    /// which goes to the device by another way than a command buffer, and must
    /// follow the guest's commits, waits here first.
    pub(crate) fn wait_for_commits(&self) {
        let last = self.lock().last_commit;
        self.wait(last);
    }

    /// Record what was handed over and nothing after it.
    fn close(&self) {
        let mut state = self.lock();
        state.closed = true;
        if IS_RECORDER.get() {
            return;
        }
        state.waiting += 1;
        let last = state.published;
        let (mut state, _) = self
            .settled
            .wait_timeout_while(state, EXIT_WAIT, |state| state.done < last)
            .expect("Metal recorder");
        state.waiting -= 1;
    }

    fn work(&self) {
        // A panic would leave every waiter waiting. Recording on the guest's
        // thread, one could not unwind into the guest and ended the process.
        struct Abort;
        impl Drop for Abort {
            fn drop(&mut self) {
                std::process::abort();
            }
        }
        let _abort = Abort;
        crate::enter_darwin_thread();
        IS_RECORDER.set(true);
        let mut done = 0;
        loop {
            for _ in 0..IDLE_SPINS {
                if self.published.load(Ordering::Acquire) > done {
                    break;
                }
                std::hint::spin_loop();
            }
            let mut state = self.lock();
            let mut chunk = loop {
                if let Some(chunk) = state.chunks.pop_front() {
                    break chunk;
                }
                state.sleeping = true;
                state = self.ready.wait(state).expect("Metal recorder");
                state.sleeping = false;
            };
            drop(state);
            stats::timed(Counter::RecorderMicros, || {
                // The last reference to an object may go here, and run the
                // guest's `dealloc`.
                let _darwin = darwin::tls::DarwinThread::enter();
                run(chunk.command.as_id(), chunk.ops.drain(..));
                if let Some(packet) = chunk.commit.take() {
                    finish_recording(chunk.command.as_id(), *packet);
                }
                drop(chunk.command);
            });
            done += 1;
            let mut state = self.lock();
            state.done = done;
            if chunk.ops.capacity() >= CHUNK_OPS && state.spare.len() < SPARE_CHUNKS {
                state.spare.push(chunk.ops);
            }
            if state.waiting > 0 {
                self.settled.notify_all();
            }
        }
    }
}

/// Have every recorder out of the driver before `exit` runs the driver's own
/// handlers. Those were registered when it was loaded, so they run after this
/// one.
fn close_at_exit() {
    static HOOK: Once = Once::new();
    extern "C" fn at_exit() {
        crate::vulkan::opened_gpus().for_each(|gpu| gpu.recorder.close());
    }
    HOOK.call_once(|| {
        // SAFETY: registers a function which lives as long as the process.
        if unsafe { libc::atexit(at_exit) } != 0 {
            crate::gpu::trace("Metal recorder: atexit registration failed");
        }
    });
}

/// Run `ops` on the encoder `command` has open.
fn run(command: Id, ops: impl Iterator<Item = Op>) {
    // SAFETY: the calling thread has this command buffer's recorder half.
    // Taken out of it while ops run, since they reach the command buffer too.
    let mut encoder = unsafe { CommandBuffer::of(command) }.encoder.take();
    for op in ops {
        match op {
            Op::Begin { kind, concurrent } => {
                let mut opened = Encoder::new(command, kind);
                opened.concurrent = concurrent;
                encoder = Some(opened);
            }
            Op::BeginRender(descriptor) => {
                let mut opened = Encoder::new(command, Kind::Render);
                begin_render_pass(&mut opened, &descriptor, false);
                encoder = Some(opened);
            }
            Op::BeginParallel(descriptor) => {
                let mut opened = Encoder::new(command, Kind::Render);
                begin_render_pass(&mut opened, &descriptor, true);
                encoder = Some(opened);
            }
            Op::End => {
                if let Some(mut encoder) = encoder.take() {
                    encoder.end();
                }
            }
            op => {
                // A call after `-endEncoding` has nothing to record into.
                if let Some(encoder) = &mut encoder {
                    op.run(encoder);
                }
            }
        }
    }
    // SAFETY: as above; no op's borrow is left.
    unsafe { CommandBuffer::of(command) }.encoder = encoder;
}

/// A command buffer's object: the guest's half and the recorder's.
pub(crate) struct CommandObject {
    handle: CommandHandle,
    recorder: CommandBuffer,
}

impl CommandObject {
    pub(super) fn new(recorder: CommandBuffer) -> Self {
        let deferred = !recorder.secondary && enabled();
        let room = RETAINED_LAST.load(Ordering::Relaxed);
        let room = if recorder.secondary { 0 } else { room };
        Self {
            handle: CommandHandle {
                gpu: recorder.gpu,
                queue: objc::arc::retain(recorder.queue),
                completion: Arc::clone(&recorder.completion),
                recording: true,
                deferred,
                ops: match deferred {
                    true => recorder.gpu.recorder.fresh_ops(),
                    false => Vec::new(),
                },
                ticket: 0,
                kept: Vec::with_capacity(room),
                kept_set: AddressSet::with_capacity_and_hasher(room, Default::default()),
                arena: UploadArena::default(),
                scheduled_handlers: Vec::new(),
                completed_handlers: Vec::new(),
                presents: Vec::new(),
            },
            recorder,
        }
    }
}

/// How many objects the last committed command buffer kept: a game's frames
/// are alike, so the next one starts with room for as many rather than
/// growing its list and set from nothing again.
static RETAINED_LAST: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The guest's half of a command buffer. Metal has one thread at a time use a
/// command buffer and its encoders.
pub(super) struct CommandHandle {
    pub gpu: &'static Gpu,
    /// Retained.
    pub queue: Id,
    pub completion: Arc<CommandCompletion>,
    /// Whether `-commit` is still to come.
    pub recording: bool,
    /// Whether encoders made now record on the recorder thread.
    deferred: bool,
    ops: Vec<Op>,
    /// The last chunk of this command buffer handed over.
    ticket: u64,
    /// Objects the guest bound or named, retained until the work completes.
    /// Each is retained once however often it is bound.
    pub kept: Vec<OwnedObjcRef>,
    kept_set: AddressSet,
    /// Upload memory filled on the guest's thread.
    pub arena: UploadArena,
    pub scheduled_handlers: Vec<OwnedBlock>,
    pub completed_handlers: Vec<OwnedBlock>,
    /// Drawables `-presentDrawable:` asked for, presented once the work is
    /// on the queue.
    pub presents: Vec<OwnedObjcRef>,
}

impl CommandHandle {
    /// # Safety
    /// `command` is a command buffer of this crate's, used by this thread.
    pub unsafe fn of<'a>(command: Id) -> &'a mut Self {
        // SAFETY: the caller guarantees the class; the recorder's half is not
        // part of the borrow.
        unsafe {
            &mut *std::ptr::addr_of_mut!((*object::body_ptr::<CommandObject>(command)).handle)
        }
    }

    pub fn keep(&mut self, object: Id) {
        if !object.is_null() && self.kept_set.insert(object as usize) {
            self.kept.push(OwnedObjcRef::retain(object));
        }
    }

    #[inline]
    fn push(&mut self, command: Id, op: Op) {
        self.ops.push(op);
        if self.ops.len() >= CHUNK_OPS {
            self.hand_over(command);
        }
    }

    /// Hand over the ops made so far, so that none wait on a command buffer
    /// the guest may never commit.
    fn hand_over(&mut self, command: Id) {
        if self.ops.is_empty() {
            return;
        }
        let recorder = &self.gpu.recorder;
        self.ticket = recorder.publish(Chunk {
            command: OwnedObjcRef::retain(command),
            ops: std::mem::replace(&mut self.ops, recorder.fresh_ops()),
            commit: None,
        });
    }

    /// Finish recording with `packet`, behind every command buffer committed
    /// before this one.
    pub fn commit(&mut self, command: Id, packet: CommitPacket) {
        RETAINED_LAST.store(packet.kept.len(), Ordering::Relaxed);
        self.kept_set.clear();
        if !enabled() {
            return finish_recording(command, packet);
        }
        self.ticket = self.gpu.recorder.publish(Chunk {
            command: OwnedObjcRef::retain(command),
            ops: std::mem::take(&mut self.ops),
            commit: Some(Box::new(packet)),
        });
    }
}

impl CommandBuffer {
    /// The recorder's half of a command buffer.
    ///
    /// # Safety
    /// `command` is a command buffer of this crate's, and this thread is the
    /// one which has its recorder half; see the module's documentation.
    pub(super) unsafe fn of<'a>(command: Id) -> &'a mut Self {
        // SAFETY: the caller guarantees the class and the exclusive use; the
        // guest's half is not part of the borrow.
        unsafe {
            &mut *std::ptr::addr_of_mut!((*object::body_ptr::<CommandObject>(command)).recorder)
        }
    }
}

/// Record what is outstanding for `command`, and have every later call on it
/// record on the guest's own thread. For work which is recorded by several
/// guest threads, or which splits the command buffer.
pub(super) fn record_here(command: Id) {
    // SAFETY: a command buffer of this crate's, called by the guest.
    let handle = unsafe { CommandHandle::of(command) };
    if !std::mem::take(&mut handle.deferred) {
        return;
    }
    handle.hand_over(command);
    stats::count(Counter::RecorderDrains);
    handle.gpu.recorder.wait(handle.ticket);
}

/// Wait until every call made on `command` so far has been recorded.
#[cfg(test)]
pub(crate) fn settle_for_test(command: Id) {
    // SAFETY: a command buffer a test made on this thread.
    let handle = unsafe { CommandHandle::of(command) };
    if handle.deferred {
        handle.hand_over(command);
        handle.gpu.recorder.wait(handle.ticket);
    }
}

/// What a guest last bound at each of a stage's slots.
struct Bound {
    buffers: [[(Id, u64); SLOTS]; STAGES],
    textures: [[Id; SLOTS]; STAGES],
    samplers: [[Id; SLOTS]; STAGES],
    render_pipeline: Id,
    depth_stencil: Id,
    index_buffer: Id,
}

impl Bound {
    const NOTHING: Self = Self {
        buffers: [[(std::ptr::null_mut(), 0); SLOTS]; STAGES],
        textures: [[std::ptr::null_mut(); SLOTS]; STAGES],
        samplers: [[std::ptr::null_mut(); SLOTS]; STAGES],
        render_pipeline: std::ptr::null_mut(),
        depth_stencil: std::ptr::null_mut(),
        index_buffer: std::ptr::null_mut(),
    };
}

/// The object a guest encodes with.
pub(crate) struct EncoderHandle {
    /// Retained: an encoder uses its command buffer for as long as it lives.
    command: Id,
    /// The encoder itself where this command buffer records on the guest's
    /// thread; otherwise the recorder has it.
    here: Option<Box<Encoder>>,
    /// Rebinding what a slot holds is common and records nothing.
    bound: Bound,
}

impl EncoderHandle {
    /// # Safety
    /// `receiver` is a command encoder of this crate's.
    #[inline]
    pub unsafe fn of<'a>(receiver: Id) -> &'a mut Self {
        // SAFETY: the caller guarantees the class.
        unsafe { object::body::<EncoderHandle>(receiver) }
    }

    /// A new encoder on `command`, vended autoreleased as Metal vends one.
    pub fn vend(command: Id, begin: Op) -> Id {
        // SAFETY: a command buffer of this crate's, called by the guest.
        let handle = unsafe { CommandHandle::of(command) };
        let here = if handle.deferred {
            handle.push(command, begin);
            None
        } else {
            run(command, std::iter::once(begin));
            // SAFETY: nothing of this command buffer is outstanding.
            unsafe { CommandBuffer::of(command) }.encoder.take()
        };
        objc::arc::autorelease(object::make_with(c"RosemaryMTLCommandEncoder", move || {
            EncoderHandle {
                command: objc::arc::retain(command),
                here,
                bound: Bound::NOTHING,
            }
        }))
    }

    /// The encoder behind an object made after [`record_here`].
    pub fn here(&mut self) -> &mut Encoder {
        self.here.as_mut().expect("recorded on this thread")
    }

    pub fn keep(&mut self, object: Id) {
        // SAFETY: the command buffer this encoder retains.
        unsafe { CommandHandle::of(self.command) }.keep(object);
    }

    /// Copy `bytes` into upload memory which lives until the work completes.
    pub fn upload(&mut self, bytes: &[u8]) -> Option<(vk::Buffer, u64)> {
        // SAFETY: as above.
        let handle = unsafe { CommandHandle::of(self.command) };
        let (buffer, offset, contents) = handle.arena.reserve(handle.gpu, bytes.len() as u64)?;
        // SAFETY: `reserve` handed out these `bytes.len()` mapped bytes once.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), contents, bytes.len()) };
        Some((buffer, offset))
    }

    pub fn gpu(&self) -> &'static Gpu {
        // SAFETY: as above.
        unsafe { CommandHandle::of(self.command) }.gpu
    }

    #[inline]
    pub fn emit(&mut self, op: Op) {
        match &mut self.here {
            Some(encoder) => op.run(encoder),
            // SAFETY: as above.
            None => unsafe { CommandHandle::of(self.command) }.push(self.command, op),
        }
    }

    pub fn call(&mut self, call: impl FnOnce(&mut Encoder) + 'static) {
        match &mut self.here {
            Some(encoder) => call(encoder),
            None => self.emit(Op::Call(Box::new(call))),
        }
    }

    pub fn end(&mut self) {
        self.emit(Op::End);
        if self.here.is_none() {
            // SAFETY: as above.
            unsafe { CommandHandle::of(self.command) }.hand_over(self.command);
        }
    }

    #[inline]
    pub fn set_buffer(&mut self, stage: usize, index: u64, buffer: Id, offset: u64) {
        let op = Op::SetBuffer {
            stage: stage as u8,
            index: index as u32,
            buffer,
            offset,
        };
        let Some(slot) = self.bound.buffers[stage].get_mut(index as usize) else {
            // No slot the encoder tracks, but Metal retains it all the same.
            return self.keep(buffer);
        };
        let (bound, at) = std::mem::replace(slot, (buffer, offset));
        if buffer.is_null() || bound != buffer {
            self.keep(buffer);
            self.emit(op);
        } else if at != offset {
            self.emit(Op::SetBufferOffset {
                stage: stage as u8,
                index: index as u32,
                offset,
            });
        }
    }

    #[inline]
    pub fn set_buffer_offset(&mut self, stage: usize, index: u64, offset: u64) {
        let Some((buffer, at)) = self.bound.buffers[stage].get_mut(index as usize) else {
            return;
        };
        if !buffer.is_null() && *at == offset {
            return;
        }
        *at = offset;
        self.emit(Op::SetBufferOffset {
            stage: stage as u8,
            index: index as u32,
            offset,
        });
    }

    /// Copied bytes took a slot's place.
    pub fn forget_buffer(&mut self, stage: usize, index: u64) {
        if let Some(slot) = self.bound.buffers[stage].get_mut(index as usize) {
            *slot = (std::ptr::null_mut(), 0);
        }
    }

    #[inline]
    pub fn set_texture(&mut self, stage: usize, index: u64, texture: Id) {
        if let Some(slot) = self.bound.textures[stage].get_mut(index as usize)
            && std::mem::replace(slot, texture) == texture
        {
            return;
        }
        self.keep(texture);
        self.emit(Op::SetTexture {
            stage: stage as u8,
            index: index.min(u64::from(u32::MAX)) as u32,
            texture,
        });
    }

    #[inline]
    pub fn set_sampler(&mut self, stage: usize, index: u64, sampler: Id) {
        if let Some(slot) = self.bound.samplers[stage].get_mut(index as usize)
            && std::mem::replace(slot, sampler) == sampler
        {
            return;
        }
        self.keep(sampler);
        self.emit(Op::SetSampler {
            stage: stage as u8,
            index: index.min(u64::from(u32::MAX)) as u32,
            sampler,
        });
    }

    pub fn set_render_pipeline(&mut self, pipeline: Id) {
        if std::mem::replace(&mut self.bound.render_pipeline, pipeline) == pipeline {
            return;
        }
        self.keep(pipeline);
        if !pipeline.is_null() {
            // SAFETY: only a pipeline of this crate's is ever set.
            self.record_indirect_here(
                &unsafe { object::body_ref::<RenderPipeline>(pipeline) }.layouts,
            );
        }
        self.emit(Op::SetRenderPipeline(pipeline));
    }

    /// Move to the guest's thread for a pipeline which reads argument buffers.
    /// Their records are read as a draw is recorded, and the guest may encode
    /// others or release what they name once the draw's call returns.
    pub fn record_indirect_here(&mut self, layouts: &Layouts) {
        if self.here.is_none() && layouts.indirect.contains(&true) {
            record_here(self.command);
            // SAFETY: nothing of this command buffer is outstanding.
            self.here = unsafe { CommandBuffer::of(self.command) }.encoder.take();
        }
    }

    pub fn set_depth_stencil(&mut self, state: Id) {
        if std::mem::replace(&mut self.bound.depth_stencil, state) == state {
            return;
        }
        self.keep(state);
        self.emit(Op::SetDepthStencil(state));
    }

    #[inline]
    pub fn draw_indexed(&mut self, draw: DrawIndexed) {
        if draw.buffer.is_null() {
            return;
        }
        if std::mem::replace(&mut self.bound.index_buffer, draw.buffer) != draw.buffer {
            self.keep(draw.buffer);
        }
        self.emit(Op::DrawIndexed(draw));
    }
}

/// `-[MTLCommandEncoder dealloc]`.
///
/// An encoder binds nothing of its own: the command buffer keeps every
/// resource bound through it, because that is the object whose recording still
/// refers to them. What is left is the reference to that command buffer.
pub(super) unsafe extern "C" fn encoder_dealloc(receiver: Id, _sel: Sel) {
    // SAFETY: an encoder of this crate's.
    let encoder = unsafe { EncoderHandle::of(receiver) };
    encoder.here = None;
    objc::arc::release(std::mem::replace(
        &mut encoder.command,
        std::ptr::null_mut(),
    ));
    // SAFETY: the body was established by `object::make` and is not read again.
    unsafe { std::ptr::drop_in_place(encoder as *mut EncoderHandle) };
    objc::arc::finalize(receiver);
}

pub(super) unsafe extern "C" fn end_encoding(receiver: Id, _sel: Sel) {
    // SAFETY: an encoder of this crate's.
    unsafe { EncoderHandle::of(receiver) }.end();
}
