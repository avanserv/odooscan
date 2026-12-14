//! What an `eval` writes, as far as it reads without a run: `ref()`, x2many commands, a string.

use std::collections::BTreeMap;

use ruff_python_ast::helpers::Truthiness;
use ruff_python_ast::{self as ast, Expr};
use ruff_python_parser::parse_expression;
use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::facts::{RowsClear, Spanned, WrittenValue};

/// The value of an `eval`. Most are other expressions, so only those that may hold a value are parsed.
/// Python allows spaces before the parenthesis of a call, so the parser decides what calls `ref`.
pub fn written(eval: &Spanned<String>) -> WrittenValue {
    let text = eval.value.trim();
    if !text.contains("ref") && !text.starts_with(['\'', '"']) {
        return WrittenValue::Opaque;
    }
    let Ok(parsed) = parse_expression(text) else {
        return WrittenValue::Opaque;
    };
    let spanned = |value: String| Spanned { value, pos: eval.pos };
    let ids = |ids: Vec<String>| WrittenValue::Ids(ids.into_iter().map(spanned).collect());
    match parsed.expr() {
        // Below saas~19.3 an empty string clears a selection, as Odoo validates only what is true.
        // From there Odoo validates it too, a refusal OD322 leaves unreported.
        Expr::StringLiteral(s) if s.value.is_empty() => WrittenValue::Opaque,
        Expr::StringLiteral(s) => WrittenValue::Text(spanned(s.value.to_str().to_owned())),
        Expr::List(list) => commands(&list.elts).map_or(WrittenValue::Opaque, ids),
        expr => ref_id(expr).map_or(WrittenValue::Opaque, |id| ids(vec![id])),
    }
}

/// Whether an `eval` is a literal that tests false, which writes no value to a many2one. A name or a
/// call only a run can tell is not one.
pub fn is_false(eval: &str) -> bool {
    parse_expression(eval.trim()).is_ok_and(|p| falsy(p.expr()))
}

/// Whether an `eval` is a list literal, which names no record as a many2one: Odoo writes False
/// for an empty one and fails to cast any other to an id.
pub fn is_list(eval: &str) -> bool {
    parse_expression(eval.trim()).is_ok_and(|p| matches!(p.expr(), Expr::List(_)))
}

/// The text of an `eval` that is a string literal, an empty one included.
pub fn literal_string(eval: &str) -> Option<String> {
    string(parse_expression(eval.trim()).ok()?.expr())
}

pub(crate) fn falsy(expr: &Expr) -> bool {
    Truthiness::from_expr(expr, |_| false).into_bool() == Some(false)
}

/// The rows of an `eval` of `view_ids` that carry a view: one item each, none when its type does not
/// read. A row without a view names none, so Odoo still looks a view up for its type. An item
/// that may hide a view counts as such a row. Odoo tests `eval` for truth, so an empty one writes no
/// expression.
pub fn view_rows(eval: &str) -> Vec<Option<String>> {
    if eval.is_empty() {
        return vec![];
    }
    let Ok(parsed) = parse_expression(eval.trim()) else {
        return vec![None];
    };
    match parsed.expr() {
        expr if falsy(expr) => vec![],
        Expr::List(list) => list.elts.iter().filter_map(view_row).collect(),
        _ => vec![None],
    }
}

/// What one command gives `view_rows`, nothing when it adds no row with a view.
fn view_row(item: &Expr) -> Option<Option<String>> {
    match item {
        Expr::Tuple(t) => tuple_view_row(&t.elts),
        Expr::Call(c) => call_view_row(c),
        _ => Some(None),
    }
}

fn tuple_view_row(elts: &[Expr]) -> Option<Option<String>> {
    match (command_code(elts), elts.get(2)) {
        (Some(0), Some(values)) => created_view_row(values),
        (Some(5), _) => None,
        (Some(6), Some(ids)) if falsy(ids) => None,
        _ => Some(None),
    }
}

fn call_view_row(call: &ast::ExprCall) -> Option<Option<String>> {
    match (command_name(call), call.arguments.args.first()) {
        (Some("create"), Some(values)) => created_view_row(values),
        (Some("clear"), _) => None,
        (Some("set"), Some(ids)) if falsy(ids) => None,
        _ => Some(None),
    }
}

fn created_view_row(values: &Expr) -> Option<Option<String>> {
    let Some(values) = row_values(values) else {
        return Some(None);
    };
    row_value(&values, "view_id").filter(|view| !falsy(view))?;
    Some(row_value(&values, "view_mode").and_then(string))
}

