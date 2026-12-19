mod absent;
mod api_table;
mod async_names;
mod bundles;
pub mod cache;
mod checks;
mod csvdata;
mod decode;
mod domain;
mod facts;
pub mod fix;
mod flows;
mod grants;
mod imports;
mod index;
mod js;
mod manifest;
mod mentions;
mod messages;
mod method_body;
mod modifier;
mod module_state;
mod orm_queries;
mod owl;
mod placeholders;
mod po;
mod project;
mod python;
mod python2;
mod record_eval;
mod route_body;
mod routing;
pub mod rules;
pub mod series;
mod server_code;
mod sql;
mod stored;
mod superuser;
mod suppress;
mod taint;
mod xml;

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use rustc_hash::FxHashMap;
use serde::Serialize;

use crate::cache::Cache;
use crate::facts::{RawDiag, Step};
use crate::fix::Fix;
pub use crate::project::Analysed;
use crate::project::Loading;
use crate::rules::{SUPERSEDED, Severity, rule};
use crate::series::Series;
pub use crate::taint::TaintTable;

#[derive(Default)]
pub struct ScanOptions {
    /// Modules to report on: module directories, or directories searched for modules.
    pub paths: Vec<PathBuf>,
    /// Addons directories, or Odoo checkouts, indexed for context and never reported on.
    pub addons_paths: Vec<PathBuf>,
    /// Series for modules whose manifest version does not name one.
    pub default_series: Option<Series>,
    /// Series every checked module is checked as, whatever its manifest version names, and the
    /// default for the rest.
    pub target_series: Option<Series>,
    /// Sources, sinks and sanitizers the OD7 rules follow besides their own.
    pub taint: TaintTable,
    /// Report each `odooscan: ignore` comment that does not say why.
    pub require_reason: bool,
    /// Where to keep the facts of files between scans. The report is the same without one.
    pub cache: Option<Cache>,
}

#[derive(Debug, Serialize)]
pub struct Diagnostic {
    pub code: &'static str,
    pub severity: Severity,
    pub path: PathBuf,
    pub line: u32,
    pub column: u32,
    pub message: String,
    /// The path a data flow takes from its source to the finding.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub flow: Vec<FlowStep>,
    /// Further places the finding stands for, such as each untranslated entry of an OD803 count.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub related: Vec<FlowStep>,
    /// The rewrite `oscn check --fix` applies, which the JSON and SARIF reports carry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<Fix>,
}

#[derive(Debug, Serialize)]
pub struct FlowStep {
    pub path: PathBuf,
    pub line: u32,
    pub column: u32,
    pub label: String,
}

impl Diagnostic {
    /// Borrows `d`, as a per-file finding such as OD803 can carry thousands of related steps and
    /// cloning it first would hold them a third time.
    fn new(path: PathBuf, d: &RawDiag, series: Option<Series>) -> Self {
        let steps = |steps: &[Step]| {
            steps
                .iter()
                .map(|s| FlowStep {
                    path: s.path.clone().unwrap_or_else(|| path.clone()),
                    line: s.pos.line,
                    column: s.pos.col,
                    label: s.label.clone(),
                })
                .collect()
        };
        let flow = steps(&d.flow);
        let related = steps(&d.related);
        // A test holds each rule's page to a facts row rendered from SEVERITY_BY_FINDING, so an
        // unlisted severity would go undocumented.
        debug_assert!(
            d.severity.is_none_or(|s| rule(d.code).may_carry(s)),
            "{} carries a severity rules.rs SEVERITY_BY_FINDING does not list",
            d.code
        );
        Self {
            code: d.code,
            severity: d.severity.unwrap_or_else(|| rule(d.code).severity_for(series)),
            path,
            line: d.pos.line,
            column: d.pos.col,
            message: d.message.clone(),
            flow,
            related,
            fix: d.fix.clone(),
        }
    }

    /// The lines of the related locations, the first `cap` of them named, for a report that
    /// cannot list them all. Lines alone name a place only in the finding's file, so a rule that
    /// gives related locations must keep them there.
    pub fn related_lines(&self, cap: usize) -> Option<String> {
        debug_assert!(
            self.related.iter().all(|s| s.path == self.path),
            "{} gives a related location outside {}",
            self.code,
            self.path.display()
        );
        let shown: Vec<String> = self.related.iter().take(cap).map(|s| s.line.to_string()).collect();
        match (shown.as_slice(), self.related.len() - shown.len()) {
            ([], _) => None,
            ([one], 0) => Some(format!("line {one}")),
            (lines, 0) => Some(format!("lines {}", lines.join(", "))),
            (lines, rest) => Some(format!(
                "lines {} and {rest} more, which --format json lists",
                lines.join(", ")
            )),
        }
    }
}

