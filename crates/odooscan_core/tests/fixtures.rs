use std::path::{Path, PathBuf};

use odooscan_core::cache::Cache;
use odooscan_core::rules::{Kind, RULES, Severity, rule};
use odooscan_core::series::Series;
use odooscan_core::{Report, ScanOptions, TaintTable, scan};

/// The scan of `custom/` against `core/`, with the facts kept in `cache` when given.
fn scan_fixtures(root: &Path, cache: Option<Cache>) -> Report {
    // As an odooscan.toml names them, for bad_sale/controllers/configured.py.
    let mut taint = TaintTable::default();
    taint.source("lib.read_form").unwrap();
    taint.sink("OD701", "lib.run_query").unwrap();
    taint.sanitizer("lib.clean_term").unwrap();
    scan(&ScanOptions {
        paths: vec![root.join("custom")],
        addons_paths: vec![root.join("core")],
        default_series: None,
        target_series: None,
        taint,
        cache,
        ..Default::default()
    })
}

fn lines(root: &Path, report: &Report) -> String {
    let lines: Vec<String> = report
        .diagnostics
        .iter()
        .map(|d| {
            let related = d.related_lines(usize::MAX).map(|l| format!(" ({l})"));
            format!(
                "{}:{}:{}: {} {}{}",
                d.path.strip_prefix(root).unwrap().display(),
                d.line,
                d.column,
                d.code,
                d.message,
                related.unwrap_or_default()
            )
        })
        .collect();
    lines.join("\n")
}

/// A run that fills the cache and one that reads it are held to the snapshot of one without. The
/// second parses only the manifests the scan refuses, which the cache never holds.
#[test]
fn fixtures() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let report = scan_fixtures(&root, None);
    insta::assert_snapshot!("fixtures", lines(&root, &report));
    assert!(!report.reused);
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("facts");
    let _ = std::fs::remove_dir_all(&dir);
    let [cold, warm] = [(); 2].map(|()| scan_fixtures(&root, Some(Cache::new(dir.clone(), "1.0.0", b"scanner"))));
    for cached in [&cold, &warm] {
        insta::assert_snapshot!("fixtures", lines(&root, cached));
        assert_eq!(cached.notices, report.notices);
    }
    assert!(!cold.reused && cold.parsed == report.parsed);
    assert!(warm.reused);
    let refused = [
        "manifest_bom",
        "manifest_bom11",
        "manifest_ignored",
        "manifest_latin1",
        "manifest_unclosed",
        "manifest_unhashable",
        "manifest_unliteral",
        "manifest_unpaired",
        "manifest_unpaired9",
        "suppressed_manifest",
    ];
    let refused = refused.map(|name| root.join("custom").join(name).join("__manifest__.py"));
    assert_eq!(warm.parsed, refused);
}

#[test]
fn base_creates_none_of_its_ids() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let report = scan(&ScanOptions {
        paths: vec![root.join("bootstrap")],
        addons_paths: vec![],
        default_series: None,
        target_series: None,
        ..Default::default()
    });
    let lines: Vec<u32> = report
        .diagnostics
        .iter()
        .filter(|d| d.code == "OD324")
        .map(|d| d.line)
        .collect();
    assert_eq!(lines, [3]);
}

#[test]
fn base_builds_only_custom_models_in_its_own_check() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    // core/base builds `_name` from data in IrModelCustom, which must not let it name a model of
    // project, a module that depends on it.
    let report = scan(&ScanOptions {
        paths: vec![root.join("core/base")],
        addons_paths: vec![root.join("core")],
        default_series: Series::parse("18.0"),
        target_series: None,
        ..Default::default()
    });
    let found: Vec<_> = report
        .diagnostics
        .iter()
        .filter(|d| d.code == "OD201")
        .map(|d| (d.path.strip_prefix(&root).unwrap().display().to_string(), d.line))
        .collect();
    assert_eq!(found, [("core/base/models/res_partner.py".to_string(), 253)]);
}

#[test]
fn series_notice_only_without_default() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let notices = |default_series| {
        scan(&ScanOptions {
            paths: vec![root.join("core")],
            addons_paths: vec![],
            default_series,
            target_series: None,
            ..Default::default()
        })
        .notices
        .into_iter()
        .filter(|n| n.contains("--odoo-version"))
        .count()
    };
    assert_eq!(notices(None), 3);
    assert_eq!(notices(Series::parse("18.0")), 0);
}

#[test]
fn python_2_files_of_checked_modules_get_a_notice() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let notices = |paths: Vec<PathBuf>, addons_paths: Vec<PathBuf>| {
        scan(&ScanOptions {
            paths,
            addons_paths,
            default_series: None,
            target_series: None,
            ..Default::default()
        })
        .notices
        .into_iter()
        .filter(|n| n.contains("Python 2 syntax"))
        .collect::<Vec<_>>()
    };
    let checked = notices(vec![root.join("custom")], vec![root.join("core")]);
    for file in [
        "legacy10/models/py2_forms.py:6:1: Python 2 syntax, which 10.0 runs",
        "legacy9/models/py2_tabs.py:7:1: Python 2 syntax, which 9.0 runs",
        "unparsed_code/models/ledger.py:25:15: Python 2 syntax, which 10.0 runs",
    ] {
        assert!(checked.iter().any(|n| n.starts_with(file)), "{file}: {checked:#?}");
    }
    for module in ["legacy15/", "inherited_ids_outside/", "legacy10/models/py2_broken.py"] {
        assert!(!checked.iter().any(|n| n.starts_with(module)), "{module}: {checked:#?}");
    }
    assert!(checked.is_sorted());
    assert_eq!(notices(vec![], vec![root.join("custom")]), [""; 0]);
}

