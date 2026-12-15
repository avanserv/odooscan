use ruff_text_size::TextSize;

use crate::domain;
use crate::facts::{
    AccessRow, ActionValue, CsvCell, DataFacts, DefaultFact, FieldWrite, Flag, Many2oneValue, NestedColumn, Perms, Pos,
    RawDiag, RecordFact, RecordWrite, RowsClear, RuleFact, RuleGroups, Spanned, ViewFact, WrittenValue, XmlDef, XmlRef,
};
use crate::grants::PUBLIC_GROUPS;
use crate::python::Locator;
use crate::record_eval;
use crate::series::Series;
use crate::xml::{PERM_FIELDS, empty_json, literal, operation_perms, rule_domain_field};

/// The first series that reads a data CSV from an `io.StringIO`, which splits lines at LF alone
/// (18.0 `odoo/tools/convert.py:683`, 20.0 `:741`). Below, from 11.0, a `codecs` reader splits them
/// as `str.splitlines` does.
const STRING_IO: Series = Series { major: 18, minor: 0 };

/// The first series whose loader skips a `name@fr` of a record or a CSV column, which the load of a
/// language's terms reads as a translation (`b7f05277026a`; 20.0 `odoo/tools/convert.py:415-416`,
/// `:748-752`). saas~18.1 sends the name on to `create`, or the import refuses it.
pub const DATA_TRANSLATIONS: Series = Series { major: 18, minor: 2 };

/// The first series whose import creates a record nested in a one2many under the XML id of its
/// `/id` cell when no record has it (`5ac04570f129`; 18.0
/// `odoo/addons/base/models/ir_fields.py:753-756`, `odoo/models.py:5096-5110`). Before, it refuses
/// the file.
const NESTED_IDS: Series = Series { major: 13, minor: 1 };

/// The subfields that name a record of a relational field rather than set one of its fields.
const REFERENCES: &[&str] = &["id", ".id"];

/// The most characters Python's `csv` reads into one cell, `csv.field_size_limit()` by default.
const FIELD_LIMIT: usize = 131_072;

/// The values of a view's `type` across series in Odoo and Enterprise. The import also takes
/// a label in any language, so a cell matching none of these says nothing a scan can trust (18.0
/// `odoo/addons/base/models/ir_fields.py:473-490`).
const VIEW_TYPES: &[&str] = &[
    "activity",
    "calendar",
    "card",
    "cohort",
    "dashboard",
    "diagram",
    "form",
    "gantt",
    "graph",
    "grid",
    "hierarchy",
    "kanban",
    "list",
    "map",
    "pivot",
    "qweb",
    "sales_team_dashboard",
    "search",
    "tree",
];

/// Whether a CSV cell names a public or portal group, as a full XML id or as one of base's own.
fn public_cell(group: &str) -> bool {
    PUBLIC_GROUPS
        .iter()
        .any(|g| *g == group || g.strip_prefix("base.") == Some(group))
}

/// How the Odoo of a series splits a data CSV it loads into lines for Python's `csv` reader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineBreaks {
    /// At any boundary `str.splitlines` knows, so a lone CR ends a row.
    Universal,
    /// At LF alone, so a CR outside quotes that does not end a line stops the reader.
    Lf,
}

impl LineBreaks {
    /// The line breaks of every series the module may target: an unknown one may load on either
    /// reader, the newest first.
    pub fn of(series: Option<Series>) -> &'static [LineBreaks] {
        match series {
            None => &[LineBreaks::Lf, LineBreaks::Universal],
            Some(s) if s >= STRING_IO => &[LineBreaks::Lf],
            Some(_) => &[LineBreaks::Universal],
        }
    }
}

/// The facts of a data CSV the Odoo of a series fails to read as a strict UTF-8 file, with the
/// place it stops at.
pub fn undecoded(pos: Pos) -> DataFacts {
    DataFacts {
        diags: vec![RawDiag::new("OD000", pos, "the file is not UTF-8")],
        unreadable: true,
        ..DataFacts::default()
    }
}

/// The facts of a data CSV an Odoo of an unknown series loads.
#[cfg(test)]
pub fn analyze(text: &str, model: &str, strict: &[LineBreaks]) -> DataFacts {
    analyze_on(text, model, strict, None)
}

/// A data CSV is named after its model; its header names fields, with `:id` or `/id` for
/// references. `strict` gives the line breaks of each series a file Odoo loads may target, none for
/// a file it does not load. The import fails only when every one refuses, so a module that may
/// target a series that loads the file is not told it fails; the first gives the place and the
/// reason. A refused file is `unreadable` and holds no other fact: Odoo stops the install on it and
/// keeps no row. One it loads may still lose data, as the newest series' reader reads it.
/// `database` is the series of the Odoo that loads the file.
pub fn analyze_on(text: &str, model: &str, strict: &[LineBreaks], database: Option<Series>) -> DataFacts {
    let mut facts = DataFacts {
        is_data: true,
        ..DataFacts::default()
    };
    let refusals: Option<Vec<_>> = strict.iter().map(|&breaks| refused(text, breaks)).collect();
    if let Some((pos, message)) = refusals.and_then(|r| r.into_iter().next()) {
        facts.diags.push(RawDiag::new("OD000", pos, message));
        facts.unreadable = true;
        return facts;
    }
    let lost = strict.first().and_then(|&breaks| dropped(text, breaks));
    facts
        .diags
        .extend(lost.map(|(pos, message)| RawDiag::new("OD333", pos, message)));
    let mut reader = csv::ReaderBuilder::new().flexible(true).from_reader(text.as_bytes());
    let header = match reader.headers() {
        Ok(h) => h.clone(),
        Err(e) => {
            facts
                .diags
                .push(RawDiag::new("OD000", Pos { line: 1, col: 1 }, e.to_string()));
            facts.unreadable = true;
            return facts;
        }
    };
    let columns: Vec<(&str, bool)> = header
        .iter()
        .map(|c| match c.strip_suffix(":id").or_else(|| c.strip_suffix("/id")) {
            Some(field) => (field, true),
            None => (c, false),
        })
        .collect();
    let at = |line: u64| Pos {
        line: line as u32,
        col: 1,
    };
    let mut filled = vec![false; header.len()];
    let mut opened = None;
    for row in reader.records() {
        let Ok(row) = row else { continue };
        let pos = at(row.position().map_or(1, |p| p.line()));
        for (filled, cell) in filled.iter_mut().zip(row.iter()) {
            *filled |= !cell.is_empty();
        }
        row_ids(&mut facts, &row, &columns, model, pos, database);
        row_write(&mut facts, &row, &columns, model, pos, &mut opened);
        access_row(&mut facts, &row, &columns, model, pos);
        rule_row(&mut facts, &row, &columns, model, pos);
        if model == "ir.ui.view" {
            view_row(&mut facts, &row, &columns, pos);
        }
        if model == "ir.default" {
            default_row(&mut facts, &row, &columns, pos);
        }
    }
    facts
        .records
        .push(record_fact(&header, &filled, model, at(1), database));
    facts
}

/// What the columns name, each field of `model` once. `filled` says which columns hold a value.
fn record_fact(
    header: &csv::StringRecord,
    filled: &[bool],
    model: &str,
    pos: Pos,
    database: Option<Series>,
) -> RecordFact {
    let spanned = |value: &str| Spanned {
        value: value.to_owned(),
        pos,
    };
    let imported = |column: &str| !column.contains('@') || database.is_some_and(|s| s < DATA_TRANSLATIONS);
    let values = header.iter().zip(filled).filter(|&(c, filled)| *filled && imported(c));
    let values: Vec<Vec<String>> = values.map(|(c, _)| column_path(c)).collect();
    let mut record = RecordFact {
        model: spanned(model),
        fields: vec![],
        nested: vec![],
        csv: true,
    };
    for column in header {
        let mut path = column_path(column);
        let end = path.iter().position(|s| REFERENCES.contains(&s.as_str()));
        path.truncate(end.unwrap_or(path.len()));
        if path.is_empty() || (path.len() > 1 && !imported(column)) {
            continue;
        }
        if !record.fields.iter().any(|f| f.value == path[0]) {
            record.fields.push(spanned(&path[0]));
        }
        let shared = |v: &Vec<String>| v.iter().zip(&path).take_while(|(a, b)| a == b).count();
        // Without a row, the import looks no further than the first step.
        if let Some(filled) = values.iter().map(shared).max().filter(|_| path.len() > 1) {
            let column = column.to_owned();
            record.nested.push(NestedColumn {
                path,
                column,
                pos,
                filled,
            });
        }
    }
    record
}

/// The steps of a column, as Odoo splits its name (18.0 `odoo/models.py:165-176`, 20.0
/// `odoo/orm/models.py:137-148`).
fn column_path(column: &str) -> Vec<String> {
    let slashed = |text: &str, mark: &str, step: &str| {
        let mut parts = text.split(mark);
        let mut out = parts.next().unwrap_or_default().to_owned();
        for part in parts {
            let apart = out.is_empty() || out.ends_with('/');
            out.push_str(if apart { mark } else { step });
            out.push_str(part);
        }
        out
    };
    let fixed = slashed(&slashed(column, ".id", "/.id"), ":id", "/id");
    fixed.split('/').map(str::to_owned).collect()
}

