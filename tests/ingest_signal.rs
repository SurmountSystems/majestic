//! Signal Desktop export (`signal-export-*/main.jsonl`) ingest.

use std::fs;
use std::path::{Path, PathBuf};

use majestic::ingest::ingest;
use majestic::{Archive, SearchFlags, infer_ingest_scope, search_query};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("MAJESTIC_WORKSPACE_DIR"))
        .join("tests/fixtures/tiny-signal")
        .join(name)
}

fn first_export() -> PathBuf {
    fixture("signal-export-2026-01-01-00-00-00")
}

fn second_export() -> PathBuf {
    fixture("signal-export-2026-02-01-00-00-00")
}

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("majestic-signal-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn insensitive() -> SearchFlags {
    SearchFlags {
        ignore_case: true,
        ..SearchFlags::default()
    }
}

fn hits(archive: &Path, pattern: &str) -> Vec<majestic::SearchHit> {
    let archive = Archive::open(archive).expect("open archive");
    search_query(&archive, pattern, insensitive()).expect("search")
}

#[test]
fn signal_scope_is_social_signal_with_username_stem() {
    let scope = infer_ingest_scope(&first_export()).expect("infer folder");
    assert_eq!(scope.service, "social/signal");
    assert_eq!(
        scope.account, "synthuser",
        "numeric discriminator .42 is dropped"
    );
    let file = infer_ingest_scope(&first_export().join("main.jsonl")).expect("infer file");
    assert_eq!(file, scope);
}

