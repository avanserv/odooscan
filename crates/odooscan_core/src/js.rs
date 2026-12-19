use std::ops::Range;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, ArrayExpressionElement, AssignmentExpression, AssignmentOperator, AssignmentTarget, BinaryExpression,
    BinaryOperator, BindingPattern, CallExpression, Class, ClassElement, ConditionalExpression, DebuggerStatement,
    Expression, Function, IfStatement, MemberExpression, ObjectExpression, ObjectProperty, ObjectPropertyKind, Program,
    Statement, StaticMemberExpression, StringLiteral, UnaryExpression, VariableDeclarator,
};
use oxc_ast_visit::Visit;
use oxc_ast_visit::walk::{
    walk_assignment_expression, walk_binary_expression, walk_call_expression, walk_class, walk_conditional_expression,
    walk_if_statement, walk_static_member_expression, walk_unary_expression, walk_variable_declarator,
};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};
use oxc_syntax::module_record::{ExportExportName, ExportImportName, ImportImportName, ModuleRecord};
use oxc_syntax::operator::UnaryOperator;
use oxc_syntax::scope::ScopeFlags;

use crate::facts::{
    Annotation, ComponentItem, Heritage, JsAlias, JsClass, JsDefine, JsFacts, JsName, JsPatch, JsProps, Lines,
    ModuleTag, OrmCall, Pos, PropItem, RawDiag, Spanned, Static, StaticWrite,
};
use crate::series::Series;

/// Methods of the `orm` service whose first argument is a model name.
const ORM_METHODS: &[&str] = &[
    "call",
    "create",
    "nameGet",
    "read",
    "readGroup",
    "search",
    "searchCount",
    "searchRead",
    "unlink",
    "webRead",
    "webReadGroup",
    "webSave",
    "webSearchRead",
    "write",
];

pub fn analyze(text: &str) -> JsFacts {
    let lines = Lines::new(text);
    let mut facts = JsFacts {
        tag: ModuleTag {
            annotation: annotation(text, false),
            alias: alias(text, false),
        },
        early_tag: ModuleTag {
            annotation: annotation(text, true),
            alias: alias(text, true),
        },
        ..JsFacts::default()
    };
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, text, SourceType::mjs()).parse();
    if let Some(error) = parsed.diagnostics.errors().next() {
        let offset = error.labels.first().map_or(0, |l| l.offset());
        facts.syntax_error = Some(Spanned {
            value: error.message.to_string(),
            pos: lines.pos(offset as usize),
        });
        if parsed.fatal_error {
            return facts;
        }
    }
    module_record(&parsed.module_record, &lines, &mut facts);
    let imported = facts.names.iter().filter(|n| n.specifier == OWL_MODULE);
    let owl1: Vec<_> = imported.filter_map(|n| owl1_api(&n.name.value, n.name.pos)).collect();
    facts.diags.extend(owl1);
    facts.defines = defines(&parsed.program, &lines);
    let mut collector = Collector {
        lines: &lines,
        facts: &mut facts,
        templates: vec![],
        statics: vec![],
        categories: vec![],
        adds: vec![],
        owl_exempt: vec![],
    };
    collector.visit_program(&parsed.program);
    let (templates, statics) = (collector.templates, collector.statics);
    registrations(collector.categories, collector.adds, &mut facts);
    for (class, template) in templates {
        if let Some(c) = facts.classes.iter_mut().find(|c| c.name == class) {
            c.template = Some(template);
        }
    }
    for (binding, value) in statics {
        let Some(c) = facts.classes.iter_mut().find(|c| c.name == binding) else {
            facts.static_writes.push(StaticWrite {
                binding,
                through: vec![],
                member: value.kind(),
                inner: false,
                deep: false,
            });
            continue;
        };
        match value {
            StaticValue::Props(props) => c.props = Some(props),
            StaticValue::Components(components) => c.components = Some(components),
        }
    }
    let disabled = eslint_disabled(&parsed.program, text, &lines);
    facts.diags.retain(|d| {
        !disabled
            .iter()
            .any(|(code, range)| *code == d.code && range.contains(&d.pos))
    });
    facts
}

/// The ESLint rule that reports what each leftover rule does, so a comment that turns it off
/// silences ours too.
const ESLINT_RULES: &[(&str, &str)] = &[("OD611", "no-console"), ("OD612", "no-debugger")];

/// Where ESLint's comments turn off a rule of `ESLINT_RULES`, as (code, positions). A comment
/// naming no rule turns them all off. `eslint-disable` and `eslint-enable` count only in a block
/// comment, and an open `eslint-disable` runs to the end of the file; the two line forms count
/// only in a comment on a single line.
fn eslint_disabled(program: &Program, text: &str, lines: &Lines) -> Vec<(&'static str, Range<Pos>)> {
    let mut ranges = EslintRanges {
        open: [None; ESLINT_RULES.len()],
        disabled: vec![],
    };
    for comment in &program.comments {
        let span = comment.content_span();
        let (kind, names) = eslint_directive(&text[span.start as usize..span.end as usize]);
        let start = lines.pos(comment.span.start as usize);
        let last = lines.pos(comment.span.end as usize).line;
        let line = match kind {
            "eslint-disable" | "eslint-enable" if comment.is_block() => {
                ranges.toggle(kind == "eslint-disable", &names, start);
                continue;
            }
            "eslint-disable-line" if start.line == last => last,
            "eslint-disable-next-line" if start.line == last => last + 1,
            _ => continue,
        };
        let whole = Pos { line, col: 0 }..Pos { line: line + 1, col: 0 };
        ranges
            .disabled
            .extend(eslint_rules(&names).map(|(_, code)| (code, whole.clone())));
    }
    let end = Pos {
        line: u32::MAX,
        col: u32::MAX,
    };
    for ((code, _), from) in ESLINT_RULES.iter().zip(ranges.open) {
        ranges.disabled.extend(from.map(|from| (*code, from..end)));
    }
    ranges.disabled
}

