use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;
use ruff_python_ast::{self as ast, Expr, Number, Operator, Stmt, UnaryOp};
use ruff_python_parser::parse_module;
use ruff_text_size::{Ranged, TextSize};
use rustc_hash::FxHashSet;
use serde::{Deserialize, Serialize};

use crate::decode;
use crate::facts::{BOM, Pos, RawDiag, Spanned};
use crate::module_state;
use crate::python::{Locator, str_lit};
use crate::python2;
use crate::series::Series;

/// The first series that reads the manifest with `ast.literal_eval` (`10.0`), where 9.0 to
/// 9.saas~11 call `eval`.
const LITERAL_EVAL: Series = Series { major: 10, minor: 0 };

/// OD000's message on a manifest starting with a byte order mark.
const BOM_REFUSED: &str = "a byte order mark: Odoo reads the manifest as text, where ast.literal_eval refuses U+FEFF";

/// OD000's message on a node of the manifest `ast.literal_eval` refuses.
const NOT_LITERAL: &str = "not a literal: Odoo reads the manifest with ast.literal_eval";

/// OD000's message on an item of a set in the manifest that Python cannot hash.
const NOT_HASHABLE_ITEM: &str = "not hashable: Python hashes each item of a set";

/// OD000's message on a key of a dict in the manifest that Python cannot hash.
const NOT_HASHABLE_KEY: &str = "not hashable: Python hashes each key of a dict";

/// The first series that loads a module's data from `data` alone (`saas~15.2`).
const DATA_ONLY: Series = Series { major: 15, minor: 2 };

/// The first series that loads the files of `init_xml` with those of `data` again (`19.0`).
const INIT_XML_BACK: Series = Series { major: 19, minor: 0 };

/// The first series that loads the files of `data` alone again (`20.0`).
const INIT_XML_GONE: Series = Series { major: 20, minor: 0 };

/// The keys Odoo loads a module's data from, in its load order.
const DATA_KEYS: [&str; 3] = ["init_xml", "update_xml", "data"];

/// The keys Odoo loads a module's demo data from, in its load order, after the data keys.
const DEMO_KEYS: [&str; 2] = ["demo_xml", "demo"];

/// Whether Odoo loads the files listed under `key` in `series`. An unknown series reads every key.
fn reads(key: &str, series: Option<Series>) -> bool {
    match series {
        Some(s) if s >= DATA_ONLY => match key {
            "data" | "demo" => true,
            "init_xml" => (INIT_XML_BACK..INIT_XML_GONE).contains(&s),
            _ => false,
        },
        _ => true,
    }
}

/// The first series that refuses a module version of a form other than two or three numbers,
/// maybe behind the series (`saas~16.3`).
const VERSION_FORM: Series = Series { major: 16, minor: 3 };

/// The values of `ir.module.module`'s `license` selection, which every series from 10.0 shares
/// (18.0 `odoo/addons/base/models/ir_module.py:320-330`). 9.0 to 9.saas~11 lack `OPL-1`.
const LICENSES: [&str; 10] = [
    "GPL-2",
    "GPL-2 or any later version",
    "GPL-3",
    "GPL-3 or any later version",
    "AGPL-3",
    "LGPL-3",
    "Other OSI approved licence",
    "OEEL-1",
    "OPL-1",
    "Other proprietary",
];

/// The first series whose license selection has `OPL-1` (`10.0`).
const OPL: Series = Series { major: 10, minor: 0 };

/// OD507's message on a manifest without a `license` key, which every series reads as `LGPL-3`
/// (18.0 `odoo/modules/module.py:322-324`, 20.0 `:467-469`), and from `LICENSE_FALLBACK` on an empty
/// one too.
const NO_LICENSE: &str = "the manifest names no license, which Odoo reads as LGPL-3";

/// The first series that reads an empty `license` as `LGPL-3` (`saas~14.5`), where an earlier one
/// stores the value as it is.
const LICENSE_FALLBACK: Series = Series { major: 14, minor: 5 };

/// The first series that sets an empty `depends` to `['base']` for every module but `base`
/// (`saas~18.2`).
pub const DEPENDS_BASE: Series = Series { major: 18, minor: 2 };

/// The keys Odoo loads a module's files from in `series`, in its load order.
pub fn loaded_keys(series: Option<Series>) -> impl Iterator<Item = &'static str> {
    DATA_KEYS.into_iter().chain(DEMO_KEYS).filter(move |k| reads(k, series))
}

/// The `auto_install` key as written: `True` waits on every depend. The index reads `Listed` by series,
/// as only from `saas~12.4` does Odoo take a list for the depends it waits on.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AutoInstall {
    #[default]
    Off,
    Depends,
    Listed(Vec<Spanned<String>>),
}

impl AutoInstall {
    /// A collection with an entry that is not a string literal names unknown triggers, so it reads as `Off`.
    fn read(loc: &Source, value: &Expr) -> Self {
        let entries = match value {
            Expr::BooleanLiteral(b) if b.value => return Self::Depends,
            Expr::List(l) => &l.elts[..],
            Expr::Tuple(t) => &t.elts[..],
            Expr::Set(s) => &s.elts[..],
            _ => return Self::Off,
        };
        if entries.iter().any(|e| str_lit(e).is_none()) {
            return Self::Off;
        }
        Self::Listed(list(loc, value))
    }
}

/// What an entry of a bundle's list does to the bundle, as Odoo's asset loader names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Directive {
    Append,
    Prepend,
    Before,
    After,
    Replace,
    Remove,
    Include,
}

/// An entry of a bundle's list, its path and target without a leading `/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetEntry {
    pub directive: Directive,
    /// The file `before`, `after` and `replace` place the path relative to.
    pub target: Option<String>,
    /// A path or glob, or for `include` the name of a bundle.
    pub path: String,
}

/// A bundle of the manifest's `assets`, at its key.
#[derive(Debug, Serialize, Deserialize)]
pub struct Bundle {
    pub name: Spanned<String>,
    /// The entries Odoo applies, in list order.
    pub entries: Vec<AssetEntry>,
    /// What `asset_globs` reads from its list.
    pub globs: Vec<String>,
    /// The path or glob of each entry but an `include`, as written, at the string.
    pub paths: Vec<Spanned<String>>,
}

/// The `license` key's value, at the value.
#[derive(Debug, Serialize, Deserialize)]
enum License {
    /// An empty string, `False` or `None`, which Odoo replaces with `LGPL-3` from saas~14.5 and
    /// stores as no license before.
    Empty,
    Named(String),
    /// Any other literal, which this scan does not judge.
    Other,
}

/// The manifest keys odooscan reads, evaluated as literals; the file is never executed.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Manifest {
    pub version: Option<Spanned<String>>,
    license: Option<Spanned<License>>,
    pub depends: Vec<Spanned<String>>,
    pub data: Vec<Spanned<String>>,
    pub init_xml: Vec<String>,
    pub update_xml: Vec<String>,
    pub demo_xml: Vec<String>,
    pub demo: Vec<Spanned<String>>,
    pub category: Option<String>,
    pub installable: bool,
    /// The function `pre_init_hook` names, which Odoo runs ahead of the module's Python setup and
    /// data.
    pub pre_init_hook: Option<String>,
    pub auto_install: AutoInstall,
    /// The `countries` key lists a name.
    pub countries: bool,
    /// Each bundle `assets` gives a non-empty list.
    pub bundles: Vec<Bundle>,
    /// The entries of the `qweb` key, normalized, at the key, when its list names a file.
    pub qweb: Option<Spanned<Vec<String>>>,
    /// Entries of the list keys Odoo loads nothing from, such as `other_files`, normalized.
    pub unread: Vec<String>,
    /// The findings the manifest alone gives: OD507, OD508, OD511 and OD512.
    pub diags: Vec<RawDiag>,
}

impl Manifest {
    pub fn series(&self) -> Option<Series> {
        self.version
            .as_ref()
            .and_then(|v| Series::from_module_version(&v.value))
    }

    /// The files Odoo loads for the module in `series`, in its load order: those of the data keys
    /// the series reads, then those of its demo keys. A file listed twice appears at each place.
    pub fn loaded_files(&self, series: Option<Series>) -> impl Iterator<Item = &str> {
        self.read_files(&DATA_KEYS, series)
            .chain(self.read_files(&DEMO_KEYS, series))
    }

    /// How many entries of `loaded_files` come from the data keys, ahead of the demo keys.
    pub fn data_entries(&self, series: Option<Series>) -> usize {
        self.read_files(&DATA_KEYS, series).count()
    }

    /// The SQL files Odoo runs when it loads the data of the module in `series`, in load order.
    pub fn sql_files(&self, series: Option<Series>) -> impl Iterator<Item = &str> {
        self.read_files(&DATA_KEYS, series).filter(|f| f.ends_with(".sql"))
    }

