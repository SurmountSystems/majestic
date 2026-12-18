//! Compact on-disk tries (FST maps) plus packed posting lists.
//!
//! The tries region is a slice of the same `.majestic` file and is packed at
//! ingest. Search runs PCRE2 (grep-pcre2, same engine as `rg -P`) on each
//! packed span of the mmap UTF-8 text (one title or one message). AND any
//! order uses PCRE2 lookaheads on that span. It does not search the whole
//! blob as one haystack. Search does not use rust-regex or PCRE1. It does
//! not parse JSON and does not spawn the `rg` binary.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use aho_corasick::AhoCorasick;

use fst::MapBuilder;
use grep_matcher::Matcher;
use grep_pcre2::{RegexMatcher as Pcre2Matcher, RegexMatcherBuilder};
use grep_searcher::{Searcher, SearcherBuilder, Sink, SinkMatch};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::Error;
use crate::archive::{
    Archive, FIELD_MESSAGE, FIELD_SUMMARY, FIELD_TITLE, TextSpan, slice_at, u32_fit_usize,
    u32_from, u64_from, write_u64,
};
use crate::query::{CompiledQuery, compile_query};
use crate::wire::{WireFormat, encode_rpc};

/// Inner tries-region magic. Eight bytes, no NUL.
pub const TRIES_MAGIC: [u8; 8] = *b"MAJTRIES";
/// Tries-region layout version. Archive file version stays 1.
pub const TRIES_VERSION: u32 = 1;
/// Inner header size, including magic and version.
pub const TRIES_HEADER_LEN: usize = 80;
const HIT_LEN: usize = 8;
const POSTING_DIR_ENTRY_LEN: usize = 16;
const SNIPPET_RADIUS: usize = 56;
/// Snippet groups printed. `0` means no print cap.
///
/// 25 is a print default, not a measured quota: about one terminal screen of
/// results. It also stops a terminal flood (a live search printed 250830
/// duplicate lines on 2026-08-28). Override with `-n` / `--limit` (alias `-m`)
/// or `search.max_count`.
pub const DEFAULT_SEARCH_MAX_COUNT: usize = 25;
/// Line-count floor from that 250830-hit flood. Default print must stay
/// below this. Not a product quota.
#[cfg(test)]
const SEARCH_PRINT_FLOOD_LINES: usize = 250_000;

/// One search hit. Snippet is a short window of mmap text, not the whole blob.
///
/// Unique hits key on archive (the search group), conversation id, field, and
/// [`Self::span_text`] (the entire packed message or title body). They do not
/// key on the snippet window and they do not key on [`Self::span_off`]. Many
/// PCRE2 matches in one packed message stay one hit. Duplicate packed copies
/// of the same body (overlapping dumps, two spans, identical bytes) stay one
/// hit. If conversation id is missing, unique on field plus that full span
/// text inside the archive.
///
/// Display and RPC then group those unique hits by [`Self::span_text`]. The
/// same packed body in two conversation ids (or two archives) is one snippet
/// and two occurrence rows. It is not two copies of the paragraph.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchHit {
    pub conversation_id: Option<String>,
    pub field: &'static str,
    pub snippet: String,
    /// Packed UTF-8 span start in the archive text blob.
    pub span_off: u64,
    /// Entire packed span body. Unique identity, not the snippet window.
    pub span_text: String,
    /// Conversation title (chat name, note title, thread title) when stored.
    pub title: Option<String>,
    /// Local display time (`YYYY-MM-DD HH:MM`) of the message, else of the
    /// conversation. Read from stored timestamps; never invented.
    pub date: Option<String>,
    /// Message sender when stored (chat exports).
    pub sender: Option<String>,
}

/// One place a grouped snippet appeared.
///
/// Archive path, conversation id, and field. No timestamp is invented; this
/// crate does not attach times to search hits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchOccurrence {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive: Option<PathBuf>,
    pub conversation_id: Option<String>,
    pub field: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
}

impl fmt::Display for SearchOccurrence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let id = self.conversation_id.as_deref().unwrap_or("-");
        match &self.archive {
            Some(archive) => write!(
                f,
                "archive {}  conversation {id}  field {}",
                archive.display(),
                self.field
            ),
            None => write!(f, "conversation {id}  field {}", self.field),
        }
    }
}

/// One printed or RPC snippet with every place it appeared.
///
/// Grouping key is the full packed span text, not the snippet window, so a
/// short window cannot split one body into two groups. [`Self::snippet`] is
/// the window from the first unique hit in the group. [`Self::field`] is that
/// first hit's field. Each occurrence still carries its own field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchSnippetGroup {
    pub snippet: String,
    pub field: &'static str,
    pub occurrences: Vec<SearchOccurrence>,
}

/// Flags for `memex search`. Patterns compile with [`crate::compile_query`].
///
/// `-i` / [`Self::ignore_case`] is case insensitive. `-w` /
/// [`Self::word_regexp`] is whole word. `-F` / [`Self::fixed_strings`] is a
/// phrase or literal and skips human / slash compile. Human `AND` compiles to
/// lookaheads on one packed span (one title or one message). `|` and `OR`
/// are OR.
///
/// ```
/// use majestic::SearchFlags;
/// let flags = SearchFlags {
///     ignore_case: true,
///     fixed_strings: false,
///     word_regexp: false,
/// };
/// assert!(flags.ignore_case);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SearchFlags {
    /// Case insensitive (`-i` / `--ignore-case`). Unicode.
    pub ignore_case: bool,
    /// Phrase or literal (`-F` / `--fixed-strings`).
    pub fixed_strings: bool,
    /// Whole word (`-w` / `--word-regexp`).
    pub word_regexp: bool,
}

/// Whether a default-search section is a memex archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchOrigin {
    /// `*.majestic` under `memex_dir`, plus leftover `*.archive` with no sibling `.majestic`.
    Archive,
}

/// One labeled section in a default (systemwide) search report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchGroup {
    /// Archive file under `memex_dir`.
    pub path: PathBuf,
    /// How to label `path` in the report (relative to `memex/`).
    pub origin: SearchOrigin,
    /// Unique hits for this archive, grouped by conversation id.
    pub hits: Vec<SearchHit>,
    /// Extra PCRE2 matches in a packed message already counted as a unique hit.
    pub duplicate_omitted: usize,
}

/// How `memex search` writes the report. Status stays on stderr.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchFormat {
    /// Grouped CLI snippets and occurrence rows. Default.
    #[default]
    Human,
    /// JSON object `{ "hits": [ ... occurrence objects ... ] }`.
    Json,
    /// TOON encoding of the same hit objects.
    Toon,
}

impl SearchFormat {
    /// Parse `human`, `json`, or `toon` (case-insensitive).
    pub fn parse_name(name: &str) -> Result<Self, Error> {
        match name.trim().to_ascii_lowercase().as_str() {
            "human" => Ok(Self::Human),
            "json" => Ok(Self::Json),
            "toon" => Ok(Self::Toon),
            other => Err(Error::InvalidParams(format!(
                "unknown search format {other}; use human, json, or toon"
            ))),
        }
    }

    fn wire(self) -> Option<WireFormat> {
        match self {
            Self::Human => None,
            Self::Json => Some(WireFormat::Json),
            Self::Toon => Some(WireFormat::Toon),
        }
    }
}

/// Matcher flags plus print cap and report format.
///
/// [`Self::flags`] compile the PCRE2 matcher. [`Self::max_count`] is snippet
/// groups printed after uniqueness and packed-body grouping (`0` means no cap).
/// [`Self::format`] is stdout (`human` default). Status goes to stderr.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchExec {
    pub flags: SearchFlags,
    pub max_count: usize,
    pub format: SearchFormat,
}

impl Default for SearchExec {
    fn default() -> Self {
        Self {
            flags: SearchFlags::default(),
            max_count: DEFAULT_SEARCH_MAX_COUNT,
            format: SearchFormat::Human,
        }
    }
}

impl From<SearchFlags> for SearchExec {
    fn from(flags: SearchFlags) -> Self {
        Self {
            flags,
            ..Self::default()
        }
    }
}

/// One compact search-status line (stderr / tracing INFO).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchStatus {
    /// After archives are mapped, before PCRE2 workers start.
    Starting { archives: usize },
    /// After a worker finishes one already-mapped archive.
    Archive {
        completed: usize,
        total: usize,
        archive: PathBuf,
        unique_hits: usize,
    },
}

/// Records [`SearchStatus`] for tests. Tracing INFO still goes to stderr.
#[derive(Clone, Default)]
pub struct SearchStatusSink {
    events: Arc<Mutex<Vec<SearchStatus>>>,
}

