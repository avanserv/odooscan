//! The facts of files, kept between runs. A module has one pack in `facts/` of the cache directory,
//! which holds what each of its files gave under the digest of all that the reading turned on. A pack
//! is checked whole against its own digest before any of it is decoded, since damaged facts may
//! decode into others. Whatever is in doubt is a miss: the file is parsed again, and no state of the
//! cache is an error.

use std::convert::Infallible;
use std::fs::{DirEntry, File};
use std::hash::{BuildHasher, Hasher};
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustc_hash::FxHashMap;
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest as _, Sha256};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a pack that no run uses is kept.
const UNUSED: Duration = DAY.saturating_mul(30);

pub(crate) type Digest = [u8; 32];

const DIGEST: usize = size_of::<Digest>();

/// What a pack writes before each entry: its key, then its length.
const ENTRY_HEAD: usize = DIGEST + size_of::<u64>();

/// The SHA-256 of `parts`, each led by its length, so that no two lists of parts are hashed alike. A
/// weak hash would let a crafted file take the facts of another and so hide its findings.
pub(crate) fn digest(parts: &[&[u8]]) -> Digest {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part);
    }
    hasher.finalize().into()
}

/// All that the reading of a file turns on besides its bytes, one type for each way the scan reads a
/// file. The scan calls a parser from a `read` alone, which opens no file, so a parser that comes to
/// need more finds it only in a field. `KIND`, the input as written and the bytes must together
/// identify a read, as a stored one is found by them. `rel` keeps apart the files of a module that
/// hold the same bytes, also where the reading does not turn on it.
///
/// Equal inputs must be written to equal bytes, which the compiler does not check: write a hash map
/// sorted. Only the suppressions of a rejected manifest are read without an input, as they turn on
/// its bytes alone.
pub(crate) trait Input: Serialize {
    /// Tells the type apart from each other one, as two with the same fields are written alike.
    const KIND: &'static str;

    type Read;

    fn read(&self, bytes: &[u8]) -> Self::Read;
}

/// The key of what `input` reads from `bytes`, none for an input that cannot be written.
pub(crate) fn key<I: Input>(input: &I, bytes: &[u8]) -> Option<Digest> {
    let input = postcard::to_stdvec(input).ok()?;
    Some(digest(&[I::KIND.as_bytes(), &input, &digest(&[bytes])]))
}

/// Where the facts of files are kept between runs, and the scanner they are kept for.
pub struct Cache {
    root: PathBuf,
    scanner: Digest,
}

impl Cache {
    /// The facts kept in the cache directory `root` for the scanner of `version` whose `executable`
    /// is given: the version alone would hand a development build the facts of the one before it.
    pub fn new(root: PathBuf, version: &str, executable: &[u8]) -> Self {
        Self {
            root,
            scanner: digest(&[version.as_bytes(), executable]),
        }
    }

    /// The packs for a run, none when `facts/` is no directory and cannot be made one. A symbolic link
    /// is refused, as the sweep would delete in the directory it points to.
    pub(crate) fn open(&self) -> Option<Packs> {
        let dir = self.root.join("facts");
        if dir.symlink_metadata().is_err() {
            make_private(&dir);
        }
        let held = dir.symlink_metadata().is_ok_and(|m| m.is_dir());
        held.then(|| Packs {
            core: self.root.join("core").canonicalize().ok(),
            dir,
            scanner: self.scanner,
        })
    }
}

/// Creates `dir` and what is missing above it for the user alone, as the facts spell out code.
fn make_private(dir: &Path) {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    let _ = builder.create(dir);
}

/// The packs of `facts/`, as one run finds them.
pub(crate) struct Packs {
    dir: PathBuf,
    /// The canonical directory of the fetched cores.
    core: Option<PathBuf>,
    scanner: Digest,
}

impl Packs {
    /// The pack of the module in `dir` under the settings of the scan `named`. The name holds no
    /// scanner, so that a new one replaces the pack of the old. It only picks the pack: the key of an
    /// entry holds all that its facts turn on.
    pub fn pack(&self, dir: &Path, named: &impl Serialize) -> Pack {
        let name = postcard::to_stdvec(named).ok().and_then(|named| {
            let module = self.module(dir)?;
            let name = digest(&[module.as_os_str().as_encoded_bytes(), &named]);
            Some(format!("{}.pack", hex(&name)))
        });
        let Some(path) = name.map(|name| self.dir.join(name)) else {
            return Pack::default();
        };
        Pack {
            held: Held::load(&path, &self.scanner).unwrap_or_default(),
            place: Some(Place {
                path,
                scanner: self.scanner,
            }),
            ..Pack::default()
        }
    }

    /// The directory of a module as a pack is named after it: the canonical one, short of the commit
    /// of a fetched core, as each update of the core would otherwise add a set of packs.
    fn module(&self, dir: &Path) -> Option<PathBuf> {
        let dir = dir.canonicalize().ok()?;
        let fetched = self.core.as_deref().and_then(|core| dir.strip_prefix(core).ok());
        Some(fetched.map_or_else(
            || dir.clone(),
            |rest| Path::new("core").join(rest.components().skip(1).collect::<PathBuf>()),
        ))
    }

    /// Removes the packs unused for `UNUSED` and what an interrupted run left a day ago. Nothing but a
    /// regular file directly in `facts/` goes, and only under a name this module gives. One dated ahead
    /// is kept, as the clock of either run may be the wrong one, and dated `now` so that it ages. A
    /// run whose clock is over 30 days slow thus dates packs so far back that the next may remove
    /// them, which costs a parse and never a wrong finding.
    pub fn sweep(&self, now: SystemTime) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Some(limit) = entry.file_name().to_str().and_then(kept_for) else {
                continue;
            };
            if !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            if is_stale(&entry, now, limit) {
                let _ = std::fs::remove_file(entry.path());
            } else if entry.metadata().and_then(|m| m.modified()).is_ok_and(|t| ahead(t, now)) {
                date(&entry.path(), now);
            }
        }
    }
}

