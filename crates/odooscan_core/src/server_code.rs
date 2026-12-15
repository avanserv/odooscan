//! The Python of data records: the `code` of server actions and crons, read as Odoo compiles it, and
//! the expressions `safe_eval` compiles when something reads them.

use std::mem::replace;

use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{self as ast, ExceptHandler, Expr, ExprContext, Pattern, Stmt};
use ruff_python_parser::{parse_expression, parse_module};
use ruff_text_size::{Ranged, TextRange};
use rustc_hash::FxHashSet;

use crate::async_names::names_async;
use crate::python::capture;
use crate::series::Series;

/// The names the rule reads as holding records of `model_id`. Odoo sets them from 10.0: 9.0 sets
/// `self`, `model`, `obj` and `object` instead, so `records` and `record` are unbound there.
const FROM_MODEL_ID: [&str; 3] = ["model", "records", "record"];

/// What `read` finds in code, at byte offsets into it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ServerCode {
    /// Why `compile()` refuses the code, and where.
    pub error: Option<(String, usize)>,
    /// The method of each call on one of `FROM_MODEL_ID`.
    pub calls: Vec<(String, usize)>,
}

pub fn read(code: &str, series: Option<Series>) -> ServerCode {
    let refused = |message, at: TextRange| ServerCode {
        error: Some((message, at.start().to_usize())),
        calls: vec![],
    };
    let parsed = match parse_module(&names_async(code, series)) {
        Ok(parsed) => parsed,
        Err(e) => return refused(e.error.to_string(), e.location),
    };
    let mut walk = Walk::default();
    walk.visit_body(&parsed.syntax().body);
    if let Some((message, at)) = walk.error {
        return refused(message.to_owned(), at);
    }
    let bound = walk.bound;
    let trusted = walk.calls.into_iter().filter(|c| !bound.contains(c.receiver));
    ServerCode {
        error: None,
        calls: trusted
            .map(|c| (spelled(code, c.method), c.method.start().to_usize()))
            .collect(),
    }
}

/// `method` as Odoo looks it up: the parser's name, which is normalized as Python normalizes it, but
/// the word in `code` where `names_async` renamed it, which no finding may quote.
fn spelled(code: &str, method: &ast::Identifier) -> String {
    let word = &code[method.range()];
    let renamed = matches!(word, "async" | "await");
    if renamed { word } else { method.as_str() }.to_owned()
}

/// Why `compile()` in `eval` mode refuses `text`, which it takes stripped, and where.
pub fn expression_error(text: &str, series: Option<Series>) -> Option<(String, usize)> {
    let parsed = match parse_expression(&names_async(text, series)) {
        Ok(parsed) => parsed,
        Err(e) => return Some((e.error.to_string(), e.location.start().to_usize())),
    };
    let mut walk = Walk::default();
    walk.visit_expr(parsed.expr());
    walk.error
        .map(|(message, at)| (message.to_owned(), at.start().to_usize()))
}

struct Call<'a> {
    receiver: &'a str,
    method: &'a ast::Identifier,
}

#[derive(Clone, Copy, Default)]
struct Place {
    in_function: bool,
    in_loop: bool,
    /// Whether an `await` compiles: in the body of an `async def`, or in a generator expression of
    /// any function.
    awaits: bool,
}

/// What the parser leaves to `compile()`, and the names the code binds. Python binds a name for its
/// whole scope, so a binding silences a receiver wherever it sits, before the call or after it.
#[derive(Default)]
struct Walk<'a> {
    place: Place,
    /// The depth of `try` bodies, whose handlers may expect the call to fail.
    guarded: usize,
    error: Option<(&'static str, TextRange)>,
    bound: FxHashSet<&'a str>,
    calls: Vec<Call<'a>>,
}

impl<'a> Walk<'a> {
    fn refuse(&mut self, message: &'static str, at: TextRange) {
        self.error.get_or_insert((message, at));
    }

