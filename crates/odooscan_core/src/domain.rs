//! Literal Odoo domains, and the field paths their terms name.

use ruff_python_ast::{self as ast, Expr};
use ruff_python_parser::parse_expression;

use crate::facts::{ActionValue, Spanned};
use crate::python::str_lit;

pub(crate) fn items(expr: &Expr) -> Option<&[Expr]> {
    match expr {
        Expr::List(l) => Some(&l.elts),
        Expr::Tuple(t) => Some(&t.elts),
        _ => None,
    }
}

/// The string naming the field of each term, or None when a term is built at runtime, so the
/// domain cannot be read. The values of the terms may be any expression.
pub fn fields(expr: &Expr) -> Option<Vec<&ast::ExprStringLiteral>> {
    let mut out = vec![];
    for term in items(expr)? {
        match term {
            Expr::StringLiteral(s) if matches!(s.value.to_str(), "&" | "|" | "!") => {}
            // `(1, '=', 1)` is always true and names no field.
            _ => match items(term)?.first()? {
                Expr::StringLiteral(s) => out.push(s),
                Expr::NumberLiteral(_) => {}
                _ => return None,
            },
        }
    }
    Some(out)
}

/// Whether a literal domain has a term asking for `value` in `field`, with `=`, or with `in` a
/// literal list that holds it and allows nothing beyond `allowed`. An operator could lift that
/// term, and anything but a term may hold one.
pub(crate) fn requires(expr: &Expr, field: &str, value: &str, allowed: &[&str]) -> bool {
    items(expr).is_some_and(|terms| {
        terms.iter().all(|t| items(t).is_some()) && terms.iter().any(|t| keeps(t, field, value, allowed))
    })
}

/// Whether `term` asks for `value` in `field` and allows nothing beyond `allowed`.
fn keeps(term: &Expr, field: &str, value: &str, allowed: &[&str]) -> bool {
    let Some([Expr::StringLiteral(name), Expr::StringLiteral(op), right]) = items(term) else {
        return false;
    };
    if name.value.to_str() != field {
        return false;
    }
    match op.value.to_str() {
        "=" => matches!(right, Expr::StringLiteral(s) if s.value.to_str() == value),
        "in" => items(right).is_some_and(|list| only_allowed(list, value, allowed)),
        _ => false,
    }
}

/// Whether `list` holds `value` and every item is a string in `allowed`, since an item the scan
/// cannot read might be anything.
fn only_allowed(list: &[Expr], value: &str, allowed: &[&str]) -> bool {
    list.iter().any(|e| str_lit(e) == Some(value))
        && list.iter().all(|e| str_lit(e).is_some_and(|s| allowed.contains(&s)))
}

/// The literal values a domain of terms alone allows in `field`, from its first term on it with
/// `=` or `in`. None when no such term is there or it holds anything but strings.
pub(crate) fn values<'a>(expr: &'a Expr, field: &str) -> Option<Vec<&'a str>> {
    let terms = items(expr)?;
    if !terms.iter().all(|t| items(t).is_some()) {
        return None;
    }
    let right = terms.iter().find_map(|term| match items(term) {
        Some([Expr::StringLiteral(name), Expr::StringLiteral(op), right])
            if name.value.to_str() == field && matches!(op.value.to_str(), "=" | "in") =>
        {
            Some((op.value.to_str() == "in", right))
        }
        _ => None,
    })?;
    let strings = |values: &'a [Expr]| {
        values
            .iter()
            .map(|v| v.as_string_literal_expr().map(|s| s.value.to_str()))
            .collect()
    };
    match right {
        (true, list) => strings(items(list)?),
        (false, value) => strings(std::slice::from_ref(value)),
    }
}

/// The terms of a literal domain that holds every record: `TRUE_LEAF`, `(1, '=', 1)`, joined by
/// `&` alone. None for any other domain, Some of none for an empty one.
pub fn always_true(text: &str) -> Option<usize> {
    let parsed = parse_expression(text.trim()).ok()?;
    let mut leaves = 0;
    for term in items(parsed.expr())? {
        match term {
            Expr::StringLiteral(s) if s.value.to_str() == "&" => {}
            _ if true_leaf(term) => leaves += 1,
            _ => return None,
        }
    }
    Some(leaves)
}

