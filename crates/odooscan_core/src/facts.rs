//! What one pass over a file learns: the facts the index needs and the diagnostics local rules raise.

use std::path::PathBuf;

use ruff_text_size::TextSize;
use serde::{Deserialize, Serialize};

use crate::fix::{Edit, Fix};
use crate::manifest::AssetEntry;
use crate::rules::Severity;
use crate::stored::{self, CalendarAttrs, Codes, Known, Methods, Modifiers};

/// The type of a field the scan cannot tell: an `ir.model.fields` record gives no `ttype` or no
/// `name` it can read, or a `model` that `Index::model_of_record` cannot use, as its creating write
/// gives none or another; or a field class's name stands for two types.
pub(crate) const UNREAD_TYPE: &str = "Unread";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Pos {
    pub line: u32,
    pub col: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spanned<T> {
    pub value: T,
    pub pos: Pos,
}

/// A place a finding points to besides its own position, such as a point on the path of a data
/// flow or an entry a per-file count covers. `path` is none for a place in the finding's own file.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Step {
    pub path: Option<PathBuf>,
    pub pos: Pos,
    pub label: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RawDiag {
    #[serde(with = "stored::One::<Codes>")]
    pub code: Known,
    pub pos: Pos,
    pub message: String,
    /// The path a data flow takes from its source to the finding.
    pub flow: Vec<Step>,
    /// Further places the finding stands for, such as each entry a per-file count covers.
    pub related: Vec<Step>,
    #[serde(with = "stored::fix")]
    pub fix: Option<Fix>,
    /// The severity of this finding, which replaces the one its rule gives the module's series.
    pub severity: Option<Severity>,
}

impl RawDiag {
    pub fn new(code: &'static str, pos: Pos, message: impl Into<String>) -> Self {
        Self {
            code,
            pos,
            message: message.into(),
            flow: vec![],
            related: vec![],
            fix: None,
            severity: None,
        }
    }

    pub fn with_flow(mut self, flow: Vec<Step>) -> Self {
        self.flow = flow;
        self
    }

    pub fn with_related(mut self, related: Vec<Step>) -> Self {
        self.related = related;
        self
    }

    pub fn with_severity(mut self, severity: Option<Severity>) -> Self {
        self.severity = severity;
        self
    }
}

pub(crate) const BOM: char = '\u{feff}';

/// Byte offset to 1-based line and column, for parsers that only give offsets. A column counts
/// characters and leaves out a byte order mark that opens the file, as `Locator` does for Python.
pub struct Lines {
    starts: Vec<usize>,
    /// The offsets of the bytes that add no column, in order. A position searches them rather than
    /// its line, which a minified file makes as long as the file.
    silent: Vec<usize>,
}

impl Lines {
    pub fn new(text: &str) -> Self {
        let mut starts = vec![0];
        starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
        let mark = if text.starts_with(BOM) { BOM.len_utf8() } else { 0 };
        let silent = (0..mark).chain((mark..text.len()).filter(|&i| !text.is_char_boundary(i)));
        Self {
            starts,
            silent: silent.collect(),
        }
    }

    pub fn pos(&self, offset: usize) -> Pos {
        let line = self.starts.partition_point(|&s| s <= offset);
        let start = self.starts[line - 1];
        let silent_before = |at| self.silent.partition_point(|&s| s < at);
        Pos {
            line: line as u32,
            col: (offset - start + 1 - (silent_before(offset) - silent_before(start))) as u32,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelKind {
    Model,
    Transient,
    Abstract,
}

/// The value a field definition gives an attribute, as far as a literal tells it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OptionValue {
    Str(String),
    Bool(bool),
    /// A list of strings, or of tuples whose first item is a string, as selection values.
    Strs(Vec<String>),
    /// A tuple of the same, which Odoo before saas~18.1 does not take as a `selection` list, so a
    /// `selection_add` next to it fails.
    Tuple(Vec<String>),
    /// A dict with string keys; a value other than a string literal is none.
    Dict(Vec<(String, Option<String>)>),
    /// `None` or a zero number, which Python takes as false.
    Falsy,
    /// An expression whose value only a run tells.
    Other,
}

impl OptionValue {
    /// The values a literal list gives, or a literal tuple when `tuples`.
    pub fn listed(&self, tuples: bool) -> Option<&[String]> {
        match self {
            Self::Strs(values) => Some(values),
            Self::Tuple(values) if tuples => Some(values),
            _ => None,
        }
    }

    /// The truth Python gives the value, or None when only a run tells it.
    pub fn truth(&self) -> Option<bool> {
        match self {
            Self::Falsy => Some(false),
            Self::Bool(b) => Some(*b),
            Self::Str(s) => Some(!s.is_empty()),
            Self::Strs(v) | Self::Tuple(v) => Some(!v.is_empty()),
            Self::Dict(d) => Some(!d.is_empty()),
            Self::Other => None,
        }
    }
}

/// The table a Many2many keeps its rows in, as far as its call tells it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Rows {
    /// The literal `relation`.
    Relation(String),
    /// None given, so Odoo names the table after the tables of the model and this literal comodel.
    Comodel(String),
}

/// What the call of a field that may be a Many2many tells of its table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowsTable {
    pub table: Option<Rows>,
    /// The table may be one the scan cannot name: the `relation` is no literal or, without one, the
    /// comodel is no literal, the call unpacks `*args` or `**kwargs`, or the field class has its own
    /// `__init__`.
    pub unread: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FieldFact {
    pub name: String,
    /// Where the class body assigns the field to its name.
    pub name_pos: Pos,
    pub ftype: String,
    pub pos: Pos,
    pub comodel: Option<Spanned<String>>,
    pub inverse_name: Option<Spanned<String>>,
    pub related: Option<Spanned<String>>,
    /// Methods named by a string given to compute, inverse, search, selection or group_expand.
    pub methods: Vec<Spanned<String>>,
    /// Fields the literal `domain` of a relational field names on its comodel.
    pub domain: Vec<Spanned<String>>,
    /// The `domain` is a string rather than a list.
    pub domain_string: bool,
    /// Attributes given by keyword, or by position under the name the field type gives it.
    pub options: Vec<(String, Spanned<OptionValue>)>,
    /// The label of each value of literal `selection` and `selection_add` lists, none where only a
    /// run tells it.
    pub labels: Vec<Option<String>>,
    /// The values a literal `selection_add` gives as a one-item tuple or list, with no label.
    pub unlabelled: Vec<String>,
    /// The values a literal `selection_add` gives as a two-item tuple or list, the only entries
    /// whose label Odoo keeps before saas~17.2.
    pub paired: Vec<String>,
    /// The call unpacks `*args` or `**kwargs`, so it may set any attribute it does not name, passes
    /// a field of unread type arguments by position, which name no known attribute, or there is no
    /// call to read: a key of `_columns`.
    pub splat: bool,
    /// The call may set by keyword attributes it does not name: it unpacks `**kwargs`, its field
    /// class maps its arguments in its own `__init__`, or there is no call to read. The ORM's own
    /// constructors take no `store`, `related` or `compute` by position, so `*args` hides none.
    pub keywords_hidden: bool,
    /// The class the call names, then the scanned classes it derives from, the ORM type they prove
    /// and the ORM base of an ORM subclass among them, as `Binary` for `Image`; empty for a key of
    /// `_columns`. Odoo keeps or drops a definition's attributes by its class.
    pub lineage: Vec<String>,
    /// Where the field keeps its rows when it may be a Many2many; None otherwise and for a key of
    /// `_columns`.
    pub rows: Option<RowsTable>,
}

impl FieldFact {
    pub fn option(&self, name: &str) -> Option<&Spanned<OptionValue>> {
        self.options.iter().find(|(n, _)| n == name).map(|(_, v)| v)
    }

    /// The field is a Many2many, or its class name has two types and one of its classes is one.
    pub fn may_be_many2many(&self) -> bool {
        self.ftype == "Many2many" || (self.ftype == UNREAD_TYPE && self.lineage.iter().any(|c| c == "Many2many"))
    }

    /// Whether Odoo may store the field: a false `store` says no, and without one a `related` or
    /// `compute` that is true, beside no keyword the call may hide, makes it default to false.
    pub fn may_be_stored(&self) -> bool {
        let proven = |name| self.option(name).is_some_and(|o| o.value.truth() == Some(true));
        match self.option("store") {
            Some(store) => store.value.truth() != Some(false),
            None => self.keywords_hidden || !(proven("related") || proven("compute")),
        }
    }

    /// Whether Odoo surely stores the field: the call hides no keyword, and gives a true `store`, or
    /// none beside no `related` or `compute` that may be true.
    pub fn proven_stored(&self) -> bool {
        let unset = |name: &&str| self.option(name).is_none_or(|o| o.value.truth() == Some(false));
        match self.option("store") {
            _ if self.keywords_hidden => false,
            Some(store) => store.value.truth() == Some(true),
            None => ["related", "compute"].iter().all(unset),
        }
    }
}

/// The fields a literal domain names, and the model it filters.
#[derive(Debug, Serialize, Deserialize)]
pub struct DomainFact {
    pub model: String,
    pub fields: Vec<Spanned<String>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ClassFact {
    pub pos: Pos,
    /// The Python name of the class.
    pub class_name: String,
    /// `_name`, else the name Odoo gives the class in the module's series, from `_inherit` and the
    /// class name.
    pub model: String,
    /// The model is not among the class's `_inherit`, so the class defines it.
    pub new_model: bool,
    pub kind: ModelKind,
    /// The header gives `kind`: a base is an ORM model class or a model class of the file. A class
    /// without one has a fact only for its literal `_name` or `_inherit`, so its `self` need not be
    /// a recordset.
    pub on_model_base: bool,
    /// A base of the class is `CachedModel`, whose members the model gets beside those of
    /// `BaseModel`.
    pub cached: bool,
    pub inherit: Vec<Spanned<String>>,
    /// `_inherit` is neither `_name`, a string, nor a list or tuple of strings only, or the class is
    /// `unread`, so which models it lists, and in which order, is unknown. Also set below 10.0 and
    /// on an unknown series by a `_columns` that is no dict, or has a `**` or computed key, as its
    /// fields are as unknown.
    pub inherit_unknown: bool,
    /// Read from the tokens of a file that does not parse, so the model and `table` are known and
    /// nothing else.
    pub unread: bool,
    /// The last `_inherits` of the class body in dict order, then the `delegate=True` fields that
    /// repeat no entry: parent model to delegating field.
    pub inherits: Vec<(String, String)>,
    /// The entries of the last `_inherits` whose key and field are literals: parent model to
    /// delegating field, at the entry.
    pub delegations: Vec<(String, Spanned<String>)>,
    /// The last `_inherits` is not a dict, or has an entry that is not two string literals, so which
    /// fields it names is unknown.
    pub inherits_unknown: bool,
    /// A Many2one may delegate to a parent `inherits` lacks: its comodel or its `delegate` is not a
    /// literal, or a `**` may give `delegate`. Apart from `inherits_unknown`, which says the
    /// `_inherits` entries are unknown, as such a field still has no entry there.
    pub delegate_unknown: bool,
    /// What `delegate_unknown` says, from a `delegate` keyword alone: a bare `**` sets only that.
    pub delegate_named: bool,
    pub fields: Vec<FieldFact>,
    /// Methods the class defines, in its body or under an `if`, `for`, `while`, `match`, `try` or
    /// `with` block, the names it binds to a value that may be a method, as Python finds those as
    /// it finds a method, and, in its body, `_check_company_domain`, `_table_query` and
    /// `_table_sql` when it assigns them anything but a field.
    pub methods: Vec<String>,
    /// The `def`s directly in the class body, in order.
    pub defs: Vec<MethodDef>,
    /// Methods of the class decorated with `@api.private`.
    pub private_methods: Vec<String>,
    /// The bindings of `methods` that Python does not bind to the records, one entry per binding: a
    /// `def` decorated `@classmethod` or `@staticmethod`, and a name bound to a call of `partial`,
    /// `classmethod` or `staticmethod`.
    pub unbound_methods: Vec<String>,
    /// The undotted names given to `@api.onchange` and `@api.constrains`.
    pub paths: Vec<Spanned<String>>,
    /// The field paths each method decorated with `@api.depends` names, by method.
    pub depends: Vec<(String, Vec<Spanned<String>>)>,
    /// The fields `_order` sorts by and `_fold_name` names, which must exist on the model when Odoo
    /// reads them.
    pub order_fields: Vec<Spanned<String>>,
    /// The field `_parent_name` names. `_auto_init` reads it when the merged attributes of the module
    /// turn `_parent_store` on for a table without a `parent_path` column, so only data that loads
    /// before the module counts; otherwise the check resolves it against the module's data files too.
    pub parent_fields: Vec<Spanned<String>>,
    /// The fields `_rec_name` and `_active_name` name, which Odoo asserts as it sets up the model.
    pub setup_fields: Vec<Spanned<String>>,
    /// The field paths of `_rec_names_search`.
    pub rec_names_search: Vec<Spanned<String>>,
    /// Methods the class's methods call through `super()`, leaving out a call inside a `hasattr`
    /// test on that same `super()` and name, and `__getattr__` called from `__getattr__`.
    pub super_calls: Vec<Spanned<String>>,
    /// Methods called through `super()` in the methods of a class built on the type of the records,
    /// such as `class K(type(self))`, that a method of this class defines. Any class of the model
    /// answers them, this one included. Left out: a guarded call, a `__name` call, and
    /// `__getattr__` called from `__getattr__`.
    pub model_super_calls: Vec<Spanned<String>>,
    /// Methods of the class that call the method they override through `super()`.
    pub extended: Vec<String>,
    /// The base classes that are plain Python classes, whose methods only Python knows: any base
    /// but `Model`, `TransientModel`, `AbstractModel`, `CachedModel`, the `osv` aliases of the
    /// first three and the `BaseModel` the file imports from the ORM. Each is its bare name, or
    /// empty for a base a class of the file cannot be, such as `Layout()` or `mixins.Layout`.
    pub plain_bases: Vec<String>,
    /// Where the name each of `plain_bases` starts from is bound, in its order.
    pub plain_sources: Vec<BaseSource>,
    /// The sources of the `plain_bases` the scan does not read: all but the classes its file
    /// defines above it that can hold no field. Those still give the class methods, so they stay in
    /// `plain_bases`.
    pub opaque_bases: Vec<BaseSource>,
    /// The module body binds the class name to this class last, so an import of the name from the
    /// file gets it.
    pub importable: bool,
    /// The names the `plain_bases` the scan reads bind, a `__name` as Python renames it with the
    /// base's class name: see `private_name`.
    pub base_methods: Vec<String>,
    /// The value of `_table`, when the class sets it.
    pub table: Option<OptionValue>,
    /// The last binding of `_table` is one the scan does not read, in a block, unpacked, or by `+=`
    /// or `del`, so only a run tells whether `table` still holds.
    pub table_hidden: bool,
    /// Each top-level assignment of `_parent_store`, `_parent_name`, `_auto`, `_log_access`,
    /// `_register`, `_date_name` and `_defaults`, in body order.
    pub attrs: Vec<(String, Spanned<OptionValue>)>,
    /// Compute methods, at their name, with the fields of the class they compute and can leave
    /// unassigned on a record.
    pub unassigned_computes: Vec<(Spanned<String>, Vec<String>)>,
    /// The views `init()` creates with a literal `CREATE VIEW`.
    pub views: Vec<SqlView>,
    /// A method of the class creates a view whose whole name is `self._table`, the model's own.
    pub own_view: bool,
    /// The columns each literal definition of `_sql_constraints`, or of a call of `Constraint`,
    /// `Index` or `UniqueIndex` such as `models.Index(...)`, names, and each keyed definition that
    /// names none or cannot be read.
    pub definitions: Vec<Definition>,
}

/// Where the name a plain base of a class starts from is bound, by the last statement of the module
/// body that binds it before the class.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BaseSource {
    /// A class of the file, at its name, which the base names bare.
    Local(Pos),
    /// What an import names: the dotted path below the package `level` dots up from the file, or an
    /// absolute one for level 0, then the attributes the base reads off the bound name.
    Imported { level: u32, path: String },
    /// Anything else: an assignment, a function, a star import, a class below the module body.
    Unread,
}

/// A column a literal constraint or index definition names, or a keyed definition that names none
/// or cannot be read.
#[derive(Debug, Serialize, Deserialize)]
pub struct Definition {
    pub source: DefinitionSource,
    /// The name Odoo keys the definition by, so that a later one of that name on the model replaces
    /// it: the first item of the `_sql_constraints` entry, or the attribute. None when unread.
    pub key: Option<String>,
    /// Where the definition sits, which orders two of one class.
    pub at: Pos,
    /// None for a keyed definition naming no column, such as `CHECK (TRUE)`, or one the scan cannot
    /// read, such as a lambda or a `%` format; either still replaces a definition of its key.
    pub column: Option<Spanned<String>>,
}

/// A view a literal `CREATE VIEW` creates.
#[derive(Debug, Serialize, Deserialize)]
pub struct SqlView {
    /// The view's name, None for a placeholder such as `%s`.
    pub table: Option<String>,
    /// The names of its columns, None when the text does not spell each one.
    pub names: Option<Vec<String>>,
    pub pos: Pos,
}

/// Where a constraint or an index definition comes from, which decides the series Odoo reads it in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DefinitionSource {
    /// An entry of `_sql_constraints`, which Odoo reads before 19.0.
    SqlConstraints,
    /// A `Constraint`, `Index` or `UniqueIndex` attribute, such as `models.Index(...)`, from 19.0.
    TableObject,
}

impl ClassFact {
    /// A regular model class of unknown model, with nothing read from its body.
    pub fn new(pos: Pos, class_name: String) -> Self {
        Self {
            pos,
            class_name,
            model: String::new(),
            new_model: false,
            kind: ModelKind::Model,
            on_model_base: false,
            cached: false,
            inherit: vec![],
            inherit_unknown: false,
            unread: false,
            inherits: vec![],
            delegations: vec![],
            inherits_unknown: false,
            delegate_unknown: false,
            delegate_named: false,
            fields: vec![],
            methods: vec![],
            defs: vec![],
            private_methods: vec![],
            unbound_methods: vec![],
            paths: vec![],
            depends: vec![],
            order_fields: vec![],
            parent_fields: vec![],
            setup_fields: vec![],
            rec_names_search: vec![],
            super_calls: vec![],
            model_super_calls: vec![],
            extended: vec![],
            table: None,
            table_hidden: false,
            attrs: vec![],
            unassigned_computes: vec![],
            views: vec![],
            own_view: false,
            definitions: vec![],
            plain_bases: vec![],
            plain_sources: vec![],
            opaque_bases: vec![],
            importable: false,
            base_methods: vec![],
        }
    }

    /// The last assignment of attribute `name` in the class body, the one Python binds.
    pub fn attr(&self, name: &str) -> Option<&Spanned<OptionValue>> {
        self.attrs.iter().rev().find(|(n, _)| n == name).map(|(_, v)| v)
    }

    /// Whether Odoo adds the class to the registry. Odoo tests the truth of `_register` in the
    /// class's own body only, so a subclass that leaves it unset is registered; only `False`,
    /// `None` and zero count here as false.
    pub fn registered(&self) -> bool {
        !self
            .attr("_register")
            .is_some_and(|r| matches!(r.value, OptionValue::Bool(false) | OptionValue::Falsy))
    }

    /// Whether the class has a parent the scan cannot see, which may give it fields and methods: a
    /// plain Python base class, an `_inherit` element that is not a literal, or a `_columns` read no
    /// better than one.
    pub fn hidden_parents(&self) -> bool {
        !self.plain_bases.is_empty() || self.inherit_unknown
    }

    /// Whether a plain base the scan reads binds `name`, as a method of class `caller` writes it,
    /// which the class then has unless it binds the name itself.
    pub fn base_binds(&self, name: &str, caller: &str) -> bool {
        self.base_methods.contains(&private_name(name, caller))
    }

    /// Whether every binding of `name` on the class is in `unbound_methods`, None when neither the
    /// class nor a plain base the scan reads binds it. A base binding the class does not shadow
    /// counts as bound to the records, as only its name is indexed.
    pub fn unbound(&self, name: &str) -> Option<bool> {
        let bindings = self.methods.iter().filter(|m| *m == name).count();
        let unbound = self.unbound_methods.iter().filter(|m| *m == name).count();
        match bindings {
            0 => self.base_binds(name, &self.class_name).then_some(false),
            _ => Some(unbound == bindings),
        }
    }

    /// The signature `name` has on the class, when every binding of it is a `def` of the body. The
    /// last one wins, as Python binds each in turn; any other binding may hold any callable.
    pub fn signature(&self, name: &str) -> Option<&Signature> {
        let mut defs = self.defs.iter().filter(|d| d.name.value == name);
        let bindings = self.methods.iter().filter(|m| *m == name).count();
        if bindings == 0 || defs.clone().count() != bindings {
            return None;
        }
        defs.next_back()?.signature.as_ref()
    }
}

/// Whether Python renames `name` per class where a class body or method writes it: it starts
/// with `__` and does not end with `__`, unlike a dunder of the object protocol.
pub(crate) fn mangled(name: &str) -> bool {
    name.starts_with("__") && !name.ends_with("__")
}

/// The name Python compiles `name` to where class `class` writes it: a `__name` gets `_` and the
/// class name without its leading underscores in front, unless that leaves nothing.
pub(crate) fn private_name(name: &str, class: &str) -> String {
    match class.trim_start_matches('_') {
        stripped if mangled(name) && !stripped.is_empty() => format!("_{stripped}{name}"),
        _ => name.to_owned(),
    }
}

/// A `def` of a class body.
#[derive(Debug, Serialize, Deserialize)]
pub struct MethodDef {
    pub name: Spanned<String>,
    /// Each decorator dotted as written, a call by what it calls: `api.depends` for `@api.depends("x")`.
    pub decorators: Vec<String>,
    /// None when a decorator may change the arguments the method takes: any but those of `api`,
    /// `staticmethod`, `classmethod`, `override`, `ormcache` and `ormcache_context`.
    pub signature: Option<Signature>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Param {
    pub name: String,
    /// The default as the source spells it.
    pub default: Option<String>,
}

/// The parameters of a `def`, as a call through an instance fills them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signature {
    /// The parameter the instance or the class fills, none for a `staticmethod` or a `def` that takes
    /// nothing by position, whose `*args` then takes it.
    pub bound: Option<String>,
    /// The parameters a call can fill by position, after `bound`.
    pub positional: Vec<Param>,
    /// How many of `positional`, from the first, a call cannot fill by name.
    pub positional_only: usize,
    pub var_positional: Option<String>,
    pub keyword_only: Vec<Param>,
    pub var_keyword: Option<String>,
}

/// Why an override refuses a call its parent takes, by the parameter that makes it fail.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal<'s> {
    /// A positional the parent requires, which the override has no place for by position.
    Lost(&'s Param),
    /// A parameter the override requires, which no call of the parent's form passes.
    Required(&'s Param),
    /// A keyword-only parameter of the parent, which the override cannot take by name.
    Keyword(&'s Param),
}

impl Signature {
    /// Why a call that the parent takes, and that passes every parameter the parent requires,
    /// fails on this override. Dropped optional parameters, defaults made required and renamed
    /// positionals are left out: core overrides do all three where no caller passes them.
    pub fn refuses<'s>(&'s self, parent: &'s Signature) -> Option<Refusal<'s>> {
        self.lost(parent)
            .or_else(|| self.required(parent))
            .or_else(|| self.keyword(parent))
    }

    fn lost<'s>(&self, parent: &'s Signature) -> Option<Refusal<'s>> {
        if self.var_positional.is_some() {
            return None;
        }
        let mut past = parent.positional.iter().skip(self.positional.len());
        past.find(|p| p.default.is_none()).map(Refusal::Lost)
    }

    /// A parent's `*args` says its callers may pass more by position, and its `**kwargs` by name.
    /// A positional the parent takes by name alone comes in by name; a call that omits it is one
    /// for a default made required.
    fn required<'s>(&'s self, parent: &Signature) -> Option<Refusal<'s>> {
        let named = |p: &Param| parent.keyword_only.iter().any(|k| k.name == p.name);
        let past = self.positional.iter().enumerate().skip(parent.positional.len());
        let positional = past
            .filter(|_| parent.var_positional.is_none())
            .find(|(i, p)| p.default.is_none() && !(*i >= self.positional_only && named(p)))
            .map(|(_, p)| p);
        let keyword = || {
            let unknown = |p: &&Param| p.default.is_none() && !parent.takes_name(&p.name);
            self.keyword_only
                .iter()
                .filter(|_| parent.var_keyword.is_none())
                .find(unknown)
        };
        positional.or_else(keyword).map(Refusal::Required)
    }

    /// A renamed keyword-only parameter shows as one the override adds, next to the one it lacks.
    fn keyword<'s>(&self, parent: &'s Signature) -> Option<Refusal<'s>> {
        if self.var_keyword.is_some() {
            return None;
        }
        let adds = self.keyword_only.iter().any(|p| !parent.takes_name(&p.name));
        let lacked = |p: &&Param| (p.default.is_none() || adds) && !self.takes_name(&p.name);
        parent.keyword_only.iter().find(lacked).map(Refusal::Keyword)
    }

    /// Whether a call through an instance that passes `count` arguments by position, and none by
    /// name, fits the `def`: it has room for them, as `*args` or that many positional parameters,
    /// and every parameter they leave unfilled has a default.
    pub fn takes_positional(&self, count: usize) -> bool {
        let room = self.var_positional.is_some() || self.positional.len() >= count;
        let filled = |p: &Param| p.default.is_some();
        room && self.positional.iter().skip(count).all(filled) && self.keyword_only.iter().all(filled)
    }

    /// Whether a call can pass `name` by keyword to a parameter of its own, `**` aside.
    fn takes_name(&self, name: &str) -> bool {
        let by_position = self.positional.iter().skip(self.positional_only);
        by_position.chain(&self.keyword_only).any(|p| p.name == name)
    }

    /// The `def` line of `method` without the annotations, such as `_prepare(self, order, line=None)`.
    pub fn spelled(&self, method: &str) -> String {
        // A default may span lines, which a one-line message cannot hold.
        let param = |p: &Param| match &p.default {
            Some(d) => format!("{}={}", p.name, d.split_whitespace().collect::<Vec<_>>().join(" ")),
            None => p.name.clone(),
        };
        let mut parts: Vec<String> = self.bound.iter().cloned().collect();
        parts.extend(self.positional[..self.positional_only].iter().map(param));
        if self.positional_only > 0 {
            parts.push("/".to_owned());
        }
        parts.extend(self.positional[self.positional_only..].iter().map(param));
        match &self.var_positional {
            Some(name) => parts.push(format!("*{name}")),
            None if !self.keyword_only.is_empty() => parts.push("*".to_owned()),
            None => {}
        }
        parts.extend(self.keyword_only.iter().map(param));
        parts.extend(self.var_keyword.iter().map(|name| format!("**{name}")));
        format!("{method}({})", parts.join(", "))
    }
}