/// How long the sweep keeps a file of `name`, none for one the cache never writes.
fn kept_for(name: &str) -> Option<Duration> {
    let hexadecimal =
        |text: &str, len| text.len() == len && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let partial = name.strip_prefix('.');
    let (digest, rest) = partial.unwrap_or(name).split_once(".pack")?;
    let known = match partial {
        None => rest.is_empty(),
        Some(_) => rest
            .strip_prefix('-')
            .and_then(|r| r.split_once('-'))
            .is_some_and(|(pid, drawn)| {
                !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) && hexadecimal(drawn, 8)
            }),
    };
    let limit = if partial.is_some() { DAY } else { UNUSED };
    (known && hexadecimal(digest, 2 * DIGEST)).then_some(limit)
}

/// Whether `entry` itself, not what a link points to, was left untouched for `limit` at `now`.
pub fn is_stale(entry: &DirEntry, now: SystemTime, limit: Duration) -> bool {
    let modified = entry.metadata().and_then(|m| m.modified());
    modified.is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > limit))
}

/// A name no other run draws: the process id alone repeats across containers sharing the cache.
/// It stays short, which keeps the paths git checks out on Windows under 260 characters.
pub fn temporary(prefix: &str) -> String {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
    format!(".{prefix}{}-{:08x}", std::process::id(), hasher.finish() as u32)
}

fn hex(digest: &Digest) -> String {
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Where a pack is written, and the scanner its digest covers.
struct Place {
    path: PathBuf,
    scanner: Digest,
}

/// The entries of a pack on disk, each still as written.
#[derive(Default)]
struct Held {
    bytes: Vec<u8>,
    entries: FxHashMap<Digest, Range<usize>>,
}

impl Held {
    /// The pack at `path`, none unless it is whole and `scanner` wrote it. Only a regular file is
    /// opened, as a pipe would block the scan.
    fn load(path: &Path, scanner: &Digest) -> Option<Self> {
        path.symlink_metadata().ok().filter(std::fs::Metadata::is_file)?;
        let bytes = std::fs::read(path).ok()?;
        let (own, body) = bytes.split_first_chunk::<DIGEST>()?;
        if *own != digest(&[scanner, body]) {
            return None;
        }
        let entries = Self::entries(&bytes)?;
        Some(Self { bytes, entries })
    }

    fn entries(bytes: &[u8]) -> Option<FxHashMap<Digest, Range<usize>>> {
        let mut entries = FxHashMap::default();
        let mut at = DIGEST;
        while at < bytes.len() {
            let start = at.checked_add(ENTRY_HEAD)?;
            let (key, len) = bytes.get(at..start)?.split_first_chunk::<DIGEST>()?;
            let len = u64::from_le_bytes(len.try_into().ok()?);
            at = start.checked_add(usize::try_from(len).ok()?)?;
            bytes.get(start..at)?;
            entries.insert(*key, start..at);
        }
        Some(entries)
    }

    fn entry(&self, key: &Digest) -> Option<&[u8]> {
        self.bytes.get(self.entries.get(key)?.clone())
    }

    /// The facts under `key`, none when the entry does not read as one, to its last byte.
    fn get<T: DeserializeOwned>(&self, key: &Digest) -> Option<T> {
        match postcard::take_from_bytes(self.entry(key)?) {
            Ok((read, [])) => Some(read),
            _ => None,
        }
    }
}

/// What the files of one module gave, in the runs before and in this one. The default one, of a run
/// without a cache, holds nothing and keeps nothing.
#[derive(Default)]
pub(crate) struct Pack {
    place: Option<Place>,
    held: Held,
    /// The entries of `held` this run took.
    used: Mutex<Vec<Digest>>,
    added: Mutex<Vec<(Digest, Vec<u8>)>>,
    parsed: Mutex<Vec<PathBuf>>,
}

fn push<T>(list: &Mutex<Vec<T>>, item: T) {
    list.lock().unwrap_or_else(PoisonError::into_inner).push(item);
}

fn taken<T>(list: Mutex<Vec<T>>) -> Vec<T> {
    list.into_inner().unwrap_or_else(PoisonError::into_inner)
}

/// What a module took from the cache, and what it parsed.
pub(crate) struct Closed {
    pub parsed: Vec<PathBuf>,
    pub reused: bool,
}

impl Pack {
    /// What `input` reads from `bytes`, those of the file at `path`.
    pub fn read<I>(&self, input: &I, path: &Path, bytes: &[u8]) -> I::Read
    where
        I: Input<Read: Serialize + DeserializeOwned>,
    {
        let Ok(read) = self.entry(input, path, bytes, || Ok::<_, Infallible>(input.read(bytes)));
        read
    }

    /// As `read`, for an input that may refuse the file. A refusal is not kept.
    pub fn try_read<T, E, I>(&self, input: &I, path: &Path, bytes: &[u8]) -> Result<T, E>
    where
        T: Serialize + DeserializeOwned,
        I: Input<Read = Result<T, E>>,
    {
        self.entry(input, path, bytes, || input.read(bytes))
    }

    /// The facts are written out before the caller has them, as what it does to them may turn on
    /// other files.
    fn entry<T, E, I>(&self, input: &I, path: &Path, bytes: &[u8], parse: impl FnOnce() -> Result<T, E>) -> Result<T, E>
    where
        T: Serialize + DeserializeOwned,
        I: Input,
    {
        let key = self.place.as_ref().and_then(|_| key(input, bytes));
        if let Some(key) = key
            && let Some(read) = self.held.get(&key)
        {
            push(&self.used, key);
            return Ok(read);
        }
        self.note_parsed(path);
        let read = parse()?;
        if let Some(key) = key
            && let Ok(written) = postcard::to_stdvec(&read)
        {
            push(&self.added, (key, written));
        }
        Ok(read)
    }

    /// Counts the file at `path` as parsed.
    pub fn note_parsed(&self, path: &Path) {
        push(&self.parsed, path.to_path_buf());
    }

    /// Writes the pack when this run added to it, with the entries it used alone, and otherwise marks
    /// it as used. A failed write costs the next run a parse and is silent.
    pub fn close(self, now: SystemTime) -> Closed {
        let used = taken(self.used);
        let added = taken(self.added);
        let closed = Closed {
            parsed: taken(self.parsed),
            reused: !used.is_empty(),
        };
        let Some(place) = self.place else {
            return closed;
        };
        if added.is_empty() {
            if closed.reused {
                touch(&place.path, now);
            }
            return closed;
        }
        let mut entries: FxHashMap<Digest, &[u8]> = FxHashMap::default();
        entries.extend(used.iter().filter_map(|key| Some((*key, self.held.entry(key)?))));
        entries.extend(added.iter().map(|(key, written)| (*key, written.as_slice())));
        let mut body = vec![];
        for (key, written) in entries {
            body.extend_from_slice(&key);
            body.extend_from_slice(&(written.len() as u64).to_le_bytes());
            body.extend_from_slice(written);
        }
        let _ = replace(&place.path, &[&digest(&[&place.scanner, &body]), &body]);
        closed
    }
}

/// Moves the modification time of the pack at `path` to `now`, which the sweep reads, once a day at
/// most: a run that parses nothing then writes nothing.
fn touch(path: &Path, now: SystemTime) {
    let modified = path.symlink_metadata().and_then(|m| m.modified());
    if modified.is_ok_and(|t| ahead(t, now) || now.duration_since(t).is_ok_and(|age| age > DAY)) {
        date(path, now);
    }
}

/// Whether `modified` is more than a day after `now`. Neither a concurrent run nor a small clock error
/// dates a pack that far ahead.
fn ahead(modified: SystemTime, now: SystemTime) -> bool {
    modified.duration_since(now).is_ok_and(|by| by > DAY)
}

fn date(path: &Path, now: SystemTime) {
    let _ = File::options()
        .append(true)
        .open(path)
        .and_then(|f| f.set_modified(now));
}

/// Writes `parts` to `path` through a rename, so that a run reading the pack meanwhile finds the old
/// one or the new one whole, and the last of two runs writing it wins.
fn replace(path: &Path, parts: &[&[u8]]) -> std::io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let partial = path.with_file_name(temporary(&format!("{name}-")));
    let mut file = create_private(&partial)?;
    let written = parts.iter().try_for_each(|part| file.write_all(part));
    // Windows renames no open file.
    drop(file);
    let moved = written.and_then(|()| std::fs::rename(&partial, path));
    if moved.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    moved
}

