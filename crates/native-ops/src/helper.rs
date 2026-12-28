//! What the server asks the Windows helper to do, and the doing of it.
//!
//! One JSON object per line each way, matched by `id`. The handler is portable
//! so the ordinary suite can test it without Windows.
use crate::{GlobFilter, Hunt};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

#[derive(Debug, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    pub op: Op,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    pub result: Result<Reply, Failure>,
}

/// Paths are the helper's own (`C:\...`); the server translates.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Op {
    Read(PathBuf),
    Write {
        path: PathBuf,
        body: String,
    },
    Stat(PathBuf),
    List(PathBuf),
    CreateDirs(PathBuf),
    RemoveFile(PathBuf),
    Rename {
        from: PathBuf,
        to: PathBuf,
    },
    RemoveTree(PathBuf),
    /// Removes a git lock file that was abandoned. See [`Lock`].
    ClearLock(PathBuf),
    /// [`crate::seed::keep`].
    KeepDependencies {
        from: PathBuf,
        to: PathBuf,
        lockfile: PathBuf,
    },
    /// [`crate::seed::copy`].
    CopyDependencies {
        from: PathBuf,
        to: PathBuf,
    },
    Canonical(PathBuf),
    Search(Search),
    Git(Git),
    /// Whether anything listens on a port: it comes back if so. Windows only.
    PortTaken(u16),
    /// Ends these jobs, and waits for their processes to exit. Windows only.
    End(Vec<String>),
    /// The ports each named job listens on. Windows only.
    Listening(Vec<String>),
}

/// How `run` begins its message when the command was never started, and the
/// code it exits with. A command can exit with that code itself.
pub const NOT_RUN: &str = "The Windows helper could not run this: ";
pub const NOT_RUN_CODE: i32 = 126;

/// One command for `run`, which reads it from a file: WSL drops empty
/// environment variables, and a review's GitHub lock-out is made of them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub job: String,
    pub cwd: PathBuf,
    /// Bash's own arguments, such as `-c` and the command.
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Search {
    pub pattern: String,
    pub root: PathBuf,
    pub path: PathBuf,
    pub include: Option<String>,
    pub exclude: Option<String>,
    pub max_results: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Git {
    pub cwd: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Reply {
    Done,
    Bytes(String),
    Text(String),
    Path(PathBuf),
    Stat(Stat),
    Entries(Vec<(String, Stat)>),
    Ports(Vec<Vec<u16>>),
    Lock(Lock),
    Exit {
        code: Option<i32>,
        stdout: String,
        stderr: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stat {
    pub is_dir: bool,
    pub is_file: bool,
    pub is_symlink: bool,
    pub len: u64,
    pub modified_ms: u64,
}

/// What became of a git lock file.
///
/// Git has the file open from creating it until it has written it, so an empty
/// one that nothing has open was abandoned. A *written* one that nothing has
/// open may not be: `git commit` closes it, then waits for its hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Lock {
    /// There is no such file.
    Absent,
    /// It was abandoned, and is gone now.
    Removed { modified_ms: u64 },
    /// Kept: a process has it open.
    Open,
    /// Kept: git wrote it, and may still be using it.
    Written { modified_ms: u64 },
}

/// Why an operation failed. `missing` survives the trip because callers treat
/// an absent file differently from an unreadable one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub missing: bool,
    pub detail: String,
}

impl Failure {
    /// For an operation that succeeds when there is nothing to do, so whatever
    /// it did not find is not a sign of that.
    fn present(e: io::Error) -> Self {
        Self {
            missing: false,
            detail: e.to_string(),
        }
    }
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Self {
            missing: matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ),
            detail: e.to_string(),
        }
    }
}

impl From<Failure> for io::Error {
    fn from(f: Failure) -> Self {
        let kind = if f.missing {
            io::ErrorKind::NotFound
        } else {
            io::ErrorKind::Other
        };
        Self::new(kind, f.detail)
    }
}

pub fn encode(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

pub fn decode(text: &str) -> io::Result<Vec<u8>> {
    STANDARD.decode(text).map_err(io::Error::other)
}

fn stat(meta: &std::fs::Metadata) -> Stat {
    Stat {
        is_dir: meta.is_dir(),
        is_file: meta.is_file(),
        is_symlink: meta.is_symlink(),
        len: meta.len(),
        modified_ms: meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_millis() as u64),
    }
}

