"""Synthetic EASP pipe tests. Keep payloads and diagnostic streams out of test output."""

import contextlib
import os
import select
import struct
import subprocess
import sys
import unittest

OPEN, RUN, FINISH, CATALOG, STATUS, INSTALL, CANCEL = range(1, 8)
READY, TEXT, SILENCE, FINISHED, LOCALES, STATE, INSTALLED = range(0x8001, 0x8008)
NOT_READY, INVALID, FAILED, UNAVAILABLE, UNKNOWN, INSTALL_FAILED, CANCELLED, FULL = range(
    0x8101, 0x8109
)
EXE = "src-tauri/target/local-engine/apple-tests/synthetic"
PIPE = subprocess.PIPE


def header(op, size=0, magic=b"EASP", version=1):
    return struct.pack("<4sHHI", magic, version, op, size)


def frame(op, payload=b""):
    return header(op, len(payload)) + payload


def sample(value):
    return frame(RUN, struct.pack("<h", value))


def check(condition):
    if not condition:
        raise AssertionError


def receive(pipe, count):
    data = bytearray()
    while len(data) < count:
        check(select.select([pipe], [], [], 5)[0])
        chunk = os.read(pipe.fileno(), count - len(data))
        check(chunk)
        data += chunk
    return bytes(data)


def send(child, request):
    child.stdin.write(request)
    child.stdin.flush()


def expect(child, op, payload=b""):
    expected = frame(op, payload)
    check(receive(child.stdout, len(expected)) == expected)


@contextlib.contextmanager
def helper(mode="", orphan=False):
    read, write = os.pipe()
    argv = [EXE]
    if orphan:
        argv = [sys.executable, "-c",
                "import subprocess, sys; sys.exit(subprocess.call(sys.argv[1:], close_fds=False))",
                EXE]
    child = subprocess.Popen(argv, stdin=PIPE, stdout=PIPE, stderr=PIPE, pass_fds=(write,),
                             env={"FIXTURE": mode, "TRACE": str(write)})
    os.close(write)
    with os.fdopen(read, "rb") as trace, child:
        try:
            yield child, trace
        finally:
            if child.poll() is None:
                child.kill()


def terminal(child, trace, op, payload=b"", events=b""):
    expect(child, op, payload)
    check(child.wait(timeout=5) == int(op >= 0x8100))
    check(child.stdout.read() == child.stderr.read() == b"")
    check(trace.read() == events)


