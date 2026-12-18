//! Re-ingesting a source keeps one export-manifest entry.

use std::fs;
use std::path::PathBuf;

use majestic::ingest::ingest;
use majestic::{Archive, SearchFlags, search_query};

fn scratch(label: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("majestic-manifest-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

#[test]
fn re_ingesting_the_same_path_keeps_one_manifest_entry() {
    let dir = scratch("dup");
    let notes = dir.join("notes");
    let more = dir.join("more");
    fs::create_dir_all(&notes).expect("notes");
    fs::create_dir_all(&more).expect("more");
    fs::write(notes.join("a.md"), "# A\n\nfirst gecko note\n").expect("a");
    fs::write(more.join("b.md"), "# B\n\nsecond gecko note\n").expect("b");
    let out = dir.join("n.majestic");

    assert_eq!(
        ingest(&out, std::slice::from_ref(&notes))
            .expect("first")
            .exports,
        1
    );
    fs::write(notes.join("c.md"), "# C\n\nthird gecko note\n").expect("c");
    let again = ingest(&out, std::slice::from_ref(&notes)).expect("again");
    assert_eq!(again.exports, 1, "same path does not add a second entry");
    assert_eq!(again.conversations, 2, "a.md and the new c.md");
    let both = ingest(&out, &[more, notes]).expect("both");
    assert_eq!(
        both.exports, 2,
        "a new path adds one entry, the old one stays one"
    );

    let archive = Archive::open(&out).expect("open");
    let root = archive.root().expect("root");
    assert_eq!(root.exports.len(), 2);
    for record in root.conversations.iter() {
        let index = record.export_index.to_native() as usize;
        assert!(index < root.exports.len(), "export index remapped in range");
        for provenance in record.export_indices.iter() {
            assert!((provenance.to_native() as usize) < root.exports.len());
        }
        let mut seen: Vec<u32> = record
            .export_indices
            .iter()
            .map(|index| index.to_native())
            .collect();
        let before = seen.len();
        seen.dedup();
        assert_eq!(seen.len(), before, "no repeated provenance");
    }
    let flags = SearchFlags {
        ignore_case: true,
        ..SearchFlags::default()
    };
    assert_eq!(
        search_query(&archive, "gecko", flags)
            .expect("search")
            .len(),
        3
    );
}
