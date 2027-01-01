use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::layout::StageTrace;
use crate::{CompiledConfig, Diagnostic, FileKind, FormatOutput, Severity};
use clap::Parser;
use ignore::WalkBuilder;
use rayon::iter::{IntoParallelIterator, ParallelIterator};
use similar::{Algorithm, TextDiff};

use crate::{
    cache_retention, config_io, git_changes, persistent_cache, project_context, source_encoding,
};

mod init;
mod output_lock;
use output_lock::lock_output;

#[expect(
    clippy::struct_excessive_bools,
    reason = "Each bool maps to an independent mutually constrained command-line flag."
)]
#[derive(Debug, Parser)]
#[command(
    name = "tift",
    version,
    args_conflicts_with_subcommands = true,
    group(clap::ArgGroup::new("inspect_config")
        .args(["show_config", "check_config"])
        .conflicts_with_all([
            "check", "diff", "print", "output", "backup", "fail_on_change", "trace",
            "trace_detail", "lines", "changed_since", "clear_cache", "pangu_only",
        ])),
    about = "Format LaTeX source files",
    after_help = "Examples:\n  tift main.tex chapters/\n  tift --check .\n  tift --diff \
        main.tex\n  tift - --stdin-filename main.tex < main.tex"
)]
struct Args {
    #[command(subcommand)]
    command: Option<ProjectCommand>,
    /// Files or directories; use '-' for stdin. Defaults to the current directory.
    paths: Vec<PathBuf>,
    /// Read and write selected inputs with this encoding, overriding project settings and magic comments.
    #[arg(long, value_name = "LABEL", value_parser = parse_encoding, help_heading = "Input and output")]
    encoding: Option<String>,
    /// Check formatting without writing files; exit 1 when changes are needed.
    #[arg(long, conflicts_with = "print", help_heading = "Input and output")]
    check: bool,
    /// Show a unified diff without writing files; exit 1 when changes are needed.
    #[arg(long, conflicts_with = "print", help_heading = "Input and output")]
    diff: bool,
    /// Print a single formatted file to stdout without writing it.
    #[arg(
        long,
        short = 'p',
        conflicts_with_all = ["check", "diff"],
        help_heading = "Input and output",
    )]
    print: bool,
    /// Write a single formatted input to this path, preserving the input file.
    #[arg(
        long,
        short = 'o',
        value_name = "PATH",
        conflicts_with_all = ["check", "diff", "print", "backup"],
        help_heading = "Input and output",
    )]
    output: Option<PathBuf>,
    /// Keep N rotating backups when rewriting a file (default N: 1).
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "1",
        value_parser = parse_backup_count,
        value_name = "N",
        conflicts_with_all = ["check", "diff", "print", "output"],
        help_heading = "Input and output",
    )]
    backup: Option<usize>,
    /// Exit 1 when the formatted text differs, including after successful writes.
    #[arg(long, help_heading = "Input and output")]
    fail_on_change: bool,
    /// Print formatting stage changes and timings to stderr.
    #[arg(long, help_heading = "Performance and diagnostics")]
    trace: bool,
    /// Print changed text, source/output lines, structure and rules for each stage.
    #[arg(long, help_heading = "Performance and diagnostics")]
    trace_detail: bool,
    /// Format selected source lines: e.g. 3,7-12,!9. Other lines retain their
    /// bytes.
    #[arg(
        long,
        short = 'n',
        value_name = "RANGES",
        help_heading = "Input and output"
    )]
    lines: Option<crate::LineRanges>,
    /// Format added or modified worktree lines since a Git revision, including new
    /// non-ignored files.
    #[arg(
        long,
        value_name = "REV",
        conflicts_with = "lines",
        help_heading = "Input and output"
    )]
    changed_since: Option<String>,
    /// Print built-in settings as editable TOML (default: full).
    #[arg(
        long,
        exclusive = true,
        value_enum,
        value_name = "MODE",
        num_args = 0..=1,
        default_missing_value = "full",
        help_heading = "Configuration",
    )]
    dump_config: Option<DumpConfig>,
    /// Validate configuration for one input and report inactive settings.
    #[arg(long, help_heading = "Configuration")]
    check_config: bool,
    /// Print effective configuration for one input without reading or formatting
    /// it.
    #[arg(long, help_heading = "Configuration")]
    show_config: bool,
    /// Generate shell completions to stdout.
    #[arg(
        long,
        value_enum,
        value_name = "SHELL",
        exclusive = true,
        help_heading = "Generated help"
    )]
    completion: Option<clap_complete::Shell>,
    /// Generate a roff manual page to stdout.
    #[arg(long, exclusive = true, help_heading = "Generated help")]
    man: bool,
    /// Name used for stdin's file type, configuration and overrides.
    #[arg(long, value_name = "PATH", help_heading = "Input and output")]
    stdin_filename: Option<PathBuf>,
    /// Read this TOML configuration instead of discovering tift.toml.
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with = "no_config",
        help_heading = "Configuration"
    )]
    config: Option<PathBuf>,
    /// Use defaults and command-line options without reading configuration files.
    #[arg(long, help_heading = "Configuration")]
    no_config: bool,
    /// Disable reading and writing persistent formatting cache files.
    #[arg(long, help_heading = "Performance and diagnostics")]
    no_cache: bool,
    /// Clear inactive formatting results and project snapshots and report bytes
    /// freed.
    #[arg(
        long,
        conflicts_with_all = [
            "paths",
            "no_cache",
            "check",
            "diff",
            "print",
            "output",
            "backup",
            "fail_on_change",
            "trace",
            "trace_detail",
            "lines",
            "changed_since",
            "stdin_filename",
            "indent_width",
            "tabs",
            "wrap",
            "rewrap",
            "stable_wrap",
            "no_wrap",
            "wrap_width",
            "modify_line_breaks",
            "replacement_only",
            "threads",
        ],
        help_heading = "Performance and diagnostics",
    )]
    clear_cache: bool,
    #[arg(long, exclusive = true, hide = true)]
    maintain_cache: Option<PathBuf>,
    /// Directory for persistent formatting results.
    #[arg(
        long,
        value_name = "PATH",
        help_heading = "Performance and diagnostics"
    )]
    cache_dir: Option<PathBuf>,
    /// Number of spaces per indentation level.
    #[arg(
        long,
        value_parser = parse_indent_width,
        value_name = "N",
        help_heading = "Layout overrides",
    )]
    indent_width: Option<usize>,
    /// Use tabs for indentation.
    #[arg(long, help_heading = "Layout overrides")]
    tabs: bool,
    /// Wrap prose using the configured column width.
    #[arg(long, conflicts_with_all = ["no_wrap", "rewrap"], help_heading = "Layout overrides")]
    wrap: bool,
    /// Join existing prose lines and wrap paragraphs to the configured width.
    #[arg(long, conflicts_with_all = ["wrap", "no_wrap"], help_heading = "Layout overrides")]
    rewrap: bool,
    /// Carry overflowing prose onto the next line while retaining later line
    /// breaks.
    #[arg(
        long,
        conflicts_with_all = ["wrap", "rewrap", "no_wrap"],
        help_heading = "Layout overrides",
    )]
    stable_wrap: bool,
    /// Preserve prose line breaks.
    #[arg(long, conflicts_with = "rewrap", help_heading = "Layout overrides")]
    no_wrap: bool,
    /// Set the global layout width in display columns.
    #[arg(long, value_parser = parse_positive, value_name = "N", help_heading = "Layout overrides")]
    wrap_width: Option<usize>,
    /// Enable configured structural line-break rules.
    #[arg(long, help_heading = "Layout overrides")]
    modify_line_breaks: bool,
    /// Apply configured replacements without other formatting.
    #[arg(long, help_heading = "Layout overrides")]
    replacement_only: bool,
    /// Apply only Pangu whitespace to a single stdin document.
    #[arg(long, help_heading = "Layout overrides")]
    pangu_only: bool,
    /// Maximum parallel worker count.
    #[arg(
        long,
        short = 'j',
        value_parser = parse_positive,
        value_name = "N",
        help_heading = "Performance and diagnostics",
    )]
    threads: Option<usize>,
    /// Suppress summaries and warnings; errors remain visible.
    #[arg(long, short = 'q', help_heading = "Performance and diagnostics")]
    quiet: bool,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum DumpConfig {
    Minimal,
    Full,
}

#[derive(Debug, clap::Subcommand)]
enum ProjectCommand {
    /// Experimental: discover document roots, update tift.toml and warm project
    /// analysis.
    Init {
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Discover roots without reading or writing persistent caches.
        #[arg(long)]
        no_cache: bool,
    },
}

fn parse_encoding(value: &str) -> Result<String, String> {
    source_encoding::SourceFile::validate_label(value)?;
    Ok(value.to_owned())
}

fn parse_positive(value: &str) -> Result<usize, String> {
    value
        .parse::<usize>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| "expected a positive integer".into())
}

fn parse_indent_width(value: &str) -> Result<usize, String> {
    parse_positive(value).and_then(|n| {
        if n <= 256 {
            Ok(n)
        } else {
            Err("indent width must be between 1 and 256".into())
        }
    })
}

fn parse_backup_count(value: &str) -> Result<usize, String> {
    parse_positive(value).and_then(|count| {
        if count <= 1000 {
            Ok(count)
        } else {
            Err("backup count must be between 1 and 1000".into())
        }
    })
}

