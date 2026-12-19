use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn oscn(args: &[&str]) -> Output {
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    oscn_in(tmp, args).output().expect("oscn runs")
}

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// `oscn` in `dir`, with that directory as the home directory. A core it would fetch comes from a
/// remote that does not exist, so no test reaches the network or the user's own cache, and the cache
/// it would fill gets no more than an empty `core/`, as `check_in` and `prune_in` keep no facts.
fn oscn_in(dir: &Path, args: &[&str]) -> Command {
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let mut command = Command::new(env!("CARGO_BIN_EXE_oscn"));
    command
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .env("ODOOSCAN_ODOO_REMOTE", file_url(&tmp.join("no-remote")))
        .env("ODOOSCAN_CACHE_DIR", tmp.join("no-cache"))
        .env_remove("XDG_CACHE_HOME")
        .env_remove("ODOOSCAN_ADDONS_PATH");
    command
}

/// `oscn check` in `dir`, as `oscn_in` runs it, without the facts of another run.
fn check_in(dir: &Path, args: &[&str]) -> Command {
    oscn_in(dir, &[&["check", "--no-cache"][..], args].concat())
}

fn file_url(path: &Path) -> String {
    let path = path.display().to_string().replace('\\', "/");
    if path.starts_with('/') {
        format!("file://{path}")
    } else {
        format!("file:///{path}")
    }
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../odooscan_core/tests/fixtures")
}

fn assert_rejects(out: &Output, entry: &str) {
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("addons path") && stderr.contains(entry), "{stderr}");
}

#[test]
fn check_rejects_a_missing_addons_path() {
    let dir = scratch("addons_path_flag");
    let out = check_in(&dir, &["--addons-path", "missing"]).output().unwrap();
    assert_rejects(&out, "missing");
}

#[test]
fn check_rejects_a_missing_addons_path_from_the_environment() {
    let dir = scratch("addons_path_env");
    let out = check_in(&dir, &[])
        .env("ODOOSCAN_ADDONS_PATH", "missing")
        .output()
        .unwrap();
    assert_rejects(&out, "missing");
}

#[test]
fn check_rejects_a_missing_addons_path_from_the_file() {
    let dir = scratch("addons_path_file");
    fs::write(dir.join("odooscan.toml"), "addons-path = [\"missing\"]\n").unwrap();
    let out = check_in(&dir, &[]).output().unwrap();
    assert_rejects(&out, "missing");
}

#[test]
fn check_expands_a_tilde_after_a_comma() {
    let dir = scratch("addons_path_comma");
    fs::create_dir_all(dir.join("addons")).unwrap();
    let out = check_in(&dir, &["--addons-path", "addons,~/addons"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn check_expands_a_tilde_from_the_file() {
    let dir = scratch("addons_path_file_tilde");
    fs::create_dir_all(dir.join("addons")).unwrap();
    fs::write(dir.join("odooscan.toml"), "addons-path = [\"~/addons\"]\n").unwrap();
    let out = check_in(&dir, &[]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
}

const RUNS_CODE: &str = "from odoo import http\n\n\nclass C(http.Controller):\n    @http.route('/run', auth='user')\n    def run(self, code):\n        return sandbox.run(code)\n";

#[test]
fn check_follows_a_sink_from_the_file() {
    let dir = scratch("taint_sink");
    module(&dir, "runs", "18.0", &[("run.py", RUNS_CODE.as_bytes())]);
    fs::write(dir.join("odooscan.toml"), "[taint.sinks]\nOD702 = [\"sandbox.run\"]\n").unwrap();
    let (code, stdout, stderr) = run(check_in(&dir, &["mods"]));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stdout.contains("OD702 route parameter 'code' reaches sandbox.run(), which runs it as code"),
        "{stdout}"
    );
}

const READS_FORM: &str = "from odoo import http\n\n\nclass C(http.Controller):\n    @http.route('/run', auth='user')\n    def run(self):\n        form = forms.read()\n        sandbox.run(forms.clean(form['a']))\n        return sandbox.run(form['b'])\n";

#[test]
fn check_follows_a_source_and_a_sanitizer_from_the_file() {
    let dir = scratch("taint_source");
    module(&dir, "runs", "18.0", &[("run.py", READS_FORM.as_bytes())]);
    let config = "[taint]\nsources = [\"forms.read\"]\nsanitizers = [\"forms.clean\"]\n\n[taint.sinks]\nOD702 = [\"sandbox.run\"]\n";
    fs::write(dir.join("odooscan.toml"), config).unwrap();
    let (code, stdout, stderr) = run(check_in(&dir, &["mods"]));
    assert_eq!(code, Some(1), "{stderr}");
    let found: Vec<&str> = stdout.lines().filter(|l| l.contains("OD702")).collect();
    assert_eq!(found.len(), 1, "{stdout}");
    assert!(found[0].contains("run.py:9:"), "{stdout}");
    assert!(found[0].contains("forms.read() reaches sandbox.run()"), "{stdout}");
}

#[test]
fn check_rejects_a_sink_of_a_rule_that_follows_no_flow() {
    let dir = scratch("taint_sink_rule");
    module(&dir, "runs", "18.0", &[("run.py", RUNS_CODE.as_bytes())]);
    fs::write(dir.join("odooscan.toml"), "[taint.sinks]\nOD101 = [\"sandbox.run\"]\n").unwrap();
    let (code, _, stderr) = run(check_in(&dir, &["mods"]));
    assert_eq!(code, Some(2));
    assert!(stderr.contains("'OD101'"), "{stderr}");
}

const RUNS_AN_ITEM: &str = "from odoo import http\n\n\nclass C(http.Controller):\n    @http.route('/run', auth='user')\n    def run(self):\n        return sandbox.run(forms.data['code'])\n";

#[test]
fn check_reads_a_last_item_of_a_source_as_a_call_only() {
    let dir = scratch("taint_source_item");
    module(&dir, "runs", "18.0", &[("run.py", RUNS_AN_ITEM.as_bytes())]);
    let config =
        "[taint]\nsources = [\"request.params.[]\", \"forms.data.[]\"]\n\n[taint.sinks]\nOD702 = [\"sandbox.run\"]\n";
    fs::write(dir.join("odooscan.toml"), config).unwrap();
    let (code, stdout, stderr) = run(check_in(&dir, &["mods"]));
    assert_eq!(code, Some(0), "{stdout}{stderr}");
}

/// The OD203 findings of a scan of `cycles/<module>`. A stack overflow aborts the process and would
/// take a test binary with it, so the scan is spawned: a signal gives no exit code.
fn cycle_paths(module: &str) -> Vec<String> {
    let target = format!("cycles/{module}");
    let out = check_in(&fixtures(), &[&target, "--addons-path", "core"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| {
            line.split_once(": OD203 '")?
                .1
                .split_once('\'')
                .map(|(path, _)| path.to_owned())
        })
        .collect()
}

#[test]
fn a_shadowed_related_field_of_a_delegate_is_not_followed() {
    assert_eq!(cycle_paths("related_shadow"), ["size.name"]);
}

#[test]
fn two_fields_related_to_each_other_end() {
    assert!(cycle_paths("related_pair").is_empty());
}

#[test]
fn a_ring_of_related_fields_ends() {
    assert!(cycle_paths("related_ring").is_empty());
}

#[test]
fn a_related_field_through_a_delegation_ring_ends() {
    assert!(cycle_paths("delegate_ring").is_empty());
}

#[test]
fn a_long_related_chain_keeps_its_comodel() {
    assert_eq!(cycle_paths("related_chain"), ["end_id.missing", "twice_id.missing"]);
}

#[test]
fn a_ring_of_inherited_views_ends() {
    assert!(cycle_paths("views_ring").is_empty());
    let out = check_in(&fixtures(), &["cycles/views_ring", "--addons-path", "core"]).output();
    let found = String::from_utf8(out.unwrap().stdout).unwrap();
    assert!(!found.contains("OD326"), "{found}");
}

#[test]
fn explain_prints_the_page_of_a_code() {
    let out = oscn(&["explain", "OD203"]);
    assert_eq!(out.status.code(), Some(0));
    let page = String::from_utf8(out.stdout).unwrap();
    assert!(page.starts_with("# OD203 unresolved-field-path\n"), "{page}");
    assert!(page.contains("## Example"));
}

#[test]
fn explain_accepts_a_name() {
    let out = oscn(&["explain", "orphan-super"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        String::from_utf8(out.stdout)
            .unwrap()
            .starts_with("# OD211 orphan-super\n")
    );
}

#[test]
fn explain_prints_absolute_links() {
    let out = oscn(&["explain", "OD320"]);
    assert_eq!(out.status.code(), Some(0));
    let page = String::from_utf8(out.stdout).unwrap();
    assert!(
        page.contains("](https://avanserv.github.io/odooscan/rules/OD312/#what-it-reports)"),
        "{page}"
    );
    assert!(!page.contains(".md#"), "{page}");
}

#[test]
fn explain_rejects_an_unknown_code() {
    let out = oscn(&["explain", "OD999"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .contains("error: no rule is called 'OD999'")
    );
}

#[test]
fn explain_suggests_rules_sharing_a_prefix() {
    let out = oscn(&["explain", "od21"]);
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("OD210") && stderr.contains("OD211"), "{stderr}");
}

#[test]
fn rules_marks_the_fixable_ones() {
    let listed = |args: &[&str]| {
        let out = oscn(&[&["rules"][..], args].concat());
        assert_eq!(out.status.code(), Some(0));
        String::from_utf8(out.stdout).unwrap()
    };
    let all = listed(&[]);
    let line = |code: &str| all.lines().find(|l| l.starts_with(code)).unwrap().to_owned();
    assert!(line("OD107").ends_with(" (fixable)"), "{all}");
    assert!(!line("OD101").contains("fixable"), "{all}");
    assert!(!listed(&["--odoo-version", "12.0"]).contains("OD107"));
}

/// `oscn check target/port17` against the fixture core, as of 18.0.
fn port(args: &[&str]) -> Output {
    let mut all = vec!["target/port17", "--addons-path", "core", "--target-series", "18.0"];
    all.extend(args);
    check_in(&fixtures(), &all).output().unwrap()
}

/// port17 names 17.0 in its manifest version, which is the second finding of the other kind.
const PORT_SUMMARY: &str = "Findings by kind, checked as 18.0:
     1  removed API
     1  deprecated API
     1  missing upstream
     2  other
";

#[test]
fn a_target_series_summarizes_the_upgrade_after_the_findings() {
    let out = port(&[]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8(out.stdout).unwrap();
    let (findings, summary) = stdout.split_once("Findings by kind").unwrap();
    assert!(
        findings.contains(": OD126 ") && findings.contains(": OD108 "),
        "{stdout}"
    );
    assert!(
        format!("Findings by kind{summary}").starts_with(PORT_SUMMARY),
        "{stdout}"
    );
    assert!(summary.contains("     1  OD126  python-api-removed\n"), "{stdout}");
}

#[test]
fn statistics_with_a_target_series_print_only_the_summary() {
    let out = port(&["--statistics"]);
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.starts_with(PORT_SUMMARY), "{stdout}");
    assert_eq!(stdout.matches("OD126").count(), 1, "{stdout}");
}

#[test]
fn a_target_series_summary_goes_to_stderr_beside_json() {
    let out = port(&["--format", "json"]);
    let findings: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(findings.as_array().map(Vec::len), Some(5));
    assert!(String::from_utf8(out.stderr).unwrap().contains(PORT_SUMMARY));
}

/// Each finding of port17 as `--format format` writes it, by code, with its kind if it has one:
/// under `--target-series 18.0` when `target`, otherwise as its own 17.0.
fn kinds(format: &str, target: bool) -> Vec<(String, Option<String>)> {
    let out = if target {
        port(&["--format", format])
    } else {
        check_in(
            &fixtures(),
            &["target/port17", "--addons-path", "core", "--format", format],
        )
        .output()
        .unwrap()
    };
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let (findings, code, kind) = match format {
        "json" => (&report, "/code", "/kind"),
        "sarif" => (&report["runs"][0]["results"], "/ruleId", "/properties/kind"),
        _ => (&report, "/check_name", "/kind"),
    };
    let mut kinds: Vec<_> = findings
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            if format == "sarif" && !target {
                assert!(f.get("properties").is_none(), "{f}");
            }
            let text = |at| {
                f.pointer(at)
                    .map(|v: &serde_json::Value| v.as_str().unwrap().to_owned())
            };
            (text(code).unwrap(), text(kind))
        })
        .collect();
    kinds.sort();
    kinds
}

fn assert_kinds(format: &str) {
    let expected = |pairs: &[(&str, Option<&str>)]| {
        pairs
            .iter()
            .map(|(c, k)| ((*c).to_owned(), k.map(str::to_owned)))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        kinds(format, true),
        expected(&[
            ("OD103", Some("other")),
            ("OD108", Some("deprecated")),
            ("OD126", Some("removed")),
            ("OD201", Some("upstream")),
            ("OD509", Some("other")),
        ])
    );
    assert_eq!(kinds(format, false), expected(&[("OD103", None), ("OD201", None)]));
}

#[test]
fn json_findings_carry_their_kind_under_a_target_series() {
    assert_kinds("json");
}

#[test]
fn sarif_results_carry_their_kind_under_a_target_series() {
    assert_kinds("sarif");
}

#[test]
fn gitlab_issues_carry_their_kind_under_a_target_series() {
    assert_kinds("gitlab");
}

#[test]
fn markdown_findings_carry_their_kind_under_a_target_series() {
    let out = port(&["--format", "markdown"]);
    let stdout = String::from_utf8(out.stdout).unwrap();
    let od126 = stdout.lines().find(|l| l.contains("[OD126](")).unwrap();
    assert!(od126.ends_with(" (kind: removed)"), "{stdout}");
    assert!(!stdout.contains("Findings by kind"), "{stdout}");
    assert!(String::from_utf8(out.stderr).unwrap().contains(PORT_SUMMARY));
    let out = check_in(
        &fixtures(),
        &["target/port17", "--addons-path", "core", "--format", "markdown"],
    )
    .output()
    .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.starts_with("**odooscan**: 2 findings in "), "{stdout}");
    assert!(!stdout.contains("kind:"), "{stdout}");
}

#[test]
fn junit_failures_carry_their_kind_under_a_target_series() {
    let out = port(&["--format", "junit"]);
    let stdout = String::from_utf8(out.stdout).unwrap();
    let doc = roxmltree::Document::parse(&stdout).unwrap();
    let od126 = doc
        .descendants()
        .find(|n| n.attribute("classname") == Some("OD126 python-api-removed"))
        .unwrap();
    let failure = od126.children().find(|n| n.has_tag_name("failure")).unwrap();
    assert!(failure.text().unwrap().contains("\n\nKind: removed\n\n"), "{stdout}");
    assert!(String::from_utf8(out.stderr).unwrap().contains(PORT_SUMMARY));
}

#[test]
fn a_target_series_conflicts_with_a_default_series() {
    let out = port(&["--odoo-version", "17.0"]);
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.contains("cannot be used with") && stderr.contains("--odoo-version"),
        "{stderr}"
    );
}

#[test]
fn a_checkout_of_another_series_gets_a_notice() {
    let dir = scratch("target_checkout");
    fs::create_dir_all(dir.join("odoo/odoo/addons/base")).unwrap();
    fs::write(
        dir.join("odoo/odoo/release.py"),
        "version_info = (17, 0, 0, FINAL, 0, '')\n",
    )
    .unwrap();
    let out = check_in(&dir, &["--addons-path", "odoo", "--target-series", "18.0"])
        .output()
        .unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.contains("notice: odoo: the Odoo checkout is 17.0, not the target series 18.0"),
        "{stderr}"
    );
}

/// The variables that would point git at another repository than `-C` names, such as those a git
/// hook running the tests exports.
const GIT_LOCAL: &[&str] = &["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR"];

fn git(dir: &Path, args: &[&str]) -> String {
    let mut command = Command::new("git");
    for var in GIT_LOCAL {
        command.env_remove(var);
    }
    let out = command
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=odooscan", "-c", "user.email=odooscan@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// A scratch odoo/odoo: one commit on `branch` holding the fixture core and a `release.py`.
fn odoo_remote(dir: &Path, branch: &str, version_info: &str) -> PathBuf {
    let remote = dir.join("odoo.git");
    fs::create_dir_all(&remote).unwrap();
    git(&remote, &["init", "-q", "-b", branch]);
    copy_dir(&fixtures().join("core"), &remote.join("odoo/addons"));
    // The sparse patterns leave tests and catalogs out.
    fs::create_dir_all(remote.join("odoo/addons/base/tests")).unwrap();
    fs::write(remote.join("odoo/addons/base/tests/__init__.py"), "").unwrap();
    for catalogs in ["i18n", "i18n_extra"] {
        let folder = remote.join("odoo/addons/base").join(catalogs);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("fr.po"), "# A synthetic catalog.\n").unwrap();
    }
    fs::write(
        remote.join("odoo/release.py"),
        format!("version_info = {version_info}\n"),
    )
    .unwrap();
    git(&remote, &["add", "-A"]);
    git(&remote, &["commit", "-q", "-m", "core"]);
    remote
}

/// `oscn check target/port17 --target-series <target>` with no core given, fetching from `remote`.
fn port_fetched(remote: &Path, cache: &Path, target: &str) -> Command {
    let mut command = check_in(&fixtures(), &["target/port17", "--target-series", target]);
    command
        .env("ODOOSCAN_ODOO_REMOTE", file_url(remote))
        .env("ODOOSCAN_CACHE_DIR", cache);
    command
}

/// The fetched commit holds the modules and `release.py`, without tests but their scripts and
/// without catalogs.
fn assert_fetched(cache: &Path, sha: &str) {
    let dir = cache.join("core").join(sha);
    assert!(dir.join("odoo/addons/base").is_dir() && dir.join("odoo/release.py").is_file());
    assert!(!dir.join("odoo/addons/base/tests").exists());
    assert!(!dir.join("odoo/addons/base/i18n").exists());
    assert!(!dir.join("odoo/addons/base/i18n_extra").exists());
    assert!(dir.join("odoo/addons/web/static/tests/web_test_helpers.js").is_file());
}

fn run(mut command: Command) -> (Option<i32>, String, String) {
    let out = command.output().unwrap();
    let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
    (out.status.code(), text(out.stdout), text(out.stderr))
}

const RELEASE_18: &str = "(18, 0, 0, FINAL, 0, '')";

fn assert_summary(code: Option<i32>, stdout: &str, stderr: &str) {
    assert_eq!(code, Some(1), "{stderr}");
    let summary = stdout.split_once("\n\n").map_or(stdout, |(_, s)| s);
    assert!(summary.starts_with(PORT_SUMMARY), "{stdout}\n{stderr}");
}

#[test]
fn a_target_series_without_a_core_fetches_it_once() {
    let dir = scratch("target_fetch");
    let remote = odoo_remote(&dir, "18.0", RELEASE_18);
    let sha = git(&remote, &["rev-parse", "HEAD"]);
    let cache = dir.join("cache");
    let (code, stdout, stderr) = run(port_fetched(&remote, &cache, "18.0"));
    assert_summary(code, &stdout, &stderr);
    assert!(stderr.contains("notice: fetching the 18.0 core of file://"), "{stderr}");
    assert!(stderr.contains(&format!(" at {} into ", &sha[..12])), "{stderr}");
    assert!(!stderr.contains("the Odoo checkout is"), "{stderr}");
    assert_fetched(&cache, &sha);
    let (code, stdout, stderr) = run(port_fetched(&remote, &cache, "18.0"));
    assert_summary(code, &stdout, &stderr);
    assert!(!stderr.contains("fetching"), "{stderr}");
}

