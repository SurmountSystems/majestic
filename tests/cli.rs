//! The installed `memex` binary, run the way a person would.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn fake_home(label: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("majestic-cli-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(home.join(".config")).expect("fake home");
    home
}

/// The `memex` binary built next to the test profile directory. These tests are a
/// separate workspace member, so `CARGO_BIN_EXE_memex` is not set for them.
fn memex_bin() -> PathBuf {
    let exe = std::env::current_exe().expect("test executable path");
    for dir in exe.ancestors().skip(1) {
        let candidate = dir.join(format!("memex{}", std::env::consts::EXE_SUFFIX));
        if candidate.is_file() {
            return candidate;
        }
    }
    panic!("memex binary not found above {}", exe.display());
}

fn memex(home: &Path, args: &[&str]) -> Output {
    Command::new(memex_bin())
        .args(args)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env_remove("MEMEX_CONFIG")
        .env("MEMEX_LOG", "error")
        .output()
        .expect("run memex")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn signal_fixture() -> String {
    PathBuf::from(env!("MAJESTIC_WORKSPACE_DIR"))
        .join("tests/fixtures/tiny-signal/signal-export-2026-01-01-00-00-00")
        .display()
        .to_string()
}

#[test]
fn bare_ingest_refuses_to_sweep_home_and_points_at_update() {
    let home = fake_home("bare-ingest");
    let output = memex(&home, &["ingest"]);
    assert!(!output.status.success());
    let err = stderr(&output);
    assert!(err.contains("memex update"), "got {err}");
    assert!(err.contains("--scan-home"), "got {err}");
    assert!(!home.join("memex").exists(), "nothing written");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn search_defaults_to_every_archive_ignoring_case_with_readable_output() {
    let home = fake_home("search");
    let ingest = memex(&home, &["ingest", &signal_fixture()]);
    assert!(ingest.status.success(), "{}", stderr(&ingest));
    assert!(
        home.join("memex/social/signal/synthuser.majestic")
            .is_file()
    );

    let found = memex(&home, &["search", "hyperdrive gizmo"]);
    assert!(found.status.success(), "{}", stderr(&found));
    let text = stdout(&found);
    assert!(text.contains("[social/signal/synthuser]"), "got {text}");
    assert!(text.contains("Synth Group"), "chat title shown: {text}");
    assert!(text.contains("from Synth User"), "sender shown: {text}");
    assert!(text.contains("2026-07-1"), "date shown: {text}");
    assert!(text.contains("1 result from 1 archives"), "footer: {text}");

    let exact = memex(&home, &["search", "--case-sensitive", "hyperdrive"]);
    assert!(exact.status.success());
    assert!(
        stdout(&exact).contains("No matches"),
        "got {}",
        stdout(&exact)
    );

    let scoped = memex(&home, &["search", "-s", "signal", "kibble"]);
    assert!(
        stdout(&scoped).contains("Note to Self"),
        "got {}",
        stdout(&scoped)
    );

    let missing = memex(&home, &["search", "-s", "telegram", "kibble"]);
    assert!(!missing.status.success());
    assert!(
        stderr(&missing).contains("no archives match"),
        "got {}",
        stderr(&missing)
    );

    let bogus = memex(&home, &["search", "-s", "myspace", "kibble"]);
    assert!(!bogus.status.success());
    assert!(
        stderr(&bogus).contains("unknown source"),
        "got {}",
        stderr(&bogus)
    );

    let bad = memex(&home, &["search", "/foo(/"]);
    assert!(!bad.status.success());
    assert!(
        stderr(&bad).contains("invalid search pattern"),
        "got {}",
        stderr(&bad)
    );

    let json = memex(&home, &["search", "--format", "json", "kibble"]);
    let value: serde_json::Value = serde_json::from_slice(&json.stdout).expect("json");
    assert_eq!(value["hits"][0]["occurrences"][0]["title"], "Note to Self");

    let limited = memex(&home, &["search", "-n", "1", "a"]);
    assert!(
        stdout(&limited).contains("Show all with -n 0"),
        "got {}",
        stdout(&limited)
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn stats_without_arguments_lists_archives_and_missing_archive_is_clear() {
    let home = fake_home("stats");
    let empty = memex(&home, &["stats"]);
    assert!(!empty.status.success());
    assert!(
        stderr(&empty).contains("memex update"),
        "got {}",
        stderr(&empty)
    );
    memex(&home, &["ingest", &signal_fixture()]);
    let table = memex(&home, &["stats"]);
    assert!(table.status.success(), "{}", stderr(&table));
    let text = stdout(&table);
    assert!(text.contains("social/signal/synthuser"), "got {text}");
    assert!(text.contains("1 archives, 3 conversations"), "got {text}");
    let missing = memex(&home, &["search", "x", "/nonexistent/a.majestic"]);
    assert!(!missing.status.success());
    assert!(
        stderr(&missing).contains("archive not found"),
        "got {}",
        stderr(&missing)
    );
    let missing_stats = memex(&home, &["stats", "/nonexistent/a.majestic"]);
    assert!(!missing_stats.status.success());
    assert!(
        stderr(&missing_stats).contains("archive not found"),
        "got {}",
        stderr(&missing_stats)
    );
    let one = memex(&home, &["search", "-s", "signal/synthuser", "kibble"]);
    assert!(one.status.success(), "{}", stderr(&one));
    let wrong = memex(&home, &["search", "-s", "signal/nobody", "kibble"]);
    assert!(
        !wrong.status.success(),
        "an account that does not exist is an error"
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn update_dry_run_lists_sources_and_writes_nothing() {
    let home = fake_home("update");
    let downloads = home
        .join("Downloads")
        .join("signal-export-2026-01-01-00-00-00");
    fs::create_dir_all(&downloads).expect("downloads");
    fs::copy(
        PathBuf::from(signal_fixture()).join("main.jsonl"),
        downloads.join("main.jsonl"),
    )
    .expect("copy fixture");
    let dry = memex(&home, &["update", "--dry-run"]);
    assert!(dry.status.success(), "{}", stderr(&dry));
    let text = stdout(&dry);
    assert!(
        text.contains("social/signal/synthuser.majestic"),
        "got {text}"
    );
    assert!(text.contains("new archive"), "got {text}");
    assert!(!home.join("memex").exists());
    let real = memex(&home, &["refresh"]);
    assert!(real.status.success(), "{}", stderr(&real));
    assert!(stdout(&real).contains("wrote social/signal/synthuser.majestic"));
    let again = memex(&home, &["update"]);
    assert!(
        stdout(&again).contains("every archive is up to date"),
        "got {}",
        stdout(&again)
    );
    let _ = fs::remove_dir_all(&home);
}