impl Args {
    fn overrides(&self) -> Result<toml::Value, String> {
        let integer = |option, value| {
            i64::try_from(value)
                .map(toml::Value::Integer)
                .map_err(|_| format!("{option} exceeds the TOML integer limit"))
        };
        let mut value = toml::Table::new();
        let mut cache = toml::Table::new();
        if self.no_cache {
            cache.insert("enabled".into(), toml::Value::Boolean(false));
        }
        if let Some(directory) = &self.cache_dir {
            cache.insert(
                "directory".into(),
                toml::Value::String(directory.to_string_lossy().into_owned()),
            );
        }
        if !cache.is_empty() {
            value.insert("cache".into(), toml::Value::Table(cache));
        }
        let mut indent = toml::Table::new();
        if let Some(width) = self.indent_width {
            indent.insert("width".into(), integer("--indent-width", width)?);
        }
        if self.tabs {
            indent.insert("style".into(), toml::Value::String("tabs".into()));
        }
        if !indent.is_empty() {
            value.insert("indent".into(), toml::Value::Table(indent));
        }
        let mut wrap = toml::Table::new();
        if self.wrap {
            wrap.insert("mode".into(), toml::Value::String("wrap".into()));
        }
        if self.rewrap {
            wrap.insert("mode".into(), toml::Value::String("rewrap".into()));
        }
        if self.stable_wrap {
            wrap.insert("mode".into(), toml::Value::String("stable".into()));
        }
        if self.no_wrap {
            wrap.insert("mode".into(), toml::Value::String("preserve".into()));
        }
        if !wrap.is_empty() {
            value.insert("wrap".into(), toml::Value::Table(wrap));
        }
        if let Some(width) = self.wrap_width {
            value.insert(
                "layout".into(),
                toml::Value::Table(toml::Table::from_iter([(
                    "columns".into(),
                    integer("--wrap-width", width)?,
                )])),
            );
        }
        if self.modify_line_breaks {
            value.insert(
                "breaks".into(),
                toml::Value::Table(toml::Table::from_iter([(
                    "enabled".into(),
                    toml::Value::Boolean(true),
                )])),
            );
        }
        if self.replacement_only {
            value.insert("replacement-only".into(), toml::Value::Boolean(true));
        }
        if let Some(threads) = self.threads {
            value.insert(
                "files".into(),
                toml::Value::Table(toml::Table::from_iter([(
                    "threads".into(),
                    integer("--threads", threads)?,
                )])),
            );
        }
        Ok(toml::Value::Table(value))
    }
}

struct Job {
    path: PathBuf,
    ranges: Option<crate::LineRanges>,
    input: Arc<source_encoding::SourceFile>,
    kind: FileKind,
    config: Arc<CompiledConfig>,
    config_sources: Vec<PathBuf>,
    matched_overrides: usize,
    deferred_store: Option<persistent_cache::PendingRequest>,
}

struct InputPath {
    path: PathBuf,
    identity: Option<PathBuf>,
    kind: FileKind,
}

impl InputPath {
    fn canonical_identity(&self) -> PathBuf {
        let identity = self
            .identity
            .clone()
            .or_else(|| fs::canonicalize(&self.path).ok());
        config_io::absolute(identity.as_deref().unwrap_or(&self.path), Path::new(""))
    }
}

struct ProjectFile {
    selected: InputPath,
    identity: PathBuf,
    input: Option<Arc<source_encoding::SourceFile>>,
    codec: Option<String>,
    preparation_started: Option<std::time::Instant>,
    effective: config_io::EffectiveConfig,
    slot: Option<persistent_cache::Slot>,
}

impl ProjectFile {
    fn can_stream(&self) -> bool {
        !self
            .slot
            .as_ref()
            .is_some_and(persistent_cache::Slot::may_hit)
    }

    fn read(
        selected: InputPath,
        effective: config_io::EffectiveConfig,
        project: &project_context::ProjectSnapshot,
        preparation_started: Option<std::time::Instant>,
    ) -> Result<(project_context::ProjectDependency, Self), String> {
        let mut effective = effective;
        let identity = selected.canonical_identity();
        let (dependency, input, codec) =
            recover_panic(|| project.select_file(&identity, &effective.config))
                .map_err(|error| format!("{}: {error}", selected.path.display()))??;
        if selected.kind == FileKind::Dtx
            && let Some(config) = effective
                .config
                .with_docinput_driver(&identity, &input.text)
        {
            effective.config = Arc::new(config);
        }
        Ok((
            dependency,
            Self {
                selected,
                identity,
                input: Some(input),
                codec,
                preparation_started,
                effective,
                slot: None,
            },
        ))
    }

    fn load(&mut self, project: &project_context::ProjectSnapshot) -> Result<(), String> {
        if self.input.is_none() {
            self.input = Some(project.read_selected(&self.identity, self.codec.as_deref())?);
        }
        Ok(())
    }
}

struct Work {
    original: Arc<String>,
    formatted: FormatOutput,
    encoded: Option<Vec<u8>>,
    differs: bool,
    trace: Vec<StageTrace>,
    details: Vec<crate::trace::DetailTrace>,
    cache_status: persistent_cache::Status,
}

type PreparedWork = (Job, Work, Option<std::time::Duration>);
type FileWork = (PathBuf, Result<ReportWork, String>);

mod byte_snapshot;
use byte_snapshot::{ByteSnapshot, ResultSpool, SpoolSpan};

enum ReportPayload {
    None,
    Direct(Box<(source_encoding::OriginalBytes, Work)>),
    WriteBack {
        original: SpoolSpan,
        formatted: SpoolSpan,
    },
    Diff(SpoolSpan),
}

struct DeferredResult {
    request: persistent_cache::PendingRequest,
    formatted: SpoolSpan,
    diagnostics: Vec<Diagnostic>,
}

enum ReportDetails {
    Direct(Vec<crate::trace::DetailTrace>),
    Spooled(SpoolSpan),
}

struct ReportWork {
    payload: ReportPayload,
    differs: bool,
    diagnostics: Vec<Diagnostic>,
    trace: Vec<StageTrace>,
    details: ReportDetails,
    preparation: Option<(std::time::Duration, Vec<PathBuf>, usize, &'static str, bool)>,
    cache_status: persistent_cache::Status,
    deferred: Option<DeferredResult>,
}

impl ReportWork {
    fn prepare(
        (mut job, mut work, preparation): PreparedWork,
        args: &Args,
        spool: &ResultSpool,
        multiple: bool,
    ) -> Result<Self, String> {
        let spool_error = |error| format!("{}: result spool: {error}", job.path.display());
        let stage = |bytes: &[u8]| spool.write(bytes).map_err(spool_error);
        let deferred = job.deferred_store.take().and_then(|request| {
            let formatted = stage(work.formatted.text.as_bytes()).ok()?;
            Some(DeferredResult {
                request,
                formatted,
                diagnostics: work.formatted.diagnostics.clone(),
            })
        });
        work.finish(&job, args)?;
        let diagnostics = std::mem::take(&mut work.formatted.diagnostics);
        let trace = std::mem::take(&mut work.trace);
        let details = std::mem::take(&mut work.details);
        let details = if multiple && !details.is_empty() {
            let mut rendered = Vec::new();
            write_detail_trace(&mut rendered, &job.path, &details).map_err(spool_error)?;
            ReportDetails::Spooled(stage(&rendered)?)
        } else {
            ReportDetails::Direct(details)
        };
        let differs = work.differs;
        let cache_status = work.cache_status;
        let payload = if diagnostics
            .iter()
            .any(|item| item.severity == Severity::Error)
        {
            ReportPayload::None
        } else if args.output.is_some()
            || args.print
            || (!multiple && differs && (!args.check || args.diff))
        {
            ReportPayload::Direct(Box::new((job.input.shared_bytes(), work)))
        } else if differs && !args.diff && !args.check {
            ReportPayload::WriteBack {
                original: stage(job.input.original_bytes())?,
                formatted: deferred
                    .as_ref()
                    .filter(|_| job.input.is_utf8())
                    .map(|deferred| deferred.formatted)
                    .map_or_else(|| stage(work.output_bytes()), Ok)?,
            }
        } else if differs && args.diff {
            let diff = diff_text(&job.path, &work.original, &work.formatted.text);
            ReportPayload::Diff(stage(diff.as_bytes())?)
        } else {
            ReportPayload::None
        };
        Ok(Self {
            payload,
            differs,
            diagnostics,
            trace,
            details,
            preparation: preparation.map(|elapsed| {
                (
                    elapsed,
                    job.config_sources,
                    job.matched_overrides,
                    job.input.encoding(),
                    job.input.is_utf8(),
                )
            }),
            cache_status,
            deferred,
        })
    }

    fn save_deferred(
        &mut self,
        spool: &ResultSpool,
        fingerprint: Option<blake3::Hash>,
    ) -> Result<(), String> {
        if let Some(deferred) = self.deferred.take() {
            deferred
                .request
                .finish(fingerprint)
                .store_reader(
                    spool.snapshot(deferred.formatted),
                    deferred.formatted.len,
                    &deferred.diagnostics,
                )
                .map_err(|error| format!("result spool: {error}"))?;
            self.cache_status = persistent_cache::Status::Miss;
        }
        Ok(())
    }
}

enum FileConfig<'a> {
    Graph(Result<&'a project_context::PreparedProject, &'a String>),
    Ready(Arc<CompiledConfig>),
}