#[test]
fn a_moved_branch_keeps_the_previous_core_for_one_update() {
    let dir = scratch("target_fetch_moved");
    let remote = odoo_remote(&dir, "18.0", RELEASE_18);
    let cache = dir.join("cache");
    let mut commits = vec![git(&remote, &["rev-parse", "HEAD"])];
    run(port_fetched(&remote, &cache, "18.0"));
    for _ in 0..2 {
        git(&remote, &["commit", "-q", "--allow-empty", "-m", "moved"]);
        commits.push(git(&remote, &["rev-parse", "HEAD"]));
        let (code, stdout, stderr) = run(port_fetched(&remote, &cache, "18.0"));
        assert_summary(code, &stdout, &stderr);
        assert!(
            stderr.contains(&format!(" at {} into ", &commits[commits.len() - 1][..12])),
            "{stderr}"
        );
    }
    let core = cache.join("core");
    assert!(!core.join(&commits[0]).exists());
    assert!(core.join(&commits[1]).is_dir() && core.join(&commits[2]).is_dir());
    let record = fs::read_to_string(core.join("heads/18.0")).unwrap();
    assert_eq!(record, format!("{}\n{}\n", commits[2], commits[1]));
}

#[test]
fn an_unreachable_remote_falls_back_to_the_cached_core() {
    let dir = scratch("target_fetch_offline");
    let remote = odoo_remote(&dir, "18.0", RELEASE_18);
    let sha = git(&remote, &["rev-parse", "HEAD"]);
    let cache = dir.join("cache");
    run(port_fetched(&remote, &cache, "18.0"));
    let (code, stdout, stderr) = run(port_fetched(&dir.join("gone.git"), &cache, "18.0"));
    assert_summary(code, &stdout, &stderr);
    let fallback = format!("; using the cached 18.0 core at {}\n", &sha[..12]);
    assert!(
        stderr.contains("notice: could not reach file://") && stderr.contains(&fallback),
        "{stderr}"
    );
    assert!(stderr.contains("(git ls-remote failed: "), "{stderr}");
}

#[test]
fn a_remote_without_the_branch_falls_back_to_the_cached_core() {
    let dir = scratch("target_fetch_no_branch");
    let remote = odoo_remote(&dir, "18.0", RELEASE_18);
    let sha = git(&remote, &["rev-parse", "HEAD"]);
    let cache = dir.join("cache");
    run(port_fetched(&remote, &cache, "18.0"));
    git(&remote, &["branch", "-q", "-m", "other"]);
    let (code, stdout, stderr) = run(port_fetched(&remote, &cache, "18.0"));
    assert_summary(code, &stdout, &stderr);
    let notice = format!(" has no branch 18.0; using the cached 18.0 core at {}\n", &sha[..12]);
    assert!(stderr.contains(&notice), "{stderr}");
    assert!(!stderr.contains("could not reach"), "{stderr}");
}

#[test]
fn an_unreachable_remote_without_a_cached_core_is_an_error() {
    let dir = scratch("target_fetch_none");
    let (code, stdout, stderr) = run(port_fetched(&dir.join("gone.git"), &dir.join("cache"), "18.0"));
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(
        stderr.starts_with("error: could not fetch the 18.0 core of file://"),
        "{stderr}"
    );
    assert!(stderr.contains("(git ls-remote failed: "), "{stderr}");
    assert!(stderr.contains("pass --addons-path"), "{stderr}");
}

#[test]
fn a_saas_target_fetches_its_saas_branch() {
    let dir = scratch("target_fetch_saas");
    let remote = odoo_remote(&dir, "saas-18.1", "('saas~18', 1, 0, FINAL, 0, '')");
    let sha = git(&remote, &["rev-parse", "HEAD"]);
    let cache = dir.join("cache");
    let (code, _, stderr) = run(port_fetched(&remote, &cache, "saas~18.1"));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("notice: fetching the saas~18.1 core of file://"),
        "{stderr}"
    );
    assert!(!stderr.contains("the Odoo checkout is"), "{stderr}");
    assert_fetched(&cache, &sha);
}

/// Every file under `dir` with its contents, to show that nothing wrote there.
fn contents(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut all = vec![];
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            all.extend(contents(&path));
        } else {
            all.push((path.clone(), fs::read(&path).unwrap()));
        }
    }
    all.sort();
    all
}

/// A git hook exports `GIT_DIR` and `GIT_INDEX_FILE`, which would win over the cache's own repository.
#[test]
fn a_fetch_from_a_git_hook_leaves_the_callers_repository_alone() {
    let dir = scratch("target_fetch_hook");
    let remote = odoo_remote(&dir, "18.0", RELEASE_18);
    let decoy = dir.join("decoy");
    fs::create_dir_all(&decoy).unwrap();
    git(&decoy, &["init", "-q"]);
    let before = contents(&decoy);
    let index = decoy.join(".git/hook-index");
    let mut command = port_fetched(&remote, &dir.join("cache"), "18.0");
    command.env("GIT_DIR", decoy.join(".git")).env("GIT_INDEX_FILE", &index);
    let (code, stdout, stderr) = run(command);
    assert_summary(code, &stdout, &stderr);
    assert!(!index.exists(), "{stderr}");
    assert_eq!(contents(&decoy), before, "{stderr}");
}

/// Without a ceiling, `ls-remote` in the cache would read the enclosing repository's configuration.
#[test]
fn a_cache_inside_a_repository_ignores_its_configuration() {
    let dir = scratch("target_fetch_ceiling");
    let remote = odoo_remote(&dir, "18.0", RELEASE_18);
    let outer = dir.join("outer");
    fs::create_dir_all(&outer).unwrap();
    git(&outer, &["init", "-q"]);
    let rewrite = format!("url.{}.insteadOf", file_url(&dir.join("gone.git")));
    git(&outer, &["config", &rewrite, &file_url(&remote)]);
    let cache = outer.join("cache");
    let (code, stdout, stderr) = run(port_fetched(&remote, &cache, "18.0"));
    assert_summary(code, &stdout, &stderr);
    assert_fetched(&cache, &git(&remote, &["rev-parse", "HEAD"]));
}

#[test]
fn a_remote_starting_with_a_dash_is_an_error() {
    let mut command = check_in(&fixtures(), &["target/port17", "--target-series", "18.0"]);
    command.env("ODOOSCAN_ODOO_REMOTE", "--upload-pack=touch x");
    let (code, _, stderr) = run(command);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("ODOOSCAN_ODOO_REMOTE starts with '-'"), "{stderr}");
    assert!(stderr.contains("pass --addons-path"), "{stderr}");
}

/// A user's template and global hooks would otherwise run on the cache's checkout.
#[cfg(unix)]
#[test]
fn a_fetch_runs_none_of_the_users_hooks() {
    let dir = scratch("target_fetch_user_hooks");
    let remote = odoo_remote(&dir, "18.0", RELEASE_18);
    let ran = dir.join("ran");
    let global = dir.join("hooks");
    let template = dir.join("template");
    for hooks in [global.clone(), template.join("hooks")] {
        script(&hooks.join("post-checkout"), &format!("touch '{}'", ran.display()));
    }
    let config = dir.join("gitconfig");
    let text = format!(
        "[core]\n\thooksPath = {}\n[init]\n\ttemplateDir = {}\n",
        global.display(),
        template.display()
    );
    fs::write(&config, text).unwrap();
    let mut command = port_fetched(&remote, &dir.join("cache"), "18.0");
    command.env("GIT_CONFIG_GLOBAL", &config);
    let (code, stdout, stderr) = run(command);
    assert_summary(code, &stdout, &stderr);
    assert!(!ran.exists(), "{stderr}");
}

/// An executable script at `path` that runs `body`.
#[cfg(unix)]
fn script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Git runs an fsmonitor hook on every index refresh, which `core.hooksPath` does not cover.
#[cfg(unix)]
#[test]
fn a_fetch_runs_no_fsmonitor_hook() {
    let dir = scratch("target_fetch_fsmonitor");
    let remote = odoo_remote(&dir, "18.0", RELEASE_18);
    let ran = dir.join("ran");
    let hook = dir.join("fsmonitor");
    script(&hook, &format!("touch '{}'\nexit 1", ran.display()));
    let config = dir.join("gitconfig");
    fs::write(&config, format!("[core]\n\tfsmonitor = {}\n", hook.display())).unwrap();
    let mut command = port_fetched(&remote, &dir.join("cache"), "18.0");
    command
        .env("GIT_CONFIG_GLOBAL", &config)
        .env("GIT_CONFIG_NOSYSTEM", "1");
    let (code, stdout, stderr) = run(command);
    assert_summary(code, &stdout, &stderr);
    assert!(!ran.exists(), "{stderr}");
}

/// An HTTP remote on the loopback that answers every request with a demand for credentials, and
/// the `Authorization` header of each request, empty when it had none.
#[cfg(unix)]
fn asking_remote() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::{Arc, Mutex};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/odoo.git", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(vec![]));
    let record = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let record = Arc::clone(&record);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(&stream);
                let mut authorization = String::new();
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 0) && !line.trim().is_empty() {
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("authorization")
                    {
                        value.trim().clone_into(&mut authorization);
                    }
                    line.clear();
                }
                record.lock().unwrap().push(authorization);
                let _ = (&stream).write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"odoo\"\r\n\
                      Content-Length: 0\r\nConnection: close\r\n\r\n",
                );
            });
        }
    });
    (url, seen)
}

/// `oscn check` fetching from `remote` with git reading only `config`, and no proxy between them.
#[cfg(unix)]
fn fetched_over_http(dir: &Path, remote: &str, config: &str) -> Command {
    let file = dir.join("gitconfig");
    fs::write(&file, config).unwrap();
    let mut command = port_fetched(&dir.join("unused"), &dir.join("cache"), "18.0");
    command
        .env("ODOOSCAN_ODOO_REMOTE", remote)
        .env("GIT_CONFIG_GLOBAL", &file)
        .env("GIT_CONFIG_NOSYSTEM", "1");
    for var in ["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"] {
        command.env_remove(var);
    }
    command
}

/// The askpass blocks for longer than the 60 s deadline of `ls-remote`, so a run that reached it
/// would end past 30 s.
#[cfg(unix)]
#[test]
fn a_remote_asking_for_credentials_fails_at_once_without_an_askpass() {
    let dir = scratch("target_fetch_askpass");
    let (remote, _) = asking_remote();
    let (mark, askpass) = (dir.join("asked"), dir.join("askpass"));
    script(&askpass, &format!("touch '{}'\nsleep 120", mark.display()));
    let mut command = fetched_over_http(&dir, &remote, &format!("[core]\n\taskPass = {}\n", askpass.display()));
    command.env("GIT_ASKPASS", &askpass).env("SSH_ASKPASS", &askpass);
    let start = std::time::Instant::now();
    let (code, _, stderr) = run(command);
    assert!(start.elapsed() < std::time::Duration::from_secs(30), "{stderr}");
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("(git ls-remote failed: "), "{stderr}");
    assert!(!mark.exists(), "{stderr}");
}

/// Emptying the askpass must not stop a helper that holds a mirror's credentials from giving them.
#[cfg(unix)]
#[test]
fn a_credential_helper_still_answers_a_remote_that_asks() {
    let dir = scratch("target_fetch_helper");
    let (remote, seen) = asking_remote();
    let helper = dir.join("helper");
    script(
        &helper,
        "cat > /dev/null\nif [ \"$1\" = get ]; then printf 'username=u\\npassword=p\\n'; fi",
    );
    let command = fetched_over_http(
        &dir,
        &remote,
        &format!("[credential]\n\thelper = {}\n", helper.display()),
    );
    let (code, _, stderr) = run(command);
    assert_eq!(code, Some(2), "{stderr}");
    let seen = seen.lock().unwrap();
    assert!(seen.iter().any(|a| a == "Basic dTpw"), "{seen:?}\n{stderr}");
}

/// `oscn check` fetching from an ssh remote, with `dir/bin` first on `PATH` for its `ssh`, and
/// `dir/record-ssh` as the configured ssh command when `configured`.
#[cfg(unix)]
fn ssh_fetch(dir: &Path, configured: bool) -> Command {
    let config = dir.join("gitconfig");
    let text = format!("[core]\n\tsshCommand = {}\n", dir.join("record-ssh").display());
    fs::write(&config, if configured { text } else { String::new() }).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths([dir.join("bin")].into_iter().chain(std::env::split_paths(&path))).unwrap();
    let mut command = port_fetched(&dir.join("unused"), &dir.join("cache"), "18.0");
    command
        .env("ODOOSCAN_ODOO_REMOTE", "ssh://git@odooscan.invalid/odoo.git")
        .env("GIT_CONFIG_GLOBAL", &config)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("PATH", path);
    for var in ["GIT_SSH", "GIT_SSH_COMMAND", "GIT_SSH_VARIANT"] {
        command.env_remove(var);
    }
    command
}

/// The arguments the `ssh` first on `PATH` and the configured ssh command get for an ssh remote,
/// both fakes that record them and fail, so that nothing leaves the machine.
#[cfg(unix)]
fn ssh_arguments(name: &str, configured: bool) -> (Option<String>, Option<String>) {
    let dir = scratch(name);
    let (fake, chosen) = (dir.join("fake"), dir.join("chosen"));
    let record = |to: &Path| format!("printf '%s\\n' \"$*\" >> '{}'\nexit 255", to.display());
    script(&dir.join("bin/ssh"), &record(&fake));
    script(&dir.join("record-ssh"), &record(&chosen));
    let (code, _, stderr) = run(ssh_fetch(&dir, configured));
    assert_eq!(code, Some(2), "{stderr}");
    (fs::read_to_string(fake).ok(), fs::read_to_string(chosen).ok())
}

/// A configured ssh command is the user's choice, which the batch options must not replace.
#[cfg(unix)]
#[test]
fn an_ssh_command_the_user_configured_runs_as_given() {
    let (fake, chosen) = ssh_arguments("target_fetch_ssh_chosen", true);
    assert_eq!(fake, None);
    let chosen = chosen.expect("the configured ssh command runs");
    assert!(!chosen.contains("BatchMode"), "{chosen}");
    let (fake, chosen) = ssh_arguments("target_fetch_ssh_default", false);
    assert_eq!(chosen, None);
    let fake = fake.expect("the ssh on PATH runs");
    assert!(fake.contains("BatchMode=yes"), "{fake}");
}

/// Whether `pid` runs: `ps` prints nothing for a process gone and `Z` for one not yet reaped.
#[cfg(unix)]
fn running(pid: &str) -> bool {
    let out = Command::new("ps").args(["-o", "stat=", "-p", pid]).output().unwrap();
    let stat = String::from_utf8_lossy(&out.stdout);
    !stat.trim().is_empty() && !stat.trim().starts_with('Z')
}

/// Signals `pid`, or the process group `pid` names with a `-` before it.
#[cfg(unix)]
fn send(signal: &str, pid: &str) {
    let kill = format!("kill -s {signal} -- \"$1\"");
    let _ = Command::new("sh").args(["-c", &kill, "sh", pid]).status();
}

#[cfg(unix)]
fn within(secs: u64, mut done: impl FnMut() -> bool) -> bool {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while !done() {
        if std::time::Instant::now() > end {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    true
}

/// `oscn check` in a process group of its own, held in a fetch step by a fake ssh that outlasts the
/// 60 s deadline of `ls-remote`, so only the guard ends the step within a test. The group is killed
/// before oscn is reaped, while its id can name no other group.
#[cfg(unix)]
struct HeldFetch(Option<std::process::Child>);

#[cfg(unix)]
impl HeldFetch {
    /// Returns once the ssh and the guard both run: a signal before the guard starts finds the step
    /// unguarded.
    fn start(name: &str) -> Self {
        use std::os::unix::process::CommandExt;
        use std::process::Stdio;
        let dir = scratch(name);
        script(&dir.join("bin/ssh"), "exec sleep 120");
        let child = ssh_fetch(&dir, false)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let held = Self(Some(child));
        let ready = within(30, || {
            held.member("sleep").is_some() && held.member("fetch-guard").is_some()
        });
        assert!(ready, "{:?}", held.members());
        held
    }

    fn id(&self) -> String {
        self.0.as_ref().unwrap().id().to_string()
    }

    /// The id and the arguments of each process of the group that runs. oscn waiting to be reaped
    /// is a zombie, which does not.
    fn members(&self) -> Vec<(String, Vec<String>)> {
        let group = self.id();
        let out = Command::new("ps")
            .args(["-A", "-ww", "-o", "pid=", "-o", "pgid=", "-o", "stat=", "-o", "args="])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let mut words = l.split_whitespace().map(str::to_owned);
                let (pid, pgid, stat) = (words.next()?, words.next()?, words.next()?);
                (pgid == group && !stat.starts_with('Z')).then(|| (pid, words.collect()))
            })
            .collect()
    }

    /// The id of the process with an argument equal to `arg`.
    fn member(&self, arg: &str) -> Option<String> {
        self.members()
            .into_iter()
            .find(|(_, args)| args.iter().any(|a| a == arg))
            .map(|(pid, _)| pid)
    }

    /// Kills what is left of the group, then returns the status oscn ended with. A drop calls it
    /// while a failed test unwinds, so it must not panic.
    fn end(&mut self) -> Option<std::process::ExitStatus> {
        let mut oscn = self.0.take()?;
        send("KILL", &format!("-{}", oscn.id()));
        oscn.wait().ok()
    }
}

#[cfg(unix)]
impl Drop for HeldFetch {
    fn drop(&mut self) {
        let _ = self.end();
    }
}

#[cfg(unix)]
#[test]
fn a_fetch_ended_by_a_signal_leaves_no_git_process_behind() {
    use std::os::unix::process::ExitStatusExt;
    for (signal, number) in [("TERM", 15), ("KILL", 9)] {
        let mut fetch = HeldFetch::start(&format!("target_fetch_{}", signal.to_lowercase()));
        send(signal, &fetch.id());
        let gone = within(10, || fetch.members().is_empty());
        assert!(gone, "{:?} still run after {signal}", fetch.members());
        assert_eq!(fetch.end().and_then(|s| s.signal()), Some(number));
    }
}

/// The guard runs as `/proc/self/exe`, which would name it `exe` in `ps`, `top` and `pgrep`.
#[cfg(target_os = "linux")]
#[test]
fn a_fetch_guard_carries_the_name_of_oscn() {
    let fetch = HeldFetch::start("target_fetch_name");
    let proc = Path::new("/proc").join(fetch.member("fetch-guard").unwrap());
    let cmdline = fs::read_to_string(proc.join("cmdline")).unwrap();
    assert_eq!(cmdline.split('\0').next(), Some(env!("CARGO_BIN_EXE_oscn")));
    let mut comm = String::new();
    let named = within(10, || {
        comm = fs::read_to_string(proc.join("comm")).unwrap();
        comm == "oscn\n"
    });
    assert!(named, "{comm:?}");
}

