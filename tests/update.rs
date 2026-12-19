//! `memex update` discovery: vaults, reports, export roots, and change detection.

use std::fs;
use std::path::{Path, PathBuf};

use majestic::config::Config;
use majestic::update::{
    SourceState, UpdateOptions, discover_known_sources, discover_vaults_and_reports, run_update,
};
use majestic::{Archive, SearchFlags, search_query};

fn manifest() -> PathBuf {
    PathBuf::from(env!("MAJESTIC_WORKSPACE_DIR"))
}

fn fake_home(label: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("majestic-update-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(&home).expect("fake home");
    home
}

fn process_user() -> String {
    std::env::var("USER")
        .ok()
        .filter(|user| !user.is_empty())
        .or_else(|| {
            std::env::var("USERNAME")
                .ok()
                .filter(|user| !user.is_empty())
        })
        .expect("USER or USERNAME must be set for process-account inference")
}

fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, body).expect("write");
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("mkdir");
    for entry in fs::read_dir(from).expect("read fixture") {
        let entry = entry.expect("entry");
        let dest = to.join(entry.file_name());
        if entry.file_type().expect("type").is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            fs::copy(entry.path(), dest).expect("copy");
        }
    }
}

fn vault_with_nested_notes(home: &Path) -> PathBuf {
    let vault = home.join("Documents").join("Synth Vault");
    write(&vault.join(".obsidian").join("app.json"), "{}");
    write(&vault.join(".obsidian").join("not-a-note.md"), "# config");
    write(&vault.join("top.md"), "# Top\ncatfooding top");
    write(
        &vault.join("a").join("b").join("c").join("deep.md"),
        "deep catfooding",
    );
    write(
        &vault.join(".trash").join("old.md"),
        "trashed catfooding note",
    );
    write(
        &vault.join("Folder With Spaces").join("spaced.md"),
        "spaced catfooding",
    );
    write(&vault.join("image.png"), "not markdown");
    vault
}