/// The methods a call can run: those of a model, or of the same Python class in the file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Receiver {
    Model(String),
    Class(String),
}

/// Whose rights a called method runs with, as the receiver of the call shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunsAs {
    /// Under `sudo()`, `with_user(SUPERUSER_ID)` or an environment built for the superuser, with
    /// no later call that leaves superuser mode.
    Superuser,
    /// On `self` or the records of calls on it, which keep the caller's environment, as
    /// `with_user()` for a user and `sudo(False)` do not.
    AsCaller,
    User,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallSite {
    pub receiver: Receiver,
    pub method: String,
    pub pos: Pos,
    pub runs_as: RunsAs,
}

/// Where a tainted value comes from within a function: a source, a parameter (by position, without
/// `self`), or what the call of that index in `FlowSummary::calls` returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlowOrigin {
    Source,
    Param(usize),
    /// A parameter of a public model method: a source when a client calls the method over RPC,
    /// and the caller's argument when Python code calls it.
    Rpc(usize),
    Return(usize),
}

impl FlowOrigin {
    /// Whether the user sets the value on entry to the function, so that a flow from it is a
    /// finding there.
    pub fn is_user(self) -> bool {
        matches!(self, Self::Source | Self::Rpc(_))
    }

    /// The parameter a caller's argument fills.
    pub fn param(self) -> Option<usize> {
        match self {
            Self::Param(i) | Self::Rpc(i) => Some(i),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArgSlot {
    Pos(usize),
    Name(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlowTarget {
    /// The call a rule reports, by the rule's code.
    Sink(#[serde(with = "stored::One::<Codes>")] Known),
    Arg(usize, ArgSlot),
    Return,
    /// `write()` or `create()` on the records of a model method, which run as superuser when the
    /// caller called the method under `sudo()`.
    SelfWrite,
    /// A call a rule reports, by the rule's code, only when the scanned modules grant public or
    /// portal users the right it needs, as a public attachment created with the user's rights.
    Granted(#[serde(with = "stored::One::<Codes>")] Known),
}

/// The OD7 codes a tainted value is harmless for, as bits by the number after `OD7`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Safe(u32);

impl Safe {
    pub fn of(codes: &[&str]) -> Self {
        Self(codes.iter().fold(0, |bits, code| bits | bit(code)))
    }

    pub fn has(self, code: &str) -> bool {
        self.0 & bit(code) != 0
    }

    pub fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub fn intersect(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

fn bit(code: &str) -> u32 {
    code.strip_prefix("OD7")
        .and_then(|n| n.parse::<u32>().ok())
        .and_then(|n| 1u32.checked_shl(n))
        .unwrap_or(0)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FlowEdge {
    pub origin: FlowOrigin,
    pub target: FlowTarget,
    /// The user still picks the keys of the value at the target, if they picked those of the origin.
    pub keys: bool,
    /// The value is harmless at the target for these codes, whatever it is at the origin.
    pub safe: Safe,
    /// The value is a file of the uploads picked by a field the code names.
    pub upload: bool,
    /// The value at the target is the `name` of the origin's, so a picked file's field.
    pub named: bool,
    /// The value at the target is the origin's own, copied but not derived, on every path.
    pub own: bool,
    /// The origin, each local in between, and for a sink the call that receives the value.
    pub steps: Vec<Spanned<String>>,
}

/// How data moves through one function, for the flows that cross into the methods it calls.
#[derive(Debug, Serialize, Deserialize)]
pub struct FlowSummary {
    /// What `self` is in the function: a model, or a Python class of the file.
    pub owner: Option<Receiver>,
    pub method: String,
    /// Parameter names in order, without `self`.
    pub params: Vec<String>,
    pub calls: Vec<CallSite>,
    pub edges: Vec<FlowEdge>,
    /// The function is a route whose every `@route` asks for `auth="user"`, so the public user
    /// never runs it.
    pub signed_in: bool,
}

/// An attribute an import-time statement sets on what the file imports from `odoo`.
#[derive(Debug, Serialize, Deserialize)]
pub struct ImportPatch {
    pub pos: Pos,
    /// The object as written, `name...` when an item or a call breaks the chain.
    pub object: String,
    /// `...` when the code computes it.
    pub attr: String,
    /// The object's dotted path from `odoo`, such as `odoo.addons.sale.models.sale_order.SaleOrder`.
    pub path: String,
}

/// A `table.column` or `alias.column` reference of a literal query, on the table the query binds.
#[derive(Debug, Serialize, Deserialize)]
pub struct SqlColumn {
    pub table: String,
    pub column: String,
    /// The reference as written.
    pub text: String,
    pub pos: Pos,
    /// The query runs in a method Odoo calls as it sets up the table of a model class, ahead of
    /// its module's data: `init()`, `_auto_init()`, `_init_column()` or an `init_storage` method
    /// as the series reads them, or a method of the class one of those calls.
    pub before_data: bool,
    /// The module-level function holding the query, also when a function nested in it does, which
    /// a module's `pre_init_hook` may name.
    pub function: Option<String>,
}

/// A class that is no model and has a base, so it may be a field class: Odoo takes any instance of
/// a subclass of `fields.Field` as a field of the class that holds it.
#[derive(Debug, Serialize, Deserialize)]
pub struct FieldClass {
    pub name: String,
    /// The field type a base of the ORM's `fields` proves.
    pub ftype: Option<String>,
    /// The last name of each other base, which only the scope of a module that calls it can resolve.
    pub bases: Vec<String>,
    /// The body binds `__init__`, which replaces the ORM's reading of the call's positions.
    pub own_init: bool,
}

/// What a route's own decorator gives one key of its routing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum RouteKey<T> {
    /// Left to the route it overrides, or to Odoo's default.
    #[default]
    Absent,
    Given(T),
    /// Given as an expression the scan does not read.
    Unknown,
}

/// A method's own `@route`, which Odoo merges with those of the methods it overrides.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RouteDef {
    pub method: String,
    /// The `def`'s name.
    pub pos: Pos,
    pub urls: RouteKey<Vec<String>>,
    /// The literal methods listed, none for `methods=None`, which lets every method through.
    pub methods: RouteKey<Option<Vec<String>>>,
    pub kind: RouteKey<String>,
    pub auth: RouteKey<String>,
    pub csrf: RouteKey<bool>,
}

/// A base of a class that is no model, as the file's imports name it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ClassBase {
    /// `odoo.http.Controller`, from 20.0 `odoo.http.routing_map.Controller`, which makes the class a
    /// controller of its own and gives no route.
    Root,
    /// `object`, which gives no route and makes no controller.
    Object,
    /// The dotted path of a class an import from `odoo.addons` names.
    Addon(String),
    /// The class the file defines above that the name is bound to, by its place among the
    /// file's controllers.
    Local(usize),
    /// Any other, whose routes the scan does not read.
    Unread,
}

/// A class at the top of a file that is no model and has a base, so it may be a controller.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ControllerFact {
    pub name: String,
    /// The class name.
    pub pos: Pos,
    /// Where the class starts, which tells apart two classes of one name: Odoo registers both.
    pub start: TextSize,
    pub bases: Vec<ClassBase>,
    pub routes: Vec<RouteDef>,
    /// The methods the class keeps with no decorator, at their `def`'s name.
    pub plain: Vec<Spanned<String>>,
}

/// The imports of a Python file, which decide the files Odoo runs once it imports the module.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FileImports {
    /// Every import statement, those in a function or a class included, as any may run.
    pub list: Vec<ImportFact>,
    pub exports: Exports,
    /// The file imports a module whose name it computes, or loads one by its path, so it may run
    /// any file.
    pub dynamic: bool,
    /// The names the file binds at import, which `from` it can import besides its submodules; none
    /// when it may bind names the scan cannot list.
    pub defines: Option<Vec<String>>,
}

/// An import statement, or a call of `import_module()` or `__import__()` on a literal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportFact {
    /// The module after `from`, else the statement or the call.
    pub pos: Pos,
    /// The number of leading dots, 0 for an absolute import.
    pub level: u32,
    /// The module after `from`, none for `from . import x` and for a plain `import`.
    pub module: Option<String>,
    /// The names after `import`: dotted modules for a plain `import`, `*` for a star import.
    pub names: Vec<Spanned<String>>,
    pub from: bool,
    /// In a function, which runs it only when called.
    pub deferred: bool,
    /// Under `if TYPE_CHECKING:`, which never runs it, while a `try` with the same `guard` does.
    pub typing: bool,
    pub guard: ImportGuard,
}

/// Which failures of an import change nothing, ordered from none to any, so the innermost of
/// nested guards counts only where it catches more.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ImportGuard {
    #[default]
    Unguarded,
    /// Only `ModuleNotFoundError` is caught, which a missing module raises but a name missing from
    /// a module that exists does not.
    MissingModule,
    /// In a `try` catching `ImportError` or under a `suppress()` that may, or anywhere under
    /// `if TYPE_CHECKING:`, which never runs, a function defined there included.
    Any,
}

/// The `__all__` of a file, which decides the submodules a star import of its package runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Exports {
    #[default]
    Absent,
    /// Every name the list may hold, each a string literal.
    Literal(Vec<String>),
    /// Any other form, which may name any submodule.
    Unread,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct PyFacts {
    pub classes: Vec<ClassFact>,
    pub field_classes: Vec<FieldClass>,
    /// The last name of each call a class attribute holds where the class counted it as a method:
    /// it declares a field instead when its module's scope holds a field class of that name.
    pub attr_calls: Vec<String>,
    pub controllers: Vec<ControllerFact>,
    /// A route of the file sits in a class whose bases the whole scan may hold, so its routing
    /// merges with that of the routes it overrides.
    pub inherits_routes: bool,
    /// Models and their ids are built at runtime: a class names its model with an expression, or
    /// with a non-string literal that tests false and that the series does not replace. In a module
    /// of unknown series, a class is named apart before and from saas~18.1, or is on a proven Odoo
    /// base and on a model class of its file, a class of it that binds `_name` or `_inherit`, or a
    /// class of it that derives from such a class, with no `_name` and no `_inherit` or an empty one.
    /// A file that does not parse also counts when it holds a `_name` or an `_inherit` its tokens do
    /// not spell.
    pub dynamic_models: bool,
    /// The literal start of each name the file's classes may give a model at runtime, empty when
    /// the expression shows none, which fits every name.
    pub built_model_starts: Vec<String>,
    /// The whole name of each reading a class of unknown series does not take, which fits that name
    /// alone.
    pub built_model_names: Vec<String>,
    /// Literal model names in `env['x']` outside code that runs once a runtime test of a model, field
    /// or module has passed.
    pub env_models: Vec<Spanned<String>>,
    /// Literal domains given to `search()` and the like on `self` or `env['x']`.
    pub domains: Vec<DomainFact>,
    /// XML ids named by `env.ref()` outside code that runs once a runtime test has passed.
    pub xml_refs: Vec<XmlRef>,
    /// XML ids named by `env.ref()` in such code, which may come from modules that are not installed.
    pub guarded_refs: Vec<GuardedRef>,
    /// Groups named by `has_group()` and the `groups` of fields, which may come from modules
    /// that are not installed.
    pub group_refs: Vec<XmlRef>,
    /// The literal tour names a test starts or waits for with `start_tour()` or `browser_js()`.
    pub tour_names: Vec<Spanned<String>>,
    /// Base names of `.xml` and `.csv` files named in string literals, which Python code may load.
    pub file_mentions: Vec<String>,
    /// The `.xml` and `.csv` files the code names as `<module>/<path>`, whole in one literal or
    /// over the consecutive literal arguments of a call, which it may load from another module.
    pub path_mentions: Vec<String>,
    /// Functions whose parameters or calls carry data a caller or callee may have from a user.
    pub flows: Vec<FlowSummary>,
    /// The qualified columns of the queries `SQL()` spells out, and of those an Odoo cursor runs.
    pub sql_columns: Vec<SqlColumn>,
    /// The table and the column each literal `ALTER TABLE ... ADD COLUMN` or `create_column()`
    /// adds by hand, as modules do for a field Odoo does not store.
    pub added_columns: Vec<(String, String)>,
    /// The names of the views `CREATE VIEW` queries create, wherever they run, when the literal
    /// head of the query spells them.
    pub created_views: Vec<String>,
    /// A `CREATE VIEW` outside the `init()` or `_auto_init()` of a class names its view at runtime
    /// with something other than `self._table` whole in a model class, so it may create any view.
    pub creates_any_view: bool,
    pub diags: Vec<RawDiag>,
    /// The edit the OD107 fixes of `diags` make to drop the `api` import, which `lib.rs` takes out
    /// of them when another file may import `api` from this one.
    pub api_import_removal: Option<Edit>,
    /// The OD125 and OD126 fixes of `diags` that rename a method the file does not bind, each as
    /// the old name and an edit of the fix: `lib.rs` drops the fix when another file of the scan
    /// binds that name, as a call on a receiver of unknown model may reach it there.
    #[serde(with = "stored::Firsts::<Methods>")]
    pub method_renames: Vec<(Known, Edit)>,
    /// Every method name an OD125 or OD126 fix may rename that the file binds, in a class body or
    /// as an attribute, whether or not the file holds such a fix: `lib.rs` checks the
    /// `method_renames` of the other files against it.
    #[serde(with = "stored::List::<Methods>")]
    pub renamed_definitions: Vec<Known>,
    /// Where the file stops parsing as Python 3, in a module of a series on Python 2 where it parses
    /// once its Python 2 forms are read: such a file gets a notice instead of OD000.
    pub python2: Option<Pos>,
    /// OD121 on the rollbacks of `ir.http._handle_exception()`, Odoo's hook for a failed request
    /// only before 16.0, which the series of the module decides.
    pub legacy_hook_rollbacks: Vec<RawDiag>,
    /// OD717 on a public attachment created with the rights of a user who sent its content, which
    /// `checks.rs` keeps when the scanned modules grant portal or public users create on it, each
    /// with whether the function is a route only signed-in users reach.
    pub granted_attachments: Vec<(bool, RawDiag)>,
    /// OD120 on each name an `ormcache` key reads that the method does not bind, keyed by the name:
    /// `checks.rs` drops those that Odoo's cache module defines in the module's series.
    pub cache_key_names: Vec<(String, RawDiag)>,
    /// OD109 in a class with no ORM base or fact, keyed by the imported sources of its plain bases:
    /// `checks.rs` keeps those where the index resolves one to a model class.
    pub imported_base_shortcuts: Vec<(Vec<BaseSource>, RawDiag)>,
    /// What OD123 reports, whose advice depends on whether the index knows the object as a model
    /// class.
    pub import_patches: Vec<ImportPatch>,
    /// What the file binds to `migrate`, which `checks.rs` judges in an upgrade script.
    pub migrate: Migrate,
    /// None when the file does not parse.
    pub imports: Option<FileImports>,
    /// The messages Odoo's export may take from the file's `_()` and `_lt()` calls.
    pub messages: Vec<Message>,
    /// The file was read for `messages`: it decodes and parses, and its module does not run on
    /// Python 2.
    pub extracted: bool,
}

/// A message of a module's `i18n/<module>.pot` template.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateEntry {
    pub msgid: String,
    /// The line of `msgid`.
    pub line: u32,
    /// Each reference of the `#:` comments, such as `code:addons/sale/models/sale_order.py:0`.
    pub references: Vec<String>,
    /// The text of each `#.` comment, such as `odoo-python`.
    pub comments: Vec<String>,
    /// A `.py` file of the module a reference names exists but was not read, being under
    /// `static/`, in a nested module, ignored by git or not UTF-8, so its messages are not known.
    pub unread: bool,
}

/// A message the export of a module's template may take from a `_()` or `_lt()` call, or from a
/// parenthesis one of Odoo's extractors reads as such a call.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub text: String,
    /// The name of the call, or the parenthesis.
    pub pos: Pos,
    /// Given to `_lt()`.
    pub lazy: bool,
    /// Every extractor takes it: a call whose first argument is plain strings alone.
    pub certain: bool,
}

/// What a Python file binds to `migrate` at import, which Odoo requires of an upgrade script and
/// calls with the cursor and the installed version (18.0 `odoo/modules/migration.py:221-255`).
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Migrate {
    /// The file is not a stage script, does not parse, or binds `migrate` as Odoo takes it or in
    /// a way the scan does not judge.
    #[default]
    Unread,
    /// Nothing binds `migrate`.
    Missing,
    /// A `def` whose parameters Odoo refuses, at its start, with the parameters as
    /// `Signature::spelled` gives them: names and defaults, no annotations.
    Refused { pos: Pos, params: String },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct XmlDef {
    pub id: String,
    pub model: Option<String>,
    pub pos: Pos,
    /// A `<template>` or `<asset>`, whose model is another one in a `theme_` module.
    pub themed: bool,
    /// The id is given to an existing record, which a `<record>` with that id may then update.
    pub assigned: bool,
    /// The `/id` cell of a nested CSV column, which names a record of the field's comodel: one that
    /// has the id, else one the import creates.
    pub nested: bool,
    /// A `<record>` or `<template>` whose `forcecreate` is false. No other tag reads the attribute.
    pub no_create: bool,
    /// The fields a tag that stands for a record writes from what it spells out, short of those it
    /// writes by default and of the groups it links. Empty for a `<record>` and a CSV row, whose
    /// fields `RecordWrite` holds.
    pub spelled: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct XmlRef {
    pub id: String,
    pub pos: Pos,
}

/// The modules and models one way through a guard names.
pub type Way = Vec<Subject>;

/// What a passed guard shows installed: for each way it may have passed, what that way names, or
/// `None` when it names nothing the scan reads, so that it may prove the module of any id. It
/// always holds at least one way.
pub type Proven = Option<Vec<Way>>;

/// What a runtime test shows installed once it has passed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Subject {
    Module(String),
    /// A model, there once a module that introduces it is installed.
    Model(String),
}

/// An `env.ref()` behind the runtime tests in reach of it.
#[derive(Debug, Serialize, Deserialize)]
pub struct GuardedRef {
    pub xml_ref: XmlRef,
    /// For each way through those tests, what every test names on it, or `None` when one names
    /// nothing the scan reads, so that it may prove the module of any id.
    pub proven: Proven,
}

/// A `<field>` in a view arch. `path` holds the x2many fields whose subviews enclose it.
#[derive(Debug, Serialize, Deserialize)]
pub struct ArchField {
    pub path: Vec<String>,
    pub pos: Pos,
    /// Whether the arch around the field lets Odoo take it as editable, which with an editable
    /// Python field makes Odoo check its string domain. An enclosing field of a subview is not
    /// read. None when a spec places it, as only the tree tells.
    pub edits: Option<bool>,
}

/// Fields a literal domain or `group_by` in an arch names, on the model of the arch position `path`
/// (the x2many fields whose subviews enclose it, as in `ArchField`).
#[derive(Debug, Serialize, Deserialize)]
pub struct ArchDomain {
    pub path: Vec<String>,
    pub fields: Vec<Spanned<String>>,
    /// Odoo looks the fields up as it validates the view. It never does for a `filter_domain`, which
    /// waits for a search.
    pub validated: bool,
}

/// An arch element as an inheriting view locates it: its tag and its `name`, `id` or `t-call`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ArchElement {
    pub tag: String,
    pub attr: String,
    pub value: String,
}

/// A `<button type="object">` in a view arch, which calls `method` on the model of the arch position
/// `path` (the x2many fields whose subviews enclose it, as in `ArchField`).
#[derive(Debug, Serialize, Deserialize)]
pub struct ArchButton {
    pub path: Vec<String>,
    pub method: Spanned<String>,
    /// The element the spec around the button locates, when its position in the parent arch tells
    /// the button's: the spec adds no path segment, or only the locator of a field.
    pub anchor: Option<ArchAnchor>,
}

/// The element a spec places its content against, located by one name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ArchAnchor {
    pub element: ArchElement,
    /// When set, Odoo takes the first element of that name in document order. When not, the spec
    /// matches more than the name, so it may take any of them.
    pub first: bool,
    /// How many elements of that name the spec's own content adds to the view. They land where the
    /// anchor already is, so they cannot move it.
    pub own: usize,
}

