#!/usr/bin/env python3
"""Write tzdata.bin, the tz database for WebAssembly, where there is no
/usr/share/zoneinfo (platform.rs has the format). The data of the tz database
is in the public domain (https://www.iana.org/time-zones).

A directory of TZif files is what `make install` of the tz database makes;
the PyPI package tzdata has one, too:

  pip download tzdata --no-deps && unzip tzdata-*.whl
  python3 -I tools/gen_tzdata.py tzdata/zoneinfo > crates/rustyelephant-core/src/tzdata.bin
"""
import os
import struct
import sys

root = sys.argv[1]
zones = {}
for d, _, files in os.walk(root):
    for f in files:
        path = os.path.join(d, f)
        name = os.path.relpath(path, root).replace(os.sep, "/")
        data = open(path, "rb").read()
        # right: zones that count leap seconds; posix: the others once more
        if data[:4] == b"TZif" and name.split("/")[0] not in ("right", "posix"):
            zones[name] = data
start = 4 + sum(1 + len(n) + 8 for n in zones)
index, blob, seen = struct.pack("<I", len(zones)), b"", {}
for name in sorted(zones):
    data = zones[name]
    if data not in seen:
        seen[data] = start + len(blob)
        blob += data
    index += bytes([len(name)]) + name.encode() + struct.pack("<II", seen[data], len(data))
assert len(index) == start
sys.stdout.buffer.write(index + blob)