impl SearchStatusSink {
    /// Empty sink.
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot of recorded events, in emit order.
    pub fn events(&self) -> Vec<SearchStatus> {
        self.events
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    fn record(&self, event: SearchStatus) {
        if let Ok(mut guard) = self.events.lock() {
            guard.push(event);
        }
    }
}

fn emit_status(sink: Option<&SearchStatusSink>, event: SearchStatus) {
    match &event {
        SearchStatus::Starting { archives } => {
            tracing::debug!(archives, "searching {archives} archives");
        }
        SearchStatus::Archive {
            completed,
            total,
            archive,
            unique_hits,
        } => {
            tracing::debug!(
                unique = unique_hits,
                "searching {completed}/{total} {}",
                archive.display()
            );
        }
    }
    if let Some(sink) = sink {
        sink.record(event);
    }
}

struct UniqueHits {
    hits: Vec<SearchHit>,
    duplicate_omitted: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Hit {
    span_index: u32,
    byte_off: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct TextMatch {
    span_index: u32,
    byte_off: u32,
    match_len: u32,
}

struct OffsetSink<'a> {
    matcher: &'a Pcre2Matcher,
    matches: Vec<(u64, usize)>,
}

struct TriesHeader {
    cs_fst_off: usize,
    cs_fst_len: usize,
    ci_fst_off: usize,
    ci_fst_len: usize,
    cs_post_off: usize,
    cs_post_len: usize,
    ci_post_off: usize,
    ci_post_len: usize,
}

/// Build the tries region from the UTF-8 text blob and span table.
pub(crate) fn pack_tries(text: &str, spans: &[TextSpan]) -> Result<Vec<u8>, Error> {
    let mut case_sensitive: BTreeMap<String, Vec<Hit>> = BTreeMap::new();
    let mut case_insensitive: BTreeMap<String, Vec<Hit>> = BTreeMap::new();

    for (span_index, span) in spans.iter().enumerate() {
        let span_index = u32_fit_usize(span_index, "text span index")?;
        let span_text = span_str(text, span).map_err(|_| Error::ingest("span is outside text"))?;
        for_each_token(span_text, |rel, token| {
            if token.is_empty() {
                return Ok::<(), Error>(());
            }
            let byte_off = u32_fit_usize(rel, "token byte offset in a text span")?;
            let hit = Hit {
                span_index,
                byte_off,
            };
            case_sensitive
                .entry(token.to_owned())
                .or_default()
                .push(hit);
            let folded = token.to_lowercase();
            if !folded.is_empty() {
                case_insensitive.entry(folded).or_default().push(hit);
            }
            Ok::<(), Error>(())
        })?;
    }

    let (cs_fst, cs_post) = finish_index(case_sensitive)?;
    let (ci_fst, ci_post) = finish_index(case_insensitive)?;

    let mut out = vec![0u8; TRIES_HEADER_LEN];
    let (cs_fst_off, cs_fst_len) = append_aligned(&mut out, &cs_fst);
    let (ci_fst_off, ci_fst_len) = append_aligned(&mut out, &ci_fst);
    let (cs_post_off, cs_post_len) = append_aligned(&mut out, &cs_post);
    let (ci_post_off, ci_post_len) = append_aligned(&mut out, &ci_post);

    out[0..8].copy_from_slice(&TRIES_MAGIC);
    out[8..12].copy_from_slice(&TRIES_VERSION.to_le_bytes());
    out[12..16].copy_from_slice(&(TRIES_HEADER_LEN as u32).to_le_bytes());
    write_u64(&mut out, 16, cs_fst_off);
    write_u64(&mut out, 24, cs_fst_len);
    write_u64(&mut out, 32, ci_fst_off);
    write_u64(&mut out, 40, ci_fst_len);
    write_u64(&mut out, 48, cs_post_off);
    write_u64(&mut out, 56, cs_post_len);
    write_u64(&mut out, 64, ci_post_off);
    write_u64(&mut out, 72, ci_post_len);
    Ok(out)
}

pub(crate) fn validate_tries_header(tries: &[u8]) -> Result<(), Error> {
    let _ = TriesHeader::parse(tries)?;
    Ok(())
}

/// Search packed spans of the mmap UTF-8 text with PCRE2 (same engine as `rg -P`).
///
/// This entry point takes a raw PCRE2 pattern. CLI and MCP compile human
/// queries first (`lizard AND the` becomes lookaheads). Each lookahead AND
/// runs on one packed span (one title or one message), not the whole blob.
/// `ignore_case` is case insensitive (`-i`). A match may sit inside a stored
/// word unless `word_regexp` (whole word, `-w`).
pub fn search(
    archive: &Archive,
    pattern: &str,
    ignore_case: bool,
) -> Result<Vec<SearchHit>, Error> {
    search_with(
        archive,
        pattern,
        SearchFlags {
            ignore_case,
            ..SearchFlags::default()
        },
    )
}

/// Search the mmap UTF-8 text blob with [`SearchFlags`]. Pattern is PCRE2.
///
/// `-i` is case insensitive. `-F` is a phrase or literal. `-w` is whole word.
pub fn search_with(
    archive: &Archive,
    pattern: &str,
    flags: SearchFlags,
) -> Result<Vec<SearchHit>, Error> {
    search_compiled(archive, &CompiledQuery::pcre2(pattern, flags), None)
}

/// Compile a human or `/regex/flags` query, then search the mmap text.
pub fn search_query(
    archive: &Archive,
    pattern: &str,
    flags: SearchFlags,
) -> Result<Vec<SearchHit>, Error> {
    search_compiled(archive, &compile_query(pattern, flags)?, Some(pattern))
}

fn search_compiled(
    archive: &Archive,
    query: &CompiledQuery,
    raw_pattern: Option<&str>,
) -> Result<Vec<SearchHit>, Error> {
    let matcher = SpanMatcher::new(query, raw_pattern, None)?;
    Ok(search_blob(archive, &matcher)?.hits)
}

/// PCRE2 matcher plus an optional literal prefilter.
///
/// Human and `-F` queries are literals, so a span can only match if it
/// contains one of the terms. aho-corasick finds that with SIMD (Teddy for a
/// few needles, memchr's memmem for one) far faster than a PCRE2 call per
/// span; only spans that pass go to PCRE2, so hits are unchanged.
#[derive(Clone)]
struct SpanMatcher {
    pcre: Pcre2Matcher,
    prefilter: Option<AhoCorasick>,
}

impl SpanMatcher {
    fn new(
        query: &CompiledQuery,
        raw_pattern: Option<&str>,
        mode: Option<PrefilterMode>,
    ) -> Result<Self, Error> {
        let pcre = compile_matcher(query)?;
        let mode = mode.unwrap_or_else(env_prefilter_mode);
        let prefilter = match mode {
            PrefilterMode::Off => None,
            PrefilterMode::Auto | PrefilterMode::Force => extract_needles(query, raw_pattern)
                .filter(|needles| {
                    let used = mode == PrefilterMode::Force || prefilter_pays_off(needles);
                    tracing::debug!(
                        source = ?needles.source,
                        literals = needles.literals.len(),
                        shortest = needles.shortest(),
                        terms = needles.terms,
                        used,
                        "prefilter needles"
                    );
                    used
                })
                .and_then(|needles| needles.build()),
        };
        Ok(Self { pcre, prefilter })
    }

    /// False only when no match is possible in `bytes`.
    fn may_match(&self, bytes: &[u8]) -> bool {
        self.prefilter
            .as_ref()
            .is_none_or(|prefilter| prefilter.is_match(bytes))
    }
}

/// `MAJESTIC_PREFILTER`: `0` off, `1`/`force` whenever literals can be
/// extracted, unset or `auto` by [`prefilter_pays_off`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrefilterMode {
    Off,
    Auto,
    Force,
}

fn env_prefilter_mode() -> PrefilterMode {
    match std::env::var("MAJESTIC_PREFILTER")
        .as_deref()
        .map(str::trim)
    {
        Ok("0" | "off") => PrefilterMode::Off,
        Ok("1" | "on" | "force") => PrefilterMode::Force,
        _ => PrefilterMode::Auto,
    }
}

/// Where prefilter needles came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NeedleSource {
    /// Every human or `-F` term (each match contains one of them).
    Terms,
    /// Literal prefixes of a `/regex/` (each match starts with one).
    RegexPrefixes,
}

/// Literal needles: a span that contains none of them cannot match.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Needles {
    source: NeedleSource,
    literals: Vec<Vec<u8>>,
    /// Number of query terms (human/`-F`) before case-fold extras.
    terms: usize,
    ascii_fold: bool,
}

impl Needles {
    fn shortest(&self) -> usize {
        self.literals.iter().map(Vec::len).min().unwrap_or(0)
    }

    fn build(self) -> Option<AhoCorasick> {
        AhoCorasick::builder()
            .ascii_case_insensitive(self.ascii_fold)
            .build(&self.literals)
            .ok()
    }
}

/// Whether the SIMD literal pass is worth it for these needles.
///
/// Rule, from the benchmark over 38 query shapes x 5 scopes x 5 rounds on the
/// real archives (hit counts identical on and off in every case):
/// - human / `-F` terms, two or more: on. Skipping spans before the lookahead
///   AND cut scan time 20-40% (bitcoin mining, rust async tokio runtime,
///   a OR b OR c).
/// - human / `-F` terms, one term or phrase, case-sensitive: on. The scan is
///   1.3-6x faster on rare terms ("Synth Lizard Club" 516 to 130 ms) and a
///   wash on common ones ("the": 22.9 s to 21.3 s).
/// - one term or phrase, case-insensitive: off. The fold extras (KELVIN SIGN,
///   LONG S) turn one needle into three and PCRE2's JIT start-char search
///   already wins (scan 2.7-5x slower with the prefilter on).
/// - `/regex/`: off. Literal prefixes gave 0.9-1.7x scan time (never a win).
///   They stay behind `MAJESTIC_PREFILTER=force` for the equivalence tests.
fn prefilter_pays_off(needles: &Needles) -> bool {
    needles.source == NeedleSource::Terms && (needles.terms >= 2 || !needles.ascii_fold)
}

fn extract_needles(query: &CompiledQuery, raw_pattern: Option<&str>) -> Option<Needles> {
    match query.kind {
        crate::query::QueryKind::Regex => regex_prefixes(query),
        _ => term_needles(raw_pattern?, query.flags),
    }
}

fn term_needles(raw_pattern: &str, flags: SearchFlags) -> Option<Needles> {
    let terms = crate::query::literal_terms(raw_pattern, flags)?;
    if terms.iter().any(String::is_empty) {
        return None;
    }
    let count = terms.len();
    let mut literals: Vec<Vec<u8>> = terms.into_iter().map(String::into_bytes).collect();
    if flags.ignore_case {
        // ASCII folding is exact for ASCII needles except two Unicode letters
        // PCRE2 caseless (UTF + UCP) also folds to ASCII: KELVIN SIGN (k) and
        // LATIN SMALL LETTER LONG S (s). A span with either always goes to
        // PCRE2. Non-ASCII needles fold in ways ASCII folding cannot see.
        if !literals.iter().all(|needle| needle.is_ascii()) {
            return None;
        }
        literals.push("\u{212A}".as_bytes().to_vec());
        literals.push("\u{017F}".as_bytes().to_vec());
    }
    Some(Needles {
        source: NeedleSource::Terms,
        literals,
        terms: count,
        ascii_fold: flags.ignore_case,
    })
}

