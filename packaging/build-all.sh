#!/usr/bin/env bash
#
# Build OS-packaging channels for codetracer-cairo-recorder.
#
# Output:
#   packaging/dist/<channel>/<artifact>
#
# Channels:
#   homebrew    → no local build; just a sanity check (formula validity)
#   nix         → nix-build packaging/nix/default.nix --arg srcOverride ./.
#   aur         → no local build; PKGBUILD is consumed by makepkg on Arch
#   deb         → packaging/deb/build.sh -> .deb
#   rpm         → packaging/rpm/build.sh -> .rpm
#   scoop       → packaging/scoop/build.sh -> <recorder>.json
#   chocolatey  → packaging/chocolatey/build.sh -> .nupkg
#
# When CT_PACKAGING_CHANNELS is unset the default set is built:
#   homebrew,nix,aur,deb,rpm
# scoop and chocolatey are built only when named.
#
# Required env (optional):
#   CT_RECORDER_BINARY  Pre-built binary path. If unset, the script
#                       runs `cargo build --release` to produce one.
#   CT_PACKAGING_CHANNELS  Comma-separated list to limit which
#                       channels to build (default: homebrew,nix,aur,deb,rpm).
#   CT_WINDOWS_ZIP      Pre-built windows-x86_64 zip. Required to build
#                       scoop (the manifest hash is computed from it).
#                       Optional for chocolatey: omitted, the SHA
#                       placeholder is left in place.
#   CT_BUILD_STRICT     When a channel is named, a missing tool fails the
#                       build (default). CT_BUILD_STRICT=0 turns that into
#                       a warning and lists the channel as left out.
#                       When no channel is named, a missing tool is a
#                       warning unless CT_BUILD_STRICT=1.
#                       A build that ran and failed is always an error.
#                       An unknown channel name exits 2 before compiling.

set -euo pipefail

REPO_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
PKG_ROOT="$REPO_ROOT/packaging"
DIST="$PKG_ROOT/dist"

KNOWN_CHANNELS="homebrew nix aur deb rpm scoop chocolatey"
DEFAULT_CHANNELS="homebrew,nix,aur,deb,rpm"

is_known_channel() {
  case "$1" in
    homebrew|nix|aur|deb|rpm|scoop|chocolatey) return 0 ;;
    *) return 1 ;;
  esac
}

# Determine which channels to build, and whether the caller named them.
# Unset CT_PACKAGING_CHANNELS selects the default set; an explicit empty
# string (e.g. `just build-package ""`) is a named empty channel and exits 2.
NAMED=0
if [[ -n "${CT_PACKAGING_CHANNELS+x}" ]]; then
  CHANNELS="$CT_PACKAGING_CHANNELS"
  NAMED=1
else
  CHANNELS="$DEFAULT_CHANNELS"
fi

# Reject unknown or empty names before compiling or touching dist, and
# deduplicate repeated channel names while preserving their first position.
IFS=',' read -ra CHANNEL_ARRAY <<< "${CHANNELS},"
UNIQUE_CHANNELS=()
SEEN_CHANNELS=" "
for ch in "${CHANNEL_ARRAY[@]}"; do
  if ! is_known_channel "$ch"; then
    echo "::error::unknown channel '$ch'" >&2
    echo "known channels: $KNOWN_CHANNELS" >&2
    exit 2
  fi
  case "$SEEN_CHANNELS" in
    *" $ch "*) ;;
    *)
      SEEN_CHANNELS="${SEEN_CHANNELS}${ch} "
      UNIQUE_CHANNELS+=("$ch")
      ;;
  esac
done

mkdir -p "$DIST"

# Parse the recorder name + version straight out of the metadata so
# this script stays generic (works for any recorder when copied).
RECORDER_NAME="$(grep -E '^\s*name:' "$PKG_ROOT/recorder-metadata.yml" \
  | head -n1 | awk -F: '{print $2}' | xargs)"
VERSION="$(grep -E '^\s*version:' "$PKG_ROOT/recorder-metadata.yml" \
  | head -n1 | awk -F: '{print $2}' | xargs)"
BINARY_NAME="$(grep -E '^\s*binary-name:' "$PKG_ROOT/recorder-metadata.yml" \
  | head -n1 | awk -F: '{print $2}' | xargs)"

