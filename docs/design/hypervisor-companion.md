# Design: the Hypervisor.framework companion

Status: experiment. `crates/hypervisor` (`rosemary-hv`) launches ordinary dynamically linked arm64 programs
through the host's `/usr/lib/dyld` and the shared cache. libSystem and libobjc initialize, `printf`, `malloc`
and `mach_absolute_time` work, and the program exits with its own status. This works with and without `--tso`. pthreads work: creation,
joins, detached threads, mutexes and condition variables. libdispatch runs on global queues, with groups,
semaphores, timers and file descriptor sources, and on workloops: serial queues, contended `dispatch_sync`,
`dispatch_workloop_t`, and fd and Mach receive sources targeting serial queues.

Rosemary itself runs under it: `rosemary-hv target/release/rosemary run --emulated <x86-64 program>` lifts and
runs x86-64 C++ programs (libc++ streams, containers, exceptions, `std::thread`) with every guest thread in
hardware TSO, and Rosemary compiles them without its TSO fences (see "Hardware TSO for Rosemary").

The [performance plan](hypervisor-performance.md) compares this path with Rosetta 2 and ordinary
Rosemary, and tracks thread, memory and application issues that limit its use.

## Goal

Run Rosemary itself, and the host's arm64 libraries it bridges to, inside a VM whose address space a thin
XNU-like kernel owns. That gives three things the host process cannot:

* **The low 4 GiB.** The kernel's page tables decide what is mapped, so 32-bit guests get `[0, 4 GiB)` with no
  address offsetting and no pointer translation in bridged libraries. This replaces the "relocate the low
  4 GiB" plan in `low-address-space.md`, which needed every host call's pointers converted.
* **Hardware TSO.** `HV_SYS_REG_ACTLR_EL1` exposes ACTLR_EL1.EnTSO (macOS 15+). A guest thread asks for it
  through the `rosemary.hv.tso` sysctl; `rosemary-hv --tso` starts every thread in it. No kext and no Rosetta
  process are needed.
* **4 KiB pages.** Stage 1 uses a 4 KiB granule whatever the host uses, so x86-64 images get their native
  protection granularity.

## Shape

```
host process (rosemary-hv)                      VM
+---------------------------------+             +-------------------------------+
| kernel: VM map, page tables,    |  hvc #vec   | EL1: vector page and frames   |
| syscall forwarding, exec        | <---------- |   (save, hvc, restore, eret)  |
| Hypervisor.framework            | resume past | EL0: dyld -> Rosemary -> libs |
|                                 | ----------> |                               |
+---------------------------------+   the hvc   +-------------------------------+
```

* **EL1 only exchanges state.** The synchronous vector stores the thread's registers in its `Frame` (`frame.rs`),
  memory EL1 and the host share, and exits with `hvc`. The host services the exception on the frame and resumes
  after the `hvc`, where EL1 broadcasts any TLB invalidation the thread owes, loads the registers and returns to
  EL0. Reading each register from the host instead costs a Hypervisor.framework call. Every other vector is an
  `hvc #<index>` that ends the process. All kernel logic is host code for now.
  Paths that prove hot (page faults, `ulock`, futex-like waits) are the first candidates to move into real
  EL1 code.
* **Guest physical memory** is an 8 GiB `MAP_NORESERVE` pool mapped once at IPA `0x4000_0000`. The host
  commits pages as the guest touches them.
* **Guest virtual memory** is a VM map (`space.rs`) plus 4-level, 4 KiB stage-1 tables that the host edits
  directly. Anonymous and file mappings populate on first touch. `PROT_NONE` keeps pages present but EL1-only,
  so their contents survive.
* **exec** follows xnu: machish maps the executable with `map_segments` and `protect_segments`, then maps
  `LC_LOAD_DYLINKER` with a forced slide. `__PAGEZERO` is honoured as a no-access VMA (machish skips it, as it
  must in a host-native space). The stack holds `[mh] argc argv 0 envp 0 apple 0`. machish now accepts
  `MH_DYLINKER` images.
