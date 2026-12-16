use std::collections::HashMap;
use std::iter::Peekable;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use odooscan_core::Diagnostic;

use crate::fetch;

/// The commit `oscn check --since` compares the working tree with: the merge base of the ref and
/// `HEAD`, so that commits made on the ref since the branch left it change nothing.
pub struct Base {
    name: String,
    /// The canonical top level of the working tree, which the diff names files relative to.
    top: PathBuf,
    sha: String,
}

/// The lines added or changed since a `Base`, by canonical path.
pub struct Changed {
    files: HashMap<PathBuf, Lines>,
    /// Each path a finding names, canonicalized once: an OD803 finding can name thousands.
    canonical: HashMap<PathBuf, PathBuf>,
}

/// The first line and the count of each changed run of a file.
type Runs = Vec<(u32, u32)>;

#[derive(Debug, PartialEq)]
enum Lines {
    /// An untracked file, or one git shows as binary, whose every line counts as new.
    All,
    Runs(Runs),
}

impl Base {
    pub fn find(name: &str, cwd: &Path) -> Result<Self, String> {
        let fail = |e: String| format!("--since {name}: {e}");
        let top = git(cwd, "rev-parse", &["rev-parse", "--show-toplevel"]).map_err(fail)?;
        let top = String::from_utf8_lossy(&top);
        let top = Path::new(top.trim_end_matches(['\n', '\r']));
        let top = top
            .canonicalize()
            .map_err(|e| fail(format!("{}: {e}", top.display())))?;
        let sha = git(&top, "merge-base", &["merge-base", name, "HEAD"]).map_err(fail)?;
        let sha = String::from_utf8_lossy(&sha).trim().to_owned();
        Ok(Self {
            name: name.to_owned(),
            top,
            sha,
        })
    }

    /// The working tree against the base, so that uncommitted edits count, and every untracked
    /// file that git does not ignore. The options undo each setting that would change the shape
    /// of the diff: prefixes, colour, an external or textconv driver, a relative or merged hunk,
    /// and a submodule's inline diff, whose context lines ignore `-U0`. Without rename detection,
    /// a file moved in from outside the scanned paths counts as added, so its findings are reported.
    pub fn changed(&self) -> Result<Changed, String> {
        let fail = |e: String| format!("--since {}: {e}", self.name);
        let diff = git(
            &self.top,
            "diff",
            &[
                "-c",
                "core.quotePath=false",
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--no-relative",
                "--submodule=short",
                "--no-renames",
                "-U0",
                "--inter-hunk-context=0",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                &self.sha,
                "--",
            ],
        )
        .map_err(fail)?;
        let untracked = git(
            &self.top,
            "ls-files",
            &["ls-files", "-z", "--others", "--exclude-standard"],
        )
        .map_err(fail)?;
        let mut files: HashMap<PathBuf, Lines> = parse(&diff)
            .map_err(fail)?
            .into_iter()
            .map(|(path, lines)| (join(&self.top, &path), lines))
            .collect();
        for path in untracked.split(|&b| b == 0).filter(|p| !p.is_empty()) {
            files.insert(join(&self.top, path), Lines::All);
        }
        Ok(Changed {
            files,
            canonical: HashMap::new(),
        })
    }
}

impl Changed {
    /// Whether the finding's line, a step of its flow or a related location is changed, so that a
    /// change anywhere along a flow reports the sink it reaches.
    pub fn touches(&mut self, d: &Diagnostic) -> bool {
        self.at(&d.path, d.line)
            || d.flow
                .iter()
                .chain(&d.related)
                .any(|step| self.at(&step.path, step.line))
    }

    fn at(&mut self, path: &Path, line: u32) -> bool {
        let canonical = self
            .canonical
            .entry(path.to_path_buf())
            .or_insert_with(|| path.canonicalize().unwrap_or_else(|_| path.to_path_buf()));
        match self.files.get(canonical) {
            Some(Lines::All) => true,
            Some(Lines::Runs(runs)) => runs.iter().any(|&(start, count)| line >= start && line - start < count),
            None => false,
        }
    }
}

/// Git in `dir` with the caller's environment, but for `GIT_DIFF_OPTS`, whose context length
/// overrides `-U0`, and without the optional index lock, so that a scan never fails an editor's
/// or a hook's concurrent git command.
fn git(dir: &Path, step: &str, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIFF_OPTS")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git could not run ({e})"))?;
    if out.status.success() {
        return Ok(out.stdout);
    }
    Err(format!("git {step} failed: {}", why(dir, step, &out)))
}