    fn body_in(&mut self, place: Place, body: &'a [Stmt]) {
        let outer = replace(&mut self.place, place);
        self.visit_body(body);
        self.place = outer;
    }

    fn check_placement(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Return(_) if !self.place.in_function => self.refuse("'return' outside function", stmt.range()),
            Stmt::Break(_) if !self.place.in_loop => self.refuse("'break' outside loop", stmt.range()),
            Stmt::Continue(_) if !self.place.in_loop => self.refuse("'continue' not properly in loop", stmt.range()),
            _ => {}
        }
    }

    fn check_suspension(&mut self, expr: &Expr) {
        let Place {
            in_function, awaits, ..
        } = self.place;
        let message = match expr {
            Expr::Yield(_) if !in_function => "'yield' outside function",
            Expr::YieldFrom(_) if !in_function => "'yield from' outside function",
            Expr::Await(_) if !in_function => "'await' outside function",
            Expr::Await(_) if !awaits => "'await' outside async function",
            _ => return,
        };
        self.refuse(message, expr.range());
    }

    fn bind_statement(&mut self, stmt: &'a Stmt) {
        let names: &'a [ast::Identifier] = match stmt {
            Stmt::FunctionDef(s) => std::slice::from_ref(&s.name),
            Stmt::ClassDef(s) => std::slice::from_ref(&s.name),
            Stmt::Global(s) => &s.names,
            Stmt::Nonlocal(s) => &s.names,
            _ => &[],
        };
        self.bound.extend(names.iter().map(ast::Identifier::as_str));
    }

    /// Decorators, defaults and annotations run in the enclosing scope, so only the body moves.
    fn function(&mut self, def: &'a ast::StmtFunctionDef) {
        for decorator in &def.decorator_list {
            self.visit_decorator(decorator);
        }
        if let Some(type_params) = &def.type_params {
            self.visit_type_params(type_params);
        }
        self.visit_parameters(&def.parameters);
        if let Some(returns) = &def.returns {
            self.visit_annotation(returns);
        }
        let place = Place {
            in_function: true,
            in_loop: false,
            awaits: def.is_async,
        };
        self.body_in(place, &def.body);
    }

    fn class(&mut self, def: &'a ast::StmtClassDef) {
        for decorator in &def.decorator_list {
            self.visit_decorator(decorator);
        }
        if let Some(type_params) = &def.type_params {
            self.visit_type_params(type_params);
        }
        if let Some(arguments) = &def.arguments {
            self.visit_arguments(arguments);
        }
        self.body_in(Place::default(), &def.body);
    }

    fn loop_body(&mut self, body: &'a [Stmt]) {
        let place = Place {
            in_loop: true,
            ..self.place
        };
        self.body_in(place, body);
    }

    fn try_statement(&mut self, stmt: &'a ast::StmtTry) {
        self.guarded += 1;
        self.visit_body(&stmt.body);
        self.guarded -= 1;
        for handler in &stmt.handlers {
            self.visit_except_handler(handler);
        }
        self.visit_body(&stmt.orelse);
        self.visit_body(&stmt.finalbody);
    }

    fn lambda(&mut self, lambda: &'a ast::ExprLambda) {
        if let Some(parameters) = &lambda.parameters {
            self.visit_parameters(parameters);
        }
        let place = Place {
            in_function: true,
            awaits: false,
            ..self.place
        };
        let outer = replace(&mut self.place, place);
        self.visit_expr(&lambda.body);
        self.place = outer;
    }

    /// The first iterable runs in the enclosing scope. The rest runs in a generator of its own,
    /// which an `await` makes asynchronous even in a plain function.
    fn generator(&mut self, generator: &'a ast::ExprGenerator) {
        let [first, rest @ ..] = &generator.generators[..] else {
            return;
        };
        self.visit_expr(&first.iter);
        let place = Place {
            awaits: self.place.in_function,
            ..self.place
        };
        let outer = replace(&mut self.place, place);
        self.visit_expr(&first.target);
        first.ifs.iter().for_each(|test| self.visit_expr(test));
        rest.iter()
            .for_each(|comprehension| self.visit_comprehension(comprehension));
        self.visit_expr(&generator.elt);
        self.place = outer;
    }

    /// Python below 3.14 never compiles the annotation of a local variable, so what it holds may
    /// not stop the code.
    fn local_annotation(&mut self, assign: &'a ast::StmtAnnAssign) {
        if let Some(value) = &assign.value {
            self.visit_expr(value);
        }
        let error = self.error;
        self.visit_annotation(&assign.annotation);
        self.error = error;
        self.visit_expr(&assign.target);
    }

    fn call(&mut self, call: &'a ast::ExprCall) {
        let Expr::Attribute(attribute) = &*call.func else {
            return;
        };
        let Expr::Name(receiver) = &*attribute.value else {
            return;
        };
        if self.guarded == 0 && FROM_MODEL_ID.contains(&receiver.id.as_str()) {
            self.calls.push(Call {
                receiver: receiver.id.as_str(),
                method: &attribute.attr,
            });
        }
    }
}

