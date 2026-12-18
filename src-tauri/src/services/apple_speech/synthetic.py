#!/usr/bin/python3 -I
"""EASP fixture. Only synthetic requests, states and process IDs enter the test directory."""
import os
import struct
import sys
import time
from pathlib import Path

root = Path(__file__).parent
mode = (root / "mode").read_text()
assert len(sys.argv) == 1
assert os.path.samefile("/dev/null", "/dev/fd/2")
assert not any(k.startswith("ECHO_") for k in os.environ)


def record(name):
    with (root / "trace").open("a") as trace:
        print(name, os.getpid(), file=trace)


def wait():
    end = time.monotonic() + 8
    while not (root / "continue").exists():
        assert time.monotonic() < end
        time.sleep(0.005)


def read():
    prefix, code, size = struct.unpack("<6sHI", sys.stdin.buffer.read(12))
    assert prefix == b"EASP\x01\0"
    payload = sys.stdin.buffer.read(size)
    assert (code, payload) in [(4, b""), (5, b"en-GB"), (6, b"en-GB"), (7, b"")]
    record(str(code))
    return code


def reply(code, data, extra=b"", version=1, length=None):
    header = struct.pack("<4sHHI", b"EASP", version, code, len(data) if length is None else length)
    sys.stdout.buffer.write(header + data + extra)
    sys.stdout.buffer.flush()
    if mode == "hang-exit":
        time.sleep(20)
    sys.exit(int(code >= 0x8100 or mode == "bad-exit"))


if mode == "blocked":
    record("blocked")
    time.sleep(20)

if mode == "contended" and (root / "continue").exists() and not (root / "state").exists():
    record("waiting")

op = read()
if op == 4:
    if mode == "pause-read":
        wait()
    if mode == "unavailable":
        reply(0x8104, b"")
    state = (root / "state").read_bytes() if (root / "state").exists() else b"supported"
    data = b"en-GB\t" + state + b"\nen-US\tinstalled\nes-ES\tdownloading\nfr-FR\tunsupported\n"
    if mode == "duplicate":
        data += b"fr-FR\tunsupported\n"
    if mode == "unordered":
        data += b"de-DE\tinstalled\n"
    if mode == "invalid":
        data = b"en_US\tinstalled\n"
    if mode == "unknown-state":
        data = b"en-US\tready\n"
    if mode == "partial":
        data = data[:-1]
    if mode == "oversize":
        reply(0x8005, b"", length=65537)
    if mode == "truncated":
        reply(0x8005, data[:1], length=len(data))
    reply(0x8006 if mode == "wrong-op" else 0x8005, data,
          b"x" if mode == "extra" else b"", 2 if mode == "version" else 1)
if op == 5:
    if mode in ("pause-status", "contended"):
        wait()
    if mode == "changed":
        (root / "state").write_bytes(b"downloading")
        reply(0x8006, b"downloading")
    reply(0x8006, b"supported")

assert op == 6
if mode in ("cancel", "completion", "ignore"):
    assert read() == 7
    if mode == "ignore":
        time.sleep(20)
    if mode == "cancel":
        (root / "state").write_bytes(b"installed")
        reply(0x8107, b"installed")
if mode == "full":
    reply(0x8108, b"supported")
if mode == "failure":
    (root / "state").write_bytes(b"downloading")
    reply(0x8106, b"downloading")
if mode != "evicted":
    (root / "state").write_bytes(b"installed")
if mode == "lost":
    sys.exit(1)
reply(0x8007, b"installed")