/// An expression of a view modifier, or the text an `<attribute>` spec gives one, at its arch
/// position `path` (the x2many fields whose subviews enclose it, as in `ArchField`).
#[derive(Debug, Serialize, Deserialize)]
pub struct ArchModifier {
    pub path: Vec<String>,
    /// The subviews its own arch shows around it, innermost last: those the arch opens and those an
    /// xpath names on its way in.
    pub subviews: Vec<ArchSubview>,
    #[serde(with = "stored::One::<Modifiers>")]
    pub attr: Known,
    pub value: Spanned<String>,
    /// The element an `add` joins this value to, unless the spec locates none or a `remove` may
    /// empty what it joins.
    pub joins: Option<ArchElement>,
    /// The value is an `add`, which Odoo joins to the value it finds.
    pub added: bool,
    /// The separator an `add` is joined by below saas~17.3, when the join may run a name of the
    /// value it finds into one of `value`: any but `and` or `or` with blanks on both sides.
    pub glue: Option<String>,
    /// Where the spec of an inheriting arch that holds it starts, as `ArchSubview::spec`.
    pub spec: Option<Pos>,
    /// The ids the data loader rewrites in the arch field holding it, and so in its value.
    pub arch_ids: Vec<String>,
}

/// An element an arch adds, by each name that locates it, with each modifier it gives a non-empty
/// value and that value.
#[derive(Debug, Serialize, Deserialize)]
pub struct ArchValued {
    /// The tag's arch position: the x2many fields whose subviews enclose it, as in `ArchField`,
    /// without the tag's own name.
    pub path: Vec<String>,
    pub elements: Vec<ArchElement>,
    #[serde(with = "stored::Firsts::<Modifiers>")]
    pub attrs: Vec<(Known, String)>,
}

