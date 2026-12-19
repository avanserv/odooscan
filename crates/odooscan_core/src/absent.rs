//! What a module names that the scan does not hold. A rule that gives up on such a name finds
//! nothing, and may find something once the addons path has the module that holds it, so OD001 says
//! nothing of the suppressions it answers.

use std::borrow::Cow;
use std::path::Path;

use rustc_hash::FxHashSet;

use crate::checks::CUSTOM_MODEL_START;
use crate::facts::{
    ActionValue, DataFacts, GuardedRef, ImportFact, JsFacts, PyFacts, RawDiag, Receiver, RuleFact, ServerFact, Subject,
};
use crate::imports;
use crate::index::{Index, JsSpec, Scope, full_id, js_lookup, js_url};
use crate::project::{Loading, SourceFile, loading};

/// Rules whose finding says that a model, an XML id or a template is not where the code looks for
/// it. What hangs on that name, in any file of the module, then goes unchecked: the fields of the
/// model, or the views that extend the one missing.
const MISSING: &[&str] = &["OD201", "OD202", "OD301", "OD302", "OD605"];

/// The start of the names Odoo gives the libraries it ships, such as `@odoo/owl`, which no scan reads.
const LIBRARIES: &str = "@odoo/";

/// Where a module names what the scan does not hold.
#[derive(Default)]
pub(crate) struct Absent<'m> {
    /// A class, a data file or a script does, which may silence a rule in any file of the module.
    module: bool,
    /// The lines where nothing but the findings of the line hangs on the name.
    lines: FxHashSet<(&'m Path, u32)>,
}

impl<'m> Absent<'m> {
    /// What module `mi` names, given every finding of it, the suppressed ones included.
    pub fn of(index: &Index<'m>, mi: usize, found: &[(&'m Path, Cow<'_, RawDiag>)]) -> Self {
        let module = &index.modules[mi];
        let scope = index.scope(mi);
        let mut absent = Self::default();
        for (path, diag) in found.iter().filter(|(_, d)| MISSING.contains(&d.code)) {
            // `env.ref()` reads an id that nothing else of the module is checked against.
            let python_ref = path.extension().is_some_and(|e| e == "py") && diag.code.starts_with("OD3");
            absent.add(path, [diag.pos.line], !python_ref);
        }
        for file in &module.python {
            absent.refs(index, &scope, file);
            absent.models(index, &scope, file);
            absent.imports(index, file);
        }
        // A file no manifest lists names nothing Odoo loads.
        for file in module.data.iter().filter(|f| f.rank.is_some()) {
            absent.data_models(index, file);
            absent.named_records(index, mi, file);
        }
        let scripts = module.js.iter().enumerate();
        for (fi, file) in scripts.filter(|(fi, _)| index.js_loaded(mi, *fi)) {
            absent.script(index, &js_url(&module.name, &file.rel), file, index.js_test(mi, fi));
        }
        absent
    }

    /// Whether a rule that reads the index may miss a finding on `line` of `path`.
    pub fn hides(&self, path: &'m Path, line: u32) -> bool {
        self.module || self.lines.contains(&(path, line))
    }

    /// Records `lines` of `path`, or the module when the name matters in `all` its files.
    fn add(&mut self, path: &'m Path, lines: impl IntoIterator<Item = u32>, all: bool) {
        self.module |= all;
        self.lines.extend(lines.into_iter().map(|line| (path, line)));
    }

    /// The ids of a module that is not indexed, or behind a test that leaves unknown whether that
    /// module is there. A group of one outside `depends` counts too, as Odoo may install that module
    /// on its own, which puts it in scope.
    fn refs(&mut self, index: &Index<'m>, scope: &Scope, file: &'m SourceFile<PyFacts>) {
        let refs = file.facts.xml_refs.iter().chain(&file.facts.group_refs);
        let refs = refs.filter(|r| owner(index, &r.id).is_none());
        self.add(&file.path, refs.map(|r| r.pos.line), false);
        let untold = |r: &&GuardedRef| match owner(index, &r.xml_ref.id) {
            Some(mi) => !scope.sees(mi) && proves_unindexed(index, r),
            None => true,
        };
        let guarded = file.facts.guarded_refs.iter().filter(untold);
        self.add(&file.path, guarded.map(|r| r.xml_ref.pos.line), false);
    }

