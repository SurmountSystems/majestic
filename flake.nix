{
  description = "A personal memex with agentic support for lossless ingest, efficient encoding, and ripgrep-style search of account data exports";

  # Small input surface (BitMagi-style): nixpkgs + fenix + crane, plus the
  # pinned Rust channel manifest as a plain file input.
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    crane.url = "github:ipetkov/crane";

    # Rust 1.100.1 channel manifest (released 2026-11-27), fetched as a flake
    # input instead of fenix's fromToolchainFile. fromToolchainFile downloads
    # the manifest with pkgs.fetchurl, a fixed-output derivation that is read
    # at evaluation time (import from derivation). After a Nix store GC removes
    # that .drv, `nix flake check --no-build` fails with
    # "channel-rust-1.100.1.toml.drv is not valid". A file input is pinned by
    # narHash in flake.lock and needs no build during evaluation.
    # When bumping rust-toolchain.toml, bump the date and version in this URL
    # and run `nix flake update rust-manifest`.
    rust-manifest = {
      url = "https://static.rust-lang.org/dist/2026-11-27/channel-rust-1.100.1.toml";
      flake = false;
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      fenix,
      crane,
      rust-manifest,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAllSystems = nixpkgs.lib.genAttrs systems;

      # Single source of truth for the crate version.
      crateVersion = (nixpkgs.lib.importTOML ./Cargo.toml).package.version;
      toolchainChannel = (nixpkgs.lib.importTOML ./rust-toolchain.toml).toolchain.channel;

      perSystem = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          inherit (pkgs) lib;

          # Default profile of the pinned channel: rustc, cargo, rustfmt, clippy, rustdoc.
          rustToolchain = (fenix.packages.${system}.fromManifestFile rust-manifest).defaultToolchain;

          craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;

          # Keep Cargo sources plus the files checks and the install step read.
          src = lib.cleanSourceWith {
            src = self;
            filter =
              path: type:
              let
                pathStr = toString path;
                base = baseNameOf path;
                # Host .cargo/config.toml passes -fuse-ld=wild. That linker is not
                # in the Nix sandbox; omit the cargo config from the flake source.
                isCargoConfig = lib.hasInfix "/.cargo/" pathStr || lib.hasSuffix "/.cargo" pathStr;
                isExtra =
                  base == "rust-toolchain.toml"
                  || base == "rustfmt.toml"
                  || lib.hasInfix "/tests/fixtures/" pathStr
                  || lib.hasInfix "/man/" pathStr
                  || lib.hasInfix "/docs/" pathStr
                  || lib.hasInfix "/.config/" pathStr
                  || builtins.elem base [
                    "README.md"
                    "UNLICENSE.md"
                  ];
              in
              !isCargoConfig && ((craneLib.filterCargoSources path type) || isExtra);
          };

          nativeBuildInputs = with pkgs; [
            pkg-config
          ];

          buildInputs = with pkgs; [
            sqlite
            # libpcre2 for grep-pcre2 (lookahead AND). Not optional.
            pcre2
          ];

          commonArgs = {
            inherit src nativeBuildInputs buildInputs;
            strictDeps = true;
            # pcre2-sys links libpcre2-8 dynamically and the Rust binaries get no
            # RUNPATH for it, so test binaries cannot start in the sandbox and the
            # installed binary failed with "cannot open shared object file".
            RUSTFLAGS = "-C link-arg=-Wl,-rpath,${lib.getLib pkgs.pcre2}/lib";
            pname = "memex";
            version = crateVersion;
            # The workspace has two members: the majestic crate and the
            # publish = false majestic-tests member that holds the integration tests.
            cargoExtraArgs = "-p majestic";
          };

          cargoArtifacts = craneLib.buildDepsOnly commonArgs;

          memex = craneLib.buildPackage (
            commonArgs
            // {
              inherit cargoArtifacts;
              cargoExtraArgs = "-p majestic --bin memex";
              # Tests run in the nextest check below and in `just check`.
              doCheck = false;
              postInstall = ''
                install -Dm644 man/memex.1 $out/share/man/man1/memex.1
                install -Dm644 man/memex-search.1 $out/share/man/man1/memex-search.1
              '';
              meta = {
                description = "A personal memex with agentic support for lossless ingest, efficient encoding, and ripgrep-style search of account data exports";
                license = lib.licenses.unlicense;
                mainProgram = "memex";
              };
            }
          );

          # Optional AVX2-class baseline on x86_64 only. Do not use
          # target-cpu=native (this laptop is not other machines). Dev
          # shell only; not the nix package build for all systems.
          rustflagsX86 = lib.optionalString (lib.hasPrefix "x86_64-" system) "-C target-cpu=x86-64-v3";

          devShell = pkgs.mkShell (
            {
              packages = [
                rustToolchain
                pkgs.just
                pkgs.cargo-nextest
                pkgs.pkg-config
                pkgs.sqlite
                pkgs.pcre2
              ];
              inherit nativeBuildInputs buildInputs;
              RUST_SRC_PATH = "${rustToolchain}/lib/rustlib/src/rust/library";
            }
            // lib.optionalAttrs (rustflagsX86 != "") {
              RUSTFLAGS = rustflagsX86;
            }
          );
        in
        {
          packages = {
            default = memex;
            inherit memex;
          };
          devShells.default = devShell;
          checks = {
            # Builds the binary and man pages, then runs the installed binary.
            package =
              pkgs.runCommand "memex-package-check" { nativeBuildInputs = [ pkgs.man ]; } ''
                ${memex}/bin/memex --version | tee $out
                grep -q "${crateVersion}" $out
                test -f ${memex}/share/man/man1/memex.1.gz || test -f ${memex}/share/man/man1/memex.1
                test -f ${memex}/share/man/man1/memex-search.1.gz || test -f ${memex}/share/man/man1/memex-search.1
              '';
            clippy = craneLib.cargoClippy (
              commonArgs
              // {
                inherit cargoArtifacts;
                cargoClippyExtraArgs = "--workspace --all-targets -- -D warnings";
              }
            );
            fmt = craneLib.cargoFmt {
              inherit src;
              pname = "memex";
              version = crateVersion;
            };
            doc = craneLib.cargoDoc (
              commonArgs
              // {
                inherit cargoArtifacts;
                RUSTDOCFLAGS = "-D warnings";
              }
            );
            nextest = craneLib.cargoNextest (
              commonArgs
              // {
                inherit cargoArtifacts;
                cargoExtraArgs = "--workspace";
                partitions = 1;
                # The Nix sandbox sets no USER; account inference in ingest needs it.
                preCheck = ''
                  export USER=nixbld
                  # crane's buildDepsOnly leaves a dummy `fn main() {}` at
                  # target/release/memex. The CLI tests find that path, and
                  # nextest does not rebuild the binary of another workspace
                  # member, so build the real memex binary first.
                  cargo build --release --locked -p majestic --bin memex
                '';
                partitionType = "count";
              }
            );
            # The Nix toolchain and rust-toolchain.toml must name the same channel.
            toolchain-pin = pkgs.runCommand "rust-toolchain-pin-check" { } ''
              manifest_version=$(awk '/^\[pkg\.rustc\]$/ { getline; sub(/^version = "/, ""); sub(/ .*/, ""); print; exit }' ${rust-manifest})
              if [ "$manifest_version" != "${toolchainChannel}" ]; then
                echo "rust-manifest input is $manifest_version but rust-toolchain.toml pins ${toolchainChannel}" >&2
                exit 1
              fi
              echo ok > $out
            '';
          };
        }
      );
    in
    {
      packages = forAllSystems (system: perSystem.${system}.packages);
      devShells = forAllSystems (system: perSystem.${system}.devShells);
      checks = forAllSystems (system: perSystem.${system}.checks);
    };
}