pub fn handle(op: Op) -> Result<Reply, Failure> {
    Ok(match op {
        Op::Read(path) => Reply::Bytes(encode(&std::fs::read(path)?)),
        Op::Write { path, body } => {
            std::fs::write(path, decode(&body)?)?;
            Reply::Done
        }
        Op::Stat(path) => Reply::Stat(stat(&std::fs::metadata(path)?)),
        Op::List(path) => Reply::Entries(readable(std::fs::read_dir(path)?)),
        Op::CreateDirs(path) => {
            std::fs::create_dir_all(path)?;
            Reply::Done
        }
        Op::RemoveFile(path) => {
            std::fs::remove_file(path)?;
            Reply::Done
        }
        Op::Rename { from, to } => {
            std::fs::rename(from, to)?;
            Reply::Done
        }
        Op::RemoveTree(path) => {
            std::fs::remove_dir_all(path)?;
            Reply::Done
        }
        Op::ClearLock(path) => Reply::Lock(clear_lock(&path)?),
        Op::KeepDependencies { from, to, lockfile } => {
            crate::seed::keep(&from, &to, &lockfile).map_err(Failure::present)?;
            Reply::Done
        }
        Op::CopyDependencies { from, to } => {
            crate::seed::copy(&from, &to).map_err(Failure::present)?;
            Reply::Done
        }
        Op::Canonical(path) => Reply::Path(std::fs::canonicalize(path)?),
        Op::Search(search) => Reply::Text(find(search)?),
        Op::Git(git) => run_git(git)?,
        Op::PortTaken(_) | Op::End(_) | Op::Listening(_) => {
            return Err(io::Error::other("only the Windows helper can say").into());
        }
    })
}

fn clear_lock(path: &Path) -> io::Result<Lock> {
    let file = match open_alone(path) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(Lock::Open),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Lock::Absent),
        Err(e) => return Err(e),
    };
    // Read only now that nobody can be writing it.
    let Stat {
        len, modified_ms, ..
    } = stat(&file.metadata()?);
    if len > 0 {
        return Ok(Lock::Written { modified_ms });
    }
    std::fs::remove_file(path)?;
    Ok(Lock::Removed { modified_ms })
}

/// Opens `path` if no other process has it open, and `None` if one does.
#[cfg(unix)]
fn open_alone(path: &Path) -> io::Result<Option<std::fs::File>> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    // Not in the `libc` crate for every target.
    const F_SETSIG: libc::c_int = 10;
    // The kernel can also refuse a lease for a moment on a file nothing has
    // open, usually just after a close: up to 20 ms has been seen on a busy
    // machine. Only a refusal that lasts means the file is open.
    const REFUSED_FOR: Duration = Duration::from_millis(100);
    let opened = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    let file = match opened {
        // Somebody else holds the lease asked for below.
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
        opened => opened?,
    };
    let fd = file.as_raw_fd();
    // The kernel grants a write lease only on a file open nowhere else, in any
    // namespace. A process that opens it later is announced with a signal:
    // SIGURG is ignored by default, where the usual SIGIO would end this one.
    // SAFETY: `fd` is open for as long as `file` is, and neither call takes a
    // pointer.
    let lease = || unsafe {
        libc::fcntl(fd, F_SETSIG, libc::SIGURG) == 0
            && libc::fcntl(fd, libc::F_SETLEASE, libc::F_WRLCK) == 0
    };
    let asked = Instant::now();
    while !lease() {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EAGAIN) {
            return Err(e);
        }
        if asked.elapsed() >= REFUSED_FOR {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    // One git may have let go of this file, and another made its own, since it
    // was opened here.
    let (ours, there) = (file.metadata()?, std::fs::symlink_metadata(path)?);
    let same = (ours.dev(), ours.ino()) == (there.dev(), there.ino());
    Ok(same.then_some(file))
}

