mod baseline;
mod config;
mod fetch;
mod fixes;
mod output;
mod since;
#[cfg(test)]
mod testing;

use std::io::{IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use clap::{Args, Parser, Subcommand, ValueEnum};
use odooscan_core::cache::Cache;
use odooscan_core::rules::RULES;
use odooscan_core::series::Series;
use odooscan_core::{Analysed, Diagnostic, Report, ScanOptions, scan};

use crate::baseline::Baseline;
use crate::config::{Config, Exclude};
use crate::since::Base;

#[derive(Parser)]
#[command(name = "oscn", version, about = "Quality and security scanner for Odoo modules")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check modules and report diagnostics.
    Check(CheckArgs),
    /// List the rules, optionally only those that apply to a series.
    Rules {
        #[arg(long, value_parser = parse_series)]
        odoo_version: Option<Series>,
    },
    /// Print a rule's documentation, given its code or its name.
    Explain { rule: String },
    /// Maintain the baseline file.
    Baseline {
        #[command(subcommand)]
        command: BaselineCommand,
    },
    /// Kill a core fetch step if oscn ends during it; oscn runs this itself.
    #[cfg(unix)]
    #[command(hide = true)]
    FetchGuard { pid: u32 },
}

#[derive(Subcommand)]
enum BaselineCommand {
    /// Drop the recorded findings that the scan no longer finds, adding none it does.
    Prune(ScanArgs),
}

/// What to scan and report, shared by `check` and `baseline prune`. A flag or environment variable
/// replaces the setting of the same name in the configuration file.
#[derive(Args)]
struct ScanArgs {
    /// Module directories, or directories to search for modules.
    #[arg(default_value = ".")]
    paths: Vec<PathBuf>,
    /// Addons directories or Odoo checkouts to index for context; repeat or separate with commas.
    #[arg(long, value_delimiter = ',', env = "ODOOSCAN_ADDONS_PATH")]
    addons_path: Vec<PathBuf>,
    /// Series for modules whose manifest version does not name one, e.g. 18.0.
    #[arg(long, value_parser = parse_series)]
    odoo_version: Option<Series>,
    /// Check the given modules as of this series, whatever their manifests name, and summarize the
    /// upgrade; modules on the addons path keep their own series. Unless an addons path entry is an
    /// Odoo checkout or a base module is on the addons path or among the checked paths, git fetches
    /// the series' core into the user cache.
    #[arg(long, value_parser = parse_series, conflicts_with = "odoo_version")]
    target_series: Option<Series>,
    /// Only report these codes or code prefixes, e.g. OD1,OD304.
    #[arg(long, value_delimiter = ',')]
    select: Vec<String>,
    /// Never report these codes or code prefixes.
    #[arg(long, value_delimiter = ',')]
    ignore: Vec<String>,
    /// Never report findings in files matching these gitignore-style patterns.
    #[arg(long, value_delimiter = ',')]
    exclude: Vec<String>,
    /// The baseline file: check hides the findings it records, and prune drops the fixed ones.
    #[arg(long)]
    baseline: Option<PathBuf>,
    /// Settings file; by default the nearest odooscan.toml, or pyproject.toml with [tool.odooscan].
    #[arg(long)]
    config: Option<PathBuf>,
    /// Parse every file, neither reading nor writing the facts kept in the user cache between runs.
    /// The core --target-series fetched there is still used.
    #[arg(long)]
    no_cache: bool,
}

