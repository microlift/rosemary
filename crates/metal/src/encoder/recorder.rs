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
//!
//! Guest code never runs on the recorder thread: a handler or a `dealloc`
//! which waited for a command buffer there would wait for itself. So the
//! recorder releases no guest object whose last reference it might hold.

use super::*;
use std::collections::VecDeque;
use std::sync::atomic::AtomicU64;
use std::sync::{MutexGuard, Once};
use std::time::{Duration, Instant};

/// Ops handed over at a time. Large enough that the queue's lock is rare,
/// small enough that the recorder starts while the guest is still encoding.
const CHUNK_OPS: usize = 512;

/// Chunks which may wait for the recorder before the guest waits for it, and
/// how many are left when the guest goes on. The gap keeps a guest which
/// outruns the recorder from sleeping and waking once a chunk.
const BACKLOG: u64 = 256;
const BACKLOG_RESUME: u64 = BACKLOG / 2;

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

/// An object an op names, or null. Only [`CommandHandle::keep`] makes one, so
/// the command buffer holds the object until its work is done and any thread
/// may run the op, however soon the guest lets go of it.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct Kept(Id);

// SAFETY: a reference is held as above, and a resource's or a state object's
// body is only read, or changed under its own locks.
unsafe impl Send for Kept {}

impl Kept {
    const NULL: Self = Self(std::ptr::null_mut());

    pub fn id(self) -> Id {
        self.0
    }

    pub fn is_null(self) -> bool {
        self.0.is_null()
    }
}

/// A pass copied from the guest's descriptor, which it may change or release
/// as soon as the encoder is made, with everything the pass uses kept.
pub(super) struct KeptPass(Box<RenderPassDescriptor>);

// SAFETY: as for `Kept`; the descriptor's own attachment objects are left out.
unsafe impl Send for KeptPass {}

/// One encoder call. The frequent ones have a variant; the rest are closures.
pub(super) enum Op {
    /// Begin a compute or blit encoder.
    Begin {
        kind: Kind,
        concurrent: bool,
    },
    BeginRender(KeptPass),
    /// Begin a parallel encoder's pass, for its sub-encoders.
    BeginParallel(KeptPass),
    End,
    /// `-encodeSignalEvent:value:`, between encoders.
    SignalEvent {
        event: Kept,
        value: u64,
    },
    /// `-encodeWaitForEvent:value:`, between encoders.
    WaitForEvent {
        event: Kept,
        value: u64,
    },
    SetBuffer {
        stage: u8,
        index: u32,
        buffer: Kept,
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
        texture: Kept,
    },
    SetSampler {
        stage: u8,
        index: u32,
        sampler: Kept,
    },
    SetComputePipeline(Kept),
    SetRenderPipeline(Kept),
    SetDepthStencil(Kept),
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
    Call(Box<dyn FnOnce(&mut Encoder) + Send>),
}

const _: () = assert!(size_of::<Op>() <= 48);

#[derive(Clone, Copy)]
pub(super) struct DrawIndexed {
    pub buffer: Kept,
    pub offset: u64,
    pub count: u32,
    pub instances: u32,
    pub base_vertex: i32,
    pub base_instance: u32,
    pub primitive: u8,
    pub index_type: u8,
}

