//! `memex update`: refresh every known source into its archive.
//!
//! Known sources are explicit paths, listed before anything is written:
//!
//! 1. Every source path recorded in an existing archive's export manifest
//!    under `agents/`, `social/`, and `notes/` that still exists. These keep
//!    the archive they were first ingested into (so `--account` overrides stick).
//! 2. Export shapes under `~/Downloads`, `~/Documents`, and `~/Desktop` (X, Meta,
//!    ChatGPT, and Grok zips or folders, Telegram `result.json`, Signal
//!    `signal-export-*/main.jsonl`).
//! 3. Every Obsidian vault (a folder with `.obsidian/`) and every `.agents/reports`
//!    folder under `$HOME`, skipping caches, build trees, and test fixtures.
//! 4. `~/.grok/sessions/session_search.sqlite` when it has a `session_docs` table,
//!    and directories under `~/.grok/sessions` that contain `chat_history.jsonl`.
//!
//! A source is ingested only when its archive is missing, the path is not in
//! that archive's manifest yet, or a file under it is newer than the archive.
//! `--force` ingests every source. Ingest merges into the existing archive.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use crate::Error;
use crate::config::Config;
use crate::ingest::{self, IngestReport};

/// Folders under `$HOME` walked for export dumps (not vaults or reports).
pub const EXPORT_ROOTS: [&str; 3] = ["Downloads", "Documents", "Desktop"];

/// Depth below each export root.
const EXPORT_ROOT_DEPTH: u32 = 6;

/// Depth below `$HOME` for the vault and reports walk.
const VAULT_WALK_DEPTH: u32 = 10;

/// Source names accepted by `--source` and the archive folders they select.
pub const SOURCE_ALIASES: &[(&str, &str)] = &[
    ("x", "social/x"),
    ("twitter", "social/x"),
    ("signal", "social/signal"),
    ("telegram", "social/telegram"),
    ("tg", "social/telegram"),
    ("meta", "social/meta"),
    ("facebook", "social/meta"),
    ("instagram", "social/meta"),
    ("grok", "agents/grok"),
    ("grok-oss", "agents/grok-oss"),
    ("sessions", "agents/grok-oss"),
    ("chatgpt", "agents/chatgpt"),
    ("reports", "agents/reports"),
    ("obsidian", "notes/obsidian"),
    ("vaults", "notes/obsidian"),
    ("markdown", "notes/markdown"),
    ("notes", "notes"),
    ("social", "social"),
    ("agents", "agents"),
    ("eridu", "eridu"),
];

/// Archive folder for a `--source` name. Unknown names with a slash are taken as
/// a folder under the memex directory. Other unknown names are an error.
pub fn source_folder(name: &str) -> Result<String, Error> {
    let lower = name.trim().trim_matches('/').to_ascii_lowercase();
    if let Some((_, folder)) = SOURCE_ALIASES.iter().find(|(alias, _)| *alias == lower) {
        return Ok((*folder).to_owned());
    }
    if lower.contains('/') && !lower.split('/').any(|part| part == "..") {
        // `obsidian/AlphaNotes` is one archive: expand a leading alias, keep the rest.
        if let Some((head, rest)) = lower.split_once('/')
            && let Some((_, folder)) = SOURCE_ALIASES.iter().find(|(alias, _)| *alias == head)
        {
            return Ok(format!("{folder}/{rest}"));
        }
        return Ok(lower);
    }
    let names: Vec<&str> = SOURCE_ALIASES.iter().map(|(alias, _)| *alias).collect();
    Err(Error::InvalidParams(format!(
        "unknown source {name:?}; use one of: {}, or a folder such as social/x",
        names.join(", ")
    )))
}

