//! `check --fix` and `check --diff`: the rewrites that the reported findings carry, file by file.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use odooscan_core::Diagnostic;
use odooscan_core::fix::{self, Fix, Outcome};

use crate::output::count;

/// The notice of a file the user running the check may not write. Each notice is a constant so that
/// `--diff` foresees a skip in the words `--fix` gives.
const NOT_WRITABLE: &str = "is not writable";
/// The notice of a file that the rename would split from its other hard links.
#[cfg(any(unix, windows))]
const LINKED: &str = "has other hard links";
/// The notice of a file that the rename would hand to the user running the check.
#[cfg(unix)]
const OWNED_APART: &str = "belongs to another user";
/// The notice of a file whose group `fchown` refuses with EPERM.
#[cfg(unix)]
const NOT_IN_GROUP: &str = "belongs to a group its owner is not in";
/// The notice of a file whose group the user namespace does not map, so `fchown` gives EINVAL, or
/// may not map, when it shows as `OVERFLOW_ID`.
#[cfg(unix)]
const UNGIVEABLE: &str = "belongs to a group the rewrite cannot be given";

/// A file as the fixes of its findings rewrite it.
struct Rewrite<'d> {
    path: &'d Path,
    before: Vec<u8>,
    after: Vec<u8>,
    /// The findings whose fix the rewrite applies.
    fixed: Vec<&'d Diagnostic>,
}

fn rewrites<'d>(diags: &[&'d Diagnostic], rel: &dyn Fn(&Path) -> String) -> Vec<Rewrite<'d>> {
    let mut by_file: BTreeMap<&Path, Vec<&Diagnostic>> = BTreeMap::new();
    for d in diags.iter().filter(|d| d.fix.is_some()) {
        by_file.entry(&d.path).or_default().push(d);
    }
    by_file
        .into_iter()
        .filter_map(|(path, found)| rewrite(path, found, rel))
        .collect()
}

/// The file at `path` with the fixes of `found` applied in the order of their positions. A file
/// that no longer holds what the scan read is left alone whole, since the other fixes were made
/// against the same text.
fn rewrite<'d>(path: &'d Path, found: Vec<&'d Diagnostic>, rel: &dyn Fn(&Path) -> String) -> Option<Rewrite<'d>> {
    let before = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) => {
            eprintln!("notice: {}: {e}; not fixed", rel(path));
            return None;
        }
    };
    let fixes: Vec<&Fix> = found.iter().filter_map(|d| d.fix.as_ref()).collect();
    let (after, outcomes) = fix::apply(&before, &fixes);
    if outcomes.contains(&Outcome::Mismatch) {
        eprintln!("notice: {} changed since it was checked; not fixed", rel(path));
        return None;
    }
    let fixed = found
        .into_iter()
        .zip(outcomes)
        .filter(|(_, o)| *o == Outcome::Applied)
        .map(|(d, _)| d)
        .collect();
    Some(Rewrite {
        path,
        before,
        after,
        fixed,
    })
}

/// Prints the rewrites of the fixes of `diags` as unified diffs, and writes nothing. Leaves out a
/// file that `--fix` would leave alone, as far as its text, its metadata and the ids of the user
/// running the check tell. Exits 1 when anything is reported, as a check does, so that a diff that
/// leaves findings fails, and 2 when a file to rewrite cannot be resolved or its metadata or link
/// count read.
pub fn diff(diags: &[&Diagnostic], rel: &dyn Fn(&Path) -> String) -> ExitCode {
    show(rewrites(diags, rel), diags, rel)
}

fn show(rewrites: Vec<Rewrite<'_>>, diags: &[&Diagnostic], rel: &dyn Fn(&Path) -> String) -> ExitCode {
    let (shown, failed) = foreseen(rewrites, rel);
    let mut stdout = io::stdout().lock();
    for r in &shown {
        let (old, new) = headers(&rel(r.path), std::path::MAIN_SEPARATOR);
        let (before, after) = (String::from_utf8_lossy(&r.before), String::from_utf8_lossy(&r.after));
        let text = similar::TextDiff::from_lines(&before, &after)
            .unified_diff()
            .header(&old, &new)
            .to_string();
        let _ = stdout.write_all(text.as_bytes());
    }
    eprintln!("{}", counted(diags, shown.len()));
    if failed {
        ExitCode::from(2)
    } else if diags.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// The `a/` and `b/` headers of the diff of `name`, with each `separator` in it turned into `/`
/// so that `patch -p1` takes the diff on Windows too. Keying on the separator, not on `\`, keeps
/// a backslash that a Unix file name holds.
fn headers(name: &str, separator: char) -> (String, String) {
    let name = name.replace(separator, "/");
    (format!("a/{name}"), format!("b/{name}"))
}

/// The line that sums up a diff showing `shown` files. It counts every finding with a fix and
/// every file one is in, so that a file `rewrite` or `foreseen` dropped, or a fix that overlaps
/// another, still counts.
fn counted(diags: &[&Diagnostic], shown: usize) -> String {
    let fixable: Vec<&Path> = diags
        .iter()
        .filter(|d| d.fix.is_some())
        .map(|d| d.path.as_path())
        .collect();
    let files = fixable.iter().collect::<BTreeSet<_>>().len();
    let left = match files.saturating_sub(shown) {
        0 => String::new(),
        n => format!(", {} left out of the diff", count(n, "file")),
    };
    // The verb agrees with the noun next to it, so "0 of 1 diagnostic" takes it too.
    let verb = match (fixable.len(), diags.len()) {
        (1, _) | (0, 1) => "has",
        _ => "have",
    };
    format!(
        "{} of {} {verb} a fix, in {}{left}",
        fixable.len(),
        count(diags.len(), "diagnostic"),
        count(files, "file")
    )
}

/// The rewrites that `--fix` would write, as far as the metadata of their files and the ids of the
/// user tell without opening them for write, which could wake a file watcher, and whether resolving
/// one or reading its metadata or link count failed, which `--fix` reports as an error. The others
/// get the notice or the error that `write` gives.
fn foreseen<'d>(rewrites: Vec<Rewrite<'d>>, rel: &dyn Fn(&Path) -> String) -> (Vec<Rewrite<'d>>, bool) {
    let ids = Ids::read();
    let (mut shown, mut failed) = (Vec::new(), false);
    for r in rewrites {
        let refusal = target(r.path).and_then(|(path, original)| match &ids {
            Some(ids) => ids.refusal(&path, &original),
            None => kept_unopened(&path, &original),
        });
        match refusal {
            Ok(None) => shown.push(r),
            Ok(Some(why)) => eprintln!("notice: {} {why}; not fixed", rel(r.path)),
            Err(e) => {
                eprintln!("error: {}: {e}", rel(r.path));
                failed = true;
            }
        }
    }
    (shown, failed)
}