/// Opens `path` if no other process has it open, and `None` if one does.
#[cfg(windows)]
fn open_alone(path: &Path) -> io::Result<Option<std::fs::File>> {
    use std::os::windows::fs::OpenOptionsExt as _;
    // Deleting is shared so that `clear_lock` can; reading and writing are not.
    const FILE_SHARE_DELETE: u32 = 4;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let opened = std::fs::OpenOptions::new()
        .write(true)
        .share_mode(FILE_SHARE_DELETE)
        .open(path);
    match opened {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The entries that can be looked at. One that cannot, such as a mount that
/// has gone away, is left out rather than hiding everything beside it.
fn readable(dir: std::fs::ReadDir) -> Vec<(String, Stat)> {
    let look = |entry: std::fs::DirEntry| -> io::Result<(String, Stat)> {
        let name = entry.file_name().to_string_lossy().into_owned();
        // Followed, as `Path::is_dir` is; a dangling link is itself.
        let meta = std::fs::metadata(entry.path()).or_else(|_| entry.metadata())?;
        let is_symlink = entry.file_type()?.is_symlink();
        let stat = Stat {
            is_symlink,
            ..stat(&meta)
        };
        Ok((name, stat))
    };
    dir.flatten().filter_map(|entry| look(entry).ok()).collect()
}

fn find(search: Search) -> Result<String, Failure> {
    let glob = |g: Option<String>| g.as_deref().map(GlobFilter::new).transpose();
    let bad = |detail: String| Failure {
        missing: false,
        detail,
    };
    Ok(Hunt {
        re: regex::Regex::new(&search.pattern).map_err(|e| bad(e.to_string()))?,
        root: search.root,
        search_path: search.path,
        include: glob(search.include).map_err(bad)?,
        exclude: glob(search.exclude).map_err(bad)?,
        max_results: search.max_results,
    }
    .run())
}

fn run_git(git: Git) -> Result<Reply, Failure> {
    if !Path::new(&git.cwd).is_dir() {
        return Err(Failure {
            missing: true,
            detail: format!("{} is not a folder", git.cwd.display()),
        });
    }
    let child = Command::new("git")
        // Worktree paths under `.kingdom/<uuid>` pass Windows' 260 characters.
        .args(["-c", "core.longpaths=true"])
        .args(&git.args)
        .envs(git.env)
        .current_dir(&git.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (done, late) = std::sync::mpsc::channel::<()>();
    let id = child.id();
    if let Some(ms) = git.timeout_ms {
        std::thread::spawn(move || {
            use std::sync::mpsc::RecvTimeoutError::Timeout;
            if late.recv_timeout(Duration::from_millis(ms)) == Err(Timeout) {
                kill_tree(id);
            }
        });
    }
    let out = child.wait_with_output();
    drop(done);
    let out = out?;
    Ok(Reply::Exit {
        code: out.status.code(),
        stdout: encode(&out.stdout),
        stderr: encode(&out.stderr),
    })
}

/// Git starts credential and transport helpers, so its children go too.
fn kill_tree(id: u32) {
    let id = id.to_string();
    let _ = if cfg!(windows) {
        Command::new("taskkill")
            .args(["/T", "/F", "/PID", &id])
            .stdout(Stdio::null())
            .status()
    } else {
        Command::new("kill").arg(&id).status()
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entry_that_cannot_be_read_does_not_hide_the_others() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a", "b", "c"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        // The first read fetches every name, so the one deleted next is still
        // listed, and cannot be looked at.
        let mut listing = std::fs::read_dir(dir.path()).unwrap();
        let first = listing.next().unwrap().unwrap().file_name();
        let mut rest = ["a", "b", "c"].to_vec();
        rest.retain(|name| first != *name);
        std::fs::remove_dir(dir.path().join(rest[0])).unwrap();
        let found = readable(listing);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, rest[1]);
        assert!(found[0].1.is_dir);
    }

    #[test]
    fn only_an_empty_lock_that_nothing_has_open_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.lock");
        let clear = || clear_lock(&path).unwrap();
        assert_eq!(clear(), Lock::Absent);

        // Held for reading or for writing, here and by another process.
        let ours = std::fs::File::create_new(&path).unwrap();
        assert_eq!(clear(), Lock::Open);
        drop(ours);
        let ours = std::fs::File::open(&path).unwrap();
        assert_eq!(clear(), Lock::Open);
        drop(ours);
        if cfg!(unix) {
            let mut theirs = Command::new("sleep")
                .arg("60")
                .stdout(std::fs::File::options().append(true).open(&path).unwrap())
                .spawn()
                .unwrap();
            assert_eq!(clear(), Lock::Open);
            theirs.kill().unwrap();
            theirs.wait().unwrap();
        }

        std::fs::write(&path, "an index").unwrap();
        assert!(matches!(clear(), Lock::Written { .. }));
        assert_eq!(std::fs::read(&path).unwrap(), b"an index");

        std::fs::write(&path, "").unwrap();
        assert!(matches!(clear(), Lock::Removed { modified_ms } if modified_ms > 0));
        assert!(!path.exists());
    }

    /// The kernel can refuse a lease for a moment after a file is closed. It
    /// does so only some of the time, so many locks are tried.
    #[test]
    fn a_lock_closed_a_moment_ago_is_not_called_open() {
        const LOCKS: usize = 1000;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.lock");
        let called_open = (0..LOCKS)
            .filter(|_| {
                std::fs::write(&path, "").unwrap();
                clear_lock(&path).unwrap() == Lock::Open
            })
            .count();
        assert_eq!(called_open, 0, "of {LOCKS} locks that nothing had open");
    }

    /// `missing` would say there was nothing to keep, and there was.
    #[test]
    fn dependencies_that_could_not_be_kept_are_not_called_missing() {
        for wrong in ["Cargo.lock", "seed"] {
            let dir = tempfile::tempdir().unwrap();
            let at = |path: &str| dir.path().join(path);
            let unit = at("one/debug/build/md-5-0123456789abcdef");
            std::fs::create_dir_all(&unit).unwrap();
            std::fs::write(unit.join("output"), "built").unwrap();
            std::fs::write(at("one/debug/.cargo-lock"), "").unwrap();
            if wrong == "seed" {
                let lockfile = "[[package]]\nname = \"md-5\"\nsource = \"git+x\"\n";
                std::fs::write(at("Cargo.lock"), lockfile).unwrap();
                std::fs::write(at("seed"), "a file, not a folder").unwrap();
            }

            let failed = handle(Op::KeepDependencies {
                from: at("one"),
                to: at("seed"),
                lockfile: at("Cargo.lock"),
            })
            .unwrap_err();
            assert!(!failed.missing, "{wrong}: {failed:?}");
            assert!(failed.detail.contains(wrong), "{wrong}: {failed:?}");
        }
    }
}
