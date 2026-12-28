#!/usr/bin/env bash
# Regression test: `just build-package` / `packaging/build-all.sh` must not
# report success when they built nothing.
#
# Before this test existed:
#   * `scoop` and `chocolatey` were unknown to build-all.sh, so
#     `just build-scoop` and `just build-chocolatey` printed a warning and
#     exited 0 without writing an artifact.
#   * a misspelt or unknown channel did the same.
#   * a missing nix-build / dpkg-deb / rpmbuild, and even a failed nix-build,
#     were warnings with exit 0.
#
# The test drives the real Justfile and the real packaging scripts against a
# scratch copy of the tree. The recorder binary is a small stand-in
# (CT_RECORDER_BINARY). Channel tools that would compile or pack (nix-build,
# dpkg-deb, rpmbuild, cargo) are stand-ins on PATH. Nothing is compiled.
#
# Wire-up: `just lint` runs this script, beside
# tests/verify-package-no-vacuous-pass.sh.
#
# Portable to Linux and macOS with Bash 3.2. On Windows it needs Git Bash
# (or another bash) and `just`; a host without bash cannot run it.
# Scratch files live under mktemp directories, never under a fixed shared
# name. No sleeps.
#
# Exit codes:
#   0  every assertion held
#   1  an assertion failed (printed to stderr)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
SCRATCH="$(mktemp -d)"
trap 'rm -rf "${SCRATCH}"' EXIT

fail() {
  echo "build-package-no-vacuous-pass: FAIL: $*" >&2
  exit 1
}

for tool in just bash; do
  command -v "${tool}" >/dev/null || fail "${tool} is required to run this test"
done

# Copy a host tool into DEST. Prefer a symlink; fall back to a copy so the
# test still runs as a user who cannot create symlinks (Windows, some
# locked-down hosts).
install_tool() {
  local name="$1" dest="$2" src
  # `command -v echo` reports the builtin (`echo`), which would make a
  # self-referential symlink. `type -P` returns the PATH executable.
  src="$(type -P "${name}")" || return 1
  if ln -s "${src}" "${dest}/${name}" 2>/dev/null; then
    return 0
  fi
  cp "${src}" "${dest}/${name}"
}

write_standin() {
  local path="$1"
  cat >"${path}"
  chmod +x "${path}"
}

# A scratch tree: the real Justfile and a copy of packaging/.
TREE="${SCRATCH}/tree"
mkdir -p "${TREE}"
cp "${REPO_ROOT}/Justfile" "${TREE}/Justfile"
cp -R "${REPO_ROOT}/packaging" "${TREE}/packaging"
rm -rf "${TREE}/packaging/dist"

# Stand-in recorder binary. build-all.sh only checks that the path is a file.
RECORDER="${SCRATCH}/recorder-standin"
printf 'stand-in recorder binary\n' >"${RECORDER}"
chmod +x "${RECORDER}"

# Dummy windows-x86_64 zip: scoop/chocolatey hash the file; they do not
# inspect its contents.
ZIP="${SCRATCH}/windows-x86_64.zip"
printf 'stand-in windows zip\n' >"${ZIP}"

CARGO_MARKER="${SCRATCH}/cargo-was-invoked"

# Host tools the packaging scripts themselves run, plus just.
CORE="${SCRATCH}/core-bin"
mkdir -p "${CORE}"
for tool in just bash sh env echo grep awk xargs head uname mkdir cp ls cat rm \
            dirname sed mktemp chmod mv tr cut wc sort find basename \
            install zip; do
  install_tool "${tool}" "${CORE}" || true
done
# sha256sum is standard on Linux; macOS ships shasum instead. scoop/build.sh
# calls sha256sum, so provide a shim when the host has none.
if command -v sha256sum >/dev/null 2>&1; then
  install_tool sha256sum "${CORE}" || true
elif command -v shasum >/dev/null 2>&1; then
  write_standin "${CORE}/sha256sum" <<'EOF'