/// Drops each finding a rule in `SUPERSEDED` makes at the same position.
fn drop_superseded(diags: &mut Vec<Diagnostic>) {
    let at = |d: &Diagnostic| (d.path.clone(), d.line, d.column);
    let mut by: Vec<(&str, (PathBuf, u32, u32))> = vec![];
    for d in diags.iter() {
        if SUPERSEDED.iter().any(|(_, b)| *b == d.code) {
            by.push((d.code, at(d)));
        }
    }
    diags.retain(|d| {
        !SUPERSEDED
            .iter()
            .filter(|(code, _)| *code == d.code)
            .any(|(_, b)| by.iter().any(|(c, pos)| c == b && *pos == at(d)))
    });
}

pub struct Report {
    pub diagnostics: Vec<Diagnostic>,
    pub modules_checked: usize,
    pub modules_indexed: usize,
    pub files: usize,
    pub notices: Vec<String>,
    pub analysed: Analysed,
    /// The files the scan parsed, each once, rather than taking their facts from the cache. Manifests
    /// count, and so does any file `files` leaves out, such as an SQL file.
    pub parsed: Vec<PathBuf>,
    /// Whether the scan took the facts of any file from the cache.
    pub reused: bool,
}

/// Whether `opts` give an Odoo core for the cross-module rules to check against.
pub fn has_core(opts: &ScanOptions) -> bool {
    project::has_core(&opts.paths, &opts.addons_paths)
}

/// `d`, its fix short of `kept` when another file may still need what that edit removes, and
/// without its fix when that holds one of `withheld`, which another file may make wrong.
fn keeping<'d>(d: &'d RawDiag, kept: Option<&fix::Edit>, withheld: &[&fix::Edit]) -> Cow<'d, RawDiag> {
    match (kept, &d.fix) {
        (_, Some(fix)) if withheld.iter().any(|edit| fix.holds(edit)) => {
            let mut d = d.clone();
            d.fix = None;
            Cow::Owned(d)
        }
        (Some(edit), Some(fix)) if fix.holds(edit) => {
            let mut d = d.clone();
            d.fix = Some(fix.without(edit));
            Cow::Owned(d)
        }
        _ => Cow::Borrowed(d),
    }
}

/// The `renamed_definitions` of the Python files of `module` that Odoo imports as `loading` says.
fn renamed_definitions(module: &project::Module, loading: Loading) -> impl Iterator<Item = &'static str> + '_ {
    let files = module
        .python
        .iter()
        .filter(move |f| project::loading(&f.rel) == loading);
    files.flat_map(|f| f.facts.renamed_definitions.iter().copied())
}

pub fn scan(opts: &ScanOptions) -> Report {
    let default_series = opts.target_series.or(opts.default_series);
    let discovery = project::load_with(
        &opts.paths,
        &opts.addons_paths,
        default_series,
        opts.target_series,
        &opts.taint,
        opts.cache.as_ref(),
    );
    let mut notices = discovery.notices;
    let modules = discovery.modules;
    let broken = discovery.broken;
    let mut index = index::Index::build(&modules, default_series);
    index.rejected = discovery.rejected;
    index.uninstallable = discovery.uninstallable;
    if !index.has_base && modules.iter().any(|m| m.checked) {
        notices.push(
            "module base is not indexed, so cross-module rules are off; pass --addons-path with an Odoo checkout"
                .to_owned(),
        );
    }
    notices.extend(deep_gap_notices(&index));
    let bindings = bindings(&modules, default_series);
    let judge = suppress::Judge::new(&index, opts.target_series.is_some(), opts.require_reason);
    let mut diagnostics: Vec<Diagnostic> = modules
        .par_iter()
        .enumerate()
        .filter(|(_, m)| m.checked)
        .flat_map_iter(|(mi, module)| {
            let series = module.series.or(default_series);
            let mut found = local_findings(&index, mi, series, &bindings);
            let cross = checks::check_module(&index, mi, series).into_iter();
            found.extend(cross.map(|(path, d)| (path, Cow::Owned(d))));
            found.retain(|(_, d)| rule(d.code).applies_to(series));
            let files = suppress::files(&index, mi);
            let unused = judge.module(mi, series, &files, &found);
            let comments: FxHashMap<&Path, _> = files.iter().map(|f| (f.path, f.comments)).collect();
            found.retain(|(path, d)| comments.get(path).is_none_or(|c| c.allows(d.pos.line, d.code)));
            let unused = unused.into_iter().map(|(path, d)| (path, Cow::Owned(d)));
            let kept = found.into_iter().chain(unused);
            let mut diags = kept
                .map(|(path, d)| Diagnostic::new(path.to_path_buf(), &d, series))
                .collect();
            drop_superseded(&mut diags);
            diags
        })
        .collect();
    diagnostics.extend(broken.iter().flat_map(|b| broken_findings(b, &judge, default_series)));
    diagnostics.sort_by(|a, b| (&a.path, a.line, a.column, a.code).cmp(&(&b.path, b.line, b.column, b.code)));
    Report {
        diagnostics,
        modules_checked: modules.iter().filter(|m| m.checked).count() + broken.len(),
        modules_indexed: modules.len(),
        files: modules
            .iter()
            .map(|m| m.python.len() + m.data.len() + m.js.len() + m.templates.len() + m.translations.len())
            .sum(),
        notices,
        analysed: Analysed::of(&modules, default_series, index.has_base, opts.target_series.is_some()),
        parsed: discovery.parsed,
        reused: discovery.reused,
    }
}

