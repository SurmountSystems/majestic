use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use majestic::Error;
use majestic::acp;
use majestic::archive::write_stats;
use majestic::bench_zstd::{self, BenchZstdOptions};
use majestic::config::{CliOverlay, Config};
use majestic::home_dir;
use majestic::ingest::{IngestReport, ingest_from_flags_with_config};
use majestic::mcp;
#[cfg(test)]
use majestic::resolve_ingest_archive;
use majestic::rpc::RpcContext;
use majestic::scoped_archive_path;
use majestic::serve::{self, DEFAULT_BIND};
use majestic::update::{self, UpdateOptions};
use majestic::zstd_file;
use majestic::{Archive, SearchSnippetGroup, WireFormat, encode_rpc, group_snippet_occurrences};
use majestic::{SearchExec, SearchFlags, SearchFormat};
use majestic::{list_memex_archives, search_paths_exec};

/// Printed on `memex --help`.
const AFTER_HELP: &str = "\
Everyday use

  memex search hyperdrive                 every archive, ignores case
  memex search -s signal,telegram alice   only some sources
  memex search --newest 'bitcoin AND fees'
  memex update --dry-run                what a refresh would ingest, and why
  memex update                          ingest new and changed sources
  memex stats                           one line per archive

  Data lives in ~/memex/<service>/<account>.majestic. Source names for -s:
  x, signal, telegram, meta, grok, grok-oss, chatgpt, reports, obsidian,
  markdown, notes, social, agents, eridu, or a folder such as social/x.

Configuration

  Optional settings live at ~/.config/majestic/memex.toml
  ($XDG_CONFIG_HOME/majestic/memex.toml). That is not ~/.config/memex/ and
  not ~/majestic/memex.toml. A missing file uses crate defaults. MEMEX_CONFIG
  selects another TOML path (a leading ~ expands to $HOME). There is no
  --config flag; set MEMEX_CONFIG. Layers are crate defaults, then that file
  (figment), then MEMEX_* environment variables, then flags you passed. CLI
  flags override the file. --memex-dir overrides memex_dir.

  Home scan skips system trash by default (XDG Trash, directory name .Trash,
  and names that start with .Trash-). Extra skips belong in [scan]
  skip_directories. Crate defaults do not skip ~/.agents/trash. Skip lists
  have no CLI flags. See docs/memex.toml.example.

Logs

  The terminal shows error and info by default. It does not show warn, debug,
  or trace. Full logs go to the systemd journal:

    journalctl --user SYSLOG_IDENTIFIER=memex
    journalctl --user -t memex

  Override the terminal with MEMEX_LOG or RUST_LOG. If those are unset,
  [log] filter in memex.toml applies (default info means error and info).
  If journald is missing, the terminal still works.

JSON and TOON

  MCP, ACP, and HTTP POST /mcp accept JSON (default, for humans) and TOON
  (Token-Oriented Object Notation, for language-model tools). Spec:
  https://github.com/toon-format/spec (accessed: 2026-08-27). Media type
  text/toon. HTTP: Content-Type on the request; Accept or format=toon on
  the response. CLI: --toon on mcp, acp, and serve. Stdio default is one
  JSON object per line. --toon uses one TOON document then a blank line.
";

/// Printed on `memex search -h` and `memex search --help`.
const SEARCH_PATTERNS_HELP: &str = "\
Examples

  memex search hyperdrive                    every archive, any letter case
  memex search 'HyperDrive kit'             both words in one message
  memex search -s signal hyperdrive          only Signal (-s x,telegram,...)
  memex search --case-sensitive HyperDrive   exact letter case
  memex search -n 0 --newest widget         every result, newest first
  memex search --format json widget         machine-readable hits

Each result prints the source archive, the message date (local time), the
chat or note title, the sender when known, and a snippet. Identical bodies
in several places print once with a count of the other places.

Search patterns

  Want               Pattern
  OR                 lizard OR catfooding  or  lizard|catfooding
  AND, any order     lizard AND the  (implicit AND of bare words)
  Phrase             \"hello world\"  or  -F 'hello world'
  Letter case        ignored by default; -c / --case-sensitive for exact
  Whole word         -w
  Regex              /<regex>/   flags: i, g, m, s, x

A pattern that is not slash-wrapped is a human query. A single-quoted shell
string is just that query. Bare words join with implicit AND (lookaheads, any
order). AND requires both words in the same packed span (one title or one
message). It does not mean both words appear anywhere in the archive. AND and
OR are case-insensitive keywords. `|` is OR. Double quotes mark a contiguous
phrase; metacharacters in bare words and phrases are escaped. Slash-wrapped
`/pattern/flags` is PCRE2. `i` is case insensitive.
`g` means all matches (search already unique-hits by message). `m` multiline,
`s` dotall, `x` extended. Other flag letters are an error. `-F` keeps the
pattern as a literal, including slashes. `-i` / `-w` still apply when they
do not conflict.

Stdout is the report (`--format human` default, or `json`, or `toon`).
Per-archive progress is tracing DEBUG on stderr (MEMEX_LOG=debug). Search uses mmap text, grep-searcher, and
grep-pcre2 only. There is no PCRE1 and no rust-regex fallback. Hits are
unique (conversation id, field, entire packed span text). After uniqueness,
identical packed bodies print once, then occurrence rows list archive path,
conversation id, and field. Default print cap is 25 results
(`-n` / `--limit` / `-m` / `--max-count`; `0` means no cap).
";

/// Error text for a bare `memex ingest`.
const BARE_INGEST_HELP: &str = "memex ingest needs one or more paths. To refresh every known source (X, Signal, Telegram, Meta, Grok, ChatGPT, Obsidian vaults, agent reports, grok-oss sessions) run `memex update` (see what it would do with `memex update --dry-run`). The old whole-$HOME scan is `memex ingest --scan-home`.";