fn stream_group(
    project: &project_context::ProjectSnapshot,
    dependency: &project_context::ProjectDependency,
    files: Vec<ProjectFile>,
    spool: &ResultSpool,
    process: &(impl Fn(ProjectFile, FileConfig<'_>) -> Result<FileWork, String> + Sync),
) -> Vec<Result<FileWork, String>> {
    let base = Arc::clone(&files[0].effective.config);
    let mut slots: Vec<_> = files
        .iter()
        .map(|file| (file.selected.path.clone(), None))
        .collect();
    let mut pending = HashMap::new();
    let mut delayed = Vec::new();
    let selected = files.iter().map(|file| file.identity.clone()).collect();
    for (file, (_, slot)) in files.into_iter().zip(&mut slots) {
        if !file.can_stream() {
            delayed.push((file, slot));
            continue;
        }
        pending
            .entry(file.identity.clone())
            .or_insert_with(Vec::new)
            .push((file, slot));
    }
    let built = rayon::scope(|scope| {
        let graph = recover_panic(|| {
            project.build_streaming(dependency, base, selected, &mut |path, config| {
                if let Some(entries) = pending.remove(path) {
                    for (file, slot) in entries {
                        let config = Arc::clone(&config);
                        scope
                            .spawn(move |_| *slot = Some(process(file, FileConfig::Ready(config))));
                    }
                }
            })
        })??;
        pending
            .into_par_iter()
            .flat_map_iter(|(_, entries)| entries)
            .chain(delayed)
            .for_each(|(file, slot)| {
                *slot = Some(process(file, FileConfig::Graph(Ok(&graph))));
            });
        Ok::<_, String>(graph.input_graph())
    });
    slots
        .into_par_iter()
        .map(|(path, result)| {
            let fingerprint = match &built {
                Ok(fingerprint) => *fingerprint,
                Err(error) => return Ok((path, Err(error.clone()))),
            };
            let (_, result) = result.expect("each selected file was processed")?;
            let result = result.and_then(|mut result| {
                recover_panic(|| result.save_deferred(spool, fingerprint))
                    .map_err(|error| format!("{}: {error}", path.display()))??;
                Ok(result)
            });
            Ok((path, result))
        })
        .collect()
}

impl Work {
    fn finish(&mut self, job: &Job, args: &Args) -> Result<(), String> {
        let encoded = job
            .input
            .encode_with_config(&self.formatted.text, &job.config.config)
            .map_err(|error| format!("{}: {error}", job.path.display()))?;
        if !job.input.is_utf8()
            && !args.diff
            && !args.check
            && (self.differs || args.print || args.output.is_some())
        {
            self.encoded = Some(encoded.into_owned());
        }
        map_report_spans(
            &job.input,
            &mut self.formatted.diagnostics,
            &mut self.details,
        );
        Ok(())
    }

    fn output_bytes(&self) -> &[u8] {
        self.encoded
            .as_deref()
            .unwrap_or(self.formatted.text.as_bytes())
    }
}

/// Run the CLI with the process arguments and return its exit code.
///
/// Returns `0` on success, including normal formatting writes and help or version
/// output. Returns `1` when `--check`, `--diff`, or `--fail-on-change` reports
/// a formatting change. Argument, input, configuration, or processing errors
/// return `2`, which takes precedence over changes in other files.
#[must_use]
pub fn run() -> i32 {
    let args = match Args::try_parse() {
        Ok(args) => args,
        Err(error) => {
            let code = error.exit_code();
            let _ = error.print();
            return code;
        }
    };
    match recover_panic(|| execute(&args)).and_then(|result| result) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error}");
            2
        }
    }
}

thread_local! {
    static RECOVERING_PANIC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn recover_panic<T>(run: impl FnOnce() -> T) -> Result<T, String> {
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if !RECOVERING_PANIC
                .try_with(std::cell::Cell::get)
                .unwrap_or(false)
            {
                previous(info);
            }
        }));
    });
    let previous = RECOVERING_PANIC.with(|flag| flag.replace(true));
    let result = crate::format_error::recover(run);
    RECOVERING_PANIC.with(|flag| flag.set(previous));
    result.map_err(|error| error.to_string())
}

pub fn worker_pool(
    configured: Option<usize>,
    limit: usize,
) -> Result<Option<rayon::ThreadPool>, String> {
    if limit <= 1 || configured == Some(1) {
        return Ok(None);
    }
    let threads = configured
        .unwrap_or_else(|| {
            std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
        })
        .min(limit);
    (threads > 1)
        .then(|| rayon::ThreadPoolBuilder::new().num_threads(threads).build())
        .transpose()
        .map_err(|error| format!("cannot create formatting worker pool: {error}"))
}

fn single_input_pool(
    configured: Option<usize>,
    dependency: &project_context::ProjectDependency,
) -> Result<Option<rayon::ThreadPool>, String> {
    match dependency {
        project_context::ProjectDependency::Root(_) => worker_pool(configured, 2),
        _ => Ok(None),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "This function coordinates CLI modes and dispatch with shared error handling."
)]
fn execute(args: &Args) -> Result<i32, String> {
    use clap::CommandFactory;

    if let Some(ProjectCommand::Init { path, no_cache }) = &args.command {
        return init::run(path, *no_cache).map(|()| 0);
    }
    if let Some(root) = &args.maintain_cache {
        cache_retention::scheduled(root).map_err(|error| format!("{}: {error}", root.display()))?;
        return Ok(0);
    }
    if let Some(mode) = args.dump_config {
        let config = match mode {
            DumpConfig::Minimal => config_io::minimal_toml(),
            DumpConfig::Full => crate::Config::default_toml(),
        }
        .map_err(|error| error.to_string())?;
        let stdout = io::stdout();
        let mut output = stdout.lock();
        output
            .write_all(config.as_bytes())
            .map_err(|error| format!("stdout: {error}"))?;
        output.flush().map_err(|error| format!("stdout: {error}"))?;
        return Ok(0);
    }
    if args.completion.is_some() || args.man {
        if !args.paths.is_empty() || args.stdin_filename.is_some() || args.config.is_some() {
            return Err(
                "completion and manual generation do not accept input or configuration paths"
                    .into(),
            );
        }
        let stdout = io::stdout();
        let mut output = stdout.lock();
        if let Some(shell) = args.completion {
            clap_complete::generate(shell, &mut Args::command(), "tift", &mut output);
        } else {
            clap_mangen::Man::new(Args::command())
                .render(&mut output)
                .map_err(|error| format!("stdout: {error}"))?;
        }
        output.flush().map_err(|error| format!("stdout: {error}"))?;
        return Ok(0);
    }
    let stdin_count = args
        .paths
        .iter()
        .filter(|path| path.as_os_str() == "-")
        .count();
    if args.pangu_only
        && (stdin_count != 1
            || args.lines.is_some()
            || args.changed_since.is_some()
            || args.wrap
            || args.rewrap
            || args.stable_wrap
            || args.no_wrap
            || args.wrap_width.is_some()
            || args.modify_line_breaks
            || args.replacement_only
            || args.indent_width.is_some()
            || args.tabs)
    {
        return Err(
            "--pangu-only requires one stdin input and cannot be combined with layout options"
                .into(),
        );
    }
    if stdin_count > 0 && (stdin_count != 1 || args.paths.len() != 1) {
        return Err("stdin '-' must be the only input".into());
    }
    if stdin_count == 0 && args.stdin_filename.is_some() {
        return Err("--stdin-filename requires stdin '-'".into());
    }
    let mut loader =
        config_io::Loader::new(args.config.as_deref(), args.no_config, args.overrides()?)?;
    if args.clear_cache {
        let effective = loader.for_path(Path::new("stdin.tex"))?;
        let directory = effective
            .config
            .config
            .cache
            .directory
            .clone()
            .or_else(persistent_cache::default_directory)
            .ok_or_else(|| "no cache directory; specify --cache-dir".to_owned())?;
        let report = cache_retention::clear(&directory)
            .map_err(|error| format!("{}: {error}", directory.display()))?;
        writeln!(
            io::stdout().lock(),
            "Freed {} bytes; {} active cache file(s) retained.",
            report.bytes,
            report.active
        )
        .map_err(|error| format!("stdout: {error}"))?;
        return Ok(0);
    }
    if args.show_config || args.check_config {
        return inspect_configuration(args, &mut loader);
    }
    if args.backup.is_some() && stdin_count > 0 {
        return Err("--backup requires an input file".into());
    }
    if stdin_count == 1 {
        if args.changed_since.is_some() {
            return Err("--changed-since requires worktree files, use --lines for stdin".into());
        }
        return stdin(args, &mut loader);
    }
    execute_files(args, loader)
}

