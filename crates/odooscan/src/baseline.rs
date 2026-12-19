use std::collections::HashMap;
use std::path::{Path, PathBuf};

use odooscan_core::Diagnostic;
use serde::{Deserialize, Serialize};

pub const DEFAULT_FILE: &str = "odooscan-baseline.json";

/// A finding is known by its file, code and message, never its line, so editing the lines above
/// it does not bring it back.
#[derive(Serialize, Deserialize)]
struct Entry {
    path: String,
    code: String,
    message: String,
    count: usize,
}

#[derive(Serialize, Deserialize)]
struct File {
    findings: Vec<Entry>,
}

type Key = (String, String, String);

pub struct Baseline {
    /// Paths in the file are relative to it.
    dir: PathBuf,
    counts: HashMap<Key, usize>,
}

fn dir_of(path: &Path) -> PathBuf {
    let dir = path.parent().unwrap_or(Path::new(""));
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf())
}

fn key(dir: &Path, d: &Diagnostic) -> Key {
    let path = d.path.canonicalize().unwrap_or_else(|_| d.path.clone());
    let rel = path.strip_prefix(dir).unwrap_or(&path);
    let rel = rel.to_string_lossy().replace('\\', "/");
    (rel, d.code.to_owned(), d.message.clone())
}

/// The file `key` records, for a baseline in `dir`.
fn file_of(dir: &Path, key: &Key) -> PathBuf {
    // The file stores `/`, which a verbatim Windows path does not take as a separator.
    dir.join(key.0.replace('/', std::path::MAIN_SEPARATOR_STR))
}

fn write_counts(path: &Path, counts: impl IntoIterator<Item = (Key, usize)>) -> Result<(), String> {
    let mut findings: Vec<Entry> = counts
        .into_iter()
        .map(|((path, code, message), count)| Entry {
            path,
            code,
            message,
            count,
        })
        .collect();
    findings.sort_by(|a, b| (&a.path, &a.code, &a.message).cmp(&(&b.path, &b.code, &b.message)));
    let mut text = serde_json::to_string_pretty(&File { findings }).map_err(|e| e.to_string())?;
    text.push('\n');
    std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
}

impl Baseline {
    pub fn read(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let file: File = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut counts = HashMap::new();
        for e in file.findings {
            *counts.entry((e.path, e.code, e.message)).or_default() += e.count;
        }
        Ok(Self {
            dir: dir_of(path),
            counts,
        })
    }

    /// Writes `diags` sorted, so a rewrite diffs only by what changed.
    pub fn write(path: &Path, diags: &[&Diagnostic]) -> Result<(), String> {
        let dir = dir_of(path);
        let mut counts: HashMap<Key, usize> = HashMap::new();
        for d in diags {
            *counts.entry(key(&dir, d)).or_default() += 1;
        }
        write_counts(path, counts)
    }

    /// Writes the counts held, sorted as `write` sorts them.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        write_counts(path, self.counts.iter().map(|(k, n)| (k.clone(), *n)))
    }

    /// Lowers each count that `scoped` accepts, given the recorded file and code, to how often
    /// `diags` hold its finding, drops the counts left at zero and adds none. Returns how many
    /// findings it dropped.
    pub fn prune(&mut self, diags: &[&Diagnostic], scoped: impl Fn(&Path, &str) -> bool) -> usize {
        let mut found: HashMap<Key, usize> = HashMap::new();
        for d in diags {
            *found.entry(key(&self.dir, d)).or_default() += 1;
        }
        let mut removed = 0;
        for (k, n) in &mut self.counts {
            if scoped(&file_of(&self.dir, k), &k.1) {
                let kept = (*n).min(found.get(k).copied().unwrap_or(0));
                removed += *n - kept;
                *n = kept;
            }
        }
        self.counts.retain(|_, n| *n > 0);
        removed
    }

    /// Drops each finding the baseline still has a count for, and returns how many it dropped.
    /// A third identical finding in a file with two recorded is reported.
    pub fn hide(&mut self, diags: &mut Vec<&Diagnostic>) -> usize {
        let before = diags.len();
        diags.retain(|d| match self.counts.get_mut(&key(&self.dir, d)) {
            Some(n) if *n > 0 => {
                *n -= 1;
                false
            }
            _ => true,
        });
        before - diags.len()
    }

    /// After `hide`, the recorded findings that no longer occur among those `scoped` accepts: as
    /// many as `prune` drops with the same `scoped`.
    pub fn stale(&self, scoped: impl Fn(&Path, &str) -> bool) -> usize {
        let left = self.counts.iter().filter(|(k, n)| {
            // The count comes first: `Analysed::covers` resolves the path of every checked file on
            // its first call, which a baseline with nothing fixed must not pay for.
            **n > 0 && scoped(&file_of(&self.dir, k), &k.1)
        });
        left.map(|(_, n)| n).sum()
    }
}