/// A child killed and reaped when dropped, after the process `under` it, so that a failed assertion
/// leaves neither running. std does not signal a child it has already reaped.
#[cfg(unix)]
struct Reaped {
    child: std::process::Child,
    under: Option<String>,
}

#[cfg(unix)]
impl Drop for Reaped {
    fn drop(&mut self) {
        if let Some(pid) = &self.under {
            send("KILL", pid);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The second sleep is a child of `sh`, not of the test that runs the guard, so it is no sibling.
#[cfg(unix)]
#[test]
fn a_fetch_guard_kills_only_a_process_of_its_own_parent() {
    use std::io::BufRead;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Stdio;
    let guard = |pid: &str| {
        Command::new(env!("CARGO_BIN_EXE_oscn"))
            .args(["fetch-guard", pid])
            .stdin(Stdio::null())
            .status()
            .unwrap()
    };
    let child = Command::new("sleep").arg("30").spawn().unwrap();
    let mut sibling = Reaped { child, under: None };
    assert!(guard(&sibling.child.id().to_string()).success());
    let mut ended = None;
    within(5, || {
        ended = sibling.child.try_wait().unwrap();
        ended.is_some()
    });
    assert_eq!(ended.and_then(|s| s.signal()), Some(9));
    let mut child = Command::new("sh")
        .args(["-c", "sleep 30 & echo $!; wait"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut sh = Reaped { child, under: None };
    let mut line = String::new();
    std::io::BufReader::new(stdout).read_line(&mut line).unwrap();
    let nephew = line.trim();
    sh.under = Some(nephew.to_owned());
    assert!(guard(nephew).success());
    assert!(running(nephew), "the guard killed {nephew}");
}

/// What a guard asks of `sh` when its pipe closes, with the step reaped first when `reaped`. The
/// `sh` on the guard's `PATH` is a fake that records its arguments, so no guard signals anything,
/// even one that takes a reaped id for the step.
#[cfg(target_os = "linux")]
fn signals_of_a_guard(name: &str, reaped: bool) -> String {
    use std::process::Stdio;
    let dir = scratch(name);
    let record = dir.join("record");
    script(
        &dir.join("bin/sh"),
        &format!("printf '%s\\n' \"$*\" >> '{}'", record.display()),
    );
    let child = Command::new("sleep").arg("30").spawn().unwrap();
    let mut step = Reaped { child, under: None };
    let pid = step.child.id().to_string();
    let child = Command::new(env!("CARGO_BIN_EXE_oscn"))
        .args(["fetch-guard", &pid])
        .env("PATH", dir.join("bin"))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut guard = Reaped { child, under: None };
    // The guard sleeps with the stat open once it waits on its pipe.
    let proc = Path::new("/proc").join(guard.child.id().to_string());
    let stat = Path::new("/proc").join(&pid).join("stat");
    let waits = within(10, || {
        let holds = fs::read_dir(proc.join("fd"))
            .unwrap()
            .flatten()
            .any(|fd| fs::read_link(fd.path()).is_ok_and(|to| to == stat));
        holds && fs::read_to_string(proc.join("stat")).unwrap().contains(") S ")
    });
    assert!(waits, "the guard does not wait on its pipe");
    if reaped {
        step.child.kill().unwrap();
        step.child.wait().unwrap();
    }
    drop(guard.child.stdin.take());
    assert!(guard.child.wait().unwrap().success());
    fs::read_to_string(record).unwrap_or_default()
}

#[cfg(target_os = "linux")]
#[test]
fn a_fetch_guard_signals_nothing_once_its_step_is_reaped() {
    let live = signals_of_a_guard("guard_step_live", false);
    assert!(live.contains("-s STOP") && live.contains("-s KILL"), "{live}");
    assert_eq!(signals_of_a_guard("guard_step_reaped", true), "");
}

#[test]
fn the_help_lists_no_fetch_guard() {
    let out = oscn(&["--help"]);
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && help.contains("check"), "{help}");
    assert!(!help.contains("fetch-guard"), "{help}");
}

/// The findings `--fix` rewrites in the fixture, by message, but those of `GUARDED`.
const FIXED: &[&str] = &[
    "@api.multi no longer exists",
    "group_operator is renamed",
    "self._cr is deprecated",
    "self._uid is deprecated",
    "self._context is deprecated",
    "sudo(user)",
    "track_visibility=",
    "the <tree> view is renamed",
    "view_mode 'tree' is renamed",
    "OD306 mode 'tree' is renamed",
    "view type 'tree' is renamed",
    "the server no longer knows t-esc",
    "Odoo refuses t-esc",
    "OD125 flush()",
    "OD126 flush()",
    "OD125 invalidate_cache()",
    "OD126 invalidate_cache()",
    "OD125 refresh()",
    "OD126 refresh()",
    "OD125 check_access_r",
    "OD126 check_access_r",
    "OD126 user_has_groups()",
    "OD126 message_post(subtype=)",
    "OD125 type='json'",
];

/// The findings of `FIXED` that a view of their tree keeps unfixed, that an `<attribute>` or an
/// arch without templates holds, that are on a field a class with `_inherit` may redefine, or that
/// rename a method a class of the scan binds, by their path and position.
const GUARDED: &[&str] = &[
    "custom/arch_directives191/views/views.xml:33:17: OD325",
    "custom/arch_directives191/views/views.xml:56:17: OD325",
    "custom/legacy14/models/upgrade.py:7:49: OD125",
    "custom/legacy17/models/upgrade.py:11:14: OD126",
    "custom/modern20/views/pages.xml:5:13: OD325",
    "custom/modern20/views/pages.xml:18:21: OD325",
    "custom/modern20/views/pages.xml:42:9: OD325",
    "custom/modern20/views/pages.xml:47:13: OD325",
    "custom/modern20/views/pages.xml:52:9: OD325",
    "custom/orm_overrides/models/branch_defs.py:106:28: OD126",
    "custom/orm_overrides/models/branch_defs.py:109:21: OD126",
    "custom/orm_overrides/models/loop_defs.py:123:32: OD126",
    "custom/orm_overrides/models/loop_defs.py:126:21: OD126",
    "custom/saas181/models/upgrade.py:7:49: OD125",
    "custom/saas181/models/upgrade.py:14:21: OD126",
    "custom/tree_paths/views/partner.xml:8:21: OD306",
    "custom/tree_paths/views/partner.xml:29:13: OD306",
    "custom/tree_paths/views/partner.xml:48:13: OD306",
];

#[test]
fn a_diff_writes_nothing_and_a_second_fix_changes_nothing() {
    let dir = scratch("fix_fixtures");
    copy_dir(&fixtures().join("custom"), &dir.join("custom"));
    copy_dir(&fixtures().join("core"), &dir.join("core"));
    let checked = ["custom", "--addons-path", "core"];
    let before = contents(&dir);
    let (code, diff, stderr) = run(check_in(&dir, &[&checked[..], &["--diff"]].concat()));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(contents(&dir) == before, "--diff wrote");
    insta::assert_snapshot!(diff);

    let (code, _, stderr) = run(check_in(&dir, &[&checked[..], &["--fix"]].concat()));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("fixed 41 diagnostics in 17 files"), "{stderr}");
    let fixed = contents(&dir);
    let (_, _, stderr) = run(check_in(&dir, &[&checked[..], &["--fix"]].concat()));
    assert!(stderr.contains("fixed 0 diagnostics in 0 files"), "{stderr}");
    assert!(contents(&dir) == fixed, "the second --fix wrote");

    let (_, stdout, stderr) = run(check_in(&dir, &checked));
    assert!(stderr.contains(" modules ("), "{stderr}");
    let left = stdout.lines().filter(|l| FIXED.iter().any(|m| l.contains(m)));
    let left: Vec<&str> = left.filter(|l| !GUARDED.iter().any(|g| l.contains(g))).collect();
    assert!(left.is_empty(), "{left:?}");
    for guarded in GUARDED {
        assert!(stdout.contains(guarded), "{guarded}: {stdout}");
    }
}

/// A module of `series` named `name` under `dir/mods`, holding `files` under `models/`.
fn module(dir: &Path, name: &str, series: &str, files: &[(&str, &[u8])]) -> PathBuf {
    let root = dir.join("mods").join(name);
    fs::create_dir_all(root.join("models")).unwrap();
    let manifest = format!(
        "{{\"name\": \"{name}\", \"version\": \"{series}.1.0.0\", \"depends\": [\"base\"], \"license\": \"LGPL-3\"}}\n"
    );
    fs::write(root.join("__manifest__.py"), manifest).unwrap();
    for (file, bytes) in files {
        fs::write(root.join("models").join(file), bytes).unwrap();
    }
    root.join("models")
}

/// Lists `files`, under `models/` of the module, in the manifest's data.
fn load(models: &Path, files: &[&str]) {
    let data: Vec<String> = files.iter().map(|f| format!("\"models/{f}\"")).collect();
    let manifest = models.parent().unwrap().join("__manifest__.py");
    let text = fs::read_to_string(&manifest).unwrap();
    let listed = format!("\"data\": [{}], \"depends\"", data.join(", "));
    fs::write(&manifest, text.replace("\"depends\"", &listed)).unwrap();
}

const AVERAGED: &str = "from odoo import fields, models\n\n\nclass X(models.Model):\n    _inherit = 'res.partner'\n\n    x = fields.Float(group_operator='avg')\n";

#[test]
fn the_summary_counts_one_of_each_in_the_singular() {
    let dir = scratch("summary_singular");
    // A manifest with no license is the module's one file and one finding, OD507.
    let manifest = module(&dir, "lone", "18.0", &[])
        .parent()
        .unwrap()
        .join("__manifest__.py");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(&manifest, text.replace(", \"license\": \"LGPL-3\"", "")).unwrap();
    let (code, _, stderr) = run(check_in(&dir, &["mods"]));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("1 diagnostic in 1 module (1 indexed, 1 file) in "),
        "{stderr}"
    );
}

#[test]
fn a_fix_keeps_the_bom_and_the_crlf_line_ends() {
    let dir = scratch("fix_bytes");
    let src = "\u{feff}from odoo import api, fields, models\r\n\r\n\r\nclass X(models.Model):\r\n    _inherit = 'res.partner'\r\n\r\n    x = fields.Float(group_operator='avg')\r\n\r\n    @api.multi\r\n    def f(self):\r\n        return self\r\n";
    let models = module(&dir, "bytes", "18.0", &[("x.py", src.as_bytes())]);
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--fix"]));
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("fixed 2 diagnostics in 1 file\n"), "{stderr}");
    let expected = "\u{feff}from odoo import fields, models\r\n\r\n\r\nclass X(models.Model):\r\n    _inherit = 'res.partner'\r\n\r\n    x = fields.Float(aggregator='avg')\r\n\r\n    def f(self):\r\n        return self\r\n";
    assert_eq!(
        String::from_utf8(fs::read(models.join("x.py")).unwrap()).unwrap(),
        expected
    );
}

/// `bytes` with each `(offset, length, text)` written over, last first, as every edit is an offset
/// into the original.
fn replace_all(bytes: &[u8], mut edits: Vec<(u64, u64, String)>) -> Vec<u8> {
    edits.sort_by_key(|e| std::cmp::Reverse(e.0));
    let mut out = bytes.to_vec();
    for (at, len, text) in edits {
        let at = usize::try_from(at).unwrap();
        let end = at + usize::try_from(len).unwrap();
        out.splice(at..end, text.into_bytes());
    }
    out
}

#[test]
fn sarif_and_json_fixes_write_what_fix_writes() {
    let dir = scratch("fix_in_output");
    let src = format!("{AVERAGED}\n    def f(self):\n        return self._cr\n");
    let models = module(&dir, "reported", "19.0", &[("x.py", src.as_bytes())]);
    let report = |format: &str| -> serde_json::Value {
        let (code, stdout, stderr) = run(check_in(&dir, &["mods", "--format", format]));
        assert_eq!(code, Some(1), "{stderr}");
        serde_json::from_str(&stdout).unwrap()
    };
    let number = |v: &serde_json::Value| v.as_u64().unwrap();
    let text = |v: &serde_json::Value| v.as_str().unwrap().to_owned();
    let sarif = report("sarif");
    let results = sarif["runs"][0]["results"].as_array().unwrap();
    assert_eq!(results.len(), 2, "{sarif}");
    let mut replacements = vec![];
    for change in results
        .iter()
        .flat_map(|r| r["fixes"][0]["artifactChanges"].as_array().unwrap())
    {
        assert_eq!(change["artifactLocation"]["uri"], "mods/reported/models/x.py");
        for r in change["replacements"].as_array().unwrap() {
            let region = &r["deletedRegion"];
            let (at, len) = (number(&region["byteOffset"]), number(&region["byteLength"]));
            let span = usize::try_from(at).unwrap()..usize::try_from(at + len).unwrap();
            assert_eq!(text(&region["snippet"]["text"]).as_bytes(), &src.as_bytes()[span]);
            replacements.push((at, len, text(&r["insertedContent"]["text"])));
        }
    }
    let json = report("json");
    let edits: Vec<_> = json
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|f| f["fix"]["edits"].as_array().unwrap())
        .map(|e| {
            let (start, end) = (number(&e["start"]), number(&e["end"]));
            (start, end - start, text(&e["replacement"]))
        })
        .collect();
    assert_eq!(edits.len(), 2, "{json}");
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--fix"]));
    assert_eq!(code, Some(0), "{stderr}");
    let written = fs::read(models.join("x.py")).unwrap();
    assert!(String::from_utf8_lossy(&written).contains("return self.env.cr\n"));
    assert_eq!(replace_all(src.as_bytes(), replacements), written);
    assert_eq!(replace_all(src.as_bytes(), edits), written);
}

/// One finding a file, in a file that opens with a byte order mark, behind a letter of two bytes and
/// an emoji of four, which UTF-16 counts as two.
#[test]
fn formats_count_the_same_column_in_xml_js_python_and_csv() {
    let dir = scratch("wide_columns");
    let view = tree_view("wide", "").replace("res.partner", "res.partner<!--\u{e9}\u{1f600}-->");
    let sources = [
        ("wide.xml", view.as_str(), "OD306", "<tree"),
        ("broken.xml", "<!--\u{e9}\u{1f600}--><a></b>", "OD000", "</b>"),
        ("wide.js", "/*\u{e9}\u{1f600}*/ debugger;", "OD612", "debugger"),
        (
            "x.py",
            "X = '\u{e9}\u{1f600}'  # odooscan: ignore[OD997]",
            "OD001",
            "OD997",
        ),
        ("res.partner.csv", "id,name\r\n\u{e9}\u{1f600},A,B", "OD333", "B"),
    ];
    let texts = sources.map(|(_, text, ..)| format!("\u{feff}{text}\r\n"));
    let files: Vec<(&str, &[u8])> = sources.iter().zip(&texts).map(|(s, t)| (s.0, t.as_bytes())).collect();
    let models = module(&dir, "wide", "18.0", &files);
    load(&models, &["wide.xml", "broken.xml", "res.partner.csv"]);
    let root = models.parent().unwrap();
    fs::create_dir_all(root.join("static/src")).unwrap();
    fs::rename(models.join("wide.js"), root.join("static/src/wide.js")).unwrap();
    let manifest = root.join("__manifest__.py");
    let bundled = "\"assets\": {\"web.assets_backend\": [\"wide/static/src/wide.js\"]}, \"depends\"";
    let listed = fs::read_to_string(&manifest).unwrap().replace("\"depends\"", bundled);
    fs::write(&manifest, listed).unwrap();

    let report = |format: &str| {
        let (code, stdout, stderr) = run(check_in(&dir, &["mods", "--format", format]));
        assert_eq!(code, Some(1), "{stderr}");
        stdout
    };
    let parsed = |format: &str| serde_json::from_str::<serde_json::Value>(&report(format)).unwrap();
    let (json, sarif) = (parsed("json"), parsed("sarif"));
    let [text, github, markdown, junit] = ["text", "github", "markdown", "junit"].map(report);
    assert_eq!(sarif["runs"][0]["columnKind"], "unicodeCodePoints");
    for ((file, _, code, at), source) in sources.iter().zip(&texts) {
        let before = &source[..source.find(at).unwrap()];
        let line = before.matches('\n').count() + 1;
        let start = before.rfind('\n').map_or("\u{feff}".len(), |at| at + 1);
        let column = before[start..].chars().count() + 1;
        let of = |list: &serde_json::Value, key: &str| {
            let mut found = list.as_array().unwrap().iter();
            found.find(|f| f[key] == *code).unwrap().clone()
        };
        let finding = of(&json, "code");
        assert_eq!(
            (&finding["line"], &finding["column"]),
            (&line.into(), &column.into()),
            "{file}"
        );
        let result = of(&sarif["runs"][0]["results"], "ruleId");
        let region = &result["locations"][0]["physicalLocation"]["region"];
        assert_eq!(
            (&region["startLine"], &region["startColumn"]),
            (&line.into(), &column.into()),
            "{file}"
        );
        assert!(text.contains(&format!("{file}:{line}:{column}: {code} ")), "{text}");
        assert!(
            github.contains(&format!("{file},line={line},col={column},title={code} ")),
            "{github}"
        );
        assert!(
            markdown.contains(&format!("- **{line}:{column}** [{code}]")),
            "{markdown}"
        );
        assert!(junit.contains(&format!("{file}:{line}:{column} ")), "{junit}");
        if *code == "OD306" {
            let offset = serde_json::Value::from(before.len() + 1);
            assert_eq!(finding["fix"]["edits"][0]["start"], offset);
            let change = &result["fixes"][0]["artifactChanges"][0];
            let first = change["replacements"].as_array().unwrap().last().unwrap();
            assert_eq!(first["deletedRegion"]["byteOffset"], offset);
        }
    }
}

/// A list view of `id` in an `<odoo>` document, its lines ended by `eol`.
fn tree_view(id: &str, eol: &str) -> String {
    [
        "<odoo>",
        &format!("    <record id=\"{id}\" model=\"ir.ui.view\">"),
        "        <field name=\"model\">res.partner</field>",
        "        <field name=\"arch\" type=\"xml\"><tree string=\"NAME\"><field name=\"name\"/></tree></field>",
        "    </record>",
        "</odoo>",
        "",
    ]
    .join(eol)
}

#[test]
fn an_xml_fix_keeps_its_bytes_and_skips_a_text_that_is_not_them() {
    let dir = scratch("fix_xml_bytes");
    let latin1 = |id: &str, name: &[u8]| {
        let text = format!(
            "<?xml version=\"1.0\" encoding=\"ISO-8859-1\"?>\n{}",
            tree_view(id, "\n")
        );
        let (head, tail) = text.split_once("NAME").unwrap();
        [head.as_bytes(), name, tail.as_bytes()].concat()
    };
    let accented = latin1("accented", b"R\xe9sum\xe9");
    let ascii = latin1("ascii", b"Resume");
    let crlf = format!("\u{feff}<?xml version=\"1.0\"?>\r\n{}", tree_view("crlf", "\r\n"));
    let files: [(&str, &[u8]); 3] = [
        ("accented.xml", &accented),
        ("ascii.xml", &ascii),
        ("crlf.xml", crlf.as_bytes()),
    ];
    let models = module(&dir, "xml_bytes", "18.0", &files);
    load(&models, &["accented.xml", "ascii.xml", "crlf.xml"]);
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--fix"]));
    assert_eq!(code, Some(1), "{stderr}");
    // The accented file has no fix to drop as stale, rather than one that no longer matches.
    assert!(
        stderr.contains("fixed 2 diagnostics in 2 files") && !stderr.contains("not fixed"),
        "{stderr}"
    );
    let listed = |bytes: &[u8]| String::from_utf8_lossy(bytes).replace("tree", "list").into_bytes();
    let read = |file: &str| fs::read(models.join(file)).unwrap();
    assert_eq!(read("accented.xml"), accented);
    assert_eq!(read("ascii.xml"), listed(&ascii));
    assert_eq!(read("crlf.xml"), listed(crlf.as_bytes()));
}

