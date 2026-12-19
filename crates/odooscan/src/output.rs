use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;

use odooscan_core::Diagnostic;
use odooscan_core::fix::Fix;
use odooscan_core::rules::{Kind, RULES, Rule, Severity, rule};
use odooscan_core::series::Series;
use serde::Serialize;
use serde_json::json;

/// Where the release workflow publishes `docs/`.
const DOCS: &str = "https://avanserv.github.io/odooscan/";

/// How many related lines every report but JSON and SARIF names. JSON lists them all.
const RELATED_SHOWN: usize = 20;

/// How many related locations a SARIF result lists. The cap follows GitHub code scanning's limit
/// of 1,000 locations per result, past which it rejects the whole file.
const SARIF_RELATED: usize = 1000;

/// A rule's page on the site, derived from its code. Every report written links here, so the path
/// never changes.
pub fn help_url(code: &str) -> String {
    format!("{DOCS}rules/{code}/")
}

/// The page of rule `code` with its links into the rules section made absolute, for a reader
/// outside the site: SARIF viewers and `oscn explain`.
pub fn help_markdown(code: &str, doc: &str) -> String {
    let mut out = String::with_capacity(doc.len());
    let mut rest = doc;
    while let Some(at) = rest.find("](") {
        let (head, tail) = rest.split_at(at + 2);
        out.push_str(head);
        rest = tail;
        if let Some(end) = rest.find(')')
            && let Some(url) = absolute(code, &rest[..end])
        {
            out.push_str(&url);
            rest = &rest[end..];
        }
    }
    out.push_str(rest);
    out
}

/// The site URL of a link target on the page of `code`: `ODxxx.md`, `index.md` or a same-page
/// anchor. Any other target gives `None` and stays as written, whether absolute, a relative form
/// this does not map, or not a link at all, such as `](float(amount)` in a code block.
fn absolute(code: &str, target: &str) -> Option<String> {
    let (path, anchor) = match target.split_once('#') {
        Some((path, anchor)) => (path, format!("#{anchor}")),
        None => (target, String::new()),
    };
    let page = match path {
        "" if !anchor.is_empty() => help_url(code),
        "index.md" => format!("{DOCS}rules/"),
        _ => help_url(
            path.strip_suffix(".md")
                .filter(|stem| RULES.iter().any(|r| r.code == *stem))?,
        ),
    };
    Some(format!("{page}{anchor}"))
}

/// `n` and `noun`, plural unless `n` is 1. Every noun the summary lines count is regular.
pub fn count(n: usize, noun: &str) -> String {
    let s = if n == 1 { "" } else { "s" };
    format!("{n} {noun}{s}")
}

pub fn print_statistics(out: &mut impl Write, diags: &[&Diagnostic]) {
    let mut counts: Vec<(&str, usize)> = vec![];
    for d in diags {
        match counts.iter_mut().find(|(c, _)| *c == d.code) {
            Some((_, n)) => *n += 1,
            None => counts.push((d.code, 1)),
        }
    }
    counts.sort_by_key(|&(_, n)| std::cmp::Reverse(n));
    for (code, n) in counts {
        let _ = writeln!(out, "{n:>6}  {code}  {}", rule(code).name);
    }
}

/// The counts per kind, every kind listed so that they add up to the total, then per rule.
pub fn print_summary(out: &mut impl Write, diags: &[&Diagnostic], target: Series) {
    let _ = writeln!(out, "Findings by kind, checked as {target}:");
    for kind in Kind::ALL {
        let n = diags.iter().filter(|d| rule(d.code).kind(d.severity) == kind).count();
        let _ = writeln!(out, "{n:>6}  {}", kind.label());
    }
    let _ = writeln!(out);
    print_statistics(out, diags);
}

/// On a terminal, the code is coloured and links to its page (OSC 8), which terminals that do not
/// support links print as plain text.
pub fn print_text(out: &mut impl Write, diags: &[&Diagnostic], rel: &dyn Fn(&Path) -> String, terminal: bool) {
    for d in diags {
        let code = if terminal {
            let (on, off) = ansi(d.severity);
            format!("\x1b]8;;{}\x1b\\{on}{}{off}\x1b]8;;\x1b\\", help_url(d.code), d.code)
        } else {
            d.code.to_owned()
        };
        let related = d
            .related_lines(RELATED_SHOWN)
            .map(|l| format!(" ({l})"))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "{}:{}:{}: {code} {}{related}",
            rel(&d.path),
            d.line,
            d.column,
            d.message
        );
    }
}

fn ansi(severity: Severity) -> (&'static str, &'static str) {
    match severity {
        Severity::Error => ("\x1b[1;31m", "\x1b[0m"),
        Severity::Warning => ("\x1b[1;33m", "\x1b[0m"),
        Severity::Info => ("\x1b[1;36m", "\x1b[0m"),
    }
}

/// The kind of a finding, as the upgrade summary counts it.
fn kind(d: &Diagnostic) -> Kind {
    rule(d.code).kind(d.severity)
}

/// A finding of the JSON report, which gains `kind` under `--target-series`. A struct rather than a
/// `serde_json::Value`, whose map would sort the diagnostic's keys.
#[derive(Serialize)]
pub struct Finding<'d> {
    #[serde(flatten)]
    diagnostic: &'d Diagnostic,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<Kind>,
}