/// A modifier an `<attribute>` spec may leave empty, on the element the spec names. A spec that names
/// none may reach any element.
#[derive(Debug, Serialize, Deserialize)]
pub struct ArchEmptied {
    #[serde(with = "stored::One::<Modifiers>")]
    pub attr: Known,
    pub target: Option<ArchElement>,
}

/// A name an `<attribute>` spec gives the element it locates, which a later spec of the tree may
/// locate it by. A spec that locates no element by name gives it to the first element its xpath
/// finds, which may hold no name the tree knows.
#[derive(Debug, Serialize, Deserialize)]
pub struct ArchGivenName {
    pub target: Option<ArchElement>,
    /// The new name, with the tag the spec locates.
    pub name: ArchElement,
}

/// A subview at its arch position: opened inline, on a `<groupby>` or inside a field a spec locates,
/// which keeps the locator in its `path`, or only named by an xpath, whose arch lacks its content.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArchSubview {
    pub path: Vec<String>,
    pub tag: String,
    /// The fields it loads without showing them in a `<field>`, each with the calendar attribute
    /// that names it, None for a `<filter>`.
    #[serde(with = "stored::Seconds::<CalendarAttrs>")]
    pub attribute_fields: Vec<(String, Option<Known>)>,
    /// The calendar attributes a spec's `<attribute>` children set outright, whatever the value,
    /// so the field the old value named no longer loads.
    #[serde(with = "stored::List::<CalendarAttrs>")]
    pub overwrites: Vec<Known>,
    /// Where the spec of an inheriting arch that adds it starts, telling apart the view's specs.
    pub spec: Option<Pos>,
    /// Put beside a subview an xpath locates, so `path` lacks the steps above the located field
    /// when that field sits in another subview.
    pub beside_located: bool,
    /// Put in place of the subview an xpath locates, so a replace of that tag leaves it.
    pub replacing: bool,
}