#[test]
fn signal_message_keeps_chat_title_sender_and_date() {
    let dir = scratch("title");
    let out = dir.join("synthuser.majestic");
    let report = ingest(&out, &[first_export()]).expect("ingest signal");
    assert_eq!(report.exports, 1);
    assert_eq!(
        report.conversations, 3,
        "three chats: Alice, Synth Group, Note to Self"
    );
    let found = hits(&out, "HyperDrive gizmo");
    assert_eq!(found.len(), 1, "got {found:?}");
    let hit = &found[0];
    assert_eq!(hit.title.as_deref(), Some("Synth Group"));
    assert_eq!(
        hit.sender.as_deref(),
        Some("Synth User"),
        "self author uses the account name"
    );
    assert_eq!(
        hit.conversation_id.as_deref(),
        Some("signal:group:Synth Group")
    );
    let date = hit.date.as_deref().expect("message date");
    assert!(
        date.starts_with("2026-07-1"),
        "dateSent 1783800000123 is 2026-07-11 UTC; got {date}"
    );
    let note = hits(&out, "kibble");
    assert_eq!(note.len(), 1);
    assert_eq!(note[0].title.as_deref(), Some("Note to Self"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn signal_attachments_polls_and_names_are_searchable() {
    let dir = scratch("attach");
    let out = dir.join("synthuser.majestic");
    ingest(&out, &[first_export()]).expect("ingest signal");
    let attachment = hits(&out, "lizard.png");
    assert_eq!(
        attachment.len(),
        1,
        "attachment metadata line is searchable"
    );
    assert!(
        attachment[0]
            .span_text
            .contains("[attachment: lizard.png (image/png)]")
    );
    assert_eq!(attachment[0].sender.as_deref(), Some("Alice Example"));
    assert_eq!(attachment[0].title.as_deref(), Some("Alice Example"));
    let poll = hits(&out, "catfooding day");
    assert_eq!(poll.len(), 1);
    assert!(poll[0].span_text.contains("- Friday"));
    assert_eq!(
        poll[0].sender.as_deref(),
        Some("Bob"),
        "nickname wins over profile name"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn two_signal_exports_merge_by_stable_ids() {
    let dir = scratch("merge");
    let out = dir.join("synthuser.majestic");
    let report = ingest(&out, &[first_export(), second_export()]).expect("ingest both");
    assert_eq!(report.exports, 2);
    assert_eq!(
        report.conversations, 3,
        "renumbered recipient and chat ids still map to the same three chats"
    );
    let hyperdrive = hits(&out, "HyperDrive");
    assert_eq!(
        hyperdrive.len(),
        1,
        "same message in two exports is one hit: {hyperdrive:?}"
    );
    assert_eq!(hits(&out, "new message after export one").len(), 1);
    let archive = Archive::open(&out).expect("open");
    let root = archive.deserialize_root().expect("root");
    let group = root
        .conversations
        .iter()
        .find(|record| record.item.conversation.title.as_deref() == Some("Synth Group"))
        .expect("group chat");
    assert_eq!(
        group.item.responses.len(),
        5,
        "HyperDrive, poll, group update, care sheets, and the new message; no duplicates"
    );
    // Export-local ids are rewritten to stable keys in the kept item.
    let poll = group
        .item
        .responses
        .iter()
        .find(|item| item.response.extra.contains_key("poll"))
        .expect("poll item");
    let encoded = serde_json::to_string(&poll.response.extra).expect("encode");
    assert!(
        encoded.contains("e164:+15550001111"),
        "authorId rewritten: {encoded}"
    );
    assert!(
        encoded.contains("aci:AAAA1111"),
        "voterId rewritten: {encoded}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn re_ingest_into_existing_archive_adds_only_new_messages() {
    let dir = scratch("reingest");
    let out = dir.join("synthuser.majestic");
    ingest(&out, &[first_export()]).expect("first");
    ingest(&out, &[second_export()]).expect("second merges into the first");
    assert_eq!(hits(&out, "HyperDrive").len(), 1);
    assert_eq!(hits(&out, "new message after export one").len(), 1);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn signal_attachment_files_are_indexed_with_cheap_text() {
    let dir = scratch("files");
    let out = dir.join("synthuser.majestic");
    ingest(&out, &[first_export()]).expect("ingest signal");
    let name = hits(&out, "gecko-care.txt");
    assert_eq!(name.len(), 1, "file name is searchable: {name:?}");
    assert!(
        name[0]
            .span_text
            .contains("[attachment: gecko-care.txt (text/plain, 65 B)]"),
        "name, type and size: {}",
        name[0].span_text
    );
    assert_eq!(name[0].title.as_deref(), Some("Synth Group"));
    assert!(
        name[0]
            .date
            .as_deref()
            .is_some_and(|date| date.starts_with("2023-11-1"))
    );
    let text = hits(&out, "mist the enclosure");
    assert_eq!(text.len(), 1, "plain text body is searchable");
    if std::process::Command::new("pdftotext")
        .arg("-v")
        .output()
        .is_ok()
    {
        let pdf = hits(&out, "terrarium checklist");
        assert_eq!(pdf.len(), 1, "PDF text via pdftotext");
        assert!(
            pdf[0]
                .span_text
                .contains("[attachment: terrarium.pdf (application/pdf, 622 B)]")
        );
    }
    let archive = Archive::open(&out).expect("open");
    let root = archive.deserialize_root().expect("root");
    let encoded = root
        .conversations
        .iter()
        .flat_map(|record| record.item.responses.iter())
        .filter_map(|item| item.response.extra.get("attachment_files"))
        .map(|files| serde_json::to_string(files).expect("encode"))
        .find(|encoded| encoded.contains("gecko-care.txt"))
        .expect("attachment metadata for the care sheets");
    assert!(
        encoded.contains("\"file_name\":\"gecko-care.txt\""),
        "{encoded}"
    );
    assert!(
        encoded.contains("\"content_type\":\"text/plain\""),
        "{encoded}"
    );
    assert!(encoded.contains("\"size\":65"), "{encoded}");
    assert!(
        encoded.contains("27b73cb273dc66ce7149c3d5a62cfbd6f569ccda9733832a179d3c97a888b85a"),
        "sha256 hex links the file: {encoded}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn export_without_media_reads_files_from_a_sibling_export() {
    let dir = scratch("sibling");
    let out = dir.join("synthuser.majestic");
    ingest(&out, &[second_export()]).expect("second export has no files/");
    assert_eq!(
        hits(&out, "mist the enclosure").len(),
        1,
        "text found through the sibling export's files/"
    );
    ingest(&out, &[first_export()]).expect("then the first");
    assert_eq!(
        hits(&out, "mist the enclosure").len(),
        1,
        "same attachment text in both exports is one hit"
    );
    let _ = fs::remove_dir_all(&dir);
}