#[test]
fn an_indexed_manifest_that_does_not_parse_gets_a_notice() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let report = scan(&ScanOptions {
        paths: vec![root.join("custom/manifest_unclosed_user")],
        addons_paths: vec![root.join("custom"), root.join("core")],
        ..Default::default()
    });
    let notice = "manifest_unclosed/__manifest__.py:5:1: unexpected EOF while parsing; this module is not indexed";
    assert!(report.notices.iter().any(|n| n == notice), "{:#?}", report.notices);
    let found: Vec<_> = report.diagnostics.iter().map(|d| (d.code, d.line, d.column)).collect();
    assert_eq!(found, [("OD503", 4, 25)]);
    assert_eq!(
        report.diagnostics[0].message,
        "Odoo cannot read the manifest of module 'manifest_unclosed'"
    );
}

#[test]
fn a_gap_two_levels_down_gets_a_notice() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let report = scan(&ScanOptions {
        paths: vec![root.join("custom")],
        addons_paths: vec![root.join("core")],
        ..Default::default()
    });
    let deep: Vec<_> = report
        .notices
        .iter()
        .filter(|n| n.contains("through other modules"))
        .collect();
    // partial_sites_dependent reaches ghost_enterprise through partial_sites. depends_unused reaches
    // it through prov_partial too, but its OD503 for ghost_unused already tells it.
    assert_eq!(
        deep,
        [
            "module 'ghost_enterprise' is not indexed, so most cross-module rules stay silent in 1 module that depends on it through other modules: partial_sites_dependent; add its checkout to --addons-path"
        ]
    );
}

#[test]
fn an_ignored_manifest_error_is_silent() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let report = scan(&ScanOptions {
        paths: vec![root.join("custom/manifest_ignored")],
        addons_paths: vec![root.join("core")],
        ..Default::default()
    });
    assert!(report.diagnostics.is_empty(), "{:#?}", report.diagnostics);
    assert_eq!(report.modules_checked, 1);
}

#[test]
fn default_series_reads_a_seriesless_auto_install_list() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    // Before saas~12.4 the list waits on every depend, and web_sticker also depends on web_glue.
    let reported = |default_series| {
        scan(&ScanOptions {
            paths: vec![root.join("custom")],
            addons_paths: vec![root.join("core")],
            default_series,
            target_series: None,
            ..Default::default()
        })
        .diagnostics
        .iter()
        .any(|d| d.code == "OD302" && d.message.contains("'web_sticker.sticker'"))
    };
    assert!(!reported(None));
    assert!(reported(Series::parse("12.0")));
}

#[test]
fn a_seriesless_auto_install_reads_as_the_module_checked() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let reported = |default_series, reader: &str| {
        scan(&ScanOptions {
            paths: vec![root.join("custom")],
            addons_paths: vec![root.join("core")],
            default_series,
            target_series: None,
            ..Default::default()
        })
        .diagnostics
        .iter()
        .filter(|d| d.path.ends_with(format!("auto_scope_reader_{reader}/thing.py")))
        .any(|d| d.code == "OD210" && d.message.contains("'country_any_stamp'"))
    };
    assert!(!reported(Series::parse("17.0"), "any"));
    assert!(reported(Series::parse("17.0"), "new"));
    assert!(!reported(Series::parse("18.0"), "old"));
    assert!(reported(Series::parse("18.0"), "any"));
}

#[test]
fn unassigned_compute_waits_for_a_known_series() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let reported = |default_series| {
        scan(&ScanOptions {
            paths: vec![root.join("custom")],
            addons_paths: vec![root.join("core")],
            default_series,
            target_series: None,
            ..Default::default()
        })
        .diagnostics
        .iter()
        .any(|d| d.code == "OD223" && d.path.ends_with("unversioned_logs/models/probes.py"))
    };
    assert!(!reported(None));
    assert!(reported(Series::parse("14.0")));
}

#[test]
fn a_lone_cr_waits_for_a_known_series() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let refused = |default_series| {
        let report = scan(&ScanOptions {
            paths: vec![root.join("custom")],
            addons_paths: vec![root.join("core")],
            default_series,
            target_series: None,
            ..Default::default()
        });
        let mut files: Vec<String> = report
            .diagnostics
            .iter()
            .filter(|d| d.code == "OD000" && d.path.to_string_lossy().contains("/csv_rows_any/"))
            .map(|d| d.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        files.sort();
        files
    };
    assert_eq!(refused(None), ["res.partner-short.csv"]);
    assert_eq!(
        refused(Series::parse("16.0")),
        ["res.partner-feed.csv", "res.partner-short.csv"]
    );
    assert_eq!(
        refused(Series::parse("18.0")),
        ["res.partner-cr.csv", "res.partner-short.csv"]
    );
}