    /// The legacy key listing `file`, a path relative to the module, that Odoo ignores in `series`,
    /// when no key it reads lists the file too.
    pub fn ignored_key(&self, file: &str, series: Option<Series>) -> Option<&'static str> {
        let lists = |key: &str| self.listed(key).any(|f| normalize(f) == file);
        let keys = DATA_KEYS.into_iter().chain(DEMO_KEYS);
        if keys.clone().any(|k| reads(k, series) && lists(k)) {
            return None;
        }
        keys.filter(|k| !reads(k, series)).find(|k| lists(k))
    }

    /// OD507 and OD508 on the license, OD511 on an `auto_install` trigger outside `depends`, and
    /// OD512 on a file listed again under `data` or `demo`. `at` is where the top expression opens.
    fn findings(&self, at: Pos, series: Option<Series>) -> Vec<RawDiag> {
        let mut diags = vec![];
        match &self.license {
            None => diags.push(RawDiag::new("OD507", at, NO_LICENSE)),
            Some(Spanned {
                value: License::Empty,
                pos,
            }) => diags.push(RawDiag::new("OD507", *pos, empty_license(series))),
            Some(Spanned {
                value: License::Named(name),
                pos,
            }) if !known_license(name, series) => diags.push(RawDiag::new(
                "OD508",
                *pos,
                format!("Odoo knows no license '{name}', so updating the module list fails"),
            )),
            Some(_) => {}
        }
        diags.extend(self.foreign_triggers(series));
        diags.extend(repeated(&self.data, "data"));
        diags.extend(repeated(&self.demo, "demo"));
        diags
    }

    /// The `auto_install` entries `depends` lacks, which fail an assertion as Odoo reads the
    /// manifest (18.0 `odoo/modules/module.py:331-338`). From saas~18.2 an empty `depends` reads
    /// as `['base']` first (20.0 `odoo/modules/module.py:471-475`), so a `base` trigger fails only
    /// before it; an unknown series reports only what fails on every series.
    fn foreign_triggers(&self, series: Option<Series>) -> Vec<RawDiag> {
        let AutoInstall::Listed(names) = &self.auto_install else {
            return vec![];
        };
        let base = self.depends.is_empty() && series.is_none_or(|s| s >= DEPENDS_BASE);
        names
            .iter()
            .filter(|n| !self.depends.iter().any(|d| d.value == n.value) && !(base && n.value == "base"))
            .map(|n| {
                let message = format!(
                    "auto_install names '{}', which is not in depends, so Odoo fails to read the manifest",
                    n.value
                );
                RawDiag::new("OD511", n.pos, message)
            })
            .collect()
    }

    fn read_files(&self, keys: &'static [&'static str], series: Option<Series>) -> impl Iterator<Item = &str> {
        keys.iter()
            .filter(move |k| reads(k, series))
            .flat_map(|k| self.listed(k))
    }

    fn listed(&self, key: &str) -> impl Iterator<Item = &str> {
        let (spanned, plain): (&[Spanned<String>], &[String]) = match key {
            "data" => (&self.data, &[]),
            "demo" => (&self.demo, &[]),
            "init_xml" => (&[], &self.init_xml),
            "update_xml" => (&[], &self.update_xml),
            "demo_xml" => (&[], &self.demo_xml),
            _ => (&[], &[]),
        };
        spanned
            .iter()
            .map(|f| f.value.as_str())
            .chain(plain.iter().map(String::as_str))
    }

    fn set(&mut self, loc: &Source, key: &str, at: Pos, value: &Expr) {
        match key {
            "version" | "category" | "installable" | "pre_init_hook" => self.set_scalar(loc, key, value),
            "license" => self.set_license(loc, value),
            "depends" | "data" | "demo" | "init_xml" | "update_xml" | "demo_xml" => self.set_lists(loc, key, value),
            "assets" => self.set_assets(loc, value),
            "qweb" => self.set_qweb(loc, at, value),
            "auto_install" | "countries" => self.set_install(loc, key, value),
            _ => self.unread.extend(names(loc, value).iter().map(|f| normalize(f))),
        }
    }

    fn set_scalar(&mut self, loc: &Source, key: &str, value: &Expr) {
        match key {
            "version" => {
                self.version = str_lit(value).map(|v| Spanned {
                    value: v.to_owned(),
                    pos: loc.at(value),
                });
            }
            "category" => self.category = str_lit(value).map(str::to_owned),
            "pre_init_hook" => self.pre_init_hook = str_lit(value).map(str::to_owned),
            "installable" => self.installable = !matches!(value, Expr::BooleanLiteral(b) if !b.value),
            _ => {}
        }
    }

    /// From saas~14.5 Odoo takes `LGPL-3` for a value that is not truthy (18.0
    /// `odoo/modules/module.py:322-324`).
    fn set_license(&mut self, loc: &Source, value: &Expr) {
        let license = match value {
            Expr::BooleanLiteral(b) if !b.value => License::Empty,
            Expr::NoneLiteral(_) => License::Empty,
            e => match str_lit(e) {
                Some("") => License::Empty,
                Some(name) => License::Named(name.to_owned()),
                None => License::Other,
            },
        };
        self.license = Some(Spanned {
            value: license,
            pos: loc.at(value),
        });
    }

    fn set_lists(&mut self, loc: &Source, key: &str, value: &Expr) {
        match key {
            "depends" => self.depends = list(loc, value),
            "data" => self.data = list(loc, value),
            "demo" => self.demo = list(loc, value),
            "init_xml" => self.init_xml = names(loc, value),
            "update_xml" => self.update_xml = names(loc, value),
            "demo_xml" => self.demo_xml = names(loc, value),
            _ => {}
        }
    }

    fn set_assets(&mut self, loc: &Source, value: &Expr) {
        let Expr::Dict(bundles) = value else {
            return;
        };
        for item in &bundles.items {
            let Expr::List(list) = &item.value else {
                continue;
            };
            let Some(key) = item.key.as_ref().filter(|_| !list.elts.is_empty()) else {
                continue;
            };
            if let Some(name) = str_lit(key) {
                let name = Spanned {
                    value: name.to_owned(),
                    pos: loc.at(key),
                };
                self.bundles.push(Bundle {
                    name,
                    entries: list.elts.iter().filter_map(asset_entry).collect(),
                    globs: asset_globs(&list.elts),
                    paths: asset_paths(loc, &list.elts),
                });
            }
        }
    }

    fn set_qweb(&mut self, loc: &Source, at: Pos, value: &Expr) {
        let files: Vec<String> = names(loc, value).iter().map(|f| normalize(f)).collect();
        // Odoo loads no data from `qweb`, so like any such key it exempts its files from OD502.
        self.unread.extend(files.iter().cloned());
        self.qweb = (!files.is_empty()).then_some(Spanned { value: files, pos: at });
    }

    fn set_install(&mut self, loc: &Source, key: &str, value: &Expr) {
        match key {
            "auto_install" => self.auto_install = AutoInstall::read(loc, value),
            "countries" => self.countries = !list(loc, value).is_empty(),
            _ => {}
        }
    }
}

/// Why the Odoo of `series` will not install a module of `version`, none when it does or when the
/// series disagree. From saas~16.3 a version is two or three numbers, maybe behind the series (18.0
/// `odoo/modules/module.py:454-466`), and from saas~18.2 also `S.x` (20.0
/// `odoo/modules/module.py:579-608`). Every series from saas~16.3 refuses four or five numbers
/// not behind the series. A saas series heads a version only as `saas~M.m`, so a plain `M.m` counts
/// as two of the version's numbers: saas~16.3 to saas~17.4 refuse four or five as invalid, saas~18.1
/// prefixes them again and fails on the parts, and later ones mark the module uninstallable (20.0
/// `:500-502`). `S` and `S.x` stay silent, since 18.0 takes only the first and saas~18.2 and later
/// only the second. On an unknown series, only the forms every series from saas~16.3 refuses count.
pub fn version_refusal(version: &str, series: Option<Series>) -> Option<String> {
    if series.is_some_and(|s| s < VERSION_FORM) {
        return None;
    }
    let number = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    let behind = series
        .map(Series::name)
        .filter(|p| version.starts_with(&format!("{p}.")));
    let taken = match behind {
        Some(prefix) => {
            let rest: Vec<&str> = version[prefix.len() + 1..].split('.').collect();
            rest.len() <= 3 && rest.iter().all(|p| number(p))
        }
        None => {
            // A saas series writes its own as `saas~M.m`, which a version of unknown series may carry.
            let bare = if series.is_none() {
                version.trim_start_matches("saas~")
            } else {
                version
            };
            let parts: Vec<&str> = bare.split('.').collect();
            let most = if series.is_some() { 3 } else { 5 };
            parts.iter().all(|p| number(p)) && (2..=most).contains(&parts.len())
        }
    };
    if taken {
        return None;
    }
    Some(match series {
        Some(s) => {
            let own = s.name();
            format!(
                "version '{version}' is not of the form x.y, x.y.z, {own}.x.y or {own}.x.y.z, so Odoo {own} will not install the module"
            )
        }
        None => format!(
            "version '{version}' is not of the form x.y or x.y.z, behind the series or not, so Odoo will not install the module"
        ),
    })
}

/// The names Odoo takes for a folder of upgrade scripts: two or three numbers, maybe behind a
/// series written `6.1`, `N.0` from 6, `N.saas~M` for N of 7 to 10, or `saas~N.m` for N from 11 but
/// not 100 to 199, and m of 1 to 9 (18.0 `odoo/modules/migration.py:23-47`).
static UPGRADE_FOLDER: LazyLock<Regex> = LazyLock::new(|| {
    let series = r"6\.1|[6-9]\.0|[1-9][0-9]+\.0|(?:7|8|9|10)\.saas~[1-9][0-9]*|saas~(?:1[1-9]|[2-9][0-9]+)\.[1-9]";
    Regex::new(&format!(r"^(?:(?:{series})\.)?[0-9]+\.[0-9]+(?:\.[0-9]+)?$")).unwrap()
});

/// Whether Odoo reads the upgrade folder `name` as a version, rather than skipping it with a
/// warning, so that it imports the folder's scripts once the module version reaches it.
pub fn upgrade_folder_named(name: &str) -> bool {
    UPGRADE_FOLDER.is_match(name)
}

/// Why the Odoo of `series` never runs the scripts of the upgrade folder `name` of a module of
/// `version`, a version `version_refusal` takes: Odoo skips a name outside `UPGRADE_FOLDER` with a
/// warning, and runs a folder only up to the module version (18.0 `odoo/modules/migration.py:103-115`,
/// `:198-211`). A name of at most three numbers takes the series and drops it again to compare, so
/// it compares with the module version without its series. `0.0.0` runs whenever the installed
/// version is below the module version as Odoo compares it (`:198-200`), which puts an `S.x` behind
/// the series again while the installed version keeps it as is: `0.0.0` then runs on every update
/// while `x` is at most the series major, and above it only on an update from an earlier series or
/// from an `x` at most the major.
pub fn upgrade_folder_refusal(name: &str, version: &str, series: Series) -> Option<String> {
    if !upgrade_folder_named(name) {
        return Some(format!(
            "folder '{name}' is not a version of two or three numbers, maybe behind a series, so Odoo skips its scripts"
        ));
    }
    if name == "0.0.0" {
        return None;
    }
    let own = &series.name();
    let adapted = if version.starts_with(&format!("{own}.")) {
        version.to_owned()
    } else {
        format!("{own}.{version}")
    };
    // Odoo compares the version as it compares a folder, so the `S.x` that saas~18.2 and later keep
    // unprefixed takes the series a second time.
    let current = version_key(&if adapted.matches('.').count() > 2 {
        adapted
    } else {
        format!("{own}.{adapted}")
    });
    let whole = name.matches('.').count() > 2;
    let folder = version_key(&if whole {
        name.to_owned()
    } else {
        format!("{own}.{name}")
    });
    let above = if whole {
        folder > current
    } else {
        folder.get(2..).unwrap_or_default() > current.get(2..).unwrap_or_default()
    };
    above.then(|| format!("folder '{name}' is above the module version {version}, so Odoo never runs its scripts"))
}

/// The order Odoo's `parse_version` gives a version of numbers and `saas~` (18.0
/// `odoo/tools/parse_version.py:12-64`): the numbers, each one up, without trailing zeros, then a
/// 0 for the end, which comes before any number.
fn version_key(version: &str) -> Vec<u64> {
    let mut key: Vec<u64> = version
        .split(|c: char| !c.is_ascii_digit())
        .filter(|p| !p.is_empty())
        .map(|p| p.parse::<u64>().unwrap_or(u64::MAX - 1) + 1)
        .collect();
    while key.last() == Some(&1) {
        key.pop();
    }
    key.push(0);
    key
}

/// OD507's message on an empty `license` in `series`.
fn empty_license(series: Option<Series>) -> &'static str {
    match series {
        Some(s) if s >= LICENSE_FALLBACK => NO_LICENSE,
        Some(_) => "the manifest's license is empty, so Odoo records no license for the module",
        None => "the manifest names no license, which Odoo reads as LGPL-3 from saas~14.5 and as no license before",
    }
}

/// Whether `ir.module.module` of `series` takes `name` for its license; one of unknown series may
/// run on any series from 10.0.
fn known_license(name: &str, series: Option<Series>) -> bool {
    LICENSES.contains(&name) && (name != "OPL-1" || series.is_none_or(|s| s >= OPL))
}

/// OD512 on each entry of `files` naming a file an earlier entry names, which Odoo loads again
/// (18.0 `odoo/modules/loading.py:41-53`).
fn repeated(files: &[Spanned<String>], key: &str) -> Vec<RawDiag> {
    let mut seen = FxHashSet::default();
    files
        .iter()
        .filter(|f| !seen.insert(normalize(&f.value)))
        .map(|f| {
            let message = format!("'{}' is listed again under {key}, so Odoo loads it twice", f.value);
            RawDiag::new("OD512", f.pos, message)
        })
        .collect()
}

/// Positions in the manifest as written, of the nodes parsed from it without its leading blanks.
struct Source<'a> {
    loc: Locator<'a>,
    blanks: TextSize,
}

impl Source<'_> {
    fn pos(&self, offset: TextSize) -> Pos {
        self.loc.pos(offset + self.blanks)
    }

    fn at(&self, node: &impl Ranged) -> Pos {
        self.pos(node.start())
    }

    fn text(&self, node: &impl Ranged) -> &str {
        self.loc.text(&(node.range() + self.blanks))
    }
}

/// Why odooscan reads no module from a manifest, in the series it read the manifest as.
#[derive(Debug)]
pub struct Rejection {
    pub error: Spanned<String>,
    pub series: Option<Series>,
    pub odoo: OdooReads,
    /// Whether the manifest leaves the module installable, as far as odooscan reads its entries.
    pub installable: bool,
}

impl Rejection {
    /// The OD000 of a checked manifest Odoo cannot read.
    pub fn diag(&self) -> RawDiag {
        RawDiag::new("OD000", self.error.pos, self.error.value.clone())
    }

    /// How the Odoo of `series` takes the manifest, read as `self` in its own series.
    pub fn taken_on(&self, series: Option<Series>) -> Taken {
        Taken {
            reads: self.odoo.on(series),
            installable: self.installable,
        }
    }
}

/// How the Odoo of a series takes a manifest odooscan rejects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Taken {
    /// Whether that Odoo reads the manifest.
    pub reads: bool,
    /// Whether the manifest leaves the module installable, as far as odooscan reads its entries.
    pub installable: bool,
}