/// Whether a literal domain of terms joined by `&` alone has a term on `field` that a record holding
/// `value` fails, so the domain holds none such. False for any other domain, or one Python cannot
/// parse, since its terms might hold such a record.
pub fn refuses(text: &str, field: &str, value: bool) -> bool {
    let Ok(parsed) = parse_expression(text.trim()) else {
        return false;
    };
    let Some(terms) = items(parsed.expr()) else {
        return false;
    };
    let joined = |t: &Expr| matches!(t, Expr::StringLiteral(s) if s.value.to_str() == "&") || items(t).is_some();
    terms.iter().all(joined) && terms.iter().any(|t| fails(t, field, value))
}

/// Whether `term` is on `field` and a record holding `value` fails it.
fn fails(term: &Expr, field: &str, value: bool) -> bool {
    let Some([Expr::StringLiteral(name), Expr::StringLiteral(op), right]) = items(term) else {
        return false;
    };
    if name.value.to_str() != field {
        return false;
    }
    let listed = || items(right).unwrap_or_default().iter().map(truth);
    match op.value.to_str() {
        "=" | "==" => truth(right).is_some_and(|b| b != value),
        "!=" | "<>" => truth(right) == Some(value),
        // A value the scan cannot read might be `value`.
        "in" => items(right).is_some() && listed().all(|b| b.is_some_and(|b| b != value)),
        "not in" => listed().any(|b| b == Some(value)),
        _ => false,
    }
}

