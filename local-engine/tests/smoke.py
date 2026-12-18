"""Exercise EIPC over private pipes. Never include payloads in the report."""

import os
import struct
import subprocess
import sys
import threading

OPEN, RUN, FINISH = 1, 2, 3
RESET = 0x8004
READY, TEXT, SILENCE = 0x8001, 0x8002, 0x8003
OPEN_FAILED, PROTOCOL_ERROR, RUN_FAILED = 0x8101, 0x8102, 0x8103
PIPE = subprocess.PIPE
DEADLINE = 10


def header(opcode, length, magic=b"EIPC", version=2):
    return struct.pack("<4sHHI", magic, version, opcode, length)


def frame(opcode, payload=b""):
    return header(opcode, len(payload)) + payload


def sample(value):
    return frame(RUN, struct.pack("<h", value))


def check(condition):
    if not condition:
        raise AssertionError


def exchange(process, request, expected, *, fragment=False, truncate=False):
    if fragment:
        for byte in request:
            process.stdin.write(bytes([byte]))
            process.stdin.flush()
    else:
        process.stdin.write(request)
        process.stdin.flush()
    if truncate:
        process.stdin.close()
    # A complete reply must be visible before the next request or a clean EOF.
    check(process.stdout.read(len(expected)) == expected)


def exercise(executable, steps, status, *, truncate=False, broken=False, bad_input=False):
    with open(os.devnull, "wb") as sink, subprocess.Popen(
        [executable], stdin=sink if bad_input else PIPE, stdout=PIPE, stderr=PIPE
    ) as process:
        expired = threading.Event()

        def expire():
            expired.set()
            process.kill()

        timer = threading.Timer(DEADLINE, expire)
        timer.start()
        try:
            for request, expected in steps:
                exchange(process, request, expected, fragment=status == 0 and len(request) < 64,
                         truncate=truncate and expected == frame(PROTOCOL_ERROR))
            if broken:
                process.stdout.close()
                process.stdin.write(sample(4) if steps else frame(OPEN, b"model"))
                process.stdin.flush()
            if status == 0:
                process.stdin.close()
            # A terminal error must exit even if the writer stays connected.
            check(process.wait() == status and not expired.is_set())
            if not broken:
                check(process.stdout.read() == b"")
            check(process.stderr.read() == b"")
        finally:
            timer.cancel()
            timer.join()
            if process.poll() is None:
                process.kill()


def cases():
    opened = (frame(OPEN, "mödèl/模型".encode()), frame(READY))
    yield [], 0, {}
    yield [opened], 0, {}
    yield [(frame(OPEN, b"x" * 32768), frame(READY))], 0, {}

    pattern = struct.pack("<8h", -32768, 32767, -1, 0, 0x0A0D, 0x1A, -256, 1)
    steps = [opened, (sample(-32768), frame(TEXT, b"1"))]
    for seconds in (12, 12, 24, 3, 61):
        count = seconds * 16000
        steps.append((frame(RUN, pattern * (count // 8)), frame(TEXT, str(count).encode())))
    steps.extend([
        (sample(2), frame(TEXT, " \té\r\n漢🌍\x1a ".encode())),
        (sample(0), frame(SILENCE)),
        (sample(1), frame(SILENCE)),
        (sample(3), frame(TEXT, "\u00a0".encode())),
        (sample(4), frame(TEXT, b"a" * 65536)),
    ])
    steps.extend([(frame(FINISH), frame(RESET)), (sample(0), frame(SILENCE)),
                  (frame(FINISH), frame(RESET)), (sample(-32768), frame(TEXT, b"1"))])
    yield steps, 0, {}

    for path in (b"init-failure", b"load-failure", b"other-arch", b"a\0b", b"\x80",
                 b"\xc0\x80", b"\xe0\x80\x80", b"\xed\xa0\x80", b"\xf0\x80\x80\x80",
                 b"\xf4\x90\x80\x80", b"\xf5\x80\x80\x80", b"\xe2\x82", b"\xc2x"):
        yield [(frame(OPEN, path), frame(OPEN_FAILED))], 1, {}

    for bad in (header(OPEN, 1, version=1), header(OPEN, 1, magic=b"XIPC"), header(OPEN, 1, version=257),
                header(0x101, 1), header(RUN, 2), header(OPEN, 0), header(OPEN, 32769)):
        yield [(bad, frame(PROTOCOL_ERROR))], 1, {}
    yield [opened, (sample(10), frame(TEXT, b"ok")), (frame(FINISH), frame(RUN_FAILED))], 1, {}
    yield [opened, (frame(FINISH), frame(RESET))], 0, {}
    for bad in (header(FINISH, 2), header(OPEN, 1), header(RUN, 0), header(RUN, 3), header(RUN, 1952002),
                header(RUN, 0xFFFFFFFE), header(TEXT, 2)):
        yield [opened, (bad, frame(PROTOCOL_ERROR))], 1, {}

    for prefix, partial in (([], b"E"), ([], header(OPEN, 2) + b"x"),
                            ([opened], header(RUN, 2)[:-1]), ([opened], header(RUN, 2)),
                            ([opened], sample(0)[:-1])):
        yield prefix + [(partial, frame(PROTOCOL_ERROR))], 1, {"truncate": True}

    for value in (5, 6, 7, 8, 9):
        yield [opened, (sample(3), frame(TEXT, "\u00a0".encode())),
               (sample(value), frame(RUN_FAILED))], 1, {}
    yield [], 1, {"broken": True}
    yield [opened], 1, {"broken": True}
    if os.name == "posix":
        yield [], 1, {"bad_input": True}


def parent_death(executable, stage):
    # Keep stdin connected to distinguish parent loss from a normal EOF.
    import select
    read, write = os.pipe()
    parent = subprocess.Popen([
        sys.executable, "-c",
        "import subprocess, sys; sys.exit(subprocess.call([sys.argv[1]], close_fds=False))",
        executable,
    ], stdin=PIPE, stdout=PIPE, stderr=PIPE, pass_fds=(write,),
        env={**os.environ, "ECHO_TEST_BARRIER": str(write)})
    os.close(write)
    try:
        parent.stdin.write(frame(OPEN, b"block-open" if stage == "open" else b"model"))
        parent.stdin.flush()
        if stage != "open":
            check(select.select([parent.stdout], [], [], 3)[0])
            check(parent.stdout.read(12) == frame(READY))
        if stage == "run":
            parent.stdin.write(sample(11))
            parent.stdin.flush()
        if stage != "idle":
            check(select.select([read], [], [], 3)[0] and os.read(read, 1) == b"!")
        parent.kill()
        parent.wait(timeout=3)
        check(select.select([parent.stdout], [], [], 3)[0] and parent.stdout.read(1) == b"")
    finally:
        os.close(read)
        if parent.poll() is None:
            parent.kill()
        parent.wait()
        parent.stdin.close()
        parent.stdout.close()
        parent.stderr.close()


def main():
    passed = failed = 0
    for steps, status, options in cases():
        try:
            exercise(sys.argv[1], steps, status, **options)
        except (AssertionError, OSError, subprocess.SubprocessError):
            failed += 1
        else:
            passed += 1
    if os.name == "posix":
        for stage in ("open", "run", "idle"):
            parent_death(sys.argv[1], stage)
            passed += 1
    print(f"passed={passed} failed={failed}")
    return int(failed != 0)


if __name__ == "__main__":
    sys.exit(main())
