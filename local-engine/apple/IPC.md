# Apple Speech private pipes (EASP v1)

The native host starts one trusted sibling `echo-apple-speech` per catalog,
status query, confirmed install or recognition attempt. Pass no arguments.
Use private stdin and stdout pipes. Keep stdin open until the terminal reply.
Never log requests, replies, audio, transcripts or framework diagnostics.

## Build and synthetic proof

Run `scripts/build-local-macos.sh --apple-speech --helper-only` from the
repository root on Apple silicon with macOS 26+, a Swift 6 compiler, the
macOS 26+ SDK and Python 3.8+. This needs no Q4 checkout. It runs
[pipe tests](tests/pipes.py) against a separate [synthetic backend](tests/Synthetic.swift)
and stages the [production executable](Speech.swift) at
`src-tauri/target/local-engine/echo-apple-speech-aarch64-apple-darwin`.
[build.sh](build.sh) selects the backend by source file. The production
binary has no fixture option. The tests use real AVFAudio buffers and
conversion. They never run the production helper or query Speech.

With the [Q4 prerequisites](../../docs/development.md#optional-local-engine-test-bundle),
`scripts/build-local-macos.sh --apple-speech` opts into a bundle with both
helpers under `src-tauri/target/local-engine/cargo-apple`. Echo still targets
13.3. Only launch the Apple helper on arm64 macOS 26 or later. Without
`--apple-speech`, the script keeps its Q4-only behavior.

## Frames

[Pipes.swift](Pipes.swift) reads a 12-byte header followed by exactly the
declared bytes. The header consists of ASCII `EASP`, u16 version 1,
u16 opcode and u32 payload byte count, all integers little-endian. Reject
invalid lengths before allocating. There is no padding, terminator or ID.
Wait for each complete reply before sending more, except for CANCEL.

A tag is 1 to 128 ASCII letters, digits or hyphens. Compare it byte for
byte with the BCP 47 identifiers from supported locales. Never normalize,
guess regions or substitute another locale. A state is exactly one ASCII
word from `installed`, `supported`, `downloading`, `unsupported`. An optional
state is empty when the exact module can no longer be checked.

| Opcode | Request | Payload | Expected success |
| --- | --- | --- | --- |
| 0x0004 | CATALOG | Empty | LOCALES |
| 0x0005 | STATUS | Tag | STATE |
| 0x0006 | CONFIRMED_INSTALL | Tag | INSTALLED |
| 0x0007 | CANCEL | Empty | CANCELLED if accepted during install |
| 0x0001 | OPEN | Tag | READY |
| 0x0002 | RUN | 2 to 1,952,000 even bytes of mono 16 kHz PCM16LE | TEXT or SILENCE |
| 0x0003 | FINISH | Empty | FINISHED |

| Opcode | Reply | Payload |
| --- | --- | --- |
| 0x8005 | LOCALES | Zero or more `tag TAB state LF` rows in ascending tag order, at most 65,536 bytes |
| 0x8006 | STATE | State |
| 0x8007 | INSTALLED | `installed` |
| 0x8001 | READY | Empty |
| 0x8002 | TEXT | 1 to 65,536 NUL-free UTF-8 bytes |
| 0x8003 | SILENCE | Empty |
| 0x8004 | FINISHED | Empty |
| 0x8101 | NOT_READY | State |
| 0x8102 | INVALID | Empty, malformed frame, order or premature EOF |
| 0x8103 | FAILED | Empty, audio, analysis or result error |
| 0x8104 | UNAVAILABLE | Empty, Speech unavailable or ambiguous catalog |
| 0x8105 | UNKNOWN | Empty, unknown tag or selection mismatch |
| 0x8106 | INSTALL_FAILED | Optional state |
| 0x8107 | CANCELLED | Optional state |
| 0x8108 | FULL | Optional state, no free reservation |

## Lifecycle

- CATALOG and STATUS are passive. [Assets.swift](Assets.swift) maps unique
  labels back to their original locales. A module selecting a different
  locale appears as unsupported in the catalog. Only an exact selection
  with module status `installed` is ready. Ignore `installedLocales`.
- Send CONFIRMED_INSTALL only after explicit approval for the exact tag.
  Only a supported module may acquire a reservation or request assets.
  An existing reservation needs no new slot. An installed module needs
  no action. Never release reservations or remove assets.
- Send CANCEL at most once on the same install pipe. The helper cancels
  the task and any download progress. It probes the module again before
  replying. Completion can win the race. Even CANCELLED may report
  `installed`. Re-probe after every outcome, including lost replies.
  No install outcome selects a destination.
- After READY, send zero or more serialized RUNs, then FINISH. Each RUN
  checks readiness again and creates a fresh analyzer. [Audio.swift](Audio.swift)
  uses compatible samples directly or drains a converter. It concatenates
  final results in order, preserving whitespace. Empty or ASCII whitespace
  alone (9 through 13 or 32) yields SILENCE after successful completion.
  A failed stream invalidates all pieces.
- Only READY, TEXT and SILENCE are nonterminal. All other replies terminate
  the process without waiting for EOF. Expect exit 0 for terminal successes
  and 1 for errors including cancellation. Never reuse a process. Require
  FINISHED, stdout EOF and exit 0 before committing recognition. Discard
  partial frames, unexpected replies and trailing data.
- The host enforces deadlines, kills stalled or cancelled recognition
  attempts and reaps every child. A broken pipe or parent death may leave
  no reply. A dedicated thread checks parent loss even during blocked work.