#[test]
fn baselined_and_suppressed_findings_stay_unfixed() {
    let dir = scratch("fix_hidden");
    let models = module(&dir, "hidden", "18.0", &[("baselined.py", AVERAGED.as_bytes())]);
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--write-baseline"]));
    assert_eq!(code, Some(0), "{stderr}");
    let suppressed = AVERAGED.replace("'avg')", "'avg')  # odooscan: ignore[OD108]");
    fs::write(models.join("suppressed.py"), &suppressed).unwrap();
    fs::write(models.join("reported.py"), AVERAGED).unwrap();
    let baseline = "--baseline=odooscan-baseline.json";
    let (code, _, stderr) = run(check_in(&dir, &["mods", baseline, "--fix"]));
    assert_eq!(code, Some(0), "{stderr}");
    let read = |file: &str| fs::read_to_string(models.join(file)).unwrap();
    assert_eq!(read("baselined.py"), AVERAGED);
    assert_eq!(read("suppressed.py"), suppressed);
    assert_eq!(read("reported.py"), AVERAGED.replace("group_operator", "aggregator"));
    assert_eq!(stderr.matches("the baseline hid").count(), 1, "{stderr}");
    // Nothing is left to write, so the findings come from the one scan.
    let (code, _, stderr) = run(check_in(&dir, &["mods", baseline, "--fix"]));
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stderr.matches("the baseline hid").count(), 1, "{stderr}");
}

#[test]
fn a_hidden_api_multi_keeps_the_api_import() {
    let dir = scratch("fix_shared");
    let multi = |name: &str| format!("\n    @api.multi\n    def {name}(self):\n        return self\n");
    let class = "from odoo import api, models\n\n\nclass X(models.Model):\n    _inherit = 'res.partner'\n";
    let once = format!("{class}{}", multi("f"));
    let models = module(&dir, "shared", "18.0", &[("baselined.py", once.as_bytes())]);
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--write-baseline"]));
    assert_eq!(code, Some(0), "{stderr}");
    let twice = format!("{once}{}", multi("g"));
    let suppressed = twice.replace(
        "    @api.multi\n    def g",
        "    # odooscan: ignore[OD107]\n    @api.multi\n    def g",
    );
    for (file, text) in [
        ("baselined.py", &twice),
        ("suppressed.py", &suppressed),
        ("reported.py", &twice),
    ] {
        fs::write(models.join(file), text).unwrap();
    }
    let baseline = "--baseline=odooscan-baseline.json";
    let (code, diff, stderr) = run(check_in(&dir, &["mods", baseline, "--diff"]));
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(
        diff.matches("-from odoo import api, models\n+from odoo import models\n")
            .count(),
        1,
        "{diff}"
    );
    let (code, _, stderr) = run(check_in(&dir, &["mods", baseline, "--fix"]));
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("fixed 4 diagnostics in 3 files\n"), "{stderr}");
    let read = |file: &str| fs::read_to_string(models.join(file)).unwrap();
    let dropped =
        |text: &str, name: &str| text.replace(&format!("    @api.multi\n    def {name}"), &format!("    def {name}"));
    assert_eq!(read("baselined.py"), dropped(&twice, "g"));
    assert_eq!(read("suppressed.py"), dropped(&suppressed, "f"));
    let unused = dropped(&dropped(&twice, "f"), "g").replace("api, ", "");
    assert_eq!(read("reported.py"), unused);
}

#[test]
fn an_api_import_another_file_may_take_stays() {
    let dir = scratch("fix_taken");
    let src = "from odoo import api, models\n\n\nclass X(models.Model):\n    _inherit = 'res.partner'\n\n    @api.multi\n    def f(self):\n        return self\n";
    let starred = "from .a import *\n\n\nclass Y(models.Model):\n    _inherit = 'res.users'\n\n    @api.depends('name')\n    def g(self):\n        pass\n";
    let named = "from .c import X\n";
    let files: [(&str, &[u8]); 4] = [
        ("a.py", src.as_bytes()),
        ("b.py", starred.as_bytes()),
        ("c.py", src.as_bytes()),
        ("d.py", named.as_bytes()),
    ];
    let models = module(&dir, "taken", "18.0", &files);
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--fix"]));
    assert_eq!(code, Some(0), "{stderr}");
    let dropped = src.replace("    @api.multi\n", "");
    assert_eq!(fs::read_to_string(models.join("a.py")).unwrap(), dropped);
    assert_eq!(
        fs::read_to_string(models.join("c.py")).unwrap(),
        dropped.replace("api, ", "")
    );
}

#[test]
fn an_api_import_a_dependent_addon_may_take_stays() {
    let dir = scratch("fix_dependent");
    let src = "from odoo import api, models\n\n\nclass X(models.Model):\n    _inherit = 'res.partner'\n\n    @api.multi\n    def f(self):\n        return self\n";
    let models = module(&dir, "lib", "18.0", &[("x.py", src.as_bytes())]);
    let dynamic = "import importlib\n\n\ndef load(name):\n    return importlib.import_module(name)\n";
    let user = module(&dir, "user", "18.0", &[("load.py", dynamic.as_bytes())]);
    let manifest = user.parent().unwrap().join("__manifest__.py");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(&manifest, text.replace("[\"base\"]", "[\"lib\"]")).unwrap();
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--fix"]));
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        fs::read_to_string(models.join("x.py")).unwrap(),
        src.replace("    @api.multi\n", "")
    );
}

#[test]
fn a_method_rename_a_class_of_another_module_may_override_stays() {
    let call = "from odoo import http\nfrom odoo.http import request\n\n\nclass C(http.Controller):\n    @http.route('/p', auth='user')\n    def p(self, i):\n        return request.env['res.partner'].browse(i).check_access_rule('read')\n";
    let fixed = call.replace("check_access_rule(", "check_access(");
    let mixin = "class Guarded:\n    def check_access_rule(self, operation):\n        return None\n";
    let latin = |text: &str| [b"# -*- coding: latin-1 -*-\n# \xe9\n".as_slice(), text.as_bytes()].concat();
    let (unread, unread_other) = (latin(mixin), latin(&mixin.replace("_rule", "_other")));
    // Odoo imports a test file only for a test run, and an upgrade script on its own.
    for (name, over, expected) in [
        ("fix_renamed", None, &fixed),
        (
            "fix_overridden",
            Some(("models/guard.py", mixin.as_bytes())),
            &call.to_owned(),
        ),
        (
            "fix_unread_override",
            Some(("models/guard.py", &unread[..])),
            &call.to_owned(),
        ),
        ("fix_unread_other", Some(("models/guard.py", &unread_other[..])), &fixed),
        (
            "fix_test_override",
            Some(("tests/test_guard.py", mixin.as_bytes())),
            &fixed,
        ),
        (
            "fix_upgrade_override",
            Some(("migrations/18.0.1.0.0/post-a.py", mixin.as_bytes())),
            &fixed,
        ),
    ] {
        let dir = scratch(name);
        let models = module(&dir, "shop", "18.0", &[("main.py", call.as_bytes())]);
        let guard = dir.join("core/guard");
        fs::create_dir_all(&guard).unwrap();
        if let Some((rel, bytes)) = over {
            fs::create_dir_all(guard.join(rel).parent().unwrap()).unwrap();
            fs::write(guard.join(rel), bytes).unwrap();
        }
        let manifest = "{'name': 'guard', 'version': '18.0.1.0.0', 'depends': ['base'], 'license': 'LGPL-3'}\n";
        fs::write(guard.join("__manifest__.py"), manifest).unwrap();
        let (_, _, stderr) = run(check_in(&dir, &["mods", "--addons-path", "core", "--fix"]));
        assert_eq!(
            &fs::read_to_string(models.join("main.py")).unwrap(),
            expected,
            "{name}: {stderr}"
        );
    }
    // One test run imports the tests of every module it installs, so a call in a test file may
    // reach a class of a test file of another module, which module code never reaches.
    let dir = scratch("fix_test_beside_override");
    let models = module(&dir, "shop", "18.0", &[("main.py", call.as_bytes())]);
    let tests = models.parent().unwrap().join("tests");
    fs::create_dir_all(&tests).unwrap();
    fs::write(tests.join("test_call.py"), call).unwrap();
    let guard = module(&dir, "guard", "18.0", &[]).parent().unwrap().join("tests");
    fs::create_dir_all(&guard).unwrap();
    fs::write(guard.join("test_guard.py"), mixin).unwrap();
    let (_, _, stderr) = run(check_in(&dir, &["mods", "--fix"]));
    let read = |path: PathBuf| fs::read_to_string(path).unwrap();
    assert_eq!(read(tests.join("test_call.py")), call, "{stderr}");
    assert_eq!(read(models.join("main.py")), fixed, "{stderr}");
    // A module of another series cannot share a database with the caller.
    let dir = scratch("fix_other_series_override");
    let models = module(&dir, "shop", "18.0", &[("main.py", call.as_bytes())]);
    module(&dir, "guard", "17.0", &[("guard.py", mixin.as_bytes())]);
    let (_, _, stderr) = run(check_in(&dir, &["mods", "--fix"]));
    assert_eq!(read(models.join("main.py")), fixed, "{stderr}");
}

#[cfg(unix)]
#[test]
fn a_method_rename_beside_a_python_file_the_scan_cannot_open_stays() {
    use std::os::unix::fs::PermissionsExt;
    let call = "from odoo import http\nfrom odoo.http import request\n\n\nclass C(http.Controller):\n    @http.route('/p', auth='user')\n    def p(self, i):\n        return request.env['res.partner'].browse(i).check_access_rule('read')\n";
    let dir = scratch("fix_unopened_override");
    let models = module(
        &dir,
        "shop",
        "18.0",
        &[("main.py", call.as_bytes()), ("guard.py", b"X = 1\n")],
    );
    fs::set_permissions(models.join("guard.py"), fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(models.join("guard.py")).is_ok() {
        eprintln!("skipped: this user reads a file without permissions, as root does");
        return;
    }
    let (_, _, stderr) = run(check_in(&dir, &["mods", "--fix"]));
    fs::set_permissions(models.join("guard.py"), fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(fs::read_to_string(models.join("main.py")).unwrap(), call, "{stderr}");
}

#[test]
fn an_api_multi_of_12_0_keeps_the_api_import() {
    let dir = scratch("fix_shared_12");
    let src = "from odoo import api, models\n\n\nclass X(models.Model):\n    _inherit = 'res.partner'\n\n    @api.multi\n    def f(self):\n        return self\n";
    let models = module(&dir, "early", "12.0", &[("x.py", src.as_bytes())]);
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--fix"]));
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(fs::read_to_string(models.join("x.py")).unwrap(), src);
}

#[test]
fn a_finding_of_the_target_series_only_is_fixed_under_it() {
    let dir = scratch("fix_target");
    let models = module(&dir, "port", "17.0", &[("x.py", AVERAGED.as_bytes())]);
    let core = fixtures().join("core");
    let core = core.to_str().unwrap();
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--addons-path", core, "--fix"]));
    assert_eq!(
        (code, fs::read_to_string(models.join("x.py")).unwrap()),
        (Some(0), AVERAGED.to_owned()),
        "{stderr}"
    );
    let (code, stdout, stderr) = run(check_in(
        &dir,
        &["mods", "--addons-path", core, "--target-series", "18.0", "--fix"],
    ));
    // The manifest version still names 17.0, which 18.0 will not install and no fix rewrites.
    assert_eq!(code, Some(1), "{stderr}");
    let left: Vec<&str> = stdout.lines().filter(|l| l.contains(": OD")).collect();
    assert!(left.len() == 1 && left[0].contains(": OD509 "), "{stdout}");
    assert_eq!(
        fs::read_to_string(models.join("x.py")).unwrap(),
        AVERAGED.replace("group_operator", "aggregator")
    );
}

#[test]
fn fix_and_diff_refuse_the_flags_they_cannot_honour() {
    let dir = scratch("fix_conflicts");
    module(&dir, "conflicts", "18.0", &[("x.py", AVERAGED.as_bytes())]);
    for flags in [
        &["--fix", "--diff"][..],
        &["--diff", "--format", "json"],
        &["--diff", "--statistics"],
        &["--fix", "--write-baseline"],
        &["--diff", "--write-baseline"],
    ] {
        let (code, _, stderr) = run(check_in(&dir, &[&["mods"][..], flags].concat()));
        assert_eq!(code, Some(2), "{flags:?}");
        assert!(stderr.contains("cannot be used with"), "{flags:?}: {stderr}");
    }
    assert_eq!(
        fs::read_to_string(dir.join("mods/conflicts/models/x.py")).unwrap(),
        AVERAGED
    );
    assert!(!dir.join("odooscan-baseline.json").exists());
}

#[test]
fn no_baseline_reports_and_fixes_the_findings_of_the_baseline_key() {
    let dir = scratch("no_baseline");
    let models = module(&dir, "kept", "18.0", &[("x.py", AVERAGED.as_bytes())]);
    fs::write(dir.join("odooscan.toml"), "baseline = \"odooscan-baseline.json\"\n").unwrap();
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--write-baseline"]));
    assert_eq!(code, Some(0), "{stderr}");
    let recorded = fs::read(dir.join("odooscan-baseline.json")).unwrap();
    let (code, _, stderr) = run(check_in(&dir, &["mods"]));
    assert_eq!(code, Some(0), "{stderr}");
    let (code, stdout, stderr) = run(check_in(&dir, &["mods", "--no-baseline"]));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stdout.contains("OD108"), "{stdout}");
    assert!(!stderr.contains("the baseline hid"), "{stderr}");
    let (code, stdout, stderr) = run(check_in(&dir, &["mods", "--diff", "--no-baseline"]));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stdout.contains("aggregator"), "{stdout}");
    assert_eq!(fs::read_to_string(models.join("x.py")).unwrap(), AVERAGED);
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--fix", "--no-baseline"]));
    assert_eq!(code, Some(0), "{stderr}");
    assert!(!stderr.contains("the baseline hid"), "{stderr}");
    assert_eq!(
        fs::read_to_string(models.join("x.py")).unwrap(),
        AVERAGED.replace("group_operator", "aggregator")
    );
    assert_eq!(fs::read(dir.join("odooscan-baseline.json")).unwrap(), recorded);
    let (code, _, stderr) = run(check_in(&dir, &["mods"]));
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("findings in the baseline are fixed"), "{stderr}");
}

#[test]
fn no_baseline_refuses_the_flags_that_name_a_baseline() {
    let dir = scratch("no_baseline_conflicts");
    module(&dir, "conflicts", "18.0", &[("x.py", AVERAGED.as_bytes())]);
    for flags in [
        &["--no-baseline", "--baseline=x.json"][..],
        &["--no-baseline", "--write-baseline"],
    ] {
        let (code, _, stderr) = run(check_in(&dir, &[&["mods"][..], flags].concat()));
        assert_eq!(code, Some(2), "{flags:?}");
        assert!(stderr.contains("cannot be used with"), "{flags:?}: {stderr}");
    }
    assert!(!dir.join("odooscan-baseline.json").exists());
}

fn prune_in(dir: &Path, args: &[&str]) -> Command {
    oscn_in(dir, &[&["baseline", "prune", "--no-cache"][..], args].concat())
}

#[test]
fn baseline_prune_drops_the_fixed_entry_and_adds_no_new_finding() {
    let dir = scratch("baseline_prune");
    let models = module(&dir, "pruned", "18.0", &[("x.py", AVERAGED.as_bytes())]);
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--write-baseline"]));
    assert_eq!(code, Some(0), "{stderr}");
    fs::write(models.join("x.py"), AVERAGED.replace("group_operator", "aggregator")).unwrap();
    fs::write(models.join("y.py"), AVERAGED).unwrap();
    let (code, _, stderr) = run(prune_in(&dir, &["mods"]));
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("pruned 1 finding from "), "{stderr}");
    let recorded = fs::read_to_string(dir.join("odooscan-baseline.json")).unwrap();
    assert!(!recorded.contains("x.py") && !recorded.contains("y.py"), "{recorded}");
    let (code, stdout, stderr) = run(check_in(&dir, &["mods", "--baseline=odooscan-baseline.json"]));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stdout.contains("y.py") && !stdout.contains("x.py"), "{stdout}");
    assert!(!stderr.contains("are fixed"), "{stderr}");
}

#[test]
fn baseline_prune_keeps_the_entries_outside_the_run() {
    let dir = scratch("baseline_prune_scope");
    let a = module(&dir, "a", "18.0", &[("x.py", AVERAGED.as_bytes())]);
    let b = module(&dir, "b", "18.0", &[("x.py", AVERAGED.as_bytes())]);
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--write-baseline"]));
    assert_eq!(code, Some(0), "{stderr}");
    for models in [&a, &b] {
        fs::write(models.join("x.py"), AVERAGED.replace("group_operator", "aggregator")).unwrap();
    }
    let recorded = || fs::read_to_string(dir.join("odooscan-baseline.json")).unwrap();
    let (code, _, stderr) = run(prune_in(&dir, &["mods/a"]));
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("pruned 1 finding from "), "{stderr}");
    assert!(
        !recorded().contains("mods/a/") && recorded().contains("mods/b/"),
        "{}",
        recorded()
    );
    let (code, _, stderr) = run(prune_in(&dir, &["mods/b", "--select", "OD5"]));
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("nothing to prune in "), "{stderr}");
    assert!(recorded().contains("mods/b/"), "{}", recorded());
    let (code, _, stderr) = run(prune_in(&dir, &["mods/b"]));
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("pruned 1 finding from "), "{stderr}");
    assert!(!recorded().contains("mods/b/"), "{}", recorded());
}

/// Records the finding of `x.py` in module `name` under `dir`, then fixes it. Returns `models/`.
fn baselined_then_fixed(dir: &Path, name: &str) -> PathBuf {
    let models = module(dir, name, "18.0", &[("x.py", AVERAGED.as_bytes())]);
    let (code, _, stderr) = run(check_in(dir, &["mods", "--write-baseline"]));
    assert_eq!(code, Some(0), "{stderr}");
    fs::write(models.join("x.py"), AVERAGED.replace("group_operator", "aggregator")).unwrap();
    models
}

