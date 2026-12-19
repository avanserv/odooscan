# odooscan

A quality and security scanner for Odoo modules, written in Rust. It parses Python with ruff's
parser, JS with oxc, and XML, CSV and the translation catalogs of `i18n/` and `i18n_extra/`
natively. It then builds one index of every model, field,
method, XML id, view, access rule and JS module across the modules it is given, so rules can check what a single-file linter
cannot. For example, it can tell you that a view names a field its model lacks, or that an XML id
belongs to a module missing from `depends`.

```sh
uv tool install odooscan    # or: pip install odooscan
oscn check path/to/custom-addons --addons-path ~/repos/odoo/odoo,~/repos/odoo/enterprise
```

The wheels hold a prebuilt binary for Linux (glibc and musl), macOS and Windows; `cargo build
--release` builds `target/release/oscn` anywhere else.

The command is `oscn`. `check` reports on the modules found under the given paths. `--addons-path` holds what those
modules build on. It is indexed but never reported on, and an Odoo source checkout stands for its
`addons` and `odoo/addons` directories. The variable `ODOOSCAN_ADDONS_PATH` sets the same thing.
`oscn` expands a leading `~` in each entry and exits with status 2 when an entry is not a directory.
Without `base` on the addons path, the [rules](rules/index.md) that need the index are off and a
notice says so. When a module that a checked module reaches only through its dependencies is not
indexed, a notice names the checked modules where most of those rules stay silent.

Other options:

- `--format github`, `gitlab` and `junit` are for [CI](ci.md); `markdown` writes a report to post
  as a pull or merge request comment, grouped by file; `json` and `sarif` are for other tools. A finding that stands
  for several places, such as each untranslated entry of [OD803](rules/OD803.md), names their first
  20 lines in text, `github`, `gitlab`, `markdown` and `junit`, lists them all in `json`, and
  lists the first 1,000 in `sarif`, following GitHub code scanning's limit of 1,000 locations per
  result, past which it rejects the whole file. `json` and `sarif` also carry the fix of each
  finding that has one, as [Fixes in reports](fixing.md#fixes-in-reports) describes. A column counts
  Unicode code points in every format, as the same section explains.
- `--select OD3` and `--ignore OD111` filter by code prefix.
- `--exclude migrations/,tests/` hides findings in files matching gitignore-style patterns.
- `--statistics` prints counts per rule.
- `--fix` rewrites the findings that have a mechanical fix, and `--diff` prints the rewrites as a
  unified diff, as [Fixing findings](fixing.md) describes.
- `--target-series 19.0` checks the modules given to `check` as of that series and summarizes the
  upgrade, as [Series](series.md) describes. Unless an addons path entry is an Odoo checkout or a
  `base` module is on the addons path or among the checked paths, it fetches the series' core from
  odoo/odoo with git.
- `--no-cache` parses every file rather than take from the cache what the last run read of it, as
  [Cache](configuration.md#cache) describes.
- `--since main` reports only the findings on lines changed since the branch left `main`, as
  [Checking what a branch changes](baseline.md#checking-what-a-branch-changes) describes.

The exit status is 1 when anything is reported or, with `--fix`, when anything is left, and 2
when the settings are invalid, writing a file `--fix` rewrites fails, the core of
`--target-series` can be neither fetched nor found in the cache, or git fails under `--since`.

`oscn explain OD203`, or `oscn explain unresolved-field-path`, prints a rule's page: what it
reports, why Odoo fails on it, and an example of the fix, its links pointing to the site.
[Rules](rules/index.md) lists every one.