/// An empty cell clears its field. Only a run tells the record a name or a database id finds.
fn default_row(facts: &mut DataFacts, row: &csv::StringRecord, columns: &[(&str, bool)], pos: Pos) {
    if continues(row, columns) {
        return;
    }
    let given = |name: &str| {
        let named = |c: &str| database_field(c).unwrap_or(c) == name;
        let i = columns.iter().position(|(c, _)| named(c))?;
        Some((row.get(i).unwrap_or_default().trim(), columns[i].1))
    };
    let many2one = |name: &str| match given(name) {
        None => Many2oneValue::Unset,
        Some(("", _)) => Many2oneValue::Cleared,
        Some((id, true)) => Many2oneValue::Ref(id.to_owned()),
        Some(_) => Many2oneValue::Unread,
    };
    facts.defaults.push(DefaultFact {
        id: row_id(row, columns),
        pos,
        field: many2one("field_id"),
        names: None,
        empty: given("json_value").map(|(text, _)| empty_json(text)),
        user: many2one("user_id"),
        company: many2one("company_id"),
        conditional: given("condition").map(|(text, _)| !text.is_empty()),
    });
}

fn column(columns: &[(&str, bool)], name: &str) -> Option<usize> {
    columns.iter().position(|(c, _)| *c == name)
}

fn row_ids(
    facts: &mut DataFacts,
    row: &csv::StringRecord,
    columns: &[(&str, bool)],
    model: &str,
    pos: Pos,
    database: Option<Series>,
) {
    if let Some(id) = column(columns, "id").and_then(|i| row.get(i)).filter(|v| !v.is_empty()) {
        facts.defs.push(XmlDef {
            id: id.to_owned(),
            model: Some(model.to_owned()),
            pos,
            themed: false,
            assigned: false,
            nested: false,
            no_create: false,
            spelled: vec![],
        });
    }
    let creates = database.is_none_or(|s| s >= NESTED_IDS);
    for (i, (field, is_ref)) in columns.iter().enumerate() {
        if !is_ref {
            continue;
        }
        let cell = row.get(i).unwrap_or("");
        if !(creates && creates_nested(columns, field)) {
            let refs = ref_ids(cell).map(|id| XmlRef { id: id.to_owned(), pos });
            facts.refs.extend(refs);
        } else if !cell.is_empty() {
            facts.defs.push(XmlDef {
                id: cell.to_owned(),
                model: None,
                pos,
                themed: false,
                assigned: false,
                nested: true,
                no_create: false,
                spelled: vec![],
            });
        }
    }
}

/// Whether a column beside the reference column `field` sets a field of the records it names, so
/// the import creates the ones it does not find. A column of a translation is none: the loader
/// skips it, or the import refuses the file.
fn creates_nested(columns: &[(&str, bool)], field: &str) -> bool {
    let subfield = |column: &str| {
        column
            .strip_prefix(field)?
            .strip_prefix('/')
            .map(|step| step != ".id" && !step.contains('@'))
    };
    columns.iter().any(|(column, _)| subfield(column) == Some(true))
}

/// Whether a column holds a field of the rows nested in a field of the record.
fn nested_column(column: &str) -> bool {
    database_field(column).is_none() && column.contains('/')
}

/// Whether a row is no record of its own: one with values only in nested columns continues the
/// record above, and Odoo skips a row of empty cells.
fn continues(row: &csv::StringRecord, columns: &[(&str, bool)]) -> bool {
    let mut cells = columns.iter().zip(row.iter());
    let nested = |column: &str, is_ref: bool| nested_column(column) || (is_ref && creates_nested(columns, column));
    !cells.any(|(&(column, is_ref), cell)| !nested(column, is_ref) && !cell.is_empty())
}

/// What a row writes to the fields of its record. A database id or a nested `a/b` column replaces
/// the field with what only a run tells, and an empty cell clears it. A row that continues the record
/// above creates none: its write holds only the ids it names. It also marks the fields it fills,
/// and the lines it names, on the write that opened the record, at `opened` in the writes.
fn row_write(
    facts: &mut DataFacts,
    row: &csv::StringRecord,
    columns: &[(&str, bool)],
    model: &str,
    pos: Pos,
    opened: &mut Option<usize>,
) {
    let continues = continues(row, columns);
    let mut fields = vec![];
    for (i, (column, is_ref)) in columns.iter().enumerate().filter(|(_, (c, _))| *c != "id") {
        let spanned = |value: &str| Spanned {
            value: value.to_owned(),
            pos,
        };
        let name = database_field(column).or_else(|| column.split_once('/').map(|(field, _)| field));
        let cell = row.get(i).unwrap_or_default();
        let value = if name.is_some() || cell.is_empty() {
            WrittenValue::Opaque
        } else if *is_ref {
            WrittenValue::Ids(ref_ids(cell).map(spanned).collect())
        } else {
            WrittenValue::Text(spanned(cell))
        };
        fields.push(FieldWrite {
            name: name.unwrap_or(column).to_owned(),
            value,
            incremental: false,
            properties: (!is_ref && name.is_none())
                .then(|| record_eval::json_properties(cell))
                .flatten(),
            clears_rows: RowsClear::Maybe,
            cell: Some(csv_cell(column, *is_ref, cell)),
        });
    }
    if continues {
        if let Some(above) = opened.and_then(|i| facts.writes.get_mut(i)) {
            join_cells(&mut above.fields, &mut fields);
        }
        fields.retain(|f| matches!(f.value, WrittenValue::Ids(_)));
        if fields.is_empty() {
            return;
        }
    } else {
        *opened = Some(facts.writes.len());
    }
    facts.writes.push(RecordWrite {
        id: row_id(row, columns),
        model: model.to_owned(),
        pos,
        fields,
        nested_in: None,
        csv: true,
        context_defaults: vec![],
        other_env: false,
        auto_sequence: false,
        no_create: continues,
    });
}

/// What one row gives a column, `is_ref` when the header ended with the `id` that `column` lacks.
fn csv_cell(column: &str, is_ref: bool, cell: &str) -> CsvCell {
    let mut path = column_path(column);
    let by_database_id = path.len() > 1 && path.pop_if(|step| REFERENCES.contains(&step.as_str())).is_some();
    let by_id = is_ref || by_database_id;
    let filled = !cell.is_empty();
    CsvCell {
        path,
        by_id,
        filled,
        ids: Vec::from_iter((by_id && filled).then(|| cell.to_owned())),
    }
}

/// Adds the cells of a row to those of the row it continues, column by column.
fn join_cells(above: &mut [FieldWrite], row: &mut [FieldWrite]) {
    let cells = above.iter_mut().filter_map(|f| f.cell.as_mut());
    for (cell, more) in cells.zip(row.iter_mut().filter_map(|f| f.cell.as_mut())) {
        cell.filled |= more.filled;
        cell.ids.append(&mut more.ids);
    }
}

/// The ids of a `:id` cell.
fn ref_ids(cell: &str) -> impl Iterator<Item = &str> {
    cell.split(',').map(str::trim).filter(|v| !v.is_empty())
}

/// The field of a `field/.id` or `field.id` column, which holds a database id.
fn database_field(column: &str) -> Option<&str> {
    let name = column.strip_suffix(".id")?;
    Some(name.strip_suffix('/').unwrap_or(name)).filter(|n| !n.is_empty())
}

fn database_id<'r>(row: &'r csv::StringRecord, columns: &[(&str, bool)], field: &str) -> Option<&'r str> {
    row.get(columns.iter().position(|(c, _)| database_field(c) == Some(field))?)
}

/// Odoo's import takes these as true, `0`, `false`, `no` and an empty cell as false, with their
/// translations in the installed languages (`_str_to_boolean`, 18.0
/// `odoo/addons/base/models/ir_fields.py:319-337`). From saas~14.3 it refuses any other word, which
/// aborts the file. Below, that word loads as true with an `ImportWarning`, which `truthy` reads as
/// false.
fn truthy(cell: &str) -> bool {
    ["1", "true", "yes"].iter().any(|t| cell.trim().eq_ignore_ascii_case(t))
}

fn row_id(row: &csv::StringRecord, columns: &[(&str, bool)]) -> Option<String> {
    let id = column(columns, "id").and_then(|i| row.get(i));
    id.filter(|v| !v.is_empty()).map(str::to_owned)
}

fn cell<'r>(row: &'r csv::StringRecord, columns: &[(&str, bool)], name: &str) -> &'r str {
    column(columns, name).and_then(|i| row.get(i)).unwrap_or_default()
}

