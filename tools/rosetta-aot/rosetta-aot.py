#!/usr/bin/env python3
"""Pair x86-64 instructions with Rosetta 2's AOT translation of them.

usage: rosetta-aot.py <file.aot> <x86 mach-o> <x86 start va> [<x86 end va>]
       rosetta-aot.py <file.aot> <x86 mach-o> --check

See README.md for getting the .aot file. Needs LLVM's llvm-objdump (Homebrew's
`llvm`, or $LLVM_BIN).

Format (macOS 27.2, worked out from small test binaries; see README.md):
  load command 0xcacaca01: path_off, path_len, frags_off, nfrags, x86_text_va_low32, 0
    (offsets relative to __LINKEDIT's file offset)
  fragment (8 x u32): arm_off, arm_size, x86_off, x86_size,
                      branch_off, branch_size, imap_off, imap_size
    arm_off is relative to the AOT's first __text (VA 0x1000); x86_off is
    relative to the x86 image's __text.
  instruction map: header u32[12] = {0x10204, 0,0,0, size, nchunks, chunks_off,
    stream_off, 0,0,0, per_chunk}; chunk = {x86_off, arm_off, stream_byte_off,
    count}. Each instruction is Rice(k=1) ARM instruction count, then Rice(k=2)
    x86 length, LSB-first bits (unary quotient in ones, terminated by a zero).
    A (0, 0) pair is an escape: 31 raw bits of ARM count / 2, then a signed
    32-bit x86 delta (jumps over data, or back to overlapping decodes).
    Known gaps: entries with no ARM instructions and a nonzero length, seen
    near switch dispatch and long-range branch islands, are not understood,
    and a chunk holding one decodes wrongly from there on. --check counts the
    chunks that decode cleanly; check a lookup against the disassembly.
"""
import os
import shutil
import struct
import subprocess
import sys

LC_SEGMENT_64 = 0x19
LC_AOT_METADATA = 0xCACACA01


def llvm_objdump():
    for d in (os.environ.get("LLVM_BIN"), "/opt/homebrew/opt/llvm/bin", "/usr/local/opt/llvm/bin"):
        if d and os.path.exists(os.path.join(d, "llvm-objdump")):
            return os.path.join(d, "llvm-objdump")
    return shutil.which("llvm-objdump") or sys.exit("llvm-objdump not found; set LLVM_BIN")


def load_commands(data):
    ncmds = struct.unpack_from("<I", data, 16)[0]
    off = 32
    for _ in range(ncmds):
        cmd, size = struct.unpack_from("<II", data, off)
        yield cmd, off
        off += size


def segments(data):
    out = {}
    for cmd, off in load_commands(data):
        if cmd == LC_SEGMENT_64:
            name = data[off + 8 : off + 24].rstrip(b"\0").decode()
            vmaddr, vmsize, fileoff, filesize = struct.unpack_from("<4Q", data, off + 24)
            out.setdefault(name, []).append((vmaddr, vmsize, fileoff, filesize))
            if name == "__TEXT":
                nsects = struct.unpack_from("<I", data, off + 64)[0]
                for i in range(nsects):
                    s = off + 72 + 80 * i
                    sect = data[s : s + 16].rstrip(b"\0").decode()
                    addr, size = struct.unpack_from("<2Q", data, s + 32)
                    out.setdefault("sect:" + sect, []).append((addr, size))
    return out


class Bits:
    def __init__(self, data, pos):
        self.data, self.bit = data, pos * 8

    def one(self):
        b = (self.data[self.bit >> 3] >> (self.bit & 7)) & 1
        self.bit += 1
        return b

    def raw(self, n):
        v = 0
        for i in range(n):
            v |= self.one() << i
        return v

    def rice(self, k):
        q = 0
        while self.one():
            q += 1
        r = 0
        for i in range(k):
            r |= self.one() << i
        return (q << k) | r


