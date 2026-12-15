//! `async` and `await` where the Python of a series holds them as names, which Ruff's lexer never
//! does: it reserves both at any target.

use std::borrow::Cow;

use ruff_python_ast::name::Name;
use ruff_python_ast::token::{Token, TokenKind, Tokens};
use ruff_python_ast::visitor::transformer::{self, Transformer};
use ruff_python_ast::{self as ast, ExceptHandler, Expr, ModModule, Stmt};
use ruff_python_parser::{Mode, ParseError, parse_module, parse_unchecked};
use ruff_text_size::{Ranged, TextRange, TextSize};

use crate::series::Series;

/// The first series whose floor is Python 3.7, which reserves `async` and `await`: 15.0 asks for
/// `>=3.7` where saas~14.5 asks for `>=3.6`.
pub(crate) const ASYNC_RESERVED: Series = Series { major: 15, minor: 0 };

/// A module and the tokens it was parsed from.
pub struct Parsed {
    pub module: ModModule,
    /// The tokens of the text the parser read, whose `async` and `await` names `names_async` may
    /// have uppercased: read a name back from the source by its range.
    pub tokens: Tokens,
}

/// `src` as a module of `series`, with both words spelled as `src` spells them wherever
/// `names_async` renamed them, so that no fact holds a name the file does not.
pub fn parse(src: &str, series: Option<Series>) -> Result<Parsed, ParseError> {
    let named = names_async(src, series);
    let parsed = parse_module(&named)?;
    let tokens = parsed.tokens().clone();
    let mut module = parsed.into_syntax();
    if named != src {
        Spelling { src }.visit_body(&mut module.body);
    }
    Ok(Parsed { module, tokens })
}

/// `code` as a module of `series` reads it. Where both words are names their tokens are renamed
/// before the parse that counts, in uppercase to keep every offset, which is how a name is read back
/// from `code`. An unknown series takes the names reading, so a finding never rests on a Python the
/// module may not run on.
pub(crate) fn names_async(code: &str, series: Option<Series>) -> Cow<'_, str> {
    let reserved = series.is_some_and(|series| series >= ASYNC_RESERVED);
    if reserved || !(code.contains("async") || code.contains("await")) {
        return Cow::Borrowed(code);
    }
    // Python 3.7 reads a field inside an `async def` as it reads the code around it. Below 15.0 a
    // module may run on it, so code that only this reading parses takes it. When neither parses,
    // the one that gets further shows an error that is not about the fields.
    let alone = renamed(code, true);
    let Some(refused) = alone.refused.filter(|_| alone.field_in_async) else {
        return Cow::Owned(alone.code);
    };
    let around = renamed(code, false);
    let further = around.refused.is_none_or(|at| at > refused);
    Cow::Owned(if further { around.code } else { alone.code })
}

/// `code` with its names renamed, under one reading of the fields of its f-strings.
struct Renamed {
    code: String,
    /// Where the parser meets its first error.
    refused: Option<TextSize>,
    /// Whether a field inside an `async def` holds either word, where the two readings differ.
    field_in_async: bool,
}

/// Python 3.6 compiles each f-string field on its own, which `fields_alone` follows: both words are
/// names there even inside an `async def`. The parser takes the rest of a field for text once it
/// meets a word it refuses, so each pass may uncover the next word of a field. A pass renames at
/// least one, or is the last.
fn renamed(code: &str, fields_alone: bool) -> Renamed {
    let mut code = code.to_owned();
    let mut field_in_async = false;
    loop {
        let parsed = parse_unchecked(&code, Mode::Module.into());
        let mut names = vec![];
        for word in words(parsed.tokens()) {
            field_in_async |= word.in_field && word.in_async;
            if !word.in_async || (fields_alone && word.in_field) {
                names.push(word.range);
            }
        }
        if names.is_empty() {
            let refused = parsed.errors().iter().map(|e| e.location.start()).min();
            return Renamed {
                code,
                refused,
                field_in_async,
            };
        }
        for range in names {
            code[range].make_ascii_uppercase();
        }
    }
}

/// An `async` or `await` the parser reads as a keyword.
struct Word {
    range: TextRange,
    in_async: bool,
    in_field: bool,
}

