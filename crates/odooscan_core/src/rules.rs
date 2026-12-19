use serde::{Deserialize, Serialize};

use crate::series::{self, Series};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Category {
    Correctness,
    Security,
    Deprecation,
    Quality,
    Performance,
}

/// What a finding asks of a port to another series, in the order an upgrade summary lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Removed,
    Deprecated,
    Upstream,
    Other,
}

impl Kind {
    pub const ALL: [Self; 4] = [Self::Removed, Self::Deprecated, Self::Upstream, Self::Other];

    pub fn label(self) -> &'static str {
        match self {
            Self::Removed => "removed API",
            Self::Deprecated => "deprecated API",
            Self::Upstream => "missing upstream",
            Self::Other => "other",
        }
    }
}

/// Index rules whose finding means the scope lacks what the code names (on a port, what the target
/// core dropped, renamed or reshaped): a model, field, column, method, id, template, element,
/// selection value, component prop, widget, client action, service, tour, module, Python package or
/// file, or imported name; an override or hook that no longer fits its parent; an inherited or
/// related field of another type; a required field or prop left unset; or a script a page lacks.
const UPSTREAM: &[&str] = &[
    "OD201", "OD202", "OD203", "OD204", "OD205", "OD206", "OD207", "OD210", "OD211", "OD212", "OD224", "OD227",
    "OD229", "OD230", "OD301", "OD302", "OD304", "OD309", "OD310", "OD311", "OD312", "OD314", "OD316", "OD320",
    "OD322", "OD324", "OD329", "OD330", "OD331", "OD332", "OD503", "OD518", "OD519", "OD601", "OD602", "OD603",
    "OD604", "OD605", "OD606", "OD608", "OD614", "OD615", "OD616",
];

/// Rules some of whose findings carry a rewrite that `--fix` applies, each listed in the table of
/// `docs/fixing.md`.
const FIXABLE: &[&str] = &["OD107", "OD108", "OD109", "OD125", "OD126", "OD306", "OD325"];

/// The rule on the suppressions themselves, which `suppress.rs` raises.
pub const UNUSED_SUPPRESSION: &str = "OD001";

/// Rules that read one file, or one folder of catalogs, and nothing of the index, of the field
/// classes of other modules or of the routes a controller inherits: where they report nothing,
/// nothing is there, whatever the scan lacks. A rule left out costs a missed OD001; one added
/// wrongly costs a false one.
const ALONE: &[&str] = &[
    "OD101", "OD102", "OD103", "OD105", "OD106", "OD107", "OD113", "OD117", "OD118", "OD119", "OD121", "OD131",
    "OD132", "OD133", "OD134", "OD135", "OD136", "OD137", "OD138", "OD139", "OD140", "OD507", "OD508", "OD802",
    "OD803",
];

/// Rules of `ALONE` without a series range that keep a finding back while the series is unknown:
/// OD121 in `ir.http._handle_exception()`, OD508 on the `OPL-1` license, and OD134 to OD139 on the
/// `self` of a class that gives no `_name` but extends a model class of its file, which only some
/// series name. OD105 and OD119 read the methods of such a class whatever its name.
const ALONE_BY_SERIES: &[&str] = &["OD121", "OD134", "OD135", "OD136", "OD137", "OD138", "OD139", "OD508"];

/// Info-level security rules are hotspots: code to review, not a confirmed flaw.
pub struct Rule {
    pub code: &'static str,
    pub name: &'static str,
    pub category: Category,
    pub severity: Severity,
    /// Series range the rule applies to; `None` applies to every series.
    pub series: Option<&'static str>,
    /// Rules that need the whole dependency graph are skipped when `base` is not indexed.
    pub needs_index: bool,
    pub summary: &'static str,
    /// The rule's page in `docs/rules/`, embedded so that `oscn explain` and SARIF print the page
    /// the site shows; `oscn explain` and SARIF `help.markdown` make its links absolute.
    pub doc: &'static str,
}

/// Rules that say less than another rule reporting at the same position, as (code, by).
/// A flow from a known source is the finding a pattern match on the same call only suspects.
/// An id missing from `web` because it became a bundle is missing for the reason OD328 gives.
/// A module that depends on itself is the shortest cycle, which OD510 names as such.
pub const SUPERSEDED: &[(&str, &str)] = &[
    ("OD101", "OD701"),
    ("OD301", "OD328"),
    ("OD302", "OD328"),
    ("OD504", "OD510"),
];

/// Severities that replace a rule's own from some series on, as (code, series range, severity).
/// From saas~19.4 base loads `ir.access.csv` (20.0 `odoo/addons/base/__manifest__.py:81`), where a
/// row with no group restricts every user (20.0 `odoo/addons/base/models/ir_access.py:128-131`), so
/// a model meant for the superuser alone has no row that grants. From saas~18.3, Odoo refuses a
/// model whose `_inherits` field is not required with ondelete 'cascade' or 'restrict'. From
/// saas~16.4, a `check_company` field gets the domain its comodel's `_check_company_domain` gives,
/// which by default names a `company_id` the comodel may lack. saas~19.1 drops `t-raw` from QWeb's
/// directives (20.0 `odoo/addons/base/models/ir_qweb.py:1752`), so the server renders nothing for
/// it. From saas~18.1 a kanban arch without a `card` template fails in the browser (20.0
/// `addons/web/static/src/views/card/card_arch_parser.js:48-51`). From saas~15.3 Odoo serves an
/// override that drops `@route()` as if it had kept it.
const SEVERITY_BY_SERIES: &[(&str, &str, Severity)] = &[
    ("OD401", ">=saas~19.4", Severity::Info),
    ("OD232", ">=saas~15.3", Severity::Info),
    ("OD307", ">=saas~19.1", Severity::Error),
    ("OD326", ">=saas~18.1", Severity::Error),
    ("OD218", ">=saas~18.3", Severity::Error),
    ("OD222", ">=saas~16.4", Severity::Error),
];

/// Severities a single finding may carry over its rule's, as (code, series range, severity,
/// condition), the condition worded as the rule's page words it. From saas~12.5 a `check_company`
/// field with no domain, or a false one, gets one on its comodel's `company_id` (commit
/// `504b5fe5a961`), which a comodel without that field cannot evaluate. saas~16.1 refuses a view
/// whose arch holds a `t-raw`, unless its type is QWeb (commit `7fd5cec72b3c`).
const SEVERITY_BY_FINDING: &[(&str, &str, Severity, &str)] = &[
    ("OD222", ">=saas~12.5", Severity::Error, "with no domain or a false one"),
    ("OD307", ">=saas~16.1", Severity::Error, "in a view that is not QWeb"),
];

impl Rule {
    /// The severity of this rule's findings in a module of `module_series`, unless a finding
    /// carries its own, which replaces it.
    pub fn severity_for(&self, module_series: Option<Series>) -> Severity {
        SEVERITY_BY_SERIES
            .iter()
            .find(|(code, spec, _)| *code == self.code && module_series.is_some_and(|s| series::matches(spec, s)))
            .map_or(self.severity, |(_, _, severity)| *severity)
    }

    /// Whether a finding of this rule may carry `severity` as its own, which then replaces the
    /// one the module's series gives.
    pub fn may_carry(&self, severity: Severity) -> bool {
        SEVERITY_BY_FINDING
            .iter()
            .any(|(code, _, s, _)| *code == self.code && *s == severity)
    }

