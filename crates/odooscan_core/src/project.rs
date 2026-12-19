use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use ignore::WalkBuilder;
use rayon::iter::Either;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::ser::Error as _;
use serde::{Deserialize, Serialize, Serializer};

use crate::cache::{Cache, Digest, Input, Pack, Packs, digest};
use crate::facts::{DataFacts, JsFacts, PoFacts, Pos, PyFacts, RawDiag, TemplateEntry, TemplateFacts};
use crate::manifest::{self, Manifest, OdooReads, Rejection, Taken, normalize};
use crate::mentions::{Mentions, Words};
use crate::module_state::UPGRADE_DIRS;
use crate::rules::{RULES, Rule, UNUSED_SUPPRESSION};
use crate::series::Series;
use crate::stored::{self, Known, Methods};
use crate::suppress::Suppressions;
use crate::taint::TaintTable;
use crate::{csvdata, decode, imports, index, js, owl, po, python, routing, sql, xml};

const MANIFESTS: &[&str] = &["__manifest__.py", "__openerp__.py"];

/// The first series with the `populate` addon (`9065debececb`), which loads the XML files directly
/// in the `populate/` folder of every installed module (20.0
/// `addons/populate/utils/loading.py:57-72`).
const POPULATE: Series = Series { major: 19, minor: 4 };

const ACCESS_MODELS: &[&str] = &["ir.model.access", "ir.access"];

/// The extensions of the files a bundle takes (18.0 `odoo/tools/constants.py:4-7`).
pub const ASSET_EXTENSIONS: [&str; 6] = ["js", "css", "scss", "sass", "less", "xml"];

/// Module subdirectories that hold neither models nor data loaded from the manifest.
const SKIPPED_DIRS: &[&str] = &["static", "node_modules", "__pycache__"];

#[derive(Debug)]
pub struct SourceFile<T> {
    pub path: PathBuf,
    /// Path relative to the module directory, with `/` separators, as the manifest writes it.
    pub rel: String,
    /// Load position among the files the manifest loads in the module's series, as
    /// `Manifest::loaded_files` orders them; `None` when it loads the file under no key. Code may
    /// still load it: see `code_loaded`.
    pub rank: Option<usize>,
    /// Odoo first loads it as demo data, which a database may skip.
    pub demo: bool,
    pub facts: T,
    pub suppressions: Suppressions,
    /// The hook names its text mentions, comments included.
    pub mentions: Mentions,
}

impl<T> SourceFile<T> {
    /// Whether the file is a test by its path: under `static/tests`, or in a `tests` folder under
    /// `static/src`, which a test bundle lists from the manifests, as 18.0 and 20.0
    /// `addons/barcodes_gs1_nomenclature/__manifest__.py:19-20` do. A script is a test also by the
    /// bundles that load it: ask `Index::js_test` for those.
    pub fn in_tests(&self) -> bool {
        test_path(&self.rel)
    }
}

/// `SourceFile::in_tests` of a file at `rel`.
fn test_path(rel: &str) -> bool {
    rel.starts_with("static/tests/")
        || rel.strip_prefix("static/src/").is_some_and(|rest| {
            let mut dirs = rest.split('/');
            dirs.next_back();
            dirs.any(|d| d == "tests")
        })
}

impl SourceFile<PyFacts> {
    /// Whether the file does not parse, or only as Python 2.
    pub fn unread(&self) -> bool {
        self.facts.python2.is_some() || self.facts.diags.iter().any(|d| d.code == "OD000")
    }
}

impl SourceFile<DataFacts> {
    /// Whether the file does not decode or parse, or is a CSV file Odoo refuses.
    pub fn unread(&self) -> bool {
        self.facts.unreadable
    }
}

impl SourceFile<JsFacts> {
    pub fn unread(&self) -> bool {
        self.facts.syntax_error.is_some()
    }
}

impl SourceFile<TemplateFacts> {
    pub fn unread(&self) -> bool {
        self.facts.unreadable
    }
}

#[derive(Debug)]
pub struct Module {
    pub name: String,
    pub dir: PathBuf,
    pub manifest_path: PathBuf,
    pub manifest: Manifest,
    pub series: Option<Series>,
    /// Diagnostics are reported for checked modules; the others only feed the index.
    pub checked: bool,
    pub python: Vec<SourceFile<PyFacts>>,
    pub data: Vec<SourceFile<DataFacts>>,
    /// Scripts under `static/src`, then those under `static/tests`: the JS Odoo names as modules,
    /// but for the libraries under `static/lib`.
    pub js: Vec<SourceFile<JsFacts>>,
    /// Owl templates: the XML files under `static/src`.
    pub templates: Vec<SourceFile<TemplateFacts>>,
    /// The `.po` files directly in `i18n/` and `i18n_extra/` of a checked module, where Odoo looks
    /// for a language's catalog (18.0 `odoo/tools/translate.py:1788-1790`).
    pub translations: Vec<SourceFile<PoFacts>>,
    /// The messages of `i18n/<module>.pot` of a checked module, the template Odoo's export writes.
    pub template: Option<SourceFile<Vec<TemplateEntry>>>,
    /// The views the SQL files the manifest loads in the module's series create.
    pub sql_views: Vec<String>,
    /// The files under `static/` Odoo may serve as assets, as `<module>/<path>`, for a checked
    /// module whose manifest has `assets`.
    pub static_assets: Vec<String>,
    /// The plain `assets` paths of the module outside `static/` that name a file, normalized to
    /// `<module>/<path>`, for a checked module whose manifest has `assets`.
    pub outside_assets: Vec<String>,
    /// A file whose text may name a method could not be read: Python, XML or CSV that does not
    /// decode, or a script or template under `static/src` that is not UTF-8.
    pub lost_text: bool,
    /// One of the files of `lost_text` is one the scan cannot read at all, so none of its words is
    /// known.
    pub unread_text: bool,
    /// The hook names of the files of `lost_text` that do not decode, scripts under a test path
    /// aside, as `Loss::undecoded` reads them. A script only a test bundle loads still counts.
    pub lost_mentions: Vec<Mentions>,
    /// The methods of `python::RENAMED_METHODS` that a Python file of the module that does not
    /// decode spells, or all of them for one that cannot be read: either may bind such a method,
    /// so `lib.rs` keeps its calls under their old name.
    pub lost_renames: Vec<&'static str>,
    /// The words of every file of a checked module read with text, the manifest included; none
    /// for an indexed one.
    pub words: Words,
    /// The `.xml` and `.csv` files of the module, relative to it, that the Python of another
    /// scanned module names by path. That module need not depend on this one: a module may also
    /// load a file of one that extends it, once it finds it installed.
    pub named_elsewhere: FxHashSet<String>,
}

impl Module {
    /// Whether the scan lists `static_assets` and `outside_assets`, so that an empty list means no
    /// file.
    pub fn reads_static_assets(&self) -> bool {
        self.checked && !self.manifest.bundles.is_empty()
    }

    /// Whether the manifest loads a data file the scan cannot read, so that the records of the
    /// module are not all known.
    pub fn lost_data(&self) -> bool {
        self.lost_files().next().is_some()
    }

    /// Whether `lost_data` covers a file that may hold an access row.
    pub fn lost_access(&self) -> bool {
        self.lost_into(ACCESS_MODELS)
    }

    /// Whether `lost_data` covers a file that may hold a view.
    pub fn lost_views(&self) -> bool {
        self.lost_into(&["ir.ui.view"])
    }

    /// Whether `lost_data` covers a file that may hold a record of one of `models`. A CSV loads into
    /// the model it is named after, so one of another model holds none.
    fn lost_into(&self, models: &[&str]) -> bool {
        self.lost_files().any(|f| {
            let path = Path::new(&f.rel);
            path.extension().is_none_or(|e| e != "csv") || models.contains(&loads_into(path).as_str())
        })
    }

    fn lost_files(&self) -> impl Iterator<Item = &SourceFile<DataFacts>> {
        self.data.iter().filter(|f| f.facts.unreadable && f.rank.is_some())
    }

    /// The `.xml` and `.csv` file names the module's Python mentions, its manifest aside.
    pub fn code_mentions(&self) -> FxHashSet<&str> {
        let mentions = self.code().flat_map(|f| &f.facts.file_mentions);
        mentions.map(String::as_str).collect()
    }

    /// The Python files of the module but its manifest, whose entries load nothing by themselves.
    fn code(&self) -> impl Iterator<Item = &SourceFile<PyFacts>> {
        self.python.iter().filter(|f| f.path != self.manifest_path)
    }
}

/// A checked module with no files, for tests to fill in.
#[cfg(test)]
pub(crate) fn module(name: &str, manifest: &str) -> Module {
    let manifest = manifest::parse(manifest).unwrap();
    Module {
        name: name.to_owned(),
        dir: PathBuf::new(),
        manifest_path: PathBuf::new(),
        series: manifest.series(),
        manifest,
        checked: true,
        python: vec![],
        data: vec![],
        js: vec![],
        templates: vec![],
        translations: vec![],
        template: None,
        sql_views: vec![],
        static_assets: vec![],
        outside_assets: vec![],
        lost_text: false,
        unread_text: false,
        lost_mentions: vec![],
        lost_renames: vec![],
        words: Words::default(),
        named_elsewhere: FxHashSet::default(),
    }
}

/// Whether code loads the file of `module` at `rel`, given its `Module::code_mentions`: chart
/// templates, `populated` files, any file its Python names by base name or another module's names
/// by path, and any file the manifest lists under a key Odoo loads nothing from, unless a legacy
/// key `series` ignores lists it too: that file was meant to load from there. A manifest entry
/// matches by path: a base name would also match each entry of `data`, and so every `tests/` copy
/// of a listed file. Another module matches by path too, as the base name may be its own file's.
pub fn code_loaded(rel: &str, mentions: &FxHashSet<&str>, module: &Module, series: Option<Series>) -> bool {
    let manifest = &module.manifest;
    let base = rel.rsplit('/').next().unwrap_or_default();
    mentions.contains(base)
        || module.named_elsewhere.contains(rel)
        || rel.starts_with("data/template/")
        || populated(rel, series)
        || (manifest.unread.iter().any(|f| f == rel) && manifest.ignored_key(rel, series).is_none())
}

/// Whether the `populate` addon may load the file at `rel`, as it may on an unknown series.
fn populated(rel: &str, series: Option<Series>) -> bool {
    let file = rel.strip_prefix("populate/").filter(|f| f.ends_with(".xml"));
    file.is_some_and(|f| !f.contains('/')) && series.is_none_or(|s| s >= POPULATE)
}

fn manifest_in(dir: &Path) -> Option<PathBuf> {
    MANIFESTS.iter().map(|m| dir.join(m)).find(|p| p.is_file())
}

/// Module directories anywhere under `path`, or `path` itself when it is a module. Copies nested
/// inside a module, such as the posbox image under point_of_sale, are not modules.
fn modules_under(path: &Path) -> Vec<PathBuf> {
    if manifest_in(path).is_some() {
        return vec![path.to_path_buf()];
    }
    let mut dirs: Vec<PathBuf> = WalkBuilder::new(path)
        .filter_entry(|e| !SKIPPED_DIRS.contains(&e.file_name().to_str().unwrap_or_default()))
        .build()
        .filter_map(Result::ok)
        .filter(|e| MANIFESTS.contains(&e.file_name().to_str().unwrap_or_default()))
        .filter_map(|e| e.path().parent().map(Path::to_path_buf))
        .collect();
    dirs.sort();
    let mut modules: Vec<PathBuf> = vec![];
    for dir in dirs {
        if !modules.last().is_some_and(|m| dir.starts_with(m)) {
            modules.push(dir);
        }
    }
    modules
}

/// Whether `path` is an Odoo source checkout rather than an addons directory.
fn is_checkout(path: &Path) -> bool {
    path.join("odoo/addons/base").is_dir()
}

/// Whether the scan is given an Odoo core: an addons entry that is a checkout, a `base` module in
/// an addons entry that is not a checkout, or a `base` module among the paths. The paths, which
/// may be deep trees, are walked only when no addons entry gives a core.
pub fn has_core(paths: &[PathBuf], addons_paths: &[PathBuf]) -> bool {
    let is_base = |dir: &PathBuf| dir.canonicalize().is_ok_and(|d| d.file_name() == Some("base".as_ref()));
    addons_paths.iter().any(|p| is_checkout(p))
        || addons_paths
            .iter()
            .flat_map(|p| modules_in_addons_path(p))
            .chain(paths.iter().flat_map(|p| modules_under(p)))
            .any(|dir| is_base(&dir))
}

/// The series a checkout's `release.py` names in `version_info`, such as `(18, 0, ...)` or
/// `('saas~18', 1, ...)`.
fn checkout_series(release: &Path) -> Option<Series> {
    let text = std::fs::read_to_string(release).ok()?;
    let line = text.lines().find(|l| l.trim_start().starts_with("version_info"))?;
    let (_, tuple) = line.split_once('(')?;
    let mut items = tuple.split(',').map(|i| i.trim().trim_matches(['\'', '"']));
    Series::parse(&format!("{}.{}", items.next()?, items.next()?))
}

/// One notice per checkout on the addons path whose series is not the target, since its core is
/// what the checked modules are held to. Only an entry that is a whole checkout counts: its
/// `odoo/addons` alone does not hold `release.py`, and the scan does not look above an entry for it.
fn checkout_notices(addons_paths: &[PathBuf], target: Series) -> Vec<String> {
    let mut seen = FxHashSet::default();
    let differing = addons_paths.iter().filter(|p| is_checkout(p)).filter_map(|p| {
        let release = p.join("odoo/release.py");
        let series = checkout_series(&release).filter(|s| *s != target)?;
        seen.insert(release.canonicalize().unwrap_or(release)).then(|| {
            format!(
                "{}: the Odoo checkout is {series}, not the target series {target}",
                p.display()
            )
        })
    });
    differing.collect()
}

/// Modules directly inside an addons directory, as Odoo reads `--addons-path`. An Odoo source
/// checkout stands for its two addons directories.
fn modules_in_addons_path(path: &Path) -> Vec<PathBuf> {
    if is_checkout(path) {
        return [path.join("odoo/addons"), path.join("addons")]
            .iter()
            .flat_map(|p| modules_in_addons_path(p))
            .collect();
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        return vec![];
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| manifest_in(p).is_some())
        .collect();
    dirs.sort();
    dirs
}

fn module_files(dir: &Path) -> Vec<PathBuf> {
    let root = dir.to_path_buf();
    WalkBuilder::new(dir)
        .filter_entry(move |e| {
            let name = e.file_name().to_str().unwrap_or_default();
            let nested_module =
                e.path() != root && e.file_type().is_some_and(|t| t.is_dir()) && manifest_in(e.path()).is_some();
            !SKIPPED_DIRS.contains(&name) && !nested_module
        })
        .build()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .map(|e| e.into_path())
        .filter(|p| matches!(p.extension().and_then(|e| e.to_str()), Some("py" | "xml" | "csv")))
        .collect()
}

fn static_files(dir: &Path, folder: &str, extension: &str) -> Vec<PathBuf> {
    let root = dir.join("static").join(folder);
    if !root.is_dir() {
        return vec![];
    }
    WalkBuilder::new(root)
        .filter_entry(|e| e.file_name() != "node_modules")
        .build()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .map(|e| e.into_path())
        .filter(|p| p.extension().is_some_and(|e| e == extension))
        .collect()
}

