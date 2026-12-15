# Design: benchmarking x86-64 emulation against Rosetta 2

Status: the benchmark suite (`tools/x86bench`) is implemented. This document says why each benchmark exists,
records the first baseline, and ranks the gaps it found. How to run the suite is in
[`tools/x86bench/README.md`](../../tools/x86bench/README.md); this document does not repeat it.

Measured 2026-12-15 on an Apple M4, macOS 27.2.1 (26B131), Rosemary `53304e67` (plus this change), Microlift
`ed9a4552`, FEX `80efa77c` for instruction counts. One machine, AOT cache off unless stated.

## Summary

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
| `fp_mxcsr_switch` | **Wrong result.** `cvtsd2si` ignores the MXCSR rounding mode written by `ldmxcsr`: the sum is exactly what round-to-nearest gives |
| `repe_cmpsb`, `repne_scasb` | The interpreter refuses `cmpsb` and `scasb` |
| `x87_transcendental` | The interpreter refuses `fyl2x` |
| `rt_rdtsc` | `rdtsc` stops the guest ("guest stopped ... rdtsc (code 0x3)") |
| `rt_raw_syscall` | A raw `syscall` (`getpid`, 0x2000014) is "not translated" |
| `rt_signal_fault` | A SIGSEGV handler that leaves with `siglongjmp` hangs |
| `jit_patch_imm`, `jit_churn` | Rewriting or unmapping code the guest just ran crashes the runtime ("no host frame returns into guest code"; earlier runs faulted in `smc::Snapshot::changed` after the guest unmapped the page) |
| `sqlite_cte`, `perl_loop`, `tcl_loop`, `ruby_loop` | Missing ABI signatures: `os_unfair_recursive_lock_lock_with_options`, `querylocale`, `Tcl_Main`, `os_variant_has_internal_diagnostics` |
| CPUID | Rosemary does not report POPCNT or PCLMULQDQ, which Rosetta reports; `popcnt` already lifts inline (8 instructions with dead flags), so `int_popcnt` and `crypto_pclmul` are skipped only for want of the bit |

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
| x87 arithmetic, crypto, `pcmpistri`, `cmpsb`/`scasb` | calls | 1-16 | Runtime helpers or the interpreter |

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
