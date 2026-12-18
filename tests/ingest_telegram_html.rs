//! Telegram Desktop HTML exports (`ChatExport_*/messages*.html`) ingest.

use std::fs;
use std::path::{Path, PathBuf};

use majestic::ingest::ingest;
use majestic::{Archive, SearchFlags, infer_ingest_scope, search_query};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("MAJESTIC_WORKSPACE_DIR"))
        .join("tests/fixtures/tiny-telegram-html")
        .join(name)
}

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("majestic-tghtml-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn hits(archive: &Path, pattern: &str) -> Vec<majestic::SearchHit> {
    let archive = Archive::open(archive).expect("open archive");
    let flags = SearchFlags {
        ignore_case: true,
        ..SearchFlags::default()
    };
    search_query(&archive, pattern, flags).expect("search")
}

#[test]
fn html_export_scope_is_social_telegram() {
    let scope = infer_ingest_scope(&fixture("ChatExport_2026-01-01")).expect("infer dir");
    assert_eq!(scope.service, "social/telegram");
    let file = infer_ingest_scope(&fixture("ChatExport_2026-01-01").join("messages.html"))
        .expect("infer file");
    assert_eq!(file, scope);
}

#[test]
fn html_pages_become_one_chat_with_senders_dates_and_text() {
    let dir = scratch("pages");
    let out = dir.join("t.majestic");
    let report = ingest(&out, &[fixture("ChatExport_2026-01-01")]).expect("ingest html");
    assert_eq!(report.exports, 1);
    assert_eq!(report.conversations, 1);

    let found = hits(&out, "gecko plan");
    assert_eq!(found.len(), 1, "tags are stripped: {found:?}");
    let hit = &found[0];
    assert_eq!(hit.title.as_deref(), Some("Synth Lizard Club"));
    assert_eq!(hit.sender.as_deref(), Some("Synth User"));
    assert_eq!(
        hit.conversation_id.as_deref(),
        Some("telegram-html:Synth Lizard Club")
    );
    assert!(hit.date.as_deref().is_some_and(|date| !date.is_empty()));
    assert_eq!(hits(&out, "line two & more").len(), 1, "br and entities");

    let joined = hits(&out, "basking lamps");
    assert_eq!(
        joined[0].sender.as_deref(),
        Some("Synth User"),
        "joined message keeps the previous sender"
    );
    let second_page = hits(&out, "terrarium humidity");
    assert_eq!(second_page.len(), 1, "messages2.html is read");
    assert_eq!(second_page[0].sender.as_deref(), Some("Alice"));
    let forwarded = hits(&out, "UVB bulbs");
    assert_eq!(
        forwarded[0].sender.as_deref(),
        Some("Alice"),
        "a joined forward belongs to the sender above, not the original author"
    );
    assert_eq!(hits(&out, "invited Alice").len(), 1, "service text kept");
    assert_eq!(
        hits(&out, "\"[media: Photo\"").len(),
        1,
        "media kept as a metadata line"
    );
    assert!(
        hits(&out, "1 January 2026").is_empty(),
        "date separators dropped"
    );
}

#[test]
fn two_html_exports_of_one_chat_merge_by_message_id() {
    let dir = scratch("merge");
    let out = dir.join("t.majestic");
    ingest(&out, &[fixture("ChatExport_2026-01-01")]).expect("first");
    let report = ingest(&out, &[fixture("ChatExport_2026-02-01")]).expect("second");
    assert_eq!(report.conversations, 1, "same chat name merges");
    assert_eq!(
        hits(&out, "terrarium humidity").len(),
        1,
        "overlap kept once"
    );
    assert_eq!(hits(&out, "only in export two").len(), 1);
    assert_eq!(hits(&out, "gecko plan").len(), 1, "older messages kept");
}
