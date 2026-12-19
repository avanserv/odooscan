# Series

Each rule declares the Odoo series it applies to, and every module is checked against its own
series. The series is the first two parts of a five-part manifest version, so `18.0.1.2.0` means
18.0. Pass `--odoo-version 18.0` for modules whose version does not name one. Those modules
otherwise get only the rules that carry no range. `oscn rules --odoo-version 18.0` lists the
rules whose range does not exclude that series. A listed rule may still stay silent on it, as its
page says. [OD509](rules/OD509.md) reports a version that names another series under
`--target-series` alone, since the Odoo of the target will not install it.

A series is spelled as Odoo names it, in a manifest version, in `--odoo-version` and in
`--target-series` below: `18.0`, `saas~18.1`, or `9.saas~10` for a SaaS release before 11.0, so
`9.saas~10.1.0.0` means 9.saas~10. Of those early SaaS releases, only 9.saas~7 to 9.saas~11 name a
series, ordered between 9.0 and 10.0. 9.saas~12, 9.saas~13, the SaaS releases of 8.0 and 10.0, and
a spelling such as `9.10` or `10.1` stay unknown: a module whose version names one gets only the
rules that carry no range, and both flags refuse them.

The series also decides the model of a class without `_name` whose `_inherit` is absent, a list or a
tuple, and of a class whose `_name` tests false, which saas~18.1 names after the class as
[OD209](rules/OD209.md) describes. A module of unknown series reads it as before saas~18.1, and
where the two readings differ, the module's models count as built at runtime. The module's models
also count as built at runtime for a class of unknown series with no `_name` and no `_inherit` or an
empty one, on a proven Odoo base, and with a base that is a model class of its file, a class of its
file that binds `_name` or `_inherit`, or a class of its file that derives from such a class: the
scan leaves it unnamed, while saas~14.4 names it after itself. A proven Odoo base is a model class
the file imports from `odoo` or `openerp` by an import bound when the class statement runs, as
[OD209](rules/OD209.md) describes, or a model class of the file that derives from one. Models built
at runtime in code outside the top-level `tests/`, a root `tests.py`, `examples/`, `migrations/` and
`upgrades/` act as with a `_name` given by an expression: a model id that no indexed module defines
is not reported, [OD201](rules/OD201.md) skips a model no indexed module defines, and
[OD604](rules/OD604.md) checks no method the module's scripts call.

[OD201](rules/OD201.md), [OD206](rules/OD206.md) and [OD603](rules/OD603.md) stay silent on a model
no indexed module defines, and [OD202](rules/OD202.md) and OD603 on one only a module missing from
`depends` defines, when its name fits what the module, a module in its `depends` or an
always-installed module may build. [OD203](rules/OD203.md), [OD210](rules/OD210.md) and
[OD304](rules/OD304.md) stay silent on a path that fails on such a model. For OD201, OD304 and a
path or domain Odoo checks as the module loads, an always-installed module that depends on the
module does not count, since it loads after it. What a module may build is read from its code
outside `tests/`, `tests.py`, `examples/`, `migrations/` and `upgrades/`: the start an expression
shows, every name when it shows no literal start, and for a class of unknown series each name
another reading gives it, unless that name is one of the class's parents. Another module's start
counts only when it contains a `.`, as model names usually do, so a helper that names the models of
an always-installed module silences no other module. For these rules, `base` builds only names that
start with `x_`, the custom models a user creates in the database, whatever its code shows, and it
never counts as building models at runtime, its own check included. For OD203, OD210 and OD304,
such a model holds beyond every model's fields only those whose names start with `x_` and those of
the mixins `mail` adds to it when its `ir.model` row asks (`mail.thread`, `mail.activity.mixin` and
`mail.thread.blacklist`; 18.0 `addons/mail/models/ir_model.py:101-116`, 20.0 `:72-88`), or any
field when `mail` is not indexed, as the database may still install it.

