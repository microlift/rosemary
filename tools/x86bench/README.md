# x86bench

Benchmarks that compare Rosemary's x86-64 emulation (Microlift) with Rosetta 2 and with native arm64 code, so
that each change can be measured against the same yardstick. Three kinds of measurement:

| Command | What it measures | Answers |
|---|---|---|
| `run` | About 130 timed kernels in one x86-64 binary (`src/`) | How fast is steady-state translated code, per mechanism? |
| `real` | Whole programs shipped with macOS (bash, awk, bc, sqlite3, ...) | Does a kernel win show up in real code? |
| `codegen` | Host instructions emitted per x86 snippet, vs FEX and Rosetta | Where does the lifter emit more code than it needs to? |

Findings, and why each kernel exists, are in
[`docs/design/x86-benchmarks.md`](../../docs/design/x86-benchmarks.md). `tools/monobench` and `tools/unitybench`
cover Mono and Unity shapes and are not repeated here.

## Requirements

- An Apple silicon Mac with Rosetta 2 installed (`softwareupdate --install-rosetta`).
- Xcode command-line tools (`cc`, Python 3.9 or later). The runner uses only the standard library.
- A release build of Rosemary: `cargo build --release --bin rosemary`.
- For `codegen`: `nasm` (`brew install nasm`). `--fex` needs a FEX checkout; `--rosetta` needs nothing else.

Everything builds into `target/x86bench/` (override with `X86BENCH_BUILD`). Results go to
`target/x86bench/results/` unless `-o` names a file.

## Quick start

```sh
tools/x86bench/x86bench.py list                          # kernels, groups and required CPU features
tools/x86bench/x86bench.py run -g calls                  # one group, Rosetta vs Rosemary
tools/x86bench/x86bench.py run -k 'mem_*' -e rosetta -e rosemary -e native
tools/x86bench/x86bench.py real                          # whole programs
tools/x86bench/x86bench.py codegen --rosetta --fex ~/src/FEX
```

Run it with `python3 -I`, or directly (it has a shebang). Each command prints a Markdown report and writes a JSON
file with every sample, the machine state and the exact binaries used; `report` re-renders a JSON file and
`compare` diffs two.

## Engines

| Engine | Runs the x86-64 binary with | Use it for |
|---|---|---|
| `rosetta` | `arch -x86_64` | The baseline every ratio divides by |
| `native` | The arm64 build of the same source (universal system binaries: their arm64e slice) | The floor: what the host can do |
| `rosemary` | `rosemary run --emulated`, AOT cache off | Default behaviour, tiering included |
| `rosemary-final` | As `rosemary`, plus `ROSEMARY_NO_JIT_TIERS=1` | Codegen A/B tests: every region compiled once, at the final tier |
| `rosemary-aot` | As `rosemary`, with a fresh AOT cache built by `rosemary aot` first | What a prepared install sees |
| `rosemary-arm64`, `rosemary-arm64-final` | As `rosemary` and `rosemary-final`, on the arm64 build | The arm64 guest path; compare with `native` |

A variant adds variables or another binary: `-e NAME=BASE[,VAR=VALUE...][,rosemary=PATH]`.

```sh
# Is TSO the cost? Same binary, fences off.
x86bench.py run -k 'mem_*' -e rosemary-final -e notso=rosemary-final,ROSEMARY_TSO=0
# Old build against new, both at the final tier.
x86bench.py run -g calls -e old=rosemary-final,rosemary=/tmp/old/target/release/rosemary -e rosemary-final \
    --baseline old
```

`ROSEMARY_*` or `DYLD_*` variables in the calling shell apply to every engine; the runner warns about them and
records them in the JSON.

## Taking a measurement you can trust

1. **Prepare the machine.** Plug in, turn Low Power Mode off, close other work (browsers, builds, indexing). The
   runner records power source, Low Power Mode and load average, and warns when any is off.
2. **Build release binaries.** Never judge emulation speed from a debug build.
3. **Run at least 3 processes per engine** (`--runs`, default 3). Engine order rotates every run so that thermal
   drift does not favour one engine, and each process times `--reps` calls (default 5) after one untimed cold
   call. The reported time is the median over processes of each process's median; `spread` is
   `(max - min) / median` of those per-process medians.
4. **Trust a difference only beyond the noise.** `compare` marks a change as noise when it is within the larger
   spread of the two runs (or 2%). Look at the per-process times in the JSON when the spread is large.