#[test]
fn dropped_csv_cells_wait_for_a_series_from_11() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let reported = |default_series| {
        scan(&ScanOptions {
            paths: vec![root.join("custom")],
            addons_paths: vec![root.join("core")],
            default_series,
            target_series: None,
            ..Default::default()
        })
        .diagnostics
        .iter()
        .any(|d| d.code == "OD333" && d.path.ends_with("csv_rows_any/data/res.partner-long.csv"))
    };
    assert!(!reported(None));
    assert!(reported(Series::parse("18.0")));
    assert!(!reported(Series::parse("10.0")));
}

#[test]
fn a_csv_feeds_other_rules_where_it_loads() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let codes = |default_series| {
        scan(&ScanOptions {
            paths: vec![root.join("custom")],
            addons_paths: vec![root.join("core")],
            default_series,
            target_series: None,
            ..Default::default()
        })
        .diagnostics
        .iter()
        .filter(|d| d.path.ends_with("csv_rows_any/data/res.partner-feed.csv"))
        .map(|d| d.code)
        .collect::<Vec<_>>()
    };
    assert_eq!(codes(None), ["OD301"]);
    assert_eq!(codes(Series::parse("16.0")), ["OD000"]);
}

#[test]
fn delegate_without_ondelete_waits_for_a_known_series() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let code = |default_series| {
        scan(&ScanOptions {
            paths: vec![root.join("custom")],
            addons_paths: vec![root.join("core")],
            default_series,
            target_series: None,
            ..Default::default()
        })
        .diagnostics
        .iter()
        .find(|d| d.path.ends_with("unversioned_logs/models/probes.py") && d.line == 59)
        .map(|d| d.code)
    };
    assert_eq!(code(None), Some("OD218"));
    assert_eq!(code(Series::parse("18.0")), Some("OD228"));
}

/// The severity each module of the fixtures reports `code` at, in scan order.
fn severities(code: &str) -> Vec<(String, Severity)> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let report = scan(&ScanOptions {
        paths: vec![root.join("custom")],
        addons_paths: vec![root.join("core")],
        default_series: None,
        target_series: None,
        ..Default::default()
    });
    let mut found: Vec<(String, Severity)> = report
        .diagnostics
        .iter()
        .filter(|d| d.code == code)
        .map(|d| {
            let module = d.path.strip_prefix(root.join("custom")).unwrap().iter().next().unwrap();
            (module.to_string_lossy().into_owned(), d.severity)
        })
        .collect();
    found.dedup();
    found
}

#[test]
fn company_check_severity_follows_the_module_series_and_the_field_domain() {
    let expected = [
        ("field_options", Severity::Error),
        ("legacy13", Severity::Error),
        ("legacy13", Severity::Warning),
        ("legacy16", Severity::Error),
        ("legacy16", Severity::Warning),
        ("legacy16", Severity::Error),
        ("legacy16", Severity::Warning),
        ("legacy17", Severity::Error),
        ("saas125", Severity::Error),
    ];
    assert_eq!(severities("OD222"), expected.map(|(m, s)| (m.to_owned(), s)));
}

#[test]
fn tree_severity_is_an_error() {
    let expected = [
        ("bad_sale", Severity::Error),
        ("tree_paths", Severity::Error),
        ("window_actions", Severity::Error),
    ];
    assert_eq!(severities("OD306"), expected.map(|(m, s)| (m.to_owned(), s)));
}

#[test]
fn fixes_come_from_the_fixable_rules() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let report = scan(&ScanOptions {
        paths: vec![root.join("custom")],
        addons_paths: vec![root.join("core")],
        default_series: None,
        target_series: None,
        ..Default::default()
    });
    let mut fixed: Vec<&str> = report
        .diagnostics
        .iter()
        .filter(|d| d.fix.is_some())
        .map(|d| d.code)
        .collect();
    fixed.sort_unstable();
    fixed.dedup();
    let fixable: Vec<&str> = RULES.iter().filter(|r| r.fixable()).map(|r| r.code).collect();
    assert_eq!(fixed, fixable);
}

#[test]
fn raw_severity_follows_the_module_series_and_the_view_type() {
    let expected = [
        ("arch_directives161", Severity::Error),
        ("arch_directives161", Severity::Warning),
        ("arch_directives161_outside", Severity::Warning),
        ("arch_directives161_outside", Severity::Error),
        ("arch_directives191", Severity::Error),
        ("bad_sale", Severity::Warning),
        ("legacy15", Severity::Warning),
        ("legacy16", Severity::Warning),
        ("modern19", Severity::Warning),
        ("modern20", Severity::Error),
        ("qweb_calls", Severity::Warning),
    ];
    assert_eq!(severities("OD307"), expected.map(|(m, s)| (m.to_owned(), s)));
}

#[test]
fn kanban_box_severity_follows_the_module_series() {
    let expected = [
        ("arch_markup181", Severity::Error),
        ("bad_sale", Severity::Warning),
        ("modern19", Severity::Error),
    ];
    assert_eq!(severities("OD326"), expected.map(|(m, s)| (m.to_owned(), s)));
}