/// What each row an `eval` of a one2many creates or updates writes: an unread `name` alone for one
/// only a run tells. A key given twice keeps its last value, as in Python.
pub fn written_rows(eval: &Spanned<String>) -> Vec<Vec<(String, WrittenValue)>> {
    let unread = || vec![("name".to_owned(), WrittenValue::Opaque)];
    let Ok(parsed) = parse_expression(eval.value.trim()) else {
        return vec![unread()];
    };
    let spanned = |value: String| Spanned { value, pos: eval.pos };
    let value = |expr: &Expr| match string(expr) {
        Some(text) => WrittenValue::Text(spanned(text)),
        None => ref_id(expr).map_or(WrittenValue::Opaque, |id| WrittenValue::Ids(vec![spanned(id)])),
    };
    let row = |values: &Expr| {
        let last: BTreeMap<_, _> = row_values(values)?.into_iter().collect();
        Some(last.into_iter().map(|(name, v)| (name.to_owned(), value(v))).collect())
    };
    let commanded = |item: &Expr| match command(item) {
        Some((0 | 1, rest)) => rest.last().and_then(row).or_else(|| Some(unread())),
        Some(_) => None,
        None => Some(unread()),
    };
    match parsed.expr() {
        expr if falsy(expr) => vec![],
        Expr::List(list) => list.elts.iter().filter_map(commanded).collect(),
        _ => vec![unread()],
    }
}

/// The value of `name` among the values of a row. A key given twice keeps its last value, as in
/// Python.
fn row_value<'a>(values: &[(&str, &'a Expr)], name: &str) -> Option<&'a Expr> {
    values.iter().rev().find(|(key, _)| *key == name).map(|(_, v)| *v)
}

/// The literal types of the rows without a view an `eval` of `view_ids` creates after its last
/// clear or set. Odoo gives the action's `view_id` only to a type no row holds (18.0
/// `odoo/addons/base/models/ir_actions.py:282-291`). Below saas~12.5 a clear drops the rows before
/// it in its list, from there it keeps them; a set drops them through 15.0, and an item that does
/// not read may be either, so only the rows after the last of these count.
pub fn bare_rows(eval: &str) -> Vec<String> {
    let Ok(parsed) = parse_expression(eval.trim()) else {
        return vec![];
    };
    let Expr::List(list) = parsed.expr() else {
        return vec![];
    };
    let mut kinds = vec![];
    for item in &list.elts {
        match command(item) {
            Some((0, rest)) => kinds.extend(rest.last().and_then(bare_row)),
            Some((1..=4, _)) => {}
            _ => kinds.clear(),
        }
    }
    kinds
}

/// The type of a created row whose values read without a view that may be true.
fn bare_row(values: &Expr) -> Option<String> {
    let values = row_values(values)?;
    if row_value(&values, "view_id").is_some_and(|view| !falsy(view)) {
        return None;
    }
    row_value(&values, "view_mode").and_then(string)
}

/// How an `eval` of `view_ids` drops the rows the action holds. Through saas~12.4 Odoo writes
/// nothing for a false value, from there it clears (`9920f20e4c77`, 18.0 `odoo/fields.py:4590`).
/// Once a create or a link came before it in the write, from saas~12.5 Odoo skips a clear or an
/// empty set, and from 16.0 links the ids of a set instead (18.0 `odoo/fields.py:4777-4794`, 20.0
/// `odoo/orm/fields_relational.py:1100`), so only a clear or a set before both drops the rows on
/// every series.
pub fn clears_rows(eval: &str) -> RowsClear {
    // Odoo tests `eval` for truth, so an empty one writes the text, which it skips.
    if eval.trim().is_empty() {
        return RowsClear::Kept;
    }
    let Ok(parsed) = parse_expression(eval.trim()) else {
        return RowsClear::Maybe;
    };
    let Expr::List(list) = parsed.expr() else {
        return if falsy(parsed.expr()) {
            RowsClear::Falsy
        } else {
            RowsClear::Maybe
        };
    };
    let codes: Vec<_> = list
        .elts
        .iter()
        .map(|item| command(item).map(|(code, _)| code))
        .collect();
    let first = codes.iter().find(|code| !matches!(code, Some(1..=3)));
    if first.is_some_and(|code| matches!(code, Some(5 | 6))) {
        RowsClear::Listed
    } else if codes.iter().any(|code| matches!(code, None | Some(5 | 6))) {
        RowsClear::Maybe
    } else {
        RowsClear::Kept
    }
}

/// Whether a `context` may hold `key`: it names it, or only a run tells its keys.
pub fn may_hold(context: &str, key: &str) -> bool {
    let parsed = parse_expression(context.trim());
    let pairs = parsed.as_ref().ok().and_then(|p| row_values(p.expr()));
    pairs.is_none_or(|pairs| pairs.iter().any(|(k, _)| *k == key))
}

/// The pairs of a dict literal or a keyword `dict()`, none when a key only a run tells may be any.
fn row_values(values: &Expr) -> Option<Vec<(&str, &Expr)>> {
    match values {
        Expr::Dict(dict) => dict.items.iter().map(dict_pair).collect(),
        Expr::Call(call) if is_keyword_dict(call) => call.arguments.keywords.iter().map(keyword_pair).collect(),
        _ => None,
    }
}

fn dict_pair(item: &ast::DictItem) -> Option<(&str, &Expr)> {
    let Some(Expr::StringLiteral(key)) = &item.key else {
        return None;
    };
    Some((key.value.to_str(), &item.value))
}

fn is_keyword_dict(call: &ast::ExprCall) -> bool {
    call.arguments.args.is_empty() && matches!(&*call.func, Expr::Name(n) if n.id.as_str() == "dict")
}

fn keyword_pair(keyword: &ast::Keyword) -> Option<(&str, &Expr)> {
    Some((keyword.arg.as_ref()?.as_str(), &keyword.value))
}