/// How the Odoo of `series` takes the manifest in `bytes`, read as that series whatever it names,
/// since a module's own Odoo reads the manifests of its dependencies. A manifest one series
/// rejects may read in another, as a latin-1 one does on 10.0.
pub fn taken_as(bytes: &[u8], series: Option<Series>) -> Taken {
    match read(bytes, |_| series) {
        Ok(m) => Taken {
            reads: true,
            installable: m.installable,
        },
        Err(r) => r.taken_on(series),
    }
}

/// Whether the Odoo of the series reads a manifest odooscan rejects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OdooReads {
    No,
    /// It parses only as the Python 2 the series runs, and holds no node `literal_eval` refuses
    /// where odooscan can tell.
    AsPython2,
    /// It is an expression of neither shape odooscan reads, such as a call, that 9.0 evaluates and
    /// may update a dict with.
    AsExpression,
    /// It parses only as Python 2 and holds a node `literal_eval` refuses, or is read as
    /// `AsExpression`, so that only 9.0 reads it.
    AsPython2Expression,
}

impl OdooReads {
    /// Whether the Odoo of `series` also reads a manifest read as `self` in the series odooscan
    /// read it as. A module of another series depending on it reads it again as its own
    /// (`taken_as`).
    pub fn on(self, series: Option<Series>) -> bool {
        match self {
            OdooReads::No => false,
            OdooReads::AsPython2 => python2::runs_on(series),
            OdooReads::AsExpression | OdooReads::AsPython2Expression => series.is_some_and(|s| s < LITERAL_EVAL),
        }
    }
}

/// The manifest in `bytes`, or why the Odoo of `series` cannot read it. `series` is handed the
/// manifest's own series, none when that cannot be read. From 11.0 Odoo reads the file as UTF-8
/// with `ast.literal_eval` (18.0 `odoo/modules/module.py:312-313`, `odoo/tools/misc.py:257`). 10.0
/// hands `literal_eval` the bytes, which Python 2 takes in any encoding, and 9.0 hands them to
/// `eval`, which takes any expression. Odoo opens the file as `utf-8`, not `utf-8-sig`, so from
/// 11.0 a byte order mark reaches `literal_eval`, which refuses it.
pub fn read(bytes: &[u8], series: impl FnOnce(Option<Series>) -> Option<Series>) -> Result<Manifest, Rejection> {
    let (src, not_utf8) = text(bytes);
    let body = src.trim_start_matches([' ', '\t']);
    let loc = Source {
        loc: Locator::new(&src),
        blanks: TextSize::of(&src[..src.len() - body.len()]),
    };
    let parsed = parse_module(body);
    // The flag tells a syntax error, which may be Python 2 the series runs, from the others.
    let top = match &parsed {
        Ok(p) => top_expression(&loc, &p.syntax().body).map_err(|e| (e, false)),
        Err(e) => Err((error(loc.pos(e.location.start()), e.error.to_string()), true)),
    };
    let expr = top.as_ref().ok().copied();
    let mut manifest = expr.and_then(pairs).map(|p| entries(&loc, p));
    let series = series(manifest.as_ref().and_then(Manifest::series));
    if let (Some(m), Some(e)) = (manifest.as_mut(), expr) {
        m.diags = m.findings(loc.at(e), series);
    }
    let partial = manifest.as_ref().map(|m| m.installable);
    let reject = |(error, odoo)| Rejection {
        error,
        series,
        odoo,
        installable: partial.unwrap_or_else(|| installable(body, &loc, odoo)),
    };
    if let Some(e) = unreadable(body, &loc, not_utf8, series) {
        return Err(reject((e, OdooReads::No)));
    }
    let top = top.map_err(|(e, syntax)| {
        let python2 = syntax && python2::runs_on(series) && python2::remaining_error(body, series).is_none();
        reject(if python2 {
            python2_reads(body, &loc, series, e)
        } else {
            (e, OdooReads::No)
        })
    })?;
    literal_manifest(&loc, top, manifest, series).map_err(reject)
}

/// Whether a manifest whose entries `pairs` cannot read leaves the module installable: the last
/// `installable` of its pairs, or of the keywords of the `dict(...)` call 9.0 evaluates. Python 2
/// is parsed rewritten at the same length, so a range of the rewrite holds in `body`; the rewrite
/// spells `False` as `FALSE`, so the value is judged by its text in `body`.
fn installable(body: &str, loc: &Source, odoo: OdooReads) -> bool {
    let code = match odoo {
        OdooReads::AsPython2 | OdooReads::AsPython2Expression => Cow::Owned(python2::rewrite(body)),
        _ => Cow::Borrowed(body),
    };
    let Ok(parsed) = parse_module(&code) else {
        return true;
    };
    let Ok(top) = top_expression(loc, &parsed.syntax().body) else {
        return true;
    };
    let value = match pairs(top) {
        Some(pairs) => pairs
            .into_iter()
            .filter(|(key, _)| str_lit(key) == Some("installable"))
            .map(|(_, value)| value)
            .last(),
        None => dict_keyword(top, "installable"),
    };
    value.is_none_or(|v| &body[v.range()] != "False")
}

/// How the Odoo of `series` reads `body`, which parses only as the Python 2 it runs and fails in
/// Python 3 with `error`, kept for the notice. It is read rewritten with its literals kept, as 10.0
/// hands it to `literal_eval` and 9.0 to `eval`. A rewrite that does not parse is taken for one
/// Odoo reads.
fn python2_reads(
    body: &str,
    loc: &Source,
    series: Option<Series>,
    error: Spanned<String>,
) -> (Spanned<String>, OdooReads) {
    let code = python2::rewrite_expression(body);
    let Ok(parsed) = parse_module(&code) else {
        return (error, OdooReads::AsPython2);
    };
    let top = match top_expression(loc, &parsed.syntax().body) {
        Ok(top) => top,
        Err(statement) => return (statement, OdooReads::No),
    };
    let manifest = pairs(top).map(|p| entries(loc, p));
    match literal_manifest(loc, top, manifest, series) {
        Err((refused, OdooReads::No)) => (refused, OdooReads::No),
        Err(_) => (error, OdooReads::AsPython2Expression),
        // 9.0 does not hand it to `literal_eval`, so only it reads what that refuses.
        Ok(_) if unliteral(top, Reading::Python2).is_some() => (error, OdooReads::AsPython2Expression),
        Ok(_) => (error, OdooReads::AsPython2),
    }
}

/// The value of the last `keyword` of `top` when it is a `dict(...)` call.
fn dict_keyword<'a>(top: &'a Expr, keyword: &str) -> Option<&'a Expr> {
    let Expr::Call(call) = top else {
        return None;
    };
    if !matches!(&*call.func, Expr::Name(name) if name.id.as_str() == "dict") {
        return None;
    }
    let keywords = call.arguments.keywords.iter();
    keywords
        .filter(|k| k.arg.as_ref().is_some_and(|arg| arg.as_str() == keyword))
        .map(|k| &k.value)
        .last()
}

/// Why the Odoo of `series` cannot read the manifest as text, ahead of any syntax error, as in
/// Python. Python 3, which 11.0 and later run, refuses a U+FEFF opening `body`, after the spaces
/// and tabs `literal_eval` strips, where Ruff skips it. 9.0 and 10.0 run Python 2, so neither the
/// encoding error nor the byte order mark is reported there.
fn unreadable(body: &str, loc: &Source, not_utf8: Option<Pos>, series: Option<Series>) -> Option<Spanned<String>> {
    if python2::runs_on(series) {
        return None;
    }
    if let Some(pos) = not_utf8 {
        return Some(error(pos, "the manifest is not UTF-8"));
    }
    body.starts_with(BOM).then(|| error(loc.pos(0.into()), BOM_REFUSED))
}

/// `bytes` as text, each byte one character when they are not UTF-8, with the position of the
/// first byte that is not.
fn text(bytes: &[u8]) -> (Cow<'_, str>, Option<Pos>) {
    match decode::invalid_utf8(bytes) {
        None => (String::from_utf8_lossy(bytes), None),
        Some(pos) => (
            Cow::Owned(bytes.iter().copied().map(decode::latin1).collect()),
            Some(pos),
        ),
    }
}

/// `manifest`, read from `top`, when the Odoo of `series` reads `top` as literals it can update a
/// dict with. As in Odoo, `literal_eval` refuses a node, or Python a set item or dict key it
/// cannot hash, before `dict.update` refuses an item.
fn literal_manifest(
    loc: &Source,
    top: &Expr,
    manifest: Option<Manifest>,
    series: Option<Series>,
) -> Result<Manifest, (Spanned<String>, OdooReads)> {
    let literal = series.is_none_or(|s| s >= LITERAL_EVAL);
    let python2 = python2::runs_on(series).then_some(loc);
    let reading = if python2.is_none() {
        Reading::Python3
    } else {
        Reading::Python2
    };
    let Some(manifest) = manifest else {
        let odoo = if literal || refused_leaf(top) {
            OdooReads::No
        } else {
            OdooReads::AsExpression
        };
        return Err((
            error(
                loc.at(top),
                "neither a dict literal nor a list, tuple or set of key/value pairs",
            ),
            odoo,
        ));
    };
    if let Some((node, why)) = unliteral(top, reading).filter(|_| literal) {
        return Err((error(loc.at(node), why), OdooReads::No));
    }
    match refused_item(top, python2) {
        Some((item, why)) => Err((error(loc.at(item), why), OdooReads::No)),
        None => Ok(manifest),
    }
}

/// Whether `dict.update` refuses `top`, a manifest of neither shape, once 9.0 evaluates it: a
/// literal with no literal inside it, except an empty string or bytes, which update with nothing.
fn refused_leaf(top: &Expr) -> bool {
    let empty = match top {
        Expr::StringLiteral(s) => s.value.to_str().is_empty(),
        Expr::BytesLiteral(b) => b.value.bytes().next().is_none(),
        _ => false,
    };
    leaf(top) && !empty
}

/// The first item of a list, tuple or set `top` that Odoo cannot load, with why. Python builds a
/// set before Odoo hands it to `dict.update`, so an item it cannot hash fails first; only 9.0 to
/// 9.saas~11 reach that branch, as `unliteral` refuses such an item on every other series. An item
/// that is no literal, which 9.0 to 9.saas~11 evaluate, is not judged, nor is a set or dict inside
/// an item. When `python2` holds the manifest's source, a string is judged as Python 2 takes it.
fn refused_item<'a>(top: &'a Expr, python2: Option<&Source>) -> Option<(&'a Expr, &'static str)> {
    let mut items = sequence(top)?;
    items.retain(|i| unliteral(i, Reading::Unhashed).is_none());
    let unhashable = items.iter().find(|i| top.is_set_expr() && value(i, python2).is_none());
    if let Some(item) = unhashable {
        return Some((item, "not hashable: Python puts each item of the manifest in a set"));
    }
    let item = items.into_iter().find(|i| !pair(i, python2))?;
    Some((
        item,
        "not a key/value pair: Odoo updates a dict with each item of the manifest",
    ))
}

/// The manifest `src` holds as a series from 12.0 reads it, or the first place it refuses: one
/// expression of literals, the spaces and tabs ahead of the first line stripped.
#[cfg(test)]
pub fn parse(src: &str) -> Result<Manifest, Spanned<String>> {
    read(src.as_bytes(), |_| None).map_err(|r| r.error)
}

/// The manifest of the `(key, value)` entries it reads, skipping those whose key is no string.
/// A key given again replaces its value, as in a dict.
fn entries<'a>(loc: &Source, pairs: impl IntoIterator<Item = (&'a Expr, &'a Expr)>) -> Manifest {
    let mut m = Manifest {
        installable: true,
        ..Manifest::default()
    };
    for (key, value) in pairs {
        if let Some(name) = str_lit(key) {
            m.set(loc, name, loc.at(key), value);
        }
    }
    m
}