#[test]
fn chatter_div_is_reported_from_saas_17_2() {
    let expected = [
        ("arch_directives191", Severity::Warning),
        ("arch_markup181", Severity::Warning),
        ("bad_sale", Severity::Warning),
        ("web_keys", Severity::Warning),
        ("web_keys172", Severity::Warning),
    ];
    assert_eq!(severities("OD327"), expected.map(|(m, s)| (m.to_owned(), s)));
}

#[test]
fn asset_declarations_are_reported_from_their_series() {
    let expected = [("legacy16", Severity::Error), ("saas143", Severity::Error)];
    assert_eq!(severities("OD328"), expected.map(|(m, s)| (m.to_owned(), s)));
    let expected = [
        ("legacy16", Severity::Warning),
        ("qweb_backend15", Severity::Warning),
        ("qweb_unindexed", Severity::Warning),
        ("saas143", Severity::Warning),
    ];
    assert_eq!(severities("OD505"), expected.map(|(m, s)| (m.to_owned(), s)));
    let expected = [
        ("legacy16", Severity::Warning),
        ("qweb_bundle_unloaded", Severity::Warning),
    ];
    assert_eq!(severities("OD506"), expected.map(|(m, s)| (m.to_owned(), s)));
}

#[test]
fn python_api_stages_keep_their_severity() {
    let deprecated = [
        "legacy14",
        "legacy154",
        "legacy17",
        "modern19",
        "saas125",
        "saas131",
        "saas132",
        "saas181",
        "saas182",
    ];
    assert_eq!(
        severities("OD125"),
        deprecated.map(|m| (m.to_owned(), Severity::Warning))
    );
    let removed = [
        "cursor_state",
        "legacy154",
        "legacy17",
        "modern20",
        "orm_overrides",
        "saas131",
        "saas181",
        "saas192",
    ];
    assert_eq!(severities("OD126"), removed.map(|m| (m.to_owned(), Severity::Error)));
}

#[test]
fn an_undecorated_route_override_is_an_error_before_saas_15_3() {
    let expected = [
        ("route_clash", Severity::Info),
        ("route_drop15", Severity::Error),
        ("route_unread", Severity::Info),
    ];
    assert_eq!(severities("OD232"), expected.map(|(m, s)| (m.to_owned(), s)));
}

#[test]
fn access_severity_follows_the_module_series() {
    let expected = [
        ("bad_sale", Severity::Warning),
        ("domain_bases", Severity::Warning),
        ("encoded_lost_stranger", Severity::Warning),
        ("falsy_names20", Severity::Info),
        ("legacy9", Severity::Warning),
        ("lent_data", Severity::Warning),
        ("modern20", Severity::Info),
        ("nameless_models", Severity::Warning),
        ("saas132", Severity::Warning),
        ("saas193", Severity::Warning),
        ("saas194", Severity::Info),
        ("sql_columns", Severity::Warning),
        ("unlisted_data", Severity::Warning),
    ];
    assert_eq!(severities("OD401"), expected.map(|(m, s)| (m.to_owned(), s)));
}

#[test]
fn a_row_with_no_group_needs_no_base() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let report = scan(&ScanOptions {
        paths: vec![root.join("custom/access_rows")],
        addons_paths: vec![],
        default_series: None,
        target_series: None,
        ..Default::default()
    });
    let lines: Vec<u32> = report
        .diagnostics
        .iter()
        .filter(|d| d.code == "OD402" && d.path.ends_with("security/ir.model.access.csv"))
        .map(|d| d.line)
        .collect();
    assert_eq!(lines, [2, 3, 4]);
}

#[test]
fn a_file_a_hook_loads_reports_its_rows() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/custom/access_rows");
    let report = scan(&ScanOptions {
        paths: vec![root.clone()],
        addons_paths: vec![],
        default_series: None,
        target_series: None,
        ..Default::default()
    });
    let lines = |file: &str| -> Vec<u32> {
        let od402 = report.diagnostics.iter().filter(|d| d.code == "OD402");
        od402.filter(|d| d.path == root.join(file)).map(|d| d.line).collect()
    };
    assert_eq!(lines("security/ir.model.access-hook.csv"), [2, 3]);
    assert!(lines("tests/ir.model.access.csv").is_empty());
}

#[test]
fn a_calendar_the_client_registers_still_needs_a_date_field() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    // Scanned alone, as the rest of the fixtures hold a calendar view and so keep `calendar` served.
    let report = scan(&ScanOptions {
        paths: vec![root.join("custom/legacy9")],
        addons_paths: vec![root.join("core")],
        default_series: None,
        target_series: None,
        ..Default::default()
    });
    let reported = |message: &str| {
        let od318 = report.diagnostics.iter().filter(|d| d.code == "OD318");
        od318.filter(|d| d.message.contains(message)).count()
    };
    assert_eq!(
        reported("legacy9.gauge has no primary calendar view, and no date field"),
        1
    );
    assert_eq!(reported("legacy9_compare"), 0);
}