#[test]
fn baseline_prune_keeps_the_entries_of_a_path_holding_no_module() {
    let dir = scratch("baseline_prune_no_module");
    baselined_then_fixed(&dir, "a");
    for path in ["mods/a/models", "mods/a/models/x.py"] {
        let (code, _, stderr) = run(prune_in(&dir, &[path]));
        assert_eq!(code, Some(0), "{stderr}");
        assert!(stderr.contains("nothing to prune in "), "{path}: {stderr}");
    }
    let recorded = fs::read_to_string(dir.join("odooscan-baseline.json")).unwrap();
    assert!(recorded.contains("mods/a/models/x.py"), "{recorded}");
}

const DEFINES_THING: &str = "from odoo import fields, models\n\n\nclass T(models.Model):\n    _name = 't.thing'\n    _description = 'T'\n\n    a = fields.Char()\n";

const EXTENDS_THING: &str =
    "from odoo import fields, models\n\n\nclass U(models.Model):\n    _inherit = 't.thing'\n\n    b = fields.Char()\n";

const VIEWS_THING: &str = "<odoo>\n    <record id=\"v\" model=\"ir.ui.view\">\n        <field name=\"model\">t.thing</field>\n        <field name=\"arch\" type=\"xml\">\n            <form><field name=\"a\"/><field name=\"nope\"/></form>\n        </field>\n    </record>\n</odoo>\n";

/// A file that does not parse makes the classes of its models unread, which silences the findings
/// on their fields in every other file, so pruning would drop them.
#[test]
fn baseline_prune_writes_nothing_while_a_file_does_not_parse() {
    let dir = scratch("baseline_prune_syntax");
    let core = fixtures().join("core");
    let core = core.to_str().unwrap();
    let models = module(
        &dir,
        "a",
        "18.0",
        &[
            ("t.py", DEFINES_THING.as_bytes()),
            ("u.py", EXTENDS_THING.as_bytes()),
            ("v.xml", VIEWS_THING.as_bytes()),
        ],
    );
    load(&models, &["v.xml"]);
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--addons-path", core, "--write-baseline"]));
    assert_eq!(code, Some(0), "{stderr}");
    let recorded = fs::read(dir.join("odooscan-baseline.json")).unwrap();
    assert!(String::from_utf8_lossy(&recorded).contains("t.thing has no field 'nope'"));
    fs::write(
        models.join("u.py"),
        EXTENDS_THING.replace("b = fields.Char()", "def (:"),
    )
    .unwrap();
    let (code, _, stderr) = run(prune_in(&dir, &["mods", "--addons-path", core]));
    assert_eq!(code, Some(2), "{stderr}");
    assert!(
        stderr.contains("error: the scan cannot read all of mods/a/models/u.py") && stderr.contains("is left as it is"),
        "{stderr}"
    );
    assert_eq!(fs::read(dir.join("odooscan-baseline.json")).unwrap(), recorded);
}

/// Under `--target-series 18.0` a 17.0 module gets the 18.0 rules, which a plain run does not.
#[test]
fn baseline_prune_keeps_the_entries_of_a_rule_the_series_leaves_out() {
    let dir = scratch("baseline_prune_series");
    let core = fixtures().join("core");
    let core = core.to_str().unwrap();
    let models = module(&dir, "a", "17.0", &[("x.py", AVERAGED.as_bytes())]);
    let targeted = ["mods", "--addons-path", core, "--target-series", "18.0"];
    let written = [&targeted[..], &["--select", "OD108", "--write-baseline"]].concat();
    let (code, _, stderr) = run(check_in(&dir, &written));
    assert_eq!(code, Some(0), "{stderr}");
    let recorded = || fs::read_to_string(dir.join("odooscan-baseline.json")).unwrap();
    assert!(recorded().contains("OD108"), "{}", recorded());
    fs::write(models.join("x.py"), AVERAGED.replace("group_operator", "aggregator")).unwrap();
    let (code, _, stderr) = run(prune_in(&dir, &["mods", "--addons-path", core]));
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("nothing to prune in "), "{stderr}");
    assert!(recorded().contains("OD108"), "{}", recorded());
    let (code, _, stderr) = run(prune_in(&dir, &targeted));
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("pruned 1 finding from "), "{stderr}");
    assert!(!recorded().contains("OD108"), "{}", recorded());
}

const NAMES_NO_MODEL: &str = "from odoo import models\n\n\nclass X(models.Model):\n    _inherit = 'res.partner'\n\n    def f(self):\n        return self.env['no.such.model']\n";

/// Without `base` the cross-module rules are off, so a run without the core sees none of theirs.
#[test]
fn baseline_prune_keeps_the_entries_of_a_cross_module_rule_without_base() {
    let dir = scratch("baseline_prune_base");
    let core = fixtures().join("core");
    let core = core.to_str().unwrap();
    let models = module(&dir, "a", "18.0", &[("x.py", NAMES_NO_MODEL.as_bytes())]);
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--addons-path", core, "--write-baseline"]));
    assert_eq!(code, Some(0), "{stderr}");
    let recorded = || fs::read_to_string(dir.join("odooscan-baseline.json")).unwrap();
    assert!(recorded().contains("OD206"), "{}", recorded());
    fs::write(
        models.join("x.py"),
        NAMES_NO_MODEL.replace("no.such.model", "res.partner"),
    )
    .unwrap();
    let (code, _, stderr) = run(prune_in(&dir, &["mods"]));
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        stderr.contains("module base is not indexed") && stderr.contains("nothing to prune in "),
        "{stderr}"
    );
    assert!(recorded().contains("OD206"), "{}", recorded());
    let (code, _, stderr) = run(prune_in(&dir, &["mods", "--addons-path", core]));
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("pruned 1 finding from "), "{stderr}");
    assert!(!recorded().contains("OD206"), "{}", recorded());
}

#[test]
fn baseline_prune_keeps_the_entries_of_an_excluded_file() {
    let dir = scratch("baseline_prune_excluded");
    baselined_then_fixed(&dir, "a");
    let (code, _, stderr) = run(prune_in(&dir, &["mods", "--exclude", "x.py"]));
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("nothing to prune in "), "{stderr}");
    let recorded = fs::read_to_string(dir.join("odooscan-baseline.json")).unwrap();
    assert!(recorded.contains("mods/a/models/x.py"), "{recorded}");
}

/// The findings of a deleted file are gone, while a deleted module is one the run cannot see.
#[test]
fn baseline_prune_drops_a_deleted_file_and_keeps_a_deleted_module() {
    let dir = scratch("baseline_prune_deleted");
    let a = module(&dir, "a", "18.0", &[("x.py", AVERAGED.as_bytes())]);
    module(&dir, "b", "18.0", &[("x.py", AVERAGED.as_bytes())]);
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--write-baseline"]));
    assert_eq!(code, Some(0), "{stderr}");
    fs::remove_file(a.join("x.py")).unwrap();
    fs::remove_dir_all(dir.join("mods/b")).unwrap();
    let (code, _, stderr) = run(prune_in(&dir, &["mods"]));
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("pruned 1 finding from "), "{stderr}");
    let recorded = fs::read_to_string(dir.join("odooscan-baseline.json")).unwrap();
    assert!(
        !recorded.contains("mods/a/") && recorded.contains("mods/b/"),
        "{recorded}"
    );
}

/// The findings the notice of `check` calls fixed, then those prune drops from the same file, each
/// `None` without the message. The file is left as it was.
fn fixed_and_pruned(dir: &Path, args: &[&str]) -> (Option<usize>, Option<usize>) {
    let file = dir.join("odooscan-baseline.json");
    let recorded = fs::read(&file).unwrap();
    let count = |stderr: &str, before: &str, after: &str| {
        let line = stderr.lines().find(|l| l.starts_with(before) && l.contains(after))?;
        let number = line[before.len()..].split(' ').next().unwrap();
        Some(number.parse().unwrap())
    };
    let baselined = [args, &["--baseline=odooscan-baseline.json"]].concat();
    let (_, _, stderr) = run(check_in(dir, &baselined));
    let fixed = count(&stderr, "notice: ", " findings in the baseline are fixed");
    assert_eq!(fixed.is_some(), stderr.contains("are fixed"), "{stderr}");
    let (code, _, stderr) = run(prune_in(dir, &baselined));
    let pruned = count(&stderr, "pruned ", " from ");
    assert!(pruned.is_none() || code == Some(0), "{stderr}");
    assert_eq!(pruned.is_none(), fs::read(&file).unwrap() == recorded, "{stderr}");
    fs::write(&file, recorded).unwrap();
    (fixed, pruned)
}

#[test]
fn the_baseline_notice_counts_what_prune_drops() {
    let dir = scratch("baseline_notice");
    let fixed = AVERAGED.replace("group_operator", "aggregator");
    let a = module(&dir, "a", "18.0", &[("x.py", AVERAGED.as_bytes())]);
    baselined_then_fixed(&dir, "b");
    fs::write(a.join("x.py"), &fixed).unwrap();
    for (args, count) in [
        (&["mods"][..], Some(2)),
        (&["mods/a"], Some(1)),
        (&["mods", "--exclude", "mods/b/models/x.py"], Some(1)),
        (&["mods", "--exclude", "x.py"], None),
        (&["mods", "--ignore", "OD108"], None),
        (&["mods/a/models"], None),
    ] {
        assert_eq!(fixed_and_pruned(&dir, args), (count, count), "{args:?}");
    }
    // OD108 starts at 18.0, so a 17.0 module cannot show its finding fixed.
    module(&dir, "b", "17.0", &[("x.py", fixed.as_bytes())]);
    assert_eq!(fixed_and_pruned(&dir, &["mods"]), (Some(1), Some(1)));
}

/// The file may silence findings elsewhere, so the notice leaves out the entries of every file.
#[test]
fn the_baseline_notice_counts_nothing_while_a_file_does_not_parse() {
    let dir = scratch("baseline_notice_syntax");
    let models = baselined_then_fixed(&dir, "a");
    assert_eq!(fixed_and_pruned(&dir, &["mods"]), (Some(1), Some(1)));
    fs::write(models.join("y.py"), "def (:\n").unwrap();
    assert_eq!(fixed_and_pruned(&dir, &["mods"]), (None, None));
    let (code, _, stderr) = run(prune_in(&dir, &["mods"]));
    assert_eq!(code, Some(2), "{stderr}");
}

/// The baseline is read before the scan and before the core a target series fetches.
#[test]
fn baseline_prune_without_a_readable_baseline_file_fails() {
    let dir = scratch("baseline_prune_missing");
    module(&dir, "missing", "18.0", &[("x.py", AVERAGED.as_bytes())]);
    let (code, _, stderr) = run(prune_in(&dir, &["mods"]));
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("odooscan-baseline.json"), "{stderr}");
    fs::write(dir.join("odooscan-baseline.json"), "{").unwrap();
    let (code, _, stderr) = run(prune_in(&dir, &["mods", "--target-series", "18.0"]));
    assert_eq!(code, Some(2), "{stderr}");
    assert!(
        stderr.contains("odooscan-baseline.json") && !stderr.contains("could not reach"),
        "{stderr}"
    );
}

/// Dropping `@api.multi` moves the lines below it, and `with_user` the columns after it.
const MOVED: &str = "from odoo import api, models\n\n\nclass X(models.Model):\n    _inherit = 'res.partner'\n\n    @api.multi\n    def f(self, q, user):\n        self._cr.execute('SELECT %s' % q)\n        return self.sudo(user).recompute()\n";

#[test]
fn a_fix_reports_the_findings_left_where_they_now_are() {
    let dir = scratch("fix_positions");
    module(&dir, "moved", "19.0", &[("x.py", MOVED.as_bytes())]);
    let (code, fixed, stderr) = run(check_in(&dir, &["mods", "--fix"]));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(fixed.contains("x.py:9:37: OD126 recompute()"), "{fixed}");
    let (_, checked, _) = run(check_in(&dir, &["mods"]));
    assert_eq!(fixed, checked);
}

/// The names in `dir` but those of `kept`, to show that a fix left nothing beside the file.
fn left_beside(dir: &Path, kept: &[&str]) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| !kept.contains(&n.as_str()))
        .collect();
    names.sort();
    names
}

#[cfg(unix)]
#[test]
fn a_failed_write_exits_2_leaves_the_file_whole_and_stays_in_the_diff() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("fix_unwritable");
    let models = module(&dir, "unwritable", "18.0", &[("x.py", AVERAGED.as_bytes())]);
    // The file can be written, but nothing can be created beside it.
    fs::set_permissions(&models, fs::Permissions::from_mode(0o555)).unwrap();
    let (code, stdout, stderr) = run(check_in(&dir, &["mods", "--fix"]));
    let (diffed, diff, diff_err) = run(check_in(&dir, &["mods", "--diff"]));
    fs::set_permissions(&models, fs::Permissions::from_mode(0o755)).unwrap();
    // `--fix` meets the directory as an error, not a skip, so the diff keeps the file.
    assert_eq!(diffed, Some(1), "{diff_err}");
    assert!(
        diff.contains("+    x = fields.Float(aggregator='avg')\n"),
        "{diff}{diff_err}"
    );
    assert_eq!((code, stdout.as_str()), (Some(2), ""), "{stderr}");
    assert!(stderr.contains("error: ") && stderr.contains("x.py: "), "{stderr}");
    assert_eq!(fs::read_to_string(models.join("x.py")).unwrap(), AVERAGED);
    assert_eq!(left_beside(&models, &["x.py"]), Vec::<String>::new());
}

#[cfg(unix)]
#[test]
fn a_fix_keeps_the_mode_and_leaves_nothing_beside_the_file() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("fix_mode");
    let models = module(&dir, "mode", "18.0", &[("x.py", AVERAGED.as_bytes())]);
    fs::set_permissions(models.join("x.py"), fs::Permissions::from_mode(0o640)).unwrap();
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--fix"]));
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("fixed 1 diagnostic in 1 file\n"), "{stderr}");
    assert!(stderr.contains("0 diagnostics in 1 module (1 indexed, "), "{stderr}");
    let fixed = models.join("x.py");
    assert_eq!(
        fs::read_to_string(&fixed).unwrap(),
        AVERAGED.replace("group_operator", "aggregator")
    );
    assert_eq!(fs::metadata(&fixed).unwrap().permissions().mode() & 0o777, 0o640);
    assert_eq!(left_beside(&models, &["x.py"]), Vec::<String>::new());
}

/// A group of the user running the tests other than their primary one, if they are in one.
#[cfg(unix)]
fn other_group() -> Option<u32> {
    let id = |flag: &str| String::from_utf8(Command::new("id").arg(flag).output().unwrap().stdout).unwrap();
    let primary = id("-g");
    let other = id("-G").split_whitespace().find(|g| *g != primary.trim())?.to_owned();
    other.parse().ok()
}

#[cfg(unix)]
#[test]
fn a_fix_keeps_the_group_of_the_file() {
    use std::os::unix::fs::MetadataExt;
    let Some(gid) = other_group() else {
        eprintln!("skipped: the user running the tests is in no group but their primary one");
        return;
    };
    let dir = scratch("fix_group");
    let models = module(&dir, "group", "18.0", &[("x.py", AVERAGED.as_bytes())]);
    let file = models.join("x.py");
    std::os::unix::fs::chown(&file, None, Some(gid)).unwrap();
    let (code, diff, stderr) = run(check_in(&dir, &["mods", "--diff"]));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        diff.contains("+    x = fields.Float(aggregator='avg')\n"),
        "{diff}{stderr}"
    );
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--fix"]));
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(fs::metadata(&file).unwrap().gid(), gid);
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        AVERAGED.replace("group_operator", "aggregator")
    );
    assert_eq!(left_beside(&models, &["x.py"]), Vec::<String>::new());
}

#[test]
fn a_read_only_file_is_left_alone_with_a_notice() {
    let dir = scratch("fix_read_only");
    let models = module(&dir, "read_only", "18.0", &[("x.py", AVERAGED.as_bytes())]);
    let file = models.join("x.py");
    let writable = fs::metadata(&file).unwrap().permissions();
    let mut read_only = writable.clone();
    read_only.set_readonly(true);
    fs::set_permissions(&file, read_only).unwrap();
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--fix"]));
    let diffed = run(check_in(&dir, &["mods", "--diff"]));
    // Windows refuses to remove a read-only file, so the next run's scratch could not.
    fs::set_permissions(&file, writable).unwrap();
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("x.py is not writable; not fixed"), "{stderr}");
    assert_skipped_by_diff(diffed, "x.py is not writable; not fixed");
    assert_eq!(fs::read_to_string(&file).unwrap(), AVERAGED);
    assert_eq!(left_beside(&models, &["x.py"]), Vec::<String>::new());
}

#[test]
fn a_file_with_other_hard_links_is_left_alone_with_a_notice() {
    let dir = scratch("fix_hard_link");
    let models = module(&dir, "hard_link", "18.0", &[("x.py", AVERAGED.as_bytes())]);
    fs::hard_link(models.join("x.py"), dir.join("other.py")).unwrap();
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--fix"]));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("x.py has other hard links; not fixed"), "{stderr}");
    assert_eq!(fs::read_to_string(models.join("x.py")).unwrap(), AVERAGED);
    assert_skipped_by_diff(
        run(check_in(&dir, &["mods", "--diff"])),
        "x.py has other hard links; not fixed",
    );
}

/// The group may write the file but not its owner, the user running the tests. The mode alone does
/// not say so, since it has a write bit, so only the ids `--diff` reads from `/proc` leave it out.
#[cfg(target_os = "linux")]
#[test]
fn a_file_its_owner_may_not_write_is_left_out_of_the_diff() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let dir = scratch("fix_owner_class");
    let models = module(&dir, "owner_class", "18.0", &[("x.py", AVERAGED.as_bytes())]);
    let file = models.join("x.py");
    if fs::metadata(&file).unwrap().uid() == 0 {
        eprintln!("skipped: root writes a file whatever its mode");
        return;
    }
    fs::set_permissions(&file, fs::Permissions::from_mode(0o464)).unwrap();
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--fix"]));
    let diffed = run(check_in(&dir, &["mods", "--diff"]));
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("x.py is not writable; not fixed"), "{stderr}");
    assert_skipped_by_diff(diffed, "x.py is not writable; not fixed");
    assert_eq!(fs::read_to_string(&file).unwrap(), AVERAGED);
}

/// `--diff` left out the one file it checked, with the `notice` that `--fix` gives.
fn assert_skipped_by_diff((code, stdout, stderr): (Option<i32>, String, String), notice: &str) {
    assert_eq!((code, stdout.as_str()), (Some(1), ""), "{stderr}");
    assert!(stderr.contains(notice), "{stderr}");
    assert!(
        stderr.contains("1 of 1 diagnostic has a fix, in 1 file, 1 file left out of the diff"),
        "{stderr}"
    );
}

#[test]
fn a_diff_of_nothing_reported_exits_0() {
    let dir = scratch("fix_clean");
    let clean = AVERAGED.replace("group_operator", "aggregator");
    module(&dir, "clean", "18.0", &[("x.py", clean.as_bytes())]);
    let (code, stdout, stderr) = run(check_in(&dir, &["mods", "--diff"]));
    assert_eq!((code, stdout.as_str()), (Some(0), ""), "{stderr}");
}