/// The rules of `ESLINT_RULES` a directive naming `names` covers, as (index, code).
fn eslint_rules<'n>(names: &'n [&str]) -> impl Iterator<Item = (usize, &'static str)> + 'n {
    ESLINT_RULES
        .iter()
        .enumerate()
        .filter(|(_, (_, rule))| names.is_empty() || names.contains(rule))
        .map(|(i, (code, _))| (i, *code))
}

/// The `eslint-disable` blocks read so far: where each rule's open one started, and those closed.
struct EslintRanges {
    open: [Option<Pos>; ESLINT_RULES.len()],
    disabled: Vec<(&'static str, Range<Pos>)>,
}

impl EslintRanges {
    fn toggle(&mut self, disable: bool, names: &[&str], at: Pos) {
        for (i, code) in eslint_rules(names) {
            match (disable, self.open[i]) {
                (true, None) => self.open[i] = Some(at),
                (false, Some(from)) => {
                    self.disabled.push((code, from..at));
                    self.open[i] = None;
                }
                _ => {}
            }
        }
    }
}

/// The directive of a comment's text and the rules it names. ESLint ends the directive at a run
/// of two or more dashes between spaces, the start of a description, and splits the names on
/// commas.
fn eslint_directive(content: &str) -> (&str, Vec<&str>) {
    let description = content.char_indices().find_map(|(i, c)| {
        let rest = &content[i + c.len_utf8()..];
        let dashes = rest.len() - rest.trim_start_matches('-').len();
        (c.is_whitespace() && dashes >= 2 && rest[dashes..].starts_with(char::is_whitespace)).then_some(i)
    });
    let directive = content[..description.unwrap_or(content.len())].trim();
    let (kind, names) = directive.split_once(char::is_whitespace).unwrap_or((directive, ""));
    let names = names
        .split(',')
        .map(|n| n.trim().trim_matches(|c| c == '"' || c == '\''))
        .filter(|n| !n.is_empty())
        .collect();
    (kind, names)
}

/// Python's `\s`, which Odoo's pattern reads: Unicode whitespace and the separators U+001C to U+001F.
fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

const TAG: &str = "@odoo-module";

/// The text after `@odoo-module` where Odoo's pattern finds it, to the file end, as `ignore` and
/// `alias=` follow any whitespace, newlines included. The pattern matches at the file start, past
/// whitespace, a `//` or `/*` and then the tag, its `.` stopping at a newline: the last tag on that
/// first line counts. Before saas~17.2 (`early`) the whitespace before the tag may span newlines,
/// so a tag starting a later line after only whitespace counts first, as the greedy `.*` tries it.
fn module_tag(text: &str, early: bool) -> Option<&str> {
    let rest = text.trim_start_matches(py_space);
    let line = rest.strip_prefix("//").or_else(|| rest.strip_prefix("/*"))?;
    let end = line.find('\n').unwrap_or(line.len());
    let later = early.then(|| line[end..].trim_start_matches(py_space).strip_prefix(TAG));
    later
        .flatten()
        .or_else(|| line[..end].rfind(TAG).map(|at| &line[at + TAG.len()..]))
}

/// `ignore` takes any word that starts with it, as Odoo's pattern has no word boundary there, and
/// only from saas~17.2; the `early` reading has no `ignore`.
fn annotation(text: &str, early: bool) -> Annotation {
    let Some(tail) = module_tag(text, early) else {
        return Annotation::None;
    };
    let ignore = !early && tail.starts_with(py_space) && tail.trim_start_matches(py_space).starts_with("ignore");
    if ignore { Annotation::Ignore } else { Annotation::Module }
}

/// `alias=<name>` right after `@odoo-module`, then optionally `default=<value>`, each up to a space
/// or a `*`. An ignored file has none.
fn alias(text: &str, early: bool) -> Option<JsAlias> {
    let token = |s: &str| -> (String, usize) {
        let end = s.find(|c: char| py_space(c) || c == '*').unwrap_or(s.len());
        (s[..end].to_owned(), end)
    };
    let tail = module_tag(text, early)?;
    let rest = tail
        .strip_prefix(py_space)?
        .trim_start_matches(py_space)
        .strip_prefix("alias=")?;
    let (name, end) = token(rest);
    let default = rest[end..]
        .strip_prefix(py_space)
        .and_then(|a| a.trim_start_matches(py_space).strip_prefix("default="))
        .map(|d| token(d).0);
    (!name.is_empty()).then_some(JsAlias { name, default })
}

/// From saas~17.2 an alias is any name and any `default=` value makes it stand for the file's
/// exports (18.0 `odoo/tools/js_transpiler.py:664-672`, 20.0 `:691-699`); before, a name of word
/// characters and dots, and `default=` one of `false`, `False` or `0` (commit `3ca925b8a82e`).
/// The same commit drops the whitespace before the tag, and `5f2c50583600` adds `ignore`.
const PERMISSIVE_TAG: Series = Series { major: 17, minor: 2 };

/// The first series that transpiles `@odoo-module` scripts (18.0 `odoo/tools/js_transpiler.py:22`,
/// 20.0 `:20`). 14.0 has no transpiler.
const TRANSPILER: Series = Series { major: 14, minor: 3 };

/// Whether the series has a transpiler, an unknown one taking the newer reading.
pub fn transpiles(series: Option<Series>) -> bool {
    series.is_none_or(|s| s >= TRANSPILER)
}

impl JsFacts {
    /// Whether a bundle loads the script as an ES module: from saas~14.3, annotated, or from
    /// saas~17.2 on, not marked `ignore` (commit `5f2c50583600`, 18.0
    /// `odoo/tools/js_transpiler.py:675-690`, 20.0 `:702-717`). A script that is not one cannot use
    /// `import`. On an unknown series only annotated ones are.
    pub fn es_module(&self, series: Option<Series>) -> bool {
        let unannotated = series.is_some_and(|s| s >= PERMISSIVE_TAG);
        transpiles(series)
            && match self.annotation(series) {
                Annotation::Module => true,
                Annotation::Ignore => false,
                Annotation::None => unannotated,
            }
    }

    /// The series' reading of the tag. An unknown series takes the newer: its ES modules are a
    /// subset of the older's, so it reports fewer imports and the scripts it leaves are opaque.
    pub fn annotation(&self, series: Option<Series>) -> Annotation {
        if series.is_some_and(|s| s < PERMISSIVE_TAG) {
            self.early_tag.annotation
        } else {
            self.tag.annotation
        }
    }

    /// The series' alias. An unknown series takes either reading's, as OD601 may report a name no
    /// file claims as missing.
    pub fn alias(&self, series: Option<Series>) -> Option<&JsAlias> {
        let (tag, early) = (self.tag.alias.as_ref(), self.early_tag.alias.as_ref());
        match series {
            Some(s) if s < PERMISSIVE_TAG => early,
            Some(_) => tag,
            None => tag.or(early),
        }
    }
}

impl JsAlias {
    /// The name the series registers and whether it returns the file's exports rather than its
    /// default export. Odoo's pattern has no end anchor, so it takes the longest prefix it accepts.
    pub fn registered(&self, series: Option<Series>) -> Option<(&str, bool)> {
        let word = |c: char| c.is_alphanumeric() || c == '_';
        let default = self.default.as_deref();
        if series.is_none_or(|s| s >= PERMISSIVE_TAG) {
            let proxies = default.is_some_and(|d| d.starts_with(|c| word(c) || c == '$'));
            return Some((&self.name, proxies));
        }
        let end = self.name.find(|c| !(word(c) || c == '.')).unwrap_or(self.name.len());
        // A name cut short leaves no space before `default=`.
        let proxies =
            end == self.name.len() && default.is_some_and(|d| ["false", "False", "0"].iter().any(|v| d.starts_with(v)));
        (end > 0).then_some((&self.name[..end], proxies))
    }
}

fn module_record(record: &ModuleRecord, lines: &Lines, facts: &mut JsFacts) {
    let mut specifiers: Vec<(u32, String)> = record
        .requested_modules
        .iter()
        .filter_map(|(name, uses)| Some((uses.iter().map(|u| u.span.start).min()?, name.to_string())))
        .collect();
    specifiers.sort();
    facts.specifiers = specifiers
        .into_iter()
        .map(|(start, value)| Spanned {
            value,
            pos: lines.pos(start as usize),
        })
        .collect();
    imports(record, lines, facts);
    exports(record, lines, facts);
    // `export { x }` of an imported `x` is an indirect export of the same name at the same place.
    facts.names.sort_by_key(|n| n.name.pos);
    facts
        .names
        .dedup_by(|a, b| a.name.pos == b.name.pos && a.specifier == b.specifier && a.name.value == b.name.value);
}

fn imports(record: &ModuleRecord, lines: &Lines, facts: &mut JsFacts) {
    for entry in &record.import_entries {
        let (name, start) = match &entry.import_name {
            ImportImportName::Name(n) => (n.name.to_string(), n.span.start),
            ImportImportName::Default(span) => ("default".to_owned(), span.start),
            ImportImportName::NamespaceObject => continue,
        };
        let mut name = js_name(&entry.module_request.name, name, lines.pos(start as usize));
        name.local = Some(entry.local_name.name.to_string());
        facts.names.push(name);
    }
}

fn exports(record: &ModuleRecord, lines: &Lines, facts: &mut JsFacts) {
    for entry in record
        .local_export_entries
        .iter()
        .chain(&record.indirect_export_entries)
    {
        facts.exports.extend(export_name(&entry.export_name));
        if let Some(local) = entry.local_name.name().filter(|_| entry.module_request.is_none())
            && let Some(exported) = export_name(&entry.export_name)
        {
            facts.export_locals.push((exported, local.to_string()));
        }
        if let (Some(request), ExportImportName::Name(n)) = (&entry.module_request, &entry.import_name) {
            if let Some(exported) = export_name(&entry.export_name) {
                facts
                    .reexports
                    .push((exported, request.name.to_string(), n.name.to_string()));
            }
            facts.names.push(js_name(
                &request.name,
                n.name.to_string(),
                lines.pos(n.span.start as usize),
            ));
        }
    }
    for entry in &record.star_export_entries {
        facts
            .star_exports
            .extend(entry.module_request.as_ref().map(|r| r.name.to_string()));
    }
}

fn export_name(name: &ExportExportName) -> Option<String> {
    match name {
        ExportExportName::Name(n) => Some(n.name.to_string()),
        ExportExportName::Default(_) => Some("default".to_owned()),
        ExportExportName::Null => None,
    }
}

fn js_name(specifier: &str, name: String, pos: Pos) -> JsName {
    JsName {
        specifier: specifier.to_owned(),
        name: Spanned { value: name, pos },
        local: None,
    }
}

pub(crate) const OWL_MODULE: &str = "@odoo/owl";

/// OD613 on a name of Owl 1 that Owl 2 does not export, read from `owl` or `@odoo/owl` at `pos`.
fn owl1_api(name: &str, pos: Pos) -> Option<RawDiag> {
    let instead = match name {
        "hooks" => "import each hook, such as useState, from @odoo/owl",
        "tags" => "import xml from @odoo/owl",
        "QWeb" => "load templates from the bundle's XML files, or an xml`...` template",
        _ => return None,
    };
    let message = format!("Owl 2 has no '{name}', so the script reads undefined; {instead}");
    Some(RawDiag::new("OD613", pos, message))
}

/// Named classes and prototype patches, wherever they are.
struct Collector<'f> {
    lines: &'f Lines,
    facts: &'f mut JsFacts,
    /// `Class.template = "..."` assignments, which may precede the class.
    templates: Vec<(String, Spanned<String>)>,
    /// `X.props = ...` and `X.components = ...`, which set the class's own when the file declares it.
    statics: Vec<(String, StaticValue)>,
    /// Bindings of `X.category("c")`, as (binding, category), which may follow their use.
    categories: Vec<(String, String)>,
    /// `.add()` calls on a registry category, with their key when a literal.
    adds: Vec<(AddTarget, Option<String>)>,
    /// Span starts of `owl.<name>` members assigned to or only tested for truth, which OD613 skips
    /// since neither reads the missing value. oxc visits the parent first, so it records them here.
    owl_exempt: Vec<u32>,
}

impl Collector<'_> {
    /// Exempts the `owl.<name>` members that the condition `expr` only tests for truth, through `!`
    /// and the operands of a logical expression. Outside a condition, `owl.hooks || {}` yields
    /// `owl.hooks` when truthy, so a logical expression in a value position exempts nothing.
    fn tested(&mut self, expr: &Expression) {
        match expr.without_parentheses() {
            Expression::StaticMemberExpression(m) if is_owl(&m.object) => self.owl_exempt.push(m.span.start),
            Expression::LogicalExpression(l) => {
                self.tested(&l.left);
                self.tested(&l.right);
            }
            Expression::UnaryExpression(u) if u.operator == UnaryOperator::LogicalNot => self.tested(&u.argument),
            _ => {}
        }
    }

    /// Exempts an `owl.<name>` target of a plain or logical assignment; `+=` and the like read it.
    fn assigned(&mut self, assignment: &AssignmentExpression) {
        if let AssignmentTarget::StaticMemberExpression(m) = &assignment.left
            && is_owl(&m.object)
            && (assignment.operator.is_assign() || assignment.operator.is_logical())
        {
            self.owl_exempt.push(m.span.start);
        }
    }

    /// Records `X.props = { ... }` as X's literal member, and any other assignment that is or
    /// reaches into a class's `props` or `components` as a write to it.
    fn static_assignment(&mut self, m: &MemberExpression, assignment: &AssignmentExpression) {
        let Some(path) = static_of(m) else {
            return;
        };
        if path.depth == 0 && path.through.is_empty() && assignment.operator == AssignmentOperator::Assign {
            let value = StaticValue::read(path.kind, Some(&assignment.right));
            self.statics.push((path.binding, value));
        } else {
            self.facts.static_writes.push(path.write());
        }
    }
}

fn is_owl(expr: &Expression) -> bool {
    matches!(expr, Expression::Identifier(o) if o.name == "owl")
}

/// What a `.add()` call adds to: a category it names, or a binding that may hold one.
enum AddTarget {
    Category(String),
    Binding(String),
}

/// Records the `.add()` calls the file makes on registry categories under `registrations` and
/// `open_categories`, through the bindings it declares. An unknown binding is no registry.
fn registrations(categories: Vec<(String, String)>, adds: Vec<(AddTarget, Option<String>)>, facts: &mut JsFacts) {
    for (target, key) in adds {
        let category = match target {
            AddTarget::Category(c) => c,
            AddTarget::Binding(b) => match categories.iter().find(|(binding, _)| *binding == b) {
                Some((_, c)) => c.clone(),
                None => continue,
            },
        };
        match key {
            Some(key) => facts.registrations.push((category, key)),
            None => facts.open_categories.push(category),
        }
    }
}