/// Writes each file that the fixes of `diags` rewrite, once with every fix of its findings. Returns
/// whether a file was written, since the findings left in it then moved, or status 2 when a write
/// failed, once every file was tried.
pub fn write(diags: &[&Diagnostic], rel: &dyn Fn(&Path) -> String) -> Result<bool, ExitCode> {
    let mut failed = false;
    let (mut files, mut fixed) = (0, 0);
    for r in rewrites(diags, rel) {
        match replace(r.path, &r.after) {
            Ok(None) => {
                files += 1;
                fixed += r.fixed.len();
            }
            Ok(Some(why)) => eprintln!("notice: {} {why}; not fixed", rel(r.path)),
            Err(e) => {
                eprintln!("error: {}: {e}", rel(r.path));
                failed = true;
            }
        }
    }
    eprintln!("fixed {} in {}", count(fixed, "diagnostic"), count(files, "file"));
    if failed { Err(ExitCode::from(2)) } else { Ok(files > 0) }
}

/// Writes `bytes` to a new file beside the one `path` names, then renames it over that one, so that
/// a full disk or an interrupt leaves the original whole. The file keeps its mode and its group,
/// and a link its target. Returns why the file was left alone, when it was.
fn replace(path: &Path, bytes: &[u8]) -> io::Result<Option<&'static str>> {
    let (path, original) = target(path)?;
    if let Some(why) = kept(&path, &original)? {
        return Ok(Some(why));
    }
    let (temp, file) = create_beside(&path)?;
    put(&path, &temp, file, &original, bytes)
}

/// The file a link at `path` ends at, which the rewrite replaces, and its metadata.
fn target(path: &Path) -> io::Result<(PathBuf, Metadata)> {
    let path = path.canonicalize()?;
    let original = std::fs::metadata(&path)?;
    Ok((path, original))
}

/// Fills `file`, the new file `temp` names, and renames it over `path`. Removes it when it is left
/// unused, by a skip or a failure.
fn put(path: &Path, temp: &Path, file: File, original: &Metadata, bytes: &[u8]) -> io::Result<Option<&'static str>> {
    let done = fill(file, original, bytes).and_then(|why| match why {
        None => std::fs::rename(temp, path).map(|()| None),
        why => Ok(why),
    });
    if !matches!(done, Ok(None)) {
        let _ = std::fs::remove_file(temp);
    }
    done
}

/// Why `--fix` leaves the file at `path` alone before writing anything: replacing a file that the
/// user running the check cannot write would bypass its mode, and replacing one with other hard
/// links would split it from them. Skipping a read-only file also spares the cleanup a read-only
/// temporary file, which Windows refuses to remove.
fn kept(path: &Path, original: &Metadata) -> io::Result<Option<&'static str>> {
    if OpenOptions::new().write(true).open(path).is_err() {
        return Ok(Some(NOT_WRITABLE));
    }
    linked(path, original)
}

/// What `kept` says, from the mode and the link count of the file alone, where `Ids` cannot be
/// read. Neither tells who runs the check nor what else refuses the write, so the diff still shows,
/// for example, a file that others may write but not the user, or that an ACL or a read-only mount
/// protects, and leaves out a read-only file even for root, which `--fix` run as root writes.
fn kept_unopened(path: &Path, original: &Metadata) -> io::Result<Option<&'static str>> {
    if original.permissions().readonly() {
        return Ok(Some(NOT_WRITABLE));
    }
    linked(path, original)
}

/// Who runs the check, as Linux sees them when it checks a write and a `fchown`: the filesystem ids,
/// the supplementary groups, the capabilities that bypass both checks, and the users and groups the
/// user namespace maps. The standard library reads none of them, and the crates that do (`libc`,
/// `nix`, `rustix`) call `geteuid` and `getgroups` through `unsafe`, so they come from `/proc`.
#[cfg(any(target_os = "linux", target_os = "android"))]
struct Ids {
    uid: u32,
    gid: u32,
    groups: Vec<u32>,
    chown: bool,
    dac_override: bool,
    /// The first id and the count of each range of uids that the user namespace maps.
    uid_ranges: Vec<(u64, u64)>,
    /// The same for the gids.
    gid_ranges: Vec<(u64, u64)>,
}

/// The uid and gid that `stat` gives for an id the user namespace does not map, unless
/// `/proc/sys/kernel/overflowuid` or `overflowgid` was changed.
#[cfg(any(target_os = "linux", target_os = "android"))]
const OVERFLOW_ID: u32 = 65_534;