/// Unlike `cell`, the last column naming `field` with any subfield, such as `field:id` or
/// `field/.id`: the import writes that cell as it is to a field that is not relational (18.0
/// `odoo/models.py:1522-1525`).
fn field_cell<'r>(row: &'r csv::StringRecord, columns: &[(&str, bool)], field: &str) -> &'r str {
    let root = |c: &str| database_field(c).unwrap_or(c).split('/').next() == Some(field);
    let i = columns.iter().rposition(|&(c, _)| root(c));
    i.and_then(|i| row.get(i)).unwrap_or_default()
}

/// What an access row grants, or None for a file of another model. Odoo checks active rows only,
/// and a file without the column leaves the field at its default, true.
fn grants(row: &csv::StringRecord, columns: &[(&str, bool)], model: &str) -> Option<Perms> {
    let set = |name: &str| truthy(cell(row, columns, name));
    let [read, write, create, unlink] = match model {
        "ir.model.access" => PERM_FIELDS.map(set),
        "ir.access" => operation_perms(cell(row, columns, "operation")).map(|f| f == Flag::Set(true)),
        _ => return None,
    };
    let perms = Perms {
        read,
        write,
        create,
        unlink,
    };
    let active = column(columns, "active").is_none() || set("active");
    Some(if active { perms } else { Perms::default() })
}

/// An ir.model.access or ir.access row. Only one with a group grants on `ir.access`, where a row
/// without restricts every user.
fn access_row(facts: &mut DataFacts, row: &csv::StringRecord, columns: &[(&str, bool)], model: &str, pos: Pos) {
    let Some(i) = column(columns, "model_id") else { return };
    let Some(grants) = grants(row, columns, model) else {
        return;
    };
    let target = row.get(i).unwrap_or_default().to_owned();
    let group = cell(row, columns, "group_id");
    let by_db_id = !database_id(row, columns, "group_id").unwrap_or_default().is_empty();
    let no_group = group.is_empty() && !by_db_id;
    if model == "ir.access" && no_group {
        return;
    }
    let write_like = grants.writes();
    facts.access.push(AccessRow {
        id: row_id(row, columns),
        model: target,
        by_name: !columns[i].1,
        pos,
        group: (!no_group).then(|| group.to_owned()),
        grants,
        global_write: no_group && write_like,
        public_write: (write_like && public_cell(group)).then(|| group.to_owned()),
        model_access: model == "ir.model.access",
        domain: access_domain(row, columns, model),
    });
}

/// The domain of an `ir.access` row, which limits its grant to the records it holds.
fn access_domain(row: &csv::StringRecord, columns: &[(&str, bool)], model: &str) -> Option<String> {
    if model != "ir.access" {
        return None;
    }
    let text = cell(row, columns, rule_domain_field(model)?).trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// What a row gives `model_id`. An `ir.access` CSV names the model, where any other column of a name
/// goes through a name search only a run can answer.
fn rule_model(row: &csv::StringRecord, columns: &[(&str, bool)], model: &str, pos: Pos) -> (ActionValue, bool) {
    let Some(i) = column(columns, "model_id") else {
        let written = if database_id(row, columns, "model_id").is_some() {
            ActionValue::Opaque
        } else {
            ActionValue::Unset
        };
        return (written, false);
    };
    let by_name = !columns[i].1;
    if by_name && model != "ir.access" {
        return (ActionValue::Opaque, false);
    }
    let value = row.get(i).unwrap_or_default().trim().to_owned();
    (literal(Some(Spanned { value, pos })), by_name)
}

/// A row of an `ir.rule` or `ir.access` file. A column it lacks is left to the other writes of the
/// record, and an empty cell clears the field, which leaves an empty domain. The import stores a
/// blank cell as it is, which the domain check refuses (18.0 `odoo/addons/base/models/ir_fields.py:123`).
fn rule_row(facts: &mut DataFacts, row: &csv::StringRecord, columns: &[(&str, bool)], model: &str, pos: Pos) {
    let Some(domain_field) = rule_domain_field(model) else {
        return;
    };
    let cell = |name: &str| Some(row.get(column(columns, name)?).unwrap_or_default());
    let domain = cell(domain_field).map_or(ActionValue::Unset, |text| {
        let value = text.trim().to_owned();
        let spanned = Spanned { value, pos };
        if text.is_empty() {
            ActionValue::Literal(spanned)
        } else {
            literal(Some(spanned))
        }
    });
    let access = model == "ir.access";
    let perms = if access {
        cell("operation").map_or([Flag::Unset; 4], operation_perms)
    } else {
        PERM_FIELDS.map(|name| cell(name).map_or(Flag::Unset, |c| Flag::Set(truthy(c))))
    };
    let (target, by_name) = rule_model(row, columns, model, pos);
    facts.rules.push(RuleFact {
        id: row_id(row, columns),
        pos,
        access,
        model: target,
        by_name,
        fields: domain::written_fields(&domain),
        domain,
        active: cell("active").map(truthy),
        groups: rule_groups(row, columns, if access { "group_id" } else { "groups" }),
        perms,
    });
}

/// What a row gives the groups of a rule. The import replaces a many2many with the ids of its cell.
fn rule_groups(row: &csv::StringRecord, columns: &[(&str, bool)], field: &str) -> RuleGroups {
    let replaced = |added| RuleGroups {
        added,
        keeps: false,
        opaque: false,
    };
    if let Some(i) = columns.iter().position(|&(c, is_ref)| c == field && is_ref) {
        return replaced(ref_ids(row.get(i).unwrap_or_default()).map(str::to_owned).collect());
    }
    if database_id(row, columns, field).is_some() || column(columns, field).is_some() {
        return RuleGroups {
            added: vec![],
            keeps: false,
            opaque: true,
        };
    }
    RuleGroups::default()
}

/// A row of an `ir.ui.view` file. Its arch is the text of a cell, which the scan does not parse, so
/// a row writing one leaves the view's elements unread. Without a `mode` cell, the view is an
/// extension when it has a parent (18.0 `odoo/addons/base/models/ir_ui_view.py:461-466`, 20.0
/// `:580`).
fn view_row(facts: &mut DataFacts, row: &csv::StringRecord, columns: &[(&str, bool)], pos: Pos) {
    if continues(row, columns) {
        return;
    }
    let (inherit, unread_parent) = view_parent(row, columns);
    let extends = inherit.is_some() || unread_parent;
    let model = field_cell(row, columns, "model").trim();
    let kind = Some(field_cell(row, columns, "type").to_lowercase()).filter(|k| !k.is_empty());
    let archs = ["arch", "arch_db", "arch_base"];
    let mode = field_cell(row, columns, "mode");
    // The import writes an empty cell as False, which still sets the mode (18.0
    // `odoo/addons/base/models/ir_fields.py:123-125`).
    let writes_parent = columns
        .iter()
        .any(|&(c, _)| c == "inherit_id" || database_field(c) == Some("inherit_id"));
    facts.views.push(ViewFact {
        id: row_id(row, columns),
        model: (!model.is_empty()).then(|| Spanned {
            value: model.to_owned(),
            pos,
        }),
        inherit,
        arch_unread: archs.iter().any(|c| !field_cell(row, columns, c).is_empty()),
        written_type: kind.clone().filter(|k| VIEW_TYPES.contains(&k.as_str())),
        kind,
        primary: view_mode(mode).unwrap_or(Some(!extends)),
        writes_mode: !mode.is_empty(),
        writes_parent,
        unread_parent,
        ..ViewFact::default()
    });
}

/// The parent a view row names by XML id, and whether it names one by name or database id, which
/// only a run resolves. The import reads an empty cell as no parent, and an XML id or a database id
/// of `0`, `false` or `no` too (18.0 `odoo/addons/base/models/ir_fields.py:328-336,541-570`).
fn view_parent(row: &csv::StringRecord, columns: &[(&str, bool)]) -> (Option<String>, bool) {
    let mut inherit = None;
    let mut unread = false;
    for (&(column, is_ref), cell) in columns.iter().zip(row.iter()) {
        let falsy = ["", "0", "false", "no"].contains(&cell.to_lowercase().as_str());
        if column == "inherit_id" && is_ref {
            inherit = inherit.or((!falsy).then(|| cell.to_owned()));
        } else if column == "inherit_id" {
            unread |= !cell.is_empty();
        } else if database_field(column) == Some("inherit_id") {
            unread |= !falsy;
        }
    }
    let unread = unread && inherit.is_none();
    (inherit, unread)
}

/// What a `mode` cell gives `primary`, None without one. The import matches a selection to its
/// values and labels in any case, and to the labels' translations, which only a run reads (18.0
/// `odoo/addons/base/models/ir_fields.py:473-490`).
fn view_mode(cell: &str) -> Option<Option<bool>> {
    let mode = cell.to_lowercase();
    match mode.as_str() {
        "" => None,
        "extension" | "extension view" => Some(Some(false)),
        "primary" | "base view" => Some(Some(true)),
        _ => Some(None),
    }
}

/// Where Odoo's import of the CSV `text` fails, and why. It reads every row before it loads one,
/// so a cell the reader refuses beats a row the import cannot take.
fn refused(text: &str, breaks: LineBreaks) -> Option<(Pos, String)> {
    if text.is_empty() {
        let message = "the file is empty, and Odoo's import reads its first row as the header";
        return Some((Pos { line: 1, col: 1 }, message.to_owned()));
    }
    let loc = Locator::new(text);
    let at = |offset: usize| loc.pos(TextSize::try_from(offset).unwrap_or_default());
    let Read { header, rows } = match Reader::default().read(text, breaks) {
        Ok(read) => read,
        Err((offset, message)) => return Some((at(offset), message.to_owned())),
    };
    let relational: Vec<(usize, &String)> = header
        .iter()
        .enumerate()
        .filter(|(_, c)| relational_column(c))
        .collect();
    let last = relational.last()?.0;
    // The import drops a row of empty cells, and reads every relational column of each other one.
    let row = rows.iter().find(|r| r.filled && r.cells <= last)?;
    let (_, column) = relational.iter().find(|(i, _)| row.cells <= *i)?;
    let short = format!("the row ends before column '{column}', where Odoo's import reads a relational field");
    Some(match row.open_quote {
        Some(quote) => (at(quote), format!("this quote runs to the end of the file, so {short}")),
        None => (at(row.start), short),
    })
}

/// Where Odoo's import of the CSV `text` first loses data without a message: a cell past the header
/// that holds anything, which it drops, or a quote never closed, which takes the rest of the file
/// into one cell. A row's open quote comes before its dropped cell, since the quote is the cause.
/// A quote open in the header is not one: the header then holds a line break, which `load` refuses
/// as a field name and stops the install.
fn dropped(text: &str, breaks: LineBreaks) -> Option<(Pos, String)> {
    let read = Reader::default().read(text, breaks).ok()?;
    let loc = Locator::new(text);
    let at = |offset: usize| loc.pos(TextSize::try_from(offset).unwrap_or_default());
    let row = read
        .rows
        .iter()
        .find(|r| r.open_quote.is_some() || r.dropped.is_some())?;
    if let Some(quote) = row.open_quote {
        let message = "this quote is never closed, so Odoo's import reads the rest of the file into one cell";
        return Some((at(quote), message.to_owned()));
    }
    let n = read.header.len();
    let message = format!("a cell past the {n} columns of the header, which Odoo's import drops without a message");
    Some((at(row.dropped?), message))
}

/// Whether Odoo's import reads `column` as a path into a relational field: a reference, a database
/// id or a subfield (18.0 `odoo/models.py:166`, `:1508`). A plain column may name one too, which
/// only the field's type tells.
fn relational_column(column: &str) -> bool {
    match column.strip_suffix(":id").or_else(|| column.strip_suffix("/id")) {
        Some(field) => !field.is_empty() && !field.starts_with('/'),
        None => database_field(column).is_some() || (nested_column(column) && !column.starts_with('/')),
    }
}

/// The lines of `text`, each with its end and by its offset, as Odoo hands them to the reader.
fn split_lines(text: &str, breaks: LineBreaks) -> Vec<(usize, &str)> {
    let mut split = vec![];
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let crlf = breaks == LineBreaks::Universal && c == '\r' && chars.next_if(|&(_, next)| next == '\n').is_some();
        if crlf || line_end(c, breaks) {
            let end = i + c.len_utf8() + usize::from(crlf);
            split.push((start, &text[start..end]));
            start = end;
        }
    }
    if start < text.len() {
        split.push((start, &text[start..]));
    }
    split
}

