use std::borrow::Cow;
use std::path::Path;

use rustc_hash::FxHashSet;
use serde::{Deserialize, Serialize};

use crate::absent::Absent;
use crate::facts::{BOM, Pos, RawDiag, Spanned, Step};
use crate::fix;
use crate::index::{Index, Scope};
use crate::project::{self, Broken};
use crate::rules::{self, RULES, Rule, UNUSED_SUPPRESSION};
use crate::series::Series;

const DIRECTIVE: &str = "odooscan: ignore";
const NOQA: &str = "noqa:";

/// The start of the directives other tools read in a script's comments.
const SCRIPT_DIRECTIVES: &[&str] = &["eslint-", "@ts-", "prettier-ignore"];

/// Inline suppressions: `odooscan: ignore[OD101,OD203]`, bare `odooscan: ignore`, or `noqa: OD101`,
/// any number of them on a line. A comment alone on its line covers the next line; a trailing one
/// covers its own line.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Suppressions(Vec<Comment>);

#[derive(Debug, Serialize, Deserialize)]
struct Comment {
    /// Of `odooscan:` or `noqa:`.
    pos: Pos,
    /// The line it counts as standing on when another comment covers it: that of `pos`, unless
    /// `moved` gives the line of the entry it belongs to.
    line: u32,
    covers: u32,
    /// Whether the file has the line a comment alone on its line covers.
    related: bool,
    /// An empty list covers every rule.
    codes: Vec<Spanned<String>>,
    /// Written for odooscan alone: other linters read a `noqa`.
    own: bool,
    reasoned: bool,
}

impl Suppressions {
    pub fn parse(text: &str) -> Self {
        // A column leaves out a byte order mark that opens the file, and the mark would hide that a
        // comment opens the first line.
        let text = text.strip_prefix(BOM).unwrap_or(text);
        let count = text.lines().count() as u32;
        let lines = (1..).zip(text.lines());
        let mut comments: Vec<Comment> = lines.flat_map(|(n, line)| Comment::parse(n, line)).collect();
        for comment in &mut comments {
            comment.related = comment.covers != comment.line && comment.covers <= count;
        }
        Self(comments)
    }

    /// The suppressions with the line each covers, and the line that covers it, moved by `to`.
    pub(crate) fn moved(mut self, to: impl Fn(u32) -> u32) -> Self {
        for comment in &mut self.0 {
            comment.line = to(comment.line);
            comment.covers = to(comment.covers);
        }
        self
    }

    pub fn allows(&self, line: u32, code: &str) -> bool {
        let mut covering = self.0.iter().filter(|c| c.covers == line);
        !covering.any(|c| c.codes.is_empty() || c.names(code))
    }

    /// OD001 on each code that names no rule, or that names one `judged` accepts on the covered line
    /// while `used` finds nothing of it there, and with `require_reason` on each comment without one.
    fn unused(
        &self,
        used: impl Fn(u32, &str) -> bool,
        judged: impl Fn(u32, &Rule) -> bool,
        require_reason: bool,
    ) -> Vec<RawDiag> {
        let mut found = vec![];
        for comment in self.0.iter().filter(|c| c.own && !self.silences(c)) {
            if require_reason && !comment.reasoned {
                let message = "the suppression gives no reason; write one at the end of the comment";
                found.push(RawDiag::new(UNUSED_SUPPRESSION, comment.pos, message));
            }
            for code in &comment.codes {
                let message = match RULES.iter().find(|r| r.code == code.value) {
                    None => unknown(&code.value),
                    Some(rule) if judged(comment.covers, rule) && !used(comment.covers, rule.code) => format!(
                        "{} reports nothing on the line this comment covers, so it suppresses nothing; remove the code",
                        rule.code
                    ),
                    Some(_) => continue,
                };
                found.push(RawDiag::new(UNUSED_SUPPRESSION, code.pos, message).with_related(comment.covered()));
            }
        }
        found
    }

    /// Whether a comment names OD001 for the findings on `comment`: one on its line, itself among
    /// them, or one covering that line. A bare one does not, as it would hide that it covers nothing.
    fn silences(&self, comment: &Comment) -> bool {
        let mut naming = self.0.iter().filter(|c| c.names(UNUSED_SUPPRESSION));
        naming.any(|c| c.line == comment.line || c.covers == comment.line)
    }
}

