# Recording sounds

Echo’s original tones are distributed under the repository’s [MIT license](../../../LICENSE). They were synthesized offline for Echo from sine waves with a pitch glide, a fading second harmonic and a quieter fifth. Start rises and stop falls. Neither uses a sample or recording.

Replace [start.wav](start.wav) or [stop.wav](stop.wav) independently. Keep the filename and use audio you have the right to distribute. Export a canonical 44-byte WAV header followed by signed PCM16 little-endian mono at 16,000 Hz. Omit metadata and extra chunks. Use 50 to 180 ms (800 to 2,880 samples) with a nonzero absolute peak of at most 16,384. Fade both ends to zero. The outermost sample at each end must be zero and the first and last 2 ms must stay below or at one quarter of the peak.

From the repository root, check both files offline, then [rebuild Echo](../../../docs/development.md). No manifest or source changes are needed.

```sh
cargo test --offline --manifest-path src-tauri/Cargo.toml --locked --lib recording_sound_assets
```

Both files must exist to build. A malformed file fails the check and silences only that sound at runtime. Echo embeds the files at compile time.