/// The `(key, value)` entries of a manifest `top`, none when it has neither shape Odoo loads: the
/// items of a dict, or the list and tuple pairs of a list, tuple or set. Odoo hands the value to
/// `dict.update` (18.0 `odoo/modules/module.py:313`), which takes any iterable of pairs.
fn pairs(top: &Expr) -> Option<Vec<(&Expr, &Expr)>> {
    if let Expr::Dict(dict) = top {
        return Some(
            dict.items
                .iter()
                .filter_map(|i| Some((i.key.as_ref()?, &i.value)))
                .collect(),
        );
    }
    Some(sequence(top)?.into_iter().filter_map(entry).collect())
}

/// The items of a list, tuple or set literal, or of `set()`.
fn sequence(expr: &Expr) -> Option<Vec<&Expr>> {
    if empty_set(expr) {
        return Some(vec![]);
    }
    let items = module_state::items(expr).filter(|_| !expr.is_dict_expr())?;
    Some(items.into_iter().flatten().collect())
}

/// The key and value of a list or tuple of two items. The other pairs `pair` takes, such as `'ab'`
/// or a set of two, are skipped: no manifest names a key so.
fn entry(item: &Expr) -> Option<(&Expr, &Expr)> {
    let elts = match item {
        Expr::List(l) => &l.elts[..],
        Expr::Tuple(t) => &t.elts[..],
        _ => return None,
    };
    match elts {
        [key, value] => Some((key, value)),
        _ => None,
    }
}

/// Whether `dict.update` takes `item` for a key/value pair: two characters or bytes, a list or
/// tuple of two items, or a set or dict of two distinct hashable values, as Python keeps one of
/// equal ones. A string whose length odooscan does not know is taken for a pair.
fn pair(item: &Expr, python2: Option<&Source>) -> bool {
    match item {
        Expr::StringLiteral(s) => match string(s, python2) {
            Value::Str(s) => s.chars().count() == 2,
            Value::Bytes(b) => b.len() == 2,
            _ => true,
        },
        Expr::BytesLiteral(b) => b.value.len() == 2,
        Expr::List(l) => l.elts.len() == 2,
        Expr::Tuple(t) => t.elts.len() == 2,
        Expr::Set(_) | Expr::Dict(_) => two_distinct(item, python2),
        _ => false,
    }
}

/// Whether the items or keys of a set or dict literal are hashable and hold two distinct values.
/// An unknown value may equal any other, so with one the count is taken as two when it can be.
fn two_distinct(expr: &Expr, python2: Option<&Source>) -> bool {
    let values = module_state::items(expr).and_then(|items| {
        items
            .into_iter()
            .map(|i| value(i?, python2))
            .collect::<Option<Vec<_>>>()
    });
    let Some(values) = values else {
        return false;
    };
    let (known, unknown): (Vec<_>, Vec<_>) = values.into_iter().partition(Value::known);
    let count = known
        .iter()
        .enumerate()
        .filter(|&(n, v)| !known[..n].contains(v))
        .count();
    if unknown.is_empty() {
        count == 2
    } else {
        count <= 2 && count + unknown.len() >= 2
    }
}

/// The value of a hashable literal, equal to another as in Python, where `1`, `1.0`, `1 + 0j`
/// and `True` are one value: a number that equals an int is held as that int. An int past `u64`,
/// and a number built on one, is `Unknown`: it is hashable but not compared.
#[derive(PartialEq)]
enum Value {
    Int(i128),
    Unknown,
    Real(f64, f64),
    Str(String),
    Bytes(Vec<u8>),
    None,
    Ellipsis,
    Tuple(Vec<Value>),
}

impl Value {
    fn number(re: f64, im: f64) -> Value {
        let int = re as i128;
        if im == 0.0 && int as f64 == re {
            Value::Int(int)
        } else {
            Value::Real(re, im)
        }
    }

    fn negated(self) -> Value {
        match self {
            Value::Int(n) => Value::Int(-n),
            Value::Real(re, im) => Value::Real(-re, -im),
            v => v,
        }
    }

    fn known(&self) -> bool {
        match self {
            Value::Unknown => false,
            Value::Tuple(items) => items.iter().all(Value::known),
            _ => true,
        }
    }

    fn re(&self) -> Option<f64> {
        match self {
            Value::Int(n) => Some(*n as f64),
            Value::Real(re, _) => Some(*re),
            _ => None,
        }
    }
}

/// The value of `expr` when it is a hashable literal: a `leaf` but `set()`, or a tuple of them.
fn value(expr: &Expr, python2: Option<&Source>) -> Option<Value> {
    Some(match expr {
        Expr::StringLiteral(s) => string(s, python2),
        Expr::BytesLiteral(b) => Value::Bytes(b.value.bytes().collect()),
        Expr::BooleanLiteral(b) => Value::Int(b.value.into()),
        Expr::NoneLiteral(_) => Value::None,
        Expr::EllipsisLiteral(_) => Value::Ellipsis,
        Expr::Tuple(t) => Value::Tuple(t.elts.iter().map(|e| value(e, python2)).collect::<Option<_>>()?),
        e => numeric(e)?,
    })
}

/// The value of `s`, as Python 2 takes it when `python2` holds the manifest's source. There a
/// plain string is bytes, in the file's encoding, and a `u` one is unicode, which equals and hashes
/// as the same bytes when it is ASCII. So an ASCII string is held as its bytes, and one with other
/// characters, or with an escape a plain string keeps as written, is `Unknown`.
fn string(s: &ast::ExprStringLiteral, python2: Option<&Source>) -> Value {
    let text = s.value.to_str();
    match python2 {
        None => Value::Str(text.to_owned()),
        Some(src) if text.is_ascii() && !s.value.iter().any(|p| kept_escape(src, p)) => {
            Value::Bytes(text.as_bytes().to_vec())
        }
        Some(_) => Value::Unknown,
    }
}

/// Whether `part` is a plain string holding a `\u`, `\U` or `\N` escape, which Python 2 decodes
/// only in a `u` string.
fn kept_escape(src: &Source, part: &ast::StringLiteral) -> bool {
    if !part.flags.prefix().is_empty() {
        return false;
    }
    let mut chars = src.text(part).chars();
    while let Some(c) = chars.next() {
        if c == '\\' && matches!(chars.next(), Some('u' | 'U' | 'N')) {
            return true;
        }
    }
    false
}

/// The value of a number, a signed number or a complex sum.
fn numeric(expr: &Expr) -> Option<Value> {
    match expr {
        Expr::NumberLiteral(n) => Some(number_value(&n.value)),
        Expr::UnaryOp(u) if signed(expr) => {
            let v = number_value(number(&u.operand)?);
            Some(if u.op == UnaryOp::USub { v.negated() } else { v })
        }
        Expr::BinOp(b) if complex(expr) => complex_value(b),
        _ => None,
    }
}

fn number_value(n: &Number) -> Value {
    match n {
        Number::Int(i) => i.as_u64().map_or(Value::Unknown, |n| Value::Int(n.into())),
        Number::Float(f) => Value::number(*f, 0.0),
        Number::Complex { real, imag } => Value::number(*real, *imag),
    }
}

/// The value of a complex sum `real + imaginary` or `real - imaginary`.
fn complex_value(sum: &ast::ExprBinOp) -> Option<Value> {
    let Some(Number::Complex { imag, .. }) = number(&sum.right) else {
        return None;
    };
    let im = if sum.op == Operator::Sub { -imag } else { *imag };
    match numeric(&sum.left)? {
        Value::Unknown => Some(Value::Unknown),
        re => Some(Value::number(re.re()?, im)),
    }
}

fn error(pos: Pos, message: impl Into<String>) -> Spanned<String> {
    Spanned {
        value: message.into(),
        pos,
    }
}

/// The expression of a body that is that one expression.
fn top_expression<'a>(loc: &Source, body: &'a [Stmt]) -> Result<&'a Expr, Spanned<String>> {
    let Some(first) = body.first() else {
        return Err(error(Pos { line: 1, col: 1 }, "the manifest is empty"));
    };
    if let Some(second) = body.get(1) {
        return Err(error(
            loc.at(second),
            "a second statement: the manifest is one expression",
        ));
    }
    let Stmt::Expr(e) = first else {
        return Err(error(loc.at(first), "a statement: the manifest is one expression"));
    };
    Ok(&e.value)
}

/// How `unliteral` reads a manifest.
#[derive(Clone, Copy, PartialEq)]
enum Reading {
    /// As Python 2's `ast.literal_eval`, which 10.0 calls: it knows no set and hashes each dict key.
    Python2,
    /// As Python 3's, which hashes each set item and dict key.
    Python3,
    /// As Python 3's without hashing, to tell the literal items 9.0 judges from those it evaluates.
    Unhashed,
}

/// The first key or value of `dict` that `unliteral` refuses, a `**` entry at its value. Python
/// converts a key, then its value, then hashes the key before the next one.
fn unliteral_items(dict: &ast::ExprDict, reading: Reading) -> Option<(&Expr, &'static str)> {
    dict.items.iter().find_map(|item| match &item.key {
        Some(key) => unliteral(key, reading)
            .or_else(|| unliteral(&item.value, reading))
            .or_else(|| unhashable(key, reading, NOT_HASHABLE_KEY)),
        None => Some((&item.value, NOT_LITERAL)),
    })
}

/// The first node of `expr` that `ast.literal_eval` refuses, with why, `expr` itself when it is
/// no literal. It converts in source order and, unless `reading` is `Unhashed`, hashes each set
/// item and dict key when Python does, so the node is where Python raises first.
fn unliteral(expr: &Expr, reading: Reading) -> Option<(&Expr, &'static str)> {
    if reading == Reading::Python2 && (expr.is_set_expr() || empty_set(expr)) {
        return Some((expr, NOT_LITERAL));
    }
    if leaf(expr) {
        return None;
    }
    if let Expr::Dict(dict) = expr {
        return unliteral_items(dict, reading);
    }
    let Some(items) = module_state::items(expr) else {
        return Some((expr, NOT_LITERAL));
    };
    let set = expr.is_set_expr();
    items.into_iter().flatten().find_map(|i| {
        unliteral(i, reading).or_else(|| set.then(|| unhashable(i, reading, NOT_HASHABLE_ITEM)).flatten())
    })
}

/// `item` with `why` when `reading` hashes and Python cannot hash `item`.
fn unhashable<'a>(item: &'a Expr, reading: Reading, why: &'static str) -> Option<(&'a Expr, &'static str)> {
    (reading != Reading::Unhashed && value(item, None).is_none()).then_some((item, why))
}

/// A literal that holds no other.
fn leaf(expr: &Expr) -> bool {
    module_state::scalar(expr) || expr.is_ellipsis_literal_expr() || signed(expr) || complex(expr) || empty_set(expr)
}

/// A number with a unary `+` or `-`.
fn signed(expr: &Expr) -> bool {
    matches!(expr, Expr::UnaryOp(u) if matches!(u.op, UnaryOp::UAdd | UnaryOp::USub) && u.operand.is_number_literal_expr())
}

/// `real + imaginary` or `real - imaginary`, the real part an int or a float, maybe signed.
fn complex(expr: &Expr) -> bool {
    let Expr::BinOp(b) = expr else {
        return false;
    };
    let real = |e: &Expr| matches!(number(e), Some(Number::Int(_) | Number::Float(_)));
    let left = match &*b.left {
        Expr::UnaryOp(u) if signed(&b.left) => real(&u.operand),
        e => real(e),
    };
    matches!(b.op, Operator::Add | Operator::Sub) && left && matches!(number(&b.right), Some(Number::Complex { .. }))
}

fn number(expr: &Expr) -> Option<&Number> {
    expr.as_number_literal_expr().map(|n| &n.value)
}

/// `set()`, the only call `ast.literal_eval` takes.
fn empty_set(expr: &Expr) -> bool {
    let Expr::Call(call) = expr else {
        return false;
    };
    call.arguments.is_empty() && call.func.as_name_expr().is_some_and(|n| n.id.as_str() == "set")
}

/// `rel`, relative to the module, in the one form the manifest's entries and the files on disk
/// compare in: without a leading `./`, with `/` separators.
pub fn normalize(rel: &str) -> String {
    rel.trim_start_matches("./").replace('\\', "/")
}

