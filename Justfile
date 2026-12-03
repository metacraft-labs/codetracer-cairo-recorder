set shell := ["bash", "-euo", "pipefail", "-c"]

# Default recipe — list available recipes.
default:
  @just --list

build:
  cargo build --locked

build-release:
  cargo build --release --locked

# `onchain-test` is part of `test` so that CI runs the on-chain replay's offline suite
# on every change, not only when somebody remembers to: BlockTracer's Starknet traces
# come from that replay, so a regression in it must fail the build like any other. The
# Linux and macOS lanes of the reprobuild CI workflow run `just test`; its Windows
# lanes run `just test-portable` (below), which leaves `onchain-test` out.
test: onchain-test test-portable test-fetch-cairo-corelib

# `test` minus its POSIX-only parts, for hosts without POSIX tooling (the
# Windows lanes of the reprobuild CI workflow run this; Linux and macOS run
# `test`). Excluded, and why:
#
# - `onchain-test`: it builds and tests the on-chain tracer inside the
#   separate `nix develop .#onchain` shell, and Windows hosts have no Nix.
# - `test-fetch-cairo-corelib`: the test script uses `find`, which the build
#   environment does not provide on Windows.
#
# Everything else `test` runs is here, in the same order.
test-portable:
  cargo test --locked
  bash tests/verify-cli-convention-no-silent-skip.sh

# POSIX-only: see `test-portable` above. Checks that
# scripts/fetch-cairo-corelib.sh can be re-run over an existing ./corelib.
test-fetch-cairo-corelib:
  bash tests/test-fetch-cairo-corelib.sh

t: test

test-rust:
  cargo test --locked

verify-cli-convention:
  bash tests/verify-cli-convention-no-silent-skip.sh

# Build `ct-print` in the sibling codetracer-trace-format-nim checkout. The
# tests read their recordings back with it at the fixed path
# `../codetracer-trace-format-nim/ct-print` (`ct-print.exe` on Windows), and
# fail when it is absent; Cargo builds only the writer library. The sibling's
# `buildCtPrint` nimble task owns the compile flags. The Windows Build
# workflow runs this before `cargo test`.
build-ct-print:
  cd ../codetracer-trace-format-nim && nimble buildCtPrint

lint: onchain-lint
  cargo fmt --check
  cargo clippy --locked --all-targets -- -D warnings
  bash tests/verify-cli-convention-no-silent-skip.sh

format:
  cargo fmt

fmt: format

# Recorder-specific CI preparation, run by the shared reusable-recorder-ci
# workflow (nixos-modules) after setup-dev-env and before lint/test. Builds
# ct-print from the Nim trace-format sibling, and fetches the Cairo corelib
# pinned in Cargo.toml. Exports the paths tests need to $GITHUB_ENV when running
# under GitHub Actions (a no-op file otherwise).
# The trace writer's C ABI archive is NOT built here: the
# codetracer_trace_writer_nim crate's build script compiles and links it with
# the flags the library requires (one process heap, --threads:off).
# A line-wise recipe, not a shebang one: neither step needs shell state from
# the other, and on Windows just runs a `#!/usr/bin/env bash` recipe only
# after translating the interpreter path with `cygpath`, which CI's activated
# environment does not provide there.
# TODO: fold the corelib + ct-print into the flake devShell so local dev and
# CI share one path (per cross-repo-builds.md); then this recipe shrinks.
# Line 1 builds ct-print (Layout-A decode) in the Nim trace-format sibling.
# Line 2 fetches the Cairo corelib version pinned in Cargo.toml (the recorder
# loads it via $CAIRO_CORELIB_DIR); it is re-runnable, see the script.
prepare-ci:
  cd "${GITHUB_WORKSPACE}/../codetracer-trace-format-nim" && nimble install -y stew results && nim c -d:release --mm:arc -p:src -o:ct-print src/codetracer_ct_print.nim
  bash scripts/fetch-cairo-corelib.sh

