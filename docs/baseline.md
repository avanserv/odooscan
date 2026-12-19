# Adopting on an existing codebase

`oscn check --write-baseline` records every current finding in `odooscan-baseline.json` beside the
configuration file, and later runs given `--baseline odooscan-baseline.json` (or the `baseline`
key) report only new ones. A finding is recorded by file, code and message, not line, so edits
around it do not bring it back. When findings are fixed, a notice counts those that
`oscn baseline prune` would drop with the same paths and settings. `--fix` leaves the findings the
baseline hides as they are, as [Fixing findings](fixing.md) describes.

`oscn baseline prune` drops the fixed findings and keeps the file shrinking. It takes the paths, the
configuration and the flags of `check` that choose what is scanned and reported, lowers each count
to what the scan still finds and records no new finding. An entry the run cannot see stays:

- one of a code `--select` or `--ignore` leaves out, or in an excluded file;
- one outside the modules found under the given paths, or in a module that is not installable or
  whose manifest is not read;
- one in a file the checked modules do not report on, or in a deleted module;
- one of a rule outside the series the module is checked as, by its manifest, `--odoo-version` or
  `--target-series`;
- one of a cross-module rule, or of [OD001](rules/OD001.md), when `base` is not indexed, as without
  `--addons-path`;
- one of OD001 when `--target-series` is given, or in a module whose series the run does not know, as
  it judges few suppressions there.

Some rules also depend on the series within their range, or on the addons path, so run prune with
the `--odoo-version`, `--target-series` and addons path the baseline was written with. With other
settings, prune drops such entries as fixed, and the notice of `check` counts them.

A deleted file's entries go when its module is checked. While the scan cannot read in full one of
these files of a checked module, prune writes nothing and `check` gives no notice of fixed findings,
since that file may hide findings in others:

- a Python file that does not decode or parse, or parses only as Python 2;
- a JavaScript file that does not parse, or a script under `static/src` that is not UTF-8;
- a data file or template that does not decode or parse;
- a CSV file the scan refuses, as Odoo stops the install on it.
- any file the scan cannot open or read at all, such as one without read permission.

Prune exits 2 then and on any other error, such as a missing or malformed baseline, bad settings or
a failed write, and 0 otherwise, whether or not it removed anything; never 1. Writing the baseline
again with `--write-baseline` drops the fixed findings too, but also records every new one.

`--no-baseline` ignores the baseline, the `baseline` key included, for one run, so its findings are
reported and `--fix` and `--diff` rewrite them. It cannot be combined with `--baseline` or
`--write-baseline`.

## Checking what a branch changes

`oscn check --since <ref>` reports only the findings on lines added or changed since the merge
base of the ref and `HEAD`, such as `--since main` on a feature branch. The whole project is still
indexed, so cross-module rules see everything; only the report is narrowed. Run it inside the
repository, since git finds the base from the current directory.

- Uncommitted edits count, as the working tree is compared with the base, and an untracked file
  that git does not ignore counts as changed on every line.
- A finding whose data flow passes through a changed line counts, as does one with a related
  location on a changed line, such as an untranslated entry of an OD803 finding. Changing the
  assignment a tainted value goes through reports the query it reaches.
- A file git shows as binary, including a text file `.gitattributes` marks `-diff` or `binary`,
  counts as changed on every line, since the branch under review controls `.gitattributes`.
- A moved or renamed file counts as changed on every line, so a file moved into a scanned module
  from a path the scan leaves out reports its findings.
- A deleted line marks nothing, so removing a sanitizer reports nothing unless a line the flow
  passes through changed too.
- With a baseline, the counts go to the findings on unchanged lines first, so a third copy of a
  finding recorded twice is reported when it is the one on a changed line.

A notice counts the findings left out on unchanged lines. `--fix` and `--diff` rewrite only the
reported findings. `--since` exits 2 when git fails: before scanning when it cannot find the base,
as on an unknown ref, outside a repository or with no history shared with `HEAD`, and after
scanning when it cannot list the changes. It cannot be combined with `--write-baseline`.
