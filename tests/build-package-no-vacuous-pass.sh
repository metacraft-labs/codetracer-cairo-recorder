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

# Read the version from packaging/recorder-metadata.yml so version bumps do
# not break the test.
VERSION="$(grep -E '^\s*version:' "${TREE}/packaging/recorder-metadata.yml" \
  | head -n1 | awk -F: '{print $2}' | xargs)"
[ -n "${VERSION}" ] || fail "could not read version from packaging/recorder-metadata.yml"

# Stand-in recorder binary. build-all.sh only checks that the path is a file.
RECORDER="${SCRATCH}/recorder-standin"
printf 'stand-in recorder binary\n' >"${RECORDER}"
chmod +x "${RECORDER}"

# Dummy windows-x86_64 zip: scoop/chocolatey hash the file; they do not
# inspect its contents.
ZIP="${SCRATCH}/windows-x86_64.zip"
printf 'stand-in windows zip\n' >"${ZIP}"

CARGO_MARKER="${SCRATCH}/cargo-was-invoked"
NIX_COUNT_FILE="${SCRATCH}/nix-build-calls"

# Host tools the packaging scripts themselves run, plus just.
# Never copy nix-build, cargo, rpmbuild, dpkg-deb, choco, nuget or ruby from
# the host PATH so no real build/packaging tool can start from this test.
CORE="${SCRATCH}/core-bin"
mkdir -p "${CORE}"
for tool in just bash sh env echo grep awk xargs head tail uname mkdir cp ls \
            cat rm dirname sed mktemp chmod mv tr cut wc sort find basename \
            install zip; do
  install_tool "${tool}" "${CORE}" || true
done
# sha256sum is standard on Linux; macOS ships shasum instead. scoop/build.sh
# calls sha256sum, so provide a shim when the host has none.
if command -v sha256sum >/dev/null 2>&1; then
  install_tool sha256sum "${CORE}" || true
elif command -v shasum >/dev/null 2>&1; then
  # The channels run with a restricted PATH: call shasum by its full path.
  write_standin "${CORE}/sha256sum" <<EOF
#!/bin/sh
exec "$(command -v shasum)" -a 256 "\$@"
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
    *) out="$1"; break ;;
  esac
done
[ -n "$out" ] || exit 1
printf 'stand-in nupkg\n' >"$out"
EOF
fi

# cargo must never run: the test always supplies CT_RECORDER_BINARY where a
# binary is needed, and invalid/missing-prereq requests must exit before
# anything is compiled.
write_standin "${CORE}/cargo" <<EOF
#!/bin/sh
echo "cargo stand-in invoked: \$*" >&2
printf 'invoked\n' >"${CARGO_MARKER}"
exit 99
EOF

# Successful stand-ins for the tools that would otherwise compile or pack.
OK_TOOLS="${SCRATCH}/ok-tools"
mkdir -p "${OK_TOOLS}"
write_standin "${OK_TOOLS}/nix-build" <<EOF
#!/bin/sh
printf '1\n' >>"${NIX_COUNT_FILE}"
out=""
prev=""
for arg in "\$@"; do
  if [ "\$prev" = "-o" ]; then
    out="\$arg"
  fi
  prev="\$arg"
done
[ -n "\$out" ] || exit 1
mkdir -p "\$out"
printf 'stand-in nix result\n' >"\$out/standin"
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
write_standin "${OK_TOOLS}/rpmbuild" <<EOF
#!/bin/sh
topdir=""
target="x86_64"
prev=""
for arg in "\$@"; do
  case "\$prev" in
    --define)
      case "\$arg" in
        _topdir\ *) topdir="\${arg#_topdir }" ;;
      esac
      ;;
    --target) target="\$arg" ;;
  esac
  prev="\$arg"
