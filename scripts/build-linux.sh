#!/usr/bin/env bash
# Builds Echo's two Linux release files, Echo-linux-x86_64.AppImage and Echo-linux-amd64.deb,
# in a pinned Ubuntu 22.04 x86_64 container, and puts them in src-tauri/target/linux-release/.
# It runs on an Apple Silicon Mac with Docker Desktop (x86_64 through Rosetta) or on an x86_64
# Linux host with Docker. It needs no signing key: Linux copies only open the releases page to
# update, so no updater artifact or signature is made. docs/development.md explains the steps.
#
#   scripts/build-linux.sh [--skip-check]
#
# --skip-check skips `bun run check` and `bun test`; avoid it for release builds.
# On the host the script checks Docker, stamps the checkout's commit and runs itself with
# --inside in the container. The checkout is mounted read-only; build caches live in named
# Docker volumes (echo-linux-build-*), so a second run rebuilds only what changed.
set -euo pipefail

# ubuntu:22.04 (glibc 2.35, the oldest glibc an Echo AppImage runs on). Multi-platform index
# digest resolved with `docker buildx imagetools inspect ubuntu:22.04` on 2026-11-30.
readonly UBUNTU_IMAGE="ubuntu:22.04@sha256:b000e69a50ff940390233025e7a337fb8469b509e2334fa4d018ac30f3e18cdb"
# Bun's baseline x64 build, which needs no AVX2 (Rosetta's CPU flags vary). The SHA-256 is the
# bun-linux-x64-baseline.zip line of
# https://github.com/oven-sh/bun/releases/download/bun-v1.4.4/SHASUMS256.txt, checked on
# 2026-11-30 against a download. scripts/verify-toolchain.ts checks it matches package.json.
readonly BUN_VERSION="1.4.4"
readonly BUN_ZIP_SHA256="e0446eb55995772eb9894bebae9a6be368d985a8b9271ee124486f9946eedd76"
readonly APPIMAGE_ASSET="Echo-linux-x86_64.AppImage"
readonly DEB_ASSET="Echo-linux-amd64.deb"
# Tauri names the package after productName ("echo"), which is too generic and would claim the
# coreutils command's name; the release package is renamed.
readonly DEB_PACKAGE="echostt"
readonly STAGING=".staging"
readonly VOLUME_PREFIX="echo-linux-build"

fail() {
  echo "build-linux: $*" >&2
  exit 1
}

step() {
  printf '\n==> %s\n' "$*"
}

run_on_host() {
  local skip_check="$1"
  local script_dir root
  script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
  root="$(git -C "$script_dir" rev-parse --show-toplevel)" || fail "run this script from an Echo checkout."
  OUT="$root/src-tauri/target/linux-release"

  # Files from an earlier run are removed first, and again on any failure, so the folder
  # never holds a release file this run did not build.
  mkdir -p "$OUT"
  remove_outputs
  trap 'remove_outputs_on_failure $?' EXIT

  command -v docker >/dev/null 2>&1 || fail "Docker is not installed or not on PATH."
  docker info >/dev/null 2>&1 || fail "Docker is not running. Start Docker Desktop or the Docker service."

  # The container copies the tree without .git, so the commit is stamped here.
  local commit
  commit="$(git -C "$root" rev-parse --short=12 HEAD)"
  if [ -n "$(git -C "$root" status --porcelain)" ]; then
    commit="$commit-dirty"
  fi

  step "Building Echo for Linux x86_64 from $root at $commit"
  local inside_args=(--inside)
  if [ "$skip_check" = 1 ]; then
    inside_args+=(--skip-check)
  fi
  docker run --rm --init --platform linux/amd64 \
    -v "$root:/src:ro" \
    -v "$OUT:/out" \
    -v "$VOLUME_PREFIX-target:/target" \
    -v "$VOLUME_PREFIX-cargo:/root/.cargo" \
    -v "$VOLUME_PREFIX-rustup:/root/.rustup" \
    -v "$VOLUME_PREFIX-tauri-cache:/root/.cache/tauri" \
    -e ECHO_BUILD_COMMIT="$commit" \
    -e ECHO_HOST_OWNER="$(id -u):$(id -g)" \
    "$UBUNTU_IMAGE" bash /src/scripts/build-linux.sh "${inside_args[@]}"

  step "Linux release files"
  (cd "$OUT" && ls -l "$APPIMAGE_ASSET" "$DEB_ASSET")
}

remove_outputs() {
  rm -rf "${OUT:?}/$STAGING" 2>/dev/null || true
  rm -f "$OUT/$APPIMAGE_ASSET" "$OUT/$DEB_ASSET" 2>/dev/null || true
}

remove_outputs_on_failure() {
  if [ "$1" -ne 0 ]; then
    remove_outputs
  fi
}

