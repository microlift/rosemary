# Design: every guest process in one VM

Status: phases 1 and 3 and the pid, exit status and signal parts of phase 4 are implemented; see "Phases".
Builds on `hypervisor-companion.md`.

## Problem

Today each guest process is a host process of its own, running its own VM. `posix_spawn` and `execve` start
another `rosemary-hv`, and the first `fork` forked the host process. That fork is the leading suspect for a
host kernel panic (2026-12-09: a kernel data abort in xnu's `daemon.deferred-deallocation` thread, which
frees dead tasks). A host fork copies a process holding a live VM, its wired and stage-2-mapped guest memory
included, into a child that has no VM, and the parent exited at once. Hypervisor.framework also keeps its VM
as process-global state that a forked child inherits and cannot use (`hv_vm_create` returns `HV_BUSY`,
`hv_vm_destroy` returns `HV_NO_DEVICE`). Neither the framework nor xnu expects a VM process to fork.

One host process per guest has two other problems:

* Guests that talk to each other (a parent and its helpers, XPC services, pipes between a shell's commands)
  do it through the host kernel, which only sees companion processes.
* Every host service sees a guest as `rosemary-hv`. Audit tokens, code signing identity and peer credentials
  name the companion, never the program.

## Shape

One companion process owns one VM, and every guest process lives in it. Guest processes reach each other
inside the VM. They reach the host through a **stub**: a small host process per guest process that runs no
guest code and holds that process's host-facing identity.

```
host                                   rosemary-hv (one VM)
+-----------------+   requests     +--------------------------------------+
| stub (pid 812)  | <------------> | guest process 812: page tables, fds, |
| real Mach ports |   forwarded    |   port namespace, threads            |
| exit status     |   messages     | guest process 813: ...               |
+-----------------+                | kernel: scheduler, Mach IPC, VM      |
| stub (pid 813)  | <------------> |                                      |
+-----------------+                +--------------------------------------+
```

## Guest processes inside one VM

* **Address spaces.** Each guest process has its own stage-1 tables and ASID; a vCPU loads `TTBR0_EL1` with
  the ASID of the process whose thread it runs. The kernel half (`TTBR1_EL1`, the vector page) is shared.
  Physical memory is the one RAM pool all processes draw from.
* **fork** is the kernel's own: the child gets a copy of the VM map, private writable pages become
  copy-on-write in both page tables (a write fault copies), and the forking process's other threads are
  stopped (`hv_vcpus_exit`) while the map is copied, so the child sees one instant's memory. The host process
  never forks.
* **exec** replaces a guest process's map in place, as xnu does, and keeps its pid and its stub.
* **posix_spawn** is fork plus exec inside the kernel, with the file, port and attribute actions applied by the
  kernel. Only the new stub is a host process, started with the host's `posix_spawn` and never with `fork`.

### Scheduling

A VM has at most 64 vCPUs (`hv_vm_get_max_vcpu_count` on an M4 host), and a vCPU is bound to the host thread
that made it. Today each guest thread gets its own vCPU, so one guest process is already capped at 64
threads. With every process in one VM, guest threads must be multiplexed onto a pool of vCPUs:

* A guest thread is a saved register set (as `vcpu::CpuState` has now) plus its process. A vCPU thread picks
  a runnable guest thread, loads its registers and `TTBR0`, and runs it until it blocks, exits to the
  kernel, or its time slice ends (the vtimer, programmed by the kernel as a preemption timer).
* A guest thread that blocks in a forwarded call (`ulock`, `psynch`, `mach_msg`, `kevent`) must not hold a
  vCPU. The blocking call runs on a host thread of its own, and the guest thread is runnable again when the
  call returns. This replaces today's `workq::blocking`, which only adjusts workqueue accounting.
* Guest thread ports are no longer host thread ports. `thread_self`, `thread_suspend`, `thread_get_state`
  and QoS calls act on the kernel's thread objects.

## The stub

Each guest process has one stub, started by the companion with `posix_spawn` and connected to it by a
socket pair inherited at spawn. The guest takes the stub's pid. The stub:

* **Holds identity.** Messages a guest sends to host services leave from the stub's task, so audit tokens
  and code signing checks name the stub. For that to mean anything, the stub must be signed as, or carry
  the identity of, the program it stands for, which is an open question (see below).
* **Exits with the guest's status**, so `waitpid` in a host parent, `ps` and `kill` all see the program. A
  signal sent to the stub's pid is caught there and delivered into the guest.
* **Makes the calls whose result depends on the calling process**: `proc_info` on itself, `getpid`-derived
  identity, `sysctl(KERN_PROC)` of itself, `task_for_pid` checks, socket peer credentials, `csops`.

Calls whose result does not depend on the caller (file I/O on an open descriptor, `stat`, time) are made by
the companion directly. Asking the stub costs a round trip.

### Descriptors

Descriptors stay in the companion, translated per guest process (guest fd to host fd), so ordinary I/O is a
direct call. Guest-to-guest pipes and socket pairs are host pipes the companion holds. The cost is that host
tools looking at the stub (`lsof -p`) see nothing. Passing a descriptor to a host process (`SCM_RIGHTS`, a
fileport) sends the companion's descriptor, which is the same open file.

## Mach IPC

Port names are per task, so the kernel implements Mach IPC itself, as Darling does:

* Each guest process has a port namespace of its own. Ports created by guests are kernel objects with queues
  in the companion; messages between guests are copied by the kernel and never reach the host.
* A port whose receive right is on the host (a launchd service, WindowServer, logd) is represented in a guest
  namespace by a **proxy**. A send to it is forwarded to the guest's stub, which sends the real message from
  its own task, translating port rights and out-of-line memory in both directions.
* A receive right a guest hands to the host (a reply port, a port it registers with launchd) becomes a real
  port in the stub. Messages the host sends there are received by the stub and forwarded into the kernel's
  queue for the guest port. This is how a host program talks to a guest.
* Bootstrap: the guest's bootstrap port is a proxy for the stub's, so launchd lookups and check-ins happen
  from the stub's identity.
* Kernel objects (task, thread, host, semaphores, vouchers) that guests name are the kernel's own. Requests
  to the host's `host` port go through the stub.

This is the largest piece of the design and the slowest path, since every message to the host crosses a
process boundary twice. It is accepted for safety: no guest IPC ever acts on the companion's own task.

### What runs today: the relay

Guests still share the companion's port namespace, but a child's messages to host services already leave
from its stub (`relay.rs`). Otherwise launchservicesd registers the companion as the application, and the
child can never become active or take keyboard focus.

* The companion packs the message, its rights and its memory into a **parcel** for the stub, which sends it
  and reports how that went. Messages to the kernel, to other guests, and from the first guest process, which
  has no stub, are sent directly.
* Rights to the guest's own ports are replaced by rights to ports of the stub's (`relay/ports.rs`), which
  passes on what it receives there. The guest's answers return the same way. The original audit trailer
  travels as auxiliary data, so the guest sees who really sent a message.
* Rights sent to launchd are not replaced, because other guests look them up and must find the port itself.

Rules of the kernel and libxpc that shape this:

* A service may require that the sender of a request made the right to answer it, on a real reply port
  (`MPO_REPLY_PORT`). The kernel kills a sender that breaks this, so the stub answers at ports of its own.
* A right to another task's special reply port can be used but not moved on.
* The receive right of a connection port moves only once. The stub keeps those it receives, and a process
  with a relay makes plain ports instead.
* libxpc ties a connection to the first task that sends on it, and a daemon may crash on a message from a
  second one. The companion therefore never retries a send that the stub could not make.

## Memory shared with the host

Shared memory a host service hands a guest (a logd firehose buffer, WindowServer's connection memory,
IOSurfaces) arrives in the stub as a memory entry. The stub passes the entry to the companion, which maps it
into its own address space and then into stage 2. Every such region is guarded as data:

1. **Stage 2 never grants execute** to anything outside the RAM pool (`HV_MEMORY_READ | HV_MEMORY_WRITE`), so
   a wrong guest page table entry cannot execute it.
2. **The region is checked before mapping**: refused if it is backed by a file (an external pager) or if its
   maximum protection includes execute. File pages of signed binaries are what SPTM types as executable, and
   inserting one into stage 2 is the panic recorded in `hypervisor-companion.md`.
3. **Guest page tables map it `UXN` and `PXN`** whatever protection the guest asks for.

GPU and other IOKit device memory are left out until they have been looked at separately.

## What stays the same

The EL1 vector stub, host-side kernel logic, the commpage snapshot, the shared region, the workqueue and
workloop semantics and hardware TSO carry over unchanged. They become per-process where they are per-task
in xnu (the shared region is per process but backed by one set of copied pages).

## Phases

1. Page tables per process with ASIDs, one process still. Thread state saved off the vCPU (`CpuState`).
   **Done** (`space.rs`): 8-bit ASIDs, non-global user leaves, copy-on-write leaves with per-page reference
   counts in the shared pool, and `vm_inherit_t` per mapping. A page a thread waits on in the host (`ulock`,
   `psynch`) is pinned, and a fork copies it for the child at once, so a later write cannot move it.
2. A vCPU pool and scheduler: guest threads multiplexed, blocking calls off the vCPU. **Done differently**
   (`pool.rs`): every guest thread keeps its own host thread and borrows a vCPU only while it runs, so no
   scheduler is needed.
3. Kernel fork, exec and posix_spawn inside the VM, with a pid table and no stubs yet (guests see their own
   pids). **Done** (`process.rs`), with per-process descriptor tables (`fd.rs`),
   record locks (`locks.rs`, as the host sees one owner for every guest's), working directories,
   process groups and sessions, `wait4` and `waitid`.
4. Stubs: pid, exit status, signals and identity-dependent calls. **Partly done** (`stub.rs`): pid, exit
   status, and host signals to the stub ending or being ignored by the guest. Caught signals are delivered, whichever
   process sends them. `task_info(TASK_AUDIT_TOKEN)` on a child's own task
   answers with its stub's token (libxpc traps at startup unless its pid is `getpid()`'s); messages to
   host services leave from the stub; other identity-dependent calls still run in the companion and describe
   it or the stub.
5. Mach IPC: guest namespaces and queues, proxies for host ports through the stubs. **Partly done**
   (`relay.rs`): see "What runs today". Every guest process still
   shares the companion's port namespace (`FIXME (ACCURACY)`). Until then, a process that sends its
   task port to another guest sends a port the kernel holds for it instead (`task_port.rs`). That port answers
   `pid_for_task`, `task_suspend`, `mach_vm_*` and `mach_port_extract_right` for the process it names; other
   requests fail with `KERN_NOT_SUPPORTED`. Wine's server controls its clients through it.
6. Shared memory from the host through the stubs, with the guards above. Not started.

## Open questions

* **Identity of the stub.** Host services that check code signatures (WindowServer, TCC, keychain) will see
  the stub's signature, not the program's. Re-signing a stub per program, or launching it with the program's
  bundle as its main bundle, are both possible; neither has been tried.
* **The 64-vCPU cap** limits how many guest threads run at once, not how many exist, once phase 2 lands.
* **Debugging.** LLDB attaches to host processes. Attaching to a stub should reach the guest, which needs
  the companion to serve a debug protocol for each guest process.