/// The properties a value gives a `Properties` field: the keys of a dict, or the `name` of each
/// dict of a list. A false value gives none, and only a run tells what any other value does.
pub fn properties(value: &str) -> Option<Vec<String>> {
    let text = value.trim();
    if text.is_empty() {
        return Some(vec![]);
    }
    let parsed = parse_expression(text).ok()?;
    match parsed.expr() {
        expr if falsy(expr) => Some(vec![]),
        Expr::StringLiteral(s) => json_properties(s.value.to_str()),
        Expr::List(list) => {
            let name = |item: &Expr| string(row_value(&row_values(item)?, "name")?);
            list.elts.iter().map(name).collect()
        }
        expr => Some(row_values(expr)?.into_iter().map(|(key, _)| key.to_owned()).collect()),
    }
}

/// What `properties` tells of a text that is JSON. Any text of a data file may come here, and
/// `IgnoredAny` skips a value without recursion, however deep it nests.
pub fn json_properties(text: &str) -> Option<Vec<String>> {
    let text = text.trim();
    if text.is_empty() {
        return Some(vec![]);
    }
    if text.starts_with('{') {
        let dict: BTreeMap<String, IgnoredAny> = serde_json::from_str(text).ok()?;
        return Some(dict.into_keys().collect());
    }
    // `Property` alone also reads a list, its fields in order.
    let _: Vec<BTreeMap<String, IgnoredAny>> = serde_json::from_str(text).ok()?;
    let list: Vec<Property> = serde_json::from_str(text).ok()?;
    Some(list.into_iter().map(|property| property.name).collect())
}

#[derive(Deserialize)]
struct Property {
    name: String,
}

/// Whether an `eval` is a list of x2many commands that all keep the other rows of the field.
pub fn incremental(eval: &str) -> bool {
    let Ok(parsed) = parse_expression(eval.trim()) else {
        return false;
    };
    let Expr::List(list) = parsed.expr() else {
        return false;
    };
    !list.elts.is_empty() && list.elts.iter().all(keeps_rows)
}

fn keeps_rows(item: &Expr) -> bool {
    match item {
        Expr::Tuple(t) => matches!(command_code(&t.elts), Some(0..=4)),
        Expr::Call(c) => matches!(
            command_name(c),
            Some("create" | "update" | "delete" | "unlink" | "link")
        ),
        _ => false,
    }
}

/// What an `eval` of a many2many links: the ids it adds, and whether the rows written before stay.
#[derive(Debug, PartialEq)]
pub struct Linked {
    pub ids: Vec<String>,
    pub keeps: bool,
}

/// What an `eval` of x2many commands links. A false `eval` other than a list clears the field, and
/// an empty list of commands changes nothing (18.0 `odoo/fields.py:4585-4596`). None when an item
/// is no command, names an id only a run tells, or removes a row, which may be one linked before.
pub fn linked(eval: &str) -> Option<Linked> {
    let parsed = parse_expression(eval.trim()).ok()?;
    let mut linked = Linked {
        ids: vec![],
        keeps: true,
    };
    let expr = parsed.expr();
    if !matches!(expr, Expr::List(_)) && falsy(expr) {
        linked.keeps = false;
        return Some(linked);
    }
    let Expr::List(list) = expr else { return None };
    for item in &list.elts {
        let (code, rest) = command(item)?;
        link(&mut linked, code, rest)?;
    }
    Some(linked)
}

/// The code of a command, a tuple or a `Command` call, and the items after it.
fn command(item: &Expr) -> Option<(u64, &[Expr])> {
    match item {
        Expr::Tuple(t) => Some((command_code(&t.elts)?, t.elts.get(1..).unwrap_or_default())),
        Expr::Call(c) => Some((named_code(command_name(c)?)?, &c.arguments.args)),
        _ => None,
    }
}

/// The code of the tuple a `Command` method builds.
fn named_code(name: &str) -> Option<u64> {
    let codes = ["create", "update", "delete", "unlink", "link", "clear", "set"];
    codes.iter().position(|c| *c == name).map(|at| at as u64)
}

/// Applies one command, given the items after its code: a tuple and a `Command` call both hold the
/// id of a link first and the ids of a set last.
fn link(linked: &mut Linked, code: u64, rest: &[Expr]) -> Option<()> {
    match code {
        0 | 1 => Some(()),
        4 => push_ref(rest.first()?, &mut linked.ids),
        5 | 6 => {
            linked.ids.clear();
            linked.keeps = false;
            if code == 6 {
                push_refs(rest.last()?, &mut linked.ids)?;
            }
            Some(())
        }
        _ => None,
    }
}

/// The `ref()` ids of the rows an `eval` of a one2many links, sets, unlinks or deletes. Each moves
/// the row to the record written or removes it, so the row leaves the record it was on. An item
/// that does not read is skipped, as it may name any row or none.
pub fn taken_rows(eval: &str) -> Vec<String> {
    commanded_rows(eval, |code| matches!(code, 2..=4 | 6))
}

/// The `ref()` ids of the rows an `eval` of a one2many updates, which stay where they are.
pub fn updated_rows(eval: &str) -> Vec<String> {
    commanded_rows(eval, |code| code == 1)
}