#[derive(Parser)]
#[command(name = "memex", version, about, after_help = AFTER_HELP)]
struct Cli {
    /// Memex data directory. Default is `$HOME/memex`. File key `memex_dir`.
    /// Overrides `memex_dir` in `~/.config/majestic/memex.toml`. Config path is
    /// `MEMEX_CONFIG` or `$XDG_CONFIG_HOME/majestic/memex.toml` (a missing file
    /// uses crate defaults).
    #[arg(long, global = true, value_name = "DIR")]
    memex_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

/// `--service` is the folder (`agents/grok`). `--account` is the username file stem.
#[derive(Args, Debug, Clone)]
struct Scope {
    /// Folder under `$HOME/memex` (`agents/grok`). On ingest, omitted means infer from the input.
    #[arg(long, value_name = "folder")]
    service: Option<String>,
    /// Username file stem. On ingest, omitted means infer (`xUsername`, `$USER`, or directory name).
    #[arg(long, value_name = "name")]
    account: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Ingest explicit paths: Grok dumps, ChatGPT conversations zips/dirs, Facebook DYI zips, X account archives, Telegram exports (result.json or HTML), Signal exports, session JSONL, markdown, story-card JSON arrays, character TOML, Obsidian, reports, or session_docs sqlite.
    Ingest {
        /// Output path. Wins over `--service`, `--account`, and shape inference. Error with a home scan.
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[command(flatten)]
        scope: Scope,
        /// Walk all of `$HOME` for export shapes (the old bare `memex ingest`). Prefer `memex update`, which lists explicit paths first.
        #[arg(long, conflicts_with = "inputs")]
        scan_home: bool,
        /// Export dirs, zips, backend JSON, ChatGPT conversations, Facebook DYI, X account archives, Telegram exports (result.json or HTML), Signal export folders or main.jsonl, JSONL, markdown, story-card JSON arrays, character TOML, Obsidian vaults, reports, or session_docs sqlite. Required unless --scan-home. --scan-home scans `$HOME` for known export shapes (max `scan.home_scan_max_depth` directory levels, default 8). Home scan skips system trash unless `scan.skip_system_trash` is false. Extra skips are `scan.skip_directories` in memex.toml (no skip flags). Story-card JSON and character TOML need `--service` and `--account` (or `-o`).
        inputs: Vec<PathBuf>,
    },
    /// Search every archive under `~/memex` (or only `-s` sources). Ignores letter case unless
    /// `--case-sensitive`. Human query unless `/regex/flags`.
    #[command(after_help = SEARCH_PATTERNS_HELP, after_long_help = SEARCH_PATTERNS_HELP)]
    Search {
        /// Case insensitive (Unicode). This is the default; the flag is kept for scripts. File key `search.ignore_case`.
        #[arg(short = 'i', long)]
        ignore_case: bool,
        /// Match letter case exactly. Overrides `search.ignore_case` in the file.
        #[arg(short = 'c', long, conflicts_with = "ignore_case")]
        case_sensitive: bool,
        /// Only these sources: x, signal, telegram, meta, grok, grok-oss, chatgpt, reports, obsidian, markdown, notes, social, agents, eridu, or a folder such as social/x. Repeat or comma-separate.
        #[arg(
            short = 's',
            long = "source",
            value_name = "NAME",
            value_delimiter = ','
        )]
        sources: Vec<String>,
        /// Newest results first. Default order is by source archive.
        #[arg(long)]
        newest: bool,
        /// Phrase or literal string.
        #[arg(short = 'F', long)]
        fixed_strings: bool,
        /// Whole word.
        #[arg(short = 'w', long)]
        word_regexp: bool,
        /// Results printed. File key `search.max_count`. Default 25. `0` means no cap.
        #[arg(
            short = 'm',
            long,
            visible_short_alias = 'n',
            visible_alias = "limit",
            value_name = "N"
        )]
        max_count: Option<usize>,
        /// Report encoding on stdout. File key `search.format`. Default human. json and toon use the same hit objects as MCP. Status stays on stderr.
        #[arg(long, value_name = "human|json|toon", value_parser = parse_format_arg)]
        format: Option<SearchFormat>,
        /// Human query, or `/regex/flags`. `-F` treats it as a phrase or literal.
        pattern: String,
        #[command(flatten)]
        scope: Scope,
        /// One archive path. Wins over `--service` and `--account`.
        archive: Option<PathBuf>,
    },
    /// Archive stats. No arguments prints one line per archive under `~/memex`.
    Stats {
        /// Only these sources (same names as `memex search --source`).
        #[arg(
            short = 's',
            long = "source",
            value_name = "NAME",
            value_delimiter = ','
        )]
        sources: Vec<String>,
        #[command(flatten)]
        scope: Scope,
        /// `.majestic` archive path. Wins over `--service` and `--account`.
        archive: Option<PathBuf>,
    },
    /// Refresh every known source: paths already in your archives, new exports under ~/Downloads, ~/Documents, and ~/Desktop (X, Meta, ChatGPT, Grok, Telegram, Signal), every Obsidian vault and .agents/reports under ~, and ~/.grok/sessions. Only new or changed sources are ingested.
    #[command(visible_alias = "refresh")]
    Update {
        /// List every source, its archive, and whether it would be ingested. Writes nothing.
        #[arg(short = 'n', long)]
        dry_run: bool,
        /// Ingest every source even when unchanged.
        #[arg(long)]
        force: bool,
        /// Only these sources (same names as `memex search --source`).
        #[arg(
            short = 's',
            long = "source",
            value_name = "NAME",
            value_delimiter = ','
        )]
        sources: Vec<String>,
        /// Copy each archive here (same relative path) before it is rewritten.
        #[arg(long, value_name = "DIR")]
        backup_dir: Option<PathBuf>,
    },
    /// JSON-RPC 2.0 MCP on stdin/stdout. Default is JSON, one object per line. `--toon` is TOON for language-model tools.
    Mcp {
        /// Respond in TOON (`text/toon`). Default is JSON. Agents may send TOON; humans should keep JSON.
        #[arg(long)]
        toon: bool,
    },
    /// ACP-shaped NDJSON JSON-RPC on stdin/stdout. Default is JSON. `--toon` is TOON for language-model tools.
    Acp {
        /// Respond in TOON (`text/toon`). Default is JSON.
        #[arg(long)]
        toon: bool,
    },
    /// JSON-RPC 2.0 MCP over HTTP. Loopback by default. No auth. JSON default; `--toon` or Accept text/toon for TOON.
    Serve {
        /// Listen address. Default 127.0.0.1:8741 (loopback). File key `serve.bind`.
        #[arg(long, default_value_t = DEFAULT_BIND)]
        bind: SocketAddr,
        /// Respond in TOON (`text/toon`). Default is JSON. Request Content-Type text/toon is also accepted.
        #[arg(long)]
        toon: bool,
    },
    /// Compress uncompressed archives with zstd (default level 3, no dictionary).
    /// File key `compress.level`. Writes `FILE.zst` next to each input. Never deletes the input.
    Compress {
        /// Uncompressed `.majestic` files (leftover `.archive` is allowed).
        #[arg(value_name = "FILE", num_args = 1..)]
        files: Vec<PathBuf>,
    },
    /// Decompress a zstd file. Writes `FILE` without `.zst`. Never deletes the `.zst`.
    Decompress {
        /// `FILE.zst` (for example `foo.majestic.zst`).
        file: PathBuf,
    },
    /// Zstd bench of uncompressed archives. Does not delete sources or Downloads.
    BenchZstd {
        /// Directory of uncompressed `*.archive` / `*.majestic`. Default `$HOME/memex`.
        dir: Option<PathBuf>,
        /// JSONL output path. Default `$HOME/memex/bench-zstd/report.jsonl`.
        #[arg(long)]
        jsonl: Option<PathBuf>,
        /// Markdown report path. Default `$HOME/memex/bench-zstd/report.md`.
        #[arg(long)]
        report: Option<PathBuf>,
        /// Time first vs second ingest of discovered home exports into a temp archive.
        #[arg(long)]
        re_ingest: bool,
    },
}

