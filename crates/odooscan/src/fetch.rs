//! The Odoo core of a target series, fetched from odoo/odoo with git when the scan is given none.
//!
//! `core/` of the cache holds `<commit>`, a sparse checkout of the modules and `odoo/release.py`, and
//! `heads/<branch>`, the commit last fetched for the branch and the one before it. Each run
//! resolves the branch head, so a moved branch is fetched again. The commit before stays for one
//! more update, since a run that resolved it earlier may still be reading it.

use std::io::{ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use odooscan_core::cache::{is_stale, temporary};
use odooscan_core::series::Series;

const DEFAULT_REMOTE: &str = "https://github.com/odoo/odoo";

/// The modules `make oracle-fetch` checks out, without the assets it adds for OD513, which checks
/// only the checked modules' own, plus the file that names the checkout's series.
const SPARSE: &[&str] = &[
    "/addons/",
    "/odoo/addons/",
    "!**/i18n/",
    "!**/i18n_extra/",
    "!**/static/**",
    "**/static/src/**/*.js",
    "**/static/src/**/*.xml",
    "!**/tests/",
    "**/static/tests/**/*.js",
    "/odoo/release.py",
];

/// The variables `git rev-parse --local-env-vars` lists. A git hook exports some of them, and they
/// override `-C`, so left set they would make every step act on the caller's repository.
const LOCAL_ENV: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// An HTTP transfer below 1 kB/s for 30 s is given up, so that a network dropping packets falls
/// back to the cached core rather than hanging the scan.
const STALL: &[&str] = &["-c", "http.lowSpeedLimit=1000", "-c", "http.lowSpeedTime=30"];

/// BatchMode fails on a passphrase or host key prompt that nobody may see. A host that does not
/// answer is given up after 30 s, and a connection silent for about 45 s is dropped, so that a
/// stalled ssh transfer ends as a stalled HTTP one does.
const SSH: &str = "ssh -o BatchMode=yes -o ConnectTimeout=30 -o ServerAliveInterval=15 -o ServerAliveCountMax=2";

/// How long a step may run before it is killed. The settings above bound a stalled transfer, not
/// every wait: curl gives a connection 300 s, and a proxy may hold one open for good.
const ANSWER: Duration = Duration::from_secs(60);

/// The deadline of the fetch and the checkout, which download the core and so may run long on a
/// slow but live connection.
const TRANSFER: Duration = Duration::from_secs(30 * 60);

const POLL: Duration = Duration::from_millis(10);

/// How long the pipes of a step that exited are still read: a helper it started may hold them open
/// for as long as it runs.
const LINGER: Duration = Duration::from_secs(2);

/// How long a temporary or unrecorded entry stays in the cache: far longer than the deadlines let a
/// fetch run, so that a sweep never takes one from under a concurrent run.
const STALE: Duration = Duration::from_secs(24 * 60 * 60);

/// The odooscan cache directory, absolute, none without a home directory or a variable naming one.
pub fn cache_root() -> Option<PathBuf> {
    let root = cache_root_from(|n| std::env::var(n).ok(), std::env::home_dir())?;
    Some(std::path::absolute(&root).unwrap_or(root))
}

/// The odooscan cache directory, from the environment `var` reads and the home directory.
fn cache_root_from(var: impl Fn(&str) -> Option<String>, home: Option<PathBuf>) -> Option<PathBuf> {
    let set = |name: &str| var(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(dir) = set("ODOOSCAN_CACHE_DIR") {
        return Some(dir);
    }
    // The XDG specification has a relative value ignored.
    if let Some(dir) = set("XDG_CACHE_HOME").filter(|d| d.is_absolute()) {
        return Some(dir.join("odooscan"));
    }
    if cfg!(windows)
        && let Some(dir) = set("LOCALAPPDATA")
    {
        return Some(dir.join("odooscan"));
    }
    home.map(|h| h.join(".cache/odooscan"))
}

/// The remote `ODOOSCAN_ODOO_REMOTE` names, or why it cannot be one. A path is made absolute,
/// since `ls-remote` and `fetch` run in different directories.
fn remote_from(var: Option<String>) -> Result<String, String> {
    let Some(remote) = var.filter(|v| !v.is_empty()) else {
        return Ok(DEFAULT_REMOTE.to_owned());
    };
    if remote.starts_with('-') {
        return Err("ODOOSCAN_ODOO_REMOTE starts with '-'".to_owned());
    }
    let path = Path::new(&remote);
    Ok(match std::path::absolute(path) {
        Ok(absolute) if path.exists() => absolute.display().to_string(),
        _ => remote,
    })
}

/// The core checkout of `series`, fetched unless the cache holds the branch head. Offline, the
/// commit last fetched for the branch stands in for the head.
pub fn core(series: Series) -> Result<PathBuf, String> {
    #[cfg(unix)]
    if let Some(exe) = running_exe() {
        let _ = GUARD_EXE.set(exe);
    }
    let var = std::env::var("ODOOSCAN_ODOO_REMOTE").ok();
    let branch = series.branch();
    let series = series.name();
    let fail = |remote: &str, why: &str| {
        format!(
            "could not fetch the {series} core of {remote} ({why}); pass --addons-path with an Odoo checkout of {series}"
        )
    };
    let remote = remote_from(var.clone()).map_err(|why| fail(var.as_deref().unwrap_or_default(), &why))?;
    let root = cache_root().ok_or_else(|| fail(&remote, "no cache directory; set ODOOSCAN_CACHE_DIR"))?;
    let cache = Cache {
        core: root.join("core"),
        branch,
        series: &series,
        remote: &remote,
    };
    let recorded = cache.recorded();
    let failure = match cache.update(recorded.as_deref()) {
        Ok(dir) => return Ok(dir),
        Err(failure) => failure,
    };
    match recorded.filter(|sha| cache.core.join(sha).is_dir()) {
        Some(sha) => {
            eprintln!(
                "notice: {}; using the cached {series} core at {}",
                failure.cause(&remote),
                &sha[..12]
            );
            Ok(cache.core.join(sha))
        }
        None => Err(fail(&remote, failure.why())),
    }
}

/// Why the cache does not hold the branch head: the remote did not answer, or anything else.
#[derive(Debug)]
enum Failure {
    Unreachable(String),
    Other(String),
}

impl Failure {
    fn why(&self) -> &str {
        match self {
            Self::Unreachable(why) | Self::Other(why) => why,
        }
    }

    fn cause(&self, remote: &str) -> String {
        match self {
            Self::Unreachable(why) => format!("could not reach {remote} ({why})"),
            Self::Other(why) => why.clone(),
        }
    }

    fn io(path: &Path) -> impl Fn(std::io::Error) -> Self {
        move |e| Self::Other(format!("{}: {e}", path.display()))
    }
}

struct Cache<'a> {
    core: PathBuf,
    branch: String,
    series: &'a str,
    remote: &'a str,
}

impl Cache<'_> {
    fn heads(&self) -> PathBuf {
        self.core.join("heads")
    }

    fn head_file(&self) -> PathBuf {
        self.heads().join(&self.branch)
    }

    fn recorded(&self) -> Option<String> {
        commits_in(&self.head_file()).into_iter().next()
    }

    /// The checkout of the branch head, fetched when missing, then recorded as the branch's.
    fn update(&self, recorded: Option<&str>) -> Result<PathBuf, Failure> {
        std::fs::create_dir_all(&self.core).map_err(Failure::io(&self.core))?;
        let sha = self.head()?;
        let dir = self.core.join(&sha);
        if dir.is_dir() {
            // Until `record` names it, a concurrent sweep spares the directory only for being new.
            touch(&dir);
        } else {
            self.fetch(&sha)?;
        }
        if recorded != Some(sha.as_str()) {
            let dropped = commits_in(&self.head_file()).into_iter().nth(1);
            self.record(&sha, recorded)?;
            if let Some(old) = dropped.filter(|old| *old != sha && !self.named().contains(old)) {
                let _ = std::fs::remove_dir_all(self.core.join(old));
            }
        }
        self.sweep(&sha, SystemTime::now());
        Ok(dir)
    }

    fn head(&self) -> Result<String, Failure> {
        let refname = format!("refs/heads/{}", self.branch);
        let out = git(&self.core, &["ls-remote", "--", self.remote, &refname])?;
        let sha = out.split_whitespace().next().unwrap_or_default();
        if sha.is_empty() {
            return Err(Failure::Other(format!("{} has no branch {}", self.remote, self.branch)));
        }
        // The commit names a directory, so nothing but a hash may come from the remote.
        is_commit(sha)
            .then(|| sha.to_owned())
            .ok_or_else(|| Failure::Other(format!("unexpected ls-remote output '{sha}'")))
    }

    /// Fetches `sha` beside its directory and moves it in once complete, so that an interrupted or
    /// concurrent run never leaves a partial checkout under the commit's name.
    fn fetch(&self, sha: &str) -> Result<(), Failure> {
        let dir = self.core.join(sha);
        eprintln!(
            "notice: fetching the {} core of {} at {} into {}",
            self.series,
            self.remote,
            &sha[..12],
            dir.display()
        );
        let partial = claim(&self.core, (0..8).map(|_| temporary("")))?;
        let fetched = checkout(&partial, self.remote, sha);
        let moved = fetched.and_then(|()| std::fs::rename(&partial, &dir).map_err(Failure::io(&dir)));
        if moved.is_err() {
            let _ = std::fs::remove_dir_all(&partial);
        }
        match moved {
            Err(_) if dir.is_dir() => Ok(()),
            other => other,
        }
    }

    /// Writes the branch's commit and the one before it through a rename, so a reader never sees
    /// half of the file.
    fn record(&self, sha: &str, previous: Option<&str>) -> Result<(), Failure> {
        let file = self.head_file();
        let partial = self.heads().join(temporary(&format!("{}-", self.branch)));
        let text = previous.map_or_else(|| format!("{sha}\n"), |old| format!("{sha}\n{old}\n"));
        std::fs::create_dir_all(self.heads())
            .and_then(|()| std::fs::File::create_new(&partial))
            .and_then(|mut f| f.write_all(text.as_bytes()))
            .and_then(|()| std::fs::rename(&partial, &file))
            .map_err(Failure::io(&file))
    }

    /// Every commit a branch record names. A record still being written is left out: the run
    /// writing it fetched or touched the commit's directory, which the sweep spares while new.
    fn named(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.heads()) else {
            return vec![];
        };
        entries
            .flatten()
            .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
            .flat_map(|e| commits_in(&e.path()))
            .collect()
    }

    /// Removes what an interrupted run or a failed removal left behind: temporary directories and
    /// records, and commit directories that no branch records and that this run did not resolve.
    /// Only those untouched for a day go, which no live run, of whatever process id, reaches.
    fn sweep(&self, resolved: &str, now: SystemTime) {
        let named = self.named();
        let unrecorded = |name: &str| is_commit(name) && name != resolved && !named.iter().any(|n| n == name);
        remove_stale(&self.core, now, |name| name.starts_with('.') || unrecorded(name));
        remove_stale(&self.heads(), now, |name| name.starts_with('.'));
    }
}