# Sanity-print parsed metadata so a failed run leaves a breadcrumb.
echo "[m11] recorder=$RECORDER_NAME version=$VERSION binary=$BINARY_NAME"

# Strict when a channel was named, unless CT_BUILD_STRICT=0.
# Lenient when building the default set, unless CT_BUILD_STRICT=1.
# Same `!= 0` switch style as CT_VERIFY_STRICT in the Justfile.
if [[ -n "${CT_BUILD_STRICT:-}" ]]; then
  if [[ "${CT_BUILD_STRICT}" != "0" ]]; then
    STRICT=1
  else
    STRICT=0
  fi
elif [[ "$NAMED" -eq 1 ]]; then
  STRICT=1
else
  STRICT=0
fi

BUILT=""
LEFT_OUT=""

record_built() {
  if [[ -n "$BUILT" ]]; then
    BUILT="$BUILT $1"
  else
    BUILT="$1"
  fi
}

record_left_out() {
  if [[ -n "$LEFT_OUT" ]]; then
    LEFT_OUT="$LEFT_OUT $1"
  else
    LEFT_OUT="$1"
  fi
}

# A named channel that cannot be built is an error. On the default
# (unnamed) set a missing tool may stay a warning.
cannot_build() {
  local ch="$1"
  local why="$2"
  if [[ "$STRICT" -eq 1 ]]; then
    echo "::error::${ch}: ${why} (set CT_BUILD_STRICT=0 to skip)" >&2
    exit 1
  fi
  echo "::warning::${ch}: ${why} — skipping"
  record_left_out "$ch"
  return 0
}

# Check scoop's required windows zip before compiling anything with cargo.
if [[ "$STRICT" -eq 1 ]]; then
  for ch in "${UNIQUE_CHANNELS[@]}"; do
    if [[ "$ch" == "scoop" ]]; then
      if [[ -z "${CT_WINDOWS_ZIP:-}" || ! -f "${CT_WINDOWS_ZIP:-}" ]]; then
        cannot_build scoop "windows-x86_64 zip not found (set CT_WINDOWS_ZIP)"
      fi
      if ! command -v sha256sum >/dev/null 2>&1; then
        cannot_build scoop "sha256sum not on PATH"
      fi
    fi
  done
fi

# --- Locate / build the recorder binary on demand ---------------------

ensure_recorder_binary() {
  if [[ -z "${CT_RECORDER_BINARY:-}" ]]; then
    echo "[m11] CT_RECORDER_BINARY unset — running cargo build --release"
    (cd "$REPO_ROOT" && cargo build --release --locked --bin "$BINARY_NAME")
    CT_RECORDER_BINARY="$REPO_ROOT/target/release/$BINARY_NAME"
  fi
  if [[ ! -f "$CT_RECORDER_BINARY" ]]; then
    echo "::error::recorder binary not found at $CT_RECORDER_BINARY" >&2
    exit 1
  fi
}

ARCH_DEB="amd64"
ARCH_RPM="x86_64"
case "$(uname -m)" in
  aarch64|arm64)
    ARCH_DEB="arm64"
    ARCH_RPM="aarch64"
    ;;
esac

# --- Per-channel build steps ------------------------------------------

build_homebrew() {
  echo "[m11] homebrew: validating formula syntax"
  if command -v ruby >/dev/null 2>&1; then
    ruby -c "$PKG_ROOT/homebrew/$RECORDER_NAME.rb"
  else
    echo "[m11] ruby not on PATH — skipping syntax check"
  fi
  mkdir -p "$DIST/homebrew"
  cp "$PKG_ROOT/homebrew/$RECORDER_NAME.rb" "$DIST/homebrew/"
  record_built homebrew
}

build_nix() {
  echo "[m11] nix: nix-build packaging/nix/default.nix"
  if ! command -v nix-build >/dev/null 2>&1; then
    cannot_build nix "nix-build not on PATH"
    return 0
  fi
  mkdir -p "$DIST/nix"
  (cd "$REPO_ROOT" && \
    nix-build packaging/nix/default.nix \
      --arg srcOverride ./. \
      --argstr version "$VERSION" \
      -o "$DIST/nix/result")
  record_built nix
}

