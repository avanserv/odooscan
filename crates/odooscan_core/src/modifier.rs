//! The expressions of view modifiers, read as Odoo validates them when it loads a view.

use std::collections::BTreeSet;
use std::iter::once;

use ruff_python_ast::Expr;
use ruff_python_parser::parse_expression;

/// Names Odoo's view validation ignores, and `id`, which every record has. They only count at the
/// root of a name: `parent.uid` is a field of the parent.
const CONTEXT: &[&str] = &[
    "abs",
    "allowed_company_ids",
    "bool",
    "context",
    "context_today",
    "current_company_id",
    "current_date",
    "datetime",
    "float",
    "id",
    "len",
    "now",
    "relativedelta",
    "self",
    "set",
    "str",
    "time",
    "today",
    "uid",
    "unicode",
];

const REFUSED: &str = "Odoo does not read this construct, such as a comprehension, a set or a lambda";

/// Whether Odoo takes `value` without parsing it. It compares the value as written, so blanks around
/// one of these make it an expression. Empty attributes are no expression.
pub fn constant(value: &str) -> bool {
    value.is_empty()
        || ["0", "1", "true", "false"]
            .iter()
            .any(|c| value.eq_ignore_ascii_case(c))
}

/// What an `add` leaves of `value` before saas~17.3: both split at the separator, `,` when none
/// is given and any run of blanks for `" "`, each piece trimmed, empty ones dropped, and the rest
/// joined by the separator, which Python never lets be empty.
pub fn join(value: &str, add: &str, separator: Option<&str>) -> String {
    let separator = separator.unwrap_or(",");
    let mut kept = pieces(value, separator);
    kept.extend(pieces(add, separator));
    kept.join(separator)
}

fn pieces<'a>(text: &'a str, separator: &str) -> Vec<&'a str> {
    let split: Vec<&str> = match separator {
        " " => text.split_whitespace().collect(),
        _ => text.split(separator).collect(),
    };
    split.into_iter().map(str::trim).filter(|p| !p.is_empty()).collect()
}

/// The fields an expression reads: `parent.x` whole, and otherwise the name a path starts from. An
/// expression Odoo refuses, for its syntax or a construct its walk leaves out, is the error. `arch`
/// holds the ids the loader takes anywhere in the expression's arch, as `arch_ids` reads them.
pub fn names(text: &str, arch: &[String]) -> Result<Vec<String>, String> {
    let parsed = parse_expression(loaded(text, arch).trim()).map_err(|e| e.error.to_string())?;
    let mut names = BTreeSet::new();
    for name in values(parsed.expr())? {
        let root = name.split('.').next().unwrap_or_default();
        let read = match root {
            "parent" => (name != root).then_some(name.as_str()),
            _ => (!CONTEXT.contains(&root)).then_some(root),
        };
        names.extend(read.map(str::to_owned));
    }
    Ok(names.into_iter().collect())
}

/// `text` as the data loader leaves it, with each id at `0`. Ids go first and `%%` becomes `%` after,
/// which only `a %%%(x)d` tells apart: the loader leaves `a %%(x)d`, the other order `a %0`. An id
/// it takes anywhere in the arch is rewritten wherever that text stands, even behind a `%`.
fn loaded(text: &str, arch: &[String]) -> String {
    let own = ids(text).into_iter().filter(|id| !arch.iter().any(|a| a == id));
    let rewritten = arch
        .iter()
        .map(String::as_str)
        .chain(own)
        .fold(text.to_owned(), |text, id| text.replace(id, "0"));
    rewritten.replace("%%", "%")
}

/// The ids the data loader takes in the serialized arch made of `pieces`, each once, in the order
/// it meets them.
pub fn arch_ids<'a>(pieces: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for id in pieces.into_iter().flat_map(ids) {
        if !found.iter().any(|f| f == id) {
            found.push(id.to_owned());
        }
    }
    found
}

/// The `%(id)d` and `%(id)s` the data loader takes. It needs a character other than `%` ahead of one,
/// outside the id before it, so the second of `%(a)d%(b)d` stays too. The start of `text` passes:
/// the loader reads the serialized arch, where a quote, `>`, `<!--` or a blank stands before every
/// value, text, comment and processing instruction.
fn ids(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut taken = 0;
    for (start, _) in text.match_indices("%(") {
        let free = start == 0 || (start > taken && !text[..start].ends_with('%'));
        if let Some(id) = id_at(&text[start..]).filter(|_| free) {
            taken = start + id.len();
            found.push(id);
        }
    }
    found
}

