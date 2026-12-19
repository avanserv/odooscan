use std::ops::Range;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use roxmltree::{Attribute, Document, Error, ExpandedName, Node, ParsingOptions, TextPos};

use crate::checks::CHILD_ACTION_MODEL;
use crate::domain;
use crate::facts::{
    AccessRow, ActionFact, ActionValue, ArchAnchor, ArchButton, ArchDomain, ArchElement, ArchEmptied, ArchField,
    ArchGivenName, ArchModifier, ArchSubview, ArchValued, ArchWidget, BOM, BoxPlace, Chatter, DataFacts, DefaultFact,
    DeleteFact, DomainFact, Enclosing, Escape, FieldWrite, Flag, FunctionCall, KanbanBox, Lines, Many2oneValue, Perms,
    Pos, RawDiag, RecordFact, RecordWrite, ReportFact, RowsClear, RuleFact, RuleGroups, ServerFact, Spanned, ViewFact,
    WrittenValue, XmlDef, XmlRef,
};
use crate::fix::{Edit, Fix};
use crate::index::normal_parts;
use crate::manifest::{AssetEntry, Directive};
use crate::modifier;
use crate::record_eval;
use crate::series::Series;
use crate::server_code;

/// A `False` second argument makes `ref()` return nothing for an unknown id instead of failing.
static EVAL_REF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\bref\(\s*['"]([\w.]+)['"]\s*(,\s*(?:raise_if_not_found\s*=\s*)?False\b)?"#).unwrap()
});
/// An `eval` that is one `ref()`, and so gives the record of that id.
static WHOLE_EVAL_REF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^\s*ref\(\s*['"]([\w.]+)['"]\s*\)\s*$"#).unwrap());
/// The ids `ir.model.data._update_xmlids` gives to records that Python expressions select.
static UPDATE_XMLID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"['"]xml_id['"]\s*:\s*['"]([\w.]+)['"]"#).unwrap());
/// A key of a context that gives a field its value on create.
static CONTEXT_DEFAULT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bdefault_(\w+)").unwrap());
/// The key of a context that makes Odoo take a view for a type by its id.
static CONTEXT_VIEW_REF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\w+)_view_ref\b").unwrap());
/// The node test of an xpath step on a field by its name.
static XPATH_FIELD_STEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"^field\[@name=['"](\w+)['"]\]$"#).unwrap());
/// An xpath ending on the step right under a field locates a subview of that field, by its tag or
/// by `*`, with the slashes before that step.
static XPATH_LAST_SUBVIEW: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"field\[@name=['"]\w+['"]\](/+)([\w-]+|\*)(\[[^\]]*\])*$"#).unwrap());
/// A step on a view tag other than through a field may land in the main view or in any subview.
static XPATH_AMBIGUOUS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|/)(list|tree|kanban|column|calendar)\b").unwrap());
/// An xpath ending on the `card` template of a kanban.
static XPATH_CARD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(^|/)[\w*-]+\[\s*@t-name\s*=\s*['"]card['"]\s*\](\[[^\]]*\])*$"#).unwrap());
/// An xpath ending on what holds the templates of a kanban.
static XPATH_TEMPLATES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|/)(templates|kanban)(\[[^\]]*\])*$").unwrap());
/// An xpath ending on a calendar step.
static XPATH_CALENDAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(^|/)calendar(\[[^\]]*\])*$").unwrap());
/// An xpath ending on a child step of a calendar step, beside which a spec adds children of the
/// calendar.
static XPATH_CALENDAR_CHILD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|/)calendar(\[[^\]]*\])*/[\w*-]+(\[[^\]]*\])*$").unwrap());
/// An xpath that names `tree` as a tag, in a step or an axis, rather than in an attribute or a string.
static XPATH_TREE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(^|[^\w.@'"-])tree($|[^\w.'"-])"#).unwrap());
/// A call to `name()` or `local-name()`. Beside the string `tree`, it may test an element's name in
/// any form, as `contains(local-name(), 'tree')` or `name(.) != 'tree'`, so the pair guards.
static XPATH_NAME_CALL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(local-)?name\s*\(").unwrap());
/// The quoted string `tree`, in either quote.
static XPATH_TREE_STRING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"'tree'|"tree""#).unwrap());

/// Path segment for an arch position whose model cannot be told without the parent view.
pub const UNKNOWN_CONTEXT: &str = "?";
/// Prefix of a path segment naming a `<field position="...">` locator rather than a subview.
pub const LOCATOR: char = '~';
/// An xpath step that names its element, as in `field[@name='x']` or `t[@t-call="x"]`.
const NAMED_STEP: &str = r#"([A-Za-z][\w-]*)\[@(name|id|t-call)=['"]([^'"]+)['"]\]"#;
/// Each named step of an xpath, as `NAMED_STEP` reads it.
static XPATH_NAMED_STEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(NAMED_STEP).unwrap());
/// An xpath of one named step anywhere, whose first match is the first such element in document
/// order.
static XPATH_ANYWHERE: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("^//{NAMED_STEP}$")).unwrap());
/// An xpath ending on a script step that names its file, the script a spec places others against.
static XPATH_SCRIPT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"script\[@src=(?:'([^']*)'|"([^"]*)")\]$"#).unwrap());
/// Attributes by which a spec names the element it locates.
const LOCATING_ATTRS: [&str; 3] = ["name", "id", "t-call"];
static ACTION_REF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"%\(([\w.]+)\)d").unwrap());

/// Output attributes an `<attribute>` spec may set, over which a renamed `t-out` would win.
const OUT_BESIDE_ESCAPE: [&str; 2] = ["t-esc", "t-field"];

/// Attributes that make the value of a `<field>` something other than its `eval` or its text.
const INDIRECT_VALUE: [&str; 4] = ["ref", "search", "file", "type"];

/// Tags under which a `<field>` opens a subview on the field's comodel.
const SUBVIEWS: &[&str] = &["list", "tree", "form", "kanban", "graph", "pivot", "calendar", "search"];

/// View types whose arch may hold `t-out`, on every series that OD325 runs on (18.0
/// `odoo/addons/base/models/ir_ui_view.py:1804-1805`, `addons/mail/models/ir_ui_view.py:10-11`,
/// `addons/web_hierarchy/models/ir_ui_view.py:28-29`, and `web_gantt` of Enterprise). saas~19.4
/// adds `card`, and 20.0 `calendar` and `map`.
pub const TEMPLATE_VIEWS: [&str; 4] = ["kanban", "activity", "gantt", "hierarchy"];

/// Attributes of a calendar whose value starts with a field the view loads, through 19.0. saas~19.1
/// drops `date_delay` (`40c75d3635b4`, 20.0 `odoo/addons/base/models/ir_ui_view.py:1943-1949`), so
/// a rule reading these fields from saas~19.1 must leave it out.
pub(crate) const CALENDAR_FIELD_ATTRS: [&str; 5] = ["date_start", "date_delay", "date_stop", "color", "all_day"];

/// Attributes Odoo reads as Python expressions on the records of an arch.
pub(crate) const MODIFIERS: [&str; 4] = ["column_invisible", "invisible", "readonly", "required"];

/// Tags a spec may locate in the main view or in the subview of any x2many field.
const AMBIGUOUS_SPECS: &[&str] = &["list", "tree", "kanban", "column", "calendar"];

/// The first series that loads a record nested in a one2many field (`2b80f3e5f1be`). Below it the
/// schema refuses the file, so Odoo creates no such record.
const NESTED_RECORDS: Series = Series { major: 15, minor: 1 };

/// The first series that takes a list with `multi_edit` as editable (`f974eeb1d2f0`; 18.0
/// `odoo/addons/base/models/ir_ui_view.py:1402-1403`). saas~15.4 reads `editable` alone.
const MULTI_EDIT: Series = Series { major: 16, minor: 0 };

const CRON: &str = "ir.cron";

/// The models with the `child_ids` of `ir.actions.server`: that one and those that delegate to it,
/// `base.automation` through saas~16.4 only (`0a744accc2aa`).
const SERVER_ACTIONS: [&str; 3] = ["ir.actions.server", CRON, "base.automation"];

/// What opens a CDATA section, which a text node's range starts on.
const CDATA: &str = "<![CDATA[";
/// What closes a CDATA section.
const CDATA_END: &str = "]]>";
/// The entities XML defines itself, each of one character. Any other comes from a DOCTYPE.
const PREDEFINED_ENTITIES: [&str; 5] = ["lt", "gt", "amp", "quot", "apos"];

/// The view type of a `<template>`.
pub const QWEB: &str = "qweb";

/// Arch roots that name no view type: QWeb's own, and those of inheriting specs.
const UNTYPED_ROOTS: &[&str] = &["t", "data", "xpath"];

/// Models whose `key` names a view. A `website.page` shares its key with the view it delegates to.
const KEYED_MODELS: &[&str] = &[
    "ir.ui.view",
    "theme.ir.ui.view",
    "website.page",
    "website.controller.page",
];

/// The facts of a data XML libxml2 stops reading at `pos`, as it is not UTF-8 and names no other
/// encoding.
pub fn undecoded(pos: Pos) -> DataFacts {
    let message = "the file is not UTF-8, and its declaration names no other encoding";
    DataFacts {
        diags: vec![RawDiag::new("OD000", pos, message)],
        unreadable: true,
        ..DataFacts::default()
    }
}

/// The facts of a data XML of a module of `series`, loaded by the Odoo of that series.
#[cfg(test)]
pub fn analyze(text: &str, series: Option<Series>) -> DataFacts {
    analyze_on(text, series, series)
}

/// The facts of a data XML of a module of `series`, reading the records nested in a field as the
/// Odoo of the series `database` loads them.
pub fn analyze_on(text: &str, series: Option<Series>, database: Option<Series>) -> DataFacts {
    let lines = Lines::new(text);
    let mut facts = DataFacts::default();
    if text.trim().is_empty() {
        return facts;
    }
    let parse = |text| {
        let opts = ParsingOptions {
            allow_dtd: true,
            ..ParsingOptions::default()
        };
        Document::parse_with_options(text, opts)
    };
    let doc = match parse(text) {
        Ok(doc) => doc,
        Err(e) => {
            facts.unreadable = true;
            // The parser counts a column for a byte order mark, in its message too.
            let e = match text.strip_prefix(BOM) {
                // Parsed alone, the rest would have this second mark skipped, which is the fault.
                Some(rest) if rest.starts_with(BOM) => Error::UnknownToken(TextPos::new(1, 1)),
                Some(rest) => parse(rest).err().unwrap_or(e),
                None => e,
            };
            let p = e.pos();
            facts.diags.push(RawDiag::new(
                "OD000",
                Pos {
                    line: p.row,
                    col: p.col,
                },
                e.to_string(),
            ));
            return facts;
        }
    };
    let root = doc.root_element();
    // Anything else, such as <templates> under static/, is an asset bundle template, not data.
    if matches!(root.tag_name().name(), "odoo" | "openerp" | "data") {
        facts.is_data = true;
        Walker {
            lines: &lines,
            series,
            database,
            facts: &mut facts,
            around: vec![],
            anchor: None,
        }
        .data(root);
    }
    facts
}

/// The XML id an element defines. Only `<template>` reads `t-name`, and `el.get('id', ...)` lets an
/// `id` win even when empty.
fn defined_id<'a>(node: Node<'a, '_>) -> Option<&'a str> {
    node.attribute("id")
        .or_else(|| node.attribute("t-name").filter(|_| node.has_tag_name("template")))
}

/// The fields Odoo writes from what a tag other than `<record>` spells out (18.0
/// `odoo/tools/convert.py:266-325`, `:456-570`, 20.0 `:296-354`, `:491-608`, and up to 16.0 the
/// `<report>` and `<act_window>` that `18446f23f11e` removes). The groups of these two and of a
/// `<menuitem>` are left out: the tag adds them to those the record has. The names of every series
/// stand together: where Odoo does not read an attribute, its schema refuses it or the model lacks
/// the field, so no record writes that field.
fn spelled_fields(node: Node) -> Vec<String> {
    let fields = match node.tag_name().name() {
        "menuitem" => menu_fields(node),
        "report" => set_fields(node, REPORT_ATTRS),
        "act_window" => window_fields(node),
        "template" => template_fields(node),
        "asset" => asset_fields(node),
        _ => vec![],
    };
    fields.into_iter().map(str::to_owned).collect()
}

/// Each attribute of a `<menuitem>` Odoo writes when it is set, with its field.
const MENU_ATTRS: &[(&str, &str)] = &[
    ("name", "name"),
    ("action", "action"),
    ("sequence", "sequence"),
    ("active", "active"),
    ("load_xmlid", "load_xmlid"),
];

/// Each attribute of a `<report>` Odoo writes when it is set, with its field.
const REPORT_ATTRS: &[(&str, &str)] = &[
    ("string", "name"),
    ("model", "model"),
    ("name", "report_name"),
    ("file", "report_file"),
    ("file", "report_rml"),
    ("rml", "report_rml"),
    ("xml", "report_xml"),
    ("xsl", "report_xsl"),
    ("sxw", "report_sxw_content"),
    ("report_type", "report_type"),
    ("print_report_name", "print_report_name"),
    ("paperformat", "paperformat_id"),
    ("multi", "multi"),
    ("usage", "usage"),
    ("auto", "auto"),
    ("header", "header"),
    ("parser", "parser"),
    ("attachment", "attachment"),
    ("attachment_use", "attachment_use"),
];

/// Each attribute of an `<act_window>` Odoo writes when it is set, with its field.
const WINDOW_ATTRS: &[(&str, &str)] = &[
    ("name", "name"),
    ("res_model", "res_model"),
    ("src_model", "src_model"),
    ("src_model", "binding_model_id"),
    ("binding_model", "binding_model_id"),
    ("view_id", "view_id"),
    ("view_mode", "view_mode"),
    ("view_type", "view_type"),
    ("domain", "domain"),
    ("context", "context"),
    ("target", "target"),
    ("usage", "usage"),
    ("limit", "limit"),
    ("multi", "multi"),
    ("auto_refresh", "auto_refresh"),
];

/// Each attribute of a `<template>` Odoo writes even when it is empty, as `inherit_id=""` for no
/// parent, with the field it is named after.
const TEMPLATE_ATTRS: [&str; 7] = [
    "name",
    "key",
    "priority",
    "inherit_id",
    "website_id",
    "track",
    "technical_usage",
];

/// The fields of `attrs` whose attribute `node` sets.
fn set_fields(node: Node, attrs: &[(&str, &'static str)]) -> Vec<&'static str> {
    let set = attrs.iter().filter(|(attr, _)| filled(node, attr));
    set.map(|(_, field)| *field).collect()
}

/// Whether Odoo writes the boolean `attr` of a `<template>` or an `<asset>`.
fn spells_boolean(node: Node, attr: &str) -> bool {
    matches!(node.attribute(attr), Some("True" | "False"))
}

fn menu_fields(node: Node) -> Vec<&'static str> {
    let mut fields = set_fields(node, MENU_ATTRS);
    let inside = node.parent_element().is_some_and(|p| p.has_tag_name("menuitem"));
    if inside || filled(node, "parent") {
        fields.push("parent_id");
    } else {
        fields.extend(set_fields(node, &[("web_icon", "web_icon")]));
    }
    fields
}

fn window_fields(node: Node) -> Vec<&'static str> {
    let mut fields = set_fields(node, WINDOW_ATTRS);
    if filled(node, "src_model") {
        fields.extend(set_fields(node, &[("key2", "binding_type")]));
    }
    if filled(node, "binding_model") {
        fields.extend(set_fields(node, &[("binding_type", "binding_type")]));
        fields.extend(node.attribute("binding_views").map(|_| "binding_view_types"));
    }
    fields
}

fn template_fields(node: Node) -> Vec<&'static str> {
    let mut fields = Vec::from_iter(TEMPLATE_ATTRS.into_iter().filter(|attr| node.has_attribute(*attr)));
    let booleans = ["active", "customize_show"].into_iter();
    fields.extend(booleans.filter(|attr| spells_boolean(node, attr)));
    let flags = [("primary", "mode"), ("page", "page")].into_iter();
    let raised = flags.filter(|(attr, _)| node.attribute(*attr) == Some("True"));
    fields.extend(raised.map(|(_, field)| field));
    fields.extend(set_fields(node, &[("groups", "groups_id"), ("groups", "group_ids")]));
    if spells_arch(node) {
        fields.push("arch");
    }
    fields
}

/// Whether a `<template>` gives its arch more than the root Odoo makes of the tag: content, or a
/// directive that root keeps.
fn spells_arch(node: Node) -> bool {
    let text = |n: Node| n.is_text() && n.text().is_some_and(|t| !t.trim().is_empty());
    let directive = |a: Attribute| a.name().starts_with("t-") && a.name() != "t-name";
    node.children().any(|n| n.is_element() || text(n)) || !lends_children(node) && node.attributes().any(directive)
}

fn asset_fields<'a>(node: Node<'a, '_>) -> Vec<&'a str> {
    let mut fields = Vec::from_iter(node.attribute("name").map(|_| "name"));
    if spells_boolean(node, "active") {
        fields.push("active");
    }
    for child in node.children() {
        match child.tag_name().name() {
            "bundle" => {
                fields.push("bundle");
                fields.extend(child.attribute("directive").map(|_| "directive"));
            }
            "path" => fields.push("path"),
            "field" => fields.extend(child.attribute("name")),
            _ => {}
        }
    }
    fields
}

struct Walker<'a> {
    lines: &'a Lines,
    series: Option<Series>,
    /// The series of the Odoo that loads the file, which a module may name an older one than.
    database: Option<Series>,
    facts: &'a mut DataFacts,
    /// The subviews around the arch position being walked, as `ArchModifier::subviews` says.
    around: Vec<ArchSubview>,
    /// The anchor of the spec whose content is being walked, as `ArchButton::anchor` says.
    anchor: Option<ArchAnchor>,
}

impl Walker<'_> {
    fn pos(&self, node: Node) -> Pos {
        self.lines.pos(node.range().start)
    }

    fn def(&mut self, node: Node, model: Option<&str>) {
        if let Some(id) = defined_id(node) {
            let pos = self.pos(node);
            let tag = node.tag_name().name();
            self.facts.defs.push(XmlDef {
                id: id.to_owned(),
                model: model.map(str::to_owned),
                pos,
                themed: matches!(tag, "template" | "asset"),
                assigned: false,
                nested: false,
                no_create: matches!(tag, "record" | "template") && no_create(node),
                spelled: spelled_fields(node),
            });
        }
    }

    fn reference(&mut self, id: &str, node: Node) {
        let pos = self.pos(node);
        self.facts.refs.push(XmlRef { id: id.to_owned(), pos });
    }

    fn groups(&mut self, node: Node) {
        if let Some(groups) = node.attribute("groups") {
            for g in groups
                .split(',')
                .map(|g| g.trim().trim_start_matches(['!', '-']))
                .filter(|g| !g.is_empty())
            {
                self.reference(g, node);
            }
        }
    }

    /// `ref()` calls inside eval attributes, anywhere under `node`. When `node` is a field, those
    /// in the fields of a record nested in it are left to `record`, which reads that record where
    /// the database may load it.
    fn eval_refs(&mut self, node: Node) {
        for n in node.descendants().filter(Node::is_element) {
            let Some(eval) = n.attribute("eval") else { continue };
            if n.ancestors().any(|a| nested_field(a, node)) {
                continue;
            }
            // `ref('module.' + name)` builds the id at runtime; the literal part is not an id.
            for cap in EVAL_REF
                .captures_iter(eval)
                .filter(|c| !c[1].ends_with('.') && c.get(2).is_none())
            {
                self.reference(&cap[1], n);
            }
        }
    }

    fn update_xmlids(&mut self, node: Node) {
        if node.attribute("model") != Some("ir.model.data") || node.attribute("name") != Some("_update_xmlids") {
            return;
        }
        let pos = self.pos(node);
        for eval in node.descendants().filter_map(|n| n.attribute("eval")) {
            for cap in UPDATE_XMLID.captures_iter(eval) {
                self.facts.defs.push(XmlDef {
                    id: cap[1].to_owned(),
                    model: None,
                    pos,
                    themed: false,
                    assigned: true,
                    nested: false,
                    no_create: false,
                    spelled: vec![],
                });
            }
        }
    }

    fn function_call(&mut self, node: Node) {
        if let (Some(model), Some(method)) = (node.attribute("model"), attr_value(node, "name", self.lines)) {
            self.facts.functions.push(FunctionCall {
                model: model.to_owned(),
                method,
            });
            if let Some(names) = default_of(node) {
                self.facts.defaults.push(DefaultFact {
                    pos: self.pos(node),
                    field: Many2oneValue::Unread,
                    names: Some((Some(names.0), names.1)),
                    empty: Some(false),
                    ..DefaultFact::default()
                });
            }
        }
    }

    fn data(&mut self, node: Node) {
        for child in node.children().filter(Node::is_element) {
            match child.tag_name().name() {
                "data" | "odoo" | "openerp" => self.data(child),
                "record" => self.record(child),
                "template" => {
                    self.def(child, Some("ir.ui.view"));
                    // Odoo reads an empty `inherit_id` as no parent.
                    if let Some(parent) = child.attribute("inherit_id").filter(|p| !p.is_empty()) {
                        self.reference(parent, child);
                    }
                    self.template(child);
                    self.groups(child);
                }
                "menuitem" => self.menuitem(child),
                "act_window" | "report" | "asset" => self.shorthand(child),
                "function" => {
                    self.update_xmlids(child);
                    self.eval_refs(child);
                    self.function_call(child);
                }
                "delete" => self.delete(child),
                _ => {}
            }
        }
    }

    /// Odoo skips an empty `id` or `search`, and fails on a `<delete>` without a model.
    fn delete(&mut self, node: Node) {
        let Some(model) = node.attribute("model") else { return };
        let given = |name: &str| node.attribute(name).filter(|v| !v.is_empty());
        self.facts.deletes.push(DeleteFact {
            model: model.to_owned(),
            id: given("id").map(str::to_owned),
            search: given("search").is_some(),
        });
    }

    /// The tags that stand for a record, with the id and the groups of one.
    fn shorthand(&mut self, node: Node) {
        let model = match node.tag_name().name() {
            "act_window" => "ir.actions.act_window",
            "report" => "ir.actions.report",
            _ => "ir.asset",
        };
        self.def(node, Some(model));
        self.groups(node);
        match node.tag_name().name() {
            "act_window" => self.act_window(node),
            "report" => self.report_tag(node),
            _ => {}
        }
    }

    /// A `<template>` is a QWeb view whose arch is its content.
    fn template(&mut self, node: Node) {
        let mut view = ViewFact {
            id: defined_id(node).map(str::to_owned),
            // Odoo reads an empty `inherit_id` as no parent.
            inherit: node
                .attribute("inherit_id")
                .filter(|p| !p.is_empty())
                .map(str::to_owned),
            has_arch: true,
            kind: Some(QWEB.to_owned()),
            // The loader writes `type` qweb on every template's record.
            written_type: Some(QWEB.to_owned()),
            ..ViewFact::default()
        };
        self.facts.view_keys.extend(node.attribute("key").map(str::to_owned));
        // The loader turns the `<template>` into the arch's root, which keeps its `t-call`, unless
        // it extends a parent: then the root lends only its children, as `lends_children` says.
        let extends = view.inherit.is_some();
        view.writes_mode = node.attribute("primary") == Some("True");
        view.writes_parent = node.has_attribute("inherit_id");
        view.primary = Some(!extends || view.writes_mode);
        view.calls
            .extend(node.descendants().filter_map(|n| t_call(n, self.lines)));
        if extends {
            extension_assets(node, &mut view.assets);
        } else {
            view.assets = match node.attribute("t-call") {
                Some(_) => asset_of(node).into_iter().collect(),
                None => rendered(node).into_iter().filter_map(asset_of).collect(),
            };
        }
        // That root is a `<t>` in the arch, and a spec can locate it by its call.
        if let Some(value) = node.attribute("t-call").filter(|_| !extends) {
            view.elements.push(ArchElement {
                tag: "t".to_owned(),
                attr: "t-call".to_owned(),
                value: value.to_owned(),
            });
        }
        for n in node
            .descendants()
            .skip(1)
            .filter(|n| n.is_element() && !lends_children(*n))
        {
            let pos = self.pos(n);
            arch_element(n, pos, &[], &mut view);
            old_outputs(n, pos, &mut view);
        }
        if !extends {
            old_outputs(node, self.pos(node), &mut view);
        }
        self.facts.views.push(view);
    }

    fn menuitem(&mut self, node: Node) {
        self.def(node, Some("ir.ui.menu"));
        for attr in ["parent", "action"] {
            if let Some(id) = node.attribute(attr) {
                self.reference(id, node);
            }
        }
        self.groups(node);
        for child in node.children().filter(|c| c.has_tag_name("menuitem")) {
            self.menuitem(child);
        }
    }

    fn record(&mut self, node: Node) {
        self.def(node, node.attribute("model"));
        let Some(model) = node.attribute("model") else { return };
        self.record_write(node, model);
        let mut record = RecordFact {
            model: Spanned {
                value: model.to_owned(),
                pos: self.pos(node),
            },
            fields: vec![],
            nested: vec![],
            csv: false,
        };
        let mut view = ViewFact {
            id: node.attribute("id").map(str::to_owned),
            ..ViewFact::default()
        };
        for field in node.children().filter(|c| c.has_tag_name("field")) {
            for nested in nested_records(field, self.database) {
                self.record(nested);
            }
            let Some(name) = field.attribute("name") else { continue };
            let pos = self.pos(field);
            record.fields.push(Spanned {
                value: name.to_owned(),
                pos,
            });
            self.record_field(field, name, model, &mut view);
        }
        if model == "ir.ui.view" {
            self.tree_type(node);
            view.primary = primary_view(node, self.lines);
            view.writes_mode = last_field_of(node, "mode").is_some();
            view.writes_parent = last_field_of(node, "inherit_id").is_some();
            view.unread_parent = view.inherit.is_none() && last_field_of(node, "inherit_id").is_some_and(holds_record);
            self.facts.views.push(view);
        }
        self.model_facts(node, model);
        self.facts.records.push(record);
    }

    /// Odoo creates a record before those nested in it, so this write comes first.
    fn record_write(&mut self, node: Node, model: &str) {
        let mut fields: Vec<FieldWrite> = vec![];
        for field in node.children().filter(|c| c.has_tag_name("field")) {
            let Some(name) = field.attribute("name") else { continue };
            fields.retain(|f| f.name != name);
            fields.push(FieldWrite {
                name: name.to_owned(),
                value: written(field, self.lines),
                incremental: incremental(field),
                cell: None,
                properties: match eval_of(field) {
                    Some(eval) => record_eval::properties(eval),
                    None => record_eval::json_properties(field.text().unwrap_or_default()),
                },
                clears_rows: match eval_of(field) {
                    Some(eval) if !filled(field, "search") && !filled(field, "ref") => record_eval::clears_rows(eval),
                    _ => RowsClear::Maybe,
                },
            });
        }
        let enclosing = node.parent_element().filter(|p| p.has_tag_name("field"));
        let nested_in = enclosing.and_then(|f| {
            let parent = f.parent_element()?;
            enclosing_of(parent, f.attribute("name")?, self.lines)
        });
        if model == "ir.model" {
            self.field_rows(node);
        }
        self.facts.writes.push(RecordWrite {
            id: node.attribute("id").map(str::to_owned),
            model: model.to_owned(),
            pos: self.pos(node),
            fields,
            nested_in,
            csv: false,
            context_defaults: context_defaults(node),
            other_env: other_env(node),
            auto_sequence: auto_sequence(node),
            no_create: no_create(node),
        });
    }

    /// The `ir.model.fields` records the `field_id` of the `ir.model` `node` writes by command.
    fn field_rows(&mut self, node: Node) {
        let named = |c: &Node| c.has_tag_name("field") && c.attribute("name") == Some("field_id");
        // A `<field>` of text alone, as around nested records, leaves the value one before it gave.
        let valued = |c: &Node| named(c) && ["search", "ref", "eval"].iter().any(|a| filled(*c, a));
        let Some(field) = node.children().rfind(valued) else {
            return;
        };
        let Some(eval) = attr_value(field, "eval", self.lines) else {
            return;
        };
        if filled(field, "search") || filled(field, "ref") {
            return;
        }
        for row in record_eval::written_rows(&eval) {
            let write = |(name, value)| FieldWrite {
                name,
                value,
                incremental: false,
                cell: None,
                properties: None,
                clears_rows: RowsClear::Maybe,
            };
            self.facts.field_rows.push(RecordWrite {
                id: None,
                model: "ir.model.fields".to_owned(),
                pos: self.pos(field),
                fields: row.into_iter().map(write).collect(),
                nested_in: enclosing_of(node, "field_id", self.lines),
                csv: false,
                context_defaults: vec![],
                other_env: false,
                auto_sequence: false,
                no_create: no_create(node),
            });
        }
    }

    /// What a record means to the rules of its model, read from the record as a whole.
    fn model_facts(&mut self, node: Node, model: &str) {
        match model {
            "ir.actions.act_window" => {
                self.action_domain(node);
                self.action(node);
            }
            "ir.actions.act_window.view" => self.action_view(node),
            "ir.actions.server" | CRON => self.server(node, model == CRON),
            "ir.actions.report" => self.report(node),
            "ir.default" => self.default(node),
            _ => {}
        }
        if let Some(domain) = rule_domain_field(model) {
            self.rule(node, domain);
        }
    }

    fn default(&mut self, node: Node) {
        let last = |name: &str| last_field_of(node, name);
        let many2one = |name: &str| last(name).map_or(Many2oneValue::Unset, |f| many2one_value(f, self.lines));
        self.facts.defaults.push(DefaultFact {
            id: node.attribute("id").map(str::to_owned),
            pos: self.pos(node),
            field: many2one("field_id"),
            names: last("field_id").and_then(|f| domain::searched_field(f.attribute("search")?)),
            empty: last("json_value").map(writes_empty_json),
            user: many2one("user_id"),
            company: many2one("company_id"),
            conditional: last("condition").map(|f| char_value(f).is_some()),
        });
    }

    /// Odoo takes an `eval` over the text next to it, and only a run tells what that gives.
    fn action(&mut self, node: Node) {
        let last = |name: &str| last_field_of(node, name);
        let written = |name: &str| match last(name) {
            None => ActionValue::Unset,
            Some(f) if eval_of(f).is_some() => ActionValue::Opaque,
            Some(f) => literal(spec_text(f, self.lines)),
        };
        let mut action = ActionFact {
            id: node.attribute("id").map(str::to_owned),
            model: written("res_model"),
            view_mode: written("view_mode"),
            view_id: last("view_id").map_or(Many2oneValue::Unset, |f| many2one_value(f, self.lines)),
            context_kinds: last("context").map(|f| context_view_kinds(eval_of(f).or_else(|| f.text()))),
            ..ActionFact::default()
        };
        let view_ids = last_field_of(node, "view_ids");
        if let Some(eval) = view_ids.and_then(|f| f.attribute("eval")) {
            let rows = record_eval::view_rows(eval);
            action.view_of_any_kind = rows.contains(&None);
            action.view_kinds = rows.into_iter().flatten().collect();
            action.takes_rows = record_eval::taken_rows(eval);
            action.updates_rows = record_eval::updated_rows(eval);
            action.bare_kinds = record_eval::bare_rows(eval);
            action.clears_rows = record_eval::clears_rows(eval);
        }
        // Odoo takes a `search` and ignores the `eval` beside it, and writes False when it finds
        // nothing (18.0 `odoo/tools/convert.py:390-404`).
        if view_ids.is_some_and(|f| f.has_attribute("search")) {
            action.takes_rows.clear();
            action.updates_rows.clear();
            action.bare_kinds.clear();
            action.clears_rows = RowsClear::Maybe;
        }
        for row in view_ids
            .into_iter()
            .flat_map(|f| nested_records(f, self.database))
            .filter(is_view_row)
        {
            name_row_view(&mut action.view_kinds, &mut action.view_of_any_kind, row);
        }
        self.facts.actions.push(action);
    }

    /// Odoo sets the inverse field of a record nested in a one2many, whatever the record says.
    fn rule(&mut self, node: Node, domain_field: &str) {
        let (model, by_name) = match last_field_of(node, "model_id") {
            _ if node.parent_element().is_some_and(|p| p.has_tag_name("field")) => (ActionValue::Opaque, false),
            Some(field) => rule_model(field, self.lines),
            None => (ActionValue::Unset, false),
        };
        let domain = last_field_of(node, domain_field).map_or(ActionValue::Unset, |f| rule_domain(f, self.lines));
        let access = domain_field == "domain";
        let (groups, perms) = if access {
            let groups = last_field_of(node, "group_id").map(|f| access_group(f, self.lines));
            let operation = last_field_of(node, "operation");
            (
                groups,
                operation.map_or([Flag::Unset; 4], |f| operation_flags(f, self.lines)),
            )
        } else {
            let groups = last_field_of(node, "groups").map(rule_groups);
            (
                groups,
                PERM_FIELDS.map(|name| last_field_of(node, name).map_or(Flag::Unset, |f| flag(f, self.series))),
            )
        };
        self.facts.rules.push(RuleFact {
            id: node.attribute("id").map(str::to_owned),
            pos: self.pos(node),
            access,
            model,
            by_name,
            fields: domain::written_fields(&domain),
            domain,
            active: last_field_of(node, "active").map(|f| rule_active(f, self.series)),
            groups: groups.unwrap_or_default(),
            perms,
        });
    }

    fn server(&mut self, node: Node, cron: bool) {
        let last = |name: &str| last_field_of(node, name);
        let (model, by_name) = last("model_id").map_or((ActionValue::Unset, false), |f| rule_model(f, self.lines));
        let code = last("code");
        let (refused, calls) = code.map_or_else(Default::default, |f| self.server_code(f));
        self.facts.servers.push(ServerFact {
            id: node.attribute("id").map(str::to_owned),
            cron,
            model,
            by_name,
            parent: server_parent(node, self.lines),
            state: last("state").map_or(ActionValue::Unset, |f| literal(direct_value(f, self.lines))),
            writes_code: code.is_some(),
            refused,
            calls,
        });
    }

    /// Reads `field` as Odoo does, which validates the stripped text up to the first child: why it
    /// refuses the code, and the calls of code it accepts.
    fn server_code(&self, field: Node) -> (Option<Spanned<String>>, Vec<Spanned<String>>) {
        let Some(text) = direct_text(field) else {
            return (None, vec![]);
        };
        let raw = text.text().unwrap_or_default();
        let lead = raw.len() - raw.trim_start().len();
        let read = server_code::read(raw.trim(), self.series);
        let spanned = |(value, at): (String, usize)| Spanned {
            value,
            pos: code_pos(text, raw, lead + at, self.lines),
        };
        (read.error.map(spanned), read.calls.into_iter().map(spanned).collect())
    }

    fn report(&mut self, node: Node) {
        let last = |name: &str| last_field_of(node, name);
        let file_name = last("print_report_name");
        let name = last("report_name");
        self.facts.reports.push(ReportFact {
            id: node.attribute("id").map(str::to_owned),
            tag: false,
            template: name.map_or(ActionValue::Unset, |f| report_target(direct_value(f, self.lines))),
            report_type: last("report_type").map_or(ActionValue::Unset, |f| literal(direct_value(f, self.lines))),
            writes_file_name: file_name.is_some(),
            refused: file_name.and_then(|f| self.refused_file_name(f)),
        });
    }

    /// Print tests the value for truth, so it never compiles an empty one.
    fn refused_file_name(&self, field: Node) -> Option<Spanned<String>> {
        let text = direct_text(field)?;
        let raw = text.text().filter(|raw| !raw.is_empty())?;
        refused_expression(raw, self.series, |at| code_pos(text, raw, at, self.lines))
    }

    /// Odoo asserts `name`, `string` and `model`, so an empty `name` aborts the load and no write
    /// follows. It tests `report_type` and `print_report_name` for truth, so an empty one writes
    /// nothing.
    fn report_tag(&mut self, node: Node) {
        let set = |name: &str| attr_value(node, name, self.lines).filter(|a| !a.value.is_empty());
        let file_name = node
            .attribute_node("print_report_name")
            .filter(|a| !a.value().is_empty());
        let refused =
            file_name.and_then(|a| refused_expression(a.value(), self.series, |at| attr_pos(node, a, at, self.lines)));
        self.facts.reports.push(ReportFact {
            id: node.attribute("id").map(str::to_owned),
            tag: true,
            template: set("name").map_or(ActionValue::Unset, |name| report_target(Some(name))),
            report_type: set("report_type").map_or(ActionValue::Unset, |t| literal(Some(t))),
            writes_file_name: file_name.is_some(),
            refused,
        });
    }

    /// The tag Odoo reads through 16.0. It writes `view_mode`, `view_id` and `context` even without
    /// the attribute, so it clears the last two and gives the first its default.
    fn act_window(&mut self, node: Node) {
        let written = |name: &str| literal(attr_value(node, name, self.lines));
        let view_id = node.attribute("view_id").filter(|id| !id.is_empty());
        let action = ActionFact {
            id: node.attribute("id").map(str::to_owned),
            model: written("res_model"),
            view_mode: written("view_mode"),
            view_id: view_id.map_or(Many2oneValue::Cleared, |id| Many2oneValue::Ref(id.to_owned())),
            context_kinds: Some(context_view_kinds(node.attribute("context"))),
            ..ActionFact::default()
        };
        self.facts.actions.push(action);
    }

    /// A row of the `view_ids` of the action its `act_window_id` names without a run. Odoo overwrites
    /// that field on a row nested in `view_ids`, so such a row belongs to the enclosing action, which
    /// `action` reads.
    fn action_view(&mut self, node: Node) {
        if node.parent_element().is_some_and(|p| p.has_tag_name("field")) {
            return;
        }
        let Some(action) = last_field_of(node, "act_window_id").and_then(|f| record_ref(f, self.lines)) else {
            return;
        };
        let mut row = ActionFact {
            id: Some(action.value),
            row: node.attribute("id").map(str::to_owned),
            ..ActionFact::default()
        };
        name_row_view(&mut row.view_kinds, &mut row.view_of_any_kind, node);
        row.bare_kinds.extend(bare_row_kind(node));
        if row.view_of_any_kind || !row.view_kinds.is_empty() || !row.bare_kinds.is_empty() {
            self.facts.actions.push(row);
        }
    }

    /// Odoo writes each field of a name in turn, so the last one holds the value it keeps.
    fn action_domain(&mut self, node: Node) {
        let Some(model) = last_field_of(node, "res_model").and_then(char_value).flatten() else {
            return;
        };
        let mut fields = vec![];
        for (name, read) in [
            ("domain", read_domain as fn(&str) -> Vec<String>),
            ("context", domain::group_by),
        ] {
            if let Some(f) = last_field_of(node, name) {
                let pos = self.pos(f);
                let text = eval_of(f).or_else(|| f.text()).unwrap_or_default();
                fields.extend(read(text).into_iter().map(|value| Spanned { value, pos }));
            }
        }
        if !fields.is_empty() {
            self.facts.action_domains.push(DomainFact { model, fields });
        }
    }

    fn record_field(&mut self, field: Node, name: &str, model: &str, view: &mut ViewFact) {
        // Odoo reads an empty ref as no value.
        if let Some(id) = field.attribute("ref").filter(|r| !r.is_empty()) {
            self.reference(id, field);
            if name == "model_id" {
                self.access_row(field, model, id);
            }
        }
        self.eval_refs(field);
        if model == "ir.ui.view" {
            self.view_field(field, name, view);
        }
        if name == "key" && KEYED_MODELS.contains(&model) {
            self.view_key(field);
        }
        if name == "view_mode" && field.text().is_some_and(|t| t.split(',').any(|m| m.trim() == "tree")) {
            let mut diag = RawDiag::new("OD306", self.pos(field), "view_mode 'tree' is renamed 'list'");
            diag.fix = listed_modes(field);
            self.facts.diags.push(diag);
        }
    }

    fn access_row(&mut self, model_id: Node, model: &str, id: &str) {
        if model == "ir.model.access" || model == "ir.access" && names_group(model_id) {
            let pos = self.pos(model_id);
            self.facts.access.push(AccessRow {
                id: None,
                model: id.to_owned(),
                by_name: false,
                pos,
                group: None,
                grants: Perms::default(),
                global_write: false,
                public_write: None,
                model_access: model == "ir.model.access",
                domain: None,
            });
        }
    }

    fn view_key(&mut self, field: Node) {
        let key = field.text().map(str::trim).filter(|k| !k.is_empty());
        self.facts.view_keys.extend(key.map(str::to_owned));
    }

    fn view_field(&mut self, field: Node, name: &str, view: &mut ViewFact) {
        match name {
            "model" => {
                let pos = self.pos(field);
                let model = char_value(field);
                view.model_unread = model.is_none();
                view.model = model.flatten().map(|value| Spanned { value, pos });
            }
            // A literal `ref()` in an `eval` names the parent as a `ref` does.
            "inherit_id" => {
                view.inherit = record_ref(field, self.lines)
                    .map(|id| id.value)
                    .filter(|id| !id.is_empty())
            }
            // A `type` wins over the arch's root wherever the record sets it.
            "type" => {
                view.kind = field.text().map(|t| t.trim().to_owned());
                view.written_type = char_value(field).flatten().filter(|t| !t.is_empty());
            }
            // Odoo writes `arch_base` through to `arch`.
            "arch_base" => view.arch_unread = true,
            "arch" | "arch_db" => self.view_arch(field, view),
            _ => {}
        }
    }

    /// OD306 on the `type` a view record keeps. Odoo does not trim the text of a char (18.0
    /// `odoo/tools/convert.py:140-152`), so one with spaces gets no fix: ` list ` is refused too.
    fn tree_type(&mut self, record: Node) {
        let kept = last_field_of(record, "type");
        let Some(field) = kept.filter(|f| char_value(*f).flatten().as_deref() == Some("tree")) else {
            return;
        };
        let mut diag = RawDiag::new("OD306", self.pos(field), "view type 'tree' is renamed 'list'");
        diag.fix = listed_modes(field).filter(|_| field.text() == Some("tree"));
        self.facts.diags.push(diag);
    }

    fn view_arch(&mut self, field: Node, view: &mut ViewFact) {
        if !arch_from_elements(field) {
            view.arch_unread = true;
            return;
        }
        view.has_arch = true;
        let before = view.modifiers.len();
        for root in field.children().filter(Node::is_element) {
            let tag = root.tag_name().name();
            if view.kind.is_none() && !UNTYPED_ROOTS.contains(&tag) {
                view.kind = Some(tag.to_owned());
            }
            self.arch(root, &mut Vec::new(), view);
        }
        if view.modifiers.len() == before {
            return;
        }
        // The loader rewrites each arch field alone, so a second one's ids never reach this one's.
        let ids = modifier::arch_ids(arch_pieces(field));
        for m in &mut view.modifiers[before..] {
            m.arch_ids.clone_from(&ids);
        }
    }

    fn arch(&mut self, node: Node, path: &mut Vec<String>, view: &mut ViewFact) {
        if lends_children(node) {
            self.lent_children(node, path, view);
            return;
        }
        let pos = self.pos(node);
        let tag = node.tag_name().name();
        arch_element(node, pos, path, view);
        // Odoo reads a diagram's fields on the models its `node` and `arrow` name, not the view's.
        if tag == "field" && node.ancestors().any(|a| a.has_tag_name("diagram")) {
            return;
        }
        let depth = path.len();
        let around = self.around.len();
        let opened = spec_subview(node, path, self.series);
        if let Some((opened, beside_located)) = &opened {
            self.open_subview(opened, *beside_located, node, view);
        }
        path.extend(opened.into_iter().flat_map(|(opened, _)| opened).skip(depth));
        view.calls.extend(t_call(node, self.lines));
        view.widgets.extend(arch_widget(node, self.lines));
        self.arch_button(node, path, view);
        self.arch_modifiers(node, path, view);
        self.arch_attrs(node, pos);
        self.groups(node);
        self.arch_tag(node, tag, pos, view);
        self.arch_markup(node, tag, pos, view);
        if tag == "field"
            && let Some(name) = node.attribute("name").filter(|n| !n.contains('.'))
        {
            self.arch_field(node, name, pos, path, view);
            return;
        }
        if tag == "filter" {
            let fields = domain_attr(node, "domain").chain(group_by_attr(node));
            arch_domain(pos, path.clone(), fields, true, view);
        }
        self.arch_context(node, tag, path, view);
        if spec(node) {
            view.extended.extend(calendar_extension(node, path, self.series, pos));
            view.replaced
                .extend(replaced_tag(node, self.series).map(|tag| subview(path, tag)));
        }
        self.arch_children(node, path, depth, view);
        path.truncate(depth);
        self.around.truncate(around);
    }

    /// Walks the children of `node`. When it is a spec, `path` from `depth` on holds the segments
    /// the spec adds itself, from which its content takes its anchor.
    fn arch_children(&mut self, node: Node, path: &mut Vec<String>, depth: usize, view: &mut ViewFact) {
        let (elements, buttons) = (view.elements.len(), view.buttons.len());
        let outer = spec(node).then(|| std::mem::replace(&mut self.anchor, spec_anchor(node, &path[depth..])));
        for child in node.children().filter(Node::is_element) {
            self.arch(child, path, view);
        }
        let Some(outer) = outer else {
            return;
        };
        if let Some(anchor) = &self.anchor {
            let own = view.elements[elements..]
                .iter()
                .filter(|e| **e == anchor.element)
                .count();
            for anchor in view.buttons[buttons..].iter_mut().filter_map(|b| b.anchor.as_mut()) {
                anchor.own = own;
            }
        }
        self.anchor = outer;
    }

    /// Walks a node whose inheritance applies only its children.
    fn lent_children(&mut self, node: Node, path: &mut Vec<String>, view: &mut ViewFact) {
        // The loader resolves every `%(xmlid)d` of the arch text before the inheritance drops
        // the node's attributes, and a missing id stops the load.
        for attr in node.attributes() {
            for cap in ACTION_REF.captures_iter(attr.value()) {
                self.reference(&cap[1], node);
            }
        }
        for child in node.children().filter(Node::is_element) {
            self.arch(child, path, view);
        }
    }

    /// Extends `path` with where the children of `node` sit.
    fn arch_context(&mut self, node: Node, tag: &str, path: &mut Vec<String>, view: &mut ViewFact) {
        match tag {
            "xpath" => xpath_steps(node.attribute("expr").unwrap_or_default(), path, &mut self.around),
            _ if AMBIGUOUS_SPECS.contains(&tag) && spec(node) => path.push(UNKNOWN_CONTEXT.to_owned()),
            "groupby" => {
                if let Some(name) = node.attribute("name") {
                    path.push(name.to_owned());
                    self.open_subview(path, false, node, view);
                }
            }
            _ => {}
        }
    }

    fn open_subview(&mut self, path: &[String], beside_located: bool, node: Node, view: &mut ViewFact) {
        let replacing = beside_located
            && node
                .parent_element()
                .and_then(|s| replaced_tag(s, self.series))
                .is_some();
        let opened = ArchSubview {
            attribute_fields: attribute_fields(node),
            spec: node.ancestors().find(|a| spec(*a)).map(|a| self.pos(a)),
            beside_located,
            replacing,
            ..subview(path, node.tag_name().name())
        };
        self.around.push(opened.clone());
        view.subviews.push(opened);
    }

    /// A button calls a method of the model only when it has no `special`, which Odoo reads first,
    /// and is no spec: a spec's `name` locates a button of the parent view, `position` or not.
    fn arch_button(&self, node: Node, path: &[String], view: &mut ViewFact) {
        if !node.has_tag_name("button")
            || node.attribute("type") != Some("object")
            || node.has_attribute("special")
            || locates(node)
        {
            return;
        }
        if let Some(method) = attr_value(node, "name", self.lines).filter(|m| identifier(&m.value)) {
            view.buttons.push(ArchButton {
                path: path.to_vec(),
                method,
                anchor: self.anchor.clone(),
            });
        }
    }

    /// The attributes of a spec or an xpath locate an element, so they are no modifiers. Content keeps
    /// its attributes, `position` among them.
    fn arch_modifiers(&self, node: Node, path: &[String], view: &mut ViewFact) {
        let found: Vec<Given> = if node.has_tag_name("attribute") {
            view.separators.extend(self.refused_separator(node));
            self.spec_modifier(node).into_iter().collect()
        } else if locates(node) || node.has_tag_name("xpath") {
            vec![]
        } else {
            let read = |attr| Some(Given::plain(attr, attr_value(node, attr, self.lines)?));
            MODIFIERS.into_iter().filter_map(read).collect()
        };
        let joins = joined_element(node);
        let parsed = found
            .into_iter()
            .filter(|g| joins.is_some() || !modifier::constant(&g.value.value));
        let spec_start = node.ancestors().find(|a| spec(*a)).map(|a| self.pos(a));
        view.modifiers.extend(parsed.map(|g| ArchModifier {
            path: path.to_vec(),
            subviews: self.around.clone(),
            attr: g.attr,
            value: g.value,
            joins: joins.clone(),
            added: g.added,
            glue: g.glue,
            spec: spec_start,
            arch_ids: Vec::new(),
        }));
    }

    /// The expression an `<attribute>` spec gives a modifier: its text, or its `add`. From
    /// `ADD_WRAPPED` the `add` reads alone, unless Odoo refuses the separator. Before, it is what
    /// `modifier::join` leaves of it, glued as `ArchModifier::glue` says.
    fn spec_modifier(&self, node: Node) -> Option<Given> {
        let attr = MODIFIERS.into_iter().find(|a| node.attribute("name") == Some(a))?;
        if !node.has_attribute("add") {
            return Some(Given::plain(attr, spec_raw(node, self.lines)?));
        }
        let add = attr_value(node, "add", self.lines)?;
        let separator = node.attribute("separator");
        let glue = match self.series {
            Some(s) if s < ADD_WRAPPED => separator.unwrap_or(","),
            _ => return and_or(separator).then_some(Given::added(attr, add, None)),
        };
        // Python refuses to split at an empty separator, which `refused_separator` reports.
        if glue.is_empty() {
            return None;
        }
        let padded = glue.starts_with(char::is_whitespace) && glue.ends_with(char::is_whitespace);
        let glue = (!(padded && and_or(separator))).then(|| glue.to_owned());
        let value = modifier::join("", &add.value, separator);
        (!value.is_empty()).then(|| Given::added(attr, Spanned { value, pos: add.pos }, glue))
    }

    /// OD315 on an `<attribute>` spec whose filled `add` or `remove` Odoo refuses to join to a
    /// modifier for its separator: from `ADD_WRAPPED` any but `and` or `or`, before it an empty
    /// one, which Python cannot split at. At the separator, or at the spec when none. Odoo reads an
    /// `<attribute>` only under a spec placed at `attributes`.
    fn refused_separator(&self, node: Node) -> Option<RawDiag> {
        let attr = MODIFIERS.into_iter().find(|a| node.attribute("name") == Some(a))?;
        let applied = node.ancestors().skip(1).find(|a| spec(*a));
        let applied = applied.is_some_and(|s| s.attribute("position") == Some("attributes"));
        let joins = filled(node, "add") || filled(node, "remove");
        let separator = node.attribute("separator");
        let (refused, why) = match self.series {
            Some(s) if s < ADD_WRAPPED => (
                separator == Some(""),
                "Odoo cannot split a modifier at an empty separator",
            ),
            _ => (
                !and_or(separator),
                "Odoo joins an add or a remove to a modifier by 'and' or 'or' only",
            ),
        };
        if !(applied && joins && refused) {
            return None;
        }
        let (pos, message) = match attr_value(node, "separator", self.lines) {
            Some(s) => (s.pos, format!("invalid {attr} separator '{}': {why}", s.value)),
            None => (
                self.pos(node),
                format!("invalid {attr} spec without a separator: {why}"),
            ),
        };
        Some(RawDiag::new("OD315", pos, message))
    }

    fn arch_attrs(&mut self, node: Node, pos: Pos) {
        for attr in node.attributes() {
            match attr.name() {
                "attrs" | "states" => self.facts.diags.push(RawDiag::new(
                    "OD305",
                    pos,
                    format!(
                        "the {} attribute is removed; write invisible, readonly or required as a Python expression",
                        attr.name()
                    ),
                )),
                _ => {
                    for cap in ACTION_REF.captures_iter(attr.value()) {
                        self.reference(&cap[1], node);
                    }
                }
            }
        }
    }

    fn arch_tag(&mut self, node: Node, tag: &str, pos: Pos, view: &mut ViewFact) {
        match tag {
            "tree" if bare_tag(node, "tree") => {
                let mut diag = RawDiag::new("OD306", pos, "the <tree> view is renamed <list>");
                diag.fix = rename_tag(node, "list");
                view.renamed.push(diag);
            }
            "xpath" if node.attribute("expr").is_some_and(steps_on_tree) => {
                let message = "the xpath looks for a <tree>, which Odoo renamed <list>";
                self.facts.diags.push(RawDiag::new("OD306", pos, message));
            }
            "field" if adds_tree_mode(node) => {
                let mut diag = RawDiag::new("OD306", pos, "mode 'tree' is renamed 'list'");
                diag.fix = rename_mode(node);
                self.facts.diags.push(diag);
            }
            "attribute" if matches!(node.attribute("name"), Some("attrs" | "states")) => {
                self.facts.diags.push(RawDiag::new("OD305", pos, "the attrs and states attributes are removed; write invisible, readonly or required as a Python expression"));
            }
            _ => {}
        }
    }

    /// The markup OD307 and OD325 to OD327 check once they know the tree the view belongs to. A
    /// spec locates the parent's markup rather than adding its own.
    fn arch_markup(&self, node: Node, tag: &str, pos: Pos, view: &mut ViewFact) {
        if gives_card(node) {
            view.card = Some(true);
        } else if replaces_card(node) && !through_field(node) {
            view.card.get_or_insert(false);
        }
        old_outputs(node, pos, view);
        if located(node) {
            return;
        }
        if node.attribute("t-name") == Some("kanban-box") {
            view.boxes.extend(kanban_box(node, pos));
        }
        if (tag == "div" && has_class(node, "oe_chatter")) || gives_chatter(node) {
            let subview = self.around.last().map(|s| s.tag.as_str());
            let drawn_in = subview.or_else(|| opened_view(node)).map(str::to_owned);
            view.chatters.push(Chatter { pos, drawn_in });
        }
    }

    fn arch_field(&mut self, node: Node, name: &str, pos: Pos, path: &mut Vec<String>, view: &mut ViewFact) {
        if locates(node) {
            // A locator matches the first such field anywhere in the parent arch, subviews included.
            path.push(format!("{LOCATOR}{name}"));
            self.arch_children(node, path, path.len() - 1, view);
            path.pop();
            return;
        }
        let field_path: Vec<String> = path.iter().cloned().chain([name.to_owned()]).collect();
        // A field's domain filters its comodel; its filter_domain, in a search view, the view's model.
        arch_domain(pos, field_path.clone(), domain_attr(node, "domain"), true, view);
        arch_domain(pos, path.clone(), domain_attr(node, "filter_domain"), false, view);
        let edits = edits(node, self.series);
        view.fields.push(ArchField {
            path: field_path,
            pos,
            edits,
        });
        for child in node.children().filter(Node::is_element) {
            let tag = child.tag_name().name();
            if SUBVIEWS.contains(&tag) {
                path.push(name.to_owned());
                self.open_subview(path, false, child, view);
                self.arch(child, path, view);
                self.around.pop();
                path.pop();
            } else {
                self.arch(child, path, view);
            }
        }
    }
}

/// `ArchField::edits` of the `<field>` `node`. A node `domain` replaces the Python one, and a
/// `readonly` spelled true makes the field read-only. Otherwise the nearest element that decides
/// tells: a form edits, a list as its attributes say, and any other view tag does not, nor does an
/// arch that holds none (18.0 `odoo/addons/base/models/ir_ui_view.py:1391-1407`, 20.0
/// `:1787-1803`). Odoo checks a `<groupby>` and a `<searchpanel>` as views that edit nothing (18.0
/// `:1570-1571`, `:1718-1719`). An element a spec locates, as `placed` tells, leaves it to the tree
/// the spec lands in: None.
fn edits(node: Node, series: Option<Series>) -> Option<bool> {
    if filled(node, "domain") || matches!(node.attribute("readonly"), Some("1" | "True")) {
        return Some(false);
    }
    let decided = node.ancestors().find_map(|element| decides(element, series));
    decided.unwrap_or(Some(false))
}

/// What `element` makes of `ArchField::edits` for a field inside it, None when it leaves that to
/// the elements around it.
fn decides(element: Node, series: Option<Series>) -> Option<Option<bool>> {
    if placed(element) {
        return Some(None);
    }
    match element.tag_name().name() {
        "form" => Some(Some(true)),
        "list" | "tree" => Some(Some(list_edits(element, series))),
        tag if SUBVIEWS.contains(&tag) || matches!(tag, "groupby" | "searchpanel") => Some(Some(false)),
        _ => None,
    }
}

fn list_edits(list: Node, series: Option<Series>) -> bool {
    filled(list, "editable") || filled(list, "multi_edit") && series.is_none_or(|s| s >= MULTI_EDIT)
}

/// The `kanban-box` template `node`, unless its own `<kanban>` has a `card`, which the client then
/// draws instead. One that an arch puts in no `<kanban>` of its own joins the parent's.
fn kanban_box(node: Node, pos: Pos) -> Option<KanbanBox> {
    let own = node.ancestors().find(|a| a.has_tag_name("kanban") && !placed(*a));
    let place = match own {
        Some(kanban) if kanban.descendants().any(gives_card) => return None,
        Some(_) => BoxPlace::Own,
        None if node.ancestors().any(replaces_card) => BoxPlace::ForCard,
        None => BoxPlace::Joins,
    };
    Some(KanbanBox { pos, place })
}

/// Whether `node` is a spec, also in a record that updates an extension without its `inherit_id`,
/// where only the `position` of a root tells.
fn placed(node: Node) -> bool {
    let owner = node.ancestors().skip(1).find(|a| !a.has_tag_name("data"));
    let arch = owner.and_then(|o| o.attribute("name").filter(|_| o.has_tag_name("field")));
    spec(node) || node.has_attribute("position") && matches!(arch, Some("arch" | "arch_db"))
}

/// Whether `node` stands for markup of the parent's arch rather than adding its own. `locates`
/// misses the specs that only `placed` tells, of a record without its `inherit_id`.
fn located(node: Node) -> bool {
    placed(node) || node.attribute("position") == Some("move")
}

/// Whether the arch has a template `card` through `node`: one it adds, one a `position="move"`
/// keeps, or one an `<attribute>` names so.
fn gives_card(node: Node) -> bool {
    let renames = node.has_tag_name("attribute") && node.attribute("name") == Some("t-name");
    renames && node.text() == Some("card") || names_card(node) && !placed(node)
}

/// Whether `node` is a template `card`, or an xpath ending on one.
fn names_card(node: Node) -> bool {
    node.attribute("t-name") == Some("card") || xpath_ends(node, &XPATH_CARD)
}

fn xpath_ends(node: Node, on: &Regex) -> bool {
    let expr = node.attribute("expr").filter(|_| node.has_tag_name("xpath"));
    expr.is_some_and(|e| on.is_match(e.trim()) && !optional_steps(e))
}

/// Whether `node` replaces the parent's `card`, or the `<templates>` or `<kanban>` that
/// holds it, without putting it back by a `$0`. An inner replace keeps a `card` it locates, but
/// empties what holds one.
fn replaces_card(node: Node) -> bool {
    let holds = matches!(node.tag_name().name(), "templates" | "kanban") || xpath_ends(node, &XPATH_TEMPLATES);
    let takes = holds || names_card(node) && !puts_inside(node, None);
    takes && node.attribute("position") == Some("replace") && !puts_back(node)
}

/// Whether the xpath of `node` names a field, so that it may reach a kanban the field holds.
fn through_field(node: Node) -> bool {
    node.attribute("expr").is_some_and(|e| e.contains("field"))
}

/// The view tag the arch puts `node` in, which it opens or a spec locates, rather than an HTML
/// `<form>` in a card.
fn opened_view<'a>(node: Node<'a, '_>) -> Option<&'a str> {
    let holds = |a: Node| match placed(a) {
        true => puts_inside(a, None),
        false => a.parent_element().is_some_and(opens_views),
    };
    let mut tags = node.ancestors().filter(|a| holds(*a)).map(|a| a.tag_name().name());
    tags.find(|tag| SUBVIEWS.contains(tag))
}

fn has_class(node: Node, class: &str) -> bool {
    node.attribute("class").is_some_and(|c| holds_class(c, class))
}

fn holds_class(classes: &str, class: &str) -> bool {
    classes.split_whitespace().any(|token| token == class)
}

/// Whether `node` is an `<attribute>` spec giving a `<div>` the class `oe_chatter`.
fn gives_chatter(node: Node) -> bool {
    attribute_given(node, "class").is_some_and(|c| holds_class(&c, "oe_chatter"))
        && node.parent_element().and_then(spec_tag) == Some("div")
}

/// The record `node` around what its `field` nests or creates by command.
fn enclosing_of(node: Node, field: &str, lines: &Lines) -> Option<Enclosing> {
    let model = node.attribute("model")?;
    let named = last_field_of(node, "model").filter(|_| model == "ir.model");
    Some(Enclosing {
        model: model.to_owned(),
        field: field.to_owned(),
        id: node.attribute("id").map(str::to_owned),
        named: named.and_then(|f| match written(f, lines) {
            WrittenValue::Text(text) => Some(text.value.trim().to_owned()),
            _ => None,
        }),
    })
}

/// What `field` writes, in the order Odoo reads it: a `search`, a `ref`, an `eval`, then the text.
/// An empty attribute counts as absent. An empty text gives no value to check: it clears a
/// selection below saas~19.3, and from there writes `''`, which OD322 leaves unreported.
fn written(field: Node, lines: &Lines) -> WrittenValue {
    let set = |attr: &str| attr_value(field, attr, lines).filter(|a| !a.value.is_empty());
    if set("search").is_some() {
        return searched_ir_model(field, lines).map_or(WrittenValue::Opaque, WrittenValue::Model);
    }
    if let Some(id) = set("ref") {
        return WrittenValue::Ids(vec![id]);
    }
    match set("eval") {
        Some(eval) => record_eval::written(&eval),
        None => direct_value(field, lines).map_or(WrittenValue::Opaque, WrittenValue::Text),
    }
}

/// The XML id a many2one `field` names without a run. Odoo casts an `eval` to an id with `int()`,
/// so a list names none: an empty one writes False and any other fails to load.
fn record_ref(field: Node, lines: &Lines) -> Option<Spanned<String>> {
    if !filled(field, "ref") && eval_of(field).is_some_and(record_eval::is_list) {
        return None;
    }
    let WrittenValue::Ids(mut ids) = written(field, lines) else {
        return None;
    };
    (ids.len() == 1).then(|| ids.remove(0))
}

/// The records nested in `field`, when the series `database` may load them, as an unknown one may.
/// Odoo gives them their own XML ids. The `child_ids` of a server action is a many2many below
/// `CHILD_ACTION_MODEL`: Odoo creates no record nested in one, and without an `eval` refuses the
/// text around it, and so the file (18.0 `odoo/tools/convert.py:426-432`,
/// `odoo/fields.py:4594-4595`).
fn nested_records<'a, 'i>(field: Node<'a, 'i>, database: Option<Series>) -> impl Iterator<Item = Node<'a, 'i>> {
    let bound = if holds_child_actions(field) {
        CHILD_ACTION_MODEL
    } else {
        NESTED_RECORDS
    };
    let loaded = database.is_none_or(|s| s >= bound);
    field.children().filter(move |c| loaded && c.has_tag_name("record"))
}

/// Whether `field` is the `child_ids` of a server action.
fn holds_child_actions(field: Node) -> bool {
    let model = field.parent_element().and_then(|r| r.attribute("model"));
    field.attribute("name") == Some("child_ids") && model.is_some_and(|m| SERVER_ACTIONS.contains(&m))
}

/// Whether `node` is a field `Walker::record` reads of a record nested in the field `outer`.
fn nested_field(node: Node, outer: Node) -> bool {
    let record = node
        .parent_element()
        .filter(|r| r.has_tag_name("record") && r.has_attribute("model"));
    node.has_tag_name("field")
        && node.has_attribute("name")
        && outer.has_tag_name("field")
        && record.and_then(|r| r.parent_element()) == Some(outer)
}

/// The `eval` of `field` that Odoo runs: it tests the attribute for truth, so an empty one leaves
/// the text.
fn eval_of<'a>(field: Node<'a, '_>) -> Option<&'a str> {
    field.attribute("eval").filter(|eval| !eval.is_empty())
}

/// Whether `field` adds to what the record holds: a `search` or a `ref` wins over an `eval`, and Odoo
/// writes nothing to a field for the records nested in it.
fn incremental(field: Node) -> bool {
    let by_commands = !["search", "ref"]
        .iter()
        .any(|a| field.attribute(*a).is_some_and(|v| !v.is_empty()))
        && field.attribute("eval").is_some_and(record_eval::incremental);
    by_commands || field.children().any(|c| c.has_tag_name("record"))
}

/// The elements whose `uid` and `context` Odoo loads `node` with: it, and the roots around it. An
/// enclosing `<record>` passes its own to nothing nested in it.
fn env_nodes<'a, 'i>(node: Node<'a, 'i>) -> impl Iterator<Item = Node<'a, 'i>> {
    let roots = node
        .ancestors()
        .skip(1)
        .filter(|n| !n.has_tag_name("record") && !n.has_tag_name("field"));
    std::iter::once(node).chain(roots)
}

/// Whether `node` may load as another user than the superuser, or for another company than its own:
/// `env.company` is the first of `allowed_company_ids` (18.0 `odoo/tools/convert.py:208-221`,
/// `odoo/api.py:715-722`).
fn other_env(node: Node) -> bool {
    let for_company = |context: &str| !context.is_empty() && record_eval::may_hold(context, "allowed_company_ids");
    env_nodes(node).any(|n| filled(n, "uid") || n.attribute("context").is_some_and(for_company))
}

/// The fields `default_*` keys name in the contexts Odoo loads `node` with. Any mention counts, as
/// what a context evaluates to takes a run.
fn context_defaults(node: Node) -> Vec<String> {
    let contexts = env_nodes(node).filter_map(|n| n.attribute("context"));
    let keys = contexts.flat_map(|c| CONTEXT_DEFAULT.captures_iter(c));
    keys.map(|c| c[1].to_owned()).collect()
}

/// Whether `forcecreate` reads as false.
fn no_create(node: Node) -> bool {
    bool_attr(node, "forcecreate") == Some(false)
}

/// Whether Odoo numbers `node`: only the root it sits in counts, not those around that one (18.0
/// `odoo/tools/convert.py:591`).
fn auto_sequence(node: Node) -> bool {
    env_nodes(node).nth(1).and_then(|root| bool_attr(root, "auto_sequence")) == Some(true)
}

/// An attribute as Odoo's `nodeattr2bool` reads it: None, so its default, when blank.
fn bool_attr(node: Node, attr: &str) -> Option<bool> {
    let value = node.attribute(attr)?.trim().to_lowercase();
    (!value.is_empty()).then_some(!matches!(value.as_str(), "0" | "false" | "off"))
}

/// The model and the field of an `ir.default.set()`, whose arguments are those of the `eval` then
/// the unnamed `<value>` children.
fn default_of(node: Node) -> Option<(String, String)> {
    if node.attribute("model") != Some("ir.default") || node.attribute("name") != Some("set") {
        return None;
    }
    let mut args = node.attribute("eval").map(record_eval::strings).unwrap_or_default();
    let values = node
        .children()
        .filter(|c| c.has_tag_name("value") && !c.has_attribute("name"));
    args.extend(values.map(|v| v.text().map(str::to_owned)));
    Some((args.first()?.clone()?, args.get(1)?.clone()?))
}

/// The field Odoo keeps of those of a name: each one replaces the value of the one before.
fn last_field_of<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    node.children()
        .rfind(|c| c.has_tag_name("field") && c.attribute("name") == Some(name))
}

/// Whether Odoo stores a `<record>` of `ir.ui.view` as primary, or None when only a run can tell. A
/// `mode` wins, as `inherit_id` only sets its default, and a `search` that finds nothing sets none.
fn primary_view(node: Node, lines: &Lines) -> Option<bool> {
    if let Some(mode) = last_field_of(node, "mode") {
        return match written(mode, lines) {
            WrittenValue::Text(text) => Some(text.value != "extension"),
            _ => None,
        };
    }
    let Some(parent) = last_field_of(node, "inherit_id").filter(|f| holds_record(*f)) else {
        return Some(true);
    };
    if record_ref(parent, lines).is_some() {
        return Some(false);
    }
    match written(parent, lines) {
        WrittenValue::Text(_) => Some(false),
        _ => None,
    }
}

/// The field holding the domain of a model of record rules.
pub fn rule_domain_field(model: &str) -> Option<&'static str> {
    match model {
        "ir.rule" => Some("domain_force"),
        "ir.access" => Some("domain"),
        _ => None,
    }
}

/// Whether Odoo takes the value of `field` from elsewhere than its text. It tests each attribute for
/// truth, an empty one included, but reads the text by `type` whenever that attribute is there.
fn indirect_value(field: Node) -> bool {
    let set = |attr: &&str| field.attribute(*attr).is_some_and(|v| *attr == "type" || !v.is_empty());
    INDIRECT_VALUE.iter().chain(&["eval"]).any(set)
}

/// The text Odoo reads from `field`, up to its first child, unless it takes the value from elsewhere.
fn direct_text<'a, 'i>(field: Node<'a, 'i>) -> Option<Node<'a, 'i>> {
    field.first_child().filter(|t| t.is_text() && !indirect_value(field))
}

/// What `direct_text` holds, at its first character.
fn direct_value(field: Node, lines: &Lines) -> Option<Spanned<String>> {
    spec_raw(field, lines).filter(|_| !indirect_value(field))
}

/// A `report_name` no scan can look up holds no literal, as the target of a `t-call`.
fn report_target(name: Option<Spanned<String>>) -> ActionValue {
    let trimmed = name.map(|n| Spanned {
        value: n.value.trim().to_owned(),
        ..n
    });
    literal(trimmed.filter(|n| literal_target(&n.value)))
}

/// Why Odoo refuses `text` as an expression, which it strips first, where `at` places a byte of it.
fn refused_expression(text: &str, series: Option<Series>, at: impl Fn(usize) -> Pos) -> Option<Spanned<String>> {
    let lead = text.len() - text.trim_start().len();
    let (value, offset) = server_code::expression_error(text.trim(), series)?;
    Some(Spanned {
        value,
        pos: at(lead + offset),
    })
}

/// Whether the `ir.access` record of a `model_id` field gives `group_id` a value. Without one the
/// record restricts every user rather than granting.
fn names_group(model_id: Node) -> bool {
    let group = model_id
        .parent_element()
        .and_then(|record| last_field_of(record, "group_id"));
    group.is_some_and(|f| {
        let blank = |attr: &str| f.attribute(attr).is_none_or(str::is_empty);
        !blank("ref") || !blank("eval") || !blank("search") || f.text().is_some_and(|t| !t.trim().is_empty())
    })
}

/// The model a `search` of `field` finds, when it searches `ir.model` by name and writes the id of
/// the record it finds.
fn searched_ir_model(field: Node, lines: &Lines) -> Option<Spanned<String>> {
    if field.has_attribute("use") || field.attribute("model").is_some_and(|m| m != "ir.model") {
        return None;
    }
    let search = attr_value(field, "search", lines)?;
    let value = domain::searched_model(&search.value)?;
    Some(Spanned { value, pos: search.pos })
}

/// What a `model_id` field writes, as Odoo reads it: a `search`, a `ref`, then an `eval`. With
/// `true` the value is a model name, else an XML id.
fn rule_model(field: Node, lines: &Lines) -> (ActionValue, bool) {
    let opaque = (ActionValue::Opaque, false);
    if field.has_attribute("use") || field.attribute("model").is_some_and(|m| m != "ir.model") {
        return opaque;
    }
    if attr_value(field, "search", lines).is_some_and(|s| !s.value.is_empty()) {
        return searched_ir_model(field, lines).map_or(opaque, |model| (ActionValue::Literal(model), true));
    }
    if let Some(id) = attr_value(field, "ref", lines).filter(|r| !r.value.is_empty()) {
        return (ActionValue::Literal(id), false);
    }
    let Some(eval) = attr_value(field, "eval", lines) else {
        return opaque;
    };
    let id = WHOLE_EVAL_REF.captures(&eval.value).map(|c| c[1].to_owned());
    id.map_or(opaque, |value| {
        let pos = eval.pos;
        (ActionValue::Literal(Spanned { value, pos }), false)
    })
}

/// Only an `eval` or the text tells a domain without a run. What `ir.rule` reads as no domain is
/// a literal empty one.
fn rule_domain(field: Node, lines: &Lines) -> ActionValue {
    if INDIRECT_VALUE.iter().any(|a| field.has_attribute(*a)) {
        return ActionValue::Opaque;
    }
    if writes_no_domain(field) {
        let pos = lines.pos(field.range().start);
        return ActionValue::Literal(Spanned {
            value: String::new(),
            pos,
        });
    }
    literal(attr_value(field, "eval", lines).or_else(|| spec_text(field, lines)))
}

/// Whether `field` writes a false or empty domain: an empty text (an empty `eval` reads the text),
/// or an `eval` of `False`, `None` or `''`. A blank text or the text `False` is stored as written
/// and fails the domain check (18.0 `odoo/addons/base/models/ir_rule.py:61-69`).
fn writes_no_domain(field: Node) -> bool {
    match field.attribute("eval").filter(|e| !e.is_empty()) {
        Some(eval) => matches!(eval.trim(), "False" | "None" | "''" | "\"\""),
        None => !field.has_children(),
    }
}

/// The fields of an `ir.rule` that say which operations it applies to, in the order of `Perms`.
pub const PERM_FIELDS: [&str; 4] = ["perm_read", "perm_write", "perm_create", "perm_unlink"];

/// The first series that converts the string a boolean field gets from a data file (18.0
/// `odoo/tools/convert.py:196-197,424-425`, 20.0 `:226-227,457-458`). The conversion
/// (`dc18056fd018`) reaches 9.saas~13 but no earlier SaaS release, so 9.0 to 9.saas~11 store the
/// string's truth.
const BOOL_TEXT_CONVERTED: Series = Series { major: 10, minor: 0 };

/// The first series that reads an empty field as the empty string (18.0
/// `odoo/tools/convert.py:140`, 20.0 `:150`). Before, it gives `None`, which no conversion takes.
const EMPTY_TEXT_AS_STRING: Series = Series { major: 11, minor: 0 };

/// The first series in which a `replace` with `mode="inner"` puts the spec's children inside the
/// node (18.0 `odoo/tools/template_inheritance.py:213-221`, 20.0 `:214-230`), added by
/// `be43710ab8da` in saas~14.5. Before, Odoo ignores `mode` and replaces the node outright.
const INNER_REPLACE: Series = Series { major: 14, minor: 5 };

/// The first series that joins an `add` to a modifier as `(value) and (add)` or `(value) or (add)`,
/// refusing any other separator (18.0 `odoo/tools/template_inheritance.py:246-282`, 20.0
/// `:256-292`), added by `121c19d0ebdf` in saas~17.3. Before, it splits and joins as
/// `modifier::join` does.
const ADD_WRAPPED: Series = Series { major: 17, minor: 3 };

/// The operations an `ir.access` spells as letters of `operation`, in the order of `Perms`.
pub fn operation_perms(operation: &str) -> [Flag; 4] {
    ['r', 'u', 'c', 'd'].map(|letter| Flag::Set(operation.contains(letter)))
}

fn operation_flags(field: Node, lines: &Lines) -> [Flag; 4] {
    match written(field, lines) {
        WrittenValue::Text(text) => operation_perms(&text.value),
        _ => [Flag::Opaque; 4],
    }
}

/// What a `<field>` gives `group_id`, a many2one: one id, none for a false `eval`.
fn access_group(field: Node, lines: &Lines) -> RuleGroups {
    let replaced = |added| RuleGroups {
        added,
        keeps: false,
        opaque: false,
    };
    match written(field, lines) {
        WrittenValue::Ids(mut ids) if ids.len() == 1 => replaced(vec![ids.remove(0).value]),
        _ if eval_of(field).is_some_and(record_eval::is_false) => replaced(vec![]),
        _ => RuleGroups {
            added: vec![],
            keeps: false,
            opaque: true,
        },
    }
}

/// What a `<field>` gives `groups`, a many2many: only the commands of an `eval` tell it.
fn rule_groups(field: Node) -> RuleGroups {
    let linked = eval_of(field).filter(|_| !INDIRECT_VALUE.iter().any(|a| field.has_attribute(*a)));
    match linked.and_then(record_eval::linked) {
        Some(linked) => RuleGroups {
            added: linked.ids,
            keeps: linked.keeps,
            opaque: false,
        },
        None => RuleGroups {
            added: vec![],
            keeps: false,
            opaque: true,
        },
    }
}

/// The parent a `<record>` gives a server action. Odoo sets the inverse of a one2many over whatever
/// the record nested in it says, unless the enclosing id names no `ir.actions.server` record.
fn server_parent(node: Node, lines: &Lines) -> ActionValue {
    let enclosing = node.parent_element().filter(|p| p.has_tag_name("field"));
    if let Some(field) = enclosing.filter(|f| f.attribute("name") == Some("child_ids")) {
        let parent = field.parent_element();
        let parent = parent.filter(|r| r.attribute("model") == Some("ir.actions.server"));
        return literal(parent.and_then(|r| attr_value(r, "id", lines)));
    }
    let Some(field) = last_field_of(node, "parent_id") else {
        return ActionValue::Unset;
    };
    if writes_no_record(field) {
        return ActionValue::Unset;
    }
    record_ref(field, lines).map_or(ActionValue::Opaque, ActionValue::Literal)
}

/// Whether a many2one `field` writes False: by a false `eval`, or with no text before its first
/// child, read here for a comment only. Odoo casts any other text to an id, a blank one included,
/// which fails (20.0 `odoo/tools/convert.py:452`).
fn writes_no_record(field: Node) -> bool {
    let elsewhere = INDIRECT_VALUE.iter().any(|a| filled(field, a));
    let empty = field.first_child().is_none_or(|c| c.is_comment());
    !elsewhere && eval_of(field).map_or(empty, record_eval::is_false)
}

/// An `eval` that is no constant counts as false.
fn rule_active(field: Node, series: Option<Series>) -> bool {
    flag(field, series) == Flag::Set(true)
}

/// What `field` gives a boolean. A string, from the text or a string literal `eval`, reads as
/// `stored_bool` says; a string `eval` is tested before `is_false`, which takes `''` for false.
fn flag(field: Node, series: Option<Series>) -> Flag {
    if INDIRECT_VALUE.iter().any(|a| field.has_attribute(*a)) {
        return Flag::Opaque;
    }
    match field.attribute("eval") {
        Some(eval) if matches!(eval.trim(), "True" | "1") => Flag::Set(true),
        Some(eval) => match record_eval::literal_string(eval) {
            Some(text) => Flag::Set(stored_bool(&text, series)),
            None if record_eval::is_false(eval) => Flag::Set(false),
            None => Flag::Opaque,
        },
        None => match field.text().filter(|text| !text.is_empty()) {
            Some(text) => Flag::Set(stored_bool(text, series)),
            None => Flag::Set(series.is_none_or(|series| series >= EMPTY_TEXT_AS_STRING)),
        },
    }
}

/// The boolean Odoo stores for a string. From `BOOL_TEXT_CONVERTED` it tests the string untrimmed
/// against three spellings in any case, so an empty one is true; before, the field stores the
/// string's truth. An unknown series reads as the newer one.
/// An empty field is no string before `EMPTY_TEXT_AS_STRING`, and `flag` reads it apart.
fn stored_bool(text: &str, series: Option<Series>) -> bool {
    if series.is_some_and(|series| series < BOOL_TEXT_CONVERTED) {
        return !text.is_empty();
    }
    !matches!(text.to_lowercase().as_str(), "0" | "false" | "off")
}

/// The value of a field of an action that is present: a blank one holds no literal.
pub fn literal(text: Option<Spanned<String>>) -> ActionValue {
    text.filter(|t| !t.value.trim().is_empty())
        .map_or(ActionValue::Opaque, ActionValue::Literal)
}

fn is_view_row(record: &Node) -> bool {
    record.attribute("model") == Some("ir.actions.act_window.view")
}

/// Adds what a row of `view_ids` names. A row without a view names none, so Odoo still
/// looks a view up for it.
fn name_row_view(kinds: &mut Vec<String>, of_any_kind: &mut bool, row: Node) {
    if !last_field_of(row, "view_id").is_some_and(holds_record) {
        return;
    }
    let kind = last_field_of(row, "view_mode").and_then(|f| f.text()).map(str::trim);
    match kind.filter(|k| !k.is_empty()) {
        Some(kind) => kinds.push(kind.to_owned()),
        None => *of_any_kind = true,
    }
}

/// The literal type of a row of `view_ids` that names no view.
fn bare_row_kind(row: Node) -> Option<String> {
    if last_field_of(row, "view_id").is_some_and(holds_record) {
        return None;
    }
    let kind = last_field_of(row, "view_mode").and_then(char_value).flatten();
    kind.filter(|k| !k.is_empty())
}

/// `empty_json` of what `field` writes. An `eval` of `0` writes the text `0`, which is a value.
fn writes_empty_json(field: Node) -> bool {
    let cleared = eval_of(field).is_some_and(|e| matches!(e.trim(), "False" | "None"));
    cleared || char_value(field).is_some_and(|text| empty_json(&text.unwrap_or_default()))
}

/// Whether the `json_value` of an `ir.default` is no JSON, or a value that holds nothing.
pub fn empty_json(text: &str) -> bool {
    matches!(text.trim(), "" | "null" | "false")
}

fn many2one_value(field: Node, lines: &Lines) -> Many2oneValue {
    if !holds_record(field) {
        return Many2oneValue::Cleared;
    }
    match written(field, lines) {
        WrittenValue::Ids(mut ids) if ids.len() == 1 => Many2oneValue::Ref(ids.remove(0).value),
        _ => Many2oneValue::Unread,
    }
}

fn context_view_kinds(context: Option<&str>) -> Vec<String> {
    let keys = CONTEXT_VIEW_REF.captures_iter(context.unwrap_or_default());
    keys.map(|c| c[1].to_owned()).collect()
}

fn attr_value(node: Node, name: &str, lines: &Lines) -> Option<Spanned<String>> {
    let attr = node.attribute_node(name)?;
    Some(Spanned {
        value: attr.value().to_owned(),
        pos: lines.pos(attr.range_value().start),
    })
}

fn filled(node: Node, attr: &str) -> bool {
    node.attribute(attr).is_some_and(|v| !v.is_empty())
}

/// The widget `node` names. An `<attribute>` spec with an `add` or a `remove` ignores its text, and
/// a spec without text unsets the widget. A spec that locates an element adds no widget.
fn arch_widget(node: Node, lines: &Lines) -> Option<ArchWidget> {
    let (name, view) = widget_name(node, lines)?;
    let in_chatter = in_chatter(node);
    Some(ArchWidget { name, view, in_chatter })
}

/// The widget `node` names, and whether it is a `<widget>`.
fn widget_name(node: Node, lines: &Lines) -> Option<(Spanned<String>, bool)> {
    let attr = |attr| attr_value(node, attr, lines).filter(|v| !v.value.is_empty());
    match node.tag_name().name() {
        "attribute" if node.attribute("name") == Some("widget") => {
            let joined = filled(node, "add") || filled(node, "remove");
            let text = spec_raw(node, lines).filter(|t| !joined && !t.value.is_empty());
            text.map(|t| (t, false))
        }
        _ if locates(node) => None,
        "field" => attr("widget").map(|w| (w, false)),
        "widget" => attr("name").map(|w| (w, true)),
        _ => None,
    }
}

/// Whether `node` lands in a `div.oe_chatter`: one the arch adds, or one a spec locates, or an
/// element in it. A spec that puts its children before, after or in place of the chatter itself
/// leaves them out of it. A spec that locates a chatter field by its name alone goes unseen.
fn in_chatter(node: Node) -> bool {
    node.ancestors().skip(1).any(|a| {
        let around = matches!(a.attribute("position"), Some("before" | "after" | "replace"));
        if a.has_tag_name("div") && has_class(a, "oe_chatter") {
            return !(around && locates(a));
        }
        let expr = a
            .attribute("expr")
            .filter(|_| a.has_tag_name("xpath"))
            .unwrap_or_default();
        let target = expr.rsplit('/').next().unwrap_or_default();
        expr.contains("oe_chatter") && !(around && target.contains("oe_chatter"))
    })
}

/// The modifier the `<attribute>` spec `node` may leave empty: a `remove` may take its whole value,
/// and without `add` or `remove` the text replaces it.
fn emptied_modifier(node: Node) -> Option<ArchEmptied> {
    let cleared = !filled(node, "add") && node.text().unwrap_or_default().is_empty();
    let attr = MODIFIERS.into_iter().find(|a| node.attribute("name") == Some(a))?;
    (filled(node, "remove") || cleared).then(|| ArchEmptied {
        attr,
        target: spec_target(node),
    })
}

/// The element whose value an `add` of the `<attribute>` spec `node` joins. Only that value tells
/// whether the `add` stands alone, and a `remove` may empty it first.
fn joined_element(node: Node) -> Option<ArchElement> {
    if !node.has_tag_name("attribute") || !filled(node, "add") || filled(node, "remove") {
        return None;
    }
    spec_target(node)
}

/// The element the spec around the `<attribute>` `node` names.
fn spec_target(node: Node) -> Option<ArchElement> {
    let spec = node.parent_element()?;
    match spec.tag_name().name() {
        "xpath" => xpath_target(spec.attribute("expr")?),
        _ => named_elements(spec).next(),
    }
}

/// A modifier value as an arch gives it, before its arch position is known.
struct Given {
    attr: &'static str,
    value: Spanned<String>,
    added: bool,
    glue: Option<String>,
}

impl Given {
    fn plain(attr: &'static str, value: Spanned<String>) -> Self {
        Self {
            attr,
            value,
            added: false,
            glue: None,
        }
    }

    fn added(attr: &'static str, value: Spanned<String>, glue: Option<String>) -> Self {
        Self {
            attr,
            value,
            added: true,
            glue,
        }
    }
}

/// Whether Odoo takes `separator` for a modifier from `ADD_WRAPPED`, which trims it first.
fn and_or(separator: Option<&str>) -> bool {
    matches!(separator.map(str::trim), Some("and" | "or"))
}

fn identifier(name: &str) -> bool {
    let start = name.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_');
    start && name.chars().all(|c| c.is_alphanumeric() || c == '_')
}

fn read_domain(text: &str) -> Vec<String> {
    domain::parse(text).unwrap_or_default()
}

fn domain_attr(node: Node, attr: &str) -> impl Iterator<Item = String> {
    node.attribute(attr).map(read_domain).unwrap_or_default().into_iter()
}

fn group_by_attr(node: Node) -> impl Iterator<Item = String> {
    node.attribute("context")
        .map(domain::group_by)
        .unwrap_or_default()
        .into_iter()
}

fn arch_domain(
    pos: Pos,
    path: Vec<String>,
    fields: impl Iterator<Item = String>,
    validated: bool,
    view: &mut ViewFact,
) {
    let fields: Vec<Spanned<String>> = fields.map(|value| Spanned { value, pos }).collect();
    if !fields.is_empty() {
        view.domains.push(ArchDomain {
            path,
            fields,
            validated,
        });
    }
}

/// Records `node` as a locator when it is a spec, or else as an element views extending this one
/// can locate. A spec on another tag than field matches every attribute it carries, so checking one
/// that names the element is a necessary condition.
fn arch_element(node: Node, pos: Pos, path: &[String], view: &mut ViewFact) {
    old_names(node, view);
    match node.tag_name().name() {
        "xpath" => view
            .locators
            .extend(xpath_locators(node.attribute("expr").unwrap_or_default(), pos)),
        // An attribute spec can rename the element it locates; any other attribute it sets is no element.
        "attribute" => {
            if let Some(name) = renamed(node) {
                view.elements.push(name.clone());
                view.given_names.push(ArchGivenName {
                    target: spec_target(node),
                    name,
                });
            }
            view.emptied.extend(emptied_modifier(node));
        }
        _ if locates(node) => view
            .locators
            .extend(named_elements(node).take(1).map(|value| Spanned { value, pos })),
        _ => added_element(node, path, view),
    }
}

/// `node` as each attribute that names it locates it, in the order of `LOCATING_ATTRS`.
fn named_elements(node: Node) -> impl Iterator<Item = ArchElement> {
    LOCATING_ATTRS.into_iter().filter_map(move |attr| {
        Some(ArchElement {
            tag: node.tag_name().name().to_owned(),
            attr: attr.to_owned(),
            value: node.attribute(attr)?.to_owned(),
        })
    })
}

fn added_element(node: Node, path: &[String], view: &mut ViewFact) {
    let elements: Vec<ArchElement> = named_elements(node).collect();
    if elements.is_empty() {
        return;
    }
    view.elements.extend(elements.iter().cloned());
    view.valued.push(ArchValued {
        path: path.to_vec(),
        elements,
        attrs: MODIFIERS
            .into_iter()
            .filter_map(|attr| Some((attr, node.attribute(attr).filter(|v| !v.is_empty())?.to_owned())))
            .collect(),
    });
}

/// The element an `<attribute>` spec gives a new value of an attribute that locates it.
fn renamed(node: Node) -> Option<ArchElement> {
    let attr = LOCATING_ATTRS.into_iter().find(|a| node.attribute("name") == Some(a))?;
    Some(ArchElement {
        tag: spec_tag(node.parent_element()?)?.to_owned(),
        attr: attr.to_owned(),
        value: node.text()?.trim().to_owned(),
    })
}

/// Notes a spec that finds the parent's element by a `<tree>` or a `t-esc` that OD306 or OD325
/// rewrites, which keeps the tree from being fixed, and a `<tree>` the arch adds, which a `<tree>`
/// spec may find. An `<attribute>` setting `t-esc` or `t-field` puts it beside the parent's renamed
/// `t-out`, which `_compile_directive_out` reads first (20.0
/// `odoo/addons/base/models/ir_qweb.py:2476-2480`), so the child's value would be lost. A `t-raw`
/// renders nothing from saas~19.1 with or without the rename.
fn old_names(node: Node, view: &mut ViewFact) {
    if node.has_tag_name("xpath") {
        let expr = node.attribute("expr").unwrap_or_default();
        view.tree_paths |=
            XPATH_TREE.is_match(expr) || (XPATH_NAME_CALL.is_match(expr) && XPATH_TREE_STRING.is_match(expr));
        view.escape_specs |= expr.contains("t-esc");
    } else if node.has_tag_name("attribute") {
        view.escape_specs |= meets_escape(node);
    } else if locates(node) {
        view.tree_specs |= bare_tag(node, "tree");
        view.escape_specs |= bare_attr(node, "t-esc").is_some();
    } else {
        view.tree_elements |= bare_tag(node, "tree");
    }
}

/// Whether the `<attribute>` spec `node` meets a parent's `t-esc` once renamed. A `t-out` spec
/// setting plain text replaces the parent's value either way, but a non-empty `add` joins it
/// (`x,y`, not `y`), and a non-empty `remove` or an empty spec may delete it (20.0
/// `odoo/tools/template_inheritance.py:256-311`).
fn meets_escape(node: Node) -> bool {
    let name = node.attribute("name").unwrap_or_default();
    let plain = !filled(node, "add") && !filled(node, "remove") && !node.text().unwrap_or_default().is_empty();
    OUT_BESIDE_ESCAPE.contains(&name) || (name == "t-out" && !plain)
}

/// The value the `<attribute>` spec `node` gives `attr` of the element its parent spec locates.
/// None when it gives none, or an empty one, which deletes the attribute. Odoo strips each value of
/// an `add` and joins it to what the element holds, here a `?`, by the separator, a comma by
/// default: without `separator=" "` a class sticks to the one before it (18.0
/// `odoo/tools/template_inheritance.py:243-301`).
fn attribute_given(node: Node, attr: &str) -> Option<String> {
    if !node.has_tag_name("attribute") || node.attribute("name") != Some(attr) {
        return None;
    }
    let under = node.parent_element()?;
    if !spec(under) || under.attribute("position") != Some("attributes") {
        return None;
    }
    if let Some(add) = node.attribute("add").filter(|a| !a.is_empty()) {
        // Python refuses to split at an empty separator, so the file does not load.
        let separator = node.attribute("separator").unwrap_or(",");
        let added = (!separator.is_empty()).then(|| add.split(separator).map(str::trim))?;
        let added: Vec<&str> = added.filter(|a| !a.is_empty()).collect();
        return (!added.is_empty()).then(|| format!("?{separator}{}", added.join(separator)));
    }
    let text = node.text().filter(|t| !t.is_empty() && !filled(node, "remove"));
    text.map(str::to_owned)
}

/// Notes the `t-esc` and the `t-raw` that `node` gives the arch, as its own or by an `<attribute>`.
/// Odoo validates the combined arch, so one a spec only locates by is the parent's.
fn old_outputs(node: Node, pos: Pos, view: &mut ViewFact) {
    if locates(node) {
        return;
    }
    let gives = |attr| bare_attr(node, attr).is_some() || attribute_given(node, attr).is_some();
    if gives("t-esc") {
        view.escapes.push(Escape {
            diag: escape(node, pos),
            templated: node.ancestors().find_map(templated),
        });
    }
    if gives("t-raw") {
        view.raws.push(pos);
    }
}

/// Whether the view `node` opens holds templates, None when it opens none, as an HTML `<form>` in a
/// card or a `<gantt>` inside a field, which belong to the view around them.
fn templated(node: Node) -> Option<bool> {
    let tag = node.tag_name().name();
    let opens = SUBVIEWS.contains(&tag) && node.parent_element().is_some_and(|p| opens_views(p));
    opens.then_some(tag == "kanban")
}

/// Whether a view tag under `parent` opens a view. Only a root does, or a direct child of a field
/// (18.0 `odoo/addons/base/models/ir_ui_view.py:1614-1621`), so a spec must put it inside a field,
/// or where a view sits. `<data>` holds specs, which locate a view the parent opens.
fn opens_views(parent: Node) -> bool {
    if !spec(parent) {
        return parent.has_tag_name("field") || lends_children(parent);
    }
    let target = spec_tag(parent);
    if puts_inside(parent, None) {
        return target == Some("field");
    }
    target.is_some_and(|t| SUBVIEWS.contains(&t)) || beside_subview(parent, None)
}

/// OD325 on `node`. Through 19.0, `_compile_directive_out` renders the first of `t-out`, `t-field`,
/// `t-esc` and `t-raw` the element carries (18.0 `odoo/addons/base/models/ir_qweb.py:1993-2003`), so
/// beside another one the rename would repeat `t-out` or change which one renders.
fn escape(node: Node, pos: Pos) -> RawDiag {
    let mut diag = RawDiag::new(
        "OD325",
        pos,
        "the server no longer knows t-esc and renders nothing for it; write t-out",
    );
    let alone = !["t-out", "t-field", "t-raw"]
        .iter()
        .any(|a| bare_attr(node, a).is_some());
    diag.fix = alone.then(|| rename_attr(node, "t-esc", "t-out")).flatten();
    diag
}

/// Whether the text of `node` is in the document's body: what a DOCTYPE entity expands to has the
/// offsets of the entity's definition.
fn in_body(node: Node) -> bool {
    node.range().start >= node.document().root_element().range().start
}

/// The edit writing `to` over `from` at `start` of `text`, when `from` is there.
fn renaming(text: &str, start: usize, from: &str, to: &str) -> Option<Edit> {
    (text.get(start..start + from.len())? == from).then(|| Edit {
        start,
        end: start + from.len(),
        expected: from.to_owned(),
        replacement: to.to_owned(),
    })
}

/// The fix renaming element `node` to `to`, in its opening tag and its closing one if any.
fn rename_tag(node: Node, to: &str) -> Option<Fix> {
    let text = node.document().input_text();
    let (range, name) = (node.range(), node.tag_name().name());
    let open = range.start + 1;
    let ends_name = |b: &u8| matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'/' | b'>');
    if !in_body(node) || !text.as_bytes().get(open + name.len()).is_some_and(ends_name) {
        return None;
    }
    let mut edits = vec![renaming(text, open, name, to)?];
    let element = text.get(range.clone())?;
    if !element.ends_with("/>") {
        let close = element.strip_suffix('>')?.trim_end_matches([' ', '\t', '\r', '\n']);
        let start = range.start + close.strip_suffix(name)?.strip_suffix("</")?.len() + 2;
        edits.push(renaming(text, start, name, to)?);
    }
    Some(Fix::new(edits))
}

/// Whether element `node` is named `name` in no namespace. lxml names a prefixed or default-namespaced
/// `tree` `{urn}tree`, which Odoo refuses as a view root and never opens as a subview (18.0
/// `odoo/addons/base/models/ir_ui_view.py:506-513`, `:1343`; 20.0 `:621-628`, `:1714`).
fn bare_tag(node: Node, name: &str) -> bool {
    node.tag_name() == ExpandedName::from(name)
}

/// The attribute `name` of `node` in no namespace. QWeb reads a directive only from a key starting
/// with `t-`, and lxml keys a prefixed one `{urn}t-esc`, so it is written out as is (18.0
/// `odoo/addons/base/models/ir_qweb.py:1043-1046`, `:1394-1398`; 20.0 `:1465-1468`, `:1850-1854`).
/// A default namespace never applies to an attribute.
fn bare_attr<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Option<Attribute<'a, 'i>> {
    node.attributes().find(|a| a.name() == name && a.namespace().is_none())
}

/// The fix renaming attribute `from` of `node` to `to`.
fn rename_attr(node: Node, from: &str, to: &str) -> Option<Fix> {
    rename_at(node, bare_attr(node, from)?.range_qname().start, from, to)
}

/// The fix writing `to` over `from` at `start`, in the tag of `node`.
fn rename_at(node: Node, start: usize, from: &str, to: &str) -> Option<Fix> {
    in_body(node)
        .then(|| renaming(node.document().input_text(), start, from, to))
        .flatten()
        .map(Fix::single)
}

/// Whether the arch adds the field `node` with a mode `tree` that Odoo reads. It skips an x2many
/// field that is always invisible, and one whose widget draws no subview (18.0
/// `addons/web/static/src/views/form/form_controller.js:61-66`). Only its name tells a widget here,
/// so one that is not `many2many` nor ends in `one2many` counts as such.
fn adds_tree_mode(node: Node) -> bool {
    let hidden = matches!(node.attribute("invisible"), Some("1" | "True"));
    let widget = node.attribute("widget").unwrap_or_default();
    let subview = widget.is_empty() || widget == "many2many" || widget.ends_with("one2many");
    let tree = bare_attr(node, "mode").is_some_and(|mode| mode.value() == "tree");
    tree && subview && !hidden && !located(node)
}

/// The fix renaming the `mode` of an x2many field from `tree` to `list`.
fn rename_mode(field: Node) -> Option<Fix> {
    rename_at(field, bare_attr(field, "mode")?.range_value().start, "tree", "list")
}

/// The fix renaming each `tree` of a `view_mode`, or of a view's `type`, to `list`. Odoo refuses a
/// mode listed twice (18.0 `odoo/addons/base/models/ir_actions.py:293-298`, 20.0 `:283-287`), so a
/// `view_mode` that lists `list` stays.
fn listed_modes(field: Node) -> Option<Fix> {
    if INDIRECT_VALUE.iter().chain(&["eval"]).any(|a| field.has_attribute(*a)) {
        return None;
    }
    let (input, range) = plain_text(field)?;
    let modes: Vec<&str> = input[range.clone()].split(',').collect();
    if modes.iter().any(|m| m.trim() == "list") {
        return None;
    }
    let mut at = range.start;
    let mut edits = vec![];
    for mode in modes {
        let lead = mode.len() - mode.trim_start().len();
        if mode.trim() == "tree" {
            edits.extend(renaming(input, at + lead, "tree", "list"));
        }
        at += mode.len() + 1;
    }
    (!edits.is_empty()).then(|| Fix::new(edits))
}

/// The document's text and the range of the text of `field` in it, when that text is the field's
/// only content, closed by its end tag, and spelled as Odoo reads it: no entity and no CDATA.
fn plain_text<'i>(field: Node<'_, 'i>) -> Option<(&'i str, Range<usize>)> {
    let mut children = field.children();
    let node = children.next().filter(Node::is_text)?;
    let input = node.document().input_text();
    let range = node.range();
    let raw = input.get(range.clone())?;
    let spelled = node.text() == Some(raw) && !raw.contains('&');
    let closed = input[range.end..].starts_with("</");
    (spelled && closed && children.next().is_none() && in_body(node)).then_some((input, range))
}

/// Whether Odoo looks `node` up in the parent view rather than adding it: a spec, or the child of a
/// spec that `position="move"` takes from elsewhere in that view.
fn locates(node: Node) -> bool {
    spec(node) || node.attribute("position") == Some("move") && node.parent_element().is_some_and(spec)
}

/// Whether `node` is a spec of an inheriting view, which only its place tells: a spec needs no
/// `position`, and `position` elsewhere is a parameter of a `t-call` from 19.0 on. `<data>` lends
/// its children to the inheritance and locates nothing itself.
fn spec(node: Node) -> bool {
    let owner = node.ancestors().skip(1).find(|a| !a.has_tag_name("data"));
    !node.has_tag_name("data") && owner.is_some_and(inheriting_root)
}

/// Whether Odoo applies only the children of `node`, dropping all its attributes: an extending
/// `<template>`, which the loader renames `<data>` (18.0 `odoo/tools/convert.py:463-467`, 20.0
/// `:499-503`), and a `<data>` that wraps the specs of an inheriting arch, at any depth (18.0
/// `odoo/tools/template_inheritance.py:152-154`, 20.0 `:153-155`). The web client applies a
/// `<data>` under `t-inherit` as an operation instead (18.0
/// `addons/web/static/src/core/template_inheritance.js:79-83`).
fn lends_children(node: Node) -> bool {
    match node.tag_name().name() {
        "template" => node.attribute("inherit_id").is_some_and(|p| !p.is_empty()),
        "data" => node
            .ancestors()
            .skip(1)
            .find(|a| !a.has_tag_name("data"))
            .is_some_and(|owner| !owner.has_attribute("t-inherit") && inheriting_root(owner)),
        _ => false,
    }
}

/// Whether the children of `node` are specs. The last `inherit_id` of a record decides, wherever
/// it stands around the arch, as each field of a name replaces the one before.
fn inheriting_root(node: Node) -> bool {
    let record_arch = || {
        node.has_tag_name("field")
            && matches!(node.attribute("name"), Some("arch" | "arch_db"))
            && node
                .parent_element()
                .is_some_and(|r| r.has_tag_name("record") && last_field_of(r, "inherit_id").is_some_and(holds_record))
    };
    node.has_attribute("t-inherit") || node.attribute("inherit_id").is_some_and(|p| !p.is_empty()) || record_arch()
}

/// Whether a many2one field holds a record, read in the order of `written`. A `search` that may find
/// nothing and an `eval` only a run can tell count, as they are written to give one.
fn holds_record(field: Node) -> bool {
    let set = |attr: &str| field.attribute(attr).filter(|v| !v.is_empty());
    if set("search").is_some() || set("ref").is_some() {
        return true;
    }
    match set("eval") {
        Some(eval) => !record_eval::is_false(eval),
        None => field.text().is_some_and(|t| !t.trim().is_empty()),
    }
}

/// Whether an arch field writes its child elements, as Odoo reads `search`, then `ref`, then
/// `eval`, then under `type="xml"` or `"html"` the elements alone, dropping the text before the
/// first, and otherwise a `file` or that text (18.0 `odoo/tools/convert.py:80-152,390-415`).
fn arch_from_elements(field: Node) -> bool {
    let set = |attr: &str| field.attribute(attr).is_some_and(|v| !v.is_empty());
    if set("search") || set("ref") || set("eval") {
        return false;
    }
    if matches!(field.attribute("type"), Some("xml" | "html")) {
        return true;
    }
    let mut text = field.children().take_while(Node::is_text).filter_map(|t| t.text());
    !set("file") && text.all(|t| t.trim().is_empty())
}

/// The values, text, comments and processing instructions the loader serializes from an arch field
/// and rewrites ids in: each child but the text before the first, with its tail, and an element's
/// attributes in source order ahead of its content (18.0 `odoo/tools/convert.py:107-130`). An
/// instruction's target is an XML name, which holds no `%`.
fn arch_pieces<'a>(field: Node<'a, '_>) -> impl Iterator<Item = &'a str> {
    field
        .children()
        .skip_while(Node::is_text)
        .flat_map(|child| child.descendants())
        .flat_map(|n| {
            let content = n.text().filter(|_| n.is_text() || n.is_comment());
            let instruction = n.pi().and_then(|pi| pi.value);
            n.attributes().map(|a| a.value()).chain(content).chain(instruction)
        })
}

/// The string a record's char or selection field writes, such as a view's `model` or `type`, None
/// when only a run can tell. Odoo reads `search`, then `ref`, then `eval`, then the text, which a
/// `file` or a `type` other than `char` replaces (18.0 `odoo/tools/convert.py:99-152,390-415`).
fn char_value(field: Node) -> Option<Option<String>> {
    let set = |attr: &str| field.attribute(attr).filter(|v| !v.is_empty());
    if set("search").is_some() || set("ref").is_some() {
        return None;
    }
    if let Some(eval) = set("eval") {
        return record_eval::literal_string(eval).map(Some);
    }
    if set("file").is_some() || field.attribute("type").is_some_and(|t| t != "char") {
        return None;
    }
    Some(field.text().map(|t| t.trim().to_owned()))
}

/// The template a node calls by a literal name. An `<attribute name="t-call">` spec calls its text.
/// Any other node calls its `t-call` at the value, unless that locates a call of the parent view or
/// Odoo drops it with the node's other attributes. An empty, numeric, formatted or path target names
/// no template a scan can look up: Odoo reads digits as a view id, and `{{ }}` and `#{}` only at
/// render time.
pub fn t_call(node: Node, lines: &Lines) -> Option<Spanned<String>> {
    let target = if node.has_tag_name("attribute") && node.attribute("name") == Some("t-call") {
        spec_text(node, lines)?
    } else if node.has_attribute("t-call") && !locates(node) && !lends_children(node) {
        attr_value(node, "t-call", lines)?
    } else {
        return None;
    };
    literal_target(&target.value).then_some(target)
}

/// The path of a script Odoo aggregates into the bundle a template renders, by its non-empty
/// segments: a URL with no scheme nor host, outside `/web/content` (18.0
/// `odoo/addons/base/models/ir_asset.py:36-38`, 20.0 `:35-37`). As werkzeug's `url_parse` reads them,
/// a scheme is letters, digits or `+,-.` before a `:` no port number follows, and a host a non-empty
/// name after `//`.
fn aggregated(src: &str) -> Option<String> {
    let scheme = src.split_once(':').is_some_and(|(scheme, rest)| {
        let named = !scheme.is_empty()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+,-.".contains(&b));
        named && (rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()))
    });
    let host = src
        .strip_prefix("//")
        .is_some_and(|r| !r.is_empty() && !r.starts_with(['/', '?', '#']));
    if scheme || host || src.starts_with("/web/content") {
        return None;
    }
    let path: Vec<&str> = src.split('/').filter(|s| !s.is_empty()).collect();
    (!path.is_empty()).then(|| path.join("/"))
}

/// The elements of `node` that render at the top of the output, which alone Odoo reads a bundle's
/// scripts from: a `<t>` renders only its content, while a `<t t-call>` renders another template
/// and any other element keeps what it holds, as Odoo reads a template bundle before saas~14.3.
fn rendered<'a, 'i>(node: Node<'a, 'i>) -> Vec<Node<'a, 'i>> {
    let mut top = vec![];
    for child in node.children().filter(Node::is_element) {
        if child.has_tag_name("t") && child.attribute("t-call").is_none() {
            top.extend(rendered(child));
        } else {
            top.push(child);
        }
    }
    top
}

/// What an element a template adds puts in its bundle: an aggregated script, or through a literal
/// `t-call` what the called template renders.
fn asset_of(node: Node) -> Option<AssetEntry> {
    if !node.is_element() || locates(node) {
        return None;
    }
    let (directive, path) = if node.has_tag_name("script") {
        (Directive::Append, aggregated(node.attribute("src")?)?)
    } else {
        let call = node.attribute("t-call").filter(|c| literal_target(c))?;
        (Directive::Include, call.to_owned())
    };
    Some(AssetEntry {
        directive,
        target: None,
        path,
    })
}

/// What the specs of an extending template, through `<data>`, put in its bundle. A spec placed
/// against a script it locates chains its scripts from there and appends what its calls render;
/// any other spec appends, as the rendered order is out of reach.
fn extension_assets(node: Node, assets: &mut Vec<AssetEntry>) {
    for spec in node.children().filter(Node::is_element) {
        if spec.has_tag_name("data") {
            extension_assets(spec, assets);
            continue;
        }
        let added = rendered(spec).into_iter().filter_map(asset_of);
        let directive = spec_directive(spec);
        match located_script(spec).filter(|_| directive != Directive::Append) {
            Some(target) => place(added, directive, target, assets),
            None => assets.extend(added),
        }
    }
}

/// Where a spec puts its content against the node it locates, `inside` and any unknown position
/// appending.
fn spec_directive(spec: Node) -> Directive {
    match spec.attribute("position").unwrap_or("inside") {
        "before" => Directive::Before,
        "after" => Directive::After,
        "replace" => Directive::Replace,
        _ => Directive::Append,
    }
}

/// Chains the scripts of `added` from `target`, the first placed by `directive`, or `before` it for
/// a replace, then appends what its calls render. Odoo replaces a node by adding each child before
/// it, then dropping it (18.0 `odoo/tools/template_inheritance.py:208-212`, 20.0 `:209-213`), so a
/// replacing script whose path normalises to the target's keeps it. A call renders its template
/// where it stands (18.0 `odoo/addons/base/models/ir_qweb.py:2151`, 20.0 `:2632`), and before
/// saas~14.3 the bundle reads the rendered scripts in order (commit `cc0060e88960`,
/// `_get_asset_content`), so a called template rendering the target keeps it too: its include
/// comes after the remove.
fn place(added: impl Iterator<Item = AssetEntry>, directive: Directive, target: String, assets: &mut Vec<AssetEntry>) {
    let (scripts, includes): (Vec<_>, Vec<_>) = added.partition(|e| e.directive == Directive::Append);
    let replace = directive == Directive::Replace;
    let mut next = if replace { Directive::Before } else { directive };
    let mut kept = false;
    let mut anchor = target.clone();
    for mut entry in scripts {
        kept |= normal_parts(&entry.path) == normal_parts(&target);
        entry.directive = std::mem::replace(&mut next, Directive::After);
        entry.target = Some(std::mem::replace(&mut anchor, entry.path.clone()));
        assets.push(entry);
    }
    if replace && !kept {
        assets.push(AssetEntry {
            directive: Directive::Remove,
            target: None,
            path: target,
        });
    }
    assets.extend(includes);
}

/// The aggregated script a spec locates: a `<script>` spec by its `src`, or an xpath whose last step
/// names one by its `src`.
fn located_script(spec: Node) -> Option<String> {
    let src = match spec.tag_name().name() {
        "script" => spec.attribute("src")?,
        "xpath" => {
            let captures = XPATH_SCRIPT.captures(spec.attribute("expr")?.trim())?;
            captures.get(1).or_else(|| captures.get(2))?.as_str()
        }
        _ => return None,
    };
    aggregated(src)
}

/// The text of a spec as Odoo sets it, blanks included, at its first non-blank character.
fn spec_raw(node: Node, lines: &Lines) -> Option<Spanned<String>> {
    let text = node.first_child().filter(Node::is_text)?;
    let raw = text.text()?;
    Some(Spanned {
        value: raw.to_owned(),
        pos: code_pos(text, raw, raw.len() - raw.trim_start().len(), lines),
    })
}

/// The text of a spec, trimmed, at its first character.
fn spec_text(node: Node, lines: &Lines) -> Option<Spanned<String>> {
    let Spanned { value, pos } = spec_raw(node, lines)?;
    Some(Spanned {
        value: value.trim().to_owned(),
        pos,
    })
}

/// Where the byte `at` of `decoded`, the value of the node `text`, sits in the source.
fn code_pos(text: Node, decoded: &str, at: usize, lines: &Lines) -> Pos {
    lines.pos(source_offset(
        text.document().input_text(),
        text.range().start,
        decoded,
        at,
    ))
}

/// Where the byte `at` of the value of `attr`, an attribute of `node`, sits in the source.
fn attr_pos(node: Node, attr: Attribute, at: usize, lines: &Lines) -> Pos {
    lines.pos(source_offset(
        node.document().input_text(),
        attr.range_value().start,
        attr.value(),
        at,
    ))
}

/// The offset in `input` of the byte `at` of `decoded`, a text whose source opens at `start`. The
/// parser keeps no offsets past that start, so this reads the source again. CDATA markers read
/// nothing, but none is skipped at the end of `decoded`, so an error there stays on the closing one.
/// A DOCTYPE entity has no known width, so the walk stops on its `&`. It compares no characters: an
/// element text opening with such an entity starts inside the DOCTYPE, and the result then means
/// nothing.
fn source_offset(input: &str, start: usize, decoded: &str, at: usize) -> usize {
    let (mut source, mut read, mut cdata) = (start, 0, false);
    loop {
        while read < decoded.len() {
            let marker = if cdata { CDATA_END } else { CDATA };
            if !input[source..].starts_with(marker) {
                break;
            }
            source += marker.len();
            cdata = !cdata;
        }
        if read >= at {
            return source;
        }
        let step = decoded
            .get(read..)
            .and_then(|rest| source_step(&input[source..], rest, cdata));
        let Some((source_width, decoded_width)) = step else {
            return source;
        };
        source += source_width;
        read += decoded_width;
    }
}

/// The bytes the next character takes in `source` and in `decoded`, in that order. None where the
/// source stops or holds an entity of unknown width.
fn source_step(source: &str, decoded: &str, cdata: bool) -> Option<(usize, usize)> {
    if source.starts_with("\r\n") {
        return Some((2, 1));
    }
    let width = source.chars().next()?.len_utf8();
    if cdata || !source.starts_with('&') {
        return Some((width, width));
    }
    let end = source.find(';')?;
    let name = &source[1..end];
    let known = name.starts_with('#') || PREDEFINED_ENTITIES.contains(&name);
    known.then_some((end + 1, decoded.chars().next()?.len_utf8()))
}

fn literal_target(value: &str) -> bool {
    !value.trim().is_empty() && !value.bytes().all(|b| b.is_ascii_digit()) && !value.contains(['{', '/'])
}

/// The tag of the element a spec locates: its own, or an xpath's last step's.
pub fn spec_tag<'a>(spec: Node<'a, '_>) -> Option<&'a str> {
    match spec.tag_name().name() {
        "xpath" => {
            let step = spec.attribute("expr")?.rsplit('/').next()?;
            let step = step.rsplit("::").next()?;
            step.split('[').next()
        }
        tag => Some(tag),
    }
}

/// Whether a union or an `or` makes a step of an xpath optional.
fn optional_steps(expr: &str) -> bool {
    expr.contains('|') || expr.contains(" or ")
}

fn step_element(step: &Captures) -> ArchElement {
    ArchElement {
        tag: step[1].to_owned(),
        attr: step[2].to_owned(),
        value: step[3].to_owned(),
    }
}

/// The named steps of an xpath outside any `not(...)`, each of which must match some element, so
/// an expression with optional steps is not checked. A step inside `not(...)` need not exist:
/// XPath `not(...)` holds when its argument finds nothing, and Odoo evaluates the whole expression
/// with `etree.ETXPath` (18.0 `odoo/tools/template_inheritance.py:89-93`).
fn xpath_locators(expr: &str, pos: Pos) -> Vec<Spanned<ArchElement>> {
    if optional_steps(expr) {
        return vec![];
    }
    let located = |c: Captures| Spanned {
        value: step_element(&c),
        pos,
    };
    XPATH_NAMED_STEP.captures_iter(&unnegated(expr)).map(located).collect()
}

/// `expr` with each `not(...)` group blanked to spaces of the same byte length. A group left open
/// blanks to the end, as ETXPath refuses the expression anyway.
fn unnegated(expr: &str) -> String {
    let mut out = String::with_capacity(expr.len());
    let (mut kept, mut at) = (0, 0);
    while at < expr.len() {
        if matches!(expr.as_bytes()[at], b'\'' | b'"') {
            // A literal outside a group may hold `not(`, as in `@name='not(x'`.
            at = literal_end(expr, at);
        } else if let Some(open) = negation_open(expr, at) {
            let end = group_end(expr, open);
            out.push_str(&expr[kept..at]);
            out.push_str(&" ".repeat(end - at));
            (kept, at) = (end, end);
        } else {
            at += 1;
        }
    }
    out.push_str(&expr[kept..]);
    out
}

/// The offset of the `(` when a `not` call starts at `at`: no name character before it, so
/// `knot(` is no negation, and only XPath whitespace between it and the parenthesis.
fn negation_open(expr: &str, at: usize) -> Option<usize> {
    let rest = expr.get(at..)?.strip_prefix("not")?;
    let name_char = |c: char| c.is_alphanumeric() || matches!(c, '_' | '.' | '-');
    if expr[..at].chars().next_back().is_some_and(name_char) {
        return None;
    }
    let args = rest.trim_start_matches([' ', '\t', '\r', '\n']);
    args.starts_with('(').then(|| expr.len() - args.len())
}

/// The offset past the `)` that balances the `(` at `open`, or the end of `expr`.
fn group_end(expr: &str, open: usize) -> usize {
    let mut depth = 0;
    let mut at = open;
    while at < expr.len() {
        match expr.as_bytes()[at] {
            b'\'' | b'"' => {
                at = literal_end(expr, at);
                continue;
            }
            b'(' => depth += 1,
            b')' if depth == 1 => return at + 1,
            b')' => depth -= 1,
            _ => {}
        }
        at += 1;
    }
    expr.len()
}

/// The offset past the literal whose quote is at `at`. XPath 1.0 has no escapes in a literal, so
/// the next quote of the same kind closes it.
fn literal_end(expr: &str, at: usize) -> usize {
    let quote = expr.as_bytes()[at];
    expr.as_bytes()[at + 1..]
        .iter()
        .position(|&b| b == quote)
        .map_or(expr.len(), |i| at + i + 2)
}

/// The element a spec locates by one name. Odoo takes an xpath's first match, a field spec's first
/// field of the name, and any other spec's first element matching all its attributes but
/// `position` (18.0 and 20.0 `odoo/tools/template_inheritance.py:84-106`). Only a match by the
/// name alone, anywhere, is the first element of that name.
fn spec_anchor(spec: Node, segments: &[String]) -> Option<ArchAnchor> {
    if !at_anchor(segments) {
        return None;
    }
    let (element, first) = match spec.tag_name().name() {
        "xpath" => {
            let expr = spec.attribute("expr")?.trim();
            (xpath_target(expr)?, XPATH_ANYWHERE.is_match(expr))
        }
        "field" => {
            let element = ArchElement {
                tag: "field".to_owned(),
                attr: "name".to_owned(),
                value: spec.attribute("name")?.to_owned(),
            };
            (element, true)
        }
        _ => {
            let element = named_elements(spec).next()?;
            let first = spec
                .attributes()
                .all(|a| a.name() == "position" || a.name() == element.attr);
            (element, first)
        }
    };
    Some(ArchAnchor { element, first, own: 0 })
}

/// Whether a spec's content sits where its anchor does, by the path `segments` the spec adds:
/// none, or the locator of a field.
fn at_anchor(segments: &[String]) -> bool {
    match segments {
        [] => true,
        [locator] => locator.starts_with(LOCATOR),
        _ => false,
    }
}

/// The element an xpath lands on, when its last step names it. Anything after that step, such as
/// `/..` or a further predicate, lands elsewhere or on only some of the named elements.
fn xpath_target(expr: &str) -> Option<ArchElement> {
    if optional_steps(expr) {
        return None;
    }
    let step = XPATH_NAMED_STEP.captures_iter(expr).last()?;
    (step.get(0)?.end() == expr.len()).then(|| step_element(&step))
}

fn subview(path: &[String], tag: &str) -> ArchSubview {
    ArchSubview {
        path: path.to_vec(),
        tag: tag.to_owned(),
        attribute_fields: vec![],
        overwrites: vec![],
        spec: None,
        beside_located: false,
        replacing: false,
    }
}

/// What `_validate_tag_calendar` adds to the view's fields (18.0
/// `odoo/addons/base/models/ir_ui_view.py:1550-1556`, 20.0 `:1943-1949` without `date_delay`). No
/// other subview loads a field without a `<field>`.
fn attribute_fields(node: Node) -> Vec<(String, Option<&'static str>)> {
    if !node.has_tag_name("calendar") {
        return vec![];
    }
    let attributes = CALENDAR_FIELD_ATTRS
        .iter()
        .filter_map(|attr| Some((calendar_field(node.attribute(*attr)?)?, Some(*attr))));
    let filters = calendar_filters(node).map(|name| (name, None));
    attributes
        .chain(filters)
        .map(|(name, attr)| (name.to_owned(), attr))
        .collect()
}

/// The field a calendar attribute's value starts with.
fn calendar_field(value: &str) -> Option<&str> {
    value.split('.').next().filter(|name| !name.is_empty())
}

/// The names of the direct `<filter>` children of `node`, which a calendar loads as fields.
fn calendar_filters<'a>(node: Node<'a, '_>) -> impl Iterator<Item = &'a str> {
    node.children()
        .filter(|c| c.has_tag_name("filter"))
        .filter_map(|c| c.attribute("name"))
        .filter(|name| !name.is_empty())
}

/// The fields a spec at `path` makes the calendar it lands on load, as `attribute_fields` reads
/// them: the direct `<filter>` children it puts inside the calendar or beside a child of it, and
/// the calendar attributes its `<attribute>` children set, with those they overwrite (18.0
/// `odoo/tools/template_inheritance.py:225-301`, 20.0 `:235-311`).
fn calendar_extension(spec: Node, path: &[String], series: Option<Series>, pos: Pos) -> Option<ArchSubview> {
    let (on_calendar, beside_child) = calendar_target(spec)?;
    let position = spec.attribute("position");
    let sets = on_calendar && position == Some("attributes");
    let fields: Vec<(&str, Option<&'static str>)> = if sets {
        set_calendar_fields(spec).collect()
    } else if on_calendar && puts_inside(spec, series) || beside_child && matches!(position, Some("before" | "after")) {
        calendar_filters(spec).map(|name| (name, None)).collect()
    } else {
        vec![]
    };
    let overwrites: Vec<&'static str> = overwritten(spec).filter(|_| sets).collect();
    (!fields.is_empty() || !overwrites.is_empty()).then(|| ArchSubview {
        attribute_fields: fields.into_iter().map(|(name, attr)| (name.to_owned(), attr)).collect(),
        overwrites,
        spec: Some(pos),
        ..subview(path, "calendar")
    })
}

/// Whether a spec locates a calendar, and whether it locates a child of one. None for a spec that
/// is neither an xpath nor a `<calendar>`.
fn calendar_target(spec: Node) -> Option<(bool, bool)> {
    match spec.tag_name().name() {
        "calendar" => Some((true, false)),
        "xpath" => {
            let expr = spec.attribute("expr")?.trim();
            Some((XPATH_CALENDAR.is_match(expr), XPATH_CALENDAR_CHILD.is_match(expr)))
        }
        _ => None,
    }
}

/// The fields of the calendar attributes the `<attribute>` children of `spec` set, with the
/// attribute of each.
fn set_calendar_fields<'a>(spec: Node<'a, '_>) -> impl Iterator<Item = (&'a str, Option<&'static str>)> {
    calendar_attributes(spec).flat_map(|(attribute, attr)| {
        let fields = set_values(attribute).into_iter().filter_map(calendar_field);
        fields.map(move |name| (name, Some(attr)))
    })
}

/// The `<attribute>` children of `spec` that set a calendar attribute, with that attribute.
fn calendar_attributes<'a, 'i>(spec: Node<'a, 'i>) -> impl Iterator<Item = (Node<'a, 'i>, &'static str)> {
    spec.descendants()
        .filter(|a| a.has_tag_name("attribute"))
        .filter_map(|a| {
            let name = a.attribute("name")?;
            Some((a, *CALENDAR_FIELD_ATTRS.iter().find(|attr| **attr == name)?))
        })
}

/// The calendar attributes the `<attribute>` children of `spec` set to their text, which drops the
/// old value: those without a non-empty `add` or `remove`.
fn overwritten<'a>(spec: Node<'a, '_>) -> impl Iterator<Item = &'static str> {
    calendar_attributes(spec)
        .filter(|(attribute, _)| !filled(*attribute, "add") && !filled(*attribute, "remove"))
        .map(|(_, attr)| attr)
}

/// The values an `<attribute>` spec may start its attribute with. On an absent attribute, `add`
/// sets just the values it adds, and the old value comes first otherwise, so each added one counts
/// to stay on the side of silence. A `remove` alone keeps the start of what it finds.
fn set_values<'a>(attribute: Node<'a, '_>) -> Vec<&'a str> {
    match attribute.attribute("add").filter(|v| !v.is_empty()) {
        Some(added) => match attribute
            .attribute("separator")
            .filter(|s| !s.is_empty())
            .unwrap_or(",")
        {
            " " => added.split_whitespace().collect(),
            separator => added.split(separator).map(str::trim).collect(),
        },
        None if filled(attribute, "remove") => vec![],
        None => attribute.text().map(str::trim).into_iter().collect(),
    }
}

/// The path of the subview `node` opens when a spec puts it inside the field `path` locates, as a
/// `replace` with `mode="inner"` does from `INNER_REPLACE` on. Odoo reads only a field's direct
/// children on the comodel, so a subview beside the field or wrapped in another element stays on
/// the model around it. Beside a subview an xpath locates, `path` is already inside the field, and
/// the flag says the subview is put there.
fn spec_subview(node: Node, path: &[String], series: Option<Series>) -> Option<(Vec<String>, bool)> {
    if !SUBVIEWS.contains(&node.tag_name().name()) {
        return None;
    }
    let spec = node.parent_element()?;
    let Some(field) = path.last()?.strip_prefix(LOCATOR) else {
        return beside_subview(spec, series).then(|| (path.to_vec(), true));
    };
    let is_spec = spec.has_tag_name("xpath") || locates(spec);
    let opened = path.iter().map(String::as_str).chain([field]);
    (is_spec && puts_inside(spec, series)).then(|| (opened.map(str::to_owned).collect(), false))
}

/// Whether `spec` puts its children inside the node it locates, as a `replace` with `mode="inner"`
/// does from `INNER_REPLACE` on.
fn puts_inside(spec: Node, series: Option<Series>) -> bool {
    match spec.attribute("position") {
        None | Some("inside") => true,
        Some("replace") => spec.attribute("mode") == Some("inner") && series.is_none_or(|s| s >= INNER_REPLACE),
        _ => false,
    }
}

/// Whether `spec` is an xpath that puts its content where a subview of a field sits, or next to it,
/// naming the subview by its tag, or by `*` after one `/`.
/// An inner `replace` puts it inside the subview from `INNER_REPLACE` on; on an unknown series the
/// subview counts, which keeps the checks silent.
fn beside_subview(spec: Node, series: Option<Series>) -> bool {
    matches!(spec.attribute("position"), Some("before" | "after" | "replace"))
        && !(series.is_some() && puts_inside(spec, series))
        && last_subview(spec).is_some_and(|(child, tag)| SUBVIEWS.contains(&tag) || child && tag == "*")
}

/// Whether an element of the content of `spec`, not the spec itself, holds the text `$0`, where
/// Odoo puts back the node a `replace` removes (18.0 `odoo/tools/template_inheritance.py:162`, 20.0
/// `:163`).
fn puts_back(spec: Node) -> bool {
    spec.descendants()
        .skip(1)
        .any(|n| n.is_element() && n.children().any(|t| t.is_text() && t.text() == Some("$0")))
}

/// The tag of the subview an xpath `spec` replaces outright, when it names a field's direct child
/// by it. Odoo removes that node, so the field keeps only the spec's content in its place, unless
/// the content puts it back.
fn replaced_tag<'a>(spec: Node<'a, '_>, series: Option<Series>) -> Option<&'a str> {
    let (child, tag) = last_subview(spec)?;
    let outer = spec.attribute("position") == Some("replace") && !puts_inside(spec, series);
    (outer && !puts_back(spec) && child && SUBVIEWS.contains(&tag)).then_some(tag)
}

/// The node test an xpath `spec` ends on right under a field, and whether one `/` leads to it, so
/// that it names a direct child of the field.
fn last_subview<'a>(spec: Node<'a, '_>) -> Option<(bool, &'a str)> {
    let expr = spec.attribute("expr").filter(|_| spec.has_tag_name("xpath"))?;
    let captures = XPATH_LAST_SUBVIEW.captures(expr.trim())?;
    let (slashes, tag) = (captures.get(1)?.as_str(), captures.get(2)?.as_str());
    Some((slashes == "/", tag))
}

/// Extends `path` with where an xpath's target sits: the subviews it reaches into and the field it
/// locates. `around` gets those it names by tag, since only the xpath tells them apart when a field
/// holds more than one. A target no step tells the place of gets `?`.
fn xpath_steps(expr: &str, path: &mut Vec<String>, around: &mut Vec<ArchSubview>) {
    let Some(frames) = xpath_containers(expr) else {
        path.push(UNKNOWN_CONTEXT.to_owned());
        return;
    };
    let before = path.len();
    let mut located = None;
    for (at, frame) in frames.iter().enumerate() {
        match frame.place {
            FramePlace::Subview { tag, .. } => {
                path.push(frame.field.to_owned());
                if SUBVIEWS.contains(&tag) {
                    around.push(subview(path, tag));
                }
            }
            FramePlace::Field if at + 1 == frames.len() => located = Some(frame),
            FramePlace::Field | FramePlace::Unknown => {}
        }
    }
    // The steps up to a located field decide where it may be; those after it stay under it.
    let leading = located.map_or(expr, |frame| &expr[..frame.at]);
    if path.len() == before && XPATH_AMBIGUOUS.is_match(leading) {
        path.push(UNKNOWN_CONTEXT.to_owned());
    }
    if let Some(frame) = located {
        path.push(format!("{LOCATOR}{}", frame.field));
    }
}

/// Where an xpath's target sits from a field one of its steps names.
#[derive(Clone, Copy)]
enum FramePlace<'a> {
    /// On the field itself.
    Field,
    /// Under the field, in the subview whose root the step into it names, at a depth below that
    /// root, None once a `//` leaves it unknown.
    Subview { tag: &'a str, depth: Option<usize> },
    /// Left the field by an axis that may reach anywhere.
    Unknown,
}

struct Frame<'a> {
    field: &'a str,
    /// The offset of the field's step in the xpath.
    at: usize,
    place: FramePlace<'a>,
}

/// How an xpath step moves from the node before it.
enum StepMove<'a> {
    Stay,
    Child(&'a str),
    Descendant(&'a str),
    Parent,
    Sibling(&'a str),
    /// `ancestor::`, `following::` or `preceding::`, which may land in any subview or none.
    Away,
}

/// A frame for each field an xpath steps on and the target is still under, outermost first, each
/// moved by every step after it: one leaving its field by `..` or an axis is dropped. None when the
/// target may have left a subview by a way that does not tell where to.
fn xpath_containers(expr: &str) -> Option<Vec<Frame<'_>>> {
    let mut frames: Vec<Frame> = vec![];
    for (descendant, at, text) in xpath_step_texts(expr) {
        let (step, test) = step_move(descendant, text);
        frames.retain_mut(|frame| match moved(frame.place, &step) {
            Some(place) => {
                frame.place = place;
                true
            }
            None => false,
        });
        let field = XPATH_FIELD_STEP.captures(test).and_then(|c| c.get(1));
        if let Some(field) = field.filter(|f| !back_on(&frames, &step, f.as_str())) {
            frames.push(Frame {
                field: field.as_str(),
                at,
                place: FramePlace::Field,
            });
        }
    }
    let unknown = frames.iter().any(|f| matches!(f.place, FramePlace::Unknown));
    (!unknown).then_some(frames)
}

/// Whether `step`, by `parent::` or `self::`, lands on the field `field` whose frame is innermost,
/// which needs no frame of its own.
fn back_on(frames: &[Frame], step: &StepMove, field: &str) -> bool {
    let innermost = frames.last().filter(|f| matches!(f.place, FramePlace::Field));
    matches!(step, StepMove::Parent | StepMove::Stay) && innermost.is_some_and(|f| f.field == field)
}

/// Where `step` takes a frame at `place`, None when it leaves the field. A sibling of a subview's
/// root is the root of another subview of the field.
fn moved<'a>(place: FramePlace<'a>, step: &StepMove<'a>) -> Option<FramePlace<'a>> {
    match place {
        FramePlace::Unknown => Some(place),
        FramePlace::Field => match *step {
            StepMove::Stay => Some(place),
            StepMove::Child(tag) => Some(FramePlace::Subview { tag, depth: Some(0) }),
            StepMove::Descendant(tag) => Some(FramePlace::Subview { tag, depth: None }),
            _ => None,
        },
        FramePlace::Subview { tag, depth } => Some(in_subview(tag, depth, step)),
    }
}

/// Where `step` takes a frame in the subview whose root is `tag`, `depth` below it.
fn in_subview<'a>(tag: &'a str, depth: Option<usize>, step: &StepMove<'a>) -> FramePlace<'a> {
    match (depth, step) {
        (_, StepMove::Child(_)) => FramePlace::Subview {
            tag,
            depth: depth.map(|d| d + 1),
        },
        (_, StepMove::Descendant(_)) => FramePlace::Subview { tag, depth: None },
        (Some(0), StepMove::Parent) => FramePlace::Field,
        (Some(d), StepMove::Parent) => FramePlace::Subview {
            tag,
            depth: Some(d - 1),
        },
        (Some(0), StepMove::Sibling(sibling)) => FramePlace::Subview {
            tag: sibling,
            depth: Some(0),
        },
        (Some(_), StepMove::Sibling(_)) | (_, StepMove::Stay) => FramePlace::Subview { tag, depth },
        _ => FramePlace::Unknown,
    }
}

/// How an xpath step moves, and its node test with its predicates. A `//` before a step other than
/// a child one may go anywhere.
fn step_move(descendant: bool, text: &str) -> (StepMove<'_>, &str) {
    let text = text.trim();
    let (axis, test) = match text.split_once("::").filter(|(axis, _)| !axis.contains('[')) {
        Some((axis, test)) => (axis.trim(), test.trim()),
        None => ("", text),
    };
    let step = match axis_move(axis, test) {
        StepMove::Child(tag) if descendant => StepMove::Descendant(tag),
        step @ (StepMove::Child(_) | StepMove::Descendant(_)) => step,
        _ if descendant => StepMove::Away,
        step => step,
    };
    (step, test)
}

/// How a step along `axis`, empty for an abbreviated one, moves to the nodes `test` matches.
fn axis_move<'a>(axis: &str, test: &'a str) -> StepMove<'a> {
    let tag = test.split('[').next().unwrap_or_default().trim();
    match axis {
        "" if test == ".." => StepMove::Parent,
        "" if test == "." || test.starts_with('@') => StepMove::Stay,
        "" | "child" => StepMove::Child(tag),
        _ => named_axis_move(axis, tag),
    }
}

/// How a step along an axis written out, other than `child`, moves to the elements named `tag`.
fn named_axis_move<'a>(axis: &str, tag: &'a str) -> StepMove<'a> {
    match axis {
        "parent" => StepMove::Parent,
        "self" | "attribute" | "namespace" => StepMove::Stay,
        "descendant" | "descendant-or-self" => StepMove::Descendant(tag),
        "following-sibling" | "preceding-sibling" => StepMove::Sibling(tag),
        _ => StepMove::Away,
    }
}

/// The steps of an xpath at its top level, each with whether a `//` leads to it and its offset. A
/// `/` inside a predicate, a call or a literal separates nothing.
fn xpath_step_texts(expr: &str) -> Vec<(bool, usize, &str)> {
    let bytes = expr.as_bytes();
    let mut steps = vec![];
    let (mut depth, mut start, mut descendant, mut at) = (0usize, 0, false, 0);
    while at < bytes.len() {
        match bytes[at] {
            b'\'' | b'"' => {
                at = literal_end(expr, at);
                continue;
            }
            b'[' | b'(' => depth += 1,
            b']' | b')' => depth = depth.saturating_sub(1),
            b'/' if depth == 0 => {
                if !expr[start..at].trim().is_empty() {
                    steps.push((descendant, start, &expr[start..at]));
                }
                descendant = bytes.get(at + 1) == Some(&b'/');
                at += 1 + usize::from(descendant);
                start = at;
                continue;
            }
            _ => {}
        }
        at += 1;
    }
    if !expr[start..].trim().is_empty() {
        steps.push((descendant, start, &expr[start..]));
    }
    steps
}

/// Whether each match of an xpath goes through an element named `tree`, by a step outside any
/// predicate or parentheses. Those and a union may match without one, so they do not count, and a
/// step along `attribute` or `namespace` names no element.
fn steps_on_tree(expr: &str) -> bool {
    let on_tree = |step: &str| {
        let test = step.split('[').next().unwrap_or_default();
        let (axis, name) = test.split_once("::").unwrap_or(("child", test));
        name.trim() == "tree" && !matches!(axis.trim(), "attribute" | "namespace")
    };
    !expr.contains('|') && xpath_step_texts(expr).into_iter().any(|(_, _, step)| on_tree(step))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn analyze(text: &str) -> DataFacts {
        super::analyze(text, None)
    }

    /// What the first field a record with the given field elements keeps ends on.
    fn write_of(fields: &str) -> String {
        let facts = analyze(&format!("<odoo><record id=\"r\" model=\"m\">{fields}</record></odoo>"));
        match &facts.writes[0].fields[0].value {
            WrittenValue::Ids(ids) => ids.iter().map(|i| i.value.as_str()).collect::<Vec<_>>().join(","),
            WrittenValue::Text(text) => format!("text:{}", text.value),
            WrittenValue::Model(model) => format!("model:{}", model.value),
            WrittenValue::Opaque => "opaque".to_owned(),
        }
    }

    fn first_write(data: &str) -> RecordWrite {
        analyze(&format!("<odoo>{data}</odoo>")).writes.swap_remove(0)
    }

    #[test]
    fn a_diagram_keeps_its_fields_as_elements_to_locate_and_none_to_check() {
        let arch = r#"<diagram>
            <node object="n"><field name="kind"/></node>
            <arrow object="a"><field name="signal"/></arrow>
            <field name="direct"/>
        </diagram>"#;
        let facts = analyze(&format!(
            r#"<odoo><record id="v" model="ir.ui.view"><field name="arch" type="xml">{arch}</field></record></odoo>"#
        ));
        let view = &facts.views[0];
        assert!(view.fields.is_empty());
        let located = view.elements.iter().map(|e| e.value.as_str());
        assert_eq!(located.collect::<Vec<_>>(), ["kind", "signal", "direct"]);
    }

    #[test]
    fn a_search_of_ir_model_by_name_writes_that_model() {
        let search = r#"search="[('model', '=', 'res.partner')]""#;
        assert_eq!(write_of(&format!("<field name=\"f\" {search}/>")), "model:res.partner");
        assert_eq!(
            write_of(&format!("<field name=\"f\" model=\"ir.model\" {search}/>")),
            "model:res.partner"
        );
        assert_eq!(
            write_of(&format!("<field name=\"f\" model=\"res.users\" {search}/>")),
            "opaque"
        );
        assert_eq!(write_of(&format!("<field name=\"f\" use=\"id\" {search}/>")), "opaque");
        assert_eq!(write_of(r#"<field name="f" search="[('name', '=', 'x')]"/>"#), "opaque");
    }

    #[test]
    fn places_a_write_at_its_record() {
        let write = first_write("\n  <record id=\"r\" model=\"m\"/>");
        assert_eq!(write.pos, Pos { line: 2, col: 3 });
    }

    #[test]
    fn a_later_field_of_a_name_decides_whether_it_adds() {
        let incremental = |fields: &str| {
            let write = first_write(&format!("<record id=\"r\" model=\"m\">{fields}</record>"));
            write.fields[0].incremental
        };
        assert!(incremental(r#"<field name="f" eval="[(4, ref('a'))]"/>"#));
        assert!(incremental(r#"<field name="f" ref="" eval="[(0, 0, {})]"/>"#));
        assert!(incremental(r#"<field name="f"><record model="n"/></field>"#));
        assert!(incremental(
            r#"<field name="f" ref="a"/><field name="f" eval="[(3, 1)]"/>"#
        ));
        assert!(!incremental(
            r#"<field name="f" eval="[(3, 1)]"/><field name="f" ref="a"/>"#
        ));
        assert!(!incremental(r#"<field name="f" eval="[(6, 0, [])]"/>"#));
        assert!(!incremental(r#"<field name="f" ref="a" eval="[(4, 1)]"/>"#));
        assert!(!incremental(r#"<field name="f" search="[]" eval="[(4, 1)]"/>"#));
        assert!(!incremental(r#"<field name="f">[(4, 1)]</field>"#));
    }

    #[test]
    fn reads_the_context_of_a_record_and_of_its_roots() {
        let text = r#"<odoo context="{'default_a': 1}"><data context="{'default_b': 1}">
            <record model="m" context="{'default_c': 1, 'other': 2}">
                <field name="f"><record model="n" context="{'default_d': ref('x')}"/></field>
            </record>
        </data></odoo>"#;
        let facts = analyze(text);
        assert_eq!(facts.writes[0].context_defaults, ["c", "b", "a"]);
        assert_eq!(facts.writes[1].context_defaults, ["d", "b", "a"]);
        assert!(first_write(r#"<record model="m"/>"#).context_defaults.is_empty());
    }

    #[test]
    fn only_the_root_around_a_record_numbers_it() {
        let numbered = |text: &str| -> Vec<bool> { analyze(text).writes.iter().map(|w| w.auto_sequence).collect() };
        let nested = r#"<record model="m"><field name="f"><record model="n"/></field></record>"#;
        for (value, on) in [
            ("1", true),
            ("yes", true),
            ("0", false),
            (" False ", false),
            (" ", false),
            ("", false),
        ] {
            let text = format!("<odoo auto_sequence=\"{value}\">{nested}</odoo>");
            assert_eq!(numbered(&text), [on, on], "{value}");
        }
        assert_eq!(numbered(&format!("<odoo>{nested}</odoo>")), [false, false]);
        let roots = |outer: &str, inner: &str| {
            numbered(&format!(
                r#"<odoo {outer}><data {inner}><record model="m"/></data><record model="m"/></odoo>"#
            ))
        };
        assert_eq!(roots(r#"auto_sequence="1""#, ""), [false, true]);
        assert_eq!(roots("", r#"auto_sequence="1""#), [true, false]);
    }

    #[test]
    fn reads_the_user_and_the_company_a_record_loads_for() {
        let record = |attr: &str| first_write(&format!("<record model=\"m\" {attr}/>")).other_env;
        for attr in [
            r#"uid="u""#,
            r#"context="{'allowed_company_ids': [ref('c')]}""#,
            r#"context=" dict(allowed_company_ids=[1])""#,
            r#"context="{'lang': 'fr_FR', **{'a': 1}}""#,
            r#"context="text""#,
        ] {
            assert!(record(attr), "{attr}");
        }
        for attr in [
            "",
            r#"uid="" context="" "#,
            r#"context="{}""#,
            r#"context="{'lang': 'allowed_company_ids'}""#,
        ] {
            assert!(!record(attr), "{attr}");
        }
        let nested = r#"<record model="m" uid="u"><field name="f"><record model="n"/></field></record>"#;
        let other_env = |text: &str| -> Vec<bool> { analyze(text).writes.iter().map(|w| w.other_env).collect() };
        assert_eq!(other_env(&format!("<odoo>{nested}</odoo>")), [true, false]);
        assert_eq!(other_env(&format!(r#"<odoo uid="u">{nested}</odoo>"#)), [true, true]);
        let data = r#"<odoo><data uid="u"><record model="m"/></data><record model="m"/></odoo>"#;
        assert_eq!(other_env(data), [true, false]);
    }

    #[test]
    fn reads_forcecreate_as_odoo_does() {
        let no_create = |attr: &str| first_write(&format!("<record model=\"m\" {attr}/>")).no_create;
        for off in ["0", "False", "false", " OFF "] {
            assert!(no_create(&format!("forcecreate=\"{off}\"")), "{off}");
        }
        for on in ["", " ", "1", "True", "x"] {
            assert!(!no_create(&format!("forcecreate=\"{on}\"")), "{on}");
        }
        assert!(!no_create(""));
    }

    #[test]
    fn reads_the_field_of_an_ir_default() {
        let default_of = |function: &str| {
            let fact = analyze(&format!("<odoo>{function}</odoo>")).defaults.pop()?;
            assert_eq!((fact.field, fact.empty), (Many2oneValue::Unread, Some(false)));
            fact.names
        };
        let found = Some((Some("a.b".to_owned()), "c".to_owned()));
        let set = r#"model="ir.default" name="set""#;
        assert_eq!(
            default_of(&format!(r#"<function {set} eval="('a.b', 'c', ref('d'))"/>"#)),
            found
        );
        assert_eq!(default_of(&format!(r#"<function {set} eval="['a.b', 'c']"/>"#)), found);
        assert_eq!(
            default_of(&format!(
                r#"<function {set}><value>a.b</value><value>c</value><value name="user_id">1</value></function>"#
            )),
            found
        );
        assert_eq!(
            default_of(&format!(
                r#"<function {set} eval="('a.b',)"><value>c</value></function>"#
            )),
            found
        );
        assert_eq!(default_of(&format!(r#"<function {set} eval="(name, 'c')"/>"#)), None);
        assert_eq!(default_of(&format!(r#"<function {set} eval="('a.b',)"/>"#)), None);
        assert_eq!(
            default_of(r#"<function model="ir.default" name="other" eval="('a.b', 'c')"/>"#),
            None
        );
        assert_eq!(
            default_of(r#"<function model="x" name="set" eval="('a.b', 'c')"/>"#),
            None
        );
    }

    #[test]
    fn reads_an_ir_default_record() {
        let fact = |fields: &str| {
            let record = format!(r#"<odoo><record id="d" model="ir.default">{fields}</record></odoo>"#);
            analyze(&record).defaults.remove(0)
        };
        let bare = fact("");
        assert_eq!((bare.id.as_deref(), bare.pos.col), (Some("d"), 7));
        assert_eq!((bare.field, bare.names), (Many2oneValue::Unset, None));
        assert_eq!((bare.user, bare.company), (Many2oneValue::Unset, Many2oneValue::Unset));
        assert_eq!((bare.empty, bare.conditional), (None, None));

        let by_ref = || Many2oneValue::Ref("f".to_owned());
        assert_eq!(fact(r#"<field name="field_id" ref="f"/>"#).field, by_ref());
        assert_eq!(fact(r#"<field name="field_id" eval="ref('f')"/>"#).field, by_ref());
        let by_search = fact(r#"<field name="field_id" search="[('model', '=', 'a.b'), ('name', '=', 'c')]"/>"#);
        assert_eq!(by_search.field, Many2oneValue::Unread);
        assert_eq!(by_search.names, Some((Some("a.b".to_owned()), "c".to_owned())));
        let by_run = fact(r#"<field name="field_id" model="ir.model.fields" eval="obj()._get('a.b', 'c').id"/>"#);
        assert_eq!((by_run.field, by_run.names), (Many2oneValue::Unread, None));

        let holders = fact(r#"<field name="user_id" ref="u"/><field name="company_id" eval="False"/>"#);
        assert_eq!(holders.user, Many2oneValue::Ref("u".to_owned()));
        assert_eq!(holders.company, Many2oneValue::Cleared);

        let empty = |value: &str| fact(&format!(r#"<field name="json_value"{value}"#)).empty;
        for value in [
            ">null</field>",
            "> false </field>",
            "/>",
            r#" eval="False"/>"#,
            r#" eval="'null'"/>"#,
        ] {
            assert_eq!(empty(value), Some(true), "{value}");
        }
        for value in [
            r#">"x"</field>"#,
            ">0</field>",
            r#" eval="0"/>"#,
            r#" eval="json.dumps(False)"/>"#,
        ] {
            assert_eq!(empty(value), Some(false), "{value}");
        }

        let conditional = |value: &str| fact(&format!(r#"<field name="condition"{value}"#)).conditional;
        for value in [">a=1</field>", "/>", r#" eval="'a=1'"/>"#] {
            assert_eq!(conditional(value), Some(true), "{value}");
        }
        for value in [r#" eval="False"/>"#, r#" eval="text"/>"#] {
            assert_eq!(conditional(value), Some(false), "{value}");
        }
    }

    #[test]
    fn reads_a_written_value_in_the_order_of_odoo() {
        assert_eq!(write_of(r#"<field name="f" search="[]" ref="a"/>"#), "opaque");
        assert_eq!(
            write_of(r#"<field name="f" search="" ref="a" eval="ref('b')">c</field>"#),
            "a"
        );
        assert_eq!(write_of(r#"<field name="f" ref="" eval="ref('b')">c</field>"#), "b");
        assert_eq!(write_of(r#"<field name="f" eval="" type="char">c</field>"#), "opaque");
        assert_eq!(write_of(r#"<field name="f" eval="" >c</field>"#), "text:c");
        assert_eq!(write_of(r#"<field name="f"> c </field>"#), "text: c ");
    }

    #[test]
    fn takes_the_values_only_a_run_tells_as_opaque() {
        assert_eq!(write_of(r#"<field name="f"/>"#), "opaque");
        assert_eq!(write_of(r#"<field name="f"><!-- c -->d</field>"#), "opaque");
        assert_eq!(write_of(r#"<field name="f" type="int">1</field>"#), "opaque");
        assert_eq!(write_of(r#"<field name="f" file="a.txt">c</field>"#), "opaque");
        assert_eq!(write_of(r#"<field name="f" eval="1 + 1"/>"#), "opaque");
    }

    #[test]
    fn writes_the_last_field_of_a_name() {
        assert_eq!(write_of(r#"<field name="f" ref="a"/><field name="f" ref="b"/>"#), "b");
        assert_eq!(
            write_of(r#"<field name="f" ref="a"/><field name="f" eval="False"/>"#),
            "opaque"
        );
    }

    #[test]
    fn writes_a_nested_record_after_the_one_that_holds_it() {
        let facts = analyze(
            r#"<odoo><record id="p" model="m"><field name="line_ids">
                <record id="c" model="n"><field name="x" ref="a"/></record>
            </field></record></odoo>"#,
        );
        assert_eq!(facts.writes[0].id.as_deref(), Some("p"));
        assert_eq!(facts.writes[0].nested_in, None);
        assert_eq!(facts.writes[1].id.as_deref(), Some("c"));
        assert_eq!(
            facts.writes[1].nested_in,
            Some(Enclosing {
                model: "m".to_owned(),
                field: "line_ids".to_owned(),
                id: facts.writes[0].id.clone(),
                named: None
            })
        );
    }

    #[test]
    fn reads_the_fields_the_last_value_of_field_id_writes() {
        let rows = |fields: &str| {
            let facts = analyze(&format!(
                r#"<odoo><record id="m" model="ir.model"><field name="model"> x_m </field>{fields}</record></odoo>"#
            ));
            let around = |row: &RecordWrite| {
                let around = row.nested_in.as_ref().unwrap();
                assert_eq!((around.model.as_str(), around.field.as_str()), ("ir.model", "field_id"));
                assert_eq!(
                    (around.id.as_deref(), around.named.as_deref()),
                    (Some("m"), Some("x_m"))
                );
                row.fields.len()
            };
            facts.field_rows.iter().map(around).collect::<Vec<_>>()
        };
        let command = r#"eval="[(0, 0, {'name': 'x_a', 'ttype': 'char'}), (0, 0, {})]""#;
        let field = |attrs: &str| format!(r#"<field name="field_id" {attrs}/>"#);
        assert_eq!(rows(&field(command)), [2, 0]);
        let nested = r#"<field name="field_id"><record model="ir.model.fields"/></field>"#;
        assert_eq!(rows(&(field(command) + nested)), [2, 0]);
        for none in [
            nested.to_owned(),
            field(command) + &field(r#"eval="[]""#),
            field(&format!(r#"ref="f" {command}"#)),
            field(&format!(r#"search="[]" {command}"#)),
            format!(r#"<field name="info" {command}/>"#),
        ] {
            assert!(rows(&none).is_empty(), "{none}");
        }
    }

    #[test]
    fn gives_each_shorthand_its_model() {
        let facts = analyze(
            r#"<odoo><template id="t"><div/></template><menuitem id="m"><menuitem id="n"/></menuitem>
            <act_window id="w" name="w" res_model="x"/><report id="p" model="x" name="n" string="s"/>
            <asset id="a"/><record id="r" model="x"/></odoo>"#,
        );
        let def = |d: &XmlDef| (d.id.clone(), d.model.clone().unwrap_or_default(), d.themed);
        let found: Vec<_> = facts.defs.iter().map(def).collect();
        let expected = [
            ("t", "ir.ui.view", true),
            ("m", "ir.ui.menu", false),
            ("n", "ir.ui.menu", false),
            ("w", "ir.actions.act_window", false),
            ("p", "ir.actions.report", false),
            ("a", "ir.asset", true),
            ("r", "x", false),
        ];
        assert_eq!(found, expected.map(|(i, m, t)| (i.to_owned(), m.to_owned(), t)));
    }

    #[test]
    fn reads_the_fields_a_tag_spells_out() {
        let spelled = |tags: &str| {
            let facts = analyze(&format!("<odoo>{tags}</odoo>"));
            facts.defs.last().unwrap().spelled.join(" ")
        };
        let cases = [
            (r#"<menuitem id="a"/>"#, ""),
            (
                r#"<menuitem id="a" name="A" action="b" sequence="1" active="0" groups="g"/>"#,
                "name action sequence active",
            ),
            (
                r#"<menuitem id="a" name="" action="" parent="" web_icon="i"/>"#,
                "web_icon",
            ),
            (r#"<menuitem id="a" parent="b" web_icon="i"/>"#, "parent_id"),
            (
                r#"<menuitem id="b"><menuitem id="a" web_icon="i"/></menuitem>"#,
                "parent_id",
            ),
            (
                r#"<report id="a" string="A" model="m" name="t" groups="g" menu="False" multi=""/>"#,
                "name model report_name",
            ),
            (
                r#"<report id="a" file="f" paperformat="p" usage="u" attachment="b" multi="True"/>"#,
                "report_file report_rml paperformat_id multi usage attachment",
            ),
            (
                r#"<act_window id="a" name="A" res_model="m" view_mode="form" limit="" groups="g"/>"#,
                "name res_model view_mode",
            ),
            (
                r#"<act_window id="a" binding_model="m" binding_type="report" binding_views=""/>"#,
                "binding_model_id binding_type binding_view_types",
            ),
            (r#"<act_window id="a" binding_type="report" binding_views="form"/>"#, ""),
            (
                r#"<act_window id="a" src_model="m" key2="client_print_multi"/>"#,
                "src_model binding_model_id binding_type",
            ),
            (r#"<template id="a"> <!-- empty --> </template>"#, ""),
            (r#"<template id="a" t-call="b"/>"#, "arch"),
            (r#"<template id="a" t-call="b" inherit_id="c"/>"#, "inherit_id"),
            (r#"<template id="a">text</template>"#, "arch"),
            (
                r#"<template id="a" name="" inherit_id="" key="k" priority="1" track="1"><p/></template>"#,
                "name key priority inherit_id track arch",
            ),
            (
                r#"<template id="a" active="False" customize_show="1" primary="True" groups="g"/>"#,
                "active mode groups_id group_ids",
            ),
            (r#"<template id="a" active="0" primary="False" groups=""/>"#, ""),
            (
                r#"<asset id="a" name="A" active="True"><bundle directive="after">b</bundle><path>p</path>
                <field name="sequence">1</field></asset>"#,
                "name active bundle directive path sequence",
            ),
            (r#"<asset id="a" active="1"><bundle>b</bundle></asset>"#, "bundle"),
            (r#"<record id="a" model="m"><field name="name">A</field></record>"#, ""),
        ];
        for (tags, fields) in cases {
            assert_eq!(spelled(tags), fields, "{tags}");
        }
    }

    fn calls(arch: &str) -> Vec<(String, u32, u32)> {
        let facts = analyze(&format!("<odoo>\n<template id=\"x\">{arch}</template>\n</odoo>"));
        let view = &facts.views[0];
        let pos = |c: &Spanned<String>| (c.value.clone(), c.pos.line, c.pos.col);
        view.calls.iter().map(pos).collect()
    }

    #[test]
    fn reads_a_literal_t_call_at_its_value() {
        assert_eq!(calls(r#"<t t-call="web.layout"/>"#), [("web.layout".to_owned(), 2, 29)]);
        assert_eq!(calls(r#"<t t-call="local"/>"#), [("local".to_owned(), 2, 29)]);
    }

    #[test]
    fn reads_an_attribute_spec_at_its_text() {
        let spec =
            "<xpath expr=\"//t\" position=\"attributes\"><attribute name=\"t-call\">\n  a.b\n</attribute></xpath>";
        assert_eq!(calls(spec), [("a.b".to_owned(), 3, 3)]);
    }

    #[test]
    fn skips_targets_only_a_render_can_tell() {
        for target in ["", "  ", "33", "{{ x }}", "a.#{x}", "a/templates/b.xml"] {
            assert_eq!(calls(&format!(r#"<t t-call="{target}"/>"#)), [], "{target}");
        }
        assert_eq!(calls(r#"<attribute name="t-call"> </attribute>"#), []);
    }

    fn view(data: &str) -> ViewFact {
        analyze(&format!("<odoo>{data}</odoo>")).views.swap_remove(0)
    }

    fn call_names(view: &ViewFact) -> Vec<&str> {
        view.calls.iter().map(|c| c.value.as_str()).collect()
    }

    fn located_values(view: &ViewFact) -> Vec<String> {
        let shown = |l: &Spanned<ArchElement>| format!("{}[{}={}]", l.value.tag, l.value.attr, l.value.value);
        view.locators.iter().map(shown).collect()
    }

    fn extension(arch: &str) -> ViewFact {
        view(&format!(r#"<template id="x" inherit_id="y">{arch}</template>"#))
    }

    #[test]
    fn a_spec_locates_a_call_and_its_content_calls() {
        let spec = extension(r#"<t t-call="a.old" position="replace"><t t-call="a.new" position="'top'"/></t>"#);
        assert_eq!(call_names(&spec), ["a.new"]);
        assert_eq!(located_values(&spec), ["t[t-call=a.old]"]);
    }

    #[test]
    fn a_spec_needs_no_position() {
        let spec = extension(r#"<t t-call="a.old"/><div name="b"/>"#);
        assert_eq!(call_names(&spec), [""; 0]);
        assert_eq!(located_values(&spec), ["t[t-call=a.old]", "div[name=b]"]);
    }

    #[test]
    fn an_attribute_of_a_spec_on_a_call_still_calls() {
        let spec =
            extension(r#"<t t-call="a.old" position="attributes"><attribute name="t-call">a.new</attribute></t>"#);
        assert_eq!(call_names(&spec), ["a.new"]);
        assert!(spec.elements.iter().any(|e| e.attr == "t-call" && e.value == "a.new"));
        let unwrapped = extension(r#"<attribute name="t-call">a.new</attribute>"#);
        assert_eq!(call_names(&unwrapped), ["a.new"]);
    }

    #[test]
    fn a_moved_call_locates_and_a_deeper_one_is_content() {
        let moved = r#"<xpath expr="//a" position="after"><t t-call="a.moved" position="move"/></xpath>"#;
        let spec = extension(moved);
        assert_eq!(call_names(&spec), [""; 0]);
        assert_eq!(located_values(&spec), ["t[t-call=a.moved]"]);
        let deeper = r#"<xpath expr="//a"><div><t t-call="a.kept" position="move"/></div></xpath>"#;
        assert_eq!(call_names(&extension(deeper)), ["a.kept"]);
    }

    /// The assets of a template as `directive:target>path`.
    fn assets(view: &ViewFact) -> Vec<String> {
        let shown = |a: &AssetEntry| format!("{:?}:{}>{}", a.directive, a.target.as_deref().unwrap_or(""), a.path);
        view.assets.iter().map(shown).collect()
    }

    #[test]
    fn a_root_template_lists_its_aggregated_scripts_and_calls_in_order() {
        let root = view(
            r#"<template id="x"><t t-call="web._helpers"/><script src="/a/static/src/a.js"/>
            <script src="https://cdn.example.com/x.js"/><script src="//cdn.example.com/y.js"/>
            <script src="/web/content/12"/><script src="a/static/src/b.js"/><script/><script src="data:x"/>
            <t t-if="debug"><script src="/a//static/src/d.js"/></t><script src="///a/static/src/e.js"/>
            <div><script type="text/javascript" src="/a/static/src/c.js"/></div><t t-call="{{ name }}"/>
            <t t-call="a.layout"><script src="/a/static/src/body.js"/></t></template>"#,
        );
        assert_eq!(
            assets(&root),
            [
                "Include:>web._helpers",
                "Append:>a/static/src/a.js",
                "Append:>a/static/src/b.js",
                "Append:>a/static/src/d.js",
                "Append:>a/static/src/e.js",
                "Include:>a.layout",
            ]
        );
        let called = view(r#"<template id="x" t-call="web.layout"/>"#);
        assert_eq!(assets(&called), ["Include:>web.layout"]);
    }

    #[test]
    fn an_extension_places_its_scripts_against_the_script_a_spec_locates() {
        let spec = extension(
            r#"<xpath expr="." position="inside"><script src="/a/static/src/in.js"/><t t-call="a.more"/></xpath>
            <xpath expr="//script[@src='/web/static/src/x.js']" position="after">
                <script src="/a/static/src/one.js"/><script src="/a/static/src/two.js"/>
            </xpath>
            <data><script src="/web/static/src/y.js" position="before"><script src="/a/static/src/b.js"/></script></data>
            <xpath expr="//script[@src=&quot;/web/static/src/z.js&quot;]" position="replace">
                <script src="/a/static/src/z.js"/>
            </xpath>
            <xpath expr="//script[@src='/web/static/src/gone.js']" position="replace"/>
            <xpath expr="//script[last()]" position="after"><script src="/a/static/src/last.js"/></xpath>
            <script src="/web/static/src/kept.js" position="replace"><script src="/web/static/src/kept.js"/></script>
            <script src="/web/static/src/called.js" position="replace"><t t-call="a.again"/><script src="/a/static/src/c.js"/></script>"#,
        );
        assert_eq!(
            assets(&spec),
            [
                "Append:>a/static/src/in.js",
                "Include:>a.more",
                "After:web/static/src/x.js>a/static/src/one.js",
                "After:a/static/src/one.js>a/static/src/two.js",
                "Before:web/static/src/y.js>a/static/src/b.js",
                "Before:web/static/src/z.js>a/static/src/z.js",
                "Remove:>web/static/src/z.js",
                "Remove:>web/static/src/gone.js",
                "Append:>a/static/src/last.js",
                "Before:web/static/src/kept.js>web/static/src/kept.js",
                "Before:web/static/src/called.js>a/static/src/c.js",
                "Remove:>web/static/src/called.js",
                "Include:>a.again",
            ]
        );
        // The bundle loads a path by its normalised parts, so a `.` part still names the target.
        let dotted = extension(
            r#"<script src="/web/static/src/kept.js" position="replace"><script src="/web/static/src/./kept.js"/></script>"#,
        );
        assert_eq!(
            assets(&dotted),
            ["Before:web/static/src/kept.js>web/static/src/./kept.js"]
        );
    }

    #[test]
    fn a_located_script_or_call_adds_nothing() {
        let spec = extension(
            r#"<t t-call="web._helpers" position="replace"/><script src="/web/static/src/x.js" position="attributes">
            <attribute name="src">/a/static/src/x.js</attribute></script>"#,
        );
        assert!(spec.assets.is_empty());
    }

    #[test]
    fn a_position_in_a_plain_template_is_a_parameter() {
        let plain = view(r#"<template id="x"><t t-call="a.b" position="'top'"/></template>"#);
        assert_eq!(call_names(&plain), ["a.b"]);
        assert!(plain.locators.is_empty());
        let unset = view(r#"<template id="x" inherit_id=""><t t-call="a.b"/></template>"#);
        assert_eq!(call_names(&unset), ["a.b"]);
    }

    #[test]
    fn a_data_wrapper_lends_its_children_whatever_the_order_of_the_fields() {
        for field in ["arch", "arch_db"] {
            let arch = format!(
                r#"<field name="{field}" type="xml"><data><data><t t-call="a.old" position="replace"/></data></data></field>"#
            );
            let spec = view(&format!(
                r#"<record id="x" model="ir.ui.view">{arch}<field name="inherit_id" ref="y"/></record>"#
            ));
            assert_eq!(call_names(&spec), [""; 0]);
            assert_eq!(located_values(&spec), ["t[t-call=a.old]"]);
        }
    }

    #[test]
    fn the_root_of_an_extending_arch_is_a_spec() {
        let spec = view(
            r#"<record id="x" model="ir.ui.view"><field name="inherit_id" ref="y"/><field name="arch" type="xml"><t t-call="a.old"/></field></record>"#,
        );
        assert_eq!(call_names(&spec), [""; 0]);
        assert_eq!(located_values(&spec), ["t[t-call=a.old]"]);
    }

    #[test]
    fn a_record_without_a_parent_holds_no_specs() {
        for unset in [r#"eval="False""#, r#"eval="None""#, r#"ref="""#, ""] {
            let inherit = format!(r#"<field name="inherit_id" {unset}/>"#);
            let arch = r#"<field name="arch" type="xml"><t t-call="a.b"/></field>"#;
            for fields in [format!("{inherit}{arch}"), format!("{arch}{inherit}")] {
                let root = view(&format!(r#"<record id="x" model="ir.ui.view">{fields}</record>"#));
                assert_eq!(call_names(&root), ["a.b"]);
                assert!(root.locators.is_empty());
                assert!(root.elements.iter().any(|e| e.attr == "t-call" && e.value == "a.b"));
                assert_eq!(root.inherit, None);
            }
        }
    }

    #[test]
    fn a_record_with_a_parent_holds_specs_however_it_writes_it() {
        for inherit in [
            r#"<field name="inherit_id" eval="ref('y')"/>"#,
            r#"<field name="inherit_id" ref="" eval="ref('y')"/>"#,
            r#"<field name="inherit_id" model="ir.ui.view" search="[('key', '=', 'y')]"/>"#,
            r#"<field name="inherit_id">12</field>"#,
        ] {
            let spec = view(&format!(
                r#"<record id="x" model="ir.ui.view">{inherit}<field name="arch" type="xml"><t t-call="a.old"/></field></record>"#
            ));
            assert_eq!(call_names(&spec), [""; 0]);
            assert_eq!(located_values(&spec), ["t[t-call=a.old]"]);
        }
    }

    #[test]
    fn a_field_of_a_view_named_arch_holds_no_specs() {
        let form = view(
            r#"<record id="x" model="ir.ui.view"><field name="arch" type="xml"><form><field name="inherit_id"/><field name="arch"><t t-call="a.b"/></field></form></field></record>"#,
        );
        assert_eq!(call_names(&form), ["a.b"]);
    }

    #[test]
    fn the_last_inherit_id_decides_the_specs() {
        let arch = r#"<field name="arch" type="xml"><t t-call="a.b"/></field>"#;
        let record = |first: &str, second: &str, arch_first: bool| {
            let inherit = format!(r#"<field name="inherit_id" {first}/><field name="inherit_id" {second}/>"#);
            let fields = if arch_first {
                format!("{arch}{inherit}")
            } else {
                format!("{inherit}{arch}")
            };
            view(&format!(r#"<record id="x" model="ir.ui.view">{fields}</record>"#))
        };
        for arch_first in [false, true] {
            let b = record(r#"ref="a""#, r#"ref="b""#, arch_first);
            assert_eq!(b.inherit.as_deref(), Some("b"));
            assert_eq!(located_values(&b), ["t[t-call=a.b]"]);
            assert_eq!(b.primary, Some(false));
            assert!(!b.unread_parent);
            let unset = record(r#"ref="y""#, r#"eval="False""#, arch_first);
            assert_eq!(call_names(&unset), ["a.b"]);
            assert!(unset.locators.is_empty());
            let set = record(r#"eval="False""#, r#"ref="y""#, arch_first);
            assert_eq!(call_names(&set), [""; 0]);
            assert_eq!(located_values(&set), ["t[t-call=a.b]"]);
        }
    }

    #[test]
    fn an_xpath_step_locates_a_call() {
        let spec = extension(r#"<xpath expr="//t[@t-call='a.old']/div[@id='b']" position="inside"/>"#);
        assert_eq!(located_values(&spec), ["t[t-call=a.old]", "div[id=b]"]);
    }

    #[test]
    fn a_step_under_not_locates_nothing() {
        let located = |expr: &str| located_values(&extension(&format!(r#"<xpath expr="{expr}" position="inside"/>"#)));
        assert_eq!(located("//div[not(t[@t-call='a.x'])]"), [""; 0]);
        assert_eq!(
            located("//div[@id='b'][not(field[@name='c'])]/span[@name='d']"),
            ["div[id=b]", "span[name=d]"]
        );
        assert_eq!(
            located("//div[not (contains(@class, ')') and t[@t-call='a.x'])]/p[@name='e']"),
            ["p[name=e]"]
        );
        assert_eq!(located("//div[@name='not(x']"), ["div[name=not(x]"]);
        assert_eq!(located("//knot[@name='k']"), ["knot[name=k]"]);
        assert_eq!(located("//div[not(t[@t-call='a.x']"), [""; 0]);
        assert_eq!(located("//div[not(@a or @b)]/span[@name='s']"), [""; 0]);
    }

    #[test]
    fn a_spec_can_locate_the_call_of_a_template_root() {
        let found = |attrs: &str| {
            let facts = view(&format!(r#"<template id="x" {attrs} t-call="a.b"/>"#));
            facts
                .elements
                .iter()
                .any(|e| (e.tag.as_str(), e.attr.as_str(), e.value.as_str()) == ("t", "t-call", "a.b"))
        };
        assert!(found(""));
        assert!(found(r#"inherit_id="""#));
        assert!(!found(r#"inherit_id="y""#));
    }

    #[test]
    fn a_template_root_calls_too() {
        let facts = analyze(r#"<odoo><template id="x" t-call="a.b"/></odoo>"#);
        assert_eq!(facts.views[0].calls[0].value, "a.b");
    }

    #[test]
    fn an_extending_template_root_calls_nothing() {
        let calls = |attrs: &str| {
            let facts = analyze(&format!(
                r#"<odoo><template id="x" {attrs} t-call="a.root"><xpath expr="//a"><t t-call="a.inner"/></xpath></template></odoo>"#
            ));
            facts.views[0].calls.iter().map(|c| c.value.clone()).collect::<Vec<_>>()
        };
        assert_eq!(calls(r#"inherit_id="y""#), ["a.inner"]);
        assert_eq!(calls(r#"inherit_id="y" primary="True""#), ["a.inner"]);
        assert_eq!(calls(r#"inherit_id="""#), ["a.root", "a.inner"]);
    }

    fn raw_lines(facts: &DataFacts) -> Vec<u32> {
        facts.views.iter().flat_map(|v| &v.raws).map(|p| p.line).collect()
    }

    #[test]
    fn an_extending_template_root_reads_no_t_raw() {
        let facts = |attrs: &str| {
            analyze(&format!(
                r#"<odoo><template id="x" {attrs} t-raw="a" t-call="a.b"/></odoo>"#
            ))
        };
        let extending = facts(r#"inherit_id="y""#);
        assert_eq!(raw_lines(&extending), [] as [u32; 0]);
        assert_eq!(call_names(&extending.views[0]), [] as [&str; 0]);
        let nested = analyze(
            r#"<odoo><template id="x" inherit_id="y"><data t-raw="a" t-call="a.b" name="n"/></template></odoo>"#,
        );
        assert_eq!(raw_lines(&nested), [] as [u32; 0]);
        assert_eq!(call_names(&nested.views[0]), [] as [&str; 0]);
        assert!(nested.views[0].elements.is_empty());
        for attrs in ["", r#"inherit_id="""#] {
            let root = facts(attrs);
            assert_eq!(raw_lines(&root), [1], "{attrs}");
            assert_eq!(root.views[0].inherit, None, "{attrs}");
        }
    }

    #[test]
    fn a_wrapping_data_lends_only_its_children() {
        let arch = r#"<field name="arch" type="xml">
<data t-call="a.root" t-raw="r" groups="g.root" context="{'a': %(a.act)d}">
<data t-call="a.nested" t-raw="r" groups="g.nested">
<xpath expr="//t"><t t-call="a.inner" t-raw="r"/><data t-call="a.content"/></xpath>
</data>
</data>
</field>"#;
        let parent = r#"<field name="inherit_id" ref="y"/>"#;
        for fields in [format!("{parent}{arch}"), format!("{arch}{parent}")] {
            let facts = analyze(&format!(
                r#"<odoo><record id="x" model="ir.ui.view">{fields}</record></odoo>"#
            ));
            assert_eq!(call_names(&facts.views[0]), ["a.inner", "a.content"]);
            assert_eq!(raw_lines(&facts), [4]);
            assert!(!facts.refs.iter().any(|r| r.id.starts_with("g.")));
            assert!(facts.refs.iter().any(|r| r.id == "a.act"));
        }
    }

    /// The view of a record that adds `arch`, on the second line.
    fn second_line(arch: &str) -> ViewFact {
        view(&format!(
            "<record id=\"x\" model=\"ir.ui.view\">\n<field name=\"arch\" type=\"xml\">{arch}</field></record>"
        ))
    }

    /// The view of a record that extends another with the specs `arch`.
    fn inheriting(arch: &str) -> ViewFact {
        inheriting_in(arch, None)
    }

    fn inheriting_in(arch: &str, series: Option<Series>) -> ViewFact {
        let record = format!(
            r#"<odoo><record id="x" model="ir.ui.view"><field name="inherit_id" ref="y"/><field name="arch" type="xml"><data>{arch}</data></field></record></odoo>"#
        );
        super::analyze(&record, series).views.swap_remove(0)
    }

    fn buttons(arch: &str) -> Vec<(Vec<String>, String, u32, u32)> {
        read_buttons(&second_line(arch))
    }

    fn read_buttons(view: &ViewFact) -> Vec<(Vec<String>, String, u32, u32)> {
        let read = |b: &ArchButton| {
            (
                b.path.clone(),
                b.method.value.clone(),
                b.method.pos.line,
                b.method.pos.col,
            )
        };
        view.buttons.iter().map(read).collect()
    }

    #[test]
    fn reads_an_object_button_at_its_name_with_its_arch_position() {
        let nested = r#"<form><field name="line_ids"><list><button type="object" name="a"/></list></field></form>"#;
        assert_eq!(buttons(nested), [(vec!["line_ids".to_owned()], "a".to_owned(), 2, 94)]);
        let grouped = r#"<list><groupby name="b"><button type="object" name="c"/></groupby></list>"#;
        assert_eq!(buttons(grouped)[0].0, ["b"]);
        let inserted = r#"<xpath expr="//header" position="inside"><button type="object" name="d"/></xpath>"#;
        assert_eq!(read_buttons(&inheriting(inserted))[0].1, "d");
    }

    #[test]
    fn a_spec_button_locates_and_content_button_calls() {
        let methods = |view: ViewFact| view.buttons.into_iter().map(|b| b.method.value).collect::<Vec<_>>();
        for spec in [
            r#"<button type="object" name="a"/>"#,
            r#"<button type="object" name="a" position="replace"/>"#,
            r#"<xpath expr="//header" position="inside"><button type="object" name="a" position="move"/></xpath>"#,
        ] {
            assert_eq!(methods(inheriting(spec)), [""; 0], "{spec}");
        }
        let content =
            r#"<xpath expr="//header" position="inside"><button type="object" name="b" position="after"/></xpath>"#;
        assert_eq!(methods(inheriting(content)), ["b"]);
        let plain = r#"<form><button type="object" name="c" position="after"/></form>"#;
        assert_eq!(methods(second_line(plain)), ["c"]);
    }

    /// The anchor of the view's first button, as the step that names it, and whether it is the
    /// first of that name.
    fn button_anchor_of(view: &ViewFact) -> Option<(String, bool)> {
        let anchor = view.buttons[0].anchor.as_ref()?;
        let e = &anchor.element;
        Some((format!("{}[@{}='{}']", e.tag, e.attr, e.value), anchor.first))
    }

    /// The anchor of a button in the spec that `open` starts.
    fn anchored(open: &str) -> Option<(String, bool)> {
        let tag = &open[1..open.find(' ').unwrap()];
        button_anchor_of(&inheriting(&format!(
            r#"{open}<button type="object" name="m"/></{tag}>"#
        )))
    }

    #[test]
    fn a_button_in_a_spec_keeps_the_element_the_spec_locates() {
        let first = |step: &str| Some((step.to_owned(), true));
        let any = |step: &str| Some((step.to_owned(), false));
        assert_eq!(
            anchored(r#"<field name="qty" position="after">"#),
            first("field[@name='qty']")
        );
        let xpath = |expr: &str| anchored(&format!(r#"<xpath expr="{expr}" position="after">"#));
        assert_eq!(xpath("//button[@name='a']"), first("button[@name='a']"));
        assert_eq!(xpath(" //field[@name='qty'] "), first("field[@name='qty']"));
        assert_eq!(xpath("//page[@name='p']//button[@name='a']"), any("button[@name='a']"));
        assert_eq!(xpath("/form/button[@name='a']"), any("button[@name='a']"));
        assert_eq!(
            anchored(r#"<button name="a" position="after">"#),
            first("button[@name='a']")
        );
        assert_eq!(anchored(r#"<button name="a">"#), first("button[@name='a']"));
        assert_eq!(
            anchored(r#"<button name="a" string="A" position="after">"#),
            any("button[@name='a']")
        );
        assert_eq!(
            anchored(r#"<div id="d" name="n" position="inside">"#),
            any("div[@name='n']")
        );
        for expr in [
            "//field[@name='line_ids']//button[@name='a']",
            "//field[@name='line_ids']/list",
            "//header",
            "//field[@name='a']/..",
            "//button[@name='a'] | //button[@name='b']",
            "//button[@name='a' or @name='b']",
            "//list/button[@name='a']",
        ] {
            assert_eq!(xpath(expr), None, "{expr}");
        }
        assert_eq!(anchored(r#"<list position="inside">"#), None);
        assert_eq!(anchored(r#"<div position="inside">"#), None);
        let root = r#"<form><field name="a"><list><button type="object" name="m"/></list></field></form>"#;
        assert_eq!(button_anchor_of(&second_line(root)), None);
    }

    #[test]
    fn an_anchor_counts_the_elements_of_its_name_only_its_own_spec_adds() {
        let arch = r#"<button name="a" position="replace">
            <button type="object" name="a"/>
            <div><button name="a"/><field name="a"/></div>
            <button type="object" name="m"/>
        </button>
        <field name="q" position="after"><button type="object" name="n"/><button name="a"/></field>"#;
        let own: Vec<_> = inheriting(arch)
            .buttons
            .iter()
            .map(|b| b.anchor.as_ref().map(|a| a.own))
            .collect();
        assert_eq!(own, [Some(2), Some(2), Some(0)]);
    }

    #[test]
    fn a_subview_a_field_spec_opens_keeps_its_anchor_and_path() {
        let spec = r#"<field name="line_ids" position="inside"><form><button type="object" name="m"/></form></field>"#;
        let view = inheriting(spec);
        assert_eq!(view.buttons[0].path, ["~line_ids", "line_ids"]);
        assert_eq!(
            button_anchor_of(&view),
            Some(("field[@name='line_ids']".to_owned(), true))
        );
    }

    #[test]
    fn skips_buttons_that_call_no_literal_method() {
        for button in [
            r#"<button name="a"/>"#,
            r#"<button type="action" name="a"/>"#,
            r#"<button type="object" name="a" special="cancel"/>"#,
            r#"<button type="object" t-att-name="a"/>"#,
            r#"<button type="object" name="%(a)d"/>"#,
            r#"<button type="object" name="{{ a }}"/>"#,
            r#"<button type="object" name=""/>"#,
            r#"<a type="object" name="a"/>"#,
        ] {
            assert_eq!(buttons(&format!("<form>{button}</form>")), [], "{button}");
        }
    }

    fn modifiers(arch: &str) -> Vec<(Vec<String>, &'static str, String, u32, u32)> {
        read_modifiers(&second_line(arch))
    }

    fn read_modifiers(view: &ViewFact) -> Vec<(Vec<String>, &'static str, String, u32, u32)> {
        let read = |m: &ArchModifier| {
            let pos = m.value.pos;
            (m.path.clone(), m.attr, m.value.value.clone(), pos.line, pos.col)
        };
        view.modifiers.iter().map(read).collect()
    }

    fn values(arch: &str) -> Vec<String> {
        modifiers(arch).into_iter().map(|m| m.2).collect()
    }

    fn spec_values(arch: &str) -> Vec<String> {
        read_modifiers(&inheriting(arch)).into_iter().map(|m| m.2).collect()
    }

    #[test]
    fn collects_the_ids_of_the_whole_arch_once_each() {
        let arch = r#"%(lead)d<!-- %(a)d --><form string="%(b)d" invisible="v">%(c)s<div>%(b)d</div>
<?x %(p)d?>%(d)d</form>%(e)d"#;
        assert_eq!(
            second_line(arch).modifiers[0].arch_ids,
            ["%(a)d", "%(b)d", "%(c)s", "%(p)d", "%(d)d", "%(e)d"]
        );
    }

    #[test]
    fn each_arch_field_keeps_its_own_ids() {
        let view = view(
            r#"<record id="x" model="ir.ui.view">
<field name="arch" type="xml"><form invisible="a %%%(x)d"><button name="%(y)d"/></form></field>
<field name="arch" type="xml"><form invisible="b %%%(y)d"><button name="%(x)d"/></form></field>
</record>"#,
        );
        let ids: Vec<_> = view.modifiers.iter().map(|m| m.arch_ids.clone()).collect();
        assert_eq!(ids, [["%(y)d"], ["%(x)d"]]);
    }

    #[test]
    fn reads_each_modifier_at_its_value_and_arch_position() {
        let arch =
            r#"<form><field name="l"><list><field name="a" column_invisible="b" required="c"/></list></field></form>"#;
        let found = modifiers(arch);
        assert_eq!(
            found[0],
            (vec!["l".to_owned()], "column_invisible", "b".to_owned(), 2, 93)
        );
        assert_eq!(found[1].1, "required");
        let grouped = r#"<list><groupby name="g"><button readonly="a"/></groupby></list>"#;
        assert_eq!(modifiers(grouped)[0].0, ["g"]);
    }

    #[test]
    fn skips_the_values_odoo_takes_before_it_parses() {
        for value in ["", "0", "1", "true", "false", "TRUE", "False"] {
            assert_eq!(values(&format!(r#"<form invisible="{value}"/>"#)), [""; 0], "{value}");
        }
        assert_eq!(values(r#"<form invisible=" "/>"#), [" "]);
    }

    #[test]
    fn a_spec_text_keeps_the_blanks_that_make_it_no_constant() {
        let spec = |text: &str| values(&format!(r#"<attribute name="readonly">{text}</attribute>"#));
        assert_eq!(spec(" "), [" "]);
        assert_eq!(spec("\n  true\n"), ["\n  true\n"]);
        assert_eq!(spec("true"), [""; 0]);
        assert_eq!(spec(""), [""; 0]);
    }

    #[test]
    fn an_attribute_of_a_spec_locates_and_is_no_modifier() {
        assert_eq!(
            spec_values(r#"<field name="a" invisible="b" position="after"/>"#),
            [""; 0]
        );
        assert_eq!(spec_values(r#"<field name="a" invisible="b"/>"#), [""; 0]);
        assert_eq!(
            spec_values(r#"<xpath expr="//a" invisible="b" position="after"/>"#),
            [""; 0]
        );
        let inserted = r#"<field name="a" position="after"><field name="b" invisible="c"/></field>"#;
        assert_eq!(spec_values(inserted), ["c"]);
        let positioned =
            r#"<xpath expr="//a" position="after"><field name="b" invisible="c" position="after"/></xpath>"#;
        assert_eq!(spec_values(positioned), ["c"]);
    }

    #[test]
    fn reads_an_attribute_spec_at_its_text_with_its_target() {
        let spec =
            "<field name=\"a\" position=\"attributes\"><attribute name=\"invisible\">\n  b\n</attribute></field>";
        assert_eq!(
            read_modifiers(&inheriting(spec)),
            [(vec!["~a".to_owned()], "invisible", "\n  b\n".to_owned(), 2, 3)]
        );
        assert_eq!(values(r#"<attribute name="string">b</attribute>"#), [""; 0]);
    }

    #[test]
    fn reads_an_add_joined_by_and_or_or() {
        for separator in ["and", " or "] {
            let spec = format!(r#"<attribute name="invisible" add="b" separator="{separator}"/>"#);
            assert_eq!(values(&spec), ["b"]);
        }
        assert_eq!(values(r#"<attribute name="invisible" add="b"/>"#), [""; 0]);
        assert_eq!(
            values(r#"<attribute name="invisible" add="b" separator=","/>"#),
            [""; 0]
        );
        assert_eq!(
            values(r#"<attribute name="invisible" remove="b" separator="or"/>"#),
            [""; 0]
        );
        assert_eq!(
            values(r#"<attribute name="invisible" separator="or">b</attribute>"#),
            ["b"]
        );
    }

    fn refused_separators(attribute: &str) -> Vec<(String, u32, u32)> {
        let spec = format!("<field name=\"a\" position=\"attributes\">\n{attribute}</field>");
        let read = |d: &RawDiag| (d.message.clone(), d.pos.line, d.pos.col);
        inheriting(&spec).separators.iter().map(read).collect()
    }

    #[test]
    fn a_separator_other_than_and_or_or_is_refused_at_the_separator() {
        let attribute = r#"<attribute name="invisible" add="b" separator=","/>"#;
        let why = "Odoo joins an add or a remove to a modifier by 'and' or 'or' only";
        assert_eq!(
            refused_separators(attribute),
            [(format!("invalid invisible separator ',': {why}"), 2, 48)]
        );
        let attribute = r#"<attribute name="readonly" remove="b"/>"#;
        assert_eq!(
            refused_separators(attribute),
            [(format!("invalid readonly spec without a separator: {why}"), 2, 1)]
        );
    }

    #[test]
    fn a_separator_is_free_without_a_filled_add_or_remove_on_a_modifier() {
        for attribute in [
            r#"<attribute name="invisible" add="b" separator=" and "/>"#,
            r#"<attribute name="invisible" remove="b" separator="or"/>"#,
            r#"<attribute name="invisible" add="" remove="" separator=","/>"#,
            r#"<attribute name="invisible" separator=",">b</attribute>"#,
            r#"<attribute name="class" add="b" separator=","/>"#,
        ] {
            assert_eq!(refused_separators(attribute), [], "{attribute}");
        }
        let stray = r#"<attribute name="invisible" add="b" separator=","/>"#;
        assert!(arch_view(&format!("<form>{stray}</form>")).separators.is_empty());
        let after = format!(r#"<field name="a" position="after">{stray}</field>"#);
        assert!(inheriting(&after).separators.is_empty());
    }

    /// The view of an extension whose single `<attribute>` spec is `attribute`, in `series`.
    fn added_in(attribute: &str, series: &str) -> ViewFact {
        let arch = format!(r#"<field name="a" position="attributes">{attribute}</field>"#);
        inheriting_in(&arch, Series::parse(series))
    }

    fn joined_parts(m: &ArchModifier) -> (String, bool, Option<String>) {
        (m.value.value.clone(), m.added, m.glue.clone())
    }

    #[test]
    fn an_add_before_saas_17_3_reads_as_split_and_joined() {
        let read = |attribute: &str| {
            let view = added_in(attribute, "saas~17.2");
            assert_eq!(view.separators.len(), 0, "{attribute}");
            view.modifiers.iter().map(joined_parts).collect::<Vec<_>>()
        };
        let glued = |value: &str, glue: &str| vec![(value.to_owned(), true, Some(glue.to_owned()))];
        assert_eq!(
            read(r#"<attribute name="invisible" add="b or c" separator="or"/>"#),
            glued("borc", "or")
        );
        assert_eq!(read(r#"<attribute name="invisible" add="b"/>"#), glued("b", ","));
        assert_eq!(
            read(r#"<attribute name="invisible" add="b c" separator=" "/>"#),
            glued("b c", " ")
        );
        assert_eq!(
            read(r#"<attribute name="invisible" add="b" separator=" or"/>"#),
            glued("b", " or")
        );
        let padded = r#"<attribute name="invisible" add=" true" separator=" or "/>"#;
        assert_eq!(read(padded), [("true".to_owned(), true, None)]);
        assert_eq!(read(r#"<attribute name="invisible" add=" " separator=" or "/>"#), []);
    }

    #[test]
    fn an_empty_separator_before_saas_17_3_is_refused_with_a_filled_add_or_remove() {
        let refused = |attribute: &str| {
            let view = added_in(attribute, "saas~17.2");
            assert!(view.modifiers.is_empty(), "{attribute}");
            view.separators.into_iter().map(|d| d.message).collect::<Vec<_>>()
        };
        let message = "invalid invisible separator '': Odoo cannot split a modifier at an empty separator";
        for attribute in [
            r#"<attribute name="invisible" add="b" separator=""/>"#,
            r#"<attribute name="invisible" remove="b" separator=""/>"#,
            r#"<attribute name="invisible" add=" " separator=""/>"#,
        ] {
            assert_eq!(refused(attribute), [message], "{attribute}");
        }
        let free = r#"<attribute name="invisible" add="" separator=""/>"#;
        assert!(refused(free).is_empty(), "{free}");
        // Odoo refuses this one too, but the rule reads only modifiers.
        let unread = r#"<attribute name="class" add="b" separator=""/>"#;
        assert!(refused(unread).is_empty(), "{unread}");
    }

    #[test]
    fn an_add_from_saas_17_3_reads_alone_by_and_or_or() {
        let wrapped = "saas~17.3";
        let padded = added_in(r#"<attribute name="invisible" add=" true" separator=" or "/>"#, wrapped);
        assert_eq!(
            padded.modifiers.iter().map(joined_parts).collect::<Vec<_>>(),
            [(" true".to_owned(), true, None)]
        );
        let comma = added_in(r#"<attribute name="invisible" add="b" separator=","/>"#, wrapped);
        assert!(comma.modifiers.is_empty());
        assert_eq!(comma.separators.len(), 1);
    }

    #[test]
    fn an_add_joins_the_element_its_spec_locates() {
        let joined = |spec: &str| {
            let joins = inheriting(spec).modifiers.swap_remove(0).joins;
            joins.map(|e| (e.tag, e.attr, e.value))
        };
        let add = r#"<attribute name="invisible" add="true" separator="or"/>"#;
        let target = |tag: &str, attr: &str, value: &str| Some((tag.to_owned(), attr.to_owned(), value.to_owned()));
        let spec = format!(r#"<field name="a" position="attributes">{add}</field>"#);
        assert_eq!(joined(&spec), target("field", "name", "a"));
        let first = format!(r#"<div id="a" name="b" position="attributes">{add}</div>"#);
        assert_eq!(joined(&first), target("div", "name", "b"));
        for (expr, found) in [
            ("//field[@name='a']", target("field", "name", "a")),
            ("//group/div[@id='a']", target("div", "id", "a")),
            ("//field[@name='a']/field[@name='b']", target("field", "name", "b")),
        ] {
            let spec = format!(r#"<xpath expr="{expr}" position="attributes">{add}</xpath>"#);
            assert_eq!(joined(&spec), found, "{expr}");
        }
    }

    #[test]
    fn an_xpath_that_ends_on_no_named_step_joins_nothing() {
        for expr in [
            "//field[@name='a']/..",
            "//field[@name='a'][1]",
            "//group[field[@name='a']]",
            "//field[@name='a'] | //field[@name='b']",
            "//field[@name='a' or @name='b']",
            "//form",
        ] {
            let add = r#"<attribute name="invisible" add="b" separator="or"/>"#;
            let spec = format!(r#"<xpath expr="{expr}" position="attributes">{add}</xpath>"#);
            assert_eq!(inheriting(&spec).modifiers[0].joins, None, "{expr}");
        }
    }

    #[test]
    fn a_constant_add_is_kept_only_when_it_joins_an_element() {
        let spec = |attrs: &str| {
            let attribute = format!(r#"<attribute name="invisible" {attrs} separator="or"/>"#);
            inheriting(&format!(r#"<field name="a" position="attributes">{attribute}</field>"#)).modifiers
        };
        assert_eq!(spec(r#"add="true""#)[0].value.value, "true");
        assert!(spec(r#"add="true" remove="""#)[0].joins.is_some());
        assert!(spec(r#"add="true" remove="b""#).is_empty());
        assert!(spec(r#"add="""#).is_empty());
        assert_eq!(spec(r#"add="b" remove="c""#)[0].joins, None);
    }

    #[test]
    fn a_spec_that_may_empty_a_modifier_records_it() {
        let emptied = |attribute: &str| {
            let spec = extension(&format!(r#"<field name="a" position="attributes">{attribute}</field>"#));
            spec.emptied.iter().map(|e| e.attr).collect::<Vec<_>>()
        };
        for attribute in [
            r#"<attribute name="readonly"/>"#,
            r#"<attribute name="readonly"></attribute>"#,
            r#"<attribute name="readonly" add="" remove=""/>"#,
            r#"<attribute name="readonly" remove="b" separator="or"/>"#,
            r#"<attribute name="readonly" add="c" remove="b" separator="or"/>"#,
        ] {
            assert_eq!(emptied(attribute), ["readonly"], "{attribute}");
        }
        for attribute in [
            r#"<attribute name="readonly"> </attribute>"#,
            r#"<attribute name="readonly">b</attribute>"#,
            r#"<attribute name="readonly" add="b" separator="or"/>"#,
            r#"<attribute name="string"/>"#,
        ] {
            assert_eq!(emptied(attribute), [""; 0], "{attribute}");
        }
    }

    #[test]
    fn a_spec_that_empties_a_modifier_records_the_element_it_names() {
        let target = |spec: &str| {
            let emptied = extension(spec).emptied.swap_remove(0);
            emptied.target.map(|e| (e.tag, e.attr, e.value))
        };
        let named = |tag: &str, attr: &str, value: &str| Some((tag.to_owned(), attr.to_owned(), value.to_owned()));
        let clear = r#"<attribute name="readonly"/>"#;
        let field = format!(r#"<field name="a" position="attributes">{clear}</field>"#);
        assert_eq!(target(&field), named("field", "name", "a"));
        let xpath = format!(r#"<xpath expr="//div[@id='a']" position="attributes">{clear}</xpath>"#);
        assert_eq!(target(&xpath), named("div", "id", "a"));
        let parent = format!(r#"<xpath expr="//field[@name='a']/.." position="attributes">{clear}</xpath>"#);
        assert_eq!(target(&parent), None);
        let form = format!(r#"<form position="attributes">{clear}</form>"#);
        assert_eq!(target(&form), None);
    }

    #[test]
    fn a_spec_giving_a_name_records_the_element_it_locates_and_the_name() {
        let shown = |e: ArchElement| format!("{}[{}={}]", e.tag, e.attr, e.value);
        let given = |spec: &str| {
            let given_names = extension(spec).given_names;
            let read = |g: ArchGivenName| (g.target.map(shown), shown(g.name));
            given_names.into_iter().map(read).collect::<Vec<_>>()
        };
        let rename = r#"<attribute name="id">b</attribute><attribute name="string">c</attribute>"#;
        let field = format!(r#"<field name="a" position="attributes">{rename}</field>"#);
        assert_eq!(
            given(&field),
            [(Some("field[name=a]".to_owned()), "field[id=b]".to_owned())]
        );
        let xpath = format!(r#"<xpath expr="//div[@name='a']" position="attributes">{rename}</xpath>"#);
        assert_eq!(
            given(&xpath),
            [(Some("div[name=a]".to_owned()), "div[id=b]".to_owned())]
        );
        let parent = format!(r#"<xpath expr="//field[@name='a']/.." position="attributes">{rename}</xpath>"#);
        assert_eq!(given(&parent), [(None, "..[id=b]".to_owned())]);
    }

    #[test]
    fn records_each_named_element_with_the_modifiers_it_holds() {
        let arch =
            r#"<form><field name="a" readonly="b" invisible="" required="0"/><div id="c" name="d"/><group/></form>"#;
        let read = |v: ArchValued| {
            let names = v.elements.into_iter().map(|e| (e.attr, e.value)).collect();
            (names, v.attrs)
        };
        let valued: Vec<_> = arch_view(arch).valued.into_iter().map(read).collect();
        let held = |names: &[(&str, &str)], attrs: &[(&'static str, &str)]| {
            let names: Vec<_> = names.iter().map(|&(a, v)| (a.to_owned(), v.to_owned())).collect();
            (names, attrs.iter().map(|&(a, v)| (a, v.to_owned())).collect::<Vec<_>>())
        };
        assert_eq!(
            valued,
            [
                held(&[("name", "a")], &[("readonly", "b"), ("required", "0")]),
                held(&[("name", "d"), ("id", "c")], &[]),
            ]
        );
    }

    #[test]
    fn records_a_valued_element_at_its_arch_position() {
        let arch = r#"<form><field name="a"/><field name="line_ids"><list><field name="b"/></list></field></form>"#;
        let paths: Vec<_> = arch_view(arch).valued.into_iter().map(|v| v.path).collect();
        assert_eq!(paths, [vec![], vec![], vec!["line_ids".to_owned()]]);
    }

    #[test]
    fn a_spec_adds_no_valued_element_but_its_content_does() {
        let spec = r#"<field name="a" position="after" readonly="b"><field name="c" readonly="d"/></field>"#;
        let added = extension(spec).valued;
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].elements[0].value, "c");
    }

    fn arch_view(arch: &str) -> ViewFact {
        view(&format!(
            r#"<record id="x" model="ir.ui.view"><field name="arch" type="xml">{arch}</field></record>"#
        ))
    }

    fn widgets(view: &ViewFact) -> Vec<String> {
        let shown = |w: &ArchWidget| {
            let kind = if w.view { "view" } else { "field" };
            let chatter = if w.in_chatter { " in chatter" } else { "" };
            format!("{kind}:{}@{}{chatter}", w.name.value, w.name.pos.col)
        };
        view.widgets.iter().map(shown).collect()
    }

    #[test]
    fn reads_the_widgets_an_arch_adds_or_sets() {
        let arch = arch_view(
            r#"<form><field name="a" widget="tags"/><widget name="ribbon"/><field name="b" widget=""/><widget/></form>"#,
        );
        assert_eq!(widgets(&arch), ["field:tags@101", "view:ribbon@122"]);
        let specs = inheriting(concat!(
            r#"<field name="a" widget="old" position="attributes"><attribute name="widget">new</attribute></field>"#,
            r#"<widget name="old" position="after"><widget name="added"/><field name="c" widget="w"/></widget>"#,
            r#"<xpath expr="//field[@name='d']" position="attributes">"#,
            r#"<attribute name="widget" add="x"/><attribute name="widget"></attribute><attribute name="widget"> s </attribute>"#,
            r#"</xpath>"#,
        ));
        let names: Vec<_> = widgets(&specs)
            .iter()
            .map(|w| w.split('@').next().unwrap().to_owned())
            .collect();
        assert_eq!(names, ["field:new", "view:added", "field:w", "field: s "]);
    }

    #[test]
    fn tells_the_widgets_that_land_in_a_chatter_div() {
        let in_chatter = |view: &ViewFact| -> Vec<bool> { view.widgets.iter().map(|w| w.in_chatter).collect() };
        let arch = arch_view(concat!(
            r#"<form><div class="o_x oe_chatter"><field name="a" widget="w"/><widget name="v"/></div>"#,
            r#"<div class="oe_chatter_box"><field name="b" widget="w"/></div></form>"#,
        ));
        assert_eq!(in_chatter(&arch), [true, true, false]);
        let specs = inheriting(concat!(
            r#"<xpath expr="//div[hasclass('oe_chatter')]" position="inside"><field name="a" widget="w"/></xpath>"#,
            r#"<xpath expr="//div[hasclass('oe_chatter')]/field[@name='m']" position="after"><field name="b" widget="w"/></xpath>"#,
            r#"<xpath expr="//div[hasclass('oe_chatter')]" position="before"><field name="c" widget="w"/></xpath>"#,
            r#"<div class="oe_chatter" position="inside"><field name="d" widget="w"/></div>"#,
            r#"<div class="oe_chatter" position="replace"><field name="e" widget="w"/></div>"#,
            r#"<field name="m" position="attributes"><attribute name="widget">w</attribute></field>"#,
        ));
        assert_eq!(in_chatter(&specs), [true, true, false, true, false, false]);
    }

    fn subviews(arch: &str) -> Vec<Vec<String>> {
        arch_view(arch).subviews.into_iter().map(|s| s.path).collect()
    }

    fn spec_subviews(arch: &str) -> Vec<Vec<String>> {
        inheriting(arch).subviews.into_iter().map(|s| s.path).collect()
    }

    #[test]
    fn records_the_tag_of_each_subview() {
        let tags = |arch| arch_view(arch).subviews.into_iter().map(|s| s.tag).collect::<Vec<_>>();
        assert_eq!(
            tags(r#"<form><field name="a"><calendar/></field></form>"#),
            ["calendar"]
        );
        let spec = inheriting(r#"<field name="a" position="inside"><graph/></field>"#);
        assert_eq!(spec.subviews[0].tag, "graph");
        assert_eq!(tags(r#"<tree><groupby name="a"/></tree>"#), ["groupby"]);
    }

    #[test]
    fn a_calendar_records_the_fields_it_adds() {
        let fields = |arch| {
            let loaded = arch_view(arch).subviews.swap_remove(0).attribute_fields;
            let by = |(name, attr): (String, Option<&str>)| format!("{}:{name}", attr.unwrap_or("filter"));
            loaded.into_iter().map(by).collect::<Vec<_>>()
        };
        let calendar = r#"<form><field name="a"><calendar date_start="s" date_delay="d" date_stop="e" color="c.color"
            all_day="y" mode="month"><filter name="f"/><field name="n"/><group><filter name="deep"/></group></calendar></field></form>"#;
        let all = [
            "date_start:s",
            "date_delay:d",
            "date_stop:e",
            "color:c",
            "all_day:y",
            "filter:f",
        ];
        assert_eq!(fields(calendar), all);
        let unset = r#"<form><field name="a"><calendar date_stop=""><filter/></calendar></field></form>"#;
        assert!(fields(unset).is_empty());
        let other = r#"<form><field name="a"><graph date_start="s"><filter name="f"/></graph></field></form>"#;
        assert!(fields(other).is_empty());
    }

    #[test]
    fn records_the_fields_a_spec_adds_to_a_calendar() {
        let extended = |spec: &str| {
            let view = inheriting(spec);
            assert!(view.subviews.is_empty(), "{spec}");
            view.extended
                .into_iter()
                .map(|s| (s.path.join("/"), names(&s.attribute_fields)))
                .collect::<Vec<_>>()
        };
        let on = |expr: &str, position: &str, content: &str| {
            extended(&format!(r#"<xpath expr="{expr}" {position}>{content}</xpath>"#))
        };
        let filters = r#"<filter name="f"/><group><filter name="deep"/></group><field name="n"/>"#;
        let calendar = "//field[@name='a']/calendar";
        for position in ["", r#"position="inside""#, r#"position="replace" mode="inner""#] {
            assert_eq!(on(calendar, position, filters), [("a".to_owned(), "f".to_owned())]);
        }
        for position in ["before", "after"] {
            let position = format!(r#"position="{position}""#);
            let beside = on("//field[@name='a']/calendar/field[@name='n']", &position, filters);
            assert_eq!(beside, [("a/~n".to_owned(), "f".to_owned())]);
            assert!(on(calendar, &position, filters).is_empty());
            assert!(on("//field[@name='a']/calendar//field[@name='n']", &position, filters).is_empty());
        }
        assert!(on(calendar, r#"position="replace""#, filters).is_empty());
        assert!(
            on(
                "//field[@name='a']/calendar/field[@name='n']",
                r#"position="inside""#,
                filters
            )
            .is_empty()
        );
        let attributes = concat!(
            r#"<attribute name="color">c.x</attribute><attribute name="date_stop" add="e.y,g"/>"#,
            r#"<attribute name="all_day" remove="y"/><attribute name="string">s</attribute>"#,
            r#"<attribute name="date_delay"></attribute>"#,
            r#"<attribute name="date_start" add="h i" remove="j" separator=" "/>"#,
            r#"<attribute name="string" add="k"/>"#,
        );
        assert_eq!(
            on(calendar, r#"position="attributes""#, attributes),
            [("a".to_owned(), "c,e,g,h,i".to_owned())]
        );
        assert_eq!(on("//calendar", "", filters), [("?".to_owned(), "f".to_owned())]);
        let spec = r#"<calendar position="attributes"><attribute name="date_start">s</attribute></calendar>"#;
        assert_eq!(extended(spec), [("?".to_owned(), "s".to_owned())]);
        let spec = r#"<calendar><filter name="f"/></calendar>"#;
        assert_eq!(extended(spec), [("?".to_owned(), "f".to_owned())]);
        assert!(extended(r#"<field name="a" position="inside"><filter name="f"/></field>"#).is_empty());
    }

    fn names(fields: &[(String, Option<&str>)]) -> String {
        fields
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>()
            .join(",")
    }

    #[test]
    fn records_the_calendar_attributes_a_spec_overwrites() {
        let overwrites = |content: &str| {
            let spec = format!(r#"<xpath expr="//field[@name='a']/calendar" position="attributes">{content}</xpath>"#);
            let view = inheriting(&spec);
            let entries = view
                .extended
                .into_iter()
                .map(|s| (s.overwrites, names(&s.attribute_fields)));
            entries.collect::<Vec<_>>()
        };
        let set = r#"<attribute name="date_start">b</attribute><attribute name="color"/><attribute name="string">s</attribute>"#;
        assert_eq!(overwrites(set), [(vec!["date_start", "color"], "b".to_owned())]);
        assert_eq!(
            overwrites(r#"<attribute name="date_stop"></attribute>"#),
            [(vec!["date_stop"], String::new())]
        );
        let joined = r#"<attribute name="date_start" add="b"/><attribute name="color" remove="c"/>"#;
        assert_eq!(overwrites(joined), [(vec![], "b".to_owned())]);
        let emptied = r#"<attribute name="date_start" add="" remove="">b</attribute>"#;
        assert_eq!(overwrites(emptied), [(vec!["date_start"], "b".to_owned())]);
        let inside = r#"<xpath expr="//field[@name='a']/calendar"><attribute name="date_start">b</attribute></xpath>"#;
        assert!(inheriting(inside).extended.is_empty());
    }

    #[test]
    fn records_the_subview_an_outer_replace_drops() {
        let record = |expr: &str, mode: &str| {
            format!(
                r#"<odoo><record id="x" model="ir.ui.view"><field name="inherit_id" ref="y"/><field name="arch" type="xml"><xpath expr="{expr}" position="replace"{mode}><calendar/></xpath></field></record></odoo>"#
            )
        };
        let replaced = |expr: &str, mode: &str, series: &str| {
            let view = super::analyze(&record(expr, mode), Series::parse(series))
                .views
                .swap_remove(0);
            let marked: Vec<bool> = view.subviews.iter().map(|s| s.replacing).collect();
            let replaced = view.replaced.into_iter().map(|s| (s.path, s.tag)).collect::<Vec<_>>();
            (replaced, marked)
        };
        let calendar = "//field[@name='a']/list[1]/field[@name='b']/calendar";
        let dropped = vec![(vec!["a".to_owned(), "b".to_owned()], "calendar".to_owned())];
        assert_eq!(replaced(calendar, "", "17.0"), (dropped.clone(), vec![true]));
        let inner = r#" mode="inner""#;
        assert_eq!(replaced(calendar, inner, "14.0"), (dropped, vec![true]));
        assert_eq!(replaced(calendar, inner, "saas~14.5"), (vec![], vec![]));
        assert_eq!(replaced(calendar, inner, "none"), (vec![], vec![false]));
        for expr in ["//field[@name='a']/*[1]", "//field[@name='a']//calendar", "//calendar"] {
            assert!(replaced(expr, "", "17.0").0.is_empty(), "{expr}");
        }
        let kept = |text: &str| {
            let spec = format!(
                r#"<xpath expr="//field[@name='a']/calendar" position="replace"><div><span>{text}</span></div></xpath>"#
            );
            inheriting(&spec).replaced.len()
        };
        assert_eq!((kept("$0"), kept(" $0 "), kept("$1")), (0, 1, 1));
        let bare = r#"<xpath expr="//field[@name='a']/calendar" position="replace">$0</xpath>"#;
        assert_eq!(inheriting(bare).replaced.len(), 1);
        assert_eq!(replaced("//field[@name='a']/*[1]", "", "17.0").1, [false]);
    }

    #[test]
    fn an_xpath_on_a_subview_opens_what_it_puts_beside_it() {
        let spec =
            |position| format!(r#"<xpath expr="//field[@name='a']/tree" position="{position}"><calendar/></xpath>"#);
        for position in ["before", "after", "replace"] {
            assert_eq!(spec_subviews(&spec(position)), [vec!["a"]]);
        }
        assert!(spec_subviews(&spec("inside")).is_empty());
        let nested =
            r#"<xpath expr="//field[@name='a']/form//field[@name='b']/tree[1]" position="after"><form/></xpath>"#;
        assert_eq!(spec_subviews(nested), [vec!["a", "b"]]);
        let through = r#"<xpath expr="//field[@name='a']/form/group" position="after"><form/></xpath>"#;
        assert!(spec_subviews(through).is_empty());
        let sibling = r#"<xpath expr="//field[@name='a']/following-sibling::tree" position="after"><form/></xpath>"#;
        assert!(spec_subviews(sibling).is_empty());
        let any = |expr, position| format!(r#"<xpath expr="{expr}" position="{position}"><calendar/></xpath>"#);
        for position in ["after", "replace"] {
            assert_eq!(spec_subviews(&any("//field[@name='a']/*[1]", position)), [vec!["a"]]);
        }
        for expr in ["//field[@name='a']//*", "//field[@name='a']/following-sibling::*"] {
            assert_eq!(spec_subviews(&any(expr, "after")), [[""; 0]; 0], "{expr}");
        }
    }

    #[test]
    fn only_the_subview_an_xpath_puts_beside_a_located_one_is_marked() {
        let marked = |arch| -> Vec<bool> { inheriting(arch).subviews.iter().map(|s| s.beside_located).collect() };
        let content = r#"<form><field name="b"><tree/></field></form>"#;
        let after = format!(r#"<xpath expr="//field[@name='a']/tree" position="after">{content}</xpath>"#);
        assert_eq!(marked(&after), [true, false]);
        let inside =
            r#"<xpath expr="//field[@name='a']/tree" position="inside"><field name="b"><tree/></field></xpath>"#;
        assert_eq!(marked(inside), [false]);
        assert_eq!(marked(r#"<field name="a" position="inside"><tree/></field>"#), [false]);
    }

    #[test]
    fn a_modifier_keeps_the_subviews_around_it() {
        let around = |mut view: ViewFact| {
            let subviews = view.modifiers.swap_remove(0).subviews;
            subviews.into_iter().map(|s| s.tag).collect::<Vec<_>>()
        };
        let inline = r#"<form><field name="a"><calendar/><tree><field name="b" invisible="c"/></tree></field></form>"#;
        assert_eq!(around(arch_view(inline)), ["tree"]);
        let reached = r#"<xpath expr="//field[@name='a']/calendar/field[@name='b']" position="after"><field name="c" invisible="d"/></xpath>"#;
        assert_eq!(around(inheriting(reached)), ["calendar"]);
        let swapped = r#"<xpath expr="//field[@name='a']/calendar" position="replace"><tree><field name="c" invisible="d"/></tree></xpath>"#;
        assert_eq!(around(inheriting(swapped)), ["calendar", "tree"]);
        let unnamed = r#"<xpath expr="//field[@name='a']//field[@name='b']" position="after"><field name="c" invisible="d"/></xpath>"#;
        assert!(around(inheriting(unnamed)).is_empty());
    }

    #[test]
    fn records_where_subviews_open() {
        let arch = r#"<form><field name="a"><list><field name="b"><form/></field></list><form/></field></form>"#;
        assert_eq!(subviews(arch), [vec!["a"], vec!["a", "b"], vec!["a"]]);
    }

    #[test]
    fn records_a_subview_a_spec_adds_past_its_locator() {
        let spec = r#"<field name="a" position="inside"><list/></field>"#;
        assert_eq!(spec_subviews(spec), [vec!["~a", "a"]]);
        assert_eq!(spec_subviews(r#"<field name="a"><list/></field>"#), [vec!["~a", "a"]]);
        let xpath = r#"<xpath expr="//field[@name='b']//field[@name='a']" position="inside"><form/></xpath>"#;
        assert_eq!(spec_subviews(xpath), [vec!["b", "~a", "a"]]);
        let bare = r#"<xpath expr="//field[@name='a']"><form/></xpath>"#;
        assert_eq!(spec_subviews(bare), [vec!["~a", "a"]]);
        assert_eq!(
            spec_subviews(r#"<field name="a" position="after"><field name="b"/></field>"#),
            [[""; 0]; 0]
        );
        assert_eq!(
            spec_subviews(r#"<field name="a" position="after"><list/></field>"#),
            [[""; 0]; 0]
        );
        assert_eq!(
            spec_subviews(r#"<field name="a" position="inside"><group><list/></group></field>"#),
            [[""; 0]; 0]
        );
        let nested = r#"<field name="a" position="inside"><list><field name="b"><form/></field></list></field>"#;
        assert_eq!(spec_subviews(nested), [vec!["~a", "a"], vec!["~a", "a", "b"]]);
        let inner = r#"<field name="a" position="replace" mode="inner"><list/></field>"#;
        assert_eq!(spec_subviews(inner), [vec!["~a", "a"]]);
        let inner = r#"<xpath expr="//field[@name='a']" position="replace" mode="inner"><list/></xpath>"#;
        assert_eq!(spec_subviews(inner), [vec!["~a", "a"]]);
        assert_eq!(
            spec_subviews(r#"<field name="a" position="replace"><list/></field>"#),
            [[""; 0]; 0]
        );
    }

    #[test]
    fn a_replace_in_inner_mode_opens_a_subview_from_saas_14_5() {
        let record = r#"<odoo><record id="x" model="ir.ui.view"><field name="inherit_id" ref="y"/><field name="arch" type="xml"><field name="a" position="replace" mode="inner"><tree/></field></field></record></odoo>"#;
        let opened = |series: &str| {
            super::analyze(record, Series::parse(series))
                .views
                .swap_remove(0)
                .subviews
                .len()
        };
        assert_eq!(opened("14.0"), 0);
        assert_eq!(opened("saas~14.5"), 1);
        assert_eq!(opened("none"), 1);
        let xpath = record.replace(
            r#"<field name="a" position="replace" mode="inner"><tree/></field>"#,
            r#"<xpath expr="//field[@name='a']/tree" position="replace" mode="inner"><form/></xpath>"#,
        );
        let beside = |series: &str| {
            let view = super::analyze(&xpath, Series::parse(series)).views.swap_remove(0);
            view.subviews.into_iter().map(|s| s.path).collect::<Vec<_>>()
        };
        assert_eq!(beside("14.0"), [vec!["a"]]);
        assert!(beside("saas~14.5").is_empty());
        assert_eq!(beside("none"), [vec!["a"]]);
    }

    fn field_paths(view: &ViewFact) -> Vec<Vec<String>> {
        view.fields.iter().map(|f| f.path.clone()).collect()
    }

    /// `ArchField::edits` of each field of a view whose arch is `arch`, on `series`.
    fn edits_on(arch: &str, series: &str) -> Vec<Option<bool>> {
        let record = format!(
            r#"<odoo><record id="x" model="ir.ui.view"><field name="arch" type="xml">{arch}</field></record></odoo>"#
        );
        let view = super::analyze(&record, Series::parse(series)).views.swap_remove(0);
        view.fields.iter().map(|f| f.edits).collect()
    }

    fn edits_in(arch: &str) -> Vec<Option<bool>> {
        edits_on(arch, "18.0")
    }

    #[test]
    fn a_form_edits_a_field_unless_the_node_says_otherwise() {
        let form =
            r#"<form><sheet><group><field name="a" invisible="1" groups="base.group_user"/></group></sheet></form>"#;
        assert_eq!(edits_in(form), [Some(true)]);
        let nodes = r#"<form><field name="a" domain="[]"/><field name="b" domain=""/><field name="c" readonly="1"/>
            <field name="d" readonly="True"/><field name="e" readonly="state == 'done'"/><field name="f" readonly="0"/></form>"#;
        let edits = [
            Some(false),
            Some(true),
            Some(false),
            Some(false),
            Some(true),
            Some(true),
        ];
        assert_eq!(edits_in(nodes), edits);
        assert_eq!(edits_in(r#"<data><form><field name="a"/></form></data>"#), [Some(true)]);
    }

    #[test]
    fn a_list_edits_as_its_attributes_say() {
        assert_eq!(edits_in(r#"<list><field name="a"/></list>"#), [Some(false)]);
        assert_eq!(
            edits_in(r#"<list editable="bottom"><field name="a"/></list>"#),
            [Some(true)]
        );
        assert_eq!(
            edits_on(r#"<tree editable="top"><field name="a"/></tree>"#, "15.0"),
            [Some(true)]
        );
        assert_eq!(edits_in(r#"<list editable=""><field name="a"/></list>"#), [Some(false)]);
        let multi = r#"<tree multi_edit="1"><field name="a"/></tree>"#;
        assert_eq!(edits_on(multi, "16.0"), [Some(true)]);
        assert_eq!(edits_on(multi, "saas~15.4"), [Some(false)]);
        assert_eq!(edits_on(multi, "none"), [Some(true)]);
        let grouped = r#"<list editable="bottom"><groupby name="a"><field name="b"/></groupby></list>"#;
        assert_eq!(edits_in(grouped), [Some(false)]);
    }

    #[test]
    fn other_views_and_the_root_edit_nothing() {
        for arch in [
            r#"<kanban><templates><t t-name="card"><field name="a"/></t></templates></kanban>"#,
            r#"<search><field name="a"/><searchpanel><field name="b"/></searchpanel></search>"#,
            r#"<calendar date_start="d"><field name="a"/></calendar>"#,
            r#"<gantt><field name="a"/></gantt>"#,
            r#"<data><field name="a"/></data>"#,
        ] {
            assert!(edits_in(arch).iter().all(|e| *e == Some(false)), "{arch}");
        }
        let kanban = r#"<form><field name="a"><kanban><field name="b"/></kanban></field></form>"#;
        assert_eq!(edits_in(kanban), [Some(true), Some(false)]);
        let list = r#"<form><field name="a"><list editable="top"><field name="b"/></list></field></form>"#;
        assert_eq!(edits_in(list), [Some(true), Some(true)]);
    }

    #[test]
    fn a_spec_leaves_editing_to_the_tree() {
        let xpath = r#"<xpath expr="//sheet" position="inside"><group><field name="a"/></group></xpath>"#;
        assert_eq!(inheriting(xpath).fields[0].edits, None);
        let after = r#"<field name="a" position="after"><field name="b"/><field name="c" readonly="1"/></field>"#;
        let edits: Vec<_> = inheriting(after).fields.iter().map(|f| f.edits).collect();
        assert_eq!(edits, [None, Some(false)]);
        let own = r#"<form position="inside"><list><field name="a"/></list></form>"#;
        assert_eq!(inheriting(own).fields[0].edits, Some(false));
        let panel = r#"<xpath expr="//search" position="inside"><searchpanel><field name="a"/></searchpanel></xpath>"#;
        assert_eq!(inheriting(panel).fields[0].edits, Some(false));
        let grouped = r#"<xpath expr="//list" position="inside"><groupby name="a"><field name="b"/></groupby></xpath>"#;
        assert_eq!(inheriting(grouped).fields[0].edits, Some(false));
        // A record that updates an extension without its `inherit_id` places by `position` alone.
        assert_eq!(edits_in(after), [None, None, Some(false)]);
    }

    #[test]
    fn reads_every_field_step_of_an_xpath() {
        let deep = r#"<xpath expr="//field[@name='a']//field[@name='b']/list" position="inside"><field name="c" invisible="d"/></xpath>"#;
        let view = inheriting(deep);
        assert_eq!(field_paths(&view), [vec!["a", "b", "c"]]);
        let around = &view.modifiers[0].subviews;
        let around: Vec<_> = around.iter().map(|s| (s.path.clone(), s.tag.as_str())).collect();
        assert_eq!(around, [(vec!["a".to_owned(), "b".to_owned()], "list")]);
        let adjacent =
            r#"<xpath expr="//field[@name='a']/field[@name='b']" position="after"><field name="c"/></xpath>"#;
        assert_eq!(field_paths(&inheriting(adjacent)), [vec!["a", "~b", "c"]]);
        let up = r#"<xpath expr="//field[@name='a']/field[@name='b']/.." position="inside"><field name="c"/></xpath>"#;
        assert_eq!(field_paths(&inheriting(up)), [vec!["~a", "c"]]);
    }

    /// The path an xpath gives its content, and the subviews it names on the way, by path and tag.
    fn xpath_place(expr: &str) -> (Vec<String>, Vec<(Vec<String>, String)>) {
        let (mut path, mut around) = (vec![], vec![]);
        xpath_steps(expr, &mut path, &mut around);
        (path, around.into_iter().map(|s| (s.path, s.tag)).collect())
    }

    fn named(path: &[&str], tag: &str) -> (Vec<String>, String) {
        (path.iter().map(|s| (*s).to_owned()).collect(), tag.to_owned())
    }

    #[test]
    fn an_xpath_step_leaving_a_subview_drops_it() {
        let (path, around) = xpath_place("//field[@name='a']/calendar/following-sibling::tree/field[@name='b']");
        assert_eq!(
            (path, around),
            (vec!["a".to_owned(), "~b".to_owned()], vec![named(&["a"], "tree")])
        );
        let (path, around) = xpath_place("//field[@name='a']/calendar/..");
        assert_eq!((path, around.len()), (vec!["~a".to_owned()], 0));
        let (path, around) = xpath_place("//field[@name='a']/calendar/field[@name='b']/../..");
        assert_eq!((path, around.len()), (vec!["~a".to_owned()], 0));
        let (path, around) = xpath_place("//field[@name='a']/calendar/field[@name='b']/..");
        assert_eq!((path, around), (vec!["a".to_owned()], vec![named(&["a"], "calendar")]));
        let (path, around) = xpath_place("//field[@name='a']/calendar/group/following-sibling::div");
        assert_eq!((path, around), (vec!["a".to_owned()], vec![named(&["a"], "calendar")]));
        let (path, around) = xpath_place("//field[@name='a']/calendar/parent::field/list");
        assert_eq!((path, around), (vec!["a".to_owned()], vec![named(&["a"], "list")]));
        let (path, around) = xpath_place("//field[@name='a']/calendar/parent::field[@name='a']/list");
        assert_eq!((path, around), (vec!["a".to_owned()], vec![named(&["a"], "list")]));
        let (path, around) = xpath_place("//field[@name='a']/self::field[@name='a']/calendar");
        assert_eq!((path, around), (vec!["a".to_owned()], vec![named(&["a"], "calendar")]));
        assert_eq!(
            xpath_place("//field[@name='a']/calendar/parent::field[@name='a']").0,
            ["~a"]
        );
        assert_eq!(xpath_place("//field[@name='a']/..").0, [""; 0]);
        assert_eq!(xpath_place("//field[@name='a']/following-sibling::group").0, [""; 0]);
        assert_eq!(xpath_place("//calendar/field[@name='b']").0, ["?", "~b"]);
        assert_eq!(xpath_place("//calendar/field[@name='b']/..").0, ["?"]);
    }

    #[test]
    fn an_xpath_step_that_may_leave_a_subview_anywhere_has_an_unknown_place() {
        for expr in [
            "//field[@name='a']/list/field[@name='b']/ancestor::group",
            "//field[@name='a']/list/following::div",
            "//field[@name='a']/list/field[@name='b']/preceding::field[@name='c']",
            "//field[@name='a']//group/..",
            "//field[@name='a']/list//group/following-sibling::div",
        ] {
            let (path, around) = xpath_place(expr);
            assert_eq!((path, around.len()), (vec!["?".to_owned()], 0), "{expr}");
        }
    }

    #[test]
    fn an_xpath_reads_only_its_top_level_steps() {
        let (path, _) = xpath_place("//div[field[@name='a']/form]/field[@name='b']");
        assert_eq!(path, ["~b"]);
        let (path, around) = xpath_place("//field[@name='a']/list[@string='a/b']/field[@name='b']");
        assert_eq!(
            (path, around),
            (vec!["a".to_owned(), "~b".to_owned()], vec![named(&["a"], "list")])
        );
        let (path, around) = xpath_place("//field[@name='a']/child::form//descendant::field[@name='b']");
        assert_eq!(
            (path, around),
            (vec!["a".to_owned(), "~b".to_owned()], vec![named(&["a"], "form")])
        );
    }

    #[test]
    fn a_tag_spec_on_a_subview_tag_has_an_unknown_place() {
        for spec in [
            r#"<list><field name="c"/></list>"#,
            r#"<kanban position="inside"><field name="c"/></kanban>"#,
            r#"<calendar position="inside"><field name="c"/></calendar>"#,
            r#"<calendar><field name="c"/></calendar>"#,
            r#"<xpath expr="//calendar" position="inside"><field name="c"/></xpath>"#,
            r#"<xpath expr="/calendar"><field name="c"/></xpath>"#,
        ] {
            assert_eq!(field_paths(&inheriting(spec)), [vec!["?", "c"]], "{spec}");
        }
        let added = r#"<field name="a" position="after"><list><field name="c"/></list></field>"#;
        assert_eq!(field_paths(&inheriting(added)), [vec!["~a", "c"]]);
    }

    #[test]
    fn reads_a_function_at_its_name() {
        let facts = analyze(
            "<odoo><data>\n<function model=\"m\" name=\"a\"/>\n<function name=\"b\"/>\n<function model=\"m\"/>\n</data></odoo>",
        );
        let found: Vec<_> = facts
            .functions
            .iter()
            .map(|f| {
                (
                    f.model.as_str(),
                    f.method.value.as_str(),
                    f.method.pos.line,
                    f.method.pos.col,
                )
            })
            .collect();
        assert_eq!(found, [("m", "a", 2, 27)]);
    }

    fn action_facts(records: &str) -> Vec<ActionFact> {
        analyze(&format!("<odoo>{records}</odoo>")).actions
    }

    fn actions(records: &str) -> Vec<(Option<String>, Option<String>)> {
        let value = |v: &ActionValue| match v {
            ActionValue::Literal(s) => Some(s.value.clone()),
            _ => None,
        };
        let read = |a: &ActionFact| (value(&a.model), value(&a.view_mode));
        action_facts(records).iter().map(read).collect()
    }

    fn action_record(fields: &str) -> String {
        format!(r#"<record id="a" model="ir.actions.act_window">{fields}</record>"#)
    }

    fn literal_of(value: &ActionValue) -> &Spanned<String> {
        match value {
            ActionValue::Literal(s) => s,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn reads_an_action_record_at_its_text() {
        let facts = analyze(&format!(
            "<odoo>\n{}</odoo>",
            action_record("<field name=\"res_model\">\n  a.b\n</field><field name=\"view_mode\">list,gantt</field>")
        ));
        let action = &facts.actions[0];
        let model = literal_of(&action.model);
        assert_eq!((model.value.as_str(), model.pos.line, model.pos.col), ("a.b", 3, 3));
        assert_eq!(literal_of(&action.view_mode).value, "list,gantt");
        assert_eq!(action.id.as_deref(), Some("a"));
    }

    #[test]
    fn tells_a_write_that_is_no_literal_from_no_write() {
        for fields in [
            r#"<field name="res_model" eval="'a.b'"/><field name="view_mode" eval="'list'"/>"#,
            r#"<field name="res_model" eval="'a.b'">a.b</field><field name="view_mode" eval="'list'">list</field>"#,
            r#"<field name="res_model"/><field name="view_mode"></field>"#,
            r#"<field name="res_model">  </field><field name="view_mode"> </field>"#,
        ] {
            let actions = action_facts(&action_record(fields));
            assert!(matches!(actions[0].model, ActionValue::Opaque), "{fields}");
            assert!(matches!(actions[0].view_mode, ActionValue::Opaque), "{fields}");
        }
        let actions = action_facts(&action_record(""));
        assert!(matches!(actions[0].model, ActionValue::Unset));
        assert!(matches!(actions[0].view_mode, ActionValue::Unset));
    }

    #[test]
    fn reads_an_act_window_tag_at_its_attributes() {
        let text = "<odoo>\n<act_window id=\"a\" res_model=\"a.b\" view_mode=\"gantt\"/>\n</odoo>";
        let facts = analyze(text);
        let action = &facts.actions[0];
        let model = literal_of(&action.model);
        assert_eq!((model.value.as_str(), model.pos.line, model.pos.col), ("a.b", 2, 31));
        assert_eq!(literal_of(&action.view_mode).value, "gantt");
        assert_eq!(
            actions(r#"<act_window id="a" res_model=" " view_mode=""/>"#),
            [(None, None)]
        );
        let bare = action_facts(r#"<act_window id="a"/>"#);
        assert!(matches!(bare[0].view_mode, ActionValue::Opaque));
    }

    #[test]
    fn reads_the_views_an_action_names() {
        let named = |fields: &str| {
            let action = action_facts(&action_record(fields)).remove(0);
            (action.view_kinds, action.view_of_any_kind)
        };
        let none = (vec![], false);
        let kinds = |k: &[&str]| (k.iter().map(|k| (*k).to_owned()).collect::<Vec<_>>(), false);
        assert_eq!(named(r#"<field name="view_id" ref="v"/>"#), none);
        assert_eq!(
            named(r#"<field name="context">{'gantt_view_ref': 'm.v'}</field>"#),
            none
        );
        assert_eq!(
            named(
                r#"<field name="view_ids" eval="[(5, 0, 0), (0, 0, {'view_mode': 'gantt', 'view_id': ref('v')}), Command.create(dict(view_mode='map'))]"/>"#
            ),
            kinds(&["gantt"])
        );
        assert_eq!(
            named(r#"<field name="view_ids" eval="[(0, 0, {'view_mode': 'gantt'}), (4, ref('row'))]"/>"#),
            (vec![], true)
        );
        assert_eq!(
            named(r#"<field name="view_ids" eval="[(6, 0, [ref('row')])]"/>"#),
            (vec![], true)
        );
        assert_eq!(named(r#"<field name="view_ids" eval="[(5, 0, 0)]"/>"#), none);
        assert_eq!(named(r#"<field name="view_ids" eval=""/>"#), none);
        assert_eq!(named(r#"<field name="view_ids"/>"#), none);
    }

    #[test]
    fn reads_the_rows_without_a_view_and_a_clear_of_an_action() {
        let read = |fields: &str| {
            let action = action_facts(&action_record(fields)).remove(0);
            (action.bare_kinds, action.clears_rows)
        };
        assert_eq!(
            read(r#"<field name="view_ids" eval="[(5, 0, 0), (0, 0, {'view_mode': 'gantt'})]"/>"#),
            (vec!["gantt".to_owned()], RowsClear::Listed)
        );
        assert_eq!(
            read(
                r#"<field name="view_ids" eval="[(0, 0, {'view_mode': 'gantt'})]"/><field name="view_ids" eval="False"/>"#
            ),
            (vec![], RowsClear::Falsy)
        );
        assert_eq!(
            read(r#"<field name="view_ids" eval="[(0, 0, {'view_mode': 'map'}), (5, 0, 0)]"/>"#),
            (vec![], RowsClear::Maybe)
        );
        assert_eq!(
            read(r#"<field name="view_ids" search="[]" eval="[(4, ref('r'))]"/>"#).1,
            RowsClear::Maybe
        );
        assert_eq!(
            read(r#"<field name="view_ids" search="[]" eval="[(0, 0, {'view_mode': 'gantt'})]"/>"#),
            (vec![], RowsClear::Maybe)
        );
        for fields in [
            "",
            r#"<field name="view_ids"/>"#,
            r#"<field name="view_ids" eval=""/>"#,
            r#"<field name="view_ids" eval="[]"/>"#,
            r#"<field name="view_ids"><record model="ir.actions.act_window.view"><field name="view_mode">gantt</field></record></field>"#,
        ] {
            assert_eq!(read(fields), (vec![], RowsClear::Kept), "{fields}");
        }
    }

    #[test]
    fn reads_what_a_delete_removes() {
        let facts = analyze(
            r#"<odoo><delete model="m" id="r"/><data><delete model="m" search="[]" id=""/></data><delete id="x"/><delete model="m" search=""/></odoo>"#,
        );
        let deletes: Vec<_> = facts
            .deletes
            .iter()
            .map(|d| (d.model.as_str(), d.id.as_deref(), d.search))
            .collect();
        assert_eq!(
            deletes,
            [("m", Some("r"), false), ("m", None, true), ("m", None, false)]
        );
    }

    #[test]
    fn reads_the_rows_an_action_takes_and_a_row_id() {
        let action = action_facts(&action_record(
            r#"<field name="view_ids" eval="[(4, ref('r'))]"/><field name="view_ids" eval="[Command.delete(ref('s'))]"/>"#,
        ))
        .remove(0);
        assert_eq!(action.takes_rows, ["s"]);
        assert_eq!(action.row, None);
        let updater = action_facts(&action_record(
            r#"<field name="view_ids" eval="[(4, ref('r')), Command.update(ref('s'), {})]"/>"#,
        ))
        .remove(0);
        assert_eq!(
            (updater.takes_rows, updater.updates_rows),
            (vec!["r".to_owned()], vec!["s".to_owned()])
        );
        let searched = action_facts(&action_record(
            r#"<field name="view_ids" search="[]" eval="[(4, ref('r')), (1, ref('s'), {})]"/>"#,
        ))
        .remove(0);
        assert!(searched.takes_rows.is_empty() && searched.updates_rows.is_empty());
        let row = action_facts(
            r#"<record id="r" model="ir.actions.act_window.view"><field name="view_mode">gantt</field><field name="view_id" ref="v"/><field name="act_window_id" ref="a"/></record>"#,
        )
        .remove(0);
        assert_eq!((row.id.as_deref(), row.row.as_deref()), (Some("a"), Some("r")));
    }

    #[test]
    fn the_last_view_ids_names_the_views() {
        let action = action_facts(&action_record(
            r#"<field name="view_ids" eval="[(0, 0, {'view_mode': 'gantt', 'view_id': ref('v')})]"/><field name="view_ids" eval="[(0, 0, {'view_mode': 'map', 'view_id': ref('w')})]"/>"#,
        ))
        .remove(0);
        assert_eq!(action.view_kinds, ["map"]);
    }

    #[test]
    fn reads_the_last_context_of_an_action() {
        let kinds_of = |fields: &str| action_facts(&action_record(fields)).remove(0).context_kinds;
        let some = |k: &[&str]| Some(k.iter().map(|k| (*k).to_owned()).collect::<Vec<_>>());
        assert_eq!(kinds_of(""), None);
        assert_eq!(kinds_of(r#"<field name="context"/>"#), some(&[]));
        assert_eq!(
            kinds_of(r#"<field name="context">{'gantt_view_ref': 'm.v', 'x': 1}</field>"#),
            some(&["gantt"])
        );
        assert_eq!(
            kinds_of(r#"<field name="context" eval="dict(map_view_ref='m.v')"/>"#),
            some(&["map"])
        );
        assert_eq!(
            kinds_of(r#"<field name="context" eval="">{'gantt_view_ref': 'm.v'}</field>"#),
            some(&["gantt"])
        );
        assert_eq!(
            kinds_of(r#"<field name="context">{'gantt_view_ref': 'm.v'}</field><field name="context">{}</field>"#),
            some(&[])
        );
    }

    #[test]
    fn reads_a_view_id_as_odoo_does() {
        let view_id = |field: &str| action_facts(&action_record(field)).remove(0).view_id;
        let by_ref = |id: &str| Many2oneValue::Ref(id.to_owned());
        assert_eq!(view_id(""), Many2oneValue::Unset);
        for field in [
            r#"<field name="view_id" ref="v"/>"#,
            r#"<field name="view_id" eval="ref('v')"/>"#,
            r#"<field name="view_id" ref="" eval="ref('v')"/>"#,
            r#"<field name="view_id" eval="False"/><field name="view_id" ref="v"/>"#,
        ] {
            assert_eq!(view_id(field), by_ref("v"), "{field}");
        }
        for field in [
            r#"<field name="view_id" search="[('name', '=', 'v')]"/>"#,
            r#"<field name="view_id" search="[('name', '=', 'v')]" eval="False"/>"#,
            r#"<field name="view_id" search="[('name', '=', 'v')]" ref="v"/>"#,
            r#"<field name="view_id">7</field>"#,
            r#"<field name="view_id" eval="x"/>"#,
            r#"<field name="view_id" eval="ref('v') or False"/>"#,
        ] {
            assert_eq!(view_id(field), Many2oneValue::Unread, "{field}");
        }
        for field in [
            r#"<field name="view_id"/>"#,
            r#"<field name="view_id" ref=""/>"#,
            r#"<field name="view_id" search=""/>"#,
            r#"<field name="view_id" eval="False"/>"#,
            r#"<field name="view_id" ref="" eval="False"/>"#,
            r#"<field name="view_id" eval="0"/>"#,
            r#"<field name="view_id" ref="v"/><field name="view_id" eval="False"/>"#,
        ] {
            assert_eq!(view_id(field), Many2oneValue::Cleared, "{field}");
        }
    }

    #[test]
    fn reads_the_last_model_and_mode_of_an_action() {
        let fields = r#"<field name="res_model">a.b</field><field name="res_model">c.d</field>
            <field name="view_mode">gantt</field><field name="view_mode">map</field>"#;
        assert_eq!(
            actions(&action_record(fields)),
            [(Some("c.d".to_owned()), Some("map".to_owned()))]
        );
        let empty_eval = r#"<field name="res_model" eval="">a.b</field><field name="view_mode" eval="">gantt</field>"#;
        assert_eq!(
            actions(&action_record(empty_eval)),
            [(Some("a.b".to_owned()), Some("gantt".to_owned()))]
        );
    }

    #[test]
    fn reads_the_views_an_act_window_tag_names() {
        let action = action_facts(r#"<act_window id="a" view_id="v" context="{'map_view_ref': 'm.v'}"/>"#).remove(0);
        assert_eq!(action.context_kinds, Some(vec!["map".to_owned()]));
        assert_eq!(action.view_id, Many2oneValue::Ref("v".to_owned()));
        assert!(action.view_kinds.is_empty());
        assert!(!action.view_of_any_kind);
        for tag in [r#"<act_window id="a" view_id=""/>"#, r#"<act_window id="a"/>"#] {
            let action = action_facts(tag).remove(0);
            assert_eq!(action.view_id, Many2oneValue::Cleared, "{tag}");
            assert_eq!(action.context_kinds, Some(vec![]), "{tag}");
        }
    }

    #[test]
    fn reads_a_view_row_as_a_write_to_its_action() {
        let row = |fields: &str| format!(r#"<record id="r" model="ir.actions.act_window.view">{fields}</record>"#);
        let rows = action_facts(&row(
            r#"<field name="view_mode">gantt</field><field name="view_id" ref="v"/><field name="act_window_id" ref="m.a"/>"#,
        ));
        assert_eq!(rows[0].id.as_deref(), Some("m.a"));
        assert_eq!(rows[0].view_kinds, ["gantt"]);
        assert!(!rows[0].view_of_any_kind);
        let hidden = action_facts(&row(
            r#"<field name="view_mode" eval="'gantt'"/><field name="view_id" ref="v"/><field name="act_window_id" ref="a"/>"#,
        ));
        assert!(hidden[0].view_of_any_kind);
        let last_mode = action_facts(&row(
            r#"<field name="view_mode">gantt</field><field name="view_mode">map</field><field name="view_id" ref="v"/><field name="act_window_id" ref="a"/>"#,
        ));
        assert_eq!(last_mode[0].view_kinds, ["map"]);
        let cleared = row(
            r#"<field name="view_mode">gantt</field><field name="view_id" ref="v"/><field name="view_id" eval="False"/><field name="act_window_id" ref="a"/>"#,
        );
        let cleared = action_facts(&cleared);
        assert!(cleared[0].view_kinds.is_empty() && !cleared[0].view_of_any_kind);
        assert_eq!(cleared[0].bare_kinds, ["gantt"]);
        let no_view = row(r#"<field name="view_mode">gantt</field><field name="act_window_id" ref="a"/>"#);
        let bare = action_facts(&no_view);
        assert_eq!(
            (bare[0].bare_kinds.as_slice(), bare[0].row.as_deref()),
            (&["gantt".to_owned()][..], Some("r"))
        );
        assert!(bare[0].view_kinds.is_empty() && !bare[0].view_of_any_kind);
        for fields in [
            r#"<field name="view_mode" eval="'gantt'"/><field name="view_id" eval="False"/>"#,
            r#"<field name="view_mode"> gantt </field><field name="view_id" ref="v"/><field name="view_id" eval="None"/>"#,
        ] {
            let bare = action_facts(&row(&format!(r#"{fields}<field name="act_window_id" ref="a"/>"#)));
            assert_eq!(bare[0].bare_kinds, ["gantt"], "{fields}");
        }
        for fields in [
            r#"<field name="view_mode" eval="mode"/>"#,
            r#"<field name="view_mode"> </field>"#,
            r#"<field name="view_mode">gantt</field><field name="view_id" eval="view"/>"#,
            "",
        ] {
            let rows = action_facts(&row(&format!(r#"{fields}<field name="act_window_id" ref="a"/>"#)));
            assert!(rows.iter().all(|r| r.bare_kinds.is_empty()), "{fields}");
        }
        let no_action = row(r#"<field name="view_mode">gantt</field><field name="view_id" ref="v"/>"#);
        assert!(action_facts(&no_action).is_empty());
        let searched = action_facts(&row(
            r#"<field name="view_mode">gantt</field><field name="view_id" search="[]"/><field name="act_window_id" ref="a"/>"#,
        ));
        assert_eq!(searched[0].view_kinds, ["gantt"]);
    }

    #[test]
    fn reads_the_action_of_a_row_as_odoo_does() {
        let action_of = |fields: &str| {
            let head = r#"<field name="view_mode">gantt</field><field name="view_id" ref="v"/>"#;
            let row = format!(r#"<record id="r" model="ir.actions.act_window.view">{head}{fields}</record>"#);
            action_facts(&row).pop().map(|a| a.id.unwrap())
        };
        for (fields, action) in [
            (r#"<field name="act_window_id" eval="ref('m.a')"/>"#, "m.a"),
            (r#"<field name="act_window_id" eval="ref('a', False)"/>"#, "a"),
            (r#"<field name="act_window_id" ref="" eval="ref('a')"/>"#, "a"),
            (r#"<field name="act_window_id" ref="a" eval="ref('b')"/>"#, "a"),
            (
                r#"<field name="act_window_id" ref="b"/><field name="act_window_id" eval="ref('a')"/>"#,
                "a",
            ),
            (r#"<field name="act_window_id" eval="ref ('a')"/>"#, "a"),
            (r#"<field name="act_window_id" eval="ref ( 'm.a' )"/>"#, "m.a"),
            (r#"<field name="act_window_id" ref="a" eval="[(4, ref('b'))]"/>"#, "a"),
        ] {
            assert_eq!(action_of(fields).as_deref(), Some(action), "{fields}");
        }
        for fields in [
            r#"<field name="act_window_id" search="[]" ref="a"/>"#,
            r#"<field name="act_window_id" eval="False"/>"#,
            r#"<field name="act_window_id" eval="ref('a') or False"/>"#,
            r#"<field name="act_window_id" ref="a"/><field name="act_window_id" eval="False"/>"#,
            r#"<field name="act_window_id" eval="[(4, ref('a'))]"/>"#,
            r#"<field name="act_window_id" eval="[(6, 0, [ref('a')])]"/>"#,
            r#"<field name="act_window_id" eval="[Command.link(ref('a'))]"/>"#,
            r#"<field name="act_window_id" eval="a"/>"#,
        ] {
            assert_eq!(action_of(fields), None, "{fields}");
        }
    }

    #[test]
    fn reads_a_row_nested_in_view_ids_for_the_enclosing_action() {
        let nested = |row: &str, series: Option<Series>| {
            let record = format!(r#"<record model="ir.actions.act_window.view">{row}</record>"#);
            let action = action_record(&format!(r#"<field name="view_ids">{record}</field>"#));
            let mut actions = super::analyze(&format!("<odoo>{action}</odoo>"), series).actions;
            assert_eq!(actions.len(), 1, "{row}");
            let action = actions.remove(0);
            assert_eq!(action.id.as_deref(), Some("a"), "{row}");
            (action.view_kinds, action.view_of_any_kind)
        };
        let of = |kind: &str| (vec![kind.to_owned()], false);
        let none = (vec![], false);
        for (row, read) in [
            (
                r#"<field name="view_mode">gantt</field><field name="view_id" ref="v"/>"#,
                of("gantt"),
            ),
            (
                r#"<field name="view_mode">gantt</field><field name="view_id" search="[]"/>"#,
                of("gantt"),
            ),
            (
                r#"<field name="view_mode" eval="'gantt'"/><field name="view_id" ref="v"/>"#,
                (vec![], true),
            ),
            (r#"<field name="view_mode">gantt</field>"#, none.clone()),
            (
                r#"<field name="view_mode">gantt</field><field name="view_id" ref="v"/><field name="act_window_id" ref="b"/>"#,
                of("gantt"),
            ),
        ] {
            assert_eq!(nested(row, None), read, "{row}");
            assert_eq!(nested(row, Series::parse("15.1")), read, "{row}");
            assert_eq!(nested(row, Series::parse("15.0")), none, "{row}");
        }
    }

    #[test]
    fn reads_a_nested_record_from_the_series_that_loads_it() {
        for (model, fields) in [
            ("ir.ui.view", r#"<field name="model">m</field>"#),
            ("ir.rule", r#"<field name="domain_force">[]</field>"#),
            ("ir.model.access", r#"<field name="model_id" ref="model_m"/>"#),
            ("ir.model.fields", r#"<field name="name">x_n</field>"#),
        ] {
            let nested =
                format!(r#"<record id="n" model="{model}">{fields}<field name="a" eval="ref('gone')"/></record>"#);
            let text = format!(r#"<odoo><record id="o" model="m"><field name="rows">{nested}</field></record></odoo>"#);
            let read = |series| {
                let facts = super::analyze(&text, series);
                let ids: Vec<String> = facts.defs.into_iter().map(|d| d.id).collect();
                let writes: Vec<String> = facts.writes.into_iter().map(|w| w.model).collect();
                let records = facts.records.len();
                let rows = facts.views.len() + facts.rules.len() + facts.access.len();
                let refs: Vec<String> = facts.refs.into_iter().map(|r| r.id).collect();
                (ids, writes, records, rows, refs)
            };
            let names = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
            let old = (names(&["o"]), names(&["m"]), 1, 0, vec![]);
            assert_eq!(read(Series::parse("15.0")), old, "{model}");
            for series in [Series::parse("15.1"), None] {
                let (ids, writes, records, rows, mut refs) = read(series);
                refs.retain(|id| id == "gone");
                assert_eq!(ids, ["o", "n"], "{model}");
                assert_eq!(writes, ["m", model]);
                assert_eq!(records, 2, "{model}");
                assert_eq!(rows, usize::from(model != "ir.model.fields"), "{model}");
                assert_eq!(refs, ["gone"], "{model}");
            }
        }
    }

    #[test]
    fn reads_a_nested_child_action_from_the_series_that_loads_it() {
        let read = |model: &str, field: &str, series: Option<&str>| {
            let nested = r#"<record id="n" model="ir.actions.server"><field name="a" eval="ref('gone')"/></record>"#;
            let text = format!(
                r#"<odoo><record id="o" model="{model}"><field name="{field}">{nested}</field></record></odoo>"#
            );
            let facts = super::analyze(&text, series.map(|s| Series::parse(s).unwrap()));
            let refs = facts.refs.len();
            assert_eq!(facts.defs.len(), facts.writes.len(), "{model}");
            assert_eq!(refs + 1, facts.defs.len(), "{model}");
            refs == 1
        };
        for model in ["ir.actions.server", "ir.cron", "base.automation"] {
            for (series, loaded) in [
                (Some("15.0"), false),
                (Some("15.1"), false),
                (Some("18.0"), false),
                (Some("18.1"), false),
                (Some("18.2"), true),
                (Some("20.0"), true),
                (None, true),
            ] {
                assert_eq!(read(model, "child_ids", series), loaded, "{model} {series:?}");
            }
            assert!(read(model, "other_ids", Some("18.0")), "{model}");
        }
        assert!(read("res.partner", "child_ids", Some("18.0")));
        assert!(!read("res.partner", "child_ids", Some("15.0")));
    }

    /// `database` may be newer or older than the series the module names.
    #[test]
    fn a_nested_child_action_follows_the_series_of_the_database() {
        let text = r#"<odoo><record id="o" model="ir.actions.server"><field name="child_ids">
            <record id="n" model="ir.actions.server"/></field></record></odoo>"#;
        let defs = |series, database| super::analyze_on(text, Series::parse(series), database).defs.len();
        assert_eq!(defs("18.0", Series::parse("20.0")), 2);
        assert_eq!(defs("20.0", Series::parse("18.0")), 1);
        assert_eq!(defs("18.0", None), 2);
    }

    #[test]
    fn reads_each_eval_of_nested_records_once() {
        let refs = |source: &str| {
            let facts = analyze(&format!("<odoo>{source}</odoo>"));
            facts.refs.into_iter().map(|r| r.id).collect::<Vec<_>>()
        };
        let record = |fields: &str| format!(r#"<record model="m">{fields}</record>"#);
        let deep = record(&format!(
            r#"<field name="b" eval="ref('two')"/><field name="rows">{}</field>"#,
            record(r#"<field name="c" eval="ref('three')"/>"#)
        ));
        let outer = record(&format!(
            r#"<field name="a" eval="ref('one')"/><field name="rows">{deep}</field>"#
        ));
        assert_eq!(refs(&outer), ["one", "two", "three"]);

        // `record` reads none of these, so the field around them does.
        for source in [
            r#"<field name="rows"><record><field name="b" eval="ref('one')"/></record></field>"#,
            r#"<field name="rows"><record model="m"><field eval="ref('one')"/></record></field>"#,
            r#"<field name="arch" type="xml"><form><record model="m"><field name="b" eval="ref('one')"/></record></form></field>"#,
        ] {
            assert_eq!(refs(&record(source)), ["one"], "{source}");
        }
        let call = format!(
            r#"<function model="m" name="f">{}</function>"#,
            record(r#"<field name="b" eval="ref('one')"/>"#)
        );
        assert_eq!(refs(&call), ["one"]);
    }

    fn rule_of(fields: &str) -> RuleFact {
        let record = format!(r#"<odoo><record id="r" model="ir.rule">{fields}</record></odoo>"#);
        analyze(&record).rules.remove(0)
    }

    fn model_of(field: &str) -> (Option<String>, bool) {
        let rule = rule_of(field);
        let value = match rule.model {
            ActionValue::Literal(m) => Some(m.value),
            ActionValue::Opaque => None,
            ActionValue::Unset => panic!("{field}"),
        };
        (value, rule.by_name)
    }

    #[test]
    fn reads_the_forms_of_a_rule_model() {
        let id = |id: &str| (Some(id.to_owned()), false);
        assert_eq!(model_of(r#"<field name="model_id" ref="model_a"/>"#), id("model_a"));
        assert_eq!(model_of(r#"<field name="model_id" ref="m.model_a"/>"#), id("m.model_a"));
        assert_eq!(
            model_of(r#"<field name="model_id" eval="ref('m.model_a')"/>"#),
            id("m.model_a")
        );
        assert_eq!(
            model_of(r#"<field name="model_id" search="[('model', '=', 'a.b')]"/>"#),
            (Some("a.b".to_owned()), true)
        );
        assert_eq!(
            model_of(r#"<field name="model_id" model="ir.model" search="[('model', '=', 'a.b')]"/>"#),
            (Some("a.b".to_owned()), true)
        );
    }

    #[test]
    fn a_rule_model_only_a_run_tells_is_no_literal() {
        for field in [
            r#"<field name="model_id" eval="ref('a') or ref('b')"/>"#,
            r#"<field name="model_id" eval="False"/>"#,
            r#"<field name="model_id" search="[('name', '=', 'a')]"/>"#,
            r#"<field name="model_id" search="[('model', '=', 'a')]" use="model"/>"#,
            r#"<field name="model_id" search="[('model', '=', 'a')]" model="ir.ui.view"/>"#,
            r#"<field name="model_id" ref=""/>"#,
            r#"<field name="model_id"/>"#,
            r#"<field name="model_id">3</field>"#,
        ] {
            assert_eq!(model_of(field), (None, false), "{field}");
        }
    }

    #[test]
    fn a_nested_rule_takes_the_model_of_its_parent() {
        let text = r#"<odoo><record id="m" model="ir.model"><field name="rule_ids">
            <record id="r" model="ir.rule"><field name="model_id" ref="model_a"/></record>
        </field></record></odoo>"#;
        assert!(matches!(analyze(text).rules[0].model, ActionValue::Opaque));
    }

    #[test]
    fn reads_the_domain_of_a_rule() {
        let rule = rule_of("<field name=\"domain_force\">\n  [('a', '=', 1)]\n</field>");
        assert_eq!(rule.fields[0].value, "a");
        assert_eq!(rule.fields[0].pos.line, 2);
        let rule = rule_of(r#"<field name="domain_force" eval="[('b', '=', 1)]"/>"#);
        assert_eq!(rule.fields[0].value, "b");
        let access = analyze(
            r#"<odoo><record id="r" model="ir.access"><field name="domain">[('c', '=', 1)]</field></record></odoo>"#,
        );
        assert_eq!(access.rules[0].fields[0].value, "c");
    }

    #[test]
    fn a_rule_domain_only_a_run_tells_replaces_without_naming_fields() {
        for field in [
            r#"<field name="domain_force" ref="a"/>"#,
            r#"<field name="domain_force" search="[]"/>"#,
            r#"<field name="domain_force" file="a.txt"/>"#,
            r#"<field name="domain_force" type="xml"><a/></field>"#,
            r#"<field name="domain_force" type="char">[('a', '=', 1)]</field>"#,
            r#"<field name="domain_force"><function model="m" name="n"/></field>"#,
            r#"<field name="domain_force" type="xml"></field>"#,
            "<field name=\"domain_force\">\n  </field>",
        ] {
            let rule = rule_of(field);
            assert!(matches!(rule.domain, ActionValue::Opaque), "{field}");
            assert!(rule.fields.is_empty(), "{field}");
        }
        let unset = rule_of(r#"<field name="name">a</field>"#);
        assert!(matches!(unset.domain, ActionValue::Unset));
    }

    #[test]
    fn a_false_or_empty_rule_domain_is_an_empty_literal() {
        let empty = |field: &str| matches!(&rule_of(field).domain, ActionValue::Literal(d) if d.value.is_empty());
        for field in [
            r#"<field name="domain_force"/>"#,
            r#"<field name="domain_force"></field>"#,
            r#"<field name="domain_force" eval=""/>"#,
            r#"<field name="domain_force" eval=" False "/>"#,
            r#"<field name="domain_force" eval="None"/>"#,
            r#"<field name="domain_force" eval="''"/>"#,
        ] {
            assert!(empty(field), "{field}");
            assert!(rule_of(field).fields.is_empty(), "{field}");
        }
        for field in [
            r#"<field name="domain_force">False</field>"#,
            r#"<field name="domain_force" eval="0"/>"#,
            "<field name=\"domain_force\">\n  </field>",
            r#"<field name="domain_force" type="xml"/>"#,
        ] {
            assert!(!empty(field), "{field}");
        }
    }

    #[test]
    fn reads_the_groups_and_permissions_of_a_rule() {
        let rule = rule_of(
            r#"<field name="groups" eval="[(4, ref('base.group_portal'))]"/><field name="perm_read" eval="False"/><field name="perm_write">0</field><field name="perm_create" eval="x"/>"#,
        );
        assert_eq!(rule.groups.added, ["base.group_portal"]);
        assert!(rule.groups.keeps && !rule.groups.opaque && !rule.access);
        let set = Flag::Set;
        assert_eq!(rule.perms, [set(false), set(false), Flag::Opaque, Flag::Unset]);
        let unset = rule_of(r#"<field name="name">a</field>"#);
        assert!(unset.groups.keeps && unset.groups.added.is_empty() && !unset.groups.opaque);
        assert_eq!(unset.perms, [Flag::Unset; 4]);
        for field in [
            r#"<field name="groups" eval="[(3, ref('base.group_portal'))]"/>"#,
            r#"<field name="groups" search="[]"/>"#,
            r#"<field name="groups" eval="[(4, ref('a'))]" ref="b"/>"#,
        ] {
            assert!(rule_of(field).groups.opaque, "{field}");
        }
        let replaced = rule_of(r#"<field name="groups" eval="[Command.set([ref('a')])]"/>"#).groups;
        assert_eq!(replaced.added, ["a"]);
        assert!(!replaced.keeps);
    }

    #[test]
    fn reads_the_group_and_operation_of_an_access_record() {
        let access = |fields: &str| {
            let record = format!(r#"<odoo><record id="r" model="ir.access">{fields}</record></odoo>"#);
            analyze(&record).rules.remove(0)
        };
        let read = access(r#"<field name="group_id" ref="base.group_portal"/><field name="operation">r</field>"#);
        assert!(read.access);
        assert_eq!(read.groups.added, ["base.group_portal"]);
        assert!(!read.groups.keeps && !read.groups.opaque);
        let set = Flag::Set;
        assert_eq!(read.perms, [set(true), set(false), set(false), set(false)]);
        let by_eval = access(r#"<field name="group_id" eval="ref('g')"/><field name="operation" eval="'cud'"/>"#);
        assert_eq!(by_eval.groups.added, ["g"]);
        assert_eq!(by_eval.perms, [set(false), set(true), set(true), set(true)]);
        let cleared = access(r#"<field name="group_id" eval="False"/><field name="operation" eval="op"/>"#);
        assert!(cleared.groups.added.is_empty() && !cleared.groups.opaque);
        assert_eq!(cleared.perms, [Flag::Opaque; 4]);
        assert!(access(r#"<field name="group_id" eval="group"/>"#).groups.opaque);
    }

    #[test]
    fn reads_a_flag_as_the_loader_does() {
        let perm = |field: &str| rule_of(&format!(r#"<field name="perm_read" {field}"#)).perms[0];
        assert_eq!(perm(r#"eval="True"/>"#), Flag::Set(true));
        assert_eq!(perm(r#"eval=" 1 "/>"#), Flag::Set(true));
        assert_eq!(perm(r#"eval="None"/>"#), Flag::Set(false));
        assert_eq!(perm(r#"eval="0"/>"#), Flag::Set(false));
        assert_eq!(perm(r#"eval="2"/>"#), Flag::Opaque);
        assert_eq!(perm(r#"eval="not x"/>"#), Flag::Opaque);
        assert_eq!(perm(r#"ref="a"/>"#), Flag::Opaque);
        assert_eq!(perm(">off</field>"), Flag::Set(false));
        assert_eq!(perm("> False </field>"), Flag::Set(true));
        assert_eq!(perm("/>"), Flag::Set(true));
    }

    #[test]
    fn reads_a_string_eval_as_the_loader_converts_it() {
        let perm = |eval: &str, series: &str| {
            let record = format!(
                r#"<odoo><record id="r" model="ir.rule"><field name="perm_read" eval="{eval}"/></record></odoo>"#
            );
            super::analyze(&record, Series::parse(series)).rules.remove(0).perms[0]
        };
        for series in ["10.0", "18.0", "none"] {
            for eval in ["''", "'yes'", "' 0'", "'False '"] {
                assert_eq!(perm(eval, series), Flag::Set(true), "{eval} {series}");
            }
            for eval in ["'0'", "'False'", "'OFF'", "&quot;false&quot;"] {
                assert_eq!(perm(eval, series), Flag::Set(false), "{eval} {series}");
            }
        }
        for eval in ["'0'", "'False'", "'off'", "' '"] {
            assert_eq!(perm(eval, "9.0"), Flag::Set(true), "{eval}");
        }
        assert_eq!(perm("''", "9.0"), Flag::Set(false));
        assert_eq!(perm("False", "9.0"), Flag::Set(false));
        assert_eq!(perm("x", "9.0"), Flag::Opaque);
    }

    #[test]
    fn reads_text_before_10_0_as_the_string_stored() {
        for series in ["9.0", "9.saas~10"] {
            let rule = |fields: &str| {
                let record = format!(r#"<odoo><record id="r" model="ir.rule">{fields}</record></odoo>"#);
                super::analyze(&record, Series::parse(series)).rules.remove(0)
            };
            for text in ["0", "false", "OFF", " "] {
                let fields = format!(r#"<field name="perm_read">{text}</field><field name="active">{text}</field>"#);
                let read = rule(&fields);
                assert_eq!(read.perms[0], Flag::Set(true), "{text:?} {series}");
                assert_eq!(read.active, Some(true), "{text:?} {series}");
            }
            let empty = rule(r#"<field name="perm_read"/><field name="active"></field>"#);
            assert_eq!(empty.perms[0], Flag::Set(false), "{series}");
            assert_eq!(empty.active, Some(false), "{series}");
        }
    }

    #[test]
    fn reads_empty_text_as_none_on_10_0_and_as_a_string_from_11_0() {
        let rule = |series: &str| {
            let fields =
                r#"<field name="perm_read"/><field name="active"></field><field name="perm_write" eval="''"/>"#;
            let record = format!(r#"<odoo><record id="r" model="ir.rule">{fields}</record></odoo>"#);
            super::analyze(&record, Series::parse(series)).rules.remove(0)
        };
        let ten = rule("10.0");
        assert_eq!((ten.perms[0], ten.active), (Flag::Set(false), Some(false)));
        assert_eq!(ten.perms[1], Flag::Set(true));
        for series in ["11.0", "18.0", "none"] {
            let read = rule(series);
            assert_eq!((read.perms[0], read.active), (Flag::Set(true), Some(true)), "{series}");
            assert_eq!(read.perms[1], Flag::Set(true), "{series}");
        }
    }

    #[test]
    fn reads_active_as_the_loader_does() {
        let active = |field: &str| rule_of(field).active;
        assert_eq!(active(r#"<field name="name">a</field>"#), None);
        for field in [
            r#"<field name="active" eval="True"/>"#,
            r#"<field name="active" eval="1"/>"#,
            r#"<field name="active">True</field>"#,
            r#"<field name="active">yes</field>"#,
            r#"<field name="active"> False </field>"#,
            r#"<field name="active"/>"#,
        ] {
            assert_eq!(active(field), Some(true), "{field}");
        }
        for field in [
            r#"<field name="active" eval="False"/>"#,
            r#"<field name="active" eval="0"/>"#,
            r#"<field name="active" eval="not x"/>"#,
            r#"<field name="active">False</field>"#,
            r#"<field name="active">0</field>"#,
            r#"<field name="active">OFF</field>"#,
            r#"<field name="active" ref="a"/>"#,
        ] {
            assert_eq!(active(field), Some(false), "{field}");
        }
    }

    #[test]
    fn an_access_record_grants_with_a_group_only() {
        let access = |model: &str, group: &str| {
            let record = format!(
                r#"<odoo><record id="a" model="{model}"><field name="model_id" ref="model_a"/>{group}</record></odoo>"#
            );
            analyze(&record).access.len()
        };
        assert_eq!(access("ir.model.access", ""), 1);
        assert_eq!(access("ir.access", ""), 0);
        assert_eq!(access("ir.access", r#"<field name="group_id" ref=""/>"#), 0);
        assert_eq!(access("ir.access", r#"<field name="group_id" ref="g"/>"#), 1);
        assert_eq!(access("ir.access", r#"<field name="group_id" eval="ref('g')"/>"#), 1);
    }

    #[test]
    fn a_rule_reads_the_last_field_of_a_name() {
        let rule = rule_of(
            r#"<field name="model_id" ref="model_a"/><field name="model_id" ref="model_b"/><field name="domain_force">[('a', '=', 1)]</field><field name="domain_force">[('b', '=', 1)]</field><field name="active" eval="True"/><field name="active" eval="False"/>"#,
        );
        assert!(matches!(rule.model, ActionValue::Literal(ref m) if m.value == "model_b"));
        assert_eq!(rule.fields.iter().map(|f| f.value.as_str()).collect::<Vec<_>>(), ["b"]);
        assert_eq!(rule.active, Some(false));
        let access = |groups: &str| {
            let record = format!(
                r#"<odoo><record id="a" model="ir.access"><field name="model_id" ref="model_a"/>{groups}</record></odoo>"#
            );
            analyze(&record).access.len()
        };
        assert_eq!(
            access(r#"<field name="group_id" ref=""/><field name="group_id" ref="g"/>"#),
            1
        );
        assert_eq!(
            access(r#"<field name="group_id" ref="g"/><field name="group_id" ref=""/>"#),
            0
        );
    }

    /// The model and the fields of each domain fact a window action with `fields` gives.
    fn action_domains_of(fields: &str) -> Vec<(String, Vec<String>)> {
        let record = format!(r#"<odoo><record id="a" model="ir.actions.act_window">{fields}</record></odoo>"#);
        let facts = analyze(&record).action_domains;
        let named = |d: DomainFact| (d.model, d.fields.into_iter().map(|f| f.value).collect());
        facts.into_iter().map(named).collect()
    }

    #[test]
    fn a_window_action_reads_the_last_model_domain_and_context() {
        let fact =
            |model: &str, fields: &[&str]| vec![(model.to_owned(), fields.iter().map(|f| (*f).to_owned()).collect())];
        assert_eq!(
            action_domains_of(
                r#"<field name="res_model">a</field><field name="res_model">b</field><field name="domain">[('x', '=', 1)]</field><field name="domain">[('y', '=', 1)]</field><field name="context">{'group_by': 'p'}</field><field name="context">{'group_by': 'q'}</field>"#
            ),
            fact("b", &["y", "q"])
        );
        assert_eq!(
            action_domains_of(
                r#"<field name="res_model">b</field><field name="domain" eval="">[('y', '=', 1)]</field>"#
            ),
            fact("b", &["y"])
        );
        assert_eq!(
            action_domains_of(
                r#"<field name="res_model" eval="'b'">a</field><field name="domain">[('y', '=', 1)]</field>"#
            ),
            fact("b", &["y"])
        );
        assert_eq!(
            action_domains_of(
                r#"<field name="res_model" eval="">b</field><field name="domain">[('y', '=', 1)]</field>"#
            ),
            fact("b", &["y"])
        );
        for model in [r#"ref="model_b""#, r#"eval="name""#, r#"search="[]""#] {
            let fields =
                format!(r#"<field name="res_model" {model}>a</field><field name="domain">[('y', '=', 1)]</field>"#);
            assert!(action_domains_of(&fields).is_empty(), "{model}");
        }
    }

    fn server_facts(model: &str, fields: &str) -> DataFacts {
        analyze(&format!(
            "<odoo>\n<record id=\"s\" model=\"{model}\">\n{fields}</record>\n</odoo>"
        ))
    }

    fn server(fields: &str) -> ServerFact {
        server_facts("ir.actions.server", fields).servers.remove(0)
    }

    fn at(call: &Spanned<String>) -> (&str, u32, u32) {
        (call.value.as_str(), call.pos.line, call.pos.col)
    }

    #[test]
    fn reads_a_record_of_both_models() {
        let fields = r#"<field name="model_id" ref="model_a"/><field name="code">model.a()</field>"#;
        let server = server_facts("ir.actions.server", fields).servers.remove(0);
        assert!(!server.cron && server.writes_code);
        assert_eq!(server.id.as_deref(), Some("s"));
        assert_eq!(literal_of(&server.model).value, "model_a");
        assert!(server_facts("ir.cron", fields).servers[0].cron);
        assert!(server_facts("base.automation", fields).servers.is_empty());
    }

    #[test]
    fn a_call_sits_on_its_line_past_decoded_newlines() {
        let code = |text: &str| server(&format!(r#"<field name="code">{text}</field>"#)).calls;
        assert_eq!(at(&code("model.a()")[0]), ("a", 3, 26));
        assert_eq!(at(&code("\n\n  \nmodel.a()\n")[0]), ("a", 6, 7));
        assert_eq!(at(&code("x = 1\nif x:\n    model.a()\n")[0]), ("a", 5, 11));
    }

    #[test]
    fn cdata_and_entities_keep_the_line() {
        let code = |text: &str| server(&format!(r#"<field name="code">{text}</field>"#)).calls;
        assert_eq!(at(&code("<![CDATA[model.a()]]>")[0]), ("a", 3, 35));
        assert_eq!(at(&code("<![CDATA[\n\n  model.a()\n]]>")[0]), ("a", 5, 9));
        assert_eq!(at(&code("\n<![CDATA[\nmodel.a()]]>")[0]), ("a", 5, 7));
        assert_eq!(at(&code("x = 1 &lt; 2\nmodel.a()")[0]), ("a", 4, 7));
        assert_eq!(at(&code("&#32;\nmodel.a()")[0]), ("a", 4, 7));
        assert_eq!(at(&code("a = 1&#10;model.a()")[0]), ("a", 3, 36));
        assert_eq!(at(&code("a = 1 &lt; 2; model.a()")[0]), ("a", 3, 40));
        assert_eq!(at(&code("<![CDATA[a = 1]]>; model.a()")[0]), ("a", 3, 45));
        assert_eq!(at(&code("<![CDATA[a = 1]]><![CDATA[; model.a()]]>")[0]), ("a", 3, 54));
        assert_eq!(at(&code("<![CDATA[]]>model.a()")[0]), ("a", 3, 38));
        assert_eq!(at(&code("s = \"&#xE9;\"; model.a()")[0]), ("a", 3, 40));
        assert_eq!(at(&code("<![CDATA[a = \"&lt;\"; model.a()]]>")[0]), ("a", 3, 47));
        assert_eq!(at(&code("a = 1\r\nmodel.a()")[0]), ("a", 4, 7));
        assert_eq!(at(&code("<![CDATA[a = 1\r\nmodel.a()]]>")[0]), ("a", 4, 7));
        let name = report_facts("<field name=\"report_name\">&#32;a.b</field>\n");
        assert_eq!(at(literal_of(&name.template)), ("a.b", 3, 32));
    }

    #[test]
    fn a_doctype_entity_ends_the_count() {
        let code = |text: &str| {
            let doc = format!(
                "<!DOCTYPE odoo [<!ENTITY e \"a\">]>\n<odoo>\n<record id=\"s\" model=\"ir.cron\">\n\
                 <field name=\"code\">{text}</field></record>\n</odoo>"
            );
            analyze(&doc).servers.remove(0).calls
        };
        assert_eq!(at(&code("b = &e;; model.a()")[0]), ("a", 4, 24));
        assert_eq!(code("&e; = 1; model.a()")[0].value, "a");
    }

    #[test]
    fn spec_text_sits_past_the_blanks_and_markers_that_open_it() {
        let place = |text: &str| {
            let spec = format!("<a>\n<attribute name=\"widget\">{text}</attribute></a>");
            let doc = Document::parse(&spec).unwrap();
            let node = doc.root_element().first_element_child().unwrap();
            let pos = spec_raw(node, &Lines::new(&spec)).unwrap().pos;
            (pos.line, pos.col)
        };
        assert_eq!(place(" a"), (2, 27));
        assert_eq!(place("&#32;a"), (2, 31));
        assert_eq!(place("<![CDATA[a]]>"), (2, 35));
        assert_eq!(place("<![CDATA[\n\n  a]]>"), (4, 3));
        assert_eq!(place("\r\n\r\n a"), (4, 2));
        assert_eq!(place("&lt;a"), (2, 26));
        assert_eq!(place(" a &lt; b"), (2, 27));
    }

    #[test]
    fn source_offset_stops_where_it_cannot_count() {
        assert_eq!(source_offset("&lt", 0, "<x", 1), 0);
        assert_eq!(source_offset("ab", 0, "abc", 3), 2);
        assert_eq!(source_offset("\u{e9}&lt;x", 0, "a\u{e9}<x", 4), 2);
    }

    #[test]
    fn only_the_first_line_of_the_text_is_stripped() {
        let refused = |text: &str| {
            let fact = server_facts("ir.cron", &format!(r#"<field name="code">{text}</field>"#));
            fact.servers[0].refused.as_ref().map(|r| r.pos.line)
        };
        assert_eq!(refused("\n    a()\n    b()\n"), Some(5));
        assert_eq!(refused("\n    a()\nb()\n"), None);
    }

    #[test]
    fn reads_a_syntax_error_in_any_state() {
        let fact = server(r#"<field name="state">object_write</field><field name="code">return</field>"#);
        let refused = fact.refused.unwrap();
        assert_eq!((refused.pos.line, refused.pos.col), (3, 60));
        assert_eq!(refused.value, "'return' outside function");
    }

    #[test]
    fn keeps_the_last_field_of_a_name() {
        let fact = server(
            r#"<field name="model_id" ref="a"/><field name="model_id" ref="b"/>
<field name="state">other</field><field name="state">code</field>
<field name="code">model.a()</field><field name="code">model.b()</field>"#,
        );
        assert_eq!(literal_of(&fact.model).value, "b");
        assert_eq!(fact.runs_code(), Some(true));
        assert_eq!(fact.calls.iter().map(|c| c.value.as_str()).collect::<Vec<_>>(), ["b"]);
        let cleared = server(r#"<field name="code">model.a()</field><field name="code"/>"#);
        assert!(cleared.writes_code && cleared.calls.is_empty());
    }

    #[test]
    fn a_value_from_elsewhere_than_the_text_reads_no_code() {
        for field in [
            r#"<field name="code" eval="'a'">(</field>"#,
            r#"<field name="code" ref="a">(</field>"#,
            r#"<field name="code" search="[]">(</field>"#,
            r#"<field name="code" file="a.py">(</field>"#,
            r#"<field name="code" type="char">(</field>"#,
            r#"<field name="code" type="">(</field>"#,
            r#"<field name="code"><function model="m" name="n"><value>(</value></function></field>"#,
            r#"<field name="code"><!-- a -->(</field>"#,
            r#"<field name="code"><?a b?>(</field>"#,
            r#"<field name="code">a()<!-- a -->(</field>"#,
            r#"<field name="code"> </field>"#,
            r#"<field name="code"/>"#,
        ] {
            let facts = server_facts("ir.cron", field);
            assert!(facts.servers[0].refused.is_none(), "{field}");
            assert!(facts.servers[0].writes_code, "{field}");
        }
    }

    #[test]
    fn an_empty_attribute_leaves_the_text_to_read() {
        let fact = server(r#"<field name="code" eval="" ref="" search="" file="">model.a()</field>"#);
        assert_eq!(fact.calls[0].value, "a");
    }

    #[test]
    fn tells_a_state_that_runs_code() {
        let state = |fields: &str| server(fields).runs_code();
        assert_eq!(state(r#"<field name="name">a</field>"#), None);
        assert_eq!(state(r#"<field name="state">code</field>"#), Some(true));
        for field in [
            r#"<field name="state">multi</field>"#,
            r#"<field name="state"> code </field>"#,
            r#"<field name="state"/>"#,
            r#"<field name="state" eval="'code'"/>"#,
            r#"<field name="state" eval="'code'">code</field>"#,
            r#"<field name="state" type="char">code</field>"#,
        ] {
            assert_eq!(state(field), Some(false), "{field}");
        }
    }

    #[test]
    fn reads_a_nested_server_action() {
        let facts = analyze(
            r#"<odoo><record id="p" model="ir.actions.server"><field name="child_ids">
            <record id="c" model="ir.actions.server"><field name="model_id" ref="m"/></record>
        </field></record></odoo>"#,
        );
        assert_eq!(facts.servers.len(), 2);
        assert_eq!(literal_of(&facts.servers[0].model).value, "m");
        assert_eq!(literal_of(&facts.servers[0].parent).value, "p");
        assert!(matches!(facts.servers[1].parent, ActionValue::Unset));
    }

    #[test]
    fn reads_the_parent_of_a_server_action() {
        let parent = |fields: &str| server(fields).parent;
        assert!(matches!(parent(r#"<field name="name">a</field>"#), ActionValue::Unset));
        for field in [
            r#"<field name="parent_id" ref="p"/>"#,
            r#"<field name="parent_id" eval="ref('p')"/>"#,
            r#"<field name="parent_id" ref="q"/><field name="parent_id" ref="p"/>"#,
        ] {
            assert_eq!(literal_of(&parent(field)).value, "p", "{field}");
        }
        for field in [
            r#"<field name="parent_id" eval="False"/>"#,
            r#"<field name="parent_id" eval="None"/>"#,
            r#"<field name="parent_id" eval="False">3</field>"#,
            r#"<field name="parent_id"/>"#,
            r#"<field name="parent_id" ref="" eval=""/>"#,
            r#"<field name="parent_id"><!-- none --></field>"#,
            r#"<field name="parent_id" ref="p"/><field name="parent_id" eval="False"/>"#,
            r#"<field name="parent_id" ref="p"/><field name="parent_id"/>"#,
        ] {
            assert!(matches!(parent(field), ActionValue::Unset), "{field}");
        }
        for field in [
            r#"<field name="parent_id" search="[]"/>"#,
            r#"<field name="parent_id" search="[]" eval="False"/>"#,
            r#"<field name="parent_id" type="int"/>"#,
            r#"<field name="parent_id">3</field>"#,
            r#"<field name="parent_id"> </field>"#,
            r#"<field name="parent_id"> <!-- none --></field>"#,
            r#"<field name="parent_id" eval="a"/>"#,
            r#"<field name="parent_id" eval="[ref('p')]"/>"#,
        ] {
            assert!(matches!(parent(field), ActionValue::Opaque), "{field}");
        }
    }

    #[test]
    fn a_nested_server_action_takes_the_enclosing_record_as_parent() {
        let nested = |outer: &str, field: &str| {
            let fields = r#"<field name="parent_id" ref="q"/>"#;
            let text = format!(
                r#"<odoo><record {outer}><field name="{field}">
                <record id="c" model="ir.actions.server">{fields}</record>
            </field></record></odoo>"#
            );
            analyze(&text).servers.remove(0).parent
        };
        let server = r#"id="p" model="ir.actions.server""#;
        assert_eq!(literal_of(&nested(server, "child_ids")).value, "p");
        assert_eq!(literal_of(&nested(server, "other_ids")).value, "q");
        for outer in [r#"model="ir.actions.server""#, r#"id="" model="ir.actions.server""#] {
            assert!(matches!(nested(outer, "child_ids"), ActionValue::Opaque), "{outer}");
        }
        for outer in [r#"id="p" model="ir.cron""#, r#"id="p" model="base.automation""#] {
            assert!(matches!(nested(outer, "child_ids"), ActionValue::Opaque), "{outer}");
        }
    }

    fn report_facts(fields: &str) -> ReportFact {
        let facts = analyze(&format!(
            "<odoo>\n<record id=\"r\" model=\"ir.actions.report\">\n{fields}</record>\n</odoo>"
        ));
        facts.reports.into_iter().next().unwrap()
    }

    fn report_tag(attrs: &str) -> ReportFact {
        let facts = analyze(&format!("<odoo>\n<report id=\"r\" {attrs}/>\n</odoo>"));
        facts.reports.into_iter().next().unwrap()
    }

    #[test]
    fn reads_a_report_record_at_its_text() {
        let fact = report_facts(
            r#"<field name="report_name"> a.b </field><field name="report_type">qweb-text</field>
<field name="print_report_name">x = 1</field>"#,
        );
        assert!(!fact.tag && fact.writes_file_name);
        assert_eq!(fact.id.as_deref(), Some("r"));
        assert_eq!(at(literal_of(&fact.template)), ("a.b", 3, 28));
        assert_eq!(fact.renders_qweb(), Some(true));
        assert_eq!(fact.refused.unwrap().pos.line, 4);
    }

    #[test]
    fn a_report_keeps_the_last_field_of_a_name() {
        let fact = report_facts(
            r#"<field name="report_name">a.b</field><field name="report_name">c.d</field>
<field name="report_type">qweb-pdf</field><field name="report_type">controller</field>
<field name="print_report_name">(</field><field name="print_report_name">a</field>"#,
        );
        assert_eq!(literal_of(&fact.template).value, "c.d");
        assert_eq!(fact.renders_qweb(), Some(false));
        assert!(fact.refused.is_none());
    }

    #[test]
    fn a_report_name_keeps_its_place_under_cdata() {
        let name = report_facts("<field name=\"report_name\"><![CDATA[\n  a.b\n]]></field>\n");
        assert_eq!(at(literal_of(&name.template)), ("a.b", 4, 3));
    }

    #[test]
    fn a_report_name_a_scan_cannot_look_up_holds_no_literal() {
        for field in [
            r#"<field name="report_name"/>"#,
            r#"<field name="report_name">  </field>"#,
            r#"<field name="report_name">42</field>"#,
            r#"<field name="report_name">a/b.xml</field>"#,
            r#"<field name="report_name">{{ a }}</field>"#,
            r#"<field name="report_name" eval="'a.b'">c.d</field>"#,
            r#"<field name="report_name" ref="a.b">c.d</field>"#,
            r#"<field name="report_name" search="[]">c.d</field>"#,
            r#"<field name="report_name" file="a.xml">c.d</field>"#,
            r#"<field name="report_name" type="char">c.d</field>"#,
            r#"<field name="report_name"><!-- a -->c.d</field>"#,
        ] {
            assert!(matches!(report_facts(field).template, ActionValue::Opaque), "{field}");
        }
    }

    #[test]
    fn tells_a_report_type_that_renders_qweb() {
        let qweb = |fields: &str| report_facts(fields).renders_qweb();
        assert_eq!(qweb(r#"<field name="name">a</field>"#), None);
        for value in ["qweb-pdf", "qweb-html", "qweb-text"] {
            assert_eq!(
                qweb(&format!(r#"<field name="report_type">{value}</field>"#)),
                Some(true)
            );
        }
        for field in [
            r#"<field name="report_type">controller</field>"#,
            r#"<field name="report_type"> qweb-pdf </field>"#,
            r#"<field name="report_type"/>"#,
            r#"<field name="report_type" eval="'qweb-pdf'"/>"#,
            r#"<field name="report_type" eval="'py3o'">qweb-pdf</field>"#,
            r#"<field name="report_type" type="char">qweb-pdf</field>"#,
        ] {
            assert_eq!(qweb(field), Some(false), "{field}");
        }
    }

    #[test]
    fn a_file_name_refused_sits_past_cdata_and_entities() {
        let refused = |text: &str| {
            let fact = report_facts(&format!(r#"<field name="print_report_name">{text}</field>"#));
            let refused = fact.refused.unwrap();
            (refused.pos.line, refused.pos.col)
        };
        assert_eq!(refused("x = 1"), (3, 35));
        assert_eq!(refused("\n\n   x = 1\n"), (5, 6));
        assert_eq!(refused("<![CDATA[x = 1]]>"), (3, 44));
        assert_eq!(refused("<![CDATA[\n  x = 1\n]]>"), (4, 5));
        assert_eq!(refused("a &lt;\nb"), (3, 39));
    }

    #[test]
    fn a_blank_file_name_is_refused_and_an_empty_one_unset() {
        let refused = |field: &str| report_facts(field).refused.is_some();
        assert!(refused(r#"<field name="print_report_name">   </field>"#));
        assert!(refused("<field name=\"print_report_name\">\n</field>"));
        for field in [
            r#"<field name="print_report_name"/>"#,
            r#"<field name="print_report_name"></field>"#,
            r#"<field name="print_report_name"><![CDATA[]]></field>"#,
        ] {
            assert!(!refused(field), "{field}");
            assert!(report_facts(field).writes_file_name, "{field}");
        }
    }

    #[test]
    fn a_file_name_from_elsewhere_than_the_text_counts_as_a_write_only() {
        for field in [
            r#"<field name="print_report_name" eval="'a'">(</field>"#,
            r#"<field name="print_report_name" ref="a">(</field>"#,
            r#"<field name="print_report_name" search="[]">(</field>"#,
            r#"<field name="print_report_name" file="a.txt">(</field>"#,
            r#"<field name="print_report_name" type="char">(</field>"#,
            r#"<field name="print_report_name"><!-- a -->(</field>"#,
        ] {
            let fact = report_facts(field);
            assert!(fact.refused.is_none() && fact.writes_file_name, "{field}");
        }
        assert!(
            report_facts(r#"<field name="print_report_name" eval="">(</field>"#)
                .refused
                .is_some()
        );
    }

    #[test]
    fn reads_a_report_tag_at_its_attributes() {
        let fact = report_tag(r#"string="A" model="m" name="a.b" report_type="qweb-html" print_report_name="x = 1""#);
        assert!(fact.tag && fact.writes_file_name);
        assert_eq!(at(literal_of(&fact.template)), ("a.b", 2, 43));
        assert_eq!(fact.renders_qweb(), Some(true));
        assert_eq!(fact.refused.unwrap().pos.col, 93);
    }

    /// The line and column of the refused file name of a `<report>` tag, whose value opens at 2:35.
    fn refused_tag(value: &str) -> (u32, u32) {
        let doc = format!(
            "<!DOCTYPE odoo [<!ENTITY e \"a\">]><odoo>\n<report id=\"r\" print_report_name=\"{value}\"/></odoo>"
        );
        let pos = analyze(&doc).reports.remove(0).refused.unwrap().pos;
        (pos.line, pos.col)
    }

    #[test]
    fn a_refused_file_name_of_a_report_tag_sits_past_entities() {
        assert_eq!(refused_tag("a b"), (2, 37));
        assert_eq!(refused_tag("a &lt; b c"), (2, 44));
        assert_eq!(refused_tag("'&#xE9;' b"), (2, 44));
        assert_eq!(refused_tag("'\u{e9}' b"), (2, 39));
        assert_eq!(refused_tag("(a,&#10;b) c"), (2, 46));
    }

    #[test]
    fn a_refused_file_name_of_a_report_tag_sits_on_its_line() {
        assert_eq!(refused_tag("a\n  b"), (3, 3));
        assert_eq!(refused_tag("a\r\n  b"), (3, 3));
        assert_eq!(refused_tag("a\n\tb"), (3, 2));
        assert_eq!(refused_tag(" \n "), (3, 2));
    }

    #[test]
    fn a_doctype_entity_ends_the_count_in_a_report_tag() {
        assert_eq!(refused_tag("x + &e; b"), (2, 39));
        assert_eq!(refused_tag("&e; b"), (2, 35));
    }

    #[test]
    fn an_empty_name_of_a_report_tag_gives_no_target() {
        assert!(matches!(report_tag(r#"name="""#).template, ActionValue::Unset));
    }

    #[test]
    fn an_empty_optional_attribute_of_a_report_tag_writes_nothing() {
        let fact = report_tag(r#"report_type="" print_report_name="""#);
        assert_eq!(fact.renders_qweb(), None);
        assert!(!fact.writes_file_name);
        assert!(report_tag(r#"print_report_name="  ""#).refused.is_some());
        assert!(matches!(report_tag(r#"name="a/b.xml""#).template, ActionValue::Opaque));
        assert_eq!(report_tag(r#"report_type="controller""#).renders_qweb(), Some(false));
        assert_eq!(literal_of(&report_tag(r#"name=" a.b ""#).template).value, "a.b");
    }

    #[test]
    fn tells_a_view_kind_from_type_then_root() {
        let kind = |fields: &str| {
            let facts = analyze(&format!(
                r#"<odoo><record id="x" model="ir.ui.view">{fields}</record></odoo>"#
            ));
            facts.views[0].kind.clone()
        };
        let arch = |root: &str| format!(r#"<field name="arch" type="xml"><{root}/></field>"#);
        assert_eq!(kind(&arch("form")).as_deref(), Some("form"));
        assert_eq!(kind(&arch("t")), None);
        assert_eq!(kind(&arch("data")), None);
        assert_eq!(kind(&arch("xpath")), None);
        let typed = format!(r#"{}<field name="type">qweb</field>"#, arch("div"));
        assert_eq!(kind(&typed).as_deref(), Some(QWEB));
    }

    #[test]
    fn keeps_the_written_type_apart_from_the_root() {
        let written =
            |fields: &str| view(&format!(r#"<record id="x" model="ir.ui.view">{fields}</record>"#)).written_type;
        let arch = r#"<field name="arch" type="xml"><form/></field>"#;
        let typed = r#"<field name="type"> gantt </field>"#;
        assert_eq!(written(&format!("{typed}{arch}")).as_deref(), Some("gantt"));
        assert_eq!(written(&format!("{arch}{typed}")).as_deref(), Some("gantt"));
        assert_eq!(written(arch), None);
        assert_eq!(written(&format!(r#"{arch}<field name="type"></field>"#)), None);
        // Odoo stores what `eval` gives over the text, and only a run tells a computed one.
        assert_eq!(
            written(r#"<field name="type" eval="'map'">gantt</field>"#).as_deref(),
            Some("map")
        );
        for field in [r#"eval="kind""#, r#"ref="a.b""#, r#"search="[]""#] {
            assert_eq!(
                written(&format!(r#"<field name="type" {field}>gantt</field>"#)),
                None,
                "{field}"
            );
        }
        assert_eq!(
            view(r#"<template id="t"><div/></template>"#).written_type.as_deref(),
            Some(QWEB)
        );
    }

    #[test]
    fn tells_a_primary_record_from_an_extension() {
        let primary = |fields: &str| view(&format!(r#"<record id="x" model="ir.ui.view">{fields}</record>"#)).primary;
        let parent = r#"<field name="inherit_id" ref="y"/>"#;
        let opaque = r#"<field name="inherit_id" eval="x"/>"#;
        let search = r#"<field name="inherit_id" search="[('name', '=', 'y')]"/>"#;
        let mode = r#"<field name="mode">primary</field>"#;
        for fields in [
            String::new(),
            r#"<field name="inherit_id" eval="False"/>"#.to_owned(),
            r#"<field name="inherit_id" ref=""/>"#.to_owned(),
            r#"<field name="inherit_id"/>"#.to_owned(),
            format!("{parent}{mode}"),
            format!("{mode}{parent}"),
            format!(r#"{parent}<field name="mode" eval="'primary'"/>"#),
            format!(r#"{parent}<field name="mode">extension</field>{mode}"#),
            format!(r#"{parent}<field name="inherit_id" eval="False"/>"#),
            format!("{search}{mode}"),
        ] {
            assert_eq!(primary(&fields), Some(true), "{fields}");
        }
        for fields in [
            parent,
            r#"<field name="inherit_id" eval="ref('y')"/>"#,
            r#"<field name="mode">extension</field>"#,
            r#"<field name="mode" eval="'extension'"/>"#,
        ] {
            assert_eq!(primary(fields), Some(false), "{fields}");
        }
        for fields in [
            search.to_owned(),
            opaque.to_owned(),
            r#"<field name="inherit_id" model="ir.model" search="[('model', '=', 'y')]"/>"#.to_owned(),
            r#"<field name="mode" eval="x"/>"#.to_owned(),
            format!(r#"{parent}<field name="mode" eval="x"/>"#),
            r#"<field name="inherit_id" eval="[(0, 0, {'name': 'refx'})]"/>"#.to_owned(),
            r#"<field name="inherit_id" eval="[(4, ref('y'))]"/>"#.to_owned(),
            r#"<field name="inherit_id" eval="[ref('y'), ref('z')]"/>"#.to_owned(),
        ] {
            assert_eq!(primary(&fields), None, "{fields}");
        }
        let writes = |fields: &str| {
            let v = view(&format!(r#"<record id="x" model="ir.ui.view">{fields}</record>"#));
            (v.writes_mode, v.writes_parent)
        };
        assert_eq!(writes(mode), (true, false));
        assert_eq!(writes(r#"<field name="mode" eval="'extension'"/>"#), (true, false));
        assert_eq!(
            writes(&format!(r#"{parent}<field name="mode" eval="x"/>"#)),
            (true, true)
        );
        for fields in [
            parent,
            r#"<field name="inherit_id" eval="False"/>"#,
            r#"<field name="inherit_id" ref=""/>"#,
            r#"<field name="inherit_id"/>"#,
        ] {
            assert_eq!(writes(fields), (false, true), "{fields}");
        }
        assert_eq!(writes(""), (false, false));
        assert_eq!(writes(r#"<field name="active" eval="False"/>"#), (false, false));
    }

    #[test]
    fn tells_a_parent_the_view_does_not_read() {
        let unread =
            |parent: &str| view(&format!(r#"<record id="x" model="ir.ui.view">{parent}</record>"#)).unread_parent;
        assert!(!unread(""));
        assert!(!unread(r#"<field name="inherit_id" ref="y"/>"#));
        assert!(!unread(r#"<field name="inherit_id" eval="False"/>"#));
        assert!(!unread(
            r#"<field name="inherit_id" eval="ref('y')"/><field name="inherit_id" ref="y"/>"#
        ));
        assert!(!unread(r#"<field name="inherit_id" eval="ref('y')"/>"#));
        assert!(unread(r#"<field name="inherit_id" eval="ref('y') or False"/>"#));
        assert!(unread(r#"<field name="inherit_id" search="[('name', '=', 'y')]"/>"#));
        assert!(unread(r#"<field name="inherit_id" ref="" eval="x"/>"#));
        assert!(unread(
            r#"<field name="inherit_id" search="[('name', '=', 'y')]" ref="y"/>"#
        ));
        let parent = |field: &str| view(&format!(r#"<record id="x" model="ir.ui.view">{field}</record>"#)).inherit;
        assert_eq!(
            parent(r#"<field name="inherit_id" eval="ref('m.y')"/>"#).as_deref(),
            Some("m.y")
        );
        assert_eq!(parent(r#"<field name="inherit_id" eval="ref('')"/>"#), None);
    }

    #[test]
    fn a_view_model_reads_a_string_eval_and_leaves_other_forms_unread() {
        let model = |fields: &str| {
            let v = view(&format!(r#"<record id="x" model="ir.ui.view">{fields}</record>"#));
            (v.model.map(|m| m.value), v.model_unread)
        };
        let read = |name: &str| (Some(name.to_owned()), false);
        let unread = (None, true);
        for fields in [
            r#"<field name="model"> res.partner </field>"#,
            r#"<field name="model" eval="'res.partner'"/>"#,
            r#"<field name="model" type="char">res.partner</field>"#,
        ] {
            assert_eq!(model(fields), read("res.partner"), "{fields}");
        }
        assert_eq!(model(r#"<field name="model"/>"#), (None, false));
        for fields in [
            r#"<field name="model" eval="'res.' + 'partner'"/>"#,
            r#"<field name="model" ref="model_res_partner"/>"#,
            r#"<field name="model" search="[('model', '=', 'res.partner')]"/>"#,
            r#"<field name="model" file="data/model.txt"/>"#,
            r#"<field name="model" type="xml">res.partner</field>"#,
        ] {
            assert_eq!(model(fields), unread, "{fields}");
        }
        // Each `model` field replaces the one before.
        let literal = r#"<field name="model">res.partner</field>"#;
        let computed = r#"<field name="model" eval="'res.' + 'partner'"/>"#;
        assert_eq!(model(&format!("{literal}{computed}")), unread);
        assert_eq!(model(&format!("{computed}{literal}")), read("res.partner"));
    }

    #[test]
    fn an_arch_not_given_as_elements_is_unread() {
        let arch = |field: &str| {
            let v = view(&format!(r#"<record id="x" model="ir.ui.view">{field}</record>"#));
            (v.has_arch, v.arch_unread, v.kind)
        };
        for field in [
            r#"<field name="arch"><![CDATA[<form/>]]></field>"#,
            r#"<field name="arch">&lt;form/&gt;</field>"#,
            r#"<field name="arch" eval="'&lt;form/&gt;'"><form/></field>"#,
            r#"<field name="arch" file="x/views/arch.xml"/>"#,
            r#"<field name="arch" ref="y"/>"#,
            r#"<field name="arch" search="[('id', '=', 1)]"/>"#,
            r#"<field name="arch_db"><![CDATA[<form/>]]></field>"#,
        ] {
            assert_eq!(arch(field), (false, true, None), "{field}");
        }
        let form = (true, false, Some("form".to_owned()));
        for field in [
            r#"<field name="arch" type="xml"><form/></field>"#,
            r#"<field name="arch" type="html"><form/></field>"#,
            r#"<field name="arch" type="xml" eval=""><form/></field>"#,
            r#"<field name="arch" type="xml"><![CDATA[<tree/>]]><form/></field>"#,
            "<field name=\"arch\">\n  <form/></field>",
        ] {
            assert_eq!(arch(field), form, "{field}");
        }
    }

    #[test]
    fn tells_a_primary_template_from_an_extension() {
        let primary = |attrs: &str| view(&format!(r#"<template id="x" {attrs}/>"#)).primary;
        assert_eq!(primary(""), Some(true));
        assert_eq!(primary(r#"inherit_id="""#), Some(true));
        assert_eq!(primary(r#"inherit_id="y" primary="True""#), Some(true));
        assert_eq!(primary(r#"inherit_id="y""#), Some(false));
        assert_eq!(primary(r#"inherit_id="y" primary="true""#), Some(false));
        let writes = |attrs: &str| {
            let v = view(&format!(r#"<template id="x" {attrs}/>"#));
            (v.writes_mode, v.writes_parent)
        };
        assert_eq!(writes(""), (false, false));
        assert_eq!(writes(r#"inherit_id="""#), (false, true));
        assert_eq!(writes(r#"inherit_id="y""#), (false, true));
        assert_eq!(writes(r#"primary="True""#), (true, false));
        assert_eq!(writes(r#"inherit_id="y" primary="True""#), (true, true));
        assert_eq!(writes(r#"inherit_id="y" primary="true""#), (false, true));
    }

    #[test]
    fn collects_the_key_of_views_and_pages() {
        let record = |model: &str| {
            let text =
                format!(r#"<odoo><record id="x" model="{model}"><field name="key">a.page</field></record></odoo>"#);
            analyze(&text).view_keys
        };
        assert_eq!(record("website.page"), ["a.page"]);
        assert_eq!(record("ir.ui.view"), ["a.page"]);
        assert_eq!(record("theme.ir.ui.view"), ["a.page"]);
        assert_eq!(record("website.controller.page"), ["a.page"]);
        assert!(record("res.partner").is_empty());
        let keyed = analyze(r#"<odoo><template id="x" key="a.b"/></odoo>"#);
        assert_eq!(keyed.view_keys, ["a.b"]);
    }

    #[test]
    fn names_a_template_by_its_id_else_its_t_name() {
        let names = |element: &str| {
            let facts = analyze(&format!("<odoo>{element}</odoo>"));
            assert!(facts.view_keys.is_empty());
            let defs: Vec<String> = facts.defs.into_iter().map(|d| d.id).collect();
            let views: Vec<Option<String>> = facts.views.into_iter().map(|v| v.id).collect();
            (defs, views)
        };
        let named = |id: &str| (vec![id.to_owned()], vec![Some(id.to_owned())]);
        assert_eq!(names(r#"<template t-name="a"/>"#), named("a"));
        assert_eq!(names(r#"<template id="a" t-name="b"/>"#), named("a"));
        assert_eq!(names(r#"<template id="" t-name="b"/>"#), named(""));
        assert_eq!(names("<template/>"), (vec![], vec![None]));
    }

    #[test]
    fn t_name_names_only_a_template() {
        let defs = |element: &str| analyze(&format!("<odoo>{element}</odoo>")).defs;
        assert!(defs(r#"<menuitem t-name="a"/>"#).is_empty());
        assert!(defs(r#"<record t-name="a" model="ir.ui.view"/>"#).is_empty());
    }

    #[test]
    fn only_a_record_and_a_template_read_forcecreate() {
        let no_create = |tag: &str| {
            let text = format!(r#"<odoo><{tag} id="a" model="m" forcecreate="False"/></odoo>"#);
            analyze(&text).defs[0].no_create
        };
        for tag in ["record", "template"] {
            assert!(no_create(tag), "{tag}");
        }
        for tag in ["menuitem", "act_window", "report", "asset"] {
            assert!(!no_create(tag), "{tag}");
        }
    }

    /// The view of a record with `fields` before the arch and `arch` in it.
    fn marked(fields: &str, arch: &str) -> ViewFact {
        view(&format!(
            r#"<record id="v" model="ir.ui.view">{fields}<field name="arch" type="xml">{arch}</field></record>"#
        ))
    }

    /// The view tag around each chatter `div` of `arch`, in a record that inherits a view.
    fn chatters(arch: &str) -> Vec<Option<String>> {
        let view = marked(PARENT, arch);
        view.chatters.into_iter().map(|c| c.drawn_in).collect()
    }

    /// Where the `arch` of a record that inherits a view puts each `kanban-box`, and what it says
    /// of `card`.
    fn boxes(arch: &str) -> (Vec<BoxPlace>, Option<bool>) {
        let view = marked(PARENT, arch);
        (view.boxes.into_iter().map(|b| b.place).collect(), view.card)
    }

    const PARENT: &str = r#"<field name="inherit_id" ref="p"/>"#;

    #[test]
    fn records_a_chatter_div_by_its_class_tokens() {
        for class in ["oe_chatter", "o_x\toe_chatter "] {
            let view = marked("", &format!("<form><div class=\"{class}\"/></form>"));
            assert_eq!(view.chatters.len(), 1, "{class}");
        }
        for markup in [
            r#"<div class="oe_chatter_box"/>"#,
            r#"<div class="o_oe_chatter"/>"#,
            r#"<span class="oe_chatter"/>"#,
            "<chatter/>",
        ] {
            let view = marked("", &format!("<form>{markup}</form>"));
            assert!(view.chatters.is_empty(), "{markup}");
        }
    }

    #[test]
    fn a_chatter_div_knows_the_view_tag_around_it() {
        let chatter = r#"<div class="oe_chatter"/>"#;
        let spec = |expr: &str| format!(r#"<xpath expr="{expr}" position="inside">{chatter}</xpath>"#);
        assert_eq!(chatters(&spec("//sheet")), [None]);
        let kanban = Some("kanban".to_owned());
        let located = chatters(&spec("//field[@name='line_ids']/kanban//div"));
        assert_eq!(located, std::slice::from_ref(&kanban));
        let deeper = chatters(&spec("//field[@name='a_ids']/form//field[@name='b_ids']/kanban//div"));
        assert_eq!(deeper, located);
        let opened =
            format!(r#"<field name="line_ids" position="inside"><kanban>{chatter}</kanban></field><p>{chatter}</p>"#);
        assert_eq!(chatters(&format!("<data>{opened}</data>")), [kanban.clone(), None]);
        let nested = format!(r#"<form><field name="line_ids"><kanban>{chatter}</kanban></field>{chatter}</form>"#);
        let subviews: Vec<_> = marked("", &nested).chatters.into_iter().map(|c| c.drawn_in).collect();
        assert_eq!(subviews, [kanban.clone(), Some("form".to_owned())]);
        let beside = format!(
            r#"<kanban position="attributes"><attribute name="class">a</attribute></kanban>
            <kanban position="after">{chatter}</kanban><sheet position="after">{chatter}</sheet>"#
        );
        assert_eq!(chatters(&beside), [None, None]);
        // A spec with no `position` puts its content inside, and a `<form>` in a card is HTML.
        let inside = format!("<kanban><t><form>{chatter}</form></t></kanban>");
        assert_eq!(chatters(&inside), [kanban]);
        let card = format!(r#"<t t-name="card" position="inside"><form>{chatter}</form></t>"#);
        assert_eq!(chatters(&card), [None]);
        // An update may leave out its `inherit_id`: the `position` of its roots still tells.
        for (position, drawn_in) in [("inside", Some("form".to_owned())), ("after", None)] {
            let update = format!(r#"<data><form position="{position}">{chatter}</form></data>"#);
            let found: Vec<_> = marked("", &update).chatters.into_iter().map(|c| c.drawn_in).collect();
            assert_eq!(found, [drawn_in], "{update}");
        }
    }

    #[test]
    fn records_a_kanban_box_template_without_a_card() {
        let kanban = |names: &str| {
            let templates: String = names
                .split(' ')
                .map(|n| format!(r#"<t t-name="{n}"><div/></t>"#))
                .collect();
            format!("<kanban><templates>{templates}</templates></kanban>")
        };
        let own = vec![BoxPlace::Own];
        let rooted = |arch: &str| {
            let view = marked("", arch);
            (view.boxes.into_iter().map(|b| b.place).collect(), view.card)
        };
        assert_eq!(rooted(&kanban("kanban-box")), (own.clone(), None));
        assert_eq!(rooted(&kanban("card")), (vec![], Some(true)));
        assert_eq!(rooted(&kanban("kanban-box card")), (vec![], Some(true)));
        let form = format!(
            r#"<form>{}<field name="line_ids">{}</field></form>"#,
            kanban("card"),
            kanban("kanban-box")
        );
        assert_eq!(rooted(&form), (own.clone(), Some(true)));
        // A `<kanban>` with a `position` is a spec, also in an update that names no parent.
        let spec = r#"<kanban position="inside"><t t-name="kanban-box"/></kanban>"#;
        assert_eq!(boxes(spec).0, [BoxPlace::Joins]);
        assert_eq!(rooted(spec).0, [BoxPlace::Joins]);
        let located = r#"<kanban><t t-name="kanban-box"/></kanban>"#;
        assert_eq!(boxes(located).0, [BoxPlace::Joins]);
    }

    #[test]
    fn tells_what_an_arch_does_to_the_card_of_its_parent() {
        let template = r#"<t t-name="kanban-box"/>"#;
        let xpath = |expr: &str, rest: &str, content: &str| {
            format!(r#"<xpath expr="{expr}" position="replace"{rest}>{content}</xpath>"#)
        };
        let for_card = (vec![BoxPlace::ForCard], Some(false));
        for expr in [
            "//t[@t-name='card']",
            "//kanban/templates/*[@t-name='card']",
            "//templates",
            "//templates[1]",
            "/kanban",
            "//t[@t-name='card'][1]",
            "//t[ @t-name = 'card' ]",
        ] {
            assert_eq!(boxes(&xpath(expr, "", template)), for_card, "{expr}");
        }
        for tag in ["t t-name=\"card\"", "templates", "kanban"] {
            let name = tag.split(' ').next().unwrap();
            let spec = format!(r#"<{tag} position="replace">{template}</{name}>"#);
            assert_eq!(boxes(&spec), for_card, "{spec}");
        }
        let joins = (vec![BoxPlace::Joins], None);
        for expr in [
            "//t[@t-name='kanban-box']",
            "//t[@t-name='card']/div",
            "//t[@t-name='card-header']",
            "//templates/t",
            "//div | //templates",
            "//*[hasclass('templates')]",
        ] {
            assert_eq!(boxes(&xpath(expr, "", template)), joins, "{expr}");
        }
        let card = "//t[@t-name='card']";
        assert_eq!(boxes(&xpath(card, r#" mode="inner""#, template)), joins);
        let kept = format!("{template}<div>$0</div>");
        assert_eq!(boxes(&xpath(card, "", &kept)), joins);
        let after = format!(r#"<t t-name="card" position="after">{template}</t>"#);
        assert_eq!(boxes(&after), joins);
        // An inner replace empties what holds the card.
        for spec in [
            xpath("//templates", r#" mode="inner""#, template),
            format!(r#"<templates position="replace" mode="inner">{template}</templates>"#),
        ] {
            assert_eq!(boxes(&spec), for_card, "{spec}");
        }
        let inner = format!(r#"<t t-name="card" position="replace" mode="inner">{template}</t>"#);
        assert_eq!(boxes(&inner), joins);
        // The kanban of a field is not the view's own, but its box still takes the card's place.
        let subview = xpath("//field[@name='line_ids']/kanban/templates", "", template);
        assert_eq!(boxes(&subview), (vec![BoxPlace::ForCard], None));

        // An update of an extension may leave out its `inherit_id`.
        let update = |arch: &str| {
            let view = marked("", arch);
            (view.boxes.into_iter().map(|b| b.place).collect(), view.card)
        };
        assert_eq!(update(&xpath(card, "", template)), for_card);
        let replace = format!(r#"<t t-name="card" position="replace">{template}</t>"#);
        assert_eq!(update(&replace), for_card);
        assert_eq!(update(&after), joins);
        assert_eq!(
            update(r#"<t t-name="kanban-box" position="inside"><p/></t>"#),
            (vec![], None)
        );
        let specs = format!(r#"<data><t t-name="kanban-box" position="inside"/>{after}</data>"#);
        assert_eq!(update(&specs), joins);
        // Below the root, a `position` is no spec.
        let stray = r#"<kanban><templates><t t-name="card" position="inside"/></templates></kanban>"#;
        assert_eq!(update(stray), (vec![], Some(true)));

        // A `card` the arch gives counts, wherever it stands.
        let given = |added: &str| boxes(&format!("<data>{}{added}</data>", xpath(card, "", template)));
        let added = r#"<xpath expr="//templates" position="inside"><t t-name="card"/></xpath>"#;
        assert_eq!(given(added), (vec![BoxPlace::ForCard], Some(true)));
        let moved = r#"<xpath expr="//templates" position="inside"><t t-name="card" position="move"/></xpath>"#;
        assert_eq!(given(moved), (vec![BoxPlace::ForCard], Some(true)));
        let moved = r#"<kanban position="inside"><xpath expr="//t[@t-name='card']" position="move"/></kanban>"#;
        assert_eq!(given(moved), (vec![BoxPlace::ForCard], Some(true)));
        let named = r#"<t t-name="tile" position="attributes"><attribute name="t-name">card</attribute></t>"#;
        assert_eq!(given(named), (vec![BoxPlace::ForCard], Some(true)));
        let before = format!("<data>{added}{}</data>", xpath(card, "", template));
        assert_eq!(boxes(&before), (vec![BoxPlace::ForCard], Some(true)));
    }

    #[test]
    fn a_spec_adds_no_chatter() {
        let div = r#"<div class="oe_chatter" position="replace"><chatter/></div>"#;
        assert!(chatters(div).is_empty());
        let moved = r#"<xpath expr="//sheet" position="after"><div class="oe_chatter" position="move"/></xpath>"#;
        assert!(chatters(moved).is_empty() && marked("", moved).chatters.is_empty());
        let xpath = r#"<xpath expr="//div[hasclass('oe_chatter')]" position="replace"><chatter/></xpath>"#;
        assert!(chatters(xpath).is_empty());
        assert!(
            marked("", div).chatters.is_empty(),
            "an update without its `inherit_id`"
        );
    }

    fn escape_lines(view: &ViewFact) -> Vec<u32> {
        view.escapes.iter().map(|e| e.diag.pos.line).collect()
    }

    #[test]
    fn records_the_escapes_an_arch_adds() {
        let template = view("<template id=\"t\">\n<div>\n<span t-esc=\"a\"/>\n<t t-out=\"b\"/></div></template>");
        assert_eq!(escape_lines(&template), [3]);
        let record = view(
            "<record id=\"v\" model=\"ir.ui.view\"><field name=\"arch\" type=\"xml\"><div>\n<span t-esc=\"a\"/></div></field></record>",
        );
        assert_eq!(escape_lines(&record), [2]);
    }

    #[test]
    fn a_spec_locates_an_escape_and_its_content_adds_one() {
        let spec = extension("<span t-esc=\"a\" position=\"replace\">\n<span t-esc=\"b\"/></span>");
        assert_eq!(escape_lines(&spec), [2]);
        let record = view(
            "<record id=\"v\" model=\"ir.ui.view\"><field name=\"inherit_id\" ref=\"p\"/><field name=\"arch\" type=\"xml\"><data><span t-esc=\"a\" position=\"replace\"/><xpath expr=\"//p\" position=\"after\">\n<em t-esc=\"b\"/></xpath></data></field></record>",
        );
        assert_eq!(escape_lines(&record), [2]);
    }

    /// The lines on which an extension whose one spec on a `div` holds `content` gives a `t-esc`,
    /// then a `t-raw`, then the `oe_chatter` class.
    fn given_lines(position: &str, content: &str) -> (Vec<u32>, Vec<u32>, Vec<u32>) {
        let spec = view(&format!(
            "<record id=\"v\" model=\"ir.ui.view\"><field name=\"inherit_id\" ref=\"p\"/><field name=\"arch\" \
             type=\"xml\"><xpath expr=\"//div[@id='a']\" position=\"{position}\">\n{content}</xpath></field></record>"
        ));
        let raws = spec.raws.iter().map(|p| p.line).collect();
        let chatters = spec.chatters.iter().map(|c| c.pos.line).collect();
        (escape_lines(&spec), raws, chatters)
    }

    #[test]
    fn an_attribute_spec_gives_an_output_or_the_chatter_class() {
        for spec in [
            "\">a</attribute>",
            "\" add=\"a\"/>",
            "\" add=\"a\" remove=\"b\"/>",
            "\"> </attribute>",
        ] {
            let given = |name: &str| given_lines("attributes", &format!("<attribute name=\"{name}{spec}"));
            assert_eq!(given("t-esc"), (vec![2], vec![], vec![]), "{spec}");
            assert_eq!(given("t-raw"), (vec![], vec![2], vec![]), "{spec}");
        }
        let none = (vec![], vec![], vec![]);
        for spec in [
            "\"/>",
            "\" add=\"\"/>",
            "\" remove=\"a\"/>",
            "\"><!-- c -->a</attribute>",
        ] {
            for name in ["t-esc", "t-raw"] {
                let content = format!("<attribute name=\"{name}{spec}");
                assert_eq!(given_lines("attributes", &content), none, "{content}");
            }
        }
        for blank in ["\" add=\" \"/>", "\" add=\",\"/>", "\" add=\"a\" separator=\"\"/>"] {
            let content = format!("<attribute name=\"t-raw{blank}");
            assert_eq!(given_lines("attributes", &content), none, "{content}");
        }
        // Only a spec placed at `attributes` reads them.
        assert_eq!(given_lines("inside", r#"<attribute name="t-raw">a</attribute>"#), none);

        let class = |spec: &str| given_lines("attributes", &format!(r#"<attribute name="class"{spec}"#));
        let chatter = (vec![], vec![], vec![2]);
        for spec in [
            ">oe_chatter</attribute>",
            ">o_a oe_chatter</attribute>",
            r#" add="oe_chatter" separator=" "/>"#,
            r#" add="o_a oe_chatter"/>"#,
            r#" add="o_a  oe_chatter" separator="  "/>"#,
        ] {
            assert_eq!(class(spec), chatter, "{spec}");
        }
        for spec in [
            ">oe_chatter_box</attribute>",
            // By default a comma glues it to the class the element holds.
            r#" add="oe_chatter"/>"#,
            // Odoo strips the value first, so a space does not part them.
            r#" add=" oe_chatter"/>"#,
            r#" add="o_a, oe_chatter"/>"#,
            r#" remove="oe_chatter" separator=" "/>"#,
        ] {
            assert_eq!(class(spec), none, "{spec}");
        }
        let on = |tag: &str| {
            let set = r#"<attribute name="class">oe_chatter</attribute>"#;
            chatters(&format!(r#"<{tag} name="a" position="attributes">{set}</{tag}>"#)).len()
        };
        assert_eq!((on("div"), on("span")), (1, 0));
    }

    #[test]
    fn a_spec_locates_a_t_raw_and_a_template_root_gives_both_outputs() {
        let spec = extension("<p t-raw=\"a\" position=\"replace\">\n<p t-raw=\"b\"/></p>");
        assert_eq!(spec.raws.iter().map(|p| p.line).collect::<Vec<_>>(), [2]);
        let moved = extension(r#"<p position="after"><b t-raw="a" t-esc="a" position="move"/></p>"#);
        assert!(moved.raws.is_empty() && moved.escapes.is_empty());
        let prefixed = view(r#"<template id="t"><p xmlns:x="urn:x" x:t-raw="a"/></template>"#);
        assert!(prefixed.raws.is_empty());
        let root = view(r#"<template id="t" t-esc="a" t-raw="b"/>"#);
        assert_eq!((escape_lines(&root), root.raws.len()), (vec![1], 1));
        assert!(root.escapes[0].diag.fix.is_none());
        let dropped = view(r#"<template id="t" inherit_id="u" t-esc="a" t-raw="b"/>"#);
        assert!(dropped.escapes.is_empty() && dropped.raws.is_empty());
    }

    /// The OD306 and OD325 findings of `facts`, wherever the facts hold them.
    fn renames(facts: &DataFacts) -> Vec<&RawDiag> {
        let views = facts.views.iter();
        let views = views.flat_map(|v| v.renamed.iter().chain(v.escapes.iter().map(|e| &e.diag)));
        let all = facts.diags.iter().chain(views);
        all.filter(|d| matches!(d.code, "OD306" | "OD325")).collect()
    }

    /// `text` with the fixes of its OD306 and OD325 findings applied, and how many had none.
    fn fixed(text: &str) -> (String, usize) {
        let facts = analyze(text);
        let found = renames(&facts);
        assert!(!found.is_empty(), "{text}");
        let fixes: Vec<&Fix> = found.iter().filter_map(|d| d.fix.as_ref()).collect();
        for d in found.iter().filter(|d| d.fix.is_some()) {
            assert!(
                crate::rules::rule(d.code).fixable(),
                "{} fixes but is not in FIXABLE",
                d.code
            );
        }
        let (out, outcomes) = crate::fix::apply(text.as_bytes(), &fixes);
        assert!(outcomes.iter().all(|o| *o == crate::fix::Outcome::Applied), "{text}");
        (String::from_utf8(out).unwrap(), found.len() - fixes.len())
    }

    /// Fixes every finding of `text`, then checks the result reads and reports none.
    fn rewrites(text: &str) -> String {
        let (out, left) = fixed(text);
        assert_eq!(left, 0, "{text}");
        let again = analyze(&out);
        assert!(!again.unreadable && renames(&again).is_empty(), "{out}");
        out
    }

    fn unfixed(text: &str) {
        assert_eq!(fixed(text), (text.to_owned(), 1), "{text}");
    }

    fn arch_record(arch: &str) -> String {
        format!(
            r#"<odoo><record id="v" model="ir.ui.view"><field name="arch" type="xml">{arch}</field></record></odoo>"#
        )
    }

    fn window_action(view_mode: &str) -> String {
        format!(
            r#"<odoo><record id="a" model="ir.actions.act_window"><field name="view_mode">{view_mode}</field></record></odoo>"#
        )
    }

    #[test]
    fn a_tree_becomes_a_list_in_both_its_tags() {
        let spaced = arch_record("<tree string=\"x\">\n<field name=\"a\"/></tree >");
        assert_eq!(
            rewrites(&spaced),
            arch_record("<list string=\"x\">\n<field name=\"a\"/></list >")
        );
        let empty = arch_record(r#"<form><field name="l"><tree/></field></form>"#);
        assert_eq!(rewrites(&empty), empty.replace("<tree/>", "<list/>"));
        let crlf = format!(
            "\u{feff}<?xml version=\"1.0\"?>\r\n{}\r\n",
            arch_record("<tree\r\n>\r\n</tree\r\n>")
        );
        assert_eq!(rewrites(&crlf), crlf.replace("tree", "list"));
    }

    #[test]
    fn a_name_from_an_entity_stays() {
        let entity = r#"<!DOCTYPE odoo [<!ENTITY t "<tree/>">]>"#;
        unfixed(&format!(
            "{entity}{}",
            arch_record(r#"<form><field name="l">&t;</field></form>"#)
        ));
        let entity = r#"<!DOCTYPE odoo [<!ENTITY s "<span t-esc='a'/>">]>"#;
        unfixed(&format!(
            "{entity}<odoo><template id=\"t\"><div>&s;</div></template></odoo>"
        ));
    }

    #[test]
    fn a_namespaced_tree_or_t_esc_is_not_reported() {
        for text in [
            arch_record(r#"<x:tree xmlns:x="urn:x"><field name="a"/></x:tree>"#),
            arch_record(r#"<tree xmlns="urn:x"><field name="a"/></tree>"#),
            arch_record(r#"<form><field name="l"><x:tree xmlns:x="urn:x"/></field></form>"#),
            arch_record(r#"<div><span xmlns:x="urn:x" x:t-esc="a"/></div>"#),
            r#"<odoo><template id="t"><span xmlns:x="urn:x" x:t-esc="a"/></template></odoo>"#.to_owned(),
        ] {
            assert!(renames(&analyze(&text)).is_empty(), "{text}");
        }
        // A default namespace never applies to an attribute, and a prefixed t-out is plain markup.
        for markup in [
            r#"<svg xmlns="urn:s"><text t-esc="a"/></svg>"#,
            r#"<span xmlns:x="urn:x" t-esc="a" x:t-out="b"/>"#,
        ] {
            let template = format!(r#"<odoo><template id="t">{markup}</template></odoo>"#);
            assert_eq!(rewrites(&template), template.replace(" t-esc", " t-out"), "{markup}");
        }
    }

    #[test]
    fn each_tree_of_a_view_mode_becomes_list() {
        assert_eq!(rewrites(&window_action(" tree , form")), window_action(" list , form"));
        assert_eq!(rewrites(&window_action("kanban,tree")), window_action("kanban,list"));
    }

    #[test]
    fn a_view_mode_listing_list_or_spelled_otherwise_stays() {
        for view_mode in [
            "tree,list",
            "tree, list",
            "tr&#101;e,form",
            "<![CDATA[tree,form]]>",
            "tree,form<!-- kanban -->",
            // The empty section leaves no node of its own, so only the end tag's place tells.
            "tree,form<![CDATA[]]>",
        ] {
            unfixed(&window_action(view_mode));
        }
        for indirect in [
            r#"eval="'list'""#,
            r#"ref="a""#,
            r#"search="[]""#,
            r#"file="a""#,
            r#"type="char""#,
        ] {
            let field = format!(r#"name="view_mode" {indirect}"#);
            unfixed(&window_action("tree,form").replace(r#"name="view_mode""#, &field));
        }
    }

    fn view_record(field: &str) -> String {
        format!(r#"<odoo><record id="v" model="ir.ui.view">{field}</record></odoo>"#)
    }

    #[test]
    fn a_view_type_tree_becomes_list() {
        let typed = view_record(r#"<field name="type">tree</field>"#);
        assert_eq!(rewrites(&typed), typed.replace("tree", "list"));
        // Odoo refuses ` list ` as it does ` tree `.
        unfixed(&view_record(r#"<field name="type"> tree </field>"#));
        unfixed(&view_record(r#"<field name="type" eval="'tree'"/>"#));
        unfixed(&view_record(r#"<field name="type" type="char">tree</field>"#));
        for silent in [
            r#"<field name="type">list</field>"#,
            r#"<field name="type" eval="'list'">tree</field>"#,
            r#"<field name="type" eval="kind('tree')"/>"#,
            r#"<field name="name">tree</field>"#,
            r#"<field name="type">tree</field><field name="type">list</field>"#,
            r#"<field name="type">tree</field><field name="type" eval="kind"/>"#,
        ] {
            assert!(renames(&analyze(&view_record(silent))).is_empty(), "{silent}");
        }
        let other = view_record(r#"<field name="type">tree</field>"#).replace("ir.ui.view", "x.node");
        assert!(renames(&analyze(&other)).is_empty());
    }

    #[test]
    fn a_mode_tree_becomes_list_with_its_subview() {
        let field = |mode: &str, sub: &str| {
            arch_record(&format!(
                r#"<form><field name="a" string="tree" {mode}>{sub}</field></form>"#
            ))
        };
        assert_eq!(
            rewrites(&field("mode='tree'", "<tree/>")),
            field("mode='list'", "<list/>")
        );
        assert_eq!(
            rewrites(&field(r#"mode = "tree""#, "<list/>")),
            field(r#"mode = "list""#, "<list/>")
        );
        unfixed(&field(r#"mode="tr&#101;e""#, ""));
        let entity = r#"<!DOCTYPE odoo [<!ENTITY f "<field name='a' mode='tree'/>">]>"#;
        unfixed(&format!("{entity}{}", arch_record("<form>&f;</form>")));
        for silent in [
            r#"mode="tree,kanban""#,
            r#"mode="list""#,
            r#"xmlns:x="urn:x" x:mode="tree""#,
            r#"mode="tree" invisible="1""#,
            r#"mode="tree" invisible="True""#,
            r#"mode="tree" widget="many2many_tags""#,
            r#"mode="tree" widget="badge""#,
        ] {
            assert!(renames(&analyze(&field(silent, ""))).is_empty(), "{silent}");
        }
        for read in [
            r#"invisible="0""#,
            r#"invisible="state == 'a'""#,
            r#"widget="""#,
            r#"widget="one2many""#,
            r#"widget="skills_one2many""#,
            r#"widget="many2many""#,
        ] {
            let text = field(&format!(r#"mode="tree" {read}"#), "");
            assert_eq!(renames(&analyze(&text)).len(), 1, "{read}");
        }
        let outside = r#"<odoo><record id="r" model="m"><field name="a" mode="tree">b</field></record></odoo>"#;
        assert!(renames(&analyze(outside)).is_empty());
    }

    #[test]
    fn a_field_spec_gives_no_mode() {
        let found = |arch: &str| {
            let inherit = r#"<field name="inherit_id" ref="w"/><field name="arch""#;
            let text = arch_record(arch).replace(r#"<field name="arch""#, inherit);
            renames(&analyze(&text)).len()
        };
        let spec = r#"<field name="a" mode="tree" position="after"/>"#;
        let moved = r#"<group position="inside"><field name="a" mode="tree" position="move"/></group>"#;
        let added = r#"<group position="inside"><field name="a" mode="tree"/></group>"#;
        assert_eq!((found(spec), found(moved), found(added)), (0, 0, 1));
        // Content keeps a `position`, which makes it no spec.
        assert_eq!(found(&added.replace("/>", r#" position="after"/>"#)), 1);
        // A record that updates an extension may leave out its `inherit_id`.
        assert!(renames(&analyze(&arch_record(spec))).is_empty());
    }

    #[test]
    fn an_xpath_stepping_on_a_tree_is_reported_and_stays() {
        let xpath = |expr: &str| arch_record(&format!(r#"<data><xpath expr="{expr}" position="inside"/></data>"#));
        for expr in [
            "/tree",
            "tree",
            "//tree[1]",
            "//tree [@string='a']/field",
            "//descendant::tree/field",
            "//field[@name='a']/child :: tree",
            "//field[@name='b']/ancestor::tree",
            "//tree//field[@name='a' or @name='b']",
            "//field[@name='a/b']/tree",
        ] {
            unfixed(&xpath(expr));
        }
        for expr in [
            "//list",
            "//list | //tree",
            "(//tree)[1]",
            "//*[self::tree or self::list]",
            "//field[not(tree)]",
            "//field[a/tree or a/list]",
            "//field[@name='tree']",
            "//field[@name='a/tree']",
            "//field/@tree",
            "//field/attribute::tree",
            "//tree_a",
            "//*[local-name()='tree']",
        ] {
            assert!(renames(&analyze(&xpath(expr))).is_empty(), "{expr}");
        }
    }

    #[test]
    fn t_esc_becomes_t_out() {
        let template = "<odoo><template id=\"t\"><span class=\"a\" t-esc=\"a\" t-options=\"{}\"/></template></odoo>";
        assert_eq!(rewrites(template), template.replace("t-esc", "t-out"));
    }

    #[test]
    fn t_esc_beside_another_output_stays() {
        for other in ["t-out", "t-field", "t-raw"] {
            unfixed(&format!(
                "<odoo><template id=\"t\"><span t-esc=\"a\" {other}=\"b\"/></template></odoo>"
            ));
        }
    }

    #[test]
    fn notes_the_specs_that_find_an_old_name_and_the_trees_added() {
        let noted = |arch: &str| {
            let v = extension(arch);
            (v.tree_paths, v.tree_specs, v.escape_specs, v.tree_elements)
        };
        let paths = (true, false, false, false);
        let specs = (false, true, false, false);
        let escapes = (false, false, true, false);
        let none = (false, false, false, false);
        for expr in [
            "//field[@name='a']/tree",
            "//tree[1]",
            "//*[local-name()='tree']",
            r#"//field[@name='a']/*[name() = "tree"]"#,
            "//*[contains(local-name(),'tree')]",
            "//*['tree'=name()]",
            "//*[name(.)='tree']",
            "//*[name ()='tree']",
            "//field/*[name()!='tree']",
        ] {
            let xpath = format!(r#"<xpath expr="{}" position="inside"/>"#, expr.replace('"', "&quot;"));
            assert_eq!(noted(&xpath), paths, "{expr}");
        }
        for expr in ["//field[@name='tree']", "//*[name()='field']"] {
            let xpath = format!(r#"<xpath expr="{expr}" position="inside"/>"#);
            assert_eq!(noted(&xpath), none, "{expr}");
        }
        assert_eq!(noted(r#"<tree position="attributes"/>"#), specs);
        assert_eq!(
            noted(r#"<xpath expr="//span[@t-esc='a']" position="replace"/>"#),
            escapes
        );
        assert_eq!(noted(r#"<span t-esc="a" position="replace"/>"#), escapes);
        let set = |spec: &str| format!(r#"<span position="attributes">{spec}</span>"#);
        for spec in [
            r#"<attribute name="t-esc">b</attribute>"#,
            r#"<attribute name="t-field">b</attribute>"#,
            r#"<attribute name="t-out" add="b"/>"#,
            r#"<attribute name="t-out" remove="b"/>"#,
            r#"<attribute name="t-out"/>"#,
            r#"<attribute name="t-out"><!-- c -->b</attribute>"#,
        ] {
            assert_eq!(noted(&set(spec)), escapes, "{spec}");
        }
        for spec in [
            r#"<attribute name="t-raw">b</attribute>"#,
            r#"<attribute name="t-out">b</attribute>"#,
            r#"<attribute name="t-out" add="">b</attribute>"#,
            r#"<attribute name="t-out" separator=" ">b</attribute>"#,
            r#"<attribute name="t-out"> </attribute>"#,
            r#"<attribute name="t-out"><![CDATA[b]]></attribute>"#,
        ] {
            assert_eq!(noted(&set(spec)), none, "{spec}");
        }
        assert_eq!(
            noted(r#"<xpath expr="//p" position="after"><tree/><span t-esc="a"/></xpath>"#),
            (false, false, false, true)
        );
        assert_eq!(noted(r#"<xpath expr="//p" position="after"><list/></xpath>"#), none);
        for arch in [
            r#"<x:tree xmlns:x="urn:x" position="attributes"/>"#,
            r#"<span xmlns:x="urn:x" x:t-esc="a" position="replace"/>"#,
            r#"<xpath expr="//p" position="after"><x:tree xmlns:x="urn:x"/></xpath>"#,
        ] {
            assert_eq!(noted(arch), none, "{arch}");
        }
    }

    #[test]
    fn a_column_counts_characters_and_a_fix_offset_bytes() {
        let arch = |wide: &str| arch_record(&format!("<tree string=\"{wide}\"><field name=\"a\"/></tree>"));
        for (wide, gap, line) in [("\u{e9}", "", 1), ("\u{1f600}", "", 1), ("\u{1f600}", "\r\n", 2)] {
            let text = format!("\u{feff}{gap}<!-- {wide} -->{}\r\n", arch(wide));
            let facts = analyze(&text);
            let found = renames(&facts);
            let tag = text.find("<tree").unwrap();
            let col = format!("<!-- x -->{}", arch("x")).find("<tree").unwrap() + 1;
            let pos = found[0].pos;
            assert_eq!((pos.line, pos.col as usize), (line, col), "{text}");
            let edits = &found[0].fix.as_ref().unwrap().edits;
            assert_eq!(edits[0].start, tag + 1);
            assert_eq!(rewrites(&text), text.replace("tree", "list"));
        }
    }

    #[test]
    fn a_syntax_error_counts_no_byte_order_mark() {
        for text in [
            "<odoo a='\u{e9}\u{1f600}'></data>\r\n",
            "<!-- \u{e9} --><odoo a=1/>\r\n",
        ] {
            let (plain, marked) = (analyze(text), analyze(&format!("\u{feff}{text}")));
            let (plain, marked) = (&plain.diags[0], &marked.diags[0]);
            assert_eq!(marked.pos, plain.pos, "{text}");
            assert_eq!(marked.message, plain.message, "{text}");
            let at = format!("{}:{}", marked.pos.line, marked.pos.col);
            assert!(marked.message.ends_with(&at), "{}", marked.message);
        }
    }

    #[test]
    fn a_second_byte_order_mark_is_the_syntax_error() {
        for rest in ["<odoo/>", "<odoo></data>", "\r\n<odoo></data>", "\u{feff}<odoo/>", ""] {
            let facts = analyze(&format!("\u{feff}\u{feff}{rest}"));
            let found = &facts.diags[0];
            assert_eq!((found.pos.line, found.pos.col), (1, 1), "{rest:?}");
            assert_eq!(found.message, "unknown token at 1:1", "{rest:?}");
        }
    }
}
