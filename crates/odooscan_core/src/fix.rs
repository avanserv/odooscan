//! The rewrites a finding carries, as byte edits of the file it was found in. Offsets are the
//! parser's, into the file's bytes as read, so a BOM and CRLF line ends stay where they are.

use serde::{Deserialize, Serialize};

/// Replaces `start..end` with `replacement`, once those bytes still read `expected`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edit {
    pub start: usize,
    pub end: usize,
    pub expected: String,
    pub replacement: String,
}

/// The edits that fix one finding, applied all or none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Fix {
    pub edits: Vec<Edit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared: Option<Shared>,
}

/// Edits that several findings make right only together, such as the import that the last of them
/// leaves unused: a finding a suppression or a baseline hides keeps its code, which needs them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shared {
    pub edits: Vec<Edit>,
    /// How many fixes carry these edits, each of which must be applied before they are.
    pub among: usize,
}

impl Fix {
    pub fn new(edits: Vec<Edit>) -> Self {
        Self { edits, shared: None }
    }

    pub fn single(edit: Edit) -> Self {
        Self::new(vec![edit])
    }

    /// Whether `edit` is one of the fix's own or shared edits.
    pub fn holds(&self, edit: &Edit) -> bool {
        self.edits.contains(edit) || self.shared.as_ref().is_some_and(|s| s.edits.contains(edit))
    }