fn main() -> ExitCode {
    let matches = Cli::command().get_matches();
    let cli = match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(err) => err.exit(),
    };
    let mut config = match Config::load() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };
    config.overlay_cli(&cli_overlay_from(&cli, &matches));
    if let Ok(home) = home_dir() {
        config.expand_tildes(&home);
    }
    majestic::logging::init_from_directive(Some(config.log.filter.as_str()));
    apply_rayon_threads(config.jobs.rayon_threads);
    match run(cli, config) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

fn apply_rayon_threads(threads: Option<usize>) {
    let Some(threads) = threads.filter(|threads| *threads > 0) else {
        return;
    };
    let _ = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global();
}

fn is_cli(matches: &clap::ArgMatches, id: &str) -> bool {
    matches.value_source(id) == Some(clap::parser::ValueSource::CommandLine)
}

fn parse_format_arg(value: &str) -> Result<SearchFormat, String> {
    SearchFormat::parse_name(value).map_err(|error| error.to_string())
}

fn fill_scope_overlay(overlay: &mut CliOverlay, scope: &Scope, matches: &clap::ArgMatches) {
    if is_cli(matches, "service") {
        overlay.service = scope.service.clone();
    }
    if is_cli(matches, "account") {
        overlay.account = scope.account.clone();
    }
}

fn cli_overlay_from(cli: &Cli, matches: &clap::ArgMatches) -> CliOverlay {
    let mut overlay = CliOverlay {
        memex_dir: cli.memex_dir.clone(),
        ..CliOverlay::default()
    };
    match &cli.command {
        Command::Ingest {
            output,
            scope,
            inputs,
            ..
        } => {
            if let Some(sub) = matches.subcommand_matches("ingest") {
                fill_scope_overlay(&mut overlay, scope, sub);
                if is_cli(sub, "output") {
                    overlay.ingest_output = output.clone();
                }
                if !inputs.is_empty() {
                    overlay.ingest_inputs = Some(inputs.clone());
                }
            }
        }
        Command::Search {
            ignore_case,
            case_sensitive,
            fixed_strings,
            word_regexp,
            max_count,
            format,
            scope,
            archive,
            ..
        } => {
            if let Some(sub) = matches.subcommand_matches("search") {
                fill_scope_overlay(&mut overlay, scope, sub);
                if is_cli(sub, "ignore_case") {
                    overlay.ignore_case = Some(*ignore_case);
                }
                if is_cli(sub, "case_sensitive") && *case_sensitive {
                    overlay.ignore_case = Some(false);
                }
                if is_cli(sub, "fixed_strings") {
                    overlay.fixed_strings = Some(*fixed_strings);
                }
                if is_cli(sub, "word_regexp") {
                    overlay.word_regexp = Some(*word_regexp);
                }
                if is_cli(sub, "max_count") {
                    overlay.max_count = *max_count;
                }
                if is_cli(sub, "format") {
                    overlay.search_format = *format;
                }
                if is_cli(sub, "archive") {
                    overlay.search_archive = archive.clone();
                }
            }
        }
        Command::Stats { scope, archive, .. } => {
            if let Some(sub) = matches.subcommand_matches("stats") {
                fill_scope_overlay(&mut overlay, scope, sub);
                if is_cli(sub, "archive") {
                    overlay.stats_archive = archive.clone();
                }
            }
        }
        Command::Serve { bind, .. } => {
            if let Some(sub) = matches.subcommand_matches("serve")
                && is_cli(sub, "bind")
            {
                overlay.serve_bind = Some(bind.to_string());
            }
        }
        Command::BenchZstd {
            dir,
            jsonl,
            report,
            re_ingest,
        } => {
            if let Some(sub) = matches.subcommand_matches("bench-zstd") {
                if dir.is_some() {
                    overlay.bench_zstd_dir = dir.clone();
                }
                if is_cli(sub, "jsonl") {
                    overlay.bench_zstd_jsonl = jsonl.clone();
                }
                if is_cli(sub, "report") {
                    overlay.bench_zstd_report = report.clone();
                }
                if is_cli(sub, "re_ingest") {
                    overlay.bench_zstd_re_ingest = Some(*re_ingest);
                }
            }
        }
        Command::Mcp { .. }
        | Command::Update { .. }
        | Command::Acp { .. }
        | Command::Compress { .. }
        | Command::Decompress { .. } => {}
    }
    overlay
}

fn scope_from_config(config: &Config) -> Scope {
    Scope {
        service: config.scope.service.clone(),
        account: config.scope.account.clone(),
    }
}