    /// The kind of a finding of this rule at `severity`, the one the diagnostic carries, since a
    /// deprecation becomes an error from the series that removes what it reports.
    pub fn kind(&self, severity: Severity) -> Kind {
        match self.category {
            Category::Deprecation if severity == Severity::Error => Kind::Removed,
            Category::Deprecation => Kind::Deprecated,
            _ if UPSTREAM.contains(&self.code) => Kind::Upstream,
            _ => Kind::Other,
        }
    }

    /// Whether some findings of this rule carry a rewrite; its page then has a Fixing section.
    pub fn fixable(&self) -> bool {
        FIXABLE.contains(&self.code)
    }

    /// Whether a module of `module_series` gets every finding of this rule there is, whatever the
    /// scan lacks.
    pub fn reads_alone(&self, module_series: Option<Series>) -> bool {
        ALONE.contains(&self.code) && (module_series.is_some() || !ALONE_BY_SERIES.contains(&self.code))
    }

    /// A module of unknown series gets only the rules that carry no range.
    pub fn applies_to(&self, module_series: Option<Series>) -> bool {
        match (self.series, module_series) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(spec), Some(s)) => series::matches(spec, s),
        }
    }
}

macro_rules! rules {
    ($($code:literal $name:literal $cat:ident $sev:ident $series:expr, $index:literal, $summary:literal;)*) => {
        pub static RULES: &[Rule] = &[$(Rule {
            code: $code,
            name: $name,
            category: Category::$cat,
            severity: Severity::$sev,
            series: $series,
            needs_index: $index,
            summary: $summary,
            doc: include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/rules/", $code, ".md")),
        }),*];
    };
}