fn remove_stale(dir: &Path, now: SystemTime, doomed: impl Fn(&str) -> bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !doomed(&entry.file_name().to_string_lossy()) || !is_stale(&entry, now, STALE) {
            continue;
        }
        let _ = if entry.file_type().is_ok_and(|t| t.is_dir()) {
            std::fs::remove_dir_all(entry.path())
        } else {
            std::fs::remove_file(entry.path())
        };
    }
}

fn commits_in(file: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(file).unwrap_or_default();
    text.lines()
        .map(str::trim)
        .filter(|l| is_commit(l))
        .map(str::to_owned)
        .collect()
}

/// Moves the modification time of `dir` by adding and removing an entry, which works on every
/// platform: setting it directly needs a handle Windows gives a directory only on request.
fn touch(dir: &Path) {
    let mark = dir.join(temporary(""));
    let _ = std::fs::File::create_new(&mark).and_then(|_| std::fs::remove_file(&mark));
}

/// The first of `names` that `create_dir` makes in `core`, so that no two runs share one.
fn claim(core: &Path, names: impl IntoIterator<Item = String>) -> Result<PathBuf, Failure> {
    let mut taken = Failure::Other(format!("no temporary directory in {}", core.display()));
    for name in names {
        let dir = core.join(name);
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => taken = Failure::io(&dir)(e),
            Err(e) => return Err(Failure::io(&dir)(e)),
        }
    }
    Err(taken)
}