* **Syscalls** are forwarded, with guest buffers copied in and out per call, like `copyin`/`copyout`.
  Calls that act on the address space (`mmap`, `munmap`, `mprotect`, `mach_vm_*` on `mach_task_self()`)
  and on thread state (`thread_set_tsd_base` sets TPIDRRO_EL0) are handled by the kernel. Guest fds and Mach
  port names are the host process's own, which keeps forwarding trivial.

## Hard constraints found so far

### Never put host file pages in stage 2

Mapping a host file `mmap` into the guest with `hv_vm_map` **panicked the host kernel**:

```
[SPTM] VIOLATION_ILLEGAL_MAPPING_TYPE: sptm_map_page - root_pt_fte->type(XNU_STAGE2_ROOT_TABLE),
page_fte->type(XNU_USER_EXEC), vaddr(0x240000000)
```

A page-cache page of a signed binary that is mapped executable anywhere is typed `XNU_USER_EXEC` by SPTM, and
inserting it into a stage-2 table is a fatal violation. xnu does not refuse the `hv_vm_map`; it panics when the
stage-2 fault is taken. So file mappings are **copied** into pool pages on first touch (`Backing::File`), and
`PhysMemory::insert_host` is for anonymous host memory only. This costs page sharing with other processes,
including for the shared cache. It should be reported to Apple, since an entitled user process can take down
the machine.

The same rule applies to any future plan to share host memory with the guest (IOSurface, GPU buffers,
`mach_make_memory_entry`): only anonymous, never-executable host memory may go into stage 2.

### Host shared memory

Services map memory into the calling task, which is the companion (`coreservicesd`'s universe, WindowServer
state, `logd` buffers), and libraries pass memory entries around. `PhysMemory::insert_host` takes such
memory only after lowering its maximum protection to exclude execute and checking it is anonymous, not
copy-on-write and not a submap. Memory IOKit, IOSurface or the GPU may also map (tagged `VM_MEMORY_IOKIT`,
`VM_MEMORY_IOSURFACE`, `VM_MEMORY_IOACCELERATOR`, or wired by its owner) is refused too, since whether SPTM
lets stage 2 take device-mapped pages is unknown.

Hypervisor.framework refuses read-only host memory (`HV_ERROR`), even when mapped read-only. Such memory is
`Backing::HostCopy`: pool pages copied from the host on touch and invalidated whenever a Mach message or event
reaches the guest (from a receive, a `kevent_qos` that can return events, or a workqueue upcall that carries some), since that is when a service tells a client it has changed. A one-time copy is not
enough: CarbonCore's lookups in the `coreservicesd` universe missed entries added after the copy, and fell
back to an unbounded parent walk.

A read-only `MAP_SHARED` mapping of a file another guest process maps writable (Wine's server shares its session
this way) uses the pages that writable mapping already has in stage 2, so the reader sees writes as they happen.
Nothing is newly mapped for it.

To keep guest allocations from colliding with memory services map into the companion, the companion
reserves `[4 GiB, GUEST_ZONE_END)` at boot. Host memory that appears above it is adopted at the same
address when the guest first touches it (`vm::adopt`).

### The commpage cannot be mapped

`hv_vm_map` refuses the kernel-owned commpages (`0xFFFFFC000` and the read-only page at `0xFFFFF4000`).
Both are snapshotted at boot (`FIXME (ACCURACY)`: fields the kernel updates later go stale). In the copy,
`_COMM_PAGE_USER_TIMEBASE` is changed from `USER_TIMEBASE_NOSPEC_APPLE` to `USER_TIMEBASE_SPEC`, because the
hypervisor traps Apple's `ACNTVCT_EL0` (`S3_4_C15_C10_6`). The vtimer offset is set to the commpage's
`_COMM_PAGE_TIMEBASE_OFFSET`, so the guest's `mach_absolute_time()` equals the host's.

### Pointer authentication is off

The vCPU runs with SCTLR_EL1.EnIA/IB/DA/DB clear, so arm64e code's PAC instructions are no-ops
(`FIXME (ACCURACY)`). The shared cache's authenticated pointers are slid as plain pointers and `aut*` passes
them through. Re-enabling PAC means signing them during slide with the guest's keys, which only EL1 code can do.

### The shared region

`shared_region_check_np` and `shared_region_map_and_slide_2_np` are implemented by the kernel, because release
macOS ignores `DYLD_SHARED_REGION=private`. Details that are easy to get wrong:

* dyld puts the slide on the first file entry only. The whole region, every file included, moves by it.
* An entry with `fd == -1` is dyld's dynamic data. Its "file offset" is a user address to copy `size` bytes from.
* `sms_slide_start` is an unslid address inside the cache mappings, so it is read after mapping, at `+slide`.
* Slide info v5: `page_starts` are byte offsets, and chain links are 8-byte strides at bit 52 in both the plain
  and the authenticated layout.

### Commpage and per-process state

* `_COMM_PAGE_APRR_SUPPORT` is cleared: EL0 cannot reach Apple's SPRR registers in the vCPU, so `MAP_JIT`
  toggling would trap.
* The apple strings must carry `ptr_munge`, `stack_guard`, `malloc_entropy` and `th_port`. libpthread
  aborts ("Token from the kernel is 0") without them.

### Mach messages

`mach_msg2_trap` is forwarded to the host's own `mach_msg2_trap` with the guest's options intact. The classic
`mach_msg` drops the high option bits that route kobject calls, and the host kernel answers a kobject call
without `MACH64_SEND_KOBJECT_CALL` with an `EXC_GUARD` kill. Out-of-line regions are copied out of guest memory
on send and into new guest mappings on receive. Requests to the task port that act on per-task state the
guest cannot share with the host process are answered by the kernel. For now that is only the
`task_restartable_ranges_*` routines, which are accepted and not enforced (`FIXME (ACCURACY)`, correct only
while there is one vCPU).

### Threads

Each guest thread is a host thread, which creates a vCPU when it runs guest code. Hypervisor.framework binds a
vCPU to the thread that created it, and this also makes the guest thread's port the host thread's port, so Mach
calls on it, and the owners `ulock` and `psynch` record, name the thread that really runs it. `bsdthread_register`, `bsdthread_create` and `bsdthread_terminate` follow
libpthread's `kern/kern_support.c`. The address space sits behind a lock shared by all vCPUs. A placement and its
insert happen under one lock, so two threads cannot claim the same range.

A VM gets a fixed number of vCPUs (`hv_vm_get_max_vcpu_count`, 64 on current Macs, with no way to raise it), and
Unity, Mono and browser processes run more threads than that. So vCPUs are pooled (`pool.rs`, M guest threads on
N vCPUs). A guest thread keeps its host thread for life, but holds a vCPU only while it needs one. Moving guest
threads between a few vCPU-owning host threads would lose the port identity above and cost two thread handoffs per
syscall. Instead, a thread about to wait (any call routed through `workq::blocking`, an idle workqueue thread, a
suspended thread) saves its registers and destroys its vCPU, once threads outnumber the vCPUs less a reserve of 8,
and then only if a thread is queued for one, fewer than 8 are free, or its recent waits averaged 2 ms or more. It
creates a new one when it next runs. Destroying and creating one costs about 21 µs on an idle VM but 50-300 µs
while others run, so threads that wait briefly keep theirs and long sleepers make room. Register reads and writes in
between use the saved copy. Because a thread keeps its vCPU through a wait only while 8 are free, waiting threads
never hold them all. Threads queue for a vCPU in order. While they do, the head of the queue asks holders that are not waiting and
have run a 10 ms quantum to yield (`hv_vcpus_exit`), longest holders first and one per queued thread. It repeats the
kick every millisecond until they do, since a kick that lands just before a vCPU enters the guest is lost. A holder may stop anywhere in EL0. The host
then fills its frame as the vector would have, so it resumes the same way.
`ROSEMARY_HV_VCPUS=<n>` caps the pool below the host's limit, to exercise sharing with few threads.

TLB maintenance is broadcast. A change to a live translation is recorded in its space, and the next thread to return
to EL0 takes what is recorded into its frame for EL1 to broadcast (`tlbi vaae1is` per page, or `vmalle1is` past 64).
A counter EL1 and the host share says how many threads have taken some and not finished, and no thread enters EL0
until it is zero. Pages an unmap frees return to the pool once the broadcast for them is done. The host can also run
one at once (`flush_tlb_now`), which exits after the broadcast.