fn words(tokens: &Tokens) -> Vec<Word> {
    let mut words = vec![];
    let mut scope = AsyncScope::default();
    let mut strings = 0_usize;
    for (i, token) in tokens.iter().enumerate() {
        let in_async = scope.step(token.kind(), tokens.get(i + 1).map(Token::kind));
        match token.kind() {
            TokenKind::FStringStart => strings += 1,
            TokenKind::FStringEnd => strings = strings.saturating_sub(1),
            TokenKind::Async | TokenKind::Await => words.push(Word {
                range: token.range(),
                in_async,
                in_field: strings > 0,
            }),
            _ => {}
        }
    }
    words
}

/// Where Python before 3.7 reserves both words, f-string fields aside: from `async def` through its
/// block, which a nested `async def` does not extend.
#[derive(Default)]
struct AsyncScope {
    indent: usize,
    /// The indent of the open `async def`.
    open: Option<usize>,
    /// Whether the open `async def` has passed a logical newline: its signature sits at its indent
    /// without ending it.
    past_signature: bool,
}

impl AsyncScope {
    /// Moves past a token of `kind`, and says whether both words are reserved at it.
    fn step(&mut self, kind: TokenKind, next: Option<TokenKind>) -> bool {
        match kind {
            TokenKind::Indent => self.indent += 1,
            TokenKind::Dedent => self.indent = self.indent.saturating_sub(1),
            TokenKind::Newline => self.past_signature = true,
            TokenKind::NonLogicalNewline | TokenKind::Comment => {}
            _ => self.code_token(kind, next),
        }
        self.open.is_some()
    }

    fn code_token(&mut self, kind: TokenKind, next: Option<TokenKind>) {
        if self.past_signature && self.open.is_some_and(|indent| self.indent <= indent) {
            self.open = None;
        }
        if self.open.is_none() && kind == TokenKind::Async && next == Some(TokenKind::Def) {
            self.open = Some(self.indent);
            self.past_signature = false;
        }
    }
}

/// `word` where the parser read it as `id` only by the rename. A name the parser normalized differs
/// from `word` by more than case, and a real `ASYNC` does not differ at all.
fn spelled<'a>(word: &'a str, id: &'a str) -> &'a str {
    if word != id && word.eq_ignore_ascii_case(id) {
        word
    } else {
        id
    }
}

/// Puts back the spelling of `src` in a tree parsed from the renamed text, one component at a time
/// in a dotted name. Patterns and type parameters are left out: the Pythons that have them reserve
/// both words.
struct Spelling<'a> {
    src: &'a str,
}

impl Spelling<'_> {
    fn name(&self, id: &mut Name, range: TextRange) {
        let word = spelled(&self.src[range], id);
        if word != id.as_str() {
            *id = Name::new(word);
        }
    }

    fn identifier(&self, identifier: &mut ast::Identifier) {
        self.name(&mut identifier.id, identifier.range);
    }

    /// The parser joins a dotted name without the spaces, tabs, form feeds and line continuations
    /// its range spans, so each component is compared on its own.
    fn dotted(&self, identifier: &mut ast::Identifier) {
        let mut words = self.src[identifier.range]
            .split('.')
            .map(|word| word.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\\'));
        let joined = identifier
            .id
            .split('.')
            .map(|id| words.next().map_or(id, |word| spelled(word, id)))
            .collect::<Vec<_>>()
            .join(".");
        if joined != identifier.id.as_str() {
            identifier.id = Name::new(joined);
        }
    }
}

