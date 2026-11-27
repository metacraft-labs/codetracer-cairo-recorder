{
  description = "CodeTracer Cairo Recorder";

  inputs = {
    mcl-blockchain.url = "github:metacraft-labs/nix-blockchain-development";
    nixpkgs.follows = "mcl-blockchain/nixpkgs";
    flake-utils.follows = "mcl-blockchain/flake-utils";
    # The on-chain replay (`onchain/`) builds StarkWare's executor, whose cairo-lang
    # 2.19.x requires rustc >= 1.94; every nixpkgs reachable through mcl-blockchain
    # carries 1.91.1. So that one package gets its Rust from here, and only that one:
    # the recorder itself stays on the shared toolchain. See onchain/README.md.
    nixpkgs-onchain.url = "github:NixOS/nixpkgs/8f89cbf5e607a5831cc1a3c75c42119dbf406c6a"; # nixpkgs-unstable, 2026-10-04: rustc 1.98.1
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
      mcl-blockchain,
      nixpkgs-onchain,
      ...
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = import nixpkgs { inherit system; };
        onchainPkgs = import nixpkgs-onchain { inherit system; };
        defaultShell = pkgs.mkShell {
          inputsFrom = [ mcl-blockchain.devShells.${system}.cairo ];
          packages = [
            pkgs.zstd # required by libcodetracer_trace_writer (Nim FFI)
            # Declare the toolchain explicitly so CI's dev shell
            # mirrors local dev exactly.  Cached mcl-blockchain
            # devShells from Attic sometimes drop nim/nimble from
            # PATH on resolution; declaring them here keeps the
            # contract visible in flake.nix.
            pkgs.nim
            pkgs.nimble
            # `git` from nixpkgs, ahead of the host's. On macOS the host's
            # `/usr/bin/git` is an xcode-select trampoline that runs
            # `$DEVELOPER_DIR/usr/bin/xcrun`; in this shell DEVELOPER_DIR is the
            # nixpkgs apple-sdk, whose xcrun (xcbuild) prints "warning: unhandled
            # Platform key FamilyDisplayName" on every call. nimble reads git's
            # stderr together with its stdout, so with that git `nimble install` would
            # reject `git rev-parse HEAD` as "not a valid sha1 hash value".
            pkgs.git
            pkgs.just
            pkgs.capnproto
            pkgs.rustc
            pkgs.cargo
            pkgs.rustfmt
            pkgs.clippy
            pkgs.pkg-config
            # `just verify-package` is a Python script, and checks the
            # Homebrew formula with `ruby -c`. It fails rather than skips
            # when a tool is missing, so the shell provides both.
            pkgs.python3
            pkgs.ruby
          ];

          # `cargo <subcommand>` looks for `cargo-<subcommand>` in
          # `$CARGO_HOME/bin` BEFORE it searches PATH. On any machine with
          # rustup — including the self-hosted macOS runner — that directory
          # holds rustup's proxies, so `cargo fmt` and `cargo clippy` run
          # rustup's `cargo-fmt` / `cargo-clippy` instead of the rustfmt and
          # clippy above, and fail with "'cargo-fmt' is not installed for the
          # toolchain".
          #
          # The shell therefore gets its own CARGO_HOME with an empty `bin/`,
          # so subcommand lookup falls through to PATH. `registry/` and `git/`
          # are symlinks to the real CARGO_HOME, and so are its config and
          # credentials when present: the download cache is shared, and only
          # the proxy directory is left behind.
          shellHook = ''
            _ct_real_cargo_home="''${CARGO_HOME:-$HOME/.cargo}"
            _ct_cargo_home="''${XDG_CACHE_HOME:-$HOME/.cache}/codetracer-cairo-recorder/cargo-home"
            if [ "$_ct_real_cargo_home" != "$_ct_cargo_home" ]; then
              mkdir -p "$_ct_cargo_home" \
                "$_ct_real_cargo_home/registry" "$_ct_real_cargo_home/git"
              # Re-pointed on every entry, so a changed CARGO_HOME is followed
              # rather than left sharing the previous one's cache. Only a link
              # is ever replaced; a real file placed here is left alone.
              for _ct_entry in registry git config.toml credentials.toml; do
                if [ -e "$_ct_real_cargo_home/$_ct_entry" ] &&
                  { [ -L "$_ct_cargo_home/$_ct_entry" ] ||
                    [ ! -e "$_ct_cargo_home/$_ct_entry" ]; }; then
                  ln -sfn "$_ct_real_cargo_home/$_ct_entry" "$_ct_cargo_home/$_ct_entry"
                fi
              done
              export CARGO_HOME="$_ct_cargo_home"
            fi
            unset _ct_real_cargo_home _ct_cargo_home _ct_entry
          '';
        };
      in
      {
        devShells.default = defaultShell;

        # `nix develop .#onchain` — the default shell (Nim, zstd, the trace-format
        # build inputs, the CARGO_HOME isolation above) with a newer Rust first on PATH.
        devShells.onchain = pkgs.mkShell {
          inputsFrom = [ defaultShell ];
          packages = [
            onchainPkgs.rustc
            onchainPkgs.cargo
            onchainPkgs.rustfmt
            onchainPkgs.clippy
            # `onchain/vendor-blockifier.sh`, which every onchain-* recipe runs first,
            # downloads the blockifier crate with curl and patches it with
            # `python3 blockifier-patch/apply.py` (stdlib only). Neither may be taken
            # from the host: a host without python3 fails `just lint` / `just test`
            # with "python3: command not found".
            pkgs.curl
            pkgs.python3
          ];
          shellHook = ''
            export PATH="${onchainPkgs.rustc}/bin:${onchainPkgs.cargo}/bin:${onchainPkgs.rustfmt}/bin:${onchainPkgs.clippy}/bin:$PATH"
          '';
        };
      }
    );
}