fn execute_files(args: &Args, mut loader: config_io::Loader) -> Result<i32, String> {
    let target = if let Some(path) = &args.output {
        let [input] = args.paths.as_slice() else {
            return Err("--output requires exactly one input file".into());
        };
        if fs::symlink_metadata(input).is_ok_and(|metadata| !metadata.is_file()) {
            return Err("--output requires a regular input file".into());
        }
        let target = TargetSnapshot::new(path)?;
        let input =
            fs::canonicalize(input).map_err(|error| format!("{}: {error}", input.display()))?;
        if same_path(&input, &target.path) {
            return Err(
                "--output must differ from the input path; omit it to rewrite the input".into(),
            );
        }
        Some(target)
    } else {
        None
    };
    if args.print {
        let [input] = args.paths.as_slice() else {
            return Err("--print requires exactly one file".into());
        };
        let metadata =
            fs::symlink_metadata(input).map_err(|e| format!("{}: {e}", input.display()))?;
        if !metadata.is_file() {
            return Err("--print requires a file, not a directory or symbolic link".into());
        }
    }
    let paths = if args.paths.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        args.paths.clone()
    };
    let preparation_started = (args.trace || args.trace_detail).then(std::time::Instant::now);
    let git_selection = args
        .changed_since
        .as_ref()
        .map(|revision| git_changes::Changes::load(revision, &paths))
        .transpose()?;
    let files = collect_files(&paths)?;
    let mut selected = Vec::with_capacity(files.len());
    let mut preparation_errors = Vec::new();
    for mut input in files {
        if let Some(changes) = &git_selection {
            let identity = match &mut input.identity {
                Some(identity) => identity,
                slot @ None => slot.insert(
                    fs::canonicalize(&input.path)
                        .map_err(|error| format!("{}: {error}", input.path.display()))?,
                ),
            };
            if !changes.contains(identity) && !args.print && args.output.is_none() {
                continue;
            }
        }
        match loader.for_path(&input.path) {
            Ok(effective) if !effective.excluded => selected.push((input, effective)),
            Ok(_) => (),
            Err(error) => preparation_errors.push((input.path, error)),
        }
    }
    drop(loader);
    let threads = args
        .threads
        .or_else(|| selected.first()?.1.config.config.files.threads);
    let pool = worker_pool(threads, selected.len())?;
    if selected.is_empty() && preparation_errors.is_empty() && (args.print || args.output.is_some())
    {
        return Err("the input file is excluded by configuration".into());
    }
    if let Some(started) = preparation_started {
        eprintln!(
            "trace: input-selection: {} file(s), elapsed={:.3} ms",
            selected.len(),
            started.elapsed().as_secs_f64() * 1000.0
        );
    }
    let spool = ResultSpool::default();
    let mut results = format_selected(
        args,
        selected,
        threads,
        pool,
        git_selection.as_ref(),
        &spool,
    )?;
    results.extend(
        preparation_errors
            .into_iter()
            .map(|(path, error)| (path, Err(error))),
    );
    report_files(args, target.as_ref(), results, &spool)
}

fn read_selected(
    selected: InputPath,
    effective: config_io::EffectiveConfig,
    pipeline: &FilePipeline<'_>,
    cache_enabled: bool,
) -> SelectedWork {
    let FilePipeline {
        args,
        project,
        cache,
        multiple,
        ..
    } = *pipeline;
    let path = selected.path.clone();
    let started = (args.trace || args.trace_detail).then(std::time::Instant::now);
    let (dependency, mut file) = match ProjectFile::read(selected, effective, project, started) {
        Ok(file) => file,
        Err(error) => return SelectedWork::Result(Ok((path, Err(error)))),
    };
    if cache_enabled && file.effective.config.config.cache.enabled {
        file.slot = cache.slot(
            &file.selected.path,
            file.selected.kind,
            &file.effective.config,
        );
    }
    if multiple {
        if matches!(dependency, project_context::ProjectDependency::Standalone)
            && !file
                .input
                .as_ref()
                .is_some_and(|input| input.text.contains(r"\begin"))
        {
            let prepared = project.build(
                &dependency,
                Arc::clone(&file.effective.config),
                HashSet::new(),
            );
            return SelectedWork::Result(process_file(
                file,
                FileConfig::Graph(prepared.as_ref()),
                pipeline,
            ));
        }
        file.input = None;
    }
    SelectedWork::Group(dependency, file)
}

fn format_selected(
    args: &Args,
    selected: Vec<(InputPath, config_io::EffectiveConfig)>,
    threads: Option<usize>,
    pool: Option<rayon::ThreadPool>,
    git_selection: Option<&git_changes::Changes>,
    spool: &ResultSpool,
) -> Result<Vec<FileWork>, String> {
    use project_context::ProjectDependency;
    let cache = persistent_cache::PersistentCache::default();
    let explicit = args.encoding.as_ref().map(|label| {
        let paths = selected
            .iter()
            .map(|(input, _)| input.canonical_identity())
            .collect();
        (label.clone(), paths)
    });
    let cache_enabled = !args.trace && !args.trace_detail && explicit.is_none();
    let multiple = selected.len() > 1;
    let project = project_context::ProjectSnapshot::new(
        cache_enabled,
        args.trace || args.trace_detail,
        explicit,
    )
    .with_chapter_context(matches!(args.paths.as_slice(), [path] if path.is_file()))
    .with_chapter_threads(threads)
    .with_source_window(multiple);
    let pipeline = FilePipeline {
        args,
        git_selection,
        project: &project,
        cache: &cache,
        spool,
        multiple,
    };
    let read = |(selected, effective)| read_selected(selected, effective, &pipeline, cache_enabled);
    let files: Vec<_> = match &pool {
        Some(pool) => pool.install(|| selected.into_par_iter().map(read).collect()),
        None => selected.into_iter().map(read).collect(),
    };
    let pool = match files.as_slice() {
        [SelectedWork::Group(project_context::ProjectDependency::Root(root), file)]
            if root == &file.identity
                && file
                    .input
                    .as_ref()
                    .is_some_and(|input| project_context::parallel_prefixes(&input.text)) =>
        {
            worker_pool(threads, 6)?
        }
        [SelectedWork::Group(dependency, _)] => single_input_pool(threads, dependency)?,
        _ => pool,
    };
    // A chapter without an explicit root can inherit a reader only from a
    // unique selected main that actually reached it after the declaration.
    let mut reader_roots = HashMap::new();
    for work in &files {
        if let SelectedWork::Group(ProjectDependency::ReaderRoot(root), file) = work
            && let Ok(members) = project.reader_members(root, &file.effective.config)
        {
            for path in members {
                reader_roots
                    .entry(path)
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some((root.clone(), Arc::clone(&file.effective.config))));
            }
        }
    }
    let mut groups = HashMap::new();
    let mut results = Vec::new();
    for file in files {
        match file {
            SelectedWork::Group(mut dependency, file) => {
                if let Some(Some((root, config))) = reader_roots.get(&file.identity)
                    && Arc::ptr_eq(config, &file.effective.config)
                    && (matches!(
                        dependency,
                        ProjectDependency::Standalone | ProjectDependency::Siblings(_)
                    ) || matches!(&dependency, ProjectDependency::Root(path) if path == &file.identity))
                {
                    dependency = ProjectDependency::ReaderRoot(root.clone());
                }
                let base = project.group_key(&dependency, &file.effective.config);
                groups
                    .entry((dependency, base))
                    .or_insert_with(Vec::new)
                    .push(file);
            }
            SelectedWork::Result(outcome) => results.push(outcome?),
        }
    }
    results.extend(format_groups(groups, pool, &pipeline)?);
    project.report();
    drop(project);
    persistent_cache::PersistentCache::maintain();
    Ok(results)
}

enum SelectedWork {
    Group(project_context::ProjectDependency, ProjectFile),
    Result(Result<FileWork, String>),
}

struct FilePipeline<'a> {
    args: &'a Args,
    git_selection: Option<&'a git_changes::Changes>,
    project: &'a project_context::ProjectSnapshot,
    cache: &'a persistent_cache::PersistentCache,
    spool: &'a ResultSpool,
    multiple: bool,
}

fn process_file(
    mut file: ProjectFile,
    config: FileConfig<'_>,
    pipeline: &FilePipeline<'_>,
) -> Result<FileWork, String> {
    let path = file.selected.path.clone();
    let args = pipeline.args;
    let mut selecting_git_ranges = false;
    let outcome = recover_panic(|| {
        if let Err(error) = file.load(pipeline.project) {
            return Ok(Err(error));
        }
        let ranges = if let (Some(changes), Some(canonical)) =
            (pipeline.git_selection, &file.selected.identity)
        {
            selecting_git_ranges = true;
            let ranges = changes.ranges(
                canonical,
                &file.input.as_ref().expect("loaded input").text,
                args.encoding.as_deref(),
            )?;
            selecting_git_ranges = false;
            ranges
        } else {
            args.lines.clone()
        };
        Ok::<_, String>(
            prepare_work(file, config, args, ranges, pipeline.cache).and_then(|work| {
                ReportWork::prepare(work, args, pipeline.spool, pipeline.multiple)
            }),
        )
    });
    let result = match outcome {
        Ok(result) => result?,
        Err(error) => {
            let error = format!("{}: {error}", path.display());
            if selecting_git_ranges {
                return Err(error);
            }
            Err(error)
        }
    };
    Ok((path, result))
}