enum StaticValue {
    Props(JsProps),
    Components(Vec<ComponentItem>),
}

impl StaticValue {
    fn kind(&self) -> Static {
        match self {
            Self::Props(_) => Static::Props,
            Self::Components(_) => Static::Components,
        }
    }

    fn read(kind: Static, value: Option<&Expression>) -> Self {
        match kind {
            Static::Props => Self::Props(props(value)),
            Static::Components => Self::Components(components(value)),
        }
    }
}

impl<'a> Visit<'a> for Collector<'_> {
    fn visit_class(&mut self, class: &Class<'a>) {
        if let Some(id) = &class.id {
            self.facts.classes.push(JsClass {
                name: id.name.to_string(),
                extends: heritage(class),
                members: class
                    .body
                    .body
                    .iter()
                    .filter(|e| !e.r#static())
                    .filter_map(|e| Some(e.static_name()?.as_str()?.to_owned()))
                    .collect(),
                template: class.body.body.iter().find_map(|e| match e {
                    ClassElement::PropertyDefinition(p)
                        if p.r#static && p.key.static_name().is_some_and(|n| n == "template") =>
                    {
                        match &p.value {
                            // An abstract component leaves its template empty for subclasses to set.
                            Some(Expression::StringLiteral(s)) => {
                                literal(s, self.lines).filter(|t| !t.value.is_empty())
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                }),
                triggers: class_triggers(class, self.lines),
                props: static_member(class, "props").map(props),
                components: static_member(class, "components").map(components),
            });
        }
        walk_class(self, class);
    }

    fn visit_variable_declarator(&mut self, declarator: &VariableDeclarator<'a>) {
        if let BindingPattern::BindingIdentifier(id) = &declarator.id
            && let Some(category) = declarator.init.as_ref().and_then(category)
        {
            self.categories.push((id.name.to_string(), category));
        }
        if declarator.init.as_ref().is_some_and(is_owl)
            && let BindingPattern::ObjectPattern(pattern) = &declarator.id
        {
            for property in &pattern.properties {
                let Some(name) = property.key.static_name() else {
                    continue;
                };
                let name = name.as_str().unwrap_or_default().to_owned();
                let pos = self.lines.pos(property.key.span().start as usize);
                self.facts.diags.extend(owl1_api(&name, pos));
                if let Some(local) = property.value.get_identifier_name() {
                    self.facts.owl_bindings.push((local.to_string(), name));
                }
            }
        }
        walk_variable_declarator(self, declarator);
    }

    fn visit_static_member_expression(&mut self, member: &StaticMemberExpression<'a>) {
        if is_owl(&member.object) && !self.owl_exempt.contains(&member.span.start) {
            let pos = self.lines.pos(member.property.span.start as usize);
            self.facts.diags.extend(owl1_api(&member.property.name, pos));
        }
        walk_static_member_expression(self, member);
    }

    fn visit_assignment_expression(&mut self, assignment: &AssignmentExpression<'a>) {
        if let AssignmentTarget::StaticMemberExpression(m) = &assignment.left
            && m.property.name == "template"
            && let Expression::Identifier(class) = &m.object
            && let Expression::StringLiteral(s) = &assignment.right
            && let Some(template) = literal(s, self.lines)
        {
            self.templates.push((class.name.to_string(), template));
        }
        if let Some(m) = assignment.left.as_member_expression() {
            self.static_assignment(m, assignment);
        }
        self.assigned(assignment);
        self.facts.diags.extend(html_assignment(assignment, self.lines));
        walk_assignment_expression(self, assignment);
    }

    fn visit_if_statement(&mut self, statement: &IfStatement<'a>) {
        self.tested(&statement.test);
        walk_if_statement(self, statement);
    }

    fn visit_conditional_expression(&mut self, conditional: &ConditionalExpression<'a>) {
        self.tested(&conditional.test);
        walk_conditional_expression(self, conditional);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Some(patch) = prototype_patch(call, self.lines) {
            self.facts.patches.push(patch);
        }
        self.facts.static_writes.extend(static_calls(call));
        if let Some(orm) = orm_call(call, self.lines).or_else(|| legacy_rpc(call, self.lines)) {
            self.facts.orm_calls.push(orm);
        }
        self.facts.view_kinds.extend(view_kind(call));
        self.adds.extend(registry_add(call));
        self.facts.services.extend(use_service(call, self.lines));
        self.facts.diags.extend(unescaped_markup(call, self.lines));
        self.facts.diags.extend(html_call(call, self.lines));
        self.facts.diags.extend(console_log(call, self.lines));
        walk_call_expression(self, call);
    }

    fn visit_binary_expression(&mut self, binary: &BinaryExpression<'a>) {
        self.facts.service_probes.extend(service_probe(binary));
        walk_binary_expression(self, binary);
    }

    fn visit_unary_expression(&mut self, unary: &UnaryExpression<'a>) {
        if unary.operator == UnaryOperator::Delete
            && let Some(m) = unary.argument.as_member_expression()
        {
            self.facts.static_writes.extend(static_of(m).map(StaticPath::write));
        }
        walk_unary_expression(self, unary);
    }

    fn visit_debugger_statement(&mut self, statement: &DebuggerStatement) {
        let message = "debugger pauses the script in every browser with the developer tools open; remove it";
        let pos = self.lines.pos(statement.span.start as usize);
        self.facts.diags.push(RawDiag::new("OD612", pos, message));
    }
}

/// The value of the class's static member `name`, as `Some(None)` for one without a literal value,
/// such as a getter.
fn static_member<'c, 'a>(class: &'c Class<'a>, name: &str) -> Option<Option<&'c Expression<'a>>> {
    let member = class
        .body
        .body
        .iter()
        .rfind(|e| e.r#static() && e.static_name().is_some_and(|n| n == name))?;
    Some(match member {
        ClassElement::PropertyDefinition(p) => p.value.as_ref(),
        _ => None,
    })
}

/// `static props` as Owl reads it (18.0 `addons/web/static/lib/owl/owl.js:2935-2937`, `:2959-2961`).
fn props(value: Option<&Expression>) -> JsProps {
    let only = |item| JsProps {
        list: false,
        items: vec![item],
    };
    if let Some(source) = value.and_then(|v| spread_of(v, "props")) {
        return only(PropItem::Alias(source));
    }
    match value {
        Some(Expression::ArrayExpression(list)) => JsProps {
            list: true,
            items: list.elements.iter().map(listed_prop).collect(),
        },
        Some(Expression::ObjectExpression(object)) => JsProps {
            list: false,
            items: object.properties.iter().map(object_prop).collect(),
        },
        _ => only(PropItem::Open),
    }
}

fn listed_prop(element: &ArrayExpressionElement) -> PropItem {
    match element {
        ArrayExpressionElement::StringLiteral(s) => {
            let Some(name) = s.value.as_str() else {
                return PropItem::Open;
            };
            let optional = name.strip_suffix('?');
            PropItem::Prop {
                name: optional.unwrap_or(name).to_owned(),
                required: optional.is_none(),
            }
        }
        ArrayExpressionElement::SpreadElement(spread) => {
            spread_of(&spread.argument, "props").map_or(PropItem::Open, PropItem::Spread)
        }
        _ => PropItem::Open,
    }
}

fn object_prop(property: &ObjectPropertyKind) -> PropItem {
    match property {
        ObjectPropertyKind::ObjectProperty(p) => match key(p) {
            Some(name) => PropItem::Prop {
                name,
                required: !optional(&p.value),
            },
            None => PropItem::Open,
        },
        ObjectPropertyKind::SpreadProperty(spread) => {
            spread_of(&spread.argument, "props").map_or(PropItem::Open, PropItem::Spread)
        }
    }
}

fn key(property: &ObjectProperty) -> Option<String> {
    Some(property.key.static_name()?.as_str()?.to_owned())
}

/// Whether a prop's description lets it be left out: an object whose `optional` is not a literal
/// `false`, or one with a spread that may give it.
fn optional(value: &Expression) -> bool {
    let Expression::ObjectExpression(object) = value else {
        return false;
    };
    object.properties.iter().any(|p| match p {
        ObjectPropertyKind::ObjectProperty(p) => {
            p.key.is_specific_static_name("optional") && !matches!(&p.value, Expression::BooleanLiteral(b) if !b.value)
        }
        ObjectPropertyKind::SpreadProperty(_) => true,
    })
}

fn components(value: Option<&Expression>) -> Vec<ComponentItem> {
    if let Some(source) = value.and_then(|v| spread_of(v, "components")) {
        return vec![ComponentItem::Alias(source)];
    }
    let Some(Expression::ObjectExpression(object)) = value else {
        return vec![ComponentItem::Open];
    };
    let item = |property: &ObjectPropertyKind| match property {
        ObjectPropertyKind::ObjectProperty(p) => match key(p) {
            Some(key) => ComponentItem::Entry {
                key,
                binding: match &p.value {
                    Expression::Identifier(i) => Some(i.name.to_string()),
                    _ => None,
                },
            },
            None => ComponentItem::Open,
        },
        ObjectPropertyKind::SpreadProperty(spread) => {
            spread_of(&spread.argument, "components").map_or(ComponentItem::Open, ComponentItem::Spread)
        }
    };
    object.properties.iter().map(item).collect()
}

/// `X.<member>` as `X`, or `super.<member>` as `super`.
fn spread_of(e: &Expression, member: &str) -> Option<String> {
    let Expression::StaticMemberExpression(m) = e else {
        return None;
    };
    match &m.object {
        _ if m.property.name != member => None,
        Expression::Identifier(i) => Some(i.name.to_string()),
        Expression::Super(_) => Some("super".to_owned()),
        _ => None,
    }
}

fn static_kind(name: &str) -> Option<Static> {
    match name {
        "props" => Some(Static::Props),
        "components" => Some(Static::Components),
        _ => None,
    }
}

/// The `props` or `components` a member chain is or reaches into: X's, as in
/// `X.props.title.optional`, or those of the class a key of `X.components` holds, as `Y.props` in
/// `X.components.Y.props`, which Owl validates a `<Y>` tag against (18.0
/// `addons/web/static/lib/owl/owl.js:3232-3241`).
struct StaticPath {
    binding: String,
    through: Vec<String>,
    kind: Static,
    /// How many members past the member the chain reaches: 0 for the member itself.
    depth: usize,
}

impl StaticPath {
    /// The write that assigning or deleting the path makes.
    fn write(self) -> StaticWrite {
        StaticWrite {
            binding: self.binding,
            through: self.through,
            member: self.kind,
            inner: self.depth > 0,
            deep: self.depth > 1,
        }
    }
}

/// The identifier a chain of members starts from, and each member's name, None when computed
/// from anything but a string literal.
fn member_names(m: &MemberExpression) -> Option<(String, Vec<Option<String>>)> {
    let name = m.static_property_name().and_then(|n| n.as_str()).map(str::to_owned);
    if let Expression::Identifier(i) = m.object() {
        return Some((i.name.to_string(), vec![name]));
    }
    let (root, mut names) = member_names(m.object().as_member_expression()?)?;
    names.push(name);
    Some((root, names))
}

/// None for a path that goes on past `X.components.Y` to another member of Y than its `props` or
/// `components`, as `.prototype`. A key computed from anything but a string literal, or a key with
/// nothing after it, keeps the write on X's `components`; a string literal key walks on as a name.
fn static_of(m: &MemberExpression) -> Option<StaticPath> {
    let (binding, names) = member_names(m)?;
    let kind = static_kind(names.first()?.as_deref()?)?;
    let mut path = StaticPath {
        binding,
        through: vec![],
        kind,
        depth: 0,
    };
    let mut rest = &names[1..];
    while path.kind == Static::Components
        && let [Some(key), Some(next), tail @ ..] = rest
    {
        path.kind = static_kind(next)?;
        path.through.push(key.clone());
        rest = tail;
    }
    path.depth = rest.len();
    Some(path)
}

/// What a call changes of a class's `props` or `components`: through a method of their own, as
/// `X.props.push()`, `Object.assign` or `patch` given them, or `patch(X, { props })`.
fn static_calls(call: &CallExpression) -> Vec<StaticWrite> {
    // A call changes the object it is given or is called on, so past `X.props` itself it reaches
    // into one a key holds.
    let inner = |path: StaticPath| StaticWrite {
        deep: path.depth > 0,
        inner: true,
        ..path.write()
    };
    if let Some(callee) = call.callee.as_member_expression()
        && let Some(written) = callee.object().as_member_expression().and_then(static_of)
    {
        return vec![inner(written)];
    }
    let changes = call.callee.is_specific_member_access("Object", "assign")
        || matches!(&call.callee, Expression::Identifier(i) if i.name == "patch");
    let Some(first) = call.arguments.first().filter(|_| changes) else {
        return vec![];
    };
    if let Some(written) = first.as_member_expression().and_then(static_of) {
        return vec![inner(written)];
    }
    match (first, call.arguments.get(1)) {
        (Argument::Identifier(class), Some(Argument::ObjectExpression(extension))) => members(extension)
            .iter()
            .filter_map(|m| {
                Some(StaticWrite {
                    binding: class.name.to_string(),
                    through: vec![],
                    member: static_kind(m)?,
                    inner: false,
                    deep: false,
                })
            })
            .collect(),
        _ => vec![],
    }
}

fn heritage(class: &Class) -> Heritage {
    match class.heritage.as_ref().map(|h| &h.expression) {
        None => Heritage::None,
        Some(Expression::Identifier(i)) => Heritage::Name(i.name.to_string()),
        Some(Expression::StaticMemberExpression(m)) if is_owl(&m.object) => Heritage::Owl(m.property.name.to_string()),
        Some(_) => Heritage::Other,
    }
}

/// The `this.trigger()` calls of what runs on an instance: its methods, accessors and the values
/// of its fields. A static member and a static block run on the class.
fn class_triggers(class: &Class, lines: &Lines) -> Vec<Pos> {
    let mut calls = ThisCalls {
        property: "trigger",
        lines,
        found: vec![],
    };
    // `r#static()` is false for a static block, which the match skips.
    for element in class.body.body.iter().filter(|e| !e.r#static()) {
        let value = match element {
            ClassElement::MethodDefinition(m) => {
                m.value.body.iter().for_each(|body| calls.visit_function_body(body));
                continue;
            }
            ClassElement::PropertyDefinition(p) => &p.value,
            ClassElement::AccessorProperty(p) => &p.value,
            _ => continue,
        };
        value.iter().for_each(|value| calls.visit_expression(value));
    }
    calls.found
}

/// OD609 on `markup(x)` or `owl.markup(x)` given a value built at runtime. Owl wraps it as is, and
/// `t-out` renders the result as HTML; the tagged form escapes each placeholder instead.
fn unescaped_markup(call: &CallExpression, lines: &Lines) -> Option<RawDiag> {
    let start = match &call.callee {
        Expression::Identifier(i) if i.name == "markup" => i.span.start,
        Expression::StaticMemberExpression(m) if m.property.name == "markup" && is_owl(&m.object) => {
            m.property.span.start
        }
        _ => return None,
    };
    let message = "markup() of a value built at runtime makes t-out render it as HTML unescaped; check that no user \
                   input reaches it, or use markup`...`, which escapes each placeholder";
    let first = call.arguments.first()?;
    (!first.as_expression().is_some_and(constant)).then(|| RawDiag::new("OD609", lines.pos(start as usize), message))
}

/// OD610 on `x.innerHTML = value` or `x.outerHTML += value` given a value built at runtime.
fn html_assignment(assignment: &AssignmentExpression, lines: &Lines) -> Option<RawDiag> {
    let AssignmentTarget::StaticMemberExpression(m) = &assignment.left else {
        return None;
    };
    let property = m.property.name.as_str();
    let sink = matches!(property, "innerHTML" | "outerHTML")
        && matches!(
            assignment.operator,
            AssignmentOperator::Assign | AssignmentOperator::Addition
        );
    if !sink || constant(&assignment.right) {
        return None;
    }
    let message = format!(
        "assigning {property} renders the value as HTML unescaped; check that no user input reaches it, or set \
         textContent"
    );
    Some(RawDiag::new(
        "OD610",
        lines.pos(m.property.span.start as usize),
        message,
    ))
}

/// OD610 on `x.html(value)` given a value built at runtime: jQuery sets it as the `innerHTML` of
/// each element, whatever the receiver, as a module may ship jQuery where `web` does not. A
/// PascalCase name is a library namespace such as `Diff2Html`, whose `html()` returns a string.
fn html_call(call: &CallExpression, lines: &Lines) -> Option<RawDiag> {
    let Expression::StaticMemberExpression(m) = &call.callee else {
        return None;
    };
    if matches!(&m.object, Expression::Identifier(i) if i.name.starts_with(|c: char| c.is_ascii_uppercase())) {
        return None;
    }
    let first = call.arguments.first().filter(|_| m.property.name == "html")?;
    let message = "html() renders its argument as HTML unescaped; check that no user input reaches it, or use text()";
    (!first.as_expression().is_some_and(constant))
        .then(|| RawDiag::new("OD610", lines.pos(m.property.span.start as usize), message))
}

/// OD611 on `console.log(...)` called on the bare name `console`; `window.console` and other
/// receivers are left alone.
fn console_log(call: &CallExpression, lines: &Lines) -> Option<RawDiag> {
    let Expression::StaticMemberExpression(m) = &call.callee else {
        return None;
    };
    let console = matches!(&m.object, Expression::Identifier(i) if i.name == "console");
    let message = "console.log() is a debugging leftover that writes to every user's console; remove it";
    (console && m.property.name == "log").then(|| RawDiag::new("OD611", lines.pos(m.span.start as usize), message))
}

/// Whether a value is fixed in the source: a string, a template or `+` of those, a conditional
/// choosing between two of those whatever its test, or `_t()` of those, whose translation comes
/// from the translation files, not a user.
fn constant(e: &Expression) -> bool {
    match e {
        Expression::StringLiteral(_) => true,
        Expression::TemplateLiteral(t) => t.expressions.iter().all(constant),
        Expression::ConditionalExpression(c) => constant(&c.consequent) && constant(&c.alternate),
        Expression::ParenthesizedExpression(p) => constant(&p.expression),
        Expression::BinaryExpression(b) => {
            b.operator == BinaryOperator::Addition && constant(&b.left) && constant(&b.right)
        }
        Expression::CallExpression(c) => translated(c),
        _ => false,
    }
}

/// `_t("...")` or `x._t("...")`, every argument a constant.
fn translated(call: &CallExpression) -> bool {
    let named = match &call.callee {
        Expression::Identifier(i) => i.name == "_t",
        Expression::StaticMemberExpression(m) => m.property.name == "_t",
        _ => false,
    };
    named && !call.arguments.is_empty() && call.arguments.iter().all(|a| a.as_expression().is_some_and(constant))
}

fn prototype_patch(call: &CallExpression, lines: &Lines) -> Option<JsPatch> {
    if !matches!(&call.callee, Expression::Identifier(i) if i.name == "patch") {
        return None;
    }
    let target = match call.arguments.first()? {
        Argument::StaticMemberExpression(m) if m.property.name == "prototype" => match &m.object {
            Expression::Identifier(i) => i.name.to_string(),
            _ => return None,
        },
        _ => return None,
    };
    let (extension, named) = match (call.arguments.get(1)?, call.arguments.get(2)) {
        (Argument::ObjectExpression(extension), _) => (extension, false),
        (_, Some(Argument::ObjectExpression(extension))) => (extension, true),
        _ => return None,
    };
    let supers = if named {
        this_supers(extension, lines)
    } else {
        let mut supers = Supers { lines, found: vec![] };
        supers.visit_object_expression(extension);
        supers.found
    };
    Some(JsPatch {
        target,
        members: members(extension),
        supers,
        named,
    })
}

fn orm_call(call: &CallExpression, lines: &Lines) -> Option<OrmCall> {
    let Expression::StaticMemberExpression(callee) = &call.callee else {
        return None;
    };
    let method = callee.property.name.as_str();
    if !ORM_METHODS.contains(&method) || !is_orm(&callee.object) {
        return None;
    }
    let literal = |i: usize| match call.arguments.get(i)? {
        Argument::StringLiteral(s) => literal(s, lines),
        _ => None,
    };
    let call = OrmCall {
        model: literal(0),
        method: if method == "call" { literal(1) } else { None },
    };
    (call.model.is_some() || call.method.is_some()).then_some(call)
}

/// `x._rpc({...})` or `rpc.query({...})` given the `model` and `method` that the legacy web client's
/// `buildQuery` routes to `call_kw`. 17.0 drops that client: saas~16.4 is the last series with it.
fn legacy_rpc(call: &CallExpression, lines: &Lines) -> Option<OrmCall> {
    if !is_legacy_rpc(&call.callee) {
        return None;
    }
    let Some(Argument::ObjectExpression(options)) = call.arguments.first() else {
        return None;
    };
    let (mut model, mut method) = (None, None);
    for property in &options.properties {
        let (key, value) = option(property, lines)?;
        match key.as_str() {
            "model" => model = Some(value),
            "method" => method = Some(value),
            _ => {}
        }
    }
    let call = OrmCall {
        model: model?,
        method: method?,
    };
    (call.model.is_some() || call.method.is_some()).then_some(call)
}

fn is_legacy_rpc(callee: &Expression) -> bool {
    let Expression::StaticMemberExpression(callee) = callee else {
        return false;
    };
    callee.property.name == "_rpc"
        || (callee.property.name == "query" && matches!(&callee.object, Expression::Identifier(i) if i.name == "rpc"))
}

/// A property's name and its value when a literal, or None for a spread, a computed key or a
/// `route`, any of which may send the call elsewhere.
fn option(property: &ObjectPropertyKind, lines: &Lines) -> Option<(String, Option<Spanned<String>>)> {
    let ObjectPropertyKind::ObjectProperty(p) = property else {
        return None;
    };
    let value = match &p.value {
        Expression::StringLiteral(s) => literal(s, lines),
        _ => None,
    };
    let key = p.key.static_name()?.as_str()?.to_owned();
    (key != "route").then_some((key, value))
}

/// The kind a `view_registry.add("kind", View)` call registers.
fn view_kind(call: &CallExpression) -> Option<String> {
    let Expression::StaticMemberExpression(callee) = &call.callee else {
        return None;
    };
    if callee.property.name != "add" || !is_view_registry(&callee.object) {
        return None;
    }
    let Argument::StringLiteral(kind) = call.arguments.first()? else {
        return None;
    };
    Some(kind.value.as_str()?.to_owned())
}

/// `view_registry`, `x.view_registry`, and those through a chain of `.add()`.
fn is_view_registry(e: &Expression) -> bool {
    match e {
        Expression::Identifier(i) => i.name == "view_registry",
        Expression::StaticMemberExpression(m) => m.property.name == "view_registry",
        Expression::CallExpression(c) => match &c.callee {
            Expression::StaticMemberExpression(m) => m.property.name == "add" && is_view_registry(&m.object),
            _ => false,
        },
        _ => false,
    }
}

/// The target and the literal key of an `.add()` call on a registry category, reached through a
/// chain of `.add()`, which returns the registry (18.0 `addons/web/static/src/core/registry.js:113`).
fn registry_add(call: &CallExpression) -> Option<(AddTarget, Option<String>)> {
    let Expression::StaticMemberExpression(callee) = &call.callee else {
        return None;
    };
    if callee.property.name != "add" {
        return None;
    }
    let target = add_target(&callee.object)?;
    let key = call.arguments.first().and_then(registry_key).map(|(k, _)| k);
    Some((target, key))
}

/// The text of a registry key given as a string or as a template without substitutions, with the
/// offset after its opening quote.
fn registry_key(arg: &Argument) -> Option<(String, usize)> {
    match arg {
        Argument::StringLiteral(s) => Some((s.value.as_str()?.to_owned(), s.span.start as usize + 1)),
        Argument::TemplateLiteral(t) => Some((t.single_quasi()?.as_str()?.to_owned(), t.span.start as usize + 1)),
        _ => None,
    }
}

/// The literal key of a `useService()` call.
fn use_service(call: &CallExpression, lines: &Lines) -> Option<Spanned<String>> {
    if !matches!(&call.callee, Expression::Identifier(i) if i.name == "useService") {
        return None;
    }
    let (value, at) = registry_key(call.arguments.first()?)?;
    Some(Spanned {
        value,
        pos: lines.pos(at),
    })
}

/// The key of `"key" in x.services`, which tells whether the web client started that service.
fn service_probe(binary: &BinaryExpression) -> Option<String> {
    let (Expression::StringLiteral(key), Expression::StaticMemberExpression(services)) = (&binary.left, &binary.right)
    else {
        return None;
    };
    let probes = binary.operator == BinaryOperator::In && services.property.name == "services";
    probes.then(|| key.value.as_str().map(str::to_owned)).flatten()
}

fn add_target(e: &Expression) -> Option<AddTarget> {
    if let Some(c) = category(e) {
        return Some(AddTarget::Category(c));
    }
    match e {
        Expression::Identifier(i) => Some(AddTarget::Binding(i.name.to_string())),
        Expression::CallExpression(c) => match &c.callee {
            Expression::StaticMemberExpression(m) if m.property.name == "add" => add_target(&m.object),
            _ => None,
        },
        _ => None,
    }
}

/// The category `X.category("c")` names. One taken from what a call returns, such as a
/// subcategory, is another registry.
fn category(e: &Expression) -> Option<String> {
    let Expression::CallExpression(call) = e else {
        return None;
    };
    let Expression::StaticMemberExpression(callee) = &call.callee else {
        return None;
    };
    if callee.property.name != "category" || matches!(callee.object, Expression::CallExpression(_)) {
        return None;
    }
    let Some(Argument::StringLiteral(name)) = call.arguments.first() else {
        return None;
    };
    Some(name.value.as_str()?.to_owned())
}

/// A string's value, placed after its opening quote.
fn literal(s: &StringLiteral, lines: &Lines) -> Option<Spanned<String>> {
    Some(Spanned {
        value: s.value.as_str()?.to_owned(),
        pos: lines.pos(s.span.start as usize + 1),
    })
}

/// `orm`, `x.orm`, and those through `.silent` or `.cache({...})`.
fn is_orm(e: &Expression) -> bool {
    match e {
        Expression::Identifier(i) => i.name == "orm",
        Expression::StaticMemberExpression(m) => {
            m.property.name == "orm" || (m.property.name == "silent" && is_orm(&m.object))
        }
        Expression::CallExpression(c) => match &c.callee {
            Expression::StaticMemberExpression(m) => m.property.name == "cache" && is_orm(&m.object),
            _ => false,
        },
        _ => false,
    }
}

fn members(object: &ObjectExpression) -> Vec<String> {
    object
        .properties
        .iter()
        .filter_map(|p| match p {
            ObjectPropertyKind::ObjectProperty(p) => Some(p.key.static_name()?.as_str()?.to_owned()),
            ObjectPropertyKind::SpreadProperty(_) => None,
        })
        .collect()
}

/// `super.name()` calls. A read such as `super.name || fallback` tolerates a missing member.
struct Supers<'f> {
    lines: &'f Lines,
    found: Vec<Spanned<String>>,
}

impl<'a> Visit<'a> for Supers<'_> {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::StaticMemberExpression(member) = &call.callee
            && matches!(member.object, Expression::Super(_))
        {
            self.found.push(Spanned {
                value: member.property.name.to_string(),
                pos: self.lines.pos(member.property.span.start as usize),
            });
        }
        walk_call_expression(self, call);
    }
}

/// The `this._super` calls of each method or accessor of a named patch, as the member's name: the
/// patch binds `this._super` to the member it replaces only when the target or its prototype chain
/// has one, as the named patch does through saas~16.4.
fn this_supers(extension: &ObjectExpression, lines: &Lines) -> Vec<Spanned<String>> {
    let mut found = vec![];
    for property in &extension.properties {
        if let ObjectPropertyKind::ObjectProperty(p) = property
            && let Expression::FunctionExpression(function) = &p.value
            && let Some(name) = p.key.static_name()
            && let Some(name) = name.as_str()
            && let Some(body) = &function.body
        {
            let mut calls = ThisCalls {
                property: "_super",
                lines,
                found: vec![],
            };
            calls.visit_function_body(body);
            found.extend(calls.found.into_iter().map(|pos| Spanned {
                value: name.to_owned(),
                pos,
            }));
        }
    }
    found
}

/// `this.<property>(...)`, `this.<property>.apply(...)` and `this.<property>.call(...)`, at the
/// property. An arrow function keeps the method's `this`; a nested function or class has its own.
struct ThisCalls<'f> {
    property: &'f str,
    lines: &'f Lines,
    found: Vec<Pos>,
}