/// A view of `res.partner` holding `arch`, inheriting `parent` when one is given.
fn partner_view(id: &str, parent: Option<&str>, arch: &str) -> String {
    let inherit = parent.map(|p| format!("<field name=\"inherit_id\" ref=\"{p}\"/>"));
    let fields = format!(
        "<field name=\"model\">res.partner</field>{}",
        inherit.unwrap_or_default()
    );
    format!(
        "<odoo><record id=\"{id}\" model=\"ir.ui.view\">{fields}<field name=\"arch\" type=\"xml\">{arch}</field></record></odoo>\n"
    )
}

#[test]
fn a_tree_whose_inheritance_an_unchecked_module_shares_stays_unfixed() {
    let dir = scratch("fix_unchecked_tree");
    let list = partner_view("list", None, "<tree><field name=\"name\"/></tree>");
    let spec = partner_view(
        "spec",
        Some("other.list"),
        "<tree position=\"inside\"><field name=\"name\"/></tree>",
    );
    let own = module(
        &dir,
        "own",
        "18.0",
        &[("list.xml", list.as_bytes()), ("spec.xml", spec.as_bytes())],
    );
    load(&own, &["list.xml", "spec.xml"]);
    // Alone, the scan knows no other view of either tree.
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--diff"]));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("2 of 2 diagnostics have a fix"), "{stderr}");

    // Another module's spec finds own.list by its tag, and own.spec finds its <tree>.
    let other = module(&dir, "other", "18.0", &[]);
    let finder = partner_view(
        "finder",
        Some("own.list"),
        "<tree position=\"inside\"><field name=\"name\"/></tree>",
    );
    let found = partner_view("list", None, "<tree><field name=\"name\"/></tree>");
    fs::write(other.join("finder.xml"), finder).unwrap();
    fs::write(other.join("list.xml"), found).unwrap();
    load(&other, &["finder.xml", "list.xml"]);
    fs::create_dir_all(dir.join("addons")).unwrap();
    fs::rename(dir.join("mods/other"), dir.join("addons/other")).unwrap();
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--addons-path", "addons", "--fix"]));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("fixed 0 diagnostics in 0 files"), "{stderr}");
    assert_eq!(fs::read_to_string(own.join("list.xml")).unwrap(), list);
    assert_eq!(fs::read_to_string(own.join("spec.xml")).unwrap(), spec);
}

/// A `<tree>` spec on `own.list`.
fn tree_spec() -> String {
    partner_view(
        "spec",
        Some("own.list"),
        "<tree position=\"inside\"><field name=\"email\"/></tree>",
    )
}

/// A list view whose root is `root`, and `spec` on it, both in module `own` of 18.0.
fn tree_and_spec(dir: &Path, root: &str, spec: &[u8]) -> (PathBuf, String) {
    let list = partner_view("list", None, &format!("<{root}><field name=\"name\"/></{root}>"));
    let own = module(dir, "own", "18.0", &[("list.xml", list.as_bytes()), ("spec.xml", spec)]);
    load(&own, &["list.xml", "spec.xml"]);
    (own, list)
}

/// `--fix` in a fresh `tree_and_spec` changes neither file, `case` naming the run. With `baselined`,
/// `args` go to the `--write-baseline` run and `--fix` runs with `--baseline` only; without, `args`
/// go to `--fix`.
fn assert_tree_and_spec_unfixed(case: &str, spec: &[u8], args: &[&str], baselined: bool) {
    let dir = scratch(&format!("fix_tree_spec_{case}"));
    let (own, list) = tree_and_spec(&dir, "tree", spec);
    let mut fixed = vec!["mods", "--fix"];
    if baselined {
        let (code, _, stderr) = run(check_in(&dir, &[&["mods", "--write-baseline"], args].concat()));
        assert_eq!(code, Some(0), "{case}: {stderr}");
        fixed.push("--baseline=odooscan-baseline.json");
    } else {
        fixed.extend(args);
    }
    let (code, _, stderr) = run(check_in(&dir, &fixed));
    assert_eq!(code, Some(1), "{case}: {stderr}");
    assert!(stderr.contains("fixed 0 diagnostics in 0 files"), "{case}: {stderr}");
    assert_eq!(fs::read_to_string(own.join("list.xml")).unwrap(), list, "{case}");
    assert_eq!(fs::read(own.join("spec.xml")).unwrap(), spec, "{case}");
}

#[test]
fn a_tree_and_its_spec_stay_unfixed_when_either_one_is_left_out() {
    let spec = tree_spec();
    for (case, file) in [
        ("list", "mods/own/models/list.xml"),
        ("spec", "mods/own/models/spec.xml"),
    ] {
        let excluded = ["--exclude", file];
        assert_tree_and_spec_unfixed(&format!("baselined_{case}"), spec.as_bytes(), &excluded, true);
        assert_tree_and_spec_unfixed(&format!("excluded_{case}"), spec.as_bytes(), &excluded, false);
    }
    let suppressed = spec.replace("</odoo>", "</odoo><!-- odooscan: ignore[OD306] -->");
    assert_tree_and_spec_unfixed("suppressed", suppressed.as_bytes(), &[], false);
    // A Latin-1 byte keeps the decoded text from being the file's bytes, so its fixes are dropped.
    let latin1 = format!("<?xml version=\"1.0\" encoding=\"ISO-8859-1\"?>\n{spec}<!-- R\u{e9}sum\u{e9} -->\n");
    let latin1: Vec<u8> = latin1.chars().map(|c| u8::try_from(u32::from(c)).unwrap()).collect();
    assert_tree_and_spec_unfixed("undecodable", &latin1, &[], false);
}

#[test]
fn a_tree_spec_over_a_list_is_fixed() {
    let dir = scratch("fix_tree_spec_list");
    let spec = tree_spec();
    let (own, list) = tree_and_spec(&dir, "list", spec.as_bytes());
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--fix"]));
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(fs::read_to_string(own.join("list.xml")).unwrap(), list);
    assert_eq!(
        fs::read_to_string(own.join("spec.xml")).unwrap(),
        spec.replace("tree", "list")
    );
}

/// Whether a line of `stdout` reports `code` at `place`, a path and line.
fn reports(stdout: &str, place: &str, code: &str) -> bool {
    stdout.lines().any(|l| l.contains(place) && l.contains(code))
}

#[test]
fn a_fix_keeps_what_a_child_view_finds_by_the_old_name_or_meets_once_renamed() {
    let dir = scratch("fix_old_names");
    let parent =
        |id: &str| format!("<odoo><template id=\"{id}\"><span class=\"{id}\" t-esc=\"a\"/></template></odoo>\n");
    let child = |id: &str, parent: &str, spec: &str| {
        format!(
            "<odoo><template id=\"{id}\" inherit_id=\"{parent}\"><xpath expr=\"//span[hasclass('{parent}')]\" position=\"attributes\">{spec}</xpath></template></odoo>\n"
        )
    };
    let views = [
        ("label.xml", parent("label")),
        (
            "coded.xml",
            child("coded", "label", "<attribute name=\"t-esc\">b</attribute>"),
        ),
        ("badge.xml", parent("badge")),
        (
            "fielded.xml",
            child("fielded", "badge", "<attribute name=\"t-field\">b</attribute>"),
        ),
        ("tag.xml", parent("tag")),
        (
            "joined.xml",
            child("joined", "tag", "<attribute name=\"t-out\" add=\"b\"/>"),
        ),
    ];
    let files: Vec<(&str, &[u8])> = views.iter().map(|(f, v)| (*f, v.as_bytes())).collect();
    let pages = module(&dir, "pages", "20.0", &files);
    load(&pages, &views.each_ref().map(|(f, _)| *f));
    let list = partner_view("list", None, "<tree><field name=\"name\"/></tree>");
    let named = partner_view(
        "named",
        Some("list"),
        "<xpath expr=\"/*[local-name()='tree']\" position=\"inside\"><field name=\"email\"/></xpath>",
    );
    let rows = module(
        &dir,
        "rows",
        "18.0",
        &[("list.xml", list.as_bytes()), ("named.xml", named.as_bytes())],
    );
    load(&rows, &["list.xml", "named.xml"]);
    let (code, stdout, stderr) = run(check_in(&dir, &["mods", "--fix"]));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("fixed 0 diagnostics in 0 files"), "{stderr}");
    for place in [
        "pages/models/label.xml:1:",
        "pages/models/badge.xml:1:",
        "pages/models/tag.xml:1:",
    ] {
        assert!(reports(&stdout, place, "OD325"), "{place}: {stdout}");
    }
    assert!(reports(&stdout, "rows/models/list.xml:1:", "OD306"), "{stdout}");
    let read = |models: &Path, file: &str| fs::read_to_string(models.join(file)).unwrap();
    for (file, view) in &views {
        assert_eq!(&read(&pages, file), view, "{file}");
    }
    assert_eq!((read(&rows, "list.xml"), read(&rows, "named.xml")), (list, named));
}

#[test]
fn a_manifest_that_does_not_parse_fails_the_check() {
    let out = check_in(&fixtures(), &["custom/manifest_unclosed"]).output().unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("manifest_unclosed/__manifest__.py:5:1: OD000 "),
        "{stdout}"
    );
}

#[test]
fn untranslated_entries_are_one_finding_naming_each_line() {
    let dir = scratch("untranslated_lines");
    let models = module(&dir, "kiosk", "18.0", &[]);
    let i18n = models.parent().unwrap().join("i18n");
    fs::create_dir_all(&i18n).unwrap();
    let catalog = "msgid \"Stand\"\nmsgstr \"\"\n\nmsgid \"Booth\"\nmsgstr \"Cabine\"\n\n\
        msgid \"Desk\"\nmsgstr \"\"\n\nmsgid \"Shelf\"\nmsgstr \"\"\n";
    fs::write(i18n.join("fr.po"), catalog).unwrap();
    let (code, stdout, stderr) = run(check_in(&dir, &["mods", "--select", "OD803"]));
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(
        stdout,
        "mods/kiosk/i18n/fr.po:1:1: OD803 3 of 4 messages are untranslated, so Odoo shows them in the source language (lines 1, 7, 10)\n"
    );
    let (_, stdout, stderr) = run(check_in(&dir, &["mods", "--select", "OD803", "--format", "json"]));
    let report: serde_json::Value = serde_json::from_str(&stdout).expect(&stderr);
    let lines: Vec<_> = report[0]["related"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["line"].clone())
        .collect();
    assert_eq!(lines, [1, 7, 10]);
}

/// `oscn check` in `dir`, as `check_in` runs it, with git reading only the repository there.
fn since_in(dir: &Path, args: &[&str]) -> Command {
    let mut command = check_in(dir, args);
    for var in GIT_LOCAL {
        command.env_remove(var);
    }
    command
}

/// Commits everything under `dir` as the first commit of `main`.
fn committed_on_main(dir: &Path) {
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "base"]);
}

const PARTNER: &str = "from odoo import fields, models\n\n\nclass X(models.Model):\n    _inherit = 'res.partner'\n\n";

fn averaged_fields(names: impl IntoIterator<Item = String>) -> String {
    let fields: String = names
        .into_iter()
        .map(|n| format!("    {n} = fields.Float(group_operator='avg')\n"))
        .collect();
    format!("{PARTNER}{fields}")
}

fn od108_lines(stdout: &str) -> Vec<&str> {
    stdout.lines().filter(|l| l.contains(" OD108 ")).collect()
}

#[test]
fn since_reports_the_one_finding_a_branch_adds() {
    let dir = scratch("since_branch");
    let ten = averaged_fields((0..10).map(|i| format!("x{i}")));
    let models = module(&dir, "averaged", "18.0", &[("ten.py", ten.as_bytes())]);
    committed_on_main(&dir);
    git(&dir, &["switch", "-q", "-c", "feature"]);
    let eleven = averaged_fields((0..11).map(|i| format!("x{i}")));
    fs::write(models.join("ten.py"), &eleven).unwrap();
    git(&dir, &["commit", "-q", "-am", "eleventh"]);
    // The settings a user may have that would change the diff git prints.
    let mut since = since_in(&dir, &["mods", "--since", "main"]);
    since
        .env("GIT_CONFIG_COUNT", "2")
        .env("GIT_CONFIG_KEY_0", "diff.noprefix")
        .env("GIT_CONFIG_VALUE_0", "true")
        .env("GIT_CONFIG_KEY_1", "color.diff")
        .env("GIT_CONFIG_VALUE_1", "always");
    let (code, stdout, stderr) = run(since);
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(
        od108_lines(&stdout),
        ["mods/averaged/models/ten.py:17:24: OD108 group_operator is renamed aggregator"]
    );
    assert!(
        stderr.contains("notice: --since left out 10 findings on unchanged lines"),
        "{stderr}"
    );
    let (code, stdout, stderr) = run(since_in(&dir, &["mods"]));
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(od108_lines(&stdout).len(), 11, "{stdout}");
}

const FLOW: &str = "from odoo import http\nfrom odoo.http import request\n\n\nclass Flow(http.Controller):\n    @http.route(\"/flow\", auth=\"user\")\n    def search(self, term):\n        where = \"name = '%s'\" % term\n        query = \"SELECT id FROM res_partner WHERE \" + where\n        request.env.cr.execute(query)\n        return request.env.cr.fetchall()\n";

#[test]
fn since_reports_a_flow_through_a_changed_line() {
    let dir = scratch("since_flow");
    let models = module(&dir, "flow", "18.0", &[("flow.py", FLOW.as_bytes())]);
    committed_on_main(&dir);
    let flow = models.join("flow.py");
    fs::write(&flow, FLOW.replace("return request", "return  request")).unwrap();
    let (code, stdout, stderr) = run(since_in(&dir, &["mods", "--since", "main"]));
    assert_eq!((code, stdout.as_str()), (Some(0), ""), "{stderr}");
    assert!(
        stderr.contains("notice: --since left out 1 finding on unchanged lines"),
        "{stderr}"
    );
    fs::write(&flow, FLOW.replace("name = '%s'", "login = '%s'")).unwrap();
    let (code, stdout, stderr) = run(since_in(&dir, &["mods", "--since", "main"]));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stdout.starts_with("mods/flow/models/flow.py:10:9: OD701 "), "{stdout}");
}

#[test]
fn since_reports_a_finding_whose_related_line_changed() {
    let dir = scratch("since_related");
    let models = module(&dir, "kiosk", "18.0", &[]);
    let i18n = models.parent().unwrap().join("i18n");
    fs::create_dir_all(&i18n).unwrap();
    let catalog = "msgid \"Stand\"\nmsgstr \"\"\n\nmsgid \"Booth\"\nmsgstr \"\"\n";
    fs::write(i18n.join("fr.po"), catalog).unwrap();
    committed_on_main(&dir);
    fs::write(i18n.join("fr.po"), catalog.replace("Booth", "Kiosk")).unwrap();
    let (code, stdout, stderr) = run(since_in(&dir, &["mods", "--select", "OD803", "--since", "main"]));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stdout.starts_with("mods/kiosk/i18n/fr.po:1:1: OD803 "), "{stdout}");
}

#[test]
fn since_reports_untracked_files_and_spends_the_baseline_on_unchanged_findings() {
    let dir = scratch("since_untracked");
    let twice = averaged_fields(["a".to_owned(), "b".to_owned()]);
    let models = module(&dir, "averaged", "18.0", &[("twice.py", twice.as_bytes())]);
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--write-baseline"]));
    assert_eq!(code, Some(0), "{stderr}");
    committed_on_main(&dir);
    // The third copy comes first in the file, where the baseline would otherwise spend a count.
    let thrice = averaged_fields(["c".to_owned(), "a".to_owned(), "b".to_owned()]);
    fs::write(models.join("twice.py"), thrice).unwrap();
    fs::write(models.join("fresh.py"), AVERAGED).unwrap();
    let baseline = "--baseline=odooscan-baseline.json";
    let (code, stdout, stderr) = run(since_in(&dir, &["mods", baseline, "--since", "main"]));
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(
        od108_lines(&stdout),
        [
            "mods/averaged/models/fresh.py:7:22: OD108 group_operator is renamed aggregator",
            "mods/averaged/models/twice.py:7:22: OD108 group_operator is renamed aggregator",
        ]
    );
    assert!(stderr.contains("notice: the baseline hid 2 findings"), "{stderr}");
    assert!(!stderr.contains("--since left out"), "{stderr}");
}

#[test]
fn since_counts_a_file_the_branch_marks_binary_as_changed() {
    let dir = scratch("since_binary");
    let ten = averaged_fields((0..10).map(|i| format!("x{i}")));
    let models = module(&dir, "averaged", "18.0", &[("ten.py", ten.as_bytes())]);
    committed_on_main(&dir);
    git(&dir, &["switch", "-q", "-c", "feature"]);
    fs::write(dir.join(".gitattributes"), "*.py -diff\n").unwrap();
    fs::write(models.join("ten.py"), averaged_fields((0..11).map(|i| format!("x{i}")))).unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "hide the eleventh"]);
    let (code, stdout, stderr) = run(since_in(&dir, &["mods", "--since", "main"]));
    assert_eq!(code, Some(1), "{stderr}");
    let reported = od108_lines(&stdout);
    assert_eq!(reported.len(), 11, "{stdout}");
    assert!(
        reported.contains(&"mods/averaged/models/ten.py:17:24: OD108 group_operator is renamed aggregator"),
        "{stdout}"
    );
}

#[test]
fn since_reports_a_file_moved_into_a_scanned_module() {
    let dir = scratch("since_moved");
    module(&dir, "averaged", "18.0", &[]);
    let attic = dir.join("attic");
    fs::create_dir_all(&attic).unwrap();
    fs::write(attic.join("x.py"), AVERAGED).unwrap();
    committed_on_main(&dir);
    git(&dir, &["switch", "-q", "-c", "feature"]);
    git(&dir, &["mv", "attic/x.py", "mods/averaged/models/x.py"]);
    git(&dir, &["commit", "-q", "-m", "move"]);
    let (code, stdout, stderr) = run(since_in(&dir, &["mods", "--since", "main"]));
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(
        od108_lines(&stdout),
        ["mods/averaged/models/x.py:7:22: OD108 group_operator is renamed aggregator"]
    );
}

#[test]
fn since_exits_2_before_a_scan_on_a_ref_it_cannot_use() {
    let dir = scratch("since_errors");
    let outside = dir.join("outside");
    module(&outside, "averaged", "18.0", &[("x.py", AVERAGED.as_bytes())]);
    let repo = dir.join("repo");
    module(&repo, "averaged", "18.0", &[("x.py", AVERAGED.as_bytes())]);
    committed_on_main(&repo);
    let cases: [(&Path, &[&str], &str); 4] = [
        (
            &repo,
            &["--since", "nope"],
            "--since nope: git merge-base failed: Not a valid object name nope",
        ),
        (&repo, &["--since=-x"], "'-x' is not a git ref"),
        (&repo, &["--since", "main", "--write-baseline"], "cannot be used with"),
        (
            &outside,
            &["--since", "main"],
            "--since main: git rev-parse failed: not a git repository",
        ),
    ];
    for (cwd, flags, error) in cases {
        let mut command = since_in(cwd, &[&["mods"][..], flags].concat());
        // Git would otherwise find the repository the scratch directory sits in.
        command.env("GIT_CEILING_DIRECTORIES", &dir);
        let (code, _, stderr) = run(command);
        assert_eq!(code, Some(2), "{flags:?}: {stderr}");
        assert!(stderr.contains(error), "{flags:?}: {stderr}");
        assert!(!stderr.contains(" diagnostic"), "{flags:?}: {stderr}");
    }
    assert!(!repo.join("odooscan-baseline.json").exists());
}