fn prepare_work(
    file: ProjectFile,
    config: FileConfig<'_>,
    args: &Args,
    ranges: Option<crate::LineRanges>,
    cache: &persistent_cache::PersistentCache,
) -> Result<PreparedWork, String> {
    let input = file.input.expect("loaded input");
    let (config, request, deferred_store) = match config {
        FileConfig::Ready(config) => {
            let deferred = file
                .slot
                .and_then(|slot| cache.pending_request(slot, &input.text, &config));
            (config, None, deferred)
        }
        FileConfig::Graph(graph) => {
            let prepared = graph.map_err(Clone::clone)?.for_effective_source(
                &file.identity,
                &input.text,
                &file.effective.config,
            )?;
            let request = file.slot.and_then(|slot| {
                cache.request(slot, &input.text, &prepared.config, prepared.input_graph)
            });
            (prepared.config, request, None)
        }
    };
    let job = Job {
        path: file.selected.path,
        ranges,
        kind: file.selected.kind,
        input,
        config,
        config_sources: file.effective.sources,
        matched_overrides: file.effective.matched_overrides,
        deferred_store,
    };
    let preparation = file.preparation_started.map(|start| start.elapsed());
    let work = format_job(&job, args, request.as_ref())?;
    Ok((job, work, preparation))
}

fn format_groups(
    groups: HashMap<
        (
            project_context::ProjectDependency,
            project_context::ProjectAnalysisKey,
        ),
        Vec<ProjectFile>,
    >,
    pool: Option<rayon::ThreadPool>,
    pipeline: &FilePipeline<'_>,
) -> Result<Vec<FileWork>, String> {
    let FilePipeline {
        args,
        git_selection,
        project,
        spool,
        ..
    } = *pipeline;
    let process = |file, config: FileConfig<'_>| process_file(file, config, pipeline);
    let build = |dependency: &project_context::ProjectDependency, files: &[ProjectFile]| {
        recover_panic(|| {
            project.build(
                dependency,
                Arc::clone(&files[0].effective.config),
                files.iter().map(|file| file.identity.clone()).collect(),
            )
        })
        .and_then(|result| result)
    };
    if let Some(pool) = pool {
        pool.install(|| {
            groups
                .into_par_iter()
                .flat_map(|((dependency, _), files)| {
                    if git_selection.is_none()
                        && args.lines.is_none()
                        && files.len() > 1
                        && matches!(dependency, project_context::ProjectDependency::Root(_))
                        && files.iter().all(|file| {
                            Arc::ptr_eq(&file.effective.config, &files[0].effective.config)
                        })
                        && files.iter().any(ProjectFile::can_stream)
                    {
                        return rayon::iter::Either::Left(
                            stream_group(project, &dependency, files, spool, &process)
                                .into_par_iter(),
                        );
                    }
                    let prepared = Arc::new(build(&dependency, &files));
                    rayon::iter::Either::Right(
                        files.into_par_iter().map(move |file| {
                            process(file, FileConfig::Graph((*prepared).as_ref()))
                        }),
                    )
                })
                .collect::<Result<_, _>>()
        })
    } else {
        let mut results = Vec::new();
        for ((dependency, _), files) in groups {
            let prepared = build(&dependency, &files);
            for file in files {
                results.push(process(file, FileConfig::Graph(prepared.as_ref()))?);
            }
        }
        Ok(results)
    }
}

struct ReportDestination<'a> {
    args: &'a Args,
    target: Option<&'a TargetSnapshot>,
    spool: &'a ResultSpool,
}

enum DeliveryError {
    File(String),
    Output(String),
}

impl ReportDestination<'_> {
    fn deliver(
        &self,
        payload: ReportPayload,
        path: &Path,
        differs: bool,
        output: &mut impl Write,
    ) -> Result<bool, DeliveryError> {
        let args = self.args;
        let snapshot = |span| self.spool.snapshot(span);
        match payload {
            ReportPayload::None => Ok(args.check && differs),
            ReportPayload::WriteBack {
                original,
                formatted,
            } => commit_input(path, snapshot(original), snapshot(formatted), args.backup)
                .map_err(DeliveryError::File),
            ReportPayload::Diff(span) => {
                snapshot(span)
                    .copy_to(output)
                    .map_err(|error| DeliveryError::Output(format!("stdout: {error}")))?;
                Ok(true)
            }
            ReportPayload::Direct(payload) => {
                let (original, work) = *payload;
                if let Some(target) = self.target {
                    let _lock = lock_output(&target.path).map_err(DeliveryError::Output)?;
                    write_target(
                        target,
                        ByteSnapshot::Memory(work.output_bytes()),
                        Some((path, ByteSnapshot::Memory(original.as_slice()))),
                        None,
                    )
                    .map_err(DeliveryError::Output)?;
                    Ok(differs)
                } else if args.print {
                    output
                        .write_all(work.output_bytes())
                        .map_err(|error| DeliveryError::Output(format!("stdout: {error}")))?;
                    Ok(differs)
                } else if args.diff {
                    print_diff(output, path, &work.original, &work.formatted.text)
                        .map_err(DeliveryError::Output)?;
                    Ok(differs)
                } else {
                    commit_input(
                        path,
                        ByteSnapshot::Memory(original.as_slice()),
                        ByteSnapshot::Memory(work.output_bytes()),
                        args.backup,
                    )
                    .map_err(DeliveryError::File)
                }
            }
        }
    }
}

fn report_files(
    args: &Args,
    target: Option<&TargetSnapshot>,
    mut results: Vec<FileWork>,
    spool: &ResultSpool,
) -> Result<i32, String> {
    results.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let checked = results.len();
    let mut changed = 0;
    let mut failed = false;
    let mut cache_hits = 0;
    let mut cache_misses = 0;
    let stdout = io::stdout();
    let mut output = stdout.lock();
    let destination = ReportDestination {
        args,
        target,
        spool,
    };
    for (path, result) in results {
        let work = match result {
            Ok(done) => done,
            Err(error) => {
                eprintln!("error: {error}");
                failed = true;
                continue;
            }
        };
        match work.cache_status {
            persistent_cache::Status::Hit => cache_hits += 1,
            persistent_cache::Status::Miss => cache_misses += 1,
            persistent_cache::Status::Bypassed => {}
        }
        if let Some((elapsed, sources, overrides, encoding, utf8)) = work.preparation {
            eprintln!(
                "trace: {}: project-preparation: {:.3} ms",
                path.display(),
                elapsed.as_secs_f64() * 1000.0
            );
            trace_configuration(&path, &sources, overrides);
            report_encoding(&path, encoding, utf8);
            print_trace(&path, &work.trace);
            match work.details {
                ReportDetails::Direct(details) => print_detail_trace(&path, &details),
                ReportDetails::Spooled(span) => {
                    spool
                        .snapshot(span)
                        .copy_to(&mut io::stderr().lock())
                        .map_err(|error| format!("stderr: {error}"))?;
                }
            }
        }
        if diagnostics(&path, &work.diagnostics, args.quiet) {
            failed = true;
            continue;
        }
        match destination.deliver(work.payload, &path, work.differs, &mut output) {
            Ok(written) => changed += usize::from(written),
            Err(DeliveryError::Output(error)) => return Err(error),
            Err(DeliveryError::File(error)) => {
                eprintln!("error: {error}");
                failed = true;
            }
        }
    }
    output.flush().map_err(|e| format!("stdout: {e}"))?;
    if !args.quiet && !args.print && cache_hits + cache_misses > 0 {
        eprintln!("Cache: {cache_hits} hit(s), {cache_misses} miss(es).");
    }
    if !args.quiet
        && !failed
        && let Some(target) = target
    {
        eprintln!("Formatted output: {}", target.path.display());
    } else if !args.quiet && !args.print {
        if args.check || args.diff {
            eprintln!("{changed} file(s) would change; {checked} checked.");
        } else {
            eprintln!("{changed} file(s) changed; {checked} checked.");
        }
    }
    Ok(if failed {
        2
    } else {
        i32::from((args.check || args.diff || args.fail_on_change) && changed > 0)
    })
}

fn stdin(args: &Args, loader: &mut config_io::Loader) -> Result<i32, String> {
    let path = args
        .stdin_filename
        .as_deref()
        .unwrap_or_else(|| Path::new("stdin.tex"));
    let kind = FileKind::from_path(path)
        .ok_or_else(|| format!("{}: unsupported file extension", path.display()))?;
    let effective = loader.for_path(path)?;
    let target = args
        .output
        .as_ref()
        .map(|path| TargetSnapshot::new(path))
        .transpose()?;
    let mut bytes = Vec::new();
    io::stdin()
        .read_to_end(&mut bytes)
        .map_err(|e| format!("stdin: {e}"))?;
    let identity = config_io::absolute(
        &fs::canonicalize(path).unwrap_or_else(|_| path.to_owned()),
        &std::env::current_dir().map_err(|error| error.to_string())?,
    );
    let label = args
        .stdin_filename
        .as_ref()
        .and_then(|_| effective.config.config.project.codec(&identity, None));
    let input = Arc::new(
        source_encoding::SourceFile::buffer(
            path,
            bytes,
            label,
            args.encoding.as_deref(),
            std::env::var("TIFT_EDITOR_ENCODING").ok().as_deref(),
        )
        .map_err(|error| format!("stdin: {error}"))?,
    );
    format_stdin(args, path, kind, effective, &input, target.as_ref())
}