run_inside() {
  local skip_check="$1"
  export DEBIAN_FRONTEND=noninteractive CI=true CARGO_TARGET_DIR=/target
  # The AppImage tools run without FUSE, which containers lack.
  export APPIMAGE_EXTRACT_AND_RUN=1
  local started bundle=/target/release/bundle staging="/out/$STAGING"
  started="$(mktemp)"
  trap 'remove_staging_on_failure $?' EXIT

  step "Installing build packages"
  apt-get update -qq
  apt-get install -y -qq --no-install-recommends ca-certificates curl unzip file wget xdg-utils git \
    build-essential libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev \
    libasound2-dev libdbus-1-dev libssl-dev pkg-config >/dev/null

  step "Installing Bun $BUN_VERSION"
  curl --proto '=https' --tlsv1.2 -sSfL -o /tmp/bun.zip \
    "https://github.com/oven-sh/bun/releases/download/bun-v$BUN_VERSION/bun-linux-x64-baseline.zip"
  echo "$BUN_ZIP_SHA256  /tmp/bun.zip" | sha256sum -c --quiet - || fail "the Bun download does not match its pinned SHA-256."
  unzip -q -o /tmp/bun.zip -d /opt
  ln -sf /opt/bun-linux-x64-baseline/bun /usr/local/bin/bun

  step "Copying the checkout"
  rm -rf /work && mkdir /work
  tar -C /src --exclude=./.git --exclude=./node_modules --exclude=./build --exclude=./.svelte-kit \
    --exclude=./src-tauri/target -cf - . | tar -C /work --no-same-owner -xf -
  cd /work

  step "Installing Rust"
  local rust_version
  rust_version="$(sed -n 's/^channel = "\(.*\)"$/\1/p' rust-toolchain.toml)"
  if [ ! -x /root/.cargo/bin/rustup ]; then
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs |
      sh -s -- -y --no-modify-path --profile minimal --default-toolchain none >/dev/null
  fi
  export PATH="/root/.cargo/bin:$PATH"
  rustup toolchain install "$rust_version" --profile minimal --component clippy --component rustfmt

  step "Checking toolchains and installing dependencies"
  bun scripts/verify-toolchain.ts
  bun install --frozen-lockfile
  if [ "$skip_check" = 0 ]; then
    step "Running frontend checks and tests"
    bun run check
    bun test
  fi

  rm -rf "$bundle"
  step "Building the .deb"
  bun run tauri build --ci --bundles deb
  step "Building the AppImage"
  if ! bun run tauri build --ci --bundles appimage; then
    appimage_tools_refused || fail "the AppImage build failed."
    # Under Rosetta the kernel refuses an AppImage whose ELF header carries the AppImage
    # marker (bytes 8 to 10, 41 49 02). Clearing it in Tauri's cached bundling tools lets them
    # run; Echo's own AppImage keeps its marker. A native x86_64 host never gets here.
    step "Clearing the AppImage marker of Tauri's cached tools and building the AppImage again"
    local tool
    for tool in /root/.cache/tauri/*.AppImage; do
      printf '\0\0\0' | dd of="$tool" bs=1 seek=8 count=3 conv=notrunc status=none
    done
    bun run tauri build --ci --bundles appimage
  fi

  step "Renaming the .deb package to $DEB_PACKAGE"
  local deb appimage
  deb="$(single_file "$bundle/deb" '*.deb')"
  appimage="$(single_file "$bundle/appimage" '*.AppImage')"
  rm -rf "$staging" && mkdir -p "$staging/deb"
  dpkg-deb -R "$deb" "$staging/deb"
  local control="$staging/deb/DEBIAN/control"
  [ "$(grep -c '^Package: echo$' "$control")" = 1 ] || fail "expected one 'Package: echo' line in $deb's control file."
  sed -i "s/^Package: echo\$/Package: $DEB_PACKAGE/" "$control"
  # gzip, because the xz or zstd Tauri may choose is unreadable by older dpkg.
  dpkg-deb --root-owner-group -Zgzip --build "$staging/deb" "$staging/$DEB_ASSET" >/dev/null
  cp "$appimage" "$staging/$APPIMAGE_ASSET"

  # Both bundles must come from this run, never from a warm cache's earlier version.
  local built
  for built in "$deb" "$appimage"; do
    [ "$built" -nt "$started" ] || fail "$built is older than this run."
  done
  chown "$ECHO_HOST_OWNER" "$staging/$DEB_ASSET" "$staging/$APPIMAGE_ASSET"
  mv "$staging/$DEB_ASSET" "$staging/$APPIMAGE_ASSET" /out/
  rm -rf "$staging"
}

remove_staging_on_failure() {
  if [ "$1" -ne 0 ]; then
    rm -rf "/out/$STAGING"
  fi
}

# True when a cached Tauri AppImage tool cannot run because the kernel refuses its format.
appimage_tools_refused() {
  local tool output refused=1
  for tool in /root/.cache/tauri/*.AppImage; do
    [ -f "$tool" ] || continue
    if ! output="$("$tool" --appimage-version 2>&1)" && grep -q 'Exec format error' <<<"$output"; then
      echo "$tool: $output" >&2
      refused=0
    fi
  done
  return "$refused"
}

# Prints the one file matching pattern in directory, and fails on none or several.
single_file() {
  local found
  mapfile -t found < <(find "$1" -maxdepth 1 -type f -name "$2")
  [ "${#found[@]}" = 1 ] || fail "expected one $2 in $1, found ${#found[@]}."
  echo "${found[0]}"
}

main() {
  local inside=0 skip_check=0 argument
  for argument in "$@"; do
    case "$argument" in
      --inside) inside=1 ;;
      --skip-check) skip_check=1 ;;
      *) fail "unknown argument $argument. Usage: scripts/build-linux.sh [--skip-check]" ;;
    esac
  done
  if [ "$inside" = 1 ]; then
    run_inside "$skip_check"
  else
    run_on_host "$skip_check"
  fi
}

main "$@"