/// True when `relative` (an archive path under the memex directory) sits in `folder`.
///
/// Case does not matter, and the folder may go one level deeper to name one
/// archive (`obsidian/AlphaNotes`, `social/telegram/synthuser`).
pub fn archive_in_folder(relative: &Path, folder: &str) -> bool {
    let relative = relative.to_string_lossy().to_ascii_lowercase();
    let relative = relative.strip_suffix(".majestic").unwrap_or(&relative);
    let folder = folder.trim_matches('/').to_ascii_lowercase();
    relative == folder
        || relative
            .strip_prefix(folder.as_str())
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Filter archive paths by `--source` names. Empty names keep every path.
pub fn filter_archives_by_source(
    memex_dir: &Path,
    paths: Vec<PathBuf>,
    sources: &[String],
) -> Result<Vec<PathBuf>, Error> {
    if sources.is_empty() {
        return Ok(paths);
    }
    let folders = sources
        .iter()
        .map(|name| source_folder(name))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(paths
        .into_iter()
        .filter(|path| {
            let relative = path.strip_prefix(memex_dir).unwrap_or(path);
            folders
                .iter()
                .any(|folder| archive_in_folder(relative, folder))
        })
        .collect())
}

/// Why a source will (or will not) be ingested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceState {
    /// The target archive does not exist yet.
    NewArchive,
    /// The archive exists but this path is not in its export manifest.
    NotIngested,
    /// A file under this path is newer than the archive.
    Changed,
    /// Already in the archive and not newer than it.
    Unchanged,
    /// `--force`.
    Forced,
    /// Same export as another source of this archive (a zip next to its
    /// unpacked folder, or a byte-identical zip). Not ingested twice.
    Duplicate,
    /// Looks like an export but could not be read (for example a truncated
    /// `result.json`). Not ingested; the note says why.
    Unreadable,
}

impl SourceState {
    pub fn label(self) -> &'static str {
        match self {
            Self::NewArchive => "new archive",
            Self::NotIngested => "not ingested yet",
            Self::Changed => "changed",
            Self::Unchanged => "unchanged",
            Self::Forced => "forced",
            Self::Duplicate => "duplicate",
            Self::Unreadable => "unreadable",
        }
    }

    pub fn needs_ingest(self) -> bool {
        !matches!(self, Self::Unchanged | Self::Duplicate | Self::Unreadable)
    }
}

/// One known source and the archive it feeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownSource {
    pub path: PathBuf,
    pub service: String,
    pub account: String,
    pub archive: PathBuf,
    pub state: SourceState,
    /// Why a source is a duplicate or unreadable.
    pub note: Option<String>,
}

/// Options for [`run_update`].
#[derive(Debug, Clone, Default)]
pub struct UpdateOptions {
    pub dry_run: bool,
    pub force: bool,
    /// `--source` names. Empty means every source.
    pub sources: Vec<String>,
    /// Copy each archive here (same relative path) before it is rewritten.
    pub backup_dir: Option<PathBuf>,
}

/// What [`run_update`] did.
#[derive(Debug, Clone, Default)]
pub struct UpdateSummary {
    pub sources: Vec<KnownSource>,
    pub reports: Vec<IngestReport>,
    pub failures: Vec<(PathBuf, String)>,
}

/// Every Obsidian vault and `.agents/reports` folder under `home`.
pub fn discover_vaults_and_reports(home: &Path, config: &Config) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut vaults = Vec::new();
    let mut reports = Vec::new();
    walk_vaults(
        home,
        home,
        VAULT_WALK_DEPTH,
        config,
        &mut vaults,
        &mut reports,
    );
    vaults.sort();
    reports.sort();
    (vaults, reports)
}

fn walk_vaults(
    home: &Path,
    dir: &Path,
    depth: u32,
    config: &Config,
    vaults: &mut Vec<PathBuf>,
    reports: &mut Vec<PathBuf>,
) {
    if ingest::is_obsidian_vault(dir) {
        vaults.push(dir.to_path_buf());
        return;
    }
    if ingest::is_agents_reports_dir(dir) {
        reports.push(dir.to_path_buf());
        return;
    }
    if depth == 0 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if ingest::home_scan_skip_reason(home, &path, config).is_some() || is_vault_walk_skip(&path)
        {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() && !file_type.is_symlink() {
            walk_vaults(home, &path, depth - 1, config, vaults, reports);
        }
    }
}

/// Test fixtures, nix stores, and app data that never hold a real vault.
fn is_vault_walk_skip(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if name == "fixtures"
        && path
            .parent()
            .and_then(|parent| parent.file_name())
            .is_some_and(|parent| parent == "tests")
    {
        return true;
    }
    matches!(
        name,
        "nix-v3root"
            | ".rustup"
            | ".npm"
            | ".nvm"
            | ".m2"
            | ".gradle"
            | "venv"
            | ".venv"
            | "__pycache__"
            | "dist"
            | "build"
    ) || name.starts_with(".Trash")
}

