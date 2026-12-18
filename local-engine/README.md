# Echo local engine

This C++17 helper loads one Parakeet model and creates a fresh session per recording over [EIPC v2](IPC.md).
The [Mac build](../docs/development.md#optional-local-engine-test-bundle)
packages the production executable with the [transcribe.cpp license](LICENSE.transcribe-cpp)
and [third-party notices](THIRD-PARTY-LICENSES.md). It includes no weights.

## Protocol tests

Run from the Echo root with CMake 3.21 or newer, a C++17 compiler and
Python 3.8 or newer. This portable target uses synthetic input only.

```sh
cmake -S local-engine -B src-tauri/target/local-engine/fake \
  -DECHO_ENGINE_FAKE_ONLY=ON -DCMAKE_BUILD_TYPE=Release
cmake --build src-tauri/target/local-engine/fake --config Release
ctest --test-dir src-tauri/target/local-engine/fake -C Release --output-on-failure
```

[smoke.py](tests/smoke.py) drives [the fake](tests/fake.cpp) over binary
pipes. It checks framing, sample conversion, text and silence replies,
size limits, recording reset, terminal errors, pipe closure and POSIX parent death during OPEN, RUN and idle. It prints counts only.

## Production on Apple silicon

Set `ECHO_TRANSCRIBE_GIT` as in the Mac build instructions. To build
and test just the helper, run `scripts/build-local-macos.sh --helper-only`.
The executable is `src-tauri/target/local-engine/echo-local-engine-aarch64-apple-darwin`.

[CMake](CMakeLists.txt) exports the native sources from transcribe.cpp
0.6.0 at `fcdf11ce393741db1bf7a84c9d3b6d74c6684866`. Each configure
uses a fresh build subdirectory. Git transport and replacement objects are
disabled. Use a trusted local checkout or bare repository without overrides
in `info/attributes`. Changes to the working tree stay out of the build.
The binary links ggml statically and embeds its Metal kernels.
[Parakeet](src/parakeet.cpp) requests automatic backend selection.

To fit the Mac bundle budget, [metal.py](metal.py) changes the disposable
export to compress each flattened kernel with zlib before assembly. Configure
fails if an expected edit site is missing or ambiguous. The [reader](src/metal_source.h)
uses macOS system zlib to decode one source in memory per compile request.
It caps both the packed and decoded sizes at 512 KiB and rejects incomplete
streams, trailing bytes and size mismatches. [CTest](tests/metal_sources.m)
compares all 37 linked kernels with their original bytes and tests corrupt inputs.

Darwin shares the file offset across duplicates of the inherited descriptor.
The helper checks and rewinds it before calling `transcribe_model_load_file`.
[CMake](CMakeLists.txt) routes the two GGUF metadata reads through
[gguf_darwin.cpp](src/gguf_darwin.cpp) to rewind again before reading
the architecture and the tensor catalog. The host must leave the offset
alone until the helper exits. Recheck all three reads when changing the pin.

The Mac build also runs [the offset regression](tests/gguf_offset.cpp) with
a synthetic GGUF and [production OPEN tests](tests/production_open.py)
with invalid descriptors and corrupt data. For real acceptance, send the
bundled helper a verified descriptor for each variant in separate runs, repeated public speech samples
and silence. Require READY, nonempty TEXT for speech, SILENCE, RESET after each FINISH and clean
exit on EOF. Keep audio, paths and transcript text out of logs.

## Opt-in capture test

On Apple silicon, set `ECHO_TEST_HELPER` to the built helper and `ECHO_TEST_Q4`
and `ECHO_TEST_Q8` to the corresponding local [pinned files](../src-tauri/src/services/local_models/catalog.rs).
Set `ECHO_TEST_PCM` to a public speech fixture with two seven-second frames.
Each frame starts with a little-endian 32-bit byte count followed by 224,000 bytes
of mono 16 kHz PCM16LE. Run the test from the repository root.

```sh
CARGO_NET_OFFLINE=true cargo test --manifest-path src-tauri/Cargo.toml --locked installed_q4_q8_public_capture -- --ignored --nocapture
```

The [capture test](../src-tauri/src/commands/stt/segments_tests/local.rs)
uses temporary storage and simulated capture and paste. It selects Q4_K_M,
Q8_0 and Q4_K_M in order. Each selection exercises a cold start, warm reuse,
short and long recordings, automatic stop and transcript provenance.
It checks stale Stop rejection, final collection and reopened History.
This test measures neither recognition quality nor physical delivery.