rules! {
    "OD000" "syntax-error" Correctness Error None, false, "The file does not parse.";
    "OD001" "unused-suppression" Quality Warning None, false, "A suppression comment names a code that suppresses nothing, or gives no reason where one is required.";
    "OD101" "sql-injection" Security Error None, false, "cr.execute() receives a query built by string formatting.";
    "OD102" "translation-interpolated" Quality Warning None, false, "_() receives an already formatted string, so the source text cannot be translated.";
    "OD103" "cursor-commit" Correctness Warning None, false, "Business code commits the cursor, breaking the request's transaction.";
    "OD104" "default-evaluated-at-import" Correctness Error None, false, "A field default is called once at import instead of on each record.";
    "OD105" "missing-super" Correctness Error None, false, "An ORM override never calls super().";
    "OD106" "name-get-deprecated" Deprecation Warning Some(">=17.0"), false, "name_get() is ignored; override _compute_display_name().";
    "OD107" "api-multi-one-removed" Deprecation Error Some(">=13.0"), false, "@api.multi and @api.one no longer exist.";
    "OD108" "group-operator-renamed" Deprecation Warning Some(">=18.0"), false, "Field attribute group_operator is renamed aggregator.";
    "OD109" "private-env-shortcut" Deprecation Warning Some(">=19.0"), false, "self._cr, self._uid and self._context are deprecated; use self.env.";
    "OD110" "sql-constraints-unsupported" Deprecation Error Some(">=19.0"), false, "_sql_constraints is ignored; declare models.Constraint attributes.";
    "OD111" "public-route-sudo" Security Info None, false, "A public or auth='none' route runs as superuser.";
    "OD112" "csrf-disabled" Security Info None, false, "An HTTP route disables CSRF protection.";
    "OD113" "fields-view-get-removed" Deprecation Error Some(">=16.0"), false, "fields_view_get() is removed; override _get_view() or get_views().";
    "OD114" "depends-on-id" Correctness Error None, false, "@api.depends names the field id, which Odoo refuses.";
    "OD115" "dotted-onchange-constrains" Correctness Warning None, false, "@api.onchange or @api.constrains names a dotted path, which Odoo ignores.";
    "OD116" "field-shadows-model-member" Correctness Error None, false, "A field is named like a method or an attribute its model inherits.";
    // saas~15.2 warns (18.0 `odoo/api.py:430-431`, `:484-487`), saas~15.1 does not; saas~18.2 batches such
    // a create (20.0 `odoo/orm/decorators.py:283-284`), saas~18.1 does not.
    "OD117" "create-not-batched" Deprecation Warning Some(">=saas~15.2,<saas~18.2"), false, "create() is decorated with @api.model, so Odoo calls it once per record.";
    // saas~18.2 hands such a create a list (20.0 `odoo/orm/decorators.py:283-284`), saas~18.1 one dict at a
    // time, as 18.0 does (`odoo/api.py:468-474`).
    "OD118" "create-reads-dict" Correctness Error Some(">=saas~18.2"), false, "create() under @api.model reads its argument as one dict, but receives a list of them.";
    "OD119" "override-drops-result" Correctness Error None, false, "A create(), write() or copy() override calls super() but returns nothing.";
    "OD120" "ormcache-unknown-name" Correctness Error None, false, "An ormcache key names something that is not a parameter of the method.";
    "OD121" "cursor-rollback" Correctness Warning None, false, "Business code rolls back the cursor, discarding the caller's work with its own.";
    "OD122" "sql-write-without-invalidation" Correctness Warning None, false, "An SQL write runs without invalidating the cache, so the ORM keeps stale values.";
    "OD123" "patch-at-import" Correctness Warning None, false, "Code run at import patches Odoo, for every database the server runs.";
    "OD124" "module-level-cache" Correctness Warning None, false, "A module-level dict, list or set filled at runtime is shared by every database.";
    // Each form of `api_table.rs` is reported from its own series, so each gate is the earliest bound
    // of its stages in `api_table::ROWS`, which a test there asserts.
    "OD125" "python-api-deprecated" Deprecation Warning Some(">=saas~12.5"), false, "The module uses a Python API its series deprecates or ignores.";
    "OD126" "python-api-removed" Deprecation Error Some(">=saas~13.1"), false, "The module uses a Python API its series removed.";
    "OD127" "get-route-writes" Security Warning None, false, "An HTTP route that accepts GET writes records, which Odoo checks no CSRF token for.";
    "OD128" "cors-any-origin" Security Info None, false, "A route sets cors='*', so a script on any site can read its responses.";
    "OD129" "auth-none-user" Security Warning None, false, "An auth='none' route reads the user or writes records, but runs with no user.";
    "OD130" "session-user-switch" Security Info None, false, "Code switches the user a request or a session runs as.";
    "OD131" "secret-compared-with-eq" Security Warning None, false, "A token, secret or signature is compared with == rather than consteq().";
    "OD132" "translation-at-import" Quality Warning None, false, "_() runs at import, where no language is known, so the text is never translated.";
    "OD133" "translation-arguments-mismatch" Correctness Error None, false, "The arguments of a translation call do not fit the placeholders of its message, so formatting it raises or prints them wrong.";
    "OD134" "search-in-loop" Performance Info None, false, "A search runs on each pass of a loop over records where one search for them all would do.";
    "OD135" "browse-in-loop" Performance Info None, false, "A loop over records browses one id at a time, so each record is fetched on its own.";
    "OD136" "create-in-loop" Performance Info None, false, "A loop over records creates one record per pass where one create() of a list would do.";
    "OD137" "write-in-loop" Performance Info None, false, "A loop over records writes the same values to each record where one write() would do.";
    "OD138" "len-of-search" Performance Warning None, false, "len() counts the result of search() where search_count() would count in the database.";
    "OD139" "search-first-without-limit" Performance Warning None, false, "search() without a limit fetches every match to keep the first.";
    "OD140" "super-in-class-body" Correctness Error None, false, "super() without arguments runs in a class body, where it has no class or instance, so it raises.";
    "OD201" "unknown-model" Correctness Error None, true, "No indexed module defines the model, or only one that builds it after the code that names it.";
    "OD202" "model-not-in-depends" Correctness Error None, true, "The model comes from a module missing from depends.";
    "OD203" "unresolved-field-path" Correctness Error None, true, "A field path does not resolve on its model.";
    "OD204" "missing-method" Correctness Error None, true, "compute, inverse, search, selection or group_expand names a method the model does not have.";
    "OD205" "field-type-changed" Correctness Warning None, true, "An inherited field is redefined with another type.";
    "OD206" "unknown-env-model" Correctness Warning None, true, "env[...] names a model no indexed module defines.";
    "OD207" "related-type-mismatch" Correctness Error None, true, "A related field has another type than the field it relates to.";
    "OD208" "invalid-one2many-inverse" Correctness Error None, true, "A One2many's inverse field is not a Many2one.";
    "OD209" "model-redefined" Correctness Error None, true, "A class redefines a model that a module in depends already defines.";
    "OD210" "unknown-domain-field" Correctness Error None, true, "A literal domain or group_by names a field its model does not have.";
    "OD211" "orphan-super" Correctness Error None, true, "super() calls a method no parent class defines.";
    "OD212" "monetary-without-currency" Correctness Error None, true, "A Monetary field's currency field is not a field of its model.";
    "OD213" "required-many2one-set-null" Correctness Error Some(">=13.0"), true, "A required Many2one declares ondelete='set null'.";
    "OD214" "many2many-table-clash" Correctness Error Some(">=13.0"), true, "Two Many2many fields of a model to one comodel get the same table.";
    "OD215" "many2many-table-too-long" Correctness Error None, true, "A Many2many's relation table name is longer than PostgreSQL allows.";
    "OD216" "selection-add-without-ondelete" Correctness Error Some(">=14.0"), true, "The selection_add of a required Selection is a tuple, adds a new value without a label, or leaves a value with ondelete 'set null'.";
    "OD217" "parent-store-without-path" Correctness Error None, true, "A model sets _parent_store without an indexed parent_path field.";
    "OD218" "delegation-field-not-required" Correctness Warning None, true, "A field that delegates to a parent model is not required with ondelete cascade or restrict.";
    // 14.0 validates the merged attributes and warns (231bdca3f26d; 18.0 `odoo/fields.py:488-493`, `:525-533`).
    // saas~13.5 validates `self.args`, which a registry field built by `field.new()` lacks, so it logs nothing.
    "OD219" "tracking-without-mail-thread" Correctness Warning Some(">=14.0"), true, "A field sets tracking on a model that does not inherit mail.thread, which Odoo ignores.";
    "OD220" "duplicate-field-label" Correctness Warning None, true, "Two fields of a model have the same label.";
    // saas~14.4 warns (18.0 `odoo/fields.py:821-823`, 20.0 `odoo/orm/fields.py:954-956`), saas~14.3 sets
    // `recursive` without a word.
    "OD221" "self-dependency-not-recursive" Correctness Warning Some(">=saas~14.4"), true, "A computed field depends on itself through other records without recursive=True.";
    // saas~12.5 introduces `check_company` (18.0 `odoo/fields.py:3120`, 20.0 `odoo/orm/fields_relational.py:39`),
    // saas~12.4 has no such attribute.
    "OD222" "check-company-without-company" Correctness Warning Some(">=saas~12.5"), true, "A field sets check_company to a comodel without company_id.";
    "OD223" "compute-leaves-field-unassigned" Correctness Error Some(">=saas~13.3"), true, "A compute method leaves a non-stored readonly field unassigned on some records.";
    "OD224" "sql-unknown-column" Correctness Error None, true, "A literal SQL query names a column its model's table does not have.";
    "OD225" "sql-view-missing-column" Correctness Error None, true, "The SQL view of a model selects no column for one of its stored fields.";
    "OD226" "sql-view-not-created" Correctness Error None, true, "A model sets _auto = False, and nothing creates its SQL view.";
    "OD227" "sql-definition-unknown-column" Correctness Error None, true, "An SQL constraint or index names a column its model's table does not have.";
    "OD228" "delegate-without-ondelete" Correctness Error Some(">=saas~14.4,<saas~18.3"), true, "A delegate=True Many2one has no ondelete, so Odoo fails when it sets up the registry.";
    // saas~12.4's metaclass wraps every method in `api.guess`, which adapts old-style calls; from saas~12.5
    // it only passes decorators on (18.0 `odoo/api.py:121-131`).
    "OD229" "override-signature-mismatch" Correctness Error Some(">=saas~12.5"), true, "An override refuses a call that the method it overrides takes.";
    // Odoo runs these by the name a field option gives (18.0 `odoo/fields.py:95-115`), by
    // `@api.onchange` on the method itself (18.0 `odoo/models.py:944-976`), or through 11.0 by a
    // view's `on_change` attribute.
    "OD230" "orphan-hook-method" Correctness Info None, true, "A compute, inverse, search or onchange method of a model extension is named nowhere, so Odoo never runs it.";
    // Odoo builds one controller per class with `Controller` among its own bases (18.0 `odoo/http.py:676-684`)
    // and adds each of their URLs to one map (18.0 `odoo/addons/base/models/ir_http.py:374-381`).
    "OD231" "route-path-shadowed" Correctness Warning None, true, "Two controllers declare the same route path, so one hides the other.";
    // Through saas~15.2 Odoo skips a method whose override is not decorated; saas~15.3 decorates it and logs a
    // warning (347a3ccf763c, 18.0 `odoo/http.py:843-845`).
    "OD232" "route-override-undecorated" Correctness Error None, true, "An override of a route method has no @route(), so Odoo drops the route or, from saas~15.3, warns.";
    "OD301" "unresolved-xmlid" Correctness Error None, true, "The XML id is not defined by its module.";
    "OD302" "xmlid-not-in-depends" Correctness Error None, true, "The XML id comes from a module missing from depends.";
    "OD303" "duplicate-xmlid" Correctness Warning None, false, "The same XML id is defined twice in one file, with another model or overwriting a field.";
    "OD304" "unknown-view-field" Correctness Error None, true, "A view references a field its model does not have.";
    "OD305" "attrs-states-removed" Deprecation Error Some(">=17.0"), false, "attrs and states are removed; use invisible, readonly and required expressions.";
    // 18.0 refuses a root `<tree>` (`odoo/addons/base/models/ir_ui_view.py:507`); saas~17.4 still has
    // `('tree', 'Tree')`. An x2many `<tree>` is not taken as a subview (`:1615`), so Odoo refuses a
    // field the parent lacks (`:1625`), or the client fails on the tag
    // (`addons/web/static/src/views/fields/field.js:271-273`). An x2many `mode="tree"` asks for a
    // default view of that type (`:1263-1265`), which fails (`:2713`).
    "OD306" "tree-renamed-list" Deprecation Error Some(">=18.0"), false, "The tree view type is renamed list.";
    "OD307" "t-raw-unsafe" Security Warning Some(">=15.0"), false, "The t-raw directive is deprecated and renders unescaped HTML; use t-out with Markup.";
    "OD308" "xmlid-used-before-definition" Correctness Error None, false, "An XML id is referenced before the file that defines it is loaded.";
    "OD309" "unknown-record-field" Correctness Error None, true, "A data record sets a field its model does not have.";
    "OD310" "unmatched-view-locator" Correctness Error None, true, "An inherited view locates an element its parent views do not have.";
    "OD311" "unknown-qweb-template" Correctness Error None, true, "A QWeb view or a report names a template no module in scope defines.";
    "OD312" "unknown-button-method" Correctness Error None, true, "A button calls a method its model does not have.";
    "OD313" "private-button-method" Correctness Error None, true, "A button calls a method Odoo refuses to call.";
    "OD314" "unknown-function-method" Correctness Error None, true, "A <function> of a data file calls a method its model does not have.";
    // saas~16.4 has no `VIEW_MODIFIERS`, and 17.0 validates them (18.0
    // `odoo/addons/base/models/ir_ui_view.py:1812-1815`, 20.0 `:2224-2227`).
    "OD315" "invalid-modifier" Correctness Error Some(">=17.0"), true, "A view modifier is not an expression Odoo reads.";
    "OD316" "unknown-modifier-name" Correctness Error Some(">=17.0"), true, "A view modifier names a field its model does not have.";
    // saas~17.2 refuses a field the view lacks, saas~17.3 adds it (18.0
    // `odoo/addons/base/models/ir_ui_view.py:1188-1225`, 20.0 `:1546-1592`).
    "OD317" "modifier-field-not-in-view" Correctness Error Some(">=17.0,<saas~17.3"), true, "A view modifier reads a field the view does not show.";
    "OD318" "view-mode-without-view" Correctness Error None, true, "A window action lists a view type its model has no view for.";
    "OD319" "python-field-syntax-error" Correctness Error None, false, "The code of a server action or a cron, or the file name of a report, is not Python that Odoo compiles.";
    "OD320" "unknown-server-code-method" Correctness Error None, true, "The code of a server action or a cron calls a method its model does not have.";
    "OD321" "wrong-model-reference" Correctness Error None, true, "A data record gives a relational field a record of another model.";
    "OD322" "unknown-selection-value" Correctness Error None, true, "A data record gives a Selection field a value it does not list.";
    "OD323" "duplicate-xmlid-across-files" Correctness Warning None, false, "A data file defines an XML id another file of the module already defines, with another model, or overwriting what it gives the record.";
    "OD324" "missing-required-field" Correctness Warning None, true, "A data record is created without a required field that has no default.";
    // saas~19.1 drops `t-esc` from QWeb's directives (20.0
    // `odoo/addons/base/models/ir_qweb.py:1752`) and from those an arch may hold (20.0
    // `odoo/addons/base/models/ir_ui_view.py:2415-2439`). QWeb of 19.0 still renders it as `t-out`,
    // as 18.0 does (`odoo/addons/base/models/ir_qweb.py:2106-2114`).
    "OD325" "t-esc-removed" Deprecation Error Some(">=saas~19.1"), false, "The server no longer renders t-esc in a QWeb view and refuses it in any other; use t-out.";
    // 18.0 falls back to `kanban-box` with a warning
    // (`addons/web/static/src/views/kanban/kanban_arch_parser.js:150-154`), saas~18.1 throws without a
    // `card`, as 20.0 does (`addons/web/static/src/views/card/card_arch_parser.js:48-51`).
    "OD326" "kanban-box-renamed-card" Deprecation Warning Some(">=18.0"), false, "The kanban-box template of a kanban view is renamed card.";
    // saas~17.1 compiles `div.oe_chatter` into the chatter, saas~17.2 only `chatter` (18.0
    // `addons/mail/static/src/chatter/web/form_compiler.js:46`, 20.0 `:45`).
    "OD327" "chatter-div-replaced" Deprecation Warning Some(">=saas~17.2"), false, "A form's div with class oe_chatter no longer shows the chatter; use <chatter/>.";
    // saas~14.2 defines the bundles as templates, saas~14.3 only in `assets`, so a reference to one fails
    // (18.0 `odoo/addons/base/models/ir_model.py:2298`, 20.0 `:2368`).
    "OD328" "bundle-template-removed" Deprecation Error Some(">=saas~14.3"), false, "A data file inherits or references an asset bundle, which is no longer a template.";
    // Through saas~16.4 a widget or a client action may sit in a legacy registry that 16.0 bridges
    // to the Owl one. 18.0 warns and falls back on an unknown field widget
    // (`addons/web/static/src/views/fields/field.js:89-106`) and throws on an unknown view widget
    // or client action (`addons/web/static/src/core/registry.js:122-125`).
    "OD329" "unknown-field-widget" Correctness Warning Some(">=17.0"), true, "A view gives a field a widget no script registers.";
    "OD330" "unknown-view-widget" Correctness Error Some(">=17.0"), true, "A view names a widget no script registers.";
    "OD331" "unknown-client-action" Correctness Error Some(">=17.0"), true, "A client action's tag names an action no script registers.";
    // `start_tour` waits until the tour is ready (18.0 `odoo/tests/common.py:2496-2509`), which for
    // a tour absent from the registry throws (`addons/web_tour/static/src/tour_service/tour_service.js:79-82`,
    // `:265`) or from 20.0 never comes (`addons/web_tour/static/src/tour_plugin.js:189-191`). The
    // lower bound is the other registry rules'.
    "OD332" "unknown-tour" Correctness Error Some(">=17.0"), true, "A test runs a tour no script registers.";
    // The import zips each row with the header, which drops the cells past it (18.0
    // `odoo/models.py:1524`, 20.0 `odoo/orm/models.py:1194`), and Python's `csv` reads a quote never
    // closed to the end of the file. Below 11.0 the scan does not read a CSV as the import does
    // (`decode::csv_strict`).
    "OD333" "csv-data-dropped" Correctness Warning Some(">=11.0"), false, "A data CSV loses data without a message: a cell past its header, or a quote never closed.";
    "OD401" "model-without-access" Security Warning None, true, "A new model has no ir.model.access rule, or from saas~19.4 no ir.access rule with a group.";
    "OD402" "public-write-access" Security Warning None, false, "An access row gives public or portal users write, create or unlink, through their group or no group.";
    "OD403" "unsanitized-public-html" Security Error None, true, "An Html field that public or portal users can write is not sanitized.";
    "OD404" "public-secret-field" Security Warning None, true, "A field named as a secret has no groups, on a model public or portal users can read.";
    "OD405" "public-rule-always-true" Security Warning None, true, "A record rule or ir.access domain gives public or portal users every record of a model they can reach.";
    // The CHECK of `ir.rule` refuses a rule with no permission as far back as 9.0 (18.0
    // `odoo/addons/base/models/ir_rule.py:29-33`); saas~19.4 replaces `ir.rule` with `ir.access`.
    "OD406" "rule-without-permission" Correctness Error Some("<saas~19.4"), true, "A record rule sets every perm_* false, which Odoo refuses as it loads it.";
    // Only read rules join the query (18.0 `odoo/models.py:5597-5609`, 20.0
    // `odoo/orm/models.py:4885-4893`); the `ir.access` half is gated in `checks.rs`.
    "OD407" "rule-field-without-index" Performance Info None, true, "A record rule or ir.access domain filters reads on a stored field without an index.";
    "OD501" "manifest-data-missing" Correctness Error None, false, "A file listed in the manifest does not exist.";
    "OD502" "data-file-not-loaded" Quality Warning None, false, "A data file is listed under no manifest key Odoo reads, so Odoo never loads it.";
    "OD503" "unknown-dependency" Correctness Error None, true, "A module in depends is not on the addons path, is not installable, or its manifest cannot be read.";
    "OD504" "circular-dependency" Correctness Error None, true, "A module in depends depends back on this module.";
    // saas~14.2 globs the `qweb` key, saas~14.3 reads only `web.assets_qweb`.
    "OD505" "qweb-key-ignored" Deprecation Warning Some(">=saas~14.3"), false, "The manifest lists templates under qweb, which Odoo ignores.";
    // saas~15.4 fetches `web.assets_qweb`, 16.0 never.
    "OD506" "assets-qweb-unloaded" Deprecation Warning Some(">=16.0"), false, "The manifest or an ir.asset record adds files to web.assets_qweb, which Odoo no longer loads.";
    "OD507" "license-missing" Quality Warning None, false, "The manifest names no license, which Odoo reads as LGPL-3.";
    "OD508" "license-unknown" Correctness Error None, false, "The manifest names a license Odoo does not know, which fails the module list update.";
    "OD509" "version-refused" Correctness Error None, false, "The manifest version has a form Odoo refuses, or names another series.";
    "OD510" "depends-on-itself" Correctness Error None, false, "The module lists itself in depends, so Odoo never loads it.";
    // saas~12.4 takes a list of the depends that trigger the install and asserts each is one
    // (`index.rs` `LISTED_TRIGGERS`); before, it reads only whether the value is truthy.
    "OD511" "auto-install-not-depended" Correctness Error Some(">=saas~12.4"), false, "auto_install names a module missing from depends, so Odoo fails to read the manifest.";
    "OD512" "data-file-repeated" Correctness Warning None, false, "A file is listed twice under data or demo, so Odoo loads it twice.";
    // saas~14.3 adds the `assets` key and `ir.asset` (18.0 `odoo/addons/base/models/ir_asset.py`), which
    // saas~14.2 lacks.
    "OD513" "asset-path-unmatched" Correctness Warning Some(">=saas~14.3"), false, "An assets path or glob of the module matches no file Odoo serves.";
    // 18.0 `odoo/modules/migration.py` is the only series read: an earlier one may take other
    // folder names or call `migrate` otherwise.
    "OD514" "migration-folder-skipped" Correctness Warning Some(">=18.0"), false, "Odoo never runs the scripts of a migration folder of this name.";
    "OD515" "migration-script-refused" Correctness Error Some(">=18.0"), false, "A migration script lacks the migrate(cr, version) Odoo calls, so the update fails.";
    // Odoo imports `odoo.addons.<name>`, or `openerp.addons.<name>` in 9.0, which runs the root
    // `__init__.py` and what it imports (18.0 `odoo/modules/module.py:370-384`, 20.0 `:536-541`).
    "OD516" "python-file-not-imported" Correctness Warning None, false, "A file of models or controllers is never imported, so Odoo never loads them.";
    // Odoo runs the submodules `tests` binds under a `test_` name, from 9.0 on (18.0
    // `odoo/tests/loader.py:57-67`, 20.0 `:56-66`).
    "OD517" "test-file-not-imported" Quality Warning None, false, "A test file is never imported by the tests package, so Odoo never runs its tests.";
    // An addon on the addons path is importable as `odoo.addons.<name>` (18.0
    // `odoo/modules/module.py:121-140`, 20.0 `:145-155`), or `openerp.addons.<name>` in 9.0 by an
    // import hook over `ad_paths`, but its classes count only once installed and loaded first (18.0
    // `odoo/modules/registry.py:290`, 20.0 `odoo/orm/registry.py:449`): a warning.
    "OD518" "python-import-not-in-depends" Correctness Warning None, true, "A Python import names a module outside depends, which may be missing or load later.";
    "OD519" "unresolved-python-import" Correctness Error None, true, "A Python import names a module or a name the target module does not have.";
    // Odoo places a module by its deepest dependency (18.0 `odoo/modules/graph.py:31-41`, 20.0
    // `odoo/modules/module_graph.py:174-199`), and auto-install reads trigger states shared down a
    // chain (18.0 `odoo/addons/base/models/ir_module.py:425-429`), so an implied entry changes nothing.
    "OD520" "implied-dependency" Quality Info None, true, "A module in depends already comes with another one in depends.";
    // A dependency installs its own (18.0 `odoo/addons/base/models/ir_module.py:377-400`) and loads
    // first (18.0 `odoo/modules/graph.py:31-41`), which a module that uses nothing of it does not need.
    "OD521" "unused-dependency" Quality Info None, true, "The module uses nothing of a module in depends, nor of what only that one brings.";
    "OD601" "unresolved-js-import" Correctness Error None, true, "A JS import names a module or an export no indexed module provides.";
    // `@web/core/utils/patch` comes with the Owl web client in saas~14.5 (commit `0573acae2306`).
    "OD602" "orphan-patch-super" Correctness Error Some(">=saas~14.5"), true, "A patch calls a super method the class it patches does not have.";
    "OD603" "unknown-rpc-model" Correctness Error None, true, "An ORM call from JS names a model no indexed module defines.";
    "OD604" "unknown-rpc-method" Correctness Error None, true, "An ORM call from JS names a method its model does not have.";
    "OD605" "unknown-template" Correctness Error Some(">=17.0"), true, "A component, a t-inherit or a t-call names a template no indexed bundle defines.";
    "OD606" "unmatched-template-locator" Correctness Error Some(">=17.0"), true, "A template locates an element its parent templates do not have.";
    "OD607" "private-rpc-method" Correctness Error None, false, "An ORM call from JS names a method Odoo refuses to call over RPC.";
    // The loader starts a module only once every dependency is defined (18.0 and 20.0
    // `addons/web/static/src/module_loader.js:146`). The range stops at 18.0 because the page
    // templates before it were not checked (18.0 `addons/web/views/webclient_templates.xml:54`,
    // `:58`, `:304`).
    "OD608" "cross-bundle-js-import" Correctness Error Some(">=18.0"), true, "A JS import names a module the importer's page has not loaded when the importer runs.";
    // Owl's `markup()` wraps a value as is and `t-out` renders the result as HTML (18.0
    // `addons/web/static/lib/owl/owl.js:379-391`, `:4442-4447`; 20.0 `:1715-1727`, `:4141-4150`).
    "OD609" "unescaped-markup" Security Info None, false, "Owl's markup() receives a value built at runtime, which t-out renders unescaped.";
    // jQuery's `html()` sets `innerHTML` (18.0 `addons/web/static/lib/jquery/jquery.js:6381-6404`).
    "OD610" "html-sink" Security Info None, false, "A script sets a value built at runtime as the HTML of an element.";
    "OD611" "console-log" Quality Info None, false, "A script a page loads calls console.log().";
    // Odoo's ESLint config makes it an error (18.0 `addons/web/tooling/_eslintrc.json:23`, 20.0 `:22`).
    "OD612" "debugger-statement" Quality Warning None, false, "A script a page loads has a debugger statement.";
    // Owl 2 lands in saas~15.3 (commit `966abc39b573`, not in saas~15.2). Owl 1 exports `QWeb`, `hooks`
    // and `tags`, and its `Component` has `trigger`; Owl 2 and later export none (18.0
    // `addons/web/static/lib/owl/owl.js:6343-6379`, 20.0 `:23-81`), and its `Component` (18.0 `:2839`,
    // 20.0 `:4050`) lacks `trigger`, which the legacy component of 16.0 adds back through saas~16.4.
    "OD613" "owl1-api-removed" Deprecation Error Some(">=saas~15.3"), true, "A script uses an Owl 1 API that Owl 2 removed: hooks, tags, QWeb or a component's trigger().";
    // Owl validates the props a template passes a child against its `static props` in dev mode,
    // which Odoo turns on in debug mode (18.0 `addons/web/static/src/env.js:187`), and rejects an
    // unknown or missing key (`addons/web/static/lib/owl/owl.js:2975-3002`, `:3232-3263`,
    // `:4846-4848`). saas~19.3 ships Owl 2.8.4 with it; saas~19.4's Owl 3.0.0-alpha.50 has no
    // `validateProps`. The lower bound is OD605's, where the template index starts.
    "OD614" "unknown-component-prop" Correctness Error Some(">=17.0,<saas~19.4"), true, "A template passes a component a prop its static props do not declare.";
    "OD615" "missing-component-prop" Correctness Error Some(">=17.0,<saas~19.4"), true, "A template leaves out a prop a component's static props require.";
    // `useService` throws on a service the web client did not start (18.0
    // `addons/web/static/src/core/utils/hooks.js:132-137`, 20.0 `:157-161`), which it starts from
    // the keys of the `services` registry (18.0 `addons/web/static/src/env.js:45`, `:97-101`). 16.0
    // adds its legacy services to it by a name only a run tells.
    "OD616" "unknown-service" Correctness Error Some(">=17.0"), true, "A script asks useService() for a service no script registers.";
    "OD701" "sql-injection-flow" Security Error None, false, "Data a user controls reaches the text of an SQL query.";
    "OD702" "code-injection-flow" Security Error None, false, "Data a user controls reaches safe_eval(), eval() or exec().";
    "OD703" "markup-injection-flow" Security Warning None, false, "Data a user controls is wrapped in Markup() without escaping.";
    "OD704" "sudo-mass-assignment" Security Error None, false, "A mapping a user controls is written as superuser, so the user picks the fields.";
    "OD705" "open-redirect-flow" Security Warning None, false, "Data a user controls picks the site a redirect sends the browser to.";
    "OD706" "server-request-forgery-flow" Security Error None, false, "Data a user controls picks the URL the server sends a request to.";
    "OD707" "path-traversal-flow" Security Error None, false, "Data a user controls picks the path of a file the server opens.";
    "OD708" "command-injection-flow" Security Error None, false, "Data a user controls reaches a command the server runs through the shell.";
    "OD709" "unsafe-deserialization-flow" Security Error None, false, "Data a user controls is loaded by pickle, marshal or an unsafe YAML loader.";
    "OD710" "xml-entity-flow" Security Warning None, false, "Data a user controls is parsed as XML by a parser that resolves entities.";
    "OD711" "header-injection-flow" Security Warning None, false, "Data a user controls reaches the headers of a response.";
    "OD712" "sudo-model-injection" Security Error None, false, "Data a user controls picks the model of records read or written as superuser.";
    "OD713" "method-injection-flow" Security Error None, false, "Data a user controls names the method that getattr() looks up and the code calls.";
    "OD714" "sudo-field-injection" Security Error None, false, "Data a user controls picks the field read as superuser.";
    "OD715" "sudo-domain-injection" Security Error None, false, "Data a user controls picks the fields of a domain or a grouping searched as superuser.";
    "OD716" "sudo-record-exposure" Security Warning None, false, "A route returns records read as superuser by an id a user controls.";
    "OD717" "sudo-public-attachment" Security Warning None, false, "Data a user controls is stored in an attachment anyone may download.";
    // `_()` formats the translation and falls back to the source when that raises (18.0
    // `odoo/tools/translate.py:495-501`, 20.0 `:1011-1017`).
    "OD801" "translation-placeholder-mismatch" Correctness Warning None, false, "A translation's placeholders differ from those of its message, so formatting it fails or loses a value.";
    // Odoo drops only obsolete entries, so a fuzzy one loads (18.0 `odoo/tools/translate.py:830`,
    // 20.0 `:1411`).
    "OD802" "translation-fuzzy" Quality Info None, false, "A translation is marked fuzzy, yet Odoo loads it as a reviewed one.";
    // Odoo skips an empty translation (18.0 `odoo/tools/translate.py:1527`, 20.0 `:2178`).
    "OD803" "translation-empty" Quality Info None, false, "A translation file leaves messages untranslated, which Odoo shows in the source language.";
    // The export writes the `_()` and `_lt()` messages of every `.py` file of a module into
    // `i18n/<module>.pot` (18.0 `odoo/tools/translate.py:1443-1447`, 20.0 `odoo/cli/i18n.py:220-227`).
    "OD804" "template-missing-message" Quality Info None, false, "A message a module's Python marks for translation is missing from its .pot template.";
    "OD805" "template-stale-message" Quality Info None, false, "A module's .pot template keeps a Python message no call of the module has.";
}

