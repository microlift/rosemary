#!/usr/bin/env python3
"""Rebuild an .aot file from aotdump's start-up dump of a process.

    tools/rosetta-aot/aot-rebuild.py <AOTDUMP_DIR> <out.aot> [<image name>]

Each read-only mapping backed by `<image name>.aot` is written at its file
offset. The writable data mapping is skipped: it is a copy-on-write page the
translated code never reads from the file.
"""
import os
import re
import sys

MAPPING = re.compile(r"([0-9a-f]+) [0-9a-f]+ prot=(\d)/\d .* off=([0-9a-f]+) (\S+\.aot)$")
PROT_WRITE = 2


def main():
    directory, out = sys.argv[1], sys.argv[2]
    name = sys.argv[3] if len(sys.argv) > 3 else None
    with open(out, "wb") as aot:
        for line in open(os.path.join(directory, "map-start.txt")):
            m = MAPPING.match(line)
            if not m or (name and not m.group(4).endswith(f"/{name}.aot")):
                continue
            start, prot, offset = int(m.group(1), 16), int(m.group(2)), int(m.group(3), 16)
            dump = os.path.join(directory, f"start_{start:016x}.bin")
            if prot & PROT_WRITE or not os.path.exists(dump):
                continue
            aot.seek(offset)
            aot.write(open(dump, "rb").read())


if __name__ == "__main__":
    main()