`ulock` and `psynch` (the host's `kern.pthread_mutex_default_policy` keeps mutexes on `psynch`) are forwarded to
the host on the host address of the guest word. Guest pages are host memory, so all guest threads reach the same
key, and the host kernel supplies queueing, timeouts and priority inheritance. They go through a raw `svc`, which
keeps `ULF_NO_ERRNO`'s negative returns apart from carry-flag errors.

### Workqueues

`workq_open`/`workq_kernreturn` follow xnu's `pthread_workqueue.c` and libpthread's `kern_support.c`. Each workqueue
thread is a host thread with its own vCPU. Its stack, `pthread_t` and kevent area are laid out as
`workq_create_threadstack` lays them out. A thread that returns from an item parks on the host and later re-enters
`start_wqthread` with `WQ_FLAG_THREAD_REUSE`. One parked for 5 s (`wq_reduce_pool_window`) is sent into
`start_wqthread` with `WQ_EXIT_THREAD_NKEVENT`, which makes libpthread end it with `bsdthread_terminate`, as
`workq_unpark_for_death_and_unlock` does. A request goes to the thread parked last, as in xnu, so a light load reuses
a few warm threads and the rest end. Constrained items are limited to one per CPU. A constrained thread
that blocks in a forwarded wait (`ulock`, `psynch`, `mach_msg`, semaphores) stops counting against the limit, as xnu's
scheduler callback arranges. `FIXME (ACCURACY)`: requests are served FIFO, not by QoS.

The workqueue kqueue (`kevent_qos` with `KEVENT_FLAG_WORKQ`) is a private host kqueue. Forwarding the flag would
reach the host process's own workqueue. A watcher thread sorts fired events into per-QoS buckets, as `kqworkq` does:
no QoS or the manager flag means the event manager. It then requests one overcommit kevent thread per non-empty
bucket. That thread gets up to 16 events below its `pthread_t`. An `EVFILT_MACHPORT` knote with `MACH_RCV_MSG` is
registered on the host as a plain notification, and its message is received at delivery, through the `mach_msg2`
path, into the top of the thread's 32 KiB data buffer. The thread's stack starts below what was used.
`WQOPS_THREAD_KEVENT_RETURN` applies the thread's changes and then hands it more events from its bucket, or parks
it.

The pthread_priority_t layout came from the host's own `_pthread_qos_class_encode`.

### Workloops

`kevent_id` with `KEVENT_FLAG_WORKLOOP` (`0x400`) and `WQOPS_THREAD_WORKLOOP_RETURN` follow xnu's `kqworkloop` and
`filt_wl*` (`workloop.rs`). The ABI was taken from tracing the real libdispatch natively under LLDB, not from
headers, which the SDK does not ship:

* A workloop is named by its queue's address. `ext[]` of an `EVFILT_WORKLOOP` change is `[lane, addr, mask, value]`:
  the kernel reads the 64-bit state word at `addr` and fails the change with `ESTALE` unless
  `(word & mask) == (value & mask)`, writing the word it found back into `ext[3]`.
* The thread request knote (ident = the workloop, `NOTE_WL_THREAD_REQUEST`) gets `EV_CLEAR`: delivery consumes it
  and only a touch renews it. Sync waiter knotes are named by the waiter's thread port, without
  `EV_UDATA_SPECIFIC`, and are always `EV_DISABLE`d. `NOTE_WL_SYNC_WAIT` parks the caller until a `SYNC_WAKE`
  touch or a drop.
* `NOTE_WL_DISCOVER_OWNER` makes the thread whose port is in the low word of the state (low 2 bits put back, as
  `ipc_entry_name_mask` does) the owner. `NOTE_WL_END_OWNERSHIP` only ends the caller's own ownership: a sync owner
  that hands the queue to the next waiter and then deletes its own knote must not clear the new owner. Getting
  this wrong let a servicer start on a queue a waiter held, and libdispatch crashed with "Invalid wlh state".
* A stale change that would add a knote adds none, even when `NOTE_WL_IGNORE_ESTALE` hides the error. libdispatch
  adds a pre-woken knote for the owner it sees (`SYNC_WAKE | DISCOVER_OWNER | IGNORE_ESTALE`); keeping it after the
  owner left made that thread's next `SYNC_WAIT` return at once, with its stack frame still queued.
* A stale `NOTE_WL_END_OWNERSHIP` change fails but still ends the caller's ownership. An owner does not keep a
  workloop alive: with no knotes, servicer or `kevent_id` call left, the workloop and its owner are forgotten.
* A workloop is serviced by one thread at a time, and by none while it has an owner. The upcall sets
  `WQ_FLAG_THREAD_WORKLOOP` (`0x400000`). The event list sits below `pthread_t` as for kevent threads, with the
  workloop id in the 8 bytes below it, and the stack starts below the id.
* libpthread never expects `WQOPS_THREAD_WORKLOOP_RETURN` to return. Errors from its change list (an `ESTALE`
  delete of the thread request because the queue was enqueued again) are handed back as the thread's next upcall,
  with `EV_ERROR` set and `EV_ADD` cleared, as xnu's parking path does.

Knotes of other filters on a workloop (fd and Mach sources whose target is a serial queue) live on one host kqueue
shared by all workloops. Each is registered `EV_UDATA_SPECIFIC` under a token of its own, and a watcher thread
routes fired events back to the workloop, where they need a servicer like a thread request does. The route table is
held across the registration: a knote whose port already has a message fires at once, and the watcher drops an
event it has no route for. Deleting a knote
drops its queued events. The host drops a oneshot as it fires, but the guest can still delete or re-arm it until its
event is delivered. `EVFILT_MACHPORT` with `MACH_RCV_MSG` (Mach channels, XPC) receives its message at delivery, as
on the workqueue kqueue. The bound servicer cannot itself become a sync waiter yet. The QoS is one bit,
`1 << (qos - 1)`, at bit 8, and bits 25 (event manager) and 29 (scheduler priority) erase it.

### Signals

A caught signal is posted to a thread's `Control` (`suspend.rs`) and delivered on that thread's way back to EL0
(`signal::deliver`). A target in guest code is kicked out of it, and one in a blocking host call is sent a host
signal, repeated until the call returns, as a signal that lands just before the call blocks is lost. A call
that ends with `EINTR` is restarted under `SA_RESTART` by rewinding the PC to its `svc`. `__pthread_kill` takes
a thread port of any guest process, since they share a port namespace.

`task_suspend`, `task_resume`, `mach_vm_*` and `mach_port_extract_right` on another guest's task are answered by
that process's port in `task_port.rs` (see `hypervisor-processes.md`).

`ROSEMARY_HV_STACKS=<seconds>` prints every guest process's threads and their stacks once that long has passed,
to find what a hung guest waits for.

### Hardware TSO for Rosemary

`rosemary.hv.tso` is an `int` sysctl that exists only under the companion; a real kernel answers `ENOENT`.
Reading it gives the calling thread's ACTLR_EL1.EnTSO, and writing 1 or 0 sets or clears it on that thread's
vCPU, as Linux's `PR_SET_MEM_MODEL` does per thread. A refused write fails with `ENOTSUP`.

libc's `sysctlbyname` looks the name up through `sysctl {0, 3}` (name2oid) and then calls `sysctl` with the
OID, rather than making the `sysctlbyname` syscall, so the kernel answers both. Its OID is
`{0x100, 1, 1}`: the top level is past xnu's `CTL_MAXID`, so it cannot shadow a host sysctl.

On the Rosemary side, `starnix::ordering::enter_total_store_order` on macOS writes 1 and reads the value back.
The JIT asks once and then puts every guest thread in the mode (`jit::enter_guest_memory_model`), so
`jit::total_store_order` is false and the lifter emits no fences. The AOT cache key carries the same flag, so
unfenced code is never loaded into a run that needs fences. `ROSEMARY_STATS` names the memory model in use.

The fixture `crates/hypervisor/tests/fixtures/tso_litmus.cpp` checks it end to end: a message-passing test that
TSO forbids from reordering, plus libc++ and threads. On an M-series host it saw ~30k reorderings in 1M rounds
with fences off on the bare host, and none under the companion with fences off and TSO in hardware. With a
warm AOT cache, its memory loop took ~640 ms with fences on the host and ~400-430 ms under the companion,
about what unfenced code takes on the host. Hardware TSO itself costs nothing measurable there.

### Page size seen by user space

Stage 1 uses a 4 KiB granule, but user space is told the host's 16 KiB (`hw.pagesize`, the commpage), and
code such as Cranelift's JIT rounds its own ranges down to it. So every placement the kernel chooses (`mmap`
without `MAP_FIXED`, `mach_vm_allocate`/`mach_vm_map` anywhere, out-of-line message regions, workqueue
stacks) is aligned and sized in 16 KiB units (`arm::USER_PAGE_SIZE`). Before this, a 4 KiB-aligned anonymous
mapping made Cranelift `mprotect` a range starting in a hole. `MAP_FIXED` keeps 4 KiB granularity, which is
what x86-64 images will want.

