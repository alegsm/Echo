#!/usr/bin/python3 -I
"""A synthetic EASP process. Trace only operation numbers and fixture PIDs."""
import os
import struct
import sys
import time
from pathlib import Path

root = Path(__file__).parent
mode = (root / "mode").read_text()
assert len(sys.argv) == 1
opened = False
runs = 0


def reply(code, data=b""):
    sys.stdout.buffer.write(struct.pack("<4sHHI", b"EASP", 1, code, len(data)) + data)
    sys.stdout.buffer.flush()


while True:
    magic, op, size = struct.unpack("<6sHI", sys.stdin.buffer.read(12))
    assert magic == b"EASP\x01\0"
    data = sys.stdin.buffer.read(size)
    assert len(data) == size
    with (root / "trace").open("a") as trace:
        print(op, os.getpid(), file=trace)
    if mode == f"hang-{op}":
        time.sleep(30)
    if op == 4:
        reply(0x8005, b"en-US\tinstalled\n")
        break
    if op == 5:
        ready = data in (b"en-US", b"en-GB") and mode != "unavailable"
        reply(0x8006, b"installed" if ready else b"supported")
        break
    if op == 1:
        assert data == b"en-US" and not opened
        if mode == "unavailable":
            reply(0x8101, b"supported")
            sys.exit(1)
        opened = True
        reply(0x8001)
    elif op == 2:
        assert opened and 2 <= size <= 1952000 and size % 2 == 0
        runs += 1
        if mode == "malformed":
            reply(0x8002, b"invalid\0")
        elif mode == "silent" or not any(data):
            reply(0x8003)
        else:
            reply(0x8002, f"sample segment {runs}".encode())
    else:
        assert opened and op == 3 and size == 0
        reply(0x8004)
        if mode == "trailing":
            reply(0x8004)
        sys.exit(int(mode == "bad-exit"))