#[cfg(test)]
mod tests {
    use odooscan_core::rules::Severity;

    use super::*;
    use crate::testing::scratch;

    fn found(path: &Path, code: &'static str, message: &str) -> Diagnostic {
        Diagnostic {
            code,
            severity: Severity::Warning,
            path: path.to_path_buf(),
            line: 1,
            column: 1,
            message: message.to_owned(),
            flow: vec![],
            related: vec![],
            fix: None,
        }
    }

    #[test]
    fn prune_lowers_the_counts_to_the_findings_left_and_adds_none() {
        let dir = scratch("baseline-prune");
        for file in ["a.py", "b.py", "c.py", "d.py"] {
            std::fs::write(dir.join(file), "").unwrap();
        }
        let [a, b, c, d] = ["a.py", "b.py", "c.py", "d.py"].map(|f| dir.join(f));
        let recorded = [
            found(&a, "OD108", "m"),
            found(&a, "OD108", "m"),
            found(&b, "OD108", "gone"),
            found(&c, "OD999", "kept"),
        ];
        let path = dir.join(DEFAULT_FILE);
        Baseline::write(&path, &recorded.iter().collect::<Vec<_>>()).unwrap();
        let left = [
            found(&a, "OD108", "m"),
            found(&a, "OD108", "new"),
            found(&d, "OD108", "m"),
        ];
        let left: Vec<&Diagnostic> = left.iter().collect();
        // `prune` passes `dir.join(rel)` on the canonical `dir`, which `starts_with(&root)` relies on.
        let root = dir.canonicalize().unwrap();
        let scoped = |p: &Path, code: &str| p.starts_with(&root) && code != "OD999";
        let mut baseline = Baseline::read(&path).unwrap();
        let removed = baseline.prune(&left, scoped);
        baseline.save(&path).unwrap();
        let file: File = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let again = Baseline::read(&path).unwrap().prune(&left, scoped);
        let _ = std::fs::remove_dir_all(&dir);
        let saved: Vec<(&str, &str, &str, usize)> = file
            .findings
            .iter()
            .map(|e| (e.path.as_str(), e.code.as_str(), e.message.as_str(), e.count))
            .collect();
        assert_eq!(saved, [("a.py", "OD108", "m", 1), ("c.py", "OD999", "kept", 1)]);
        assert_eq!((removed, again), (2, 0));
    }

    #[test]
    fn stale_counts_what_prune_drops() {
        let dir = scratch("baseline-stale");
        for file in ["a.py", "b.py"] {
            std::fs::write(dir.join(file), "").unwrap();
        }
        let [a, b] = ["a.py", "b.py"].map(|f| dir.join(f));
        let recorded = [
            found(&a, "OD108", "m"),
            found(&a, "OD108", "m"),
            found(&a, "OD108", "m"),
            found(&a, "OD999", "refused code"),
            found(&b, "OD108", "refused file"),
        ];
        let path = dir.join(DEFAULT_FILE);
        Baseline::write(&path, &recorded.iter().collect::<Vec<_>>()).unwrap();
        let left = [found(&a, "OD108", "m"), found(&a, "OD108", "new")];
        let left: Vec<&Diagnostic> = left.iter().collect();
        let scoped = |p: &Path, code: &str| p.ends_with("a.py") && code != "OD999";
        let mut baseline = Baseline::read(&path).unwrap();
        let hidden = baseline.hide(&mut left.clone());
        let stale = baseline.stale(scoped);
        let pruned = Baseline::read(&path).unwrap().prune(&left, scoped);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!((hidden, stale, pruned), (1, 2, 2));
    }

    #[test]
    fn stale_asks_nothing_about_a_finding_that_still_occurs() {
        let dir = scratch("baseline-stale-clean");
        let file = dir.join("a.py");
        std::fs::write(&file, "").unwrap();
        let recorded = found(&file, "OD108", "m");
        let path = dir.join(DEFAULT_FILE);
        Baseline::write(&path, &[&recorded]).unwrap();
        let mut baseline = Baseline::read(&path).unwrap();
        baseline.hide(&mut vec![&recorded]);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(baseline.stale(|p, _| panic!("asked about {}", p.display())), 0);
    }
}