impl Comment {
    /// The suppressions line `n` holds, in order.
    fn parse(n: u32, line: &str) -> Vec<Self> {
        let trimmed = line.trim_start();
        let standalone = ["#", "<!--", "//"].iter().any(|c| trimmed.starts_with(c));
        let pos = |at: usize| Pos {
            line: n,
            col: line[..at].chars().count() as u32 + 1,
        };
        let mut found = vec![];
        let mut from = 0;
        while let Some((at, own)) = directive_from(line, from) {
            let (codes, end) = if own { listed(line, at) } else { noqa_codes(line, at) };
            from = end;
            // A `noqa` without a code of odooscan is for other linters alone.
            if !own && codes.is_empty() {
                continue;
            }
            let codes = codes.into_iter().map(|(at, code)| Spanned {
                value: code.to_owned(),
                pos: pos(at),
            });
            found.push(Self {
                pos: pos(at),
                line: n,
                covers: if standalone { n + 1 } else { n },
                related: false,
                codes: codes.collect(),
                own,
                reasoned: own && reasoned(&line[end..]),
            });
        }
        found
    }

    fn names(&self, code: &str) -> bool {
        self.codes.iter().any(|c| c.value == code)
    }

    /// The covered line when it is not the comment's own, so that `--since` sees a change to either.
    fn covered(&self) -> Vec<Step> {
        let step = || Step {
            path: None,
            pos: Pos {
                line: self.covers,
                col: 1,
            },
            label: "the line the comment covers".to_owned(),
        };
        self.related.then(step).into_iter().collect()
    }
}

/// Where the first suppression of `line` past `from` starts, and whether it is an `odooscan: ignore`.
fn directive_from(line: &str, from: usize) -> Option<(usize, bool)> {
    let place = |word: &str, own: bool| Some((from + line[from..].find(word)?, own));
    place(DIRECTIVE, true).into_iter().chain(place(NOQA, false)).min()
}

/// The codes of the `odooscan: ignore` at `at` in `line`, and where they end.
fn listed(line: &str, at: usize) -> (Vec<(usize, &str)>, usize) {
    let start = at + DIRECTIVE.len();
    let list = line[start..].strip_prefix('[').and_then(|r| r.split_once(']'));
    list.map_or((vec![], start), |(codes, _)| {
        (codes_at(start + 1, codes), start + codes.len() + 2)
    })
}

/// The codes of odooscan the `noqa:` at `at` in `line` lists, and where the list ends: at the next
/// suppression, as a reason there may name a code.
fn noqa_codes(line: &str, at: usize) -> (Vec<(usize, &str)>, usize) {
    let start = at + NOQA.len();
    let end = directive_from(line, start).map_or(line.len(), |(next, _)| next);
    let mut codes = codes_at(start, &line[start..end]);
    codes.retain(|(_, code)| code.starts_with("OD"));
    (codes, end)
}

/// The codes a list holds, each with its offset, the list starting at `start`.
fn codes_at(start: usize, list: &str) -> Vec<(usize, &str)> {
    let separates = |c: char| c == ',' || c.is_whitespace();
    let mut at = start;
    let parts = list.split_inclusive(separates).map(|part| {
        let code = (at, part.trim_end_matches(separates).trim_end_matches("-->"));
        at += part.len();
        code
    });
    parts.filter(|(_, code)| !code.is_empty()).collect()
}

/// Whether `tail`, the text after the codes, says why, up to what closes an XML or JS comment. What
/// follows a tool directive, in that comment or a further one on the line, belongs to the tool.
fn reasoned(tail: &str) -> bool {
    let closed = ["-->", "*/", "</"].iter().filter_map(|end| tail.find(end)).min();
    let comment = &tail[..closed.unwrap_or(tail.len())];
    let mut parts = comment.split('#').flat_map(|part| part.split("//"));
    parts.any(|part| {
        let script = SCRIPT_DIRECTIVES.iter().filter_map(|d| part.find(d));
        let directive = script.chain(fix::directive_at(part)).min();
        part[..directive.unwrap_or(part.len())].contains(char::is_alphanumeric)
    })
}