#[test]
fn finds_every_vault_and_reports_dir_but_not_fixtures_or_caches() {
    let home = fake_home("discover");
    let vault = vault_with_nested_notes(&home);
    let nested_project_vault = home.join("Projects").join("notes").join("Work Vault");
    write(
        &nested_project_vault.join(".obsidian").join("app.json"),
        "{}",
    );
    write(&nested_project_vault.join("w.md"), "work");
    write(
        &home
            .join("Projects")
            .join("crate")
            .join("tests")
            .join("fixtures")
            .join("tiny-obsidian")
            .join(".obsidian")
            .join("app.json"),
        "{}",
    );
    write(
        &home
            .join(".cache")
            .join("v")
            .join(".obsidian")
            .join("app.json"),
        "{}",
    );
    write(
        &home
            .join("node_modules")
            .join("pkg")
            .join(".obsidian")
            .join("app.json"),
        "{}",
    );
    let reports = home.join(".agents").join("reports");
    write(&reports.join("r.md"), "report");
    let project_reports = home
        .join("Projects")
        .join("p")
        .join(".agents")
        .join("reports");
    write(&project_reports.join("r.md"), "report");
    let (vaults, found_reports) = discover_vaults_and_reports(&home, &Config::crate_defaults());
    assert_eq!(vaults, vec![vault.clone(), nested_project_vault]);
    assert_eq!(found_reports, vec![reports, project_reports]);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn every_markdown_file_in_a_vault_is_ingested_including_nested_and_hidden() {
    let home = fake_home("vault-ingest");
    let vault = vault_with_nested_notes(&home);
    let out = home
        .join("memex")
        .join("notes")
        .join("obsidian")
        .join("Synth Vault.majestic");
    let report = majestic::ingest::ingest(&out, &[vault]).expect("ingest vault");
    assert_eq!(
        report.conversations, 4,
        "top.md, a/b/c/deep.md, .trash/old.md, Folder With Spaces/spaced.md; not .obsidian/"
    );
    let archive = Archive::open(&out).expect("open");
    let found = search_query(
        &archive,
        "catfooding",
        SearchFlags {
            ignore_case: true,
            ..SearchFlags::default()
        },
    )
    .expect("search");
    assert_eq!(found.len(), 4, "got {found:?}");
    assert!(
        found.iter().all(|hit| hit.date.is_some()),
        "notes carry file times"
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn update_plans_ingests_then_reports_unchanged() {
    let home = fake_home("plan");
    let config = Config::crate_defaults();
    copy_dir(
        &manifest().join("tests/fixtures/tiny-signal/signal-export-2026-01-01-00-00-00"),
        &home
            .join("Downloads")
            .join("signal-export-2026-01-01-00-00-00"),
    );
    copy_dir(
        &manifest().join("tests/fixtures/tiny-telegram"),
        &home
            .join("Downloads")
            .join("Telegram Desktop")
            .join("ChatExport_2026-01-01"),
    );
    write(
        &home
            .join("Downloads")
            .join("Telegram Desktop")
            .join("ChatExport_2026-01-02")
            .join("result.json"),
        "{\n \"name\": \"cut off\",\n \"type\": \"private_supergroup\",\n \"id\": 5,\n \"messages\": [\n",
    );
    vault_with_nested_notes(&home);

    let plan = discover_known_sources(&home, &config, false).expect("plan");
    let state_of = |plan: &[majestic::update::KnownSource], needle: &str| {
        plan.iter()
            .find(|source| source.path.display().to_string().contains(needle))
            .map(|source| source.state)
    };
    assert_eq!(
        state_of(&plan, "signal-export"),
        Some(SourceState::NewArchive)
    );
    assert_eq!(
        state_of(&plan, "ChatExport_2026-01-01"),
        Some(SourceState::NewArchive)
    );
    assert_eq!(
        state_of(&plan, "Synth Vault"),
        Some(SourceState::NewArchive)
    );
    assert_eq!(
        state_of(&plan, "ChatExport_2026-01-02"),
        Some(SourceState::Unreadable),
        "a truncated result.json is reported, not silently dropped"
    );
    let signal = plan
        .iter()
        .find(|source| source.service == "social/signal")
        .expect("signal source");
    assert_eq!(
        signal.archive,
        home.join("memex/social/signal/synthuser.majestic")
    );

    let mut printed = Vec::new();
    let dry = run_update(
        &home,
        &config,
        &UpdateOptions {
            dry_run: true,
            ..UpdateOptions::default()
        },
        &mut printed,
    )
    .expect("dry run");
    assert!(dry.reports.is_empty());
    assert!(!home.join("memex").exists(), "dry run writes nothing");
    let text = String::from_utf8(printed).expect("utf8");
    assert!(text.contains("[dry run]"), "got {text}");
    assert!(text.contains("unreadable"), "got {text}");
    assert!(
        text.contains("interrupted Telegram export: result.json is only")
            && text.contains("chat \"cut off\" (id 5)"),
        "a header-only result.json says the export was interrupted: {text}"
    );

    let mut printed = Vec::new();
    let summary =
        run_update(&home, &config, &UpdateOptions::default(), &mut printed).expect("update");
    assert!(summary.failures.is_empty(), "{:?}", summary.failures);
    assert_eq!(summary.reports.len(), 3, "signal, telegram, vault");
    assert!(
        home.join("memex/social/signal/synthuser.majestic")
            .is_file()
    );
    assert!(
        home.join("memex/notes/obsidian/Synth Vault.majestic")
            .is_file()
    );

    let again = discover_known_sources(&home, &config, false).expect("second plan");
    for source in again
        .iter()
        .filter(|source| source.state != SourceState::Unreadable)
    {
        assert_eq!(
            source.state,
            SourceState::Unchanged,
            "{} should be unchanged",
            source.path.display()
        );
    }

    // A second Signal export is a new source for the same archive.
    copy_dir(
        &manifest().join("tests/fixtures/tiny-signal/signal-export-2026-02-01-00-00-00"),
        &home
            .join("Downloads")
            .join("signal-export-2026-02-01-00-00-00"),
    );
    let third = discover_known_sources(&home, &config, false).expect("third plan");
    assert_eq!(
        state_of(&third, "signal-export-2026-02-01"),
        Some(SourceState::NotIngested)
    );
    let mut printed = Vec::new();
    let backups = home.join("backups");
    let summary = run_update(
        &home,
        &config,
        &UpdateOptions {
            sources: vec!["signal".into()],
            backup_dir: Some(backups.clone()),
            ..UpdateOptions::default()
        },
        &mut printed,
    )
    .expect("signal-only update");
    assert_eq!(summary.reports.len(), 1);
    assert!(
        backups.join("social/signal/synthuser.majestic").is_file(),
        "archive copied before rewrite"
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn update_discovers_grok_oss_session_dir_on_dry_run() {
    let home = fake_home("session-dir");
    let config = Config::crate_defaults();
    copy_dir(
        &manifest().join("tests/fixtures/tiny-session"),
        &home
            .join(".grok")
            .join("sessions")
            .join("synthetic-session-1"),
    );
    let mut printed = Vec::new();
    let dry = run_update(
        &home,
        &config,
        &UpdateOptions {
            dry_run: true,
            ..UpdateOptions::default()
        },
        &mut printed,
    )
    .expect("dry run");
    assert!(dry.reports.is_empty());
    let text = String::from_utf8(printed).expect("utf8");
    let account = process_user();
    let archive = home
        .join("memex")
        .join("agents")
        .join("grok-oss")
        .join(format!("{account}.majestic"));
    assert!(
        !archive.exists(),
        "dry run leaves archive missing, got {text}"
    );
    assert!(!home.join("memex").exists(), "dry run writes nothing");
    assert!(text.contains("[dry run]"), "got {text}");
    assert!(
        text.contains(&format!("agents/grok-oss/{account}.majestic")),
        "got {text}"
    );
    let _ = fs::remove_dir_all(&home);
}