fn run(cli: Cli, config: Config) -> Result<(), Error> {
    match cli.command {
        Command::Ingest { scan_home, .. } => {
            let home = home_dir()?;
            if config.ingest.inputs.is_empty() && !scan_home {
                return Err(Error::InvalidParams(BARE_INGEST_HELP.into()));
            }
            let reports = ingest_from_flags_with_config(
                &home,
                config.ingest.output.as_deref(),
                config.scope.service.as_deref(),
                config.scope.account.as_deref(),
                &config.ingest.inputs,
                &config,
            )?;
            if reports.is_empty() {
                println!("no known export shapes under {}", home.display());
            } else {
                for report in reports {
                    println!("{}", ingest_report_line(&report));
                }
            }
            Ok(())
        }
        Command::Search {
            pattern,
            sources,
            newest,
            ..
        } => {
            let exec = SearchExec {
                flags: SearchFlags {
                    ignore_case: config.search.ignore_case,
                    fixed_strings: config.search.fixed_strings,
                    word_regexp: config.search.word_regexp,
                },
                max_count: config.search.max_count,
                format: config.search.format,
            };
            let started = Instant::now();
            let paths = resolve_search_paths(
                config.search.archive.clone(),
                scope_from_config(&config),
                &config.memex_dir,
                &sources,
            )?;
            let archives = paths.len();
            let groups = search_paths_exec(&config.memex_dir, paths, &pattern, exec)?;
            let mut duplicate_omitted = 0usize;
            let mut labeled = Vec::new();
            for group in groups {
                duplicate_omitted += group.duplicate_omitted;
                let label = match exec.format {
                    SearchFormat::Human => archive_label(&config.memex_dir, &group.path),
                    SearchFormat::Json | SearchFormat::Toon => group.path.clone(),
                };
                for hit in group.hits {
                    labeled.push((label.clone(), hit));
                }
            }
            let mut snippet_groups = group_snippet_occurrences(
                labeled
                    .iter()
                    .map(|(path, hit)| (Some(path.as_path()), hit)),
            );
            if newest {
                snippet_groups.sort_by(|left, right| first_date(right).cmp(&first_date(left)));
            }
            let mut out = io::stdout().lock();
            match exec.format {
                SearchFormat::Human => write_human_search(
                    &mut out,
                    &snippet_groups,
                    &HumanSearch {
                        pattern: &pattern,
                        max_count: exec.max_count,
                        archives,
                        seconds: started.elapsed().as_secs_f64(),
                        case_sensitive: !exec.flags.ignore_case,
                    },
                )?,
                SearchFormat::Json | SearchFormat::Toon => {
                    let wire = if exec.format == SearchFormat::Json {
                        WireFormat::Json
                    } else {
                        WireFormat::Toon
                    };
                    let cap = cap_for(exec.max_count, snippet_groups.len());
                    let value = serde_json::json!({ "hits": &snippet_groups[..cap] });
                    let encoded = encode_rpc(&value, wire).map_err(Error::InvalidParams)?;
                    writeln!(out, "{encoded}")?;
                }
            }
            let _ = out.flush();
            tracing::debug!(duplicate_omitted, "search finished");
            Ok(())
        }
        Command::Stats { sources, .. } => {
            let scope = scope_from_config(&config);
            let single = config.stats.archive.is_some()
                || (scope.service.is_some() && scope.account.is_some());
            if !single {
                let paths = resolve_search_paths(None, scope, &config.memex_dir, &sources)?;
                write_stats_table(&config.memex_dir, &paths, io::stdout().lock())?;
                return Ok(());
            }
            let path = archive_from_flags(
                config.stats.archive.clone(),
                scope_from_config(&config),
                &config.memex_dir,
            )?;
            if !path.is_file() {
                return Err(Error::InvalidParams(format!(
                    "archive not found: {} (list archives with `memex stats`)",
                    path.display()
                )));
            }
            write_stats(&path, io::stdout().lock())?;
            let _ = io::stdout().flush();
            Ok(())
        }
        Command::Update {
            dry_run,
            force,
            sources,
            backup_dir,
        } => {
            let home = home_dir()?;
            let options = UpdateOptions {
                dry_run,
                force,
                sources,
                backup_dir,
            };
            let summary = update::run_update(&home, &config, &options, io::stdout().lock())?;
            if summary.failures.is_empty() {
                Ok(())
            } else {
                Err(Error::InvalidParams(format!(
                    "{} archive(s) failed to update; see the FAILED lines above",
                    summary.failures.len()
                )))
            }
        }
        Command::Mcp { toon } => mcp::serve_stdio(
            &RpcContext::from_home_and_config(home_dir()?, config).with_prefer_toon(toon),
        ),
        Command::Acp { toon } => acp::serve_stdio(
            &RpcContext::from_home_and_config(home_dir()?, config).with_prefer_toon(toon),
        ),
        Command::Serve { toon, .. } => {
            let bind = config.serve.bind.parse().map_err(|err| {
                Error::InvalidParams(format!("serve.bind is not a listen address: {err}"))
            })?;
            serve::serve(
                RpcContext::from_home_and_config(home_dir()?, config).with_prefer_toon(toon),
                bind,
            )
        }
        Command::Compress { files } => {
            if files.is_empty() {
                return Err(Error::InvalidParams(
                    "pass at least one uncompressed archive path".into(),
                ));
            }
            for file in files {
                let out = zstd_file::compress_to_zst_with_level(&file, config.compress.level)?;
                println!("wrote {}", out.display());
            }
            Ok(())
        }
        Command::Decompress { file } => {
            let out = zstd_file::decompress_zst(&file)?;
            println!("wrote {}", out.display());
            Ok(())
        }
        Command::BenchZstd { .. } => {
            let options = BenchZstdOptions {
                dir: config.bench_zstd.dir.clone(),
                jsonl: config.bench_zstd.jsonl.clone(),
                report: config.bench_zstd.report.clone(),
                re_ingest: config.bench_zstd.re_ingest,
                home: home_dir()?,
            };
            bench_zstd::run_bench_zstd(options)
        }
    }
}

#[cfg(test)]
fn ingest_output_path(
    explicit: Option<PathBuf>,
    scope: Scope,
    inputs: &[PathBuf],
) -> Result<PathBuf, Error> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    resolve_ingest_archive(
        &home_dir()?,
        scope.service.as_deref(),
        scope.account.as_deref(),
        inputs,
    )
}

fn ingest_report_line(report: &IngestReport) -> String {
    let unique = if report
        .output
        .components()
        .any(|part| part.as_os_str() == "telegram")
    {
        "unique chats"
    } else {
        "unique conversations"
    };
    format!(
        "wrote {} ({} export dumps, {} {unique})",
        report.output.display(),
        report.exports,
        report.conversations
    )
}