/// A widget an arch names, which the web client looks up in a registry by its name.
#[derive(Debug, Serialize, Deserialize)]
pub struct ArchWidget {
    pub name: Spanned<String>,
    /// A `<widget>`'s `name`, rather than a `<field>`'s `widget` or the text an `<attribute
    /// name="widget">` spec sets.
    pub view: bool,
    /// Whether the widget lands in a `div.oe_chatter`.
    pub in_chatter: bool,
}

/// OD325 on one `t-esc` of an arch.
#[derive(Debug, Serialize, Deserialize)]
pub struct Escape {
    /// Worded and fixed as a QWeb view needs it.
    pub diag: RawDiag,
    /// Whether the nearest view tag around it, a subview's or the root's, holds templates. None
    /// when only the root's type tells, as under an xpath or in a gantt.
    pub templated: Option<bool>,
}

/// A `kanban-box` template of an arch, which OD326 reports where the kanban has no `card`.
#[derive(Debug, Serialize, Deserialize)]
pub struct KanbanBox {
    pub pos: Pos,
    pub place: BoxPlace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BoxPlace {
    /// In a `<kanban>` the arch opens, which has no `card`.
    Own,
    /// In a spec that replaces the parent's `card`, or what holds it.
    ForCard,
    /// Elsewhere in a kanban of the parent, which may have a `card`.
    Joins,
}

/// A `div.oe_chatter` of an arch, which OD327 reports in a form.
#[derive(Debug, Serialize, Deserialize)]
pub struct Chatter {
    pub pos: Pos,
    /// The tag of the view the arch puts it in. None when only the type of the tree tells.
    pub drawn_in: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ViewFact {
    pub id: Option<String>,
    pub model: Option<Spanned<String>>,
    pub inherit: Option<String>,
    pub fields: Vec<ArchField>,
    /// The view's arch was read from its elements, so `elements` is complete.
    pub has_arch: bool,
    /// The record writes its arch in a form the scan does not read: to `arch_base`, by `search`,
    /// `ref`, `eval`, a file or text rather than elements, or in a cell of an `ir.ui.view` CSV, so
    /// the view may add elements `elements` lacks. A record writing no arch adds none.
    pub arch_unread: bool,
    /// Elements the arch adds, which views extending it can locate.
    pub elements: Vec<ArchElement>,
    /// The elements the arch's own tags add, with their modifiers.
    pub valued: Vec<ArchValued>,
    /// What the arch's `<attribute>` specs may leave empty.
    pub emptied: Vec<ArchEmptied>,
    /// The names the arch's `<attribute>` specs give the elements they locate.
    pub given_names: Vec<ArchGivenName>,
    /// Elements the arch's specs must find in the parent views.
    pub locators: Vec<Spanned<ArchElement>>,
    pub domains: Vec<ArchDomain>,
    pub buttons: Vec<ArchButton>,
    pub modifiers: Vec<ArchModifier>,
    /// OD315 on each `<attribute>` spec of a modifier whose `add` or `remove` Odoo refuses for its
    /// separator, reported only where the view's modifiers are checked.
    pub separators: Vec<RawDiag>,
    pub subviews: Vec<ArchSubview>,
    /// The fields each spec landing on a calendar makes it load and the attributes it overwrites,
    /// at the spec's path. They open no subview, so `subviews` leaves them out.
    pub extended: Vec<ArchSubview>,
    /// The subviews an xpath on a field's direct child replaces outright, by the field's path and
    /// the tag it names.
    pub replaced: Vec<ArchSubview>,
    /// The widgets the arch adds or its specs set, not those its specs locate by.
    pub widgets: Vec<ArchWidget>,
    /// Literal targets of `t-call`, in the arch or set by an `<attribute>` spec.
    pub calls: Vec<Spanned<String>>,
    /// Each `t-esc` the arch gives an element, which a spec only locates, reported only when the
    /// tree turns out to be QWeb or of a type Odoo validates.
    pub escapes: Vec<Escape>,
    /// Each `t-raw` the arch gives an element, which OD307 words by the view's type and series.
    pub raws: Vec<Pos>,
    /// A spec locates by `t-esc` or an xpath names it, so renaming the parent's would lose its
    /// target. Or an `<attribute>` sets `t-esc` or `t-field`, which the renamed `t-out` would hide,
    /// or sets `t-out` other than to plain text: an `add` would join the renamed value, and a
    /// `remove` or empty text may delete it.
    pub escape_specs: bool,
    /// OD306 on each `<tree>` of the arch, reported whatever the tree, whose fix the tree may forbid.
    pub renamed: Vec<RawDiag>,
    /// An xpath names `tree`, so renaming a `<tree>` of the tree would lose its target.
    pub tree_paths: bool,
    /// A spec is a `<tree>`, which finds the parent's `<tree>` by its tag.
    pub tree_specs: bool,
    /// The arch adds a `<tree>`, rather than locating one.
    pub tree_elements: bool,
    /// Each `kanban-box` template the arch adds, but those whose own `<kanban>` has a `card`.
    pub boxes: Vec<KanbanBox>,
    /// Whether the arch gives a template the name `card`. False when it only replaces the parent's
    /// `card`, or what holds it, by something else. None when it does neither.
    pub card: Option<bool>,
    /// Each `div` the arch adds with the class `oe_chatter`, or gives that class.
    pub chatters: Vec<Chatter>,
    /// The view's type, as its `type` field or the root of its arch says. A root that Odoo does not
    /// take as a type, such as an inherited view's `<xpath>`, says nothing.
    pub kind: Option<String>,
    /// What the record's `type` field writes, trimmed, apart from the arch's root, None when empty or
    /// only a run can tell. Odoo keeps a written type over the one a parent or the root would give.
    pub written_type: Option<String>,
    /// Whether the view can be the default of its model and type, which only a `primary` one is.
    /// None when only a run can tell.
    pub primary: Option<bool>,
    /// The record writes `mode`. An update writing neither `mode` nor `inherit_id` keeps the stored
    /// mode, so `primary` only says what a new record gets; `Index::view_types` folds the records.
    pub writes_mode: bool,
    /// The record writes `inherit_id`, a falsy one included, which Odoo reads to set the mode.
    pub writes_parent: bool,
    /// `inherit_id` holds a parent `inherit` does not read, such as a `search` or a CSV cell naming
    /// it by name or database id, so what the view takes from it, such as its type, is unknown.
    pub unread_parent: bool,
    /// The `model` field gives its model in a form only a run can tell, such as a `ref`, so `model`
    /// is None though the view may have one.
    pub model_unread: bool,
    /// What a `<template>` adds to the bundle its root names, where a template is one: its scripts
    /// as files and its literal `t-call` as an `include`, placed as its specs place them.
    pub assets: Vec<AssetEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RecordFact {
    pub model: Spanned<String>,
    pub fields: Vec<Spanned<String>>,
    pub nested: Vec<NestedColumn>,
    pub csv: bool,
}

/// A CSV column such as `line_ids/name`, which goes through a field of the model to one of its
/// records.
#[derive(Debug, Serialize, Deserialize)]
pub struct NestedColumn {
    /// The field each step names, without a last `id` or `.id`.
    pub path: Vec<String>,
    /// The column as the header spells it.
    pub column: String,
    pub pos: Pos,
    /// How many of the first steps of `path` lead to a cell some row fills, in any column.
    pub filled: usize,
}

/// What one `<field>` or CSV cell writes, as far as its text tells without a run.
#[derive(Debug, Serialize, Deserialize)]
pub enum WrittenValue {
    /// XML ids of records of the field's comodel.
    Ids(Vec<Spanned<String>>),
    Text(Spanned<String>),
    /// The name of the `ir.model` a `search` finds.
    Model(Spanned<String>),
    Opaque,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FieldWrite {
    pub name: String,
    pub value: WrittenValue,
    /// It adds to what the field holds rather than replacing it: x2many commands that keep the
    /// other rows, or records nested in the field.
    pub incremental: bool,
    /// The CSV column the value comes from.
    pub cell: Option<CsvCell>,
    /// The properties the value sets if the field is a `Properties` one: none for a false value.
    /// None when it does not read as a value of such a field.
    pub properties: Option<Vec<String>>,
    /// Whether the `eval` of an XML field clears an x2many, `Maybe` when the value is no `eval`.
    pub clears_rows: RowsClear,
}

/// A CSV column, with what the rows of one record give it: the row that opens the record and those
/// that continue it.
#[derive(Debug, Serialize, Deserialize)]
pub struct CsvCell {
    /// The field each step of the column names, without a last `id` or `.id`.
    pub path: Vec<String>,
    /// The column ends with that `id` or `.id`.
    pub by_id: bool,
    /// A cell holds a value.
    pub filled: bool,
    /// The records the cells name, when `by_id`.
    pub ids: Vec<String>,
}

/// The record whose `<field>` encloses another, or writes it by an x2many command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Enclosing {
    pub model: String,
    pub field: String,
    pub id: Option<String>,
    /// The name an `ir.model` record gives the model it creates.
    pub named: Option<String>,
}

/// One write of a data file to a record: a `<record>` or a CSV row.
#[derive(Debug, Serialize, Deserialize)]
pub struct RecordWrite {
    pub id: Option<String>,
    pub model: String,
    pub pos: Pos,
    /// The value each field ends on: the last `<field>` of a name replaces those before.
    pub fields: Vec<FieldWrite>,
    pub nested_in: Option<Enclosing>,
    pub csv: bool,
    /// The fields a `default_*` key names in the `context` of the record or of the roots around it.
    pub context_defaults: Vec<String>,
    /// A `uid` or a `context` of the same elements may make it load as another user or for another
    /// company than the superuser and its own.
    pub other_env: bool,
    /// The root it sits in sets `auto_sequence`.
    pub auto_sequence: bool,
    /// `forcecreate` is false, so the author expects the record to exist, or a CSV row continues the
    /// record above it.
    pub no_create: bool,
}

/// The operations an access row or a record rule applies to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Perms {
    pub read: bool,
    pub write: bool,
    pub create: bool,
    pub unlink: bool,
}

impl Perms {
    /// Whether it allows more than read.
    pub fn writes(self) -> bool {
        self.write || self.create || self.unlink
    }
}

/// A row that grants access: a row of `ir.access` with no group restricts instead.
#[derive(Debug, Serialize, Deserialize)]
pub struct AccessRow {
    pub id: Option<String>,
    /// An `ir.model` XML id, or a model name when `by_name`: a plain `model_id` CSV column, which
    /// `ir.access` takes as the name and the name search of `ir.model` matches on every series.
    pub model: String,
    pub by_name: bool,
    pub pos: Pos,
    /// The XML id of the group, as the row's module spells it, `Some("")` for a database id.
    pub group: Option<String>,
    /// What a CSV row gives its group once `active` is read. A `<record>` grants nothing here.
    pub grants: Perms,
    /// A CSV row with no group gives every user a permission other than read.
    pub global_write: bool,
    /// The public or portal group a CSV row gives a permission other than read.
    pub public_write: Option<String>,
    /// A row of `ir.model.access`, not of `ir.access`.
    pub model_access: bool,
    /// The trimmed domain of an `ir.access` CSV row, None when the cell is absent or blank: Odoo
    /// grants the operation only on the records it holds.
    pub domain: Option<String>,
}

/// A `<function>` of a data file, which Odoo calls when it loads the file.
#[derive(Debug, Serialize, Deserialize)]
pub struct FunctionCall {
    pub model: String,
    pub method: Spanned<String>,
}

/// One write to an `ir.default`: a record, a CSV row or a call of `set()`.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct DefaultFact {
    pub id: Option<String>,
    pub pos: Pos,
    pub field: Many2oneValue,
    /// The model, None when only a run tells it, and the field a `search` finds or a `set()` takes,
    /// with an unread `field`.
    pub names: Option<(Option<String>, String)>,
    /// Whether the `json_value` it gives holds nothing, as `null` and `false` do, None without one.
    pub empty: Option<bool>,
    pub user: Many2oneValue,
    pub company: Many2oneValue,
    /// Whether it gives a `condition`, false for one only a run tells, None without a write.
    pub conditional: Option<bool>,
}

/// A `<delete>`: the record its `id` names, and with a `search` any record of its model.
#[derive(Debug, Serialize, Deserialize)]
pub struct DeleteFact {
    pub model: String,
    pub id: Option<String>,
    pub search: bool,
}

/// What one element writes to a field of a window action or a record rule. A write that is no
/// literal still replaces what an earlier one gave, so it differs from no write at all.
#[derive(Debug, Default, Serialize, Deserialize)]
pub enum ActionValue {
    #[default]
    Unset,
    Literal(Spanned<String>),
    Opaque,
}

impl ActionValue {
    /// Whether the element writes the field, even a value only a run tells.
    pub fn is_given(&self) -> bool {
        !matches!(self, ActionValue::Unset)
    }

