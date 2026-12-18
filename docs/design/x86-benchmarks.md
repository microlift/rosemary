# Design: benchmarking x86-64 emulation against Rosetta 2

Status: the benchmark suite (`tools/x86bench`) is implemented. This document says why each benchmark exists,
records the first baseline, and ranks the gaps it found. How to run the suite is in
[`tools/x86bench/README.md`](../../tools/x86bench/README.md); this document does not repeat it.

## SSE copies and runtime calls on 2026-12-16

On an Apple M4 running macOS 27.2.1, the control was Rosemary `2d97df9d` with Microlift
`51fbb8c`. The updated build used a temporary Cargo patch to test the vector store and
runtime entry changes later committed as Microlift `22c6dcc`. Both builds used the
default memory model and JIT tiers.

The geometric mean across the 122 kernels that completed went from **1.32x to 1.29x**
Rosetta's time in a sweep with `run --scale .1 --runs 1 --reps 3 --timeout 12`.
Six kernels required unavailable CPU features. Both Rosemary builds timed out on
`rt_signal_fault`. The sweep put `atomic_contended4` 60% behind the control, but five
processes at the same scale gave 6.81 and 6.98 ms with over 30% spread in each build.
At quarter scale both medians were 10.4 ms. The apparent slowdowns in `x87_stack` and
`fp_div_sqrt` also disappeared on repeat.

The first four timing columns use `run --scale .25 --runs 3 --reps 5`. The last column
is a separate full-size check with one process and three timed repetitions per engine.
All eight kernels matched Rosetta's checksums in both runs and in a short run with
JIT verification and AOT. The SSE control had 12% spread across processes.

| Kernel | Control ms | Updated ms | Control / Rosetta | Updated / Rosetta | Updated / Rosetta at full size |
|---|---:|---:|---:|---:|---:|
| `mem_copy_sse` | 677.43 | 213.42 | 60.69x | 19.12x | 19.42x |
| `mem_copy_u64` | 31.34 | 30.85 | 2.03x | 2.00x | 2.07x |
| `rep_movsb_4k` | 2.47 | 2.46 | 0.19x | 0.19x | 0.19x |
| `sync_spsc_tso` | 75.99 | 70.38 | 7.53x | 6.97x | 7.99x |
| `rt_bsearch_callback` | 369.21 | 105.03 | 24.40x | 6.94x | 7.03x |
| `rt_objc_send_guest` | 233.57 | 175.95 | 18.89x | 14.23x | 13.97x |
| `rt_objc_send_host` | 277.41 | 206.95 | 20.39x | 15.21x | 15.20x |
| `rt_qsort_callback` | 101.73 | 95.17 | 7.37x | 6.89x | 7.08x |

Microlift keeps the ordering fences in a vector copy loop. In `22c6dcc`, on macOS AArch64,
an aligned destination in a direct load/store pair got a 128-bit release store, which the
backend emits as an `LDXP`/`STLXP` loop. **That store was withdrawn:** Apple silicon faults
on exclusives to non-cacheable memory, so Roblox died with SIGBUS uploading into a
write-combined Metal buffer. The aligned path is now a general-register `STP`, single-copy
atomic under LSE2, and `mem_copy_sse` is back at the control's time (787 against 734 ms at
quarter scale, 21% spread). Two 64-bit `STLR`s ran it in 69 ms but split an aligned
16-byte store, which x86 makes atomic when it reports AVX. An unaligned destination keeps
the original vector store. Both paths leave the source load at its full width, and the
table's `mem_copy_sse` row no longer applies. The [hardware TSO measurements](hypervisor-performance.md)
cover the same kernel under the experimental hypervisor, including first-call costs.

Passing a translated callback to a host function no longer wakes a compiler worker.
This matters most to `bsearch`, where the caller passes the comparator once per search.
`qsort` receives it once for the whole sort. Objective-C sends reuse the running thread
state, and fixed host methods with word-sized arguments can use a cached register layout.
The runtime still checks the current implementation on each send.

