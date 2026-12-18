# EIPC v2

One process serves consecutive recordings on private stdin and stdout pipes. The
host sends OPEN once, waits for READY, then sends one RUN at a time.
Wait for the complete reply before sending another frame. The sidecar
flushes every reply. There are no request IDs, delimiters or retries.

## Wire format

Every frame starts with 12 bytes. Integers are unsigned little-endian.
The payload follows immediately. The byte count excludes the header.

| Offset | Bytes | Value |
| --- | --- | --- |
| 0 | 4 | ASCII `EIPC` |
| 4 | 2 | Version 2 |
| 6 | 2 | Opcode |
| 8 | 4 | Payload byte count |

| Opcode | Name | Payload |
| --- | --- | --- |
| 0x0001 | OPEN | Inherited descriptor name `/dev/fd/N`, 1 to 32,768 NUL-free UTF-8 bytes |
| 0x0002 | RUN | 2 to 1,952,000 bytes of mono 16 kHz PCM16LE, even length |
| 0x0003 | FINISH | Empty |
| 0x8001 | READY | Empty |
| 0x8002 | TEXT | 1 to 65,536 UTF-8 bytes |
| 0x8003 | SILENCE | Empty |
| 0x8004 | RESET | Empty |
| 0x8101 | OPEN_FAILED | Empty |
| 0x8102 | PROTOCOL_ERROR | Empty |
| 0x8103 | RUN_FAILED | Empty |

[protocol.cpp](src/protocol.cpp) converts each signed sample to a float
by dividing by 32768. The 61-second cap leaves rounding room around
Echo's 60-second fallback threshold. Final pieces, adjacent-piece repairs
and short whole recordings use identical RUN frames. Send raw samples
without a container header.

Successful empty recognition or a result containing only ASCII space,
tab, LF, VT, FF or CR yields SILENCE. For other successful results TEXT
preserves every UTF-8 byte, including surrounding whitespace. Strings
on the wire have no trailing NUL.

Send FINISH after the last RUN of every recording, including recordings
with no audible pieces. The first RUN borrows the loaded model for a new
session. FINISH destroys the session and its results before replying RESET.
The host must receive RESET before committing a transcript or reusing
the process. A reset failure yields RUN_FAILED. Never reuse a process
after an unexpected reply, deadline or identity change.

## Termination

Clean EOF at a frame boundary, including before OPEN, exits zero without
a reply. An invalid header, length or order, or EOF inside a frame,
yields PROTOCOL_ERROR. The receiver never tries to resynchronize.

An invalid descriptor, initialization or load failure, or architecture other
than `parakeet` yields OPEN_FAILED. Inference failure, a null result,
invalid UTF-8 or oversized text yields RUN_FAILED. Allocation failure
maps to the failing operation. All three errors are terminal and exit
nonzero. Pipe errors also exit nonzero and may leave no complete reply.
Discard any partial frame and reap the process. A POSIX watchdog exits
on parent death independently of pipe EOF and blocked inference.

## Host responsibilities

The native host verifies the selected Parakeet v3 file (Q4_K_M or Q8_0), its length, identity
and SHA-256 from the [catalog](../src-tauri/src/services/local_models/catalog.rs)
on a read-only file descriptor. Pass that descriptor to the child along
with private pipes. Keep it leased through child exit. The helper accepts
only a regular file named by `/dev/fd/N`, where N is canonical decimal
and at least 3. Never retry OPEN with a filesystem path. The helper checks
the architecture. The host owns verification of the model and quantization.
Reuse a worker only for its original model ID after RESET and identity checks.
Collect the old worker before loading the other quantization. The EIPC v2
frames remain the same for both files.

The host measures monotonic elapsed milliseconds from OPEN through READY
and each RUN through its complete reply. It must enforce deadlines,
terminate stalled children and reap them. The protocol carries no timing,
diagnostic or model metadata. [main.cpp](src/main.cpp) reserves the reply
pipe and suppresses native stdout and stderr.