/// The boolean a literal stands for in a domain: `True`, `False`, or the `1` and `0` Python
/// compares equal to them.
fn truth(expr: &Expr) -> Option<bool> {
    match expr {
        Expr::BooleanLiteral(b) => Some(b.value),
        Expr::NumberLiteral(n) => match &n.value {
            ast::Number::Int(i) => match i.as_u64() {
                Some(0) => Some(false),
                Some(1) => Some(true),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

fn true_leaf(term: &Expr) -> bool {
    let one = |e: &Expr| matches!(e, Expr::NumberLiteral(n) if matches!(&n.value, ast::Number::Int(i) if i.as_u64() == Some(1)));
    matches!(items(term), Some([left, Expr::StringLiteral(op), right]) if one(left) && op.value.to_str() == "=" && one(right))
}

/// The field paths of a domain written as text, as XML and string field attributes hold it.
pub fn parse(text: &str) -> Option<Vec<String>> {
    let parsed = parse_expression(text.trim()).ok()?;
    let fields = fields(parsed.expr())?;
    Some(fields.iter().map(|s| s.value.to_str().to_owned()).collect())
}

/// The operators whose term on a plain field an index on its column can serve.
const SERVED_OPERATORS: [&str; 9] = ["=", "=?", "in", "<", "<=", ">", ">=", "child_of", "parent_of"];

/// A field a domain filters on with a condition an index on its column can serve, by the kinds of
/// term that name it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Served {
    pub field: String,
    /// A term on the plain field other than `child_of` and `parent_of`.
    pub plain: bool,
    /// A `child_of` term on the plain field, which may match `parent_path` instead of the column
    /// when the comodel is the model itself.
    pub children: bool,
    /// A `parent_of` term on the plain field, which leaves the column alone when the comodel is the
    /// model itself, as Odoo reads the field to walk up.
    pub parents: bool,
    /// A dotted path, whatever its operator, or `any`, which becomes an `IN` on the column unless
    /// the field joins.
    pub through: bool,
}

/// The first segment of each field path of a domain written as text whose condition an index on
/// that column can serve. Empty when the domain cannot be read, or holds `'!'`, whose negation the
/// database scans for.
pub fn served_fields(text: &str) -> Vec<Served> {
    let Ok(parsed) = parse_expression(text.trim()) else {
        return vec![];
    };
    if fields(parsed.expr()).is_none() {
        return vec![];
    }
    let mut out: Vec<Served> = vec![];
    for term in items(parsed.expr()).unwrap_or_default() {
        if matches!(term, Expr::StringLiteral(s) if s.value.to_str() == "!") {
            return vec![];
        }
        let Some((head, kind)) = served(term) else {
            continue;
        };
        let index = match out.iter().position(|s| s.field == head) {
            Some(index) => index,
            None => {
                out.push(Served {
                    field: head.to_owned(),
                    ..Served::default()
                });
                out.len() - 1
            }
        };
        let entry = &mut out[index];
        match kind {
            Term::Plain => entry.plain = true,
            Term::Children => entry.children = true,
            Term::Parents => entry.parents = true,
            Term::Through => entry.through = true,
        }
    }
    out
}

/// How a term an index serves reaches its first field, as `Served` tells them apart.
enum Term {
    Plain,
    Children,
    Parents,
    Through,
}

/// The first segment of the path of `term`, and how it reaches that field, when an index serves it.
fn served(term: &Expr) -> Option<(&str, Term)> {
    let [Expr::StringLiteral(name), op, _] = items(term)? else {
        return None;
    };
    let path = name.value.to_str();
    let (head, dotted) = path.split_once('.').map_or((path, false), |(head, _)| (head, true));
    let op = op.as_string_literal_expr().map(|s| s.value.to_str());
    let kind = match op {
        _ if dotted => Term::Through,
        Some("any") => Term::Through,
        Some("child_of") => Term::Children,
        Some("parent_of") => Term::Parents,
        Some(op) if SERVED_OPERATORS.contains(&op) => Term::Plain,
        _ => return None,
    };
    Some((head, kind))
}

/// The field paths of the domain a record rule writes, at that domain.
pub fn written_fields(domain: &ActionValue) -> Vec<Spanned<String>> {
    let ActionValue::Literal(text) = domain else {
        return vec![];
    };
    let spanned = |value| Spanned { value, pos: text.pos };
    parse(&text.value)
        .unwrap_or_default()
        .into_iter()
        .map(spanned)
        .collect()
}

/// Whether `written_fields` gives every field path of the domain a record rule writes: it reads
/// each term, and none holds a subdomain, whose paths it leaves out. An empty domain has none.
pub fn read_in_full(domain: &ActionValue) -> bool {
    let ActionValue::Literal(text) = domain else {
        return false;
    };
    let Ok(parsed) = parse_expression(text.value.trim()) else {
        return text.value.is_empty();
    };
    let terms = items(parsed.expr()).unwrap_or_default();
    fields(parsed.expr()).is_some() && !terms.iter().any(holds_subdomain)
}

/// Whether the operator of `term` takes a domain on the comodel, or is one only a run tells.
fn holds_subdomain(term: &Expr) -> bool {
    let plain = |op: &Expr| str_lit(op).is_some_and(|op| !op.contains("any"));
    items(term).is_some_and(|t| !t.get(1).is_some_and(plain))
}

/// The name of the model a `search` of `ir.model` finds. Only one term `('model', '=', name)` tells
/// it without a run.
pub fn searched_model(search: &str) -> Option<String> {
    let parsed = parse_expression(search.trim()).ok()?;
    let [term] = items(parsed.expr())? else {
        return None;
    };
    let [
        Expr::StringLiteral(field),
        Expr::StringLiteral(op),
        Expr::StringLiteral(model),
    ] = items(term)?
    else {
        return None;
    };
    (field.value.to_str() == "model" && op.value.to_str() == "=").then(|| model.value.to_str().to_owned())
}

/// The model, None when only a run tells it, and the name of the field a `search` of
/// `ir.model.fields` finds. A literal term on each tells them, as any other only narrows the
/// search.
pub fn searched_field(search: &str) -> Option<(Option<String>, String)> {
    let parsed = parse_expression(search.trim()).ok()?;
    let terms = items(parsed.expr())?.iter().filter(|t| str_lit(t) != Some("&"));
    let terms = terms.map(items).collect::<Option<Vec<_>>>()?;
    let equals = |names: &[&str]| {
        terms.iter().find_map(|term| match term {
            [field, op, value] if names.contains(&str_lit(field)?) && str_lit(op)? == "=" => {
                str_lit(value).map(str::to_owned)
            }
            _ => None,
        })
    };
    equals(&["name"]).map(|name| (equals(&["model", "model_id.model"]), name))
}

/// The fields a context's `group_by` key names, without a `:month`-style granularity.
pub fn group_by(context: &str) -> Vec<String> {
    let Ok(parsed) = parse_expression(context.trim()) else {
        return vec![];
    };
    let Expr::Dict(dict) = parsed.expr() else {
        return vec![];
    };
    let value = dict.items.iter().find_map(|i| match &i.key {
        Some(Expr::StringLiteral(k)) if k.value.to_str() == "group_by" => Some(&i.value),
        _ => None,
    });
    let names: Vec<&str> = match value {
        Some(Expr::StringLiteral(s)) => s.value.to_str().split(',').collect(),
        Some(v) => items(v)
            .unwrap_or_default()
            .iter()
            .filter_map(|e| e.as_string_literal_expr().map(|s| s.value.to_str()))
            .collect(),
        None => vec![],
    };
    names
        .into_iter()
        .map(|n| n.split(':').next().unwrap_or_default().trim().to_owned())
        .filter(|n| !n.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_fields_with_any_values() {
        let fields = parse("['|', ('state', '=', 'done'), ('user_id', '=', uid), (1, '=', 1)]");
        assert_eq!(fields, Some(vec!["state".to_owned(), "user_id".to_owned()]));
    }

    #[test]
    fn runtime_terms_skip_the_domain() {
        assert_eq!(parse("[('state', '=', 'done')] + extra"), None);
        assert_eq!(parse("[(field, '=', 1)]"), None);
        assert_eq!(parse("[*base, ('a', '=', 1)]"), None);
    }

    #[test]
    fn unreadable_domains_name_no_field() {
        for text in [
            "[('a', '=', %(x)d)]",
            "[('a', '=', 1)] if x else []",
            "[('a', '=', 1)] + [('b', '=', 2)]",
            "dict(a=1)",
            "[(x.y, '=', 1)]",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
    }

    #[test]
    fn tells_a_domain_that_holds_every_record() {
        assert_eq!(always_true("[]"), Some(0));
        assert_eq!(always_true(" [(1, '=', 1)] "), Some(1));
        assert_eq!(always_true("['&', (1, '=', 1), [1, '=', 1]]"), Some(2));
        assert_eq!(always_true("((1, '=', 1),)"), Some(1));
        for text in [
            "",
            "False",
            "[(1, '=', 0)]",
            "[(0, '=', 0)]",
            "[(1, '!=', 1)]",
            "['|', (1, '=', 1), ('a', '=', 1)]",
            "['!', (1, '=', 1)]",
            "[(1, '=', 1), ('a', '=', 1)]",
            "[(1, '=', 1)] + extra",
            "[('id', '!=', False)]",
        ] {
            assert_eq!(always_true(text), None, "{text}");
        }
    }

    #[test]
    fn tells_a_domain_that_refuses_a_value() {
        for text in [
            "[('public', '=', False)]",
            "[('public', '==', 0)]",
            "[('public', '!=', True)]",
            "[('public', '<>', 1)]",
            "[('public', 'in', [False])]",
            "[('public', 'in', [])]",
            "[('public', 'not in', (True, x))]",
            "['&', ('res_model', '=', 'x.y'), ('public', '=', False)]",
            "[('res_model', '=', 'x.y'), ('public', '=', False)]",
        ] {
            assert!(refuses(text, "public", true), "{text}");
        }
        for text in [
            "[]",
            "[('public', '=', True)]",
            "[('public', '!=', False)]",
            "[('public', 'in', [False, x])]",
            "[('public', 'in', flags)]",
            "[('public', 'not in', [False])]",
            "[('public', '=', x)]",
            "[('name', '=', False)]",
            "['|', ('public', '=', False), ('res_model', '=', 'x.y')]",
            "['!', ('public', '=', True)]",
            "[('public', '=', False)] + extra",
            "[('public', '=', False)",
        ] {
            assert!(!refuses(text, "public", true), "{text}");
        }
    }

    /// A `Served` of `field` that a plain, a `child_of`, a `parent_of` and a through term name as
    /// given.
    fn kinds(field: &str, plain: bool, children: bool, parents: bool, through: bool) -> Served {
        let field = field.to_owned();
        Served {
            field,
            plain,
            children,
            parents,
            through,
        }
    }

    #[test]
    fn served_fields_keep_what_an_index_serves() {
        assert_eq!(
            served_fields("['|', ('a', '=', 1), ('b', 'child_of', [2]), (1, '=', 1)]"),
            [
                kinds("a", true, false, false, false),
                kinds("b", false, true, false, false)
            ]
        );
        for op in SERVED_OPERATORS {
            let (children, parents) = (op == "child_of", op == "parent_of");
            assert_eq!(
                served_fields(&format!("[('a', '{op}', 1)]")),
                [kinds("a", !children && !parents, children, parents, false)],
                "{op}"
            );
        }
        for op in ["!=", "not in", "ilike", "like", "=like", "not any", "<>", "=="] {
            assert!(served_fields(&format!("[('a', '{op}', 1)]")).is_empty(), "{op}");
        }
        assert!(served_fields("[('a', op, 1)]").is_empty());
        let through = [kinds("a", false, false, false, true)];
        assert_eq!(served_fields("[('a.b', 'ilike', 'x')]"), through);
        assert_eq!(served_fields("[('a.b', op, 1)]"), through);
        assert_eq!(served_fields("[('a.b', 'child_of', 1)]"), through);
        assert_eq!(served_fields("[('a', 'any', [('b', '=', 1)])]"), through);
    }

    #[test]
    fn served_fields_merge_one_field_and_drop_unreadable_domains() {
        assert_eq!(
            served_fields("[('a.b', '=', 1), ('a.c', '!=', 1)]"),
            [kinds("a", false, false, false, true)]
        );
        assert_eq!(
            served_fields("[('a.b', '=', 1), ('a', '=', 1)]"),
            [kinds("a", true, false, false, true)]
        );
        assert_eq!(
            served_fields("[('a', 'child_of', 1), ('a', 'parent_of', 1), ('a.b', '=', 1)]"),
            [kinds("a", false, true, true, true)]
        );
        assert_eq!(
            served_fields("[('a', 'parent_of', 1), ('b', 'child_of', 1)]"),
            [
                kinds("a", false, false, true, false),
                kinds("b", false, true, false, false)
            ]
        );
        for text in [
            "",
            "[",
            "False",
            "[('a', '=', 1)] + extra",
            "[(field, '=', 1)]",
            "['!', ('b', '=', 1), ('a', '=', 1)]",
            "['&', ('a', '=', 1), '!', ('b', '=', 1)]",
        ] {
            assert!(served_fields(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn written_fields_sit_at_the_domain() {
        let pos = crate::facts::Pos { line: 3, col: 4 };
        let text = Spanned {
            value: "[('a.b', '=', 1)]".to_owned(),
            pos,
        };
        let fields = written_fields(&ActionValue::Literal(text));
        assert_eq!((fields[0].value.as_str(), fields[0].pos), ("a.b", pos));
        assert!(written_fields(&ActionValue::Opaque).is_empty());
        assert!(written_fields(&ActionValue::Unset).is_empty());
    }

    #[test]
    fn reads_in_full_a_domain_whose_paths_are_all_written_fields() {
        let full = |value: &str| {
            let (value, pos) = (value.to_owned(), crate::facts::Pos { line: 1, col: 1 });
            read_in_full(&ActionValue::Literal(Spanned { value, pos }))
        };
        for text in ["", "[]", "['|', (1, '=', 1), ('a.b', 'in', ids)]"] {
            assert!(full(text), "{text}");
        }
        for text in [
            "[",
            "False",
            "[('a', '=', 1)] + extra",
            "[(field, '=', 1)]",
            "[('a', op, 1)]",
            "[('a', 'any', [('b', '=', 1)])]",
            "[('a', 'not any', [('b', '=', 1)])]",
        ] {
            assert!(!full(text), "{text}");
        }
        assert!(!read_in_full(&ActionValue::Opaque));
    }

    #[test]
    fn reads_the_model_a_search_finds() {
        assert_eq!(searched_model("[('model', '=', 'a.b')]").as_deref(), Some("a.b"));
        assert_eq!(
            searched_model(" [(\"model\", \"=\", \"a.b\")] ").as_deref(),
            Some("a.b")
        );
        for search in [
            "[('name', '=', 'a.b')]",
            "[('model', '!=', 'a.b')]",
            "[('model', 'in', ['a.b'])]",
            "[('model', '=', name)]",
            "[('model', '=', 'a.b'), ('name', '=', 'c')]",
            "[]",
            "[",
        ] {
            assert_eq!(searched_model(search), None, "{search}");
        }
    }

    #[test]
    fn reads_the_field_a_search_finds() {
        for search in [
            "[('model', '=', 'a.b'), ('name', '=', 'c')]",
            " ['&', ('name', '=', 'c'), ('model_id.model', '=', 'a.b')] ",
            "[('state', '=', state), ('model', '=', 'a.b'), ('name', '=', 'c')]",
        ] {
            let found = Some((Some("a.b".to_owned()), "c".to_owned()));
            assert_eq!(searched_field(search), found, "{search}");
        }
        for search in [
            "[('model_id', '=', ref('model_a_b')), ('name', '=', 'c')]",
            "[('model', '!=', 'a.b'), ('name', '=', 'c')]",
            "[('name', '=', 'c')]",
        ] {
            assert_eq!(searched_field(search), Some((None, "c".to_owned())), "{search}");
        }
        for search in [
            "['|', ('model', '=', 'a.b'), ('name', '=', 'c')]",
            "[('model', '=', 'a.b'), ('name', '=', 'c')] + extra",
            "[('model', '=', 'a.b'), ('name', '!=', 'c')]",
            "[('model', '=', 'a.b'), ('name', '=', field)]",
            "[('model', '=', 'a.b'), ('ttype', '=', 'char')]",
            "[]",
            "",
        ] {
            assert_eq!(searched_field(search), None, "{search}");
        }
    }

    #[test]
    fn requires_allows_only_listed_values() {
        let allowed = ["installed", "to upgrade", "to remove"];
        let requires = |text: &str| {
            let parsed = parse_expression(text).unwrap();
            requires(parsed.expr(), "state", "installed", &allowed)
        };
        for text in [
            "[('state', '=', 'installed')]",
            "[('state', 'in', ['installed'])]",
            "[('state', 'in', ('installed', 'to upgrade', 'to remove'))]",
            "[('state', 'in', ['installed', 'uninstalled']), ('state', '=', 'installed')]",
        ] {
            assert!(requires(text), "{text}");
        }
        for text in [
            "[('state', 'in', ['installed', 'uninstalled'])]",
            "[('state', 'in', ['installed', 'to install'])]",
            "[('state', 'in', ['installed', state])]",
            "[('name', 'in', ['installed'])]",
            "[('state', 'in', ['to upgrade'])]",
            "[('state', 'in', states)]",
            "['|', ('state', '=', 'installed'), ('state', '=', 'uninstalled')]",
        ] {
            assert!(!requires(text), "{text}");
        }
    }

    #[test]
    fn reads_the_values_a_term_allows() {
        let values = |text: &str| {
            let parsed = parse_expression(text).unwrap();
            values(parsed.expr(), "name").map(|v| v.join(","))
        };
        assert_eq!(
            values("[('state', '=', 'installed'), ('name', '=', 'a')]").as_deref(),
            Some("a")
        );
        assert_eq!(
            values("[('name', 'in', ['a', 'b']), ('name', '=', 'c')]").as_deref(),
            Some("a,b")
        );
        assert_eq!(values("[('name', 'in', ('a',))]").as_deref(), Some("a"));
        for text in [
            "[('state', '=', 'installed')]",
            "[('name', '!=', 'a')]",
            "[('name', '=', name)]",
            "[('name', 'in', ['a', name])]",
            "[('name', 'in', names)]",
            "['|', ('name', '=', 'a'), ('name', '=', 'b')]",
            "[('name', '=', 'a')] + extra",
        ] {
            assert_eq!(values(text), None, "{text}");
        }
    }

    #[test]
    fn group_by_drops_granularity() {
        assert_eq!(group_by("{'group_by': 'date:month'}"), vec!["date"]);
        assert_eq!(
            group_by("{'group_by': ['stage_id', 'user_id']}"),
            vec!["stage_id", "user_id"]
        );
        assert!(group_by("{'search_default_mine': 1}").is_empty());
    }
}