# --- M13: Packaging UX Standardization ---
# These recipes implement Repo-Requirements.md §2.5. The OS-packaged
# recorders share a uniform packaging surface: `bump-version` rewrites
# Cargo.toml + packaging/recorder-metadata.yml; `build-package` shells
# out to packaging/build-all.sh with the requested channel selector;
# `verify-package` introspects the produced artifact.
#
# The shebang recipes below let Just hand the recipe body to the
# interpreter verbatim — Just's `{{...}}` interpolation still runs
# (so the `component` / `channel` arguments are substituted) but no
# other token in the body is parsed by Just.

# Bump the version in Cargo.toml + packaging/recorder-metadata.yml.
# Argument: major | minor | patch | MAJOR.MINOR.PATCH
bump-version component:
    #!/usr/bin/env python3
    import re, pathlib
    component = "{{component}}"
    root = pathlib.Path(".").resolve()
    cargo = root / "Cargo.toml"
    metadata = root / "packaging" / "recorder-metadata.yml"

    def current():
        if cargo.exists():
            m = re.search(r'^version\s*=\s*"(\d+\.\d+\.\d+)"', cargo.read_text(), re.MULTILINE)
            if m:
                return m.group(1)
        if metadata.exists():
            m = re.search(r'^\s*version:\s*(\d+\.\d+\.\d+)', metadata.read_text(), re.MULTILINE)
            if m:
                return m.group(1)
        return "0.1.0"

    def bump(c, v):
        if re.match(r'^\d+\.\d+\.\d+$', c):
            return c
        a, b, p = map(int, v.split("."))
        if c == "major":
            return f"{a+1}.0.0"
        if c == "minor":
            return f"{a}.{b+1}.0"
        if c == "patch":
            return f"{a}.{b}.{p+1}"
        raise SystemExit(f"unknown component {c!r}")

    cur = current()
    new = bump(component, cur)
    print(f"[bump-version] {cur} -> {new}")
    if cargo.exists():
        text = cargo.read_text()
        text = re.sub(r'(^version\s*=\s*")\d+\.\d+\.\d+(")', rf'\g<1>{new}\g<2>', text, count=1, flags=re.MULTILINE)
        cargo.write_text(text)
    if metadata.exists():
        text = metadata.read_text()
        text = re.sub(r'(^\s*version:\s*)\d+\.\d+\.\d+', rf'\g<1>{new}', text, count=1, flags=re.MULTILINE)
        metadata.write_text(text)

# Build a release artifact for the given channel.
# Channels: homebrew nix aur deb rpm scoop chocolatey
build-package channel:
    CT_PACKAGING_CHANNELS={{channel}} bash packaging/build-all.sh