fn archive_from_flags(
    explicit: Option<PathBuf>,
    scope: Scope,
    memex_dir: &std::path::Path,
) -> Result<PathBuf, Error> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    match (scope.service, scope.account) {
        (Some(service), Some(account)) => scoped_archive_path(memex_dir, &service, &account),
        _ => Err(Error::ArchiveUnspecified),
    }
}

/// One scoped file, every archive under `$HOME/memex`, or a folder or account filter.
#[derive(Debug, PartialEq, Eq)]
enum SearchArchives {
    All,
    One(PathBuf),
    /// `--service` alone (every account in that folder) or `--account` alone
    /// (that file stem in every folder).
    Filter {
        service: Option<String>,
        account: Option<String>,
    },
}

fn search_archives_from_flags(
    explicit: Option<PathBuf>,
    scope: Scope,
    memex_dir: &std::path::Path,
) -> Result<SearchArchives, Error> {
    if let Some(path) = explicit {
        return Ok(SearchArchives::One(path));
    }
    match (scope.service, scope.account) {
        (Some(service), Some(account)) => Ok(SearchArchives::One(scoped_archive_path(
            memex_dir, &service, &account,
        )?)),
        (None, None) => Ok(SearchArchives::All),
        (service, account) => Ok(SearchArchives::Filter { service, account }),
    }
}

/// Archive paths for a search or a stats table, after scope and `--source`.
fn resolve_search_paths(
    explicit: Option<PathBuf>,
    scope: Scope,
    memex_dir: &std::path::Path,
    sources: &[String],
) -> Result<Vec<PathBuf>, Error> {
    let target = search_archives_from_flags(explicit, scope, memex_dir)?;
    if let SearchArchives::One(path) = &target {
        if !path.is_file() {
            return Err(Error::InvalidParams(format!(
                "archive not found: {} (list archives with `memex stats`)",
                path.display()
            )));
        }
        return Ok(vec![path.clone()]);
    }
    let all = list_memex_archives(memex_dir)?;
    if all.is_empty() {
        return Err(Error::InvalidParams(format!(
            "no archives under {}; run `memex update` to ingest your exports",
            memex_dir.display()
        )));
    }
    let mut paths = all.clone();
    if let SearchArchives::Filter { service, account } = &target {
        paths.retain(|path| {
            let relative = path.strip_prefix(memex_dir).unwrap_or(path);
            let service_ok = service.as_ref().is_none_or(|service| {
                update::archive_in_folder(relative, service.trim_matches('/'))
            });
            let account_ok = account.as_ref().is_none_or(|account| {
                path.file_stem().and_then(|stem| stem.to_str()) == Some(account.as_str())
            });
            service_ok && account_ok
        });
    }
    let paths = update::filter_archives_by_source(memex_dir, paths, sources)?;
    if paths.is_empty() {
        let mut folders: Vec<String> = all
            .iter()
            .filter_map(|path| {
                path.strip_prefix(memex_dir)
                    .ok()?
                    .parent()
                    .map(|parent| parent.display().to_string())
            })
            .filter(|folder| !folder.starts_with("eridu/"))
            .collect();
        folders.sort();
        folders.dedup();
        return Err(Error::InvalidParams(format!(
            "no archives match that scope; archive folders are: {}",
            folders.join(", ")
        )));
    }
    Ok(paths)
}

/// `social/signal/synthuser` for `~/memex/social/signal/synthuser.majestic`.
fn archive_label(memex_dir: &std::path::Path, path: &std::path::Path) -> PathBuf {
    let relative = path.strip_prefix(memex_dir).unwrap_or(path);
    relative.with_extension("")
}

fn first_date(group: &SearchSnippetGroup) -> Option<&str> {
    group
        .occurrences
        .first()
        .and_then(|occurrence| occurrence.date.as_deref())
}

fn cap_for(max_count: usize, len: usize) -> usize {
    if max_count == 0 {
        len
    } else {
        max_count.min(len)
    }
}

struct HumanSearch<'a> {
    pattern: &'a str,
    max_count: usize,
    archives: usize,
    seconds: f64,
    case_sensitive: bool,
}

/// One block per result: header (source, date, title, sender), then the
/// snippet on one line, then other places the same body appears.
fn write_human_search(
    out: &mut impl Write,
    groups: &[SearchSnippetGroup],
    info: &HumanSearch<'_>,
) -> Result<(), Error> {
    let cap = cap_for(info.max_count, groups.len());
    for group in &groups[..cap] {
        let Some(first) = group.occurrences.first() else {
            continue;
        };
        writeln!(out, "{}", human_header(first))?;
        writeln!(out, "    {}", one_line(&group.snippet))?;
        let others = group.occurrences.len() - 1;
        if others > 0 {
            let mut places: Vec<String> = group.occurrences[1..]
                .iter()
                .map(occurrence_place)
                .collect();
            places.dedup();
            let shown: Vec<&str> = places.iter().take(2).map(String::as_str).collect();
            let more = places.len().saturating_sub(shown.len());
            let tail = if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            };
            writeln!(
                out,
                "    (same text in {others} other place{}: {}{tail})",
                if others == 1 { "" } else { "s" },
                shown.join("; ")
            )?;
        }
    }
    let total = groups.len();
    let pattern = info.pattern;
    let archives = info.archives;
    let seconds = info.seconds;
    if total == 0 {
        let hint = if info.case_sensitive {
            " Drop --case-sensitive to ignore letter case."
        } else {
            ""
        };
        writeln!(
            out,
            "No matches for \"{pattern}\" in {archives} archives ({seconds:.1}s).{hint}"
        )?;
    } else if cap < total {
        writeln!(
            out,
            "{cap} of {total} results from {archives} archives ({seconds:.1}s). Show all with -n 0, or narrow with -s SOURCE."
        )?;
    } else {
        writeln!(
            out,
            "{total} result{} from {archives} archives ({seconds:.1}s).",
            if total == 1 { "" } else { "s" }
        )?;
    }
    Ok(())
}

fn human_header(occurrence: &majestic::SearchOccurrence) -> String {
    let mut parts = Vec::new();
    let source = occurrence
        .archive
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    parts.push(format!("[{source}]"));
    if let Some(date) = &occurrence.date {
        parts.push(date.clone());
    }
    match &occurrence.title {
        Some(title) => parts.push(truncate(&one_line(title), 70)),
        None => {
            if let Some(id) = &occurrence.conversation_id {
                parts.push(truncate(id, 70));
            }
        }
    }
    if let Some(sender) = &occurrence.sender {
        parts.push(format!("from {}", truncate(sender, 40)));
    }
    if occurrence.field != "message" {
        parts.push(format!("({})", occurrence.field));
    }
    parts.join("  ")
}

