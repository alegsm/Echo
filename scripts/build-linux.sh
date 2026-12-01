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
# rustup-init 1.29.3. The SHA-256 is the content of the .sha256 file beside it in Rust's archive,
# checked on 2026-11-30 against a download. rustup then checks the toolchain it installs against
# the Rust release channel's manifest.
readonly RUSTUP_INIT_URL="https://static.rust-lang.org/rustup/archive/1.29.3/x86_64-unknown-linux-gnu/rustup-init"
readonly RUSTUP_INIT_SHA256="b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55"
# The AppImage tools Tauri CLI 2.12.4 downloads into ~/.cache/tauri, as name, URL and SHA-256.
# Names come from Tauri's crates/tauri-bundler/src/bundle/linux/appimage/linuxdeploy.rs at tag
# tauri-cli-v2.12.4 (LINUXDEPLOY_COMMIT_HASH 07333c6). Tauri checks no hash, reuses any cached
# file and takes the plugin from the `continuous` tag, whose assets upstream rebuilds in place,
# so the script puts these checked copies in the cache and Tauri downloads nothing. AppRun and
# linuxdeploy use Tauri's URLs; each SHA-256 equals GitHub's published digest for the asset,
# checked on 2026-11-30. The plugin comes from the fixed release 1-alpha-20250213-1 instead;
# GitHub lists no digest for that asset, so its SHA-256 is from a download on 2026-12-01.
# A Tauri CLI upgrade needs a re-pin; see docs/development.md, Linux release packages.
readonly TAURI_CLI_VERSION="2.12.4"
readonly APPIMAGE_TOOLS=(
  "AppRun-x86_64 https://github.com/tauri-apps/binary-releases/releases/download/apprun-old/AppRun-x86_64 f30140a43a0a59e46db21bdefdf749b9e9f2c6946e92afabbacf98b8ae73fb4f"
  "linuxdeploy-07333c6-x86_64.AppImage https://github.com/tauri-apps/binary-releases/releases/download/linuxdeploy-07333c6/linuxdeploy-x86_64.AppImage 36a2d7e274d12e1050d0e9ecfe11d339ed54720b2bec464c286d53f8b07f5c62"
  "linuxdeploy-plugin-appimage.AppImage https://github.com/linuxdeploy/linuxdeploy-plugin-appimage/releases/download/1-alpha-20250213-1/linuxdeploy-plugin-appimage-x86_64.AppImage 992d502a248e14ab185448ddf6f6e7d25558cb84d4623c354c3af350c25fccb3"
)
readonly TAURI_CACHE="/root/.cache/tauri"
# The AppImage runtime, the ELF program that becomes the head of Echo's AppImage. The plugin's
# bundled appimagetool would download it unchecked from the `continuous` tag; the script fetches
# the fixed release 20251108 and passes it through LDAI_RUNTIME_FILE. The SHA-256 equals GitHub's
# published digest for the asset, checked on 2026-12-01. The file name has no .AppImage suffix,
# so the Rosetta marker clearing in run_inside never touches it.
readonly APPIMAGE_RUNTIME_URL="https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64"
readonly APPIMAGE_RUNTIME_SHA256="2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d"
readonly APPIMAGE_RUNTIME="$TAURI_CACHE/runtime-x86_64"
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
  remove_outputs || exit 1
  trap 'remove_outputs_on_failure $?' EXIT

  # The container copies the tree without .git, so the commit is stamped here. A failing
  # `git status` must stop the run: read as empty, it would stamp a dirty checkout as clean.
  local commit changes
  commit="$(git -C "$root" rev-parse --short=12 HEAD)" || fail "git rev-parse could not read the checkout's commit."
  changes="$(git -C "$root" status --porcelain)" ||
    fail "git status failed, so the build cannot tell whether the checkout has changes."
  if [ -n "$changes" ]; then
    commit="$commit-dirty"
  fi

  command -v docker >/dev/null 2>&1 || fail "Docker is not installed or not on PATH."
  local docker_error
  docker_error="$(docker info 2>&1 >/dev/null)" ||
    fail "Docker is not running or cannot be reached. Start Docker Desktop or the Docker service. Docker said: $docker_error"

  step "Building Echo for Linux x86_64 from $root at $commit"
  local inside_args=(--inside) uid gid
  uid="$(id -u)"
  gid="$(id -g)"
  if [ "$skip_check" = 1 ]; then
    inside_args+=(--skip-check)
  fi
  docker run --rm --init --platform linux/amd64 \
    -v "$root:/src:ro" \
    -v "$OUT:/out" \
    -v "$VOLUME_PREFIX-target:/target" \
    -v "$VOLUME_PREFIX-cargo:/root/.cargo" \
    -v "$VOLUME_PREFIX-rustup:/root/.rustup" \
    -v "$VOLUME_PREFIX-tauri-cache:$TAURI_CACHE" \
    -e ECHO_BUILD_COMMIT="$commit" \
    -e ECHO_HOST_OWNER="$uid:$gid" \
    "$UBUNTU_IMAGE" bash /src/scripts/build-linux.sh "${inside_args[@]}"

  step "Linux release files"
  (cd "$OUT" && ls -l "$APPIMAGE_ASSET" "$DEB_ASSET")
}