#[cfg(any(target_os = "linux", target_os = "android"))]
impl Ids {
    /// The ids of this process, or `None` when `/proc` does not give them.
    fn read() -> Option<Self> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let (uid_map, gid_map) = (id_map("/proc/self/uid_map").ok()?, id_map("/proc/self/gid_map").ok()?);
        Self::parse(&status, uid_map.as_deref(), gid_map.as_deref())
    }

    /// The ids `status`, `uid_map` and `gid_map` give, in the formats of the files of those names in
    /// `/proc/self`, or `None` when a line is missing or malformed.
    fn parse(status: &str, uid_map: Option<&str>, gid_map: Option<&str>) -> Option<Self> {
        let caps = u64::from_str_radix(field(status, "CapEff")?.trim(), 16).ok()?;
        Some(Self {
            uid: fs_id(status, "Uid")?,
            gid: fs_id(status, "Gid")?,
            groups: groups(field(status, "Groups")?)?,
            // Bits 0 and 1 of the effective set: CAP_CHOWN and CAP_DAC_OVERRIDE.
            chown: caps & 1 != 0,
            dac_override: caps & 2 != 0,
            uid_ranges: mapped(uid_map)?,
            gid_ranges: mapped(gid_map)?,
        })
    }

    fn is_in(&self, gid: u32) -> bool {
        gid == self.gid || self.groups.contains(&gid)
    }

    /// Whether the mode of `of` grants the user every one of `bits` (`0o2` write, `0o1` search) in
    /// the class they fall in, or CAP_DAC_OVERRIDE bypasses the check, as it does for both. Linux
    /// honours the capability only over a file whose owner and group are both mapped. An ACL, which
    /// std cannot read, is not followed: its mask then stands in the group bits.
    fn may(&self, of: Owned, bits: u32) -> bool {
        let group_mapped = surely_mapped(&self.gid_ranges, of.gid);
        // The user's own unmapped ids read as `OVERFLOW_ID` too. As a group it is likelier foreign,
        // so it is none of the user's, who loses the bits of one they are in, unmapped or the
        // namespace's own 65534. As the user's uid, it gives them the owner bits of every unmapped
        // owner's file.
        let shift = if of.uid == self.uid {
            6
        } else if group_mapped && self.is_in(of.gid) {
            3
        } else {
            0
        };
        let overrides = self.dac_override && group_mapped && surely_mapped(&self.uid_ranges, of.uid);
        overrides || (of.mode >> shift) & bits == bits
    }

    /// What `refused` says of the file at the canonical `path`, whose directory takes the rewrite.
    fn refusal(&self, path: &Path, original: &Metadata) -> io::Result<Option<&'static str>> {
        use std::os::unix::fs::MetadataExt;
        let owned = |m: &Metadata| Owned {
            uid: m.uid(),
            gid: m.gid(),
            mode: m.mode(),
        };
        let dir = std::fs::metadata(path.parent().unwrap_or(path))?;
        // Linux gives a new file the user's group, or the directory's under setgid. A `grpid` mount
        // gives it the directory's too, but the mount option is not read, so there `--diff` may
        // leave out a file that `--fix` writes, as docs/fixing.md says.
        let made_gid = if dir.mode() & 0o2000 == 0 { self.gid } else { dir.gid() };
        let facts = Facts {
            file: owned(original),
            links: original.nlink(),
            dir: owned(&dir),
            made_gid,
        };
        Ok(refused(self, &facts))
    }
}

/// The value after `key:` on its line of `status`.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn field<'s>(status: &'s str, key: &str) -> Option<&'s str> {
    status.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))
}

/// The fourth id on the `Uid:` or `Gid:` line of `status`, the one the kernel checks file access
/// against.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn fs_id(status: &str, key: &str) -> Option<u32> {
    field(status, key)?.split_whitespace().nth(3)?.parse().ok()
}

/// The gids of the value of a `Groups:` line, which is empty for a user in no supplementary group.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn groups(line: &str) -> Option<Vec<u32>> {
    line.split_whitespace().map(|g| g.parse().ok()).collect()
}

/// The text of the `uid_map` or `gid_map` at `path`, or `None` when there is none, as under a kernel
/// built without user namespaces, which maps every id.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn id_map(path: &str) -> io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(map) => Ok(Some(map)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The ranges that the `uid_map` or `gid_map` in `text` maps, or every id when there is none.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn mapped(text: Option<&str>) -> Option<Vec<(u64, u64)>> {
    match text {
        None => Some(vec![(0, 1 << 32)]),
        Some(map) => map.lines().map(range).collect(),
    }
}

/// The first inside id and the count of an `inside outside count` line of `uid_map` or `gid_map`.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn range(line: &str) -> Option<(u64, u64)> {
    let mut ids = line.split_whitespace().map(str::parse::<u64>);
    let first = ids.next()?.ok()?;
    ids.next()?.ok()?;
    Some((first, ids.next()?.ok()?))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn in_ranges(ranges: &[(u64, u64)], id: u32) -> bool {
    let id = u64::from(id);
    ranges
        .iter()
        .any(|&(first, count)| (first..first + count).contains(&id))
}

/// Whether `id`, as `stat` gives it, is surely one that `ranges` maps. The usual rootless map of
/// 65536 ids holds `OVERFLOW_ID`, which `stat` then gives both for the namespace's own `nobody` and
/// for every unmapped id. It is taken for an unmapped one, the likelier of the two, unless the map
/// leaves no id out. For the real one, `may` denies root, or a member, a write that Linux allows, and
/// both `--fix` and `--diff` leave alone a file whose group the rewrite could take.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn surely_mapped(ranges: &[(u64, u64)], id: u32) -> bool {
    let whole = || ranges.iter().map(|&(_, count)| count).sum::<u64>() >= u64::from(u32::MAX);
    in_ranges(ranges, id) && (id != OVERFLOW_ID || whole())
}

