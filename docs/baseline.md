# Adopting on an existing codebase

`oscn check --write-baseline` records every current finding in `odooscan-baseline.json` beside the
configuration file, and later runs given `--baseline odooscan-baseline.json` (or the `baseline`
key) report only new ones. A finding is recorded by file, code and message, not line, so edits
around it do not bring it back. When findings are fixed, a notice says so. `--fix` leaves the
findings the baseline hides as they are, as [Fixing findings](fixing.md) describes.

`oscn baseline prune` drops the fixed findings and keeps the file shrinking. It takes the paths, the
configuration and the flags of `check` that choose what is scanned and reported, lowers each count
to what the scan still finds and records no new finding. An entry the run cannot see stays:

- one of a code `--select` or `--ignore` leaves out, or in an excluded file;
- one outside the modules found under the given paths, or in a module that is not installable or
  whose manifest is not read;
- one in a file the checked modules do not report on, or in a deleted module;
- one of a rule outside the series the module is checked as, by its manifest, `--odoo-version` or
  `--target-series`;
- one of a cross-module rule when `base` is not indexed, as without `--addons-path`.

Some rules also depend on the series within their range, or on the addons path, so run prune with
the `--odoo-version`, `--target-series` and addons path the baseline was written with. The notice of
`check` run with other settings counts such entries as fixed too.

A deleted file's entries go when its module is checked. While the scan cannot read in full one of
these files of a checked module, prune writes nothing, since that file may hide findings in others:

- a Python file that does not decode or parse, or parses only as Python 2;
- a JavaScript file that does not parse, or a script under `static/src` that is not UTF-8;
- a data file or template that does not decode or parse;
- a CSV file the scan refuses, as Odoo stops the install on it.
- any file the scan cannot open or read at all, such as one without read permission.

It exits 2 then and on any other error, such as a missing or malformed baseline, bad settings or a
failed write, and 0 otherwise, whether or not it removed anything; never 1. Writing the baseline
again with `--write-baseline` drops the fixed findings too, but also records every new one.

`--no-baseline` ignores the baseline, the `baseline` key included, for one run, so its findings are
reported and `--fix` and `--diff` rewrite them. It cannot be combined with `--baseline` or
`--write-baseline`.