`--target-series 19.0` checks every module given to `check` as if its manifest named 19.0, against
the core on the addons path, or the one fetched below when none is given, so a port shows what that
series removed or no longer defines. A module on the addons path keeps the series its own manifest
names, and one whose manifest names none takes the target. Whether its nested records count, from
saas~15.1 or for a child server action from saas~18.2, depends on the series of the checked modules
instead, as [OD301](rules/OD301.md) describes. So does whether the `/id` cell of a nested CSV column
defines an id, from saas~13.1. When an addons path entry is the root of an Odoo checkout and its
`odoo/release.py` names another series, a notice says so; an entry such as the checkout's
`odoo/addons` gives none, since the scan does not look above an entry for `release.py`. The flag
conflicts with `--odoo-version` and has no configuration key.

A summary then counts the findings per kind and per rule. A deprecation rule reporting at error
severity counts as a removed API, below it as a deprecated API. The index rules OD201-OD207,
OD210-OD212, OD224, OD227, OD229, OD230, OD301, OD302, OD304, OD309-OD312, OD314, OD316, OD320,
OD322, OD324, OD329-OD332, OD503, OD518, OD519, OD601-OD606, OD608 and OD614-OD616 count as missing
upstream: each reports a model, field, column, method, XML id, template, view element, selection
value, component prop, widget, client action, service, tour, module, Python package or file, or
imported name that the code names and nothing it depends on defines, an override or hook that no
longer fits its parent, an inherited or related field whose type it no longer matches, a required
field a data record leaves unset, a required prop a template leaves out, or a script its page lacks.
Every other finding counts as other. With `--format text` the summary follows the findings, and
`--statistics` prints it alone; with any other format it goes to stderr. Each `json` and `gitlab`
finding then carries `kind`, each `sarif` result `properties.kind`, each `markdown` finding a
trailing `(kind: removed)` and each `junit` failure a `Kind: removed` line, with one of `removed`,
`deprecated`, `upstream` or `other` as the summary counts them; without `--target-series` none of
them appears. `--fix` applies the rewrites of the target's findings, as [Fixing findings](fixing.md)
describes.

When no addons path entry is an Odoo checkout and no `base` module is found on the addons path or
among the checked paths, `oscn` fetches the target's core with `git`, which must be on `PATH`. It
asks odoo/odoo for the head of the series' branch on each run, `18.0` for 18.0, `saas-18.1` for
saas~18.1 and `saas-10` for 9.saas~10, and fetches that commit unless the cache holds it, without
translations, without tests but the scripts under `static/tests`, and without assets other than
scripts and templates. Each commit is a directory of `core/` in the cache. The branch keeps its
newest commit and the one before it, so that a run still reading the one before keeps it. A run
that brings the cache up to the head then removes leftovers untouched for a day: what an
interrupted run left, and commit directories no branch records. A run that falls back to the cache
removes nothing. [Cache](configuration.md#cache) says where the cache is; `--no-cache` leaves the
fetched core in use. On Windows, a cache in a deep directory may need `git config --global
core.longpaths true`. `ODOOSCAN_ODOO_REMOTE` replaces `https://github.com/odoo/odoo`, for a mirror
or a local clone. An ssh remote never prompts, gives up on a host that does not answer within 30
seconds and drops a connection silent for about 45 seconds, unless `GIT_SSH_COMMAND`, `GIT_SSH` or
`core.sshCommand` says how to run ssh; an ssh run that way may still ask for a passphrase. Git
itself never prompts for a user name or password, ignoring `GIT_ASKPASS`, `core.askPass` and
`SSH_ASKPASS`, so a remote that asks fails at once, even when an askpass program would answer it:
keep such credentials in a credential helper. A credential helper still gives what it holds, and
one that opens its own window stalls the step until its deadline.

Resolving the head gives up after a minute, and the fetch and the checkout after 30 minutes each; a
step that runs out of time is killed with every process still running under it. On Linux and macOS,
a step is killed the same way when `oscn` ends during it, by a CI cancel's SIGTERM or otherwise. On
Linux, the process that does so first checks that the step still runs. On macOS, where only `unsafe`
code could check it for certain, a process given the id of a step that has just ended could be
killed. A transfer also gives up when it stays below 1 kB/s for 30 seconds over HTTP. When the
remote cannot be reached, a transfer stalls or runs out of time, the branch is missing, `git` cannot
run or the cache cannot be written, a notice says why and the commit last fetched for the branch is
used. Without one, `oscn` exits with status 2 and asks for `--addons-path`.