## Processes

Every guest process lives in the one VM and the one companion host process, as `hypervisor-processes.md`
lays out; the host process never forks. `fork` and `vfork` copy the caller's address space copy-on-write into
a new page table with its own ASID, and `posix_spawn` builds a new space that starts with the commpages and
the shared region the parent already mapped, then runs exec on the child's first thread. Each guest process
has a stub host process (`rosemary-hv --stub`) whose pid it takes and which ends with its wait status, so a
host parent, `ps` and `kill` see it. Descriptors are per process (`fd.rs`), translated to the companion's
host descriptors on every call that takes one; the working directory is per process too, applied to each
guest thread's host thread with `pthread_fchdir_np`. Scheduling priority is per process too: a process's
`PRIO_DARWIN_PROCESS` background band is applied to each of its threads (`PRIO_DARWIN_THREAD`), since setting
it on the companion would put every guest process there, as Rosemary's background AOT build did to the
program it serves.

What is still shared or missing, each marked `FIXME (ACCURACY)` in `process.rs`: Mach port names, umask,
resource limits and credentials are the companion's, as is the task port a host service is sent (its
messages to services do leave from its stub); a nice value is recorded and reported but
not enforced, and the other process-wide Darwin policies (GPU, role, game mode) are refused for children; stopping a process is refused;
`wait4` reports no stopped children and no resource usage; spawn port actions, `POSIX_SPAWN_START_SUSPENDED` and the persona, coalition and MAC extensions are refused. When the
first process exits while others still run, its host parent only sees it end once they all have.