impl Transformer for Spelling<'_> {
    fn visit_stmt(&self, stmt: &mut Stmt) {
        match stmt {
            Stmt::FunctionDef(def) => self.identifier(&mut def.name),
            Stmt::ClassDef(def) => self.identifier(&mut def.name),
            Stmt::Global(s) => s.names.iter_mut().for_each(|name| self.identifier(name)),
            Stmt::Nonlocal(s) => s.names.iter_mut().for_each(|name| self.identifier(name)),
            Stmt::ImportFrom(s) => s.module.iter_mut().for_each(|module| self.dotted(module)),
            _ => {}
        }
        transformer::walk_stmt(self, stmt);
    }

    fn visit_expr(&self, expr: &mut Expr) {
        match expr {
            Expr::Name(name) => self.name(&mut name.id, name.range),
            Expr::Attribute(attribute) => self.identifier(&mut attribute.attr),
            _ => {}
        }
        transformer::walk_expr(self, expr);
    }

    fn visit_parameter(&self, parameter: &mut ast::Parameter) {
        self.identifier(&mut parameter.name);
        transformer::walk_parameter(self, parameter);
    }

    fn visit_keyword(&self, keyword: &mut ast::Keyword) {
        keyword.arg.iter_mut().for_each(|arg| self.identifier(arg));
        transformer::walk_keyword(self, keyword);
    }

    fn visit_alias(&self, alias: &mut ast::Alias) {
        self.dotted(&mut alias.name);
        alias.asname.iter_mut().for_each(|name| self.identifier(name));
    }

    fn visit_except_handler(&self, handler: &mut ExceptHandler) {
        let ExceptHandler::ExceptHandler(h) = handler;
        h.name.iter_mut().for_each(|name| self.identifier(name));
        transformer::walk_except_handler(self, handler);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMES: Option<Series> = Some(Series { major: 13, minor: 0 });

    fn tree(code: &str, series: Option<Series>) -> String {
        format!(
            "{:?}",
            parse(code, series).unwrap_or_else(|e| panic!("{code}: {e}")).module
        )
    }

    #[test]
    fn no_renamed_word_is_left_in_any_place_a_name_sits() {
        for code in [
            "def async():\n    pass",
            "class async:\n    pass",
            "def f():\n    global async",
            "def f():\n    nonlocal async",
            "from async import a",
            "from a.async import b",
            "x = async",
            "x = a.async",
            "x = f'{async}'",
            "x = a.async.b",
            "def f(async):\n    pass",
            "def f(*async):\n    pass",
            "def f(**async):\n    pass",
            "def f(*, async=1):\n    pass",
            "x = lambda async: 1",
            "f(async=1)",
            "import async",
            "import a.async",
            "import a as async",
            "from a import async",
            "from a import b as async",
            "try:\n    pass\nexcept E as async:\n    pass",
            "import a . async",
            "from a . async import b",
            "from . async import b",
            "from .a . async . c import b",
            "import a .\\\n    async",
            "from a\t.\tasync import b",
        ] {
            for code in [code.to_owned(), code.replace("async", "await")] {
                let tree = tree(&code, NAMES);
                assert!(!tree.contains("ASYNC") && !tree.contains("AWAIT"), "{code}: {tree}");
            }
        }
    }

    #[test]
    fn a_real_uppercase_name_keeps_its_spelling() {
        let tree = tree("ASYNC = async\nx = a.AWAIT\nf(ASYNC=await)", None);
        assert_eq!(tree.matches("\"ASYNC\"").count(), 2, "{tree}");
        assert_eq!(tree.matches("\"AWAIT\"").count(), 1, "{tree}");
        assert_eq!(tree.matches("\"async\"").count(), 1, "{tree}");
        assert_eq!(tree.matches("\"await\"").count(), 1, "{tree}");
    }

    #[test]
    fn a_normalized_name_stays_as_the_parser_reads_it() {
        let tree = tree("\u{FF21}SYNC = async", NAMES);
        assert!(tree.contains("\"ASYNC\""), "{tree}");
    }

    #[test]
    fn a_spaced_dotted_import_names_the_joined_words() {
        let module = parse("import a . async\nfrom a . async import b\n", NAMES)
            .unwrap()
            .module;
        let [Stmt::Import(import), Stmt::ImportFrom(from)] = &module.body[..] else {
            panic!("{module:?}");
        };
        assert_eq!(import.names[0].name.as_str(), "a.async");
        assert_eq!(from.module.as_ref().map(ast::Identifier::as_str), Some("a.async"));
    }

    #[test]
    fn a_real_uppercase_component_keeps_its_spelling() {
        let tree = tree("import ASYNC . async", NAMES);
        assert!(tree.contains("\"ASYNC.async\""), "{tree}");
    }

    #[test]
    fn a_normalized_component_stays_as_the_parser_reads_it() {
        let tree = tree("import \u{FF21}SYNC . async", NAMES);
        assert!(tree.contains("\"ASYNC.async\""), "{tree}");
    }

    #[test]
    fn an_async_def_stays_async() {
        let module = parse("async def f():\n    await a\n", NAMES).unwrap().module;
        let Stmt::FunctionDef(def) = &module.body[0] else {
            panic!("{module:?}");
        };
        assert!(def.is_async);
        assert!(matches!(&def.body[0], Stmt::Expr(s) if s.value.is_await_expr()));
    }

    #[test]
    fn a_coroutine_keeps_its_loops_and_contexts_on_an_unknown_series() {
        let code = "async def f():\n    async for a in b:\n        await a\n    async with c as d:\n        await d\n";
        let module = parse(code, None).unwrap().module;
        let Stmt::FunctionDef(def) = &module.body[0] else {
            panic!("{module:?}");
        };
        assert!(def.is_async);
        assert!(matches!(&def.body[0], Stmt::For(s) if s.is_async));
        assert!(matches!(&def.body[1], Stmt::With(s) if s.is_async));
    }

    #[test]
    fn text_without_a_name_to_rename_parses_as_it_is() {
        for code in ["# async", "x = 'await'", "async def f():\n    pass"] {
            assert_eq!(names_async(code, NAMES), code);
            parse(code, NAMES).unwrap();
        }
    }

    #[test]
    fn every_word_of_a_field_is_a_name_even_in_an_async_def() {
        for code in [
            "f'{g(async=1, await=2)}'",
            "f'{async} {await}'",
            "f'{async + await + async:{await}}'",
            "f'{a:{async}.{await}}'",
            "f'{async!r:>{await}}'",
            "f\"\"\"{\nasync\n} {await}\"\"\"",
            "f'{f\"{async} {await}\"} {async}'",
            "f'{async}' f'{await}'",
            "f'{await (async)}'",
            "rf'{async}\\d{await}'",
        ] {
            for code in [code.to_owned(), format!("async def f():\n    {code}\n    await a")] {
                for series in [NAMES, None] {
                    let tree = tree(&code, series);
                    assert!(!tree.contains("ASYNC") && !tree.contains("AWAIT"), "{code}: {tree}");
                }
                assert!(parse(&code, Some(ASYNC_RESERVED)).is_err(), "{code}");
            }
        }
    }

    #[test]
    fn a_field_only_python_3_7_parses_in_an_async_def_keeps_its_await() {
        let code = "async def f():\n    f'{await a} {await b}'";
        assert_eq!(names_async(code, NAMES), code);
        let after = "x = f'{g(async=1, await=2)}'\nasync def f():\n    f'{await a}'";
        assert_eq!(
            names_async(after, NAMES),
            "x = f'{g(ASYNC=1, AWAIT=2)}'\nasync def f():\n    f'{await a}'"
        );
    }

    #[test]
    fn an_error_elsewhere_leaves_the_fields_to_the_reading_that_reaches_it() {
        let names = "async def f():\n    f'{g(async=1)}'\nprint 'a'";
        assert_eq!(
            names_async(names, NAMES),
            "async def f():\n    f'{g(ASYNC=1)}'\nprint 'a'"
        );
        let reserved = "async def f():\n    f'{await a}'\nprint 'a'";
        assert_eq!(names_async(reserved, NAMES), reserved);
    }

    #[test]
    fn a_field_no_python_parses_is_refused() {
        for code in [
            "async def f():\n    f'{await a} {async}'",
            "f'{await a}'",
            "f'{async async}'",
            "x = f'{async'\nawait = 1",
        ] {
            assert!(parse(code, NAMES).is_err(), "{code}");
        }
    }

    #[test]
    fn an_async_def_after_a_field_stays_async() {
        let code = "x = f'{g(async=1, await=2)}'\nasync def f():\n    await a\n";
        let module = parse(code, NAMES).unwrap().module;
        let Stmt::FunctionDef(def) = &module.body[1] else {
            panic!("{module:?}");
        };
        assert!(def.is_async);
        assert!(matches!(&def.body[0], Stmt::Expr(s) if s.value.is_await_expr()));
    }

    #[test]
    fn both_words_are_reserved_from_the_reserving_series() {
        assert!(parse("async = 1", Some(ASYNC_RESERVED)).is_err());
        assert!(parse("async = 1", NAMES).is_ok());
    }
}