impl<'a> Visit<'a> for ThisCalls<'_> {
    fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {}

    fn visit_class(&mut self, _: &Class<'a>) {}

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::StaticMemberExpression(member) = &call.callee {
            let target = match &member.object {
                Expression::StaticMemberExpression(inner)
                    if ["apply", "call"].contains(&member.property.name.as_str()) =>
                {
                    inner
                }
                _ => member,
            };
            if target.property.name == self.property && matches!(target.object, Expression::ThisExpression(_)) {
                self.found.push(self.lines.pos(target.property.span.start as usize));
            }
        }
        walk_call_expression(self, call);
    }
}

/// The top-level `odoo.define()` calls. Odoo takes a leading string as the name and a list after it
/// as the dependencies (18.0 and 20.0 `addons/web/static/src/module_loader.js:47-66`), and before
/// `LISTED_DEPS` otherwise each `require("x")` of the factory's source.
fn defines(program: &Program, lines: &Lines) -> Vec<JsDefine> {
    program
        .body
        .iter()
        .filter_map(|s| match s {
            Statement::ExpressionStatement(e) => match &e.expression {
                Expression::CallExpression(call) => Some(call),
                _ => None,
            },
            _ => None,
        })
        .filter(|call| match &call.callee {
            Expression::StaticMemberExpression(m) => {
                m.property.name == "define" && matches!(&m.object, Expression::Identifier(i) if i.name == "odoo")
            }
            _ => false,
        })
        .map(|call| define(call, lines))
        .collect()
}

