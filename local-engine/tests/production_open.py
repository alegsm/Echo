"""Exercise the production Darwin OPEN boundary with synthetic files only."""

import os
import subprocess
import sys
import tempfile

from smoke import OPEN, OPEN_FAILED, PROTOCOL_ERROR, check, frame, header


def refuse(name, *fds):
    result = subprocess.run(
        [sys.argv[1]], input=frame(OPEN, os.fsencode(name)), capture_output=True,
        pass_fds=fds, timeout=3, env={},
    )
    check(result.returncode == 1 and result.stdout == frame(OPEN_FAILED) and not result.stderr)


def descriptor(fd):
    return f"/dev/fd/{fd}"


def main():
    legacy = subprocess.run(
        [sys.argv[1]], input=header(OPEN, 1, version=1) + b"x", capture_output=True,
        timeout=3, env={},
    )
    check(legacy.returncode == 1 and legacy.stdout == frame(PROTOCOL_ERROR) and not legacy.stderr)
    with tempfile.TemporaryDirectory() as directory:
        # An attempted path open would block waiting for a FIFO writer.
        fifo = os.path.join(directory, "fifo")
        os.mkfifo(fifo)
        refuse(fifo)
        for name in (descriptor(0), descriptor(1), descriptor(2), descriptor(999999)):
            refuse(name)

        with tempfile.NamedTemporaryFile(dir=directory) as file:
            file.truncate(1024 * 1024)
            writable = file.fileno()
            refuse(descriptor(writable), writable)
            check(file.tell() == 0)

            with open(file.name, "rb", buffering=0) as reader:
                fd = reader.fileno()
                for name in (f"/dev/fd/0{fd}", f"/dev/fd/+{fd}", f"/dev/fd/ {fd}",
                             descriptor(fd) + "x", descriptor(2**32 + fd)):
                    refuse(name, fd)
                    check(reader.tell() == 0)
                # Only the valid descriptor reaches gguf. Its shared offset
                # must move away from EOF, despite the corrupt header.
                end = reader.seek(0, os.SEEK_END)
                refuse(descriptor(fd), fd)
                check(0 < reader.tell() < end)

        read_fd, write_fd = os.pipe()
        try:
            # A read on this nonregular descriptor would block.
            refuse(descriptor(read_fd), read_fd)
        finally:
            os.close(read_fd)
            os.close(write_fd)


if __name__ == "__main__":
    main()