class Pipes(unittest.TestCase):
    def single(self, request, reply, payload=b"", *, mode="", events=b"", truncate=False):
        with helper(mode) as (child, trace):
            send(child, request)
            if truncate:
                child.stdin.close()
            terminal(child, trace, reply, payload, events)

    def test_passive(self):
        self.single(frame(CATALOG), LOCALES,
                    b"en-GB\tsupported\nen-US\tinstalled\nes-ES\tdownloading\nfr-FR\tunsupported\n")
        self.single(frame(STATUS, b"en-US"), STATE, b"installed")
        # Both English labels may appear in installedLocales. Only module status counts.
        self.single(frame(STATUS, b"en-GB"), STATE, b"supported")
        self.single(frame(OPEN, b"en-GB"), NOT_READY, b"supported")
        self.single(frame(OPEN, b"es-ES"), NOT_READY, b"downloading")
        self.single(frame(CATALOG), UNAVAILABLE, mode="unavailable")
        self.single(frame(CATALOG), UNAVAILABLE, mode="duplicate")
        for op in (OPEN, STATUS, INSTALL):
            for tag in (b"es-EC", b"EN-US", b"en"):
                self.single(frame(op, tag), UNKNOWN)
            self.single(frame(op, b"en-GB"), UNKNOWN, mode="wrong-selection")

    def test_install(self):
        request = frame(INSTALL, b"en-GB")
        self.single(request, INSTALLED, b"installed", events=b"RID")
        self.single(request, INSTALLED, b"installed", mode="reserved", events=b"ID")
        self.single(request, FULL, b"supported", mode="full")
        self.single(request, INSTALL_FAILED, b"supported", mode="reserve-failed", events=b"R")
        self.single(request, INSTALL_FAILED, b"supported", mode="no-request", events=b"RI")
        self.single(request, INSTALL_FAILED, b"downloading", mode="failed", events=b"RID")
        self.single(request, INSTALL_FAILED, b"supported", mode="unchanged", events=b"RID")
        self.single(frame(INSTALL, b"en-US"), INSTALLED, b"installed")
        self.single(frame(INSTALL, b"fr-FR"), INSTALL_FAILED, b"unsupported")
        self.single(frame(INSTALL, b"es-ES"), INSTALL_FAILED, b"downloading")

    def test_cancel(self):
        for mode, status in (("blocked", b"downloading"), ("late", b"installed")):
            with helper(mode) as (child, trace):
                send(child, frame(INSTALL, b"en-GB"))
                check(receive(trace, 3) == b"RID")
                send(child, frame(CANCEL))
                terminal(child, trace, CANCELLED, status, b"C")
        for invalid in (header(CANCEL, 1), header(INSTALL, 5), b""):
            with helper("blocked") as (child, trace):
                send(child, frame(INSTALL, b"en-GB"))
                check(receive(trace, 3) == b"RID")
                if invalid:
                    send(child, invalid)
                else:
                    child.stdin.close()
                terminal(child, trace, INVALID, events=b"C")
        with helper("reserving") as (child, trace):
            send(child, frame(INSTALL, b"en-GB"))
            check(receive(trace, 1) == b"R")
            send(child, frame(CANCEL))
            terminal(child, trace, CANCELLED, b"supported")

    def test_recognition(self):
        with helper() as (child, trace):
            for byte in frame(OPEN, b"en-US"):
                send(child, bytes([byte]))
            expect(child, READY)
            for value, reply, text in ((0, SILENCE, b""), (1, SILENCE, b""),
                                      (2, TEXT, " one 二 ".encode()), (3, TEXT, b"x" * 65536),
                                      (0, SILENCE, b""), (2, TEXT, " one 二 ".encode())):
                send(child, sample(value))
                expect(child, reply, text)
            send(child, frame(RUN, struct.pack("<hh", -32768, 32767) * 488000))
            expect(child, TEXT, b"976000")
            send(child, frame(FINISH))
            terminal(child, trace, FINISHED)
        with helper("convert") as (child, trace):
            send(child, frame(OPEN, b"en-US"))
            expect(child, READY)
            send(child, frame(RUN, struct.pack("<h", 16384) * 16000))
            expect(child, TEXT, b"48000")
            send(child, frame(FINISH))
            terminal(child, trace, FINISHED)

    def test_malformed(self):
        for bad in (header(OPEN, 1, version=2), header(OPEN, 1, magic=b"EIPC"),
                    header(OPEN), header(STATUS, 129), header(CATALOG, 1),
                    header(CANCEL), header(FINISH), header(RUN, 2), header(0xffff),
                    frame(INSTALL, b"en_US"), frame(STATUS, b"en\0US"), frame(OPEN, b"\xff")):
            self.single(bad, INVALID)
        for partial in (b"", b"E", header(INSTALL, 5) + b"en"):
            self.single(partial, INVALID, truncate=True)

    def test_terminal(self):
        failures = (sample(4), sample(5), sample(6), sample(7))
        for bad in (header(RUN), header(RUN, 3), header(RUN, 1952002), header(RUN, 0xffffffff),
                    header(OPEN, 5), header(INSTALL, 5), header(FINISH, 1), header(CATALOG),
                    header(CANCEL), b"", header(RUN, 2) + b"x", *failures):
            with helper() as (child, trace):
                send(child, frame(OPEN, b"en-US"))
                expect(child, READY)
                send(child, bad)
                if bad in (b"", header(RUN, 2) + b"x"):
                    child.stdin.close()
                terminal(child, trace, FAILED if bad in failures else INVALID)
        with helper("evicted") as (child, trace):
            send(child, frame(OPEN, b"en-US"))
            expect(child, READY)
            send(child, sample(2))
            terminal(child, trace, NOT_READY, b"supported")

    def test_parent_death(self):
        for mode in ("catalog", "blocked", "recognize", "idle"):
            with helper(mode, orphan=True) as (child, trace):
                if mode == "catalog":
                    send(child, frame(CATALOG))
                    check(receive(trace, 1) == b"B")
                elif mode == "blocked":
                    send(child, frame(INSTALL, b"en-GB"))
                    check(receive(trace, 3) == b"RID")
                else:
                    send(child, frame(OPEN, b"en-US"))
                    expect(child, READY)
                    if mode == "recognize":
                        send(child, sample(2))
                        check(receive(trace, 1) == b"B")
                child.kill()
                child.wait(timeout=3)
                check(select.select([child.stdout], [], [], 3)[0])
                check(os.read(child.stdout.fileno(), 1) == b"")


if __name__ == "__main__":
    unittest.main(verbosity=2)