/// The message on a code that is the whole code of no rule.
fn unknown(code: &str) -> String {
    let hint = if let Some(rule) = rules::find(code) {
        format!("; write {}", rule.code)
    } else if RULES.iter().any(|r| r.code.starts_with(code)) {
        "; a suppression takes whole codes, not a prefix".to_owned()
    } else {
        String::new()
    };
    format!("'{code}' names no rule, so it suppresses nothing{hint}")
}

/// A file with comments, as `files` gives it.
pub(crate) struct Commented<'m> {
    pub path: &'m Path,
    pub comments: &'m Suppressions,
    /// Whether the rules on such a file ran on it: they skip most of a file that does not parse, of a
    /// data file the manifest does not list, and of a script or a template no bundle loads.
    ran: bool,
}

/// The files of module `mi` a comment may cover a finding in.
pub(crate) fn files<'m>(index: &Index<'m>, mi: usize) -> Vec<Commented<'m>> {
    let module = &index.modules[mi];
    let file = |path: &'m Path, comments: &'m Suppressions, ran: bool| Commented { path, comments, ran };
    let python = module.python.iter();
    let python = python.map(|f| file(&f.path, &f.suppressions, !f.unread()));
    let data = module.data.iter();
    let data = data.map(|f| file(&f.path, &f.suppressions, !f.unread() && f.rank.is_some()));
    let js = module.js.iter().enumerate();
    let js = js.map(|(fi, f)| file(&f.path, &f.suppressions, !f.unread() && index.js_loaded(mi, fi)));
    let templates = module.templates.iter().enumerate();
    let templates =
        templates.map(|(fi, f)| file(&f.path, &f.suppressions, !f.unread() && index.template_loaded(mi, fi)));
    let translations = module.translations.iter().map(|f| file(&f.path, &f.suppressions, true));
    let template = module.template.iter().map(|f| file(&f.path, &f.suppressions, true));
    let parsed = python.chain(data).chain(js).chain(templates);
    parsed.chain(translations).chain(template).collect()
}

/// Tells which suppressions of a scan suppress nothing.
pub(crate) struct Judge<'i, 'm> {
    index: &'i Index<'m>,
    /// The scan checks the modules as another series than their own, whose suppressions they hold.
    targeted: bool,
    require_reason: bool,
    /// The modules with a file the scan could not read in full, each with its scope.
    unread: Vec<(usize, Scope)>,
    /// A file cannot be read at all, so what it names is unknown to every module.
    lost: bool,
}

impl<'i, 'm> Judge<'i, 'm> {
    pub fn new(index: &'i Index<'m>, targeted: bool, require_reason: bool) -> Self {
        let modules = index.modules.iter().enumerate();
        let unread = modules.filter(|(_, m)| project::unread_in(m).is_some());
        Self {
            index,
            targeted,
            require_reason,
            unread: unread.map(|(mi, _)| (mi, index.scope(mi))).collect(),
            lost: index.modules.iter().any(|m| m.unread_text),
        }
    }