/// List every known source and whether it needs ingest. Writes nothing.
pub fn discover_known_sources(
    home: &Path,
    config: &Config,
    force: bool,
) -> Result<Vec<KnownSource>, Error> {
    let memex_dir = crate::config::expand_tilde(&config.memex_dir, home);
    // path -> (service, account) from manifests, which win over inference.
    let mut pinned: BTreeMap<PathBuf, (String, String)> = BTreeMap::new();
    let mut manifests: HashMap<PathBuf, Vec<String>> = HashMap::new();
    for archive in crate::list_memex_archives(&memex_dir)? {
        let relative = archive.strip_prefix(&memex_dir).unwrap_or(&archive);
        let Some(top) = relative.components().next() else {
            continue;
        };
        if !matches!(
            top.as_os_str().to_str(),
            Some("agents" | "social" | "notes")
        ) {
            continue;
        }
        let Some((service, account)) = scope_of_archive(relative) else {
            continue;
        };
        let opened = match crate::Archive::open(&archive) {
            Ok(opened) => opened,
            Err(error) => {
                crate::logging::log_unreadable_archive(&archive, &error);
                continue;
            }
        };
        let root = opened.root()?;
        let mut paths = Vec::new();
        for export in root.exports.iter() {
            let source = export.source_path.as_str().to_owned();
            if Path::new(&source).exists() {
                pinned
                    .entry(PathBuf::from(&source))
                    .or_insert_with(|| (service.clone(), account.clone()));
            }
            paths.push(source);
        }
        manifests.insert(archive.clone(), paths);
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    for root in EXPORT_ROOTS {
        let dir = home.join(root);
        if dir.is_dir() {
            ingest::walk_home_scan(home, &dir, EXPORT_ROOT_DEPTH, config, &mut candidates)?;
        }
    }
    let (vaults, reports) = discover_vaults_and_reports(home, config);
    candidates.extend(vaults);
    candidates.extend(reports);
    let sessions = home
        .join(".grok")
        .join("sessions")
        .join("session_search.sqlite");
    if ingest::is_home_scan_session_sqlite(&sessions) {
        candidates.push(sessions);
    }
    let session_dirs = grok_oss_session_dirs(home);
    if !session_dirs.is_empty() {
        let account = ingest::process_user_account()?;
        for path in session_dirs {
            pinned
                .entry(path.clone())
                .or_insert_with(|| (crate::GROK_OSS_SERVICE.to_owned(), account.clone()));
            candidates.push(path);
        }
    }
    candidates.extend(pinned.keys().cloned());
    candidates.sort();
    candidates.dedup();

    let mut out = Vec::new();
    for path in candidates {
        let (service, account) = match pinned.get(&path) {
            Some(scope) => scope.clone(),
            None => match ingest::infer_ingest_scope_in(&path, home, config) {
                Ok(scope) => (scope.service, scope.account),
                Err(Error::NotGrokExport) => {
                    tracing::debug!(path = %path.display(), "not a memex source");
                    continue;
                }
                Err(error) => {
                    if let Some(service) = looks_like_service(&path) {
                        let note = unreadable_note(&path, &error);
                        out.push(KnownSource {
                            path,
                            service: service.to_owned(),
                            account: String::new(),
                            archive: PathBuf::new(),
                            state: SourceState::Unreadable,
                            note: Some(note),
                        });
                    } else {
                        tracing::debug!(path = %path.display(), reason = %error, "not a memex source");
                    }
                    continue;
                }
            },
        };
        let archive = crate::scoped_archive_path(&memex_dir, &service, &account)?;
        let state = if force {
            SourceState::Forced
        } else {
            source_state(&archive, &path, manifests.get(&archive))
        };
        out.push(KnownSource {
            path,
            service,
            account,
            archive,
            state,
            note: None,
        });
    }
    mark_duplicates(&mut out);
    out.sort_by(|left, right| {
        (&left.service, &left.account, &left.path).cmp(&(
            &right.service,
            &right.account,
            &right.path,
        ))
    });
    Ok(out)
}

/// Direct children of `home/.grok/sessions` that contain `chat_history.jsonl`.
fn grok_oss_session_dirs(home: &Path) -> Vec<PathBuf> {
    let root = home.join(".grok").join("sessions");
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            crate::logging::log_io_on_walk(&root, &err);
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                crate::logging::log_io_on_walk(&root, &err);
                continue;
            }
        };
        let path = entry.path();
        if is_vault_walk_skip(&path) {
            continue;
        }
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(err) => {
                crate::logging::log_io_on_walk(&path, &err);
                continue;
            }
        };
        if file_type.is_symlink() || !file_type.is_dir() {
            continue;
        }
        if path.join("chat_history.jsonl").is_file() {
            out.push(path);
        }
    }
    out
}