#[test]
fn a_public_row_needs_no_base() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let report = scan(&ScanOptions {
        paths: vec![root.join("custom/saas131")],
        addons_paths: vec![],
        default_series: None,
        target_series: None,
        ..Default::default()
    });
    let lines: Vec<u32> = report
        .diagnostics
        .iter()
        .filter(|d| d.code == "OD402")
        .map(|d| d.line)
        .collect();
    assert_eq!(lines, [3, 5]);
}

#[test]
fn refused_server_code_needs_no_base() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let refused = |module: &str| {
        let report = scan(&ScanOptions {
            paths: vec![root.join(module)],
            addons_paths: vec![],
            default_series: None,
            target_series: None,
            ..Default::default()
        });
        report.diagnostics.iter().filter(|d| d.code == "OD319").count()
    };
    assert!(refused("custom/server_code") > 0);
    // Below 10.0 only the writes tell whether the code runs, and those need no base either.
    assert_eq!(refused("custom/legacy9"), 4);
}

#[test]
fn a_refused_file_name_needs_no_base() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let report = scan(&ScanOptions {
        paths: vec![root.join("custom/report_actions")],
        addons_paths: vec![],
        default_series: None,
        target_series: None,
        ..Default::default()
    });
    let in_file = |code: &str, name: &str| {
        let matching = report.diagnostics.iter().filter(|d| d.code == code);
        matching.filter(|d| d.path.ends_with(name)).count()
    };
    assert_eq!(in_file("OD319", "data/file_names.xml"), 12);
    assert_eq!(in_file("OD319", "demo/reports.xml"), 1);
    assert_eq!(in_file("OD311", "data/templates_named.xml"), 0);
}

#[test]
fn a_report_tag_waits_for_a_known_series() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let findings = |default_series| {
        let report = scan(&ScanOptions {
            paths: vec![root.join("custom")],
            addons_paths: vec![root.join("core")],
            default_series,
            target_series: None,
            ..Default::default()
        });
        let found = report.diagnostics.iter();
        found
            .filter(|d| d.path.ends_with("unversioned_logs/data/reports.xml"))
            .map(|d| d.line)
            .collect::<Vec<_>>()
    };
    assert_eq!(findings(None), [7, 8]);
    assert_eq!(findings(Series::parse("14.0")), [2, 2, 7, 8]);
    assert_eq!(findings(Series::parse("10.0")), [0; 0]);
}

#[test]
fn a_stateless_action_waits_for_a_known_series() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let messages = |default_series| {
        let report = scan(&ScanOptions {
            paths: vec![root.join("custom/unversioned_logs")],
            addons_paths: vec![root.join("core")],
            default_series,
            target_series: None,
            ..Default::default()
        });
        let found = report.diagnostics.into_iter();
        found
            .filter(|d| d.code == "OD320" && d.message.ends_with("'_nope_demo_runs'"))
            .map(|d| d.message)
            .collect::<Vec<_>>()
    };
    let gap = "res.partner has no method '_nope_demo_runs'";
    assert_eq!(messages(None), [""; 0]);
    assert_eq!(messages(Series::parse("10.0")), [gap]);
    let demo_gap = format!("with demo data, {gap}");
    assert_eq!(messages(Series::parse("11.0")), [demo_gap.as_str()]);
    assert_eq!(messages(Series::parse("saas~18.2")), [demo_gap.as_str()]);
    assert_eq!(messages(Series::parse("saas~18.3")), [""; 0]);
}

#[test]
fn hierarchy_and_label_rules_wait_for_their_series_but_not_for_an_unknown_one() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let codes = |default_series| {
        let report = scan(&ScanOptions {
            paths: vec![root.join("custom")],
            addons_paths: vec![root.join("core")],
            default_series,
            target_series: None,
            ..Default::default()
        });
        let found = report.diagnostics.into_iter();
        found
            .filter(|d| d.path.ends_with("unversioned_logs/models/orchard.py"))
            .map(|d| d.code)
            .collect::<Vec<_>>()
    };
    assert_eq!(codes(None), ["OD217", "OD220"]);
    assert_eq!(codes(Series::parse("9.0")), [""; 0]);
    assert_eq!(codes(Series::parse("10.0")), [""; 0]);
    assert_eq!(codes(Series::parse("saas~11.1")), [""; 0]);
    assert_eq!(codes(Series::parse("saas~11.2")), ["OD220"]);
    assert_eq!(
        codes(Series::parse("saas~11.3")),
        ["OD217", "OD220", "OD217", "OD217", "OD217"]
    );
}

#[test]
fn import_patches_without_base_take_the_advice_of_the_path() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let report = scan(&ScanOptions {
        paths: vec![root.join("custom")],
        addons_paths: vec![],
        default_series: None,
        target_series: None,
        ..Default::default()
    });
    let advice: Vec<(u32, bool)> = report
        .diagnostics
        .iter()
        .filter(|d| d.code == "OD123" && d.path.ends_with("class_patches.py"))
        .map(|d| (d.line, d.message.contains("; inherit the model")))
        .collect();
    // Unlike the scan with base, LabelFormat takes the advice of its wizard package, and
    // LabelPrinter and LabelQueue that of their services package.
    assert_eq!(
        advice,
        [(8, true), (9, true), (12, true), (13, false), (17, false), (18, false)]
    );
}

