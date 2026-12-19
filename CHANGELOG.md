# Changelog

All notable changes to majestic (command `memex`) are recorded here.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this crate uses [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.2.1] - 2026-12-19

### Changed

- Integration tests moved into a `tests/` workspace member (`majestic-tests`,
  `publish = false`), so the crates.io package carries no tests or fixtures and
  `cargo publish` prints no "ignoring test" warnings.
- The crates.io package also leaves out `.github/`, `.config/`, and `.cargo/`.
- Direct dependencies upgraded: `bao-tree` 0.17, `directories` 6,
  `rusqlite` 0.44, `toml` 1, `toon-format` 0.7, `zip` 9, `zstd` 0.14.
  `Cargo.lock` no longer pins yanked crate versions.
- `flake.nix` reads the pinned Rust 1.98.0 channel manifest as a flake input,
  so evaluation no longer depends on a fetched derivation that a Nix store GC
  can remove. The package version comes from `Cargo.toml`, man pages are
  installed, and `libpcre2` is on the binary's RUNPATH.

### Added

- `repository`, `homepage`, and `documentation` fields in `Cargo.toml`.
- GitHub Actions CI (`.github/workflows/ci.yml`) and a tag-driven release
  workflow (`.github/workflows/release.yml`) that creates a draft release.
- Release and documentation standard in `docs/RELEASE.md`.
- `just` recipes `docs-check`, `version-check`, `privacy-check`,
  `publish-dry-run`, `nix-check`, and `release-check`. `just check` now also
  runs doctests.
- This changelog.
- A grok-oss session directory that contains `chat_history.jsonl`, or that file itself, infers service `agents/grok-oss` and account process `$USER` without `--service` or `--account`.
- `memex update`, including `--dry-run`, discovers those session directories the same way it discovers `session_search.sqlite`.
- MCP, ACP, and HTTP `ingest` with no inputs errors like CLI bare ingest, naming `memex update` and `--scan-home`.
- MCP, ACP, and HTTP `search` with omitted `ignore_case` follows crate config (default case insensitive).
- Named exact-hit tests in `tests/search_perf.rs` covering a long phrase, a multi-term AND/OR query, and complex PCRE (lookbehind, backreference, and bounded dot); intra-file scan in `src/trie.rs` remains unchanged after timings stayed in tens of milliseconds on the 7,000-note fixture.

### Fixed

- Two rustdoc warnings (`root [32]` read as an intra-doc link) in
  `src/archive.rs` and `src/hash.rs`.
- `tests/search_perf.rs` left its large scratch directories in the temp
  directory after every run. Scratch directories are now removed when the
  test ends, which stops the "No space left on device" failures on a full
  temp filesystem.

## [0.2.0] - 2026-12-17

### Changed

- Version 0.2.0. Large update since 0.1.2: about 6,900 added lines across 47
  files, including trie, search, ingest, CLI, man pages, and tests.

## [0.1.2] - 2026-09-03

### Added

- Ingest for story cards and character sheets (`src/ingest_story_cards.rs`,
  `src/ingest_characters.rs`) with synthetic fixtures and tests.

## [0.1.1] - 2026-08-31

### Added

- Query parsing (`src/query.rs`) and a much larger search implementation and
  search test suite.

### Changed

- README, man pages, MCP, and config updates.

## [0.1.0] - 2026-08-27

### Added

- Initial commit: lossless ingest of account data exports, majestic v1
  archives, and PCRE2 search.

[Unreleased]: https://github.com/SurmountSystems/majestic/compare/v0.2.1...HEAD
[0.2.1]: https://github.com/SurmountSystems/majestic/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/SurmountSystems/majestic/releases