## Next steps

1. Remaining calls seen at startup, Rosemary's included: `getattrlist`, `ioctl`, `socket`, `shm_open`,
   `__mac_syscall`, `csrctl`, `crossarch_trap`, `__disable_threadsignal`, `gettid`, `fcntl(F_ADDSIGS)`,
   `thread_get_special_reply_port`,
   `host_create_mach_voucher_trap`, and the `mach_msg2` vector form. Rosemary's background AOT build and
   process server are started with `posix_spawn` (see "Processes"), not yet tried.
   Sandbox `__mac_syscall`s (check, extension issue/consume) are unimplemented; their argument blocks are
   private and hold pointers.
2. Slide info v3 for older caches, and v5 chained fixups for `Backing::File` regions that cross a 16K slide page.
3. `NOTE_WL_SYNC_IPC` (a workloop bound to a Mach port).
4. Release copied file pages and host regions on unmap. Both currently leak (`FIXME (ACCURACY)`).
5. ~~Run Rosemary under dyld~~ (done, with hardware TSO). Next: a 32-bit-addressed guest in the low 4 GiB.
6. Let x86-64 images use 4 KiB protection granularity: tell an emulated guest 4 KiB pages while Rosemary's
   own code keeps 16 KiB placements.
7. GPU memory. OpenGL and Metal get as far as IOGPU resource creation, which maps `VM_MEMORY_IOACCELERATOR`
   memory into the companion; the guest cannot reach it while such memory is kept out of stage 2. Either
   stage 2 is shown to take it safely, or GPU-facing libraries run on the host side of a call bridge.
8. Paravirtualized graphics, worth doing even if GPU memory passthrough works. Apple's
   `ParavirtualizedGraphics` framework is a virtual GPU device built for Hypervisor.framework guests: the host
   side services a guest Metal driver. If the companion owns the guest's Metal stack, Apple's OpenGL-on-Metal
   could run unmodified on top of it, with no IOKit user clients or device memory crossing into the guest.
   <https://developer.apple.com/documentation/paravirtualizedgraphics>