pub fn json<'d>(diags: &[&'d Diagnostic], with_kind: bool) -> Vec<Finding<'d>> {
    diags
        .iter()
        .map(|d| Finding {
            diagnostic: d,
            kind: with_kind.then(|| kind(d)),
        })
        .collect()
}

/// With `with_kind`, each result carries the finding's kind in its property bag, which cannot clash
/// with SARIF's own `result.kind` (pass, fail, review and the like).
pub fn sarif(diags: &[&Diagnostic], rel: &dyn Fn(&Path) -> String, with_kind: bool) -> serde_json::Value {
    let rules: Vec<_> = RULES
        .iter()
        .map(|r| {
            json!({
                "id": r.code,
                "name": r.name,
                "shortDescription": {"text": r.summary},
                "helpUri": help_url(r.code),
                "help": {"text": r.doc, "markdown": help_markdown(r.code, r.doc)},
                "properties": {"category": r.category},
            })
        })
        .collect();
    let results: Vec<_> = diags
        .iter()
        .map(|d| {
            let level = match d.severity {
                Severity::Error => "error",
                Severity::Warning => "warning",
                Severity::Info => "note",
            };
            let mut properties = serde_json::Map::new();
            if with_kind {
                properties.insert("kind".to_owned(), json!(kind(d)));
            }
            let mut result = json!({
                "ruleId": d.code,
                "level": level,
                "message": {"text": d.message},
                "locations": [{"physicalLocation": physical(rel(&d.path), d.line, d.column)}],
            });
            if !d.related.is_empty() {
                let related: Vec<_> = d
                    .related
                    .iter()
                    .take(SARIF_RELATED)
                    .enumerate()
                    .map(|(id, s)| {
                        json!({
                            "id": id,
                            "physicalLocation": physical(rel(&s.path), s.line, s.column),
                            "message": {"text": s.label},
                        })
                    })
                    .collect();
                result["relatedLocations"] = json!(related);
                let omitted = d.related.len() - related.len();
                if omitted > 0 {
                    properties.insert("relatedLocationsOmitted".to_owned(), json!(omitted));
                }
            }
            if !d.flow.is_empty() {
                let steps: Vec<_> = d
                    .flow
                    .iter()
                    .map(|s| {
                        json!({"location": {
                            "physicalLocation": physical(rel(&s.path), s.line, s.column),
                            "message": {"text": s.label},
                        }})
                    })
                    .collect();
                result["codeFlows"] = json!([{"threadFlows": [{"locations": steps}]}]);
            }
            if let Some(fix) = &d.fix {
                result["fixes"] = json!([{"artifactChanges": [{
                    "artifactLocation": {"uri": rel(&d.path)},
                    "replacements": replacements(fix),
                }]}]);
            }
            if !properties.is_empty() {
                result["properties"] = serde_json::Value::Object(properties);
            }
            result
        })
        .collect();
    json!({
        "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
        "version": "2.1.0",
        "runs": [{"tool": {"driver": {"name": "odooscan", "version": env!("CARGO_PKG_VERSION"), "rules": rules}}, "columnKind": "unicodeCodePoints", "results": results}],
    })
}

/// The edits of `fix` as SARIF replacements, in bytes since a column counts characters and leaves
/// out a byte order mark that opens the file. Last edit first, so that each offset holds whether a
/// reader applies them one by one or all against the original.
fn replacements(fix: &Fix) -> Vec<serde_json::Value> {
    let mut edits: Vec<_> = fix.edits.iter().collect();
    edits.sort_by_key(|e| std::cmp::Reverse(e.start));
    edits
        .iter()
        .map(|e| {
            json!({
                "deletedRegion": {
                    "byteOffset": e.start,
                    "byteLength": e.end.saturating_sub(e.start),
                    "snippet": {"text": e.expected},
                },
                "insertedContent": {"text": e.replacement},
            })
        })
        .collect()
}

fn physical(uri: String, line: u32, column: u32) -> serde_json::Value {
    json!({"artifactLocation": {"uri": uri}, "region": {"startLine": line, "startColumn": column}})
}

/// The steps of a data flow, one `path:line:column label` line each, after a blank line.
fn flow_lines(d: &Diagnostic, rel: &dyn Fn(&Path) -> String, bullet: &str) -> String {
    if d.flow.is_empty() {
        return String::new();
    }
    d.flow
        .iter()
        .map(|s| format!("\n{bullet}{}:{}:{} {}", rel(&s.path), s.line, s.column, s.label))
        .fold("\n".to_owned(), |acc, l| acc + &l)
}

/// The related lines, as a paragraph after a blank line.
fn related_paragraph(d: &Diagnostic) -> String {
    d.related_lines(RELATED_SHOWN).map_or_else(String::new, |l| {
        let mut chars = l.chars();
        let first = chars.next().map(|c| c.to_ascii_uppercase()).unwrap_or_default();
        format!("\n\n{first}{}", chars.as_str())
    })
}

/// Workflow commands, which GitHub turns into annotations on the pull request without the
/// Advanced Security that SARIF upload needs on a private repository.
pub fn print_github(out: &mut impl Write, diags: &[&Diagnostic], rel: &dyn Fn(&Path) -> String) {
    for d in diags {
        let level = match d.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Info => "notice",
        };
        let title = format!("{} {}", d.code, rule(d.code).name);
        let _ = writeln!(
            out,
            "::{level} file={},line={},col={},title={}::{}",
            escape_property(&rel(&d.path)),
            d.line,
            d.column,
            escape_property(&title),
            escape_data(&format!(
                "{}{}{}\n\nSee {}",
                d.message,
                flow_lines(d, rel, "  "),
                related_paragraph(d),
                help_url(d.code)
            ))
        );
    }
}

