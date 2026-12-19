//! How the facts of a file are written out and read back, where serde alone does not do: a word of
//! one of the scanner's own tables, and a fix. The facts are meant for a positional format, which
//! names no field, so no type they reach may skip one.

use std::fmt;
use std::marker::PhantomData;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::fix::{Edit, Fix, Shared};
use crate::python::RENAMED_METHODS;
use crate::rules::RULES;
use crate::xml::{CALENDAR_FIELD_ATTRS, MODIFIERS};

/// A word of one of the scanner's own tables. Serde's derive takes a field spelled `&'static str` to
/// borrow from what it reads, even under `with`, so that only `'static` input would do. It knows
/// such a field by its spelling, which this alias hides.
pub(crate) type Known = &'static str;

/// One of the tables. A field names its own, so that a word of another is refused: `rules::rule`
/// panics on a code that no rule has.
pub(crate) trait Table {
    /// What its words are, for the error that refuses any other.
    const WORDS: &str;

    fn words() -> impl Iterator<Item = Known>;
}

pub(crate) struct Codes;

impl Table for Codes {
    const WORDS: &str = "a rule code";

    fn words() -> impl Iterator<Item = Known> {
        RULES.iter().map(|r| r.code)
    }
}

pub(crate) struct Methods;

impl Table for Methods {
    const WORDS: &str = "a renamed method";

    fn words() -> impl Iterator<Item = Known> {
        RENAMED_METHODS.into_iter()
    }
}

pub(crate) struct Modifiers;

impl Table for Modifiers {
    const WORDS: &str = "a view modifier";

    fn words() -> impl Iterator<Item = Known> {
        MODIFIERS.into_iter()
    }
}

pub(crate) struct CalendarAttrs;

impl Table for CalendarAttrs {
    const WORDS: &str = "a calendar attribute";

    fn words() -> impl Iterator<Item = Known> {
        CALENDAR_FIELD_ATTRS.into_iter()
    }
}

/// A word of the table `T` as serde reads it.
struct Word<T>(Known, PhantomData<T>);

impl<'de, T: Table> Deserialize<'de> for Word<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_str(Lookup(PhantomData))
    }
}

/// Finds the table's own copy of a word. One it does not hold comes from another scanner, so it is
/// refused rather than leaked.
struct Lookup<T>(PhantomData<T>);

impl<T: Table> de::Visitor<'_> for Lookup<T> {
    type Value = Word<T>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(T::WORDS)
    }

    fn visit_str<E: de::Error>(self, word: &str) -> Result<Word<T>, E> {
        let found = T::words().find(|w| *w == word).map(|w| Word(w, PhantomData));
        found.ok_or_else(|| E::invalid_value(de::Unexpected::Str(word), &self))
    }
}

/// `with` for one word of the table `T`.
pub(crate) struct One<T>(PhantomData<T>);

impl<T: Table> One<T> {
    pub fn serialize<S: Serializer>(word: &str, s: S) -> Result<S::Ok, S::Error> {
        word.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Known, D::Error> {
        Ok(Word::<T>::deserialize(d)?.0)
    }
}

/// `with` for a list of words.
pub(crate) struct List<T>(PhantomData<T>);

impl<T: Table> List<T> {
    pub fn serialize<S: Serializer>(words: &[Known], s: S) -> Result<S::Ok, S::Error> {
        words.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Known>, D::Error> {
        let words = Vec::<Word<T>>::deserialize(d)?;
        Ok(words.into_iter().map(|w| w.0).collect())
    }
}

/// `with` for a list of pairs whose first item is a word.
pub(crate) struct Firsts<T>(PhantomData<T>);

impl<T: Table> Firsts<T> {
    pub fn serialize<I: Serialize, S: Serializer>(pairs: &[(Known, I)], s: S) -> Result<S::Ok, S::Error> {
        pairs.serialize(s)
    }

    pub fn deserialize<'de, I: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<Vec<(Known, I)>, D::Error> {
        let pairs = Vec::<(Word<T>, I)>::deserialize(d)?;
        Ok(pairs.into_iter().map(|(w, item)| (w.0, item)).collect())
    }
}

/// `with` for a list of pairs whose second item may be a word.
pub(crate) struct Seconds<T>(PhantomData<T>);

impl<T: Table> Seconds<T> {
    pub fn serialize<I: Serialize, S: Serializer>(pairs: &[(I, Option<Known>)], s: S) -> Result<S::Ok, S::Error> {
        pairs.serialize(s)
    }

    pub fn deserialize<'de, I: Deserialize<'de>, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Vec<(I, Option<Known>)>, D::Error> {
        let pairs = Vec::<(I, Option<Word<T>>)>::deserialize(d)?;
        Ok(pairs.into_iter().map(|(item, w)| (item, w.map(|w| w.0))).collect())
    }
}

/// `with` for the fix of a finding, as `(edits, shared)`: `Fix` itself leaves an absent `shared` out
/// of the JSON report, which a positional format could not read back.
pub(crate) mod fix {
    use super::*;

