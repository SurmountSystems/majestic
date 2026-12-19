# Release and documentation standard

This is the Surmount Systems release standard for Rust and Nix crates. majestic
is the reference. Copy this file, `.github/workflows/ci.yml`,
`.github/workflows/release.yml`, `flake.nix`, and the `justfile` recipes into
other crates and adjust names.

Nothing in this document publishes anything by itself. Every publish, push, or
tag step is run by the maintainer, and every one of them has a preview first.

## 1. Pre-release checklist

1. Version bump. Set the new version in `Cargo.toml`, in both man pages
   (`man/memex.1` and `man/memex-search.1`, the `"memex X.Y.Z"` field of the
   `.TH` line), and add a `## [X.Y.Z] - YYYY-MM-DD` section to `CHANGELOG.md`.
   `just version-check` confirms all three agree. `flake.nix` reads the version
   from `Cargo.toml`, so it needs no edit.
2. Dependencies. Run `cargo update` and then `cargo publish --dry-run` to see
   yanked-crate warnings. Upgrade or refresh yanked entries. Direct
   dependencies held back by a major version show as `available:` in
   `cargo update --verbose`.
3. Privacy audit of the whole repository, not only the latest diff. Read every
   tracked file for real names, handles, chat or group names, home paths,
   private project names, and secrets. Then run
   `surmount-private-data --tree` and `surmount-private-data --unpushed`; both
   must exit 0. `just privacy-check` runs the `--tree` scan.
4. Full gate: `just release-check`. It runs, in order:
   - `just check`: `cargo fmt --all -- --check`,
     `cargo clippy --workspace --all-targets -- -D warnings`,
     `cargo nextest run --workspace`, `cargo test --doc`
   - `just docs-check`: `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --workspace`
   - `just version-check`
   - `just privacy-check`
   - `just publish-dry-run`: `cargo publish --dry-run --allow-dirty`, and fails
     on any `warning:` line other than `aborting upload due to dry run`
   - `just nix-check`: `nix flake check`

## 2. Dry run first

Always preview an irreversible step before running it:

| Irreversible step | Preview first |
| --- | --- |
| `git push` | `git push --dry-run` |
| `cargo publish` | `cargo publish --dry-run` (or `just publish-dry-run`) |
| Nix build or deploy | `nix flake check --no-build`, then `nix flake check` |
| Tag push | `git push --dry-run origin vX.Y.Z` |

Look at the packaged file list with `cargo package --list --allow-dirty`.
Tests, fixtures, and CI config are kept out with glob `exclude` entries in
`Cargo.toml` (`tests/**`, `.github/**`, `.config/**`, `.cargo/**`), and the
integration tests live in the `publish = false` workspace member `tests/`.

## 3. Signed commit and signed tag

1. Commit with a GPG signature: `git commit -S`.
2. Preview the push: `git push --dry-run`. Then `git push`.
3. Wait for CI on `main` to pass.
4. Create a signed, annotated tag whose name is `v` plus the `Cargo.toml`
   version: `git tag -s vX.Y.Z -m "majestic X.Y.Z"`.
5. Preview the tag push: `git push --dry-run origin vX.Y.Z`. Then
   `git push origin vX.Y.Z`.

## 4. GitHub Release draft

Pushing a `v*.*.*` tag starts `.github/workflows/release.yml`. It:

1. Checks that the tag equals `v` plus the `Cargo.toml` version.
2. Runs the full verification gate (fmt, clippy, nextest, doctests, rustdoc
   with `-D warnings`, version sync, `cargo publish --dry-run` with the warning
   check).
3. Builds the Linux x86_64 release binary `memex` and packs it with `man/*.1`,
   `README.md`, `CHANGELOG.md`, and `UNLICENSE.md` into
   `memex-X.Y.Z-x86_64-unknown-linux-gnu.tar.gz`, plus `SHA256SUMS`.
4. Creates a **draft** GitHub Release with those files. A draft is not public
   until the maintainer reviews it and clicks Publish.

The workflow can also be started by hand (workflow_dispatch). Its `dry_run`
input defaults to `true`; a manual run builds and checks everything and
uploads the tarball as a workflow artifact, but creates no release and
publishes nothing unless `dry_run` is set to `false`.

## 5. crates.io

The release workflow has a `crates-io` job that runs only for a tag push, or a
manual run with `dry_run: false`, and only after the draft release job
succeeds. It uses the GitHub environment `crates-io`, so required reviewers on
that environment must approve before it runs.

One-time setup, done by the crate owner:

1. On GitHub, open Settings, Environments, and create `crates-io`. Add required
   reviewers and limit deployment branches or tags to `v*.*.*` tags.
2. Preferred: Trusted Publishing. On crates.io, open the crate's Settings and
   add a trusted publisher: GitHub, owner `SurmountSystems`, repository
   `majestic`, workflow `release.yml`, environment `crates-io`. The job then
   gets a short-lived token from `rust-lang/crates-io-auth-action`; no
   long-lived secret is stored.
3. Fallback: add a crates.io API token as the environment secret
   `CARGO_REGISTRY_TOKEN` on the `crates-io` environment. The job uses it only
   when Trusted Publishing does not return a token.

Until that setup exists, publish by hand after the draft release is reviewed:
`cargo publish --dry-run`, then `cargo publish`.

crates.io versions cannot be replaced or deleted, only yanked. That is why the
dry run and the warning check come first.

## 6. Documentation sync

Before a release, check that these describe the same version and behavior:

- `README.md`: commands, flags, and examples match `memex --help`.
- `man/memex.1` and `man/memex-search.1`: same flags as the CLI, and the
  `.TH` line names the new version (`just version-check`).
- `CHANGELOG.md`: a section for the new version.
- docs.rs: `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps` builds with no
  warnings (`just docs-check`). docs.rs builds docs with warnings allowed, so
  this local check keeps broken links and bad markup out.

## 7. Nix

- `nix flake check` builds the package and runs the flake checks: package
  (binary runs and man pages installed), clippy, fmt, doc, nextest, and the
  toolchain pin check.
- `nix build .#default` installs `bin/memex` and `share/man/man1/*.1`.
- `nix develop` opens the dev shell with the pinned toolchain, `just`, and
  `cargo-nextest`.
- The Rust toolchain is pinned by `rust-toolchain.toml` and by the
  `rust-manifest` flake input (the dated channel manifest). When bumping the
  channel, change both and run `nix flake update rust-manifest`. The
  `toolchain-pin` check fails if they disagree.