/// `git merge-base` exits 1 and prints nothing when it finds no shared commit, which in a shallow
/// clone may lie past the commits it fetched.
fn why(dir: &Path, step: &str, out: &Output) -> String {
    if step != "merge-base" || out.status.code() != Some(1) || !out.stderr.is_empty() {
        return fetch::error_of(out);
    }
    let shallow = git(dir, "rev-parse", &["rev-parse", "--is-shallow-repository"]);
    if shallow.is_ok_and(|s| s.starts_with(b"true")) {
        "the clone is shallow and holds no commit shared by the ref and HEAD; fetch more history, \
         such as with fetch-depth: 0"
            .to_owned()
    } else {
        "the ref shares no commit with HEAD".to_owned()
    }
}

/// `top` joined with the `/`-separated `path` one component at a time, since a verbatim Windows
/// path takes no `/` as a separator.
fn join(top: &Path, path: &[u8]) -> PathBuf {
    let mut joined = top.to_path_buf();
    for component in path.split(|&b| b == b'/') {
        joined.push(os_str(component));
    }
    joined
}

#[cfg(unix)]
fn os_str(bytes: &[u8]) -> &std::ffi::OsStr {
    std::os::unix::ffi::OsStrExt::from_bytes(bytes)
}

/// Git for Windows writes paths in UTF-8.
#[cfg(not(unix))]
fn os_str(bytes: &[u8]) -> std::ffi::OsString {
    String::from_utf8_lossy(bytes).into_owned().into()
}

/// The changed lines of each file a `-U0` diff names, by its path in the diff. Each hunk's lines
/// are skipped by the counts of its header, so that no content line reads as a header.
fn parse(diff: &[u8]) -> Result<Vec<(Vec<u8>, Lines)>, String> {
    // A deleted file's `None` keeps its hunks from landing on the file before it.
    let mut files: Vec<(Option<Vec<u8>>, Lines)> = Vec::new();
    let mut lines = diff.split(|&b| b == b'\n').peekable();
    while let Some(line) = lines.next() {
        if let Some(name) = line.strip_prefix(b"+++ ") {
            files.push((target(name), Lines::Runs(Vec::new())));
            continue;
        }
        if let Some(sides) = line.strip_prefix(b"Binary files ") {
            // `.gitattributes` belongs to the tree under review and can mark any file `-diff`, so
            // a file whose lines git does not show counts as changed on every line.
            let path = binary(sides).ok_or_else(|| {
                format!(
                    "git diff printed an unreadable binary file line: {}",
                    String::from_utf8_lossy(line)
                )
            })?;
            files.push((path, Lines::All));
            continue;
        }
        if !line.starts_with(b"@@ ") {
            continue;
        }
        let (old, (start, count)) = hunk(line).ok_or_else(|| {
            format!(
                "git diff printed an unreadable hunk header: {}",
                String::from_utf8_lossy(line)
            )
        })?;
        if count > 0
            && let Some((Some(_), Lines::Runs(runs))) = files.last_mut()
        {
            runs.push((start, count));
        }
        skip(&mut lines, old + u64::from(count));
    }
    Ok(files
        .into_iter()
        .filter_map(|(path, lines)| path.map(|p| (p, lines)))
        .collect())
}

/// The new path of `a/x and b/x differ`, or `None` for a deleted file. Without rename detection
/// both sides name the same path, so they split at the middle even when the path holds ` and `.
fn binary(sides: &[u8]) -> Option<Option<Vec<u8>>> {
    let sides = sides.strip_suffix(b" differ")?;
    let half = sides.len().saturating_sub(5) / 2;
    let (old, new) = sides.split_at(half);
    if let Some(new) = new.strip_prefix(b" and ") {
        let quote = usize::from(old.starts_with(b"\""));
        if old.len() == new.len()
            && old[..quote] == new[..quote]
            && old.get(quote..quote + 2) == Some(b"a/")
            && new.get(quote..quote + 2) == Some(b"b/")
            && old[quote + 2..] == new[quote + 2..]
        {
            return Some(target(new));
        }
    }
    // Checked after a changed file, since its path could end in ` and /dev/null`.
    if let Some(new) = sides.strip_prefix(b"/dev/null and ") {
        return Some(target(new));
    }
    sides.ends_with(b" and /dev/null").then_some(None)
}