fn escape_data(s: &str) -> String {
    s.replace('%', "%25").replace('\r', "%0D").replace('\n', "%0A")
}

fn escape_property(s: &str) -> String {
    escape_data(s).replace(':', "%3A").replace(',', "%2C")
}

/// GitLab's Code Quality report, shown in the merge request widget and diff. `content.body` is the
/// Code Climate field for a finding's documentation. GitLab reads only the keys it knows, so the
/// `kind` that `with_kind` adds is for other readers of the report.
pub fn gitlab(diags: &[&Diagnostic], rel: &dyn Fn(&Path) -> String, with_kind: bool) -> serde_json::Value {
    let mut seen: HashMap<u64, u32> = HashMap::new();
    let issues: Vec<_> = diags
        .iter()
        .map(|d| {
            let path = rel(&d.path);
            // GitLab tells new findings from old by fingerprint, so it leaves the line out, like the
            // baseline does, and counts repeats of the same finding in a file to keep each unique.
            let base = fnv1a(&[d.code, &path, &d.message]);
            let nth = seen.entry(base).or_default();
            *nth += 1;
            let severity = match d.severity {
                Severity::Error => "critical",
                Severity::Warning => "major",
                Severity::Info => "info",
            };
            let mut issue = json!({
                "description": format!("{}: {}", d.code, d.message),
                "check_name": d.code,
                "fingerprint": format!("{:016x}", fnv1a(&[&base.to_string(), &nth.to_string()])),
                "severity": severity,
                "location": {"path": path, "lines": {"begin": d.line}},
                "content": {"body": format!("[{} {}]({}){}{}", d.code, rule(d.code).name, help_url(d.code), flow_lines(d, rel, "- "), related_paragraph(d))},
            });
            if with_kind {
                issue["kind"] = json!(kind(d));
            }
            issue
        })
        .collect();
    json!(issues)
}