#!/bin/sh
exec shasum -a 256 "$@"
EOF
else
  fail "sha256sum or shasum is required to run this test"
fi
# chocolatey/build.sh needs zip. If the host has none, a stand-in writes the
# output path so the script's own "nupkg exists" check can still run.
if ! command -v zip >/dev/null 2>&1; then
  write_standin "${CORE}/zip" <<'EOF'
#!/bin/sh
# zip -qr OUTFILE .
out=""
while [ $# -gt 0 ]; do
  case "$1" in
    -*) shift ;;
    *) out="$1"; shift ;;
  esac
done
[ -n "$out" ] || exit 1
printf 'stand-in nupkg\n' >"$out"
EOF
fi

# cargo must never run: the test always supplies CT_RECORDER_BINARY, and an
# unknown channel must exit before anything is compiled.
write_standin "${CORE}/cargo" <<EOF
#!/bin/sh
echo "cargo stand-in invoked: \$*" >&2
printf 'invoked\n' >"${CARGO_MARKER}"
exit 99
EOF

# Successful stand-ins for the tools that would otherwise compile or pack.
OK_TOOLS="${SCRATCH}/ok-tools"
mkdir -p "${OK_TOOLS}"
write_standin "${OK_TOOLS}/nix-build" <<'EOF'
#!/bin/sh
out=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "-o" ]; then
    out="$arg"
  fi
  prev="$arg"
done
[ -n "$out" ] || exit 1
mkdir -p "$out"
printf 'stand-in nix result\n' >"$out/standin"
exit 0
EOF
write_standin "${OK_TOOLS}/dpkg-deb" <<'EOF'
#!/bin/sh
# dpkg-deb --build [--root-owner-group] STAGE OUT
out=""
for arg in "$@"; do
  out="$arg"
done
[ -n "$out" ] || exit 1
printf 'stand-in deb\n' >"$out"
exit 0
EOF
write_standin "${OK_TOOLS}/rpmbuild" <<'EOF'
#!/bin/sh
topdir=""
target="x86_64"
prev=""
for arg in "$@"; do
  case "$prev" in
    --define)
      case "$arg" in
        _topdir\ *) topdir="${arg#_topdir }" ;;
      esac
      ;;
    --target) target="$arg" ;;
  esac
  prev="$arg"
done
[ -n "$topdir" ] || exit 1
mkdir -p "$topdir/RPMS/$target"
# Name matches packaging/rpm/build.sh's expected output for this recorder.
printf 'stand-in rpm\n' >"$topdir/RPMS/$target/codetracer-cairo-recorder-0.1.0-1.${target}.rpm"
exit 0
EOF
write_standin "${OK_TOOLS}/ruby" <<'EOF'
#!/bin/sh
# ruby -c FILE  — succeed without inspecting, so the test does not need ruby.
exit 0
EOF

# Failing nix-build: the build ran and must be an error, never a warning.
FAIL_NIX="${SCRATCH}/fail-nix"
mkdir -p "${FAIL_NIX}"
write_standin "${FAIL_NIX}/nix-build" <<'EOF'
#!/bin/sh
echo "stand-in nix-build failed" >&2
exit 1
EOF

PATH_OK="${OK_TOOLS}:${CORE}"
PATH_NO_CHANNEL_TOOLS="${CORE}"
PATH_FAIL_NIX="${FAIL_NIX}:${CORE}"

OUT="${SCRATCH}/out"