/// The `ref()` ids the commands of `eval` whose code `picked` accepts name.
fn commanded_rows(eval: &str, picked: fn(u64) -> bool) -> Vec<String> {
    let mut ids = vec![];
    let Ok(parsed) = parse_expression(eval.trim()) else {
        return ids;
    };
    let Expr::List(list) = parsed.expr() else {
        return ids;
    };
    for (code, rest) in list.elts.iter().filter_map(command).filter(|(code, _)| picked(*code)) {
        // A tuple and a `Command` call both hold the id of a single row first and a set's ids last.
        match code {
            1..=4 => rest.first().and_then(|id| push_ref(id, &mut ids)),
            6 => rest.last().and_then(|set| push_refs(set, &mut ids)),
            _ => None,
        };
    }
    ids
}

/// The items of a tuple or a list, each none unless it is a string literal.
pub fn strings(eval: &str) -> Vec<Option<String>> {
    let Ok(parsed) = parse_expression(eval.trim()) else {
        return vec![];
    };
    let (Expr::Tuple(ast::ExprTuple { elts, .. }) | Expr::List(ast::ExprList { elts, .. })) = parsed.expr() else {
        return vec![];
    };
    elts.iter().map(string).collect()
}

fn string(item: &Expr) -> Option<String> {
    match item {
        Expr::StringLiteral(s) => Some(s.value.to_str().to_owned()),
        _ => None,
    }
}

/// The id of a `ref()` call: its second argument only says what a missing id gives.
fn ref_id(expr: &Expr) -> Option<String> {
    let Expr::Call(call) = expr else { return None };
    let Expr::Name(name) = &*call.func else { return None };
    if name.id.as_str() != "ref" {
        return None;
    }
    let Expr::StringLiteral(id) = call.arguments.args.first()? else {
        return None;
    };
    Some(id.value.to_str().to_owned())
}

/// The ids a list of x2many commands names. None when an item is no command, or holds an id only a
/// run tells.
fn commands(items: &[Expr]) -> Option<Vec<String>> {
    let mut ids = vec![];
    for item in items {
        match item {
            Expr::Tuple(t) => tuple_command(&t.elts, &mut ids)?,
            Expr::Call(c) => call_command(c, &mut ids)?,
            _ => return None,
        }
    }
    Some(ids)
}

/// `(0, ...)` creates a record and `(5, ...)` clears the field, so neither names one.
fn tuple_command(elts: &[Expr], ids: &mut Vec<String>) -> Option<()> {
    match command_code(elts)? {
        0 | 5 => Some(()),
        1..=4 => push_ref(elts.get(1)?, ids),
        6 => push_refs(elts.get(2)?, ids),
        _ => None,
    }
}

fn command_code(elts: &[Expr]) -> Option<u64> {
    let Expr::NumberLiteral(code) = elts.first()? else {
        return None;
    };
    let ast::Number::Int(code) = &code.value else {
        return None;
    };
    code.as_u64()
}

/// The method of a `Command.x()` call.
fn command_name(call: &ast::ExprCall) -> Option<&str> {
    let Expr::Attribute(method) = &*call.func else {
        return None;
    };
    matches!(&*method.value, Expr::Name(n) if n.id.as_str() == "Command").then(|| method.attr.as_str())
}

fn call_command(call: &ast::ExprCall, ids: &mut Vec<String>) -> Option<()> {
    let first = call.arguments.args.first();
    match command_name(call)? {
        "create" | "clear" => Some(()),
        "link" | "unlink" | "update" | "delete" => push_ref(first?, ids),
        "set" => push_refs(first?, ids),
        _ => None,
    }
}

fn push_ref(expr: &Expr, ids: &mut Vec<String>) -> Option<()> {
    ids.push(ref_id(expr)?);
    Some(())
}

fn push_refs(expr: &Expr, ids: &mut Vec<String>) -> Option<()> {
    let items = match expr {
        Expr::List(l) => &l.elts,
        Expr::Tuple(t) => &t.elts,
        _ => return None,
    };
    items.iter().try_for_each(|item| push_ref(item, ids))
}

#[cfg(test)]
mod tests {
    use crate::facts::Pos;

    use super::*;

    fn read(eval: &str) -> Option<Vec<String>> {
        let value = eval.to_owned();
        let pos = Pos { line: 1, col: 1 };
        match written(&Spanned { value, pos }) {
            WrittenValue::Ids(ids) => Some(ids.into_iter().map(|i| i.value).collect()),
            WrittenValue::Text(text) => Some(vec![format!("text:{}", text.value)]),
            WrittenValue::Model(_) | WrittenValue::Opaque => None,
        }
    }

    fn ids(ids: &[&str]) -> Option<Vec<String>> {
        Some(ids.iter().map(|i| (*i).to_owned()).collect())
    }

    #[test]
    fn reads_a_whole_ref() {
        assert_eq!(read(" ref('a.b') "), ids(&["a.b"]));
        assert_eq!(read("ref('a', False)"), ids(&["a"]));
        assert_eq!(read("ref('a', raise_if_not_found=False)"), ids(&["a"]));
        assert_eq!(read("ref ('a.b')"), ids(&["a.b"]));
        assert_eq!(read("ref\t('a')"), ids(&["a"]));
        assert_eq!(read("[(4, ref ('a'))]"), ids(&["a"]));
    }