/// Literal prefixes of a `/regex/` via regex-syntax's extractor.
///
/// Every match must start with one of them. Case-insensitive patterns are
/// parsed case-insensitively, so the extractor spells out every case
/// variant (Unicode simple folding, KELVIN SIGN included). Anything
/// regex-syntax cannot parse (lookbehind, backreferences, atomic groups,
/// `\\Q..\\E`) or a pattern that can match without a literal start gets no
/// prefilter.
fn regex_prefixes(query: &CompiledQuery) -> Option<Needles> {
    use regex_syntax::hir::literal::{ExtractKind, Extractor};
    let hir = regex_syntax::ParserBuilder::new()
        .case_insensitive(query.flags.ignore_case)
        .multi_line(query.multi_line)
        .dot_matches_new_line(query.dotall)
        .ignore_whitespace(query.extended)
        .unicode(true)
        .utf8(true)
        .build()
        .parse(&query.pattern)
        .ok()?;
    let mut seq = Extractor::new().kind(ExtractKind::Prefix).extract(&hir);
    seq.optimize_for_prefix_by_preference();
    let literals: Vec<Vec<u8>> = seq
        .literals()?
        .iter()
        .map(|literal| literal.as_bytes().to_vec())
        .collect();
    if literals.is_empty() || literals.iter().any(Vec::is_empty) {
        return None;
    }
    Some(Needles {
        source: NeedleSource::RegexPrefixes,
        terms: literals.len(),
        literals,
        ascii_fold: false,
    })
}

/// Open `path`, search, print unique hits grouped by packed body.
pub fn write_search(
    path: impl AsRef<Path>,
    pattern: &str,
    ignore_case: bool,
    out: impl Write,
) -> Result<(), Error> {
    write_search_with(
        path,
        pattern,
        SearchFlags {
            ignore_case,
            ..SearchFlags::default()
        },
        out,
    )
}

/// Open `path` and search with [`SearchFlags`]. Pattern is PCRE2.
///
/// `-i` is case insensitive. `-F` is a phrase or literal. `-w` is whole word.
/// Print cap and grouping use [`SearchExec::default`].
pub fn write_search_with(
    path: impl AsRef<Path>,
    pattern: &str,
    flags: SearchFlags,
    out: impl Write,
) -> Result<(), Error> {
    write_search_exec(path, pattern, SearchExec::from(flags), out)
}

/// Open `path` and print unique hits grouped by packed body.
pub fn write_search_exec(
    path: impl AsRef<Path>,
    pattern: &str,
    exec: SearchExec,
    mut out: impl Write,
) -> Result<(), Error> {
    let path = path.as_ref();
    let found = search_one_archive_pattern(path, pattern, exec.flags, None)?;
    let printed =
        write_one_archive_report(&mut out, path, &found.hits, exec, found.duplicate_omitted)?;
    tracing::info!(
        archive = %path.display(),
        unique = found.hits.len(),
        printed,
        duplicate_omitted = found.duplicate_omitted,
        "search finished"
    );
    Ok(())
}

/// Search every listed mmap archive under `memex_dir`.
///
/// Each search reads [`Archive::text`] (a mapped slice) and runs PCRE2 on
/// each packed span in that slice. It does not copy the text blob into a
/// `Vec`. A systemwide search lists paths, maps every listed archive and
/// holds those maps, compiles the PCRE2 pattern once, then searches
/// already-mapped spans with `min(file count, available parallelism)`
/// workers. That is parallelism on mapped slices (one worker per archive).
/// It does not `par_iter` the path list as the architecture (open and search
/// each path as a job). There is no four-map cap. Search does not call
/// `MADV_DONTNEED` after each archive while the user is still searching.
/// Unreadable or corrupt files are skipped so one junk file does not abort
/// the rest. Permission denied is an error on the terminal. Other unreadable
/// files warn in the journal. An empty memex directory is
/// [`Error::NoArchives`].
pub fn search_all_archives(
    memex_dir: &Path,
    pattern: &str,
    ignore_case: bool,
) -> Result<Vec<(PathBuf, Vec<SearchHit>)>, Error> {
    search_all_archives_with(
        memex_dir,
        pattern,
        SearchFlags {
            ignore_case,
            ..SearchFlags::default()
        },
    )
}

/// Search every archive under `memex_dir` with [`SearchFlags`].
pub fn search_all_archives_with(
    memex_dir: &Path,
    pattern: &str,
    flags: SearchFlags,
) -> Result<Vec<(PathBuf, Vec<SearchHit>)>, Error> {
    Ok(
        search_listed_archives(memex_dir, pattern, flags, None, None)?
            .into_iter()
            .map(|(path, found)| (path, found.hits))
            .collect(),
    )
}

/// Systemwide default search: every mmap archive under `memex_dir`.
///
/// Home live-scan is ingest's job. `--service`/`--account` or an explicit
/// archive path still search one file.
pub fn search_default(
    memex_dir: &Path,
    pattern: &str,
    ignore_case: bool,
) -> Result<Vec<SearchGroup>, Error> {
    search_default_with(
        memex_dir,
        pattern,
        SearchFlags {
            ignore_case,
            ..SearchFlags::default()
        },
    )
}

/// Systemwide default search with [`SearchFlags`]. Pattern is PCRE2.
pub fn search_default_with(
    memex_dir: &Path,
    pattern: &str,
    flags: SearchFlags,
) -> Result<Vec<SearchGroup>, Error> {
    search_default_exec(memex_dir, pattern, SearchExec::from(flags))
}

/// Systemwide default search with print cap.
pub fn search_default_exec(
    memex_dir: &Path,
    pattern: &str,
    exec: SearchExec,
) -> Result<Vec<SearchGroup>, Error> {
    search_default_exec_with_status(memex_dir, pattern, exec, None)
}

/// Systemwide default search that records compact status events.
pub fn search_default_exec_with_status(
    memex_dir: &Path,
    pattern: &str,
    exec: SearchExec,
    status: Option<&SearchStatusSink>,
) -> Result<Vec<SearchGroup>, Error> {
    Ok(
        search_listed_archives(memex_dir, pattern, exec.flags, status, None)?
            .into_iter()
            .map(|(path, found)| SearchGroup {
                path,
                origin: SearchOrigin::Archive,
                hits: found.hits,
                duplicate_omitted: found.duplicate_omitted,
            })
            .collect(),
    )
}

/// Search every archive and record compact status (for tests, no tty).
pub fn search_all_archives_with_status(
    memex_dir: &Path,
    pattern: &str,
    flags: SearchFlags,
    status: &SearchStatusSink,
) -> Result<Vec<(PathBuf, Vec<SearchHit>)>, Error> {
    Ok(
        search_listed_archives(memex_dir, pattern, flags, Some(status), None)?
            .into_iter()
            .map(|(path, found)| (path, found.hits))
            .collect(),
    )
}

/// Search an explicit list of archive paths (for example one `--source` folder).
///
/// Same compile, mapping, and uniqueness rules as the systemwide search.
/// `memex_dir` only shortens status labels. An empty list is
/// [`Error::NoArchives`].
pub fn search_paths_exec(
    memex_dir: &Path,
    paths: Vec<PathBuf>,
    pattern: &str,
    exec: SearchExec,
) -> Result<Vec<SearchGroup>, Error> {
    Ok(
        search_path_list(memex_dir, paths, pattern, exec.flags, None, None, None)?
            .into_iter()
            .map(|(path, found)| SearchGroup {
                path,
                origin: SearchOrigin::Archive,
                hits: found.hits,
                duplicate_omitted: found.duplicate_omitted,
            })
            .collect(),
    )
}

fn search_listed_archives(
    memex_dir: &Path,
    pattern: &str,
    flags: SearchFlags,
    status: Option<&SearchStatusSink>,
    threads: Option<usize>,
) -> Result<Vec<(PathBuf, UniqueHits)>, Error> {
    search_listed_archives_tuned(memex_dir, pattern, flags, status, threads, None)
}

fn search_listed_archives_tuned(
    memex_dir: &Path,
    pattern: &str,
    flags: SearchFlags,
    status: Option<&SearchStatusSink>,
    threads: Option<usize>,
    prefilter: Option<PrefilterMode>,
) -> Result<Vec<(PathBuf, UniqueHits)>, Error> {
    let paths = crate::list_memex_archives(memex_dir)?;
    search_path_list(memex_dir, paths, pattern, flags, status, threads, prefilter)
}

/// Search every archive under `memex_dir` with exactly `threads` workers
/// (1 is a fully serial search). Results are identical for any thread count:
/// archives are sorted by path and hits keep span order.
pub fn search_all_archives_with_threads(
    memex_dir: &Path,
    pattern: &str,
    flags: SearchFlags,
    threads: usize,
) -> Result<Vec<SearchGroup>, Error> {
    search_listed_archives(memex_dir, pattern, flags, None, Some(threads.max(1))).map(|groups| {
        groups
            .into_iter()
            .map(|(path, found)| SearchGroup {
                path,
                origin: SearchOrigin::Archive,
                hits: found.hits,
                duplicate_omitted: found.duplicate_omitted,
            })
            .collect()
    })
}

/// Like [`search_all_archives_with_threads`] with the SIMD literal
/// prefilter forced on (whenever literals can be extracted) or off, so tests
/// can prove it never changes results.
pub fn search_all_archives_tuned(
    memex_dir: &Path,
    pattern: &str,
    flags: SearchFlags,
    threads: usize,
    prefilter: bool,
) -> Result<Vec<SearchGroup>, Error> {
    Ok(search_listed_archives_tuned(
        memex_dir,
        pattern,
        flags,
        None,
        Some(threads.max(1)),
        Some(if prefilter {
            PrefilterMode::Force
        } else {
            PrefilterMode::Off
        }),
    )?
    .into_iter()
    .map(|(path, found)| SearchGroup {
        path,
        origin: SearchOrigin::Archive,
        hits: found.hits,
        duplicate_omitted: found.duplicate_omitted,
    })
    .collect())
}