impl Op {
    /// Run one op on the encoder it was called on. Inlined, so that a call
    /// recorded as it is made does not go through an op at all.
    #[inline]
    fn run(self, encoder: &mut Encoder) {
        match self {
            Op::Begin { .. }
            | Op::BeginRender(_)
            | Op::BeginParallel(_)
            | Op::End
            | Op::SignalEvent { .. }
            | Op::WaitForEvent { .. } => unreachable!("not an open encoder's"),
            Op::SetBuffer {
                stage,
                index,
                buffer,
                offset,
            } => encoder.set_buffer(stage as usize, index as usize, buffer.id(), offset),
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
            } => encoder.set_texture(stage as usize, index as usize, texture.id()),
            Op::SetSampler {
                stage,
                index,
                sampler,
            } => encoder.set_sampler(stage as usize, index as usize, sampler.id()),
            Op::SetComputePipeline(pipeline) => encoder.compute_pipeline = pipeline.id(),
            Op::SetRenderPipeline(pipeline) => encoder.set_render_pipeline(pipeline.id()),
            Op::SetDepthStencil(state) => encoder.set_depth_stencil(state.id()),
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
    pub presents: Vec<PendingPresent>,
}

/// A command buffer whose recorder half is the recorder's until the work
/// naming it is done.
///
/// Not a reference, which could turn out to be the last. One which was never
/// committed waits for its work before it goes, and a committed one is held
/// by its queue's reservation until its submission holds it.
struct Lent(Id);

// SAFETY: the object outlives the work as above, and lending it is what gives
// the recorder thread the half it uses.
unsafe impl Send for Lent {}

enum Work {
    /// Ops of one command buffer, and its commit if they end with it.
    Record {
        command: Lent,
        ops: Vec<Op>,
        commit: Option<Box<CommitPacket>>,
    },
    /// `-[MTLDrawable present]`, behind the commits before it.
    Present(OwnedObjcRef),
}

impl Work {
    /// Do it, answering the emptied op buffer.
    fn run(self) -> Option<Vec<Op>> {
        match self {
            Work::Record {
                command: Lent(command),
                mut ops,
                commit,
            } => {
                run(command, ops.drain(..));
                if let Some(packet) = commit {
                    // The last use of the command buffer: its submission may
                    // finish, and release it, at any time from here.
                    finish_recording(command, *packet);
                }
                Some(ops)
            }
            Work::Present(drawable) => {
                crate::present::enqueue(drawable.into_raw());
                None
            }
        }
    }
}

/// The device's recorder thread and the work it has yet to do.
#[derive(Default)]
pub(crate) struct Recorder {
    state: Mutex<State>,
    ready: Condvar,
    settled: Condvar,
    /// Tickets handed out, for an idle recorder to watch without the lock.
    published: AtomicU64,
    started: Once,
}

#[derive(Default)]
struct State {
    work: VecDeque<Work>,
    spare: Vec<Vec<Op>>,
    /// The tickets of the last work handed over and the last done. Work is
    /// done in ticket order.
    published: u64,
    done: u64,
    /// The ticket of the last commit or presentation.
    last_ordered: u64,
    /// The lowest ticket a thread is waiting for.
    wake_at: Option<u64>,
    sleeping: bool,
    /// The process is exiting, and nothing more is recorded.
    closed: bool,
}

/// How long exit waits for what was handed over to be recorded.
const EXIT_WAIT: Duration = Duration::from_secs(1);

impl Recorder {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("Metal recorder")
    }

    fn spare_ops(&self) -> Vec<Op> {
        self.lock().spare_ops()
    }

    /// Hand over `ops` of a command buffer which is still recording, leaving
    /// an empty buffer, and answer their ticket.
    fn record(&'static self, command: Id, ops: &mut Vec<Op>) -> u64 {
        let mut state = self.room();
        if state.closed {
            ops.clear();
            return state.done;
        }
        let empty = state.spare_ops();
        self.publish(
            state,
            Work::Record {
                command: Lent(command),
                ops: std::mem::replace(ops, empty),
                commit: None,
            },
        )
    }

    /// Hand over the last `ops` of a command buffer and its commit.
    fn commit(&'static self, command: Id, ops: Vec<Op>, packet: CommitPacket) {
        let mut state = self.room();
        if state.closed {
            drop(state);
            // What it holds is the exiting process's to reclaim, but a thread
            // may yet wait for it.
            std::mem::forget(packet);
            // SAFETY: a command buffer of this crate's, called by the guest.
            unsafe { CommandObject::completion(command) }.set(COMMAND_BUFFER_ERROR);
            return;
        }
        state.last_ordered = state.published + 1;
        self.publish(
            state,
            Work::Record {
                command: Lent(command),
                ops,
                commit: Some(Box::new(packet)),
            },
        );
    }

    /// Present `drawable` once everything committed so far is on its queue.
    /// The guest does not wait for that, as for a commit.
    pub(crate) fn present(&'static self, drawable: Id) {
        let drawable = OwnedObjcRef::retain(drawable);
        let mut state = self.lock();
        if state.closed {
            std::mem::forget(drawable);
        } else if state.done >= state.last_ordered {
            drop(state);
            crate::present::enqueue(drawable.into_raw());
        } else {
            state.last_ordered = state.published + 1;
            self.publish(state, Work::Present(drawable));
        }
    }