/// Off Linux, `--diff` keeps to the metadata: macOS has no `/proc`, the ids FreeBSD's `linprocfs`
/// gives are checked by other rules than the Linux ones `Ids` encodes, and `--fix` checks no owner
/// or group on Windows.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
enum Ids {}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
impl Ids {
    fn read() -> Option<Self> {
        None
    }

    fn refusal(&self, _: &Path, _: &Metadata) -> io::Result<Option<&'static str>> {
        match *self {}
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[derive(Clone, Copy)]
struct Owned {
    uid: u32,
    gid: u32,
    mode: u32,
}

/// What `refused` needs of a file: its owner, group, mode and link count, those of its directory,
/// and the group a new file there takes.
#[cfg(any(target_os = "linux", target_os = "android"))]
struct Facts {
    file: Owned,
    links: u64,
    dir: Owned,
    made_gid: u32,
}

/// The notice `--fix` gives the file of `facts` when `ids` run it, in the order `kept`,
/// `create_beside`, `owned_apart` and `regroup` check: the write bits of the file, the hard links,
/// the directory, the owner, then the group. One that may be unmapped is refused before the group a
/// new file takes, CAP_CHOWN or membership is weighed.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn refused(ids: &Ids, facts: &Facts) -> Option<&'static str> {
    let file = facts.file;
    if !ids.may(file, 0o2) {
        return Some(NOT_WRITABLE);
    }
    if facts.links > 1 {
        return Some(LINKED);
    }
    // `--fix` fails with an error, not a notice, where it cannot create the rewrite, and before it
    // weighs the owner or the group, so the diff keeps the file.
    if !ids.may(facts.dir, 0o3) {
        return None;
    }
    if file.uid != ids.uid {
        return Some(OWNED_APART);
    }
    // First, since `made_gid` and an unmapped group of the user read as `OVERFLOW_ID` too.
    if !surely_mapped(&ids.gid_ranges, file.gid) {
        return Some(UNGIVEABLE);
    }
    let given = file.gid == facts.made_gid || ids.chown || ids.is_in(file.gid);
    (!given).then_some(NOT_IN_GROUP)
}

/// Whether the file at the canonical `path`, of metadata `original`, has other hard links.
#[cfg(unix)]
fn linked(_: &Path, original: &Metadata) -> io::Result<Option<&'static str>> {
    use std::os::unix::fs::MetadataExt;
    Ok((original.nlink() > 1).then_some(LINKED))
}

/// Windows keeps the link count out of `Metadata` until `MetadataExt::number_of_links`, unstable
/// under `windows_by_handle` (rust-lang/rust#63010), lands, so it is asked of a handle. The handle
/// has no read or write right, as the one `std::fs::metadata` opens, so it fails only where
/// `target` would have.
#[cfg(windows)]
fn linked(path: &Path, _: &Metadata) -> io::Result<Option<&'static str>> {
    use std::os::windows::fs::OpenOptionsExt;
    let file = OpenOptions::new().access_mode(0).open(path)?;
    Ok((winapi_util::file::information(&file)?.number_of_links() > 1).then_some(LINKED))
}

#[cfg(not(any(unix, windows)))]
fn linked(_: &Path, _: &Metadata) -> io::Result<Option<&'static str>> {
    Ok(None)
}

/// A new file beside `path`, under a name that no file there has: opening an existing one would
/// write through a link planted at that name, or clobber a file of the user's, and two runs at once
/// would share it.
fn create_beside(path: &Path) -> io::Result<(PathBuf, File)> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let salt = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    for _ in 0..100 {
        let mut name = OsString::from(".");
        name.push(path.file_name().unwrap_or_default());
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        name.push(format!(".oscn-fix-{}-{salt:x}-{n}", std::process::id()));
        let temp = path.with_file_name(name);
        if let Some(file) = create_new(&temp)? {
            return Ok((temp, file));
        }
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists))
}

/// The file `temp` names, created empty, or `None` when a file or a link is there already. On Unix,
/// only its user may open it until `fill` gives it the group and the mode of the original: a file
/// made under the umask could be opened by that group, or anyone, who would keep the descriptor.
fn create_new(temp: &Path) -> io::Result<Option<File>> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    match options.open(temp) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(None),
        Err(e) => Err(e),
    }
}

/// Writes `bytes` to the new file, which only its user may open, with the group and the mode of
/// `original` set first so that the text is never readable beyond what that mode allows, save through
/// an ACL that the directory gives the file. The ACL of `original` is lost: std cannot read one.
/// Returns why the rewrite must not replace the original, when it must not. The file is closed on
/// return, which Windows needs before the rename. The mode comes after the group, since a change
/// of group clears the set-id bits.
fn fill(mut file: File, original: &Metadata, bytes: &[u8]) -> io::Result<Option<&'static str>> {
    let made = file.metadata()?;
    if let Some(why) = owned_apart(original, &made) {
        return Ok(Some(why));
    }
    if let Some(why) = regroup(&file, &made, original)? {
        return Ok(Some(why));
    }
    file.set_permissions(original.permissions())?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(None)
}

/// The rename would hand a file of another user to the one running the fix.
#[cfg(unix)]
fn owned_apart(original: &Metadata, temp: &Metadata) -> Option<&'static str> {
    use std::os::unix::fs::MetadataExt;
    (original.uid() != temp.uid()).then_some(OWNED_APART)
}

#[cfg(not(unix))]
fn owned_apart(_: &Metadata, _: &Metadata) -> Option<&'static str> {
    None
}

