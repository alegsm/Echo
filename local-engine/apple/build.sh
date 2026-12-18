#!/bin/bash
# Only the synthetic build runs. It has no Speech backend.
set -euo pipefail
cd "$(dirname "$0")/../.."
src=local-engine/apple
stage="src-tauri/target/local-engine"
mkdir -p "$stage/apple-tests"
compile() {
  xcrun swiftc -swift-version 6 -warnings-as-errors -O -target arm64-apple-macos26.0 \
    "$src"/{Pipes,Assets,Audio}.swift "$1" -o "$2"
  [[ $(lipo -archs "$2") == arm64 ]]
}

compile "$src/tests/Synthetic.swift" "$stage/apple-tests/synthetic"
python3 "$src/tests/pipes.py"
compile "$src/Speech.swift" "$stage/echo-apple-speech-aarch64-apple-darwin"