# Verify the artifact produced by `build-package <channel>`.
# Set CT_VERIFY_STRICT=1 to fail when a verification tool is missing
# (default: SKIP with a warning so laptop runs don't break).
verify-package channel:
    #!/usr/bin/env python3
    import json, os, re, shutil, subprocess, sys
    from pathlib import Path
    ch = "{{channel}}"
    root = Path(".").resolve()
    pkg = root / "packaging"
    strict = os.environ.get("CT_VERIFY_STRICT") == "1"

    def skip(tool):
        if shutil.which(tool):
            return False
        if strict:
            print(f"::error::tool {tool} required in strict mode")
            sys.exit(1)
        print(f"[verify] SKIP: {tool} not on PATH")
        return True

    if ch == "homebrew":
        formula = next(pkg.glob("homebrew/*.rb"), None)
        if formula is None:
            print("::error::no homebrew formula"); sys.exit(1)
        if not skip("ruby"):
            subprocess.run(["ruby", "-c", str(formula)], check=True, capture_output=True)
        print(f"[verify] homebrew {formula.name} OK")
    elif ch == "nix":
        drv = pkg / "nix" / "default.nix"
        if not drv.exists():
            print("::error::no nix derivation"); sys.exit(1)
        if not skip("nix-instantiate"):
            subprocess.run(["nix-instantiate", "--eval", "-E", f"builtins.pathExists {drv}"], check=True, capture_output=True)
        print(f"[verify] nix {drv.name} OK")
    elif ch == "aur":
        pkgbuild = pkg / "aur" / "PKGBUILD"
        if not pkgbuild.exists():
            print("::error::no PKGBUILD"); sys.exit(1)
        subprocess.run(["bash", "-n", str(pkgbuild)], check=True)
        print(f"[verify] aur {pkgbuild.name} OK")
    elif ch == "deb":
        deb_dir = pkg / "dist" / "deb"
        debs = list(deb_dir.glob("*.deb")) if deb_dir.exists() else []
        if not debs:
            print("[verify] no deb yet — run `just build-package deb` first")
            sys.exit(1 if strict else 0)
        if not skip("dpkg-deb"):
            for d in debs:
                subprocess.run(["dpkg-deb", "-I", str(d)], check=True, capture_output=True)
                print(f"[verify] deb {d.name} OK")
    elif ch == "rpm":
        rpm_dir = pkg / "dist" / "rpm"
        rpms = list(rpm_dir.glob("*.rpm")) if rpm_dir.exists() else []
        if not rpms:
            print("[verify] no rpm yet — run `just build-package rpm` first")
            sys.exit(1 if strict else 0)
        if not skip("rpm"):
            for r in rpms:
                subprocess.run(["rpm", "-qpi", str(r)], check=True, capture_output=True)
                print(f"[verify] rpm {r.name} OK")
    elif ch == "scoop":
        sf = next(pkg.glob("scoop/*.json"), None)
        if sf is None:
            print("::error::no scoop manifest"); sys.exit(1)
        data = json.loads(sf.read_text())
        for k in ("version", "bin"):
            if k not in data:
                print(f"::error::scoop manifest missing {k}"); sys.exit(1)
        print(f"[verify] scoop {sf.name} OK")
    elif ch == "chocolatey":
        import xml.etree.ElementTree as ET
        nuspec = next(pkg.glob("chocolatey/*.nuspec"), None)
        if nuspec is None:
            print("::error::no nuspec"); sys.exit(1)
        tree = ET.parse(nuspec)
        root_el = tree.getroot()
        ns_m = re.match(r"\{.*\}", root_el.tag)
        ns = ns_m.group(0) if ns_m else ""
        meta = root_el.find(f"{ns}metadata")
        for field in ("id", "version", "authors", "description"):
            if meta is None or meta.find(f"{ns}{field}") is None:
                print(f"::error::nuspec missing {field}"); sys.exit(1)
        print(f"[verify] chocolatey {nuspec.name} OK")
    else:
        print(f"::error::unknown channel {ch!r}"); sys.exit(1)

# Per-channel build shortcuts.
build-homebrew:
    just build-package homebrew

build-nix:
    just build-package nix

build-aur:
    just build-package aur

build-deb:
    just build-package deb

build-rpm:
    just build-package rpm

build-scoop:
    just build-package scoop

build-chocolatey:
    just build-package chocolatey

# Per-channel verify shortcuts.
verify-homebrew:
    just verify-package homebrew

verify-nix:
    just verify-package nix

verify-aur:
    just verify-package aur

verify-deb:
    just verify-package deb

verify-rpm:
    just verify-package rpm

verify-scoop:
    just verify-package scoop

verify-chocolatey:
    just verify-package chocolatey

# --- On-chain replay: mined Starknet transactions, in StarkWare's own executor ---
#
# `onchain/` is a separate package with its own lock and its own Rust (cairo-lang
# 2.19.x needs rustc >= 1.94; see flake.nix's `nixpkgs-onchain`), so these recipes
# enter `nix develop .#onchain` themselves. `vendor-blockifier.sh` produces the patched
# executor (crates.io tarball, checksum-verified, + onchain/blockifier-patch/) before
# any cargo command. See onchain/README.md.

onchain-build:
  nix develop .#onchain --command bash -c 'cd onchain && ./vendor-blockifier.sh && cargo build --release --locked'

onchain-test:
  nix develop .#onchain --command bash -c 'cd onchain && ./vendor-blockifier.sh && cargo test --release --locked'

onchain-lint:
  nix develop .#onchain --command bash -c 'cd onchain && ./vendor-blockifier.sh && cargo fmt --check && cargo clippy --release --locked --all-targets -- -D warnings'