#[derive(Args)]
struct CheckArgs {
    #[command(flatten)]
    scan: ScanArgs,
    #[arg(long, value_enum, default_value_t = Format::Text)]
    format: Format,
    /// Record every current finding in the baseline file, by default odooscan-baseline.json.
    #[arg(long)]
    write_baseline: bool,
    /// Report the findings the baseline holds, so --fix and --diff rewrite them too, ignoring the
    /// baseline key of the configuration file.
    #[arg(long, conflicts_with_all = ["baseline", "write_baseline"])]
    no_baseline: bool,
    /// Print a count per rule instead of each diagnostic.
    #[arg(long)]
    statistics: bool,
    /// Rewrite the reported findings that have a mechanical fix, then report the rest.
    #[arg(long, conflicts_with_all = ["diff", "write_baseline"])]
    fix: bool,
    /// Report only findings on lines changed since the merge base of REF and HEAD, or whose data
    /// flow or related location passes through such a line; uncommitted and untracked files count.
    /// The whole project is still scanned.
    #[arg(long, value_name = "REF", value_parser = parse_ref, conflicts_with = "write_baseline")]
    since: Option<String>,
    /// Print the rewrites of --fix as a unified diff instead of the findings, and change no scanned
    /// file.
    #[arg(long, conflicts_with_all = ["format", "statistics", "write_baseline"])]
    diff: bool,
}

