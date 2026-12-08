# Comparing Rosemary's code with Rosetta 2's

These tools put Rosetta 2's ahead-of-time translation of an x86-64 function beside Rosemary's code for the same
guest instructions. Use them to find out why a hot region runs slower under Rosemary.

| Tool | What it does |
| --- | --- |
| `aotdump.c` | An x86-64 dylib that dumps the `.aot` files Rosetta mapped into a process. |
| `aot-rebuild.py` | Turns those dumps back into an `.aot` file. |
| `rosetta-aot.py` | Prints each x86 instruction of a range next to Rosetta's ARM translation of it. |
| `crates/rosemary/examples/rmcdump.rs` | Dumps the regions of a Rosemary AOT cache file (`.rmc`) that hold given addresses. |
| `rmc-annotate.py` | Disassembles one `rmcdump` region and labels it with its x86 instructions. |

The Python tools need LLVM's `llvm-objdump` and `llvm-mc` (Homebrew's `llvm`, or set `LLVM_BIN`).

## Getting Rosetta's translation

`/var/db/oah` is protected by SIP. A translated process maps its own `.aot` file readable, though, so a library
loaded into it can copy the file out. The hardened runtime ignores `DYLD_INSERT_LIBRARIES`, so run an ad-hoc
signed copy. Re-signing changes the file's hash, so Rosetta translates the copy afresh, but the code is the same.

```sh
cc -arch x86_64 -O2 -dynamiclib -o aotdump.dylib tools/rosetta-aot/aotdump.c
ditto ~/prefixes/default/root/Applications/Roblox.app /tmp/RobloxX.app
codesign --force --deep -s - /tmp/RobloxX.app
AOTDUMP_DIR=/tmp/rbx DYLD_INSERT_LIBRARIES=$PWD/aotdump.dylib /tmp/RobloxX.app/Contents/MacOS/RobloxPlayer
tools/rosetta-aot/aot-rebuild.py /tmp/rbx RobloxPlayer.aot RobloxPlayer
tools/rosetta-aot/rosetta-aot.py RobloxPlayer.aot /tmp/RobloxX.app/Contents/MacOS/RobloxPlayer 0x102c8f9e2 0x102c8faec
```

The first launch waits while `oahd` translates the binary. Code the guest generates at run time is not in the
`.aot`. With `AOTDUMP_ANON=1`, creating `$AOTDUMP_DIR/trigger` dumps Rosetta's executable anonymous regions as
well, but no map from those back to x86 addresses is known.

Rosetta's lookups for indirect branches, missed returns and similar run in `/usr/libexec/rosetta/runtime`. Each
`.aot` text segment is followed by a `__RUNTIME` segment that maps that file from offset `0x20000`. A
`bl __RUNTIME+n` is therefore `runtime_entry+n` in that file, and `llvm-objdump` can disassemble it there.

## Getting Rosemary's code

Addresses are the image's own (unslid) file addresses. Profile output names run-time addresses, labelled
`image+offset`.

```sh
cargo run --release -p rosemary --example rmcdump -- \
  ~/.cache/rosemary/aot/<build>/<machine>/<config>/<image sha256>.0.rmc 0x102c8f9e2 > dump.txt
tools/rosetta-aot/rmc-annotate.py dump.txt <region index> RobloxPlayer
```

Cache files depend on the configuration (`ROSEMARY_DEAD_FLAGS` and others), so read the one the profiled run used.
`.0.rmc` is the hot part, and `.1.rmc` holds the rest.

## The `.aot` format

This was worked out on macOS 27.2 from small x86 programs. Each program repeated one instruction, so its
translation could be compared with the map. It may change with any macOS update.

* The file is an arm64 Mach-O. The guest's own symbols are copied into its symbol table, so a stripped binary
  has none.
* Load command `0xcacaca01` holds six u32s: path offset, path length, fragment table offset, fragment count, the
  low 32 bits of the x86 `__text` address, and 0. Offsets are relative to the file offset of `__LINKEDIT`.
* A fragment is eight u32s: `arm_off, arm_size, x86_off, x86_size, branch_off, branch_size, imap_off, imap_size`.
  `arm_off` counts from the first `__text` (VA `0x1000`). `x86_off` counts from the x86 `__text`. Large images
  have several fragments.
* The instruction map starts with twelve u32s: `0x10204, 0, 0, 0, size, chunk count, chunk table offset, stream
  offset, 0, 0, 0, 257`. Each chunk is `{x86_off, arm_off, stream byte offset, entry count}` and holds up to 257
  entries.
* An entry is two Golomb-Rice codes, read least significant bit first: the ARM instruction count with `k = 1`,
  then the x86 length with `k = 2`. The quotient is a run of ones ended by a zero. One entry may cover several
  fused x86 instructions, such as a run of pushes.
* `(0, 0)` is an escape. It is followed by 31 bits holding the ARM count divided by two, then a signed 32-bit
  x86 step. It jumps over inline data, or back to an overlapping decode that Rosetta translated speculatively.
  Such decodes become `brk #0xb` stubs that hold the original bytes.
* **Not understood:** entries with no ARM instructions and a nonzero x86 length. They appear near switch
  dispatch and near the branch islands that later fragments need. A chunk that holds one decodes wrongly from
  there on. On Roblox 0.749, 97% of the first fragment's chunks decode cleanly, but only 20% of the second's.
  `rosetta-aot.py --check` counts the clean chunks. Check a lookup against the disassembly before relying on it.
* The branch data (`branch_off`) has not been decoded.

## Provenance

The listings these tools print are Apple's output. They are fine to read for comparison. Before any of them goes
into the repository, see the note under "Rosetta 2, observed" in `docs/design/x86-emulation-performance.md`.