/// The series of a module, what its code binds, and what its tests bind.
type Bindings<'m> = (Option<Series>, Vec<&'m str>, Vec<&'m str>);

/// The `Bindings` of each module. One test run imports the tests of every module it installs, so a
/// test binding counts for the test files of the scan.
fn bindings(modules: &[project::Module], default_series: Option<Series>) -> Vec<Bindings<'_>> {
    let of = |m| {
        let code = renamed_definitions(m, Loading::Module).chain(m.lost_renames.iter().copied());
        let tests = renamed_definitions(m, Loading::Tests);
        (m.series.or(default_series), code.collect(), tests.collect())
    };
    modules.iter().map(of).collect()
}

/// What the files of module `mi` gave on their own, each fix as the other files leave it.
fn local_findings<'m>(
    index: &index::Index<'m>,
    mi: usize,
    series: Option<Series>,
    bindings: &[Bindings],
) -> Vec<(&'m Path, Cow<'m, RawDiag>)> {
    let module = &index.modules[mi];
    // A module of another series cannot share a database with this one.
    let sharing = bindings
        .iter()
        .filter(|(other, _, _)| series.is_none() || other.is_none() || *other == series);
    let defined: Vec<&str> = sharing.clone().flat_map(|(_, code, _)| code.iter().copied()).collect();
    let test_defined: Vec<&str> = sharing.flat_map(|(_, _, tests)| tests.iter().copied()).collect();
    let python = module.python.iter().flat_map(|f| {
        // A dependent addon with unread imports may import this file and take `api`.
        let taken = f
            .facts
            .api_import_removal
            .as_ref()
            .filter(|_| index.has_unread_dependent(mi) || index.imports.may_take(&module.name, &f.rel, "api"));
        // A call on a receiver of unknown model may reach an override in any file that
        // loads with it: module code, and for a test file the other tests too.
        let tests = project::loading(&f.rel) == Loading::Tests;
        let overridden: Vec<&fix::Edit> = f
            .facts
            .method_renames
            .iter()
            .filter(|(method, _)| defined.contains(method) || (tests && test_defined.contains(method)))
            .map(|(_, edit)| edit)
            .collect();
        let diags = f.facts.diags.iter();
        diags.map(move |d| (f.path.as_path(), keeping(d, taken, &overridden)))
    });
    let data = module.data.iter().map(|f| (&f.path, &f.facts.diags));
    let translations = module.translations.iter().map(|f| (&f.path, &f.facts.diags));
    let other = data.chain(translations);
    let other = other.flat_map(|(path, diags)| diags.iter().map(move |d| (path.as_path(), Cow::Borrowed(d))));
    python.chain(other).collect()
}

/// The findings on a manifest Odoo cannot read: the module is not loaded, so this is all it gets.
fn broken_findings(broken: &project::Broken, judge: &suppress::Judge, series: Option<Series>) -> Vec<Diagnostic> {
    let diag = &broken.diag;
    let reported = broken.suppressions.allows(diag.pos.line, diag.code) && rule(diag.code).applies_to(series);
    let unused = judge.broken(broken);
    let found = reported.then_some(diag).into_iter().chain(&unused);
    found.map(|d| Diagnostic::new(broken.path.clone(), d, series)).collect()
}

/// One notice per module the index lacks that a checked module reaches only through its
/// dependencies: OD503, or the notice on a manifest the dependent's Odoo reads but odooscan does
/// not, tells each module that names an unindexed one, and this tells the rest. Without `base` the cross-module
/// rules are off, so nothing is silenced by the gap alone.
fn deep_gap_notices(index: &index::Index) -> Vec<String> {
    if !index.has_base {
        return vec![];
    }
    let gaps = index.deep_gaps().into_iter();
    gaps.map(|(name, modules)| deep_gap_notice(name, &modules)).collect()
}

