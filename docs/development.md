# Development

This guide owns build, check and packaging commands. [README](../README.md#quick-start) covers setup and dictation. [Architecture](architecture.md) maps the implementation.

## Toolchains and dependencies

Use Bun 1.4.4, pinned by [package.json](../package.json), and Rust 1.94.1 with rustfmt and Clippy, pinned by [rust-toolchain.toml](../rust-toolchain.toml). Use the committed Bun and Cargo lockfiles. Builds must not fetch another Git revision or upgrade tools implicitly.

From a fresh checkout, verify installed toolchains and install dependencies:

```sh
bun scripts/verify-toolchain.ts
bun install --frozen-lockfile
```

The [toolchain verifier](../scripts/verify-toolchain.ts) checks the installed versions. Install the pinned tools before running it. Run commands from the repository root unless a command says otherwise.

The frontend uses SvelteKit 3, adapter-static 4, vite-plugin-svelte 7, Svelte 5, TypeScript 6 and Vite exactly 8.3.6. [vite.config.ts](../vite.config.ts) owns preprocessing, the static index fallback and disabled scheduled version polling. [package.json](../package.json) supplies native `#lib/*` imports with explicit source extensions; no test alias resolver is needed.

The explicit build target is Chrome 111, Edge 111, Firefox 114 and Safari 16.4. Supported desktop webviews are macOS WebKit 16.4 or later and Windows WebView2 evergreen. WebKit 16.4 ships with macOS 13.3, so the packaged Mac app needs macOS 13.3 or later; `bundle.macOS.minimumSystemVersion` in [tauri.conf.json](../src-tauri/tauri.conf.json) writes that minimum to `LSMinimumSystemVersion` in the app's `Info.plist`.

## Before you run a build

Background mode adds two behaviors that reach outside a checkout. Read both before you run `bun run tauri:dev` or a packaged build.

- **Single instance.** Echo allows one running copy per app identifier. After a packaged Echo of this version has started, `bun run tauri:dev` with the same identifier (`app.echostt.desktop`) hands its launch to the packaged Echo through the single-instance plugin and exits, so no development window opens. Quit the packaged Echo first, from the tray's **Quit Echo** or, on macOS, with Cmd+Q while its dashboard is open. With the dashboard hidden, Echo is out of the Dock and Cmd+Tab, so use **Quit Echo**. A running development build does the same to a packaged launch. A development build also writes a real login item for its own executable if you turn on **Start Echo at login**. Turn it off before you quit.
- **Settings downgrade.** Quit Echo and back up [`echo.sqlite3`](../README.md#locations) before using a new build. Restore a backup from the target version before downgrading. Echo 0.3.2 rejects newer keys such as `runInBackground` and `launchAtLogin`. Removing those keys alone cannot undo later Local settings.

Echo keeps a saved Scribe v2, xAI or Mistral choice as it was until you choose a model, so an older build such as 0.5.2 can still open it. Choosing **Got it** in the Scribe v3 notice, or choosing Scribe v3 yourself, saves Scribe v3.

Before downgrading to a build without Scribe v3, choose Groq, OpenAI or Deepgram, with its key saved, in Transcription > Hosted models in the newer build. Confirm the switch if Local is active, and wait for the save. You can then select Local again if the older build supports your saved Local choice. Otherwise restore a backup from the target version. Quit Echo before opening the older build. An xAI or Mistral key that Echo deleted does not come back with a backup, so add it again in the older build. An older build rejects a saved Scribe v3 destination and stops before it opens a window, even with Local active. If it already did, reopen the newer build and follow these steps, or restore a backup from the target version. History rows from Scribe v3 stay readable. Other downgrade restrictions still apply.

Echo 0.5.2 ignores the `provider_credentials` table, so a downgrade needs no key steps. That build uses the original Transcription accounts and its own AI Correction keys. If you chose the AI Correction key for Groq, Transcription in 0.5.2 uses the Transcription key again. The choice returns when a newer build opens the same database. A key that you replaced or removed doesn’t come back. See [provider key records](architecture.md#provider-key-records).

Before downgrading to a build without Recording sounds, enable sounds in Settings > Microphone, set Volume to 50%, then switch sounds off. Wait for each save before quitting. Verify that the settings row omits both `recordingSounds` and `recordingSoundVolume` and retains unrelated settings. See the [tone replacement guide](../src-tauri/assets/sounds/README.md) for file requirements and the offline check.

Before downgrading to a build without input selection, choose **System default** in Settings > Microphone in the newer build. Verify that the settings row omits `microphoneInput`, then quit Echo. Older builds reject that key. Keep the backup and follow the other downgrade steps.

Before downgrading to a build without Voice isolation, turn it off in Settings > Microphone in the newer build. This removes `voiceIsolation` from the saved row. Older builds reject that key. Other downgrade restrictions still apply.

Before downgrading to a build without these model settings, turn off Keep filler words and Share audio for training in Transcription > Hosted models in the newer build. Wait for each save, quit Echo, and verify the settings row omits `scribeKeepFillers` and `deepgramShareAudio`. Older builds reject those keys.

Before downgrading to a build without the [Hosted fallback](architecture.md#hosted-fallback), set **Local fallback** to **None** in Transcription > Hosted models in the newer build. Only the active Hosted model shows it, so while Local is active choose **Switch to Hosted** in Transcription > Local models first. That needs no saved key. Wait for the save, quit Echo, and verify the settings row omits `hostedFallback`. An older build rejects that key and stops before it opens a window. If it already did, reopen the newer build and clear the fallback, or restore a backup from the target version. The `transcript_fallbacks` table can stay: older builds ignore it and still read, delete and clear those History rows. Other downgrade restrictions still apply.

Before downgrading to a build without [live dictation](architecture.md#live-dictation), the saved Scribe mode must be Regular. In the newer build on a Mac, open **Transcription > Hosted models** and set **Scribe mode** to **Regular**. Wait until Regular shows as selected, then quit Echo and check that the settings row holds no `scribeMode`. If the key is still there, restore a backup from the target version, or remove `scribeMode` from the `value_json` of that row. An older build rejects the key and stops before it opens a window. It leaves the row as it was. History rows with the model `scribe_v3_live` stay readable. Other downgrade restrictions still apply.

Before downgrading to a build without Nova-3 Live, the saved Nova-3 mode must be Regular as well. In the newer build on a Mac, open **Transcription > Hosted models** and set **Nova-3 mode** to **Regular**. Wait until Regular shows as selected, then quit Echo and check that the settings row holds no `deepgramMode`. Do the same before you go back to a build that runs Nova-3 Live but has no **Nova-3 mode**: it would keep streaming with a stored `live`, without a way to turn it off. If the key is still there, restore a backup from the target version, or remove `deepgramMode` from the `value_json` of that row. An older build rejects the key and stops before it opens a window. It leaves the row as it was. History rows with the model `nova-3-live` stay readable. Other downgrade restrictions still apply.

For a downgrade to the immediate predecessor of Languages, first open Settings → Languages in the newer build. Leave Dynamic by choosing Automatic or Fixed. If the Fixed menu includes a saved tag outside the ten standard choices, restore it as Fixed. Remove every favorite. Quit Echo and verify the settings JSON in `echo.sqlite3` has no `languageMode`, `favoriteLanguages` or `unlistedLanguage` keys. This preserves History. Older destination restrictions still apply. Downgrading cannot recall information already sent.

Choosing Q8_0 without a saved Apple Speech language writes the marker `[3,source,model]`. With a saved Apple language, Echo uses `[2,source,model,locale]`. Switching back to Hosted or Q4_K_M keeps the explicit model field. Restore a pre-Q8 backup before returning to a build without Q8 support. See [Storage](architecture.md#storage) for the older formats.

## macOS source build

Prerequisites: the pinned Bun and Rust toolchains, Xcode command-line tools and a working Apple SDK. Install Xcode command-line tools with `xcode-select --install` if needed, then run the dependency setup above.

Launch the desktop app:

```sh
bun run tauri:dev
```

Tauri starts Vite through `beforeDevCommand` in [tauri.conf.json](../src-tauri/tauri.conf.json). Both windows need Tauri; a browser tab does not provide the desktop runtime.

Build a local app bundle:

```sh
bun run tauri:build --bundles app
```

The output is `src-tauri/target/release/bundle/macos/Echo.app`. For repeated Mac tests, replace the same `/Applications/Echo.app` with bundle ID `app.echostt.desktop`. Use the same Developer ID Application identity for each build. macOS tracks [privacy access by code requirement](https://developer.apple.com/documentation/xcode/creating-distribution-signed-code-for-the-mac/). Switching from an ad-hoc signature can require another permission prompt.

For a local test, set `APP` to the staged bundle and `APPLE_SIGNING_IDENTITY` to the installed identity from `security find-identity -v -p codesigning`. Sign each included helper before the app. From the repository root, run in a shell that stops on error.

```sh
set -eu
for helper in echo-local-engine echo-apple-speech; do
  path="${APP:?}/Contents/MacOS/$helper"
  if [ -f "$path" ]; then
    codesign --force --options runtime --timestamp=none --sign "${APPLE_SIGNING_IDENTITY:?}" \
      --identifier "app.echostt.desktop.$helper" "$path"
  fi
done
codesign --force --options runtime --timestamp=none --sign "${APPLE_SIGNING_IDENTITY:?}" \
  --entitlements src-tauri/Entitlements.plist "${APP:?}"
codesign --verify --deep --strict "$APP"
codesign -d -r- "$APP"
```

`[profile.release]` in [Cargo.toml](../src-tauri/Cargo.toml) sets `lto = "fat"`, `codegen-units = 1` and `strip = "symbols"` (keeping Cargo's `opt-level = 3` and unwinding panics) to shrink the shipped `echo` binary at the cost of longer release link times. Under `[profile.release.build-override]`, `strip = "none"` leaves build scripts, proc macros and their build-time dependencies unstripped without exempting the shipped `echo` binary from release symbol stripping. Without that override, a release build on macOS 27 fails with `can't find crate` for every proc macro because Rust 1.94.1's strip step leaves each proc-macro library with a misaligned string table that the macOS 27 loader refuses to load. Remove `[profile.release.build-override]` when a pinned Rust toolchain's stripped proc macros load on macOS 27.

For a distribution build, supply an installed signing identity through Tauri's `APPLE_SIGNING_IDENTITY` environment variable:

```sh
APPLE_SIGNING_IDENTITY='Developer ID Application: YOUR NAME (TEAMID)' bun run tauri:build --bundles app
```

The placeholder must be replaced with your installed identity. Ad-hoc signing is neither a distribution signature nor notarization. These commands do not establish a published or notarized release. Keep signing credentials outside the repository. Record the source commit and whether the checkout was dirty with each acceptance build.

[The macOS bundle config](../src-tauri/tauri.macos.conf.json) includes [VOICE-ISOLATION-LICENSES.txt](../src-tauri/VOICE-ISOLATION-LICENSES.txt) on both Apple silicon and Intel. Check `Contents/Resources/VOICE-ISOLATION-LICENSES.txt` against that file in ordinary and optional helper builds. Keep the rustvani-vad and Silero notices alongside any local engine notices. Only the Apple silicon target links `rustvani-vad` 0.1.0 with default features disabled. Its embedded Silero weights require no separate model download.

### Optional local engine test bundle

On Apple silicon, start with the dependencies above and an offline Cargo cache.
Use CMake 3.21 or newer, Git 2.32 or newer, Python 3.8 or newer and a trusted
local transcribe.cpp Git repository containing commit
`fcdf11ce393741db1bf7a84c9d3b6d74c6684866` with vendored ggml.
Set `ECHO_TRANSCRIBE_GIT` to its absolute directory, then run from the Echo root.

```sh
scripts/build-local-macos.sh
```

The [script](../scripts/build-local-macos.sh) builds the arm64 helper offline,
runs [synthetic tests](../local-engine/README.md), then builds an unsigned app
using [the optional override](../src-tauri/tauri.local-engine.conf.json).
It checks the bundled helper and notices against their inputs. It skips
distribution signing, notarization and updater artifacts. Add `--helper-only`
to stop after staging the tested helper. Ordinary builds need no engine inputs.

The app is `src-tauri/target/local-engine/cargo/aarch64-apple-darwin/release/bundle/macos/Echo.app`.
Inside it, `Contents/MacOS/echo-local-engine` sits beside Echo and
`Contents/Resources/local-engine/` contains the two license files.
The bundle contains no Parakeet weights. For local installation, use the signing
commands above with a staged copy of this app.

Use an isolated test account. Quit Echo and back up [the database](../README.md#locations) before first choosing Q8_0. Restore that backup before downgrading to a build without Q8_0, even after selecting Hosted or Q4_K_M. Keep a pre-Local backup for older builds.

Follow [Local setup](../README.md#on-this-device) without a key. Check independent progress, cancellation, resume and verification for Q4_K_M and Q8_0. Confirm that installing either file leaves the destination unchanged. Select Q4_K_M, then Q8_0, then Q4_K_M. For each selection, restart offline and check short speech, speech over a minute and automatic stop. Check Replacements in the preview and final text, one paste, and Local provenance after reopening History. Try switching during capture, inference and delivery. Each attempt must leave the destination unchanged. Check that Stop frees memory and preserves Local and any pending retries. Confirm switching to Hosted, then switch back and check that the old retry has gone. Check failure, local retry, dismissal, expiry and cancellation before paste. Check the [opt-in capture test](../local-engine/README.md#opt-in-capture-test) separately from physical acceptance.

### Optional Apple Speech test bundle

Echo still targets macOS 13.3. The optional Apple Speech helper targets Apple silicon and macOS 26 or later. Use Swift 6 and an SDK that includes macOS 26 Speech APIs. The native Apple silicon tests use `/usr/bin/python3` for synthetic helper processes. The [Swift build](../local-engine/apple/build.sh) uses `python3` on PATH for its synthetic pipe tests.

```sh
scripts/build-local-macos.sh --apple-speech --helper-only
scripts/build-local-macos.sh --apple-speech
```

The first command tests and stages only the Apple helper. The second also needs the [Parakeet build inputs](#optional-local-engine-test-bundle) and bundles both helpers with [the Apple override](../src-tauri/tauri.apple-speech.conf.json). It writes `src-tauri/target/local-engine/cargo-apple/aarch64-apple-darwin/release/bundle/macos/Echo.app` and checks `Contents/MacOS/echo-apple-speech` against the staged executable. Omitting `--apple-speech` keeps the Parakeet-only build. Signed release packaging needs separate verification.

Quit Echo and back up [the database](../README.md#locations) before the first Apple Speech selection. Restore that backup with the prior build before downgrading, even after switching back to Hosted or Parakeet. A database restore does not remove macOS language files.

Use the [Apple Speech setup steps](../README.md#apple-speech) in an isolated account. For offline acceptance, use an exact installed language. Get separate approval before requesting any real assets. Test missing and unsupported languages, cancellation, restart and switch-back. Repeat the short, long and automatic-stop checks above. Check silence, words across segment boundaries, ordered previews, Replacements, one delivery and the exact tag in History. Compare timing, CPU and observed footprint with Parakeet. Record which macOS-managed resources cannot be measured. Check an older Mac and a build without the helper for unchanged Hosted and Parakeet behavior.

## Windows source build

Run on Windows with the pinned Bun and Rust toolchains, Microsoft C++ build tools, Windows SDK, WebView2 and the `x86_64-pc-windows-msvc` Rust target. Install the C++ desktop development workload and the installer tooling required by the selected NSIS or MSI bundle. Add the Rust target if absent:

```powershell
rustup target add x86_64-pc-windows-msvc
```

Run the shared dependency setup, then launch development from PowerShell:

```powershell
bun run tauri:dev
```

Build an installer from the repository root:

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\build-windows.ps1
```

The [build script](../scripts/build-windows.ps1) verifies toolchains, installs from the frozen lockfile, runs frontend checks and tests, and produces an NSIS bundle. Pass `-Bundle msi` or `-Bundle all` for other installer outputs. It does not install toolchains or change Git state. Avoid `-SkipCheck` for acceptance builds.

Outputs are under `src-tauri/target/x86_64-pc-windows-msvc/release/bundle`. A Mac-side typecheck of Windows modules does not prove a Windows application build or runtime behavior.

## Linux source build

Run on x86_64 Linux with the pinned Bun and Rust toolchains. On Debian or Ubuntu, install the WebKitGTK, tray, audio and D-Bus development packages:

```sh
sudo apt-get install libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev libasound2-dev libdbus-1-dev libssl-dev pkg-config
```

Other distributions need the same libraries under their own package names, as listed in the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/#linux). Run the shared dependency setup, then launch development:

```sh
bun run tauri:dev
```

Build a package from the repository root:

```sh
bun run tauri build --bundles deb
```

Pass `--bundles rpm` or `--bundles appimage` for the other formats. Outputs are under `src-tauri/target/release/bundle`. A `.deb` built this way is a package named `echo`, because Tauri names it after `productName` and has no setting for the Debian package name. The release `.deb` is renamed to `echostt` by [build-linux.sh](#linux-release-packages), the recommended way to build Linux packages. Both packages own `/usr/bin/echostt`, so remove an installed `echo` package (`sudo apt remove echo`) before installing `echostt`, and the other way round.

The [platform layer](../src-tauri/src/platform/linux.rs) picks its input path from the session. On X11 it uses XInput2 for Control+Super and XTest for paste. On Wayland it reads `/dev/input` for the chord and runs `wtype` or `ydotool` for paste. The X11 path has an integration test that drives a real X server; it needs `xvfb`, `xdotool` and `xclip`:

```sh
cd src-tauri && xvfb-run -a cargo test linux_x11 -- --ignored --test-threads=1
```

Xvfb has only a synthetic keyboard, so that test proves the X11 protocol path, not a physical keyboard, the Wayland path or behavior in each desktop environment. Check those by hand as in [Physical acceptance](#physical-acceptance).

## Linux release packages

[build-linux.sh](../scripts/build-linux.sh) builds the two Linux release files in an x86_64 Ubuntu 22.04 container, so they run on glibc 2.35 or later. It needs Docker, either on an Apple Silicon Mac with Docker Desktop, where the container runs through Rosetta, or on an x86_64 Linux host. From the repository root:

```sh
scripts/build-linux.sh
```

The script removes any earlier release files from `src-tauri/target/linux-release/`, stamps the checkout's commit, with `-dirty` when the checkout has changes, into the build as `ECHO_BUILD_COMMIT` (read by [build.rs](../src-tauri/build.rs)) and checks that Docker runs. It stops when `git status` fails, rather than stamp a checkout it could not inspect as clean. In the container it installs the build packages, Bun 1.4.4 checked against its pinned SHA-256, and the Rust toolchain from [rust-toolchain.toml](../rust-toolchain.toml), through a pinned rustup-init when the rustup volume has none. It copies the checkout without `.git`, `node_modules` and build output, verifies the toolchains and installs from the frozen lockfile. It checks that the installed Tauri CLI is the version its AppImage tool pins were taken for, empties Tauri's tool cache and puts the pinned tools and the pinned AppImage runtime in it. Then it runs `bun run check` and `bun test`, and `tauri build --ci` for the `.deb` and then for the AppImage, and checks that the AppImage starts with the pinned runtime. It renames the `.deb`'s package from `echo` to `echostt` and repacks it with gzip, so older dpkg versions can read it. The `.deb` depends on `libasound2t64 | libasound2`, set in [tauri.linux.conf.json](../src-tauri/tauri.linux.conf.json), beside the WebKitGTK, GTK and app-indicator packages Tauri adds: Echo links the ALSA library, and without that entry `apt install --no-install-recommends` leaves it missing. Ubuntu 24.04 and later ship the library as `libasound2t64`, and Ubuntu 22.04 and Debian 12 as `libasound2`. `libasound2t64` comes first because on 24.04 `libasound2` is only a virtual package, which apt can satisfy with `liboss4-salsa-asound2`, an OSS emulation of the library. Only when both bundles come from this run does it move them into place:

- `src-tauri/target/linux-release/Echo-linux-x86_64.AppImage`
- `src-tauri/target/linux-release/Echo-linux-amd64.deb`

Any failed step exits non-zero and leaves neither file. A release file or staging folder the script cannot remove, before the build or after a failure, is named and fails the run; delete it by hand. The checkout is mounted read-only, so the script changes no tracked file. The script pins the image by digest, and Bun, rustup-init and the four AppImage inputs by SHA-256, each with its source and check date; rustup checks the Rust toolchain against the release channel's manifest. A download that does not match its pin fails the run. apt packages come from Ubuntu's signed archive at their current versions. A run that rebuilds everything takes about 30 minutes on an Apple Silicon Mac (measured: 29 minutes on an M4 with the download volumes already filled, against 10.5 minutes before the release profile enabled link-time optimization). Later runs reuse the Docker volumes `echo-linux-build-target`, `echo-linux-build-cargo`, `echo-linux-build-rustup` and `echo-linux-build-tauri-cache` (emptied and refilled with the pinned tools on every run); remove them with `docker volume rm` to start clean. Pass `--skip-check` to skip `bun run check` and `bun test`; avoid it for release builds.

The script needs no signing key and never passes the release overlay: Linux copies only open the releases page to update (see [architecture](architecture.md#updates)), so no updater artifact or `.sig` is made. Under Rosetta the kernel refuses the AppImage tools in Tauri's cache, because their ELF header carries the AppImage marker. When the AppImage build fails that way, the script clears bytes 8 to 10 of each `.AppImage` tool it put in the cache during this run and builds the AppImage once more. The runtime file is not one of them and is never changed, because it becomes the head of Echo's AppImage, which keeps its marker. On an x86_64 Linux host the tools run as downloaded and nothing is patched.

Tauri CLI 2.12.4 downloads three tools to build an AppImage, `AppRun-x86_64`, `linuxdeploy-07333c6-x86_64.AppImage` and `linuxdeploy-plugin-appimage.AppImage`, without checking a hash, reusing whatever its cache holds and taking the plugin from the `continuous` release tag. The plugin bundles `appimagetool`, which downloads a fourth input, the AppImage runtime, from type2-runtime's `continuous` tag, also without a check. The runtime is the ELF program at the head of Echo's AppImage, so it runs on every user's machine. Upstream rebuilds `continuous` assets in place (the plugin's on the 1st of each month), so a hash taken from one stops matching and the old file cannot be downloaded again. The plugin and runtime therefore come from fixed release tags. The script pins the four inputs by URL and SHA-256 in [build-linux.sh](../scripts/build-linux.sh):

- `AppRun-x86_64` from Tauri's `apprun-old` release and `linuxdeploy-07333c6-x86_64.AppImage` from Tauri's `linuxdeploy-07333c6` release, the URLs Tauri itself uses (`APPIMAGE_TOOLS`).
- The plugin from linuxdeploy-plugin-appimage's fixed release `1-alpha-20250213-1`, cached under Tauri's name `linuxdeploy-plugin-appimage.AppImage` (`APPIMAGE_TOOLS`).
- The runtime `runtime-x86_64` from type2-runtime's fixed release `20251108` (`APPIMAGE_RUNTIME_URL` and `APPIMAGE_RUNTIME_SHA256`).

On every run the script downloads the four, checks each SHA-256 and puts them in Tauri's cache, the tools under the names Tauri looks for, so Tauri downloads nothing. It passes the runtime to the plugin in `LDAI_RUNTIME_FILE`, which the plugin hands to `appimagetool` as `--runtime-file`, so `appimagetool` downloads nothing either. After the AppImage is built, the script compares its first bytes, as many as the pinned runtime has, with the pinned runtime. Only the four ELF sections `appimagetool` writes into (`.digest_md5`, `.upd_info`, `.sha256_sig` and `.sig_key`) may differ; any other difference fails the run with a message that the AppImage does not carry the pinned runtime. The cost of fixed tags: fixes to `appimagetool` and the runtime reach Echo's AppImage only when someone re-pins.

To re-pin, update the input's URL and SHA-256 and the check date in the comment above it:

- AppRun and linuxdeploy, after a Tauri CLI upgrade. When the upgrade reaches `bun.lock`, the script stops with a message that the pins must be re-pinned. Read `crates/tauri-bundler/src/bundle/linux/appimage/linuxdeploy.rs` in the Tauri repository at the new `tauri-cli-v<version>` tag, set `TAURI_CLI_VERSION` to it, update the names and URLs in `APPIMAGE_TOOLS`, and take each SHA-256 from the GitHub release asset's published digest, confirmed against a download. Check that the plugin's cache name has not changed.
- The plugin: pick a newer tagged release on linuxdeploy-plugin-appimage's releases page, never `continuous`, and check that it still passes `LDAI_RUNTIME_FILE` to `appimagetool`. GitHub lists no digest for the pinned release's asset; when the new one has none either, take the SHA-256 from a download (`shasum -a 256`) and say so in the comment.
- The runtime: pick a newer dated release of `AppImage/type2-runtime` and take its SHA-256 from the `runtime-x86_64` asset's published digest, confirmed against a download.

## Publish a release

A release puts builds for macOS, Windows and Linux, their checksums and the `latest.json` manifest on a draft GitHub release, then publishes it. The macOS and Windows builds are signed for the updater; the Linux files need no key. Installed copies of Echo read `latest.json` to offer the update. [Architecture](architecture.md#updates) describes the update client. Installed copies never downgrade, so a bad release is corrected only by a higher fixed version or a manual reinstall.

**Immutable releases.** The repository has immutable releases turned on. Publishing locks the release's files and its tag: no file can be added, replaced or deleted afterwards, and the tag cannot be moved, deleted or reused. Only the title, the notes, the pre-release mark and the Latest mark can still change. Every file therefore goes on the draft, and the draft is checked before it is published. While it is a draft, `gh release upload --clobber` replaces any file.

**Update key.** The release operator generates the update key pair once, at a hidden prompt, straight into 1Password; the key has no password. The public half replaces `ECHO_UPDATE_PUBLIC_KEY_NOT_SET` in `plugins.updater.pubkey` of [tauri.conf.json](../src-tauri/tauri.conf.json) in the release commit. While the placeholder is committed, [update-manifest.ts](../scripts/update-manifest.ts) and `build-windows.ps1 -Release` refuse to run. The macOS build does not read the pubkey; a macOS release is refused the same way when update-manifest.ts runs, so no manifest can offer it. The private key reaches a build only through the `TAURI_SIGNING_PRIVATE_KEY` environment variable, injected by the secret store, for example with 1Password CLI's `op run`. No script reads it from a file in the repository, prints it or passes it as an argument. `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` can stay unset: the Tauri CLI assumes an empty password and builds without a prompt.

**Release overlay.** [tauri.release.conf.json](../src-tauri/tauri.release.conf.json) turns on `createUpdaterArtifacts`, which signs the updater artifact with the key. Only release and staging builds pass it with `--config`, so `bun run tauri:build --bundles app` and CI's `tauri build --ci --no-bundle` still succeed without a key.

1. Set the same version in [package.json](../package.json), [tauri.conf.json](../src-tauri/tauri.conf.json) and [Cargo.toml](../src-tauri/Cargo.toml), then tag the commit `v<version>`, push the tag and create the draft release from it. Steps 2 to 5 upload to this draft. Push the tag only once the release commit is final: the tag ruleset blocks moving or deleting `v*` tags, so a fix found during the builds needs a new version.

   ```sh
   git push origin v<version>
   gh release create v<version> --draft --verify-tag --title "Echo <version>" --notes-file <notes.md>
   ```

2. On an Apple Silicon Mac, build with the Developer ID identity for public releases:

   ```sh
   APPLE_SIGNING_IDENTITY=<sha1> TAURI_SIGNING_PRIVATE_KEY=<from the secret store> bun run tauri:build --bundles app,dmg --config src-tauri/tauri.release.conf.json
   ```

   Notarize and staple the DMG from `src-tauri/target/release/bundle/dmg/` and upload it as `Echo-macos.dmg`. From the same build, upload `src-tauri/target/release/bundle/macos/Echo.app.tar.gz` as `Echo-macos.app.tar.gz` and its `.sig` as `Echo-macos.app.tar.gz.sig`. The app inside the tar.gz is not stapled: the DMG's notarization covers its code hash, and the updater's own download carries no quarantine flag.

   On the same Mac, or on an x86_64 Linux host, build the Linux files from the same clean checkout with [build-linux.sh](#linux-release-packages) and upload both:

   ```sh
   scripts/build-linux.sh
   gh release upload v<version> src-tauri/target/linux-release/Echo-linux-x86_64.AppImage src-tauri/target/linux-release/Echo-linux-amd64.deb
   ```

   The script prints the commit it stamped; it must be the tagged commit without `-dirty`. Upload only after a run that exits 0. When a run names a file it could not remove, delete that file by hand and run the script again before uploading.
3. On Windows, with the key in the environment, run:

   ```powershell
   powershell -ExecutionPolicy Bypass -File .\scripts\build-windows.ps1 -Release
   ```

   `-Release` builds the NSIS installer only, refuses a missing key or the placeholder pubkey, passes the release overlay and copies the signed installer to `Echo-windows-setup.exe` and `Echo-windows-setup.exe.sig` in `src-tauri/target/x86_64-pc-windows-msvc/release/bundle/nsis`. Upload both. A Windows build regenerates `src-tauri/gen/schemas/windows-schema.json`; a Mac build cannot. Commit that file from the Windows checkout when it changes, and never edit it by hand.
4. The builds come from at least two machines, so download the draft's files to one directory before writing anything that describes them. Then write `SHA256SUMS.txt` for the DMG, the tar.gz, the setup exe, the AppImage and the `.deb`, and upload it:

   ```sh
   gh release download v<version> --dir <dir>
   (cd <dir> && shasum -a 256 Echo-macos.dmg Echo-macos.app.tar.gz Echo-windows-setup.exe Echo-linux-x86_64.AppImage Echo-linux-amd64.deb > SHA256SUMS.txt)
   gh release upload v<version> <dir>/SHA256SUMS.txt
   ```

5. Write the manifest from the two `.sig` files in `<dir>`, `Echo-macos.app.tar.gz.sig` and `Echo-windows-setup.exe.sig`, and upload it to the draft:

   ```sh
   bun scripts/update-manifest.ts --tag v<version> --assets <dir>
   gh release upload v<version> <dir>/latest.json
   ```

   The script reads both `.sig` files from `<dir>`, because a draft's files have no public download URL yet; `gh release download` reads them with your login. It exits non-zero, writing nothing, when one is missing, when a signature's key id differs from the configured pubkey, when the pubkey is the placeholder or not a minisign public key, or when the tag is not exactly `v` followed by package.json's version. The manifest lists `darwin-aarch64` and `windows-x86_64` with URLs under `releases/download/<tag>/`, which resolve once the release is published. Current Windows builds ignore the Windows `.sig` and the `windows-x86_64` entry, and Linux builds, which have no entry, read only the version, because both only open the releases page ([architecture](architecture.md#updates)); the scripts still produce and require both, for 0.5.0 installs, which install their own updates, and for signed builds once the switch includes Windows.
6. Check that the draft holds exactly the nine files:

   ```sh
   gh release view v<version> --json isDraft,assets --jq '[.isDraft, (.assets | map(.name) | sort)]'
   ```

   It must print `true` and `Echo-linux-amd64.deb`, `Echo-linux-x86_64.AppImage`, `Echo-macos.app.tar.gz`, `Echo-macos.app.tar.gz.sig`, `Echo-macos.dmg`, `Echo-windows-setup.exe`, `Echo-windows-setup.exe.sig`, `SHA256SUMS.txt` and `latest.json`. A file missing at publication cannot be added later. Every release must carry both Linux files: Linux copies read `latest.json` and offer every newer release, and their download button opens the release marked Latest. A published release without `latest.json` that is marked Latest leaves both update endpoints answering 404, so no installed copy is offered any update until another release is marked Latest.
7. Publish the draft, mark it Latest and check GitHub's release attestation:

   ```sh
   gh release edit v<version> --draft=false --latest
   gh release verify v<version>
   ```

   Publishing locks the files and the tag and records an attestation of the tag, the commit and each file's digest. If `gh release verify` finds no attestation straight after publishing, wait a minute and run it again. `gh release verify-asset v<version> <file>` checks a downloaded file against it.

Before publication, replace a draft's file with `gh release upload --clobber`. After any build file or `.sig` changes, run steps 4 and 5 again with `gh release download --clobber`, so `<dir>` holds the new files, and replace `SHA256SUMS.txt` and `latest.json` with `--clobber`. A manifest written from an old `.sig` passes the key check but fails signature verification on every copy that installs the update once the release is published. A published release cannot be repaired. To stop offering it, mark the previous release Latest:

```sh
gh release edit v<previous version> --latest
```

Both update endpoints, the README's download links, echostt.app's download links and the Windows and Linux download button (`releases/latest`) follow the release marked Latest. Releases before the first Linux release carry no Linux files, so marking one of them Latest makes the README's Linux download links answer 404. Installed copies of the bad version keep it, because Echo never downgrades. Copies older than the previous version are offered the previous version. The bad release still heads the releases page, so add a warning to its notes or mark it pre-release; both stay editable. Ship the fix as a higher version, then mark that release Latest.

## Stage an update

[update-staging.ts](../scripts/update-staging.ts) proves the whole update loop on one machine without the update key or GitHub. It builds vN (package.json's version) and vN+1 (the next patch) from the checkout with the release overlay and a throwaway key pair, and serves vN+1's `latest.json` and artifact on `127.0.0.1`. The key pair, both config overlays and copies of the builds stay in one new `echo-update-staging-*` directory under the OS temp dir. The overlays set the version, the staging pubkey, the loopback endpoint and `dangerousInsecureTransportProtocol`; `ECHO_APP_VERSION` makes the sidebar show each build's own version. No tracked file changes. The two release builds take several minutes each. On Windows, staging proves the check and the link only: the vN build reads the loopback manifest and opens the releases page on GitHub, and nothing is downloaded or installed.

```sh
APPLE_SIGNING_IDENTITY=<personal identity sha1> bun scripts/update-staging.ts
```

On macOS, set `APPLE_SIGNING_IDENTITY` to a personal Developer ID, never the identity for public releases, so the installed copy keeps its OS permissions across the update. Without it the script says so and builds unsigned bundles. The script never installs or starts Echo. It prints the vN app (on Windows, the vN installer) to install by hand, the manifest URL and each request it serves. Ctrl+C stops the server and keeps the directory. To check that a tampered artifact is refused, serve the same directory again with one artifact byte flipped:

```sh
bun scripts/update-staging.ts --serve <staging directory> --tamper
```

## History timing report

Run `bun scripts/perf-report.ts <database-path>` on an explicit Echo SQLite database. The read-only report groups valid samples by provider and timing name and prints counts, nearest-rank p50, p90 and p95 in milliseconds, and UTC date ranges. For Local, `engineLoadMs` measures OPEN to READY on cold starts only. Each transcript has its own `localTranscribeMs` sum of elapsed RUN times. Older databases show `stages: unavailable` alongside the original timings. Missing measurements do not count as zero.

## macOS performance log lines

On macOS, [services/performance.rs](../src-tauri/src/services/performance.rs) writes deferred native timing and post-dictation memory lines to Echo's existing debug log at `~/Library/Logs/app.echostt.desktop/Echo.log` while **Debug log** (`debug_logging_enabled`) is turned on in Settings. The performance worker and its timer stay off if the setting stays off from process start. Log retention runs independently. Turning the setting off discards buffered lines and parks the worker without periodic wakeups.

All lines travel through the existing `Info` dispatch in [lib.rs](../src-tauri/src/lib.rs) and the bounded writer in [bounded_log.rs](../src-tauri/src/bounded_log.rs): `Echo.log` rotates at `1,048,576` bytes (1 MiB) into two archives (`Echo.1.log` and `Echo.2.log`, at most three 1 MiB files retained), individual writes are capped at `65,536` bytes (suffixed with ` [record-truncated]`), and the log directory and files keep `0700` and `0600` permissions. The [retention worker](architecture.md#local-log-retention) expires entries within 14 days, including warnings and crashes. The writer prefixes each physical line with `[unix_ms] `, included in the byte limit. The [runtime reader](../scripts/perf-runtime.ts) accepts both bare marks and marks following `] perf `, including the new prefix with or without a Tauri header. [AI Correction diagnostics](architecture.md#ai-correction-diagnostics) use separate fields and never contribute timing samples to this report.

Marks are buffered in arrival order and written only after two quiet seconds once capture reservations, runtime capture/jobs and transcript deliveries are idle. No line is written while a capture is active. A single line already past its check may still be written when a recording starts or the setting is turned off, and nothing follows it. Every line carries fixed labels and unsigned decimal integers only:

- `perf key_us=N` — native Fn press edge in [app_setup.rs](../src-tauri/src/app_setup.rs). Releases and registered shortcuts emit no `key_us`.
- `perf start_us=N` — accepted `start_audio_capture` request before permission work in [commands/audio_capture.rs](../src-tauri/src/commands/audio_capture.rs) (both Fn and registered shortcuts; excludes renderer dispatch latency).
- `perf pcm_us=N` — first accepted nonempty PCM callback for a capture in [audio/backend.rs](../src-tauri/src/audio/backend.rs).
- `perf piece_us=N` — first piece cut (`segment_closed`) of a capture in [audio/actor/maintenance.rs](../src-tauri/src/audio/actor/maintenance.rs). Later piece cuts of the same capture emit no duplicate; captures that stop before cutting a piece emit no `piece_us`.
- `perf partial_us=N` — first nonempty partial transcript published to the overlay for a dictation in [commands/stt/segments.rs](../src-tauri/src/commands/stt/segments.rs). Empty status updates and later partial transcripts of the same dictation emit no duplicate.
- `perf stop_us=N recording_ms=N` — original stop entry time and sample-derived duration on successful sealing in [audio/actor/lifecycle.rs](../src-tauri/src/audio/actor/lifecycle.rs). Automatic recording limits emit once; repeated stop calls emit no duplicate.
- `perf copy_us=N` — successful protected clipboard publication for copy-only delivery in [services/transcript_delivery.rs](../src-tauri/src/services/transcript_delivery.rs). Explicit Copy and double-tap repeat emit neither `copy_us` nor `paste_us`.
- `perf paste_us=N` — successful paste dispatch before clipboard restoration in [services/transcript_delivery.rs](../src-tauri/src/services/transcript_delivery.rs).
- `perf sample_us=N [host_bytes=N] [overlay_bytes=N] [dashboard_bytes=N]` — post-dictation `ri_phys_footprint` (`proc_pid_rusage` V4) for the host and existing webview processes, written after the buffered marks.
- `perf recycle_before_bytes=N [recycle_after_bytes=N]` — overlay `ri_phys_footprint` before and 10 seconds after an idle recycle request in [services/overlay_recycle.rs](../src-tauri/src/services/overlay_recycle.rs). Unlike the marks above, this line is written whether **Debug log** is on or off.

**Units and subtraction.** Every `*_us` value is unsigned microseconds from one process-local monotonic origin, `recording_ms` is unsigned milliseconds, and `*_bytes` values are unsigned bytes. For a clean sequence, compute:

- Key press to first audio (Fn path): `pcm_us - key_us` when a `key_us` precedes `start_us`.
- Native start to first audio: `pcm_us - start_us`.
- Key press to first piece cut (Fn path): `piece_us - key_us` when a `key_us` precedes `start_us`.
- Key press to first preview text (Fn path): `partial_us - key_us` when a `key_us` precedes `start_us`.
- First audio to first preview text: `partial_us - pcm_us`.
- Stop to delivery: `paste_us - stop_us` or `copy_us - stop_us`.
- Captured recording length: `recording_ms`.

**Missing fields and ambiguous sequences.** Optional memory fields (`host_bytes`, `overlay_bytes`, `dashboard_bytes`, `recycle_after_bytes`) are omitted when a window does not exist (such as a deferred dashboard), the WebKit `_webProcessIdentifier` selector is unavailable, the `libproc` query fails, or (for `recycle_after_bytes`) Echo is no longer idle at the post-request read. Events carry no per-dictation identity and are written unpaired in arrival order: cancellation, rapid restarts or overlapping transcription jobs can leave incomplete or interleaved sequences, which readers should discard rather than guess.

## Performance acceptance

[perf-sizes.ts](../scripts/perf-sizes.ts) reports artifact sizes in bytes and sets no size limit. [perf-budgets.json](../scripts/perf-budgets.json) holds the inclusive macOS runtime limits checked by [perf-runtime.ts](../scripts/perf-runtime.ts). The runtime limits are the performance budgets, so a figure can be over its limit on a normal day; treat that as a finding to look into.

| Metric | Scope |
| --- | --- |
| `frontendBytes` | `.js` and `.css` files under `build/` |
| `macMainBytes` | `Contents/MacOS/echo` in `Echo.app` |
| `macBundleBytes` | Regular files in `Echo.app`, helpers included |

Run the frontend report after `bun run build` (the `web` job in [ci.yml](../.github/workflows/ci.yml) runs the same command):

```sh
bun scripts/perf-sizes.ts --frontend build
```

Run the macOS report by hand after `bun run tauri:build --bundles app`, because CI builds no macOS app bundle:

```sh
bun scripts/perf-sizes.ts --macos-app src-tauri/target/release/bundle/macos/Echo.app
```

Each metric prints as `<name> bytes=<count>` on its own line, and the script exits 0 at any size. It skips symbolic links inside the directory. It prints an error and exits 2 when the arguments are wrong, or when the given path is missing, unreadable, a symbolic link or not a directory. A build without `.js` or `.css` files and an app without a regular `Contents/MacOS/echo` file fail the same way.

| Metric | Scope | Limit |
| --- | --- | --- |
| `keyToAudioP50Ms` | Key press to first audio, p50 (`pcm_us - key_us`) | 150 ms |
| `keyToAudioP95Ms` | Key press to first audio, p95 (`pcm_us - key_us`) | 300 ms |
| `stopToPasteP50Ms` | Stop to delivery, p50 (`paste_us - stop_us` or `copy_us - stop_us`) | 750 ms |
| `stopToPasteP90Ms` | Stop to delivery, p90 (`paste_us - stop_us` or `copy_us - stop_us`) | 1,200 ms |
| `hostP90Bytes` | Post-dictation host physical footprint, p90 (`host_bytes`) | 80,000,000 bytes |
| `overlayP90Bytes` | Post-dictation overlay physical footprint, p90 (`overlay_bytes`) | 120,000,000 bytes |
| `totalP90Bytes` | Post-dictation combined physical footprint, p90 (host, overlay and dashboard when present) | 200,000,000 bytes |

Run the runtime check by hand on a Mac with **Debug log** turned on after at least 20 dictations, and before a release; CI cannot run it because it needs a real log. The log rotates into two archives, so pass every file that exists:

```sh
bun scripts/perf-runtime.ts ~/Library/Logs/app.echostt.desktop/Echo*.log
```

Stop to delivery includes the provider's response time, so a slow network can put it over. On macOS, [overlay_recycle.rs](../src-tauri/src/services/overlay_recycle.rs) arms an idle overlay reload when the overlay web process reaches 200 MiB. The script does not cover idle CPU, wakeups or launch time.

Change a runtime limit only by editing [perf-budgets.json](../scripts/perf-budgets.json) in a reviewed change. A feature that needs more room raises its limit in the same change.

## Local AI Correction request capacity

Run the [synthetic capacity test](../src-tauri/src/services/dictation/incremental.rs) from the repository root with cached dependencies. It needs no model, microphone or account.

```sh
cargo test --offline --manifest-path src-tauri/Cargo.toml --locked --lib local_capacity_benchmark -- --nocapture
```

The test serializes bilingual and escape-heavy targets of 384, 512, 640 and 768 UTF-8 bytes using Low and only the current target. ONIVO uses Dynamic instructions. S1-mini uses its required English hint. Each row reports serialized bytes, remaining space in the 1,392-byte request budget, wire fit and fit under the production target cap. Group counts and word coverage come from the production release planner.

The [prompt tests](../src-tauri/src/services/polish/tests.rs) also check that both presets fit Custom and that the longest allowed instructions leave room for 384 ordinary transcript bytes on every eligible route. Escaping can push a shorter target over budget. These measurements cover request size and grouping only. They cannot establish model quality, response length or inference time.

## Hosted AI Correction limits

The [limit tests](../src-tauri/src/services/polish/tests/hosted/limits.rs) cover the [hosted limits](architecture.md#final-ai-correction-pass) for all three models with a mock transport and virtual time. They need no key, network or account.

```sh
cargo test --offline --manifest-path src-tauri/Cargo.toml --locked --lib hosted::limits
```

They check English, Spanish, mixed, accented and emoji texts at 4,096, 4,097, 8,176 and 8,177 bytes, quote-heavy and backslash-heavy texts around the room for their escaped answer, the output caps, the request limit, the reply limit, and a lookup, request or reply that stalls until 30 seconds have passed. The [dictation tests](../src-tauri/src/commands/stt/segments_tests/fallback_delivery/correction.rs) check History, the one delivery and the notice, those of a stalled correction on a paused clock and the others on a real one. These tests use synthetic replies. They cannot show how long a provider takes, what it charges, or that it accepts these output caps.

## Required checks

Run all six from the repository root before submitting a change:

```sh
bun run check
bun test
bun run build
cargo fmt --manifest-path src-tauri/Cargo.toml -- --check
cargo clippy --manifest-path src-tauri/Cargo.toml --locked --all-targets -- -D warnings
cargo test --manifest-path src-tauri/Cargo.toml --locked
```

On Apple silicon, `cargo test --manifest-path src-tauri/Cargo.toml --locked polish` exercises the [native installer](../src-tauri/src/services/polish/download.rs), [synthetic archives](../src-tauri/src/services/polish/archive.rs), [runner lifecycle](../src-tauri/src/services/polish/lifecycle_tests.rs) and dashboard permissions. The tests use temporary directories, mock responses, a synthetic runner and Unix sockets. Leave real fixture trials ignored. These checks do not establish upstream availability, packaged execution, memory use or correction quality.

Provider loopback tests bind a local TCP listener. A sandbox that denies binding cannot prove those paths; report them as `NOT_RUN: sandbox`, include the failing command and run them on a host that permits loopback. Other failures still require investigation. [CONTRIBUTING](../CONTRIBUTING.md#tests-and-evidence) explains test structure and evidence limits.

For framework migrations, compare sorted `build/` manifests and `build/index.html` against the parent build. Check the static fallback shell, client bootstrap and local asset paths, compare stable asset bytes, and explain generated hash or chunk differences. Instrument the production client's timers and fetch before startup, advance a controlled clock beyond two hours, and confirm no scheduled version timer or timer-triggered `version.json` request. Restore the hourly default deliberately and require that proof to fail. Focus and visibility checks remain enabled and are outside this scheduled-polling check.

Extract every `(selector, property)` pair from `build/**/*.css` in both builds and compare them. Explain every difference, including equivalent shorthand merges (`inset`, `place-self`, `grid-area`), selector merges and browser-target transforms. Check that the alert retains both `-webkit-backdrop-filter` and `backdrop-filter` after minification. Keep the prefixed declaration first and the unprefixed declaration last so Lightning CSS preserves both. Save the comparison script, raw differences and explanations with the migration evidence. Dispatch focus and visibility changes in the production-client proof and assert that requests stay local.

## CI

The checked-in [CI workflow](../.github/workflows/ci.yml) runs on manual dispatch only; nothing runs on pushes or pull requests. Start it from the Actions tab and run the [required checks](#required-checks) locally before submitting a change. Its frontend job installs, checks, tests, builds, reports the [frontend size](#performance-acceptance) and audits dependencies. Separate macOS, Windows and Linux jobs run native formatting, Clippy and tests, in parallel with the frontend job. The Linux job also runs the X11 integration test under Xvfb. A separate Windows job runs `bun run tauri build --ci --no-bundle`, and a cargo-deny job checks Rust advisories, licenses, duplicate versions and sources against `src-tauri/deny.toml`.

CI uploads no package artifact and publishes no release. Its Windows build check does not create an installer. Passing CI proves neither signing and notarization nor physical microphone, shortcut or paste behavior. Branch protection determines required checks.

Gitleaks scans full fetched history on manual runs; its pull request range scan applies only if the pull request trigger is restored. It redacts detected values. The workflow token has only `contents: read`, and pull requests need no repository secrets. Bun downloads and Cargo dependencies and build outputs are cached; superseded runs are cancelled.

A zizmor job, pinned by version and wheel hash in [.github/zizmor/requirements.txt](../.github/zizmor/requirements.txt) and kept current by Dependabot, audits the workflows for template injection, dangerous triggers, cache poisoning, unpinned and impostor actions and credential persistence. The repository allows only GitHub-owned actions and `oven-sh/setup-bun`, and requires every action to be pinned to a full commit SHA; a new third-party action must be added to that allow-list first.

Workflow rules that keep this repository safe to accept outside pull requests:

- Do not add `pull_request_target`, `workflow_run`, `issue_comment` or `issues` triggers. Use `pull_request` if automatic runs are restored.
- Do not run an AI agent with shell or write tools on issue, pull request or comment text.
- Pass untrusted values such as titles and branch names to `run:` through `env:`, quoted; never expand them with `${{ }}` inside a script.
- A future release or signing job restores no caches and requests only the permissions it needs.

GitHub private vulnerability reporting, secret scanning and push protection are enabled on the repository, so the channel in [SECURITY](../SECURITY.md#report-a-vulnerability) is available. [.github/CODEOWNERS](../.github/CODEOWNERS) names the repository owner for ownership review.

## Dependency policy

New registry versions must be at least 72 hours old. The [dependency-age verifier](../scripts/verify-dependency-age.ts) checks registry timestamps, integrity and yanked Cargo releases. Missing evidence fails. Local dependencies are rejected; registry packages need lockfile integrity.

```sh
bun scripts/verify-dependency-age.ts --base <reviewed-base-commit>
bun scripts/verify-dependency-age.ts --full
```

Manual workflow runs perform the full age audit; compare a change against its base locally with `--base`. [Dependabot](../.github/dependabot.yml) checks npm, Cargo, GitHub Actions and the pinned zizmor wheel monthly and opens one grouped pull request per ecosystem, with a seven-day cooldown for version updates. CI still applies the 72-hour gate to security updates. Compatible updates stay within the approved version families; major migrations need separate review.

CI uses `bun audit --audit-level=moderate`: moderate, high and critical npm advisories block it. From `src-tauri`, run `cargo deny --locked --config deny.toml check` for advisories, licenses, duplicate versions and dependency sources. [SECURITY](../SECURITY.md#accepted-dependency-exceptions) records accepted exceptions and their rationale. The Cargo policy lives in [deny.toml](../src-tauri/deny.toml).

The live transcription socket uses `tokio-tungstenite` 0.30.0 with default features off and only `handshake` on, so the crate opens no connection and brings no TLS of its own. [transport.rs](../src-tauri/src/providers/live/transport.rs) opens the connection with Tokio and `tokio-rustls`, using the rustls version, `ring` provider and `webpki-roots` certificates that `reqwest` already locks for the HTTP client. `tokio-rustls` and `webpki-roots` are direct dependencies only so that Echo can name them. Update them together with `reqwest`; a test fails when a second version of `rustls`, `tokio-rustls`, `ring` or `webpki-roots` is locked, when the live socket trusts other roots than `webpki-roots`, or when the two clients offer different cipher suites, key exchange groups, signature algorithms or TLS versions. The test does not compare the rest of the TLS handshake. The `log` dependency sets `max_level_info` and `release_max_level_info`, so in every build the `log` macros compile to nothing below Info. The WebSocket library writes the upgrade request, API key included, at trace level and the provider's close reason at debug level, both through these macros. The levels do not cover a crate that calls a logger directly; of the locked crates the socket uses, only `tungstenite` and `tokio-tungstenite` write to `log`, and neither calls a logger directly. An assertion in [lib.rs](../src-tauri/src/lib.rs) stops every build that would allow those levels again. After changing any of these, run `bun scripts/verify-dependency-age.ts --base <reviewed-base-commit>` and, from `src-tauri`, `cargo deny --locked --config deny.toml check`. Every build compiles the socket, and only a [live dictation](architecture.md#live-dictation) opens it. The adapter writes its messages with `base64`, which other dependencies had already locked.

Keep bundled font license and source records with their assets.

## Physical acceptance

Test Recording sounds in a packaged build on each OS. Check the default, volume retention after restart, zero volume and both recording gestures. Compare first and last words and key-to-audio latency with sounds on and off (150 ms p50, 300 ms p95). Check for leakage with headphones, speakers, shared devices and Bluetooth profile changes. Repeat with Voice isolation where available.

Switch routes during playback, unplug headphones and restart immediately after stop. Listen for queued audio in the next capture and check the transcript. Verify start suppression for unverified routes and stop after stream closure for normal, short, silent and automatic stops. Check cancellation, interruption and double-tap repeat. Synthetic tests cannot establish acoustic isolation, hardware buffering or driver behavior.

With synthetic speech and an approved test destination, disconnect the active input during a hold and during hands-free recording. Repeat during stop, after a preview and with Voice isolation enabled. Check that the overlay announces interruption once and the countdown stays quiet. A held shortcut must stay inactive until release. Verify keyboard access to **Recover to History** and **Discard** and focus after each action. Check that changing the system default while callbacks continue leaves recording active.

For Hosted, Parakeet and Apple Speech, verify one recovered History entry after restart, unchanged clipboard and no paste. Check a Local retry, another recording during the countdown and order of previously queued deliveries. Repeat with discard, 60 seconds of inactivity and quit. No new request should start after interruption without recovery. Check that a pending decision delays update installation. Recheck the existing [performance budgets](../scripts/perf-budgets.json) with ordinary dictation.


In a packaged build on each target OS, open Settings > Microphone before granting access. Confirm that listing and refreshing inputs leave the microphone off and show no consent prompt. Test two identically named inputs, restart, reset, denial, no usable default and switching the saved choice during a recording. Unplug the saved input before recording and check for one system default notice. Reconnect it and confirm the next recording uses it. Verify that unplugging during recording never switches the source. Check key-to-audio latency for both System default and a saved input against the [performance budgets](#performance-acceptance).

On Linux, use two same-model USB microphones with distinct serial numbers. Connect them in reverse order and verify one choice per capture endpoint. Select one, then leave only the other connected. Check for the fallback notice and the normal recording light. With both connected again, verify Echo captures from the saved microphone. Check that a USB microphone without a serial number cannot be saved.

Use a packaged build on each target OS. Follow [the product quick start](../README.md#quick-start), then test ordinary speech, tap and hold, immediate re-press, repeated short and long recordings, recording after idle, cancellation during capture and transcription, provider failure and device disconnect. Confirm that each attempt releases the microphone and that the next attempt can acquire it.

Review History, Copy, cancelled and confirmed deletion, clearing and retention. Check Phrasebook add, search and removal, permission recovery and Check key. A valid transcript must remain available if persistence or insertion fails. Test the actual foreground paste targets, held modifiers, concurrent clipboard copies and clipboard managers used for acceptance.

On Apple silicon with both [local helpers](#optional-apple-speech-test-bundle), choose each kind of [local fallback](../README.md#local-fallback) in Transcription > Hosted models. Check the pair in **Next recording**, long language names, keyboard selection and VoiceOver in 760 by 560 and 980 by 760 windows. With a disposable provider account, reject the key and confirm that the dictation finishes locally, the key notice stays and three fallbacks in a row show “Hosted needs attention”. Check that None survives a restart. On an Intel Mac, Windows and Linux, confirm that the card says fallback isn’t available.

[Scribe v3 Live](../README.md#scribe-v3-live) needs the owner's signed Mac build and a real ElevenLabs account, because automated tests reach no provider. Every step below that dictates sends audio and costs money.

1. Inspect the Scribe v3 card, Setup, the switch from Local to Hosted and the notice about the move from Scribe v2, in both themes and in 760 by 560 and 980 by 760 windows. Inspect the overlay at 80 by 80, 380 by 80 and 380 by 210. Check keyboard use of **Scribe mode** with Tab, the arrow keys and Space, visible focus, VoiceOver, contrast and reduced motion.
2. Check that Regular is selected at first, with its rate and without the notice. Choose **Live** and check the Live rate, the notice and the name in **Next recording**. Restart Echo and check that Live stayed.
3. Turn on **Debug log**. Dictate one short word, then for one second, then for more than 25 seconds in two languages, with a pause and a repeated word. The overlay must show listening while it connects, then words that settle and are revised.
4. Confirm the TLS connection and that ElevenLabs accepts the documented fields: model, filler choice, key terms and secondary languages. Repeat with **Keep filler words** on and with another language mode.
5. For each dictation, record the time from stop to paste and the count of unrequested commits in the `live_session` line. No signed build has measured that count yet.
6. Check that History holds one entry named ElevenLabs Scribe v3 Live and that Echo pasted once. Check the double tap, which must send nothing for its two presses, and a local fallback after a lost network.
7. Return to **Regular** and check the rate, the name and one recorded dictation. Compare the billed seconds with the account.

[Nova-3 Live](../README.md#nova-3-live) needs the owner's signed Mac build, because automated tests reach no provider. The first part of this walk sends nothing. The second part is an optional trial that costs money on a real Deepgram account. Record names, counts and times, never keys or what was said. [Live session diagnostics](architecture.md#live-session-diagnostics) explains each field of the `live_session` line.

Before you start, check that the overlay offers no **Retry locally**. A change of mode, model, source or fallback discards every pending Local retry. Finish or dismiss it, or wait until its countdown ends.

Look first. Don't dictate in this part, and don't press **Check key**, which sends a short silent recording to Deepgram. This part leaves the active model as it is.

1. On the Nova-3 card, turn **Share audio for training** off. If you never chose a mode, check that Regular is selected. Echo keeps an earlier choice, so if Live is selected, choose **Regular**. Check the Regular rate and that no notice shows. Then choose **Live** and check the Live rate with its date and the notice. The mode alone doesn't activate Nova-3: **Next recording** names Deepgram Nova-3 Live only if Nova-3 is already the active Hosted model. Restart Echo and check that Live stayed.
2. Change **Scribe mode** and check that each card keeps its own choice, price and notice. Then set **Scribe mode** back.
3. Check **Nova-3 mode** with Tab, the arrow keys, Space, the mouse and VoiceOver, at 760 by 560 and 980 by 760. After a keyboard choice, the selected mode keeps the focus and a visible ring. The ring goes when the focus leaves. A mouse choice must not scroll the page. Repeat with macOS in light and in dark appearance. Echo's dashboard uses Chalk in both. **Choose Live again when you finish**, and check that the card shows the Live rate and notice. Steps 4 to 6 need it.
4. Only if a Hosted model is active: open **Settings > Run setup again** and go on to **Transcription**. Without a saved key, that button asks you to finish setup or add a key. Expand **Set up Hosted with a provider key** and check the name, the price and the Live notice on the Deepgram tile. No training notice may show. Don't select a tile, because that changes the active model.
5. Only if a Local model is active and a Deepgram key is saved: choose **Use model** on the Nova-3 card. Check the name and the Live notice in the dialog, without a training notice. Then choose **Cancel**. While a Hosted model is active, **Use model** switches at once and shows no dialog.
6. Optional: with Live still selected, turn on **Share audio for training** and repeat step 4 or 5, whichever applies. It must show the Live and the training notice together. The switch alone sends nothing. Turn it off again before you go on.
7. To stop here, set **Nova-3 mode** to **Regular** and check that **Share audio for training** is off. The walk is then complete without a dictation. If you leave Live selected, your next dictation with Nova-3 is live and paid.

The paid trial is optional. **Every dictation in it sends audio to Deepgram and can cost money**, also when you cancel it. Speak short, invented text and stop whenever you have seen enough, then go to the finish below.

Some steps below ask for the **Parakeet check**, because after a restart Echo can treat a complete file as unverified. Open **Transcription > Local models** and find the card of the version you need. If it offers **Verify**, choose it and wait. The check passes when the card reads “Installed and verified” and doesn't say “Engine unavailable”. The engine doesn't need to be running. If the check fails, don't download, remove or record anything to make it pass.

Prepare in this order. To skip the trial in one of these three steps, choose your starting model again if you changed it, then do step 7 above.

1. Skip the trial if **Next recording** reads **Choose a model**. Echo no longer offers your saved Hosted model, and choosing another one can delete its saved key. Also skip it unless every Phrasebook term is invented or approved for Deepgram. Echo can send the terms with any dictation, whatever you say.
2. Note your starting model, and its language for Apple Speech. If it isn't Nova-3, check that you can choose it again. A Hosted model must show **Manage key**, a Parakeet version must pass the Parakeet check, and your Apple Speech language must read “Installed”. If yours doesn't, or if no Deepgram key is saved, skip the trial. If you start on a Local model, the trial also makes Nova-3 your saved Hosted model, and this walk can't bring back an earlier one. If the Nova-3 card already says **Active**, go on to the next step. Otherwise choose **Use model** on it and confirm the switch if Echo asks.
3. Note **Local fallback** on the active Nova-3 card before you change it. Only the active Hosted card shows it. If it says “Checking local models…”, wait. If your saved choice is a Parakeet version, do the Parakeet check for it and come back. If the choice is still greyed out in the list, leave it as it is and skip the trial, because you can't choose it again once it is cleared.

Then note your current choices for **Languages**, **Paste after transcription**, **Double tap to paste** and **Debug log**, so that you can put them back, and set this state:

- A working Deepgram key is saved, and the Nova-3 card says **Active**.
- **Nova-3 mode** is **Live**, **Share audio for training** is off and **Local fallback** is **None**.
- **Paste after transcription** is on in Settings. With it off, Echo only copies the text and logs `copy_us` in place of `paste_us`.
- **Double tap to paste** is off in **Settings > Paste**. With it on, two quick presses paste the latest successful transcript in History, which can be private text from before the trial.
- **Debug log** is on in Settings, and the network works.
- An empty scratch document is open that may receive the text.
- **Next recording** reads Deepgram Nova-3 Live → None. If it names anything else, don't dictate.

Check that line again after every restart and every change of model, key, mode or fallback. Click into the scratch document before each dictation and each double tap, and keep it focused until the text arrives. Then go through these checks in order:

1. Dictate one short word, then for one second, then for about 30 seconds. Check the first and the last words, one paste each and one History entry each, named Deepgram Nova-3 Live. During the longest dictation, check the live words in the compact preview. Expand the overlay and check that the recording status and `Deepgram / nova-3-live` replace the preview. The line reads `provider=nova-3-live` and `outcome=completed`, and the Nova-3 card then reads **Key: Valid**. `failed=before_audio` with `http_status=4xx` means that Deepgram refused the connection, for example for a parameter, the key, credit or a rate limit.
2. End one dictation with a phone number and one with a date, and stop at once. Both must be complete and formatted.
3. With English and Spanish as favorites in **Dynamic** mode, switch between them, with pauses inside sentences. No word may be lost or doubled. Record the counts `stale_results`, `unknown_messages` and `schema_errors`. `reason=overlap` means that a final reached back into words that were final already.
4. Speak right up to the stop. `last_final_ms` far below `audio_ms` can mean missing last words. Record `drain_ms`, `ended_by` and [`paste_us - stop_us`](#macos-performance-log-lines). `reason=unfinished` or `reason=drain_timeout` means that the stop needs work.
5. Cancel a dictation while you speak. Nothing is pasted, and the line reads `outcome=canceled`. To test **Double tap to paste**, first check that the latest successful transcript in History is invented text from the trial. If you aren't sure, skip this test. Turn the setting on and double tap once. Echo must paste that transcript again and write no line for the two presses. Turn the setting off before you go on.
6. Turn the network off while you speak. Expect one error, no paste and `failed=after_audio`. Turn the network on again. If **Local fallback** offers a local model, choose it, check that **Next recording** names both models and repeat. Expect one local text and the same field. Turn the network on again. If the overlay offers **Retry locally**, finish or dismiss that retry. Then set **Local fallback** back to **None**.

These extra checks are optional too. They need the same state, so do them before you return to Regular:

- Pause for more than 30 seconds in one dictation, then go on. It must complete. Echo sends the pause as well.
- Speak at once after the key press and stop soon after. Record `queue_peak`. After a stop Echo sends waiting audio without a gap, and how Deepgram's hosted service treats that is unknown. `reason=closed_by_provider` or `reason=disconnected` with `failed=after_audio` and `close_code` would be a sign of trouble.
- Say one of the Phrasebook terms. The dictation must complete. Repeat with **Share audio for training** on only if Deepgram may keep that recording, because Echo cannot recall it. Turn sharing off again afterwards.
- Compare the billed seconds and key terms in Deepgram's console with `audio_ms`, for the dictation with the long pause too. This needs no further dictation.

Testing a refused key is optional and separate. **Never replace a key you need**, because Echo can't restore it. Another Deepgram account doesn't protect the saved key. Use a separate macOS user that has no saved Echo keys, or skip this check. Each macOS user has its own Echo settings and Keychain. Do this test after the checks above:

1. Quit Echo in your usual macOS user and sign in to the separate one. Open the same signed build there and grant the permissions it asks for.
2. Save an invented key on the Nova-3 card and choose **Use model**. Don't press **Check key**, because Echo opens no live connection with a key it knows is refused.
3. Set **Nova-3 mode** to **Live**, turn on **Debug log** and turn off **Double tap to paste**. Check that **Share audio for training** is off, **Local fallback** is **None**, the Phrasebook is empty, the network works and **Next recording** reads Deepgram Nova-3 Live → None.
4. Dictate one invented word, once. Expect no text, `reason=key_refused`, `failed=before_audio` and the key notice on the card. Then choose **Manage key > Remove key** and quit Echo.
5. Go back to your usual macOS user and open Echo. Check that the Nova-3 card says **Active** and **Key: Valid**, as after check 1, and that no key notice shows. If you skipped check 1, the key line can read **Saved · unchecked**, and the key is then unproven. **Active** and **Next recording** don't show that a key works. Then check the rest of the state above again. Don't dictate or press **Check key** only to test the key.

Finish in your usual macOS user:

1. Set **Nova-3 mode** to **Regular** and check that **Share audio for training** is off. Restart Echo and check that **Next recording** names Deepgram Nova-3 without Live.
2. Optional and paid: with **Debug log** still on, **Double tap to paste** still off and the scratch document focused, dictate once more. Check the Regular name in History and that no new `live_session` line appears.
3. After that restart, do the Parakeet check for each version you noted as your fallback or starting model. They can be different versions. Put **Local fallback** back first, while Nova-3 is still active. Then choose your starting model again if it was another one, and check **Next recording**. If you can't choose one of them, stop there and note that it isn't restored. Nova-3 then stays active, and dictating with it costs money. In both cases, put back the other settings you noted. Leave **Nova-3 mode** on **Regular**.

Enable Debug log in Settings before reproducing capture failures. Use the [canonical locations and deletion guidance](../README.md#privacy-and-local-data). Logs must contain lifecycle evidence without audio, transcripts, prompts, keys, clipboard contents or device names and IDs. Enabling diagnostics during an existing capture starts full observation on the next recording.

Measure release-to-paste time on a release build for speech across pauses and sentence continuations. The target of about two seconds for a sixty-second dictation is an acceptance target, not an automated-test guarantee. Record provider, platform, build provenance, observed results and skipped checks. Real microphone acquisition, the macOS Fn event tap, Windows hooks, permission prompts, real provider accounts and OS insertion require host evidence.

### Linux

Run these on the release AppImage and the release `.deb` from [build-linux.sh](#linux-release-packages), on an X11 session and on a Wayland session. Record the distribution, desktop, session type and file with each run.

1. X11: hold Control+Super in a text editor, dictate and confirm the paste lands. Repeat in a terminal and confirm it pastes with Control+Shift+V.
2. Wayland with the user in the `input` group and `ydotool` 1.0 or newer running: hold Control+Super, dictate and confirm the paste lands in a text editor. In a terminal the transcript stays on the clipboard for a manual Control+Shift+V.
3. Wayland without the `input` group: Keybinds shows "Native shortcut unavailable" with the input group hint, and the fallback shortcut records while an Echo window is focused.
4. Clipboard: after a paste with **Restore clipboard after paste** on, Control+V gives back what was copied before.
5. Background mode, with a tray that supports app indicators (on GNOME, the AppIndicator extension): the icon appears, Open Echo shows the dashboard and Quit Echo ends the process.
6. Start Echo at login writes `~/.config/autostart/Echo.desktop`. Sign out and in and confirm Echo starts with background mode on and no dashboard webview until first open, with the overlay running and the indicator showing. Verify first open on WebKitGTK after an AppImage autostart and after a `.deb` autostart—through the indicator's **Open Echo** item and through a second launch—confirming the dashboard builds and focuses with current settings, History and update state while the indicator stays active. Turning the switch off removes the file.
7. AppImage record: start the AppImage from a folder whose name has a space, such as `~/My Apps/`, and turn on **Start Echo at login**. The file's `Exec` line names the AppImage file in double quotes, never a `/tmp/.mount_` path, and signing out and in starts Echo.
8. A `.deb` Echo started from inside another AppImage app, such as a terminal shipped as an AppImage, registers `Exec="/usr/bin/echostt" --launched-at-login`, never that app. Then edit `Echo.desktop` so `Exec` names that other AppImage, leave the switch on and start the `.deb` Echo again: the record names `/usr/bin/echostt` again. With the switch off, or with the file deleted, starting Echo writes no file.
9. Before installing, `dpkg-deb -f Echo-linux-amd64.deb Package` prints `echostt`, `dpkg-deb -f Echo-linux-amd64.deb Depends` lists `libasound2t64 | libasound2`, and the package's desktop entry reads `Name=Echo` and `Exec=echostt`. After `sudo apt install ./Echo-linux-amd64.deb`, the app menu lists Echo under Utility, the dock or taskbar shows Echo's icon, `ldd /usr/bin/echostt` reports no missing library and the ALSA library comes from `libasound2` on Ubuntu 22.04 or `libasound2t64` on Ubuntu 24.04, never `liboss4-salsa-asound2`. On Ubuntu 22.04, where `/bin` links to `/usr/bin`, `dpkg -S /bin/echo` names coreutils (dpkg records coreutils' file only under `/bin`), `/usr/bin/echo --version` reports GNU coreutils, and `dpkg -L echostt` lists neither `/usr/bin/echo` nor `/bin/echo`.
10. Updates, once a release newer than the installed one is marked Latest: start the AppImage and the `.deb` Echo. The sidebar shows "Download Echo v<N+1>", whose tooltip adds "Opens the download page in your browser; download the new AppImage or .deb there to update", the tray menu (with background mode on) reads Open Echo, Download Echo Update, a separator and Quit Echo, and the log shows `update_check outcome=available`. Selecting the button, then the tray item, opens `https://github.com/alegsm/Echo/releases/latest` each time, Echo keeps running and the log shows `update_open outcome=opened`. Run this from the AppImage once with Firefox and once with Chromium as the default browser: the AppImage sets library and data paths into its bundle, Echo removes them for `xdg-open` (see [Linux platform](architecture.md#linux-platform)), and a browser that crashes, or a launcher that prints a library error such as `version 'MOUNT_2_41' not found`, only when started from the AppImage means they reached it. With `xdg-utils` removed, the button reads "Could not open your browser. Download Echo v<N+1> from github.com/alegsm/Echo/releases". Also test a failed tray update open while the dashboard does not exist yet: after a hidden login launch with `xdg-utils` removed so the download page cannot be opened, choose **Download Echo Update** from the indicator and confirm Echo builds and focuses the dashboard showing that failed-open state.

### Background mode

Run these on a packaged build on each OS, started from `/Applications` or a similar folder rather than from Downloads or a disk image, and quit any development build first. The setting names are **Keep Echo running when the dashboard closes** and **Start Echo at login** in Settings > Background. The [architecture note](architecture.md#background-mode) describes the behavior behind each item.

1. Default install: closing the dashboard (the macOS red button, the Windows Close button or Alt+F4) quits Echo. No tray icon shows and no login item exists.
2. Turn on **Keep Echo running when the dashboard closes**. The icon appears at once. Close the dashboard, dictate into another app with the shortcut and confirm the paste lands. Choose **Open Echo** and confirm History shows the dictation. Choose **Quit Echo** and confirm the process ends in Activity Monitor or Task Manager.
3. macOS: close the dashboard and confirm Echo leaves the Dock and Cmd+Tab while the menu bar icon stays (`lsappinfo info -only ApplicationType Echo` reads `UIElement`). Choose **Open Echo** and confirm the Dock icon returns before the dashboard comes to the front with focus (`Foreground`). Repeat the return by starting Echo again. With the dashboard open, Cmd+Q and the Dock icon's Quit each quit Echo completely, menu bar icon included. A click on the menu bar icon opens the menu, and the icon renders in light and dark menu bars.
4. Windows: a left-click on the icon shows the dashboard and a right-click opens the menu. Alt+F4 hides the dashboard. Starting Echo again from the Start menu shows the running dashboard and leaves one process. After a hidden login launch (step 5), verify first open through a left-click on the tray icon, **Open Echo** from the tray menu and a second launch, confirming the dashboard opens without stalling under WebView2, keeps custom decorations and sized taskbar icons, and renders DPI-matched tray artwork. Repeat the second-start check on macOS by running the executable from Terminal. For Linux first-open acceptance, run items 6 and 10 under [Linux](#linux).
5. Turn on **Start Echo at login**. The OS lists Echo (System Settings > General > Login Items on macOS, Task Manager > Startup apps on Windows, `~/.config/autostart/Echo.desktop` on Linux). Sign out and in. With background mode on, Echo starts with no dashboard webview until first open, with the overlay running, the tray icon or Linux indicator showing, and on macOS with no Dock icon; first open builds and focuses the dashboard with current settings, History and update state (confirm first open on Windows WebView2 and Linux WebKitGTK as well as macOS). With background mode off, the dashboard opens at startup as before. An unsigned or ad-hoc macOS build lists a weak name; that is expected.
6. Break the login record, then repair it. On Windows, disable Echo in Task Manager > Startup apps. On macOS, delete `~/Library/LaunchAgents/Echo.plist`. Reopen Settings > Background. The card shows "Not registered with Windows" or "Not registered with macOS" and asks you to turn the switch off and on. Doing so restores the entry and clears the line. Also turn Echo off under System Settings > Allow in the Background on macOS and confirm that no mismatch line appears; this is a known limit.
7. macOS: with **Start Echo at login** on, move `Echo.app` to another folder and start it from there. Sign out and in and confirm the login item still starts Echo from the new location.
8. Windows: uninstall Echo with the NSIS installer while **Start Echo at login** is on. Startup apps no longer lists Echo and the `Echo` value is gone from `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`. Record the installer type, because an MSI uninstall is not covered by this check.
9. Turn both settings off. The icon disappears at once, the OS no longer lists Echo, and on macOS `Echo.plist` is gone. On Windows the `Echo` values under `Run` and `Explorer\StartupApproved\Run` are gone.

### Double tap to repeat

Use synthetic transcripts, a disposable clipboard and scratch text fields in a packaged build. Test Fn, the native chord, a configured shortcut and the fallback where available.

1. Wait more than ten seconds and restart Echo. Turn off automatic paste. Double-tap within 500 ms. Verify a single paste at the current cursor on macOS and Windows, or protected copy only on Linux. Check the compact and expanded two-second notices and polite announcements.
2. Confirm microphone teardown, no new transcription, History entry or Return, and no repeats from holding the second press. Check ordinary hold, hands-free, recording limits and the saved off switch. Measure the first audio against the 150/300 ms p50/p95 budgets.
3. Tap once and speak for more than two seconds, then double-tap. Try a Regular, a Live and a Local model. The preview must go with the second press, and Echo must paste the earlier transcript once, without a new recording, transcription or History entry. Then dictate once more and check that its preview and its text are its own.
4. Finish a hands-free recording with one quick tap. The system microphone indicator must go off at once and the text must arrive once. Compare the time from the tap to the paste with the setting on and off. With it on, about half a second may be added. **Stop** in the overlay and a hold must add nothing. On the fallback shortcut, check that one tap never stops and starts again.
5. Check delivery failures, failed transcriptions with partial speech, deletion, expiry, empty History and pending work. A fresh gesture uses the latest remaining eligible text. A change during a gesture must cancel repeat.
6. On macOS and Windows try a password field, denied access, switching fields in the same window, switching away and back, and changing focus during the paste wait. Check for refusal without fallback copy or injection into the new field.
7. Check clipboard markers, restoration on and off and a competing identical copy during each wait. Verify that the newer copy survives. Linux must leave the deliberate copy available. Confirm the manual Copy button still works separately.

### Updates

Run these with [update-staging.ts](../scripts/update-staging.ts) on macOS and Windows, quitting any other Echo first. The script does not build Linux packages; Linux update checks are item 10 under [Linux](#linux). Echo writes `update_check`, `update_install` and, on Windows and Linux, `update_open` lines to its log (see [locations](../README.md#locations)).

On macOS:

1. Install the printed vN build: move `Echo.app` into `/Applications`. Start it. The sidebar shows an icon button beside `v<N>` named "Update Echo to v<N+1>", and the log shows `update_check outcome=available`.
2. Turn on **Keep Echo running when the dashboard closes**. The tray menu reads Open Echo, Update Echo, a separator and Quit Echo.
3. Select the sidebar button. It shows download progress, then installing, and Echo restarts on vN+1 with no button and one Echo process. The server output shows one download request even if you select the button or the tray item again during the download, and the tray item reads "Updating Echo…" and is disabled.
4. Repeat with a fresh staging run, choosing **Update Echo** from the tray with the dashboard hidden.
5. Start a dictation and request the install before it ends. The button says the install waits for the dictation to end, the paste lands, and the install starts at least 10 seconds after the last capture, job or paste.
6. Serve again with `--tamper` against a vN install and request the install. The button reads "Update failed. Try again", vN keeps running and nothing is installed. Selecting it again starts a new download.
7. Before the first `latest.json` exists, start a release build of the shipped configuration. The log shows `update_check outcome=none`, not `failed`, which proves HTTPS and the redirect chain reach GitHub.

On Windows:

1. Run the printed vN installer and start Echo. The sidebar shows a download icon button beside `v<N>` named "Download Echo v<N+1>", whose tooltip adds "Opens the download page in your browser; run the installer there to update", and the log shows `update_check outcome=available`.
2. Turn on **Keep Echo running when the dashboard closes**. The tray menu reads Open Echo, Download Echo Update, a separator and Quit Echo.
3. Select the sidebar button. The default browser opens `https://github.com/alegsm/Echo/releases/latest`, Echo keeps running on vN with the button unchanged, and the log shows `update_open outcome=opened version=<N+1>`. The server output shows only the `latest.json` request, never the artifact.
4. Hide the dashboard and choose **Download Echo Update** from the tray. The same page opens, the dashboard stays hidden and the log shows another `update_open outcome=opened`.
5. The failed-open path is not checked by hand: Windows 11 offers no practical way to make the shell fail to open an `https` URL, and without a handler ShellExecuteW shows an app picker and reports success. `download_page_opens_only_the_fixed_url` and `notify_loop_walks_from_offer_to_the_download_page_over_loopback` in [updater_tests.rs](../src-tauri/src/services/updater_tests.rs), and the notify test in [dashboard-update.test.ts](../tests/dashboard-update.test.ts), prove the `download_page_failed` state, its label and announcement, the `update_open outcome=failed` line and the retry.
6. Before the first `latest.json` exists, start a release build of the shipped configuration. The log shows `update_check outcome=none`, not `failed`.
7. Scan the release `echo.exe` for the updater plugin, for example with `Select-String -Path echo.exe -Pattern 'tauri-plugin-updater','tauri_plugin_updater','update_install outcome' -SimpleMatch -Encoding ascii`. No line matches.

Record the platform, build provenance and the server output with each run.