#[test]
fn since_reads_past_a_submodule_that_git_would_show_as_a_diff() {
    let dir = scratch("since_submodule");
    // `lib` sorts before `mods`, so its diff comes first and could swallow the module's.
    let lib = dir.join("lib");
    fs::create_dir_all(&lib).unwrap();
    let eight: String = (1..=8).map(|i| format!("{i}\n")).collect();
    fs::write(lib.join("f.py"), &eight).unwrap();
    committed_on_main(&lib);
    let one = averaged_fields(["a".to_owned()]);
    let models = module(&dir, "averaged", "18.0", &[("x.py", one.as_bytes())]);
    committed_on_main(&dir);
    fs::write(lib.join("f.py"), eight.replace("4\n", "four\n")).unwrap();
    git(&lib, &["commit", "-q", "-am", "four"]);
    fs::write(models.join("x.py"), averaged_fields(["a".to_owned(), "b".to_owned()])).unwrap();
    let mut since = since_in(&dir, &["mods", "--since", "main"]);
    // An inline submodule diff keeps its context lines under -U0.
    since
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "diff.submodule")
        .env("GIT_CONFIG_VALUE_0", "diff");
    let (code, stdout, stderr) = run(since);
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(
        od108_lines(&stdout),
        ["mods/averaged/models/x.py:8:22: OD108 group_operator is renamed aggregator"]
    );
}

#[test]
fn since_diffs_and_fixes_only_the_findings_on_changed_lines() {
    let dir = scratch("since_fix");
    let two = averaged_fields(["a".to_owned(), "b".to_owned()]);
    let models = module(&dir, "averaged", "18.0", &[("x.py", two.as_bytes())]);
    committed_on_main(&dir);
    let three = averaged_fields(["a".to_owned(), "b".to_owned(), "c".to_owned()]);
    fs::write(models.join("x.py"), &three).unwrap();
    let (code, diff, stderr) = run(since_in(&dir, &["mods", "--since", "main", "--diff"]));
    assert_eq!(code, Some(1), "{stderr}");
    let added: Vec<&str> = diff
        .lines()
        .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
        .collect();
    assert_eq!(added, ["+    c = fields.Float(aggregator='avg')"], "{diff}");
    // The rescan after the write keeps --since, so the unchanged findings stay left out.
    let (code, stdout, stderr) = run(since_in(&dir, &["mods", "--since", "main", "--fix"]));
    assert_eq!((code, stdout.as_str()), (Some(0), ""), "{stderr}");
    assert_eq!(
        fs::read_to_string(models.join("x.py")).unwrap(),
        three.replace("c = fields.Float(group_operator", "c = fields.Float(aggregator")
    );
}

#[test]
fn since_says_why_git_found_no_merge_base() {
    let dir = scratch("since_no_base");
    let repo = dir.join("repo");
    module(&repo, "averaged", "18.0", &[("x.py", AVERAGED.as_bytes())]);
    committed_on_main(&repo);
    git(&repo, &["checkout", "-q", "--orphan", "other"]);
    git(&repo, &["commit", "-q", "-m", "unrelated"]);
    let (code, _, stderr) = run(since_in(&repo, &["mods", "--since", "main"]));
    assert_eq!(code, Some(2), "{stderr}");
    assert!(
        stderr.contains("--since main: git merge-base failed: the ref shares no commit with HEAD"),
        "{stderr}"
    );
    // A shallow clone of two branches that left `main` one commit apart each.
    git(&repo, &["switch", "-q", "main"]);
    git(&repo, &["switch", "-q", "-c", "feature"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "feature"]);
    git(&repo, &["switch", "-q", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "main"]);
    let clone = dir.join("clone");
    let url = file_url(&repo);
    let clone_arg = clone.display().to_string();
    git(
        &dir,
        &["clone", "-q", "--depth", "1", "--branch", "feature", &url, &clone_arg],
    );
    git(
        &clone,
        &["fetch", "-q", "--depth", "1", "origin", "main:refs/remotes/origin/main"],
    );
    let (code, _, stderr) = run(since_in(&clone, &["mods", "--since", "origin/main"]));
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("the clone is shallow"), "{stderr}");
    assert!(stderr.contains("fetch-depth: 0"), "{stderr}");
}

/// `x.py` whose `f()` commits on line 8 and whose `g()` returns on line 12, with a suppression of the
/// commit above each.
const SUPPRESSED: &str = "from odoo import models\n\n\nclass X(models.Model):\n    _inherit = 'res.partner'\n    def f(self):\n        # odooscan: ignore[OD103]\n        self.env.cr.commit()\n\n    def g(self):\n        # odooscan: ignore[OD103]\n        return self\n";

const UNUSED_LINE: &str = "mods/kept/models/x.py:11:28: OD001 OD103 reports nothing on the line this comment covers, so it suppresses nothing; remove the code (line 12)\n";

#[test]
fn a_suppression_is_judged_whatever_the_settings_report() {
    let dir = scratch("suppress_select");
    module(&dir, "kept", "18.0", &[("x.py", SUPPRESSED.as_bytes())]);
    for flags in [&["--select", "OD001"][..], &["--ignore", "OD103"]] {
        let (code, stdout, stderr) = run(check_in(&dir, &[&["mods"][..], flags].concat()));
        assert_eq!((code, stdout.as_str()), (Some(1), UNUSED_LINE), "{flags:?} {stderr}");
    }
    let (code, stdout, stderr) = run(check_in(&dir, &["mods", "--ignore", "OD001"]));
    assert_eq!((code, stdout.as_str()), (Some(0), ""), "{stderr}");
}

#[test]
fn the_require_reason_key_asks_why_a_comment_suppresses() {
    let dir = scratch("suppress_reason");
    let used = SUPPRESSED.replace("        # odooscan: ignore[OD103]\n        return", "        return");
    let models = module(&dir, "kept", "18.0", &[("x.py", used.as_bytes())]);
    let (code, stdout, stderr) = run(check_in(&dir, &["mods"]));
    assert_eq!((code, stdout.as_str()), (Some(0), ""), "{stderr}");
    fs::write(dir.join("odooscan.toml"), "require-reason = true\n").unwrap();
    let (code, stdout, stderr) = run(check_in(&dir, &["mods"]));
    assert_eq!(
        (code, stdout.as_str()),
        (
            Some(1),
            "mods/kept/models/x.py:7:11: OD001 the suppression gives no reason; write one at the end of the comment\n"
        ),
        "{stderr}"
    );
    fs::write(models.join("x.py"), used.replace("[OD103]", "[OD103] one batch")).unwrap();
    let (code, stdout, stderr) = run(check_in(&dir, &["mods"]));
    assert_eq!((code, stdout.as_str()), (Some(0), ""), "{stderr}");
}

#[test]
fn a_baseline_hides_an_unused_suppression_that_moves() {
    let dir = scratch("suppress_baseline");
    let models = module(&dir, "kept", "18.0", &[("x.py", SUPPRESSED.as_bytes())]);
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--write-baseline"]));
    assert_eq!(code, Some(0), "{stderr}");
    fs::write(models.join("x.py"), format!("# A line above.\n{SUPPRESSED}")).unwrap();
    let (code, stdout, stderr) = run(check_in(&dir, &["mods", "--baseline=odooscan-baseline.json"]));
    assert_eq!((code, stdout.as_str()), (Some(0), ""), "{stderr}");
    assert!(!stderr.contains("are fixed"), "{stderr}");
}

#[test]
fn since_reports_a_suppression_when_the_line_it_covers_changed() {
    let dir = scratch("suppress_since");
    let covered = |line: &str| SUPPRESSED.replace("        return self\n", line);
    let before = covered("        self.env.cr.commit()\n");
    let models = module(&dir, "kept", "18.0", &[("x.py", before.as_bytes())]);
    committed_on_main(&dir);
    fs::write(models.join("x.py"), SUPPRESSED).unwrap();
    let (code, stdout, stderr) = run(since_in(&dir, &["mods", "--since", "main"]));
    assert_eq!((code, stdout.as_str()), (Some(1), UNUSED_LINE), "{stderr}");
    let untouched = SUPPRESSED.replace("_inherit = 'res.partner'\n", "_inherit = 'res.partner'\n\n");
    fs::write(models.join("x.py"), SUPPRESSED).unwrap();
    git(&dir, &["commit", "-q", "-am", "unused"]);
    fs::write(models.join("x.py"), untouched).unwrap();
    let (code, stdout, stderr) = run(since_in(&dir, &["mods", "--since", "main"]));
    assert_eq!((code, stdout.as_str()), (Some(0), ""), "{stderr}");
}

const NAMES_MODEL: &str = "from odoo import models\n\n\nclass X(models.Model):\n    _inherit = 'res.partner'\n\n    def f(self):\n        return self.env['res.partner']  # odooscan: ignore[OD206]\n";

/// Without `base`, and under a target series, few codes are judged, so a finding on another is out
/// of sight rather than fixed.
#[test]
fn baseline_prune_keeps_an_unused_suppression_the_run_cannot_judge() {
    let dir = scratch("suppress_prune");
    let core = fixtures().join("core");
    let core = core.to_str().unwrap();
    let models = module(&dir, "a", "18.0", &[("x.py", NAMES_MODEL.as_bytes())]);
    let (code, _, stderr) = run(check_in(&dir, &["mods", "--addons-path", core, "--write-baseline"]));
    assert_eq!(code, Some(0), "{stderr}");
    let recorded = || fs::read_to_string(dir.join("odooscan-baseline.json")).unwrap();
    assert!(recorded().contains("OD001"), "{}", recorded());
    for flags in [&[][..], &["--addons-path", core, "--target-series", "18.0"]] {
        let (code, _, stderr) = run(prune_in(&dir, &[&["mods"][..], flags].concat()));
        assert_eq!(code, Some(0), "{stderr}");
        assert!(stderr.contains("nothing to prune in "), "{flags:?} {stderr}");
        assert!(recorded().contains("OD001"), "{flags:?} {}", recorded());
    }
    fs::write(
        models.join("x.py"),
        NAMES_MODEL.replace("  # odooscan: ignore[OD206]", ""),
    )
    .unwrap();
    let (code, _, stderr) = run(prune_in(&dir, &["mods", "--addons-path", core]));
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("pruned 1 finding from "), "{stderr}");
    assert!(!recorded().contains("OD001"), "{}", recorded());
}

/// The OD001 findings of `oscn check mods` in `dir` against the fixture core, each as its file and
/// line.
fn unused_in(dir: &Path, flags: &[&str]) -> Vec<String> {
    let core = fixtures().join("core");
    let args = [&["mods", "--addons-path", core.to_str().unwrap()][..], flags].concat();
    let (_, stdout, stderr) = run(check_in(dir, &args));
    assert!(!stderr.contains("is not indexed"), "{stderr}");
    let found = stdout.lines().filter_map(|line| line.split_once(": OD001 "));
    let place = |at: &str| at.rsplit_once(':').unwrap().0.trim_start_matches("mods/").to_owned();
    found.map(|(at, _)| place(at)).collect()
}

/// A model class whose `partner_id`, on line 8, has a suppression that suppresses nothing, then
/// `body`, and `head` before the class.
fn beside_unused(head: &str, body: &str) -> String {
    format!(
        "from odoo import fields, models\n{head}\n\nclass X(models.Model):\n    _inherit = 'res.partner'\n\n\
         \x20   # Nothing to suppress below.\n    partner_id = fields.Many2one('res.partner')  # odooscan: ignore[OD201]\n{body}"
    )
}

/// `hr_payroll` and its models are nowhere in the scan, so each rule named gives up on its line, and
/// would report it with that module on the addons path.
#[test]
fn a_line_naming_what_the_scan_lacks_keeps_its_suppressions() {
    let dir = scratch("suppress_absent_line");
    for (name, body) in [
        ("ref", "self.env.ref('hr_payroll.x')  # odooscan: ignore[OD302]\n"),
        // Odoo may install `hr_payroll` beside its dependencies on its own, which puts it in scope.
        (
            "group",
            "self.env.user.has_group('hr_payroll.x')  # odooscan: ignore[OD301]\n",
        ),
        // `mail` is indexed outside `depends`, and nothing but the line hangs on the id.
        ("outside", "self.env.ref('mail.x')  # odooscan: ignore[OD302]\n"),
        (
            "guarded",
            "if 'hr.payslip' in self.env:\n            self.env.ref('mail.x')  # odooscan: ignore[OD302]\n",
        ),
        (
            "guarded_absent",
            "if 'hr.payslip' in self.env:\n            self.env.ref('hr_payroll.x')  # odooscan: ignore[OD302]\n",
        ),
        (
            "guarded_module",
            "if 'hr_payroll' in self.env['ir.module.module']._installed():\n            self.env.ref('mail.x')  # odooscan: ignore[OD302]\n",
        ),
        // `gap` and its model are indexed, and the `hr_payroll` it depends on is not. OD302 waits for
        // that module only on an id that `mail` defines.
        (
            "guarded_partial",
            "if 'gap' in self.env['ir.module.module']._installed():\n            self.env.ref('mail.mail_menu')  # odooscan: ignore[OD302]\n",
        ),
        (
            "guarded_partial_model",
            "if 'gap.slip' in self.env:\n            self.env.ref('mail.mail_menu')  # odooscan: ignore[OD302]\n",
        ),
        (
            "sql",
            "self.env.cr.execute('SELECT hr_payslip.total FROM hr_payslip')  # odooscan: ignore[OD224]\n",
        ),
        (
            "domain",
            "self.env['hr.payslip'].search([('total', '=', 1)])  # odooscan: ignore[OD206, OD210]\n",
        ),
        (
            "flow",
            "self.env['hr.payslip'].run(order)  # odooscan: ignore[OD206, OD701]\n",
        ),
    ] {
        let source = beside_unused("", &format!("\n    def f(self, order):\n        {body}"));
        module(&dir, name, "18.0", &[("x.py", source.as_bytes())]);
    }
    let source = beside_unused("", "");
    for (name, data) in [
        (
            "function",
            "<!-- odooscan: ignore[OD314] -->\n<function model=\"hr.payslip\" name=\"f\"/>\n",
        ),
        ("rule", NAMED_RULES),
        ("rule_update", UPDATED_RULE),
        ("server", NAMED_SERVERS),
        ("server_update", UPDATED_SERVER),
    ] {
        let data = format!("<odoo>\n{data}</odoo>\n");
        let files = [("x.py", source.as_bytes()), ("x.xml", data.as_bytes())];
        load(&module(&dir, name, "18.0", &files), &["x.xml"]);
    }
    let row = "id,name,model_id,group_id/id,perm_read,perm_write,perm_create,perm_unlink\nx,read  # odooscan: ignore[OD404],hr.payslip,base.group_portal,1,0,0,0\n";
    let files = [("x.py", source.as_bytes()), ("ir.model.access.csv", row.as_bytes())];
    load(&module(&dir, "access", "18.0", &files), &["ir.model.access.csv"]);
    // Below 10.0 Odoo compiles code only to run it, so OD319 waits for the `state` the module gives.
    let data = format!(
        "<odoo>\n{}</odoo>\n",
        UPDATED_SERVER.replace("model.f()", "x = (").replace("OD320", "OD319")
    );
    let files = [("x.py", source.as_bytes()), ("x.xml", data.as_bytes())];
    load(&module(&dir, "server_refused", "9.0", &files), &["x.xml"]);
    let row = "id,domain_force\nhr_payroll.x,\"[('total', '=', 1)]  # odooscan: ignore[OD210]\"\n";
    let files = [("x.py", source.as_bytes()), ("ir.rule.csv", row.as_bytes())];
    load(&module(&dir, "rule_row", "18.0", &files), &["ir.rule.csv"]);
    // A name the module builds may be any model, so OD603 says nothing of one the scan lacks.
    let files = [("x.py", source.as_bytes()), ("y.py", BUILT.as_bytes())];
    let root = module(&dir, "rpc", "18.0", &files).parent().unwrap().to_owned();
    let call = "export const run = (orm) => orm.call(\n    \"hr.payslip\", // odooscan: ignore[OD603]\n    \"compute\", // odooscan: ignore[OD604]\n);\n";
    bundled(&root, "static/src/x.js", "web.assets_backend", call);
    let gap = dir.join("lib/gap");
    fs::create_dir_all(&gap).unwrap();
    let manifest = "{\"version\": \"18.0.1.0.0\", \"depends\": [\"base\", \"hr_payroll\"], \"license\": \"LGPL-3\"}\n";
    fs::write(gap.join("__manifest__.py"), manifest).unwrap();
    let slip = "from odoo import models\n\n\nclass Slip(models.Model):\n    _name = 'gap.slip'\n";
    fs::write(gap.join("slip.py"), slip).unwrap();
    let modules = [
        "access",
        "domain",
        "flow",
        "function",
        "group",
        "guarded",
        "guarded_absent",
        "guarded_module",
        "guarded_partial",
        "guarded_partial_model",
        "outside",
        "ref",
        "rpc",
        "rule",
        "rule_row",
        "rule_update",
        "server",
        "server_refused",
        "server_update",
        "sql",
    ];
    let expected = modules.map(|name| format!("{name}/models/x.py:8"));
    assert_eq!(unused_in(&dir, &["--addons-path", "lib"]), expected);
}

/// A record rule of a module the scan lacks, whose model that module gives.
const UPDATED_RULE: &str = r#"
<record id="hr_payroll.payslip_rule" model="ir.rule">
    <field name="domain_force">[('total', '=', 1)]</field> <!-- odooscan: ignore[OD210] -->
</record>
"#;

/// A server action of a module the scan lacks, whose model and `state` that module gives.
const UPDATED_SERVER: &str = r#"
<record id="hr_payroll.payslip_action" model="ir.actions.server">
    <field name="code">model.f()</field> <!-- odooscan: ignore[OD320] -->
</record>
"#;

/// Record rules whose model the scan lacks, given by name on the record or on an earlier one of its
/// id: OD405 reads that model at the domain or at the record, OD210 and OD407 at the domain.
const NAMED_RULES: &str = r#"
<record id="split" model="ir.rule">
    <field name="model_id" search="[('model', '=', 'hr.payslip')]"/>
    <!-- odooscan: ignore[OD210, OD405, OD407] -->
    <field name="domain_force">[
        ('total', '=', 1)]</field>
</record>
<!-- odooscan: ignore[OD405] -->
<record model="ir.rule">
    <field name="model_id" search="[('model', '=', 'hr.payslip')]"/>
</record>
<record id="split" model="ir.rule">
    <field name="domain_force">[('state', '=', 1)]</field> <!-- odooscan: ignore[OD210] -->
</record>
"#;

/// Server actions whose model the scan lacks, given by name on the record, on an earlier one of its
/// id or on that of its parent.
const NAMED_SERVERS: &str = r#"
<record id="own" model="ir.actions.server">
    <field name="model_id" search="[('model', '=', 'hr.payslip')]"/>
    <field name="state">code</field>
    <field name="code">model.f()</field> <!-- odooscan: ignore[OD320] -->
</record>
<record id="own" model="ir.actions.server">
    <field name="code">model.g()</field> <!-- odooscan: ignore[OD320] -->