class Aot:
    def __init__(self, path, x86_path):
        self.data = open(path, "rb").read()
        self.path = path
        segs = segments(self.data)
        self.linkedit = segs["__LINKEDIT"][0][2]
        for cmd, off in load_commands(self.data):
            if cmd == LC_AOT_METADATA:
                _, _, frags_off, nfrags, _, _ = struct.unpack_from("<6I", self.data, off + 8)
        self.frags = [
            struct.unpack_from("<8I", self.data, self.linkedit + frags_off + 32 * i)
            for i in range(nfrags)
        ]
        x86 = open(x86_path, "rb").read()
        self.x86_text = segments(x86)["sect:__text"][0][0]
        self.arm_text = segs["sect:__text"][0][0]

    def chunks(self, frag):
        im = self.linkedit + frag[6]
        hdr = struct.unpack_from("<12I", self.data, im)
        assert hdr[0] == 0x10204, hex(hdr[0])
        n, tab, stream = hdr[5], im + hdr[6], im + hdr[7]
        for i in range(n):
            x, a, b, c = struct.unpack_from("<4I", self.data, tab + 16 * i)
            yield x, a, stream + b, c

    def walk(self, frag, chunk):
        """Yield (x86 va, x86 len, arm va, arm count) for one chunk."""
        x, a, pos, count = chunk
        bits = Bits(self.data, pos)
        xva = self.x86_text + frag[2] + x
        ava = self.arm_text + frag[0] + a
        for _ in range(count):
            arm = bits.rice(1)
            xlen = bits.rice(2)
            if arm == 0 and xlen == 0:
                # Escape: ARM pairs in 31 bits, then a signed 32-bit x86 step, so
                # an entry can jump over data or back into an overlapping decode.
                arm = 2 * bits.raw(31)
                xlen = bits.raw(32)
                if xlen >> 31:
                    xlen -= 1 << 32
            yield xva, xlen, ava, arm
            xva += xlen
            ava += 4 * arm

    def lookup(self, start, end):
        rows = []
        for frag in self.frags:
            lo = self.x86_text + frag[2]
            if not (lo <= start < lo + frag[3]):
                continue
            prev = None
            for chunk in self.chunks(frag):
                if self.x86_text + frag[2] + chunk[0] > start:
                    break
                prev = chunk
            chunks = list(self.chunks(frag))
            i = chunks.index(prev)
            for chunk in chunks[i:]:
                for row in self.walk(frag, chunk):
                    if row[0] >= end:
                        return rows
                    if row[0] + row[1] > start:
                        rows.append(row)
        return rows

    def check(self):
        """Count chunks whose decode stays sane and ends just before the next chunk's code."""
        for frag in self.frags:
            chunks = list(self.chunks(frag))
            good = 0
            for here, after in zip(chunks, chunks[1:]):
                rows = list(self.walk(frag, here))
                arm_end = rows[-1][2] + 4 * rows[-1][3]
                arm_next = self.arm_text + frag[0] + after[1]
                sane = all(abs(r[1]) < 1 << 20 and r[3] < 1 << 12 for r in rows)
                good += sane and arm_next - 0x100 <= arm_end <= arm_next
            print(f"fragment at x86 +{frag[2]:#x}: {good}/{len(chunks) - 1} chunks decode cleanly")


def objdump(path, start, end, triple=None):
    cmd = [llvm_objdump(), "-d", "--no-show-raw-insn", f"--start-address={start:#x}", f"--stop-address={end:#x}"]
    if triple:
        cmd.append(f"--triple={triple}")
    out = subprocess.run(cmd + [path], capture_output=True, text=True).stdout
    lines = {}
    for line in out.splitlines():
        head, _, rest = line.partition(":")
        try:
            lines[int(head.strip(), 16)] = rest.strip()
        except ValueError:
            pass
    return lines


def main():
    aot_path, x86_path = sys.argv[1], sys.argv[2]
    aot = Aot(aot_path, x86_path)
    if sys.argv[3] == "--check":
        aot.check()
        return
    start = int(sys.argv[3], 16)
    end = int(sys.argv[4], 16) if len(sys.argv) > 4 else start + 1
    rows = aot.lookup(start, end)
    if not rows:
        sys.exit("no mapping")
    x86 = objdump(x86_path, rows[0][0], rows[-1][0] + rows[-1][1])
    arm = objdump(aot_path, rows[0][2], rows[-1][2] + 4 * rows[-1][3])
    total = 0
    for xva, xlen, ava, n in rows:
        total += n
        print(f"{xva:#x}  {x86.get(xva, '?'):50}  [{n}]")
        for i in range(n):
            a = ava + 4 * i
            print(f"        {a:#9x}  {arm.get(a, '?')}")
    print(f"; {len(rows)} x86 instruction(s) -> {total} arm instruction(s)")


if __name__ == "__main__":
    main()