/// The words of the scripts and templates under `dir/static` outside `static/src`, which the scan
/// reads already, and the third-party `static/lib`. A tour under `static/tests` that a test bundle
/// loads uses a module as `static/src` does. Words are ASCII, so a file that is not UTF-8 loses none.
fn static_words(dir: &Path, pack: &Pack) -> Words {
    let root = dir.join("static");
    if !root.is_dir() {
        return Words::default();
    }
    let skipped = [root.join("src"), root.join("lib")];
    let paths: Vec<PathBuf> = WalkBuilder::new(&root)
        .filter_entry(move |e| e.file_name() != "node_modules" && !skipped.iter().any(|s| s == e.path()))
        .build()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .map(|e| e.into_path())
        .filter(|p| matches!(p.extension().and_then(|e| e.to_str()), Some("js" | "xml")))
        .collect();
    let words: Vec<Words> = paths
        .into_par_iter()
        .filter_map(|path| {
            let bytes = std::fs::read(&path).ok()?;
            let rel = &relative(dir, &path);
            Some(pack.read(&WordsInput { rel }, &path, &bytes))
        })
        .collect();
    Words::merge(&words)
}

/// The files under `dir/static` whose extension Odoo serves as an asset, as `name/<path>`. Odoo
/// globs the disk, so files an ignore file names or hidden ones count, and links are followed.
fn static_assets(dir: &Path, name: &str) -> Vec<String> {
    let root = dir.join("static");
    if !root.is_dir() {
        return vec![];
    }
    let served = |p: &Path| {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| ASSET_EXTENSIONS.contains(&e))
    };
    WalkBuilder::new(root)
        .standard_filters(false)
        .follow_links(true)
        .build()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()) && served(e.path()))
        .filter_map(|e| {
            Some(format!(
                "{name}/{}",
                normalize(&e.path().strip_prefix(dir).ok()?.to_string_lossy())
            ))
        })
        .collect()
}

/// The paths of `outside_assets` that are files under `module.dir`. Odoo globs a plain path to
/// itself, so one `is_file` per path stands for its glob.
fn outside_assets(module: &Module) -> Vec<String> {
    let paths = module.manifest.bundles.iter().flat_map(|b| &b.paths);
    paths
        .filter_map(|path| plain_outside(&module.name, &path.value))
        .filter(|rel| {
            let in_module = rel.split_once('/').map_or("", |(_, p)| p);
            module.dir.join(in_module).is_file()
        })
        .collect()
}

/// The normalized `<module>/<path>` of an `assets` path of `name`'s that holds no wildcard and
/// stays inside the module but outside `static/`.
fn plain_outside(name: &str, path: &str) -> Option<String> {
    if index::wildcard(path) || path.split('/').find(|p| !p.is_empty()) != Some(name) {
        return None;
    }
    let parts = index::normal_parts(path);
    (parts.len() > 1 && parts[0] == name && !index::in_static(name, &parts)).then(|| parts.join("/"))
}

pub struct Discovery {
    pub modules: Vec<Module>,
    pub notices: Vec<String>,
    /// The checked modules whose manifest Odoo cannot read, by path.
    pub broken: Vec<Broken>,
    /// The modules, checked or indexed, whose manifest `manifest::read` rejects, by name.
    pub rejected: FxHashMap<String, Unindexed>,
    /// The modules, checked or indexed, whose manifest sets `installable` to false, so Odoo never
    /// installs them, by name. A rejected one is not among them: whether it is installable
    /// depends on the series reading it (`Unindexed::on`).
    pub uninstallable: FxHashSet<String>,
    /// `Report::parsed`.
    pub parsed: Vec<PathBuf>,
    /// `Report::reused`.
    pub reused: bool,
}

/// The manifest of a checked module that Odoo cannot read, so the module is not loaded.
pub struct Broken {
    pub path: PathBuf,
    /// The OD000 it gets.
    pub diag: RawDiag,
    pub suppressions: Suppressions,
}

/// How the Odoo of each checked module's series takes a manifest `manifest::read` rejects.
#[derive(Debug)]
pub struct Unindexed {
    /// Why the series odooscan read the manifest as rejects it.
    rejection: Rejection,
    /// The manifest read again as the series of each checked module but that one.
    again: Vec<(Option<Series>, Taken)>,
}

impl Unindexed {
    /// How the Odoo of `series`, a checked module's, takes the manifest.
    pub fn on(&self, series: Option<Series>) -> Taken {
        let again = self.again.iter().find(|(s, _)| *s == series);
        again.map_or_else(|| self.rejection.taken_on(series), |&(_, taken)| taken)
    }
}

/// A manifest `manifest::read` rejects, of the module `name`.
struct Rejected {
    name: String,
    path: PathBuf,
    checked: bool,
    bytes: Vec<u8>,
    rejection: Rejection,
}

/// Why `read_module` reads no module from a manifest.
enum Unread {
    Rejected(Rejected),
    /// The module of this name sets `installable` to false.
    Uninstallable(String),
}

/// `load_with` without a cache.
#[cfg(test)]
pub fn load(
    paths: &[PathBuf],
    addons_paths: &[PathBuf],
    default_series: Option<Series>,
    target: Option<Series>,
    taint: &TaintTable,
) -> Discovery {
    load_with(paths, addons_paths, default_series, target, taint, None)
}

/// Reads the modules, `target` standing for the series of each checked one, and the files `cache`
/// holds from there.
pub fn load_with(
    paths: &[PathBuf],
    addons_paths: &[PathBuf],
    default_series: Option<Series>,
    target: Option<Series>,
    taint: &TaintTable,
    cache: Option<&Cache>,
) -> Discovery {
    let mut notices = target.map_or_else(Vec::new, |t| checkout_notices(addons_paths, t));
    let packs = cache.and_then(Cache::open);
    // `database`, on which the data files of an indexed module turn, names its pack too, so that scans
    // for other series over one core do not replace each other's facts.
    let read = |found: Vec<(String, PathBuf, bool)>, database: Option<Series>| {
        let read = found.into_par_iter().filter_map(|(name, dir, checked)| {
            let named = (checked, default_series, target, taint, database);
            let pack = packs.as_ref().map(|p| p.pack(&dir, &named)).unwrap_or_default();
            let read = read_module(name, dir, checked, target, default_series, &pack)?;
            Some((read, pack))
        });
        read.partition_map::<Vec<_>, Vec<_>, _, _, _>(|(read, pack)| match read {
            Ok(module) => Either::Left((module, pack)),
            Err(unread) => Either::Right((unread, pack)),
        })
    };
    let (checked, indexed) = candidates(paths, addons_paths).into_iter().partition(|c| c.2);
    let (mut loaded, mut unloaded) = read(checked, None);
    let newest = newest_checked(loaded.iter().map(|(module, _)| module), default_series);
    let (others, unloaded_others) = read(indexed, newest);
    loaded.extend(others);
    unloaded.extend(unloaded_others);
    let (mut modules, mut kept): (Vec<Module>, Vec<Pack>) = loaded.into_iter().unzip();
    let (unread, unread_packs): (Vec<Unread>, Vec<Pack>) = unloaded.into_iter().unzip();
    let (rejected, uninstallable) = split_unread(unread);
    for m in modules.iter().filter(|_| default_series.is_none()) {
        if m.checked && m.series.is_none() {
            notices.push(format!(
                "{}: the manifest version does not name a series; pass --odoo-version",
                m.name
            ));
        }
    }
    modules
        .par_iter_mut()
        .zip(&kept)
        .for_each(|(module, pack)| parse_module_files(module, default_series, newest, taint, pack));
    let known = module_field_classes(&modules, default_series);
    let routes = Digested::new(routing::Table::of_modules(&modules));
    modules
        .par_iter_mut()
        .zip(&known)
        .zip(&kept)
        .for_each(|((module, known), pack)| read_again(module, default_series, known, &routes, taint, pack));
    kept.extend(unread_packs);
    let (parsed, reused) = close(packs.as_ref(), kept);
    fill_named_elsewhere(&mut modules);
    notices.extend(python2_notices(&modules, default_series));
    let (broken, rejected_notices) = rejected_manifests(&rejected);
    notices.extend(rejected_notices);
    let series = checked_series(&modules, default_series);
    let unindexed = rejected.into_iter().map(|r| unindexed(r, &series)).collect();
    Discovery {
        modules,
        notices,
        broken,
        rejected: unindexed,
        uninstallable,
        parsed,
        reused,
    }
}

/// Writes the `kept` packs of `packs`, then sweeps it. Gives the files the scan parsed, and whether
/// it took any from the cache.
fn close(packs: Option<&Packs>, kept: Vec<Pack>) -> (Vec<PathBuf>, bool) {
    let now = SystemTime::now();
    let closed: Vec<_> = kept.into_par_iter().map(|pack| pack.close(now)).collect();
    if let Some(packs) = packs {
        packs.sweep(now);
    }
    let reused = closed.iter().any(|c| c.reused);
    let mut parsed: Vec<PathBuf> = closed.into_iter().flat_map(|c| c.parsed).collect();
    parsed.sort_unstable();
    parsed.dedup();
    (parsed, reused)
}

/// The rejected manifests of `unread`, and the names of the other modules, which are not
/// installable.
fn split_unread(unread: Vec<Unread>) -> (Vec<Rejected>, FxHashSet<String>) {
    let mut rejected = vec![];
    let mut uninstallable = FxHashSet::default();
    for u in unread {
        match u {
            Unread::Rejected(r) => rejected.push(r),
            Unread::Uninstallable(name) => {
                uninstallable.insert(name);
            }
        }
    }
    (rejected, uninstallable)
}

/// The series of the checked modules, sorted and each once.
fn checked_series<'a>(
    modules: impl IntoIterator<Item = &'a Module>,
    default_series: Option<Series>,
) -> Vec<Option<Series>> {
    let checked = modules.into_iter().filter(|m| m.checked);
    let mut series: Vec<_> = checked.map(|m| m.series.or(default_series)).collect();
    series.sort_unstable();
    series.dedup();
    series
}

/// The newest series of the checked modules, none when one of them names none, as that one may run
/// on any.
fn newest_checked<'a>(modules: impl IntoIterator<Item = &'a Module>, default_series: Option<Series>) -> Option<Series> {
    let series: Option<Vec<Series>> = checked_series(modules, default_series).into_iter().collect();
    series?.pop()
}

/// The name of `r` and how the Odoo of each of `series` takes its manifest. Odooscan read it as
/// the series it names, else the default one, and a checked one as `target` when given, while
/// the Odoo of the module installing it reads it whatever series it names, so it is read again
/// as each other one.
fn unindexed(r: Rejected, series: &[Option<Series>]) -> (String, Unindexed) {
    let other = series.iter().copied().filter(|&s| s != r.rejection.series);
    let rel = &r.path.file_name().unwrap_or_default().to_string_lossy();
    let again = other.map(|series| (series, ManifestAgainInput { rel, series }.read(&r.bytes)));
    let again = again.collect();
    let unindexed = Unindexed {
        rejection: r.rejection,
        again,
    };
    (r.name, unindexed)
}

/// The checked manifests of `rejected` that get OD000, by path, and a sorted notice for each other
/// one: its module is not indexed. A module depending on it gets OD503 unless the Odoo of that
/// module's series reads the manifest, as 9.0 does a Python 2 file, and the manifest leaves the
/// module installable; then this notice alone names it.
fn rejected_manifests(rejected: &[Rejected]) -> (Vec<Broken>, Vec<String>) {
    let mut broken = vec![];
    let mut notices = vec![];
    for r in rejected {
        let state = if r.checked { "checked" } else { "indexed" };
        let file = r.path.file_name().unwrap_or_default().to_string_lossy();
        let series = r.rejection.series.map(|s| s.to_string()).unwrap_or_default();
        let what = match r.rejection.odoo {
            OdooReads::AsPython2 | OdooReads::AsPython2Expression => format!("Python 2 syntax, which {series} runs"),
            OdooReads::AsExpression => {
                format!("{series} evaluates the manifest, which odooscan reads only as literal key/value pairs")
            }
            OdooReads::No if r.checked => {
                broken.push(Broken {
                    diag: r.rejection.diag(),
                    suppressions: Suppressions::parse(&String::from_utf8_lossy(&r.bytes)),
                    path: r.path.clone(),
                });
                continue;
            }
            OdooReads::No => r.rejection.error.value.clone(),
        };
        let what = format!("{what}; this module is not {state}");
        notices.push(notice(&r.name, &file, r.rejection.error.pos, &what));
    }
    broken.sort_by(|a, b| a.path.cmp(&b.path));
    notices.sort();
    (broken, notices)
}

/// A notice on the file `rel` of module `module` at `pos`.
fn notice(module: &str, rel: &str, pos: Pos, what: &str) -> String {
    format!("{module}/{rel}:{}:{}: {what}", pos.line, pos.col)
}

/// One notice per file of a checked module that only parses as the Python 2 its series runs, by
/// path. Such a file gets no finding, so this says it went unchecked.
fn python2_notices(modules: &[Module], default_series: Option<Series>) -> Vec<String> {
    let mut notices: Vec<String> = modules
        .iter()
        .filter(|m| m.checked)
        .flat_map(|m| {
            let series = m.series.or(default_series);
            m.python.iter().filter_map(move |f| {
                let pos = f.facts.python2?;
                let what = format!("Python 2 syntax, which {} runs; this file is not checked", series?);
                Some(notice(&m.name, &f.rel, pos, &what))
            })
        })
        .collect();
    notices.sort();
    notices
}

/// What the scan read and checked, so that a finding it no longer makes can be told fixed from out
/// of its sight: the files of each checked module with the series its rules ran for, the directory
/// of every module, whether `base` is indexed, whether a target series replaced the modules' own, and
/// the first file of a checked module the scan could not read in full, or the module's directory when
/// the file itself is not kept.
pub struct Analysed {
    modules: Vec<ModuleSeen>,
    has_base: bool,
    targeted: bool,
    unread: Option<PathBuf>,
    /// The canonical directories and files, by module, made on the first `covers`: only some runs
    /// ask.
    canonical: OnceLock<(FxHashMap<PathBuf, usize>, FxHashMap<PathBuf, usize>)>,
}

struct ModuleSeen {
    dir: PathBuf,
    checked: bool,
    series: Option<Series>,
    /// The files the scan reports on, manifest included; none for an indexed module.
    files: Vec<PathBuf>,
}

impl Analysed {
    /// `default_series`, `has_base` and `targeted` are those `scan` checks the modules with.
    pub(crate) fn of(modules: &[Module], default_series: Option<Series>, has_base: bool, targeted: bool) -> Self {
        let read = |m: &Module| {
            let files = std::iter::once(&m.manifest_path)
                .chain(m.python.iter().map(|f| &f.path))
                .chain(m.data.iter().map(|f| &f.path))
                .chain(m.js.iter().map(|f| &f.path))
                .chain(m.templates.iter().map(|f| &f.path))
                .chain(m.translations.iter().map(|f| &f.path))
                .chain(m.template.iter().map(|f| &f.path));
            ModuleSeen {
                dir: m.dir.clone(),
                checked: m.checked,
                series: m.series.or(default_series),
                files: if m.checked { files.cloned().collect() } else { vec![] },
            }
        };
        Self {
            modules: modules.iter().map(read).collect(),
            has_base,
            targeted,
            unread: modules.iter().filter(|m| m.checked).filter_map(unread_in).min(),
            canonical: OnceLock::new(),
        }
    }

    /// A file of a checked module the scan could not read in full, or the module's directory when
    /// the scan keeps no such file. What the file holds is then unknown, which silences findings in
    /// the other files of every module that sees it.
    pub fn unread(&self) -> Option<&Path> {
        self.unread.as_deref()
    }