#[test]
fn a_default_series_judges_only_a_version_naming_none() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let refused = |default_series| {
        let report = scan(&ScanOptions {
            paths: ["legacy16", "legacy17", "migration_folders", "manifest_version_refused"]
                .into_iter()
                .map(|m| root.join("custom").join(m))
                .collect(),
            addons_paths: vec![root.join("core")],
            default_series,
            ..Default::default()
        });
        let mut found: Vec<_> = report
            .diagnostics
            .iter()
            .filter(|d| d.code == "OD509")
            .filter_map(|d| Some((d.path.parent()?.file_name()?.to_str()?.to_owned(), d.message.clone())))
            .collect();
        found.sort();
        found
    };
    let modules = |found: &[(String, String)]| found.iter().map(|(m, _)| m.clone()).collect::<Vec<_>>();
    assert_eq!(modules(&refused(None)), ["manifest_version_refused"]);
    assert_eq!(modules(&refused(Series::parse("18.0"))), ["manifest_version_refused"]);
    // `1.0-beta` names no series, so the flag stands for it.
    let fallback = refused(Series::parse("17.0"));
    assert_eq!(modules(&fallback), ["manifest_version_refused"]);
    assert!(fallback[0].1.contains("Odoo 17.0"), "{}", fallback[0].1);
}

#[test]
fn a_saas_series_wants_its_saas_prefix() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let report = scan(&ScanOptions {
        paths: ["manifest_version_plain181", "saas181", "manifest_assets_unmatched_162"]
            .into_iter()
            .map(|m| root.join("custom").join(m))
            .collect(),
        addons_paths: vec![root.join("core")],
        ..Default::default()
    });
    let refused: Vec<_> = report
        .diagnostics
        .iter()
        .filter(|d| d.code == "OD509")
        .filter_map(|d| d.path.parent()?.file_name()?.to_str())
        .collect();
    assert_eq!(refused, ["manifest_version_plain181"]);
}

#[test]
fn a_target_series_checks_a_module_as_of_that_series() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let findings = |target_series| {
        let report = scan(&ScanOptions {
            paths: vec![root.join("target/port17")],
            addons_paths: vec![root.join("core")],
            default_series: None,
            target_series,
            ..Default::default()
        });
        let found = report.diagnostics.iter();
        found
            .map(|d| (d.line, d.code, rule(d.code).kind(d.severity)))
            .collect::<Vec<_>>()
    };
    // The manifest still names 17.0, which 18.0 will not install.
    let ported = [
        (1, "OD509", Kind::Other),
        (7, "OD108", Kind::Deprecated),
        (10, "OD126", Kind::Removed),
        (13, "OD103", Kind::Other),
        (17, "OD201", Kind::Upstream),
    ];
    assert_eq!(findings(Series::parse("18.0")), ported);
    assert_eq!(
        findings(None),
        [(13, "OD103", Kind::Other), (17, "OD201", Kind::Upstream)]
    );
}

#[test]
fn an_indexed_module_keeps_its_own_series_under_a_target() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    // web_corkboard names 12.3, where its list-form auto_install waits on project too.
    let report = scan(&ScanOptions {
        paths: vec![root.join("custom/legacy12")],
        addons_paths: vec![root.join("core")],
        default_series: None,
        target_series: Series::parse("18.0"),
        ..Default::default()
    });
    let found = report.diagnostics.iter();
    assert!(
        found
            .filter(|d| d.code == "OD302")
            .any(|d| d.message.contains("'web_corkboard.corkboard'"))
    );
}

#[test]
fn a_seriesless_indexed_module_takes_the_target() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    // As 12.0 web_sticker's list-form auto_install waits on web_glue too, so base_only must depend on it.
    let reported = |target_series| {
        let report = scan(&ScanOptions {
            paths: vec![root.join("custom/base_only")],
            addons_paths: vec![root.join("core")],
            default_series: None,
            target_series,
            ..Default::default()
        });
        let found = report.diagnostics.iter();
        found
            .filter(|d| d.code == "OD302")
            .any(|d| d.message.contains("'web_sticker.sticker'"))
    };
    assert!(!reported(Series::parse("18.0")));
    assert!(reported(Series::parse("12.0")));
}

/// The `(code, folder)` of each OD509, OD514 and OD515 finding on `custom/migration_folders`, the
/// folder being the one holding the file the finding is on.
fn migration_findings(default_series: Option<Series>, target_series: Option<Series>) -> Vec<(&'static str, String)> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let report = scan(&ScanOptions {
        paths: vec![root.join("custom/migration_folders")],
        addons_paths: vec![root.join("core")],
        default_series,
        target_series,
        ..Default::default()
    });
    let mut found: Vec<_> = report
        .diagnostics
        .iter()
        .filter(|d| ["OD509", "OD514", "OD515"].contains(&d.code))
        .map(|d| {
            let folder = d.path.parent().and_then(|p| p.file_name()).unwrap_or_default();
            (d.code, folder.to_string_lossy().into_owned())
        })
        .collect();
    found.sort();
    found
}