/// Service folder a failed path was meant for, so it can be reported.
/// Why a source cannot be read. A Telegram result.json that stops right
/// after the chat header (Telegram Desktop was closed or the export was
/// cancelled) gets a plain explanation instead of a bare parse error.
fn unreadable_note(path: &Path, error: &Error) -> String {
    const HEADER_ONLY_LIMIT: u64 = 4096;
    let is_result_json = path.file_name().and_then(|name| name.to_str()) == Some("result.json");
    let size = fs::metadata(path)
        .map(|meta| meta.len())
        .unwrap_or(u64::MAX);
    if !is_result_json || size > HEADER_ONLY_LIMIT {
        return error.to_string();
    }
    let text = fs::read_to_string(path).unwrap_or_default();
    if !text.trim_end().ends_with('[') {
        return error.to_string();
    }
    let field = |key: &str| -> Option<String> {
        let start = text.find(&format!("\"{key}\":"))? + key.len() + 3;
        let rest = text[start..].trim_start();
        let value: String = rest
            .trim_start_matches('"')
            .chars()
            .take_while(|ch| !matches!(ch, '"' | ',' | '\n'))
            .collect();
        Some(value.trim().to_owned())
    };
    let chat = match (field("name"), field("id")) {
        (Some(name), Some(id)) => format!(" for chat \"{name}\" (id {id})"),
        (Some(name), None) => format!(" for chat \"{name}\""),
        _ => String::new(),
    };
    format!(
        "interrupted Telegram export: result.json is only {size} bytes, the chat header{chat} with no messages. \
         No other copy can be recovered from this folder; export the chat again from Telegram Desktop, \
         then delete this folder"
    )
}

fn looks_like_service(path: &Path) -> Option<&'static str> {
    let name = path.file_name()?.to_str()?;
    if name == "result.json" {
        return Some(crate::TELEGRAM_SERVICE);
    }
    if name == "main.jsonl" {
        return Some(crate::SIGNAL_SERVICE);
    }
    None
}

/// Pending zips that repeat another source of the same archive: a zip whose
/// unpacked folder (same stem, same parent) is also a source, an unpacked
/// folder whose zip is a source, or a zip byte-identical to another zip.
fn mark_duplicates(sources: &mut [KnownSource]) {
    let snapshot: Vec<(PathBuf, PathBuf, SourceState)> = sources
        .iter()
        .map(|source| (source.archive.clone(), source.path.clone(), source.state))
        .collect();
    for source in sources.iter_mut() {
        if !source.state.needs_ingest() || source.state == SourceState::Forced {
            continue;
        }
        for (archive, other, other_state) in &snapshot {
            if *archive != source.archive || *other == source.path {
                continue;
            }
            if let Some(reason) = duplicate_reason(&source.path, other, *other_state) {
                source.state = SourceState::Duplicate;
                source.note = Some(reason);
                break;
            }
        }
    }
}

fn duplicate_reason(path: &Path, other: &Path, other_state: SourceState) -> Option<String> {
    let is_zip = |p: &Path| {
        p.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
    };
    if is_zip(path) {
        let unpacked = path.with_extension("");
        if other.starts_with(&unpacked) {
            return Some(format!("zip of {}", other.display()));
        }
        // Only compare bytes against a copy that is already in (or going
        // into) the archive, so one of two identical zips still gets ingested.
        if is_zip(other)
            && other_state == SourceState::Unchanged
            && let (Ok(left), Ok(right)) = (fs::metadata(path), fs::metadata(other))
            && left.len() == right.len()
            && let (Ok(left), Ok(right)) =
                (crate::hash::hash_path(path), crate::hash::hash_path(other))
            && left == right
        {
            return Some(format!("same bytes as {}", other.display()));
        }
    } else if is_zip(other)
        && path.starts_with(other.with_extension(""))
        && other_state == SourceState::Unchanged
    {
        return Some(format!("unpacked copy of {}", other.display()));
    }
    None
}