    /// Whether the scan would report a finding of `code` in `path`: the file is one a checked module
    /// reports on, the rule applies to that module's series, and the scan had what it needs. A file
    /// deleted since counts when the nearest module directory above it is a checked one. An
    /// unregistered code counts nowhere.
    pub fn covers(&self, path: &Path, code: &str) -> bool {
        let Some(rule) = RULES.iter().find(|r| r.code == code) else {
            return false;
        };
        let (dirs, files) = self.canonical.get_or_init(|| {
            let index = |paths: Vec<(&PathBuf, usize)>| {
                let canonical = paths.into_iter().filter_map(|(p, i)| Some((p.canonicalize().ok()?, i)));
                canonical.collect::<FxHashMap<_, _>>()
            };
            let dirs = self.modules.iter().enumerate().map(|(i, m)| (&m.dir, i)).collect();
            let files = self.modules.iter().enumerate();
            let files = files.flat_map(|(i, m)| m.files.iter().map(move |f| (f, i))).collect();
            (index(dirs), index(files))
        });
        let module = match path.canonicalize() {
            Ok(path) => files.get(&path),
            Err(_) if path.try_exists().is_ok_and(|exists| !exists) => {
                path.ancestors().skip(1).find_map(|a| dirs.get(&a.canonicalize().ok()?))
            }
            Err(_) => None,
        };
        let module = module.map(|&i| &self.modules[i]);
        module.is_some_and(|m| m.checked && rule.applies_to(m.series) && self.runs(rule, m.series))
    }

    /// Whether the scan had what `rule` needs in a module of `series`. Without `base` or a series, or
    /// under a target series, OD001 judges few codes, so one it no longer reports may still suppress
    /// nothing.
    fn runs(&self, rule: &Rule, series: Option<Series>) -> bool {
        if rule.code == UNUSED_SUPPRESSION {
            self.has_base && !self.targeted && series.is_some()
        } else {
            self.has_base || !rule.needs_index
        }
    }
}

/// The first file of `module` the scan could not read in full: a Python file that does not parse,
/// parses only as Python 2 or does not decode, a JavaScript file that does not parse, a data file or
/// template that does not decode or parse, or a CSV file Odoo refuses. A file the scan does not keep
/// because it does not decode, as a Python one, sets `lost_text`, so the module's directory stands
/// for it.
pub(crate) fn unread_in(module: &Module) -> Option<PathBuf> {
    let python = module.python.iter().filter(|f| f.unread()).map(|f| &f.path);
    let data = module.data.iter().filter(|f| f.unread()).map(|f| &f.path);
    let js = module.js.iter().filter(|f| f.unread()).map(|f| &f.path);
    let templates = module.templates.iter().filter(|f| f.unread()).map(|f| &f.path);
    let first = python.chain(data).chain(js).chain(templates).min().cloned();
    first.or_else(|| module.lost_text.then(|| module.dir.clone()))
}

/// The field classes the files of a module may call, by `module_field_classes`.
#[derive(Default)]
struct ScopedFieldClasses {
    /// Those of the module's scope.
    module: Digested<Classes>,
    /// Those of the module's scope widened by the addons that a group of its files, which Odoo does
    /// not load with the module, imports outside that scope.
    widened: Vec<Digested<Classes>>,
    /// By file index, the index in `widened` of the classes a file of such a group may call.
    files: FxHashMap<usize, usize>,
}

impl ScopedFieldClasses {
    /// The field classes the file at index `fi` may call.
    fn of_file(&self, fi: usize) -> &Digested<Classes> {
        self.files.get(&fi).map_or(&self.module, |&w| &self.widened[w])
    }
}

/// When Odoo imports a file of a module.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Loading {
    /// With the module.
    Module,
    /// For a test run alone, with every other test file: Odoo imports `<addon>.tests`, the folder
    /// or a root `tests.py` (18.0 `odoo/tests/loader.py:57-62`; 20.0 `:56-61`).
    Tests,
    /// On an upgrade, one script at a time by its path under `odoo.upgrade` (18.0
    /// `odoo/modules/migration.py:139-140`, `:237`; 20.0 `:140-141`, `:249`).
    Upgrade,
}

/// When Odoo imports the file at `rel`; only the top-level folders count.
pub(crate) fn loading(rel: &str) -> Loading {
    let dir = rel.split('/').next().unwrap_or_default();
    if dir == "tests" || rel == "tests.py" {
        Loading::Tests
    } else if UPGRADE_DIRS.contains(&dir) {
        Loading::Upgrade
    } else {
        Loading::Module
    }
}

/// Whether the model classes of a file of a module join its registry build, which takes
/// `module_to_models[module.name]` alone (18.0 `odoo/modules/registry.py:290`; 20.0
/// `odoo/orm/registry.py:449`). A test class exists only in a test run, an upgrade script loads
/// outside `odoo.addons` so its class joins no module's build, and examples are no module code.
pub(crate) fn builds_models(rel: &str) -> bool {
    loading(rel) == Loading::Module && rel.split('/').next() != Some("examples")
}

/// Whether the module code of `module` builds a model name at runtime, so its models and their ids
/// cannot be listed. Never for `base`: the only models it builds at runtime are the custom ones
/// `BuiltModels::custom` reads, `x_` names that get no XML id of `base` (18.0
/// `odoo/addons/base/models/ir_model.py:279`, `:494-500`, `:463-473`, `:482-483`).
pub(crate) fn names_models_at_runtime(module: &Module) -> bool {
    module.name != "base"
        && module
            .python
            .iter()
            .any(|f| builds_models(&f.rel) && f.facts.dynamic_models)
}

/// Whether the module code of `module` builds `model` at runtime by a whole name it spells or by a
/// start that holds a dot, the names `BuiltModels::of_scope` takes from a module other than the one
/// it reads the scope of. Never for `base`, as for `names_models_at_runtime`.
pub(crate) fn builds_model_name(module: &Module, model: &str) -> bool {
    let fits = |f: &SourceFile<PyFacts>| {
        let starts = f.facts.built_model_starts.iter().filter(|s| s.contains('.'));
        f.facts.built_model_names.iter().any(|n| n == model)
            || starts.into_iter().any(|s| model.starts_with(s.as_str()))
    };
    module.name != "base" && module.python.iter().any(|f| builds_models(&f.rel) && fits(f))
}

/// The files of `module` that Odoo imports together and not with the module, by file index: its
/// test files as one group, and each upgrade script alone.
fn unloaded_groups(module: &Module) -> Vec<Vec<(usize, &SourceFile<PyFacts>)>> {
    let files = module.python.iter().enumerate();
    let (tests, upgrades): (Vec<_>, Vec<_>) = files
        .filter(|(_, f)| loading(&f.rel) != Loading::Module)
        .partition(|(_, f)| loading(&f.rel) == Loading::Tests);
    let upgrades = upgrades.into_iter().map(|file| vec![file]);
    [tests].into_iter().chain(upgrades).collect()
}

/// What `module_field_classes` works out the scope of each module from.
struct FieldScope<'a> {
    modules: &'a [Module],
    by_name: FxHashMap<&'a str, usize>,
    always: Vec<bool>,
    /// The field classes of every module of the scan.
    all: python::FieldClasses,
    series: Option<Series>,
}

impl FieldScope<'_> {
    /// Whether `file` calls a field class of the scan.
    fn calls(&self, file: &SourceFile<PyFacts>) -> bool {
        file.facts.attr_calls.iter().any(|name| self.all.contains_key(name))
    }

    /// The scope of `seeds`, and the field classes it defines.
    fn classes(&self, seeds: impl IntoIterator<Item = usize>) -> (Vec<bool>, python::FieldClasses) {
        let scope = index::scope_of(self.modules, &self.by_name, &self.always, seeds, self.series);
        let in_scope = self.modules.iter().zip(&scope).filter_map(|(m, &s)| s.then_some(m));
        let classes = python::field_classes(in_scope.flat_map(|m| &m.python).map(|f| &f.facts));
        (scope, classes)
    }

    /// The field classes the files of the module at `mi` may call.
    fn of_module(&self, mi: usize, module: &Module) -> ScopedFieldClasses {
        if !module.python.iter().any(|f| self.calls(f)) {
            return ScopedFieldClasses::default();
        }
        let loaded = module.python.iter().filter(|f| loading(&f.rel) == Loading::Module);
        let seeds: Vec<usize> = loaded
            .flat_map(|f| imported_modules(f, &self.by_name))
            .chain([mi])
            .collect();
        let (scope, classes) = self.classes(seeds.iter().copied());
        let mut scoped = ScopedFieldClasses {
            module: Digested::new(Classes(classes)),
            ..ScopedFieldClasses::default()
        };
        for group in unloaded_groups(module) {
            let callers = group.iter().filter(|(_, f)| self.calls(f)).map(|&(fi, _)| fi);
            let callers: Vec<usize> = callers.collect();
            let imported = group.iter().flat_map(|(_, f)| imported_modules(f, &self.by_name));
            let imported: Vec<usize> = imported.collect();
            if callers.is_empty() || imported.iter().all(|&a| scope[a]) {
                continue;
            }
            let widened = self.classes(seeds.iter().copied().chain(imported)).1;
            let slot = scoped.widened.len();
            scoped.files.extend(callers.into_iter().map(|fi| (fi, slot)));
            scoped.widened.push(Digested::new(Classes(widened)));
        }
        scoped
    }
}

/// The field classes each module may call, those its scope defines, bases included. The scope is
/// that of `Index::scope`, seeded with the addons the module's files that load with it import by
/// path too, so a same-named class outside it does not count (OD210's page). The test files, and
/// each upgrade script alone, widen that scope by their own imports for themselves. A module that
/// calls none of the scan's field classes gets none, without its scope being worked out.
fn module_field_classes(modules: &[Module], series: Option<Series>) -> Vec<ScopedFieldClasses> {
    let by_name: FxHashMap<&str, usize> = modules.iter().enumerate().map(|(i, m)| (m.name.as_str(), i)).collect();
    let ctx = FieldScope {
        modules,
        always: index::always_installed(modules, &by_name, series),
        by_name,
        all: python::field_classes(modules.iter().flat_map(|m| &m.python).map(|f| &f.facts)),
        series,
    };
    modules
        .par_iter()
        .enumerate()
        .map(|(mi, m)| ctx.of_module(mi, m))
        .collect()
}

/// The indexes of the modules of `by_name` that `file` imports by path.
fn imported_modules<'a>(
    file: &'a SourceFile<PyFacts>,
    by_name: &'a FxHashMap<&str, usize>,
) -> impl Iterator<Item = usize> + 'a {
    let rel = file.rel.as_str();
    let facts = file.facts.imports.iter().flat_map(|i| &i.list);
    let addons = facts.flat_map(move |fact| imports::imported_addons(rel, fact));
    addons.filter_map(|addon| by_name.get(addon.as_str()).copied())
}

/// Reads again the files the first pass could not read whole: those whose class attributes call
/// a field class `known` gives the file, which the first pass takes for a method, and those with a
/// route that inherits from a controller of the scan.
fn read_again(
    module: &mut Module,
    default_series: Option<Series>,
    known: &ScopedFieldClasses,
    routes: &Digested<routing::Table>,
    taint: &TaintTable,
    pack: &Pack,
) {
    let series = module.series.or(default_series);
    let addon = module.name.as_str();
    module.python.par_iter_mut().enumerate().for_each(|(fi, file)| {
        let known = known.of_file(fi);
        let calls_fields = file
            .facts
            .attr_calls
            .iter()
            .any(|name| known.value.0.contains_key(name));
        if !(calls_fields || file.facts.inherits_routes) {
            return;
        }
        let input = PythonAgainInput {
            rel: &file.rel,
            series,
            taint,
            addon,
            known: calls_fields.then_some(known),
            routes,
        };
        let bytes = std::fs::read(&file.path).ok();
        if let Some(facts) = bytes.and_then(|bytes| pack.read(&input, &file.path, &bytes)) {
            file.facts = facts;
        }
    });
}

/// Fills `Module::named_elsewhere` from the paths the Python of each module names.
fn fill_named_elsewhere(modules: &mut [Module]) {
    let by_name: FxHashMap<&str, usize> = modules.iter().enumerate().map(|(i, m)| (m.name.as_str(), i)).collect();
    let mut named: Vec<(usize, String)> = vec![];
    for (mi, module) in modules.iter().enumerate() {
        let paths = module.code().flat_map(|f| &f.facts.path_mentions);
        for (owner, rel) in paths.filter_map(|path| path.split_once('/')) {
            if let Some(&oi) = by_name.get(owner).filter(|&&oi| oi != mi) {
                named.push((oi, rel.to_owned()));
            }
        }
    }
    for (oi, rel) in named {
        modules[oi].named_elsewhere.insert(rel);
    }
}

/// Module directories by name, with whether each is checked, keeping the first of each name.
fn candidates(paths: &[PathBuf], addons_paths: &[PathBuf]) -> Vec<(String, PathBuf, bool)> {
    let mut seen = FxHashSet::default();
    // Checked modules come first, so they shadow a same-named module on the addons path.
    let checked = paths.iter().flat_map(|p| modules_under(p)).map(|dir| (dir, true));
    let indexed = addons_paths
        .iter()
        .flat_map(|p| modules_in_addons_path(p))
        .map(|dir| (dir, false));
    let mut chosen = vec![];
    for (dir, checked) in checked.chain(indexed) {
        let Some(name) = dir
            .canonicalize()
            .ok()
            .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
        else {
            continue;
        };
        if seen.insert(name.clone()) {
            chosen.push((name, dir, checked));
        }
    }
    chosen
}

/// The module in `dir`, or why it is not read: odooscan rejects its manifest, or the module is not
/// installable. None when the manifest cannot be read at all. A checked module takes `target` for
/// its series, an indexed one keeps its manifest's, and either falls back to `default_series`.
fn read_module(
    name: String,
    dir: PathBuf,
    checked: bool,
    target: Option<Series>,
    default_series: Option<Series>,
    pack: &Pack,
) -> Option<Result<Module, Unread>> {
    let manifest_path = manifest_in(&dir)?;
    let bytes = std::fs::read(&manifest_path).ok()?;
    let target = target.filter(|_| checked);
    let input = ManifestInput {
        rel: &relative(&dir, &manifest_path),
        target,
        default_series,
    };
    let manifest = match pack.try_read(&input, &manifest_path, &bytes) {
        Ok(manifest) => manifest,
        Err(rejection) => {
            return Some(Err(Unread::Rejected(Rejected {
                name,
                path: manifest_path,
                checked,
                bytes,
                rejection,
            })));
        }
    };
    if !manifest.installable {
        return Some(Err(Unread::Uninstallable(name)));
    }
    Some(Ok(Module {
        series: target.or(manifest.series()),
        name,
        dir,
        manifest_path,
        manifest,
        checked,
        python: vec![],
        data: vec![],
        js: vec![],
        templates: vec![],
        translations: vec![],
        template: None,
        sql_views: vec![],
        static_assets: vec![],
        outside_assets: vec![],
        lost_text: false,
        unread_text: false,
        lost_mentions: vec![],
        lost_renames: vec![],
        words: Words::default(),
        named_elsewhere: FxHashSet::default(),
    }))
}

/// Each file the manifest loads in `series` by its first load position, where a reference to an
/// id it defines can first fail; Odoo loads a file again at each later place it is listed.
fn ranks(manifest: &Manifest, series: Option<Series>) -> FxHashMap<String, usize> {
    let mut ranks = FxHashMap::default();
    for (i, file) in manifest.loaded_files(series).enumerate() {
        ranks.entry(normalize(file)).or_insert(i);
    }
    ranks
}

/// What the scan lost of the text of some files that may name a method.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Loss {
    /// One does not decode or cannot be read.
    text: bool,
    /// One cannot be read at all.
    unread: bool,
    /// The hook names of those that do not decode, as `Loss::undecoded` reads them.
    mentions: Vec<Mentions>,
    /// What `Module::lost_renames` takes from them.
    #[serde(with = "stored::List::<Methods>")]
    renames: Vec<Known>,
}

impl Loss {
    fn unread() -> Self {
        Self {
            text: true,
            unread: true,
            ..Self::default()
        }
    }

    /// `unread` of a Python file, which may bind any name.
    fn unread_python() -> Self {
        Self {
            renames: python::RENAMED_METHODS.to_vec(),
            ..Self::unread()
        }
    }

