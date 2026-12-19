# Do not use `set working-directory := justfile_directory()`; justfile functions are invalid in `set`.
# Recipes cd with justfile_directory(); that function is valid in recipes, not in `set`.
# nice 19 + idle I/O class. Cargo and nextest pick CPU count.
# wild via .cargo/config.toml. Do not hardcode jobs; other machines differ.

cargo := "nice -n 19 ionice -c 3 cargo"

# Bare `just` lists recipes. It must not run fmt or check.
default:
    @just --list

# Format-check, clippy, nextest (whole workspace), doctests. Does not install.
check:
    cd {{ justfile_directory() }} && {{ cargo }} fmt --all -- --check
    cd {{ justfile_directory() }} && {{ cargo }} clippy --workspace --all-targets -- -D warnings
    cd {{ justfile_directory() }} && {{ cargo }} nextest run --workspace
    cd {{ justfile_directory() }} && {{ cargo }} test --doc

# rustdoc with warnings denied, the same flags docs.rs uses.
docs-check:
    cd {{ justfile_directory() }} && RUSTDOCFLAGS="-D warnings" {{ cargo }} doc --no-deps --workspace

# Man pages and CHANGELOG must name the Cargo.toml version.
version-check:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{ justfile_directory() }}"
    version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)
    status=0
    for page in man/memex.1 man/memex-search.1; do
      if ! grep -qF "\"memex ${version}\"" "$page"; then
        echo "$page does not name memex ${version}" >&2
        status=1
      fi
    done
    if ! grep -q "^## \[${version}\]" CHANGELOG.md; then
      echo "CHANGELOG.md has no ## [${version}] section" >&2
      status=1
    fi
    if [ "$status" -eq 0 ]; then echo "version ${version}: man pages and CHANGELOG agree"; fi
    exit "$status"

# Whole tracked tree private-data scan. Skips with a note if the scanner is not installed.
privacy-check:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{ justfile_directory() }}"
    scanner="${SURMOUNT_PRIVATE_DATA:-$HOME/.local/bin/surmount-private-data}"
    if command -v "$scanner" >/dev/null 2>&1; then
      "$scanner" --tree
      echo "surmount-private-data --tree: clean"
    else
      echo "surmount-private-data not installed; skipped privacy scan" >&2
    fi

# Package and verify the crates.io tarball. Fails on any warning except the dry-run abort.
publish-dry-run:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{ justfile_directory() }}"
    log=$(mktemp)
    trap 'rm -f "$log"' EXIT
    set +e
    {{ cargo }} publish --dry-run --allow-dirty 2>&1 | tee "$log"
    rc=${PIPESTATUS[0]}
    set -e
    if [ "$rc" -ne 0 ]; then echo "cargo publish --dry-run failed (exit $rc)" >&2; exit "$rc"; fi
    if grep '^warning:' "$log" | grep -v '^warning: aborting upload due to dry run$' | grep -q .; then
      echo "unexpected warnings from cargo publish --dry-run:" >&2
      grep '^warning:' "$log" | grep -v '^warning: aborting upload due to dry run$' >&2
      exit 1
    fi
    echo "cargo publish --dry-run: ok, no unexpected warnings"

# Evaluate and build every flake check (package, clippy, fmt, doc, nextest, toolchain pin).
nix-check:
    cd {{ justfile_directory() }} && nix flake check --max-jobs 4 --print-build-logs

# Full pre-release gate, in the same order CI runs it. Preview only; publishes nothing.
release-check: check docs-check version-check privacy-check publish-dry-run nix-check
    @echo "release-check: all gates passed"

# Runs `just check`, then cargo install a stripped `memex` into ~/.local/bin, then man pages.
install:
    just --justfile "{{ justfile_directory() }}/justfile" check
    cd {{ justfile_directory() }} && {{ cargo }} install --path . --locked --force --root "{{ home_directory() }}/.local"
    strip --strip-unneeded "{{ home_directory() }}/.local/bin/memex"
    just --justfile "{{ justfile_directory() }}/justfile" man

# Copy man pages to ~/.local/share/man/man1. View without installing: man -l man/memex.1
man:
    mkdir -p "{{ home_directory() }}/.local/share/man/man1"
    cp "{{ justfile_directory() }}/man/memex.1" "{{ home_directory() }}/.local/share/man/man1/memex.1"
    cp "{{ justfile_directory() }}/man/memex-search.1" "{{ home_directory() }}/.local/share/man/man1/memex-search.1"
    @echo "Installed man pages. View without installing: man -l {{ justfile_directory() }}/man/memex.1"

# rustfmt the crate. Run from any cwd; recipes cd to this justfile's directory.
fmt:
    cd {{ justfile_directory() }} && {{ cargo }} fmt --all

# Resolve crates.io/menhera versions into Cargo.lock. Does not compile.
update:
    cd {{ justfile_directory() }} && {{ cargo }} update

# Zstd levels 1-22 on uncompressed archives under $HOME/memex. Does not delete sources.
# niced 19 + idle I/O. Writes JSONL and markdown under $HOME/memex/bench-zstd/.
# Temps are gio trash'd after each level. Never deletes Downloads.
bench-zstd *args:
    cd {{ justfile_directory() }} && {{ cargo }} run --release -- bench-zstd {{ args }}