/// `social/x/synthuser.majestic` is (`social/x`, `synthuser`).
fn scope_of_archive(relative: &Path) -> Option<(String, String)> {
    let account = relative.file_stem()?.to_str()?.to_owned();
    let service = relative.parent()?.to_str()?.to_owned();
    if service.is_empty() {
        return None;
    }
    Some((service, account))
}

fn source_state(archive: &Path, source: &Path, manifest: Option<&Vec<String>>) -> SourceState {
    let Ok(meta) = fs::metadata(archive) else {
        return SourceState::NewArchive;
    };
    let text = source.display().to_string();
    let listed = manifest.is_some_and(|paths| paths.contains(&text));
    if !listed {
        return SourceState::NotIngested;
    }
    let Ok(archive_time) = meta.modified() else {
        return SourceState::Changed;
    };
    match newest_mtime(source) {
        Some(newest) if newest > archive_time => SourceState::Changed,
        _ => SourceState::Unchanged,
    }
}

/// Newest modification time of a file, or of any file under a folder.
fn newest_mtime(path: &Path) -> Option<SystemTime> {
    let meta = fs::symlink_metadata(path).ok()?;
    let mut newest = meta.modified().ok()?;
    if !meta.is_dir() {
        return Some(newest);
    }
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            let name = entry.file_name();
            if name == ".git" || name == "node_modules" {
                continue;
            }
            if let Ok(modified) = entry.metadata().and_then(|meta| meta.modified())
                && modified > newest
            {
                newest = modified;
            }
            if file_type.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    Some(newest)
}

/// Discover known sources, print the plan, then ingest what changed.
///
/// One archive failing does not stop the others. Failures are returned in the
/// summary and printed. `dry_run` prints the plan and writes nothing.
pub fn run_update(
    home: &Path,
    config: &Config,
    options: &UpdateOptions,
    mut out: impl Write,
) -> Result<UpdateSummary, Error> {
    let memex_dir = crate::config::expand_tilde(&config.memex_dir, home);
    let mut sources = discover_known_sources(home, config, options.force)?;
    if !options.sources.is_empty() {
        let folders = options
            .sources
            .iter()
            .map(|name| source_folder(name))
            .collect::<Result<Vec<_>, _>>()?;
        sources.retain(|source| {
            folders
                .iter()
                .any(|folder| archive_in_folder(Path::new(&source.service), folder))
        });
    }
    let mut groups: BTreeMap<PathBuf, Vec<&KnownSource>> = BTreeMap::new();
    let mut unreadable = Vec::new();
    for source in &sources {
        if source.state == SourceState::Unreadable {
            unreadable.push(source);
            continue;
        }
        groups
            .entry(source.archive.clone())
            .or_default()
            .push(source);
    }
    let pending: usize = sources.iter().filter(|s| s.state.needs_ingest()).count();
    writeln!(
        out,
        "{} sources -> {} archives ({pending} to ingest, {} skipped){}",
        sources.len(),
        groups.len(),
        sources.len() - pending,
        if options.dry_run { " [dry run]" } else { "" }
    )?;
    for (archive, members) in &groups {
        let label = archive.strip_prefix(&memex_dir).unwrap_or(archive);
        writeln!(out, "{}", label.display())?;
        for source in members {
            let verb = if source.state.needs_ingest() {
                "ingest"
            } else {
                "skip  "
            };
            writeln!(
                out,
                "  {verb}  {:<17} {}",
                source.state.label(),
                tilde(home, &source.path)
            )?;
            if let Some(note) = &source.note {
                writeln!(out, "          ({note})")?;
            }
        }
    }
    if !unreadable.is_empty() {
        writeln!(out, "not ingestable (fix or remove these files):")?;
        for source in &unreadable {
            writeln!(
                out,
                "  skip    unreadable        {}",
                tilde(home, &source.path)
            )?;
            if let Some(note) = &source.note {
                writeln!(out, "          ({note})")?;
            }
        }
    }
    let mut summary = UpdateSummary::default();
    if options.dry_run {
        summary.sources = sources;
        return Ok(summary);
    }
    for (archive, members) in &groups {
        let paths: Vec<PathBuf> = members
            .iter()
            .filter(|source| source.state.needs_ingest())
            .map(|source| source.path.clone())
            .collect();
        if paths.is_empty() {
            continue;
        }
        let label = archive.strip_prefix(&memex_dir).unwrap_or(archive);
        if let Some(backup_dir) = &options.backup_dir
            && archive.is_file()
            && let Err(error) = backup_archive(archive, label, backup_dir)
        {
            writeln!(out, "FAILED backup of {}: {error}", label.display())?;
            summary
                .failures
                .push((archive.clone(), format!("backup failed: {error}")));
            continue;
        }
        let started = Instant::now();
        match ingest::ingest_with_config(archive, &paths, Some(home), config) {
            Ok(report) => {
                writeln!(
                    out,
                    "wrote {} ({} export dumps, {} conversations, {}) in {:.1}s",
                    label.display(),
                    report.exports,
                    report.conversations,
                    human_size(fs::metadata(archive).map(|meta| meta.len()).unwrap_or(0)),
                    started.elapsed().as_secs_f64()
                )?;
                summary.reports.push(report);
            }
            Err(error) => {
                writeln!(out, "FAILED {}: {error}", label.display())?;
                summary.failures.push((archive.clone(), error.to_string()));
            }
        }
    }
    if summary.reports.is_empty() && summary.failures.is_empty() {
        writeln!(out, "nothing to ingest; every archive is up to date")?;
    }
    summary.sources = sources;
    Ok(summary)
}