    /// A file that does not decode, read as `lossy_text` reads it, which keeps every ASCII byte, so
    /// every hook name, in place.
    fn undecoded(bytes: &[u8]) -> Self {
        Self {
            text: true,
            mentions: vec![Mentions::scan(&lossy_text(bytes))],
            ..Self::default()
        }
    }

    /// `undecoded` of a Python file, whose ASCII bytes keep every name it may bind.
    fn undecoded_python(bytes: &[u8]) -> Self {
        Self {
            renames: python::spelled_renames(&lossy_text(bytes)),
            ..Self::undecoded(bytes)
        }
    }

    fn add(&mut self, other: Self) {
        self.text |= other.text;
        self.unread |= other.unread;
        self.mentions.extend(other.mentions);
        self.renames.extend(other.renames);
    }

    fn into_module(mut self, module: &mut Module) {
        module.lost_text |= self.text;
        module.unread_text |= self.unread;
        module.lost_mentions.extend(self.mentions);
        self.renames.sort_unstable();
        self.renames.dedup();
        module.lost_renames.extend(self.renames);
    }
}

/// What the scan reads of one file, by its input and bytes alone. It holds no path, rank or demo flag,
/// which `at` adds.
#[derive(Debug, Serialize, Deserialize)]
struct FileRead<T> {
    /// None for a file the scan does not keep.
    facts: Option<T>,
    suppressions: Suppressions,
    mentions: Mentions,
    words: Words,
    loss: Loss,
}

impl<T> FileRead<T> {
    /// A file that decodes as `text`. Only a checked module needs its suppressions and its words.
    fn decoded(text: &str, checked: bool, facts: T) -> Self {
        let checked = checked.then_some(text);
        Self {
            facts: Some(facts),
            suppressions: checked.map(Suppressions::parse).unwrap_or_default(),
            mentions: Mentions::scan(text),
            words: checked.map(Words::scan).unwrap_or_default(),
            loss: Loss::default(),
        }
    }

    /// A file Odoo refuses to decode, read for the suppressions of its text with each byte that is
    /// not UTF-8 replaced.
    fn refused(bytes: &[u8], checked: bool, facts: T, loss: Loss) -> Self {
        Self {
            words: Words::default(),
            loss,
            ..Self::decoded(&String::from_utf8_lossy(bytes), checked, facts)
        }
    }

    /// Any other file that does not decode, with the facts the scan keeps of it.
    fn lost(facts: Option<T>, loss: Loss) -> Self {
        Self {
            facts,
            suppressions: Suppressions::default(),
            mentions: Mentions::default(),
            words: Words::default(),
            loss,
        }
    }

    /// The file in its place in the module, what of its text is lost, and its words.
    fn at(self, path: PathBuf, rel: String, rank: Option<usize>, demo: bool) -> (Option<SourceFile<T>>, Loss, Words) {
        let file = self.facts.map(|facts| SourceFile {
            path,
            rel,
            rank,
            demo,
            facts,
            suppressions: self.suppressions,
            mentions: self.mentions,
        });
        (file, self.loss, self.words)
    }
}

/// A module's manifest, read for the module.
#[derive(Serialize)]
struct ManifestInput<'a> {
    rel: &'a str,
    /// The target series of the scan, for a checked module alone.
    target: Option<Series>,
    default_series: Option<Series>,
}

impl Input for ManifestInput<'_> {
    const KIND: &str = "manifest";

    type Read = Result<Manifest, Rejection>;

    fn read(&self, bytes: &[u8]) -> Self::Read {
        manifest::read(bytes, |own| self.target.or(own).or(self.default_series))
    }
}

/// A rejected manifest, read again as the Odoo of `series` takes it.
#[derive(Serialize)]
struct ManifestAgainInput<'a> {
    rel: &'a str,
    series: Option<Series>,
}

impl Input for ManifestAgainInput<'_> {
    const KIND: &str = "manifest again";

    type Read = Taken;

    fn read(&self, bytes: &[u8]) -> Self::Read {
        manifest::taken_as(bytes, self.series)
    }
}

/// A Python file, the manifest among them.
#[derive(Serialize)]
struct PythonInput<'a> {
    rel: &'a str,
    series: Option<Series>,
    taint: &'a TaintTable,
    checked: bool,
    /// It is the module's manifest, which Odoo may decode where it refuses other Python.
    manifest: bool,
}

impl Input for PythonInput<'_> {
    const KIND: &str = "python";

    type Read = FileRead<PyFacts>;

    /// A file that does not decode is kept only when Odoo refuses it, for the OD000 it gets where Odoo
    /// stops.
    fn read(&self, bytes: &[u8]) -> Self::Read {
        if let Ok(text) = std::str::from_utf8(bytes) {
            let unread = python::FieldClasses::default();
            let scope = routing::Scope {
                rel: self.rel,
                ..routing::Scope::default()
            };
            let facts = python::analyze_with(text, self.series, &unread, self.taint, scope);
            return FileRead::decoded(text, self.checked, facts);
        }
        let loss = if binds(self.rel) {
            Loss::undecoded_python(bytes)
        } else {
            Loss::undecoded(bytes)
        };
        let refused = if self.manifest {
            None
        } else {
            decode::python_refused(bytes)
        };
        let Some(pos) = refused else {
            return FileRead::lost(None, loss);
        };
        let facts = python::undecoded(&String::from_utf8_lossy(bytes), pos, self.series, self.taint);
        FileRead::refused(bytes, self.checked, facts, loss)
    }
}

/// A Python file of `PythonInput` that `read_again` reads with what other files define.
#[derive(Serialize)]
struct PythonAgainInput<'a> {
    rel: &'a str,
    series: Option<Series>,
    taint: &'a TaintTable,
    addon: &'a str,
    /// The field classes the file may call. None for a file read again for its routes alone, which
    /// reads no field class of its scope, as the first pass did: they also decide the groups a call
    /// outside a class attribute references.
    known: Option<&'a Digested<Classes>>,
    routes: &'a Digested<routing::Table>,
}

impl Input for PythonAgainInput<'_> {
    const KIND: &str = "python again";

    /// None for a file that does not decode.
    type Read = Option<PyFacts>;

    fn read(&self, bytes: &[u8]) -> Self::Read {
        let text = std::str::from_utf8(bytes).ok()?;
        let unread = python::FieldClasses::default();
        let known = self.known.map_or(&unread, |known| &known.value.0);
        let scope = routing::Scope {
            table: &self.routes.value,
            addon: self.addon,
            rel: self.rel,
        };
        Some(python::analyze_with(text, self.series, known, self.taint, scope))
    }
}

/// Field classes, written sorted as `routing::Table` is.
#[derive(Default)]
struct Classes(python::FieldClasses);

impl Serialize for Classes {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.0.iter().collect::<BTreeMap<_, _>>().serialize(s)
    }
}

/// A value the inputs of many files refer to. It is written as the digest of all it writes itself,
/// made once, so that not each of their keys writes it whole.
#[derive(Default)]
struct Digested<T> {
    value: T,
    /// None for a value that cannot be written, so that no input that refers to it can be either.
    digest: OnceLock<Option<Digest>>,
}

impl<T> Digested<T> {
    fn new(value: T) -> Self {
        Self {
            value,
            digest: OnceLock::new(),
        }
    }
}

impl<T: Serialize> Serialize for Digested<T> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let write = || Some(digest(&[&postcard::to_stdvec(&self.value).ok()?]));
        let digest = self.digest.get_or_init(write).as_ref();
        digest.ok_or_else(|| S::Error::custom("unwritable"))?.serialize(s)
    }
}

/// An XML or CSV file outside `static/`.
#[derive(Serialize)]
struct DataInput<'a> {
    rel: &'a str,
    series: Option<Series>,
    /// `ModuleContext::database`.
    database: Option<Series>,
    /// The manifest loads the file.
    ranked: bool,
    checked: bool,
}

impl Input for DataInput<'_> {
    const KIND: &str = "data";

    type Read = FileRead<DataFacts>;

    /// A file that does not decode stays, since what it may define matters to the rules, with OD000
    /// where Odoo stops when it refuses the file; one that decodes but does not parse keeps its text.
    fn read(&self, bytes: &[u8]) -> Self::Read {
        if let Some(text) = self.decoded(bytes) {
            return FileRead::decoded(&text, self.checked, self.facts(&text, bytes));
        }
        let loss = Loss::undecoded(bytes);
        let Some(pos) = self.refused(bytes) else {
            let unreadable = DataFacts {
                unreadable: true,
                ..DataFacts::default()
            };
            return FileRead::lost(Some(unreadable), loss);
        };
        let facts = if self.xml() {
            xml::undecoded(pos)
        } else {
            csvdata::undecoded(pos)
        };
        FileRead::refused(bytes, self.checked, facts, loss)
    }
}

impl DataInput<'_> {
    fn xml(&self) -> bool {
        self.rel.ends_with(".xml")
    }

    /// An XML file in the encoding it declares, a CSV as the series reads it.
    fn decoded<'b>(&self, bytes: &'b [u8]) -> Option<Cow<'b, str>> {
        if self.xml() {
            decode::xml_text(bytes)
        } else {
            decode::csv_text(bytes, self.series)
        }
    }

    /// Where Odoo stops decoding `bytes`, in a file the manifest loads.
    fn refused(&self, bytes: &[u8]) -> Option<Pos> {
        if !self.ranked {
            None
        } else if self.xml() {
            decode::xml_refused(bytes)
        } else if decode::csv_strict(self.series) {
            decode::invalid_utf8(bytes)
        } else {
            None
        }
    }

    /// The facts of a file that decodes. A CSV the manifest loads is read as Odoo's import reads it
    /// from 11.0, which refuses what the series before leave to the reader, with the line breaks of
    /// every series the module may target.
    fn facts(&self, text: &str, bytes: &[u8]) -> DataFacts {
        if self.xml() {
            let mut facts = xml::analyze_on(text, self.series, self.database);
            if text.as_bytes() != bytes {
                facts.drop_fixes();
            }
            return facts;
        }
        let lines = if self.ranked && decode::csv_strict(self.series) {
            csvdata::LineBreaks::of(self.series)
        } else {
            &[]
        };
        csvdata::analyze_on(text, &loads_into(Path::new(self.rel)), lines, self.database)
    }
}

/// A script under `static/src` or `static/tests`.
#[derive(Serialize)]
struct ScriptInput<'a> {
    rel: &'a str,
    checked: bool,
}

impl Input for ScriptInput<'_> {
    const KIND: &str = "script";

    type Read = FileRead<JsFacts>;

    fn read(&self, bytes: &[u8]) -> Self::Read {
        let mut read = read_asset(bytes, self.checked, js::analyze, None);
        // `hook_mentions` takes no name from a test script, which runs on a mock server. Only the
        // path tells one here: the bundles that load the script are not known yet.
        if test_path(self.rel) {
            read.loss.mentions.clear();
        }
        read
    }
}

/// An XML file under `static/src`.
#[derive(Serialize)]
struct TemplateInput<'a> {
    rel: &'a str,
    checked: bool,
}

impl Input for TemplateInput<'_> {
    const KIND: &str = "template";

    type Read = FileRead<TemplateFacts>;

    fn read(&self, bytes: &[u8]) -> Self::Read {
        read_asset(bytes, self.checked, owl::analyze, Some(owl::undecoded()))
    }
}

/// A script or template by `analyze`. One that is not UTF-8 gets the facts `undecoded`, and without
/// them is not kept.
fn read_asset<T>(bytes: &[u8], checked: bool, analyze: fn(&str) -> T, undecoded: Option<T>) -> FileRead<T> {
    // Odoo decodes assets as UTF-8 whatever they declare (18.0 `odoo/addons/base/models/assetsbundle.py:776`).
    match std::str::from_utf8(bytes) {
        Ok(text) => FileRead::decoded(text, checked, analyze(text)),
        Err(_) => FileRead::lost(undecoded, Loss::undecoded(bytes)),
    }
}

/// The `<module>.pot` of a folder of catalogs, read for its messages.
#[derive(Serialize)]
struct PotInput<'a> {
    rel: &'a str,
}

impl Input for PotInput<'_> {
    const KIND: &str = "pot";

    /// None for a file that is not UTF-8.
    type Read = Option<(Vec<TemplateEntry>, Suppressions)>;

    fn read(&self, bytes: &[u8]) -> Self::Read {
        std::str::from_utf8(bytes).ok().map(po::messages)
    }
}

/// The `<module>.pot` of a folder as Odoo merges it into each `.po` file there. It is written as the
/// digest of its bytes and parsed only for a `.po` file to read, so that a scan that finds them all in
/// the cache parses neither.
struct Pot {
    bytes: Vec<u8>,
    digest: OnceLock<Digest>,
    /// None for a file that is not UTF-8.
    template: OnceLock<Option<po::Template>>,
}

impl Pot {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            digest: OnceLock::new(),
            template: OnceLock::new(),
        }
    }

    fn template(&self) -> Option<&po::Template> {
        let parse = || std::str::from_utf8(&self.bytes).ok().map(po::Template::parse);
        self.template.get_or_init(parse).as_ref()
    }
}

impl Serialize for Pot {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.digest.get_or_init(|| digest(&[&self.bytes])).serialize(s)
    }
}

/// A `.po` file.
#[derive(Serialize)]
struct PoInput<'a> {
    rel: &'a str,
    /// The template of its folder.
    pot: Option<&'a Pot>,
}

impl Input for PoInput<'_> {
    const KIND: &str = "po";

    /// None for a file that is not UTF-8.
    type Read = Option<(PoFacts, Suppressions)>;

    fn read(&self, bytes: &[u8]) -> Self::Read {
        let text = std::str::from_utf8(bytes).ok()?;
        Some(po::analyze(text, self.pot.and_then(Pot::template)))
    }
}

/// An SQL file the manifest loads.
#[derive(Serialize)]
struct SqlInput<'a> {
    rel: &'a str,
}

impl Input for SqlInput<'_> {
    const KIND: &str = "sql";

    /// The views it creates by name, none for a file that is not UTF-8.
    type Read = Vec<String>;

    fn read(&self, bytes: &[u8]) -> Self::Read {
        std::str::from_utf8(bytes).map(sql::file_views).unwrap_or_default()
    }
}

/// A file of `static_words`.
#[derive(Serialize)]
struct WordsInput<'a> {
    rel: &'a str,
}

impl Input for WordsInput<'_> {
    const KIND: &str = "words";

    type Read = Words;

    fn read(&self, bytes: &[u8]) -> Self::Read {
        Words::scan(&String::from_utf8_lossy(bytes))
    }
}

/// What the inputs of the Python and data files of a module are filled from.
struct ModuleContext<'a> {
    dir: &'a Path,
    manifest: &'a Path,
    ranks: FxHashMap<String, usize>,
    data_entries: usize,
    series: Option<Series>,
    /// The series of the database: that of a checked module, and for an indexed one the newest a
    /// checked module runs on. Odoo installs a module that names an older series than its own
    /// through saas~16.2 (`653ec8cf60fd`).
    database: Option<Series>,
    checked: bool,
    taint: &'a TaintTable,
    pack: &'a Pack,
}

/// A Python file on the left, a data file on the right.
type ParsedFile = Result<SourceFile<PyFacts>, SourceFile<DataFacts>>;

impl ModuleContext<'_> {
    /// Reads `path`, none when it cannot be read or is Python that does not decode and that Odoo does
    /// not refuse, what of its text is lost, and its words in a checked module.
    fn file(&self, path: PathBuf) -> (Option<ParsedFile>, Loss, Words) {
        let rel = relative(self.dir, &path);
        let python = path.extension().is_some_and(|e| e == "py");
        let Ok(bytes) = std::fs::read(&path) else {
            let loss = if python && binds(&rel) {
                Loss::unread_python()
            } else {
                Loss::unread()
            };
            return (None, loss, Words::default());
        };
        let rank = self.ranks.get(&rel).copied();
        let demo = rank.is_some_and(|r| r >= self.data_entries);
        if python {
            let input = PythonInput {
                rel: &rel,
                series: self.series,
                taint: self.taint,
                checked: self.checked,
                manifest: path == self.manifest,
            };
            let (file, loss, words) = self.pack.read(&input, &path, &bytes).at(path, rel, rank, demo);
            return (file.map(Ok), loss, words);
        }
        let input = DataInput {
            rel: &rel,
            series: self.series,
            database: self.database,
            ranked: rank.is_some(),
            checked: self.checked,
        };
        let (file, loss, words) = self.pack.read(&input, &path, &bytes).at(path, rel, rank, demo);
        (file.map(Err), loss, words)
    }
}