    /// Whether the value is a literal that passes `test`, None without a write.
    fn literal_passes(&self, test: impl FnOnce(&str) -> bool) -> Option<bool> {
        match self {
            ActionValue::Unset => None,
            ActionValue::Literal(text) => Some(test(&text.value)),
            ActionValue::Opaque => Some(false),
        }
    }
}

/// What one write gives a many2one. `Cleared` replaces the record an earlier write gave, which
/// `Unset` leaves.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum Many2oneValue {
    #[default]
    Unset,
    Cleared,
    /// An XML id, which the module of the write resolves.
    Ref(String),
    /// A record only a run tells.
    Unread,
}

/// One write to a window action: a `<record>`, an `<act_window>`, or a row of its `view_ids` in a
/// `<record>` of its own, whose `id` here is that of the action.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ActionFact {
    pub id: Option<String>,
    pub model: ActionValue,
    pub view_mode: ActionValue,
    pub view_id: Many2oneValue,
    /// The types of the `<kind>_view_ref` keys of the `context` it writes, None without a write.
    pub context_kinds: Option<Vec<String>>,
    /// The types its rows of `view_ids` name a view for.
    pub view_kinds: Vec<String>,
    /// A row of `view_ids` names a view without saying the type, or an `eval` may hide such a row.
    pub view_of_any_kind: bool,
    /// The XML id of the `ir.actions.act_window.view` record of a row.
    pub row: Option<String>,
    /// The XML ids of the rows of other records its `view_ids` moves here or removes.
    pub takes_rows: Vec<String>,
    /// The XML ids of the rows of other records its `view_ids` updates in place.
    pub updates_rows: Vec<String>,
    /// The types of its rows of `view_ids` that name no view, so take none from `view_id`.
    pub bare_kinds: Vec<String>,
    /// Whether its `view_ids` drops every row the action holds before it.
    pub clears_rows: RowsClear,
}

/// Whether a write of an x2many, such as the `view_ids` of an action, drops every row before it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum RowsClear {
    /// It keeps them on every series.
    #[default]
    Kept,
    /// A clear or a set before any create or link, which drops them on every series.
    Listed,
    /// A false value other than a list, which Odoo reads as a clear from saas~12.5 alone.
    Falsy,
    /// A value that may drop them on some series or once a run tells what it holds.
    Maybe,
}

impl ActionFact {
    /// Whether a row names a view of `kind`.
    pub fn row_names_view(&self, kind: &str) -> bool {
        self.view_of_any_kind || self.view_kinds.iter().any(|k| k == kind)
    }
}

/// What one write gives a boolean field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Flag {
    #[default]
    Unset,
    Set(bool),
    Opaque,
}

/// What one write gives the groups of a rule: `groups` of an `ir.rule`, `group_id` of an `ir.access`.
#[derive(Debug, Serialize, Deserialize)]
pub struct RuleGroups {
    /// The XML ids it adds, as the write's module spells them.
    pub added: Vec<String>,
    /// The groups written before stay.
    pub keeps: bool,
    /// Only a run tells which groups stay.
    pub opaque: bool,
}