    #[test]
    fn tells_a_list_literal() {
        for eval in ["[]", " [(4, ref('a'))] ", "[Command.link(ref('a'))]"] {
            assert!(is_list(eval), "{eval}");
        }
        for eval in ["ref('a')", "(4, 7)", "[(4, ", ""] {
            assert!(!is_list(eval), "{eval}");
        }
    }

    #[test]
    fn reads_the_ids_of_x2many_commands() {
        assert_eq!(
            read("[(1, ref('a'), {}), (2, ref('b')), (3, ref('c')), (4, ref('d'))]"),
            ids(&["a", "b", "c", "d"])
        );
        assert_eq!(read("[(6, 0, [ref('a'), ref('b')])]"), ids(&["a", "b"]));
        assert_eq!(read("[(6, 0, (ref('a'),))]"), ids(&["a"]));
        assert_eq!(
            read("[Command.link(ref('a')), Command.unlink(ref('b'))]"),
            ids(&["a", "b"])
        );
        assert_eq!(
            read("[Command.update(ref('a'), {}), Command.delete(ref('b'))]"),
            ids(&["a", "b"])
        );
        assert_eq!(read("[Command.set([ref('a')])]"), ids(&["a"]));
    }

    #[test]
    fn commands_that_name_no_record_pass() {
        assert_eq!(read("[(5, 0, 0), (4, ref('a'))]"), ids(&["a"]));
        assert_eq!(read("[(0, 0, {'x': ref('a')}), (4, ref('b'))]"), ids(&["b"]));
        assert_eq!(read("[Command.clear(), Command.link(ref('a'))]"), ids(&["a"]));
        assert_eq!(read("[Command.create({'x': ref('a')})]"), ids(&[]));
    }

    #[test]
    fn reads_a_whole_string() {
        assert_eq!(read("'draft'"), ids(&["text:draft"]));
        assert_eq!(read("\"ref(x)\""), ids(&["text:ref(x)"]));
        assert_eq!(read("'a' 'b'"), ids(&["text:ab"]));
        assert_eq!(read("' a '"), ids(&["text: a "]));
    }

    #[test]
    fn reads_commands_that_keep_the_other_rows() {
        for eval in [
            "[(0, 0, {'a': 1})]",
            " [(1, 7, {}), (2, 7), (3, 7), (4, ref('a'))] ",
            "[Command.create({}), Command.update(7, {})]",
            "[Command.delete(7), Command.unlink(7), Command.link(ref('a'))]",
        ] {
            assert!(incremental(eval), "{eval}");
        }
    }

    #[test]
    fn a_dict_or_a_list_of_named_dicts_gives_its_properties() {
        let names = |value: &str| properties(value).map(|names| names.join(" "));
        for value in [
            "{'a': 1, 'b': ref('x')}",
            " dict(a=1, b=2)",
            "[{'name': 'a', 'value': 1}, {'name': 'b'}]",
            r#"'{"a": true, "b": null}'"#,
        ] {
            assert_eq!(names(value).as_deref(), Some("a b"), "{value}");
        }
        for value in ["", " ", "False", "None", "{}", "[]", "''"] {
            assert_eq!(names(value).as_deref(), Some(""), "{value}");
        }
        for value in [
            "values",
            "{**values, 'a': 1}",
            "{key: 1}",
            "[{'type': 'char'}]",
            "[{'name': key}]",
            "[(4, 1)]",
            "{'a':",
        ] {
            assert_eq!(names(value), None, "{value}");
        }
    }

