#!/usr/bin/env python3
"""Disassemble one region of `rmcdump` output, annotated with its x86 instructions.

    cargo run --release -p rosemary --example rmcdump -- <file.rmc> <va>... > dump.txt
    tools/rosetta-aot/rmc-annotate.py dump.txt <region index> <x86 mach-o>

Needs LLVM's `llvm-mc` and `llvm-objdump` (Homebrew's `llvm`, or `$LLVM_BIN`).
"""
import os
import re
import shutil
import subprocess
import sys
import tempfile


def llvm(tool):
    for d in (os.environ.get("LLVM_BIN"), "/opt/homebrew/opt/llvm/bin", "/usr/local/opt/llvm/bin"):
        if d and os.path.exists(os.path.join(d, tool)):
            return os.path.join(d, tool)
    found = shutil.which(tool)
    if not found:
        sys.exit(f"{tool} not found; set LLVM_BIN")
    return found


def parse(dump):
    regions, current = {}, None
    for line in open(dump):
        if line.startswith("REGION"):
            index = line.split()[1]
            # A region holding several of the asked-for addresses is printed once per address.
            current = None if index in regions else regions.setdefault(index, {"head": line.strip(), "map": []})
        elif current and line.startswith("MAP"):
            _, start, end, va = line.split()
            current["map"].append((int(start), int(end), int(va, 16)))
        elif current and line.startswith("CODE"):
            current["code"] = bytes.fromhex(line.split()[1])
    return regions


def listing(lines):
    out = {}
    for line in lines.splitlines():
        m = re.match(r"\s*([0-9a-f]+):\s+(.*)", line)
        if m:
            out[int(m.group(1), 16)] = m.group(2).split("##")[0].strip()
    return out


def main():
    dump, index, x86 = sys.argv[1:4]
    region = parse(dump)[index]
    code = region["code"]
    with tempfile.TemporaryDirectory() as d:
        source, obj = os.path.join(d, "a.s"), os.path.join(d, "a.o")
        with open(source, "w") as f:
            for i in range(0, len(code), 4):
                f.write(f".inst 0x{int.from_bytes(code[i:i + 4], 'little'):08x}\n")
        subprocess.run([llvm("llvm-mc"), "-triple=aarch64-apple-macos", "-mattr=+all", "-filetype=obj", source, "-o", obj], check=True)
        host = listing(subprocess.run([llvm("llvm-objdump"), "-d", "--no-show-raw-insn", "--mattr=+all", obj], capture_output=True, text=True).stdout)
    vas = [va for _, _, va in region["map"]]
    guest = listing(subprocess.run(
        [llvm("llvm-objdump"), "-d", "--no-show-raw-insn", f"--start-address={min(vas):#x}", f"--stop-address={max(vas) + 16:#x}", x86],
        capture_output=True, text=True).stdout)

    owner = {}
    for start, end, va in region["map"]:
        for offset in range(start - start % 4, end, 4):
            owner.setdefault(offset, va)
    print("; " + region["head"])
    last = None
    for offset in sorted(host):
        va = owner.get(offset)
        if va != last:
            print(f"  ; {va:#x}  {guest.get(va, '')}" if va else "  ; (no guest instruction)")
            last = va
        print(f"    {offset:5x}  {host[offset]}")


if __name__ == "__main__":
    main()