fn names(loc: &Source, e: &Expr) -> Vec<String> {
    list(loc, e).into_iter().map(|f| f.value).collect()
}

fn list(loc: &Source, e: &Expr) -> Vec<Spanned<String>> {
    let elts = match e {
        Expr::List(l) => &l.elts[..],
        Expr::Tuple(t) => &t.elts[..],
        Expr::Set(s) => &s.elts[..],
        _ => &[],
    };
    elts.iter()
        .filter_map(|e| {
            Some(Spanned {
                value: str_lit(e)?.to_owned(),
                pos: loc.at(e),
            })
        })
        .collect()
}

/// The path of each entry of a bundle's list but an `include`, which names a bundle: a plain entry,
/// or the last item of an `(op, ..., path)` one. A URL is left out.
fn asset_paths(loc: &Source, entries: &[Expr]) -> Vec<Spanned<String>> {
    entries
        .iter()
        .filter_map(|entry| {
            let path = match entry {
                Expr::Tuple(t) if t.elts.len() >= 2 => {
                    if t.elts.first().and_then(str_lit)? == "include" {
                        return None;
                    }
                    t.elts.last()?
                }
                e => e,
            };
            let value = str_lit(path).filter(|p| !p.contains("://"))?;
            Some(Spanned {
                value: value.to_owned(),
                pos: loc.at(path),
            })
        })
        .collect()
}

/// An entry of a bundle's list as Odoo reads one: a string appends, and a tuple or list names its
/// directive first, then the target for those that take one, then the path. Odoo raises on any
/// other shape, and a URL is no file of a module, so neither gives an entry.
fn asset_entry(entry: &Expr) -> Option<AssetEntry> {
    let items = match entry {
        Expr::Tuple(t) => &t.elts[..],
        Expr::List(l) => &l.elts[..],
        e => std::slice::from_ref(e),
    };
    let items: Vec<&str> = items.iter().map(str_lit).collect::<Option<_>>()?;
    let (directive, target, path) = match items[..] {
        [path] if matches!(entry, Expr::StringLiteral(_)) => (Directive::Append, None, path),
        [op, path] => (directive(op, false)?, None, path),
        [op, target, path] => (directive(op, true)?, Some(target), path),
        _ => return None,
    };
    let trim = |p: &str| p.trim_start_matches('/').to_owned();
    (!path.contains("://")).then(|| AssetEntry {
        directive,
        target: target.map(trim),
        path: trim(path),
    })
}

/// The directive `op` names, when its entry has a target exactly if it takes one.
fn directive(op: &str, targeted: bool) -> Option<Directive> {
    let directive = match op {
        "append" => Directive::Append,
        "prepend" => Directive::Prepend,
        "remove" => Directive::Remove,
        "include" => Directive::Include,
        "before" => Directive::Before,
        "after" => Directive::After,
        "replace" => Directive::Replace,
        _ => return None,
    };
    let takes = matches!(directive, Directive::Before | Directive::After | Directive::Replace);
    (takes == targeted).then_some(directive)
}