impl Default for RuleGroups {
    /// What a write that leaves the field alone gives.
    fn default() -> Self {
        Self {
            added: vec![],
            keeps: true,
            opaque: false,
        }
    }
}

/// One write to an `ir.rule`, or to an `ir.access` with a domain, by a `<record>` or a CSV row.
#[derive(Debug, Serialize, Deserialize)]
pub struct RuleFact {
    pub id: Option<String>,
    /// The record or the row.
    pub pos: Pos,
    /// A write to an `ir.access`, not to an `ir.rule`.
    pub access: bool,
    /// What it gives `model_id`: an `ir.model` XML id, or a model name when `by_name`.
    pub model: ActionValue,
    pub by_name: bool,
    /// An empty field or CSV cell, or an `eval` of `False`, `None` or `''`, is an empty literal,
    /// which `ir.rule` reads as no domain. The text `False` stays `Literal("False")` and a blank
    /// text is `Opaque`, as Odoo stores both as written and its domain check refuses them.
    pub domain: ActionValue,
    /// The field paths `domain` names, which a domain only a run can read leaves empty.
    pub fields: Vec<Spanned<String>>,
    /// What it gives `active`, where a value only a run tells counts as false.
    pub active: Option<bool>,
    pub groups: RuleGroups,
    /// What it gives read, write, create and unlink: the `perm_*` of an `ir.rule`, the letters of
    /// the `operation` of an `ir.access`.
    pub perms: [Flag; 4],
}

/// One write to an `ir.actions.server` or an `ir.cron`, by a `<record>`.
#[derive(Debug, Serialize, Deserialize)]
pub struct ServerFact {
    pub id: Option<String>,
    pub cron: bool,
    /// What it gives `model_id`: an `ir.model` XML id, or a model name when `by_name`.
    pub model: ActionValue,
    pub by_name: bool,
    /// The XML id of the action it gives `parent_id`, or nests it under through `child_ids`. Unset
    /// too when it writes False, as `create` then keeps the child's own model.
    pub parent: ActionValue,
    /// What it gives `state`.
    pub state: ActionValue,
    /// It gives `code` a value, which replaces the last one even when no call can be read from it.
    pub writes_code: bool,
    /// Why `compile()` refuses the code, which says nothing of the `state` or the series.
    pub refused: Option<Spanned<String>>,
    /// The methods the code calls on the records of `model_id`.
    pub calls: Vec<Spanned<String>>,
}

impl ServerFact {
    /// Whether the `state` it gives runs the code, None without one.
    pub fn runs_code(&self) -> Option<bool> {
        self.state.literal_passes(|state| state == "code")
    }
}

/// What every `report_type` that renders a QWeb template starts with.
const QWEB_REPORT: &str = "qweb-";

/// One write to an `ir.actions.report`, by a `<record>` or a `<report>` tag.
#[derive(Debug, Serialize, Deserialize)]
pub struct ReportFact {
    pub id: Option<String>,
    /// It comes from a `<report>` tag, which only some series read.
    pub tag: bool,
    /// What it gives `report_name`, where a name no scan can look up is opaque.
    pub template: ActionValue,
    /// What it gives `report_type`.
    pub report_type: ActionValue,
    /// It gives `print_report_name` a value, which replaces the last one even when it is empty.
    pub writes_file_name: bool,
    /// Why Odoo refuses what it gives `print_report_name`.
    pub refused: Option<Spanned<String>>,
}

impl ReportFact {
    /// Whether the `report_type` it gives renders QWeb, None without one.
    pub fn renders_qweb(&self) -> Option<bool> {
        self.report_type.literal_passes(|text| text.starts_with(QWEB_REPORT))
    }
}

/// Facts from an XML or CSV data file.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct DataFacts {
    /// The file is Odoo data (an `<odoo>` document or a CSV), not an asset template.
    pub is_data: bool,
    pub defs: Vec<XmlDef>,
    pub refs: Vec<XmlRef>,
    pub views: Vec<ViewFact>,
    /// The `key` of each view or page, a name `t-call` finds apart from the XML id.
    pub view_keys: Vec<String>,
    pub records: Vec<RecordFact>,
    pub writes: Vec<RecordWrite>,
    /// The `ir.model.fields` records the `field_id` of an `ir.model` creates or updates by command,
    /// with an unread `name` for those only a run tells. Apart from `writes`, whose values OD321
    /// and OD322 check.
    pub field_rows: Vec<RecordWrite>,
    /// Domains and `group_by` fields of window actions, on their `res_model`.
    pub action_domains: Vec<DomainFact>,
    pub actions: Vec<ActionFact>,
    pub access: Vec<AccessRow>,
    pub rules: Vec<RuleFact>,
    pub servers: Vec<ServerFact>,
    pub reports: Vec<ReportFact>,
    pub functions: Vec<FunctionCall>,
    pub defaults: Vec<DefaultFact>,
    pub deletes: Vec<DeleteFact>,
    pub diags: Vec<RawDiag>,
    /// The file does not decode or parse, or Odoo refuses it, so these facts say nothing of what
    /// it holds.
    pub unreadable: bool,
}

impl DataFacts {
    /// Drops every fix, for a file whose text is not its bytes: an offset into the decoded text,
    /// as in Latin-1 above 127, would land elsewhere in the file.
    pub fn drop_fixes(&mut self) {
        let views = self.views.iter_mut();
        let held = views.flat_map(|v| {
            let escapes = v.escapes.iter_mut().map(|e| &mut e.diag);
            escapes.chain(&mut v.renamed)
        });
        for diag in self.diags.iter_mut().chain(held) {
            diag.fix = None;
        }
    }
}

/// What `@odoo-module` says about a JS file where Odoo's pattern finds it: on the first non-blank
/// line, which opens a comment, the tag coming anywhere later on that line. Before saas~17.2 the tag
/// may also start a later line that only whitespace separates from the first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Annotation {
    #[default]
    None,
    /// `@odoo-module`: an ES module from saas~14.3 on, when unannotated files are scripts up to
    /// saas~17.1.
    Module,
    /// `@odoo-module ignore`, from saas~17.2: never an ES module, such as a library under `static/src`.
    Ignore,
}

/// `@odoo-module` and what follows it, under one series' reading of Odoo's pattern.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ModuleTag {
    pub annotation: Annotation,
    pub alias: Option<JsAlias>,
}

/// `@odoo-module alias=<name>`, a second module name Odoo registers for the file, as written: which
/// part of it a series reads is `JsAlias::registered`'s call.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsAlias {
    pub name: String,
    /// The value of `default=` right after the name.
    pub default: Option<String>,
}

/// A name a JS file imports, or re-exports, from another module.
#[derive(Debug, Serialize, Deserialize)]
pub struct JsName {
    pub specifier: String,
    /// The exported name asked for; `default` for a default import.
    pub name: Spanned<String>,
    /// The binding an import creates; none for `export { x } from`.
    pub local: Option<String>,
}

/// What a class extends.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Heritage {
    None,
    Name(String),
    /// `owl.X`, a class of the global the Owl library sets.
    Owl(String),
    /// An expression, such as a mixin call, whose class only runs tell.
    Other,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct JsClass {
    pub name: String,
    pub extends: Heritage,
    /// Instance methods, accessors and fields.
    pub members: Vec<String>,
    /// The Owl template a literal `static template` or `Class.template = "..."` names.
    pub template: Option<Spanned<String>>,
    /// The `this.trigger()` calls of its instance methods, accessors and fields, at `trigger`.
    pub triggers: Vec<Pos>,
    /// Its `static props`, or a literal `Class.props = ...` of the file; None leaves its parent's.
    pub props: Option<JsProps>,
    /// Its `static components`, or a literal `Class.components = ...` of the file.
    pub components: Option<Vec<ComponentItem>>,
}

/// A literal `static props`: a list of names, or an object whose keys name the props.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsProps {
    pub list: bool,
    pub items: Vec<PropItem>,
}

/// What a `static props` holds, in source order.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PropItem {
    /// A prop, or `*` for any. Required unless listed as `x?`, or given an object whose `optional`
    /// is not a literal `false` or that holds a spread.
    Prop { name: String, required: bool },
    /// `...X.props`, or `...super.props` as `super`.
    Spread(String),
    /// A whole value `X.props`, or `super.props` as `super`: the class shares X's object.
    Alias(String),
    /// A value, key or spread only a run tells.
    Open,
}

/// What a `static components` holds, in source order.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ComponentItem {
    /// A key and the binding its value names; None for a value that is not a name.
    Entry {
        key: String,
        binding: Option<String>,
    },
    /// `...X.components`, or `...super.components` as `super`.
    Spread(String),
    /// A whole value `X.components`, or `super.components` as `super`: the class shares X's object.
    Alias(String),
    Open,
}

/// The static members of a component that Owl reads to render its children.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Static {
    Props,
    Components,
}

/// A change to the `props` or `components` of a class, other than a literal assignment: the class
/// `binding` names, or the one reached from it through the keys of `through`.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaticWrite {
    pub binding: String,
    /// The `components` keys that lead from the class `binding` names to the class written, as
    /// `Y` in `X.components.Y.props.z = 1`.
    pub through: Vec<String>,
    pub member: Static,
    /// The write changes the object the member holds, which a subclass without its own shares
    /// with the class that declares it, rather than the member itself.
    pub inner: bool,
    /// The write reaches into an object a key of the member holds, as `X.props.title.optional = 1`
    /// does, which a shallow copy `{ ...X.props }` shares with X.
    pub deep: bool,
}

/// `patch(Target.prototype, { ... })`, or `patch(Target.prototype, "name", { ... })` when `named`.
#[derive(Debug, Serialize, Deserialize)]
pub struct JsPatch {
    pub target: String,
    pub members: Vec<String>,
    /// Methods the patch calls through `super`, or through `this._super` when it is named.
    pub supers: Vec<Spanned<String>>,
    /// The extension comes third, after the patch's name, as before 17.0.
    pub named: bool,
}