/// Consumes the `count` lines of a hunk. `\ No newline at end of file` follows a line without
/// counting as one.
fn skip<'d>(lines: &mut Peekable<impl Iterator<Item = &'d [u8]>>, mut count: u64) {
    let marker = |l: &[u8]| l.starts_with(b"\\ ");
    while count > 0 || lines.peek().is_some_and(|l| marker(l)) {
        match lines.next() {
            None => break,
            Some(l) if marker(l) => {}
            Some(_) => count -= 1,
        }
    }
}

/// The path of a `+++` line, or `None` for `/dev/null`. Git ends a name holding a space with a
/// tab, after the closing quote of one it quotes for a control character, a quote or a backslash.
fn target(name: &[u8]) -> Option<Vec<u8>> {
    let name = name.strip_suffix(b"\t").unwrap_or(name);
    let name = match name.strip_prefix(b"\"").and_then(|n| n.strip_suffix(b"\"")) {
        Some(quoted) => unquote(quoted),
        None if name == b"/dev/null" => return None,
        None => name.to_vec(),
    };
    Some(name.strip_prefix(b"b/").map_or_else(|| name.clone(), <[u8]>::to_vec))
}

fn unquote(quoted: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(quoted.len());
    let mut bytes = quoted.iter().copied();
    while let Some(b) = bytes.next() {
        if b != b'\\' {
            out.push(b);
            continue;
        }
        let Some(escaped) = bytes.next() else { break };
        out.push(if escaped.is_ascii_digit() {
            // Git writes a control byte without a letter escape as three octal digits.
            [Some(escaped), bytes.next(), bytes.next()]
                .iter()
                .flatten()
                .fold(0u8, |n, d| n.wrapping_mul(8).wrapping_add(d.wrapping_sub(b'0')))
        } else {
            unescaped(escaped)
        });
    }
    out
}

fn unescaped(letter: u8) -> u8 {
    match letter {
        b'a' => 0x07,
        b'b' => 0x08,
        b't' => b'\t',
        b'n' => b'\n',
        b'v' => 0x0b,
        b'f' => 0x0c,
        b'r' => b'\r',
        other => other,
    }
}

/// The old line count and the new start and count of `@@ -a,b +c,d @@`, where a missing count is 1.
fn hunk(line: &[u8]) -> Option<(u64, (u32, u32))> {
    let line = std::str::from_utf8(line).ok()?;
    let mut parts = line.strip_prefix("@@ -")?.split(' ');
    let old = range(parts.next()?)?;
    let new = range(parts.next()?.strip_prefix('+')?)?;
    (parts.next()? == "@@").then_some((u64::from(old.1), new))
}