    /// The fix short of `edit`, and of a share that it leaves empty.
    pub fn without(&self, edit: &Edit) -> Self {
        let edits = self.edits.iter().filter(|e| *e != edit).cloned().collect();
        let shared = self.shared.as_ref().map(|s| Shared {
            edits: s.edits.iter().filter(|e| *e != edit).cloned().collect(),
            among: s.among,
        });
        Self {
            edits,
            shared: shared.filter(|s| !s.edits.is_empty()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Applied,
    /// The file no longer holds the text the scan read.
    Mismatch,
    /// An accepted fix touches the same bytes or starts where it does, so the order of two
    /// insertions there would be a guess.
    Overlap,
}

/// `bytes` with the fixes applied in their order, each dropped on a mismatch or an overlap with
/// one accepted before it, and what became of each. The edits a group of fixes shares follow once
/// all of the group is applied, unless they mismatch or overlap; the outcomes leave them out.
pub fn apply(bytes: &[u8], fixes: &[&Fix]) -> (Vec<u8>, Vec<Outcome>) {
    let mut accepted: Vec<&Edit> = vec![];
    let mut groups: Vec<(&Shared, usize)> = vec![];
    let outcomes = fixes
        .iter()
        .map(|candidate| {
            let outcome = judge(bytes, &candidate.edits, &accepted);
            if outcome == Outcome::Applied {
                accepted.extend(&candidate.edits);
                if let Some(shared) = &candidate.shared {
                    match groups.iter_mut().find(|(s, _)| *s == shared) {
                        Some((_, n)) => *n += 1,
                        None => groups.push((shared, 1)),
                    }
                }
            }
            outcome
        })
        .collect();
    for (shared, applied) in groups {
        if applied >= shared.among && judge(bytes, &shared.edits, &accepted) == Outcome::Applied {
            accepted.extend(&shared.edits);
        }
    }
    accepted.sort_by_key(|e| e.start);
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    for edit in accepted {
        out.extend_from_slice(&bytes[at..edit.start]);
        out.extend_from_slice(edit.replacement.as_bytes());
        at = edit.end;
    }
    out.extend_from_slice(&bytes[at..]);
    (out, outcomes)
}

fn judge(bytes: &[u8], edits: &[Edit], accepted: &[&Edit]) -> Outcome {
    let matches = |e: &Edit| e.start <= e.end && bytes.get(e.start..e.end) == Some(e.expected.as_bytes());
    if !edits.iter().all(matches) {
        return Outcome::Mismatch;
    }
    let clashes = |e: &Edit, others: &[&Edit]| {
        others
            .iter()
            .any(|o| o.start == e.start || (e.start < o.end && o.start < e.end))
    };
    let own: Vec<&Edit> = edits.iter().collect();
    let crossed = edits
        .iter()
        .enumerate()
        .any(|(i, e)| clashes(e, accepted) || clashes(e, &own[..i]));
    if crossed { Outcome::Overlap } else { Outcome::Applied }
}

/// The edit that removes `start..end` with its whole line, terminator included, when nothing but
/// blanks shares the line with it.
pub fn remove_line(src: &str, start: usize, end: usize) -> Option<Edit> {
    let line_start = indent_start(src, start, end)?;
    let rest = &src[end..];
    let trail = rest.len() - rest.trim_start_matches([' ', '\t']).len();
    let line_end = end + trail + terminator(&rest[trail..])?;
    Some(removal(src, line_start, line_end))
}

/// Comment words that a tool reads as a directive about the line the comment ends, or, on a line of
/// its own, about the lines after it. A type checker reads `type:` only where the comment starts,
/// which `directive` checks apart, as prose holds the word elsewhere.
const DIRECTIVES: &[&str] = &[
    "noqa",
    "pylint:",
    "fmt:",
    "yapf:",
    "isort:",
    "nosec",
    "nosemgrep",
    "noinspection",
    "cspell:",
    "codespell:",
    "spell-checker:",
    "pyright:",
    "mypy:",
    "pytype:",
    "pyre-ignore",
    "pyre-fixme",
    "ruff:",
    "autopep8:",
    "pragma",
    "odooscan:",
];

/// Comment words of a directive about the line after the comment, as `pylint: disable-next=` and
/// `cspell:disable-next-line`, which still mean that line when the line of the comment goes.
const NEXT_LINE_DIRECTIVES: &[&str] = &["disable-next", "next-line"];

/// The edit that removes `start..end` when only blanks precede it on its line and only blanks and
/// a `#` comment follow it: the node and those blanks, so that the comment stays at the indent of
/// the node. A directive goes with the whole line instead, since standing alone it would cover the
/// next line, as an `odooscan: ignore` does. None for a directive about the next line, which no
/// place of the comment keeps on it.
pub fn remove_before_comment(src: &str, start: usize, end: usize) -> Option<Edit> {
    let line_start = indent_start(src, start, end)?;
    let rest = &src[end..];
    let after = rest.trim_start_matches([' ', '\t']);
    let comment_start = end + rest.len() - after.len();
    if !after.starts_with('#') {
        return None;
    }
    let comment = &after[..after.find(['\n', '\r']).unwrap_or(after.len())];
    let lower = comment.to_ascii_lowercase();
    if NEXT_LINE_DIRECTIVES.iter().any(|d| lower.contains(d)) {
        return None;
    }
    if !directive(comment) {
        return Some(removal(src, start, comment_start));
    }
    let comment_end = comment_start + comment.len();
    let line_end = comment_end + terminator(&src[comment_end..])?;
    Some(removal(src, line_start, line_end))
}

/// Whether `comment`, from its `#`, holds a directive.
fn directive(comment: &str) -> bool {
    directive_at(&comment[1..]).is_some()
}

/// Where the first directive of `comment`, the text after its `#`, is: at its start when that is
/// `type:`, or at a word of `DIRECTIVES`, in any case. `odooscan:` and `noqa` count after any
/// character, as `suppress.rs` reads them.
pub(crate) fn directive_at(comment: &str) -> Option<usize> {
    let lower = comment.to_ascii_lowercase();
    if lower.trim_start_matches([' ', '\t']).starts_with("type:") {
        return Some(0);
    }
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let found = DIRECTIVES.iter().filter_map(|d| {
        let anywhere = matches!(*d, "odooscan:" | "noqa");
        let mut places = lower.match_indices(d).map(|(at, _)| at);
        places.find(|&at| {
            (anywhere || !word(lower[..at].chars().next_back()))
                && (d.ends_with(':') || !word(lower[at + d.len()..].chars().next()))
        })
    });
    found.min()
}

/// The start of the line of `start..end`, when the node spans one line and only blanks precede it.
fn indent_start(src: &str, start: usize, end: usize) -> Option<usize> {
    if src.get(start..end)?.contains(['\n', '\r']) {
        return None;
    }
    let line_start = src[..start].rfind(['\n', '\r']).map_or(0, |i| i + 1);
    src[line_start..start]
        .bytes()
        .all(|b| matches!(b, b' ' | b'\t'))
        .then_some(line_start)
}

/// The length of the line terminator that `rest` starts with, when it starts with one or is empty.
fn terminator(rest: &str) -> Option<usize> {
    match rest.as_bytes() {
        [b'\r', b'\n', ..] => Some(2),
        [b'\n' | b'\r', ..] => Some(1),
        [] => Some(0),
        _ => None,
    }
}

fn removal(src: &str, start: usize, end: usize) -> Edit {
    Edit {
        start,
        end,
        expected: src[start..end].to_owned(),
        replacement: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_edit(start: usize, end: usize, expected: &str, replacement: &str) -> Edit {
        Edit {
            start,
            end,
            expected: expected.to_owned(),
            replacement: replacement.to_owned(),
        }
    }

    fn new_fix(start: usize, end: usize, expected: &str, replacement: &str) -> Fix {
        Fix::single(new_edit(start, end, expected, replacement))
    }

    fn applied(src: &str, fixes: &[&Fix]) -> (String, Vec<Outcome>) {
        let (out, outcomes) = apply(src.as_bytes(), fixes);
        (String::from_utf8(out).unwrap(), outcomes)
    }

    #[test]
    fn fixes_apply_in_any_order_of_offsets() {
        let late = new_fix(8, 11, "baz", "qux");
        let early = new_fix(0, 3, "foo", "x");
        let (out, outcomes) = applied("foo bar baz", &[&late, &early]);
        assert_eq!(out, "x bar qux");
        assert_eq!(outcomes, [Outcome::Applied, Outcome::Applied]);
    }

    #[test]
    fn a_fix_overlapping_an_accepted_one_is_dropped_whole() {
        let first = new_fix(0, 7, "foo bar", "x");
        let second = Fix::new(vec![new_edit(8, 11, "baz", "y"), new_edit(4, 7, "bar", "z")]);
        let (out, outcomes) = applied("foo bar baz", &[&first, &second]);
        assert_eq!(out, "x baz");
        assert_eq!(outcomes, [Outcome::Applied, Outcome::Overlap]);
    }

    #[test]
    fn two_insertions_at_one_offset_keep_the_first() {
        let a = new_fix(4, 4, "", "a");
        let b = new_fix(4, 4, "", "b");
        let (out, outcomes) = applied("foo bar", &[&a, &b]);
        assert_eq!(out, "foo abar");
        assert_eq!(outcomes, [Outcome::Applied, Outcome::Overlap]);
    }

    #[test]
    fn edits_that_only_touch_both_apply() {
        let a = new_fix(0, 3, "foo", "x");
        let b = new_fix(3, 4, " ", "_");
        assert_eq!(applied("foo bar", &[&a, &b]).0, "x_bar");
    }

    #[test]
    fn a_fix_whose_text_changed_is_dropped() {
        let stale = new_fix(4, 7, "baz", "x");
        let past_end = new_fix(4, 20, "bar", "x");
        let (out, outcomes) = applied("foo bar", &[&stale, &past_end]);
        assert_eq!(out, "foo bar");
        assert_eq!(outcomes, [Outcome::Mismatch, Outcome::Mismatch]);
    }

    #[test]
    fn a_duplicate_fix_applies_once() {
        let a = new_fix(4, 7, "bar", "baz");
        let (out, outcomes) = applied("foo bar", &[&a, &a.clone()]);
        assert_eq!(out, "foo baz");
        assert_eq!(outcomes, [Outcome::Applied, Outcome::Overlap]);
    }

    #[test]
    fn bytes_outside_the_edits_are_kept() {
        let src = "\u{feff}a = 1\r\nb = 2\r\n";
        let start = src.find('b').unwrap();
        let (out, _) = applied(src, &[&new_fix(start, start + 1, "b", "c")]);
        assert_eq!(out, "\u{feff}a = 1\r\nc = 2\r\n");
    }

    /// Two fixes that rename `a` and `b`, sharing the edit that drops the import of `c`.
    fn sharing(src: &str) -> (Fix, Fix) {
        let at = |s: &str| src.find(s).unwrap();
        let shared = Shared {
            edits: vec![new_edit(at("c, "), at("c, ") + 3, "c, ", "")],
            among: 2,
        };
        let member = |name: &str| Fix {
            shared: Some(shared.clone()),
            ..new_fix(at(name), at(name) + 2, name, "x")
        };
        (member("a1"), member("b1"))
    }

    #[test]
    fn a_shared_edit_applies_once_all_its_fixes_do() {
        let src = "import c, d\na1\nb1\n";
        let (a, b) = sharing(src);
        let (out, outcomes) = applied(src, &[&a, &b]);
        assert_eq!(out, "import d\nx\nx\n");
        assert_eq!(outcomes, [Outcome::Applied, Outcome::Applied]);
    }

    #[test]
    fn a_shared_edit_waits_for_a_missing_or_dropped_fix() {
        let src = "import c, d\na1\nb1\n";
        let (a, b) = sharing(src);
        assert_eq!(
            applied(src, &[&a]),
            ("import c, d\nx\nb1\n".to_owned(), vec![Outcome::Applied])
        );
        let first = new_fix(src.find("b1").unwrap(), src.len(), "b1\n", "");
        let (out, outcomes) = applied(src, &[&first, &a, &b]);
        assert_eq!(out, "import c, d\nx\n");
        assert_eq!(outcomes, [Outcome::Applied, Outcome::Applied, Outcome::Overlap]);
    }

    #[test]
    fn a_shared_edit_that_overlaps_or_mismatches_is_skipped() {
        let src = "import c, d\na1\nb1\n";
        let (a, b) = sharing(src);
        let clashing = new_fix(src.find("c, ").unwrap(), src.find("c, ").unwrap() + 1, "c", "e");
        let (out, outcomes) = applied(src, &[&clashing, &a, &b]);
        assert_eq!(out, "import e, d\nx\nx\n");
        assert_eq!(outcomes, [Outcome::Applied; 3]);
        let stale = "import e, d\na1\nb1\n";
        let (out, outcomes) = applied(stale, &[&a, &b]);
        assert_eq!(out, "import e, d\nx\nx\n");
        assert_eq!(outcomes, [Outcome::Applied; 2]);
    }

    #[test]
    fn a_fix_without_an_edit_drops_a_share_it_empties() {
        let src = "import c, d\na1\nb1\n";
        let (a, _) = sharing(src);
        let import = a.shared.as_ref().unwrap().edits[0].clone();
        assert!(a.holds(&import) && !a.holds(&new_edit(0, 1, "i", "")));
        assert_eq!(a.without(&import), Fix::new(a.edits.clone()));
        let joined = Fix::new(vec![a.edits[0].clone(), import.clone()]);
        assert_eq!(joined.without(&import), Fix::new(a.edits.clone()));
    }

    fn removed(src: &str, node: &str) -> Option<String> {
        let start = src.find(node).unwrap();
        let removal = Fix::single(remove_line(src, start, start + node.len())?);
        Some(applied(src, &[&removal]).0)
    }

    #[test]
    fn a_node_alone_on_its_line_goes_with_the_line() {
        let src = "class A:\n    @api.multi\n    def f(self):\n";
        assert_eq!(removed(src, "@api.multi").unwrap(), "class A:\n    def f(self):\n");
        let crlf = "class A:\r\n    @api.multi  \r\n    def f(self):\r\n";
        assert_eq!(removed(crlf, "@api.multi").unwrap(), "class A:\r\n    def f(self):\r\n");
        assert_eq!(removed("x\n@api.multi", "@api.multi").unwrap(), "x\n");
    }

    #[test]
    fn a_node_sharing_its_line_stays() {
        assert_eq!(removed("    @api.multi  # keep\n", "@api.multi"), None);
        assert_eq!(removed("    x; @api.multi\n", "@api.multi"), None);
    }

    fn uncommented(src: &str, node: &str) -> Option<String> {
        let start = src.find(node).unwrap();
        let removal = Fix::single(remove_before_comment(src, start, start + node.len())?);
        Some(applied(src, &[&removal]).0)
    }

    #[test]
    fn a_comment_after_the_node_keeps_its_place() {
        let src = "class A:\n    @api.multi  # batch\n    def f(self):\n";
        assert_eq!(
            uncommented(src, "@api.multi").unwrap(),
            "class A:\n    # batch\n    def f(self):\n"
        );
        // A type checker reads `type:` only at the start of the comment.
        assert_eq!(
            uncommented("    @api.multi  # return type: dict\n", "@api.multi").unwrap(),
            "    # return type: dict\n"
        );
        let crlf = "    @api.multi\t# pragmatic\r\n    def f(self):\r\n";
        assert_eq!(
            uncommented(crlf, "@api.multi").unwrap(),
            "    # pragmatic\r\n    def f(self):\r\n"
        );
    }

    #[test]
    fn a_directive_after_the_node_goes_with_the_line() {
        for comment in [
            "# noqa",
            "# NOQA: E501",
            "# type: ignore",
            "# pylint: disable=W0101",
            "# fmt: skip",
            "# yapf: disable",
            "# isort: skip",
            "# nosec",
            "# nosemgrep: python.lang.x",
            "# noinspection PyUnresolvedReferences",
            "# cspell:disable-line",
            "# codespell:ignore",
            "# pyright: ignore[reportCallIssue]",
            "#type: ignore",
            "# pytype: disable=attribute-error",
            "# pyre-ignore[16]",
            "# pyre-fixme[6]: batch",
            "# autopep8: off",
            "# pragma: no cover",
            "# odooscan: ignore[OD107]",
            "# batch, noqa",
            "# xnoqa: OD107",
            "# see_odooscan: ignore",
        ] {
            let src = format!("    @api.multi  {comment}\r\n    def f(self):\r\n");
            assert_eq!(
                uncommented(&src, "@api.multi").unwrap(),
                "    def f(self):\r\n",
                "{comment}"
            );
        }
        assert_eq!(uncommented("x\n@api.multi # noqa", "@api.multi").unwrap(), "x\n");
    }

    #[test]
    fn a_directive_about_the_next_line_keeps_the_node() {
        for comment in [
            "# pylint: disable-next=unused-argument",
            "# cspell:disable-next-line",
            "# spell-checker: Disable-Next-Line",
        ] {
            let src = format!("    @api.multi  {comment}\n    def f(self):\n");
            assert_eq!(uncommented(&src, "@api.multi"), None, "{comment}");
        }
    }

    #[test]
    fn code_beside_the_node_keeps_the_comment_from_it() {
        assert_eq!(uncommented("    @api.multi x  # batch\n", "@api.multi"), None);
        assert_eq!(uncommented("    x; @api.multi  # batch\n", "@api.multi"), None);
    }

    #[test]
    fn a_node_without_a_comment_after_it_is_left_to_remove_line() {
        assert_eq!(uncommented("    @api.multi\n", "@api.multi"), None);
    }
}