/// Whether the Python file at `rel` may bind a method: Odoo evaluates a manifest, which binds none.
fn binds(rel: &str) -> bool {
    !MANIFESTS.contains(&rel)
}

/// The path of a file under `dir`, relative to it, as the manifest writes it.
fn relative(dir: &Path, path: &Path) -> String {
    normalize(&path.strip_prefix(dir).unwrap_or(path).to_string_lossy())
}

/// The text of `bytes` that do not decode, as UTF-16 or UTF-32 when `decode::wide_text` takes it,
/// and otherwise with each byte that is not UTF-8 replaced.
fn lossy_text(bytes: &[u8]) -> Cow<'_, str> {
    decode::wide_text(bytes).map_or_else(|| String::from_utf8_lossy(bytes), Cow::Owned)
}

/// The model a CSV at `path` loads into: `model-suffix.csv` loads into model, so one model can have
/// several files.
fn loads_into(path: &Path) -> String {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    stem.split('-').next().unwrap_or_default().to_owned()
}

/// Reads the files of `module`, `newest` being the newest series of the checked modules.
fn parse_module_files(
    module: &mut Module,
    default_series: Option<Series>,
    newest: Option<Series>,
    taint: &TaintTable,
    pack: &Pack,
) {
    let series = module.series.or(default_series);
    let checked = module.checked;
    let context = ModuleContext {
        dir: &module.dir,
        manifest: &module.manifest_path,
        ranks: ranks(&module.manifest, series),
        data_entries: module.manifest.data_entries(series),
        series,
        database: if checked { series } else { newest },
        checked,
        taint,
        pack,
    };
    let files = module_files(&module.dir);
    let parsed: Vec<_> = files.into_par_iter().map(|path| context.file(path)).collect();
    let mut words = Vec::with_capacity(parsed.len() + 2);
    let mut loss = Loss::default();
    for (file, file_loss, file_words) in parsed {
        loss.add(file_loss);
        words.push(file_words);
        match file {
            Some(Ok(py)) => module.python.push(py),
            Some(Err(data)) => module.data.push(data),
            None => {}
        }
    }
    module
        .data
        .sort_by_key(|f| (f.rank.unwrap_or(usize::MAX), f.rel.clone()));
    let script = |rel: &str, path: &Path, bytes: &[u8]| pack.read(&ScriptInput { rel, checked }, path, bytes);
    let (mut js, js_loss, js_words) = parse_static_files(&module.dir, "src", "js", script);
    // `static_words` reads the words of tests already, and a test that does not decode hides no hook
    // name, as `hook_mentions` takes no name from a test.
    let (tests, _, _) = parse_static_files(&module.dir, "tests", "js", script);
    js.extend(tests);
    module.js = js;
    let template = |rel: &str, path: &Path, bytes: &[u8]| pack.read(&TemplateInput { rel, checked }, path, bytes);
    let (templates, template_loss, template_words) = parse_static_files(&module.dir, "src", "xml", template);
    module.templates = templates;
    loss.add(js_loss);
    loss.add(template_loss);
    loss.into_module(module);
    words.extend([js_words, template_words]);
    if checked {
        words.push(static_words(&module.dir, pack));
    }
    module.words = Words::merge(&words);
    if checked {
        let (translations, template) = translations(&module.dir, &module.name, pack);
        module.translations = translations;
        module.template = template.map(|mut template| {
            mark_unread(&mut template.facts, &module.python, &module.dir, &module.name);
            template
        });
    }
    module.sql_views = sql_views(module, series, pack);
    if module.reads_static_assets() {
        module.static_assets = static_assets(&module.dir, &module.name);
        module.outside_assets = outside_assets(module);
    }
}

/// The views the SQL files that a module's manifest loads in `series` create by name.
fn sql_views(module: &Module, series: Option<Series>, pack: &Pack) -> Vec<String> {
    let files = module.manifest.sql_files(series).filter_map(|file| {
        let rel = &normalize(file);
        let path = module.dir.join(rel);
        let bytes = std::fs::read(&path).ok()?;
        Some(pack.read(&SqlInput { rel }, &path, &bytes))
    });
    files.flatten().collect()
}

/// The `.po` catalogs of the module `name` in `dir` that decode as UTF-8, each merged with the
/// `<name>.pot` of its folder as Odoo merges them, and the template of `i18n/`. Odoo names the
/// template after the module's folder (18.0 `odoo/tools/translate.py:807-809`), which `dir` does
/// not name when it is `.`. Their words name no hook, so they add none.
fn translations(
    dir: &Path,
    name: &str,
    pack: &Pack,
) -> (Vec<SourceFile<PoFacts>>, Option<SourceFile<Vec<TemplateEntry>>>) {
    let read: Vec<_> = ["i18n", "i18n_extra"]
        .par_iter()
        .map(|&folder| {
            let messages = folder == "i18n";
            let folder = dir.join(folder);
            let path = folder.join(format!("{name}.pot"));
            let pot = std::fs::read(&path).ok().map(Pot::new);
            let catalogs = catalogs(dir, &folder, pot.as_ref(), pack);
            if pot.as_ref().is_some_and(|pot| pot.template.get().is_some()) {
                pack.note_parsed(&path);
            }
            let pot = pot.filter(|_| messages);
            (catalogs, pot.and_then(|pot| template(dir, path, &pot.bytes, pack)))
        })
        .collect();
    let mut files = vec![];
    let mut template = None;
    for (catalogs, pot) in read {
        files.extend(catalogs);
        template = template.or(pot);
    }
    files.sort_by(|a, b| a.rel.cmp(&b.rel));
    (files, template)
}

/// The messages of the template at `path` of the module in `dir`, none for one that is not UTF-8.
fn template(dir: &Path, path: PathBuf, bytes: &[u8], pack: &Pack) -> Option<SourceFile<Vec<TemplateEntry>>> {
    let rel = relative(dir, &path);
    let (facts, suppressions) = pack.read(&PotInput { rel: &rel }, &path, bytes)?;
    Some(catalog(path, rel, facts, suppressions))
}

/// The `.po` files directly in `folder` of the module in `dir`, merged with `pot`.
fn catalogs(dir: &Path, folder: &Path, pot: Option<&Pot>, pack: &Pack) -> Vec<SourceFile<PoFacts>> {
    let paths = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "po"));
    paths
        .filter_map(|path| {
            let rel = relative(dir, &path);
            let bytes = std::fs::read(&path).ok()?;
            let (facts, suppressions) = pack.read(&PoInput { rel: &rel, pot }, &path, &bytes)?;
            Some(catalog(path, rel, facts, suppressions))
        })
        .collect()
}

/// A catalog or template, whose words name no hook.
fn catalog<T>(path: PathBuf, rel: String, facts: T, suppressions: Suppressions) -> SourceFile<T> {
    SourceFile {
        path,
        rel,
        rank: None,
        demo: false,
        facts,
        suppressions,
        mentions: Mentions::default(),
    }
}

/// Marks each entry of the template of the module `name` in `dir` with a reference to one of its
/// `.py` files that exists outside `python`: one under `static/`, in a nested module, ignored by
/// git, or not UTF-8. Odoo's export reads every `.py` file of the module (18.0
/// `odoo/tools/translate.py:1443-1447`), so such a file may hold the message.
fn mark_unread(entries: &mut [TemplateEntry], python: &[SourceFile<PyFacts>], dir: &Path, name: &str) {
    let read: FxHashSet<&str> = python.iter().map(|f| f.rel.as_str()).collect();
    let prefix = format!("code:addons/{name}/");
    for entry in entries {
        entry.unread = entry.references.iter().any(|reference| {
            let Some(rel) = reference.strip_prefix(&prefix).map(po::reference_path) else {
                return false;
            };
            rel.ends_with(".py") && !read.contains(rel) && dir.join(rel).is_file()
        });
    }
}

/// The files of `extension` under `static/<folder>` as `read` gives them, what of their text is lost,
/// and their words.
fn parse_static_files<T: Send>(
    dir: &Path,
    folder: &str,
    extension: &str,
    read: impl Fn(&str, &Path, &[u8]) -> FileRead<T> + Sync,
) -> (Vec<SourceFile<T>>, Loss, Words) {
    let paths = static_files(dir, folder, extension);
    let read: Vec<_> = paths
        .into_par_iter()
        .map(|path| static_file(dir, path, &read))
        .collect();
    let mut files = Vec::with_capacity(read.len());
    let mut loss = Loss::default();
    let mut words = Vec::with_capacity(read.len());
    for (file, file_loss, file_words) in read {
        files.extend(file);
        loss.add(file_loss);
        words.push(file_words);
    }
    files.sort_by(|a, b| a.rel.cmp(&b.rel));
    (files, loss, Words::merge(&words))
}