fn occurrence_place(occurrence: &majestic::SearchOccurrence) -> String {
    let source = occurrence
        .archive
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    match (&occurrence.title, &occurrence.date) {
        (Some(title), Some(date)) => format!("{source} {date} {}", truncate(&one_line(title), 40)),
        (Some(title), None) => format!("{source} {}", truncate(&one_line(title), 40)),
        (None, Some(date)) => format!("{source} {date}"),
        (None, None) => source,
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let cut: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{cut}…")
}

/// One line per archive. Folders with many small archives (more than 20)
/// print as one summed line.
fn write_stats_table(
    memex_dir: &std::path::Path,
    paths: &[PathBuf],
    mut out: impl Write,
) -> Result<(), Error> {
    struct Row {
        label: String,
        archives: usize,
        conversations: usize,
        exports: usize,
        bytes: u64,
        modified: Option<std::time::SystemTime>,
    }
    let mut by_top: std::collections::BTreeMap<String, Vec<&PathBuf>> =
        std::collections::BTreeMap::new();
    for path in paths {
        let relative = path.strip_prefix(memex_dir).unwrap_or(path);
        let top = relative
            .components()
            .next()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .unwrap_or_default();
        by_top.entry(top).or_default().push(path);
    }
    let mut rows = Vec::new();
    let mut unreadable = 0usize;
    for (top, members) in by_top {
        let aggregate = members.len() > 20;
        let mut sum = Row {
            label: format!("{top}/ ({} archives)", members.len()),
            archives: 0,
            conversations: 0,
            exports: 0,
            bytes: 0,
            modified: None,
        };
        for path in members {
            let meta = std::fs::metadata(path).ok();
            let stats = match Archive::open(path).and_then(|archive| archive.stats()) {
                Ok(stats) => stats,
                Err(error) => {
                    unreadable += 1;
                    tracing::debug!(path = %path.display(), %error, "unreadable archive");
                    continue;
                }
            };
            let row = Row {
                label: archive_label(memex_dir, path).display().to_string(),
                archives: 1,
                conversations: stats.conversations,
                exports: stats.exports,
                bytes: meta.as_ref().map_or(0, |meta| meta.len()),
                modified: meta.and_then(|meta| meta.modified().ok()),
            };
            if aggregate {
                sum.archives += 1;
                sum.conversations += row.conversations;
                sum.exports += row.exports;
                sum.bytes += row.bytes;
                sum.modified = sum.modified.max(row.modified);
            } else {
                rows.push(row);
            }
        }
        if aggregate {
            rows.push(sum);
        }
    }
    let width = rows
        .iter()
        .map(|row| row.label.chars().count())
        .max()
        .unwrap_or(7)
        .max(7);
    writeln!(
        out,
        "{:<width$}  {:>13}  {:>7}  {:>9}  UPDATED",
        "ARCHIVE", "CONVERSATIONS", "EXPORTS", "SIZE"
    )?;
    let mut total_conversations = 0usize;
    let mut total_bytes = 0u64;
    let mut total_archives = 0usize;
    for row in &rows {
        total_conversations += row.conversations;
        total_bytes += row.bytes;
        total_archives += row.archives;
        let updated = row
            .modified
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|elapsed| local_minutes(elapsed.as_secs() as i64))
            .unwrap_or_default();
        writeln!(
            out,
            "{:<width$}  {:>13}  {:>7}  {:>9}  {updated}",
            row.label,
            row.conversations,
            row.exports,
            update::human_size(row.bytes)
        )?;
    }
    writeln!(
        out,
        "{total_archives} archives, {total_conversations} conversations, {} in {}",
        update::human_size(total_bytes),
        memex_dir.display()
    )?;
    if unreadable > 0 {
        writeln!(
            out,
            "{unreadable} archives could not be read (see the journal)"
        )?;
    }
    Ok(())
}

fn local_minutes(unix: i64) -> String {
    majestic::local_time_minutes(unix)
}

#[cfg(test)]
mod tracing_init_tests {
    #[test]
    fn tracing_init_does_not_panic() {
        majestic::logging::init_from_directive(Some("info"));
        majestic::logging::init_from_directive(Some("info"));
    }
}

#[cfg(test)]
mod archive_flags_tests {
    use super::{
        Error, Scope, SearchArchives, archive_from_flags, ingest_output_path,
        search_archives_from_flags,
    };
    use std::path::{Path, PathBuf};

    fn scope(service: Option<&str>, account: Option<&str>) -> Scope {
        Scope {
            service: service.map(str::to_owned),
            account: account.map(str::to_owned),
        }
    }