    /// OD001 on the comments of `files`, those of module `mi` of `series`, given every finding of
    /// the module, the suppressed ones included.
    pub fn module(
        &self,
        mi: usize,
        series: Option<Series>,
        files: &[Commented<'m>],
        found: &[(&'m Path, Cow<'_, RawDiag>)],
    ) -> Vec<(&'m Path, RawDiag)> {
        if files.iter().all(|f| f.comments.0.is_empty()) {
            return vec![];
        }
        // Many a rule that reads the index keeps a finding back while the series is unknown.
        let whole = series.is_some() && self.sees_all(mi);
        let absent = whole.then(|| Absent::of(self.index, mi, found));
        let found: FxHashSet<(&Path, u32, &str)> = found.iter().map(|(p, d)| (*p, d.pos.line, d.code)).collect();
        let unused = files.iter().flat_map(|file| {
            let used = |line: u32, code: &str| found.contains(&(file.path, line, code));
            let seen = |line: u32| absent.as_ref().is_some_and(|a| !a.hides(file.path, line));
            let judged = |line: u32, rule: &Rule| {
                let ran = !self.targeted && file.ran && rule.applies_to(series);
                ran && (rule.reads_alone(series) || seen(line))
            };
            let diags = file.comments.unused(used, judged, self.require_reason);
            diags.into_iter().map(|d| (file.path, d))
        });
        unused.collect()
    }

    /// OD001 on the comments of a manifest Odoo cannot read, where no other rule runs.
    pub fn broken(&self, broken: &Broken) -> Vec<RawDiag> {
        broken
            .suppressions
            .unused(|_, _| false, |_, _| false, self.require_reason)
    }

    /// Whether the scan read every file and every dependency that decides the findings of module
    /// `mi`; `Absent` has the names its code takes from elsewhere. A module that depends on
    /// it counts too, as one may hold the access row or the hook name that a rule misses.
    fn sees_all(&self, mi: usize) -> bool {
        let scope = self.index.scope(mi);
        let mut unread = self.unread.iter();
        self.index.has_base
            && !self.lost
            && !self.index.partial_scope(&scope)
            && !unread.any(|(ui, reach)| scope.sees(*ui) || reach.sees(mi))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{Module, module};

    #[test]
    fn standalone_and_trailing() {
        let s = Suppressions::parse("# odooscan: ignore[OD101]\ncr.execute(q)\nx = 1  # noqa: OD103, E501\n");
        assert!(!s.allows(2, "OD101"));
        assert!(s.allows(2, "OD102"));
        assert!(!s.allows(3, "OD103"));
        assert!(s.allows(1, "OD101"));
        let js = Suppressions::parse("// odooscan: ignore[OD601]\nimport { a } from \"@web/x\";\n");
        assert!(!js.allows(2, "OD601"));
    }

    #[test]
    fn moved_lines_merge_their_codes() {
        let s = Suppressions::parse("# noqa: OD801\n# noqa: OD802\n# odooscan: ignore\n# noqa: OD803\nx\n");
        let moved = s.moved(|line| if line < 5 { 9 } else { line });
        assert!(!moved.allows(9, "OD801"));
        assert!(!moved.allows(9, "OD805"));
        assert!(!moved.allows(5, "OD803"));
        assert!(moved.allows(5, "OD801"));
    }

    #[test]
    fn two_comments_covering_one_line_both_count() {
        let s = Suppressions::parse("# odooscan: ignore[OD101]\nx = 1  # odooscan: ignore[OD103]\n");
        assert!(!s.allows(2, "OD101") && !s.allows(2, "OD103"));
        assert!(s.allows(2, "OD102"));
    }

    #[test]
    fn every_suppression_of_a_line_counts() {
        for text in [
            "x  # odooscan: ignore[OD101]  # odooscan: ignore[OD103]\n",
            "x  # odooscan: ignore[OD101]  # noqa: OD103\n",
            "x  # noqa: E501, OD101  # odooscan: ignore[OD103]\n",
            "x <!-- odooscan: ignore[OD101] --> <!-- odooscan: ignore[OD103] -->\n",
        ] {
            let s = Suppressions::parse(text);
            assert!(!s.allows(1, "OD101") && !s.allows(1, "OD103"), "{text}");
            assert!(s.allows(1, "OD102"), "{text}");
        }
        // Text after the codes is a reason, whatever code it names.
        let s = Suppressions::parse("x  # noqa: E501  # odooscan: ignore[OD101] OD103 covers the rest\n");
        assert!(s.allows(1, "OD103"));
        let two = "x  # odooscan: ignore[OD101]  # odooscan: ignore[OD999]\n";
        assert_eq!(places(&unused(two, &[(1, "OD101")], false)), [(1, 50)]);
        let above = "<!-- odooscan: ignore[OD101] --> <!-- odooscan: ignore[OD103] -->\n<a/>\n";
        let s = Suppressions::parse(above);
        assert!(!s.allows(2, "OD101") && !s.allows(2, "OD103"));
        assert_eq!(places(&unused(above, &[(2, "OD101")], false)), [(1, 56)]);
    }

    #[test]
    fn a_byte_order_mark_takes_no_column_and_hides_no_comment() {
        let trailing = "\u{feff}x  # odooscan: ignore[OD101]\n";
        assert_eq!(places(&unused(trailing, &[], false)), [(1, 23)]);
        let s = Suppressions::parse("\u{feff}# odooscan: ignore[OD103]\nx\n");
        assert!(!s.allows(2, "OD103") && s.allows(1, "OD103"));
    }

    type Found = (u32, u32, String, Vec<u32>);

    /// The findings on `text` when every rule is judged and `used` lists what each line has.
    fn unused(text: &str, used: &[(u32, &str)], require_reason: bool) -> Vec<Found> {
        found(&Suppressions::parse(text), used, true, require_reason)
    }

    fn found(s: &Suppressions, used: &[(u32, &str)], judged: bool, require_reason: bool) -> Vec<Found> {
        let diags = s.unused(|line, code| used.contains(&(line, code)), |_, _| judged, require_reason);
        let place = |d: RawDiag| {
            let related = d.related.iter().map(|r| r.pos.line).collect();
            (d.pos.line, d.pos.col, d.message, related)
        };
        diags.into_iter().map(place).collect()
    }

    fn places(found: &[Found]) -> Vec<(u32, u32)> {
        found.iter().map(|f| (f.0, f.1)).collect()
    }

    #[test]
    fn each_code_with_nothing_to_suppress_is_reported_where_it_stands() {
        let text = "é = 1  # odooscan: ignore[OD101, OD103,OD121]\n";
        let out = unused(text, &[(1, "OD103")], false);
        assert_eq!(places(&out), [(1, 27), (1, 40)]);
        assert_eq!(
            out[0].2,
            "OD101 reports nothing on the line this comment covers, so it suppresses nothing; remove the code"
        );
        // A finding on the comment's own line is not one on the line it covers.
        let above = "# odooscan: ignore[OD103]\nx\n";
        assert_eq!(places(&unused(above, &[(1, "OD103")], false)), [(1, 20)]);
        assert!(unused(above, &[(2, "OD103")], false).is_empty());
    }

    #[test]
    fn a_standalone_comment_gives_the_line_it_covers() {
        assert_eq!(unused("# odooscan: ignore[OD101]\nx\n", &[], false)[0].3, [2]);
        assert!(unused("x  # odooscan: ignore[OD101]\n", &[], false)[0].3.is_empty());
        assert!(unused("x\n# odooscan: ignore[OD101]\n", &[], false)[0].3.is_empty());
    }

    #[test]
    fn a_code_that_names_no_rule_is_reported_whatever_is_judged() {
        let message = |code: &str| {
            let s = Suppressions::parse(&format!("x  # odooscan: ignore[{code}]\n"));
            let mut out = found(&s, &[], false, false);
            assert_eq!(out.len(), 1, "{code}: {out:?}");
            out.remove(0).2
        };
        assert_eq!(message("OD999"), "'OD999' names no rule, so it suppresses nothing");
        for code in ["od101", "sql-injection"] {
            assert_eq!(
                message(code),
                format!("'{code}' names no rule, so it suppresses nothing; write OD101")
            );
        }
        assert_eq!(
            message("OD1"),
            "'OD1' names no rule, so it suppresses nothing; a suppression takes whole codes, not a prefix"
        );
        let known = Suppressions::parse("x  # odooscan: ignore[OD101]\n");
        assert!(found(&known, &[], false, false).is_empty());
    }

    #[test]
    fn a_bare_comment_and_a_noqa_are_never_unused() {
        for text in ["x  # odooscan: ignore\n", "x  # noqa: OD101, OD999\n"] {
            assert!(unused(text, &[], false).is_empty(), "{text}");
        }
    }

    #[test]
    fn only_a_comment_naming_od001_silences_it() {
        for text in [
            "x  # odooscan: ignore[OD101, OD001]\n",
            "# odooscan: ignore[OD001]\nx  # odooscan: ignore[OD101]\n",
            "# odooscan: ignore[OD001]\n# odooscan: ignore[OD101]\nx\n",
            "# noqa: OD001\nx  # odooscan: ignore[OD101]\n",
            "x  # odooscan: ignore[OD101]  # noqa: OD001\n",
            "<!-- odooscan: ignore[OD101] --> <!-- odooscan: ignore[OD001] -->\nx\n",
        ] {
            assert!(unused(text, &[], true).iter().all(|f| f.0 == 1), "{text}");
            assert!(unused(text, &[], false).is_empty(), "{text}");
        }
        let bare = "# odooscan: ignore\nx  # odooscan: ignore[OD101]\n";
        assert_eq!(places(&unused(bare, &[], false)), [(2, 23)]);
        let elsewhere = "# odooscan: ignore[OD101]\nx  # odooscan: ignore[OD001]\n";
        assert_eq!(places(&unused(elsewhere, &[], false)), [(1, 20)]);
    }

    #[test]
    fn a_comment_among_those_of_a_moved_entry_silences_the_others() {
        let s = Suppressions::parse("# odooscan: ignore[OD801]\n# odooscan: ignore[OD001]\nmsgid\n");
        assert_eq!(places(&found(&s, &[], true, false)), [(1, 20)]);
        assert!(found(&s.moved(|_| 3), &[], true, false).is_empty());
    }

    /// `own` depends on `lib`, as `beside` does, and `above` depends on `own`.
    fn around_own(change: impl Fn(&mut Vec<Module>)) -> bool {
        let depends = |names: &str| format!("{{'depends': [{names}]}}");
        let mut modules = vec![
            module("own", &depends("'lib'")),
            module("base", "{}"),
            module("lib", &depends("'base'")),
            module("beside", &depends("'lib'")),
            module("above", &depends("'own'")),
        ];
        change(&mut modules);
        let index = Index::build(&modules, None);
        Judge::new(&index, false, false).sees_all(0)
    }

    #[test]
    fn a_module_is_seen_whole_unless_a_file_or_a_module_near_it_is_missing() {
        assert!(around_own(|_| {}));
        // A module with no `depends` has no gap to show that `base` is missing.
        let alone = |modules: &mut Vec<Module>| *modules = vec![module("own", "{'depends': []}")];
        assert!(!around_own(alone), "no base");
        assert!(!around_own(|modules| drop(modules.remove(2))), "no lib");
        let undecoded = |at: usize| around_own(|modules| modules[at].lost_text = true);
        assert!(!undecoded(0) && !undecoded(2) && !undecoded(4));
        assert!(undecoded(3));
        assert!(!around_own(|modules| modules[3].unread_text = true));
    }

    #[test]
    fn a_required_reason_is_text_after_the_codes() {
        for comment in [
            "# odooscan: ignore[OD101] the table name is a constant",
            "# odooscan: ignore: the table name is a constant",
            "# odooscan: ignore[OD101]  # the table name is a constant  # noqa: E501",
            "# odooscan: ignore[OD101] the table name is a constant noqa: E501",
            "# odooscan: ignore[OD101]  # noqa: OD103  # the table name is a constant",
            "// odooscan: ignore[OD101] see https://example.com/1",
            "// odooscan: ignore[OD101] // the addon registers it",
            "<!-- odooscan: ignore[OD101] kept for 16.0 -->",
        ] {
            let text = format!("x {comment}\n");
            assert!(unused(&text, &[(1, "OD101")], true).is_empty(), "{text}");
        }
        for comment in [
            "# odooscan: ignore[OD101]",
            "# odooscan: ignore",
            "# odooscan: ignore[OD101]  # noqa: E501",
            "# odooscan: ignore[OD101] noqa: E501",
            "# odooscan: ignore[OD101] - # type: ignore",
            "// odooscan: ignore[OD101] // eslint-disable-line",
            "// odooscan: ignore[OD101] @ts-ignore",
            "# odooscan: ignore[OD101]</field>",
            "<!-- odooscan: ignore[OD101] --> <a name='b'/>",
            "/* odooscan: ignore[OD101] */ run();",
        ] {
            let text = format!("x {comment}\n");
            let out = unused(&text, &[(1, "OD101")], true);
            assert_eq!(out.len(), 1, "{text}");
            assert_eq!(out[0].1, text.find("odooscan:").unwrap() as u32 + 1, "{text}");
        }
        assert!(unused("x  # noqa: OD101\n", &[(1, "OD101")], true).is_empty());
        let both = "x  # odooscan: ignore[OD101]  # odooscan: ignore[OD103] each batch stands alone\n";
        let used = [(1, "OD101"), (1, "OD103")];
        assert_eq!(places(&unused(both, &used, true)), [(1, 6)]);
    }
}