fn search_path_list(
    memex_dir: &Path,
    paths: Vec<PathBuf>,
    pattern: &str,
    flags: SearchFlags,
    status: Option<&SearchStatusSink>,
    threads: Option<usize>,
    prefilter: Option<PrefilterMode>,
) -> Result<Vec<(PathBuf, UniqueHits)>, Error> {
    if paths.is_empty() {
        return Err(Error::NoArchives(memex_dir.to_path_buf()));
    }
    // Compile once so a bad pattern fails before any archive is mapped.
    let query = compile_query(pattern, flags)?;
    let matcher = SpanMatcher::new(&query, Some(pattern), prefilter)?;
    let workers = threads
        .or_else(env_search_threads)
        .unwrap_or_else(|| search_worker_count(paths.len()))
        .max(1);
    // One pool for opening, archive jobs and span chunks, so a thread count
    // of 1 is a truly serial search (the parallel/serial test relies on it).
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .map_err(|error| Error::Io(io::Error::other(error.to_string())))?;
    pool.install(|| {
        let open_started = std::time::Instant::now();
        // Opening is mostly page faults on headers (3.3 s for 1,028 cold
        // archives when done one by one), so it runs in parallel too.
        // `collect` keeps path order.
        let opened: Vec<(PathBuf, Archive)> = paths
            .into_par_iter()
            .filter_map(|path| match Archive::open_for_search(&path) {
                Ok(archive) => Some((path, archive)),
                Err(error) => {
                    crate::logging::log_unreadable_archive(&path, &error);
                    None
                }
            })
            .collect();
        tracing::debug!(
            archives = opened.len(),
            workers,
            open_ms = open_started.elapsed().as_secs_f64() * 1000.0,
            "opened archives"
        );
        emit_status(
            status,
            SearchStatus::Starting {
                archives: opened.len(),
            },
        );
        let mut groups = search_opened_archives(memex_dir, &opened, &matcher, status);
        groups.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(groups)
    })
}

/// `MAJESTIC_SEARCH_THREADS=N` pins the search worker count (profiling).
fn env_search_threads() -> Option<usize> {
    std::env::var("MAJESTIC_SEARCH_THREADS")
        .ok()?
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|threads| *threads > 0)
}

fn search_opened_archives(
    memex_dir: &Path,
    opened: &[(PathBuf, Archive)],
    matcher: &SpanMatcher,
    status: Option<&SearchStatusSink>,
) -> Vec<(PathBuf, UniqueHits)> {
    let total = opened.len();
    let completed = AtomicUsize::new(0);
    let unique_hits = AtomicUsize::new(0);
    let search_one = |item: &(PathBuf, Archive)| {
        let (path, archive) = item;
        // Clone so each PCRE2 worker has its own match-data pool.
        let matcher = matcher.clone();
        let result = search_blob(archive, &matcher);
        match result {
            Ok(found) => {
                let running =
                    unique_hits.fetch_add(found.hits.len(), Ordering::Relaxed) + found.hits.len();
                let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                emit_status(
                    status,
                    SearchStatus::Archive {
                        completed: done,
                        total,
                        archive: status_label(memex_dir, path),
                        unique_hits: running,
                    },
                );
                Some((path.clone(), found))
            }
            Err(error) => {
                let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                emit_status(
                    status,
                    SearchStatus::Archive {
                        completed: done,
                        total,
                        archive: status_label(memex_dir, path),
                        unique_hits: unique_hits.load(Ordering::Relaxed),
                    },
                );
                crate::logging::log_unreadable_archive(path, &error);
                None
            }
        }
    };
    // Runs in the caller's pool (see `search_path_list`); `collect` keeps order.
    opened.par_iter().filter_map(search_one).collect()
}

fn status_label(memex_dir: &Path, path: &Path) -> PathBuf {
    path.strip_prefix(memex_dir)
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| path.to_path_buf())
}

fn search_worker_count(nfiles: usize) -> usize {
    if nfiles == 0 {
        return 1;
    }
    let cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);
    nfiles.min(cpus).max(1)
}

fn search_one_archive_pattern(
    path: &Path,
    pattern: &str,
    flags: SearchFlags,
    status: Option<&SearchStatusSink>,
) -> Result<UniqueHits, Error> {
    let query = compile_query(pattern, flags)?;
    let matcher = SpanMatcher::new(&query, Some(pattern), None)?;
    emit_status(status, SearchStatus::Starting { archives: 1 });
    let archive = Archive::open_for_search(path)?;
    let found = search_blob(&archive, &matcher)?;
    emit_status(
        status,
        SearchStatus::Archive {
            completed: 1,
            total: 1,
            archive: path.to_path_buf(),
            unique_hits: found.hits.len(),
        },
    );
    Ok(found)
}

/// Spans per rayon task when one archive is scanned in parallel.
const SPAN_CHUNK: usize = 16_384;

fn search_blob(archive: &Archive, matcher: &SpanMatcher) -> Result<UniqueHits, Error> {
    let started = std::time::Instant::now();
    let text = archive.text()?;
    let spans = load_spans(archive)?;
    let loaded = started.elapsed();
    // One archive is split into span chunks so a single big archive (the 8 GB
    // Grok export) uses every core, not one. Chunk results are joined in
    // span order, so hits are identical to a serial scan.
    let parts: Vec<Result<(Vec<TextMatch>, usize), Error>> = if spans.len() > SPAN_CHUNK {
        spans
            .par_chunks(SPAN_CHUNK)
            .enumerate()
            .map(|(chunk, spans)| scan_spans(text, spans, chunk * SPAN_CHUNK, matcher))
            .collect()
    } else {
        vec![scan_spans(text, &spans, 0, matcher)]
    };
    let mut raw_hits = Vec::new();
    let mut match_count = 0usize;
    for part in parts {
        let (hits, count) = part?;
        raw_hits.extend(hits);
        match_count = match_count.saturating_add(count);
    }
    raw_hits.sort_by_key(|hit| (hit.span_index, hit.byte_off));
    let scanned = started.elapsed();
    let hits = materialize(archive, &raw_hits)?;
    let mut found = unique_hits(hits);
    found.duplicate_omitted = match_count.saturating_sub(found.hits.len());
    tracing::debug!(
        archive = %archive.path().display(),
        spans = spans.len(),
        text_bytes = text.len(),
        load_ms = loaded.as_secs_f64() * 1000.0,
        scan_ms = (scanned - loaded).as_secs_f64() * 1000.0,
        materialize_ms = (started.elapsed() - scanned).as_secs_f64() * 1000.0,
        "search timing"
    );
    Ok(found)
}

/// Search `spans` (which start at span number `first_index`) and return the best
/// hit per span plus the raw match count.
fn scan_spans(
    text: &str,
    spans: &[TextSpan],
    first_index: usize,
    span_matcher: &SpanMatcher,
) -> Result<(Vec<TextMatch>, usize), Error> {
    // Each task owns a matcher clone (its own PCRE2 match-data pool).
    let matcher = &span_matcher.pcre.clone();
    let mut sink = OffsetSink {
        matcher,
        matches: Vec::new(),
    };
    let mut searcher = text_blob_searcher();
    let mut raw_hits = Vec::new();
    let mut match_count = 0usize;
    // One SIMD pass over this chunk's text marks the spans that contain a
    // query literal; the rest never reach PCRE2.
    let candidates = span_matcher
        .prefilter
        .as_ref()
        .and_then(|prefilter| prefilter_candidates(prefilter, text, spans));
    // Packed spans are adjacent in the UTF-8 blob. A blob-wide `(?=.*a)(?=.*b)`
    // is a zero-width hit at any offset from which both words exist later in
    // the archive. AND means both terms in this span's text.
    for (offset, span) in spans.iter().enumerate() {
        let span_index = first_index + offset;
        let span_text = span_str(text, span)?;
        if span_text.is_empty() {
            continue;
        }
        let Ok(span_index) = u32::try_from(span_index) else {
            continue;
        };
        // Cheap reject first: one PCRE2 call on the span. Only spans that can
        // match pay for the line searcher (its per-call setup was about 5 us,
        // 2 s on the 414k spans of the X archive).
        let may_match = match &candidates {
            Some(marks) => marks[offset],
            None => span_matcher.may_match(span_text.as_bytes()),
        };
        if !may_match {
            continue;
        }
        if !matcher.is_match(span_text.as_bytes()).unwrap_or(true) {
            continue;
        }
        sink.matches.clear();
        searcher
            .search_slice(matcher, span_text.as_bytes(), &mut sink)
            .map_err(Error::from)?;
        let mut best: Option<TextMatch> = None;
        for (rel, match_len) in &sink.matches {
            let remaining = span.len.saturating_sub(*rel);
            // Lookahead AND is zero-width; still a hit when the span has text.
            if remaining == 0 {
                continue;
            }
            let Ok(byte_off) = u32::try_from(*rel) else {
                continue;
            };
            let Ok(match_len) = u32::try_from(*match_len) else {
                continue;
            };
            match_count = match_count.saturating_add(1);
            let candidate = TextMatch {
                span_index,
                byte_off,
                match_len,
            };
            // One packed span is one hit. Keep the first match in that record
            // (smallest offset; longest match if the offset ties).
            match &mut best {
                Some(prev) => {
                    if candidate.byte_off < prev.byte_off
                        || (candidate.byte_off == prev.byte_off
                            && candidate.match_len > prev.match_len)
                    {
                        *prev = candidate;
                    }
                }
                None => best = Some(candidate),
            }
        }
        if let Some(hit) = best {
            raw_hits.push(hit);
        }
    }
    Ok((raw_hits, match_count))
}

/// Which of `spans` contain a prefilter literal, from one aho-corasick
/// pass over their text (SIMD Teddy or memmem) instead of one call per span.
///
/// After a match in span X the search resumes at the end of X, so each
/// marked span costs one hit. A match that starts in X and runs into the
/// next span marks X (a harmless extra PCRE2 call) and the next span is
/// still searched from its own start, so every span that fully contains a
/// literal is marked. `None` (fall back to per-span checks) if spans
/// are not in ascending, non-overlapping text order.
fn prefilter_candidates(
    prefilter: &AhoCorasick,
    text: &str,
    spans: &[TextSpan],
) -> Option<Vec<bool>> {
    let bounds: Vec<(usize, usize)> = spans
        .iter()
        .map(|span| {
            let start = usize::try_from(span.text_off).ok()?;
            let end = start.checked_add(usize::try_from(span.len).ok()?)?;
            (end <= text.len()).then_some((start, end))
        })
        .collect::<Option<_>>()?;
    if bounds.windows(2).any(|pair| pair[0].1 > pair[1].0) {
        return None;
    }
    let mut marks = vec![false; spans.len()];
    let (Some(&(first, _)), Some(&(_, last))) = (bounds.first(), bounds.last()) else {
        return Some(marks);
    };
    let hay = text.as_bytes();
    let mut pos = first;
    while pos < last {
        let Some(found) = prefilter.find(aho_corasick::Input::new(hay).range(pos..last)) else {
            break;
        };
        let at = found.start();
        let index = bounds.partition_point(|&(_, end)| end <= at);
        match bounds.get(index) {
            Some(&(start, end)) if start <= at => {
                marks[index] = true;
                pos = end;
            }
            // Started in a gap between spans: keep looking just after it.
            Some(_) => pos = at + 1,
            None => break,
        }
    }
    Some(marks)
}