/// Checks out the resolved commit rather than `FETCH_HEAD`, and makes sure of it, so that the tree
/// matches the directory name it moves to. The sparse patterns are written to the file
/// `sparse-checkout set --no-cone` would write, since that flag needs Git 2.35.
fn checkout(dir: &Path, remote: &str, sha: &str) -> Result<(), Failure> {
    let info = dir.join(".git/info");
    // No template, so the repository has no hooks of its own; `command` points `core.hooksPath` there.
    git(dir, &["init", "-q", "--template="])?;
    git(
        dir,
        &["fetch", "-q", "--depth", "1", "--filter=blob:none", "--", remote, sha],
    )?;
    git(dir, &["config", "core.sparseCheckout", "true"])?;
    let patterns = info.join("sparse-checkout");
    std::fs::create_dir_all(&info)
        .and_then(|()| std::fs::write(&patterns, SPARSE.join("\n") + "\n"))
        .map_err(Failure::io(&patterns))?;
    git(dir, &["checkout", "-q", sha])?;
    let head = git(dir, &["rev-parse", "HEAD"])?;
    if head.trim() != sha {
        return Err(Failure::Other(format!(
            "{} holds {} rather than {sha}",
            dir.display(),
            head.trim()
        )));
    }
    Ok(())
}

/// The standard output of git run in `dir`, or the error its standard error gives.
fn git(dir: &Path, args: &[&str]) -> Result<String, Failure> {
    let step = args[0];
    let limit = if matches!(step, "fetch" | "checkout") {
        TRANSFER
    } else {
        ANSWER
    };
    let out = output_within(command(dir).args(args), limit)
        .map_err(|e| Failure::Other(format!("git could not run ({e})")))?
        .ok_or_else(|| failed(step, format!("ran for over {} s", limit.as_secs())))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    Err(failed(step, error_of(&out)))
}

/// Why git `step` failed. Only `ls-remote` writes nothing, so only its failure is the remote's: a
/// fetch or a checkout also fails on a full disk or a lock, and git translates the messages that
/// would tell them apart.
fn failed(step: &str, why: String) -> Failure {
    let why = format!("git {step} failed: {why}");
    match step {
        "ls-remote" => Failure::Unreachable(why),
        _ => Failure::Other(why),
    }
}

/// The first fatal line of standard error says why; the last is often advice such as "and the
/// repository exists.".
pub fn error_of(out: &Output) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr);
    let fatal = stderr.lines().find_map(|l| l.strip_prefix("fatal: "));
    let why = fatal.or_else(|| stderr.lines().rev().map(str::trim).find(|l| !l.is_empty()));
    why.map_or_else(|| format!("exited with {}", out.status), str::to_owned)
}