    /// The state, once the recorder is not too far behind.
    fn room(&self) -> MutexGuard<'_, State> {
        let state = self.lock();
        if state.published - state.done < BACKLOG {
            return state;
        }
        stats::count(Counter::RecorderBacklogWaits);
        let resume = state.published - BACKLOG_RESUME;
        self.wait_until(state, resume, None)
    }

    fn publish(&'static self, mut state: MutexGuard<'_, State>, work: Work) -> u64 {
        self.started.call_once(|| {
            std::thread::Builder::new()
                .name("metal:record".to_string())
                .spawn(move || self.work())
                .expect("a thread for Metal recording");
            close_at_exit();
        });
        state.work.push_back(work);
        state.published += 1;
        let ticket = state.published;
        self.published.store(ticket, Ordering::Release);
        stats::peak(Counter::RecorderBacklog, ticket - state.done);
        let sleeping = state.sleeping;
        drop(state);
        if sleeping {
            self.ready.notify_one();
        }
        ticket
    }

    /// Wait until the work with `ticket` is done, or until `deadline`.
    fn wait_until<'a>(
        &'a self,
        mut state: MutexGuard<'a, State>,
        ticket: u64,
        deadline: Option<Instant>,
    ) -> MutexGuard<'a, State> {
        while state.done < ticket {
            state.wake_at = Some(state.wake_at.map_or(ticket, |at| at.min(ticket)));
            state = match deadline {
                None => self.settled.wait(state).expect("Metal recorder"),
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    let waited = self.settled.wait_timeout(state, left);
                    waited.expect("Metal recorder").0
                }
            };
        }
        state
    }

    fn wait(&self, ticket: u64) {
        drop(self.wait_until(self.lock(), ticket, None));
    }

    /// Wait until everything committed so far has reached its queue. Work
    /// which goes to the device by another way than a command buffer, and must
    /// follow the guest's commits, waits here first.
    pub(crate) fn wait_for_commits(&self) {
        let state = self.lock();
        let last = state.last_ordered;
        drop(self.wait_until(state, last, None));
    }

    /// Record what was handed over and nothing after it.
    pub(crate) fn close(&self) {
        let mut state = self.lock();
        state.closed = true;
        let last = state.published;
        drop(self.wait_until(state, last, Some(Instant::now() + EXIT_WAIT)));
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
        // A pass may make an object of its own, from the guest's allocator.
        let _darwin = darwin::tls::DarwinThread::enter();
        let mut done = 0;
        loop {
            let work = self.next(done);
            let emptied = stats::timed(Counter::RecorderMicros, || work.run());
            done += 1;
            self.settle(done, emptied);
        }
    }

    /// The work after ticket `done`, waiting for it if there is none yet.
    fn next(&self, done: u64) -> Work {
        for _ in 0..IDLE_SPINS {
            if self.published.load(Ordering::Acquire) > done {
                break;
            }
            std::hint::spin_loop();
        }
        let mut state = self.lock();
        loop {
            if let Some(work) = state.work.pop_front() {
                return work;
            }
            state.sleeping = true;
            state = self.ready.wait(state).expect("Metal recorder");
            state.sleeping = false;
        }
    }

    fn settle(&self, done: u64, emptied: Option<Vec<Op>>) {
        let mut state = self.lock();
        state.done = done;
        if let Some(ops) = emptied
            && ops.capacity() >= CHUNK_OPS
            && state.spare.len() < SPARE_CHUNKS
        {
            state.spare.push(ops);
        }
        if state.wake_at.is_some_and(|ticket| ticket <= done) {
            state.wake_at = None;
            self.settled.notify_all();
        }
    }
}