done
[ -n "\$topdir" ] || exit 1
mkdir -p "\$topdir/RPMS/\$target"
# Name matches packaging/rpm/build.sh's expected output for this recorder.
printf 'stand-in rpm\n' >"\$topdir/RPMS/\$target/codetracer-cairo-recorder-${VERSION}-1.\${target}.rpm"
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
# Runs in the scratch tree with a clean packaging environment. Sets RC.
run_build() {
  local path="$1"
  shift
  local env_args=()
  while [ $# -gt 0 ]; do
    if [ "$1" = "--" ]; then
      shift
      break
    fi
    env_args+=("$1")
    shift
  done
  rm -f "${CARGO_MARKER}" "${NIX_COUNT_FILE}"
  set +e
  (
    cd "${TREE}"
    unset CT_BUILD_STRICT CT_PACKAGING_CHANNELS CT_WINDOWS_ZIP CT_RECORDER_BINARY BASH_ENV ENV
    export PATH="${path}"
    if [ "${#env_args[@]}" -gt 0 ]; then
      env "${env_args[@]}" just --justfile "${TREE}/Justfile" "$@"
    else
      just --justfile "${TREE}/Justfile" "$@"
    fi
  ) >"${OUT}" 2>&1
  RC=$?
  set -e
}

run_all() {
  local path="$1"
  shift
  rm -f "${CARGO_MARKER}" "${NIX_COUNT_FILE}"
  set +e
  (
    cd "${TREE}"
    unset CT_BUILD_STRICT CT_PACKAGING_CHANNELS CT_WINDOWS_ZIP CT_RECORDER_BINARY BASH_ENV ENV
    export PATH="${path}"
    if [ $# -gt 0 ]; then
      env "$@" bash "${TREE}/packaging/build-all.sh"
    else
      bash "${TREE}/packaging/build-all.sh"
    fi
  ) >"${OUT}" 2>&1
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
[ -f "${TREE}/packaging/dist/chocolatey/codetracer-cairo-recorder.${VERSION}.nupkg" ] || {
  cat "${OUT}" >&2
  fail "chocolatey: .nupkg was not written"
}
grep -qiE 'warning.*(placeholder|cannot be installed|can'\''t be installed|not installable)' "${OUT}" || {
  cat "${OUT}" >&2
  fail "chocolatey without zip: did not warn that package with placeholder checksum cannot be installed"
}
assert_no_cargo "chocolatey"

reset_dist
run_build "${PATH_OK}" CT_RECORDER_BINARY="${RECORDER}" CT_WINDOWS_ZIP="${ZIP}" -- build-package chocolatey
[ "${RC}" -eq 0 ] || { cat "${OUT}" >&2; fail "chocolatey with zip: exited ${RC}"; }
[ -f "${TREE}/packaging/dist/chocolatey/codetracer-cairo-recorder.${VERSION}.nupkg" ] || {
  cat "${OUT}" >&2
  fail "chocolatey with zip: .nupkg was not written"
}
if grep -qiE 'placeholder.*cannot be installed|cannot be installed' "${OUT}"; then
  cat "${OUT}" >&2
  fail "chocolatey with zip: printed placeholder/uninstallable warning unexpectedly"
fi
assert_no_cargo "chocolatey with zip"

reset_dist
run_build "${PATH_OK}" CT_RECORDER_BINARY="${RECORDER}" -- build-chocolatey
[ "${RC}" -eq 0 ] || { cat "${OUT}" >&2; fail "build-chocolatey: exited ${RC}"; }
[ -f "${TREE}/packaging/dist/chocolatey/codetracer-cairo-recorder.${VERSION}.nupkg" ] || {
  cat "${OUT}" >&2
  fail "build-chocolatey: .nupkg was not written"
}

# Named scoop without a zip cannot be built: status other than 0, no artifact,
# and must check this BEFORE compiling with cargo (even when CT_RECORDER_BINARY is unset).
reset_dist
run_build "${PATH_OK}" -- build-scoop
[ "${RC}" -ne 0 ] || { cat "${OUT}" >&2; fail "build-scoop without zip: exited 0"; }
[ ! -f "${TREE}/packaging/dist/scoop/codetracer-cairo-recorder.json" ] || {
  fail "build-scoop without zip: wrote a manifest anyway"
}
assert_no_cargo "build-scoop without CT_WINDOWS_ZIP"

reset_dist
run_build "${PATH_OK}" -- build-package deb,scoop
[ "${RC}" -ne 0 ] || { cat "${OUT}" >&2; fail "deb,scoop without zip: exited 0"; }
assert_no_cargo "deb,scoop without CT_WINDOWS_ZIP"

# Explicit empty channel name is an error with status 2 and lists known names;
# must not fall back to the default channel set.
reset_dist
run_build "${PATH_OK}" -- build-package ""
[ "${RC}" -eq 2 ] || { cat "${OUT}" >&2; fail "empty channel: expected status 2, got ${RC}"; }
grep -q 'homebrew' "${OUT}" || { cat "${OUT}" >&2; fail "empty channel: known names not listed"; }
grep -q 'scoop' "${OUT}" || { cat "${OUT}" >&2; fail "empty channel: scoop not listed"; }
assert_no_cargo "empty channel"

reset_dist
run_build "${PATH_OK}" -- build-package "aur,"
[ "${RC}" -eq 2 ] || { cat "${OUT}" >&2; fail "trailing empty channel: expected status 2, got ${RC}"; }
assert_no_cargo "trailing empty channel"

# Spaces in channel argument must be quoted by Justfile (status 2, not 127).
reset_dist
run_build "${PATH_OK}" -- build-package "aur bogus"
[ "${RC}" -eq 2 ] || { cat "${OUT}" >&2; fail "quoted channel with space: expected status 2, got ${RC}"; }
grep -q 'homebrew' "${OUT}" || { cat "${OUT}" >&2; fail "quoted channel with space: known names not listed"; }
assert_no_cargo "quoted channel with space"

# Duplicate channel names are built only once.
reset_dist
run_build "${PATH_OK}" CT_RECORDER_BINARY="${RECORDER}" -- build-package "nix,nix"
[ "${RC}" -eq 0 ] || { cat "${OUT}" >&2; fail "duplicate channel nix,nix: exited ${RC}"; }
nix_calls="$(wc -l < "${NIX_COUNT_FILE}" | xargs)"
[ "${nix_calls}" -eq 1 ] || {
  cat "${OUT}" >&2
  fail "duplicate channel nix,nix: nix-build called ${nix_calls} times, expected 1"
}
grep -q '^\[m11\] built: nix$' "${OUT}" || {
  cat "${OUT}" >&2
  fail "duplicate channel nix,nix: built summary listed nix more than once"
}

reset_dist
run_build "${PATH_OK}" CT_RECORDER_BINARY="${RECORDER}" -- build-package "aur,homebrew,aur"
[ "${RC}" -eq 0 ] || { cat "${OUT}" >&2; fail "duplicate channel aur,homebrew,aur: exited ${RC}"; }
grep -q '^\[m11\] built: aur homebrew$' "${OUT}" || {
  cat "${OUT}" >&2
  fail "duplicate channel aur,homebrew,aur: built summary was not deduplicated"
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
run_build "${PATH_OK}" CT_RECORDER_BINARY="${RECORDER}" -- build-package rpm
[ "${RC}" -eq 0 ] || { cat "${OUT}" >&2; fail "rpm: exited ${RC}"; }
rpm_found=0
for f in "${TREE}/packaging/dist/rpm/codetracer-cairo-recorder-${VERSION}-1."*.rpm; do
  [ -f "$f" ] && rpm_found=1
done
[ "${rpm_found}" -eq 1 ] || { cat "${OUT}" >&2; fail "rpm: no ${VERSION} .rpm under packaging/dist/rpm/"; }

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

# --- 6. Version independence, external env isolation, TMPDIR with space,
#        and proof that no real nix-build/cargo/rpmbuild/dpkg-deb on outer PATH
#        can ever be invoked. ---
if [ -z "${CT_TEST_NO_REENTER:-}" ]; then
  BUMPED_REPO="${SCRATCH}/bumped-repo"
  mkdir -p "${BUMPED_REPO}/tests"
  cp "${REPO_ROOT}/Justfile" "${BUMPED_REPO}/Justfile"
  cp -R "${REPO_ROOT}/packaging" "${BUMPED_REPO}/packaging"
  rm -rf "${BUMPED_REPO}/packaging/dist"
  cp "${BASH_SOURCE[0]}" "${BUMPED_REPO}/tests/build-package-no-vacuous-pass.sh"
  sed "s/^\\([[:space:]]*version:[[:space:]]*\\).*/\\19.8.7/" \
    "${BUMPED_REPO}/packaging/recorder-metadata.yml" \
    > "${BUMPED_REPO}/packaging/recorder-metadata.yml.tmp"
  mv "${BUMPED_REPO}/packaging/recorder-metadata.yml.tmp" \
    "${BUMPED_REPO}/packaging/recorder-metadata.yml"

  SPACE_TMP="${SCRATCH}/tmp dir with spaces"
  mkdir -p "${SPACE_TMP}"

  POISON_BIN="${SCRATCH}/poison-bin"
  POISON_MARKER="${SCRATCH}/poison-invoked"
  mkdir -p "${POISON_BIN}"
  for forbidden in nix-build cargo rpmbuild dpkg-deb; do
    write_standin "${POISON_BIN}/${forbidden}" <<EOF
#!/bin/sh
echo "POISON ${forbidden} invoked: \$*" >&2
printf '%s\n' "${forbidden}" >>"${POISON_MARKER}"
exit 98
EOF
  done

  set +e
  (
    export CT_TEST_NO_REENTER=1
    export CT_BUILD_STRICT=0
    export CT_PACKAGING_CHANNELS="bogus"
    export CT_WINDOWS_ZIP="${SCRATCH}/nonexistent.zip"
    export CT_RECORDER_BINARY="${SCRATCH}/nonexistent-bin"
    export TMPDIR="${SPACE_TMP}"
    export PATH="${POISON_BIN}:${PATH}"
    bash "${BUMPED_REPO}/tests/build-package-no-vacuous-pass.sh"
  ) >"${OUT}" 2>&1
  RC=$?
  set -e
  [ ! -f "${POISON_MARKER}" ] || {
    cat "${OUT}" >&2
    fail "outer PATH real/poison tool was invoked: $(cat "${POISON_MARKER}")"
  }
  [ "${RC}" -eq 0 ] || {
    cat "${OUT}" >&2
    fail "re-run with bumped version 9.8.7, external CT_BUILD_STRICT=0 and spaced TMPDIR failed (rc=${RC})"
  }
fi

echo "build-package-no-vacuous-pass: all checks passed"