/// The output of `command`, or `None` once it has run longer than `limit` and is killed with every
/// process still running under it. The pipes are read on threads, so that a full one never blocks
/// the child, and for at most `LINGER` after it exits, since a helper it started may hold them open
/// past it.
fn output_within(command: &mut Command, limit: Duration) -> std::io::Result<Option<Output>> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // A SIGTERM before the guard is spawned leaves the step unguarded and running; once spawned,
    // the guard finds the step a sibling however late oscn ends.
    #[cfg(unix)]
    let guard = Guard::watch(child.id());
    let pipes = [drain(child.stdout.take()), drain(child.stderr.take())];
    let waited = wait_within(&mut child, limit);
    #[cfg(unix)]
    drop(guard);
    let Some(status) = waited? else {
        return Ok(None);
    };
    let closed = Instant::now() + LINGER;
    while pipes.iter().any(|(reader, _)| !reader.is_finished()) && Instant::now() < closed {
        std::thread::sleep(POLL);
    }
    let [stdout, stderr] = pipes.map(|(_, bytes)| std::mem::take(&mut *lock(&bytes)));
    Ok(Some(Output { status, stdout, stderr }))
}

fn wait_within(child: &mut Child, limit: Duration) -> std::io::Result<Option<ExitStatus>> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if start.elapsed() > limit {
            kill_tree(child.id());
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        std::thread::sleep(POLL);
    }
}

/// The executable a guard runs, set by `core` alone: a unit test's executable is the test harness,
/// which knows no `fetch-guard`.
#[cfg(unix)]
static GUARD_EXE: OnceLock<PathBuf> = OnceLock::new();

/// The image oscn runs from. An upgrade replacing the binary while oscn runs leaves its path naming
/// a deleted file or another build; on Linux the `/proc` link still reaches the running image.
#[cfg(target_os = "linux")]
pub fn running_exe() -> Option<PathBuf> {
    Some(PathBuf::from("/proc/self/exe"))
}

#[cfg(not(target_os = "linux"))]
pub fn running_exe() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

/// How long a guard told that its step ended may take to exit: one that ignores the byte, such as
/// another build at the path, is killed rather than holding oscn.
#[cfg(unix)]
const RELEASE: Duration = Duration::from_secs(5);

/// `oscn fetch-guard <step>`, which kills the step's tree when oscn ends during it. The kernel
/// closes the guard's stdin however oscn ends, SIGKILL included, which no signal handler sees, and
/// std has no handler without `unsafe`.
#[cfg(unix)]
struct Guard(Child);

#[cfg(unix)]
impl Guard {
    fn watch(step: u32) -> Option<Self> {
        let mut command = Command::new(GUARD_EXE.get()?);
        // `/proc/self/exe` would otherwise stand as the name `ps` shows and `pgrep -f` matches.
        if let Some(name) = std::env::args_os().next() {
            command.arg0(name);
        }
        command
            .arg("fetch-guard")
            .arg(step.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()
            .map(Self)
    }
}

#[cfg(unix)]
impl Drop for Guard {
    /// The byte tells the guard that oscn saw the step end. oscn waits for the guard to exit,
    /// killing it after `RELEASE`, so that no guard outlives its step.
    fn drop(&mut self) {
        if let Some(mut stdin) = self.0.stdin.take() {
            let _ = stdin.write_all(b"x");
        }
        let _ = wait_within(&mut self.0, RELEASE);
    }
}

/// The `fetch-guard` subcommand: kills the tree of `step` once stdin closes without a byte. It acts
/// only on a sibling, so that a pid typed by hand is killed only when it names a process of the
/// guard's own parent. oscn ending during the scan reparents guard and step at once, so the step's
/// parent may match the guard's parent as read before the scan or as read after it. On Linux, the
/// step is held before the scan, so that a process given its id in between is never taken for it.
#[cfg(unix)]
pub fn guard(step: u32) -> std::process::ExitCode {
    // Run as `/proc/self/exe`, the guard is named `exe` in `pgrep` and `top`, whatever argv[0] says.
    #[cfg(target_os = "linux")]
    if let Some(name) = std::env::args_os()
        .next()
        .as_deref()
        .map(Path::new)
        .and_then(Path::file_name)
    {
        let _ = std::fs::write("/proc/self/comm", name.as_encoded_bytes());
    }
    let held = Held::open(step);
    let before = std::os::unix::process::parent_id();
    let all = processes();
    let after = std::os::unix::process::parent_id();
    let sibling = all
        .iter()
        .any(|&(pid, parent)| pid == step && (parent == before || parent == after));
    if sibling && held.orphaned(std::io::stdin().lock()) {
        kill_tree(step);
    }
    std::process::ExitCode::SUCCESS
}

/// On Linux, the step's `/proc/<pid>/stat`, open. The open file stays tied to the process: it fails
/// with ESRCH once the process is reaped, whoever has the id by then, and neither `exec` nor a new
/// parent changes that. Comparing parents again could not tell the step from a process that init
/// has adopted, as init adopts both. Elsewhere it is always an error: no file stays tied to a
/// process, and `ps` gives its start time only to the second.
#[cfg(unix)]
struct Held(std::io::Result<std::fs::File>);

#[cfg(unix)]
impl Held {
    fn open(step: u32) -> Self {
        Self(if cfg!(target_os = "linux") {
            std::fs::File::open(format!("/proc/{step}/stat"))
        } else {
            Err(ErrorKind::Unsupported.into())
        })
    }