fn compile_matcher(query: &CompiledQuery) -> Result<Pcre2Matcher, Error> {
    if query.pattern.is_empty() {
        return Err(Error::EmptyPattern);
    }
    // PCRE2 always (same engine as `rg -P`). AND any order uses lookaheads
    // on one packed span, not the whole archive blob.
    // `caseless` is the grep-pcre2 builder name for case insensitive (`-i`).
    RegexMatcherBuilder::new()
        .caseless(query.flags.ignore_case)
        .fixed_strings(query.flags.fixed_strings)
        .word(query.flags.word_regexp)
        .multi_line(query.multi_line)
        .dotall(query.dotall)
        .extended(query.extended)
        .utf(true)
        .ucp(true)
        .jit_if_available(true)
        .build(&query.pattern)
        .map_err(|error| Error::InvalidPattern(error.to_string()))
}

fn text_blob_searcher() -> Searcher {
    SearcherBuilder::new()
        .line_number(false)
        .bom_sniffing(false)
        .multi_line(false)
        .build()
}

fn load_spans(archive: &Archive) -> Result<Vec<TextSpan>, Error> {
    let count = archive.span_count()?;
    let mut spans = Vec::with_capacity(count);
    for index in 0..count {
        spans.push(archive.span(index)?);
    }
    Ok(spans)
}

impl Sink for OffsetSink<'_> {
    type Error = io::Error;

    fn matched(&mut self, _searcher: &Searcher, mat: &SinkMatch<'_>) -> Result<bool, io::Error> {
        let line = mat.bytes();
        let line_abs = mat.absolute_byte_offset();
        self.matcher
            .find_iter(line, |found| {
                // Lookahead AND is zero-width; still record so the line is a hit.
                let match_len = found.end().saturating_sub(found.start());
                let abs = line_abs.saturating_add(found.start() as u64);
                self.matches.push((abs, match_len));
                true
            })
            .map_err(|error| io::Error::other(error.to_string()))?;
        Ok(true)
    }
}

/// Systemwide default search report.
///
/// Unique hits first (conversation, field, full packed body). Display then
/// groups identical packed bodies: the snippet prints once, then occurrence
/// rows list archive path, conversation id, and field. Two conversation ids
/// or two archives with the same body are one snippet and two occurrence
/// rows. Many PCRE2 matches in one packed message print once. Duplicate
/// packed copies of the same body in one conversation print once. Does not
/// walk `$HOME` for live exports.
pub fn write_search_all(
    memex_dir: &Path,
    pattern: &str,
    ignore_case: bool,
    out: impl Write,
) -> Result<(), Error> {
    write_search_all_with(
        memex_dir,
        pattern,
        SearchFlags {
            ignore_case,
            ..SearchFlags::default()
        },
        out,
    )
}

/// Systemwide default search with [`SearchFlags`]. Pattern is PCRE2.
pub fn write_search_all_with(
    memex_dir: &Path,
    pattern: &str,
    flags: SearchFlags,
    out: impl Write,
) -> Result<(), Error> {
    write_search_all_exec(memex_dir, pattern, SearchExec::from(flags), out)
}

/// Systemwide default search with grouping, unique hits, and a print cap.
pub fn write_search_all_exec(
    memex_dir: &Path,
    pattern: &str,
    exec: SearchExec,
    mut out: impl Write,
) -> Result<(), Error> {
    let mut groups = search_default_exec(memex_dir, pattern, exec)?;
    groups.sort_by(|left, right| {
        section_label(memex_dir, &left.path, left.origin).cmp(&section_label(
            memex_dir,
            &right.path,
            right.origin,
        ))
    });
    let mut unique = 0usize;
    let mut duplicate_omitted = 0usize;
    let mut printed_omitted = 0usize;
    let mut labeled: Vec<(PathBuf, SearchHit)> = Vec::new();
    for group in groups {
        duplicate_omitted = duplicate_omitted.saturating_add(group.duplicate_omitted);
        if group.hits.is_empty() {
            continue;
        }
        unique = unique.saturating_add(group.hits.len());
        printed_omitted = printed_omitted.saturating_add(group.duplicate_omitted);
        let label = match exec.format {
            SearchFormat::Human => section_label(memex_dir, &group.path, group.origin),
            SearchFormat::Json | SearchFormat::Toon => group.path.clone(),
        };
        for hit in group.hits {
            labeled.push((label.clone(), hit));
        }
    }
    let snippet_groups = group_snippet_occurrences(
        labeled
            .iter()
            .map(|(path, hit)| (Some(path.as_path()), hit)),
    );
    let printed = write_search_report(&mut out, &snippet_groups, exec, printed_omitted)?;
    tracing::debug!(unique, printed, duplicate_omitted, "search finished");
    Ok(())
}

/// Alias of [`write_search_all`].
pub fn write_default_search(
    memex_dir: &Path,
    pattern: &str,
    ignore_case: bool,
    out: impl Write,
) -> Result<(), Error> {
    write_search_all(memex_dir, pattern, ignore_case, out)
}

fn section_label(memex_dir: &Path, path: &Path, origin: SearchOrigin) -> PathBuf {
    match origin {
        SearchOrigin::Archive => path.strip_prefix(memex_dir).unwrap_or(path).to_path_buf(),
    }
}

fn unique_hits(hits: Vec<SearchHit>) -> UniqueHits {
    let raw = hits.len();
    let mut seen = HashSet::new();
    let mut unique = Vec::new();
    for hit in hits {
        // One logical message is one hit: conversation, field, full span
        // bytes. Not the snippet window and not the packed start offset.
        let key = (
            hit.conversation_id.clone(),
            hit.field,
            hit.span_text.clone(),
        );
        if seen.insert(key) {
            unique.push(hit);
        }
    }
    let unique = group_by_conversation(unique);
    UniqueHits {
        duplicate_omitted: raw.saturating_sub(unique.len()),
        hits: unique,
    }
}

/// Group unique hits for display and RPC.
///
/// Key is the entire packed span text, not the snippet window. Two unique
/// hits with the same packed body become one snippet group and two
/// occurrence rows. Different packed bodies stay two snippet groups. Does
/// not drop an occurrence.
pub fn group_snippet_occurrences<'a>(
    hits: impl IntoIterator<Item = (Option<&'a Path>, &'a SearchHit)>,
) -> Vec<SearchSnippetGroup> {
    let mut groups: Vec<SearchSnippetGroup> = Vec::new();
    let mut index_by_text: HashMap<String, usize> = HashMap::new();
    for (archive, hit) in hits {
        let occurrence = SearchOccurrence {
            archive: archive.map(Path::to_path_buf),
            conversation_id: hit.conversation_id.clone(),
            field: hit.field,
            title: hit.title.clone(),
            date: hit.date.clone(),
            sender: hit.sender.clone(),
        };
        match index_by_text.entry(hit.span_text.clone()) {
            Entry::Occupied(occupied) => {
                let index = *occupied.get();
                groups[index].occurrences.push(occurrence);
            }
            Entry::Vacant(vacant) => {
                vacant.insert(groups.len());
                groups.push(SearchSnippetGroup {
                    snippet: hit.snippet.clone(),
                    field: hit.field,
                    occurrences: vec![occurrence],
                });
            }
        }
    }
    groups
}

fn group_by_conversation(hits: Vec<SearchHit>) -> Vec<SearchHit> {
    let mut order = Vec::new();
    let mut buckets: HashMap<Option<String>, Vec<SearchHit>> = HashMap::new();
    for hit in hits {
        let key = hit.conversation_id.clone();
        if !buckets.contains_key(&key) {
            order.push(key.clone());
        }
        buckets.entry(key).or_default().push(hit);
    }
    let mut out = Vec::new();
    for key in order {
        if let Some(group) = buckets.remove(&key) {
            out.extend(group);
        }
    }
    out
}

fn write_one_archive_report(
    out: &mut impl Write,
    path: &Path,
    hits: &[SearchHit],
    exec: SearchExec,
    duplicate_omitted: usize,
) -> Result<usize, Error> {
    match exec.format {
        SearchFormat::Human => {
            writeln!(out, "{}", path.display())?;
            write_hits_grouped(out, hits, exec.max_count, duplicate_omitted)
        }
        SearchFormat::Json | SearchFormat::Toon => {
            let groups = group_snippet_occurrences(hits.iter().map(|hit| (Some(path), hit)));
            write_search_report(out, &groups, exec, duplicate_omitted)
        }
    }
}

fn write_search_report(
    out: &mut impl Write,
    groups: &[SearchSnippetGroup],
    exec: SearchExec,
    duplicate_omitted: usize,
) -> Result<usize, Error> {
    match exec.format.wire() {
        None => write_snippet_groups(out, groups, exec.max_count, duplicate_omitted),
        Some(wire) => write_encoded_hits(out, groups, exec.max_count, wire),
    }
}

fn write_encoded_hits(
    out: &mut impl Write,
    groups: &[SearchSnippetGroup],
    max_count: usize,
    format: WireFormat,
) -> Result<usize, Error> {
    let cap = if max_count == 0 {
        groups.len()
    } else {
        max_count.min(groups.len())
    };
    let value = json!({ "hits": &groups[..cap] });
    let encoded = encode_rpc(&value, format).map_err(Error::InvalidParams)?;
    writeln!(out, "{encoded}")?;
    Ok(cap)
}

fn write_hits_grouped(
    out: &mut impl Write,
    hits: &[SearchHit],
    max_count: usize,
    duplicate_omitted: usize,
) -> Result<usize, Error> {
    let groups = group_snippet_occurrences(hits.iter().map(|hit| (None, hit)));
    write_snippet_groups(out, &groups, max_count, duplicate_omitted)
}