# Record every transaction of one mainnet block (or only --tx ones) into OUT.
#   just onchain-trace-block 16664437 https://starknet-rpc.publicnode.com ./out
onchain-trace-block BLOCK RPC OUT *ARGS: onchain-build
  onchain/target/release/codetracer-cairo-onchain trace-block {{BLOCK}} --rpc-url {{RPC}} -o {{OUT}} {{ARGS}}

# ── The Voyager API key, sealed, never stored in the clear ────────────────────
#
# Starknet class sources (a declared class's verified source) come from Voyager, whose
# API needs a key. It is handled the way metacraft-labs/infra handles every provider
# credential: read from the terminal without echo, streamed straight into `age`, and
# only the ciphertext is committed (onchain/secrets/voyager-api-key.age).
#
# RECIPIENTS are infra's committed, nix-derived recipient sets — the super-admins group
# and high-mem-server, the host the pipeline is planned to run on — plus any EXTRA
# `age1…` public keys given (e.g. an agent workstation's identity). RECIPIENTS points at
# infra's `lib/recipients`, a sibling checkout by default.
#
#   just seal-voyager-api-key                       # then paste the key, Enter
#   just seal-voyager-api-key ../infra/lib/recipients age14tyf…
#
# A run that needs the key decrypts it into the environment of that one process
# (`just onchain-with-voyager-key <identity> -- <command>`); it is never written out.
seal-voyager-api-key RECIPIENTS="../infra/lib/recipients" *EXTRA:
    #!/usr/bin/env bash
    set -euo pipefail
    command -v age >/dev/null 2>&1 || { echo "age not on PATH." >&2; exit 1; }
    r="{{RECIPIENTS}}"
    for f in "$r/groups/super-admins.txt" "$r/hosts/high-mem-server.txt"; do
      [ -s "$f" ] || { echo "no recipient set at $f — point RECIPIENTS at infra's lib/recipients." >&2; exit 1; }
    done
    args=(-R "$r/groups/super-admins.txt" -R "$r/hosts/high-mem-server.txt")
    for k in {{EXTRA}}; do
      case "$k" in age1*) args+=(-r "$k") ;; *) echo "extra recipient '$k' is not an age1… public key." >&2; exit 1 ;; esac
    done
    out="onchain/secrets/voyager-api-key.age"
    if [ ! -t 0 ]; then exec </dev/tty; fi
    echo "Paste the Voyager API key (input hidden), then press Enter." >&2
    printf "Key: " >&2
    IFS= read -r -s key; printf "\n" >&2
    [ -n "$key" ] || { echo "Empty key; refusing to write $out." >&2; exit 1; }
    mkdir -p "$(dirname "$out")"
    tmp="$(mktemp "$out.tmp.XXXXXX")"
    printf '%s' "$key" | age --encrypt "${args[@]}" --output "$tmp"
    unset key
    chmod 0644 "$tmp"; mv "$tmp" "$out"
    echo "Sealed $out for $(( ${#args[@]} / 2 )) recipient argument(s). Commit it; it is ciphertext." >&2

# Run one command with VOYAGER_API_KEY decrypted into ITS environment only.
#   just onchain-with-voyager-key ~/m/bt-cairo/.secrets/bt-cairo-arch.agekey -- <command…>
onchain-with-voyager-key IDENTITY *CMD:
    #!/usr/bin/env bash
    set -euo pipefail
    cmd=({{CMD}}); [ "${cmd[0]:-}" = "--" ] && cmd=("${cmd[@]:1}")
    VOYAGER_API_KEY="$(age --decrypt -i "{{IDENTITY}}" onchain/secrets/voyager-api-key.age)" exec "${cmd[@]}"

# Fetch classes' verified sources from Voyager into OUT, under the controls for an
# attacker-directed fetch listed in onchain/voyager-class-source.sh. The answers are
# inputs to `bind-class`; a binding, not the answer, is what a recording carries, so
# no rebuild calls Voyager.
#   just onchain-voyager-class-source ~/m/bt-cairo/.secrets/bt-cairo-arch.agekey OUT 0x78a3…
onchain-voyager-class-source IDENTITY OUT +HASHES:
    just onchain-with-voyager-key "{{IDENTITY}}" -- onchain/voyager-class-source.sh "{{OUT}}" {{HASHES}}