impl<'a> Visitor<'a> for Walk<'a> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        self.check_placement(stmt);
        self.bind_statement(stmt);
        match stmt {
            Stmt::FunctionDef(def) => self.function(def),
            Stmt::ClassDef(def) => self.class(def),
            Stmt::For(s) => {
                self.visit_expr(&s.iter);
                self.visit_expr(&s.target);
                self.loop_body(&s.body);
                self.visit_body(&s.orelse);
            }
            Stmt::While(s) => {
                self.visit_expr(&s.test);
                self.loop_body(&s.body);
                self.visit_body(&s.orelse);
            }
            Stmt::Try(s) => self.try_statement(s),
            Stmt::AnnAssign(s) if self.place.in_function => self.local_annotation(s),
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        self.check_suspension(expr);
        match expr {
            Expr::Name(name) if name.ctx != ExprContext::Load => {
                self.bound.insert(name.id.as_str());
            }
            Expr::Call(call) => self.call(call),
            Expr::Lambda(lambda) => return self.lambda(lambda),
            Expr::Generator(generator) => return self.generator(generator),
            _ => {}
        }
        visitor::walk_expr(self, expr);
    }

    fn visit_parameter(&mut self, parameter: &'a ast::Parameter) {
        self.bound.insert(parameter.name.as_str());
        visitor::walk_parameter(self, parameter);
    }

    fn visit_except_handler(&mut self, handler: &'a ExceptHandler) {
        let ExceptHandler::ExceptHandler(h) = handler;
        self.bound.extend(h.name.as_ref().map(ast::Identifier::as_str));
        visitor::walk_except_handler(self, handler);
    }

    fn visit_alias(&mut self, alias: &'a ast::Alias) {
        let name = alias.asname.as_ref().unwrap_or(&alias.name).as_str();
        self.bound.extend(name.split('.').next());
    }

    fn visit_pattern(&mut self, pattern: &'a Pattern) {
        self.bound.extend(capture(pattern).map(ast::Identifier::as_str));
        visitor::walk_pattern(self, pattern);
    }

    fn visit_type_param(&mut self, type_param: &'a ast::TypeParam) {
        self.bound.insert(type_param.name().as_str());
        visitor::walk_type_param(self, type_param);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::async_names::ASYNC_RESERVED;

    const RESERVED: Option<Series> = Some(ASYNC_RESERVED);
    const NAMES: Option<Series> = Some(Series { major: 14, minor: 5 });
    /// What a name followed by a token that cannot continue it gives, unlike a word still reserved.
    const STRAY_TOKEN: &str = "Simple statements must be separated by newlines or semicolons";

    fn methods(code: &str) -> Vec<String> {
        let read = read(code, RESERVED);
        assert_eq!(read.error, None, "{code}");
        read.calls.into_iter().map(|(method, _)| method).collect()
    }

    fn error(code: &str) -> (String, usize) {
        read(code, RESERVED).error.unwrap_or_else(|| panic!("{code}"))
    }

    #[test]
    fn reads_the_calls_of_each_trusted_name_at_the_method() {
        let code = "model.a()\nrecords.b(1)\nif record:\n    record.c(x=2)\n";
        assert_eq!(
            read(code, RESERVED).calls,
            [("a".to_owned(), 6), ("b".to_owned(), 18), ("c".to_owned(), 45)]
        );
    }

    #[test]
    fn a_nested_def_sees_the_names_of_the_code() {
        assert_eq!(methods("def run():\n    model.a()\nrun()"), ["a"]);
        assert_eq!(methods("f = lambda: model.a()"), ["a"]);
        assert_eq!(methods("x = f'{model.a()}'"), ["a"]);
    }

    #[test]
    fn a_binding_silences_its_name_in_any_order() {
        for code in [
            "model = env['a']\nmodel.b()",
            "model.b()\nmodel = env['a']",
            "def run():\n    model = env['a']\n    model.b()\nmodel.c()",
            "for model in x:\n    pass\nmodel.b()",
            "[model.b() for model in x]",
            "model |= x\nmodel.b()",
            "model += x\nmodel.b()",
            "del model\nmodel.b()",
            "(model := x).b()\nmodel.b()",
            "with x as model:\n    model.b()",
            "a, *model = x\nmodel.b()",
            "def run(model):\n    pass\nmodel.b()",
            "def run(*model):\n    pass\nmodel.b()",
            "def run(**model):\n    pass\nmodel.b()",
            "def run(a, /, model=1):\n    pass\nmodel.b()",
            "(lambda model: 1)\nmodel.b()",
            "def model():\n    pass\nmodel.b()",
            "class model:\n    pass\nmodel.b()",
            "import model\nmodel.b()",
            "import model.a\nmodel.b()",
            "import a as model\nmodel.b()",
            "from a import model\nmodel.b()",
            "from a import b as model\nmodel.b()",
            "try:\n    pass\nexcept E as model:\n    pass\nmodel.b()",
            "global model\nmodel.b()",
            "def run():\n    nonlocal model\nmodel.b()",
            "match x:\n    case model:\n        pass\nmodel.b()",
            "match x:\n    case [*model]:\n        pass\nmodel.b()",
            "match x:\n    case {**model}:\n        pass\nmodel.b()",
            "match x:\n    case [a] as model:\n        pass\nmodel.b()",
            "def run[model]():\n    pass\nmodel.b()",
            "type model = int\nmodel.b()",
        ] {
            assert_eq!(methods(code), [""; 0], "{code}");
        }
    }

    #[test]
    fn a_binding_leaves_the_other_names_alone() {
        assert_eq!(methods("model = x\nmodel.a()\nrecords.b()"), ["b"]);
        assert_eq!(methods("for record in records:\n    record.a()\nrecords.b()"), ["b"]);
    }

    #[test]
    fn only_a_bare_trusted_name_is_a_receiver() {
        for code in [
            "env['a'].b()",
            "model.sudo().b()",
            "model.env.b()",
            "self.model.b()",
            "other.b()",
            "b()",
            "model.b",
            "x = model",
        ] {
            let found = methods(code);
            assert!(found.is_empty() || found == ["sudo"], "{code}");
        }
    }

    #[test]
    fn a_try_body_is_silent_but_its_other_blocks_are_not() {
        assert_eq!(methods("try:\n    model.a()\nexcept E:\n    pass"), [""; 0]);
        assert_eq!(
            methods("try:\n    if x:\n        model.a()\nfinally:\n    pass"),
            [""; 0]
        );
        assert_eq!(
            methods("try:\n    pass\nexcept E:\n    model.a()\nelse:\n    model.b()\nfinally:\n    model.c()"),
            ["a", "b", "c"]
        );
    }

    #[test]
    fn a_try_body_still_binds_and_compiles() {
        assert_eq!(methods("try:\n    model = x\nexcept E:\n    pass\nmodel.a()"), [""; 0]);
        assert_eq!(
            error("try:\n    return\nexcept E:\n    pass").0,
            "'return' outside function"
        );
    }

    #[test]
    fn refuses_what_the_parser_refuses() {
        assert_eq!(error("model.a(").1, 8);
        assert!(read("a\n    b", RESERVED).error.is_some());
        assert!(read("print 'a'", RESERVED).error.is_some());
    }

    #[test]
    fn refuses_what_only_compile_refuses() {
        for (code, message, at) in [
            ("return", "'return' outside function", 0),
            ("if a:\n    return 1", "'return' outside function", 10),
            ("class A:\n    return", "'return' outside function", 13),
            (
                "def f():\n    class A:\n        return",
                "'return' outside function",
                30,
            ),
            ("yield", "'yield' outside function", 0),
            ("x = yield 1", "'yield' outside function", 4),
            ("yield from a", "'yield from' outside function", 0),
            ("await a", "'await' outside function", 0),
            ("def f(a=(yield)):\n    pass", "'yield' outside function", 9),
            ("break", "'break' outside loop", 0),
            ("continue", "'continue' not properly in loop", 0),
            ("for a in b:\n    pass\nelse:\n    break", "'break' outside loop", 31),
            (
                "while a:\n    pass\nelse:\n    continue",
                "'continue' not properly in loop",
                28,
            ),
            ("for a in b:\n    def f():\n        break", "'break' outside loop", 33),
            ("for a in b:\n    class A:\n        break", "'break' outside loop", 33),
        ] {
            assert_eq!(error(code), (message.to_owned(), at), "{code}");
        }
    }

    #[test]
    fn refuses_an_await_whose_innermost_function_is_not_async() {
        for code in [
            "def f():\n    await a",
            "lambda: await a",
            "async def f():\n    def g():\n        await a",
            "async def f():\n    lambda: await a",
            "async def f():\n    async def g():\n        pass\n    def h():\n        await a",
            "def f():\n    [await b for b in c]",
            "def f():\n    {await b for b in c}",
            "def f():\n    {1: await b for b in c}",
            "def f():\n    (b for b in await c)",
            "def f():\n    (lambda: await b for b in c)",
            "def f():\n    def g(b=await a):\n        pass",
            "def f():\n    b: int = await a",
            "def f():\n    b[await a]: int = 1",
        ] {
            let at = code.find("await").unwrap();
            assert_eq!(error(code), ("'await' outside async function".to_owned(), at), "{code}");
        }
        for code in [
            "async def f():\n    class A:\n        await a",
            "def f():\n    class A:\n        b: await a = 1",
            "b: await a = 1",
            "(await b for b in c)",
        ] {
            assert_eq!(error(code).0, "'await' outside function", "{code}");
        }
    }

    #[test]
    fn accepts_an_await_compile_accepts() {
        for code in [
            "async def f():\n    async def g():\n        pass\n    await a",
            "async def f():\n    def g(b=await a):\n        pass",
            "async def f():\n    @b(await a)\n    def g():\n        pass",
            "async def f():\n    class A(await a):\n        pass",
            "async def f():\n    lambda b=await a: b",
            "async def f():\n    [await b for b in await c]",
            "async def f():\n    (b for b in await c)",
            "def f():\n    (await b for b in c)",
            "def f():\n    (b for b in c if await b)",
            "def f():\n    (d for b in c for d in await b)",
            "def f():\n    ((b for b in await c) for d in e)",
            "lambda: (await b for b in c)",
        ] {
            assert_eq!(read(code, RESERVED), ServerCode::default(), "{code}");
            // Below 15.0 `await` takes no operand outside an `async def`.
            let below = read(code, NAMES).error.is_none();
            assert_eq!(below, code.starts_with("async def"), "{code}");
        }
    }

    #[test]
    fn a_local_annotation_holds_no_error_but_still_binds_and_calls() {
        for code in [
            "def f():\n    b: await a = 1",
            "def f():\n    b.c: await a",
            "def f():\n    b: (lambda: await a) = 1",
        ] {
            assert_eq!(read(code, RESERVED).error, None, "{code}");
        }
        assert_eq!(methods("def f():\n    model: int = 1\nmodel.a()"), [""; 0]);
        assert_eq!(methods("def f():\n    b: int = model.a()"), ["a"]);
        let code = "def f():\n    b: int = await a\n    c: await d = 1";
        assert_eq!(error(code).1, 22);
    }

    #[test]
    fn accepts_what_compile_accepts() {
        for code in [
            "",
            "# a comment",
            "def f():\n    return 1",
            "def f():\n    yield 1",
            "async def f():\n    await a",
            "f = lambda: (yield)",
            "for a in b:\n    break\nelse:\n    pass",
            "while a:\n    if b:\n        continue",
            "for a in b:\n    try:\n        pass\n    finally:\n        continue",
            "def f():\n    for a in b:\n        break\n    return a",
            "action = {'type': 'ir.actions.act_window'}",
        ] {
            assert_eq!(read(code, RESERVED), ServerCode::default(), "{code}");
        }
    }

    #[test]
    fn an_expression_takes_no_statement_and_ends_with_its_line() {
        for text in ["a\n+ b", "a\nb", "x = 1", "import a", "return", "a;", "", "a +"] {
            assert!(expression_error(text, RESERVED).is_some(), "{text}");
        }
        assert_eq!(expression_error("a\n+ b", RESERVED).map(|(_, at)| at), Some(2));
        assert_eq!(expression_error("x = 1", RESERVED).map(|(_, at)| at), Some(2));
    }

    #[test]
    fn an_expression_refuses_what_only_compile_refuses() {
        for (text, message, at) in [
            ("(yield)", "'yield' outside function", 1),
            ("a + (yield from b)", "'yield from' outside function", 5),
            ("f(await a)", "'await' outside function", 2),
        ] {
            assert_eq!(
                expression_error(text, RESERVED),
                Some((message.to_owned(), at)),
                "{text}"
            );
        }
    }

    #[test]
    fn an_expression_may_run_over_lines_in_brackets() {
        for text in [
            "a",
            "'Report - %s' % (object.name)",
            "(a\n+ b)",
            "[\n    a,\n    b,\n]",
            "f(\n    a\n)",
            "a if b else c",
            "(x := 1)",
            "lambda: (yield)",
            "# a comment\na",
            "a # a comment",
        ] {
            assert_eq!(expression_error(text, RESERVED), None, "{text}");
        }
    }

    #[test]
    fn both_words_are_names_below_the_reserving_series() {
        for code in [
            "async = 1",
            "await = 1",
            "f(async=True)",
            "a.async",
            "f'{async}'",
            "async def f():\n    await a\nasync = 1",
            "async def f(): await a\nasync = 1",
            "async def f(\n    a,\n):\n    await a\nawait = 1",
            "class A:\n    async def f(self):\n        await a\n    await = 1",
            "async def f():\n    async def g():\n        await a\n    await b\nasync = 1",
            "async def f():\n    await a\n# a comment\n    await b\nasync = 1",
            "'async'",
            "# await",
            "é = async",
        ] {
            for series in [NAMES, None] {
                assert_eq!(read(code, series).error, None, "{code}");
            }
        }
    }

    #[test]
    fn both_words_stay_keywords_in_an_async_def_below_the_reserving_series() {
        for code in [
            "async def f():\n    async = 1",
            "async def f(): async = 1",
            "async def f(a=async):\n    pass",
        ] {
            let message = read(code, NAMES).error.map(|(message, _)| message);
            assert!(message.is_some_and(|m| m != STRAY_TOKEN), "{code}");
        }
    }

    #[test]
    fn an_f_string_field_reads_both_words_as_names_below_the_reserving_series() {
        let calls = "x = f'{model.async(await=1)}'";
        let nested = "async def f():\n    def g():\n        return f'{await (a)}'";
        for series in [NAMES, None] {
            assert_eq!(read(calls, series).calls, [("async".to_owned(), 13)]);
            assert_eq!(read(nested, series).error, None);
            for code in [
                "async def f():\n    def g():\n        await a",
                "async def f():\n    def g():\n        return f'{await a}'",
            ] {
                let message = read(code, series).error.map(|(message, _)| message);
                assert_eq!(message.as_deref(), Some("'await' outside async function"), "{code}");
            }
        }
        assert!(read(calls, RESERVED).error.is_some());
        assert!(read(nested, RESERVED).error.is_some());
    }

    #[test]
    fn a_name_takes_no_operand_below_the_reserving_series() {
        for code in ["await a", "async a", "async def f():\n    await a\nawait b\nawait c"] {
            let message = read(code, NAMES).error.map(|(message, _)| message);
            assert_eq!(message.as_deref(), Some(STRAY_TOKEN), "{code}");
        }
    }

    #[test]
    fn a_call_quotes_the_word_the_code_holds() {
        let code = "model.async()\nrecords.await()";
        for series in [NAMES, None] {
            let expected = [("async".to_owned(), 6), ("await".to_owned(), 22)];
            assert_eq!(read(code, series).calls, expected);
        }
    }

    #[test]
    fn a_call_keeps_any_other_name_as_the_parser_reads_it() {
        assert_eq!(read("model.ASYNC()", NAMES).calls, [("ASYNC".to_owned(), 6)]);
        assert_eq!(read("model.\u{FF41}()", NAMES).calls, [("a".to_owned(), 6)]);
    }

    #[test]
    fn a_refused_code_quotes_no_renamed_word() {
        for code in [
            "async async",
            "await await",
            "async.",
            "f(async",
            "def async(",
            "def f(async, async",
            "import async.",
            "return async",
            "class async",
            "async: int = (",
        ] {
            let (message, _) = read(code, NAMES).error.unwrap_or_else(|| panic!("{code}"));
            assert!(
                !message.contains("ASYNC") && !message.contains("AWAIT"),
                "{code}: {message}"
            );
        }
    }

    #[test]
    fn a_name_keeps_the_offsets_of_what_follows() {
        assert_eq!(read("async = model.a()", NAMES).calls, [("a".to_owned(), 14)]);
        assert_eq!(read("async = (", NAMES).error.map(|(_, at)| at), Some(9));
    }

    #[test]
    fn both_words_are_reserved_from_the_reserving_series() {
        for code in ["async = 1", "await = 1", "a.async"] {
            assert!(read(code, RESERVED).error.is_some(), "{code}");
            assert!(read(code, Series::parse("19.0")).error.is_some(), "{code}");
        }
    }

    #[test]
    fn an_expression_reads_both_words_by_series() {
        for text in ["async + '.pdf'", "f(await=1)", "a.async"] {
            assert_eq!(expression_error(text, NAMES), None, "{text}");
            assert_eq!(expression_error(text, None), None, "{text}");
            assert!(expression_error(text, RESERVED).is_some(), "{text}");
        }
        assert!(expression_error("await a", NAMES).is_some());
    }

    #[test]
    fn a_refused_code_makes_no_calls() {
        assert!(read("model.a()\nreturn", RESERVED).calls.is_empty());
        assert!(read("model.a()\n(", RESERVED).calls.is_empty());
    }
}