    fn memex_dir() -> &'static Path {
        Path::new("/tmp/majestic-test-memex-dir")
    }

    #[test]
    fn explicit_archive_path_wins_over_service_and_account() {
        let path = PathBuf::from("/tmp/explicit.majestic");
        let got = archive_from_flags(
            Some(path.clone()),
            scope(Some("agents/grok"), Some("personal")),
            memex_dir(),
        )
        .expect("explicit path wins");
        assert_eq!(got, path);
    }

    #[test]
    fn missing_service_account_and_explicit_path_is_error() {
        let err = archive_from_flags(None, scope(None, None), memex_dir()).unwrap_err();
        assert!(
            matches!(err, Error::ArchiveUnspecified),
            "stats still needs --service and --account, or an explicit archive path"
        );
    }

    #[test]
    fn search_without_service_account_or_path_searches_all_archives() {
        let got = search_archives_from_flags(None, scope(None, None), memex_dir())
            .expect("search default is every archive under memex_dir");
        assert_eq!(got, SearchArchives::All);
    }

    #[test]
    fn search_explicit_archive_path_is_one_file() {
        let path = PathBuf::from("/tmp/explicit.majestic");
        let got = search_archives_from_flags(
            Some(path.clone()),
            scope(Some("agents/grok"), Some("personal")),
            memex_dir(),
        )
        .expect("explicit path wins");
        assert_eq!(got, SearchArchives::One(path));
    }

    #[test]
    fn search_service_without_account_filters_that_folder() {
        let got = search_archives_from_flags(None, scope(Some("agents/grok"), None), memex_dir())
            .expect("service alone is a folder filter");
        assert_eq!(
            got,
            SearchArchives::Filter {
                service: Some("agents/grok".into()),
                account: None
            }
        );
    }

    #[test]
    fn search_account_without_service_filters_that_stem() {
        let got = search_archives_from_flags(None, scope(None, Some("personal")), memex_dir())
            .expect("account alone is a file-stem filter");
        assert_eq!(
            got,
            SearchArchives::Filter {
                service: None,
                account: Some("personal".into())
            }
        );
    }

    #[test]
    fn service_without_account_is_error() {
        let err =
            archive_from_flags(None, scope(Some("agents/grok"), None), memex_dir()).unwrap_err();
        assert!(matches!(err, Error::ArchiveUnspecified));
    }

    #[test]
    fn account_without_service_is_error() {
        let err = archive_from_flags(None, scope(None, Some("personal")), memex_dir()).unwrap_err();
        assert!(matches!(err, Error::ArchiveUnspecified));
    }

    #[test]
    fn ingest_explicit_output_wins_without_scope() {
        let path = PathBuf::from("/tmp/explicit.majestic");
        let got = ingest_output_path(Some(path.clone()), scope(None, None), &[])
            .expect("explicit -o wins without inferring");
        assert_eq!(got, path);
    }

    #[test]
    fn ingest_report_line_names_telegram_unique_chats() {
        let report = super::IngestReport {
            output: PathBuf::from("/tmp/memex/social/telegram/synthuser.majestic"),
            exports: 76,
            conversations: 24,
        };
        let line = super::ingest_report_line(&report);
        assert_eq!(
            line,
            "wrote /tmp/memex/social/telegram/synthuser.majestic (76 export dumps, 24 unique chats)"
        );
    }
}

#[cfg(test)]
mod cli_stdio_tests {
    use super::{Cli, Command, Config, DEFAULT_BIND};
    use clap::{CommandFactory, FromArgMatches, Parser};

    #[test]
    fn cli_mcp_and_acp_are_subcommands() {
        let mcp = Cli::try_parse_from(["memex", "mcp"]).expect("memex mcp");
        assert!(matches!(mcp.command, Command::Mcp { toon: false }));
        let acp = Cli::try_parse_from(["memex", "acp"]).expect("memex acp");
        assert!(matches!(acp.command, Command::Acp { toon: false }));
        let toon = Cli::try_parse_from(["memex", "mcp", "--toon"]).expect("memex mcp --toon");
        assert!(matches!(toon.command, Command::Mcp { toon: true }));
    }

    #[test]
    fn cli_search_fixed_strings_and_word_regexp_flags() {
        let cli = Cli::try_parse_from(["memex", "search", "-F", "-w", "-i", "food"])
            .expect("memex search -F -w -i");
        match cli.command {
            Command::Search {
                ignore_case,
                fixed_strings,
                word_regexp,
                pattern,
                format,
                ..
            } => {
                assert!(ignore_case);
                assert!(fixed_strings);
                assert!(word_regexp);
                assert_eq!(pattern, "food");
                assert_eq!(format, None);
            }
            _ => panic!("expected memex search"),
        }
    }

    #[test]
    fn cli_search_format_json() {
        use super::SearchFormat;
        let cli = Cli::try_parse_from(["memex", "search", "--format", "json", "food"])
            .expect("memex search --format json");
        match cli.command {
            Command::Search {
                format, pattern, ..
            } => {
                assert_eq!(format, Some(SearchFormat::Json));
                assert_eq!(pattern, "food");
            }
            _ => panic!("expected memex search"),
        }
        assert!(
            Cli::try_parse_from(["memex", "search", "--format", "xml", "food"]).is_err(),
            "unknown --format must fail"
        );
    }

    #[test]
    fn cli_search_format_toon() {
        use super::SearchFormat;
        let cli = Cli::try_parse_from(["memex", "search", "--format", "toon", "food"])
            .expect("memex search --format toon");
        match cli.command {
            Command::Search {
                format, pattern, ..
            } => {
                assert_eq!(format, Some(SearchFormat::Toon));
                assert_eq!(pattern, "food");
            }
            _ => panic!("expected memex search"),
        }
    }

    #[test]
    fn cli_ingest_without_inputs_parses_but_does_not_scan_home() {
        let cli = Cli::try_parse_from(["memex", "ingest"]).expect("memex ingest");
        match cli.command {
            Command::Ingest {
                inputs,
                output,
                scope,
                scan_home,
            } => {
                assert!(inputs.is_empty());
                assert!(output.is_none());
                assert!(scope.service.is_none());
                assert!(scope.account.is_none());
                assert!(!scan_home, "home scan needs --scan-home now");
            }
            _ => panic!("expected memex ingest"),
        }
        let cli = Cli::try_parse_from(["memex", "ingest"]).expect("memex ingest");
        let err = super::run(cli, Config::crate_defaults()).expect_err("bare ingest is an error");
        let text = err.to_string();
        assert!(text.contains("memex update"), "got {text}");
        assert!(text.contains("--scan-home"), "got {text}");
    }

    #[test]
    fn cli_ingest_scan_home_flag_conflicts_with_paths() {
        let cli = Cli::try_parse_from(["memex", "ingest", "--scan-home"]).expect("--scan-home");
        assert!(matches!(
            cli.command,
            Command::Ingest {
                scan_home: true,
                ..
            }
        ));
        assert!(Cli::try_parse_from(["memex", "ingest", "--scan-home", "/tmp/x"]).is_err());
    }

    fn overlaid(args: &[&str]) -> Config {
        let matches = Cli::command().get_matches_from(args);
        let cli = Cli::from_arg_matches(&matches).expect("parse");
        let mut config = Config::crate_defaults();
        config.overlay_cli(&super::cli_overlay_from(&cli, &matches));
        config
    }

    #[test]
    fn search_ignores_case_by_default_and_case_sensitive_turns_it_off() {
        assert!(overlaid(&["memex", "search", "x"]).search.ignore_case);
        assert!(
            !overlaid(&["memex", "search", "--case-sensitive", "x"])
                .search
                .ignore_case
        );
        assert!(!overlaid(&["memex", "search", "-c", "x"]).search.ignore_case);
        assert!(overlaid(&["memex", "search", "-i", "x"]).search.ignore_case);
        assert!(Cli::try_parse_from(["memex", "search", "-i", "-c", "x"]).is_err());
    }