/// The globs of a bundle's list, whether a plain entry or the last item of an `(op, ..., glob)` one.
/// `include` names a bundle and `remove` takes files out, so neither adds anything.
fn asset_globs(entries: &[Expr]) -> Vec<String> {
    entries
        .iter()
        .filter_map(|entry| match entry {
            Expr::Tuple(t) => {
                let op = t.elts.first().and_then(str_lit)?;
                (!matches!(op, "include" | "remove")).then(|| t.elts.last().and_then(str_lit))?
            }
            e => str_lit(e),
        })
        .filter(|glob| !glob.contains("://"))
        .map(|glob| glob.trim_start_matches('/').to_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_each_entry_of_a_bundle_as_odoo_does() {
        let m = parse(
            r#"{"assets": {"web.assets_backend": [
                "x/static/src/**/*",
                ("include", "web._assets_core"),
                ("remove", "x/static/src/old.js"),
                ("after", "web/static/src/a.js", "/x/static/src/b.js"),
                ["replace", "/web/static/src/c.js", "x/static/src/c.js"],
                ("append", "x/static/src/d.js"),
                ("prepend", "x/static/src/e.js"),
                "https://cdn.example.com/lib.js",
                ("before", "x/static/src/f.js"),
                ("remove", "web/static/src/a.js", "x/static/src/g.js"),
                ("move", "x/static/src/h.js"),
                ("x/static/src/i.js",),
                ("remove", 3),
            ]}}"#,
        )
        .unwrap();
        let entry = |directive, target: Option<&str>, path: &str| AssetEntry {
            directive,
            target: target.map(str::to_owned),
            path: path.to_owned(),
        };
        assert_eq!(
            m.bundles[0].entries,
            [
                entry(Directive::Append, None, "x/static/src/**/*"),
                entry(Directive::Include, None, "web._assets_core"),
                entry(Directive::Remove, None, "x/static/src/old.js"),
                entry(Directive::After, Some("web/static/src/a.js"), "x/static/src/b.js"),
                entry(Directive::Replace, Some("web/static/src/c.js"), "x/static/src/c.js"),
                entry(Directive::Append, None, "x/static/src/d.js"),
                entry(Directive::Prepend, None, "x/static/src/e.js"),
            ]
        );
        let globs = &m.bundles[0].globs;
        assert_eq!(globs[..2], ["x/static/src/**/*", "x/static/src/b.js"]);
    }

    #[test]
    fn reads_the_bundles_and_the_qweb_key() {
        let m = parse(
            r#"{"qweb": ["static/src/xml/a.xml"],
                "assets": {"web.assets_qweb": ["x/static/src/xml/*.xml"], "web.assets_tests": []}}"#,
        )
        .unwrap();
        let qweb = m.qweb.unwrap();
        assert_eq!(
            (qweb.value, qweb.pos),
            (vec!["static/src/xml/a.xml".to_owned()], Pos { line: 1, col: 2 })
        );
        let bundles: Vec<_> = m
            .bundles
            .iter()
            .map(|b| (b.name.value.as_str(), b.name.pos, &b.globs[..]))
            .collect();
        assert_eq!(
            bundles,
            [(
                "web.assets_qweb",
                Pos { line: 2, col: 28 },
                &["x/static/src/xml/*.xml".to_owned()][..]
            )]
        );
        assert_eq!(m.unread, ["static/src/xml/a.xml"]);
        assert!(parse(r#"{"qweb": []}"#).unwrap().qweb.is_none());
        assert!(parse("{}").unwrap().qweb.is_none());
    }

    #[test]
    fn reads_the_pre_init_hook_when_it_is_a_string() {
        let hook = |src: &str| parse(src).unwrap().pre_init_hook;
        assert_eq!(hook("{'pre_init_hook': '_pre_init'}").as_deref(), Some("_pre_init"));
        assert_eq!(hook("{'pre_init_hook': 3}"), None);
        assert_eq!(hook("{'post_init_hook': '_post_init'}"), None);
    }

    #[test]
    fn reads_auto_install_forms() {
        let read = |src: &str| parse(src).unwrap().auto_install;
        let web = |col| {
            AutoInstall::Listed(vec![Spanned {
                value: "web".to_owned(),
                pos: Pos { line: 1, col },
            }])
        };
        assert_eq!(read(r#"{"auto_install": True}"#), AutoInstall::Depends);
        assert_eq!(read(r#"{"auto_install": ["web"]}"#), web(19));
        assert_eq!(read(r#"{"auto_install": []}"#), AutoInstall::Listed(vec![]));
        assert_eq!(read(r#"{"auto_install": {"web"}}"#), web(19));
        assert_eq!(read(r#"{"auto_install": ["web", 1]}"#), AutoInstall::Off);
        assert_eq!(read(r#"{"auto_install": False}"#), AutoInstall::Off);
        assert_eq!(read(r#"{"name": "x"}"#), AutoInstall::Off);
    }

    /// The findings of the manifest `src` read as `series`, as `(code, line, col)`.
    fn findings(src: &str, series: Option<&str>) -> Vec<(&'static str, u32, u32)> {
        let m = read(src.as_bytes(), |_| series.and_then(Series::parse)).unwrap();
        m.diags.iter().map(|d| (d.code, d.pos.line, d.pos.col)).collect()
    }

    /// The messages of the findings of the manifest `src` read as `series`.
    fn messages(src: &str, series: Option<&str>) -> Vec<String> {
        let m = read(src.as_bytes(), |_| series.and_then(Series::parse)).unwrap();
        m.diags.into_iter().map(|d| d.message).collect()
    }

    const LICENSED: &str = r#""license": "LGPL-3""#;

    #[test]
    fn reports_a_missing_or_empty_license() {
        assert_eq!(findings(r#"{"name": "x"}"#, None), [("OD507", 1, 1)]);
        assert_eq!(findings("\n{'name': 'x'}", None), [("OD507", 2, 1)]);
        assert_eq!(findings("  {'name': 'x'}", None), [("OD507", 1, 3)]);
        for value in ["''", "False", "None"] {
            assert_eq!(
                findings(&format!("{{'license': {value}}}"), None),
                [("OD507", 1, 13)],
                "{value}"
            );
        }
        assert!(findings(&format!("{{{LICENSED}}}"), None).is_empty());
    }

    #[test]
    fn words_an_empty_license_by_series() {
        let stored = "the manifest's license is empty, so Odoo records no license for the module";
        let either =
            "the manifest names no license, which Odoo reads as LGPL-3 from saas~14.5 and as no license before";
        let empty = "{'license': False}";
        for series in ["14.0", "saas~14.4"] {
            assert_eq!(messages(empty, Some(series)), [stored], "{series}");
        }
        for series in ["saas~14.5", "18.0"] {
            assert_eq!(messages(empty, Some(series)), [NO_LICENSE], "{series}");
        }
        assert_eq!(messages(empty, None), [either]);
        assert_eq!(messages("{'name': 'x'}", Some("14.0")), [NO_LICENSE]);
    }

    #[test]
    fn reports_a_license_the_series_does_not_know() {
        assert_eq!(findings(r#"{"license": "MIT"}"#, None), [("OD508", 1, 13)]);
        assert_eq!(findings(r#"{"license": "lgpl-3"}"#, None), [("OD508", 1, 13)]);
        for license in LICENSES {
            assert!(findings(&format!("{{'license': '{license}'}}"), Some("18.0")).is_empty());
        }
        assert!(findings(r#"{"license": "OPL-1"}"#, None).is_empty());
        assert!(findings(r#"{"license": "OPL-1"}"#, Some("10.0")).is_empty());
        assert_eq!(findings(r#"{"license": "OPL-1"}"#, Some("9.0")), [("OD508", 1, 13)]);
        assert!(findings(r#"{"license": ["LGPL-3"]}"#, None).is_empty());
    }

    #[test]
    fn reports_a_trigger_outside_depends() {
        let src = |rest: &str| format!("{{{LICENSED}, {rest}}}");
        let outside = src(r#""depends": ["sale"], "auto_install": ["sale", "stock"]"#);
        assert_eq!(findings(&outside, None), [("OD511", 1, 69)]);
        assert!(findings(&src(r#""depends": ["sale"], "auto_install": ["sale"]"#), None).is_empty());
        assert!(findings(&src(r#""depends": ["sale"], "auto_install": True"#), None).is_empty());
        let empty = src(r#""depends": [], "auto_install": ["sale"]"#);
        for series in [None, Some("18.0"), Some("20.0")] {
            assert_eq!(findings(&empty, series), [("OD511", 1, 55)], "{series:?}");
        }
        let bare = src(r#""auto_install": ["base"]"#);
        for series in ["18.0", "saas~18.1"] {
            assert_eq!(findings(&bare, Some(series)), [("OD511", 1, 40)], "{series}");
        }
        for series in [Some("saas~18.2"), Some("20.0"), None] {
            assert!(findings(&bare, series).is_empty(), "{series:?}");
        }
    }

    #[test]
    fn reports_a_file_listed_again_at_the_later_entry() {
        let src = format!(
            r#"{{{LICENSED},
                "data": ["views/a.xml", "data/b.xml", "./views/a.xml", "views/a.xml"],
                "demo": ["views/a.xml", "demo/c.xml"]}}"#
        );
        assert_eq!(findings(&src, None), [("OD512", 2, 55), ("OD512", 2, 72)]);
    }

    #[test]
    fn refuses_versions_from_saas_16_3() {
        let refused =
            |version: &str, series: Option<&str>| version_refusal(version, series.and_then(Series::parse)).is_some();
        for version in ["1.0", "1.2.3", "18.0", "18.0.1", "18.0.1.0", "18.0.1.0.0"] {
            assert!(!refused(version, Some("18.0")), "{version}");
        }
        for version in [
            "1",
            "1.0-beta",
            "1.0.0rc1",
            "1..0",
            "1.2.3.4",
            "17.0.1.0.0",
            "18.0.1.2.3.4",
            "18.0.x",
        ] {
            assert!(refused(version, Some("18.0")), "{version}");
        }
        assert!(!refused("20.0.1.0.0", Some("20.0")) && refused("18.0.1.0.0", Some("20.0")));
        assert!(!refused("saas~18.1.1.0.0", Some("saas~18.1")) && refused("18.1.1.0.0", Some("saas~18.1")));
        // A saas series heads a version only as `saas~P`, so a plain `P` counts as two of its numbers.
        for (series, plain) in [
            ("saas~16.3", "16.3"),
            ("saas~17.1", "17.1"),
            ("saas~17.2", "17.2"),
            ("saas~18.1", "18.1"),
            ("saas~18.2", "18.2"),
            ("saas~19.4", "19.4"),
        ] {
            for version in [format!("{plain}.1.0"), format!("{plain}.1.0.0")] {
                assert!(refused(&version, Some(series)), "{version} on {series}");
            }
            for version in [
                plain.to_owned(),
                format!("{plain}.1"),
                format!("saas~{plain}.1.0"),
                format!("saas~{plain}.1.0.0"),
            ] {
                assert!(!refused(&version, Some(series)), "{version} on {series}");
            }
        }
        assert!(!refused("18.0.1.0.0", Some("18.0")) && !refused("16.2.1.0.0", Some("saas~16.2")));
        assert!(refused("18.0.1.0.0", Some("saas~18.1")) && refused("17.0.1.0.0", Some("saas~18.1")));
        for series in ["saas~18.1", "18.0", "saas~18.2", "20.0"] {
            for version in ["1.2.3.4", "1.2.3.4.5"] {
                assert!(refused(version, Some(series)), "{version} on {series}");
            }
        }
        assert!(!refused("saas~18.1.1.2.3", Some("saas~18.1")));
        assert!(!refused("1.0-beta", Some("saas~16.2")) && !refused("17.0.1.0.0", Some("16.0")));
        assert!(refused("1.0-beta", Some("saas~16.3")));
        assert!(refused("1.0-beta", None) && refused("1", None) && refused("1.2.3.4.5.6", None));
        assert!(!refused("1.2.3.4", None) && !refused("saas~18.1.1.0.0", None));
    }

    #[test]
    fn names_the_series_a_refused_version_must_start_with() {
        let message = |version: &str, series: &str| version_refusal(version, Series::parse(series)).unwrap();
        assert_eq!(
            message("17.0.1.0.0", "18.0"),
            "version '17.0.1.0.0' is not of the form x.y, x.y.z, 18.0.x.y or 18.0.x.y.z, so Odoo 18.0 will not install the module"
        );
        assert!(message("1", "saas~18.1").contains("saas~18.1.x.y"));
    }

    #[test]
    fn skips_an_upgrade_folder_of_another_form_or_above_the_module_version() {
        let eighteen = Series::parse("18.0").unwrap();
        let refused = |name: &str, version: &str| upgrade_folder_refusal(name, version, eighteen).is_some();
        for name in [
            "1.2.0",
            "1.1",
            "1.2",
            "17.0.1.5",
            "18.0.1.2",
            "9.0.9.0",
            "0.0.0",
            "6.1.1.0",
            "8.saas~6.1.0",
        ] {
            assert!(!refused(name, "18.0.1.2.0"), "{name}");
        }
        for name in [
            "18.0.1.3.0",
            "1.3",
            "1.2.1",
            "13.0.2",
            "19.0.1.0",
            "saas~19.5.2.2",
            "5.0.1.0",
            "v1.1",
            "17.2.1.0",
            "1",
            "1.2.3.4",
            "1.1.0.0",
            "saas~10.1.1.0",
            "saas~100.1.1.0",
            "saas~18.0.1.0",
        ] {
            assert!(refused(name, "18.0.1.2.0"), "{name}");
        }
        // A version without the series takes it, and `18.0` alone is the module version 18.0.
        assert!(!refused("1.2", "1.2.0") && refused("1.3", "1.2"));
        assert!(!refused("18.0", "18.0") && refused("18.1", "18.0"));
        // Trailing zeros do not count, on either side.
        assert!(!refused("1.2.0", "18.0.1.2") && !refused("1.2.0", "1.2") && !refused("18.0.1.2.0", "1.2"));
        // From saas~18.2 a series keeps `S.x` unprefixed, and Odoo then compares it behind the
        // series once more.
        let twenty = Series::parse("20.0").unwrap();
        let twenty_refused = |name: &str, version: &str| upgrade_folder_refusal(name, version, twenty).is_some();
        assert!(!twenty_refused("5.0", "20.0.3") && !twenty_refused("20.0.4.0", "20.0.3"));
        assert!(twenty_refused("20.0.21.0.0", "20.0.3") && !twenty_refused("1.2", "20.0.1.2"));
        let saas = Series::parse("saas~18.2").unwrap();
        let saas_refused = |name: &str, version: &str| upgrade_folder_refusal(name, version, saas).is_some();
        assert!(!saas_refused("1.0", "saas~18.2.1.0") && !saas_refused("saas~18.2.1.0", "1.0"));
        assert!(saas_refused("1.1", "saas~18.2.1.0") && saas_refused("saas~18.2.1.1", "saas~18.2.1.0"));
        assert!(!saas_refused("saas~18.2.1.1", "saas~18.2.1.1"));
        // A plain `18.2.3` is three numbers, so it takes the series in front like `1.0` does.
        assert!(
            !saas_refused("5.0", "18.2.3") && !saas_refused("18.2.3", "18.2.3") && saas_refused("18.2.4", "18.2.3")
        );
        assert!(!saas_refused("18.0.5.0", "1.0") && saas_refused("saas~18.3.1.0", "1.0"));
    }

    #[test]
    fn takes_an_upgrade_folder_named_as_a_version() {
        for name in ["1.1", "18.0.1.1", "saas~18.2.1.1"] {
            assert!(upgrade_folder_named(name), "{name}");
        }
        for name in ["v1.1", "tests", "17.2.1.0"] {
            assert!(!upgrade_folder_named(name), "{name}");
        }
    }

    #[test]
    fn names_why_odoo_skips_an_upgrade_folder() {
        let eighteen = Series::parse("18.0").unwrap();
        assert_eq!(
            upgrade_folder_refusal("v1.1", "18.0.1.2.0", eighteen).as_deref(),
            Some(
                "folder 'v1.1' is not a version of two or three numbers, maybe behind a series, so Odoo skips its scripts"
            )
        );
        assert_eq!(
            upgrade_folder_refusal("1.3", "18.0.1.2.0", eighteen).as_deref(),
            Some("folder '1.3' is above the module version 18.0.1.2.0, so Odoo never runs its scripts")
        );
    }

    #[test]
    fn reads_the_path_of_every_entry_but_an_include() {
        let m = parse(
            r#"{"assets": {"web.assets_backend": [
                "x/static/src/**/*",
                ("include", "web._assets_core"),
                ("remove", "x/static/src/old.js"),
                ("after", "web/static/src/a.js", "/x/static/src/b.js"),
                "https://cdn.example.com/lib.js",
            ]}}"#,
        )
        .unwrap();
        let paths: Vec<_> = m.bundles[0]
            .paths
            .iter()
            .map(|p| (p.value.as_str(), p.pos.line))
            .collect();
        assert_eq!(
            paths,
            [
                ("x/static/src/**/*", 2),
                ("x/static/src/old.js", 4),
                ("/x/static/src/b.js", 5)
            ]
        );
    }

    #[test]
    fn lists_the_files_a_series_loads_in_load_order() {
        let m = parse(
            r#"{"data": ["d.xml"], "init_xml": ["i.xml"], "update_xml": ["u.xml"],
                "demo": ["e.xml"], "demo_xml": ["x.xml"]}"#,
        )
        .unwrap();
        let files = |series: Option<&str>| m.loaded_files(series.and_then(Series::parse)).collect::<Vec<_>>();
        assert_eq!(files(Some("14.0")), ["i.xml", "u.xml", "d.xml", "x.xml", "e.xml"]);
        assert_eq!(files(Some("saas~15.1")), ["i.xml", "u.xml", "d.xml", "x.xml", "e.xml"]);
        assert_eq!(files(Some("saas~15.2")), ["d.xml", "e.xml"]);
        assert_eq!(files(Some("17.0")), ["d.xml", "e.xml"]);
        assert_eq!(files(Some("19.0")), ["i.xml", "d.xml", "e.xml"]);
        assert_eq!(files(Some("20.0")), ["d.xml", "e.xml"]);
        assert_eq!(files(None), ["i.xml", "u.xml", "d.xml", "x.xml", "e.xml"]);
    }

    #[test]
    fn lists_the_sql_files_of_the_data_keys_a_series_reads() {
        let m = parse(
            r#"{"data": ["a.xml", "a.sql"], "init_xml": ["b.sql"], "update_xml": ["c.sql", "c.csv"],
                "demo": ["e.sql"]}"#,
        )
        .unwrap();
        let files = |series: Option<&str>| m.sql_files(series.and_then(Series::parse)).collect::<Vec<_>>();
        assert_eq!(files(Some("14.0")), ["b.sql", "c.sql", "a.sql"]);
        assert_eq!(files(Some("saas~15.1")), ["b.sql", "c.sql", "a.sql"]);
        assert_eq!(files(Some("saas~15.2")), ["a.sql"]);
        assert_eq!(files(Some("17.0")), ["a.sql"]);
        assert_eq!(files(Some("19.0")), ["b.sql", "a.sql"]);
        assert_eq!(files(Some("20.0")), ["a.sql"]);
        assert_eq!(files(None), ["b.sql", "c.sql", "a.sql"]);
    }

    #[test]
    fn names_the_ignored_key_listing_a_file() {
        let m = parse(
            r#"{"data": ["views/both.xml"], "init_xml": ["./views/init.xml", "views/both.xml"],
                "update_xml": ["views/update.xml"], "demo_xml": ["demo/demo.xml"]}"#,
        )
        .unwrap();
        let key = |file: &str, series: Option<&str>| m.ignored_key(file, series.and_then(Series::parse));
        assert_eq!(key("views/init.xml", Some("17.0")), Some("init_xml"));
        assert_eq!(key("views/init.xml", Some("19.0")), None);
        assert_eq!(key("views/init.xml", Some("20.0")), Some("init_xml"));
        assert_eq!(key("views/update.xml", Some("19.0")), Some("update_xml"));
        assert_eq!(key("demo/demo.xml", Some("saas~15.2")), Some("demo_xml"));
        assert_eq!(key("views/both.xml", Some("17.0")), None);
        assert_eq!(key("views/update.xml", Some("14.0")), None);
        assert_eq!(key("views/update.xml", None), None);
        assert_eq!(key("views/other.xml", Some("17.0")), None);
        assert_eq!(m.listed("other_files").count(), 0);
    }

    #[test]
    fn reads_a_set_as_odoo_iterates_it() {
        let m = parse(r#"{"data": {"views/a.xml"}, "demo": {"data/b.xml"}}"#).unwrap();
        let files: Vec<_> = m.loaded_files(Series::parse("16.0")).collect();
        assert_eq!(files, ["views/a.xml", "data/b.xml"]);
    }

    #[test]
    fn reads_countries() {
        let countries = |src: &str| parse(src).unwrap().countries;
        assert!(countries(r#"{"countries": ["be"]}"#));
        assert!(!countries(r#"{"countries": []}"#));
        assert!(!countries(r#"{"countries": True}"#));
        assert!(!countries("{}"));
    }

    /// Where `parse` refuses `src`, as `(line, col)`.
    fn refused(src: &str) -> (u32, u32) {
        let error = parse(src).unwrap_err();
        (error.pos.line, error.pos.col)
    }

    #[test]
    fn reads_the_literals_literal_eval_takes() {
        for src in [
            " {}",
            "\t{}",
            "({})",
            "# -*- coding: utf-8 -*-\n{\n    'name': 'x'  # a comment\n    ' y',\n}\n",
            "{'a': set(), 'b': -1, 'c': +1.5, 'd': 1+2j, 'e': -1-2j, 'f': ..., 'g': None, 'h': b'x'}",
            "{'a': [1, (2,), {3}, {'b': [True]}], 4: 'c',}",
        ] {
            assert!(parse(src).is_ok(), "{src:?}");
        }
    }

    #[test]
    fn refuses_a_file_that_is_not_one_expression() {
        assert_eq!(refused(""), (1, 1));
        assert_eq!(refused("# only a comment\n"), (1, 1));
        assert_eq!(refused("\"doc\"\n{}"), (2, 1));
        assert_eq!(refused("x = {}"), (1, 1));
        assert_eq!(refused("\n  {}").0, 2);
        assert_eq!(refused("{'name': 'x',\n").0, 2);
    }

    #[test]
    fn reads_a_list_tuple_or_set_of_pairs() {
        for src in [
            "[('name', 'x'), ('depends', ['base'])]",
            "(['name', 'x'], ['depends', ('base',)])",
            "{('name', 'x'), ('depends', ('base',))}",
            "{('name', 'x'), ('depends', ('base', -1, 1 + 2j, None, ...))}",
        ] {
            let depends: Vec<_> = parse(src).unwrap().depends.into_iter().map(|d| d.value).collect();
            assert_eq!(depends, ["base"], "{src}");
        }
        assert_eq!(findings("[('name', 'x')]", None), [("OD507", 1, 1)]);
    }

    #[test]
    fn reads_an_empty_list_tuple_or_set_as_an_empty_manifest() {
        for src in ["[]", "()", "set()"] {
            let m = parse(src).unwrap();
            assert!(
                m.depends.is_empty() && m.version.is_none() && m.unread.is_empty(),
                "{src}"
            );
        }
    }

    #[test]
    fn keeps_the_last_value_of_a_repeated_pair() {
        let m = parse("[('depends', ['sale']), ('depends', ['base'])]").unwrap();
        assert_eq!(m.depends.iter().map(|d| d.value.as_str()).collect::<Vec<_>>(), ["base"]);
    }

    #[test]
    fn reads_a_pair_that_is_no_list_or_tuple_or_has_no_string_key_as_setting_nothing() {
        let m = parse("['ab', b'cd', {1, 2}, {1: 2, 3: 4}, {(1, 2), 1.5}, (1, 'x')]").unwrap();
        assert!(m.depends.is_empty() && m.version.is_none() && m.unread.is_empty());
    }

    #[test]
    fn counts_the_distinct_values_of_a_set_or_dict_pair() {
        assert_eq!(refused("[{1, 1}]"), (1, 2));
        assert_eq!(refused("[{1: 2, 1: 3}]"), (1, 2));
        assert_eq!(refused("[{1, True}]"), (1, 2));
        assert_eq!(refused("[{0, -0.0, False, 0j}]"), (1, 2));
        assert_eq!(refused("[{(1, 'a'), (1.0, 'a')}]"), (1, 2));
        assert_eq!(refused("[{1 + 0j, 1.0}]"), (1, 2));
        assert_eq!(refused("[{-1, 1}, {[1], 2}]"), (1, 12));
        assert!(parse("[{1, 1.5}, {'a': 1, b'a': 2}, {-1, 1}, {1 + 1j, 1}]").is_ok());
    }

    #[test]
    fn hashes_an_int_past_u64_without_comparing_it() {
        assert!(parse("{('a', 18446744073709551616 + 1j)}").is_ok());
        assert!(parse("[{18446744073709551616 + 1j, 1}, {18446744073709551616, 1.8446744073709552e19}]").is_ok());
        assert!(parse("[{0x10000000000000000, 18446744073709551616}, {100000000000000000000, 1e20}]").is_ok());
        assert_eq!(refused("[{18446744073709551616}]"), (1, 2));
        assert_eq!(refused("[{18446744073709551616, 1, 2, 3}]"), (1, 2));
    }

    #[test]
    fn refuses_a_set_item_that_is_not_hashable() {
        assert_eq!(refused("{('name', 'x'), ('depends', ['base'])}"), (1, 17));
        assert_eq!(refused("{['name', 'x']}"), (1, 2));
        assert_eq!(refused("{('a', set())}"), (1, 2));
        let error = parse("{('a', {'b': 1})}").unwrap_err();
        assert!(error.value.starts_with("not hashable"), "{}", error.value);
    }

    #[test]
    fn refuses_an_unhashable_item_of_a_nested_set() {
        let why = |src: &str, series: &str| parse_bytes(src.as_bytes(), series).unwrap_err().value;
        assert!(why("{'depends': {['base']}}", "18.0").starts_with("not hashable"));
        assert!(why("{'depends': {['base']}}", "10.0").starts_with("not a literal"));
        assert_eq!(refused("{'depends': {['base']}}"), (1, 14));
        assert_eq!(refused("[('name', 'x'), ('depends', {['base']})]"), (1, 30));
        assert_eq!(refused("{'a': {{'b': 1}}}"), (1, 8));
        assert_eq!(refused("{'a': {{1}}}"), (1, 8));
        assert_eq!(refused("{'a': {set()}}"), (1, 8));
        assert_eq!(refused("{'a': {(['x'],)}}"), (1, 8));
        assert_eq!(refused("{'a': [{1: [{[2]}]}]}"), (1, 14));
        assert!(
            parse("[{-1, 1}, {[1], 2}]")
                .unwrap_err()
                .value
                .starts_with("not hashable")
        );
        for src in [
            "{'depends': {('base',)}}",
            "{'a': {(1, 'x'), None, ..., 1 + 2j, 18446744073709551616}}",
            "[('depends', {('base',)})]",
        ] {
            assert!(parse(src).is_ok(), "{src}");
            assert!(parse_bytes(src.as_bytes(), "18.0").is_ok(), "{src}");
        }
        // literal_eval raises at the first node it cannot convert or hash, in source order.
        for (src, col, why) in [
            ("{'a': {[1]}, 'b': NAME}", 8, "not hashable"),
            ("{'a': NAME, 'b': {[1]}}", 7, "not a literal"),
            ("{'a': {{1}, ({[2]},)}}", 8, "not hashable"),
        ] {
            let error = parse(src).unwrap_err();
            assert_eq!((error.pos.col, error.value.starts_with(why)), (col, true), "{src}");
        }
    }

    #[test]
    fn refuses_an_unhashable_dict_key() {
        for src in ["{'a': {[1]: 2}}", "{[1]: 2}", "{'a': {(1, [2]): 2}, 'b': NAME}"] {
            let error = parse(src).unwrap_err();
            assert_eq!(error.value, NOT_HASHABLE_KEY, "{src}");
            assert_eq!(
                parse_bytes(src.as_bytes(), "10.0").unwrap_err().value,
                NOT_HASHABLE_KEY,
                "{src}"
            );
        }
        assert_eq!(refused("{'a': {[1]: 2}}"), (1, 8));
        assert_eq!(refused("{[1]: 2}"), (1, 2));
        assert_eq!(refused("{'a': {(1, [2]): 2}, 'b': NAME}"), (1, 8));
        // Python converts the value before it hashes the key.
        assert_eq!(parse("{[1]: NAME}").unwrap_err().value, NOT_LITERAL);
        assert_eq!(refused("{[1]: NAME}"), (1, 7));
        assert_eq!(parse("{[1]: {[2]}}").unwrap_err().value, NOT_HASHABLE_ITEM);
        assert_eq!(refused("{[1]: {[2]}}"), (1, 8));
        for src in ["{'a': {(1, 'x'): 2, None: 3, -1.5: 4}}", "[('a', {(1,): 2})]"] {
            assert!(parse(src).is_ok(), "{src}");
            assert!(parse_bytes(src.as_bytes(), "10.0").is_ok(), "{src}");
        }
        assert!(parse_bytes(b"{'a': {[1]: 2}}", "9.0").is_ok());
        assert!(parse_bytes(b"[('a', {[1]: 2})]", "9.0").is_ok());
        assert!(parse_bytes(b"{[1]: 2}", "9.0").is_ok());
    }

    #[test]
    fn refuses_an_item_that_is_not_a_pair() {
        assert_eq!(refused("[1, 2]"), (1, 2));
        assert_eq!(refused("[('a',)]"), (1, 2));
        assert_eq!(refused("[('name', 'x'), ('a', 1, 2)]"), (1, 17));
        assert_eq!(refused("['abc']"), (1, 2));
        let error = parse("[('a', f'')]").unwrap_err();
        assert_eq!((error.pos.col, error.value.starts_with("not a literal")), (8, true));
    }

    #[test]
    fn refuses_a_top_expression_of_neither_shape() {
        assert_eq!(refused("5"), (1, 1));
        assert_eq!(refused("'ab'"), (1, 1));
        assert_eq!(refused("dict(name='x')"), (1, 1));
    }

    #[test]
    fn refuses_a_key_or_value_that_is_not_a_literal() {
        assert_eq!(refused("  {'a': OTHER}"), (1, 9));
        assert_eq!(refused("{'a': 1, **{}}"), (1, 12));
        assert_eq!(refused("{'a': f''}"), (1, 7));
        assert_eq!(refused("{'a': 'x' f'y'}"), (1, 7));
        assert_eq!(refused("{('a', b): 1}"), (1, 8));
        assert_eq!(refused("{'a': [1, *b]}"), (1, 11));
        assert_eq!(refused("{'a': set([1])}"), (1, 7));
        assert_eq!(refused("{'a': 1 + 2}"), (1, 7));
        assert_eq!(refused("{'a': 1j + 2}"), (1, 7));
        assert_eq!(refused("{'a': -True}"), (1, 7));
        assert_eq!(refused("{'a': - -1}"), (1, 7));
    }

    #[test]
    fn refuses_a_file_that_is_not_utf_8() {
        let error = parse_bytes(b"{'name': 'r\xe9sum\xe9'}", "11.0").unwrap_err();
        assert_eq!(error.pos, Pos { line: 1, col: 12 });
        assert!(parse_bytes("{'name': 'r\u{e9}sum\u{e9}'}".as_bytes(), "11.0").is_ok());
    }

    #[test]
    fn refuses_a_manifest_starting_with_a_byte_order_mark() {
        let bom = b"\xef\xbb\xbf{'name': 'x'}";
        for series in ["11.0", "saas~11.1", "saas~11.5", "12.0", "18.0"] {
            assert_eq!(
                parse_bytes(bom, series).unwrap_err().pos,
                Pos { line: 1, col: 1 },
                "{series}"
            );
            assert_eq!(odoo_reads(bom, series), Some(OdooReads::No), "{series}");
        }
        assert_eq!(parse("\u{feff}{'name': 'x'}").unwrap_err().value, BOM_REFUSED);
        for series in ["9.0", "9.saas~11", "10.0"] {
            assert!(parse_bytes(bom, series).is_ok(), "{series}");
        }
        for series in ["11.0", "12.0"] {
            let error = parse_bytes(" \u{feff}{'name': 'x'}".as_bytes(), series).unwrap_err();
            assert_eq!(error.pos, Pos { line: 1, col: 2 }, "{series}");
        }
        assert!(parse_bytes("{'name': '\u{feff}x'}".as_bytes(), "12.0").is_ok());
        let error = parse_bytes(b"\xef\xbb\xbf{'name': 'r\xe9'}", "12.0").unwrap_err();
        assert_eq!(error.value, "the manifest is not UTF-8");
    }

    /// The manifest in `bytes` as `series` reads it, the error alone.
    fn parse_bytes(bytes: &[u8], series: &str) -> Result<Manifest, Spanned<String>> {
        read(bytes, |_| Series::parse(series)).map_err(|r| r.error)
    }

    /// How the Odoo of `series` reads `src`, none when odooscan reads it too.
    fn odoo_reads(src: &[u8], series: &str) -> Option<OdooReads> {
        read(src, |_| Series::parse(series)).err().map(|r| r.odoo)
    }

    #[test]
    fn python_2_reads_a_manifest_in_any_encoding() {
        let latin1 = b"{'category': 'r\xe9sum\xe9'}";
        let category = parse_bytes(latin1, "10.0").unwrap().category;
        assert_eq!(category.as_deref(), Some("r\u{e9}sum\u{e9}"));
        assert!(parse_bytes(latin1, "9.0").is_ok());
        assert!(parse_bytes(latin1, "11.0").is_err());
        assert!(read(b"{'version': '10.0.1.0.0', 'category': 'r\xe9'}", |own| own).is_ok());
        let error = read(b"{'version': '11.0.1.0.0', 'category': 'r\xe9'}", |own| own).unwrap_err();
        assert_eq!(error.error.pos, Pos { line: 1, col: 41 });
    }

    #[test]
    fn nine_evaluates_the_manifest() {
        assert!(parse_bytes(b"{'version': '1.' + '0', 'name': NAME}", "9.0").is_ok());
        assert_eq!(odoo_reads(b"{'name': NAME}", "10.0"), Some(OdooReads::No));
        assert_eq!(odoo_reads(b"dict(name='x')", "9.0"), Some(OdooReads::AsExpression));
        assert_eq!(odoo_reads(b"dict(name='x')", "10.0"), Some(OdooReads::No));
        assert_eq!(odoo_reads(b"[1, 2]", "9.0"), Some(OdooReads::No));
        assert_eq!(odoo_reads(b"[1, 2]", "10.0"), Some(OdooReads::No));
        assert!(parse_bytes(b"[('name', NAME)]", "9.0").is_ok());
        assert!(parse_bytes(b"{('name', NAME)}", "9.0").is_ok());
        assert!(parse_bytes(b"[{NAME, 1}]", "9.0").is_ok());
        assert!(parse_bytes(b"{'depends': {['base']}}", "9.0").is_ok());
        assert!(parse_bytes(b"[('depends', {['base']})]", "9.0").is_ok());
        assert_eq!(odoo_reads(b"{['name', 'x']}", "9.0"), Some(OdooReads::No));
        assert_eq!(odoo_reads(b"'doc'\n{}", "9.0"), Some(OdooReads::No));
        assert_eq!(odoo_reads(b"{'name': 'x',", "9.0"), Some(OdooReads::No));
        assert_eq!(odoo_reads(b"{'sequence': 0755}", "9.0"), Some(OdooReads::AsPython2));
        assert_eq!(odoo_reads(b"{'sequence': 0755}", "11.0"), Some(OdooReads::No));
    }

    #[test]
    fn nine_refuses_a_literal_dict_update_refuses() {
        for src in ["[1, 2]", "{['name', 'x']}", "1", "'ab'", "None", "[('a', 0755), 1]"] {
            assert_eq!(odoo_reads(src.as_bytes(), "9.0"), Some(OdooReads::No), "{src}");
        }
        for src in ["''", "b''", "'' ''"] {
            assert_eq!(
                odoo_reads(src.as_bytes(), "9.0"),
                Some(OdooReads::AsExpression),
                "{src}"
            );
            assert_eq!(odoo_reads(src.as_bytes(), "10.0"), Some(OdooReads::No), "{src}");
        }
    }

    #[test]
    fn python_2_reads_the_literals_of_a_python_2_manifest() {
        for src in [
            "{'sequence': 0755, 'installable': True}",
            "{'name': ur'x'}",
            "[('sequence', 10L), ('name', ur'x')]",
        ] {
            for series in ["9.0", "10.0"] {
                assert_eq!(
                    odoo_reads(src.as_bytes(), series),
                    Some(OdooReads::AsPython2),
                    "{src} {series}"
                );
            }
        }
    }

    #[test]
    fn only_nine_evaluates_a_python_2_manifest_of_other_nodes() {
        for src in [
            "dict(sequence=0755)",
            "{'sequence': 0755, 'name': 'a' + 'b'}",
            "{'sequence': 0755, 'depends': {'base'}}",
            "{'sequence': 0755, 'name': `x`}",
        ] {
            let nine = odoo_reads(src.as_bytes(), "9.0");
            assert_eq!(nine, Some(OdooReads::AsPython2Expression), "{src}");
            assert_eq!(odoo_reads(src.as_bytes(), "10.0"), Some(OdooReads::No), "{src}");
        }
        let error = read(b"{'sequence': 0755, 'name': 'a' + 'b'}", |_| Series::parse("10.0")).unwrap_err();
        assert_eq!(
            (error.error.pos, error.error.value.as_str()),
            (Pos { line: 1, col: 28 }, NOT_LITERAL)
        );
        let error = read(b"{'sequence': 0755, 'name': 'a' + 'b'}", |_| Series::parse("9.0")).unwrap_err();
        assert_eq!(error.error.pos, Pos { line: 1, col: 14 });
    }

    #[test]
    fn literal_eval_refuses_the_repr_of_a_literal() {
        let src = b"{'name': `1`, 'sequence': 0755}";
        assert_eq!(odoo_reads(src, "9.0"), Some(OdooReads::AsPython2Expression));
        let error = read(src, |_| Series::parse("10.0")).unwrap_err();
        assert_eq!(error.odoo, OdooReads::No);
        assert_eq!(
            (error.error.pos, error.error.value.as_str()),
            (Pos { line: 1, col: 10 }, NOT_LITERAL)
        );
    }

    #[test]
    fn a_python_2_statement_is_no_manifest() {
        for series in ["9.0", "10.0"] {
            let error = read(b"print 'x'", |_| Series::parse(series)).unwrap_err();
            assert_eq!(error.odoo, OdooReads::No, "{series}");
            assert_eq!(error.error.value, "a statement: the manifest is one expression");
            for src in ["ur'ab'", "ur\"\"\"doc\"\"\"\n{'sequence': 0755}"] {
                assert_eq!(
                    odoo_reads(src.as_bytes(), series),
                    Some(OdooReads::No),
                    "{src} {series}"
                );
            }
        }
        assert_eq!(odoo_reads(b"[('a', 0755), 1]", "10.0"), Some(OdooReads::No));
    }

    #[test]
    fn a_rejected_manifest_is_taken_as_the_series_asked() {
        let taken = |src: &[u8], series: &str| taken_as(src, Series::parse(series));
        let retired = b"{'sequence': 0755, 'installable': False}";
        let nine = Taken {
            reads: true,
            installable: false,
        };
        assert_eq!(taken(retired, "9.0"), nine);
        assert!(!taken(retired, "18.0").reads);
        let latin1 = b"{'category': 'r\xe9sum\xe9'}";
        let ten = Taken {
            reads: true,
            installable: true,
        };
        assert_eq!(taken(latin1, "10.0"), ten);
        assert!(!taken(latin1, "18.0").reads);
        let versioned = b"{'version': '10.0.1.0.0', 'name': 'a' + 'b'}";
        assert_eq!(taken(versioned, "9.0"), ten);
        assert!(!taken(versioned, "10.0").reads);
    }

    /// Whether the manifest `src`, which `series` rejects, leaves its module installable.
    fn rejected_installable(src: &str, series: &str) -> bool {
        read(src.as_bytes(), |_| Series::parse(series)).unwrap_err().installable
    }

    #[test]
    fn a_rejected_manifest_reads_installable() {
        let python2 = "{'sequence': 0755, 'installable': True, 'installable': False}";
        assert!(!rejected_installable(python2, "9.0"));
        assert!(!rejected_installable(
            "[('sequence', 0755), ('installable', False)]",
            "9.0"
        ));
        assert!(!rejected_installable("dict(name='x', installable=False)", "9.0"));
        assert!(!rejected_installable("dict(installable=False)", "10.0"));
        let python2_call = "dict(sequence=0755, installable=False)";
        assert_eq!(
            odoo_reads(python2_call.as_bytes(), "9.0"),
            Some(OdooReads::AsPython2Expression)
        );
        assert!(!rejected_installable(python2_call, "9.0"));
        assert!(rejected_installable("dict(sequence=0755, installable=True)", "9.0"));
        assert!(!rejected_installable(
            "[('installable', False), ('name', NAME)]",
            "10.0"
        ));
        assert!(!rejected_installable("\u{feff}{'installable': False}", "11.0"));
        assert!(rejected_installable("{'sequence': 0755}", "9.0"));
        assert!(rejected_installable("{'sequence': 0755, 'installable': True}", "9.0"));
        assert!(rejected_installable("dict(name='x', installable=True)", "9.0"));
        assert!(rejected_installable("dict(name='x')", "9.0"));
        assert!(rejected_installable("{'installable': False", "9.0"));
    }

    #[test]
    fn python_2_judges_a_string_by_its_bytes() {
        assert!(parse_bytes("['\u{e9}']".as_bytes(), "10.0").is_ok());
        assert!(parse_bytes("['\u{e9}a']".as_bytes(), "10.0").is_ok());
        assert!(parse_bytes("['\u{e9}']".as_bytes(), "11.0").is_err());
        let same_key = b"[{'a': 1, b'a': 2}]";
        assert_eq!(odoo_reads(same_key, "9.0"), Some(OdooReads::No));
        assert_eq!(odoo_reads(same_key, "10.0"), Some(OdooReads::No));
        assert_eq!(odoo_reads(same_key, "11.0"), None);
        let escaped = br"[{'\u0041': 1, 'A': 2}]";
        assert!(parse_bytes(escaped, "10.0").is_ok());
        assert!(parse_bytes(br"[{'\N{LATIN CAPITAL LETTER A}': 1, 'A': 2}]", "10.0").is_ok());
        assert_eq!(odoo_reads(escaped, "11.0"), Some(OdooReads::No));
        assert_eq!(odoo_reads(br"[{u'\u0041': 1, 'A': 2}]", "10.0"), Some(OdooReads::No));
        assert_eq!(odoo_reads(br"[{u'a': 1, 'a': 2}]", "10.0"), Some(OdooReads::No));
        assert_eq!(odoo_reads(br"[r'\u0041']", "10.0"), Some(OdooReads::No));
        assert!(parse_bytes(br"[{'\U00000041': 1, 'A': 2}]", "10.0").is_ok());
        assert_eq!(odoo_reads(br"['\\u0041']", "10.0"), Some(OdooReads::No));
        assert_eq!(odoo_reads(br"[{u'A' 'B': 1, 'AB': 2}]", "10.0"), Some(OdooReads::No));
        assert_eq!(
            odoo_reads(br"[{u'\u0041' 'B': 1, 'AB': 2}]", "10.0"),
            Some(OdooReads::No)
        );
        assert!(parse_bytes(br"[{u'A' '\u0042': 1, 'AB': 2}]", "10.0").is_ok());
    }

    #[test]
    fn ten_reads_no_set() {
        for src in [
            "{('name', 'x'), ('depends', ('base',))}",
            "set()",
            "[{1, 2}]",
            "{'depends': {'base'}}",
        ] {
            assert_eq!(odoo_reads(src.as_bytes(), "10.0"), Some(OdooReads::No), "{src}");
            assert!(parse_bytes(src.as_bytes(), "9.0").is_ok(), "{src}");
            assert!(parse_bytes(src.as_bytes(), "11.0").is_ok(), "{src}");
        }
    }

    #[test]
    fn keeps_the_entries_of_keys_nothing_loads_from() {
        let m = parse(
            r#"{"name": "x.xml", "data": ["d.xml"], "update_xml": ["u.xml"], "demo": ["e.xml"],
                "other_files": ["./data/x.xml"], "test": ("test/y.xml",)}"#,
        )
        .unwrap();
        assert_eq!(m.unread, ["data/x.xml", "test/y.xml"]);
    }
}