## AArch64 follow-up on 2026-12-15

On an Apple M4 running macOS 27.2.1 (26B131), the geometric mean over 120 kernels completed
by all three engines fell from **1.64x to 1.31x** Rosetta's time. For the six real workloads
that completed, including two startup measurements, it fell from **3.32x to 3.12x**.
The control was `dc5c6e59`. Both builds used Microlift `27e27d2a` and the default memory model,
with AOT caching disabled by the runner.

The sweep used `run --scale .25 --runs 1 --reps 3 --timeout 15`. The last column comes from
a separate full-size run with three processes per engine and five timed repetitions per process.
`real` used three processes per engine. The runner reported elevated system load, and barrier
cost varied between runs. Read small differences with caution.

| Kernel | Before / Rosetta | Updated / Rosetta | Updated / Rosetta at full size |
|---|---:|---:|---:|
| `mem_copy_u64` | 76.73x | 1.99x | 1.98x |
| `mem_store_bytes` | 77.63x | 1.18x | 1.24x |
| `mem_sum_stream` | 13.50x | 0.90x | 1.22x |
| `mem_pointer_chase` | 0.99x | 0.99x | 1.00x |
| `rep_movsb_1m` | 5.00x | 4.80x | 3.60x |
| `rep_stosq_64k` | 28.62x | 0.56x | 0.50x |
| `crypto_aesni` | 63.58x | 11.49x | 11.15x |
| `crypto_crc32c` | 19.73x | 1.03x | 1.06x |
| `crypto_pclmul` | skipped | 4.03x | 4.04x |
| `int_popcnt` | skipped | 0.84x | 0.82x |
| `sync_spsc_tso` | 8.10x | 8.14x | 7.48x |

Large gaps remain in SSE copies, code churn, callbacks and Objective-C sends. Both Rosemary builds
timed out on `rt_signal_fault`. Four programs still stopped at the missing imports listed below.
The two newly advertised instructions are excluded from the paired average.

In the real workload run, `zsh_arith` went from 1.41 to 1.09 s, `bash_arith` from 1.35 to 1.16 s,
and `bc_pi` from 503 to 442 ms. `awk_loop` barely changed. Startup did not improve. The medians
for `true` and `x86bench` rose by 1.8 and 1.0 ms respectively, within the observed variation.

A three-process check at quarter scale caught regressions too. Unaligned loads went from 17.0 to
19.9 ms, 32-byte REP copies from 2.75 to 3.45 ms and xxHash-style mixing from 15.0 to 16.6 ms.
The last two still beat Rosetta. The slowdown in `x87_convert` in the sweep did not recur in
this check. Keeping store-to-load forwarding for
push/pop pairs brought `flags_lahf_pushf` back from 10.4 to 7.0 ms (7.1 ms before the changes).
The full-size and real workload runs preceded this last adjustment.

### What changed