#[expect(
    clippy::too_many_lines,
    reason = "Stdin formatting coordinates the complete output and write-back lifecycle for one input."
)]
fn format_stdin(
    args: &Args,
    path: &Path,
    kind: FileKind,
    mut effective: config_io::EffectiveConfig,
    input: &Arc<source_encoding::SourceFile>,
    target: Option<&TargetSnapshot>,
) -> Result<i32, String> {
    let source = input.text.as_str();
    if kind == FileKind::Dtx
        && args.stdin_filename.is_some()
        && let Some(config) = effective.config.with_docinput_driver(path, source)
    {
        effective.config = Arc::new(config);
    }
    let (mut formatted, trace, mut details) = if effective.excluded {
        (
            FormatOutput {
                text: source.to_owned(),
                diagnostics: Vec::new(),
            },
            Vec::new(),
            Vec::new(),
        )
    } else if args.pangu_only {
        if kind != FileKind::Tex {
            return Err("--pangu-only supports TeX documents".into());
        }
        let output = check_tex_line_endings(source)
            .and_then(|()| crate::layout::apply_pangu_only(source, &effective.config))
            .map_err(|error| format!("{}: {error}", path.display()))?;
        (output, Vec::new(), Vec::new())
    } else {
        let inputs = if args.stdin_filename.is_none()
            && effective
                .config
                .config
                .project
                .mains
                .as_ref()
                .is_some_and(|mains| !mains.is_empty())
        {
            None
        } else {
            project_context::ProjectInputs::scan(path, source, &effective.config)?
        };
        let cache_enabled = !args.trace && !args.trace_detail;
        let project = project_context::ProjectSnapshot::new(
            cache_enabled,
            args.trace || args.trace_detail,
            None,
        )
        .with_chapter_context(args.stdin_filename.is_some());
        let prepared =
            project.prepare_buffer(path, input, Arc::clone(&effective.config), inputs)?;
        let cache = persistent_cache::PersistentCache::default();
        let request = if cache_enabled {
            let cwd = std::env::current_dir().map_err(|e| format!("stdin: {e}"))?;
            cache
                .slot(&config_io::absolute(path, &cwd), kind, &prepared.config)
                .and_then(|slot| {
                    cache.request(slot, source, &prepared.config, prepared.input_graph)
                })
        } else {
            None
        };
        let (output, trace, details, _) = format_cached_source(
            &input.text,
            kind,
            &prepared.config,
            args,
            args.lines.as_ref(),
            request.as_ref(),
        )
        .map_err(|e| format!("{}: {e}", path.display()))?;
        persistent_cache::PersistentCache::maintain();
        (output, trace, details)
    };
    let encoded = input.encode_with_config(&formatted.text, &effective.config.config)?;
    map_report_spans(input, &mut formatted.diagnostics, &mut details);
    if args.trace || args.trace_detail {
        trace_configuration(path, &effective.sources, effective.matched_overrides);
        encoding_trace(path, input);
        if effective.excluded {
            eprintln!("{}: trace: input excluded by configuration", path.display());
        }
        print_trace(path, &trace);
        print_detail_trace(path, &details);
    }
    if diagnostics(path, &formatted.diagnostics, args.quiet) {
        return Ok(2);
    }
    let changed = source != formatted.text;
    let stdout = io::stdout();
    let mut output = stdout.lock();
    if let Some(target) = target {
        let _lock = lock_output(&target.path)?;
        write_target(target, ByteSnapshot::Memory(&encoded), None, None)?;
        if !args.quiet {
            eprintln!("Formatted output: {}", target.path.display());
        }
    } else if args.diff && changed {
        print_diff(&mut output, path, source, &formatted.text)?;
    } else if !args.check && !args.diff {
        output
            .write_all(&encoded)
            .map_err(|e| format!("stdout: {e}"))?;
    }
    output.flush().map_err(|e| format!("stdout: {e}"))?;
    Ok(i32::from(
        (args.check || args.diff || args.fail_on_change) && changed,
    ))
}

fn collect_files(paths: &[PathBuf]) -> Result<Vec<InputPath>, String> {
    let cwd = std::env::current_dir().map_err(|e| format!("cannot read current directory: {e}"))?;
    let mut files = Vec::with_capacity(paths.len());
    #[cfg(windows)]
    let mut identities = std::collections::HashSet::new();
    let mut insert = |path: PathBuf, kind: FileKind| {
        #[cfg(windows)]
        let identity = fs::canonicalize(&path).ok();
        #[cfg(not(windows))]
        let identity = None;
        #[cfg(windows)]
        if !identities.insert(identity.as_ref().unwrap_or(&path).clone()) {
            return;
        }
        files.push(InputPath {
            path,
            identity,
            kind,
        });
    };
    for path in paths {
        let metadata =
            fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "{}: symbolic links are not supported as explicit inputs",
                path.display()
            ));
        }
        if metadata.is_file() {
            let kind = FileKind::from_path(path)
                .ok_or_else(|| format!("{}: unsupported file extension", path.display()))?;
            insert(config_io::absolute(path, &cwd), kind);
        } else if metadata.is_dir() {
            let mut walker = WalkBuilder::new(path);
            walker
                .hidden(false)
                .follow_links(false)
                .sort_by_file_path(Ord::cmp)
                .filter_entry(|entry| entry.file_name() != ".git");
            for entry in walker.build() {
                let entry = entry.map_err(|e| e.to_string())?;
                if entry.file_type().is_some_and(|kind| kind.is_file())
                    && let Some(kind) = FileKind::from_path(entry.path())
                {
                    if entry
                        .path()
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("pgf"))
                    {
                        let mut header = Vec::with_capacity(16);
                        fs::File::open(entry.path())
                            .and_then(|file| file.take(16).read_to_end(&mut header))
                            .map_err(|error| format!("{}: {error}", entry.path().display()))?;
                        if source_encoding::SourceFile::pgf_image(entry.path(), &header) {
                            continue;
                        }
                    }
                    insert(config_io::absolute(entry.path(), &cwd), kind);
                }
            }
        } else {
            return Err(format!(
                "{}: expected a regular file or directory",
                path.display()
            ));
        }
    }
    files.sort_unstable_by(|left, right| left.path.cmp(&right.path));
    files.dedup_by(|left, right| left.path == right.path);
    Ok(files)
}

fn format_job(
    job: &Job,
    args: &Args,
    request: Option<&persistent_cache::Request>,
) -> Result<Work, String> {
    let metadata =
        fs::symlink_metadata(&job.path).map_err(|e| format!("{}: {e}", job.path.display()))?;
    if !metadata.is_file() {
        return Err(format!(
            "{}: input is no longer a regular file",
            job.path.display()
        ));
    }
    let original = Arc::clone(&job.input.text);
    let (formatted, trace, details, cache_status) = format_cached_source(
        &original,
        job.kind,
        &job.config,
        args,
        job.ranges.as_ref(),
        request,
    )
    .map_err(|e| format!("{}: {e}", job.path.display()))?;
    let differs = original.as_str() != formatted.text;
    Ok(Work {
        original,
        formatted,
        encoded: None,
        differs,
        trace,
        details,
        cache_status,
    })
}

type CachedFormat = (
    FormatOutput,
    Vec<StageTrace>,
    Vec<crate::trace::DetailTrace>,
    persistent_cache::Status,
);

fn check_tex_line_endings(source: &str) -> Result<(), crate::FormatError> {
    let bytes = source.as_bytes();
    let mut start = 0;
    let mut line = 0;
    for offset in memchr::memchr_iter(b'\r', bytes) {
        if bytes.get(offset + 1) == Some(&b'\n') {
            continue;
        }
        let prefix = &source[start..offset];
        let current = prefix.rsplit('\n').next().unwrap_or_default();
        let (lines, column) = crate::format_error::line_position(prefix);
        line += lines;
        if current
            .trim_start_matches(['\u{feff}', ' ', '\t'])
            .starts_with('%')
            && source[offset + 1..]
                .trim_start_matches([' ', '\t'])
                .starts_with('%')
        {
            start = offset + 1;
            continue;
        }
        return Err(crate::FormatError::Syntax(format!(
            "Unsupported standalone CR line ending at byte {offset} (line {line}, column {column}); use LF or CRLF"
        )));
    }
    Ok(())
}

fn format_cached_source(
    source: &Arc<String>,
    kind: FileKind,
    config: &CompiledConfig,
    args: &Args,
    ranges: Option<&crate::LineRanges>,
    cache: Option<&persistent_cache::Request>,
) -> Result<CachedFormat, crate::FormatError> {
    if kind == FileKind::Tex {
        check_tex_line_endings(source)?;
    }
    let Some(cache) = cache else {
        let (output, trace, details) = format_source(source, kind, config, args, ranges)?;
        return Ok((output, trace, details, persistent_cache::Status::Bypassed));
    };
    let selected_request = ranges.map(|ranges| cache.selection(ranges));
    if let Some(output) = selected_request
        .as_ref()
        .and_then(|request| request.load(source))
    {
        return Ok((
            output,
            Vec::new(),
            Vec::new(),
            persistent_cache::Status::Hit,
        ));
    }
    if let Some(output) = cache.load(source) {
        let output = if let Some(ranges) = ranges {
            project_range_output(source, output, ranges, kind, config)
        } else {
            output
        };
        return Ok((
            output,
            Vec::new(),
            Vec::new(),
            persistent_cache::Status::Hit,
        ));
    }
    if let Some((request, ranges)) = selected_request.as_ref().zip(ranges) {
        let bare = source.strip_prefix('\u{feff}').unwrap_or(source);
        if let Some(mut output) = crate::ranges::format_local_selection(bare, kind, config, ranges)?
        {
            if bare.len() != source.len() {
                restore_bom(&mut output);
            }
            request.store(&output);
            return Ok((
                output,
                Vec::new(),
                Vec::new(),
                persistent_cache::Status::Miss,
            ));
        }
    }
    let (full, trace, details) = format_source(source, kind, config, args, None)?;
    cache.store(&full);
    let formatted = if let Some(ranges) = ranges {
        project_range_output(source, full, ranges, kind, config)
    } else {
        full
    };
    Ok((formatted, trace, details, persistent_cache::Status::Miss))
}