fn write_snippet_groups(
    out: &mut impl Write,
    groups: &[SearchSnippetGroup],
    max_count: usize,
    duplicate_omitted: usize,
) -> Result<usize, Error> {
    let cap = if max_count == 0 {
        groups.len()
    } else {
        max_count.min(groups.len())
    };
    for group in &groups[..cap] {
        writeln!(out, "  {}", group.field)?;
        writeln!(out, "    {}", group.snippet)?;
        writeln!(out, "    present in:")?;
        for occurrence in &group.occurrences {
            writeln!(out, "      {occurrence}")?;
        }
    }
    let not_shown = groups.len().saturating_sub(cap);
    if not_shown > 0 || duplicate_omitted > 0 {
        writeln!(
            out,
            "  ({})",
            suppressed_clause(not_shown, duplicate_omitted)
        )?;
    }
    Ok(cap)
}

fn suppressed_clause(not_shown: usize, duplicate_omitted: usize) -> String {
    match (not_shown, duplicate_omitted) {
        (0, n) => format!("{n} duplicate hits omitted"),
        (1, 0) => "1 more snippet group not shown".into(),
        (n, 0) => format!("{n} more snippet groups not shown"),
        (1, d) => format!("1 more snippet group not shown, {d} duplicate hits omitted"),
        (n, d) => format!("{n} more snippet groups not shown, {d} duplicate hits omitted"),
    }
}

impl TriesHeader {
    fn parse(tries: &[u8]) -> Result<Self, Error> {
        if tries.len() < TRIES_HEADER_LEN {
            return Err(Error::InvalidTries);
        }
        if tries[0..8] != TRIES_MAGIC {
            return Err(Error::InvalidTries);
        }
        let version = u32_from(tries, 8).map_err(|_| Error::InvalidTries)?;
        if version != TRIES_VERSION {
            return Err(Error::InvalidTries);
        }
        let header_len = u32_from(tries, 12).map_err(|_| Error::InvalidTries)? as usize;
        if header_len != TRIES_HEADER_LEN {
            return Err(Error::InvalidTries);
        }
        let header = Self {
            cs_fst_off: read_usize(tries, 16)?,
            cs_fst_len: read_usize(tries, 24)?,
            ci_fst_off: read_usize(tries, 32)?,
            ci_fst_len: read_usize(tries, 40)?,
            cs_post_off: read_usize(tries, 48)?,
            cs_post_len: read_usize(tries, 56)?,
            ci_post_off: read_usize(tries, 64)?,
            ci_post_len: read_usize(tries, 72)?,
        };
        slice_tries(tries, header.cs_fst_off, header.cs_fst_len)?;
        slice_tries(tries, header.ci_fst_off, header.ci_fst_len)?;
        slice_tries(tries, header.cs_post_off, header.cs_post_len)?;
        slice_tries(tries, header.ci_post_off, header.ci_post_len)?;
        Ok(header)
    }
}

fn slice_tries(tries: &[u8], off: usize, len: usize) -> Result<&[u8], Error> {
    slice_at(tries, off, len).map_err(|_| Error::InvalidTries)
}

fn finish_index(map: BTreeMap<String, Vec<Hit>>) -> Result<(Vec<u8>, Vec<u8>), Error> {
    let mut builder = MapBuilder::memory();
    let mut lists = Vec::with_capacity(map.len());
    for (key, mut hits) in map {
        if key.is_empty() {
            continue;
        }
        hits.sort_by_key(|hit| (hit.span_index, hit.byte_off));
        hits.dedup();
        let id = lists.len() as u64;
        builder.insert(key.as_bytes(), id)?;
        lists.push(hits);
    }
    let fst_bytes = builder.into_inner()?;
    Ok((fst_bytes, pack_postings(&lists)?))
}

fn pack_postings(lists: &[Vec<Hit>]) -> Result<Vec<u8>, Error> {
    let list_count = u32_fit_usize(lists.len(), "posting list count")?;
    let dir_off = 8usize;
    let dir_bytes = lists
        .len()
        .checked_mul(POSTING_DIR_ENTRY_LEN)
        .ok_or_else(|| Error::ingest("posting directory overflow"))?;
    let hits_start = dir_off
        .checked_add(dir_bytes)
        .ok_or_else(|| Error::ingest("posting directory overflow"))?;
    let mut out = vec![0u8; hits_start];
    out[0..4].copy_from_slice(&list_count.to_le_bytes());
    let mut hits_off = hits_start as u64;
    for (index, list) in lists.iter().enumerate() {
        let hit_count = u32_fit_usize(list.len(), "posting list length")?;
        let entry = dir_off + index * POSTING_DIR_ENTRY_LEN;
        out[entry..entry + 8].copy_from_slice(&hits_off.to_le_bytes());
        out[entry + 8..entry + 12].copy_from_slice(&hit_count.to_le_bytes());
        hits_off = hits_off
            .checked_add((list.len() * HIT_LEN) as u64)
            .ok_or_else(|| Error::ingest("posting hits overflow"))?;
    }
    for list in lists {
        for hit in list {
            out.extend_from_slice(&hit.span_index.to_le_bytes());
            out.extend_from_slice(&hit.byte_off.to_le_bytes());
        }
    }
    Ok(out)
}

fn materialize(archive: &Archive, hits: &[TextMatch]) -> Result<Vec<SearchHit>, Error> {
    if hits.is_empty() {
        // No payload read, so no bytecheck of it (see Archive::open_for_search).
        return Ok(Vec::new());
    }
    let text = archive.text()?;
    let root = archive.root()?;
    let mut locator = ResponseLocator::default();
    let mut out = Vec::with_capacity(hits.len());
    for hit in hits {
        let span = archive.span(hit.span_index as usize)?;
        let span_text = span_str(text, &span)?;
        let off = hit.byte_off as usize;
        if off >= span_text.len() || !span_text.is_char_boundary(off) {
            return Err(Error::InvalidArchive);
        }
        let match_len = hit.match_len as usize;
        let snippet = make_snippet(span_text, off, match_len);
        let Some(record) = root.conversations.get(span.record_index as usize) else {
            return Err(Error::InvalidArchive);
        };
        let conversation_id = record
            .item
            .conversation
            .id
            .as_ref()
            .map(|id| id.as_str().to_owned());
        let conversation = &record.item.conversation;
        let title = conversation
            .title
            .as_ref()
            .map(|title| title.as_str().to_owned())
            .filter(|title| !title.is_empty());
        let response = locator
            .locate(archive, record, hit.span_index as usize, &span, span_text)
            .and_then(|index| record.item.responses.get(index));
        let sender = response
            .and_then(|item| item.response.sender.as_ref())
            .map(|sender| sender.as_str().to_owned())
            .filter(|sender| !sender.is_empty());
        let date = response
            .and_then(|item| item.response.create_time.as_ref())
            .and_then(archived_timestamp_display)
            .or_else(|| {
                conversation
                    .modify_time
                    .as_ref()
                    .or(conversation.create_time.as_ref())
                    .and_then(archived_timestamp_display)
            });
        out.push(SearchHit {
            conversation_id,
            field: field_name(span.field_id),
            snippet,
            span_off: span.text_off,
            span_text: span_text.to_owned(),
            title,
            date,
            sender,
        });
    }
    Ok(out)
}

/// Maps a message span back to the response it came from, per conversation.
///
/// Ingest writes spans in order: each conversation's title and summary, then
/// one span per non-empty text part of each response (see `build_text`). The
/// first response span of a record is found by binary search; the ordinal of
/// the span inside that record picks the response. A plain-string message must
/// equal the span text, or no response is reported (old or unusual layouts
/// fall back to the conversation time).
#[derive(Default)]
struct ResponseLocator {
    first_span: HashMap<u32, Option<usize>>,
    ordinals: HashMap<u32, Vec<u32>>,
}

impl ResponseLocator {
    fn locate(
        &mut self,
        archive: &Archive,
        record: &crate::archive::ArchivedConversationRecord,
        span_index: usize,
        span: &TextSpan,
        span_text: &str,
    ) -> Option<usize> {
        if span.record_kind != crate::archive::RECORD_RESPONSE {
            return None;
        }
        let record_index = span.record_index;
        let first = *self
            .first_span
            .entry(record_index)
            .or_insert_with(|| first_response_span(archive, record_index));
        let ordinal = span_index.checked_sub(first?)?;
        let list = self
            .ordinals
            .entry(record_index)
            .or_insert_with(|| response_ordinals(record));
        let index = *list.get(ordinal)? as usize;
        let response = record.item.responses.get(index)?;
        if let Some(crate::schema::ArchivedJsonAtom::String(body)) =
            response.response.message.as_ref()
            && body.as_str() != span_text
        {
            return None;
        }
        Some(index)
    }
}