# Removes the two release files and the staging folder from $OUT. Returns non-zero after
# naming each one that is still there, for example because the folder is read-only.
remove_outputs() {
  local path leftover=()
  for path in "${OUT:?}/$STAGING" "$OUT/$APPIMAGE_ASSET" "$OUT/$DEB_ASSET"; do
    if ! rm -rf -- "$path" && { [ -e "$path" ] || [ -L "$path" ]; }; then
      leftover+=("$path")
    fi
  done
  if [ "${#leftover[@]}" -gt 0 ]; then
    printf 'build-linux: could not remove %s\n' "${leftover[@]}" >&2
    echo "build-linux: delete each by hand; the folder must hold only files a successful run built." >&2
    return 1
  fi
}

# The EXIT trap: after a failure, removes what the run left and exits with the failure's status.
remove_outputs_on_failure() {
  local status="$1"
  if [ "$status" -ne 0 ]; then
    remove_outputs || exit "$status"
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
  fetch_pinned "https://github.com/oven-sh/bun/releases/download/bun-v$BUN_VERSION/bun-linux-x64-baseline.zip" \
    "$BUN_ZIP_SHA256" /tmp/bun.zip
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
    fetch_pinned "$RUSTUP_INIT_URL" "$RUSTUP_INIT_SHA256" /tmp/rustup-init
    chmod +x /tmp/rustup-init
    /tmp/rustup-init -y --no-modify-path --profile minimal --default-toolchain none >/dev/null
  fi
  export PATH="/root/.cargo/bin:$PATH"
  rustup toolchain install "$rust_version" --profile minimal --component clippy --component rustfmt

  step "Checking toolchains and installing dependencies"
  bun scripts/verify-toolchain.ts
  bun install --frozen-lockfile
  local tauri_version
  tauri_version="$(bun run tauri --version)"
  [ "$tauri_version" = "tauri-cli $TAURI_CLI_VERSION" ] ||
    fail "the installed Tauri CLI reports '$tauri_version', but the AppImage tool pins were taken for Tauri CLI $TAURI_CLI_VERSION and must be re-pinned (docs/development.md, Linux release packages)."
  step "Installing Tauri's AppImage tools"
  install_appimage_tools
  if [ "$skip_check" = 0 ]; then
    step "Running frontend checks and tests"
    bun run check
    bun test
  fi

  rm -rf "$bundle"
  step "Building the .deb"
  bun run tauri build --ci --bundles deb
  step "Building the AppImage"
  # The plugin hands this file to appimagetool as --runtime-file, for both attempts below.
  export LDAI_RUNTIME_FILE="$APPIMAGE_RUNTIME"
  if ! bun run tauri build --ci --bundles appimage; then
    appimage_tools_refused || fail "the AppImage build failed."
    # Under Rosetta the kernel refuses an AppImage whose ELF header carries the AppImage
    # marker (bytes 8 to 10, 41 49 02). Clearing it in the tools this run checked and put in
    # Tauri's cache lets them run; Echo's own AppImage keeps its marker. A native x86_64 host
    # never gets here.
    step "Clearing the AppImage marker of Tauri's cached tools and building the AppImage again"
    local tool
    for tool in "$TAURI_CACHE"/*.AppImage; do
      printf '\0\0\0' | dd of="$tool" bs=1 seek=8 count=3 conv=notrunc status=none
    done
    bun run tauri build --ci --bundles appimage
  fi

  local deb appimage
  appimage="$(single_file "$bundle/appimage" '*.AppImage')"
  step "Checking that the AppImage starts with the pinned runtime"
  check_appimage_runtime "$appimage"

  step "Renaming the .deb package to $DEB_PACKAGE"
  deb="$(single_file "$bundle/deb" '*.deb')"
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

# Downloads url to file, and fails the run and removes the file unless its SHA-256 is sha256.
fetch_pinned() {
  local url="$1" sha256="$2" file="$3"
  curl --proto '=https' --tlsv1.2 -sSfL -o "$file" "$url" || fail "could not download $url."
  if ! echo "$sha256  $file" | sha256sum -c --quiet -; then
    rm -f "$file"
    fail "$url does not match its pinned SHA-256."
  fi
}

# Empties Tauri's tool cache and puts the pinned AppImage tools and runtime in it, so nothing
# is downloaded during the build and no copy left by an earlier run, such as one patched for
# Rosetta below, is used.
install_appimage_tools() {
  local entry name url sha256
  find "$TAURI_CACHE" -mindepth 1 -delete
  for entry in "${APPIMAGE_TOOLS[@]}"; do
    read -r name url sha256 <<<"$entry"
    fetch_pinned "$url" "$sha256" "$TAURI_CACHE/$name"
    chmod +x "$TAURI_CACHE/$name"
  done
  fetch_pinned "$APPIMAGE_RUNTIME_URL" "$APPIMAGE_RUNTIME_SHA256" "$APPIMAGE_RUNTIME"
}

# Fails the run unless appimage starts with the pinned runtime. appimagetool writes the
# AppImage's MD5 digest, update information and signature into four ELF sections of the
# runtime, so those bytes are zeroed in copies of both heads before they are compared.
check_appimage_runtime() {
  local appimage="$1" size work sections copy name offset length
  size="$(stat -c %s "$APPIMAGE_RUNTIME")"
  work="$(mktemp -d)"
  head -c "$size" "$appimage" >"$work/head"
  cp "$APPIMAGE_RUNTIME" "$work/runtime"
  sections="$(readelf -SW "$APPIMAGE_RUNTIME" | awk '{
    for (i = 1; i <= NF; i++)
      if ($i ~ /^\.(digest_md5|upd_info|sha256_sig|sig_key)$/) print $i, $(i + 3), $(i + 4)
  }')"
  [ "$(wc -l <<<"$sections")" = 4 ] ||
    fail "expected the four appimagetool sections in the pinned runtime, found: ${sections:-none}."
  while read -r name offset length; do
    for copy in "$work/head" "$work/runtime"; do
      dd if=/dev/zero of="$copy" bs=1 seek="$((16#$offset))" count="$((16#$length))" conv=notrunc status=none
    done
  done <<<"$sections"
  cmp -s "$work/head" "$work/runtime" ||
    fail "$appimage does not carry the pinned AppImage runtime ($APPIMAGE_RUNTIME_URL)."
  rm -rf "$work"
}

# True when a cached Tauri AppImage tool cannot run because the kernel refuses its format.
appimage_tools_refused() {
  local tool output refused=1
  for tool in "$TAURI_CACHE"/*.AppImage; do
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