    /// The models a class extends, delegates to or points a field at, and the domains, calls and SQL
    /// columns of a model, that no indexed class introduces. OD201 and OD202 stay silent on a name
    /// the scope may build at runtime, and on a delegate. An SQL table may be one no model has.
    fn models(&mut self, index: &Index<'m>, scope: &Scope, file: &'m SourceFile<PyFacts>) {
        let facts = &file.facts;
        let mut named = facts.classes.iter().flat_map(|c| {
            let parents = c.inherit.iter().map(|p| &p.value);
            let delegates = c.inherits.iter().map(|(parent, _)| parent);
            let comodels = c.fields.iter().filter_map(|f| Some(&f.comodel.as_ref()?.value));
            parents.chain(delegates).chain(comodels)
        });
        self.module |= named.any(|model| model != "base" && unheld(index, model));
        let domains = facts.domains.iter().filter(|d| !index.has_introducer(&d.model));
        self.add(&file.path, domains.flat_map(|d| &d.fields).map(|f| f.pos.line), false);
        let calls = facts.flows.iter().flat_map(|f| &f.calls);
        let calls = calls.filter(|c| matches!(&c.receiver, Receiver::Model(m) if !index.has_introducer(m)));
        self.add(&file.path, calls.map(|c| c.pos.line), false);
        let modelled = |table: &str| index.table_models(table).iter().any(|m| index.introduced(m, scope));
        let columns = facts.sql_columns.iter().filter(|c| !modelled(&c.table));
        self.add(&file.path, columns.map(|c| c.pos.line), false);
    }

    /// The imports of a module that is not indexed. The classes of module code may inherit from what
    /// it binds, while those of a test or an upgrade script reach no other file.
    fn imports(&mut self, index: &Index<'m>, file: &'m SourceFile<PyFacts>) {
        let unindexed = |fact: &&ImportFact| {
            let mut addons = imports::imported_addons(&file.rel, fact).into_iter();
            addons.any(|addon| !index.by_name.contains_key(addon.as_str()))
        };
        let code = loading(&file.rel) == Loading::Module;
        let list = file.facts.imports.iter().flat_map(|i| &i.list);
        for fact in list.filter(unindexed) {
            let names = fact.names.iter().map(|n| n.pos.line);
            self.add(&file.path, names.chain([fact.pos.line]), code);
        }
    }

    /// The models no indexed class introduces that the views, records and window actions of a data
    /// file are of, where OD201 stays silent on a name the scope may build at runtime, and the methods
    /// a `<function>` calls on one, which no rule reports.
    fn data_models(&mut self, index: &Index<'m>, file: &'m SourceFile<DataFacts>) {
        let facts = &file.facts;
        let views = facts.views.iter().filter_map(|v| v.model.as_ref());
        let records = facts.records.iter().map(|r| &r.model);
        let actions = facts.actions.iter().filter_map(|a| match &a.model {
            ActionValue::Literal(model) => Some(model),
            ActionValue::Unset | ActionValue::Opaque => None,
        });
        let mut named = views.chain(records).chain(actions).map(|model| &model.value);
        self.module |= named.any(|model| unheld(index, model));
        let functions = facts.functions.iter();
        let functions = functions.filter(|call| !index.has_introducer(&call.model));
        self.add(&file.path, functions.map(|call| call.method.pos.line), false);
    }

    /// The record rules, server actions and access rows of module `mi` that take by name a model no
    /// indexed class introduces, and the rules and actions another module gives one out of the scan's
    /// sight, which no rule reports: the lines where a rule reads that model.
    fn named_records(&mut self, index: &Index<'m>, mi: usize, file: &'m SourceFile<DataFacts>) {
        let facts = &file.facts;
        for rule in facts.rules.iter().filter(|r| unnamed_rule(index, mi, r)) {
            let domain = match &rule.domain {
                ActionValue::Literal(text) => Some(text.pos.line),
                ActionValue::Unset | ActionValue::Opaque => None,
            };
            self.add(&file.path, domain.into_iter().chain([rule.pos.line]), false);
        }
        let servers = facts.servers.iter().filter(|s| unnamed_server(index, mi, s));
        let code = servers.flat_map(|s| s.calls.iter().map(|c| c.pos).chain(s.refused.iter().map(|r| r.pos)));
        self.add(&file.path, code.map(|pos| pos.line), false);
        let rows = facts.access.iter();
        let rows = rows.filter(|row| row.by_name && !index.has_introducer(&row.model));
        self.add(&file.path, rows.map(|row| row.pos.line), false);
    }