pub fn rule(code: &str) -> &'static Rule {
    RULES
        .iter()
        .find(|r| r.code == code)
        .unwrap_or_else(|| panic!("unregistered rule {code}"))
}

/// The rule a code or a name designates, in any case.
pub fn find(query: &str) -> Option<&'static Rule> {
    RULES
        .iter()
        .find(|r| r.code.eq_ignore_ascii_case(query) || r.name.eq_ignore_ascii_case(query))
}

/// The rules whose code or name shares the longest prefix with the query, at most five. A prefix
/// shorter than three characters, such as the `OD` every code has, says nothing, so it yields none.
pub fn nearest(query: &str) -> Vec<&'static Rule> {
    let query = query.to_ascii_lowercase();
    let shared = |s: &str| {
        s.to_ascii_lowercase()
            .bytes()
            .zip(query.bytes())
            .take_while(|(a, b)| a == b)
            .count()
    };
    let score = |r: &Rule| shared(r.code).max(shared(r.name));
    let best = RULES.iter().map(score).max().unwrap_or_default();
    if best < 3 {
        return vec![];
    }
    RULES.iter().filter(|r| score(r) == best).take(5).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_rule_is_info_from_saas_19_4() {
        let od401 = rule("OD401");
        assert_eq!(od401.severity_for(Series::parse("18.0")), Severity::Warning);
        assert_eq!(od401.severity_for(Series::parse("saas~19.3")), Severity::Warning);
        assert_eq!(od401.severity_for(Series::parse("saas~19.4")), Severity::Info);
        assert_eq!(od401.severity_for(Series::parse("20.0")), Severity::Info);
        assert_eq!(od401.severity_for(None), Severity::Warning);
    }

    #[test]
    fn delegation_rule_is_an_error_from_saas_18_3() {
        let od218 = rule("OD218");
        assert_eq!(od218.severity_for(Series::parse("18.0")), Severity::Warning);
        assert_eq!(od218.severity_for(Series::parse("saas~18.2")), Severity::Warning);
        assert_eq!(od218.severity_for(Series::parse("saas~18.3")), Severity::Error);
        assert_eq!(od218.severity_for(Series::parse("19.0")), Severity::Error);
        assert_eq!(od218.severity_for(Series::parse("20.0")), Severity::Error);
        assert_eq!(od218.severity_for(None), Severity::Warning);
    }

    #[test]
    fn unassigned_compute_rule_runs_from_saas_13_3() {
        let od223 = rule("OD223");
        assert!(!od223.applies_to(Series::parse("saas~13.2")));
        assert!(!od223.applies_to(None));
        assert!(od223.applies_to(Series::parse("saas~13.3")));
        assert!(od223.applies_to(Series::parse("14.0")));
        assert!(od223.applies_to(Series::parse("20.0")));
    }

    #[test]
    fn company_check_rule_is_an_error_from_saas_16_4() {
        let od222 = rule("OD222");
        assert_eq!(od222.severity_for(Series::parse("saas~16.3")), Severity::Warning);
        assert_eq!(od222.severity_for(Series::parse("saas~16.4")), Severity::Error);
        assert_eq!(od222.severity_for(Series::parse("17.0")), Severity::Error);
        assert_eq!(od222.severity_for(Series::parse("18.0")), Severity::Error);
        assert_eq!(od222.severity_for(Series::parse("20.0")), Severity::Error);
        assert_eq!(od222.severity_for(None), Severity::Warning);
    }

    #[test]
    fn an_undecorated_route_override_is_an_error_before_saas_15_3() {
        let od232 = rule("OD232");
        for series in ["9.0", "12.0", "15.0", "saas~15.2"] {
            assert_eq!(od232.severity_for(Series::parse(series)), Severity::Error, "{series}");
        }
        for series in ["saas~15.3", "16.0", "18.0", "20.0"] {
            assert_eq!(od232.severity_for(Series::parse(series)), Severity::Info, "{series}");
        }
        assert_eq!(od232.severity_for(None), Severity::Error);
    }

    #[test]
    fn tree_rule_is_an_error_where_it_runs() {
        let od306 = rule("OD306");
        for series in ["18.0", "20.0"] {
            assert_eq!(od306.severity_for(Series::parse(series)), Severity::Error);
        }
    }

    #[test]
    fn raw_severity_is_an_error_from_saas_19_1() {
        let od307 = rule("OD307");
        assert_eq!(od307.severity_for(Series::parse("15.0")), Severity::Warning);
        assert_eq!(od307.severity_for(Series::parse("19.0")), Severity::Warning);
        assert_eq!(od307.severity_for(Series::parse("saas~19.1")), Severity::Error);
        assert_eq!(od307.severity_for(Series::parse("20.0")), Severity::Error);
        assert_eq!(od307.severity_for(None), Severity::Warning);
    }

    #[test]
    fn kanban_box_rule_is_an_error_from_saas_18_1() {
        let od326 = rule("OD326");
        assert_eq!(od326.severity_for(Series::parse("18.0")), Severity::Warning);
        assert_eq!(od326.severity_for(Series::parse("saas~18.1")), Severity::Error);
        assert_eq!(od326.severity_for(Series::parse("20.0")), Severity::Error);
    }

    #[test]
    fn python_api_rules_take_their_severity_from_the_stage() {
        for series in ["saas~12.5", "18.0", "20.0"] {
            assert_eq!(rule("OD125").severity_for(Series::parse(series)), Severity::Warning);
            assert_eq!(rule("OD126").severity_for(Series::parse(series)), Severity::Error);
        }
    }

    #[test]
    fn delegate_crash_rule_runs_from_saas_14_4_before_saas_18_3() {
        let od228 = rule("OD228");
        assert!(!od228.applies_to(Series::parse("saas~14.3")));
        assert!(!od228.applies_to(Series::parse("saas~18.3")));
        assert!(!od228.applies_to(None));
        assert!(od228.applies_to(Series::parse("saas~14.4")));
        assert!(od228.applies_to(Series::parse("18.0")));
        assert!(od228.applies_to(Series::parse("saas~18.2")));
    }

    #[test]
    fn series_gates_follow_source() {
        let gates: [(&str, &[&str], &[&str]); 28] = [
            ("OD117", &["saas~15.1", "saas~18.2"], &["saas~15.2", "saas~18.1"]),
            ("OD118", &["saas~18.1"], &["saas~18.2"]),
            ("OD125", &["saas~12.4"], &["saas~12.5", "20.0"]),
            ("OD126", &["saas~12.5"], &["saas~13.1", "20.0"]),
            ("OD219", &["saas~13.5"], &["14.0"]),
            ("OD221", &["saas~14.3"], &["saas~14.4"]),
            ("OD222", &["saas~12.4"], &["saas~12.5"]),
            ("OD229", &["saas~12.4"], &["saas~12.5", "20.0"]),
            ("OD306", &["saas~17.4"], &["18.0", "20.0"]),
            ("OD315", &["saas~16.4"], &["17.0", "20.0"]),
            ("OD316", &["saas~16.4"], &["17.0", "20.0"]),
            ("OD317", &["saas~16.4", "saas~17.3"], &["17.0", "saas~17.2"]),
            ("OD325", &["19.0"], &["saas~19.1", "20.0"]),
            ("OD326", &["saas~17.4"], &["18.0", "20.0"]),
            ("OD327", &["saas~17.1"], &["saas~17.2", "20.0"]),
            ("OD328", &["saas~14.2"], &["saas~14.3", "20.0"]),
            ("OD329", &["saas~16.4"], &["17.0", "20.0"]),
            ("OD330", &["saas~16.4"], &["17.0", "20.0"]),
            ("OD331", &["saas~16.4"], &["17.0", "20.0"]),
            ("OD332", &["saas~16.4"], &["17.0", "20.0"]),
            ("OD333", &["10.0"], &["11.0", "20.0"]),
            ("OD505", &["saas~14.2"], &["saas~14.3", "20.0"]),
            ("OD506", &["saas~15.4"], &["16.0", "20.0"]),
            ("OD511", &["saas~12.3"], &["saas~12.4", "20.0"]),
            ("OD513", &["14.0", "saas~14.2"], &["saas~14.3", "15.0", "20.0"]),
            ("OD514", &["17.0", "saas~17.4"], &["18.0", "saas~18.1", "20.0"]),
            ("OD515", &["17.0", "saas~17.4"], &["18.0", "saas~18.1", "20.0"]),
            ("OD616", &["saas~16.4"], &["17.0", "20.0"]),
        ];
        for (code, silent, reported) in gates {
            let r = rule(code);
            for series in silent {
                assert!(!r.applies_to(Series::parse(series)), "{code} runs on {series}");
            }
            for series in reported {
                assert!(r.applies_to(Series::parse(series)), "{code} skips {series}");
            }
        }
    }

    #[test]
    fn a_deprecation_is_removed_at_error_and_deprecated_below() {
        assert_eq!(rule("OD126").kind(Severity::Error), Kind::Removed);
        assert_eq!(rule("OD108").kind(Severity::Warning), Kind::Deprecated);
        let od326 = rule("OD326");
        assert_eq!(od326.kind(od326.severity_for(Series::parse("18.0"))), Kind::Deprecated);
        assert_eq!(
            od326.kind(od326.severity_for(Series::parse("saas~18.1"))),
            Kind::Removed
        );
        assert_eq!(rule("OD201").kind(Severity::Error), Kind::Upstream);
        assert_eq!(rule("OD230").kind(Severity::Info), Kind::Upstream);
        assert_eq!(rule("OD103").kind(Severity::Warning), Kind::Other);
        assert_eq!(rule("OD101").kind(Severity::Error), Kind::Other);
    }

    #[test]
    fn a_kind_serializes_as_one_lowercase_word() {
        assert_eq!(
            serde_json::to_value(Kind::ALL).unwrap(),
            serde_json::json!(["removed", "deprecated", "upstream", "other"])
        );
    }

    #[test]
    fn a_core_field_the_module_no_longer_matches_is_missing_upstream() {
        for code in ["OD205", "OD207", "OD324"] {
            let r = rule(code);
            assert_eq!(r.kind(r.severity_for(None)), Kind::Upstream, "{code}");
            for series in ["18.0", "20.0"] {
                assert_eq!(
                    r.kind(r.severity_for(Series::parse(series))),
                    Kind::Upstream,
                    "{code} on {series}"
                );
            }
        }
    }

    #[test]
    fn every_upstream_rule_is_registered_and_needs_the_index() {
        for code in UPSTREAM {
            let r = RULES.iter().find(|r| r.code == *code);
            assert!(r.is_some_and(|r| r.needs_index), "{code} is not an index rule");
            assert_ne!(rule(code).category, Category::Deprecation, "{code} is a deprecation");
        }
    }

    #[test]
    fn finds_by_code_or_name_and_suggests_by_prefix() {
        assert_eq!(find("od211").map(|r| r.code), Some("OD211"));
        assert_eq!(find("orphan-super").map(|r| r.code), Some("OD211"));
        assert!(find("OD999").is_none());
        let codes = |q| nearest(q).iter().map(|r| r.code).collect::<Vec<_>>();
        assert_eq!(codes("od21"), ["OD210", "OD211", "OD212", "OD213", "OD214"]);
        assert_eq!(codes("orphan-supper"), ["OD211"]);
        assert!(codes("OD999").is_empty());
    }

    fn pages() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/rules")
    }

    /// The facts table a rule's page must carry under its heading, as its header, divider and row,
    /// rendered from the registry.
    fn facts_table(r: &Rule) -> [String; 3] {
        let since = |spec: &str| spec.strip_prefix(">=").unwrap_or(spec).to_owned();
        let mut severity = format!("{:?}", r.severity);
        for (_, spec, s, condition) in SEVERITY_BY_FINDING.iter().filter(|(code, ..)| *code == r.code) {
            severity += &format!(", {s:?} {condition} from {}", since(spec));
        }
        for (_, spec, s) in SEVERITY_BY_SERIES.iter().filter(|(code, ..)| *code == r.code) {
            severity += &format!(", {s:?} from {}", since(spec));
        }
        let range = |spec: &str| match (spec.split_once(",<"), spec.strip_prefix('<')) {
            (Some((from, before)), _) => format!("{} and later, before {before}", since(from)),
            (None, Some(before)) => format!("before {before}"),
            (None, None) => format!("{} and later", since(spec)),
        };
        let series = r.series.map_or_else(|| "all".to_owned(), range);
        let index = if r.needs_index { "yes" } else { "no" };
        let mut header = "| Category | Severity | Series | Needs the index |".to_owned();
        let mut divider = "| --- | --- | --- | --- |".to_owned();
        let mut row = format!("| {:?} | {severity} | {series} | {index} |", r.category);
        if r.fixable() {
            header += " Has a fix |";
            divider += " --- |";
            row += " yes |";
        }
        [header, divider, row]
    }

    fn page_errors(r: &Rule, text: &str) -> Vec<String> {
        let mut errors = vec![];
        let heading = format!("# {} {}", r.code, r.name);
        if text.lines().next() != Some(heading.as_str()) {
            errors.push(format!("{}: the page must open with `{heading}`", r.code));
        }
        let table: Vec<_> = text
            .lines()
            .skip_while(|l| !l.starts_with("| Category |"))
            .take(3)
            .collect();
        let expected = facts_table(r);
        if table != expected {
            errors.push(format!(
                "{}: the facts table must read {expected:?}, not {table:?}",
                r.code
            ));
        }
        let fixing = text.lines().any(|l| l == "## Fixing");
        if fixing != r.fixable() {
            let wanted = if r.fixable() { "needs" } else { "must not have" };
            errors.push(format!("{}: the page {wanted} a `## Fixing` section", r.code));
        }
        errors
    }

    /// A page of `r` with the given table lines and, when `fixing`, a Fixing section.
    fn page(r: &Rule, table: &[&str], fixing: bool) -> String {
        let fixing = if fixing { "\n## Fixing\n\nRewrite it.\n" } else { "" };
        format!("# {} {}\n\n{}\n{fixing}", r.code, r.name, table.join("\n"))
    }

    #[test]
    fn the_company_check_row_names_the_error_a_finding_carries() {
        let od222 = rule("OD222");
        let header = "| Category | Severity | Series | Needs the index |";
        let divider = "| --- | --- | --- | --- |";
        let row = "| Correctness | Warning, Error with no domain or a false one from saas~12.5, Error from saas~16.4 | saas~12.5 and later | yes |";
        assert_eq!(facts_table(od222), [header, divider, row]);
        assert!(page_errors(od222, &page(od222, &[header, divider, row], false)).is_empty());
        let old = "| Correctness | Warning, Error from saas~16.4 | saas~12.5 and later | yes |";
        assert!(!page_errors(od222, &page(od222, &[header, divider, old], false)).is_empty());
    }

    #[test]
    fn a_fixable_rule_has_a_fix_column_and_a_fixing_section() {
        let od107 = rule("OD107");
        let header = "| Category | Severity | Series | Needs the index | Has a fix |";
        let divider = "| --- | --- | --- | --- | --- |";
        let row = "| Deprecation | Error | 13.0 and later | no | yes |";
        assert_eq!(facts_table(od107), [header, divider, row]);
        assert!(page_errors(od107, &page(od107, &[header, divider, row], true)).is_empty());
        let four = [
            "| Category | Severity | Series | Needs the index |",
            "| --- | --- | --- | --- |",
        ];
        let bare = "| Deprecation | Error | 13.0 and later | no |";
        assert!(!page_errors(od107, &page(od107, &[four[0], four[1], bare], true)).is_empty());
        assert!(!page_errors(od107, &page(od107, &[header, divider, row], false)).is_empty());

        let od101 = rule("OD101");
        let row = "| Security | Error | all | no |";
        assert_eq!(facts_table(od101), [four[0], four[1], row]);
        assert!(page_errors(od101, &page(od101, &[four[0], four[1], row], false)).is_empty());
        let fixed = "| Security | Error | all | no | yes |";
        assert!(!page_errors(od101, &page(od101, &[header, divider, fixed], false)).is_empty());
        assert!(!page_errors(od101, &page(od101, &[four[0], four[1], row], true)).is_empty());
    }

    #[test]
    fn the_fix_table_lists_the_fixable_rules() {
        let text = std::fs::read_to_string(pages().join("../fixing.md")).expect("docs/fixing.md");
        let mut linked: Vec<&str> = text
            .lines()
            .skip_while(|l| *l != "## What has a fix")
            .skip(1)
            .skip_while(|l| !l.starts_with('|'))
            .take_while(|l| l.starts_with('|'))
            .skip(2)
            .filter_map(|l| l.split('|').nth(1))
            .flat_map(|cell| cell.split("](rules/").skip(1))
            .filter_map(|link| link.split_once(".md)").map(|(code, _)| code))
            .collect();
        linked.sort_unstable();
        linked.dedup();
        let mut fixable = FIXABLE.to_vec();
        fixable.sort_unstable();
        assert_eq!(linked, fixable);
    }

    #[test]
    fn only_a_listed_rule_may_carry_its_own_severity() {
        assert!(rule("OD222").may_carry(Severity::Error));
        assert!(!rule("OD222").may_carry(Severity::Info));
        assert!(!rule("OD218").may_carry(Severity::Error));
        assert!(rule("OD307").may_carry(Severity::Error));
    }

    #[test]
    fn every_rule_has_a_page_that_matches_it() {
        let index = std::fs::read_to_string(pages().join("index.md")).expect("docs/rules/index.md");
        let mut errors = vec![];
        for r in RULES {
            match std::fs::read_to_string(pages().join(format!("{}.md", r.code))) {
                Ok(text) => errors.extend(page_errors(r, &text)),
                Err(_) => errors.push(format!("{}: docs/rules/{}.md is missing", r.code, r.code)),
            }
            if !index.contains(&format!("[{0}]({0}.md)", r.code)) {
                errors.push(format!("{}: docs/rules/index.md does not link to the page", r.code));
            }
        }
        assert!(errors.is_empty(), "{}", errors.join("\n"));
    }

    #[test]
    fn every_page_names_a_registered_rule() {
        let stray: Vec<_> = std::fs::read_dir(pages())
            .expect("docs/rules")
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter_map(|name| name.strip_suffix(".md").map(str::to_owned))
            .filter(|stem| stem != "index" && !RULES.iter().any(|r| r.code == stem))
            .collect();
        assert!(stray.is_empty(), "pages for no registered rule: {stray:?}");
    }
}