fn first_response_span(archive: &Archive, record_index: u32) -> Option<usize> {
    let count = archive.span_count().ok()?;
    let key = |index: usize| -> Option<(u32, u8)> {
        let span = archive.span(index).ok()?;
        let kind = u8::from(span.record_kind == crate::archive::RECORD_RESPONSE);
        Some((span.record_index, kind))
    };
    let target = (record_index, 1u8);
    let (mut low, mut high) = (0usize, count);
    while low < high {
        let mid = low + (high - low) / 2;
        if key(mid)? < target {
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    (low < count && key(low)? == target).then_some(low)
}

fn response_ordinals(record: &crate::archive::ArchivedConversationRecord) -> Vec<u32> {
    let mut out = Vec::new();
    for (index, response) in record.item.responses.iter().enumerate() {
        let spans = response
            .response
            .message
            .as_ref()
            .map_or(0, count_message_spans);
        for _ in 0..spans {
            out.push(index as u32);
        }
    }
    out
}

fn count_message_spans(atom: &crate::schema::ArchivedJsonAtom) -> usize {
    use crate::schema::ArchivedJsonAtom as A;
    match atom {
        A::String(value) => usize::from(!value.is_empty()),
        A::Array(values) => values.iter().map(count_part_spans).sum(),
        A::Object(_) => count_part_spans(atom),
        _ => 0,
    }
}

fn count_part_spans(atom: &crate::schema::ArchivedJsonAtom) -> usize {
    use crate::schema::ArchivedJsonAtom as A;
    match atom {
        A::String(value) => usize::from(!value.is_empty()),
        A::Object(fields) => {
            let mut is_text = false;
            let mut body_len = None;
            for (key, value) in fields.iter() {
                match (key.as_str(), value) {
                    ("type", A::String(kind)) => is_text = kind.as_str() == "text",
                    ("text", A::String(body)) => body_len = Some(body.len()),
                    _ => {}
                }
            }
            usize::from(is_text && body_len.is_some_and(|len| len > 0))
        }
        A::Array(values) => values.iter().map(count_part_spans).sum(),
        _ => 0,
    }
}

/// Local `YYYY-MM-DD HH:MM` for a stored timestamp, when it can be read.
fn archived_timestamp_display(ts: &crate::schema::ArchivedTimestamp) -> Option<String> {
    use crate::schema::ArchivedTimestamp as T;
    match ts {
        T::Iso(text) => crate::timefmt::display_text(text.as_str()),
        T::BsonDate { date } => archived_atom_display(date),
        T::Other(atom) => archived_atom_display(atom),
    }
}

fn archived_atom_display(atom: &crate::schema::ArchivedJsonAtom) -> Option<String> {
    use crate::schema::ArchivedJsonAtom as A;
    use crate::timefmt::{local_minutes, unix_from_number};
    match atom {
        A::String(text) => crate::timefmt::display_text(text.as_str()),
        A::I64(value) => unix_from_number(value.to_native() as f64).map(local_minutes),
        A::U64(value) => unix_from_number(value.to_native() as f64).map(local_minutes),
        A::F64(value) => unix_from_number(value.to_native()).map(local_minutes),
        A::Object(fields) => fields
            .iter()
            .find(|(key, _)| matches!(key.as_str(), "$numberLong" | "$date"))
            .and_then(|(_, value)| archived_atom_display(value)),
        _ => None,
    }
}

fn field_name(field_id: u32) -> &'static str {
    match field_id {
        FIELD_TITLE => "title",
        FIELD_SUMMARY => "summary",
        FIELD_MESSAGE => "message",
        _ => "unknown",
    }
}

fn make_snippet(span_text: &str, token_off: usize, token_len: usize) -> String {
    let token_end = token_off.saturating_add(token_len).min(span_text.len());
    let mut start = token_off.saturating_sub(SNIPPET_RADIUS);
    while start > 0 && !span_text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = token_end
        .saturating_add(SNIPPET_RADIUS)
        .min(span_text.len());
    while end < span_text.len() && !span_text.is_char_boundary(end) {
        end += 1;
    }
    let mut snippet = String::new();
    if start > 0 {
        snippet.push_str("...");
    }
    for ch in span_text[start..end].chars() {
        if matches!(ch, '\n' | '\r' | '\t') {
            snippet.push(' ');
        } else {
            snippet.push(ch);
        }
    }
    if end < span_text.len() {
        snippet.push_str("...");
    }
    snippet
}

fn span_str<'a>(text: &'a str, span: &TextSpan) -> Result<&'a str, Error> {
    let start = usize::try_from(span.text_off).map_err(|_| Error::InvalidArchive)?;
    let len = usize::try_from(span.len).map_err(|_| Error::InvalidArchive)?;
    let end = start.checked_add(len).ok_or(Error::InvalidArchive)?;
    if end > text.len() || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
        return Err(Error::InvalidArchive);
    }
    Ok(&text[start..end])
}

fn for_each_token<E>(
    text: &str,
    mut visit: impl FnMut(usize, &str) -> Result<(), E>,
) -> Result<(), E> {
    let mut start = None;
    for (index, ch) in text.char_indices() {
        if ch.is_alphanumeric() {
            if start.is_none() {
                start = Some(index);
            }
        } else if let Some(token_start) = start.take() {
            let token = &text[token_start..index];
            if !token.is_empty() {
                visit(token_start, token)?;
            }
        }
    }
    if let Some(token_start) = start {
        let token = &text[token_start..];
        if !token.is_empty() {
            visit(token_start, token)?;
        }
    }
    Ok(())
}

fn append_aligned(buf: &mut Vec<u8>, bytes: &[u8]) -> (u64, u64) {
    let pad = (8 - (buf.len() % 8)) % 8;
    buf.resize(buf.len() + pad, 0);
    let off = buf.len() as u64;
    buf.extend_from_slice(bytes);
    (off, bytes.len() as u64)
}

fn read_usize(bytes: &[u8], off: usize) -> Result<usize, Error> {
    usize::try_from(u64_from(bytes, off).map_err(|_| Error::InvalidTries)?)
        .map_err(|_| Error::InvalidTries)
}

#[cfg(test)]
mod unique_print_tests {
    use super::{
        DEFAULT_SEARCH_MAX_COUNT, SEARCH_PRINT_FLOOD_LINES, SearchHit, SearchSnippetGroup,
        group_snippet_occurrences, unique_hits, write_hits_grouped,
    };

    fn groups_for(hits: &[SearchHit]) -> Vec<SearchSnippetGroup> {
        group_snippet_occurrences(hits.iter().map(|hit| (None, hit)))
    }

    fn hit(id: &str, span_off: u64, span_text: &str) -> SearchHit {
        hit_with_snippet(id, span_off, span_text, span_text)
    }

