#!/bin/bash
# Build the optional, offline Apple silicon test bundle. Never install or launch it.
set -euo pipefail

fail() {
  printf '%s\n' "$1" >&2
  exit 1
}

if (( $# > 1 )) || [[ $# == 1 && $1 != --helper-only ]]; then
  fail 'Usage: scripts/build-local-macos.sh [--helper-only]'
fi
[[ $(uname -s) == Darwin && $(uname -m) == arm64 ]] || fail 'Requires arm64 macOS.'
[[ ${ECHO_TRANSCRIBE_GIT:-} == /* && -d $ECHO_TRANSCRIBE_GIT ]] ||
  fail 'Set ECHO_TRANSCRIBE_GIT to an absolute local repository directory.'

cd "$(dirname "$0")/.."
stage=src-tauri/target/local-engine
build="$stage/.cmake"
cmake -S local-engine -B "$build" -G 'Unix Makefiles' \
  -DCMAKE_BUILD_TYPE=Release -DCMAKE_OSX_ARCHITECTURES=arm64 \
  -DCMAKE_OSX_DEPLOYMENT_TARGET=13.3 -DBUILD_TESTING=ON -DECHO_ENGINE_FAKE_ONLY=OFF \
  -DECHO_TRANSCRIBE_GIT="$ECHO_TRANSCRIBE_GIT"
cmake --build "$build" --parallel "${CMAKE_BUILD_PARALLEL_LEVEL:-6}"
ctest --test-dir "$build" --output-on-failure

helper="$stage/echo-local-engine-aarch64-apple-darwin"
[[ $(lipo -archs "$build/echo-local-engine") == arm64 ]] || fail 'Unexpected helper architecture.'
install -m 755 "$build/echo-local-engine" "$helper"
if [[ ${1:-} == --helper-only ]]; then
  printf '%s\n' "$helper"
  exit 0
fi

# A separate target keeps Tauri's copied sidecar out of ordinary builds.
export CARGO_TARGET_DIR="$PWD/$stage/cargo"
export CARGO_NET_OFFLINE=true
unset APPLE_SIGNING_IDENTITY APPLE_CERTIFICATE APPLE_CERTIFICATE_PASSWORD
unset APPLE_ID APPLE_PASSWORD APPLE_TEAM_ID APPLE_API_KEY APPLE_API_ISSUER APPLE_API_KEY_PATH
unset TAURI_SIGNING_PRIVATE_KEY TAURI_SIGNING_PRIVATE_KEY_PASSWORD
bun run tauri:build --ci --no-sign --bundles app --target aarch64-apple-darwin \
  --config src-tauri/tauri.local-engine.conf.json -- --locked

app="$CARGO_TARGET_DIR/aarch64-apple-darwin/release/bundle/macos/Echo.app"
sidecar="$app/Contents/MacOS/echo-local-engine"
if [[ ! -x $sidecar ]] || ! cmp -s "$helper" "$sidecar"; then
  fail 'Missing or changed bundled helper.'
fi
for notice in LICENSE.transcribe-cpp THIRD-PARTY-LICENSES.md; do
  cmp -s "local-engine/$notice" "$app/Contents/Resources/local-engine/$notice" ||
    fail 'Missing or changed local engine license.'
done
printf '%s\n' "$app"
