//! Rules that need facts from more than one file.

use std::borrow::Cow;
use std::cell::{LazyCell, OnceCell};
use std::collections::BTreeMap;
use std::path::Path;
use std::rc::Rc;
use std::sync::LazyLock;

use globset::GlobSet;
use regex::Regex;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::bundles::{self, XML_IN_BUNDLES};
use crate::csvdata::DATA_TRANSLATIONS;
use crate::facts::{
    AccessRow, ActionFact, ActionValue, ArchAnchor, ArchButton, ArchElement, ArchModifier, ArchSubview, ArchValued,
    ArchWidget, BaseSource, BoxPlace, ClassBase, ClassFact, ComponentTag, CsvCell, DataFacts, Definition,
    DefinitionSource, DomainFact, Enclosing, FieldFact, FieldWrite, Flag, FunctionCall, GuardedRef, ImportFact,
    ImportGuard, JsClass, JsFacts, JsName, Many2oneValue, MethodDef, Migrate, ModelKind, NestedColumn, OptionValue,
    OrmCall, OwlTemplate, Pos, PyFacts, RawDiag, RecordFact, RecordWrite, Refusal, ReportFact, RouteDef, RouteKey,
    RowsClear, RuleFact, ServerFact, Signature, Spanned, SqlColumn, SqlView, Subject, TemplateEntry, UNREAD_TYPE,
    ViewFact, WrittenValue, XmlDef, XmlRef, private_name,
};
use crate::grants::{self, AttachmentGrant, Grant, Grants};
use crate::imports::{AddonImport, Fault, Graph, ROOT};
use crate::index::{
    ACTION_REGISTRY, BASE_MODEL_METHODS, CACHED_MODEL_SINCE, EmptiedAt, Export, FIELD_REGISTRY, FieldDef, FieldInfo,
    Index, JsSpec, JsTarget, PathError, Placed, PropSchema, RELATIONAL_TYPES, SERVICE_REGISTRY, Scope, Status,
    SubviewAt, TOUR_REGISTRY, TagFix, VIEW_WIDGET_REGISTRY, ViewTree, asset_glob_set, base_model_value,
    cached_model_method, cached_model_value, dated_member, full_id, in_static, js_lookup, js_url, loaded_data, located,
    located_spec, normal_parts, wildcard,
};
use crate::mentions::HOOK_PREFIXES;
use crate::module_state::UPGRADE_DIRS;
use crate::project::{
    ASSET_EXTENSIONS, Loading, Module, SourceFile, builds_models, code_loaded, loading, names_models_at_runtime,
};
use crate::routing::{ClassAt, Endpoint, Origin};
use crate::rules::{Severity, rule};
use crate::series::{self, Series};
use crate::xml::{LOCATOR, QWEB, TEMPLATE_VIEWS, UNKNOWN_CONTEXT};
use crate::{domain, flows, manifest, modifier, module_state, po, python};

/// The directory of IoT box drivers and interfaces. The box downloads a zip of the
/// `iot_handlers/*/*` of every installed module from the server's `iot` module (18.0
/// `addons/hw_drivers/tools/helpers.py:503-522`) and loads each file by its path (`:532-547`), so
/// no import reaches them.
const IOT_DIR: &str = "iot_handlers";

/// The first series that serves a route method whose override drops `@route()`, decorating the
/// override itself and logging a warning (347a3ccf763c, 18.0 `odoo/http.py:843-845`). Before it
/// Odoo skips the method, as far back as 9.0.
const ROUTE_REDECORATED: Series = Series { major: 15, minor: 3 };

/// The decorators that leave a hook method to run only by its name. `api.onchange` runs it by the
/// fields it lists, and any other may register it elsewhere.
const NAMED_HOOK_DECORATORS: &[&str] = &[
    "api.depends",
    "api.depends_context",
    "api.model",
    "api.multi",
    "api.one",
    "api.returns",
];

/// Types a One2many's inverse may have: an Integer holds the id of a `res_model`/`res_id` pair, and
/// an unread type cannot be judged.
const INVERSE_TYPES: &[&str] = &["Many2one", "Many2oneReference", "Integer", UNREAD_TYPE];

/// The longest identifier PostgreSQL keeps, which Odoo checks a relation table name against.
const PG_NAME_MAX: usize = 63;

/// Directories whose XML and CSV files are not meant to be listed in the manifest.
const UNLISTED_DIRS: &[&str] = &["tests", "i18n", "migrations", "upgrades", "doc", "docs", "examples"];

/// Names 17.0 lets a modifier read with a deprecation warning, and saas~17.1 no longer does.
const ACTIVE_NAMES: &[&str] = &["active_id", "active_ids", "active_model"];
const ACTIVE_NAMES_UNTIL: Series = Series { major: 17, minor: 1 };

/// View types whose arch elements list every field the view has. The others also take fields from
/// attributes, as a calendar does from `date_start`.
const VIEW_FIELD_KINDS: &[&str] = &["form", "tree", "kanban"];

/// The one subview with fields its `<field>` elements do not list: Odoo checks a graph on those alone
/// (18.0 `odoo/addons/base/models/ir_ui_view.py:1542-1548`), and any tag it does not nest
/// (`:1614-1621`) on the outer view.
const ATTRIBUTE_SUBVIEW: &str = "calendar";

/// View types Odoo generates for any model. `activity` and `tree` are not: `ACTIVITY_IN_MAIL` and
/// `TREE_RENAMED` say why.
const GENERATED_VIEWS: &[&str] = &["form", "search", "list", "pivot", "kanban", "graph"];

/// Fields Odoo's generated calendar takes its start from, after the model's `_date_name`.
const CALENDAR_STARTS: &[&str] = &["date", "date_start", "x_date", "x_date_start"];

/// Fields Odoo's generated calendar takes its end or its duration from.
const CALENDAR_STOPS: &[&str] = &[
    "date_stop",
    "date_end",
    "x_date_stop",
    "x_date_end",
    "date_delay",
    "planned_hours",
    "x_date_delay",
    "x_planned_hours",
];

/// 18.0 and 19.0 refuse to generate a calendar without a stop (18.0
/// `odoo/addons/base/models/ir_ui_view.py:2575-2582`), saas~19.1 does not (20.0 `:2957-2958`).
const CALENDAR_STOP_OPTIONAL: Series = Series { major: 19, minor: 1 };

/// The first series that reads a false value written to an x2many as a clear (`9920f20e4c77`,
/// 18.0 `odoo/fields.py:4589-4590`). Through saas~12.4 Odoo writes nothing for it.
const FALSE_CLEARS: Series = Series { major: 12, minor: 5 };

/// The first series whose `activity` default comes with `mail` (`b2de618f9ff9`), so a model outside
/// it has none (18.0 `odoo/addons/base/models/ir_ui_view.py:2711`), and whose client searches
/// `activity_ids` (18.0 `addons/mail/static/src/views/web/activity/activity_model.js:10`). From
/// saas~11.5 up to here `BaseModel` gives the default, and before saas~11.2 the client drops the
/// type. saas~11.2 to 11.4 load it with no default, which the rule leaves unreported.
const ACTIVITY_IN_MAIL: Series = Series { major: 12, minor: 4 };

/// The first series whose activity view reads its column labels from the `activity_state` field
/// (`97cc94269d98`, 18.0 `addons/mail/static/src/views/web/activity/activity_renderer.js:75`), so
/// opening it fails on a model without that field. The 16.0 renderer hard-codes the labels.
const ACTIVITY_STATE_READ: Series = Series { major: 16, minor: 1 };

/// The first series that names the `tree` type `list` (`e401171c804b`): no view can be a tree (18.0
/// `odoo/addons/base/models/ir_ui_view.py:153-160`), nothing generates one, and the client refuses
/// a type it has no view info for
/// (`addons/web/static/src/webclient/actions/action_service.js:1163-1178`).
const TREE_RENAMED: Series = Series { major: 18, minor: 0 };

/// The first series whose client asks the server for each view by the kind the action lists, which
/// fails on a kind with no view (18.0 `odoo/addons/base/models/ir_ui_view.py:2710-2713`), since
/// `6c57935443d2` and `002660a9b05c`. Through 9.saas~10 the view class asks for its own
/// `view_type`.
const VIEWS_BY_ACTION_KIND: Series = Series { major: 9, minor: 11 };

/// The first series that validates a record rule's domain when it writes one (18.0
/// `odoo/addons/base/models/ir_rule.py:63-72`). 14.0 evaluates it only when a query applies the rule,
/// so only the last write can fail.
const RULE_DOMAIN_VALIDATED: Series = Series { major: 15, minor: 0 };

/// The first series that looks the fields of a view's domains and `group_by` up on their model
/// (`aae1d5782968`, `_get_server_domain_variables`), and those of a string `domain` on a field the
/// view lets a user edit. Before it a domain names only what the view must hold.
const VIEW_DOMAIN_VALIDATED: Series = Series { major: 13, minor: 1 };

/// The first series whose access check reads the rows of a transient model (`6d8688bb124d`; saas~13.1
/// lets every user through).
const TRANSIENT_ACCESS: Series = Series { major: 13, minor: 2 };

/// The first series that gives a child action the model of its parent as it creates the child
/// (`45a5562fc41b`; 20.0 `odoo/addons/base/models/ir_actions.py:696-700`). `write` leaves the model
/// alone (`:714-717`), so this says nothing of a child linked after its creation. The same commit
/// makes `child_ids` a one2many, the only type of field whose nested records Odoo creates.
pub(crate) const CHILD_ACTION_MODEL: Series = Series { major: 18, minor: 2 };

/// The first series whose server action defaults to `object_write` (18.0
/// `odoo/addons/base/models/ir_actions.py:548`), where 10.0 defaults to `code`. `c56b74622141`
/// changed it on 10.saas~15, which no `Series` names.
const OBJECT_WRITE_DEFAULT: Series = Series { major: 11, minor: 0 };

/// The first series whose server action requires `state` and gives it no default (`46cf1dc327cb`;
/// 20.0 `odoo/addons/base/models/ir_actions.py:591-598`), so a record created without it fails to
/// load. A cron still defaults to `code`.
const STATE_REQUIRED: Series = Series { major: 18, minor: 3 };

/// The first series with a constraint that compiles the `code` of a server action on each write
/// (18.0 `odoo/addons/base/models/ir_actions.py:772-777`, 20.0 `:962-967`). 9.saas~12 adds it,
/// which no `Series` names. 9.0 has none: only running the action compiles it.
const CODE_CONSTRAINT: Series = Series { major: 10, minor: 0 };

/// The first series whose cron has `code`, through its delegated server action (18.0
/// `odoo/addons/base/models/ir_cron.py:68-70`, 20.0 `:108-110`). 10.saas~14 delegates first, which
/// no `Series` names. Below it Odoo drops the field, so nothing compiles or runs.
const CRON_CODE: Series = Series { major: 11, minor: 0 };

/// The first series whose `Registry` has no `__call__` (`e6f99537f3aa`; 18.0 has it at
/// `odoo/modules/registry.py:236`, and saas~18.4 keeps it), so calling `model.pool` fails.
const REGISTRY_UNCALLABLE: Series = Series { major: 19, minor: 0 };

/// The first series without `ir.model.access`: base loads `ir.access.csv` (20.0
/// `odoo/addons/base/__manifest__.py:81`) where saas~19.3 loads `ir.model.access.csv`, as 18.0 does
/// (`:75`). The loader calls `env[model]` on the model of the file name (20.0
/// `odoo/tools/convert.py:739-740,771`), so loading an `ir.model.access` row fails.
const IR_ACCESS: Series = Series { major: 19, minor: 4 };

/// The first series without `ir.property` (`de302c2d3630`, in none of saas~17.1 to saas~17.4).
const IR_PROPERTY_GONE: Series = Series { major: 18, minor: 0 };

/// The first series whose import takes a column `field.property`, on a properties field
/// (`2a3466e8f86b`, in none of saas~17.1 to saas~17.4; 18.0 `odoo/models.py:1485-1501`).
const PROPERTY_COLUMNS: Series = Series { major: 18, minor: 0 };

/// The first series where a data file that writes a properties field of an existing record keeps
/// the properties it does not name (`2a3466e8f86b`, the commit of `PROPERTY_COLUMNS`; 18.0
/// `odoo/models.py:5437`, 20.0 `odoo/orm/models.py:4609`).
const PROPERTIES_MERGE: Series = PROPERTY_COLUMNS;

/// The first series where a root with `auto_sequence` writes the `sequence` a `<record>` leaves out
/// (`b83c4fff3453`, in none of saas~16.1 to saas~16.4; 18.0 `odoo/tools/convert.py:439-442`, 20.0
/// `:472-475`).
const AUTO_SEQUENCE: Series = Series { major: 17, minor: 0 };

/// The first series that loads the rows of a CSV file in one batch (`d5b687a48ffb`). Two rows that
/// create one id then insert it twice, and PostgreSQL refuses: Odoo logs an error and loads the
/// rows one by one (18.0 `odoo/models.py:1357-1380`,
/// `odoo/addons/base/models/ir_model.py:2394-2422`).
const CSV_BATCH: Series = Series { major: 11, minor: 5 };

/// The first series with `ir.actions.report`. Through 10.0 the model is `ir.actions.report.xml`, and
/// a `render_html` replaces the template.
const REPORT_MODEL: Series = Series { major: 11, minor: 0 };

/// The first series whose loader makes a `<template>` of a `theme_` module a `theme.ir.ui.view`
/// (`c0968e68eda5`, 18.0 `odoo/tools/convert.py:470-473`, 20.0 `:506-509`).
const THEME_VIEWS: Series = Series { major: 11, minor: 5 };

/// The first series that asserts a `model_field` as it sets the field up (`37d701c153fe`, in no saas
/// branch). Before, only a run reads it.
const MODEL_FIELD_ASSERTED: Series = Series { major: 20, minor: 0 };

/// The first series whose import compares a Selection cell in any case (18.0
/// `odoo/addons/base/models/ir_fields.py:489`, 20.0 `:476`). saas~14.2 compares it exactly.
const CSV_ANY_CASE: Series = Series { major: 14, minor: 3 };

/// The first series that keeps a selection's values in `_selection`, empty for a tuple, so a write
/// checks nothing (18.0 `odoo/fields.py:2932-2940`, `:3052-3053`). Before, a write reads the values
/// from the field, tuple included.
const TUPLE_UNCHECKED: Series = Series { major: 17, minor: 2 };

/// The first series whose `selection_add` takes a tuple as its base (20.0
/// `odoo/orm/fields_selection.py:110`). Before, 18.0 `odoo/fields.py:2932` leaves the tuple no
/// values, so the `selection_add` fails (`:2948-2949`).
const TUPLE_LISTED: Series = Series { major: 18, minor: 1 };

/// The first series that ignores the `selection_add` of a field with a single definition (18.0
/// `odoo/fields.py:2919-2920`). Before, Odoo applies the `selection_add` of every definition.
const LONE_ADD_IGNORED: Series = Series { major: 14, minor: 4 };

/// The first series that labels a one-item `selection_add` entry from the values the field has
/// before the ondelete check (20.0 `odoo/orm/fields_selection.py:132`). Before, Odoo looks the label
/// up after that check (18.0 `odoo/fields.py:2989`); either way a new value raises a KeyError.
const UNLABELLED_LOOKUP: Series = Series { major: 19, minor: 3 };

/// The first series that looks up the label of a one-item `selection_add` entry as its definition
/// applies (18.0 `odoo/fields.py:2988-2991`). Before, Odoo collects the labels of every definition
/// and looks them up once all have applied, so a later definition may label the value.
const LABELS_PER_DEFINITION: Series = Series { major: 17, minor: 2 };

/// The first series that takes a tuple as a `selection_add` (20.0
/// `odoo/orm/fields_selection.py:127`). Before, Odoo asserts a list (18.0 `odoo/fields.py:2946-2947`).
const TUPLE_ADDED: Series = Series { major: 19, minor: 4 };

/// The first series that reads a lone definition's tuple into `_selection`, so a write checks it
/// (20.0 `odoo/orm/fields_selection.py:102-113`, `:180`). From `TUPLE_LISTED`, saas~19.2 returns
/// before that for a lone definition: only several definitions or a field from another model get
/// there, which `listed_values` cannot tell apart from a lone one.
const TUPLE_CHECKED: Series = Series { major: 19, minor: 3 };

/// The first series that serves assets from `static/` alone: it globs only under `<addon>/static/`
/// (18.0 `odoo/addons/base/models/ir_asset.py:352-353`, 20.0 `:345-346`), where saas~16.2 serves a
/// script or a style from anywhere in the module and XML only from `static/`.
const STATIC_ASSETS: Series = Series { major: 16, minor: 3 };

/// The bundles that are templates up to saas~14.2, and from saas~14.3 only the manifest's `assets`
/// declares (18.0 `addons/web/__manifest__.py:45`, `:162` for the two that 18.0 keeps).
const BUNDLE_TEMPLATES: [&str; 3] = ["web.assets_backend", "web.assets_common", "web.assets_frontend"];

/// The series whose loader reads `<report>` as a write to `ir.actions.report`. 18446f23f11e removes
/// the tag and its reader `_tag_report` in saas~16.1.
const REPORT_TAG: &str = ">=11.0,<saas~16.1";

/// A name a modifier reads, with the view it sits in and the field it must find on `owner`.
struct ModifierName<'a> {
    model: &'a str,
    view: &'a ViewFact,
    kind: &'a str,
    attr: &'a str,
    name: &'a str,
    owner: String,
    field: &'a str,
    /// The subview steps left after each `parent.`: the level whose fields Odoo checks the name on.
    level: Vec<String>,
    /// The subviews the modifier's own arch shows, which take precedence over `ViewTree::subviews`.
    arch_subviews: &'a [ArchSubview],
    /// The field a spec locates for the modifier, which may match in any subview under the steps
    /// before it.
    locator: Option<(&'a [String], &'a str)>,
    /// The field a spec locates to put the modifier's element beside or inside, with the steps
    /// before it, when the name reads that element's own level.
    landing: Option<(&'a [String], &'a str)>,
    /// Where the modifier's spec starts, as `ArchSubview::spec`.
    spec: Option<Pos>,
}

pub struct Out<'m> {
    pub diags: Vec<(&'m Path, RawDiag)>,
}

impl<'m> Out<'m> {
    fn push(&mut self, path: &'m Path, code: &'static str, pos: Pos, message: impl Into<String>) {
        self.diags.push((path, RawDiag::new(code, pos, message)));
    }
}

pub fn check_module<'m>(index: &Index<'m>, mi: usize, series: Option<Series>) -> Vec<(&'m Path, RawDiag)> {
    let module = &index.modules[mi];
    let mut out = Out { diags: vec![] };
    manifest_files(module, &mut out);
    manifest_keys(module, series, &mut out);
    upgrade_folders(module, series, &mut out);
    upgrade_scripts(module, series, &mut out);
    unmatched_assets(module, series, &mut out);
    unread_template_lists(module, series, &mut out);
    bundle_templates(module, &mut out);
    unloaded_files(module, series, &mut out);
    unimported_files(index, mi, &mut out);
    let scope = index.scope(mi);
    let repeats = Repeats {
        index,
        module,
        scope: &scope,
        series,
    };
    ids_repeated_in_a_file(&repeats, &mut out);
    ids_repeated_across_files(&repeats, &mut out);
    same_module_xmlids(index, mi, series, &mut out);
    shadowed_members(index, module, series, &mut out);
    legacy_hook_rollbacks(module, series, &mut out);
    cache_key_names(module, series, &mut out);
    import_patches(index, module, &mut out);
    imported_base_shortcuts(index, mi, &mut out);
    public_writes(index, mi, series, &mut out);
    refused_server_code(index, mi, series, &mut out);
    refused_file_names(index, mi, series, &mut out);
    removed_escapes(index, mi, &mut out);
    raw_outputs(index, mi, series, &mut out);
    renamed_lists(index, mi, &mut out);
    dropped_markup(index, mi, &mut out);
    template_messages(module, series, &mut out);
    for (_, file) in es_modules(index, mi, series) {
        if let Some(e) = &file.facts.syntax_error {
            out.push(&file.path, "OD000", e.pos, e.value.clone());
        }
    }
    let scripts = module.js.iter().enumerate().filter(|(fi, _)| index.js_loaded(mi, *fi));
    for (_, file) in scripts.filter(|&(fi, _)| !index.js_test(mi, fi)) {
        loaded_script(index, &scope, series, &mut out, file);
    }
    // Odoo's own rows are needed to tell that none grants, so without `base` nothing does.
    let grants = index
        .has_base
        .then(|| Grants::of(index, &scope, series, reads_model_access(series)));
    let grant = grants.as_ref().map(AttachmentGrant::of).unwrap_or_default();
    granted_attachments(module, grant, &mut out);
    flows::check(index, mi, &scope, grant, &mut out);
    if let Some(grants) = grants {
        let setup = index.setup_scope(mi);
        let installs = index.install_scope(mi, series, false);
        let loaded = index.loaded_scope(mi, &scope, &installs);
        let own = ModuleScope::of(index, mi, scope);
        let ctx = Ctx::new(index, &own, &setup, &installs, &loaded, series, &grants);
        ctx.dependencies(&mut out);
        ctx.addon_imports(&mut out);
        ctx.python(&mut out);
        ctx.routes(&mut out);
        ctx.registry(&mut out);
        ctx.data(&mut out);
        for (fi, file) in es_modules(index, mi, series) {
            ctx.es_module_file(&mut out, fi, file);
        }
        for (fi, file) in legacy_scripts(index, mi, series) {
            ctx.legacy_script(&mut out, fi, file);
        }
        ctx.templates(&mut out, mi);
    }
    out.diags
}

/// Whether Odoo serves the controllers of a file of a module: those of `tests/` only run with the
/// tests, and upgrade scripts are no module code.
fn served(rel: &str) -> bool {
    let dir = rel.split('/').next().unwrap_or_default();
    dir != "tests" && !UPGRADE_DIRS.contains(&dir)
}

/// The paths a route spells out, none when it leaves them to the route it overrides or computes
/// one of them.
fn literal_urls(route: &RouteDef) -> &[String] {
    match &route.urls {
        RouteKey::Given(urls) => urls,
        RouteKey::Absent | RouteKey::Unknown => &[],
    }
}

/// The endpoints Odoo builds of the controllers a module sees, by each literal path, for OD231.
struct Paths<'t> {
    endpoints: Vec<Endpoint<'t>>,
    by_url: FxHashMap<&'t str, Vec<usize>>,
}

impl<'t> Paths<'t> {
    fn of(endpoints: Vec<Endpoint<'t>>) -> Self {
        let mut by_url: FxHashMap<&str, Vec<usize>> = FxHashMap::default();
        for (i, endpoint) in endpoints.iter().enumerate() {
            for url in endpoint.urls {
                by_url.entry(url).or_default().push(i);
            }
        }
        Self { endpoints, by_url }
    }

    /// OD231 on each path of an endpoint that another endpoint serves too, at each route of
    /// `module` that `bringers` blames, as the route and the message. Each clash is reported once,
    /// where `outranks` leaves it.
    fn shadowed(&self, index: &Index, module: &str) -> Vec<(Origin<'t>, String)> {
        let mut found = vec![];
        let mut reported = FxHashSet::default();
        for ours in &self.endpoints {
            for url in ours.urls {
                for theirs in self.rivals(ours, url) {
                    let their_bringers = bringers(theirs, ours);
                    for origin in bringers(ours, theirs).into_iter().filter(|o| o.at.addon == module) {
                        let outranked = their_bringers.iter().any(|&other| outranks(index, other, origin));
                        if !outranked && reported.insert((std::ptr::from_ref(origin.route), url)) {
                            found.push((origin, shadow_message(url, their_bringers[0])));
                        }
                    }
                }
            }
        }
        found
    }

    /// The endpoints that serve `url` besides `ours`: they share no route with it, and a request
    /// method may reach either.
    fn rivals<'p>(&'p self, ours: &'p Endpoint<'t>, url: &str) -> impl Iterator<Item = &'p Endpoint<'t>> {
        let shares = |theirs: &Endpoint| {
            ours.origins
                .iter()
                .any(|o| theirs.origins.iter().any(|t| std::ptr::eq(o.route, t.route)))
        };
        self.by_url[url]
            .iter()
            .map(|&i| &self.endpoints[i])
            .filter(move |theirs| !shares(theirs) && overlap(ours.methods.as_ref(), theirs.methods.as_ref()))
    }
}

/// The routes of `ours` that bring its clash with `theirs` in: those that widen its methods from a
/// set `theirs` did not reach, else the routes that give its paths.
fn bringers<'t>(ours: &Endpoint<'t>, theirs: &Endpoint<'t>) -> Vec<Origin<'t>> {
    let widened: Vec<_> = ours
        .widened
        .iter()
        .filter(|w| !reaches(theirs, w.origin.at.addon, w.before.as_ref()))
        .map(|w| w.origin)
        .collect();
    if widened.is_empty() {
        ours.origins.clone()
    } else {
        widened
    }
}

/// Whether `methods` reach `theirs` as it stood before the overrides of `addon`: the methods
/// before its widenings there, else those it serves. Two widenings of one module that clash only
/// with each other then each bring the clash in, while a widening below a module that widened
/// `theirs` finds the clash that module brought in already there.
fn reaches(theirs: &Endpoint, addon: &str, methods: Option<&Option<Vec<String>>>) -> bool {
    let mut own = theirs.widened.iter().filter(|w| w.origin.at.addon == addon).peekable();
    if own.peek().is_none() {
        return overlap(methods, theirs.methods.as_ref());
    }
    own.any(|w| overlap(methods, w.before.as_ref()))
}

/// OD231's message for a path that `other`, a route bringing in the other endpoint, serves too.
fn shadow_message(url: &str, other: Origin) -> String {
    format!(
        "path '{url}' is also routed by {}.{} in module {}, so one of the two hides the other",
        other.at.class.name, other.route.method, other.at.addon
    )
}

/// Whether a clash between two routes is reported at `other` rather than at `origin`: of one
/// module, the later route, and of two, the one that sees the other and loads after it, so the
/// module that brings the clash in.
fn outranks(index: &Index, other: Origin, origin: Origin) -> bool {
    if other.at.addon == origin.at.addon {
        return (other.at.rel, other.route.pos) > (origin.at.rel, origin.route.pos);
    }
    let (Some(&theirs), Some(&ours)) = (index.by_name.get(other.at.addon), index.by_name.get(origin.at.addon)) else {
        return false;
    };
    index.sees(theirs, ours) && index.loads_before(ours, theirs)
}

/// Whether a request may take either of two lists of methods, `None` inside letting every method
/// through. Methods the scan does not read may be any, so they overlap none.
fn overlap(a: Option<&Option<Vec<String>>>, b: Option<&Option<Vec<String>>>) -> bool {
    match (a, b) {
        (Some(Some(a)), Some(Some(b))) => a.iter().any(|m| b.iter().any(|n| m.eq_ignore_ascii_case(n))),
        (Some(_), Some(_)) => true,
        _ => false,
    }
}

/// OD229's message: what the override of `method` refuses of the parent definition of `module`.
fn refusal_message(method: &str, module: &str, parent: &Signature, refusal: &Refusal) -> String {
    let parent = format!("{} in module {module}", parent.spelled(method));
    match refusal {
        Refusal::Lost(p) => format!(
            "this override takes no '{}' by position, which {parent} requires, so a call that passes it fails",
            p.name
        ),
        Refusal::Required(p) => format!(
            "this override requires '{}', which {parent} does not take, so a call made for the parent fails",
            p.name
        ),
        Refusal::Keyword(p) => format!(
            "this override takes no keyword '{}', which {parent} takes, so a call that passes it fails",
            p.name
        ),
    }
}

/// OD230: whether Odoo could run `name` as the hook its prefix says, by what it passes after the
/// records. A field's search method gets the operator and the value (18.0 `odoo/fields.py:1504`), a
/// compute, an inverse and an `@api.onchange` method nothing (`:1500`, 20.0
/// `odoo/orm/models.py:4453`), and through 11.0 a view's `on_change` attribute whatever it spells.
/// A `def` no such call fits is a helper that only shares the prefix.
fn runs_as_hook(name: &str, signature: Option<&Signature>) -> bool {
    let Some(prefix) = HOOK_PREFIXES.iter().find(|p| name.starts_with(**p)) else {
        return false;
    };
    let count = match *prefix {
        "onchange_" => return true,
        "_search_" => 2,
        _ => 0,
    };
    signature.is_some_and(|s| s.takes_positional(count))
}

/// Whether Odoo ignores the access rows of a model of this kind.
fn ignores_access(kind: Option<ModelKind>, series: Option<Series>) -> bool {
    kind == Some(ModelKind::Transient) && series.is_some_and(|s| s < TRANSIENT_ACCESS)
}

/// Whether a module of `series` can load a row of `ir.model.access`: an unknown series may.
fn reads_model_access(series: Option<Series>) -> bool {
    series.is_none_or(|s| s < IR_ACCESS)
}

/// OD401's message for `model`. An `ir.access` row without a group only restricts, so the message
/// asks for a group where the series reads `ir.access`.
fn no_access_message(model: &str, series: Option<Series>) -> String {
    if reads_model_access(series) {
        format!("model '{model}' has no ir.model.access rule, so only the superuser can use it")
    } else {
        format!("model '{model}' has no ir.access rule with a group, so only the superuser can use it")
    }
}

/// Whether a model's `name` holds a callable object in `series`, so calling it needs no method: an
/// `Environment` on every series, and a `Registry` before `REGISTRY_UNCALLABLE`, which an unknown
/// series may be. Only code running on records needs this: no series lets a button call them, and
/// a `<function>` that can, from saas~18.1, gains nothing by it, so `method_gap` still reports both.
fn callable_attr(name: &str, series: Option<Series>) -> bool {
    name == "env" || (name == "pool" && series.is_none_or(|s| s < REGISTRY_UNCALLABLE))
}

/// What OD402 says of a row of `module`, if it writes for public or portal users.
fn public_write_message(row: &AccessRow, module: &str, series: Option<Series>) -> Option<String> {
    if let Some(group) = &row.public_write {
        return Some(format!(
            "{group} gets write, create or unlink on {}; public and portal access should be read-only and go through controllers",
            row.model
        ));
    }
    let everyone = row.group.as_ref().is_some_and(|g| {
        let group = full_id(module, g);
        group == grants::EVERYONE && grants::public_group(&group, series)
    });
    if everyone && row.grants.writes() {
        return Some(format!(
            "base.group_everyone, public and portal users included, gets write, create or unlink on {}; public and portal access should be read-only and go through controllers",
            row.model
        ));
    }
    row.global_write.then(|| {
        format!(
            "no group limits this row, so every user, public and portal included, gets write, create or unlink on {}; name a group",
            row.model
        )
    })
}

/// What OD503 says of `dep`, a module the scan does not index, given how the Odoo of the
/// dependent's series takes its manifest when odooscan rejects it, and otherwise whether the
/// manifest sets `installable` to false. Odoo records such a module `uninstallable`, a state its
/// dependents' dependency rows take, and installing one raises only on an `unknown` dependency,
/// yet the graph leaves the dependent out (18.0 `odoo/addons/base/models/ir_module.py:812`,
/// `:1037`, `:391-396`, `odoo/modules/graph.py:85-104`; 20.0 `ir_module.py:835`, `:1089`,
/// `:388-396`, `odoo/modules/module_graph.py:257-269`). None when that Odoo reads an installable
/// manifest odooscan rejects, since the notice on that manifest names the gap.
fn unknown_dependency(dep: &str, rejected: Option<manifest::Taken>, uninstallable: bool) -> Option<String> {
    let retired = || format!("module '{dep}' is not installable: its manifest sets installable to False");
    match rejected {
        Some(taken) if !taken.reads => Some(format!("Odoo cannot read the manifest of module '{dep}'")),
        Some(taken) if !taken.installable => Some(retired()),
        Some(_) => None,
        None if uninstallable => Some(retired()),
        None => Some(format!("module '{dep}' is not on the addons path")),
    }
}

/// OD402 on the rows that write for public or portal users, in the files Odoo loads. A row with no
/// group of an id written twice may hold another value in the database. A plain `model_id` cell may
/// also hold the model's description, which finds no kind, so that row reports.
fn public_writes<'m>(index: &Index<'m>, mi: usize, series: Option<Series>, out: &mut Out<'m>) {
    let module = &index.modules[mi];
    let scope = index.scope(mi);
    let rewritten = |id: &String| index.xmlid_defs(&full_id(&module.name, id), series).len() > 1;
    let kind = |row: &AccessRow| {
        let id = full_id(&module.name, &row.model);
        let model = if row.by_name {
            Some(row.model.as_str())
        } else {
            index.model_of_xmlid(&id)
        };
        model.and_then(|m| index.kind(m, &scope))
    };
    let replaced = !reads_model_access(series);
    for file in loaded_data(module, series) {
        let rows = file.facts.access.iter().filter(|r| !(replaced && r.model_access));
        let rows = rows.filter(|r| !(r.global_write && r.id.as_ref().is_some_and(rewritten)));
        for row in rows.filter(|r| !ignores_access(kind(r), series)) {
            if let Some(message) = public_write_message(row, &module.name, series) {
                out.push(&file.path, "OD402", row.pos, message);
            }
        }
    }
}

/// OD319 on the code of what the manifest loads. Only a loaded record reaches what compiles it, and
/// compiling needs no index, so this runs without base. Below `CODE_CONSTRAINT` a demo write may be
/// what makes the action run the code of a data file.
fn refused_server_code<'m>(index: &Index<'m>, mi: usize, series: Option<Series>, out: &mut Out<'m>) {
    let module = &index.modules[mi];
    let scope = index.scope(mi);
    let demo_scope = scope.in_demo();
    for file in module.data.iter().filter(|f| f.rank.is_some()) {
        let scope = if file.demo { &demo_scope } else { &scope };
        for server in &file.facts.servers {
            let Some(refused) = &server.refused else { continue };
            let writes = server_writes(index, mi, server);
            let refusal = |scope: &Scope| {
                let held = || runs_held_code(index, scope, series, server, &writes);
                let when = code_refusal(series, server.cron, held)?;
                Some(format!("Odoo refuses this code {when}: {}", refused.value))
            };
            let demo_refusal = || {
                let loads = server_loads(index, &demo_scope, series, &writes);
                refusal(&demo_scope).filter(|_| loads).map(with_demo)
            };
            if let Some(message) = refusal(scope).or_else(demo_refusal) {
                out.push(&file.path, "OD319", refused.pos, message);
            }
        }
    }
}

/// When Odoo refuses broken code, if ever. From `CODE_CONSTRAINT` every write compiles, whatever the
/// `state`, or from `CRON_CODE` on a cron. Below that only running compiles, so `held` must say the
/// record runs that code. An unknown series may be on either side, so it takes every write.
fn code_refusal(series: Option<Series>, cron: bool, held: impl FnOnce() -> bool) -> Option<&'static str> {
    let gate = if cron { CRON_CODE } else { CODE_CONSTRAINT };
    match series {
        Some(series) if series >= gate => Some("when it loads the record"),
        Some(_) => held().then_some("when the action runs"),
        None => Some("when it loads the record from 10.0, or when the action runs below it"),
    }
}

/// The message for what only a database with demo data breaks. A module may install without its
/// demo files, so a finding on a data file names that state where the data alone works.
fn with_demo(message: String) -> String {
    format!("with demo data, {message}")
}

/// `creator_write`, None also when a CSV row creates the record, as `writes` does not tell what
/// that gave.
fn creator<'w, T>(
    index: &Index,
    scope: &Scope,
    writes: &'w [Placed<T>],
    id: fn(&T) -> Option<&String>,
) -> Option<&'w Placed<T>> {
    let first = creator_write(index, scope, writes, id)?;
    let Some(id) = id(&first.fact) else {
        return Some(first);
    };
    let id = full_id(&index.modules[first.module].name, id);
    let mut records = index.value_writes.get(&id).into_iter().flatten();
    let from_csv = records.find(|w| scope.reads(w)).is_some_and(|w| w.fact.csv);
    (!from_csv).then_some(first)
}

/// The write of `writes` that creates their record in the state `scope` reads, None when another
/// module creates it.
fn creator_write<'w, T>(
    index: &Index,
    scope: &Scope,
    writes: &'w [Placed<T>],
    id: fn(&T) -> Option<&String>,
) -> Option<&'w Placed<T>> {
    let first = writes.iter().find(|w| scope.reads(w))?;
    let own = id(&first.fact).is_none_or(|id| own_id(&index.modules[first.module], id));
    own.then_some(first)
}

/// Whether `writes` can load in the state `scope` reads, as no database holds the action otherwise:
/// the write that creates it gives what Odoo requires and has no default for, and no write gives a
/// `state` Odoo refuses. From `CHILD_ACTION_MODEL` a child takes the `model_id` of its parent.
fn server_loads(index: &Index, scope: &Scope, series: Option<Series>, writes: &[Placed<&ServerFact>]) -> bool {
    let parented = |s: &ServerFact| s.parent.is_given() && series.is_some_and(|s| s >= CHILD_ACTION_MODEL);
    let stated = |s: &ServerFact| s.cron || s.state.is_given() || series.is_some_and(|s| s < STATE_REQUIRED);
    let complete = |s: &ServerFact| (s.model.is_given() || parented(s)) && stated(s);
    let refused = |s: &ServerFact| refuses_literal(index, series, ("ir.actions.server", "state"), &s.state);
    creator(index, scope, writes, |s| s.id.as_ref()).is_none_or(|w| complete(w.fact))
        && !writes.iter().any(|w| scope.reads(w) && refused(w.fact))
}

/// Whether OD322 refuses `value` for the field `name` of `model`.
fn refuses_literal(index: &Index, series: Option<Series>, (model, name): (&str, &str), value: &ActionValue) -> bool {
    let ActionValue::Literal(text) = value else {
        return false;
    };
    refuses_choice(series, &index.field_defs(model, name, None), &text.value, false)
}

/// The writes to the record of `server` in load order, `server` alone when it has no id.
fn server_writes<'m>(index: &Index<'m>, mi: usize, server: &'m ServerFact) -> Vec<Placed<&'m ServerFact>> {
    let id = server.id.as_ref().map(|id| full_id(&index.modules[mi].name, id));
    let writes = id.and_then(|id| index.server_writes.get(&id));
    let own = || {
        vec![Placed {
            module: mi,
            demo: false,
            fact: server,
        }]
    };
    writes.map_or_else(own, Vec::clone)
}

/// Whether the record of `server` still holds its code and runs it, each field holding the last value
/// `scope` gave it: what a module depending on this one replaces later does not mend a database
/// without that module. A cron runs code without saying so, from `CRON_CODE`, and so does a server
/// action `created_as_code`.
fn runs_held_code<'m>(
    index: &Index<'m>,
    scope: &Scope,
    series: Option<Series>,
    server: &'m ServerFact,
    writes: &[Placed<&'m ServerFact>],
) -> bool {
    if server.cron && series.is_some_and(|s| s < CRON_CODE) {
        return false;
    }
    let last = || writes.iter().rev().filter(|w| scope.reads(w));
    let holds = last()
        .find(|w| w.fact.writes_code)
        .is_some_and(|w| std::ptr::eq(w.fact, server));
    let runs = last().find_map(|w| w.fact.runs_code());
    holds && runs.unwrap_or(server.cron || created_as_code(index, scope, series, writes))
}

/// Whether `writes` create the action on a series that fills an unset `state` with `code`. A first
/// write to another module's action creates nothing: the action may hold any state, and an update
/// leaves it. An unknown series may be on either side of `OBJECT_WRITE_DEFAULT`.
fn created_as_code<'m>(
    index: &Index<'m>,
    scope: &Scope,
    series: Option<Series>,
    writes: &[Placed<&'m ServerFact>],
) -> bool {
    series.is_some_and(|s| s < OBJECT_WRITE_DEFAULT) && creator_write(index, scope, writes, |s| s.id.as_ref()).is_some()
}

/// Whether a module of `series` reads a write to a report: a series it cannot tell gets no `<report>`.
fn reads_report(series: Option<Series>, tag: bool) -> bool {
    match series {
        Some(series) if tag => series::matches(REPORT_TAG, series),
        Some(series) => series >= REPORT_MODEL,
        None => !tag,
    }
}

/// The writes that give the record of `report` its fields once `scope` has loaded, in load order.
/// What a module depending on this one replaces later does not mend a database without that module.
fn report_state<'m>(
    index: &Index<'m>,
    mi: usize,
    scope: &Scope,
    series: Option<Series>,
    report: &'m ReportFact,
) -> Vec<&'m ReportFact> {
    let own = [Placed {
        module: mi,
        demo: false,
        fact: report,
    }];
    let id = report.id.as_ref().map(|id| full_id(&index.modules[mi].name, id));
    let writes = id.and_then(|id| index.report_writes.get(&id));
    let writes = writes.map_or(&own[..], Vec::as_slice);
    let read = writes
        .iter()
        .filter(|w| scope.reads(w) && reads_report(series, w.fact.tag));
    read.map(|w| w.fact).collect()
}

/// OD319 on the `print_report_name` of what the manifest loads. Print compiles only the value the
/// record holds, unlike the constraint on `code`, and compiling needs no index, so this runs without
/// base.
fn refused_file_names<'m>(index: &Index<'m>, mi: usize, series: Option<Series>, out: &mut Out<'m>) {
    let module = &index.modules[mi];
    let scope = index.scope(mi);
    let demo_scope = scope.in_demo();
    for file in module.data.iter().filter(|f| f.rank.is_some()) {
        let scope = if file.demo { &demo_scope } else { &scope };
        for report in &file.facts.reports {
            let Some(refused) = &report.refused else { continue };
            let state = report_state(index, mi, scope, series, report);
            let holder = state.iter().rev().find(|r| r.writes_file_name);
            if holder.is_some_and(|r| std::ptr::eq(*r, report)) {
                let message = format!(
                    "Odoo refuses this expression when it prints the report: {}",
                    refused.value
                );
                out.push(&file.path, "OD319", refused.pos, message);
            }
        }
    }
}

/// OD325 on the `t-esc` of a view the server renders, or of one whose directives it validates. It
/// runs without base: a view whose tree is out of reach falls back to its own type. Odoo refuses
/// `t-out` too in a view without templates, so the rename would only hide the finding there.
fn removed_escapes<'m>(index: &Index<'m>, mi: usize, out: &mut Out<'m>) {
    let module = &index.modules[mi];
    for file in module.data.iter().filter(|f| f.rank.is_some()) {
        for view in file.facts.views.iter().filter(|v| !v.escapes.is_empty()) {
            let kind = validated_kind(index, mi, module, view);
            if kind.is_none() && !qweb_view(index, mi, module, view) {
                continue;
            }
            let escapes = view.escapes.iter().map(|e| {
                let mut d = e.diag.clone();
                if let Some(kind) = kind {
                    d.message = refused_directive("t-esc");
                    let templated = e.templated.unwrap_or_else(|| TEMPLATE_VIEWS.contains(&kind));
                    d.fix = d.fix.filter(|_| templated);
                }
                d
            });
            let guarded = || tree_holds(index, mi, view, |_, v| v.escape_specs);
            push_guarded(out, &file.path, &escapes.collect::<Vec<_>>(), guarded);
        }
    }
}

/// The type of `view` when Odoo validates the directives of its arch, as it does in every type but
/// QWeb. None for a view that writes no type and whose root no indexed record creates, as one that
/// inherits or updates a view out of the scan: that root may be QWeb, whatever tag, a `<form>`
/// among them, opens the arch.
fn validated_kind<'a>(index: &'a Index, mi: usize, module: &Module, view: &'a ViewFact) -> Option<&'a str> {
    let kind = known_kind(index, mi, module, view)?;
    (kind != QWEB && !unvalidated_view(index, mi, module, view)).then_some(kind)
}

/// The type of the tree `view` belongs to, else the one the record writes. None when neither tells,
/// as for a view that writes no type under a parent out of the scan.
fn known_kind<'a>(index: &'a Index, mi: usize, module: &Module, view: &'a ViewFact) -> Option<&'a str> {
    let root = match view.inherit.as_deref().or(view.id.as_deref()) {
        Some(start) => index.tree_type(full_id(&module.name, start), mi),
        None => view.kind.as_deref(),
    };
    root.or(view.written_type.as_deref())
}

/// The first series that refuses a view holding a directive its type does not allow
/// (`7fd5cec72b3c`; 18.0 `odoo/addons/base/models/ir_ui_view.py:2005-2030`). None allows `t-raw`,
/// and from `OUTPUTS_REMOVED` none allows `t-esc` (20.0 `:2415-2439`).
const DIRECTIVES_VALIDATED: Series = Series { major: 16, minor: 1 };

/// The first series whose QWeb knows neither `t-esc` (`2cdad8b831ec`) nor `t-raw`
/// (`98becce07181`).
const OUTPUTS_REMOVED: Series = Series { major: 19, minor: 1 };

fn refused_directive(name: &str) -> String {
    format!(
        "Odoo refuses {name} in a view's arch (Forbidden owl directive), so the file fails to load; write t-out in the \
         templates of a kanban, activity, gantt or hierarchy, or a field elsewhere"
    )
}

/// OD307 on each `t-raw`, worded by what Odoo does with it there.
fn raw_outputs<'m>(index: &Index<'m>, mi: usize, series: Option<Series>, out: &mut Out<'m>) {
    let module = &index.modules[mi];
    let Some(series) = series else { return };
    for file in &module.data {
        for view in file.facts.views.iter().filter(|v| !v.raws.is_empty()) {
            let (message, severity) = raw_output(validated_kind(index, mi, module, view), series);
            let raws = view.raws.iter();
            let found = raws.map(|pos| RawDiag::new("OD307", *pos, &*message).with_severity(severity));
            out.diags.extend(found.map(|d| (file.path.as_path(), d)));
        }
    }
}

/// What OD307 says in a view of the validated type `kind`, with the severity it carries. Only the
/// form and the kanban of 16.0 compile their arch to Owl, which renders `t-raw` as `t-out`, and of
/// the two only the kanban takes `t-out` without a log. Activity and gantt still write HTML there.
fn raw_output(kind: Option<&str>, series: Series) -> (String, Option<Severity>) {
    let message = match kind {
        Some(_) if series >= DIRECTIVES_VALIDATED => return (refused_directive("t-raw"), Some(Severity::Error)),
        Some("form" | "kanban") if series.major == 16 => {
            "the web client logs t-raw as a Forbidden directive and renders it as t-out, which escapes plain text; write t-out in a kanban's templates, or a field elsewhere"
        }
        _ if series >= OUTPUTS_REMOVED => {
            "the server no longer knows t-raw and renders nothing for it; write t-out and wrap trusted HTML in Markup"
        }
        _ => "t-raw renders unescaped HTML; use t-out and wrap trusted HTML in Markup",
    };
    (message.to_owned(), None)
}

/// OD306 on each `<tree>` of a view, unfixed while `tree_guarded` holds.
fn renamed_lists<'m>(index: &Index<'m>, mi: usize, out: &mut Out<'m>) {
    for file in &index.modules[mi].data {
        for view in &file.facts.views {
            push_guarded(out, &file.path, &view.renamed, || tree_guarded(index, mi, view));
        }
    }
}

/// Whether a view in the inheritance tree of `view` finds a `<tree>` by its name: an xpath naming
/// `tree`, or an unchecked module, which the fix leaves as it is, holding a `<tree>` spec or element.
/// A `<tree>` spec of a checked module guards too while the tree adds a `<tree>` it may find, since
/// `--exclude`, the baseline or a write skip could apply one of the two fixes without the other.
fn tree_guarded(index: &Index, mi: usize, view: &ViewFact) -> bool {
    let finds_tree =
        |m: usize, v: &ViewFact| v.tree_paths || (!index.modules[m].checked && (v.tree_specs || !v.renamed.is_empty()));
    tree_holds(index, mi, view, finds_tree)
        || (tree_holds(index, mi, view, |_, v| v.tree_specs) && tree_holds(index, mi, view, |_, v| v.tree_elements))
}

/// Reports `diags`, without their fixes when `guarded` says the tree forbids them.
fn push_guarded<'m>(out: &mut Out<'m>, path: &'m Path, diags: &[RawDiag], guarded: impl FnOnce() -> bool) {
    let unfixed = diags.iter().any(|d| d.fix.is_some()) && guarded();
    out.diags.extend(diags.iter().map(|d| {
        let mut d = d.clone();
        if unfixed {
            d.fix = None;
        }
        (path, d)
    }));
}

/// OD614 on each prop a component tag passes that its component does not declare.
fn unknown_props<'m>(out: &mut Out<'m>, path: &'m Path, tag: &ComponentTag, class: &str, schema: &PropSchema) {
    if schema.any {
        return;
    }
    for prop in tag
        .props
        .iter()
        .filter(|p| !schema.props.contains_key(p.value.as_str()))
    {
        let message = format!(
            "{class} declares no prop '{}', so Owl throws when it renders <{}> in debug mode; fix the name, or \
             declare the prop",
            prop.value, tag.name.value
        );
        out.push(path, "OD614", prop.pos, message);
    }
}

/// OD615 on a component tag that leaves out props its component requires; children pass `slots`.
/// A prop with a suffix Owl refuses counts as passed, as the template fails before any check.
fn missing_props<'m>(out: &mut Out<'m>, path: &'m Path, tag: &ComponentTag, class: &str, schema: &PropSchema) {
    let passed = |p: &str| {
        tag.props.iter().any(|q| q.value == p) || tag.rejected.iter().any(|q| q == p) || (tag.content && p == "slots")
    };
    let mut missing: Vec<_> = schema
        .props
        .iter()
        .filter(|&(p, required)| *required && !passed(p))
        .map(|(p, _)| format!("'{p}'"))
        .collect();
    missing.sort_unstable();
    let (them, list) = match missing.split_last() {
        None => return,
        Some((only, [])) => ("it", only.clone()),
        Some((last, rest)) => ("them", format!("{} and {last}", rest.join(", "))),
    };
    let message = format!(
        "<{}> leaves out {list}, which {class} requires, so Owl throws when it renders the tag in debug mode; pass \
         {them}, or make {them} optional",
        tag.name.value
    );
    out.push(path, "OD615", tag.name.pos, message);
}

/// Whether `view` of module `mi`, or a view in its inheritance tree as far as the index holds it,
/// satisfies `holds`, given its module. Views outside the scan are out of reach.
fn tree_holds(index: &Index, mi: usize, view: &ViewFact, holds: impl Fn(usize, &ViewFact) -> bool) -> bool {
    let start = view.inherit.as_deref().or(view.id.as_deref());
    let tree = |start: &str| {
        let top = index.views.top(full_id(&index.modules[mi].name, start));
        index.views.any(&top, &holds)
    };
    holds(mi, view) || start.is_some_and(tree)
}

/// OD326 and OD327 on the markup the web client stops reading, unless the view's tree is QWeb, as a
/// record inheriting a `<template>` is: the server renders its markup as it is.
fn dropped_markup<'m>(index: &Index<'m>, mi: usize, out: &mut Out<'m>) {
    let module = &index.modules[mi];
    for file in module.data.iter().filter(|f| f.rank.is_some()) {
        for view in file.facts.views.iter().filter(|v| !qweb_view(index, mi, module, v)) {
            let lacks = |place| place == BoxPlace::Own || index.lacks_card(view, place == BoxPlace::ForCard, mi);
            for found in view.boxes.iter().filter(|b| lacks(b.place)) {
                out.push(
                    &file.path,
                    "OD326",
                    found.pos,
                    "the kanban-box template is renamed card",
                );
            }
            for chatter in &view.chatters {
                let drawn_in = chatter.drawn_in.as_deref();
                let kind = drawn_in.or_else(|| known_kind(index, mi, module, view));
                if kind.is_none_or(|k| k == "form") {
                    let message =
                        "a div with class oe_chatter renders as a plain div, without the chatter; write <chatter/>";
                    out.push(&file.path, "OD327", chatter.pos, message);
                }
            }
        }
    }
}

/// The type at the root of the view's inheritance. None when the view has neither a parent nor an
/// id, or the type of the root is not known.
fn root_kind<'m>(index: &Index<'m>, module: &Module, view: &ViewFact) -> Option<&'m str> {
    let start = view.inherit.as_deref().or(view.id.as_deref())?;
    index.view_kind(full_id(&module.name, start))
}

/// The view types whose arch parser looks each field's `widget` up in the field registry (18.0
/// `addons/web/static/src/views/*/*_arch_parser.js` of form, list, kanban and calendar, and those of
/// `mail`'s activity and `web_hierarchy`). Pivot and graph read a formatter instead, and search a
/// field's type.
const FIELD_WIDGET_KINDS: &[&str] = &["form", "list", "tree", "kanban", "calendar", "activity", "hierarchy"];

/// The first series whose form parser reads the widgets in a `div.oe_chatter` (`351b047c3726`).
/// Before, the form parser of 17.0 and saas~17.1 skips the div's children, so a 16.0 chatter field
/// such as `widget="mail_followers"` is never looked up.
const CHATTER_WIDGETS_READ: Series = Series { major: 17, minor: 2 };

/// The view types whose arch parser looks each `<widget>` up in the view widget registry (18.0
/// `addons/web/static/src/views/*/*_arch_parser.js` of form, list and kanban).
const VIEW_WIDGET_KINDS: &[&str] = &["form", "list", "tree", "kanban"];

/// Whether the view renders on the server. The tree's root decides, since a kanban arch runs
/// `t-call` in the client whatever the type of a view extending it.
fn qweb_view(index: &Index, mi: usize, module: &Module, view: &ViewFact) -> bool {
    let start = view.inherit.as_deref().or(view.id.as_deref());
    let known = start.and_then(|start| index.tree_type(full_id(&module.name, start), mi));
    known
        .or_else(|| root_kind(index, module, view))
        .or(view.kind.as_deref())
        == Some(QWEB)
}

/// Whether `_check_xml` may skip the view before it checks a field or a model, which it does when
/// the view's own type is QWeb (18.0 `odoo/addons/base/models/ir_ui_view.py:368-369`, 20.0
/// `:489-490`). `create` keeps a written type, else takes the parent's (18.0 `:498-509`, 20.0
/// `:613-624`), so a parent the scan cannot read, here or up the chain, may be QWeb. Past an
/// unindexed view, the view's tree decides. A record that updates a view created by a record
/// loading before it keeps that view's type, unless it writes one (`Index::updated_type`).
fn unvalidated_view(index: &Index, mi: usize, module: &Module, view: &ViewFact) -> bool {
    let updated = || index.updated_type(full_id(&module.name, view.id.as_deref()?), view, mi);
    let inherited = || index.inherited_type(full_id(&module.name, view.inherit.as_deref()?));
    match view.written_type.as_deref() {
        Some(kind) => kind == QWEB,
        None => match updated() {
            Some(kind) => kind.is_none_or(|k| k == QWEB),
            None if view.unread_parent => true,
            None => inherited().map_or_else(|| qweb_view(index, mi, module, view), |k| k.is_none_or(|k| k == QWEB)),
        },
    }
}

/// The first series whose loader waits only for the list given to `odoo.define()`, and no longer
/// reads the factory's `require` calls (commit `517d3258f23a`; 18.0
/// `addons/web/static/src/module_loader.js:47-66`).
const LISTED_DEPS: Series = Series { major: 16, minor: 3 };

/// Whether the loader waits for the `require` calls of a define given no list. On an unknown
/// series it is not assumed to.
fn reads_requires(series: Option<Series>) -> bool {
    series.is_some_and(|s| s < LISTED_DEPS)
}

/// The first series whose `patch` takes the extension second and binds `super`; it throws on a name
/// there (18.0 and 20.0 `addons/web/static/src/core/utils/patch.js:71-76`). Before, from saas~14.5,
/// it takes a name second and binds `this._super`. Without a name, 15.0 and 16.0 throw and saas~14.5
/// applies nothing, as it iterates the missing third argument.
const UNNAMED_PATCH: Series = Series { major: 17, minor: 0 };

/// Whether the series runs a patch of this form. A module of unknown series may run either.
fn patch_form(series: Option<Series>, named: bool) -> bool {
    series.is_none_or(|s| (s >= UNNAMED_PATCH) != named)
}

/// The module's scripts that a bundle loads as ES modules, all of them under `static/src` or
/// `static/tests`.
fn es_modules<'a, 'm>(
    index: &'a Index<'m>,
    mi: usize,
    series: Option<Series>,
) -> impl Iterator<Item = (usize, &'m SourceFile<JsFacts>)> + 'a {
    let js = index.modules[mi].js.iter().enumerate();
    js.filter(move |(fi, f)| index.js_loaded(mi, *fi) && f.facts.es_module(series))
}

/// The module's scripts that a bundle loads as they are, which register through `odoo.define()`.
fn legacy_scripts<'a, 'm>(
    index: &'a Index<'m>,
    mi: usize,
    series: Option<Series>,
) -> impl Iterator<Item = (usize, &'m SourceFile<JsFacts>)> + 'a {
    let js = index.modules[mi].js.iter().enumerate();
    js.filter(move |(fi, f)| index.js_loaded(mi, *fi) && !f.facts.es_module(series))
}

/// The first series whose Hoot mocks `@web/core/utils/functions`, adding `clearMemoizeCaches`
/// (18.0 `addons/web/static/tests/_framework/mock_functions.hoot.js:42`,
/// `addons/web/static/tests/_framework/module_set.hoot.js:558`).
const HOOT: Series = Series { major: 18, minor: 0 };
/// The first series whose Hoot mocks `@web/core/utils/indexed_db`, adding `_OriginalIndexedDB`
/// (commit `f3d955b3235c`; 20.0 `addons/web/static/tests/_framework/mock_indexed_db.hoot.js:159`).
const INDEXED_DB_MOCKED: Series = Series { major: 18, minor: 3 };

/// The names a Hoot mock adds to a module in a unit test, with the first series that adds each. The
/// other mocks only replace what the file exports.
const HOOT_ADDED: &[(&str, &str, Series)] = &[
    ("@web/core/utils/functions", "clearMemoizeCaches", HOOT),
    ("@web/core/utils/indexed_db", "_OriginalIndexedDB", INDEXED_DB_MOCKED),
];

/// Whether a test script at the URL `from` gets `name` from a Hoot mock rather than from the file.
fn hoot_adds(series: Option<Series>, from: &str, name: &JsName) -> bool {
    let Some(lookup) = js_lookup(from, &name.specifier) else {
        return false;
    };
    HOOT_ADDED
        .iter()
        .any(|&(m, added, since)| m == lookup.name && added == name.name.value && series.is_none_or(|s| s >= since))
}

/// The loads of each web client page in order, a load being the bundles whose scripts arrive
/// together. The backend page loads `web.assets_web`, which includes `web.assets_backend` (18.0
/// `addons/web/__manifest__.py:147-148`, `addons/web/views/webclient_templates.xml:304`). The
/// frontend page loads `web.assets_frontend_minimal` deferred, then `web.assets_frontend_lazy`,
/// which includes `web.assets_frontend`, once the window has loaded (18.0
/// `addons/web/__manifest__.py:249-250`; `addons/web/views/webclient_templates.xml`, 18.0 `:54`,
/// `:58`, 20.0 `:55`, `:57`; 18.0 `addons/web/static/src/legacy/js/public/lazyloader.js:144-171`,
/// 20.0 `addons/web/static/src/public/lazyloader.js:144-171`). In the microtask after a module is
/// defined, the loader reports any dependency still undefined (18.0 and 20.0
/// `addons/web/static/src/module_loader.js:67-73`), so a minimal script cannot import from the lazy
/// bundle, while a lazy one sees minimal, which `web.assets_frontend` includes (18.0
/// `addons/web/__manifest__.py:193`, 20.0 `:186`). A bundle that code loads lazily is on no page.
const PAGES: &[&[&[&str]]] = &[
    &[&["web.assets_backend", "web.assets_web"]],
    &[
        &["web.assets_frontend_minimal"],
        &["web.assets_frontend", "web.assets_frontend_lazy"],
    ],
];

/// The first bundle of a page's earliest load holding the importer when neither that load nor an
/// earlier one holds the target. A target in no bundle is left alone, since an `ir.asset` record
/// may load it.
fn page_miss(importer: &[&str], target: &[&str]) -> Option<&'static str> {
    if target.is_empty() {
        return None;
    }
    PAGES.iter().find_map(|page| {
        let (at, first) = page
            .iter()
            .enumerate()
            .find_map(|(at, load)| Some((at, *load.iter().find(|b| importer.contains(b))?)))?;
        (!page[..=at]
            .iter()
            .flat_map(|load| load.iter())
            .any(|b| target.contains(b)))
        .then_some(first)
    })
}

/// The bundle names, the first three of them and how many more.
fn bundle_list(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [init @ .., last] if names.len() <= 3 => format!("{} and {last}", init.join(", ")),
        _ => format!("{} and {} more", names[..3].join(", "), names.len() - 3),
    }
}

/// The findings of a script a page loads: a script only the tests or no bundle load is no code the
/// users run.
fn loaded_script<'m>(
    index: &Index<'m>,
    scope: &Scope,
    series: Option<Series>,
    out: &mut Out<'m>,
    file: &'m SourceFile<JsFacts>,
) {
    private_rpc(index, scope, series, out, file);
    out.diags
        .extend(file.facts.diags.iter().map(|d| (file.path.as_path(), d.clone())));
}

/// The server refuses to dispatch what a button may not call. A model that is not a literal leaves
/// only what `BaseModel` refuses whatever the model.
fn private_rpc<'m>(
    index: &Index<'m>,
    scope: &Scope,
    series: Option<Series>,
    out: &mut Out<'m>,
    file: &'m SourceFile<JsFacts>,
) {
    let partial = index.partial_scope(scope);
    for call in &file.facts.orm_calls {
        let model = call.model.as_ref().map(|m| m.value.as_str());
        let Some(method) = call.method.as_ref() else {
            continue;
        };
        let Some(reason) = refusal(index, model, &method.value, scope, series, partial) else {
            continue;
        };
        let message = format!(
            "method '{}' {reason}, so the server refuses to call it over RPC",
            method.value
        );
        out.push(&file.path, "OD607", method.pos, message);
    }
}

/// Why Odoo refuses to call `name` from a button or over RPC, if it does. With a `partial` scope a
/// module outside the index may bind a known model's `name` to the records as a plain method.
fn refusal(
    index: &Index,
    model: Option<&str>,
    name: &str,
    scope: &Scope,
    series: Option<Series>,
    partial: bool,
) -> Option<&'static str> {
    if index.refused_call(model, name, scope, series) {
        Some("is private")
    } else if !(partial && model.is_some()) && index.unbound_method(model, name, scope, series) {
        Some("is a class method, a static method or a partial")
    } else {
        None
    }
}

/// The record attributes `env`, `ids` and `pool`, and the class attribute `_table_query`.
const MODEL_ATTRS: &[&str] = &["env", "ids", "pool", "_table_query"];

/// Members of `BaseModel` that only some series have, by the range of series that has them. 18.0
/// deprecates `check_access_rights` and `check_access_rule` for `check_access` and `has_access`
/// (`odoo/models.py:4503-4530`). The others are in 18.0 `odoo/models.py` or 20.0 `odoo/orm`, not
/// both. Every series was read for `_table_query`, which came in saas~13.5, and for
/// `_condition_to_sql`, which came in saas~17.1 and left `BaseModel` for `Field`, where a model
/// field does not shadow it, in saas~18.4. For the other names 19.0 was not read, so it matches
/// `>=18.0` but neither `>=20.0` nor `<=18.0`.
const MEMBER_SERIES: &[(&str, &[&str])] = &[
    (">=18.0", &["check_access", "has_access"]),
    (
        ">=20.0",
        &[
            "_access_domain",
            "_additional_allowed_keys_properties_definition",
            "_can_return_content",
            "_has_field_access",
            "_make_access_error_message",
            "_post_model_setup__",
            "_read_grouping_sets",
        ],
    ),
    (
        "<=18.0",
        &[
            "toggle_active",
            "check_access_rights",
            "check_access_rule",
            "_filter_access_rules",
            "check_field_access_rights",
            "_where_calc",
            "_setup_complete",
            "copy_translations",
            "_check_recursion",
            "_check_m2m_recursion",
            "_add_inherited_fields",
        ],
    ),
    (">=saas~13.5,<20.0", &["_table_query"]),
    (">=saas~17.1,<saas~18.4", &["_condition_to_sql"]),
];

/// The names Odoo's cache module binds at run time, by the range of series that has them, read on
/// every series from 10.0 to saas~19.4, so no row reaches before 10.0. Before 19.0 Odoo evaluates
/// an `ormcache` key with the globals of that module (18.0 `odoo/tools/cache.py:90,148`), so a key
/// may read them; from 19.0 it gives the key only `method` (20.0 `odoo/orm/cache.py:136-138`).
const CACHE_KEY_GLOBALS: &[(&str, &[&str])] = &[
    (
        ">=10.0,<19.0",
        &[
            "defaultdict",
            "decorator",
            "logging",
            "unsafe_eval",
            "_logger",
            "ormcache_counter",
            "STAT",
            "ormcache",
            "ormcache_context",
            "log_ormcache_stats",
            "get_cache_key_counter",
        ],
    ),
    (">=10.0,<saas~13.1", &["formatargspec", "getargspec"]),
    (">=10.0,<saas~16.4", &["ormcache_multi", "dummy_cache"]),
    (">=10.0,<saas~18.2", &["cache"]),
    (">=11.0,<saas~12.1", &["pycompat"]),
    (">=saas~13.1,<19.0", &["signature"]),
    (">=saas~13.4,<saas~18.3", &["Counter"]),
    (">=saas~16.2,<19.0", &["Parameter"]),
    (">=saas~16.4,<saas~18.1", &["warnings"]),
    (">=saas~17.2,<19.0", &["time"]),
    (">=saas~18.1,<19.0", &["annotations", "typing"]),
    // saas~18.1 drops the import of `warnings`, and saas~18.2 brings it back to deprecate `skiparg`.
    (">=saas~18.2,<19.0", &["warnings"]),
    (
        ">=saas~18.3,<19.0",
        &[
            "Mapping",
            "Collection",
            "chain",
            "signal",
            "sys",
            "threading",
            "OrmCacheStatsLogger",
            "get_cache_size",
        ],
    ),
    (">=19.0", &["method"]),
];

/// Methods of `BaseModel` that neither 18.0 nor 20.0 has, so the series that do are not known.
/// The other methods are in both, and when they came is not known either, so they count in every
/// series: `grouped`, `fetch` and `search_fetch` among them.
const UNPLACED_MEMBERS: &[&str] = &["copy_multi", "_read", "_name_search"];

/// Python finds a field before the member of `BaseModel`, or of `CachedModel` on a model on it, that
/// it is named like, so the model loses the member. Odoo never checks for it.
fn shadowed_members<'m>(index: &Index<'m>, module: &'m Module, series: Option<Series>, out: &mut Out<'m>) {
    for file in &module.python {
        for class in &file.facts.classes {
            let cached = |name: &str| cached_member(name, series).filter(|_| index.cached_model(&class.model));
            for field in &class.fields {
                if let Some(member) = shadowed_member(&field.name, series).or_else(|| cached(&field.name)) {
                    let message = format!(
                        "field '{}' replaces the {member} on this model, so callers get the field instead; rename it",
                        field.name
                    );
                    out.push(&file.path, "OD116", field.name_pos, message);
                }
            }
        }
    }
}

/// From 16.0 Odoo no longer calls `ir.http._handle_exception()`, so its rollbacks are reported as
/// any other's.
fn legacy_hook_rollbacks<'m>(module: &'m Module, series: Option<Series>, out: &mut Out<'m>) {
    if series.is_some_and(|s| s >= Series { major: 16, minor: 0 }) {
        for file in &module.python {
            let found = file.facts.legacy_hook_rollbacks.iter().cloned();
            out.diags.extend(found.map(|d| (file.path.as_path(), d)));
        }
    }
}

/// OD717 on the public attachments a user creates with their own rights, where `grant` says
/// whether the scanned modules let the portal or public users who reach each function create one.
fn granted_attachments<'m>(module: &'m Module, grant: AttachmentGrant, out: &mut Out<'m>) {
    for file in &module.python {
        let found = file
            .facts
            .granted_attachments
            .iter()
            .filter(|(signed_in, _)| grant.reaches(*signed_in));
        out.diags.extend(found.map(|(_, d)| (file.path.as_path(), d.clone())));
    }
}

/// The first series whose export takes the messages of `_lt()` as well as `_()` (f4319580e576).
const LAZY_EXPORTED: Series = Series { major: 12, minor: 5 };

/// OD804 and OD805: the `_()` and `_lt()` messages the module's template lacks, and those it keeps
/// that no call has. The export writes one entry per message, with a `code:` reference and the
/// `odoo-python` comment `_()` reads translations by (18.0 `odoo/tools/translate.py:965-990`,
/// `:1835-1837`).
fn template_messages<'m>(module: &'m Module, series: Option<Series>, out: &mut Out<'m>) {
    let Some(template) = &module.template else {
        return;
    };
    missing_messages(module, &template.facts, series, out);
    if module.python.iter().all(|f| f.facts.extracted) {
        stale_messages(module, template, out);
    }
}

/// OD804, once per message at its first call. Only a message every extractor takes and every series
/// exports counts (18.0 `odoo/tools/translate.py:1180`), and `_lt()` once the series is known to
/// export it.
fn missing_messages<'m>(module: &'m Module, entries: &[TemplateEntry], series: Option<Series>, out: &mut Out<'m>) {
    let lazy_exported = series.is_some_and(|s| s >= LAZY_EXPORTED);
    let mut first: FxHashMap<&str, (&'m Path, Pos)> = FxHashMap::default();
    for file in &module.python {
        let messages = file
            .facts
            .messages
            .iter()
            .filter(|m| m.certain && (lazy_exported || !m.lazy));
        for message in messages.filter(|m| exported_text(&m.text)) {
            let at = (file.path.as_path(), message.pos);
            first
                .entry(message.text.as_str())
                .and_modify(|seen| *seen = (*seen).min(at))
                .or_insert(at);
        }
    }
    let mut by_msgid: FxHashMap<&str, Vec<&TemplateEntry>> = FxHashMap::default();
    for entry in entries {
        by_msgid.entry(entry.msgid.as_str()).or_default().push(entry);
    }
    let mut found: Vec<_> = first.into_iter().collect();
    found.sort_by_key(|(_, at)| *at);
    for (text, (path, pos)) in found {
        let same = by_msgid.get(text).map_or(&[][..], Vec::as_slice);
        let held = !same.is_empty();
        if same.iter().any(|e| read_by_python(e)) {
            continue;
        }
        let pot = format!("i18n/{}.pot", module.name);
        let message = if held {
            format!(
                "{pot} holds this message only for records or the web client, so _() finds no translation of it; export the template again"
            )
        } else {
            format!(
                "{pot} lacks this message, so no translation file offers it to translators; export the template again"
            )
        };
        out.push(path, "OD804", pos, message);
    }
}

/// Whether every series exports `text`: Odoo exports a message with a letter (18.0
/// `odoo/tools/translate.py:1180`), and before 6c56ede86c808896f5517693ce04fc1881241cd9, one with
/// two letters, digits or underscores.
fn exported_text(text: &str) -> bool {
    static LETTER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{L}").expect("valid regex"));
    static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{L}\p{N}_]").expect("valid regex"));
    LETTER.is_match(text) && WORD.find_iter(text).nth(1).is_some()
}

/// Whether `_()` may read the translations of `entry`: it has a `code:` reference and the
/// `odoo-python` comment, or no comment that tells Python from the web client, as older exports
/// write it.
fn read_by_python(entry: &TemplateEntry) -> bool {
    let commented = |what: &str| entry.comments.iter().any(|c| c == what);
    entry.references.iter().any(|r| r.starts_with("code:"))
        && (commented("odoo-python") || !commented("odoo-javascript"))
}

/// OD805 on each entry whose references are all `.py` files of the module, and whose message no
/// call or parenthesis of the module may give any extractor.
fn stale_messages<'m>(module: &'m Module, template: &'m SourceFile<Vec<TemplateEntry>>, out: &mut Out<'m>) {
    let known: FxHashSet<&str> = module
        .python
        .iter()
        .flat_map(|f| &f.facts.messages)
        .map(|m| m.text.as_str())
        .collect();
    let prefix = format!("code:addons/{}/", module.name);
    let own_python = |r: &String| {
        r.strip_prefix(&prefix)
            .is_some_and(|rel| po::reference_path(rel).ends_with(".py"))
    };
    let stale = template.facts.iter().filter(|e| {
        !e.references.is_empty()
            && e.references.iter().all(own_python)
            && !e.comments.iter().any(|c| c == "odoo-javascript")
            && !e.unread
            && !known.contains(e.msgid.as_str())
    });
    for entry in stale {
        let pos = Pos {
            line: entry.line,
            col: 1,
        };
        let message = "no _() or _lt() call of the module has this message, so translators work on text no one sees; export the template again";
        out.push(&template.path, "OD805", pos, message);
    }
}

/// OD120 on the names an `ormcache` key reads that Odoo's cache module does not bind either.
fn cache_key_names<'m>(module: &'m Module, series: Option<Series>, out: &mut Out<'m>) {
    for file in &module.python {
        let found = file
            .facts
            .cache_key_names
            .iter()
            .filter(|(name, _)| !cache_global(name, series));
        out.diags.extend(found.map(|(_, d)| (file.path.as_path(), d.clone())));
    }
}

/// OD123 on each patch at import, with the advice for a model class when the index, or failing it
/// the path, tells one.
fn import_patches<'m>(index: &Index<'m>, module: &'m Module, out: &mut Out<'m>) {
    for file in &module.python {
        let found = file.facts.import_patches.iter();
        out.diags.extend(found.map(|p| {
            let diag = module_state::diag(p, index.model_class(&p.path));
            (file.path.as_path(), diag)
        }));
    }
}

/// OD109 in a class whose imported plain base the index resolves to a class on a model base:
/// `BaseModel` holds the shortcuts, so `self` of any subclass reaches them. A class that only names
/// a model by a literal `_name` or `_inherit` has a fact too, yet no `BaseModel` to inherit.
fn imported_base_shortcuts<'m>(index: &Index<'m>, mi: usize, out: &mut Out<'m>) {
    for file in &index.modules[mi].python {
        let on_model = |b: &BaseSource| index.file_base_class(mi, file, b).is_some_and(|c| c.on_model_base);
        let model = |bases: &[BaseSource]| bases.iter().any(on_model);
        let found = file.facts.imported_base_shortcuts.iter();
        let found = found.filter(|(bases, _)| model(bases));
        out.diags.extend(found.map(|(_, d)| (file.path.as_path(), d.clone())));
    }
}

/// Whether a key may read `name` as a global of Odoo's cache module in `series`. A module of
/// unknown series may run on any, so it may read the names of every series.
fn cache_global(name: &str, series: Option<Series>) -> bool {
    dated_member(CACHE_KEY_GLOBALS, name, series)
}

/// The member of `BaseModel` in `series` that a field called `name` replaces, as the message
/// names it. A module of unknown series has only the members of every series.
fn shadowed_member(name: &str, series: Option<Series>) -> Option<String> {
    let range = MEMBER_SERIES.iter().find(|(_, names)| names.contains(&name));
    if range.is_some_and(|(spec, _)| !series.is_some_and(|s| series::matches(spec, s))) {
        return None;
    }
    if MODEL_ATTRS.contains(&name) {
        Some(format!("attribute {name} of BaseModel"))
    } else if BASE_MODEL_METHODS.contains(&name) && !UNPLACED_MEMBERS.contains(&name) {
        Some(format!("method {name}() of BaseModel"))
    } else {
        None
    }
}

/// The member of `CachedModel` in `series` that a field called `name` replaces, as the message
/// names it. A module of unknown series that has `CachedModel` runs on saas~19.1 or later, so it
/// has the members of saas~19.1.
fn cached_member(name: &str, series: Option<Series>) -> Option<String> {
    let series = Some(series.unwrap_or(CACHED_MODEL_SINCE));
    if cached_model_value(name, series) {
        Some(format!("attribute {name} of CachedModel"))
    } else if cached_model_method(name, series) {
        Some(format!("method {name}() of CachedModel"))
    } else {
        None
    }
}

fn manifest_files<'m>(module: &'m Module, out: &mut Out<'m>) {
    for file in module.manifest.data.iter().chain(&module.manifest.demo) {
        if !module.dir.join(&file.value).is_file() {
            out.push(
                &module.manifest_path,
                "OD501",
                file.pos,
                format!("'{}' does not exist", file.value),
            );
        }
    }
}

/// The manifest's own findings, OD509 on a version the Odoo of `series` will not install,
/// and OD510 on a module in its own `depends`, which Odoo never loads since a module loads once all
/// of its depends have (18.0 `odoo/modules/graph.py:85-104`). `series` is `--target-series`, else
/// the module's own, else `--odoo-version`.
fn manifest_keys<'m>(module: &'m Module, series: Option<Series>, out: &mut Out<'m>) {
    let path = module.manifest_path.as_path();
    out.diags
        .extend(module.manifest.diags.iter().map(|d| (path, d.clone())));
    if let Some(version) = &module.manifest.version
        && let Some(message) = manifest::version_refusal(&version.value, series)
    {
        out.push(path, "OD509", version.pos, message);
    }
    for dep in module.manifest.depends.iter().filter(|d| d.value == module.name) {
        let message = format!("module {} depends on itself, so Odoo never loads it", module.name);
        out.push(path, "OD510", dep.pos, message);
    }
}

/// The scripts Odoo runs from the upgrade folders of `module`, each with its folder as
/// `(dir, folder)`.
fn stage_scripts(module: &Module) -> impl Iterator<Item = ((&str, &str), &SourceFile<PyFacts>)> {
    module
        .python
        .iter()
        .filter_map(|file| Some((module_state::stage_script(&file.rel)?, file)))
}

/// OD514 on an upgrade folder whose scripts the Odoo of `series` never runs, once, at its first
/// script by name. `series` is the one the rule is gated on: `--target-series`, else the module's
/// own, else `--odoo-version`. A version that series refuses is OD509's alone.
fn upgrade_folders<'m>(module: &'m Module, series: Option<Series>, out: &mut Out<'m>) {
    let Some(series) = series.filter(|s| rule("OD514").applies_to(Some(*s))) else {
        return;
    };
    let Some(version) = module
        .manifest
        .version
        .as_ref()
        .filter(|v| manifest::version_refusal(&v.value, Some(series)).is_none())
    else {
        return;
    };
    let mut firsts: FxHashMap<(&str, &str), &'m SourceFile<PyFacts>> = FxHashMap::default();
    for (folder, file) in stage_scripts(module) {
        let first = firsts.entry(folder).or_insert(file);
        if file.rel < first.rel {
            *first = file;
        }
    }
    for ((_, folder), file) in firsts {
        if let Some(message) = manifest::upgrade_folder_refusal(folder, &version.value, series) {
            out.push(&file.path, "OD514", Pos { line: 1, col: 1 }, message);
        }
    }
}

/// OD515 on an upgrade script without the `migrate(cr, version)` Odoo calls, whose error fails the
/// update (18.0 `odoo/modules/migration.py:241-255`, `odoo/modules/loading.py:182`). Odoo never
/// imports a script of a folder whose name is not a version, so such a folder is skipped; one
/// above the module version is still judged, since Odoo runs it once the version rises.
fn upgrade_scripts<'m>(module: &'m Module, series: Option<Series>, out: &mut Out<'m>) {
    if !rule("OD515").applies_to(series) {
        return;
    }
    let scripts = stage_scripts(module).filter(|((_, folder), _)| manifest::upgrade_folder_named(folder));
    for (_, file) in scripts {
        let (pos, message) = match &file.facts.migrate {
            Migrate::Unread => continue,
            Migrate::Missing => (
                Pos { line: 1, col: 1 },
                "the script defines no migrate(cr, version), so Odoo raises and the update fails".to_owned(),
            ),
            Migrate::Refused { pos, params } => (
                *pos,
                format!("migrate{params} is not migrate(cr, version), so Odoo raises and the update fails"),
            ),
        };
        out.push(&file.path, "OD515", pos, message);
    }
}

/// OD513 on an `assets` path of the module's own that resolves to no file, which Odoo drops with a
/// warning when it is a glob and keeps as a URL that fails to load otherwise (18.0
/// `odoo/addons/base/models/ir_asset.py:336-376`). From saas~16.3 Odoo serves only files under
/// `static/`; before, a script or a style may sit anywhere in the module, so outside `static/` an
/// XML path is reported, since Odoo refuses templates there, and a plain path naming no file.
fn unmatched_assets<'m>(module: &'m Module, series: Option<Series>, out: &mut Out<'m>) {
    for path in module.manifest.bundles.iter().flat_map(|b| &b.paths) {
        if let Some(message) = unmatched_asset(module, &path.value, static_only(series)) {
            out.push(&module.manifest_path, "OD513", path.pos, message);
        }
    }
}

fn static_only(series: Option<Series>) -> bool {
    series.is_none_or(|s| s >= STATIC_ASSETS)
}

/// Why `path` of an `assets` bundle resolves to no file of `module`, none when it names another
/// module or a file Odoo serves. Odoo takes the module from the first part, then normalizes the
/// path, so `..` may lead out of `static/`.
fn unmatched_asset(module: &Module, path: &str, static_only: bool) -> Option<String> {
    let name = module.name.as_str();
    if path.split('/').find(|p| !p.is_empty()) != Some(name) {
        return None;
    }
    let parts = normal_parts(path);
    if !in_static(name, &parts) {
        return outside_static(module, path, &parts, static_only);
    }
    let rel = parts.join("/");
    if wildcard(path) {
        // Odoo globs with `glob.glob(recursive=True)`; a glob globset cannot read stays silent.
        let glob = asset_glob_set([&rel]);
        if glob.is_empty() {
            return None;
        }
        let matched = module.static_assets.iter().any(|f| glob.is_match(f));
        return (!matched).then(|| {
            format!(
                "'{path}' matches no js, css, scss, sass, less or xml file under {name}/static/, so Odoo adds nothing"
            )
        });
    }
    missing_file(path, &rel, &module.static_assets)
}

/// Why `path`, normalized to `rel`, names an asset that is not among `files`.
fn missing_file(path: &str, rel: &str, files: &[String]) -> Option<String> {
    let extension = rel.rsplit('.').next().unwrap_or_default();
    (ASSET_EXTENSIONS.contains(&extension) && !files.iter().any(|f| f == rel))
        .then(|| format!("'{path}' does not exist, so the bundle fails to load it"))
}

/// Why `path`, normalized to `parts` outside `static/` of `module`, is not served, none when it is.
fn outside_static(module: &Module, path: &str, parts: &[&str], static_only: bool) -> Option<String> {
    let name = module.name.as_str();
    if static_only {
        return Some(format!(
            "'{path}' is outside {name}/static/, the only files Odoo serves as assets"
        ));
    }
    // Odoo's leak check compares the extension case-sensitively, so it lets `a.XML` through (a
    // later lowercase filter drops it), and a wildcard first directory may glob into `static/`.
    let xml = parts
        .last()
        .and_then(|p| p.rsplit_once('.'))
        .is_some_and(|(_, ext)| ext == "xml");
    let may_reach_static = parts.len() > 2 && parts[0] == name && wildcard(parts[1]);
    if xml && !may_reach_static {
        return Some(format!(
            "'{path}' is outside {name}/static/, the only place Odoo serves XML assets from"
        ));
    }
    missing_outside(module, path, parts)
}

/// Why a plain `path` outside `static/`, normalized to `parts`, names no file of `module`, none
/// for a glob or a path leading out of the module. The scan lists only the files such paths name,
/// in `outside_assets`.
fn missing_outside(module: &Module, path: &str, parts: &[&str]) -> Option<String> {
    if wildcard(path) || parts.first() != Some(&module.name.as_str()) {
        return None;
    }
    missing_file(path, &parts.join("/"), &module.outside_assets)
}

/// OD505 on a `qweb` key, which from saas~14.3 nothing reads, and OD506 on a `web.assets_qweb`
/// bundle, which nothing loads from `XML_IN_BUNDLES`, when a file they name is in no bundle of the
/// manifest that gives templates in the series. A module moving to `assets` often keeps the dead
/// list beside the bundle that loads the same files.
fn unread_template_lists<'m>(module: &'m Module, series: Option<Series>, out: &mut Out<'m>) {
    let manifest = &module.manifest;
    let fetched = bundle_globs(manifest, |b| bundles::fetches_templates(b, series));
    ignored_qweb_key(module, series, &fetched, out);
    let others = bundle_globs(manifest, |b| b != "web.assets_qweb");
    for bundle in manifest.bundles.iter().filter(|b| b.name.value == "web.assets_qweb") {
        if lost(module, &bundle.globs, &others) {
            out.push(
                &module.manifest_path,
                "OD506",
                bundle.name.pos,
                "Odoo no longer loads web.assets_qweb, so the templates it lists that no other bundle loads are missing; list them under web.assets_backend",
            );
        }
    }
    qweb_asset_records(module, series, &others, out);
}

/// The globs of the manifest's bundles whose name `keep` takes.
fn bundle_globs(manifest: &manifest::Manifest, keep: impl Fn(&str) -> bool) -> GlobSet {
    asset_glob_set(
        manifest
            .bundles
            .iter()
            .filter(|b| keep(&b.name.value))
            .flat_map(|b| &b.globs),
    )
}

/// OD505 on a `qweb` key naming a file that `fetched` misses. `fetched` holds the globs of the
/// bundles giving templates.
fn ignored_qweb_key<'m>(module: &'m Module, series: Option<Series>, fetched: &GlobSet, out: &mut Out<'m>) {
    let Some(qweb) = &module.manifest.qweb else {
        return;
    };
    let listed: Vec<_> = qweb.value.iter().map(|f| format!("{}/{f}", module.name)).collect();
    if !lost(module, &listed, fetched) {
        return;
    }
    let advice = if series.is_some_and(|s| s >= XML_IN_BUNDLES) {
        "under web.assets_backend in assets"
    } else {
        "under the bundle of the page that renders them, web.assets_qweb for the web client"
    };
    let message = format!(
        "Odoo ignores the qweb key, so the templates it lists that no bundle loads are missing; list them {advice}"
    );
    out.push(&module.manifest_path, "OD505", qweb.pos, message);
}

/// OD506 on an `ir.asset` record of a loaded file that adds to `web.assets_qweb` a file no bundle
/// of the manifest loads: Odoo fills a bundle from the records whose `bundle` is its name, as
/// written (18.0 `odoo/addons/base/models/ir_asset.py:179`, 20.0 `:175`).
fn qweb_asset_records<'m>(module: &'m Module, series: Option<Series>, others: &GlobSet, out: &mut Out<'m>) {
    for file in module.data.iter().filter(|f| f.rank.is_some()) {
        for write in &file.facts.writes {
            if let Some(glob) = qweb_asset_glob(write, series)
                && lost(module, &[glob], others)
            {
                out.push(
                    &file.path,
                    "OD506",
                    write.pos,
                    "Odoo no longer loads web.assets_qweb, so the templates this ir.asset record adds that no other bundle loads are missing; set its bundle to web.assets_backend",
                );
            }
        }
    }
}

/// The glob `write` adds to a `web.assets_qweb` that loads no templates in `series`, read as the
/// manifest's are: `include` and `remove` add nothing, a URL is no file, and a leading `/` goes.
/// None when a value it needs is not a plain text.
fn qweb_asset_glob(write: &RecordWrite, series: Option<Series>) -> Option<String> {
    if write.model != "ir.asset" || bundles::loads_templates(&field_text(write, "bundle")?.value, series) {
        return None;
    }
    let directive = write.fields.iter().find(|f| f.name == "directive").map(|f| &f.value);
    let adds = match directive {
        None => true,
        Some(WrittenValue::Text(d)) => !matches!(d.value.as_str(), "include" | "remove"),
        Some(_) => false,
    };
    let path = &field_text(write, "path")?.value;
    (adds && !path.contains("://")).then(|| path.trim_start_matches('/').to_owned())
}

/// The text `write` sets `name` to, none when it sets no plain text.
fn field_text<'w>(write: &'w RecordWrite, name: &str) -> Option<&'w Spanned<String>> {
    match write.fields.iter().find(|f| f.name == name).map(|f| &f.value) {
        Some(WrittenValue::Text(text)) => Some(text),
        _ => None,
    }
}

/// Whether a file of `listed`, globs relative to the addons directory, is one `loads` misses. A
/// glob that matches none of the module's templates stands for itself, so that a file the scan
/// does not index, such as one outside `static/src`, still counts.
fn lost(module: &Module, listed: &[String], loads: &GlobSet) -> bool {
    let templates: Vec<String> = module
        .templates
        .iter()
        .map(|t| format!("{}/{}", module.name, t.rel))
        .collect();
    listed.iter().any(|glob| {
        let set = asset_glob_set([glob]);
        let named: Vec<&str> = templates
            .iter()
            .map(String::as_str)
            .filter(|t| set.is_match(t))
            .collect();
        let named = if named.is_empty() { vec![glob.as_str()] } else { named };
        named.iter().any(|f| !loads.is_match(f))
    })
}

/// OD328 on a reference, `inherit_id` included, to a bundle that is no longer a template, in what
/// the manifest loads: the record holding it fails to install.
fn bundle_templates<'m>(module: &'m Module, out: &mut Out<'m>) {
    for file in module.data.iter().filter(|f| f.rank.is_some()) {
        for r in &file.facts.refs {
            let id = full_id(&module.name, &r.id);
            if BUNDLE_TEMPLATES.contains(&id.as_str()) {
                let message = format!(
                    "'{id}' is no longer a template but an asset bundle; list the files under it in the manifest's assets"
                );
                out.push(&file.path, "OD328", r.pos, message);
            }
        }
    }
}

fn unloaded_files<'m>(module: &'m Module, series: Option<Series>, out: &mut Out<'m>) {
    let mentions = module.code_mentions();
    for file in module.data.iter().filter(|f| f.rank.is_none() && f.facts.is_data) {
        let top = file.rel.split('/').next().unwrap_or_default();
        let ignored = module.manifest.ignored_key(&file.rel, series);
        // A file listed under a legacy key was meant to load, wherever it sits.
        let unlisted = ignored.is_none() && (!file.rel.contains('/') || UNLISTED_DIRS.contains(&top));
        if !code_loaded(&file.rel, &mentions, module, series) && !unlisted {
            out.push(
                &file.path,
                "OD502",
                Pos { line: 1, col: 1 },
                unloaded(&file.rel, ignored, series),
            );
        }
    }
}

/// OD502's message for a data file Odoo never loads, listed under `ignored` or under no key.
fn unloaded(rel: &str, ignored: Option<&str>, series: Option<Series>) -> String {
    if let Some(key) = ignored {
        let to = if key == "demo_xml" { "demo" } else { "data" };
        return format!("'{rel}' is listed under {key}, which Odoo ignores in this series; move it to {to}");
    }
    let keys: Vec<_> = manifest::loaded_keys(series).collect();
    let keys = match keys.split_last() {
        Some((last, [])) => (*last).to_owned(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
        None => String::new(),
    };
    format!("'{rel}' is not in the manifest's {keys}, so Odoo never loads it")
}

/// OD516 on a file of models or controllers, and OD517 on a test file, that no import reaches from
/// the module's root, from `tests/__init__.py` for a test, or from another module, and OD516 on a
/// file of models that only a dependent imports. Silent when the scan cannot tell what Odoo runs:
/// without a root `__init__.py`, with a file it cannot decode, past a file that does not parse or
/// imports by a computed name, or when a module depending on this one has such a file, as it may
/// import any file of this one. A module outside the dependents is OD518's when it imports one.
fn unimported_files<'m>(index: &Index<'m>, mi: usize, out: &mut Out<'m>) {
    let module = &index.modules[mi];
    if module.lost_text || !module.python.iter().any(|f| f.rel == ROOT) {
        return;
    }
    if index.has_unread_dependent(mi) {
        return;
    }
    let reach = Reach::of(index, mi);
    for file in &module.python {
        let finding = match file.rel.strip_prefix("tests/") {
            Some(test) => unrun_test(test, &file.rel, reach.tests.as_ref()),
            None => unimported_code(module, file, &reach),
        };
        if let Some((rule, message)) = finding {
            out.push(&file.path, rule, Pos { line: 1, col: 1 }, message);
        }
    }
}

/// The files of a module that imports reach, each `None` when the scan cannot tell.
struct Reach<'a> {
    graph: &'a Graph,
    name: &'a str,
    /// From the root `__init__.py` and from modules outside the dependents, which may load first.
    early: Option<FxHashSet<String>>,
    /// From `early`'s starts and from the dependents.
    late: Option<FxHashSet<String>>,
    /// From every start and `tests/__init__.py`, as any import binds a test.
    tests: Option<FxHashSet<String>>,
    /// The files of the module each dependent imports, by its name.
    dependents: BTreeMap<&'a str, Vec<&'a str>>,
}

impl<'a> Reach<'a> {
    fn of(index: &'a Index, mi: usize) -> Self {
        let graph = &index.imports;
        let name = index.modules[mi].name.as_str();
        let mut starts = vec![ROOT];
        let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (file, importer) in graph.elsewhere(name) {
            if index.imports_later(importer, mi) {
                dependents.entry(importer).or_default().push(file);
            } else {
                starts.push(file);
            }
        }
        let early = graph.reached(name, &starts);
        starts.extend(dependents.values().flatten());
        let late = graph.reached(name, &starts);
        starts.push("tests/__init__.py");
        let tests = graph.reached(name, &starts);
        Self {
            graph,
            name,
            early,
            late,
            tests,
            dependents,
        }
    }

    /// The first dependent by name whose imports reach `rel`.
    fn importer(&self, rel: &str) -> Option<&'a str> {
        let mut dependents = self.dependents.iter();
        let found = dependents.find(|(_, starts)| {
            let reached = self.graph.reached(self.name, starts);
            reached.is_some_and(|r| r.contains(rel))
        });
        found.map(|(name, _)| *name)
    }

    /// Whether only a dependent's import reaches `rel`. `late` starts from all of `early`'s starts, so
    /// it is unknown whenever `early` is.
    fn dependent_only(&self, rel: &str) -> bool {
        let early = self.early.as_ref().is_some_and(|r| r.contains(rel));
        !early && self.late.as_ref().is_some_and(|r| r.contains(rel))
    }
}

/// OD517 on a file directly under `tests/`, named `test_*`, that `reached` lacks.
fn unrun_test(test: &str, rel: &str, reached: Option<&FxHashSet<String>>) -> Option<(&'static str, String)> {
    let direct = test.starts_with("test_") && !test.contains('/');
    let unreached = reached.is_some_and(|r| !r.contains(rel));
    (direct && unreached).then(|| {
        let message = "no import from tests/__init__.py reaches this file, so Odoo never runs its tests";
        ("OD517", message.to_owned())
    })
}

/// OD516 on a file of models or controllers that no import reaches, and on one of models that only
/// a dependent's import reaches, upgrade scripts, IoT handlers and the manifest aside. A dependent
/// loads after the module, so a model class that only the dependent's import defines misses the
/// module's build. Odoo serves the controllers of every installed module, so a dependent's import
/// is enough for those.
fn unimported_code(module: &Module, file: &SourceFile<PyFacts>, reach: &Reach) -> Option<(&'static str, String)> {
    let dir = file.rel.split_once('/').map(|(dir, _)| dir);
    if dir.is_some_and(|d| UPGRADE_DIRS.contains(&d) || d == IOT_DIR) || file.path == module.manifest_path {
        return None;
    }
    let late = reach.late.as_ref()?;
    if !late.contains(&file.rel) {
        let what = loaded_class(&file.facts)?;
        let message = format!("no import from the module's __init__.py reaches this file, so Odoo never loads {what}");
        return Some(("OD516", message));
    }
    if !reach.dependent_only(&file.rel) {
        return None;
    }
    let (_, what) = first_model(&file.facts)?;
    let importer = reach.importer(&file.rel)?;
    let message = format!(
        "only modules that depend on this one import this file, such as '{importer}', so a fresh start does not build {what}"
    );
    Some(("OD516", message))
}

/// The first model or controller a file defines, as OD516 names it. A class extending a controller
/// of the file is one too, but the class it extends comes first.
fn loaded_class(facts: &PyFacts) -> Option<String> {
    let controllers = facts
        .controllers
        .iter()
        .filter(|c| !c.routes.is_empty() || c.bases.contains(&ClassBase::Root))
        .map(|c| (c.pos, format!("controller '{}'", c.name)));
    first_model(facts)
        .into_iter()
        .chain(controllers)
        .min_by_key(|(pos, _)| *pos)
        .map(|(_, what)| what)
}

/// The first model class a file defines, or extends, as OD516 names it.
fn first_model(facts: &PyFacts) -> Option<(Pos, String)> {
    let models = facts.classes.iter().map(|class| {
        let what = if class.new_model {
            "model"
        } else {
            "the extension of model"
        };
        (class.pos, format!("{what} '{}'", class.model))
    });
    models.min_by_key(|(pos, _)| *pos)
}

fn same_module_xmlids<'m>(index: &Index<'m>, mi: usize, series: Option<Series>, out: &mut Out<'m>) {
    let module = &index.modules[mi];
    let scope = index.scope(mi);
    let outside = index.partial_scope(&scope).then_some(&scope);
    // base_data.sql creates base's bootstrap records before any data file loads.
    let bootstrapped = module.name == "base";
    let first_def = first_defs(module);
    for file in &module.data {
        let Some(rank) = file.rank else { continue };
        for r in &file.facts.refs {
            let id = full_id(&module.name, &r.id);
            if let Some(&(def_rank, def_line)) = first_def.get(&id)
                && (def_rank, def_line) > (rank, r.pos.line)
                && !bootstrapped
                && !registry_id(index, module, series, outside, &id)
            {
                let place = load_place(module, series, def_rank, rank);
                out.push(
                    &file.path,
                    "OD308",
                    r.pos,
                    format!("'{}' is defined {place}, which loads after this reference", r.id),
                );
            }
        }
    }
}

/// Where each of the module's own XML ids is first defined, as (load rank, line).
fn first_defs(module: &Module) -> FxHashMap<String, (usize, u32)> {
    let mut first_def: FxHashMap<String, (usize, u32)> = FxHashMap::default();
    for file in &module.data {
        for def in &file.facts.defs {
            if let Some(rank) = file.rank.filter(|_| own_id(module, &def.id)) {
                first_def
                    .entry(full_id(&module.name, &def.id))
                    .or_insert((rank, def.pos.line));
            }
        }
    }
    first_def
}

/// A dotted id naming another module overrides that module's record, and defines nothing here.
fn own_id(module: &Module, id: &str) -> bool {
    id.split_once('.').is_none_or(|(m, _)| m == module.name)
}

/// OD303 on each definition that repeats an earlier one of its file, as `rewrites_in_a_file` and
/// `renumbers` tell, and on each CSV row that creates the record of an earlier one.
fn ids_repeated_in_a_file<'m>(on: &Repeats<'_, 'm>, out: &mut Out<'m>) {
    let module = on.module;
    let first_def = first_defs(module);
    for file in &module.data {
        let mut in_file: FxHashMap<String, Seen<'m>> = FxHashMap::default();
        for (def, later) in id_defs(on, file) {
            let id = full_id(&module.name, &def.id);
            let first = first_def.get(&id);
            let earlier = in_file.entry(id).or_default();
            let exists =
                || !own_id(module, &def.id) || first.is_some_and(|(rank, _)| file.rank.is_none_or(|r| *rank < r));
            let rewritten = on.rewrites_in_a_file(earlier, &later) || on.creates_again(earlier, &later) && !exists();
            if rewritten || on.renumbers(earlier, &later) {
                let mut message = format!("XML id '{}' is already defined earlier in this file", def.id);
                if !rewritten {
                    message.push_str(&format!(", and {RENUMBERED}"));
                }
                out.push(&file.path, "OD303", def.pos, message);
            }
            earlier.add(later, module);
        }
    }
}

/// What one element defines an XML id as, for later definitions to compare with.
struct IdDef<'m> {
    rel: &'m str,
    /// None when only a run tells it.
    model: Option<&'m str>,
    /// The other model a `<template>` of a theme may have, in a module of an unknown series.
    or_model: Option<&'m str>,
    /// None for a tag such as `<template>` or `<menuitem>`.
    write: Option<&'m RecordWrite>,
    /// As `XmlDef::spelled`.
    spelled: &'m [String],
    no_create: bool,
}

/// What the definitions of one id gave its record before another.
#[derive(Default)]
struct Seen<'m> {
    first: Option<IdDef<'m>>,
    /// One of them is a tag.
    tag: bool,
    fields: FxHashSet<&'m str>,
    /// The subfields of lines, each by its column path and the id of the line.
    lines: FxHashSet<(&'m [String], &'m str)>,
    /// The properties, each by the name of its field and its own.
    properties: FxHashSet<(&'m str, &'m str)>,
}

impl<'m> Seen<'m> {
    fn add(&mut self, def: IdDef<'m>, module: &Module) {
        self.tag |= def.write.is_none();
        self.fields.extend(def.spelled.iter().map(String::as_str));
        for (write, field) in def.write.iter().flat_map(|w| w.fields.iter().map(move |f| (w, f))) {
            self.fields.insert(&field.name);
            let properties = field.properties.iter().flatten();
            self.properties
                .extend(properties.map(|name| (field.name.as_str(), name.as_str())));
            let path = field.cell.as_ref().map_or(&[][..], |cell| &cell.path);
            for part in (2..=path.len()).map(|depth| &path[..depth]) {
                self.lines.extend(line_ids(write, part, module).map(|id| (part, id)));
            }
        }
        self.first.get_or_insert(def);
    }
}

/// Each definition of a data file, in file order, with what it defines its id as.
fn id_defs<'m>(on: &Repeats<'_, 'm>, file: &'m SourceFile<DataFacts>) -> impl Iterator<Item = (&'m XmlDef, IdDef<'m>)> {
    let series = on.series;
    let writes: FxHashMap<Pos, &RecordWrite> = file.facts.writes.iter().map(|w| (w.pos, w)).collect();
    let theme = on.module.name.starts_with("theme_");
    file.facts
        .defs
        .iter()
        .filter(|d| !d.assigned && !d.nested)
        .map(move |def| {
            let written = def.model.as_deref();
            let (model, or_model) = match written {
                Some(model) if theme && def.themed => theme_tag_models(model, series),
                _ => (written, None),
            };
            let id_def = IdDef {
                rel: &file.rel,
                model,
                or_model,
                write: writes.get(&def.pos).copied(),
                spelled: &def.spelled,
                no_create: def.no_create,
            };
            (def, id_def)
        })
}

/// Values are not compared, so a plain copy is reported too, and renaming it would duplicate the
/// record: the hint has to offer both fixes. A model clash cannot be a copy, so its message offers
/// only the rename.
const REPEATED_ID_HINT: &str =
    "remove the copy when the two say the same thing, or rename one when both are meant to exist";

/// The name a `<report>` and a `<record>` of the tag's model share. The parser, blind to the series,
/// calls the tag's model `ir.actions.report`, but through 10.0 the tag writes `ir.actions.report.xml`.
/// No later series has that model, so a module of an unknown series that names it counts as one
/// through 10.0.
fn report_tag_model(model: &str, series: Option<Series>) -> &str {
    if model == "ir.actions.report.xml" && series.is_none_or(|s| s < REPORT_MODEL) {
        "ir.actions.report"
    } else {
        model
    }
}

/// The model a theme gives a `<template>` or `<asset>`, which the parser, blind to the module,
/// calls `model`, then the other one it may be when no series tells. Every series with the
/// `<asset>` tag makes it a `theme.ir.asset` (18.0 `odoo/tools/convert.py:541`, 20.0 `:579`).
fn theme_tag_models(model: &str, series: Option<Series>) -> (Option<&str>, Option<&str>) {
    match (model, series) {
        ("ir.ui.view", Some(s)) if s < THEME_VIEWS => (Some(model), None),
        ("ir.ui.view", _) => (Some("theme.ir.ui.view"), series.is_none().then_some(model)),
        _ => (Some("theme.ir.asset"), None),
    }
}

/// The models of two definitions of one id, when they are not the same one.
fn other_model<'m>(first: &IdDef<'m>, later: &IdDef<'m>, series: Option<Series>) -> Option<(&'m str, &'m str)> {
    let models = first.model.zip(later.model)?;
    let same = report_tag_model(models.0, series) == report_tag_model(models.1, series)
        || first.or_model == Some(models.1)
        || later.or_model == Some(models.0);
    (!same).then_some(models)
}

/// What a message says of a record whose `sequence` a later definition replaces without naming it.
const RENUMBERED: &str =
    "auto_sequence overwrites its 'sequence'; merge the two records, or move this one out of the auto_sequence root";

/// How a later definition writes a field, against the earlier ones of its record.
enum Effect {
    /// None of them writes it, or the value reads as an addition to theirs.
    Adds,
    /// What they gave stays, or only a run tells whether it does.
    Merges,
    /// With what a message calls the field, or the subfield of a line, that it replaces.
    Replaces(String),
}

/// What tells how the definitions that repeat an XML id of `module` write its record.
struct Repeats<'a, 'm> {
    index: &'a Index<'m>,
    module: &'m Module,
    scope: &'a Scope,
    series: Option<Series>,
}

impl<'m> Repeats<'_, 'm> {
    /// `field` of `model`, when the scan sees its type.
    fn typed(&self, model: &str, field: &str) -> Option<FieldInfo<'m>> {
        let info = self.index.field(model, field, self.scope).ok().flatten()?;
        (!info.unsure && info.ftype != UNREAD_TYPE).then_some(info)
    }

    fn effect(&self, write: &RecordWrite, field: &FieldWrite, earlier: &Seen) -> Effect {
        if field.incremental || !earlier.fields.contains(field.name.as_str()) {
            return Effect::Adds;
        }
        let replaced = self.replaced(write, field, earlier);
        replaced.map_or(Effect::Merges, Effect::Replaces)
    }

    /// What `field` of `write` replaces of the values the `earlier` definitions give it.
    fn replaced(&self, write: &RecordWrite, field: &FieldWrite, earlier: &Seen) -> Option<String> {
        let info = self.typed(&write.model, &field.name);
        let named = field.properties.as_ref().is_some_and(|names| !names.is_empty());
        let replaces = match (info.as_ref().map(|i| i.ftype), &field.cell) {
            (Some("Properties"), _) => !self.keeps_properties(field, earlier),
            (None, _) if named => !self.keeps_properties(field, earlier),
            (_, Some(cell)) => return self.replaced_column(write, cell, earlier),
            (Some("One2many" | "Many2many"), None) => {
                field.clears_rows == RowsClear::Maybe || surely_clears(field.clears_rows, self.series)
            }
            _ => true,
        };
        replaces.then(|| field.name.clone())
    }

    /// The field a CSV column of `write` replaces, or the subfield of a line an `earlier` row names
    /// too, from the first step of the column to its last. For a One2many the import creates a line
    /// for each row, or links and updates the line it names (18.0
    /// `odoo/addons/base/models/ir_fields.py:758-762`, 20.0 `:747-751`), so only empty cells
    /// replace it.
    fn replaced_column(&self, write: &RecordWrite, cell: &CsvCell, earlier: &Seen) -> Option<String> {
        let mut model = Some(write.model.clone());
        for depth in 1..=cell.path.len() {
            let part = &cell.path[..depth];
            let name = &part[depth - 1];
            let info = model.and_then(|m| self.typed(&m, name));
            let filled = cells(write).any(|c| c.filled && c.path.starts_with(part));
            // A property of any type is written whole, and any other field may be a One2many.
            let through = (depth < cell.path.len() || cell.by_id) && !name.contains('.');
            let ftype = info.as_ref().map(|i| i.ftype).or(through.then_some("One2many"));
            if self.replaces_cells(ftype, filled) && self.names_again(write, part, earlier) {
                return Some(part.join("/"));
            }
            model = info.and_then(|i| i.comodel);
        }
        None
    }

    /// Whether the cells a row gives a field of this type, some `filled`, replace its value.
    fn replaces_cells(&self, ftype: Option<&str>, filled: bool) -> bool {
        match ftype {
            Some("One2many") => !filled && surely_clears(RowsClear::Falsy, self.series),
            Some("Many2many") => filled || surely_clears(RowsClear::Falsy, self.series),
            _ => true,
        }
    }

    /// Whether an `earlier` row gives the field at `part`, of a line both name when it is one of a
    /// line.
    fn names_again(&self, write: &RecordWrite, part: &[String], earlier: &Seen) -> bool {
        part.len() == 1 || line_ids(write, part, self.module).any(|id| earlier.lines.contains(&(part, id)))
    }

    /// Whether a value of a `Properties` field names none of the properties the `earlier` values
    /// gave, as far as they read. A false value keeps none.
    fn keeps_properties(&self, field: &FieldWrite, earlier: &Seen) -> bool {
        if self.series.is_some_and(|s| s < PROPERTIES_MERGE) {
            return false;
        }
        let Some(names) = &field.properties else { return true };
        let given = |name: &String| earlier.properties.contains(&(field.name.as_str(), name.as_str()));
        !names.is_empty() && !names.iter().any(given)
    }

    /// Whether Odoo writes a generated `sequence` over the one an `earlier` definition names.
    fn renumbers(&self, earlier: &Seen, later: &IdDef) -> bool {
        let unnamed = |w: &RecordWrite| w.auto_sequence && w.fields.iter().all(|f| f.name != "sequence");
        later
            .write
            .is_some_and(|w| unnamed(w) && self.typed(&w.model, "sequence").is_some())
            && earlier.fields.contains("sequence")
            && self.series.is_some_and(|s| s >= AUTO_SEQUENCE)
    }

    /// Whether `later` undoes what the `earlier` definitions of its id in one file set up. Odoo
    /// writes a definition field by field, so a `<record>` naming other fields is a second phase of
    /// the first. This takes `any` against the `all` of OD323, and ignores `forcecreate`: a repeat
    /// within one file is far more likely a copy than a deliberate update.
    fn rewrites_in_a_file(&self, earlier: &Seen, later: &IdDef) -> bool {
        let Some(first) = &earlier.first else {
            return false;
        };
        let replaces = |w, f| matches!(self.effect(w, f, earlier), Effect::Replaces(_));
        other_model(first, later, self.series).is_some()
            || later.write.is_none_or(|w| w.fields.iter().any(|f| replaces(w, f)))
    }

    /// Whether `later` is a CSV row in one batch with the `earlier` one of its file, so that both
    /// create the record of their id unless it exists.
    fn creates_again(&self, earlier: &Seen, later: &IdDef) -> bool {
        let row = later.write.is_some_and(|w| w.csv && !w.fields.is_empty());
        row && earlier.first.is_some() && self.series.is_some_and(|s| s >= CSV_BATCH)
    }

    /// What `later` overwrites of the `earlier` files' definitions, None when it reads as a
    /// deliberate update. A field that keeps what they gave it decides nothing, so the message then
    /// names the others. It names them after a tag too, which spells a field by its attribute.
    fn overwrites(&self, earlier: &Seen, later: &IdDef) -> Option<String> {
        let mut names: Vec<String> = vec![];
        let mut merges = false;
        if let Some(write) = later.write {
            for field in &write.fields {
                match self.effect(write, field, earlier) {
                    Effect::Adds => return None,
                    Effect::Merges => merges = true,
                    Effect::Replaces(name) => names.push(name),
                }
            }
            if names.is_empty() {
                return self.renumbers(earlier, later).then(|| RENUMBERED.to_owned());
            }
        }
        let what = if merges || earlier.tag && later.write.is_some() {
            let mut named = FxHashSet::default();
            names.retain(|name| named.insert(name.clone()));
            format!("'{}'", names.join("', '"))
        } else {
            "the fields both name".to_owned()
        };
        Some(format!("this definition overwrites {what}; {REPEATED_ID_HINT}"))
    }
}

/// The columns of a CSV row.
fn cells(write: &RecordWrite) -> impl Iterator<Item = &CsvCell> {
    write.fields.iter().filter_map(|f| f.cell.as_ref())
}

/// The lines whose subfield at `part` a CSV row writes, by the id the row names them with, without
/// the prefix of its own `module`.
fn line_ids<'w>(write: &'w RecordWrite, part: &[String], module: &Module) -> impl Iterator<Item = &'w str> {
    let line = &part[..part.len() - 1];
    let ids = cells(write)
        .filter(move |c| c.by_id && c.path == line)
        .flat_map(|c| &c.ids);
    ids.map(|id| match id.split_once('.') {
        Some((prefix, local)) if prefix == module.name => local,
        _ => id,
    })
}

/// The finding on `later` repeating what the files before its own define under `id`. A later
/// `<record>` that adds a field, or adds to one, reads as a deliberate update, as does one that
/// replaces nothing: it names no field, or only fields that keep what they hold, and
/// `auto_sequence` writes over no `sequence`. A `<record>` or `<template>` declares with
/// `forcecreate` that the record exists, which says nothing of a record of another model.
fn repeated(id: &str, earlier: &Seen, later: &IdDef, on: &Repeats) -> Option<String> {
    let first = earlier.first.as_ref()?;
    if let Some((model, other)) = other_model(first, later, on.series) {
        return Some(format!(
            "XML id '{id}' is already a record of {model} in {}, and this definition is one of {other}; rename one",
            first.rel
        ));
    }
    if later.no_create {
        return None;
    }
    let overwrites = on.overwrites(earlier, later)?;
    Some(format!(
        "XML id '{id}' is already defined in {}, and {overwrites}",
        first.rel
    ))
}

/// OD323 on what loaded data files define under an id of the module that another of them defines.
/// Installing writes every definition of one model, so each field ends up as the last definition
/// naming it left it. The exceptions are `groups` on a `<menuitem>`, and up to 16.0 on a `<report>`
/// or `<act_window>`, which links and unlinks, the fields `Repeats::effect` finds to merge, and a
/// `sequence` that `auto_sequence` writes unnamed. Demo data is meant to update what the data
/// created.
fn ids_repeated_across_files<'m>(on: &Repeats<'_, 'm>, out: &mut Out<'m>) {
    let module = on.module;
    let mut seen: FxHashMap<String, Seen<'m>> = FxHashMap::default();
    for file in module.data.iter().filter(|f| f.rank.is_some() && !f.demo) {
        let own = id_defs(on, file).filter(|(def, _)| own_id(module, &def.id));
        let defs: Vec<_> = own
            .map(|(def, later)| (full_id(&module.name, &def.id), def, later))
            .collect();
        for (id, def, later) in &defs {
            if let Some(message) = seen.get(id).and_then(|earlier| repeated(&def.id, earlier, later, on)) {
                out.push(&file.path, "OD323", def.pos, message);
            }
        }
        for (id, _, later) in defs {
            seen.entry(id).or_default().add(later, module);
        }
    }
}

/// The field class that sets the `type` attribute Odoo compares, which Image inherits from Binary.
fn odoo_type(ftype: &str) -> &str {
    if ftype == "Image" { "Binary" } else { ftype }
}

/// Whether Odoo sees two field types as different, which a type the scan cannot tell may not be.
fn types_differ(a: &str, b: &str) -> bool {
    a != UNREAD_TYPE && b != UNREAD_TYPE && odoo_type(a) != odoo_type(b)
}

/// The registry creates the `ir.model` and `ir.model.fields` ids of a module's models before any of
/// its data files load, so a record with such an id only updates it. Pass `module`'s scope as
/// `outside` when that scope is partial, since the id may then be spelled from a table the scan
/// cannot tell, or `None` when the caller needs no such guard. `module` defines the id and Odoo creates
/// registry ids under the module it loads, so `module`'s own scope is the one to ask.
fn registry_id(index: &Index, module: &Module, series: Option<Series>, outside: Option<&Scope>, id: &str) -> bool {
    let local = id.split_once('.').map_or(id, |(_, l)| l);
    module.python.iter().flat_map(|f| &f.facts.classes).any(|c| {
        let mut prefixes = index.field_prefixes(&c.model, series).into_iter();
        local == format!("model_{}", c.model.replace('.', "_"))
            || prefixes.any(|p| local.starts_with(&p))
            || outside.is_some_and(|scope| index.unseen_table_id(c, local, series, scope))
    })
}

fn load_place(module: &Module, series: Option<Series>, def_rank: usize, rank: usize) -> String {
    if def_rank == rank {
        return "further down this file".to_owned();
    }
    let file = module.manifest.loaded_files(series).nth(def_rank);
    format!("in {}", file.unwrap_or_default())
}

/// The start of every name `base` builds at runtime, read in place of what its code shows. Odoo
/// builds a model from an `ir.model` row only for `state = 'manual'`, and such a row's name must
/// start with `x_` (18.0
/// `odoo/addons/base/models/ir_model.py:279-280`, `:482-483`, `:494-500`, `:515-517`; 20.0
/// `odoo/addons/base/models/ir_model.py:293-294`, `:560-566`, `odoo/orm/model_classes.py:584-586`).
pub(crate) const CUSTOM_MODEL_START: &str = "x_";

/// The start of the `state = 'manual'` fields a custom model gains, beyond those of every model and
/// of `MAIL_MIXINS`: `base` gives it no parents and no other fields (18.0
/// `odoo/addons/base/models/ir_model.py:482-490`, `:686-690`, `:1374-1378`; 20.0
/// `odoo/addons/base/models/ir_model.py:546-558`, `:771-775`, `odoo/orm/model_classes.py:612-618`).
const CUSTOM_FIELD_START: &str = "x_";

/// The parents `mail` adds to a custom model whose `ir.model` row asks for them (18.0
/// `addons/mail/models/ir_model.py:101-116`; 20.0 `addons/mail/models/ir_model.py:72-88`).
const MAIL_MIXINS: [&str; 3] = ["mail.thread", "mail.activity.mixin", "mail.thread.blacklist"];

/// The names the modules of a scope may build at runtime, and the fields a custom one of them may
/// hold. A model another module spells out is still that module's unless the name fits, so a name
/// that fits nothing is a real gap in `depends`.
struct BuiltModels<'m> {
    starts: Vec<&'m str>,
    names: Vec<&'m str>,
    /// `base` is among these modules: it builds custom models, whatever its code shows.
    custom: bool,
    /// The fields of `MAIL_MIXINS` and of the models they inherit, in any indexed module, short of
    /// the fields of `base`. `None` when `mail` is not indexed, as the database may still install
    /// it, or when the scan cannot read all of a mixin's fields: a custom model may then hold any.
    mixin_fields: Option<FxHashSet<&'m str>>,
}

impl<'m> BuiltModels<'m> {
    fn of(module: &'m Module) -> Self {
        let loaded = || module.python.iter().filter(|f| builds_models(&f.rel));
        Self {
            starts: loaded()
                .flat_map(|f| &f.facts.built_model_starts)
                .map(String::as_str)
                .collect(),
            names: loaded()
                .flat_map(|f| &f.facts.built_model_names)
                .map(String::as_str)
                .collect(),
            custom: false,
            mixin_fields: None,
        }
    }

    /// The names the modules of `scope` that `keep` admits may build. `base` sets `custom` and
    /// `mixin_fields` and adds no start or name: the only models it builds at runtime are custom
    /// ones, whatever its code shows. Another module's start counts only when it holds a dot, as
    /// model names usually do: an empty or dotless one, such as the `"s"` of `"s" + kind`, would let
    /// an always-installed module silence every name it starts, so it counts for module `mi` alone.
    fn of_scope(index: &Index<'m>, mi: usize, scope: &Scope, keep: impl Fn(usize) -> bool) -> Self {
        let mut built = Self {
            starts: vec![],
            names: vec![],
            custom: false,
            mixin_fields: None,
        };
        let seen = index
            .modules
            .iter()
            .enumerate()
            .filter(|&(i, _)| scope.sees(i) && keep(i));
        for (i, module) in seen {
            if module.name == "base" {
                built.custom = true;
                built.mixin_fields = Self::mixin_fields(index);
                continue;
            }
            let of = Self::of(module);
            let shared = of.starts.into_iter().filter(|start| i == mi || start.contains('.'));
            built.starts.extend(shared);
            built.names.extend(of.names);
        }
        built
    }

    /// `mixin_fields` as `index` reads them. A field of `base` is left out: whether a custom model
    /// holds it is what resolving the path on the scope already says. A class of a mixin in a file
    /// that does not parse, or with a parent the scan cannot read, may add any field.
    fn mixin_fields(index: &Index<'m>) -> Option<FxHashSet<&'m str>> {
        let mut fields = FxHashSet::default();
        for mixin in MAIL_MIXINS {
            let chain = index.chain_classes(mixin);
            for &(mi, class) in chain.iter().filter(|(_, class)| class.model != "base") {
                if class.unread || index.unread_parents(mi, class, &chain, &class.opaque_bases) {
                    return None;
                }
                fields.extend(class.fields.iter().map(|field| field.name.as_str()));
            }
        }
        index.by_name.contains_key("mail").then_some(fields)
    }

    /// Whether the code of these modules may build `model`.
    fn spells(&self, model: &str) -> bool {
        self.names.contains(&model) || self.starts.iter().any(|start| model.starts_with(start))
    }

    fn fit(&self, model: &str) -> bool {
        self.spells(model) || (self.custom && model.starts_with(CUSTOM_MODEL_START))
    }

    /// Whether a model these modules build may hold `field` out of the scan's sight. One built by
    /// code may hold anything; a custom one only what `custom_holds` admits.
    fn may_hold(&self, model: &str, field: &str) -> bool {
        self.spells(model) || (self.custom && model.starts_with(CUSTOM_MODEL_START) && self.custom_holds(field))
    }

    fn custom_holds(&self, field: &str) -> bool {
        field.starts_with(CUSTOM_FIELD_START) || self.mixin_fields.as_ref().is_none_or(|f| f.contains(field))
    }
}

/// The modules there when Odoo reads a domain, and what they may build.
#[derive(Clone, Copy)]
struct Present<'a, 'm> {
    scope: &'a Scope,
    built: &'a BuiltModels<'m>,
}

/// A module's scope and what its `Ctx` reads of it, built the same way for each module checked.
struct ModuleScope<'m> {
    mi: usize,
    scope: Scope,
    scope_built: BuiltModels<'m>,
    ahead_built: BuiltModels<'m>,
}

impl<'m> ModuleScope<'m> {
    fn of(index: &Index<'m>, mi: usize, scope: Scope) -> Self {
        Self {
            mi,
            scope_built: BuiltModels::of_scope(index, mi, &scope, |_| true),
            ahead_built: BuiltModels::of_scope(index, mi, &scope, |i| !index.follows(i, mi)),
            scope,
        }
    }
}

#[derive(Clone, Copy)]
struct Ctx<'a, 'm> {
    index: &'a Index<'m>,
    mi: usize,
    module: &'m Module,
    scope: &'a Scope,
    /// The scope of what Odoo reads as it sets up the module's Python fields and attributes, and of
    /// the queries it runs ahead of the module's data (`SqlColumn::before_data`, `pre_init_hook`).
    setup: &'a Scope,
    /// `scope` and what installing the module auto-installs with it.
    installs: &'a Scope,
    /// `installs`, short of what loads after the module.
    loaded: &'a Scope,
    /// The module builds model names at runtime outside tests, examples and upgrade scripts, so its
    /// models and their ids cannot be listed. Never `base`, whose runtime models `scope_built` reads
    /// as `custom`.
    dynamic: bool,
    /// What the modules of `scope` may build, the module included, outside tests, examples and
    /// upgrade scripts, with `base` read as `custom`.
    scope_built: &'a BuiltModels<'m>,
    /// `scope_built` short of the always-installed modules that depend on this one: they load after
    /// it, so what they build does not exist while it loads, as `model_status` reads them.
    ahead_built: &'a BuiltModels<'m>,
    /// A module in scope depends on one that is not indexed, such as an Enterprise module, which
    /// may hold anything a rule misses.
    partial: bool,
    /// A module in scope loads a data file the scan cannot read, which may hold a model, a field, an
    /// XML id, a view element, an access row or a value of a record, but no Python or JS.
    lost: bool,
    /// A module in scope has a file the scan cannot read at all, which may name any method.
    unread_text: bool,
    series: Option<Series>,
    /// The access rows in scope that let public or portal users at a model.
    grants: &'a Grants<'m>,
}

impl<'a, 'm> Ctx<'a, 'm> {
    fn new(
        index: &'a Index<'m>,
        own: &'a ModuleScope<'m>,
        setup: &'a Scope,
        installs: &'a Scope,
        loaded: &'a Scope,
        series: Option<Series>,
        grants: &'a Grants<'m>,
    ) -> Self {
        let module = &index.modules[own.mi];
        Ctx {
            index,
            mi: own.mi,
            module,
            scope: &own.scope,
            setup,
            installs,
            loaded,
            dynamic: names_models_at_runtime(module),
            scope_built: &own.scope_built,
            ahead_built: &own.ahead_built,
            partial: index.partial_scope(&own.scope),
            lost: index.lost_scope(&own.scope),
            unread_text: index.unread_in(&own.scope),
            series,
            grants,
        }
    }
}

impl<'m> Ctx<'_, 'm> {
    /// Whether a dependency outside the index may add a method to `model`. It loads before this
    /// module, and Odoo refuses to extend a model the registry does not hold yet, so it reaches a
    /// model of this module only through a class or a parent the module does not hold.
    fn may_gain(&self, model: &str) -> bool {
        self.partial && !self.index.holds_model(self.mi, model, self.scope)
    }

    /// Whether another module may add a field to `model`. As for `may_gain`, one that loads first
    /// reaches a model of this module only through a class or a parent the module does not hold.
    fn may_add_field(&self, model: &str) -> bool {
        !self.index.holds_fields(self.mi, model, self.scope)
    }

    /// Whether a dependency outside the index, or a file in scope that does not parse, may supply
    /// what a path lacks. Neither can change the type of a field found on the way.
    fn may_supply(&self, e: &PathError<'_>) -> bool {
        match e {
            PathError::Missing { model, .. } | PathError::Hidden { model, .. } => {
                (self.partial && self.may_add_field(model)) || self.index.unread_class(model, self.scope)
            }
            PathError::NotRelational { .. } => false,
        }
    }

    /// Whether `model` may exist once the modules of `built` have built theirs, which Odoo does as
    /// each loads, ahead of the modules that depend on it (18.0 `odoo/modules/loading.py:156`,
    /// `:186`, `:195`; 20.0 `:142`, `:172`, `:181`). The module's own flag covers a class whose
    /// `_name` is any expression, and its unparsed and unknown-series files, never for `base`
    /// (`names_models_at_runtime`). Another module's start is in `built` only when it holds a dot
    /// (`BuiltModels::of_scope`).
    fn may_build(&self, model: &str, built: &BuiltModels<'_>) -> bool {
        self.dynamic || built.fit(model)
    }

    /// Whether `model` may be one the modules of `built` build at runtime and hold `field` there:
    /// any field on one their code builds, only what `BuiltModels::may_hold` admits on a custom one.
    /// A class in scope that introduces the model spells it out, so the scan reads its fields
    /// whatever `built` fits: a module that names its models through a helper fits all of its own.
    fn built_holds(&self, model: &str, field: &str, built: &BuiltModels<'_>) -> bool {
        !self.index.introduced(model, self.scope) && built.may_hold(model, field)
    }

    /// Whether the model where a path fails may hold the field out of the scan's sight, once the
    /// modules of `built` have built theirs. That model is the one to ask about, as a later step can
    /// be the one that hides the field. A data file only explains a missing field: one `depends`
    /// does not reach is found on the model, so it stays a gap unless `unseen` explains it or a file
    /// in scope that does not parse may add it.
    fn may_hide(&self, e: &PathError<'_>, built: &BuiltModels<'_>) -> bool {
        self.unseen(e, self.scope, built) || self.lost_field(e) || self.may_supply(e)
    }

    /// Whether a parent the scan cannot read, of a class in `scope` of `model` or of a model it
    /// inherits or delegates to, may give `model` a field. For a model only modules outside `scope`
    /// define, any class of it, its parents or `base` in any indexed module is judged, since any
    /// may be installed. A bare `**` names no delegate: see `Index::named_unread_delegate`.
    fn parents_may_give(&self, model: &str, scope: &Scope) -> bool {
        self.index.hidden_field_parents(model, scope)
            || self.index.named_unread_delegate(model, scope)
            || self.index.hidden_outside(model, scope)
    }

    /// Whether `e` fails on a model whose fields the scan cannot see: one a module of `built` builds
    /// at runtime, or for a missing field one a parent the scan cannot read, on `scope`, may give it.
    /// Odoo builds each class's model as the module loads and merges every parent's fields and the
    /// `_inherits` ones before it resolves any path, so this holds at setup too (18.0
    /// `odoo/modules/registry.py:290-292`, `:341`, `:345`, `odoo/models.py:733`, `:3653-3657`,
    /// `:3699`; 20.0 `odoo/orm/registry.py:449-451`, `:565`, `odoo/orm/model_classes.py:180`,
    /// `:395-399`, `:458`). `built_holds` stays on `self.scope`: the setup scope keeps its `visible`,
    /// which is all `introduced` reads. Nothing explains a field found there that is not relational.
    fn unseen(&self, e: &PathError<'_>, scope: &Scope, built: &BuiltModels<'_>) -> bool {
        match e {
            PathError::Missing { segment, model } => {
                self.built_holds(model, segment, built) || self.parents_may_give(model, scope)
            }
            PathError::Hidden { segment, model, .. } => self.built_holds(model, segment, built),
            PathError::NotRelational { .. } => false,
        }
    }

    /// Whether a data file the scan cannot read may add a field, a view or a default to `model`. A
    /// dependency's file loads before the module, so it cannot reach a model the module defines
    /// whole, while the module's own file can.
    fn lost_reaches(&self, model: &str) -> bool {
        self.lost && (self.module.lost_data() || self.may_add_field(model))
    }

    /// Whether a data file the scan cannot read may add the field a path lacks.
    fn lost_field(&self, e: &PathError<'_>) -> bool {
        matches!(e, PathError::Missing { model, .. } if self.lost_reaches(model))
    }

    /// Where `field` of `model`, found only outside the scope in module `named`, comes from.
    /// `Index::field` names the first module that defines the field, which need not be the one whose
    /// advice fixes the read (`Index::field_source`), so the clause picks again.
    fn field_clause(&self, model: &str, field: &str, named: &'m str) -> String {
        let (module, later) = self
            .index
            .field_source(model, field, self.scope, self.mi)
            .unwrap_or((named, false));
        source_clause(module, later)
    }

    /// The message of `e` on `path`, a field outside the scope worded by `field_clause`.
    fn path_message(&self, e: &PathError<'m>, path: &str) -> String {
        match e {
            PathError::Hidden { segment, model, module } => {
                format!(
                    "'{path}': field '{segment}' of {model} {}",
                    self.field_clause(model, segment, module)
                )
            }
            _ => e.message(path),
        }
    }

    /// A dependency outside the index may load a model the scope does not reach, or define one no
    /// indexed module does. `class` is the class that lists `model` as a parent. Returns whether it
    /// reported OD201 or OD202.
    fn model_ref(&self, out: &mut Out<'m>, path: &'m Path, model: &Spanned<String>, class: Option<&ClassFact>) -> bool {
        let name = &model.value;
        let late = || class.and_then(|_| self.late_introducer(name));
        let (code, message) = match self.model_gap(name, class) {
            None => return false,
            Some(Status::Hidden(m)) => (
                "OD202",
                late().unwrap_or_else(|| format!("model '{name}' comes from module {m}; add it to depends")),
            ),
            Some(_) => ("OD201", late().unwrap_or_else(|| self.missing_model(name, class))),
        };
        out.push(path, code, model.pos, message);
        true
    }

    /// The `Hidden` or `Missing` status `model_ref` reports for `model`, none when it stays silent.
    fn model_gap(&self, model: &str, class: Option<&ClassFact>) -> Option<Status<'m>> {
        match self.index.model_status(model, self.scope, Some((self.mi, class))) {
            Status::Visible => None,
            Status::Hidden(_) if self.partial || self.scope_built.fit(model) => None,
            Status::Missing if self.partial || self.may_build(model, self.ahead_built) => None,
            gap => Some(gap),
        }
    }

    /// The OD201 message for `model` when no class of this module introduces it: a module that
    /// loads after this one (`Index::follows`) has no class in the registry when this module needs
    /// the model. One that depends on this module would make a cycle in `depends`; for `base`, every
    /// other module loads after it, since Odoo loads `base` alone first (18.0
    /// `odoo/modules/loading.py:407-409`, 20.0 `:359-361`).
    fn missing_model(&self, model: &str, class: Option<&ClassFact>) -> String {
        match self.index.dependent_introducer(model, self.mi) {
            Some(m) => format!("model '{model}' {}", source_clause(m, true)),
            None => self.undefined_model(model, Some((self.mi, class))),
        }
    }

    /// The message for `model` when no class `model_status` counts for `reader` introduces it. Odoo
    /// refuses to extend a model absent from the registry, and `env[...]` raises `KeyError` for one
    /// (18.0 `odoo/modules/registry.py:232-234`, 20.0 `odoo/orm/registry.py:392-394`), so a module
    /// that only extends it is no source to depend on: the message names one, unless only this
    /// module's own classes or classes `model_status` skips for `reader` hold it. Those keep the
    /// plain text, since a baseline keys on the message.
    fn undefined_model(&self, model: &str, reader: Option<(usize, Option<&ClassFact>)>) -> String {
        match self.index.extender(model, self.mi, reader) {
            Some(m) if !self.index.has_introducer(model) => {
                format!("no indexed class introduces model '{model}'; module {m} only extends it")
            }
            _ => format!("no indexed module defines model '{model}'"),
        }
    }

    /// The message for `model` as a parent of a class of this module when another class of it
    /// introduces the model: `model_status` did not count that one, so Odoo builds it after the
    /// class, and moving the class below it is the fix wherever else Odoo would find the model.
    fn late_introducer(&self, model: &str) -> Option<String> {
        let (_, c) = self
            .index
            .classes(model)
            .iter()
            .find(|(mi, c)| *mi == self.mi && c.new_model)?;
        Some(format!(
            "model '{model}' is not in the registry yet: class {} of this module introduces it after this class",
            c.class_name
        ))
    }

    /// `model_ref` for a data file. An unread file in scope may hold the `ir.model` record of a model
    /// no class defines, but not the class of one a module outside `depends` defines.
    fn data_model_ref(&self, out: &mut Out<'m>, path: &'m Path, model: &Spanned<String>) -> bool {
        !self.lost_model(&model.value) && self.model_ref(out, path, model, None)
    }

    /// Whether `data_model_ref` skips `model`, as an unread file may hold its `ir.model` record.
    fn lost_model(&self, model: &str) -> bool {
        self.lost
            && matches!(
                self.index.model_status(model, self.scope, Some((self.mi, None))),
                Status::Missing
            )
    }

    /// Whether `data_model_ref` reports OD201 or OD202 on `model` in this module's data.
    fn data_gap(&self, model: &str) -> bool {
        !self.lost_model(model) && self.model_gap(model, None).is_some()
    }

    /// Whether an extension of a view that `owner` names `model` in, from a file the manifest
    /// `listed`, skips its arch: OD201 or OD202 lands on the view of a checked `owner`, on the
    /// scope of its main data, and the scope of this module does not see `model` either, so the
    /// extension never loads where the model exists.
    fn view_model_gap(&self, owner: usize, listed: bool, model: &str) -> bool {
        if !listed || !self.data_gap(model) {
            return false;
        }
        if owner == self.mi {
            return true;
        }
        let index = self.index;
        let scope = index.scope(owner);
        // Most views extend one whose model its module sees: skip building that module's context.
        let visible = matches!(index.model_status(model, &scope, Some((owner, None))), Status::Visible);
        if visible || !index.modules[owner].checked {
            return false;
        }
        let own = ModuleScope::of(index, owner, scope);
        Ctx::new(
            index,
            &own,
            self.setup,
            self.installs,
            self.loaded,
            self.series,
            self.grants,
        )
        .data_gap(model)
    }

    fn dependencies(&self, out: &mut Out<'m>) {
        let me = self.index.by_name[self.module.name.as_str()];
        let manifest = &self.module.manifest_path;
        for dep in &self.module.manifest.depends {
            match self.index.by_name.get(dep.value.as_str()) {
                None => {
                    let rejected = self.index.rejected.get(dep.value.as_str()).map(|u| u.on(self.series));
                    let uninstallable = self.index.uninstallable.contains(dep.value.as_str());
                    if let Some(message) = unknown_dependency(&dep.value, rejected, uninstallable) {
                        out.push(manifest, "OD503", dep.pos, message);
                    }
                }
                Some(&d) if self.index.reaches(d, me) => out.push(
                    manifest,
                    "OD504",
                    dep.pos,
                    format!(
                        "module '{}' depends back on {}, so Odoo installs neither",
                        dep.value, self.module.name
                    ),
                ),
                Some(_) => {}
            }
        }
        self.implied_dependencies(out);
        self.unused_dependencies(out);
    }

    /// OD520 on a `depends` entry another entry already brings, naming the top of the chain.
    fn implied_dependencies(&self, out: &mut Out<'m>) {
        let depends = &self.module.manifest.depends;
        for (d, e) in self.index.implied_depends(self.mi) {
            let message = format!(
                "module '{}' already comes with '{}', also in depends",
                depends[d].value, depends[e].value
            );
            out.push(&self.module.manifest_path, "OD520", depends[d].pos, message);
        }
    }

    /// OD521 on a `depends` entry from which the module's words and view specs take nothing it alone
    /// brings. A module with `auto_install` is a bridge that exists to pull its dependencies in, as
    /// is one with no file but its manifest and `__init__.py`, and a text the scan lost may hold the
    /// use.
    fn unused_dependencies(&self, out: &mut Out<'m>) {
        let module = self.module;
        if module.manifest.auto_install != manifest::AutoInstall::Off
            || module.lost_text
            || is_shell(self.index, self.mi)
        {
            return;
        }
        let depends = &module.manifest.depends;
        for (d, set) in self.index.sole_brought(self.mi) {
            let used = self.index.takes_from(&module.words, &set, self.scope, self.mi)
                || self.index.locates_in(self.mi, &set, self.scope);
            if !used {
                let message = format!(
                    "nothing of module '{}' is used, nor of what only it brings",
                    depends[d].value
                );
                out.push(&module.manifest_path, "OD521", depends[d].pos, message);
            }
        }
    }

    /// OD518 on an import of a module outside `depends` that runs as the module loads, and OD519
    /// on what an import names that its module lacks. Upgrade scripts are no module code, an IoT
    /// handler runs on the box, nothing under `if TYPE_CHECKING:` runs, a function defined there
    /// included, and an import under a guard catching `ImportError` is covered for both rules.
    fn addon_imports(&self, out: &mut Out<'m>) {
        for file in &self.module.python {
            let dir = file.rel.split_once('/').map(|(dir, _)| dir);
            let upgrade = dir.is_some_and(|d| UPGRADE_DIRS.contains(&d));
            let Some(imports) = file.facts.imports.as_ref().filter(|_| !upgrade) else {
                continue;
            };
            let loads = dir != Some(IOT_DIR);
            for fact in imports.list.iter().filter(|f| f.guard != ImportGuard::Any) {
                self.fact_imports(out, file, fact, loads);
            }
        }
    }

    /// OD518 and OD519 on the addon imports of `fact` of `file`. A guard of either kind covers OD518,
    /// as the module loads either way, but OD519 only on a fault the guard catches: one catching
    /// only `ModuleNotFoundError` lets a missing name through.
    fn fact_imports(&self, out: &mut Out<'m>, file: &'m SourceFile<PyFacts>, fact: &ImportFact, loads: bool) {
        let checks_depends = loads && !fact.deferred && fact.guard == ImportGuard::Unguarded;
        for import in self.index.imports.addon_imports(&file.rel, fact) {
            if checks_depends && self.outside_depends(&import.addon) {
                let message = format!(
                    "'{}' comes from module {}; add it to depends",
                    import.text, import.addon
                );
                out.push(&file.path, "OD518", import.pos, message);
            }
            for fault in import.faults.iter().filter(|f| !f.guarded_by(fact.guard)) {
                let (pos, message) = unresolved_import(&import, fault);
                out.push(&file.path, "OD519", pos, message);
            }
        }
    }

    /// Whether `module` is another module than this one, outside its scope, and no dependency
    /// outside the index may bring it in.
    fn outside_depends(&self, module: &str) -> bool {
        let seen = self.index.by_name.get(module).is_some_and(|&mi| self.scope.sees(mi));
        module != self.module.name && !self.partial && !seen
    }

    /// OD203 on a path that fails on the scope, judged at the model where it fails as OD210 judges
    /// its domains, through `may_hide`, so the two cannot drift. Odoo reads it once the install is
    /// done, with every module in scope built.
    fn path(&self, out: &mut Out<'m>, file: &'m Path, model: &str, path: &Spanned<String>) {
        if let Err(e) = self.index.resolve_path(model, &path.value, self.scope)
            && !self.may_hide(&e, self.scope_built)
        {
            out.push(file, "OD203", path.pos, self.path_message(&e, &path.value));
        }
    }

    /// What a domain finds where Odoo checks it as the module loads from `validated` on. Before that
    /// it runs once the install is done, with all of `installs` there.
    fn checked_reach(&self, validated: Series) -> Present<'_, 'm> {
        if self.series.is_some_and(|s| s < validated) {
            self.installed()
        } else {
            Present {
                scope: self.loaded,
                built: self.ahead_built,
            }
        }
    }

    /// What a domain finds once the install is done.
    fn installed(&self) -> Present<'_, 'm> {
        Present {
            scope: self.installs,
            built: self.scope_built,
        }
    }

    /// OD210 on a path that fails on `scope` and past it on `reach`, which holds what is there when
    /// the domain is read. `scope` keeps its say: a model a module of `reach.built` builds may be
    /// spelled out by a module only `reach.scope` holds, which says nothing of the model built at
    /// runtime.
    fn domain_path(
        &self,
        out: &mut Out<'m>,
        file: &'m Path,
        model: &str,
        path: &Spanned<String>,
        reach: Present<'_, 'm>,
    ) {
        if let Some(message) = self.domain_gap(model, path, reach) {
            out.push(file, "OD210", path.pos, message);
        }
    }

    /// The message of `domain_path`, None on a path that holds or that the scan cannot judge.
    fn domain_gap(&self, model: &str, path: &Spanned<String>, reach: Present<'_, 'm>) -> Option<String> {
        let near = self.index.resolve_path(model, &path.value, self.scope).err()?;
        if self.may_hide(&near, reach.built) {
            return None;
        }
        let wider = Ctx {
            scope: reach.scope,
            ..*self
        };
        let e = self.index.resolve_path(model, &path.value, reach.scope).err()?;
        (!wider.may_hide(&e, reach.built)).then(|| wider.path_message(&e, &path.value))
    }

    /// OD203 on a path Odoo resolves as it sets up the model or as `_auto_init` reads it, when a
    /// failure refuses the install.
    /// The module's own data files load after that, so only an unread file of a module `setup_scope`
    /// records may add the field, and not to a model the module defines whole. A model a module
    /// ahead of this one builds and a parent the scan cannot read are weighed as `unseen` says, the
    /// parent on the setup scope.
    fn setup_path(&self, out: &mut Out<'m>, file: &'m Path, model: &str, path: &Spanned<String>) {
        if let Err(e) = self.index.resolve_path(model, &path.value, self.setup)
            && !self.may_supply(&e)
            && !matches!(&e, PathError::Missing { model, .. }
                if self.index.lost_scope(self.setup) && self.may_add_field(model))
            && !self.unseen(&e, self.setup, self.ahead_built)
        {
            out.push(file, "OD203", path.pos, self.path_message(&e, &path.value));
        }
    }

    fn python(&self, out: &mut Out<'m>) {
        let edited = OnceCell::new();
        for file in &self.module.python {
            let path = file.path.as_path();
            for class in file.facts.classes.iter().filter(|c| !c.unread) {
                self.class(out, path, &file.rel, class, &edited);
            }
            if !UPGRADE_DIRS.contains(&file.rel.split('/').next().unwrap_or_default()) {
                self.sql_columns(out, path, &file.facts.sql_columns);
                for r in &file.facts.xml_refs {
                    self.py_ref(out, path, r, true);
                }
                for r in &file.facts.guarded_refs {
                    self.guarded_ref(out, path, r);
                }
                for r in &file.facts.group_refs {
                    self.py_ref(out, path, r, false);
                }
                self.tours(out, path, &file.facts.tour_names);
                self.domains(out, path, &file.facts.domains);
            }
            self.env_models(out, path, &file.facts.env_models);
        }
    }

    /// OD206 on the `env['x']` lookups of a model no indexed module defines.
    fn env_models(&self, out: &mut Out<'m>, path: &'m Path, models: &[Spanned<String>]) {
        // A dependency outside the index may define any model, so a partial scope reports none.
        if self.partial {
            return;
        }
        // env['x'] for a model outside depends is usually guarded by `if 'x' in self.env`, a
        // dotless name is as likely a key of some other mapping called env, and a name that fits
        // what the scope builds may exist once its code has run.
        for model in models
            .iter()
            .filter(|m| m.value.contains('.') && !self.scope_built.fit(&m.value))
        {
            if matches!(self.index.model_status(&model.value, self.scope, None), Status::Missing) {
                out.push(path, "OD206", model.pos, self.undefined_model(&model.value, None));
            }
        }
    }

    /// OD332 on the tours a test runs that no indexed script registers. A test may run the tour of a
    /// module outside depends once it has skipped itself unless that module is installed, and a test
    /// bundle of a module outside the index, such as an Enterprise one, may add any.
    fn tours(&self, out: &mut Out<'m>, path: &'m Path, names: &[Spanned<String>]) {
        if self.partial || self.index.registry_open(TOUR_REGISTRY, self.installs) {
            return;
        }
        for name in names {
            if let Status::Missing = self.index.registry_status(TOUR_REGISTRY, &name.value, self.installs) {
                let message = format!("no indexed bundle registers tour '{}'", name.value);
                out.push(path, "OD332", name.pos, message);
            }
        }
    }

    /// OD231 and OD232 on the controllers of the module that Odoo serves.
    fn routes(&self, out: &mut Out<'m>) {
        let table = &self.index.routes;
        let name = self.module.name.as_str();
        let files: Vec<_> = self.module.python.iter().filter(|f| served(&f.rel)).collect();
        for file in &files {
            for class in table.module(name).filter(|c| c.rel == file.rel) {
                self.undecorated_overrides(out, &file.path, class);
            }
        }
        // A route that gives `methods` alone may widen an endpoint into a clash.
        let route_may_clash = |r: &RouteDef| !literal_urls(r).is_empty() || !matches!(r.methods, RouteKey::Absent);
        let class_may_clash = |c: &ClassAt| served(c.rel) && c.class.routes.iter().any(route_may_clash);
        if !table.module(name).any(|c| class_may_clash(&c)) {
            return;
        }
        let seen = |addon: &&str| self.index.by_name.get(addon).is_some_and(|&mi| self.scope.sees(mi));
        let mut classes: Vec<_> = table.addons().filter(seen).flat_map(|a| table.module(a)).collect();
        classes.retain(|c| served(c.rel));
        classes.sort_by_key(|c| (c.addon, c.rel, c.class.start));
        for (origin, message) in Paths::of(table.endpoints(&classes)).shadowed(self.index, name) {
            if let Some(file) = files.iter().find(|f| f.rel == origin.at.rel) {
                out.push(&file.path, "OD231", origin.route.pos, message);
            }
        }
    }

    /// OD232 on each method of `class` without a decorator that overrides a route method.
    fn undecorated_overrides(&self, out: &mut Out<'m>, path: &'m Path, class: ClassAt<'_>) {
        for def in &class.class.plain {
            let Some(routed) = self.index.routes.routed_ancestor(class, &def.value) else {
                continue;
            };
            let outcome = match self.series {
                Some(s) if s >= ROUTE_REDECORATED => "so Odoo logs a warning and routes it as if it had one",
                Some(_) => "so Odoo drops the route",
                None => "so Odoo drops the route before saas~15.3, and logs a warning from it",
            };
            let message = format!(
                "'{}' overrides the route of {} in module {} without @route(), {outcome}",
                def.value, routed.class.name, routed.addon
            );
            out.push(path, "OD232", def.pos, message);
        }
    }

    fn es_module_file(&self, out: &mut Out<'m>, fi: usize, file: &'m SourceFile<JsFacts>) {
        self.js(out, fi, file);
        // Only the imports of a test are checked: a unit test runs on a mock server whose models it
        // defines (18.0 `addons/web/static/tests/_framework/mock_server/mock_server.js:386`).
        if self.index.js_test(self.mi, fi) {
            return;
        }
        self.js_patches(out, self.mi, fi, file);
        self.owl_triggers(out, fi, file);
        self.services(out, file);
        for call in &file.facts.orm_calls {
            self.orm_call(out, &file.path, call);
        }
        // A base whose subclasses set their own template may name one that is never rendered.
        let index = self.index;
        for class in file
            .facts
            .classes
            .iter()
            .filter(|c| !index.template_base(self.mi, fi, &c.name))
        {
            if let Some(template) = &class.template {
                self.template_ref(out, &file.path, template);
            }
        }
    }

    fn js(&self, out: &mut Out<'m>, fi: usize, file: &'m SourceFile<JsFacts>) {
        let from = js_url(&self.module.name, &file.rel);
        let mut unexported: Vec<&str> = vec![];
        let mocked = |name: &&JsName| self.index.js_test(self.mi, fi) && hoot_adds(self.series, &from, name);
        for name in file.facts.names.iter().filter(|n| !mocked(n)) {
            if self.js_name(out, &file.path, &from, name) {
                unexported.push(&name.specifier);
            }
        }
        for specifier in &file.facts.specifiers {
            let check_page = !unexported.contains(&specifier.value.as_str());
            self.js_specifier(out, &file.path, fi, &from, specifier, check_page);
        }
    }

    /// The dependencies of a script Odoo runs as it is, and outside tests its RPC calls. Its patches
    /// stay unchecked: its classes come through `require`, which `js_class` does not follow.
    fn legacy_script(&self, out: &mut Out<'m>, fi: usize, file: &'m SourceFile<JsFacts>) {
        self.legacy_requires(out, fi, file);
        if !self.index.js_test(self.mi, fi) {
            self.owl_triggers(out, fi, file);
            self.services(out, file);
            for call in &file.facts.orm_calls {
                self.orm_call(out, &file.path, call);
            }
        }
    }

    /// OD616 on the services a script outside tests asks `useService()` for. One that a script of
    /// the module tests for with `"key" in env.services` may be missing on purpose, and a module
    /// outside the index, such as an Enterprise one, may register any.
    fn services(&self, out: &mut Out<'m>, file: &'m SourceFile<JsFacts>) {
        if self.partial {
            return;
        }
        let scripts = || {
            let files = self.module.js.iter().enumerate();
            files
                .filter(|&(fi, _)| !self.index.js_test(self.mi, fi))
                .map(|(_, f)| f)
        };
        for service in &file.facts.services {
            if !scripts().any(|f| f.facts.service_probes.contains(&service.value)) {
                self.registry_key(out, &file.path, ("OD616", SERVICE_REGISTRY, "service"), service);
            }
        }
    }

    /// OD601 and OD608 on the dependencies the loader waits for, as on an import: those listed, and
    /// before `LISTED_DEPS` the `require` calls of a define without a list. A relative one names no
    /// module the loader has.
    fn legacy_requires(&self, out: &mut Out<'m>, fi: usize, file: &'m SourceFile<JsFacts>) {
        let from = js_url(&self.module.name, &file.rel);
        let implicit = reads_requires(self.series);
        for define in file.facts.defines.iter().filter(|d| d.listed || implicit) {
            for dep in define.deps.iter().filter(|d| !d.value.starts_with('.')) {
                self.js_specifier(out, &file.path, fi, &from, dep, true);
            }
        }
    }

    /// A dependency outside the index may load the module a specifier names. It cannot add a file
    /// to that module, so a missing file is reported whatever the scope. `check_page` is false when
    /// OD601 already reports a name the specifier lacks, so the import gets one finding.
    fn js_specifier(
        &self,
        out: &mut Out<'m>,
        path: &'m Path,
        fi: usize,
        from: &str,
        specifier: &Spanned<String>,
        check_page: bool,
    ) {
        let module = |mi: usize| &self.index.modules[mi].name;
        // The import works when any file that claims the name is in scope and on the page.
        let claims = self.index.js_claims(from, &specifier.value);
        let message = match self.index.js_resolve(from, &specifier.value) {
            JsSpec::Missing(mi) => self.missing_js(mi, from, &specifier.value),
            JsSpec::Found(t) if !self.partial && !claims.iter().any(|c| self.scope.sees(c.module)) => format!(
                "'{}' comes from module {}, which is not in depends",
                specifier.value,
                module(t.module)
            ),
            JsSpec::Found(_) if check_page => return self.js_page(out, path, fi, claims, specifier),
            JsSpec::Found(_) | JsSpec::Outside => return,
        };
        out.push(path, "OD601", specifier.pos, message);
    }

    /// OD601's message for a path no file of module `mi` registers, telling a file Odoo does not
    /// transpile in this series apart from a missing one.
    fn missing_js(&self, mi: usize, from: &str, specifier: &str) -> String {
        let module = &self.index.modules[mi].name;
        let Some(script) = self.index.js_untranspiled(mi, from, specifier) else {
            return format!("no file of module {module} provides '{specifier}'");
        };
        // Transpiling a file that defines its own name exports nothing under the path, so only
        // that name works for it.
        let fix = match (script.defined, script.tag_fix) {
            (Some(name), _) => format!("use the name its odoo.define() registers, '{name}'"),
            (None, Some(TagFix::Annotate)) => "put @odoo-module in its first comment".to_owned(),
            (None, Some(TagFix::DropIgnore)) => "drop ignore from its @odoo-module tag".to_owned(),
            (None, None) => "register it with odoo.define() and use that name".to_owned(),
        };
        let why = if script.tag_fix.is_some() {
            "which this series does not load as an ES module"
        } else {
            "but this series has no ES modules"
        };
        format!("'{specifier}' names {module}/{}, {why}: {fix}", script.rel)
    }

    /// A dependency outside the index, such as an Enterprise one, may add the target, or a bundle
    /// that holds it, to the importer's page. Any of the `claims` on that page serves the import.
    fn js_page(&self, out: &mut Out<'m>, path: &'m Path, fi: usize, claims: &[JsTarget], specifier: &Spanned<String>) {
        if self.partial {
            return;
        }
        let importer: Vec<&str> = self.index.js_bundles(self.mi, fi).collect();
        let bundles = |t: &JsTarget| self.index.js_bundles(t.module, t.file).collect::<Vec<&str>>();
        let Some(first) = claims.first() else {
            return;
        };
        if claims.iter().any(|t| page_miss(&importer, &bundles(t)).is_none()) {
            return;
        }
        let bundles = bundles(first);
        let Some(page) = page_miss(&importer, &bundles) else {
            return;
        };
        let message = format!(
            "'{}' is in {}, not in {page}, which loads this file",
            specifier.value,
            bundle_list(&bundles)
        );
        out.push(path, "OD608", specifier.pos, message);
    }

    /// Whether OD601 reports the name as one its module does not export.
    fn js_name(&self, out: &mut Out<'m>, path: &'m Path, from: &str, name: &JsName) -> bool {
        let JsSpec::Found(target) = self.index.js_resolve(from, &name.specifier) else {
            return false;
        };
        if self.index.js_export(target, &name.name.value, 0) != Export::Missing {
            return false;
        }
        let message = match name.name.value.as_str() {
            "default" => format!("'{}' has no default export", name.specifier),
            n => format!("'{}' does not export '{n}'", name.specifier),
        };
        out.push(path, "OD601", name.name.pos, message);
        true
    }

    /// A patch of a class from a module outside the index, such as an Enterprise one, may add
    /// the member a `super` reads.
    fn js_patches(&self, out: &mut Out<'m>, mi: usize, fi: usize, file: &'m SourceFile<JsFacts>) {
        if self.partial {
            return;
        }
        let here = self.index.js_target(mi, fi);
        let patches = file.facts.patches.iter().enumerate();
        for (pi, patch) in patches.filter(|(_, p)| patch_form(self.series, p.named)) {
            let Some((t, class)) = self.index.js_class(here, &patch.target, 0) else {
                continue;
            };
            let Some(members) = self.index.js_members(t, class, (mi, fi, pi), self.series) else {
                continue;
            };
            for read in patch.supers.iter().filter(|s| !members.contains(s.value.as_str())) {
                let call = if patch.named {
                    "this._super()".to_owned()
                } else {
                    format!("super.{}()", read.value)
                };
                let message = format!(
                    "neither {} nor its parents have '{}', so {call} fails",
                    class.name, read.value
                );
                out.push(&file.path, "OD602", read.pos, message);
            }
        }
    }

    /// OD613 on `this.trigger()` in a component. A parent or a patch from a module outside the
    /// index, such as an Enterprise one, may add `trigger`, as `LegacyComponent` does in 16.0.
    fn owl_triggers(&self, out: &mut Out<'m>, fi: usize, file: &'m SourceFile<JsFacts>) {
        if self.partial {
            return;
        }
        let here = self.index.js_target(self.mi, fi);
        for class in file.facts.classes.iter().filter(|c| !c.triggers.is_empty()) {
            let Some(members) = self.index.component_members(here, class, self.series) else {
                continue;
            };
            if members.contains("trigger") {
                continue;
            }
            for &pos in &class.triggers {
                let message = format!(
                    "Owl 2's Component has no trigger(), so this.trigger() in {} throws; pass a callback in \
                     props, or use the env bus",
                    class.name
                );
                out.push(&file.path, "OD613", pos, message);
            }
        }
    }

    /// A module outside the index, such as an Enterprise one, may load the model or be the one that
    /// defines the method called.
    fn orm_call(&self, out: &mut Out<'m>, path: &'m Path, call: &OrmCall) {
        if self.partial {
            return;
        }
        let Some(model) = &call.model else {
            return;
        };
        let message = match self.index.model_status(&model.value, self.scope, None) {
            Status::Visible => return self.orm_method(out, path, call, &model.value),
            Status::Hidden(m) if !self.scope_built.fit(&model.value) => {
                format!("model '{}' comes from module {m}, which is not in depends", model.value)
            }
            Status::Missing if !self.may_build(&model.value, self.scope_built) => {
                self.undefined_model(&model.value, None)
            }
            _ => return,
        };
        out.push(path, "OD603", model.pos, message);
    }

    /// A refused method is OD607's, whether the model has it or not.
    fn orm_method(&self, out: &mut Out<'m>, path: &'m Path, call: &OrmCall, model: &str) {
        let refused =
            |name: &str| refusal(self.index, Some(model), name, self.scope, self.series, self.partial).is_some();
        let Some(method) = call
            .method
            .as_ref()
            .filter(|m| !refused(&m.value) && self.sees_methods(model))
        else {
            return;
        };
        let message = match self.index.rpc_method(model, &method.value, self.scope, self.series) {
            Status::Visible => return,
            Status::Hidden(m) => format!(
                "method '{}' of {model} comes from module {m}, which is not in depends",
                method.value
            ),
            Status::Missing => format!("model '{model}' has no method '{}'", method.value),
        };
        out.push(path, "OD604", method.pos, message);
    }

    /// Whether the template `name` names is registered in scope. A template of a module outside the
    /// index, such as an Enterprise one, may be the one named.
    fn template_ref(&self, out: &mut Out<'m>, path: &'m Path, name: &Spanned<String>) -> bool {
        if self.partial {
            return false;
        }
        let message = match self.index.template_status(&name.value, self.scope) {
            Status::Visible => return true,
            Status::Hidden(m) => format!(
                "template '{}' comes from module {m}, which is not in depends",
                name.value
            ),
            // A template file the scan cannot read may define any name.
            Status::Missing if self.index.lost_templates(self.scope) => return false,
            Status::Missing => format!("no indexed bundle defines template '{}'", name.value),
        };
        out.push(path, "OD605", name.pos, message);
        false
    }

    fn templates(&self, out: &mut Out<'m>, mi: usize) {
        let mut trees: FxHashMap<String, ViewTree<'m>> = FxHashMap::default();
        for (fi, file) in self.module.templates.iter().enumerate() {
            if !self.index.template_loaded(mi, fi) {
                continue;
            }
            for t in &file.facts.templates {
                for call in &t.arch.calls {
                    self.template_ref(out, &file.path, call);
                }
                if let Some(parent) = &t.inherit
                    && self.template_ref(out, &file.path, parent)
                {
                    self.template_locators(out, &file.path, &parent.value, &t.arch, &mut trees);
                }
                if !file.in_tests() {
                    self.component_tags(out, &file.path, t);
                }
            }
        }
    }

    /// OD614 and OD615 on the component tags of a template. Each tag is checked against the props
    /// of the class that the `static components` of every owning component maps it to, the owners
    /// of its parent for an extension, when they all map it to the same class. A class or a patch
    /// of a module outside the index, such as an Enterprise one, may render it or change them.
    fn component_tags(&self, out: &mut Out<'m>, path: &'m Path, t: &OwlTemplate) {
        if self.partial || t.components.is_empty() {
            return;
        }
        let Some(name) = t.name.as_ref().or(t.inherit.as_ref().map(|i| &i.value)) else {
            return;
        };
        let Some(owners) = self.index.template_owners(name, self.mi).filter(|o| !o.is_empty()) else {
            return;
        };
        let sets_attributes = self.index.template_sets_attributes(name);
        for tag in &t.components {
            let Some((class, schema)) = self.tag_props(owners, &tag.name.value) else {
                continue;
            };
            unknown_props(out, path, tag, &class.name, &schema);
            if !tag.spread && !sets_attributes {
                missing_props(out, path, tag, &class.name, &schema);
            }
        }
    }

    /// The class every owner names `tag`, and its props, when they all name the same one.
    fn tag_props(&self, owners: &[(JsTarget, &'m JsClass)], tag: &str) -> Option<(&'m JsClass, PropSchema<'m>)> {
        let mut children = owners.iter().map(|(t, c)| self.index.component_child(*t, c, tag));
        let (ct, class) = children.next()??;
        if !children.all(|c| c.is_some_and(|(_, other)| std::ptr::eq(other, class))) {
            return None;
        }
        Some((class, self.index.component_props(ct, class)?))
    }

    /// Specs of a template must each find their element in the tree of templates it extends.
    fn template_locators(
        &self,
        out: &mut Out<'m>,
        path: &'m Path,
        parent: &str,
        arch: &ViewFact,
        trees: &mut FxHashMap<String, ViewTree<'m>>,
    ) {
        let Some(root) = self.index.templates.root(parent.to_owned()) else {
            return;
        };
        let tree = trees.entry(root.clone()).or_insert_with(|| {
            let sees = |m| self.scope.sees(m);
            self.index.templates.tree(root, self.index.modules, sees)
        });
        // A template file the scan cannot read may extend any tree, its `t-inherit` unread too.
        let lost = self.index.lost_templates(self.scope);
        for locator in &arch.locators {
            let e = &locator.value;
            if tree.visible.contains(e) {
                continue;
            }
            let tag = match e.tag.as_str() {
                "*" => "an element".to_owned(),
                tag => format!("<{tag}>"),
            };
            let element = match e.attr.as_str() {
                "hasclass" => format!("{tag} with class '{}'", e.value),
                attr => format!("{tag} with {attr}=\"{}\"", e.value),
            };
            let message = match tree.hidden.get(e) {
                Some(m) => format!("{element} is added by module {m}, which is not in depends"),
                None if lost => continue,
                None => format!("no {element} in template {} or the templates that extend it", tree.root),
            };
            out.push(path, "OD606", locator.pos, message);
        }
    }

    fn class(&self, out: &mut Out<'m>, path: &'m Path, rel: &str, class: &'m ClassFact, edited: &Edited<'m>) {
        for parent in &class.inherit {
            self.model_ref(out, path, parent, Some(class));
        }
        for field in &class.fields {
            self.field(out, path, class, field, edited);
        }
        let paths = class
            .paths
            .iter()
            .chain(&class.order_fields)
            .chain(self.parent_fields(class, false))
            .chain(self.rec_names_search(class));
        for p in paths.filter(|_| class.kind != ModelKind::Abstract) {
            self.path(out, path, &class.model, p);
        }
        let setup_paths = class
            .depends
            .iter()
            .flat_map(|(_, paths)| paths)
            .chain(&class.setup_fields)
            .chain(self.parent_fields(class, true));
        for p in setup_paths.filter(|_| class.kind != ModelKind::Abstract) {
            self.setup_path(out, path, &class.model, p);
        }
        self.redefinition(out, path, class);
        self.super_calls(out, path, class);
        self.override_signatures(out, path, class);
        self.orphan_hooks(out, path, class);
        if self.lacks_access(rel, class) {
            out.push(path, "OD401", class.pos, no_access_message(&class.model, self.series));
        }
    }

    /// Whether `class` makes a model that needs an access row and has none. A data file the scan
    /// cannot read may hold that row, in the scope or in a module that depends on this one. A class
    /// of the top-level `tests/` or a root `tests.py` is imported only for a test run, after Odoo
    /// has built the module's models, so it never reaches the access check.
    fn lacks_access(&self, rel: &str, class: &ClassFact) -> bool {
        loading(rel) != Loading::Tests
            && class.new_model
            && class.kind != ModelKind::Abstract
            && class.registered()
            && !ignores_access(Some(class.kind), self.series)
            && !self.index.models_with_access.contains(class.model.as_str())
            && !self.index.lost_access(self.index.by_name[self.module.name.as_str()])
    }

    /// `_rec_names_search` is read from saas~15.3 on.
    fn rec_names_search<'c>(&self, class: &'c ClassFact) -> &'c [Spanned<String>] {
        if self.series.is_some_and(|s| s >= REC_NAMES_SEARCH) {
            &class.rec_names_search
        } else {
            &[]
        }
    }

    /// The `_parent_name` of `class` when `ahead` matches `fills_parent_path`: with `ahead` true when
    /// `_auto_init` reads it before the module's data files load, with `ahead` false otherwise.
    fn parent_fields<'c>(&self, class: &'c ClassFact, ahead: bool) -> &'c [Spanned<String>] {
        if !class.parent_fields.is_empty() && self.fills_parent_path(&class.model) == ahead {
            &class.parent_fields
        } else {
            &[]
        }
    }

    /// Whether the merged `_parent_store` of this module turns it on for a table that has no
    /// `parent_path` column yet. `_auto_init` then adds the column and fills it through
    /// `_parent_name` before the module's data files load (20.0 `odoo/orm/models.py:2561-2584`).
    /// From `TABLE_WITH_COLUMNS` a table the module creates takes `parent_path` from its stored
    /// fields instead.
    fn fills_parent_path(&self, model: &str) -> bool {
        let Some(series) = self.series else {
            return false;
        };
        let turned_on = |stores: Vec<&Spanned<OptionValue>>| {
            !stores.is_empty() && stores.iter().all(|a| a.value == OptionValue::Bool(true))
        };
        let created = series >= TABLE_WITH_COLUMNS && self.index.introduces_model(self.mi, model);
        series >= PARENT_PATH_FILLED
            && !created
            && turned_on(self.last_attrs(model, "_parent_store"))
            && self.has_table(model)
            && !self.had_parent_path(model)
    }

    /// Whether the table of `model` may have its `parent_path` column before this module: a class
    /// of another module in scope sets `_parent_store` or a `parent_path` field on the model, or on
    /// a model it mixes in, or a module outside the index or a file that does not parse may.
    fn had_parent_path(&self, model: &str) -> bool {
        let gives = |c: &ClassFact| sets_parent_store(c) || c.fields.iter().any(|f| f.name == "parent_path");
        let other = |&&(mi, _): &&(usize, &ClassFact)| mi != self.mi && self.scope.sees(mi);
        let mixes_in = |c: &ClassFact| {
            c.inherit.iter().filter(|p| p.value != model).any(|p| {
                let merged = self.index.merged_classes(&p.value, self.scope);
                merged.iter().filter(other).any(|(_, m)| gives(m))
            })
        };
        self.partial
            || self.index.unread_class(model, self.scope)
            || self
                .index
                .classes(model)
                .iter()
                .filter(other)
                .any(|(_, c)| gives(c) || mixes_in(c))
    }

    /// A new `_name` that a module in scope already defines builds a fresh model in its place.
    fn redefinition(&self, out: &mut Out<'m>, path: &'m Path, class: &ClassFact) {
        if !class.new_model {
            return;
        }
        let me = self.index.by_name[self.module.name.as_str()];
        let other = self.index.classes(&class.model).iter().find(|(mi, c)| {
            c.new_model
                && !std::ptr::eq(*c, class)
                && self.scope.sees(*mi)
                && (*mi != me || self.defined_before(c, class))
        });
        if let Some((mi, _)) = other {
            out.push(
                path,
                "OD209",
                class.pos,
                format!(
                    "module {} already defines model '{}', and this class replaces it; extend it with _inherit = '{}'",
                    self.index.modules[*mi].name, class.model, class.model
                ),
            );
        }
    }

    /// Whether a parent of `class` may be out of the index's sight: a plain Python base of this class,
    /// an `_inherit` element that is not a literal in any class of the model or of a model it
    /// inherits, a class in scope in a file that does not parse, a module that is not indexed, a
    /// model no class introduces, and for a mixin, every model that inherits it.
    fn hides_parents(&self, class: &ClassFact) -> bool {
        !class.plain_bases.is_empty()
            || self.partial
            || class.kind == ModelKind::Abstract
            || !self.index.has_introducer(&class.model)
            || self
                .index
                .chain_read_from(&class.model, self.scope)
                .iter()
                .any(|(_, c)| c.inherit_unknown)
    }

    /// A `super()` call that no parent class answers, where `hides_parents` leaves every parent seen.
    /// One from a class built on the type of the records may reach this class too.
    fn super_calls(&self, out: &mut Out<'m>, path: &'m Path, class: &ClassFact) {
        if (class.super_calls.is_empty() && class.model_super_calls.is_empty()) || self.hides_parents(class) {
            return;
        }
        let parent = |call: &&Spanned<String>| {
            self.index
                .has_parent_method(&class.model, &call.value, class, self.series)
        };
        let own = |call: &&Spanned<String>| class.methods.contains(&call.value);
        for call in class.model_super_calls.iter().filter(|c| !own(c) && !parent(c)) {
            let message = self.orphan_super_message(class, &call.value, true);
            out.push(path, "OD211", call.pos, message);
        }
        for call in class.super_calls.iter().filter(|c| !parent(c)) {
            let message = self.orphan_super_message(class, &call.value, false);
            out.push(path, "OD211", call.pos, message);
        }
    }

    /// Why a `super()` call from `class` to `name` finds no method, `whole` when any class of the model
    /// answers it. Only the value and the private name are worded apart: baselines key on the
    /// message v0.15.0 printed for every other call.
    fn orphan_super_message(&self, class: &ClassFact, name: &str, whole: bool) -> String {
        if base_model_value(name, self.series) {
            return format!(
                "'{name}' is a property or plain value of BaseModel, not a method, so this super() call raises TypeError"
            );
        }
        let parents = if whole { "class" } else { "parent class" };
        let model = &class.model;
        match self.index.private_owner(model, name, class) {
            Some(owner) => format!(
                "'{name}' is private to class {owner}: this super() call looks up '{}', which no {parents} of {model} defines, so it fails",
                private_name(name, &class.class_name)
            ),
            None => format!("no {parents} of {model} defines '{name}', so this super() call fails"),
        }
    }

    /// An override, in a class that extends its model in place, that refuses a call each definition it
    /// overrides takes. A new model's override may serve its own callers alone. A class that does
    /// not parse is read with an unknown `_inherit`, so `hides_parents` covers it.
    fn override_signatures(&self, out: &mut Out<'m>, path: &'m Path, class: &ClassFact) {
        if class.new_model
            || class.defs.is_empty()
            || self.hides_parents(class)
            || self.index.hidden_method_parents(&class.model, self.scope)
        {
            return;
        }
        let merged = self.index.merged_classes(&class.model, self.scope);
        for def in &class.defs {
            let name = def.name.value.as_str();
            if let Some((mi, parent, refusal)) = self.override_refusal(class, &merged, def) {
                let message = refusal_message(name, &self.index.modules[mi].name, parent, &refusal);
                out.push(path, "OD229", def.name.pos, message);
            }
        }
    }

    /// What `def` refuses of every definition it overrides, with the module and the signature of the
    /// one that loads first, ties kept in the chain order of `merged`. Only the last binding of a
    /// name in the class is the method, and only when every binding of it is a `def`.
    fn override_refusal<'c>(
        &self,
        class: &'c ClassFact,
        merged: &[(usize, &'m ClassFact)],
        def: &'c MethodDef,
    ) -> Option<(usize, &'m Signature, Refusal<'c>)>
    where
        'm: 'c,
    {
        let own = def.signature.as_ref()?;
        let signature = class.signature(&def.name.value).filter(|s| std::ptr::eq(*s, own))?;
        let parents = self.index.method_parents(self.mi, class, merged, &def.name.value)?;
        let refusals = parents
            .into_iter()
            .map(|(mi, parent)| Some((mi, (parent, signature.refuses(parent)?))))
            .collect::<Option<Vec<_>>>()?;
        let (mi, (parent, refusal)) = self.index.first_loaded(refusals)?;
        Some((mi, parent, refusal))
    }

    /// A hook method, in a class that extends its model in place, that Odoo never runs: the usual
    /// trace of a parent hook renamed upstream. A new model's hooks are its own to leave unused.
    fn orphan_hooks(&self, out: &mut Out<'m>, path: &'m Path, class: &ClassFact) {
        if class.new_model
            || class.defs.is_empty()
            || self.hides_parents(class)
            || self.index.hidden_method_parents(&class.model, self.scope)
            || self.unread_text
            || self.index.unread_beside(&class.model)
        {
            return;
        }
        for def in class.defs.iter().filter(|d| self.orphan_hook(class, d)) {
            let message = format!(
                "no parent class of {} defines '{}' and no file names it, so Odoo never runs it",
                class.model, def.name.value
            );
            out.push(path, "OD230", def.name.pos, message);
        }
    }

    /// Whether `def` is a hook method that only its name could run, bound by nothing else in the
    /// class, which no parent class defines, as a method or a value, and no file names, as far as
    /// the scan can read them.
    fn orphan_hook(&self, class: &ClassFact, def: &MethodDef) -> bool {
        let name = def.name.value.as_str();
        runs_as_hook(name, def.signature.as_ref())
            && def
                .decorators
                .iter()
                .all(|d| NAMED_HOOK_DECORATORS.contains(&d.as_str()))
            && class.methods.iter().filter(|m| *m == name).count() == 1
            && !self.index.has_parent_member(&class.model, name, class, self.series)
            && !self.index.names_hook(name)
    }

    /// Whether `first` comes before `then` in the same file of this module. The order of the files
    /// is that of the imports, which is not indexed.
    fn defined_before(&self, first: &ClassFact, then: &ClassFact) -> bool {
        let me = self.index.by_name[self.module.name.as_str()];
        self.index.in_one_file(me, first, then) && first.pos < then.pos
    }

    fn field(&self, out: &mut Out<'m>, path: &'m Path, class: &'m ClassFact, field: &FieldFact, edited: &Edited<'m>) {
        let index = self.index;
        if let Some(comodel) = &field.comodel {
            self.model_ref(out, path, comodel, None);
        }
        // A mixin's paths name fields of the models that inherit it.
        let mixin = class.kind == ModelKind::Abstract;
        if let Some(related) = field.related.as_ref().filter(|_| !mixin) {
            self.setup_path(out, path, &class.model, related);
            self.related_type(out, path, class, field, related);
        }
        self.model_field(out, path, class, field);
        if let (Some(comodel), Some(inverse)) = (&field.comodel, &field.inverse_name)
            && index.has_introducer(&comodel.value)
        {
            self.setup_path(out, path, &comodel.value, inverse);
            self.inverse(out, path, comodel, inverse);
        }
        if let Some(comodel) = &field.comodel {
            // A view validates a string where it lets a user edit the field, and leaves a list to
            // the client.
            let reach = if field.domain_string && self.edited_here(class, field, edited) {
                self.checked_reach(VIEW_DOMAIN_VALIDATED)
            } else {
                self.installed()
            };
            for f in &field.domain {
                self.domain_path(out, path, &comodel.value, f, reach);
            }
        }
        self.missing_methods(out, path, class, field);
        if let Some(t) = self.other_type(class, field) {
            out.push(
                path,
                "OD205",
                field.pos,
                format!(
                    "'{}' is a {t} field elsewhere and is redefined here as {}",
                    field.name, field.ftype
                ),
            );
        }
    }

    /// Whether a view of the module lets a user edit `field`, so that Odoo checks its string domain
    /// as the view loads, on what has loaded by then. Before `VIEW_DOMAIN_VALIDATED` no view checks
    /// it, so the views stay unread.
    fn edited_here(&self, class: &'m ClassFact, field: &FieldFact, edited: &Edited<'m>) -> bool {
        if field.domain.is_empty() || self.series.is_some_and(|s| s < VIEW_DOMAIN_VALIDATED) {
            return false;
        }
        let edited = edited.get_or_init(|| self.edited_fields());
        edited.contains(&(class.model.as_str(), field.name.clone()))
            && self.merged(&class.model, &field.name).is_some_and(|f| may_edit(&f))
    }

    /// The fields, by model, that a view of the module's data lets a user edit outside a subview,
    /// where Odoo checks their string domain as the module loads (18.0
    /// `odoo/addons/base/models/ir_ui_view.py:1586-1600`, 20.0 `:1979-1987`). A field a spec
    /// places counts in a form only, as a list may not be editable. A subview counts as unchecked,
    /// as does a demo file, which a database without demo data never loads.
    fn edited_fields(&self) -> FxHashSet<(&'m str, String)> {
        let mut edited = FxHashSet::default();
        let files = self.module.data.iter().filter(|f| f.rank.is_some() && !f.demo);
        for view in files.flat_map(|f| &f.facts.views) {
            let Some(kind) = validated_kind(self.index, self.mi, self.module, view) else {
                continue;
            };
            let Some(model) = self.arch_view_model(view, |m| self.data_gap(&m.value)) else {
                continue;
            };
            // A step past the field's own name opens a subview, unknown steps included: unchecked.
            let shown =
                |f: &&crate::facts::ArchField| subview_steps(&f.path).count() == 1 && f.edits.unwrap_or(kind == "form");
            for field in view.fields.iter().filter(shown) {
                let joined = self.arch_path(model, &field.path, view.inherit.is_some());
                edited.extend(joined.map(|j| (model, j)));
            }
        }
        edited
    }

    /// Odoo replaces the compute and inverse of a related field with its own, and a dependency
    /// outside the index, a parent the scan cannot see or a parent the module's own classes list
    /// that no indexed class introduces may hold methods only Python knows.
    fn missing_methods(&self, out: &mut Out<'m>, path: &'m Path, class: &ClassFact, field: &FieldFact) {
        if field.methods.is_empty()
            || field.related.is_some()
            || self.index.merged_hidden_parents(&class.model, self.scope)
            || self.may_gain(&class.model)
            || self.index.lists_unindexed_parent(self.mi, &class.model, self.scope)
        {
            return;
        }
        for method in &field.methods {
            if !self.index.has_method(&class.model, &method.value, self.scope) {
                let message = format!("{} has no method '{}'", class.model, method.value);
                out.push(path, "OD204", method.pos, message);
            }
        }
    }

    /// A Many2oneReference reads its record's model from the Char field `model_field` names, which
    /// in a mixin is a field of the models that inherit it. A related one keeps the `model_field`
    /// it sets; one it inherits from its target is not checked.
    fn model_field(&self, out: &mut Out<'m>, path: &'m Path, class: &ClassFact, field: &FieldFact) {
        if field.ftype != "Many2oneReference" || class.kind == ModelKind::Abstract {
            return;
        }
        if let Some(Spanned {
            value: OptionValue::Str(name),
            pos,
        }) = field.option("model_field")
        {
            let name = Spanned {
                value: name.clone(),
                pos: *pos,
            };
            if self.series.is_some_and(|s| s >= MODEL_FIELD_ASSERTED) {
                self.setup_path(out, path, &class.model, &name);
            } else {
                self.path(out, path, &class.model, &name);
            }
        }
    }

    /// Odoo refuses to load a related field whose type is not its target's.
    fn related_type(
        &self,
        out: &mut Out<'m>,
        path: &'m Path,
        class: &ClassFact,
        field: &FieldFact,
        related: &Spanned<String>,
    ) {
        let Some(targets) = self.index.path_target(&class.model, &related.value, self.setup) else {
            return;
        };
        if targets.iter().all(|t| types_differ(&t.ftype, &field.ftype)) {
            out.push(
                path,
                "OD207",
                related.pos,
                format!(
                    "'{}' is a {} field related to '{}', which is a {} field",
                    field.name, field.ftype, related.value, targets[0].ftype
                ),
            );
        }
    }

    /// A One2many lists the comodel records whose inverse field points back at this record.
    fn inverse(&self, out: &mut Out<'m>, path: &'m Path, comodel: &Spanned<String>, inverse: &Spanned<String>) {
        let defs: Vec<&FieldFact> = self
            .index
            .field_defs(&comodel.value, &inverse.value, Some(self.scope))
            .into_iter()
            .map(|(_, _, f)| f)
            .collect();
        if let Some(first) = defs.first()
            && defs.iter().all(|f| !INVERSE_TYPES.contains(&f.ftype.as_str()))
        {
            let message = format!(
                "inverse '{}' on {} is a {} field, not a Many2one",
                inverse.value, comodel.value, first.ftype
            );
            out.push(path, "OD208", inverse.pos, message);
        }
    }

    /// A type another class of the same model in scope gives the field, when it differs from this
    /// one's as Odoo names types. A new model, or one delegating through `_inherits`, may give a
    /// parent's field any type.
    fn other_type(&self, class: &ClassFact, field: &FieldFact) -> Option<&'m str> {
        self.index
            .field_defs(&class.model, &field.name, Some(self.scope))
            .into_iter()
            .filter(|(_, c, _)| !std::ptr::eq(*c, class) && c.model == class.model)
            .map(|(_, _, f)| f.ftype.as_str())
            .find(|t| types_differ(t, &field.ftype))
    }

    fn data(&self, out: &mut Out<'m>) {
        let mut trees: FxHashMap<String, ViewTree<'m>> = FxHashMap::default();
        let loaded = Loaded::of(self.module);
        let mut required = FxHashMap::default();
        let demo_scope = self.scope.in_demo();
        let demo_installs = self.installs.in_demo();
        let demo_loaded = self.loaded.in_demo();
        let demo = Ctx {
            scope: &demo_scope,
            installs: &demo_installs,
            loaded: &demo_loaded,
            ..*self
        };
        // Files the manifest does not load, such as chart template CSVs read by Python code, are skipped.
        for file in self.module.data.iter().filter(|f| f.rank.is_some()) {
            let (ctx, demo) = if file.demo { (&demo, None) } else { (self, Some(&demo)) };
            ctx.data_file(out, file, demo, &mut trees, &loaded, &mut required);
        }
    }

    /// `demo` reads what a database with demo data holds, for a file that also loads without it.
    fn data_file(
        &self,
        out: &mut Out<'m>,
        file: &'m SourceFile<DataFacts>,
        demo: Option<&Self>,
        trees: &mut FxHashMap<String, ViewTree<'m>>,
        loaded: &Loaded,
        required: &mut RequiredFields<'m>,
    ) {
        let path = file.path.as_path();
        for r in &file.facts.refs {
            self.xml_ref(out, path, r);
        }
        for view in &file.facts.views {
            self.view(out, path, view, trees);
            self.locators(out, path, view, trees);
            self.qweb_calls(out, path, view);
            self.widgets(out, path, view);
        }
        for record in &file.facts.records {
            self.record(out, path, record);
        }
        for write in &file.facts.writes {
            self.record_write(out, path, write);
            self.client_action(out, path, write);
        }
        self.created_records(out, file, loaded, required);
        for call in &file.facts.functions {
            self.function_call(out, path, call);
        }
        for rule in &file.facts.rules {
            self.rule_domain(out, path, rule, demo);
            self.public_rule(out, path, rule);
            self.rule_without_permission(out, path, rule);
            self.rule_index(out, path, rule);
        }
        for server in &file.facts.servers {
            self.server_code(out, path, server, demo);
        }
        for report in &file.facts.reports {
            self.report_template(out, path, report, demo);
        }
        self.domains(out, path, &file.facts.action_domains);
        self.actions(out, path, &file.facts.actions, demo);
        self.exposing_rows(out, file);
    }

    /// OD329 and OD330 on the widgets of a view whose type reads them. A module outside the index,
    /// such as an Enterprise one, may register any key.
    fn widgets(&self, out: &mut Out<'m>, path: &'m Path, view: &ViewFact) {
        if view.widgets.is_empty() || self.partial {
            return;
        }
        let Some(kind) = root_kind(self.index, self.module, view) else {
            return;
        };
        let chatter_read = kind != "form" || self.series.is_some_and(|s| s >= CHATTER_WIDGETS_READ);
        for widget in view.widgets.iter().filter(|w| chatter_read || !w.in_chatter) {
            self.widget(out, path, kind, widget);
        }
    }

    fn widget(&self, out: &mut Out<'m>, path: &'m Path, kind: &str, widget: &ArchWidget) {
        if !widget.view && FIELD_WIDGET_KINDS.contains(&kind) {
            self.field_widget(out, path, &widget.name);
        } else if widget.view && VIEW_WIDGET_KINDS.contains(&kind) {
            self.registry_key(out, path, ("OD330", VIEW_WIDGET_REGISTRY, "view widget"), &widget.name);
        }
    }

    /// OD329 on a field widget that no script of the scope registers. Odoo then draws the field
    /// with the widget of its type (18.0 `addons/web/static/src/views/fields/field.js:89-106`), so
    /// one that only a module outside `depends` adds is missing wherever nothing installed that
    /// module.
    fn field_widget(&self, out: &mut Out<'m>, path: &'m Path, name: &Spanned<String>) {
        if self.index.registry_open(FIELD_REGISTRY, self.installs) {
            return;
        }
        let status = self.index.field_widget_status(&name.value, self.installs);
        if let Some(message) = registry_message("field widget", &name.value, status) {
            out.push(path, "OD329", name.pos, message);
        }
    }

    /// OD331 on the `tag` of an `ir.actions.client` record, which Odoo stores as written.
    fn client_action(&self, out: &mut Out<'m>, path: &'m Path, write: &RecordWrite) {
        if write.model != "ir.actions.client" || self.partial {
            return;
        }
        if let Some(tag) = field_text(write, "tag")
            && !tag.value.is_empty()
        {
            self.registry_key(out, path, ("OD331", ACTION_REGISTRY, "client action"), tag);
        }
    }

    /// `code` on `name` unless a script of the scope adds it to `category`, where the web client
    /// looks it up and throws without it. `what` names the key in the message.
    fn registry_key(
        &self,
        out: &mut Out<'m>,
        path: &'m Path,
        rule: (&'static str, &str, &str),
        name: &Spanned<String>,
    ) {
        let (code, category, what) = rule;
        if self.index.registry_open(category, self.installs) {
            return;
        }
        let status = self.index.registry_status(category, &name.value, self.installs);
        if let Some(message) = registry_message(what, &name.value, status) {
            out.push(path, code, name.pos, message);
        }
    }

    /// OD324 on the records of a loaded `file` that Odoo creates.
    fn created_records(
        &self,
        out: &mut Out<'m>,
        file: &'m SourceFile<DataFacts>,
        loaded: &Loaded,
        memo: &mut RequiredFields<'m>,
    ) {
        for write in file.facts.writes.iter().filter(|w| self.creates(w, file, loaded)) {
            self.missing_required(out, file, write, memo);
        }
    }

    /// Whether `write` of a loaded `file` reaches `create`: it has no id, or Odoo finds no record under
    /// its id. Anything before it may have made that record: a definition, a write the scope reads,
    /// the registry, a parent record, `base_data.sql` or a `<function>` of the module. An id of
    /// another module is none of `first_defs`.
    fn creates(&self, write: &RecordWrite, file: &SourceFile<DataFacts>, loaded: &Loaded) -> bool {
        if write.no_create || write.fields.iter().any(database_id) {
            return false;
        }
        let Some(id) = &write.id else { return true };
        let full = full_id(&self.module.name, id);
        let at = file.rank.map(|rank| (rank, write.pos.line));
        let writes = self.index.value_writes.get(&full).map_or(&[][..], Vec::as_slice);
        let first = writes.iter().find(|w| self.scope.reads(w));
        self.module.name != "base"
            && at.is_some_and(|at| loaded.ids.get(&full) == Some(&at) && loaded.first_call.is_none_or(|c| at < c))
            && first.is_some_and(|w| std::ptr::eq(w.fact, write))
            // On a partial scope `read_required` returns nothing, through `sees_classes`, so the
            // registry needs no guard against ids spelled from a table outside the index.
            && !registry_id(self.index, self.module, self.series, None, &full)
            && !self.index.derived.contains(&full)
    }

    /// OD324 on each required field a create of `write.model` leaves without a value.
    fn missing_required(
        &self,
        out: &mut Out<'m>,
        file: &'m SourceFile<DataFacts>,
        write: &'m RecordWrite,
        memo: &mut RequiredFields<'m>,
    ) {
        let given = Given {
            write,
            at: file.rank.map(|rank| (rank, write.pos.line)),
            models: vec![],
        };
        let mut seen = FxHashSet::default();
        let mut gaps = vec![];
        self.required_gaps(&write.model, given, memo, &mut seen, &mut gaps);
        for (model, field) in gaps {
            let message = format!(
                "{model}.{field} is required and has no default, so creating this record fails if the column is NOT NULL; give the field a value"
            );
            out.push(&file.path, "OD324", write.pos, message);
        }
    }

    /// The required fields a create of `model` leaves empty, and those of each parent it creates. A
    /// parent takes what the child's values and defaults give the field; a delegate field that gets
    /// a value leaves that parent alone. `_inherits` cycles end at the seen model.
    fn required_gaps(
        &self,
        model: &'m str,
        mut given: Given<'m>,
        memo: &mut RequiredFields<'m>,
        seen: &mut FxHashSet<&'m str>,
        gaps: &mut Vec<(&'m str, &'m str)>,
    ) {
        if !seen.insert(model) {
            return;
        }
        given.models.push(model);
        let required = self.required_of(model, memo);
        let left = required.fields.iter().filter(|f| !self.gives(&given, f));
        gaps.extend(left.map(|f| (model, *f)));
        for (parent, via) in &required.delegates {
            if !self.gives(&given, via) {
                self.required_gaps(parent, given.clone(), memo, seen, gaps);
            }
        }
    }

    /// Whether the record has a value for `name` without a default of the field: it writes it, its
    /// context, an `ir.default` of the model or a child, or a default of a child gives it, or the
    /// record it sits in does.
    fn gives(&self, given: &Given<'m>, name: &str) -> bool {
        let write = given.write;
        let children = given.models.split_last().map_or(&[][..], |(_, c)| c);
        write.fields.iter().any(|f| f.name == name)
            || write.context_defaults.iter().any(|d| d == name)
            || given.models.iter().any(|m| {
                let zero = || self.zero_fills(m, name);
                let reader = (self.mi, given.at);
                self.index
                    .ir_default((m, name), self.scope, reader, self.series, write.other_env, zero)
            })
            || self.parent_decides(write, name)
            || children.iter().any(|m| self.hands_down_default(m, name))
    }

    /// Whether a default of `null` or `false` fills `name` of `model`, as the types Odoo stores as
    /// 0 or False do (18.0 `odoo/fields.py:1512`, `:1541`, `:1671`).
    fn zero_fills(&self, model: &'m str, name: &str) -> bool {
        let zero = |t: &str| ["Boolean", "Integer", "Many2oneReference", "Float", "Monetary"].contains(&t);
        self.written_field(model, name).is_none_or(|f| zero(f.ftype()))
    }

    /// Whether `child` redeclares the delegated field `name` with a default: `default_get` reads it
    /// and `create` passes it to the parent. Without `inherited` the field only shadows the parent's,
    /// so its value never reaches the parent (`odoo/models.py:5021` on 18.0).
    fn hands_down_default(&self, child: &'m str, name: &str) -> bool {
        self.merged(child, name).is_some_and(|f| {
            f.get("default") != Merged::Unset
                && f.get("inherited") != Merged::Unset
                && !f.is("inherited", &OptionValue::Bool(false))
        })
    }

    /// `read_required`, once per model.
    fn required_of(&self, model: &'m str, memo: &mut RequiredFields<'m>) -> Rc<Required<'m>> {
        let known = memo.get(model).cloned();
        known.unwrap_or_else(|| {
            let required = Rc::new(self.read_required(model));
            memo.insert(model, required.clone());
            required
        })
    }

    /// What nothing fills on a create of `model`. Empty when only a run tells: a class hides from the
    /// scan, the table has no constraints of Odoo's, or the model itself has a hook, which may fill
    /// any field, its parents' included.
    fn read_required(&self, model: &'m str) -> Required<'m> {
        let classes = self.index.merged_classes(model, self.scope);
        let no_table = |c: &ClassFact| c.attr("_auto").is_some_and(|a| a.value != OptionValue::Bool(true));
        let unread = |c: &ClassFact| c.inherits_unknown || no_table(c) || (c.model == model && fills_on_create(c));
        if !self.sees_creates(model) || classes.iter().any(|(_, c)| unread(c)) {
            return Required::default();
        }
        let delegates: Vec<(&'m str, &'m str)> = classes
            .iter()
            .flat_map(|(_, c)| &c.inherits)
            .map(|(parent, via)| (parent.as_str(), via.as_str()))
            .collect();
        let creates_parent = |via: &str| {
            self.merged(model, via)
                .is_none_or(|f| f.get("default") == Merged::Unset)
        };
        Required {
            fields: self.fields_without_default(model, &classes, &delegates),
            delegates: delegates
                .iter()
                .copied()
                .filter(|(_, via)| creates_parent(via))
                .collect(),
        }
    }

    /// The required fields of `model` that no default fills, sorted, but those Odoo fills itself:
    /// the delegating ones, with the parent it creates, and the log-access ones.
    fn fields_without_default(
        &self,
        model: &'m str,
        classes: &[(usize, &'m ClassFact)],
        delegates: &[(&'m str, &'m str)],
    ) -> Vec<&'m str> {
        let mut by_name: FxHashMap<&'m str, Vec<FieldDef<'m>>> = FxHashMap::default();
        for def in self.index.merged_fields(model, self.scope) {
            by_name.entry(def.2.name.as_str()).or_default().push(def);
        }
        by_name.retain(|name, _| !LOADER_FILLS.contains(name) && !delegates.iter().any(|(_, via)| via == name));
        by_name.retain(|_, defs| defs.iter().any(|d| d.2.splat || d.2.option("required").is_some()));
        let mut fields: Vec<&'m str> = by_name
            .into_iter()
            .filter_map(|(name, defs)| Some((name, self.merge(model, defs)?)))
            .filter(|(name, field)| takes_no_default(field) && !self.filled_by_log_access(field, name))
            .filter(|(name, _)| !self.parent_fills(classes, name))
            .map(|(name, _)| name)
            .collect();
        fields.sort_unstable();
        fields
    }

    /// Whether Odoo fills `name` itself on a create, with the user or the time (18.0
    /// `odoo/models.py:5148-5152`, 20.0 `odoo/orm/models.py:4290-4294`), or only a run tells. Not
    /// in a `field` of a type left out here, which may refuse that value, nor on an abstract model,
    /// where `_log_access` starts false, as `_auto` is (18.0 `odoo/models.py:821`).
    fn filled_by_log_access(&self, field: &Field<'m>, name: &str) -> bool {
        let holds = match name {
            "create_date" | "write_date" => ["Datetime", "Date", "Char", "Text"].contains(&field.ftype()),
            "create_uid" | "write_uid" => ["Many2one", "Integer", "Float", "Char", "Text"].contains(&field.ftype()),
            _ => false,
        };
        holds
            && self.index.kind(field.model, self.scope) != Some(ModelKind::Abstract)
            && !self.drops_log_access(field.model)
    }

    /// Whether `model` certainly ends with a false `_log_access`. From 10.0 Odoo reads it from the
    /// model's own classes, never from a mixin (18.0 `odoo/models.py:826-833`, 20.0
    /// `odoo/orm/model_classes.py:291-298`).
    fn drops_log_access(&self, model: &str) -> bool {
        let mut own = self.index.merged_classes(model, self.scope);
        own.retain(|(_, c)| c.model == model);
        let last = self.last_attrs_of(model, "_log_access", &own);
        !last.is_empty() && last.iter().all(|a| a.value.truth() == Some(false))
    }

    /// Whether a class has a default for `name` that no `Field` tells: a hook of a parent class whose
    /// model has the field, or the `_defaults` of a series that reads them.
    fn parent_fills(&self, classes: &[(usize, &'m ClassFact)], name: &str) -> bool {
        let hooked = |c: &ClassFact| fills_on_create(c) && self.index.defines_field(&c.model, name, self.scope, true);
        let legacy = self.series.is_none_or(|s| s < DEFAULTS_GONE);
        classes
            .iter()
            .any(|(_, c)| hooked(c) || (legacy && legacy_default(c, name)))
    }

    /// OD321 and OD322 on what `write` gives the fields the record still holds once its scope loaded.
    fn record_write(&self, out: &mut Out<'m>, path: &'m Path, write: &'m RecordWrite) {
        // A dependency's unread file loads first and adds no Selection value, as a Python field wins
        // over a manual one. The module's own file may replace what this write gives.
        if self.module.lost_data() || !self.sees_field_defs(&write.model) {
            return;
        }
        for field in &write.fields {
            let known = !matches!(field.value, WrittenValue::Opaque | WrittenValue::Model(_));
            if !known || !self.holds(write, &field.name) || self.parent_decides(write, &field.name) {
                continue;
            }
            let Some(target) = self.written_field(&write.model, &field.name) else {
                continue;
            };
            match &field.value {
                WrittenValue::Ids(ids) => self.written_ids(out, path, write, field.name.as_str(), &target, ids),
                WrittenValue::Text(text) => self.written_text(out, path, write, field.name.as_str(), &target, text),
                WrittenValue::Model(_) | WrittenValue::Opaque => {}
            }
        }
    }

    /// Whether `write` makes the last write of `name` its scope reads: what a module depending on this
    /// one replaces later does not mend a database without that module, nor a demo write one without
    /// demo data.
    fn holds(&self, write: &'m RecordWrite, name: &str) -> bool {
        let id = write.id.as_ref().map(|id| full_id(&self.module.name, id));
        let Some(writes) = id.and_then(|id| self.index.value_writes.get(&id)) else {
            return true;
        };
        let writes_it = |w: &RecordWrite| w.fields.iter().any(|f| f.name == name);
        let last = writes.iter().rev().find(|w| self.scope.reads(w) && writes_it(w.fact));
        last.is_none_or(|w| std::ptr::eq(w.fact, write))
    }

    /// Whether the record enclosing `write` overrides or drops `name`. Odoo gives a record nested in
    /// a one2many its inverse field whatever it says, and creates none nested in any other field.
    fn parent_decides(&self, write: &'m RecordWrite, name: &str) -> bool {
        let Some(Enclosing { model, field, .. }) = &write.nested_in else {
            return false;
        };
        let enclosing = self.written_field(model, field);
        let Some(enclosing) = enclosing.filter(|f| f.ftype() == "One2many") else {
            return true;
        };
        !matches!(enclosing.get("inverse_name"), Merged::Known(OptionValue::Str(i)) if i != name)
    }

    /// The field `name` of `model` as a record writes it: its own, or that of the model it delegates
    /// to, which an own field of that name shadows. `_inherits` cycles end at the seen model.
    fn written_field(&self, model: &'m str, name: &str) -> Option<Field<'m>> {
        let mut seen = FxHashSet::default();
        let mut model = model;
        while seen.insert(model) {
            let mut defs = self.index.merged_fields(model, self.scope);
            defs.retain(|d| d.2.name == name);
            if !defs.is_empty() {
                return self.merge(model, defs);
            }
            model = self.delegated_field(model, name)?.0;
        }
        None
    }

    /// OD321 on each id of `ids` none of whose records fits the comodel of `field`.
    fn written_ids(
        &self,
        out: &mut Out<'m>,
        path: &'m Path,
        write: &RecordWrite,
        name: &str,
        field: &Field<'m>,
        ids: &[Spanned<String>],
    ) {
        if !RELATIONAL_TYPES.contains(&field.ftype()) || field.stored() != Some(true) {
            return;
        }
        let Merged::Known(OptionValue::Str(comodel)) = field.get("comodel_name") else {
            return;
        };
        if !self.sees_classes(comodel) {
            return;
        }
        let fits = |m: &&str| self.index.stands_for(m, comodel, self.scope) != Some(false);
        for id in ids {
            let full = full_id(&self.module.name, &id.value);
            let models = self.index.record_models(&full, self.series).unwrap_or_default();
            if let Some(other) = models.first().filter(|_| !models.iter().any(&fits)) {
                let message = format!(
                    "'{full}' is a record of {other}, but {}.{name} takes {comodel}",
                    write.model
                );
                out.push(path, "OD321", id.pos, message);
            }
        }
    }

    /// OD322 on a value no indexed definition of the field lists: one only a module outside the
    /// scope adds may still load first, as an auto-installed bridge does.
    fn written_text(
        &self,
        out: &mut Out<'m>,
        path: &'m Path,
        write: &RecordWrite,
        name: &str,
        field: &Field<'m>,
        text: &Spanned<String>,
    ) {
        let validated = matches!(
            field.get("validate"),
            Merged::Unset | Merged::Known(OptionValue::Bool(true))
        );
        if field.ftype() != "Selection" || !validated {
            return;
        }
        if field.get("related") != Merged::Unset || field.stored() != Some(true) {
            return;
        }
        let defs = self.index.field_defs(&write.model, name, None);
        if refuses_choice(self.series, &defs, &text.value, write.csv) {
            let message = format!("{}.{name} has no value '{}'", write.model, text.value.escape_debug());
            out.push(path, "OD322", text.pos, message);
        }
    }

    /// Checks the domain `rule` writes, if the record still holds it when Odoo reads it, on the
    /// data alone and then with the demo data. `domain_gap` weighs an unindexed dependency through
    /// `may_hide`, as it does for the other domains.
    fn rule_domain(&self, out: &mut Out<'m>, path: &'m Path, rule: &'m RuleFact, demo: Option<&Self>) {
        if rule.fields.is_empty() {
            return;
        }
        let model = self.held_model(&self.rule_state(rule), rule);
        let demo = demo.and_then(|d| Some((d, d.demo_model(rule)?)));
        for field in &rule.fields {
            let gap = model.and_then(|m| self.rule_gap(m, field));
            let demo_gap = || {
                let (d, m) = demo.filter(|(_, m)| self.breaks_before_demo(m, field))?;
                d.rule_gap(m, field).map(with_demo)
            };
            if let Some(message) = gap.or_else(demo_gap) {
                out.push(path, "OD210", field.pos, message);
            }
        }
    }

    /// Why Odoo refuses `field` in the domain of a rule on `model`.
    fn rule_gap(&self, model: &str, field: &Spanned<String>) -> Option<String> {
        self.domain_gap(model, field, self.checked_reach(RULE_DOMAIN_VALIDATED))
    }

    /// Whether `field` may fail on `model` as Odoo reads the domain of a data file, for this data
    /// scope. From 15.0 that comes ahead of the module's own demo data, so a relation which only a
    /// demo record rewrites breaks nothing there. The index does not tell whose demo rewrites it.
    fn breaks_before_demo(&self, model: &str, field: &Spanned<String>) -> bool {
        !self.validates_rules() || self.index.resolve_path(model, &field.value, self.scope).is_err()
    }

    /// Whether Odoo checks the domain of a rule at each write, as an unknown series may.
    fn validates_rules(&self) -> bool {
        self.series.is_none_or(|s| s >= RULE_DOMAIN_VALIDATED)
    }

    /// The model `writes` leave an active rule on, if it still holds the domain `rule` gives.
    fn held_model(&self, writes: &[Placed<&'m RuleFact>], rule: &RuleFact) -> Option<&'m str> {
        let holder = writes.iter().rev().find(|w| w.fact.domain.is_given())?;
        let active = writes.iter().rev().find_map(|w| w.fact.active);
        let model = self.rule_model(writes)?;
        let live = std::ptr::eq(holder.fact, rule) && active != Some(false);
        (live && self.indexes_classes(model)).then_some(model)
    }

    /// `held_model` for the `rule` of a data file in a database with demo data, read on this demo
    /// scope. What the demo data of a module outside it does is not this module's to report. Nor is
    /// a model such a module gives: it may add there the fields the domain names.
    fn demo_model(&self, rule: &'m RuleFact) -> Option<&'m str> {
        let mut writes = self.rule_state(rule);
        writes.retain(|w| !w.demo || self.scope.sees(w.module));
        let judged = self.scope.sees(model_write(&writes)?.module) && self.rule_loads(rule, &writes);
        judged.then(|| self.held_model(&writes, rule)).flatten()
    }

    /// Whether a database with demo data holds the rule `writes` leave: `reads_rules` holds, the
    /// write that creates it gives the required `model_id`, and Odoo refuses no write. A demo write
    /// it refuses drops the demo data of that module.
    fn rule_loads(&self, rule: &'m RuleFact, writes: &[Placed<&'m RuleFact>]) -> bool {
        let created = creator_write(self.index, self.scope, writes, |r| r.id.as_ref());
        self.reads_rules(rule)
            && created.is_none_or(|w| w.fact.model.is_given())
            && !(1..=writes.len()).any(|n| self.without_permission(&writes[..n]) || self.refuses_demo(&writes[..n]))
    }

    /// Whether `writes` leave an `ir.rule` with every `perm_*` false, which its CHECK refuses.
    fn without_permission(&self, writes: &[Placed<&'m RuleFact>]) -> bool {
        let checked = writes.last().is_some_and(|w| !w.fact.access);
        checked && RuleState::of(self.index, writes).perms == [Flag::Set(false); 4]
    }

    /// Whether the last of `writes` is a demo one that Odoo may refuse for the domain the rule then
    /// holds, judged on what the module that makes it sees. A domain the scan cannot read in full
    /// may fail too. A data write Odoo refuses has its own finding.
    fn refuses_demo(&self, writes: &[Placed<&'m RuleFact>]) -> bool {
        let Some(last) = writes.last().filter(|w| w.demo && self.validates_rules()) else {
            return false;
        };
        let Some(holder) = writes.iter().rev().find(|w| w.fact.domain.is_given()) else {
            return false;
        };
        let scope = self.index.scope(last.module).in_demo();
        let fails = |m: &str, f: &Spanned<String>| self.index.resolve_path(m, &f.value, &scope).is_err();
        self.held_model(writes, holder.fact).is_some_and(|m| {
            !domain::read_in_full(&holder.fact.domain) || holder.fact.fields.iter().any(|f| fails(m, f))
        })
    }

    /// Whether the series has the model `rule` is a record of, `ir.rule` or `ir.access`.
    fn reads_rules(&self, rule: &RuleFact) -> bool {
        if rule.access {
            self.series.is_none_or(|s| s >= IR_ACCESS)
        } else {
            reads_model_access(self.series)
        }
    }

    /// `fact` as the only write of its record, in a file of this module. The reader is the file that
    /// holds it, so `demo` false loads it in either scope.
    fn own<F>(&self, fact: F) -> Placed<F> {
        Placed {
            module: self.index.by_name[self.module.name.as_str()],
            demo: false,
            fact,
        }
    }

    /// The writes that decide what Odoo checks. From 15.0, and in an unknown series, it validates each
    /// write as it loads, on what the modules in scope gave so far that the reader's file is sure of,
    /// so no demo write for a data file. Before, the query reads what the whole load left, without
    /// the demo writes a data file cannot count on.
    fn rule_state(&self, rule: &'m RuleFact) -> Vec<Placed<&'m RuleFact>> {
        match self.record_rule_writes(rule) {
            Some(writes) if !self.validates_rules() => writes.iter().filter(|w| self.scope.loads(w)).copied().collect(),
            _ => self.rule_upto(rule),
        }
    }

    /// The writes of the record of `rule` that the scope reads, up to `rule`: what the record holds
    /// once `rule` loads.
    fn rule_upto(&self, rule: &'m RuleFact) -> Vec<Placed<&'m RuleFact>> {
        let Some(writes) = self.record_rule_writes(rule) else {
            return vec![self.own(rule)];
        };
        let upto = writes.iter().position(|w| std::ptr::eq(w.fact, rule));
        let upto = upto.map_or(writes.len(), |at| at + 1);
        writes[..upto].iter().filter(|w| self.scope.reads(w)).copied().collect()
    }

    /// Every write to the record of `rule`, in load order, when it has an id.
    fn record_rule_writes(&self, rule: &'m RuleFact) -> Option<&[Placed<&'m RuleFact>]> {
        let id = full_id(&self.module.name, rule.id.as_ref()?);
        self.index.rule_writes.get(&id).map(Vec::as_slice)
    }

    /// The model of the last `model_id` of `writes`, whose XML id the module that wrote it resolves.
    fn rule_model(&self, writes: &[Placed<&'m RuleFact>]) -> Option<&'m str> {
        let write = model_write(writes)?;
        self.written_model(write.module, &write.fact.model, write.fact.by_name)
    }

    /// The model a `model_id` written by the module `mi` names.
    fn written_model(&self, mi: usize, model: &'m ActionValue, by_name: bool) -> Option<&'m str> {
        let ActionValue::Literal(model) = model else {
            return None;
        };
        if by_name {
            return Some(&model.value);
        }
        self.index
            .model_of_xmlid(&full_id(&self.index.modules[mi].name, &model.value))
    }

    /// Checks the calls `server` makes, on the data alone and then with the demo data.
    fn server_code(&self, out: &mut Out<'m>, path: &'m Path, server: &'m ServerFact, demo: Option<&Self>) {
        if server.calls.is_empty() {
            return;
        }
        let writes = server_writes(self.index, self.mi, server);
        let model = self.code_model(server, &writes);
        let demo = demo
            .filter(|d| server_loads(d.index, d.scope, d.series, &writes))
            .and_then(|d| Some((d, d.code_model(server, &writes)?)));
        let calls = server.calls.iter().filter(|c| !callable_attr(&c.value, self.series));
        for call in calls {
            let gap = model.and_then(|m| self.method_gap(m, &call.value));
            let demo_gap = || demo.and_then(|(d, m)| d.method_gap(m, &call.value)).map(with_demo);
            if let Some(message) = gap.or_else(demo_gap) {
                out.push(path, "OD320", call.pos, message);
            }
        }
    }

    /// The model the code of `server` runs on, if `runs_held_code` says it runs. `server_model`
    /// gives a created child's model.
    fn code_model(&self, server: &'m ServerFact, writes: &[Placed<&'m ServerFact>]) -> Option<&'m str> {
        if !runs_held_code(self.index, self.scope, self.series, server, writes) {
            return None;
        }
        let id = server.id.as_ref().map(|id| full_id(&self.module.name, id));
        self.server_model(writes, &mut id.into_iter().collect())
    }

    /// The model `writes` leave a server action on: that of the last write after the one creating
    /// the record that gives `model_id`, or else the one it was created on. `seen` holds the actions
    /// already followed, whose `parent_id` may form a cycle.
    fn server_model(&self, writes: &[Placed<&'m ServerFact>], seen: &mut FxHashSet<String>) -> Option<&'m str> {
        let mut read = writes.iter().filter(|w| self.scope.reads(w));
        let creator = read.next()?;
        match read.rfind(|w| !matches!(w.fact.model, ActionValue::Unset)) {
            Some(w) => self.written_model(w.module, &w.fact.model, w.fact.by_name),
            None => self.created_model(creator, seen),
        }
    }

    /// The model `creator` creates a server action on: from `CHILD_ACTION_MODEL` that of its parent,
    /// whatever it gives `model_id`. An unknown series may be on either side of that bound.
    fn created_model(&self, creator: &Placed<&'m ServerFact>, seen: &mut FxHashSet<String>) -> Option<&'m str> {
        let own = self.written_model(creator.module, &creator.fact.model, creator.fact.by_name);
        let orphan = matches!(creator.fact.parent, ActionValue::Unset);
        if orphan || self.series.is_some_and(|s| s < CHILD_ACTION_MODEL) {
            return own;
        }
        let parent = self.parent_model(creator, seen);
        parent.filter(|_| self.series.is_some() || parent == own)
    }

    /// The model the parent of `child` holds when Odoo creates `child`, if the scan can tell: only
    /// a parent all of whose writes agree says, as a child keeps the model of the moment it was
    /// created. `parent_id` points at `ir.actions.server`, so a cron gives no model.
    fn parent_model(&self, child: &Placed<&'m ServerFact>, seen: &mut FxHashSet<String>) -> Option<&'m str> {
        let ActionValue::Literal(parent) = &child.fact.parent else {
            return None;
        };
        let id = full_id(&self.index.modules[child.module].name, &parent.value);
        let writes = self.index.server_writes.get(&id)?;
        if !seen.insert(id) {
            return None;
        }
        let mut read = writes.iter().filter(|w| self.scope.reads(w));
        if read.clone().any(|w| w.fact.cron) {
            return None;
        }
        let model = self.created_model(read.next()?, seen)?;
        let agrees = |w: &Placed<&'m ServerFact>| {
            matches!(w.fact.model, ActionValue::Unset)
                || self.written_model(w.module, &w.fact.model, w.fact.by_name) == Some(model)
        };
        read.all(agrees).then_some(model)
    }

    /// OD311 on the template `report` names, on the data alone and then with the demo data.
    fn report_template(&self, out: &mut Out<'m>, path: &'m Path, report: &'m ReportFact, demo: Option<&Self>) {
        let ActionValue::Literal(template) = &report.template else {
            return;
        };
        let gap = |ctx: &Self| ctx.qweb_gap(template).filter(|_| ctx.renders(report));
        let demo_gap = || demo.filter(|d| d.report_loads(report)).and_then(gap).map(with_demo);
        if let Some(message) = gap(self).or_else(demo_gap) {
            out.push(path, "OD311", template.pos, message);
        }
    }

    /// Whether the record of `report` still holds its template and renders it. A Python report
    /// model only gives the values: the type alone tells whether a template is needed.
    fn renders(&self, report: &'m ReportFact) -> bool {
        let state = report_state(self.index, self.mi, self.scope, self.series, report);
        let holder = state.iter().rev().find(|r| r.template.is_given());
        let qweb = state.iter().rev().find_map(|r| r.renders_qweb()).unwrap_or(true);
        qweb && holder.is_some_and(|r| std::ptr::eq(*r, report))
    }

    /// Whether no write of the record of `report` gives a `report_type` Odoo refuses, which fails
    /// the load of a data file and drops the module's demo data.
    fn report_loads(&self, report: &'m ReportFact) -> bool {
        let field = ("ir.actions.report", "report_type");
        let state = report_state(self.index, self.mi, self.scope, self.series, report);
        !state
            .iter()
            .any(|r| refuses_literal(self.index, self.series, field, &r.report_type))
    }

    fn actions(&self, out: &mut Out<'m>, path: &'m Path, actions: &'m [ActionFact], demo: Option<&Self>) {
        for action in actions {
            if let ActionValue::Literal(model) = &action.model {
                self.data_model_ref(out, path, model);
            }
            if let ActionValue::Literal(mode) = &action.view_mode {
                self.action_view_mode(out, path, action, mode, demo);
            }
        }
    }

    /// Checks the types of `mode`, each on the data alone and then with the demo data. The module's
    /// own unread file may replace the `view_mode` or the `res_model`, as for OD321.
    fn action_view_mode(
        &self,
        out: &mut Out<'m>,
        path: &'m Path,
        action: &'m ActionFact,
        mode: &Spanned<String>,
        demo: Option<&Self>,
    ) {
        if self.module.lost_data() {
            return;
        }
        let own = [self.own(action)];
        let id = action.id.as_ref().map(|id| full_id(&self.module.name, id));
        let writes = id.and_then(|id| self.index.action_writes.get(&id));
        let writes = writes.map_or(&own[..], Vec::as_slice);
        let model = self.mode_model(action, writes);
        let demo = demo
            .filter(|d| d.action_loads(writes))
            .and_then(|d| Some((d, d.mode_model(action, writes)?)));
        let mut seen = FxHashSet::default();
        let kinds = mode.value.split(',').map(str::trim).filter(|k| !k.is_empty());
        for kind in kinds.filter(|k| seen.insert(*k)) {
            let gap = model.and_then(|m| self.kind_gap(m, kind, writes));
            let demo_gap = || demo.and_then(|(d, m)| d.kind_gap(m, kind, writes)).map(with_demo);
            if let Some(message) = gap.or_else(demo_gap) {
                out.push(path, "OD318", mode.pos, message);
            }
        }
    }

    /// The model the `view_mode` of `action` opens, when Odoo keeps that value. Each field holds
    /// the last value it was given, so a `view_mode` counts only if nothing replaces it, and an
    /// update takes its model from what the load left. Only `scope` loads ahead of this module:
    /// what a module depending on it replaces later does not mend a database without that module.
    /// None for a model that is out of the scan or an `eval`. A delegate's hidden parent does not
    /// stop the check: Odoo looks a view up by the model's `_name` and calls the default on the
    /// model, so only a class merged into it can give a type.
    fn mode_model(&self, action: &'m ActionFact, writes: &[Placed<&'m ActionFact>]) -> Option<&'m str> {
        let last = |value: fn(&'m ActionFact) -> &'m ActionValue| {
            let loaded = writes.iter().filter(|w| self.scope.reads(w));
            loaded.rev().map(|w| value(w.fact)).find(|v| v.is_given())
        };
        if !last(|a| &a.view_mode).is_some_and(|v| std::ptr::eq(v, &action.view_mode)) {
            return None;
        }
        let Some(ActionValue::Literal(model)) = last(|a| &a.model) else {
            return None;
        };
        let model = model.value.as_str();
        let known = self.sees_classes(model) && !self.index.merged_hidden_parents(model, self.scope);
        known.then_some(model)
    }

    /// Whether the write that creates the action of `writes` gives the `res_model` Odoo requires,
    /// as no database holds the action otherwise. A row of `view_ids` loads after it.
    fn action_loads(&self, writes: &[Placed<&'m ActionFact>]) -> bool {
        creator(self.index, self.scope, writes, |a| a.id.as_ref()).is_none_or(|w| w.fact.model.is_given())
    }

    /// Why the action of `writes` cannot open `model` as `kind`. An unread data file may hold a
    /// view, but no activity field: a field it adds is named `x_`. A dependency's file loads before
    /// a model this module defines whole, so it holds no view of it.
    fn kind_gap(&self, model: &str, kind: &str, writes: &[Placed<&ActionFact>]) -> Option<String> {
        let held = |_: &String| !self.lost_reaches(model) && !self.action_names(writes, kind);
        self.activity_gap(model, kind)
            .or_else(|| self.view_gap(model, kind).filter(held))
    }

    /// Whether `writes` give the action a view of `kind`. A view counts from any indexed module, as
    /// one in `view_types` does, as long as the scope loads that write. Odoo gives `view_id` only
    /// to a type no row holds (18.0 `odoo/addons/base/models/ir_actions.py:282-291`).
    fn action_names(&self, writes: &[Placed<&ActionFact>], kind: &str) -> bool {
        let of_kind = |kinds: &[String]| kinds.iter().any(|k| k == kind);
        let row_stays = |at: usize, w: &Placed<&ActionFact>| {
            self.scope.loads(w) && !self.row_taken(w) && !self.rows_cleared(writes, at)
        };
        writes
            .iter()
            .enumerate()
            .any(|(at, w)| w.fact.row_names_view(kind) && row_stays(at, w))
            || !self.bare_row_stays(writes, kind)
                && self
                    .held(writes, |a| !matches!(a.view_id, Many2oneValue::Unset))
                    .any(|w| self.view_id_names(w, kind))
            || self
                .held(writes, |a| a.context_kinds.is_some())
                .any(|w| w.fact.context_kinds.as_deref().is_some_and(of_kind))
    }

    /// Whether a write the scope reads drops the rows of `writes[at]` from the action, as it surely
    /// clears `view_ids` and loads after it.
    fn rows_cleared(&self, writes: &[Placed<&ActionFact>], at: usize) -> bool {
        let read_clear =
            |c: &Placed<&ActionFact>| surely_clears(c.fact.clears_rows, self.series) && self.scope.reads(c);
        (0..writes.len()).any(|by| read_clear(&writes[by]) && self.placed_after(writes, by, at))
    }

    /// Whether a row of `kind` without a view stays on the action whatever else loads: the scope
    /// reads its write, and no write the scope loads, from any module, may clear `view_ids` after
    /// it or take, rewrite or delete the row.
    fn bare_row_stays(&self, writes: &[Placed<&ActionFact>], kind: &str) -> bool {
        let cleared = |at: usize| {
            let clears = |by: usize| {
                by != at && may_clear(writes[by].fact.clears_rows, self.series) && self.scope.loads(&writes[by])
            };
            (0..writes.len()).any(|by| clears(by) && !self.placed_after(writes, at, by))
        };
        let bare = |w: &Placed<&ActionFact>| w.fact.bare_kinds.iter().any(|k| k == kind) && self.scope.reads(w);
        let kept = |w: &Placed<&ActionFact>| !self.row_listed(w) && !self.row_may_change(w);
        (0..writes.len()).any(|at| bare(&writes[at]) && !cleared(at) && kept(&writes[at]))
    }

    /// Whether `writes[later]` loads after `writes[earlier]` on every database holding both, on a
    /// fresh install. `writes` holds the writes of one id in load order: a module keeps the rank of
    /// its files, data before demo, and a file the order of its records.
    fn placed_after(&self, writes: &[Placed<&ActionFact>], later: usize, earlier: usize) -> bool {
        let (module, before) = (writes[later].module, writes[earlier].module);
        if module == before {
            return later > earlier;
        }
        self.index.loads_after(module, before)
    }

    /// The action writes whose `view_ids` take the row of `write`, none for a row without an id.
    fn takers(&self, write: &Placed<&ActionFact>) -> &[Placed<&'m ActionFact>] {
        let Some(row) = &write.fact.row else {
            return &[];
        };
        let id = full_id(&self.index.modules[write.module].name, row);
        self.index.row_takers.get(&id).map_or(&[], Vec::as_slice)
    }

    /// Whether a write the scope loads lists the row of `write` in `view_ids`, which may take it.
    fn row_listed(&self, write: &Placed<&ActionFact>) -> bool {
        self.takers(write).iter().any(|t| self.scope.loads(t))
    }

    /// Whether a record the scope loads other than `write` may change or remove its row: another
    /// write of its id, which Odoo files under no action or under another, an update command in
    /// `view_ids`, a `<delete>` of it, or an element that may remove any row.
    fn row_may_change(&self, write: &Placed<&ActionFact>) -> bool {
        if self.index.unlinked_models.contains("ir.actions.act_window.view") {
            return true;
        }
        let Some(row) = &write.fact.row else {
            return false;
        };
        let id = full_id(&self.index.modules[write.module].name, row);
        let writes = self.index.value_writes.get(&id).into_iter().flatten();
        let mut updaters = self.index.row_updaters.get(&id).into_iter().flatten();
        let mut deletes = self.index.deletes.get(&id).into_iter().flatten();
        writes.filter(|w| self.scope.loads(w)).count() > 1
            || updaters.any(|u| self.scope.loads(u))
            || deletes.any(|d| self.scope.loads(d))
    }

    /// Whether an action's `view_ids` takes the row of `write` off the action `write` gives it. A
    /// taker counts when the scope reads it, as a module outside `depends` may be missing, or when
    /// the module of `write` makes it in a file the scope loads, so a demo taker there does not count
    /// for a data reader. It must also surely load after `write`: it is in the write's module and
    /// not a data taker of a demo write, or its module loads after the write's.
    fn row_taken(&self, write: &Placed<&ActionFact>) -> bool {
        self.takers(write).iter().any(|t| {
            (self.scope.reads(t) || t.module == write.module && self.scope.loads(t)) && self.taker_after(t, write)
        })
    }

    /// Whether `taker` loads after `write` on every database holding both, on a fresh install. The
    /// two come from different lists, so no place tells their order inside one module: there Odoo
    /// loads data files before demo files (18.0 `odoo/modules/loading.py:230-231`), and a taker of
    /// the same kind names the row with `ref`, which fails until the row loads.
    fn taker_after(&self, taker: &Placed<&ActionFact>, write: &Placed<&ActionFact>) -> bool {
        if taker.module == write.module {
            return taker.demo || !write.demo;
        }
        self.index.loads_after(taker.module, write.module)
    }

    /// The writes of a field that may be what the action holds: only a write in scope undoes those
    /// before it, and one from outside the scope after it counts as that module may be installed.
    fn held<'w, 'a>(
        &self,
        writes: &'w [Placed<&'a ActionFact>],
        writes_field: fn(&ActionFact) -> bool,
    ) -> impl Iterator<Item = &'w Placed<&'a ActionFact>> {
        let start = writes.iter().rposition(|w| self.scope.reads(w) && writes_field(w.fact));
        let from = writes[start.unwrap_or(0)..].iter();
        from.filter(move |w| self.scope.loads(w) && writes_field(w.fact))
    }

    /// Whether the `view_id` of `write` serves `kind`: Odoo gives it to its view's type alone. A view
    /// the scan does not reach may be of any type.
    fn view_id_names(&self, write: &Placed<&ActionFact>, kind: &str) -> bool {
        match &write.fact.view_id {
            Many2oneValue::Ref(id) => {
                let id = full_id(&self.index.modules[write.module].name, id);
                self.index.view_kind(id).is_none_or(|k| k == kind)
            }
            Many2oneValue::Unread => true,
            Many2oneValue::Unset | Many2oneValue::Cleared => false,
        }
    }

    /// Why the client cannot open `model` as `kind` whatever view it gets: from `ACTIVITY_IN_MAIL`
    /// its domain names `activity_ids`, which the server refuses on a model without it, and from
    /// `ACTIVITY_STATE_READ` its renderer reads the selection of `activity_state`. A field only a
    /// module outside `depends` adds counts, as that module may be installed, and so may one that a
    /// delegate the scan cannot read gives, or a hidden parent of a delegate, or an unread parent of
    /// a class outside `depends`. A bare `**` names no delegate: see `Index::named_unread_delegate`.
    fn activity_gap(&self, model: &str, kind: &str) -> Option<String> {
        let series = self.series.filter(|s| kind == "activity" && *s >= ACTIVITY_IN_MAIL)?;
        if self.index.named_unread_delegate(model, self.scope)
            || self.index.hidden_parents(model, self.scope)
            || self.index.parents_outside(model, self.scope)
        {
            return None;
        }
        let lacks = |field| matches!(self.index.field(model, field, self.scope), Err(None));
        if lacks("activity_ids") {
            return Some(format!(
                "{model} has no field activity_ids, which the activity view searches; inherit mail.activity.mixin"
            ));
        }
        (series >= ACTIVITY_STATE_READ && lacks("activity_state")).then(|| {
            format!(
                "{model} has no field activity_state, which the activity view reads its column labels from; inherit mail.activity.mixin"
            )
        })
    }

    /// Why opening `model` as `kind` fails. A view counts from any indexed module, in `depends` or
    /// not, as a bridge module that depends on this one may be what adds it. A default counts in
    /// scope only: a fresh database of this module lacks one from a module outside `depends`.
    fn view_gap(&self, model: &str, kind: &str) -> Option<String> {
        let types = &self.index.view_types;
        if generated_view(kind, self.series)
            || types.contains(&(model, Some(kind)))
            || types.contains(&(model, None))
            || self.index.default_view(model, kind, self.scope)
        {
            return None;
        }
        if kind == "calendar" {
            return self.calendar_gap(model);
        }
        if fetches_own_view(self.series) && self.index.client_views.contains(kind) {
            return None;
        }
        if kind == "tree" {
            return Some(format!(
                "{model} has no primary tree view, and from 18.0 Odoo names the type list"
            ));
        }
        Some(format!("{model} has no primary {kind} view, and nothing generates one"))
    }

    /// What Odoo misses to generate a calendar for `model`. A field or a `_date_name` only a module
    /// outside `depends` gives counts, as that module may be installed. A `_date_name` that is no
    /// literal may name any, and a hidden parent of a delegate may give any field.
    fn calendar_gap(&self, model: &str) -> Option<String> {
        if self.index.hidden_parents(model, self.scope) {
            return None;
        }
        let mut starts = CALENDAR_STARTS.to_vec();
        for (_, class) in self.index.chain_classes(model) {
            match class.attr("_date_name").map(|a| &a.value) {
                Some(OptionValue::Str(name)) => starts.push(name),
                Some(_) => return None,
                None => {}
            }
        }
        let has = |field: &&str| !matches!(self.index.field(model, field, self.scope), Err(None));
        if !starts.iter().any(has) {
            return Some(format!(
                "{model} has no primary calendar view, and no date field to generate one from"
            ));
        }
        let needs_stop = self.series.is_some_and(|s| s < CALENDAR_STOP_OPTIONAL);
        (needs_stop && !CALENDAR_STOPS.iter().any(has)).then(|| {
            format!("{model} has no primary calendar view, and no stop or duration field to generate one from")
        })
    }

    /// A dependency outside the index may load the module that defines an id out of scope.
    fn xml_ref(&self, out: &mut Out<'m>, path: &'m Path, r: &XmlRef) {
        let index = self.index;
        let id = full_id(&self.module.name, &r.id);
        match index.xmlid_defs(&id, self.series).as_slice() {
            [] => self.undefined_ref(out, path, r.pos, &id),
            defs if defs.iter().any(|d| self.scope.sees(d.module)) => {}
            _ if self.partial => {}
            defs => {
                let m = &index.modules[defs[0].module].name;
                out.push(
                    path,
                    "OD302",
                    r.pos,
                    format!("'{id}' is defined by module {m}; add it to depends"),
                );
            }
        }
    }

    /// An `ir.model` or `ir.model.fields` id of a model this module names at runtime.
    fn runtime_id(&self, owner: &str, local: &str) -> bool {
        self.dynamic && owner == self.module.name && (local.starts_with("model_") || local.starts_with("field_"))
    }

    /// Whether `owner` is a module in scope that loads a data file the scan cannot read, so the XML
    /// ids under its name are not all known. On a complete scan a module out of scope is a missing
    /// dependency either way.
    fn lost_owner(&self, owner: &str) -> bool {
        let module = self.index.by_name.get(owner).filter(|&&mi| self.scope.sees(mi));
        module.is_some_and(|&mi| self.index.modules[mi].lost_data())
    }

    /// Whether `owner` may hold ids the index lacks: the module is not indexed and a dependency
    /// outside the index may be or load it, or it loads a data file the scan cannot read and is in
    /// scope or may be loaded the same way.
    fn open_owner(&self, owner: &str) -> bool {
        match self.index.by_name.get(owner) {
            Some(&mi) => self.lost_owner(owner) || (self.partial && self.index.modules[mi].lost_data()),
            None => self.partial,
        }
    }

    /// Whether `local` may name a field of an unread class of `owner`, a module in scope, or one that
    /// a class of `owner` gets from a parent the scan cannot read: the id may exist, but the scan has
    /// no field to build it from. On a partial scope it may also be spelled from a table the scan
    /// cannot tell, which no prefix it knows matches.
    fn unread_field_id(&self, owner: &str, local: &str) -> bool {
        let Some(&mi) = self.index.by_name.get(owner).filter(|&&mi| self.scope.sees(mi)) else {
            return false;
        };
        let mut classes = self.index.modules[mi].python.iter().flat_map(|f| &f.facts.classes);
        let series = self.series.or(self.index.modules[mi].series);
        classes.any(|c| {
            let mut prefixes = self.index.field_prefixes(&c.model, series).into_iter();
            (self.index.unread_fields(c, self.scope) && prefixes.any(|p| local.starts_with(&p)))
                // `self.partial` belongs to the module under check, not `owner`. They differ only when
                // all of `owner`'s depends are indexed, so none of them introduces the model. `owner`
                // then installs only when a module outside its depends loads first and introduces it,
                // and then the id exists, so staying silent misses no broken reference.
                || (self.partial && self.index.unseen_table_id(c, local, series, self.scope))
        })
    }

    fn undefined_ref(&self, out: &mut Out<'m>, path: &'m Path, pos: Pos, id: &str) {
        let (owner, local) = id.split_once('.').unwrap_or_default();
        if self.runtime_id(owner, local) || self.unread_field_id(owner, local) || self.open_owner(owner) {
            return;
        }
        match self.index.by_name.get(owner) {
            Some(&mi) if self.scope.sees(mi) => {
                out.push(path, "OD301", pos, format!("module {owner} defines no XML id '{id}'"))
            }
            Some(_) => out.push(
                path,
                "OD302",
                pos,
                format!("'{id}' belongs to module {owner}; add it to depends"),
            ),
            None => out.push(
                path,
                "OD302",
                pos,
                format!("'{id}' belongs to module {owner}, which is neither in depends nor on the addons path"),
            ),
        }
    }

    /// Python code may name ids of modules outside the index, such as Enterprise ones, behind a
    /// runtime check, so only ids of indexed modules are checked; `hidden`, for a reference no such
    /// check covers, also reports those of modules missing from depends, unless a dependency outside
    /// the index may load one that holds the id.
    fn py_ref(&self, out: &mut Out<'m>, path: &'m Path, r: &XmlRef, hidden: bool) {
        let (owner, local) = r.id.split_once('.').unwrap_or_default();
        let Some(&mi) = self.index.by_name.get(owner) else {
            return;
        };
        let defs = self.index.xmlid_defs(&r.id, self.series);
        if !self.scope.sees(mi) {
            let loadable = self.partial && !defs.is_empty();
            if hidden && !loadable && !self.open_owner(owner) {
                let message = format!("'{}' belongs to module {owner}; add it to depends", r.id);
                out.push(path, "OD302", r.pos, message);
            }
        } else if defs.is_empty() && !self.lost_owner(owner) && !self.unread_field_id(owner, local) {
            out.push(
                path,
                "OD301",
                r.pos,
                format!("module {owner} defines no XML id '{}'", r.id),
            );
        }
    }

    /// A reference behind runtime tests to a module outside scope reports as an unguarded one would,
    /// unless what the tests prove installed brings that module in, on every way through them. A
    /// test that names nothing the scan reads, or what it does not index, may prove the module of
    /// any id. One report is enough, whatever the number of ways that miss the module.
    fn guarded_ref(&self, out: &mut Out<'m>, path: &'m Path, r: &GuardedRef) {
        let owner = r.xml_ref.id.split_once('.').unwrap_or_default().0;
        let Some(&mi) = self.index.by_name.get(owner).filter(|&&mi| !self.scope.sees(mi)) else {
            return self.py_ref(out, path, &r.xml_ref, false);
        };
        let reported = out.diags.len();
        for way in r.proven.iter().flatten() {
            let Some(guard) = self.guard_scope(way).filter(|guard| !guard.sees(mi)) else {
                continue;
            };
            let partial = self.index.partial_scope(&guard);
            Ctx {
                scope: &guard,
                partial,
                ..*self
            }
            .py_ref(out, path, &r.xml_ref, true);
            if out.diags.len() > reported {
                return;
            }
        }
    }

    /// The scope of the module once each of `proven` is installed, none when one is not indexed.
    /// A model stands for every module that introduces it.
    fn guard_scope(&self, proven: &[Subject]) -> Option<Scope> {
        let mut named = vec![];
        for subject in proven {
            match subject {
                Subject::Module(name) => named.push(*self.index.by_name.get(name.as_str())?),
                Subject::Model(model) => {
                    let introducers = self.index.classes(model).iter().filter(|(_, c)| c.new_model);
                    let before = named.len();
                    named.extend(introducers.map(|(mi, _)| *mi));
                    if named.len() == before {
                        return None;
                    }
                }
            }
        }
        Some(self.index.guard_scope(self.mi, named, self.series))
    }

    /// The model to check the arch of `view` on: its own, else the one `Index::view_model_owner`
    /// finds up its parents. `None` when it names none and no indexed parent names one, when `view`
    /// gets OD201 or OD202 on it, or when `view_model_gap` holds for the parent that names it: Odoo
    /// raises `Model not found` before it validates any node of the arch (18.0
    /// `odoo/addons/base/models/ir_ui_view.py:1453-1454`, 20.0 `:1850-1851`). `None` when
    /// `unvalidated_view` holds, as Odoo then checks no field or model of it.
    fn checked_view_model<'v>(&self, out: &mut Out<'m>, path: &'m Path, view: &'v ViewFact) -> Option<&'v str>
    where
        'm: 'v,
    {
        if unvalidated_view(self.index, self.mi, self.module, view) {
            return None;
        }
        self.arch_view_model(view, |m| self.data_model_ref(out, path, m))
    }

    /// The model of `checked_view_model`, without its `unvalidated_view` guard and with `gap`,
    /// which tells whether the view's own model fails, in place of its OD201 report.
    fn arch_view_model<'v>(&self, view: &'v ViewFact, gap: impl FnOnce(&Spanned<String>) -> bool) -> Option<&'v str>
    where
        'm: 'v,
    {
        if let Some(m) = &view.model {
            return (!gap(m)).then_some(m.value.as_str());
        }
        let parent = view.inherit.as_deref()?;
        let (owner, listed, model) = self.index.view_model_owner(full_id(&self.module.name, parent))?;
        (!self.view_model_gap(owner, listed, model)).then_some(model)
    }

    fn view(&self, out: &mut Out<'m>, path: &'m Path, view: &ViewFact, trees: &mut FxHashMap<String, ViewTree<'m>>) {
        let Some(model) = self.checked_view_model(out, path, view) else {
            return;
        };
        self.view_domains(out, path, model, view, trees);
        self.buttons(out, path, model, view, trees);
        self.modifiers(out, path, model, view, trees);
        for field in view
            .fields
            .iter()
            .filter(|f| !f.path.iter().any(|s| s == UNKNOWN_CONTEXT))
        {
            if self.unsure_spec_subview(model, view, &field.path, trees) {
                continue;
            }
            let Some(joined) = self.arch_path(model, &field.path, view.inherit.is_some()) else {
                continue;
            };
            // Odoo checks the view as its module's data loads, before a module that follows it builds
            // anything (18.0 `odoo/addons/base/models/ir_ui_view.py:354-355`; 20.0 `:653`).
            if let Err(e) = self.index.resolve_path(model, &joined, self.scope)
                && !self.may_hide(&e, self.ahead_built)
            {
                out.push(path, "OD304", field.pos, self.path_message(&e, &joined));
            }
        }
    }

    fn domains(&self, out: &mut Out<'m>, path: &'m Path, domains: &[DomainFact]) {
        for d in domains {
            for f in &d.fields {
                self.domain_path(out, path, &d.model, f, self.installed());
            }
        }
    }

    /// Domains in an arch filter the model at their position: the view's, or a subview's comodel.
    fn view_domains(
        &self,
        out: &mut Out<'m>,
        path: &'m Path,
        model: &str,
        view: &ViewFact,
        trees: &mut FxHashMap<String, ViewTree<'m>>,
    ) {
        let validated = self.checked_reach(VIEW_DOMAIN_VALIDATED);
        for d in &view.domains {
            let unsure = self.unsure_spec_subview(model, view, &d.path, trees);
            let target = self
                .arch_model(model, &d.path, view.inherit.is_some())
                .filter(|_| !unsure);
            let reach = if d.validated { validated } else { self.installed() };
            for f in target.iter().flat_map(|t| d.fields.iter().map(move |f| (t, f))) {
                self.domain_path(out, path, f.0, f.1, reach);
            }
        }
    }

    /// The model of an arch position: the view's, or the comodel of the subviews that enclose it.
    /// `located` is that of `arch_path`.
    fn arch_model(&self, model: &str, segments: &[String], located: bool) -> Option<String> {
        if segments.iter().any(|s| s == UNKNOWN_CONTEXT) {
            return None;
        }
        match self.arch_path(model, segments, located)?.as_str() {
            "" => Some(model.to_owned()),
            joined => self.index.path_comodel(model, joined, self.scope),
        }
    }

    /// The model inside `subview`, whose place is sure when no spec opens it.
    fn subview_model(&self, model: &str, subview: &ArchSubview) -> Option<String> {
        self.arch_model(model, &subview.path, subview.spec.is_some())
    }

    /// The type of the tree a view belongs to, unless it is QWeb, whose attributes are plain HTML.
    /// It ignores the type a view writes over a QWeb root. A root the index cannot read may be
    /// QWeb.
    fn arch_kind<'a>(&'a self, view: &'a ViewFact) -> Option<&'a str> {
        let kind = if view.inherit.is_some() {
            root_kind(self.index, self.module, view)
        } else {
            view.kind.as_deref()
        };
        kind.filter(|k| *k != QWEB)
    }

    /// Odoo checks a button on the model at its arch position.
    fn buttons(
        &self,
        out: &mut Out<'m>,
        path: &'m Path,
        model: &str,
        view: &ViewFact,
        trees: &mut FxHashMap<String, ViewTree<'m>>,
    ) {
        if self.arch_kind(view).is_none() {
            return;
        }
        // Buttons a view places against one anchor share its places in the root.
        let mut places = FxHashMap::default();
        for button in &view.buttons {
            let anchored = button.anchor.as_ref().map(|a| {
                let paths = places.entry(a).or_insert_with(|| self.anchor_paths(view, a, trees));
                self.anchored_model(model, button, paths.as_deref()?)
            });
            // A name private on every model is refused wherever the anchor is, so one the anchor
            // cannot place keeps the model the button's own path gives.
            let private = || {
                self.index
                    .refused_call(None, &button.method.value, self.scope, self.series)
            };
            let target = match anchored {
                Some(Some(target)) => Some(target),
                Some(None) if !private() => None,
                _ if self.unsure_spec_subview(model, view, &button.path, trees) => None,
                _ => self.arch_model(model, &button.path, view.inherit.is_some()),
            };
            if let Some(target) = target {
                self.button(out, path, &target, &button.method);
            }
        }
    }

    /// The arch positions where the root of `view`'s tree puts `anchor`, as
    /// `Inheritance::anchor_paths` gives them.
    fn anchor_paths(
        &self,
        view: &ViewFact,
        anchor: &ArchAnchor,
        trees: &mut FxHashMap<String, ViewTree<'m>>,
    ) -> Option<Vec<&'m [String]>> {
        let parent = full_id(&self.module.name, view.inherit.as_deref()?);
        let root = self.view_tree(parent, trees)?.root.clone();
        let element = located(&anchor.element, &self.module.name);
        let views = &self.index.views;
        views.anchor_paths(&root, &element, anchor.first, (view, anchor.own), self.index.modules)
    }

    /// The model of a button a spec places against a named anchor, from `paths`, where the root of
    /// the tree puts that anchor: the one model those places give, or None when they give several.
    fn anchored_model(&self, model: &str, button: &ArchButton, paths: &[&'m [String]]) -> Option<String> {
        // The spec's own locator stands for the anchor, whose place in the root replaces it.
        let inside = match button.path.split_first() {
            Some((locator, rest)) if locator.starts_with(LOCATOR) => rest,
            _ => &button.path,
        };
        // The root locates nothing, so the place it gives the anchor is sure.
        let mut models = paths
            .iter()
            .map(|p| self.arch_model(model, &[p, inside].concat(), false));
        let first = models.next()??;
        models.all(|m| m.as_ref() == Some(&first)).then_some(first)
    }

    /// A private name needs no lookup of the model, so it is reported even on a model the scan
    /// cannot see whole. An unbound one reads the model's classes, short of a hidden parent or a
    /// dependency outside the index.
    fn button(&self, out: &mut Out<'m>, path: &'m Path, model: &str, method: &Spanned<String>) {
        let name = &method.value;
        if let Some(reason) = refusal(self.index, Some(model), name, self.scope, self.series, self.partial) {
            let message = format!("method '{name}' of {model} {reason}, so Odoo refuses to call it from a button");
            out.push(path, "OD313", method.pos, message);
        } else if let Some(message) = self.method_gap(model, name) {
            out.push(path, "OD312", method.pos, message);
        }
    }

    fn function_call(&self, out: &mut Out<'m>, path: &'m Path, call: &FunctionCall) {
        if let Some(message) = self.method_gap(&call.model, &call.method.value) {
            out.push(path, "OD314", call.method.pos, message);
        }
    }

    /// Whether the scan sees every class and data file that could add a field to `model`. A caller
    /// stays silent on a model that is not visible: only the places that call `model_ref` raise
    /// OD201 or OD202.
    fn sees_whole_model(&self, model: &str) -> bool {
        !self.lost_reaches(model) && self.sees_all_fields(model)
    }

    /// Whether the scan knows every field `model` has, short of the data files. Odoo also adds the
    /// fields of an `_inherits` parent, which a delegate the scan cannot read leaves unknown.
    fn sees_all_fields(&self, model: &str) -> bool {
        self.sees_field_defs(model) && !self.index.unread_delegate(model, self.scope)
    }

    /// Whether the scan reads every definition of each field it finds on `model`. Odoo takes fields
    /// from every model class of the MRO (18.0 `odoo/models.py:3640`, `:3653-3657`; 20.0
    /// `odoo/orm/model_classes.py:382`, `:395-399`), so only a parent that may hold one counts.
    fn sees_field_defs(&self, model: &str) -> bool {
        self.sees_classes(model) && !self.index.hidden_field_parents(model, self.scope)
    }

    /// Whether the scan reads every data file that may give `model` a default, every definition
    /// of each field it finds on it and every hook that may fill one on a create. A Python base
    /// that is a class of an `_inherits` delegate is read for fields, but `_inherits` passes on no
    /// method, so the hooks it binds stay unread.
    fn sees_creates(&self, model: &str) -> bool {
        !self.lost_reaches(model) && self.sees_field_defs(model) && !self.index.hidden_method_parents(model, self.scope)
    }

    /// Whether the scan reaches every class of `model`, short of the parents a class hides from it.
    fn sees_classes(&self, model: &str) -> bool {
        !self.partial && self.indexes_classes(model)
    }

    /// What `sees_classes` asks, short of a dependency outside the index, for a caller that weighs
    /// one on the model where a path fails.
    fn indexes_classes(&self, model: &str) -> bool {
        !self.dynamic
            && matches!(self.index.model_status(model, self.scope, None), Status::Visible)
            && !self.index.unindexed_parent(model, self.scope)
    }

    /// Whether the scan sees every class that could define a method of `model`: no data file adds
    /// one, and a delegate's hidden parent cannot, since `_inherits` passes on fields only.
    fn sees_methods(&self, model: &str) -> bool {
        self.sees_classes(model) && !self.index.merged_hidden_parents(model, self.scope)
    }

    /// Why `model` lacks the method a data file calls, when the scan can tell.
    fn method_gap(&self, model: &str, method: &str) -> Option<String> {
        if !self.sees_methods(model) {
            return None;
        }
        match self.index.data_method(model, method, self.scope, self.series) {
            Status::Visible => None,
            Status::Hidden(m) => Some(format!(
                "method '{method}' of {model} comes from module {m}, which is not in depends"
            )),
            Status::Missing => Some(format!("{model} has no method '{method}'")),
        }
    }

    /// Specs of a view must each find their element in the tree of views it extends, which is
    /// built once per root and module. A dependency outside the index loads first, so it cannot add
    /// a view to a tree whose root the module defines. A spec locating no element of the tree may
    /// still hold when a view in scope extends it in a form the scan does not read, or a stray in
    /// scope joins it with a branch adding the element, as `Index::extra_elements` tells.
    fn locators(
        &self,
        out: &mut Out<'m>,
        path: &'m Path,
        view: &'m ViewFact,
        trees: &mut FxHashMap<String, ViewTree<'m>>,
    ) {
        let Some(parent) = view.inherit.as_deref().filter(|_| !view.locators.is_empty()) else {
            return;
        };
        let parent = full_id(&self.module.name, parent);
        // A parent outside depends is OD302's to report.
        if !self.index.views.visible(&parent, |m| self.scope.sees(m)) {
            return;
        }
        let Some(tree) = self.view_tree(parent.clone(), trees) else {
            return;
        };
        if self.may_extend(&tree.root) {
            return;
        }
        // Walking the strays of the scope costs, so only a spec that would be reported pays for it.
        let extra = OnceCell::new();
        let may_add = |e: &ArchElement| {
            let extra = extra.get_or_init(|| {
                if self.lost {
                    return None;
                }
                self.index.extra_elements(view, parent.clone(), &tree.root, self.scope)
            });
            extra.as_ref().is_none_or(|extra| extra.contains(e))
        };
        for locator in &view.locators {
            let e = located(&locator.value, &self.module.name);
            if let Some(message) = locator_gap(tree, &e, may_add) {
                out.push(path, "OD310", locator.pos, message);
            }
        }
    }

    /// Whether a dependency outside the index may add a view to the tree under `root`.
    fn may_extend(&self, root: &str) -> bool {
        self.partial && self.index.views.definers(root).any(|m| m != self.mi)
    }

    /// Whether a dependency outside the index may define template `name` by loading a module that
    /// does. It cannot load one that depends on this module, as Odoo leaves a circular `depends`
    /// out, but such a module auto-installs with this one when the database holds the triggers the
    /// index lacks.
    fn may_load_template(&self, name: &str) -> bool {
        let doubted = LazyCell::new(|| self.index.install_scope(self.mi, self.series, true));
        self.partial && self.index.qweb_definers(name).any(|m| self.may_bring(m, &doubted))
    }

    /// Whether the module named `owner` is in scope, may come with a dependency outside the index,
    /// or is not indexed, so that nothing tells it apart from one that does.
    fn brought(&self, owner: &str) -> bool {
        let doubted = LazyCell::new(|| self.index.install_scope(self.mi, self.series, true));
        let mi = self.index.by_name.get(owner);
        mi.is_none_or(|&m| self.scope.sees(m) || self.may_bring(m, &doubted))
    }

    /// Whether a dependency outside the index may bring module `m`, given the install scope that
    /// doubts what the index lacks: by loading it, unless it depends on this module, or by
    /// auto-installing it.
    fn may_bring(&self, m: usize, doubted: &LazyCell<Scope, impl FnOnce() -> Scope>) -> bool {
        !self.index.reaches(m, self.mi) || doubted.sees(m)
    }

    /// The tree of views `id` belongs to, or None when the elements of some view on the way to its
    /// root are unknown.
    fn view_tree<'t>(&self, id: String, trees: &'t mut FxHashMap<String, ViewTree<'m>>) -> Option<&'t ViewTree<'m>> {
        let root = self.index.views.root(id)?;
        let tree = trees
            .entry(root.clone())
            .or_insert_with(|| self.index.views.tree(root, self.index.modules, |m| self.scope.sees(m)));
        Some(tree)
    }

    /// Odoo validates modifiers on every view but a QWeb one. The gate comes first so that a series
    /// without them, whose attributes mean something else, parses nothing.
    fn modifiers(
        &self,
        out: &mut Out<'m>,
        path: &'m Path,
        model: &str,
        view: &ViewFact,
        trees: &mut FxHashMap<String, ViewTree<'m>>,
    ) {
        if !rule("OD315").applies_to(self.series) {
            return;
        }
        let Some(kind) = self.arch_kind(view) else { return };
        out.diags.extend(view.separators.iter().map(|d| (path, d.clone())));
        for m in &view.modifiers {
            let Some(text) = self.parsed_text(m, view, trees) else {
                continue;
            };
            match modifier::names(&text, &m.arch_ids) {
                Ok(names) => {
                    for name in &names {
                        let Some(name) = self.modifier_name(model, view, kind, m, name) else {
                            continue;
                        };
                        if let Some((code, message)) = self.modifier_finding(&name, trees) {
                            out.push(path, code, m.value.pos, message);
                        }
                    }
                }
                Err(why) => out.push(
                    path,
                    "OD315",
                    m.value.pos,
                    format!("invalid {} expression: {why}", m.attr),
                ),
            }
        }
    }

    /// The text Odoo parses for `m`, None when it takes the value unparsed or the tree cannot tell
    /// what an `add` joins. A constant `add` stays one only alone, and a blank one fails only
    /// alone: after a value it reads `( )`. A glued `add` reads with the value it joins.
    fn parsed_text<'a>(
        &self,
        m: &'a ArchModifier,
        view: &ViewFact,
        trees: &mut FxHashMap<String, ViewTree<'m>>,
    ) -> Option<Cow<'a, str>> {
        let value = m.value.value.as_str();
        if let Some(glue) = &m.glue {
            let text = match self.joined(m, view, trees) {
                Joined::Alone => Cow::Borrowed(value),
                Joined::Valued(Some(held)) => Cow::Owned(modifier::join(&held, value, Some(glue))),
                Joined::Valued(None) | Joined::Unknown => return None,
            };
            return (!modifier::constant(&text)).then_some(text);
        }
        let read = if modifier::constant(value) {
            matches!(self.joined(m, view, trees), Joined::Valued(_))
        } else if m.added && value.trim().is_empty() {
            matches!(self.joined(m, view, trees), Joined::Alone)
        } else {
            true
        };
        read.then_some(Cow::Borrowed(value))
    }

    /// What an `add` joins, as far as the tree shows. A spec that may empty the modifier on an
    /// element the `add` may locate, in a view `may_meet` accepts, leaves a held value unknown,
    /// whichever of the element's names it uses. A name of `unsure_names` may locate an element the
    /// tree does not show, so an `add` by one is unknown and a spec by one may reach any element.
    fn joined(&self, m: &ArchModifier, view: &ViewFact, trees: &mut FxHashMap<String, ViewTree<'m>>) -> Joined {
        let parent = view.inherit.as_deref().map(|p| full_id(&self.module.name, p));
        let (Some(joins), Some(tree)) = (&m.joins, parent.and_then(|p| self.view_tree(p, trees))) else {
            return Joined::Unknown;
        };
        let joins = located(joins, &self.module.name);
        if tree.unsure(&joins) {
            return Joined::Unknown;
        }
        let matches: Vec<_> = tree.valued.iter().filter(|v| v.elements.contains(&joins)).collect();
        let held: Vec<&str> = matches
            .iter()
            .filter_map(|v| v.attrs.iter().find(|(attr, _)| *attr == m.attr))
            .map(|(_, value)| value.as_str())
            .collect();
        let emptied = self.may_clear(m.attr, &matches, view, tree);
        match held.first() {
            _ if matches.is_empty() => Joined::Unknown,
            None => Joined::Alone,
            Some(_) if emptied || held.len() < matches.len() => Joined::Unknown,
            Some(first) => Joined::Valued(held.iter().all(|v| v == first).then(|| (*first).to_owned())),
        }
    }

    /// Whether a spec Odoo may apply with `view` may empty `attr` on one of `matches`, the elements
    /// an `add` of `view` may locate. The tree holds no record without an id, so the specs of such
    /// a `view` are read here. Those of another such record never count: while modules load, Odoo
    /// combines one only as it writes it (18.0 `odoo/addons/base/models/ir_ui_view.py:685-694`).
    fn may_clear(&self, attr: &str, matches: &[&ArchValued], view: &ViewFact, tree: &ViewTree) -> bool {
        let unnamed = view.id.is_none().then_some(&view.emptied).into_iter().flatten();
        let mut own = unnamed.map(|e| located_spec(e, &self.module.name));
        let order = self.order(view);
        let installs = LazyCell::new(|| self.index.may_install(self.mi, self.series));
        let installed = |mi| self.partial || installs.sees(mi);
        own.any(|e| tree.reaches(&e, attr, matches))
            || tree.may_empty(attr, matches, |e| self.may_meet(e, view, &order, installed))
    }

    /// Whether Odoo may apply the spec `e` to the arch it validates as it writes `view`. Each view
    /// is validated as its record loads, with the views loaded by then (18.0
    /// `odoo/addons/base/models/ir_ui_view.py:367,382`; 20.0 `:456,503`), so one loading later
    /// never saves it, while one loading first counts whatever its priority: a spec applied after
    /// the `add` deletes the joined value. `installed` tells whether a database that installs this
    /// module alone may hold another one.
    fn may_meet(&self, e: &EmptiedAt, view: &ViewFact, order: &Order, installed: impl Fn(usize) -> bool) -> bool {
        let own = e.module == self.mi;
        if own && !order.reached(e.order) {
            return false;
        }
        let written = view.id.as_deref().or(view.inherit.as_deref());
        let written = written.map(|id| full_id(&self.module.name, id));
        written.is_none_or(|id| self.index.views.combines(&e.view, &id, self.index.modules))
            && (own || (!self.index.loads_after(e.module, self.mi) && installed(e.module)))
    }

    /// Where the views of a tree load against the record of `view`.
    fn order(&self, view: &ViewFact) -> Order<'_, 'm> {
        let id = view.id.as_deref().map(|id| full_id(&self.module.name, id));
        Order {
            index: self.index,
            mi: self.mi,
            here: id.and_then(|id| self.index.views.place(&id, view)),
        }
    }

    /// Resolves a name to the field it reads, unless that field is out of the scan's reach. Each
    /// `parent.` leaves a subview; Odoo ignores what leaves the outermost one.
    fn modifier_name<'a>(
        &self,
        model: &'a str,
        view: &'a ViewFact,
        kind: &'a str,
        m: &'a ArchModifier,
        name: &'a str,
    ) -> Option<ModifierName<'a>> {
        let located = view.inherit.is_some();
        self.arch_model(model, &m.path, located)?;
        let mut steps: Vec<String> = subview_steps(&m.path).cloned().collect();
        let mut field = name;
        while let Some(rest) = field.strip_prefix("parent.") {
            steps.pop()?;
            field = rest;
        }
        let owner = self.arch_model(model, &steps, located)?;
        let active = ACTIVE_NAMES.contains(&field) && self.series.is_some_and(|s| s < ACTIVE_NAMES_UNTIL);
        let whole = self.sees_whole_model(&owner) && !self.lost_extends(view);
        (field != "id" && !active && whole).then_some(ModifierName {
            model,
            view,
            kind,
            attr: m.attr,
            name,
            owner,
            field,
            level: steps,
            arch_subviews: &m.subviews,
            locator: beside_locator(&m.path),
            landing: (field == name).then(|| landing_locator(&m.path)).flatten(),
            spec: m.spec,
        })
    }

    /// Whether an unread data file in scope may extend the tree `view` joins: one of a dependency
    /// loads before the module, so it reaches only a tree whose root another module defines. Odoo
    /// combines a primary view with the root's extensions too (18.0
    /// `odoo/addons/base/models/ir_ui_view.py:937-959`; 20.0 `:1067-1110`).
    fn lost_extends(&self, view: &ViewFact) -> bool {
        let Some(parent) = view.inherit.as_deref().filter(|_| self.lost) else {
            return false;
        };
        let root = self.index.views.root(full_id(&self.module.name, parent));
        root.is_none_or(|root| self.index.views.definers(&root).any(|m| m != self.mi))
    }

    /// A field outside `depends` stays silent: an `auto_install` module may bring it wherever the
    /// view is installed. One the owner may lack is no proof the element is on the owner, so OD317
    /// asks of it what OD316 asks of a field the owner surely lacks.
    fn modifier_finding(
        &self,
        n: &ModifierName,
        trees: &mut FxHashMap<String, ViewTree<'m>>,
    ) -> Option<(&'static str, String)> {
        match self.index.field(&n.owner, n.field, self.scope) {
            Ok(Some(info)) if info.unsure && self.anchored_in_subview(n, trees) != Some(false) => None,
            Ok(_) => self.absent_field(n, trees).map(|message| ("OD317", message)),
            Err(None) => self.unknown_name(n, trees).map(|message| ("OD316", message)),
            Err(Some(_)) => None,
        }
    }

    /// Only a dotted name after `parent.` gets here with a dot, and Odoo refuses those whatever the
    /// path would reach.
    fn unknown_name(&self, n: &ModifierName, trees: &mut FxHashMap<String, ViewTree<'m>>) -> Option<String> {
        if self.anchored_in_subview(n, trees)? {
            return None;
        }
        let why = if n.field.contains('.') {
            "Odoo refuses a composed field".to_owned()
        } else {
            format!("{} has no field '{}'", n.owner, n.field)
        };
        Some(format!("{} names '{}': {why}", n.attr, n.name))
    }

    /// Whether an extension's element may have landed in a subview of the tree, where the name
    /// would be a field of the comodel: a spec on a plain element can match inside one. A field
    /// spec takes the first match under the steps before it, the subview of a field another spec
    /// placed beside it included, so a subview there on a model with the locator leaves the owner
    /// unknown too. None when the tree is unknown.
    fn anchored_in_subview(&self, n: &ModifierName, trees: &mut FxHashMap<String, ViewTree<'m>>) -> Option<bool> {
        let Some(parent) = n.view.inherit.as_deref() else {
            return Some(false);
        };
        let tree = self.view_tree(full_id(&self.module.name, parent), trees)?;
        let (under, locator) = n.locator.unwrap_or((&[], n.field));
        let has = |comodel: String| [locator, n.field].iter().any(|name| self.may_have(&comodel, name));
        // A subview behind a field spec that may match elsewhere is on an unknown model.
        let may_have = |subview: &ArchSubview| {
            self.locator_may_land(n.model, tree, &subview.path) || self.subview_model(n.model, subview).is_none_or(has)
        };
        let beside = |subview: &&ArchSubview| {
            n.locator.is_none_or(|(under, locator)| {
                outside(subview, under, locator) && !opens_beside(n, subview, under, locator)
            })
        };
        let on_model = |subview: &&ArchSubview| !self.off_model(n.model, subview);
        Some(
            subviews_under(tree, under)
                .filter(on_model)
                .filter(beside)
                .any(may_have),
        )
    }

    /// Whether the spec subview at `path` may sit in another field than the one its path resolves:
    /// a field spec takes the first match under the steps before it, so the comodel is then
    /// unknown. It may when the tree is unknown.
    fn unsure_spec_subview(
        &self,
        model: &str,
        view: &ViewFact,
        path: &[String],
        trees: &mut FxHashMap<String, ViewTree<'m>>,
    ) -> bool {
        let Some(parent) = view.inherit.as_deref().filter(|_| spec_locator(path).is_some()) else {
            return false;
        };
        let tree = self.view_tree(full_id(&self.module.name, parent), trees);
        tree.is_none_or(|tree| self.locator_may_land(model, tree, path))
    }

    /// Whether the field a spec locates to open the subview at `path` may match in a subview of
    /// `tree` under the steps before it rather than where `path` resolves it. Those subviews are
    /// read by their own path, so a locator of theirs counts no further.
    fn locator_may_land(&self, model: &str, tree: &ViewTree, path: &[String]) -> bool {
        let Some((under, locator)) = spec_locator(path) else {
            return false;
        };
        subviews_under(tree, under).any(|subview| self.may_land_in(model, subview, under, locator))
    }

    /// Whether the first field named `locator` under the steps `under` may sit in `subview`: one
    /// outside every field of that name, on a model that may have it.
    fn may_land_in(&self, model: &str, subview: &ArchSubview, under: &[String], locator: &str) -> bool {
        let may_have = |comodel: String| self.may_have(&comodel, locator);
        outside(subview, under, locator)
            && !self.off_model(model, subview)
            && self.subview_model(model, subview).is_none_or(may_have)
    }

    /// Whether `subview` is put beside one an xpath locates at a field another subview holds,
    /// which its path then lacks: a step of it is a field the model there surely lacks. The located
    /// subview counts at its own path, the real one unless an xpath through a nested field's
    /// subview recorded it (task 3870), when dropping this one may report. A subview the content
    /// nests has no other record, so it stays, as does one past an unknown step, a model the scan
    /// may not fully see or a comodel it cannot resolve. A top-level xpath puts no locator in it.
    fn off_model(&self, model: &str, subview: &ArchSubview) -> bool {
        if !subview.beside_located || subview.path.iter().any(|s| s == UNKNOWN_CONTEXT) {
            return false;
        }
        let mut model = model.to_owned();
        for step in &subview.path {
            if !self.may_have(&model, step) {
                return true;
            }
            match self.index.path_comodel(&model, step, self.scope) {
                Some(comodel) => model = comodel,
                None => return false,
            }
        }
        false
    }

    /// Whether `field` may exist on `model`, even if only outside `depends` or the scan's reach. An
    /// unread data file may add only a field named `x_`.
    fn may_have(&self, model: &str, field: &str) -> bool {
        let lost = field.starts_with(CUSTOM_FIELD_START) && self.lost_reaches(model);
        lost || !self.sees_all_fields(model) || !matches!(self.index.field(model, field, self.scope), Err(None))
    }

    /// Before saas~17.3 Odoo refuses a modifier on a field the view lacks. Any element of the tree
    /// counts, in a module outside the scope too, since the check cannot tell what is installed. A
    /// replace or `<attribute>` spec that takes a field away counts only from a module in scope.
    /// Nor is a name reported that `Index::extra_elements` says may come from a view below the root
    /// whose arch the scan does not read, or from a stray with the views below it.
    fn absent_field(&self, n: &ModifierName, trees: &mut FxHashMap<String, ViewTree<'m>>) -> Option<String> {
        if !rule("OD317").applies_to(self.series) || !VIEW_FIELD_KINDS.contains(&n.kind) {
            return None;
        }
        let start = full_id(&self.module.name, n.view.inherit.as_deref().or(n.view.id.as_deref())?);
        let tree = self.view_tree(start.clone(), trees)?;
        let elements = ["field", "groupby"].map(|tag| ArchElement {
            tag: tag.to_owned(),
            attr: "name".to_owned(),
            value: n.field.to_owned(),
        });
        let shown = elements
            .iter()
            .any(|e| tree.visible.contains(e) || tree.hidden.contains_key(e));
        let order = self.order(n.view);
        if shown || takes_attribute_field(tree, n, &order) || self.landing_calendar_loads(tree, n, &order) {
            return None;
        }
        // Walking every stray of the index costs, so only a name otherwise reported pays for it.
        let extra = self
            .index
            .extra_elements(n.view, start, &tree.root, &self.index.every_module())?;
        let added = elements.iter().any(|e| extra.contains(e));
        (!added).then(|| format!("{} reads field '{}', which the view does not show", n.attr, n.field))
    }

    /// Whether a calendar the located field may sit in, under the steps before the locator rather
    /// than where the path resolves it, loads the name. Odoo puts the element at the first match in
    /// document order (18.0 `odoo/tools/template_inheritance.py:94-100`) and checks it on that
    /// subview's names, so any such calendar in the arch when the spec applies may be the one.
    fn landing_calendar_loads(&self, tree: &ViewTree, n: &ModifierName, order: &Order) -> bool {
        let Some((under, locator)) = n.landing else {
            return false;
        };
        let lands = |s: &ArchSubview| s.tag == ATTRIBUTE_SUBVIEW && self.may_land_in(n.model, s, under, locator);
        subviews_under(tree, under).filter(|s| lands(s)).any(|s| {
            let level: Vec<String> = subview_steps(&s.path).cloned().collect();
            let added = added_to_calendar(tree, &level, n.field);
            remaining(tree, &level, order).into_iter().any(|at| {
                std::ptr::eq(at.subview, s)
                    && in_arch_before(n, at, order)
                    && (added || loads_kept(tree, s, n.field, |o| order.first(at, o)))
            })
        })
    }

    fn qweb_calls(&self, out: &mut Out<'m>, path: &'m Path, view: &ViewFact) {
        if !qweb_view(self.index, self.mi, self.module, view) {
            return;
        }
        for call in &view.calls {
            self.qweb_call(out, path, call);
        }
    }

    fn qweb_call(&self, out: &mut Out<'m>, path: &'m Path, name: &Spanned<String>) {
        if let Some(message) = self.qweb_gap(name) {
            out.push(path, "OD311", name.pos, message);
        }
    }

    /// Why a server render fails to find its target `name`, unless a view answers to it once the
    /// install is done: Odoo resolves the target at render, so a view of an auto-installed module
    /// counts.
    fn qweb_gap(&self, name: &Spanned<String>) -> Option<String> {
        // A module outside the index, such as an Enterprise one, may define the target.
        let owner = name.value.split_once('.').map(|(m, _)| m);
        if self.partial && !owner.is_some_and(|m| self.index.by_name.contains_key(m)) {
            return None;
        }
        Some(match self.index.qweb_status(&name.value, self.installs) {
            Status::Visible => return None,
            Status::Hidden(_) if self.may_load_template(&name.value) => return None,
            Status::Hidden(m) => format!(
                "template '{}' comes from module {m}, which is not in depends",
                name.value
            ),
            // A key without a module prefix may be in any lost file, and one with a prefix in an
            // unread file of that module, in scope or, on a partial scan, brought by a dependency
            // outside the index.
            Status::Missing if owner.map_or(self.lost, |m| self.open_owner(m) && self.brought(m)) => return None,
            Status::Missing => format!("no indexed module defines template '{}'", name.value),
        })
    }

    /// The dotted path of an arch field without its locators, or None when one of them is not on
    /// `model`, or may not be: such a locator matched, or may have, inside a subview we cannot see.
    /// `located` says a spec places the element, as in a view that extends another, so the same
    /// goes for a step that is no locator: an xpath may have found that field there too.
    fn arch_path(&self, model: &str, segments: &[String], located: bool) -> Option<String> {
        let mut steps: Vec<&str> = vec![];
        for segment in segments {
            match segment.strip_prefix(LOCATOR) {
                Some(locator) => {
                    let probe = steps.iter().copied().chain([locator]).collect::<Vec<_>>().join(".");
                    self.index.resolve_path(model, &probe, self.scope).ok()?;
                    if self.index.unsure_path(model, &probe, self.scope) {
                        return None;
                    }
                }
                None => steps.push(segment),
            }
        }
        let joined = steps.join(".");
        let unsure = located && !joined.is_empty() && self.index.unsure_path(model, &joined, self.scope);
        (!unsure).then_some(joined)
    }

    fn record(&self, out: &mut Out<'m>, path: &'m Path, record: &RecordFact) {
        // A dependency outside the index may add the model or the field.
        if self.partial {
            return;
        }
        if !matches!(
            self.index
                .model_status(&record.model.value, self.scope, Some((self.mi, None))),
            Status::Visible
        ) {
            self.data_model_ref(out, path, &record.model);
            return;
        }
        if self.lost_reaches(&record.model.value) || self.index.unread_class(&record.model.value, self.scope) {
            return;
        }
        for field in record
            .fields
            .iter()
            .filter(|f| !popped_value(record, &f.value, self.series))
        {
            self.record_field(out, path, &record.model.value, field);
        }
        self.nested_columns(out, path, record);
    }

    /// OD309 for the steps of the columns past the first, which `RecordFact::fields` holds, once a
    /// field.
    fn nested_columns(&self, out: &mut Out<'m>, path: &'m Path, record: &RecordFact) {
        let mut told = FxHashSet::default();
        for column in &record.nested {
            let Some((model, step, refused)) = self.refused_step(&record.model.value, column) else {
                continue;
            };
            if !told.insert((model.clone(), step)) {
                continue;
            }
            let Some(ftype) = refused else {
                let value = step.to_owned();
                self.record_field(out, path, &model, &Spanned { value, pos: column.pos });
                continue;
            };
            let what = format!("column '{}' sets a field through", column.column);
            let message = format!("{what} {model}.{step}, a {ftype}, which Odoo's import refuses");
            out.push(path, "OD309", column.pos, message);
        }
    }

    /// The step past the first where Odoo's import refuses a column, with its model: a field the
    /// model lacks or, with its type, one that takes no subfield. The import looks a step up once a
    /// row fills a cell two steps above it (18.0 `odoo/models.py:1489,1552-1556`, 20.0
    /// `odoo/orm/models.py:1159,1224-1228`), and ignores what follows a field not relational.
    fn refused_step<'c>(&self, model: &str, column: &'c NestedColumn) -> Option<(String, &'c String, Option<&'m str>)> {
        let mut model = model.to_owned();
        let last = column.path.len() - 1;
        for (i, step) in column.path.iter().enumerate().take(column.filled + 2) {
            let Ok(info) = self.index.field(&model, step, self.scope) else {
                let taken = i == 0 || self.takes_dotted(&model, step, i <= column.filled);
                return (!taken).then_some((model, step, None));
            };
            let info = info.filter(|f| i < last && !f.unsure && RELATIONAL_TYPES.contains(&f.ftype))?;
            if i < column.filled && info.ftype != "One2many" {
                return Some((model, step, Some(info.ftype)));
            }
            model = info.comodel.filter(|m| self.sees_whole_model(m))?;
        }
        None
    }

    /// Whether the import takes a step with a dot: one that names a property, or one under which no
    /// row creates a record, as the check of the names leaves a dotted one out.
    fn takes_dotted(&self, model: &str, step: &str, filled: bool) -> bool {
        let Some((name, _)) = step.split_once('.') else {
            return false;
        };
        let property = || matches!(self.index.field(model, name, self.scope), Ok(Some(f)) if f.ftype == "Properties");
        self.series.is_none_or(|s| s >= PROPERTY_COLUMNS) && (!filled || property())
    }

    /// OD309 for one field a record of `model` sets. A field only outside the scope that comes
    /// from a parent no class introduces is unknown, as in `Index::step`: that parent's introducer
    /// outside the scan may give it too.
    fn record_field(&self, out: &mut Out<'m>, path: &'m Path, model: &str, field: &Spanned<String>) {
        let fname = field_name(model, &field.value, self.series);
        match self.index.field(model, fname, self.scope) {
            Ok(_) => {}
            Err(Some(_)) if self.index.unintroduced_parent_defines(model, fname, self.scope) => {}
            Err(None) => out.push(path, "OD309", field.pos, format!("{model} has no field '{fname}'")),
            Err(Some(m)) => {
                let clause = self.field_clause(model, fname, m);
                out.push(path, "OD309", field.pos, format!("field '{fname}' of {model} {clause}"));
            }
        }
    }
}

/// Whether a write of an x2many such as `view_ids` surely drops the rows before it on `series`: an
/// unknown one may run below `FALSE_CLEARS`.
fn surely_clears(clear: RowsClear, series: Option<Series>) -> bool {
    match clear {
        RowsClear::Listed => true,
        RowsClear::Falsy => series.is_some_and(|s| s >= FALSE_CLEARS),
        RowsClear::Kept | RowsClear::Maybe => false,
    }
}

/// Whether a write of `view_ids` may drop the rows before it on `series`: an unknown one may run
/// from `FALSE_CLEARS`.
fn may_clear(clear: RowsClear, series: Option<Series>) -> bool {
    match clear {
        RowsClear::Listed | RowsClear::Maybe => true,
        RowsClear::Falsy => series.is_none_or(|s| s >= FALSE_CLEARS),
        RowsClear::Kept => false,
    }
}

/// OD310's message for a spec on `tree` locating `e`, None when it finds it. `may_add` says a view
/// in scope outside the tree the scan read may add an element; one only a module outside `depends`
/// adds is reported anyway, since the element is known to come from there.
fn locator_gap(tree: &ViewTree, e: &ArchElement, may_add: impl FnOnce(&ArchElement) -> bool) -> Option<String> {
    if tree.visible.contains(e) {
        return None;
    }
    let element = format!("<{} {}=\"{}\">", e.tag, e.attr, e.value);
    match tree.hidden.get(e) {
        Some(m) => Some(format!("{element} is added by module {m}, which is not in depends")),
        None if may_add(e) => None,
        None => Some(format!(
            "no {element} in view {} or the views that extend it",
            tree.root
        )),
    }
}

/// Where a model or field that only module `m` outside the scope defines comes from. One that loads
/// after this module (`later`, see `Index::follows`) is none `depends` can add: it would make a cycle.
fn source_clause(m: &str, later: bool) -> String {
    if later {
        format!("comes from module {m}, which depends on this module and so loads after it")
    } else {
        format!("comes from module {m}, which is not in depends")
    }
}

/// OD519's position and message for what `import` lacks.
fn unresolved_import(import: &AddonImport, fault: &Fault) -> (Pos, String) {
    match fault {
        Fault::Missing => (
            import.pos,
            format!("no file of module {} provides '{}'", import.addon, import.text),
        ),
        Fault::Undefined(name) => (name.pos, format!("'{}' does not define '{}'", import.text, name.value)),
    }
}

/// The finding on a registry key of `status`, `what` naming the kind of key, or none when the scope
/// registers it.
fn registry_message(what: &str, name: &str, status: Status) -> Option<String> {
    match status {
        Status::Visible => None,
        Status::Hidden(m) => Some(format!(
            "{what} '{name}' comes from module {m}, which is not in depends"
        )),
        Status::Missing => Some(format!("no indexed bundle registers {what} '{name}'")),
    }
}

/// Whether `name` is the `value` that `create` and `write` of `ir.property` pop into the column of
/// the property's type through 17.0, where the XML loader sends a record. An import refuses the
/// column before `create`, and `ir.property` in the index of an unknown series means a base that
/// pops it. A name with a language stays apart: nothing pops `value@fr`.
fn popped_value(record: &RecordFact, name: &str, series: Option<Series>) -> bool {
    !record.csv && record.model.value == "ir.property" && name == "value" && series.is_none_or(|s| s < IR_PROPERTY_GONE)
}

/// The field of `model` a data file's `name` sets. `name@fr` is `name` where the loader leaves it
/// to the load of a language's terms, and an unknown series may be one of those, so reporting it
/// there could be false. `ir.property` is gone before the first of them, so on an unknown series
/// its names stay whole.
fn field_name<'n>(model: &str, name: &'n str, series: Option<Series>) -> &'n str {
    let cut = series.map_or(model != "ir.property", |s| s >= DATA_TRANSLATIONS);
    match name.split_once('@') {
        Some((field, _)) if cut => field,
        _ => name,
    }
}

/// The x2many fields of an arch position, without the locators a spec leaves in it.
fn subview_steps(path: &[String]) -> impl Iterator<Item = &String> {
    path.iter().filter(|s| !s.starts_with(LOCATOR))
}

/// Whether the subview the name lands on loads that field itself. Odoo checks each subview apart
/// (18.0 `odoo/addons/base/models/ir_ui_view.py:1614-1621`), so this counts only on its own level. The
/// subview the arch shows there decides, or for a calendar an xpath only names, the calendars of the
/// tree. A spec that reaches in unnamed may land in any subview of the level, so all must load it.
/// A calendar also loads what the tree's specs add to a calendar of the level, or to one they name
/// by tag alone or by an xpath whose place is unknown, which may be at any level. An attribute a
/// spec at the level overwrites no longer loads its old field in a calendar loading before the
/// spec. A calendar only an xpath names, with none left at the level, lies elsewhere, as under a
/// field the xpath skips, so it stays silent.
fn takes_attribute_field(tree: &ViewTree, n: &ModifierName, order: &Order) -> bool {
    let at_level = |s: &&ArchSubview| subview_steps(&s.path).eq(&n.level);
    let added = added_to_calendar(tree, &n.level, n.field);
    let loads = |s: &ArchSubview, at: Option<&SubviewAt>| {
        let applies = |o: &SubviewAt| at.is_some_and(|at| order.first(at, o));
        loads_kept(tree, s, n.field, applies) || s.tag == ATTRIBUTE_SUBVIEW && added
    };
    let subviews = remaining(tree, &n.level, order);
    match n.arch_subviews.iter().rev().find(at_level) {
        Some(shown) if shown.tag == ATTRIBUTE_SUBVIEW && shown.attribute_fields.is_empty() => {
            let mut calendars = subviews
                .into_iter()
                .filter(|s| s.subview.tag == ATTRIBUTE_SUBVIEW)
                .peekable();
            calendars.peek().is_none() || calendars.any(|s| loads(s.subview, Some(s)))
        }
        Some(shown) => loads(shown, order.own(shown).as_ref()),
        None => !subviews.is_empty() && subviews.into_iter().all(|s| loads(s.subview, Some(s))),
    }
}

/// Whether a spec of the tree adds `field` to a calendar at `level`, or to one whose place is
/// unknown. A name a later spec may overwrite still counts, which errs on the side of silence.
fn added_to_calendar(tree: &ViewTree, level: &[String], field: &str) -> bool {
    let unplaced = |s: &ArchSubview| s.path.iter().any(|segment| segment == UNKNOWN_CONTEXT);
    let placed = |s: &&&ArchSubview| subview_steps(&s.path).eq(level) || unplaced(s);
    let mut specs = tree.extended.iter().filter(placed);
    specs.any(|s| s.attribute_fields.iter().any(|(name, _)| name == field))
}

/// Where the views of a tree load against the modifier's: `mi` is its module and `here` its record,
/// None when that has no id.
struct Order<'a, 'm> {
    index: &'a Index<'m>,
    mi: usize,
    here: Option<(usize, usize, usize)>,
}

impl Order<'_, '_> {
    /// Whether `a` loads ahead of `b`, by the place of its spec within one record.
    fn first(&self, a: &SubviewAt, b: &SubviewAt) -> bool {
        match (a.module == b.module, a.order == b.order) {
            (true, true) => a.subview.spec < b.subview.spec,
            (true, false) => a.order < b.order,
            (false, _) => self.index.loads_before(a.module, b.module),
        }
    }

    /// Whether the record of `s` loads ahead of the modifier's.
    fn earlier(&self, s: &SubviewAt) -> bool {
        if s.module == self.mi {
            self.here.is_some_and(|here| s.order < here)
        } else {
            self.index.loads_before(s.module, self.mi)
        }
    }

    /// Whether the record of `s` loads after the modifier's.
    fn later(&self, s: &SubviewAt) -> bool {
        if s.module == self.mi {
            self.here.is_some_and(|here| s.order > here)
        } else {
            self.index.loads_before(self.mi, s.module)
        }
    }

    /// Whether a record of the modifier's module at `place` may have loaded once the modifier's
    /// has, as the modifier's own or an earlier one. True when the place of either is unknown.
    fn reached(&self, place: Option<(usize, usize, usize)>) -> bool {
        place.zip(self.here).is_none_or(|(place, here)| place <= here)
    }

    /// The modifier's own `subview`, at the place of its record.
    fn own<'s>(&self, subview: &'s ArchSubview) -> Option<SubviewAt<'s>> {
        let order = self.here?;
        Some(SubviewAt {
            subview,
            module: self.mi,
            order,
        })
    }
}

/// Whether `subview` loads `field` from a filter, or from an attribute no overwrite in scope at its
/// level sets among those `applies` accepts: one loading after the subview's view reaches it,
/// before or after the modifier, as Odoo checks the whole tree again on each install.
fn loads_kept(tree: &ViewTree, subview: &ArchSubview, field: &str, applies: impl Fn(&SubviewAt) -> bool) -> bool {
    let level = |o: &&SubviewAt| subview_steps(&o.subview.path).eq(subview_steps(&subview.path));
    let reaching = tree.overwrites.iter().filter(level).filter(|o| applies(o));
    let overwritten: Vec<&str> = reaching.flat_map(|o| o.subview.overwrites.iter().copied()).collect();
    let kept = |attr: &Option<&str>| attr.is_none_or(|attr| !overwritten.contains(&attr));
    subview
        .attribute_fields
        .iter()
        .any(|(name, attr)| name == field && kept(attr))
}

/// The subviews of the tree at `level` when the modifier's view loads. Odoo drops the one an outer
/// `replace` names by its tag there (18.0 `odoo/tools/template_inheritance.py:159`, 20.0 `:160`),
/// so of that tag only the subviews such a replace puts in its place stay. Only a replace `earlier`
/// accepts counts, and what one loading `later` puts in place is not there yet.
fn remaining<'a, 't>(tree: &'a ViewTree<'t>, level: &[String], order: &Order) -> Vec<&'a SubviewAt<'t>> {
    let at_level = |s: &ArchSubview| subview_steps(&s.path).eq(level);
    let replaced: Vec<&str> = tree
        .replaced
        .iter()
        .filter(|r| at_level(r.subview) && order.earlier(r))
        .map(|r| r.subview.tag.as_str())
        .collect();
    let kept = |s: &SubviewAt| {
        if s.subview.replacing {
            !order.later(s)
        } else {
            !replaced.contains(&s.subview.tag.as_str())
        }
    };
    tree.subviews
        .iter()
        .filter(|s| at_level(s.subview) && kept(s))
        .collect()
}

/// The subviews below the steps `under`: deeper ones on those steps, and any placed by a locator
/// whose earlier steps lead to `under` or above. One at `under` exactly is where the path goes.
fn subviews_under<'t>(tree: &'t ViewTree, under: &[String]) -> impl Iterator<Item = &'t ArchSubview> {
    let under: Vec<&String> = subview_steps(under).collect();
    tree.subviews.iter().map(|s| s.subview).filter(move |subview| {
        let mut steps = subview_steps(&subview.path);
        let inside = under.iter().all(|u| steps.next() == Some(u)) && steps.next().is_some();
        inside || located_under(&subview.path, &under)
    })
}

/// Whether a locator in `path` may put the subview under the steps `under`: what follows the first
/// one lands anywhere under the steps before it, so those must lead to `under` or above it.
fn located_under(path: &[String], under: &[&String]) -> bool {
    let Some(at) = path.iter().position(|s| s.starts_with(LOCATOR)) else {
        return false;
    };
    at <= under.len() && path[..at].iter().zip(under).all(|(step, u)| step == *u)
}

/// Whether `subview` is one the modifier's own spec opens at the field it locates by `locator`
/// under `under`, beside that field or inside it. Odoo locates the field before it adds the spec's
/// content, so the match is never in there, but an earlier spec of the view applies first and may
/// move it (18.0 `odoo/tools/template_inheritance.py:148-156`).
fn opens_beside(n: &ModifierName, subview: &ArchSubview, under: &[String], locator: &str) -> bool {
    let located = subview.path.get(under.len()).and_then(|s| s.strip_prefix(LOCATOR));
    let own_spec = n.arch_subviews.iter().find_map(|s| s.spec);
    own_spec.is_some_and(|spec| subview.spec == Some(spec))
        && n.view.subviews.iter().any(|own| std::ptr::eq(own, subview))
        && subview.path.starts_with(under)
        && located == Some(locator)
}

/// Whether `subview` sits outside every field named `locator` past the steps of `under`, at any
/// depth. Such a field comes before what it holds, so a spec's first match is never inside it.
fn outside(subview: &ArchSubview, under: &[String], locator: &str) -> bool {
    let depth = subview_steps(under).count();
    subview_steps(&subview.path).skip(depth).all(|step| step != locator)
}

/// Whether the subview `at` is in the arch when the modifier's spec locates its field: Odoo locates
/// it before adding the spec's content, and applies the rest of the spec, a later spec of the view
/// and a view loading after the modifier's only afterwards.
fn in_arch_before(n: &ModifierName, at: &SubviewAt, order: &Order) -> bool {
    let own = n.view.subviews.iter().any(|own| std::ptr::eq(own, at.subview));
    !order.later(at) && !(own && at.subview.spec >= n.spec)
}

/// The field a spec locates to open the subview `path` runs through, with the steps before it. A
/// locator followed by another name is a field the spec adds beside it, whose subview reads that
/// field as any other.
fn spec_locator(path: &[String]) -> Option<(&[String], &str)> {
    path.windows(2).enumerate().find_map(|(at, pair)| {
        let locator = pair[0].strip_prefix(LOCATOR).filter(|locator| *locator == pair[1])?;
        Some((&path[..at], locator))
    })
}

/// The first field a spec locates in `path` with something placed against it, inside the field or
/// beside it, with the steps before it.
fn beside_locator(path: &[String]) -> Option<(&[String], &str)> {
    path.windows(2)
        .enumerate()
        .find_map(|(at, pair)| Some((&path[..at], pair[0].strip_prefix(LOCATOR)?)))
}

/// The field a spec locates as the last step of `path`, with the steps before it: the spec puts
/// what it holds beside that field or inside it, wherever the field matches.
fn landing_locator(path: &[String]) -> Option<(&[String], &str)> {
    let (last, under) = path.split_last()?;
    Some((under, last.strip_prefix(LOCATOR)?))
}

/// Fields of a record the XML loader fills itself (`odoo/tools/convert.py:472,476` on 20.0).
const LOADER_FILLS: [&str; 2] = ["sequence", "xmlid"];

/// Methods that may give a record the values its data does not, on the way to `INSERT`.
const CREATE_HOOKS: [&str; 7] = [
    "default_get",
    "create",
    "load",
    "_add_missing_default_values",
    "_prepare_create_values",
    "_load_records",
    "_load_records_create",
];

/// The first series whose ORM ignores `_defaults` (10.0; 9.0 to 9.saas~11 still read it).
const DEFAULTS_GONE: Series = Series { major: 10, minor: 0 };

/// Where the module may have made a record before its data asks for it.
struct Loaded {
    /// Where each of the module's own XML ids is first defined, as `first_defs` says.
    ids: FxHashMap<String, (usize, u32)>,
    /// The first `<function>` of the files the manifest loads, as (load rank, line).
    first_call: Option<(usize, u32)>,
}

impl Loaded {
    fn of(module: &Module) -> Self {
        let calls = module.data.iter().flat_map(|f| {
            let rank = f.rank.into_iter();
            rank.flat_map(|r| f.facts.functions.iter().map(move |c| (r, c.method.pos.line)))
        });
        Self {
            ids: first_defs(module),
            first_call: calls.min(),
        }
    }
}

/// What a create of a model must get from elsewhere than its fields.
#[derive(Default)]
struct Required<'m> {
    /// The required fields with a column and no default, sorted.
    fields: Vec<&'m str>,
    /// The `_inherits` parents Odoo creates for a record, with the field that names each.
    delegates: Vec<(&'m str, &'m str)>,
}

type RequiredFields<'m> = FxHashMap<&'m str, Rc<Required<'m>>>;

/// What gives the fields of a record, in `Ctx::required_gaps`.
#[derive(Clone)]
struct Given<'m> {
    write: &'m RecordWrite,
    /// The rank of its file, and its line.
    at: Option<(usize, u32)>,
    /// The model of the record, then each parent down to the one read.
    models: Vec<&'m str>,
}

/// A value for `.id` makes Odoo update that row (`odoo/models.py:5489` on 18.0).
fn database_id(field: &FieldWrite) -> bool {
    field.name == "id" || (field.name == ".id" && matches!(field.value, WrittenValue::Text(_)))
}

/// Whether `class` binds a create hook, in its body or through a plain base the scan reads.
fn fills_on_create(class: &ClassFact) -> bool {
    CREATE_HOOKS
        .iter()
        .any(|h| class.methods.iter().any(|m| m == h) || class.base_binds(h, &class.class_name))
}

/// Whether the `_defaults` of `class` may hold `name`. An expression may hold anything.
fn legacy_default(class: &ClassFact, name: &str) -> bool {
    class.attr("_defaults").is_some_and(|d| match &d.value {
        OptionValue::Dict(keys) => keys.iter().any(|(key, _)| key == name),
        _ => true,
    })
}

/// Whether a create leaves the column of `field` to the record, to fail on NOT NULL. Odoo computes a
/// `compute` or `related` field after the `INSERT` or with it, which only a run tells.
fn takes_no_default(field: &Field) -> bool {
    field.is("required", &OptionValue::Bool(true))
        && field.get("default") == Merged::Unset
        && field.get("compute") == Merged::Unset
        && field.get("related") == Merged::Unset
        && has_certain_column(field)
}

/// What an `add` joins: every element its spec may locate lacks the modifier, or each holds it,
/// with the value when they agree.
enum Joined {
    Alone,
    Valued(Option<String>),
    Unknown,
}

/// `Ctx::edited_fields`, read once a field needs it.
type Edited<'m> = OnceCell<FxHashSet<(&'m str, String)>>;

/// What the registry makes of an attribute of a field, as far as literals tell.
#[derive(Clone, Copy, PartialEq)]
enum Merged<'m> {
    Unset,
    Known(&'m OptionValue),
    Unknown,
}

/// The first series whose Many2one setup gives an empty `ondelete` its default, and refuses a
/// required field's 'set null', only after `_inherits_check` (`saas~14.4`). The check can then meet
/// a delegating field with no `ondelete`, and has replaced its 'set null' before the refusal.
const LATE_MANY2ONE_SETUP: Series = Series { major: 14, minor: 4 };

/// The first series whose Many2one setup fills an empty `ondelete` before `_inherits_check` reads
/// it (`saas~12.2`).
const EARLY_ONDELETE_DEFAULT: Series = Series { major: 12, minor: 2 };

/// The first series that refuses ondelete 'restrict' on a Many2one to one of
/// `NO_RESTRICT_COMODELS` (`saas~13.1`).
const REFUSED_IR_RESTRICT: Series = Series { major: 13, minor: 1 };

/// The comodels Odoo keeps ondelete 'restrict' from, since uninstalling a module deletes their
/// records.
const NO_RESTRICT_COMODELS: [&str; 7] = [
    "ir.model",
    "ir.model.data",
    "ir.model.fields",
    "ir.model.fields.selection",
    "ir.model.relation",
    "ir.model.constraint",
    "ir.module.module",
];

/// The first series whose field setup no longer merges a definition with the field of a model
/// class in the registry (`saas~12.5`).
const SETUP_MAGIC: Series = Series { major: 12, minor: 5 };

/// The first series whose registry builds a field as the class of its last definition, dropping a
/// definition and every one before it unless that class is the definition's or derives from it
/// (`saas~14.4`, commit `1ca2c7e457a6`; 18.0 `odoo/fields.py:415`, `odoo/models.py:3687`).
/// Before, it walks back from the last definition while each one's class is the last one's or
/// derives from it.
const LAST_CLASS_MERGE: Series = Series { major: 14, minor: 4 };

/// The first series whose model metaclass adds the magic fields to the class that introduces a
/// model, rather than the setup of every model (`saas~14.4`).
const METACLASS_MAGIC: Series = Series { major: 14, minor: 4 };

/// The first series without the `__last_update` field (`saas~16.1`).
const NO_LAST_UPDATE: Series = Series { major: 16, minor: 1 };

/// The first series whose `BaseModel` defines `id` and `display_name` (`saas~18.1`).
const BASE_MAGIC: Series = Series { major: 18, minor: 1 };

/// The first series that refuses an `_inherits` field that is not required with ondelete 'cascade'
/// or 'restrict', and a `delegate=True` field no entry names (`saas~18.3`).
const REFUSED_DELEGATION: Series = Series { major: 18, minor: 3 };

/// The first series that builds no company domain for a `check_company` field of a model without
/// a company field, logging that it cannot (18.0 `odoo/fields.py:3177-3183`, 20.0
/// `odoo/orm/fields_relational.py:141-147`; `saas~17.4` builds it for every model).
const COMPANY_FIELD_DOMAIN: Series = Series { major: 18, minor: 0 };

/// The first series whose name search reads `_rec_names_search` (`saas~15.3`; 18.0
/// `odoo/models.py:1832`, 20.0 `odoo/orm/models.py:1530`). `saas~15.2` knows `_rec_name` alone.
const REC_NAMES_SEARCH: Series = Series { major: 15, minor: 3 };

/// The first series that moves the acceptance of `tracking` to `mail.track.mixin`, so an abstract
/// model loses it (`saas~19.3`, 20.0 `addons/mail/models/mail_track_mixin.py:39-41`; `saas~19.2`
/// still accepts it, as 18.0 does in `addons/mail/models/models.py:19-24`). No lower bound applies:
/// `mail` accepts it from `saas~13.4`, before OD219 starts.
const MIXIN_TRACKING: Series = Series { major: 19, minor: 3 };

/// The first series where no model reads `track_visibility` (`saas~18.1`; 18.0 still reads it in
/// `addons/mail/models/mail_thread.py:591,4473`), so only `tracking` tracks a field.
const VISIBILITY_UNREAD: Series = Series { major: 18, minor: 1 };

/// The keyword a definition asks to track the field with, and its value: `tracking` when it gives
/// both, the keyword that outlives `track_visibility`, so a field is reported at one place.
fn tracking_keyword(field: &FieldFact) -> Option<(&'static str, &Spanned<OptionValue>)> {
    ["tracking", "track_visibility"]
        .into_iter()
        .find_map(|key| field.option(key).map(|at| (key, at)))
}

/// The first series that keeps a hierarchy in `parent_path` (`saas~11.3`; 18.0
/// `odoo/models.py:3514-3519`, 20.0 `odoo/orm/models.py:2592-2597`). `saas~11.2` asks for
/// `parent_left` and `parent_right`.
const PARENT_PATH: Series = Series { major: 11, minor: 3 };

/// The first series whose `_auto_init` fills a `parent_path` column it adds, through
/// `_parent_name` (12.0, commit 2fc7657975c2; 20.0 `odoo/orm/models.py:2561-2584`). From
/// `saas~11.3` to `saas~11.5` the column starts empty.
const PARENT_PATH_FILLED: Series = Series { major: 12, minor: 0 };

/// The first series that creates a table with the stored columns of its model, `parent_path` among
/// them, so `_auto_init` fills nothing on a model the module introduces (`saas~13.3`, commit
/// 0727cacf5194, which `saas~13.4` and later carry as 3ecb6fdcb0ef; 20.0
/// `odoo/orm/models.py:2536-2546`). `saas~13.2` creates it with `id` alone.
const TABLE_WITH_COLUMNS: Series = Series { major: 13, minor: 3 };

/// The first series that warns of a repeated label as it reflects a model (`saas~11.2`; 18.0
/// `odoo/addons/base/models/ir_model.py:1224`, 20.0 `:1376`). `saas~11.1` says nothing.
const LABEL_WARNING: Series = Series { major: 11, minor: 2 };

/// An `_inherits` entry of a class: its module, the class, the parent model and the field.
type Entry<'m> = (usize, &'m ClassFact, &'m str, &'m Spanned<String>);

/// The models the classes of one model list in `_inherit`, for `Ctx::entry_before_in`.
struct Listed<'m> {
    parents: Vec<Parent<'m>>,
}

/// An entry of `_inherit`: the class listing it, its position, the parent model and the classes
/// that model merges.
struct Parent<'m> {
    class: &'m ClassFact,
    at: usize,
    model: &'m str,
    merges: Vec<(usize, &'m ClassFact)>,
}

impl<'m> Listed<'m> {
    /// The one entry whose parent merges `class`. None when no entry or several merge it, as for a
    /// class reached through two parents, or one of `base` under two, since every model merges it.
    fn through(&self, class: &ClassFact) -> Option<&Parent<'m>> {
        let has = |classes: &[(usize, &ClassFact)]| classes.iter().any(|(_, c)| std::ptr::eq(*c, class));
        let mut hits = self.parents.iter().filter(|p| has(&p.merges));
        let first = hits.next()?;
        hits.next().is_none().then_some(first)
    }
}

/// A field of a model as the registry builds it in scope: the definitions it merges, after the
/// last one whose type or class drops what came before.
struct Field<'m> {
    model: &'m str,
    /// The type of the last definition, which the registry builds the field as. From saas~14.4 an
    /// earlier one it keeps may be of the ORM base of that type, as a Binary under an Image; before,
    /// of an ORM subclass of it, as an Image under a Binary.
    ftype: &'m str,
    defs: Vec<FieldDef<'m>>,
    /// `before[i][j]` when the registry certainly merges `defs[i]` before `defs[j]`.
    before: Vec<Vec<bool>>,
}

impl<'m> Field<'m> {
    fn ftype(&self) -> &'m str {
        self.ftype
    }

    /// The definitions `pick` keeps that no other one it keeps certainly comes after.
    fn last(&self, pick: impl Fn(&FieldDef<'m>) -> bool) -> Vec<usize> {
        let picked: Vec<usize> = (0..self.defs.len()).filter(|&i| pick(&self.defs[i])).collect();
        let open = |i: &usize| !picked.iter().any(|&j| self.before[*i][j]);
        picked.iter().copied().filter(open).collect()
    }

    /// The definitions `pick` keeps that no other one it keeps certainly comes before.
    fn first(&self, pick: impl Fn(&FieldDef<'m>) -> bool) -> Vec<usize> {
        let picked: Vec<usize> = (0..self.defs.len()).filter(|&i| pick(&self.defs[i])).collect();
        let open = |i: &usize| !picked.iter().any(|&j| self.before[j][*i]);
        picked.iter().copied().filter(open).collect()
    }

    /// The value the last definitions that set the option agree on. A definition that unpacks
    /// `**kwargs` without naming the option may set it, and an option given as an expression that
    /// only a run can evaluate is unknown, so either makes the value unknown.
    fn get(&self, name: &str) -> Merged<'m> {
        self.get_where(name, |_| true)
    }

    /// The value of `get` among the definitions `keep` picks.
    fn get_where(&self, name: &str, keep: impl Fn(&FieldDef<'m>) -> bool) -> Merged<'m> {
        let mut merged = Merged::Unset;
        for i in self.last(|d| keep(d) && (d.2.splat || d.2.option(name).is_some())) {
            let def: &'m FieldFact = self.defs[i].2;
            let value = match def.option(name) {
                Some(o) if o.value != OptionValue::Other => &o.value,
                _ => return Merged::Unknown,
            };
            match merged {
                Merged::Known(v) if v != value => return Merged::Unknown,
                _ => merged = Merged::Known(value),
            }
        }
        merged
    }

    fn is(&self, name: &str, value: &OptionValue) -> bool {
        self.get(name) == Merged::Known(value)
    }

    /// Whether the field has a column, or for a Many2many a table: a related or computed one has
    /// none unless `store=True`. Odoo reads `related` and `compute` for their truth, so
    /// `compute=None` leaves the field stored. A company-dependent field with no `store=False`,
    /// `compute` or `related` reads as stored because its value is written as a column's would be.
    fn stored(&self) -> Option<bool> {
        match self.get("store") {
            Merged::Known(OptionValue::Bool(b)) => Some(*b),
            Merged::Unset => match (truth(self.get("related")), truth(self.get("compute"))) {
                (Some(false), Some(false)) => Some(true),
                (None, _) | (_, None) => None,
                _ => Some(false),
            },
            _ => None,
        }
    }

    fn position(&self, own: &FieldFact) -> Option<usize> {
        self.defs.iter().position(|d| std::ptr::eq(d.2, own))
    }
}

/// The fields of a model as the registry builds them in scope, by name, and their labels.
struct ModelFields<'m> {
    model: &'m str,
    fields: FxHashMap<&'m str, Field<'m>>,
    labels: Vec<Label<'m>>,
    /// The view `init()` creates for the model, when its text spells the names of the columns.
    view: Option<&'m SqlView>,
}

/// The label Odoo gives a field of a model, and the definition of this module that decides it with
/// its load key, if one does.
struct Label<'m> {
    text: String,
    name: &'m str,
    here: Option<(&'m FieldFact, (usize, Pos))>,
}

/// The fields Odoo adds to a model, with their labels: the first two, then `__last_update` in the
/// series that have it, then the rest only when the model logs access. See `Ctx::magic_labels`
/// for the models that get them.
const MAGIC_LABELS: &[(&str, &str)] = &[
    ("id", "ID"),
    ("display_name", "Display Name"),
    ("__last_update", "Last Modified on"),
    ("create_uid", "Created by"),
    ("create_date", "Created on"),
    ("write_uid", "Last Updated by"),
    ("write_date", "Last Updated on"),
];

/// The label Odoo derives from a field's name: without `_ids` or `_id`, underscores made spaces,
/// in Python's title case, which capitalizes each letter that follows no other letter.
fn derived_label(name: &str) -> String {
    let stem = name
        .strip_suffix("_ids")
        .or_else(|| name.strip_suffix("_id"))
        .unwrap_or(name);
    let mut label = String::with_capacity(stem.len());
    let mut after_letter = false;
    for c in stem.chars() {
        let cased = c.is_lowercase() || c.is_uppercase();
        match (c, cased, after_letter) {
            ('_', ..) => label.push(' '),
            (_, true, true) => label.extend(c.to_lowercase()),
            (_, true, false) => label.extend(c.to_uppercase()),
            _ => label.push(c),
        }
        after_letter = cased;
    }
    label
}

/// How Odoo adds the fields of `MAGIC_LABELS`, which decides the models that get them and what a
/// definition of the same name makes of them.
#[derive(Clone, Copy, Debug, PartialEq)]
enum MagicEra {
    /// Setup adds them to every model, and a definition merges with the field of the same name on
    /// the registry class of each model it inherits.
    RegistryMerge,
    /// Setup adds them to every model, but not one that a class of the model or of a model it
    /// inherits defines.
    Setup,
    /// The metaclass adds them to the class that introduces a model that is not abstract.
    Metaclass,
    /// `BaseModel` defines `id` and `display_name`, and the metaclass adds the others.
    Base,
}

/// The era of `series`. An unknown series takes the metaclass era, which every series from
/// saas~14.4 through 18.0 shares.
fn magic_era(series: Option<Series>) -> MagicEra {
    match series {
        Some(s) if s < SETUP_MAGIC => MagicEra::RegistryMerge,
        Some(s) if s < METACLASS_MAGIC => MagicEra::Setup,
        Some(s) if s >= BASE_MAGIC => MagicEra::Base,
        _ => MagicEra::Metaclass,
    }
}

/// Whether `series` needs no view of `kind` from the model. `activity` and `tree` are reported from
/// `ACTIVITY_IN_MAIL` and `TREE_RENAMED` only, and a module of unknown series may run below either.
fn generated_view(kind: &str, series: Option<Series>) -> bool {
    match kind {
        "activity" => series.is_none_or(|s| s < ACTIVITY_IN_MAIL),
        "tree" => series.is_none_or(|s| s < TREE_RENAMED),
        _ => GENERATED_VIEWS.contains(&kind),
    }
}

/// Whether a client view of `series` fetches the type of its class, whatever kind it registers as.
fn fetches_own_view(series: Option<Series>) -> bool {
    series.is_some_and(|s| s < VIEWS_BY_ACTION_KIND)
}

/// Whether Odoo adds `__last_update`. Not for an unknown series, as the newest series lack it.
fn has_last_update(series: Option<Series>) -> bool {
    series.is_some_and(|s| s < NO_LAST_UPDATE)
}

/// Whether a hierarchy of `series` needs `parent_path`: an unknown series may.
fn stores_parent_path(series: Option<Series>) -> bool {
    series.is_none_or(|s| s >= PARENT_PATH)
}

/// Whether Odoo warns of a repeated label in `series`: an unknown series may.
fn warns_on_labels(series: Option<Series>) -> bool {
    series.is_none_or(|s| s >= LABEL_WARNING)
}

fn unlogged(class: &ClassFact) -> bool {
    class
        .attr("_log_access")
        .is_some_and(|a| a.value == OptionValue::Bool(false))
}

/// What becomes of the field Odoo adds to a model under a name that indexed classes define too.
enum MagicBase<'a> {
    /// The definitions `After` picks merge into it, so its label stands unless one sets `string`.
    Kept(&'a str, After),
    /// Odoo does not add its own field, or from saas~18.1 merges `display_name` first, so the
    /// definitions decide the label.
    Replaced,
    /// Odoo adds its own field over every definition and merges none, so its label stands.
    Fixed(&'a str),
    /// A model it inherits defines the field too, and where Odoo merges that one is not modelled.
    Unknown,
}

/// The definitions that merge after the field Odoo adds.
#[derive(Clone, Copy)]
enum After {
    /// All of them: Odoo's field merges before every class.
    Every,
    /// Those of the classes of the model that do not introduce it: Odoo adds the field to the
    /// introducing class, which merges after the models it inherits.
    Extensions,
}

impl After {
    fn keeps(self, field: &Field, def: &FieldDef) -> bool {
        match self {
            After::Every => true,
            After::Extensions => def.1.model == field.model && !def.1.new_model,
        }
    }
}

/// Where a definition's attribute is, or the definition when it does not set it.
fn pos_of(own: &FieldFact, name: &str) -> Pos {
    own.option(name).map_or(own.pos, |o| o.pos)
}

/// Whether another stored Many2many without relation has the field's comodel and columns.
fn same_table(field: &Field, other: &Field) -> bool {
    let same = |name: &str| field.get(name) == other.get(name) && field.get(name) != Merged::Unknown;
    matches!(field.get("comodel_name"), Merged::Known(_))
        && same("comodel_name")
        && same("column1")
        && same("column2")
        && other.get("relation") == Merged::Unset
        && other.stored() == Some(true)
}

/// The finding for the values a required field's `selection_add` leaves 'set null', if any.
fn set_null_message(own: &FieldFact, added: &[String], known: &FxHashSet<&str>) -> Option<String> {
    let set_null = set_null_values(own, added, known).filter(|v| !v.is_empty())?;
    let (values, them) = if set_null.len() == 1 {
        ("value", "it")
    } else {
        ("values", "each")
    };
    Some(format!(
        "'{}' is required, so Odoo refuses ondelete 'set null' for the selection_add {values} '{}'; give {them} 'cascade', 'set default' or a function",
        own.name,
        set_null.join("', '")
    ))
}

/// The values a definition leaves with ondelete 'set null': the default for each value it adds
/// that the field did not have, and those it gives 'set null'. Odoo only checks a definition that
/// adds a value. None when its ondelete is not a literal dict.
fn set_null_values<'m>(own: &'m FieldFact, added: &'m [String], known: &FxHashSet<&str>) -> Option<Vec<&'m str>> {
    let ondelete = match own.option("ondelete").map(|o| &o.value) {
        Some(OptionValue::Dict(d)) => d.as_slice(),
        None if !own.splat => &[],
        _ => return None,
    };
    let new: Vec<&String> = added.iter().filter(|v| !known.contains(v.as_str())).collect();
    if new.is_empty() {
        return Some(vec![]);
    }
    let unset = |v: &&&String| !ondelete.iter().any(|(k, _)| k == **v);
    let mut values: Vec<&str> = new.iter().filter(unset).map(|v| v.as_str()).collect();
    let explicit = ondelete.iter().filter(|(_, p)| p.as_deref() == Some("set null"));
    values.extend(explicit.map(|(k, _)| k.as_str()));
    Some(values)
}

/// Whether a user may edit `field` where a view shows it: its `readonly` is false, or unset on a
/// field neither related nor computed without an `inverse`, which Odoo makes read-only (18.0
/// `odoo/fields.py:438-453`, 20.0 `odoo/orm/fields.py:478-493`). An unknown one counts as
/// read-only.
fn may_edit(field: &Field) -> bool {
    match field.get("readonly") {
        Merged::Unset => {
            let related = truth(field.get("related")) != Some(false);
            let computed = truth(field.get("compute")) != Some(false);
            let inverse = truth(field.get("inverse")) == Some(true);
            !related && (!computed || inverse)
        }
        readonly => truth(readonly) == Some(false),
    }
}

/// Whether Odoo raises on a record that `method` leaves without a value of the field: it does for
/// a field it neither stores nor lets users write, as every definition merged into it sets, and
/// gives the others False. A related field gets Odoo's own compute method.
fn raises_unassigned(field: &Field, method: &str) -> bool {
    let readonly = match field.get("readonly") {
        Merged::Unset => field.get("inverse") == Merged::Unset,
        merged => merged == Merged::Known(&OptionValue::Bool(true)),
    };
    readonly
        && field.stored() == Some(false)
        && field.get("related") == Merged::Unset
        && field.is("compute", &OptionValue::Str(method.to_owned()))
}

/// The methods, by model, that a class of the module overrides with a `super()` call. The order
/// of the files that import them is not indexed, so any class may come after the one it extends.
fn super_overrides(module: &Module) -> FxHashSet<(&str, &str)> {
    let classes = module.python.iter().flat_map(|f| &f.facts.classes);
    let overrides = classes.flat_map(|c| c.extended.iter().map(|m| (c.model.as_str(), m.as_str())));
    overrides.collect()
}

/// OD223 at each compute method of the class that can leave a field unassigned, naming the fields
/// Odoo raises on. A method that a class of the module overrides with a `super()` call is skipped,
/// since the override may assign the rest.
fn unassigned_computes<'m>(
    out: &mut Out<'m>,
    path: &'m Path,
    class: &ClassFact,
    fields: &ModelFields<'m>,
    overrides: &FxHashSet<(&str, &str)>,
) {
    let extended = |(method, _): &&(Spanned<String>, _)| overrides.contains(&(&*class.model, &*method.value));
    for (method, names) in class.unassigned_computes.iter().filter(|c| !extended(c)) {
        let raises = |name: &&str| {
            fields
                .fields
                .get(name)
                .is_some_and(|f| raises_unassigned(f, &method.value))
        };
        let raising: Vec<&str> = names.iter().map(String::as_str).filter(raises).collect();
        if !raising.is_empty() {
            out.push(path, "OD223", method.pos, unassigned_message(&method.value, &raising));
        }
    }
}

fn unassigned_message(method: &str, fields: &[&str]) -> String {
    let (names, it) = match fields {
        [field] => (format!("'{field}'"), "it"),
        _ => (format!("'{}'", fields.join("', '")), "them"),
    };
    format!(
        "{method}() can leave {names} unassigned on a record, so reading {it} raises ValueError; assign {it} on every path through the loop, False when there is no value"
    )
}

/// The type of a field definition and the lineage of its class.
type DefClass<'f> = (&'f str, &'f [String]);

fn class_of(def: &FieldFact) -> DefClass<'_> {
    (&def.ftype, &def.lineage)
}

/// Whether two definitions call one class, as far as the scan reads them.
fn same_class(a: DefClass<'_>, b: DefClass<'_>) -> bool {
    a.0 == b.0 && a.1.first() == b.1.first()
}

/// Whether the field class of lineage `class` is the one of `of` or derives from it.
fn is_a(class: &[String], of: &[String]) -> bool {
    class.first() == of.first() || of.first().is_some_and(|head| class.contains(head))
}

/// Whether one of two field types is an ORM subclass of the other, as `Image` of `Binary`.
fn orm_subclass(a: &str, b: &str) -> bool {
    python::ORM_BASES.iter().any(|&pair| pair == (a, b) || pair == (b, a))
}

/// Whether the registry of `series` keeps what the definition `earlier` sets on a field whose last
/// definition is `last`. None on an unknown series where the two ways disagree, as the field it
/// builds is then unknown. A definition whose type is neither the last one's nor an ORM base or
/// subclass of it is dropped.
fn keeps_set(series: Option<Series>, earlier: DefClass<'_>, last: DefClass<'_>) -> Option<bool> {
    if earlier.0 != last.0 && !orm_subclass(earlier.0, last.0) {
        return Some(false);
    }
    let from_bound = is_a(last.1, earlier.1);
    let before_bound = is_a(earlier.1, last.1);
    match series {
        Some(s) if s >= LAST_CLASS_MERGE => Some(from_bound),
        Some(_) => Some(before_bound),
        None => (from_bound == before_bound).then_some(from_bound),
    }
}

/// Model and field definitions Odoo refuses, ignores or logs as wrong when it loads the registry,
/// or that fail once used. Each rule reads every definition merged into the model, so none runs
/// where a module in scope depends on a module that is not indexed. None runs on a model whose
/// class with `_name` is out of scope, or where a class of it, or of a model it inherits or
/// delegates to, has a plain Python base class or an `_inherit` element that is not a literal, a
/// parent whose fields the scan cannot see. A plain base of a class of `base` that is a class
/// merged into the model, as in `class Base(Base)`, is seen and does not skip it.
impl<'m> Ctx<'_, 'm> {
    fn registry(&self, out: &mut Out<'m>) {
        if self.partial {
            return;
        }
        let checked = |c: &&ClassFact| {
            self.index.introduced(&c.model, self.scope) && !self.index.hidden_parents(&c.model, self.scope)
        };
        let mut models: FxHashMap<&'m str, ModelFields<'m>> = FxHashMap::default();
        let mut reported_self_dependencies = FxHashSet::default();
        let overrides = super_overrides(self.module);
        for file in &self.module.python {
            for class in file.facts.classes.iter().filter(checked) {
                let model = class.model.as_str();
                let fields = models.entry(model).or_insert_with(|| self.model_fields(model));
                for own in &class.fields {
                    self.registry_field(out, &file.path, fields, own);
                }
                self.self_dependencies(out, &file.path, class, fields, &mut reported_self_dependencies);
                unassigned_computes(out, &file.path, class, fields, &overrides);
                self.parent_store(out, &file.path, class);
                self.view_not_created(out, &file.path, class);
                self.view_id(out, &file.path, class, fields);
                self.definitions(out, &file.path, class);
                for (_, entry) in &class.delegations {
                    self.delegation(out, &file.path, class, entry);
                }
            }
        }
    }

    fn registry_field(&self, out: &mut Out<'m>, path: &'m Path, fields: &ModelFields<'m>, own: &'m FieldFact) {
        let Some(field) = fields.fields.get(own.name.as_str()) else {
            return;
        };
        let Some(at) = field.position(own) else {
            return;
        };
        match own.ftype.as_str() {
            "Monetary" => self.monetary(out, path, field, own),
            "Many2one" => {
                self.required_set_null(out, path, field, own);
                self.delegate_field(out, path, field, own);
            }
            "Many2many" if field.stored() == Some(true) => {
                self.long_relation(out, path, field, own);
                self.relation_clash(out, path, field, own);
            }
            "Selection" => self.selection_add(out, path, field, at),
            _ => {}
        }
        self.tracking(out, path, field, own);
        self.check_company(out, path, field, own);
        self.duplicate_label(out, path, fields, own);
        self.view_field(out, path, fields, own);
        self.exposure(out, path, field, own);
    }

    /// The fields of `model` as the registry builds them in scope, merged once for every rule.
    fn model_fields(&self, model: &'m str) -> ModelFields<'m> {
        let mut by_name: FxHashMap<&'m str, Vec<FieldDef<'m>>> = FxHashMap::default();
        for def in self.index.merged_fields(model, self.scope) {
            by_name.entry(def.2.name.as_str()).or_default().push(def);
        }
        let names: FxHashSet<&str> = by_name.keys().copied().collect();
        let fields: FxHashMap<&'m str, Field<'m>> = by_name
            .into_iter()
            .filter_map(|(name, defs)| Some((name, self.merge(model, defs)?)))
            .collect();
        let magic = self.magic_labels(model);
        let magic_of = |name: &str| magic.iter().find(|(n, _)| *n == name).map(|(_, text)| *text);
        let mut labels: Vec<Label<'m>> = fields
            .iter()
            .filter_map(|(name, f)| self.label(name, f, magic_of(name)))
            .collect();
        labels.extend(
            magic
                .iter()
                .filter(|(name, _)| !names.contains(name))
                .map(|&(name, text)| Label {
                    text: text.to_owned(),
                    name,
                    here: None,
                }),
        );
        ModelFields {
            model,
            fields,
            labels,
            view: self.view_of(model),
        }
    }

    /// The field `name` of `model` as the registry builds it in scope.
    fn merged(&self, model: &'m str, name: &str) -> Option<Field<'m>> {
        let mut defs = self.index.merged_fields(model, self.scope);
        defs.retain(|d| d.2.name == name);
        self.merge(model, defs)
    }

    /// A field from its definitions in scope. None when the order of a definition that drops what
    /// came before against another one is unknown, the last definitions differ in type or class, or
    /// the series is unknown and the two ways Odoo merged keep different definitions.
    fn merge(&self, model: &'m str, defs: Vec<FieldDef<'m>>) -> Option<Field<'m>> {
        let before = |a: &FieldDef<'m>, b: &FieldDef<'m>| self.before(model, a, b);
        let mut last = defs.iter().filter(|a| !defs.iter().any(|b| before(a, b)));
        let class = class_of(last.next()?.2);
        if !last.all(|d| same_class(class_of(d.2), class)) {
            return None;
        }
        let keeps: Vec<bool> = defs
            .iter()
            .map(|d| keeps_set(self.series, class_of(d.2), class))
            .collect::<Option<_>>()?;
        let (same, other): (Vec<_>, Vec<_>) = defs.iter().zip(keeps).partition(|(_, keep)| *keep);
        let unordered = |s: &FieldDef<'m>, o: &FieldDef<'m>| !before(o, s) && !before(s, o);
        if same.iter().any(|(s, _)| other.iter().any(|(o, _)| unordered(s, o))) {
            return None;
        }
        // A definition Odoo does not keep drops what it and every one before it set.
        let kept = same.iter().filter(|(s, _)| other.iter().all(|(o, _)| before(o, s)));
        let defs: Vec<FieldDef<'m>> = kept.map(|(d, _)| **d).collect();
        let before = defs
            .iter()
            .map(|a| defs.iter().map(|b| before(a, b)).collect())
            .collect();
        Some(Field {
            model,
            ftype: class.0,
            defs,
            before,
        })
    }

    /// Whether the registry certainly merges definition `a` of a field of `model` before `b`.
    fn before(&self, model: &str, a: &FieldDef<'m>, b: &FieldDef<'m>) -> bool {
        self.index
            .merges_before(model, (a.0, a.1, a.2.pos), (b.0, b.1, b.2.pos), self.scope)
    }

    /// `merges_before` for the `_inherits` entries of `model`, which also orders two classes of
    /// models it inherits. Odoo merges the `_inherits` of each model one class lists in `_inherit`
    /// whole, in reverse, so the first listed parent's entries come last. Field definitions do not
    /// share this order: they merge over Python's method resolution order.
    fn entry_before(&self, model: &str, a: (usize, &ClassFact, Pos), b: (usize, &ClassFact, Pos)) -> bool {
        self.entry_before_in(model, a, b, &mut vec![model])
    }

    /// `entry_before`, having passed through the models in `seen`, `model` among them. Unknown
    /// between two classes of other models when either has no single parent, or the parents are
    /// listed by different classes of `model`, whose order in the registry's bases is not indexed.
    fn entry_before_in<'s>(
        &self,
        model: &'s str,
        a: (usize, &ClassFact, Pos),
        b: (usize, &ClassFact, Pos),
        seen: &mut Vec<&'s str>,
    ) -> bool
    where
        'm: 's,
    {
        if std::ptr::eq(a.1, b.1) {
            // One class keeps its own order whichever path merges it.
            return self.index.merges_before(&a.1.model, a, b, self.scope);
        }
        if a.1.model == model || b.1.model == model {
            return self.index.merges_before(model, a, b, self.scope);
        }
        let parents = self.parents_of(model);
        let (Some(pa), Some(pb)) = (parents.through(a.1), parents.through(b.1)) else {
            return false;
        };
        if pa.model == pb.model {
            // Defence only: on an `_inherit` cycle, `through` finds two paths first.
            if seen.contains(&pa.model) {
                return false;
            }
            seen.push(pa.model);
            return self.entry_before_in(pa.model, a, b, seen);
        }
        std::ptr::eq(pa.class, pb.class) && pa.at > pb.at
    }

    /// The models the in-scope classes of `model` list in `_inherit`, with what each merges.
    fn parents_of(&self, model: &str) -> Listed<'m> {
        let classes = self.index.classes(model).iter().filter(|(mi, _)| self.scope.sees(*mi));
        let parents = classes.flat_map(|&(_, class)| {
            let listed = class.inherit.iter().enumerate().filter(|(_, p)| p.value != model);
            listed.map(move |(at, p)| Parent {
                class,
                at,
                model: p.value.as_str(),
                merges: self.index.merged_classes(&p.value, self.scope),
            })
        });
        Listed {
            parents: parents.collect(),
        }
    }

    /// Where this module's definition loads, among those `before` leaves unordered: by the module's
    /// file list, which may not be the order of the imports, so it only picks where to report.
    fn load_key(&self, (_, class, field): &FieldDef<'m>) -> (usize, Pos) {
        let has = |c: &ClassFact| std::ptr::eq(c, *class);
        let file = self.module.python.iter().position(|f| f.facts.classes.iter().any(has));
        (file.unwrap_or_default(), field.pos)
    }

    /// Whether this module's definitions of the field that `sets` picks are reported at `own`: the
    /// last of them, so that the field is reported once per module.
    fn reported_at(&self, field: &Field<'m>, own: &FieldFact, sets: impl Fn(&FieldFact) -> bool) -> bool {
        let me = self.index.by_name[self.module.name.as_str()];
        let last = field.last(|d| d.0 == me && d.1.model == field.model && sets(d.2));
        last.into_iter()
            .max_by_key(|&i| self.load_key(&field.defs[i]))
            .is_some_and(|i| std::ptr::eq(field.defs[i].2, own))
    }

    /// The field's first definition: of a dependency when there is one, else of this module.
    fn first_def<'f>(&self, field: &'f Field<'m>) -> Option<&'f FieldDef<'m>> {
        let me = self.index.by_name[self.module.name.as_str()];
        let first = field.first(|_| true).into_iter().map(|i| &field.defs[i]);
        first.min_by_key(|d| (d.0 == me, self.load_key(d)))
    }

    /// Whether the field is new in this module and reported at `own`, its first definition here.
    fn introduces(&self, field: &Field<'m>, own: &FieldFact) -> bool {
        let me = self.index.by_name[self.module.name.as_str()];
        let first = field.first(|d| d.1.model == field.model).into_iter();
        field.defs.iter().all(|d| d.0 == me)
            && first
                .min_by_key(|&i| self.load_key(&field.defs[i]))
                .is_some_and(|i| std::ptr::eq(field.defs[i].2, own))
    }

    /// Odoo asserts that a Monetary's `currency_field`, by default `currency_id` or `x_currency_id`,
    /// is a field of the model; from 15.0 a related Monetary is held to it too.
    fn monetary(&self, out: &mut Out<'m>, path: &'m Path, field: &Field<'m>, own: &FieldFact) {
        let checked_related = self.series.is_some_and(|s| s >= Series { major: 15, minor: 0 });
        if (field.get("related") != Merged::Unset && !checked_related) || !self.reported_at(field, own, |_| true) {
            return;
        }
        let model = field.model;
        let missing = |name: &str| matches!(self.index.field(model, name, self.setup), Err(None));
        let name = &own.name;
        let message = match field.get("currency_field") {
            Merged::Known(OptionValue::Str(currency)) if missing(currency) => {
                format!("Monetary field '{name}' takes its currency from '{currency}', which {model} does not have")
            }
            Merged::Unset if missing("currency_id") && missing("x_currency_id") => format!(
                "Monetary field '{name}' has no currency: {model} has no currency_id, and the field names no currency_field"
            ),
            _ => return,
        };
        out.push(path, "OD212", pos_of(own, "currency_field"), message);
    }

    fn required_set_null(&self, out: &mut Out<'m>, path: &'m Path, field: &Field<'m>, own: &FieldFact) {
        let sets = |f: &FieldFact| f.option("required").is_some() || f.option("ondelete").is_some();
        if field.get("related") != Merged::Unset || !self.reported_at(field, own, sets) {
            return;
        }
        // The rewrite test walks the inherit chain, so it runs only on a field that needs it.
        if field.is("required", &OptionValue::Bool(true))
            && field.is("ondelete", &OptionValue::Str("set null".to_owned()))
            && !self.ondelete_rewritten(field, &own.name)
        {
            let at = match own.option("ondelete") {
                Some(o) => o.pos,
                None => pos_of(own, "required"),
            };
            let message = format!(
                "'{}' is required, so Odoo refuses ondelete='set null'; use 'restrict' or 'cascade'",
                own.name
            );
            out.push(path, "OD213", at, message);
        }
    }

    /// Whether Odoo may replace the field's `ondelete` with 'cascade' before it holds 'set null'
    /// against `required`, as it does when the field delegates by `delegate` or an `_inherits`
    /// entry. Until saas~14.3 it holds it first, in `setup_base`; from saas~14.4 it rewrites it in
    /// `_inherits_check`, until saas~18.3 refuses the field.
    fn ondelete_rewritten(&self, field: &Field<'m>, name: &str) -> bool {
        self.late_ondelete() && (may_delegate(field) || self.inherits_entry(field.model, name) != Some(false))
    }

    /// Whether `_inherits_check` reads a Many2one's `ondelete` before its setup gives the default:
    /// from saas~14.4, until saas~18.3 refuses such a field outright.
    fn late_ondelete(&self) -> bool {
        self.series
            .is_some_and(|s| LATE_MANY2ONE_SETUP <= s && s < REFUSED_DELEGATION)
    }

    /// Whether the field's setup fills an empty `ondelete`, by the truth of the value, with one
    /// Odoo accepts before `_inherits_check` reads it, so that `required=True` is all the field
    /// lacks: saas~12.2 until saas~14.3.
    fn ondelete_defaulted(&self, field: &Field<'m>) -> bool {
        self.series
            .is_some_and(|s| EARLY_ONDELETE_DEFAULT <= s && s < LATE_MANY2ONE_SETUP)
            && !self.default_refused(field)
    }

    /// Whether the 'restrict' a required field would get by default is refused for its comodel.
    /// A transient model's required field to such a comodel gets 'cascade' instead.
    fn default_refused(&self, field: &Field<'m>) -> bool {
        let refusing = |c: &&str| NO_RESTRICT_COMODELS.contains(c);
        self.series.is_some_and(|s| s >= REFUSED_IR_RESTRICT)
            && matches!(field.get("comodel_name"), Merged::Known(OptionValue::Str(c)) if refusing(&c.as_str()))
            && self
                .index
                .kind(field.model, self.scope)
                .is_some_and(|kind| kind != ModelKind::Transient)
    }

    /// A `delegate=True` field that no `_inherits` entry names. Before saas~18.3, Odoo forces it
    /// required with a warning, and from saas~14.4 fails on a field with no ondelete, reading it
    /// before giving it a default: OD228 reports that, and OD218 the rest. From saas~18.3 Odoo
    /// refuses such a field whatever its attributes, which neither rule reports.
    fn delegate_field(&self, out: &mut Out<'m>, path: &'m Path, field: &Field<'m>, own: &FieldFact) {
        const OPTIONS: [&str; 3] = ["delegate", "required", "ondelete"];
        let sets = |f: &FieldFact| OPTIONS.iter().any(|o| f.option(o).is_some());
        let refused = self.series.is_some_and(|s| s >= REFUSED_DELEGATION);
        if refused || !self.lone_delegate(field, &own.name) || !self.reported_at(field, own, sets) {
            return;
        }
        let Some(fix) = delegation_fix(field, self.ondelete_defaulted(field)) else {
            return;
        };
        let at = OPTIONS.iter().find_map(|o| own.option(o)).map_or(own.pos, |o| o.pos);
        let name = &own.name;
        if self.late_ondelete() && no_ondelete(field) {
            let message = format!(
                "'{name}' has delegate=True and no ondelete, so Odoo fails with AttributeError when it sets up the registry; give it {fix}"
            );
            out.push(path, "OD228", at, message);
        } else {
            let message = format!(
                "'{name}' has delegate=True, so it must be required with ondelete 'cascade' or 'restrict'; give it {fix}"
            );
            out.push(path, "OD218", at, message);
        }
    }

    /// Whether the field delegates with `delegate=True` alone: not related, and certainly named by
    /// no `_inherits` entry of its model.
    fn lone_delegate(&self, field: &Field<'m>, name: &str) -> bool {
        field.is("delegate", &OptionValue::Bool(true))
            && field.get("related") == Merged::Unset
            && self.inherits_entry(field.model, name) == Some(false)
    }

    /// Whether the `_inherits` of `model` names the field `name`, None when unknown: a class gives
    /// an `_inherits` or lists an `_inherit` that is not literal, whose unseen parent may give an
    /// entry, or the last classes giving a parent model disagree on whether its field is `name`.
    /// Odoo merges the `_inherits` of the classes the model merges, those of the models it
    /// inherits included, key by key, a later class replacing the field of a parent.
    fn inherits_entry(&self, model: &str, name: &str) -> Option<bool> {
        let classes = self.index.merged_classes(model, self.scope);
        if classes.iter().any(|(_, c)| c.inherits_unknown || c.inherit_unknown) {
            return None;
        }
        let entries: Vec<Entry<'m>> = classes
            .iter()
            .flat_map(|&(mi, c)| c.delegations.iter().map(move |(parent, f)| (mi, c, parent.as_str(), f)))
            .collect();
        let parents = entries.iter().filter(|e| e.3.value == name).map(|e| e.2);
        let named: Vec<Option<bool>> = parents.map(|p| self.names_parent(model, &entries, p, name)).collect();
        if named.contains(&Some(true)) {
            Some(true)
        } else {
            (!named.contains(&None)).then_some(false)
        }
    }

    /// Whether the last entries for `parent` name the field `name`, None when only some do.
    fn names_parent(&self, model: &str, entries: &[Entry<'m>], parent: &str, name: &str) -> Option<bool> {
        let at = |e: &Entry<'m>| (e.0, e.1, e.3.pos);
        let keyed: Vec<&Entry<'m>> = entries.iter().filter(|e| e.2 == parent).collect();
        let last = keyed
            .iter()
            .filter(|a| !keyed.iter().any(|b| self.entry_before(model, at(a), at(b))));
        let names: Vec<bool> = last.map(|e| e.3.value == name).collect();
        match (names.contains(&true), names.contains(&false)) {
            (true, false) => Some(true),
            (true, true) => None,
            (false, _) => Some(false),
        }
    }

    /// Odoo wants the Many2one an `_inherits` entry names required, with ondelete 'cascade' or
    /// 'restrict'. 18.0 warns and forces both, an unset ondelete included, which saas~12.2 until
    /// saas~14.3 fill first; saas~18.3 refuses the model. A missing field, or one of another type,
    /// is left alone, and an entry repeated in another class of the model in this module is
    /// reported at the first.
    fn delegation(&self, out: &mut Out<'m>, path: &'m Path, class: &'m ClassFact, entry: &Spanned<String>) {
        let names = |c: &ClassFact| c.delegations.iter().any(|(_, d)| d.value == entry.value);
        if !self.first_class(class, names) {
            return;
        }
        let Some(field) = self.merged(&class.model, &entry.value) else {
            return;
        };
        if field.ftype() != "Many2one" {
            return;
        }
        if let Some(fix) = delegation_fix(&field, self.ondelete_defaulted(&field)) {
            let message = format!(
                "_inherits delegates to '{}', which must be required with ondelete 'cascade' or 'restrict'; give it {fix}",
                entry.value
            );
            out.push(path, "OD218", entry.pos, message);
        }
    }

    /// Whether `class` is the first class of its model in this module that `picks`, by the module's
    /// file list and then by position, so that a model is reported once per module.
    fn first_class(&self, class: &ClassFact, picks: impl Fn(&ClassFact) -> bool) -> bool {
        let me = self.index.by_name[self.module.name.as_str()];
        let file = |c: &ClassFact| {
            let has = |x: &ClassFact| std::ptr::eq(x, c);
            self.module.python.iter().position(|f| f.facts.classes.iter().any(has))
        };
        self.index
            .classes(&class.model)
            .iter()
            .filter(|(mi, c)| *mi == me && picks(c))
            .min_by_key(|(_, c)| (file(c), c.pos))
            .is_some_and(|(_, c)| std::ptr::eq(*c, class))
    }

    /// Odoo logs an error when it creates the table of a model with `_parent_store` and no indexed
    /// `parent_path` field. A model without a table of its own, or with a class that sets either
    /// attribute otherwise, is left alone, and one set in several classes of this module is reported
    /// at the first. Only series below `PARENT_PATH` ask for `parent_left`, so a module of unknown
    /// series whose model holds that field is taken to be on one of them.
    fn parent_store(&self, out: &mut Out<'m>, path: &'m Path, class: &'m ClassFact) {
        let sets = |c: &ClassFact| c.attr("_parent_store").is_some();
        let Some(at) = class
            .attr("_parent_store")
            .filter(|_| stores_parent_path(self.series) && !self.older_hierarchy(&class.model))
            .filter(|_| self.first_class(class, sets) && self.parent_store_table(&class.model))
        else {
            return;
        };
        let model = class.model.as_str();
        let message = match self.index.field(model, "parent_path", self.scope) {
            Err(_) => format!(
                "{model} sets _parent_store but has no parent_path field, which Odoo logs as an error; add parent_path = fields.Char(index=True)"
            ),
            Ok(_) => match self.merged(model, "parent_path").map(|f| f.get("index")) {
                Some(Merged::Unset | Merged::Known(OptionValue::Bool(false))) => format!(
                    "{model} sets _parent_store but its parent_path field has no index, which Odoo logs as an error; add index=True to it"
                ),
                _ => return,
            },
        };
        out.push(path, "OD217", at.pos, message);
    }

    /// Whether `model`, in a module of unknown series, holds the `parent_left` field of a hierarchy
    /// from before `PARENT_PATH`. A module outside `depends` does not count, as for `parent_path`.
    fn older_hierarchy(&self, model: &str) -> bool {
        self.series.is_none() && self.index.field(model, "parent_left", self.scope).is_ok()
    }

    /// Whether every class of `model` in scope leaves it a table with `_parent_store`: it has a
    /// table, and none sets `_parent_store` to anything but True.
    fn parent_store_table(&self, model: &str) -> bool {
        self.has_table(model) && self.every_class(model, |c| true_or_unset(c, "_parent_store"))
    }

    /// Whether every class of `model` in scope leaves it a table Odoo builds from its fields: none
    /// is abstract, or sets `_auto` to anything but True.
    fn has_table(&self, model: &str) -> bool {
        self.every_class(model, |c| c.kind != ModelKind::Abstract && true_or_unset(c, "_auto"))
    }

    fn every_class(&self, model: &str, keeps: impl Fn(&ClassFact) -> bool) -> bool {
        self.index
            .classes(model)
            .iter()
            .all(|(mi, c)| !self.scope.sees(*mi) || keeps(c))
    }

    fn some_class(&self, model: &str, picks: impl Fn(&ClassFact) -> bool) -> bool {
        !self.every_class(model, |c| !picks(c))
    }

    /// Whether a class in scope that the registry merges into `model`, its own or one of a model it
    /// inherits by `_inherit`, picks.
    fn some_merged_class(&self, model: &str, picks: impl Fn(&ClassFact) -> bool) -> bool {
        self.index
            .merged_classes(model, self.scope)
            .iter()
            .any(|(_, c)| picks(c))
    }

    /// The table Odoo names a Many2many's relation after when it gives none: both tables, sorted.
    /// None when a table is unknown, or both are the same, which Odoo refuses on its own.
    fn implicit_relation(&self, field: &Field<'m>) -> Option<String> {
        let Merged::Known(OptionValue::Str(comodel)) = field.get("comodel_name") else {
            return None;
        };
        if !self.index.introduced(comodel, self.scope) {
            return None;
        }
        let mut tables = [
            self.index.table(field.model, self.scope)?,
            self.index.table(comodel, self.scope)?,
        ];
        tables.sort();
        (tables[0] != tables[1]).then(|| format!("{}_{}_rel", tables[0], tables[1]))
    }

    fn long_relation(&self, out: &mut Out<'m>, path: &'m Path, field: &Field<'m>, own: &FieldFact) {
        let (relation, at) = match field.get("relation") {
            Merged::Known(OptionValue::Str(r)) if self.reported_at(field, own, |f| f.option("relation").is_some()) => {
                (r.clone(), pos_of(own, "relation"))
            }
            Merged::Unset if self.introduces(field, own) => match self.implicit_relation(field) {
                Some(r) => (r, own.pos),
                None => return,
            },
            _ => return,
        };
        if relation.len() <= PG_NAME_MAX {
            return;
        }
        let message = format!(
            "relation table '{relation}' of '{}' is {} characters long, and PostgreSQL allows {PG_NAME_MAX}; name a shorter one with relation=",
            own.name,
            relation.len()
        );
        out.push(path, "OD215", at, message);
    }

    /// Two Many2many fields of a model to one comodel that leave the relation to Odoo get the same
    /// table and columns. The later field is reported, when it is new in this module; when files
    /// leave the order open, the later in the module's file list. A field to its own model is not:
    /// Odoo refuses it alone, and a `relation` on the other field would not help.
    fn relation_clash(&self, out: &mut Out<'m>, path: &'m Path, field: &Field<'m>, own: &'m FieldFact) {
        let Merged::Known(comodel) = field.get("comodel_name") else {
            return;
        };
        if field.get("relation") != Merged::Unset
            || !self.introduces(field, own)
            || self.implicit_relation(field).is_none()
        {
            return;
        }
        let Some(own_def) = field.defs.iter().find(|d| std::ptr::eq(d.2, own)) else {
            return;
        };
        let model = field.model;
        let mut seen = FxHashSet::default();
        let fields = self.index.merged_fields(model, self.scope);
        let mut candidates = fields.iter().map(|d| d.2).filter(|f| {
            f.ftype == "Many2many"
                && f.name != own.name
                && f.option("comodel_name").is_some_and(|c| c.value == *comodel)
                && seen.insert(&f.name)
        });
        if let Some(other) = candidates.find(|f| self.clashes(field, own_def, &f.name)) {
            let message = format!(
                "'{}' and '{}' are Many2many fields of {model} to the same comodel without relation, so Odoo gives both the same table; set relation on one",
                other.name, own.name
            );
            out.push(path, "OD214", own.pos, message);
        }
    }

    /// Whether the Many2many `name` of the field's model gets the same table and comes before `own`.
    fn clashes(&self, field: &Field<'m>, own: &FieldDef<'m>, name: &str) -> bool {
        let Some(other) = self.merged(field.model, name) else {
            return false;
        };
        other.ftype() == "Many2many"
            && same_table(field, &other)
            && self
                .first_def(&other)
                .is_some_and(|first| self.earlier(field.model, first, own))
    }

    /// Whether definition `a` loads before `b`, or comes first in the module's file list when their
    /// order is open; a dependency's comes first.
    fn earlier(&self, model: &str, a: &FieldDef<'m>, b: &FieldDef<'m>) -> bool {
        let me = self.index.by_name[self.module.name.as_str()];
        self.before(model, a, b) || (!self.before(model, b, a) && (a.0 != me || self.load_key(a) < self.load_key(b)))
    }

    /// Odoo refuses the `selection_add` of a required Selection that is a tuple, gives a new value no
    /// label, or leaves a new value the ondelete policy 'set null', its default. From
    /// `LONE_ADD_IGNORED` it ignores the `selection_add` of a field with a single definition.
    fn selection_add(&self, out: &mut Out<'m>, path: &'m Path, field: &Field<'m>, at: usize) {
        let Some(Spanned { value, pos }) = field.defs[at].2.option("selection_add") else {
            return;
        };
        let (OptionValue::Strs(added) | OptionValue::Tuple(added)) = value else {
            return;
        };
        if field.get("related") != Merged::Unset || !field.is("required", &OptionValue::Bool(true)) {
            return;
        }
        if field.defs.len() > 1 || lone_add_applied(self.series) {
            let tuple = matches!(value, OptionValue::Tuple(_));
            if let Some(message) = self.add_failure(field, at, added, tuple) {
                out.push(path, "OD216", *pos, message);
            }
        }
    }

    /// Why Odoo refuses the `selection_add` of definition `at` of a required field, in the order it
    /// checks: the type, then the ondelete policy of the new values and the label of each, the label
    /// first from `UNLABELLED_LOOKUP`.
    fn add_failure(&self, field: &Field<'m>, at: usize, added: &'m [String], tuple: bool) -> Option<String> {
        let own = field.defs[at].2;
        if tuple && tuple_add_refused(self.series) {
            return Some(format!(
                "Odoo only takes a list as the selection_add of '{}' before saas~19.4; make the tuple a list",
                own.name
            ));
        }
        let known = earlier_values(field, at, tuple_listed(self.series))?;
        let unlabelled = || {
            let value = new_unlabelled(field, at, &known, labels_at_end(self.series))?;
            Some(format!(
                "Odoo looks up the label of the new selection_add value '{value}' of '{}' among the values the field has, and raises a KeyError; give it a label",
                own.name
            ))
        };
        let set_null = || set_null_message(own, added, &known);
        if labels_before_ondelete(self.series) {
            unlabelled().or_else(set_null)
        } else {
            set_null().or_else(unlabelled)
        }
    }

    /// Odoo hands each attribute a field does not know to the model's `_valid_field_parameter`, and
    /// logs a warning when it refuses it (18.0 `odoo/fields.py:525-533`, 20.0
    /// `odoo/orm/fields.py:561-569`). `BaseModel` only accepts `related_sudo`; `mail.thread` and the
    /// other models that override the method may accept `tracking`, and before saas~19.3 so does
    /// `mail` for an abstract model. Only `mail.thread` reads `track_visibility` (18.0
    /// `addons/mail/models/mail_thread.py:591`), so it is reported where `tracking` would be.
    fn tracking(&self, out: &mut Out<'m>, path: &'m Path, field: &Field<'m>, own: &FieldFact) {
        let Some((key, at)) = tracking_keyword(own) else {
            return;
        };
        let model = field.model;
        let abstract_accepted = self.series.is_none_or(|s| s < MIXIN_TRACKING)
            && self.index.kind(model, self.scope) == Some(ModelKind::Abstract);
        if abstract_accepted
            || self.index.defines_method(model, "_valid_field_parameter", false)
            || !self.reported_at(field, own, |f| tracking_keyword(f).is_some())
        {
            return;
        }
        let advice = if key == "track_visibility" && self.series.is_none_or(|s| s >= VISIBILITY_UNREAD) {
            "inherit mail.thread and use tracking instead, or remove"
        } else {
            "inherit mail.thread or remove"
        };
        let message = format!(
            "'{}' sets {key}, but {model} does not inherit mail.thread, so Odoo ignores it and logs a warning; {advice} {key}",
            own.name
        );
        out.push(path, "OD219", at.pos, message);
    }

    /// Odoo logs a warning for each field of a model whose label another field already has. The
    /// definition of this module that decides a label is reported, against a label decided by
    /// another module or one this module loads earlier.
    fn duplicate_label(&self, out: &mut Out<'m>, path: &'m Path, fields: &ModelFields<'m>, own: &FieldFact) {
        if !warns_on_labels(self.series) {
            return;
        }
        let Some((label, key)) = fields.labels.iter().find_map(|l| match l.here {
            Some((def, key)) if std::ptr::eq(def, own) => Some((l, key)),
            _ => None,
        }) else {
            return;
        };
        let earlier = |o: &&Label<'m>| o.name != label.name && o.text == label.text && o.here.map(|h| h.1) < Some(key);
        let Some(other) = fields
            .labels
            .iter()
            .filter(earlier)
            .min_by_key(|o| (o.here.map(|h| h.1), o.name))
        else {
            return;
        };
        let message = format!(
            "'{}' has the label '{}' of field '{}' of {}, so Odoo logs a warning and users cannot tell them apart; give it another string",
            own.name, label.text, other.name, fields.model
        );
        out.push(path, "OD220", pos_of(own, "string"), message);
    }

    /// A field's label: a non-empty literal `string`, else `magic`, the label of the field Odoo
    /// adds under that name, else one derived from its name unless the field is related. It comes
    /// with the last definition of this module that decides it, if any. A `Fixed` magic field
    /// keeps its label even over a literal `string`, a `Kept` one reads `string` only from the
    /// definitions merged after it, and an `Unknown` one has none.
    fn label(&self, name: &'m str, field: &Field<'m>, magic: Option<&str>) -> Option<Label<'m>> {
        let (magic, after) = match magic.map(|text| self.magic_base(name, field, text)) {
            Some(MagicBase::Unknown) => return None,
            Some(MagicBase::Fixed(text)) => {
                return Some(Label {
                    text: text.to_owned(),
                    name,
                    here: None,
                });
            }
            Some(MagicBase::Kept(text, after)) => (Some(text), after),
            Some(MagicBase::Replaced) | None => (None, After::Every),
        };
        let keep = |d: &FieldDef<'m>| after.keeps(field, d);
        let (text, deciders) = match (field.get_where("string", keep), magic) {
            (Merged::Known(OptionValue::Str(s)), _) if !s.is_empty() => {
                (s.clone(), field.last(|d| keep(d) && d.2.option("string").is_some()))
            }
            (Merged::Unset, Some(text)) => (text.to_owned(), vec![]),
            (Merged::Unset, None) if field.get("related") == Merged::Unset => {
                (derived_label(name), field.first(|_| true))
            }
            _ => return None,
        };
        let here = self.decided_here(field, deciders);
        Some(Label { text, name, here })
    }

    /// The last of `deciders`, definitions of `field`, that this module gives the field's model,
    /// with its load key.
    fn decided_here(&self, field: &Field<'m>, deciders: Vec<usize>) -> Option<(&'m FieldFact, (usize, Pos))> {
        let me = self.index.by_name[self.module.name.as_str()];
        deciders
            .into_iter()
            .map(|i| &field.defs[i])
            .filter(|d| d.0 == me && d.1.model == field.model)
            .map(|d| (d.2, self.load_key(d)))
            .max_by_key(|(_, key)| *key)
    }

    /// What becomes of the field Odoo adds as `name`, labelled `text`, given the definitions of
    /// `field`. Before saas~14.4 setup adds `id` over every definition, and from saas~12.5 no
    /// other field that a class defines. Python mangles `__last_update` in a class body, so what
    /// the index records under that name is another field and never changes Odoo's.
    fn magic_base<'a>(&self, name: &str, field: &Field, text: &'a str) -> MagicBase<'a> {
        let era = magic_era(self.series);
        let early = matches!(era, MagicEra::RegistryMerge | MagicEra::Setup);
        match era {
            _ if name == "__last_update" || (early && name == "id") => MagicBase::Fixed(text),
            MagicEra::Setup => MagicBase::Replaced,
            MagicEra::RegistryMerge => self.registry_magic(name, field, text),
            MagicEra::Metaclass | MagicEra::Base => self.introduced_magic(era, name, field, text),
        }
    }

    /// What becomes of the field Odoo adds as `name` before saas~12.5, where a definition merges
    /// with the field of the registry class of each model the model inherits: `base` has
    /// `display_name`, and a model that logs access has the log fields. Where Odoo merges a
    /// definition of another model's class is not modelled.
    fn registry_magic<'a>(&self, name: &str, field: &Field, text: &'a str) -> MagicBase<'a> {
        let model = field.model;
        let logs = |(_, c): &(usize, &ClassFact)| c.model != model && c.model != "base" && self.log_access(&c.model);
        if field.defs.iter().any(|d| d.1.model != model) {
            MagicBase::Unknown
        } else if name == "display_name" || self.index.merged_classes(model, self.scope).iter().any(logs) {
            MagicBase::Kept(text, After::Every)
        } else {
            MagicBase::Replaced
        }
    }

    /// What becomes of the field Odoo adds as `name`, labelled `text`, given the definitions of
    /// `field`, from saas~14.4. The field Odoo adds as `id` sets no `string`, and from saas~18.1
    /// `BaseModel` defines `id` and `display_name` before every class, so any definition's `string`
    /// stands. The metaclass adds any other field to the introducing class only when that class
    /// does not define it, and a model listed before the model's own in `_inherit` merges after it.
    fn introduced_magic<'a>(&self, era: MagicEra, name: &str, field: &Field, text: &'a str) -> MagicBase<'a> {
        let model = field.model;
        let introducer = |d: &FieldDef| d.1.model == model && d.1.new_model;
        if name == "id" {
            MagicBase::Kept(text, After::Every)
        } else if field.defs.iter().any(introducer) {
            // From saas~18.1 this covers `display_name` too: `BaseModel`'s merges first, and the
            // introducer's definition gives the same label unless it is related without `string`,
            // which then stays unknown; deciding it there reports a pair with a mixin's field.
            MagicBase::Replaced
        } else if name == "display_name" && era == MagicEra::Base {
            MagicBase::Kept(text, After::Every)
        } else if field.defs.iter().any(|d| d.1.model != model) && self.index.inherits_ahead(model, self.scope) {
            MagicBase::Unknown
        } else {
            MagicBase::Kept(text, After::Extensions)
        }
    }

    /// The fields Odoo adds to `model`, with their labels. Before saas~14.4 every model gets `id`,
    /// `display_name` and `__last_update`, from saas~14.4 only a model that is not abstract, and
    /// from saas~18.1, where `BaseModel` defines the first two, every model gets those again.
    /// `__last_update` stops after 16.0 (`has_last_update`).
    fn magic_labels(&self, model: &str) -> Vec<(&'static str, &'static str)> {
        let era = magic_era(self.series);
        if era == MagicEra::Metaclass && self.index.kind(model, self.scope) == Some(ModelKind::Abstract) {
            return vec![];
        }
        let (last_update, logs) = (has_last_update(self.series), self.log_access(model));
        let added = |name: &str| match name {
            "id" | "display_name" => true,
            "__last_update" => last_update,
            _ => logs,
        };
        MAGIC_LABELS.iter().copied().filter(|(name, _)| added(name)).collect()
    }

    /// Whether Odoo adds the fields that log access to `model`: it has a table of its own, and no
    /// class of it in scope sets `_auto` or `_log_access` to anything but True.
    fn log_access(&self, model: &str) -> bool {
        let on = |c: &ClassFact, name: &str| c.attr(name).is_none_or(|a| a.value == OptionValue::Bool(true));
        self.index.kind(model, self.scope) != Some(ModelKind::Abstract)
            && self
                .index
                .classes(model)
                .iter()
                .all(|(mi, c)| !self.scope.sees(*mi) || (on(c, "_auto") && on(c, "_log_access")))
    }

    /// Odoo warns about a computed field whose dependency leads back to the field itself on
    /// another record, and makes it recursive. Each field is reported once per module, at the first
    /// such path. Abstract models get no dependencies, and from a transient model Odoo does not
    /// follow a path into a regular one.
    fn self_dependencies(
        &self,
        out: &mut Out<'m>,
        path: &'m Path,
        class: &ClassFact,
        fields: &ModelFields<'m>,
        reported: &mut FxHashSet<(&'m str, &'m str)>,
    ) {
        let kind = self.index.kind(&class.model, self.scope);
        if kind == Some(ModelKind::Abstract) {
            return;
        }
        let transient = kind == Some(ModelKind::Transient);
        for (method, paths) in &class.depends {
            for field in fields.fields.values().filter(|f| non_recursive_compute_of(f, method)) {
                let name = field.defs[0].2.name.as_str();
                if let Some(dep) = paths.iter().find(|p| self.leads_back(field, &p.value, transient))
                    && reported.insert((field.model, name))
                {
                    let message = format!(
                        "'{}' makes '{name}' depend on itself on other records, so Odoo logs a warning; declare '{name}' with recursive=True",
                        dep.value
                    );
                    out.push(path, "OD221", dep.pos, message);
                }
            }
        }
    }

    /// Whether a later segment of the dotted path names the field on its own model.
    fn leads_back(&self, field: &Field<'m>, path: &str, transient: bool) -> bool {
        let name = field.defs[0].2.name.as_str();
        let mut model = field.model.to_owned();
        for (i, segment) in path.split('.').enumerate() {
            if i > 0 && model == field.model && segment == name {
                return true;
            }
            let Ok(Some(FieldInfo {
                comodel: Some(next), ..
            })) = self.index.field(&model, segment, self.setup)
            else {
                return false;
            };
            if transient && self.index.kind(&next, self.scope) != Some(ModelKind::Transient) {
                return false;
            }
            model = next;
        }
        false
    }

    /// From saas~16.4 Odoo gives a relational field with `check_company` a domain on the comodel's
    /// `company_id`, through the comodel's `_check_company_domain`, which fails on a comodel without
    /// one. From 18.0 it builds that domain only for a model that has a company field, is
    /// `res.company`, or for a company-dependent field. Before saas~16.4 `_description_domain`
    /// hard-codes a domain on the comodel's `company_id` for a field without a domain of its own,
    /// which fails the same way, so a finding on such a field is an error, as every one is from
    /// saas~16.4.
    fn check_company(&self, out: &mut Out<'m>, path: &'m Path, field: &Field<'m>, own: &FieldFact) {
        if !RELATIONAL_TYPES.contains(&own.ftype.as_str())
            || !field.is("check_company", &OptionValue::Bool(true))
            || field.get("related") != Merged::Unset
            || !self.reported_at(field, own, |f| f.option("check_company").is_some())
        {
            return;
        }
        let Merged::Known(OptionValue::Str(comodel)) = field.get("comodel_name") else {
            return;
        };
        if !self.lacks_company(comodel)
            || (self.series.is_some_and(|s| s >= COMPANY_FIELD_DOMAIN) && !self.company_domain(field))
        {
            return;
        }
        let message = format!(
            "'{}' has check_company=True, but {comodel} has no company_id field to check; remove check_company",
            own.name
        );
        let diag = RawDiag::new("OD222", pos_of(own, "check_company"), message);
        out.diags.push((
            path,
            diag.with_severity(lacks_domain(field.get("domain")).then_some(Severity::Error)),
        ));
    }

    /// Whether the comodel is introduced in scope with no `company_id` anywhere, and nothing but
    /// `BaseModel` gives its `_check_company_domain`.
    fn lacks_company(&self, comodel: &str) -> bool {
        self.index.introduced(comodel, self.scope)
            && !self.index.hidden_parents(comodel, self.scope)
            && matches!(self.index.field(comodel, "company_id", self.scope), Err(None))
            && !self.index.defines_method(comodel, "_check_company_domain", true)
    }

    /// Whether Odoo, from 18.0, builds a company domain for the field rather than logging that it
    /// cannot.
    fn company_domain(&self, field: &Field<'m>) -> bool {
        field.model == "res.company"
            || field.is("company_dependent", &OptionValue::Bool(true))
            || ["company_id", "company_ids"]
                .iter()
                .any(|name| self.index.field(field.model, name, self.scope).is_ok())
    }
}

/// Whether Python takes a field's `domain` as false, so that Odoo before saas~16.4 gives the field
/// the comodel's `company_id` domain instead; an unreadable domain counts as its own.
fn lacks_domain(domain: Merged) -> bool {
    truth(domain) == Some(false)
}

/// Whether the field is computed by `method` with dependencies it takes from the method, and is
/// not declared recursive.
fn non_recursive_compute_of(field: &Field, method: &str) -> bool {
    matches!(field.get("compute"), Merged::Known(OptionValue::Str(m)) if m == method)
        && field.get("related") == Merged::Unset
        && field.get("depends") == Merged::Unset
        && matches!(
            field.get("recursive"),
            Merged::Unset | Merged::Known(OptionValue::Bool(false))
        )
}

/// Whether the field is required, when a literal tells.
fn required(field: &Field) -> Option<bool> {
    match field.get("required") {
        Merged::Unset => Some(false),
        Merged::Known(OptionValue::Bool(b)) => Some(*b),
        _ => None,
    }
}

/// Whether the field gives no ondelete: unset, or a false literal other than `""`, which unlike the
/// others has the `.lower()` Odoo calls on the value.
fn no_ondelete(field: &Field) -> bool {
    matches!(
        field.get("ondelete"),
        Merged::Unset | Merged::Known(OptionValue::Falsy | OptionValue::Bool(false))
    )
}

/// Whether the field's ondelete keeps the records it points to from going away under it.
fn kept_on_delete(field: &Field) -> Option<bool> {
    if no_ondelete(field) {
        return Some(false);
    }
    match field.get("ondelete") {
        Merged::Known(OptionValue::Str(policy)) => {
            Some(matches!(policy.to_lowercase().as_str(), "cascade" | "restrict"))
        }
        _ => None,
    }
}

/// Whether the field may delegate by `delegate`, which Odoo reads for its truth: a literal tells,
/// and any other value may.
fn may_delegate(field: &Field) -> bool {
    truth(field.get("delegate")) != Some(false)
}

/// The truth Python gives an attribute, for one whose default is false; None when only a run
/// tells.
fn truth(merged: Merged) -> Option<bool> {
    match merged {
        Merged::Unset => Some(false),
        Merged::Known(value) => value.truth(),
        Merged::Unknown => None,
    }
}

/// What a delegating field lacks of `required=True` and ondelete 'cascade' or 'restrict', or None
/// when it lacks neither. An attribute that is not a literal is not named, nor is an ondelete that
/// is false when `defaulted`: Odoo then picks one from `required`.
fn delegation_fix(field: &Field, defaulted: bool) -> Option<String> {
    let mut fix = vec![];
    if required(field) == Some(false) {
        fix.push("required=True");
    }
    if kept_on_delete(field) == Some(false) && !(defaulted && truth(field.get("ondelete")) == Some(false)) {
        fix.push("ondelete=\"cascade\"");
    }
    (!fix.is_empty()).then(|| fix.join(", "))
}

/// The values the field has before its definition `at` applies its `selection_add`, or None when a
/// definition computes them, or one that sets them may come before or after it or the last
/// `selection` list. Odoo replaces the values with each `selection` list it meets, the definition's
/// own included. `tuples` tells whether the series takes a tuple as a `selection` list.
fn earlier_values<'m>(field: &Field<'m>, at: usize, tuples: bool) -> Option<FxHashSet<&'m str>> {
    if let Some(own) = field.defs[at].2.option("selection") {
        return Some(own.value.listed(tuples)?.iter().map(String::as_str).collect());
    }
    let setters = earlier_setters(field, at)?;
    let base = last_list(field, &setters)?;
    let mut values = FxHashSet::default();
    for i in setters.into_iter().filter(|&i| i == base || field.before[base][i]) {
        selection_values(field.defs[i].2, tuples, &mut values)?;
    }
    Some(values)
}

/// The definitions that set the field's values before its definition `at`, or None when one may
/// also come after it, or one unpacks `**kwargs`.
fn earlier_setters(field: &Field, at: usize) -> Option<Vec<usize>> {
    let mut setters = vec![];
    for i in (0..field.defs.len()).filter(|&i| i != at && !field.before[at][i]) {
        let def = field.defs[i].2;
        let sets = def.option("selection").is_some() || def.option("selection_add").is_some();
        if def.splat || (sets && !field.before[i][at]) {
            return None;
        }
        if sets {
            setters.push(i);
        }
    }
    Some(setters)
}

/// The first value definition `at` adds as one item that the field does not have before it. When
/// `late`, Odoo looks the labels up once every definition has applied, so a value that a definition
/// certainly applied later may label is skipped.
fn new_unlabelled<'m>(field: &Field<'m>, at: usize, known: &FxHashSet<&str>, late: bool) -> Option<&'m str> {
    let new = |v: &&'m String| !known.contains(v.as_str()) && !(late && labelled_later(field, at, v));
    field.defs[at].2.unlabelled.iter().find(new).map(String::as_str)
}

/// Whether a definition of the same module certainly applied after definition `at` may label
/// `value`. Odoo sets the models up once each module has loaded, so one of a module that loads
/// later comes too late (18.0 `odoo/modules/loading.py:197-207`).
fn labelled_later(field: &Field, at: usize, value: &str) -> bool {
    let later = |i: &usize| field.before[at][*i] && field.defs[*i].0 == field.defs[at].0;
    (0..field.defs.len())
        .filter(later)
        .any(|i| may_label(field.defs[i].2, value))
}

/// Whether the definition may label `value` or drop it: it may set what it does not name, its
/// `selection` replaces the values, or its `selection_add` is no literal or gives `value` as a pair,
/// the only entry whose label Odoo keeps.
fn may_label(def: &FieldFact, value: &str) -> bool {
    let labels = |add: &Spanned<OptionValue>| add.value.listed(true).is_none() || def.paired.iter().any(|v| v == value);
    def.splat || def.option("selection").is_some() || def.option("selection_add").is_some_and(labels)
}

/// The setter whose `selection` list Odoo applies last, so that only it and the `selection_add` of
/// the setters after it count. None when no setter has a list, or no setter with a list is known
/// to come after every other setter.
fn last_list(field: &Field, setters: &[usize]) -> Option<usize> {
    let lists = |i: usize| field.defs[i].2.option("selection").is_some();
    let applied_last = |b: usize| {
        let placed = |s: usize| s == b || field.before[s][b] || (field.before[b][s] && !lists(s));
        setters.iter().all(|&s| placed(s))
    };
    setters.iter().copied().find(|&b| lists(b) && applied_last(b))
}

/// Whether Odoo refuses `text` for the Selection field of `defs`, which lists its values in full.
fn refuses_choice(series: Option<Series>, defs: &[FieldDef], text: &str, csv: bool) -> bool {
    listed_values(series, defs, csv)
        .is_some_and(|values| !values.contains(text) && !(csv && csv_label(defs, &values, text, series)))
}

/// The values `defs` list between them. None when one of them only tells a run, or none sets
/// `selection`, which leaves the base of a `selection_add` out of the index.
fn listed_values<'m>(series: Option<Series>, defs: &[FieldDef<'m>], csv: bool) -> Option<FxHashSet<&'m str>> {
    let tuples = csv || tuple_checked(series);
    let mut values = FxHashSet::default();
    for (_, _, def) in defs {
        if def.splat {
            return None;
        }
        selection_values(def, tuples, &mut values)?;
    }
    defs.iter().any(|d| d.2.option("selection").is_some()).then_some(values)
}

/// Adds the values of a definition's `selection` and `selection_add`. None when one is not a
/// literal list, or `selection` is a tuple and not `tuples`.
fn selection_values<'m>(def: &'m FieldFact, tuples: bool, values: &mut FxHashSet<&'m str>) -> Option<()> {
    for (name, reads_tuple) in [("selection", tuples), ("selection_add", true)] {
        if let Some(option) = def.option(name) {
            values.extend(option.value.listed(reads_tuple)?.iter().map(String::as_str));
        }
    }
    Some(())
}

/// Whether a write outside a CSV checks its value against a tuple `selection`. The import never
/// reads `_selection`: it asks the field for its values
/// (`odoo/addons/base/models/ir_fields.py:473` on 18.0), which a tuple gives in every series.
fn tuple_checked(series: Option<Series>) -> bool {
    series.is_some_and(|s| s < TUPLE_UNCHECKED || s >= TUPLE_CHECKED)
}

fn tuple_listed(series: Option<Series>) -> bool {
    series.is_some_and(|s| s >= TUPLE_LISTED)
}

fn lone_add_applied(series: Option<Series>) -> bool {
    series.is_some_and(|s| s < LONE_ADD_IGNORED)
}

fn labels_before_ondelete(series: Option<Series>) -> bool {
    series.is_some_and(|s| s >= UNLABELLED_LOOKUP)
}

fn labels_at_end(series: Option<Series>) -> bool {
    series.is_some_and(|s| s < LABELS_PER_DEFINITION)
}

fn tuple_add_refused(series: Option<Series>) -> bool {
    series.is_some_and(|s| s < TUPLE_ADDED)
}

/// Whether Odoo's import takes `cell` for a value of `defs`: it compares each value and each label,
/// from `CSV_ANY_CASE` in any case. A label only a run tells may be the cell.
fn csv_label(defs: &[FieldDef], values: &FxHashSet<&str>, cell: &str, series: Option<Series>) -> bool {
    let any_case = series.is_none_or(|s| s >= CSV_ANY_CASE);
    let same = |known: &str| known == cell || (any_case && known.to_lowercase() == cell.to_lowercase());
    let mut labels = defs.iter().flat_map(|d| &d.2.labels);
    values.iter().any(|v| same(v)) || labels.any(|l| l.as_deref().is_none_or(same))
}

/// Whether the module ships no file but its manifest, `__init__.py` and test scripts.
fn is_shell(index: &Index, mi: usize) -> bool {
    let module = &index.modules[mi];
    module.data.is_empty()
        && (0..module.js.len()).all(|fi| index.js_test(mi, fi))
        && module.templates.is_empty()
        && module
            .python
            .iter()
            .all(|f| f.path == module.manifest_path || f.rel == ROOT)
}

fn sets_parent_store(class: &ClassFact) -> bool {
    class
        .attr("_parent_store")
        .is_some_and(|a| a.value != OptionValue::Bool(false))
}

fn true_or_unset(class: &ClassFact, attr: &str) -> bool {
    class.attr(attr).is_none_or(|a| a.value == OptionValue::Bool(true))
}

/// What the table of a model holds for a name, as far as its stored fields tell.
enum Column<'m> {
    /// A column, or a field whose column the rule cannot tell.
    Present,
    Missing,
    NotStored,
    /// A field every model has, which the ORM computes, such as `display_name`.
    Computed,
    /// A log column of a model that does not log access.
    Unlogged,
    X2many(&'m str),
}

/// Why the table of a model has no column of a name.
enum Lack<'m> {
    NotStored,
    Computed,
    Unlogged,
    X2many(&'m str),
    /// A field of the parent model it names first, which the model reaches through `_inherits` by
    /// the field it names second.
    Delegated(&'m str, &'m str),
    /// No field of the name; the `<name>_id` field the model stores, when it has one.
    Undefined(Option<String>),
}

/// Methods and attributes that create the table or the view of a model with `_auto = False`.
const VIEW_MAKERS: &[&str] = &["init", "_auto_init", "_table_query", "_table_sql"];

/// OD224 on a qualified column a literal query names on the table of a model, which no stored
/// field of the model provides, or on a view whose columns its `init()` spells, which selects no
/// column of that name. The rule does not run for a module whose scope is partial, nor in upgrade
/// scripts, and reads only tables `column_model` or `view_model` accepts. A query that runs ahead
/// of the module's data, in a setup method or in the function `pre_init_hook` names, reads the
/// setup scope.
impl<'m> Ctx<'_, 'm> {
    fn sql_columns(&self, out: &mut Out<'m>, path: &'m Path, columns: &[SqlColumn]) {
        if self.partial {
            return;
        }
        let setup = Ctx {
            scope: self.setup,
            ..*self
        };
        let hook = self.module.manifest.pre_init_hook.as_deref();
        for column in columns {
            let in_hook = hook.is_some() && column.function.as_deref() == hook;
            let ctx = if column.before_data || in_hook { &setup } else { self };
            if let Some(message) = ctx.unknown_column(column) {
                out.push(path, "OD224", column.pos, message);
            }
        }
    }

    /// Whether `model` is the one model whose table may be `table`, introduced in scope, which
    /// takes that table there and has no parent the scan cannot see.
    fn owns_table(&self, model: &str, table: &str) -> bool {
        self.index.table_models(table) == [model]
            && self.index.table(model, self.scope).as_deref() == Some(table)
            && self.index.introduced(model, self.scope)
            && !self.index.hidden_parents(model, self.scope)
    }

    /// The model whose stored fields make up `table`: the one `owns_table` accepts, when Odoo builds
    /// the table from its fields rather than an SQL view or a table query.
    fn column_model(&self, table: &str) -> Option<&'m str> {
        let &[model] = self.index.table_models(table) else {
            return None;
        };
        let readable = self.owns_table(model, table) && self.has_table(model) && !self.table_query(model);
        readable.then_some(model)
    }

    /// The model whose view is `table`, the one `owns_table` accepts, with the view `view_of` reads.
    fn view_model(&self, table: &str) -> Option<(&'m str, &'m SqlView)> {
        let &[model] = self.index.table_models(table) else {
            return None;
        };
        let view = self.owns_table(model, table).then(|| self.view_of(model))??;
        Some((model, view))
    }

    /// Whether a class of `model` in scope gives it a `_table_query` or, from 20.0, a `_table_sql`.
    fn table_query(&self, model: &str) -> bool {
        self.some_class(model, |c| {
            c.methods.iter().any(|m| m == "_table_query" || m == "_table_sql")
        })
    }

    /// The message on a column no field gives, unless a module adds it by hand.
    fn unknown_column(&self, column: &SqlColumn) -> Option<String> {
        let head = format!("{}: {} has no such column", column.text, column.table);
        if let Some((model, view)) = self.view_model(&column.table) {
            let names = view.names.as_deref().unwrap_or_default();
            return (!names.contains(&column.column)).then(|| {
                format!(
                    "{head}, since the view init() creates for {model} selects none; name a column the view selects"
                )
            });
        }
        let model = self.column_model(&column.table)?;
        let name = column.column.as_str();
        let reason = match self.lack(model, &column.table, name)? {
            Lack::NotStored => {
                format!("{model}.{name} is not stored; set store=True on the field, or read it through the ORM")
            }
            Lack::Computed => format!("{model}.{name} is computed by the ORM, not stored; read it through the ORM"),
            Lack::Unlogged => format!(
                "{model}.{name} is not created, as {model} sets _log_access to False; drop it from the query, or log access on the model"
            ),
            Lack::X2many("One2many") => {
                format!("{model}.{name} is a One2many; join the table of its comodel on its inverse field")
            }
            Lack::X2many(ftype) => format!("{model}.{name} is a {ftype}; join its relation table"),
            Lack::Delegated(parent, via) => format!(
                "{name} is a field of {parent}, which {model} reaches through _inherits; join {} on {via}",
                self.parent_table(parent)
            ),
            Lack::Undefined(suggested) => format!("{model} has no field {name}; {}", fix_name(model, suggested)),
        };
        Some(format!("{head}, since {reason}"))
    }

    fn parent_table(&self, parent: &str) -> String {
        self.index
            .read_table(parent, self.scope)
            .unwrap_or_else(|| parent.replace('.', "_"))
    }

    /// Why the `table` of `model` has no column `name`, None when it has one or may have one: a
    /// module adds it by hand, one outside the scope defines the field, or an `ir.model.fields`
    /// record adds it.
    fn lack(&self, model: &'m str, table: &str, name: &str) -> Option<Lack<'m>> {
        if self.index.hand_made_column(model, table, name, self.scope) {
            return None;
        }
        match self.column(model, name) {
            Column::Present => None,
            Column::NotStored => Some(Lack::NotStored),
            Column::Computed => Some(Lack::Computed),
            Column::Unlogged => Some(Lack::Unlogged),
            Column::X2many(ftype) => Some(Lack::X2many(ftype)),
            Column::Missing => self.undefined_column(model, name),
        }
    }

    /// What a table lacks for a name no field of `model` in scope has, unless a module outside the
    /// scope defines it or an `ir.model.fields` record adds it.
    fn undefined_column(&self, model: &'m str, name: &str) -> Option<Lack<'m>> {
        if self.index.defines_field(model, name, self.scope, false) {
            return None;
        }
        if let Some((parent, via)) = self.delegated_field(model, name) {
            return Some(Lack::Delegated(parent, via));
        }
        let suggested = format!("{name}_id");
        let stored = matches!(self.column(model, &suggested), Column::Present)
            && self.index.defines_field(model, &suggested, self.scope, false);
        Some(Lack::Undefined(stored.then_some(suggested)))
    }

    /// What the table of `model` holds for `name`. Of the fields Odoo adds without a definition,
    /// `id`, the log columns where `logs_access` says so and `parent_path` under `_parent_store`
    /// are present, and `display_name`, and `__last_update` up to 16.0, are not stored. Present too
    /// are fields whose column depends on the series or on `attachment`, and an undefined name the
    /// merged `_inherits` may name, which Odoo creates or refuses the model over.
    fn column(&self, model: &'m str, name: &str) -> Column<'m> {
        if self.index.implicit_column(model, name)
            || self.index.log_column(name) && self.logs_access(model)
            || name == "parent_path" && self.some_class(model, sets_parent_store)
        {
            return Column::Present;
        }
        let mut defs = self.index.merged_fields(model, self.scope);
        defs.retain(|d| d.2.name == name);
        if defs.is_empty() {
            return match self.undefined(name) {
                Column::Missing if self.inherits_entry(model, name) != Some(false) => Column::Present,
                lack => lack,
            };
        }
        self.merge(model, defs)
            .map_or(Column::Present, |field| stored_column(&field))
    }

    /// What a name no field of the model defines is: a log column the model leaves out, a field the
    /// ORM computes, or nothing, which `__last_update` is after 16.0 or in an unknown series.
    fn undefined(&self, name: &str) -> Column<'m> {
        if self.index.log_column(name) {
            Column::Unlogged
        } else if self.index.magic_field(name) && (name != "__last_update" || has_last_update(self.series)) {
            Column::Computed
        } else {
            Column::Missing
        }
    }

    /// Whether Odoo gives the table of `model` its log columns. From saas~14.4 the metaclass adds
    /// them only to the class that introduces the model, so they are there unless every such class
    /// in scope sets `_log_access` to False. Before, classes merge into one whose last setting wins,
    /// and Odoo never drops a column, so they are missing only when the module introducing the
    /// model sets False and no class sets anything else. An unknown series misses them only when
    /// both rules agree, so no era reports a column its series has.
    fn logs_access(&self, model: &str) -> bool {
        if self.series.is_none() {
            return self.introduced_logs_access(model) || self.merged_logs_access(model);
        }
        match magic_era(self.series) {
            MagicEra::RegistryMerge | MagicEra::Setup => self.merged_logs_access(model),
            MagicEra::Metaclass | MagicEra::Base => self.introduced_logs_access(model),
        }
    }

    fn introduced_logs_access(&self, model: &str) -> bool {
        !self.some_class(model, |c| c.new_model) || self.some_class(model, |c| c.new_model && !unlogged(c))
    }

    fn merged_logs_access(&self, model: &str) -> bool {
        let classes = self.index.classes(model);
        let introducing = |mi: usize| classes.iter().any(|(m, c)| *m == mi && c.new_model);
        let unlogged_at_introduction = classes
            .iter()
            .any(|(mi, c)| self.scope.sees(*mi) && introducing(*mi) && unlogged(c));
        !unlogged_at_introduction || self.some_class(model, |c| c.attr("_log_access").is_some() && !unlogged(c))
    }

    /// The model `model` delegates to that has the field `name`, by a class or an `ir.model.fields`
    /// record, with the field that delegates to it: the last whose field the merged `_inherits` may
    /// still name, else the last. The pairs hold each merged class's `_inherits` in dict order, then
    /// its delegate-only parents, class after class (task 2327). Odoo collects the parents' fields in
    /// `_inherits` order, so a later parent's field replaces an earlier one's.
    fn delegated_field(&self, model: &str, name: &str) -> Option<(&'m str, &'m str)> {
        let classes = self.index.merged_classes(model, self.scope);
        let pairs: Vec<(&'m str, &'m str)> = classes
            .iter()
            .flat_map(|(_, c)| &c.inherits)
            .filter(|(parent, _)| {
                // `names_field` takes the parent's classes without `_inherits`, so a field a
                // grandparent declares in Python needs `field_defs`.
                !self.index.field_defs(parent, name, None).is_empty()
                    || self.index.names_field(parent, name, self.scope, true)
            })
            .map(|(parent, via)| (parent.as_str(), via.as_str()))
            .collect();
        let holds = |&&(_, via): &&(&str, &str)| self.inherits_entry(model, via) != Some(false);
        pairs.iter().rev().find(holds).or(pairs.last()).copied()
    }
}

/// The fix for a name no field of `model` has: its `_id` field, or else any stored field.
fn fix_name(model: &str, suggested: Option<String>) -> String {
    suggested.map_or_else(
        || format!("name the column of a stored field of {model}"),
        |field| format!("use {field}"),
    )
}

/// OD225 and OD226 on models built on an SQL view, and OD227 on the columns of constraint and index
/// definitions. They run where `registry` does.
impl<'m> Ctx<'_, 'm> {
    /// OD226 at the `_auto = False` of the class that introduces a model with a literal table that
    /// `view_made` finds nothing to create, unless the class is kept out of the registry.
    fn view_not_created(&self, out: &mut Out<'m>, path: &'m Path, class: &ClassFact) {
        let auto = class.attr("_auto").filter(|a| a.value == OptionValue::Bool(false));
        let Some(auto) = auto.filter(|_| class.new_model && class.registered()) else {
            return;
        };
        let model = class.model.as_str();
        let Some(table) = self.index.table(model, self.scope) else {
            return;
        };
        if self.view_made(model, &table) {
            return;
        }
        out.push(
            path,
            "OD226",
            auto.pos,
            format!(
                "_auto = False leaves {model} without a table, and nothing creates the view {table}; create it in init(), or drop _auto = False"
            ),
        );
    }

    /// Whether `model` needs no relation or something may give it `table`: no class of it or of a
    /// model it inherits has a field, `base` apart, so it stores nothing; a class of those
    /// `creates_view_of` the model; another model, or a field in scope that may be a stored
    /// Many2many, has that table; an indexed module creates a view of that name in Python or SQL;
    /// this module, not a dependency, creates a view it names at runtime; or a Many2many keeps its
    /// rows in a table the scan cannot name, as `unread_rows` reads it. `table_models` leaves out an
    /// abstract model.
    fn view_made(&self, model: &str, table: &str) -> bool {
        let mut chain = self.index.chain_read_from(model, self.scope);
        // Outside the scope a class of `base` may not be installed, so it neither runs its `init()`
        // nor reads as the parent of another class.
        chain.retain(|&(mi, c)| c.model != "base" || self.scope.sees(mi));
        let own = || chain.iter().filter(|(_, c)| c.model != "base");
        own().all(|(_, c)| c.fields.is_empty())
            || chain.iter().any(|&(mi, c)| self.creates_view_of(mi, c, &chain))
            || self.index.table_models(table) != [model]
            || self.index.relation_table(table, self.scope)
            || self.index.creates_view(table)
            || self.module.python.iter().any(|f| f.facts.creates_any_view)
            || self.unread_rows()
    }

    /// Whether class `c` of module `mi` may give its model's table: it defines `init()` or
    /// `_auto_init()`, sets a table query, creates a view whose whole name is `self._table`, or has
    /// a parent the scan does not read as a class of `chain`, the `chain_read_from` of the model
    /// without the classes of `base` out of scope. Odoo runs the `init()` of a class of `base` on
    /// every model of the registry (18.0 `odoo/modules/registry.py:597-598`, 20.0
    /// `odoo/orm/registry.py:842-843`).
    fn creates_view_of(&self, mi: usize, c: &ClassFact, chain: &[(usize, &'m ClassFact)]) -> bool {
        self.index.unread_parents(mi, c, chain, &c.plain_sources)
            || c.own_view
            || c.methods.iter().any(|m| VIEW_MAKERS.contains(&m.as_str()))
    }

    /// Whether a field that may be a Many2many keeps its rows in a table the scan cannot name, which
    /// may then be any: a field of this module's own classes that Odoo may store, or one in scope
    /// that it surely stores. A dependency's field Odoo may not store does not count: its `**kwargs`
    /// may hide a `related`, as `**related_employee_field(...)` does in 20.0
    /// `addons/hr/models/res_users.py:120` and `:154`, and counting it would silence every dependent.
    fn unread_rows(&self) -> bool {
        let unread = |f: &FieldFact| f.rows.as_ref().is_some_and(|r| r.unread) && f.may_be_stored();
        let classes = self.module.python.iter().flat_map(|f| &f.facts.classes);
        classes.flat_map(|c| &c.fields).any(unread) || self.index.stored_unread_rows(self.scope)
    }

    /// The view the `init()` of `model` creates, when its text spells the names of the columns. The
    /// model has no table nor table query, and the one class of it or of a model it inherits, in any
    /// indexed module, that defines `init()` is one of `model` in scope, which creates one view, on
    /// the table of the model or on a placeholder; none defines `_auto_init()`.
    fn view_of(&self, model: &'m str) -> Option<&'m SqlView> {
        if !self.viewed(model) {
            return None;
        }
        let chain = self.index.chain_classes(model);
        let defining = |method: &str| -> Vec<(usize, &'m ClassFact)> {
            chain
                .iter()
                .filter(|(_, c)| c.methods.iter().any(|m| m == method))
                .copied()
                .collect()
        };
        let [(module, class)] = defining("init")[..] else {
            return None;
        };
        let [view] = class.views.as_slice() else {
            return None;
        };
        let table = self.index.table(model, self.scope)?;
        let own = class.model == model && self.scope.sees(module) && defining("_auto_init").is_empty();
        let on_table = view.table.as_ref().is_none_or(|t| *t == table);
        (own && on_table && view.names.is_some()).then_some(view)
    }

    /// Whether `model` reads from a view: no class of it in scope is abstract, one sets
    /// `_auto = False`, and none gives it a table query.
    fn viewed(&self, model: &str) -> bool {
        let auto_false = |c: &ClassFact| c.attr("_auto").is_some_and(|a| a.value == OptionValue::Bool(false));
        self.every_class(model, |c| c.kind != ModelKind::Abstract)
            && self.some_class(model, auto_false)
            && !self.table_query(model)
    }

    /// OD225 on a field with a column, at its first definition, when the view of its model selects
    /// no column of its name.
    fn view_field(&self, out: &mut Out<'m>, path: &'m Path, fields: &ModelFields<'m>, own: &'m FieldFact) {
        let (Some(view), Some(field)) = (fields.view, fields.fields.get(own.name.as_str())) else {
            return;
        };
        let names = view.names.as_deref().unwrap_or_default();
        let first = self.first_def(field).is_some_and(|d| std::ptr::eq(d.2, own));
        if names.contains(&own.name) || !first || !has_certain_column(field) {
            return;
        }
        let (model, name) = (fields.model, own.name.as_str());
        out.push(
            path,
            "OD225",
            own.name_pos,
            format!(
                "{model}.{name} is stored, but the view {} selects no column {name} for it; select one AS {name} in init()",
                self.view_table(model, view)
            ),
        );
    }

    /// OD225 at the view `class` creates for its model, when the view selects no `id`, or no column
    /// for a field with a column that another module defines first, which `view_field` reports
    /// nowhere in this one.
    fn view_id(&self, out: &mut Out<'m>, path: &'m Path, class: &ClassFact, fields: &ModelFields<'m>) {
        let Some(view) = fields
            .view
            .filter(|v| class.views.iter().any(|own| std::ptr::eq(own, *v)))
        else {
            return;
        };
        let (model, table) = (fields.model, self.view_table(fields.model, view));
        let names = view.names.as_deref().unwrap_or_default();
        if !names.iter().any(|n| n == "id") {
            let message = format!(
                "the view {table} of {model} selects no id column, which every read of its records needs; select one AS id"
            );
            out.push(path, "OD225", view.pos, message);
        }
        for (name, module) in self.foreign_fields(fields, names) {
            let message = format!(
                "the view {table} of {model} selects no column {name}, which the stored field {model}.{name} of {module} needs; select one AS {name}"
            );
            out.push(path, "OD225", view.pos, message);
        }
    }

    /// The fields with a column of a model with a view that the view selects no column for and
    /// another module defines first, by name, with that module.
    fn foreign_fields(&self, fields: &ModelFields<'m>, names: &[String]) -> Vec<(&'m str, &'m str)> {
        let me = self.index.by_name[self.module.name.as_str()];
        let mut found: Vec<(&str, &str)> = fields
            .fields
            .iter()
            .filter(|(name, field)| !names.iter().any(|n| n == *name) && has_certain_column(field))
            .filter_map(|(&name, field)| {
                let (module, _, _) = self.first_def(field)?;
                (*module != me).then(|| (name, self.index.modules[*module].name.as_str()))
            })
            .collect();
        found.sort_unstable();
        found
    }

    fn view_table(&self, model: &str, view: &SqlView) -> String {
        view.table
            .clone()
            .or_else(|| self.index.table(model, self.scope))
            .unwrap_or_else(|| model.replace('.', "_"))
    }

    /// OD227 on each column a constraint or an index definition of `class` names that the table of
    /// its model lacks. Odoo reads `_sql_constraints` before 19.0 and the table objects from 19.0,
    /// and applies neither to a model without a table of its fields.
    fn definitions(&self, out: &mut Out<'m>, path: &'m Path, class: &'m ClassFact) {
        let model = class.model.as_str();
        if class.definitions.is_empty() || !self.has_table(model) || self.table_query(model) {
            return;
        }
        let Some(table) = self.index.table(model, self.scope) else {
            return;
        };
        for column in class
            .definitions
            .iter()
            .filter(|d| applies(d.source, self.series))
            .filter_map(|d| d.column.as_ref())
        {
            if let Some(reason) = self.definition_reason(model, &table, &column.value) {
                let message = format!("{}: {table} has no such column, since {reason}", column.value);
                out.push(path, "OD227", column.pos, message);
            }
        }
    }

    /// Why a definition cannot name `name` on the table of `model`, with the fix.
    fn definition_reason(&self, model: &'m str, table: &str, name: &str) -> Option<String> {
        Some(match self.lack(model, table, name)? {
            Lack::NotStored => {
                format!("{model}.{name} is not stored; set store=True on the field, or drop it from the definition")
            }
            Lack::Computed => format!("{model}.{name} is computed by the ORM, not stored; drop it from the definition"),
            Lack::Unlogged => format!(
                "{model}.{name} is not created, as {model} sets _log_access to False; drop it from the definition, or log access on the model"
            ),
            Lack::X2many(ftype) => {
                format!("{model}.{name} is a {ftype}, which has no column; drop it from the definition")
            }
            Lack::Delegated(parent, _) => format!(
                "{name} is a field of {parent}, which {model} reaches through _inherits; declare the definition on {parent}"
            ),
            Lack::Undefined(suggested) => format!("{model} has no field {name}; {}", fix_name(model, suggested)),
        })
    }
}

/// Whether Odoo applies the definitions of `source` in `series`, or may when it is unknown.
fn applies(source: DefinitionSource, series: Option<Series>) -> bool {
    let modern = series.map(|s| s >= Series { major: 19, minor: 0 });
    match source {
        DefinitionSource::SqlConstraints => modern != Some(true),
        DefinitionSource::TableObject => modern != Some(false),
    }
}

fn company_dependent(field: &Field) -> bool {
    !matches!(
        field.get("company_dependent"),
        Merged::Unset | Merged::Known(OptionValue::Bool(false))
    )
}

/// Whether a merged field has a column: x2many fields and fields not stored have none, and the
/// column of a Binary or a company-dependent field depends on `attachment` or on the series.
fn stored_column<'m>(field: &Field<'m>) -> Column<'m> {
    let ftype = field.ftype();
    match ftype {
        "One2many" | "Many2many" => Column::X2many(ftype),
        "Binary" | "Image" => Column::Present,
        _ if company_dependent(field) => Column::Present,
        _ if field.stored() == Some(false) => Column::NotStored,
        _ => Column::Present,
    }
}

/// Whether a merged field certainly has a column: it is stored, its column does not depend on
/// `attachment` or the series, as `stored_column` says, and its type is read, as an unread one may
/// be an x2many.
fn has_certain_column(field: &Field) -> bool {
    let ftype = field.ftype();
    let typed = !matches!(ftype, "One2many" | "Many2many" | "Binary" | "Image" | UNREAD_TYPE);
    typed && !company_dependent(field) && field.stored() == Some(true)
}

/// What a public or portal user reaches of a field through an access row: OD403 stores into an
/// unsanitized Html field, OD404 reads a secret.
#[derive(Clone, Copy)]
enum Exposure {
    Html,
    Secret,
}

impl Exposure {
    const ALL: [Self; 2] = [Self::Html, Self::Secret];

    fn code(self) -> &'static str {
        match self {
            Self::Html => "OD403",
            Self::Secret => "OD404",
        }
    }

    fn kind(self) -> grants::Kind {
        match self {
            Self::Html => grants::stores,
            Self::Secret => grants::reads,
        }
    }

    /// What an access row lets its users do to the model, as the message says it.
    fn verb(self) -> &'static str {
        match self {
            Self::Html => "write",
            Self::Secret => "read",
        }
    }
}

/// The options that turn the sanitizer of an Html field off, all on by default.
const SANITIZE_OPTIONS: [&str; 3] = ["sanitize", "sanitize_tags", "sanitize_attributes"];

/// The last words of a field name that say it holds a secret. `signature`, which OD131 counts, is
/// mostly the text of an email signature here.
const SECRET_WORDS: [&str; 3] = ["password", "token", "secret"];

fn sets_sanitize(own: &FieldFact) -> bool {
    SANITIZE_OPTIONS.iter().any(|o| own.option(o).is_some())
}

/// Whether a field name says it holds a secret. `access_token` is the one portal links carry, which
/// the portal user who follows them may read.
fn secret_name(name: &str) -> bool {
    let word = python::last_word(name).unwrap_or_default();
    name != "access_token"
        && (SECRET_WORDS.iter().any(|w| word.eq_ignore_ascii_case(w)) || name.to_ascii_lowercase().ends_with("api_key"))
}

/// The option, and how it is spelled, that leaves an Html field unsanitized. `'email_outgoing'`
/// turns the tags and the attributes off unless the field sets them (18.0 `odoo/fields.py:2187`,
/// 20.0 `odoo/orm/fields_textual.py:628`).
fn unsanitized(field: &Field) -> Option<(&'static str, &'static str)> {
    let off = |name: &str| field.get(name) != Merged::Unset && truth(field.get(name)) == Some(false);
    let on = |name: &str| truth(field.get(name)) == Some(true);
    let outgoing = matches!(field.get("sanitize"), Merged::Known(OptionValue::Str(s)) if s == "email_outgoing");
    if off("sanitize") {
        Some(("sanitize", "sanitize=False"))
    } else if outgoing && !(on("sanitize_tags") && on("sanitize_attributes")) {
        Some(("sanitize", "sanitize='email_outgoing'"))
    } else if off("sanitize_tags") {
        Some(("sanitize_tags", "sanitize_tags=False"))
    } else {
        off("sanitize_attributes").then_some(("sanitize_attributes", "sanitize_attributes=False"))
    }
}

/// OD403 and OD404: a field public or portal users reach through an access row. The module that
/// decides the field reports it at the field, given a row in scope; else the module whose row first
/// lets them at the model reports it at the row.
impl<'m> Ctx<'_, 'm> {
    fn exposure(&self, out: &mut Out<'m>, path: &'m Path, field: &Field<'m>, own: &'m FieldFact) {
        for exposure in Exposure::ALL {
            let Some((option, why)) = self.exposed(field, exposure) else {
                continue;
            };
            let decides = match exposure {
                Exposure::Html => self.reported_at(field, own, sets_sanitize),
                Exposure::Secret => self.introduces(field, own),
            };
            let grant = self.grants.public(field.model, exposure.kind()).next();
            if let Some(grant) = grant.filter(|_| decides) {
                let reach = format!("{} can {} {}", grant.whom(), exposure.verb(), field.model);
                let message = exposure_message(exposure, field, &own.name, why, &reach);
                out.push(
                    path,
                    exposure.code(),
                    option.map_or(own.pos, |o| pos_of(own, o)),
                    message,
                );
            }
        }
    }

    /// What exposes `field` to a user who can reach its model, as the option at fault and its
    /// spelling. None for a field `groups` limits, a related one, or one of a transient model.
    fn exposed(&self, field: &Field<'m>, exposure: Exposure) -> Option<(Option<&'static str>, &'static str)> {
        let transient = self.index.kind(field.model, self.scope) == Some(ModelKind::Transient);
        if transient || field.get("groups") != Merged::Unset || field.get("related") != Merged::Unset {
            return None;
        }
        let ftype = field.ftype();
        match exposure {
            Exposure::Html if ftype == "Html" && self.writable(field) => {
                unsanitized(field).map(|(option, why)| (Some(option), why))
            }
            Exposure::Secret if self.secret(field, ftype) => Some((None, "")),
            _ => None,
        }
    }

    /// Whether a write reaches the field's value: a compute without an inverse drops it.
    fn writable(&self, field: &Field<'m>) -> bool {
        truth(field.get("compute")) == Some(false) || field.get("inverse") != Merged::Unset
    }

    /// Whether the field stores a secret where its model's readers see it. `res.users` hides its
    /// own from other users (18.0 `odoo/addons/base/models/res_users.py:580-585`).
    fn secret(&self, field: &Field<'m>, ftype: &str) -> bool {
        let name = field.defs.first().map_or("", |d| d.2.name.as_str());
        matches!(ftype, "Char" | "Text")
            && field.model != "res.users"
            && secret_name(name)
            && field.stored() == Some(true)
    }

    /// OD403 and OD404 at the public rows of `file` that first let public or portal users at a model
    /// whose field another module decides.
    fn exposing_rows(&self, out: &mut Out<'m>, file: &'m SourceFile<DataFacts>) {
        if self.partial {
            return;
        }
        for exposure in Exposure::ALL {
            let mut granted: Vec<(&'m str, &Grant<'m>)> = self.grants.introduced_in(self.mi, exposure.kind()).collect();
            granted.retain(|(_, g)| g.path == file.path);
            granted.sort_by_key(|(model, _)| *model);
            for (model, grant) in granted {
                self.exposing_row(out, exposure, model, grant);
            }
        }
    }

    fn exposing_row(&self, out: &mut Out<'m>, exposure: Exposure, model: &'m str, grant: &Grant<'m>) {
        if !self.index.introduced(model, self.scope) || self.index.hidden_parents(model, self.scope) {
            return;
        }
        let fields = self.model_fields(model);
        let mut names: Vec<&&'m str> = fields.fields.keys().collect();
        names.sort();
        for name in names {
            let field = &fields.fields[*name];
            let Some((_, why)) = self
                .exposed(field, exposure)
                .filter(|_| self.decided_elsewhere(field, exposure))
            else {
                continue;
            };
            let reach = format!("this row lets {} {} {model}", grant.whom(), exposure.verb());
            let message = exposure_message(exposure, field, name, why, &reach);
            out.push(grant.path, exposure.code(), grant.row.pos, message);
        }
    }

    /// Whether another module decides what exposes `field`, a field of the model's own classes: a
    /// field only a mixin defines is left out on either side.
    fn decided_elsewhere(&self, field: &Field<'m>, exposure: Exposure) -> bool {
        let me = self.index.by_name[self.module.name.as_str()];
        let decided_here = match exposure {
            Exposure::Html => field.defs.iter().any(|d| d.0 == me && sets_sanitize(d.2)),
            Exposure::Secret => field.defs.iter().all(|d| d.0 == me),
        };
        !decided_here && field.defs.iter().any(|d| d.1.model == field.model)
    }
}

/// The message of OD403 or OD404, where `reach` says who reaches the model and how.
fn exposure_message(exposure: Exposure, field: &Field, name: &str, why: &str, reach: &str) -> String {
    let model = field.model;
    match exposure {
        Exposure::Html => format!(
            "Html field '{name}' of {model} is not sanitized ({why}) and {reach}, so they can store {} for whoever opens the record; keep the sanitizer on, or give the field groups",
            unsanitized_markup(why)
        ),
        Exposure::Secret => format!(
            "'{name}' of {model} holds a secret and has no groups, and {reach}, so they can read it over RPC; give the field groups, such as base.group_system"
        ),
    }
}

/// What an Html field stores that its sanitizer would remove, by the option at fault. Only
/// `sanitize=False` skips the cleaner, whose defaults strip script and event handlers whatever the
/// other options say (18.0 `odoo/tools/mail.py:328-365`).
fn unsanitized_markup(why: &str) -> &'static str {
    match why {
        "sanitize=False" => "script that runs",
        "sanitize_attributes=False" => "attributes the sanitizer would strip (not event handlers)",
        _ => "style, base and SVG markup that restyles the page or redirects its links",
    }
}

/// What the writes of a rule leave it holding, folded in load order.
struct RuleState<'m> {
    /// The last domain written, None when no write gives one.
    domain: Option<&'m ActionValue>,
    /// The groups, as full XML ids, the rule certainly holds.
    groups: Vec<String>,
    perms: [Flag; 4],
    active: Option<bool>,
}

impl<'m> RuleState<'m> {
    fn of(index: &Index<'m>, writes: &[Placed<&'m RuleFact>]) -> Self {
        let mut state = Self {
            domain: None,
            groups: vec![],
            perms: [Flag::Unset; 4],
            active: None,
        };
        for write in writes {
            let fact = write.fact;
            if !matches!(fact.domain, ActionValue::Unset) {
                state.domain = Some(&fact.domain);
            }
            // A write only a run tells may remove any group.
            if fact.groups.opaque || !fact.groups.keeps {
                state.groups.clear();
            }
            let module = &index.modules[write.module].name;
            state
                .groups
                .extend(fact.groups.added.iter().map(|g| full_id(module, g)));
            for (held, flag) in state.perms.iter_mut().zip(fact.perms) {
                if flag != Flag::Unset {
                    *held = flag;
                }
            }
            state.active = fact.active.or(state.active);
        }
        state
    }

    /// How the domain holds every record, if it does. `ir.rule` reads a domain it lacks or that is
    /// false as none (18.0 `odoo/addons/base/models/ir_rule.py:160,170`), which the parsers give as
    /// an empty literal. An empty one is how an `ir.access` row grants without a restriction, so only
    /// a written `TRUE_LEAF` counts there.
    fn every_record(&self, access: bool) -> Option<&'static str> {
        match self.domain {
            None => (!access).then_some("is empty"),
            Some(ActionValue::Literal(text)) => holds_every_record(&text.value, access),
            _ => None,
        }
    }
}

/// How a domain written as `text` holds every record, if it does.
fn holds_every_record(text: &str, access: bool) -> Option<&'static str> {
    match domain::always_true(text) {
        Some(leaves) if leaves > 0 => Some("is always true"),
        _ if access => None,
        Some(_) => Some("is empty"),
        None => text.is_empty().then_some("is empty"),
    }
}

/// The last of `writes` that gives the rule a `model_id`.
fn model_write<'w, 'm>(writes: &'w [Placed<&'m RuleFact>]) -> Option<&'w Placed<&'m RuleFact>> {
    writes.iter().rev().find(|w| w.fact.model.is_given())
}

/// Whether a write to a rule sets what decides whom it lets at which records.
fn sets_reach(fact: &RuleFact) -> bool {
    let groups = &fact.groups;
    !matches!(fact.domain, ActionValue::Unset)
        || !matches!(fact.model, ActionValue::Unset)
        || groups.opaque
        || !groups.keeps
        || !groups.added.is_empty()
        || fact.perms.iter().any(|p| *p != Flag::Unset)
        || fact.active.is_some()
}

/// The operations of `Perms` in their order, as messages name them, and the grant of each.
const OPERATIONS: [(&str, grants::Kind); 4] = [
    ("read", |p| p.read),
    ("write", |p| p.write),
    ("create", |p| p.create),
    ("unlink", |p| p.unlink),
];

/// OD405, OD406 and OD407, on what the records of `ir.rule` and `ir.access` hold.
impl<'m> Ctx<'_, 'm> {
    /// OD405 on the last write of this module to a rule for public or portal users whose domain
    /// holds every record, naming the first of its public groups that reaches an operation. A later
    /// write of the module may narrow it, and one of a module that depends on it is not this
    /// module's to report.
    fn public_rule(&self, out: &mut Out<'m>, path: &'m Path, rule: &'m RuleFact) {
        if !self.reads_rules(rule) || !self.last_write_here(rule) {
            return;
        }
        let writes = self.rule_state(rule);
        let state = RuleState::of(self.index, &writes);
        let Some(model) = self.rule_model(&writes).filter(|_| state.active != Some(false)) else {
            return;
        };
        let Some(why) = state.every_record(rule.access) else {
            return;
        };
        let reached = state
            .groups
            .iter()
            .filter(|g| grants::public_group(g, self.series))
            .find_map(|g| {
                let ops = self.reached_operations(&state, model, g, rule.access);
                (!ops.is_empty()).then_some((g, ops))
            });
        let Some((group, ops)) = reached else {
            return;
        };
        let what = if rule.access { "ir.access record" } else { "rule" };
        let message = format!(
            "this {what} gives {group} {} on every record of {model}, as its domain {why}; narrow the domain to the records those users own",
            ops.join(", ")
        );
        let pos = match &rule.domain {
            ActionValue::Literal(text) => text.pos,
            _ => rule.pos,
        };
        out.push(path, "OD405", pos, message);
    }

    /// Whether `rule` is the last write of this module to its record that the scope loads, of a
    /// module that writes what OD405 reads: one that only renames the rule leaves it to the others.
    fn last_write_here(&self, rule: &'m RuleFact) -> bool {
        let Some(writes) = self.record_rule_writes(rule) else {
            return true;
        };
        let here: Vec<_> = writes
            .iter()
            .filter(|w| w.module == self.mi && self.scope.loads(w))
            .collect();
        here.last()
            .is_none_or(|w| std::ptr::eq(w.fact, rule) && here.iter().any(|w| sets_reach(w.fact)))
    }

    /// The operations a rule for `group` opens on every record. An `ir.access` record grants them
    /// itself; an `ir.rule` only lets through what an access row grants the group, all of them when
    /// it names none. Every public grant reaches a rule for everyone, whose group holds them all.
    fn reached_operations(&self, state: &RuleState<'m>, model: &str, group: &str, access: bool) -> Vec<&'static str> {
        let granted = |flag: Flag| flag == Flag::Set(true) || (!access && flag == Flag::Unset);
        let to_group = |g: &Grant| {
            group == grants::EVERYONE || g.group.as_deref().is_none_or(|g| g == group || g == grants::EVERYONE)
        };
        let reached = |kind| access || self.grants.public(model, kind).any(to_group);
        let ops = OPERATIONS.iter().zip(state.perms);
        ops.filter(|((_, kind), flag)| granted(*flag) && reached(*kind))
            .map(|((name, _), _)| *name)
            .collect()
    }

    /// OD406 on a write that leaves a rule with every `perm_*` false, which the CHECK of `ir.rule`
    /// refuses as it writes the row, whatever the writes after it give.
    fn rule_without_permission(&self, out: &mut Out<'m>, path: &'m Path, rule: &'m RuleFact) {
        if rule.access || rule.perms.iter().all(|p| *p == Flag::Unset) {
            return;
        }
        if self.without_permission(&self.rule_upto(rule)) {
            let message = "perm_read, perm_write, perm_create and perm_unlink are all false here, which the CHECK of ir.rule refuses, so the file fails to load; leave the operations the rule restricts true";
            out.push(path, "OD406", rule.pos, message);
        }
    }

    /// OD407 on each field the domain of `rule` filters reads on that no index serves. Only a read
    /// rule joins the query; the others filter fetched ids in Python (18.0 `odoo/models.py:4494-4497`).
    fn rule_index(&self, out: &mut Out<'m>, path: &'m Path, rule: &'m RuleFact) {
        let ActionValue::Literal(text) = &rule.domain else {
            return;
        };
        let Some(model) = self.read_rule_model(rule).filter(|m| self.indexed_table(m)) else {
            return;
        };
        let who = match (&rule.id, rule.access) {
            (Some(id), false) => format!("record rule {}", full_id(&self.module.name, id)),
            (Some(id), true) => format!("ir.access record {}", full_id(&self.module.name, id)),
            (None, false) => "a record rule".to_owned(),
            (None, true) => "an ir.access record".to_owned(),
        };
        for terms in domain::served_fields(&text.value) {
            if self.unindexed_field(model, &terms) {
                let field = &terms.field;
                let message = format!(
                    "{model}.{field} has no index, yet {who} filters reads of {model} on it; add index=True to the field"
                );
                out.push(path, "OD407", text.pos, message);
            }
        }
    }

    /// The model whose reads `rule` filters with its own domain, as every write the scope loads
    /// leaves it, whichever module makes it: an active record that applies to reads, in a series
    /// that reads its model, whose last domain is the one `rule` writes.
    fn read_rule_model(&self, rule: &'m RuleFact) -> Option<&'m str> {
        let writes: Vec<_> = match self.record_rule_writes(rule) {
            Some(writes) => writes.iter().filter(|w| self.scope.loads(w)).copied().collect(),
            None => vec![self.own(rule)],
        };
        let last = writes
            .iter()
            .rev()
            .find(|w| !matches!(w.fact.domain, ActionValue::Unset));
        let state = RuleState::of(self.index, &writes);
        let live = state.active != Some(false) && state.perms[0] != Flag::Set(false);
        let holds = last.is_some_and(|w| std::ptr::eq(w.fact, rule));
        (self.reads_rules(rule) && live && holds)
            .then(|| self.rule_model(&writes))
            .flatten()
    }

    /// Whether the registry builds the table of `model` from its fields and keeps its rows: no
    /// table query, transient vacuum or `init()` that may index it by hand, and no parent the scan
    /// cannot read that may give the field. A class from a file that does not parse counts as
    /// such a parent, as its `_inherit` is unknown. Odoo calls `init()` through the MRO, so a
    /// mixin's counts (18.0 `odoo/modules/registry.py:598`).
    fn indexed_table(&self, model: &str) -> bool {
        let init = |c: &ClassFact| c.methods.iter().any(|m| m == "init");
        self.has_table(model)
            && !self.table_query(model)
            && !self.some_class(model, |c| c.kind == ModelKind::Transient)
            && !self.some_merged_class(model, init)
            && !self.index.hidden_field_parents(model, self.scope)
    }

    /// Whether `name` of `model` is a stored column of a type an index serves, which neither the
    /// field nor a definition of the model indexes. Odoo skips the btree of a translated field
    /// (18.0 `odoo/modules/registry.py:625-659`).
    fn unindexed_field(&self, model: &'m str, terms: &domain::Served) -> bool {
        let name = terms.field.as_str();
        let Some(field) = self.merged(model, name) else {
            return false;
        };
        let ftype = field.ftype();
        let unindexed = has_certain_column(&field)
            && INDEX_SERVED_TYPES.contains(&ftype)
            && self.untranslated(model, &field, ftype)
            && truth(field.get("index")) == Some(false);
        unindexed && self.served_path(model, &field, ftype, terms) && !self.defined_index(model, name)
    }

    /// Whether the field certainly holds no translations: its `translate` is false, or unset on a
    /// field other than a Char, or on a Char related to one that holds none, as only a string
    /// field takes its target's (18.0 `odoo/fields.py:1814`).
    fn untranslated(&self, model: &str, field: &Field<'m>, ftype: &str) -> bool {
        match field.get("translate") {
            Merged::Unset if ftype != "Char" => true,
            Merged::Unset => match field.get("related") {
                Merged::Unset => true,
                Merged::Known(OptionValue::Str(path)) => self.untranslated_target(model, path, RELATED_HOPS),
                _ => false,
            },
            own => truth(own) == Some(false),
        }
    }

    /// Whether every definition of the field `path` of `model` ends on holds no translations,
    /// following a related one at most `hops` more times. False when the path does not resolve.
    fn untranslated_target(&self, model: &str, path: &str, hops: usize) -> bool {
        let (target, last) = match path.rsplit_once('.') {
            Some((head, last)) => (self.index.path_comodel(model, head, self.scope), last),
            None => (Some(model.to_owned()), path),
        };
        let Some(target) = target else {
            return false;
        };
        let defs = self.index.field_defs(&target, last, Some(self.scope));
        let own = |def: &FieldFact| match (def.option("translate"), def.option("related")) {
            (Some(o), _) => matches!(o.value, OptionValue::Bool(false) | OptionValue::Falsy),
            (None, None) => true,
            (None, Some(r)) => match &r.value {
                OptionValue::Str(next) if hops > 0 => self.untranslated_target(&target, next, hops - 1),
                _ => false,
            },
        };
        !defs.is_empty() && defs.iter().all(|(_, _, d)| !d.splat && own(d))
    }

    /// Whether a term of `terms` filters the column, on a Many2one only with its comodel known.
    /// Only a relational field takes a dotted path (18.0 `odoo/osv/expression.py:387-390`), which
    /// reaches the column through an `IN` unless the field joins, as `any` on a Many2one does under
    /// `auto_join` (`:1137-1150`).
    fn served_path(&self, model: &'m str, field: &Field<'m>, ftype: &str, terms: &domain::Served) -> bool {
        let name = field.defs.first().map_or("", |d| d.2.name.as_str());
        let comodel = self
            .index
            .field(model, name, self.scope)
            .ok()
            .flatten()
            .and_then(|i| i.comodel);
        if ftype == "Many2one" && comodel.is_none() {
            return false;
        }
        let own = comodel.as_deref() == Some(model);
        terms.plain
            || self.hierarchy_column(model, name, own, terms)
            || terms.through && ftype == "Many2one" && !self.joins(model, field, name)
    }

    /// Whether a `child_of` or `parent_of` term of `terms` on `name` filters its column. On a
    /// Many2one to the model itself (`own`), `parent_of` reads the field to walk up (18.0
    /// `odoo/osv/expression.py:947,1366-1368`), and `child_of` may match `parent_path` (`:889-896`).
    fn hierarchy_column(&self, model: &str, name: &str, own: bool, terms: &domain::Served) -> bool {
        terms.children && !(own && self.matches_parent_path(model, name)) || terms.parents && !own
    }

    /// Whether `child_of` on `name`, a Many2one to `model` itself, matches `parent_path` rather
    /// than the column: `_parent_store` may be true, and the series matches it on `name`.
    fn matches_parent_path(&self, model: &str, name: &str) -> bool {
        let is_parent = || self.parent_names(model).is_none_or(|names| names.contains(&name));
        let stores = self.last_attrs(model, "_parent_store");
        stores.iter().any(|a| a.value != OptionValue::Bool(false)) && parent_path_children(self.series, is_parent())
    }

    /// The fields `_parent_name` may name on `model`, `parent_id` when no class sets it. None when
    /// one of the values `last_attrs` gives is one the scan cannot read.
    fn parent_names(&self, model: &str) -> Option<Vec<&'m str>> {
        let mut names = vec![];
        for attr in self.last_attrs(model, "_parent_name") {
            match &attr.value {
                OptionValue::Str(name) => names.push(name.as_str()),
                _ => return None,
            }
        }
        if names.is_empty() {
            names.push("parent_id");
        }
        Some(names)
    }

    /// The values of class attribute `attr` that `model` may end with: that of each class merged
    /// into it that sets the attribute and no class merged after it overrides.
    fn last_attrs(&self, model: &str, attr: &str) -> Vec<&'m Spanned<OptionValue>> {
        self.last_attrs_of(model, attr, &self.index.merged_classes(model, self.scope))
    }

    /// `last_attrs` among `classes` alone, some of those merged into `model`.
    fn last_attrs_of(
        &self,
        model: &str,
        attr: &str,
        classes: &[(usize, &'m ClassFact)],
    ) -> Vec<&'m Spanned<OptionValue>> {
        let sets = |&(mi, c): &(usize, &'m ClassFact)| c.attr(attr).map(|a| (mi, c, a));
        let set: Vec<_> = classes.iter().filter_map(sets).collect();
        let overridden = |&(mi, class, at): &(usize, &ClassFact, &Spanned<OptionValue>)| {
            set.iter().any(|&(mj, other, by)| {
                self.index
                    .merges_before(model, (mi, class, at.pos), (mj, other, by.pos), self.scope)
            })
        };
        set.iter().filter(|t| !overridden(t)).map(|&(_, _, a)| a).collect()
    }

    /// Whether a term through the Many2one `name` may join its comodel: `auto_join`,
    /// `bypass_search_access` or `delegate` may be true, or an `_inherits` entry may name it,
    /// which implies them (20.0 `odoo/orm/fields_relational.py:250-254`).
    fn joins(&self, model: &str, field: &Field<'m>, name: &str) -> bool {
        let options = ["auto_join", "bypass_search_access", "delegate"];
        let entry = |c: &&ClassFact| c.inherits_unknown || c.inherits.iter().any(|(_, f)| f == name);
        options.iter().any(|o| truth(field.get(o)) != Some(false))
            || self
                .index
                .merged_classes(model, self.scope)
                .iter()
                .any(|(_, c)| entry(c))
    }

    /// Whether a constraint or index definition Odoo applies in this series names column `name`
    /// of `model`, on the model or a model it inherits. Odoo merges those of every base by key, a
    /// later one replacing an earlier one of its key (18.0 `odoo/models.py:826-843`, 20.0
    /// `odoo/orm/model_classes.py:489-494`), so one counts unless one of its key certainly follows.
    fn defined_index(&self, model: &str, name: &str) -> bool {
        let merged = self.index.merged_classes(model, self.scope);
        let applied = |&(mi, c): &(usize, &'m ClassFact)| {
            let applies = |d: &&'m Definition| applies(d.source, self.series);
            c.definitions.iter().filter(applies).map(move |d| (mi, c, d))
        };
        let defs: Vec<_> = merged.iter().flat_map(applied).collect();
        let replaced = |(mi, c, d): (usize, &ClassFact, &Definition)| {
            let same = |e: &Definition| e.source == d.source && e.key.is_some() && e.key == d.key;
            defs.iter().any(|&(mj, other, e)| {
                same(e)
                    && self
                        .index
                        .merges_before(model, (mi, c, d.at), (mj, other, e.at), self.scope)
            })
        };
        let names = |d: &Definition| d.column.as_ref().is_some_and(|c| c.value == name);
        defs.iter().any(|&t| names(t.2) && !replaced(t))
    }
}

/// How many related fields `Ctx::untranslated` follows before it gives up on a chain.
const RELATED_HOPS: usize = 8;

/// The first series whose `child_of` matches `parent_path` only on the `_parent_name` field, and
/// searches the column of any other (`5ef007a2116e`, in saas~18.1; 20.0
/// `odoo/orm/domains.py:1874,1893`). 18.0 matches it on any Many2one to the model itself
/// (`odoo/osv/expression.py:889-896`).
const CHILD_OF_PARENT_NAME: Series = Series { major: 18, minor: 1 };

/// Whether `child_of` on a Many2one to a `_parent_store` model itself matches `parent_path` in
/// `series` rather than the column: an unknown series may.
fn parent_path_children(series: Option<Series>, is_parent: bool) -> bool {
    is_parent || series.is_none_or(|s| s < CHILD_OF_PARENT_NAME)
}

/// The field types whose column a btree index serves for the operators `domain::served_fields`
/// keeps. Boolean and Selection hold too few values for one to pay.
const INDEX_SERVED_TYPES: [&str; 9] = [
    "Many2one",
    "Many2oneReference",
    "Integer",
    "Float",
    "Monetary",
    "Char",
    "Date",
    "Datetime",
    "Reference",
];

#[cfg(test)]
mod tests {
    use rustc_hash::FxHashSet;

    use super::{
        CACHE_KEY_GLOBALS, MEMBER_SERIES, MagicEra, Merged, Paths, REPORT_TAG, Reach, applies, beside_locator,
        bundle_list, cache_global, cached_member, callable_attr, check_module, csv_label, derived_label, exported_text,
        fetches_own_view, field_name, generated_view, has_last_update, hoot_adds, keeps_set, labels_at_end,
        labels_before_ondelete, lacks_domain, lone_add_applied, magic_era, may_clear, may_label, no_access_message,
        page_miss, parent_path_children, patch_form, public_write_message, qweb_asset_glob, reads_model_access,
        reads_requires, server_loads, shadowed_member, spec_locator, static_only, stores_parent_path, surely_clears,
        tuple_add_refused, tuple_checked, tuple_listed, types_differ, unknown_dependency, unmatched_asset,
        warns_on_labels,
    };
    use crate::facts::{AccessRow, DefinitionSource, JsName, OptionValue, Perms, Pos, RowsClear, Spanned, UNREAD_TYPE};
    use crate::index::Index;
    use crate::manifest::{OdooReads, Taken};
    use crate::python::analyze;
    use crate::routing::{Origin, Table};
    use crate::rules::Severity;
    use crate::series::Series;

    fn everyone_row(group: &str, grants: Perms) -> AccessRow {
        AccessRow {
            id: Some("access_desk_everyone".to_owned()),
            model: "model_desk".to_owned(),
            by_name: false,
            pos: Pos { line: 2, col: 1 },
            group: Some(group.to_owned()),
            grants,
            global_write: false,
            public_write: None,
            model_access: true,
            domain: None,
        }
    }

    type Locate = for<'p> fn(&'p [String]) -> Option<(&'p [String], &'p str)>;

    /// What `locate` finds in `segments`, owned.
    fn locator_of(locate: Locate, segments: &[&str]) -> Option<(Vec<String>, String)> {
        let path: Vec<String> = segments.iter().map(|s| (*s).to_owned()).collect();
        locate(&path).map(|(before, locator)| (before.to_vec(), locator.to_owned()))
    }

    fn found(before: &[&str], locator: &str) -> Option<(Vec<String>, String)> {
        Some((before.iter().map(|s| (*s).to_owned()).collect(), locator.to_owned()))
    }

    #[test]
    fn a_spec_locator_opens_the_subview_of_its_own_field_anywhere_on_the_path() {
        assert_eq!(locator_of(spec_locator, &["~a", "a"]), found(&[], "a"));
        assert_eq!(locator_of(spec_locator, &["b", "~a", "a"]), found(&["b"], "a"));
        assert_eq!(locator_of(spec_locator, &["~a", "b"]), None);
        assert_eq!(locator_of(spec_locator, &["~a"]), None);
    }

    #[test]
    fn a_beside_locator_also_takes_a_field_placed_beside_it() {
        assert_eq!(locator_of(beside_locator, &["~a", "a"]), found(&[], "a"));
        assert_eq!(locator_of(beside_locator, &["b", "~a", "a"]), found(&["b"], "a"));
        assert_eq!(locator_of(beside_locator, &["~a", "b"]), found(&[], "a"));
        assert_eq!(locator_of(beside_locator, &["~a"]), None);
    }

    #[test]
    fn a_definition_keeps_what_it_sets_by_the_class_rule_of_the_series() {
        let at = |s: &str| Series::parse(s);
        let lineage = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        let (char, tag, unread) = (lineage(&["Char"]), lineage(&["Tag", "Char"]), lineage(&[]));
        let char = ("Char", char.as_slice());
        let tag = ("Char", tag.as_slice());
        assert_eq!(keeps_set(at("saas~14.3"), char, tag), Some(false));
        assert_eq!(keeps_set(at("saas~14.4"), char, tag), Some(true));
        assert_eq!(keeps_set(at("20.0"), char, tag), Some(true));
        assert_eq!(keeps_set(None, char, tag), None);
        assert_eq!(keeps_set(at("14.0"), tag, char), Some(true));
        assert_eq!(keeps_set(at("saas~14.4"), tag, char), Some(false));
        assert_eq!(keeps_set(None, char, char), Some(true));
        assert_eq!(keeps_set(None, char, ("Integer", &["Integer".to_owned()])), Some(false));
        let unread = (UNREAD_TYPE, unread.as_slice());
        assert_eq!(keeps_set(None, unread, unread), Some(true));
    }

    #[test]
    fn a_false_view_ids_clears_from_saas_12_5() {
        let at = |s: &str| Series::parse(s);
        for (series, surely, may) in [
            (at("12.0"), false, false),
            (at("saas~12.4"), false, false),
            (at("saas~12.5"), true, true),
            (at("18.0"), true, true),
            (None, false, true),
        ] {
            assert_eq!(surely_clears(RowsClear::Falsy, series), surely, "{series:?}");
            assert_eq!(may_clear(RowsClear::Falsy, series), may, "{series:?}");
        }
        for series in [at("9.0"), at("18.0"), None] {
            assert!(surely_clears(RowsClear::Listed, series) && may_clear(RowsClear::Listed, series));
            assert!(!surely_clears(RowsClear::Maybe, series) && may_clear(RowsClear::Maybe, series));
            assert!(!surely_clears(RowsClear::Kept, series) && !may_clear(RowsClear::Kept, series));
        }
    }

    #[test]
    fn a_function_on_rows_keeps_a_bare_row_from_taking_the_view_id() {
        let file = |rel: &str, xml: &str| crate::project::SourceFile {
            path: std::path::PathBuf::new(),
            rel: rel.to_owned(),
            rank: Some(0),
            demo: false,
            facts: crate::xml::analyze(xml, Series::parse("18.0")),
            suppressions: Default::default(),
            mentions: Default::default(),
        };
        let action = r#"<odoo>
            <record id="v" model="ir.ui.view"><field name="model">m.other</field><field name="arch" type="xml"><gantt/></field></record>
            <record id="a" model="ir.actions.act_window">
                <field name="res_model">m.plan</field>
                <field name="view_mode">gantt</field>
                <field name="view_id" ref="v"/>
                <field name="view_ids" eval="[(0, 0, {'view_mode': 'gantt'})]"/>
            </record>
        </odoo>"#;
        let od318 = |function: bool| {
            let manifest = |depends: &str| format!("{{'version': '18.0.1.0', 'depends': [{depends}]}}");
            let mut modules = vec![
                crate::project::module("base", &manifest("")),
                crate::project::module("main", &manifest("'base'")),
                crate::project::module("heir", &manifest("'main'")),
            ];
            modules[1].python.push(crate::project::SourceFile {
                path: std::path::PathBuf::new(),
                rel: "models/plan.py".to_owned(),
                rank: None,
                demo: false,
                facts: analyze("class P(models.Model):\n    _name = 'm.plan'\n", Series::parse("18.0")),
                suppressions: Default::default(),
                mentions: Default::default(),
            });
            modules[1].data.push(file("views/actions.xml", action));
            if function {
                // Any module the scope may load can unlink the row, so the view_id may serve gantt.
                let call = r#"<odoo><function model="ir.actions.act_window.view" name="unlink"/></odoo>"#;
                modules[2].data.push(file("data/rows.xml", call));
            }
            let index = Index::build(&modules, None);
            let diags = check_module(&index, 1, Series::parse("18.0"));
            diags.iter().filter(|(_, d)| d.code == "OD318").count()
        };
        assert_eq!(od318(false), 1);
        assert_eq!(od318(true), 0);
    }

    #[test]
    fn a_child_action_takes_the_model_of_its_parent_from_saas_18_2() {
        let child = r#"<odoo>
            <record id="child" model="ir.actions.server">
                <field name="parent_id" ref="parent"/>
                <field name="state">multi</field>
            </record>
            <record id="cleared" model="ir.actions.server">
                <field name="parent_id" eval="False"/>
                <field name="state">multi</field>
            </record>
        </odoo>"#;
        let mut modules = vec![crate::project::module("main", "{'version': '1.0'}")];
        modules[0].data.push(crate::project::SourceFile {
            path: std::path::PathBuf::new(),
            rel: "data/actions.xml".to_owned(),
            rank: Some(0),
            demo: false,
            facts: crate::xml::analyze(child, None),
            suppressions: Default::default(),
            mentions: Default::default(),
        });
        let index = Index::build(&modules, None);
        let loads_as = |id: &str, series| server_loads(&index, &index.scope(0), series, &index.server_writes[id]);
        let loads = |series| loads_as("main.child", series);
        assert!(!loads(Series::parse("saas~18.1")));
        assert!(loads(Series::parse("saas~18.2")));
        assert!(!loads(None));
        assert!(!loads_as("main.cleared", Series::parse("saas~18.2")));
    }

    /// The `code` findings of a module of `series` whose one data file holds `views`, in order: the
    /// line, the severity it carries, the message and whether it has a fix.
    fn arch_findings(code: &str, series: &str, views: &str) -> Vec<(u32, Option<Severity>, String, bool)> {
        tree_findings(code, series, &[("main", "", &[(0, views)])])
    }

    /// The name of a module, its `depends` and its data files, each its load rank and its views.
    type ArchModule<'a> = (&'a str, &'a str, &'a [(usize, &'a str)]);

    /// `arch_findings` for the first of `modules`.
    fn tree_findings(code: &str, series: &str, modules: &[ArchModule]) -> Vec<(u32, Option<Severity>, String, bool)> {
        let module = |&(name, depends, files): &ArchModule| {
            let manifest = format!("{{'version': '{series}.1.0', 'depends': [{depends}]}}");
            let mut module = crate::project::module(name, &manifest);
            let files = files.iter().map(|(rank, views)| crate::project::SourceFile {
                path: std::path::PathBuf::new(),
                rel: format!("views/{rank}.xml"),
                rank: Some(*rank),
                demo: false,
                facts: crate::xml::analyze(&format!("<odoo>{views}</odoo>"), Series::parse(series)),
                suppressions: Default::default(),
                mentions: Default::default(),
            });
            module.data.extend(files);
            module
        };
        let modules: Vec<_> = modules.iter().map(module).collect();
        let index = Index::build(&modules, None);
        let found = check_module(&index, 0, Series::parse(series)).into_iter();
        found
            .filter(|(_, d)| d.code == code)
            .map(|(_, d)| (d.pos.line, d.severity, d.message, d.fix.is_some()))
            .collect()
    }

    fn arch_view(id: &str, fields: &str, arch: &str) -> String {
        format!(r#"<record id="{id}" model="ir.ui.view">{fields}<field name="arch" type="xml">{arch}</field></record>"#)
    }

    const REFUSED: &str = "Forbidden owl directive";
    const LOGGED: &str = "the web client logs t-raw";
    const UNKNOWN: &str = "the server no longer knows";
    const UNESCAPED: &str = "t-raw renders unescaped HTML";

    #[test]
    fn a_t_raw_is_worded_by_the_type_and_the_series() {
        let drawn = |tag: &str| arch_view("v", "", &format!(r#"<{tag}><p t-raw="a"/></{tag}>"#));
        let spec = r#"<p position="after"><p t-raw="a"/></p>"#;
        let template = r#"<template id="t"><p t-raw="a"/></template>"#.to_owned();
        let typed = arch_view(
            "v",
            r#"<field name="type">qweb</field>"#,
            r#"<div><p t-raw="a"/></div>"#,
        );
        let outside = arch_view("v", &inherits("other.v"), spec);
        let typed_outside = arch_view(
            "v",
            &format!(r#"{}<field name="type">form</field>"#, inherits("other.v")),
            spec,
        );
        let update = |arch: &str| arch_view("other.v", "", arch);
        let updated_child = format!("{}{}", update("<div/>"), arch_view("v", &inherits("other.v"), spec));
        let extended = format!(
            "{}{}",
            arch_view("k", "", "<kanban/>"),
            arch_view("v", &inherits("k"), spec)
        );
        // The loader types a `<template>` QWeb whatever it extends, so Odoo does not validate it.
        let skipped = format!(
            r#"{}<template id="t" inherit_id="k">{spec}</template>"#,
            arch_view("k", "", "<kanban/>")
        );
        let error = Some(Severity::Error);
        let cases = [
            (drawn("kanban"), [UNESCAPED, LOGGED, REFUSED, REFUSED, REFUSED]),
            (drawn("form"), [UNESCAPED, LOGGED, REFUSED, REFUSED, REFUSED]),
            (drawn("activity"), [UNESCAPED, UNESCAPED, REFUSED, REFUSED, REFUSED]),
            (extended, [UNESCAPED, LOGGED, REFUSED, REFUSED, REFUSED]),
            (template, [UNESCAPED, UNESCAPED, UNESCAPED, UNESCAPED, UNKNOWN]),
            (typed, [UNESCAPED, UNESCAPED, UNESCAPED, UNESCAPED, UNKNOWN]),
            (outside, [UNESCAPED, UNESCAPED, UNESCAPED, UNESCAPED, UNKNOWN]),
            (
                update(r#"<div><p t-raw="a"/></div>"#),
                [UNESCAPED, UNESCAPED, UNESCAPED, UNESCAPED, UNKNOWN],
            ),
            (
                update(r#"<form><p t-raw="a"/></form>"#),
                [UNESCAPED, UNESCAPED, UNESCAPED, UNESCAPED, UNKNOWN],
            ),
            (
                update(r#"<form position="inside"><p t-raw="a"/></form>"#),
                [UNESCAPED, UNESCAPED, UNESCAPED, UNESCAPED, UNKNOWN],
            ),
            (update(spec), [UNESCAPED, UNESCAPED, UNESCAPED, UNESCAPED, UNKNOWN]),
            (updated_child, [UNESCAPED, UNESCAPED, UNESCAPED, UNESCAPED, UNKNOWN]),
            (typed_outside, [UNESCAPED, LOGGED, REFUSED, REFUSED, REFUSED]),
            (skipped, [UNESCAPED, UNESCAPED, UNESCAPED, UNESCAPED, UNKNOWN]),
        ];
        for (view, messages) in cases {
            for (series, message) in ["15.0", "16.0", "saas~16.1", "19.0", "saas~19.1"].iter().zip(messages) {
                let found = arch_findings("OD307", series, &view);
                let [(1, severity, said, false)] = &found[..] else {
                    panic!("{series} {view}: {found:?}")
                };
                assert!(said.contains(message), "{series} {view}: {said}");
                assert_eq!(*severity, error.filter(|_| message == REFUSED), "{series} {view}");
            }
        }
    }

    #[test]
    fn a_t_esc_is_fixed_where_templates_are_drawn() {
        let escape = r#"<span t-esc="a"/>"#;
        let within = |tag: &str| format!("<{tag}>{escape}</{tag}>");
        let extended = |root: &str, spec: &str| {
            format!(
                "{}{}",
                arch_view("r", "", &format!("<{root}/>")),
                arch_view("v", &inherits("r"), spec)
            )
        };
        let nested = |tag: &str| {
            arch_view(
                "v",
                "",
                &format!(r#"<form><field name="l">{}</field></form>"#, within(tag)),
            )
        };
        let placed = |expr: &str, position: &str| {
            let kanban = within("kanban");
            extended(
                "form",
                &format!(r#"<xpath expr="{expr}" position="{position}">{kanban}</xpath>"#),
            )
        };
        let under = |expr: &str| format!(r#"<xpath expr="{expr}" position="inside">{escape}</xpath>"#);
        let set = r#"<b position="attributes"><attribute name="t-esc">a</attribute></b>"#;
        let outcomes = |found: Vec<(u32, Option<Severity>, String, bool)>| -> Vec<(bool, bool)> {
            found
                .into_iter()
                .map(|(_, _, m, fix)| (m.contains(REFUSED), fix))
                .collect()
        };
        for (view, refused, fix) in [
            (arch_view("v", "", &within("kanban")), true, true),
            (arch_view("v", "", &within("form")), true, false),
            (nested("kanban"), true, true),
            (arch_view("v", "", &within("activity")), true, true),
            (arch_view("v", "", &within("gantt")), true, true),
            (arch_view("v", "", &within("hierarchy")), true, true),
            // Odoo opens no such view there, so the form's rules apply.
            (nested("activity"), true, false),
            (nested("gantt"), true, false),
            (nested("hierarchy"), true, false),
            (
                arch_view("v", "", &format!("<form><group>{}</group></form>", within("kanban"))),
                true,
                false,
            ),
            // A `<form>` a card holds is plain markup, one under a field is a subview.
            (
                arch_view(
                    "v",
                    "",
                    &format!(r#"<kanban><t t-name="card">{}</t></kanban>"#, within("form")),
                ),
                true,
                true,
            ),
            (
                arch_view(
                    "v",
                    "",
                    &format!(r#"<kanban><field name="l">{}</field></kanban>"#, within("form")),
                ),
                true,
                false,
            ),
            (placed("//group", "inside"), true, false),
            (placed("//field[@name='l']", "inside"), true, true),
            (placed("//field[@name='l']", "after"), true, false),
            (placed("//field[@name='l']", "replace"), true, false),
            (placed("//field[@name='l']/*", "replace"), true, true),
            (placed("//list", "before"), true, true),
            (placed("//list", "inside"), true, false),
            (extended("kanban", &under("//t")), true, true),
            (extended("gantt", &under("//t")), true, true),
            (extended("form", &under("//field/kanban//t")), true, false),
            (extended("kanban", set), true, false),
            (format!("<template id=\"t\">{}</template>", within("form")), false, true),
        ] {
            assert_eq!(
                outcomes(arch_findings("OD325", "saas~19.1", &view)),
                [(refused, fix)],
                "{view}"
            );
        }
        // The root may be QWeb or not, so nothing tells what Odoo does.
        assert_eq!(
            arch_findings(
                "OD325",
                "saas~19.1",
                &arch_view("v", &inherits("other.v"), &under("//t"))
            ),
            []
        );
        // An update writing no type keeps the stored one, which the root tag does not tell.
        for arch in [
            within("div"),
            within("form"),
            format!(r#"<p position="after">{escape}</p>"#),
        ] {
            let update = arch_view("other.v", "", &arch);
            assert_eq!(arch_findings("OD325", "saas~19.1", &update), [], "{update}");
        }
        let typed = arch_view(
            "v",
            &format!(r#"{}<field name="type">form</field>"#, inherits("other.v")),
            &under("//t"),
        );
        assert_eq!(outcomes(arch_findings("OD325", "saas~19.1", &typed)), [(true, false)]);
        // A view of the tree locates by the name the fix would rewrite.
        let guard = arch_view("g", &inherits("v"), r#"<span t-esc="a" position="after"/>"#);
        let guarded = format!("{}{guard}", arch_view("v", "", &within("kanban")));
        assert_eq!(outcomes(arch_findings("OD325", "saas~19.1", &guarded)), [(true, false)]);
    }

    const BOX: &str = r#"<t t-name="kanban-box"/>"#;
    const CARD: &str = r#"<t t-name="card"/>"#;

    fn tiles(content: &str) -> String {
        format!("<kanban><templates>{content}</templates></kanban>")
    }

    fn inherits(parent: &str) -> String {
        format!(r#"<field name="inherit_id" ref="{parent}"/>"#)
    }

    fn spec_in_templates(content: &str) -> String {
        format!(r#"<xpath expr="//templates" position="inside">{content}</xpath>"#)
    }

    /// The record `id` adding `content` to the templates of `parent`.
    fn adds(id: &str, parent: &str, content: &str) -> String {
        arch_view(id, &inherits(parent), &spec_in_templates(content))
    }

    /// The record `id` putting `content` in place of the card of `parent`.
    fn for_card(id: &str, parent: &str, content: &str) -> String {
        let spec = format!(r#"<t t-name="card" position="replace">{content}</t>"#);
        arch_view(id, &inherits(parent), &spec)
    }

    /// How many `kanban-box` the first of `modules` is reported for, each with its `depends` and
    /// the views of its one data file.
    fn boxes_found(modules: &[(&str, &str, &str)]) -> usize {
        let files: Vec<_> = modules.iter().map(|&(_, _, views)| [(0, views)]).collect();
        let modules = modules.iter().zip(&files);
        let modules: Vec<ArchModule> = modules
            .map(|(&(name, depends, _), f)| (name, depends, &f[..]))
            .collect();
        tree_findings("OD326", "saas~18.1", &modules).len()
    }

    #[test]
    fn a_kanban_box_is_reported_where_the_views_above_leave_no_card() {
        let root = |content: &str| arch_view("p", "", &tiles(content));
        let sheet = |content: &str| {
            let field = format!(r#"<form><field name="line_ids">{}</field></form>"#, tiles(content));
            arch_view("p", "", &field)
        };
        let typed = |fields: &str, arch: &str| arch_view("v", &format!("{}{fields}", inherits("p")), arch);
        let within = spec_in_templates(BOX);
        let searched = r#"<field name="inherit_id" search="[]"/>"#;
        let both = format!("{BOX}{CARD}");
        let opened = format!(r#"<field name="line_ids" position="inside">{}</field>"#, tiles(BOX));
        let swapped = format!(r#"<t t-name="card" position="replace">{BOX}</t>"#);
        let unread = r#"<record id="p" model="ir.ui.view"><field name="arch_base">a</field></record>"#;
        let ranked =
            |id: &str| format!(r#"<record id="{id}" model="ir.ui.view"><field name="priority">9</field></record>"#);
        let unnamed = |record: String| record.replace(r#" id="v""#, "");
        let keeps = r#"<t t-name="card" position="after"><p/></t>"#;
        for (found, views) in [
            (1, vec![root(""), adds("v", "p", BOX)]),
            (0, vec![root(CARD), adds("v", "p", BOX)]),
            (1, vec![sheet(""), adds("v", "p", BOX)]),
            (0, vec![sheet(CARD), adds("v", "p", BOX)]),
            (1, vec![arch_view("v", "", &tiles(BOX))]),
            // The nearest view that gives or replaces one tells.
            (0, vec![root(CARD), adds("q", "p", "<p/>"), adds("v", "q", BOX)]),
            (0, vec![root(""), adds("q", "p", CARD), adds("v", "q", BOX)]),
            (1, vec![root(CARD), for_card("q", "p", ""), adds("v", "q", BOX)]),
            (0, vec![root(CARD), for_card("q", "p", CARD), adds("v", "q", BOX)]),
            (
                0,
                vec![root(CARD), arch_view("q", &inherits("p"), keeps), adds("v", "q", BOX)],
            ),
            // Another kanban of the form may hold the one that stays.
            (0, vec![sheet(CARD), for_card("q", "p", ""), adds("v", "q", BOX)]),
            (1, vec![sheet(CARD), for_card("v", "p", BOX)]),
            (1, vec![root(CARD), for_card("v", "p", BOX)]),
            (0, vec![root(CARD), for_card("v", "p", &format!("{BOX}{CARD}"))]),
            (
                0,
                vec![root(CARD), typed(r#"<field name="mode">primary</field>"#, &within)],
            ),
            // Nothing tells what a parent out of reach holds, but its card is replaced.
            (0, vec![adds("v", "other.p", BOX)]),
            (1, vec![for_card("v", "other.p", BOX)]),
            (0, vec![arch_view("v", searched, &within)]),
            (0, vec![unnamed(arch_view("v", searched, &within))]),
            (1, vec![unnamed(arch_view("v", searched, &swapped))]),
            (0, vec![unnamed(arch_view("v", searched, &swapped.replace(BOX, &both)))]),
            (
                0,
                vec![unnamed(arch_view(
                    "v",
                    "",
                    &format!("<card><templates>{both}</templates></card>"),
                ))],
            ),
            (0, vec![unread.to_owned(), adds("v", "p", BOX)]),
            (0, vec![root(""), unread.to_owned(), adds("v", "p", BOX)]),
            // A record that writes no arch leaves the one before it.
            (0, vec![root(CARD), ranked("p"), adds("v", "p", BOX)]),
            (1, vec![root(""), adds("v", "p", BOX), ranked("v")]),
            // A kanban the arch opens has the templates it opens with, whatever the parent holds.
            (1, vec![sheet(CARD), arch_view("v", &inherits("p"), &opened)]),
            // A view without an id still has a parent.
            (1, vec![root(""), unnamed(adds("v", "p", BOX))]),
            (0, vec![root(CARD), unnamed(adds("v", "p", BOX))]),
        ] {
            assert_eq!(boxes_found(&[("main", "", &views.concat())]), found, "{views:?}");
        }
    }

    #[test]
    fn a_kanban_a_field_holds_is_not_the_one_a_box_joins() {
        let lines = r#"<field name="line_ids">"#;
        let root = |field: &str| {
            arch_view(
                "p",
                "",
                &format!("<kanban>{field}<templates>{CARD}</templates></kanban>"),
            )
        };
        let nested = root(&format!("{lines}{}</field>", tiles(CARD)));
        let plain = root(r#"<field name="line_ids"/>"#);
        let removes = |expr: &str| {
            let spec = format!(r#"<xpath expr="{expr}" position="replace"/>"#);
            format!("{}{}", arch_view("q", &inherits("p"), &spec), adds("v", "q", BOX))
        };
        for (found, root, expr) in [
            (0, &nested, "//field[@name='line_ids']/kanban"),
            (0, &nested, "//templates"),
            (0, &plain, "//field[@name='line_ids']/kanban"),
            (1, &plain, "//templates"),
        ] {
            let views = format!("{root}{}", removes(expr));
            assert_eq!(boxes_found(&[("main", "", &views)]), found, "{views}");
        }
        // The tree of a parent out of the scan may hold one, wherever the card goes.
        let field =
            format!(r#"<xpath expr="//field[@name='line_ids']/kanban/templates" position="inside">{BOX}</xpath>"#);
        let drops = r#"<t t-name="card" position="replace"/>"#;
        let both = format!("<data>{drops}{field}</data>");
        for views in [
            arch_view("v", &inherits("sale.f"), &both),
            arch_view("sale.q", "", &both),
            arch_view("q", &inherits("sale.f"), drops) + &arch_view("v", &inherits("q"), &field),
        ] {
            assert_eq!(boxes_found(&[("main", "", &views)]), 0, "{views}");
        }
        // Where the tree is read, the removal tells, with or without an id.
        let named = arch_view(
            "v",
            &inherits("p"),
            &format!("<data>{drops}{}</data>", spec_in_templates(BOX)),
        );
        for view in [named.replace(r#" id="v""#, ""), named] {
            assert_eq!(boxes_found(&[("main", "", &format!("{plain}{view}"))]), 1, "{view}");
        }
    }

    #[test]
    fn a_card_beside_the_view_silences_a_kanban_box() {
        let root = arch_view("p", "", &tiles(""));
        let boxed = adds("v", "p", BOX);
        let mode = r#"<field name="mode">primary</field>"#;
        let spec = spec_in_templates(CARD);
        let primary = arch_view("s", &format!("{}{mode}", inherits("p")), &spec);
        let unread = format!(
            r#"<record id="s" model="ir.ui.view">{}<field name="arch_base">a</field></record>"#,
            inherits("p")
        );
        for (found, beside) in [
            (0, adds("s", "p", CARD)),
            (0, adds("s", "v", CARD)),
            (1, adds("s", "p", "<p/>")),
            (1, primary),
            (0, unread),
        ] {
            let views = format!("{root}{boxed}{beside}");
            assert_eq!(boxes_found(&[("main", "", &views)]), found, "{beside}");
        }
        // Either extension of the parent may apply last.
        let replaced = format!(
            "{}{}{}",
            arch_view("p", "", &tiles(CARD)),
            for_card("v", "p", BOX),
            adds("s", "p", CARD)
        );
        assert_eq!(boxes_found(&[("main", "", &replaced)]), 0);
        let removed = replaced.replace(r#"id="s""#, r#"id="s2""#) + &for_card("s", "p", "");
        assert_eq!(boxes_found(&[("main", "", &removed)]), 0);

        // Only the modules it depends on are sure to be installed.
        let base = ("xbase", "", root.as_str());
        let (boxed, beside) = (adds("v", "xbase.p", BOX), adds("s", "xbase.p", CARD));
        let main = |depends| ("main", depends, boxed.as_str());
        let side = |depends| ("xside", depends, beside.as_str());
        assert_eq!(boxes_found(&[main("'xside'"), side("'xbase'"), base]), 0);
        assert_eq!(boxes_found(&[main("'xbase'"), side("'xbase'"), base]), 1);
        assert_eq!(boxes_found(&[main("'xbase'"), side("'main'"), base]), 1);
    }

    #[test]
    fn a_kanban_box_meets_the_arch_the_last_record_leaves() {
        let (with, without) = (tiles(CARD), tiles(""));
        let update = |id: &str, arch: &str| arch_view(id, "", arch);
        let boxed = adds("v", "xbase.p", BOX);
        let scan = |depends: &str, creator: &str, updated: &str| {
            let (creator, updated) = (update("p", creator), update("xbase.p", updated));
            let base = ("xbase", "", creator.as_str());
            boxes_found(&[("main", depends, &boxed), ("xside", "'xbase'", &updated), base])
        };
        assert_eq!(scan("'xside'", &with, &without), 1);
        assert_eq!(scan("'xside'", &without, &with), 0);
        // An update of a module it does not depend on may never load.
        assert_eq!(scan("'xbase'", &with, &without), 0);
        assert_eq!(scan("'xbase'", &without, &with), 1);
        // Only the record that creates the view tells whether it has a parent.
        let updated = update("xbase.p", &without);
        assert_eq!(
            boxes_found(&[("main", "'xside'", &boxed), ("xside", "'xbase'", &updated)]),
            0
        );

        // A file of its module that does not parse may hold a later record.
        let creator = update("p", &without);
        for (found, files) in [(1, &[(0, &*creator)][..]), (0, &[(0, &*creator), (1, "<")])] {
            let modules = [("main", "'xbase'", &[(0, &*boxed)][..]), ("xbase", "", files)];
            assert_eq!(tree_findings("OD326", "saas~18.1", &modules).len(), found);
        }

        let local = format!("{}{}", update("p", &without), adds("v", "p", BOX));
        assert_eq!(boxes_found(&[("main", "", &local)]), 1);
        let rewritten = format!("{local}{}", adds("v", "p", "<p/>"));
        assert_eq!(boxes_found(&[("main", "", &rewritten)]), 0);
        // Which of two parents the view keeps is not read.
        let parent = inherits("q");
        let moving = format!(r#"<record id="v" model="ir.ui.view">{parent}</record>"#);
        let moved = format!("{}{local}{moving}", update("q", &with));
        assert_eq!(boxes_found(&[("main", "", &moved)]), 0);
        // An update that names no parent finds it in the record that creates the view.
        let spec = spec_in_templates(BOX);
        let updating = update("xbase.q", &spec);
        for (found, root) in [(0, &with), (1, &without)] {
            let creator = format!("{}{}", update("p", root), adds("q", "p", "<p/>"));
            let modules = [("main", "'xbase'", updating.as_str()), ("xbase", "", &creator)];
            assert_eq!(boxes_found(&modules), found, "{root}");
        }
        let creator = format!("{}{}", update("p", &with), adds("q", "p", "<p/>"));
        let base = ("xbase", "", creator.as_str());
        let card = |content: &str| {
            let spec = format!(r#"<xpath expr="//t[@t-name='card']" position="replace">{content}</xpath>"#);
            update("xbase.q", &spec)
        };
        assert_eq!(boxes_found(&[("main", "'xbase'", &card(BOX)), base]), 1);
        let below = card("") + &adds("v", "xbase.q", BOX);
        assert_eq!(boxes_found(&[("main", "'xbase'", &below), base]), 1);
    }

    #[test]
    fn a_chatter_div_is_reported_in_a_form() {
        let chatter = r#"<div class="oe_chatter"/>"#;
        let drawn = |tag: &str| arch_view("p", "", &format!("<{tag}>{chatter}</{tag}>"));
        let spec = |expr: &str| format!(r#"<xpath expr="{expr}" position="inside">{chatter}</xpath>"#);
        let under =
            |fields: &str, parent: &str, arch: &str| arch_view("v", &format!("{}{fields}", inherits(parent)), arch);
        let root =
            |tag: &str, arch: &str| format!("{}{}", arch_view("p", "", &format!("<{tag}/>")), under("", "p", arch));
        let typed = |kind: &str| format!(r#"<field name="type">{kind}</field>"#);
        for (found, views) in [
            (1, drawn("form")),
            (0, drawn("kanban")),
            (0, drawn("search")),
            (0, drawn("activity")),
            (1, root("form", &spec("//sheet"))),
            (0, root("kanban", &spec("//t"))),
            (0, root("form", &spec("//field[@name='line_ids']/kanban//t"))),
            (1, root("kanban", &spec("//field[@name='line_ids']/form"))),
            // A parent out of the scan may be a form, unless something tells its type.
            (1, under("", "other.p", &spec("//sheet"))),
            (0, under(&typed("kanban"), "other.p", &spec("//t"))),
            (1, under(&typed("form"), "other.p", &spec("//t"))),
            (
                0,
                under(
                    "",
                    "other.p",
                    &format!(r#"<kanban position="inside">{chatter}</kanban>"#),
                ),
            ),
            (
                1,
                under("", "other.p", &format!(r#"<sheet position="after">{chatter}</sheet>"#)),
            ),
            (0, arch_view("other.p", "", &format!("<search>{chatter}</search>"))),
            // Each root of the arch may sit in another view.
            (
                1,
                under(
                    "",
                    "other.p",
                    &format!(r#"<kanban position="attributes"/><sheet position="after">{chatter}</sheet>"#),
                ),
            ),
            (
                0,
                root("form", &format!(r#"<kanban position="inside">{chatter}</kanban>"#)),
            ),
            (
                1,
                root("form", &format!(r#"<kanban position="after">{chatter}</kanban>"#)),
            ),
            // The type the last record writes wins over the root that the first one opens with.
            (
                0,
                format!(
                    "{}{}",
                    root("form", &spec("//t")),
                    arch_view("p", &typed("kanban"), "<kanban/>")
                ),
            ),
        ] {
            assert_eq!(
                tree_findings("OD327", "saas~18.1", &[("main", "", &[(0, &views)])]).len(),
                found,
                "{views}"
            );
        }
    }

    #[test]
    fn an_update_keeps_the_type_of_the_view_it_updates() {
        let found = |code: &str, modules: &[ArchModule]| -> Vec<(u32, Option<Severity>)> {
            let found = tree_findings(code, "saas~19.1", modules).into_iter();
            found.map(|(line, severity, _, _)| (line, severity)).collect()
        };
        let error = Some(Severity::Error);

        let template = [(0, r#"<template id="homepage"><div/></template>"#)];
        let page = r#"<div class="oe_chatter"><p t-esc="a"/></div>"#;
        let update = arch_view("website.homepage", "", page);
        let update = [(0, update.as_str())];
        let child = arch_view(
            "v",
            &inherits("website.homepage"),
            r#"<p position="after"><p t-esc="a"/></p>"#,
        );
        let updating = [("xaa", "'website'", &update[..]), ("website", "", &template)];
        assert_eq!(found("OD325", &updating), [(1, None)]);
        assert_eq!(found("OD327", &updating), []);
        let third = [("xab", "'xaa'", &[(0, child.as_str())][..]), updating[0], updating[1]];
        assert_eq!(found("OD325", &third), [(1, None)]);
        // A type a module of its dependencies writes replaces the creator's.
        let typed = arch_view("website.homepage", r#"<field name="type">form</field>"#, "<form/>");
        let typed = [(0, typed.as_str())];
        let retyped = [third[0], ("xaa", "'website'", &typed[..]), updating[1]];
        let messages = tree_findings("OD325", "saas~19.1", &retyped);
        assert!(messages.len() == 1 && messages[0].2.contains(REFUSED), "{messages:?}");
        // Nothing says that a module it does not depend on is installed.
        let aside = [
            ("xab", "'website'", third[0].2),
            ("xaa", "'website'", &typed[..]),
            updating[1],
        ];
        let messages = tree_findings("OD325", "saas~19.1", &aside);
        assert!(messages.len() == 1 && messages[0].2.contains(UNKNOWN), "{messages:?}");

        // The file indexed first loads last, so the second one creates the view.
        let late = arch_view("k", "", "<div/>");
        let creates = arch_view("k", "", "<kanban/>");
        let owner = [(1, late.as_str()), (0, creates.as_str())];
        let views = format!(
            "{}\n{}",
            arch_view("zzz.k", "", r#"<div><p t-raw="a"/></div>"#),
            arch_view("v", &inherits("zzz.k"), r#"<p position="after"><p t-raw="a"/></p>"#)
        );
        let views = [(0, views.as_str())];
        let kanban = [("aaa", "'zzz'", &views[..]), ("zzz", "", &owner[..])];
        for series in ["saas~16.1", "saas~19.1"] {
            let found = tree_findings("OD307", series, &kanban);
            let lines: Vec<_> = found.iter().map(|(line, severity, _, _)| (*line, *severity)).collect();
            assert_eq!(lines, [(1, error), (2, error)], "{series}");
        }
        let logged = tree_findings("OD307", "16.0", &kanban);
        assert!(
            logged.len() == 2 && logged.iter().all(|(_, _, m, _)| m.contains(LOGGED)),
            "{logged:?}"
        );
    }

    /// The OD210 messages of `main`, which depends on `owner` and which `dependent` depends on.
    /// Each file is its module, its name and its source. `t.a` and `t.b` hold `name`, `t.a` alone
    /// `only_a`, and `main` adds `of_main` to it.
    fn rule_messages(series: &str, files: &[(usize, &str, String)]) -> Vec<String> {
        let python = |source: &str| crate::project::SourceFile {
            path: std::path::PathBuf::new(),
            rel: "models/main.py".to_owned(),
            rank: None,
            demo: false,
            facts: analyze(source, Series::parse(series)),
            suppressions: Default::default(),
            mentions: Default::default(),
        };
        let mut modules = vec![
            crate::project::module("base", "{}"),
            crate::project::module("owner", "{'depends': ['base']}"),
            crate::project::module("main", "{'depends': ['owner']}"),
            crate::project::module("dependent", "{'depends': ['main']}"),
        ];
        modules[0].python.push(python(
            "class A(models.Model):\n    _name = 't.a'\n    name = fields.Char()\n    only_a = fields.Char()\n\n\n\
             class B(models.Model):\n    _name = 't.b'\n    name = fields.Char()\n",
        ));
        modules[2].python.push(python(
            "class A(models.Model):\n    _inherit = 't.a'\n    of_main = fields.Char()\n",
        ));
        for (mi, rel, source) in files {
            let facts = if rel.ends_with(".csv") {
                crate::csvdata::analyze(source, "ir.rule", &[])
            } else {
                crate::xml::analyze(&format!("<odoo>{source}</odoo>"), Series::parse(series))
            };
            modules[*mi].data.push(crate::project::SourceFile {
                path: std::path::PathBuf::new(),
                rel: (*rel).to_owned(),
                rank: Some(0),
                demo: rel.starts_with("demo/"),
                facts,
                suppressions: Default::default(),
                mentions: Default::default(),
            });
        }
        let index = Index::build(&modules, Series::parse(series));
        let diags = check_module(&index, 2, Series::parse(series));
        let found = diags.into_iter().filter(|(_, d)| d.code == "OD210");
        found.map(|(_, d)| d.message).collect()
    }

    /// A write to the rule `owner.rule`, or to an `ir.access` of that id, of `field="value"` pairs.
    fn rule_write(model: &str, fields: &[(&str, &str)]) -> String {
        let field = |(name, value): &(&str, &str)| match *name {
            "model_id" => format!(r#"<field name="model_id" ref="base.model_{value}"/>"#),
            "active" => format!(r#"<field name="active" eval="{value}"/>"#),
            name if name.starts_with("perm_") => format!(r#"<field name="{name}" eval="{value}"/>"#),
            _ => format!(r#"<field name="{name}">{value}</field>"#),
        };
        let fields: String = fields.iter().map(field).collect();
        format!(r#"<record id="owner.rule" model="{model}">{fields}</record>"#)
    }

    const BY_NAME: (&str, &str) = ("domain_force", "[('name', '=', 1)]");
    const BY_ONLY_A: (&str, &str) = ("domain_force", "[('only_a', '=', 1)]");
    const MOVED_GAP: &str = "with demo data, 'only_a': t.b has no field 'only_a'";

    #[test]
    fn a_demo_write_odoo_refuses_leaves_the_rule_as_the_data_does() {
        let found = |series: &str, held: &[(&str, &str)], demo: &[(&str, &str)]| {
            let data = [&[("model_id", "t_a")], held].concat();
            let files = [
                (1, "data/rule.xml", rule_write("ir.rule", &data)),
                (1, "demo/rule.xml", rule_write("ir.rule", demo)),
                (2, "data/rule.xml", rule_write("ir.rule", &[BY_ONLY_A])),
            ];
            rule_messages(series, &files)
        };
        let moved = ("model_id", "t_b");
        assert_eq!(found("18.0", &[BY_NAME], &[moved]), [MOVED_GAP]);
        assert_eq!(found("18.0", &[BY_ONLY_A], &[moved]), [""; 0]);
        // Below 15.0 Odoo takes the move.
        assert_eq!(found("14.0", &[BY_ONLY_A], &[moved]), [MOVED_GAP]);
        let off = ["perm_read", "perm_write", "perm_create", "perm_unlink"].map(|name| (name, "False"));
        let refused = [&[moved][..], &off].concat();
        assert_eq!(found("18.0", &[BY_NAME], &refused[..4]), [MOVED_GAP]);
        assert_eq!(found("18.0", &[BY_NAME], &refused), [""; 0]);
        assert_eq!(found("14.0", &[BY_NAME], &refused), [""; 0]);
        // The CHECK refuses a data write too, and so the install, whatever the demo data mends.
        let held = [&[BY_NAME][..], &off].concat();
        let mended = [moved, ("perm_read", "True")];
        assert_eq!(found("18.0", &held[..4], &mended), [MOVED_GAP]);
        assert_eq!(found("18.0", &held, &mended), [""; 0]);
        assert_eq!(found("14.0", &held, &mended), [""; 0]);
        // `t.b` may lack a field the scan cannot read in the domain, so Odoo may refuse the move.
        let unread = ("domain_force", "[('only_a', '=', 1)] + (extra if user.share else [])");
        assert_eq!(found("18.0", &[unread], &[moved]), [""; 0]);
        assert_eq!(found("14.0", &[unread], &[moved]), [MOVED_GAP]);
        assert_eq!(found("18.0", &[("domain_force", "")], &[moved]), [MOVED_GAP]);
    }

    #[test]
    fn a_demo_write_is_judged_on_the_fields_its_own_module_sees() {
        // `owner` loads before the field `main` adds, so Odoo refuses to switch on a domain that
        // reads it, and the rule stays off where `main` gives it a broken one.
        let found = |field: &str| {
            let held = format!("[('{field}', '=', 1)]");
            let data = [
                ("model_id", "t_a"),
                ("domain_force", held.as_str()),
                ("active", "False"),
            ];
            let files = [
                (1, "data/rule.xml", rule_write("ir.rule", &data)),
                (1, "demo/rule.xml", rule_write("ir.rule", &[("active", "True")])),
                (
                    2,
                    "data/rule.xml",
                    rule_write("ir.rule", &[("domain_force", "[('gone', '=', 1)]")]),
                ),
            ];
            rule_messages("18.0", &files)
        };
        assert_eq!(found("only_a"), ["with demo data, 'gone': t.a has no field 'gone'"]);
        assert_eq!(found("of_main"), [""; 0]);
    }

    #[test]
    fn a_rule_created_without_a_model_is_in_no_database_with_demo_data() {
        let found = |rel, data: &str| {
            let files = [
                (1, rel, data.to_owned()),
                (1, "demo/rule.xml", rule_write("ir.rule", &[("model_id", "t_b")])),
                (2, "data/rule.xml", rule_write("ir.rule", &[BY_ONLY_A])),
            ];
            rule_messages("18.0", &files)
        };
        let with_model = rule_write("ir.rule", &[("model_id", "t_a"), BY_NAME]);
        assert_eq!(found("data/rule.xml", &with_model), [MOVED_GAP]);
        assert_eq!(found("data/rule.xml", &rule_write("ir.rule", &[BY_NAME])), [""; 0]);
        let row = "id,name,model_id:id,active\nrule,Rule,base.model_t_a,1\n";
        assert_eq!(found("data/ir.rule.csv", row), [MOVED_GAP]);
        assert_eq!(found("data/ir.rule.csv", "id,name,active\nrule,Rule,1\n"), [""; 0]);
    }

    #[test]
    fn a_dependent_moves_no_rule_in_the_demo_state_of_its_dependency() {
        let data = |active| rule_write("ir.rule", &[("model_id", "t_a"), BY_ONLY_A, ("active", active)]);
        let data = |active| data(active).replace("owner.rule", "main.rule");
        let write = |fields: &[(&str, &str)]| rule_write("ir.rule", fields).replace("owner.rule", "main.rule");
        let moved = || write(&[("model_id", "t_b")]);
        let on = || write(&[("active", "True")]);
        let found = |files: &[(usize, &str, String)]| rule_messages("14.0", files);
        let rule = |active| (2, "data/rule.xml", data(active));
        assert_eq!(found(&[rule("True"), (2, "demo/rule.xml", moved())]), [MOVED_GAP]);
        assert_eq!(found(&[rule("True"), (3, "demo/rule.xml", moved())]), [""; 0]);
        let broken = [(2, "data/rule.xml", data("False").replace("only_a", "gone"))];
        assert_eq!(found(&[&broken[..], &[(3, "demo/rule.xml", on())]].concat()), [""; 0]);
        let mended = [(2, "demo/rule.xml", moved()), (3, "demo/rule.xml", write(&[BY_NAME]))];
        assert_eq!(found(&[&[rule("True")], &mended[..]].concat()), [MOVED_GAP]);
        // A dependent may add `only_a` to the model its own data moves the rule to.
        let switched = [rule("False"), (2, "demo/rule.xml", on()), (3, "data/rule.xml", moved())];
        assert_eq!(found(&switched), [""; 0]);
    }

    #[test]
    fn the_demo_state_reads_the_rule_model_of_the_series() {
        let found = |series: &str, model: &str| {
            let domain = |field: &str| {
                let name = if model == "ir.access" { "domain" } else { "domain_force" };
                (name.to_owned(), format!("[('{field}', '=', 1)]"))
            };
            let (name, by_name) = domain("name");
            let (_, by_only_a) = domain("only_a");
            let data = rule_write(model, &[("model_id", "t_a"), ("operation", "r"), (&name, &by_name)]);
            let files = [
                (1, "data/rule.xml", data),
                (1, "demo/rule.xml", rule_write(model, &[("model_id", "t_b")])),
                (2, "data/rule.xml", rule_write(model, &[(&name, &by_only_a)])),
            ];
            rule_messages(series, &files)
        };
        assert_eq!(found("20.0", "ir.access"), [MOVED_GAP]);
        assert_eq!(found("19.0", "ir.access"), [""; 0]);
        assert_eq!(found("19.0", "ir.rule"), [MOVED_GAP]);
        assert_eq!(found("20.0", "ir.rule"), [""; 0]);
    }

    #[test]
    fn a_relation_the_demo_data_of_the_module_rewrites_comes_after_the_domain_from_15() {
        let field = |fields: &str| format!(r#"<record id="field_x_to" model="ir.model.fields">{fields}</record>"#);
        let data = field(
            r#"<field name="name">x_to</field><field name="model_id" ref="base.model_t_a"/>
            <field name="ttype">many2one</field><field name="relation">t.a</field>"#,
        );
        let domain = ("domain_force", "[('x_to.only_a', '=', 1)]");
        let rule = rule_write("ir.rule", &[("model_id", "t_a"), domain]).replace("owner.rule", "main.rule");
        let files = [
            (2, "data/rule.xml", data + &rule),
            (2, "demo/fields.xml", field(r#"<field name="relation">t.b</field>"#)),
        ];
        let gap = "with demo data, 'x_to.only_a': t.b has no field 'only_a'";
        assert_eq!(rule_messages("14.0", &files), [gap]);
        assert_eq!(rule_messages("15.0", &files), [""; 0]);
    }

    #[test]
    fn field_types_differ_by_the_type_odoo_gives_each_class() {
        assert!(!types_differ("Binary", "Image"));
        assert!(!types_differ("Image", "Binary"));
        assert!(types_differ("Char", "Integer"));
        assert!(types_differ("Selection", "Reference"));
        assert!(types_differ("Integer", "Many2oneReference"));
        assert!(!types_differ(UNREAD_TYPE, "Char"));
        assert!(!types_differ("Char", UNREAD_TYPE));
    }

    #[test]
    fn a_definition_keeps_what_it_sets_under_an_orm_subclass_by_the_class_rule() {
        let at = |s: &str| Series::parse(s);
        let lineage = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        let (binary, image, selection) = (
            lineage(&["Binary"]),
            lineage(&["Image", "Binary"]),
            lineage(&["Selection"]),
        );
        let binary = ("Binary", binary.as_slice());
        let image = ("Image", image.as_slice());
        assert_eq!(keeps_set(at("20.0"), binary, image), Some(true));
        assert_eq!(keeps_set(at("saas~14.4"), binary, image), Some(true));
        assert_eq!(keeps_set(at("saas~14.3"), binary, image), Some(false));
        assert_eq!(keeps_set(None, binary, image), None);
        assert_eq!(keeps_set(at("14.0"), image, binary), Some(true));
        assert_eq!(keeps_set(at("20.0"), image, binary), Some(false));
        let selection = ("Selection", selection.as_slice());
        assert_eq!(
            keeps_set(None, selection, ("Integer", &["Integer".to_owned()])),
            Some(false)
        );
    }

    #[test]
    fn an_asset_record_adds_its_path_to_web_assets_qweb_from_16_0() {
        let glob = |fields: &str, series: &str| {
            let record = format!(r#"<odoo><record id="a" model="ir.asset">{fields}</record></odoo>"#);
            let facts = crate::xml::analyze(&record, Series::parse(series));
            qweb_asset_glob(&facts.writes[0], Series::parse(series))
        };
        let on = |bundle: &str, rest: &str| {
            format!(r#"<field name="bundle">{bundle}</field><field name="path">/m/a.xml</field>{rest}"#)
        };
        let qweb = on("web.assets_qweb", "");
        assert_eq!(glob(&qweb, "16.0").as_deref(), Some("m/a.xml"));
        assert_eq!(glob(&qweb, "saas~15.4"), None);
        assert_eq!(glob(&qweb, "unknown"), None);
        let directive = |d: &str| on("web.assets_qweb", &format!(r#"<field name="directive">{d}</field>"#));
        assert_eq!(glob(&directive("append"), "18.0").as_deref(), Some("m/a.xml"));
        assert_eq!(glob(&directive("include"), "18.0"), None);
        assert_eq!(glob(&directive("remove"), "18.0"), None);
        let opaque = on("web.assets_qweb", r#"<field name="directive" eval="x"/>"#);
        assert_eq!(glob(&opaque, "18.0"), None);
        assert_eq!(glob(&on(" web.assets_qweb", ""), "18.0"), None);
        assert_eq!(glob(&on("web.assets_backend", ""), "18.0"), None);
        let url = r#"<field name="bundle">web.assets_qweb</field><field name="path">https://x.test/a.xml</field>"#;
        assert_eq!(glob(url, "18.0"), None);
        let other = r#"<odoo><record id="a" model="ir.ui.view"><field name="bundle">web.assets_qweb</field><field name="path">m/a.xml</field></record></odoo>"#;
        let facts = crate::xml::analyze(other, Series::parse("18.0"));
        assert_eq!(qweb_asset_glob(&facts.writes[0], Series::parse("18.0")), None);
    }

    #[test]
    fn a_domain_python_takes_as_false_is_lacking() {
        assert!(lacks_domain(Merged::Unset));
        assert!(lacks_domain(Merged::Known(&OptionValue::Falsy)));
        assert!(lacks_domain(Merged::Known(&OptionValue::Bool(false))));
        assert!(lacks_domain(Merged::Known(&OptionValue::Strs(vec![]))));
        assert!(!lacks_domain(Merged::Known(&OptionValue::Strs(vec![
            "code".to_owned()
        ]))));
        assert!(!lacks_domain(Merged::Unknown));
    }

    #[test]
    fn a_patch_is_named_before_17_0() {
        let at = |s: &str| Series::parse(s);
        assert!(patch_form(at("16.0"), true));
        assert!(!patch_form(at("16.0"), false));
        assert!(!patch_form(at("17.0"), true));
        assert!(patch_form(at("17.0"), false));
        assert!(patch_form(None, true) && patch_form(None, false));
    }

    #[test]
    fn the_loader_reads_requires_up_to_saas_16_2() {
        assert!(reads_requires(Series::parse("14.0")));
        assert!(reads_requires(Series::parse("saas~16.2")));
        assert!(!reads_requires(Series::parse("saas~16.3")));
        assert!(!reads_requires(None));
    }

    #[test]
    fn everyone_writes_report_from_saas_19_1_and_on_an_unknown_series() {
        let write = Perms {
            read: true,
            write: true,
            ..Perms::default()
        };
        let read = Perms {
            read: true,
            ..Perms::default()
        };
        let qualified = everyone_row("base.group_everyone", write);
        let message =
            |row: &AccessRow, module: &str, series: &str| public_write_message(row, module, Series::parse(series));
        assert!(message(&qualified, "desk", "20.0").is_some());
        assert!(message(&qualified, "desk", "saas~19.1").is_some());
        assert!(public_write_message(&qualified, "desk", None).is_some());
        assert!(message(&qualified, "desk", "18.0").is_none());
        assert!(message(&qualified, "desk", "19.0").is_none());
        assert!(message(&everyone_row("base.group_everyone", read), "desk", "20.0").is_none());
        let unqualified = everyone_row("group_everyone", write);
        assert!(message(&unqualified, "desk", "20.0").is_none());
        assert!(message(&unqualified, "base", "20.0").is_some());
    }

    #[test]
    fn language_suffix_is_cut_from_saas_18_2_and_on_an_unknown_series() {
        let name = |series: &str| field_name("res.partner", "name@fr", Series::parse(series));
        assert_eq!(field_name("res.partner", "name@fr", None), "name");
        assert_eq!(name("saas~18.1"), "name@fr");
        assert_eq!(name("saas~18.2"), "name");
        assert_eq!(name("19.0"), "name");
        assert_eq!(field_name("res.partner", "name", None), "name");
    }

    #[test]
    fn language_suffix_of_an_ir_property_field_stays_on_an_unknown_series() {
        let property = |series: Option<Series>| field_name("ir.property", "value@fr", series);
        assert_eq!(property(None), "value@fr");
        assert_eq!(property(Series::parse("saas~18.2")), "value");
    }

    #[test]
    fn model_access_rows_load_below_saas_19_4() {
        let reads = |series: &str| reads_model_access(Series::parse(series));
        assert!(reads_model_access(None));
        assert!(reads("18.0") && reads("saas~19.3"));
        assert!(!reads("saas~19.4") && !reads("20.0"));
    }

    #[test]
    fn parent_path_counts_from_saas_11_3_and_on_an_unknown_series() {
        let stores = |series: &str| stores_parent_path(Series::parse(series));
        assert!(stores_parent_path(None));
        assert!(!stores("9.0") && !stores("10.0") && !stores("11.0") && !stores("saas~11.2"));
        assert!(stores("saas~11.3") && stores("saas~11.4") && stores("12.0"));
    }

    #[test]
    fn child_of_matches_parent_path_on_any_field_before_saas_18_1() {
        let children = |series: &str, is_parent| parent_path_children(Series::parse(series), is_parent);
        assert!(parent_path_children(None, false));
        assert!(children("18.0", false));
        assert!(!children("saas~18.1", false) && !children("20.0", false));
        assert!(children("saas~18.1", true) && children("20.0", true));
    }

    #[test]
    fn repeated_labels_warn_from_saas_11_2_and_on_an_unknown_series() {
        let warns = |series: &str| warns_on_labels(Series::parse(series));
        assert!(warns_on_labels(None));
        assert!(!warns("9.0") && !warns("10.0") && !warns("11.0") && !warns("saas~11.1"));
        assert!(warns("saas~11.2") && warns("saas~11.3") && warns("12.0"));
    }

    #[test]
    fn only_9_0_to_9_saas_10_fetch_the_view_type_of_the_class() {
        let fetches = |series: &str| fetches_own_view(Series::parse(series));
        assert!(fetches("9.0") && fetches("9.saas~10"));
        assert!(!fetches("9.saas~11"));
        assert!(!fetches("10.0") && !fetches("12.0") && !fetches("18.0"));
        assert!(!fetches_own_view(None));
    }

    #[test]
    fn tree_is_generated_below_18_0_and_on_an_unknown_series() {
        let generated = |kind: &str, series: &str| generated_view(kind, Series::parse(series));
        assert!(generated("tree", "17.0") && generated("tree", "saas~17.4") && generated_view("tree", None));
        assert!(!generated("tree", "18.0") && !generated("tree", "19.0") && !generated("tree", "20.0"));
        assert!(generated("form", "18.0") && generated("list", "18.0"));
        assert!(!generated("activity", "18.0") && generated("activity", "12.0"));
    }

    #[test]
    fn the_no_access_message_follows_the_series() {
        let message = |series: Option<&str>| no_access_message("x.y", series.and_then(Series::parse));
        let model_access = "model 'x.y' has no ir.model.access rule, so only the superuser can use it";
        let ir_access = "model 'x.y' has no ir.access rule with a group, so only the superuser can use it";
        for series in [Some("9.0"), Some("10.0"), Some("saas~19.3"), None] {
            assert_eq!(message(series), model_access, "{series:?}");
        }
        for series in [Some("saas~19.4"), Some("20.0")] {
            assert_eq!(message(series), ir_access, "{series:?}");
        }
    }

    /// How the Odoo of `series` takes a manifest read as `reads` in its own series.
    fn taken(reads: OdooReads, series: Option<Series>, installable: bool) -> Taken {
        Taken {
            reads: reads.on(series),
            installable,
        }
    }

    #[test]
    fn the_unknown_dependency_is_silent_on_a_manifest_the_dependents_odoo_reads() {
        let message = |reads: Option<OdooReads>, series: &str| {
            unknown_dependency("x", reads.map(|r| taken(r, Series::parse(series), true)), false)
        };
        let unreadable = Some("Odoo cannot read the manifest of module 'x'");
        assert_eq!(message(Some(OdooReads::No), "9.0").as_deref(), unreadable);
        assert_eq!(message(Some(OdooReads::AsPython2), "9.0"), None);
        assert_eq!(message(Some(OdooReads::AsPython2), "10.0"), None);
        assert_eq!(message(Some(OdooReads::AsPython2), "11.0").as_deref(), unreadable);
        assert_eq!(message(Some(OdooReads::AsExpression), "9.0"), None);
        assert_eq!(message(Some(OdooReads::AsExpression), "10.0").as_deref(), unreadable);
        assert_eq!(message(Some(OdooReads::AsPython2Expression), "9.0"), None);
        assert_eq!(
            message(Some(OdooReads::AsPython2Expression), "10.0").as_deref(),
            unreadable
        );
        for reads in [
            OdooReads::AsPython2,
            OdooReads::AsExpression,
            OdooReads::AsPython2Expression,
        ] {
            assert_eq!(
                unknown_dependency("x", Some(taken(reads, None, true)), false).as_deref(),
                unreadable,
                "{reads:?}"
            );
        }
        let absent = Some("module 'x' is not on the addons path");
        assert_eq!(message(None, "9.0").as_deref(), absent);
    }

    #[test]
    fn the_unknown_dependency_names_an_uninstallable_module_odoo_reads() {
        let message = |reads: Option<OdooReads>, series: &str| {
            unknown_dependency("x", reads.map(|r| taken(r, Series::parse(series), false)), true)
        };
        let retired = Some("module 'x' is not installable: its manifest sets installable to False");
        let unreadable = Some("Odoo cannot read the manifest of module 'x'");
        assert_eq!(message(None, "18.0").as_deref(), retired);
        assert_eq!(message(Some(OdooReads::AsPython2), "9.0").as_deref(), retired);
        assert_eq!(message(Some(OdooReads::AsExpression), "9.0").as_deref(), retired);
        assert_eq!(message(Some(OdooReads::AsPython2Expression), "9.0").as_deref(), retired);
        assert_eq!(message(Some(OdooReads::AsPython2), "11.0").as_deref(), unreadable);
        assert_eq!(message(Some(OdooReads::No), "11.0").as_deref(), unreadable);
        assert_eq!(message(Some(OdooReads::AsExpression), "10.0").as_deref(), unreadable);
    }

    #[test]
    fn a_write_checks_a_tuple_outside_saas_17_2_to_19_2() {
        let checked = |series: &str| tuple_checked(Series::parse(series));
        assert!(checked("9.0") && checked("saas~17.1"));
        assert!(!checked("saas~17.2") && !checked("18.0"));
        assert!(!checked("saas~18.1") && !checked("19.0") && !checked("saas~19.2"));
        assert!(checked("saas~19.3") && checked("20.0"));
        assert!(!tuple_checked(None));
    }

    #[test]
    fn a_tuple_takes_a_selection_add_from_saas_18_1() {
        let takes = |series: &str| tuple_listed(Series::parse(series));
        assert!(!takes("saas~17.1") && !takes("18.0"));
        assert!(takes("saas~18.1") && takes("20.0"));
        assert!(!tuple_listed(None));
    }

    #[test]
    fn a_lone_selection_add_applies_through_saas_14_3() {
        let applied = |series: &str| lone_add_applied(Series::parse(series));
        assert!(applied("13.0") && applied("14.0") && applied("saas~14.3"));
        assert!(!applied("saas~14.4") && !applied("15.0"));
        assert!(!lone_add_applied(None));
    }

    #[test]
    fn a_selection_add_label_is_looked_up_before_ondelete_from_saas_19_3() {
        let first = |series: &str| labels_before_ondelete(Series::parse(series));
        assert!(!first("18.0") && !first("saas~19.2"));
        assert!(first("saas~19.3") && first("20.0"));
        assert!(!labels_before_ondelete(None));
    }

    #[test]
    fn a_selection_add_label_is_looked_up_at_the_end_through_saas_17_1() {
        let late = |series: &str| labels_at_end(Series::parse(series));
        assert!(late("14.0") && late("17.0") && late("saas~17.1"));
        assert!(!late("saas~17.2") && !late("18.0"));
        assert!(!labels_at_end(None));
    }

    #[test]
    fn a_definition_labels_a_value_as_a_pair_or_where_the_scan_cannot_read_it() {
        let labels = |args: &str| {
            let src = format!("class X(models.Model):\n    _inherit = 'x'\n    f = fields.Selection({args})\n");
            may_label(&analyze(&src, None).classes.remove(0).fields.remove(0), "held")
        };
        assert!(labels("selection_add=[('held', 'Held')]") && labels("selection_add=[['held', 'Held']]"));
        assert!(labels("selection=[('draft', 'Draft')]") && labels("selection='_values'"));
        assert!(labels("selection_add=HELD") && labels("selection_add=[ITEM]") && labels("**attrs"));
        assert!(!labels("selection_add=[('held',)]") && !labels("selection_add=[('held', 'Held', 'On hold')]"));
        assert!(!labels("selection_add=['held']") && !labels("selection_add=[('done', 'Done')]"));
        assert!(!labels("string='Held'"));
    }

    #[test]
    fn a_tuple_selection_add_is_refused_through_saas_19_3() {
        let refused = |series: &str| tuple_add_refused(Series::parse(series));
        assert!(refused("14.0") && refused("18.0") && refused("saas~19.3"));
        assert!(!refused("saas~19.4") && !refused("20.0"));
        assert!(!tuple_add_refused(None));
    }

    #[test]
    fn a_csv_cell_passes_in_any_case_from_saas_14_3() {
        let values = FxHashSet::from_iter(["draft"]);
        let passes = |cell: &str, series: Option<Series>| csv_label(&[], &values, cell, series);
        assert!(!passes("DRAFT", Series::parse("9.0")) && !passes("DRAFT", Series::parse("saas~14.2")));
        assert!(passes("draft", Series::parse("saas~14.2")));
        assert!(passes("DRAFT", Series::parse("saas~14.3")) && passes("DRAFT", Series::parse("18.0")));
        assert!(passes("DRAFT", None));
        assert!(!passes("done", None));
    }

    #[test]
    fn applies_sql_constraints_before_19_and_table_objects_from_19() {
        let applied = |source, series: &str| applies(source, Series::parse(series));
        assert!(
            applied(DefinitionSource::SqlConstraints, "18.0") && !applied(DefinitionSource::SqlConstraints, "19.0")
        );
        assert!(!applied(DefinitionSource::TableObject, "18.0") && applied(DefinitionSource::TableObject, "19.0"));
        assert!(applies(DefinitionSource::SqlConstraints, None) && applies(DefinitionSource::TableObject, None));
    }

    #[test]
    fn derives_labels_as_python_title_case() {
        assert_eq!(derived_label("partner_id"), "Partner");
        assert_eq!(derived_label("tag_ids"), "Tag");
        assert_eq!(derived_label("parent_id_ids"), "Parent Id");
        assert_eq!(derived_label("x_studio_9a_date"), "X Studio 9A Date");
        assert_eq!(derived_label("is_VAT"), "Is Vat");
        assert_eq!(derived_label("id"), "Id");
    }

    #[test]
    fn adds_magic_fields_by_series() {
        let era = |series: &str| magic_era(Series::parse(series));
        assert_eq!(era("12.0"), MagicEra::RegistryMerge);
        assert_eq!(era("saas~12.4"), MagicEra::RegistryMerge);
        assert_eq!(era("saas~12.5"), MagicEra::Setup);
        assert_eq!(era("saas~14.3"), MagicEra::Setup);
        assert_eq!(era("saas~14.4"), MagicEra::Metaclass);
        assert_eq!(era("18.0"), MagicEra::Metaclass);
        assert_eq!(era("saas~18.1"), MagicEra::Base);
        assert_eq!(magic_era(None), MagicEra::Metaclass);
        assert!(has_last_update(Series::parse("16.0")) && !has_last_update(Series::parse("saas~16.1")));
        assert!(!has_last_update(None));
    }

    /// Each bound of `CACHE_KEY_GLOBALS` with the series on either side of it.
    #[test]
    fn cache_keys_read_the_globals_of_the_series() {
        let global = |name: &str, series: &str| cache_global(name, Series::parse(series));
        assert!(!global("time", "saas~17.1") && global("time", "saas~17.2") && !global("time", "19.0"));
        assert!(global("warnings", "18.0") && !global("warnings", "saas~18.1") && global("warnings", "saas~18.2"));
        assert!(!global("warnings", "saas~16.3") && global("warnings", "saas~16.4") && !global("warnings", "19.0"));
        assert!(!global("Counter", "saas~13.3") && global("Counter", "saas~13.4"));
        assert!(global("Counter", "saas~18.2") && !global("Counter", "saas~18.3"));
        assert!(!global("method", "saas~18.4") && global("method", "19.0") && global("method", "20.0"));
        assert!(global("ormcache", "saas~18.4") && !global("ormcache", "19.0"));
        assert!(global("getargspec", "13.0") && !global("getargspec", "saas~13.1"));
        assert!(!global("signature", "13.0") && global("signature", "saas~13.1") && !global("signature", "19.0"));
        assert!(!global("pycompat", "10.0") && global("pycompat", "11.0"));
        assert!(global("pycompat", "12.0") && !global("pycompat", "saas~12.1"));
        assert!(global("dummy_cache", "saas~16.3") && !global("dummy_cache", "saas~16.4"));
        assert!(global("cache", "saas~18.1") && !global("cache", "saas~18.2"));
        assert!(!global("Parameter", "saas~16.1") && global("Parameter", "saas~16.2"));
        assert!(global("Parameter", "saas~18.4") && !global("Parameter", "19.0"));
        assert!(!global("typing", "18.0") && global("typing", "saas~18.1") && !global("typing", "19.0"));
        assert!(!global("threading", "saas~18.2") && global("threading", "saas~18.3"));
        assert!(global("threading", "saas~18.4") && !global("threading", "19.0"));
        assert!(!global("_logger", "9.0") && global("_logger", "10.0") && !global("getargspec", "9.0"));
        assert!(cache_global("time", None) && cache_global("method", None) && !cache_global("lang", None));
    }

    /// `Series::parse` reads a bare `13.5` as well, so nothing else keeps a SaaS bound of the
    /// `REPORT_TAG`, `MEMBER_SERIES` and `CACHE_KEY_GLOBALS` tables spelled `saas~X.Y`.
    #[test]
    fn bounds_spell_a_saas_series_with_the_tilde() {
        let specs = MEMBER_SERIES.iter().chain(CACHE_KEY_GLOBALS).map(|(spec, _)| *spec);
        for spec in std::iter::once(REPORT_TAG).chain(specs) {
            for clause in spec.split(',') {
                let bound = clause.trim_start_matches(['<', '>', '=', '!']);
                let minor = Series::parse(bound).expect("a bound parses").minor;
                assert!(minor == 0 || bound.starts_with("saas~"), "{spec}: {bound}");
            }
        }
    }

    #[test]
    fn shadows_only_the_members_the_series_has() {
        let shadows = |name: &str, series: &str| shadowed_member(name, Series::parse(series)).is_some();
        assert!(shadows("copy", "12.0") && shadows("env", "20.0") && shadows("grouped", "16.0"));
        assert!(!shadows("has_access", "17.0") && shadows("has_access", "18.0"));
        assert!(!shadows("_read_grouping_sets", "19.0") && shadows("_read_grouping_sets", "20.0"));
        assert!(shadows("toggle_active", "18.0") && !shadows("toggle_active", "20.0"));
        assert!(!shadows("_table_query", "saas~13.4") && shadows("_table_query", "saas~13.5"));
        assert!(shadows("_table_query", "19.0") && shadows("_table_query", "saas~19.4"));
        assert!(!shadows("_table_query", "20.0"));
        assert!(!shadows("_condition_to_sql", "17.0") && shadows("_condition_to_sql", "saas~17.1"));
        assert!(shadows("_condition_to_sql", "saas~18.3") && !shadows("_condition_to_sql", "saas~18.4"));
        assert!(!shadows("_condition_to_sql", "19.0") && !shadows("_condition_to_sql", "20.0"));
        assert!(!shadows("_name_search", "16.0") && !shadows("copied", "18.0"));
        assert!(shadowed_member("has_access", None).is_none() && shadowed_member("copy", None).is_some());
        let eighteen = Series::parse("18.0");
        assert_eq!(
            shadowed_member("_table_query", eighteen).as_deref(),
            Some("attribute _table_query of BaseModel")
        );
        assert_eq!(
            shadowed_member("copy", eighteen).as_deref(),
            Some("method copy() of BaseModel")
        );
    }

    #[test]
    fn shadows_the_members_cached_model_has_in_the_series() {
        let shadows = |name: &str, series: Option<&str>| cached_member(name, series.and_then(Series::parse));
        assert!(shadows("get_all", Some("saas~19.3")).is_none());
        assert_eq!(
            shadows("get_all", Some("saas~19.4")).as_deref(),
            Some("method get_all() of CachedModel")
        );
        assert!(shadows("get_all", None).is_none() && shadows("_cached_data", None).is_some());
        assert_eq!(
            shadows("_cached_data_fields", None).as_deref(),
            Some("attribute _cached_data_fields of CachedModel")
        );
        assert!(shadows("_clear_cache_name", Some("20.0")).is_none());
        assert!(shadows("_cached_data_fields", Some("18.0")).is_none());
    }

    #[test]
    fn a_file_the_scan_cannot_read_at_all_hides_od230_in_its_scope_and_beside_the_model() {
        let manifest = |depends: &str| format!("{{'version': '18.0.1.0', 'depends': [{depends}]}}");
        let python = |source: &str| crate::project::SourceFile {
            path: std::path::PathBuf::new(),
            rel: String::new(),
            rank: None,
            demo: false,
            facts: analyze(source, Series::parse("18.0")),
            suppressions: Default::default(),
            mentions: Default::default(),
        };
        let hook = "class B(models.Model):\n    _inherit = 'owned.hook'\n\n    def _compute_x(self):\n        pass\n";
        let od230 = |unread: Option<usize>| {
            // `main` extends the model of `owner` and sees `other`; `sibling` extends `owner` alone.
            let mut modules = vec![
                crate::project::module("base", &manifest("")),
                crate::project::module("owner", &manifest("'base'")),
                crate::project::module("main", &manifest("'owner', 'other'")),
                crate::project::module("sibling", &manifest("'owner'")),
                crate::project::module("other", &manifest("'base'")),
            ];
            modules[1]
                .python
                .push(python("class A(models.Model):\n    _name = 'owned.hook'\n"));
            modules[2].python.push(python(hook));
            if let Some(mi) = unread {
                modules[mi].unread_text = true;
            }
            let index = Index::build(&modules, None);
            let diags = check_module(&index, 2, Series::parse("18.0"));
            diags.iter().filter(|(_, d)| d.code == "OD230").count()
        };
        assert_eq!(od230(None), 1);
        assert_eq!(od230(Some(4)), 0, "a module main sees");
        assert_eq!(od230(Some(3)), 0, "a module whose scope holds a class of the model");
    }

    #[test]
    fn a_model_class_of_test_code_needs_no_access_row() {
        let od401 = |rel: &str| {
            let mut modules = vec![
                crate::project::module("base", "{}"),
                crate::project::module("m", "{'version': '18.0.1.0', 'depends': ['base']}"),
            ];
            modules[1].python.push(crate::project::SourceFile {
                path: std::path::PathBuf::new(),
                rel: rel.to_owned(),
                rank: None,
                demo: false,
                facts: analyze("class C(models.Model):\n    _name = 'm.c'\n", Series::parse("18.0")),
                suppressions: Default::default(),
                mentions: Default::default(),
            });
            let index = Index::build(&modules, None);
            let diags = check_module(&index, 1, Series::parse("18.0"));
            diags.iter().filter(|(_, d)| d.code == "OD401").count()
        };
        for rel in ["models/a.py", "a.py", "models/tests/a.py"] {
            assert_eq!(od401(rel), 1, "{rel}");
        }
        // Odoo imports only the top-level `tests` package, and only for a test run.
        for rel in ["tests/test_a.py", "tests.py"] {
            assert_eq!(od401(rel), 0, "{rel}");
        }
    }

    #[test]
    fn log_access_is_dropped_only_when_each_class_that_may_come_last_drops_it() {
        let python = |rel: &str, source: &str| crate::project::SourceFile {
            path: std::path::PathBuf::new(),
            rel: rel.to_owned(),
            rank: None,
            demo: false,
            facts: analyze(source, Series::parse("18.0")),
            suppressions: Default::default(),
            mentions: Default::default(),
        };
        // Odoo loads the files in the order of imports, which the index does not hold.
        let od324 = |one: &str, other: &str| {
            let mut modules = vec![
                crate::project::module("base", "{}"),
                crate::project::module("m", "{'version': '18.0.1.0', 'depends': ['base']}"),
            ];
            let model = "class A(models.Model):\n    _name = 'm.a'\n    create_date = fields.Datetime(required=True)\n";
            modules[1].python.push(python("models/a.py", model));
            for (rel, value) in [("models/b.py", one), ("models/c.py", other)] {
                let class = format!("class B(models.Model):\n    _inherit = 'm.a'\n    _log_access = {value}\n");
                modules[1].python.push(python(rel, &class));
            }
            modules[1].data.push(crate::project::SourceFile {
                path: std::path::PathBuf::new(),
                rel: "data/a.xml".to_owned(),
                rank: Some(0),
                demo: false,
                facts: crate::xml::analyze("<odoo><record id='a' model='m.a'/></odoo>", Series::parse("18.0")),
                suppressions: Default::default(),
                mentions: Default::default(),
            });
            let index = Index::build(&modules, None);
            let diags = check_module(&index, 1, Series::parse("18.0"));
            diags.iter().filter(|(_, d)| d.code == "OD324").count()
        };
        assert_eq!(od324("False", "False"), 1);
        assert_eq!(od324("False", "None"), 1, "Odoo reads the truth of the value");
        assert_eq!(od324("True", "False"), 0);
        assert_eq!(od324("False", "True"), 0);
        assert_eq!(od324("False", "LOGS"), 0);
    }

    /// Which of the two rules on repeated ids report the data `files` of a module `m`, with what
    /// each message says is overwritten, or the models it says clash.
    fn repeats(series: &str, files: &[(&str, &str)]) -> Vec<String> {
        repeats_in("m", series, files)
    }

    fn repeats_in(module: &str, series: &str, files: &[(&str, &str)]) -> Vec<String> {
        fn file<F>(rel: String, rank: Option<usize>, facts: F) -> crate::project::SourceFile<F> {
            crate::project::SourceFile {
                path: std::path::PathBuf::new(),
                rel,
                rank,
                demo: false,
                facts,
                suppressions: Default::default(),
                mentions: Default::default(),
            }
        }
        let series = Series::parse(series);
        let models = "class A(models.Model):
    _name = 'm.a'
    name = fields.Char()
    sequence = fields.Integer()
    props = fields.Properties(definition='parent_id.definition')
    tag_ids = fields.Many2many('m.a')
    line_ids = fields.One2many('m.b', 'a_id')
    far_ids = fields.One2many('far.model', 'a_id')

class B(models.Model):
    _name = 'm.b'
    name = fields.Char()
    part_ids = fields.One2many('m.c', 'b_id')
    tag_id = fields.Many2one('m.c')

class C(models.Model):
    _name = 'm.c'
    name = fields.Char()

class Menu(models.Model):
    _name = 'ir.ui.menu'
    name = fields.Char()
    sequence = fields.Integer()
";
        let mut modules = vec![
            crate::project::module("base", "{}"),
            crate::project::module(module, "{'depends': ['base']}"),
        ];
        modules[1]
            .python
            .push(file("models/a.py".to_owned(), None, analyze(models, series)));
        for (rank, (kind, text)) in files.iter().enumerate() {
            let facts = match *kind {
                "xml" => crate::xml::analyze(text, series),
                model => crate::csvdata::analyze_on(text, model, &[], series),
            };
            modules[1].data.push(file(format!("{rank}.{kind}"), Some(rank), facts));
        }
        let index = Index::build(&modules, series);
        let diags = check_module(&index, 1, series).into_iter().map(|(_, d)| d);
        let repeated = diags.filter(|d| matches!(d.code, "OD303" | "OD323"));
        let said = |d: crate::facts::RawDiag| {
            let what = d.message.split("overwrites ").nth(1);
            let clash = d.message.split("already a record of ").nth(1);
            let what = what.or(clash).unwrap_or_default();
            format!("{} {}", d.code, what.split(';').next().unwrap_or_default())
        };
        repeated.map(|d| said(d).trim().to_owned()).collect()
    }

    #[test]
    fn a_theme_gives_its_templates_and_assets_models_of_their_own() {
        let template = r#"<odoo><template id="r"><div/></template></odoo>"#;
        let asset = r#"<odoo><asset id="r" name="A"><bundle>b</bundle><path>p</path></asset></odoo>"#;
        let clashes = |module: &str, series: &str, tag: &str, model: &str| {
            let record = format!(r#"<odoo><record id="r" model="{model}"/></odoo>"#);
            let found = |first, later| repeats_in(module, series, &[("xml", first), ("xml", later)]).join(" ");
            let (before, after) = (found(&record, tag), found(tag, &record));
            assert_eq!(
                before.contains("this definition is one of"),
                !after.is_empty(),
                "{before} / {after}"
            );
            !after.is_empty()
        };
        let cases = [
            ("ir.ui.view", [false, false, true, true, true, false]),
            ("theme.ir.ui.view", [true, true, false, false, false, false]),
            ("res.partner", [true; 6]),
        ];
        for (model, expected) in cases {
            for (series, clash) in ["9.0", "11.4", "11.5", "18.0", "20.0", ""].into_iter().zip(expected) {
                assert_eq!(clashes("theme_m", series, template, model), clash, "{series} {model}");
            }
            assert_eq!(clashes("m", "18.0", template, model), model != "ir.ui.view", "{model}");
        }
        for series in ["17.0", "20.0", ""] {
            assert!(!clashes("theme_m", series, asset, "theme.ir.asset"), "{series}");
            assert!(clashes("theme_m", series, asset, "ir.asset"), "{series}");
            assert!(!clashes("m", series, asset, "ir.asset"), "{series}");
        }
        let records =
            ["ir.ui.view", "theme.ir.ui.view"].map(|m| format!(r#"<odoo><record id="r" model="{m}"/></odoo>"#));
        let found = repeats_in("theme_m", "", &[("xml", &records[0]), ("xml", &records[1])]);
        assert_eq!(found.len(), 1, "only a tag has either model: {found:?}");
    }

    #[test]
    fn a_record_overwrites_what_a_tag_before_it_spells_out() {
        let said = |series: &str, tag: &str, fields: &[&str]| {
            let model = ["menuitem", "template"].map(|t| tag.starts_with(&format!("<{t}")));
            let model = match model {
                [true, _] => "ir.ui.menu",
                [_, true] => "ir.ui.view",
                _ => "ir.actions.report",
            };
            let fields: String = fields
                .iter()
                .map(|f| format!(r#"<field name="{f}">1</field>"#))
                .collect();
            let record = format!(r#"<record id="r" model="{model}">{fields}</record>"#);
            let (first, later) = (format!("<odoo>{tag}</odoo>"), format!("<odoo>{record}</odoo>"));
            let across = repeats(series, &[("xml", &first), ("xml", &later)]);
            let within = repeats(series, &[("xml", &format!("<odoo>{tag}{record}</odoo>"))]);
            (across.join(" "), within.len())
        };
        let menu = r#"<menuitem id="r" name="A" action="a" sequence="5" groups="base.group_user"/>"#;
        assert_eq!(said("18.0", menu, &["name"]), ("OD323 'name'".to_owned(), 1));
        let both = said("18.0", menu, &["sequence", "name"]);
        assert_eq!(both, ("OD323 'sequence', 'name'".to_owned(), 1));
        let report = r#"<report id="r" string="A" model="m" name="m.t" file="m.t"/>"#;
        let renamed = said("16.0", report, &["name", "report_file"]);
        assert_eq!(renamed, ("OD323 'name', 'report_file'".to_owned(), 1));
        let template = r#"<template id="r" inherit_id="t"><div/></template>"#;
        assert_eq!(said("18.0", template, &["arch"]).0, "OD323 'arch'");
        let silent = [
            (menu, "active"),
            (menu, "groups_id"),
            (menu, "parent_id"),
            (r#"<menuitem id="r" action="a"/>"#, "name"),
            (report, "multi"),
            (template, "name"),
            (template, "key"),
            (template, "type"),
        ];
        for (tag, field) in silent {
            assert_eq!(said("16.0", tag, &[field]), (String::new(), 0), "{field}");
        }
        let grown = said("18.0", menu, &["name", "active"]);
        assert_eq!(grown, (String::new(), 1), "OD323 takes an added field as an update");
        let record = r#"<odoo><record id="r" model="ir.ui.menu"><field name="name">A</field></record></odoo>"#;
        let tag = r#"<odoo><menuitem id="r" action="a"/></odoo>"#;
        let between = repeats("18.0", &[("xml", record), ("xml", tag), ("xml", record)]);
        assert_eq!(between.last().unwrap(), "OD323 'name'", "past the tag: {between:?}");
        assert_eq!(between.len(), 2);
        let numbered = |tag: &str, series: &str| {
            let first = format!("<odoo>{tag}</odoo>");
            let later = r#"<odoo auto_sequence="1"><record id="r" model="ir.ui.menu"/></odoo>"#;
            repeats(series, &[("xml", &first), ("xml", later)]).join(" ")
        };
        assert_eq!(numbered(menu, "16.0"), "");
        assert_eq!(numbered(menu, "17.0"), "OD323 its 'sequence'");
        assert_eq!(numbered(r#"<menuitem id="r" name="A"/>"#, "17.0"), "");
    }

    #[test]
    fn an_id_repeats_within_a_file_with_or_without_the_prefix_of_its_module() {
        let record = |id: &str| format!(r#"<record id="{id}" model="m.a"><field name="name">N</field></record>"#);
        let found = |first: &str, later: &str| {
            let text = format!("<odoo>{}{}</odoo>", record(first), record(later));
            repeats("18.0", &[("xml", &text)]).len()
        };
        assert_eq!(found("r", "m.r"), 1);
        assert_eq!(found("m.r", "r"), 1);
        assert_eq!(found("r", "n.r"), 0);
        assert_eq!(found("n.r", "n.r"), 1);
        assert_eq!(repeats("18.0", &[("m.a", "id,line_ids/name\nr,x\nm.r,y\n")]).len(), 1);
    }

    #[test]
    fn a_generated_sequence_replaces_a_named_one_from_17() {
        let named = r#"<record id="r" model="m.a"><field name="sequence">5</field></record>"#;
        let first = format!("<odoo>{named}</odoo>");
        let empty = r#"<odoo auto_sequence="1"><record id="r" model="m.a"/></odoo>"#;
        let phase = r#"<record id="r" model="m.a"><field name="name">N</field></record>"#;
        let phases = format!(r#"<odoo auto_sequence="1">{named}{phase}</odoo>"#);
        for (series, reported) in [("16.0", false), ("17.0", true), ("20.0", true), ("", false)] {
            let expected = |code: &str| Vec::from_iter(reported.then(|| format!("{code} its 'sequence'")));
            assert_eq!(repeats(series, &[("xml", &first), ("xml", empty)]), expected("OD323"));
            assert_eq!(repeats(series, &[("xml", &phases)]), expected("OD303"), "{series}");
        }
        let later = format!(r#"<odoo auto_sequence="1">{phase}</odoo>"#);
        let added = repeats("18.0", &[("xml", &first), ("xml", &later)]);
        assert!(
            added.is_empty(),
            "a record that adds a field reads as an update: {added:?}"
        );
        let props = |eval: &str| {
            let fields = format!(r#"<field name="sequence">5</field><field name="props" eval="{eval}"/>"#);
            format!(r#"<odoo><record id="r" model="m.a">{fields}</record></odoo>"#)
        };
        let merged = props("{'b': 1}").replace(r#"<field name="sequence">5</field>"#, "");
        let merged = merged.replace("<odoo>", r#"<odoo auto_sequence="1">"#);
        let files = [("xml", props("{'a': 1}")), ("xml", merged)];
        assert_eq!(
            repeats("18.0", &files.each_ref().map(|(k, t)| (*k, t.as_str()))),
            ["OD323 its 'sequence'"]
        );
        let unnumbered = repeats(
            "18.0",
            &[("xml", r#"<odoo><record id="r" model="m.a"/></odoo>"#), ("xml", empty)],
        );
        assert!(unnumbered.is_empty(), "no sequence to lose: {unnumbered:?}");
        let unseen = |text: &str| text.replace("m.a", "far.model");
        let far = repeats("18.0", &[("xml", &unseen(&first)), ("xml", &unseen(empty))]);
        assert!(
            far.is_empty(),
            "a model the scan does not see may have no sequence: {far:?}"
        );
    }

    #[test]
    fn a_data_file_merges_properties_from_18() {
        let write = |eval: &str| {
            format!(r#"<odoo><record id="r" model="m.a"><field name="props" eval="{eval}"/></record></odoo>"#)
        };
        let both = |series: &str, first: &str, later: &str| {
            !repeats(series, &[("xml", &write(first)), ("xml", &write(later))]).is_empty()
        };
        for (series, replaced) in [("17.0", true), ("18.0", false), ("20.0", false), ("", false)] {
            assert_eq!(both(series, "{'a': 1}", "{'b': 1}"), replaced, "{series}");
            assert!(both(series, "{'a': 1}", "{'b': 1, 'a': 2}"), "{series}");
        }
        assert!(!both("18.0", "{'a': 1}", "values"));
        assert!(!both("18.0", "values", "{'a': 1}"));
        assert!(both("18.0", "{'a': 1}", "False"));
        assert!(both("18.0", "{'a': 1}", "[]"));
        let unseen = |series: &str, first: &str, later: &str| {
            let files = [write(first), write(later)].map(|text| text.replace("m.a", "far.model"));
            !repeats(series, &[("xml", &files[0]), ("xml", &files[1])]).is_empty()
        };
        assert!(!unseen("18.0", "{'a': 1}", "{'b': 1}"), "it may be a Properties field");
        assert!(unseen("17.0", "{'a': 1}", "{'b': 1}"));
        assert!(unseen("18.0", "{'a': 1}", "{'a': 2}"));
        for later in ["[]", "False", "5"] {
            assert!(unseen("18.0", "{'a': 1}", later), "{later}");
        }
    }

    #[test]
    fn an_eval_that_names_no_row_replaces_an_x2many_only_where_odoo_clears_it() {
        let both = |series: &str, field: &str, later: &str| {
            let record = |value: &str| {
                format!(r#"<odoo><record id="r" model="m.a"><field name="{field}" {value}/></record></odoo>"#)
            };
            let first = record(r#"eval="[(6, 0, [1])]""#);
            !repeats(series, &[("xml", &first), ("xml", &record(later))]).is_empty()
        };
        for field in ["line_ids", "tag_ids"] {
            for series in ["9.0", "12.4", "12.5", "20.0", ""] {
                assert!(!both(series, field, r#"eval="[]""#), "{series}");
                for cleared in ["False", "None", "()"] {
                    let clears = matches!(series, "12.5" | "20.0");
                    let eval = format!(r#"eval="{cleared}""#);
                    assert_eq!(both(series, field, &eval), clears, "{series} {cleared}");
                }
                for set in [r#"eval="[(5, 0, 0)]""#, r#"eval="rows""#, r#"eval="[]" search="[]""#] {
                    assert!(both(series, field, set), "{series} {set}");
                }
            }
        }
        for field in ["name", "unseen", "props"] {
            assert!(both("18.0", field, r#"eval="[]""#), "{field}");
        }
    }

    #[test]
    fn a_csv_row_replaces_lines_only_when_it_clears_them_or_names_one_again() {
        let model = "m.a";
        let said = |series: &str, header: &str, rows: [&str; 2]| {
            let [first, later] = rows.map(|row| format!("id,{header}\nr,{row}\n"));
            repeats(series, &[(model, &first), (model, &later)]).join(" ")
        };
        for column in [
            "line_ids/name",
            "line_ids/id",
            "line_ids/.id",
            "line_ids",
            "far_ids/name",
        ] {
            assert_eq!(said("18.0", column, ["x", "y"]), "", "{column}");
            assert_eq!(said("12.4", column, ["x", ""]), "", "{column}");
            assert_eq!(said("", column, ["x", ""]), "", "{column}");
            assert_eq!(
                said("12.5", column, ["x", ""]),
                "OD323 the fields both name",
                "{column}"
            );
        }
        assert_eq!(said("12.4", "tag_ids/id", ["x", ""]), "");
        assert_eq!(said("12.5", "tag_ids/id", ["x", ""]), "OD323 the fields both name");
        assert_eq!(said("9.0", "tag_ids/id", ["x", "y"]), "OD323 the fields both name");
        let emptied = said("18.0", "line_ids/name,line_ids/id,far_ids/name", ["x,,z", ",,w"]);
        assert_eq!(emptied, "OD323 'line_ids'", "the field once, not its columns");
        let again = |column: &str| said("18.0", column, ["k,x", "m.k,y"]);
        assert_eq!(again("line_ids/id,line_ids/name"), "OD323 'line_ids/name'");
        assert_eq!(again("line_ids/id,line_ids/tag_id/id"), "OD323 'line_ids/tag_id'");
        assert_eq!(again("line_ids/id,line_ids/part_ids/id"), "", "a line keeps its parts");
        assert_eq!(
            again("line_ids/id,line_ids/part_ids/name"),
            "",
            "a line keeps its parts"
        );
        assert_eq!(again("far_ids/id,far_ids/name"), "OD323 'far_ids/name'");
        assert_eq!(again("far_ids/id,far_ids/part/id"), "", "the part may be a One2many");
        let parts = |series: &str, later: &str| {
            let header = "line_ids/id,line_ids/part_ids/id,line_ids/part_ids/name";
            said(series, header, ["k,p,P", later])
        };
        assert_eq!(parts("18.0", "k,p,Q"), "OD323 'line_ids/part_ids/name'");
        assert_eq!(parts("18.0", "k,q,Q"), "");
        assert_eq!(parts("18.0", "k,,"), "OD323 'line_ids/part_ids'");
        assert_eq!(parts("18.0", "k,,\n,,q,Q"), "", "a row below fills the parts");
        assert_eq!(parts("12.4", "k,,"), "");
        assert_eq!(parts("", "k,,"), "");
        assert_eq!(parts("18.0", "l,,"), "");
    }

    #[test]
    fn a_csv_file_that_creates_an_id_twice_is_reported_whatever_it_writes() {
        let file = "id,line_ids/name\nr,x\nr,y\n";
        for (series, findings) in [("11.4", 0), ("11.5", 1), ("18.0", 1), ("", 0)] {
            assert_eq!(repeats(series, &[("m.a", file)]).len(), findings, "{series}");
        }
        let record = r#"<odoo><record id="r" model="m.a"/></odoo>"#;
        assert!(repeats("18.0", &[("xml", record), ("m.a", file)]).is_empty());
        assert_eq!(repeats("18.0", &[("m.a", file), ("xml", record)]).len(), 1);
        assert!(repeats("18.0", &[("m.a", "id,line_ids/name\nn.r,x\nn.r,y\n")]).is_empty());
        assert!(repeats("18.0", &[("m.a", "id\nr\nr\n")]).is_empty());
    }

    #[test]
    fn a_file_does_not_repeat_its_own_lines_across_files() {
        let rows = ["r,k,x\n", "r,j,z\nr,j,q\n"].map(|rows| format!("id,line_ids/id,line_ids/name\n{rows}"));
        let found = repeats("18.0", &[("m.a", &rows[0]), ("m.a", &rows[1])]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("OD303"), "{found:?}");
    }

    #[test]
    fn a_csv_column_of_an_unseen_field_replaces_what_a_one2many_could_not_hold() {
        let said = |header: &str| {
            let rows = ["x,z", "y,w"].map(|row| format!("id,{header}\nr,{row}\n"));
            repeats("18.0", &[("far.model", &rows[0]), ("far.model", &rows[1])]).join(" ")
        };
        assert_eq!(said("a,b"), "OD323 the fields both name");
        assert_eq!(said("a,b/id"), "OD323 'a'");
        assert_eq!(said("a/c,b/id"), "");
        assert_eq!(said("a/c,props.owner/id"), "OD323 'props.owner'");
    }

    #[test]
    fn a_selection_add_follows_base_in_a_module_with_empty_depends() {
        // In 18.0 `aaa` does not reach `base`, yet Odoo loads `base` alone first, so the field has
        // only 'a' when `aaa` adds 'b' without an ondelete policy.
        let python = |source: &str| crate::project::SourceFile {
            path: std::path::PathBuf::new(),
            rel: "models/thing.py".to_owned(),
            rank: None,
            demo: false,
            facts: analyze(source, Series::parse("18.0")),
            suppressions: Default::default(),
            mentions: Default::default(),
        };
        let mut modules = vec![
            crate::project::module("base", "{}"),
            crate::project::module("aaa", "{'version': '18.0.1.0.0'}"),
        ];
        modules[0].python.push(python(
            "class T(models.Model):\n    _name = 'x.thing'\n\n    state = fields.Selection([('a', 'A')], required=True)\n",
        ));
        modules[1].python.push(python(
            "class U(models.Model):\n    _inherit = 'x.thing'\n\n    state = fields.Selection(selection_add=[('b', 'B')])\n",
        ));
        let index = Index::build(&modules, None);
        let diags = check_module(&index, index.by_name["aaa"], Series::parse("18.0"));
        let lines = diags.iter().filter(|(_, d)| d.code == "OD216").map(|(_, d)| d.pos.line);
        assert_eq!(lines.collect::<Vec<_>>(), [4]);
    }

    #[test]
    fn base_counts_a_module_with_empty_depends_among_its_dependents() {
        // In 18.0 `aaa` does not reach `base`, yet Odoo loads `base` alone first, so `aaa`'s import
        // runs once `base` has loaded.
        let python = |rel: &str, source: &str| crate::project::SourceFile {
            path: std::path::PathBuf::new(),
            rel: rel.to_owned(),
            rank: None,
            demo: false,
            facts: analyze(source, Series::parse("18.0")),
            suppressions: Default::default(),
            mentions: Default::default(),
        };
        let mut modules = vec![
            crate::project::module("base", "{}"),
            crate::project::module("aaa", "{'version': '18.0.1.0.0'}"),
        ];
        modules[0].python.push(python("__init__.py", ""));
        modules[0].python.push(python(
            "models/thing.py",
            "class T(models.Model):\n    _name = 'x.thing'\n",
        ));
        modules[1]
            .python
            .push(python("__init__.py", "from odoo.addons.base.models import thing\n"));
        let index = Index::build(&modules, None);
        let reach = Reach::of(&index, index.by_name["base"]);
        assert_eq!(reach.dependents.keys().copied().collect::<Vec<_>>(), ["aaa"]);
        assert!(reach.dependent_only("models/thing.py"));
    }

    #[test]
    fn a_private_env_shortcut_is_reported_only_on_an_imported_base_the_index_reads_as_a_model() {
        let python = |rel: &str, source: &str| crate::project::SourceFile {
            path: std::path::PathBuf::new(),
            rel: rel.to_owned(),
            rank: None,
            demo: false,
            facts: analyze(source, Series::parse("19.0")),
            suppressions: Default::default(),
            mentions: Default::default(),
        };
        let a = "from odoo import models\n\n\nclass A(models.Model):\n    _name = 'm1.a'\n\n\nclass Plain:\n    pass\n\n\nclass Named:\n    _name = 'm1.named'\n";
        let fixed = |b: &str| {
            let mut modules = vec![crate::project::module("m1", "{'version': '19.0.1.0.0'}")];
            modules[0].python.push(python("models/a.py", a));
            modules[0].python.push(python("models/b.py", b));
            let index = Index::build(&modules, None);
            let diags = check_module(&index, 0, Series::parse("19.0"));
            let od109 = diags.into_iter().filter(|(_, d)| d.code == "OD109");
            od109.map(|(_, d)| d.fix.is_some()).collect::<Vec<_>>()
        };
        let heir = |import: &str, base: &str| {
            format!("{import}\n\n\nclass B({base}):\n    def f(self):\n        return self._uid\n")
        };
        assert_eq!(fixed(&heir("from .a import A", "A")), [true]);
        assert_eq!(fixed(&heir("from odoo.addons.m1.models import a", "a.A")), [true]);
        assert!(fixed(&heir("from .a import Plain", "Plain")).is_empty());
        assert!(fixed(&heir("from .a import Named", "Named")).is_empty());
        assert!(fixed(&heir("from odoo.addons.other.models.a import A", "A")).is_empty());
    }

    #[test]
    fn a_clear_odoo_may_load_before_an_add_keeps_the_joined_value_unknown() {
        let extension = |id: &str, spec: &str| {
            format!(
                r#"<odoo><record{id} model="ir.ui.view">
                    <field name="model">m.job</field><field name="inherit_id" ref="m.job"/>
                    <field name="arch" type="xml"><field name="note" position="attributes">
                        <attribute name="invisible"{spec}/>
                    </field></field>
                </record></odoo>"#
            )
        };
        let file = |rel: &str, rank: Option<usize>, xml: &str| crate::project::SourceFile {
            path: std::path::PathBuf::new(),
            rel: rel.to_owned(),
            rank,
            demo: false,
            facts: crate::xml::analyze(xml, Series::parse("17.0")),
            suppressions: Default::default(),
            mentions: Default::default(),
        };
        let manifest = |depends: &str| format!("{{'version': '17.0.1.0.0', 'depends': [{depends}]}}");
        let root = r#"<odoo><record id="job" model="ir.ui.view">
            <field name="model">m.job</field>
            <field name="arch" type="xml"><form><field name="note" invisible="note"/></form></field>
        </record></odoo>"#;
        let job = "class J(models.Model):\n    _name = 'm.job'\n    note = fields.Char()\n";
        // What `use` reports on an add, in a record with the `id` attribute given, that parses
        // alone but not joined. The clear is in the file `cleared` of `use`, or of `cut` when none.
        // The last argument holds the manifests of `cut` and of `bridge`, which has no file.
        let found_in = |id: &str, depends: &str, cleared: Option<(&str, Option<usize>)>, [cut, bridge]: [&str; 2]| {
            let mut modules = vec![
                crate::project::module("base", &manifest("")),
                crate::project::module("m", &manifest("'base'")),
                crate::project::module("use", &manifest(depends)),
                crate::project::module("cut", cut),
                crate::project::module("bridge", bridge),
            ];
            for (mi, class) in ["class B(models.Model):\n    _name = 'base'\n", job]
                .into_iter()
                .enumerate()
            {
                modules[mi].python.push(crate::project::SourceFile {
                    path: std::path::PathBuf::new(),
                    rel: "models/models.py".to_owned(),
                    rank: None,
                    demo: false,
                    facts: analyze(
                        &format!("from odoo import fields, models\n\n{class}"),
                        Series::parse("17.0"),
                    ),
                    suppressions: Default::default(),
                    mentions: Default::default(),
                });
            }
            modules[1].data.push(file("views/job.xml", Some(0), root));
            let add = extension(id, r#" add="note" separator=" not ""#);
            modules[2].data.push(file("views/add.xml", Some(0), &add));
            let (to, rel, rank) = cleared.map_or((3, "views/cut.xml", Some(0)), |(rel, rank)| (2, rel, rank));
            modules[to].data.push(file(rel, rank, &extension(r#" id="clear""#, "")));
            let index = Index::build(&modules, None);
            let diags = check_module(&index, 2, Series::parse("17.0"));
            diags.iter().filter(|(_, d)| d.code == "OD315").count()
        };
        let named = r#" id="add""#;
        let plain = manifest("'m'");
        let found = |depends: &str, cleared| found_in(named, depends, cleared, [&plain, &plain]);
        let later = Some(("views/cut.xml", Some(1)));
        assert_eq!(found("'m'", later), 1);
        assert_eq!(found("'m'", Some(("data/template/cut.xml", None))), 0);
        // The place of a record with no id is unknown.
        assert_eq!(found_in("", "'m'", later, [&plain, &plain]), 0);
        assert_eq!(found("'m'", None), 1);
        assert_eq!(found("'m', 'ghost'", None), 0);
        // A clear in a module that installs along on some databases only counts: one for a country,
        // and one with a dependency the index lacks, its only trigger or not. One that depends on
        // `use` loads after it. The series is the first where `countries` gates an install.
        let triggered = |depends: &str, keys: &str| {
            format!("{{'version': 'saas~17.1.1.0.0', 'depends': [{depends}], 'auto_install': {keys}}}")
        };
        let auto = |depends: &str, keys: &str| found_in(named, "'m'", None, [&triggered(depends, keys), &plain]);
        assert_eq!(auto("'m'", "True, 'countries': ['be']"), 0);
        assert_eq!(auto("'m', 'ghost'", "['m']"), 0);
        assert_eq!(auto("'m', 'ghost'", "True"), 0);
        assert_eq!(auto("'m', 'ghost'", "['ghost']"), 0);
        assert_eq!(auto("'use'", "True"), 1);
        assert_eq!(auto("'use', 'ghost'", "['ghost']"), 1);
        // An indexed trigger holds only once something installs it, as `bridge` may be here.
        let bridged = triggered("'m', 'bridge'", "['bridge']");
        assert_eq!(auto("'m', 'bridge', 'ghost'", "['bridge', 'ghost']"), 1);
        assert_eq!(
            found_in(named, "'m'", None, [&bridged, &triggered("'ghost'", "True")]),
            0
        );
    }

    #[test]
    fn a_class_of_base_out_of_scope_is_no_read_parent_of_a_view_model() {
        let manifest = |depends: &str| format!("{{'version': '18.0.1.0', 'depends': [{depends}]}}");
        let python = |source: &str| crate::project::SourceFile {
            path: std::path::PathBuf::new(),
            rel: String::new(),
            rank: None,
            demo: false,
            facts: analyze(source, Series::parse("18.0")),
            suppressions: Default::default(),
            mentions: Default::default(),
        };
        let report = "class R(models.Model):\n    _name = 'report.x'\n    _auto = False\n    label = fields.Char()\n";
        let maker = "class Base(models.AbstractModel):\n    _inherit = 'base'\n\n    def init(self):\n        pass\n";
        let od226 = |heir: &str| {
            let mut modules = vec![
                crate::project::module("base", &manifest("")),
                crate::project::module("main", &manifest("'base'")),
                crate::project::module("heir", &manifest("'main'")),
            ];
            modules[0]
                .python
                .push(python("class B(models.Model):\n    _name = 'base'\n"));
            modules[1].python.push(python(report));
            modules[2].python.push(python(&format!("{maker}\n{heir}")));
            let index = Index::build(&modules, None);
            let diags = check_module(&index, 1, Series::parse("18.0"));
            diags.iter().filter(|(_, d)| d.code == "OD226").count()
        };
        assert_eq!(od226(""), 1);
        assert_eq!(od226("class ReportX(Base):\n    _inherit = 'report.x'\n"), 0);
    }

    #[test]
    fn a_model_only_a_dependent_introduces_takes_the_gates_of_an_unknown_model() {
        let manifest = |depends: &str| format!("{{'version': '18.0.1.0', 'depends': [{depends}]}}");
        let python = |source: &str| crate::project::SourceFile {
            path: std::path::PathBuf::new(),
            rel: "models/main.py".to_owned(),
            rank: None,
            demo: false,
            facts: analyze(source, Series::parse("18.0")),
            suppressions: Default::default(),
            mentions: Default::default(),
        };
        let data = |rank: usize, facts: crate::facts::DataFacts| crate::project::SourceFile {
            path: std::path::PathBuf::new(),
            rel: format!("data/{rank}.xml"),
            rank: Some(rank),
            demo: false,
            facts,
            suppressions: Default::default(),
            mentions: Default::default(),
        };
        let wiring = "class W(models.AbstractModel):\n    _name = 'w.wiring'\n    socket_id = fields.Many2one('dependent.socket')\n";
        let record = r#"<odoo><record id="spare" model="dependent.socket"/></odoo>"#;
        // `builder` may build any `dependent.` model and loads before `main`, so the model a
        // dependent introduces may exist when `main` runs.
        let findings = |builds: bool, dynamic: bool, lost: bool| {
            let mut modules = vec![
                crate::project::module("base", &manifest("")),
                crate::project::module("builder", &manifest("'base'")),
                crate::project::module("main", &manifest("'builder'")),
                crate::project::module("heir", &manifest("'main'")),
            ];
            if builds {
                modules[1].python.push(python(
                    "class B(models.AbstractModel):\n    _name = 'dependent.%s' % KIND\n",
                ));
            }
            modules[2].python.push(python(wiring));
            if dynamic {
                modules[2]
                    .python
                    .push(python("class D(models.Model):\n    _name = 'other.%s' % KIND\n"));
            }
            let facts = crate::xml::analyze(record, Series::parse("18.0"));
            modules[2].data.push(data(0, facts));
            if lost {
                let unreadable = crate::facts::DataFacts {
                    unreadable: true,
                    ..Default::default()
                };
                modules[2].data.push(data(1, unreadable));
            }
            modules[3]
                .python
                .push(python("class S(models.Model):\n    _name = 'dependent.socket'\n"));
            let index = Index::build(&modules, None);
            let diags = check_module(&index, 2, Series::parse("18.0"));
            let codes = diags.iter().map(|(_, d)| (d.code, d.pos.line));
            codes
                .filter(|(code, _)| code.starts_with("OD20") && *code < "OD203")
                .collect::<Vec<_>>()
        };
        assert_eq!(findings(false, false, false), [("OD201", 3), ("OD201", 1)]);
        assert_eq!(findings(true, false, false), []);
        assert_eq!(findings(false, true, false), []);
        assert_eq!(findings(false, false, true), [("OD201", 3)]);
    }

    /// The lines of the OD210 findings of `main`, whose model `t.a` holds `fields`, each a Many2one
    /// with a string domain naming `late_stamp` for `DOMAIN`, which `late` adds as it installs and
    /// loads after `main`. Each file is a data file of `main`, by its path and its records: one
    /// under `demo/` loads as demo data, and one under `unloaded/` does not load.
    fn edited_domain_lines(series: &str, fields: &[&str], files: &[(&str, &str)]) -> Vec<u32> {
        let python = |source: String| crate::project::SourceFile {
            path: std::path::PathBuf::new(),
            rel: "models/main.py".to_owned(),
            rank: None,
            demo: false,
            facts: analyze(&source, Series::parse(series)),
            suppressions: Default::default(),
            mentions: Default::default(),
        };
        let mut modules = vec![
            crate::project::module("base", "{}"),
            crate::project::module("main", "{'depends': ['base']}"),
            crate::project::module("late", "{'depends': ['main'], 'auto_install': True}"),
        ];
        let domain = r#"'t.a', domain="[('late_stamp', '=', 1)]""#;
        let lines: String = fields
            .iter()
            .map(|f| format!("    {}\n", f.replace("DOMAIN", domain)))
            .collect();
        let main = format!("class A(models.Model):\n    _name = 't.a'\n{lines}");
        modules[1].python.push(python(main));
        for (rel, source) in files {
            modules[1].data.push(crate::project::SourceFile {
                path: std::path::PathBuf::new(),
                rel: (*rel).to_owned(),
                rank: (!rel.starts_with("unloaded/")).then_some(0),
                demo: rel.starts_with("demo/"),
                facts: crate::xml::analyze(&format!("<odoo>{source}</odoo>"), Series::parse(series)),
                suppressions: Default::default(),
                mentions: Default::default(),
            });
        }
        let late = "class A(models.Model):\n    _inherit = 't.a'\n    late_stamp = fields.Char()\n";
        modules[2].python.push(python(late.to_owned()));
        let index = Index::build(&modules, Series::parse(series));
        let diags = check_module(&index, 1, Series::parse(series));
        let found = diags.iter().filter(|(_, d)| d.code == "OD210");
        found.map(|(_, d)| d.pos.line).collect()
    }

    /// A view record `id` of `t.a`, with `inherit` when it extends another of `main`.
    fn t_view(id: &str, inherit: Option<&str>, arch: &str) -> String {
        let parent = inherit.map(|p| format!(r#"<field name="inherit_id" ref="{p}"/>"#));
        let parent = parent.unwrap_or_default();
        format!(
            r#"<record id="{id}" model="ir.ui.view"><field name="model">t.a</field>{parent}<field name="arch" type="xml">{arch}</field></record>"#
        )
    }

    #[test]
    fn a_string_domain_loads_with_the_module_where_a_view_edits_the_field() {
        let fields = [
            "plain_id = fields.Many2one(DOMAIN)",
            "locked_id = fields.Many2one(DOMAIN, readonly=True)",
            "related_id = fields.Many2one(DOMAIN, related='plain_id')",
            "unlocked_id = fields.Many2one(DOMAIN, related='plain_id', readonly=False)",
            "computed_id = fields.Many2one(DOMAIN, compute='_c')",
            "inverse_id = fields.Many2one(DOMAIN, compute='_c', inverse='_i')",
            "unknown_id = fields.Many2one(DOMAIN, readonly=LOCKED)",
        ];
        let names = [
            "plain_id",
            "locked_id",
            "related_id",
            "unlocked_id",
            "computed_id",
            "inverse_id",
            "unknown_id",
        ];
        let all: String = names.iter().map(|n| format!(r#"<field name="{n}"/>"#)).collect();
        let form = t_view("form", None, &format!("<form>{all}</form>"));
        let views = [("views.xml", form.as_str())];
        assert_eq!(edited_domain_lines("18.0", &fields, &views), [3, 6, 8]);
        assert_eq!(edited_domain_lines("saas~13.1", &fields, &views), [3, 6, 8]);
        assert!(edited_domain_lines("13.0", &fields, &views).is_empty());
    }

    #[test]
    fn a_string_domain_waits_for_the_install_where_no_view_of_the_data_edits_the_field() {
        let fields = ["plain_id = fields.Many2one(DOMAIN)", "peer = fields.Char()"];
        let found = |rel: &str, records: &str| edited_domain_lines("18.0", &fields, &[(rel, records)]);
        let shown = |arch: &str| t_view("v", None, arch);
        let form = shown(r#"<form><field name="plain_id"/></form>"#);
        assert_eq!(found("views.xml", &form), [3]);
        assert!(found("demo/views.xml", &form).is_empty());
        let typed = |kind: &str| form.replace("</record>", &format!(r#"<field name="type">{kind}</field></record>"#));
        assert!(found("unloaded/views.xml", &typed("form")).is_empty());
        assert!(found("views.xml", &typed("qweb")).is_empty());
        let editable = shown(r#"<list editable="bottom"><field name="plain_id"/></list>"#);
        assert_eq!(found("views.xml", &editable), [3]);
        for arch in [
            r#"<list><field name="plain_id"/></list>"#,
            r#"<kanban><field name="plain_id"/></kanban>"#,
            r#"<form><field name="plain_id" readonly="1"/></form>"#,
            r#"<form><field name="peer"><list editable="bottom"><field name="plain_id"/></list></field></form>"#,
        ] {
            assert!(found("views.xml", &shown(arch)).is_empty(), "{arch}");
        }
        // A spec places the field in a form, but a list it extends may not be editable.
        let after = r#"<field name="peer" position="after"><field name="plain_id"/></field>"#;
        let in_form = t_view("form", None, r#"<form><field name="peer"/></form>"#);
        assert_eq!(
            found("views.xml", &(in_form + &t_view("ext", Some("form"), after))),
            [3]
        );
        let in_list = t_view("list", None, r#"<list editable="top"><field name="peer"/></list>"#);
        assert!(found("views.xml", &(in_list + &t_view("ext", Some("list"), after))).is_empty());
    }

    #[test]
    fn a_name_only_an_always_installed_dependent_builds_is_unknown() {
        let manifest = |depends: &str| format!("{{'auto_install': True, 'depends': [{depends}]}}");
        let python = |source: &str| crate::project::SourceFile {
            path: std::path::PathBuf::new(),
            rel: "models/main.py".to_owned(),
            rank: None,
            demo: false,
            facts: analyze(source, Series::parse("18.0")),
            suppressions: Default::default(),
            mentions: Default::default(),
        };
        let mut modules = vec![
            crate::project::module("base", &manifest("")),
            crate::project::module("main", &manifest("'base'")),
            crate::project::module("heir", &manifest("'main'")),
        ];
        let wiring = "class W(models.AbstractModel):\n    _name = 'w.wiring'\n    socket_id = fields.Many2one('dependent.socket')\n";
        modules[1].python.push(python(wiring));
        // `heir` is in scope as always installed, but it loads after `main`, so what it builds does
        // not exist yet when `main` sets up its fields.
        let builder = "class B(models.AbstractModel):\n    _name = 'dependent.%s' % KIND\n";
        modules[2].python.push(python(builder));
        let index = Index::build(&modules, Series::parse("18.0"));
        let diags = check_module(&index, 1, Series::parse("18.0"));
        let codes = diags.iter().map(|(_, d)| (d.code, d.pos.line));
        assert_eq!(
            codes.filter(|(code, _)| *code == "OD201").collect::<Vec<_>>(),
            [("OD201", 3)]
        );
    }

    #[test]
    fn a_name_only_an_always_installed_module_builds_is_unknown_in_base() {
        let python = |source: &str| crate::project::SourceFile {
            path: std::path::PathBuf::new(),
            rel: "models/main.py".to_owned(),
            rank: None,
            demo: false,
            facts: analyze(source, Series::parse("18.0")),
            suppressions: Default::default(),
            mentions: Default::default(),
        };
        // Below saas~18.2 `all` does not reach `base`, but Odoo still loads `base` alone first, so
        // what `all` builds does not exist yet when `base` sets up its fields.
        let mut modules = vec![
            crate::project::module("base", "{'version': '18.0.1.0'}"),
            crate::project::module("all", "{'version': '18.0.1.0', 'auto_install': True}"),
        ];
        let wiring = "class W(models.AbstractModel):\n    _name = 'w.wiring'\n    socket_id = fields.Many2one('dependent.socket')\n";
        modules[0].python.push(python(wiring));
        let builder = "class B(models.AbstractModel):\n    _name = 'dependent.%s' % KIND\n";
        modules[1].python.push(python(builder));
        let index = Index::build(&modules, Series::parse("18.0"));
        assert!(index.scope(0).sees(1));
        let diags = check_module(&index, 0, Series::parse("18.0"));
        let codes = diags.iter().map(|(_, d)| (d.code, d.pos.line));
        assert_eq!(
            codes.filter(|(code, _)| *code == "OD201").collect::<Vec<_>>(),
            [("OD201", 3)]
        );
    }

    /// The OD203 lines of `main`, whose `x_note` only `base` may build, with `mail` indexed beside it
    /// as `mail` holds, or without it.
    fn custom_model_paths(mail: Option<&str>) -> Vec<u32> {
        let python = |source: &str| crate::project::SourceFile {
            path: std::path::PathBuf::new(),
            rel: "models/main.py".to_owned(),
            rank: None,
            demo: false,
            facts: analyze(source, Series::parse("18.0")),
            suppressions: Default::default(),
            mentions: Default::default(),
        };
        let mut modules = vec![
            crate::project::module("base", "{}"),
            crate::project::module("main", "{'depends': ['base']}"),
            crate::project::module("side", "{'depends': ['base']}"),
        ];
        let holder = "class H(models.Model):\n    _name = 'h.holder'\n    note_id = fields.Many2one('x_note')\n    \
                      label = fields.Char(related='note_id.x_label')\n    name = fields.Char(related='note_id.name')\n    \
                      emails = fields.Char(related='note_id.email_normalized')\n    \
                      stamp = fields.Char(related='note_id.side_stamp')\n";
        modules[1].python.push(python(holder));
        // `main` does not see `side`, so `x_note` may be the custom model `base` builds, and the
        // field `side` adds to every model is not one of the mail mixins'.
        modules[2].python.push(python(
            "class N(models.Model):\n    _name = 'x_note'\n    name = fields.Char()\n\n\n\
             class S(models.AbstractModel):\n    _inherit = 'base'\n    side_stamp = fields.Char()\n",
        ));
        if let Some(source) = mail {
            let mut module = crate::project::module("mail", "{'depends': ['base']}");
            module.python.push(python(source));
            modules.push(module);
        }
        let index = Index::build(&modules, Series::parse("18.0"));
        let diags = check_module(&index, 1, Series::parse("18.0"));
        diags
            .iter()
            .filter(|(_, d)| d.code == "OD203")
            .map(|(_, d)| d.pos.line)
            .collect()
    }

    #[test]
    fn a_custom_model_holds_custom_and_mail_mixin_fields() {
        let mail = |blacklist: &str| {
            format!(
                "class T(models.AbstractModel):\n    _name = 'mail.thread'\n    message_ids = fields.Char()\n\n\n\
                 class B({blacklist}):\n    _name = 'mail.thread.blacklist'\n    _inherit = ['mail.thread']\n    \
                 email_normalized = fields.Char()\n"
            )
        };
        // With `mail` indexed, `x_note` holds `x_label` and a field of a mail mixin, never `name` or
        // what another module adds to every model.
        assert_eq!(custom_model_paths(Some(&mail("models.AbstractModel"))), [5, 7]);
        // Without it, the database may still install `mail`, whose mixins the scan cannot read.
        assert_eq!(custom_model_paths(None), Vec::<u32>::new());
        // A mixin's parent or file the scan cannot read may add any field.
        let hidden = mail("models.AbstractModel, Layout");
        assert_eq!(custom_model_paths(Some(&hidden)), Vec::<u32>::new());
        let unread = format!("{}    size = (\n", mail("models.AbstractModel"));
        assert_eq!(custom_model_paths(Some(&unread)), Vec::<u32>::new());
    }

    #[test]
    fn an_asset_path_of_the_module_must_resolve_to_a_file_it_serves() {
        let mut module = crate::project::module("loan", r#"{"name": "x"}"#);
        module.static_assets = vec![
            "loan/static/src/js/a.js".to_owned(),
            "loan/static/lib/b.scss".to_owned(),
        ];
        module.outside_assets = vec!["loan/lib/b.js".to_owned()];
        let unmatched = |path: &str, static_only: bool| unmatched_asset(&module, path, static_only).is_some();
        for path in [
            "loan/static/src/**/*",
            "/loan/static/src/js/*.js",
            "loan/static/lib/b.scss",
            "loan/./static/src/js/a.js",
            "loan/static/src/js/../../src/js/a.js",
            "loan/static/fonts/c.woff2",
            "loan/static/src/js",
            "other/static/src/missing.js",
            "web/static/src/**/*",
            "loan/static/src/[js/*.js",
        ] {
            assert!(!unmatched(path, true), "{path}");
        }
        for path in [
            "loan/static/src/jss/**/*",
            "loan/static/src/js/*.css",
            "loan/static/src/js/missing.js",
            "loan/static/src/xml/missing.xml",
            "loan/views/assets.xml",
            "loan/**/*.js",
            "loan/static/../models/a.js",
        ] {
            assert!(unmatched(path, true), "{path}");
        }
        for path in ["loan/views/assets.xml", "loan/views/*.xml", "loan/../other/views/a.xml"] {
            assert!(unmatched(path, false), "{path}");
        }
        for path in [
            "loan/**/*.js",
            "loan/**/*.xml",
            "loan/*/src/a.xml",
            "loan/views/a.XML",
            "loan/lib/b.js",
            "/loan/lib/./b.js",
            "loan/lib/b.JS",
            "loan/../other/lib/a.js",
        ] {
            assert!(!unmatched(path, false), "{path}");
        }
        assert!(unmatched("loan/static/src/jss/**/*", false));
        assert!(unmatched("loan/views/a.js", false));
        assert!(unmatched("loan/lib/b.js", true));
    }

    #[test]
    fn assets_come_from_static_alone_from_saas_16_3_and_on_an_unknown_series() {
        let only = |series: &str| static_only(Series::parse(series));
        assert!(static_only(None));
        assert!(!only("saas~16.2"));
        assert!(only("saas~16.3") && only("20.0"));
    }

    #[test]
    fn calls_env_on_every_series_and_pool_while_the_registry_is_callable() {
        let callable = |name: &str, series: &str| callable_attr(name, Series::parse(series));
        assert!(callable_attr("env", None) && callable_attr("pool", None));
        assert!(callable("env", "9.0") && callable("env", "10.0") && callable("env", "20.0"));
        assert!(callable("pool", "9.0") && callable("pool", "10.0") && callable("pool", "saas~18.4"));
        assert!(!callable("pool", "19.0") && !callable("pool", "saas~19.1") && !callable("pool", "20.0"));
        assert!(!callable_attr("ids", None) && !callable_attr("_cr", None));
        assert!(!callable("ids", "18.0") && !callable("_cr", "18.0"));
    }

    #[test]
    fn an_import_misses_a_page_that_loads_the_importer_but_not_the_target() {
        let backend = ["web.assets_backend", "web.assets_web"];
        assert_eq!(
            page_miss(&backend, &["web.assets_frontend"]),
            Some("web.assets_backend")
        );
        assert_eq!(page_miss(&backend, &["web.assets_web"]), None);
        assert_eq!(page_miss(&backend, &[]), None);
        assert_eq!(page_miss(&["shop.lazy"], &["web.assets_frontend"]), None);
        let lazy = ["web.assets_frontend_lazy"];
        assert_eq!(page_miss(&lazy, &["web.assets_frontend_minimal"]), None);
        let both = ["web.assets_backend", "web.assets_frontend"];
        assert_eq!(page_miss(&both, &["web.assets_backend"]), Some("web.assets_frontend"));
    }

    #[test]
    fn a_minimal_frontend_script_runs_before_the_lazy_bundle_loads() {
        let minimal = Some("web.assets_frontend_minimal");
        let front_minimal = ["web.assets_frontend", "web.assets_frontend_minimal"];
        let front_lazy = ["web.assets_frontend", "web.assets_frontend_lazy"];
        assert_eq!(page_miss(&front_minimal, &front_lazy), minimal);
        assert_eq!(
            page_miss(&["web.assets_frontend_minimal"], &["web.assets_frontend_lazy"]),
            minimal
        );
        // A module's minimal file that the lazy bundle keeps still runs with the minimal bundle.
        let kept = [
            "web.assets_frontend",
            "web.assets_frontend_lazy",
            "web.assets_frontend_minimal",
        ];
        assert_eq!(page_miss(&kept, &front_lazy), minimal);
        assert_eq!(page_miss(&front_minimal, &front_minimal), None);
        assert_eq!(page_miss(&front_lazy, &front_minimal), None);
        assert_eq!(page_miss(&front_minimal, &[]), None);
    }

    #[test]
    fn a_hoot_mock_adds_its_names_from_the_series_that_mocks_the_module() {
        let adds = |series: &str, from: &str, specifier: &str, name: &str| {
            let name = JsName {
                specifier: specifier.to_owned(),
                name: Spanned {
                    value: name.to_owned(),
                    pos: Pos { line: 1, col: 1 },
                },
                local: None,
            };
            hoot_adds(Series::parse(series), from, &name)
        };
        let test = "sale/static/tests/order.test.js";
        assert!(adds("18.0", test, "@web/core/utils/functions", "clearMemoizeCaches"));
        assert!(!adds("18.0", test, "@web/core/utils/functions", "debounceGone"));
        assert!(!adds("18.0", test, "@web/core/user", "clearMemoizeCaches"));
        assert!(!adds("18.0", test, "@web/core/utils/indexed_db", "_OriginalIndexedDB"));
        assert!(adds(
            "saas~18.3",
            test,
            "@web/core/utils/indexed_db",
            "_OriginalIndexedDB"
        ));
        // Hoot mocks the module by its name, which a relative specifier resolves to.
        let web = "web/static/tests/helpers.js";
        assert!(adds("18.0", web, "../src/core/utils/functions", "clearMemoizeCaches"));
    }

    #[test]
    fn a_bundle_list_names_three_then_counts_the_rest() {
        assert_eq!(bundle_list(&["a"]), "a");
        assert_eq!(bundle_list(&["a", "b", "c"]), "a, b and c");
        assert_eq!(bundle_list(&["a", "b", "c", "d", "e"]), "a, b, c and 2 more");
    }

    #[test]
    fn every_series_exports_a_message_with_a_letter_and_two_word_characters() {
        for text in ["Ok", "é1", "a_", "Total: %s"] {
            assert!(exported_text(text), "{text}");
        }
        for text in ["%s", "12", "m", "a %", "..."] {
            assert!(!exported_text(text), "{text}");
        }
    }

    /// OD231 in the scan of `module` over `files`, as module, class, method and message. The index
    /// holds no module, so no route of one module outranks one of another.
    fn shadows(files: &[(&str, &str)], module: &str) -> Vec<(String, String, String, String)> {
        let facts: Vec<_> = files.iter().map(|(_, src)| analyze(src, None)).collect();
        let table = Table::of(files.iter().zip(&facts).map(|((addon, _), f)| (*addon, "main.py", f)));
        let classes: Vec<_> = files.iter().flat_map(|(addon, _)| table.module(addon)).collect();
        let index = Index::build(&[], None);
        let found = Paths::of(table.endpoints(&classes)).shadowed(&index, module);
        let summary = |(o, message): (Origin, String)| {
            (
                o.at.addon.to_owned(),
                o.at.class.name.clone(),
                o.route.method.clone(),
                message,
            )
        };
        found.into_iter().map(summary).collect()
    }

    const POST_ROUTE: &str = "from odoo import http\n\nclass Routes(http.Controller):\n    @http.route('/w', methods=['POST'])\n    def x(self):\n        pass\n";
    const GET_ROUTE: &str = "from odoo import http\n\nclass Other(http.Controller):\n    @http.route('/w', methods=['GET'])\n    def y(self):\n        pass\n";

    /// A module whose class `class` overrides `base` of `module` to give `methods` on `x`.
    fn widening(module: &str, base: &str, class: &str, methods: &str) -> String {
        format!(
            "from odoo import http\nfrom odoo.addons.{module}.main import {base}\n\nclass {class}({base}):\n    @http.route(methods={methods})\n    def x(self):\n        pass\n"
        )
    }

    #[test]
    fn a_widening_and_a_new_route_on_its_path_clash_once_at_the_later() {
        let widen = "\nclass R(Routes):\n    @http.route(methods=['GET', 'POST'])\n    def x(self):\n        pass\n";
        let other = GET_ROUTE.trim_start_matches("from odoo import http\n");
        let at = |src: String| -> Vec<_> {
            let found = shadows(&[("m", &src)], "m");
            found.into_iter().map(|(_, class, method, _)| (class, method)).collect()
        };
        let pair = |class: &str, method: &str| vec![(class.to_owned(), method.to_owned())];
        assert_eq!(at(format!("{POST_ROUTE}{other}{widen}")), pair("R", "x"));
        let found = shadows(&[("m", &format!("{POST_ROUTE}{widen}{other}"))], "m");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].1.as_str(), found[0].2.as_str()), ("Other", "y"));
        // The rival takes GET through R's override alone, so the message names it.
        assert!(found[0].3.contains("routed by R.x in module m"), "{}", found[0].3);
    }

    #[test]
    fn a_chain_of_widenings_is_reported_at_the_one_that_reaches_the_rival() {
        let b = widening("a", "Routes", "R", "['GET', 'POST']");
        let c = widening("b", "R", "S", "['GET', 'POST', 'PUT']");
        let a = format!(
            "{POST_ROUTE}\n{}",
            GET_ROUTE.trim_start_matches("from odoo import http\n")
        );
        let found = shadows(&[("a", &a), ("b", &b)], "b");
        let at: Vec<_> = found
            .iter()
            .map(|(module, class, method, _)| (module.as_str(), class.as_str(), method.as_str()))
            .collect();
        assert_eq!(at, [("b", "R", "x")]);
        // The methods before S's override already reach GET.
        let all = [("a", a.as_str()), ("b", &b), ("c", &c)];
        assert_eq!(shadows(&all, "c"), []);
    }

    /// A class `class` that overrides `base` to give GET and POST on `method`.
    fn widen_class(class: &str, base: &str, method: &str) -> String {
        format!(
            "\nclass {class}({base}):\n    @http.route(methods=['GET', 'POST'])\n    def {method}(self):\n        pass\n"
        )
    }

    /// The routes of `module` that report OD231 in the scan of `files`, as class and method.
    fn reported(files: &[(&str, &str)], module: &str) -> Vec<(String, String)> {
        let found = shadows(files, module);
        found.into_iter().map(|(_, class, method, _)| (class, method)).collect()
    }

    #[test]
    fn two_widenings_of_one_module_that_clash_with_each_other_report_once_at_the_later() {
        let a = format!(
            "{POST_ROUTE}\n{}",
            GET_ROUTE.trim_start_matches("from odoo import http\n")
        );
        let head = "from odoo import http\nfrom odoo.addons.a.main import Other, Routes\n";
        let (r, o) = (widen_class("R", "Routes", "x"), widen_class("O", "Other", "y"));
        let found = shadows(&[("a", &a), ("b", &format!("{head}{r}{o}"))], "b");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].1.as_str(), found[0].2.as_str()), ("O", "y"));
        assert!(found[0].3.contains("routed by R.x in module b"), "{}", found[0].3);
        let found = reported(&[("a", &a), ("b", &format!("{head}{o}{r}"))], "b");
        assert_eq!(found, [("R".to_owned(), "x".to_owned())]);
        // Either override alone widens into the other endpoint as module a left it.
        let found = reported(&[("a", &a), ("b", &format!("{head}{r}"))], "b");
        assert_eq!(found, [("R".to_owned(), "x".to_owned())]);
        let found = reported(&[("a", &a), ("b", &format!("{head}{o}"))], "b");
        assert_eq!(found, [("O".to_owned(), "y".to_owned())]);
    }

    #[test]
    fn a_widening_reads_the_other_endpoint_as_its_module_found_it() {
        let a = format!(
            "{POST_ROUTE}\n{}",
            GET_ROUTE.trim_start_matches("from odoo import http\n")
        );
        let head = "from odoo import http\nfrom odoo.addons.a.main import Other, Routes\n";
        let narrow = "\nclass O2(O1):\n    @http.route(methods=['GET'])\n    def y(self):\n        pass\n";
        let (o1, r) = (widen_class("O1", "Other", "y"), widen_class("R", "Routes", "x"));
        let found = reported(&[("a", &a), ("b", &format!("{head}{o1}{narrow}{r}"))], "b");
        assert_eq!(found, [("R".to_owned(), "x".to_owned())]);
    }

    #[test]
    fn a_widening_over_one_of_its_own_module_brings_the_clash_in() {
        let a = format!(
            "{POST_ROUTE}\n{}",
            GET_ROUTE.trim_start_matches("from odoo import http\n")
        );
        let head = "from odoo import http\nfrom odoo.addons.a.main import Routes\n";
        let more = "\nclass R2(R1):\n    @http.route(methods=['GET', 'POST', 'PUT'])\n    def x(self):\n        pass\n";
        let b = format!("{head}{}{more}", widen_class("R1", "Routes", "x"));
        assert_eq!(
            reported(&[("a", &a), ("b", &b)], "b"),
            [("R2".to_owned(), "x".to_owned())]
        );
    }

    #[test]
    fn a_module_below_a_widening_does_not_report_the_clash_it_brought_in_again() {
        let a = format!(
            "{POST_ROUTE}\n{}",
            GET_ROUTE.trim_start_matches("from odoo import http\n")
        );
        let e = format!(
            "from odoo import http\nfrom odoo.addons.a.main import Other\n{}",
            widen_class("O", "Other", "y")
        );
        let d = widening("a", "Routes", "R", "['GET', 'POST']");
        let found = reported(&[("a", &a), ("e", &e)], "e");
        assert_eq!(found, [("O".to_owned(), "y".to_owned())]);
        assert_eq!(shadows(&[("a", &a), ("e", &e), ("d", &d)], "d"), []);
    }

    #[test]
    fn a_route_on_a_widened_path_names_the_override_that_widened_it() {
        let b = widening("a", "Routes", "R", "['GET', 'POST']");
        let found = shadows(&[("a", POST_ROUTE), ("b", &b), ("d", GET_ROUTE)], "d");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].1.as_str(), found[0].2.as_str()), ("Other", "y"));
        let message = "path '/w' is also routed by R.x in module b, so one of the two hides the other";
        assert_eq!(found[0].3, message);
    }

    /// OD219 in the scan of `m` on `series` over the model files `files`, as line, column and
    /// message, beside a `mail` whose `mail.thread` accepts `tracking`.
    fn od219(series: &str, files: &[&str]) -> Vec<(u32, u32, String)> {
        let series = Series::parse(series);
        let python = |rel: String, source: &str| crate::project::SourceFile {
            path: std::path::PathBuf::new(),
            rel,
            rank: None,
            demo: false,
            facts: analyze(source, series),
            suppressions: Default::default(),
            mentions: Default::default(),
        };
        let mut modules = vec![
            crate::project::module("base", "{}"),
            crate::project::module("mail", "{'depends': ['base']}"),
            crate::project::module("m", "{'depends': ['mail']}"),
        ];
        let thread = "class Thread(models.AbstractModel):\n    _name = 'mail.thread'\n\n    \
                      def _valid_field_parameter(self, field, name):\n        return name == 'tracking'\n";
        modules[1]
            .python
            .push(python("models/mail_thread.py".to_owned(), thread));
        for (i, source) in files.iter().enumerate() {
            modules[2].python.push(python(format!("models/m{i}.py"), source));
        }
        let index = Index::build(&modules, series);
        let diags = check_module(&index, 2, series);
        let od219 = diags.into_iter().filter(|(_, d)| d.code == "OD219");
        od219.map(|(_, d)| (d.pos.line, d.pos.col, d.message)).collect()
    }

    const CRATE: &str = "class Crate(models.Model):\n    _name = 'm.crate'\n";

    #[test]
    fn track_visibility_without_mail_thread_is_reported_at_its_value() {
        let file = format!("{CRATE}    x = fields.Char(track_visibility='onchange')\n");
        let message = "'x' sets track_visibility, but m.crate does not inherit mail.thread, so Odoo ignores it and \
                       logs a warning; inherit mail.thread or remove track_visibility";
        assert_eq!(od219("18.0", &[&file]), [(3, 38, message.to_owned())]);
    }

    #[test]
    fn a_field_giving_both_tracking_keywords_is_reported_once_at_tracking() {
        let file = format!("{CRATE}    x = fields.Char(track_visibility='always', tracking=True)\n");
        let found = od219("18.0", &[&file]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].0, found[0].1), (3, 57));
        assert!(found[0].2.contains("sets tracking,"), "{found:?}");
    }

    #[test]
    fn track_visibility_then_tracking_in_one_module_is_reported_at_the_later() {
        let first = format!("{CRATE}    x = fields.Char(track_visibility='onchange')\n");
        let later = "class Again(models.Model):\n    _inherit = 'm.crate'\n    x = fields.Char(tracking=True)\n";
        let found = od219("18.0", &[&first, later]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].0, found[0].1), (3, 30));
        assert!(found[0].2.contains("sets tracking,"), "{found:?}");
    }

    #[test]
    fn track_visibility_on_a_mail_thread_model_is_silent() {
        let file = "class Crate(models.Model):\n    _name = 'm.crate'\n    _inherit = ['mail.thread']\n    \
                    x = fields.Char(track_visibility='onchange')\n";
        assert_eq!(od219("18.0", &[file]), []);
    }

    #[test]
    fn track_visibility_from_saas_18_1_is_told_to_become_tracking() {
        let file = format!("{CRATE}    x = fields.Char(track_visibility='onchange')\n");
        let message = "'x' sets track_visibility, but m.crate does not inherit mail.thread, so Odoo ignores it and \
                       logs a warning; inherit mail.thread and use tracking instead, or remove track_visibility";
        assert_eq!(od219("saas~18.1", &[&file]), [(3, 38, message.to_owned())]);
        assert_eq!(od219("20.0", &[&file]), [(3, 38, message.to_owned())]);
    }

    #[test]
    fn track_visibility_on_an_abstract_model_is_silent_until_saas_19_3() {
        let file = "class Mixin(models.AbstractModel):\n    _name = 'm.mixin'\n    \
                    x = fields.Char(track_visibility='onchange')\n";
        assert_eq!(od219("18.0", &[file]), []);
        assert_eq!(od219("saas~19.3", &[file]).len(), 1);
        assert_eq!(od219("20.0", &[file]).len(), 1);
    }
}
