# odooscan

[![CI](https://github.com/avanserv/odooscan/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/avanserv/odooscan/actions/workflows/ci.yml?query=branch%3Amain)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
[![prek](https://img.shields.io/badge/prek-enabled-brightgreen?logo=pre-commit)](.pre-commit-config.yaml)
[![Complexity: polyscan](https://img.shields.io/badge/complexity-polyscan-brightgreen)](https://github.com/ludo-technologies/polyscan)
[![Conventional Commits](https://img.shields.io/badge/Conventional%20Commits-1.0.0-fe5196?logo=conventionalcommits&logoColor=white)](https://www.conventionalcommits.org)

A quality and security scanner for Odoo modules, written in Rust. It parses Python with ruff's
parser, JS with oxc, and XML, CSV and the translation catalogs of `i18n/` and `i18n_extra/`
natively. It then builds one index of every model, field, method, XML id,
view and access rule across the modules it is given, so rules can check what a single-file linter
cannot. For example, it can tell you that a view names a field its model lacks, or that an XML id
belongs to a module missing from `depends`.

```sh
uv tool install odooscan    # or: pip install odooscan
oscn check path/to/custom-addons --addons-path ~/repos/odoo/odoo,~/repos/odoo/enterprise
```

The wheels hold a prebuilt binary for Linux (glibc and musl), macOS and Windows; `cargo build
--release` builds `target/release/oscn` anywhere else.

The [documentation](https://avanserv.github.io/odooscan/) covers the options,
[configuration](https://avanserv.github.io/odooscan/configuration/),
[CI](https://avanserv.github.io/odooscan/ci/),
[series](https://avanserv.github.io/odooscan/series/),
[baselines](https://avanserv.github.io/odooscan/baseline/),
[suppression](https://avanserv.github.io/odooscan/suppressing/) and
[fixing](https://avanserv.github.io/odooscan/fixing/), with a
[page per rule](https://avanserv.github.io/odooscan/rules/). `oscn explain OD203` prints a rule's
page in the terminal.

## Layout

- `crates/odooscan_core/src/project.rs` finds modules, reads every file in parallel, and keeps
  per-file facts.
  - `cache.rs` keeps those facts between runs, so that a file is parsed only when it or what its
    reading turns on changed, or when it is the `.pot` file a changed `.po` file is merged with.
  - `python.rs`, `xml.rs`, `csvdata.rs`, `js.rs` and `manifest.rs` extract those facts and raise
    the single-file rules, and `po.rs` reads the translation catalogs of `i18n/` and
    `i18n_extra/` and raises the OD8 rules of a single catalog.
- `index.rs` merges the facts. It resolves fields through `_inherit`, `_inherits` and
  `delegate=True`, related comodels, view inheritance, JS module paths and the scripts bundles
  load, and the dependency scope of each module.
  - `bundles.rs` fills each asset bundle as Odoo does, in module load order, applying `append`,
    `prepend`, `before`, `after`, `replace`, `remove` and `include`.
- `checks.rs` holds the cross-file rules.
- `rules.rs` is the registry: code, series range, severity, category, and whether the rule has a
  fix. `docs/rules/` has a page per rule.
- `crates/odooscan` is the CLI.

## Testing

`cargo test` runs a snapshot that scans `crates/odooscan_core/tests/fixtures/custom`, modules
written to trigger every rule, against `core/` beside it, a stand-in for Odoo core whose
auto-install modules pin down which modules count as always installed; accept changes as
CONTRIBUTING.md describes. A case that cannot join that scan gets its own root beside `custom/` and
`core/`. Each module of `cycles/` is scanned alone, by
`oscn check cycles/<module> --addons-path core` in a child process: a cycle the index fails to end
overflows the stack and aborts the whole process, which in `custom/` would kill the test binary
with every test in it, while spawned it fails one test. `bootstrap/` holds a module named `base`,
scanned in process with no addons path, because in `custom/` it would shadow `core/base`, which
every custom module depends on. The false-positive oracle is Odoo itself: a scan of core must
report exactly the findings recorded in `tests/oracle/`, as CONTRIBUTING.md describes.
