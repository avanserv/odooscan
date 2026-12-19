# Configuration

`oscn check` and `oscn baseline prune` read the nearest `odooscan.toml`, or `pyproject.toml` with
a `[tool.odooscan]` table, in the current directory or above it; `--config` names one instead. Its
keys but [`require-reason`](#reasons) and the [`taint` table](#taint-table) are the `check` flags,
and a flag or `ODOOSCAN_ADDONS_PATH` replaces the key of the same name.

```toml
[tool.odooscan]
addons-path = ["../odoo", "../enterprise"]
odoo-version = "18.0"
ignore = ["OD111"]
exclude = ["/legacy", "migrations/"]
baseline = "odooscan-baseline.json"
```

Paths in the file are relative to it, and so are anchored `exclude` patterns (those with a slash
before the end, such as `/legacy`). An unanchored one, such as `migrations/`, matches at any depth.
Excluded files are still indexed: they only go unreported. An `addons-path` entry may start with
`~`, and `oscn` exits with status 2 when one is not a directory.

## Reasons

With `require-reason = true`, [OD001](rules/OD001.md) also reports each `odooscan: ignore` comment
that does not say why. A comment such as `# odooscan: ignore[OD103] each batch stands alone` gives a
reason: any text after the codes, in the same comment or in a `#` or `//` comment after it. A tool
directive there, such as `# noqa: E501`, is none.

A comment that names OD001 needs no reason, nor does one on the same line as it or on the line it
covers. Neither does a `noqa:`, as other linters read it too. No flag sets the key.

## Cache

`oscn check` and `oscn baseline prune` keep what they read from each file, its findings and the
names it defines and uses, in the `facts/` folder of the cache directory. The next run parses only
the files that changed, those whose reading turns on one that did and the `.pot` file a changed
`.po` file is merged with, and reports the same. A manifest `oscn` refuses is parsed on every run.
The summary then counts the files it parsed, here for a second check of commit `2ad2a6f07e0d` of
Odoo 18.0 with `--odoo-version 18.0`:

```text
1423 diagnostics in 653 modules (653 indexed, 15452 files, 0 parsed) in 1.35s
```

The files parsed are not a share of the files counted before them, as they include some that count
leaves out: `.pot` and SQL files, files under `static/` read for their words alone, such as the XML
of `static/tests`, and the manifests of modules that are not installable or that `oscn` refuses.

A file is found again by its contents, its path in the module, the directory of the module and the
settings of the scan, never by its modification time. A second checkout, or a CI job with a new
directory each time, therefore parses everything again. Another version or build of `oscn` reads
none of it and replaces it.

When no file has changed, that check takes a little over half the time it takes with `--no-cache`:
1.6 s against 2.8 s. The first run takes 2.9 s and writes 89 MB. The times are the medians of ten
rounds, each running the three in turn, with a development build of `oscn` 0.16.1 on 8 cores on
2026-12-19.

Each set of series flags and each taint table keeps facts of its own, and so does each newest series
of the checked modules for the modules on the addons path.

The cache directory is `$ODOOSCAN_CACHE_DIR`, else `$XDG_CACHE_HOME/odooscan` for an absolute
`XDG_CACHE_HOME`, `%LOCALAPPDATA%\odooscan` on Windows, or `~/.cache/odooscan`. Each run removes
from `facts/` the files it wrote there that no run has read for 30 days, and what an interrupted run
left a day ago. Deleting the folder is safe at any time. A cache that is damaged or cannot be written
costs time alone: the files are parsed. `facts/` must be a directory, not a symbolic link, or no
facts are kept. Nor are any on Linux when `oscn` is started through the dynamic loader, as
`ld-linux-x86-64.so.2 oscn check` does.

Facts spell out parts of the scanned code, so on Linux and macOS `oscn` creates the folder and its
files for your user alone. Whoever can write to the folder can hide or invent findings: share or
restore it only where you trust everyone who writes to it.

`--no-cache` parses every file and neither reads nor writes facts. The core `--target-series`
fetches is kept in the same cache directory and is still used. No key of the configuration file
turns the facts off.

## Taint table

The `[taint]` table (`[tool.odooscan.taint]` in `pyproject.toml`) adds
[sources](rules/index.md#sources), sinks and [sanitizers](rules/index.md#where-a-flow-ends) to those
the [OD7 rules](rules/index.md#od7-data-flows) follow. No flag sets it.

```toml
[taint]
sources = ["portal_tools.read_form"]
sanitizers = ["portal_tools.clean_term", "sandbox.safe_eval"]

[taint.sinks]
OD701 = ["portal_tools.run_query"]
code-injection-flow = ["sandbox.run"]
```

A pattern is a dotted name. It matches a dotted path that ends with the pattern's last name and
holds its other names in order, so `cr.execute` matches `self.env.cr.execute` and `sudo().write`
matches `env["x"].sudo().browse(ids).write`. A source matches a call or an attribute, but a
sanitizer or a sink acts only on a call: the sanitizer `record.safe_text` ends the flow of
`cr.execute(q % record.safe_text())`, not of `cr.execute(q % record.safe_text)`. A sanitizer or a
sink on an attribute still hides a built-in source there, so `sanitizers = ["httprequest.data"]`
leaves `request.httprequest.data` untainted.

`[]` stands for an item, as in `env.[].create`, and a name other than the last may end in `()` for
a call. A last `[]` matches only a call of an item, so the sink `handlers.[]` matches
`handlers[k](x)`, and a source `forms.data.[]` never matches the read `forms.data['x']`.

`sudo()` in a pattern stands for [running as superuser](rules/index.md#what-runs-as-superuser), as
the OD7 rules read it, rather than for the call: a call that builds a superuser environment adds it,
and `with_user()` for another user removes it, as `sudo(False)` does except from saas~12.5 on the
records of the superuser. So `sudo().write` matches `x.with_user(SUPERUSER_ID).write(vals)` but not
`x.sudo().with_user(user).write(vals)`, and `sudo().with_user().write` matches only a `with_user()`
for the superuser.

Configured rows match before the built-in ones, so the sanitizer `sandbox.safe_eval` silences
`sandbox.safe_eval(x)` while `safe_eval(x)` still reports OD702. Among themselves, sources match
first, then sanitizers, then sinks.

A source's value is read as a mapping whose keys the user picks too, so it can reach OD704 as well
as the other rules. Each key of `sinks` is one of the OD7 rules, by code or name, but OD716, which
reads what a route returns, and OD717, which reads the values of an attachment. A sink checks its
first positional argument, or without one the keyword `query`, `code`, `expr`, `vals` or
`vals_list`. An OD704 sink reports only a mapping whose keys the user picks, and `%` on what an
OD703 sink returns escapes nothing, unlike `%` on `Markup()`. `oscn` exits with status 2 on a
pattern or a rule it cannot read.