5. **Check the checksums.** Every kernel returns a checksum of its work; each engine's must match the reference
   engine's (Rosetta, else native). A mismatch is a correctness bug, not noise, and the report shows it as
   **WRONG**. A kernel whose checksum changes from one call to the next is `UNSTABLE`, also a bug (in the
   kernel or the engine). `sync_spsc_tso` folds a TSO violation count into its checksum, so it fails if memory ordering is
   broken.
6. **Keep translation out of the timed path.** The first call of a kernel is reported separately (`cold`), and
   kernels whose steady state is slower than their first call are listed: under Rosemary that means a higher
   tier produced worse code. Rosetta translates a binary on its first launch and caches it, so `run` and `real`
   do an untimed pass per engine before timing. The `rosemary` engines turn the AOT cache off so that no run
   sees another's cache.
7. **Change one thing at a time.** For a codegen change, compare `rosemary-final` builds; for tiering, compare
   `rosemary`; for start-up, look at `cold`, `startup` and `real`.

`--scale` multiplies every kernel's work; a time that does not scale with it is a one-off cost (translation,
first-touch faults), not steady state.

## Kernel groups

| Group | Covers | Why it is here |
|---|---|---|
| `calls` | Direct, indirect, virtual, polymorphic, recursive, deep and tail calls; calls with live flags | Rosetta keeps `bl`/`ret` paired with the host return predictor; Rosemary's region exits cost most here |
| `dispatch` | `switch` and computed-goto interpreters, random branches, quicksort | Indirect-branch lookup, the hot path of every interpreter and JIT |
| `flags` | `adc` chains, parity, `lahf`/`pushf`, `setcc`/`cmov`, shifts by `cl`, flags across blocks, overflow checks | x86 flags against AArch64 NZCV: FEX and Rosetta map most of them directly |
| `memory` | Copies (64-bit and SSE), byte stores, streaming reads, pointer chasing, histograms, unaligned and stack traffic | Software TSO uses acquire loads and release stores in eligible scalar loops. Vector copies and misaligned accesses still pay for barriers |
| `sync` | Atomics, `mfence`, contended counters, a TSO litmus test, condvars, mutexes, thread creation | Atomics and the host thread library through the ABI bridge |
| `strings` | `rep movs`/`stos` of every size and direction, `cmps`, `scas`, `lods`/`stos` loops, libc `memcpy` | FEX lowers `rep movs` to a memcpy; byte-at-a-time loops are the trap |
| `fp`, `x87` | n-body, Mandelbrot, NaN compares, conversions, denormals, rounding, MXCSR changes; x87 arithmetic, transcendentals, conversion, stack and compare | x86 FP semantics that AArch64 does not share (NaN propagation, out-of-range conversion, 80-bit x87) |
| `simd` | SSE through SSE4.2 and AVX2 kernels: saxpy, 4x4 matrices, dot products, `pshufb`, blends, min/max, conversion, shuffles, `pcmpistri`, gathers | Vector lowering, including instructions with no AArch64 twin |
| `integer` | `div`/`idiv` (64 and 128-bit), 128-bit multiply, bit scans, `popcnt`, BMI2, double shifts, partial registers, CRC tables, xxHash | Integer instructions whose x86 semantics need extra host work |
| `crypto` | SHA-256 in software, AES-NI, `pclmulqdq`, SHA-NI, CRC32C | Crypto extensions, mapped to the ARMv8 crypto extension or emulated |
| `runtime` | `cpuid`, `rdtsc`, raw syscalls, libc calls, `malloc`, callbacks from libc (`qsort`, `bsearch`), TLS, Objective-C sends, `setjmp`, signals, `mmap`, `dlsym`, `snprintf` | Leaving translated code: the ABI bridge, signals and host libraries |
| `jit` | A steady JIT loop, patched immediates and targets, data on a code page, code churn | Self-modifying code, as Mono, .NET, V8 and LuaJIT do it |
| `startup` | `noop` and `cold_code` (2000 distinct functions, each run once per pass) | Translation cost: `cold` against steady state |
| `hostcost` | Native only: the host-side cost of the code shapes an emulator can emit | Calibrates what a codegen change can win; see below |

Kernels need CPU features; one that the engine's CPUID does not report is skipped and listed under Skipped, so
an engine is never charged with a feature it does not claim to have.

### `hostcost`: what the alternatives cost on this CPU

These arm64-only kernels run under the `native` engine and time the code an emulator could emit, not x86 code:
a 64 KiB copy with plain accesses, with `dmb ish` around each access, with half barriers, with `ldar`/`stlr`,
with `ldapr`/`stlr` and with only `stlr`; a vector copy with and without fences; returns 16 and 128 deep
(`ret` past the return stack) against `br`; NZCV saved and restored against flags kept in a GPR. Use them
before a codegen change to know its ceiling, and rerun them on each new CPU generation.