fn define(call: &CallExpression, lines: &Lines) -> JsDefine {
    let args = call.arguments.as_slice();
    let (name, rest) = match args.split_first() {
        Some((Argument::StringLiteral(s), rest)) => (s.value.as_str().map(str::to_owned), rest),
        _ => (None, args),
    };
    let Some((factory, before)) = rest.split_last() else {
        return JsDefine {
            name,
            ..JsDefine::default()
        };
    };
    let deps = match before.first() {
        Some(Argument::ArrayExpression(list)) => list
            .elements
            .iter()
            .filter_map(|e| match e {
                ArrayExpressionElement::StringLiteral(s) => literal(s, lines),
                _ => None,
            })
            .collect(),
        // Odoo tests `instanceof Array`, which a value read from a name or a call may pass. Its
        // items are out of reach, but the factory's calls are then no dependencies.
        Some(
            Argument::Identifier(_)
            | Argument::StaticMemberExpression(_)
            | Argument::ComputedMemberExpression(_)
            | Argument::CallExpression(_),
        ) => vec![],
        _ => return implicit(name, factory, lines),
    };
    JsDefine {
        name,
        deps,
        listed: true,
    }
}

/// A define whose dependencies are the `require` calls of its factory.
fn implicit(name: Option<String>, factory: &Argument, lines: &Lines) -> JsDefine {
    let mut requires = Requires { lines, found: vec![] };
    requires.visit_argument(factory);
    JsDefine {
        name,
        deps: requires.found,
        listed: false,
    }
}