impl CheckArgs {
    fn wanted(&self) -> Wanted {
        if self.no_baseline {
            Wanted::Ignored
        } else if self.write_baseline {
            Wanted::OrDefault
        } else {
            Wanted::Given
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Text,
    Json,
    Sarif,
    /// Annotations on a GitHub pull request.
    Github,
    /// A GitLab Code Quality report.
    Gitlab,
    /// A report by file, to post as a pull or merge request comment.
    Markdown,
    /// A JUnit report with a test case per finding and one per clean selected rule, for a CI test view.
    Junit,
}

/// What a scan runs with once flags and the configuration file are merged.
struct Settings {
    scan: ScanOptions,
    select: Vec<String>,
    ignore: Vec<String>,
    exclude: Exclude,
    baseline: Option<PathBuf>,
}

/// Which baseline file a run reads or writes.
#[derive(Clone, Copy)]
enum Wanted {
    /// None, whatever the flag and the configuration file name.
    Ignored,
    /// The one the flag or the configuration file names, if any.
    Given,
    /// As `Given`, else the default name beside the configuration file.
    OrDefault,
}

impl Settings {
    fn resolve(args: &ScanArgs, wanted: Wanted, cwd: &Path) -> Result<Self, String> {
        let loaded = config::load(args.config.as_deref(), cwd)?;
        let (file, dir) = loaded.map_or_else(|| (Config::default(), cwd.to_path_buf()), |l| (l.config, l.dir));
        let odoo_version = default_series(args.odoo_version, file.odoo_version.as_deref())?;
        // A pattern applies where it is written: flags from here, the file from its directory.
        let exclude = if args.exclude.is_empty() {
            Exclude::new(&dir, &file.exclude)?
        } else {
            Exclude::new(cwd, &args.exclude)?
        };
        let baseline = baseline_path(args, wanted, file.baseline, &dir);
        let scan = ScanOptions {
            paths: args.paths.clone(),
            addons_paths: addons_paths(&or(&args.addons_path, file.addons_path))?,
            default_series: odoo_version,
            target_series: args.target_series,
            taint: file.taint.table()?,
            require_reason: file.require_reason,
            cache: if args.no_cache { None } else { facts_cache() },
        };
        Ok(Self {
            scan,
            select: or(&args.select, file.select),
            ignore: or(&args.ignore, file.ignore),
            exclude,
            baseline,
        })
    }

    fn selects(&self, code: &str) -> bool {
        let matches = |list: &[String]| list.iter().any(|p| code.starts_with(p.as_str()));
        (self.select.is_empty() || matches(&self.select)) && !matches(&self.ignore)
    }

    fn reports(&self, d: &Diagnostic) -> bool {
        self.selects(d.code) && !self.exclude.matches(&d.path)
    }

    /// Whether the run would report a finding of `code` in `path`: the code is selected, the file
    /// is not excluded, and the scan would report it there, as `analysed` tells.
    fn covers(&self, analysed: &Analysed, code: &str, path: &Path) -> bool {
        // A deleted file has no canonical path, and the baseline records canonical ones.
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        self.selects(code) && !self.exclude.matches_canonical(&canonical) && analysed.covers(path, code)
    }
}

/// Stands in the executable of this version and in no other file.
#[repr(align(64))]
struct Mark([u8; 64]);

static MARK: Mark = {
    let text = concat!("the executable of oscn ", env!("CARGO_PKG_VERSION")).as_bytes();
    let mut mark = [0; 64];
    mark.split_at_mut(text.len()).0.copy_from_slice(text);
    Mark(mark)
};

/// Whether `file` holds `MARK`. An executable is mapped by pages, so the mark is aligned in the file
/// as it is in memory.
fn marked(file: &[u8]) -> bool {
    // Compared with a constant, the mark could be compiled away into the comparison.
    let mark = std::hint::black_box(&MARK);
    file.chunks_exact(mark.0.len()).any(|chunk| chunk == mark.0)
}

/// The facts this build keeps in the user cache, none when the cache directory or the executable is
/// unknown: `/proc/self/exe` names the dynamic loader when oscn is started through it, and every build
/// shares that one. Off Linux, another build of the same version that replaces the file between the
/// start and this read passes for this one, which only a development build can meet.
fn facts_cache() -> Option<Cache> {
    let root = fetch::cache_root()?;
    let executable = std::fs::read(fetch::running_exe()?).ok()?;
    marked(&executable).then(|| Cache::new(root, env!("CARGO_PKG_VERSION"), &executable))
}

/// The flag, else the file, else the default name beside the file when `wanted` asks for it.
fn baseline_path(args: &ScanArgs, wanted: Wanted, file: Option<PathBuf>, dir: &Path) -> Option<PathBuf> {
    let given = || args.baseline.clone().or(file);
    match wanted {
        Wanted::Ignored => None,
        Wanted::Given => given(),
        Wanted::OrDefault => Some(given().unwrap_or_else(|| dir.join(baseline::DEFAULT_FILE))),
    }
}

/// With a target series and no core given, the target's core from odoo/odoo, indexed last so that
/// every given module shadows the core module of its name.
fn target_core(scan: &mut ScanOptions) -> Result<(), String> {
    let Some(target) = scan.target_series else {
        return Ok(());
    };
    if !odooscan_core::has_core(scan) {
        scan.addons_paths.push(fetch::core(target)?);
    }
    Ok(())
}

fn or<T: Clone>(flag: &[T], file: Vec<T>) -> Vec<T> {
    if flag.is_empty() { file } else { flag.to_vec() }
}

fn default_series(flag: Option<Series>, file: Option<&str>) -> Result<Option<Series>, String> {
    match (flag, file) {
        (Some(s), _) => Ok(Some(s)),
        (None, Some(v)) => parse_series(v).map(Some),
        (None, None) => Ok(None),
    }
}

/// Indexing around a missing entry would report every module behind it as absent.
fn addons_paths(entries: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let paths: Vec<PathBuf> = entries.iter().map(|p| config::expand_home(p)).collect();
    match paths.iter().find(|p| !p.is_dir()) {
        Some(p) => Err(format!("addons path {}: no such directory", p.display())),
        None => Ok(paths),
    }
}

fn parse_series(s: &str) -> Result<Series, String> {
    Series::parse(s).ok_or_else(|| {
        format!(
            "'{s}' is not a known series such as 18.0, saas~18.1 or 9.saas~7 to 9.saas~11; \
         for another SaaS release, give the nearest of these"
        )
    })
}

/// A ref led by `-` would reach git as an option.
fn parse_ref(s: &str) -> Result<String, String> {
    if s.is_empty() {
        Err("the ref is empty".to_owned())
    } else if s.starts_with('-') {
        Err(format!("'{s}' is not a git ref, as it starts with '-'"))
    } else {
        Ok(s.to_owned())
    }
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Rules { odoo_version } => rules(odoo_version),
        Command::Check(args) => check(&args),
        Command::Explain { rule } => explain(&rule),
        Command::Baseline {
            command: BaselineCommand::Prune(args),
        } => prune(&args),
        #[cfg(unix)]
        Command::FetchGuard { pid } => fetch::guard(pid),
    }
}

fn explain(query: &str) -> ExitCode {
    if let Some(rule) = odooscan_core::rules::find(query) {
        print!("{}", output::help_markdown(rule.code, rule.doc));
        return ExitCode::SUCCESS;
    }
    eprintln!("error: no rule is called '{query}'");
    let nearest = odooscan_core::rules::nearest(query);
    if nearest.is_empty() {
        eprintln!("`oscn rules` lists them all");
    } else {
        eprintln!("did you mean:");
        for r in nearest {
            eprintln!("  {}  {}", r.code, r.name);
        }
    }
    ExitCode::from(2)
}

fn rules(odoo_version: Option<Series>) -> ExitCode {
    for r in RULES
        .iter()
        .filter(|r| odoo_version.is_none_or(|s| r.applies_to(Some(s))))
    {
        println!(
            "{}  {:<30} {:<12} {}{}",
            r.code,
            r.name,
            format!("{:?}", r.category).to_lowercase(),
            r.summary,
            // Last on the line, so that the columns before it stay where scripts expect them.
            if r.fixable() { " (fixable)" } else { "" }
        );
    }
    ExitCode::SUCCESS
}

fn check(args: &CheckArgs) -> ExitCode {
    let started = Instant::now();
    let cwd = std::env::current_dir().unwrap_or_default();
    // The base is found before a core fetch, so that a bad ref fails at once.
    let resolved = Settings::resolve(&args.scan, args.wanted(), &cwd).and_then(|mut s| {
        let base = args.since.as_deref().map(|r| Base::find(r, &cwd)).transpose()?;
        target_core(&mut s.scan)?;
        Ok((s, base))
    });
    let (settings, base) = match resolved {
        Ok(resolved) => resolved,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let report = scan(&settings.scan);
    for notice in &report.notices {
        eprintln!("notice: {notice}");
    }
    if let (Some(path), true) = (&settings.baseline, args.write_baseline) {
        let diags: Vec<&Diagnostic> = report.diagnostics.iter().filter(|d| settings.reports(d)).collect();
        return write_baseline(path, &diags);
    }
    let diags = match reported(&settings, &report, base.as_ref(), true) {
        Ok(diags) => diags,
        Err(exit) => return exit,
    };
    if args.diff {
        return fixes::diff(&diags, &|p| relative(&cwd, p));
    }
    if args.fix {
        return fix(args, &settings, base.as_ref(), &report, &diags, &cwd, started);
    }
    finish(args, &settings, &report, &diags, &cwd, started)
}

/// Prints `diags` and the summary line of the check of `report`, and exits by whether any is left.
fn finish(
    args: &CheckArgs,
    settings: &Settings,
    report: &Report,
    diags: &[&Diagnostic],
    cwd: &Path,
    started: Instant,
) -> ExitCode {
    print(args, settings, diags, cwd);
    print_summary(args, diags);
    let parsed = if report.reused {
        format!(", {} parsed", report.parsed.len())
    } else {
        String::new()
    };
    eprintln!(
        "{} in {} ({} indexed, {}{parsed}) in {:.2?}",
        output::count(diags.len(), "diagnostic"),
        output::count(report.modules_checked, "module"),
        report.modules_indexed,
        output::count(report.files, "file"),
        started.elapsed()
    );
    if diags.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// The findings of `report` that the settings select, the baseline does not hold and, given a
/// base, that touch a line changed since it. `notify` prints what the baseline and the base left
/// out, which a scan after `--fix` would repeat.
fn reported<'r>(
    settings: &Settings,
    report: &'r Report,
    base: Option<&Base>,
    notify: bool,
) -> Result<Vec<&'r Diagnostic>, ExitCode> {
    let fail = |e: String| {
        eprintln!("error: {e}");
        ExitCode::from(2)
    };
    let mut diags: Vec<&Diagnostic> = report.diagnostics.iter().filter(|d| settings.reports(d)).collect();
    let mut changed = base.map(Base::changed).transpose().map_err(fail)?;
    if let Some(changed) = &mut changed {
        // The baseline spends its counts in order: on the unchanged findings first, so that a
        // third copy of a finding recorded twice is reported when it is the changed one.
        let (on, off): (Vec<&Diagnostic>, Vec<&Diagnostic>) = diags.into_iter().partition(|d| changed.touches(d));
        diags = off;
        diags.extend(on);
    }
    if let Some(path) = &settings.baseline {
        apply_baseline(path, settings, report, &mut diags, notify).map_err(fail)?;
    }
    if let Some(mut changed) = changed {
        let before = diags.len();
        diags.retain(|d| changed.touches(d));
        let left_out = before - diags.len();
        if notify && left_out > 0 {
            eprintln!(
                "notice: --since left out {} on unchanged lines",
                output::count(left_out, "finding")
            );
        }
    }
    Ok(diags)
}

/// Writes the fixes of `diags`, the findings of `report`, then reports the findings left. After a
/// write, those are what a fresh scan finds, since the findings left in a rewritten file moved.
fn fix(
    args: &CheckArgs,
    settings: &Settings,
    base: Option<&Base>,
    report: &Report,
    diags: &[&Diagnostic],
    cwd: &Path,
    started: Instant,
) -> ExitCode {
    match fixes::write(diags, &|p| relative(cwd, p)) {
        Err(exit) => exit,
        Ok(false) => finish(args, settings, report, diags, cwd, started),
        Ok(true) => {
            let fresh = scan(&settings.scan);
            match reported(settings, &fresh, base, false) {
                Ok(left) => finish(args, settings, &fresh, &left, cwd, started),
                Err(exit) => exit,
            }
        }
    }
}

fn print(args: &CheckArgs, settings: &Settings, diags: &[&Diagnostic], cwd: &Path) {
    let rel = |p: &Path| relative(cwd, p);
    // The kind is what the upgrade summary counts, so it appears only beside one.
    let with_kind = args.scan.target_series.is_some();
    let mut stdout = std::io::stdout().lock();
    match args.format {
        Format::Text => print_text_or_statistics(args, &mut stdout, diags, &rel),
        Format::Json => {
            let _ = serde_json::to_writer_pretty(&mut stdout, &output::json(diags, with_kind));
        }
        Format::Sarif => {
            let _ = serde_json::to_writer_pretty(&mut stdout, &output::sarif(diags, &rel, with_kind));
        }
        Format::Github => output::print_github(&mut stdout, diags, &rel),
        Format::Gitlab => {
            let _ = serde_json::to_writer_pretty(&mut stdout, &output::gitlab(diags, &rel, with_kind));
        }
        Format::Markdown => output::print_markdown(&mut stdout, diags, &rel, with_kind),
        Format::Junit => {
            let rules: Vec<_> = RULES.iter().filter(|r| settings.selects(r.code)).collect();
            output::print_junit(&mut stdout, diags, &rules, &rel, with_kind);
        }
    }
}

fn print_text_or_statistics(
    args: &CheckArgs,
    out: &mut impl Write,
    diags: &[&Diagnostic],
    rel: &dyn Fn(&Path) -> String,
) {
    if !args.statistics {
        output::print_text(out, diags, rel, std::io::stdout().is_terminal());
    } else if args.scan.target_series.is_none() {
        // Under a target series, the upgrade summary carries the same counts.
        output::print_statistics(out, diags);
    }
}

/// `p` relative to `cwd`, without `.` components. Scanning `.` yields `./a/b.py`, which GitLab and
/// GitHub do not match to the file `a/b.py`.
fn relative(cwd: &Path, p: &Path) -> String {
    let p = p.strip_prefix(cwd).unwrap_or(p);
    p.components()
        .filter(|c| *c != Component::CurDir)
        .collect::<PathBuf>()
        .display()
        .to_string()
}

/// With a target series, the upgrade summary: after the findings as text, otherwise on stderr so
/// that stdout stays the one document the format promises.
fn print_summary(args: &CheckArgs, diags: &[&Diagnostic]) {
    let Some(target) = args.scan.target_series else {
        return;
    };
    match args.format {
        Format::Text => {
            let mut stdout = std::io::stdout().lock();
            if !args.statistics && !diags.is_empty() {
                let _ = writeln!(stdout);
            }
            output::print_summary(&mut stdout, diags, target);
        }
        _ => output::print_summary(&mut std::io::stderr().lock(), diags, target),
    }
}

fn write_baseline(path: &Path, diags: &[&Diagnostic]) -> ExitCode {
    match Baseline::write(path, diags) {
        Ok(()) => {
            eprintln!("recorded {} findings in {}", diags.len(), path.display());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(2)
        }
    }
}

/// Drops the findings of `diags` that the baseline holds. Its notice of fixed findings counts those
/// `prune` would drop with the same paths and settings.
fn apply_baseline(
    path: &Path,
    settings: &Settings,
    report: &Report,
    diags: &mut Vec<&Diagnostic>,
    notify: bool,
) -> Result<(), String> {
    let mut baseline = Baseline::read(path)?;
    let hidden = baseline.hide(diags);
    if !notify {
        return Ok(());
    }
    if hidden > 0 {
        eprintln!("notice: the baseline hid {hidden} findings");
    }
    if report.analysed.unread().is_some() {
        // `prune` refuses to write then.
        return Ok(());
    }
    let stale = baseline.stale(|p, code| settings.covers(&report.analysed, code, p));
    if stale > 0 {
        eprintln!("notice: {stale} findings in the baseline are fixed; run `oscn baseline prune` to drop them");
    }
    Ok(())
}

/// Lowers the counts of the baseline to what the scan still finds, among the findings the run can
/// see, and never records a new one. A scan that could not read a file of a checked module writes
/// nothing, since that file may silence findings elsewhere.
fn prune(args: &ScanArgs) -> ExitCode {
    let cwd = std::env::current_dir().unwrap_or_default();
    let resolved = Settings::resolve(args, Wanted::OrDefault, &cwd).and_then(|mut settings| {
        let path = settings
            .baseline
            .clone()
            .unwrap_or_else(|| unreachable!("Wanted::OrDefault names a file"));
        // Read first, so that a missing or malformed file fails before a scan or a core fetch.
        let baseline = Baseline::read(&path)?;
        target_core(&mut settings.scan)?;
        Ok((settings, path, baseline))
    });
    let (settings, path, mut baseline) = match resolved {
        Ok(resolved) => resolved,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let report = scan(&settings.scan);
    for notice in &report.notices {
        eprintln!("notice: {notice}");
    }
    if let Some(unread) = report.analysed.unread() {
        eprintln!(
            "error: the scan cannot read all of {}, so {} is left as it is",
            relative(&cwd, unread),
            path.display()
        );
        return ExitCode::from(2);
    }
    let diags: Vec<&Diagnostic> = report.diagnostics.iter().filter(|d| settings.reports(d)).collect();
    let removed = baseline.prune(&diags, |p, code| settings.covers(&report.analysed, code, p));
    if removed == 0 {
        eprintln!("nothing to prune in {}", path.display());
    } else if let Err(e) = baseline.save(&path) {
        eprintln!("error: {e}");
        return ExitCode::from(2);
    } else {
        eprintln!("pruned {} from {}", output::count(removed, "finding"), path.display());
    }
    ExitCode::SUCCESS
}