    /// The modules a script at the URL `from` imports or waits for that no indexed file registers,
    /// and its calls on a model no indexed class introduces. A `test` script's classes are checked
    /// nowhere.
    fn script(&mut self, index: &Index<'m>, from: &str, file: &'m SourceFile<JsFacts>, test: bool) {
        let facts = &file.facts;
        let unregistered = |name: &str| {
            !name.starts_with(LIBRARIES)
                && js_lookup(from, name).is_some()
                && matches!(index.js_resolve(from, name), JsSpec::Outside)
        };
        let deps = facts.defines.iter().flat_map(|d| &d.deps);
        let deps = deps.filter(|dep| !dep.value.starts_with('.'));
        for name in facts.specifiers.iter().chain(deps).filter(|s| unregistered(&s.value)) {
            let names = facts.names.iter().filter(|n| n.specifier == name.value);
            let lines = names.map(|n| n.name.pos.line).chain([name.pos.line]);
            self.add(&file.path, lines, !test);
        }
        let missing = |model: &str| !index.has_introducer(model);
        let calls = facts.orm_calls.iter();
        let calls = calls.filter(|c| c.model.as_ref().is_some_and(|m| missing(&m.value)));
        let names = calls.flat_map(|c| c.model.iter().chain(&c.method));
        self.add(&file.path, names.map(|name| name.pos.line), false);
    }
}

/// The indexed module the XML id `id` belongs to.
fn owner(index: &Index, id: &str) -> Option<usize> {
    index.by_name.get(id.split_once('.')?.0).copied()
}

/// Whether a module the scan does not hold may introduce `model`. `base` builds a custom one from a
/// record, whose name every rule takes as known (`BuiltModels::fit`).
fn unheld(index: &Index, model: &str) -> bool {
    !index.has_introducer(model) && !model.starts_with(CUSTOM_MODEL_START)
}

/// Whether `model`, given by name when `by_name`, is one no indexed class introduces.
fn unnamed(index: &Index, model: &ActionValue, by_name: bool) -> bool {
    by_name && matches!(model, ActionValue::Literal(m) if !index.has_introducer(&m.value))
}

/// Whether a write of the record of `rule`, a fact of module `mi`, gives it an `unnamed` model, or a
/// module that is not indexed may, as the record is its own.
fn unnamed_rule(index: &Index, mi: usize, rule: &RuleFact) -> bool {
    let id = rule.id.as_ref().map(|id| full_id(&index.modules[mi].name, id));
    let foreign = id.as_ref().is_some_and(|id| owner(index, id).is_none());
    let writes = id.and_then(|id| index.rule_writes.get(&id)).into_iter().flatten();
    let mut facts = writes.map(|w| w.fact).chain([rule]);
    foreign || facts.any(|r| unnamed(index, &r.model, r.by_name))
}

/// `unnamed_rule` for a server action, which may take the model of the action it is a child of.
fn unnamed_server(index: &Index, mi: usize, server: &ServerFact) -> bool {
    let mut seen = FxHashSet::default();
    let mut left = vec![(mi, server)];
    while let Some((mi, fact)) = left.pop() {
        if unnamed(index, &fact.model, fact.by_name) {
            return true;
        }
        let parent = match &fact.parent {
            ActionValue::Literal(parent) => Some(&parent.value),
            ActionValue::Unset | ActionValue::Opaque => None,
        };
        for id in fact.id.iter().chain(parent) {
            let id = full_id(&index.modules[mi].name, id);
            if owner(index, &id).is_none() {
                return true;
            }
            let writes = index.server_writes.get(&id).map_or(&[][..], Vec::as_slice);
            if seen.insert(id) {
                left.extend(writes.iter().map(|w| (w.module, w.fact)));
            }
        }
    }
    false
}

/// Whether a test in front of `guarded` names a module or a model the scan does not hold, or a
/// module whose own dependencies it does not all hold, on some way through it.
fn proves_unindexed(index: &Index, guarded: &GuardedRef) -> bool {
    let partial = |mi: usize| index.partial_scope(&index.scope(mi));
    let unindexed = |subject: &Subject| match subject {
        Subject::Module(name) => index.by_name.get(name.as_str()).is_none_or(|&mi| partial(mi)),
        Subject::Model(model) => {
            let introducers = index.classes(model).iter().filter(|(_, c)| c.new_model);
            !index.has_introducer(model) || introducers.map(|&(mi, _)| mi).any(partial)
        }
    };
    guarded.proven.iter().flatten().flatten().any(unindexed)
}