fn line_end(c: char, breaks: LineBreaks) -> bool {
    match breaks {
        LineBreaks::Lf => c == '\n',
        LineBreaks::Universal => matches!(
            c,
            '\n' | '\r' | '\x0B' | '\x0C' | '\x1C' | '\x1D' | '\x1E' | '\u{85}' | '\u{2028}' | '\u{2029}'
        ),
    }
}

/// A record of Python's `csv` reader: where it starts, how many cells it has, whether one holds
/// anything, the quote it leaves open at the end of the file, and its first cell past the header
/// that holds anything.
#[derive(Debug, Default)]
struct Record {
    start: usize,
    cells: usize,
    filled: bool,
    open_quote: Option<usize>,
    dropped: Option<usize>,
}

/// What the reader reads of a file: the header and the records below it.
struct Read {
    header: Vec<String>,
    rows: Vec<Record>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    StartRecord,
    StartField,
    InField,
    InQuoted,
    QuoteInQuoted,
    EatNewline,
}

/// Where the reader stops, and why.
type Stop = (usize, &'static str);

/// Python's `csv` reader as Odoo builds it: a comma, a double quote, no escape character, not
/// strict. Each state is CPython's (`Modules/_csv.c`, `parse_process_char`, 3.10 to 3.14).
#[derive(Default)]
struct Reader {
    state: State,
    record: Record,
    /// How many characters the cell being read holds so far.
    cell_len: usize,
    cell_start: usize,
    quote: usize,
    cr: usize,
    /// The header, the first record, once read; until then the cells and the text of its cell.
    header: Option<Vec<String>>,
    cells: Vec<String>,
    text: String,
    rows: Vec<Record>,
}

impl Reader {
    fn read(mut self, text: &str, breaks: LineBreaks) -> Result<Read, Stop> {
        for (start, line) in split_lines(text, breaks) {
            for (i, c) in line.char_indices() {
                self.char(Some(c), start + i)?;
            }
            self.char(None, start + line.len())?;
            if self.state == State::StartRecord {
                self.end_record();
            }
        }
        // At the end of the file the reader keeps the quoted cell it is still in.
        if self.state == State::InQuoted {
            self.record.open_quote = Some(self.quote);
            self.save();
            self.end_record();
        }
        Ok(Read {
            header: self.header.unwrap_or_default(),
            rows: self.rows,
        })
    }

    /// Reads `c` at `at`, none for the end of a line.
    fn char(&mut self, c: Option<char>, at: usize) -> Result<(), Stop> {
        if c == Some('\r') && self.state != State::InQuoted {
            self.cr = at;
        }
        match self.state {
            State::StartRecord => self.start_record(c, at),
            State::StartField => self.start_field(c, at),
            State::InField => self.in_field(c),
            State::InQuoted => self.in_quoted(c),
            State::QuoteInQuoted => self.after_quote(c),
            State::EatNewline => self.eat_newline(c),
        }
    }

    fn start_record(&mut self, c: Option<char>, at: usize) -> Result<(), Stop> {
        match c {
            None => Ok(()),
            Some('\n' | '\r') => {
                self.state = State::EatNewline;
                Ok(())
            }
            Some(_) => {
                self.record.start = at;
                self.start_field(c, at)
            }
        }
    }

    fn start_field(&mut self, c: Option<char>, at: usize) -> Result<(), Stop> {
        self.cell_start = at;
        if self.delimits(c) {
            return Ok(());
        }
        match c {
            Some('"') => {
                self.quote = at;
                self.state = State::InQuoted;
                Ok(())
            }
            Some(c) => {
                self.state = State::InField;
                self.add(c)
            }
            None => Ok(()),
        }
    }

    fn in_field(&mut self, c: Option<char>) -> Result<(), Stop> {
        if self.delimits(c) {
            return Ok(());
        }
        c.map_or(Ok(()), |c| self.add(c))
    }

    fn in_quoted(&mut self, c: Option<char>) -> Result<(), Stop> {
        match c {
            None => Ok(()),
            Some('"') => {
                self.state = State::QuoteInQuoted;
                Ok(())
            }
            Some(c) => self.add(c),
        }
    }

    /// After a quote inside quotes: a second one is a quote in the cell, anything else but a
    /// delimiter goes on as an unquoted cell.
    fn after_quote(&mut self, c: Option<char>) -> Result<(), Stop> {
        if c == Some('"') {
            self.state = State::InQuoted;
            return self.add('"');
        }
        if self.delimits(c) {
            return Ok(());
        }
        self.state = State::InField;
        c.map_or(Ok(()), |c| self.add(c))
    }

    fn eat_newline(&mut self, c: Option<char>) -> Result<(), Stop> {
        match c {
            None => self.state = State::StartRecord,
            Some('\n' | '\r') => {}
            Some(_) => {
                return Err((
                    self.cr,
                    "a carriage return outside quotes that ends no line, which Python's csv reader refuses",
                ));
            }
        }
        Ok(())
    }

    /// Ends the cell at a comma, a line break or the end of the line, which every state but quotes
    /// and line breaks does alike.
    fn delimits(&mut self, c: Option<char>) -> bool {
        let next = match c {
            None => State::StartRecord,
            Some('\n' | '\r') => State::EatNewline,
            Some(',') => State::StartField,
            Some(_) => return false,
        };
        self.save();
        self.state = next;
        true
    }

    fn add(&mut self, c: char) -> Result<(), Stop> {
        if self.cell_len >= FIELD_LIMIT {
            return Err((
                self.cell_start,
                "a cell of more than 131072 characters, which Python's csv reader refuses",
            ));
        }
        self.cell_len += 1;
        if self.header.is_none() {
            self.text.push(c);
        }
        Ok(())
    }

    fn save(&mut self) {
        let past = self.header.as_ref().is_some_and(|h| self.record.cells >= h.len());
        if past && self.cell_len > 0 {
            self.record.dropped.get_or_insert(self.cell_start);
        }
        self.record.cells += 1;
        self.record.filled |= self.cell_len > 0;
        self.cell_len = 0;
        if self.header.is_none() {
            let cell = std::mem::take(&mut self.text);
            self.cells.push(cell);
        }
    }

    fn end_record(&mut self) {
        let record = std::mem::take(&mut self.record);
        match self.header {
            None => self.header = Some(std::mem::take(&mut self.cells)),
            Some(_) => self.rows.push(record),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each field of the row as `name=value`, in the order of the columns.
    fn row(header: &str, row: &str) -> Vec<String> {
        let facts = analyze(&format!("{header}\n{row}\n"), "m", &[]);
        let shown = |f: &FieldWrite| match &f.value {
            WrittenValue::Ids(ids) => {
                let ids: Vec<&str> = ids.iter().map(|i| i.value.as_str()).collect();
                format!("{}={}", f.name, ids.join("+"))
            }
            WrittenValue::Text(text) => format!("{}='{}'", f.name, text.value),
            WrittenValue::Model(_) | WrittenValue::Opaque => format!("{}?", f.name),
        };
        facts.writes[0].fields.iter().map(shown).collect()
    }

    #[test]
    fn writes_ids_and_text_by_column() {
        assert_eq!(row("id,a:id,b/id,c", "r,x, y , z "), ["a=x", "b=y", "c=' z '"]);
    }

    #[test]
    fn a_cell_of_several_ids_splits_at_commas() {
        assert_eq!(row("id,a:id", "r,\"x, y,,z\""), ["a=x+y+z"]);
    }

    #[test]
    fn replaces_a_field_by_what_only_a_run_tells() {
        assert_eq!(row("id,a/.id,b.id", "r,3,4"), ["a?", "b?"]);
        assert_eq!(row("id,a/b:id,a/c/id,c/d", "r,x,y,z"), ["a?", "a?", "c?"]);
        assert_eq!(row("id,a,b:id", "r,,"), ["a?", "b?"]);
    }

    #[test]
    fn a_row_with_nothing_of_its_own_writes_nothing() {
        assert!(analyze("id,name\n,\n", "m", &[]).writes.is_empty());
        let facts = analyze("id,lines/name\nr,x\n,y\n", "m", &[]);
        assert_eq!(facts.writes.len(), 1);
    }

    #[test]
    fn a_row_with_the_id_of_a_nested_record_alone_continues_the_one_above() {
        let creates = |header: &str| {
            let writes = analyze(&format!("{header}\nr,x,y\n,z,\n"), "m", &[]).writes;
            writes.iter().map(|w| !w.no_create).collect::<Vec<_>>()
        };
        assert_eq!(creates("id,a/id,a/b"), [true, false]);
        assert_eq!(creates("id,a/id,b"), [true, true]);
    }

    #[test]
    fn a_column_holds_what_every_row_of_its_record_gives_it() {
        let cells = |text: &str| -> Vec<String> {
            let writes = analyze(text, "m", &[]).writes;
            let opened = writes.iter().filter(|w| !w.no_create).flat_map(|w| &w.fields);
            let shown = |f: &FieldWrite| {
                let cell = f.cell.as_ref().expect("a CSV column");
                let filled = if cell.filled { "+" } else { "-" };
                format!("{}{filled}{}", cell.path.join("/"), cell.ids.join(","))
            };
            opened.map(shown).collect()
        };
        assert_eq!(cells("id,a/b,c\nr,,\n,x,\n"), ["a/b+", "c-"]);
        assert_eq!(
            cells("id,a/id,a/b\nr,k,x\n,l,\ns,,\n,m,\n"),
            ["a+k,l", "a/b+", "a+m", "a/b-"]
        );
        assert_eq!(cells("id,a/.id,a/b/id,c.id\nr,7,k,8\n"), ["a+7", "a/b+k", "c+8"]);
    }

    #[test]
    fn splits_a_column_as_the_import_does() {
        for (column, path) in [
            ("a", "a"),
            ("a/b", "a b"),
            (".id", ".id"),
            ("a.id", "a .id"),
            ("a/.id", "a .id"),
            ("a:id", "a id"),
            ("a/b:id", "a b id"),
            ("a.idx", "a .idx"),
            (":id", ":id"),
            ("a.b", "a.b"),
        ] {
            assert_eq!(column_path(column).join(" "), path, "{column}");
        }
    }

    /// The fields the columns of `text` name, then the nested ones with the steps some row fills.
    fn named(text: &str, database: Option<&str>) -> String {
        let facts = analyze_on(text, "m", &[], database.and_then(Series::parse));
        let record = &facts.records[0];
        let fields = record.fields.iter().map(|f| f.value.clone());
        let nested = record
            .nested
            .iter()
            .map(|c| format!("{}:{}", c.path.join("/"), c.filled));
        fields.chain(nested).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn a_nested_column_keeps_how_far_a_row_fills_it() {
        let header = "id,.id,a/b,a/c/d,a/c/id,e:id,e/.id";
        assert_eq!(named(&format!("{header}\n"), None), "a e");
        assert_eq!(named(&format!("{header}\n,,,,,,\n"), None), "a e");
        assert_eq!(named(&format!("{header}\nr,,,,,,\n"), None), "a e a/b:0 a/c/d:0 a/c:0");
        assert_eq!(named(&format!("{header}\nr,,x,,,,\n"), None), "a e a/b:2 a/c/d:1 a/c:1");
        assert_eq!(named(&format!("{header}\nr,,,,x,,\n"), None), "a e a/b:1 a/c/d:2 a/c:2");
    }

    #[test]
    fn a_nested_translation_is_no_column_of_the_import_from_saas_18_2() {
        let text = "id,a/b,a/c@fr\nr,,x\n";
        for series in [None, Some("saas~18.2")] {
            assert_eq!(named(text, series), "a a/b:0", "{series:?}");
        }
        assert_eq!(named(text, Some("saas~18.1")), "a a/b:1 a/c@fr:2");
        assert_eq!(named("id,a/b@fr\nr,x\n", None), "");
    }

    #[test]
    fn an_id_beside_a_nested_field_names_a_record_the_import_creates() {
        for (header, creates) in [
            ("a/id,a/b", true),
            ("a:id,a/b/id", true),
            ("a/b/id,a/b/c", true),
            ("a/id,a/b@fr", false),
            ("a/id,a/.id", false),
            ("a/id,ab/c", false),
            ("a/b/id,a/c", false),
            ("a/id,b", false),
        ] {
            for (series, creating) in [(None, true), (Some("saas~13.1"), true), (Some("13.0"), false)] {
                let text = format!("{header}\n\"x,y\",\n");
                let facts = analyze_on(&text, "m", &[], series.and_then(Series::parse));
                let defs: Vec<_> = facts.defs.iter().map(|d| (d.id.as_str(), d.nested)).collect();
                let refs: Vec<&str> = facts.refs.iter().map(|r| r.id.as_str()).collect();
                if creates && creating {
                    assert_eq!((defs, refs), (vec![("x,y", true)], vec![]), "{header} {series:?}");
                } else {
                    assert_eq!((defs, refs), (vec![], vec!["x", "y"]), "{header} {series:?}");
                }
            }
        }
    }

    #[test]
    fn reads_an_ir_default_row() {
        let facts = |header: &str, row: &str| analyze(&format!("{header}\n{row}\n"), "ir.default", &[]).defaults;
        let by_ref = |id: &str| Many2oneValue::Ref(id.to_owned());
        let header = "id,field_id:id,json_value,user_id/id,company_id/.id,condition";
        let full = facts(header, r#"d,f,"""x""",u,1,a=1"#).remove(0);
        assert_eq!((full.id.as_deref(), full.pos.line), (Some("d"), 2));
        assert_eq!((full.field, full.names), (by_ref("f"), None));
        assert_eq!((full.user, full.company), (by_ref("u"), Many2oneValue::Unread));
        assert_eq!((full.empty, full.conditional), (Some(false), Some(true)));

        let cleared = facts(header, "d,,,,,").remove(0);
        assert_eq!(cleared.field, Many2oneValue::Cleared);
        assert_eq!(
            (cleared.user, cleared.company),
            (Many2oneValue::Cleared, Many2oneValue::Cleared)
        );
        assert_eq!((cleared.empty, cleared.conditional), (Some(true), Some(false)));

        let by_name = facts("field_id,json_value", "Name,null").remove(0);
        assert_eq!((by_name.id, by_name.field), (None, Many2oneValue::Unread));
        assert_eq!((by_name.user, by_name.conditional), (Many2oneValue::Unset, None));
        assert_eq!(by_name.empty, Some(true));
        assert!(facts(header, ",,,,,").is_empty());
        assert!(analyze("id,json_value\nd,1\n", "m", &[]).defaults.is_empty());
    }

    fn access(header: &str, row: &str) -> DataFacts {
        analyze(&format!("{header}\n{row}\n"), "ir.model.access", &[])
    }

    const PERMS: &str = "id,model_id:id,group_id:id,perm_read,perm_write,perm_create,perm_unlink";

    #[test]
    fn a_row_with_no_group_writes_for_every_user() {
        let global = |row: &str| access(PERMS, row).access[0].global_write;
        assert!(global("a,m,,1,1,0,0"));
        assert!(global("a,m,,1,0,True,0"));
        assert!(global("a,m,,1,0,0,YES"));
        assert!(!global("a,m,,1,0,0,0"));
        assert!(!global("a,m,,1,no,false,"));
        assert!(!global("a,m,g,1,1,1,1"));
        let no_column = access("id,model_id:id,perm_write", "a,m,1");
        assert!(no_column.access[0].global_write);
        let by_db_id = |header: &str| access(header, "a,m,3,1").access[0].global_write;
        assert!(!by_db_id("id,model_id:id,group_id/.id,perm_write"));
        assert!(!by_db_id("id,model_id:id,group_id.id,perm_write"));
    }

    #[test]
    fn an_inactive_row_writes_for_nobody() {
        const HEADER: &str = "id,model_id:id,group_id:id,perm_write,active";
        let global = |row: &str| access(HEADER, row).access[0].global_write;
        for off in ["0", "False", "no", ""] {
            assert!(!global(&format!("a,m,,1,{off}")), "active {off:?}");
        }
        for on in ["1", "True", "YES"] {
            assert!(global(&format!("a,m,,1,{on}")), "active {on:?}");
        }
        let public = |row: &str| access(HEADER, row).access[0].public_write.clone();
        assert_eq!(public("a,m,base.group_portal,1,0"), None);
        assert_eq!(
            public("a,m,base.group_portal,1,1").as_deref(),
            Some("base.group_portal")
        );
        let on_access = |active: &str| {
            let text = format!("id,model_id,group_id/id,operation,active\na,x.y,base.group_portal,cu,{active}\n");
            analyze(&text, "ir.access", &[]).access[0].public_write.clone()
        };
        assert_eq!(on_access("0"), None);
        assert_eq!(on_access("1").as_deref(), Some("base.group_portal"));
    }

    #[test]
    fn an_access_row_keeps_its_trimmed_domain() {
        let domain = |header: &str, row: &str| {
            let text = format!("{header}\n{row}\n");
            analyze(&text, "ir.access", &[]).access[0].domain.clone()
        };
        let header = "id,model_id,group_id/id,operation,domain";
        assert_eq!(
            domain(header, "a,x.y,base.group_portal,c,\" [('public', '=', False)] \"").as_deref(),
            Some("[('public', '=', False)]")
        );
        assert_eq!(domain(header, "a,x.y,base.group_portal,c,\"  \""), None);
        assert_eq!(domain(header, "a,x.y,base.group_portal,c,"), None);
        assert_eq!(
            domain("id,model_id,group_id/id,operation", "a,x.y,base.group_portal,c"),
            None
        );
        assert_eq!(access(PERMS, "a,m,base.group_portal,1,1,1,1").access[0].domain, None);
    }

    #[test]
    fn a_database_id_column_names_its_field() {
        let facts = access("id,group_id/.id,model_id.id", "a,3,4");
        let fields: Vec<&str> = facts.records[0].fields.iter().map(|f| f.value.as_str()).collect();
        assert_eq!(fields, ["group_id", "model_id"]);
    }

    #[test]
    fn perm_words_reach_public_rows_too() {
        let facts = access(PERMS, "a,m,base.group_portal,1,True,0,0");
        assert_eq!(facts.access[0].public_write.as_deref(), Some("base.group_portal"));
    }

    #[test]
    fn an_access_row_without_group_grants_nothing() {
        let facts = analyze(
            "id,model_id,group_id/id,operation\na,x.y,,cu\nb,x.y,base.group_user,r\n",
            "ir.access",
            &[],
        );
        assert_eq!(facts.access.len(), 1);
        assert_eq!(facts.access[0].id.as_deref(), Some("b"));
        assert!(facts.access[0].by_name);
        assert!(!facts.access[0].global_write);
        assert!(facts.diags.is_empty());
    }

    #[test]
    fn a_plain_model_column_names_the_model_of_an_access_row() {
        let text = "id,model_id,group_id:id,perm_read,perm_write\na,x.y,base.group_portal,1,1\n";
        assert!(analyze(text, "ir.model.access", &[]).access[0].by_name);
        assert!(!access(PERMS, "a,m,,1,1,0,0").access[0].by_name);
    }

    fn rules(text: &str, model: &str) -> Vec<RuleFact> {
        analyze(text, model, &[]).rules
    }

    #[test]
    fn reads_a_rule_row() {
        let text = "id,model_id:id,domain_force,active\nr,model_a,\"[('a.b', '=', 1)]\",1\n";
        let rule = &rules(text, "ir.rule")[0];
        assert_eq!(rule.id.as_deref(), Some("r"));
        assert!(matches!(&rule.model, ActionValue::Literal(m) if m.value == "model_a"));
        assert!(!rule.by_name);
        assert_eq!(rule.fields[0].value, "a.b");
        assert_eq!(rule.fields[0].pos, Pos { line: 2, col: 1 });
        assert_eq!(rule.active, Some(true));
    }

    #[test]
    fn a_plain_model_column_names_the_model_on_ir_access_only() {
        let text = "id,model_id,domain\nr,a.b,\"[]\"\n";
        let access = &rules(text, "ir.access")[0];
        assert!(access.by_name);
        assert!(matches!(&access.model, ActionValue::Literal(m) if m.value == "a.b"));
        let rule = &rules("id,model_id,domain_force\nr,a.b,[]\n", "ir.rule")[0];
        assert!(matches!(rule.model, ActionValue::Opaque));
    }

    #[test]
    fn a_missing_column_writes_nothing_and_an_empty_cell_clears() {
        let unset = &rules("id,name\nr,n\n", "ir.rule")[0];
        assert!(matches!(unset.model, ActionValue::Unset));
        assert!(matches!(unset.domain, ActionValue::Unset));
        assert_eq!(unset.active, None);
        let empty = &rules("id,model_id:id,domain_force,active\nr,,,\n", "ir.rule")[0];
        assert!(matches!(empty.model, ActionValue::Opaque));
        assert!(matches!(&empty.domain, ActionValue::Literal(d) if d.value.is_empty()));
        assert!(empty.fields.is_empty());
        let blank = &rules("id,domain_force\nr,\"  \"\n", "ir.rule")[0];
        assert!(matches!(blank.domain, ActionValue::Opaque));
        let text_false = &rules("id,domain_force\nr,False\n", "ir.rule")[0];
        assert!(matches!(&text_false.domain, ActionValue::Literal(d) if d.value == "False"));
        assert_eq!(empty.active, Some(false));
        let by_db_id = &rules("id,model_id/.id\nr,3\n", "ir.rule")[0];
        assert!(matches!(by_db_id.model, ActionValue::Opaque));
    }

    #[test]
    fn an_access_row_grants_what_its_columns_say_once_active() {
        let grants = |row: &str| access(&format!("{PERMS},active"), row).access[0].grants;
        let perms = |read, write, create, unlink| Perms {
            read,
            write,
            create,
            unlink,
        };
        assert_eq!(grants("a,m,g,1,0,yes,0,1"), perms(true, false, true, false));
        assert_eq!(grants("a,m,g,1,1,1,1,0"), Perms::default());
        assert_eq!(
            access(PERMS, "a,m,g,0,0,0,1").access[0].grants,
            perms(false, false, false, true)
        );
        let on_access = |operation: &str| {
            let text = format!("id,model_id,group_id/id,operation\na,x.y,base.group_portal,{operation}\n");
            analyze(&text, "ir.access", &[]).access[0].grants
        };
        assert_eq!(on_access("r"), perms(true, false, false, false));
        assert_eq!(on_access("cud"), perms(false, true, true, true));
    }

    /// OD401 counts every row of a model, so one that grants nothing still makes a row.
    #[test]
    fn a_row_that_grants_nothing_is_still_a_row() {
        let rows = access(&format!("{PERMS},active"), "a,m,g,0,0,0,0,1\nb,m,,1,1,1,1,0");
        assert_eq!(rows.access.len(), 2);
        assert!(rows.access.iter().all(|r| r.grants == Perms::default()));
    }

    #[test]
    fn an_access_row_names_its_group() {
        let group = |header: &str, row: &str| access(header, row).access[0].group.clone();
        assert_eq!(
            group(PERMS, "a,m,base.group_portal,1,0,0,0").as_deref(),
            Some("base.group_portal")
        );
        assert_eq!(group(PERMS, "a,m,,1,0,0,0"), None);
        assert_eq!(group("id,model_id:id,perm_read", "a,m,1"), None);
        let by_db_id = "id,model_id:id,group_id/.id,perm_read";
        assert_eq!(group(by_db_id, "a,m,3,1").as_deref(), Some(""));
    }

    #[test]
    fn a_rule_row_reads_its_groups_and_permissions() {
        let rule = |header: &str, row: &str| rules(&format!("{header}\n{row}\n"), "ir.rule").remove(0);
        let read = rule("id,groups/id,perm_read,perm_write", "r,\"base.group_portal, g\",0,1");
        assert_eq!(read.groups.added, ["base.group_portal", "g"]);
        assert!(!read.groups.keeps && !read.groups.opaque && !read.access);
        assert_eq!(
            read.perms,
            [Flag::Set(false), Flag::Set(true), Flag::Unset, Flag::Unset]
        );
        let unset = rule("id,name", "r,n");
        assert!(unset.groups.added.is_empty() && unset.groups.keeps && !unset.groups.opaque);
        assert_eq!(unset.perms, [Flag::Unset; 4]);
        assert!(rule("id,groups/.id", "r,3").groups.opaque);
        assert!(rule("id,groups", "r,Portal").groups.opaque);
        let cleared = rule("id,groups:id", "r,");
        assert!(cleared.groups.added.is_empty() && !cleared.groups.keeps);
        let access = &rules(
            "id,model_id,group_id:id,operation\nr,a.b,base.group_portal,ru\n",
            "ir.access",
        )[0];
        assert!(access.access);
        assert_eq!(access.groups.added, ["base.group_portal"]);
        let set = Flag::Set;
        assert_eq!(access.perms, [set(true), set(true), set(false), set(false)]);
    }

    /// The first finding of `code` on `text` as the reader for `breaks` reads it, as `(line, col, message)`.
    fn first(text: &str, code: &str, breaks: LineBreaks) -> Option<(u32, u32, String)> {
        let facts = analyze(text, "res.partner", &[breaks]);
        let mut found = facts.diags.into_iter().filter(|d| d.code == code);
        found.next().map(|d| (d.pos.line, d.pos.col, d.message))
    }

    /// Where and why the import of `text` fails on 18.0, as `(line, col, message)`.
    fn import(text: &str) -> Option<(u32, u32, String)> {
        let lf = first(text, "OD000", LineBreaks::Lf);
        if !text.contains('\r') {
            assert_eq!(lf, first(text, "OD000", LineBreaks::Universal));
        }
        lf
    }

    /// Where and why the import of `text` loses data on 18.0, as `(line, col, message)`.
    fn lost(text: &str) -> Option<(u32, u32, String)> {
        first(text, "OD333", LineBreaks::Lf)
    }

    fn lost_at(text: &str) -> Option<(u32, u32)> {
        lost(text).map(|(line, col, _)| (line, col))
    }

    #[test]
    fn a_cell_past_the_header_is_dropped() {
        let text = "id,name\na,A\nb,B,x\nc,C,y\n";
        let facts = analyze(text, "res.partner", &[LineBreaks::Lf]);
        assert_eq!(facts.diags.len(), 1);
        assert_eq!(
            lost(text),
            Some((
                3,
                5,
                "a cell past the 2 columns of the header, which Odoo's import drops without a message".to_owned()
            ))
        );
        assert_eq!(lost_at("id,name\na,\"A\nB\",x\n"), Some((3, 4)));
        assert_eq!(lost_at("id,name\na,A,,\"\",\"x\"\n"), Some((2, 9)));
        assert!(!facts.unreadable && facts.writes.len() == 3);
    }

    #[test]
    fn an_empty_cell_past_the_header_loses_nothing() {
        assert_eq!(lost("id,name\na,A,\nb,B,,\nc,C,\"\"\n"), None);
        assert_eq!(lost("id,name\na,A\"\nb,B\n"), None);
        assert_eq!(lost("id,name,comment\na,A\n"), None);
    }

    #[test]
    fn a_quote_never_closed_takes_the_rest_of_the_file() {
        let (line, col, message) = lost("id,name\na,A\nb,\"B\nc,C\n").unwrap();
        assert_eq!((line, col), (3, 3));
        assert_eq!(
            message,
            "this quote is never closed, so Odoo's import reads the rest of the file into one cell"
        );
        assert_eq!(lost_at("id,name\na,A,x,\"B\nc,C\n"), Some((2, 7)));
    }

    #[test]
    fn a_quote_open_in_the_header_is_left_to_the_import_error() {
        assert_eq!(lost("id,\"name\na,A\n"), None);
    }

    #[test]
    fn a_blank_first_line_is_a_header_without_columns() {
        let (line, col, message) = lost("\nid,name\na,A\n").unwrap();
        assert_eq!((line, col), (2, 1));
        assert!(message.starts_with("a cell past the 0 columns"));
    }

    #[test]
    fn a_refused_or_unloaded_file_loses_nothing() {
        let short = analyze(
            "id,name,parent_id:id\na,\"A,p,x\nb,B,p\n",
            "res.partner",
            &[LineBreaks::Lf],
        );
        let codes: Vec<&str> = short.diags.iter().map(|d| d.code).collect();
        assert_eq!(codes, ["OD000"]);
        assert!(analyze("id,name\na,A,x\nb,\"B\n", "res.partner", &[]).diags.is_empty());
    }

    #[test]
    fn the_reader_of_11_to_17_finds_its_own_dropped_cell() {
        let text = "id,name\na,A\x0bb,B,x\n";
        assert_eq!(
            first(text, "OD333", LineBreaks::Universal).map(|(l, c, _)| (l, c)),
            Some((2, 9))
        );
        assert_eq!(lost_at(text), Some((2, 7)));
        assert_eq!(
            first("id,name\na,\"A\x0b", "OD333", LineBreaks::Universal).map(|(l, c, _)| (l, c)),
            Some((2, 3))
        );
    }

    fn failing_line(text: &str) -> Option<u32> {
        import(text).map(|(line, _, _)| line)
    }

    #[test]
    fn a_row_that_ends_before_a_relational_column_fails() {
        let access = "id,name,model_id:id,group_id:id,perm_read\na,A,m,g,1\nb,B,m\nc,C\n";
        let (line, col, message) = import(access).unwrap();
        assert_eq!((line, col), (3, 1));
        assert_eq!(
            message,
            "the row ends before column 'group_id:id', where Odoo's import reads a relational field"
        );
        for header in ["a/id", "a.id", "a/.id", "a/b", "a/b:id"] {
            assert_eq!(failing_line(&format!("id,{header}\nr\n")), Some(2), "{header}");
        }
        for header in ["name", "id", ".id", "/id", ":id", "/b"] {
            assert_eq!(failing_line(&format!("id,{header}\nr\n")), None, "{header}");
        }
    }

    #[test]
    fn a_row_long_enough_or_empty_loads() {
        assert_eq!(failing_line("id,parent_id:id\nr,p,extra,more\n"), None);
        assert_eq!(failing_line("id,parent_id:id,name,comment\nr,p\n"), None);
        assert_eq!(failing_line("id,parent_id:id\nr,\n"), None);
        assert_eq!(failing_line("id,name,parent_id:id\n\n,\n,,\n"), None);
        assert_eq!(failing_line("\nid,parent_id:id\nr\n"), None);
        assert_eq!(failing_line("id,parent_id:id\n\"r\nr\",p\n"), None);
        assert_eq!(failing_line("id,parent_id:id\n\"r\"\"\",p\n"), None);
    }

    #[test]
    fn an_unclosed_quote_fails_where_it_shortens_the_last_row() {
        let (line, col, message) = import("id,name,parent_id:id\na,A,p\nb,\"B,p\nc,C,p\n").unwrap();
        assert_eq!((line, col), (3, 3));
        assert!(
            message.starts_with("this quote runs to the end of the file, so the row ends before column 'parent_id:id'")
        );
        assert_eq!(import("id,parent_id:id,name\nb,p,\"B\nc,C,p\n"), None);
    }

    #[test]
    fn a_lone_cr_fails_from_18() {
        let text = "id,name\nr,a\rb\n";
        let first = analyze(text, "m", &[LineBreaks::Lf]).diags.remove(0);
        assert_eq!((first.pos.line, first.pos.col), (2, 4));
        assert!(first.message.starts_with("a carriage return outside quotes"));
        assert!(analyze(text, "m", &[LineBreaks::Universal]).diags.is_empty());
        assert!(analyze(text, "m", LineBreaks::of(None)).diags.is_empty());
        for quiet in [
            "id,name\r\nr,a\r\n",
            "id,name\nr,\"a\rb\"\n",
            "id,name\nr,a\r\r\n",
            "id,name\nr,a\r",
        ] {
            assert!(analyze(quiet, "m", &[LineBreaks::Lf]).diags.is_empty(), "{quiet:?}");
        }
        assert!(
            !analyze("id,name\nr,\"a\"\rb\n", "m", &[LineBreaks::Lf])
                .diags
                .is_empty()
        );
    }

    #[test]
    fn universal_breaks_split_a_row_where_lf_breaks_do_not() {
        let text = "id,name,parent_id:id\nr,a\x0Cb,p\n";
        assert_eq!(analyze(text, "m", &[LineBreaks::Lf]).diags.len(), 0);
        let universal = analyze(text, "m", &[LineBreaks::Universal]).diags;
        assert_eq!(universal.len(), 1);
        assert_eq!(universal[0].pos.line, 2);
        assert!(analyze(text, "m", LineBreaks::of(None)).diags.is_empty());
    }

    #[test]
    fn an_unknown_series_reports_what_every_reader_refuses() {
        let reported = |text: &str| {
            let diags = analyze(text, "m", LineBreaks::of(None)).diags;
            diags
                .into_iter()
                .map(|d| (d.pos.line, d.pos.col, d.message))
                .collect::<Vec<_>>()
        };
        let short = reported("id,name,parent_id:id\nr,a\n");
        assert_eq!(short.len(), 1);
        assert_eq!((short[0].0, short[0].1), (2, 1));
        assert!(short[0].2.starts_with("the row ends before column 'parent_id:id'"));
        // The 17.0 reader stops at the short row on line 2, the 18.0 one at the CR.
        let cr = reported("id,parent_id:id\nr\ns,a\rb\n");
        assert_eq!(cr.len(), 1);
        assert_eq!((cr[0].0, cr[0].1), (3, 4));
        assert!(cr[0].2.starts_with("a carriage return outside quotes"));
    }

    #[test]
    fn an_empty_file_or_an_oversized_cell_fails() {
        assert_eq!(
            import(""),
            Some((
                1,
                1,
                "the file is empty, and Odoo's import reads its first row as the header".to_owned()
            ))
        );
        let limit = "x".repeat(FIELD_LIMIT);
        assert_eq!(failing_line(&format!("id,name\nr,{limit}\n")), None);
        let (line, col, message) = import(&format!("id,name\nr,\"{limit}x\"\n")).unwrap();
        assert_eq!((line, col), (2, 3));
        assert!(message.starts_with("a cell of more than 131072 characters"));
    }

    #[test]
    fn a_cell_the_reader_refuses_beats_a_short_row_above_it() {
        assert_eq!(failing_line("id,parent_id:id\nr\ns,a\rb\n"), Some(3));
    }

    #[test]
    fn a_file_not_loaded_is_not_read_as_the_import_does() {
        assert!(analyze("", "m", &[]).diags.is_empty());
        assert!(analyze("id,parent_id:id\nr\n", "m", &[]).diags.is_empty());
    }

    #[test]
    fn a_refused_file_holds_no_facts() {
        let text = "id,name,parent_id:id\nr,a\ns,b,base.p\n";
        let refused = analyze(text, "res.partner", &[LineBreaks::Lf]);
        assert_eq!(refused.diags.len(), 1);
        assert!(refused.is_data && refused.unreadable);
        assert!(refused.defs.is_empty() && refused.refs.is_empty());
        assert!(refused.records.is_empty() && refused.writes.is_empty());
        let access = analyze(
            &format!("{PERMS}\na,m,,1,1,1,1\nb\n"),
            "ir.model.access",
            &[LineBreaks::Lf],
        );
        assert!(access.unreadable && access.access.is_empty());
        let silent = analyze(text, "res.partner", &[]);
        assert!(!silent.unreadable && silent.diags.is_empty());
        let defs: Vec<&str> = silent.defs.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(defs, ["r", "s"]);
        assert_eq!(silent.refs.len(), 1);
        assert_eq!(silent.refs[0].id, "base.p");
    }

    fn views(text: &str, model: &str) -> Vec<ViewFact> {
        analyze(text, model, &[]).views
    }

    fn view(header: &str, row: &str) -> ViewFact {
        let mut views = views(&format!("{header}\n{row}\n"), "ir.ui.view");
        assert_eq!(views.len(), 1);
        views.remove(0)
    }

    #[test]
    fn an_ir_ui_view_row_gives_a_view() {
        let header = "id,name,model,inherit_id:id,arch";
        let v = view(header, "v,n,res.partner,base.p,<div/>");
        assert_eq!(v.id.as_deref(), Some("v"));
        assert_eq!(v.model.map(|m| m.value).as_deref(), Some("res.partner"));
        assert_eq!(v.inherit.as_deref(), Some("base.p"));
        assert!(v.arch_unread && !v.has_arch && !v.unread_parent && !v.model_unread);
        assert_eq!(v.primary, Some(false));
        for row in [
            "v,n,res.partner,false,<div/>",
            "v,n,res.partner,,<div/>",
            "v,n,res.partner,No,<div/>",
        ] {
            let v = view(header, row);
            assert!(v.inherit.is_none() && !v.unread_parent);
            assert_eq!(v.primary, Some(true));
        }
        let empty = view(header, "v,n,,base.p,");
        assert!(empty.model.is_none() && !empty.model_unread && !empty.arch_unread);
    }

    #[test]
    fn a_parent_by_name_or_database_id_is_unread() {
        for header in ["id,inherit_id", "id,inherit_id/.id", "id,inherit_id.id"] {
            let v = view(header, "v,7");
            assert!(v.unread_parent && v.inherit.is_none());
            assert_eq!(v.primary, Some(false));
        }
        assert!(!view("id,inherit_id/.id", "v,0").unread_parent);
        assert!(view("id,inherit_id", "v,false").unread_parent);
    }

    #[test]
    fn a_view_row_reads_its_mode_type_and_model() {
        let header = "id,inherit_id:id,mode,type";
        assert_eq!(view(header, "v,base.p,Base View,Form").primary, Some(true));
        assert_eq!(view(header, "v,,EXTENSION,").primary, Some(false));
        assert_eq!(view(header, "v,base.p,Vue de base,").primary, None);
        assert_eq!(view(header, "v,base.p,,Form").kind.as_deref(), Some("form"));
        assert!(view(header, "v,base.p,,").kind.is_none());
        assert_eq!(view(header, "v,base.p,,Form").written_type.as_deref(), Some("form"));
        assert!(view(header, "v,base.p,,").written_type.is_none());
        // `Carte` is the French label of `map`, which the import stores as `map`.
        assert!(view(header, "v,base.p,,Carte").written_type.is_none());
        // `model` is a char field, so the import writes the cell whatever subfield the column names.
        for header in ["id,model:id", "id,model/.id", "id,model.id", "id,model/id"] {
            let v = view(header, "v,res.partner");
            assert!(!v.model_unread);
            assert_eq!(v.model.map(|m| m.value).as_deref(), Some("res.partner"));
        }
        let last = view(
            "id,inherit_id:id,model,model:id,type:id,mode/.id",
            "v,base.p,res.users,res.partner,Form,primary",
        );
        assert_eq!(last.model.map(|m| m.value).as_deref(), Some("res.partner"));
        assert_eq!(last.kind.as_deref(), Some("form"));
        assert_eq!(last.primary, Some(true));
        let writes = |header: &str, row: &str| {
            let v = view(header, row);
            (v.writes_mode, v.writes_parent)
        };
        assert!(last.writes_mode && last.writes_parent);
        assert_eq!(writes(header, "v,,extension,"), (true, true));
        for header in [
            "id,inherit_id:id",
            "id,inherit_id",
            "id,inherit_id/.id",
            "id,inherit_id.id",
        ] {
            assert_eq!(writes(header, "v,"), (false, true), "{header}");
            assert_eq!(writes(header, "v,0"), (false, true), "{header}");
        }
        assert_eq!(writes(header, "v,base.p,,"), (false, true));
        assert_eq!(writes("id,mode", "v,"), (false, false));
        assert_eq!(writes("id,mode", "v,primary"), (true, false));
        assert_eq!(writes("id,name", "v,n"), (false, false));
    }

    #[test]
    fn any_arch_cell_is_unread() {
        assert!(view("id,arch_db", "v,<form/>").arch_unread);
        assert!(view("id,arch_base", "v,<form/>").arch_unread);
        assert!(view("id,arch:id", "v,<form/>").arch_unread);
        assert!(!view("id,name", "v,n").arch_unread);
    }

    #[test]
    fn only_a_record_row_of_an_ir_ui_view_file_gives_a_view() {
        assert!(views("id,arch,lines/name\n,,x\n", "ir.ui.view").is_empty());
        assert!(views("id,name,inherit_id:id,arch\nv,n,base.p,<div/>\n", "res.partner").is_empty());
    }

    #[test]
    fn line_breaks_follow_the_reader_of_the_series() {
        assert_eq!(LineBreaks::of(Series::parse("17.0")), [LineBreaks::Universal]);
        assert_eq!(LineBreaks::of(Series::parse("saas~17.4")), [LineBreaks::Universal]);
        assert_eq!(LineBreaks::of(Series::parse("18.0")), [LineBreaks::Lf]);
        assert_eq!(LineBreaks::of(None), [LineBreaks::Lf, LineBreaks::Universal]);
    }
}
