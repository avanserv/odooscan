use std::collections::BTreeSet;

use ruff_python_ast::comparable::ComparableArguments;
use ruff_python_ast::helpers::any_over_expr;
use ruff_python_ast::statement_visitor::{self, StatementVisitor};
use ruff_python_ast::token::{Token, TokenKind, Tokens};
use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{self as ast, BoolOp, CmpOp, Expr, Operator, Stmt, UnaryOp};
use ruff_python_parser::{Mode, parse_expression_range, parse_module, parse_unchecked};
use ruff_source_file::LineIndex;
use ruff_text_size::{Ranged, TextRange, TextSize};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;

use crate::api_table::{self, Kind};
use crate::facts::{
    BaseSource, ClassBase, ClassFact, Definition, DefinitionSource, DomainFact, FieldClass, FieldFact, FlowSummary,
    GuardedRef, MethodDef, ModelKind, OptionValue, Param, Pos, Proven, PyFacts, RawDiag, Receiver, Rows, RowsTable,
    Signature, Spanned, SqlColumn, SqlView, Subject, UNREAD_TYPE, Way, XmlRef, mangled, private_name,
};
use crate::fix::{self, Edit, Fix};
use crate::index::normal_parts;
use crate::method_body::is_name;
use crate::placeholders::{self, Specs};
use crate::route_body::{self, RouteBody};
use crate::routing::{self, Routing, Scope};
use crate::series::Series;
use crate::sql::{
    self, Created, CursorUse, Expected, QueryVars, Write, is_self, odoo_cursor, query_head, query_source, query_text,
    self_cursor, source_offset,
};
use crate::superuser::{self, Escalation};
use crate::taint::{self, Params, TaintTable};
use crate::{async_names, domain, imports, messages, method_body, module_state, orm_queries, python2, record_eval};

const FIELD_TYPES: &[&str] = &[
    "Boolean",
    "Integer",
    "Float",
    "Monetary",
    "Char",
    "Text",
    "Html",
    "Date",
    "Datetime",
    "Binary",
    "Image",
    "Selection",
    "Reference",
    "Many2one",
    "Many2oneReference",
    "One2many",
    "Many2many",
    "Json",
    "Properties",
    "PropertiesDefinition",
    "Id",
    "Serialized",
];

/// The ORM's field classes that derive from another of `FIELD_TYPES`, each with that base, as in
/// 18.0 `odoo/fields.py:2723`, `:3070` and `:3441`. Each series that has the subclass, 9.0 to 20.0,
/// derives it from the same base, so none needs a series bound.
pub(crate) const ORM_BASES: &[(&str, &str)] = &[
    ("Image", "Binary"),
    ("Reference", "Selection"),
    ("Many2oneReference", "Integer"),
];

/// The packages whose `fields` module holds the ORM's field classes, by series.
const ORM_PACKAGES: &[&str] = &["odoo", "openerp"];

/// The field classes a module's scope defines, by class name.
pub type FieldClasses = FxHashMap<String, FieldKind>;

/// What a call of a field class tells: its field type, whether its chain below the ORM's base
/// binds `__init__`, and the classes it derives from. Odoo builds a field from the keywords
/// `__init__` hands to `Field.__init__`, so an own one may give any attribute from any argument.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct FieldKind {
    pub ftype: String,
    pub own_init: bool,
    /// The ORM type a base proves and every known base with its own ancestors, by name.
    pub ancestors: BTreeSet<String>,
}

/// Recordset methods whose first argument, or `domain`, is a domain on the recordset's model.
const DOMAIN_METHODS: &[&str] = &[
    "search",
    "search_count",
    "search_read",
    "search_fetch",
    "filtered_domain",
    "_search",
    "read_group",
    "_read_group",
];

/// Recordset methods that return the same model.
pub(crate) const SAME_MODEL: &[&str] = &["sudo", "with_context", "with_company", "with_user", "with_env"];

/// ORM methods whose overrides must chain to the parent implementation.
const SUPER_REQUIRED: &[&str] = &["create", "write", "unlink", "copy", "default_get"];

/// The module states whose code the registry loads, outside an update that also loads
/// `to install`, so a module in one of them is there.
const LOADED_STATES: [&str; 3] = ["installed", "to upgrade", "to remove"];

pub struct Locator<'a> {
    src: &'a str,
    index: LineIndex,
}

impl<'a> Locator<'a> {
    pub fn new(src: &'a str) -> Self {
        Self {
            src,
            index: LineIndex::from_source_text(src),
        }
    }

    pub fn pos(&self, offset: TextSize) -> Pos {
        let lc = self.index.line_column(offset, self.src);
        Pos {
            line: lc.line.get() as u32,
            col: lc.column.get() as u32,
        }
    }

    pub fn at(&self, node: &impl Ranged) -> Pos {
        self.pos(node.start())
    }

    pub(crate) fn text(&self, node: &impl Ranged) -> &'a str {
        &self.src[node.range()]
    }

    /// The fix that writes `replacement` over the text of `range`.
    fn replace(&self, range: TextRange, replacement: &str) -> Fix {
        Fix::single(Edit {
            start: range.start().to_usize(),
            end: range.end().to_usize(),
            expected: self.src[range].to_owned(),
            replacement: replacement.to_owned(),
        })
    }

    /// The fix that removes `node` with its line, when it is alone there.
    fn remove_line(&self, node: &impl Ranged) -> Option<Fix> {
        fix::remove_line(self.src, node.start().to_usize(), node.end().to_usize()).map(Fix::single)
    }

    /// The fix that removes `node` alone on its line but for a trailing comment, as
    /// `fix::remove_before_comment` does.
    fn remove_before_comment(&self, node: &impl Ranged) -> Option<Fix> {
        fix::remove_before_comment(self.src, node.start().to_usize(), node.end().to_usize()).map(Fix::single)
    }
}

pub fn str_lit(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::StringLiteral(s) => Some(s.value.to_str()),
        _ => None,
    }
}

/// The quote of a string literal written as its value between one pair of quotes, so that an edit
/// of the text is one of the value: no prefix, escape, triple quote or second part.
fn plain_quote(loc: &Locator, expr: &Expr) -> Option<char> {
    let value = str_lit(expr)?;
    let text = loc.text(expr);
    let quote = text.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
    let plain = text.len() == value.len() + 2 && text.ends_with(quote) && &text[1..text.len() - 1] == value;
    plain.then_some(quote)
}

fn names_data_file(text: &str) -> bool {
    text.ends_with(".xml") || text.ends_with(".csv")
}

/// The `<module>/<path>` of the file that `parts` name once joined, as `file_path()` finds it on
/// the addons path: normalized, and without the leading `addons/` it drops (18.0
/// `odoo/tools/misc.py:213-216`). None for a bare file name, or for an absolute part, which names
/// no module: it is also what follows a name in `path + "/data/a.xml"`.
fn addons_file(parts: &[&str]) -> Option<String> {
    if parts.iter().any(|p| p.starts_with(['/', '\\'])) {
        return None;
    }
    let path = parts.join("/").replace('\\', "/");
    let parts = normal_parts(&path);
    let parts = parts.strip_prefix(&["addons"]).unwrap_or(&parts);
    (parts.len() > 1).then(|| parts.join("/"))
}

/// The last name in a dotted expression: `cr` for `self.env.cr`.
pub(crate) fn tail_name(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Name(n) => Some(n.id.as_str()),
        Expr::Attribute(a) => Some(a.attr.as_str()),
        _ => None,
    }
}

/// The quoted names that `odoo.startTour()` and `odoo.isTourReady()` receive in the JS `code`, with
/// the offset of each in it. A name with an escape or a substitution, or a literal the argument
/// adds to, is only known at run time.
fn tour_calls(code: &str) -> Vec<(String, usize)> {
    let mut names = vec![];
    for opener in ["odoo.startTour(", "odoo.isTourReady("] {
        for (start, _) in code.match_indices(opener) {
            let after = &code[start + opener.len()..];
            let rest = after.trim_start();
            let Some(quote) = rest.chars().next().filter(|c| matches!(c, '\'' | '"' | '`')) else {
                continue;
            };
            let Some((name, tail)) = rest[1..].split_once(quote) else {
                continue;
            };
            let whole = tail.trim_start().starts_with([',', ')']);
            if whole && !name.is_empty() && !name.contains(['\\', '\n']) && !name.contains("${") {
                let at = start + opener.len() + (after.len() - rest.len()) + 1;
                names.push((name.to_owned(), at));
            }
        }
    }
    names.sort_by_key(|&(_, at)| at);
    names
}

/// The name a `match` pattern node itself captures, not those of the patterns it holds.
pub(crate) fn capture(pattern: &ast::Pattern) -> Option<&ast::Identifier> {
    match pattern {
        ast::Pattern::MatchAs(p) => p.name.as_ref(),
        ast::Pattern::MatchStar(p) => p.name.as_ref(),
        ast::Pattern::MatchMapping(p) => p.rest.as_ref(),
        _ => None,
    }
}

pub(crate) fn keyword<'a>(call: &'a ast::ExprCall, name: &str) -> Option<&'a Expr> {
    keyword_arg(call, name).map(|k| &k.value)
}

pub(crate) fn keyword_arg<'a>(call: &'a ast::ExprCall, name: &str) -> Option<&'a ast::Keyword> {
    call.arguments
        .keywords
        .iter()
        .find(|k| k.arg.as_ref().is_some_and(|a| a.as_str() == name))
}

/// The range of the name of keyword `k` of `call`, which a rename to `to` replaces, unless the call
/// already passes `to` or may through `**`, which would pass it twice.
fn renamed_keyword(call: &ast::ExprCall, k: &ast::Keyword, to: &str) -> Option<TextRange> {
    let unpacked = call.arguments.keywords.iter().any(|k| k.arg.is_none());
    (!unpacked && keyword_arg(call, to).is_none())
        .then(|| k.arg.as_ref().map(Ranged::range))
        .flatten()
}

/// The method that `flush()` or `invalidate_cache()` becomes: `whole`, on the environment, given no
/// argument, and `model` given only field names. A `None` for them meant the whole environment too,
/// so only a list or tuple literal shows the call acts on the model.
fn cache_method(call: &ast::ExprCall, whole: &'static str, model: &'static str) -> Option<&'static str> {
    let fields = match (&*call.arguments.args, &*call.arguments.keywords) {
        ([], []) => return Some(whole),
        ([fields], []) => fields,
        ([], [k]) if k.arg.as_ref().is_some_and(|n| n.as_str() == "fnames") => &k.value,
        _ => return None,
    };
    matches!(fields, Expr::List(_) | Expr::Tuple(_)).then_some(model)
}

/// The method that a call matching the row becomes with the same arguments, when its arguments say
/// which.
fn renamed_method(row: &api_table::Row, call: &ast::ExprCall, series: Option<Series>) -> Option<&'static str> {
    match row.kind {
        Kind::RecordsetMethod("flush") => cache_method(call, "env.flush_all", "flush_model"),
        Kind::RecordsetMethod("invalidate_cache") => cache_method(call, "env.invalidate_all", "invalidate_model"),
        Kind::RecordsetMethod("refresh") if call.arguments.is_empty() => Some(refresh_method(row, series)),
        Kind::Method("user_has_groups") => one_positional(call).then_some("env.user.has_groups"),
        Kind::Method("check_access_rule") => Some("check_access"),
        _ => None,
    }
}

/// What `refresh()` becomes: `invalidate_cache()`, which it ran, before the series from which the
/// row advises `env.invalidate_all()`.
fn refresh_method(row: &api_table::Row, series: Option<Series>) -> &'static str {
    match (row.instead_before, series) {
        (Some((bound, _)), Some(series)) if series < bound => "invalidate_cache",
        _ => "env.invalidate_all",
    }
}

/// Whether `call` passes one positional argument that it does not unpack, and nothing else.
fn one_positional(call: &ast::ExprCall) -> bool {
    matches!(&*call.arguments.args, [arg] if !arg.is_starred_expr()) && call.arguments.keywords.is_empty()
}

/// `argument_removal` of keyword `k`, unless `k` itself may hold a comment.
fn keyword_removal(src: &str, call: &ast::ExprCall, k: &ast::Keyword) -> Option<Edit> {
    (!keyword_comment(src, k))
        .then(|| argument_removal(src, call, k.range()))
        .flatten()
}

/// The edit that removes the argument of `call` at `arg` with the comma after it, up to the next
/// argument, or else the comma before it, from the argument before, or else up to the `)`. None
/// when the gap before or after it holds anything but blanks, commas and `\`, as a comment that may
/// be about it, or the parentheses around a positional one.
fn argument_removal(src: &str, call: &ast::ExprCall, arg: TextRange) -> Option<Edit> {
    let args: Vec<TextRange> = call.arguments.iter_source_order().map(|a| a.range()).collect();
    let at = args.iter().position(|r| *r == arg)?;
    let open = call.arguments.start() + TextSize::new(1);
    let close = call.arguments.end() - TextSize::new(1);
    let before = at.checked_sub(1).map_or(open, |p| args[p].end());
    let after = args.get(at + 1).map_or(close, |n| n.start());
    let clean = blank_but(src, TextRange::new(before, arg.start()), b",")
        && blank_but(src, TextRange::new(arg.end(), after), b",");
    let range = match args.get(at + 1) {
        Some(_) => TextRange::new(arg.start(), after),
        None if at > 0 => TextRange::new(before, arg.end()),
        None => TextRange::new(arg.start(), close),
    };
    clean.then(|| Edit {
        start: range.start().to_usize(),
        end: range.end().to_usize(),
        expected: src[range].to_owned(),
        replacement: String::new(),
    })
}

/// Whether `range` of `src` holds only blanks, line ends, `\` and the bytes of `allowed`.
fn blank_but(src: &str, range: TextRange, allowed: &[u8]) -> bool {
    src[range]
        .bytes()
        .all(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'\\') || allowed.contains(&b))
}

/// Whether keyword `k` may hold a comment: in the parentheses around its value, or between the
/// lines of a string literal that its value joins.
fn keyword_comment(src: &str, k: &ast::Keyword) -> bool {
    let value = k.value.range();
    let joined = match &k.value {
        Expr::StringLiteral(s) => s.value.is_implicit_concatenated(),
        Expr::BytesLiteral(b) => b.value.is_implicit_concatenated(),
        _ => false,
    };
    let opened = k
        .arg
        .as_ref()
        .is_none_or(|name| !blank_but(src, TextRange::new(name.end(), value.start()), b"=("));
    opened
        || !blank_but(src, TextRange::new(value.end(), k.end()), b")")
        || (joined && src[value].contains(['\n', '\r']))
}

/// What a literal is taken as by `bool()`, None for any other expression.
fn literal_truth(expr: &Expr) -> Option<bool> {
    match expr {
        Expr::BooleanLiteral(b) => Some(b.value),
        Expr::NoneLiteral(_) => Some(false),
        Expr::StringLiteral(s) => Some(!s.value.is_empty()),
        Expr::BytesLiteral(b) => Some(!b.value.is_empty()),
        Expr::NumberLiteral(n) => Some(number_value(&n.value) != OptionValue::Falsy),
        _ => None,
    }
}

/// What the `track_visibility` fix may assume of the field and the file it is in.
#[derive(Clone, Copy)]
struct TrackScope {
    /// Whether code of the file may bind `bool`, which `tracking=bool(...)` would call.
    binds_bool: bool,
    /// Whether the field may have another definition, whose arguments Odoo merges with those of
    /// the call (18.0 `odoo/fields.py:409-424`): unless the class is an Odoo model class that binds
    /// `_name`, binds neither `_inherit` nor `_register`, has only ORM bases and is no base of a
    /// class of the file, as Odoo reads the fields of a plain base or of an unregistered model
    /// through the MRO (`odoo/models.py:3639,3653-3657`). The scan cannot tell a new field from a
    /// redefined one, as the module defining the first may not be scanned.
    redefines: bool,
}

/// The fix of `track_visibility=`. 18.0 tracks a field whose `tracking` or `track_visibility` is
/// truthy (`addons/mail/models/mail_thread.py:591`), at the sequence `tracking` gives, else
/// `track_sequence`, else 100, which `True` gives too (`addons/mail/models/models.py:190-202`). So
/// a falsy literal goes, a truthy one becomes `tracking=True` and any other value
/// `tracking=bool(...)`. Writing `tracking=` is refused beside `tracking=` or `track_sequence=`,
/// on a field that may be a redefinition, which keeps an inherited value of either option, and on
/// a related field, which copies the `tracking` of its target only while it has none
/// (`odoo/fields.py:642-644`). Beside a `tracking=` of `True` or a non-zero integer, which tracks
/// the field whatever `track_visibility` it inherits, a literal or a name goes, a falsy one only
/// where the field has no other definition. Unpacking with `**` may pass either option.
fn tracked(loc: &Locator, call: &ast::ExprCall, k: &ast::Keyword, scope: TrackScope) -> Option<Fix> {
    if call.arguments.keywords.iter().any(|k| k.arg.is_none()) {
        return None;
    }
    let truth = literal_truth(&k.value);
    let tracking = keyword(call, "tracking");
    if tracking.is_none() && truth != Some(false) {
        return writes_tracking(call, scope)
            .then(|| tracking_truth(loc, k, truth, scope.binds_bool))
            .flatten();
    }
    // A falsy or unknown `tracking` beside a truthy `track_visibility` tracks at a sequence that no
    // truthy `tracking` gives.
    let pure = truth.is_some() || k.value.is_name_expr();
    let beside = truth != Some(false) && tracking.is_some_and(|t| tracks_at_a_sequence(t) && pure);
    // A falsy one needs a new model even beside a truthy `tracking=`: once a later definition passes
    // `tracking=False`, it decides over the value an earlier definition gives.
    let falsy = truth == Some(false) && !scope.redefines;
    (beside || falsy)
        .then(|| keyword_removal(loc.src, call, k).map(Fix::single))
        .flatten()
}

/// Whether the fix may write `tracking=` on a field whose call passes none.
fn writes_tracking(call: &ast::ExprCall, scope: TrackScope) -> bool {
    !scope.redefines
        && !["track_sequence", "related"]
            .iter()
            .any(|o| keyword_arg(call, o).is_some())
}

/// Whether `tracking=` is `True` or a non-zero integer literal.
fn tracks_at_a_sequence(tracking: &Expr) -> bool {
    match tracking {
        Expr::BooleanLiteral(b) => b.value,
        Expr::NumberLiteral(n) => matches!(&n.value, ast::Number::Int(i) if i.as_u64() != Some(0)),
        _ => false,
    }
}

/// The fix that makes `k` the `tracking=` its value is taken as: `True` for a truthy literal, else
/// the value passed through `bool()`. None when the scope binds `bool`, when the value is a bare
/// `yield`, which a call cannot take, or when a truthy literal, which the fix writes over, may hold
/// a comment.
fn tracking_truth(loc: &Locator, k: &ast::Keyword, truth: Option<bool>, binds_bool: bool) -> Option<Fix> {
    if truth == Some(true) {
        return (!keyword_comment(loc.src, k)).then(|| loc.replace(k.range(), "tracking=True"));
    }
    if binds_bool || matches!(k.value, Expr::Yield(_) | Expr::YieldFrom(_)) {
        return None;
    }
    let value = k.value.range();
    let insert = |at: TextSize, text: &str| loc.replace(TextRange::empty(at), text).edits;
    let rename = loc.replace(k.arg.as_ref()?.range(), "tracking").edits;
    Some(Fix::new(
        [rename, insert(value.start(), "bool("), insert(value.end(), ")")].concat(),
    ))
}

/// Whether code of `body` may bind `name`: in any scope when `deep`, else in the scope of `body`
/// alone, its blocks included. A star import counts, and, when `deep`, code that may write names
/// with `name` spelled, as `module_state::binds_unseen` reads it. A `global` of `name` binds it
/// only through a statement that the deep walk sees too.
fn binds_in(body: &[Stmt], name: &str, deep: bool) -> bool {
    let mut binder = Binder {
        name,
        deep,
        found: false,
    };
    binder.visit_body(body);
    binder.found || (deep && module_state::binds_unseen(body, name))
}

struct Binder<'n> {
    name: &'n str,
    deep: bool,
    found: bool,
}

impl<'a> Visitor<'a> for Binder<'_> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        let star = matches!(stmt, Stmt::ImportFrom(i) if i.names.iter().any(|a| a.name.as_str() == "*"));
        self.found |= star || module_state::binds(stmt, self.name);
        if self.deep || !matches!(stmt, Stmt::FunctionDef(_) | Stmt::ClassDef(_)) {
            visitor::walk_stmt(self, stmt);
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        if let Expr::Name(n) = expr {
            self.found |= !n.ctx.is_load() && n.id.as_str() == self.name;
        }
        if self.deep || !expr.is_lambda_expr() {
            visitor::walk_expr(self, expr);
        }
    }

    fn visit_parameter(&mut self, parameter: &'a ast::Parameter) {
        self.found |= parameter.name.as_str() == self.name;
        visitor::walk_parameter(self, parameter);
    }

    fn visit_type_param(&mut self, type_param: &'a ast::TypeParam) {
        self.found |= type_param.name().as_str() == self.name;
        visitor::walk_type_param(self, type_param);
    }
}

/// Whether the argument of `sudo()` is a user rather than the flag: an id, a record a call looks
/// up, or a name whose last word is a user, such as `user`, `self.env.uid`, `admin_user.id`,
/// `env.ref("base.user_admin").id` or `SUPERUSER_ID`. A flag such as `is_superuser`,
/// `use_superuser` or `self.user_can_edit` names something else.
fn names_user(arg: &Expr) -> bool {
    let (named, id) = match arg {
        Expr::NumberLiteral(n) => return matches!(n.value, ast::Number::Int(_)),
        Expr::Call(c) => return matches!(tail_name(&c.func), Some("ref" | "browse")),
        Expr::Attribute(a) if a.attr.as_str() == "id" => match &*a.value {
            Expr::Call(_) => return names_user(&a.value),
            value => (value, true),
        },
        _ => (arg, false),
    };
    tail_name(named).is_some_and(|name| {
        let name = name.to_ascii_lowercase();
        let mut words: Vec<&str> = name.split('_').filter(|w| !w.is_empty()).collect();
        let id = id || words.last() == Some(&"id");
        if words.last() == Some(&"id") {
            words.pop();
        }
        let flag = matches!(words.first(), Some(&("is" | "has" | "can")));
        // Flags name the superuser mode too, so only its id is a user.
        !flag
            && matches!(
                (words.last(), id),
                (Some(&("user" | "uid")), _) | (Some(&"superuser"), true)
            )
    })
}

/// `request.session.uid` or `request.session['uid']`.
fn is_session_uid(target: &Expr) -> bool {
    let (session, uid) = match target {
        Expr::Attribute(a) => (&*a.value, a.attr.as_str() == "uid"),
        Expr::Subscript(s) => (&*s.value, str_lit(&s.slice) == Some("uid")),
        _ => return false,
    };
    uid && matches!(session, Expr::Attribute(s) if s.attr.as_str() == "session" && route_body::is_request(&s.value))
}

/// Whether a user given to `update_env()` or assigned as the uid switches to another one: not `None`,
/// which keeps the user, nor `request.session.uid`, the user Odoo checked the session of before any
/// `_auth_method_*()` (18.0 `odoo/addons/base/models/ir_http.py:268-272`).
fn switches_user(user: &Expr) -> bool {
    !user.is_none_literal_expr() && !is_session_uid(user)
}

/// A method that compares a field with the value it is set to.
struct ChangeCheck<'a> {
    /// The values to set: the parameter named `vals` or `values`, else the second positional one,
    /// which an old-API `write(self, cr, uid, ids, vals)` names. Filled for an onchange too: Odoo
    /// passes one no values, but a helper named `_onchange_*` may take them.
    vals: Option<&'a str>,
    onchange: bool,
    /// The target of each enclosing `for` loop, and whether it loops over `self`.
    loops: Vec<(&'a str, bool)>,
}

/// `write()`, or an onchange by its decorator or its `_onchange_` name.
fn checks_change(func: &ast::StmtFunctionDef) -> Option<ChangeCheck<'_>> {
    let decorated = |d: &ast::Decorator| matches!(&d.expression, Expr::Call(c) if is_api(&c.func, "onchange"));
    let onchange = func.name.starts_with("_onchange_") || func.decorator_list.iter().any(decorated);
    if !onchange && func.name.as_str() != "write" {
        return None;
    }
    let params = &func.parameters;
    let mut positional = params
        .posonlyargs
        .iter()
        .chain(&params.args)
        .map(|p| p.parameter.name.as_str());
    let named = params
        .iter_non_variadic_params()
        .map(|p| p.parameter.name.as_str())
        .find(|n| matches!(*n, "vals" | "values"));
    Some(ChangeCheck {
        vals: named.or_else(|| positional.nth(1)),
        onchange,
        loops: vec![],
    })
}

impl ChangeCheck<'_> {
    /// Whether `expr` is `self`, or a loop target the innermost loop binding it takes from `self`.
    fn holds_form(&self, expr: &Expr) -> bool {
        is_self(expr)
            || expr.as_name_expr().is_some_and(|n| {
                let target = self.loops.iter().rev().find(|(t, _)| *t == n.id.as_str());
                target.is_some_and(|&(_, over_self)| over_self)
            })
    }
}

/// The word that makes `expr` a token, a secret or a signature: the last word of its name,
/// attribute, literal key, `.get()` key or called method, as `access_token`, `kw['token']`,
/// `kw.get('signature')` or `self._get_secret()`.
fn secret_word(expr: &Expr) -> Option<&'static str> {
    let name = match expr {
        Expr::Subscript(s) => str_lit(&s.slice),
        Expr::Call(c) => match &*c.func {
            Expr::Attribute(a) if a.attr.as_str() == "get" => c.arguments.args.first().and_then(str_lit),
            func => tail_name(func),
        },
        _ => tail_name(expr),
    };
    let word = name.and_then(last_word)?;
    ["token", "secret", "signature"]
        .into_iter()
        .find(|s| word.eq_ignore_ascii_case(s))
}

/// Whether `a` and `b` read one field of two records, call one function on two of them, or call
/// one method other than `get()` with the same arguments on two, as `a.signature == b.signature`,
/// `get_signature(a) == get_signature(b)` or `a._get_signature() == b._get_signature()`.
fn same_source(a: &Expr, b: &Expr) -> bool {
    match (a, b) {
        (Expr::Attribute(x), Expr::Attribute(y)) => x.attr.as_str() == y.attr.as_str(),
        (Expr::Call(x), Expr::Call(y)) => match (&*x.func, &*y.func) {
            (Expr::Name(f), Expr::Name(g)) => f.id.as_str() == g.id.as_str(),
            // A method gets its record as receiver, so other arguments differing, as in
            // `_get_signature(kw)`, may hand it what the caller sent.
            (Expr::Attribute(f), Expr::Attribute(g)) => {
                f.attr.as_str() == g.attr.as_str()
                    && f.attr.as_str() != "get"
                    && ComparableArguments::from(&x.arguments) == ComparableArguments::from(&y.arguments)
            }
            _ => false,
        },
        _ => false,
    }
}

/// `vals[key]` or `vals.get(key)`.
fn vals_key<'a>(expr: &'a Expr, vals: &str) -> Option<&'a str> {
    let is_vals = |e: &Expr| matches!(e, Expr::Name(n) if n.id.as_str() == vals);
    match expr {
        Expr::Subscript(s) if is_vals(&s.value) => str_lit(&s.slice),
        Expr::Call(c) => match &*c.func {
            Expr::Attribute(a) if a.attr.as_str() == "get" && is_vals(&a.value) => {
                c.arguments.args.first().and_then(str_lit)
            }
            _ => None,
        },
        _ => None,
    }
}

/// The last word of a snake-case name, as `token` of `access_token_`.
pub(crate) fn last_word(name: &str) -> Option<&str> {
    name.rsplit('_').find(|w| !w.is_empty())
}

/// `self`, through methods that keep the model, such as `self.sudo()`.
fn self_model(expr: &Expr) -> bool {
    match expr {
        Expr::Name(n) => n.id.as_str() == "self",
        Expr::Call(c) => {
            matches!(&*c.func, Expr::Attribute(a) if SAME_MODEL.contains(&a.attr.as_str()) && self_model(&a.value))
        }
        _ => false,
    }
}

/// The keyword of `with_context()` that is `key`, or the key of the literal dict it is given.
fn context_key(call: &ast::ExprCall, key: &str) -> Option<TextRange> {
    let keyed = keyword_arg(call, key).map(Ranged::range);
    let first = call.arguments.args.first();
    keyed.or_else(|| method_body::dict_key(first?, key).map(Ranged::range))
}

/// Whether the call passes a literal `False` as the argument `row.if_false` names.
fn passes_false(row: &api_table::Row, call: &ast::ExprCall) -> bool {
    row.if_false.as_ref().is_some_and(|arg| {
        keyword(call, arg.keyword)
            .or_else(|| call.arguments.args.get(arg.position))
            .is_some_and(|value| matches!(value, Expr::BooleanLiteral(b) if !b.value))
    })
}

/// The packages an import statement imports, `odoo.osv` for `from odoo import osv` too.
fn imported_modules(stmt: &Stmt) -> Vec<String> {
    match stmt {
        Stmt::Import(i) => i.names.iter().map(|a| a.name.to_string()).collect(),
        Stmt::ImportFrom(ast::StmtImportFrom {
            module: Some(module),
            names,
            level: 0,
            ..
        }) => std::iter::once(module.to_string())
            .chain(names.iter().map(|a| format!("{module}.{}", a.name)))
            .collect(),
        _ => vec![],
    }
}

/// What the top-level absolute `from` imports of a body name, as `imported_modules` gives them.
fn from_imports(body: &[Stmt]) -> Vec<String> {
    body.iter()
        .filter(|s| matches!(s, Stmt::ImportFrom(f) if f.level == 0))
        .flat_map(imported_modules)
        .collect()
}

/// Whether only a failed import can raise in a body: every top-level statement is an import, or one
/// that cannot raise (`pass`, a docstring, a literal `__all__`).
fn only_imports_raise(body: &[Stmt]) -> bool {
    body.iter().all(|s| match s {
        Stmt::Import(_) | Stmt::ImportFrom(_) | Stmt::Pass(_) => true,
        Stmt::Expr(e) => e.value.is_string_literal_expr(),
        Stmt::Assign(a) => matches!(&a.targets[..], [Expr::Name(n)] if n.id.as_str() == "__all__") && literal(&a.value),
        _ => false,
    })
}

fn under_package(module: &str, package: &str) -> bool {
    module
        .strip_prefix(package)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

pub(crate) fn is_cursor(expr: &Expr) -> bool {
    matches!(tail_name(expr), Some("cr" | "_cr"))
}

/// Values the model's own code produces, such as `self._table` or `self._select()` in report models.
fn is_code_built(expr: &Expr) -> bool {
    let on_self =
        |e: &Expr| matches!(e, Expr::Attribute(a) if matches!(&*a.value, Expr::Name(n) if n.id.as_str() == "self"));
    match expr {
        Expr::Call(c) => on_self(&c.func) && c.arguments.is_empty(),
        Expr::Tuple(t) => t.elts.iter().all(is_code_built),
        Expr::StringLiteral(_) | Expr::NumberLiteral(_) => true,
        e => on_self(e),
    }
}

/// A string whose content was spliced at runtime by `%`, `+`, `.format()` or an f-string, from
/// values other than the model's own code.
fn is_formatted_string(expr: &Expr) -> bool {
    match expr {
        Expr::FString(f) => fstring_spliced(f),
        Expr::BinOp(b) if b.op == Operator::Mod => percent_spliced(b),
        Expr::BinOp(b) if b.op == Operator::Add => concat_spliced(b),
        Expr::Call(c) => format_spliced(c),
        _ => false,
    }
}

fn fstring_spliced(f: &ast::ExprFString) -> bool {
    f.value.elements().any(|e| match e {
        ast::InterpolatedStringElement::Interpolation(i) => !is_code_built(&i.expression),
        ast::InterpolatedStringElement::Literal(_) => false,
    })
}

fn percent_spliced(b: &ast::ExprBinOp) -> bool {
    (str_lit(&b.left).is_some() || is_formatted_string(&b.left)) && !is_code_built(&b.right)
}

fn concat_spliced(b: &ast::ExprBinOp) -> bool {
    str_lit(&b.left).is_some() != str_lit(&b.right).is_some()
        || is_formatted_string(&b.left)
        || is_formatted_string(&b.right)
}

fn format_spliced(c: &ast::ExprCall) -> bool {
    matches!(&*c.func, Expr::Attribute(a) if a.attr.as_str() == "format" && str_lit(&a.value).is_some())
        && !(c.arguments.args.iter().all(is_code_built) && c.arguments.keywords.iter().all(|k| is_code_built(&k.value)))
}

/// The type of the field a call declares. Only the last name counts, since a module may reach the
/// ORM's `fields` under any alias.
fn field_call<'e>(expr: &'e Expr, known: &'e FieldClasses) -> Option<(&'e str, &'e ast::ExprCall)> {
    let Expr::Call(call) = expr else { return None };
    let name = tail_name(&call.func)?;
    let ftype = if FIELD_TYPES.contains(&name) {
        name
    } else {
        known.get(name)?.ftype.as_str()
    };
    Some((ftype, call))
}

/// The positional arguments of a field call the ORM maps to attributes, or None when the class's own
/// `__init__` maps them: Odoo takes every attribute from the keywords that reach `Field.__init__`
/// (18.0 `odoo/fields.py:333-336`), and only the ORM's own constructors name them by position.
fn positional_args<'e>(call: &'e ast::ExprCall, known: &FieldClasses) -> Option<&'e [Expr]> {
    let own = |name| !FIELD_TYPES.contains(&name) && known.get(name).is_some_and(|k| k.own_init);
    (!tail_name(&call.func).is_some_and(own)).then_some(&call.arguments.args)
}

/// The class a field call names, then the classes it derives from: `["Char"]` for `fields.Char`,
/// `["Image", "Binary"]` for `fields.Image`. The ORM's own classes resolve through `FIELD_TYPES`,
/// so they bring only the base `ORM_BASES` gives them.
fn lineage(call: &ast::ExprCall, known: &FieldClasses) -> Vec<String> {
    let Some(name) = tail_name(&call.func) else {
        return vec![];
    };
    let kind = known.get(name).filter(|_| !FIELD_TYPES.contains(&name));
    let ancestors = kind.into_iter().flat_map(|k| &k.ancestors).filter(|a| *a != name);
    let mut names: Vec<String> = std::iter::once(name.to_owned()).chain(ancestors.cloned()).collect();
    let held = |n: &str| names.iter().any(|h| h == n);
    let bases: Vec<&str> = ORM_BASES
        .iter()
        .filter(|(sub, base)| held(sub) && !held(base))
        .map(|(_, base)| *base)
        .collect();
    names.extend(bases.into_iter().map(str::to_owned));
    names
}

/// A base class without its type arguments: from 18.0 `Field` is generic, as in `Field[list]`.
fn generic_origin(base: &Expr) -> &Expr {
    match base {
        Expr::Subscript(s) => &s.value,
        _ => base,
    }
}

/// The field type a base class proves through the names the file imports from the ORM's packages:
/// `Field` makes the subclass a type of its own. A bare `Char` proves nothing unless so imported,
/// as other libraries name classes after field types.
fn proven_type(base: &Expr, class: &str, imported: &[(String, String)]) -> Option<String> {
    let path = module_state::imported_path(base, imported)?;
    match path.split('.').collect::<Vec<_>>().as_slice() {
        [_, "fields", "Field"] => Some(class.to_owned()),
        [_, "fields", ftype] if FIELD_TYPES.contains(ftype) => Some((*ftype).to_owned()),
        _ => None,
    }
}

/// The imports of a module outside any class or function, in any block there, in source order.
#[derive(Default)]
struct ModuleImports<'a>(Vec<&'a Stmt>);

impl<'a> StatementVisitor<'a> for ModuleImports<'a> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        match stmt {
            Stmt::Import(_) | Stmt::ImportFrom(_) => self.0.push(stmt),
            Stmt::FunctionDef(_) | Stmt::ClassDef(_) => {}
            _ => statement_visitor::walk_stmt(self, stmt),
        }
    }
}

/// The names the imports among `top` bind from `ORM_PACKAGES`, each with its dotted path.
fn orm_names(top: &[&Stmt]) -> Vec<(String, String)> {
    let names = ORM_PACKAGES.iter().flat_map(|p| module_state::imported_names(top, p));
    names.map(|(local, path)| (local.to_owned(), path)).collect()
}

/// The field classes of `facts`, including those that reach the ORM through other classes among
/// them, which may live in another file or module. A call names its class by name alone, so a name
/// with two field types tells neither: it gets `UNREAD_TYPE`, a name with an own `__init__` in
/// either chain is own, and its ancestors are those of both. A kind only ever moves towards those,
/// so the result does not depend on the order files are read in.
pub fn field_classes<'f>(facts: impl Iterator<Item = &'f PyFacts>) -> FieldClasses {
    let classes: Vec<&FieldClass> = facts.flat_map(|f| &f.field_classes).collect();
    let mut known = FieldClasses::default();
    let mut grew = true;
    while grew {
        grew = false;
        for class in &classes {
            for kind in kinds_of(class, &known) {
                grew |= add_kind(&mut known, &class.name, kind);
            }
        }
    }
    known
}

/// The kinds `class` gives its name, one per field type it proves or inherits from `known`.
fn kinds_of(class: &FieldClass, known: &FieldClasses) -> Vec<FieldKind> {
    let bases: Vec<(&String, &FieldKind)> = class
        .bases
        .iter()
        .filter_map(|base| Some((base, known.get(base)?)))
        .collect();
    let own_init = class.own_init || bases.iter().any(|(_, k)| k.own_init);
    let mut ancestors: BTreeSet<String> = class.ftype.iter().cloned().collect();
    for (name, kind) in &bases {
        ancestors.insert((*name).clone());
        ancestors.extend(kind.ancestors.iter().cloned());
    }
    let types = class.ftype.iter().chain(bases.iter().map(|(_, k)| &k.ftype));
    types
        .map(|t| FieldKind {
            ftype: t.clone(),
            own_init,
            ancestors: ancestors.clone(),
        })
        .collect()
}

/// Gives `name` the kind `kind`, and tells whether that changed what `known` holds.
fn add_kind(known: &mut FieldClasses, name: &str, kind: FieldKind) -> bool {
    let held = known.get(name);
    let kind = match held {
        Some(h) => merged(h, kind),
        None => kind,
    };
    if held == Some(&kind) {
        return false;
    }
    known.insert(name.to_owned(), kind);
    true
}

/// The kind of a name that two classes give `held` and `new`.
fn merged(held: &FieldKind, new: FieldKind) -> FieldKind {
    let same = held.ftype == new.ftype || held.ftype == UNREAD_TYPE;
    FieldKind {
        ftype: if same {
            held.ftype.clone()
        } else {
            UNREAD_TYPE.to_owned()
        },
        own_init: held.own_init || new.own_init,
        ancestors: held.ancestors.union(&new.ancestors).cloned().collect(),
    }
}

/// The attributes a field type's constructor takes by position, in order.
fn positional_names(ftype: &str) -> &'static [&'static str] {
    match ftype {
        "Monetary" => &["string", "currency_field"],
        "Float" => &["string", "digits"],
        "Many2one" => &["comodel_name", "string"],
        "One2many" => &["comodel_name", "inverse_name", "string"],
        "Many2many" => &["comodel_name", "relation", "column1", "column2", "string"],
        "Selection" | "Reference" => &["selection", "string"],
        UNREAD_TYPE => &[],
        _ => &["string"],
    }
}

fn option_value(expr: &Expr) -> OptionValue {
    match expr {
        Expr::StringLiteral(s) => OptionValue::Str(s.value.to_str().to_owned()),
        Expr::BooleanLiteral(b) => OptionValue::Bool(b.value),
        Expr::NoneLiteral(_) => OptionValue::Falsy,
        Expr::NumberLiteral(n) => number_value(&n.value),
        Expr::List(l) => first_strings(&l.elts).map_or(OptionValue::Other, OptionValue::Strs),
        Expr::Tuple(t) => first_strings(&t.elts).map_or(OptionValue::Other, OptionValue::Tuple),
        Expr::Dict(d) => d
            .items
            .iter()
            .map(|i| {
                Some((
                    str_lit(i.key.as_ref()?)?.to_owned(),
                    str_lit(&i.value).map(str::to_owned),
                ))
            })
            .collect::<Option<Vec<_>>>()
            .map_or(OptionValue::Other, OptionValue::Dict),
        _ => OptionValue::Other,
    }
}

fn number_value(n: &ast::Number) -> OptionValue {
    let zero = match n {
        ast::Number::Int(i) => i.as_u64() == Some(0),
        ast::Number::Float(f) => *f == 0.0,
        ast::Number::Complex { real, imag } => *real == 0.0 && *imag == 0.0,
    };
    if zero { OptionValue::Falsy } else { OptionValue::Other }
}

/// `["a", "b"]`, or the values of `[("a", "A"), ("b",)]`.
fn first_strings(elts: &[Expr]) -> Option<Vec<String>> {
    fn first(e: &Expr) -> Option<&str> {
        match e {
            Expr::Tuple(t) => t.elts.first().and_then(str_lit),
            Expr::List(l) => l.elts.first().and_then(str_lit),
            e => str_lit(e),
        }
    }
    elts.iter().map(|e| first(e).map(str::to_owned)).collect()
}

/// The labels of the lists a Selection gives, by position or as `selection` and `selection_add`.
fn selection_labels(ftype: &str, call: &ast::ExprCall, args: &[Expr]) -> Vec<Option<String>> {
    if ftype != "Selection" {
        return vec![];
    }
    let items = |list: &Expr| match list {
        Expr::List(l) => l.elts.clone(),
        Expr::Tuple(t) => t.elts.clone(),
        _ => vec![],
    };
    let label_of = |item: Expr| match item {
        Expr::Tuple(t) => t.elts.get(1).map(label),
        Expr::List(l) => l.elts.get(1).map(label),
        _ => None,
    };
    let lists = [args.first(), keyword(call, "selection"), keyword(call, "selection_add")];
    lists
        .into_iter()
        .flatten()
        .flat_map(items)
        .filter_map(label_of)
        .collect()
}

/// The values of a literal `selection_add` given as a tuple or list of `size` items: one item has
/// no label, and Odoo only keeps the label of two.
fn sized_adds(ftype: &str, call: &ast::ExprCall, size: usize) -> Vec<String> {
    if ftype != "Selection" {
        return vec![];
    }
    let items = match keyword(call, "selection_add") {
        Some(Expr::List(l)) => &l.elts,
        Some(Expr::Tuple(t)) => &t.elts,
        _ => return vec![],
    };
    let sized = |item: &Expr| match item {
        Expr::Tuple(t) if t.elts.len() == size => str_lit(&t.elts[0]).map(str::to_owned),
        Expr::List(l) if l.elts.len() == size => str_lit(&l.elts[0]).map(str::to_owned),
        _ => None,
    };
    items.iter().filter_map(sized).collect()
}

/// A literal label, translated or not.
fn label(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Call(c) if matches!(tail_name(&c.func), Some("_" | "_lt")) => {
            str_lit(c.arguments.args.first()?).map(str::to_owned)
        }
        literal => str_lit(literal).map(str::to_owned),
    }
}

/// The methods a field names by a string: its compute, inverse and search, the method a
/// `selection` names that returns the values, and the one `group_expand` names.
fn methods(options: &[(String, Spanned<OptionValue>)]) -> Vec<Spanned<String>> {
    let names = ["compute", "inverse", "search", "selection", "group_expand"];
    options
        .iter()
        .filter(|(name, _)| names.contains(&name.as_str()))
        .filter_map(|(_, o)| match &o.value {
            OptionValue::Str(method) => Some(Spanned {
                value: method.clone(),
                pos: o.pos,
            }),
            _ => None,
        })
        .collect()
}

fn strings(expr: &Expr) -> Vec<&ast::ExprStringLiteral> {
    match expr {
        Expr::StringLiteral(s) => vec![s],
        Expr::List(l) => l.elts.iter().filter_map(|e| e.as_string_literal_expr()).collect(),
        Expr::Tuple(t) => t.elts.iter().filter_map(|e| e.as_string_literal_expr()).collect(),
        _ => vec![],
    }
}

struct SuperFinder<'o> {
    found: bool,
    outer: Outer<'o>,
    nested: bool,
}

impl<'a> Visitor<'a> for SuperFinder<'_> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        if !visit_method_stmt(self, stmt) {
            visitor::walk_stmt(self, stmt);
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        self.found |= matches!(expr, Expr::Call(c) if self.outer.counts(c, self.nested));
        if !self.found && !visit_nested_lambda(self, expr) {
            visitor::walk_expr(self, expr);
        }
    }
}

impl<'a> MethodWalk<'a> for SuperFinder<'_> {
    fn nested(&mut self) -> &mut bool {
        &mut self.nested
    }
}

/// Reads a runtime test of a model, field or module, with what holds such a result. `names` follow
/// the walk of an outermost function, so a test reads them as they stand at its line. `attrs` hold
/// across a class, whatever else its methods assign them, as methods run in no set order.
#[derive(Default)]
struct GuardHolders<'a> {
    names: FxHashMap<&'a str, Held>,
    attrs: FxHashMap<&'a str, Held>,
}

/// What a name or an attribute holds that a runtime test can read.
#[derive(Clone, Copy, PartialEq)]
enum Held {
    /// A result that shows the thing there when it has this truth value.
    Proof(bool),
    /// `ir.module.module` or records of it, which only their state speaks for: a record exists for
    /// every module the database has listed, installed or not.
    Modules,
    /// What `_installed()` returns.
    Installed,
}

/// The most ways through a guard that are kept, so that a long `and` of `or`s cannot multiply them
/// without bound. The check reports on none of the ways dropped past it.
const GUARD_WAYS: usize = 16;

/// A guard that passes one way, proving each of `subjects`.
fn one_way(subjects: Vec<Subject>) -> Proven {
    Some(vec![subjects])
}

/// What two guards that both passed prove: each way through one along with each way through the
/// other.
fn join(a: Proven, b: Proven) -> Proven {
    let (a, b) = (a?, b?);
    let ways = a
        .iter()
        .flat_map(|x| b.iter().map(move |y| x.iter().chain(y).cloned().collect()));
    Some(pruned(ways))
}

/// What a guard proves that passes when either of two tests does: the ways of both. A test the
/// scan cannot read says nothing of what the other proves, so it yields the other.
fn meet(a: Proven, b: Proven) -> Proven {
    match (a, b) {
        (Some(a), Some(b)) => Some(pruned(a.into_iter().chain(b))),
        (a, b) => a.or(b),
    }
}

/// `ways` without repeated subjects, and without a way that names all another does, since the check
/// reports on the smaller whenever it would on the larger. Capped at `GUARD_WAYS`.
fn pruned(ways: impl IntoIterator<Item = Way>) -> Vec<Way> {
    let within = |a: &[Subject], b: &[Subject]| a.iter().all(|s| b.contains(s));
    let mut kept: Vec<Way> = vec![];
    for way in ways {
        let mut subjects: Vec<Subject> = vec![];
        for subject in way {
            if !subjects.contains(&subject) {
                subjects.push(subject);
            }
        }
        if kept.iter().any(|k| within(k, &subjects)) {
            continue;
        }
        kept.retain(|k| !within(&subjects, k));
        kept.push(subjects);
    }
    kept.truncate(GUARD_WAYS);
    kept
}

/// The model a registry is tested for under `key`: a field's `_fields` and a model's own fields
/// name none.
fn registry_subject(registry: &Expr, key: &Expr) -> Proven {
    let model = str_lit(key).filter(|_| is_registry(registry) && tail_name(registry) != Some("_fields"))?;
    one_way(vec![Subject::Model(model.to_owned())])
}

/// The model `env.get('x')` asks for. `hasattr` names none.
fn presence_subject(call: &ast::ExprCall) -> Proven {
    let Expr::Attribute(a) = &*call.func else { return None };
    registry_subject(&a.value, call.arguments.args.first()?)
}

/// The modules a search of `ir.module.module` asks for by name, each a way through it: one record
/// is enough to make a search or its count truthy, and `.state` reads a single one. A search that
/// names none still passes one way, which names nothing.
fn searched_modules(call: &ast::ExprCall) -> Proven {
    let domain = keyword(call, "domain").or_else(|| call.arguments.args.first())?;
    let names = domain::values(domain, "name")?;
    let ways = names.into_iter().map(|m| one_way(vec![Subject::Module(m.to_owned())]));
    ways.reduce(meet).unwrap_or_else(|| one_way(vec![]))
}

/// The modules a chain on `ir.module.module` such as `.sudo()._get('m')` picks.
fn named_modules(expr: &Expr) -> Proven {
    match expr {
        Expr::Attribute(a) => named_modules(&a.value),
        Expr::Call(c) => {
            let Expr::Attribute(a) = &*c.func else { return None };
            match a.attr.as_str() {
                "_get" => one_way(vec![Subject::Module(str_lit(c.arguments.args.first()?)?.to_owned())]),
                "search" | "search_count" => searched_modules(c),
                _ => named_modules(&a.value),
            }
        }
        _ => None,
    }
}

impl<'a> GuardHolders<'a> {
    fn attrs_of(class: &'a ast::StmtClassDef) -> FxHashMap<&'a str, Held> {
        let mut holders = Self::default();
        for stmt in &class.body {
            holders.names.clear();
            holders.visit_stmt(stmt);
        }
        holders.attrs
    }

    /// What `test` having the value `truth` shows there, if it shows the thing there at all.
    fn cover(&self, test: &Expr, truth: bool) -> Option<Proven> {
        match test {
            Expr::UnaryOp(u) if u.op == UnaryOp::Not => self.cover(&u.operand, !truth),
            Expr::Named(n) => self.cover(&n.value, truth),
            Expr::BoolOp(b) => self.chain_cover(b, truth),
            Expr::Compare(c) => self
                .compare_sense(c)
                .and_then(|(sense, proven)| (sense == truth).then_some(proven)),
            Expr::Call(c) => self.call_cover(c).filter(|_| truth),
            _ => (self.held(test) == Some(Held::Proof(truth))).then_some(None),
        }
    }

    /// An `and` that holds and an `or` that fails fix every operand, so one proof is enough, and
    /// each operand that proves adds what it names. An `or` that holds and an `and` that fails rest
    /// on any one operand, so each must prove, and the chain proves what each way through it does.
    fn chain_cover(&self, chain: &ast::ExprBoolOp, truth: bool) -> Option<Proven> {
        let covers = chain.values.iter().map(|v| self.cover(v, truth));
        if (chain.op == BoolOp::And) == truth {
            covers.flatten().reduce(join)
        } else {
            covers.collect::<Option<Vec<_>>>()?.into_iter().reduce(meet)
        }
    }

    fn call_cover(&self, call: &ast::ExprCall) -> Option<Proven> {
        if is_presence_call(call) {
            Some(presence_subject(call))
        } else {
            self.searches_installed(call).then(|| searched_modules(call))
        }
    }

    /// The truth value of a value that proves the thing there, with what it proves, if it proves
    /// it at all.
    fn sense(&self, value: &Expr) -> Option<(bool, Proven)> {
        [true, false]
            .into_iter()
            .find_map(|truth| self.cover(value, truth).map(|proven| (truth, proven)))
    }

    fn compare_sense(&self, c: &ast::ExprCompare) -> Option<(bool, Proven)> {
        let ([op], [left, right]) = (&*c.ops, &*c.operands) else {
            return None;
        };
        let (sense, proven) = match op {
            CmpOp::In | CmpOp::NotIn => self.member_sense(left, right),
            CmpOp::Eq | CmpOp::NotEq => self.state_sense(left, &[str_lit(right)?]),
            CmpOp::Is | CmpOp::IsNot if right.is_none_literal_expr() => self.sense(left),
            _ => None,
        }?;
        Some((sense == matches!(op, CmpOp::In | CmpOp::Eq | CmpOp::IsNot), proven))
    }

    /// The truth value of `left in right` that shows the thing there.
    fn member_sense(&self, left: &Expr, right: &Expr) -> Option<(bool, Proven)> {
        if let Some(name) = str_lit(left) {
            if self.reads_installed(right) {
                return Some((true, one_way(vec![Subject::Module(name.to_owned())])));
            }
            if is_name_set(right) {
                return Some((true, registry_subject(right, left)));
            }
        }
        self.state_sense(left, &str_items(right)?)
    }

    /// The truth value of `left in states` that shows a module there, for `left` the state of one.
    /// A set that leaves `uninstalled` out says nothing when it fails, as the module may be on its
    /// way in, but one that holds it leaves only states of a module that is there, or nearly.
    fn state_sense(&self, left: &Expr, states: &[&str]) -> Option<(bool, Proven)> {
        let Expr::Attribute(a) = left else { return None };
        if a.attr.as_str() != "state" || !self.reads_modules(&a.value) {
            return None;
        }
        let proven = named_modules(&a.value);
        if states.contains(&"uninstalled") {
            return Some((false, proven));
        }
        let loaded = states.iter().all(|state| LOADED_STATES.contains(state));
        (states.contains(&"installed") && loaded).then_some((true, proven))
    }

    fn held(&self, expr: &Expr) -> Option<Held> {
        match expr {
            Expr::Name(n) => self.names.get(n.id.as_str()).copied(),
            Expr::Attribute(a) if is_self(&a.value) => self.attrs.get(a.attr.as_str()).copied(),
            _ => None,
        }
    }

    /// What a value gives the name or the attribute assigned it.
    fn holding(&self, value: &Expr) -> Option<Held> {
        if self.reads_installed(value) {
            return Some(Held::Installed);
        }
        let proof = self.sense(value).map(|(truth, _)| Held::Proof(truth));
        proof.or_else(|| self.reads_modules(value).then_some(Held::Modules))
    }

    /// Whether `expr` reads `ir.module.module` or a holder of it, in a chain such as
    /// `.sudo()._get('m')`.
    fn reads_modules(&self, expr: &Expr) -> bool {
        self.held(expr) == Some(Held::Modules)
            || match expr {
                Expr::Attribute(a) => self.reads_modules(&a.value),
                Expr::Call(c) => self.reads_modules(&c.func),
                _ => env_literal(expr) == Some("ir.module.module"),
            }
    }

    fn reads_installed(&self, expr: &Expr) -> bool {
        self.held(expr) == Some(Held::Installed)
            || matches!(expr, Expr::Call(c) if matches!(
                &*c.func,
                Expr::Attribute(a) if a.attr.as_str() == "_installed" && self.reads_modules(&a.value)
            ))
    }

    /// Whether `call` searches `ir.module.module` under a domain that asks for installed modules.
    fn searches_installed(&self, call: &ast::ExprCall) -> bool {
        let Expr::Attribute(a) = &*call.func else { return false };
        matches!(a.attr.as_str(), "search" | "search_count")
            && self.reads_modules(&a.value)
            && keyword(call, "domain")
                .or_else(|| call.arguments.args.first())
                .is_some_and(|domain| domain::requires(domain, "state", "installed", &LOADED_STATES))
    }

    fn unbind(&mut self, target: &Expr) {
        match target {
            Expr::Name(n) => drop(self.names.remove(n.id.as_str())),
            Expr::Tuple(t) => t.elts.iter().for_each(|e| self.unbind(e)),
            _ => {}
        }
    }

    /// Follows the names through `stmt`, once its value has been read.
    fn rebind(&mut self, stmt: &'a Stmt) {
        if let Stmt::AugAssign(a) = stmt {
            return self.unbind(&a.target);
        }
        let Some((targets, value)) = assigned(stmt) else {
            return;
        };
        let held = self.holding(value);
        for target in targets {
            match (target, held) {
                (Expr::Name(n), Some(held)) => drop(self.names.insert(n.id.as_str(), held)),
                _ => self.unbind(target),
            }
        }
    }

    fn hold_attrs(&mut self, stmt: &'a Stmt) {
        let Some((targets, value)) = assigned(stmt) else {
            return;
        };
        let Some(held) = self.holding(value) else {
            return;
        };
        for target in targets {
            if let Expr::Attribute(a) = target
                && is_self(&a.value)
            {
                self.attrs.insert(a.attr.as_str(), held);
            }
        }
    }
}

impl<'a> Visitor<'a> for GuardHolders<'a> {
    /// A nested class holds its own attributes.
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        if matches!(stmt, Stmt::ClassDef(_)) {
            return;
        }
        self.hold_attrs(stmt);
        if let Stmt::For(f) = stmt {
            self.unbind(&f.target);
        }
        visitor::walk_stmt(self, stmt);
        self.rebind(stmt);
    }
}

/// A block that leaves the function or the loop when its guard fails.
pub(crate) fn exits(body: &[Stmt]) -> bool {
    matches!(body.last(), Some(Stmt::Return(_) | Stmt::Raise(_) | Stmt::Continue(_)))
}

/// A block that ends with `skipTest`, which raises, so the code after it needs what it tested.
fn skips(body: &[Stmt]) -> bool {
    let Some(Stmt::Expr(last)) = body.last() else {
        return false;
    };
    matches!(&*last.value, Expr::Call(c) if tail_name(&c.func) == Some("skipTest"))
}

/// Whether a decorator is `unittest.skip`, which never runs what it decorates, given a reason or
/// not.
fn always_skips(decorator: &ast::Decorator) -> bool {
    let skip = match &decorator.expression {
        Expr::Call(c) => &*c.func,
        expr => expr,
    };
    tail_name(skip) == Some("skip")
}

/// The module of `self.ensure_installed('m')`, a test helper that raises `SkipTest` unless the
/// module is installed. It returns nothing to test, so the call itself is the guard. As with
/// `env.get`, a variable says nothing of a literal use further on.
fn ensures_installed(expr: &Expr) -> Option<&str> {
    let Expr::Call(call) = expr else {
        return None;
    };
    let Expr::Attribute(a) = &*call.func else {
        return None;
    };
    match &*call.arguments.args {
        [module] if a.attr.as_str() == "ensure_installed" && is_self(&a.value) => str_lit(module),
        _ => None,
    }
}

fn is_registry(expr: &Expr) -> bool {
    matches!(tail_name(expr), Some("env" | "_fields" | "pool" | "registry"))
}

/// A value that `in` tests for the name of a model or a field.
fn is_name_set(expr: &Expr) -> bool {
    is_registry(expr) || env_literal(expr).is_some()
}

/// The model `env['x']` names.
fn env_literal(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Subscript(sub) if tail_name(&sub.value) == Some("env") => str_lit(&sub.slice),
        _ => None,
    }
}

/// The strings a literal collection holds, unless it holds anything else.
fn str_items(expr: &Expr) -> Option<Vec<&str>> {
    let items = match expr {
        Expr::Set(s) => &*s.elts,
        _ => domain::items(expr)?,
    };
    items.iter().map(str_lit).collect()
}

/// `env.get('x')`, or `hasattr` with what can name a field: a variable key says nothing of a literal
/// use further on.
fn is_presence_call(call: &ast::ExprCall) -> bool {
    match &*call.func {
        Expr::Attribute(a) if a.attr.as_str() == "get" => {
            is_registry(&a.value) && call.arguments.args.first().is_some_and(|key| str_lit(key).is_some())
        }
        Expr::Name(n) if n.id.as_str() == "hasattr" => hasattr_guard(call),
        _ => false,
    }
}

/// `hasattr(x, 'name')`, but for `x` a `super()`, which tests what a method can extend, for `x` the
/// `request`, which holds no model, and for a private name, which is more often a method or an
/// internal attribute than a field.
fn hasattr_guard(call: &ast::ExprCall) -> bool {
    let [target, name] = &*call.arguments.args else {
        return false;
    };
    let on_super = matches!(target, Expr::Call(c) if is_super(&c.func));
    !on_super && tail_name(target) != Some("request") && str_lit(name).is_some_and(|n| !n.starts_with('_'))
}

/// Finds each `env.ref` and `env[...]`, each of which raises when what it names is missing, with
/// the module of the id or the model, none when the scan cannot read it. When `settled`, it keeps
/// to the lookups that run whenever the code around them does.
#[derive(Default)]
struct LookupFinder {
    settled: bool,
    records: Vec<Option<Subject>>,
    models: Vec<Option<Subject>>,
}

impl<'a> Visitor<'a> for LookupFinder {
    /// When settled, the body of a `with` counts, as it runs whenever the statement does, unless
    /// an item calls `suppress`, which swallows what the later items and the body raise.
    /// `mute_logger` swallows nothing (18.0 `odoo/tools/misc.py:778-781`, 20.0 `:709-712`).
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        if !self.settled {
            return visitor::walk_stmt(self, stmt);
        }
        match stmt {
            Stmt::With(w) => {
                for item in &w.items {
                    self.visit_expr(&item.context_expr);
                    if method_body::suppress_call(&item.context_expr).is_some() {
                        return;
                    }
                }
                self.visit_body(&w.body);
            }
            Stmt::Try(t) => self.inner_try(t),
            Stmt::If(_) | Stmt::For(_) | Stmt::While(_) | Stmt::Match(_) | Stmt::FunctionDef(_) | Stmt::ClassDef(_) => {
            }
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        self.lookup(expr);
        match expr {
            _ if !self.settled => visitor::walk_expr(self, expr),
            Expr::BoolOp(b) => self.visit_expr(&b.values[0]),
            Expr::If(e) => self.visit_expr(&e.test),
            Expr::Lambda(_) | Expr::ListComp(_) | Expr::SetComp(_) | Expr::DictComp(_) | Expr::Generator(_) => {}
            _ => visitor::walk_expr(self, expr),
        }
    }
}

impl LookupFinder {
    /// The lookups of an inner `try` that raise what none of its handlers catch, as the error then
    /// leaves it, then those of `finally`, which runs either way. `KeyError` is a `LookupError`.
    fn inner_try(&mut self, t: &ast::StmtTry) {
        let mut inner = Self {
            settled: true,
            ..Self::default()
        };
        inner.visit_body(&t.body);
        if !handled(t, "ValueError") {
            self.records.extend(inner.records);
        }
        if !(handled(t, "KeyError") || handled(t, "LookupError")) {
            self.models.extend(inner.models);
        }
        self.visit_body(&t.finalbody);
    }

    fn lookup(&mut self, expr: &Expr) {
        match expr {
            Expr::Call(c) if is_env_ref(c) && raises_if_not_found(c) => {
                let id = c.arguments.args.first().and_then(str_lit);
                let module = id.and_then(|id| id.split_once('.')).map(|(m, _)| m);
                self.records.push(module.map(|m| Subject::Module(m.to_owned())));
            }
            Expr::Subscript(sub) if tail_name(&sub.value) == Some("env") => {
                self.models
                    .push(env_literal(expr).map(|m| Subject::Model(m.to_owned())));
            }
            _ => {}
        }
    }
}

fn is_env_ref(call: &ast::ExprCall) -> bool {
    matches!(&*call.func, Expr::Attribute(a) if a.attr.as_str() == "ref" && tail_name(&a.value) == Some("env"))
}

/// `env.ref()` raises on an unknown id unless told not to, and then the caller handles it.
fn raises_if_not_found(call: &ast::ExprCall) -> bool {
    let raise = keyword(call, "raise_if_not_found").or_else(|| call.arguments.args.get(1));
    raise.is_none_or(|e| matches!(e, Expr::BooleanLiteral(b) if b.value))
}

/// Whether a handler catches `error`: by name, as a bare `except`, or through a base of every error.
pub(crate) fn catches(handler: &ast::ExceptHandlerExceptHandler, error: &str) -> bool {
    handler.type_.as_deref().is_none_or(|types| names_error(types, error))
}

/// Whether an exception class, or a tuple of them as `except` and `issubclass` take, covers `error`
/// by its name or as a base of every error.
pub(crate) fn names_error(expr: &Expr, error: &str) -> bool {
    match expr {
        Expr::Tuple(types) => types.iter().any(|t| names_error(t, error)),
        _ => matches!(tail_name(expr), Some(n) if n == error || n == "Exception" || n == "BaseException"),
    }
}

/// Whether an exception class, or a tuple of them, holds a base of every error.
fn names_every_error(expr: &Expr) -> bool {
    match expr {
        Expr::Tuple(types) => types.iter().any(names_every_error),
        _ => matches!(tail_name(expr), Some("Exception" | "BaseException")),
    }
}

/// Whether a handler runs only once an import of its `try` body failed. One that catches the import
/// error by name alone does. One that catches every error, bare or through a base alone or in a
/// tuple, does only where nothing but an import can raise in the body (`quiet_body`).
fn runs_on_failed_import(handler: &ast::ExceptHandler, quiet_body: bool) -> bool {
    let ast::ExceptHandler::ExceptHandler(h) = handler;
    imports::catches_import(handler) && (quiet_body || h.type_.as_deref().is_some_and(|t| !names_every_error(t)))
}

/// What a `try` proves when it looks something up, catches what the lookup raises and skips from
/// every handler, so a run that gets past it found what it looked up: `env.ref` raises
/// `ValueError` and `env[...]` raises `KeyError`. Its body runs behind every lookup it catches, as
/// each one skips when it fails, but what runs after it has passed only those that always run.
fn try_guards(t: &ast::StmtTry) -> Option<(Proven, Proven)> {
    let within = caught_lookups(t, false);
    let skipping = t
        .handlers
        .iter()
        .all(|ast::ExceptHandler::ExceptHandler(h)| skips(&h.body));
    (!within.is_empty() && skipping).then(|| {
        let after = caught_lookups(t, true);
        let proven = |found: Vec<Option<Subject>>| found.into_iter().collect::<Option<_>>().and_then(one_way);
        (proven(within), proven(after))
    })
}

/// The lookups in the body of `t` that raise what one of its handlers catches.
fn caught_lookups(t: &ast::StmtTry, settled: bool) -> Vec<Option<Subject>> {
    let mut lookup = LookupFinder {
        settled,
        ..LookupFinder::default()
    };
    lookup.visit_body(&t.body);
    let mut found = vec![];
    if handled(t, "ValueError") {
        found.extend(lookup.records);
    }
    if handled(t, "KeyError") {
        found.extend(lookup.models);
    }
    found
}

/// Whether one of the handlers of `t` catches `error`.
fn handled(t: &ast::StmtTry, error: &str) -> bool {
    t.handlers
        .iter()
        .any(|ast::ExceptHandler::ExceptHandler(h)| catches(h, error))
}

/// The methods called as `super().name(...)` or `super(Class, self).name(...)`, each with whether
/// a `hasattr` test on the same `super()` and name has passed where the call runs. In a class the
/// method defines, only an explicit `super(Class, self)` outside the class's functions and lambdas
/// is the method's. When `records`, `dynamic` holds the calls of the methods of a class that
/// subclasses the type of the method's records, which the model's classes answer, each with the
/// method that makes it. `rebound` is set where the method's first parameter may no longer hold
/// its records, so that `type(self)` there names another object's class.
struct SuperCalls<'a> {
    calls: Vec<SuperCall<'a>>,
    guards: Vec<Guard<'a>>,
    outer: Outer<'a>,
    nested: bool,
    records: bool,
    rebound: bool,
    dynamic: Vec<(&'a str, SuperCall<'a>)>,
}

/// A method called through `super()`, where, and whether a `hasattr` test guards the call.
type SuperCall<'a> = (&'a str, TextSize, bool);

/// A `hasattr(target, name)` test that holds where the walk stands, `own` when `target` is a
/// `super()` of the method's class, so that it guards a call through another spelling of it.
struct Guard<'a> {
    target: &'a Expr,
    name: &'a str,
    own: bool,
}

impl<'a> SuperCalls<'a> {
    fn new(outer: Outer<'a>, records: bool) -> Self {
        Self {
            calls: vec![],
            guards: vec![],
            outer,
            nested: false,
            records,
            rebound: false,
            dynamic: vec![],
        }
    }

    /// A store to the first parameter, a comprehension's target included though Python scopes it to
    /// the comprehension, rebinds it from there on: the walk follows source order, and a later
    /// `type(self)` may name whatever the name now holds, such as `self.env[name]`'s model.
    fn note_store(&mut self, expr: &Expr) {
        if let Expr::Name(name) = expr
            && name.ctx.is_store()
            && self.outer.this == Some(name.id.as_str())
        {
            self.rebound = true;
        }
    }

    /// Visits a class or function statement, returning whether it was one. Its head runs where it
    /// stands, so a `:=` there rebinds the first parameter for what follows; a name its body binds
    /// stays in its scope, and a function taking a parameter of that name shadows it there.
    fn visit_scope(&mut self, stmt: &'a Stmt) -> bool {
        match stmt {
            Stmt::ClassDef(class) => self.visit_class(class),
            Stmt::FunctionDef(func) => self.visit_function(func),
            _ => return false,
        }
        true
    }

    /// Reads the bases after the decorators, which Python evaluates first.
    fn visit_class(&mut self, class: &'a ast::StmtClassDef) {
        for decorator in &class.decorator_list {
            self.visit_decorator(decorator);
        }
        self.dynamic_class(class);
        if let Some(arguments) = &class.arguments {
            self.visit_arguments(arguments);
        }
        let nested = std::mem::replace(&mut self.nested, true);
        self.visit_scoped(&class.body, false);
        self.nested = nested;
    }

    /// A function in a nested class body runs only its decorators and parameters there, its body
    /// running later as the class's.
    fn visit_function(&mut self, func: &'a ast::StmtFunctionDef) {
        for decorator in &func.decorator_list {
            self.visit_decorator(decorator);
        }
        self.visit_parameters(&func.parameters);
        if self.nested {
            return;
        }
        if let Some(type_params) = &func.type_params {
            self.visit_type_params(type_params);
        }
        if let Some(returns) = &func.returns {
            self.visit_annotation(returns);
        }
        let shadows = self.outer.this.is_some_and(|this| func.parameters.includes(this));
        self.visit_scoped(&func.body, shadows);
    }

    fn visit_scoped(&mut self, body: &'a [Stmt], shadows: bool) {
        let rebound = self.rebound;
        self.rebound |= shadows;
        self.visit_body(body);
        self.rebound = rebound;
    }

    /// Reads the `super()` calls of each method of `class` when its bases are all the type of the
    /// records: Odoo builds that type from every class of the model, so their MRO answers the call.
    fn dynamic_class(&mut self, class: &'a ast::StmtClassDef) {
        if !self.records || self.rebound || !self.outer.subclassed_by(class) {
            return;
        }
        for def in class.body.iter().filter_map(Stmt::as_function_def_stmt) {
            let mut calls = SuperCalls::new(Outer::bare(class.name.as_str(), def), false);
            calls.visit_body(&def.body);
            self.dynamic
                .extend(calls.calls.into_iter().map(|call| (def.name.as_str(), call)));
        }
    }

    /// Holds the `hasattr` tests that `test` being `truth` proves, until the caller truncates.
    fn hold(&mut self, test: &'a Expr, truth: bool) {
        let mut tests = vec![];
        hasattr_tests(test, truth, &mut tests);
        for (target, name) in tests {
            let own = target
                .as_call_expr()
                .is_some_and(|call| self.outer.own(call, self.nested));
            self.guards.push(Guard { target, name, own });
        }
    }

    fn under(&mut self, test: &'a Expr, truth: bool, visit: impl FnOnce(&mut Self)) {
        let depth = self.guards.len();
        self.hold(test, truth);
        visit(self);
        self.guards.truncate(depth);
    }

    /// Each clause runs only once every earlier test has failed.
    fn visit_if(&mut self, branch: &'a ast::StmtIf) {
        let depth = self.guards.len();
        let clauses = std::iter::once((Some(&*branch.test), &branch.body))
            .chain(branch.elif_else_clauses.iter().map(|c| (c.test.as_ref(), &c.body)));
        for (test, body) in clauses {
            let Some(test) = test else {
                self.visit_body(body);
                continue;
            };
            self.visit_expr(test);
            self.under(test, true, |calls| calls.visit_body(body));
            self.hold(test, false);
        }
        self.guards.truncate(depth);
    }

    fn visit_ternary(&mut self, branch: &'a ast::ExprIf) {
        self.visit_expr(&branch.test);
        self.under(&branch.test, true, |calls| calls.visit_expr(&branch.body));
        self.under(&branch.test, false, |calls| calls.visit_expr(&branch.orelse));
    }

    /// An operand runs only when each earlier one has come out true for `and`, false for `or`.
    fn visit_bool_op(&mut self, all: &'a ast::ExprBoolOp) {
        let depth = self.guards.len();
        for value in &all.values {
            self.visit_expr(value);
            self.hold(value, all.op == BoolOp::And);
        }
        self.guards.truncate(depth);
    }

    /// Records `expr` when it calls a method through a `super()` of the method.
    fn record(&mut self, expr: &'a Expr) {
        let Expr::Call(call) = expr else {
            return;
        };
        let Expr::Attribute(a) = &*call.func else {
            return;
        };
        let Expr::Call(inner) = &*a.value else {
            return;
        };
        if !self.outer.counts(inner, self.nested) {
            return;
        }
        let name = a.attr.as_str();
        let own = self.outer.own(inner, self.nested);
        let guarded = self
            .guards
            .iter()
            .any(|g| g.name == name && ((own && g.own) || method_body::same(g.target, &a.value)));
        self.calls.push((name, a.attr.start(), guarded));
    }
}

/// The `hasattr(super(...), 'name')` tests that hold whenever `test` comes out as `truth`.
fn hasattr_tests<'a>(test: &'a Expr, truth: bool, tests: &mut Vec<(&'a Expr, &'a str)>) {
    match test {
        Expr::UnaryOp(not) if not.op == UnaryOp::Not => hasattr_tests(&not.operand, !truth, tests),
        Expr::BoolOp(all) if (all.op == BoolOp::And) == truth => {
            for value in &all.values {
                hasattr_tests(value, truth, tests);
            }
        }
        Expr::Call(call) if truth => tests.extend(super_hasattr(call)),
        _ => {}
    }
}

/// The `super()` and the name of `hasattr(super(...), 'name')`.
fn super_hasattr(call: &ast::ExprCall) -> Option<(&Expr, &str)> {
    if !is_name(&call.func, "hasattr") {
        return None;
    }
    match &*call.arguments.args {
        [target @ Expr::Call(inner), name] if is_super(&inner.func) => Some((target, str_lit(name)?)),
        _ => None,
    }
}

fn is_super(func: &Expr) -> bool {
    is_name(func, "super")
}

/// The class and the first parameter of a method, which name its own `super()` in a class the
/// method defines. A bare `super()` there names that class instead. A `bare` method counts only
/// `super()` and `super(class, this)` as its class's own.
#[derive(Clone, Copy)]
struct Outer<'a> {
    class: &'a str,
    this: Option<&'a str>,
    bare: bool,
}

impl<'a> Outer<'a> {
    fn new(class: &'a str, func: &'a ast::StmtFunctionDef) -> Self {
        let params = &func.parameters;
        let this = params.posonlyargs.iter().chain(&params.args).next();
        Self {
            class,
            this: this.map(|p| p.parameter.name.as_str()),
            bare: false,
        }
    }

    fn bare(class: &'a str, func: &'a ast::StmtFunctionDef) -> Self {
        Self {
            bare: true,
            ..Self::new(class, func)
        }
    }

    /// Whether `class` has at least one positional base and each is `type(this)` or
    /// `this.__class__`.
    fn subclassed_by(&self, class: &ast::StmtClassDef) -> bool {
        let (Some(this), Some(arguments)) = (self.this, &class.arguments) else {
            return false;
        };
        !arguments.args.is_empty() && arguments.args.iter().all(|base| type_of(base, this))
    }

    /// Whether the call is `super(class, this)`, positional and nothing else.
    fn names(&self, call: &ast::ExprCall) -> bool {
        call.arguments.keywords.is_empty()
            && matches!(&*call.arguments.args, [class, this]
                if is_name(class, self.class) && self.this.is_some_and(|name| is_name(this, name)))
    }

    /// Whether the call is a `super()` of the method's class, `nested` when it stands in a class
    /// body: a bare one outside it, or `super(class, this)` with `this` or `this.sudo(...)`, which
    /// builds records of the same class, so the MRO it searches is the same.
    fn own(&self, call: &ast::ExprCall, nested: bool) -> bool {
        if !is_super(&call.func) || !call.arguments.keywords.is_empty() {
            return false;
        }
        match &*call.arguments.args {
            [] => !nested,
            [class, this] => is_name(class, self.class) && self.this.is_some_and(|name| is_this_or_sudo(this, name)),
            _ => false,
        }
    }

    /// Whether the call is a `super()` of the method, `nested` when it stands in a class body.
    fn counts(&self, call: &ast::ExprCall, nested: bool) -> bool {
        let bare = || call.arguments.args.is_empty() && call.arguments.keywords.is_empty();
        is_super(&call.func) && (self.names(call) || (!nested && (!self.bare || bare())))
    }
}

/// Whether `expr` is `this` or `this.sudo(...)`.
fn is_this_or_sudo(expr: &Expr, this: &str) -> bool {
    match expr {
        Expr::Call(call) => {
            matches!(&*call.func, Expr::Attribute(a) if a.attr.as_str() == "sudo" && is_name(&a.value, this))
        }
        _ => is_name(expr, this),
    }
}

/// Whether `expr` is `type(this)` or `this.__class__`.
fn type_of(expr: &Expr, this: &str) -> bool {
    match expr {
        Expr::Call(call) => {
            is_name(&call.func, "type")
                && call.arguments.keywords.is_empty()
                && matches!(&*call.arguments.args, [arg] if is_name(arg, this))
        }
        Expr::Attribute(a) => a.attr.as_str() == "__class__" && is_name(&a.value, this),
        _ => false,
    }
}

/// A walk that tells which of its calls run as a class body runs, `nested` while it stands in one:
/// a walk of a method's body, for the classes the method defines, or of a whole module.
trait MethodWalk<'a>: Visitor<'a> {
    fn nested(&mut self) -> &mut bool;
}

/// Visits the head of a class statement, which runs where the statement runs, not in the class
/// body: its decorators and the arguments of its head, bases and keywords alike.
fn visit_class_head<'a, V: Visitor<'a>>(visitor: &mut V, class: &'a ast::StmtClassDef) {
    for decorator in &class.decorator_list {
        visitor.visit_decorator(decorator);
    }
    if let Some(arguments) = &class.arguments {
        visitor.visit_arguments(arguments);
    }
}

/// Visits a statement whose parts run at different times, returning whether it was one. A class
/// runs its head where it stands and its body nested; a function in a nested body runs only its
/// decorators and parameters there, its body running later as the class's.
fn visit_method_stmt<'a, V: MethodWalk<'a>>(visitor: &mut V, stmt: &'a Stmt) -> bool {
    match stmt {
        Stmt::ClassDef(class) => {
            visit_class_head(visitor, class);
            let nested = std::mem::replace(visitor.nested(), true);
            visitor.visit_body(&class.body);
            *visitor.nested() = nested;
        }
        Stmt::FunctionDef(func) if *visitor.nested() => {
            for decorator in &func.decorator_list {
                visitor.visit_decorator(decorator);
            }
            visitor.visit_parameters(&func.parameters);
        }
        _ => return false,
    }
    true
}

/// Visits only the defaults of a lambda in a nested class body, returning whether it was one: its
/// body runs later, as the class's.
fn visit_nested_lambda<'a, V: MethodWalk<'a>>(visitor: &mut V, expr: &'a Expr) -> bool {
    let Expr::Lambda(lambda) = expr else {
        return false;
    };
    if !*visitor.nested() {
        return false;
    }
    if let Some(parameters) = &lambda.parameters {
        visitor.visit_parameters(parameters);
    }
    true
}

impl<'a> MethodWalk<'a> for SuperCalls<'a> {
    fn nested(&mut self) -> &mut bool {
        &mut self.nested
    }
}

impl<'a> Visitor<'a> for SuperCalls<'a> {
    /// The statements after an `if` whose body leaves run only once its test has failed. `break`
    /// counts here though `exits` leaves it out: the code after the loop is a sibling body, which
    /// never sees the guard.
    fn visit_body(&mut self, body: &'a [Stmt]) {
        let depth = self.guards.len();
        for stmt in body {
            self.visit_stmt(stmt);
            if let Stmt::If(branch) = stmt
                && (exits(&branch.body) || matches!(branch.body.last(), Some(Stmt::Break(_))))
            {
                self.hold(&branch.test, false);
            }
        }
        self.guards.truncate(depth);
    }

    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        if self.visit_scope(stmt) {
            return;
        }
        match stmt {
            Stmt::If(branch) => self.visit_if(branch),
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        self.note_store(expr);
        match expr {
            Expr::If(branch) => self.visit_ternary(branch),
            Expr::BoolOp(all) => self.visit_bool_op(all),
            _ if visit_nested_lambda(self, expr) => {}
            _ => {
                self.record(expr);
                visitor::walk_expr(self, expr);
            }
        }
    }
}

/// Whether the method `func` of `class` calls the definition it overrides through `super()`, as
/// `method_fact` reads it.
fn extends(class: &str, func: &ast::StmtFunctionDef) -> bool {
    let mut calls = SuperCalls::new(Outer::new(class, func), false);
    calls.visit_body(&func.body);
    calls_own(func.name.as_str(), &calls.calls)
}

/// Whether `calls`, the `super()` calls of the method `name`, reach the definition it overrides.
fn calls_own(name: &str, calls: &[SuperCall]) -> bool {
    calls.iter().any(|(called, ..)| *called == name)
}

/// Whether any `super()` call of the method `func` of `class` appears in its body. One in a nested
/// function counts. In a nested class, one in its head counts, and in its body only an explicit
/// `super(Class, self)` outside its functions and lambdas, as a bare `super()` names that class.
fn calls_super(class: &str, func: &ast::StmtFunctionDef) -> bool {
    let mut finder = SuperFinder {
        found: false,
        outer: Outer::new(class, func),
        nested: false,
    };
    finder.visit_body(&func.body);
    finder.found
}

/// Whether the call is `super()` with no argument, which takes its class and instance from the
/// function it runs in.
fn bare_super(call: &ast::ExprCall) -> bool {
    is_super(&call.func) && call.arguments.args.is_empty() && call.arguments.keywords.is_empty()
}

/// Collects each `super()` with no argument that runs in a class body rather than in a function,
/// `nested` while the walk stands in one. `eager` unless the file has `from __future__ import
/// annotations`: every series supports a Python before 3.14, which evaluates the annotations of a
/// class body and its methods' heads as the body runs.
struct ClassBodySupers<'a> {
    nested: bool,
    eager: bool,
    found: Vec<&'a ast::ExprCall>,
}

impl<'a> ClassBodySupers<'a> {
    /// Visits what `visit_method_stmt` leaves of a method in a class body: its return annotation,
    /// which runs with its head, and its body, which has the class and instance a bare `super()`
    /// needs and may hold a class of its own.
    fn visit_method(&mut self, func: &'a ast::StmtFunctionDef) {
        if let Some(returns) = &func.returns {
            self.visit_annotation(returns);
        }
        self.nested = false;
        self.visit_body(&func.body);
        self.nested = true;
    }
}

impl<'a> MethodWalk<'a> for ClassBodySupers<'a> {
    fn nested(&mut self) -> &mut bool {
        &mut self.nested
    }
}

impl<'a> Visitor<'a> for ClassBodySupers<'a> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        // Python evaluates the value and type-parameter bounds of a `type` statement only when read.
        if let Stmt::TypeAlias(_) = stmt {
            return;
        }
        if !visit_method_stmt(self, stmt) {
            visitor::walk_stmt(self, stmt);
        } else if let Stmt::FunctionDef(func) = stmt {
            self.visit_method(func);
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        if self.nested
            && let Expr::Call(call) = expr
            && bare_super(call)
        {
            self.found.push(call);
        }
        if !visit_nested_lambda(self, expr) {
            visitor::walk_expr(self, expr);
        }
    }

    fn visit_annotation(&mut self, expr: &'a Expr) {
        if self.eager {
            visitor::walk_annotation(self, expr);
        }
    }
}

/// Whether the file has `from __future__ import annotations`, which keeps each annotation as a
/// string.
fn defers_annotations(body: &[Stmt]) -> bool {
    body.iter().any(|stmt| {
        matches!(stmt, Stmt::ImportFrom(import)
            if import.module.as_ref().is_some_and(|m| m.as_str() == "__future__")
                && import.names.iter().any(|alias| alias.name.as_str() == "annotations"))
    })
}

/// Whether the file binds the name `super` in any scope, a `match` capture or a type parameter
/// included, which may shadow the builtin. A binding in an unrelated function, or a type parameter
/// outside its annotation scope, counts too, erring toward silence. A star import does not count.
#[derive(Default)]
struct SuperBinding {
    found: bool,
}

impl<'a> Visitor<'a> for SuperBinding {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        let name = match stmt {
            Stmt::FunctionDef(func) => Some(&func.name),
            Stmt::ClassDef(class) => Some(&class.name),
            _ => None,
        };
        self.found |= name.is_some_and(|name| name.as_str() == "super");
        visitor::walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        self.found |= matches!(expr, Expr::Name(n) if n.ctx.is_store() && n.id.as_str() == "super");
        visitor::walk_expr(self, expr);
    }

    fn visit_alias(&mut self, alias: &'a ast::Alias) {
        let bound = alias.asname.as_ref().unwrap_or(&alias.name).as_str();
        self.found |= bound.split('.').next() == Some("super");
    }

    fn visit_parameter(&mut self, parameter: &'a ast::Parameter) {
        self.found |= parameter.name.as_str() == "super";
        visitor::walk_parameter(self, parameter);
    }

    fn visit_except_handler(&mut self, handler: &'a ast::ExceptHandler) {
        let ast::ExceptHandler::ExceptHandler(h) = handler;
        self.found |= h.name.as_ref().is_some_and(|name| name.as_str() == "super");
        visitor::walk_except_handler(self, handler);
    }

    fn visit_pattern(&mut self, pattern: &'a ast::Pattern) {
        self.found |= capture(pattern).is_some_and(|name| name.as_str() == "super");
        visitor::walk_pattern(self, pattern);
    }

    fn visit_type_param(&mut self, type_param: &'a ast::TypeParam) {
        self.found |= type_param.name().as_str() == "super";
        visitor::walk_type_param(self, type_param);
    }
}

/// OD140 on each `super()` with no argument that runs in a class body, in its comprehensions or
/// in the decorators, defaults and annotations of its methods, where no function supplies its
/// class.
fn class_body_supers(body: &[Stmt], loc: &Locator) -> Vec<RawDiag> {
    let mut walk = ClassBodySupers {
        nested: false,
        eager: !defers_annotations(body),
        found: vec![],
    };
    walk.visit_body(body);
    let mut binding = SuperBinding::default();
    if !walk.found.is_empty() {
        binding.visit_body(body);
    }
    if binding.found {
        return vec![];
    }
    let message = "super() without arguments runs in a class body, where it has no class or instance, so it \
                   raises; move the call into a method";
    walk.found
        .into_iter()
        .map(|call| RawDiag::new("OD140", loc.at(call), message))
        .collect()
}

/// The kind of an ORM model base class by its name. `CachedModel`, from saas~19.1, is a `Model`
/// that caches some fields of its records. The `osv` names alias the first three up to 17.0: a later
/// class that names one does not import, so they need no gate.
fn orm_kind(name: &str) -> Option<ModelKind> {
    match name {
        "Model" | "CachedModel" | "osv" => Some(ModelKind::Model),
        "TransientModel" | "osv_memory" => Some(ModelKind::Transient),
        "AbstractModel" | "osv_abstract" => Some(ModelKind::Abstract),
        _ => None,
    }
}

/// The kind a base gives a class.
#[derive(Clone, Copy)]
struct BaseKind {
    kind: ModelKind,
    /// The kind is that of `BaseModel`, which every ORM base derives from, so Python reads it
    /// after those of all the other bases, however deep a helper class takes it.
    root: bool,
}

/// Whether a base of `class` is `CachedModel`, by its last name as `orm_kind` reads it.
fn on_cached_model(class: &ast::StmtClassDef) -> bool {
    class
        .bases()
        .iter()
        .filter_map(tail_name)
        .any(|name| name == "CachedModel")
}

pub(crate) fn declares_model(class: &ast::StmtClassDef) -> bool {
    class
        .body
        .iter()
        .flat_map(|stmt| match stmt {
            Stmt::Assign(a) => &a.targets[..],
            Stmt::AnnAssign(a) => std::slice::from_ref(&*a.target),
            _ => &[],
        })
        .filter_map(Expr::as_name_expr)
        .any(|t| matches!(t.id.as_str(), "_name" | "_inherit"))
}

fn str_pairs(d: &ast::ExprDict) -> Vec<(String, String)> {
    d.items
        .iter()
        .filter_map(|i| Some((str_lit(i.key.as_ref()?)?.to_owned(), str_lit(&i.value)?.to_owned())))
        .collect()
}

/// The OD114 message for a dependency with an `id` segment: the path up to that segment is the
/// relational field whose change the method means to follow.
fn depends_on_id(path: &str) -> String {
    let field: Vec<&str> = path.split('.').take_while(|segment| *segment != "id").collect();
    let fix = if field.is_empty() {
        "remove it".to_owned()
    } else {
        format!("depend on '{}'", field.join("."))
    };
    format!("'{path}': a compute method cannot depend on 'id', so importing this file raises; {fix}")
}

/// The OD115 message: the field the path starts from is the one whose change Odoo can follow.
fn dotted_name(kind: &str, path: &str) -> String {
    let field = path.split('.').next().unwrap_or_default();
    format!(
        "'{path}': @api.{kind} takes field names of the model, not paths, so Odoo ignores it; name '{field}' instead"
    )
}

/// Whether a class attribute is a call of a name that ends in `Constraint`, `Index` or
/// `UniqueIndex`, as `models.Constraint(...)` and an imported `Index(...)` are.
fn is_table_object(value: &Expr) -> bool {
    value
        .as_call_expr()
        .is_some_and(|c| matches!(tail_name(&c.func), Some("Constraint" | "Index" | "UniqueIndex")))
}

/// Whether a class attribute may hold a method: anything but a field, a table object or plain data.
/// Counting too much costs little, since a typo matches no name the class binds.
fn may_be_method(value: &Expr, known: &FieldClasses) -> bool {
    !is_data(value) && field_call(value, known).is_none() && !is_table_object(value)
}

/// Whether `value` is plain data: a literal, a collection, or a unary or binary operation on such
/// data, as `-1`, `60 * 60` and `[a] + [b]` are. A binary operation needs data on both sides,
/// since the `__radd__` of a name may return anything, a method included.
fn is_data(value: &Expr) -> bool {
    match value {
        Expr::UnaryOp(op) => is_data(&op.operand),
        Expr::BinOp(op) => is_data(&op.left) && is_data(&op.right),
        _ => {
            value.is_literal_expr()
                || matches!(
                    value,
                    Expr::FString(_)
                        | Expr::TString(_)
                        | Expr::List(_)
                        | Expr::Tuple(_)
                        | Expr::Dict(_)
                        | Expr::Set(_)
                        | Expr::ListComp(_)
                        | Expr::SetComp(_)
                        | Expr::DictComp(_)
                        | Expr::Generator(_)
                )
        }
    }
}

/// The query a `SQL()` or an `execute()` call is given, whatever runs it.
fn run_query(call: &ast::ExprCall) -> Option<&Expr> {
    matches!(tail_name(&call.func), Some("SQL" | "execute"))
        .then(|| call.arguments.args.first())
        .flatten()
}

/// The query `call` is given, read through the name it is bound to when the function binds it
/// once.
fn resolved_query<'a>(call: &'a ast::ExprCall, vars: Option<&QueryVars<'a>>) -> Option<&'a Expr> {
    run_query(call).map(|arg| vars.map_or(arg, |v| v.value(arg)))
}

/// The value that fills the first gap of a query given to `call`, as the name of the view it
/// creates does: the first value of an f-string or a `+` when the text after it starts no name,
/// the first value of `%` or `.format()`, or else the first parameter of the call.
fn first_value<'a>(query: &'a Expr, call: &'a ast::ExprCall) -> Option<&'a Expr> {
    match query {
        Expr::FString(_) => whole_value(query),
        Expr::BinOp(b) if b.op == Operator::Add => whole_value(query),
        Expr::BinOp(b) if b.op == Operator::Mod => Some(first_item(&b.right)),
        Expr::Call(c) => match &*c.func {
            Expr::Attribute(a) if a.attr.as_str() == "format" => c.arguments.args.first(),
            _ => None,
        },
        _ => call.arguments.args.get(1).map(first_item),
    }
}

/// A run of the literal text, or a value, of a query that an f-string or a `+` builds.
enum Piece<'a> {
    Text(&'a str),
    Value(&'a Expr),
}

fn pieces<'a>(query: &'a Expr, out: &mut Vec<Piece<'a>>) {
    match query {
        Expr::BinOp(b) if b.op == Operator::Add => {
            pieces(&b.left, out);
            pieces(&b.right, out);
        }
        Expr::FString(f) => {
            for part in f.value.iter() {
                match part {
                    ast::FStringPartRef::Literal(l) => out.push(Piece::Text(&l.value)),
                    ast::FStringPartRef::FString(f) => out.extend(f.elements.iter().map(|e| match e {
                        ast::InterpolatedStringElement::Literal(l) => Piece::Text(&l.value),
                        ast::InterpolatedStringElement::Interpolation(i) => Piece::Value(&i.expression),
                    })),
                }
            }
        }
        _ => out.push(str_lit(query).map_or(Piece::Value(query), Piece::Text)),
    }
}

/// The first value of an f-string or a `+` of a query, when the text after it starts no name, so
/// that a name it starts is that value whole.
fn whole_value(query: &Expr) -> Option<&Expr> {
    let mut all = vec![];
    pieces(query, &mut all);
    let at = all.iter().position(|p| matches!(p, Piece::Value(_)))?;
    let Piece::Value(value) = all[at] else {
        return None;
    };
    let next = all[at + 1..].iter().find(|p| !matches!(p, Piece::Text("")));
    let ends = match next {
        None => true,
        Some(Piece::Text(text)) => !text.starts_with(|c: char| c.is_alphanumeric() || c == '_' || c == '$'),
        Some(Piece::Value(_)) => false,
    };
    ends.then_some(value)
}

fn first_item(values: &Expr) -> &Expr {
    match values {
        Expr::Tuple(t) => t.elts.first().unwrap_or(values),
        _ => values,
    }
}

/// `self._table`, bare or the one argument of a call such as `SQL.identifier()` or `AsIs()`.
fn is_own_table(value: &Expr) -> bool {
    let bare = |e: &Expr| {
        matches!(e, Expr::Attribute(a) if a.attr.as_str() == "_table"
            && matches!(&*a.value, Expr::Name(n) if n.id.as_str() == "self"))
    };
    match value {
        Expr::Call(c) => c.arguments.keywords.is_empty() && matches!(&c.arguments.args[..], [arg] if bare(arg)),
        _ => bare(value),
    }
}

/// The calls under the nodes it visits, those of the functions and lambdas they nest among them.
#[derive(Default)]
pub(crate) struct Calls<'a> {
    pub(crate) calls: Vec<&'a ast::ExprCall>,
}

impl<'a> Visitor<'a> for Calls<'a> {
    fn visit_expr(&mut self, expr: &'a Expr) {
        if let Expr::Call(call) = expr {
            self.calls.push(call);
        }
        visitor::walk_expr(self, expr);
    }
}

/// Whether a field call may set attributes it does not name.
fn hides_options(ftype: &str, call: &ast::ExprCall) -> bool {
    unpacks(call) || (ftype == UNREAD_TYPE && !call.arguments.args.is_empty())
}

/// Whether a call unpacks `*args` or `**kwargs`.
fn unpacks(call: &ast::ExprCall) -> bool {
    call.arguments.args.iter().any(Expr::is_starred_expr) || call.arguments.keywords.iter().any(|k| k.arg.is_none())
}

/// Where a field that may be a Many2many keeps its rows, read as a Many2many whatever the type of
/// its class name. `args` is None when the class maps its positional arguments in its own
/// `__init__`. Odoo names the table itself for a false `relation`, as `None` or `''` (20.0
/// `odoo/orm/fields_relational.py:1320-1329`).
fn rows(call: &ast::ExprCall, args: Option<&[Expr]>) -> RowsTable {
    let given = many2many_arg(call, args, "relation").filter(|r| option_value(r).truth() != Some(false));
    let Some(relation) = given else {
        return comodel_rows(call, args);
    };
    let literal = str_lit(relation).map(|r| Rows::Relation(r.to_owned()));
    RowsTable {
        unread: literal.is_none(),
        table: literal,
    }
}

/// The rows of a Many2many given no `relation`, which Odoo keeps in a table named after the tables
/// of the model and the comodel.
fn comodel_rows(call: &ast::ExprCall, args: Option<&[Expr]>) -> RowsTable {
    let comodel = many2many_arg(call, args, "comodel_name");
    let literal = comodel.and_then(str_lit);
    RowsTable {
        table: literal.map(|c| Rows::Comodel(c.to_owned())),
        unread: (comodel.is_some() && literal.is_none()) || unpacks(call) || args.is_none(),
    }
}

/// The argument a Many2many takes as `name`, by keyword or else by position before any starred
/// argument.
fn many2many_arg<'e>(call: &'e ast::ExprCall, args: Option<&'e [Expr]>, name: &str) -> Option<&'e Expr> {
    keyword(call, name).or_else(|| {
        let at = positional_names("Many2many").iter().position(|n| *n == name)?;
        args?.iter().take_while(|a| !a.is_starred_expr()).nth(at)
    })
}

fn is_delegate(value: &Expr, known: &FieldClasses) -> bool {
    field_call(value, known)
        .and_then(|(_, call)| keyword(call, "delegate"))
        .is_some_and(|d| matches!(d, Expr::BooleanLiteral(b) if b.value))
}

/// Whether the Many2one may delegate in a way `ClassFact::inherits` cannot hold: Odoo reads the truth
/// of `delegate`, which a non-literal value or a `**` unpacking may give, and the comodel of a field
/// of unread type is unknown.
fn may_delegate(value: &Expr, known: &FieldClasses) -> bool {
    let Some(("Many2one" | UNREAD_TYPE, call)) = field_call(value, known) else {
        return false;
    };
    names_delegate(call) || call.arguments.keywords.iter().any(|k| k.arg.is_none())
}

/// The `delegate` keyword limb of `may_delegate`: a `delegate` that is not falsy.
fn names_delegate(call: &ast::ExprCall) -> bool {
    let falsy = |d: &Expr| matches!(option_value(d), OptionValue::Bool(false) | OptionValue::Falsy);
    keyword(call, "delegate").is_some_and(|d| !falsy(d))
}

fn is_api(expr: &Expr, name: &str) -> bool {
    matches!(expr, Expr::Attribute(a) if a.attr.as_str() == name && tail_name(&a.value) == Some("api"))
}

/// Whether a decorator, dotted, hands the method's calls on as they come. Odoo's own keep the
/// arity on 18.0: `api.model` (`odoo/api.py:421`), `api.returns` (`:393`) and `ormcache`
/// (`odoo/tools/cache.py:64`).
fn keeps_arity(decorator: &str) -> bool {
    let (head, last) = decorator.rsplit_once('.').unwrap_or(("", decorator));
    head.rsplit('.').next() == Some("api")
        || matches!(last, "ormcache" | "ormcache_context" | "override")
        || matches!(decorator, "staticmethod" | "classmethod")
}

/// What an ORM method returns to its callers, for the OD119 message.
fn orm_result(method: &str) -> &'static str {
    match method {
        "write" => "True",
        _ => "the new records",
    }
}

/// The method of the class that computes the field, unless it calls super(), whose implementation
/// may assign the field. The last definition in source order wins, and one in an `if`, `for`,
/// `while`, `match`, `try` or `with` block may not run, so the class's method is then unknown.
fn compute_method<'c>(class: &'c ast::StmtClassDef, field: &FieldFact) -> Option<&'c ast::StmtFunctionDef> {
    let Some(OptionValue::Str(name)) = field.option("compute").map(|o| &o.value) else {
        return None;
    };
    let last = module_state::bound(&class.body)
        .into_iter()
        .rev()
        .find(|stmt| matches!(stmt, Stmt::FunctionDef(f) if f.name.as_str() == name))?;
    let func = class
        .body
        .iter()
        .find(|stmt| std::ptr::eq(*stmt, last))?
        .as_function_def_stmt()?;
    (!calls_super(class.name.as_str(), func)).then_some(func)
}

/// Each method a field of the class names as its `option`, with the field.
fn field_methods<'f>(fact: &'f ClassFact, option: &str) -> Vec<(&'f str, &'f str)> {
    fact.fields
        .iter()
        .filter_map(|field| match field.option(option).map(|o| &o.value) {
            Some(OptionValue::Str(method)) => Some((method.as_str(), field.name.as_str())),
            _ => None,
        })
        .collect()
}

/// The methods a class body defines, each with what it and its closures do with cursors.
fn class_methods(class: &ast::StmtClassDef) -> Vec<(&ast::StmtFunctionDef, CursorUse<'_>)> {
    class
        .body
        .iter()
        .filter_map(Stmt::as_function_def_stmt)
        .map(|f| (f, CursorUse::scan_nested(f)))
        .collect()
}

/// The methods the `if`, `for`, `while`, `match`, `try` and `with` blocks of a class body define,
/// each with what it and its closures do with cursors.
fn branch_methods(class: &ast::StmtClassDef) -> Vec<(&ast::StmtFunctionDef, CursorUse<'_>)> {
    let blocks = class.body.iter().filter(|stmt| !stmt.is_function_def_stmt());
    blocks
        .flat_map(|stmt| module_state::bound(std::slice::from_ref(stmt)))
        .filter_map(Stmt::as_function_def_stmt)
        .map(|f| (f, CursorUse::scan_nested(f)))
        .collect()
}

/// The methods of a model class Odoo runs as it sets up the model's table, ahead of the module's
/// data: `init()` and `_auto_init()`, `_init_column()` in the series whose `update_db` calls it,
/// and the `init_storage` methods its fields name from 20.0. An unknown series reads neither of the
/// last two, as which one runs depends on the series.
fn setup_roots(fact: Option<&ClassFact>, series: Option<Series>) -> Vec<&str> {
    let mut roots = vec!["init", "_auto_init"];
    if series.is_some_and(|s| (INIT_COLUMN_START..INIT_STORAGE_START).contains(&s)) {
        roots.push("_init_column");
    }
    if let Some(fact) = fact.filter(|_| series.is_some_and(|s| s >= INIT_STORAGE_START)) {
        roots.extend(
            field_methods(fact, "init_storage")
                .into_iter()
                .map(|(method, _)| method),
        );
    }
    roots
}

/// The names of `roots` and of every method of the class they call on `self`, directly or through
/// one another.
fn setup_methods<'ast>(
    methods: &[(&'ast ast::StmtFunctionDef, CursorUse<'ast>)],
    roots: &[&str],
) -> FxHashSet<&'ast str> {
    let mut found: FxHashSet<&str> = FxHashSet::default();
    let mut pending: Vec<&str> = roots.to_vec();
    while let Some(name) = pending.pop() {
        for (func, uses) in methods.iter().filter(|(f, _)| f.name.as_str() == name) {
            if found.insert(func.name.as_str()) {
                pending.extend(&uses.own_methods);
            }
        }
    }
    found
}

/// The table of the model a class defines or extends, unless the `_table` read is no literal. One
/// that `ClassFact::table_hidden` leaves in doubt still counts.
fn model_table(fact: &ClassFact) -> Option<String> {
    match &fact.table {
        Some(OptionValue::Str(table)) => Some(table.clone()),
        Some(_) => None,
        None => Some(fact.model.replace('.', "_")),
    }
}

/// Methods that write while no record of the table can be cached: those Odoo runs when it sets up
/// tables and reflects them in `ir.model`, its `@api.autovacuum` jobs, and the `init_storage`
/// methods `storage` names.
fn cache_free(func: &ast::StmtFunctionDef, storage: &[(&str, &str)]) -> bool {
    let name = func.name.as_str();
    matches!(name, "init" | "_auto_init" | "_init_column")
        || name.starts_with("_reflect_")
        || storage.iter().any(|(method, _)| *method == name)
        || func.decorator_list.iter().any(|d| is_api(&d.expression, "autovacuum"))
}

/// Whether a write stores, in the model's own table, only the columns of `fields`, those whose
/// `inverse` the method is: the values the cache already holds.
fn stores_inverse(write: &Write, table: Option<&str>, fields: &[&str]) -> bool {
    !fields.is_empty()
        && table == Some(write.table.as_str())
        && write
            .columns
            .as_ref()
            .is_some_and(|columns| columns.iter().all(|c| fields.contains(&c.as_str())))
}

/// The first series whose `assertRaises` runs its block under `cr.savepoint()`, which flushes on
/// entry and clears the cache when the block raises (18.0 `odoo/tests/common.py:485-512` and
/// `odoo/sql_db.py:123-135`; commit 1595c0ee27c7, first in saas~14.5). Before it, the block only
/// clears the cache on failure, and 13.0 and 14.0 restore the pending writes after that.
const RAISES_SAVEPOINT: Series = Series { major: 14, minor: 5 };

/// The first series whose `assertRaisesRegex` takes the same savepoint (20.0
/// `odoo/tests/common.py:790-827`; commit de59def4deeb, first in saas~19.1). Before it, unittest's
/// own `assertRaisesRegex` runs, and it knows no cursor.
const REGEX_SAVEPOINT: Series = Series { major: 19, minor: 1 };

/// Whether Odoo rolls back the write, with the cache, when the assertion around it passes.
fn rolled_back(write: &Write, series: Option<Series>) -> bool {
    let since = match write.expected {
        Some(Expected::Raises) => RAISES_SAVEPOINT,
        Some(Expected::RaisesRegex) => REGEX_SAVEPOINT,
        None => return false,
    };
    series.is_some_and(|s| s >= since)
}

/// Whether a write may leave values in the cache stale: it sets no column the method adds, nor
/// only the columns its inverse stores, and no assertion rolls it back.
fn leaves_stale(uses: &CursorUse, write: &Write, table: Option<&str>, fields: &[&str], series: Option<Series>) -> bool {
    !uses.adds_columns_of(write) && !stores_inverse(write, table, fields) && !rolled_back(write, series)
}

/// What the visitor held before it entered a function, which it restores once it leaves.
struct FunctionState<'ast> {
    outermost: bool,
    names: FxHashMap<&'ast str, Held>,
    in_view_maker: bool,
    before_data: bool,
    in_user_setter: bool,
    in_sudo: bool,
    change_check: Option<ChangeCheck<'ast>>,
    skip: usize,
}

/// A class of a file that does not parse, as far as its tokens name its model.
struct UnreadClass {
    fact: ClassFact,
    naming: Naming,
    /// How many blocks enclose the `class` statement.
    depth: usize,
    /// What `built_name_start` reads of an `_inherit` the class hides, which leaves a class without
    /// `_name` as unnamed as a built `_name` does.
    inherit_start: Option<String>,
    /// The last `=` to `_inherit` holds a value the scan does not read. An augmented `_inherit`
    /// hides what it lists too but builds no name, so only this marks the module as building model
    /// names at runtime and keeps `inherit_start`.
    inherit_hidden: bool,
    may_reach_orm: bool,
}

/// What the header of a class of a file that does not parse says, as `class_fact` reads it.
struct UnreadHeader {
    kind: Option<BaseKind>,
    /// `PyVisitor::orm_base` holds.
    proven: bool,
    cached: bool,
    own_body_names: bool,
    file_model_base: bool,
    may_reach_orm: bool,
}

/// A file that does not parse, walked over its tokens. Each assignment to a `NAMING_ATTRS` name
/// parses alone, so it reads as the class body of a file that parses does. It parses in place in the file,
/// as `PyVisitor` hands every offset to a `Locator` of the file, which panics inside a character.
struct UnreadFile<'s, 'a, 'ast> {
    src: &'s str,
    visitor: PyVisitor<'a, 'ast>,
    depth: usize,
    /// The classes whose block is open, by their place in `classes`.
    open: Vec<usize>,
    classes: Vec<UnreadClass>,
    /// How many blocks enclose each `def` whose block is open.
    defs: Vec<usize>,
    /// Whether the walk reads only the imports outside any class or function, for
    /// `PyVisitor::module_orm_names`, ahead of the walk that reads the classes.
    imports_only: bool,
    /// The end of the last line a compound statement holds its body on, which that statement reads.
    inline_end: TextSize,
}

impl UnreadFile<'_, '_, '_> {
    fn read(&mut self) {
        let parsed = parse_unchecked(self.src, Mode::Module.into());
        let tokens = parsed.tokens();
        self.imports_only = true;
        self.walk(tokens);
        self.visitor.module_orm_names = std::mem::take(&mut self.visitor.orm_names);
        self.imports_only = false;
        self.depth = 0;
        self.defs.clear();
        self.inline_end = TextSize::default();
        self.walk(tokens);
    }

    fn walk(&mut self, tokens: &[Token]) {
        let mut starts = true;
        for (i, token) in tokens.iter().enumerate() {
            match token.kind() {
                TokenKind::NonLogicalNewline | TokenKind::Comment => continue,
                // An indent that mixes tabs and spaces, which Python 2 accepts, lexes as this token.
                TokenKind::Unknown if starts => continue,
                TokenKind::Indent => self.depth += 1,
                TokenKind::Dedent => self.dedent(),
                _ if starts => self.statement(&tokens[i..]),
                _ => {}
            }
            starts = opens_statement(token.kind());
        }
    }

    fn dedent(&mut self) {
        self.depth = self.depth.saturating_sub(1);
        let classes = &self.classes;
        let depth = self.depth;
        self.open.retain(|&at| classes[at].depth < depth);
        self.defs.retain(|&def| def < depth);
    }

    /// Opens a class, which takes the kind of its header as a parsed class does. A body on the
    /// header line opens no block, so each of its statements is read here, through `member`, as a
    /// statement of the class body.
    fn class(&mut self, tokens: &[Token]) {
        let [_, name, ..] = tokens else {
            return;
        };
        // A class in a function is taken to run once the module has, so every import of the module
        // proves its bases, as for a parsed class.
        let in_def = !self.defs.is_empty();
        if in_def {
            self.visitor.swap_orm_names();
        }
        let header = self.header(tokens);
        if in_def {
            self.visitor.swap_orm_names();
        }
        let class_name = self.src[name.range()].to_owned();
        self.visitor.record_kind(None, &class_name, header.kind, header.proven);
        let at = self.classes.len();
        self.classes.push(UnreadClass {
            fact: ClassFact {
                kind: header.kind.map_or(ModelKind::Model, |k| k.kind),
                on_model_base: header.kind.is_some(),
                cached: header.cached,
                ..ClassFact::new(self.visitor.loc.pos(name.start()), class_name)
            },
            naming: Naming {
                own_body_names: header.own_body_names,
                file_model_base: header.file_model_base,
                ..Naming::default()
            },
            depth: self.depth,
            inherit_start: None,
            inherit_hidden: false,
            may_reach_orm: header.may_reach_orm,
        });
        if opens_block(tokens) {
            self.open.push(at);
        } else {
            for start in inline_starts(tokens) {
                self.member(at, &tokens[start..]);
            }
        }
    }

    /// What the header of a `class` statement, from its first token, says once it parses alone,
    /// which also joins the class to `naming_bases` as `class_fact` does. A header that does not
    /// parse proves no kind and may reach the ORM.
    fn header(&mut self, tokens: &[Token]) -> UnreadHeader {
        let colon = tokens.iter().find(|t| t.kind() == TokenKind::Colon);
        let header =
            colon.map(|colon| format!("{}: pass", &self.src[TextRange::new(tokens[0].start(), colon.start())]));
        let parsed = header.and_then(|header| parse_module(&header).ok());
        let Some(Stmt::ClassDef(class)) = parsed.as_ref().and_then(|parsed| parsed.suite().first()) else {
            return UnreadHeader {
                kind: None,
                proven: false,
                cached: false,
                own_body_names: false,
                file_model_base: false,
                may_reach_orm: true,
            };
        };
        self.visitor.join_naming_bases(class);
        let kind = self.visitor.model_kind(class);
        UnreadHeader {
            kind,
            proven: self.visitor.orm_base(class),
            cached: on_cached_model(class),
            own_body_names: self.visitor.own_body_names(class, kind.is_some()),
            file_model_base: self.visitor.file_model_base(class),
            may_reach_orm: may_reach_orm(class),
        }
    }

    fn statement(&mut self, tokens: &[Token]) {
        if tokens[0].start() < self.inline_end {
            return;
        }
        let opens = opens_block(tokens);
        if self.opens_scope(tokens) {
            self.defs.extend(opens.then_some(self.depth));
        } else if tokens[0].kind() == TokenKind::Class {
            self.class(tokens);
        } else if self.open.is_empty() {
            self.import(tokens);
        } else {
            self.attribute(tokens);
        }
        if starts_compound(tokens[0].kind()) && !opens {
            let end = tokens
                .iter()
                .find(|t| matches!(t.kind(), TokenKind::Newline | TokenKind::EndOfFile));
            self.inline_end = end.map_or(self.inline_end, Ranged::start);
        }
    }

    /// Whether the statement `tokens` starts is a `def`, or a `class` on the walk that reads only
    /// imports, whose block `defs` keeps.
    fn opens_scope(&self, tokens: &[Token]) -> bool {
        starts_def(tokens) || (self.imports_only && tokens[0].kind() == TokenKind::Class)
    }

    /// Reads the imports `ModuleImports` would give `PyVisitor` of a file that parses, at the
    /// point a parsed walk reaches them: outside any class or function, alone or in the body a
    /// one-line compound statement or `case` holds on its header line.
    fn import(&mut self, tokens: &[Token]) {
        if !self.defs.is_empty() {
            return;
        }
        let kind = tokens[0].kind();
        if (starts_compound(kind) || kind == TokenKind::Case) && !opens_block(tokens) {
            for start in inline_starts(tokens) {
                self.import_statement(&tokens[start..]);
            }
        } else {
            self.import_statement(tokens);
        }
    }

    /// Reads an import from its first token, which parses alone up to its end, for the names it
    /// binds from `ORM_PACKAGES`.
    fn import_statement(&mut self, tokens: &[Token]) {
        if !matches!(tokens[0].kind(), TokenKind::Import | TokenKind::From) {
            return;
        }
        let Some(end) = tokens.iter().find(|t| ends_statement(t.kind())) else {
            return;
        };
        let Ok(parsed) = parse_module(&self.src[TextRange::new(tokens[0].start(), end.start())]) else {
            return;
        };
        let top: Vec<&Stmt> = parsed.suite().iter().collect();
        self.visitor.orm_names.extend(orm_names(&top));
    }

    /// Reads a statement of the innermost class whose block holds it, unless one of its methods
    /// does. Odoo reads only what the class body binds at its end, so a naming binding that a
    /// deeper block makes hides the name, or the table when it binds `_table`.
    fn attribute(&mut self, tokens: &[Token]) {
        let Some(at) = self
            .open
            .iter()
            .rev()
            .copied()
            .find(|&at| self.classes[at].depth < self.depth)
        else {
            return;
        };
        let depth = self.classes[at].depth;
        if self.defs.iter().any(|&def| def > depth && def < self.depth) {
            return;
        }
        if self.depth == depth + 1 {
            self.member(at, tokens);
        } else {
            self.classes[at].naming.hidden |= binds_naming_statement(self.src, tokens);
        }
    }

    /// Reads a statement the body of the class at `at` holds directly. A naming binding the chain
    /// reader does not take hides the name, or the table when it binds `_table`: by the header of a
    /// compound statement or the body it holds, by `del`, or by an augmented assignment, which
    /// `augmented` reads.
    fn member(&mut self, at: usize, tokens: &[Token]) {
        let read = !starts_compound(tokens[0].kind()) && self.chain(at, tokens);
        let hidden = if read {
            HiddenNaming::default()
        } else {
            binds_naming_statement(self.src, tokens)
        };
        if hidden.any() {
            self.classes[at].naming.hidden |= hidden;
            self.augmented(at, tokens);
        }
    }

    /// Reads `_name` or `_inherit` of the class at `at` augmented, as by `+=`, the way
    /// `PyVisitor::augmented_naming` does, through any parentheses around the target.
    fn augmented(&mut self, at: usize, tokens: &[Token]) {
        let Some(end) = tokens.iter().find(|t| ends_statement(t.kind())) else {
            return;
        };
        let line: Vec<&Token> = tokens
            .iter()
            .filter(|t| !t.kind().is_trivia())
            .take_while(|t| !ends_statement(t.kind()))
            .collect();
        let op = target_len(&line, |kind| kind.as_augmented_assign_operator().is_some());
        let Some(name) = line.get(op).and_then(|op| self.augmented_name(line[0], op)) else {
            return;
        };
        let range = TextRange::new(line.get(op + 1).map_or(end.start(), |t| t.start()), end.start());
        let parsed = parse_expression_range(self.src, range);
        let unparsed = hidden_value(range);
        let value = parsed.as_ref().map_or(&unparsed, |parsed| parsed.expr());
        let class = &mut self.classes[at];
        let added = line[op].kind() == TokenKind::PlusEqual;
        self.visitor
            .augmented_attr(&name, value, added, &mut class.fact, &mut class.naming);
    }

    /// The name an augmented assignment from `first` to its operator `op` binds, if it binds one.
    fn augmented_name(&self, first: &Token, op: &Token) -> Option<String> {
        op.kind().as_augmented_assign_operator()?;
        let target = parse_expression_range(self.src, TextRange::new(first.start(), op.start())).ok()?;
        target.expr().as_name_expr().map(|n| n.id.to_string())
    }

    /// Reads an assignment, `a = b = value` or `a: T = value`, of the class at `at`, as the parsed
    /// path reads its targets: a `NAMING_ATTRS` name alone, or annotated as the only target, takes
    /// the value, and a target of another form that binds a `NAMING_BINDINGS` name whole hides the
    /// name, or the table for `_table`. Whether the statement assigns at all.
    fn chain(&mut self, at: usize, tokens: &[Token]) -> bool {
        let line: Vec<&Token> = tokens
            .iter()
            .filter(|t| !t.kind().is_trivia())
            .take_while(|t| !ends_statement(t.kind()))
            .collect();
        let parts = chain_parts(&line);
        let Some((value, targets @ [_, ..])) = parts.split_last() else {
            return false;
        };
        let Some(end) = tokens.iter().find(|t| ends_statement(t.kind())) else {
            return false;
        };
        let mut names = vec![];
        let mut hidden = HiddenNaming::default();
        for target in targets {
            match target_name(target, targets.len() == 1) {
                Some(name) => names.extend(NAMING_ATTRS.contains(&&self.src[name.range()]).then_some(name.range())),
                None => hidden |= target_binds_naming(self.src, target),
            }
        }
        self.read_chain(at, names, value, end);
        // After `read_chain`, which reads a plain `=` again, as `PyVisitor::class_fact` does.
        self.classes[at].naming.hidden |= hidden;
        true
    }

    /// Reads `value`, up to `end`, into each of `names` of the class at `at`.
    fn read_chain(&mut self, at: usize, names: Vec<TextRange>, value: &[&Token], end: &Token) {
        if names.is_empty() {
            return;
        }
        let range = TextRange::new(value.first().map_or(end.start(), |t| t.start()), end.start());
        let parsed = parse_expression_range(self.src, range);
        let unparsed = hidden_value(range);
        let value = parsed.as_ref().map_or(&unparsed, |parsed| parsed.expr());
        for target in names {
            if let Ok(target) = parse_expression_range(self.src, target) {
                self.assignment(at, target.expr(), value);
            }
        }
    }

    fn assignment(&mut self, at: usize, target: &Expr, value: &Expr) {
        let class = &mut self.classes[at];
        let visitor = &mut self.visitor;
        visitor.class_attrs(std::slice::from_ref(target), value, &mut class.fact, &mut class.naming);
        if target.as_name_expr().is_some_and(|n| n.id.as_str() == "_inherit") {
            class.inherit_hidden = class.fact.inherit_unknown;
            if class.inherit_hidden {
                class.inherit_start = built_name_start(value);
            }
        }
    }

    /// The facts of the file: only what a class names survives, so nothing that reads a class's body
    /// takes the class for whole.
    fn into_facts(self) -> PyFacts {
        let mut visitor = self.visitor;
        for mut class in self.classes {
            // `_name` settles the model whatever `_inherit` hides, in either order in the class.
            if class.inherit_hidden && !class.naming.named {
                visitor.facts.dynamic_models = true;
                class.naming.built_start = class.inherit_start;
            }
            if let Some(fact) = visitor.named_model(class.fact, class.naming, class.may_reach_orm) {
                visitor.facts.classes.push(ClassFact {
                    inherit: vec![],
                    inherit_unknown: true,
                    unread: true,
                    attrs: vec![],
                    ..fact
                });
            }
        }
        visitor.facts
    }
}

/// The class attributes a file that does not parse is read for: the two that name a model, the one
/// that keeps a class out of the registry, and the one that spells the ids of its fields before
/// saas~11.2.
const NAMING_ATTRS: [&str; 4] = ["_name", "_inherit", "_register", "_table"];

/// A name in place of a value that does not parse, as both hide what they hold.
fn hidden_value(range: TextRange) -> Expr {
    Expr::Name(ast::ExprName {
        node_index: ast::AtomicNodeIndex::NONE,
        range,
        id: ast::name::Name::new_static("unparsed"),
        ctx: ast::ExprContext::Load,
    })
}

/// The parts of a simple statement split at each `=` outside brackets: its targets, then its
/// value. A `lambda` ends the split, as its defaults spell `=` too.
fn chain_parts<'l, 't>(line: &'l [&'t Token]) -> Vec<&'l [&'t Token]> {
    let mut parts = vec![];
    let mut start = 0;
    let mut nesting = 0isize;
    for (at, token) in line.iter().enumerate() {
        match token.kind() {
            TokenKind::Lambda => break,
            TokenKind::Equal if nesting == 0 => {
                parts.push(&line[start..at]);
                start = at + 1;
            }
            kind => nesting += bracket_step(kind),
        }
    }
    parts.push(&line[start..]);
    parts
}

/// The name a target of an assignment binds as the parsed path reads it: one name, or one name
/// with an annotation when it is the only target.
fn target_name<'t>(target: &[&'t Token], alone: bool) -> Option<&'t Token> {
    let name = match target {
        [name] => name,
        [name, colon, ..] if alone && colon.kind() == TokenKind::Colon => name,
        _ => return None,
    };
    (name.kind() == TokenKind::Identifier).then_some(*name)
}

/// The `NAMING_BINDINGS` names a target binds whole, alone or in a tuple or list, rather than an
/// item or an attribute of them. An annotation binds nothing, so the scan stops at its colon.
fn target_binds_naming(src: &str, target: &[&Token]) -> HiddenNaming {
    let mut nesting = 0isize;
    let end = target.iter().position(|t| {
        nesting += bracket_step(t.kind());
        nesting == 0 && t.kind() == TokenKind::Colon
    });
    let target = &target[..end.unwrap_or(target.len())];
    let mut groups = vec![];
    let mut hidden = HiddenNaming::default();
    for at in 0..target.len() {
        let prev = at.checked_sub(1).map(|prev| target[prev].kind());
        step_groups(&mut groups, target[at].kind(), prev);
        if !groups.contains(&false) {
            hidden |= names_whole(src, target, at);
        }
    }
    hidden
}

/// Whether the token after one of `kind` starts a statement.
pub(crate) fn opens_statement(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Indent | TokenKind::Dedent | TokenKind::Newline | TokenKind::Semi
    )
}

/// Whether a token of `kind` ends a simple statement.
fn ends_statement(kind: TokenKind) -> bool {
    matches!(kind, TokenKind::Newline | TokenKind::Semi | TokenKind::EndOfFile)
}

/// Whether a statement, from its first token, is a `def` or an `async def`.
fn starts_def(tokens: &[Token]) -> bool {
    match tokens {
        [first, ..] if first.kind() == TokenKind::Def => true,
        [first, second, ..] => first.kind() == TokenKind::Async && second.kind() == TokenKind::Def,
        _ => false,
    }
}

/// Whether a compound statement, from its first token, ends its line with the colon of its
/// header, so that an indented block holds its body.
fn opens_block(tokens: &[Token]) -> bool {
    let line = tokens
        .iter()
        .filter(|t| !t.kind().is_trivia())
        .take_while(|t| t.kind() != TokenKind::Newline);
    line.last().is_some_and(|t| t.kind() == TokenKind::Colon)
}

/// Whether a statement starting with a token of `kind` is compound, so that a colon ends its header.
fn starts_compound(kind: TokenKind) -> bool {
    use TokenKind as K;
    matches!(
        kind,
        K::Async
            | K::Class
            | K::Def
            | K::Elif
            | K::Else
            | K::Except
            | K::Finally
            | K::For
            | K::If
            | K::Try
            | K::While
            | K::With
    )
}

/// The `NAMING_BINDINGS` names a statement binds by its targets or, when compound, by those of its
/// header or of a statement of the body it holds on its header line.
fn binds_naming_statement(src: &str, tokens: &[Token]) -> HiddenNaming {
    if !starts_compound(tokens[0].kind()) {
        return binds_naming_simple(src, tokens);
    }
    let end = header_colon(tokens).unwrap_or_else(|| line_end(tokens));
    let header: Vec<&Token> = tokens[..end].iter().filter(|t| !t.kind().is_trivia()).collect();
    let targets = for_target(&header).into_iter().chain(as_targets(&header));
    let inline = inline_starts(tokens)
        .into_iter()
        .map(|at| binds_naming_simple(src, &tokens[at..]));
    targets
        .map(|target| target_binds_naming(src, target))
        .chain(inline)
        .collect()
}

/// The `NAMING_BINDINGS` names a simple statement binds by the targets it assigns or deletes.
fn binds_naming_simple(src: &str, tokens: &[Token]) -> HiddenNaming {
    let line: Vec<&Token> = tokens
        .iter()
        .filter(|t| !t.kind().is_trivia())
        .take_while(|t| !ends_statement(t.kind()))
        .collect();
    match line.split_first() {
        Some((del, targets)) if del.kind() == TokenKind::Del => target_binds_naming(src, targets),
        _ => binds_naming_tokens(src, tokens),
    }
}

/// The target of a `for` or `async for` header, between `for` and its `in`.
fn for_target<'h, 't>(header: &'h [&'t Token]) -> Option<&'h [&'t Token]> {
    let start = match header {
        [first, ..] if first.kind() == TokenKind::For => 1,
        [first, second, ..] if first.kind() == TokenKind::Async && second.kind() == TokenKind::For => 2,
        _ => return None,
    };
    let rest = &header[start..];
    Some(&rest[..target_len(rest, |kind| kind == TokenKind::In)])
}

/// The target after each `as` of a `with` or `except` header, up to the `,` or `:` that ends it, or
/// the bracket that closes the items it stands in.
fn as_targets<'h, 't>(header: &'h [&'t Token]) -> Vec<&'h [&'t Token]> {
    let starts = (1..=header.len()).filter(|&at| header[at - 1].kind() == TokenKind::As);
    starts
        .map(|start| {
            let rest = &header[start..];
            &rest[..target_len(rest, |kind| matches!(kind, TokenKind::Comma | TokenKind::Colon))]
        })
        .collect()
}

/// How many tokens a target spans: up to a closing bracket it does not open, or a token `ends`
/// takes outside brackets.
fn target_len(tokens: &[&Token], ends: fn(TokenKind) -> bool) -> usize {
    let mut nesting = 0isize;
    tokens
        .iter()
        .position(|t| {
            nesting += bracket_step(t.kind());
            nesting < 0 || (nesting == 0 && ends(t.kind()))
        })
        .unwrap_or(tokens.len())
}

/// Where the logical line of a statement, from its first token, ends.
fn line_end(tokens: &[Token]) -> usize {
    tokens
        .iter()
        .position(|t| matches!(t.kind(), TokenKind::Newline | TokenKind::EndOfFile))
        .unwrap_or(tokens.len())
}

/// The colon that ends the header of a compound statement, from its first token, on its line.
fn header_colon(tokens: &[Token]) -> Option<usize> {
    let mut nesting = 0usize;
    tokens[..line_end(tokens)].iter().position(|t| {
        nesting = nesting.saturating_add_signed(bracket_step(t.kind()));
        nesting == 0 && t.kind() == TokenKind::Colon
    })
}

/// Where each statement of the body a compound statement, from its first token, holds on its
/// header line starts: after the colon that ends the header, then after each `;`.
fn inline_starts(tokens: &[Token]) -> Vec<usize> {
    let Some(colon) = header_colon(tokens) else {
        return vec![];
    };
    (colon + 1..line_end(tokens))
        .filter(|&at| at == colon + 1 || tokens[at - 1].kind() == TokenKind::Semi)
        .collect()
}

/// The `NAMING_BINDINGS` names the targets of a statement, each before an `=` or an augmented
/// operator outside brackets, bind whole, alone or in a tuple or list, rather than an item or an
/// attribute of them. A `lambda` ends them, as its defaults spell `=` too.
fn binds_naming_tokens(src: &str, tokens: &[Token]) -> HiddenNaming {
    let line: Vec<&Token> = tokens
        .iter()
        .filter(|t| !t.kind().is_trivia())
        .take_while(|t| !ends_statement(t.kind()) && t.kind() != TokenKind::Lambda)
        .collect();
    // Whether each open bracket groups targets, rather than subscripting or calling.
    let mut groups = vec![];
    let mut bound = HiddenNaming::default();
    // What the part since the last `=` names, a target only once an `=` or an operator follows.
    let mut part = HiddenNaming::default();
    for (at, token) in line.iter().enumerate() {
        let kind = token.kind();
        step_groups(&mut groups, kind, at.checked_sub(1).map(|prev| line[prev].kind()));
        if !groups.contains(&false) {
            part |= names_whole(src, &line, at);
        }
        if groups.is_empty() && kind.as_augmented_assign_operator().is_some() {
            return bound | part;
        }
        if groups.is_empty() && kind == TokenKind::Equal {
            bound |= std::mem::take(&mut part);
        }
    }
    bound
}

/// Moves the brackets open in the targets of a statement past a token of `kind` after one of
/// `prev`. A bracket groups targets unless it follows a value it subscripts or calls; a brace never
/// does.
fn step_groups(groups: &mut Vec<bool>, kind: TokenKind, prev: Option<TokenKind>) {
    match kind {
        TokenKind::Lpar | TokenKind::Lsqb => groups.push(!prev.is_some_and(ends_value)),
        TokenKind::Lbrace => groups.push(false),
        TokenKind::Rpar | TokenKind::Rsqb | TokenKind::Rbrace => {
            groups.pop();
        }
        _ => {}
    }
}

/// Whether a token of `kind` may end a value, so that a bracket after it subscripts or calls it.
fn ends_value(kind: TokenKind) -> bool {
    use TokenKind as K;
    matches!(
        kind,
        K::Case
            | K::Complex
            | K::FStringEnd
            | K::Float
            | K::Identifier
            | K::Int
            | K::Match
            | K::Rbrace
            | K::Rpar
            | K::Rsqb
            | K::String
            | K::TStringEnd
            | K::Type
    )
}

/// The `NAMING_BINDINGS` name the token at `at` is, when it stands whole: not an attribute of a
/// value, and not a value whose attribute, item or call follows.
fn names_whole(src: &str, line: &[&Token], at: usize) -> HiddenNaming {
    let kind = |at: Option<usize>| at.and_then(|at| line.get(at)).map(|t| t.kind());
    let whole = line[at].kind() == TokenKind::Identifier
        && kind(at.checked_sub(1)) != Some(TokenKind::Dot)
        && !matches!(
            kind(Some(at + 1)),
            Some(TokenKind::Dot | TokenKind::Lsqb | TokenKind::Lpar)
        );
    if whole {
        HiddenNaming::of(&src[line[at].range()])
    } else {
        HiddenNaming::default()
    }
}

/// How far a token moves the bracket nesting.
fn bracket_step(kind: TokenKind) -> isize {
    match kind {
        TokenKind::Lpar | TokenKind::Lsqb | TokenKind::Lbrace => 1,
        TokenKind::Rpar | TokenKind::Rsqb | TokenKind::Rbrace => -1,
        _ => 0,
    }
}

/// What the tokens of a file that does not parse say of its models, so that rules stay silent on
/// those and only those. A name they hide may be any, as for a parsed class that builds it.
fn unread_facts(src: &str, visitor: PyVisitor<'_, '_>) -> PyFacts {
    let mut file = UnreadFile {
        src,
        visitor,
        depth: 0,
        open: vec![],
        classes: vec![],
        defs: vec![],
        imports_only: false,
        inline_end: TextSize::default(),
    };
    file.read();
    file.into_facts()
}

/// The facts of a Python file Python stops reading at `pos`, as it is not UTF-8 and no coding
/// comment names another encoding: what the tokens of `lossy`, its text with each byte that is not
/// UTF-8 replaced, say of its models.
pub fn undecoded(lossy: &str, pos: Pos, series: Option<Series>, taint: &TaintTable) -> PyFacts {
    let loc = Locator::new(lossy);
    let known = FieldClasses::default();
    let mut visitor = PyVisitor::new(&loc, series, &known, taint, Scope::default(), &[]);
    let message = "the file is not UTF-8, and no coding comment names another encoding";
    visitor.facts.diags.push(RawDiag::new("OD000", pos, message));
    unread_facts(lossy, visitor)
}

/// The facts of a Python file of a module of `series`, which names a class without `_name`.
#[cfg(test)]
pub fn analyze(src: &str, series: Option<Series>) -> PyFacts {
    analyze_with(
        src,
        series,
        &FieldClasses::default(),
        &TaintTable::default(),
        Scope::default(),
    )
}

/// The facts of a Python file of a module of `series`, reading a call of a class of `known` as a
/// field, following data by the rows of `taint` as well as the built-in ones, and reading a route
/// with what it inherits from the controllers of `scope`. Only a stage script at `scope.rel` gets
/// its `migrate` read, as Odoo reads it of no other file.
pub fn analyze_with(
    src: &str,
    series: Option<Series>,
    known: &FieldClasses,
    taint: &TaintTable,
    scope: Scope,
) -> PyFacts {
    let stage = module_state::stage_script(scope.rel).is_some();
    let loc = Locator::new(src);
    let parsed = match async_names::parse(src, series) {
        Ok(parsed) => parsed,
        Err(e) => {
            let mut visitor = PyVisitor::new(&loc, series, known, taint, scope, &[]);
            let error = if python2::runs_on(series) {
                python2::remaining_error(src, series)
            } else {
                Some((loc.pos(e.location.start()), e.error.to_string()))
            };
            match error {
                Some((pos, message)) => visitor.facts.diags.push(RawDiag::new("OD000", pos, message)),
                None => visitor.facts.python2 = Some(loc.pos(e.location.start())),
            }
            return unread_facts(src, visitor);
        }
    };
    let body = &parsed.module.body;
    let mut v = PyVisitor::new(&loc, series, known, taint, scope, body);
    v.facts.controllers = routing::controllers(body, &loc);
    v.facts.inherits_routes = routing::inherits_routes(&v.facts.controllers);
    v.visit_body(body);
    let renames = std::mem::take(&mut v.method_renames);
    withhold_overridden(src, body, &mut v.facts, renames);
    v.facts.api_import_removal = drop_api_import(src, body, &parsed.tokens, &mut v.facts.diags, &v.removed_multis);
    let (patches, diags) = module_state::check(body, &loc);
    v.facts.import_patches = patches;
    v.facts.diags.extend(diags);
    v.facts.diags.extend(class_body_supers(body, &loc));
    if stage {
        v.facts.migrate = module_state::migrate(body, &loc);
    }
    v.facts.imports = Some(imports::file_imports(body, &loc));
    // Python 2 reads string literals as bytes, which the export decodes as it sees fit.
    if !python2::runs_on(series) {
        v.facts.messages = messages::extract(&parsed, &loc, series);
        v.facts.extracted = true;
    }
    v.facts
}

/// The methods whose OD125 and OD126 fixes rename them. A call on a receiver of unknown class may
/// reach an override of one in any class, which the new name would skip.
pub(crate) const RENAMED_METHODS: [&str; 6] = [
    "flush",
    "invalidate_cache",
    "refresh",
    "check_access_rule",
    "check_access_rights",
    "user_has_groups",
];

/// The methods of `RENAMED_METHODS` that `text` spells as a whole word, the only ones its code can
/// bind but by a name it builds.
pub(crate) fn spelled_renames(text: &str) -> Vec<&'static str> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let spells = |method: &str| {
        text.match_indices(method).any(|(at, _)| {
            !text[..at].chars().next_back().is_some_and(word)
                && !text[at + method.len()..].chars().next().is_some_and(word)
        })
    };
    RENAMED_METHODS.into_iter().filter(|m| spells(m)).collect()
}

/// The method of `RENAMED_METHODS` that a row's call names.
fn renamed_from(kind: Kind) -> Option<&'static str> {
    match kind {
        Kind::Method(m) | Kind::RecordsetMethod(m) => RENAMED_METHODS.iter().copied().find(|r| *r == m),
        _ => None,
    }
}

/// Drops the fixes of `renames` whose method the file binds, and records the others, with the
/// methods the file binds, for `lib.rs` to check against the other files of the scan.
fn withhold_overridden(src: &str, body: &[Stmt], facts: &mut PyFacts, renames: Vec<(usize, &'static str, Edit)>) {
    let mut bound = RenamedBindings::default();
    bound.visit_body(body);
    if bound.built_name {
        for method in spelled_renames(src) {
            bound.bind(method);
        }
    }
    for (i, method, edit) in renames {
        if bound.names.contains(&method) {
            facts.diags[i].fix = None;
        } else {
            facts.method_renames.push((method, edit));
        }
    }
    facts.renamed_definitions = bound.names;
}

/// The methods of `RENAMED_METHODS` that the file binds where a call may reach them: in the body
/// of a class or a block there, nested classes included, by anything that binds a name there, or
/// anywhere as an attribute, by an assignment or `setattr()`, which may replace a method of every
/// model.
#[derive(Default)]
struct RenamedBindings {
    names: Vec<&'static str>,
    in_class: bool,
    /// A `setattr()` takes a name that is not a string literal, which may be any name the file spells.
    built_name: bool,
}

impl RenamedBindings {
    fn bind(&mut self, name: &str) {
        if let Some(method) = RENAMED_METHODS.iter().find(|m| **m == name)
            && !self.names.contains(method)
        {
            self.names.push(method);
        }
    }
}

impl<'a> Visitor<'a> for RenamedBindings {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        if self.in_class {
            for method in RENAMED_METHODS {
                if module_state::binds(stmt, method) {
                    self.bind(method);
                }
            }
        }
        let in_class = self.in_class;
        match stmt {
            Stmt::ClassDef(_) => self.in_class = true,
            Stmt::FunctionDef(_) => self.in_class = false,
            _ => {}
        }
        visitor::walk_stmt(self, stmt);
        self.in_class = in_class;
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Attribute(a) if a.ctx.is_store() => self.bind(a.attr.as_str()),
            Expr::Named(n) if self.in_class => {
                if let Expr::Name(name) = &*n.target {
                    self.bind(name.id.as_str());
                }
            }
            Expr::Call(c) if tail_name(&c.func) == Some("setattr") => match c.arguments.args.get(1).and_then(str_lit) {
                Some(name) => self.bind(name),
                None => self.built_name = true,
            },
            _ => {}
        }
        visitor::walk_expr(self, expr);
    }
}

/// Has the OD107 fixes of `removed` drop the `api` import too, when nothing else in `src` names
/// `api` and no `__all__` may export it, and returns that edit. A single fix takes it; several
/// share it, since a finding hidden by a suppression, a baseline or `--since` keeps its decorator.
fn drop_api_import(
    src: &str,
    body: &[Stmt],
    tokens: &Tokens,
    diags: &mut [RawDiag],
    removed: &[(usize, TextRange)],
) -> Option<Edit> {
    let (import, at) = api_import(body).filter(|_| !removed.is_empty())?;
    let alias = import.names[at].name.range();
    let known = |range: TextRange| range == alias || removed.iter().any(|(_, r)| *r == range);
    let unknown = tokens.iter().any(|t| match t.kind() {
        TokenKind::Identifier => &src[t.range()] == "api" && !known(t.range()),
        TokenKind::String | TokenKind::FStringMiddle | TokenKind::TStringMiddle => names_api(&src[t.range()]),
        _ => false,
    });
    let edit = alias_removal(src, tokens, import, at).filter(|_| !unknown)?;
    let shared = fix::Shared {
        edits: vec![edit.clone()],
        among: removed.len(),
    };
    for &(i, _) in removed {
        let Some(fix) = diags[i].fix.as_mut() else { continue };
        if shared.among == 1 {
            fix.edits.extend(shared.edits.iter().cloned());
        } else {
            fix.shared = Some(shared.clone());
        }
    }
    Some(edit)
}

/// The module-level `from odoo import` and the index of its alias that binds `api`, when it is the
/// only alias there that does, it has no `as`, and no `__all__` is bound at import.
fn api_import(body: &[Stmt]) -> Option<(&ast::StmtImportFrom, usize)> {
    let top = module_state::top_level(body);
    if top.iter().any(|s| module_state::binds(s, "__all__")) {
        return None;
    }
    let binding: Vec<(&ast::StmtImportFrom, usize)> = body
        .iter()
        .filter_map(Stmt::as_import_from_stmt)
        .filter(|i| i.level == 0 && i.module.as_ref().is_some_and(|m| m.as_str() == "odoo"))
        .flat_map(|i| {
            let binds_api = |a: &ast::Alias| a.asname.as_ref().unwrap_or(&a.name).as_str() == "api";
            (0..i.names.len())
                .filter(move |&at| binds_api(&i.names[at]))
                .map(move |at| (i, at))
        })
        .collect();
    match binding[..] {
        [(import, at)] if import.names[at].asname.is_none() => Some((import, at)),
        _ => None,
    }
}

/// Whether string text spells `api.` as a whole word, as an annotation or an `eval()` may read it.
fn names_api(text: &str) -> bool {
    text.match_indices("api.").any(|(at, _)| {
        !text[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
    })
}

/// The edit that removes the alias at `at` of `import`: the statement with its line when it is
/// alone there, else the alias with the comma and the blanks that part it from the next one, or
/// from the one before when it is last. None when a comment stands in that span, before the alias
/// since the name before it (or the `(` before a first alias), or after a last alias up to the end
/// of the statement, where the comment would move onto another name.
fn alias_removal(src: &str, tokens: &Tokens, import: &ast::StmtImportFrom, at: usize) -> Option<Edit> {
    let names = &import.names;
    if names.len() == 1 {
        return fix::remove_line(src, import.start().to_usize(), import.end().to_usize());
    }
    let alias = names[at].range();
    let (range, gap) = match names.get(at + 1) {
        Some(next) => {
            let since = at.checked_sub(1).map_or(import.start(), |p| names[p].end());
            let noted = tokens
                .iter()
                .skip_while(|t| t.start() < since)
                .take_while(|t| t.start() < alias.start())
                .any(|t| t.kind() == TokenKind::Comment);
            if noted {
                return None;
            }
            (
                TextRange::new(alias.start(), next.start()),
                TextRange::new(alias.end(), next.start()),
            )
        }
        None => {
            let commented = tokens
                .iter()
                .skip_while(|t| t.start() < alias.end())
                .take_while(|t| !matches!(t.kind(), TokenKind::Newline | TokenKind::Semi | TokenKind::EndOfFile))
                .any(|t| t.kind() == TokenKind::Comment);
            if commented {
                return None;
            }
            let before = names[at - 1].end();
            (
                TextRange::new(before, alias.end()),
                TextRange::new(before, alias.start()),
            )
        }
    };
    blank_but(src, gap, b",").then(|| Edit {
        start: range.start().to_usize(),
        end: range.end().to_usize(),
        expected: src[range].to_owned(),
        replacement: String::new(),
    })
}

/// The parameters of a `def`, its first positional one taken as bound unless `unbound`.
pub(crate) fn signature(params: &ast::Parameters, loc: &Locator, unbound: bool) -> Signature {
    let param = |p: &ast::ParameterWithDefault| Param {
        name: p.parameter.name.to_string(),
        default: p.default.as_ref().map(|d| loc.src[d.range()].to_owned()),
    };
    let mut positional: Vec<Param> = params.posonlyargs.iter().chain(&params.args).map(param).collect();
    let mut positional_only = params.posonlyargs.len();
    let bound = (!unbound && !positional.is_empty()).then(|| {
        positional_only = positional_only.saturating_sub(1);
        positional.remove(0).name
    });
    Signature {
        bound,
        positional,
        positional_only,
        var_positional: params.vararg.as_ref().map(|p| p.name.to_string()),
        keyword_only: params.kwonlyargs.iter().map(param).collect(),
        var_keyword: params.kwarg.as_ref().map(|p| p.name.to_string()),
    }
}

/// The targets and the value of an assignment that gives one.
fn assigned(stmt: &Stmt) -> Option<(&[Expr], &Expr)> {
    match stmt {
        Stmt::Assign(a) => Some((&a.targets, &a.value)),
        Stmt::AnnAssign(ast::StmtAnnAssign {
            target,
            value: Some(value),
            ..
        }) => Some((std::slice::from_ref(&**target), value)),
        _ => None,
    }
}

/// Whether the method `fact` defines last takes records as its first parameter, not a class.
fn records(fact: &ClassFact) -> bool {
    let unbound = |d: &String| matches!(d.as_str(), "classmethod" | "staticmethod");
    !fact.defs.last().is_some_and(|def| def.decorators.iter().any(unbound))
}

/// Records that a class has a method, and whether `@api.private` marks it or Python binds it to no
/// records.
fn method_name(func: &ast::StmtFunctionDef, fact: &mut ClassFact) {
    fact.methods.push(func.name.to_string());
    if func.decorator_list.iter().any(|d| is_api(&d.expression, "private")) {
        fact.private_methods.push(func.name.to_string());
    }
    let unbinding = |d: &ast::Decorator| matches!(tail_name(&d.expression), Some("classmethod" | "staticmethod"));
    if func.decorator_list.iter().any(unbinding) {
        fact.unbound_methods.push(func.name.to_string());
    }
}

/// Records that a class binds `name` to `value`, which may be a method. A `partial` binds to the
/// records only from Python 3.14, so on the older ones Odoo supports it is as unbound as a
/// `classmethod` or a `staticmethod`; a `partialmethod` binds on every one.
fn alias_name(name: &str, value: &Expr, fact: &mut ClassFact) {
    fact.methods.push(name.to_owned());
    let called = value.as_call_expr().and_then(|c| tail_name(&c.func));
    if matches!(called, Some("partial" | "classmethod" | "staticmethod")) {
        fact.unbound_methods.push(name.to_owned());
    }
}

/// The method names an `if`, `for`, `while`, `match`, `try` or `with` block of a class body binds.
/// Such a block often serves another series, so the per-method checks and the OD211 `super()`
/// lookup skip its body: `name_get` there must not report. One that calls its own name through
/// `super()` still extends it, whichever series runs it, and OD122 reads its writes through
/// `branch_methods`.
fn conditional_methods(stmt: &Stmt, fact: &mut ClassFact) {
    let unread = FieldClasses::default();
    for stmt in module_state::bound(std::slice::from_ref(stmt)) {
        if let Stmt::FunctionDef(func) = stmt {
            method_name(func, fact);
            if extends(&fact.class_name, func) {
                fact.extended.push(func.name.to_string());
            }
        } else if let Some((targets, value)) = assigned(stmt).filter(|(_, value)| may_be_method(value, &unread)) {
            for name in targets.iter().filter_map(Expr::as_name_expr) {
                alias_name(&name.id, value, fact);
            }
        }
    }
}

/// The field list of `fact` that the naming term `name` fills.
fn term_fields<'f>(fact: &'f mut ClassFact, name: &str) -> &'f mut Vec<Spanned<String>> {
    match name {
        "_order" | "_fold_name" => &mut fact.order_fields,
        "_parent_name" => &mut fact.parent_fields,
        "_rec_name" | "_active_name" => &mut fact.setup_fields,
        other => unreachable!("naming term {other} has no field list"),
    }
}

/// The attributes a statement of a class body binds that name the class or its table, or keep it
/// out of the registry, where `class_attrs` does not read them: in a tuple, list or starred target,
/// in the block or the header of a compound statement, or by `+=` or `del`.
fn hides_naming(stmt: &Stmt) -> HiddenNaming {
    match assigned(stmt) {
        Some((targets, _)) => targets.iter().filter(|t| !t.is_name_expr()).map(binds_naming).collect(),
        None => module_state::bound(std::slice::from_ref(stmt))
            .into_iter()
            .map(binds_naming_in_place)
            .collect(),
    }
}

/// The `NAMING_BINDINGS` names a statement binds where it stands, by a target it assigns or
/// deletes, a header target or an `except ... as` name, and not in a block it holds.
fn binds_naming_in_place(stmt: &Stmt) -> HiddenNaming {
    let targets: HiddenNaming = module_state::targets(stmt).into_iter().map(binds_naming).collect();
    targets | handler_binds_naming(stmt)
}

fn handler_binds_naming(stmt: &Stmt) -> HiddenNaming {
    let Stmt::Try(t) = stmt else {
        return HiddenNaming::default();
    };
    t.handlers
        .iter()
        .filter_map(|handler| {
            let ast::ExceptHandler::ExceptHandler(h) = handler;
            h.name.as_ref().map(|name| HiddenNaming::of(name.as_str()))
        })
        .collect()
}

/// The class attributes a binding of which `class_attrs` does not read hides what names the class
/// or its table.
const NAMING_BINDINGS: [&str; 4] = ["_name", "_inherit", "_register", "_table"];

/// Which of `NAMING_BINDINGS` a class body binds where neither reader takes the value. `table`
/// hides the table, as `ClassFact::table_hidden` tells, and each other hides the name differently,
/// as `PyVisitor::model_name` tells.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct HiddenNaming {
    name: bool,
    inherit: bool,
    register: bool,
    table: bool,
}

impl HiddenNaming {
    /// The attribute a binding of `binding` hides, none when it is not one of `NAMING_BINDINGS`.
    fn of(binding: &str) -> Self {
        let [name, inherit, register, table] = NAMING_BINDINGS.map(|n| n == binding);
        Self {
            name,
            inherit,
            register,
            table,
        }
    }

    fn any(self) -> bool {
        self.name || self.inherit || self.register || self.table
    }

    /// Clears what a binding of `binding` hides, as a later plain `=` replaces it in the namespace
    /// `MetaModel` reads at the end of the class body.
    fn read_again(&mut self, binding: &str) {
        let read = Self::of(binding);
        self.name &= !read.name;
        self.inherit &= !read.inherit;
        self.register &= !read.register;
        self.table &= !read.table;
    }
}

impl std::ops::BitOr for HiddenNaming {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self {
            name: self.name || other.name,
            inherit: self.inherit || other.inherit,
            register: self.register || other.register,
            table: self.table || other.table,
        }
    }
}

impl std::ops::BitOrAssign for HiddenNaming {
    fn bitor_assign(&mut self, other: Self) {
        *self = *self | other;
    }
}

impl FromIterator<HiddenNaming> for HiddenNaming {
    fn from_iter<I: IntoIterator<Item = Self>>(iter: I) -> Self {
        iter.into_iter().fold(Self::default(), |all, one| all | one)
    }
}

fn binds_naming(target: &Expr) -> HiddenNaming {
    match target {
        Expr::Name(n) => HiddenNaming::of(n.id.as_str()),
        Expr::Tuple(t) => t.elts.iter().map(binds_naming).collect(),
        Expr::List(l) => l.elts.iter().map(binds_naming).collect(),
        Expr::Starred(s) => binds_naming(&s.value),
        _ => HiddenNaming::default(),
    }
}

/// The first series where `AbstractModel` is `BaseModel` itself, with `_auto = False` (18.0
/// `odoo/models.py:550` and `:7468`, 20.0 `odoo/orm/models.py:406` and `:6571`; commit
/// b56cdc9e1780, first in 9.saas~10). Before it `BaseModel` has `_auto = True`, as `Model` does, so
/// the scan reads a class on it as regular, though an `AbstractModel` it takes by `_inherit` gives
/// its model `_auto = False`.
const ABSTRACT_BASE_MODEL: Series = Series { major: 9, minor: 10 };

/// The first series that names a class without `_name` after the class, dotted, whenever
/// `_inherit` is not one string (`saas~18.1`).
const DOTTED_CLASS_NAME: Series = Series { major: 18, minor: 1 };

/// The first series whose `MetaModel.__new__` names a class without `_name` from its own body.
/// Before it, `_build_model` reads `_name` and `_inherit` through the bases, so a class on a model
/// class takes its name from that base's attributes.
const OWN_BODY_NAMING: Series = Series { major: 14, minor: 4 };

/// The first series whose `Field.__set_name__` refuses an owner that is no model (18.0
/// `odoo/fields.py:388`, 20.0 `odoo/orm/fields.py:403`) and whose setup reads only the
/// `_field_definitions` of model classes (18.0 `odoo/models.py:3653-3657`, 20.0
/// `odoo/orm/model_classes.py:395-399`). Before it, setup takes every `Field` member through the
/// MRO, which an `__init_subclass__` of a plain base may add.
const MODEL_CLASS_FIELDS: Series = Series { major: 14, minor: 4 };

/// The first series whose metaclass makes no fields of `_columns`, which that of 9.0 to 9.saas~11
/// still does.
const COLUMNS_END: Series = Series { major: 10, minor: 0 };

/// The first series whose `update_db` fills a new column through `_init_column()` (9.saas~10).
const INIT_COLUMN_START: Series = Series { major: 9, minor: 10 };

/// The first series that fills a new column through the field's `init_storage` method and calls
/// `_init_column()` no more (20.0, not saas~19.4).
const INIT_STORAGE_START: Series = Series { major: 20, minor: 0 };

/// What a class body says that only its last binding of an attribute decides, held until the
/// whole body is read.
#[derive(Default)]
struct Naming {
    /// The class assigns `_name`, a literal or not.
    named: bool,
    /// `_name` when it is a literal.
    name: Option<String>,
    /// `_name` is a literal that tests false, which from saas~18.1 Odoo replaces with the dotted
    /// class name whatever `_inherit` holds.
    falsy_name: bool,
    /// `PyVisitor::file_model_base` holds: a class of its file names the class before saas~14.4.
    file_model_base: bool,
    /// The literal start of the names `_name` may build.
    built_start: Option<String>,
    /// Odoo may register the class, so a name it reads as another model may be built.
    registers: bool,
    /// The class is on a proven Odoo base and named from its own body, even without `_name` or
    /// `_inherit`: from saas~14.4 always, before it or in an unknown series only when
    /// `PyVisitor::file_model_base` does not hold for it. Before saas~14.4 Odoo reads the name of a
    /// class for which it holds through that base; the scan does not follow it and gives the class
    /// no name.
    own_body_names: bool,
    /// What the body binds of `_name`, `_inherit` or `_register` where the scan does not read it,
    /// with `_register` set to a value only a run tells, which may name the class otherwise or keep
    /// it out of the registry, and of `_table`. A later plain `=` to any of them reads that one
    /// again.
    hidden: HiddenNaming,
    inherit: InheritShape,
    /// The last `_columns` hides a key. Waits here for the name: `_inherit` assigns `inherit_unknown`,
    /// in any order in the class, and the name reads that flag for what `_inherit` lists.
    columns_hidden: bool,
    /// Where the last `_columns` spells each key, so that a later one drops the fields it gave.
    columns: Vec<Pos>,
    /// The literal pairs of the last `_inherits` dict, which `settle` puts before the delegate fields'.
    inherits: Vec<(String, String)>,
    /// The fields each of `_order`, `_fold_name`, `_parent_name`, `_rec_name` and `_active_name`
    /// names, at the slot of its first assignment with the value of its last, which Python binds.
    terms: Vec<(String, Vec<Spanned<String>>)>,
}

impl Naming {
    /// How many entries `_inherit` lists when Odoo names the class from it and the class name, or
    /// `None` when the class extends the first entry, if any.
    fn listed(&self, inherit_unknown: bool) -> Option<usize> {
        match self.inherit {
            InheritShape::List(count) if count > 0 && !inherit_unknown => Some(count),
            InheritShape::Absent | InheritShape::List(0) if self.named_after_class() => Some(0),
            _ => None,
        }
    }

    /// Reads `_name` augmented, `added` when by `+=`, which builds a name from the literal start it
    /// held.
    fn added_name(&mut self, added: bool) {
        let start = self.name.take().or(self.built_start.take()).filter(|_| added);
        self.named = true;
        self.falsy_name = false;
        self.built_start = Some(start.unwrap_or_default());
    }

    /// Whether Odoo names the class from its own body. A hidden `_inherit` does not stop it, as a
    /// falsy `_name` from saas~18.1 names the class whatever `_inherit` holds, while
    /// `PyVisitor::model_name` gives a class without `_name` no name when `_inherit` is hidden.
    fn named_after_class(&self) -> bool {
        self.own_body_names && self.shows_name()
    }

    /// Whether a series from saas~14.4 names the class from its own body while an earlier one reads
    /// its name through a base of its file, as far as `named_after_class` tells.
    fn named_by_file_base(&self) -> bool {
        self.file_model_base && self.shows_name()
    }

    /// Whether Odoo registers the class under a name its body may hold: neither `_name` nor
    /// `_register` is hidden.
    fn shows_name(&self) -> bool {
        self.registers && !self.hidden.name && !self.hidden.register
    }

    fn term(&mut self, name: &str, fields: Vec<Spanned<String>>) {
        match self.terms.iter_mut().find(|(n, _)| n == name) {
            Some((_, held)) => *held = fields,
            None => self.terms.push((name.to_owned(), fields)),
        }
    }

    /// Gives `fact` what the last binding of each attribute held once the class body is read.
    fn settle(&mut self, fact: &mut ClassFact) {
        for (name, fields) in std::mem::take(&mut self.terms) {
            term_fields(fact, &name).extend(fields);
        }
        // Odoo keeps a delegate field that repeats an entry at the dict's position and adds the
        // others after the dict (18.0 `odoo/models.py:3612`), and a later parent's field wins.
        let delegates = std::mem::replace(&mut fact.inherits, std::mem::take(&mut self.inherits));
        for pair in delegates {
            if !fact.inherits.contains(&pair) {
                fact.inherits.push(pair);
            }
        }
    }
}

/// The form of `_inherit`, which decides the name of a class without `_name`. Odoo reads a class
/// body without `_inherit` as an empty one.
#[derive(Clone, Copy, Default)]
enum InheritShape {
    #[default]
    Absent,
    Other,
    Str,
    /// A list or tuple, by its element count, literal or not.
    List(usize),
    /// Augmented, as by `+=`, which the scan does not add up: without `_name` the class gets no
    /// name.
    Added,
}

impl InheritShape {
    fn of(value: &Expr) -> Self {
        match value {
            Expr::StringLiteral(_) => Self::Str,
            Expr::List(l) => Self::List(l.elts.len()),
            Expr::Tuple(t) => Self::List(t.elts.len()),
            _ => Self::Other,
        }
    }
}

/// The literal start of the names a `_name` may build, up to the first value it splices in. A
/// literal builds nothing, nor does one that tests false, which `falsy_named` reads.
fn built_name_start(value: &Expr) -> Option<String> {
    if str_lit(value).is_some() || record_eval::falsy(value) {
        return None;
    }
    let head = query_head(value).unwrap_or_default();
    Some(head.split(['%', '{']).next().unwrap_or_default().to_owned())
}

/// Whether a base of the class may reach `models.Model`, so that Odoo registers it. With no base or
/// only `object` it never can, while any other plain base may be a mixin that does.
fn may_reach_orm(class: &ast::StmtClassDef) -> bool {
    class
        .bases()
        .iter()
        .any(|base| !matches!(base, Expr::Name(n) if n.id.as_str() == "object"))
}

/// The names a statement of the module binds. It stops at a function or a class, whose body binds
/// names of its own. The second field, set by `scoped`, leaves out a comprehension's target, which
/// Python binds in the comprehension's own scope, and a bare annotation, which binds nothing; a loop
/// of `orm_queries` reads the target as a name its pass changes.
#[derive(Default)]
pub(crate) struct BoundNames<'a>(pub(crate) Vec<&'a str>, bool);

impl<'a> Visitor<'a> for BoundNames<'a> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        match stmt {
            Stmt::ClassDef(class) => self.0.push(class.name.as_str()),
            Stmt::FunctionDef(func) => self.0.push(func.name.as_str()),
            Stmt::Import(import) => self.aliases(&import.names),
            Stmt::ImportFrom(import) => self.aliases(&import.names),
            Stmt::AnnAssign(ann) if self.1 && ann.value.is_none() => {}
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        if let Expr::Name(name) = expr
            && name.ctx.is_store()
        {
            self.0.push(name.id.as_str());
        }
        visitor::walk_expr(self, expr);
    }

    fn visit_comprehension(&mut self, comprehension: &'a ast::Comprehension) {
        if !self.1 {
            return visitor::walk_comprehension(self, comprehension);
        }
        // A `:=` in a condition binds in the enclosing scope.
        self.visit_expr(&comprehension.iter);
        for condition in &comprehension.ifs {
            self.visit_expr(condition);
        }
    }
}

impl<'a> BoundNames<'a> {
    /// The names a statement binds in its own scope.
    fn scoped() -> Self {
        Self(vec![], true)
    }

    pub(crate) fn aliases(&mut self, aliases: &'a [ast::Alias]) {
        for alias in aliases {
            let name = alias.asname.as_ref().unwrap_or(&alias.name);
            self.0.push(name.as_str().split('.').next().unwrap_or_default());
        }
    }
}

/// Whether `self` in a method of a class is a model, for OD109.
enum ClassModel {
    /// A class with an ORM base, which holds even when its model cannot be named, or with a fact.
    Model,
    /// A class whose only bases a model may come through are these imports, which `checks.rs`
    /// resolves through the index.
    ImportedBases(Vec<BaseSource>),
    /// Any other class, whose `self` may be anything.
    Plain,
}

/// What a statement of the module body binds a name to, for a class below that names it as a base.
enum TopBinding<'a> {
    /// A class the statement defines.
    Class(&'a ast::StmtClassDef),
    /// An import, with the level and the dotted path of what it names.
    Import { level: u32, path: String },
    /// A class a statement nested in a block, such as an `if` or a `try`, defines, and nothing else
    /// in that statement binds the name.
    BlockClass,
    /// Anything else that binds the name, such as an assignment or a function, whose value the scan
    /// does not follow.
    Other,
}

/// A name a statement of the module body binds, with where the statement ends.
struct TopBound<'a> {
    name: &'a str,
    end: TextSize,
    binding: TopBinding<'a>,
}

impl TopBound<'_> {
    /// Whether the statement may bind `name`.
    fn binds(&self, name: &str) -> bool {
        may_bind(self.name, name)
    }
}

/// Whether a statement binding `bound` may bind `name`: a star import binds `*`, which may be any
/// name.
fn may_bind(bound: &str, name: &str) -> bool {
    bound == name || bound == "*"
}

/// Each name each statement of the module body binds, in order. A name an assignment binds, or an
/// `if`, a `try` or a `with` binds other than by class definitions alone, is `Other`, since the scan
/// does not follow which value it gets.
fn top_bindings(body: &[Stmt]) -> Vec<TopBound<'_>> {
    let mut bound = vec![];
    for stmt in body {
        let names: Vec<(&str, TopBinding)> = match stmt {
            Stmt::ClassDef(class) => vec![(class.name.as_str(), TopBinding::Class(class))],
            Stmt::Import(import) => import.names.iter().map(plain_import).collect(),
            Stmt::ImportFrom(import) => import.names.iter().map(|a| from_import(import, a)).collect(),
            _ => block_bindings(stmt),
        };
        let end = stmt.end();
        bound.extend(names.into_iter().map(|(name, binding)| TopBound { name, end, binding }));
    }
    bound
}

/// Each name a block statement of the module body binds, as a `BlockClass` when only class
/// definitions in it bind the name.
fn block_bindings(stmt: &Stmt) -> Vec<(&str, TopBinding<'_>)> {
    let mut names = BoundNames::scoped();
    names.visit_stmt(stmt);
    let mut classes = BlockClasses::default();
    classes.visit_stmt(stmt);
    let count = |bound: &[&str], name: &str| bound.iter().filter(|b| **b == name).count();
    let binding = |name: &str| {
        if count(&names.0, name) == count(&classes.0, name) {
            TopBinding::BlockClass
        } else {
            TopBinding::Other
        }
    };
    names.0.iter().map(|name| (*name, binding(name))).collect()
}

/// The names the class definitions of a statement bind, below which `BoundNames` stops alike.
#[derive(Default)]
struct BlockClasses<'a>(Vec<&'a str>);

impl<'a> Visitor<'a> for BlockClasses<'a> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        match stmt {
            Stmt::ClassDef(class) => self.0.push(class.name.as_str()),
            Stmt::FunctionDef(_) => {}
            _ => visitor::walk_stmt(self, stmt),
        }
    }
}

/// What an alias of `import a.b` binds: `a` itself without an `as`, else `a.b`.
fn plain_import(alias: &ast::Alias) -> (&str, TopBinding<'_>) {
    let path = match &alias.asname {
        Some(_) => alias.name.as_str(),
        None => alias.name.as_str().split('.').next().unwrap_or_default(),
    };
    let name = alias.asname.as_ref().map_or(path, |a| a.as_str());
    let binding = TopBinding::Import {
        level: 0,
        path: path.to_owned(),
    };
    (name, binding)
}

/// What an alias of `from ... import` binds.
fn from_import<'a>(import: &'a ast::StmtImportFrom, alias: &'a ast::Alias) -> (&'a str, TopBinding<'a>) {
    if alias.name.as_str() == "*" {
        return ("*", TopBinding::Other);
    }
    let path = match &import.module {
        Some(module) => format!("{module}.{}", alias.name),
        None => alias.name.to_string(),
    };
    let name = alias.asname.as_ref().unwrap_or(&alias.name).as_str();
    (
        name,
        TopBinding::Import {
            level: import.level,
            path,
        },
    )
}

/// A class of the file that can give a subclass no field.
struct Fieldless<'a> {
    end: TextSize,
    /// The names its body binds with a `def` or an assignment, as written.
    binds: Vec<&'a str>,
}

/// The last name of each base of each class of `body`, at any depth.
fn base_names(body: &[Stmt]) -> FxHashSet<&str> {
    struct Bases<'a>(FxHashSet<&'a str>);
    impl<'a> Visitor<'a> for Bases<'a> {
        fn visit_stmt(&mut self, stmt: &'a Stmt) {
            if let Stmt::ClassDef(class) = stmt {
                self.0.extend(class.bases().iter().filter_map(tail_name));
            }
            visitor::walk_stmt(self, stmt);
        }
    }
    let mut bases = Bases(FxHashSet::default());
    bases.visit_body(body);
    bases.0
}

/// Each class that can give a subclass no field on `series`, by name. Only a class at the top of
/// the file counts, and only until something rebinds its name: a fallback beside an import names a
/// class the file cannot tell, and a star import may bind any name.
fn fieldless_classes(body: &[Stmt], series: Option<Series>) -> FxHashMap<&str, Fieldless<'_>> {
    let mut classes = FxHashMap::default();
    for stmt in body {
        let mut bound = BoundNames::default();
        bound.visit_stmt(stmt);
        classes.retain(|name: &&str, _| !bound.0.iter().any(|b| may_bind(b, name)));
        if let Stmt::ClassDef(class) = stmt
            && holds_no_field(class, series)
        {
            let binds = class_binds(&class.body);
            classes.insert(
                class.name.as_str(),
                Fieldless {
                    end: class.end(),
                    binds,
                },
            );
        }
    }
    classes
}

/// The names `stmts` of a class body bind with a `def` or an assignment.
fn class_binds<'s>(stmts: impl IntoIterator<Item = &'s Stmt>) -> Vec<&'s str> {
    let mut bound = BoundNames::default();
    for stmt in stmts {
        match stmt {
            Stmt::FunctionDef(func) => bound.0.push(func.name.as_str()),
            _ => assigned(stmt)
                .into_iter()
                .flat_map(|(targets, _)| targets)
                .for_each(|t| bound.visit_expr(t)),
        }
    }
    bound.0
}

/// Whether the body of `class` binds `__init__` where it runs on creating the class, as in an `if`
/// block, which a `def` nested in a method does not.
fn binds_init(class: &ast::StmtClassDef) -> bool {
    class_binds(module_state::top_level(&class.body)).contains(&"__init__")
}

/// Whether a class can give a subclass no field on `series`: no base but `object` to get one from,
/// nothing that runs on creating it, and a body `no_field_stmt` reads. A `_name`, an `_inherit` or
/// an `_inherits` may pass on to the subclass: Odoo reads `_inherits` through the MRO (18.0
/// `odoo/models.py:826-835`, 20.0 `odoo/orm/model_classes.py:291-300`), which reaches the plain
/// base when it comes before the ORM base.
fn holds_no_field(class: &ast::StmtClassDef, series: Option<Series>) -> bool {
    let plain = !may_reach_orm(class) && class.decorator_list.is_empty() && !declares_model(class);
    let model_fields = series.is_some_and(|s| s >= MODEL_CLASS_FIELDS);
    plain
        && class.arguments.as_ref().is_none_or(|a| a.keywords.is_empty())
        && !class_binds(&class.body).contains(&"_inherits")
        && class.body.iter().all(|stmt| no_field_stmt(stmt, model_fields))
}

/// Whether a statement of a plain class body gives no field. Where only model classes hold fields
/// (`model_fields`), neither a value nor a method does; before, any value but a literal may be a
/// field of a class the index does not know, and `__init_subclass__` may add one to the subclass.
/// An assignment to anything but a name may bind a name `class_binds` cannot see, on any series.
fn no_field_stmt(stmt: &Stmt, model_fields: bool) -> bool {
    match stmt {
        Stmt::FunctionDef(func) => model_fields || func.name.as_str() != "__init_subclass__",
        Stmt::Pass(_) | Stmt::AnnAssign(ast::StmtAnnAssign { value: None, .. }) => true,
        Stmt::Expr(e) => matches!(*e.value, Expr::StringLiteral(_) | Expr::EllipsisLiteral(_)),
        _ => assigned(stmt)
            .is_some_and(|(targets, value)| targets.iter().all(names_only) && (model_fields || literal(value))),
    }
}

fn names_only(target: &Expr) -> bool {
    match target {
        Expr::Name(_) => true,
        Expr::Tuple(t) => t.elts.iter().all(names_only),
        Expr::List(l) => l.elts.iter().all(names_only),
        Expr::Starred(s) => names_only(&s.value),
        _ => false,
    }
}

fn literal(value: &Expr) -> bool {
    match value {
        Expr::Tuple(t) => t.elts.iter().all(literal),
        Expr::List(l) => l.elts.iter().all(literal),
        _ => value.is_literal_expr(),
    }
}

/// The name Odoo gives a class without `_name` from saas~18.1: a dot before each ASCII capital that
/// follows a character other than `_`, then lowercased, so `ResPartner` names `res.partner`.
fn dotted(class_name: &str) -> String {
    let mut out = String::with_capacity(class_name.len() + 4);
    let mut prev = None;
    for c in class_name.chars() {
        if c.is_ascii_uppercase() && prev.is_some_and(|p| p != '_') {
            out.push('.');
        }
        out.push(c);
        prev = Some(c);
    }
    out.to_lowercase()
}

/// The parameters a `model` or `models` converter fills with records in every URL (18.0
/// `odoo/addons/base/models/ir_http.py:58-88`): the user picks their ids, not their values. A URL
/// that does not name one leaves it to the query string (18.0 `odoo/http.py:2279`, 20.0
/// `odoo/http/dispatcher.py:244`), which may give any value.
fn record_params<'u>(urls: &[&'u str]) -> Vec<&'u str> {
    let filled = |url: &str, name: &str| url_converters(url).any(|(c, n)| n == name && matches!(c, "model" | "models"));
    let mut records = vec![];
    for (converter, name) in urls.iter().flat_map(|url| url_converters(url)) {
        if matches!(converter, "model" | "models")
            && !records.contains(&name)
            && urls.iter().all(|url| filled(url, name))
        {
            records.push(name);
        }
    }
    records
}

/// The parameters a `model` or `models` converter fills with records in some URL and no other
/// converter fills in any: what a route's body may write as records whichever URL served it.
fn converted_records<'u>(urls: &[&'u str]) -> Vec<&'u str> {
    let mut records = vec![];
    let mut others = vec![];
    for (converter, name) in urls.iter().flat_map(|url| url_converters(url)) {
        if matches!(converter, "model" | "models") {
            records.push(name);
        } else {
            others.push(name);
        }
    }
    records.retain(|name| !others.contains(name));
    records
}

/// The URL literals of a function's `@route` decorators, one or a list each.
fn route_urls(func: &ast::StmtFunctionDef) -> Vec<&str> {
    let mut urls = vec![];
    for decorator in &func.decorator_list {
        let Expr::Call(call) = &decorator.expression else {
            continue;
        };
        if tail_name(&call.func) != Some("route") {
            continue;
        }
        let Some(arg) = call.arguments.args.first().or_else(|| keyword(call, "route")) else {
            continue;
        };
        match arg {
            Expr::List(ast::ExprList { elts, .. }) | Expr::Tuple(ast::ExprTuple { elts, .. }) => {
                urls.extend(elts.iter().filter_map(str_lit));
            }
            e => urls.extend(str_lit(e)),
        }
    }
    urls
}

/// The converter and the name of each `<converter(arguments):name>` part of a URL, `<name>` taking
/// werkzeug's `default`.
fn url_converters(url: &str) -> impl Iterator<Item = (&str, &str)> {
    url.split('<').skip(1).filter_map(|part| {
        let (inner, _) = part.split_once('>')?;
        let (converter, name) = inner.rsplit_once(':').unwrap_or(("default", inner));
        let converter = converter.split('(').next().unwrap_or_default();
        Some((converter.trim(), name.trim()))
    })
}

/// The `csrf=False` of a route, which turns Odoo's token check off for every method.
fn csrf_off(call: &ast::ExprCall) -> Option<&ast::Keyword> {
    keyword_arg(call, "csrf").filter(|k| matches!(&k.value, Expr::BooleanLiteral(b) if !b.value))
}

/// Whether a route's literal `methods` lets a GET through: werkzeug upper-cases them, and with
/// none every method passes.
fn accepts_get(call: &ast::ExprCall) -> bool {
    let elts = match keyword(call, "methods") {
        None | Some(Expr::NoneLiteral(_)) => return true,
        Some(Expr::List(l)) => &l.elts,
        Some(Expr::Tuple(t)) => &t.elts,
        Some(_) => return false,
    };
    elts.iter().filter_map(str_lit).any(|m| m.eq_ignore_ascii_case("GET"))
}

/// The URLs of a route, those it inherits included.
fn merged_urls<'r>(func: &'r ast::StmtFunctionDef, routing: Option<&'r Routing>) -> Vec<&'r str> {
    match routing.and_then(|r| r.urls.as_ref()) {
        Some(urls) => urls.iter().map(String::as_str).collect(),
        None => route_urls(func),
    }
}

/// The `auth` of a route, the one it inherits when it gives none, `user` by default. Each `merged_`
/// key reads the route's own decorator when a definition the scan does not read may give the key.
fn merged_auth<'r>(call: &'r ast::ExprCall, routing: Option<&'r Routing>) -> &'r str {
    match routing.and_then(|r| r.auth.as_deref()) {
        Some(auth) => auth,
        None => keyword(call, "auth").and_then(str_lit).unwrap_or("user"),
    }
}

/// Whether `func` is a route whose every `@route` call gives `auth="user"`, as a literal or by the
/// routes it overrides. Odoo refuses the public user there, so a public-only grant does not reach it.
/// `inherits` tells whether its class has a base that may give a missing auth.
fn signed_in(func: &ast::StmtFunctionDef, routing: Option<&Routing>, inherits: bool) -> bool {
    let routes: Vec<&ast::ExprCall> = func
        .decorator_list
        .iter()
        .filter_map(|d| d.expression.as_call_expr())
        .filter(|call| tail_name(&call.func) == Some("route"))
        .collect();
    // `merged_auth` reads a computed auth as the default, which may be any other.
    let literal = |call: &ast::ExprCall| match routing {
        Some(r) => r.auth.is_some(),
        None => keyword(call, "auth").map_or(!inherits, |e| str_lit(e).is_some()),
    };
    !routes.is_empty() && routes.iter().all(|c| literal(c) && merged_auth(c, routing) == "user")
}

/// The type of a route, the one of the route it overrides whatever it says, none when the type
/// is no literal.
fn merged_type<'r>(call: &'r ast::ExprCall, routing: Option<&'r Routing>) -> Option<&'r str> {
    match routing.and_then(|r| r.kind.as_deref()) {
        Some(kind) => Some(kind),
        None => keyword(call, "type").map_or(Some("http"), str_lit),
    }
}

fn merged_has_url(call: &ast::ExprCall, routing: Option<&Routing>) -> bool {
    match routing.and_then(|r| r.urls.as_ref()) {
        Some(urls) => !urls.is_empty(),
        None => call.arguments.args.first().or_else(|| keyword(call, "route")).is_some(),
    }
}

fn merged_accepts_get(call: &ast::ExprCall, routing: Option<&Routing>) -> bool {
    match routing.and_then(|r| r.methods.as_ref()) {
        Some(Some(methods)) => methods.iter().any(|m| m.eq_ignore_ascii_case("GET")),
        Some(None) => true,
        None => accepts_get(call),
    }
}

fn merged_csrf_off(call: &ast::ExprCall, routing: Option<&Routing>) -> bool {
    match routing.and_then(|r| r.csrf) {
        Some(csrf) => !csrf,
        None => csrf_off(call).is_some(),
    }
}

/// Why formatting the message `text` with `given` positional arguments, or with the `keywords`,
/// goes wrong, if it does. Both kinds at once fail an assertion (18.0 `odoo/tools/translate.py`,
/// `get_text_alias()`), a call with neither leaves the message unformatted, and Python ignores the
/// keys of a mapping that no placeholder names.
fn translation_mismatch(text: &str, given: usize, keywords: &[&str]) -> Option<String> {
    if given == 0 && keywords.is_empty() {
        return None;
    }
    if given > 0 && !keywords.is_empty() {
        return Some("the call gives both positional and keyword arguments, which translating refuses".to_owned());
    }
    match placeholders::printf(text) {
        Err(spec) => Some(format!(
            "Python cannot read the placeholder '{spec}', so formatting the message raises"
        )),
        Ok(specs) if given > 0 => positional_mismatch(&specs, given),
        Ok(specs) => keyword_mismatch(&specs, keywords),
    }
}

fn positional_mismatch(specs: &Specs, given: usize) -> Option<String> {
    if let Some(key) = specs.keys.first() {
        return Some(format!(
            "the placeholder '%({key})' takes a keyword argument, but the call gives positional ones"
        ));
    }
    let takes = |n: usize| {
        if n == 1 {
            "1 argument".to_owned()
        } else {
            format!("{n} arguments")
        }
    };
    (specs.positional != given).then(|| {
        format!(
            "the message takes {}, but the call gives {given}",
            takes(specs.positional)
        )
    })
}

fn keyword_mismatch(specs: &Specs, keywords: &[&str]) -> Option<String> {
    // A lone placeholder without a key takes the whole mapping and prints it as a dict, which is
    // no error but never the intended text; two or more, or a `*`, raise.
    if specs.positional > 0 {
        return Some("the message takes positional arguments, but the call gives keyword ones".to_owned());
    }
    let missing = specs.keys.iter().find(|key| !keywords.contains(&key.as_str()))?;
    Some(format!("no keyword argument gives the placeholder '%({missing})'"))
}

struct PyVisitor<'a, 'ast> {
    loc: &'a Locator<'a>,
    series: Option<Series>,
    known: &'a FieldClasses,
    taint: &'a TaintTable,
    scope: Scope<'a>,
    facts: PyFacts,
    /// Model classes of the file by Python class name.
    kinds: FxHashMap<String, BaseKind>,
    /// The kind of each model class of the parsed file by where the class starts, which a binding
    /// of `top_bindings` finds it by.
    class_kinds: FxHashMap<TextSize, BaseKind>,
    /// What `fieldless_classes` reads of the file.
    fieldless: FxHashMap<&'ast str, Fieldless<'ast>>,
    /// What `top_bindings` reads of the file.
    top_bindings: Vec<TopBound<'ast>>,
    /// What each guard that code runs behind proves, outermost first.
    guarded: Vec<Proven>,
    /// The holders of a guard in reach: the outermost enclosing function's, the innermost class's.
    holders: GuardHolders<'ast>,
    /// The model of each enclosing class, None for a mixin or a class that is no model.
    class_models: Vec<Option<String>>,
    /// Where the fact of each enclosing class sits in `facts.classes`, None for a class that is no
    /// model.
    class_facts: Vec<Option<usize>>,
    /// Whether each enclosing class is a model class, or what of it the index decides that by.
    model_classes: Vec<ClassModel>,
    /// The methods of each enclosing class that Odoo runs ahead of the module's data
    /// (`setup_methods`), none for a class that is no model. A model class has an ORM base, whose
    /// model a `_name` or `_inherit` that is no literal hides, or it names its model.
    setup_methods: Vec<FxHashSet<&'ast str>>,
    /// What `self` is in a method of each enclosing class, none for an enclosing function.
    owners: Vec<Option<Receiver>>,
    /// Where the outermost enclosing class starts, which the routing table knows it by.
    class_start: Option<TextSize>,
    /// The query names of the outermost enclosing function, whose nested functions they count.
    query_vars: Option<QueryVars<'ast>>,
    /// Where each query literal `sql_columns` read starts.
    read_queries: FxHashSet<TextSize>,
    /// Whether each enclosing class holds Odoo's cursor as `self.cr`.
    self_cursors: Vec<bool>,
    /// What each enclosing function does with cursors, innermost last.
    cursor_uses: Vec<CursorUse<'ast>>,
    /// Whether the code is in the `init()` or `_auto_init()` of a class, which creates the view of
    /// the model the class is or is mixed into.
    in_view_maker: bool,
    /// Whether the code is in a method of `setup_methods`, or nested in one.
    before_data: bool,
    /// The module-level function the code is in, nested functions included.
    module_function: Option<&'ast str>,
    /// Whether the code is in an `_auth_method_*()`, which sets the user of a request by design, or
    /// in an override of `update_env()`, which passes on the user its caller gives.
    in_user_setter: bool,
    /// The `write()` or onchange of a model the code is directly in.
    change_check: Option<ChangeCheck<'ast>>,
    /// How many enclosing `try` bodies have a handler that catches a failed import.
    import_shims: usize,
    /// What the `from` imports of the `try` bodies name whose import-catching handlers enclose the
    /// code, as `from_imports` gives them.
    failed_imports: Vec<String>,
    /// How many enclosing classes and functions `@skip` decorates.
    skipped: usize,
    /// How many enclosing function and lambda bodies defer the code until a call, past import.
    deferred: usize,
    /// The names the file's imports from `odoo` bind at import.
    odoo_names: Vec<&'ast str>,
    /// Whether the last `odoo` import binding `_` names `_` itself, not an alias such as `_lt as _`.
    eager_translator: bool,
    /// The names the file's imports bind to `odoo.osv.expression.AND` or `OR`.
    domain_joins: Vec<&'ast str>,
    /// The names the file binds to a collection of literals at import.
    collections: Vec<&'ast str>,
    /// The names that prove the base of the class the walk is at, each with its dotted path: what
    /// the imports of `orm_imports` the walk has passed bind from `ORM_PACKAGES`, and inside a
    /// function `module_orm_names`. A base must be bound when its class statement runs, which at
    /// module level is once, as the module runs; a function is taken to run once the module has.
    orm_names: Vec<(String, String)>,
    /// What every import of `orm_imports` binds from `ORM_PACKAGES`, which `swap_orm_names` puts in
    /// `orm_names` for the body of a function.
    module_orm_names: Vec<(String, String)>,
    /// Where each import outside any class or function starts, in any block there, as
    /// `ModuleImports` gives them.
    orm_imports: FxHashSet<TextSize>,
    /// The model classes of the file that `orm_base` proves Odoo's, by class name.
    proven_models: FxHashSet<String>,
    /// The classes of the file that bind `_name` or `_inherit` in their body, or derive from one
    /// that does, by class name. Before saas~14.4 Odoo reads both through the bases of a class.
    naming_bases: FxHashSet<String>,
    /// The start of the method name in each `super()` call of the overridden method made by an
    /// override that the visitor reports through an `Override` row of `api_table`. `api_calls` skips
    /// the `Method` row of the same name at those calls, since it would report the same form again.
    covered_supers: FxHashSet<TextSize>,
    /// The index of each OD107 finding whose fix removes an `@api.multi` on a bare `api`, with the
    /// range of that name, which `drop_api_import` reads.
    removed_multis: Vec<(usize, TextRange)>,
    /// The index of each finding whose fix renames a method of `RENAMED_METHODS`, with that method
    /// and an edit of the fix, which `withhold_overridden` reads.
    method_renames: Vec<(usize, &'static str, Edit)>,
    /// What the `track_visibility` fix may assume of the class whose fields the visitor reads.
    track_scope: TrackScope,
    /// Whether the visitor is in a method named `sudo`, which may forward its own user.
    in_sudo: bool,
    /// The last name of each base of each class of the file.
    base_names: FxHashSet<&'ast str>,
}

impl<'a, 'ast> PyVisitor<'a, 'ast> {
    fn new(
        loc: &'a Locator<'a>,
        series: Option<Series>,
        known: &'a FieldClasses,
        taint: &'a TaintTable,
        scope: Scope<'a>,
        body: &'ast [Stmt],
    ) -> Self {
        let top = module_state::top_level(body);
        let odoo_imports = module_state::odoo_names(&top);
        let mut module_imports = ModuleImports::default();
        module_imports.visit_body(body);
        Self {
            loc,
            series,
            known,
            taint,
            scope,
            facts: PyFacts::default(),
            kinds: FxHashMap::default(),
            class_kinds: FxHashMap::default(),
            fieldless: fieldless_classes(body, series),
            top_bindings: top_bindings(body),
            guarded: vec![],
            holders: GuardHolders::default(),
            class_models: vec![],
            class_facts: vec![],
            model_classes: vec![],
            setup_methods: vec![],
            owners: vec![],
            class_start: None,
            query_vars: None,
            read_queries: FxHashSet::default(),
            self_cursors: vec![],
            cursor_uses: vec![],
            in_view_maker: false,
            before_data: false,
            module_function: None,
            in_user_setter: false,
            change_check: None,
            import_shims: 0,
            failed_imports: Vec::new(),
            skipped: 0,
            deferred: 0,
            odoo_names: odoo_imports.iter().map(|(local, _)| *local).collect(),
            eager_translator: odoo_imports
                .iter()
                .rev()
                .find(|(local, _)| *local == "_")
                .is_some_and(|(_, path)| path.ends_with("._")),
            domain_joins: taint::domain_joins(&odoo_imports),
            collections: module_state::collections(&top),
            orm_names: vec![],
            module_orm_names: orm_names(&module_imports.0),
            orm_imports: module_imports.0.iter().map(|stmt| stmt.start()).collect(),
            proven_models: FxHashSet::default(),
            naming_bases: FxHashSet::default(),
            covered_supers: FxHashSet::default(),
            removed_multis: vec![],
            method_renames: vec![],
            track_scope: TrackScope {
                binds_bool: binds_in(body, "bool", true),
                redefines: true,
            },
            in_sudo: false,
            base_names: base_names(body),
        }
    }

    fn diag(&mut self, code: &'static str, node: &impl Ranged, message: impl Into<String>) {
        self.fixed_diag(code, node, message, None);
    }

    fn fixed_diag(&mut self, code: &'static str, node: &impl Ranged, message: impl Into<String>, fix: Option<Fix>) {
        let mut diag = RawDiag::new(code, self.loc.at(node), message);
        diag.fix = fix;
        self.facts.diags.push(diag);
    }

    fn spanned(&self, s: &ast::ExprStringLiteral) -> Spanned<String> {
        Spanned {
            value: s.value.to_str().to_owned(),
            pos: self.loc.at(s),
        }
    }

    fn class_fact(&mut self, class: &ast::StmtClassDef) -> Option<ClassFact> {
        self.join_naming_bases(class);
        let kind = self.model_kind(class);
        if kind.is_none() && !declares_model(class) {
            self.field_class(class);
            return None;
        }
        let mut naming = Naming {
            own_body_names: self.own_body_names(class, kind.is_some()),
            file_model_base: self.file_model_base(class),
            ..Naming::default()
        };
        self.record_kind(Some(class.start()), &class.name, kind, self.orm_base(class));
        let (plain_bases, plain_sources) = self.plain_bases(class);
        let (opaque_bases, base_methods) = self.read_bases(class, &plain_bases, &plain_sources);
        let mut fact = ClassFact {
            kind: kind.map_or(ModelKind::Model, |k| k.kind),
            on_model_base: kind.is_some(),
            cached: on_cached_model(class),
            plain_bases,
            plain_sources,
            opaque_bases,
            base_methods,
            importable: self.importable(class),
            ..ClassFact::new(self.loc.at(&class.name), class.name.to_string())
        };
        let outer_redefines = self.track_scope.redefines;
        self.track_scope.redefines = !self.new_model(class, &fact);
        for stmt in &class.body {
            if let Some((targets, value)) = assigned(stmt) {
                self.class_attrs(targets, value, &mut fact, &mut naming);
            } else if let Stmt::FunctionDef(func) = stmt {
                self.method_fact(func, &mut fact);
            } else {
                self.augmented_naming(stmt, &mut fact, &mut naming);
                conditional_methods(stmt, &mut fact);
            }
            // After `class_attrs`, which reads a plain `=` again, so that `_name = (_name, d) = v`
            // stays hidden.
            naming.hidden |= hides_naming(stmt);
        }
        self.track_scope.redefines = outer_redefines;
        naming.settle(&mut fact);
        fact.unassigned_computes = self.unassigned_computes(class, &fact);
        self.named_model(fact, naming, may_reach_orm(class))
    }

    /// Whether the scan rules out another definition of the fields of `class`, as `fact` reads it,
    /// by the conditions `TrackScope::redefines` lists.
    fn new_model(&self, class: &ast::StmtClassDef, fact: &ClassFact) -> bool {
        let binds = |name| binds_in(&class.body, name, false);
        fact.on_model_base
            && fact.plain_bases.is_empty()
            && binds("_name")
            && !binds("_inherit")
            && !binds("_register")
            && !self.base_names.contains(class.name.as_str())
    }

    /// Whether `class`, when a `model`, is on a proven Odoo base and named from its own body: from
    /// saas~14.4 always, before it or in an unknown series only when `file_model_base` does not hold
    /// for it. Before saas~14.4 Odoo reads the name of a class for which it holds through that base,
    /// while the scan gives such a class no name.
    fn own_body_names(&self, class: &ast::StmtClassDef, model: bool) -> bool {
        let own_body = self.series.is_some_and(|s| s >= OWN_BODY_NAMING) || !self.file_model_base(class);
        model && self.orm_base(class) && own_body
    }

    /// Whether `class` is on a proven Odoo base and a base of it is a class of its file whose
    /// `_name` and `_inherit` Odoo reads through it before saas~14.4: a proven model class, or one
    /// of `naming_bases`.
    fn file_model_base(&self, class: &ast::StmtClassDef) -> bool {
        let mut bases = class.bases().iter().filter_map(tail_name);
        self.orm_base(class) && bases.any(|b| self.proven_models.contains(b) || self.naming_bases.contains(b))
    }

    /// Whether a base of `class` is an Odoo model class: one the file imports from
    /// `ORM_PACKAGES` under a name `orm_kind` knows or as `BaseModel`, or a model class of the file
    /// this proves. A class of another library may share the name, and only `MetaModel` names a
    /// class.
    fn orm_base(&self, class: &ast::StmtClassDef) -> bool {
        class.bases().iter().any(|base| {
            let imported = module_state::imported_path(base, &self.orm_names);
            tail_name(base).is_some_and(|b| self.proven_models.contains(b))
                || self.is_base_model(base)
                || imported.is_some_and(|path| path.rsplit('.').next().and_then(orm_kind).is_some())
        })
    }

    /// Adds what `stmt` binds from `ORM_PACKAGES` to `orm_names` when it is one of `orm_imports`.
    fn bind_orm_names(&mut self, stmt: &Stmt) {
        if self.orm_imports.contains(&stmt.start()) {
            self.orm_names.extend(orm_names(&[stmt]));
        }
    }

    /// Swaps `orm_names` and `module_orm_names`, on entering and on leaving a function outside any
    /// other.
    fn swap_orm_names(&mut self) {
        std::mem::swap(&mut self.orm_names, &mut self.module_orm_names);
    }

    /// Records the class `name` among the model classes of the file when its header gives it a
    /// `kind`, by `start` too when it is a class of the parsed file, and among the proven ones when
    /// `proven`.
    fn record_kind(&mut self, start: Option<TextSize>, name: &str, kind: Option<BaseKind>, proven: bool) {
        let Some(kind) = kind else {
            return;
        };
        self.kinds.insert(name.to_owned(), kind);
        if let Some(start) = start {
            self.class_kinds.insert(start, kind);
        }
        if proven {
            self.proven_models.insert(name.to_owned());
        }
    }

    /// The kind of the ORM base class of `class`, or of a model class of the file a base names.
    /// Odoo builds a model's class on the class that defines it, so the kind is what Python
    /// inherits through the bases: that of the first one, but a `root` kind only when none gives
    /// another.
    fn model_kind(&self, class: &ast::StmtClassDef) -> Option<BaseKind> {
        let kinds = class.bases().iter().filter_map(|base| {
            let name = tail_name(base)?;
            self.base_kind(base).or_else(|| self.file_kind(class, base, name))
        });
        kinds.min_by_key(|k| k.root)
    }

    /// The kind of the ORM model base class `base` names, if it names one.
    fn base_kind(&self, base: &Expr) -> Option<BaseKind> {
        let abstract_root = self.series.is_none_or(|s| s >= ABSTRACT_BASE_MODEL);
        if self.is_base_model(base) {
            let kind = if abstract_root {
                ModelKind::Abstract
            } else {
                ModelKind::Model
            };
            return Some(BaseKind { kind, root: true });
        }
        let kind = orm_kind(tail_name(base)?)?;
        let root = abstract_root && kind == ModelKind::Abstract;
        Some(BaseKind { kind, root })
    }

    /// Whether `base` is the ORM's `BaseModel`, under any name the file imports it by: from
    /// `models`, from `osv.orm` up to 12.0, or from `orm.models` from saas~18.1. Its last name
    /// alone proves nothing, as pydantic and some addons have a `BaseModel` of their own.
    fn is_base_model(&self, base: &Expr) -> bool {
        let path = module_state::imported_path(base, &self.orm_names);
        path.as_deref()
            .and_then(|p| p.split_once('.'))
            .is_some_and(|(_, p)| matches!(p, "models.BaseModel" | "osv.orm.BaseModel" | "orm.models.BaseModel"))
    }

    /// The kind of the model class of the file that `base`, whose last name is `name`, names at
    /// `class`. A class of the module body reads the root of `base` through its binding, whose
    /// value an assignment or an import does not give, and the last model class named `name` above
    /// it stands for a class in a block or nested in the bound one. A class below the module body,
    /// or of a file that does not parse, whose bindings are not read, takes that class too.
    fn file_kind(&self, class: &ast::StmtClassDef, base: &Expr, name: &str) -> Option<BaseKind> {
        let by_name = || self.kinds.get(name).copied();
        if !self.at_top(class) {
            return by_name();
        }
        match self.binding_at(class, module_state::root(base)?)? {
            TopBinding::Class(bound) if base.is_name_expr() => self.class_kinds.get(&bound.start()).copied(),
            TopBinding::Class(_) | TopBinding::BlockClass => by_name(),
            _ => None,
        }
    }

    /// Adds `class` to `naming_bases` when a base of it is one.
    fn join_naming_bases(&mut self, class: &ast::StmtClassDef) {
        if class
            .bases()
            .iter()
            .filter_map(tail_name)
            .any(|b| self.naming_bases.contains(b))
        {
            self.naming_bases.insert(class.name.to_string());
        }
    }

    /// The `plain_bases` of `class`, and the `plain_sources` beside them.
    fn plain_bases(&self, class: &ast::StmtClassDef) -> (Vec<String>, Vec<BaseSource>) {
        let plain = class.bases().iter().filter(|b| self.base_kind(b).is_none());
        plain
            .map(|b| {
                let name = b.as_name_expr().map_or("", |n| n.id.as_str()).to_owned();
                (name, self.base_source(class, b))
            })
            .unzip()
    }

    /// Where the name `base` starts from is bound at `class`: by the last statement of the module
    /// body that binds it and ends before the class. A class below the module body reads none, as
    /// what an `if`, a `try` or a function around it binds first is not read.
    fn base_source(&self, class: &ast::StmtClassDef, base: &Expr) -> BaseSource {
        let dotted = module_state::dotted(base);
        let Some(root) = module_state::root(base).filter(|_| self.at_top(class) && !dotted.contains("...")) else {
            return BaseSource::Unread;
        };
        match self.binding_at(class, root) {
            Some(TopBinding::Class(bound)) if base.is_name_expr() => BaseSource::Local(self.loc.at(&bound.name)),
            Some(TopBinding::Import { level, path }) => BaseSource::Imported {
                level: *level,
                path: module_state::imported_path(base, &[(root, path.clone())]).unwrap_or_default(),
            },
            _ => BaseSource::Unread,
        }
    }

    /// What the last statement of the module body that binds `name` and ends before `class` binds
    /// it to.
    fn binding_at(&self, class: &ast::StmtClassDef, name: &str) -> Option<&TopBinding<'ast>> {
        let bound = self
            .top_bindings
            .iter()
            .rfind(|b| b.end <= class.start() && b.binds(name));
        bound.map(|b| &b.binding)
    }

    /// Whether `class` is a statement of the module body.
    fn at_top(&self, class: &ast::StmtClassDef) -> bool {
        let at = class.start();
        self.top_bindings
            .iter()
            .any(|b| matches!(b.binding, TopBinding::Class(c) if c.start() == at))
    }

    /// Whether the module body binds the name of `class` to it last: see `ClassFact::importable`.
    fn importable(&self, class: &ast::StmtClassDef) -> bool {
        let last = self.top_bindings.iter().rfind(|b| b.binds(&class.name));
        last.is_some_and(|b| matches!(b.binding, TopBinding::Class(c) if c.start() == class.start()))
    }

    /// The sources of the `plain_bases` of `class` the scan does not read, and the names those it
    /// reads bind: the classes its file defines above it that can hold no field.
    fn read_bases(
        &self,
        class: &ast::StmtClassDef,
        plain_bases: &[String],
        sources: &[BaseSource],
    ) -> (Vec<BaseSource>, Vec<String>) {
        let mut opaque = vec![];
        let mut binds = vec![];
        for (base, source) in plain_bases.iter().zip(sources) {
            match self.fieldless.get(base.as_str()).filter(|f| f.end <= class.start()) {
                Some(fieldless) => binds.extend(fieldless.binds.iter().map(|n| private_name(n, base))),
                None => opaque.push(source.clone()),
            }
        }
        (opaque, binds)
    }

    /// `fact` with the model what a class says about it gives, when that gives one.
    fn named_model(&mut self, mut fact: ClassFact, mut naming: Naming, may_reach_orm: bool) -> Option<ClassFact> {
        // Read here rather than at `_name`, as only the last binding names the model. `falsy_named`
        // decides for a falsy literal, which a series from saas~18.1 replaces.
        self.facts.dynamic_models |= naming.named && naming.name.is_none() && !naming.falsy_name;
        // `registered` counts a non-literal `_register` in, which is safe for a class that has a
        // name but would give one to a class Odoo may leave out of the registry.
        naming.hidden.register |= fact
            .attr("_register")
            .is_some_and(|r| matches!(r.value, OptionValue::Other));
        naming.registers = fact.registered() && may_reach_orm;
        fact.table_hidden = naming.hidden.table;
        if naming.registers {
            self.facts.built_model_starts.extend(naming.built_start.take());
        }
        fact.model = self.model_name(&fact.class_name, &naming, &fact)?;
        fact.new_model = !fact.inherit.iter().any(|i| i.value == fact.model);
        fact.inherit_unknown |= naming.columns_hidden;
        Some(fact)
    }

    /// Records a class that is no model and has a base, which may be a field class.
    fn field_class(&mut self, class: &ast::StmtClassDef) {
        if class.bases().is_empty() {
            return;
        }
        let name = class.name.as_str();
        let mut fact = FieldClass {
            name: name.to_owned(),
            ftype: None,
            bases: vec![],
            own_init: binds_init(class),
        };
        for base in class.bases().iter().map(generic_origin) {
            match proven_type(base, name, &self.orm_names) {
                Some(ftype) => fact.ftype = fact.ftype.take().or(Some(ftype)),
                None => fact.bases.extend(tail_name(base).map(str::to_owned)),
            }
        }
        self.facts.field_classes.push(fact);
    }

    /// The model a class names: its `_name`, else the one Odoo derives in the module's series from
    /// `_inherit` and the class name. An unknown series reads it as before saas~18.1, and a class
    /// that the two readings name apart makes the file's models dynamic. A list with a non-literal
    /// entry hides the name before saas~18.1 and whether the model is new from it, so the class
    /// extends its first literal entry. Without a `_name` the scan reads, a class whose body hides
    /// `_name` or `_inherit`, or augments `_inherit`, gets no name. With no `_inherit`, or an empty
    /// one, only a class that `Naming::named_after_class` accepts gets the name of the class; in an
    /// unknown series, one that `Naming::named_by_file_base` accepts records both names a series
    /// from saas~14.4 may give it.
    fn model_name(&mut self, class_name: &str, naming: &Naming, fact: &ClassFact) -> Option<String> {
        let first = || fact.inherit.first().map(|i| i.value.clone());
        if naming.falsy_name {
            return self.falsy_named(class_name, naming, fact);
        }
        if naming.named {
            return naming.name.clone().or_else(first);
        }
        if naming.hidden.name || naming.hidden.inherit {
            return None;
        }
        let Some(count) = naming.listed(fact.inherit_unknown) else {
            if self.series.is_none() && naming.named_by_file_base() {
                self.file_base_readings(class_name, naming, fact);
            }
            return first().filter(|_| !matches!(naming.inherit, InheritShape::Added));
        };
        let earlier = if count == 1 {
            first()
        } else {
            Some(class_name.to_owned())
        };
        self.series_name(class_name, earlier, naming, fact)
    }

    /// Records the names a class of unknown series that the scan drops may take from saas~14.4 when
    /// it has no `_inherit` or an empty one: the class name verbatim up to 18.0, dotted after.
    fn file_base_readings(&mut self, class_name: &str, naming: &Naming, fact: &ClassFact) {
        if !matches!(naming.inherit, InheritShape::Absent | InheritShape::List(0)) {
            return;
        }
        self.unknown_series_reading(class_name.to_owned(), None, naming, fact);
        let later = dotted(class_name);
        if later != class_name {
            self.unknown_series_reading(later, None, naming, fact);
        }
    }

    /// The model of a class whose `_name` is a literal that tests false. From saas~18.1 Odoo gives a
    /// class it names from its own body the dotted class name instead, a reading an unknown series
    /// records, also for a class the scan reads through a base of its file. Otherwise an empty
    /// string names the model, and any other literal leaves the file's models dynamic and the class
    /// extending its first `_inherit` entry, none when augmented. A hidden `_inherit` does not stop
    /// the dotted name, while a hidden `_name` or `_register` does.
    fn falsy_named(&mut self, class_name: &str, naming: &Naming, fact: &ClassFact) -> Option<String> {
        let listed = !matches!(naming.inherit, InheritShape::Added);
        let earlier = naming
            .name
            .clone()
            .or_else(|| fact.inherit.first().filter(|_| listed).map(|i| i.value.clone()));
        if naming.named_after_class() && self.series.is_none_or(|s| s >= DOTTED_CLASS_NAME) {
            return self.series_name(class_name, earlier, naming, fact);
        }
        self.facts.dynamic_models |= naming.name.is_none();
        if self.series.is_none() && naming.named_by_file_base() {
            self.unknown_series_reading(dotted(class_name), earlier.as_deref(), naming, fact);
        }
        earlier
    }

    /// The name the module's series gives a class that saas~18.1 names after itself and an earlier
    /// series `earlier`. An unknown series takes `earlier` and records the other reading.
    fn series_name(
        &mut self,
        class_name: &str,
        earlier: Option<String>,
        naming: &Naming,
        fact: &ClassFact,
    ) -> Option<String> {
        match self.series {
            Some(series) if series >= DOTTED_CLASS_NAME => Some(dotted(class_name)),
            Some(_) => earlier,
            None => {
                self.unknown_series_reading(dotted(class_name), earlier.as_deref(), naming, fact);
                earlier
            }
        }
    }

    /// Records the reading of a class of unknown series that `earlier` does not take, the only name
    /// in doubt. One of the class's own parents is no such name: both readings need it from
    /// `depends`.
    fn unknown_series_reading(&mut self, later: String, earlier: Option<&str>, naming: &Naming, fact: &ClassFact) {
        if earlier == Some(later.as_str()) {
            return;
        }
        self.facts.dynamic_models = true;
        if naming.registers && !fact.inherit.iter().any(|parent| parent.value == later) {
            self.facts.built_model_names.push(later);
        }
    }

    /// What a method adds to its class: its name, whether it is `@api.private`, the `super()` calls
    /// it makes, whether it calls the method it overrides through `super()`, and for `init()` the
    /// views it creates.
    fn method_fact(&mut self, func: &ast::StmtFunctionDef, fact: &mut ClassFact) {
        method_name(func, fact);
        fact.defs.push(self.method_def(func));
        if func.name.as_str() == "init" {
            fact.views = self.init_views(func);
        }
        let class = fact.class_name.clone();
        let mut calls = SuperCalls::new(Outer::new(&class, func), records(fact));
        calls.visit_body(&func.body);
        self.method_checks(func, fact, &calls.calls);
        self.override_checks(func, &calls.calls);
        if calls_own(func.name.as_str(), &calls.calls) {
            fact.extended.push(func.name.to_string());
        }
        // A guarded call cannot fail, so only OD211 skips it: OD119 and OD223 still see an override.
        // No class defines `__getattr__` to end the chain: the AttributeError the last call raises
        // is what `__getattr__` owes its caller.
        let fails =
            |(method, (name, _, guarded)): &(&str, SuperCall)| !guarded && (*name != "__getattr__" || method != name);
        let spanned = |(_, (name, at, _)): (&str, SuperCall)| Spanned {
            value: name.to_owned(),
            pos: self.loc.pos(at),
        };
        let own = calls.calls.into_iter().map(|call| (func.name.as_str(), call));
        fact.super_calls.extend(own.filter(fails).map(spanned));
        // Python renames a `__name` call after the nested class, a name the lookup does not have.
        let dynamic = calls
            .dynamic
            .into_iter()
            .filter(|call| fails(call) && !mangled(call.1.0));
        fact.model_super_calls.extend(dynamic.map(spanned));
    }

    fn method_def(&self, func: &ast::StmtFunctionDef) -> MethodDef {
        let decorators = func.decorator_list.iter().map(|d| match &d.expression {
            Expr::Call(call) => module_state::dotted(&call.func),
            e => module_state::dotted(e),
        });
        let mut def = MethodDef {
            name: Spanned {
                value: func.name.to_string(),
                pos: self.loc.at(&func.name),
            },
            decorators: decorators.collect(),
            signature: None,
        };
        if def.decorators.iter().all(|d| keeps_arity(d)) {
            let unbound = def.decorators.iter().any(|d| d == "staticmethod");
            def.signature = Some(self.signature(&func.parameters, unbound));
        }
        def
    }

    fn signature(&self, params: &ast::Parameters, unbound: bool) -> Signature {
        signature(params, self.loc, unbound)
    }

    fn class_attrs(&mut self, targets: &[Expr], value: &Expr, fact: &mut ClassFact, naming: &mut Naming) {
        for target in targets.iter().filter_map(Expr::as_name_expr) {
            naming.hidden.read_again(target.id.as_str());
            match target.id.as_str() {
                name @ ("_name" | "_inherit") => self.naming_attr(name, value, fact, naming),
                "_order" | "_fold_name" | "_rec_name" | "_active_name" => {
                    naming.term(&target.id, self.term_fields(value));
                }
                // A field that must exist, as `_order` names, and the one `child_of` matches by
                // `parent_path` from saas~18.1.
                "_parent_name" => {
                    naming.term(&target.id, self.term_fields(value));
                    self.kept_attr(target, value, fact);
                }
                "_rec_names_search" => {
                    fact.rec_names_search = strings(value).into_iter().map(|s| self.spanned(s)).collect();
                }
                "_inherits" => self.inherits(value, fact, naming),
                "_columns" if self.series.is_none_or(|s| s < COLUMNS_END) => self.columns(value, fact, naming),
                _ => self.attr_or_field(target, value, fact),
            }
        }
    }

    fn augmented_naming(&mut self, stmt: &Stmt, fact: &mut ClassFact, naming: &mut Naming) {
        let Stmt::AugAssign(aug) = stmt else {
            return;
        };
        if let Some(target) = aug.target.as_name_expr() {
            let added = aug.op == ast::Operator::Add;
            self.augmented_attr(target.id.as_str(), &aug.value, added, fact, naming);
        }
    }

    /// Reads `_name` or `_inherit` augmented by `value`, `added` when by `+=`. The scan does not
    /// work out the result, so the class gets no name it may not have: `_name` builds one from what
    /// it held, and `_inherit` hides what it lists.
    fn augmented_attr(&mut self, name: &str, value: &Expr, added: bool, fact: &mut ClassFact, naming: &mut Naming) {
        match name {
            "_name" => naming.added_name(added),
            "_inherit" => self.added_inherit(value, added, fact, naming),
            _ => return,
        }
        self.naming_bases.insert(fact.class_name.clone());
    }

    /// Reads `_inherit` augmented by `value`. A `+=` to a list keeps the parents it held and adds the
    /// literal entries of a list or tuple `value`, while a string grows into another name.
    fn added_inherit(&self, value: &Expr, added: bool, fact: &mut ClassFact, naming: &mut Naming) {
        fact.inherit_unknown = true;
        let listed = matches!(
            naming.inherit,
            InheritShape::Absent | InheritShape::List(_) | InheritShape::Added
        );
        if !(added && listed) {
            fact.inherit.clear();
        } else if matches!(value, Expr::List(_) | Expr::Tuple(_)) {
            fact.inherit.extend(strings(value).into_iter().map(|s| self.spanned(s)));
        }
        naming.inherit = InheritShape::Added;
    }

    /// Reads `_name` or `_inherit`, either of which makes the class one of `naming_bases`.
    fn naming_attr(&mut self, name: &str, value: &Expr, fact: &mut ClassFact, naming: &mut Naming) {
        self.naming_bases.insert(fact.class_name.clone());
        if name == "_inherit" {
            naming.inherit = self.inherit(value, fact, naming.name.as_deref());
            return;
        }
        naming.named = true;
        naming.name = str_lit(value).map(str::to_owned);
        naming.falsy_name = record_eval::falsy(value);
        naming.built_start = built_name_start(value);
    }

    /// The string keys of `_columns`, each a field of unread type: the entry may be any column,
    /// computed or relational, so only its name is certain. They replace those of an earlier
    /// `_columns`, as the class keeps the last binding.
    fn columns(&self, value: &Expr, fact: &mut ClassFact, naming: &mut Naming) {
        let earlier = std::mem::take(&mut naming.columns);
        fact.fields.retain(|f| !earlier.contains(&f.pos));
        let Expr::Dict(dict) = value else {
            naming.columns_hidden = true;
            return;
        };
        naming.columns_hidden = false;
        for item in &dict.items {
            match item.key.as_ref().and_then(Expr::as_string_literal_expr) {
                Some(key) => {
                    let column = self.column(key);
                    naming.columns.push(column.pos);
                    fact.fields.push(column);
                }
                None => naming.columns_hidden = true,
            }
        }
    }

    fn column(&self, key: &ast::ExprStringLiteral) -> FieldFact {
        let pos = self.loc.at(key);
        FieldFact {
            name: key.value.to_str().to_owned(),
            name_pos: pos,
            ftype: UNREAD_TYPE.to_owned(),
            pos,
            comodel: None,
            inverse_name: None,
            related: None,
            methods: vec![],
            labels: vec![],
            unlabelled: vec![],
            paired: vec![],
            domain: vec![],
            domain_string: false,
            options: vec![],
            splat: true,
            keywords_hidden: true,
            lineage: vec![],
            rows: None,
        }
    }

    /// Any other class attribute: one that shapes the table, a company domain or a table query
    /// that is not a field, `_sql_constraints`, a constraint or an index, an alias of a method, or
    /// else a field.
    fn attr_or_field(&mut self, target: &ast::ExprName, value: &Expr, fact: &mut ClassFact) {
        match target.id.as_str() {
            "_table" => fact.table = Some(option_value(value)),
            "_parent_store" | "_auto" | "_log_access" | "_register" | "_date_name" | "_defaults" => {
                self.kept_attr(target, value, fact);
            }
            // Odoo registers a field under any attribute name, so a field so named replaces the
            // attribute or method and gives the model no table: `_auto_init` reads `_auto` alone.
            "_check_company_domain" | "_table_query" | "_table_sql" if field_call(value, self.known).is_none() => {
                self.method_attr(target, value, fact);
            }
            "_sql_constraints" => {
                self.diag(
                    "OD110",
                    target,
                    "_sql_constraints is ignored; declare models.Constraint, models.Index or models.UniqueIndex attributes instead",
                );
                self.sql_constraints(value, fact);
            }
            _ => self.value_attr(target, value, fact),
        }
    }

    /// Keeps a class attribute in `attrs`, with its value as far as the scan reads it.
    fn kept_attr(&self, target: &ast::ExprName, value: &Expr, fact: &mut ClassFact) {
        let attr = Spanned {
            value: option_value(value),
            pos: self.loc.at(target),
        };
        fact.attrs.push((target.id.to_string(), attr));
    }

    /// A class attribute whose name means nothing to Odoo: its value tells a constraint or an index
    /// from an alias of a method and from a field.
    fn value_attr(&mut self, target: &ast::ExprName, value: &Expr, fact: &mut ClassFact) {
        if is_table_object(value) {
            if let Some(definition) = value.as_call_expr().and_then(|c| c.arguments.args.first()) {
                let key = Some(target.id.to_string());
                self.definition(
                    DefinitionSource::TableObject,
                    key,
                    self.loc.at(target),
                    definition,
                    fact,
                );
            }
        } else if may_be_method(value, self.known) {
            self.method_attr(target, value, fact);
        } else {
            self.class_field(target, value, fact);
        }
    }

    /// Records a class attribute as a method, with what it calls: `attr_calls` tells which files a
    /// scan must read again once it knows its field classes.
    fn method_attr(&mut self, target: &ast::ExprName, value: &Expr, fact: &mut ClassFact) {
        alias_name(&target.id, value, fact);
        let called = value.as_call_expr().and_then(|c| tail_name(&c.func));
        self.facts.attr_calls.extend(called.map(str::to_owned));
    }

    /// The definition of each `(name, definition, message)` entry of a literal `_sql_constraints`,
    /// in place of those of an earlier one, as the class keeps the last binding. A value the scan
    /// does not read, or one that reads the earlier list, may keep its entries, so they stay.
    fn sql_constraints(&self, value: &Expr, fact: &mut ClassFact) {
        let entries = match value {
            Expr::List(l) => &l.elts,
            Expr::Tuple(t) => &t.elts,
            _ => return,
        };
        if !any_over_expr(value, |e| {
            e.as_name_expr().is_some_and(|n| n.id.as_str() == "_sql_constraints")
        }) {
            fact.definitions
                .retain(|d| d.source != DefinitionSource::SqlConstraints);
        }
        for entry in entries {
            if let Expr::Tuple(t) = entry
                && let Some(definition) = t.elts.get(1)
            {
                let key = t.elts.first().and_then(str_lit).map(str::to_owned);
                self.definition(
                    DefinitionSource::SqlConstraints,
                    key,
                    self.loc.at(entry),
                    definition,
                    fact,
                );
            }
        }
    }

    /// The columns a literal constraint or index definition names, each where the source spells it,
    /// or the definition alone when it has a key and names none or cannot be read, such as a lambda
    /// or a `%` format: either still replaces a definition of its key.
    fn definition(
        &self,
        source: DefinitionSource,
        key: Option<String>,
        at: Pos,
        definition: &Expr,
        fact: &mut ClassFact,
    ) {
        let columns = str_lit(definition)
            .and_then(sql::definition_columns)
            .unwrap_or_default();
        if columns.is_empty() && key.is_some() {
            fact.definitions.push(Definition {
                source,
                key,
                at,
                column: None,
            });
            return;
        }
        for (name, offset) in columns {
            let pos = source_offset(definition, offset).map_or_else(|| self.loc.at(definition), |o| self.loc.pos(o));
            fact.definitions.push(Definition {
                source,
                key: key.clone(),
                at,
                column: Some(Spanned { value: name, pos }),
            });
        }
    }

    /// The views `init()` creates with a literal `CREATE VIEW` it gives `SQL()` or `execute()`,
    /// directly or through a name it binds once. A literal read twice counts once.
    fn init_views(&self, func: &ast::StmtFunctionDef) -> Vec<SqlView> {
        let vars = QueryVars::of(func);
        let mut calls = Calls::default();
        calls.visit_body(&func.body);
        let mut seen = FxHashSet::default();
        let mut views = vec![];
        for call in calls.calls {
            let Some(source) = resolved_query(call, Some(&vars)).and_then(query_source) else {
                continue;
            };
            if !seen.insert(source.literal.start()) {
                continue;
            }
            if let Some(view) = sql::view(&source.text) {
                views.push(SqlView {
                    table: view.table,
                    names: view.names,
                    pos: self.loc.at(source.literal),
                });
            }
        }
        views
    }

    /// `_inherit = _name` extends the model the class names.
    fn inherit(&mut self, value: &Expr, fact: &mut ClassFact, name: Option<&str>) -> InheritShape {
        let literal = |elts: &[Expr]| elts.iter().all(Expr::is_string_literal_expr);
        fact.inherit_unknown = match value {
            Expr::Name(n) => n.id.as_str() != "_name" || name.is_none(),
            Expr::StringLiteral(_) => false,
            Expr::List(l) => !literal(&l.elts),
            Expr::Tuple(t) => !literal(&t.elts),
            _ => true,
        };
        fact.inherit = match (value, name) {
            (Expr::Name(n), Some(name)) if n.id.as_str() == "_name" => vec![Spanned {
                value: name.to_owned(),
                pos: self.loc.at(value),
            }],
            _ => strings(value).into_iter().map(|s| self.spanned(s)).collect(),
        };
        InheritShape::of(value)
    }

    /// The last `_inherits` replaces an earlier one, while the `delegate=True` fields add to its
    /// pairs at setup, wherever they stand: `Naming::settle` joins the two.
    fn inherits(&mut self, value: &Expr, fact: &mut ClassFact, naming: &mut Naming) {
        let Expr::Dict(d) = value else {
            fact.inherits_unknown = true;
            fact.delegations.clear();
            naming.inherits.clear();
            return;
        };
        naming.inherits = str_pairs(d);
        let entries: Vec<_> = d
            .items
            .iter()
            .map(|i| Some((str_lit(i.key.as_ref()?)?.to_owned(), i.value.as_string_literal_expr()?)))
            .collect();
        fact.inherits_unknown = entries.iter().any(Option::is_none);
        fact.delegations = entries
            .into_iter()
            .flatten()
            .map(|(parent, field)| (parent, self.spanned(field)))
            .collect();
    }

    /// The field of each `field [asc|desc]` term; a term that is an SQL expression is not one.
    fn term_fields(&self, value: &Expr) -> Vec<Spanned<String>> {
        let Some(s) = value.as_string_literal_expr() else {
            return vec![];
        };
        let pos = self.loc.at(s);
        let fields = s.value.to_str().split(',').filter_map(|term| {
            let field = term.split_whitespace().next().unwrap_or_default();
            let named = !field.is_empty() && field.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.');
            named.then(|| Spanned {
                value: field.to_owned(),
                pos,
            })
        });
        fields.collect()
    }

    fn class_field(&mut self, target: &ast::ExprName, value: &Expr, fact: &mut ClassFact) {
        let Some(field) = self.field_fact(target, value) else {
            return;
        };
        if is_delegate(value, self.known)
            && let Some(comodel) = &field.comodel
        {
            let pair = (comodel.value.clone(), field.name.clone());
            if !fact.inherits.contains(&pair) {
                fact.inherits.push(pair);
            }
        } else if may_delegate(value, self.known) {
            fact.delegate_unknown = true;
            fact.delegate_named |= field_call(value, self.known).is_some_and(|(_, call)| names_delegate(call));
        }
        fact.fields.push(field);
    }

    fn field_fact(&mut self, target: &ast::ExprName, value: &Expr) -> Option<FieldFact> {
        let (ftype, call) = field_call(value, self.known)?;
        let args = positional_args(call, self.known);
        let relational = matches!(ftype, "Many2one" | "One2many" | "Many2many");
        let positional = |i: usize| args.and_then(|a| a.get(i)?.as_string_literal_expr());
        let kw_str = |k: &str| keyword(call, k).and_then(|e| e.as_string_literal_expr());
        let comodel = kw_str("comodel_name").or_else(|| relational.then(|| positional(0)).flatten());
        let inverse_name = kw_str("inverse_name").or_else(|| (ftype == "One2many").then(|| positional(1)).flatten());
        if let Some(Expr::Call(default)) = keyword(call, "default")
            && matches!(tail_name(&default.func), Some("today" | "now" | "context_today"))
        {
            self.diag(
                "OD104",
                default,
                "this default is computed once at import; pass the function itself, e.g. default=fields.Date.today",
            );
        }
        if let Some(k) = keyword_arg(call, "group_operator") {
            let fix = renamed_keyword(call, k, "aggregator").map(|arg| self.loc.replace(arg, "aggregator"));
            self.fixed_diag("OD108", k, "group_operator is renamed aggregator", fix);
        }
        if let Some(k) = keyword_arg(call, "oldname") {
            self.api_use(Kind::FieldOption("oldname"), k);
        }
        if let Some(k) = keyword_arg(call, "track_visibility") {
            let fix = tracked(self.loc, call, k, self.track_scope);
            self.fixed_api_use(Kind::FieldOption("track_visibility"), k, fix);
        }
        let options = self.options(ftype, call, args.unwrap_or_default());
        let mut fact = FieldFact {
            name: target.id.to_string(),
            name_pos: self.loc.at(target),
            ftype: ftype.to_owned(),
            pos: self.loc.at(value),
            comodel: comodel.map(|s| self.spanned(s)),
            inverse_name: inverse_name.map(|s| self.spanned(s)),
            related: kw_str("related").map(|s| self.spanned(s)),
            methods: methods(&options),
            labels: selection_labels(ftype, call, args.unwrap_or_default()),
            unlabelled: sized_adds(ftype, call, 1),
            paired: sized_adds(ftype, call, 2),
            domain: keyword(call, "domain").map(|d| self.domain(d)).unwrap_or_default(),
            domain_string: keyword(call, "domain").is_some_and(|d| matches!(d, Expr::StringLiteral(_))),
            options,
            splat: hides_options(ftype, call) || args.is_none(),
            keywords_hidden: call.arguments.keywords.iter().any(|k| k.arg.is_none()) || args.is_none(),
            lineage: lineage(call, self.known),
            rows: None,
        };
        fact.rows = fact.may_be_many2many().then(|| rows(call, args));
        Some(fact)
    }

    fn options(&self, ftype: &str, call: &ast::ExprCall, args: &[Expr]) -> Vec<(String, Spanned<OptionValue>)> {
        let spanned = |e: &Expr| Spanned {
            value: option_value(e),
            pos: self.loc.at(e),
        };
        let positional = positional_names(ftype)
            .iter()
            .zip(args.iter().take_while(|a| !a.is_starred_expr()))
            .map(|(name, e)| ((*name).to_owned(), spanned(e)));
        let keywords = call
            .arguments
            .keywords
            .iter()
            .filter_map(|k| Some((k.arg.as_ref()?.to_string(), spanned(&k.value))));
        positional.chain(keywords).collect()
    }

    /// The fields a literal domain names, given as a list or as the text of one.
    fn domain(&self, expr: &Expr) -> Vec<Spanned<String>> {
        if let Expr::StringLiteral(s) = expr {
            let pos = self.loc.at(s);
            let fields = domain::parse(s.value.to_str()).unwrap_or_default();
            return fields.into_iter().map(|value| Spanned { value, pos }).collect();
        }
        domain::fields(expr)
            .unwrap_or_default()
            .into_iter()
            .map(|s| self.spanned(s))
            .collect()
    }

    /// The model of `self` in a model class other than a mixin, or of `env['x']`, through methods
    /// that keep the model.
    fn receiver_model(&self, expr: &Expr) -> Option<String> {
        match expr {
            Expr::Name(n) if n.id.as_str() == "self" => self.class_models.last().cloned().flatten(),
            Expr::Call(c) => match &*c.func {
                Expr::Attribute(a) if SAME_MODEL.contains(&a.attr.as_str()) => self.receiver_model(&a.value),
                _ => None,
            },
            _ => env_literal(expr).map(str::to_owned),
        }
    }

    fn domain_call(&mut self, call: &ast::ExprCall) {
        let Expr::Attribute(a) = &*call.func else { return };
        if !DOMAIN_METHODS.contains(&a.attr.as_str()) || !self.guarded.is_empty() {
            return;
        }
        let Some(model) = self.receiver_model(&a.value) else {
            return;
        };
        let Some(domain) = keyword(call, "domain").or_else(|| call.arguments.args.first()) else {
            return;
        };
        let fields = self.domain(domain);
        if !fields.is_empty() {
            self.facts.domains.push(DomainFact { model, fields });
        }
    }

    fn method_checks(&mut self, func: &ast::StmtFunctionDef, fact: &mut ClassFact, supers: &[(&str, TextSize, bool)]) {
        self.decorator_checks(func, fact);
        let name = func.name.as_str();
        if name == "fields_view_get" {
            self.diag(
                "OD113",
                &func.name,
                "fields_view_get() is removed; override _get_view() or get_views() instead",
            );
        }
        if name == "name_get" {
            self.diag(
                "OD106",
                &func.name,
                "name_get() is no longer called; override _compute_display_name() instead",
            );
        }
        self.api_definitions(func, supers);
        if SUPER_REQUIRED.contains(&name) && !calls_super(&fact.class_name, func) {
            self.diag(
                "OD105",
                &func.name,
                format!(
                    "{name}() override never calls super(), so other modules' overrides and the ORM itself are skipped"
                ),
            );
        }
    }

    /// The method definitions `api_table` has a row for: an override of its name, or an onchange
    /// returning its key in a literal dict. A reported override covers its `super()` calls of the
    /// method it overrides, which would report the same form again.
    fn api_definitions(&mut self, func: &ast::StmtFunctionDef, supers: &[(&str, TextSize, bool)]) {
        let name = func.name.as_str();
        let overridden = api_table::ROWS
            .iter()
            .find(|row| matches!(row.kind, Kind::Override(m) if m == name));
        if let Some((code, message)) = overridden.and_then(|row| api_table::stage(row, self.series)) {
            self.diag(code, &func.name, message);
            let same = supers.iter().filter(|(called, ..)| *called == name);
            self.covered_supers.extend(same.map(|(_, at, _)| *at));
        }
        let onchange = |d: &ast::Decorator| matches!(&d.expression, Expr::Call(c) if is_api(&c.func, "onchange"));
        if func.decorator_list.iter().any(onchange)
            && let Some(key) = method_body::returned_key(&func.body, "domain")
        {
            self.api_use(Kind::OnchangeKey("domain"), key);
        }
    }

    /// OD119 on an override whose result never reaches its callers, and OD117 and OD118 on a
    /// `create` that takes one dict at a time.
    fn override_checks(&mut self, func: &ast::StmtFunctionDef, supers: &[(&str, TextSize, bool)]) {
        let name = func.name.as_str();
        if matches!(name, "create" | "write" | "copy")
            && supers.iter().any(|(called, ..)| *called == name)
            && !method_body::returns_value(&func.body)
        {
            self.diag(
                "OD119",
                &func.name,
                format!(
                    "{name}() calls super() but returns nothing, so callers get None instead of {}; return what super().{name}() returns",
                    orm_result(name)
                ),
            );
        }
        if name == "create" {
            self.create_decorator_checks(func);
        }
    }

    fn create_decorator_checks(&mut self, func: &ast::StmtFunctionDef) {
        let Some(decorator) = func.decorator_list.iter().find(|d| is_api(&d.expression, "model")) else {
            return;
        };
        self.diag(
            "OD117",
            decorator,
            "@api.model on create() makes Odoo call it once per record; decorate it with @api.model_create_multi and take a list of dicts",
        );
        let params = &func.parameters;
        if let Some(vals) = params.posonlyargs.iter().chain(&params.args).nth(1)
            && method_body::reads_as_dict(&func.body, vals.parameter.name.as_str())
        {
            self.diag(
                "OD118",
                decorator,
                format!(
                    "@api.model on create() passes a list of dicts, so reading {} as one dict fails; decorate it with @api.model_create_multi and loop over the list",
                    vals.parameter.name
                ),
            );
        }
    }

    /// OD120: Odoo evaluates each key in a lambda that takes the method's parameters, unless the
    /// legacy `skiparg` keys on the arguments instead. The globals of the lambda depend on the
    /// series, so `checks.rs` decides.
    fn cache_key_checks(&mut self, func: &ast::StmtFunctionDef, call: &ast::ExprCall) {
        if !matches!(tail_name(&call.func), Some("ormcache" | "ormcache_context")) || keyword(call, "skiparg").is_some()
        {
            return;
        }
        let params: Vec<&str> = func.parameters.iter().map(|p| p.name().as_str()).collect();
        for key in call.arguments.args.iter().filter_map(Expr::as_string_literal_expr) {
            for name in method_body::unknown_key_names(key.value.to_str(), &params).unwrap_or_default() {
                let message = format!(
                    "'{name}' in an ormcache key is not a parameter of {}(), so every call raises NameError; key on a parameter or on self",
                    func.name
                );
                let diag = RawDiag::new("OD120", self.loc.at(key), message);
                self.facts.cache_key_names.push((name, diag));
            }
        }
    }

    /// The compute methods of the class that can leave a field they compute unassigned on a record,
    /// with those fields; `checks.rs` keeps the fields that raise once every definition is merged.
    fn unassigned_computes(&self, class: &ast::StmtClassDef, fact: &ClassFact) -> Vec<(Spanned<String>, Vec<String>)> {
        let mut unassigned: Vec<(&ast::StmtFunctionDef, Vec<String>)> = vec![];
        for field in &fact.fields {
            let Some(func) = compute_method(class, field) else {
                continue;
            };
            if !method_body::leaves_unassigned(&func.body, &field.name, &field.ftype) {
                continue;
            }
            match unassigned.iter_mut().find(|(f, _)| std::ptr::eq(*f, func)) {
                Some((_, fields)) if !fields.contains(&field.name) => fields.push(field.name.clone()),
                Some(_) => {}
                None => unassigned.push((func, vec![field.name.clone()])),
            }
        }
        let at = |func: &ast::StmtFunctionDef| Spanned {
            value: func.name.to_string(),
            pos: self.loc.at(&func.name),
        };
        unassigned
            .into_iter()
            .map(|(func, fields)| (at(func), fields))
            .collect()
    }

    fn decorator_checks(&mut self, func: &ast::StmtFunctionDef, fact: &mut ClassFact) {
        for decorator in &func.decorator_list {
            match &decorator.expression {
                Expr::Call(call) => {
                    self.decorator_paths(func.name.as_str(), call, fact);
                    self.cache_key_checks(func, call);
                }
                Expr::Attribute(a)
                    if is_api(&decorator.expression, "multi") || is_api(&decorator.expression, "one") =>
                {
                    // `@api.one` returned a list of the results, so dropping it changes what callers get.
                    let fix = (a.attr.as_str() == "multi")
                        .then(|| {
                            self.loc
                                .remove_line(decorator)
                                .or_else(|| self.loc.remove_before_comment(decorator))
                        })
                        .flatten();
                    if let (Some(_), Expr::Name(name)) = (&fix, &*a.value) {
                        self.removed_multis.push((self.facts.diags.len(), name.range()));
                    }
                    self.fixed_diag(
                        "OD107",
                        decorator,
                        format!("@api.{} no longer exists; methods always receive a recordset", a.attr),
                        fix,
                    );
                }
                _ => {}
            }
        }
    }

    /// The names given to `@api.depends`, `@api.onchange` and `@api.constrains`. The last two match
    /// field names only, so a dotted one is no path to resolve.
    fn decorator_paths(&mut self, method: &str, call: &ast::ExprCall, fact: &mut ClassFact) {
        let Some(kind @ ("depends" | "onchange" | "constrains")) = tail_name(&call.func) else {
            return;
        };
        let mut depends = vec![];
        for s in call.arguments.args.iter().filter_map(Expr::as_string_literal_expr) {
            let path = s.value.to_str();
            if kind == "depends" {
                if path.split('.').any(|segment| segment == "id") {
                    self.diag("OD114", s, depends_on_id(path));
                }
                depends.push(self.spanned(s));
            } else if path.contains('.') {
                self.diag("OD115", s, dotted_name(kind, path));
            } else {
                fact.paths.push(self.spanned(s));
            }
        }
        if !depends.is_empty() {
            fact.depends.push((method.to_owned(), depends));
        }
    }

    /// Routes take their parameters from the request, and public model methods from RPC callers,
    /// unless `@api.private` keeps them from RPC.
    fn flows(&mut self, func: &ast::StmtFunctionDef, routing: Option<&Routing>) {
        let decorated = |name: &str| {
            func.decorator_list.iter().any(|d| match &d.expression {
                Expr::Call(call) => tail_name(&call.func) == Some(name),
                e => tail_name(e) == Some(name),
            })
        };
        let records = record_params(&merged_urls(func, routing));
        let params = if decorated("route") {
            Params::Route(&records)
        } else if matches!(self.owners.last(), Some(Some(Receiver::Model(_))))
            && !func.name.starts_with('_')
            && !decorated("private")
        {
            Params::Rpc
        } else {
            Params::None
        };
        let owner = self.owners.last().cloned().flatten();
        let names = taint::FileNames {
            odoo: &self.odoo_names,
            collections: &self.collections,
            domain_joins: &self.domain_joins,
        };
        let found = taint::function(func, params, owner, self.series, &names, self.loc, self.taint);
        let signed_in = signed_in(func, routing, self.inherits_auth());
        self.facts.diags.extend(found.diags);
        let granted = found.granted.into_iter().map(|d| (signed_in, d));
        self.facts.granted_attachments.extend(granted);
        self.facts
            .flows
            .extend(found.summary.map(|s| FlowSummary { signed_in, ..s }));
    }

    /// The routing Odoo merges for a method of a class at the top of the file.
    fn routing(&self, func: &ast::StmtFunctionDef) -> Option<Routing> {
        let ([Some(Receiver::Class(_))], Some(start)) = (self.owners.as_slice(), self.class_start) else {
            return None;
        };
        self.scope.routing(start, &func.name)
    }

    /// Whether a method of a class at the top of the file may take its auth from a base. It matters
    /// only without routing, where the base is one the scan does not read, so its auth is unknown.
    fn inherits_auth(&self) -> bool {
        let ([Some(Receiver::Class(_))], Some(start)) = (self.owners.as_slice(), self.class_start) else {
            return false;
        };
        let class = self.facts.controllers.iter().find(|c| c.start == start);
        class.is_some_and(|c| {
            c.bases
                .iter()
                .any(|b| !matches!(b, ClassBase::Root | ClassBase::Object))
        })
    }

    fn route_checks(&mut self, func: &ast::StmtFunctionDef, routing: Option<&Routing>) {
        let urls = merged_urls(func, routing);
        let records = converted_records(&urls);
        let mut body = None;
        for decorator in &func.decorator_list {
            if let Expr::Call(call) = &decorator.expression
                && tail_name(&call.func) == Some("route")
            {
                let body = body.get_or_insert_with(|| RouteBody::of(func, &records));
                self.route_check(func, call, routing, body);
            }
        }
    }

    fn route_check(
        &mut self,
        func: &ast::StmtFunctionDef,
        call: &ast::ExprCall,
        routing: Option<&Routing>,
        body: &RouteBody,
    ) {
        let auth = merged_auth(call, routing);
        self.route_sudo(func, auth);
        self.route_type(call, routing);
        self.route_get_writes(func, call, routing, body);
        self.route_cors(call);
        self.route_no_user(func, auth, body);
    }

    fn route_sudo(&mut self, func: &ast::StmtFunctionDef, auth: &str) {
        if !matches!(auth, "public" | "none") {
            return;
        }
        let what = match superuser::escalation(&func.body, self.series) {
            Some(Escalation::Sudo) => "calls sudo()".to_owned(),
            Some(Escalation::Switch(form)) => format!("runs as superuser through {form}"),
            None => return,
        };
        self.diag("OD111", &func.name, format!("route with auth='{auth}' {what}; check that every record it reads or writes is filtered by an access check"));
    }

    /// OD125 reads the route's own `type`, while Odoo keeps the type the route it overrides has,
    /// which decides whether it checks a CSRF token.
    fn route_type(&mut self, call: &ast::ExprCall, routing: Option<&Routing>) {
        if let Some(k) = keyword_arg(call, "type").filter(|k| str_lit(&k.value) == Some("json")) {
            let fix = plain_quote(self.loc, &k.value)
                .map(|quote| self.loc.replace(k.value.range(), &format!("{quote}jsonrpc{quote}")));
            self.fixed_api_use(Kind::RouteType("json"), k, fix);
        }
        if merged_type(call, routing).is_none_or(|kind| kind == "http") {
            self.route_csrf(call);
        }
    }

    fn route_csrf(&mut self, call: &ast::ExprCall) {
        if let Some(k) = csrf_off(call) {
            self.diag(
                "OD112",
                k,
                "csrf=False lets other sites submit this form on the user's behalf",
            );
        }
    }

    /// A route with no URL the scan reads is an override of a route it does not, whose methods it
    /// does not know either.
    fn route_get_writes(
        &mut self,
        func: &ast::StmtFunctionDef,
        call: &ast::ExprCall,
        routing: Option<&Routing>,
        body: &RouteBody,
    ) {
        let http = merged_type(call, routing) == Some("http");
        let open = http && merged_has_url(call, routing) && merged_accepts_get(call, routing);
        if !open || merged_csrf_off(call, routing) || body.checks_token {
            return;
        }
        if let Some(write) = body.unguarded_write {
            self.diag(
                "OD127",
                &func.name,
                format!("route accepts GET, on which Odoo checks no CSRF token, and calls {write}(); restrict it with methods=['POST'] or check a token"),
            );
        }
    }

    fn route_cors(&mut self, call: &ast::ExprCall) {
        if let Some(k) = keyword_arg(call, "cors")
            && str_lit(&k.value) == Some("*")
        {
            self.diag(
                "OD128",
                k,
                "cors='*' lets a script on any site call this route and read its response; name the origin that needs it",
            );
        }
    }

    fn route_no_user(&mut self, func: &ast::StmtFunctionDef, auth: &str, body: &RouteBody) {
        if auth != "none" || body.sets_user {
            return;
        }
        let what = if body.reads_user {
            "reads request.env.user, which is empty as the route runs with no user".to_owned()
        } else if let Some(write) = body.write {
            format!("calls {write}(), but runs with no user, so the write belongs to no one")
        } else {
            return;
        };
        self.diag(
            "OD129",
            &func.name,
            format!("route with auth='none' {what}; use auth='public' or set the user with request.update_env()"),
        );
    }

    fn file_mention(&mut self, s: &ast::ExprStringLiteral) {
        let text = s.value.to_str();
        if names_data_file(text) {
            let base = text.rsplit(['/', '\\']).next().unwrap_or(text);
            self.facts.file_mentions.push(base.to_owned());
            self.facts.path_mentions.extend(addons_file(&[text]));
        }
    }

    /// The files a call names over its arguments, as `convert_file(env, "sale", "data/a.xml", {})`
    /// and `get_module_resource("sale", "data", "a.xml")` do: each run of literals up to the name
    /// of a file.
    fn split_paths(&mut self, call: &ast::ExprCall) {
        let mut run = vec![];
        for arg in call.arguments.iter_source_order() {
            let Some(text) = str_lit(arg.value()) else {
                run.clear();
                continue;
            };
            run.push(text);
            if names_data_file(text) {
                // `file_mention` reads a name that stands alone.
                if run.len() > 1 {
                    self.facts.path_mentions.extend(addons_file(&run));
                }
                run.clear();
            }
        }
    }

    fn call_checks(&mut self, call: &'ast ast::ExprCall, expr: &Expr) {
        let formatted = call.arguments.args.first().is_some_and(is_formatted_string);
        match &*call.func {
            Expr::Attribute(a) if is_cursor(&a.value) && matches!(a.attr.as_str(), "execute" | "commit") => {
                self.cursor_call(a.attr.as_str(), call, expr, formatted);
            }
            func if matches!(tail_name(func), Some("_" | "_lt")) && formatted => {
                self.diag(
                    "OD102",
                    expr,
                    "format after translating: _(\"Hello %s\", name), not _(\"Hello %s\" % name)",
                );
            }
            _ => {}
        }
        self.translation_at_import(call, expr);
        self.translation_arguments(call, expr);
        self.api_calls(call);
        self.domain_call(call);
        self.id_refs(call, expr);
        self.sql_columns(call);
        self.added_columns(call);
        self.created_views(call);
        self.update_env_user(call);
        self.tour_names(call);
        self.split_paths(call);
    }

    /// OD132 on `_()` run at import, where no context, `self` or request gives a language, so it
    /// returns the source untranslated (18.0 `odoo/tools/translate.py`, `_get_lang()`).
    fn translation_at_import(&mut self, call: &ast::ExprCall, expr: &Expr) {
        let bare = matches!(&*call.func, Expr::Name(n) if n.id.as_str() == "_");
        if bare && self.deferred == 0 && self.eager_translator {
            self.diag(
                "OD132",
                expr,
                "_() runs at import, where no language is known, so the text stays untranslated; use _lt(), or a plain string for a field attribute",
            );
        }
    }

    /// OD133 on `_()` or `_lt()` given arguments its literal message cannot be formatted with. The
    /// source is formatted outside the `try` that catches a bad translation, so this raises or prints
    /// the arguments wrong in every language, and `_lt()` does so when the text is used (18.0
    /// `odoo/tools/translate.py`, `get_translation()`). Arguments `*` or `**` unpack are unknown.
    fn translation_arguments(&mut self, call: &ast::ExprCall, expr: &Expr) {
        let lazy = match tail_name(&call.func) {
            Some("_") => false,
            Some("_lt") => true,
            _ => return,
        };
        let Some((message, given)) = call.arguments.args.split_first() else {
            return;
        };
        let Some(text) = str_lit(message) else {
            return;
        };
        let keywords: Option<Vec<&str>> = call
            .arguments
            .keywords
            .iter()
            .map(|k| k.arg.as_ref().map(ast::Identifier::as_str))
            .filter(|name| !(lazy && matches!(name, Some("_module" | "_default_lang"))))
            .collect();
        let Some(keywords) = keywords.filter(|_| !given.iter().any(Expr::is_starred_expr)) else {
            return;
        };
        if let Some(problem) = translation_mismatch(text, given.len(), &keywords) {
            self.diag("OD133", expr, problem);
        }
    }

    /// The tours a browser test runs. `start_tour()` starts its `tour_name` and waits for it to be
    /// ready unless both `code=` and `ready=` replace that (18.0 `odoo/tests/common.py:2496-2509`),
    /// and the code and ready check given to `browser_js()` name theirs in calls to `odoo`. A test
    /// that `@skip` decorates never runs.
    fn tour_names(&mut self, call: &ast::ExprCall) {
        let Expr::Attribute(method) = &*call.func else {
            return;
        };
        if self.skipped > 0 {
            return;
        }
        match method.attr.as_str() {
            "start_tour" => {
                let unpacked = call.arguments.keywords.iter().any(|k| k.arg.is_none());
                let replaced = keyword(call, "code").is_some() && keyword(call, "ready").is_some();
                let name = call.arguments.find_argument_value("tour_name", 1);
                if let Some(name) = name.and_then(Expr::as_string_literal_expr)
                    && !unpacked
                    && !replaced
                {
                    let name = self.spanned(name);
                    self.facts.tour_names.push(name);
                }
            }
            "browser_js" => self.browser_js_tours(call),
            _ => {}
        }
    }

    /// The tours that the code and the ready check of a `browser_js()` call start or wait for, each
    /// once.
    fn browser_js_tours(&mut self, call: &ast::ExprCall) {
        let mut names: Vec<Spanned<String>> = vec![];
        let args = &call.arguments;
        for literal in [
            args.find_argument_value("code", 1),
            args.find_argument_value("ready", 2),
        ]
        .into_iter()
        .flatten()
        {
            let Some(text) = str_lit(literal) else {
                continue;
            };
            for (name, at) in tour_calls(text) {
                if names.iter().all(|n| n.value != name) {
                    let pos = source_offset(literal, at).map_or_else(|| self.loc.at(literal), |o| self.loc.pos(o));
                    names.push(Spanned { value: name, pos });
                }
            }
        }
        self.facts.tour_names.extend(names);
    }

    /// OD130 on `update_env()` with a user, which runs the rest of the request as that user (18.0
    /// `odoo/http.py:1702-1712`). In a user setter it is the override or the caller that is reported.
    fn update_env_user(&mut self, call: &ast::ExprCall) {
        if self.in_user_setter || tail_name(&call.func) != Some("update_env") {
            return;
        }
        let user = call.arguments.find_argument_value("user", 0);
        if user.is_some_and(switches_user) {
            self.diag(
                "OD130",
                call,
                "update_env() switches the request to another user; check that the caller has proven to be that user",
            );
        }
    }

    /// OD130 on `request.session.uid = ...`, the `uid` key of the session (18.0
    /// `odoo/http.py:1058-1062`), which later requests of the browser run as, and on `request.uid =
    /// ...`, which runs the rest of the request as that user before `REQUEST_UID_END`. Putting back
    /// a `request.uid` the body saved switches to no other user, as 15.0's web login does after a
    /// failed one.
    fn session_uid(&mut self, assign: &'ast ast::StmtAssign) {
        if self.in_user_setter || !switches_user(&assign.value) {
            return;
        }
        let restores = self
            .query_vars
            .as_ref()
            .is_some_and(|vars| superuser::is_request_uid(vars.value(&assign.value)));
        let request_uid = !restores && self.series.is_none_or(|s| s < superuser::REQUEST_UID_END);
        for target in &assign.targets {
            let message = if is_session_uid(target) {
                "assigning the session's uid switches the user the browser's requests run as; check that the caller has proven to be that user"
            } else if request_uid && superuser::is_request_uid(target) {
                "assigning request.uid switches the request to another user; check that the caller has proven to be that user"
            } else {
                continue;
            };
            self.diag("OD130", target, message);
        }
    }

    /// OD130 on an override of `_auth_method_*()` of `ir.http`, which Odoo calls to set the user of
    /// every route of that auth (18.0 `odoo/addons/base/models/ir_http.py:272`).
    fn auth_method_override(&mut self, func: &ast::StmtFunctionDef) {
        let Some(auth) = func.name.strip_prefix("_auth_method_") else {
            return;
        };
        let ir_http = matches!(self.owners.last(), Some(Some(Receiver::Model(m))) if m == "ir.http");
        let inherited = matches!(self.class_facts.last(), Some(Some(i)) if !self.facts.classes[*i].new_model);
        if ir_http && inherited {
            self.diag(
                "OD130",
                &func.name,
                format!("_auth_method_{auth}() decides which user every route with auth='{auth}' runs as; check that it sets only a user the request has proven to be"),
            );
        }
    }

    /// OD131 on `==` or `!=` between two secrets, which takes longer the more of the secret a guess
    /// gets right.
    fn secret_compare(&mut self, compare: &'ast ast::ExprCompare) {
        let mut pairs = compare.ops.iter().zip(compare.operands.windows(2));
        let found =
            pairs.find(|(op, pair)| matches!(op, CmpOp::Eq | CmpOp::NotEq) && self.leaks_secret(&pair[0], &pair[1]));
        if let Some((op, _)) = found {
            self.diag(
                "OD131",
                compare,
                format!("{op} between secrets takes longer the more of the secret a guess gets right, which lets a caller find it a character at a time; compare them with consteq() or hmac.compare_digest()"),
            );
        }
    }

    /// Whether `a` and `b` are two secrets a caller may time the compare of. A field against the
    /// value a change sets it to tells only whether it changes, which a user who may set it knows.
    /// The signatures of two records hold nothing a caller sends.
    fn leaks_secret(&self, a: &'ast Expr, b: &'ast Expr) -> bool {
        let (Some(x), Some(y)) = (secret_word(a), secret_word(b)) else {
            return false;
        };
        let changed = self
            .change_check
            .as_ref()
            .is_some_and(|check| self.changes_field(check, a, b));
        !changed && !(x == "signature" && y == "signature" && same_source(a, b))
    }

    /// Whether `a` and `b`, directly or through a local bound once, tell only whether a field `f`
    /// changes: `f` read twice, as before and after `super().write()` or on a record and on its
    /// `_origin`, the stored record behind an onchange's new one of the form's values (18.0
    /// `addons/web/models/models.py:982-989`); `f` against `vals['f']` or `vals.get('f')`; or in an
    /// onchange, `f` of `self` or of a record of it a loop takes against a local named `f`.
    fn changes_field(&self, check: &ChangeCheck, a: &'ast Expr, b: &'ast Expr) -> bool {
        let value = |e: &'ast Expr| self.query_vars.as_ref().map_or(e, |vars| vars.value(e));
        let field = |e: &'ast Expr| value(e).as_attribute_expr();
        if let (Some(x), Some(y)) = (field(a), field(b))
            && x.attr.as_str() == y.attr.as_str()
        {
            return true;
        }
        let sets = |stored: &'ast Expr, set: &'ast Expr| {
            let Some(stored) = field(stored) else {
                return false;
            };
            let f = stored.attr.as_str();
            check.vals.is_some_and(|vals| vals_key(value(set), vals) == Some(f))
                || check.onchange
                    && check.holds_form(&stored.value)
                    && matches!(set, Expr::Name(n) if n.id.as_str() == f)
        };
        sets(a, b) || sets(b, a)
    }

    /// OD125 and OD126 on `sudo()` given a user, with the rename to `with_user()` when it keeps
    /// what the call does.
    fn sudo_user(&mut self, call: &ast::ExprCall, a: &ast::ExprAttribute) {
        if a.attr.as_str() != "sudo" || !call.arguments.args.first().is_some_and(names_user) {
            return;
        }
        // `sudo` takes only `flag` and `with_user` only `user`, so an unpacked extra raises
        // under both names unless empty, when the call is `sudo(user)`. A plain extra raises
        // too, but says the author meant something the rename would not. An override of
        // `sudo` forwards its own user, which 13.0 callers pass as the flag: `with_user(False)`
        // would keep the superuser mode that `sudo(False)` leaves.
        let only_unpacked_extras = call.arguments.args[1..].iter().all(Expr::is_starred_expr)
            && call.arguments.keywords.iter().all(|k| k.arg.is_none());
        let fix = (only_unpacked_extras && !self.in_sudo).then(|| self.loc.replace(a.attr.range(), "with_user"));
        self.fixed_api_use(Kind::SudoUser, &a.attr, fix);
    }

    /// The calls `api_table` has a row for, but those of a method the class defines itself, and
    /// the method name of a `super()` call a reported override covers.
    fn api_calls(&mut self, call: &ast::ExprCall) {
        let Expr::Attribute(a) = &*call.func else { return };
        self.sudo_user(call, a);
        if self.own_method(&a.value, a.attr.as_str()) {
            return;
        }
        for row in api_table::ROWS {
            if self.covered_super(row.kind, a) {
                continue;
            }
            if let Some(range) = self.api_call_range(row.kind, call, a)
                && let Some((code, message)) = self.row_stage(row, call, a)
            {
                let fix = self.api_fix(row, call, a);
                if let (Some(fix), Some(method)) = (&fix, renamed_from(row.kind)) {
                    self.method_renames
                        .push((self.facts.diags.len(), method, fix.edits[0].clone()));
                }
                self.fixed_diag(code, &range, message, fix);
            }
        }
    }

    /// The rewrite of a call matching the row, where the form has one that does what the removed
    /// API did. A method renamed on `super()` would skip the overrides of the old method, and so
    /// would one that a class defines, which `withhold_overridden` and `lib.rs` see to.
    fn api_fix(&self, row: &api_table::Row, call: &ast::ExprCall, a: &ast::ExprAttribute) -> Option<Fix> {
        if matches!(row.kind, Kind::Keywords("message_post", _)) {
            return self.subtype_fix(call);
        }
        if matches!(&*a.value, Expr::Call(c) if is_super(&c.func)) {
            return None;
        }
        if row.kind == Kind::Method("check_access_rights") {
            return self.access_rights_fix(call, a);
        }
        renamed_method(row, call, self.series).map(|to| self.loc.replace(a.attr.range(), to))
    }

    /// The fix of `check_access_rights()`, which 18.0 runs as `check_access()` or, with a false
    /// `raise_exception`, `has_access()`, on an empty recordset (`odoo/models.py:4502-4519`). Only a
    /// literal flag says which, and the fix removes it with the argument. More than two arguments
    /// pass the flag twice or one the method does not take, so such a call stays.
    fn access_rights_fix(&self, call: &ast::ExprCall, a: &ast::ExprAttribute) -> Option<Fix> {
        let args = &call.arguments;
        let named = |k: &ast::Keyword| {
            k.arg
                .as_ref()
                .is_some_and(|n| matches!(n.as_str(), "operation" | "raise_exception"))
        };
        if args.args.iter().any(Expr::is_starred_expr) || !args.keywords.iter().all(named) || args.len() > 2 {
            return None;
        }
        let (flag, removal) = match (keyword_arg(call, "raise_exception"), args.args.get(1)) {
            (None, None) => return Some(self.loc.replace(a.attr.range(), "browse().check_access")),
            (Some(k), _) => (&k.value, keyword_removal(self.loc.src, call, k)),
            (None, Some(value)) => (value, argument_removal(self.loc.src, call, value.range())),
        };
        let (Expr::BooleanLiteral(raises), Some(removal)) = (flag, removal) else {
            return None;
        };
        let method = if raises.value {
            "browse().check_access"
        } else {
            "browse().has_access"
        };
        let mut edits = self.loc.replace(a.attr.range(), method).edits;
        edits.push(removal);
        Some(Fix::new(edits))
    }

    /// The fix of `message_post(subtype=)`, which 13.0 read as the XML id `subtype_xmlid=` takes,
    /// with `mail.` before one without a dot, and ignored beside `subtype_id=`, which loses to
    /// `subtype_xmlid=` in 18.0 (`addons/mail/models/mail_thread.py:2256-2259`). Only a literal
    /// shows whether it has a dot. Odoo's `message_post()` takes no positional argument, so a call
    /// passing one is to another method.
    fn subtype_fix(&self, call: &ast::ExprCall) -> Option<Fix> {
        let k = keyword_arg(call, "subtype")?;
        if !call.arguments.args.is_empty() || keyword_arg(call, "subtype_id").is_some() {
            return None;
        }
        let name = renamed_keyword(call, k, "subtype_xmlid")?;
        let value = str_lit(&k.value)?;
        let mut edits = self.loc.replace(name, "subtype_xmlid").edits;
        if !value.contains('.') {
            // 13.0 read an empty value as `mt_note`, so `mail.` alone would name no subtype.
            plain_quote(self.loc, &k.value).filter(|_| !value.is_empty())?;
            let quoted = k.value.start() + TextSize::new(1);
            edits.extend(self.loc.replace(TextRange::empty(quoted), "mail.").edits);
        }
        Some(Fix::new(edits))
    }

    /// The stage of a call matching the row, with the advice for the argument it passes.
    fn row_stage(
        &self,
        row: &api_table::Row,
        call: &ast::ExprCall,
        a: &ast::ExprAttribute,
    ) -> Option<(&'static str, String)> {
        if passes_false(row, call) {
            api_table::stage_if_false(row, self.series)
        } else if row.if_negative.is_some() && self.writes_negative(row.kind, call, a) {
            api_table::stage_if_negative(row, self.series)
        } else {
            api_table::stage(row, self.series)
        }
    }

    /// Whether the call writes a literal negative number as the field of a written-field row.
    fn writes_negative(&self, kind: Kind, call: &ast::ExprCall, a: &ast::ExprAttribute) -> bool {
        let Kind::WrittenField(model, field) = kind else {
            return false;
        };
        self.written_field(call, &a.value, model, field).is_some_and(|item| {
            matches!(&item.value, Expr::UnaryOp(u) if u.op == UnaryOp::USub && u.operand.is_number_literal_expr())
        })
    }

    /// The range to report when the call matches the row's form: the method name, the first
    /// keyword the row lists, or the key of the value it passes.
    fn api_call_range(&self, kind: Kind, call: &ast::ExprCall, a: &ast::ExprAttribute) -> Option<TextRange> {
        let method = a.attr.as_str();
        match kind {
            Kind::Method(m) if m == method => Some(a.attr.range()),
            Kind::RecordsetMethod(m) if m == method && self.on_recordset(&a.value) => Some(a.attr.range()),
            Kind::Keywords(m, names) if m == method => {
                names.iter().find_map(|name| keyword_arg(call, name)).map(Ranged::range)
            }
            _ => self.passed_key_range(kind, call, a),
        }
    }

    /// The range of the keyword or the dict key that the call passes for a row of a passed key.
    fn passed_key_range(&self, kind: Kind, call: &ast::ExprCall, a: &ast::ExprAttribute) -> Option<TextRange> {
        match (kind, a.attr.as_str()) {
            (Kind::ContextKey(key), "with_context") => context_key(call, key),
            (Kind::WrittenField(model, field), "create" | "write") => {
                let item = self.written_field(call, &a.value, model, field)?;
                item.key.as_ref().map(Ranged::range)
            }
            _ => None,
        }
    }

    /// The item that names `field` in the literal values a `create()` or `write()` on `model`
    /// writes: a dict, or the first dict of a list or tuple that names it.
    fn written_field<'c>(
        &self,
        call: &'c ast::ExprCall,
        receiver: &Expr,
        model: &str,
        field: &str,
    ) -> Option<&'c ast::DictItem> {
        if self.receiver_model(receiver).as_deref() != Some(model) {
            return None;
        }
        let values = call.arguments.args.first()?;
        let mut dicts = domain::items(values)
            .map_or(std::slice::from_ref(values), |items| items)
            .iter();
        dicts.find_map(|d| method_body::dict_item(d, field))
    }

    /// Whether the row is the call of the method a reported override overrides, at a `super()` call
    /// of that override. The keywords such a call passes stay reported, as they fail on their own.
    fn covered_super(&self, kind: Kind, a: &ast::ExprAttribute) -> bool {
        matches!(kind, Kind::Method(m) if m == a.attr.as_str()) && self.covered_supers.contains(&a.attr.start())
    }

    /// Whether `expr` is `self` in a method of a model class, mixins included, or a model the code
    /// names.
    fn on_recordset(&self, expr: &Expr) -> bool {
        (self_model(expr) && matches!(self.class_facts.last(), Some(Some(_)))) || self.receiver_model(expr).is_some()
    }

    /// Whether the call of `method` on `expr` runs the enclosing model class's own definition:
    /// `expr` is `self`, or the class's model, and the class defines `method` without calling the
    /// definition it overrides through `super()`, which may be the one Odoo removed.
    fn own_method(&self, expr: &Expr, method: &str) -> bool {
        let Some(&Some(class)) = self.class_facts.last() else {
            return false;
        };
        let class = &self.facts.classes[class];
        let named = |names: &[String]| names.iter().any(|m| m == method);
        named(&class.methods)
            && !named(&class.extended)
            && (self_model(expr) || self.receiver_model(expr).is_some_and(|model| model == class.model))
    }

    fn api_use(&mut self, kind: Kind, node: &impl Ranged) {
        self.fixed_api_use(kind, node, None);
    }

    fn fixed_api_use(&mut self, kind: Kind, node: &impl Ranged, fix: Option<Fix>) {
        if let Some((code, message)) = api_table::stage(api_table::row_of(kind), self.series) {
            self.fixed_diag(code, node, message, fix);
        }
    }

    /// One finding per import statement, for the first row whose package the statement imports and
    /// whose stage the series has reached, unless `falls_back` holds.
    fn api_imports(&mut self, stmt: &Stmt) {
        let modules = imported_modules(stmt);
        let found = api_table::ROWS.iter().find_map(|row| match row.kind {
            Kind::Import(package) if modules.iter().any(|m| under_package(m, package)) => {
                api_table::stage(row, self.series).map(|stage| (row, stage))
            }
            _ => None,
        });
        if let Some((row, (code, message))) = found
            && !self.falls_back(row, code)
        {
            self.diag(code, stmt, message);
        }
    }

    /// Whether the import is a fallback that never runs where it would fail or warn: one of a
    /// removed package behind a `try` that catches the `ImportError`, or any in a handler that runs
    /// only when the `try` failed to import the replacement, as `runs_on_failed_import` reads it.
    /// One that still loads warns all the same.
    fn falls_back(&self, row: &api_table::Row, code: &str) -> bool {
        (code == "OD126" && self.import_shims > 0)
            || row
                .replaced_by
                .is_some_and(|replacement| self.failed_imports.iter().any(|m| m == replacement))
    }

    fn request_attr(&mut self, a: &ast::ExprAttribute, expr: &Expr) {
        if a.attr.as_str() == "jsonrequest" && tail_name(&a.value) == Some("request") {
            self.api_use(Kind::RequestAttr("jsonrequest"), expr);
        }
    }

    /// The names of the views a `CREATE VIEW` creates, where `SQL()` spells it out or an
    /// `execute()` runs it, whichever cursor that is, when the literal head of the query spells
    /// them. A name that is `self._table` whole in a model class is the view of the class's model;
    /// another name it does not spell outside the `init()` or `_auto_init()` of a class may be any.
    fn created_views(&mut self, call: &'ast ast::ExprCall) {
        let Some(query) = resolved_query(call, self.query_vars.as_ref()) else {
            return;
        };
        let created = query_head(query).map(|head| sql::created_views(&head));
        for created in created.unwrap_or_default() {
            match created {
                Created::Named(table) if !self.facts.created_views.contains(&table) => {
                    self.facts.created_views.push(table);
                }
                Created::Named(_) => {}
                Created::FirstValue if first_value(query, call).is_some_and(is_own_table) => self.own_view(),
                Created::FirstValue | Created::Computed => self.facts.creates_any_view |= !self.in_view_maker,
            }
        }
    }

    /// A view `self._table` names: that of the model of the innermost class, or any view outside a
    /// view maker when the class is no model, whose `self` may be any model.
    fn own_view(&mut self) {
        match self.class_facts.last() {
            Some(&Some(class)) => self.facts.classes[class].own_view = true,
            _ => self.facts.creates_any_view |= !self.in_view_maker,
        }
    }

    /// The columns a `create_column()` call names with literals, or a literal `ALTER TABLE` adds
    /// where `SQL()` spells it out or a cursor runs it, whichever cursor that is.
    fn added_columns(&mut self, call: &'ast ast::ExprCall) {
        let literal = |i: usize| call.arguments.args.get(i).and_then(str_lit);
        let added = match &*call.func {
            func if tail_name(func) == Some("create_column") => match (literal(1), literal(2)) {
                (Some(table), Some(column)) => vec![(table.to_owned(), column.to_owned())],
                _ => vec![],
            },
            _ => resolved_query(call, self.query_vars.as_ref())
                .and_then(query_text)
                .map(|text| sql::added_columns(&text))
                .unwrap_or_default(),
        };
        for column in added {
            if !self.facts.added_columns.contains(&column) {
                self.facts.added_columns.push(column);
            }
        }
    }

    /// The query a call spells out or runs, unless it runs an Odoo `SQL()` value, which is read
    /// where it is built. Another `SQL()`, such as psycopg2's, is read only where an Odoo cursor
    /// runs it, since it may build a query for another database.
    fn sql_query(&self, call: &'ast ast::ExprCall) -> Option<&'ast Expr> {
        let arg = call.arguments.args.first()?;
        match &*call.func {
            func if self.odoo_sql(func) => Some(arg),
            Expr::Attribute(a) if self.runs_query(a) => {
                let value = self.query_vars.as_ref().map_or(arg, |v| v.value(arg));
                let built = matches!(value, Expr::Call(c) if self.odoo_sql(&c.func));
                (!built).then_some(value)
            }
            _ => None,
        }
    }

    /// Whether a call builds Odoo's `SQL`: its name starts from one an import of `odoo` binds, as
    /// `SQL`, `tools.SQL` or `odoo.tools.SQL` do and psycopg2's `sql.SQL` does not.
    fn odoo_sql(&self, func: &Expr) -> bool {
        tail_name(func) == Some("SQL") && module_state::root(func).is_some_and(|name| self.odoo_names.contains(&name))
    }

    /// `<cursor>.execute` on Odoo's database, or `<env>.execute_query`, which run the query they
    /// are given.
    fn runs_query(&self, method: &'ast ast::ExprAttribute) -> bool {
        match method.attr.as_str() {
            "execute" => {
                let self_cr = self.self_cursors.last().copied().unwrap_or_default();
                odoo_cursor(&method.value, self.query_vars.as_ref(), self_cr)
            }
            "execute_query" => tail_name(&method.value) == Some("env"),
            _ => false,
        }
    }

    /// The qualified columns of the query `SQL()` spells out, or that an Odoo cursor's `execute()` or
    /// `env.execute_query()` runs from a literal or from a name the function binds once to one.
    /// A literal run at several calls is read once.
    fn sql_columns(&mut self, call: &'ast ast::ExprCall) {
        let Some(source) = self.sql_query(call).and_then(query_source) else {
            return;
        };
        if !self.read_queries.insert(source.literal.start()) {
            return;
        }
        for column in sql::parse(&source.text).map(|q| q.columns).unwrap_or_default() {
            let pos = match source_offset(source.literal, column.at) {
                Some(offset) => self.loc.pos(offset),
                None => self.loc.at(source.literal),
            };
            self.facts.sql_columns.push(SqlColumn {
                table: column.table,
                column: column.column,
                text: column.text,
                pos,
                before_data: self.before_data,
                function: self.module_function.map(str::to_owned),
            });
        }
    }

    fn id_refs(&mut self, call: &ast::ExprCall, expr: &Expr) {
        let first = call.arguments.args.first().and_then(Expr::as_string_literal_expr);
        match &*call.func {
            _ if is_env_ref(call) => self.env_ref(call),
            Expr::Attribute(a) if a.attr.as_str() == "has_group" => first.into_iter().for_each(|s| self.group_refs(s)),
            _ if field_call(expr, self.known).is_some() => {
                if let Some(groups) = keyword(call, "groups").and_then(Expr::as_string_literal_expr) {
                    self.group_refs(groups);
                }
            }
            _ => {}
        }
    }

    fn env_ref(&mut self, call: &ast::ExprCall) {
        if raises_if_not_found(call)
            && let Some(id) = call.arguments.args.first().and_then(Expr::as_string_literal_expr)
            && id.value.to_str().contains('.')
        {
            let xml_ref = XmlRef {
                id: id.value.to_str().to_owned(),
                pos: self.loc.at(id),
            };
            match self.guarded.iter().cloned().reduce(join) {
                Some(proven) => self.facts.guarded_refs.push(GuardedRef { xml_ref, proven }),
                None => self.facts.xml_refs.push(xml_ref),
            }
        }
    }

    /// The ids in a comma-separated list of groups.
    fn group_refs(&mut self, s: &ast::ExprStringLiteral) {
        let pos = self.loc.at(s);
        let ids = s
            .value
            .to_str()
            .split(',')
            .map(|g| g.trim().trim_start_matches(['!', '-']));
        for id in ids.filter(|id| id.contains('.')) {
            self.facts.group_refs.push(XmlRef { id: id.to_owned(), pos });
        }
    }

    /// A commit on a cursor the function opens with a `.cursor()` call ends a transaction of its
    /// own, not the request's.
    fn cursor_call(&mut self, method: &str, call: &ast::ExprCall, expr: &Expr, formatted: bool) {
        let own = self.cursor_uses.last().is_some_and(|uses| uses.opened(call));
        match method {
            "execute" if formatted => self.diag(
                "OD101",
                expr,
                "query built by string formatting; pass parameters separately or build it with odoo.tools.SQL",
            ),
            "commit" if !own => self.diag(
                "OD103",
                expr,
                "do not commit the cursor; Odoo commits when the request ends and rolls back on error",
            ),
            _ => {}
        }
    }

    /// OD121 on each rollback of a cursor the function did not open, unless it also makes a commit
    /// OD103 reports, or Odoo calls it once the request has failed: `ir.http._handle_error()`, and
    /// `_handle_exception()` before 16.0, whose findings wait for the series of the module.
    fn rollback_checks(&mut self, func: &ast::StmtFunctionDef, uses: &CursorUse) {
        let ir_http = matches!(self.owners.last(), Some(Some(Receiver::Model(m))) if m == "ir.http");
        let name = func.name.as_str();
        if ir_http && name == "_handle_error" {
            return;
        }
        if uses.commits {
            return;
        }
        let diags = uses.rollbacks.iter().map(|call| {
            RawDiag::new(
                "OD121",
                self.loc.at(*call),
                "rolling back discards the whole transaction, the caller's work included, while the code carries on; raise an exception so that Odoo rolls back, or run the step that may fail under self.env.cr.savepoint()",
            )
        });
        if ir_http && name == "_handle_exception" {
            self.facts.legacy_hook_rollbacks.extend(diags);
        } else {
            self.facts.diags.extend(diags);
        }
    }

    /// OD122 on each literal write statement a method of the class runs without invalidating the
    /// cache itself or through another method of the class. A method in an `if`, `for`, `while`,
    /// `match`, `try` or `with` block counts both ways: whichever series runs it, a stale cache stays
    /// stale.
    fn sql_write_checks(&mut self, methods: &[&(&ast::StmtFunctionDef, CursorUse)], fact: Option<&ClassFact>) {
        let invalidating: Vec<&str> = methods
            .iter()
            .filter(|(_, uses)| uses.invalidates)
            .map(|(f, _)| f.name.as_str())
            .collect();
        let storage = fact.map(|f| field_methods(f, "init_storage")).unwrap_or_default();
        let inverses = fact.map(|f| field_methods(f, "inverse")).unwrap_or_default();
        let table = fact.and_then(model_table);
        for (func, uses) in methods {
            if cache_free(func, &storage)
                || uses.invalidates
                || uses.own_methods.iter().any(|m| invalidating.contains(m))
            {
                continue;
            }
            let fields: Vec<&str> = inverses
                .iter()
                .filter(|(m, _)| *m == func.name.as_str())
                .map(|(_, f)| *f)
                .collect();
            let series = self.series;
            let stale = uses
                .writes
                .iter()
                .filter(|w| leaves_stale(uses, w, table.as_deref(), &fields, series));
            for write in stale {
                self.diag(
                    "OD122",
                    write.call,
                    format!(
                        "{} on {} bypasses the ORM, so records this transaction already read keep stale values; call flush_model() before the query and invalidate_model() after it (flush() and invalidate_cache() before 16.0)",
                        write.verb, write.table
                    ),
                );
            }
        }
    }

    fn env_model(&mut self, sub: &ast::ExprSubscript) {
        if tail_name(&sub.value) == Some("env")
            && self.guarded.is_empty()
            && let Some(s) = sub.slice.as_string_literal_expr()
        {
            let spanned = self.spanned(s);
            self.facts.env_models.push(spanned);
        }
    }

    /// Visits `test`, then what runs when it holds and what runs when it does not.
    fn branches(&mut self, test: &'ast Expr, then: impl FnOnce(&mut Self), otherwise: impl FnOnce(&mut Self)) {
        self.visit_expr(test);
        let (opened, closed) = (self.holders.cover(test, true), self.holders.cover(test, false));
        self.guarded_by(opened, then);
        self.guarded_by(closed, otherwise);
    }

    fn guarded_by(&mut self, guard: Option<Proven>, visit: impl FnOnce(&mut Self)) {
        let depth = self.guarded.len();
        self.guarded.extend(guard);
        visit(self);
        self.guarded.truncate(depth);
    }

    /// Operands of an `and` after a guard run only once it passed.
    fn and_chain(&mut self, values: &'ast [Expr]) {
        let depth = self.guarded.len();
        for value in values {
            self.visit_expr(value);
            let guard = self.holders.cover(value, true);
            self.guarded.extend(guard);
        }
        self.guarded.truncate(depth);
    }

    fn private_attr(&mut self, a: &ast::ExprAttribute, expr: &Expr) {
        // Outside a model class `self` may be anything, so its `_cr` need not be the deprecated one.
        if matches!(self.model_classes.last(), None | Some(ClassModel::Plain))
            || !matches!(a.attr.as_str(), "_cr" | "_uid" | "_context")
            || !matches!(&*a.value, Expr::Name(n) if n.id.as_str() == "self")
        {
            return;
        }
        let public = &a.attr.as_str()[1..];
        // A write would set another attribute than the one `self.env` exposes.
        let fix = a
            .ctx
            .is_load()
            .then(|| self.loc.replace(a.attr.range(), &format!("env.{public}")));
        let mut diag = RawDiag::new(
            "OD109",
            self.loc.at(expr),
            format!("self.{} is deprecated; use self.env.{public}", a.attr),
        );
        diag.fix = fix;
        self.class_model_diag(diag);
    }

    /// Reports `diag` in the innermost class, or leaves it to `checks.rs` when only the index can
    /// tell whether the class is a model.
    fn class_model_diag(&mut self, diag: RawDiag) {
        match self.model_classes.last() {
            Some(ClassModel::ImportedBases(bases)) => {
                self.facts.imported_base_shortcuts.push((bases.clone(), diag));
            }
            _ => self.facts.diags.push(diag),
        }
    }

    /// What `class` is to OD109: a model class when `model`, else what its imported plain bases
    /// leave to the index. The import of a nested class is not read, so it stays plain.
    fn class_model(&self, class: &ast::StmtClassDef, model: bool) -> ClassModel {
        if model {
            return ClassModel::Model;
        }
        let (_, sources) = self.plain_bases(class);
        let imported: Vec<_> = sources
            .into_iter()
            .filter(|s| matches!(s, BaseSource::Imported { .. }))
            .collect();
        match imported.is_empty() {
            true => ClassModel::Plain,
            false => ClassModel::ImportedBases(imported),
        }
    }

    fn visit_class(&mut self, class: &'ast ast::StmtClassDef, stmt: &'ast Stmt) {
        let orm = self.model_kind(class).is_some();
        let fact = self.class_fact(class);
        let methods = class_methods(class);
        let branches = branch_methods(class);
        let all: Vec<_> = methods.iter().chain(&branches).collect();
        self.sql_write_checks(&all, fact.as_ref());
        let setup = if orm || fact.is_some() {
            setup_methods(&methods, &setup_roots(fact.as_ref(), self.series))
        } else {
            FxHashSet::default()
        };
        let model = fact
            .as_ref()
            .filter(|f| f.kind != ModelKind::Abstract)
            .map(|f| f.model.clone());
        let owner = match &fact {
            Some(f) => Receiver::Model(f.model.clone()),
            None => Receiver::Class(class.name.to_string()),
        };
        let class_start = self.class_start;
        self.class_start = class_start.or(Some(class.start()));
        self.owners.push(Some(owner));
        self.class_facts
            .push(fact.is_some().then_some(self.facts.classes.len()));
        let class_model = self.class_model(class, orm || fact.is_some());
        self.model_classes.push(class_model);
        self.setup_methods.push(setup);
        self.facts.classes.extend(fact);
        self.class_models.push(model);
        self.self_cursors.push(self_cursor(class));
        let attrs = std::mem::replace(&mut self.holders.attrs, GuardHolders::attrs_of(class));
        let skip = usize::from(class.decorator_list.iter().any(always_skips));
        self.skipped += skip;
        visitor::walk_stmt(self, stmt);
        self.skipped -= skip;
        self.holders.attrs = attrs;
        self.self_cursors.pop();
        self.class_models.pop();
        self.setup_methods.pop();
        self.class_facts.pop();
        self.model_classes.pop();
        self.owners.pop();
        self.class_start = class_start;
    }

    fn visit_function(&mut self, func: &'ast ast::StmtFunctionDef, stmt: &'ast Stmt) {
        let routing = self.routing(func);
        self.route_checks(func, routing.as_ref());
        let uses = CursorUse::scan(func, self.cursor_uses.last());
        self.rollback_checks(func, &uses);
        self.flows(func, routing.as_ref());
        self.auth_method_override(func);
        let model = matches!(self.owners.last(), Some(Some(Receiver::Model(_))));
        self.facts.diags.extend(orm_queries::check(func, model, self.loc));
        let saved = self.enter_function(func, model);
        self.owners.push(None);
        self.cursor_uses.push(uses);
        self.deferred += 1;
        visitor::walk_stmt(self, stmt);
        self.deferred -= 1;
        self.cursor_uses.pop();
        self.owners.pop();
        self.leave_function(saved);
    }

    /// Sets what holds in the body of `func`, a method of a model class when `model`, and returns
    /// what held before, for `leave_function`.
    fn enter_function(&mut self, func: &'ast ast::StmtFunctionDef, model: bool) -> FunctionState<'ast> {
        let outermost = self.query_vars.is_none();
        let names = if outermost {
            self.swap_orm_names();
            self.query_vars = Some(QueryVars::of(func));
            std::mem::take(&mut self.holders.names)
        } else {
            self.holders.names.clone()
        };
        let name = func.name.as_str();
        let in_class = matches!(self.owners.last(), Some(Some(_)));
        if self.owners.is_empty() {
            self.module_function = Some(name);
        }
        let skip = usize::from(func.decorator_list.iter().any(always_skips));
        self.skipped += skip;
        let saved = FunctionState {
            outermost,
            names,
            in_view_maker: self.in_view_maker,
            before_data: self.before_data,
            in_user_setter: self.in_user_setter,
            in_sudo: self.in_sudo,
            change_check: std::mem::replace(&mut self.change_check, checks_change(func).filter(|_| model)),
            skip,
        };
        self.in_view_maker |= in_class && matches!(name, "init" | "_auto_init");
        self.before_data |= in_class && self.setup_methods.last().is_some_and(|set| set.contains(name));
        self.in_user_setter |= name.starts_with("_auth_method_") || name == "update_env";
        self.in_sudo |= in_class && name == "sudo";
        saved
    }

    /// Restores what `enter_function` changed, once the visitor has left the function's body.
    fn leave_function(&mut self, saved: FunctionState<'ast>) {
        if self.owners.is_empty() {
            self.module_function = None;
        }
        self.skipped -= saved.skip;
        self.in_view_maker = saved.in_view_maker;
        self.before_data = saved.before_data;
        self.in_user_setter = saved.in_user_setter;
        self.in_sudo = saved.in_sudo;
        self.change_check = saved.change_check;
        self.holders.names = saved.names;
        if saved.outermost {
            self.swap_orm_names();
            self.query_vars = None;
        }
    }

    /// What the statements after `stmt` in its block run behind, if they run only once a guard has
    /// passed: an `if` that leaves or skips unless the thing is there, a `try` that looks up what
    /// the rest needs and skips from every handler, or a call that skips unless a module is
    /// installed.
    fn guards_rest(&self, stmt: &Stmt) -> Option<Proven> {
        match stmt {
            Stmt::If(i) if exits(&i.body) || skips(&i.body) => self.holders.cover(&i.test, false),
            Stmt::Try(t) => try_guards(t).map(|(_, after)| after),
            Stmt::Expr(e) => ensures_installed(&e.value).map(|m| one_way(vec![Subject::Module(m.to_owned())])),
            _ => None,
        }
    }

    /// A change check knows the records of `self` a loop takes, which hold the form's values in an
    /// onchange as `self` does.
    fn visit_for(&mut self, f: &'ast ast::StmtFor, stmt: &'ast Stmt) {
        self.holders.unbind(&f.target);
        let target = f.target.as_name_expr().map(|n| (n.id.as_str(), is_self(&f.iter)));
        let looped = match (&mut self.change_check, target) {
            (Some(check), Some(target)) => {
                check.loops.push(target);
                true
            }
            _ => false,
        };
        visitor::walk_stmt(self, stmt);
        if looped && let Some(check) = &mut self.change_check {
            check.loops.pop();
        }
        self.holders.rebind(stmt);
    }

    /// The handlers run once the lookup has failed, and `finally` runs either way.
    fn visit_try(&mut self, t: &'ast ast::StmtTry) {
        let (within, after) = try_guards(t).unzip();
        let shim = t.handlers.iter().any(imports::catches_import);
        self.import_shims += usize::from(shim);
        self.guarded_by(within, |v| v.visit_body(&t.body));
        self.import_shims -= usize::from(shim);
        self.visit_handlers(t);
        self.guarded_by(after, |v| v.visit_body(&t.orelse));
        self.visit_body(&t.finalbody);
    }

    /// A handler that runs only where an import of the `try` body failed, as `runs_on_failed_import`
    /// reads it, sees what the body imports in `failed_imports`.
    fn visit_handlers(&mut self, t: &'ast ast::StmtTry) {
        let tried = from_imports(&t.body);
        let quiet_body = only_imports_raise(&t.body);
        for handler in &t.handlers {
            let depth = self.failed_imports.len();
            if runs_on_failed_import(handler, quiet_body) {
                self.failed_imports.extend(tried.iter().cloned());
            }
            self.visit_except_handler(handler);
            self.failed_imports.truncate(depth);
        }
    }
}

impl<'ast> Visitor<'ast> for PyVisitor<'_, 'ast> {
    /// Statements after `if 'x' not in self.env: return` run only once the thing is there.
    fn visit_body(&mut self, body: &'ast [Stmt]) {
        let depth = self.guarded.len();
        for stmt in body {
            let guard = self.guards_rest(stmt);
            self.visit_stmt(stmt);
            self.guarded.extend(guard);
        }
        self.guarded.truncate(depth);
    }

    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        match stmt {
            Stmt::ClassDef(class) => return self.visit_class(class, stmt),
            Stmt::FunctionDef(func) => return self.visit_function(func, stmt),
            Stmt::If(i) => {
                return self.branches(
                    &i.test,
                    |v| v.visit_body(&i.body),
                    |v| i.elif_else_clauses.iter().for_each(|c| v.visit_elif_else_clause(c)),
                );
            }
            Stmt::Try(t) => return self.visit_try(t),
            Stmt::For(f) => return self.visit_for(f, stmt),
            Stmt::Assign(a) => self.session_uid(a),
            Stmt::Import(_) | Stmt::ImportFrom(_) => {
                self.api_imports(stmt);
                self.bind_orm_names(stmt);
            }
            _ => {}
        }
        visitor::walk_stmt(self, stmt);
        self.holders.rebind(stmt);
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        match expr {
            Expr::StringLiteral(s) => self.file_mention(s),
            Expr::Call(call) => self.call_checks(call, expr),
            Expr::BoolOp(b) if b.op == BoolOp::And => return self.and_chain(&b.values),
            Expr::If(i) => {
                return self.branches(&i.test, |v| v.visit_expr(&i.body), |v| v.visit_expr(&i.orelse));
            }
            Expr::Subscript(sub) => self.env_model(sub),
            Expr::Compare(c) => self.secret_compare(c),
            Expr::Attribute(a) => {
                self.private_attr(a, expr);
                self.request_attr(a, expr);
            }
            Expr::Lambda(_) => {
                self.deferred += 1;
                visitor::walk_expr(self, expr);
                self.deferred -= 1;
                return;
            }
            _ => {}
        }
        visitor::walk_expr(self, expr);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The imports that prove the ORM bases the class-name tests use.
    const ORM_IMPORTS: &str = "from odoo import fields, models\nfrom odoo.osv import osv\n";

    /// Class bodies that bind `_name`, `_inherit` or `_register` where neither reader takes the
    /// value, so that no class of them is named.
    const HIDING_BODIES: [&str; 13] = [
        "    for _ in range(1):\n        _inherit = 'a'",
        "    while FLAG:\n        _name = 'a'",
        "    for _name in NAMES:\n        pass",
        "    for _name in NAMES: pass",
        "    with f() as (x, _name):\n        pass",
        "    try:\n        pass\n    except E as _name:\n        pass",
        "    if FLAG:\n        for _name in NAMES:\n            pass",
        "    match FLAG:\n        case 1:\n            _name = 'a'",
        "    _inherit += ['a']",
        "    _register = True\n    del _register",
        "    _inherit = ['a']\n    _inherit += ['b']",
        "    _name = 'a'\n    _name += '.b'",
        "    _register = True\n    [_register] = [FLAG]",
    ];

    /// Class bodies that hide `_name` or `_inherit` beside a binding of them the readers take, which
    /// names no class either.
    const HIDING_READ_BODIES: [&str; 6] = [
        "    _inherit = ['x', 'y']\n    _name, _d = 'a', 'b'",
        "    _inherit = ['a']\n    for _name in NAMES: pass",
        "    _inherit = ['a']\n    if FLAG:\n        _name = 'b'",
        "    _inherit = ['a']\n    with f() as _inherit:\n        pass",
        "    _inherit = 'a'\n    for _ in range(1):\n        _inherit = 'b'",
        "    _inherit = (_inherit, d) = ['a', 'b']",
    ];

    /// Class bodies that bind a naming attribute where neither reader takes the value, yet some
    /// series names: a later plain `=` replaces the hidden binding, and a falsy `_name` reads no
    /// `_inherit` entry from saas~18.1.
    const SERIES_NAMED_BODIES: [&str; 9] = [
        "    for _ in range(1):\n        _inherit = 'b'\n    _inherit = 'a'",
        "    _name = None\n    _inherit = ['a']\n    _inherit += ['b']",
        "    _name = False\n    _inherit = ['a', 'b']\n    if FLAG:\n        _inherit = 'c'",
        "    _name = False\n    _inherit = ['a', 'b']\n    if FLAG:\n        _name = 'c'",
        "    _name = False\n    _inherit = ['a', 'b']\n    [_register] = [False]",
        "    _name = False\n    _inherit = ['a', 'b']\n    if FLAG:\n        _inherit = _name = 'c'",
        "    for _name in NAMES: pass\n    _name = False\n    _inherit = ['a', 'b']",
        "    [_register] = [FLAG]\n    _register = True",
        "    _name = False\n    _inherit = ['a', 'b']\n    [_register] = [False]\n    _register = True",
    ];

    /// Class bodies that read `_name` and hide it in one statement, which names no class but leaves
    /// the file's models dynamic. The second holds only while the hidden binding outlasts the plain
    /// one: read alone, its falsy value names the class after itself from saas~18.1.
    const HIDDEN_NAME_READS: [&str; 2] = ["    _name = (_name, d) = ['a', 'b']", "    _name = [*_name] = ()"];

    /// Class bodies whose headers bind no naming attribute, so that the class is named after itself.
    const NAMING_BODIES: [&str; 2] = ["    for x in NAMES: pass", "    with f(_name) as x:\n        pass"];

    /// The body of a method `r` that creates a public attachment.
    const PUBLIC_CREATE: &str = "    def r(self):\n        d = request.params.get('d')\n        self.env['x.y']._m(d)\n        \
                                 self.env['ir.attachment'].create({'raw': d, 'public': True})\n";

    /// Whether each granted OD717 and each flow summary of `facts` is of a route only signed-in
    /// users reach.
    fn signed_in_of(facts: &PyFacts) -> (Vec<bool>, Vec<bool>) {
        let granted = facts.granted_attachments.iter().map(|(s, _)| *s).collect();
        (granted, facts.flows.iter().map(|f| f.signed_in).collect())
    }

    /// Whether the granted OD717 of `func`, and its flow summary, are of a route only signed-in
    /// users reach, where `func` follows `class C(<class>)` in a file importing `http` and `Base`.
    fn reached_signed_in(class: &str, func: &str) -> (Vec<bool>, Vec<bool>) {
        let header = "from odoo import http\nfrom .base import Base\n\n";
        signed_in_of(&analyze(
            &format!("{header}class C({class}):\n{func}{PUBLIC_CREATE}"),
            None,
        ))
    }

    /// The facts of the last of `files`, read in a module of `series` with the routes of all of
    /// them, each entry an addon, a path in it and a source.
    fn analyze_routed(series: Option<Series>, files: &[(&str, &str, &str)]) -> PyFacts {
        let facts: Vec<PyFacts> = files.iter().map(|(_, _, src)| analyze(src, series)).collect();
        let table = routing::Table::of(files.iter().zip(&facts).map(|((addon, rel, _), f)| (*addon, *rel, f)));
        let (addon, rel, src) = files.last().expect("a file to read");
        let scope = Scope {
            table: &table,
            addon,
            rel,
        };
        analyze_with(src, series, &FieldClasses::default(), &TaintTable::default(), scope)
    }

    #[test]
    fn a_handler_catches_an_error_named_in_a_nested_tuple() {
        let parsed = parse_module("try:\n    pass\nexcept ((KeyError, ImportError), X):\n    pass\n").unwrap();
        let Some(Stmt::Try(t)) = parsed.syntax().body.first() else {
            panic!("no try")
        };
        let ast::ExceptHandler::ExceptHandler(h) = &t.handlers[0];
        assert!(catches(h, "ImportError"));
        assert!(catches(h, "KeyError"));
        assert!(!catches(h, "ValueError"));
    }

    #[test]
    fn a_route_tells_whether_only_signed_in_users_reach_it() {
        let route = |decorators: &str| reached_signed_in("http.Controller", decorators);
        for (decorators, signed) in [
            ("    @http.route('/a')\n", true),
            ("    @http.route('/a', auth='user')\n", true),
            ("    @route('/a', auth=\"user\")\n    @route('/b')\n", true),
            ("    @http.route('/a', auth='public')\n", false),
            ("    @http.route('/a', auth='none')\n", false),
            ("    @http.route('/a', auth=AUTH)\n", false),
            (
                "    @http.route('/a', auth='user')\n    @http.route('/b', auth='public')\n",
                false,
            ),
            ("", false),
        ] {
            assert_eq!(route(decorators), (vec![signed], vec![signed]), "{decorators}");
        }
        assert_eq!(reached_signed_in("models.Model", ""), (vec![false], vec![false]));
        // `Base` comes from a file the scan does not read and `Mixin` from nowhere, so the route
        // either overrides may give any auth.
        for class in ["Base", "Mixin"] {
            let base = |decorators: &str| reached_signed_in(class, decorators);
            assert_eq!(base("    @http.route('/a')\n"), (vec![false], vec![false]), "{class}");
            assert_eq!(
                base("    @http.route('/a', auth='user')\n"),
                (vec![true], vec![true]),
                "{class}"
            );
        }
    }

    /// Whether the granted OD717 and the flow of `Ext(<bases>).r`, an override with `decorator`
    /// of a route of `Shop` from another addon giving `auth`, are of a route only signed-in users
    /// reach, read with the routes of both files.
    fn override_signed_in(auth: &str, bases: &str, decorator: &str) -> (Vec<bool>, Vec<bool>) {
        let shop = format!(
            "from odoo import http\n\nclass Shop(http.Controller):\n    @http.route('/u', auth='{auth}')\n    def r(self):\n        pass\n"
        );
        let leaf = format!(
            "from odoo import http\nfrom odoo.addons.shop.controllers.main import Shop\nfrom odoo.http import request\n\nclass Ext({bases}):\n    {decorator}\n{PUBLIC_CREATE}"
        );
        signed_in_of(&analyze_routed(
            None,
            &[
                ("shop", "controllers/main.py", &shop),
                ("ext", "controllers/main.py", &leaf),
            ],
        ))
    }

    #[test]
    fn an_override_is_signed_in_by_the_auth_it_inherits() {
        for (auth, bases, decorator, signed) in [
            ("public", "Shop", "@http.route()", false),
            ("user", "Shop", "@http.route()", true),
            ("public", "Shop", "@http.route(auth='user')", true),
            // Mixin comes after Shop in the merge, so the auth it may give stands.
            ("user", "Mixin, Shop", "@http.route()", false),
            ("user", "Shop, Mixin", "@http.route()", true),
        ] {
            let found = override_signed_in(auth, bases, decorator);
            assert_eq!(found, (vec![signed], vec![signed]), "{auth} {bases} {decorator}");
        }
    }

    fn field(src: &str) -> FieldFact {
        let src = format!("class X(models.Model):\n    _name = 'x'\n    f = {src}\n");
        let mut facts = analyze(&src, None);
        facts.classes.remove(0).fields.remove(0)
    }

    fn option(f: &FieldFact, name: &str) -> Option<OptionValue> {
        f.option(name).map(|o| o.value.clone())
    }

    #[test]
    fn reads_the_labels_of_literal_selection_lists() {
        let literal = |l: &str| Some(l.to_owned());
        let f = field("fields.Selection([('a', 'Ay'), ('b', _('Bee')), ('c', LABEL)], string='S')");
        assert_eq!(f.labels, [literal("Ay"), literal("Bee"), None]);
        let f = field("fields.Selection(selection_add=[('a', _lt('Ay')), ('b',)])");
        assert_eq!(f.labels, [literal("Ay")]);
        assert_eq!(field("fields.Selection('_list')").labels, []);
        assert_eq!(field("fields.Char('[]')").labels, []);
    }

    #[test]
    fn reads_the_selection_add_values_without_a_label() {
        let f = field("fields.Selection(selection_add=[('a', 'A'), ('b',), ['c']])");
        assert_eq!(f.unlabelled, ["b", "c"]);
        assert_eq!(
            field("fields.Selection(selection_add=(('d',), ('e', 'E')))").unlabelled,
            ["d"]
        );
        assert!(field("fields.Selection([('f',)], string='F')").unlabelled.is_empty());
        assert!(field("fields.Char(selection_add=[('g',)])").unlabelled.is_empty());
    }

    #[test]
    fn reads_the_selection_add_values_given_as_a_pair() {
        let f = field("fields.Selection(selection_add=[('a', 'A'), ('b',), ['c', 'C'], ('d', 'D', 1), 'e'])");
        assert_eq!(f.paired, ["a", "c"]);
        assert!(field("fields.Selection([('f', 'F')], string='F')").paired.is_empty());
    }

    #[test]
    fn reads_none_and_zero_as_falsy() {
        let f = field("fields.Many2one('res.partner', delegate=None, required=0, index=1)");
        assert_eq!(option(&f, "delegate"), Some(OptionValue::Falsy));
        assert_eq!(option(&f, "required"), Some(OptionValue::Falsy));
        assert_eq!(option(&f, "index"), Some(OptionValue::Other));
    }

    #[test]
    fn names_positional_arguments_by_field_type() {
        let f = field("fields.Many2many('res.partner', 'x_partner_rel', 'x_id', string='Partners')");
        assert_eq!(option(&f, "comodel_name"), Some(OptionValue::Str("res.partner".into())));
        assert_eq!(option(&f, "relation"), Some(OptionValue::Str("x_partner_rel".into())));
        assert_eq!(option(&f, "column1"), Some(OptionValue::Str("x_id".into())));
        assert_eq!(option(&f, "column2"), None);
        assert_eq!(option(&f, "string"), Some(OptionValue::Str("Partners".into())));
        let f = field("fields.Monetary('Amount', 'company_currency_id')");
        assert_eq!(
            option(&f, "currency_field"),
            Some(OptionValue::Str("company_currency_id".into()))
        );
        assert_eq!(
            option(&field("fields.Char('Name')"), "string"),
            Some(OptionValue::Str("Name".into()))
        );
        assert_eq!(
            option(&field("fields.Float('Rate', (3, 2))"), "digits"),
            Some(OptionValue::Other)
        );
        let f = field("fields.Many2one('res.partner', 'Owner')");
        assert_eq!(option(&f, "comodel_name"), Some(OptionValue::Str("res.partner".into())));
        assert_eq!(option(&f, "string"), Some(OptionValue::Str("Owner".into())));
        let f = field("fields.One2many('res.partner', 'parent_id', 'Contacts')");
        assert_eq!(option(&f, "inverse_name"), Some(OptionValue::Str("parent_id".into())));
        assert_eq!(option(&f, "string"), Some(OptionValue::Str("Contacts".into())));
    }

    #[test]
    fn reads_literal_values() {
        let f = field(
            "fields.Selection([('a', 'A'), ('b',)], required=True, ondelete={'a': 'cascade', 'b': drop}, \
             selection_add=compute_values())",
        );
        assert_eq!(
            option(&f, "selection"),
            Some(OptionValue::Strs(vec!["a".into(), "b".into()]))
        );
        assert_eq!(
            option(&field("fields.Selection((('a', 'A'),))"), "selection"),
            Some(OptionValue::Tuple(vec!["a".into()]))
        );
        assert_eq!(option(&f, "required"), Some(OptionValue::Bool(true)));
        assert_eq!(
            option(&f, "ondelete"),
            Some(OptionValue::Dict(vec![
                ("a".into(), Some("cascade".into())),
                ("b".into(), None)
            ]))
        );
        assert_eq!(option(&f, "selection_add"), Some(OptionValue::Other));
        assert!(!f.splat);
    }

    #[test]
    fn notes_unpacked_arguments() {
        assert!(field("fields.Monetary(**kwargs)").splat);
        let f = field("fields.Many2many(*args, relation='r')");
        assert!(f.splat);
        assert_eq!(option(&f, "comodel_name"), None);
        assert_eq!(option(&f, "relation"), Some(OptionValue::Str("r".into())));
    }

    #[test]
    fn reads_the_methods_a_field_names() {
        let names = |f: FieldFact| f.methods.into_iter().map(|m| m.value).collect::<Vec<_>>();
        assert_eq!(
            names(field(
                "fields.Selection('_sizes', group_expand='_expand', compute='_compute')"
            )),
            ["_sizes", "_expand", "_compute"]
        );
        assert_eq!(names(field("fields.Reference('_targets')")), ["_targets"]);
        assert!(names(field("fields.Selection([('a', 'A')], group_expand=True)")).is_empty());
        assert!(names(field("fields.Char('_label')")).is_empty());
    }

    #[test]
    fn reads_the_paths_of_the_data_files_code_names() {
        let paths = |code: &str| analyze(code, None).path_mentions;
        for code in [
            "x = 'a/data/b.xml'",
            "load('a/data/b.xml')",
            r"x = 'a\\data\\b.xml'",
            "x = './a//data/./b.xml'",
            "x = '../../a/data/old/../b.xml'",
            "x = 'addons/a/data/b.xml'",
            "x = 'a/data/' 'b.xml'",
            "load('a', 'data', 'b.xml')",
            "load(env, 'a', 'data/b.xml', {}, 'init')",
            "load(env, 'a', './data/b.xml', 'init')",
            "load('b', env, 'a', 'data/b.xml')",
            "load(env=env, module='a', filename='data/b.xml', idref=None)",
            "load('a', *args, 'a', name='data/b.xml')",
            "load(a=load('a', 'data/b.xml'))",
        ] {
            // A name with a folder is read alone too: the argument before may be no part of it.
            let mut found = paths(code);
            found.retain(|p| p != "data/b.xml");
            assert_eq!(found, ["a/data/b.xml"], "{code}");
        }
        assert_eq!(paths("load('init', 'a/b.xml')"), ["init/a/b.xml", "a/b.xml"]);
        assert_eq!(paths("load('a', 'b.csv', 'c.xml')"), ["a/b.csv"]);
        for code in [
            "x = 'b.xml'",
            "load('b.xml')",
            "x = '/a/data/b.xml'",
            r"x = '\\a\\data\\b.xml'",
            "x = path + '/a/b.xml'",
            "load('a', '/data/b.xml')",
            "load('/a', 'b.xml')",
            "load('a', env, 'b.xml')",
            "load('a', *args, 'b.xml')",
            "load('a', 'b.py', 'data')",
            "load('a' + 'b.xml')",
            "load('a', f'{name}.xml')",
            "x = f'a/{name}.xml'",
            "x = 'a/../b.xml'",
            "x = 'addons/b.xml'",
            "x = ['a', 'b.xml']",
        ] {
            assert!(paths(code).is_empty(), "{code}: {:?}", paths(code));
        }
    }

    #[test]
    fn reads_the_fields_model_attributes_name() {
        let facts = analyze(
            "class X(models.Model):\n    _name = 'x'\n    _order = 'sequence desc, id'\n    _parent_name = 'up_id'\n    \
             _fold_name = 'folded'\n    _rec_name = 'code'\n    _active_name = 'x_active'\n    \
             _rec_names_search = ['name', 'partner_id.ref']\n",
            None,
        );
        let values = |v: &[Spanned<String>]| v.iter().map(|s| s.value.clone()).collect::<Vec<_>>();
        let class = &facts.classes[0];
        assert_eq!(values(&class.order_fields), ["sequence", "id", "folded"]);
        assert_eq!(values(&class.parent_fields), ["up_id"]);
        assert_eq!(values(&class.setup_fields), ["code", "x_active"]);
        assert_eq!(values(&class.rec_names_search), ["name", "partner_id.ref"]);
        let parent = class.attr("_parent_name").map(|a| &a.value);
        assert_eq!(parent, Some(&OptionValue::Str("up_id".to_owned())));
    }

    #[test]
    fn reads_the_last_assignment_of_a_model_attribute() {
        let class = |attrs: &str| {
            let body = format!("class X(models.Model):\n    _name = 'x'\n{attrs}");
            analyze(&body, None).classes.remove(0)
        };
        let values = |v: &[Spanned<String>]| v.iter().map(|s| s.value.clone()).collect::<Vec<_>>();
        let twice = class(
            "    _order = 'x_a'\n    _rec_name = 'x_b'\n    _parent_store = False\n    _parent_name = 'x_c'\n    \
             _order = 'x_d, id'\n    _rec_name = 'x_e'\n    _parent_store = True\n    _parent_name = 'x_f'\n    \
             _register = True\n    _register = False\n",
        );
        assert_eq!(values(&twice.order_fields), ["x_d", "id"]);
        assert_eq!(values(&twice.parent_fields), ["x_f"]);
        assert_eq!(values(&twice.setup_fields), ["x_e"]);
        assert_eq!(
            twice.attr("_parent_store").map(|a| (&a.value, a.pos.line)),
            Some((&OptionValue::Bool(true), 9))
        );
        assert_eq!(
            twice.attr("_parent_name").map(|a| (&a.value, a.pos.line)),
            Some((&OptionValue::Str("x_f".to_owned()), 10))
        );
        assert!(!twice.registered());
        let unread = class("    _order = 'x_a'\n    _order = ORDER\n");
        assert!(unread.order_fields.is_empty());
        let branched = class("    _order = 'x_a'\n    if ODOO:\n        _order = 'x_b'\n");
        assert_eq!(values(&branched.order_fields), ["x_a"]);
    }

    /// The method names of a model class with the body `body`.
    fn method_names(body: &str) -> Vec<String> {
        let src = format!("class X(models.Model):\n    _name = 'x'\n{body}");
        analyze(&src, None).classes.remove(0).methods
    }

    #[test]
    fn counts_every_class_value_but_a_field_a_table_object_and_data_as_a_method() {
        for value in [
            "_set",
            "tools.a",
            "lambda self: 1",
            "partialmethod(_set, 'a')",
            "functools.partial(_set)",
            "api.model(_set)",
            "api.depends('a')(_set)",
            "helper()",
            "Vector()",
            "a if b else c",
            "H['x']",
            "-a",
            "a + b",
            "[a] + b",
            "a * 2",
        ] {
            assert_eq!(method_names(&format!("    alias = {value}\n")), ["alias"], "{value}");
            let block = format!("    if c:\n        alias = {value}\n");
            assert_eq!(method_names(&block), ["alias"], "{value}");
        }
        for value in [
            "fields.Char()",
            "Char()",
            "odoo.fields.Char()",
            "f.Char()",
            "fields.Serialized()",
            "models.Constraint('CHECK (a)')",
            "models.Index('(a)')",
            "models.UniqueIndex('(a)')",
            "Index('(a)')",
            "3",
            "'a'",
            "b'a'",
            "None",
            "True",
            "...",
            "f'{a}'",
            "t'{a}'",
            "[]",
            "()",
            "{}",
            "{1}",
            "[a for a in b]",
            "{a for a in b}",
            "{a: 1 for a in b}",
            "(a for a in b)",
            "-1",
            "~1",
            "not 0",
            "60 * 60",
            "-(1 + 2)",
            "[a] + [b]",
            "(1,) + (2,)",
            "'a' % (b,)",
        ] {
            assert!(method_names(&format!("    alias = {value}\n")).is_empty(), "{value}");
            let block = format!("    if c:\n        alias = {value}\n");
            assert!(method_names(&block).is_empty(), "{value}");
        }
    }

    #[test]
    fn reads_the_method_names_of_conditional_blocks() {
        let body = "    if a:\n        def in_if(self):\n            pass\n    \
                    elif b:\n        def in_elif(self):\n            pass\n    \
                    else:\n        def in_else(self):\n            pass\n    \
                    try:\n        def in_try(self):\n            pass\n    \
                    except E:\n        def in_except(self):\n            pass\n    \
                    else:\n        def in_try_else(self):\n            pass\n    \
                    finally:\n        def in_finally(self):\n            pass\n    \
                    with c:\n        if d:\n            def in_with(self):\n                pass\n    \
                    if e:\n        alias: int = partialmethod(_set)\n        data = 3\n";
        assert_eq!(
            method_names(body),
            [
                "in_if",
                "in_elif",
                "in_else",
                "in_try",
                "in_try_else",
                "in_finally",
                "in_except",
                "in_with",
                "alias"
            ]
        );
    }

    #[test]
    fn reads_only_the_name_of_what_a_conditional_block_binds() {
        let facts = analyze(
            "class X(models.Model):\n    _name = 'x'\n    if a:\n        state = fields.Char()\n        \
             def name_get(self):\n            return super().unlink()\n        \
             @api.private\n        def _hidden(self):\n            pass\n",
            None,
        );
        let class = &facts.classes[0];
        assert!(class.fields.is_empty());
        assert_eq!(class.methods, ["name_get", "_hidden"]);
        assert_eq!(class.private_methods, ["_hidden"]);
        assert!(class.super_calls.is_empty());
        assert!(!facts.diags.iter().any(|d| d.code == "OD106"));
    }

    #[test]
    fn a_conditional_block_extends_a_method_it_calls_through_super() {
        let facts = analyze(
            "class X(models.Model):\n    _inherit = 'x'\n    if a:\n        \
             def write(self, vals):\n            return super().write(vals)\n    \
             try:\n        import b\n    except ImportError:\n        \
             def unlink(self):\n            return True\n",
            None,
        );
        assert_eq!(facts.classes[0].extended, ["write"]);
    }

    #[test]
    fn a_loop_or_match_block_extends_a_method_it_calls_through_super() {
        let facts = analyze(
            "class X(models.Model):\n    _inherit = 'x'\n    match a:\n        case 1:\n            \
             def write(self, vals):\n                return super().write(vals)\n        case _:\n            \
             def unlink(self):\n                return True\n    \
             for a in b:\n        def create(self, vals):\n            return super().create(vals)\n    \
             while c:\n        def copy(self):\n            return super().copy()\n    \
             else:\n        def read(self):\n            return super().read()\n    \
             for d in e:\n        pass\n    else:\n        def search(self):\n            return super().search()\n",
            None,
        );
        assert_eq!(facts.classes[0].extended, ["write", "create", "copy", "read", "search"]);
    }

    /// The compute methods that may leave `name` unassigned when `body` follows its field, computed
    /// by `_compute_name`, in a class of `x`.
    fn branch_computes(body: &str) -> Vec<String> {
        let src =
            format!("class X(models.Model):\n    _name = 'x'\n    name = fields.Char(compute='_compute_name')\n{body}");
        let facts = analyze(&src, None);
        let computes = &facts.classes[0].unassigned_computes;
        computes.iter().map(|c| c.0.value.clone()).collect()
    }

    #[test]
    fn a_compute_is_its_last_definition_unless_a_block_holds_it() {
        let top = "    def _compute_name(self):\n        for rec in self:\n            if rec.id:\n                \
                   rec.name = 'x'\n";
        let branch = "    if a:\n        def _compute_name(self):\n            for rec in self:\n                \
                      rec.name = 'x'\n";
        assert!(branch_computes(branch).is_empty());
        assert!(branch_computes(&format!("{top}{branch}")).is_empty());
        assert_eq!(branch_computes(&format!("{branch}{top}")), ["_compute_name"]);
    }

    #[test]
    fn a_compute_in_a_loop_or_a_match_case_may_not_run() {
        let assigns_all = |indent: &str| {
            format!("{indent}def _compute_name(self):\n{indent}    for rec in self:\n{indent}        rec.name = 'x'\n")
        };
        let assigns_some = |indent: &str| {
            format!(
                "{indent}def _compute_name(self):\n{indent}    for rec in self:\n{indent}        if rec.id:\n{indent}            \
                 rec.name = 'x'\n"
            )
        };
        let top = assigns_some("    ");
        for (head, indent) in [
            ("    for a in b:\n", "        "),
            ("    while a:\n        pass\n    else:\n", "        "),
            ("    match a:\n        case 1:\n", "            "),
        ] {
            let block = format!("{head}{}", assigns_all(indent));
            assert!(branch_computes(&block).is_empty(), "{head}");
            assert!(branch_computes(&format!("{top}{block}")).is_empty(), "{head}");
            assert_eq!(branch_computes(&format!("{block}{top}")), ["_compute_name"], "{head}");
            for nest in [format!("{indent}class N:\n"), format!("{indent}def outer(self):\n")] {
                let nested = format!("{head}{nest}{}", assigns_all(&format!("{indent}    ")));
                assert_eq!(
                    branch_computes(&format!("{top}{nested}")),
                    ["_compute_name"],
                    "{head}{nest}"
                );
            }
        }
    }

    #[test]
    fn a_conditional_block_holds_sql_writes_and_invalidations() {
        let facts = analyze(
            "class X(models.Model):\n    _inherit = 'x'\n    \
             def _mark(self):\n        self.env.cr.execute('UPDATE x SET a = 1')\n        self._forget()\n    \
             try:\n        import b\n    except ImportError:\n        \
             def _forget(self):\n            self.invalidate_model()\n    \
             with c:\n        def _unmark(self):\n            self.env.cr.execute('UPDATE x SET a = 0')\n",
            None,
        );
        let lines: Vec<_> = facts
            .diags
            .iter()
            .filter(|d| d.code == "OD122")
            .map(|d| d.pos.line)
            .collect();
        assert_eq!(lines, [13]);
    }

    #[test]
    fn a_loop_block_holds_sql_writes_and_invalidations() {
        let facts = analyze(
            "class X(models.Model):\n    _inherit = 'x'\n    \
             def _mark(self):\n        self.env.cr.execute('UPDATE x SET a = 1')\n        self._forget()\n    \
             for a in b:\n        def _forget(self):\n            self.invalidate_model()\n    \
             match c:\n        case 1:\n            def _unmark(self):\n                \
             self.env.cr.execute('UPDATE x SET a = 0')\n",
            None,
        );
        let lines: Vec<_> = facts
            .diags
            .iter()
            .filter(|d| d.code == "OD122")
            .map(|d| d.pos.line)
            .collect();
        assert_eq!(lines, [12]);
    }

    #[test]
    fn a_def_nested_in_a_loop_or_match_block_invalidates_nothing_for_the_class() {
        let facts = analyze(
            "class X(models.Model):\n    _inherit = 'x'\n    \
             def _mark(self):\n        self.env.cr.execute('UPDATE x SET a = 1')\n        self._forget()\n    \
             for a in b:\n        class N:\n            def _forget(self):\n                self.invalidate_model()\n    \
             match c:\n        case 1:\n            def outer(self):\n                \
             def _forget(self):\n                    self.invalidate_model()\n",
            None,
        );
        let lines: Vec<_> = facts
            .diags
            .iter()
            .filter(|d| d.code == "OD122")
            .map(|d| d.pos.line)
            .collect();
        assert_eq!(lines, [4]);
    }

    #[test]
    fn a_write_an_assertion_rolls_back_is_silent_from_its_savepoint_series() {
        let reported = |assertion: &str, series: Option<&str>| {
            let src = format!(
                "class T(TransactionCase):\n    def test_x(self):\n        with self.{assertion}:\n            \
                 self.env.cr.execute('UPDATE x SET a = 1')\n"
            );
            let facts = analyze(&src, series.and_then(Series::parse));
            facts.diags.iter().any(|d| d.code == "OD122")
        };
        assert!(reported("assertRaises(E)", Some("saas~14.4")));
        assert!(reported("assertRaises(E)", None));
        assert!(!reported("assertRaises(E)", Some("saas~14.5")));
        assert!(reported("assertRaisesRegex(E, 'y')", Some("19.0")));
        assert!(!reported("assertRaisesRegex(E, 'y')", Some("saas~19.1")));
    }

    /// The field classes of one file per source, sorted.
    fn classes(sources: &[&str]) -> Vec<(String, FieldKind)> {
        let facts: Vec<PyFacts> = sources.iter().map(|src| analyze(src, None)).collect();
        let mut known: Vec<_> = field_classes(facts.iter()).into_iter().collect();
        known.sort();
        known
    }

    /// A field class of `ftype` that derives from `ancestors`.
    fn kind(name: &str, ftype: &str, ancestors: &[&str]) -> (String, FieldKind) {
        let kind = FieldKind {
            ftype: ftype.to_owned(),
            own_init: false,
            ancestors: ancestors.iter().map(|a| (*a).to_owned()).collect(),
        };
        (name.to_owned(), kind)
    }

    /// A field class that derives from the class of `ftype` alone.
    fn pair(name: &str, ftype: &str) -> (String, FieldKind) {
        kind(name, ftype, &[ftype])
    }

    /// The field class `name` of `kind`, marked as binding its own `__init__` in its chain.
    fn own((name, kind): (String, FieldKind)) -> (String, FieldKind) {
        (name, FieldKind { own_init: true, ..kind })
    }

    #[test]
    fn a_class_or_a_base_that_binds_init_makes_the_class_own() {
        let base = "from odoo import fields\nclass A(fields.Many2one):\n    def __init__(self, *a, **k):\n        \
                    super().__init__(*a, **k)\nclass C(fields.Many2one):\n    def f(self):\n        \
                    def __init__(self):\n            pass\n";
        let derived = "class B(A):\n    pass\n";
        let expected = [
            own(pair("A", "Many2one")),
            own(kind("B", "Many2one", &["A", "Many2one"])),
            pair("C", "Many2one"),
        ];
        assert_eq!(classes(&[base, derived]), expected);
        assert_eq!(classes(&[derived, base]), expected);
    }

    #[test]
    fn an_init_bound_in_a_block_or_by_assignment_counts() {
        for body in [
            "if a:\n        def __init__(self):\n            pass",
            "__init__ = make",
            "x, __init__ = pair",
        ] {
            let src = format!("from odoo import fields\nclass V(fields.Char):\n    {body}\n");
            assert_eq!(classes(&[src.as_str()]), [own(pair("V", "Char"))], "{body}");
        }
    }

    #[test]
    fn a_name_with_one_own_class_is_own_whatever_the_file_order() {
        let plain = "from odoo import fields\nclass V(fields.Char):\n    pass\n";
        let with_init = "from odoo import fields\nclass V(fields.Char):\n    __init__ = make\n";
        let sub = "class W(V):\n    pass\n";
        let expected = [own(pair("V", "Char")), own(kind("W", "Char", &["Char", "V"]))];
        assert_eq!(classes(&[plain, with_init, sub]), expected);
        assert_eq!(classes(&[sub, with_init, plain]), expected);
    }

    #[test]
    fn resolves_field_classes_through_bases_across_files() {
        let base = "from odoo import fields\nclass A(fields.Field):\n    pass\nclass T(fields.Char):\n    pass\n";
        let derived = "class B(A):\n    pass\n";
        let further = "class C(Other, pkg.B):\n    pass\nclass D(T):\n    pass\nclass Lone(Other):\n    pass\n";
        let expected = [
            pair("A", "A"),
            pair("B", "A"),
            kind("C", "A", &["A", "B"]),
            kind("D", "Char", &["Char", "T"]),
            pair("T", "Char"),
        ];
        assert_eq!(classes(&[further, derived, base]), expected);
        assert_eq!(classes(&[base, derived, further]), expected);
    }

    #[test]
    fn a_field_class_derives_from_its_bases_and_theirs_whatever_the_file_order() {
        let base = "from odoo import fields\nclass A(fields.Char):\n    pass\n";
        let derived = "class B(A):\n    pass\n";
        let expected = [pair("A", "Char"), kind("B", "Char", &["A", "Char"])];
        assert_eq!(classes(&[base, derived]), expected);
        assert_eq!(classes(&[derived, base]), expected);
        let other = "from odoo import fields\nclass Z(fields.Char):\n    pass\nclass V(Z):\n    pass\n";
        let union = [
            pair("A", "Char"),
            kind("V", "Char", &["A", "Char", "Z"]),
            pair("Z", "Char"),
        ];
        assert_eq!(classes(&[base, "class V(A):\n    pass\n", other]), union);
    }

    #[test]
    fn a_field_call_names_its_class_then_what_it_derives_from() {
        let known = FieldClasses::from_iter([pair("Tag", "Char")]);
        let src = "class X(models.Model):\n    _name = 'x'\n    a = Tag(required=True)\n    b = fields.Char()\n    \
                   _columns = {'c': 1}\n";
        let facts = analyze_with(
            src,
            Series::parse("8.0"),
            &known,
            &TaintTable::default(),
            Scope::default(),
        );
        let lineages: Vec<_> = facts.classes[0].fields.iter().map(|f| f.lineage.clone()).collect();
        assert_eq!(lineages, [vec!["Tag", "Char"], vec!["Char"], vec![]]);
    }

    #[test]
    fn a_field_call_of_an_orm_subclass_carries_its_orm_base() {
        let known = FieldClasses::from_iter([pair("Tag", "Image")]);
        let src = "class X(models.Model):\n    _name = 'x'\n    a = fields.Image()\n    b = fields.Reference()\n    \
                   c = fields.Many2oneReference()\n    d = Tag()\n";
        let facts = analyze_with(src, None, &known, &TaintTable::default(), Scope::default());
        let lineages: Vec<_> = facts.classes[0].fields.iter().map(|f| f.lineage.clone()).collect();
        let expected = [
            vec!["Image", "Binary"],
            vec!["Reference", "Selection"],
            vec!["Many2oneReference", "Integer"],
            vec!["Tag", "Image", "Binary"],
        ];
        assert_eq!(lineages, expected);
    }

    #[test]
    fn a_cycle_of_bases_proves_nothing() {
        assert!(classes(&["class A(B):\n    pass\nclass B(A):\n    pass\n"]).is_empty());
    }

    #[test]
    fn a_name_with_two_field_types_is_unread_whatever_the_file_order() {
        let text = "from odoo import fields\nclass V(fields.Text):\n    pass\n";
        let char = "from odoo import fields\nclass V(fields.Char):\n    pass\n";
        let derived = "from odoo import fields\nclass A(fields.Char):\n    pass\nclass V(A):\n    pass\n";
        let sub = "class W(V):\n    pass\n";
        let expected = [
            kind("V", UNREAD_TYPE, &["Char", "Text"]),
            kind("W", UNREAD_TYPE, &["Char", "Text", "V"]),
        ];
        assert_eq!(classes(&[text, char, sub]), expected);
        assert_eq!(classes(&[sub, char, text]), expected);
        let by_base = [
            pair("A", "Char"),
            kind("V", UNREAD_TYPE, &["A", "Char", "Text"]),
            kind("W", UNREAD_TYPE, &["A", "Char", "Text", "V"]),
        ];
        assert_eq!(classes(&[sub, derived, text]), by_base);
        assert_eq!(classes(&[text, sub, derived]), by_base);
    }

    #[test]
    fn two_classes_of_a_name_and_type_keep_it() {
        let char = "from odoo import fields\nclass V(fields.Char):\n    pass\n";
        assert_eq!(classes(&[char, char]), [pair("V", "Char")]);
        let field = "from odoo import fields\nclass V(fields.Field):\n    pass\n";
        assert_eq!(classes(&[field, field]), [pair("V", "V")]);
    }

    #[test]
    fn a_field_of_unread_type_gives_nothing_by_position() {
        let known = FieldClasses::from_iter([pair("Mark", UNREAD_TYPE)]);
        let src = "class X(models.Model):\n    _name = 'x'\n    a = Mark('p.q')\n    b = Mark(string='B')\n    \
                   c = Mark('p.q', delegate=True)\n    d = Mark()\n";
        let facts = analyze_with(src, None, &known, &TaintTable::default(), Scope::default());
        let class = &facts.classes[0];
        let [a, b, c, d] = class.fields.as_slice() else {
            panic!("{:?}", class.fields);
        };
        assert!(a.option("string").is_none() && a.comodel.is_none() && a.splat);
        assert!(b.option("string").is_some() && !b.splat);
        assert!(c.comodel.is_none() && !d.splat);
        assert!(class.inherits.is_empty());
        assert!(class.delegate_unknown);
    }

    #[test]
    fn a_field_of_two_types_may_be_a_many2many() {
        let known = FieldClasses::from_iter([
            kind("Pair", UNREAD_TYPE, &["Char", "Many2many"]),
            kind("Mark", UNREAD_TYPE, &["Char", "Many2one"]),
        ]);
        let src = "class X(models.Model):\n    _name = 'x'\n    a = Pair('res.country')\n    \
                   b = Pair(comodel_name='res.country')\n    c = Mark(comodel_name='res.country')\n    \
                   d = fields.Many2many('res.country')\n    _columns = {'e': 1}\n";
        let facts = analyze_with(
            src,
            Series::parse("8.0"),
            &known,
            &TaintTable::default(),
            Scope::default(),
        );
        let fields = &facts.classes[0].fields;
        let read: Vec<_> = (fields.iter())
            .map(|f| (f.name.as_str(), f.may_be_many2many(), f.comodel.is_some()))
            .collect();
        let expected = [
            ("a", true, false),
            ("b", true, true),
            ("c", false, true),
            ("d", true, true),
            ("e", false, false),
        ];
        assert_eq!(read, expected);
    }

    #[test]
    fn a_many2many_names_its_rows_by_keyword_or_by_position() {
        let known = FieldClasses::from_iter([
            kind("Pair", UNREAD_TYPE, &["Char", "Many2many"]),
            own(pair("Tags", "Many2many")),
        ]);
        let src = "class X(models.Model):\n    _name = 'x'\n    \
                   a = fields.Many2many('p.q', relation='a_rel')\n    \
                   b = fields.Many2many('p.q', 'b_rel')\n    \
                   c = fields.Many2many(comodel_name='p.q')\n    \
                   d = Pair('p.q')\n    \
                   e = Pair('p.q', 'e_rel')\n    \
                   f = fields.Many2many('p.q', relation=TABLE)\n    \
                   g = fields.Many2many(COMODEL)\n    \
                   h = fields.Many2many('p.q', **kw)\n    \
                   i = fields.Many2many('p.q', *args)\n    \
                   j = Tags('p.q')\n    \
                   k = fields.Many2many('p.q', relation='k_rel', **kw)\n    \
                   l = fields.Many2many(*args, relation='l_rel')\n    \
                   m = fields.Many2many(string='M')\n    \
                   n = fields.Many2one('p.q')\n    \
                   o = fields.Many2many('p.q', relation=None)\n    \
                   p = fields.Many2many('p.q', '')\n    \
                   q = fields.Many2many(COMODEL, relation=False)\n";
        let facts = analyze_with(src, None, &known, &TaintTable::default(), Scope::default());
        let rows: Vec<_> = facts.classes[0].fields.iter().map(|f| f.rows.clone()).collect();
        let read = |table: Option<Rows>, unread| Some(RowsTable { table, unread });
        let relation = |r: &str| Some(Rows::Relation(r.to_owned()));
        let comodel = || Some(Rows::Comodel("p.q".to_owned()));
        let expected = [
            read(relation("a_rel"), false),
            read(relation("b_rel"), false),
            read(comodel(), false),
            read(comodel(), false),
            read(relation("e_rel"), false),
            read(None, true),
            read(None, true),
            read(comodel(), true),
            read(comodel(), true),
            read(None, true),
            read(relation("k_rel"), false),
            read(relation("l_rel"), false),
            read(None, false),
            None,
            read(comodel(), false),
            read(comodel(), false),
            read(None, true),
        ];
        assert_eq!(rows, expected);
    }

    #[test]
    fn a_field_may_be_stored_unless_store_or_a_related_or_compute_says_not() {
        for (call, stored) in [
            ("fields.Many2many('p.q')", true),
            ("fields.Many2many('p.q', store=False)", false),
            ("fields.Many2many('p.q', store=None)", false),
            ("fields.Many2many('p.q', store=0)", false),
            ("fields.Many2many('p.q', store=STORE)", true),
            ("fields.Many2many('p.q', related='a.b')", false),
            ("fields.Many2many('p.q', compute='_compute_f')", false),
            ("fields.Many2many('p.q', related='a.b', store=True)", true),
            ("fields.Many2many('p.q', related='')", true),
            ("fields.Many2many('p.q', related=PATH)", true),
            ("fields.Many2many('p.q', related='a.b', **kw)", true),
            ("fields.Many2many('p.q', *args, related='a.b')", false),
        ] {
            assert_eq!(field(call).may_be_stored(), stored, "{call}");
        }
    }

    #[test]
    fn a_field_is_proven_stored_only_when_nothing_may_unset_store() {
        for (call, stored) in [
            ("fields.Many2many('p.q')", true),
            ("fields.Many2many('p.q', store=True)", true),
            ("fields.Many2many('p.q', store=STORE)", false),
            ("fields.Many2many('p.q', store=False)", false),
            ("fields.Many2many('p.q', related='a.b')", false),
            ("fields.Many2many('p.q', related=PATH)", false),
            ("fields.Many2many('p.q', related='')", true),
            ("fields.Many2many('p.q', compute='_c')", false),
            ("fields.Many2many('p.q', compute=None)", true),
            ("fields.Many2many('p.q', related='a.b', store=True)", true),
            ("fields.Many2many('p.q', store=True, **kw)", false),
            ("fields.Many2many('p.q', *args)", true),
        ] {
            assert_eq!(field(call).proven_stored(), stored, "{call}");
        }
        let known = FieldClasses::from_iter([own(pair("Tags", "Many2many"))]);
        let src = "class X(models.Model):\n    _name = 'x'\n    f = Tags('p.q', store=True)\n";
        let facts = analyze_with(src, None, &known, &TaintTable::default(), Scope::default());
        assert!(!facts.classes[0].fields[0].proven_stored());
    }

    #[test]
    fn only_a_keyword_the_call_may_hide_keeps_a_related_field_stored() {
        let known = FieldClasses::from_iter([
            kind("Pair", UNREAD_TYPE, &["Char", "Many2many"]),
            own(pair("Tags", "Many2many")),
        ]);
        let src = "class X(models.Model):\n    _name = 'x'\n    \
                   a = Pair('p.q', 'a_rel', related='a.b')\n    \
                   b = Tags('p.q', related='a.b')\n";
        let facts = analyze_with(src, None, &known, &TaintTable::default(), Scope::default());
        let stored: Vec<_> = facts.classes[0].fields.iter().map(FieldFact::may_be_stored).collect();
        assert_eq!(stored, [false, true]);
    }

    #[test]
    fn a_literal_option_has_the_truth_python_gives_it() {
        for (value, truth) in [
            (OptionValue::Falsy, Some(false)),
            (OptionValue::Bool(true), Some(true)),
            (OptionValue::Str(String::new()), Some(false)),
            (OptionValue::Str("a".to_owned()), Some(true)),
            (OptionValue::Strs(vec![]), Some(false)),
            (OptionValue::Tuple(vec!["a".to_owned()]), Some(true)),
            (OptionValue::Dict(vec![]), Some(false)),
            (OptionValue::Other, None),
        ] {
            assert_eq!(value.truth(), truth, "{value:?}");
        }
    }

    #[test]
    fn a_field_with_its_own_init_gives_nothing_by_position() {
        let known = FieldClasses::from_iter([
            own(pair("Company", "Many2one")),
            own(pair("Pick", "Selection")),
            own(pair("Lines", "One2many")),
            pair("Link", "Many2one"),
        ]);
        let src = "class X(models.Model):\n    _name = 'x'\n    a = Company('Label')\n    \
                   b = Company(comodel_name='p.q')\n    c = Pick([('a', 'A')])\n    d = Link('p.q')\n    \
                   e = Lines('p.q', 'parent_id')\n    f = Company('res.partner', delegate=True)\n";
        let facts = analyze_with(src, None, &known, &TaintTable::default(), Scope::default());
        let class = &facts.classes[0];
        let [a, b, c, d, e, f] = class.fields.as_slice() else {
            panic!("{:?}", class.fields);
        };
        assert!(a.comodel.is_none() && a.option("string").is_none() && a.splat);
        assert!(b.comodel.as_ref().is_some_and(|m| m.value == "p.q") && b.splat);
        assert!(c.labels.is_empty() && c.option("selection").is_none());
        assert!(d.comodel.as_ref().is_some_and(|m| m.value == "p.q") && !d.splat);
        assert!(e.comodel.is_none() && e.inverse_name.is_none());
        assert!(f.comodel.is_none());
        assert!(class.inherits.is_empty() && class.delegate_unknown);
    }

    #[test]
    fn a_subscripted_base_counts_as_the_class_it_subscripts() {
        let base =
            "from odoo import fields\nclass V(fields.Field[list]):\n    pass\nclass T(fields.Char[str]):\n    pass\n";
        let derived = "class Sub(V[int]):\n    pass\nclass Deep(pkg.Sub[int]):\n    pass\n";
        let expected = [
            kind("Deep", "V", &["Sub", "V"]),
            pair("Sub", "V"),
            pair("T", "Char"),
            pair("V", "V"),
        ];
        assert_eq!(classes(&[derived, base]), expected);
    }

    #[test]
    fn a_base_proves_only_through_an_import_of_the_orm() {
        for (head, base, ftype) in [
            ("from odoo import fields", "fields.Field", "V"),
            ("from odoo import fields", "fields.Serialized", "Serialized"),
            ("from odoo import fields as f", "f.Char", "Char"),
            ("from openerp import fields as f", "f.Field", "V"),
            ("from odoo.fields import Char", "Char", "Char"),
            ("from odoo.fields import Char as C", "C", "Char"),
            ("from odoo.fields import Field", "Field", "V"),
            ("import odoo", "odoo.fields.Many2one", "Many2one"),
            ("import openerp.fields", "openerp.fields.Text", "Text"),
            ("import odoo.fields as f", "f.Field", "V"),
        ] {
            let src = format!("{head}\nclass V({base}):\n    pass\n");
            assert_eq!(classes(&[src.as_str()]), [pair("V", ftype)], "{head} {base}");
        }
        for (head, base) in [
            ("from generators import Char", "Char"),
            ("", "Char"),
            ("", "fields.Field"),
            ("from wtforms import fields", "fields.Field"),
            ("from odoo.addons.web import fields", "fields.Char"),
            ("from odoo import fields", "fields.Unknown"),
            ("from odoo import fields", "fields.Char.sub"),
            ("from odoo import models", "models.Field"),
            ("from odooish import fields", "fields.Field"),
        ] {
            let src = format!("{head}\nclass V({base}):\n    pass\n");
            assert!(classes(&[src.as_str()]).is_empty(), "{head} {base}");
        }
    }

    #[test]
    fn a_field_class_proves_its_type_only_from_a_fields_import_bound_when_it_runs() {
        let class = "class F(fields.Char):\n    pass\n";
        let import = "from odoo import fields\n";
        assert!(classes(&[format!("{class}{import}").as_str()]).is_empty());
        assert_eq!(classes(&[format!("{import}{class}").as_str()]), [pair("F", "Char")]);
        let in_def = format!("def load():\n    class F(fields.Char):\n        pass\n{import}");
        assert_eq!(classes(&[in_def.as_str()]), [pair("F", "Char")]);
    }

    #[test]
    fn a_model_class_or_one_without_a_base_is_no_field_class() {
        let facts = analyze(
            "from odoo import fields\nclass X(models.Model):\n    _name = 'x'\nclass Plain:\n    pass\n\
             class Named(fields.Field):\n    _name = 'y'\n",
            None,
        );
        assert!(facts.field_classes.is_empty());
    }

    #[test]
    fn reads_a_call_of_a_field_class_only_once_the_scan_knows_it() {
        let src = "class X(models.Model):\n    _name = 'x'\n    v = Vector(size=3)\n    w = pkg.Link('y', 'Label')\n    \
                   z = Other()\n    alias = _set\n    if a:\n        u = Vector()\n";
        let unknown = analyze(src, None);
        assert_eq!(unknown.attr_calls, ["Vector", "Link", "Other"]);
        assert!(unknown.classes[0].fields.is_empty());
        let known = FieldClasses::from_iter([pair("Vector", "Vector"), pair("Link", "Many2one")]);
        let facts = analyze_with(src, None, &known, &TaintTable::default(), Scope::default());
        let class = &facts.classes[0];
        let declared: Vec<_> = class
            .fields
            .iter()
            .map(|f| (f.name.as_str(), f.ftype.as_str()))
            .collect();
        assert_eq!(declared, [("v", "Vector"), ("w", "Many2one")]);
        assert_eq!(class.fields[1].comodel.as_ref().unwrap().value, "y");
        assert_eq!(class.methods, ["z", "alias", "u"]);
    }

    #[test]
    fn an_attribute_read_as_a_method_by_name_keeps_its_call_for_the_second_read() {
        let src = "class X(models.Model):\n    _name = 'x'\n    _table_query = Tag()\n    \
                   _table_sql = pkg.Link()\n    _check_company_domain = Other()\n";
        let facts = analyze(src, None);
        assert_eq!(facts.attr_calls, ["Tag", "Link", "Other"]);
        assert_eq!(
            facts.classes[0].methods,
            ["_table_query", "_table_sql", "_check_company_domain"]
        );
    }

    #[test]
    fn a_field_class_counts_for_the_rules_of_a_field() {
        let known = FieldClasses::from_iter([pair("Link", "Many2one"), pair("Tag", "Char")]);
        let src = "class X(models.Model):\n    _name = 'x'\n    a = Link('p.q', delegate=True)\n    \
                   b = Link('r.s', delegate=flag)\n    c = Tag(groups='base.group_user', default=fields.Date.today())\n    \
                   _table_query = Tag()\n";
        let facts = analyze_with(src, None, &known, &TaintTable::default(), Scope::default());
        let class = &facts.classes[0];
        assert_eq!(class.inherits, [("p.q".to_owned(), "a".to_owned())]);
        assert!(class.delegate_unknown);
        assert!(!class.methods.contains(&"_table_query".to_owned()));
        assert_eq!(facts.group_refs[0].id, "base.group_user");
        assert!(facts.diags.iter().any(|d| d.code == "OD104"));
    }

    #[test]
    fn a_nested_class_body_hides_no_missing_super() {
        let facts = analyze(
            "class X(models.Model):\n    _name = 'x'\n    hint = fields.Char(compute='_compute_hint')\n    \
             def write(self, vals):\n        class Inner(dict):\n            \
             def write(self, vals):\n                return super().write(vals)\n        return Inner()\n    \
             def create(self, vals):\n        @super().decorator()\n        class Inner:\n            pass\n        \
             return Inner\n    \
             def unlink(self):\n        class Inner(metaclass=super().meta()):\n            pass\n        \
             return Inner\n    \
             def copy(self, default=None):\n        def helper():\n            class Inner(dict):\n                \
             def copy(self):\n                    return super().copy()\n            return Inner\n        \
             return helper()\n    \
             def default_get(self, fields_list):\n        def helper():\n            \
             return super().default_get(fields_list)\n        return helper()\n    \
             def _compute_hint(self):\n        class Inner(dict):\n            \
             def get(self, key):\n                return super().get(key)\n        \
             for rec in self:\n            if rec.name:\n                rec.hint = 'x'\n\
             class Y(models.Model):\n    _inherit = 'x'\n    def create(self, vals):\n        \
             class Inner:\n            y = super(Y, self).create(vals)\n        return Inner.y\n",
            None,
        );
        let missing: Vec<_> = facts
            .diags
            .iter()
            .filter(|d| d.code == "OD105")
            .map(|d| d.message.split('(').next().unwrap_or_default())
            .collect();
        assert_eq!(missing, ["write", "copy"]);
        let computes = &facts.classes[0].unassigned_computes;
        assert_eq!(computes.len(), 1);
        assert_eq!(computes[0].0.value, "_compute_hint");
        assert_eq!(computes[0].1, ["hint"]);
    }

    #[test]
    fn a_nested_class_reads_the_explicit_super() {
        let facts = analyze(
            "class X(models.Model):\n    _name = 'x'\n    def write(self, vals):\n        \
             class Inner(dict):\n            y = super(X, self).write(vals)\n            \
             z = [super(X, self).a() for _ in range(1)]\n            \
             class Deeper:\n                w = super(X, self).b()\n            \
             @super(X, self).c()\n            def m(self, d=super(X, self).d()):\n                \
             return super(X, self).e()\n            \
             f = lambda g=super(X, self).g(): super(X, self).h()\n            \
             i = super(Inner, self).i()\n            j = super(X, other).j()\n            \
             k = super().k()\n            l = super(X, self, 1).l()\n            \
             n = super(X, obj=self).n()\n        return Inner.y\n    \
             def unlink(rec):\n        class Inner:\n            \
             a = super(X, rec).unlink()\n            b = super(X, self).o()\n        return Inner.a\n",
            None,
        );
        let class = &facts.classes[0];
        let called: Vec<_> = class.super_calls.iter().map(|c| c.value.as_str()).collect();
        assert_eq!(called, ["write", "a", "b", "c", "d", "g", "unlink"]);
        assert_eq!(class.extended, ["write", "unlink"]);
        assert!(!facts.diags.iter().any(|d| matches!(d.code, "OD105" | "OD119")));
    }

    #[test]
    fn a_nested_class_hides_a_super_not_naming_the_method() {
        let facts = analyze(
            "class X(models.Model):\n    _name = 'x'\n    x = fields.Char(compute='_compute_x')\n    \
             y = fields.Char(compute='_compute_y')\n    \
             def create(self, vals):\n        class Inner:\n            y = super().create(vals)\n        \
             return Inner.y\n    \
             def write(self, vals):\n        class Inner:\n            y = super(Inner, self).write(vals)\n        \
             return Inner.y\n    \
             def _compute_x(self):\n        class B:\n            base = super(X, self)._compute_x()\n        \
             for rec in self:\n            if rec.name:\n                rec.x = 'x'\n    \
             def _compute_y(self):\n        class B:\n            base = super(B, self)._compute_y()\n        \
             for rec in self:\n            if rec.name:\n                rec.y = 'y'\n",
            None,
        );
        let missing: Vec<_> = facts
            .diags
            .iter()
            .filter(|d| d.code == "OD105")
            .map(|d| d.message.split('(').next().unwrap_or_default())
            .collect();
        assert_eq!(missing, ["create", "write"]);
        let computes: Vec<_> = facts.classes[0]
            .unassigned_computes
            .iter()
            .map(|c| c.0.value.as_str())
            .collect();
        assert_eq!(computes, ["_compute_y"]);
    }

    #[test]
    fn a_nested_class_keeps_its_super_calls() {
        let facts = analyze(
            "class X(models.Model):\n    _name = 'x'\n    def write(self, vals):\n        \
             @super().decorator()\n        class Inner(super().base(), metaclass=super().meta()):\n            \
             def write(self, vals):\n                return super().write(vals)\n        \
             class Own(models.Model):\n            _inherit = 'x'\n            \
             def _own(self):\n                return super()._own()\n        \
             def helper(rec):\n            class Deep(super().deep_base()):\n                \
             def write(self, vals):\n                    return super().write(vals)\n            \
             return super().in_function()\n",
            None,
        );
        let called = |class: &ClassFact| class.super_calls.iter().map(|c| c.value.clone()).collect::<Vec<_>>();
        assert_eq!(
            called(&facts.classes[0]),
            ["decorator", "base", "meta", "deep_base", "in_function"]
        );
        assert_eq!(called(&facts.classes[1]), ["_own"]);
        assert!(facts.classes[0].extended.is_empty());
        assert!(!facts.diags.iter().any(|d| d.code == "OD119"));
    }

    /// The lines of the OD140 findings of `src`.
    fn class_body_super_lines(src: &str) -> Vec<u32> {
        let facts = analyze(src, None);
        facts
            .diags
            .iter()
            .filter(|d| d.code == "OD140")
            .map(|d| d.pos.line)
            .collect()
    }

    #[test]
    fn super_in_a_class_body_is_reported() {
        let lines = class_body_super_lines(
            "class A:\n    x = super().a()\n    y = [super().b() for _ in range(2)]\n    \
             z = {super().c() for _ in range(2)}\n    w = {k: super().d() for k in range(2)}\n    \
             g = (super().e() for _ in range(2))\n    v = [i for i in super().f()]\n    \
             @super().g()\n    def m(self, d=super().h()):\n        return d\n    \
             class Head(super().i()):\n        pass\n    f = lambda d=super().j(): d\n\
             def outer(self):\n    class Local:\n        k = super().k()\n    return Local\n\
             class B:\n    x: super().l() = 1\n    def n(self, d: super().m() = 1) -> super().n():\n        \
             return d\n",
        );
        assert_eq!(lines, [2, 3, 4, 5, 6, 7, 8, 9, 11, 13, 16, 19, 20, 20]);
    }

    #[test]
    fn super_in_a_method_is_not() {
        let lines = class_body_super_lines(
            "class A:\n    def m(self):\n        def helper():\n            return super().a()\n        \
             class Inner(super().b(), metaclass=super().c()):\n            pass\n        \
             x: super().i() = [super().g() for _ in range(2)]\n        \
             def nested(d: super().h() = 1):\n            return d\n        \
             return super().d(), helper, Inner, x, nested\n    \
             f = lambda self: super().e()\n    k = super(Base, obj).f()\n",
        );
        assert!(lines.is_empty(), "{lines:?}");
    }

    #[test]
    fn an_annotation_in_a_local_class_is_reported() {
        let lines = class_body_super_lines("def outer():\n    class L:\n        x: super().a() = 1\n    return L\n");
        assert_eq!(lines, [3]);
    }

    #[test]
    fn a_type_alias_in_a_class_body_is_not() {
        let lines = class_body_super_lines(
            "class A:\n    type X = super().a()\n    type Y[T: super().b()] = list[T]\n    \
             z = super().c()\n",
        );
        assert_eq!(lines, [4]);
    }

    #[test]
    fn super_in_a_deferred_annotation_is_not() {
        let lines = class_body_super_lines(
            "from __future__ import annotations\nclass A:\n    x: super().g() = 1\n    \
             def n(self, d: super().h() = 1) -> super().i():\n        return d\n",
        );
        assert!(lines.is_empty(), "{lines:?}");
    }

    #[test]
    fn a_bound_super_is_not_the_builtin() {
        for src in [
            "def super():\n    return object\nclass A:\n    x = super().a()\n",
            "from compat import super\nclass A:\n    x = super().a()\n",
            "import super\nclass A:\n    x = super().a()\n",
            "class A:\n    super = object\n    x = super().a()\n",
            "try:\n    pass\nexcept Exception as super:\n    pass\nclass A:\n    x = super().a()\n",
            "def f(super):\n    return super\nclass A:\n    x = super().a()\n",
            "match 1:\n    case super:\n        pass\nclass A:\n    x = super().a()\n",
            "match 1:\n    case [*super]:\n        pass\nclass A:\n    x = super().a()\n",
            "match 1:\n    case {**super}:\n        pass\nclass A:\n    x = super().a()\n",
            "class B[super]:\n    pass\nclass A:\n    x = super().a()\n",
            "def f[super]():\n    pass\nclass A:\n    x = super().a()\n",
            "type T[super] = int\nclass A:\n    x = super().a()\n",
            "match 1:\n    case int() as super:\n        pass\nclass A:\n    x = super().a()\n",
            "match 1:\n    case C(x=super):\n        pass\nclass A:\n    x = super().a()\n",
            "match 1:\n    case [1, (2 | super)]:\n        pass\nclass A:\n    x = super().a()\n",
            "class B[*super]:\n    pass\nclass A:\n    x = super().a()\n",
            "class B[**super]:\n    pass\nclass A:\n    x = super().a()\n",
        ] {
            let lines = class_body_super_lines(src);
            assert!(lines.is_empty(), "{src}: {lines:?}");
        }
    }

    #[test]
    fn a_dynamic_nested_class_reaches_the_model() {
        let facts = analyze(
            "class X(models.Model):\n    _name = 'x'\n    def write(self, vals):\n        \
             class K(type(self)):\n            def write(self, v):\n                return super().write(v)\n            \
             def m(s):\n                super().a()\n                super(K, s).b()\n                \
             super(X, self).d()\n                if hasattr(super(), 'g'):\n                    super().g()\n                \
             return super().__e()\n            \
             def __getattr__(self, name):\n                return super().__getattr__(name)\n            \
             def get(self, name):\n                return super().__getattr__(name)\n        \
             class C(self.__class__):\n            def m(self):\n                return super().c()\n        \
             class M(type(self), dict):\n            def m(self):\n                return super().f()\n        \
             class P(dict):\n            def m(self):\n                return super().f()\n        \
             return K, C, M, P\n    \
             @classmethod\n    def make(cls):\n        class Meta(type(cls)):\n            \
             def m(self):\n                return super().h()\n        return Meta\n    \
             @staticmethod\n    def build(self):\n        class S(type(self)):\n            \
             def m(s):\n                return super().i()\n        return S\n",
            None,
        );
        let class = &facts.classes[0];
        let called: Vec<_> = class.model_super_calls.iter().map(|c| c.value.as_str()).collect();
        assert_eq!(called, ["write", "a", "b", "__getattr__", "c"]);
        assert!(class.super_calls.is_empty());
        assert!(class.extended.is_empty());
    }

    #[test]
    fn a_rebound_or_shadowed_self_names_no_model_class() {
        let nest = |class: &str, base: &str, call: &str| {
            format!("class {class}({base}):\n    def m(s):\n        return super().{call}()\n")
        };
        let indent = |src: &str, depth: usize| -> String {
            src.lines()
                .map(|line| format!("{}{line}\n", " ".repeat(depth)))
                .collect()
        };
        let under =
            |head: &str, class: &str, call: &str| format!("{head}\n{}", indent(&nest(class, "type(self)", call), 4));
        let method = |name: &str, body: String| format!("    def {name}(self):\n{}", indent(&body, 8));
        let m = [
            nest("A", "type(self)", "a"),
            under("def helper(self):", "B", "b"),
            under("def closure():", "C", "c"),
            under("class Holder:\n    self = 1", "D", "d"),
            nest("E", "self.__class__", "e"),
            under("for self in self:", "F", "f"),
        ]
        .concat();
        let src = [
            "class X(models.Model):\n    _name = 'x'\n".to_owned(),
            method("m", m),
            method("n", format!("self = self.env['y']\n{}", nest("G", "type(self)", "g"))),
            method("o", under("with x as self:", "H", "h")),
            method("p", under("if (self := y):", "I", "i")),
            method("q", format!("self |= y\n{}", nest("J", "type(self)", "j"))),
            method("r", format!("[x for self in y]\n{}", nest("K", "type(self)", "k"))),
            method(
                "s",
                format!("def f(x=(self := y)):\n    pass\n{}", nest("L", "type(self)", "l")),
            ),
            method(
                "t",
                format!(
                    "class Meta(metaclass=(self := y)):\n    pass\n{}",
                    nest("M", "type(self)", "m")
                ),
            ),
            method("u", format!("@(self := y)\n{}", nest("N", "type(self)", "n"))),
        ]
        .concat();
        let class = &analyze(&src, None).classes[0];
        let called: Vec<_> = class.model_super_calls.iter().map(|c| c.value.as_str()).collect();
        assert_eq!(called, ["a", "c", "e"], "{src}");
    }

    #[test]
    fn a_hasattr_test_guards_only_its_own_super_call() {
        let called = |body: &str| {
            let lines: String = body.lines().map(|line| format!("        {line}\n")).collect();
            let facts = analyze(
                &format!("class X(models.Model):\n    _name = 'x'\n    def m(self, other):\n{lines}"),
                None,
            );
            let class = &facts.classes[0];
            class.super_calls.iter().map(|c| c.value.clone()).collect::<Vec<_>>()
        };
        let none: [&str; 0] = [];
        let silent = [
            "if hasattr(super(), 'a'):\n    super().a()",
            "if hasattr(super(X, self), 'a'):\n    super(X, self).a()",
            "if x and hasattr(super(), 'a'):\n    super().a()",
            "if x:\n    pass\nelif hasattr(super(), 'a'):\n    super().a()",
            "if hasattr(super(), 'a'):\n    def f():\n        super().a()",
            "return super().a() if hasattr(super(), 'a') else None",
            "if not hasattr(super(), 'a'):\n    return\nsuper().a()",
            "if not hasattr(super(), 'a'):\n    raise E\nsuper().a()",
            "for r in self:\n    if not hasattr(super(), 'a'):\n        continue\n    super().a()",
            "for r in self:\n    if not hasattr(super(), 'a'):\n        break\n    super().a()",
            "if not hasattr(super(), 'a'):\n    pass\nelse:\n    super().a()",
            "if not hasattr(super(), 'a'):\n    pass\nelif x:\n    super().a()",
            "if not (x or not hasattr(super(), 'a')):\n    super().a()",
            "return not hasattr(super(), 'a') or super().a()",
            "return None if not hasattr(super(), 'a') else super().a()",
            "return hasattr(super(), 'a') and super().a()",
            "if x and hasattr(super(), 'a') and super().a():\n    pass",
            "if hasattr(super(X, self), 'a'):\n    super().a()",
            "if hasattr(super(), 'a'):\n    super(X, self).a()",
            "if hasattr(super(X, self.sudo()), 'a'):\n    super().a()",
            "if hasattr(super(), 'a'):\n    super(X, self.sudo()).a()",
            "if hasattr(super(X, self.sudo()), 'a'):\n    super(X, self.sudo()).a()",
            "if hasattr(super(), 'a'):\n    class K:\n        y = super(X, self).a()",
        ];
        for body in silent {
            assert_eq!(called(body), none, "{body}");
        }
        let reported = [
            "super().a()",
            "if hasattr(super(), 'a'):\n    pass\nsuper().a()",
            "if hasattr(super(), 'a'):\n    pass\nelse:\n    super().a()",
            "if hasattr(super(), 'a'):\n    pass\nelif x:\n    super().a()",
            "if hasattr(super(), 'a') or x:\n    super().a()",
            "if not hasattr(super(), 'a'):\n    super().a()",
            "if not hasattr(super(), 'a'):\n    x()\nsuper().a()",
            "for r in self:\n    if not hasattr(super(), 'a'):\n        continue\nsuper().a()",
            "for r in self:\n    if not hasattr(super(), 'a'):\n        break\nsuper().a()",
            "return hasattr(super(), 'a') or super().a()",
            "return not hasattr(super(), 'a') and super().a()",
            "if hasattr(self, 'a'):\n    super().a()",
            "if hasattr(super(Y, self), 'a'):\n    super(X, self).a()",
            "if hasattr(super(Y, self), 'a'):\n    super().a()",
            "if hasattr(super(X, other), 'a'):\n    super().a()",
            "if hasattr(super(X, other.sudo()), 'a'):\n    super().a()",
            "if hasattr(super(X, self, 1), 'a'):\n    super().a()",
            "return None if hasattr(super(), 'a') else super().a()",
        ];
        let other_name = silent.map(|body| body.replacen("'a'", "'b'", 1));
        for body in reported.iter().copied().chain(other_name.iter().map(String::as_str)) {
            assert_eq!(called(body), ["a"], "{body}");
        }
    }

    #[test]
    fn a_guarded_super_call_still_extends_the_method() {
        let facts = analyze(
            "class X(models.Model):\n    _name = 'x'\n    def write(self, vals):\n        \
             if hasattr(super(), 'write'):\n            super().write(vals)\n",
            None,
        );
        let class = &facts.classes[0];
        assert!(class.super_calls.is_empty());
        assert_eq!(class.extended, ["write"]);
        assert!(facts.diags.iter().any(|d| d.code == "OD119"));
    }

    /// Whether `body`, a method of a class, looks up `x.y` outside a guard.
    fn looks_up(body: &str) -> bool {
        let lines: String = body.lines().map(|line| format!("        {line}\n")).collect();
        let src = format!("class T(models.Model):\n    _name = 't'\n    def m(self):\n{lines}");
        let facts = analyze(&src, None);
        assert!(facts.diags.iter().all(|d| d.code != "OD000"), "{body}");
        facts.env_models.iter().any(|m| m.value == "x.y")
    }

    #[test]
    fn reads_a_runtime_test_of_a_soft_dependency_as_a_guard() {
        for test in [
            "'x.y' in self.env",
            "'x.y' in self.env.registry",
            "'f' in self._fields",
            "self.env.get('x.y')",
            "self.env.get('x.y') is not None",
            "(m := self.env.get('x.y')) is not None",
            "hasattr(self, 'f')",
            "hasattr(record.partner_id, 'f')",
            "x and hasattr(self, 'f')",
            "'m' in self.env['ir.module.module']._installed()",
            "self.env['ir.module.module']._get('m').state == 'installed'",
            "self.env['ir.module.module']._get('m').state in ('installed',)",
            "self.env['ir.module.module']._get('m').state != 'uninstalled'",
            "self.env['ir.module.module']._get('m').state not in ('uninstalled',)",
            "self.env['ir.module.module'].search([('name', '=', 'm')]).state == 'installed'",
            "self.env['ir.module.module'].sudo().search([('name', '=', 'm'), ('state', '=', 'installed')])",
            "self.env['ir.module.module'].search([('state', 'in', ['installed', 'to upgrade'])])",
            "self.env['ir.module.module'].search(domain=[('state', 'in', ('installed',))])",
            "request.env['ir.module.module'].search_count([('state', '=', 'installed')])",
            "'f' in self.env['a.b']",
            "not 'x.y' not in self.env",
        ] {
            assert!(!looks_up(&format!("if {test}:\n    self.env['x.y']")), "{test}");
        }
        for test in [
            "x",
            "hasattr(super(), 'f')",
            "hasattr(super(T, self), 'f')",
            "hasattr(self, name)",
            "hasattr(self)",
            "hasattr(request, 'f')",
            "hasattr(http.request, 'f')",
            "hasattr(self, '_f')",
            "self.env['ir.model']._get('x.y')",
            "self._get('m')",
            "self.env['res.partner']",
            "self.env[name]",
            "'f' in self.env[name]",
            "'f' in mapping['x.y']",
            "name in self.env",
            "name in self._fields",
            "self.env.get(name)",
            "self._fields.get(name)",
            "name in self.env['ir.module.module']._installed()",
            "self.env['ir.module.module']",
            "self.env['ir.module.module']._get('m')",
            "self.env['ir.module.module']._installed()",
            "'m' in self.env['ir.module.module'].search([])",
            "bool('x.y' in self.env)",
            "any('x.y' in e for e in envs)",
            "{'a': 'x.y' in self.env}",
            "('x.y' in self.env) if y else z",
        ] {
            assert!(looks_up(&format!("if {test}:\n    self.env['x.y']")), "{test}");
        }
    }

    #[test]
    fn a_test_opens_only_the_branch_that_shows_the_thing_there() {
        for reported in [
            "'x.y' not in self.env",
            "'f' not in request.env['a.b']",
            "not hasattr(self, 'f')",
            "not 'x.y' in self.env",
            "'m' not in self.env['ir.module.module']._installed()",
            "self.env['ir.module.module']._get('m').state != 'installed'",
            "self.env['ir.module.module']._get('m').state == 'uninstalled'",
            "self.env.get('x.y') is None",
        ] {
            assert!(looks_up(&format!("if {reported}:\n    self.env['x.y']")), "{reported}");
            assert!(
                !looks_up(&format!("if {reported}:\n    pass\nelse:\n    self.env['x.y']")),
                "{reported}"
            );
        }
        for silent in [
            "if 'x.y' not in self.env:\n    pass\nelse:\n    self.env['x.y']",
            "if not hasattr(self, 'f'):\n    pass\nelif y:\n    self.env['x.y']",
            "if not hasattr(self, 'f'):\n    pass\nelif y:\n    pass\nelse:\n    self.env['x.y']",
            "z = self.env['x.y'] if 'x.y' in self.env else None",
            "z = None if 'x.y' not in self.env else self.env['x.y']",
            "z = 'x.y' in self.env and self.env['x.y']",
            "z = y and hasattr(self, 'f') and self.env['x.y']",
        ] {
            assert!(!looks_up(silent), "{silent}");
        }
        for reported in [
            "if 'x.y' in self.env:\n    pass\nelse:\n    self.env['x.y']",
            "if 'x.y' in self.env or y:\n    self.env['x.y']",
            "if self.env['ir.module.module'].search_count([]) == 0:\n    self.env['x.y']",
            "if not ('x.y' in self.env and y):\n    self.env['x.y']",
            "z = self.env['x.y'] if 'x.y' not in self.env else None",
            "z = None if 'x.y' in self.env else self.env['x.y']",
            "z = 'x.y' not in self.env and self.env['x.y']",
            "z = not hasattr(self, 'f') and self.env['x.y']",
        ] {
            assert!(looks_up(reported), "{reported}");
        }
    }

    #[test]
    fn a_module_on_its_way_out_is_still_loaded() {
        let test = "self.env['ir.module.module']._get('m').state in ('installed', 'to upgrade', 'to remove')";
        assert!(!looks_up(&format!("if {test}:\n    self.env['x.y']")));
    }

    #[test]
    fn a_module_shows_itself_there_only_through_its_state() {
        let get = "self.env['ir.module.module']._get('m')";
        for test in [
            "state == 'uninstallable'",
            "state == 'to remove'",
            "state == 'to upgrade'",
            "state in ('to install', 'to upgrade')",
            "state in ('installed', 'to install')",
            "state in SOME_VARIABLE",
            "state == SOME_VARIABLE",
            "state in 'installed'",
            "state in ('installed', y)",
            "name == 'x'",
            "name in ('x', 'y')",
        ] {
            let test = format!("{get}.{test}");
            assert!(looks_up(&format!("if {test}:\n    self.env['x.y']")), "{test}");
            assert!(looks_up(&format!("if {test}:\n    return\nself.env['x.y']")), "{test}");
            assert!(
                looks_up(&format!("if {test}:\n    pass\nelse:\n    self.env['x.y']")),
                "{test}"
            );
        }
        let absent = [
            "m.state == 'uninstalled'",
            "m.state != 'installed'",
            "m.state in ('uninstalled', 'to remove')",
            "m.state in {'uninstalled', 'to remove'}",
            "m.state in ['uninstalled']",
            "m.state not in ('installed',)",
        ];
        for test in absent {
            assert!(
                looks_up(&format!("m = {get}\nif {test}:\n    self.env['x.y']")),
                "{test}"
            );
            assert!(
                !looks_up(&format!("m = {get}\nif {test}:\n    return\nself.env['x.y']")),
                "{test}"
            );
        }
        let both = format!("m = {get}\nif m and m.state == 'uninstalled':\n    self.env['x.y']");
        assert!(looks_up(&both));
        let present = format!("m = {get}\nif m and m.state == 'installed':\n    self.env['x.y']");
        assert!(!looks_up(&present));
        let through_a_holder =
            "m = self.env['ir.module.module']\nif m._get('m').state == 'installed':\n    self.env['x.y']";
        assert!(!looks_up(through_a_holder));
    }

    #[test]
    fn a_search_of_modules_shows_them_there_only_when_its_domain_asks_for_installed_ones() {
        let search = "self.env['ir.module.module'].search";
        for domain in [
            "",
            "[]",
            "domain",
            "[('name', '=', 'm')]",
            "[('state', '=', 'uninstalled')]",
            "[('name', '=', 'm'), ('state', '=', 'uninstalled')]",
            "[('state', '!=', 'installed')]",
            "[('state', 'not in', ['installed'])]",
            "[('state', 'in', ['uninstalled', 'to remove'])]",
            "[('state', '=', state)]",
            "[('state', 'in', states)]",
            "['|', ('state', '=', 'installed'), ('name', '=', 'm')]",
            "['!', ('state', '=', 'installed')]",
            "[term, ('state', '=', 'installed')]",
        ] {
            assert!(
                looks_up(&format!("if {search}({domain}):\n    self.env['x.y']")),
                "{domain}"
            );
        }
        let domain = "[('name', '=', 'm'), ('state', '=', 'uninstalled')]";
        assert!(looks_up(&format!(
            "if {search}({domain}):\n    return\nself.env['x.y']"
        )));
        let absent = format!("if {search}([('state', '=', 'installed')]):\n    return\nself.env['x.y']");
        assert!(looks_up(&absent));
        let elsewhere = "if self.env['res.partner'].search([('state', '=', 'installed')]):\n    self.env['x.y']";
        assert!(looks_up(elsewhere));
        let left_without = format!("if not {search}([('state', '=', 'installed')]):\n    return\nself.env['x.y']");
        assert!(!looks_up(&left_without));
    }

    #[test]
    fn a_test_that_fails_when_the_thing_is_absent_guards_the_rest_of_the_block() {
        for silent in [
            "if 'x.y' not in self.env:\n    self.skipTest('m')\nself.env['x.y']",
            "if 'x.y' not in cls.env:\n    cls.skipTest(cls, 'm')\ncls.env['x.y']",
            "if 'x.y' not in self.env:\n    return\nself.env['x.y']",
            "if 'x.y' not in self.env.registry:\n    return\nself.env['x.y']",
            "if not hasattr(self, 'f'):\n    raise E\nself.env['x.y']",
            "if self.env['ir.module.module']._get('m').state != 'installed':\n    return\nself.env['x.y']",
            "if self.env['ir.module.module']._get('m').state == 'uninstalled':\n    return\nself.env['x.y']",
            "if self.env.get('x.y') is None:\n    return\nself.env['x.y']",
            "if y or 'x.y' not in self.env:\n    return\nself.env['x.y']",
            "if not (y and 'x.y' in self.env):\n    return\nself.env['x.y']",
            "if 'x.y' not in self.env and 'f' not in self._fields:\n    return\nself.env['x.y']",
            "self.ensure_installed('m')\nself.env['x.y']",
            "cls.ensure_installed('m')\ncls.env['x.y']",
            "if a:\n    self.ensure_installed('m')\n    self.env['x.y']",
        ] {
            assert!(!looks_up(silent), "{silent}");
        }
        for reported in [
            "if x:\n    self.skipTest('m')\nself.env['x.y']",
            "if 'x.y' in self.env:\n    self.skipTest('m')\nself.env['x.y']",
            "if 'x.y' in self.env:\n    return\nself.env['x.y']",
            "if hasattr(self, 'f'):\n    return\nself.env['x.y']",
            "if self.env['ir.module.module']._get('m').state == 'installed':\n    return\nself.env['x.y']",
            "if y and 'x.y' not in self.env:\n    return\nself.env['x.y']",
            "if y and 'x.y' in self.env:\n    return\nself.env['x.y']",
            "if y or 'x.y' in self.env:\n    return\nself.env['x.y']",
            "if 'x.y' not in self.env:\n    pass\nself.env['x.y']",
            "if 'x.y' not in self.env:\n    self.other('m')\nself.env['x.y']",
            "self.env['x.y']\nif 'x.y' not in self.env:\n    self.skipTest('m')",
            "if a:\n    if 'x.y' not in self.env:\n        self.skipTest('m')\nself.env['x.y']",
            "ensure_installed('m')\nself.env['x.y']",
            "self.helper.ensure_installed('m')\nself.env['x.y']",
            "case.ensure_installed('m')\nself.env['x.y']",
            "try:\n    self.ensure_installed('m')\nexcept E:\n    pass\nself.env['x.y']",
            "self.ensure_installed(name)\nself.env['x.y']",
            "self.ensure_installed()\nself.env['x.y']",
            "self.env['x.y']\nself.ensure_installed('m')",
            "if a:\n    self.ensure_installed('m')\nself.env['x.y']",
        ] {
            assert!(looks_up(reported), "{reported}");
        }
    }

    #[test]
    fn a_try_guards_the_rest_when_it_looks_up_what_it_needs_and_every_handler_skips() {
        for silent in [
            "try:\n    self.env.ref('m.r')\nexcept ValueError:\n    self.skipTest('m')\nself.env['x.y']",
            "try:\n    z = self.env[name]\nexcept KeyError:\n    self.skipTest('m')\nself.env['x.y']",
            "try:\n    self.env.ref('m.r')\nexcept ValueError:\n    self.skipTest('m')\nexcept KeyError:\n    \
             self.skipTest('n')\nself.env['x.y']",
            "try:\n    self.env['x.y']\nexcept KeyError:\n    self.skipTest('m')",
            "try:\n    self.env['x.y']\nexcept (KeyError, ValueError):\n    self.skipTest('m')",
            "try:\n    self.env['x.y']\nexcept Exception:\n    self.skipTest('m')",
            "try:\n    self.env['x.y']\nexcept:\n    self.skipTest('m')",
            "try:\n    self.env.ref('m.r')\n    self.env['x.y']\nexcept ValueError:\n    self.skipTest('m')",
            "try:\n    self.env.ref('m.r')\nexcept ValueError:\n    self.skipTest('m')\nelse:\n    self.env['x.y']",
        ] {
            assert!(!looks_up(silent), "{silent}");
        }
        for reported in [
            "try:\n    a()\nexcept ValueError:\n    pass\nself.env['x.y']",
            "try:\n    requests.get(url)\nexcept ConnectionError:\n    self.skipTest('m')\nself.env['x.y']",
            "try:\n    self.env.ref('m.r')\nexcept ValueError:\n    b()\nexcept KeyError:\n    \
             self.skipTest('m')\nself.env['x.y']",
            "try:\n    self.env.ref('m.r')\nfinally:\n    b()\nself.env['x.y']",
            "try:\n    self.env['x.y']\nexcept KeyError:\n    pass",
            "try:\n    self.env['x.y']\nexcept ValueError:\n    self.skipTest('m')",
            "try:\n    self.env['x.y']\nexcept requests.ConnectionError:\n    self.skipTest('m')",
            "try:\n    self.env.ref('m.r')\nexcept KeyError:\n    self.skipTest('m')\nself.env['x.y']",
            "try:\n    self.env.ref('m.r')\nexcept ValueError:\n    self.env['x.y']\n    self.skipTest('m')",
            "try:\n    self.env.ref('m.r')\nexcept ValueError:\n    self.skipTest('m')\nfinally:\n    self.env['x.y']",
            "try:\n    self.env.ref('m.r', raise_if_not_found=False)\nexcept ValueError:\n    self.skipTest('m')\n\
             self.env['x.y']",
        ] {
            assert!(looks_up(reported), "{reported}");
        }
    }

    #[test]
    fn reads_the_tours_a_test_runs() {
        let src = r#"class T(HttpCase):
    def test(self):
        self.start_tour("/odoo", "a")
        self.start_tour("/odoo", tour_name='b', login="admin")
        self.start_tour("/odoo", "c", code="x")
        self.start_tour("/odoo", "d", code="x", ready="y")
        self.start_tour("/odoo", "e", **kw)
        self.start_tour("/odoo", f"f_{n}")
        self.browser_js("/", "odoo.startTour('g', {}); odoo.startTour( 'h')", "odoo.isTourReady('g')")
        self.browser_js("/", code="odoo.startTour(`i${n}`)", ready="odoo.isTourReady(`j`)")
        self.browser_js("/", "odoo.startTour(name)", "")
        self.browser_js("/", "odoo.startTour('k_' + n)", "odoo.isTourReady( 'l' )")

    @unittest.skip("flaky")
    def test_skipped(self):
        self.start_tour("/odoo", "m")

    @unittest.skip
    def test_bare_skip(self):
        self.start_tour("/odoo", "o")


@skip("gone")
class U(HttpCase):
    def test(self):
        self.start_tour("/odoo", "n")
"#;
        let shown: Vec<_> = analyze(src, None)
            .tour_names
            .iter()
            .map(|n| format!("{}@{}:{}", n.value, n.pos.line, n.pos.col))
            .collect();
        assert_eq!(
            shown,
            ["a@3:34", "b@4:44", "c@5:34", "g@9:47", "h@9:73", "j@10:87", "l@12:78"]
        );
    }

    #[test]
    fn tells_the_names_a_tour_call_quotes() {
        let code = "odoo.isTourReady('b') && odoo.startTour(\"a\", {}); odoo.startTour('x\\'y')";
        assert_eq!(tour_calls(code), [("b".to_owned(), 18), ("a".to_owned(), 41)]);
    }

    #[test]
    fn a_ref_behind_a_guard_is_kept_apart() {
        let ids = |refs: &[XmlRef]| refs.iter().map(|r| r.id.clone()).collect::<Vec<_>>();
        let facts = analyze(
            "class T(models.Model):\n    _name = 't'\n    def m(self):\n        \
             self.env.ref('a.before')\n        \
             if 'x.y' in self.env:\n            self.env.ref('a.opened')\n        \
             try:\n            self.env.ref('a.tried')\n        \
             except ValueError:\n            self.env.ref('a.caught')\n            self.skipTest('m')\n        \
             self.env.ref('a.after')\n",
            None,
        );
        assert_eq!(ids(&facts.xml_refs), ["a.before", "a.caught"]);
        let guarded: Vec<_> = facts.guarded_refs.into_iter().map(|g| g.xml_ref).collect();
        assert_eq!(ids(&guarded), ["a.opened", "a.tried", "a.after"]);
    }

    #[test]
    fn a_guard_names_what_it_proves() {
        let proven = |guard: &str| {
            let indent = if guard.ends_with(':') { "    " } else { "" };
            let lines: String = format!("{guard}\n{indent}self.env.ref('z.r')")
                .lines()
                .map(|line| format!("        {line}\n"))
                .collect();
            let src = format!("class T(models.Model):\n    _name = 't'\n    def m(self):\n{lines}");
            let mut facts = analyze(&src, None);
            assert!(facts.xml_refs.is_empty(), "{guard}");
            let names = |s: &Subject| match s {
                Subject::Module(m) => format!("module {m}"),
                Subject::Model(m) => format!("model {m}"),
            };
            let proven = facts.guarded_refs.pop().unwrap().proven;
            let way = |w: &Vec<Subject>| w.iter().map(names).collect::<Vec<_>>().join(", ");
            proven.map(|p| p.iter().map(way).collect::<Vec<_>>().join(" | "))
        };
        let module_state = "self.env['ir.module.module']";
        for (guard, names) in [
            ("self.ensure_installed('m')", "module m"),
            ("cls.ensure_installed('m')", "module m"),
            (
                &format!("if {module_state}._get('m').state != 'installed':\n    return"),
                "module m",
            ),
            (
                &format!("if {module_state}.sudo()._get('m').state == 'installed':"),
                "module m",
            ),
            (
                &format!("if {module_state}.search([('name', '=', 'm')]).state == 'uninstalled':\n    return"),
                "module m",
            ),
            (
                &format!("if {module_state}.search_count([('name', 'in', ['m', 'n']), ('state', '=', 'installed')]):"),
                "module m | module n",
            ),
            (
                &format!("if 'm' not in {module_state}._installed():\n    self.skipTest('m')"),
                "module m",
            ),
            (
                "try:\n    self.env.ref('m.r')\nexcept ValueError:\n    self.skipTest('m')",
                "module m",
            ),
            ("if 'x.y' in self.env:", "model x.y"),
            ("if 'x.y' not in self.env.registry:\n    return", "model x.y"),
            ("if 'x.y' in self.pool:", "model x.y"),
            ("if self.env.get('x.y'):", "model x.y"),
            ("if (m := self.env.get('x.y')) is not None:", "model x.y"),
            (
                "try:\n    self.env['x.y']\nexcept KeyError:\n    self.skipTest('m')",
                "model x.y",
            ),
            (
                "try:\n    self.env.ref('n.r', raise_if_not_found=False)\n    self.env.ref('m.r')\n\
                 except ValueError:\n    self.skipTest('m')",
                "module m",
            ),
            (
                "try:\n    if y:\n        self.env.ref('n.r')\n    self.env.ref('m.r') or self.env.ref('n.s')\n\
                 except ValueError:\n    self.skipTest('m')",
                "module m",
            ),
            (
                "try:\n    try:\n        self.env.ref('n.r')\n    except ValueError:\n        pass\n\
                 \x20   self.env['x.y']\nexcept (KeyError, ValueError):\n    self.skipTest('m')",
                "model x.y",
            ),
            (
                "try:\n    with y:\n        self.env.ref('n.r')\nexcept ValueError:\n    self.skipTest('m')",
                "module n",
            ),
            (
                "try:\n    with suppress(KeyError):\n        self.env.ref('n.r')\n    [self.env.ref(r) for r in y]\n\
                 except ValueError:\n    self.skipTest('m')",
                "",
            ),
            (
                "try:\n    with closing(self.env.ref('n.r')), suppress(E), self.env.ref('o.r'):\n        \
                 self.env.ref('p.r')\nexcept ValueError:\n    self.skipTest('m')",
                "module n",
            ),
            (
                "try:\n    try:\n        self.env.ref('n.r')\n    finally:\n        self.env.ref('o.r')\n\
                 except ValueError:\n    self.skipTest('m')",
                "module n, module o",
            ),
            (
                "try:\n    try:\n        self.env.ref('n.r')\n        self.env['x.y']\n    except KeyError:\n        \
                 pass\nexcept (KeyError, ValueError):\n    self.skipTest('m')",
                "module n",
            ),
            (
                "try:\n    try:\n        self.env['x.y']\n    except LookupError:\n        pass\n\
                 \x20   self.env.ref('n.r')\nexcept (KeyError, ValueError):\n    self.skipTest('m')",
                "module n",
            ),
            (
                "try:\n    try:\n        try:\n            self.env.ref('n.r')\n        except KeyError:\n            \
                 pass\n    except:\n        pass\n    self.env.ref('o.r')\nexcept ValueError:\n    self.skipTest('m')",
                "module o",
            ),
            (
                "try:\n    try:\n        try:\n            self.env.ref('n.r')\n        finally:\n            \
                 pass\n    except KeyError:\n        pass\nexcept ValueError:\n    self.skipTest('m')",
                "module n",
            ),
            ("if 'x.y' in self.env or 'z.w' in self.env:", "model x.y | model z.w"),
            (
                "if 'x.y' not in self.env and 'z.w' not in self.env:\n    return",
                "model x.y | model z.w",
            ),
            (
                "if not ('x.y' in self.env or 'z.w' in self.env):\n    return",
                "model x.y | model z.w",
            ),
            ("if hasattr(self, 'f') or 'x.y' in self.env:", "model x.y"),
            ("if 'x.y' in self.env or 'x.y' in self.pool:", "model x.y"),
            (
                "if ('a.b' in self.env or 'c.d' in self.env) and 'x.y' in self.env:",
                "model a.b, model x.y | model c.d, model x.y",
            ),
            (
                "if 'a.b' in self.env or ('a.b' in self.env and 'x.y' in self.env):",
                "model a.b",
            ),
            (
                "if ('a.b' in self.env and 'x.y' in self.env) or 'a.b' in self.env:",
                "model a.b",
            ),
            ("if 'x.y' in self.env and 'x.y' in self.pool:", "model x.y"),
            (
                &format!("if 'x.y' in self.env or {module_state}._get('m').state == 'installed':"),
                "model x.y | module m",
            ),
            (
                &format!("if {module_state}.search_count([('name', 'in', []), ('state', '=', 'installed')]):"),
                "",
            ),
            (
                "self.ensure_installed('m')\nif y and 'x.y' in self.env:",
                "module m, model x.y",
            ),
            (
                "if 'x.y' in self.env and 'm' in self.env['ir.module.module']._installed():",
                "model x.y, module m",
            ),
        ] {
            assert_eq!(proven(guard).as_deref(), Some(names), "{guard}");
        }
        for guard in [
            "if hasattr(self, 'f'):",
            "if 'f' in self._fields:",
            "if 'f' in self.env['a.b']:",
            "a = 'x.y' in self.env\nif a:",
            "a = self.env['ir.module.module']._get('m')\nif a.state != 'installed':\n    return",
            &format!("if {module_state}.search([('state', '=', 'installed')]):"),
            &format!("if {module_state}._get(name).state == 'installed':"),
            "try:\n    self.env.ref(RECORD)\nexcept ValueError:\n    self.skipTest('m')",
            "try:\n    self.env[name]\nexcept KeyError:\n    self.skipTest('m')",
            "self.ensure_installed('m')\nif hasattr(self, 'f'):",
        ] {
            assert_eq!(proven(guard), None, "{guard}");
        }
    }

    #[test]
    fn a_guard_passes_at_least_one_way_and_at_most_the_cap() {
        let ways = |test: &str| {
            let src = format!(
                "class T(models.Model):\n    _name = 't'\n    def m(self):\n        if {test}:\n            \
                 self.env.ref('z.r')\n"
            );
            analyze(&src, None).guarded_refs.pop().unwrap().proven.unwrap()
        };
        let either = |n: usize| format!("('a{n}.b' in self.env or 'c{n}.d' in self.env or 'e{n}.f' in self.env)");
        let long = ways(&(0..6).map(either).collect::<Vec<_>>().join(" and "));
        assert_eq!(long.len(), GUARD_WAYS);
        assert!(long.iter().all(|way| way.len() == 6));
        let none = "self.env['ir.module.module'].search_count([('name', 'in', []), ('state', '=', 'installed')])";
        assert_eq!(ways(none), [vec![]]);
    }

    #[test]
    fn a_value_that_holds_a_guard_guards_like_the_guard() {
        for silent in [
            "a = 'x.y' in self.env\nif a:\n    self.env['x.y']",
            "a: bool = 'x.y' in self.env\nif a:\n    self.env['x.y']",
            "a = 'x.y' in self.env\nb = a and y\nif b:\n    self.env['x.y']",
            "a = 'x.y' in self.env\nif y and a:\n    self.env['x.y']",
            "a = 'x.y' in self.env\nif not a:\n    return\nself.env['x.y']",
            "a = 'x.y' not in self.env\nif a:\n    return\nself.env['x.y']",
            "a = 'x.y' not in self.env\nif not a:\n    self.env['x.y']",
            "a = 'x.y' not in self.env\nb = a or y\nif b:\n    return\nself.env['x.y']",
            "a = self.env['ir.module.module']._get('m')\nif a.state != 'installed':\n    return\nself.env['x.y']",
            "a = self.env['ir.module.module'].sudo()\nif a.search([('state', '=', 'installed')]):\n    self.env['x.y']",
            "a = self.env['ir.module.module'].search([('state', '=', 'installed')])\nif a:\n    self.env['x.y']",
            "a = self.env['ir.module.module']._installed()\nif 'm' in a:\n    self.env['x.y']",
            "a = False\nif y:\n    a = 'x.y' in self.env\nif a:\n    self.env['x.y']",
            "self.a = 'x.y' in self.env\nif self.a:\n    self.env['x.y']",
            "self.a = 'x.y' not in self.env\nif self.a:\n    return\nself.env['x.y']",
            "self.a = 'x.y' in self.env\nself.a = False\nif self.a:\n    self.env['x.y']",
            "self.a = self.env['ir.module.module']._installed()\nif 'm' in self.a:\n    self.env['x.y']",
            "b = 'x.y' in self.env\ncls.a = b\nif self.a:\n    self.env['x.y']",
            "a = 'x.y' in self.env\ndef f():\n    if a:\n        self.env['x.y']",
            "a = 'x.y' in self.env\nif a:\n    self.env['x.y']\na = y",
            "a = 'x.y' in self.env\ndef f():\n    a = y\nif a:\n    self.env['x.y']",
        ] {
            assert!(!looks_up(silent), "{silent}");
        }
        for reported in [
            "a = y\nif a:\n    self.env['x.y']",
            "self.a = y\nif self.a:\n    self.env['x.y']",
            "other.a = 'x.y' in self.env\nif other.a:\n    self.env['x.y']",
            "a = 'x.y' in self.env\na = y\nif a:\n    self.env['x.y']",
            "a = 'x.y' in self.env\na += 1\nif a:\n    self.env['x.y']",
            "a = 'x.y' in self.env\na, b = y\nif a:\n    self.env['x.y']",
            "a = 'x.y' in self.env\nfor a in y:\n    if a:\n        self.env['x.y']",
            "a = y\nif a:\n    self.env['x.y']\na = 'x.y' in self.env",
            "a = 'x.y' in self.env\nif self.a:\n    self.env['x.y']",
            "self.a = 'x.y' in self.env\nif a:\n    self.env['x.y']",
            "a = 'x.y' not in self.env\nif a:\n    self.env['x.y']",
            "a = 'x.y' not in self.env\nif not a:\n    return\nself.env['x.y']",
            "a = hasattr(self, 'f') or y\nif a:\n    self.env['x.y']",
            "self.a = 'x.y' not in self.env\nif self.a:\n    self.env['x.y']",
            "a = self.env['ir.module.module']._get('m')\nif a:\n    self.env['x.y']",
            "a = self.env['ir.module.module'].search([('name', '=', 'm')])\nif a:\n    self.env['x.y']",
            "a = self.env['ir.module.module']._get('m')\nif not a:\n    return\nself.env['x.y']",
            "a = self.env['ir.module.module']._get('m')\nif 'm' in a:\n    self.env['x.y']",
            "a = self.env['ir.module.module']._installed()\nif a:\n    self.env['x.y']",
            "a = self.env['ir.module.module']._installed()\nif a.state == 'installed':\n    self.env['x.y']",
            "a = self._fields.get(name)\nif a:\n    self.env['x.y']",
            "a = self._fields.get(name)\nif not a:\n    raise E\nself.env['x.y']",
            "a = [n for n in y if 'x.y' in self.env]\nif a:\n    self.env['x.y']",
            "a = {'b': 'x.y' in self.env}\nif a:\n    self.env['x.y']",
            "a = b('x.y' in self.env)\nif a:\n    self.env['x.y']",
            "a = y if 'x.y' in self.env else z\nif a:\n    self.env['x.y']",
            "def f():\n    a = 'x.y' in self.env\nif a:\n    self.env['x.y']",
        ] {
            assert!(looks_up(reported), "{reported}");
        }
    }

    #[test]
    fn a_holder_stays_in_its_scope() {
        let reached = |src: &str| analyze(src, None).env_models.iter().any(|m| m.value == "x.y");
        let across_methods = "class T:\n    def a(self):\n        self.f = 'x.y' in self.env\n    \
                              def b(self):\n        if self.f:\n            self.env['x.y']\n";
        assert!(!reached(across_methods));
        let local = "class T:\n    def a(self):\n        f = 'x.y' in self.env\n    \
                     def b(self, f):\n        if f:\n            self.env['x.y']\n";
        assert!(reached(local));
        let other_class = "class S:\n    def a(self):\n        self.f = 'x.y' in self.env\n\
                           class T:\n    def b(self):\n        if self.f:\n            self.env['x.y']\n";
        assert!(reached(other_class));
        let nested_class = "class S:\n    class N:\n        def a(self):\n            self.f = 'x.y' in self.env\n    \
                            def b(self):\n        if self.f:\n            self.env['x.y']\n";
        assert!(reached(nested_class));
        let outside_a_class = "def a(self):\n    self.f = 'x.y' in self.env\n\
                               def b(self):\n    if self.f:\n        self.env['x.y']\n";
        assert!(reached(outside_a_class));
        let cleared_in_a_method = "class T:\n    def a(self):\n        self.f = 'x.y' in self.env\n    \
                                   def b(self):\n        self.f = False\n    \
                                   def c(self):\n        if self.f:\n            self.env['x.y']\n";
        assert!(!reached(cleared_in_a_method));
    }

    #[test]
    fn reads_the_method_names_of_loop_and_match_blocks() {
        let body = "    for a in b:\n        def in_for(self):\n            pass\n    \
                    else:\n        def in_for_else(self):\n            pass\n    \
                    while c:\n        def in_while(self):\n            pass\n    \
                    else:\n        def in_while_else(self):\n            pass\n    \
                    match d:\n        case 1:\n            def in_case(self):\n                pass\n        \
                    case _:\n            def in_default(self):\n                pass\n    \
                    for e in f:\n        if g:\n            def in_if_in_for(self):\n                pass\n    \
                    for _ in h:\n        name_get = _legacy\n        data = 3\n    \
                    while i:\n        alias_while: int = partialmethod(_set)\n    \
                    match j:\n        case 1:\n            alias_case = api.model(_set)\n";
        assert_eq!(
            method_names(body),
            [
                "in_for",
                "in_for_else",
                "in_while",
                "in_while_else",
                "in_case",
                "in_default",
                "in_if_in_for",
                "name_get",
                "alias_while",
                "alias_case"
            ]
        );
    }

    #[test]
    fn a_def_nested_in_a_loop_or_match_block_is_no_method_of_the_class() {
        let blocks = [
            ("    for a in b:\n", "        "),
            ("    while a:\n", "        "),
            ("    match a:\n        case 1:\n", "            "),
        ];
        for (head, indent) in blocks {
            let in_class = format!("{head}{indent}class N:\n{indent}    def x(self):\n{indent}        pass\n");
            assert!(method_names(&in_class).is_empty(), "{head}");
            let in_def = format!("{head}{indent}def outer(self):\n{indent}    def x(self):\n{indent}        pass\n");
            assert_eq!(method_names(&in_def), ["outer"], "{head}");
        }
    }

    #[test]
    fn reads_date_name_as_an_attribute() {
        let date_name = |value: &str| {
            let facts = analyze(
                &format!("class X(models.Model):\n    _name = 'x'\n    _date_name = {value}\n"),
                None,
            );
            let class = &facts.classes[0];
            assert!(class.methods.is_empty() && class.fields.is_empty());
            class.attr("_date_name").map(|a| a.value.clone())
        };
        assert_eq!(
            date_name("'planned_on'"),
            Some(OptionValue::Str("planned_on".to_owned()))
        );
        assert_eq!(date_name("DATE_FIELD"), Some(OptionValue::Other));
    }

    #[test]
    fn reads_parent_store_auto_and_delegations() {
        let facts = analyze(
            "class X(models.Model):\n    _name = 'x'\n    company_id = fields.Many2one('res.company', delegate=True)\n    \
             _inherits = {'res.partner': 'partner_id', 'res.company': 'company_id'}\n    _parent_store = True\n    \
             _auto = AUTO\n",
            None,
        );
        let class = &facts.classes[0];
        assert_eq!(
            class.attr("_parent_store").map(|a| (&a.value, a.pos.line)),
            Some((&OptionValue::Bool(true), 5))
        );
        assert_eq!(class.attr("_auto").map(|a| &a.value), Some(&OptionValue::Other));
        let delegations: Vec<_> = class
            .delegations
            .iter()
            .map(|(parent, d)| (parent.as_str(), d.value.as_str(), d.pos.col))
            .collect();
        assert_eq!(
            delegations,
            [("res.partner", "partner_id", 33), ("res.company", "company_id", 62)]
        );
        assert!(!class.inherits_unknown);
        assert_eq!(
            class.inherits,
            [
                ("res.partner".to_owned(), "partner_id".to_owned()),
                ("res.company".to_owned(), "company_id".to_owned())
            ]
        );
    }

    #[test]
    fn reads_register_from_the_own_body() {
        let registered = |body: &str| {
            let facts = analyze(
                &format!("class X(models.Model):\n    _name = 'x'\n{body}\n\nclass Y(X):\n    _name = 'y'\n"),
                None,
            );
            let [x, y] = &facts.classes[..] else {
                panic!("expected two classes, got {:?}", facts.classes);
            };
            (x.registered(), y.registered())
        };
        assert_eq!(registered("    _register = False"), (false, true));
        assert_eq!(registered("    _register = None"), (false, true));
        assert_eq!(registered("    _register = 0"), (false, true));
        assert_eq!(registered("    _register = True"), (true, true));
        assert_eq!(registered("    _register = REGISTER"), (true, true));
        assert_eq!(registered(""), (true, true));
    }

    #[test]
    fn counts_the_osv_aliases_as_model_bases() {
        for (base, kind) in [
            ("osv.osv", ModelKind::Model),
            ("osv", ModelKind::Model),
            ("osv.osv_memory", ModelKind::Transient),
            ("osv.osv_abstract", ModelKind::Abstract),
        ] {
            let facts = analyze(&format!("class X({base}):\n    _name = 'x'\n"), None);
            let class = &facts.classes[0];
            assert_eq!(class.kind, kind, "{base}");
            assert!(class.plain_bases.is_empty(), "{base}");
        }
    }

    #[test]
    fn reads_an_imported_base_model_by_its_series() {
        let read = |import: &str, base: &str, series: Option<&str>| {
            let src = format!("{import}\nclass X({base}):\n    _name = 'x'\n");
            let facts = analyze(&src, series.and_then(Series::parse));
            let class = facts.classes.into_iter().next().unwrap();
            (class.kind, class.on_model_base, class.plain_bases.len())
        };
        for (import, base) in [
            ("from odoo import models", "models.BaseModel"),
            ("from openerp import models", "models.BaseModel"),
            ("from odoo.models import BaseModel", "BaseModel"),
            ("from odoo.models import BaseModel as Root", "Root"),
            ("from odoo.orm import models", "models.BaseModel"),
            ("import odoo.orm.models", "odoo.orm.models.BaseModel"),
            ("from openerp.osv import orm", "orm.BaseModel"),
            ("from openerp.osv.orm import BaseModel", "BaseModel"),
        ] {
            for (series, kind) in [
                (Some("9.0"), ModelKind::Model),
                (Some("9.saas~9"), ModelKind::Model),
                (Some("9.saas~10"), ModelKind::Abstract),
                (Some("10.0"), ModelKind::Abstract),
                (Some("20.0"), ModelKind::Abstract),
                (None, ModelKind::Abstract),
            ] {
                assert_eq!(
                    read(import, base, series),
                    (kind, true, 0),
                    "{import}: {base} {series:?}"
                );
            }
        }
        for (import, base) in [
            ("from pydantic import BaseModel", "BaseModel"),
            ("from odoo.addons.kit.models.common import BaseModel", "BaseModel"),
            ("from odoo.addons.kit import models", "models.BaseModel"),
            ("from .common import BaseModel", "BaseModel"),
            ("class BaseModel:\n    pass", "BaseModel"),
            ("", "BaseModel"),
            ("", "models.BaseModel"),
        ] {
            for series in [Some("9.0"), Some("18.0"), None] {
                assert_eq!(
                    read(import, base, series),
                    (ModelKind::Model, false, 1),
                    "{import}: {base} {series:?}"
                );
            }
        }
    }

    #[test]
    fn base_model_gives_the_kind_only_when_no_other_base_does() {
        let helpers = |root: &str| {
            format!(
                "class Help({root}):\n    _register = False\n\nclass Deep(Help):\n    _register = False\n\n\
                 class Deeper(Deep):\n    _register = False\n\n"
            )
        };
        let direct = format!("from odoo import models\n{}", helpers("models.BaseModel"));
        let checked = format!(
            "from odoo import models\nif TYPE_CHECKING:\n    from odoo.models import BaseModel\nelse:\n    \
             BaseModel = object\n\n{}",
            helpers("BaseModel")
        );
        for head in [direct, checked] {
            for (series, alone) in [
                (Some("9.0"), ModelKind::Model),
                (Some("18.0"), ModelKind::Abstract),
                (None, ModelKind::Abstract),
            ] {
                let kind = |bases: &str| {
                    let src = format!("{head}class X({bases}):\n    _name = 'x'\n\nclass Y(X):\n    _name = 'y'\n");
                    let read = |src: &str| {
                        let facts = analyze(src, series.and_then(Series::parse));
                        let of = |model: &str| facts.classes.iter().find(|c| c.model == model).unwrap().kind;
                        assert_eq!(of("x"), of("y"), "{bases} {series:?}");
                        of("x")
                    };
                    let kind = read(&src);
                    assert_eq!(read(&format!("{src}\nprint 'x'\n")), kind, "{bases} {series:?}");
                    kind
                };
                for helper in ["Help", "Deep", "Deeper"] {
                    assert_eq!(kind(helper), alone, "{helper} {series:?}");
                    assert_eq!(kind(&format!("Layout, {helper}")), alone, "{helper} {series:?}");
                    for (base, own) in [
                        ("models.Model", ModelKind::Model),
                        ("models.TransientModel", ModelKind::Transient),
                        ("models.AbstractModel", ModelKind::Abstract),
                    ] {
                        assert_eq!(kind(&format!("{helper}, {base}")), own, "{helper}, {base} {series:?}");
                        assert_eq!(kind(&format!("{base}, {helper}")), own, "{base}, {helper} {series:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn an_abstract_helper_gives_the_kind_first_only_before_9_saas_10() {
        let kind = |series: Option<&str>| {
            let src = "class Help(models.AbstractModel):\n    _register = False\n\n\
                       class X(Help, models.Model):\n    _name = 'x'\n";
            let facts = analyze(src, series.and_then(Series::parse));
            facts.classes.last().unwrap().kind
        };
        assert_eq!(kind(Some("9.0")), ModelKind::Abstract);
        assert_eq!(kind(Some("9.saas~9")), ModelKind::Abstract);
        for series in [Some("9.saas~10"), Some("18.0"), None] {
            assert_eq!(kind(series), ModelKind::Model, "{series:?}");
        }
    }

    #[test]
    fn names_a_nameless_class_on_base_model() {
        let models = |import: &str| {
            let src = format!("{import}\nclass X(BaseModel):\n    _description = 'X'\n");
            let facts = analyze(&src, Series::parse("20.0"));
            facts.classes.into_iter().map(|c| c.model).collect::<Vec<_>>()
        };
        assert_eq!(models("from odoo.models import BaseModel"), ["x"]);
        assert!(models("from pydantic import BaseModel").is_empty());
    }

    #[test]
    fn a_table_bound_where_the_scan_does_not_read_it_is_hidden() {
        let read = |body: &str| {
            let body: String = body.lines().map(|line| format!("    {line}\n")).collect();
            let source = format!("{ORM_IMPORTS}class X(models.Model):\n    _name = 'x'\n{body}");
            let parsed = analyze(&source, Series::parse("10.0")).classes.remove(0);
            let unread = analyze(&format!("{source}\nprint 'x'\n"), Series::parse("10.0"))
                .classes
                .remove(0);
            assert!(unread.unread);
            assert_eq!(
                (&unread.table, unread.table_hidden),
                (&parsed.table, parsed.table_hidden),
                "{body}"
            );
            let table = match parsed.table {
                Some(OptionValue::Str(table)) => Some(table),
                table => {
                    assert_eq!(table, None);
                    None
                }
            };
            (table, parsed.table_hidden)
        };
        let set = |table: &str| Some(table.to_owned());
        for hidden in [
            "if NEW:\n    _table = 'b'",
            "if NEW:\n    pass\nelse:\n    _table = 'b'",
            "try:\n    _table = 'b'\nexcept NameError:\n    pass",
            "for _table in TABLES:\n    pass",
            "while NEW:\n    _table = 'b'",
            "with OPEN as _table:\n    pass",
            "_table, _order = 'b', 'id'",
            "_table += '_b'",
            "del _table",
        ] {
            assert_eq!(read(hidden), (None, true), "{hidden}");
            assert_eq!(read(&format!("_table = 'a'\n{hidden}")), (set("a"), true), "{hidden}");
            assert_eq!(read(&format!("{hidden}\n_table = 'c'")), (set("c"), false), "{hidden}");
        }
        for shown in [
            "",
            "if NEW:\n    table = 'b'",
            "_table: str",
            "X._table = 'b'",
            "def f(self):\n    _table = 'b'",
        ] {
            assert_eq!(read(shown), (None, false), "{shown}");
        }
    }

    #[test]
    fn reads_the_kind_of_a_file_base_through_its_binding() {
        let base = "class Base(models.AbstractModel):\n    _name = 'b'\n";
        for (between, kind) in [
            ("", ModelKind::Abstract),
            ("Base = DomainOwn\n", ModelKind::Model),
            ("from .common import Base\n", ModelKind::Model),
            ("class Base:\n    pass\n", ModelKind::Model),
            (
                "class Base(models.TransientModel):\n    _name = 'c'\n",
                ModelKind::Transient,
            ),
            (
                "def make():\n    class Base(models.TransientModel):\n        _name = 'c'\n",
                ModelKind::Abstract,
            ),
            ("[Base for Base in ()]\nBase: type\n", ModelKind::Abstract),
            ("[b for b in () if (Base := b)]\n", ModelKind::Model),
        ] {
            let facts = analyze(&format!("{base}{between}class X(Base):\n    _name = 'x'\n"), None);
            assert_eq!(facts.classes.last().unwrap().kind, kind, "{between}");
        }
        let rebound_below = format!("{base}class X(Base):\n    _name = 'x'\nBase = DomainOwn\n");
        assert_eq!(analyze(&rebound_below, None).classes[1].kind, ModelKind::Abstract);
        let dotted =
            "import kit\nclass Layout(models.AbstractModel):\n    _name = 'y'\nclass X(kit.Layout):\n    _name = 'x'\n";
        assert_eq!(analyze(dotted, None).classes[1].kind, ModelKind::Model);
        let nested = "class Outer:\n    class Inner(models.AbstractModel):\n        _name = 'y'\nclass X(Outer.Inner):\n    _name = 'x'\n";
        assert_eq!(analyze(nested, None).classes.last().unwrap().kind, ModelKind::Abstract);
    }

    #[test]
    fn reads_the_kind_of_a_file_base_a_block_defines_by_name() {
        let base = "class Base(models.AbstractModel):\n    _name = 'b'\n";
        for (block, kind) in [
            (
                "if MADE:\n    class Base(models.AbstractModel):\n        _name = 'c'\n",
                ModelKind::Abstract,
            ),
            (
                "try:\n    class Base(models.TransientModel):\n        _name = 'c'\nexcept ValueError:\n    pass\n",
                ModelKind::Transient,
            ),
            (
                "if MADE:\n    class Base(models.AbstractModel):\n        _name = 'c'\nelse:\n    Base = DomainOwn\n",
                ModelKind::Model,
            ),
        ] {
            let facts = analyze(&format!("{base}{block}class X(Base):\n    _name = 'x'\n"), None);
            assert_eq!(facts.classes.last().unwrap().kind, kind, "{block}");
        }
    }

    #[test]
    fn a_class_below_the_module_body_reads_a_file_base_by_name() {
        let base = "class Base(models.AbstractModel):\n    _name = 'b'\nBase = DomainOwn\n";
        for head in ["def make():\n", "if MADE:\n"] {
            let facts = analyze(&format!("{base}{head}    class X(Base):\n        _name = 'x'\n"), None);
            assert_eq!(facts.classes[1].kind, ModelKind::Abstract, "{head}");
        }
    }

    #[test]
    fn a_nameless_class_on_a_rebound_base_names_no_model() {
        let models = |between: &str| {
            let src = format!(
                "{ORM_IMPORTS}class Base(models.AbstractModel):\n    _name = 'b'\n{between}class X(Base):\n    a = fields.Char()\n"
            );
            let facts = analyze(&src, Series::parse("20.0"));
            facts.classes.into_iter().map(|c| c.model).collect::<Vec<_>>()
        };
        assert_eq!(models(""), ["b", "x"]);
        assert_eq!(models("Base = DomainOwn\n"), ["b"]);
    }

    #[test]
    fn counts_cached_model_as_a_model_base() {
        for base in ["models.CachedModel", "CachedModel"] {
            let facts = analyze(&format!("class X({base}):\n    _name = 'x'\n"), None);
            let class = &facts.classes[0];
            assert_eq!(class.kind, ModelKind::Model, "{base}");
            assert!(class.plain_bases.is_empty(), "{base}");
        }
        let facts = analyze("class X(models.CachedModel, Layout):\n    _name = 'x'\n", None);
        assert_eq!(facts.classes[0].plain_bases, ["Layout"]);
    }

    #[test]
    fn flags_a_class_on_cached_model() {
        for (base, cached) in [
            ("models.CachedModel", true),
            ("CachedModel", true),
            ("models.CachedModel, Layout", true),
            ("models.Model", false),
            ("Layout, models.Model", false),
        ] {
            let facts = analyze(&format!("class X({base}):\n    _name = 'x'\n"), None);
            assert_eq!(facts.classes[0].cached, cached, "{base}");
        }
    }

    #[test]
    fn names_a_plain_base_only_when_written_as_a_bare_name() {
        let facts = analyze(
            "class X(models.Model, Layout, mixins.Layout, Layout()):\n    _name = 'x'\n",
            None,
        );
        assert_eq!(facts.classes[0].plain_bases, ["Layout", "", ""]);
    }

    #[test]
    fn keeps_a_class_of_the_file_that_holds_no_field_from_the_opaque_bases() {
        let class = "class X(models.Model, Layout):\n    _name = 'x'\n";
        for (layout, methods) in [
            ("class Layout:\n    pass\n", &[][..]),
            (
                "class Layout(object):\n    \"\"\"Doc.\"\"\"\n    __slots__ = ()\n    kind: str\n    def a(self):\n        pass\n",
                &["__slots__", "a"],
            ),
            ("class Layout:\n    ...\n", &[]),
            ("from .mixins import *\nclass Layout:\n    pass\n", &[]),
            (
                "class Layout:\n    def __call__(self):\n        pass\n    def __seal(self):\n        pass\n",
                &["__call__", "_Layout__seal"],
            ),
            ("class Layout:\n    pass\nclass Layout:\n    size = 1\n", &["size"]),
        ] {
            let facts = analyze(&format!("{layout}{class}"), None);
            assert_eq!(facts.classes[0].plain_bases, ["Layout"], "{layout}");
            assert!(facts.classes[0].opaque_bases.is_empty(), "{layout}");
            assert_eq!(facts.classes[0].base_methods, methods, "{layout}");
        }
    }

    #[test]
    fn keeps_a_plain_base_that_may_hold_a_field_in_the_opaque_bases() {
        let class = "class X(models.Model, Layout):\n    _name = 'x'\n";
        for layout in [
            "",
            "from .mixins import Layout\n",
            "class Layout:\n    name = fields.Char()\n",
            "class Layout:\n    name = MADE\n",
            "class Layout:\n    if MADE:\n        name = fields.Char()\n",
            "class Layout:\n    _columns = {'name': MADE}\n",
            "class Layout:\n    _inherit = 'res.partner'\n",
            "class Layout(Other):\n    pass\n",
            "class Layout(metaclass=Made):\n    pass\n",
            "@made\nclass Layout:\n    pass\n",
            "if MADE:\n    class Layout:\n        pass\n",
            "try:\n    from .mixins import Layout\nexcept ImportError:\n    class Layout:\n        pass\n",
            "class Layout:\n    pass\nfrom .mixins import Layout\n",
            "class Layout:\n    pass\nLayout = make(Layout)\n",
            "class Layout:\n    pass\nclass Layout:\n    name = fields.Char()\n",
            "class Layout:\n    pass\nfrom .mixins import *\n",
            "class Layout:\n    pass\ntry:\n    from .mixins import *\nexcept ImportError:\n    pass\n",
        ] {
            let facts = analyze(&format!("{layout}{class}"), None);
            let class = facts.classes.last().unwrap();
            assert_eq!(class.opaque_bases.len(), 1, "{layout}");
            assert!(class.base_methods.is_empty(), "{layout}");
        }
    }

    #[test]
    fn reads_a_plain_base_by_series() {
        let class = "class X(Layout, models.Model):\n    _name = 'x'\n";
        let opaque = |layout: &str, series| {
            let facts = analyze(&format!("{layout}{class}"), Series::parse(series));
            facts.classes.last().unwrap().opaque_bases.len() == 1
        };
        for layout in [
            "class Layout:\n    sizes = {'a': 1}\n",
            "class Layout:\n    kinds = {'a', 'b'}\n",
            "class Layout:\n    log = logging.getLogger(__name__)\n",
            "class Layout:\n    name = fields.Char()\n",
            "class Layout:\n    def __init_subclass__(cls, **kwargs):\n        super().__init_subclass__(**kwargs)\n",
        ] {
            assert!(!opaque(layout, "saas~14.4"), "{layout}");
            assert!(opaque(layout, "saas~14.3"), "{layout}");
            assert!(opaque(layout, ""), "{layout}");
        }
        for layout in [
            "class Layout:\n    _inherits = {'res.partner': 'partner_id'}\n",
            "class Layout:\n    vars()['action_go'] = go\n",
            "class Layout:\n    vars()['action_go'] = 'go'\n",
            "class Layout:\n    size, vars()['action_go'] = 1, 'go'\n",
        ] {
            for series in ["saas~14.4", "saas~14.3", ""] {
                assert!(opaque(layout, series), "{layout} {series}");
            }
        }
    }

    #[test]
    fn reads_a_class_of_the_file_below_the_class_as_an_opaque_base() {
        let facts = analyze(
            "class X(models.Model, Layout):\n    _name = 'x'\nclass Layout:\n    pass\n",
            None,
        );
        assert_eq!(facts.classes[0].opaque_bases, [BaseSource::Unread]);
    }

    #[test]
    fn reads_where_the_module_body_binds_each_plain_base() {
        let imported = |level, path: &str| BaseSource::Imported {
            level,
            path: path.to_owned(),
        };
        for (above, base, source) in [
            ("from .mixins import Layout\n", "Layout", imported(1, "mixins.Layout")),
            (
                "from .mixins import Grid as Layout\n",
                "Layout",
                imported(1, "mixins.Grid"),
            ),
            ("from . import mixins\n", "mixins.Layout", imported(1, "mixins.Layout")),
            (
                "from ..lib.mixins import Layout\n",
                "Layout",
                imported(2, "lib.mixins.Layout"),
            ),
            (
                "import odoo.addons.kit.models\n",
                "odoo.addons.kit.models.Layout",
                imported(0, "odoo.addons.kit.models.Layout"),
            ),
            (
                "import odoo.addons.kit.models as kit\n",
                "kit.Layout",
                imported(0, "odoo.addons.kit.models.Layout"),
            ),
            (
                "from odoo.addons.kit.models.mixins import Layout\n",
                "Layout",
                imported(0, "odoo.addons.kit.models.mixins.Layout"),
            ),
            (
                "class Layout(models.Model):\n    _name = 'y'\nfrom .mixins import Layout\n",
                "Layout",
                imported(1, "mixins.Layout"),
            ),
            (
                "from .mixins import Layout\nfrom .grid import *\n",
                "Layout",
                BaseSource::Unread,
            ),
            (
                "from .mixins import Layout\nLayout = make(Layout)\n",
                "Layout",
                BaseSource::Unread,
            ),
            (
                "from .mixins import Layout\nif MADE:\n    from .grid import Layout\n",
                "Layout",
                BaseSource::Unread,
            ),
            ("from .mixins import Layout\n", "Layout()", BaseSource::Unread),
            ("from .mixins import kinds\n", "kinds[0]", BaseSource::Unread),
            ("", "Layout", BaseSource::Unread),
            (
                "class Kit(models.Model):\n    _name = 'y'\n",
                "Kit.Layout",
                BaseSource::Unread,
            ),
        ] {
            let facts = analyze(
                &format!("{above}class X(models.Model, {base}):\n    _name = 'x'\n"),
                None,
            );
            let class = facts.classes.last().unwrap();
            assert_eq!(class.plain_sources, [source], "{above}");
        }
        let facts = analyze(
            "class Layout(models.Model):\n    _name = 'y'\nclass X(models.Model, Layout):\n    _name = 'x'\n",
            None,
        );
        assert_eq!(
            facts.classes[1].plain_sources,
            [BaseSource::Local(facts.classes[0].pos)]
        );
    }

    #[test]
    fn reads_no_plain_base_of_a_class_below_the_module_body() {
        let facts = analyze(
            "from .mixins import Layout\nif MADE:\n    class X(models.Model, Layout):\n        _name = 'x'\n",
            None,
        );
        assert_eq!(facts.classes[0].plain_sources, [BaseSource::Unread]);
    }

    #[test]
    fn marks_a_class_the_module_body_binds_its_name_to_last_importable() {
        let class = "class Layout(models.Model):\n    _name = 'y'\n";
        for (below, importable) in [
            ("", true),
            ("class Other(models.Model):\n    _name = 'z'\n", true),
            ("Layout = make(Layout)\n", false),
            ("from .grid import Layout\n", false),
            ("from .grid import *\n", false),
            ("class Layout(models.Model):\n    _name = 'z'\n", false),
        ] {
            let facts = analyze(&format!("{class}{below}"), None);
            assert_eq!(facts.classes[0].importable, importable, "{below}");
        }
        let facts = analyze(
            &format!("if MADE:\n    {}", class.replace("\n    _", "\n        _")),
            None,
        );
        assert!(!facts.classes[0].importable);
    }

    #[test]
    fn marks_an_inherits_with_a_non_literal_entry_unknown() {
        for value in ["PARENTS", "{'res.partner': FIELD}", "{**PARENTS}"] {
            let facts = analyze(
                &format!("class X(models.Model):\n    _name = 'x'\n    _inherits = {value}\n"),
                None,
            );
            assert!(facts.classes[0].inherits_unknown, "{value}");
        }
    }

    #[test]
    fn keeps_the_last_inherits_beside_the_delegate_fields() {
        let read = |body: &str| {
            let facts = analyze(&format!("class X(models.Model):\n    _name = 'x'\n{body}"), None);
            let class = facts.classes.into_iter().next().unwrap();
            let delegations: Vec<_> = class.delegations.into_iter().map(|(parent, _)| parent).collect();
            (class.inherits, delegations, class.inherits_unknown)
        };
        let pair = |parent: &str, field: &str| (parent.to_owned(), field.to_owned());
        let twice = "    _inherits = {'a': 'a_id'}\n    _inherits = {'b': 'b_id'}\n";
        assert_eq!(read(twice), (vec![pair("b", "b_id")], vec!["b".to_owned()], false));
        let then_name = "    _inherits = {'a': 'a_id'}\n    _inherits = PARENTS\n";
        assert_eq!(read(then_name), (vec![], vec![], true));
        let then_dict = "    _inherits = PARENTS\n    _inherits = {'a': 'a_id'}\n";
        assert_eq!(read(then_dict), (vec![pair("a", "a_id")], vec!["a".to_owned()], false));
        let delegate = format!("    c_id = fields.Many2one('c', delegate=True)\n{twice}");
        assert_eq!(read(&delegate).0, [pair("b", "b_id"), pair("c", "c_id")]);
        let delegate_then_name = format!("    c_id = fields.Many2one('c', delegate=True)\n{then_name}");
        assert_eq!(read(&delegate_then_name), (vec![pair("c", "c_id")], vec![], true));
    }

    #[test]
    fn marks_a_many2one_that_may_delegate_to_an_unread_parent() {
        let read = |field: &str| {
            let facts = analyze(
                &format!("class X(models.Model):\n    _name = 'x'\n    y_id = {field}\n"),
                None,
            );
            (facts.classes[0].delegate_unknown, facts.classes[0].delegate_named)
        };
        for field in [
            "fields.Many2one(PARTNER, delegate=True)",
            "fields.Many2one(comodel_name=PARTNER, delegate=True)",
            "fields.Many2one('res.partner', delegate=DELEGATE)",
            "fields.Many2one('res.partner', delegate=1)",
        ] {
            assert_eq!(read(field), (true, true), "{field}");
        }
        for field in [
            "fields.Many2one('res.partner', **OPTIONS)",
            "fields.Many2one('res.partner', delegate=False, **OPTIONS)",
        ] {
            assert_eq!(read(field), (true, false), "{field}");
        }
        for field in [
            "fields.Many2one('res.partner', delegate=True)",
            "fields.Many2one('res.partner', delegate=False)",
            "fields.Many2one('res.partner', delegate=None)",
            "fields.Many2one('res.partner')",
            "fields.Char(delegate=True)",
            "fields.Many2many('res.partner', delegate=True)",
        ] {
            assert_eq!(read(field), (false, false), "{field}");
        }
    }

    #[test]
    fn marks_an_inherit_with_a_non_literal_entry_unknown() {
        let unknown = |value: &str| {
            let facts = analyze(
                &format!("class X(models.Model):\n    _name = 'x'\n    _inherit = {value}\n"),
                None,
            );
            facts.classes[0].inherit_unknown
        };
        for value in [
            "PARENTS",
            "['a', PARENT]",
            "('a', PARENT)",
            "['a'] + PARENTS",
            "[*PARENTS]",
        ] {
            assert!(unknown(value), "{value}");
        }
        for value in ["_name", "'a'", "['a', 'b']", "('a', 'b')", "[]"] {
            assert!(!unknown(value), "{value}");
        }
    }

    #[test]
    fn reads_the_keys_of_a_literal_columns_as_fields_of_unread_type() {
        let src = "class X(orm.Model):
    _name = 'x'
    _columns = {
        'a': fields.char('A'),
        u'b': fields.function(_b, type='many2one', relation='y'),
    }
";
        let facts = analyze(src, Series::parse("9.0"));
        let class = &facts.classes[0];
        let names: Vec<&str> = class.fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["a", "b"]);
        assert!(!class.inherit_unknown);
        for field in &class.fields {
            assert_eq!(field.ftype, UNREAD_TYPE);
            assert!(field.splat && field.comodel.is_none() && field.options.is_empty());
        }
        assert_eq!((class.fields[0].name_pos.line, class.fields[1].name_pos.line), (4, 5));
    }

    #[test]
    fn reads_columns_below_ten_and_in_an_unknown_series() {
        let keys = |series: Option<&str>| {
            let src = "class X(orm.Model):\n    _name = 'x'\n    _columns = {'a': fields.char('A')}\n";
            analyze(src, series.and_then(Series::parse)).classes[0].fields.len()
        };
        for (series, want) in [
            (Some("9.0"), 1),
            (Some("9.saas~10"), 1),
            (None, 1),
            (Some("10.0"), 0),
            (Some("18.0"), 0),
        ] {
            assert_eq!(keys(series), want, "{series:?}");
        }
    }

    #[test]
    fn marks_a_columns_that_hides_a_key_unknown_on_either_side_of_inherit() {
        let unknown = |columns: &str, series: &str| {
            [
                format!("    _columns = {columns}\n    _inherit = 'a'\n"),
                format!("    _inherit = 'a'\n    _columns = {columns}\n"),
            ]
            .map(|body| {
                analyze(&format!("class X(orm.Model):\n{body}"), Series::parse(series)).classes[0].inherit_unknown
            })
        };
        for columns in [
            "COLUMNS",
            "dict(COLUMNS)",
            "{**COLUMNS}",
            "{'a': 1, **COLUMNS}",
            "{KEY: 1}",
            "{'a' + 'b': 1}",
            "{f'{a}': 1}",
        ] {
            assert_eq!(unknown(columns, "9.0"), [true, true], "{columns}");
            assert_eq!(unknown(columns, "10.0"), [false, false], "{columns}");
        }
        for columns in ["{}", "{'a': MADE}", "{'a' 'b': MADE}"] {
            assert_eq!(unknown(columns, "9.0"), [false, false], "{columns}");
        }
    }

    #[test]
    fn keeps_the_keys_of_the_last_columns() {
        let read = |body: &str| {
            let class = analyze(
                &format!("class X(orm.Model):\n    _inherit = 'x'\n{body}"),
                Series::parse("9.0"),
            )
            .classes
            .remove(0);
            let names: Vec<_> = class.fields.into_iter().map(|f| f.name).collect();
            (names, class.inherit_unknown)
        };
        let twice =
            "    _columns = {'a': fields.char('A')}\n    b = fields.Char()\n    _columns = {'c': fields.char('C')}\n";
        assert_eq!(read(twice), (vec!["b".to_owned(), "c".to_owned()], false));
        let hidden_first = "    _columns = COLUMNS\n    _columns = {'a': fields.char('A')}\n";
        assert_eq!(read(hidden_first), (vec!["a".to_owned()], false));
        let hidden_last = "    _columns = {'a': fields.char('A')}\n    _columns = COLUMNS\n";
        assert_eq!(read(hidden_last), (vec![], true));
    }

    #[test]
    fn a_columns_that_hides_a_key_leaves_the_name_to_inherit() {
        let src = "class X(orm.Model):\n    _inherit = ['a', 'b']\n    _columns = COLUMNS\n";
        let facts = analyze(src, Series::parse("9.0"));
        assert_eq!(facts.classes[0].model, "X");
        assert!(facts.classes[0].inherit_unknown && !facts.dynamic_models);
    }

    /// The facts of a file that ends in a Python 2 `print`: unread, with OD000 when `body` is not
    /// Python 2 either.
    fn unparsed(body: &str) -> PyFacts {
        let facts = analyze(&format!("{ORM_IMPORTS}{body}\nprint 'x'\n"), Series::parse("10.0"));
        assert_eq!(facts.diags.len() + usize::from(facts.python2.is_some()), 1);
        facts
    }

    /// The models a file that stops at a Python 2 `print` names: (model, new_model) of each class.
    fn unread(body: &str) -> (Vec<(String, bool)>, bool, Vec<String>) {
        let facts = unparsed(body);
        assert!(
            facts
                .classes
                .iter()
                .all(|c| c.unread && c.inherit_unknown && c.inherit.is_empty())
        );
        let models = facts.classes.iter().map(|c| (c.model.clone(), c.new_model)).collect();
        (models, facts.dynamic_models, facts.built_model_starts)
    }

    #[test]
    fn a_file_that_does_not_parse_still_gives_the_table() {
        let table = |body: &str| unparsed(body).classes.remove(0).table;
        let literal = Some(OptionValue::Str("t".to_owned()));
        assert_eq!(
            table("class X(models.Model):\n    _name = 'a'\n    _table = 't'"),
            literal
        );
        assert_eq!(
            table("class X(models.Model):\n    _table = 't'\n    _name = 'a'"),
            literal
        );
        assert_eq!(table("class X(models.Model):\n    _name = _table = 't'"), literal);
        assert_eq!(
            table("class X(models.Model):\n    _inherit = 'a'\n    _table = 't'"),
            literal
        );
        let computed = Some(OptionValue::Other);
        assert_eq!(
            table("class X(models.Model):\n    _name = 'a'\n    _table = TABLE"),
            computed
        );
        assert_eq!(
            table("class X(models.Model):\n    _name = 'a'\n    _table = 1 +"),
            computed
        );
        assert_eq!(table("class X(models.Model):\n    _name = 'a'"), None);
    }

    #[test]
    fn a_file_that_does_not_parse_still_names_its_models() {
        let (a, b) = (("a".to_owned(), false), ("b".to_owned(), false));
        let new = ("a".to_owned(), true);
        let own = ("X".to_owned(), true);
        let cases = [
            ("class X(models.Model):\n    _name = 'a'", vec![new.clone()]),
            ("class X(models.Model):\n    _name = u\"a\"  # why", vec![new.clone()]),
            ("class X(osv.osv):\n\n    # why\n    _name = 'a'", vec![new.clone()]),
            ("class X(models.Model):\n    _inherit = 'a'", vec![a.clone()]),
            ("class X(models.Model):\n    _inherit = u'a'", vec![a.clone()]),
            ("class X(models.Model):\n    _inherit = ['a']", vec![a.clone()]),
            ("class X(models.Model):\n    _inherit = ['a', 'b']", vec![own.clone()]),
            ("class X(models.Model):\n    _inherit = ('a', 'b')", vec![own.clone()]),
            (
                "class X(models.Model):\n    _inherit = [\n        'a',  # why\n        'b',\n    ]",
                vec![own.clone()],
            ),
            (
                "class X(models.Model):\n    _name = _description = 'a'",
                vec![new.clone()],
            ),
            (
                "class X(models.Model):\n    _description = _name = 'a'",
                vec![new.clone()],
            ),
            ("class X(models.Model):\n    _name = 'a';", vec![new.clone()]),
            (
                "class X(models.Model):\n    _name = 'a'; _inherit = 'a'",
                vec![a.clone()],
            ),
            (
                "class X(models.Model):\n        x = 1\n\t_name = 'a'",
                vec![new.clone()],
            ),
            ("class X(object):\n    _name = 'a'", vec![new.clone()]),
            (
                "class X(models.Model):\n    _name = 'a'\n    _inherit = 'b'",
                vec![new.clone()],
            ),
            (
                "class X(models.Model):\n    _inherit = 'b'\n    _name = 'a'",
                vec![new.clone()],
            ),
            (
                "class X(models.Model):\n    _name = 'a'\n    _inherit = 'a'",
                vec![a.clone()],
            ),
            (
                "class X(models.Model):\n    _name = 'a'\n    _inherit = ['a', 'b']",
                vec![a.clone()],
            ),
            (
                "class X(models.Model):\n    _name = 'a'\n    _inherit = _name",
                vec![a.clone()],
            ),
            (
                "class X(models.Model):\n    _name = 'a'\n\n\nclass Y(models.Model):\n    _inherit = 'b'",
                vec![new.clone(), b.clone()],
            ),
            (
                "class X(models.Model):\n    class Meta:\n        _name = 'b'\n    _name = 'a'",
                vec![new.clone(), ("b".to_owned(), true)],
            ),
            ("class X(models.Model):\n    _name: str = 'a'", vec![new.clone()]),
            ("class X(models.Model):\n    x.y = _name = 'a'", vec![new.clone()]),
            ("class X(models.Model):\n    d['k'] = _name = 'a'", vec![new.clone()]),
            ("class X(models.Model):\n    _name = x.y = 'a'", vec![new.clone()]),
            ("class X(models.Model): _name = 'a'", vec![new.clone()]),
            (
                "class X(models.Model):\n    class Meta: pass\n    _name = 'a'",
                vec![new.clone()],
            ),
            (
                "class X(models.Model):\n    class Inner(object): pass; _name = 'a'",
                vec![own.clone(), new.clone()],
            ),
            ("class X(models.Model):\n    _name: str", vec![own.clone()]),
            ("class X(models.Model):\n    x.y: int = 1", vec![own.clone()]),
            ("class X(models.Model):\n    x.y: _name = 1", vec![own.clone()]),
        ];
        for (body, models) in cases {
            assert_eq!(unread(body), (models, false, vec![]), "{body}");
        }
        let settled = "class X(models.Model):\n    _name = MODEL\n    _name = 'a'";
        assert_eq!(unread(settled), (vec![new.clone()], false, vec![]));
        let built = "class X(models.Model):\n    _name = 'a'\n    _name = MODEL";
        assert_eq!(unread(built), (vec![], true, vec![String::new()]));
        let replaced = "class X(models.Model):\n    _inherit += ['b']\n    _inherit = ['c']";
        assert_eq!(unread(replaced), (vec![("c".to_owned(), false)], false, vec![]));
        for body in [
            "class X(models.Model):\n    x, _name = y = 'a', 'b'",
            "class X(models.Model): x = 1; _name, _d = 'a', 'b'",
        ] {
            assert_eq!(unread(body), (vec![], false, vec![]), "{body}");
        }
    }

    #[test]
    fn a_file_that_does_not_parse_reads_only_class_attributes() {
        for body in [
            "import os",
            "_name = 'a'",
            "class X(models.Model):\n    if True:\n        _name = 'a'",
        ] {
            assert_eq!(unread(body), (vec![], false, vec![]), "{body}");
        }
        for body in [
            "class X(models.Model):\n    name = fields.Char()",
            "class X(models.Model):\n    def f(self):\n        _name = 'a'",
            "class X(models.Model):\n    async def f(self):\n        _name = 'a'",
            "class X(models.Model):\n    pass\n\n\ndef f():\n    _inherit = 'a'",
            "class X(models.Model):\n    x = '_name = 1'",
            "class X(models.Model):\n    x = f(_name=1)",
            "class X(models.Model):\n    x = lambda _name=1: _name",
            "class X(models.Model):\n    d[_name] = 1",
            "class X(models.Model):\n    _name.x = 1",
            "class X(models.Model):\n    x._name = 1",
            "class X(models.Model):\n    def f(self): x = 1; _name = 'a'",
            "class X(models.Model):\n    _inherit = []",
        ] {
            assert_eq!(unread(body), (vec![("X".to_owned(), true)], false, vec![]), "{body}");
        }
        for body in NAMING_BODIES {
            let src = format!("class X(models.Model):\n{body}");
            assert_eq!(unread(&src), (vec![("X".to_owned(), true)], false, vec![]), "{body}");
        }
        for body in HIDING_BODIES
            .into_iter()
            .chain(HIDING_READ_BODIES)
            .chain(["    async for _name in NAMES:\n        pass"])
        {
            // `_name +=` builds a name from the literal it held.
            let added = body.contains("_name +=");
            let starts = if added { vec!["a".to_owned()] } else { vec![] };
            assert_eq!(
                unread(&format!("class X(models.Model):\n{body}")),
                (vec![], added, starts),
                "{body}"
            );
        }
    }

    #[test]
    fn a_file_that_does_not_parse_reads_the_base_kind() {
        let kind = |header: &str| unparsed(&format!("class X({header}):\n    _name = 'a'")).classes[0].kind;
        for (header, expected) in [
            ("models.Model", ModelKind::Model),
            ("osv.osv", ModelKind::Model),
            ("models.TransientModel", ModelKind::Transient),
            ("osv.osv_memory", ModelKind::Transient),
            ("models.AbstractModel", ModelKind::Abstract),
            ("osv_abstract", ModelKind::Abstract),
            ("Mixin, models.TransientModel", ModelKind::Transient),
            ("Mixin", ModelKind::Model),
            ("`models.TransientModel`", ModelKind::Model),
        ] {
            assert_eq!(kind(header), expected, "{header}");
        }
        let src = "class X(models.TransientModel):\n    _name = 'a'\n\n\nclass Y(X):\n    _name = 'b'";
        assert_eq!(unparsed(src).classes[1].kind, ModelKind::Transient);
    }

    #[test]
    fn a_file_that_does_not_parse_names_a_nameless_class_as_its_series_does() {
        let named = |body: &str, series: &str| {
            let facts = analyze(&format!("{ORM_IMPORTS}{body}\nprint 'x'\n"), Series::parse(series));
            let models: Vec<_> = facts.classes.iter().map(|c| c.model.clone()).collect();
            (models, facts.dynamic_models)
        };
        let lamp = |model: &str, dynamic: bool| (vec![model.to_owned()], dynamic);
        for body in [
            "class DeskLamp(models.Model):\n    wattage = fields.Integer()",
            "class DeskLamp(models.Model):\n    _inherit = []",
            "class DeskLamp(models.Model): pass",
        ] {
            assert_eq!(named(body, "10.0"), lamp("DeskLamp", false), "{body}");
            assert_eq!(named(body, "20.0"), lamp("desk.lamp", false), "{body}");
            assert_eq!(named(body, "unknown"), lamp("DeskLamp", true), "{body}");
        }
        let derived = "class X(models.Model):\n    _name = 'a'\n\n\nclass Y(X):\n    pass";
        assert_eq!(named(derived, "10.0"), lamp("a", false));
        assert_eq!(named(derived, "20.0"), (vec!["a".to_owned(), "y".to_owned()], false));
        for body in [
            "class X(Mixin):\n    pass",
            "class X(object):\n    pass",
            "class X(models.Model):\n    _register = False",
            "class X(models.Model):\n    _register = REG",
            "class X(models.Model):\n    if FLAG:\n        _name = 'a'",
            "class X(models.Model):\n    if FLAG: pass; _name = 'a'",
            "class X(models.Model):\n    (_name, _d) = 'a', 'b'",
            "class X(`models.Model`):\n    pass",
            "class X(models.Model):\n    _name, _d = 'a', 'b'",
        ] {
            assert_eq!(named(body, "10.0"), (vec![], false), "{body}");
        }
        for body in NAMING_BODIES {
            let src = format!("class X(models.Model):\n{body}");
            assert_eq!(named(&src, "10.0"), (vec!["X".to_owned()], false), "{body}");
        }
        for body in HIDING_BODIES
            .into_iter()
            .chain(HIDING_READ_BODIES)
            .chain(["    async for _name in NAMES:\n        pass"])
        {
            let src = format!("class X(models.Model):\n{body}");
            assert_eq!(named(&src, "10.0"), (vec![], body.contains("_name +=")), "{body}");
        }
    }

    #[test]
    fn a_file_that_does_not_parse_builds_what_it_hides() {
        let hidden = |models: Vec<(String, bool)>, start: &str| (models, true, vec![start.to_owned()]);
        let a = ("a".to_owned(), false);
        let cases = [
            ("class X(models.Model):\n    _name = MODEL", hidden(vec![], "")),
            (
                "class X(models.Model):\n    _name = 'a.%s' % KIND",
                hidden(vec![], "a."),
            ),
            ("class X(models.Model):\n    _name = print x", hidden(vec![], "")),
            ("class X(models.Model):\n    _inherit = PARENT", hidden(vec![], "")),
            ("class X(models.Model):\n    _inherit = _name", hidden(vec![], "")),
            (
                "class X(models.Model):\n    _inherit = PARENT\n    _inherit += ['b']",
                hidden(vec![], ""),
            ),
            (
                "class X(models.Model):\n    _inherit = ['a', PARENT]",
                hidden(vec![a.clone()], ""),
            ),
            ("class X(models.Model):\n    _inherit = ['a'", hidden(vec![], "")),
            ("class X(models.Model):\n    _name: str = MODEL", hidden(vec![], "")),
            ("class X(models.Model):\n    x.y = _name = MODEL", hidden(vec![], "")),
        ];
        for (body, expected) in cases {
            assert_eq!(unread(body), expected, "{body}");
        }
    }

    #[test]
    fn a_file_that_does_not_parse_lets_name_settle_what_inherit_hides() {
        let new = ("a".to_owned(), true);
        let hidden = "_inherit = ['mail.thread', MIXIN]";
        let cases = [
            (format!("_name = 'a'\n    {hidden}"), vec![new.clone()], false, vec![]),
            (format!("{hidden}\n    _name = 'a'"), vec![new.clone()], false, vec![]),
            (
                "_name = 'a'\n    _inherit = PARENT".to_owned(),
                vec![new],
                false,
                vec![],
            ),
            (
                "_name = 'a.%s' % KIND\n    _inherit = PARENT".to_owned(),
                vec![],
                true,
                vec!["a.".to_owned()],
            ),
            ("_name = False\n    _inherit = PARENT".to_owned(), vec![], true, vec![]),
        ];
        for (attrs, models, dynamic, starts) in cases {
            let body = format!("class X(models.Model):\n    {attrs}");
            assert_eq!(unread(&body), (models, dynamic, starts), "{body}");
        }
    }

    #[test]
    fn a_file_that_does_not_parse_guards_what_it_builds_as_a_parsed_class_does() {
        let a = ("a".to_owned(), false);
        let cases = [
            ("class X(models.Model):\n    _name = False", vec![]),
            ("class X(models.Model):\n    _name = False\n    _inherit = 'a'", vec![a]),
            ("class X(object):\n    _name = get()", vec![]),
            ("class X:\n    _name = get()", vec![]),
            (
                "class X(models.Model):\n    _name = get()\n    _register = False",
                vec![],
            ),
            ("class X(object):\n    _inherit = PARENT", vec![]),
        ];
        for (body, models) in cases {
            assert_eq!(unread(body), (models, true, vec![]), "{body}");
        }
    }

    #[test]
    fn a_file_that_does_not_parse_names_a_list_inherit_as_its_series_does() {
        let named = |series: &str| {
            let src = format!("{ORM_IMPORTS}class FooBar(models.Model):\n    _inherit = ['mail.thread']\nprint 'x'\n");
            let facts = analyze(&src, Series::parse(series));
            let class = &facts.classes[0];
            (class.model.clone(), class.new_model)
        };
        assert_eq!(named("10.0"), ("mail.thread".to_owned(), false));
        assert_eq!(named("20.0"), ("foo.bar".to_owned(), true));
        let src = format!(
            "{ORM_IMPORTS}class FooBar(models.Model):\n    _name = False\n    _inherit = ['mail.thread']\nprint 'x'\n"
        );
        let facts = analyze(&src, Series::parse("20.0"));
        assert_eq!(facts.classes[0].model, "foo.bar");
    }

    /// Each of these sits in its statement at an offset that, in the whole file, falls inside `©`.
    #[test]
    fn a_file_that_does_not_parse_reads_offsets_of_the_file() {
        let list = "# -*- coding: utf-8 -*-\n# © 2016 ...\nclass X(models.Model):\n    \
                    _inherit = ['mail.thread', 'ir.needaction_mixin']\nprint 'x'\n";
        let name = "# coding: ©\nclass X(models.Model):\n    _name = 'a'\n    _inherit = _name\nprint 'x'\n";
        let target = "# coding: ©\nclass X(models.Model):\n    _inherit = _register = 'a'\nprint 'x'\n";
        assert_eq!(list.as_bytes()[27] & 0xC0, 0x80);
        assert_eq!(name.as_bytes()[11] & 0xC0, 0x80);
        for (src, model) in [(list, "X"), (name, "a"), (target, "a")] {
            let facts = analyze(src, Series::parse("10.0"));
            assert_eq!(facts.classes[0].model, model, "{src}");
        }
    }

    #[test]
    fn only_a_python_3_file_that_decodes_and_parses_is_extracted() {
        let src = "_(\"Stall rented\")\n";
        let extracted = |facts: PyFacts| (facts.extracted, facts.messages.len());
        assert_eq!(extracted(analyze(src, Series::parse("12.0"))), (true, 1));
        assert_eq!(extracted(analyze(src, None)), (true, 1));
        assert_eq!(extracted(analyze(src, Series::parse("10.0"))), (false, 0));
        assert_eq!(extracted(analyze("_(\"Stall rented\"\n", None)), (false, 0));
        let pos = Pos { line: 1, col: 1 };
        let undecoded = undecoded(src, pos, None, &TaintTable::default());
        assert_eq!(extracted(undecoded), (false, 0));
    }

    #[test]
    fn a_file_that_does_not_parse_still_flags_a_class_on_cached_model() {
        let cached = |base: &str| unparsed(&format!("class X({base}):\n    _name = 'a'")).classes[0].cached;
        assert!(cached("models.CachedModel") && cached("CachedModel"));
        assert!(!cached("models.Model"));
    }

    #[test]
    fn a_file_that_parses_has_no_unread_class() {
        let facts = analyze("class X(models.Model):\n    _name = 'a'\n", Series::parse("10.0"));
        assert!(!facts.classes[0].unread);
        assert!(!facts.classes[0].inherit_unknown);
    }

    #[test]
    fn names_a_class_without_name_as_its_series_does() {
        let named = |body: &str, series: Option<&str>| {
            let src = format!("{ORM_IMPORTS}class ResPartnerX(models.Model):\n{body}\n");
            let facts = analyze(&src, series.and_then(Series::parse));
            let class = facts.classes.first();
            class.map(|c| (c.model.clone(), c.new_model, facts.dynamic_models))
        };
        let model = |name: &str, new: bool, dynamic: bool| Some((name.to_owned(), new, dynamic));
        let extended = model("a", false, false);
        let derived = model("res.partner.x", true, false);
        let verbatim = model("ResPartnerX", true, false);
        let named_x = model("x", true, false);
        // Both readings name it after the class, so an unknown series needs no runtime models.
        let own = model("res.partner.x", false, false);
        // Where no saas~18.1 renaming applies, Odoo keeps a falsy name that is no string: from
        // saas~14.4 to 18.0 a class it registers then fails at load, and it never builds one with
        // `_register = False`. The scan has such a class extend its first entry and leaves the
        // file's models dynamic.
        let falsy = model("a", false, true);
        let cases = [
            ("    _inherit = 'a'", [&extended, &extended, &extended, &extended]),
            (
                "    _inherit = ['a']",
                [&extended, &derived, &derived, &model("a", false, true)],
            ),
            (
                "    _inherit = ('a',)",
                [&extended, &derived, &derived, &model("a", false, true)],
            ),
            (
                "    _inherit = ['a', 'b']",
                [&verbatim, &derived, &derived, &model("ResPartnerX", true, true)],
            ),
            ("    _inherit = ('a', B)", [&extended, &extended, &extended, &extended]),
            (
                "    _inherit = ['a', *MIXINS]",
                [&extended, &extended, &extended, &extended],
            ),
            ("    _inherit = [PARENT]", [&None, &None, &None, &None]),
            (
                "    _inherit = []",
                [&verbatim, &derived, &derived, &model("ResPartnerX", true, true)],
            ),
            (
                "    _inherit = ()",
                [&verbatim, &derived, &derived, &model("ResPartnerX", true, true)],
            ),
            (
                "    pass",
                [&verbatim, &derived, &derived, &model("ResPartnerX", true, true)],
            ),
            (
                "    wattage = fields.Integer()",
                [&verbatim, &derived, &derived, &model("ResPartnerX", true, true)],
            ),
            ("    _register = False", [&None, &None, &None, &None]),
            ("    _register = REGISTER", [&None, &None, &None, &None]),
            ("    if X:\n        _name = 'x'", [&None, &None, &None, &None]),
            ("    _name, _description = 'x', 'X'", [&None, &None, &None, &None]),
            ("    [_register] = [False]", [&None, &None, &None, &None]),
            ("    _inherit = PARENTS", [&None, &None, &None, &None]),
            (
                "    _name = 'x'\n    _inherit = ['a', 'b']",
                [&named_x, &named_x, &named_x, &named_x],
            ),
            (
                "    _inherit = ['res.partner.x', 'b']",
                [
                    &verbatim,
                    &model("res.partner.x", false, false),
                    &model("res.partner.x", false, false),
                    &model("ResPartnerX", true, true),
                ],
            ),
            ("    _inherit = ['res.partner.x']", [&own; 4]),
            (
                "    _name = False\n    _inherit = ['a', 'b']",
                [&falsy, &derived, &derived, &falsy],
            ),
            (
                "    _name = False\n    _inherit = 'a'",
                [&falsy, &derived, &derived, &falsy],
            ),
            ("    _name = None", [&None, &derived, &derived, &None]),
            (
                "    _name = ''\n    _inherit = ['a']",
                [&model("", true, false), &derived, &derived, &model("", true, true)],
            ),
            (
                "    _name = False\n    _inherit = ['a', 'b']\n    _register = False",
                [&falsy; 4],
            ),
            (
                "    _name = 0\n    _inherit = ['a']",
                [&falsy, &derived, &derived, &falsy],
            ),
            ("    _name = []", [&None, &derived, &derived, &None]),
            (
                "    _name = b''\n    _inherit = 'a'",
                [&falsy, &derived, &derived, &falsy],
            ),
            (
                "    _inherit += ['b']\n    _inherit = ['c']",
                [&model("c", false, false), &derived, &derived, &model("c", false, true)],
            ),
            (SERIES_NAMED_BODIES[0], [&extended; 4]),
            (SERIES_NAMED_BODIES[1], [&None, &derived, &derived, &None]),
            (SERIES_NAMED_BODIES[2], [&falsy, &derived, &derived, &falsy]),
            (SERIES_NAMED_BODIES[3], [&falsy; 4]),
            (SERIES_NAMED_BODIES[4], [&falsy; 4]),
            (SERIES_NAMED_BODIES[5], [&falsy; 4]),
            (SERIES_NAMED_BODIES[6], [&falsy, &derived, &derived, &falsy]),
            (
                SERIES_NAMED_BODIES[7],
                [&verbatim, &derived, &derived, &model("ResPartnerX", true, true)],
            ),
            (SERIES_NAMED_BODIES[8], [&falsy, &derived, &derived, &falsy]),
        ];
        let unknown = model("ResPartnerX", true, true);
        let headers = NAMING_BODIES.map(|body| (body, [&verbatim, &derived, &derived, &unknown]));
        let hiding = HIDING_BODIES
            .into_iter()
            .chain(HIDING_READ_BODIES)
            .chain(HIDDEN_NAME_READS)
            .map(|body| (body, [&None; 4]));
        for (body, expected) in cases.into_iter().chain(headers).chain(hiding) {
            for (series, want) in [Some("18.0"), Some("saas~18.1"), Some("20.0"), None]
                .into_iter()
                .zip(expected)
            {
                assert_eq!(&named(body, series), want, "{body} at {series:?}");
            }
        }
        let added = analyze(
            &format!("{ORM_IMPORTS}class X(models.Model):\n    _name = 'a'\n    _name += '.b'\n"),
            Series::parse("18.0"),
        );
        assert!(added.dynamic_models);
        assert_eq!(added.built_model_starts, ["a"]);
        let plain = analyze("class X(Mixin):\n    _inherit = []\n", Series::parse("18.0"));
        assert!(plain.classes.is_empty());
    }

    #[test]
    fn both_readers_read_a_hidden_name_alike() {
        let read = |body: &str, tail: &str| {
            let facts = analyze(
                &format!("{ORM_IMPORTS}class X(models.Model):\n{body}\n{tail}"),
                Series::parse("10.0"),
            );
            let models: Vec<_> = facts.classes.iter().map(|c| (c.model.clone(), c.new_model)).collect();
            (models, facts.dynamic_models, facts.built_model_starts)
        };
        let more = [
            "    _name += '.b'",
            "    _name = 'a%s' % X\n    _name += '.b'",
            "    _name = 'a'\n    (_name) += '.b'",
            "    _inherit += ['b']\n    _inherit = ['c']",
            "    _name = 'x'\n    _inherit = ['a']\n    _inherit += ['b']",
            "    _name = MODEL\n    _inherit += ['b']",
            "    _inherit += PARENTS",
            "    _inherit = ['a']\n    _inherit += PARENTS",
            "    _inherit += 'b'",
            "    _inherit = 'a'\n    _inherit += 'b'",
            "    _inherit = ['a']\n    _inherit -= ['b']",
            "    _inherit = ['a']\n    _inherit *= 2",
            "    _inherit = ['a']\n    (_inherit) += ['b']",
        ];
        for body in HIDING_BODIES
            .into_iter()
            .chain(HIDING_READ_BODIES)
            .chain(NAMING_BODIES)
            .chain(more)
        {
            assert_eq!(read(body, ""), read(body, "print 'x'\n"), "{body}");
        }
        let readings = |body: &str, series: Option<&str>| {
            both_readers(&format!("{ORM_IMPORTS}class X(models.Model):\n{body}\n"), series).map(|facts| {
                let models: Vec<_> = facts.classes.iter().map(|c| (c.model.clone(), c.new_model)).collect();
                let built = (facts.built_model_starts, facts.built_model_names);
                (models, facts.dynamic_models, built)
            })
        };
        for body in HIDING_READ_BODIES
            .into_iter()
            .chain(HIDDEN_NAME_READS)
            .chain(SERIES_NAMED_BODIES)
        {
            for series in [Some("18.0"), Some("saas~18.1"), Some("20.0"), None] {
                let [parsed, unread] = readings(body, series);
                assert_eq!(parsed, unread, "{body} at {series:?}");
            }
        }
        // An unknown series records no reading of a one-entry `_inherit` beside a hidden `_name` or
        // `_inherit`, so the file's models stay static and OD206 still reports a reference to them.
        for body in [
            "    _inherit = ['a']\n    for _name in NAMES: pass",
            "    _inherit = ['a']\n    with f() as _inherit:\n        pass",
        ] {
            for reading in readings(body, None) {
                assert_eq!(reading, (vec![], false, (vec![], vec![])), "{body}");
            }
        }
        // Only the unread reader takes an `_inherit` it does not read for one that builds the name,
        // and a `+=` after it keeps that.
        for body in [
            "    _inherit = PARENT\n    _inherit += ['b']",
            "    _inherit = ['a', PARENT]\n    _inherit += ['b']",
        ] {
            assert_eq!(read(body, ""), (vec![], false, vec![]), "{body}");
            assert_eq!(read(body, "print 'x'\n"), (vec![], true, vec![String::new()]), "{body}");
        }
    }

    #[test]
    fn keeps_the_parents_a_list_held_before_it_is_augmented() {
        let parents = |inherit: &str| {
            let src = format!("{ORM_IMPORTS}class X(models.Model):\n    _name = 'x'\n{inherit}\n");
            let class = analyze(&src, Series::parse("18.0")).classes.remove(0);
            let names: Vec<_> = class.inherit.into_iter().map(|i| i.value).collect();
            (class.model, names, class.inherit_unknown)
        };
        let listed = "    _inherit = ['a', 'b']\n    _inherit += ['c', C]";
        assert_eq!(
            parents(listed),
            ("x".to_owned(), vec!["a".into(), "b".into(), "c".into()], true)
        );
        for grown in [
            "    _inherit = 'a'\n    _inherit += 'b'",
            "    _inherit = ['a']\n    _inherit *= 2",
        ] {
            assert_eq!(parents(grown), ("x".to_owned(), vec![], true), "{grown}");
        }
    }

    #[test]
    fn names_a_class_on_a_model_class_of_its_file_from_saas_14_4() {
        let src =
            &format!("{ORM_IMPORTS}class A(models.Model):\n    _name = 'a'\n\nclass B(A):\n    x = fields.Char()\n");
        let model_of = |src: &str, class: &str, series: Option<&str>| {
            let facts = analyze(src, series.and_then(Series::parse));
            facts
                .classes
                .iter()
                .find(|c| c.class_name == class)
                .map(|c| c.model.clone())
        };
        for (series, want) in [
            (Some("14.0"), None),
            (Some("saas~14.3"), None),
            (None, None),
            (Some("saas~14.4"), Some("B")),
            (Some("15.0"), Some("B")),
        ] {
            assert_eq!(model_of(src, "B", series).as_deref(), want, "{series:?}");
        }
        let direct = &format!("{ORM_IMPORTS}class C(models.Model):\n    x = fields.Char()\n");
        assert_eq!(model_of(direct, "C", Some("14.0")).as_deref(), Some("C"));
        // An unknown series may be one from saas~14.4, which names `B` verbatim, then dotted from
        // saas~18.1.
        let built = |series: Option<&str>| {
            let facts = analyze(src, series.and_then(Series::parse));
            (facts.dynamic_models, facts.built_model_names)
        };
        assert_eq!(built(None), (true, vec!["B".to_owned(), "b".to_owned()]));
        assert_eq!(built(Some("14.0")), (false, vec![]));
        // A class that its `_inherit` names, that Odoo may not register, or whose naming the scan
        // does not read takes no class-name reading.
        for body in [
            "_inherit = 'x'",
            "_inherit = PARENT",
            "_register = False",
            "if X:\n        _inherit = []",
        ] {
            let src = format!("{ORM_IMPORTS}class A(models.Model):\n    _name = 'a'\n\nclass B(A):\n    {body}\n");
            let facts = analyze(&src, None);
            assert_eq!(
                (facts.dynamic_models, facts.built_model_names),
                (false, vec![]),
                "{body}"
            );
        }
        let unread = |src: &str| {
            let facts = analyze(&format!("{src}print 'x'\n"), None);
            assert!(facts.classes.iter().all(|c| c.unread));
            (facts.dynamic_models, facts.built_model_names)
        };
        assert_eq!(unread(src), (true, vec!["B".to_owned(), "b".to_owned()]));
        // From saas~18.1 a falsy `_name` gives the dotted class name, which an unknown series may be.
        for name in ["''", "False"] {
            let falsy =
                format!("{ORM_IMPORTS}class A(models.Model):\n    _name = 'a'\n\nclass B(A):\n    _name = {name}\n");
            let built = |series: Option<&str>| {
                let facts = analyze(&falsy, series.and_then(Series::parse));
                (facts.dynamic_models, facts.built_model_names)
            };
            assert_eq!(built(None), (true, vec!["b".to_owned()]), "{name}");
            assert_eq!(built(Some("14.0")), (name == "False", vec![]), "{name}");
        }
    }

    #[test]
    fn reads_the_start_of_each_name_a_class_may_build() {
        let starts = |body: &str| analyze(&format!("class X(models.Model):\n{body}\n"), None).built_model_starts;
        for (name, start) in [
            ("'export.%s' % name", "export."),
            ("f'bad.generated.{kind}'", "bad.generated."),
            ("'a.' f'b.{kind}'", "a.b."),
            ("'a.' + b", "a."),
            ("'a.' + b + '.c'", "a."),
            ("'a.%s' % b + '.c'", "a."),
            ("'a.{}'.format(b)", "a."),
            ("'%s.line' % name", ""),
            ("f'{kind}.line'", ""),
            ("'{}.line'.format(b)", ""),
            ("PREFIX + '.line'", ""),
            ("MODEL", ""),
            ("self.env['a']._name", ""),
            ("'.'.join(parts)", ""),
        ] {
            assert_eq!(starts(&format!("    _name = {name}")), [start], "{name}");
        }
        for body in [
            "    _name = 'a'",
            "    _name = None",
            "    _name = False",
            "    _name = []",
            "    _name = ()",
            "    _name = {}",
            "    _name = b''",
            "    _name = f''",
            "    _name = 0",
            "    _name = MODEL\n    _register = False",
            "    _register = False\n    _name = MODEL",
            "    _register = None\n    _name = f'a.{kind}'",
        ] {
            assert_eq!(starts(body), [""; 0], "{body}");
        }
        assert_eq!(starts("    _name = MODEL\n    _register = REGISTER"), [""]);
        assert_eq!(starts("    _name = MODEL\n    _name = 'a'"), [""; 0]);
        let dynamic = |body: &str| analyze(&format!("class X(models.Model):\n{body}\n"), None).dynamic_models;
        assert!(!dynamic("    _name = MODEL\n    _name = 'a'"));
        assert!(dynamic("    _name = 'a'\n    _name = MODEL"));
        let bare = analyze("class Helper:\n    _name = None\n", None);
        assert!(bare.built_model_starts.is_empty());
        assert!(bare.dynamic_models);
    }

    #[test]
    fn a_class_that_cannot_reach_the_orm_builds_nothing() {
        let built = |src: &str| {
            let facts = analyze(src, None);
            (facts.dynamic_models, facts.built_model_starts, facts.built_model_names)
        };
        for src in [
            "class Helper:\n    _name = MODEL\n",
            "class Helper():\n    _name = MODEL\n",
            "class Helper(object):\n    _name = MODEL\n",
            "class Holder(models.Model):\n    _name = 'a'\n    class Helper:\n        _name = MODEL\n",
            "class ResPartnerX:\n    _inherit = ['a']\n",
            "class ResPartnerX(object):\n    _inherit = ['a']\n",
        ] {
            assert_eq!(built(src), (true, vec![], vec![]), "{src}");
        }
        for base in ["Mixin", "mixins.Layout", "object, Mixin"] {
            let src = format!("class Helper({base}):\n    _name = MODEL\n");
            assert_eq!(built(&src), (true, vec![String::new()], vec![]), "{base}");
        }
    }

    #[test]
    fn adds_the_reading_not_taken_of_a_class_of_unknown_series() {
        let read = |body: &str, series: Option<&str>| {
            let src = format!("{ORM_IMPORTS}class ResPartnerX(models.Model):\n{body}\n");
            let facts = analyze(&src, series.and_then(Series::parse));
            assert!(
                facts.built_model_starts.is_empty(),
                "a reading is a whole name, not a start"
            );
            (facts.dynamic_models, facts.built_model_names)
        };
        let parents = "    _inherit = ['a']";
        assert_eq!(read(parents, None), (true, vec!["res.partner.x".to_owned()]));
        for series in ["18.0", "20.0"] {
            assert_eq!(read(parents, Some(series)), (false, vec![]), "{series}");
        }
        assert_eq!(read("    _inherit = ['res.partner.x']", None), (false, vec![]));
        let falsy = "    _name = False\n    _inherit = 'a'";
        assert_eq!(read(falsy, None), (true, vec!["res.partner.x".to_owned()]));
        assert_eq!(
            read("    _inherit = ['a']\n    _register = False", None),
            (true, vec![])
        );
        // Each reading needs this parent from `depends`, so the module does not build it.
        assert_eq!(read("    _inherit = ['res.partner.x', 'a']", None), (true, vec![]));
        assert_eq!(read("    _inherit = ('a', 'res.partner.x')", None), (true, vec![]));
    }

    /// The facts of `src` in a module of `series`, read whole and, with a Python 2 `print` after
    /// it, unparsed.
    fn both_readers(src: &str, series: Option<&str>) -> [PyFacts; 2] {
        [src.to_owned(), format!("{src}print 'x'\n")].map(|src| analyze(&src, series.and_then(Series::parse)))
    }

    #[test]
    fn names_a_nameless_class_only_on_a_proven_odoo_base() {
        let models = |src: &str, series: &str| {
            both_readers(src, Some(series)).map(|f| f.classes.iter().map(|c| c.model.clone()).collect::<Vec<_>>())
        };
        let peewee_chain = "from peewee import Model\n\nclass Base(Model):\n    pass\n\nclass Item(Base):\n    pass\n";
        for src in [
            "from peewee import Model\n\nclass Item(Model):\n    price = 1\n",
            "import peewee\n\nclass Item(peewee.Model):\n    pass\n",
            "class Item(Model):\n    pass\n",
            peewee_chain,
            "def load():\n    from odoo.models import Model\n\nclass Item(Model):\n    pass\n",
        ] {
            assert_eq!(models(src, "18.0"), [Vec::<String>::new(), vec![]], "{src}");
        }
        for facts in both_readers(peewee_chain, None) {
            assert!(!facts.dynamic_models && facts.built_model_names.is_empty());
        }
        let item = || [vec!["Item".to_owned()], vec!["Item".to_owned()]];
        for src in [
            "import odoo\n\nclass Item(odoo.models.Model):\n    pass\n",
            "from odoo.models import Model\n\nclass Item(Model):\n    pass\n",
            "try:\n    from odoo import models\nexcept ImportError:\n    pass\n\nclass Item(models.Model):\n    pass\n",
        ] {
            assert_eq!(models(src, "18.0"), item(), "{src}");
        }
        let osv = "from openerp.osv import osv\n\nclass Item(osv.osv):\n    pass\n";
        assert_eq!(models(osv, "10.0"), item());
        let named = "from peewee import Model\n\nclass Item(Model):\n    _name = 'x'\n";
        assert_eq!(models(named, "18.0"), [vec!["x".to_owned()], vec!["x".to_owned()]]);
    }

    #[test]
    fn proves_a_base_only_from_an_import_bound_when_the_class_statement_runs() {
        let models = |src: &str| {
            both_readers(src, Some("18.0")).map(|f| f.classes.iter().map(|c| c.model.clone()).collect::<Vec<_>>())
        };
        let class = "class Item(Model):\n    pass\n";
        let import = "from odoo.models import Model";
        let below = [
            format!("{class}\n{import}\n"),
            format!("{class}\nfor _ in range(1):\n    {import}\n"),
            format!("class Outer:\n    class Item(Model):\n        pass\n\n{import}\n"),
        ];
        for src in below {
            assert_eq!(models(&src), [Vec::<String>::new(), vec![]], "{src}");
        }
        let item = [vec!["Item".to_owned()], vec!["Item".to_owned()]];
        for src in [
            format!("try: {import}\nexcept ImportError: Model = object\n\n{class}"),
            format!("if FLAG: {import}\n\n{class}"),
            format!("if FLAG: pass\nelse: {import}\n\n{class}"),
            format!("with ctx(): {import}\n\n{class}"),
            format!("for _ in range(1):\n    {import}\n\n{class}"),
            format!("for _ in range(1): {import}\n\n{class}"),
            format!("while FLAG:\n    {import}\n    break\n\n{class}"),
            format!("for _ in range(1):\n    pass\nelse:\n    {import}\n\n{class}"),
            format!("match FLAG:\n    case 1:\n        {import}\n\n{class}"),
            format!("match FLAG:\n    case 1: {import}\n\n{class}"),
            format!("def load():\n    class Item(Model):\n        pass\n\n{import}\n"),
            format!("class Outer:\n    def load(self):\n        class Item(Model):\n            pass\n\n{import}\n"),
        ] {
            assert_eq!(models(&src), item, "{src}");
        }
    }

    #[test]
    fn names_no_class_on_a_plain_naming_base_before_saas_14_4() {
        let foo = "class Foo(Base, models.Model):\n    x = fields.Char()\n";
        let read = |base: &str, series: Option<&str>| {
            let facts = both_readers(&format!("{ORM_IMPORTS}{base}\n{foo}"), series);
            facts.map(|f| {
                let model = f
                    .classes
                    .iter()
                    .find(|c| c.class_name == "Foo")
                    .map(|c| c.model.clone());
                (model, f.dynamic_models, f.built_model_names)
            })
        };
        let none = (None, false, vec![]);
        let named = (Some("Foo".to_owned()), false, vec![]);
        let readings = (None, true, vec!["Foo".to_owned(), "foo".to_owned()]);
        for base in [
            "class Base:\n    _inherit = ['res.partner']\n",
            "class Base(object):\n    _name = 'base.thing'\n",
            "class Root:\n    _inherit = ['res.partner']\n\nclass Base(Root):\n    pass\n",
        ] {
            for (series, want) in [
                (Some("14.0"), &none),
                (Some("saas~14.3"), &none),
                (Some("saas~14.4"), &named),
                (Some("18.0"), &named),
                (None, &readings),
            ] {
                assert_eq!(read(base, series), [want.clone(), want.clone()], "{base} at {series:?}");
            }
        }
        let helper = "class Base:\n    def helper(self):\n        pass\n";
        assert_eq!(read(helper, Some("14.0")), [named.clone(), named]);
    }

    #[test]
    fn derives_a_model_name_from_a_class_name() {
        for (class, model) in [
            ("ResPartner", "res.partner"),
            ("IrConfig_parameter", "ir.config_parameter"),
            ("EG", "e.g"),
            ("_Foo", "_foo"),
        ] {
            assert_eq!(dotted(class), model, "{class}");
        }
    }

    #[test]
    fn records_where_a_field_is_named() {
        let f = field("fields.Boolean()");
        assert_eq!((f.name_pos.line, f.name_pos.col), (3, 5));
        assert_eq!((f.pos.line, f.pos.col), (3, 9));
    }

    #[test]
    fn reads_the_table() {
        let facts = analyze("class X(models.Model):\n    _name = 'x'\n    _table = 'x_data'\n", None);
        assert_eq!(facts.classes[0].table, Some(OptionValue::Str("x_data".into())));
    }

    #[test]
    fn reports_a_compute_depending_on_id() {
        let facts = analyze(
            "class X(models.Model):\n    _name = 'x'\n\n    @api.depends('id', 'partner_id.id', 'identity')\n    \
             def _compute_y(self):\n        pass\n\n    @api.onchange('id')\n    def _onchange_id(self):\n        pass\n",
            None,
        );
        let codes: Vec<_> = facts.diags.iter().map(|d| (d.code, d.pos.col)).collect();
        assert_eq!(codes, [("OD114", 18), ("OD114", 24)]);
    }

    #[test]
    fn reports_dotted_onchange_and_constrains_names_and_keeps_them_out_of_paths() {
        let facts = analyze(
            "class X(models.Model):\n    _name = 'x'\n\n    @api.onchange('partner_id.name', 'partner_id')\n    \
             def _onchange_partner(self):\n        pass\n\n    @api.constrains('line_ids.qty')\n    \
             def _check_qty(self):\n        pass\n\n    @api.depends('partner_id.name')\n    \
             def _compute_label(self):\n        pass\n",
            None,
        );
        let codes: Vec<_> = facts.diags.iter().map(|d| (d.code, d.pos.line)).collect();
        assert_eq!(codes, [("OD115", 4), ("OD115", 8)]);
        let paths: Vec<_> = facts.classes[0].paths.iter().map(|p| p.value.as_str()).collect();
        assert_eq!(paths, ["partner_id"]);
    }

    #[test]
    fn keeps_depends_paths_by_method() {
        let facts = analyze(
            "class X(models.Model):\n    _name = 'x'\n\n    @api.depends('child_ids.total', 'qty')\n    \
             def _compute_total(self):\n        pass\n\n    @api.onchange('qty')\n    \
             def _onchange_qty(self):\n        pass\n",
            None,
        );
        let class = &facts.classes[0];
        let depends: Vec<_> = class
            .depends
            .iter()
            .map(|(method, paths)| {
                (
                    method.as_str(),
                    paths.iter().map(|p| p.value.as_str()).collect::<Vec<_>>(),
                )
            })
            .collect();
        assert_eq!(depends, [("_compute_total", vec!["child_ids.total", "qty"])]);
        assert_eq!(
            class.paths.iter().map(|p| p.value.as_str()).collect::<Vec<_>>(),
            ["qty"]
        );
    }

    #[test]
    fn reads_log_access_and_an_assigned_company_domain() {
        let facts = analyze(
            "class X(models.Model):\n    _name = 'x'\n    _log_access = False\n    \
             _check_company_domain = models.check_company_domain_parent_of\n\n\
             class Y(models.AbstractModel):\n    _name = 'y'\n    _table_query = fields.Char()\n",
            None,
        );
        let class = &facts.classes[0];
        assert_eq!(
            class.attr("_log_access").map(|a| &a.value),
            Some(&OptionValue::Bool(false))
        );
        assert_eq!(class.methods, ["_check_company_domain"]);
        let ledger = &facts.classes[1];
        let names: Vec<&str> = ledger.fields.iter().map(|f| f.name.as_str()).collect();
        assert!(names == ["_table_query"] && ledger.methods.is_empty());
    }

    #[test]
    fn reads_private_methods_and_the_names_a_class_binds_to_callables() {
        let facts = analyze(
            "class X(models.Model):\n    _name = 'x'\n    limit = 3\n    state = fields.Char()\n\n    \
             @api.private\n    def a(self):\n        pass\n\n    \
             @api.model\n    def b(self):\n        pass\n\n    \
             c = a\n    d = helpers.run\n    e = lambda self: None\n",
            None,
        );
        let class = &facts.classes[0];
        assert_eq!(class.private_methods, ["a"]);
        assert_eq!(class.methods, ["a", "b", "c", "d", "e"]);
    }

    #[test]
    fn reads_the_bindings_python_does_not_bind_to_records() {
        let class = class_defs(
            "    @classmethod\n    def a(cls):\n        pass\n\n    \
             @builtins.staticmethod\n    def b():\n        pass\n\n    \
             c = partial(a, 1)\n    d = functools.partialmethod(a, 1)\n    e = staticmethod(len)\n    \
             if flag:\n        f = functools.partial(a)\n        g = classmethod(b)\n\n    \
             @classmethod\n    def h(cls):\n        pass\n\n    \
             def h(self):\n        pass\n\n    \
             def i(self):\n        pass\n\n    \
             i = staticmethod(len)\n",
        );
        assert_eq!(class.unbound_methods, ["a", "b", "c", "e", "f", "g", "h", "i"]);
        for name in ["a", "b", "c", "e", "f", "g"] {
            assert_eq!(class.unbound(name), Some(true), "{name}");
        }
        for name in ["d", "h", "i"] {
            assert_eq!(class.unbound(name), Some(false), "{name}");
        }
        assert_eq!(class.unbound("z"), None);
    }

    fn class_defs(body: &str) -> ClassFact {
        let src = format!("from odoo import api, models\n\n\nclass X(models.Model):\n    _inherit = 'x'\n{body}");
        analyze(&src, None).classes.remove(0)
    }

    #[test]
    fn reads_each_parameter_kind_of_a_def() {
        let class = class_defs(
            "    def f(self, a, /, b, c=1 + 2, *rest, d, e=None, **more):\n        pass\n\n    \
             def g(self, *, k):\n        pass\n",
        );
        let f = class.signature("f").unwrap();
        assert_eq!(f.bound.as_deref(), Some("self"));
        let names: Vec<_> = f.positional.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["a", "b", "c"]);
        assert_eq!(f.positional_only, 1);
        assert_eq!(f.positional[2].default.as_deref(), Some("1 + 2"));
        assert_eq!(f.var_positional.as_deref(), Some("rest"));
        assert_eq!(f.keyword_only.len(), 2);
        assert_eq!(f.var_keyword.as_deref(), Some("more"));
        assert_eq!(f.spelled("f"), "f(self, a, /, b, c=1 + 2, *rest, d, e=None, **more)");
        assert_eq!(class.signature("g").unwrap().spelled("g"), "g(self, *, k)");
    }

    #[test]
    fn a_staticmethod_binds_nothing_and_a_classmethod_its_class() {
        let class = class_defs(
            "    @staticmethod\n    def f(a):\n        pass\n\n    \
             @classmethod\n    def g(cls, a):\n        pass\n\n    \
             def h(*args):\n        pass\n",
        );
        let f = class.signature("f").unwrap();
        assert_eq!((f.bound.as_deref(), f.positional.len()), (None, 1));
        assert_eq!(class.signature("g").unwrap().bound.as_deref(), Some("cls"));
        let h = class.signature("h").unwrap();
        assert_eq!((h.bound.as_deref(), h.var_positional.as_deref()), (None, Some("args")));
    }

    #[test]
    fn only_decorators_that_keep_the_arity_keep_the_signature() {
        let class = class_defs(
            "    @api.model\n    @api.returns('self')\n    def a(self):\n        pass\n\n    \
             @tools.ormcache('self.env.uid')\n    @ormcache_context('x')\n    def b(self):\n        pass\n\n    \
             @typing.override\n    def c(self):\n        pass\n\n    \
             @logged\n    def d(self):\n        pass\n\n    \
             @property\n    def e(self):\n        pass\n\n    \
             @functools.wraps(other)\n    def f(self):\n        pass\n",
        );
        assert_eq!(class.defs[0].decorators, ["api.model", "api.returns"]);
        assert_eq!(class.defs[1].decorators, ["tools.ormcache", "ormcache_context"]);
        let kept: Vec<_> = ["a", "b", "c", "d", "e", "f"]
            .into_iter()
            .filter(|name| class.signature(name).is_some())
            .collect();
        assert_eq!(kept, ["a", "b", "c"]);
    }

    #[test]
    fn a_name_bound_otherwise_than_by_a_def_of_the_body_has_no_signature() {
        let class = class_defs(
            "    def a(self):\n        pass\n\n    a = helpers.run\n\n    \
             def b(self):\n        pass\n\n    if X:\n        def b(self, c):\n            pass\n\n    \
             def c(self):\n        pass\n\n    def c(self, d):\n        pass\n",
        );
        assert!(class.signature("a").is_none());
        assert!(class.signature("b").is_none());
        assert_eq!(class.signature("c").unwrap().positional.len(), 1);
        assert!(class.signature("missing").is_none());
        assert_eq!(class.defs.len(), 4);
    }

    #[test]
    fn finds_the_columns_of_literal_queries_on_odoo_cursors_once_at_the_column_the_source_spells() {
        let src = "class X(models.Model):\n    _name = 'x'\n    _table_query = 'SELECT 1'\n\n    def f(self):\n        \
                   query = 'SELECT p.name FROM res_partner p'\n        self.env.cr.execute(query)\n        \
                   self.env.cr.execute(SQL(\"\"\"\n            SELECT q.ref\n            \
                   FROM res_partner q\"\"\"))\n        \
                   self.env.cr.execute('SELECT r.a\\n FROM t r')\n        \
                   self.env.cr.execute('SELECT s.b ' 'FROM t s')\n        \
                   self.env.cr.execute(f'SELECT u.c FROM t u WHERE {x}')\n        \
                   tail = SQL('SELECT v.d FROM t v')\n        self.env.execute_query(tail)\n        \
                   self._cr.execute(query)\n\n\
                   def g(cr, registry):\n    cr.execute('SELECT w.e FROM t w')\n    \
                   other = psycopg2.connect(dsn).cursor()\n    other.execute('SELECT y.f FROM t y')\n    \
                   with registry.cursor() as new_cr:\n        new_cr.execute('SELECT z.g FROM t z WHERE %s' % w)\n";
        let facts = analyze(src, None);
        let found: Vec<String> = facts
            .sql_columns
            .iter()
            .map(|c| format!("{}.{} {} {}:{}", c.table, c.column, c.text, c.pos.line, c.pos.col))
            .collect();
        assert_eq!(
            found,
            [
                "res_partner.name p.name 6:27",
                "res_partner.ref q.ref 9:22",
                "t.a r.a 11:29",
                "t.b s.b 12:29",
                "t.d v.d 14:30",
                "t.g z.g 23:34",
            ]
        );
        assert_eq!(facts.classes[0].methods, ["_table_query", "f"]);
    }

    #[test]
    fn reads_odoo_sql_where_it_is_built_and_psycopg2_sql_where_an_odoo_cursor_runs_it() {
        let odoo = "from odoo import tools\nfrom odoo.tools import sql\nimport odoo\n\n\
                    def f():\n    \
                    tools.SQL('SELECT a.x FROM t a')\n    \
                    sql.SQL('SELECT b.x FROM t b')\n    \
                    odoo.tools.SQL('SELECT c.x FROM t c')\n";
        assert_eq!(read_columns(odoo), ["t.x", "t.x", "t.x"]);
        let psycopg2 = "from psycopg2 import sql\n\n\
                        def f(env, remote):\n    \
                        sql.SQL('SELECT d.x FROM t d')\n    \
                        remote.execute(sql.SQL('SELECT e.x FROM t e'))\n    \
                        env.cr.execute(sql.SQL('SELECT f.y FROM t f'))\n";
        assert_eq!(read_columns(psycopg2), ["t.y"]);
    }

    #[test]
    fn marks_the_queries_of_init_and_auto_init_as_ahead_of_the_data() {
        let src = "class X(models.Model):\n    _name = 'x'\n\n    \
                   def init(self):\n        self.env.cr.execute('SELECT a.x FROM t a')\n\n    \
                   def _auto_init(self):\n        self.env.cr.execute('SELECT b.y FROM t b')\n\n    \
                   def f(self):\n        self.env.cr.execute('SELECT c.z FROM t c')\n";
        let facts = analyze(src, None);
        let found: Vec<_> = facts
            .sql_columns
            .iter()
            .map(|c| (c.column.as_str(), c.before_data))
            .collect();
        assert_eq!(found, [("x", true), ("y", true), ("z", false)]);
    }

    #[test]
    fn leaves_the_init_of_a_plain_class_or_a_nested_function_with_the_data() {
        let src = "from odoo import http, models\n\n\
                   class H(http.Controller):\n    \
                   def init(self):\n        self.env.cr.execute('SELECT a.v FROM t a')\n\n\
                   class P:\n    \
                   def init(self):\n        self.env.cr.execute('SELECT b.w FROM t b')\n\n\
                   class X(models.Model):\n    _name = 'x'\n\n    \
                   def f(self):\n        \
                   def init(self):\n            self.env.cr.execute('SELECT c.x FROM t c')\n\n    \
                   def init(self):\n        \
                   def g():\n            self.env.cr.execute('SELECT d.y FROM t d')\n\n\
                   class A(models.AbstractModel):\n    _name = 'a'\n\n    \
                   def init(self):\n        self.env.cr.execute('SELECT e.z FROM t e')\n";
        let facts = analyze(src, None);
        let found: Vec<_> = facts
            .sql_columns
            .iter()
            .map(|c| (c.column.as_str(), c.before_data))
            .collect();
        assert_eq!(
            found,
            [("v", false), ("w", false), ("x", false), ("y", true), ("z", true)]
        );
    }

    #[test]
    fn marks_the_init_of_a_model_class_whose_model_is_no_literal_as_ahead_of_the_data() {
        let src = "from odoo import models\n\n\
                   class X(models.Model):\n    _name = MODEL_NAME\n\n    \
                   def init(self):\n        self.env.cr.execute('SELECT a.v FROM t a')\n\n\
                   class Y(X):\n    _inherit = INHERITED\n\n    \
                   def _auto_init(self):\n        self.env.cr.execute('SELECT b.w FROM t b')\n";
        let facts = analyze(src, None);
        let found: Vec<_> = facts
            .sql_columns
            .iter()
            .map(|c| (c.column.as_str(), c.before_data))
            .collect();
        assert_eq!(found, [("v", true), ("w", true)]);
    }

    /// Whether each query of `src` runs ahead of the data, by its column, in a module of `series`.
    fn before_data(src: &str, series: Option<&str>) -> Vec<(String, bool)> {
        let facts = analyze(src, series.and_then(Series::parse));
        facts
            .sql_columns
            .into_iter()
            .map(|c| (c.column, c.before_data))
            .collect()
    }

    const SETUP_SRC: &str = "\
from odoo import fields, models

class X(models.Model):
    _inherit = 'x'
    seeded = fields.Char(init_storage='_init_seeded')

    def init(self):
        self._helper()

    def _helper(self):
        self.env.cr.execute('SELECT a.helper FROM t a')
        self._inner()

    def _inner(self):
        self.env.cr.execute('SELECT a.inner FROM t a')

    def _init_column(self, name):
        self.env.cr.execute('SELECT a.column FROM t a')

    def _init_seeded(self, records):
        self.env.cr.execute('SELECT a.storage FROM t a')

    def _uncalled(self):
        self.env.cr.execute('SELECT a.uncalled FROM t a')

class P:
    def init(self):
        self._plain()

    def _plain(self):
        self.env.cr.execute('SELECT a.plain FROM t a')
";

    #[test]
    fn marks_the_methods_odoo_runs_as_it_sets_up_a_table_as_ahead_of_the_data() {
        let expect = |column: bool, storage: bool| {
            [
                ("helper", true),
                ("inner", true),
                ("column", column),
                ("storage", storage),
                ("uncalled", false),
                ("plain", false),
            ]
            .map(|(c, b)| (c.to_owned(), b))
        };
        assert_eq!(before_data(SETUP_SRC, Some("20.0")), expect(false, true));
        assert_eq!(before_data(SETUP_SRC, Some("saas~19.4")), expect(true, false));
        assert_eq!(before_data(SETUP_SRC, Some("18.0")), expect(true, false));
        assert_eq!(before_data(SETUP_SRC, Some("9.0")), expect(false, false));
    }

    #[test]
    fn reads_neither_init_column_nor_init_storage_as_ahead_of_the_data_without_a_series() {
        let found = before_data(SETUP_SRC, None);
        let ahead: Vec<&str> = found.iter().filter(|(_, b)| *b).map(|(c, _)| c.as_str()).collect();
        assert_eq!(ahead, ["helper", "inner"]);
    }

    #[test]
    fn follows_the_helpers_of_auto_init_through_a_call_cycle() {
        let src = "\
from odoo import models

class X(models.Model):
    _inherit = 'x'

    def _auto_init(self):
        self._a()

    def _a(self):
        self.env.cr.execute('SELECT a.first FROM t a')
        self._b()

    def _b(self):
        self.env.cr.execute('SELECT a.second FROM t a')
        self._a()
";
        let ahead = [("first".to_owned(), true), ("second".to_owned(), true)];
        assert_eq!(before_data(src, Some("18.0")), ahead);
    }

    #[test]
    fn names_the_module_level_function_holding_a_query() {
        let src = "\
from odoo import models

def _pre_init(env):
    env.cr.execute('SELECT a.top FROM t a')

    def nested():
        env.cr.execute('SELECT a.nested FROM t a')

class X(models.Model):
    _inherit = 'x'

    def _pre_init(self):
        self.env.cr.execute('SELECT a.method FROM t a')

env.cr.execute('SELECT a.module FROM t a')
";
        let facts = analyze(src, None);
        let found: Vec<_> = facts
            .sql_columns
            .iter()
            .map(|c| (c.column.as_str(), c.function.as_deref()))
            .collect();
        assert_eq!(
            found,
            [
                ("top", Some("_pre_init")),
                ("nested", Some("_pre_init")),
                ("method", None),
                ("module", None)
            ]
        );
    }

    /// The table and column of each query column a source reads, in order.
    fn read_columns(src: &str) -> Vec<String> {
        analyze(src, None)
            .sql_columns
            .iter()
            .map(|c| format!("{}.{}", c.table, c.column))
            .collect()
    }

    #[test]
    fn reads_queries_on_the_cursors_of_records_environments_requests_and_registries() {
        let src = "class X(models.Model):\n    _name = 'x'\n\n    \
                   def f(self, records, partner, other_env, db):\n        \
                   records.env.cr.execute('SELECT a.records_env FROM t a')\n        \
                   request.env.cr.execute('SELECT a.request_env FROM t a')\n        \
                   http.request.cr.execute('SELECT a.http_request FROM t a')\n        \
                   partner._cr.execute('SELECT a.partner_cr FROM t a')\n        \
                   self.env(su=True).cr.execute('SELECT a.env_call FROM t a')\n        \
                   new_env = api.Environment(cr, SUPERUSER_ID, {})\n        \
                   new_env.cr.execute('SELECT a.new_env FROM t a')\n        \
                   env2 = self.env\n        env2.cr.execute('SELECT a.env2 FROM t a')\n        \
                   with Registry(db).cursor() as reg_cr:\n            \
                   reg_cr.execute('SELECT a.registry FROM t a')\n        \
                   other_env.cr.execute('SELECT a.param_env FROM t a')\n        \
                   self.cr.execute('SELECT a.plain_self_cr FROM t a')\n        \
                   odoo.sql_db.db_connect(db).cursor().execute('SELECT a.db_connect FROM t a')\n\n    \
                   @classmethod\n    def g(cls):\n        cls._cr.execute('SELECT a.cls_cr FROM t a')\n        \
                   with contextlib.closing(cls.pool.cursor()) as cr:\n            \
                   cr.execute('SELECT a.closing FROM t a')\n";
        assert_eq!(
            read_columns(src),
            [
                "t.records_env",
                "t.request_env",
                "t.http_request",
                "t.partner_cr",
                "t.env_call",
                "t.new_env",
                "t.env2",
                "t.registry",
                "t.cls_cr",
                "t.closing",
            ]
        );
    }

    #[test]
    fn reads_self_cr_only_in_test_cases_and_classes_that_bind_it_to_odoo_s_cursor() {
        let src = "class TestX(common.TransactionCase):\n    def test_x(self):\n        \
                   self.cr.execute('SELECT a.test_case FROM t a')\n\n\
                   class Job:\n    def __init__(self, env):\n        self.cr = env.cr\n\n    \
                   def run(self):\n        self.cr.execute('SELECT a.bound FROM t a')\n\n\
                   class Legacy:\n    def __init__(self, dsn):\n        self.cr = psycopg2.connect(dsn).cursor()\n\n    \
                   def run(self):\n        self.cr.execute('SELECT a.connector FROM t a')\n\n\
                   class Plain(unittest.TestCase):\n    def test_y(self):\n        \
                   self.cr.execute('SELECT a.unit_test FROM t a')\n";
        assert_eq!(read_columns(src), ["t.test_case", "t.bound"]);
    }

    #[test]
    fn finds_the_columns_a_module_adds_with_literals_on_any_cursor() {
        let src = "def pre_init_hook(cr):\n    \
                   cr.execute('ALTER TABLE res_users ADD COLUMN IF NOT EXISTS totp_secret varchar')\n    \
                   query = 'ALTER TABLE x_box ADD COLUMN code varchar'\n    cr.execute(query)\n    \
                   env.cr.execute(SQL('ALTER TABLE x_box ADD COLUMN ref varchar, ADD COLUMN code varchar'))\n    \
                   create_column(cr, 'x_box', 'label', 'varchar')\n    \
                   tools.create_column(cr, table, 'skipped', 'varchar')\n    \
                   cr.execute('CREATE INDEX x_idx ON x_box (code)')\n";
        let pair = |t: &str, c: &str| (t.to_owned(), c.to_owned());
        assert_eq!(
            analyze(src, None).added_columns,
            [
                pair("res_users", "totp_secret"),
                pair("x_box", "code"),
                pair("x_box", "ref"),
                pair("x_box", "label")
            ]
        );
    }

    #[test]
    fn reads_the_views_init_creates_once_each() {
        let src = "class X(models.Model):\n    _name = 'x'\n    _auto = False\n\n    def init(self):\n        \
                   tools.drop_view_if_exists(self.env.cr, self._table)\n        \
                   query = 'CREATE VIEW x AS (SELECT 1 AS id, 2 AS total)'\n        self.env.cr.execute(query)\n        \
                   self.env.cr.execute(SQL('CREATE OR REPLACE VIEW %s AS SELECT * FROM y', SQL.identifier(self._table)))\n        \
                   self.env.cr.execute('SELECT 1')\n\n    \
                   def refresh(self):\n        self.env.cr.execute('CREATE VIEW z AS SELECT 1 AS id')\n";
        let facts = analyze(src, None);
        let views: Vec<String> = facts.classes[0]
            .views
            .iter()
            .map(|v| format!("{:?} {:?} {}", v.table, v.names, v.pos.line))
            .collect();
        assert_eq!(views, ["Some(\"x\") Some([\"id\", \"total\"]) 7", "None None 9"]);
        assert_eq!(facts.created_views, ["x", "z"]);
    }

    #[test]
    fn reads_the_columns_of_definitions_by_source() {
        let src = "class X(models.Model):\n    _name = 'x'\n    \
                   _sql_constraints = [\n        ('a_uniq', 'unique(a)', 'A is unique'),\n        \
                   ('b_check', 'CHECK (b > %s)' % LIMIT, 'B is large'),\n        ('c_check', \"CHECK(c\\n > 0)\", ''),\n    ]\n    \
                   _d_uniq = models.UniqueIndex('(d) WHERE e IS NOT NULL')\n    \
                   _f_check = models.Constraint('CHECK (f > 0)', 'F is positive')\n    \
                   _g_index = models.Index(lambda registry: '(g)')\n    _h_index = Index('(h)')\n    \
                   _t_check = models.Constraint('CHECK (TRUE)')\n";
        let found = |facts: &PyFacts| -> Vec<String> {
            facts.classes[0]
                .definitions
                .iter()
                .map(|d| {
                    let key = d.key.as_deref().unwrap_or("?");
                    let column = d.column.as_ref().map_or_else(
                        || "-".to_owned(),
                        |c| format!("{}:{}:{}", c.value, c.pos.line, c.pos.col),
                    );
                    format!("{:?} {key} {} {column}", d.source, d.at.line)
                })
                .collect()
        };
        let facts = analyze(src, None);
        assert_eq!(
            found(&facts),
            [
                "SqlConstraints a_uniq 4 a:4:28",
                "SqlConstraints b_check 5 -",
                "SqlConstraints c_check 6 c:6:21",
                "TableObject _d_uniq 8 d:8:36",
                "TableObject _d_uniq 8 e:8:45",
                "TableObject _f_check 9 f:9:42",
                "TableObject _g_index 10 -",
                "TableObject _h_index 11 h:11:24",
                "TableObject _t_check 12 -",
            ]
        );
        assert!(facts.classes[0].fields.is_empty());
        let unread = "class X(models.Model):\n    _name = 'x'\n    _sql_constraints = [\n        \
                      (KEY, 'check(x > %s)' % N, ''),\n        ('k', 'check(x > %s)', ''),\n    ]\n";
        assert_eq!(found(&analyze(unread, None)), ["SqlConstraints k 5 -"]);
    }

    #[test]
    fn keeps_the_definitions_of_the_last_sql_constraints() {
        let found = |body: &str| -> Vec<String> {
            let src = format!("class X(models.Model):\n    _name = 'x'\n{body}");
            let definitions = analyze(&src, None).classes.remove(0).definitions;
            let key = |d: &Definition| format!("{:?} {}", d.source, d.key.as_deref().unwrap_or("?"));
            definitions.iter().map(key).collect()
        };
        let twice = "    _sql_constraints = [('a_uniq', 'unique(a)', '')]\n    \
                     _sql_constraints = [('b_uniq', 'unique(b)', '')]\n";
        assert_eq!(found(twice), ["SqlConstraints b_uniq"]);
        let then_name = "    _sql_constraints = [('a_uniq', 'unique(a)', '')]\n    \
                         _c_index = models.Index('(c)')\n    _sql_constraints = CONSTRAINTS\n";
        assert_eq!(found(then_name), ["SqlConstraints a_uniq", "TableObject _c_index"]);
        let first = "    _sql_constraints = [('a_uniq', 'unique(a)', '')]\n";
        let added = format!("{first}    _sql_constraints = _sql_constraints + [('b_uniq', 'unique(b)', '')]\n");
        assert_eq!(found(&added), ["SqlConstraints a_uniq"]);
        let starred = format!("{first}    _sql_constraints = [*_sql_constraints, ('b_uniq', 'unique(b)', '')]\n");
        assert_eq!(found(&starred), ["SqlConstraints a_uniq", "SqlConstraints b_uniq"]);
    }

    #[test]
    fn reads_a_view_self_table_names_in_any_method_as_the_class_own() {
        let model =
            |call: &str| format!("class X(models.Model):\n    _name = 'x'\n\n    def refresh(self):\n        {call}\n");
        for call in [
            "self.env.cr.execute(SQL('CREATE VIEW %s AS SELECT 1', SQL.identifier(self._table)))",
            "self.env.cr.execute(f'CREATE OR REPLACE VIEW {self._table} AS SELECT 1')",
            "self.env.cr.execute(f'CREATE OR REPLACE VIEW public.{self._table}')",
            "self.env.cr.execute('CREATE VIEW %s AS SELECT 1' % (self._table,))",
            "self.env.cr.execute('CREATE VIEW %s AS SELECT 1', (AsIs(self._table),))",
            "self.env.cr.execute('CREATE VIEW ' + self._table + ' AS SELECT 1')",
        ] {
            let facts = analyze(&model(call), None);
            assert!(facts.classes[0].own_view && !facts.creates_any_view, "{call}");
        }
        for src in [
            "def hook(self):\n    self.env.cr.execute(SQL('CREATE VIEW %s AS SELECT 1', SQL.identifier(self._table)))\n"
                .to_owned(),
            model("self.env.cr.execute(SQL('CREATE VIEW %s AS SELECT 1', SQL.identifier(self._table, 'v')))"),
            model("self.env.cr.execute('CREATE VIEW %(t)s AS SELECT 1' % {'t': self._table})"),
            model("self.env.cr.execute(f'CREATE VIEW x_{self._table} AS SELECT 1')"),
            model("self.env.cr.execute(f'CREATE VIEW {self._table}_report AS SELECT 1')"),
            model("self.env.cr.execute('CREATE VIEW %s_report AS SELECT 1' % self._table)"),
            model("self.env.cr.execute('CREATE VIEW ' + self._table + '_report AS SELECT 1')"),
            "class X:\n    def refresh(self):\n        \
             self.env.cr.execute(SQL('CREATE VIEW %s', SQL.identifier(self._table)))\n"
                .to_owned(),
        ] {
            let facts = analyze(&src, None);
            assert!(facts.creates_any_view && facts.classes.iter().all(|c| !c.own_view), "{src}");
        }
        let builder = "class X:\n    def init(self):\n        \
                       self.env.cr.execute(SQL('CREATE VIEW %s', SQL.identifier(self._x_name())))\n";
        assert!(!analyze(builder, None).creates_any_view);
    }

    #[test]
    fn reads_the_views_a_query_head_names_and_whether_one_may_be_any() {
        let src = "def hook(env):\n    \
                   env.cr.execute(f\"CREATE OR REPLACE VIEW a AS ({query})\")\n    \
                   env.cr.execute(\"CREATE VIEW public.b AS \" + query)\n    \
                   env.cr.execute(SQL(\"CREATE VIEW c AS \" + query))\n    \
                   env.cr.execute(\"CREATE VIEW d AS {}\".format(query))\n    \
                   env.cr.execute(\"CREATE OR REPLACE VIEW e\" + \" AS (SELECT 1)\")\n\n\
                   class X(models.Model):\n    _name = 'x'\n\n    def init(self):\n        \
                   self.env.cr.execute(SQL('CREATE VIEW %s AS SELECT 1', SQL.identifier(self._table)))\n";
        let facts = analyze(src, None);
        assert_eq!(facts.created_views, ["a", "b", "c", "d", "e"]);
        assert!(!facts.creates_any_view);
        assert!(
            analyze(
                "def hook(env, name):\n    env.cr.execute(f'CREATE VIEW {name} AS SELECT 1')\n",
                None
            )
            .creates_any_view
        );
    }

    fn codes(src: &str, series: Option<Series>) -> Vec<&'static str> {
        analyze(src, series).diags.iter().map(|d| d.code).collect()
    }

    /// The lines of the OD132 findings of `body`, in a file importing `_` and `_lt` from `odoo`.
    fn at_import(body: &str) -> Vec<u32> {
        let src = format!("from odoo import _, _lt, fields, models\n{body}");
        let facts = analyze(&src, None);
        facts
            .diags
            .iter()
            .filter(|d| d.code == "OD132")
            .map(|d| d.pos.line)
            .collect()
    }

    #[test]
    fn translating_at_import_is_reported() {
        assert_eq!(at_import("ERROR = _('Invalid')\n"), [2]);
        assert_eq!(at_import("if X:\n    ERROR = _('Invalid')\n"), [3]);
        let class = "class A(models.Model):\n    _name = 'a'\n    note = fields.Char(string=_('Note'))\n    \
                     kinds = fields.Selection([(k, _(k)) for k in ('a', 'b')])\n";
        assert_eq!(at_import(class), [4, 5]);
    }

    #[test]
    fn translating_once_called_is_not_reported() {
        for body in [
            "LABEL = _lt('Label')\n",
            "class A(models.Model):\n    _name = 'a'\n    note = fields.Char(default=lambda self: _('Note'))\n",
            "def f():\n    return _('Note')\n",
            "async def f():\n    return _('Note')\n",
            "def f():\n    class B:\n        label = _('Note')\n",
            "ERROR = self.env._('Invalid')\n",
        ] {
            assert_eq!(at_import(body), [] as [u32; 0], "{body}");
        }
        for src in [
            "from gettext import gettext as _\nERROR = _('Invalid')\n",
            "from odoo.tools.translate import _lt as _\nERROR = _('Invalid')\n",
            "from odoo import _\nfrom odoo.tools.translate import _lt as _\nERROR = _('Invalid')\n",
        ] {
            assert_eq!(codes(src, None), [] as [&str; 0], "{src}");
        }
        assert_eq!(
            codes("from odoo.tools.translate import _\nERROR = _('Invalid')\n", None),
            ["OD132"]
        );
    }

    /// The OD133 messages of a call to `call`, in a method.
    fn mismatch(call: &str) -> Vec<String> {
        let src = format!("def f(self, a, b, kw, args):\n    return {call}\n");
        let facts = analyze(&src, None);
        facts
            .diags
            .into_iter()
            .filter(|d| d.code == "OD133")
            .map(|d| d.message)
            .collect()
    }

    #[test]
    fn arguments_the_message_does_not_take_are_reported() {
        for (call, message) in [
            (
                "_('%s ordered %s', a)",
                "the message takes 2 arguments, but the call gives 1",
            ),
            ("_('%s', a, b)", "the message takes 1 argument, but the call gives 2"),
            ("_('Done', a)", "the message takes 0 arguments, but the call gives 1"),
            ("_('%*d', a)", "the message takes 2 arguments, but the call gives 1"),
            (
                "_('%s and %(b)s', a, b=b)",
                "the call gives both positional and keyword arguments, which translating refuses",
            ),
            (
                "_('Discount must stay below 100 (got %)', a)",
                "Python cannot read the placeholder '%)', so formatting the message raises",
            ),
            (
                "self.env._('Order (%(name)) is locked', name=a)",
                "Python cannot read the placeholder '%(name))', so formatting the message raises",
            ),
            (
                "_('Too large: %(size)s', a)",
                "the placeholder '%(size)' takes a keyword argument, but the call gives positional ones",
            ),
            (
                "_('%s ordered', name=a)",
                "the message takes positional arguments, but the call gives keyword ones",
            ),
            (
                "_('%(a)s and %(b)s', a=a)",
                "no keyword argument gives the placeholder '%(b)'",
            ),
            (
                "_lt('%s and %s', a, _module='sale')",
                "the message takes 2 arguments, but the call gives 1",
            ),
        ] {
            assert_eq!(mismatch(call), [message], "{call}");
        }
    }

    #[test]
    fn arguments_the_message_takes_are_not_reported() {
        for call in [
            "_('%s ordered %s', a, b)",
            "_('100% sure')",
            "_('%(a)s', a=a, b=b)",
            "_('%(a)s and %(a)r', a=a)",
            "_('%s at 100%%', a)",
            "_('%s ordered %s', *args)",
            "_('%(a)s', **kw)",
            "_lt('Label', _module='sale', _default_lang='en_US')",
            "_lt('%(a)s', a=a, _module='sale')",
            "_(a, b)",
            "_('Value %s' % a)",
        ] {
            assert_eq!(mismatch(call), [] as [String; 0], "{call}");
        }
    }

    #[test]
    fn a_route_parameter_a_model_converter_fills_holds_records() {
        let route = |urls: &str| {
            let src = format!(
                "class C(http.Controller):\n    @http.route({urls})\n    def f(self, partner, id):\n        request.make_response('', [('X-Name', partner.name)])\n        request.make_response('', [('X-Id', id)])\n"
            );
            let diags = analyze(&src, None).diags;
            diags.into_iter().map(|d| d.message).collect::<Vec<_>>().join("\n")
        };
        let one = route("'/p/<model(\"res.partner\"):partner>/<int:id>'");
        assert!(one.contains("'id'") && !one.contains("'partner'"), "{one}");
        let list =
            route("['/p/<models(\"res.partner\", \"[]\"):partner>/<int:id>', '/q/<model(\"res.partner\"):partner>']");
        assert!(list.contains("'id'") && !list.contains("'partner'"), "{list}");
        // The query string fills a parameter a URL leaves out, with any value.
        let mixed = route("['/p/<models(\"res.partner\", \"[]\"):partner>', '/q/<int:id>']");
        assert!(mixed.contains("'id'") && mixed.contains("'partner'"), "{mixed}");
        let other = route("['/p/<model(\"res.partner\"):partner>', '/q/<partner>']");
        assert!(other.contains("'partner'"), "{other}");
        let both = route("route='/p/<int:partner>'");
        assert!(both.contains("'partner'") && both.contains("'id'"), "{both}");
    }

    fn route(decorator: &str, body: &str) -> Vec<&'static str> {
        let src = format!(
            "class C(http.Controller):\n    {decorator}\n    def f(self, order, buffer, path):\n        {body}\n"
        );
        codes(&src, None)
    }

    #[test]
    fn a_route_that_accepts_get_and_writes_records_is_reported() {
        let local = "lines = request.env['x'].browse(1)\n        lines.unlink()";
        let nested = "def inner():\n            request.env['x'].create({})\n        inner()";
        for (decorator, body) in [
            ("@http.route('/a')", "request.env['x'].browse(1).write({})"),
            (
                "@http.route('/a', methods=['GET', 'POST'])",
                "request.env['x'].create({})",
            ),
            (
                "@http.route('/a', type='http', methods=('get',))",
                "request.env.user.write({})",
            ),
            ("@http.route(route='/a')", local),
            ("@http.route('/a')", nested),
            ("@http.route('/a/<model(\"x\"):order>')", "order.write({})"),
            ("@http.route('/a')", "request.env['x'].with_user(1).create({})"),
            (
                "@http.route('/a')",
                "new_env = request.env(user=uid)\n        new_env['x'].create({})",
            ),
        ] {
            assert_eq!(route(decorator, body), ["OD127"], "{decorator} {body}");
        }
        let post = "if request.httprequest.method == 'POST':\n            request.env['x'].create({})";
        let token = "request.validate_csrf(kw)\n        request.env['x'].create({})";
        for (decorator, body) in [
            ("@http.route('/a', methods=['POST'])", "request.env['x'].create({})"),
            ("@http.route('/a', methods=METHODS)", "request.env['x'].create({})"),
            ("@http.route('/a', type='json')", "request.env['x'].create({})"),
            ("@http.route('/a', type=kind)", "request.env['x'].create({})"),
            ("@http.route()", "request.env['x'].create({})"),
            ("@http.route('/a')", post),
            ("@http.route('/a')", token),
            (
                "@http.route('/a')",
                "buffer.write(b'x')\n        Command.create({})\n        os.unlink(path)",
            ),
            ("@http.route('/a')", "order.write({})"),
        ] {
            assert_eq!(route(decorator, body), [""; 0], "{decorator} {body}");
        }
        let off = route("@http.route('/a', csrf=False)", "request.env['x'].create({})");
        assert_eq!(off, ["OD112"]);
    }

    #[test]
    fn a_route_open_to_any_origin_is_reported_at_its_cors() {
        let src =
            "class C(http.Controller):\n    @http.route('/a', type='json', cors='*')\n    def f(self):\n        pass\n";
        let diags = analyze(src, None).diags;
        assert_eq!(
            diags
                .iter()
                .map(|d| (d.code, d.pos.line, d.pos.col))
                .collect::<Vec<_>>(),
            [("OD128", 2, 36)]
        );
        assert_eq!(
            route("@http.route('/a', cors='https://shop.example.com')", "pass"),
            [""; 0]
        );
        assert_eq!(route("@http.route('/a', cors=ORIGIN)", "pass"), [""; 0]);
    }

    #[test]
    fn an_auth_none_route_that_reads_the_user_or_writes_without_setting_one_is_reported() {
        let none = |body: &str| route("@http.route('/a', auth='none', methods=['POST'])", body);
        assert_eq!(none("return request.env.user.name"), ["OD129"]);
        assert_eq!(none("request.env['x'].create({})"), ["OD129"]);
        assert_eq!(none("return http.request.env.user.name"), ["OD129"]);
        let check = "request.env['res.users'].authenticate(db, kw, env)\n        return request.env.user.name";
        assert_eq!(none(check), ["OD129"]);
        let cleared = "request.update_env(user=None)\n        return request.env.user.name";
        assert_eq!(none(cleared), ["OD129"]);
        for set in [
            "request.update_env(user=1)",
            "request.session.authenticate(request.db, kw)",
            "request.uid = 1",
            "http.request.uid = 1",
            "request.env = request.env(user=uid)",
            "authenticate(request.session, request.env, kw)",
        ] {
            let codes = none(&format!("{set}\n        return request.env.user.name"));
            assert!(!codes.contains(&"OD129"), "{set}");
        }
        for own in [
            "env = api.Environment(request.env.cr, SUPERUSER_ID, {})\n        env['x'].create({})",
            "env = request.env(user=SUPERUSER_ID)\n        env['x'].create({})",
            "request.env['x'].with_user(SUPERUSER_ID).create({})",
            "env = request.env(user=uid)\n        env(context={'lang': 'fr'})['x'].create({})",
            "base = request.env\n        base(user=uid)['x'].create({})",
            "env = api.Environment(cr, uid, {})\n        env(user=None)['x'].create({})",
        ] {
            assert!(!none(own).contains(&"OD129"), "{own}");
        }
        assert_eq!(none("return request.env.cr.dbname"), [""; 0]);
        let public = "@http.route('/a', auth='public', methods=['POST'])";
        assert_eq!(route(public, "return request.env.user.name"), [""; 0]);
        let src = "class C(http.Controller):\n    @http.route('/a', auth='none', methods=['POST'])\n    def f(self):\n        request.env['x'].create({})\n";
        assert_eq!(
            analyze(src, None).diags[0].message,
            "route with auth='none' calls create(), but runs with no user, so the write belongs to no one; use auth='public' or set the user with request.update_env()"
        );
    }

    #[test]
    fn a_public_route_that_runs_as_superuser_is_reported_with_the_form_it_uses() {
        let message = |body: &str| {
            let src = format!(
                "class C(http.Controller):\n    @http.route('/a', auth='public')\n    def f(self):\n        {body}\n"
            );
            let diags = analyze(&src, None).diags;
            diags.iter().find(|d| d.code == "OD111").map(|d| d.message.clone())
        };
        let through = |form: &str| {
            format!(
                "route with auth='public' runs as superuser through {form}; check that every record it reads or writes is filtered by an access check"
            )
        };
        for (body, form) in [
            (
                "return request.env['x'].with_user(SUPERUSER_ID).search([])",
                "with_user()",
            ),
            ("return request.env['x'].with_user(1).search([])", "with_user()"),
            ("return request.env(user=1, su=False)['x'].search([])", "env()"),
            ("return request.env(su=True)['x'].search([])", "env()"),
            ("request.update_env(user=SUPERUSER_ID)", "update_env()"),
            (
                "return api.Environment(request.cr, SUPERUSER_ID, {})['x'].search([])",
                "Environment()",
            ),
            (
                "return api.Environment(request.cr, uid, {}, su=True)['x'].search([])",
                "Environment()",
            ),
            (
                "return api.Environment(request.cr, uid=SUPERUSER_ID, context={})['x'].search([])",
                "Environment()",
            ),
            ("request.uid = SUPERUSER_ID", "request.uid"),
        ] {
            assert_eq!(message(body), Some(through(form)), "{body}");
        }
        for body in [
            "return request.env['x'].with_user(request.env.user).search([])",
            "return request.env(su=False)['x'].search([])",
            "return request.env['x'].sudo(False).search([])",
            "request.update_env(context={})",
        ] {
            assert_eq!(message(body), None, "{body}");
        }
        let sudo = message("request.env['x'].with_user(1)\n        return request.env['x'].sudo().search([])");
        assert!(sudo.is_some_and(|m| m.contains("calls sudo()")));
    }

    #[test]
    fn a_switch_of_the_request_or_session_user_is_reported_but_where_odoo_sets_it() {
        let user = |body: &str| route("@http.route('/a', methods=['POST'])", body);
        for body in [
            "request.update_env(user=uid)",
            "request.update_env(uid)",
            "http.request.update_env(user=request.env.ref('base.public_user').id)",
            "request.session.uid = uid",
            "uid = request.session.uid = SUPERUSER_ID",
            "request.session['uid'] = uid",
            "request.uid = uid",
        ] {
            assert_eq!(user(body), ["OD130"], "{body}");
        }
        for body in [
            "request.update_env(context={})",
            "request.update_env(user=None)",
            "request.session.uid = None",
            "request.session['uid'] = None",
            "request.session.context = {}",
            "uid = request.session.uid",
            "self.session.uid = uid",
            "request.update_env(user=request.session.uid)",
            "request.update_env(user=http.request.session['uid'])",
            "request.uid = request.session.uid",
            "request.uid = None",
        ] {
            assert_eq!(user(body), [""; 0], "{body}");
        }
        let src = "class C(http.Controller):\n    @http.route('/a', methods=['POST'])\n    def f(self):\n        request.uid = uid\n";
        let at = |series| codes(src, Series::parse(series));
        assert_eq!(at("15.0"), ["OD130"]);
        assert_eq!(at("16.0"), [""; 0]);
        let restore = |body: &str| {
            let src = format!(
                "class C(http.Controller):\n    @http.route('/a', methods=['POST'])\n    def f(self, uid):\n        old_uid = request.uid\n        {body}\n"
            );
            codes(&src, Series::parse("15.0"))
        };
        assert_eq!(restore("request.uid = old_uid"), [""; 0]);
        let failed =
            "try:\n            request.uid = uid\n        except Exception:\n            request.uid = old_uid";
        // Only the switch in the `try` is reported, not the restore in its handler.
        assert_eq!(restore(failed), ["OD130"]);
        assert_eq!(restore("request.uid = uid"), ["OD130"]);
        assert_eq!(restore("old_uid = uid\n        request.uid = old_uid"), ["OD130"]);
        let forward = "class R(Request):\n    def update_env(self, user=None, context=None, su=None):\n        Request.update_env(self, user, context, su)\n";
        assert_eq!(codes(forward, None), [""; 0]);
        let http = |base: &str| {
            format!(
                "class H(models.AbstractModel):\n    {base}\n\n    @classmethod\n    def _auth_method_key(cls):\n        request.update_env(user=uid)\n        request.session.uid = uid\n"
            )
        };
        let diags = analyze(&http("_inherit = 'ir.http'"), None).diags;
        let found: Vec<_> = diags.iter().map(|d| (d.code, d.pos.line, d.message.as_str())).collect();
        let message = "_auth_method_key() decides which user every route with auth='key' runs as; check that it sets only a user the request has proven to be";
        assert_eq!(found, [("OD130", 5, message)]);
        assert_eq!(codes(&http("_name = 'ir.http'"), None), [""; 0]);
        assert_eq!(codes(&http("_inherit = 'res.users'"), None), [""; 0]);
    }

    #[test]
    fn two_secrets_compared_with_eq_are_reported_and_a_secret_against_anything_else_is_not() {
        let compare = |test: &str| codes(&format!("if {test}:\n    pass\n"), None);
        for test in [
            "token != order.access_token",
            "kw['token'] == record.signature",
            "kw.get('access_token') == self._get_token()",
            "API_SECRET == request.params.get('secret')",
            "a < b == access_token != self.access_token",
        ] {
            assert_eq!(compare(test), ["OD131"], "{test}");
        }
        for test in [
            "consteq(token, order.access_token)",
            "token_type == 'bearer'",
            "token == False",
            "token is order.access_token",
            "token == tokens[0]",
            "kw.get(key) == order.access_token",
            "token_count == order.token_ids",
            "password == user.new_password",
        ] {
            assert_eq!(compare(test), [""; 0], "{test}");
        }
        let message = &analyze("token != order.access_token\n", None).diags[0].message;
        assert_eq!(
            message,
            "!= between secrets takes longer the more of the secret a guess gets right, which lets a caller find it a character at a time; compare them with consteq() or hmac.compare_digest()"
        );
    }

    #[test]
    fn a_change_check_compares_a_secret_field_with_only_the_value_it_is_set_to() {
        let model = |head: &str, body: &str| {
            let src = format!("class M(models.Model):\n    _inherit = 'x'\n\n    {head}\n        {body}\n");
            codes(&src, None).contains(&"OD131")
        };
        let write = |body: &str| model("def write(self, vals):", body);
        for body in [
            "if vals.get('webhook_secret') != self.webhook_secret:\n            pass",
            "if self.webhook_secret != vals['webhook_secret']:\n            pass",
            "new = vals.get('webhook_secret')\n        if record.webhook_secret != new:\n            pass",
            "old_secret = self.webhook_secret\n        super().write(vals)\n        return old_secret != self.webhook_secret",
        ] {
            assert!(!write(body), "{body}");
        }
        let change = "return vals.get('webhook_secret') == self.webhook_secret";
        for (head, vals) in [
            ("def write(self, values):", "values"),
            ("def write(self, changes):", "changes"),
            ("def write(self, cr, uid, ids, vals, context=None):", "vals"),
        ] {
            let body = format!("return {vals}.get('webhook_secret') == self.webhook_secret");
            assert!(!model(head, &body), "{head}");
        }
        for body in [
            "return self.env.context.get('access_token') == self.access_token",
            "return vals.get('webhook_secret') == self.access_token",
            "def inner(vals):\n            return vals.get('webhook_secret') == self.webhook_secret",
        ] {
            assert!(write(body), "{body}");
        }
        assert!(model("def check(self, vals):", change));
        let controller = format!("class C(http.Controller):\n    def write(self, vals):\n        {change}\n");
        assert_eq!(codes(&controller, None), ["OD131"]);
        for head in [
            "def _onchange_secret(self):",
            "@api.onchange('webhook_secret')\n    def _check(self):",
        ] {
            for (body, reported) in [
                ("return self.webhook_secret != self._origin.webhook_secret", false),
                (
                    "for rec in self:\n            if rec.webhook_secret != rec._origin.webhook_secret:\n                pass",
                    false,
                ),
                (
                    "origin = self._origin\n        return self.webhook_secret != origin.webhook_secret",
                    false,
                ),
                (
                    "webhook_secret = 'x'\n        return self.webhook_secret != webhook_secret",
                    false,
                ),
                (
                    "webhook_secret = 'x'\n        for rec in self:\n            if rec.webhook_secret != webhook_secret:\n                pass",
                    false,
                ),
                (
                    "webhook_secret = 'x'\n        for rec in self.search([]):\n            if rec.webhook_secret != webhook_secret:\n                pass",
                    true,
                ),
                ("return self.webhook_secret != self._origin.access_token", true),
            ] {
                assert_eq!(model(head, body), reported, "{head} {body}");
            }
        }
    }

    #[test]
    fn the_signatures_of_two_records_compare_with_eq_and_other_secrets_do_not() {
        let compare = |test: &str| codes(&format!("if {test}:\n    pass\n"), None);
        for test in [
            "get_signature(a) == get_signature(b)",
            "a._get_signature() != b._get_signature()",
            "a.signature == b.signature",
            "a._get_signature(kind='sale') == b._get_signature(kind='sale')",
        ] {
            assert_eq!(compare(test), [""; 0], "{test}");
        }
        for test in [
            "get_signature(a) == kw['signature']",
            "self._get_signature(kw) == order._get_signature()",
            "kw.get('signature') == other.get('signature')",
            "a.access_token == b.access_token",
            "get_token(a) == get_token(b)",
            "a.signature == b.user_signature_hash_token",
        ] {
            assert_eq!(compare(test), ["OD131"], "{test}");
        }
    }

    /// The routes an override of `SHOP_ROUTES` inherits from.
    const SHOP_ROUTES: &str = "from odoo import http\n\nclass Shop(http.Controller):\n    @http.route('/public', auth='public')\n    def public(self):\n        pass\n\n    @http.route('/none', auth='none')\n    def none(self):\n        pass\n\n    @http.route('/get')\n    def get(self):\n        pass\n\n    @http.route('/post', methods=['POST'])\n    def post(self):\n        pass\n\n    @http.route('/hook', csrf=False)\n    def hook(self):\n        pass\n\n    @http.route('/data', type='json')\n    def data(self):\n        pass\n\n    @http.route('/record/<model(\"x\"):order>')\n    def record(self, order):\n        pass\n\n    @http.route(['/mixed', '/mixed/<model(\"x\"):order>'])\n    def mixed(self, order=None):\n        pass\n";

    /// The diagnostics of an override of `method` of `SHOP_ROUTES` in a module of `series`, with
    /// `decorator` and `body`, read with the routes of both files when `bases` names `Shop` from
    /// its addon.
    fn override_diags(series: &str, bases: &str, decorator: &str, method: &str, body: &str) -> Vec<RawDiag> {
        let series = Series::parse(series);
        let leaf = format!(
            "from odoo import http\nfrom odoo.addons.shop.controllers.main import Shop\nfrom odoo.http import request\n\nclass Ext({bases}):\n    {decorator}\n    def {method}(self, order=None):\n        {body}\n"
        );
        analyze_routed(
            series,
            &[
                ("shop", "controllers/main.py", SHOP_ROUTES),
                ("ext", "controllers/main.py", &leaf),
            ],
        )
        .diags
    }

    fn override_codes(decorator: &str, method: &str, body: &str) -> Vec<&'static str> {
        let diags = override_diags("18.0", "Shop", decorator, method, body);
        diags.iter().map(|d| d.code).collect()
    }

    const WRITE: &str = "request.env['x'].create({})";

    #[test]
    fn an_override_reads_the_auth_it_leaves_out_from_the_route_it_overrides() {
        let sudo = "request.env['x'].sudo().search([])";
        let diags = override_diags("18.0", "Shop", "@http.route()", "public", sudo);
        let message = "route with auth='public' calls sudo(); check that every record it reads or writes is filtered by an access check";
        assert_eq!(
            diags.iter().map(|d| (d.code, d.message.as_str())).collect::<Vec<_>>(),
            [("OD111", message)]
        );
        assert_eq!(override_codes("@http.route(auth='user')", "public", sudo), [""; 0]);
        assert_eq!(
            override_codes("@http.route()", "none", "return request.env.user.name"),
            ["OD129"]
        );
        assert_eq!(
            override_codes("@http.route('/none', methods=['POST'])", "none", WRITE),
            ["OD129"]
        );
        // OD130 and OD131 read no routing, so an override reports them as a route does.
        let switch = "request.update_env(user=order)\n        return order.token == request.params['token']";
        assert_eq!(
            override_codes("@http.route(methods=['POST'])", "get", switch),
            ["OD130", "OD131"]
        );
    }

    #[test]
    fn an_override_reads_the_methods_urls_type_and_csrf_it_leaves_out() {
        assert_eq!(override_codes("@http.route()", "get", WRITE), ["OD127"]);
        assert_eq!(override_codes("@http.route('/get')", "get", WRITE), ["OD127"]);
        assert_eq!(override_codes("@http.route('/post')", "post", WRITE), [""; 0]);
        assert_eq!(override_codes("@http.route()", "hook", WRITE), [""; 0]);
        assert_eq!(override_codes("@http.route()", "data", WRITE), [""; 0]);
        // Odoo keeps the type of the first definition, whatever an override gives.
        assert_eq!(override_codes("@http.route(type='http')", "data", WRITE), [""; 0]);
        assert_eq!(override_codes("@http.route(type='json')", "get", WRITE), ["OD127"]);
        assert_eq!(override_codes("@http.route(methods=['POST'])", "get", WRITE), [""; 0]);
    }

    #[test]
    fn an_override_reads_its_own_csrf_type_and_cors_for_od112_od125_and_od128() {
        assert_eq!(override_codes("@http.route(csrf=False)", "data", "pass"), [""; 0]);
        assert_eq!(override_codes("@http.route(csrf=False)", "get", "pass"), ["OD112"]);
        let json = override_diags("saas~18.1", "Shop", "@http.route(type='json')", "get", "pass");
        assert_eq!(json.iter().map(|d| d.code).collect::<Vec<_>>(), ["OD125"]);
        assert_eq!(override_codes("@http.route(cors='*')", "data", "pass"), ["OD128"]);
    }

    #[test]
    fn an_override_reads_its_records_from_the_urls_it_inherits() {
        let header = "return request.make_response('', [('X-Order', order.name)])";
        assert_eq!(override_codes("@http.route()", "record", header), [""; 0]);
        assert_eq!(override_codes("@http.route()", "mixed", header), ["OD711"]);
        assert_eq!(override_codes("@http.route()", "record", "order.write({})"), ["OD127"]);
    }

    #[test]
    fn an_override_of_a_base_the_scan_does_not_read_reads_as_its_own_route() {
        let codes = |bases: &str, method: &str, body: &str| {
            let diags = override_diags("18.0", bases, "@http.route()", method, body);
            diags.iter().map(|d| d.code).collect::<Vec<_>>()
        };
        let header = "return request.make_response('', [('X-Order', order.name)])";
        for bases in ["Mixin", "Mixin, Shop"] {
            assert_eq!(codes(bases, "get", WRITE), [""; 0], "{bases}");
            assert_eq!(codes(bases, "public", "request.env['x'].sudo()"), [""; 0], "{bases}");
            assert_eq!(codes(bases, "record", header), ["OD711"], "{bases}");
        }
        // Shop comes after Mixin in the merge, so its URLs and auth stand, while the methods Mixin
        // may give read as the override's own.
        assert_eq!(codes("Shop, Mixin", "get", WRITE), ["OD127"]);
        assert_eq!(codes("Shop, Mixin", "public", "request.env['x'].sudo()"), ["OD111"]);
        assert_eq!(codes("Shop, Mixin", "record", header), [""; 0]);
    }

    #[test]
    fn each_of_two_controllers_of_one_name_reads_its_own_auth() {
        let class = |auth: &str| {
            format!(
                "class Main(http.Controller):\n    @http.route('/stock', auth='{auth}')\n    def stock(self):\n        return request.env['x'].sudo().search([])\n"
            )
        };
        let src = format!(
            "from odoo import http\nfrom odoo.http import request\n\n{}\n{}",
            class("public"),
            class("user")
        );
        let diags = analyze_routed(None, &[("shop", "main.py", &src)]).diags;
        let found: Vec<_> = diags.iter().map(|d| (d.code, d.pos.line)).collect();
        assert_eq!(found, [("OD111", 6)]);
    }

    /// `route_check` raises every route rule, so a change to one must leave the others as they were.
    #[test]
    fn the_route_rules_sharing_route_check_keep_their_findings() {
        let src = "class C(http.Controller):\n    @http.route('/a', auth='public', methods=['POST'])\n    def f(self):\n        return request.env['x'].sudo().search([]).name\n";
        let diags = analyze(src, None).diags;
        let od111 = (
            diags[0].code,
            diags[0].pos.line,
            diags[0].pos.col,
            diags[0].message.as_str(),
        );
        let message = "route with auth='public' calls sudo(); check that every record it reads or writes is filtered by an access check";
        assert_eq!((diags.len(), od111), (1, ("OD111", 3, 9, message)));
        let csrf = route("@http.route('/a', type=kind, methods=['POST'], csrf=False)", "pass");
        assert_eq!(csrf, ["OD112"]);
        let src = "class C(http.Controller):\n    @http.route('/a', type='json')\n    def f(self):\n        pass\n";
        assert_eq!(codes(src, Series::parse("saas~18.1")), ["OD125"]);
        assert_eq!(codes(src, Series::parse("18.0")), [""; 0]);
    }

    #[test]
    fn async_and_await_are_names_below_15_0_and_keywords_from_it() {
        for src in ["def f(async=False):\n    pass\n", "async = 1\n", "a.async\n"] {
            assert_eq!(codes(src, Series::parse("13.0")), [""; 0], "{src}");
            assert_eq!(codes(src, None), [""; 0], "{src}");
            assert_eq!(codes(src, Series::parse("15.0")), ["OD000"], "{src}");
        }
    }

    #[test]
    fn python_2_forms_give_a_notice_below_11_0_and_od000_elsewhere() {
        for src in [
            "print 'x'\n",
            "exec 'x'\n",
            "raise ValueError, 'x'\n",
            "x = a <> b\n",
            "x = 0755\n",
            "x = 10L\n",
            "x = ur'a'\n",
            "x = `a`\n",
            "def f(self, (a, b)):\n    pass\n",
            "def f(True=1):\n    pass\n",
            "if a:\n\tx = 1\n        y = 2\n",
        ] {
            let facts = analyze(src, Series::parse("10.0"));
            assert!(facts.python2.is_some() && facts.diags.is_empty(), "{src}");
            assert_eq!(codes(src, Series::parse("15.0")), ["OD000"], "{src}");
            assert_eq!(codes(src, None), ["OD000"], "{src}");
        }
    }

    #[test]
    fn a_file_python_2_refuses_too_keeps_od000_below_11_0() {
        for src in [
            "None = 1\n",
            "x = 089\n",
            "x = 1e5L\n",
            "x = (\n",
            "from __future__ import print_function\nprint \"x\"\n",
        ] {
            let facts = analyze(src, Series::parse("10.0"));
            assert_eq!(
                facts.diags.iter().map(|d| d.code).collect::<Vec<_>>(),
                ["OD000"],
                "{src}"
            );
            assert!(facts.python2.is_none(), "{src}");
        }
        let facts = analyze("print \"x\"\nx = (", Series::parse("9.0"));
        assert_eq!(facts.diags[0].pos.line, 2);
        let facts = analyze("if a:\n\t  x = 089\n", Series::parse("9.0"));
        assert_eq!((facts.diags[0].pos.line, facts.diags[0].pos.col), (2, 8));
    }

    #[test]
    fn a_name_keeps_the_position_of_an_error_after_it() {
        let facts = analyze("async = 1\n(", Series::parse("13.0"));
        assert_eq!((facts.diags[0].pos.line, facts.diags[0].pos.col), (2, 2));
    }

    #[test]
    fn the_class_facts_hold_each_name_as_the_file_spells_it() {
        let src = "class X(models.Model):\n    _name = 'x'\n    async = fields.Boolean()\n    \
                   ASYNC = fields.Boolean()\n    def await(self):\n        pass\n    def AWAIT(self):\n        pass\n";
        let class = analyze(src, Series::parse("13.0")).classes.remove(0);
        let fields: Vec<_> = class.fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(fields, ["async", "ASYNC"]);
        assert_eq!(class.methods, ["await", "AWAIT"]);
    }

    #[test]
    fn sudo_is_given_a_user_only_by_an_id_a_record_or_a_user_name() {
        let src = |arg: &str| {
            format!("class X(models.Model):\n    _inherit = 'x'\n\n    def f(self):\n        return self.sudo({arg})\n")
        };
        let users = [
            "user",
            "2",
            "SUPERUSER_ID",
            "superuser.id",
            "self.env.ref('base.user_admin')",
            "self.env.ref('base.user_admin').id",
            "users.browse(2).id",
        ];
        for arg in users {
            assert_eq!(codes(&src(arg), Series::parse("16.0")), ["OD126"], "{arg}");
        }
        let flags = [
            "is_user",
            "has_uid",
            "as_superuser",
            "force_superuser",
            "self.use_superuser",
            "is_superuser",
            "self.env.su",
        ];
        for arg in flags {
            assert_eq!(codes(&src(arg), Series::parse("16.0")), [""; 0], "{arg}");
        }
    }

    #[test]
    fn a_method_the_class_defines_is_its_own_unless_it_extends_the_removed_one() {
        let src = "class X(models.Model):\n    _inherit = 'x'\n\n    def refresh(self):\n        return True\n\n    \
                   def user_has_groups(self, groups):\n        return self.env.user.has_groups(groups)\n\n    \
                   def f(self):\n        self.refresh()\n        self.sudo().refresh()\n        \
                   self.with_context(a=1).refresh()\n        self.env['x'].refresh()\n        \
                   self.user_has_groups('base.group_user')\n        self.env['y'].refresh()\n        self.flush()\n\n\
                   class Y(models.Model):\n    _inherit = 'y'\n\n    def refresh(self):\n        \
                   return super().refresh()\n\n    def f(self):\n        self.refresh()\n";
        let facts = analyze(src, Series::parse("saas~17.2"));
        let found: Vec<_> = facts.diags.iter().map(|d| (d.code, d.pos.line)).collect();
        assert_eq!(found, [("OD126", 16), ("OD126", 17), ("OD126", 26)]);
    }

    #[test]
    fn check_access_rights_without_raising_advises_has_access() {
        let src = |args: &str| format!("def f(records):\n    records.check_access_rights({args})\n");
        let message = |args: &str| analyze(&src(args), Series::parse("18.0")).diags[0].message.clone();
        for args in ["'read', raise_exception=False", "'read', False"] {
            assert!(message(args).ends_with("; use has_access()"), "{args}");
        }
        for args in ["'read'", "'read', raise_exception=True", "'read', True"] {
            assert!(message(args).ends_with("; use check_access()"), "{args}");
        }
    }

    #[test]
    fn force_company_counts_as_a_keyword_or_a_literal_key_of_with_context() {
        let src = |line: &str| format!("def f(records, company):\n    return {line}\n");
        let keyed = [
            "records.with_context(force_company=company.id)",
            "records.with_context({'force_company': company.id})",
        ];
        for line in keyed {
            assert_eq!(codes(&src(line), Series::parse("saas~13.1")), ["OD125"], "{line}");
            assert_eq!(codes(&src(line), Series::parse("13.0")), [""; 0], "{line}");
        }
        let unkeyed = [
            "records.env.context.get('force_company')",
            "records.with_context(company_id=company.id)",
            "records.with_company(company)",
        ];
        for line in unkeyed {
            assert_eq!(codes(&src(line), Series::parse("saas~13.1")), [""; 0], "{line}");
        }
    }

    #[test]
    fn cron_fields_count_in_the_values_create_and_write_give_ir_cron() {
        let src = |line: &str| format!("def f(env, cron):\n    return {line}\n");
        let written = [
            "env['ir.cron'].create({'name': 'x', 'numbercall': -1})",
            "env['ir.cron'].sudo().create([{'name': 'x'}, {'name': 'y', 'doall': True}])",
            "env['ir.cron'].with_context(a=1).write({'numbercall': 1})",
            "env['ir.cron'].create(({'name': 'x'}, {'numbercall': 1}))",
        ];
        for line in written {
            assert_eq!(codes(&src(line), Series::parse("saas~17.3")), ["OD126"], "{line}");
            assert_eq!(codes(&src(line), Series::parse("saas~17.2")), [""; 0], "{line}");
        }
        let unwritten = [
            "env['res.partner'].create({'numbercall': 1})",
            "cron.write({'doall': True})",
            "env['ir.cron'].create({'name': 'x', 'active': False})",
            "end_previous(doall=True)",
        ];
        for line in unwritten {
            assert_eq!(codes(&src(line), Series::parse("saas~17.3")), [""; 0], "{line}");
        }
        let own = "class X(models.Model):\n    _inherit = 'ir.cron'\n\n    def f(self):\n        \
                   return self.write({'doall': False})\n";
        assert_eq!(codes(own, Series::parse("18.0")), ["OD126"]);
    }

    #[test]
    fn a_numbercall_without_limit_is_advised_away() {
        let message = |value: &str| {
            let src = format!("def f(env, n):\n    return env['ir.cron'].create([{{'numbercall': {value}}}])\n");
            analyze(&src, Series::parse("saas~17.3")).diags[0].message.clone()
        };
        assert!(message("-1").ends_with("; remove it, as a cron repeats until deactivated"));
        for value in ["1", "0", "n", "-n"] {
            assert!(message(value).ends_with("; use active=False or _trigger()"), "{value}");
        }
    }

    #[test]
    fn an_onchange_returning_a_domain_warns_then_is_ignored() {
        let src = |decorator: &str| {
            format!(
                "class X(models.Model):\n    _inherit = 'x'\n\n    {decorator}\n    def f(self):\n        \
                 if self.a:\n            return {{'warning': {{}}, 'domain': {{'b': []}}}}\n        return {{}}\n"
            )
        };
        let onchange = src("@api.onchange('a')");
        assert_eq!(codes(&onchange, Series::parse("saas~13.1")), [""; 0]);
        assert_eq!(codes(&onchange, Series::parse("saas~13.2")), ["OD125"]);
        assert_eq!(codes(&onchange, Series::parse("saas~16.3")), ["OD125"]);
        assert_eq!(codes(&src("@api.depends('a')"), Series::parse("17.0")), [""; 0]);
    }

    #[test]
    fn overrides_count_in_model_classes() {
        let src = |base: &str, method: &str| {
            format!(
                "class X({base}):\n    _inherit = 'x'\n\n    def {method}(self, *args, **kwargs):\n        return []\n"
            )
        };
        assert_eq!(
            codes(&src("models.Model", "_name_search"), Series::parse("saas~17.4")),
            [""; 0]
        );
        assert_eq!(
            codes(&src("models.Model", "_name_search"), Series::parse("18.0")),
            ["OD125"]
        );
        assert_eq!(
            codes(&src("models.Model", "read_group"), Series::parse("20.0")),
            ["OD126"]
        );
        let plain = "class Helper:\n    def _name_search(self, name):\n        return []\n";
        assert_eq!(codes(plain, Series::parse("18.0")), [""; 0]);
    }

    #[test]
    fn an_override_of_read_group_is_reported_once_for_its_super_call() {
        let src = |method: &str, sup: &str| {
            format!(
                "class X(models.Model):\n    _inherit = 'x'\n\n    def {method}(self, domain, fields, groupby):\n        \
                 return {sup}.read_group(domain, fields, groupby)\n"
            )
        };
        for series in ["saas~18.2", "saas~19.2"] {
            for sup in ["super()", "super(X, self)"] {
                let found: Vec<_> = analyze(&src("read_group", sup), Series::parse(series))
                    .diags
                    .iter()
                    .map(|d| (d.pos.line, d.message.starts_with("overriding")))
                    .collect();
                assert_eq!(found, [(4, true)], "{sup} on {series}");
            }
            let other = analyze(&src("_x_totals", "super()"), Series::parse(series));
            assert_eq!(
                other.diags.iter().map(|d| d.pos.line).collect::<Vec<_>>(),
                [5],
                "{series}"
            );
        }
        let keyword = "class X(models.Model):\n    _inherit = 'x'\n\n    def read_group(self, domain, groupby, lazy=True):\n        \
                       return super().read_group(domain, groupby=groupby, lazy=lazy)\n";
        let found: Vec<_> = analyze(keyword, Series::parse("20.0"))
            .diags
            .iter()
            .map(|d| (d.code, d.pos.line, d.message.starts_with("read_group(fields=")))
            .collect();
        assert_eq!(found, [("OD126", 4, false), ("OD126", 5, true)]);
    }

    #[test]
    fn an_import_a_try_falls_back_from_is_no_error() {
        let src = |caught: &str| {
            format!("try:\n    from odoo.osv import expression\nexcept {caught}:\n    expression = None\n")
        };
        for caught in [
            "ImportError",
            "ModuleNotFoundError",
            "(ImportError, KeyError)",
            "Exception",
        ] {
            assert_eq!(codes(&src(caught), Series::parse("saas~19.1")), [""; 0], "{caught}");
            assert_eq!(codes(&src(caught), Series::parse("19.0")), ["OD125"], "{caught}");
        }
        assert_eq!(codes(&src("ValueError"), Series::parse("saas~19.1")), ["OD126"]);
        let fallback = "try:\n    import lxml\nexcept ImportError:\n    from odoo.osv import expression\n";
        assert_eq!(codes(fallback, Series::parse("saas~19.1")), ["OD126"]);
    }

    #[test]
    fn an_import_a_try_of_the_replacement_falls_back_to_is_silent() {
        let handler = |tried: &str, caught: &str| {
            let except = format!("except {caught}");
            format!(
                "try:\n{tried}\n{}:\n    from odoo.osv import expression\n",
                except.trim_end()
            )
        };
        let domain = "    from odoo.fields import Domain";
        let built = format!("{domain}\n    DOMAIN = build()");
        let after = |tail: &str| {
            format!("try:\n{domain}\nexcept ImportError:\n    pass\n{tail}from odoo.osv import expression\n")
        };
        let nested = |outer: &str, inner: &str| {
            format!(
                "try:\n{outer}\nexcept Exception:\n    try:\n    {inner}\n    except Exception:\n        \
                 from odoo.osv import expression\n"
            )
        };
        let finally =
            |handled: &str, last: &str| format!("try:\n{domain}\nexcept Exception:\n{handled}\nfinally:\n{last}\n");
        let osv = "    from odoo.osv import expression";
        let silent = [
            handler(&format!("{domain}\n    import lxml"), "Exception"),
            handler(
                &format!("{domain}\n    pass\n    \"\"\"Domain or expression.\"\"\""),
                "Exception",
            ),
            handler(
                &format!("{domain}\n    __all__ = [\"Domain\", (\"x\", 1)]"),
                "Exception",
            ),
            handler(&built, "ImportError"),
            handler(&built, "ModuleNotFoundError"),
            finally(osv, "    pass"),
            nested(domain, "    x = build()"),
            nested(&built, domain),
        ];
        let reported = [
            handler("    from odoo import fields", "ImportError"),
            handler("    if fields:\n        from odoo.fields import Domain", "ImportError"),
            handler("    import lxml", "ImportError"),
            handler(domain, "ValueError"),
            handler(&built, "Exception"),
            handler(&built, "BaseException"),
            handler(&built, ""),
            handler(&built, "(KeyError, BaseException)"),
            handler(&built, "(ImportError, Exception)"),
            handler(&built, "(ModuleNotFoundError, BaseException)"),
            handler(&format!("{domain}\n    __all__ = names()"), "Exception"),
            handler(&format!("{domain}\n    __all__ += [\"Domain\"]"), "Exception"),
            handler(&format!("{domain}\n    f\"{{build()}}\""), "Exception"),
            after("else:\n    "),
            after(""),
            finally("    pass", osv),
            nested(&built, &format!("{domain}\n        x = build()")),
        ];
        for (series, code) in [("19.0", "OD125"), ("saas~19.1", "OD126")] {
            for caught in [
                "ImportError",
                "ModuleNotFoundError",
                "(ImportError, KeyError)",
                "Exception",
                "BaseException",
                "",
                "(KeyError, Exception)",
            ] {
                assert_eq!(
                    codes(&handler(domain, caught), Series::parse(series)),
                    [""; 0],
                    "{caught} {series}"
                );
            }
            for src in &silent {
                assert_eq!(codes(src, Series::parse(series)), [""; 0], "{src} {series}");
            }
            for src in &reported {
                assert_eq!(codes(src, Series::parse(series)), [code], "{src} {series}");
            }
        }
    }

    /// `src` with the fixes of its `code` findings applied, and the findings left unfixed.
    fn fixed(src: &str, series: &str, code: &str) -> (String, usize) {
        let facts = analyze(src, Series::parse(series));
        let found: Vec<&RawDiag> = facts.diags.iter().filter(|d| d.code == code).collect();
        assert!(!found.is_empty(), "{code} on {src}");
        let fixes: Vec<&Fix> = found.iter().filter_map(|d| d.fix.as_ref()).collect();
        assert!(
            fixes.is_empty() || crate::rules::rule(code).fixable(),
            "{code} fixes but is not in FIXABLE"
        );
        let (out, outcomes) = fix::apply(src.as_bytes(), &fixes);
        assert!(outcomes.iter().all(|o| *o == fix::Outcome::Applied), "{src}");
        (String::from_utf8(out).unwrap(), found.len() - fixes.len())
    }

    /// Fixes every `code` finding of `src`, then checks the result reports `code` no more.
    fn rewrites(src: &str, series: &str, code: &str) -> String {
        let (out, left) = fixed(src, series, code);
        assert_eq!(left, 0, "{src}");
        let again = analyze(&out, Series::parse(series));
        assert!(again.diags.iter().all(|d| d.code != code && d.code != "OD000"), "{out}");
        out
    }

    fn unfixed(src: &str, series: &str, code: &str) {
        assert_eq!(fixed(src, series, code), (src.to_owned(), 1), "{src}");
    }

    const MODEL: &str =
        "from odoo import api, fields, models\n\n\nclass X(models.Model):\n    _inherit = 'res.partner'\n";

    #[test]
    fn api_multi_alone_on_its_line_is_dropped() {
        let src = format!("{MODEL}\n    @api.multi\n    def f(self):\n        return self\n");
        let out = rewrites(&src, "13.0", "OD107");
        let unused = MODEL.replace("api, ", "");
        assert_eq!(out, format!("{unused}\n    def f(self):\n        return self\n"));
        let stacked = format!("{MODEL}\n    @api.depends('name')\n    @api.multi\n    def f(self):\n        pass\n");
        assert!(rewrites(&stacked, "13.0", "OD107").contains("    @api.depends('name')\n    def f"));
    }

    const MULTI: &str = "\n    @api.multi\n    def f(self):\n        return self\n";

    #[test]
    fn the_api_import_goes_with_the_last_api_multi() {
        let class = "\n\nclass X(models.Model):\n    _inherit = 'res.partner'\n";
        let twice = format!("{MODEL}{MULTI}{}", MULTI.replace("f(", "g("));
        let facts = analyze(&twice, Series::parse("13.0"));
        let shared: Vec<_> = facts
            .diags
            .iter()
            .filter_map(|d| d.fix.as_ref()?.shared.as_ref())
            .collect();
        assert!(matches!(shared[..], [a, b] if a == b && a.among == 2), "{shared:?}");
        assert!(rewrites(&twice, "13.0", "OD107").starts_with("from odoo import fields, models\n"));
        let alone = format!("from odoo import api\nfrom odoo import fields, models\n{class}{MULTI}");
        assert!(rewrites(&alone, "13.0", "OD107").starts_with("from odoo import fields, models\n\n\nclass"));
        let last = format!("from odoo import (\n    fields,\n    models,\n    api,\n)\n{class}{MULTI}");
        let out = rewrites(&last, "13.0", "OD107");
        assert!(
            out.starts_with("from odoo import (\n    fields,\n    models,\n)\n\n\nclass"),
            "{out}"
        );
        let inner = format!("from odoo import (\n    # odoo\n    fields,\n    api,\n    models,\n)\n{class}{MULTI}");
        let out = rewrites(&inner, "13.0", "OD107");
        assert!(
            out.starts_with("from odoo import (\n    # odoo\n    fields,\n    models,\n)\n\n\nclass"),
            "{out}"
        );
        let flat = format!("from odoo import fields, models, api\n{class}{MULTI}");
        assert!(rewrites(&flat, "13.0", "OD107").starts_with("from odoo import fields, models\n\n\nclass"));
        let beside = format!("from odoo import api, fields, models  # noqa: F401\n{class}{MULTI}");
        let out = rewrites(&beside, "13.0", "OD107");
        assert!(
            out.starts_with("from odoo import fields, models  # noqa: F401\n"),
            "{out}"
        );
    }

    #[test]
    fn the_api_import_stays_while_anything_else_may_name_api() {
        let class = "\n\nclass X(models.Model):\n    _inherit = 'res.partner'\n";
        let env = "\n    def g(self):\n        return api.Environment\n";
        let one = "\n    @api.one\n    def g(self):\n        pass\n";
        let param = "\n    def g(self, api):\n        return api\n";
        let all = format!("from odoo import api, fields, models\n__all__ = ['X']\n{class}{MULTI}");
        let renamed = format!("from odoo import api as api, fields, models\n{class}{MULTI}");
        let both = format!("from odoo import api as a\n{MODEL}{MULTI}");
        let noted = format!("from odoo import (\n    api,  # decorators\n    fields,\n    models,\n)\n{class}{MULTI}");
        let noted_last =
            format!("from odoo import (\n    fields,\n    models,\n    api,  # decorators\n)\n{class}{MULTI}");
        let headed =
            format!("from odoo import (\n    # decorators\n    api,\n    fields,\n    models,\n)\n{class}{MULTI}");
        let headed_inner =
            format!("from odoo import (\n    fields,\n    # decorators\n    api,\n    models,\n)\n{class}{MULTI}");
        let headed_last =
            format!("from odoo import (\n    fields,\n    models,\n    # decorators\n    api,\n)\n{class}{MULTI}");
        let noqa_last = format!("from odoo import fields, models, api  # noqa: F401\n{class}{MULTI}");
        let annotated = "\n    def g(self) -> \"api.Environment\":\n        pass\n";
        let evaluated = "\n    def g(self):\n        return eval('api.Environment')\n";
        for src in [
            format!("{MODEL}{MULTI}\n    @api.depends('name')\n    def g(self):\n        pass\n"),
            format!("{MODEL}{MULTI}{env}"),
            format!("{MODEL}{MULTI}{one}"),
            format!("{MODEL}{MULTI}{param}"),
            all,
            renamed,
            both,
            noted,
            noted_last,
            headed,
            headed_inner,
            headed_last,
            noqa_last,
            format!("{MODEL}{MULTI}{annotated}"),
            format!("{MODEL}{MULTI}{evaluated}"),
        ] {
            let (out, _) = fixed(&src, "13.0", "OD107");
            let import = &src[..src.find("\n\n\nclass").unwrap()];
            assert!(out.starts_with(import) && !out.contains("@api.multi\n"), "{out}");
        }
    }

    #[test]
    fn api_multi_before_a_comment_leaves_the_comment() {
        let src = format!("{MODEL}\n    @api.multi  # batch\n    def f(self):\n        pass\n");
        let unused = MODEL.replace("api, ", "");
        assert_eq!(
            rewrites(&src, "13.0", "OD107"),
            format!("{unused}\n    # batch\n    def f(self):\n        pass\n")
        );
        let noqa = src.replace("# batch", "# noqa");
        assert_eq!(
            rewrites(&noqa, "13.0", "OD107"),
            format!("{unused}\n    def f(self):\n        pass\n")
        );
    }

    #[test]
    fn api_one_stays_with_or_without_a_comment() {
        unfixed(
            &format!("{MODEL}\n    @api.one\n    def f(self):\n        pass\n"),
            "13.0",
            "OD107",
        );
        unfixed(
            &format!("{MODEL}\n    @api.one  # batch\n    def f(self):\n        pass\n"),
            "13.0",
            "OD107",
        );
    }

    #[test]
    fn group_operator_becomes_aggregator() {
        let src = format!("{MODEL}\n    x = fields.Float(\n        group_operator = 'avg',\n    )\n");
        let out = rewrites(&src, "18.0", "OD108");
        assert!(out.contains("        aggregator = 'avg',\n"), "{out}");
    }

    #[test]
    fn group_operator_beside_an_aggregator_stays() {
        unfixed(
            &format!("{MODEL}\n    x = fields.Float(group_operator='avg', aggregator='sum')\n"),
            "18.0",
            "OD108",
        );
        unfixed(
            &format!("{MODEL}\n    x = fields.Float(group_operator='avg', **OPTS)\n"),
            "18.0",
            "OD108",
        );
    }

    #[test]
    fn private_env_shortcuts_read_on_a_model_go_through_env() {
        let src = format!(
            "{MODEL}\n    def f(self):\n        self._cr.execute('SELECT 1')\n        \
             return self._context.get('lang'), self._uid\n"
        );
        let out = rewrites(&src, "19.0", "OD109");
        assert!(
            out.contains(
                "self.env.cr.execute('SELECT 1')\n        return self.env.context.get('lang'), self.env.uid\n"
            ),
            "{out}"
        );
    }

    #[test]
    fn a_private_env_shortcut_written_on_a_model_stays() {
        unfixed(
            &format!("{MODEL}\n    def f(self):\n        self._context = {{}}\n"),
            "19.0",
            "OD109",
        );
    }

    #[test]
    fn a_private_env_shortcut_is_reported_only_inside_a_model_class() {
        let od109 = |src: &str| {
            codes(src, Series::parse("19.0"))
                .into_iter()
                .filter(|c| *c == "OD109")
                .count()
        };
        assert_eq!(
            od109("class Helper:\n    def f(self):\n        self._cr.execute('SELECT 1')\n"),
            0
        );
        assert_eq!(od109("def f(self):\n    return self._uid\n"), 0);
        let nested = format!("{MODEL}\n    class Helper:\n        def f(self):\n            return self._context\n");
        assert_eq!(od109(&nested), 0, "{nested}");
        let inner =
            format!("{MODEL}\n    def f(self):\n        def g():\n            return self._uid\n        return g()\n");
        assert_eq!(od109(&inner), 1, "{inner}");
    }

    #[test]
    fn a_private_env_shortcut_on_an_imported_base_is_left_to_the_index() {
        let read = "from .a import A\n\n\nclass B(A):\n    def f(self):\n        return self._cr\n";
        let facts = analyze(read, Series::parse("19.0"));
        assert!(facts.diags.iter().all(|d| d.code != "OD109"), "{read}");
        let [(bases, diag)] = &facts.imported_base_shortcuts[..] else {
            panic!("one deferred OD109 in {read}");
        };
        let imported = BaseSource::Imported {
            level: 1,
            path: "a.A".to_owned(),
        };
        assert_eq!(bases, &[imported]);
        let fix = diag.fix.as_ref().expect("a fix");
        let (out, _) = fix::apply(read.as_bytes(), &[fix]);
        assert!(String::from_utf8(out).unwrap().ends_with("return self.env.cr\n"));
        let write = "from .a import A\n\n\nclass B(A):\n    def f(self):\n        self._context = {}\n";
        let facts = analyze(write, Series::parse("19.0"));
        let fixes: Vec<_> = facts
            .imported_base_shortcuts
            .iter()
            .map(|(_, d)| d.fix.is_some())
            .collect();
        assert_eq!(fixes, [false], "{write}");
    }

    #[test]
    fn a_private_env_shortcut_on_a_nested_or_local_plain_base_is_not_left_to_the_index() {
        let nested = format!(
            "from .a import A\n\n\n{MODEL}\n    class Helper(A):\n        def f(self):\n            return self._cr\n"
        );
        let local = "class Plain:\n    pass\n\n\nclass B(Plain):\n    def f(self):\n        return self._cr\n";
        for src in [nested.as_str(), local] {
            let facts = analyze(src, Series::parse("19.0"));
            assert!(facts.imported_base_shortcuts.is_empty(), "{src}");
            assert!(facts.diags.iter().all(|d| d.code != "OD109"), "{src}");
        }
    }

    #[test]
    fn a_private_env_shortcut_in_a_class_that_names_its_model_on_an_imported_base_is_reported_once() {
        let src =
            "from .a import A\n\n\nclass B(A):\n    _inherit = 'x'\n\n    def f(self):\n        return self._cr\n";
        let facts = analyze(src, Series::parse("19.0"));
        assert!(facts.imported_base_shortcuts.is_empty(), "{src}");
        assert_eq!(facts.diags.iter().filter(|d| d.code == "OD109").count(), 1, "{src}");
    }

    #[test]
    fn a_private_env_shortcut_on_a_model_with_no_named_model_goes_through_env() {
        for body in [
            "_inherit = INHERIT",
            "_register = False",
            "_name = PREFIX + '.x'",
            "if PREFIX:\n        _name = 'x.y'",
        ] {
            let src = format!(
                "from odoo import models\n\n\nclass X(models.Model):\n    {body}\n\n    \
                 def f(self):\n        return self._uid\n"
            );
            assert!(
                rewrites(&src, "19.0", "OD109").contains("return self.env.uid\n"),
                "{src}"
            );
        }
    }

    #[test]
    fn sudo_given_a_user_becomes_with_user() {
        let src = format!("{MODEL}\n    def f(self, user):\n        return self.sudo(user).name\n");
        let out = rewrites(&src, "saas~12.5", "OD125");
        assert!(out.contains("return self.with_user(user).name\n"), "{out}");
        rewrites(&src, "saas~15.3", "OD126");
    }

    #[test]
    fn sudo_given_the_user_and_unpacked_arguments_becomes_with_user() {
        for args in ["user, **opts", "user, *rest", "user, *rest, **opts"] {
            let src = format!("{MODEL}\n    def f(self, user):\n        return self.sudo({args}).name\n");
            let out = rewrites(&src, "saas~12.5", "OD125");
            assert!(out.contains(&format!("return self.with_user({args}).name\n")), "{out}");
        }
    }

    #[test]
    fn sudo_given_more_than_the_user_stays() {
        for args in ["user, True", "user, flag=True", "user, True, **opts"] {
            unfixed(
                &format!("{MODEL}\n    def f(self, user):\n        return self.sudo({args}).name\n"),
                "saas~12.5",
                "OD125",
            );
        }
    }

    #[test]
    fn sudo_forwarded_by_an_override_of_sudo_stays() {
        for call in ["super().sudo(user, *args, **kwargs)", "super().sudo(user)"] {
            unfixed(
                &format!("{MODEL}\n    def sudo(self, user=SUPERUSER_ID, *args, **kwargs):\n        return {call}\n"),
                "saas~12.5",
                "OD125",
            );
        }
    }

    #[test]
    fn sudo_in_a_function_named_sudo_outside_a_class_becomes_with_user() {
        let src = "def sudo(records, user):\n    return records.sudo(user)\n";
        let out = rewrites(src, "saas~12.5", "OD125");
        assert!(out.ends_with("return records.with_user(user)\n"), "{out}");
    }

    /// `MODEL` with a method `f` whose body is `body`.
    fn method(body: &str) -> String {
        format!("{MODEL}\n    def f(self, records, names, flag, specs):\n        {body}\n")
    }

    /// `body` of `method` as `rewrites` leaves it.
    fn rewritten(body: &str, series: &str, code: &str) -> String {
        let out = rewrites(&method(body), series, code);
        out[method("").len() - 1..].trim_end().to_owned()
    }

    #[test]
    fn a_cache_method_becomes_the_one_its_arguments_pick() {
        let cases = [
            ("self.flush()", "self.env.flush_all()"),
            ("self.flush(['name'])", "self.flush_model(['name'])"),
            ("self.flush(fnames=('name',))", "self.flush_model(fnames=('name',))"),
            ("self.invalidate_cache()", "self.env.invalidate_all()"),
            ("self.invalidate_cache(['name'])", "self.invalidate_model(['name'])"),
            (
                "self.env['res.partner'].invalidate_cache(fnames=[])",
                "self.env['res.partner'].invalidate_model(fnames=[])",
            ),
            ("self.refresh()", "self.env.invalidate_all()"),
        ];
        for (series, code) in [("16.0", "OD125"), ("17.0", "OD126")] {
            for (call, fixed) in cases {
                assert_eq!(rewritten(call, series, code), fixed, "{call} on {series}");
            }
        }
        assert_eq!(
            rewritten("self.refresh()", "saas~15.2", "OD125"),
            "self.invalidate_cache()"
        );
    }

    #[test]
    fn a_cache_method_whose_arguments_may_name_records_or_none_stays() {
        for call in [
            "self.flush(names)",
            "self.flush(['name'], records)",
            "self.flush(fnames=['name'], records=records)",
            "self.flush(None)",
            "self.flush(*names)",
            "self.invalidate_cache(ids=[1])",
            "self.invalidate_cache(['name'], [1])",
            "self.refresh(names)",
            "self.recompute()",
        ] {
            unfixed(&method(call), "16.0", "OD125");
        }
    }

    #[test]
    fn a_method_renamed_on_super_stays() {
        for (call, series) in [
            ("super().check_access_rule('read')", "20.0"),
            ("super().check_access_rights('read')", "20.0"),
            ("super(X, self).user_has_groups('base.group_user')", "18.0"),
        ] {
            unfixed(&method(call), series, "OD126");
        }
    }

    #[test]
    fn a_method_renamed_that_a_class_of_the_file_binds_stays_on_any_receiver() {
        let calls = [
            ("flush", "()", "17.0"),
            ("invalidate_cache", "(['name'])", "17.0"),
            ("refresh", "()", "17.0"),
            ("check_access_rule", "('read')", "20.0"),
            ("check_access_rights", "('read', False)", "20.0"),
            ("user_has_groups", "('base.group_user')", "18.0"),
        ];
        for (name, args, series) in calls {
            let receivers = [
                "self",
                "self.sudo()",
                "self.browse(names)",
                "self[0]",
                "self.env[self._name]",
                "self.env['res.users']",
            ];
            let lines: Vec<String> = receivers.iter().map(|r| format!("{r}.{name}{args}")).collect();
            let body = format!(
                "for rec in self:\n            rec.{name}{args}\n        {}",
                lines.join("\n        ")
            );
            let overrides = [
                format!("\n    def {name}(self, *args):\n        return super().{name}(*args)\n"),
                format!("\n    def {name}(self, *args):\n        return records\n"),
                format!("\n\nclass Mixin:\n    def {name}(self, *args):\n        return None\n"),
                format!("\n\nclass Mixin:\n    if records:\n        {name} = len\n"),
            ];
            for over in overrides {
                let src = format!("{}{over}", method(&body));
                assert_eq!(fixed(&src, series, "OD126").0, src, "{name} beside {over}");
            }
        }
    }

    #[test]
    fn a_method_renamed_that_the_file_binds_in_a_class_or_as_an_attribute_stays() {
        for binding in [
            "\n\nclass Mixin:\n    from helpers import flush\n",
            "\n\nclass Mixin:\n    flush, other = len, len\n",
            "\n\nclass Mixin:\n    [*flush] = [len]\n",
            "\n\nclass Mixin:\n    flush: object = len\n",
            "\n\nclass Mixin:\n    class flush:\n        pass\n",
            "\n\nclass Mixin:\n    for flush in [len]:\n        pass\n",
            "\n\nclass Mixin:\n    with records as flush:\n        pass\n",
            "\n\nclass Mixin:\n    if records:\n        try:\n            pass\n        except Exception as flush:\n            pass\n",
            "\n\nclass Mixin:\n    (flush := len)\n",
            "\n\nmodels.BaseModel.flush = len\n",
            "\n\ndef patch():\n    models.BaseModel.flush, other = len, len\n",
            "\n\nsetattr(models.BaseModel, 'flush', len)\n",
            "\n\nfor name in ('flush', 'refresh'):\n    setattr(models.BaseModel, name, len)\n",
            "\n\nsetattr(*patch)\n",
        ] {
            let src = format!("{}{binding}", method("self.flush()"));
            assert_eq!(fixed(&src, "17.0", "OD126").0, src, "{binding}");
        }
        let built = "for name in ('refresh', 'flush_all'):\n    setattr(models.BaseModel, name, len)\n";
        assert_eq!(analyze(built, None).renamed_definitions, ["refresh"]);
    }

    #[test]
    fn spelled_renames_are_the_renamed_methods_a_text_spells_whole() {
        let text = "x.flush()\ndef refresh(self):\n# check_access_rules flush_all _invalidate_cache é";
        assert_eq!(spelled_renames(text), ["flush", "refresh"]);
    }

    #[test]
    fn a_method_renamed_that_the_file_binds_outside_a_class_or_its_attributes_is_fixed() {
        for binding in [
            "\n\ndef flush():\n    pass\n",
            "\n\nflush = len\n",
            "\n\nclass Mixin:\n    def g(self, records):\n        flush = records.flush\n        return flush\n",
        ] {
            let src = format!("{}{binding}", method("self.flush()"));
            assert!(
                rewrites(&src, "17.0", "OD126").contains("self.env.flush_all()"),
                "{binding}"
            );
        }
    }

    #[test]
    fn user_has_groups_becomes_has_groups_of_the_user() {
        let fixed = rewritten("return self.user_has_groups('base.group_user')", "18.0", "OD126");
        assert_eq!(fixed, "return self.env.user.has_groups('base.group_user')");
        for args in ["groups='base.group_user'", "*specs", "'base.group_user', names"] {
            unfixed(&method(&format!("self.user_has_groups({args})")), "18.0", "OD126");
        }
    }

    #[test]
    fn an_access_check_becomes_check_access_or_has_access() {
        let cases = [
            ("self.check_access_rule('write')", "self.check_access('write')"),
            (
                "records.check_access_rights('read')",
                "records.browse().check_access('read')",
            ),
            (
                "self.check_access_rights(operation='read')",
                "self.browse().check_access(operation='read')",
            ),
            (
                "self.check_access_rights('read', True)",
                "self.browse().check_access('read')",
            ),
            (
                "self.check_access_rights('read', False)",
                "self.browse().has_access('read')",
            ),
            (
                "self.check_access_rights('read', raise_exception=False)",
                "self.browse().has_access('read')",
            ),
            (
                "self.check_access_rights('read', raise_exception=(False))",
                "self.browse().has_access('read')",
            ),
            (
                "self.check_access_rights(raise_exception=True, operation='read')",
                "self.browse().check_access(operation='read')",
            ),
            (
                "self.check_access_rights(\n            'read',\n            raise_exception=False,\n        )",
                "self.browse().has_access(\n            'read',\n        )",
            ),
        ];
        for (series, code) in [("18.0", "OD125"), ("20.0", "OD126")] {
            for (call, fixed) in cases {
                assert_eq!(rewritten(call, series, code), fixed, "{call} on {series}");
            }
        }
    }

    #[test]
    fn the_access_rights_fix_leaves_a_route_returning_records_it_does_not_check_reported() {
        for (check, fixed_check) in [
            (
                "order.check_access_rights('read')",
                "order.browse().check_access('read')",
            ),
            (
                "if not order.check_access_rights('read', False):\n            raise NotFound()",
                "if not order.browse().has_access('read'):\n            raise NotFound()",
            ),
        ] {
            let src = format!(
                "from odoo import http\nfrom odoo.http import request\n\n\nclass C(http.Controller):\n    @http.route('/o', auth='user')\n    def o(self, order_id):\n        order = request.env['sale.order'].browse(order_id)\n        {check}\n        return order.sudo()\n"
            );
            let out = rewrites(&src, "18.0", "OD125");
            assert_eq!(out, src.replace(check, fixed_check));
            for text in [&src, &out] {
                let facts = analyze(text, Series::parse("18.0"));
                assert!(facts.diags.iter().any(|d| d.code == "OD716"), "{text}");
            }
        }
    }

    #[test]
    fn an_access_check_whose_flag_is_unknown_or_beside_a_comment_or_other_arguments_stays() {
        for args in [
            "'read', raise_exception=flag",
            "'read', flag",
            "'read', 0",
            "'read', (False)",
            "'read', False  # keep\n",
            "'read', raise_exception=False  # keep\n",
            "'read', raise_exception=(  # keep\n    False)",
            "'read', foo=1",
            "*names",
            "'read', **specs",
            "'read', False, raise_exception=False",
        ] {
            unfixed(&method(&format!("self.check_access_rights({args})")), "18.0", "OD125");
        }
    }

    #[test]
    fn message_post_given_subtype_becomes_subtype_xmlid() {
        let cases = [
            ("subtype='mt_note'", "subtype_xmlid='mail.mt_note'"),
            (
                "body=names, subtype=\"mt_comment\"",
                "body=names, subtype_xmlid=\"mail.mt_comment\"",
            ),
            ("subtype='sale.mt_order'", "subtype_xmlid='sale.mt_order'"),
            ("subtype=u'sale.' 'mt_order'", "subtype_xmlid=u'sale.' 'mt_order'"),
        ];
        for (args, fixed) in cases {
            let out = rewritten(&format!("self.message_post({args})"), "14.0", "OD126");
            assert_eq!(out, format!("self.message_post({fixed})"), "{args}");
        }
    }

    #[test]
    fn message_post_given_subtype_beside_another_subtype_or_an_unknown_value_stays() {
        for args in [
            "subtype=names",
            "subtype='mt_note', subtype_id=1",
            "subtype='mt_note', subtype_xmlid='mail.mt_note'",
            "subtype='mt_note', **specs",
            "names, subtype='mt_note'",
            "subtype=''",
            "subtype=u'mt_note'",
            "subtype='mt_' 'note'",
            "subtype='''mt_note'''",
            "subtype='mt\\x5fnote'",
        ] {
            unfixed(&method(&format!("self.message_post({args})")), "14.0", "OD126");
        }
    }

    /// A controller whose route passes `options`.
    fn json_route(options: &str) -> String {
        format!(
            "from odoo import http\n\n\nclass C(http.Controller):\n    @http.route('/a', {options})\n    def f(self):\n        pass\n"
        )
    }

    #[test]
    fn a_json_route_becomes_jsonrpc_in_the_same_quote() {
        for series in ["saas~18.1", "20.0"] {
            for (kind, fixed) in [("'json'", "'jsonrpc'"), ("\"json\"", "\"jsonrpc\"")] {
                let out = rewrites(&json_route(&format!("type={kind}, auth='user'")), series, "OD125");
                assert_eq!(
                    out,
                    json_route(&format!("type={fixed}, auth='user'")),
                    "{kind} on {series}"
                );
            }
        }
        for kind in ["u'json'", "'js' 'on'", "'''json'''", "'js\\x6fn'"] {
            unfixed(&json_route(&format!("type={kind}")), "20.0", "OD125");
        }
    }

    /// A new model, whose fields no other class may define, which the `track_visibility` fix needs.
    const NEW_MODEL: &str = "from odoo import api, fields, models\n\n\nclass X(models.Model):\n    _name = 'x.y'\n";

    #[test]
    fn track_visibility_becomes_tracking() {
        let src = format!("{NEW_MODEL}\n    x = fields.Char(track_visibility=\"onchange\", index=True)\n");
        let out = rewrites(&src, "saas~13.4", "OD125");
        assert!(out.contains("fields.Char(tracking=True, index=True)\n"), "{out}");
        assert_eq!(rewrites(&src, "saas~18.1", "OD125"), out);
        for value in ["True", "1", "2.5", "b'x'", "('onchange')"] {
            assert_eq!(
                field_fixed(&format!("track_visibility={value}")),
                "\n    x = fields.Char(tracking=True)\n",
                "{value}"
            );
        }
    }

    /// The field `x` of `NEW_MODEL` with `track_visibility=` fixed as OD125 on saas~13.4.
    fn field_fixed(options: &str) -> String {
        let src = format!("{NEW_MODEL}\n    x = fields.Char({options})\n");
        let out = rewrites(&src, "saas~13.4", "OD125");
        out[NEW_MODEL.len()..].to_owned()
    }

    #[test]
    fn a_falsy_track_visibility_is_removed() {
        for value in ["False", "None", "''", "0", "0.0", "b''", "(False)"] {
            assert_eq!(
                field_fixed(&format!("'X', track_visibility={value}, index=True")),
                "\n    x = fields.Char('X', index=True)\n",
                "{value}"
            );
        }
        assert_eq!(field_fixed("track_visibility=False"), "\n    x = fields.Char()\n");
        assert_eq!(field_fixed("track_visibility=False, "), "\n    x = fields.Char()\n");
        assert_eq!(
            field_fixed("\n        'X',\n        track_visibility=False,\n    "),
            "\n    x = fields.Char(\n        'X',\n    )\n"
        );
        assert_eq!(
            field_fixed("\n        track_visibility=False,\n        index=True,\n    "),
            "\n    x = fields.Char(\n        index=True,\n    )\n"
        );
        assert_eq!(
            field_fixed("'X', track_visibility='', tracking=LEVEL"),
            "\n    x = fields.Char('X', tracking=LEVEL)\n"
        );
    }

    #[test]
    fn track_visibility_of_an_unknown_value_becomes_its_truth() {
        for (options, fixed) in [
            ("track_visibility=MODE", "tracking=bool(MODE)"),
            ("track_visibility = (a or b)", "tracking = (bool(a or b))"),
            ("track_visibility=(on := f())", "tracking=(bool(on := f()))"),
        ] {
            assert_eq!(
                field_fixed(options),
                format!("\n    x = fields.Char({fixed})\n"),
                "{options}"
            );
        }
    }

    #[test]
    fn track_visibility_beside_a_truthy_tracking_is_removed() {
        for (options, kept) in [
            ("track_visibility='always', tracking=True", "tracking=True"),
            ("track_visibility=MODE, tracking=10", "tracking=10"),
            ("tracking=True, track_visibility=True", "tracking=True"),
            (
                "tracking=2, track_visibility='onchange', track_sequence=3",
                "tracking=2, track_sequence=3",
            ),
        ] {
            assert_eq!(
                field_fixed(options),
                format!("\n    x = fields.Char({kept})\n"),
                "{options}"
            );
        }
        assert_eq!(
            field_fixed("track_visibility=False, tracking=True"),
            "\n    x = fields.Char(tracking=True)\n"
        );
        // The `tracking=` of the call tracks the field whatever `track_visibility` it inherits.
        for (options, kept) in [
            ("track_visibility='always', tracking=True", "tracking=True"),
            ("track_visibility=MODE, tracking=3", "tracking=3"),
        ] {
            let src = format!("{MODEL}\n    x = fields.Char({options})\n");
            let out = rewrites(&src, "saas~13.4", "OD125");
            assert!(out.ends_with(&format!("fields.Char({kept})\n")), "{out}");
        }
    }

    #[test]
    fn track_visibility_whose_rewrite_would_change_tracking_stays() {
        for option in [
            "track_visibility='always', tracking=False",
            "track_visibility='always', tracking=0",
            "track_visibility='always', tracking=LEVEL",
            "track_visibility='always', track_sequence=2",
            "track_visibility=MODE, track_sequence=2",
            "track_visibility='always', **OPTS",
            "track_visibility=False, **OPTS",
            "track_visibility=get(), tracking=True",
            "track_visibility=(yield v)",
            "track_visibility=(yield from v)",
            "track_visibility=(\n        # off\n        False\n    )",
            "track_visibility=(  # chatter\n        'onchange'\n    )",
            "track_visibility=(False  # off\n    )",
            "'X',\n        # off\n        track_visibility=False,\n    ",
            "\n        track_visibility=False,  # off\n        index=True,\n    ",
            "track_visibility=('al'  # on\n        'ways'), tracking=True",
            "track_visibility='al'  # on\n        'ways', tracking=True",
        ] {
            unfixed(
                &format!("{NEW_MODEL}\n    x = fields.Char({option})\n"),
                "saas~13.4",
                "OD125",
            );
        }
        let field = "\n    x = fields.Char(track_visibility=MODE)\n";
        for src in [
            format!("{NEW_MODEL}\n    bool = fields.Boolean(){field}"),
            format!("{NEW_MODEL}\n    if FLAG:\n        from flags import bool\n{field}"),
            format!("{NEW_MODEL}\n    for bool in FLAGS:\n        pass\n{field}"),
            format!("def bool(value):\n    return value\n\n\n{NEW_MODEL}{field}"),
            format!("from flags import *\n{NEW_MODEL}{field}"),
            format!("def f():\n    global bool\n    bool = int\n\n\n{NEW_MODEL}{field}"),
            format!("if (bool := FLAG):\n    pass\n{NEW_MODEL}{field}"),
            format!("{NEW_MODEL}\n    flag = (bool := FLAG){field}"),
            format!("globals()['bool'] = int\n{NEW_MODEL}{field}"),
            format!(
                "def make(bool):\n    {}",
                format!("{NEW_MODEL}{field}").replace('\n', "\n    ")
            ),
            format!("{NEW_MODEL}{field}\n\nclass Y(models.Model):\n    _name = 'y'\n    bool = fields.Boolean()\n"),
        ] {
            unfixed(&src, "saas~13.4", "OD125");
        }
    }

    #[test]
    fn track_visibility_of_a_field_the_class_may_redefine_stays() {
        let options = [
            "track_visibility='onchange'",
            "track_visibility=True",
            "track_visibility=1",
            "track_visibility=SHOW",
            "track_visibility=False",
            "'X', track_visibility='', tracking=LEVEL",
            "track_visibility=False, tracking=False",
            // A later definition with `tracking=False` would bring back an earlier visibility.
            "track_visibility=False, tracking=True",
            "track_visibility=None, tracking=3",
        ];
        let named = "from odoo import fields, models\n\n\nclass X(models.Model):\n    _name = 'x.y'\n";
        for class in [
            MODEL.to_owned(),
            format!("{named}    _inherit = ['mail.thread']\n"),
            format!("{named}    if FLAG:\n        _inherit = 'x.z'\n"),
            format!("{named}    for _inherit in [['x.z']]:\n        pass\n"),
            named.replace("(models.Model)", "(Base, models.Model)"),
            named.replace("(models.Model)", "(Base)"),
            named.replace("    _name = 'x.y'\n", "    _description = 'X'\n"),
            format!("{named}    _register = False\n"),
        ] {
            for option in options {
                unfixed(
                    &format!("{class}\n    x = fields.Char({option})\n"),
                    "saas~13.4",
                    "OD125",
                );
            }
        }
    }

    #[test]
    fn track_visibility_of_a_class_that_is_a_base_stays() {
        let child = "\n\nclass P(M, models.Model):\n    _inherit = 'sale.order'\n";
        for parent in [
            "class M:\n    _name = 'x.m'\n",
            "class M(models.AbstractModel):\n    _name = 'x.m'\n",
            "class M(models.Model):\n    _name = 'x.m'\n",
        ] {
            for value in ["SHOW", "False"] {
                let field = format!("    user_id = fields.Many2one(track_visibility={value})\n");
                let src = format!("from odoo import fields, models\n\n\n{parent}{field}{child}");
                unfixed(&src, "saas~13.4", "OD125");
                unfixed(&src.replace("class P(M, ", "class P(lib.M, "), "saas~13.4", "OD125");
            }
        }
        // A model that another one extends by `_inherit` alone keeps its fix.
        let src = format!(
            "{NEW_MODEL}\n    x = fields.Char(track_visibility='onchange')\n\n\nclass Y(models.Model):\n    _inherit = 'x.y'\n"
        );
        let out = rewrites(&src, "saas~13.4", "OD125");
        assert!(out.contains("x = fields.Char(tracking=True)\n"), "{out}");
    }

    #[test]
    fn track_visibility_of_a_related_field_is_only_removed() {
        // The field copies the `tracking` of its target while it passes none.
        for option in [
            "track_visibility='onchange'",
            "track_visibility=True",
            "track_visibility=SHOW",
        ] {
            unfixed(
                &format!("{NEW_MODEL}\n    x = fields.Char(related='y_id.x', {option})\n"),
                "saas~13.4",
                "OD125",
            );
        }
        assert_eq!(
            field_fixed("related='y_id.x', track_visibility=False"),
            "\n    x = fields.Char(related='y_id.x')\n"
        );
    }

    #[test]
    fn a_track_visibility_removal_and_a_group_operator_rename_apply_together() {
        for options in [
            "group_operator='avg', track_visibility=False",
            "track_visibility=False, group_operator='avg'",
        ] {
            let src = format!("{NEW_MODEL}\n    x = fields.Float({options})\n");
            let series = Series::parse("saas~17.2");
            let facts = analyze(&src, series);
            let fixes: Vec<&Fix> = facts.diags.iter().filter_map(|d| d.fix.as_ref()).collect();
            let (out, outcomes) = fix::apply(src.as_bytes(), &fixes);
            assert_eq!(outcomes, [fix::Outcome::Applied; 2], "{options}");
            let out = String::from_utf8(out).unwrap();
            assert!(out.ends_with("x = fields.Float(aggregator='avg')\n"), "{out}");
            let again = analyze(&out, series);
            let left = |code: &str| again.diags.iter().any(|d| d.code == code);
            assert!(!left("OD108") && !left("OD125") && !left("OD000"), "{out}");
        }
    }

    /// Passes with no guard, because `unread_facts` reads only the attributes that name models and
    /// none of them carries a fix; it pins that invariant for a reader that would read more.
    #[test]
    fn a_file_that_does_not_parse_has_no_fix() {
        let src = format!("{MODEL}\n    x = fields.Float(group_operator='avg')\n    def (\n");
        let facts = analyze(&src, Series::parse("18.0"));
        assert!(facts.diags.iter().any(|d| d.code == "OD000"));
        assert!(facts.diags.iter().all(|d| d.fix.is_none()));
    }
}
