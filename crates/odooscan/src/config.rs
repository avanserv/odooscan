use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use odooscan_core::TaintTable;
use serde::Deserialize;

const CONFIG_FILE: &str = "odooscan.toml";
const PYPROJECT: &str = "pyproject.toml";

/// The `[tool.odooscan]` table, or the whole of `odooscan.toml`. Keys mirror the `check` flags,
/// but for `require-reason` and `taint`, which no flag sets.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Config {
    pub addons_path: Vec<PathBuf>,
    pub odoo_version: Option<String>,
    pub select: Vec<String>,
    pub ignore: Vec<String>,
    pub exclude: Vec<String>,
    pub baseline: Option<PathBuf>,
    pub require_reason: bool,
    pub taint: TaintConfig,
}

/// Rows the OD7 rules follow besides their own, as dotted patterns. `sinks` maps a rule, by code or
/// name, to its patterns.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct TaintConfig {
    pub sources: Vec<String>,
    pub sanitizers: Vec<String>,
    pub sinks: BTreeMap<String, Vec<String>>,
}

impl TaintConfig {
    pub fn table(&self) -> Result<TaintTable, String> {
        let mut table = TaintTable::default();
        for pattern in &self.sources {
            table.source(pattern)?;
        }
        for pattern in &self.sanitizers {
            table.sanitizer(pattern)?;
        }
        for (rule, patterns) in &self.sinks {
            for pattern in patterns {
                table.sink(rule, pattern)?;
            }
        }
        Ok(table)
    }
}

#[derive(Deserialize)]
struct Pyproject {
    tool: Option<Tool>,
}

#[derive(Deserialize)]
struct Tool {
    odooscan: Option<Config>,
}

pub struct Loaded {
    pub config: Config,
    /// Relative paths in the file are read from here.
    pub dir: PathBuf,
}

/// The file named by `--config`, or else the nearest `odooscan.toml`, or `pyproject.toml` with a
/// `[tool.odooscan]` table, in `start` or a directory above it.
pub fn load(explicit: Option<&Path>, start: &Path) -> Result<Option<Loaded>, String> {
    if let Some(path) = explicit {
        return read(path)?
            .map(Some)
            .ok_or_else(|| format!("{}: no [tool.odooscan] table", path.display()));
    }
    for dir in start.ancestors() {
        for path in [dir.join(CONFIG_FILE), dir.join(PYPROJECT)] {
            if path.is_file()
                && let Some(loaded) = read(&path)?
            {
                return Ok(Some(loaded));
            }
        }
    }
    Ok(None)
}

fn read(path: &Path) -> Result<Option<Loaded>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let invalid = |e: toml::de::Error| format!("{}: {e}", path.display());
    let config = if path.file_name() == Some(PYPROJECT.as_ref()) {
        toml::from_str::<Pyproject>(&text)
            .map_err(invalid)?
            .tool
            .and_then(|t| t.odooscan)
    } else {
        Some(toml::from_str::<Config>(&text).map_err(invalid)?)
    };
    let dir = path.parent().unwrap_or(Path::new("")).to_path_buf();
    Ok(config.map(|mut config| {
        config.addons_path = config.addons_path.iter().map(|p| dir.join(expand_home(p))).collect();
        config.baseline = config.baseline.map(|p| dir.join(p));
        Loaded { config, dir }
    }))
}

/// The path with a leading `~` component replaced by the home directory. A shell expands only the
/// `~` that starts a word, so the later entries of `--addons-path ~/a,~/b` arrive literally.
pub fn expand_home(path: &Path) -> PathBuf {
    match (path.strip_prefix("~"), std::env::home_dir()) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => path.to_path_buf(),
    }
}

/// Gitignore-style patterns. An anchored one, such as `/migrations` or `a/b`, is relative to the
/// matcher's root; an unanchored one, such as `tests/`, matches at any depth, even outside the root.
pub struct Exclude(Option<Gitignore>);

impl Exclude {
    pub fn new(root: &Path, patterns: &[String]) -> Result<Self, String> {
        if patterns.is_empty() {
            return Ok(Self(None));
        }
        // Canonical on both sides, so a file under the root is recognised as one.
        let root = root.canonicalize().map_err(|e| format!("{}: {e}", root.display()))?;
        let mut builder = GitignoreBuilder::new(&root);
        for p in patterns {
            builder.add_line(None, p).map_err(|e| format!("exclude '{p}': {e}"))?;
        }
        builder.build().map(|g| Self(Some(g))).map_err(|e| e.to_string())
    }

    pub fn matches(&self, path: &Path) -> bool {
        self.0.is_some() && path.canonicalize().is_ok_and(|p| self.matches_canonical(&p))
    }

    /// As `matches`, for a path already canonical, which need not exist.
    pub fn matches_canonical(&self, path: &Path) -> bool {
        let Some(matcher) = &self.0 else {
            return false;
        };
        // The matcher takes a path relative to its root. One outside the root loses its absolute
        // prefix instead, so only unanchored patterns can match it.
        let rel: PathBuf = path.strip_prefix(matcher.path()).map_or_else(
            |_| {
                path.components()
                    .skip_while(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
                    .collect()
            },
            Path::to_path_buf,
        );
        matcher.matched_path_or_any_parents(&rel, false).is_ignore()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_home_replaces_only_a_leading_tilde_component() {
        let home = std::env::home_dir().unwrap();
        assert_eq!(expand_home(Path::new("~")), home);
        assert_eq!(expand_home(Path::new("~/x")), home.join("x"));
        for unchanged in ["~user/x", "/x", "x", "x/~/y"] {
            assert_eq!(expand_home(Path::new(unchanged)), Path::new(unchanged));
        }
    }
}