The JIT and AOT compilers use acquire loads and release stores in small scalar loops.
A runtime alignment check keeps misaligned accesses on the ordinary load/store path with barriers.
The compiler skips this optimization for dependent load chains and for a store immediately
read back from the same address. It leaves explicit guest fences and 16-byte vector moves intact.
REP MOVS and STOS can
order stores at the boundaries of one fast-string instruction, as described in the
[Intel SDM, volume 3](https://cdrdv2-public.intel.com/671200/325462-sdm-vol-1-2abcd-3abcd.pdf#page=3293).

When the host has the instructions, outlined AES rounds, CRC32C and carry-less multiplication
call native Arm helpers. Calls still cost time, particularly for a chain of AES rounds.
The guest now reports POPCNT and PCLMULQDQ through CPUID. Host calls with up to six integer
arguments can bypass general argument placement. Speculative compilation now looks one hop
ahead by default to leave more CPU time for code the guest reaches during launch.

## Original baseline

Measured 2026-12-15 on an Apple M4, macOS 27.2.1 (26B131), Rosemary `53304e67` (plus this change), Microlift
`ed9a4552`, FEX `80efa77c` for instruction counts. One machine, AOT cache off unless stated.

### Summary

Over 110 kernels both engines ran, Rosemary's steady state takes **1.48x** Rosetta 2's time (geomean); native
arm64 code takes 0.70x. On the six real programs it can run, Rosemary takes **3.51x**. The averages hide a few
large, specific gaps, ranked here by how much they cost and how clear the fix is:

| # | Gap | Evidence | Direction |
|---|---|---|---|
| 1 | A `dmb ish` around every guest load and store | `memory` geomean 6.6x; `mem_copy_u64` 48x, `mem_copy_sse` 85x, `rep_stosq_64k` 9.9x, `rep_movsb_1m` 8.1x. `ROSEMARY_TSO=0` cuts those loops 25-60x, to Rosetta's speed. `hostcost`: `ldapr`/`stlr` cost 1.26x plain accesses, `dmb ish` 46x | `ldapr`/`stlr` for scalar accesses (FEX's scheme); barriers only where no acquire/release form fits |
| 2 | Calls out of translated code | Objective-C sends 19-29x; libc calling back into the guest (`qsort` 8.7x, `bsearch` 28x); `rt_tls_access` 3.8x; `sync_thread_spawn` 3.8x; `cpuid` 9.8x | See `objc-msgsend-cost` work; callbacks need a cheaper host-to-guest entry |
| 3 | AES, CRC32 and CLMUL as runtime calls | `crypto_aesni` 63x, `crypto_crc32c` 20x. `codegen`: `aesenc` and `crc32` compile to calls where Rosetta emits 4 and 1 ARM instructions | Lower to the ARMv8 crypto and CRC32 instructions the M4 has |
| 4 | Flags materialized at every region exit | `codegen` corpus: 2.48x Rosetta's instruction count with flags live at the exit, 1.84x with them dead. `flags_setcc_cmov` 2.95x, `flags_mul_adc` 1.63x. `hostcost`: flags in a GPR cost 3.1x an NZCV save and restore | NZCV-resident flags (step 5 in `x86-emulation-performance.md`) |
| 5 | Interpreter-shaped code | `dispatch` 1.70x, `calls` 1.51x (`call_fib` 2.9x without leaving its region), `zsh` 9.5x, `awk` 5.3x, `bc` 3.2x, `bash` 1.7x | Steps 4-6 of `x86-emulation-performance.md`; `zsh` and `awk` are the real-world checks |
| 6 | Translation cost | `cold_code`: 464 ms for 2000 small functions on the first pass, against 0.6 ms for Rosetta's cached AOT; `startup_x86bench` 39.9 ms against 7.8 ms; first calls typically 2-5x their steady state | `rosemary-aot` engine and `real` start-up rows track it |
| 7 | Vector and FP lowering | `simd_saxpy` 3.75x, `fp_nbody` 2.6x, `fp_round_sse41` 2.3x, `simd_dot_i16` 2.0x. `codegen`: `cvttsd2si` 16 instructions vs Rosetta's 3, `pmovmskb` 24 vs 12, `maxsd` 6 vs 1, `minps` 4 vs 1 | x86 NaN and out-of-range semantics; FEAT_AFP (`FPCR.AH`) may give x86 min/max directly, which needs checking |