/// FNV-1a over the parts with a separator, stable across builds, unlike std's hasher.
fn fnv1a(parts: &[&str]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in parts.iter().flat_map(|p| p.bytes().chain([0])) {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// The string a unit variant serializes to, such as `removed` for a kind, as JSON writes it.
fn serialized_name(value: impl Serialize) -> String {
    json!(value).as_str().unwrap_or_default().to_owned()
}

/// A report to post as a pull or merge request comment: the findings by file, in the order they
/// come, each code linking to its page.
pub fn print_markdown(out: &mut impl Write, diags: &[&Diagnostic], rel: &dyn Fn(&Path) -> String, with_kind: bool) {
    let mut files: Vec<(String, Vec<&Diagnostic>)> = vec![];
    let mut index: HashMap<String, usize> = HashMap::new();
    for d in diags {
        let path = rel(&d.path);
        match index.get(&path) {
            Some(&i) => files[i].1.push(d),
            None => {
                index.insert(path.clone(), files.len());
                files.push((path, vec![d]));
            }
        }
    }
    if diags.is_empty() {
        let _ = writeln!(out, "**odooscan**: no findings");
        return;
    }
    let _ = writeln!(
        out,
        "**odooscan**: {} in {}",
        count(diags.len(), "finding"),
        count(files.len(), "file")
    );
    for (path, in_file) in files {
        let _ = writeln!(out, "\n### {}\n", code_span(&path));
        for d in in_file {
            let related = d
                .related_lines(RELATED_SHOWN)
                .map(|l| format!(" ({l})"))
                .unwrap_or_default();
            let kind = if with_kind {
                format!(" (kind: {})", serialized_name(kind(d)))
            } else {
                String::new()
            };
            let _ = writeln!(
                out,
                "- **{}:{}** [{}]({}) {}, {}: {}{related}{kind}",
                d.line,
                d.column,
                d.code,
                help_url(d.code),
                rule(d.code).name,
                serialized_name(d.severity),
                md_text(&d.message)
            );
            for (n, s) in d.flow.iter().enumerate() {
                let at = format!("{}:{}:{}", rel(&s.path), s.line, s.column);
                let _ = writeln!(out, "  {}. {} {}", n + 1, code_span(&at), md_text(&s.label));
            }
        }
    }
}

/// `s` as Markdown text on one line, since a line break followed by `#`, `-` or `1.` starts a block.
/// What GitHub would link goes in a code span, as `linked` finds it.
fn md_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev = None;
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        let token = linked(rest, prev).unwrap_or(&rest[..c.len_utf8()]);
        if token.len() > c.len_utf8() {
            out.push_str(&code_span(token));
        } else if c == '\n' || c == '\r' {
            out.push(' ');
        } else {
            if "\\`*_[]<>&~|".contains(c) {
                out.push('\\');
            }
            out.push(c);
        }
        prev = token.chars().last();
        rest = &rest[token.len()..];
    }
    out
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The mention or issue reference that `s` starts with, after `prev`: `@name(.name)*` after a
/// non-word character, or `#` and a digit. GitHub links both everywhere but in code, a backslash
/// does not stop it, and messages hold decorators such as `@api.model`.
fn linked(s: &str, prev: Option<char>) -> Option<&str> {
    let after = s.get(1..)?;
    let end = if s.starts_with('@') && !prev.is_some_and(is_word) && after.starts_with(is_name) {
        1 + dotted_name(after)
    } else if s.starts_with('#') && after.starts_with(|c: char| c.is_ascii_digit()) {
        1 + after.find(|c| !is_word(c)).unwrap_or(after.len())
    } else {
        return None;
    };
    Some(&s[..end])
}

fn is_name(c: char) -> bool {
    is_word(c) || c == '-'
}

/// The length of the `name(.name)*` that `s` starts with.
fn dotted_name(s: &str) -> usize {
    let mut end = 0;
    loop {
        end += s[end..].find(|c| !is_name(c)).unwrap_or(s.len() - end);
        if !(s[end..].starts_with('.') && s[end + 1..].starts_with(is_name)) {
            return end;
        }
        end += 1;
    }
}

/// `s` as a Markdown code span, fenced by more backticks than any run in it. CommonMark strips one
/// space from each end, so the padding keeps a backtick at either end out of the fence. A file name
/// may hold a line break, which would end the list item, so control characters become spaces.
fn code_span(s: &str) -> String {
    let s: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let s = s.as_str();
    let longest = s.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    let pad = if s.starts_with(['`', ' ']) || s.ends_with(['`', ' ']) {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{s}{pad}{fence}")
}

/// A JUnit report, which CI servers show as tests: a failing case per finding, in the class of its
/// rule, and a passing one per rule in `rules` without a finding. JUnit allows one failure per case,
/// and Jenkins and GitLab compare runs by case, so a finding is a case of its own.
pub fn print_junit(
    out: &mut impl Write,
    diags: &[&Diagnostic],
    rules: &[&Rule],
    rel: &dyn Fn(&Path) -> String,
    with_kind: bool,
) {
    let mut by_rule: HashMap<&str, Vec<&Diagnostic>> = HashMap::new();
    for d in diags {
        by_rule.entry(d.code).or_default().push(d);
    }
    let failures: usize = rules.iter().filter_map(|r| by_rule.get(r.code)).map(Vec::len).sum();
    let tests = failures + rules.iter().filter(|r| !by_rule.contains_key(r.code)).count();
    let _ = writeln!(out, r#"<?xml version="1.0" encoding="UTF-8"?>"#);
    let _ = writeln!(
        out,
        r#"<testsuites name="odooscan" tests="{tests}" failures="{failures}">"#
    );
    let _ = writeln!(
        out,
        r#"  <testsuite name="odooscan" tests="{tests}" failures="{failures}" errors="0" skipped="0">"#
    );
    for r in rules {
        // Jenkins reads a class name up to its last `.` as a package, and a rule name has none.
        let class = xml_escape(&format!("{} {}", r.code, r.name));
        let Some(found) = by_rule.get(r.code) else {
            let _ = writeln!(out, r#"    <testcase classname="{class}" name="no findings"/>"#);
            continue;
        };
        let mut seen: HashMap<String, u32> = HashMap::new();
        let mut taken: HashSet<String> = HashSet::new();
        for d in found {
            let path = rel(&d.path);
            // The name leaves the line out so that a case keeps its name when lines shift, and
            // numbers repeats of a message in a file, as `gitlab` does. A number is skipped when a
            // message ending in ` (2)` already holds that name, so every name stays unique.
            let base = format!("{path}: {}", d.message);
            let nth = seen.entry(base.clone()).or_default();
            let name = loop {
                *nth += 1;
                let name = match *nth {
                    1 => base.clone(),
                    n => format!("{base} ({n})"),
                };
                if taken.insert(name.clone()) {
                    break name;
                }
            };
            let line = format!("{path}:{}:{} {}", d.line, d.column, d.message);
            let kind = if with_kind {
                format!("\n\nKind: {}", serialized_name(kind(d)))
            } else {
                String::new()
            };
            let text = format!(
                "{line}{}{}{kind}\n\nSee {}",
                flow_lines(d, rel, "  "),
                related_paragraph(d),
                help_url(d.code)
            );
            let _ = writeln!(
                out,
                r#"    <testcase classname="{class}" name="{}">"#,
                xml_escape(&name)
            );
            let _ = writeln!(
                out,
                r#"      <failure type="{}" message="{}">{}</failure>"#,
                serialized_name(d.severity),
                xml_escape(&line),
                xml_escape(&text)
            );
            let _ = writeln!(out, "    </testcase>");
        }
    }
    let _ = writeln!(out, "  </testsuite>");
    let _ = writeln!(out, "</testsuites>");
}

/// `s` as XML text or an attribute value. A character XML 1.0 forbids even as a reference, such as
/// a control character from a source file, becomes U+FFFD, since a parser rejects the whole file.
fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(c),
            '\u{0}'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => out.push('\u{fffd}'),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use odooscan_core::FlowStep;
    use odooscan_core::fix::Edit;

    use super::*;

    fn diags() -> Vec<Diagnostic> {
        let at = |code, severity, line, message: &str| Diagnostic {
            code,
            severity,
            path: PathBuf::from("bad_sale/models/sale_order.py"),
            line,
            column: 5,
            message: message.to_owned(),
            flow: vec![],
            related: vec![],
            fix: None,
        };
        let step = |line, label: &str| FlowStep {
            path: PathBuf::from("bad_sale/controllers/main.py"),
            line,
            column: 9,
            label: label.to_owned(),
        };
        let mut flow = at(
            "OD701",
            Severity::Error,
            14,
            "route parameter 'term' reaches the query of cr.execute() through 'query'",
        );
        flow.path = PathBuf::from("bad_sale/controllers/main.py");
        flow.flow = vec![
            step(11, "route parameter 'term'"),
            step(12, "query"),
            step(14, "cr.execute()"),
        ];
        vec![
            at(
                "OD203",
                Severity::Error,
                7,
                "'partner_id.cde': res.partner has no field 'cde'",
            ),
            at("OD111", Severity::Info, 12, "route with auth='public' calls sudo()"),
            flow,
        ]
    }

    fn rel(p: &Path) -> String {
        p.display().to_string()
    }

    fn text(terminal: bool) -> String {
        let diags = diags();
        let mut out = vec![];
        print_text(&mut out, &diags.iter().collect::<Vec<_>>(), &rel, terminal);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn text_links_the_code_on_a_terminal_only() {
        insta::assert_snapshot!("text_piped", text(false));
        insta::assert_snapshot!("text_terminal", text(true).escape_debug().to_string());
    }

    #[test]
    fn summary_counts_every_kind_then_every_rule() {
        let mut diags = diags();
        diags[0].code = "OD126";
        diags[1].code = "OD324";
        let mut out = vec![];
        print_summary(
            &mut out,
            &diags.iter().collect::<Vec<_>>(),
            Series::parse("18.0").unwrap(),
        );
        let expected = "Findings by kind, checked as 18.0:
     1  removed API
     0  deprecated API
     1  missing upstream
     1  other

     1  OD126  python-api-removed
     1  OD324  missing-required-field
     1  OD701  sql-injection-flow
";
        assert_eq!(String::from_utf8(out).unwrap(), expected);
    }

    #[test]
    fn a_count_of_one_is_singular() {
        assert_eq!(
            [count(0, "file"), count(1, "file"), count(2, "file")],
            ["0 files", "1 file", "2 files"]
        );
    }

    #[test]
    fn summary_kinds_add_up_to_the_total() {
        let diags: Vec<_> = RULES
            .iter()
            .map(|r| Diagnostic {
                code: r.code,
                severity: r.severity,
                path: PathBuf::from("bad_sale/models/sale_order.py"),
                line: 1,
                column: 1,
                message: String::new(),
                flow: vec![],
                related: vec![],
                fix: None,
            })
            .collect();
        let mut out = vec![];
        print_summary(
            &mut out,
            &diags.iter().collect::<Vec<_>>(),
            Series::parse("18.0").unwrap(),
        );
        let out = String::from_utf8(out).unwrap();
        let kinds: usize = out
            .lines()
            .skip(1)
            .take(Kind::ALL.len())
            .map(|l| l.split_whitespace().next().unwrap().parse::<usize>().unwrap())
            .sum();
        assert_eq!(kinds, RULES.len());
    }

    #[test]
    fn github_annotations_end_with_the_page() {
        let diags = diags();
        let mut out = vec![];
        print_github(&mut out, &diags.iter().collect::<Vec<_>>(), &rel);
        insta::assert_snapshot!(String::from_utf8(out).unwrap());
    }

    #[test]
    fn gitlab_issues_link_the_page() {
        let diags = diags();
        let report = gitlab(&diags.iter().collect::<Vec<_>>(), &rel, false);
        insta::assert_snapshot!(serde_json::to_string_pretty(&report).unwrap());
    }

    #[test]
    fn sarif_rules_carry_their_page() {
        let diags = diags();
        let mut report = sarif(&diags.iter().collect::<Vec<_>>(), &rel, false);
        let rules = &mut report["runs"][0]["tool"]["driver"]["rules"];
        let mut od203 = rules
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == "OD203")
            .unwrap()
            .clone();
        assert_eq!(od203["helpUri"], "https://avanserv.github.io/odooscan/rules/OD203/");
        assert!(
            od203["help"]["markdown"]
                .as_str()
                .unwrap()
                .starts_with("# OD203 unresolved-field-path")
        );
        // Every rule and its whole page is in the report; the snapshot keeps one, without the page.
        od203["help"] = json!("<docs/rules/OD203.md>");
        *rules = json!([od203]);
        report["runs"][0]["tool"]["driver"]["version"] = json!("<version>");
        insta::assert_snapshot!(serde_json::to_string_pretty(&report).unwrap());
    }

    /// An OD803 finding on `fr.po` whose `count` untranslated entries are at lines 10, 20 and on.
    fn untranslated(count: u32) -> Diagnostic {
        let path = PathBuf::from("bad_sale/i18n/fr.po");
        let related = (1..=count)
            .map(|n| FlowStep {
                path: path.clone(),
                line: n * 10,
                column: 1,
                label: format!("untranslated: Message {n}"),
            })
            .collect();
        Diagnostic {
            code: "OD803",
            severity: Severity::Info,
            path,
            line: 10,
            column: 1,
            message: format!("{count} of 40 messages are untranslated, so Odoo shows them in the source language"),
            flow: vec![],
            related,
            fix: None,
        }
    }

    #[test]
    fn text_github_and_gitlab_name_related_lines_up_to_the_cap() {
        let diags = [untranslated(2), untranslated(22)];
        let diags: Vec<_> = diags.iter().collect();
        let mut out = vec![];
        print_text(&mut out, &diags, &rel, false);
        let shown: Vec<String> = (1..=20).map(|n| (n * 10).to_string()).collect();
        let capped = format!("lines {} and 2 more, which --format json lists", shown.join(", "));
        let expected = format!(
            "bad_sale/i18n/fr.po:10:1: OD803 2 of 40 messages are untranslated, so Odoo shows them in the source language (lines 10, 20)
bad_sale/i18n/fr.po:10:1: OD803 22 of 40 messages are untranslated, so Odoo shows them in the source language ({capped})
"
        );
        assert_eq!(String::from_utf8(out).unwrap(), expected);
        let mut out = vec![];
        print_github(&mut out, &diags[..1], &rel);
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("source language%0A%0ALines 10, 20%0A%0ASee ")
        );
        let report = gitlab(&diags, &rel, false);
        assert_eq!(
            report[0]["content"]["body"],
            "[OD803 translation-empty](https://avanserv.github.io/odooscan/rules/OD803/)\n\nLines 10, 20"
        );
        assert!(
            report[1]["content"]["body"]
                .as_str()
                .unwrap()
                .ends_with("and 2 more, which --format json lists")
        );
    }

    /// An OD109 finding on `self._cr`, with the fix `--fix` writes.
    fn deprecated_cr() -> Diagnostic {
        Diagnostic {
            code: "OD109",
            severity: rule("OD109").severity,
            path: PathBuf::from("bad_sale/models/sale_order.py"),
            line: 3,
            column: 21,
            message: "self._cr is deprecated; use self.env.cr".to_owned(),
            flow: vec![],
            related: vec![],
            fix: Some(Fix::single(Edit {
                start: 34,
                end: 37,
                expected: "_cr".to_owned(),
                replacement: "env.cr".to_owned(),
            })),
        }
    }

    #[test]
    fn sarif_and_json_carry_the_fix() {
        let mut diags = diags();
        diags.truncate(1);
        diags.insert(0, deprecated_cr());
        let refs: Vec<_> = diags.iter().collect();
        let report = sarif(&refs, &rel, false);
        let results = &report["runs"][0]["results"];
        insta::assert_snapshot!(serde_json::to_string_pretty(results).unwrap());
        assert!(results[1].get("fixes").is_none());
        let json = serde_json::to_value(json(&refs, false)).unwrap();
        assert_eq!(
            json[0]["fix"],
            json!({"edits": [{"start": 34, "end": 37, "expected": "_cr", "replacement": "env.cr"}]})
        );
        assert!(json[1].get("fix").is_none());
    }

    #[test]
    fn json_carries_the_shared_edits_and_sarif_leaves_them_out() {
        let mut shared = deprecated_cr();
        let import = Edit {
            start: 12,
            end: 17,
            expected: "api, ".to_owned(),
            replacement: String::new(),
        };
        shared.fix.as_mut().unwrap().shared = Some(odooscan_core::fix::Shared {
            edits: vec![import],
            among: 2,
        });
        let json = serde_json::to_value(json(&[&shared], false)).unwrap();
        assert_eq!(
            json[0]["fix"]["shared"],
            json!({"edits": [{"start": 12, "end": 17, "expected": "api, ", "replacement": ""}], "among": 2})
        );
        let report = sarif(&[&shared], &rel, false);
        let replacements = &report["runs"][0]["results"][0]["fixes"][0]["artifactChanges"][0]["replacements"];
        assert_eq!(replacements.as_array().unwrap().len(), 1, "{replacements}");
        assert_eq!(replacements[0]["deletedRegion"]["byteOffset"], 34);
    }

    /// Applies the replacements of a SARIF result one after the other, each to the text the one
    /// before it left.
    fn replaced(text: &str, result: &serde_json::Value) -> String {
        let mut text = text.to_owned();
        for r in result["fixes"][0]["artifactChanges"][0]["replacements"]
            .as_array()
            .unwrap()
        {
            let at = usize::try_from(r["deletedRegion"]["byteOffset"].as_u64().unwrap()).unwrap();
            let len = usize::try_from(r["deletedRegion"]["byteLength"].as_u64().unwrap()).unwrap();
            assert_eq!(&text[at..at + len], r["deletedRegion"]["snippet"]["text"]);
            text.replace_range(at..at + len, r["insertedContent"]["text"].as_str().unwrap());
        }
        text
    }

    #[test]
    fn sarif_lists_the_replacements_of_a_fix_last_first() {
        let arch = "<tree string=\"Orders\"><field name=\"name\"/></tree>";
        let tag = |from: usize| Edit {
            start: from,
            end: from + 4,
            expected: "tree".to_owned(),
            replacement: "list".to_owned(),
        };
        let fix = Fix::new(vec![tag(1), tag(arch.rfind("tree").unwrap())]);
        let mut renamed = deprecated_cr();
        renamed.code = "OD306";
        renamed.path = PathBuf::from("bad_sale/views/views.xml");
        renamed.message = "the <tree> view is renamed <list>".to_owned();
        renamed.fix = Some(fix.clone());
        let report = sarif(&[&renamed], &rel, false);
        let result = &report["runs"][0]["results"][0];
        let offsets: Vec<_> = result["fixes"][0]["artifactChanges"][0]["replacements"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["deletedRegion"]["byteOffset"].as_u64().unwrap())
            .collect();
        assert_eq!(offsets, [44, 1]);
        let (written, _) = odooscan_core::fix::apply(arch.as_bytes(), &[&fix]);
        assert_eq!(replaced(arch, result).into_bytes(), written);
    }

    #[test]
    fn sarif_and_json_list_every_related_line_under_the_cap() {
        let diags = [untranslated(22), untranslated(0)];
        let report = sarif(&diags.iter().collect::<Vec<_>>(), &rel, false);
        let results = &report["runs"][0]["results"];
        let related = results[0]["relatedLocations"].as_array().unwrap();
        assert_eq!(related.len(), 22);
        assert_eq!(
            related[21],
            json!({
                "id": 21,
                "physicalLocation": physical("bad_sale/i18n/fr.po".to_owned(), 220, 1),
                "message": {"text": "untranslated: Message 22"},
            })
        );
        assert!(results[0].get("properties").is_none());
        assert!(results[1].get("relatedLocations").is_none());
        let json = serde_json::to_value(&diags).unwrap();
        assert_eq!(json[0]["related"].as_array().unwrap().len(), 22);
        assert_eq!(json[0]["related"][0]["line"], 10);
        assert!(json[1].get("related").is_none());
    }

    #[test]
    fn sarif_lists_the_first_thousand_related_lines_and_counts_the_rest() {
        let diags = [untranslated(1000), untranslated(1003)];
        let report = sarif(&diags.iter().collect::<Vec<_>>(), &rel, false);
        let results = &report["runs"][0]["results"];
        assert_eq!(results[0]["relatedLocations"].as_array().unwrap().len(), 1000);
        assert!(results[0].get("properties").is_none());
        let capped = &results[1];
        assert_eq!(capped["relatedLocations"].as_array().unwrap().len(), 1000);
        assert_eq!(
            capped["relatedLocations"][999]["physicalLocation"]["region"]["startLine"],
            10_000
        );
        assert_eq!(capped["properties"], json!({"relatedLocationsOmitted": 3}));
        assert_eq!(capped["message"]["text"], diags[1].message);
        let json = serde_json::to_value(&diags).unwrap();
        assert_eq!(json[1]["related"].as_array().unwrap().len(), 1003);
    }

    #[test]
    fn json_is_the_diagnostics_as_they_serialize_plus_the_kind_when_asked() {
        let diags = diags();
        let diags: Vec<_> = diags.iter().collect();
        assert_eq!(
            serde_json::to_string_pretty(&json(&diags, false)).unwrap(),
            serde_json::to_string_pretty(&diags).unwrap()
        );
        let with_kind = serde_json::to_value(json(&diags, true)).unwrap();
        assert_eq!(with_kind[0]["kind"], "upstream");
        assert_eq!(with_kind[1]["kind"], "other");
        assert_eq!(with_kind[2]["code"], "OD701");
    }

    #[test]
    fn sarif_merges_the_kind_with_the_omitted_count() {
        let diags = [untranslated(1003), untranslated(2)];
        let report = sarif(&diags.iter().collect::<Vec<_>>(), &rel, true);
        let results = &report["runs"][0]["results"];
        assert_eq!(
            results[0]["properties"],
            json!({"kind": "other", "relatedLocationsOmitted": 3})
        );
        assert_eq!(results[1]["properties"], json!({"kind": "other"}));
    }

    #[test]
    fn gitlab_issues_carry_the_kind_only_when_asked() {
        let diags = diags();
        let diags: Vec<_> = diags.iter().collect();
        assert_eq!(gitlab(&diags, &rel, true)[0]["kind"], "upstream");
        assert!(gitlab(&diags, &rel, false)[0].get("kind").is_none());
    }

    fn markdown(diags: &[&Diagnostic], with_kind: bool) -> String {
        let mut out = vec![];
        print_markdown(&mut out, diags, &rel, with_kind);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn markdown_groups_by_file_and_links_each_code() {
        let diags = diags();
        // A finding in the first file after one in the second, so that grouping has work to do.
        let md = markdown(&[&diags[0], &diags[2], &diags[1]], false);
        for d in &diags {
            assert!(md.contains(&format!("[{}]({})", d.code, help_url(d.code))), "{md}");
        }
        insta::assert_snapshot!(md);
        assert_eq!(markdown(&[], false), "**odooscan**: no findings\n");
    }

    #[test]
    fn markdown_names_related_lines_as_text_does() {
        let diags = untranslated(2);
        assert!(markdown(&[&diags], false).contains("source language (lines 10, 20)\n"));
    }

    #[test]
    fn md_text_escapes_markup_and_fences_mentions() {
        assert_eq!(md_text("the <tree> view"), r"the \<tree\> view");
        assert_eq!(md_text("partner_id"), r"partner\_id");
        assert_eq!(md_text("@api.model on create()"), "`@api.model` on create()");
        assert_eq!(md_text("@api. and @"), "`@api`. and @");
        assert_eq!(md_text("name@fr and (@odoo)"), "name@fr and (`@odoo`)");
        assert_eq!(md_text("see #123, #12ab and # 1"), "see `#123`, `#12ab` and # 1");
        assert_eq!(md_text("a\n# b\r\n---"), "a # b  ---");
        assert_eq!(code_span("bad`sale/a.py"), "``bad`sale/a.py``");
        assert_eq!(code_span("`a``"), "``` `a`` ```");
        assert_eq!(code_span("a\n# b\r.py"), "`a # b .py`");
    }

    fn junit(diags: &[&Diagnostic], codes: &[&str], with_kind: bool) -> String {
        let rules: Vec<_> = RULES.iter().filter(|r| codes.contains(&r.code)).collect();
        let mut out = vec![];
        print_junit(&mut out, diags, &rules, &rel, with_kind);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn junit_has_a_case_per_finding_and_per_clean_rule() {
        let first = || diags().swap_remove(0);
        let mut diags = diags();
        let [mut other, mut repeat, mut suffixed, mut elsewhere] = [first(), first(), first(), first()];
        (other.line, other.message) = (9, "'partner_id.xyz': res.partner has no field 'xyz'".to_owned());
        repeat.line = 20;
        // Its own name is the one the counter gives the repeat above.
        (suffixed.line, suffixed.message) = (25, format!("{} (2)", suffixed.message));
        elsewhere.path = PathBuf::from("bad_sale/models/res_partner.py");
        diags.extend([other, repeat, suffixed, elsewhere]);
        let codes = ["OD111", "OD126", "OD203", "OD701"];
        let xml = junit(&diags.iter().collect::<Vec<_>>(), &codes, false);
        insta::assert_snapshot!(xml);
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let suites = doc.root_element();
        assert_eq!(
            (suites.attribute("tests"), suites.attribute("failures")),
            (Some("8"), Some("7"))
        );
        let cases = |doc: &roxmltree::Document<'_>, class: &str| -> Vec<(String, usize)> {
            doc.descendants()
                .filter(|n| n.has_tag_name("testcase") && n.attribute("classname") == Some(class))
                .map(|n| {
                    let failures = n.children().filter(|c| c.has_tag_name("failure")).count();
                    (n.attribute("name").unwrap().to_owned(), failures)
                })
                .collect()
        };
        let path = "bad_sale/models/sale_order.py";
        let od203 = cases(&doc, "OD203 unresolved-field-path");
        assert_eq!(
            od203,
            [
                (format!("{path}: {}", diags[0].message), 1),
                (format!("{path}: {}", diags[3].message), 1),
                (format!("{path}: {} (2)", diags[0].message), 1),
                (format!("{path}: {} (2)", diags[5].message), 1),
                (format!("bad_sale/models/res_partner.py: {}", diags[0].message), 1),
            ]
        );
        assert_eq!(cases(&doc, "OD126 python-api-removed"), [("no findings".to_owned(), 0)]);
        // A case keeps its name when the lines above the finding change.
        for d in &mut diags {
            d.line += 3;
        }
        let shifted = junit(&diags.iter().collect::<Vec<_>>(), &codes, false);
        let shifted = roxmltree::Document::parse(&shifted).unwrap();
        assert_eq!(cases(&shifted, "OD203 unresolved-field-path"), od203);
    }

    #[test]
    fn junit_escapes_markup_and_replaces_characters_xml_forbids() {
        let mut diags = diags();
        diags.truncate(1);
        diags[0].message = "the <tree> view & \"name\" isn't \u{1} ok".to_owned();
        let xml = junit(&[&diags[0]], &["OD203"], false);
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let failure = doc.descendants().find(|n| n.has_tag_name("failure")).unwrap();
        let expected = "the <tree> view & \"name\" isn't \u{fffd} ok";
        assert!(failure.attribute("message").unwrap().ends_with(expected));
        assert!(failure.text().unwrap().contains(expected));
    }

    #[test]
    fn markdown_and_junit_carry_the_kind_only_when_asked() {
        let mut diags = diags();
        diags[0].code = "OD126";
        let diags: Vec<_> = diags.iter().collect();
        let with = markdown(&diags, true);
        assert!(with.contains("cde' (kind: removed)\n"), "{with}");
        insta::assert_snapshot!(with);
        assert!(!markdown(&diags, false).contains("kind:"));
        let codes = ["OD111", "OD126", "OD701"];
        assert!(junit(&diags, &codes, true).contains("Kind: removed\n\nSee "));
        assert!(!junit(&diags, &codes, false).contains("Kind:"));
    }

    #[test]
    fn help_markdown_makes_rule_links_absolute() {
        let md = help_markdown(
            "OD312",
            "is [OD201](OD201.md), [x](OD312.md#what-it-reports), [JS](index.md#od6-javascript-and-owl) \
             and [why](#why-it-matters)",
        );
        assert_eq!(
            md,
            "is [OD201](https://avanserv.github.io/odooscan/rules/OD201/), \
             [x](https://avanserv.github.io/odooscan/rules/OD312/#what-it-reports), \
             [JS](https://avanserv.github.io/odooscan/rules/#od6-javascript-and-owl) \
             and [why](https://avanserv.github.io/odooscan/rules/OD312/#why-it-matters)"
        );
    }

    #[test]
    fn help_markdown_keeps_other_targets() {
        let doc = "[s](https://example.com/a.md#b) F[f](float(x)) [n](OD999.md) [open](OD201.md";
        assert_eq!(help_markdown("OD312", doc), doc);
    }

    /// An inline link the site resolves but a SARIF viewer cannot, such as a future
    /// `../fixing.md`, would otherwise go dead outside the site without a test noticing.
    /// Reference-style definitions and targets without `.md` are not checked.
    #[test]
    fn every_rule_page_reads_absolute_outside_the_site() {
        for r in RULES {
            let md = help_markdown(r.code, r.doc);
            for target in md.split("](").skip(1) {
                assert!(
                    !target.starts_with('#') && !target.split(')').next().unwrap().contains(".md"),
                    "{}: ]({}",
                    r.code,
                    target.lines().next().unwrap()
                );
            }
        }
    }
}