build_aur() {
  echo "[m11] aur: copying PKGBUILD + .SRCINFO into dist"
  mkdir -p "$DIST/aur"
  cp "$PKG_ROOT/aur/PKGBUILD"  "$DIST/aur/"
  cp "$PKG_ROOT/aur/.SRCINFO"  "$DIST/aur/"
  record_built aur
}

build_deb() {
  echo "[m11] deb: dpkg-deb --build"
  if ! command -v dpkg-deb >/dev/null 2>&1; then
    cannot_build deb "dpkg-deb not on PATH"
    return 0
  fi
  ensure_recorder_binary
  mkdir -p "$DIST/deb"
  bash "$PKG_ROOT/deb/build.sh" \
    "$PKG_ROOT/deb" \
    "$CT_RECORDER_BINARY" \
    "$DIST/deb" \
    "$RECORDER_NAME" \
    "$VERSION" \
    "$BINARY_NAME" \
    "$ARCH_DEB"
  record_built deb
}

build_rpm() {
  echo "[m11] rpm: rpmbuild -bb"
  if ! command -v rpmbuild >/dev/null 2>&1; then
    cannot_build rpm "rpmbuild not on PATH"
    return 0
  fi
  ensure_recorder_binary
  mkdir -p "$DIST/rpm"
  bash "$PKG_ROOT/rpm/build.sh" \
    "$PKG_ROOT/rpm" \
    "$CT_RECORDER_BINARY" \
    "$DIST/rpm" \
    "$RECORDER_NAME" \
    "$VERSION" \
    "$BINARY_NAME" \
    "$ARCH_RPM"
  record_built rpm
}

build_scoop() {
  echo "[m11] scoop: packaging/scoop/build.sh"
  local zip="${CT_WINDOWS_ZIP:-}"
  if [[ -z "$zip" || ! -f "$zip" ]]; then
    cannot_build scoop "windows-x86_64 zip not found (set CT_WINDOWS_ZIP)"
    return 0
  fi
  if ! command -v sha256sum >/dev/null 2>&1; then
    cannot_build scoop "sha256sum not on PATH"
    return 0
  fi
  mkdir -p "$DIST/scoop"
  bash "$PKG_ROOT/scoop/build.sh" \
    "$PKG_ROOT/scoop" \
    "$zip" \
    "$DIST/scoop" \
    "$RECORDER_NAME"
  record_built scoop
}

build_chocolatey() {
  echo "[m11] chocolatey: packaging/chocolatey/build.sh"
  local zip="-"
  if [[ -n "${CT_WINDOWS_ZIP:-}" ]]; then
    if [[ ! -f "$CT_WINDOWS_ZIP" ]]; then
      cannot_build chocolatey "windows-x86_64 zip not found at $CT_WINDOWS_ZIP"
      return 0
    fi
    zip="$CT_WINDOWS_ZIP"
    if ! command -v sha256sum >/dev/null 2>&1; then
      cannot_build chocolatey "sha256sum not on PATH"
      return 0
    fi
  fi
  if ! command -v choco >/dev/null 2>&1 \
      && ! command -v nuget >/dev/null 2>&1 \
      && ! command -v zip >/dev/null 2>&1; then
    cannot_build chocolatey "choco, nuget and zip are all missing from PATH"
    return 0
  fi
  mkdir -p "$DIST/chocolatey"
  bash "$PKG_ROOT/chocolatey/build.sh" \
    "$PKG_ROOT/chocolatey" \
    "$zip" \
    "$DIST/chocolatey" \
    "$RECORDER_NAME" \
    "$VERSION"
  record_built chocolatey
}

for ch in "${UNIQUE_CHANNELS[@]}"; do
  case "$ch" in
    homebrew)    build_homebrew    ;;
    nix)         build_nix         ;;
    aur)         build_aur         ;;
    deb)         build_deb         ;;
    rpm)         build_rpm         ;;
    scoop)       build_scoop       ;;
    chocolatey)  build_chocolatey  ;;
  esac
done

echo "[m11] done — artifacts under $DIST"
ls -R "$DIST"
echo "[m11] built: ${BUILT:-none}"
echo "[m11] left out: ${LEFT_OUT:-none}"