# run_build <PATH> [VAR=val ...] -- <just args...>
# Runs in the scratch tree. Sets RC. Extra env assignments come before `--`.
run_build() {
  local path="$1"
  shift
  local env_assigns=""
  while [ $# -gt 0 ]; do
    if [ "$1" = "--" ]; then
      shift
      break
    fi
    env_assigns="${env_assigns} $1"
    shift
  done
  rm -f "${CARGO_MARKER}"
  set +e
  # env_assigns is a list of VAR=val words; eval is avoided for Bash 3.2
  # by using env(1). Word-splitting of env_assigns is intentional.
  # shellcheck disable=SC2086
  (cd "${TREE}" && PATH="${path}" env ${env_assigns} \
      just --justfile "${TREE}/Justfile" "$@") >"${OUT}" 2>&1
  RC=$?
  set -e
}

run_all() {
  local path="$1"
  shift
  rm -f "${CARGO_MARKER}"
  set +e
  (cd "${TREE}" && PATH="${path}" env "$@" \
      bash "${TREE}/packaging/build-all.sh") >"${OUT}" 2>&1
  RC=$?
  set -e
}

assert_no_cargo() {
  [ ! -f "${CARGO_MARKER}" ] || {
    cat "${OUT}" >&2
    fail "$1: cargo was invoked (something compiled)"
  }
}

reset_dist() {
  rm -rf "${TREE}/packaging/dist"
}

# --- 1. Unknown / misspelt names exit 2, list known names, compile nothing ---
reset_dist
run_build "${PATH_OK}" CT_RECORDER_BINARY="${RECORDER}" -- build-package bogus
[ "${RC}" -eq 2 ] || { cat "${OUT}" >&2; fail "unknown channel: expected status 2, got ${RC}"; }
grep -q 'homebrew' "${OUT}" || { cat "${OUT}" >&2; fail "unknown channel: known names not listed"; }
grep -q 'scoop' "${OUT}" || { cat "${OUT}" >&2; fail "unknown channel: scoop not listed among known names"; }
grep -q 'chocolatey' "${OUT}" || { cat "${OUT}" >&2; fail "unknown channel: chocolatey not listed among known names"; }
assert_no_cargo "unknown channel"

# Unknown name must fail even when CT_RECORDER_BINARY is unset: validation
# happens before a compile would start.
reset_dist
run_build "${PATH_OK}" -- build-package scooop
[ "${RC}" -eq 2 ] || { cat "${OUT}" >&2; fail "misspelt channel: expected status 2, got ${RC}"; }
assert_no_cargo "misspelt channel without CT_RECORDER_BINARY"
grep -q 'aur' "${OUT}" || { cat "${OUT}" >&2; fail "misspelt channel: known names not listed"; }

# --- 2. scoop and chocolatey actually produce their artifacts ---
reset_dist
run_build "${PATH_OK}" CT_RECORDER_BINARY="${RECORDER}" CT_WINDOWS_ZIP="${ZIP}" -- build-package scoop
[ "${RC}" -eq 0 ] || { cat "${OUT}" >&2; fail "scoop: exited ${RC}"; }
[ -f "${TREE}/packaging/dist/scoop/codetracer-cairo-recorder.json" ] || {
  cat "${OUT}" >&2
  fail "scoop: manifest was not written"
}
grep -q 'REPLACE_AT_PUBLISH_TIME_windows_x86_64' \
  "${TREE}/packaging/dist/scoop/codetracer-cairo-recorder.json" && {
  cat "${OUT}" >&2
  fail "scoop: hash placeholder was left in the manifest"
}
assert_no_cargo "scoop"

reset_dist
run_build "${PATH_OK}" CT_RECORDER_BINARY="${RECORDER}" CT_WINDOWS_ZIP="${ZIP}" -- build-scoop
[ "${RC}" -eq 0 ] || { cat "${OUT}" >&2; fail "build-scoop: exited ${RC}"; }
[ -f "${TREE}/packaging/dist/scoop/codetracer-cairo-recorder.json" ] || {
  cat "${OUT}" >&2
  fail "build-scoop: manifest was not written"
}

reset_dist
run_build "${PATH_OK}" CT_RECORDER_BINARY="${RECORDER}" -- build-package chocolatey
[ "${RC}" -eq 0 ] || { cat "${OUT}" >&2; fail "chocolatey: exited ${RC}"; }
[ -f "${TREE}/packaging/dist/chocolatey/codetracer-cairo-recorder.0.1.0.nupkg" ] || {
  cat "${OUT}" >&2
  fail "chocolatey: .nupkg was not written"
}
assert_no_cargo "chocolatey"

reset_dist
run_build "${PATH_OK}" CT_RECORDER_BINARY="${RECORDER}" -- build-chocolatey
[ "${RC}" -eq 0 ] || { cat "${OUT}" >&2; fail "build-chocolatey: exited ${RC}"; }
[ -f "${TREE}/packaging/dist/chocolatey/codetracer-cairo-recorder.0.1.0.nupkg" ] || {
  cat "${OUT}" >&2
  fail "build-chocolatey: .nupkg was not written"
}

# Named scoop without a zip cannot be built: status other than 0, no artifact.
reset_dist
run_build "${PATH_OK}" CT_RECORDER_BINARY="${RECORDER}" -- build-package scoop
[ "${RC}" -ne 0 ] || { cat "${OUT}" >&2; fail "scoop without zip: exited 0"; }
[ ! -f "${TREE}/packaging/dist/scoop/codetracer-cairo-recorder.json" ] || {
  fail "scoop without zip: wrote a manifest anyway"
}

# --- 3. A named channel that cannot be built is an error ---
reset_dist
run_build "${PATH_NO_CHANNEL_TOOLS}" CT_RECORDER_BINARY="${RECORDER}" -- build-package nix
[ "${RC}" -ne 0 ] || { cat "${OUT}" >&2; fail "named nix without nix-build: exited 0"; }
grep -q 'nix-build' "${OUT}" || { cat "${OUT}" >&2; fail "named nix without nix-build: tool not named"; }

reset_dist
run_build "${PATH_NO_CHANNEL_TOOLS}" CT_RECORDER_BINARY="${RECORDER}" -- build-package deb
[ "${RC}" -ne 0 ] || { cat "${OUT}" >&2; fail "named deb without dpkg-deb: exited 0"; }

reset_dist
run_build "${PATH_NO_CHANNEL_TOOLS}" CT_RECORDER_BINARY="${RECORDER}" -- build-package rpm
[ "${RC}" -ne 0 ] || { cat "${OUT}" >&2; fail "named rpm without rpmbuild: exited 0"; }

# A build that ran and failed is always an error.
reset_dist
run_build "${PATH_FAIL_NIX}" CT_RECORDER_BINARY="${RECORDER}" -- build-package nix
[ "${RC}" -ne 0 ] || { cat "${OUT}" >&2; fail "named nix with failing nix-build: exited 0"; }

# CT_BUILD_STRICT=0: named missing tool may skip, but must not claim success
# as a completed build of that channel without saying it was left out.
reset_dist
run_build "${PATH_NO_CHANNEL_TOOLS}" CT_RECORDER_BINARY="${RECORDER}" CT_BUILD_STRICT=0 -- build-package nix
[ "${RC}" -eq 0 ] || { cat "${OUT}" >&2; fail "named nix CT_BUILD_STRICT=0: exited ${RC}"; }
grep -qiE 'left out|SKIPPED|skip' "${OUT}" || {
  cat "${OUT}" >&2
  fail "named nix CT_BUILD_STRICT=0: skip was not reported"
}

# --- 4. Ordinary named channels still produce the same layout ---
reset_dist
run_build "${PATH_OK}" CT_RECORDER_BINARY="${RECORDER}" -- build-package homebrew
[ "${RC}" -eq 0 ] || { cat "${OUT}" >&2; fail "homebrew: exited ${RC}"; }
[ -f "${TREE}/packaging/dist/homebrew/codetracer-cairo-recorder.rb" ] || {
  fail "homebrew: formula was not copied to packaging/dist/homebrew/"
}

reset_dist
run_build "${PATH_OK}" CT_RECORDER_BINARY="${RECORDER}" -- build-package aur
[ "${RC}" -eq 0 ] || { cat "${OUT}" >&2; fail "aur: exited ${RC}"; }
[ -f "${TREE}/packaging/dist/aur/PKGBUILD" ] || fail "aur: PKGBUILD missing"
[ -f "${TREE}/packaging/dist/aur/.SRCINFO" ] || fail "aur: .SRCINFO missing"

reset_dist
run_build "${PATH_OK}" CT_RECORDER_BINARY="${RECORDER}" -- build-package deb
[ "${RC}" -eq 0 ] || { cat "${OUT}" >&2; fail "deb: exited ${RC}"; }
deb_found=0
for f in "${TREE}/packaging/dist/deb/"*.deb; do
  [ -f "$f" ] && deb_found=1
done
[ "${deb_found}" -eq 1 ] || { cat "${OUT}" >&2; fail "deb: no .deb under packaging/dist/deb/"; }

reset_dist
run_build "${PATH_OK}" CT_RECORDER_BINARY="${RECORDER}" -- build-package nix
[ "${RC}" -eq 0 ] || { cat "${OUT}" >&2; fail "nix with stand-in nix-build: exited ${RC}"; }
[ -e "${TREE}/packaging/dist/nix/result" ] || {
  cat "${OUT}" >&2
  fail "nix: packaging/dist/nix/result was not produced"
}

# --- 5. Unnamed all: default channels stay the same; missing tools warn;
#        last lines name built vs left out; a failed build is still an error ---
reset_dist
run_all "${PATH_OK}" CT_RECORDER_BINARY="${RECORDER}"
[ "${RC}" -eq 0 ] || { cat "${OUT}" >&2; fail "unnamed all with tools: exited ${RC}"; }
[ -f "${TREE}/packaging/dist/homebrew/codetracer-cairo-recorder.rb" ] || fail "unnamed all: homebrew missing"
[ -f "${TREE}/packaging/dist/aur/PKGBUILD" ] || fail "unnamed all: aur missing"
[ -e "${TREE}/packaging/dist/nix/result" ] || fail "unnamed all: nix missing"
deb_found=0
for f in "${TREE}/packaging/dist/deb/"*.deb; do
  [ -f "$f" ] && deb_found=1
done
[ "${deb_found}" -eq 1 ] || fail "unnamed all: deb missing"
# Default set must not start building scoop/chocolatey.
[ ! -d "${TREE}/packaging/dist/scoop" ] || fail "unnamed all: scoop was built (default channels changed)"
[ ! -d "${TREE}/packaging/dist/chocolatey" ] || fail "unnamed all: chocolatey was built (default channels changed)"
assert_no_cargo "unnamed all"

reset_dist
run_all "${PATH_NO_CHANNEL_TOOLS}" CT_RECORDER_BINARY="${RECORDER}"
[ "${RC}" -eq 0 ] || { cat "${OUT}" >&2; fail "unnamed all without channel tools: exited ${RC}"; }
# homebrew and aur need no extra tool, so they must still be built.
[ -f "${TREE}/packaging/dist/homebrew/codetracer-cairo-recorder.rb" ] || {
  cat "${OUT}" >&2
  fail "unnamed all without tools: homebrew was not built"
}
[ -f "${TREE}/packaging/dist/aur/PKGBUILD" ] || {
  cat "${OUT}" >&2
  fail "unnamed all without tools: aur was not built"
}
# Last lines must say which channels were built and which were left out.
tail_out="$(tail -n 8 "${OUT}")"
echo "${tail_out}" | grep -qi 'built' || {
  cat "${OUT}" >&2
  fail "unnamed all without tools: last lines do not say which channels were built"
}
echo "${tail_out}" | grep -qiE 'left out|skipped' || {
  cat "${OUT}" >&2
  fail "unnamed all without tools: last lines do not say which channels were left out"
}
echo "${tail_out}" | grep -q 'nix' || {
  cat "${OUT}" >&2
  fail "unnamed all without tools: left-out list does not name nix"
}

reset_dist
run_all "${PATH_FAIL_NIX}" CT_RECORDER_BINARY="${RECORDER}"
[ "${RC}" -ne 0 ] || { cat "${OUT}" >&2; fail "unnamed all with failing nix-build: exited 0"; }

echo "build-package-no-vacuous-pass: all checks passed"
