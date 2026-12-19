//! Search over a large archive (parallel span chunks) and the anchored AND.

use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use majestic::ingest::ingest;
use majestic::{
    Archive, SearchFlags, search_all_archives_tuned, search_all_archives_with_threads,
    search_query, validation_stamp_path,
};

/// A temporary directory removed when the guard drops (also on panic), so
/// repeated runs do not fill the temp filesystem.
struct Scratch {
    /// Removed on drop.
    root: PathBuf,
    /// Path handed to the test (the root itself or a directory inside it).
    path: PathBuf,
}

impl std::ops::Deref for Scratch {
    type Target = PathBuf;

    fn deref(&self) -> &PathBuf {
        &self.path
    }
}

impl AsRef<std::path::Path> for Scratch {
    fn as_ref(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn scratch(label: &str) -> Scratch {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let unique = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "majestic-perf-{label}-{}-{unique}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("scratch dir");
    Scratch {
        root: dir.clone(),
        path: dir,
    }
}

impl Scratch {
    /// Point the exposed path at a directory inside the scratch root.
    fn with_path(mut self, path: PathBuf) -> Scratch {
        Scratch {
            root: std::mem::take(&mut self.root),
            path,
        }
    }
}

fn insensitive() -> SearchFlags {
    SearchFlags {
        ignore_case: true,
        ..SearchFlags::default()
    }
}

/// 8,000 notes is more than 16,384 spans (title, summary, body each), so the
/// scan runs as several parallel chunks.
fn big_archive() -> (Scratch, Archive) {
    let dir = scratch("big");
    let notes = dir.join("notes");
    fs::create_dir_all(&notes).expect("notes dir");
    for index in 0..8_000 {
        let mut body = format!("# Note {index}\n\nfiller line {index} about lizards\n");
        if index % 1000 == 7 {
            body.push_str("second line mentions Hyperdrive and the gizmo together\n");
        }
        if index % 1000 == 8 {
            body.push_str("only hyperdrive here\n");
        }
        // A long line with neither term: the old unanchored AND rescanned it
        // once per byte.
        body.push_str(&"x".repeat(2_000));
        body.push('\n');
        fs::write(notes.join(format!("n{index:05}.md")), body).expect("write note");
    }
    let out = dir.join("big.majestic");
    ingest(&out, &[notes]).expect("ingest notes");
    let archive = Archive::open(&out).expect("open");
    (dir.with_path(out), archive)
}

#[test]
fn big_archive_search_matches_the_serial_expectation_and_is_fast() {
    let (_path, archive) = big_archive();
    let started = Instant::now();
    let and_hits = search_query(&archive, "HyperDrive gizmo", insensitive()).expect("AND search");
    let literal = search_query(&archive, "hyperdrive", insensitive()).expect("literal search");
    let elapsed = started.elapsed();
    assert_eq!(
        and_hits.len(),
        8,
        "terms on a later line of a message still match: {and_hits:?}"
    );
    assert_eq!(literal.len(), 16, "8 notes with both lines, 8 with one");
    let mut ids: Vec<_> = and_hits
        .iter()
        .filter_map(|hit| hit.title.clone())
        .collect();
    let sorted = {
        let mut copy = ids.clone();
        copy.sort();
        copy
    };
    ids.sort();
    assert_eq!(ids, sorted);
    assert!(
        elapsed.as_secs() < 30,
        "searching 8,000 notes took {elapsed:?}; the AND must be anchored"
    );
}

#[test]
fn anchored_and_matches_any_term_order_and_rejects_partial_lines() {
    let dir = scratch("and");
    let notes = dir.join("notes");
    fs::create_dir_all(&notes).expect("notes dir");
    fs::write(notes.join("a.md"), "# A\n\nzebra then apple\n").expect("a");
    fs::write(
        notes.join("b.md"),
        "# B\n\napple only\nzebra on another line\n",
    )
    .expect("b");
    fs::write(notes.join("c.md"), "# C\n\nAPPLE and ZEBRA\n").expect("c");
    let out = dir.join("and.majestic");
    ingest(&out, &[notes]).expect("ingest");
    let archive = Archive::open(&out).expect("open");
    let hits = search_query(&archive, "apple AND zebra", insensitive()).expect("search");
    let mut titles: Vec<_> = hits.iter().filter_map(|hit| hit.title.clone()).collect();
    titles.sort();
    titles.dedup();
    assert_eq!(titles, vec!["A".to_owned(), "C".to_owned()], "got {hits:?}");
    let or_hits = search_query(&archive, "apple OR nothing AND here", insensitive()).expect("or");
    assert_eq!(or_hits.len(), 3, "OR with an AND group: {or_hits:?}");
}

#[test]
fn open_for_search_skips_the_payload_check_but_root_still_validates() {
    let dir = scratch("lazy");
    let notes = dir.join("notes");
    fs::create_dir_all(&notes).expect("notes dir");
    fs::write(notes.join("a.md"), "# A\n\nhello lazy open\n").expect("a");
    let out = dir.join("lazy.majestic");
    ingest(&out, &[notes]).expect("ingest");
    let strict = Archive::open(&out).expect("open");
    let lazy = Archive::open_for_search(&out).expect("open for search");
    assert_eq!(strict.text().expect("text"), lazy.text().expect("text"));
    assert_eq!(
        strict.span_count().expect("spans"),
        lazy.span_count().expect("spans")
    );
    assert!(lazy.root().is_ok(), "payload reads still go through root()");
    let hits = search_query(&lazy, "lazy open", insensitive()).expect("search");
    assert_eq!(hits.len(), 1);
    let none = search_query(&lazy, "nothing like this", insensitive()).expect("search");
    assert!(none.is_empty());
}

/// A memex dir with one archive big enough for parallel span chunks and
/// several small ones, so archive jobs and chunks both run in parallel.
fn memex_with_many_archives() -> Scratch {
    let dir = scratch("many");
    let memex = dir.join("memex");
    let big_notes = dir.join("big-notes");
    fs::create_dir_all(&big_notes).expect("notes dir");
    for index in 0..7_000 {
        let mut body = format!("# Note {index}\n\nfiller line {index} about lizards\n");
        if index % 700 == 3 {
            body.push_str("Hyperdrive and the gizmo share this line\n");
        }
        fs::write(big_notes.join(format!("n{index:05}.md")), body).expect("write note");
    }
    let big = memex.join("notes/obsidian/Big.majestic");
    fs::create_dir_all(big.parent().expect("parent")).expect("dirs");
    ingest(&big, &[big_notes]).expect("ingest big");
    for vault in 0..6 {
        let notes = dir.join(format!("small-{vault}"));
        fs::create_dir_all(&notes).expect("notes dir");
        for note in 0..20 {
            let extra = if note % 7 == vault % 7 {
                " hyperdrive gizmo"
            } else {
                ""
            };
            fs::write(
                notes.join(format!("s{note}.md")),
                format!("# Small {vault}-{note}\n\nlizards in vault {vault}{extra}\n"),
            )
            .expect("write small");
        }
        let out = memex.join(format!("notes/obsidian/Small{vault}.majestic"));
        ingest(&out, &[notes]).expect("ingest small");
    }
    // Letters PCRE2 caseless folds to ASCII (KELVIN SIGN, LONG S) and a
    // non-ASCII term, for the prefilter equivalence test.
    let unicode = dir.join("unicode");
    fs::create_dir_all(&unicode).expect("unicode dir");
    fs::write(
        unicode.join("k.md"),
        "# Kelvin\n\n\u{212A}elvin scale notes\n",
    )
    .expect("k");
    fs::write(
        unicode.join("s.md"),
        "# Long s\n\n\u{017F}procket archaic spelling\n",
    )
    .expect("s");
    fs::write(
        unicode.join("c.md"),
        "# Cafe\n\nCAF\u{c9} meeting about lizards\n",
    )
    .expect("c");
    ingest(memex.join("notes/obsidian/Unicode.majestic"), &[unicode]).expect("ingest unicode");
    dir.with_path(memex)
}

fn group_hit_count(groups: &[majestic::SearchGroup]) -> usize {
    groups.iter().map(|group| group.hits.len()).sum()
}

fn sorted_span_texts(groups: &[majestic::SearchGroup]) -> Vec<String> {
    let mut texts: Vec<String> = groups
        .iter()
        .flat_map(|group| group.hits.iter().map(|hit| hit.span_text.clone()))
        .collect();
    texts.sort();
    texts
}

fn sorted_unique_titles(groups: &[majestic::SearchGroup]) -> Vec<String> {
    let mut titles: Vec<String> = groups
        .iter()
        .flat_map(|group| group.hits.iter().filter_map(|hit| hit.title.clone()))
        .collect();
    titles.sort();
    titles.dedup();
    titles
}

fn hyperdrive_gizmo_note_indexes() -> impl Iterator<Item = usize> {
    (0..7_000).filter(|index| index % 700 == 3)
}

fn hyperdrive_gizmo_phrase_bodies() -> Vec<String> {
    let mut bodies: Vec<String> = hyperdrive_gizmo_note_indexes()
        .map(|index| {
            format!(
                "# Note {index}\n\nfiller line {index} about lizards\nHyperdrive and the gizmo share this line\n"
            )
        })
        .collect();
    bodies.sort();
    bodies
}

fn hyperdrive_gizmo_titles() -> Vec<String> {
    let mut titles: Vec<String> = hyperdrive_gizmo_note_indexes()
        .map(|index| format!("Note {index}"))
        .collect();
    for vault in 0..6 {
        for note in 0..20 {
            if note % 7 == vault % 7 {
                titles.push(format!("Small {vault}-{note}"));
            }
        }
    }
    titles.sort();
    titles
}

fn decimal_has_triple_repeat(index: usize) -> bool {
    let digits = index.to_string().into_bytes();
    digits
        .windows(3)
        .any(|window| window[0] == window[1] && window[1] == window[2])
}

#[test]
fn long_phrase_search_matches_serial_expectation_and_is_fast() {
    majestic::logging::init();
    let memex = memex_with_many_archives();
    let phrase = "Hyperdrive and the gizmo";
    let literal = SearchFlags {
        fixed_strings: true,
        ..insensitive()
    };
    let started = Instant::now();
    let serial =
        search_all_archives_with_threads(&memex, phrase, literal, 1).expect("serial -F phrase");
    let parallel =
        search_all_archives_with_threads(&memex, phrase, literal, 8).expect("parallel -F phrase");
    let slash_serial =
        search_all_archives_with_threads(&memex, "/Hyperdrive and the gizmo/", insensitive(), 1)
            .expect("serial slash phrase");
    let slash_parallel =
        search_all_archives_with_threads(&memex, "/Hyperdrive and the gizmo/", insensitive(), 8)
            .expect("parallel slash phrase");
    let elapsed = started.elapsed();
    assert_eq!(
        serial, parallel,
        "-F phrase: 8 threads must match the serial search exactly"
    );
    assert_eq!(
        slash_serial, slash_parallel,
        "slash-wrapped phrase: 8 threads must match the serial search exactly"
    );
    let expected_bodies = hyperdrive_gizmo_phrase_bodies();
    let mut expected_titles: Vec<String> = hyperdrive_gizmo_note_indexes()
        .map(|index| format!("Note {index}"))
        .collect();
    expected_titles.sort();
    assert_eq!(group_hit_count(&serial), 10, "got {serial:?}");
    assert_eq!(sorted_span_texts(&serial), expected_bodies);
    assert_eq!(sorted_unique_titles(&serial), expected_titles);
    assert_eq!(group_hit_count(&slash_serial), 10, "got {slash_serial:?}");
    assert_eq!(sorted_span_texts(&slash_serial), expected_bodies);
    assert_eq!(sorted_unique_titles(&slash_serial), expected_titles);
    for hit in serial.iter().flat_map(|group| group.hits.iter()) {
        assert_eq!(hit.field, "message");
        assert!(
            hit.span_text
                .contains("Hyperdrive and the gizmo share this line"),
            "packed body must be the phrase line: {}",
            hit.span_text
        );
    }
    assert!(
        elapsed.as_secs() < 30,
        "searching many archives for a long phrase took {elapsed:?}"
    );
}

#[test]
fn multi_term_and_or_search_matches_serial_expectation_and_is_fast() {
    majestic::logging::init();
    let memex = memex_with_many_archives();
    let query = "gizmo AND HyperDrive OR kelvin";
    let started = Instant::now();
    let serial =
        search_all_archives_with_threads(&memex, query, insensitive(), 1).expect("serial AND/OR");
    let parallel =
        search_all_archives_with_threads(&memex, query, insensitive(), 8).expect("parallel AND/OR");
    let elapsed = started.elapsed();
    assert_eq!(
        serial, parallel,
        "AND/OR: 8 threads must match the serial search exactly"
    );
    assert_eq!(group_hit_count(&serial), 30, "got {serial:?}");
    let mut expected_titles = hyperdrive_gizmo_titles();
    expected_titles.push("Kelvin".to_owned());
    expected_titles.sort();
    assert_eq!(sorted_unique_titles(&serial), expected_titles);
    let kelvin_hits: Vec<_> = serial
        .iter()
        .flat_map(|group| group.hits.iter())
        .filter(|hit| hit.title.as_deref() == Some("Kelvin"))
        .collect();
    assert_eq!(kelvin_hits.len(), 2, "title and message: {kelvin_hits:?}");
    assert!(
        kelvin_hits
            .iter()
            .any(|hit| hit.span_text.contains('\u{212A}')),
        "OR kelvin must hit the KELVIN SIGN spelling: {kelvin_hits:?}"
    );
    assert!(
        elapsed.as_secs() < 30,
        "searching many archives for AND/OR took {elapsed:?}; the AND must be anchored"
    );
}

#[test]
fn complex_pcre_search_matches_serial_expectation_and_is_fast() {
    majestic::logging::init();
    let memex = memex_with_many_archives();
    let started = Instant::now();
    let lookbehind_serial =
        search_all_archives_with_threads(&memex, "/(?<=vault )3/", insensitive(), 1)
            .expect("serial lookbehind");
    let lookbehind_parallel =
        search_all_archives_with_threads(&memex, "/(?<=vault )3/", insensitive(), 8)
            .expect("parallel lookbehind");
    let backref_serial = search_all_archives_with_threads(&memex, r"/(\w)\1{2}/", insensitive(), 1)
        .expect("serial backreference");
    let backref_parallel =
        search_all_archives_with_threads(&memex, r"/(\w)\1{2}/", insensitive(), 8)
            .expect("parallel backreference");
    let bounded_serial =
        search_all_archives_with_threads(&memex, "/.{0,40}gizmo/", insensitive(), 1)
            .expect("serial bounded");
    let bounded_parallel =
        search_all_archives_with_threads(&memex, "/.{0,40}gizmo/", insensitive(), 8)
            .expect("parallel bounded");
    let elapsed = started.elapsed();
    assert_eq!(
        lookbehind_serial, lookbehind_parallel,
        "lookbehind: 8 threads must match the serial search exactly"
    );
    assert_eq!(
        backref_serial, backref_parallel,
        "backreference: 8 threads must match the serial search exactly"
    );
    assert_eq!(
        bounded_serial, bounded_parallel,
        "bounded: 8 threads must match the serial search exactly"
    );
    assert_eq!(
        group_hit_count(&lookbehind_serial),
        20,
        "got {lookbehind_serial:?}"
    );
    let mut lookbehind_titles: Vec<String> =
        (0..20).map(|note| format!("Small 3-{note}")).collect();
    lookbehind_titles.sort();
    assert_eq!(sorted_unique_titles(&lookbehind_serial), lookbehind_titles);
    let expected_triples = (0..7_000)
        .filter(|index| decimal_has_triple_repeat(*index))
        .count();
    assert_eq!(
        group_hit_count(&backref_serial),
        expected_triples * 2,
        "title and message per Note with a triple digit run, expected {expected_triples} notes; got {backref_serial:?}"
    );
    assert_eq!(
        group_hit_count(&bounded_serial),
        28,
        "got {bounded_serial:?}"
    );
    assert_eq!(
        sorted_unique_titles(&bounded_serial),
        hyperdrive_gizmo_titles()
    );
    assert!(
        elapsed.as_secs() < 30,
        "complex PCRE over many archives took {elapsed:?}"
    );
}

#[test]
fn simd_prefilter_never_changes_results() {
    let memex = memex_with_many_archives();
    let fixed = SearchFlags {
        fixed_strings: true,
        ..insensitive()
    };
    let exact = SearchFlags::default();
    let cases = [
        ("hyperdrive", insensitive()),
        ("HyperDrive gizmo", insensitive()),
        ("kelvin", insensitive()),
        ("caf\u{e9}", insensitive()),
        ("lizards OR kelvin", insensitive()),
        ("\"vault 3\" AND hyperdrive", insensitive()),
        ("Hyperdrive and", fixed),
        ("Hyperdrive", exact),
        ("/spr.cket/i", insensitive()),
        ("/(hyperdrive|kelvin|lizards)/", insensitive()),
        ("/\\bgiz\\w+/", insensitive()),
        ("/Hyperdrive and the/", exact),
        ("/(caf\u{c9}|kelvin) /i", insensitive()),
        ("/vault [0-9]/", insensitive()),
        ("/(\\w)\\1{2}/", insensitive()),
        ("/(?<=vault )3/", insensitive()),
        ("/.{0,40}gizmo/", insensitive()),
        ("nothing like this", insensitive()),
    ];
    for (query, flags) in cases {
        let plain =
            search_all_archives_tuned(&memex, query, flags, 4, false).expect("no prefilter");
        let simd = search_all_archives_tuned(&memex, query, flags, 4, true).expect("prefilter");
        assert_eq!(plain, simd, "{query:?}: the prefilter must not change hits");
    }
    let kelvin = search_all_archives_tuned(&memex, "kelvin", insensitive(), 4, true).expect("k");
    assert!(
        kelvin.iter().any(|group| group
            .hits
            .iter()
            .any(|hit| hit.span_text.contains('\u{212A}'))),
        "caseless kelvin still finds the KELVIN SIGN spelling: {kelvin:?}"
    );
}

#[test]
fn parallel_and_serial_search_return_identical_results() {
    let memex = memex_with_many_archives();
    for query in [
        "hyperdrive",
        "HyperDrive gizmo",
        "lizards",
        "vault 3",
        "nothing like this",
    ] {
        let serial =
            search_all_archives_with_threads(&memex, query, insensitive(), 1).expect("serial");
        for threads in [2, 3, 8, 16] {
            let parallel = search_all_archives_with_threads(&memex, query, insensitive(), threads)
                .expect("parallel");
            assert_eq!(
                serial, parallel,
                "{query:?}: {threads} threads must match the serial search exactly"
            );
        }
        if query == "lizards" {
            let total: usize = serial.iter().map(|group| group.hits.len()).sum();
            assert!(total > 7_000, "lizards is in every note: {total}");
            assert_eq!(
                serial.len(),
                8,
                "all eight archives hit (big, six small, unicode)"
            );
        }
    }
}

#[test]
fn bytecheck_stamp_is_reused_and_a_write_invalidates_it() {
    let dir = scratch("stamp");
    let notes = dir.join("notes");
    fs::create_dir_all(&notes).expect("notes dir");
    fs::write(notes.join("a.md"), "# A\n\nstamp me once\n").expect("a");
    let out = dir.join("stamp.majestic");
    ingest(&out, &[notes]).expect("ingest");
    let stamp = validation_stamp_path(&out).expect("stamp path");
    let _ = fs::remove_file(&stamp);

    let first = Archive::open_for_search(&out).expect("open");
    assert!(
        !first.validation_stamp_matches(),
        "no stamp before a bytecheck"
    );
    assert!(first.root().is_ok(), "first root() runs the full bytecheck");
    assert!(stamp.exists(), "a passing bytecheck writes the stamp");
    let second = Archive::open_for_search(&out).expect("reopen");
    assert!(
        second.validation_stamp_matches(),
        "same file version reuses the pass"
    );
    let hits = search_query(&second, "stamp me", insensitive()).expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title.as_deref(), Some("A"));
    drop((first, second));

    // Rewrite the same bytes in place: size and inode stay, ctime changes.
    std::thread::sleep(std::time::Duration::from_millis(50));
    let bytes = fs::read(&out).expect("read");
    fs::write(&out, &bytes).expect("rewrite");
    let third = Archive::open_for_search(&out).expect("open after write");
    assert!(
        !third.validation_stamp_matches(),
        "any write to the archive must force a new bytecheck"
    );
    assert!(third.root().is_ok());
    assert!(
        Archive::open_for_search(&out)
            .expect("open")
            .validation_stamp_matches()
    );
}