## Real-world workloads

`real` runs programs that ship with macOS. Their system binaries are universal, so `native` runs the arm64e
slice and the x86-64 engines run the x86-64 slice. Each prints a known answer, which is checked.

| Workload | Exercises |
|---|---|
| `startup_true`, `startup_x86bench` | Process start and exit, the fixed cost under everything else |
| `bash_arith`, `zsh_arith` | Shell interpreters: dispatch, `malloc`, string handling |
| `awk_loop` | Doubles in an interpreter loop |
| `bc_pi` | Bignum integer arithmetic (pi to 2500 digits) |
| `sqlite_cte` | SQLite's bytecode VM on a recursive CTE |
| `perl_loop`, `tcl_loop`, `ruby_loop` | Three more interpreters |

A row Rosemary cannot run shows `FAIL` with the reason (usually a missing ABI signature), which is itself a
finding. Games and apps (Subnautica, Roblox, Undertale) have their own procedures in the memory notes and in
`docs/design/x86-emulation-performance.md`; use those for frame-time numbers.

## Codegen: counting host instructions

`codegen` assembles each snippet in `codegen/corpus.asm` with NASM, lifts and compiles it with the final tier's
compiler through the `liftdump` example (built by `cargo build --release -p rosemary --example liftdump`
unless `--no-build` is given), and counts the host instructions whose source
location is one of the snippet's own guest instructions (the trailing `ret` excluded). A `dmb`, which carries no
source location, is charged to the instruction after it. The report gives, per snippet:

- **Rosemary**, **no dmb**, **dmb**: the count, the count without TSO fences, and the fences.
- **region**: the whole compiled region, exit code included. It depends on which registers the snippet writes,
  so it is context, not a score.
- **call**: the snippet leaves compiled code (a runtime helper, or the interpreter for an unsupported
  instruction); its real cost is far above its count.
- **Rosetta** (with `--rosetta`): ARM instructions Rosetta's AOT translation maps to the same x86 instructions.
  The runner links all snippets into one x86-64 executable, runs it once under Rosetta with
  `tools/rosetta-aot/aotdump.c` injected, rebuilds the `.aot` and reads its instruction map with
  `tools/rosetta-aot/rosetta-aot.py`. Rosetta has hardware TSO, so compare it with **no dmb**.
- **FEX**: the expected count from FEX's `InstructionCountCI`, where a snippet mirrors a FEX test.

Flags live at the snippet's end are materialized at the exit, which is a real cost but hides how well a flag
was handled inside the block. `--kill-flags` appends `test esp, esp` so that no flag stays live, and counts
the snippet as a block whose flags die.

```sh
x86bench.py codegen --rosetta -o before.json
# ... change Microlift or the lifter ...
x86bench.py codegen --rosetta -o after.json
x86bench.py codegen-compare before.json after.json
x86bench.py codegen --env ROSEMARY_TSO=0 -k 'load_*'      # variables liftdump honours
```

`--fex DIR` adds every 64-bit test from `DIR/unittests/InstructionCountCI` (about 8300), groups the ratios by
FEX file, and lists the largest excess. FEX's counts assume its own host features (the `FlagM`, `AFP`, `SVE128`
directories enable extensions) and no TSO fences, so read them as a target, not as a tie. The geomean leaves out
snippets that compile to a call, since their counts say nothing about speed.

Instruction counts are a proxy. A kernel that gets faster is the result; a count that drops without a kernel
moving is a hint that the code was not hot.

## Adding a kernel

Put it in the group's file under `src/`, registered with `KERNEL(name, group, n, features, "what it shows")`
(or `KERNEL_T` when it needs a compiler target attribute such as `"sse4.2"`):

- Take `n` iterations and return a checksum of everything computed, so that the compiler cannot delete the work
  and so that a wrong answer is caught. Results must not depend on timing, addresses or thread scheduling.
- Choose `n` so that one call takes 20-200 ms under Rosetta. `x86bench run <name> 1 1` prints one call.
- Use `bench_skip("reason")` when the host cannot run it (no RWX memory, for example); a skip is reported, not
  failed.
- Check it under every engine before relying on it: the same checksum everywhere, and no `UNSTABLE`.

Snippets go in `codegen/corpus.asm` as `;; name | note` followed by NASM lines; name the FEX test a snippet
mirrors in its note.