impl State {
    fn spare_ops(&mut self) -> Vec<Op> {
        let spare = self.spare.pop();
        spare.unwrap_or_else(|| Vec::with_capacity(CHUNK_OPS))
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

/// Run `ops` on `command`, and on the encoder it has open.
pub(super) fn run(command: Id, ops: impl Iterator<Item = Op>) {
    /// Also where the guest never ended it: Vulkan needs its pass closed.
    fn close(slot: &mut Option<Box<Encoder>>) {
        if let Some(mut encoder) = slot.take() {
            encoder.end();
        }
    }
    // SAFETY: the calling thread has this command buffer's recorder half.
    // Taken out of it while ops run, since they reach the command buffer too.
    let mut encoder = unsafe { CommandBuffer::of(command) }.encoder.take();
    for op in ops {
        match op {
            Op::Begin { kind, concurrent } => {
                close(&mut encoder);
                let mut opened = Encoder::new(command, kind);
                opened.concurrent = concurrent;
                encoder = Some(opened);
            }
            Op::BeginRender(KeptPass(pass)) => {
                close(&mut encoder);
                let mut opened = Encoder::new(command, Kind::Render);
                begin_render_pass(&mut opened, &pass, false);
                encoder = Some(opened);
            }
            Op::BeginParallel(KeptPass(pass)) => {
                close(&mut encoder);
                let mut opened = Encoder::new(command, Kind::Render);
                begin_render_pass(&mut opened, &pass, true);
                encoder = Some(opened);
            }
            Op::End => close(&mut encoder),
            Op::SignalEvent { event, value } => {
                close(&mut encoder);
                // SAFETY: as above.
                unsafe { CommandBuffer::of(command) }.signal_event(event, value);
            }
            Op::WaitForEvent { event, value } => {
                close(&mut encoder);
                // SAFETY: as above.
                unsafe { CommandBuffer::of(command) }.wait_for_event(event, value);
            }
            op => {
                if let Some(encoder) = &mut encoder {
                    op.run(encoder);
                }
            }
        }
    }
    // SAFETY: as above; no op's borrow is left.
    unsafe { CommandBuffer::of(command) }.encoder = encoder;
}

/// A command buffer's object: the guest's half, the recorder's, and what any
/// thread may read whoever has those.
pub(crate) struct CommandObject {
    recorder: CommandBuffer,
    handle: CommandHandle,
    completion: Arc<CommandCompletion>,
    queue: OwnedObjcRef,
}

impl CommandObject {
    pub(super) fn new(queue: Id, recorder: CommandBuffer) -> Self {
        let gpu = recorder.gpu;
        let completion = Arc::clone(&recorder.completion);
        let deferred = !recorder.secondary && enabled();
        let room = match recorder.secondary {
            true => 0,
            false => RETAINED_LAST.load(Ordering::Relaxed),
        };
        Self {
            recorder,
            handle: CommandHandle {
                gpu,
                recording: true,
                deferred,
                ops: match deferred {
                    true => gpu.recorder.spare_ops(),
                    false => Vec::new(),
                },
                ticket: 0,
                encoders: 0,
                open: NO_ENCODER,
                kept: Vec::with_capacity(room),
                kept_set: AddressSet::with_capacity_and_hasher(room, Default::default()),
                arena: UploadArena::new(gpu),
                scheduled_handlers: Vec::new(),
                completed_handlers: Vec::new(),
                presents: Vec::new(),
            },
            completion,
            queue: OwnedObjcRef::retain(queue),
        }
    }

    /// # Safety
    /// `command` is a command buffer of this crate's.
    pub(super) unsafe fn completion<'a>(command: Id) -> &'a Arc<CommandCompletion> {
        // SAFETY: the caller guarantees the class; set once, and neither half
        // is part of the borrow.
        unsafe { &*std::ptr::addr_of!((*object::body_ptr::<Self>(command)).completion) }
    }

    /// # Safety
    /// As [`Self::completion`].
    pub(super) unsafe fn queue(command: Id) -> Id {
        // SAFETY: as above.
        unsafe { &*std::ptr::addr_of!((*object::body_ptr::<Self>(command)).queue) }.as_id()
    }
}

/// How many objects the last committed command buffer kept: a game's frames
/// are alike, so the next one starts with room for as many rather than
/// growing its list and set from nothing again.
static RETAINED_LAST: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// No encoder's number.
const NO_ENCODER: u64 = 0;

/// The guest's half of a command buffer. Metal has one thread at a time use a
/// command buffer and its encoders.
pub(super) struct CommandHandle {
    pub gpu: &'static Gpu,
    /// Whether `-commit` is still to come. Afterwards the recorder half is
    /// the recorder's for good, and a call records nothing.
    pub recording: bool,
    /// Whether encoders made now record on the recorder thread.
    deferred: bool,
    ops: Vec<Op>,
    /// The last work of this command buffer handed over before its commit.
    ticket: u64,
    /// How many encoders it has vended, which numbers them from one.
    encoders: u64,
    /// The encoder whose calls are recorded, or [`NO_ENCODER`]. One which
    /// ended, or was left open when another began, has no say any more.
    open: u64,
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
    pub presents: Vec<PendingPresent>,
}

impl CommandHandle {
    /// # Safety
    /// `command` is a command buffer of this crate's, used by this thread.
    #[inline]
    pub unsafe fn of<'a>(command: Id) -> &'a mut Self {
        // SAFETY: the caller guarantees the class; the recorder's half is not
        // part of the borrow.
        unsafe {
            &mut *std::ptr::addr_of_mut!((*object::body_ptr::<CommandObject>(command)).handle)
        }
    }

    #[inline]
    pub fn keep(&mut self, object: Id) -> Kept {
        if !object.is_null() && self.kept_set.insert(object as usize) {
            self.kept.push(OwnedObjcRef::retain(object));
        }
        Kept(object)
    }

    pub fn keep_pass(&mut self, described: &RenderPassDescriptor) -> KeptPass {
        let attachments = described.colors.iter();
        for attachment in attachments.chain([&described.depth, &described.stencil]) {
            self.keep(attachment.texture);
            self.keep(attachment.resolve_texture);
        }
        self.keep(described.visibility_result_buffer);
        KeptPass(Box::new(RenderPassDescriptor {
            colors: described.colors,
            depth: described.depth,
            stencil: described.stencil,
            color_objects: std::ptr::null_mut(),
            depth_object: std::ptr::null_mut(),
            stencil_object: std::ptr::null_mut(),
            visibility_result_buffer: described.visibility_result_buffer,
            visibility_result_type: described.visibility_result_type,
            render_target_array_length: described.render_target_array_length,
        }))
    }

    /// Open an encoder with `begin`, answering its number.
    fn open(&mut self, command: Id, begin: Op) -> u64 {
        self.encoders += 1;
        if self.recording {
            self.open = self.encoders;
            self.record(command, begin);
        }
        self.encoders
    }

    /// Record an op which belongs between encoders.
    pub fn record_between(&mut self, command: Id, op: Op) {
        if self.recording {
            self.open = NO_ENCODER;
            self.record(command, op);
        }
    }

    /// Record an op of a command buffer still recording.
    #[inline]
    fn record(&mut self, command: Id, op: Op) {
        match self.deferred {
            true => self.push(command, op),
            false => run(command, std::iter::once(op)),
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
        if !self.ops.is_empty() {
            self.ticket = self.gpu.recorder.record(command, &mut self.ops);
        }
    }

    /// Finish recording with `packet`, behind every command buffer committed
    /// before this one.
    pub fn commit(&mut self, command: Id, packet: CommitPacket) {
        RETAINED_LAST.store(packet.kept.len(), Ordering::Relaxed);
        self.kept_set.clear();
        self.open = NO_ENCODER;
        if !enabled() {
            return finish_recording(command, packet);
        }
        let ops = std::mem::take(&mut self.ops);
        self.gpu.recorder.commit(command, ops, packet);
    }

    /// Record nothing more into a parallel sub-encoder's command buffer.
    pub fn close(&mut self) {
        self.recording = false;
        self.open = NO_ENCODER;
    }

    /// Wait for the recorder to be done with a command buffer which goes
    /// without a commit.
    pub fn reclaim(&mut self) {
        if self.recording {
            self.gpu.recorder.wait(self.ticket);
        }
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

    /// Run `body` on the encoder open on `command`, out of the command buffer
    /// meanwhile, since recording reaches that too.
    ///
    /// # Safety
    /// As [`Self::of`].
    #[inline]
    unsafe fn with_encoder<R>(command: Id, body: impl FnOnce(&mut Encoder) -> R) -> Option<R> {
        // SAFETY: as the caller guarantees.
        let mut encoder = unsafe { Self::of(command) }.encoder.take()?;
        let result = body(&mut encoder);
        // SAFETY: as above; no borrow of `body`'s is left.
        unsafe { Self::of(command) }.encoder = Some(encoder);
        Some(result)
    }
}

/// Record what is outstanding for `command`, and have every later call on it
/// record on the guest's own thread: for work several guest threads record,
/// or which reads memory the guest may change once its call returns.
pub(super) fn record_here(command: Id) {
    // SAFETY: a command buffer of this crate's, called by the guest.
    let handle = unsafe { CommandHandle::of(command) };
    if !handle.recording || !std::mem::take(&mut handle.deferred) {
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

/// Run `body` in `encoder`'s place among the calls made on it.
#[cfg(test)]
pub(crate) fn call_for_test(encoder: Id, body: impl FnOnce() + Send + 'static) {
    // SAFETY: an encoder a test made on this thread.
    unsafe { EncoderHandle::of(encoder) }.call(move |_| body());
}

#[cfg(test)]
pub(crate) fn records_on_a_thread() -> bool {
    enabled()
}

/// What a guest last bound at each of a stage's slots.
struct Bound {
    buffers: [[(Kept, u64); SLOTS]; STAGES],
    textures: [[Kept; SLOTS]; STAGES],
    samplers: [[Kept; SLOTS]; STAGES],
    render_pipeline: Kept,
    depth_stencil: Kept,
    index_buffer: Kept,
}

impl Bound {
    const NOTHING: Self = Self {
        buffers: [[(Kept::NULL, 0); SLOTS]; STAGES],
        textures: [[Kept::NULL; SLOTS]; STAGES],
        samplers: [[Kept::NULL; SLOTS]; STAGES],
        render_pipeline: Kept::NULL,
        depth_stencil: Kept::NULL,
        index_buffer: Kept::NULL,
    };
}

/// The object a guest encodes with.
///
/// It owns nothing of what is bound through it: the command buffer keeps that,
/// because its recording still refers to it once the encoder has gone.
pub(crate) struct EncoderHandle {
    /// An encoder uses its command buffer for as long as it lives.
    command: OwnedObjcRef,
    /// Which of its command buffer's encoders this is.
    number: u64,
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
        let number = unsafe { CommandHandle::of(command) }.open(command, begin);
        objc::arc::autorelease(object::make_with(c"RosemaryMTLCommandEncoder", move || {
            EncoderHandle {
                command: OwnedObjcRef::retain(command),
                number,
                bound: Bound::NOTHING,
            }
        }))
    }

    #[inline]
    fn command(&mut self) -> &mut CommandHandle {
        // SAFETY: the command buffer this encoder retains, on the one thread
        // which uses both.
        unsafe { CommandHandle::of(self.command.as_id()) }
    }

    #[inline]
    fn is_open(&mut self) -> bool {
        let number = self.number;
        self.command().open == number
    }

    /// Run `body` on the encoder itself, for a command buffer which records
    /// on this thread. `None` once the encoder has ended.
    #[inline]
    pub fn here<R>(&mut self, body: impl FnOnce(&mut Encoder) -> R) -> Option<R> {
        if !self.is_open() || self.command().deferred {
            return None;
        }
        // SAFETY: nothing of this command buffer is outstanding, so its
        // recorder half is this thread's.
        unsafe { CommandBuffer::with_encoder(self.command.as_id(), body) }
    }

    #[inline]
    pub fn keep(&mut self, object: Id) -> Kept {
        self.command().keep(object)
    }

    /// Copy `bytes` into upload memory which lives until the work completes.
    pub fn upload(&mut self, bytes: &[u8]) -> Option<(vk::Buffer, u64)> {
        self.command().arena.upload(bytes)
    }

    pub fn gpu(&mut self) -> &'static Gpu {
        self.command().gpu
    }

    #[inline]
    pub fn emit(&mut self, op: Op) {
        if !self.is_open() {
            return;
        }
        let command = self.command.as_id();
        let handle = self.command();
        if handle.deferred {
            handle.push(command, op);
        } else {
            self.here(|encoder| op.run(encoder));
        }
    }

    #[inline]
    pub fn call(&mut self, call: impl FnOnce(&mut Encoder) + Send + 'static) {
        if self.command().deferred {
            self.emit(Op::Call(Box::new(call)));
        } else {
            self.here(call);
        }
    }

    pub fn end(&mut self) {
        if !self.is_open() {
            return;
        }
        let command = self.command.as_id();
        let handle = self.command();
        handle.record(command, Op::End);
        handle.open = NO_ENCODER;
        handle.hand_over(command);
    }

    #[inline]
    pub fn set_buffer(&mut self, stage: usize, index: u64, buffer: Id, offset: u64) {
        let Some(&(bound, _)) = self.bound.buffers[stage].get(index as usize) else {
            // No slot the encoder tracks, but Metal retains it all the same.
            self.keep(buffer);
            return;
        };
        if !buffer.is_null() && bound.id() == buffer {
            return self.set_buffer_offset(stage, index, offset);
        }
        let buffer = self.keep(buffer);
        self.bound.buffers[stage][index as usize] = (buffer, offset);
        self.emit(Op::SetBuffer {
            stage: stage as u8,
            index: index as u32,
            buffer,
            offset,
        });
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
            *slot = (Kept::NULL, 0);
        }
    }

    #[inline]
    pub fn set_texture(&mut self, stage: usize, index: u64, texture: Id) {
        let bound = self.bound.textures[stage].get(index as usize);
        if bound.is_some_and(|bound| bound.id() == texture) {
            return;
        }
        let texture = self.keep(texture);
        if let Some(slot) = self.bound.textures[stage].get_mut(index as usize) {
            *slot = texture;
        }
        self.emit(Op::SetTexture {
            stage: stage as u8,
            index: index.min(u64::from(u32::MAX)) as u32,
            texture,
        });
    }

    #[inline]
    pub fn set_sampler(&mut self, stage: usize, index: u64, sampler: Id) {
        let bound = self.bound.samplers[stage].get(index as usize);
        if bound.is_some_and(|bound| bound.id() == sampler) {
            return;
        }
        let sampler = self.keep(sampler);
        if let Some(slot) = self.bound.samplers[stage].get_mut(index as usize) {
            *slot = sampler;
        }
        self.emit(Op::SetSampler {
            stage: stage as u8,
            index: index.min(u64::from(u32::MAX)) as u32,
            sampler,
        });
    }

    pub fn set_compute_pipeline(&mut self, pipeline: Id) {
        let pipeline = self.keep(pipeline);
        if !pipeline.is_null() {
            // SAFETY: only a pipeline of this crate's is ever set.
            let state = unsafe { object::body_ref::<ComputePipeline>(pipeline.id()) };
            self.record_indirect_here(&state.layouts);
        }
        self.emit(Op::SetComputePipeline(pipeline));
    }

    pub fn set_render_pipeline(&mut self, pipeline: Id) {
        if self.bound.render_pipeline.id() == pipeline {
            return;
        }
        let pipeline = self.keep(pipeline);
        self.bound.render_pipeline = pipeline;
        if !pipeline.is_null() {
            // SAFETY: only a pipeline of this crate's is ever set.
            let state = unsafe { object::body_ref::<RenderPipeline>(pipeline.id()) };
            self.record_indirect_here(&state.layouts);
        }
        self.emit(Op::SetRenderPipeline(pipeline));
    }

    /// Move to the guest's thread for a pipeline which reads argument buffers.
    /// Their records are read as a draw is recorded, and the guest may encode
    /// others or release what they name once the draw's call returns.
    fn record_indirect_here(&mut self, layouts: &Layouts) {
        if layouts.indirect.contains(&true) && self.is_open() {
            record_here(self.command.as_id());
        }
    }

    pub fn set_depth_stencil(&mut self, state: Id) {
        if self.bound.depth_stencil.id() == state {
            return;
        }
        let state = self.keep(state);
        self.bound.depth_stencil = state;
        self.emit(Op::SetDepthStencil(state));
    }

    /// Keep the index buffer of a draw, which is usually the last draw's.
    #[inline]
    pub fn keep_index_buffer(&mut self, buffer: Id) -> Kept {
        if self.bound.index_buffer.id() != buffer {
            self.bound.index_buffer = self.keep(buffer);
        }
        self.bound.index_buffer
    }
}

/// `-[MTLCommandEncoder dealloc]`.
pub(super) unsafe extern "C" fn encoder_dealloc(receiver: Id, _sel: Sel) {
    // SAFETY: the body was established by `object::make` and is not read again.
    unsafe { std::ptr::drop_in_place(object::body_ptr::<EncoderHandle>(receiver)) };
    objc::arc::finalize(receiver);
}

pub(super) unsafe extern "C" fn end_encoding(receiver: Id, _sel: Sel) {
    // SAFETY: an encoder of this crate's.
    unsafe { EncoderHandle::of(receiver) }.end();
}