/// Gives `file` the group of `original`, since a new file takes the user's primary group, or the
/// directory's under setgid, on a Linux `grpid` mount, or on BSD and macOS. The user may give it
/// only a group they are in (EPERM otherwise), and a user namespace only a group it maps (EINVAL
/// otherwise), so a file of such a group, or of one that may be unmapped, is left alone rather than
/// handed over.
#[cfg(unix)]
fn regroup(file: &File, made: &Metadata, original: &Metadata) -> io::Result<Option<&'static str>> {
    use std::os::unix::fs::MetadataExt;
    give_group(file, made.gid(), original.gid(), Ids::read)
}

/// Gives `file`, made with the group `made`, the group `gid`, where `ids` reads who runs the check.
#[cfg(unix)]
fn give_group(file: &File, made: u32, gid: u32, ids: impl FnOnce() -> Option<Ids>) -> io::Result<Option<&'static str>> {
    // First, since two unmapped groups read as the same gid, and since root of a namespace that maps
    // `OVERFLOW_ID` may give that group, which may not be the one of the file.
    if may_be_unmapped(gid, ids) {
        return Ok(Some(UNGIVEABLE));
    }
    if made == gid {
        return Ok(None);
    }
    match std::os::unix::fs::fchown(file, None, Some(gid)) {
        Ok(()) => Ok(None),
        Err(e) => ungiven(e),
    }
}

/// Whether `gid`, as `stat` gives it, may stand for a group the user namespace does not map. Any
/// other than `OVERFLOW_ID` is taken for a real one, so `ids` is read for that one alone, and where
/// `/proc` gives no ids it may be unmapped. Two unmapped groups pass for real: one that shows as
/// another id, where `kernel.overflowgid` was changed, and one that an ID-mapped mount shows as
/// `OVERFLOW_ID` by its own map, where the gid map of the process is whole.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn may_be_unmapped(gid: u32, ids: impl FnOnce() -> Option<Ids>) -> bool {
    gid == OVERFLOW_ID && !ids().is_some_and(|ids| surely_mapped(&ids.gid_ranges, gid))
}

/// Only Linux has user namespaces: elsewhere 65534 is a group like any other.
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn may_be_unmapped(_: u32, _: impl FnOnce() -> Option<Ids>) -> bool {
    false
}

/// Why the rewrite is left alone when `fchown` failed with `e` because the group cannot be given,
/// or `e` when it failed otherwise. EPERM names a group the user is not in. EINVAL names a group
/// the user namespace does not map, which the user may still be in, so its notice says no more.
#[cfg(unix)]
fn ungiven(e: io::Error) -> io::Result<Option<&'static str>> {
    // EPERM and EINVAL have these numbers on Linux, macOS and the BSDs. Matching the number rather
    // than the kind sends EACCES, which a security module may give, back as an error.
    match e.raw_os_error() {
        Some(1) => Ok(Some(NOT_IN_GROUP)),
        Some(22) => Ok(Some(UNGIVEABLE)),
        _ => Err(e),
    }
}

