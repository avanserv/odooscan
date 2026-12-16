//! The Python APIs Odoo deprecates and later removes or ignores, with the series of each stage.
//! OD125 reports a form from the series Odoo warns about it or ignores it, OD126 from the one where
//! it fails; `python.rs` finds the forms.

use crate::series::Series;

/// Where a form of the API is written, as `python.rs` looks for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A call of the method on any receiver.
    Method(&'static str),
    /// A call of the method on a recordset the code shows: `self` in a model class, or a model it
    /// names. Files, cursors and browsers have methods of these names too.
    RecordsetMethod(&'static str),
    /// A call of the method given any of these keywords, reported at the first of them.
    Keywords(&'static str, &'static [&'static str]),
    /// `sudo()` given a user.
    SudoUser,
    /// A keyword of `with_context()`, or a key of the literal dict it is given.
    ContextKey(&'static str),
    /// A key of the literal dict, or of the first literal dict of a list naming the field, that
    /// `create()` or `write()` writes on the model, with the field.
    WrittenField(&'static str, &'static str),
    /// A key of a literal dict an `@api.onchange` method returns.
    OnchangeKey(&'static str),
    /// A method of the name defined in a model class.
    Override(&'static str),
    /// A keyword of a field declaration.
    FieldOption(&'static str),
    /// An import of the package or of a module under it.
    Import(&'static str),
    /// An attribute of `request`.
    RequestAttr(&'static str),
    /// The `type` of an `@route()`.
    RouteType(&'static str),
}

pub(crate) struct Row {
    pub kind: Kind,
    /// The form as findings name it.
    form: &'static str,
    /// From which series Odoo warns about the form.
    warned: Option<Series>,
    /// From which series the form fails.
    removed: Option<Series>,
    /// From which series Odoo accepts the form and does nothing with it, so nothing fails.
    ignored: Option<Series>,
    /// From which series the name stands for another API, which the row no longer describes.
    reused: Option<Series>,
    /// The advice that ends the message, such as `use tracking=`.
    instead: &'static str,
    /// The series from which `instead` exists, and the advice for the series before it.
    pub instead_before: Option<(Series, &'static str)>,
    /// The argument whose `False` changes what the call does, and the advice for such a call.
    pub if_false: Option<IfFalse>,
    /// The advice for a written field given a negative number.
    pub if_negative: Option<&'static str>,
    /// What a `from` import names when it brings in what replaces the form, such as
    /// `odoo.fields.Domain`: an import of the form in a handler of a `try` importing it is a
    /// fallback that runs only where the replacement is missing.
    pub replaced_by: Option<&'static str>,
}

/// An argument of a call, by keyword or position, and the advice for a call passing `False` there.
pub(crate) struct IfFalse {
    pub keyword: &'static str,
    pub position: usize,
    instead: &'static str,
}

const fn at(major: u16, minor: u16) -> Option<Series> {
    Some(Series { major, minor })
}

const fn row(
    kind: Kind,
    form: &'static str,
    warned: Option<Series>,
    removed: Option<Series>,
    instead: &'static str,
) -> Row {
    Row {
        kind,
        form,
        warned,
        removed,
        ignored: None,
        reused: None,
        instead,
        instead_before: None,
        if_false: None,
        if_negative: None,
        replaced_by: None,
    }
}

/// Each bound is the first series whose source shows the stage. The comments cite the 18.0 or 20.0
/// source that still shows it, or state the bound alone.
pub(crate) static ROWS: &[Row] = &[
    // saas~12.5 logs that the parameter is no longer supported and renames no column.
    Row {
        ignored: at(12, 5),
        ..row(
            Kind::FieldOption("oldname"),
            "oldname=",
            None,
            None,
            "use an upgrade script that renames the column",
        )
    },
    // saas~13.4 warns of an unknown parameter (18.0 `odoo/fields.py:525-533`), as mail.thread accepts
    // only `tracking` (18.0 `addons/mail/models/mail_thread.py:480-482`), and saas~18.1 mail.thread no
    // longer reads it where 18.0 does (`:591`).
    Row {
        ignored: at(18, 1),
        ..row(
            Kind::FieldOption("track_visibility"),
            "track_visibility=",
            at(13, 4),
            None,
            "use tracking=",
        )
    },
    // saas~12.5 warns, saas~15.3 asserts a bool (18.0 `odoo/models.py:6328`, 20.0
    // `odoo/orm/models.py:5458`).
    row(
        Kind::SudoUser,
        "sudo(user)",
        at(12, 5),
        at(15, 3),
        "use with_user(user)",
    ),
    // saas~13.1 raises on it (18.0 `addons/mail/models/mail_thread.py:2204-2207`, 20.0 `:2325-2328`).
    row(
        Kind::Keywords("message_post", &["subtype"]),
        "message_post(subtype=)",
        None,
        at(13, 1),
        "use subtype_xmlid=",
    ),
    // saas~13.1 logs that the key is no longer supported (18.0 `odoo/models.py:6401-6406`) and adds
    // with_company() (`:6346`), and nothing under `odoo/` reads the key any more.
    Row {
        ignored: at(13, 1),
        ..row(
            Kind::ContextKey("force_company"),
            "the context key force_company",
            None,
            None,
            "use with_company(company)",
        )
    },
    // saas~13.2 logs a domain an onchange returns as deprecated, and from saas~16.3 Odoo reads only
    // its value and warning (18.0 `odoo/models.py:7403-7412`).
    Row {
        ignored: at(16, 3),
        ..row(
            Kind::OnchangeKey("domain"),
            "an onchange returning a domain",
            at(13, 2),
            None,
            "set the domain on the field or in the view",
        )
    },
    // saas~15.4 warns, saas~15.2 for refresh(), and saas~16.2 has none of the four. Which replacement
    // fits hangs on the arguments: without any the call acts on the whole environment, with fields on
    // the model, with records or ids on those, so the advice names each.
    row(
        Kind::RecordsetMethod("flush"),
        "flush()",
        at(15, 4),
        at(16, 2),
        "use flush_model(), flush_recordset() or self.env.flush_all()",
    ),
    row(
        Kind::RecordsetMethod("recompute"),
        "recompute()",
        at(15, 4),
        at(16, 2),
        "use flush_model(), flush_recordset() or self.env.flush_all()",
    ),
    row(
        Kind::RecordsetMethod("invalidate_cache"),
        "invalidate_cache()",
        at(15, 4),
        at(16, 2),
        "use invalidate_model(), invalidate_recordset() or self.env.invalidate_all()",
    ),
    // refresh() invalidates the whole cache: through invalidate_cache() in saas~15.2 and saas~15.3,
    // through env.invalidate_all() from saas~15.4.
    Row {
        instead_before: Some((Series { major: 15, minor: 4 }, "use invalidate_cache()")),
        ..row(
            Kind::RecordsetMethod("refresh"),
            "refresh()",
            at(15, 2),
            at(16, 2),
            "use self.env.invalidate_all()",
        )
    },
    // saas~17.1 has it, saas~17.2 not.
    row(
        Kind::Method("user_has_groups"),
        "user_has_groups()",
        None,
        at(17, 2),
        "use self.env.user.has_groups()",
    ),
    // saas~17.2 ir.cron has both fields, a negative numbercall meaning no limit, and from saas~17.3
    // create() and write() raise on a field the model lacks (18.0 `odoo/models.py:5018`, `:4760`),
    // while _trigger() schedules a run (18.0 `odoo/addons/base/models/ir_cron.py:644`) and a run
    // reschedules the cron with no count (`:511-534`).
    Row {
        if_negative: Some("remove it, as a cron repeats until deactivated"),
        ..row(
            Kind::WrittenField("ir.cron", "numbercall"),
            "writing numbercall on ir.cron",
            None,
            at(17, 3),
            "use active=False or _trigger()",
        )
    },
    row(
        Kind::WrittenField("ir.cron", "doall"),
        "writing doall on ir.cron",
        None,
        at(17, 3),
        "remove it",
    ),
    // saas~17.4 name_search() calls it, and 18.0 searches through _search_display_name() instead
    // (`odoo/models.py:1885`, `:1823`), so an override never runs.
    Row {
        ignored: at(18, 0),
        ..row(
            Kind::Override("_name_search"),
            "overriding _name_search()",
            None,
            None,
            "override _search_display_name()",
        )
    },
    // 18.0 warns (`odoo/models.py:4512`, `:4527`), saas~19.1 has neither. With `raise_exception`
    // false, check_access_rights() returns has_access() (18.0 `odoo/models.py:4518`).
    Row {
        if_false: Some(IfFalse {
            keyword: "raise_exception",
            position: 1,
            instead: "use has_access()",
        }),
        ..row(
            Kind::Method("check_access_rights"),
            "check_access_rights()",
            at(18, 0),
            at(19, 1),
            "use check_access()",
        )
    },
    row(
        Kind::Method("check_access_rule"),
        "check_access_rule()",
        at(18, 0),
        at(19, 1),
        "use check_access()",
    ),
    // saas~18.2 warns, saas~19.1 drops it, and 20.0 brings back the name with the signature of the
    // next row (`odoo/orm/models.py:1932`).
    Row {
        reused: at(20, 0),
        ..row(
            Kind::Method("read_group"),
            "read_group()",
            at(18, 2),
            at(19, 1),
            "use _read_group()",
        )
    },
    row(
        Kind::Keywords("read_group", &["fields", "orderby", "lazy"]),
        "read_group(fields=, orderby=, lazy=)",
        None,
        at(20, 0),
        "use read_group(domain, groupby, aggregates, order=)",
    ),
    // 18.0 web reads groups through read_group() (`addons/web/models/models.py:311`), saas~18.2
    // through formatted_read_group() (20.0 `:736`) as read_group() warns, and 20.0 declares the new
    // one final (`odoo/orm/models.py:1930`), which its lint test holds every override to.
    row(
        Kind::Override("read_group"),
        "overriding read_group()",
        at(18, 2),
        at(19, 1),
        "override _read_group() or formatted_read_group()",
    ),
    // 19.0 warns on import, saas~19.1 has no such package. odoo.fields exports Domain from saas~18.1
    // (20.0 `odoo/fields/__init__.py:20`), before the warning, so a module trying it first never
    // runs a fallback to odoo.osv.
    Row {
        replaced_by: Some("odoo.fields.Domain"),
        ..row(
            Kind::Import("odoo.osv"),
            "importing odoo.osv",
            at(19, 0),
            at(19, 1),
            "use odoo.fields.Domain",
        )
    },
    // saas~15.3's Request has no such attribute and keeps the body on its dispatcher (18.0
    // `odoo/http.py:2332`, `:2370`), and saas~15.4 adds get_json_data() (18.0 `:1853`).
    Row {
        instead_before: Some((Series { major: 15, minor: 4 }, "use request.dispatcher.jsonrequest")),
        ..row(
            Kind::RequestAttr("jsonrequest"),
            "request.jsonrequest",
            None,
            at(15, 3),
            "use request.get_json_data()",
        )
    },
    // saas~18.1 warns that the type is an alias (20.0 `odoo/http/routing_map.py:189-195`).
    row(
        Kind::RouteType("json"),
        "type='json'",
        at(18, 1),
        None,
        "use type='jsonrpc'",
    ),
];

/// The row of a kind, which `ROWS` holds once.
pub(crate) fn row_of(kind: Kind) -> &'static Row {
    ROWS.iter()
        .find(|r| r.kind == kind)
        .unwrap_or_else(|| panic!("no API row for {kind:?}"))
}

/// The code and the message of a use of the row's form in a module of `series`, or None while the
/// form works without a warning, and in a module of unknown series.
pub(crate) fn stage(row: &Row, series: Option<Series>) -> Option<(&'static str, String)> {
    staged(row, series, None)
}

/// `stage` for a call that passes `False` where `row.if_false` reads it.
pub(crate) fn stage_if_false(row: &Row, series: Option<Series>) -> Option<(&'static str, String)> {
    staged(row, series, row.if_false.as_ref().map(|f| f.instead))
}

/// `stage` for a written field given a negative number, where `row.if_negative` has advice.
pub(crate) fn stage_if_negative(row: &Row, series: Option<Series>) -> Option<(&'static str, String)> {
    staged(row, series, row.if_negative)
}

fn staged(row: &Row, series: Option<Series>, advice: Option<&'static str>) -> Option<(&'static str, String)> {
    let series = series?;
    if row.reused.is_some_and(|b| series >= b) {
        return None;
    }
    let (code, verb, from) = stage_reached(row, series)?;
    let instead = match row.instead_before {
        Some((bound, earlier)) if series < bound => earlier,
        _ => advice.unwrap_or(row.instead),
    };
    Some((code, format!("{} {verb} {}; {instead}", row.form, from.name())))
}

/// The code, the verb and the bound of the latest stage of the row that `series` has reached.
fn stage_reached(row: &Row, series: Series) -> Option<(&'static str, &'static str, Series)> {
    [
        (row.removed, "OD126", "no longer works from"),
        (row.ignored, "OD125", "is ignored from"),
        (row.warned, "OD125", "is deprecated from"),
    ]
    .into_iter()
    .find_map(|(bound, code, verb)| bound.filter(|b| series >= *b).map(|b| (code, verb, b)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(kind: Kind, series: &str) -> Option<&'static str> {
        stage(row_of(kind), Series::parse(series)).map(|(code, _)| code)
    }

    #[test]
    fn each_row_is_silent_then_deprecated_then_ignored_or_removed() {
        // (kind, last silent, first warned, first ignored, first removed), from the sources the
        // comments in `ROWS` cite.
        type Case = (
            Kind,
            &'static str,
            Option<&'static str>,
            Option<&'static str>,
            Option<&'static str>,
        );
        let cases: [Case; 22] = [
            (Kind::FieldOption("oldname"), "saas~12.4", None, Some("saas~12.5"), None),
            (
                Kind::FieldOption("track_visibility"),
                "saas~13.3",
                Some("saas~13.4"),
                Some("saas~18.1"),
                None,
            ),
            (Kind::SudoUser, "saas~12.4", Some("saas~12.5"), None, Some("saas~15.3")),
            (
                Kind::Keywords("message_post", &["subtype"]),
                "13.0",
                None,
                None,
                Some("saas~13.1"),
            ),
            (
                Kind::RecordsetMethod("flush"),
                "saas~15.3",
                Some("saas~15.4"),
                None,
                Some("saas~16.2"),
            ),
            (
                Kind::RecordsetMethod("recompute"),
                "saas~15.3",
                Some("saas~15.4"),
                None,
                Some("saas~16.2"),
            ),
            (
                Kind::RecordsetMethod("invalidate_cache"),
                "saas~15.3",
                Some("saas~15.4"),
                None,
                Some("saas~16.2"),
            ),
            (
                Kind::RecordsetMethod("refresh"),
                "saas~15.1",
                Some("saas~15.2"),
                None,
                Some("saas~16.2"),
            ),
            (
                Kind::Method("user_has_groups"),
                "saas~17.1",
                None,
                None,
                Some("saas~17.2"),
            ),
            (
                Kind::Method("check_access_rights"),
                "saas~17.4",
                Some("18.0"),
                None,
                Some("saas~19.1"),
            ),
            (
                Kind::Method("check_access_rule"),
                "saas~17.4",
                Some("18.0"),
                None,
                Some("saas~19.1"),
            ),
            (
                Kind::Method("read_group"),
                "saas~18.1",
                Some("saas~18.2"),
                None,
                Some("saas~19.1"),
            ),
            (
                Kind::Keywords("read_group", &["fields", "orderby", "lazy"]),
                "saas~19.4",
                None,
                None,
                Some("20.0"),
            ),
            (
                Kind::Import("odoo.osv"),
                "saas~18.4",
                Some("19.0"),
                None,
                Some("saas~19.1"),
            ),
            (
                Kind::RequestAttr("jsonrequest"),
                "saas~15.2",
                None,
                None,
                Some("saas~15.3"),
            ),
            (Kind::RouteType("json"), "18.0", Some("saas~18.1"), None, None),
            (Kind::ContextKey("force_company"), "13.0", None, Some("saas~13.1"), None),
            (
                Kind::OnchangeKey("domain"),
                "saas~13.1",
                Some("saas~13.2"),
                Some("saas~16.3"),
                None,
            ),
            (
                Kind::WrittenField("ir.cron", "numbercall"),
                "saas~17.2",
                None,
                None,
                Some("saas~17.3"),
            ),
            (
                Kind::WrittenField("ir.cron", "doall"),
                "saas~17.2",
                None,
                None,
                Some("saas~17.3"),
            ),
            (Kind::Override("_name_search"), "saas~17.4", None, Some("18.0"), None),
            (
                Kind::Override("read_group"),
                "saas~18.1",
                Some("saas~18.2"),
                None,
                Some("saas~19.1"),
            ),
        ];
        let message = |kind, series| stage(row_of(kind), Series::parse(series)).map(|(_, m)| m);
        for (kind, silent, warned, ignored, removed) in cases {
            assert_eq!(code(kind, silent), None, "{kind:?} on {silent}");
            let stages = [
                (warned, "OD125", " is deprecated from "),
                (ignored, "OD125", " is ignored from "),
                (removed, "OD126", " no longer works from "),
            ];
            for (series, expected, verb) in stages.into_iter().filter_map(|(s, c, v)| Some((s?, c, v))) {
                assert_eq!(code(kind, series), Some(expected), "{kind:?} on {series}");
                assert!(message(kind, series).unwrap().contains(verb), "{kind:?} on {series}");
            }
        }
        assert_eq!(ROWS.len(), cases.len());
        assert_eq!(stage(row_of(Kind::SudoUser), None), None, "unknown series");
    }

    #[test]
    fn a_form_odoo_ignores_stays_a_warning_on_later_series() {
        let ignored = [
            (
                Kind::FieldOption("oldname"),
                "oldname= is ignored from saas~12.5; use an upgrade script that renames the column",
            ),
            (
                Kind::FieldOption("track_visibility"),
                "track_visibility= is ignored from saas~18.1; use tracking=",
            ),
            (
                Kind::ContextKey("force_company"),
                "the context key force_company is ignored from saas~13.1; use with_company(company)",
            ),
            (
                Kind::OnchangeKey("domain"),
                "an onchange returning a domain is ignored from saas~16.3; set the domain on the field or in the view",
            ),
            (
                Kind::Override("_name_search"),
                "overriding _name_search() is ignored from 18.0; override _search_display_name()",
            ),
        ];
        for (kind, expected) in ignored {
            for series in ["19.0", "20.0"] {
                let found = stage(row_of(kind), Series::parse(series));
                assert_eq!(found, Some(("OD125", expected.to_owned())), "{kind:?} on {series}");
            }
        }
    }

    #[test]
    fn the_rule_gates_start_at_the_earliest_bound() {
        let od125 = ROWS.iter().flat_map(|r| [r.warned, r.ignored]).flatten().min();
        let od126 = ROWS.iter().filter_map(|r| r.removed).min();
        for (code, earliest) in [("OD125", od125), ("OD126", od126)] {
            let gate = crate::rules::rule(code).series.and_then(|s| s.strip_prefix(">="));
            assert_eq!(gate.and_then(Series::parse), earliest, "{code}");
        }
    }

    #[test]
    fn the_old_read_group_is_silent_once_20_0_reuses_the_name() {
        assert_eq!(code(Kind::Method("read_group"), "saas~19.4"), Some("OD126"));
        assert_eq!(code(Kind::Method("read_group"), "20.0"), None);
    }

    #[test]
    fn an_override_of_read_group_stays_an_error_once_20_0_makes_it_final() {
        assert_eq!(code(Kind::Override("read_group"), "20.0"), Some("OD126"));
    }

    #[test]
    fn messages_name_the_series_and_the_replacement() {
        let (_, message) = stage(row_of(Kind::SudoUser), Series::parse("16.0")).unwrap();
        assert_eq!(
            message,
            "sudo(user) no longer works from saas~15.3; use with_user(user)"
        );
        let (_, message) = stage(row_of(Kind::Method("check_access_rule")), Series::parse("18.0")).unwrap();
        assert_eq!(
            message,
            "check_access_rule() is deprecated from 18.0; use check_access()"
        );
        let (_, message) = stage(row_of(Kind::WrittenField("ir.cron", "doall")), Series::parse("18.0")).unwrap();
        assert_eq!(
            message,
            "writing doall on ir.cron no longer works from saas~17.3; remove it"
        );
    }

    #[test]
    fn advice_names_a_replacement_the_series_has() {
        let message = |kind, series| stage(row_of(kind), Series::parse(series)).unwrap().1;
        let refresh = Kind::RecordsetMethod("refresh");
        assert_eq!(
            message(refresh, "saas~15.3"),
            "refresh() is deprecated from saas~15.2; use invalidate_cache()"
        );
        assert_eq!(
            message(refresh, "saas~15.4"),
            "refresh() is deprecated from saas~15.2; use self.env.invalidate_all()"
        );
        let jsonrequest = Kind::RequestAttr("jsonrequest");
        assert_eq!(
            message(jsonrequest, "saas~15.3"),
            "request.jsonrequest no longer works from saas~15.3; use request.dispatcher.jsonrequest"
        );
        assert_eq!(
            message(jsonrequest, "saas~15.4"),
            "request.jsonrequest no longer works from saas~15.3; use request.get_json_data()"
        );
    }

    #[test]
    fn advice_follows_an_argument_that_changes_the_call() {
        let row = row_of(Kind::Method("check_access_rights"));
        let (_, message) = stage_if_false(row, Series::parse("18.0")).unwrap();
        assert_eq!(
            message,
            "check_access_rights() is deprecated from 18.0; use has_access()"
        );
        let (_, message) = stage_if_false(row_of(Kind::Method("check_access_rule")), Series::parse("18.0")).unwrap();
        assert_eq!(
            message,
            "check_access_rule() is deprecated from 18.0; use check_access()"
        );
        let numbercall = row_of(Kind::WrittenField("ir.cron", "numbercall"));
        let (_, message) = stage_if_negative(numbercall, Series::parse("saas~17.3")).unwrap();
        assert_eq!(
            message,
            "writing numbercall on ir.cron no longer works from saas~17.3; remove it, as a cron repeats until deactivated"
        );
        let (_, message) = stage(numbercall, Series::parse("saas~17.3")).unwrap();
        assert_eq!(
            message,
            "writing numbercall on ir.cron no longer works from saas~17.3; use active=False or _trigger()"
        );
        assert_eq!(stage_if_negative(numbercall, Series::parse("saas~17.2")), None);
    }
}