fn backup_archive(archive: &Path, label: &Path, backup_dir: &Path) -> Result<(), Error> {
    let dest = backup_dir.join(label);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    if let (Ok(src), Ok(old)) = (fs::metadata(archive), fs::metadata(&dest))
        && src.len() == old.len()
        && src.modified().ok() == old.modified().ok()
    {
        return Ok(());
    }
    fs::copy(archive, &dest)?;
    if let Ok(modified) = fs::metadata(archive).and_then(|meta| meta.modified())
        && let Ok(file) = fs::File::options().write(true).open(&dest)
    {
        let _ = file.set_modified(modified);
    }
    Ok(())
}

/// `~/Downloads/x` for paths under `home`.
pub fn tilde(home: &Path, path: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// `1.5 GB`, `12.0 MB`, `900 B`. Decimal units.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_aliases_map_to_folders() {
        assert_eq!(source_folder("x").unwrap(), "social/x");
        assert_eq!(source_folder("Signal").unwrap(), "social/signal");
        assert_eq!(source_folder("telegram").unwrap(), "social/telegram");
        assert_eq!(source_folder("obsidian").unwrap(), "notes/obsidian");
        assert_eq!(source_folder("reports").unwrap(), "agents/reports");
        assert_eq!(source_folder("grok-oss").unwrap(), "agents/grok-oss");
        assert_eq!(source_folder("social/x/").unwrap(), "social/x");
        assert!(source_folder("nope").is_err());
        assert!(source_folder("../etc").is_err());
    }

    #[test]
    fn folder_match_is_by_component() {
        assert!(archive_in_folder(
            Path::new("agents/grok/a.majestic"),
            "agents/grok"
        ));
        assert!(!archive_in_folder(
            Path::new("agents/grok-oss/a.majestic"),
            "agents/grok"
        ));
        assert!(archive_in_folder(
            Path::new("agents/grok-oss/a.majestic"),
            "agents"
        ));
    }

    #[test]
    fn one_archive_can_be_named_after_its_source() {
        assert_eq!(
            source_folder("obsidian/AlphaNotes").unwrap(),
            "notes/obsidian/alphanotes"
        );
        assert_eq!(source_folder("x/synthuser").unwrap(), "social/x/synthuser");
        assert!(archive_in_folder(
            Path::new("notes/obsidian/AlphaNotes.majestic"),
            "notes/obsidian/alphanotes"
        ));
        assert!(!archive_in_folder(
            Path::new("notes/obsidian/BetaNotes.majestic"),
            "notes/obsidian/alphanotes"
        ));
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human_size(900), "900 B");
        assert_eq!(human_size(1_523_968_736), "1.5 GB");
        assert_eq!(human_size(12_000_000), "12.0 MB");
    }

    #[test]
    fn scope_of_nested_archive() {
        assert_eq!(
            scope_of_archive(Path::new("notes/obsidian/Obsidian Vault.majestic")),
            Some(("notes/obsidian".to_owned(), "Obsidian Vault".to_owned()))
        );
        assert_eq!(scope_of_archive(Path::new("top.majestic")), None);
    }
}