#[cfg(not(unix))]
fn regroup(_: &File, _: &Metadata, _: &Metadata) -> io::Result<Option<&'static str>> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use odooscan_core::fix::Edit;
    use odooscan_core::rules::Severity;

    use super::*;
    use crate::testing::scratch;

    fn found(path: &Path, start: usize, expected: &str) -> Diagnostic {
        Diagnostic {
            code: "OD108",
            severity: Severity::Warning,
            path: path.to_path_buf(),
            line: 1,
            column: 1,
            message: String::new(),
            flow: vec![],
            related: vec![],
            fix: Some(Fix::single(Edit {
                start,
                end: start + expected.len(),
                expected: expected.to_owned(),
                replacement: "x".to_owned(),
            })),
        }
    }

    #[test]
    fn a_file_that_changed_since_the_scan_is_left_whole() {
        let dir = scratch("changed");
        let path = dir.join("x.py");
        std::fs::write(&path, "a = 1\nb = 2\n").unwrap();
        let (fresh, stale) = (found(&path, 0, "a"), found(&path, 6, "c"));
        let done = write(&[&fresh, &stale], &|p| p.display().to_string());
        let left = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!((done, left.as_str()), (Ok(false), "a = 1\nb = 2\n"));
    }

    /// The scan never reads a file through a link, but a path given to `replace` may be one.
    #[cfg(unix)]
    #[test]
    fn a_linked_file_keeps_its_link_and_its_target_is_rewritten() {
        let dir = scratch("linked");
        let (target, link) = (dir.join("target.py"), dir.join("link.py"));
        std::fs::write(&target, "a = 1\n").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let replaced = replace(&link, b"b = 2\n").unwrap();
        let read = (
            std::fs::read_link(&link).unwrap(),
            std::fs::read_to_string(&target).unwrap(),
        );
        let names = names(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!((replaced, read), (None, (target, "b = 2\n".to_owned())));
        assert_eq!(names, ["link.py", "target.py"]);
    }

    /// The names in `dir`, sorted.
    #[cfg(unix)]
    fn names(dir: &Path) -> Vec<OsString> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_rename_leaves_no_temporary_file() {
        let dir = scratch("rename");
        let path = dir.join("x.py");
        std::fs::create_dir(&path).unwrap();
        let original = std::fs::metadata(&path).unwrap();
        let (temp, file) = create_beside(&path).unwrap();
        let put = put(&path, &temp, file, &original, b"a = 1\n");
        let left = names(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(put.is_err(), "{put:?}");
        assert_eq!(left, ["x.py"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_of_another_user_is_left_alone() {
        use std::os::unix::fs::MetadataExt;
        let root = std::fs::metadata("/").unwrap();
        let dir = scratch("owner");
        let path = dir.join("x.py");
        std::fs::write(&path, "a = 1\n").unwrap();
        let (temp, file) = create_beside(&path).unwrap();
        if file.metadata().unwrap().uid() == root.uid() {
            let _ = std::fs::remove_dir_all(&dir);
            eprintln!("skipped: the test runs as the owner of /, so no other user owns it");
            return;
        }
        let put = put(&path, &temp, file, &root, b"b = 2\n");
        let (text, left) = (std::fs::read_to_string(&path).unwrap(), names(&dir));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(put.unwrap(), Some("belongs to another user"));
        assert_eq!((text.as_str(), left), ("a = 1\n", vec![OsString::from("x.py")]));
    }

    #[cfg(unix)]
    #[test]
    fn a_temporary_file_is_created_for_its_user_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("private");
        let made = create_new(&dir.join("temp")).unwrap().unwrap();
        let mode = made.metadata().unwrap().permissions().mode();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(mode & 0o077, 0, "{mode:o}");
    }

    #[cfg(unix)]
    #[test]
    fn an_unmapped_or_foreign_group_is_skipped() {
        let refused = |errno| ungiven(io::Error::from_raw_os_error(errno)).map_err(|e| e.raw_os_error());
        assert_eq!(
            (refused(22), refused(1), refused(13), refused(5)),
            (
                Ok(Some("belongs to a group the rewrite cannot be given")),
                Ok(Some("belongs to a group its owner is not in")),
                Err(Some(13)),
                Err(Some(5))
            )
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn a_hard_link_is_counted_from_either_name() {
        let dir = scratch("hard-link");
        let (path, other) = (dir.join("x.py"), dir.join("y.py"));
        std::fs::write(&path, "a = 1\n").unwrap();
        let count = |p: &Path| {
            let (p, original) = target(p).unwrap();
            linked(&p, &original).unwrap()
        };
        let alone = count(&path);
        std::fs::hard_link(&path, &other).unwrap();
        let both = (count(&path), count(&other));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!((alone, both), (None, (Some(LINKED), Some(LINKED))));
    }

    /// No CLI run reaches a failure of `target` after `rewrite` read the file, so `show` gets one.
    #[test]
    fn a_diff_exits_2_when_a_file_cannot_be_resolved() {
        let dir = scratch("unresolved");
        let gone = dir.join("gone.py");
        let rewrite = Rewrite {
            path: &gone,
            before: vec![],
            after: vec![],
            fixed: vec![],
        };
        let code = show(vec![rewrite], &[], &|p| p.display().to_string());
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(code, ExitCode::from(2));
    }

    #[test]
    fn the_left_out_count_covers_every_dropped_file() {
        let (a, b) = (found(Path::new("a.py"), 0, "a"), found(Path::new("b.py"), 0, "b"));
        let unfixable = Diagnostic {
            fix: None,
            ..found(Path::new("a.py"), 0, "a")
        };
        let diags = [&a, &b, &unfixable];
        assert_eq!(
            [
                counted(&diags, 0),
                counted(&diags, 2),
                counted(&[&a], 0),
                counted(&[&a, &unfixable], 1),
                counted(&[&unfixable], 0)
            ],
            [
                "2 of 3 diagnostics have a fix, in 2 files, 2 files left out of the diff",
                "2 of 3 diagnostics have a fix, in 2 files",
                "1 of 1 diagnostic has a fix, in 1 file, 1 file left out of the diff",
                "1 of 2 diagnostics has a fix, in 1 file",
                "0 of 1 diagnostic has a fix, in 0 files"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_or_a_file_at_the_temporary_name_is_not_opened() {
        let dir = scratch("taken");
        let (target, planted, kept) = (dir.join("bashrc"), dir.join("planted"), dir.join("kept"));
        std::fs::write(&target, "export A=1\n").unwrap();
        std::os::unix::fs::symlink(&target, &planted).unwrap();
        std::fs::write(&kept, "mine\n").unwrap();
        let opened = (
            create_new(&planted).unwrap().is_some(),
            create_new(&kept).unwrap().is_some(),
        );
        let read = (
            std::fs::read_to_string(&target).unwrap(),
            std::fs::read_to_string(&kept).unwrap(),
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            (opened, read.0.as_str(), read.1.as_str()),
            ((false, false), "export A=1\n", "mine\n")
        );
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    const STATUS: &str = "Name:\toscn\nUid:\t1000\t1001\t1002\t1003\nGid:\t2000\t2001\t2002\t2003\nGroups:\t10 993 2003 \nCapEff:\t0000000000000003\n";

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn the_filesystem_ids_groups_capabilities_and_mapped_groups_are_parsed() {
        let ids = Ids::parse(STATUS, None, Some("         0          0 4294967295\n")).unwrap();
        let read = (ids.uid, ids.gid, ids.groups.clone(), ids.chown, ids.dac_override);
        assert_eq!(read, (1003, 2003, vec![10, 993, 2003], true, true));
        assert_eq!(
            [0, u32::MAX - 1, u32::MAX].map(|gid| in_ranges(&ids.gid_ranges, gid)),
            [true, true, false]
        );
        let alone = STATUS.replace("10 993 2003 ", "").replace("0003\n", "0000\n");
        let ids = Ids::parse(&alone, None, None).unwrap();
        assert_eq!((ids.groups, ids.chown, ids.dac_override), (vec![], false, false));
        assert!(Ids::parse(&STATUS.replace("Uid:", "Uids:"), None, None).is_none());
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn each_capability_is_read_from_its_own_bit() {
        let caps = |set: &str| {
            let ids = Ids::parse(&STATUS.replace("0003\n", set), None, None).unwrap();
            (ids.chown, ids.dac_override)
        };
        assert_eq!((caps("0001\n"), caps("0002\n")), ((true, false), (false, true)));
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_map_gives_the_ids_inside_the_namespace() {
        let ids = Ids::parse(STATUS, Some("0 1000 1\n"), Some("0 100000 65536\n")).unwrap();
        assert_eq!(
            [0, 65_535, 65_536, 100_000].map(|gid| in_ranges(&ids.gid_ranges, gid)),
            [true, true, false, false]
        );
        assert_eq!(
            [0, 1, 1000].map(|uid| in_ranges(&ids.uid_ranges, uid)),
            [true, false, false]
        );
    }

    /// A user 1000 of group 1000, in group 20 too, under a namespace mapping ids 0 to 9999.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn user(chown: bool, dac_override: bool) -> Ids {
        Ids {
            uid: 1000,
            gid: 1000,
            groups: vec![20, 1000],
            chown,
            dac_override,
            uid_ranges: vec![(0, 10_000)],
            gid_ranges: vec![(0, 10_000)],
        }
    }

    /// The user of `user`, under a namespace mapping the first `count` ids.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn mapping(count: u64, chown: bool, dac_override: bool) -> Ids {
        Ids {
            uid_ranges: vec![(0, count)],
            gid_ranges: vec![(0, count)],
            ..user(chown, dac_override)
        }
    }

    /// A file in a `0o755` directory of the user of `user`.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn file(uid: u32, gid: u32, mode: u32, links: u64) -> Facts {
        let dir = Owned {
            uid: 1000,
            gid: 1000,
            mode: 0o40755,
        };
        Facts {
            file: Owned { uid, gid, mode },
            links,
            dir,
            made_gid: 1000,
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn the_skips_of_fix_are_foreseen_from_the_ids_and_the_metadata() {
        let plain = user(false, false);
        assert_eq!(
            [
                refused(&plain, &file(0, 0, 0o644, 1)),
                refused(&plain, &file(0, 0, 0o666, 1)),
                refused(&plain, &file(0, 0, 0o666, 2)),
                refused(&plain, &file(1000, 1000, 0o444, 1)),
                refused(&user(false, true), &file(1000, 1000, 0o444, 1)),
                refused(&plain, &file(0, 20, 0o664, 1)),
                refused(&plain, &file(1000, 1000, 0o644, 1)),
            ],
            [
                Some("is not writable"),
                Some("belongs to another user"),
                Some("has other hard links"),
                Some("is not writable"),
                None,
                Some("belongs to another user"),
                None,
            ]
        );
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn root_in_a_namespace_overrides_no_mode_of_an_unmapped_owner_or_group() {
        let root = user(true, true);
        let in_unmapped_dir = Facts {
            dir: Owned {
                uid: 20_000,
                gid: 1000,
                mode: 0o40755,
            },
            ..file(0, 0, 0o666, 1)
        };
        assert_eq!(
            [
                refused(&root, &file(20_000, 1000, 0o644, 1)),
                refused(&root, &file(20_000, 1000, 0o666, 1)),
                refused(&root, &file(0, 0, 0o644, 1)),
                refused(&root, &file(1000, 1000, 0o444, 1)),
                refused(&root, &file(1000, 20_000, 0o444, 1)),
                refused(&root, &in_unmapped_dir),
            ],
            [
                Some("is not writable"),
                Some("belongs to another user"),
                Some("belongs to another user"),
                None,
                Some("is not writable"),
                None,
            ]
        );
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn the_owner_is_checked_against_the_uid_map_and_the_group_against_the_gid_map() {
        let root = Ids {
            uid: 0,
            gid: 0,
            uid_ranges: vec![(0, 65_536)],
            gid_ranges: vec![(0, 1)],
            ..user(true, true)
        };
        let owned = |uid, mode| Owned { uid, gid: 0, mode };
        let facts = Facts {
            file: owned(5, 0o100_644),
            links: 1,
            dir: owned(0, 0o40755),
            made_gid: 0,
        };
        assert_eq!(refused(&root, &facts), Some("belongs to another user"));
    }

    /// `stat` gives 65534 for an unmapped id, and a map of 65536 ids holds a 65534 of its own.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn the_overflow_id_is_unmapped_unless_the_map_is_whole() {
        let (partial, whole) = (mapping(65_536, true, true), mapping(u64::from(u32::MAX), true, true));
        let (owner, group) = (file(65_534, 1000, 0o644, 1), file(1000, 65_534, 0o444, 1));
        assert_eq!(
            [
                refused(&partial, &owner),
                refused(&whole, &owner),
                refused(&partial, &group),
                refused(&whole, &group),
            ],
            [
                Some("is not writable"),
                Some("belongs to another user"),
                Some("is not writable"),
                None,
            ]
        );
    }

    /// Root of `unshare -r`, whose supplementary groups are unmapped, weighing a file and a directory
    /// of another unmapped owner and group. Only a map that leaves no id out makes 65534 its group.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn an_unmapped_group_is_not_taken_for_one_of_the_user() {
        let root = |count, dac_override| Ids {
            uid: 0,
            gid: 0,
            groups: vec![65_534, 65_534, 0],
            chown: true,
            dac_override,
            uid_ranges: vec![(0, count)],
            gid_ranges: vec![(0, count)],
        };
        let owned = |id, mode| Owned { uid: id, gid: id, mode };
        let foreign = |mode, dir| Facts {
            file: owned(65_534, mode),
            links: 1,
            dir,
            made_gid: 0,
        };
        let (in_own, in_foreign) = (
            foreign(0o664, owned(0, 0o40755)),
            foreign(0o666, owned(65_534, 0o40775)),
        );
        let of = |ids: Ids| [refused(&ids, &in_own), refused(&ids, &in_foreign)];
        let (denied, granted) = (
            [Some("is not writable"), None],
            [Some("belongs to another user"), Some("belongs to another user")],
        );
        assert_eq!([of(root(1, true)), of(root(65_536, true))], [denied, denied]);
        // Without the capability, only the group can grant the write.
        assert_eq!(
            [of(root(65_536, false)), of(root(u64::from(u32::MAX), false))],
            [denied, granted]
        );
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_rewrite_is_not_given_a_group_that_may_be_unmapped() {
        use std::os::unix::fs::MetadataExt;
        let dir = scratch("overflow-group");
        let file = File::create(dir.join("x.py")).unwrap();
        let own = file.metadata().unwrap().gid();
        let give = |made, ids: Option<Ids>| give_group(&file, made, OVERFLOW_ID, || ids).unwrap();
        let given = [
            give(own, Some(mapping(65_536, true, false))),
            give(OVERFLOW_ID, Some(mapping(65_536, true, false))),
            give(OVERFLOW_ID, Some(mapping(1, true, false))),
            give(own, None),
            give(OVERFLOW_ID, None),
            give(OVERFLOW_ID, Some(mapping(u64::from(u32::MAX), false, false))),
        ];
        let left = file.metadata().unwrap().gid();
        let _ = std::fs::remove_dir_all(&dir);
        let ungiveable = Some("belongs to a group the rewrite cannot be given");
        assert_eq!(
            given,
            [ungiveable, ungiveable, ungiveable, ungiveable, ungiveable, None]
        );
        assert_eq!(left, own);
        assert!(!may_be_unmapped(1000, || None));
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_group_that_may_be_unmapped_is_left_out_of_the_diff() {
        let whole = u64::from(u32::MAX);
        let of = |ids: Ids, made_gid| {
            let facts = Facts {
                made_gid,
                ..file(1000, OVERFLOW_ID, 0o644, 1)
            };
            refused(&ids, &facts)
        };
        let member = |count| Ids {
            groups: vec![1000, OVERFLOW_ID],
            ..mapping(count, false, false)
        };
        let ungiveable = Some("belongs to a group the rewrite cannot be given");
        assert_eq!(
            [
                of(mapping(65_536, true, false), 1000),
                of(member(65_536), 1000),
                of(mapping(1, false, false), OVERFLOW_ID),
                of(mapping(65_536, false, false), OVERFLOW_ID),
            ],
            [ungiveable; 4]
        );
        assert_eq!(
            [
                of(mapping(whole, true, false), 1000),
                of(member(whole), 1000),
                of(mapping(whole, false, false), OVERFLOW_ID),
                of(mapping(whole, false, false), 1000),
            ],
            [None, None, None, Some("belongs to a group its owner is not in")]
        );
    }

    /// `--fix` fails on a directory it cannot create the rewrite in before it weighs the owner.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_directory_the_rewrite_cannot_be_made_in_keeps_the_file_in_the_diff() {
        let in_dir = |mode| Facts {
            dir: Owned { uid: 0, gid: 0, mode },
            ..file(0, 0, 0o666, 1)
        };
        let (plain, root) = (user(false, false), user(true, true));
        assert_eq!(
            [
                refused(&plain, &in_dir(0o40755)),
                refused(&plain, &in_dir(0o40776)),
                refused(&plain, &in_dir(0o40777)),
                refused(&root, &in_dir(0o40755)),
            ],
            [
                None,
                None,
                Some("belongs to another user"),
                Some("belongs to another user")
            ]
        );
    }

    /// The group of a setgid directory is the one the rewrite takes, whatever the user's is.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_setgid_directory_gives_the_rewrite_its_group() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = scratch("setgid");
        let path = dir.join("x.py");
        std::fs::write(&path, "a = 1\n").unwrap();
        let original = std::fs::metadata(&path).unwrap();
        let ids = Ids {
            uid: original.uid(),
            gid: original.gid().wrapping_add(1),
            groups: vec![],
            chown: false,
            dac_override: false,
            uid_ranges: vec![(0, 1 << 32)],
            gid_ranges: vec![(0, 1 << 32)],
        };
        let mode = |bits| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(bits)).unwrap();
        // A directory made under a setgid one is setgid already.
        mode(0o775);
        let plain = ids.refusal(&path, &original).unwrap();
        mode(0o2775);
        let setgid = std::fs::metadata(&dir).unwrap().mode() & 0o2000 != 0;
        let under_setgid = ids.refusal(&path, &original).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(setgid, "the directory did not take the setgid bit");
        assert_eq!(
            (plain, under_setgid),
            (Some("belongs to a group its owner is not in"), None)
        );
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_group_the_rewrite_does_not_take_is_foreseen() {
        let (plain, chown) = (user(false, false), user(true, false));
        let made_foreign = Facts {
            made_gid: 50,
            ..file(1000, 50, 0o644, 1)
        };
        assert_eq!(
            [
                refused(&plain, &file(1000, 50, 0o644, 1)),
                refused(&plain, &file(1000, 20, 0o644, 1)),
                refused(&chown, &file(1000, 50, 0o644, 1)),
                refused(&plain, &made_foreign),
                refused(&plain, &file(1000, 65_534, 0o644, 1)),
                refused(&chown, &file(1000, 65_534, 0o644, 1)),
            ],
            [
                Some("belongs to a group its owner is not in"),
                None,
                None,
                None,
                Some("belongs to a group the rewrite cannot be given"),
                Some("belongs to a group the rewrite cannot be given"),
            ]
        );
    }

    #[test]
    fn a_backslash_separator_gives_slashes_in_the_headers() {
        assert_eq!(
            headers("mods\\m\\x.py", '\\'),
            ("a/mods/m/x.py".to_owned(), "b/mods/m/x.py".to_owned())
        );
    }

    #[test]
    fn a_backslash_in_a_unix_name_stays() {
        assert_eq!(
            headers("mods/a\\b.py", '/'),
            ("a/mods/a\\b.py".to_owned(), "b/mods/a\\b.py".to_owned())
        );
    }
}