/// A call of the `orm` service, `x._rpc({...})` or `rpc.query({...})` with a literal model or
/// method, such as `this.orm.call("x", "m", ...)`.
#[derive(Debug, Serialize, Deserialize)]
pub struct OrmCall {
    /// The model when it is a literal; a call naming a private method fails whatever the model.
    pub model: Option<Spanned<String>>,
    /// The method `call` or the object's `method` names; the other service methods map to methods
    /// every model has.
    pub method: Option<Spanned<String>>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct JsFacts {
    /// The tag as Odoo reads it from saas~17.2; `JsFacts::annotation` and `JsFacts::alias` pick
    /// a series' reading.
    pub tag: ModuleTag,
    /// The tag as Odoo reads it before saas~17.2.
    pub early_tag: ModuleTag,
    /// Every module specifier the file imports or re-exports from, at its first use.
    pub specifiers: Vec<Spanned<String>>,
    pub names: Vec<JsName>,
    /// Names the file exports itself or re-exports, `default` among them.
    pub exports: Vec<String>,
    /// Exported names of the file's own bindings, with the binding.
    pub export_locals: Vec<(String, String)>,
    /// `export { imported as exported } from "specifier"`, as (exported, specifier, imported).
    pub reexports: Vec<(String, String, String)>,
    /// Specifiers of `export * from`, whose names the file exports too.
    pub star_exports: Vec<String>,
    /// The top-level `odoo.define()` calls, by which a hand-written file registers modules.
    pub defines: Vec<JsDefine>,
    pub classes: Vec<JsClass>,
    /// `const { A, B: c } = owl` anywhere in the file, as (binding, name of the Owl export).
    pub owl_bindings: Vec<(String, String)>,
    pub patches: Vec<JsPatch>,
    /// Bindings whose `props` or `components` the file changes other than by a literal assignment:
    /// assigning, deleting or calling their members, `Object.assign` or `patch` on them, or
    /// `patch(X, { props })`.
    pub static_writes: Vec<StaticWrite>,
    pub orm_calls: Vec<OrmCall>,
    /// The literal view kinds the file gives `view_registry.add`.
    pub view_kinds: Vec<String>,
    /// The literal keys the file adds to registry categories, as (category, key).
    pub registrations: Vec<(String, String)>,
    /// The categories the file adds a key to that only a run tells.
    pub open_categories: Vec<String>,
    /// The literal keys the file gives `useService()`.
    pub services: Vec<Spanned<String>>,
    /// The services the file tests for with `"key" in env.services`, as code that runs without them
    /// does.
    pub service_probes: Vec<String>,
    /// Findings of the file alone, which `checks.rs` reports only for a script a page loads.
    pub diags: Vec<RawDiag>,
    pub syntax_error: Option<Spanned<String>>,
}

/// An `odoo.define()` call.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsDefine {
    /// The name it registers; without one Odoo makes one up.
    pub name: Option<String>,
    /// What it waits for: the strings of its list, or else the `require("x")` calls of its factory.
    pub deps: Vec<Spanned<String>>,
    /// A list precedes the factory, so the calls of the factory are no dependencies.
    pub listed: bool,
}

/// A template of a bundle's XML file, the child of its root element.
#[derive(Debug, Serialize, Deserialize)]
pub struct OwlTemplate {
    /// The name it registers; none for an extension, which modifies its parent in place.
    pub name: Option<String>,
    pub inherit: Option<Spanned<String>>,
    /// The elements it adds and the elements its specs locate, as in a view arch.
    pub arch: ViewFact,
    /// The component tags of its body, or of its specs' content when it inherits.
    pub components: Vec<ComponentTag>,
    /// A spec sets attributes, which may give a component a prop.
    pub sets_attributes: bool,
}

/// An element Owl renders as a child component: a tag that does not start lowercase.
#[derive(Debug, Serialize, Deserialize)]
pub struct ComponentTag {
    pub name: Spanned<String>,
    /// The props its attributes not starting `t-` pass when they have no suffix or one Owl accepts,
    /// `bind`, `translate` or `alike`, each name cut at the first dot, where Owl reads the suffix.
    pub props: Vec<Spanned<String>>,
    /// The props of attributes with another suffix, for which Owl refuses the template.
    pub rejected: Vec<String>,
    /// `t-props` passes props only a run tells.
    pub spread: bool,
    /// It has children, which Owl passes as the `slots` prop.
    pub content: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct TemplateFacts {
    pub templates: Vec<OwlTemplate>,
    /// The file is not UTF-8 or does not parse, so these facts say nothing of what it holds. A
    /// blank file is not marked, as it holds no template.
    pub unreadable: bool,
}

/// A translation catalog yields findings alone: nothing in it is indexed.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct PoFacts {
    pub diags: Vec<RawDiag>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_column_counts_characters_and_no_byte_order_mark() {
        let text = "\u{feff}\u{e9}a\r\n\u{1f600}\u{feff}b\r\n\r\nc";
        let lines = Lines::new(text);
        let at = |what: &str| {
            let pos = lines.pos(text.find(what).unwrap());
            (pos.line, pos.col)
        };
        assert_eq!(at("\u{feff}"), (1, 1));
        assert_eq!(at("\u{e9}"), (1, 1));
        assert_eq!(at("a"), (1, 2));
        assert_eq!(at("\r\n"), (1, 3));
        assert_eq!(at("\u{1f600}"), (2, 1));
        // A mark anywhere but at the start of the file is a character of its line.
        assert_eq!(at("b"), (2, 3));
        assert_eq!(at("c"), (4, 1));
        let end = lines.pos(text.len());
        assert_eq!((end.line, end.col), (4, 2));
    }

    #[test]
    fn a_column_is_the_one_python_findings_count() {
        for text in [
            "",
            "a\n",
            "\u{feff}",
            "\u{feff}\u{e9}\r\n\u{1f600}x\n",
            "\u{e9}\u{feff}x\n\n\u{1f600}",
        ] {
            let (lines, locator) = (Lines::new(text), crate::python::Locator::new(text));
            for at in (0..=text.len()).filter(|&at| text.is_char_boundary(at)) {
                let python = locator.pos(TextSize::try_from(at).unwrap());
                assert_eq!(lines.pos(at), python, "{text:?} at {at}");
            }
        }
    }

    fn sig(def: &str) -> Signature {
        let src = format!(
            "from odoo import models\n\n\nclass X(models.Model):\n    _inherit = 'x'\n\n    {def}:\n        pass\n"
        );
        let mut facts = crate::python::analyze(&src, None);
        facts.classes.remove(0).defs.remove(0).signature.unwrap()
    }

    /// The refusal of `child` against `parent`, as its kind and the parameter's name.
    fn refusal(child: &str, parent: &str) -> Option<(&'static str, String)> {
        let (child, parent) = (sig(child), sig(parent));
        child.refuses(&parent).map(|r| match r {
            Refusal::Lost(p) => ("lost", p.name.clone()),
            Refusal::Required(p) => ("required", p.name.clone()),
            Refusal::Keyword(p) => ("keyword", p.name.clone()),
        })
    }

    fn lost(p: &str) -> Option<(&'static str, String)> {
        Some(("lost", p.to_owned()))
    }

    fn required(p: &str) -> Option<(&'static str, String)> {
        Some(("required", p.to_owned()))
    }

    fn keyword(p: &str) -> Option<(&'static str, String)> {
        Some(("keyword", p.to_owned()))
    }

    #[test]
    fn a_required_positional_the_override_has_no_place_for_is_lost() {
        assert_eq!(refusal("def f(self, a)", "def f(self, a, b)"), lost("b"));
        assert_eq!(refusal("def f(self, a, *, b)", "def f(self, a, b)"), lost("b"));
        assert_eq!(refusal("def f(self, a, **kw)", "def f(self, a, b)"), lost("b"));
        assert_eq!(refusal("def f(self, a, *args)", "def f(self, a, b)"), None);
        assert_eq!(refusal("def f(self, a)", "def f(self, a, b=None)"), None);
    }

    #[test]
    fn a_parameter_the_override_requires_and_the_parent_lacks_is_required() {
        assert_eq!(refusal("def f(self, a, b)", "def f(self, a)"), required("b"));
        assert_eq!(refusal("def f(self, *, b)", "def f(self)"), required("b"));
        assert_eq!(refusal("def f(self, a, b)", "def f(self, a, **kw)"), required("b"));
        assert_eq!(refusal("def f(self, a, b)", "def f(self, a, *args)"), None);
        assert_eq!(refusal("def f(self, *, b)", "def f(self, **kw)"), None);
        assert_eq!(refusal("def f(self, a, b=None)", "def f(self, a)"), None);
        // A positional the parent requires by name still comes in by name, unless only by position.
        assert_eq!(refusal("def f(self, a, b)", "def f(self, a, *, b)"), None);
        assert_eq!(refusal("def f(self, a, b, /)", "def f(self, a, *, b)"), required("b"));
        assert_eq!(refusal("def f(self, a, b)", "def f(self, a, *, b=None)"), None);
        // A default made required is left out.
        assert_eq!(refusal("def f(self, a, b)", "def f(self, a, b=None)"), None);
        assert_eq!(refusal("def f(self, *, b)", "def f(self, *, b=None)"), None);
    }

    #[test]
    fn a_keyword_the_override_cannot_take_by_name_is_refused_when_required_or_renamed() {
        assert_eq!(refusal("def f(self)", "def f(self, *, k)"), keyword("k"));
        assert_eq!(
            refusal("def f(self, *, s=None)", "def f(self, *, k=None)"),
            keyword("k")
        );
        assert_eq!(refusal("def f(self, k=None, /)", "def f(self, *, k)"), keyword("k"));
        assert_eq!(refusal("def f(self, k)", "def f(self, *, k)"), None);
        assert_eq!(refusal("def f(self)", "def f(self, *, k=None)"), None);
        assert_eq!(refusal("def f(self, **kw)", "def f(self, *, k)"), None);
    }

    #[test]
    fn a_positional_call_fills_what_has_a_place_and_leaves_only_defaults() {
        let takes = |def: &str, count: usize| sig(def).takes_positional(count);
        assert!(takes("def f(self)", 0));
        assert!(takes("def f(self, a=None, *, k=None)", 0));
        assert!(takes("def f(self, operator, value)", 2));
        assert!(takes("def f(self, *args)", 2));
        assert!(takes("def f(self, operator, *args)", 2));
        assert!(!takes("def f(self, html)", 0));
        assert!(!takes("def f(self, html)", 2));
        assert!(!takes("def f(self, *, k)", 0));
        assert!(!takes("def f(self, a, b, c)", 2));
    }

    #[test]
    fn positional_only_parameters_count_by_position() {
        assert_eq!(refusal("def f(self, a, /)", "def f(self, a, b, /)"), lost("b"));
        assert_eq!(refusal("def f(self, x, y, /)", "def f(self, a, b)"), None);
    }

    #[test]
    fn varargs_on_either_side_accept_everything() {
        assert_eq!(refusal("def f(self, *args, **kwargs)", "def f(self, a, *, k)"), None);
        assert_eq!(
            refusal("def f(self, a, *, k=None)", "def f(self, *args, **kwargs)"),
            None
        );
        assert_eq!(refusal("def f(self, a)", "def f(self, *args, **kwargs)"), None);
    }

    #[test]
    fn a_default_spelled_over_lines_fits_on_one() {
        let parent = sig("def f(self, a, b=(\n        1,\n        2,\n    ))");
        assert_eq!(parent.spelled("f"), "f(self, a, b=( 1, 2, ))");
    }

    #[test]
    fn a_staticmethod_compares_without_the_bound_parameter() {
        assert_eq!(refusal("@staticmethod\n    def f(a, b)", "def f(self, a, b)"), None);
        assert_eq!(refusal("@staticmethod\n    def f(a)", "def f(self, a, b)"), lost("b"));
    }

    #[test]
    fn mangles_only_a_name_with_two_leading_underscores_and_no_trailing_pair() {
        assert!(mangled("__x_"));
        for name in ["__call__", "__", "_x"] {
            assert!(!mangled(name), "{name}");
        }
    }

    #[test]
    fn a_private_name_takes_the_class_name_without_its_leading_underscores() {
        assert_eq!(private_name("__x", "_Steps"), "_Steps__x");
        assert_eq!(private_name("__x", "__"), "__x");
        assert_eq!(private_name("__call__", "Steps"), "__call__");
        assert_eq!(private_name("_Steps__x", "Other"), "_Steps__x");
    }
}