    #[test]
    fn search_default_limit_is_25_and_n_limit_m_are_aliases() {
        assert_eq!(overlaid(&["memex", "search", "x"]).search.max_count, 25);
        assert_eq!(
            overlaid(&["memex", "search", "-n", "5", "x"])
                .search
                .max_count,
            5
        );
        assert_eq!(
            overlaid(&["memex", "search", "--limit", "6", "x"])
                .search
                .max_count,
            6
        );
        assert_eq!(
            overlaid(&["memex", "search", "-m", "7", "x"])
                .search
                .max_count,
            7
        );
        assert_eq!(
            overlaid(&["memex", "search", "-n", "0", "x"])
                .search
                .max_count,
            0
        );
    }

    #[test]
    fn search_sources_split_on_commas_and_repeat() {
        let cli = Cli::try_parse_from([
            "memex", "search", "-s", "x,signal", "--source", "telegram", "y",
        ])
        .expect("sources");
        match cli.command {
            Command::Search {
                sources, newest, ..
            } => {
                assert_eq!(sources, vec!["x", "signal", "telegram"]);
                assert!(!newest);
            }
            _ => panic!("expected search"),
        }
    }

    #[test]
    fn update_and_refresh_alias_parse() {
        let cli =
            Cli::try_parse_from(["memex", "update", "--dry-run", "-s", "signal"]).expect("update");
        match cli.command {
            Command::Update {
                dry_run,
                force,
                sources,
                backup_dir,
            } => {
                assert!(dry_run);
                assert!(!force);
                assert_eq!(sources, vec!["signal"]);
                assert!(backup_dir.is_none());
            }
            _ => panic!("expected update"),
        }
        let cli = Cli::try_parse_from(["memex", "refresh", "-n"]).expect("refresh alias");
        assert!(matches!(cli.command, Command::Update { dry_run: true, .. }));
    }

    #[test]
    fn human_header_shows_source_date_title_and_sender() {
        let occurrence = majestic::SearchOccurrence {
            archive: Some(std::path::PathBuf::from("social/signal/synthuser")),
            conversation_id: Some("signal:group:Synth Group".into()),
            field: "message",
            title: Some("Synth Group".into()),
            date: Some("2026-01-02 03:04".into()),
            sender: Some("Synth User".into()),
        };
        assert_eq!(
            super::human_header(&occurrence),
            "[social/signal/synthuser]  2026-01-02 03:04  Synth Group  from Synth User"
        );
        let bare = majestic::SearchOccurrence {
            archive: Some(std::path::PathBuf::from("agents/grok/a")),
            conversation_id: Some("abc".into()),
            field: "title",
            title: None,
            date: None,
            sender: None,
        };
        assert_eq!(super::human_header(&bare), "[agents/grok/a]  abc  (title)");
    }

    #[test]
    fn snippets_print_on_one_line_and_long_titles_truncate() {
        assert_eq!(
            super::one_line(
                "a

 b	c"
            ),
            "a b c"
        );
        assert_eq!(super::truncate("abcdef", 4), "abc…");
        assert_eq!(super::truncate("abc", 4), "abc");
    }

    #[test]
    fn cli_compress_takes_files() {
        let cli = Cli::try_parse_from(["memex", "compress", "foo.majestic"])
            .expect("memex compress FILE");
        match cli.command {
            Command::Compress { files } => {
                assert_eq!(files, vec![std::path::PathBuf::from("foo.majestic")]);
            }
            _ => panic!("expected memex compress"),
        }
    }

    #[test]
    fn cli_decompress_takes_zst() {
        let cli = Cli::try_parse_from(["memex", "decompress", "foo.majestic.zst"])
            .expect("memex decompress FILE.zst");
        match cli.command {
            Command::Decompress { file } => {
                assert_eq!(file, std::path::PathBuf::from("foo.majestic.zst"));
            }
            _ => panic!("expected memex decompress"),
        }
    }

    #[test]
    fn cli_bench_zstd_is_subcommand() {
        let cli = Cli::try_parse_from(["memex", "bench-zstd"]).expect("memex bench-zstd");
        match cli.command {
            Command::BenchZstd { re_ingest, .. } => assert!(!re_ingest),
            _ => panic!("expected memex bench-zstd"),
        }
        let cli = Cli::try_parse_from(["memex", "bench-zstd", "--re-ingest"])
            .expect("memex bench-zstd --re-ingest");
        match cli.command {
            Command::BenchZstd { re_ingest, .. } => assert!(re_ingest),
            _ => panic!("expected memex bench-zstd --re-ingest"),
        }
    }

    #[test]
    fn cli_overrides_config_file() {
        use std::fs;
        use std::path::Path;

        let dir =
            std::env::temp_dir().join(format!("majestic-cli-overlay-main-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let file = dir.join("memex.toml");
        fs::write(
            &file,
            "memex_dir = \"/from-file\"\n[search]\nignore_case = true\n",
        )
        .expect("write toml");
        let mut cfg = Config::load_from_path_with_home(&file, Some(Path::new("/home/fake")))
            .expect("load file");
        assert_eq!(cfg.memex_dir.as_os_str(), "/from-file");
        assert!(cfg.search.ignore_case);
        let matches = Cli::command().get_matches_from([
            "memex",
            "--memex-dir",
            "/from-cli",
            "search",
            "pattern",
        ]);
        let cli = Cli::from_arg_matches(&matches).expect("parse");
        cfg.overlay_cli(&super::cli_overlay_from(&cli, &matches));
        assert_eq!(
            cfg.memex_dir.as_os_str(),
            "/from-cli",
            "CLI --memex-dir must win over the file"
        );
        assert!(
            cfg.search.ignore_case,
            "unpassed -i must keep ignore_case from the file"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_mcp_default_bind_is_loopback() {
        let cli = Cli::try_parse_from(["memex", "serve"]).expect("memex serve");
        match cli.command {
            Command::Serve { bind, toon } => {
                assert_eq!(bind, DEFAULT_BIND);
                assert_eq!(bind.to_string(), "127.0.0.1:8741");
                assert!(bind.ip().is_loopback());
                assert_eq!(bind.port(), 8741);
                assert!(!toon);
            }
            _ => panic!("expected memex serve"),
        }
    }
}