#[test]
fn migration_folders_take_the_module_series() {
    // `v1.1` takes `migrate(env, version)`, yet Odoo never imports it, so it is OD514's alone.
    let own = ["1.3", "18.0.1.3.0", "19.0.1.0", "v1.1"].map(|f| ("OD514", f.to_owned()));
    assert_eq!(migration_findings(None, None), own);
    // The manifest names 18.0, so `--odoo-version` does not stand for its series.
    assert_eq!(migration_findings(Series::parse("16.0"), None), own);
    assert_eq!(migration_findings(Series::parse("17.0"), None), own);
}

#[test]
fn a_refused_version_leaves_folders_unread() {
    let found = migration_findings(None, Series::parse("20.0"));
    assert_eq!(found, [("OD509", "migration_folders".to_owned())]);
}

#[test]
fn a_seriesless_web_runs_the_owl_of_the_module_checked() {
    // Core's `web` gives `'version': '1.0'`, so only the checked module tells which Owl it runs.
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/seriesless_web");
    let report = scan(&ScanOptions {
        paths: vec![root.join("custom")],
        addons_paths: vec![root.join("core")],
        ..Default::default()
    });
    let found: Vec<_> = report.diagnostics.iter().map(|d| (d.code, d.line)).collect();
    assert_eq!(found, [("OD613", 8), ("OD613", 14), ("OD602", 20), ("OD602", 26)]);
}

#[test]
fn a_legacy_manifest_dependency_gets_od503_where_odoo_cannot_read_or_install_it() {
    // A dependency is read as each dependent's series, whatever the default or the series it
    // names, so the 9.0 module installs `versioned_eval`, which names 10.0. The `*_retired` ones
    // set `installable` to False, which only the Odoo that reads them sees. `python2_eval` and
    // `versioned_eval` hold code only the `eval` of 9.0 reads.
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let scan_as = |series: &str| {
        scan(&ScanOptions {
            paths: vec![root.join("legacy_depends/custom")],
            addons_paths: vec![root.join("legacy_depends/addons"), root.join("core")],
            default_series: Series::parse(series),
            ..Default::default()
        })
    };
    let od503 = |report: &odooscan_core::Report, module: &str| -> Vec<String> {
        let found = report
            .diagnostics
            .iter()
            .filter(|d| d.code == "OD503" && d.path.starts_with(module));
        found.map(|d| d.message.clone()).collect()
    };
    let unreadable = |dep: &str| format!("Odoo cannot read the manifest of module '{dep}'");
    let retired = |dep: &str| format!("module '{dep}' is not installable: its manifest sets installable to False");
    let unreadable_both = [unreadable("python2_manifest"), unreadable("eval_manifest")];
    let python2 = |series: &str| {
        format!(
            "python2_manifest/__openerp__.py:4:17: Python 2 syntax, which {series} runs; this module is not indexed"
        )
    };
    let eval = "eval_manifest/__openerp__.py:1:1: 9.0 evaluates the manifest, which odooscan reads only as literal \
                key/value pairs; this module is not indexed";
    let python2_eval = "python2_eval/__openerp__.py:4:17: Python 2 syntax, which 9.0 runs; this module is not indexed";
    let module = |name: &str| {
        root.join("legacy_depends/custom")
            .join(name)
            .to_str()
            .unwrap()
            .to_owned()
    };
    let user = &module("legacy_depends_user");
    let modern = &module("legacy_depends_modern");
    let ten_module = &module("legacy_depends_ten");
    let nine_module = &module("legacy_depends_nine");
    let nine_deps = [retired("python2_retired")];

    let nine = scan_as("9.0");
    let nine_user = [
        retired("python2_retired"),
        retired("eval_retired"),
        unreadable("pairless_manifest"),
        unreadable("unhashable_manifest"),
    ];
    assert_eq!(od503(&nine, user), nine_user);
    assert_eq!(od503(&nine, modern), unreadable_both);
    assert_eq!(od503(&nine, ten_module), [unreadable("python2_eval")]);
    assert_eq!(od503(&nine, nine_module), nine_deps);
    for notice in [python2("9.0").as_str(), eval, python2_eval] {
        assert!(
            nine.notices.iter().any(|n| n == notice),
            "{notice}: {:#?}",
            nine.notices
        );
    }
    let ten = scan_as("10.0");
    let ten_user = [
        unreadable("eval_manifest"),
        retired("python2_retired"),
        unreadable("eval_retired"),
        unreadable("pairless_manifest"),
        unreadable("unhashable_manifest"),
        unreadable("python2_eval"),
    ];
    assert_eq!(od503(&ten, user), ten_user);
    assert_eq!(od503(&ten, modern), unreadable_both);
    assert_eq!(od503(&ten, ten_module), [unreadable("python2_eval")]);
    assert_eq!(od503(&ten, nine_module), nine_deps);
    assert!(ten.notices.contains(&python2("10.0")), "{:#?}", ten.notices);
    let eighteen = scan_as("18.0");
    let all = [
        "python2_manifest",
        "eval_manifest",
        "python2_retired",
        "eval_retired",
        "pairless_manifest",
        "unhashable_manifest",
        "python2_eval",
    ]
    .map(unreadable);
    assert_eq!(od503(&eighteen, user), all);
    assert_eq!(od503(&eighteen, modern), unreadable_both);
    assert_eq!(od503(&eighteen, ten_module), [unreadable("python2_eval")]);
    assert_eq!(od503(&eighteen, nine_module), nine_deps);
}