    pub fn serialize<S: Serializer>(fix: &Option<Fix>, s: S) -> Result<S::Ok, S::Error> {
        fix.as_ref().map(|f| (&f.edits, &f.shared)).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Fix>, D::Error> {
        let parts = Option::<(Vec<Edit>, Option<Shared>)>::deserialize(d)?;
        Ok(parts.map(|(edits, shared)| Fix { edits, shared }))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fmt::Debug;
    use std::path::{Path, PathBuf};

    use regex::Regex;
    use serde::de::DeserializeOwned;

    use super::*;
    use crate::facts::{
        ArchEmptied, ArchModifier, ArchSubview, ArchValued, DeleteFact, FlowEdge, FlowOrigin, FlowTarget, JsFacts, Pos,
        PyFacts, RawDiag, Safe, Signature, Spanned, Step,
    };
    use crate::manifest;
    use crate::project::{self, SourceFile};
    use crate::rules::Severity;
    use crate::taint::TaintTable;

    fn copy<T: Serialize + DeserializeOwned>(value: &T) -> Result<T, postcard::Error> {
        postcard::from_bytes(&postcard::to_stdvec(value)?)
    }

    /// Holds `value` to what it reads back as. Debug prints every field, so it needs no type to be
    /// comparable and leaves none out.
    pub(crate) fn assert_kept<T: Serialize + DeserializeOwned + Debug>(what: &Path, value: &T) {
        let what = what.display();
        let read = copy(value).unwrap_or_else(|e| panic!("{what}: {e}"));
        let (before, after) = (format!("{value:#?}"), format!("{read:#?}"));
        let differing = before.lines().zip(after.lines()).find(|(b, a)| b != a);
        assert!(before == after, "{what}: {differing:?}");
    }

    fn edit(start: usize) -> Edit {
        Edit {
            start,
            end: start + 3,
            expected: "_cr".to_owned(),
            replacement: "env.cr".to_owned(),
        }
    }

    fn assert_files_kept<T: Serialize + DeserializeOwned + Debug>(files: &[SourceFile<T>]) {
        for file in files {
            assert_kept(&file.path, &file.facts);
            assert_kept(&file.path, &file.suppressions);
            assert_kept(&file.path, &file.mentions);
        }
    }

    #[test]
    fn the_facts_of_the_fixtures_read_back_as_written() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        // As tests/fixtures.rs names them, for bad_sale/controllers/configured.py.
        let mut taint = TaintTable::default();
        taint.source("lib.read_form").unwrap();
        taint.sink("OD701", "lib.run_query").unwrap();
        taint.sanitizer("lib.clean_term").unwrap();
        let found = project::load(&[root.join("custom")], &[root.join("core")], None, None, &taint);
        assert!(found.modules.iter().any(|m| m.checked) && found.modules.iter().any(|m| !m.checked));
        for module in &found.modules {
            assert_kept(&module.manifest_path, &module.manifest);
            assert_kept(&module.dir, &module.words);
            assert_files_kept(&module.python);
            assert_files_kept(&module.data);
            assert_files_kept(&module.js);
            assert_files_kept(&module.templates);
            assert_files_kept(&module.translations);
            assert_files_kept(module.template.as_slice());
        }
    }

    /// The fields every fixture leaves at their default, which the test above cannot tell from one
    /// that is not written.
    #[test]
    fn the_facts_no_fixture_gives_read_back_as_written() {
        let kept = Path::new("by hand");
        let pos = Pos { line: 1, col: 2 };
        let step = Step {
            path: Some(PathBuf::from("a.py")),
            pos,
            label: "l".to_owned(),
        };
        let diag = RawDiag::new("OD401", pos, "m").with_severity(Some(Severity::Info));
        assert_kept(kept, &diag.with_related(vec![step]));
        let manifest = manifest::parse(r#"{"category": "Sales", "demo_xml": ["a.xml"]}"#).unwrap();
        assert!(manifest.category.is_some() && !manifest.demo_xml.is_empty());
        assert_kept(kept, &manifest);
        assert_kept(
            kept,
            &PyFacts {
                api_import_removal: Some(edit(1)),
                ..PyFacts::default()
            },
        );
        let name = || "n".to_owned();
        assert_kept(
            kept,
            &JsFacts {
                reexports: vec![(name(), name(), name())],
                ..JsFacts::default()
            },
        );
        assert_kept(
            kept,
            &Signature {
                positional_only: 1,
                ..Signature::default()
            },
        );
        assert_kept(
            kept,
            &DeleteFact {
                model: name(),
                id: None,
                search: true,
            },
        );
        assert_kept(
            kept,
            &FlowEdge {
                origin: FlowOrigin::Source,
                target: FlowTarget::Granted("OD717"),
                keys: false,
                safe: Safe::default(),
                upload: false,
                named: true,
                own: false,
                steps: vec![],
            },
        );
    }

    #[test]
    fn a_fix_reads_back_with_and_without_shared_edits() {
        let mut diag = RawDiag::new("OD109", Pos { line: 1, col: 2 }, "m");
        assert_kept(Path::new("no fix"), &diag);
        diag.fix = Some(Fix::new(vec![edit(1)]));
        assert_kept(Path::new("a fix"), &diag);
        diag.fix.as_mut().unwrap().shared = Some(Shared {
            edits: vec![edit(9)],
            among: 2,
        });
        assert_kept(Path::new("a shared fix"), &diag);
    }

    #[test]
    fn a_word_of_no_table_is_refused() {
        assert_eq!(copy(&FlowTarget::Sink("OD701")), Ok(FlowTarget::Sink("OD701")));
        assert!(copy(&FlowTarget::Sink("OD7")).is_err());
        assert!(copy(&RawDiag::new("OD9999", Pos::default(), "m")).is_err());
    }

    /// Holds the field that `holding` sets to the words of the table `T`, against one of each table.
    pub(crate) fn assert_table<T: Table, V: Serialize + DeserializeOwned>(field: &str, holding: impl Fn(Known) -> V) {
        for word in ["OD701", "flush", "invisible", "color"] {
            let own = T::words().any(|w| w == word);
            assert_eq!(copy(&holding(word)).is_ok(), own, "{field}: {word}");
        }
    }

    #[test]
    fn a_word_of_another_table_is_refused() {
        assert_table::<Codes, _>("code", |w| RawDiag::new(w, Pos::default(), "m"));
        assert_table::<Codes, _>("Sink", FlowTarget::Sink);
        assert_table::<Codes, _>("Granted", FlowTarget::Granted);
        assert_table::<Methods, _>("method_renames", |w| PyFacts {
            method_renames: vec![(w, edit(1))],
            ..PyFacts::default()
        });
        assert_table::<Methods, _>("renamed_definitions", |w| PyFacts {
            renamed_definitions: vec![w],
            ..PyFacts::default()
        });
        assert_table::<Modifiers, _>("ArchModifier", |attr| ArchModifier {
            path: vec![],
            subviews: vec![],
            attr,
            value: Spanned {
                value: "a".to_owned(),
                pos: Pos::default(),
            },
            joins: None,
            added: false,
            glue: None,
            spec: None,
            arch_ids: vec![],
        });
        assert_table::<Modifiers, _>("ArchValued", |w| ArchValued {
            path: vec![],
            elements: vec![],
            attrs: vec![(w, "a".to_owned())],
        });
        assert_table::<Modifiers, _>("ArchEmptied", |attr| ArchEmptied { attr, target: None });
        let subview = |attribute_fields, overwrites| ArchSubview {
            path: vec![],
            tag: "calendar".to_owned(),
            attribute_fields,
            overwrites,
            spec: None,
            beside_located: false,
            replacing: false,
        };
        assert_table::<CalendarAttrs, _>("attribute_fields", |w| subview(vec![("a".to_owned(), Some(w))], vec![]));
        assert_table::<CalendarAttrs, _>("overwrites", |w| subview(vec![], vec![w]));
    }

    /// The round-trip tests miss a skipped field of a fact that none of them sets: it reads back as
    /// the default it had. An input is never read back, but a field it skips makes two inputs that
    /// differ only there alike.
    #[test]
    fn no_fact_or_input_skips_a_field() {
        let skipping = Regex::new(r"serde\([^\]]*\b(?:skip|default)").unwrap();
        for (file, text, skips) in [
            ("facts.rs", include_str!("facts.rs"), 0),
            // `Fix::shared`, which the module `fix` writes out.
            ("fix.rs", include_str!("fix.rs"), 1),
            ("manifest.rs", include_str!("manifest.rs"), 0),
            ("mentions.rs", include_str!("mentions.rs"), 0),
            ("project.rs", include_str!("project.rs"), 0),
            ("suppress.rs", include_str!("suppress.rs"), 0),
            // What the inputs of project.rs refer to.
            ("po.rs", include_str!("po.rs"), 0),
            ("python.rs", include_str!("python.rs"), 0),
            ("routing.rs", include_str!("routing.rs"), 0),
            ("series.rs", include_str!("series.rs"), 0),
            ("taint.rs", include_str!("taint.rs"), 0),
        ] {
            assert_eq!(skipping.find_iter(text).count(), skips, "{file}");
        }
    }
}