    /// An error that does not say the step is gone, such as ENFILE, leaves the decision to the scan.
    /// A step that has exited counts as ended before oscn reaps it: its children already have
    /// another parent, so a kill would find nothing under it, and its id is free once init reaps it.
    /// A process whose first thread ended before the others reads the same, but no git step does that.
    fn runs(&self) -> bool {
        use std::os::unix::fs::FileExt;
        const ESRCH: i32 = 3;
        let gone = |e: &std::io::Error| e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(ESRCH);
        // Room for the id and the command name, which the state follows.
        let mut start = [0; 128];
        match self.0.as_ref().map(|stat| stat.read_at(&mut start, 0)) {
            Ok(Ok(len)) => !exited(&String::from_utf8_lossy(&start[..len])),
            Ok(Err(e)) => !gone(&e),
            Err(e) => !gone(e),
        }
    }

    /// Whether `input` closed without a byte while the step still runs. The step is checked last,
    /// since it may end during the wait. Another process can still take the step's id in two
    /// instants: before the guard opens the stat, when oscn is already dead, and between the check
    /// and the kill. Closing the second takes a signal sent through a pidfd, unstable in Rust
    /// 1.100.1 (`linux_pidfd`).
    fn orphaned(&self, input: impl Read) -> bool {
        abandoned(input) && self.runs()
    }
}

/// Whether the state in a `/proc/<pid>/stat` is that of a process that ended, reaped or not. It
/// follows the last `)`, as `parent_in` says.
#[cfg(unix)]
fn exited(stat: &str) -> bool {
    stat.rsplit_once(") ")
        .is_some_and(|(_, fields)| fields.starts_with(['Z', 'X']))
}

/// Whether `input` closed before giving a byte. A read error is not taken for oscn's end, since a
/// kill on a doubt could hit a step that oscn is still reading.
#[cfg(unix)]
fn abandoned(mut input: impl Read) -> bool {
    let mut byte = [0];
    loop {
        match input.read(&mut byte) {
            Ok(0) => return true,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Ok(_) | Err(_) => return false,
        }
    }
}

type Sink = Arc<Mutex<Vec<u8>>>;

/// The bytes read so far stay with the caller, who may stop waiting before the pipe closes.
fn drain(pipe: Option<impl Read + Send + 'static>) -> (JoinHandle<()>, Sink) {
    let sink = Sink::default();
    let bytes = Arc::clone(&sink);
    let reader = std::thread::spawn(move || {
        let Some(mut pipe) = pipe else {
            return;
        };
        let mut chunk = [0; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => lock(&bytes).extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });
    (reader, sink)
}

fn lock(sink: &Sink) -> std::sync::MutexGuard<'_, Vec<u8>> {
    sink.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Stops `root`, then round by round the processes the stopped ones started, so that none forks
/// past the kill. A stopped parent reaps no child, so an id found stays its process's until the
/// kill.
#[cfg(unix)]
fn kill_tree(root: u32) {
    let tree = leaves_first(root, |new| {
        signal("STOP", new);
        processes()
    });
    signal("KILL", &tree);
}

/// `root` and the processes under it, each before its ancestors: a dead parent's exited children
/// are reaped by init, and their ids could be reused before their own kill. `stop` stops the ids
/// of a round and returns every process id with its parent's. The rounds end when none is new, or
/// after 8 against a tree that keeps growing.
#[cfg(unix)]
fn leaves_first(root: u32, mut stop: impl FnMut(&[u32]) -> Vec<(u32, u32)>) -> Vec<u32> {
    let mut tree = vec![root];
    let mut new = tree.clone();
    for _ in 0..8 {
        new = stop(&new)
            .into_iter()
            .filter(|(pid, parent)| tree.contains(parent) && !tree.contains(pid))
            .map(|(pid, _)| pid)
            .collect();
        if new.is_empty() {
            break;
        }
        tree.extend(&new);
    }
    tree.reverse();
    tree
}

/// Sends `name` through the shell's `kill`, since a slim image may have no `kill` program.
#[cfg(unix)]
fn signal(name: &str, pids: &[u32]) {
    let _ = Command::new("sh")
        .arg("-c")
        .arg(format!("kill -s {name} -- \"$@\""))
        .arg("sh")
        .args(pids.iter().map(u32::to_string))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Every process id with its parent's.
#[cfg(target_os = "linux")]
fn processes() -> Vec<(u32, u32)> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return vec![];
    };
    entries
        .flatten()
        .filter_map(|e| {
            let pid = e.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(e.path().join("stat")).ok()?;
            Some((pid, parent_in(&stat)?))
        })
        .collect()
}

/// The parent id in a `/proc/<pid>/stat`. The command name before it is in parentheses and may
/// hold any character, so the fields count from the last `)`.
#[cfg(target_os = "linux")]
fn parent_in(stat: &str) -> Option<u32> {
    let (_, fields) = stat.rsplit_once(')')?;
    fields.split_whitespace().nth(1)?.parse().ok()
}

/// Every process id with its parent's.
#[cfg(all(unix, not(target_os = "linux")))]
fn processes() -> Vec<(u32, u32)> {
    let out = Command::new("ps")
        .args(["-A", "-o", "pid=", "-o", "ppid="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let text = out.map_or_else(|_| String::new(), |o| String::from_utf8_lossy(&o.stdout).into_owned());
    text.lines()
        .filter_map(|l| {
            let mut ids = l.split_whitespace().map(str::parse);
            Some((ids.next()?.ok()?, ids.next()?.ok()?))
        })
        .collect()
}

#[cfg(windows)]
fn kill_tree(root: u32) {
    let _ = Command::new("taskkill")
        .args(["/T", "/F", "/PID"])
        .arg(root.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Git in `dir` alone: no repository above it, none the caller's environment names, and none of
/// the user's hooks, the fsmonitor one included, which `core.hooksPath` does not cover. That one
/// is emptied rather than set to `false`, which Git 2.35.1 and earlier run as a hook program. A
/// remote that asks for credentials fails rather than waiting on a prompt nobody may see: the
/// askpass is emptied, which also overrides `core.askPass` and `SSH_ASKPASS` for git's own prompt,
/// while a credential helper still answers. An ssh command the user chose may still prompt.
fn command(dir: &Path) -> Command {
    let mut command = isolated(dir);
    if !ssh_chosen(dir) {
        command.env("GIT_SSH_COMMAND", SSH);
    }
    let hooks = dir.join(".git/hooks");
    command
        .args(STALL)
        .args(["-c", "core.fsmonitor="])
        .arg("-c")
        .arg(format!("core.hooksPath={}", hooks.display()));
    command
}

fn isolated(dir: &Path) -> Command {
    let mut command = Command::new("git");
    for var in LOCAL_ENV {
        command.env_remove(var);
    }
    if let Some(parent) = dir.parent() {
        command.env("GIT_CEILING_DIRECTORIES", parent);
    }
    // An unset GIT_ASKPASS falls back to core.askPass and SSH_ASKPASS; an empty one stops the chain.
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .arg("-C")
        .arg(dir);
    command
}

/// Whether the user chose how git runs ssh, a choice the batch options must not replace.
fn ssh_chosen(dir: &Path) -> bool {
    static CHOSEN: OnceLock<bool> = OnceLock::new();
    *CHOSEN.get_or_init(|| {
        let config = || isolated(dir).args(["config", "--get", "core.sshCommand"]).output();
        ["GIT_SSH_COMMAND", "GIT_SSH"]
            .iter()
            .any(|v| std::env::var_os(v).is_some())
            || config().is_ok_and(|out| out.status.success())
    })
}

fn is_commit(text: &str) -> bool {
    text.len() >= 40 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cache_root_follows_the_environment() {
        let home = Some(PathBuf::from("/home/u"));
        let root = |vars: &[(&str, &str)]| {
            let vars: Vec<(String, String)> = vars.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
            cache_root_from(
                |n| vars.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone()),
                home.clone(),
            )
        };
        let own = [("ODOOSCAN_CACHE_DIR", "c"), ("XDG_CACHE_HOME", "/x")];
        assert_eq!(root(&own), Some(PathBuf::from("c")));
        assert_eq!(root(&[("XDG_CACHE_HOME", "/x")]), Some(PathBuf::from("/x/odooscan")));
        let fallback = PathBuf::from("/home/u/.cache/odooscan");
        assert_eq!(
            root(&[("XDG_CACHE_HOME", "x"), ("ODOOSCAN_CACHE_DIR", "")]),
            Some(fallback.clone())
        );
        let local = if cfg!(windows) {
            PathBuf::from("L/odooscan")
        } else {
            fallback
        };
        assert_eq!(root(&[("LOCALAPPDATA", "L")]), Some(local));
        assert_eq!(cache_root_from(|_| None, None), None);
    }

    #[test]
    fn a_remote_is_a_url_or_an_absolute_path() {
        let default = Ok(DEFAULT_REMOTE.to_owned());
        assert_eq!(remote_from(None), default);
        assert_eq!(remote_from(Some(String::new())), default);
        let url = "https://example.com/odoo";
        assert_eq!(remote_from(Some(url.to_owned())), Ok(url.to_owned()));
        assert!(remote_from(Some("--upload-pack=touch x".to_owned())).is_err());
        let here = std::path::absolute(".").unwrap().display().to_string();
        assert_eq!(remote_from(Some(".".to_owned())), Ok(here));
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn cache_in(core: &Path) -> Cache<'static> {
        let _ = std::fs::remove_dir_all(core);
        std::fs::create_dir_all(core).unwrap();
        Cache {
            core: core.to_owned(),
            branch: "18.0".to_owned(),
            series: "18.0",
            remote: DEFAULT_REMOTE,
        }
    }

    /// A record left between its write and its rename names a commit, yet keeps it no longer than
    /// any other leftover.
    #[test]
    fn a_sweep_removes_only_stale_leftovers() {
        let core = std::env::temp_dir().join(format!("odooscan-sweep-{}", std::process::id()));
        let commit = |c: char| c.to_string().repeat(40);
        let cache = cache_in(&core);
        for dir in [".1".to_owned(), commit('a'), commit('b'), commit('c'), commit('d')] {
            std::fs::create_dir_all(core.join(dir)).unwrap();
        }
        cache.record(&commit('a'), Some(&commit('b'))).unwrap();
        std::fs::write(core.join("heads/.18.0-1-0"), commit('d')).unwrap();
        cache.sweep(&commit('c'), SystemTime::now());
        assert!(core.join(".1").is_dir() && core.join(commit('d')).is_dir());
        cache.sweep(&commit('c'), SystemTime::now() + 2 * STALE);
        assert_eq!(
            names_in(&core),
            [commit('a'), commit('b'), commit('c'), "heads".to_owned()]
        );
        assert_eq!(names_in(&core.join("heads")), ["18.0"]);
        let _ = std::fs::remove_dir_all(core);
    }

    /// A repository in `root` with one commit holding `odoo/release.py`, and that commit.
    fn remote_in(root: &Path) -> (String, String) {
        let _ = std::fs::remove_dir_all(root);
        let remote = root.join("odoo.git");
        std::fs::create_dir_all(remote.join("odoo")).unwrap();
        std::fs::write(
            remote.join("odoo/release.py"),
            "version_info = (18, 0, 0, FINAL, 0, '')\n",
        )
        .unwrap();
        let user = ["-c", "user.name=odooscan", "-c", "user.email=odooscan@example.com"];
        git(&remote, &["init", "-q", "--template="]).unwrap();
        git(&remote, &["add", "-A"]).unwrap();
        git(
            &remote,
            &[&user[..], &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "core"]].concat(),
        )
        .unwrap();
        let sha = git(&remote, &["rev-parse", "HEAD"]).unwrap().trim().to_owned();
        (remote.display().to_string(), sha)
    }

    /// Another container may run a fetch under the same process id, so its directory is no leftover.
    #[test]
    fn a_fetch_neither_takes_nor_uses_a_foreign_temporary_directory() {
        let root = std::env::temp_dir().join(format!("odooscan-claim-{}", std::process::id()));
        let (remote, sha) = remote_in(&root);
        let core = root.join("core");
        let mut cache = cache_in(&core);
        cache.remote = &remote;
        let foreign = format!(".{}", std::process::id());
        std::fs::create_dir(core.join(&foreign)).unwrap();
        std::fs::write(core.join(&foreign).join("mark"), "foreign").unwrap();
        cache.fetch(&sha).unwrap();
        assert!(core.join(&sha).join("odoo/release.py").is_file());
        assert_eq!(names_in(&core), [foreign.clone(), sha]);
        assert_eq!(names_in(&core.join(&foreign)), ["mark"]);
        let taken = claim(&core, [foreign.clone()]);
        assert!(matches!(taken, Err(Failure::Other(why)) if why.contains(&foreign)));
        let claimed = claim(&core, [foreign.clone(), ".2".to_owned()]).unwrap();
        assert_eq!(claimed, core.join(".2"));
        assert_eq!(
            std::fs::read_to_string(core.join(&foreign).join("mark")).unwrap(),
            "foreign"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn a_step_past_its_deadline_is_killed() {
        let start = Instant::now();
        let out = output_within(Command::new("sleep").arg("5"), Duration::from_millis(100)).unwrap();
        assert!(out.is_none() && start.elapsed() < Duration::from_secs(4));
        let out = output_within(Command::new("git").arg("--version"), ANSWER)
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).starts_with("git version"));
    }

    #[test]
    fn no_step_runs_a_password_prompt() {
        use std::ffi::OsStr;
        let command = isolated(Path::new("core"));
        let envs: Vec<_> = command.get_envs().collect();
        assert!(
            envs.contains(&(OsStr::new("GIT_ASKPASS"), Some(OsStr::new("")))),
            "{envs:?}"
        );
        assert!(
            envs.contains(&(OsStr::new("GIT_TERMINAL_PROMPT"), Some(OsStr::new("0")))),
            "{envs:?}"
        );
    }

    #[test]
    fn a_failed_checkout_is_not_blamed_on_the_remote() {
        let root = std::env::temp_dir().join(format!("odooscan-lock-{}", std::process::id()));
        let (remote, sha) = remote_in(&root);
        let dir = root.join("checkout");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".git/index.lock"), "").unwrap();
        let failure = checkout(&dir, &remote, &sha).unwrap_err();
        let cause = failure.cause(&remote);
        assert!(matches!(failure, Failure::Other(_)), "{cause}");
        assert!(
            cause.starts_with("git checkout failed: ") && !cause.contains("could not reach"),
            "{cause}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_git_failure_names_its_step() {
        let timeout = failed("ls-remote", "ran for over 60 s".into());
        assert!(
            matches!(&timeout, Failure::Unreachable(why) if why == "git ls-remote failed: ran for over 60 s"),
            "{timeout:?}"
        );
        let fetch = failed("fetch", "disk full".into());
        assert!(
            matches!(&fetch, Failure::Other(why) if why.starts_with("git fetch failed: ")),
            "{fetch:?}"
        );
        let root = std::env::temp_dir().join(format!("odooscan-gone-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let gone = root.join("gone.git").display().to_string();
        let failure = git(&root, &["ls-remote", "--", &gone, "refs/heads/18.0"]).unwrap_err();
        assert!(
            matches!(&failure, Failure::Unreachable(why) if why.starts_with("git ls-remote failed: ")),
            "{failure:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Without the tree kill, the subshell outlives its killed parent and writes the mark.
    #[cfg(unix)]
    #[test]
    fn a_step_past_its_deadline_is_killed_with_what_it_started() {
        let mark = std::env::temp_dir().join(format!("odooscan-tree-{}", std::process::id()));
        let _ = std::fs::remove_file(&mark);
        let script = format!("(sleep 1; touch '{}') & wait", mark.display());
        let out = output_within(Command::new("sh").args(["-c", &script]), Duration::from_millis(200)).unwrap();
        assert!(out.is_none());
        std::thread::sleep(Duration::from_millis(1500));
        assert!(!mark.exists());
    }

    /// Ordered parent first, the final kill could reach a reaped child's id after its reuse.
    #[cfg(unix)]
    #[test]
    fn the_final_kill_reaches_each_process_before_its_parent() {
        let table = vec![(100, 1), (101, 100), (102, 100), (103, 101), (104, 103), (200, 1)];
        let mut rounds = vec![];
        let tree = leaves_first(100, |new| {
            rounds.push(new.to_vec());
            table.clone()
        });
        assert_eq!(rounds, [vec![100], vec![101, 102], vec![103], vec![104]]);
        let mut found = tree.clone();
        found.sort_unstable();
        assert_eq!(found, [100, 101, 102, 103, 104]);
        let at = |pid| tree.iter().position(|&p| p == pid).unwrap();
        for &(pid, parent) in &table {
            if tree.contains(&pid) && tree.contains(&parent) {
                assert!(at(pid) < at(parent), "{pid} after its parent {parent} in {tree:?}");
            }
        }
    }

    /// The background sleep must outlast the 5 s bound, so that a missing `LINGER` fails the test.
    #[cfg(unix)]
    #[test]
    fn a_helper_holding_the_pipes_open_delays_the_output_by_at_most_the_linger() {
        let start = Instant::now();
        let out = output_within(Command::new("sh").args(["-c", "sleep 6 & echo done"]), ANSWER)
            .unwrap()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "done\n");
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    /// `sleep` never reads its stdin, as a guard of another build would ignore the byte.
    #[cfg(unix)]
    #[test]
    fn a_guard_ignoring_the_byte_is_killed_after_the_release() {
        let child = Command::new("sleep").arg("30").stdin(Stdio::piped()).spawn().unwrap();
        let pid = child.id().to_string();
        let start = Instant::now();
        drop(Guard(child));
        assert!(start.elapsed() < RELEASE + Duration::from_secs(5));
        let ps = Command::new("ps").args(["-o", "stat=", "-p", &pid]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&ps.stdout).trim(), "", "{pid} not reaped");
    }

    #[cfg(unix)]
    #[test]
    fn only_a_pipe_closed_without_a_byte_is_abandoned() {
        assert!(abandoned(&b""[..]));
        assert!(!abandoned(&b"x"[..]));
    }

    /// A `sleep` killed and reaped when dropped. std does not signal a child it has already reaped.
    #[cfg(target_os = "linux")]
    struct Step(Child);

    #[cfg(target_os = "linux")]
    impl Step {
        fn start() -> Self {
            Self(Command::new("sleep").arg("30").spawn().unwrap())
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for Step {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// The step ends during the guard's wait: the read that meets the closed pipe reaps it first.
    #[cfg(target_os = "linux")]
    impl Read for Step {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            self.0.kill()?;
            self.0.wait()?;
            Ok(0)
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_step_that_outlives_oscn_is_orphaned() {
        let mut step = Step::start();
        let held = Held::open(step.0.id());
        assert!(held.orphaned(&b""[..]));
        assert!(!held.orphaned(&b"x"[..]));
        assert!(!held.orphaned(&mut step));
    }

    /// The step stays a zombie, its id its own, until the test drops it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_step_that_exited_is_not_orphaned_before_it_is_reaped() {
        let mut step = Step::start();
        let held = Held::open(step.0.id());
        step.0.kill().unwrap();
        let start = Instant::now();
        while held.orphaned(&b""[..]) {
            assert!(start.elapsed() < Duration::from_secs(10), "a zombie counts as running");
            std::thread::sleep(POLL);
        }
    }

    /// Linux gives no process the id `u32::MAX`, so nothing can take it while the test runs.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_step_gone_before_the_guard_looks_is_not_orphaned() {
        assert!(!Held::open(u32::MAX).orphaned(&b""[..]));
    }

    /// 3 is ESRCH, 12 ENOMEM and 23 ENFILE. A directory opens and fails every read with EISDIR.
    #[cfg(target_os = "linux")]
    #[test]
    fn only_an_error_that_says_the_step_is_gone_spares_it() {
        let failed = |code| Held(Err(std::io::Error::from_raw_os_error(code)));
        assert!(!failed(3).orphaned(&b""[..]));
        assert!(failed(12).orphaned(&b""[..]));
        assert!(failed(23).orphaned(&b""[..]));
        assert!(Held(std::fs::File::open("/")).orphaned(&b""[..]));
    }

    #[cfg(unix)]
    #[test]
    fn the_state_follows_the_last_parenthesis_of_a_stat() {
        assert!(exited("12 (a) S) Z 7"));
        assert!(exited("12 (a) X 7"));
        assert!(!exited("12 (a) Z) T 7"));
        assert!(!exited(""));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_parent_id_follows_the_last_parenthesis_of_a_stat() {
        assert_eq!(parent_in("12 (a) b) S 7 7 1 0"), Some(7));
        assert_eq!(parent_in("12 a S 7"), None);
    }
}