#[test]
fn a_module_named_before_base_writes_a_base_record_after_it() {
    // `bare_rank` sorts before `base` and reads no `depends` on 18.0, yet Odoo loads `base` first.
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/base_rank");
    let report = scan(&ScanOptions {
        paths: vec![root.join("custom")],
        addons_paths: vec![root.join("core")],
        ..Default::default()
    });
    let found: Vec<_> = report.diagnostics.iter().map(|d| (d.code, d.line)).collect();
    assert_eq!(found, [("OD322", 3)]);
}

#[test]
fn a_dependency_nests_records_on_the_series_of_the_checked_modules() {
    // `nested_dep` names 15.0, whose schema refuses the records it nests. A 16.0 database installs
    // it and loads them.
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let found = |readers: &[&str], target: Option<&str>| -> Vec<(&str, u32)> {
        let reader = |name: &&str| root.join("nested_series/custom").join(name);
        let report = scan(&ScanOptions {
            paths: readers.iter().map(reader).collect(),
            addons_paths: vec![root.join("nested_series/addons"), root.join("core")],
            target_series: target.and_then(Series::parse),
            ..Default::default()
        });
        report.diagnostics.iter().map(|d| (d.code, d.line)).collect()
    };
    let refused = [("OD304", 7), ("OD318", 12), ("OD301", 14)];
    assert_eq!(found(&["nested_reader150"], None), refused);
    assert_eq!(found(&["nested_reader160"], Some("15.0")), refused);
    assert_eq!(found(&["nested_reader150"], Some("16.0")), []);
    for reader in ["nested_reader151", "nested_reader160", "nested_readerany"] {
        assert_eq!(found(&[reader], None), [], "{reader}");
        assert_eq!(found(&["nested_reader150", reader], None), [], "beside {reader}");
    }
}

/// The OD001 findings in the custom modules `names`, as file, line and column.
fn suppressions(names: &[&str], opts: ScanOptions) -> Vec<(String, u32, u32)> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/custom");
    let report = scan(&ScanOptions {
        paths: names.iter().map(|name| root.join(name)).collect(),
        ..opts
    });
    let found = report.diagnostics.iter().filter(|d| d.code == "OD001");
    let file = |d: &odooscan_core::Diagnostic| d.path.file_name().unwrap().to_string_lossy().into_owned();
    found.map(|d| (file(d), d.line, d.column)).collect()
}

fn with_core() -> ScanOptions {
    ScanOptions {
        addons_paths: vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/core")],
        ..Default::default()
    }
}

/// The codes of `note.py` that name no rule.
const UNKNOWN_NOTES: [(u32, u32); 4] = [(20, 57), (20, 64), (20, 71), (20, 86)];

#[test]
fn without_base_only_the_rules_that_read_one_file_are_judged() {
    let mut found = suppressions(&["suppressed_notes"], ScanOptions::default());
    assert_eq!(found.remove(0), ("__manifest__.py".to_owned(), 7, 46));
    assert!(found.iter().all(|(file, ..)| file == "note.py"), "{found:?}");
    let lines: Vec<u32> = found.iter().map(|f| f.1).collect();
    // Line 9 names OD201, which needs the index.
    assert_eq!(lines, [14, 17, 17, 20, 20, 20, 20, 25, 29, 47]);
    let found = suppressions(&["suppressed_notes"], with_core());
    assert!(found.contains(&("note.py".to_owned(), 9, 69)), "{found:?}");
    assert!(found.iter().any(|(file, ..)| file == "views.xml"), "{found:?}");
}

#[test]
fn a_target_series_judges_only_the_codes_that_name_no_rule() {
    let opts = ScanOptions {
        target_series: Series::parse("18.0"),
        ..with_core()
    };
    let expected = UNKNOWN_NOTES.map(|(line, column)| ("note.py".to_owned(), line, column));
    assert_eq!(suppressions(&["suppressed_notes"], opts), expected);
}

#[test]
fn a_required_reason_is_asked_of_every_odooscan_comment_but_one_naming_od001() {
    let opts = || ScanOptions {
        require_reason: true,
        ..with_core()
    };
    let found = suppressions(&["suppressed_notes"], opts());
    let asked: Vec<u32> = found.iter().filter(|f| f.0 == "note.py").map(|f| f.1).collect();
    // Line 10 gives a reason, lines 38 to 41 sit under OD001, and line 45 is a noqa.
    for line in [10, 39, 41, 45] {
        assert!(!asked.contains(&line), "{line}: {asked:?}");
    }
    for line in [9, 13, 14, 23, 25, 34, 35, 44, 47] {
        assert!(asked.contains(&line), "{line}: {asked:?}");
    }
    let broken = suppressions(&["suppressed_manifest"], opts());
    let lines: Vec<u32> = broken.iter().map(|f| f.1).collect();
    assert_eq!(lines, [3, 3, 4]);
}