/// Names past this many are counted, as a large scan may reach the gap from hundreds of modules.
const GAP_NAMES: usize = 5;

fn deep_gap_notice(name: &str, modules: &[&str]) -> String {
    let count = modules.len();
    let (noun, verb) = if count == 1 {
        ("module", "depends")
    } else {
        ("modules", "depend")
    };
    let mut listed = modules[..count.min(GAP_NAMES)].join(", ");
    if count > GAP_NAMES {
        listed = format!("{listed} and {} more", count - GAP_NAMES);
    }
    format!(
        "module '{name}' is not indexed, so most cross-module rules stay silent in {count} {noun} that {verb} on it through other modules: {listed}; add its checkout to --addons-path"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diag(code: &'static str, line: u32) -> Diagnostic {
        Diagnostic {
            code,
            severity: Severity::Error,
            path: PathBuf::from("views/assets.xml"),
            line,
            column: 5,
            message: String::new(),
            flow: vec![],
            related: vec![],
            fix: None,
        }
    }

    fn related(count: u32) -> Diagnostic {
        let mut d = diag("OD803", 3);
        d.related = (1..=count)
            .map(|n| FlowStep {
                path: d.path.clone(),
                line: n * 10,
                column: 1,
                label: String::new(),
            })
            .collect();
        d
    }

    #[test]
    fn related_lines_name_each_line_up_to_the_cap() {
        assert_eq!(related(0).related_lines(3), None);
        assert_eq!(related(1).related_lines(3).as_deref(), Some("line 10"));
        assert_eq!(related(3).related_lines(3).as_deref(), Some("lines 10, 20, 30"));
        assert_eq!(
            related(5).related_lines(3).as_deref(),
            Some("lines 10, 20, 30 and 2 more, which --format json lists")
        );
        assert_eq!(
            related(5).related_lines(usize::MAX).as_deref(),
            Some("lines 10, 20, 30, 40, 50")
        );
    }

    #[test]
    fn a_deep_gap_notice_names_up_to_five_modules() {
        assert_eq!(
            deep_gap_notice("ghost_enterprise", &["partial_sites_dependent"]),
            "module 'ghost_enterprise' is not indexed, so most cross-module rules stay silent in 1 module that depends on it through other modules: partial_sites_dependent; add its checkout to --addons-path"
        );
        assert_eq!(
            deep_gap_notice("ghost", &["a", "b", "c", "d", "e", "f", "g"]),
            "module 'ghost' is not indexed, so most cross-module rules stay silent in 7 modules that depend on it through other modules: a, b, c, d, e and 2 more; add its checkout to --addons-path"
        );
    }

    #[test]
    fn a_deep_gap_gets_no_notice_without_base() {
        let manifest = |depends: &str| format!("{{'depends': [{depends}]}}");
        let mut modules = vec![
            project::module("mid", &manifest("'base', 'ghost'")),
            project::module("top", &manifest("'mid'")),
        ];
        assert!(deep_gap_notices(&index::Index::build(&modules, None)).is_empty());
        modules.insert(0, project::module("base", &manifest("")));
        assert_eq!(deep_gap_notices(&index::Index::build(&modules, None)).len(), 1);
    }

    #[test]
    fn a_finding_severity_replaces_the_series_one() {
        let at = |raw: RawDiag| Diagnostic::new(PathBuf::from("models/site.py"), &raw, Series::parse("16.0")).severity;
        let raw = || RawDiag::new("OD222", facts::Pos { line: 3, col: 5 }, "");
        assert_eq!(at(raw()), Severity::Warning);
        assert_eq!(at(raw().with_severity(Some(Severity::Error))), Severity::Error);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "OD218 carries a severity")]
    fn a_finding_severity_its_rule_does_not_list_panics() {
        let raw = RawDiag::new("OD218", facts::Pos { line: 3, col: 5 }, "").with_severity(Some(Severity::Error));
        Diagnostic::new(PathBuf::from("models/site.py"), &raw, Series::parse("18.0"));
    }

    #[test]
    fn a_bundle_reference_reports_only_od328() {
        let codes = [("OD301", 2), ("OD328", 2), ("OD302", 10), ("OD328", 10), ("OD302", 14)];
        let mut diags: Vec<_> = codes.iter().map(|&(code, line)| diag(code, line)).collect();
        drop_superseded(&mut diags);
        let left: Vec<_> = diags.iter().map(|d| (d.code, d.line)).collect();
        assert_eq!(left, [("OD328", 2), ("OD328", 10), ("OD302", 14)]);
    }
}
