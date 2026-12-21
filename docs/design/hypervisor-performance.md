# Hardware TSO and hypervisor performance

The [hypervisor companion](hypervisor-companion.md) already brings steady-state SSE copies
within measurement noise of Rosetta 2. Keep it opt-in while we work on thread and VM costs,
GPU memory and SkyLight reliability. The decision to use it for an application should depend
on end-to-end performance and correctness.

## Why keep ordinary stores

[Microlift 489d369](https://github.com/microlift/microlift/commit/489d36967c4ef81fb5012895ecd7b16612cda514) withdrew the exclusive loop.
Alignment alone cannot establish that a destination supports exclusives. An aligned Metal
upload can land in write-combined memory, and `LDXP` adds a read to a guest store.
Keep the [full-width store and software fences](x86-benchmarks.md) on the ordinary path.
Splitting an aligned 16-byte store loses atomicity. Hardware TSO addresses ordering only.
It gives no permission to issue exclusives on driver mappings.

[FEX's discussion](https://fex-emu.com/Scourge-of-emulation/) covers ordering and alignment.
In [FEX 4965bf4](https://github.com/FEX-Emu/FEX/blob/4965bf47ee7f56ed2b2166da3c28d118e934878b/FEXCore/Source/Interface/Config/Config.json.in#L607-L642),
`TSOEnabled` defaults on and `VectorTSOEnabled` defaults off. With vector ordering enabled,
the [128-bit store](https://github.com/FEX-Emu/FEX/blob/4965bf47ee7f56ed2b2166da3c28d118e934878b/FEXCore/Source/Interface/Core/JIT/MemoryOps.cpp#L1841-L1863)
uses `DMB ISH` then `STR Q`. `MemcpySetTSOEnabled` applies to REP MOVS/STOS.
`HalfBarrierTSOEnabled` controls backpatching on unaligned accesses. None selects
an exclusive loop for ordinary vector stores. FEX does use an exclusive pair as a
[compare-exchange fallback](https://github.com/FEX-Emu/FEX/blob/4965bf47ee7f56ed2b2166da3c28d118e934878b/FEXCore/Source/Interface/Core/JIT/AtomicOps.cpp#L11-L77).

## Baseline on Apple M4, macOS 27.2.1 (26B131)

Measured 2026-12-16 on Rosemary `947cc653` with Microlift `489d369`, before the signal
stack change below. All times are milliseconds, lower is better. HV runs Rosemary with
4 KiB guest pages. The first nine rows are warm medians across three processes with
three repetitions each at scale 0.1. The remaining rows include process startup.
Checksums and application outputs agreed.

| Workload | Rosetta 2 | Rosemary | Rosemary in HV |
|---|---:|---:|---:|
| `mem_copy_sse` | 4.80 | 577.8 | 4.47 |
| `mem_copy_u64` | 6.39 | 12.6 | 7.01 |
| `sync_spsc_tso` | 3.97 | 31.3 | 5.85 |
| `sync_condvar_pingpong` | 8.14 | 6.35 | 30.1 |
| `sync_thread_spawn` | 4.45 | 14.8 | 47.4 |
| `rt_mmap_munmap` | 5.72 | 4.73 | 12.8 |
| `rt_bsearch_callback` | 6.04 | 42.5 | 49.3 |
| `rt_objc_send_guest` | 5.43 | 70.8 | 75.6 |
| `jit_churn` | 4.48 | 231.5 | 248.5 |
| `startup_true` | 8.00 | 9.44 | 45.4 |
| `startup_x86bench` | 9.39 | 42.7 | 83.7 |
| `bash_arith` | 704.6 | 1052.3 | 1447.3 |
| `zsh_arith` | 126.0 | 1022.1 | 932.8 |
| `awk_loop` | 260.6 | 1357.4 | 936.8 |
| `bc_pi` | 153.4 | 427.9 | 442.7 |

At scale 0.25 with five repetitions and three runs, warm SSE copies took 11.1 ms on
Rosetta, 11.0 ms under HV and 10.7 ms under HV with 16 KiB pages. The spreads were
7%, 4% and 1%. The first calls took 10.9, 56.1 and 52.5 ms respectively. Larger pages
helped thread creation here but increased map/unmap from 30.5 to 32.2 ms.

Running the arm64 benchmark directly isolates overhead that exists without translation.
At scale 0.1, condition variable ping-pong took 6.35 ms on the host, 21.07 ms under HV
and 21.71 ms under HV with `--tso`. Map/unmap took 4.02, 11.74 and 12.09 ms, and thread
creation took 2.16, 8.33 and 8.61 ms in the same order.

## Alternate signal stacks

`sync_thread_spawn 1 8` creates and joins 18,000 workers including the cold call.
With 16 KiB pages the guest ran out of memory zeroing a 512 KiB alternate signal stack
in [thread entry](../../crates/rosemary/src/thread.rs). The stacks alone could touch
8.79 GiB against an 8 GiB guest pool. Reserving the storage uninitialized
let signal delivery write the frames on demand. The same workload completed with
checksum `00000000003d0900`. Anonymous faults per thread fell from about 35 to 5 in
one-second samples.

Paired runs of `sync_thread_spawn .1 3` alternated the two release binaries three
times per configuration. Peak RSS is the median from macOS `/usr/bin/time -l` for
the whole process. All runs returned the same checksum.

| Configuration | Before (ms) | After (ms) | Before (MiB) | After (MiB) |
|---|---:|---:|---:|---:|
| Rosemary | 17.94 | 10.59 | 444 | 69 |
| HV, 4 KiB | 51.83 | 22.08 | 581 | 188 |
| HV, 16 KiB | 33.68 | 20.04 | 606 | 238 |

Each stack is now an anonymous mapping owned by a raw pthread key. Its destructor runs when
a secondary thread ends, including detached workers and `pthread_exit`. It disables the stack
before unmapping it, so a fault in a later destructor is reported on the thread's own stack.
macOS does not run key destructors on the main thread inside `exit`, so exit reporting keeps
its stack. A stack the guest displaced is reinstalled rather than mapped again. One still in
use by a handler that ended its thread is left mapped.

On `sync_thread_spawn 1 8` without HV, virtual size fell by 9.0 GiB, which matches 18,000 leaked
stacks. Under HV with 16 KiB pages, peak RSS fell from 1035 to 203 MiB. Five paired runs
took a median of 185 ms before and 182 ms after. The checksum did not change.

## Follow-up order

1. **Separate waiting from execution.** In one second of ping-pong, HV recorded
   213,171 calls each to `psynch_cvwait` and `psynch_cvsignal`, with only three vCPU
   attaches. Instrument [sync forwarding](../../crates/hypervisor/src/sync.rs) to
   split address lookup, lock contention, page pinning, host sleep and wake-to-resume
   latency. Record pool occupancy and time reacquiring a vCPU. Compare one vCPU,
   two and the default pool. Preserve pins across concurrent unmaps and keep the
   single-vCPU blocking tests bounded. Check tail latency and fairness before tuning
   when a waiter gives up its vCPU.
2. **Count invalidations by cause.** One second of map/unmap recorded 231,736
   `munmap` calls and 231,735 TLB broadcasts (228 ms cumulative). Split page and
   full invalidations, local and remote work, protection changes and retirement.
   [GuestSpace](../../crates/hypervisor/src/space.rs) already batches pages.
   Start with redundant broadcasts where no peer holds a translation. EL1 now does
   them on the way back to EL0, without an exit of their own.
   [`tlb_shootdown.c`](../../crates/hypervisor/tests/fixtures/tlb_shootdown.c) looks
   for stale translations across vCPUs after unmap/remap and permission downgrade.
   Cover JIT code reuse too before eliding any. Compare both page sizes.
3. **Profile short-lived processes and shell loops separately.** Time VM creation,
   dyld and shared-cache setup, the first lifted block and shutdown. One second of
   `bash_arith` included 194,909 `__pthread_sigmask` calls. Measure copy-in/out and
   pending-signal checks before changing that path. Verify signal delivery and use
   `awk_loop` as a control. Continue callback and Objective-C work in the ABI bridge
   independently of HV.

## Application checks before wider use

* **GPU memory.** Start with a small Metal fixture for shared and write-combined
  buffers. Upload with aligned and unaligned copies, check GPU readback, then release
  and reuse the address. Compare the ordinary path and HV. Trace mapping identity,
  tag, backing, page attributes and permissions through Mach replies, `vm::adopt`
  and `vm::retire_stale_host`. Keep the [driver-memory guard](../../crates/hypervisor/src/phys.rs)
  enabled. The experimental GPU passthrough can panic the host. For unsupported
  backing, investigate host-owned buffers with explicit synchronization and verify
  visibility in both directions before allowing the mapping.
  [`metal_memory.m`](../../crates/hypervisor/tests/fixtures/metal_memory.m) covers
  the first part. It found that a buffer the driver mapped starting below a freed,
  still-adopted region was not retired at the IOKit reply. The guest then wrote the
  overlap into the old pages, which caused flickering UI, missing textures and wrong
  material reflections in Subnautica Below Zero. With the reply check fixed, x86-64
  runs through Rosemary under HV went from 7,127 failures in 30 seconds to none, and
  the game rendered correctly through demanding areas.
  A rarer form of the same corruption remained: a region found stale was briefly
  neither watched nor queued, so another thread's reply check missed it. The fixture
  shows it only with that window held open (397 failures in 9 seconds with 300 us,
  none once fixed). A test in [`watch.rs`](../../crates/hypervisor/src/watch.rs)
  shows it with no delay.
* **Subnautica Below Zero.** Replay a fixed save and camera path with identical graphics
  settings under Rosetta, Rosemary and HV. Separate loading, menus and gameplay. Capture
  `ROSEMARY_FPS=1`, frame-time percentiles, RSS, GPU errors and `Player.log`. Use separate
  `ROSEMARY_HV_STATS=5` runs to correlate stalls with waits, protection changes and
  faults. Repeat with both page sizes. Require correct rendering, stable memory use
  and a repeatable gameplay improvement over ordinary Rosemary.
* **Wine and SkyLight.** Repeat the same prefix, app and window transitions. Count
  failures per attempt. Record the macOS build, cache UUID, crashing image and offset,
  guest PC, FAR, ESR, stack and PID-scoped host log. Use `ROSEMARY_HV_PROBE` at a
  recurring site or `ROSEMARY_HV_STACKS` for hangs. Keep a guest SkyLight fault
  distinct from the host IMK exception seen when `winecfg` loses focus. Test focus
  changes and opening/cancelling Add Application separately. Reduce each failure to
  a fixture before changing mapping or thread behavior.

## Reproduce the comparisons

From the repository root on Apple silicon, sign a copy of the companion. The wrapper
lets [x86bench](../../tools/x86bench/README.md) pass Rosemary its usual arguments.

```sh
cargo build --locked --release -p rosemary --bin rosemary -p hypervisor --bin rosemary-hv
d=target/hv-followup
mkdir -p "$d"
cp target/release/rosemary-hv "$d/rosemary-hv"
codesign --force --sign - --entitlements crates/hypervisor/hypervisor.entitlements "$d/rosemary-hv"
cat > "$d/hv" <<'SH'
#!/bin/sh
exec "$PWD/target/hv-followup/rosemary-hv" "$PWD/target/release/rosemary" "$@"
SH
chmod +x "$d/hv"
hv="hv=rosemary,rosemary=$d/hv"
tools/x86bench/x86bench.py run -e rosetta -e rosemary -e "$hv" \
  -k mem_copy_sse -k mem_copy_u64 -k sync_spsc_tso -k sync_condvar_pingpong \
  -k sync_thread_spawn -k rt_mmap_munmap -k rt_bsearch_callback -k rt_objc_send_guest \
  -k jit_churn --scale .1 --runs 3 --reps 3 --timeout 18 -o "$d/kernels.json"
tools/x86bench/x86bench.py real -e rosetta -e rosemary -e "$hv" \
  -k 'startup_*' -k '*_arith' -k awk_loop -k bc_pi --runs 3 --timeout 15 -o "$d/apps.json"
```

For 16 KiB add `-e "hv16=rosemary,rosemary=$d/hv,ROSEMARY_HV_16K_PAGES=1"`.
For arm64 controls, run `target/x86bench/x86bench-arm64 run sync_thread_spawn .1 3`
directly, then prefix the command with `"$d/rosemary-hv"` and with `"$d/rosemary-hv" --tso`.
For profiling, set `ROSEMARY_HV_STATS=1` separately. Wait counters include sleep and
can overlap across threads.

To repeat the thread stress test after the allocation change, run the following.
Older builds can exhaust the guest pool during this test.

```sh
ROSEMARY_AOT_CACHE=0 ROSEMARY_AOT_BACKGROUND=0 ROSEMARY_HV_16K_PAGES=1 \
  "$d/hv" run --emulated "$PWD/target/x86bench/x86bench" run sync_thread_spawn 1 8
```

## Correctness checks

Use `ROSEMARY_STATS=1` outside timed runs. Expect total store order by fences on
the host and in hardware under HV. Rosemary requests hardware ordering per guest
thread. Check that it survives migration between vCPUs and that cached code compiled
for one memory model cannot run under the other.

```sh
cargo test --release --locked -p hypervisor --test blocking_io --test guest -- --test-threads=1
clang++ -std=c++20 -O1 -fno-vectorize -fno-slp-vectorize -arch x86_64 \
  crates/hypervisor/tests/fixtures/tso_litmus.cpp -o "$d/litmus"
ROSEMARY_STATS=1 "$d/hv" run --emulated "$PWD/$d/litmus" 1000000
```

Repeat with `ROSEMARY_HV_16K_PAGES=1`. All 11 integration tests passed at both page
sizes and the message-passing litmus observed zero reorderings in a million rounds
each. With `ROSEMARY_HV_VCPUS=1` the spinning litmus exceeded 20 seconds at a million
rounds. A reduced single-vCPU run completed 128 rounds with zero reorderings.