fn project_range_output(
    source: &str,
    mut full: FormatOutput,
    ranges: &crate::LineRanges,
    kind: FileKind,
    config: &CompiledConfig,
) -> FormatOutput {
    if let Some(bare) = source.strip_prefix('\u{feff}')
        && full.text.starts_with('\u{feff}')
    {
        full.text.drain(..'\u{feff}'.len_utf8());
        for diagnostic in &mut full.diagnostics {
            diagnostic.span.start = diagnostic.span.start.saturating_sub(3);
            diagnostic.span.end = diagnostic.span.end.saturating_sub(3);
        }
        let mut output = crate::ranges::restrict_formatted(bare, full, ranges, kind, config);
        restore_bom(&mut output);
        return output;
    }
    crate::ranges::restrict_formatted(source, full, ranges, kind, config)
}

fn restore_bom(output: &mut FormatOutput) {
    output.text.insert(0, '\u{feff}');
    for diagnostic in &mut output.diagnostics {
        diagnostic.span.start += 3;
        diagnostic.span.end += 3;
    }
}

fn format_source(
    source: &Arc<String>,
    kind: FileKind,
    config: &CompiledConfig,
    args: &Args,
    ranges: Option<&crate::LineRanges>,
) -> Result<
    (
        FormatOutput,
        Vec<StageTrace>,
        Vec<crate::trace::DetailTrace>,
    ),
    crate::FormatError,
> {
    use crate::layout::{DocumentInput, TraceLevel};
    let level = if args.trace_detail {
        TraceLevel::Detailed
    } else if args.trace {
        TraceLevel::Stages
    } else {
        TraceLevel::Off
    };
    let format = |input: DocumentInput<'_>| {
        let report = match ranges {
            Some(ranges) => crate::ranges::format_selection(input, kind, config, ranges, level)?,
            None => crate::layout::format_input(input, kind, config, level)?,
        };
        Ok((report.output, report.stages, report.details))
    };
    if let Some(bare) = source.strip_prefix('\u{feff}') {
        let (mut formatted, mut trace, mut details) = format(DocumentInput::Borrowed(bare))?;
        restore_bom(&mut formatted);
        for stage in &mut trace {
            stage.input_bytes += 3;
            stage.output_bytes += 3;
        }
        for detail in &mut details {
            detail.original_bytes.start += 3;
            detail.original_bytes.end += 3;
            detail.input_bytes.start += 3;
            detail.input_bytes.end += 3;
            detail.output_bytes.start += 3;
            detail.output_bytes.end += 3;
        }
        Ok((formatted, trace, details))
    } else {
        format(DocumentInput::Shared(Arc::clone(source)))
    }
}

fn inspect_configuration(args: &Args, loader: &mut config_io::Loader) -> Result<i32, String> {
    if args.paths.len() > 1 {
        let option = if args.check_config {
            "--check-config"
        } else {
            "--show-config"
        };
        return Err(format!("{option} accepts at most one input path"));
    }
    let path = match args.paths.first() {
        Some(path) if path.as_os_str() == "-" => args
            .stdin_filename
            .clone()
            .unwrap_or_else(|| "stdin.tex".into()),
        Some(path) if path.is_dir() => path.join("stdin.tex"),
        Some(path) => path.clone(),
        None => PathBuf::from("stdin.tex"),
    };
    let effective = loader.for_path(&path)?;
    if args.check_config {
        if !args.quiet {
            for source in &effective.sources {
                eprintln!("Configuration source: {}", source.display());
            }
            for warning in effective.warnings() {
                eprintln!("warning: {warning}");
            }
            eprintln!(
                "Configuration valid for {} ({} matched overrides).",
                path.display(),
                effective.matched_overrides
            );
        }
        return Ok(0);
    }
    let config = effective.config;
    let document = config
        .config
        .document()
        .map_err(|e| format!("configuration: {e}"))?;
    let text =
        toml::to_string_pretty(&document).map_err(|error| format!("configuration: {error}"))?;
    let stdout = io::stdout();
    let mut output = stdout.lock();
    writeln!(
        output,
        "# Effective configuration for {:?}",
        path.display().to_string()
    )
    .map_err(|error| format!("stdout: {error}"))?;
    if effective.sources.is_empty() {
        writeln!(
            output,
            "# Sources: built-in defaults and command-line settings"
        )
        .map_err(|error| format!("stdout: {error}"))?;
    } else {
        for path in effective.sources {
            writeln!(
                output,
                "# Configuration source: {:?}",
                path.display().to_string()
            )
            .map_err(|error| format!("stdout: {error}"))?;
        }
    }
    writeln!(
        output,
        "# Matched overrides: {}; excluded: {}",
        effective.matched_overrides, effective.excluded
    )
    .map_err(|error| format!("stdout: {error}"))?;
    if config.config.syntax.infer_list_environments {
        writeln!(
            output,
            "# List-environment declarations are inferred from source when formatting"
        )
        .map_err(|error| format!("stdout: {error}"))?;
    }
    output
        .write_all(text.as_bytes())
        .map_err(|error| format!("stdout: {error}"))?;
    output.flush().map_err(|error| format!("stdout: {error}"))?;
    Ok(0)
}

fn trace_configuration(path: &Path, sources: &[PathBuf], matched: usize) {
    if sources.is_empty() {
        eprintln!(
            "{}: trace: configuration=defaults, matched-overrides={matched}",
            path.display()
        );
    } else {
        for source in sources {
            eprintln!(
                "{}: trace: configuration={}, matched-overrides={matched}",
                path.display(),
                source.display()
            );
        }
    }
}

fn print_trace(path: &Path, trace: &[StageTrace]) {
    for stage in trace {
        eprintln!(
            "{}: trace: {}: changed={}, bytes={}->{}, elapsed={:.3} ms",
            path.display(),
            stage.name,
            stage.changed,
            stage.input_bytes,
            stage.output_bytes,
            stage.elapsed.as_secs_f64() * 1000.0
        );
    }
}

fn print_detail_trace(path: &Path, details: &[crate::trace::DetailTrace]) {
    if !details.is_empty() {
        let _ = write_detail_trace(&mut io::stderr().lock(), path, details);
    }
}

fn write_detail_trace(
    output: &mut impl Write,
    path: &Path,
    details: &[crate::trace::DetailTrace],
) -> io::Result<()> {
    for event in details {
        writeln!(
            output,
            "{}: detail: stage={}, action={}, input-lines={}..{}, output-lines={}..{}, \
                input-bytes={}..{}, output-bytes={}..{}, original-bytes={}..{}, context={}, \
                rule={}",
            path.display(),
            event.stage,
            event.action,
            event.input_lines.start,
            event.input_lines.end,
            event.output_lines.start,
            event.output_lines.end,
            event.input_bytes.start,
            event.input_bytes.end,
            event.output_bytes.start,
            event.output_bytes.end,
            event.original_bytes.start,
            event.original_bytes.end,
            event.context.as_deref().unwrap_or("none"),
            event.rule.as_deref().unwrap_or("none")
        )?;
        writeln!(output, "  before={:?}", event.before)?;
        writeln!(output, "  after={:?}", event.after)?;
    }
    Ok(())
}

fn diagnostics(path: &Path, diagnostics: &[Diagnostic], quiet: bool) -> bool {
    let mut failed = false;
    for diagnostic in diagnostics {
        let severity = match diagnostic.severity {
            Severity::Warning => "warning",
            Severity::Error => {
                failed = true;
                "error"
            }
        };
        if !quiet || diagnostic.severity == Severity::Error {
            eprintln!(
                "{}: {severity}: {} [bytes {}..{}]",
                path.display(),
                diagnostic.message,
                diagnostic.span.start,
                diagnostic.span.end,
            );
        }
    }
    failed
}

fn map_report_spans(
    input: &source_encoding::SourceFile,
    diagnostics: &mut Vec<Diagnostic>,
    details: &mut [crate::trace::DetailTrace],
) {
    diagnostics.extend(input.comment_warning());
    for diagnostic in diagnostics.iter_mut() {
        if diagnostic.severity == Severity::Error {
            let location = crate::format_error::source_location(&input.text, diagnostic.span.start);
            diagnostic.message.push_str("\n  ");
            diagnostic.message.push_str(&location);
        }
    }
    input.original_spans(
        diagnostics
            .iter_mut()
            .map(|d| &mut d.span)
            .chain(details.iter_mut().map(|d| &mut d.original_bytes)),
    );
}

fn encoding_trace(path: &Path, input: &source_encoding::SourceFile) {
    report_encoding(path, input.encoding(), input.is_utf8());
}

fn report_encoding(path: &Path, encoding: &str, utf8: bool) {
    eprintln!("{}: trace: input encoding: {encoding}", path.display());
    if !utf8 {
        eprintln!(
            "{}: trace: stage byte counts and ranges address decoded UTF-8 text; original-bytes \
                and diagnostics address original file bytes",
            path.display()
        );
    }
}