fn range(text: &str) -> Option<(u32, u32)> {
    match text.split_once(',') {
        Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
        None => Some((text.parse().ok()?, 1)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(diff: &str) -> Vec<(String, Lines)> {
        parse(diff.as_bytes())
            .unwrap()
            .into_iter()
            .map(|(p, lines)| (String::from_utf8(p).unwrap(), lines))
            .collect()
    }

    #[test]
    fn counts_default_to_one_and_a_zero_count_marks_nothing() {
        let diff = "diff --git a/m.py b/m.py\n--- a/m.py\n+++ b/m.py\n\
                    @@ -3 +3 @@\n-x\n+y\n@@ -7,2 +6,0 @@\n-a\n-b\n@@ -9,0 +9,3 @@ def f():\n+1\n+2\n+3\n";
        assert_eq!(parsed(diff), [("m.py".to_owned(), Lines::Runs(vec![(3, 1), (9, 3)]))]);
    }

    #[test]
    fn content_that_looks_like_a_header_is_skipped() {
        let diff = "diff --git a/m.py b/m.py\n--- a/m.py\n+++ b/m.py\n\
                    @@ -1,0 +1,3 @@\n++++ x\n+diff --git a/o.py b/o.py\n+@@ -1 +1 @@\n";
        assert_eq!(parsed(diff), [("m.py".to_owned(), Lines::Runs(vec![(1, 3)]))]);
    }

    #[test]
    fn a_missing_newline_marker_counts_as_no_line() {
        let diff = "diff --git a/m.py b/m.py\n--- a/m.py\n+++ b/m.py\n\
                    @@ -2 +2,2 @@\n-b\n\\ No newline at end of file\n+B\n+c\n\\ No newline at end of file\n\
                    @@ -5 +6 @@\n-e\n+E\n";
        assert_eq!(parsed(diff), [("m.py".to_owned(), Lines::Runs(vec![(2, 2), (6, 1)]))]);
    }

    #[test]
    fn quoted_and_spaced_paths_are_read_as_git_wrote_them() {
        let diff = "diff --git \"a/t\\tz.py\" \"b/t\\tz.py\"\n--- \"a/t\\tz.py\"\n+++ \"b/t\\tz\\001.py\"\n\
                    @@ -1 +1 @@\n-q\n+Q\n\
                    diff --git a/x y.py b/x y.py\n--- a/x y.py\t\n+++ b/x y.py\t\n@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(
            parsed(diff),
            [
                ("t\tz\u{1}.py".to_owned(), Lines::Runs(vec![(1, 1)])),
                ("x y.py".to_owned(), Lines::Runs(vec![(1, 1)]))
            ]
        );
    }

    #[test]
    fn a_quoted_path_holding_a_space_ends_with_a_tab_after_its_quote() {
        let diff = "diff --git \"a/x \\\"y.py\" \"b/x \\\"y.py\"\n--- \"a/x \\\"y.py\"\t\n+++ \"b/x \\\"y.py\"\t\n\
                    @@ -1 +1 @@\n-a\n+b\n\
                    diff --git \"a/b\\\\s z.py\" \"b/b\\\\s z.py\"\n--- \"a/b\\\\s z.py\"\t\n+++ \"b/b\\\\s z.py\"\t\n\
                    @@ -2 +2 @@\n-a\n+b\n";
        assert_eq!(
            parsed(diff),
            [
                ("x \"y.py".to_owned(), Lines::Runs(vec![(1, 1)])),
                ("b\\s z.py".to_owned(), Lines::Runs(vec![(2, 1)]))
            ]
        );
    }

    #[test]
    fn a_binary_file_counts_whole_and_leaves_the_file_before_it_alone() {
        let diff = "diff --git a/a.py b/a.py\n--- a/a.py\n+++ b/a.py\n@@ -1 +1 @@\n-a\n+b\n\
                    diff --git a/b and c.py b/b and c.py\nindex 1..2 100644\n\
                    Binary files a/b and c.py and b/b and c.py differ\n\
                    diff --git \"a/q\\tz.py\" \"b/q\\tz.py\"\nBinary files \"a/q\\tz.py\" and \"b/q\\tz.py\" differ\n\
                    diff --git a/n.py b/n.py\nnew file mode 100644\nBinary files /dev/null and b/n.py differ\n\
                    diff --git a/d.py b/d.py\ndeleted file mode 100644\nBinary files a/d.py and /dev/null differ\n\
                    diff --git a/c.py b/c.py\n--- a/c.py\n+++ b/c.py\n@@ -4 +4 @@\n-a\n+b\n";
        assert_eq!(
            parsed(diff),
            [
                ("a.py".to_owned(), Lines::Runs(vec![(1, 1)])),
                ("b and c.py".to_owned(), Lines::All),
                ("q\tz.py".to_owned(), Lines::All),
                ("n.py".to_owned(), Lines::All),
                ("c.py".to_owned(), Lines::Runs(vec![(4, 1)]))
            ]
        );
    }

    #[test]
    fn an_unreadable_binary_file_line_is_an_error() {
        let diff = "diff --git a/x b/y\nBinary files a/x and b/y differ\n";
        assert!(parse(diff.as_bytes()).unwrap_err().contains("Binary files a/x"));
    }

    #[test]
    fn a_deleted_file_marks_nothing_and_leaves_the_next_file_its_own() {
        let diff = "diff --git a/a.py b/a.py\n--- a/a.py\n+++ b/a.py\n@@ -1 +1 @@\n-a\n+b\n\
                    diff --git a/d.py b/d.py\ndeleted file mode 100644\n--- a/d.py\n+++ /dev/null\n\
                    @@ -1,2 +0,0 @@\n-x\n-y\n\
                    diff --git a/n.py b/n.py\nnew file mode 100644\n--- /dev/null\n+++ b/n.py\n\
                    @@ -0,0 +1,2 @@\n+x\n+y\n";
        assert_eq!(
            parsed(diff),
            [
                ("a.py".to_owned(), Lines::Runs(vec![(1, 1)])),
                ("n.py".to_owned(), Lines::Runs(vec![(1, 2)]))
            ]
        );
    }

    #[test]
    fn an_unreadable_hunk_header_is_an_error() {
        let diff = "--- a/m.py\n+++ b/m.py\n@@ -x +1 @@\n";
        assert!(parse(diff.as_bytes()).unwrap_err().contains("@@ -x +1 @@"));
    }
}