/// The id `text` opens with, up to the first `)d` or `)s` on its line.
fn id_at(text: &str) -> Option<&str> {
    let line = text.split('\n').next()?;
    let closing = |pair: &[u8]| matches!(pair, [b')', b'd' | b's']);
    let close = line.as_bytes().windows(2).skip(2).position(closing)?;
    Some(&line[..close + 4])
}

/// Every name and dotted path under `expr`. A path off several names, as in `(a or b).c`, stops at
/// those names, and one off none, as in `'a'.b`, is nothing.
fn values(expr: &Expr) -> Result<BTreeSet<String>, String> {
    let mut found = BTreeSet::new();
    match expr {
        Expr::Name(name) => {
            found.insert(name.id.to_string());
        }
        Expr::Attribute(attribute) => {
            found = values(&attribute.value)?;
            if found.len() == 1 {
                found = found.iter().map(|path| format!("{path}.{}", attribute.attr)).collect();
            }
        }
        _ => {
            for child in children(expr)? {
                found.extend(values(child)?);
            }
        }
    }
    Ok(found)
}

/// The operands of the nodes Odoo's walk enters. Keyword arguments are not among them, so a name
/// there goes unread.
fn children(expr: &Expr) -> Result<Vec<&Expr>, String> {
    match expr {
        _ if expr.is_literal_expr() => Ok(vec![]),
        Expr::Dict(e) => e
            .items
            .iter()
            .flat_map(|item| [item.key.as_ref().ok_or(REFUSED.to_owned()), Ok(&item.value)])
            .collect(),
        _ => sequence(expr).or_else(|| operands(expr)).ok_or(REFUSED.to_owned()),
    }
}

fn sequence(expr: &Expr) -> Option<Vec<&Expr>> {
    match expr {
        Expr::List(e) => Some(e.elts.iter().collect()),
        Expr::Tuple(e) => Some(e.elts.iter().collect()),
        Expr::BoolOp(e) => Some(e.values.iter().collect()),
        Expr::Compare(e) => Some(e.operands.iter().collect()),
        Expr::Call(e) => Some(once(&*e.func).chain(&e.arguments.args).collect()),
        _ => None,
    }
}