fn create_private(path: &Path) -> std::io::Result<File> {
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

#[cfg(test)]
mod tests {
    use serde::Serializer;

    use super::*;
    use crate::project::{self, Discovery};
    use crate::series::Series;
    use crate::taint::TaintTable;

    /// An empty directory of the test `name`, apart from other runs and the other tests.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("odooscan-cache-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Writes each of `files`, by its path under `dir`.
    fn write(dir: &Path, files: &[(&str, &[u8])]) {
        for (rel, bytes) in files {
            let path = dir.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
    }

    fn cache(root: &Path) -> Cache {
        Cache::new(root.join("cache"), "1.0.0", b"scanner")
    }

    fn names(dir: &Path) -> Vec<String> {
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        let mut names: Vec<_> = entries.map(|e| e.file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    fn age(path: &Path, age: Duration) {
        let file = File::options().append(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
    }

    /// Upper-cases what it reads.
    #[derive(Serialize)]
    struct Shout(&'static str);

    impl Input for Shout {
        const KIND: &str = "shout";

        type Read = String;

        fn read(&self, bytes: &[u8]) -> String {
            String::from_utf8_lossy(bytes).to_uppercase()
        }
    }

    /// What a run of `cache` gives for `texts` as the files of the module in `dir`, and how many of
    /// them it parses.
    fn shouted(cache: &Cache, dir: &Path, texts: &[&str]) -> (Vec<String>, usize) {
        let pack = cache.open().map(|p| p.pack(dir, &())).unwrap_or_default();
        let read = |text: &&str| pack.read(&Shout("a"), &dir.join(text), text.as_bytes());
        let read = texts.iter().map(read).collect();
        (read, pack.close(SystemTime::now()).parsed.len())
    }

    /// The path of the one pack of `cache`.
    fn only_pack(cache: &Cache) -> PathBuf {
        let facts = cache.root.join("facts");
        let [name] = names(&facts).try_into().unwrap();
        facts.join(name)
    }

    #[test]
    fn a_pack_gives_back_what_it_holds_under_the_same_input_and_bytes() {
        let dir = scratch("pack");
        let cache = cache(&dir);
        assert_eq!(
            shouted(&cache, &dir, &["a", "b"]),
            (vec!["A".to_owned(), "B".to_owned()], 2)
        );
        assert_eq!(
            shouted(&cache, &dir, &["a", "b"]),
            (vec!["A".to_owned(), "B".to_owned()], 0)
        );
        assert_eq!(shouted(&cache, &dir, &["a", "c"]).1, 1);
        // The last run wrote the pack again without `b`.
        assert_eq!(shouted(&cache, &dir, &["a", "b", "c"]).1, 1);
        let packs = cache.open().unwrap();
        let pack = packs.pack(&dir, &());
        assert_eq!(pack.read(&Shout("another"), &dir, b"a"), "A");
        assert_eq!(pack.close(SystemTime::now()).parsed, std::slice::from_ref(&dir));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_damaged_pack_is_a_miss_and_written_again() {
        let dir = scratch("damaged");
        let cache = cache(&dir);
        shouted(&cache, &dir, &["a"]);
        let path = only_pack(&cache);
        let whole = std::fs::read(&path).unwrap();
        let mut damaged: Vec<Vec<u8>> = (0..whole.len()).map(|len| whole[..len].to_vec()).collect();
        damaged.extend((0..8 * whole.len()).map(|bit| {
            let mut bytes = whole.clone();
            bytes[bit / 8] ^= 1 << (bit % 8);
            bytes
        }));
        damaged.push([&whole[..], b"\0"].concat());
        damaged.push([&whole[..], &whole[..]].concat());
        for bytes in damaged {
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(shouted(&cache, &dir, &["a"]), (vec!["A".to_owned()], 1));
            assert_eq!(std::fs::read(&path).unwrap(), whole);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The digest of a pack holds for these, as another build of the scanner could write them.
    #[test]
    fn an_entry_that_does_not_read_to_its_last_byte_is_a_miss() {
        let dir = scratch("entry");
        let cache = cache(&dir);
        shouted(&cache, &dir, &["a"]);
        let path = only_pack(&cache);
        let key = key(&Shout("a"), b"a").unwrap();
        let entry = |len: u64, written: &[u8]| [&key[..], &len.to_le_bytes(), written].concat();
        let parsed = |body: &[u8]| {
            std::fs::write(&path, [&digest(&[&cache.scanner, body]), body].concat()).unwrap();
            shouted(&cache, &dir, &["a"]).1
        };
        assert_eq!(parsed(&entry(2, b"\x01A")), 0);
        assert_eq!(parsed(&entry(3, b"\x01AA")), 1);
        assert_eq!(parsed(&entry(2, b"\x02A")), 1);
        assert_eq!(parsed(&entry(2, b"\x01\xff")), 1);
        assert_eq!(parsed(&entry(0, b"")), 1);
        assert_eq!(parsed(&entry(3, b"\x01A")), 1);
        assert_eq!(parsed(&entry(u64::MAX, b"\x01A")), 1);
        assert_eq!(parsed(&key), 1);
        assert_eq!(parsed(b""), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn another_scanner_reads_nothing_of_a_pack_and_replaces_it() {
        let dir = scratch("scanner");
        let cache = cache(&dir);
        shouted(&cache, &dir, &["a"]);
        for (version, executable) in [("1.0.1", &b"scanner"[..]), ("1.0.0", b"rebuilt"), ("1.0.0s", b"canner")] {
            let other = Cache::new(cache.root.clone(), version, executable);
            assert_eq!(shouted(&other, &dir, &["a"]).1, 1, "{version}");
            assert_eq!(shouted(&other, &dir, &["a"]).1, 0, "{version}");
            only_pack(&other);
        }
        assert_eq!(shouted(&cache, &dir, &["a"]).1, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_pack_is_named_by_its_module_and_settings_but_not_by_the_commit_of_a_core() {
        let dir = scratch("named");
        let root = dir.join("cache");
        let modules = [
            "cache/core/aaaa/addons/sale",
            "cache/core/bbbb/addons/sale",
            "cache/core/bbbb/addons/web",
            "addons/sale",
        ];
        let modules = modules.map(|rel| dir.join(rel));
        modules.iter().for_each(|m| std::fs::create_dir_all(m).unwrap());
        let packs = Cache::new(root, "1.0.0", b"scanner").open().unwrap();
        let name = |dir: &Path, named: &dyn Fn(&Packs, &Path) -> Pack| named(&packs, dir).place.unwrap().path;
        let plain = |packs: &Packs, dir: &Path| packs.pack(dir, &(true, Series::parse("18.0")));
        let [old, new, web, own] = modules.each_ref().map(|m| name(m, &plain));
        assert_eq!(old, new);
        assert!(old != web && old != own && web != own);
        assert_eq!(own, name(&modules[3].join("."), &plain));
        assert_ne!(
            own,
            name(&modules[3], &|p, d| p.pack(d, &(false, Series::parse("18.0"))))
        );
        assert_ne!(
            own,
            name(&modules[3], &|p, d| p.pack(d, &(true, Series::parse("17.0"))))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    struct Unwritable;

    impl Serialize for Unwritable {
        fn serialize<S: Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("unwritable"))
        }
    }

    impl Input for Unwritable {
        const KIND: &str = "unwritable";

        type Read = String;

        fn read(&self, bytes: &[u8]) -> String {
            Shout("a").read(bytes)
        }
    }

    #[test]
    fn an_input_or_a_pack_that_cannot_be_identified_is_kept_nowhere() {
        let dir = scratch("unwritable");
        let cache = cache(&dir);
        let packs = cache.open().unwrap();
        let pack = packs.pack(&dir, &());
        assert_eq!(pack.read(&Unwritable, &dir, b"a"), "A");
        assert_eq!(pack.close(SystemTime::now()).parsed.len(), 1);
        for pack in [packs.pack(&dir, &Unwritable), packs.pack(&dir.join("gone"), &())] {
            assert_eq!(pack.read(&Shout("a"), &dir, b"a"), "A");
            assert_eq!(pack.close(SystemTime::now()).parsed.len(), 1);
        }
        assert_eq!(names(&packs.dir), [""; 0]);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Runs `then` while `dir` takes no new file.
    #[cfg(unix)]
    fn locked(dir: &Path, then: impl FnOnce()) {
        use std::os::unix::fs::PermissionsExt;
        let set = |mode| std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
        set(0o500);
        // Root writes there all the same.
        if File::create(dir.join("probe")).is_err() {
            then();
        }
        set(0o700);
    }

    #[cfg(unix)]
    #[test]
    fn a_cache_that_cannot_be_written_is_still_read() {
        let dir = scratch("read-only");
        let cache = cache(&dir);
        locked(&dir, || assert_eq!(shouted(&cache, &dir, &["a"]).1, 1));
        assert!(!cache.root.exists());
        shouted(&cache, &dir, &["a"]);
        locked(&cache.root.join("facts"), || {
            assert_eq!(shouted(&cache, &dir, &["a"]).1, 0);
            assert_eq!(shouted(&cache, &dir, &["b"]), (vec!["B".to_owned()], 1));
        });
        assert_eq!(shouted(&cache, &dir, &["a"]).1, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_root_or_a_pack_that_is_something_else_is_a_miss() {
        let dir = scratch("else");
        let cache = cache(&dir);
        std::fs::write(&cache.root, "a file").unwrap();
        assert_eq!(shouted(&cache, &dir, &["a"]), (vec!["A".to_owned()], 1));
        assert_eq!(std::fs::read(&cache.root).unwrap(), b"a file");
        std::fs::remove_file(&cache.root).unwrap();
        shouted(&cache, &dir, &["a"]);
        let path = only_pack(&cache);
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(shouted(&cache, &dir, &["a"]), (vec!["A".to_owned()], 1));
        // The partial file of the failed write is gone too.
        assert_eq!(only_pack(&cache), path);
        assert!(path.is_dir());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_cache_is_the_users_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("modes");
        let cache = cache(&dir);
        shouted(&cache, &dir, &["a"]);
        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&cache.root), 0o700);
        assert_eq!(mode(&cache.root.join("facts")), 0o700);
        assert_eq!(mode(&only_pack(&cache)), 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_neither_read_nor_followed() {
        use std::os::unix::fs::symlink;
        let dir = scratch("links");
        let cache = cache(&dir);
        shouted(&cache, &dir, &["a"]);
        let path = only_pack(&cache);
        let moved = dir.join("moved.pack");
        std::fs::rename(&path, &moved).unwrap();
        symlink(&moved, &path).unwrap();
        let before = std::fs::read(&moved).unwrap();
        assert_eq!(shouted(&cache, &dir, &["a", "b"]).1, 2);
        assert!(path.symlink_metadata().unwrap().is_file());
        assert_eq!(std::fs::read(&moved).unwrap(), before);
        let facts = cache.root.join("facts");
        let elsewhere = dir.join("elsewhere");
        std::fs::rename(&facts, &elsewhere).unwrap();
        symlink(&elsewhere, &facts).unwrap();
        assert!(cache.open().is_none());
        assert_eq!(shouted(&cache, &dir, &["a"]).1, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_a_name_the_cache_gives_is_swept() {
        let digest = "0123456789abcdef".repeat(4);
        assert_eq!(kept_for(&format!("{digest}.pack")), Some(UNUSED));
        assert_eq!(kept_for(&temporary(&format!("{digest}.pack-"))), Some(DAY));
        for name in [
            String::new(),
            ".pack".to_owned(),
            digest.clone(),
            format!("{digest}.pack.bak"),
            format!("{digest}.pack-1-01234567"),
            format!("{digest}.PACK"),
            format!("{}.pack", digest.to_uppercase()),
            format!("{}.pack", &digest[1..]),
            format!("0{digest}.pack"),
            format!(".{digest}.pack"),
            format!(".{digest}.pack-01234567"),
            format!(".{digest}.pack--01234567"),
            format!(".{digest}.pack-a-01234567"),
            format!(".{digest}.pack-1-0123456"),
            format!(".{digest}.pack-1-0123456g"),
            temporary(""),
            temporary("18.0-"),
        ] {
            assert_eq!(kept_for(&name), None, "{name}");
        }
    }

    #[test]
    fn a_sweep_removes_old_files_of_the_cache_alone() {
        let dir = scratch("sweep");
        let packs = cache(&dir).open().unwrap();
        let name = |c: char| format!("{}.pack", c.to_string().repeat(64));
        let partial = |c: char| temporary(&format!("{}-", name(c)));
        let old = [name('a'), partial('a')];
        let kept = [
            name('b'),
            partial('b'),
            "notes.pack".to_owned(),
            ".1-01234567".to_owned(),
        ];
        for file in old.iter().chain(&kept) {
            std::fs::write(packs.dir.join(file), "x").unwrap();
        }
        age(&packs.dir.join(&old[0]), UNUSED + DAY);
        age(&packs.dir.join(&old[1]), 2 * DAY);
        age(&packs.dir.join(&kept[0]), UNUSED - DAY);
        age(&packs.dir.join(&kept[1]), DAY / 2);
        age(&packs.dir.join(&kept[2]), 2 * UNUSED);
        age(&packs.dir.join(&kept[3]), 2 * UNUSED);
        let nested = [
            packs.dir.join(name('c')).join(name('d')),
            dir.join("cache/core").join(name('e')),
        ];
        for file in &nested {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "x").unwrap();
            age(file, 2 * UNUSED);
        }
        packs.sweep(SystemTime::now());
        let mut left = kept.to_vec();
        left.push(name('c'));
        left.sort();
        assert_eq!(names(&packs.dir), left);
        assert!(nested.iter().all(|f| f.is_file()));
        packs.sweep(SystemTime::now() + 2 * UNUSED);
        assert_eq!(names(&packs.dir), [&kept[3], &name('c'), &kept[2]].map(String::as_str));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The link is old as its name is, so only what it is keeps it.
    #[cfg(unix)]
    #[test]
    fn a_sweep_leaves_a_link_and_its_target() {
        let dir = scratch("sweep-link");
        let packs = cache(&dir).open().unwrap();
        let target = dir.join("target");
        std::fs::write(&target, "x").unwrap();
        age(&target, 2 * UNUSED);
        let link = format!("{}.pack", "a".repeat(64));
        std::os::unix::fs::symlink(&target, packs.dir.join(&link)).unwrap();
        packs.sweep(SystemTime::now() + 4 * UNUSED);
        assert!(target.is_file());
        assert_eq!(names(&packs.dir), [link]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_used_pack_is_marked_once_a_day() {
        let dir = scratch("touch");
        let cache = cache(&dir);
        shouted(&cache, &dir, &["a"]);
        let path = only_pack(&cache);
        let modified = || path.metadata().unwrap().modified().unwrap();
        for (aged, marked) in [(DAY / 2, false), (2 * DAY, true)] {
            age(&path, aged);
            let before = modified();
            assert_eq!(shouted(&cache, &dir, &["a"]).1, 0);
            assert_eq!(modified() != before, marked, "{aged:?}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// As a clock put right leaves it. One a little ahead is as good as fresh.
    #[test]
    fn a_pack_dated_ahead_is_dated_again_and_ages() {
        let dir = scratch("ahead");
        let cache = cache(&dir);
        shouted(&cache, &dir, &["a"]);
        let path = only_pack(&cache);
        let modified = || path.metadata().unwrap().modified().unwrap();
        let date = |ahead: Duration| {
            date(&path, SystemTime::now() + ahead);
            modified()
        };
        let packs = cache.open().unwrap();
        let used = || assert_eq!(shouted(&cache, &dir, &["a"]).1, 0);
        let swept = || packs.sweep(SystemTime::now());
        for run in [&used as &dyn Fn(), &swept] {
            let before = date(DAY / 2);
            run();
            assert_eq!(modified(), before);
            date(400 * DAY);
            run();
            assert!(modified() <= SystemTime::now());
        }
        packs.sweep(SystemTime::now() + UNUSED + DAY);
        assert_eq!(names(&packs.dir), [""; 0]);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Runs that share a cache and write other facts for the same module, as two of one checkout do
    /// while its files change.
    #[test]
    fn parallel_runs_read_each_others_packs_whole() {
        let dir = scratch("parallel");
        let cache = cache(&dir);
        let texts = ["a", "b", "c", "d"];
        std::thread::scope(|scope| {
            for text in texts {
                let (cache, dir) = (&cache, &dir);
                scope.spawn(move || {
                    for turn in 0..50 {
                        let other = texts[turn % texts.len()];
                        let (read, _) = shouted(cache, dir, &[text, other]);
                        assert_eq!(read, [text.to_uppercase(), other.to_uppercase()]);
                    }
                });
            }
        });
        only_pack(&cache);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The settings of a scan.
    #[derive(Clone, Default)]
    struct Scan {
        paths: Vec<PathBuf>,
        addons: Vec<PathBuf>,
        default: Option<Series>,
        target: Option<Series>,
        taint: TaintTable,
    }

    impl Scan {
        fn load(&self, cache: Option<&Cache>) -> Discovery {
            let Self {
                paths,
                addons,
                default,
                target,
                taint,
            } = self;
            project::load_with(paths, addons, *default, *target, taint, cache)
        }

        /// Holds a scan with `cache` to one without, then gives the files it parses, relative to `dir`.
        fn parsed(&self, cache: &Cache, dir: &Path) -> Vec<String> {
            let cached = self.load(Some(cache));
            let (one, other) = (loaded(&self.load(None)), loaded(&cached));
            let differing = one.lines().zip(other.lines()).find(|(a, b)| a != b);
            assert!(one == other, "{differing:?}");
            let rel = |p: &PathBuf| p.strip_prefix(dir).unwrap().to_string_lossy().replace('\\', "/");
            cached.parsed.iter().map(rel).collect()
        }
    }

    /// All that the rules read of `found`. Debug prints every field, so it leaves none out.
    fn loaded(found: &Discovery) -> String {
        let Discovery {
            modules,
            notices,
            broken,
            rejected,
            uninstallable,
            parsed: _,
            reused: _,
        } = found;
        let broken: Vec<_> = broken.iter().map(|b| (&b.path, &b.diag, &b.suppressions)).collect();
        format!("{modules:#?}\n{notices:#?}\n{broken:#?}\n{rejected:#?}\n{uninstallable:#?}")
    }

    /// One cache serves scans of other settings in turn: none parses again what it found before
    /// another ran, but for the manifests none keeps.
    #[test]
    fn a_cached_scan_loads_what_an_uncached_one_does() {
        let dir = scratch("settings");
        let cache = cache(&dir);
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let custom = Scan {
            paths: vec![root.join("custom")],
            addons: vec![root.join("core")],
            ..Scan::default()
        };
        let mut taint = TaintTable::default();
        taint.source("lib.read_form").unwrap();
        taint.sink("OD701", "lib.run_query").unwrap();
        let mut sanitized = taint.clone();
        sanitized.sanitizer("lib.clean_term").unwrap();
        let tainted = |taint: &TaintTable| Scan {
            paths: vec![root.join("custom/bad_sale")],
            taint: taint.clone(),
            ..custom.clone()
        };
        let indexed = Scan {
            paths: vec![root.join("target")],
            addons: vec![root.join("custom"), root.join("core")],
            ..Scan::default()
        };
        let scans = [
            custom.clone(),
            Scan {
                default: Series::parse("15.0"),
                ..custom.clone()
            },
            Scan {
                target: Series::parse("18.0"),
                ..custom.clone()
            },
            tainted(&taint),
            tainted(&sanitized),
            indexed,
        ];
        for scan in &scans {
            scan.load(Some(&cache));
        }
        for scan in &scans {
            let parsed = scan.parsed(&cache, &root);
            assert!(parsed.iter().all(|p| p.ends_with("__manifest__.py")), "{parsed:#?}");
            assert_eq!(parsed.len(), scan.load(None).rejected.len());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    const MANIFEST: &str = "{'version': '18.0.1.0.0', 'depends': ['dep'], 'data': ['init.sql', 'data/kept.xml']}";

    const SHOP: &str = "from odoo import http\n\nclass Shop(http.Controller):\n    @http.route('/a', auth='user')\n    def a(self):\n        pass\n";

    const NESTED: &str = "<odoo><record id=\"a\" model=\"x.a\"><field name=\"line_ids\"><record id=\"b\" model=\"x.b\"/></field></record></odoo>";

    /// A checked `own` over an indexed `dep`, with a file of each kind the scan reads.
    fn modules(dir: &Path) -> Scan {
        write(
            dir,
            &[
                ("addons/dep/__manifest__.py", b"{'version': '14.0.1.0.0'}"),
                (
                    "addons/dep/orm/tag.py",
                    b"from odoo import fields\n\nclass Tag(fields.Char):\n    pass\n",
                ),
                ("addons/dep/controllers/main.py", SHOP.as_bytes()),
                ("addons/dep/data/nested.xml", NESTED.as_bytes()),
                ("addons/off/__manifest__.py", b"{'installable': False}"),
                ("own/__manifest__.py", MANIFEST.as_bytes()),
                (
                    "own/models/a.py",
                    b"from odoo import models\nfrom odoo.addons.dep.orm.tag import Tag\n\nclass A(models.Model):\n    _name = 'x.a'\n    tag = Tag()\n",
                ),
                (
                    "own/controllers/main.py",
                    b"from odoo import http\nfrom odoo.addons.dep.controllers.main import Shop\nfrom odoo.http import request\n\nclass Ext(Shop):\n    @http.route()\n    def a(self):\n        return request.env['x.a'].sudo().search([])\n",
                ),
                (
                    "own/models/b.py",
                    b"from odoo import models\n\nclass B(models.Model):\n    _name = 'x.b'\n",
                ),
                ("own/init.sql", b"CREATE VIEW x_a AS (SELECT 1);\n"),
                ("own/data/kept.xml", NESTED.as_bytes()),
                ("own/data/late.xml", b"<odoo>\xe9</odoo>"),
                ("own/static/src/a.js", b"import { b } from '@own/b';\n// _compute_a \xe9\n"),
                ("own/static/src/a.xml", b"<templates><t t-name=\"own.A\"/></templates>"),
                ("own/static/tests/a.js", b"import { a } from '@own/a';\n"),
                (
                    "own/i18n/own.pot",
                    b"#. module: own\nmsgid \"One\"\nmsgstr \"\"\n",
                ),
                (
                    "own/i18n/fr.po",
                    b"#, fuzzy\nmsgid \"One\"\nmsgstr \"Un\"\n\n#, fuzzy\nmsgid \"Two\"\nmsgstr \"Deux\"\n",
                ),
                ("own/i18n_extra/nl.po", b"msgid \"One\"\nmsgstr \"Een\"\n"),
            ],
        );
        Scan {
            paths: vec![dir.join("own")],
            addons: vec![dir.join("addons")],
            ..Scan::default()
        }
    }

    const ALL: [&str; 18] = [
        "addons/dep/__manifest__.py",
        "addons/dep/controllers/main.py",
        "addons/dep/data/nested.xml",
        "addons/dep/orm/tag.py",
        "addons/off/__manifest__.py",
        "own/__manifest__.py",
        "own/controllers/main.py",
        "own/data/kept.xml",
        "own/data/late.xml",
        "own/i18n/fr.po",
        "own/i18n/own.pot",
        "own/i18n_extra/nl.po",
        "own/init.sql",
        "own/models/a.py",
        "own/models/b.py",
        "own/static/src/a.js",
        "own/static/src/a.xml",
        "own/static/tests/a.js",
    ];

    /// The modules of `modules` in a cache that holds them, each of whose edits `parses` judges.
    struct Edited {
        dir: PathBuf,
        cache: Cache,
        scan: Scan,
    }

    impl Edited {
        fn new(name: &str) -> Self {
            let dir = scratch(name);
            let (cache, scan) = (cache(&dir), modules(&dir));
            assert_eq!(scan.parsed(&cache, &dir), ALL);
            let edited = Self { dir, cache, scan };
            edited.parses(&[]);
            edited
        }

        /// The files the scan parses, then none once it ran.
        fn parses(&self, files: &[&str]) {
            assert_eq!(self.scan.parsed(&self.cache, &self.dir), files);
            assert_eq!(self.scan.parsed(&self.cache, &self.dir), [""; 0]);
        }

        fn write(&self, rel: &str, text: &str) {
            write(&self.dir, &[(rel, text.as_bytes())]);
        }

        fn rename(&self, from: &str, to: &str) {
            let to = self.dir.join(to);
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::rename(self.dir.join(from), to).unwrap();
        }
    }

    impl Drop for Edited {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn an_edited_manifest_rereads_the_data_files_it_adds_or_drops() {
        let edited = Edited::new("data");
        let both = MANIFEST.replace("'data/kept.xml'", "'data/kept.xml', 'data/late.xml'");
        edited.write("own/__manifest__.py", &both);
        edited.parses(&["own/__manifest__.py", "own/data/late.xml"]);
        edited.write("own/__manifest__.py", MANIFEST);
        edited.parses(&["own/__manifest__.py", "own/data/late.xml"]);
    }

    #[test]
    fn a_file_at_another_path_is_read_again() {
        let edited = Edited::new("renamed");
        edited.rename("own/models/a.py", "own/migrations/18.0.1.0.0/pre-a.py");
        edited.rename("own/models/b.py", "own/models/c.py");
        edited.rename("own/static/src/a.js", "own/static/src/tests/a.js");
        edited.parses(&[
            "own/migrations/18.0.1.0.0/pre-a.py",
            "own/models/c.py",
            "own/static/src/tests/a.js",
        ]);
    }

    /// `a.py` defines no route, but every file read again is handed the routes of the scan.
    #[test]
    fn an_edited_controller_rereads_the_files_read_with_the_routes() {
        let edited = Edited::new("routes");
        edited.write("addons/dep/controllers/main.py", &SHOP.replace("'user'", "'public'"));
        edited.parses(&[
            "addons/dep/controllers/main.py",
            "own/controllers/main.py",
            "own/models/a.py",
        ]);
    }

    #[test]
    fn an_edited_field_class_rereads_the_files_that_call_it() {
        let edited = Edited::new("fields");
        edited.write(
            "addons/dep/orm/tag.py",
            "from odoo import fields\n\nclass Tag(fields.Text):\n    pass\n",
        );
        edited.parses(&["addons/dep/orm/tag.py", "own/models/a.py"]);
    }

    #[test]
    fn an_edited_template_rereads_the_catalogs_beside_it_alone() {
        let edited = Edited::new("pot");
        edited.write("own/i18n/own.pot", "msgid \"Two\"\nmsgstr \"\"\n");
        edited.parses(&["own/i18n/fr.po", "own/i18n/own.pot"]);
        edited.write("own/i18n/fr.po", "#, fuzzy\nmsgid \"Two\"\nmsgstr \"Deux\"\n");
        edited.parses(&["own/i18n/fr.po", "own/i18n/own.pot"]);
        edited.write("own/i18n_extra/own.pot", "msgid \"Two\"\nmsgstr \"\"\n");
        edited.parses(&["own/i18n_extra/nl.po", "own/i18n_extra/own.pot"]);
        std::fs::remove_file(edited.dir.join("own/i18n/own.pot")).unwrap();
        edited.parses(&["own/i18n/fr.po"]);
    }

    /// The data files of an indexed module are read for the newest series of the checked ones, so each
    /// such series has packs of the indexed modules that outlast a scan for another.
    #[test]
    fn another_series_of_a_checked_module_rereads_what_turns_on_it() {
        let edited = Edited::new("series");
        let own = [
            "own/__manifest__.py",
            "own/controllers/main.py",
            "own/data/kept.xml",
            "own/data/late.xml",
            "own/models/a.py",
            "own/models/b.py",
        ];
        edited.write("own/__manifest__.py", &MANIFEST.replace("18.0", "14.0"));
        edited.parses(&[&ALL[..5], &own].concat());
        edited.write("own/__manifest__.py", MANIFEST);
        edited.parses(&own);
    }

    /// The packs the scan takes from are marked before it sweeps, however old they are.
    #[test]
    fn a_scan_sweeps_what_no_run_uses() {
        let edited = Edited::new("swept");
        let facts = edited.cache.root.join("facts");
        let used = names(&facts);
        let name = |c: char| format!("{}.pack", c.to_string().repeat(64));
        let aged = [
            (name('a'), UNUSED + DAY),
            (name('b'), UNUSED - DAY),
            ("notes.pack".to_owned(), 2 * UNUSED),
        ];
        for (file, by) in &aged {
            std::fs::write(facts.join(file), "x").unwrap();
            age(&facts.join(file), *by);
        }
        used.iter().for_each(|file| age(&facts.join(file), 2 * UNUSED));
        edited.parses(&[]);
        let mut left = used;
        left.extend([name('b'), "notes.pack".to_owned()]);
        left.sort();
        assert_eq!(names(&facts), left);
    }

    /// `__openerp__.py` is plain Python, which Odoo refuses, until it is the manifest, which 10.0 reads
    /// in any encoding.
    #[test]
    fn a_python_file_that_becomes_the_manifest_is_read_again() {
        let edited = Edited::new("openerp");
        edited.write("own/__manifest__.py", "{'version': '10.0.1.0.0'}");
        write(
            &edited.dir,
            &[("own/__openerp__.py", b"{'version': '10.0.1.0.0', 'name': '\xe9'}")],
        );
        edited.scan.parsed(&edited.cache, &edited.dir);
        edited.parses(&[]);
        std::fs::remove_file(edited.dir.join("own/__manifest__.py")).unwrap();
        edited.parses(&["own/__openerp__.py"]);
    }

    #[test]
    fn a_refused_manifest_is_parsed_by_each_scan() {
        let edited = Edited::new("refused");
        edited.write("own/__manifest__.py", "{'name': ");
        for _ in 0..2 {
            let parsed = edited.scan.parsed(&edited.cache, &edited.dir);
            assert!(parsed.contains(&"own/__manifest__.py".to_owned()), "{parsed:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_file_the_scan_cannot_open_is_not_kept() {
        use std::os::unix::fs::PermissionsExt;
        let edited = Edited::new("unread");
        let path = edited.dir.join("own/models/a.py");
        let set = |mode| std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        set(0o000);
        // Root reads it all the same.
        if std::fs::read(&path).is_err() {
            edited.write("own/init.sql", "CREATE VIEW x_b AS (SELECT 1);\n");
            edited.parses(&["own/init.sql"]);
            set(0o600);
            edited.parses(&["own/models/a.py"]);
        }
    }

    /// Scans of one tree that write the same packs at once.
    #[test]
    fn parallel_scans_load_what_a_lone_one_does() {
        let dir = scratch("scans");
        let (cache, scan) = (cache(&dir), modules(&dir));
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..5 {
                        scan.parsed(&cache, &dir);
                    }
                });
            }
        });
        assert_eq!(scan.parsed(&cache, &dir), [""; 0]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