/// The `require("x")` calls Odoo's pattern reads: a plain `require` given one string without a
/// quote or a blank.
struct Requires<'f> {
    lines: &'f Lines,
    found: Vec<Spanned<String>>,
}

impl<'a> Visit<'a> for Requires<'_> {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::Identifier(callee) = &call.callee
            && callee.name == "require"
            && let [Argument::StringLiteral(s)] = call.arguments.as_slice()
            && let Some(dep) = literal(s, self.lines)
            && !dep.value.is_empty()
            && !dep.value.contains(|c: char| c.is_whitespace() || c == '\'' || c == '"')
        {
            self.found.push(dep);
        }
        walk_call_expression(self, call);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_kinds_the_view_registry_adds() {
        let source = r#"
            view_registry.add("a", A);
            core.view_registry.add("b", B);
            view_registry.add("c", C).add("d", D);
            view_registry.add(kind, E);
            core.one2many_view_registry.add("f", F);
            registry.add("g", G);
        "#;
        assert_eq!(analyze(source).view_kinds, ["a", "b", "d", "c"]);
    }

    #[test]
    fn reads_the_keys_added_to_registry_categories() {
        let source = r#"
            const fields = registry.category("fields");
            fields.add("a", A).add("b", B);
            registry.category("actions").add("c", C).add(tag, D);
            later.add("d", E);
            const later = registry.category("view_widgets");
            registry.category("web_tour").category("tours").add("e", F);
            set.add("f");
            registry.category("fields").add(`g`, G).add(`h${i}`, H);
        "#;
        let facts = analyze(source);
        let shown: Vec<_> = facts.registrations.iter().map(|(c, k)| format!("{c}:{k}")).collect();
        assert_eq!(
            shown,
            ["fields:b", "fields:a", "actions:c", "view_widgets:d", "fields:g"]
        );
        assert_eq!(facts.open_categories, ["actions", "fields"]);
    }

    #[test]
    fn reads_the_services_a_script_uses_and_probes() {
        let source = r#"
            this.orm = useService("orm");
            this.ui = useService(`ui`);
            this.x = useService(name);
            this.y = env.useService("bus");
            const live = "mail.store" in this.env.services && "a" in services;
            const not = "b" in env.services.orm || "c" < env.services;
        "#;
        let facts = analyze(source);
        let shown: Vec<_> = facts
            .services
            .iter()
            .map(|s| format!("{}@{}:{}", s.value, s.pos.line, s.pos.col))
            .collect();
        assert_eq!(shown, ["orm@2:36", "ui@3:35"]);
        assert_eq!(facts.service_probes, ["mail.store"]);
    }

    #[test]
    fn reads_the_annotation_on_the_first_line() {
        let module = [
            "/** @odoo-module **/\nimport x from 'y';",
            "\n\n  /** @odoo-module **/",
            "\u{1c}// @odoo-module",
            "/* a */ var y; // @odoo-module",
            "// @odoo-module ignore @odoo-module",
        ];
        for text in module {
            assert_eq!(annotation(text, false), Annotation::Module, "{text:?}");
        }
        let none = [
            "// license\n// @odoo-module",
            "// license\n// @odoo-module ignore",
            "/* license */\n/** @odoo-module alias=a.b **/",
            "/**\n * Copyright\n * @odoo-module\n */",
            "/**\n@odoo-module\n*/",
            "import x from 'y'; // @odoo-module",
        ];
        for text in none {
            assert_eq!(annotation(text, false), Annotation::None, "{text:?}");
        }
        let ignore = [
            "// @odoo-module ignore\n",
            "/** @odoo-module ignored */",
            "// @odoo-module @odoo-module ignore",
            "/** @odoo-module\n ignore */",
        ];
        for text in ignore {
            assert_eq!(annotation(text, false), Annotation::Ignore, "{text:?}");
        }
    }

    #[test]
    fn reads_the_annotation_after_whitespace_before_saas_17_2() {
        let module = [
            "/** @odoo-module **/",
            "/**\n@odoo-module\n*/",
            "/*\n\n    @odoo-module alias=web.Foo */",
            "// a\n\u{1f}@odoo-module",
            "/** @odoo-module ignore */",
            "/** @odoo-module ignored */",
        ];
        for text in module {
            assert_eq!(annotation(text, true), Annotation::Module, "{text:?}");
        }
        let none = [
            "/**\n * @odoo-module\n */",
            "// license\n// @odoo-module",
            "/* license */\n/** @odoo-module **/",
            "import x from 'y'; // @odoo-module",
        ];
        for text in none {
            assert_eq!(annotation(text, true), Annotation::None, "{text:?}");
        }
    }

    #[test]
    fn reads_the_alias_after_the_annotation() {
        let read = |text: &str| alias(text, false).map(|a| (a.name, a.default));
        let some = |name: &str, default: Option<&str>| Some((name.to_owned(), default.map(str::to_owned)));
        assert_eq!(
            read("/** @odoo-module alias=@web/../tests/utils default=false */"),
            some("@web/../tests/utils", Some("false"))
        );
        assert_eq!(read("// @odoo-module alias=web.Widget"), some("web.Widget", None));
        assert_eq!(read("/** @odoo-module alias=a.b**/"), some("a.b", None));
        assert_eq!(read("/* @odoo-module alias=a.b default=0*/"), some("a.b", Some("0")));
        assert_eq!(read("/** @odoo-module ignore alias=a.b */"), None);
        assert_eq!(read("/** @odoo-module default=false alias=a.b */"), None);
        assert_eq!(read("/** @odoo-module alias= */"), None);
        assert_eq!(read("/** @odoo-module **/"), None);
        assert_eq!(read("/** @odoo-module\n   alias=a.b */"), some("a.b", None));
        assert_eq!(read("/* license */\n/** @odoo-module alias=a.b */"), None);
        assert_eq!(read("/*\n    @odoo-module alias=web.Foo */"), None);
        let early = |text: &str| alias(text, true).map(|a| (a.name, a.default));
        assert_eq!(early("/*\n    @odoo-module alias=web.Foo */"), some("web.Foo", None));
        assert_eq!(early("/* @odoo-module alias=a.b */\n@odoo-module"), None);
        assert_eq!(early("/* license */\n/** @odoo-module alias=a.b */"), None);
    }

    #[test]
    fn a_series_reads_its_own_tag() {
        let facts = analyze("/*\n    @odoo-module ignore alias=web.Foo */");
        assert_eq!(facts.annotation(Series::parse("saas~17.1")), Annotation::Module);
        assert_eq!(facts.annotation(Series::parse("saas~17.2")), Annotation::None);
        assert_eq!(facts.annotation(None), Annotation::None);
        let facts = analyze("/*\n    @odoo-module alias=web.Foo */");
        let name = |series: Option<Series>| facts.alias(series).map(|a| a.name.as_str());
        assert_eq!(name(Series::parse("17.0")), Some("web.Foo"));
        assert_eq!(name(Series::parse("18.0")), None);
        assert_eq!(name(None), Some("web.Foo"));
        let ignored = analyze("// @odoo-module ignore");
        assert_eq!(ignored.annotation(Series::parse("16.0")), Annotation::Module);
        assert_eq!(ignored.annotation(None), Annotation::Ignore);
    }

    #[test]
    fn scripts_run_as_es_modules_from_the_transpiler_on() {
        let at = |s: &str| Series::parse(s);
        let (tagged, plain, ignored) = (
            analyze("// @odoo-module"),
            analyze("// x"),
            analyze("// @odoo-module ignore"),
        );
        assert!(!tagged.es_module(at("saas~14.2")));
        assert!(tagged.es_module(at("saas~14.3")));
        assert!(tagged.es_module(None));
        assert!(!plain.es_module(at("16.0")));
        assert!(!plain.es_module(at("17.0")));
        assert!(!plain.es_module(at("saas~17.1")));
        assert!(plain.es_module(at("saas~17.2")));
        assert!(!plain.es_module(None));
        assert!(!ignored.es_module(at("saas~17.2")));
        assert!(ignored.es_module(at("saas~17.1")));
    }

    #[test]
    fn a_series_reads_its_own_part_of_the_alias() {
        let registered = |text: &str, series: &str| {
            let alias = alias(text, false).unwrap();
            alias.registered(Series::parse(series)).map(|(n, p)| (n.to_owned(), p))
        };
        let tests = "/** @odoo-module alias=@web/../tests/utils default=false */";
        assert_eq!(registered(tests, "17.0"), None);
        assert_eq!(
            registered(tests, "saas~17.2"),
            Some(("@web/../tests/utils".to_owned(), true))
        );
        let widget = "/** @odoo-module alias=web.Widget default=true */";
        assert_eq!(registered(widget, "17.0"), Some(("web.Widget".to_owned(), false)));
        assert_eq!(registered(widget, "18.0"), Some(("web.Widget".to_owned(), true)));
        let zero = "/** @odoo-module alias=web.Widget default=0 */";
        assert_eq!(registered(zero, "16.0"), Some(("web.Widget".to_owned(), true)));
        let cut = "/** @odoo-module alias=web.Widget/x default=0 */";
        assert_eq!(registered(cut, "16.0"), Some(("web.Widget".to_owned(), false)));
        let bare = "/** @odoo-module alias=web.Widget */";
        assert_eq!(registered(bare, "20.0"), Some(("web.Widget".to_owned(), false)));
    }

    #[test]
    fn collects_imports_exports_and_defines() {
        let facts = analyze(
            r#"import { a, b as c } from "@web/x";
import d from "./y";
import * as ns from "@web/z";
export { e } from "@web/w";
export * from "@web/v";
export const f = 1;
export default class G {}
odoo.define("@web/legacy", [], function () {});
"#,
        );
        let specifiers: Vec<_> = facts.specifiers.iter().map(|s| s.value.as_str()).collect();
        assert_eq!(specifiers, ["@web/x", "./y", "@web/z", "@web/w", "@web/v"]);
        let names: Vec<_> = facts
            .names
            .iter()
            .map(|n| format!("{}:{}", n.specifier, n.name.value))
            .collect();
        assert_eq!(names, ["@web/x:a", "@web/x:b", "./y:default", "@web/w:e"]);
        assert_eq!(facts.exports, ["f", "default", "e"]);
        assert_eq!(facts.star_exports, ["@web/v"]);
        let names: Vec<_> = facts.defines.iter().map(|d| d.name.as_deref()).collect();
        assert_eq!(names, [Some("@web/legacy")]);
        assert_eq!(
            facts.export_locals,
            [("f".to_owned(), "f".to_owned()), ("default".to_owned(), "G".to_owned())]
        );
        assert_eq!(facts.reexports, [("e".to_owned(), "@web/w".to_owned(), "e".to_owned())]);
        assert_eq!(facts.names[1].local.as_deref(), Some("c"));
        assert!(facts.syntax_error.is_none());
    }

    #[test]
    fn collects_orm_calls_with_literal_names() {
        let facts = analyze(
            r#"this.orm.call("res.partner", "action_x", []);
orm.silent.searchRead("res.users", [], []);
this.env.services.orm.cache({ type: "disk" }).call("res.company", "read", []);
this.orm.call(this.props.resModel, "write", []);
this.orm.call("res.partner", method, []);
this.orm.call(model, method, []);
this.rpc.call("res.partner", "x");
"#,
        );
        let calls: Vec<_> = facts
            .orm_calls
            .iter()
            .map(|c| {
                let method = c.method.as_ref().map_or("", |m| m.value.as_str());
                let model = c.model.as_ref().map_or("", |m| m.value.as_str());
                let col = c.model.as_ref().or(c.method.as_ref()).map_or(0, |s| s.pos.col);
                format!("{col}:{model}:{method}")
            })
            .collect();
        assert_eq!(
            calls,
            [
                "16:res.partner:action_x",
                "24:res.users:",
                "53:res.company:read",
                "37::write",
                "16:res.partner:"
            ]
        );
    }

    #[test]
    fn reads_legacy_rpc_calls_routed_to_call_kw() {
        let facts = analyze(
            r#"this._rpc({ model: "res.partner", method: "read", args: [] });
self._rpc({"model": "res.users", "method": "_private"});
rpc.query({ model: this.modelName, method: "_hidden" });
widget.parent._rpc({ model: "res.company", method: name });
this._rpc({ route: "/web/x", model: "res.partner", method: "read" });
this._rpc({ ...options, model: "res.partner", method: "read" });
this._rpc({ [key]: "x", model: "res.partner", method: "read" });
this._rpc({ model: "res.partner", args: [] });
this._rpc({ model, method });
this._rpc("res.partner", "read");
other.query({ model: "res.partner", method: "read" });
_rpc({ model: "res.partner", method: "read" });
"#,
        );
        let calls: Vec<_> = facts
            .orm_calls
            .iter()
            .map(|c| {
                let show = |s: &Option<Spanned<String>>| {
                    s.as_ref()
                        .map_or(String::new(), |s| format!("{}@{}:{}", s.value, s.pos.line, s.pos.col))
                };
                format!("{}/{}", show(&c.model), show(&c.method))
            })
            .collect();
        assert_eq!(
            calls,
            [
                "res.partner@1:21/read@1:44",
                "res.users@2:22/_private@2:45",
                "/_hidden@3:45",
                "res.company@4:30/",
            ]
        );
    }

    #[test]
    fn reads_the_this_super_calls_of_a_named_patch() {
        let facts = analyze(
            r#"patch(A.prototype, "mod.A", {
    setup() { this._super(...arguments); },
    save: function () { return this._super.apply(this, arguments); },
    get value() { return this._super.call(this); },
    load() {
        const run = () => this._super();
        function nested() { return this._super(); }
        class Inner { m() { this._super(); } }
        return this.other._super();
    },
    arrow: () => this._super(),
    plain() { return super.plain(); },
});
patch(A.prototype, { m() { this._super(); return super.m(); } });
patch(A.prototype, name);
"#,
        );
        let shown: Vec<_> = facts
            .patches
            .iter()
            .map(|p| {
                let supers: Vec<_> = p
                    .supers
                    .iter()
                    .map(|s| format!("{}@{}:{}", s.value, s.pos.line, s.pos.col))
                    .collect();
                (p.named, p.members.join(","), supers.join(" "))
            })
            .collect();
        assert_eq!(
            shown,
            [
                (
                    true,
                    "setup,save,value,load,arrow,plain".to_owned(),
                    "setup@2:20 save@3:37 value@4:31 load@6:32".to_owned()
                ),
                (false, "m".to_owned(), "m@14:56".to_owned()),
            ]
        );
    }

    #[test]
    fn collects_classes_and_prototype_patches() {
        let facts = analyze(
            r#"class A extends B { static s() {} static template = "x.A"; m() {} get g() {} f = 1; }
class C extends mixin(B) {}
patch(A.prototype, { m() { return super.m() + super.g; }, n: 1 });
patch(A, { s() { super.s(); } });
C.template = "x.C";
"#,
        );
        let classes: Vec<_> = facts
            .classes
            .iter()
            .map(|c| (c.name.as_str(), &c.extends, c.members.join(",")))
            .collect();
        assert_eq!(
            classes,
            [
                ("A", &Heritage::Name("B".to_owned()), "m,g,f".to_owned()),
                ("C", &Heritage::Other, String::new())
            ]
        );
        let templates: Vec<_> = facts
            .classes
            .iter()
            .filter_map(|c| c.template.as_ref().map(|t| (t.value.as_str(), t.pos.line)))
            .collect();
        assert_eq!(templates, [("x.A", 1), ("x.C", 5)]);
        assert_eq!(facts.patches.len(), 1);
        assert_eq!(facts.patches[0].target, "A");
        assert_eq!(facts.patches[0].members, ["m", "n"]);
        let supers: Vec<_> = facts.patches[0].supers.iter().map(|s| s.value.as_str()).collect();
        assert_eq!(supers, ["m"]);
    }

    #[test]
    fn reads_the_dependencies_of_each_define() {
        let facts = analyze(
            r#"odoo.define("a.listed", ["web.core", "@web/x", 1], function (require) {
    require("not.read");
});
odoo.define("a.implicit", function (require) {
    "use strict";
    var core = require("web.core");
    x.require("member.call");
    require("two", "args");
    require(`template`);
    require("with space");
    function nested() {
        return require('./sibling');
    }
});
odoo.define(function (require) {
    require("anonymous.dep");
});
odoo.define("a.variable", deps, function (require) {
    require("not.read.either");
});
if (x) {
    odoo.define("nested.statement", function (require) { require("skipped"); });
}
"#,
        );
        let shown: Vec<_> = facts
            .defines
            .iter()
            .map(|d| {
                let deps: Vec<_> = d
                    .deps
                    .iter()
                    .map(|s| format!("{}@{}:{}", s.value, s.pos.line, s.pos.col))
                    .collect();
                (d.name.as_deref(), d.listed, deps.join(" "))
            })
            .collect();
        assert_eq!(
            shown,
            [
                (Some("a.listed"), true, "web.core@1:27 @web/x@1:39".to_owned()),
                (Some("a.implicit"), false, "web.core@6:25 ./sibling@12:25".to_owned()),
                (None, false, "anonymous.dep@16:14".to_owned()),
                (Some("a.variable"), true, String::new()),
            ]
        );
    }

    fn shown(source: &str) -> Vec<String> {
        analyze(source)
            .diags
            .iter()
            .map(|d| format!("{}@{}:{}", d.code, d.pos.line, d.pos.col))
            .collect()
    }

    #[test]
    fn reports_markup_of_a_value_built_at_runtime() {
        let source = r#"markup(this.props.record.data.note);
markup(`<b>${name}</b>`);
owl.markup(x);
markup(...parts);
markup("<b>x</b>");
markup(_t("<b>Hi</b>"));
markup(this.env._t("<b>Hi</b>", "<i>there</i>"));
markup(_t("<b>%s</b>", name));
markup(_t());
markup(`<b>x</b>`);
markup(("<b>" + "x") + "</b>");
markup("<b>" + name + "</b>");
markup`<b>${name}</b>`;
markup();
other.markup(x);
markup(`<b>${_t("x")}</b>`);
markup(`<input ${value ? "checked" : ""}/>`);
markup(value ? "<b>x</b>" : name);
"#;
        assert_eq!(
            shown(source),
            [
                "OD609@1:1",
                "OD609@2:1",
                "OD609@3:5",
                "OD609@4:1",
                "OD609@8:1",
                "OD609@9:1",
                "OD609@12:1",
                "OD609@18:1"
            ]
        );
    }

    #[test]
    fn reports_html_set_from_a_value_built_at_runtime() {
        let source = r#"el.innerHTML = html;
el.outerHTML += row;
this.$el.html(data);
el.innerHTML = "";
el.innerHTML = "<p>" + "</p>";
el.innerHTML = _t("Hi");
el.innerHTML ||= html;
el.textContent = html;
const read = el.innerHTML;
this.$el.html();
this.$el.html("");
el["innerHTML"] = html;
Diff2Html.html(diff, {});
$(el).html(data);
"#;
        assert_eq!(shown(source), ["OD610@1:4", "OD610@2:4", "OD610@3:10", "OD610@14:7"]);
    }

    #[test]
    fn reports_leftovers_unless_eslint_is_told_they_are_meant() {
        let source = r#"console.log(x);
debugger;
console.warn(x);
logger.log(x);
// eslint-disable-next-line no-console
console.log(x);
console.log(x); // eslint-disable-line no-console -- kept
/* eslint-disable-next-line no-debugger */
debugger;
debugger; // eslint-disable-line no-alert, no-debugger
// eslint-disable-next-line no-debugger
console.log(x);
// eslint-disable-next-line -- no-console
console.log(x);
// eslint-disable-next-line no-console-x
console.log(x);
console.log(x); // eslint-disable-line
// eslint-disable-next-line no-alert no-console
console.log(x);
/* eslint-disable
   no-debugger */
console.log(x); debugger;
/* eslint-disable */
console.log(x);
/* eslint-enable no-console */
console.log(x); debugger;
// eslint-enable
console.log(x); debugger;
/* eslint-enable */
debugger;
console.log(x); /* eslint-disable "no-console" -- the rest */ console.log(x);
"#;
        assert_eq!(
            shown(source),
            [
                "OD611@1:1",
                "OD612@2:1",
                "OD611@12:1",
                "OD611@16:1",
                "OD611@19:1",
                "OD611@22:1",
                "OD611@26:1",
                "OD611@28:1",
                "OD612@30:1",
                "OD611@31:1"
            ]
        );
    }

    #[test]
    fn reads_the_owl_heritage_and_bindings() {
        let facts = analyze(
            r#"const { Component, hooks: h, QWeb: Q = null, ...rest } = owl;
let { xml } = owl.tags;
const { Store } = other;
class A extends owl.Component {}
class B extends window.owl.Component {}
"#,
        );
        let bindings: Vec<_> = facts.owl_bindings.iter().map(|(l, n)| format!("{l}={n}")).collect();
        assert_eq!(bindings, ["Component=Component", "h=hooks", "Q=QWeb"]);
        let extends: Vec<_> = facts.classes.iter().map(|c| &c.extends).collect();
        assert_eq!(extends, [&Heritage::Owl("Component".to_owned()), &Heritage::Other]);
    }

    #[test]
    fn reads_the_this_trigger_calls_of_an_instance() {
        let facts = analyze(
            r#"class A extends Component {
    setup() { this.trigger("a"); }
    get value() { return this.trigger.call(this, "b"); }
    onClick = () => this.trigger("c");
    handler = function () { this.trigger("x"); };
    static make() { this.trigger("x"); }
    static field = this.trigger("x");
    static { this.trigger("x"); }
    load() {
        const run = () => this.trigger("d");
        function nested() { this.trigger("x"); }
        class Inner { m() { this.trigger("x"); } }
        this.env.bus.trigger("x");
        trigger("x");
    }
}
"#,
        );
        let shown =
            |c: &JsClass| -> Vec<String> { c.triggers.iter().map(|p| format!("{}:{}", p.line, p.col)).collect() };
        assert_eq!(shown(&facts.classes[0]), ["2:20", "3:31", "4:26", "10:32"]);
        assert_eq!(facts.classes[1].name, "Inner");
        assert_eq!(shown(&facts.classes[1]), ["12:34"]);
    }

    #[test]
    fn reports_the_owl_1_apis() {
        let source = r#"import { hooks, xml, QWeb as Q } from "@odoo/owl";
import { tags } from "@web/other";
const { useState } = owl.hooks;
owl.tags.xml`<div/>`;
const { Component, QWeb, tags: t, utils } = owl;
owl.QWeb.registerComponent("x", X);
owl.Component;
window.owl.hooks;
const { hooks: h } = other;
"#;
        assert_eq!(
            shown(source),
            [
                "OD613@1:10",
                "OD613@1:22",
                "OD613@3:26",
                "OD613@4:5",
                "OD613@5:20",
                "OD613@5:26",
                "OD613@6:5"
            ]
        );
    }

    #[test]
    fn skips_owl_1_assignments_and_presence_tests() {
        let source = r#"owl.hooks = { useState };
owl.tags ||= {};
if (owl.QWeb) {}
if (!(owl.hooks)) {}
if (owl.hooks && x) {}
if (x || owl.hooks) {}
const u = owl.hooks ? owl.hooks.useState : owl.useState;
const v = cond ? a : (x && owl.tags) ? b : c;
x || owl.hooks;
const { useState } = owl.hooks || {};
const h = owl.hooks && y;
owl.hooks.useState = f;
owl.hooks += 1;
"#;
        assert_eq!(
            shown(source),
            [
                "OD613@7:27",
                "OD613@9:10",
                "OD613@10:26",
                "OD613@11:15",
                "OD613@12:5",
                "OD613@13:5"
            ]
        );
    }

    #[test]
    fn reads_the_static_props_and_components_of_a_class() {
        let facts = analyze(
            r#"class A extends Component {
    static props = { title: String, body: { type: String, optional: true }, kind: { optional: false },
        size: { optional: flag }, extra: { ...base }, "some-prop": [String, Number], ...B.props,
        ...super.props, ...other, [key]: String };
    static components = { Card, Other: Panel, Inline: makeIt(), ...B.components, ...super.components,
        ...registry };
}
class B extends Component {
    static props = ["title", "body?", "*", ...A.props, ...rest];
    static get components() { return {}; }
}
class C extends Component {
    static props = standardProps;
}
class D extends Component {}
D.props = ["x"];
D.components = { Card };
Imported.props = { x: String };
class E extends D {
    static props = B.props;
    static components = super.components;
}
"#,
        );
        let props = |c: &JsClass| -> Option<(bool, Vec<String>)> {
            let p = c.props.as_ref()?;
            let items = p.items.iter().map(|i| match i {
                PropItem::Prop { name, required } => format!("{name}{}", if *required { "" } else { "?" }),
                PropItem::Spread(s) => format!("...{s}"),
                PropItem::Alias(s) => format!("={s}"),
                PropItem::Open => "open".to_owned(),
            });
            Some((p.list, items.collect()))
        };
        let components = |c: &JsClass| -> Option<Vec<String>> {
            let items = c.components.as_ref()?.iter().map(|i| match i {
                ComponentItem::Entry { key, binding } => format!("{key}={}", binding.as_deref().unwrap_or("?")),
                ComponentItem::Spread(s) => format!("...{s}"),
                ComponentItem::Alias(s) => format!("={s}"),
                ComponentItem::Open => "open".to_owned(),
            });
            Some(items.collect())
        };
        let c = &facts.classes;
        let a = "title body? kind size? extra? some-prop ...B ...super open open".split(' ');
        assert_eq!(props(&c[0]), Some((false, a.map(str::to_owned).collect())));
        let a = "Card=Card Other=Panel Inline=? ...B ...super open".split(' ');
        assert_eq!(components(&c[0]), Some(a.map(str::to_owned).collect()));
        let b = "title body? * ...A open".split(' ');
        assert_eq!(props(&c[1]), Some((true, b.map(str::to_owned).collect())));
        assert_eq!(components(&c[1]), Some(vec!["open".to_owned()]));
        assert_eq!(props(&c[2]), Some((false, vec!["open".to_owned()])));
        assert_eq!(components(&c[2]), None);
        assert_eq!(props(&c[3]), Some((true, vec!["x".to_owned()])));
        assert_eq!(components(&c[3]), Some(vec!["Card=Card".to_owned()]));
        assert_eq!(props(&c[4]), Some((false, vec!["=B".to_owned()])));
        assert_eq!(components(&c[4]), Some(vec!["=super".to_owned()]));
        let own = StaticWrite {
            binding: "Imported".to_owned(),
            through: vec![],
            member: Static::Props,
            inner: false,
            deep: false,
        };
        assert_eq!(facts.static_writes, [own]);
    }

    #[test]
    fn reads_the_other_writes_of_props_and_components() {
        let facts = analyze(
            r#"A.props.title = { type: String, optional: true };
B.components["Card"] = Card;
C.props.title.optional = true;
delete D.props.title;
E.props.push("x");
Object.assign(F.components, { Card });
patch(G.props, { x: String });
patch(H, { props: {}, components: {}, setup() {} });
I.props ||= {};
patch(J.prototype, { props: 1 });
this.props.onChange();
K.props.title;
Object.keys(L.props);
delete M.other.x;
delete N.props;
Object.assign(O.props.title, { optional: true });
Q.components.Card = Card;
R.components.Card.props.t.optional = 1;
S.components.Card.props = {};
T.components.Card.label = 1;
patch(T2.components.Card.prototype, {});
U.components[k].props.x = 1;
V.components.A.components.B.props.x = 1;
Object.assign(W.components.Card.props, {});
P["props"].x = 1;
"#,
        );
        let writes: Vec<_> = facts
            .static_writes
            .iter()
            .map(|w| {
                let member = if w.member == Static::Props {
                    "props"
                } else {
                    "components"
                };
                let inner = if w.inner { " inner" } else { "" };
                let through: String = w.through.iter().map(|key| format!(">{key}")).collect();
                let deep = if w.deep { " deep" } else { "" };
                format!("{}{through}.{member}{inner}{deep}", w.binding)
            })
            .collect();
        assert_eq!(
            writes,
            [
                "A.props inner",
                "B.components inner",
                "C.props inner deep",
                "D.props inner",
                "E.props inner",
                "F.components inner",
                "G.props inner",
                "H.props",
                "H.components",
                "I.props",
                "N.props",
                "O.props inner deep",
                "Q.components inner",
                "R>Card.props inner deep",
                "S>Card.props",
                "U.components inner deep",
                "V>A>B.props inner",
                "W>Card.props inner",
                "P.props inner"
            ]
        );
    }

    #[test]
    fn reports_the_first_syntax_error() {
        let facts = analyze("const a = ;\n");
        assert_eq!(facts.syntax_error.map(|e| e.pos.line), Some(1));
    }

    #[test]
    fn a_column_counts_characters_and_no_byte_order_mark() {
        let source = "\u{feff}/* \u{e9} */ debugger;\r\n/* \u{1f600} */ console.log(x);\r\n";
        assert_eq!(shown(source), ["OD612@1:9", "OD611@2:9"]);
        let broken = analyze("\u{feff}/* \u{e9}\u{1f600} */ const a = ;\r\n")
            .syntax_error
            .unwrap();
        assert_eq!((broken.pos.line, broken.pos.col), (1, 20));
    }
}