Where Rosemary is already faster than Rosetta: small `rep movsb`/`stosb` (0.12-0.21x), 128-bit `div`
(0.10x: Rosetta calls a helper), `pcmpistri` (0.15x), x87 conversion, compare and stack work (0.23-0.53x;
Rosetta's x87 is software), self-modifying code (`jit_patch_target` 0.20x, `jit_data_on_code_page` 0.23x),
signals, C++ throws, `dlsym` and `malloc` (0.19-0.27x, host libraries through the bridge), and 1000-deep
recursion (0.43x; Rosetta's `ret` mispredicts past the return stack, see `hostcost`).

### Correctness and coverage gaps found

Each is a failed or wrong kernel or program, reproducible with `x86bench.py run -k NAME -e rosemary`:

| Kernel or program | What happens |
|---|---|
| `rt_signal_fault` | A SIGSEGV handler that leaves with `siglongjmp` hangs |
| `jit_patch_imm`, `jit_churn` | Rewriting or unmapping code the guest just ran crashes the runtime ("no host frame returns into guest code"; earlier runs faulted in `smc::Snapshot::changed` after the guest unmapped the page) |
| `sqlite_cte`, `perl_loop`, `tcl_loop`, `ruby_loop` | Missing ABI signatures: `os_unfair_recursive_lock_lock_with_options`, `querylocale`, `Tcl_Main`, `os_variant_has_internal_diagnostics` |
| CPUID | Rosemary does not report POPCNT or PCLMULQDQ, which Rosetta reports; `popcnt` already lifts inline (8 instructions with dead flags), so `int_popcnt` and `crypto_pclmul` are skipped only for want of the bit |

Since fixed, each now matching Rosetta's checksum: `fp_mxcsr_switch` (conversions and `ROUND*` ignored
`MXCSR.RC`), `repe_cmpsb` and `repne_scasb` (no `cmps`/`scas` semantics), `x87_transcendental` (no `fyl2x` or
`f2xm1`), `rt_rdtsc` (the run loop did not service the `rdtsc` exit) and `rt_raw_syscall` (raw syscalls never
reached darwin's syscall table under emulation).

On this machine Rosetta's CPUID reports neither AVX2, BMI1/2, LZCNT nor SHA, so those kernels are skipped for
both engines.

### TSO: the numbers behind gap 1

Final-tier code is fence-bound. Steady state and first call (tier 1), in ms:

| Kernel | Default | `ROSEMARY_TSO=0` | Default, first call | `TSO=0`, first call | Rosetta |
|---|---:|---:|---:|---:|---:|
| `mem_copy_u64` | 3924 | 65 | 629 | 614 | 59 |
| `mem_store_bytes` | 1658 | 50 | 493 | 484 | 45 |
| `mem_sum_stream` | 740 | 32 | 85 | 62 | 40 |
| `rep_stosq_64k` | 1243 | 29 | 324 | 318 | 59 |

Tier 1 costs about the same with and without fences, but the final tier is 4-9x slower than tier 1 with them and
9-20x faster without them; this is the "steady state slower than the first call" the report flags. **Fence-bound
times are noisy**: `mem_copy_u64` measured 2848 ms in the baseline run and 3924 ms an hour later, with the same
binary. Compare fence-heavy kernels only within one run, and use a `ROSEMARY_TSO=0` variant to separate fences
from code.

The copy loop in `hostcost`, 6000 passes over 64 KiB, in ms:

| Scheme | Time | vs plain |
|---|---:|---:|
| Plain `ldr`/`str` | 12.1 | 1.00x |
| `stlr` stores only | 12.1 | 1.00x |
| `ldapr`/`stlr` | 15.2 | 1.26x |
| `ldar`/`stlr` | 15.5 | 1.28x |
| `dmb ish` before each access (Rosemary today) | 560 | 46x |
| `ldr; dmb ishld` + `dmb ish; str` | 567 | 47x |
| 16-byte copy, `dmb ish` before each access | | 51x per access |

This contradicts step 7 of `x86-emulation-performance.md`, which says `ldapr`/`stlr` cost the same as
`dmb ish` on the M4: on a streaming loop they cost almost nothing. Caveats before acting on it:

* One thread, no contention. Measure with `sync_spsc_tso` and real programs too.
* `ldapr` takes no immediate offset without FEAT_LRCPC2, and acquire/release accesses must not cross a 16-byte
  boundary even with FEAT_LSE2 (FEX handles the fault and backpatches with a barrier; 2405, 2501).
* SSE loads and stores have no acquire/release form below FEAT_LRCPC3, so vector accesses keep a barrier. FEX
  turns vector and memcpy TSO off by default; for Rosemary that would be a `FIXME (ACCURACY)` decision, not a
  default.

### Codegen against Rosetta and FEX

Over the 74 inline corpus snippets, Rosemary emits 2.48x Rosetta's ARM instruction count without fences
(1461 against 430), and 1.84x when flags are dead at the end (792 against 346). With flags dead, most snippets
match or beat Rosetta; the ones that do not:

| Snippet | Rosemary | Rosetta | Note |
|---|---:|---:|---|
| `lahf` | 58 | 15 | All flags into AH |
| `rcl_1` | 46 | 3 | Rotate through carry |
| `adc_chain` | 24 | 7 | Carry chain: NZCV would keep C live between `adc`s |
| `ucomisd_jp` | 22 | 8 | PF from an FP compare |
| `cvttss2si_block` | 22 | 11 | FEX `MultiInst`: 13 |
| `cvttsd2si` | 16 | 3 | Out-of-range result is `0x8000000000000000` |
| `rep_movsb_cld` | 30 | 13 | FEX `MultiInst`: 54 |
| `pmovmskb` | 24 | 12 | |
| `div_128` | 88 | 11 | Inline, and 10x faster than Rosetta's helper at run time |
| x87 arithmetic, crypto, `pcmpistri` | calls | 1-16 | Runtime helpers or the interpreter |

Against FEX's `InstructionCountCI` (8292 64-bit tests), Rosemary's inline geomean is 2.25x FEX's count; 4857
tests compile to a runtime call, nearly all of them AVX, SSE4.2 string, x87 or crypto instructions. Largest inline
excesses: `mpsadbw` (about 480 instructions against 14), x87 `memcpy4` blocks (361 against 16), `fnstenv`,
16-bit shifts by `cl` (121 against 10-13) and `shld` (147 against 21-25). FEXOpt's `MultiInst` patterns come out
at 1.00x, `AddressingLimitations` at 1.34x.

A count is attributed through source locations, so code Cranelift moved is charged elsewhere: `shl rax, cl`
counts 0 with dead flags because its shift lands on the next instruction's location. Treat single counts as
pointers to code worth reading, and totals over many snippets as the trend.

### Other measurements

* **Return prediction** (`hostcost`): `bl`/`ret` recursion 16 deep costs the same as a `br` return; 128 deep, `ret`
  is 8.2x slower than `br` (173.8 against 21.2 ms), since the return stack overflows. A side stack wins on shallow
  calls and loses on deep recursion, which is why Rosetta loses `call_deep`.
* **`sync_spsc_tso`** passes its ordering check under Rosemary, at 7.4x Rosetta's time. Native code takes 10.8x
  Rosetta's time on this kernel (its C uses acquire/release, so it is correct); the cause is not known, so native
  is no floor here.
* **Real programs**: `startup_true` costs 9.1 ms against Rosetta's 6.6 ms, so start-up is not what makes `zsh` or
  `awk` slow.

## What each benchmark is for

Every kernel targets one mechanism where an x86-on-Arm translator can win or lose, chosen from what Rosetta 2 and
FEX are known to do. "Reported" claims come from FEX's release posts (fex-emu.com, 2303 to 2612, and the "Scourge
of emulation" article) or from Dougall Johnson's "Why is Rosetta 2 fast?"; they were not reproduced here unless a
benchmark below measures them.

| Mechanism | Rosetta 2 | FEX (reported) | Rosemary today | Measured by |
|---|---|---|---|---|
| Flags | NZCV plus FlagM/FlagM2; PF and AF through an Apple extension | Guest SF/ZF/CF/OF resident in NZCV, PF/AF in two GPRs (2312); inverted CF (2409); SETF8/16 for `inc`/`dec` (2403) | Lazy flags in GPRs, materialized at region exits | `flags` group; flag snippets in `codegen`, with and without `--kill-flags`; `hc_nzcv_roundtrip` vs `hc_flags_materialized` |
| Calls and returns | Side stack of `{guest, host}` return pairs, `bl` and `ret` | The same, credited for most of a +39% Cyberpunk 2077 release (2508) | Side stack implemented, off by default | `calls` group; `hc_ret_depth*` vs `hc_br_depth*` |
| Indirect branches | Lookup helper | Per-thread L1/L2 lookup caches, L1 sized dynamically (2511, 2604) | Per-thread link table, shared link cells | `dispatch` group, `call_indirect`, `call_megamorphic` |
| Memory ordering | Hardware TSO | LRCPC `ldapr`/`stlr`; one half barrier for unaligned (2308); vector, memcpy and string TSO off by default (2406, 2511); hardware TSO when the kernel offers it (2306) | `dmb ish` around guest loads and stores | `memory`, `strings`; `sync_spsc_tso` checks ordering; `hc_copy_*` prices each scheme |
| `rep movs`/`stos` | 11-13 ARM instructions per `rep` (see codegen) | memset/memcpy IR operations (2303, 2305), 2-3 to 88 GB/s without TSO (2404), constant direction folded (2312) | Byte or element loop | `strings` group |
| x87 | Software, slow (reported by Dougall) | Stack kept in registers across a block (2408); reduced precision by default; inline transcendentals (2604, 2605); `preserve_all` for fallbacks (2310) | Helpers for most operations | `x87` group, x87 snippets |
| Division | | Narrow divides (FEXOpt `MultiInst`); inline 128-bit divide, about 5x (2611) | Inline 64-bit, helper-free 128-bit path | `int_div64`, `int_div128`, `int_idiv32`, `div_*` snippets |
| SSE4.2 strings, crypto | `pcmpistri` very slow (measured below) | Faster SSE4.2 strings (2610); SHA1/SHA256 peepholes, about 2x (2504, 2611, 2612) | Runtime helpers | `simd_pcmpistri`, `crypto` group |
| Self-modifying code | | Partial inline SMC (2501); faster full detection (2609); Mono stutter (2509) | Page snapshots, region invalidation | `jit` group |
| Translation cost | AOT at first launch, cached | Disk code cache (2609, 2610); multiblock halves JIT time (2502) | Tiered JIT; optional AOT cache | `startup` group, `cold` column, `rosemary-aot` engine, `real` start-up rows |
| Leaving translated code | Host libraries through Rosetta's runtime | Thunks to host libraries; per-syscall handlers (2403); RDTSC scaling (2503) | ABI bridge to host libraries; Objective-C sends | `runtime` group |
| AVX | Not reported by Rosetta's CPUID on this machine | 256-bit as two 128-bit halves (2407) | Not reported by CPUID; lifted through the interpreter | `avx2_*` kernels (skipped where CPUID lacks AVX2) |

The FEXOpt tests (`unittests/InstructionCountCI/FEXOpt`) name the multi-instruction patterns FEX optimizes as a
unit: pushes merged into `stp`, narrowed divides, `xgetbv` with a constant index, `cvtss2si` blocks, SHA round
pairs, addressing modes past the immediate range. `codegen/corpus.asm` mirrors the ones Rosemary is likely to see
and names the FEX test in each snippet's note; `codegen --fex` counts all of them.

## How to read the numbers

* Kernel times are steady state: the median of five calls after one untimed call, per process, then the median
  over three processes. The first call is reported as `cold`.
* Ratios are against Rosetta 2 on the same binary. Below 1 means Rosemary is faster.
* Instruction counts are a proxy. A count that falls while no kernel moves was not on a hot path.
* FEX's counts assume its own host features and no TSO fences, so compare them with the `no dmb` column.