</record>
<record id="child" model="ir.actions.server">
    <field name="parent_id" ref="own"/>
    <field name="state">code</field>
    <field name="code">model.h()</field> <!-- odooscan: ignore[OD320] -->
</record>
"#;

/// A class whose model only a run names.
const BUILT: &str =
    "from odoo import models\nfrom .names import NAME\n\n\nclass Y(models.AbstractModel):\n    _name = NAME\n";

/// Adds the script `file` to the module at `root`, in the bundle `bundle`, and `web` to its `depends`.
fn bundled(root: &Path, file: &str, bundle: &str, text: &str) {
    let path = root.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, text).unwrap();
    let name = root.file_name().unwrap().to_str().unwrap();
    let manifest = fs::read_to_string(root.join("__manifest__.py")).unwrap();
    let assets = format!("\"assets\": {{\"{bundle}\": [\"{name}/{file}\"]}}, \"depends\": [\"web\"");
    let text = manifest.replace("\"depends\": [\"base\"", &assets);
    fs::write(root.join("__manifest__.py"), text).unwrap();
}

/// No module code holds a class of a test, so what one imports matters on its own lines only.
#[test]
fn a_test_importing_what_the_scan_lacks_keeps_only_its_own_suppressions() {
    let dir = scratch("suppress_absent_test");
    let source = beside_unused("", "");
    let root = |name: &str| {
        let models = module(&dir, name, "18.0", &[("x.py", source.as_bytes())]);
        models.parent().unwrap().to_owned()
    };
    let tests = root("python").join("tests");
    fs::create_dir_all(&tests).unwrap();
    let import = "from odoo.addons.hr_payroll.tests.common import Slip  # odooscan: ignore[OD518, OD519]\n";
    fs::write(tests.join("test_x.py"), import).unwrap();
    let import =
        "import { Slip } from \"@hr_payroll/slip\"; // odooscan: ignore[OD601]\nexport const slips = [Slip];\n";
    let file = "static/tests/x.test.js";
    bundled(&root("script"), file, "web.assets_unit_tests", import);
    assert_eq!(unused_in(&dir, &[]), ["python/models/x.py:8", "script/models/x.py:8"]);
}

/// What a class, a data file or a script names decides what the rules see in the other files too.
#[test]
fn a_module_built_on_what_the_scan_lacks_has_only_the_rules_of_one_file_judged() {
    let dir = scratch("suppress_absent_module");
    let commit = "\n    def f(self):\n        return self  # odooscan: ignore[OD103]\n";
    for (name, head, body) in [
        ("import", "from odoo.addons.hr_payroll.models.slip import Slip\n", ""),
        (
            "comodel",
            "",
            "    slip_id = fields.Many2one('hr.payslip')  # odooscan: ignore[OD201, OD202]\n",
        ),
        ("delegate", "", "    _inherits = {'hr.payslip': 'slip_id'}\n"),
    ] {
        let source = beside_unused(head, &format!("{body}{commit}"));
        module(&dir, name, "18.0", &[("x.py", source.as_bytes())]);
    }
    // A name the module builds may be any model, so OD201 says nothing of one the scan lacks. That
    // alone hides nothing else.
    let source = beside_unused("", commit);
    let cases = [
        ("built", "", ""),
        (
            "built_comodel",
            "\n\nclass Z(models.AbstractModel):\n    _name = 'x.z'\n    slip_id = fields.Many2one('hr.payslip')\n",
            "",
        ),
        (
            "built_parent",
            "\n\nclass Z(models.AbstractModel):\n    _inherit = 'hr.payslip'\n",
            "",
        ),
        ("built_record", "", "<record id=\"x\" model=\"hr.payslip\"/>"),
        (
            "built_view",
            "",
            "<record id=\"x\" model=\"ir.ui.view\"><field name=\"model\">hr.payslip</field></record>",
        ),
        (
            "built_action",
            "",
            "<record id=\"x\" model=\"ir.actions.act_window\"><field name=\"res_model\">hr.payslip</field></record>",
        ),
    ];
    for (name, class, record) in cases {
        let built = format!("{BUILT}{class}").replace("import models", "import fields, models");
        let data = format!("<odoo>\n{record}\n</odoo>\n");
        let files = [
            ("x.py", source.as_bytes()),
            ("y.py", built.as_bytes()),
            ("x.xml", data.as_bytes()),
        ];
        load(&module(&dir, name, "18.0", &files), &["x.xml"]);
    }
    let menu =
        "<odoo>\n    <menuitem id=\"x\" parent=\"hr_payroll.menu\"/> <!-- odooscan: ignore[OD302] -->\n</odoo>\n";
    let files = [("x.py", source.as_bytes()), ("x.xml", menu.as_bytes())];
    load(&module(&dir, "data", "18.0", &files), &["x.xml"]);
    let models = module(&dir, "script", "18.0", &[("x.py", source.as_bytes())]);
    let import =
        "import { Slip } from \"@hr_payroll/slip\"; // odooscan: ignore[OD601]\nexport const slips = [Slip];\n";
    bundled(
        models.parent().unwrap(),
        "static/src/x.js",
        "web.assets_backend",
        import,
    );
    let expected = [
        "built/models/x.py:8",
        "built/models/x.py:11",
        "built_action/models/x.py:11",
        "built_comodel/models/x.py:11",
        "built_parent/models/x.py:11",
        "built_record/models/x.py:11",
        "built_view/models/x.py:11",
        "comodel/models/x.py:12",
        "data/models/x.py:11",
        "delegate/models/x.py:12",
        "import/models/x.py:12",
        "script/models/x.py:11",
    ];
    assert_eq!(unused_in(&dir, &[]), expected);
}

/// Odoo never loads a file no manifest lists, and `base` builds a custom model, whose name starts with
/// `x_`, so neither names what a module the scan lacks would hold.
#[test]
fn an_unlisted_file_and_a_custom_model_leave_the_module_judged() {
    let dir = scratch("suppress_absent_none");
    let source = beside_unused("", "");
    let files = [("x.py", source.as_bytes()), ("statement.csv", b"date,amount\n1,2\n")];
    module(&dir, "unlisted", "18.0", &files);
    let custom = "<odoo>\n<record id=\"model_visit\" model=\"ir.model\">\n    <field name=\"name\">Visit</field>\n    <field name=\"model\">x_visit</field>\n</record>\n<record id=\"v\" model=\"x_visit\"/>\n</odoo>\n";
    let files = [("x.py", source.as_bytes()), ("x.xml", custom.as_bytes())];
    load(&module(&dir, "custom_record", "18.0", &files), &["x.xml"]);
    let source = beside_unused("", "    visit_id = fields.Many2one('x_visit')\n");
    module(&dir, "custom_comodel", "18.0", &[("x.py", source.as_bytes())]);
    let modules = ["custom_comodel", "custom_record", "unlisted"];
    assert_eq!(
        unused_in(&dir, &[]),
        modules.map(|name| format!("{name}/models/x.py:8"))
    );
}

/// OD121 waits for a series in `_handle_exception()`, OD508 on `OPL-1`, and OD134 to OD139 on the
/// `self` of a class some series leave without a model. OD201 reads the index, where a rule may wait
/// for the series too. OD103 and OD105 read the file alike on every series.
#[test]
fn a_module_of_unknown_series_keeps_the_suppressions_a_series_decides() {
    let dir = scratch("suppress_seriesless");
    let source = "from odoo import models\nfrom odoo.http import request\n\n\nclass H(models.AbstractModel):\n    _inherit = 'ir.http'\n\n    def _handle_exception(self, e):\n        request.env.cr.rollback()  # odooscan: ignore[OD121]\n        return None  # odooscan: ignore[OD103, OD105, OD201]\n\n\nclass A(models.Model):\n    _name = 'a.a'\n\n\nclass B(A):\n    def create(self, vals):  # odooscan: ignore[OD105]\n        for x in self:\n            self.search([])  # odooscan: ignore[OD134]\n            self.browse(x.id).name  # odooscan: ignore[OD135]\n            self.create({'a': 1})  # odooscan: ignore[OD136]\n        for x in self:\n            x.write({'a': 1})  # odooscan: ignore[OD137]\n        self.search([])[0]  # odooscan: ignore[OD139]\n        return len(self.search([]))  # odooscan: ignore[OD138]\n";
    let http = "from odoo import models\n\n\nclass H(models.AbstractModel):\n    _name = 'ir.http'\n";
    let files = [("a.py", http.as_bytes()), ("x.py", source.as_bytes())];
    let models = module(&dir, "kept", "18.0", &files);
    let manifest = models.parent().unwrap().join("__manifest__.py");
    let text = "{\n    \"version\": \"1.0\",\n    \"depends\": [\"base\"],\n    \"license\": \"OPL-1\",  # odooscan: ignore[OD508]\n}\n";
    fs::write(&manifest, text).unwrap();
    assert_eq!(unused_in(&dir, &[]), ["kept/models/x.py:10"; 2]);
    let known = unused_in(&dir, &["--odoo-version", "18.0"]);
    assert_eq!(
        known,
        [
            "kept/__manifest__.py:4",
            "kept/models/x.py:10",
            "kept/models/x.py:10",
            "kept/models/x.py:10"
        ]
    );
}

/// The runs that keep facts, each test's in a cache of its own. The Windows job of CI runs these, so
/// none fetches a core.
mod facts_cache {
    use super::*;

    /// `oscn <args>` in `dir`, with its cache in `dir/cache`.
    fn cached(dir: &Path, args: &[&str]) -> Command {
        let mut command = oscn_in(dir, args);
        command.env("ODOOSCAN_CACHE_DIR", dir.join("cache"));
        command
    }

    /// Gives `command` the environment `other` sets.
    fn set_env(command: &mut Command, other: &Command) {
        for (name, value) in other.get_envs() {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
    }

    /// A scratch directory with the module `mods/own`, which has one fixable finding.
    fn own(name: &str) -> (PathBuf, PathBuf) {
        let dir = scratch(&format!("facts_{name}"));
        let file = module(&dir, "own", "18.0", &[("x.py", AVERAGED.as_bytes())]).join("x.py");
        (dir, file)
    }

    /// What the summary says the scan read, between its parentheses.
    pub fn read(stderr: &str) -> &str {
        let (_, rest) = stderr.rsplit_once(" indexed, ").unwrap();
        rest.split_once(')').unwrap().0
    }

    pub fn packs(dir: &Path) -> usize {
        fs::read_dir(dir.join("cache/facts")).map_or(0, Iterator::count)
    }

    #[test]
    fn a_second_check_parses_no_file_and_prints_the_same() {
        let (dir, file) = own("second");
        let check = |args: &[&str]| {
            run(cached(
                &dir,
                &[&["check", "mods", "--format", "json"][..], args].concat(),
            ))
        };
        let (code, uncached, stderr) = check(&["--no-cache"]);
        assert_eq!((code, read(&stderr)), (Some(1), "2 files"), "{stderr}");
        assert!(!dir.join("cache").exists());
        let (code, cold, stderr) = check(&[]);
        assert_eq!((code, read(&stderr)), (Some(1), "2 files"), "{stderr}");
        let (code, warm, stderr) = check(&[]);
        assert_eq!((code, read(&stderr)), (Some(1), "2 files, 0 parsed"), "{stderr}");
        assert!(uncached == cold && uncached == warm, "{uncached}\n{cold}\n{warm}");
        let (_, _, stderr) = check(&["--no-cache"]);
        assert_eq!(read(&stderr), "2 files", "{stderr}");
        fs::write(&file, AVERAGED.replace("group_operator", "aggregator")).unwrap();
        let (code, _, stderr) = check(&[]);
        assert_eq!((code, read(&stderr)), (Some(0), "2 files, 1 parsed"), "{stderr}");
        assert_eq!(packs(&dir), 1);
    }

    /// The codes of `x.py` after each edit of it: the first finding turns into another, one is added,
    /// then one goes, each with the facts of the edit before in the cache.
    #[test]
    fn an_edit_changes_adds_and_removes_findings_as_without_the_cache() {
        let (dir, file) = own("edits");
        let tracked = AVERAGED.replace("group_operator='avg'", "track_visibility='onchange'");
        let committed = format!("{tracked}\n    def f(self):\n        self.env.cr.commit()\n");
        for (text, expected) in [
            (AVERAGED, &["OD108"][..]),
            (&tracked, &["OD125"]),
            (&committed, &["OD125", "OD103"]),
            (&committed.replace("track_visibility='onchange'", ""), &["OD103"]),
        ] {
            fs::write(&file, text).unwrap();
            let check = |args: &[&str]| run(cached(&dir, &[&["check", "mods", "--format", "json"], args].concat()));
            let (_, uncached, _) = check(&["--no-cache"]);
            let (_, found, stderr) = check(&[]);
            assert_eq!(found, uncached, "{stderr}");
            if text != AVERAGED {
                assert_eq!(read(&stderr), "2 files, 1 parsed", "{stderr}");
            }
            let found: Vec<serde_json::Value> = serde_json::from_str(&found).unwrap();
            let codes: Vec<&str> = found.iter().map(|d| d["code"].as_str().unwrap()).collect();
            assert_eq!(codes, expected, "{text}");
        }
    }

    #[test]
    fn a_fix_reports_what_is_left_of_the_files_it_rewrote() {
        let (dir, file) = own("fix");
        run(cached(&dir, &["check", "mods"]));
        let (code, _, stderr) = run(cached(&dir, &["check", "mods", "--fix"]));
        assert_eq!((code, read(&stderr)), (Some(0), "2 files, 1 parsed"), "{stderr}");
        assert!(fs::read_to_string(&file).unwrap().contains("aggregator"));
    }

    #[test]
    fn a_prune_reads_the_facts_of_a_check_unless_told_not_to() {
        let (dir, file) = own("prune");
        run(cached(&dir, &["check", "mods", "--no-cache", "--write-baseline"]));
        fs::write(&file, AVERAGED.replace("group_operator", "aggregator")).unwrap();
        let (code, _, stderr) = run(cached(&dir, &["baseline", "prune", "mods", "--no-cache"]));
        assert_eq!(code, Some(0), "{stderr}");
        assert!(stderr.contains("pruned 1 finding from "), "{stderr}");
        assert!(!dir.join("cache").exists());
        let (code, _, stderr) = run(cached(&dir, &["baseline", "prune", "mods"]));
        assert_eq!(code, Some(0), "{stderr}");
        let (_, _, stderr) = run(cached(&dir, &["check", "mods"]));
        assert_eq!(read(&stderr), "2 files, 0 parsed", "{stderr}");
    }

    /// A byte after the end of an executable changes nothing of what it does.
    #[test]
    fn another_build_reads_no_facts_of_the_one_before() {
        let (dir, _) = own("build");
        run(cached(&dir, &["check", "mods"]));
        let build = dir.join(format!("other{}", std::env::consts::EXE_SUFFIX));
        let bytes = fs::read(env!("CARGO_BIN_EXE_oscn")).unwrap();
        fs::write(&build, [&bytes[..], b"\0"].concat()).unwrap();
        let mode = fs::metadata(env!("CARGO_BIN_EXE_oscn")).unwrap().permissions();
        fs::set_permissions(&build, mode).unwrap();
        // Linux runs no file open for writing, as a child another test forks meanwhile holds it.
        let busy = |e: std::io::Error| e.kind() == std::io::ErrorKind::ExecutableFileBusy;
        while Command::new(&build).arg("--version").output().is_err_and(busy) {}
        let check = || {
            let mut command = Command::new(&build);
            command.args(["check", "mods"]).current_dir(&dir);
            set_env(&mut command, &cached(&dir, &[]));
            run(command)
        };
        for expected in ["2 files", "2 files, 0 parsed"] {
            let (code, _, stderr) = check();
            assert_eq!((code, read(&stderr)), (Some(1), expected), "{stderr}");
        }
        assert_eq!(packs(&dir), 1);
    }

    /// `/proc/self/exe` then names the loader, which tells no two builds apart.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_build_started_through_the_dynamic_loader_keeps_no_facts() {
        let (dir, _) = own("loader");
        let maps = fs::read_to_string("/proc/self/maps").unwrap();
        let mapped = maps.lines().filter_map(|l| Some(&l[l.find('/')?..]));
        let is_loader = |path: &&str| path.rsplit('/').next().is_some_and(|name| name.starts_with("ld"));
        let loader = mapped
            .into_iter()
            .find(is_loader)
            .expect("the test is linked dynamically");
        for _ in 0..2 {
            let direct = cached(&dir, &["check", "mods"]);
            let mut command = Command::new(loader);
            command
                .arg(direct.get_program())
                .args(direct.get_args())
                .current_dir(&dir);
            set_env(&mut command, &direct);
            let (code, _, stderr) = run(command);
            assert_eq!((code, read(&stderr)), (Some(1), "2 files"), "{stderr}");
        }
        assert_eq!(packs(&dir), 0);
    }

    #[test]
    fn a_cache_that_cannot_be_made_changes_nothing_but_the_time() {
        let (dir, _) = own("file");
        fs::write(dir.join("cache"), "a file").unwrap();
        for _ in 0..2 {
            let (code, _, stderr) = run(cached(&dir, &["check", "mods"]));
            assert_eq!((code, read(&stderr)), (Some(1), "2 files"), "{stderr}");
        }
        assert_eq!(fs::read_to_string(dir.join("cache")).unwrap(), "a file");
    }

    #[test]
    fn checks_at_once_print_what_a_lone_one_does() {
        let (dir, _) = own("parallel");
        let (_, alone, _) = run(cached(&dir, &["check", "mods", "--no-cache", "--format", "json"]));
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..3 {
                        let (code, found, stderr) = run(cached(&dir, &["check", "mods", "--format", "json"]));
                        assert_eq!((code, &found), (Some(1), &alone), "{stderr}");
                    }
                });
            }
        });
        assert_eq!(packs(&dir), 1);
    }
}

/// Two commits of a core share its packs, and `--no-cache` still fetches into the cache.
#[test]
fn an_updated_core_parses_only_what_changed() {
    let dir = scratch("facts_core");
    let remote = odoo_remote(&dir, "18.0", RELEASE_18);
    let port = |args: &[&str]| {
        let target = ["check", "target/port17", "--target-series", "18.0"];
        let mut command = oscn_in(&fixtures(), &[&target[..], args].concat());
        command
            .env("ODOOSCAN_ODOO_REMOTE", file_url(&remote))
            .env("ODOOSCAN_CACHE_DIR", dir.join("cache"));
        run(command)
    };
    let (_, uncached, stderr) = port(&["--no-cache"]);
    assert!(
        dir.join("cache/core").is_dir() && facts_cache::packs(&dir) == 0,
        "{stderr}"
    );
    port(&[]);
    let before = facts_cache::packs(&dir);
    fs::write(remote.join("odoo/addons/base/added.py"), "a = 1\n").unwrap();
    git(&remote, &["add", "-A"]);
    git(&remote, &["commit", "-q", "-m", "added"]);
    let (_, found, stderr) = port(&[]);
    assert!(stderr.contains("fetching the 18.0 core"), "{stderr}");
    assert!(facts_cache::read(&stderr).ends_with(", 1 parsed"), "{stderr}");
    assert_eq!(facts_cache::packs(&dir), before);
    assert_eq!(found, uncached);
}