fn print_diff(
    output: &mut impl Write,
    path: &Path,
    source: &str,
    formatted: &str,
) -> Result<(), String> {
    output
        .write_all(diff_text(path, source, formatted).as_bytes())
        .map_err(|e| format!("stdout: {e}"))
}

fn diff_text(path: &Path, source: &str, formatted: &str) -> String {
    let name = path.display();
    TextDiff::configure()
        .algorithm(Algorithm::RawMyers)
        .diff_lines(source, formatted)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{name}"), &format!("b/{name}"))
        .to_string()
}

struct TargetSnapshot {
    path: PathBuf,
    contents: Option<SpoolSpan>,
    spool: Arc<ResultSpool>,
    permissions: Option<fs::Permissions>,
}

impl TargetSnapshot {
    fn new(path: &Path) -> Result<Self, String> {
        Self::capture(path, Arc::default())
    }

    fn capture(path: &Path, spool: Arc<ResultSpool>) -> Result<Self, String> {
        let filename = path
            .file_name()
            .ok_or_else(|| format!("{}: expected an output filename", path.display()))?;
        let parent = path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let parent =
            fs::canonicalize(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
        let path = parent.join(filename);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => Ok(Self {
                contents: Some(
                    fs::File::open(&path)
                        .and_then(|mut file| spool.write_from(&mut file))
                        .map_err(|error| format!("{}: {error}", path.display()))?,
                ),
                spool,
                permissions: Some(metadata.permissions()),
                path,
            }),
            Ok(_) => Err(format!(
                "{}: output must be a regular file, not a directory or symbolic link",
                path.display()
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self {
                path,
                contents: None,
                spool,
                permissions: None,
            }),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    }

    fn unchanged(&self) -> Result<(), String> {
        let same = match fs::symlink_metadata(&self.path) {
            Ok(metadata) if metadata.is_file() => self.contents.is_some_and(|previous| {
                matches_path(&self.path, self.spool.snapshot(previous)).unwrap_or(false)
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => self.contents.is_none(),
            _ => false,
        };
        if same {
            Ok(())
        } else {
            Err(format!(
                "{}: output changed during formatting; current content was preserved",
                self.path.display()
            ))
        }
    }
}

pub fn same_path(left: &Path, right: &Path) -> bool {
    #[cfg(windows)]
    {
        left.as_os_str().to_string_lossy().to_lowercase()
            == right.as_os_str().to_string_lossy().to_lowercase()
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

fn matches_path(path: &Path, snapshot: ByteSnapshot<'_>) -> io::Result<bool> {
    snapshot.matches_reader(fs::File::open(path)?)
}

fn source_unchanged(path: &Path, original: ByteSnapshot<'_>) -> Result<(), String> {
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
        && matches_path(path, original).unwrap_or(false)
    {
        Ok(())
    } else {
        Err(format!(
            "{}: input changed during formatting; current content was preserved",
            path.display()
        ))
    }
}

fn commit_input(
    path: &Path,
    original: ByteSnapshot<'_>,
    formatted: ByteSnapshot<'_>,
    backups: Option<usize>,
) -> Result<bool, String> {
    let _lock = lock_output(path)?;
    let changed = || {
        format!(
            "{}: input changed during formatting; current content was preserved",
            path.display()
        )
    };
    let metadata = fs::symlink_metadata(path)
        .ok()
        .filter(fs::Metadata::is_file)
        .ok_or_else(changed)?;
    let current = fs::File::open(path).map_err(|_| changed())?;
    let (unchanged, already_written) = original
        .match_pair(formatted, current)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if already_written {
        return Ok(false);
    }
    if !unchanged {
        return Err(changed());
    }
    let checked = if let Some(count) = backups {
        create_backup(path, original, count)?;
        None // Revalidate after rotating the backup slots.
    } else {
        Some(metadata)
    };
    atomic_write_checked(path, original, formatted, checked)?;
    Ok(true)
}

fn write_target(
    target: &TargetSnapshot,
    formatted: ByteSnapshot<'_>,
    source: Option<(&Path, ByteSnapshot<'_>)>,
    fallback_permissions: Option<fs::Permissions>,
) -> Result<(), String> {
    let validate = || {
        if let Some((path, original)) = source {
            source_unchanged(path, original)?;
        }
        target.unchanged()
    };
    validate()?;
    if let Some(previous) = target.contents
        && target
            .spool
            .snapshot(previous)
            .equals(formatted)
            .map_err(|error| format!("{}: {error}", target.path.display()))?
    {
        return Ok(());
    }
    let mut temporary =
        tempfile::NamedTempFile::new_in(target.path.parent().expect("resolved output parent"))
            .map_err(|error| {
                format!(
                    "{}: cannot create temporary file: {error}",
                    target.path.display()
                )
            })?;
    formatted
        .copy_to(&mut temporary)
        .map_err(|error| format!("{}: {error}", target.path.display()))?;
    temporary
        .flush()
        .map_err(|error| format!("{}: {error}", target.path.display()))?;
    if let Some(permissions) = target.permissions.clone().or(fallback_permissions) {
        temporary
            .as_file()
            .set_permissions(permissions)
            .map_err(|error| format!("{}: {error}", target.path.display()))?;
    }
    temporary
        .as_file()
        .sync_all()
        .map_err(|error| format!("{}: {error}", target.path.display()))?;
    if target.contents.is_none() {
        validate()?;
        temporary.persist_noclobber(&target.path).map_err(|error| {
            format!(
                "{}: cannot create output: {}",
                target.path.display(),
                error.error
            )
        })?;
    } else {
        persist_replacing(temporary, &target.path, "output", validate)?;
    }
    Ok(())
}

fn persist_replacing(
    mut temporary: tempfile::NamedTempFile,
    path: &Path,
    kind: &str,
    validate: impl Fn() -> Result<(), String>,
) -> Result<(), String> {
    let mut retry = output_lock::retry_windows_sharing();
    loop {
        validate()?;
        match temporary.persist(path) {
            Ok(_) => return Ok(()),
            Err(error) if retry(&error.error) => temporary = error.file,
            Err(error) => {
                return Err(format!(
                    "{}: cannot replace {kind}: {}",
                    path.display(),
                    error.error
                ));
            }
        }
    }
}

fn create_backup(path: &Path, original: ByteSnapshot<'_>, count: usize) -> Result<(), String> {
    source_unchanged(path, original)?;
    let permissions = fs::metadata(path)
        .map_err(|error| format!("{}: {error}", path.display()))?
        .permissions();
    let spool = Arc::<ResultSpool>::default();
    let mut slots = Vec::with_capacity(count);
    for index in 0..count {
        let mut name = path.file_name().expect("input filename").to_os_string();
        name.push(if index == 0 {
            ".bak".into()
        } else {
            format!(".bak.{index}")
        });
        slots.push(TargetSnapshot::capture(
            &path.with_file_name(name),
            Arc::clone(&spool),
        )?);
    }
    // Read and validate all slots before changing any. Existing older slots
    // outside this requested range remain available if the count is reduced.
    for index in (1..count).rev() {
        if let Some(previous) = slots[index - 1].contents {
            write_target(
                &slots[index],
                spool.snapshot(previous),
                Some((path, original)),
                Some(permissions.clone()),
            )?;
        }
    }
    write_target(
        &slots[0],
        original,
        Some((path, original)),
        Some(permissions),
    )
}

fn atomic_write(path: &Path, original: &[u8], formatted: &[u8]) -> Result<(), String> {
    atomic_write_checked(
        path,
        ByteSnapshot::Memory(original),
        ByteSnapshot::Memory(formatted),
        None,
    )
}

fn atomic_write_checked(
    path: &Path,
    original: ByteSnapshot<'_>,
    formatted: ByteSnapshot<'_>,
    checked: Option<fs::Metadata>,
) -> Result<(), String> {
    // tempfile passes these paths directly to MoveFileExW. Use the extended
    // absolute parent for both names, without following a final-component link.
    #[cfg(windows)]
    let absolute = {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::canonicalize(parent)
            .map_err(|e| format!("{}: {e}", path.display()))?
            .join(
                path.file_name()
                    .ok_or_else(|| format!("{}: missing filename", path.display()))?,
            )
    };
    #[cfg(windows)]
    let path = absolute.as_path();
    let metadata = if let Some(metadata) = checked {
        metadata
    } else {
        let metadata =
            fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if !metadata.is_file() {
            return Err(format!(
                "{}: input is no longer a regular file",
                path.display()
            ));
        }
        if !matches_path(path, original).map_err(|e| format!("{}: {e}", path.display()))? {
            return Err(format!(
                "{}: file changed during formatting; original content was preserved",
                path.display()
            ));
        }
        metadata
    };
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .map_err(|e| format!("{}: cannot create temporary file: {e}", path.display()))?;
    formatted
        .copy_to(&mut temporary)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    temporary
        .flush()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    temporary
        .as_file()
        .set_permissions(metadata.permissions())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    // Recheck immediately before the atomic rename, since formatting may have
    // run concurrently with an editor saving the source.
    persist_replacing(temporary, path, "file", || {
        if !fs::symlink_metadata(path)
            .map_err(|e| format!("{}: {e}", path.display()))?
            .is_file()
            || !matches_path(path, original).map_err(|e| format!("{}: {e}", path.display()))?
        {
            return Err(format!(
                "{}: file changed during formatting; original content was preserved",
                path.display()
            ));
        }
        Ok(())
    })
}
