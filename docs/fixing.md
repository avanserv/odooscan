# Fixing findings

`oscn check --fix` rewrites the reported findings that have a mechanical fix in place, then
reports the findings left. `oscn check --diff` prints the same rewrites as a unified diff and
changes no scanned file.

```sh
oscn check path/to/module --addons-path ~/repos/odoo/odoo --diff > fixes.patch
patch -p1 < fixes.patch    # writes what --fix writes, with the exceptions below
```

On Linux, `--diff` reads the ids, the groups and the capabilities of the user running it, and the
ids its user namespace maps, from `/proc`, and leaves out each file that `--fix` leaves alone unless
only trying the write reveals the refusal. On a mount that sets the group or owner of a new file
itself, as `grpid`, vfat, CIFS with `gid=` or WSL drvfs, it may also leave out a file that `--fix`
writes, and in a user namespace that maps only some ids, or on a file or directory with an ACL, it
may differ from `--fix` either way. On macOS and the BSDs, where only `unsafe` code reaches the ids,
and on Linux in a sandbox without `/proc`, `--diff` reads only the metadata of the file: it then
shows a file that `--fix` leaves alone, as one of another user, and under root leaves out a
read-only file that `--fix` writes. On Windows, `--fix` checks no owner or group, so `--diff` misses
only a refusal that the write reveals, as from an ACL. [What is fixed](#what-is-fixed) lists the
skips and where `--diff` misses them.

The diff names each file as the check reports it, relative to the current directory, so `patch
-p1` applies it from that directory when every path checked is under it. The diff joins the
components of a name with `/` on every platform, so the same `patch -p1` applies on Windows. A file
outside the directory gets a name that climbs out with `..`, as `a/../mods/x.py`, or an absolute
one, and `patch` refuses both as dangerous. Unlike `patch`, `--fix` then reports the findings left
and sets the exit status by them.

## What has a fix

`oscn rules` ends the line of each of these rules with `(fixable)`, and their pages say `yes` under `Has a fix`.

| Rule | Rewrite | Left alone when |
| --- | --- | --- |
| [OD107](rules/OD107.md) | removes `@api.multi` with its line, or leaves in its place a comment that follows it, unless the comment holds a tool directive, as `noqa`, which goes with the line; removes the `api` import once nothing else names `api` | code shares the line; the comment after it holds a directive about the next line, as `pylint: disable-next=`, which would lose what it says of the `def` if dropped with the line; `@api.one` returned a list, so it is never removed |
| [OD108](rules/OD108.md) | `group_operator=` becomes `aggregator=` | the call also passes `aggregator=`, or unpacks a dict with `**` |
| [OD109](rules/OD109.md) | `self._cr`, `self._uid` and `self._context` become `self.env.cr`, `self.env.uid` and `self.env.context` | the attribute is assigned or deleted |
| [OD125](rules/OD125.md), [OD126](rules/OD126.md) | `sudo(user)` becomes `with_user(user)`, and so does a call that unpacks every other argument, as `sudo(user, *args)` or `sudo(user, **kwargs)`: empty, that is `sudo(user)`, and otherwise both names raise | the call gives `sudo()` another argument that it does not unpack; the call is in a method named `sudo`, which may forward its user as the flag |
| [OD125](rules/OD125.md), [OD126](rules/OD126.md) | `flush()` and `invalidate_cache()` become `env.flush_all()` and `env.invalidate_all()` given no argument, and `flush_model()` and `invalidate_model()` given only field names as a list or tuple literal, by position or as `fnames=`; `refresh()` becomes `invalidate_cache()` before saas~15.4 and `env.invalidate_all()` from it | the call passes records, ids, or field names in anything but a list or tuple literal, as a variable or `None`; `refresh()` is given an argument; the receiver is `super()`; a file of the scan binds the old name, as below; `recompute()` always stays |
| [OD125](rules/OD125.md), [OD126](rules/OD126.md) | `check_access_rule(op)` becomes `check_access(op)`; `check_access_rights(op)` becomes `browse().check_access(op)`, and given `raise_exception` as a `True` or `False` literal, by position or keyword, `browse().check_access(op)` or `browse().has_access(op)` without it | `raise_exception` is another value, a positional one in parentheses, or beside a comment; `check_access_rights()` unpacks an argument, passes a keyword other than `operation=` and `raise_exception=`, or passes more than two arguments; the receiver is `super()`; a file of the scan binds the old name, as below |
| [OD126](rules/OD126.md) | `user_has_groups(spec)` becomes `env.user.has_groups(spec)` | the call is given anything but one positional argument; the receiver is `super()`; a file of the scan binds the old name, as below |
| [OD125](rules/OD125.md) | `@route(type='json')` becomes `type='jsonrpc'` in the same quotes | the `type` is more than quotes around `json`, as `u'json'` or `'js' 'on'` |
| [OD125](rules/OD125.md) | `track_visibility=` becomes `tracking=True` given a truthy literal, as `"onchange"`, and `tracking=bool(...)` given another expression; it is removed given a falsy literal, or a literal or a name beside `tracking=True` or a non-zero integer literal | the call unpacks a dict with `**`; a value that is not a falsy literal stands beside `track_sequence=` or `related=` with no `tracking=`, beside a `tracking=` other than `True` or a non-zero integer literal, or, when it is neither a literal nor a name, beside any `tracking=`; the class is not an Odoo model class that binds `_name`, binds neither `_inherit` nor `_register`, has no other base and is the base of no class in the file, where the field may have another definition and only the removal of a truthy literal or a name beside `tracking=True` or a non-zero integer applies, since that `tracking=` tracks the field whatever `track_visibility` an earlier definition gives it; for `tracking=bool(...)`, anything in the file may bind `bool`, or the value is a `yield`; a comment stands beside a keyword to remove or inside a literal to replace |
| [OD126](rules/OD126.md) | `message_post(subtype=S)` becomes `subtype_xmlid=S`, and a string literal `S` without a dot gains `mail.` after its opening quote | `S` is not a string literal, or has no dot and is empty or more than quotes around its value, as `u'mt_note'`; the call also passes `subtype_id=`, `subtype_xmlid=`, a positional argument or `**` |
| [OD306](rules/OD306.md) | `<tree>` becomes `<list>`, in its opening and closing tags | an xpath of a view in its inheritance tree names `tree`, as a step, or as a string beside a call to `name()` or `local-name()`; a module that is not checked has a `<tree>` there; a `<tree>` spec and a `<tree>` it may find are both there; the name comes from a DOCTYPE entity |
| [OD306](rules/OD306.md) | each `tree` of a `view_mode` becomes `list` | the `view_mode` also lists `list`; the field has `eval`, `ref`, `search`, `file` or `type`; its text holds an entity, a CDATA section or a comment |
| [OD306](rules/OD306.md) | the `type` of an `ir.ui.view` record becomes `list` | the field has `eval` or `type`; its text has spaces around `tree`, or holds an entity, a CDATA section or a comment |
| [OD306](rules/OD306.md) | the `mode="tree"` of a field in an arch becomes `mode="list"` | the value holds an entity; the field comes from a DOCTYPE entity |
| [OD325](rules/OD325.md) | `t-esc` becomes `t-out` | the element also has `t-out`, `t-field` or `t-raw`; an `<attribute>` sets the `t-esc`; the view is not QWeb, and the element is not in a kanban, activity, gantt or hierarchy arch; a view in its inheritance tree locates an element by its `t-esc`, through a spec or an xpath, or with `<attribute>` sets `t-esc` or `t-field`, or adds to, removes from or empties `t-out`; the attribute comes from a DOCTYPE entity |

Removing the last `@api.multi` of a file also removes `api` from its `from odoo import`, when that
import binds it once, without `as`, nothing else in the file names `api`, a string that spells
`api.` as a word included, and the file binds no `__all__`. It stays when another file may take
`api` from the file: a file of the module imports `api` or `*` from it, a file of another module
imports it or anything from it, or the scan cannot read the imports of a file of the module or of a
module that depends on it, directly or not. It stays too when a suppression, the baseline or `--since` hides an
`@api.multi`, since that one still needs `api`. An import of `api` alone stays when it spans several
lines, or a comment or another statement shares its line. In an import of several names only a
comment keeps it: one from the name before `api`, or the start of the import when `api` is first,
to the name after it, or to the end of the statement when `api` is last.

A method that [OD125](rules/OD125.md) and [OD126](rules/OD126.md) rename, as `flush()` or
`check_access_rule()`, keeps its old name in every file of the scan once a file of a module of the
scan binds that name in the body of a class, model or plain, by a `def`, an assignment, an import or
any other binding, or anywhere as an attribute, by an assignment or `setattr()`: the model of a
receiver is often unknown, and the new name would skip that override. A `setattr()` whose name is
not a string literal binds each such method the file spells. Odoo imports a test file only for a
test run, and an upgrade script on its own, so a binding in a test file counts only for the test
files of the scan, and one in an upgrade script only for itself. A module of another series cannot
share a database, so its bindings count only for modules of its series, or of none. A Python file
of the scan that does not decode keeps the calls of each such method whose name it spells, and one
that cannot be read keeps them all; a manifest binds nothing. Only the files the scan reads are known: the renamed call skips an override in
a file that git ignores, or in a module installed beside the scan, so pass such modules with
`--addons-path`.

On a model that does not inherit `mail.thread`, [OD219](rules/OD219.md) reports `track_visibility=`
before the fix and the `tracking=` it becomes after it. A removed `track_visibility=` leaves no
finding when the call passes no `tracking=`; when it does, OD219 reports that `tracking=` before the
fix and after it.

A `<tree>` or a `t-esc` is left alone while another view in its inheritance tree finds the element
by its old name, sets `t-esc` or `t-field` on it, or adds to, removes from or empties its `t-out`:
the first would stop the install, and `t-out` would hide the value of the second. Adding to `t-out`
would join the renamed value, and removing from or emptying it may delete it. A `<tree>` spec and
a `<tree>` it may find both stay, even in checked modules: `--exclude`, the baseline or a file left
unwritten could fix one without the other. Only the views of the scan are known: a module installed
beside it that extends one of its views by `tree` or `t-esc` breaks once the view is fixed, so pass
such modules with `--addons-path`. The rename of a `mode` has no such guard: an xpath on
`@mode='tree'` must change with it.

## What is fixed

Only what the check reports: a finding hidden by `--select`, `--ignore`, `--exclude`, a
[suppression comment](suppressing.md), the [baseline](baseline.md) or `--since` stays as it is,
though `--no-baseline` brings the findings of the baseline back into the run. A module is fixed for
the series it is checked as, so under `--target-series 18.0` a 17.0 module gets the rewrites of
18.0, as [Series](series.md) describes. A Python file that does not parse is never
fixed, and neither is an XML file whose text is not its bytes, as one in Latin-1 with a character
above 127: an ASCII file that declares Latin-1 is fixed.

Each file is written once, with every fix of its findings. The bytes around a fix stay as they
are, so the formatting, a byte order mark and CRLF line ends survive, and so do the mode and the
group of the file. When two fixes would touch the same text, the first is applied and the other
finding stays reported. A second `--fix` changes nothing the first one fixed.

`--fix` does not keep the ACL of a file, and says nothing of it: the rewrite gets the one its
directory gives a new file, or none. That may give the group of the file, or a user or group that
either ACL names, more or less access than before. Save the ACL first, as with `getfacl`, to set it
again after the fix.

A file is left alone with a notice when its text changed between the check reading it and the fix,
or when putting the rewrite in its place would change more than its text and its ACL: when the user
cannot write it, when it has other hard links, when it belongs to another user, or when its group
cannot be given to the rewrite. The hard links are checked on Unix and Windows, the owner and the
group on Unix only. Save for group 65534, below, the group is in question only when the directory
does not give it to a new file, as a setgid directory does, any directory on BSD and macOS, and any
directory of a Linux mount with `grpid`: when the user running the fix is not in it, or a user
namespace, as in a rootless container, does not map it.

`--diff` leaves the file out of the diff and gives the same notice, except in the cases below.
`--diff` and `--fix` both find a changed text by comparing it with what the check read. On Linux
`--diff` foresees the other skips without opening the file for write, from the mode, the owner and
the group of the file and its directory, and from the ids, the groups and the capabilities of the
user running it and the ids its user namespace maps, which `/proc` gives. A refusal that only trying
the write reveals, as from a read-only mount, an immutable file or a security module, leaves the
file in the diff. So does a directory where the user cannot create a file, which `--fix` reports as
an error. On a mount that sets the group or owner of a new file itself, `--diff` may leave out a
file that `--fix` writes: on a `grpid` mount, one of the group of its directory that the user is not
in; on vfat, CIFS with `uid=` or `gid=`, or WSL drvfs, one whose owner or group the mount gives.

On a Linux file or directory with a POSIX access ACL, the group bits of the mode are the mask of the
ACL, and its entries decide who may write. `--diff` reads only the mode, so there it may give another
notice than `--fix`, leave out a file that `--fix` fails on with an error, or show one that `--fix`
leaves alone.

Where a user namespace maps only some ids, Linux shows each unmapped owner or group as 65534, the id
that `nobody` and its group have in many containers. `--fix` cannot tell them apart, so there it
leaves a file of group 65534 alone, even in a directory that gives new files that group, and
`--diff` leaves it out. `--fix` does the same on Linux where `/proc` gives no ids. To fix such a
file, run `--fix` outside the container, as the owner of the file and a member of its group. In two
cases `--fix` may still change the group without a notice: on an ID-mapped mount, which shows a
group that its own map lacks as 65534 even when the namespace maps every id, and under a kernel
whose `kernel.overflowgid` is not 65534.

To tell whether the user may write a file or its directory in a namespace that maps only some ids,
`--diff` takes 65534 as unmapped and as no group of the user. Where it is an id the namespace maps,
an unmapped group the user is in, or the user's own uid, as in a container running as `nobody` or
under a bare `unshare -U`, `--diff` may give another notice than `--fix`, leave out a file that
`--fix` writes, or show one that `--fix` leaves alone.

On macOS and the BSDs, and on Linux where `/proc` gives no ids, `--diff` leaves a file out only
when its mode lets no one write it or it has other hard links. It then also prints the rewrite of,
for example, a file of another user or of a group the rewrite cannot be given, or one that its mode
lets others write but not the user running it, and under root it leaves out a read-only file that
`--fix` writes. On Windows, `--diff` leaves a file out when its read-only attribute is set or it
has other hard links, and shows one that only an ACL keeps from the user.

## Fixes in reports

`--format json` and `--format sarif` carry the fix of each reported finding that has one, as
[What has a fix](#what-has-a-fix) lists, so that another tool can show or apply it. A JSON finding
gains a `fix` whose `edits` each hold a `start`, an `end`, the `expected` text and its
`replacement`. A fix that shares edits with other findings, such as the `api` import of OD107, also
holds a `shared`, whose `edits` are the shared ones and whose `among` is the number of findings
that carry them: apply those only once all of these findings are fixed. SARIF has no way to make a
change wait on others, so a SARIF fix leaves them out. A SARIF result gains a `fixes` entry with
one replacement per edit: its `deletedRegion` holds a `byteOffset`, a `byteLength` and the expected
text as its `snippet`, and its `insertedContent` holds the replacement. A finding without a fix has
neither, and the text, `github`, `gitlab`, `markdown` and `junit` formats carry no fix.

The offsets count bytes into the file as read, a byte order mark included. The column of a finding
counts Unicode code points instead, whatever the format and the kind of file, and leaves out a byte
order mark that opens the file: `é` takes one column, where UTF-8 has two bytes. A SARIF run
declares this as its `columnKind`, `unicodeCodePoints`. The SARIF replacements of a fix come last
first, so applying them one after the other or each against the original gives the same text.
`--fix` writes an edit only while the file still holds the expected text there, and a tool applying
a report should check the same. A fix that overlaps another stays in both findings, though `--fix`
applies only the first, as [What is fixed](#what-is-fixed) says. A report also carries the fix of a
finding in a file that `--fix` leaves alone, such as a read-only or hard-linked one.

## Exit status and flags

With `--fix`, the exit status is 1 when findings are left, those of a file left alone included, 0
when none are, and 2 when a write fails; the other files are still written. With `--diff` it is 1
when anything is reported, whether it has a fix or not, so a CI job running `--diff` fails until
the code is clean, and 2, as with `--fix`, when the metadata or the link count of a file to rewrite
cannot be read.

`--fix` and `--diff` cannot be combined, and neither can be combined with `--write-baseline`.
`--diff` prints only the diff, so it also refuses `--format` and `--statistics`; `--fix` reports
what is left in any format.