fn operands(expr: &Expr) -> Option<Vec<&Expr>> {
    match expr {
        Expr::Subscript(e) => Some(vec![&e.value, &e.slice]),
        Expr::BinOp(e) => Some(vec![&e.left, &e.right]),
        Expr::UnaryOp(e) => Some(vec![&e.operand]),
        Expr::If(e) => Some(vec![&e.test, &e.body, &e.orelse]),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Vec<String> {
        names(text, &[]).unwrap_or_else(|e| panic!("{text}: {e}"))
    }

    #[test]
    fn a_constant_is_the_value_as_written_in_any_case() {
        for value in ["", "0", "1", "true", "false", "TRUE", "True", "fAlSe"] {
            assert!(constant(value), "{value:?}");
        }
        for value in [" ", " true", "true ", "\n    true\n", "\n0\n", "None", "2", "not true"] {
            assert!(!constant(value), "{value:?}");
        }
    }

    #[test]
    fn joins_the_trimmed_pieces_by_the_separator_as_written() {
        assert_eq!(join("x", "b", Some("or")), "xorb");
        assert_eq!(join("a", "b or c", Some("or")), "aorborc");
        assert_eq!(join("x", "b", None), "x,b");
        assert_eq!(join("", " true", Some(" or ")), "true");
        assert_eq!(join("a or b", "c", Some(" or ")), "a or b or c");
        assert_eq!(join("", " ", Some(" or ")), "");
        assert_eq!(join("a\n  b", " c ", Some(" ")), "a b c");
    }

    #[test]
    fn reads_the_names_of_each_node_kind() {
        assert_eq!(read("a == 1 and (b or not c)"), ["a", "b", "c"]);
        assert_eq!(read("a if b else [c, (d,)]"), ["a", "b", "c", "d"]);
        assert_eq!(read("{'x': a, b: 1}[c] + d"), ["a", "b", "c", "d"]);
        assert_eq!(read("a == ... or b == b'' or c == 1.5"), ["a", "b", "c"]);
    }

    #[test]
    fn a_call_reads_its_positional_arguments_only() {
        assert_eq!(read("f(a, key=b)"), ["a", "f"]);
    }

    #[test]
    fn a_path_counts_from_its_root_except_under_parent() {
        assert_eq!(read("a.b.c"), ["a"]);
        assert_eq!(read("parent.a.b"), ["parent.a.b"]);
        assert_eq!(read("parent.a"), ["parent.a"]);
        assert_eq!(read("(a or b).c"), ["a", "b"]);
        assert!(read("'a'.upper").is_empty());
    }

    #[test]
    fn context_names_and_bare_parent_read_no_field() {
        assert!(read("context.get('a') and uid and id and parent and True and None").is_empty());
        assert_eq!(read("parent.uid"), ["parent.uid"]);
        assert_eq!(read("parent.parent.a"), ["parent.parent.a"]);
    }

    #[test]
    fn lowercase_constants_are_names() {
        assert_eq!(read("a and true"), ["a", "true"]);
    }

    #[test]
    fn substitutes_what_the_loader_rewrites() {
        assert_eq!(read("a == %(base.x)d"), ["a"]);
        assert_eq!(read("a == %(base.x)s"), ["a"]);
        assert_eq!(read("a %% 2"), ["a"]);
        assert!(names("a == %%(base.x)d", &[]).is_err());
    }

    #[test]
    fn an_id_at_the_start_of_the_value_is_rewritten() {
        assert_eq!(read("%(x)d == a"), ["a"]);
        assert_eq!(read("\n    %(x)d == a\n"), ["a"]);
    }

    #[test]
    fn an_id_behind_a_percent_or_another_id_stays() {
        assert!(names("a %%%(x)d", &[]).is_err());
        assert!(names("%(x)d%(y)d", &[]).is_err());
    }

    #[test]
    fn ids_go_before_the_percent_escape() {
        assert_eq!(loaded("a %%%(x)d", &[]), "a %%(x)d");
        assert_eq!(loaded("a == %%(x)d", &[]), "a == %(x)d");
        assert_eq!(loaded("a %% 2", &[]), "a % 2");
        assert_eq!(loaded("a %% %(x)d", &[]), "a % 0");
    }

    #[test]
    fn an_id_cannot_lead_the_next() {
        assert_eq!(loaded("%(a)d%(b)d", &[]), "0%(b)d");
        assert_eq!(loaded("%(a)d+%(b)d", &[]), "0+0");
    }

    #[test]
    fn an_id_is_rewritten_wherever_its_text_stands() {
        assert_eq!(loaded("%(x)d %%%(x)d", &[]), "0 %0");
    }

    #[test]
    fn an_id_the_arch_takes_elsewhere_is_rewritten_behind_a_percent() {
        let x = ["%(x)d".to_owned()];
        assert_eq!(names("a %%%(x)d", &x), Ok(vec!["a".to_owned()]));
        assert!(names("a %%%(x)d", &["%(y)d".to_owned()]).is_err());
        assert_eq!(loaded("a %%%(x)d", &x), "a %0");
    }

    #[test]
    fn the_arch_ids_are_each_taken_once_in_order() {
        assert_eq!(arch_ids(["a %%%(x)d", "%(x)d", "%(x)d %(y)s"]), ["%(x)d", "%(y)s"]);
        assert!(arch_ids([""; 0]).is_empty());
    }

    #[test]
    fn an_id_ends_at_the_first_close_on_its_line() {
        assert_eq!(loaded("%(a)q %(b)d", &[]), "0");
        assert_eq!(loaded("%()d", &[]), "0");
        assert_eq!(loaded("%(a\n)d", &[]), "%(a\n)d");
    }

    #[test]
    fn refuses_a_syntax_error() {
        assert!(names("a and", &[]).is_err());
        assert!(names("  ", &[]).is_err());
        assert!(names("a = 1", &[]).is_err());
        assert!(names("a and\nb", &[]).is_err());
    }

    #[test]
    fn refuses_what_the_walk_leaves_out() {
        for text in [
            "[a for a in b]",
            "{a for a in b}",
            "(a for a in b)",
            "{a: 1 for a in b}",
            "lambda a: a",
            "{a, b}",
            "f'{a}'",
            "a[1:2]",
            "(a := 1)",
            "[*a]",
            "f(*a)",
            "{**a}",
        ] {
            assert_eq!(names(text, &[]), Err(REFUSED.to_owned()), "{text}");
        }
    }

    #[test]
    fn trims_what_an_attribute_spec_leaves_around_the_text() {
        assert_eq!(read("\n    a\n"), ["a"]);
    }
}