    fn hit_with_snippet(id: &str, span_off: u64, span_text: &str, snippet: &str) -> SearchHit {
        SearchHit {
            conversation_id: Some(id.to_owned()),
            field: "message",
            snippet: snippet.to_owned(),
            span_off,
            span_text: span_text.to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn same_span_twice_is_one_unique_hit() {
        let found = unique_hits(vec![
            hit("same-convo", 40, "packed twice"),
            hit("same-convo", 40, "packed twice"),
        ]);
        assert_eq!(found.hits.len(), 1);
        assert_eq!(found.duplicate_omitted, 1);
        assert_eq!(found.hits[0].conversation_id.as_deref(), Some("same-convo"));
    }

    #[test]
    fn same_span_text_two_offsets_is_one_unique_hit() {
        let found = unique_hits(vec![
            hit_with_snippet("same-convo", 40, "packed twice", "first snippet"),
            hit_with_snippet("same-convo", 4000, "packed twice", "second snippet"),
        ]);
        assert_eq!(found.hits.len(), 1);
        assert_eq!(found.duplicate_omitted, 1);
        assert_eq!(
            found.hits[0].snippet, "first snippet",
            "snippet must come from the first kept packed copy"
        );
        assert_eq!(found.hits[0].span_off, 40);
    }

    #[test]
    fn sliding_snippets_same_span_are_one_unique_hit() {
        let body = "packed message to you, I did tell myself extra";
        let found = unique_hits(vec![
            hit_with_snippet("same-convo", 100, body, "... to you, I did tell myself"),
            hit_with_snippet("same-convo", 100, body, "...to you, I did tell myself"),
            hit_with_snippet("same-convo", 100, body, "...o you, I did tell myself"),
        ]);
        assert_eq!(found.hits.len(), 1);
        assert_eq!(found.duplicate_omitted, 2);
        assert_eq!(
            found.hits[0].snippet, "... to you, I did tell myself",
            "snippet must come from the first match in that packed message"
        );
    }

    #[test]
    fn different_message_bodies_stay_two_unique_hits() {
        let found = unique_hits(vec![
            hit("same-convo", 100, "alpha-unique-msg"),
            hit("same-convo", 200, "beta-unique-msg"),
        ]);
        assert_eq!(found.hits.len(), 2);
        assert_eq!(found.duplicate_omitted, 0);
    }

    #[test]
    fn same_snippet_window_different_bodies_stay_two_unique_hits() {
        let found = unique_hits(vec![
            hit_with_snippet(
                "same-convo",
                100,
                "aaa in the first packed message body",
                "aaa",
            ),
            hit_with_snippet(
                "same-convo",
                200,
                "aaa in the second packed message body",
                "aaa",
            ),
        ]);
        assert_eq!(
            found.hits.len(),
            2,
            "unique hits must not key on the snippet window"
        );
        assert_eq!(found.duplicate_omitted, 0);
    }

    #[test]
    fn title_and_message_stay_two_unique_hits() {
        let found = unique_hits(vec![
            SearchHit {
                conversation_id: Some("same-convo".into()),
                field: "title",
                snippet: "aaa".into(),
                span_off: 0,
                span_text: "aaa".into(),
                ..Default::default()
            },
            SearchHit {
                conversation_id: Some("same-convo".into()),
                field: "message",
                snippet: "aaa".into(),
                span_off: 40,
                span_text: "aaa".into(),
                ..Default::default()
            },
        ]);
        assert_eq!(found.hits.len(), 2);
        assert_eq!(found.duplicate_omitted, 0);
        let groups = groups_for(&found.hits);
        assert_eq!(
            groups.len(),
            1,
            "the grouping key is full span text, so the same packed bytes are one snippet, got {groups:?}"
        );
        assert_eq!(groups[0].occurrences.len(), 2);
        let mut fields: Vec<_> = groups[0]
            .occurrences
            .iter()
            .map(|occurrence| occurrence.field)
            .collect();
        fields.sort();
        assert_eq!(fields, ["message", "title"]);
    }

    #[test]
    fn two_conversations_stay_two_unique_hits() {
        let found = unique_hits(vec![
            hit("convo-a", 0, "alpha unique text"),
            hit("convo-b", 40, "beta unique text"),
        ]);
        assert_eq!(found.hits.len(), 2);
        assert_eq!(found.duplicate_omitted, 0);
    }

    #[test]
    fn two_conversations_same_body_are_one_snippet_two_occurrences() {
        let found = unique_hits(vec![
            hit("convo-a", 0, "same sentence"),
            hit("convo-b", 40, "same sentence"),
        ]);
        assert_eq!(
            found.hits.len(),
            2,
            "uniqueness still keeps both conversation ids; grouping must not drop an occurrence"
        );
        assert_eq!(found.duplicate_omitted, 0);
        let groups = groups_for(&found.hits);
        assert_eq!(
            groups.len(),
            1,
            "presentation is one snippet for the same packed body, got {groups:?}"
        );
        assert_eq!(
            groups[0].occurrences.len(),
            2,
            "two conversation ids must be two occurrence rows, got {groups:?}"
        );
        let mut ids: Vec<_> = groups[0]
            .occurrences
            .iter()
            .map(|occurrence| occurrence.conversation_id.as_deref().unwrap_or("-"))
            .collect();
        ids.sort();
        assert_eq!(ids, ["convo-a", "convo-b"]);
        assert_eq!(groups[0].snippet, "same sentence");
    }

    #[test]
    fn two_different_bodies_are_two_snippet_groups() {
        let found = unique_hits(vec![
            hit("convo-a", 0, "alpha unique text"),
            hit("convo-b", 40, "beta unique text"),
        ]);
        let groups = groups_for(&found.hits);
        assert_eq!(
            groups.len(),
            2,
            "different packed bodies stay two snippet blocks, got {groups:?}"
        );
        assert!(groups.iter().all(|group| group.occurrences.len() == 1));
    }

    #[test]
    fn overlapping_same_id_same_bytes_are_one_snippet_one_occurrence() {
        let found = unique_hits(vec![
            hit("dump-convo", 40, "packed-copy-token"),
            hit("dump-convo", 4000, "packed-copy-token"),
        ]);
        assert_eq!(found.hits.len(), 1);
        let groups = groups_for(&found.hits);
        assert_eq!(groups.len(), 1);
        assert_eq!(
            groups[0].occurrences.len(),
            1,
            "overlapping dumps of the same id and bytes stay one occurrence, got {groups:?}"
        );
    }

    #[test]
    fn write_hits_grouped_prints_same_body_once_then_occurrences() {
        let hits = unique_hits(vec![
            hit("convo-a", 0, "same sentence"),
            hit("convo-b", 40, "same sentence"),
        ])
        .hits;
        let mut out = Vec::new();
        write_hits_grouped(&mut out, &hits, 0, 0).expect("print grouped hits");
        let text = String::from_utf8(out).expect("utf-8");
        assert_eq!(
            text.matches("same sentence").count(),
            1,
            "the paragraph must print once, got {text:?}"
        );
        assert!(text.contains("present in:"), "got {text:?}");
        assert!(
            text.contains("conversation convo-a  field message"),
            "got {text:?}"
        );
        assert!(
            text.contains("conversation convo-b  field message"),
            "got {text:?}"
        );
    }

    #[test]
    fn missing_conversation_id_same_body_is_one_unique_hit() {
        let found = unique_hits(vec![
            SearchHit {
                conversation_id: None,
                field: "message",
                snippet: "first snippet".into(),
                span_off: 0,
                span_text: "packed body".into(),
                ..Default::default()
            },
            SearchHit {
                conversation_id: None,
                field: "message",
                snippet: "second snippet".into(),
                span_off: 80,
                span_text: "packed body".into(),
                ..Default::default()
            },
        ]);
        assert_eq!(found.hits.len(), 1);
        assert_eq!(found.duplicate_omitted, 1);
        assert_eq!(found.hits[0].snippet, "first snippet");
    }

    #[test]
    fn missing_conversation_id_different_bodies_stay_two_unique_hits() {
        let found = unique_hits(vec![
            SearchHit {
                conversation_id: None,
                field: "message",
                snippet: "alpha".into(),
                span_off: 0,
                span_text: "alpha body".into(),
                ..Default::default()
            },
            SearchHit {
                conversation_id: None,
                field: "message",
                snippet: "beta".into(),
                span_off: 80,
                span_text: "beta body".into(),
                ..Default::default()
            },
        ]);
        assert_eq!(found.hits.len(), 2);
        assert_eq!(found.duplicate_omitted, 0);
    }

    #[test]
    fn default_print_cap_does_not_print_250k_lines() {
        const {
            assert!(DEFAULT_SEARCH_MAX_COUNT > 0);
            assert!(DEFAULT_SEARCH_MAX_COUNT < SEARCH_PRINT_FLOOD_LINES);
        }
        let hits: Vec<SearchHit> = (0..1_000)
            .map(|i| hit(&format!("c{i}"), i as u64, &format!("snippet {i}")))
            .collect();
        let mut out = Vec::new();
        let printed = write_hits_grouped(&mut out, &hits, DEFAULT_SEARCH_MAX_COUNT, 0)
            .expect("print grouped hits");
        assert_eq!(printed, DEFAULT_SEARCH_MAX_COUNT);
        let text = String::from_utf8(out).expect("utf-8");
        let lines = text.lines().count();
        assert!(
            lines < SEARCH_PRINT_FLOOD_LINES,
            "default cap must not print 250k lines, got {lines}"
        );
        assert!(
            text.contains("more snippet groups not shown"),
            "suppressed snippet-group count must appear, got {text:?}"
        );
        assert_eq!(
            text.matches("present in:").count(),
            DEFAULT_SEARCH_MAX_COUNT
        );
    }
}

#[cfg(test)]
mod search_workers_tests {
    use super::search_worker_count;

    #[test]
    fn search_worker_count_is_min_of_files_and_available_parallelism() {
        assert_eq!(search_worker_count(0), 1);
        assert_eq!(search_worker_count(1), 1);
        let cpus = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1);
        assert_eq!(search_worker_count(cpus), cpus);
        assert_eq!(search_worker_count(cpus.saturating_add(50)), cpus);
        if cpus > 4 {
            assert!(
                search_worker_count(8) > 4,
                "there is no four-map cap; eight files on more than four CPUs use more than four workers"
            );
        }
        assert_eq!(
            search_worker_count(2),
            2.min(cpus),
            "two archives use min(2, available parallelism) workers"
        );
    }
}

#[cfg(test)]
mod prefilter_tests {
    use super::{TextSpan, prefilter_candidates};

    #[test]
    fn prefilter_marks_spans_across_boundaries_and_gaps() {
        use aho_corasick::AhoCorasick;
        let prefilter = AhoCorasick::new(["ab", "bc", "zz"]).expect("ac");
        // "xxa" | "bcy" | gap "-" | "qzz" | "nothing"
        let text = "xxabcy-qzznothing";
        let span = |text_off: u64, len: u64| TextSpan {
            text_off,
            len,
            record_kind: 0,
            record_index: 0,
            field_id: 0,
        };
        let spans = [span(0, 3), span(3, 3), span(7, 3), span(10, 7)];
        let marks = prefilter_candidates(&prefilter, text, &spans).expect("ordered spans");
        // "ab" crosses spans 0 and 1: span 0 is an extra candidate, and span 1
        // is still searched from its own start, where "bc" is.
        assert_eq!(marks, vec![true, true, true, false]);
        let unordered = [span(3, 3), span(0, 3)];
        assert!(prefilter_candidates(&prefilter, text, &unordered).is_none());
    }
}

#[cfg(test)]
mod needle_tests {
    use super::{CompiledQuery, NeedleSource, SearchFlags, extract_needles, prefilter_pays_off};
    use crate::query::compile_query;

    fn needles(pattern: &str, ignore_case: bool) -> Option<super::Needles> {
        let flags = SearchFlags {
            ignore_case,
            ..SearchFlags::default()
        };
        let query: CompiledQuery = compile_query(pattern, flags).expect("query");
        extract_needles(&query, Some(pattern))
    }

    fn strings(found: &super::Needles) -> Vec<String> {
        let mut out: Vec<String> = found
            .literals
            .iter()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .collect();
        out.sort();
        out
    }

    #[test]
    fn regex_alternation_gives_one_prefix_per_branch() {
        let found = needles("/(bitcoin|lightning|taproot) fees/", false).expect("literals");
        assert_eq!(found.source, NeedleSource::RegexPrefixes);
        assert_eq!(
            strings(&found),
            ["bitcoin fees", "lightning fees", "taproot fees"]
        );
    }

    #[test]
    fn caseless_regex_spells_out_unicode_case_variants() {
        let found = needles("/ok/i", true).expect("literals");
        let all = strings(&found);
        assert!(
            all.contains(&"ok".to_owned()) && all.contains(&"OK".to_owned()),
            "{all:?}"
        );
        assert!(
            all.iter().any(|lit| lit.contains('\u{212A}')),
            "KELVIN SIGN folds to k: {all:?}"
        );
    }

    #[test]
    fn patterns_without_a_literal_start_or_pcre_only_syntax_get_none() {
        assert!(needles(r"/\d{3}-\d{4}x+\w*/", false).is_none_or(|n| !n.literals.is_empty()));
        assert!(
            needles(r"/.{0,40}mining/", false).is_none(),
            "no literal start"
        );
        assert!(needles(r"/(\w)\1/", false).is_none(), "backreference");
        assert!(needles(r"/(?<=@)name/", false).is_none(), "lookbehind");
        assert!(needles(r"/x?y?/", false).is_none(), "can match empty");
    }

    #[test]
    fn human_terms_fold_ascii_and_add_the_two_unicode_extras() {
        let found = needles("bitcoin mining", true).expect("terms");
        assert_eq!(found.source, NeedleSource::Terms);
        assert_eq!(found.terms, 2);
        assert!(found.ascii_fold);
        assert_eq!(found.literals.len(), 4, "2 terms + KELVIN SIGN + LONG S");
        assert!(
            needles("caf\u{e9} bar", true).is_none(),
            "non-ASCII caseless term"
        );
        assert!(
            needles("caf\u{e9} bar", false).is_some(),
            "exact case keeps it"
        );
        assert!(prefilter_pays_off(&found));
    }

    #[test]
    fn auto_rule_per_query_class() {
        let on = |pattern: &str, ignore_case: bool| {
            needles(pattern, ignore_case).is_some_and(|found| prefilter_pays_off(&found))
        };
        // Two or more terms: on, either case mode.
        assert!(on("bitcoin mining", true));
        assert!(on("bitcoin mining", false));
        assert!(on("widget OR sprocket OR hyperdrive", true));
        // One term or phrase: on only when case-sensitive.
        assert!(!on("hyperdrive", true));
        assert!(!on("\"let me know if you have any questions\"", true));
        assert!(on("HyperDrive", false));
        assert!(on("\"Synth Lizard Club\"", false));
        // Regexes never use it in auto mode, even with a long literal prefix.
        assert!(!on("/(bitcoin|lightning|taproot)/", false));
        assert!(!on("/Bitcoin/", false));
        // Non-ASCII caseless terms cannot be folded cheaply: no prefilter.
        assert!(!on("caf\u{e9} bar", true));
    }
}