    #[test]
    fn only_a_text_that_may_be_json_gives_properties() {
        assert_eq!(json_properties("\n  {\"a\": false}"), Some(vec!["a".to_owned()]));
        assert_eq!(json_properties(" "), Some(vec![]));
        assert_eq!(json_properties("dict(a=1)"), None);
        assert_eq!(json_properties("False"), None);
        assert_eq!(json_properties("{'a': 1}"), None, "Python, as a context is");
        assert_eq!(json_properties(r#"[{"name": "a"}]"#), Some(vec!["a".to_owned()]));
        assert_eq!(json_properties(r#"[["a"]]"#), None);
        let value = r#"{"a": [{"b": "-- \"[("}], "c": -1.5e-3, "d": null}"#;
        assert_eq!(
            json_properties(value).map(|names| names.join(" ")).as_deref(),
            Some("a c d")
        );
    }

    #[test]
    fn a_text_of_any_depth_is_read_or_left_without_recursion() {
        let read = |opening: &str, step: &str, times: usize, closing: &str| {
            json_properties(&format!("{opening}{}{closing}", step.repeat(times)))
        };
        assert_eq!(read("{\"a\n", "[", 1236, "\n\"}"), None, "a raw newline in a string");
        assert_eq!(read(r#"{"a":"""e"e""""#, "[", 200_000, r#""}"#), None, "triple quotes");
        assert_eq!(read(r#"{"a":"#, "e-", 32_491, "1}"), None, "signs after a bare e");
        for opening in ["", r#"{"a":"#, r#"[{"name": "a", "b": "#] {
            for step in ["[", r#"{"a":"#, "-", "not "] {
                assert_eq!(read(opening, step, 200_000, ""), None, "{opening}{step}");
            }
        }
        let deep = format!("{}{}", "[".repeat(200_000), "]".repeat(200_000));
        let a = Some(vec!["a".to_owned()]);
        assert_eq!(json_properties(&format!(r#"{{"a": {deep}}}"#)), a);
        assert_eq!(json_properties(&format!(r#"[{{"b": {deep}, "name": "a"}}]"#)), a);
    }

    #[test]
    fn commands_that_replace_the_rows_are_not_incremental() {
        for eval in [
            "",
            "[]",
            "False",
            "ref('a')",
            "((4, 7),)",
            "[(5, 0, 0)]",
            "[(6, 0, [7])]",
            "[(5, 0, 0), (4, 7)]",
            "[(4, 7), (6, 0, [])]",
            "[(7, 0)]",
            "[(x, 0)]",
            "[7]",
            "[Command.set([7])]",
            "[Command.clear(), Command.link(7)]",
            "[Other.link(7)]",
            "[(4, ",
        ] {
            assert!(!incremental(eval), "{eval}");
        }
    }

    #[test]
    fn reads_the_strings_of_a_tuple_or_a_list() {
        let some = |s: &str| Some(s.to_owned());
        assert_eq!(strings("('a', 'b', 1)"), [some("a"), some("b"), None]);
        assert_eq!(strings("['a', ref('b')]"), [some("a"), None]);
        assert!(strings("'a'").is_empty());
        assert!(strings("('a'").is_empty());
    }

    #[test]
    fn leaves_what_only_a_run_tells() {
        for eval in [
            "",
            "''",
            "False",
            "1",
            "'a' + 'b'",
            "'a' if x else 'b'",
            "ref('a') or False",
            "ref('a.' + name)",
            "ref(name)",
            "obj().env.ref('a').id",
            "[ref('a')]",
            "[(4, ref('a')), (4, 7)]",
            "[(4, 7)]",
            "[(6, 0, [ref('a'), 7])]",
            "[(7, ref('a'))]",
            "[Command.link(7)]",
            "[Command.other(ref('a'))]",
            "[Other.link(ref('a'))]",
            "(4, ref('a'))",
            "ref(",
        ] {
            assert_eq!(read(eval), None, "{eval}");
        }
    }

    #[test]
    fn reads_the_rows_commands_write() {
        let shown = |(name, value): (String, WrittenValue)| match value {
            WrittenValue::Text(text) => format!("{name}={}", text.value),
            WrittenValue::Ids(ids) => format!("{name}@{}", ids[0].value),
            WrittenValue::Model(_) | WrittenValue::Opaque => format!("{name}?"),
        };
        let rows = |eval: &str| {
            let value = eval.to_owned();
            let rows = written_rows(&Spanned {
                value,
                pos: Pos { line: 1, col: 1 },
            });
            let row = |row: Vec<_>| row.into_iter().map(shown).collect::<Vec<_>>().join(" ");
            rows.into_iter().map(row).collect::<Vec<_>>().join("; ")
        };
        for (eval, expected) in [
            ("[(0, 0, {'name': 'x_a', 'ttype': 'char'})]", "name=x_a ttype=char"),
            ("[(0, 0, dict(name='x_a', size=3))]", "name=x_a size?"),
            (
                "[Command.create({'name': 'x_a', 'model_id': ref('m')})]",
                "model_id@m name=x_a",
            ),
            (
                " [(1, ref('f'), {'name': 'x_a'}), Command.update(7, {'help': 'h'})]",
                "name=x_a; help=h",
            ),
            ("[(0, 0, {'name': 'a', 'name': 'x_a'})]", "name=x_a"),
            ("[(0, 0, {'name': 'x_' + a})]", "name?"),
            (
                "[(4, ref('f')), (5, 0, 0), (6, 0, [ref('f')]), (0, 0, {'name': 'x_a'})]",
                "name=x_a",
            ),
            ("[(0, 0, {'name': 'x_a', **extra})]", "name?"),
            (
                "[(0, 0, {'name': 'x_a'}), (0, 0, values), *rows]",
                "name=x_a; name?; name?",
            ),
            ("[(0, 0, {'name': name}) for name in names]", "name?"),
            ("[(0, 0, {'name': 'x_a'})] + rows", "name?"),
            ("[(0, 0, {", "name?"),
            ("False", ""),
            ("[]", ""),
        ] {
            assert_eq!(rows(eval), expected, "{eval}");
        }
    }

    #[test]
    fn counts_a_view_row_only_with_a_view() {
        let mode = |m: &str| Some(m.to_owned());
        for eval in [
            "ref(",
            "ref('a')",
            "((5, 0, 0),)",
            "[7]",
            "[(4, ref('a'))]",
            "[(6, 0, [ref('a')])]",
            "[(6, 0)]",
            "[(0, 0)]",
            "[(0, 0, vals)]",
            "[(0, 0, dict(vals))]",
            "[(0, 0, other(view_id=1))]",
            "[(0, 0, {**extra})]",
            "[(0, 0, {'view_mode': 'gantt', **extra})]",
            "[(0, 0, {key: 1})]",
            "[(0, 0, dict(view_mode='gantt', **extra))]",
            "[(0, 0, {'view_id': ref('a')})]",
            "[(0, 0, {'view_id': ref('a'), 'view_mode': mode})]",
            "[Command.link(ref('a'))]",
            "[Command.set([ref('a')])]",
            "[Command.set()]",
            "[Command.create()]",
            "[Command.create(vals)]",
            "[Other.create({})]",
        ] {
            assert_eq!(view_rows(eval), [None], "{eval}");
        }
        for eval in [
            "",
            "False",
            " None ",
            "[]",
            "[(5, 0, 0)]",
            "[(5,)]",
            "[(6, 0, [])]",
            "[(6, 0, False)]",
            "[Command.clear()]",
            "[Command.set([])]",
            "[(0, 0, {})]",
            "[(0, 0, {'view_mode': 'gantt'})]",
            "[(0, 0, {'view_mode': 'gantt', 'view_id': False})]",
            "[(0, 0, {'view_id': ref('a'), 'view_id': False})]",
            "[(0, 0, dict(view_mode='gantt', view_id=None))]",
            "[Command.create({'view_mode': 'gantt'})]",
            "[Command.create(dict(view_mode='map'))]",
        ] {
            assert!(view_rows(eval).is_empty(), "{eval}");
        }
        for eval in [
            "[(0, 0, {'view_mode': 'gantt', 'view_id': ref('a')})]",
            "[(0, 0, {'view_id': ref('a'), 'view_mode': 'gantt'})]",
            "[(5, 0, 0), (0, 0, dict(view_id=7, view_mode='gantt'))]",
            "[Command.clear(), Command.create({'view_mode': 'gantt', 'view_id': x})]",
            "[(0, 0, {'view_mode': 'map'}), (0, 0, {'view_mode': 'gantt', 'view_id': 7})]",
            "[Command.create(dict(view_mode='gantt', view_id=7))]",
        ] {
            assert_eq!(view_rows(eval), [mode("gantt")], "{eval}");
        }
        assert_eq!(
            view_rows("[(0, 0, {'view_mode': 'gantt', 'view_id': 1}), (4, ref('a'))]"),
            [mode("gantt"), None]
        );
    }

    #[test]
    fn reads_the_rows_without_a_view() {
        let kinds = |k: &[&str]| k.iter().map(|k| (*k).to_owned()).collect::<Vec<_>>();
        for (eval, expected) in [
            ("[(0, 0, {'view_mode': 'gantt'})]", kinds(&["gantt"])),
            (
                " [(0, 0, {'view_mode': 'gantt', 'view_id': False})] ",
                kinds(&["gantt"]),
            ),
            ("[Command.create(dict(view_mode='map', view_id=None))]", kinds(&["map"])),
            (
                "[(0, 0, {'view_mode': 'list'}), (5, 0, 0), (0, 0, {'view_mode': 'gantt'})]",
                kinds(&["gantt"]),
            ),
            (
                "[Command.set([]), (4, ref('a')), (0, 0, {'view_mode': 'gantt'})]",
                kinds(&["gantt"]),
            ),
            (
                "[(0, 0, {'view_mode': 'gantt'}), (0, 0, {'view_mode': 'map'})]",
                kinds(&["gantt", "map"]),
            ),
            ("[(0, 0, {'view_mode': 'gantt', 'view_id': ref('v')})]", kinds(&[])),
            ("[(0, 0, {'view_mode': 'gantt', 'view_id': view})]", kinds(&[])),
            ("[(0, 0, {'view_mode': mode})]", kinds(&[])),
            ("[(0, 0, {'view_mode': 'gantt', **extra})]", kinds(&[])),
            ("[(0, 0, {'view_mode': 'gantt'}), Command.clear()]", kinds(&[])),
            ("[(0, 0, {'view_mode': 'gantt'}), (6, 0, [])]", kinds(&[])),
            ("[(0, 0, {'view_mode': 'gantt'}), rows]", kinds(&[])),
            ("((0, 0, {'view_mode': 'gantt'}),)", kinds(&[])),
            ("False", kinds(&[])),
            ("", kinds(&[])),
            ("[(0, 0, {", kinds(&[])),
        ] {
            assert_eq!(bare_rows(eval), expected, "{eval}");
        }
    }

    #[test]
    fn tells_how_a_write_drops_the_rows() {
        let cases = [
            (RowsClear::Falsy, &["False", " None ", "''", "0", "()"][..]),
            (
                RowsClear::Listed,
                &[
                    "[(5, 0, 0)]",
                    "[(5,)]",
                    "[(6, 0, [])]",
                    "[(6, 0, [ref('a')])]",
                    "[Command.clear()]",
                    "[Command.set([])]",
                    "[(1, 7, {}), (2, 7), (3, 7), (5, 0, 0)]",
                    "[(5, 0, 0), (0, 0, {'view_mode': 'gantt'})]",
                ],
            ),
            (
                RowsClear::Maybe,
                &[
                    "(6, 0, [])",
                    "ref('a')",
                    "rows",
                    "[(0, 0, {'view_mode': 'gantt'}), (5, 0, 0)]",
                    "[(4, ref('a')), Command.clear()]",
                    "[Command.create({}), (6, 0, [ref('a')])]",
                    "[rows, (5, 0, 0)]",
                    "[(x, 0, 0)]",
                    "[Other.clear()]",
                    "[(5, 0",
                ],
            ),
            (
                RowsClear::Kept,
                &[
                    "",
                    " ",
                    "[]",
                    "[(0, 0, {'view_mode': 'gantt'}), (4, ref('a'))]",
                    "[(1, 7, {}), (7, 0)]",
                ],
            ),
        ];
        for (expected, evals) in cases {
            for eval in evals {
                assert_eq!(clears_rows(eval), expected, "{eval}");
            }
        }
    }

    #[test]
    fn reads_the_rows_commands_take() {
        let taken = |ids: &[&str]| ids.iter().map(|i| (*i).to_owned()).collect::<Vec<_>>();
        for (eval, ids) in [
            ("[(4, ref('a'))]", taken(&["a"])),
            ("[(6, 0, [ref('a'), ref('b')])]", taken(&["a", "b"])),
            ("[(3, ref('a')), (2, ref('b'))]", taken(&["a", "b"])),
            ("[Command.link(ref('a')), Command.set([ref('b')])]", taken(&["a", "b"])),
            (
                "[Command.unlink(ref('a')), Command.delete(ref('b'))]",
                taken(&["a", "b"]),
            ),
            ("[(4, x), (4, ref('a'))]", taken(&["a"])),
        ] {
            assert_eq!(taken_rows(eval), ids, "{eval}");
        }
        for eval in [
            "[(0, 0, {'view_id': ref('a')})]",
            "[(1, ref('a'), {})]",
            "[Command.update(ref('a'), {})]",
            "[(5, 0, 0)]",
            "[(4, 7)]",
            "[Other.link(ref('a'))]",
            "(4, ref('a'))",
            "False",
            "",
            "[(4, ",
        ] {
            assert!(taken_rows(eval).is_empty(), "{eval}");
        }
    }

    #[test]
    fn reads_the_rows_commands_update() {
        for eval in [
            "[(1, ref('a'), {'view_id': ref('v')})]",
            "[Command.update(ref('a'), {})]",
            "[(4, ref('b')), (1, ref('a'), {}), (1, x, {})]",
        ] {
            assert_eq!(updated_rows(eval), ["a"], "{eval}");
        }
        for eval in [
            "[(4, ref('a'))]",
            "[(6, 0, [ref('a')])]",
            "[(1, 7, {})]",
            "(1, ref('a'), {})",
            "False",
            "",
        ] {
            assert!(updated_rows(eval).is_empty(), "{eval}");
        }
    }

    #[test]
    fn a_false_literal_is_told_from_what_only_a_run_tells() {
        for eval in ["False", " None ", "0", "''", "[]"] {
            assert!(is_false(eval), "{eval}");
        }
        for eval in ["True", "1", "'a'", "ref('a')", "x", "bool(0)", "ref("] {
            assert!(!is_false(eval), "{eval}");
        }
    }

    #[test]
    fn reads_the_text_of_a_string_literal_only() {
        assert_eq!(literal_string(" '' "), Some(String::new()));
        assert_eq!(literal_string("\"Off\""), Some("Off".to_owned()));
        assert_eq!(literal_string("'a' 'b'"), Some("ab".to_owned()));
        for eval in ["False", "0", "f'a'", "b'a'", "x", "'a", ""] {
            assert_eq!(literal_string(eval), None, "{eval}");
        }
    }

    #[test]
    fn reads_what_commands_link() {
        let expect = |ids: &[&str], keeps| {
            Some(Linked {
                ids: ids.iter().map(|i| (*i).to_owned()).collect(),
                keeps,
            })
        };
        assert_eq!(
            linked("[(4, ref('a')), Command.link(ref('b'))]"),
            expect(&["a", "b"], true)
        );
        assert_eq!(linked("[(4, ref('a')), (6, 0, [ref('b')])]"), expect(&["b"], false));
        assert_eq!(
            linked("[Command.set([ref('a'), ref('b')])]"),
            expect(&["a", "b"], false)
        );
        assert_eq!(linked("[(5, 0, 0), (4, ref('a'))]"), expect(&["a"], false));
        assert_eq!(linked("[Command.clear()]"), expect(&[], false));
        assert_eq!(linked("[(0, 0, {'name': 'g'}), (1, ref('a'), {})]"), expect(&[], true));
        assert_eq!(linked("False"), expect(&[], false));
        assert_eq!(linked("[]"), expect(&[], true));
        assert_eq!(linked("None"), expect(&[], false));
        for eval in [
            "[(3, ref('a'))]",
            "[(2, ref('a'))]",
            "[Command.unlink(ref('a'))]",
            "[Command.delete(ref('a'))]",
            "[(4, group_id)]",
            "[(6, 0, ids)]",
            "groups",
            "[ref('a')]",
            "[(4,",
        ] {
            assert_eq!(linked(eval), None, "{eval}");
        }
    }
}