/// A file of `parse_static_files`, none when it cannot be read or `read` keeps none, what of its text
/// is lost, and its words.
fn static_file<T>(
    dir: &Path,
    path: PathBuf,
    read: impl Fn(&str, &Path, &[u8]) -> FileRead<T>,
) -> (Option<SourceFile<T>>, Loss, Words) {
    let Ok(bytes) = std::fs::read(&path) else {
        return (None, Loss::unread(), Words::default());
    };
    let rel = relative(dir, &path);
    read(&rel, &path, &bytes).at(path, rel, None, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::key;
    use crate::stored::tests::{assert_kept, assert_table};

    #[test]
    fn only_module_code_builds_models() {
        assert!(builds_models("models/a.py"));
        assert!(builds_models("a.py"));
        assert!(builds_models("models/examples/a.py"));
        assert!(!builds_models("tests/common.py"));
        assert!(!builds_models("tests.py"));
        assert!(builds_models("models/tests.py"));
        assert!(!builds_models("examples/a.py"));
        assert!(!builds_models("migrations/18.0.1.0.0/pre-a.py"));
        assert!(!builds_models("upgrades/18.0.1.0.0/post-a.py"));
    }

    #[test]
    fn a_file_is_a_test_under_static_tests_or_a_tests_folder_under_static_src() {
        let file = |rel: &str| SourceFile {
            path: PathBuf::new(),
            rel: rel.to_owned(),
            rank: None,
            demo: false,
            facts: (),
            suppressions: Suppressions::default(),
            mentions: Mentions::default(),
        };
        for rel in [
            "static/tests/a.js",
            "static/src/tests/a.js",
            "static/src/c/x/tests/a.js",
        ] {
            assert!(file(rel).in_tests(), "{rel}");
        }
        for rel in [
            "static/src/js/tests.js",
            "static/src/tests_shared/a.js",
            "static/src/e/test/a.js",
        ] {
            assert!(!file(rel).in_tests(), "{rel}");
        }
    }

    #[test]
    fn a_read_file_reads_back_as_written() {
        let python = |rel: &str, bytes: &[u8]| {
            let input = PythonInput {
                rel,
                series: None,
                taint: &TaintTable::default(),
                checked: true,
                manifest: false,
            };
            let read = input.read(bytes);
            assert_kept(Path::new(rel), &read);
            read
        };
        let read = python(
            "a.py",
            b"class A:\n    def flush(self):  # odooscan: ignore\n        pass\n",
        );
        assert!(read.facts.is_some() && read.words.iter().any(|w| w == "flush"));
        let lost = python("b.py", b"# -*- coding: latin-1 -*-\nflush = '_compute_a'  # \xe9\n");
        assert!(lost.facts.is_none() && lost.loss.text && !lost.loss.unread);
        assert_eq!(lost.loss.renames, ["flush"]);
        assert_eq!(lost.loss.mentions[0].names, ["_compute_a"]);
        let refused = python("c.py", b"flush = '\xe9'  # odooscan: ignore\n");
        assert_eq!(refused.facts.unwrap().diags[0].code, "OD000");
        assert_eq!(refused.loss.renames, ["flush"]);
        assert_table::<Methods, _>("renames", |w| Loss {
            renames: vec![w],
            ..Loss::default()
        });
    }

    fn bytes_of(input: &impl Input) -> Vec<u8> {
        postcard::to_stdvec(input).unwrap()
    }

    fn again<'a>(
        taint: &'a TaintTable,
        known: Option<&'a Digested<Classes>>,
        routes: &'a Digested<routing::Table>,
    ) -> PythonAgainInput<'a> {
        PythonAgainInput {
            rel: "a.py",
            series: None,
            taint,
            addon: "own",
            known,
            routes,
        }
    }

    fn field_kind(ftype: &str) -> python::FieldKind {
        python::FieldKind {
            ftype: ftype.to_owned(),
            own_init: false,
            ancestors: std::collections::BTreeSet::new(),
        }
    }

    /// Field classes of these names, each with its type.
    fn classes(kinds: &[(&str, &str)]) -> Digested<Classes> {
        let kinds = kinds.iter().map(|&(name, ftype)| (name.to_owned(), field_kind(ftype)));
        Digested::new(Classes(kinds.collect()))
    }

    #[test]
    fn an_input_is_written_alike_however_its_maps_were_filled() {
        let names: Vec<String> = (0..40).map(|n| format!("n{n}")).collect();
        let facts = python::analyze("class A(Controller):\n    pass\n", None);
        let taint = TaintTable::default();
        let known = |names: &[String]| classes(&names.iter().map(|n| (n.as_str(), n.as_str())).collect::<Vec<_>>());
        let routes = |names: &[String]| {
            let files = names.iter().flat_map(|addon| names.iter().map(move |rel| (addon, rel)));
            let files = files.map(|(addon, rel)| (addon.as_str(), rel.as_str(), &facts));
            Digested::new(routing::Table::of(files))
        };
        let turned: Vec<String> = names.iter().rev().cloned().collect();
        let [one, other] = [&names, &turned].map(|names| (known(names), routes(names)));
        let orders = |(known, routes): &(Digested<Classes>, Digested<routing::Table>)| {
            let owned = |keys: &mut dyn Iterator<Item = &str>| keys.map(str::to_owned).collect::<Vec<_>>();
            [
                ("known", owned(&mut known.value.0.keys().map(String::as_str))),
                ("addons", owned(&mut routes.value.addons())),
                ("files", owned(&mut routes.value.module("n0").map(|class| class.rel))),
            ]
        };
        for (one, other) in orders(&one).iter().zip(&orders(&other)) {
            assert_ne!(
                one, other,
                "the maps must differ in order for this test to hold anything"
            );
        }
        let written = |(known, routes): &(Digested<Classes>, Digested<routing::Table>)| {
            bytes_of(&again(&taint, Some(known), routes))
        };
        assert_eq!(written(&one), written(&other));
    }

    #[test]
    fn an_input_is_written_with_what_it_refers_to() {
        let pots = ["", "msgid \"a\"\nmsgstr \"\"\n"].map(|text| Pot::new(text.into()));
        let pots = [None].into_iter().chain(pots.iter().map(Some));
        let rel = "i18n/fr.po";
        let mut written: Vec<Vec<u8>> = pots.map(|pot| bytes_of(&PoInput { rel, pot })).collect();
        let sources = |patterns: &[&str]| {
            let mut table = TaintTable::default();
            patterns.iter().for_each(|p| table.source(p).unwrap());
            table
        };
        let mut sanitizer = TaintTable::default();
        sanitizer.sanitizer("a.b").unwrap();
        let tables = [
            sources(&[]),
            sources(&["a.b"]),
            sources(&["a.b", "c.d"]),
            sources(&["c.d", "a.b"]),
            sanitizer,
        ];
        let [a, b] = ["A", "B"].map(|class| {
            let text = format!("class {class}(Controller):\n    pass\n");
            python::analyze(&text, None)
        });
        let routed = |files: &[(&str, &str, &PyFacts)]| Digested::new(routing::Table::of(files.iter().copied()));
        let none = Digested::default();
        // Each entry of a map counts, in a map of more than one too.
        let routes = [
            routed(&[("own", "a.py", &a)]),
            routed(&[("own", "a.py", &b)]),
            routed(&[("own", "a.py", &a), ("own", "b.py", &a)]),
            routed(&[("own", "a.py", &a), ("own", "b.py", &b)]),
            routed(&[("own", "a.py", &a), ("own", "c.py", &b)]),
            routed(&[("own", "a.py", &a), ("other", "b.py", &b)]),
        ];
        let known = [
            classes(&[]),
            classes(&[("T", "Char")]),
            classes(&[("T", "Text")]),
            classes(&[("T", "Char"), ("U", "Char")]),
            classes(&[("T", "Char"), ("U", "Text")]),
            classes(&[("T", "Char"), ("V", "Text")]),
        ];
        let [plain, ..] = &tables;
        written.extend(tables.iter().map(|taint| bytes_of(&again(taint, None, &none))));
        written.extend(routes.iter().map(|routes| bytes_of(&again(plain, None, routes))));
        written.extend(known.iter().map(|known| bytes_of(&again(plain, Some(known), &none))));
        let distinct: FxHashSet<&Vec<u8>> = written.iter().collect();
        assert_eq!(distinct.len(), written.len());
    }

    /// Each input differs from the first of its type in one field, so each field and the type must reach
    /// the key. Some can give no other facts by themselves, or also name the pack: the key holds them
    /// all, so that none has to be argued for.
    #[test]
    fn no_two_inputs_share_a_key() {
        let rel = "a";
        let [old, new] = ["17.0", "18.0"].map(Series::parse);
        let (plain, mut rows) = (TaintTable::default(), TaintTable::default());
        rows.source("a.b").unwrap();
        let facts = python::analyze("class A(Controller):\n    pass\n", None);
        let (none, routes) = (
            Digested::default(),
            Digested::new(routing::Table::of([("own", "a.py", &facts)].into_iter())),
        );
        let known = classes(&[("T", "Char")]);
        let pots = ["a", "b"].map(|text| Pot::new(text.into()));
        let mut keys = vec![];
        let manifest = |rel, target, default_series| {
            let input = ManifestInput {
                rel,
                target,
                default_series,
            };
            key(&input, b"")
        };
        keys.extend([
            manifest(rel, None, None),
            manifest("b", None, None),
            manifest(rel, old, None),
            manifest(rel, None, old),
        ]);
        let manifest_again = |rel, series| key(&ManifestAgainInput { rel, series }, b"");
        keys.extend([
            manifest_again(rel, None),
            manifest_again("b", None),
            manifest_again(rel, old),
        ]);
        let python = |rel, series, taint, checked, manifest| {
            let input = PythonInput {
                rel,
                series,
                taint,
                checked,
                manifest,
            };
            key(&input, b"")
        };
        keys.extend([
            python(rel, old, &plain, false, false),
            python("b", old, &plain, false, false),
            python(rel, new, &plain, false, false),
            python(rel, old, &rows, false, false),
            python(rel, old, &plain, true, false),
            python(rel, old, &plain, false, true),
        ]);
        let python_again = |rel, series, taint, addon, known, routes| {
            let input = PythonAgainInput {
                rel,
                series,
                taint,
                addon,
                known,
                routes,
            };
            key(&input, b"")
        };
        keys.extend([
            python_again(rel, old, &plain, "own", None, &none),
            python_again("b", old, &plain, "own", None, &none),
            python_again(rel, new, &plain, "own", None, &none),
            python_again(rel, old, &rows, "own", None, &none),
            python_again(rel, old, &plain, "other", None, &none),
            python_again(rel, old, &plain, "own", Some(&known), &none),
            python_again(rel, old, &plain, "own", None, &routes),
        ]);
        let data = |rel, series, database, ranked, checked| {
            let input = DataInput {
                rel,
                series,
                database,
                ranked,
                checked,
            };
            key(&input, b"")
        };
        keys.extend([
            data(rel, old, old, false, false),
            data("b", old, old, false, false),
            data(rel, new, old, false, false),
            data(rel, old, new, false, false),
            data(rel, old, old, true, false),
            data(rel, old, old, false, true),
        ]);
        let script = |rel, checked| key(&ScriptInput { rel, checked }, b"");
        keys.extend([script(rel, false), script("b", false), script(rel, true)]);
        let template = |rel, checked| key(&TemplateInput { rel, checked }, b"");
        keys.extend([template(rel, false), template("b", false), template(rel, true)]);
        let po = |rel, pot| key(&PoInput { rel, pot }, b"");
        let [a, b] = pots.each_ref().map(Some);
        keys.extend([po(rel, None), po("b", None), po(rel, a), po(rel, b)]);
        for rel in [rel, "b"] {
            keys.extend([
                key(&PotInput { rel }, b""),
                key(&SqlInput { rel }, b""),
                key(&WordsInput { rel }, b""),
            ]);
        }
        keys.push(key(&WordsInput { rel }, b"b"));
        let distinct: FxHashSet<_> = keys.iter().flatten().collect();
        assert_eq!(distinct.len(), keys.len());
    }

    /// Two types with other fields may be written alike too, so each needs a kind of its own.
    #[test]
    fn each_input_has_a_kind_of_its_own() {
        let source = include_str!("project.rs");
        let kind = regex::Regex::new(r#"(?m)^    const KIND: &str = "(.+)";$"#).unwrap();
        let kinds: Vec<&str> = kind.captures_iter(source).map(|c| c.get(1).unwrap().as_str()).collect();
        let inputs = regex::Regex::new(r"(?m)^impl Input for ").unwrap();
        assert_eq!(kinds.len(), inputs.find_iter(source).count());
        assert_eq!(kinds.iter().collect::<FxHashSet<_>>().len(), kinds.len(), "{kinds:?}");
    }

    #[test]
    fn code_loads_the_files_it_names_and_chart_templates() {
        let mentions = FxHashSet::from_iter(["pages.xml"]);
        let none = module("own", "{}");
        assert!(code_loaded("data/pages.xml", &mentions, &none, None));
        assert!(code_loaded("pages.xml", &mentions, &none, None));
        assert!(code_loaded(
            "data/template/account.tax.csv",
            &FxHashSet::default(),
            &none,
            None
        ));
        assert!(!code_loaded("views/page.xml", &mentions, &none, None));
        assert!(!code_loaded("template/account.tax.csv", &mentions, &none, None));
    }

    #[test]
    fn code_loads_the_files_a_key_odoo_ignores_lists_by_path() {
        let m = module("own", r#"{"data": ["views/a.xml"], "other_files": ["data/b.xml"]}"#);
        let mentions = FxHashSet::default();
        assert!(code_loaded("data/b.xml", &mentions, &m, None));
        assert!(!code_loaded("tests/b.xml", &mentions, &m, None));
        assert!(!code_loaded("tests/a.xml", &mentions, &m, None));
    }

    #[test]
    fn code_does_not_load_a_file_a_legacy_key_was_meant_to() {
        let m = module(
            "own",
            r#"{"update_xml": ["views/a.xml"], "other_files": ["views/a.xml"]}"#,
        );
        let mentions = FxHashSet::default();
        assert!(!code_loaded("views/a.xml", &mentions, &m, Series::parse("17.0")));
        assert!(code_loaded("views/a.xml", &mentions, &m, Series::parse("14.0")));
    }

    #[test]
    fn code_of_another_module_loads_a_file_by_its_path() {
        let mut m = module("own", "{}");
        m.named_elsewhere = FxHashSet::from_iter(["extra/a.xml", "b.xml"].map(str::to_owned));
        let loaded = |rel: &str| code_loaded(rel, &FxHashSet::default(), &m, None);
        assert!(loaded("extra/a.xml") && loaded("b.xml"));
        assert!(!loaded("extra/old/a.xml") && !loaded("a.xml") && !loaded("extra/b.xml"));
    }

    #[test]
    fn the_populate_addon_loads_the_xml_at_the_top_of_its_folder() {
        let m = module("own", "{}");
        let loaded = |rel: &str, series: &str| code_loaded(rel, &FxHashSet::default(), &m, Series::parse(series));
        assert!(loaded("populate/a.xml", "saas~19.4") && loaded("populate/a.xml", "20.0"));
        assert!(!loaded("populate/a.xml", "saas~19.3") && !loaded("populate/a.xml", "18.0"));
        assert!(code_loaded("populate/a.xml", &FxHashSet::default(), &m, None));
        for rel in [
            "populate/old/a.xml",
            "populate/a.csv",
            "data/populate/a.xml",
            "populates/a.xml",
        ] {
            assert!(!loaded(rel, "20.0"), "{rel}");
            assert!(!code_loaded(rel, &FxHashSet::default(), &m, None), "{rel}");
        }
    }

    #[test]
    fn a_module_keeps_the_paths_other_modules_name_in_it() {
        let dir = scratch("named-elsewhere");
        let own = written(&dir.join("checked"), "own", "{}");
        std::fs::write(
            own.join("hooks.py"),
            "load('own/extra/self.xml')\nload('lib/extra/lib.xml')",
        )
        .unwrap();
        // Scanned ahead of the addons path, so the module of this name there is not read.
        let twin = written(&dir.join("checked"), "twin", "{}");
        std::fs::write(twin.join("hooks.py"), "load('own', 'extra', 'twin.xml')").unwrap();
        let addons = dir.join("addons");
        let shadowed = written(&addons, "twin", "{}");
        std::fs::write(shadowed.join("hooks.py"), "load('own', 'extra', 'shadowed.xml')").unwrap();
        let lib = written(
            &addons,
            "lib",
            "{'data': ['own/extra/manifest.xml'], 'x': 'own/extra/key.xml'}",
        );
        std::fs::write(
            lib.join("hooks.py"),
            "load('own', 'extra/lib.xml')\nload('gone', 'a.xml')",
        )
        .unwrap();
        std::fs::create_dir_all(lib.join("tests")).unwrap();
        std::fs::write(lib.join("tests/test_a.py"), "load('own', 'extra/test.xml')").unwrap();
        let modules = load(&[dir.join("checked")], &[addons], None, None, &TaintTable::default()).modules;
        let _ = std::fs::remove_dir_all(&dir);
        let named = |name: &str| {
            let m = modules.iter().find(|m| m.name == name).unwrap();
            let mut paths: Vec<_> = m.named_elsewhere.iter().map(String::as_str).collect();
            paths.sort_unstable();
            (m.checked, paths)
        };
        assert_eq!(
            named("own"),
            (true, vec!["extra/lib.xml", "extra/test.xml", "extra/twin.xml"])
        );
        assert_eq!(named("lib"), (false, vec!["extra/lib.xml"]));
        assert_eq!(named("twin"), (true, vec![]));
    }

    #[test]
    fn only_a_file_that_does_not_decode_loses_its_text() {
        let lost = |name: &str| {
            let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/custom")
                .join(name);
            let modules = load(&[dir], &[], None, None, &TaintTable::default()).modules;
            modules.iter().find(|m| m.name == name).unwrap().lost_text
        };
        assert!(!lost("encoded_broken"));
        assert!(lost("orphan_hooks_lost"));
        assert!(lost("encoded_lost_csv"));
        assert!(lost("encoded_python"));
        let dir = scratch("lost-xml");
        let module = written(&dir, "lost_xml", "{'version': '18.0.1.0.0', 'data': ['data/a.xml']}");
        std::fs::create_dir_all(module.join("data")).unwrap();
        std::fs::write(module.join("data/a.xml"), b"<odoo><!-- \xE9 --></odoo>").unwrap();
        let modules = load(&[module], &[], None, None, &TaintTable::default()).modules;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(modules[0].lost_text && !modules[0].unread_text);
    }

    #[test]
    fn a_file_that_does_not_decode_keeps_the_hook_names_it_spells() {
        let dir = scratch("lost-mentions");
        let module = written(&dir, "lost_mentions", "{'version': '18.0.1.0.0'}");
        std::fs::create_dir_all(module.join("models")).unwrap();
        std::fs::create_dir_all(module.join("static/src")).unwrap();
        let python = b"# -*- coding: latin-1 -*-\nX = '\xE9'\nY = '_compute_after'\n";
        std::fs::write(module.join("models/a.py"), python).unwrap();
        std::fs::write(module.join("static/src/b.js"), b"// \xE9 _inverse_after\n").unwrap();
        std::fs::create_dir_all(module.join("static/src/tests")).unwrap();
        std::fs::write(module.join("static/src/tests/c.js"), b"// \xE9 _search_in_test\n").unwrap();
        let wide = "\u{FEFF}<odoo><!-- \u{E9} _onchange_wide --></odoo>";
        let wide: Vec<u8> = wide.encode_utf16().flat_map(u16::to_le_bytes).collect();
        std::fs::write(module.join("models/d.xml"), wide).unwrap();
        let modules = load(&[module], &[], None, None, &TaintTable::default()).modules;
        let _ = std::fs::remove_dir_all(&dir);
        let mut names: Vec<_> = modules[0].lost_mentions.iter().flat_map(|m| &m.names).collect();
        names.sort();
        assert_eq!(names, ["_compute_after", "_inverse_after", "_onchange_wide"]);
        assert!(modules[0].lost_text && !modules[0].unread_text);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_the_scan_cannot_open_is_unread() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("unread-text");
        let module = written(&dir, "unread_text", "{'version': '18.0.1.0.0'}");
        std::fs::create_dir_all(module.join("models")).unwrap();
        let path = module.join("models/a.py");
        std::fs::write(&path, "X = 1\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&path).is_ok() {
            let _ = std::fs::remove_dir_all(&dir);
            eprintln!("skipped: this user reads a file without permissions, as root does");
            return;
        }
        let modules = load(&[module], &[], None, None, &TaintTable::default()).modules;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(modules[0].lost_text && modules[0].unread_text);
    }

    #[test]
    fn an_undecoded_manifest_binds_no_renamed_method() {
        let dir = scratch("undecoded-manifest");
        let module = dir.join("undecoded_manifest");
        std::fs::create_dir_all(module.join("models")).unwrap();
        // Python 2 series read a manifest that is not UTF-8.
        let manifest = b"{'version': '10.0.1.0.0', 'summary': 'refresh \xe9'}\n";
        std::fs::write(module.join("__manifest__.py"), manifest).unwrap();
        std::fs::write(module.join("models/a.py"), b"# flush \xe9\n").unwrap();
        let modules = load(&[module], &[], None, None, &TaintTable::default()).modules;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(modules[0].lost_renames, ["flush"]);
    }

    #[test]
    fn a_module_given_by_a_path_ending_in_dots_keeps_its_template() {
        let findings = |dir: PathBuf| {
            let modules = load(&[dir], &[], None, None, &TaintTable::default()).modules;
            let module = modules.iter().find(|m| m.name == "translated_shop").unwrap();
            let diags = module.translations.iter().flat_map(|f| &f.facts.diags);
            diags.map(|d| (d.pos.line, d.message.clone())).collect::<Vec<_>>()
        };
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/custom/translated_shop");
        let dotted = findings(dir.join("i18n/.."));
        assert!(dotted.iter().all(|(line, _)| *line != 110), "{dotted:?}");
        assert_eq!(dotted, findings(dir));
    }

    #[test]
    fn a_template_entry_of_a_python_file_the_scan_does_not_read_is_unread() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/custom/exported_stall");
        let modules = load(&[dir], &[], None, None, &TaintTable::default()).modules;
        let template = modules[0].template.as_ref().unwrap();
        assert_eq!(template.rel, "i18n/exported_stall.pot");
        let unread: Vec<_> = template
            .facts
            .iter()
            .filter(|e| e.unread)
            .map(|e| e.msgid.as_str())
            .collect();
        assert_eq!(unread, ["Stall tool"]);
    }

    #[test]
    fn a_file_whose_route_inherits_is_read_again_with_the_routes_of_the_scan() {
        let custom = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/custom");
        let paths = [custom.join("route_overrides"), custom.join("bad_sale")];
        let modules = load(&paths, &[], None, None, &TaintTable::default()).modules;
        let module = modules.iter().find(|m| m.name == "route_overrides").unwrap();
        let file = module.python.iter().find(|f| f.rel == "controllers/routes.py").unwrap();
        assert!(file.facts.inherits_routes);
        let lines: Vec<(&str, u32)> = file.facts.diags.iter().map(|d| (d.code, d.pos.line)).collect();
        assert_eq!(lines, [("OD127", 8), ("OD127", 13), ("OD111", 18), ("OD129", 22)]);
    }

    #[test]
    fn a_file_read_again_for_its_routes_alone_reads_no_field_class_of_the_scan() {
        let dir = std::env::temp_dir().join(format!("odooscan-route-reread-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let files = [
            (
                "orm_tags/orm/tag.py",
                "from odoo import fields\n\nclass Tag(fields.Char):\n    pass\n",
            ),
            (
                "shop/controllers/main.py",
                "from odoo import http\n\nclass Shop(http.Controller):\n    @http.route('/a', auth='public')\n    def a(self):\n        pass\n",
            ),
            (
                "ext/controllers/main.py",
                "from odoo import http\nfrom odoo.addons.orm_tags.orm.tag import Tag\nfrom odoo.addons.shop.controllers.main import Shop\nfrom odoo.http import request\n\nLABEL = Tag(groups='base.group_user')\n\nclass Ext(Shop):\n    @http.route()\n    def a(self):\n        return request.env['x'].sudo().search([])\n",
            ),
        ];
        for (rel, src) in files {
            let path = dir.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, src).unwrap();
        }
        let paths = ["orm_tags", "shop", "ext"].map(|name| {
            std::fs::write(dir.join(name).join("__manifest__.py"), "{'version': '18.0.1.0.0'}").unwrap();
            dir.join(name)
        });
        let modules = load(&paths, &[], None, None, &TaintTable::default()).modules;
        let _ = std::fs::remove_dir_all(&dir);
        let module = modules.iter().find(|m| m.name == "ext").unwrap();
        let facts = &module
            .python
            .iter()
            .find(|f| f.rel == "controllers/main.py")
            .unwrap()
            .facts;
        assert_eq!(facts.diags.iter().map(|d| d.code).collect::<Vec<_>>(), ["OD111"]);
        assert!(facts.group_refs.is_empty(), "{:?}", facts.group_refs);
    }

    #[test]
    fn a_call_is_a_field_only_when_its_class_is_in_the_module_scope() {
        let dir = scratch("field-scope");
        let model = |name: &str| format!("class X(models.Model):\n    _name = 'x.{name}'\n");
        let files = [
            (
                "orm_vec",
                "{'version': '18.0.1.0.0'}",
                "orm.py",
                "from odoo import fields\n\nclass Vector(fields.Field):\n    pass\n".to_owned(),
            ),
            (
                "user",
                "{'version': '18.0.1.0.0', 'depends': ['orm_vec']}",
                "models.py",
                format!("from odoo import models\n\n{}    v = Vector()\n", model("user")),
            ),
            (
                "plain",
                "{'version': '18.0.1.0.0'}",
                "models.py",
                format!(
                    "from odoo import models\n\nclass Vector:\n    pass\n\nclass Grid(Vector):\n    pass\n\n{}    v = Vector()\n    g = Grid()\n",
                    model("plain")
                ),
            ),
            (
                "importer",
                "{'version': '18.0.1.0.0'}",
                "models.py",
                format!(
                    "from odoo import models\nfrom odoo.addons.orm_vec.orm import Vector\n\n{}    v = Vector()\n",
                    model("importer")
                ),
            ),
        ];
        let paths = files.map(|(name, manifest, rel, src)| {
            let module = written(&dir, name, manifest);
            std::fs::write(module.join(rel), src).unwrap();
            module
        });
        let modules = load(&paths, &[], None, None, &TaintTable::default()).modules;
        let _ = std::fs::remove_dir_all(&dir);
        let read = |name: &str| {
            let module = modules.iter().find(|m| m.name == name).unwrap();
            let class = &module
                .python
                .iter()
                .find(|f| f.rel == "models.py")
                .unwrap()
                .facts
                .classes[0];
            let fields: Vec<&str> = class.fields.iter().map(|f| f.name.as_str()).collect();
            (fields, class.methods.clone())
        };
        let none: Vec<String> = vec![];
        assert_eq!(read("user"), (vec!["v"], none.clone()));
        assert_eq!(read("plain"), (vec![], vec!["v".to_owned(), "g".to_owned()]));
        assert_eq!(read("importer"), (vec!["v"], none));
    }

    #[test]
    fn only_module_code_loads_with_the_module() {
        for rel in [
            "models/a.py",
            "a.py",
            "models/tests/a.py",
            "models/tests.py",
            "migrations.py",
        ] {
            assert_eq!(loading(rel), Loading::Module, "{rel}");
        }
        for rel in ["tests/test_a.py", "tests/common/a.py", "tests.py"] {
            assert_eq!(loading(rel), Loading::Tests, "{rel}");
        }
        for rel in ["migrations/1.0/post-a.py", "upgrades/1.0/post-a.py"] {
            assert_eq!(loading(rel), Loading::Upgrade, "{rel}");
        }
    }

    #[test]
    fn the_test_files_and_each_upgrade_script_widen_the_scope_for_themselves() {
        let dir = scratch("test-field-scope");
        let orm = written(&dir, "orm_vec", "{'version': '18.0.1.0.0'}");
        std::fs::write(
            orm.join("orm.py"),
            "from odoo import fields\n\nclass Vector(fields.Field):\n    pass\n",
        )
        .unwrap();
        let user = written(&dir, "user", "{'version': '18.0.1.0.0', 'depends': ['base']}");
        for sub in ["tests", "migrations/1.0", "upgrades/1.0"] {
            std::fs::create_dir_all(user.join(sub)).unwrap();
        }
        let by_path = "from odoo import models\nfrom odoo.addons.orm_vec.orm import Vector\n\n";
        let plain = "from odoo import models\n\nclass Vector:\n    pass\n\n";
        let files = [
            ("models.py", format!("{plain}class X(models.Model):\n    _name = 'x.user'\n    v = Vector()\n")),
            ("tests/common.py", by_path.to_owned()),
            (
                "tests/test_a.py",
                "from odoo import models\nfrom .common import Vector\n\nclass Y(models.Model):\n    _name = 'x.probe'\n    w = Vector()\n".to_owned(),
            ),
            (
                "migrations/1.0/post-a.py",
                format!("{by_path}class Z(models.Model):\n    _name = 'x.migrated'\n    u = Vector()\n"),
            ),
            (
                "upgrades/1.0/post-b.py",
                format!("{plain}class Q(models.Model):\n    _name = 'x.upgraded'\n    q = Vector()\n"),
            ),
        ];
        for (rel, src) in files {
            std::fs::write(user.join(rel), src).unwrap();
        }
        let modules = load(&[orm, user], &[], None, None, &TaintTable::default()).modules;
        let _ = std::fs::remove_dir_all(&dir);
        let module = modules.iter().find(|m| m.name == "user").unwrap();
        let fields = |rel: &str| {
            let file = module.python.iter().find(|f| f.rel == rel).unwrap();
            file.facts.classes[0]
                .fields
                .iter()
                .map(|f| f.name.clone())
                .collect::<Vec<_>>()
        };
        assert!(fields("models.py").is_empty());
        assert_eq!(fields("tests/test_a.py"), ["w"]);
        assert_eq!(fields("migrations/1.0/post-a.py"), ["u"]);
        assert!(fields("upgrades/1.0/post-b.py").is_empty());
    }

    /// A module `name` in `dir`, created when missing, whose manifest holds `manifest`.
    fn written(dir: &Path, name: &str, manifest: &str) -> PathBuf {
        let module = dir.join(name);
        std::fs::create_dir_all(&module).unwrap();
        std::fs::write(module.join("__manifest__.py"), manifest).unwrap();
        module
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("odooscan-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn only_a_checked_module_keeps_the_words_of_its_text() {
        let dir = scratch("words");
        let own = written(&dir, "own", "{'depends': ['lib']}");
        std::fs::create_dir_all(own.join("static/src")).unwrap();
        std::fs::write(own.join("static/src/a.js"), "import '@lib/b';").unwrap();
        std::fs::write(own.join("a.py"), "x = 'lib.b'  # odoo.addons.lib").unwrap();
        std::fs::create_dir_all(own.join("static/tests/tours")).unwrap();
        std::fs::write(
            own.join("static/tests/tours/t.js"),
            b"// tour \xff\nimport '@lib/../c';",
        )
        .unwrap();
        std::fs::create_dir_all(own.join("static/lib")).unwrap();
        std::fs::write(own.join("static/lib/vendor.js"), "vendored").unwrap();
        let addons = dir.join("addons");
        written(&addons, "lib", "{'name': 'lib.c'}");
        let modules = load(&[own], &[addons], None, None, &TaintTable::default()).modules;
        let _ = std::fs::remove_dir_all(&dir);
        let words = |name: &str| {
            let module = modules.iter().find(|m| m.name == name).unwrap();
            module.words.iter().map(str::to_owned).collect::<Vec<_>>()
        };
        assert_eq!(
            words("own"),
            [
                "depends",
                "import",
                "lib",
                "lib.b",
                "lib/../c",
                "lib/b",
                "odoo.addons.lib",
                "tour",
                "x"
            ]
        );
        assert!(words("lib").is_empty());
    }

    fn analysed(paths: &[PathBuf], addons: &Path, default_series: Option<Series>) -> Analysed {
        let modules = load(
            paths,
            &[addons.to_path_buf()],
            default_series,
            None,
            &TaintTable::default(),
        )
        .modules;
        Analysed::of(&modules, default_series, false, false)
    }

    #[test]
    fn a_checked_module_covers_its_files_for_the_rules_of_its_series() {
        let dir = scratch("analysed");
        let own = written(&dir, "own", "{'version': '10.0.1.0.0'}");
        std::fs::write(own.join("ok.py"), "x = 1\n").unwrap();
        std::fs::write(own.join("notes.txt"), "x\n").unwrap();
        let addons = dir.join("addons");
        let lib = written(&addons, "lib", "{'version': '18.0.1.0.0'}");
        std::fs::write(lib.join("ok.py"), "x = 1\n").unwrap();
        let analysed = analysed(std::slice::from_ref(&own), &addons, None);
        let covers = |path: PathBuf, code: &str| analysed.covers(&path, code);
        let seen = [
            covers(own.join("__manifest__.py"), "OD101"),
            covers(own.join("ok.py"), "OD101"),
            covers(own.join("deleted/gone.py"), "OD101"),
            covers(own.join("notes.txt"), "OD101"),
            covers(own.join("ok.py"), "OD108"),
            covers(own.join("ok.py"), "OD201"),
            covers(own.join("ok.py"), "OD999"),
            covers(lib.join("ok.py"), "OD101"),
            covers(lib.join("gone.py"), "OD101"),
        ];
        let unread = analysed.unread().map(Path::to_path_buf);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(seen, [true, true, true, false, false, false, false, false, false]);
        assert_eq!(unread, None);
    }

    #[test]
    fn od001_is_covered_only_where_the_scan_judges_every_code() {
        let dir = scratch("analysed-suppressions");
        let own = written(&dir, "own", "{'version': '18.0.1.0.0'}");
        let manifest = own.join("__manifest__.py");
        let modules = load(&[own], &[], None, None, &TaintTable::default()).modules;
        let covers = |has_base, targeted| {
            let analysed = Analysed::of(&modules, None, has_base, targeted);
            assert!(analysed.covers(&manifest, "OD101"));
            analysed.covers(&manifest, "OD001")
        };
        let mut seen = vec![covers(true, false), covers(false, false), covers(true, true)];
        // Without a series no ranged rule runs, so an entry on one of their codes may still hold.
        let unversioned = written(&dir, "unversioned", "{'version': '1.0'}");
        let path = unversioned.join("__manifest__.py");
        let modules = load(&[unversioned], &[], None, None, &TaintTable::default()).modules;
        for default_series in [None, Series::parse("18.0")] {
            let analysed = Analysed::of(&modules, default_series, true, false);
            assert!(analysed.covers(&path, "OD101"));
            seen.push(analysed.covers(&path, "OD001"));
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(seen, [true, false, false, false, true]);
    }

    #[test]
    fn a_checked_file_that_does_not_parse_is_unread() {
        let dir = scratch("analysed-unread");
        let own = written(&dir, "own", "{'version': '10.0.1.0.0'}");
        std::fs::write(own.join("ok.py"), "x = 1\n").unwrap();
        std::fs::write(own.join("legacy.py"), "print 'x'\n").unwrap();
        let addons = dir.join("addons");
        let lib = written(&addons, "lib", "{'version': '18.0.1.0.0'}");
        std::fs::write(lib.join("broken.py"), "def (:\n").unwrap();
        let legacy = analysed(std::slice::from_ref(&own), &addons, None)
            .unread()
            .map(Path::to_path_buf);
        std::fs::write(own.join("broken.py"), "def (:\n").unwrap();
        let broken = analysed(std::slice::from_ref(&own), &addons, None)
            .unread()
            .map(Path::to_path_buf);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            (legacy, broken),
            (Some(own.join("legacy.py")), Some(own.join("broken.py")))
        );
    }

    #[test]
    fn a_checked_manifest_that_does_not_parse_is_broken() {
        let dir = scratch("manifest-checked");
        let module = written(&dir, "open", "# odooscan: ignore[OD101]\n{'name': 'open',\n");
        let discovery = load(&[module], &[], None, None, &TaintTable::default());
        let _ = std::fs::remove_dir_all(&dir);
        assert!(discovery.modules.is_empty() && discovery.notices.is_empty());
        let [broken] = &discovery.broken[..] else {
            panic!("{} broken", discovery.broken.len());
        };
        assert!(broken.path.ends_with("open/__manifest__.py"));
        assert_eq!((broken.diag.code, broken.diag.pos.line), ("OD000", 3));
        assert!(!broken.suppressions.allows(2, "OD101"));
    }

    #[test]
    fn a_checked_manifest_of_pairs_is_read() {
        let dir = scratch("manifest-pairs");
        let module = written(
            &dir,
            "paired",
            "[('name', 'x'), ('version', '18.0.1.0.0'), ('depends', ['base'])]",
        );
        let discovery = load(&[module], &[], None, None, &TaintTable::default());
        let _ = std::fs::remove_dir_all(&dir);
        assert!(discovery.broken.is_empty() && discovery.notices.is_empty());
        let [module] = &discovery.modules[..] else {
            panic!("{} modules", discovery.modules.len());
        };
        assert_eq!(module.series, Series::parse("18.0"));
        let depends: Vec<_> = module.manifest.depends.iter().map(|d| d.value.as_str()).collect();
        assert_eq!(depends, ["base"]);
    }

    #[test]
    fn an_indexed_manifest_that_does_not_parse_gets_a_notice() {
        let dir = scratch("manifest-indexed");
        let checked = written(&dir.join("checked"), "main", "{'depends': ['open']}");
        written(&dir.join("addons"), "open", "{'name': OPEN}");
        let discovery = load(&[checked], &[dir.join("addons")], None, None, &TaintTable::default());
        let _ = std::fs::remove_dir_all(&dir);
        assert!(discovery.broken.is_empty());
        assert_eq!(discovery.modules.len(), 1);
        let notice = "open/__manifest__.py:1:10: not a literal: Odoo reads the manifest with ast.literal_eval; this module is not indexed";
        assert!(
            discovery.notices.iter().any(|n| n == notice),
            "{:#?}",
            discovery.notices
        );
        assert_eq!(discovery.rejected.len(), 1);
        assert_eq!(
            discovery.rejected.get("open").map(|u| u.rejection.odoo),
            Some(OdooReads::No)
        );
    }

    #[test]
    fn a_module_that_is_not_installable_is_named_checked_or_indexed() {
        let dir = scratch("manifest-uninstallable");
        let checked = written(&dir.join("checked"), "retired", "{'installable': False}");
        let addons = dir.join("addons");
        written(&addons, "off", "{'installable': False}");
        written(&addons, "legacy", "{'sequence': 0755, 'installable': False}");
        written(&addons, "on", "{'installable': True}");
        let discovery = load(
            &[checked],
            &[addons],
            Series::parse("10.0"),
            None,
            &TaintTable::default(),
        );
        let _ = std::fs::remove_dir_all(&dir);
        let mut uninstallable: Vec<_> = discovery.uninstallable.iter().map(String::as_str).collect();
        uninstallable.sort_unstable();
        assert_eq!(uninstallable, ["off", "retired"]);
        let modules: Vec<_> = discovery.modules.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(modules, ["on"]);
        let legacy = &discovery.rejected["legacy"];
        assert_eq!(legacy.rejection.odoo, OdooReads::AsPython2);
        let ten = Taken {
            reads: true,
            installable: false,
        };
        assert_eq!(legacy.on(Series::parse("10.0")), ten);
    }

    #[test]
    fn a_python_2_manifest_gets_a_notice_on_the_series_that_runs_it() {
        let dir = scratch("manifest-python2");
        let module = written(&dir, "legacy", "{'name': 'legacy', 'sequence': 0755}");
        let read = |series: &str| {
            load(
                std::slice::from_ref(&module),
                &[],
                Series::parse(series),
                None,
                &TaintTable::default(),
            )
        };
        let ten = read("10.0");
        let eleven = read("11.0");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ten.broken.is_empty());
        let notice = "legacy/__manifest__.py:1:32: Python 2 syntax, which 10.0 runs; this module is not checked";
        assert_eq!(ten.notices, [notice]);
        assert_eq!(eleven.broken.len(), 1);
        assert!(eleven.notices.is_empty(), "{:#?}", eleven.notices);
    }

    #[test]
    fn a_python_2_manifest_10_0_cannot_evaluate_is_broken() {
        let dir = scratch("manifest-python2-eval");
        let module = written(&dir, "legacy", "{'name': 'leg' + 'acy', 'sequence': 0755}");
        let read = |series: &str| {
            load(
                std::slice::from_ref(&module),
                &[],
                Series::parse(series),
                None,
                &TaintTable::default(),
            )
        };
        let (nine, ten) = (read("9.0"), read("10.0"));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(nine.broken.is_empty());
        let notice = "legacy/__manifest__.py:1:37: Python 2 syntax, which 9.0 runs; this module is not checked";
        assert_eq!(nine.notices, [notice]);
        let [broken] = &ten.broken[..] else {
            panic!("{} broken", ten.broken.len());
        };
        assert_eq!((broken.diag.pos.line, broken.diag.pos.col), (1, 10));
        assert_eq!(
            broken.diag.message,
            "not a literal: Odoo reads the manifest with ast.literal_eval"
        );
        assert!(ten.notices.is_empty(), "{:#?}", ten.notices);
    }

    #[test]
    fn an_indexed_python_2_or_non_utf_8_manifest_gets_a_notice() {
        let dir = scratch("manifest-indexed-python2");
        let checked = written(&dir.join("checked"), "main", "{'depends': ['legacy', 'latin']}");
        let addons = dir.join("addons");
        written(&addons, "legacy", "{'sequence': 0755}");
        written(&addons, "latin", "");
        std::fs::write(
            addons.join("latin/__manifest__.py"),
            b"{'version': '11.0.1.0.0', 'category': 'r\xe9'}",
        )
        .unwrap();
        let discovery = load(
            &[checked],
            &[addons],
            Series::parse("10.0"),
            None,
            &TaintTable::default(),
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert!(discovery.broken.is_empty());
        assert_eq!(
            discovery.notices,
            [
                "latin/__manifest__.py:1:41: the manifest is not UTF-8; this module is not indexed",
                "legacy/__manifest__.py:1:14: Python 2 syntax, which 10.0 runs; this module is not indexed",
            ]
        );
        assert_eq!(discovery.rejected.len(), 2);
        assert_eq!(
            discovery.rejected.get("legacy").map(|u| u.rejection.odoo),
            Some(OdooReads::AsPython2)
        );
        assert_eq!(
            discovery.rejected.get("latin").map(|u| u.rejection.odoo),
            Some(OdooReads::No)
        );
    }

    #[test]
    fn a_rejected_manifest_is_read_as_each_dependent_series() {
        let dir = scratch("manifest-dependent-series");
        let checked = dir.join("checked");
        let nine = written(&checked, "nine", "{'version': '9.0.1.0.0', 'depends': ['legacy']}");
        let eighteen = written(&checked, "eighteen", "{'version': '18.0.1.0.0', 'depends': ['legacy']}");
        let addons = dir.join("addons");
        written(&addons, "legacy", "{'sequence': 0755}");
        written(&addons, "versioned", "{'version': '10.0.1.0.0', 'name': 'a' + 'b'}");
        let discovery = load(
            &[nine, eighteen],
            &[addons],
            Series::parse("18.0"),
            None,
            &TaintTable::default(),
        );
        let _ = std::fs::remove_dir_all(&dir);
        let legacy = &discovery.rejected["legacy"];
        assert!(legacy.on(Series::parse("9.0")).reads);
        assert!(!legacy.on(Series::parse("18.0")).reads);
        let versioned = &discovery.rejected["versioned"];
        assert!(versioned.on(Series::parse("9.0")).reads);
        assert!(!versioned.on(Series::parse("18.0")).reads);
    }

    #[test]
    fn a_manifest_python_2_odoo_reads_is_not_broken() {
        let dir = scratch("manifest-python2-reads");
        let latin1 = dir.join("latin1");
        std::fs::create_dir_all(&latin1).unwrap();
        std::fs::write(latin1.join("__manifest__.py"), b"{'category': 'r\xe9sum\xe9'}").unwrap();
        let called = written(&dir, "called", "dict(name='called')");
        let read = |series: &str| {
            load(
                &[latin1.clone(), called.clone()],
                &[],
                Series::parse(series),
                Series::parse(series),
                &TaintTable::default(),
            )
        };
        let (nine, ten) = (read("9.0"), read("10.0"));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(nine.broken.is_empty());
        assert_eq!(nine.modules.len(), 1);
        let notice = "called/__manifest__.py:1:1: 9.0 evaluates the manifest, which odooscan reads only as literal key/value pairs; this module is not checked";
        assert_eq!(nine.notices, [notice]);
        assert_eq!(ten.modules.len(), 1);
        let [broken] = &ten.broken[..] else {
            panic!("{} broken", ten.broken.len());
        };
        assert!(broken.path.ends_with("called/__manifest__.py"));
    }

    /// The OD000 of each file of module `name`, as `rel:line`, with `files` written into it.
    fn refusals(name: &str, version: &str, data: &str, files: &[(&str, &[u8])]) -> Vec<String> {
        let dir = scratch(name);
        let manifest = format!("{{'version': '{version}', 'data': [{data}]}}");
        let module = written(&dir, name, &manifest);
        for (rel, bytes) in files {
            let path = module.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        let modules = load(&[module], &[], None, None, &TaintTable::default()).modules;
        let _ = std::fs::remove_dir_all(&dir);
        let module = &modules[0];
        let python = module.python.iter().map(|f| (&f.rel, &f.facts.diags));
        let data = module.data.iter().map(|f| (&f.rel, &f.facts.diags));
        let mut found: Vec<String> = python
            .chain(data)
            .flat_map(|(rel, diags)| {
                diags
                    .iter()
                    .filter(|d| d.code == "OD000")
                    .map(move |d| format!("{rel}:{}", d.pos.line))
            })
            .collect();
        found.sort();
        found
    }

    #[test]
    fn a_loaded_file_odoo_cannot_decode_is_refused() {
        let files: &[(&str, &[u8])] = &[
            ("models/latin1.py", b"class A:\n    _name = 'x.a'\n    s = '\xE9'\n"),
            ("models/coded.py", b"# coding: latin-1\ns = '\xE9'\n"),
            ("data/a.xml", b"<odoo>\n\xE9</odoo>"),
            (
                "data/b.xml",
                b"<?xml version='1.0' encoding='windows-1252'?>\n<odoo>\xE9</odoo>",
            ),
            ("data/stray.xml", b"<odoo>\n\xE9</odoo>"),
            ("data/res.partner.csv", b"id,name\nr,\xE9\n"),
        ];
        let data = "'data/a.xml', 'data/b.xml', 'data/res.partner.csv'";
        assert_eq!(
            refusals("refused18", "18.0.1.0.0", data, files),
            ["data/a.xml:2", "data/res.partner.csv:2", "models/latin1.py:3"]
        );
        assert_eq!(
            refusals("refused10", "10.0.1.0.0", data, files),
            ["data/a.xml:2", "models/latin1.py:3"]
        );
    }

    #[test]
    fn a_refused_csv_loses_its_module_data() {
        let lost = |series: &str| {
            let name = format!("refused-csv-{series}");
            let dir = scratch(&name);
            let manifest = format!("{{'version': '{series}.1.0.0', 'data': ['data/res.partner.csv']}}");
            let module = written(&dir, "short", &manifest);
            std::fs::create_dir_all(module.join("data")).unwrap();
            std::fs::write(module.join("data/res.partner.csv"), "id,name,parent_id:id\nr,a\n").unwrap();
            let modules = load(&[module], &[], None, None, &TaintTable::default()).modules;
            let _ = std::fs::remove_dir_all(&dir);
            modules[0].lost_data()
        };
        assert!(lost("18.0"));
        assert!(!lost("10.0"));
    }

    #[test]
    fn a_refused_python_file_still_names_its_model() {
        let dir = scratch("refused-model");
        let module = written(&dir, "refused_model", "{'version': '18.0.1.0.0'}");
        std::fs::create_dir_all(module.join("models")).unwrap();
        let source = b"class A(models.Model):\n    _name = 'x.a'\n    # odooscan: ignore[OD000]\n    s = '\xE9'\n";
        std::fs::write(module.join("models/a.py"), source).unwrap();
        let modules = load(&[module], &[], None, None, &TaintTable::default()).modules;
        let _ = std::fs::remove_dir_all(&dir);
        let file = modules[0].python.iter().find(|f| f.rel == "models/a.py").unwrap();
        assert!(modules[0].lost_text);
        assert_eq!(file.facts.diags[0].pos.line, 4);
        assert!(file.facts.classes[0].model == "x.a" && file.facts.classes[0].unread);
        assert!(!file.suppressions.allows(4, "OD000"));
    }

    #[test]
    fn a_manifest_odoo_reads_is_not_refused_as_python() {
        let dir = scratch("refused-manifest");
        let module = dir.join("legacy");
        std::fs::create_dir_all(&module).unwrap();
        std::fs::write(
            module.join("__manifest__.py"),
            b"{'version': '10.0.1.0.0', 'author': 'Ren\xE9'}",
        )
        .unwrap();
        let modules = load(&[module], &[], None, None, &TaintTable::default()).modules;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(modules.len(), 1);
        assert!(modules[0].python.is_empty());
    }

    #[test]
    fn a_template_that_is_not_utf8_stays_unreadable() {
        let dir = scratch("undecoded-template");
        let module = written(&dir, "undecoded_template", "{'version': '18.0.1.0.0'}");
        std::fs::create_dir_all(module.join("static/src")).unwrap();
        std::fs::write(module.join("static/src/a.xml"), b"<templates>\xE9</templates>").unwrap();
        // A test script's loss leaves `lost_text` alone, so the template alone sets it.
        std::fs::create_dir_all(module.join("static/tests")).unwrap();
        std::fs::write(module.join("static/tests/b.js"), b"// \xE9\n").unwrap();
        let modules = load(&[module], &[], None, None, &TaintTable::default()).modules;
        let _ = std::fs::remove_dir_all(&dir);
        let rels: Vec<_> = modules[0].templates.iter().map(|f| f.rel.as_str()).collect();
        assert_eq!(rels, ["static/src/a.xml"]);
        assert!(modules[0].templates[0].facts.unreadable);
        assert!(modules[0].lost_text);
        assert!(modules[0].js.is_empty());
    }

    fn checkout(name: &str, release: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("odooscan-checkout-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("odoo/addons/base")).unwrap();
        std::fs::create_dir_all(dir.join("addons/web")).unwrap();
        std::fs::write(dir.join("odoo/release.py"), release).unwrap();
        dir
    }

    #[test]
    fn a_checkout_names_its_series_in_version_info() {
        let stable = checkout(
            "stable",
            "RELEASE_LEVELS = [ALPHA]\nversion_info = (18, 0, 0, FINAL, 0, '')\n",
        );
        let saas = checkout("saas", "version_info = ('saas~18', 1, 0, ALPHA, 1, '')\n");
        let nine = checkout("nine", "version_info = (9, 'saas~10', 0, FINAL, 0, 'c')\n");
        let release = |dir: &Path| checkout_series(&dir.join("odoo/release.py"));
        assert_eq!(release(&stable), Series::parse("18.0"));
        assert_eq!(release(&saas), Series::parse("saas~18.1"));
        assert_eq!(release(&nine), Some(Series { major: 9, minor: 10 }));
        let entries = [
            stable.clone(),
            saas.clone(),
            saas.join("."),
            saas.join("odoo/addons"),
            saas.join("addons"),
        ];
        let notices = checkout_notices(&entries, Series::parse("18.0").unwrap());
        let differing = format!(
            "{}: the Odoo checkout is 18.1, not the target series 18.0",
            saas.display()
        );
        assert_eq!(notices, [differing]);
        for dir in [stable, saas, nine] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_core_is_a_base_module_or_a_checkout() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let module = fixtures.join("target/port17");
        assert!(has_core(std::slice::from_ref(&module), &[fixtures.join("core")]));
        assert!(has_core(&[fixtures.join("core/base")], &[]));
        // Without a manifest, base is no module, yet the directory makes the entry a checkout.
        let bare = checkout("bare", "");
        assert!(has_core(std::slice::from_ref(&module), std::slice::from_ref(&bare)));
        assert!(!has_core(std::slice::from_ref(&module), &[bare.join("addons")]));
        assert!(!has_core(&[module], &[fixtures.join("target")]));
        let _ = std::fs::remove_dir_all(bare);
    }

    #[test]
    fn a_file_listed_as_data_too_is_no_demo() {
        let m = manifest::parse(r#"{"data": ["a.xml", "b.xml"], "demo": ["b.xml", "c.xml"]}"#).unwrap();
        let series = Series::parse("18.0");
        let ranks = ranks(&m, series);
        assert!(ranks["b.xml"] < m.data_entries(series));
        assert!(ranks["c.xml"] >= m.data_entries(series));
    }

    #[test]
    fn ranks_a_file_listed_twice_at_its_first_place() {
        let m = manifest::parse(r#"{"init_xml": ["./a.xml"], "data": ["b.xml", "a.xml"], "demo": ["c.xml"]}"#).unwrap();
        let ranks = ranks(&m, Series::parse("14.0"));
        assert_eq!(ranks.get("a.xml"), Some(&0));
        assert_eq!(ranks.get("b.xml"), Some(&1));
        assert_eq!(ranks.get("c.xml"), Some(&3));
    }
}
