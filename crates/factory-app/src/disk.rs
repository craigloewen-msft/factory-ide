//! `std::fs` and Git for a project's own files, wherever the project is.
//!
//! A path in a Windows project goes to the native helper; any other is the
//! plain call. The names match `std::fs`, so a caller reads the same.
use crate::windows::{self, unexpected, Project};
use native_ops::helper::{decode, encode, handle, Git, Lock, Op, Reply, Search, Stat};
use std::collections::BTreeMap;
use std::io::{Error, Result};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Runs `op` on the path, by the name the side doing it knows.
fn on(path: &Path, op: impl FnOnce(PathBuf) -> Op) -> Result<Reply> {
    match windows::project(path) {
        Some(p) => windows::call(op(named(&p, path)?)),
        None => handle(op(path.to_path_buf())).map_err(Error::from),
    }
}

fn named(project: &Project, path: &Path) -> Result<PathBuf> {
    let name = project.to_windows(path);
    name.map(PathBuf::from)
        .ok_or_else(|| Error::other(format!("{} is not in this project", path.display())))
}

/// The path by the name the side that works on it knows.
fn local(path: &Path) -> Result<PathBuf> {
    match windows::project(path) {
        Some(p) => named(&p, path),
        None => Ok(path.to_path_buf()),
    }
}

fn done(reply: Reply) -> Result<()> {
    match reply {
        Reply::Done => Ok(()),
        other => Err(unexpected(&other)),
    }
}

pub fn read(path: impl AsRef<Path>) -> Result<Vec<u8>> {
    let path = path.as_ref();
    if windows::project(path).is_none() {
        return std::fs::read(path);
    }
    match on(path, Op::Read)? {
        Reply::Bytes(body) => decode(&body),
        other => Err(unexpected(&other)),
    }
}

pub fn read_to_string(path: impl AsRef<Path>) -> Result<String> {
    String::from_utf8(read(path)?).map_err(|e| Error::new(std::io::ErrorKind::InvalidData, e))
}

pub fn write(path: impl AsRef<Path>, body: impl AsRef<[u8]>) -> Result<()> {
    let path = path.as_ref();
    if windows::project(path).is_none() {
        return std::fs::write(path, body);
    }
    let body = encode(body.as_ref());
    done(on(path, |path| Op::Write { path, body })?)
}

pub fn metadata(path: impl AsRef<Path>) -> Result<Stat> {
    match on(path.as_ref(), Op::Stat)? {
        Reply::Stat(stat) => Ok(stat),
        other => Err(unexpected(&other)),
    }
}

/// `None` when it is not there, and an error when that is not known. For a
/// caller that decides something by the answer: [`exists`], [`is_dir`] and
/// [`is_file`] would call a helper that failed "not there".
pub fn stat(path: impl AsRef<Path>) -> Result<Option<Stat>> {
    absent_is_none(metadata(path))
}

/// [`stat`], when only its being there matters.
pub fn found(path: impl AsRef<Path>) -> Result<bool> {
    Ok(stat(path)?.is_some())
}

/// The text of a file that may not have been written.
pub fn read_optional(path: impl AsRef<Path>) -> Result<Option<String>> {
    absent_is_none(read_to_string(path))
}

fn absent_is_none<T>(answer: Result<T>) -> Result<Option<T>> {
    match answer {
        Ok(answer) => Ok(Some(answer)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn exists(path: impl AsRef<Path>) -> bool {
    metadata(path).is_ok()
}

pub fn is_dir(path: impl AsRef<Path>) -> bool {
    metadata(path).is_ok_and(|m| m.is_dir)
}

pub fn is_file(path: impl AsRef<Path>) -> bool {
    metadata(path).is_ok_and(|m| m.is_file)
}

/// The names in a folder, each with what it is.
pub fn read_dir(path: impl AsRef<Path>) -> Result<Vec<(String, Stat)>> {
    match on(path.as_ref(), Op::List)? {
        Reply::Entries(entries) => Ok(entries),
        other => Err(unexpected(&other)),
    }
}

pub fn create_dir_all(path: impl AsRef<Path>) -> Result<()> {
    done(on(path.as_ref(), Op::CreateDirs)?)
}

pub fn remove_file(path: impl AsRef<Path>) -> Result<()> {
    done(on(path.as_ref(), Op::RemoveFile)?)
}

pub fn remove_dir_all(path: impl AsRef<Path>) -> Result<()> {
    done(on(path.as_ref(), Op::RemoveTree)?)
}

/// Removes a git lock file if it was abandoned, and says what it found.
pub fn clear_lock(path: impl AsRef<Path>) -> Result<Lock> {
    match on(path.as_ref(), Op::ClearLock)? {
        Reply::Lock(lock) => Ok(lock),
        other => Err(unexpected(&other)),
    }
}

/// Both must be in one project; the callers rename within a folder.
pub fn rename(from: &Path, to: &Path) -> Result<()> {
    let to = local(to)?;
    done(on(from, |from| Op::Rename { from, to })?)
}

/// [`native_ops::seed::keep`], within one project.
pub fn keep_dependencies(from: &Path, to: &Path, lockfile: &Path) -> Result<()> {
    let (to, lockfile) = (local(to)?, local(lockfile)?);
    done(on(from, |from| Op::KeepDependencies {
        from,
        to,
        lockfile,
    })?)
}

/// [`native_ops::seed::copy`], within one project.
pub fn copy_dependencies(from: &Path, to: &Path) -> Result<()> {
    let to = local(to)?;
    done(on(from, |from| Op::CopyDependencies { from, to })?)
}

/// The real path, by the name this server uses for it. A link that leaves a
/// Windows project has no such name, and is an error.
pub fn canonicalize(path: impl AsRef<Path>) -> Result<PathBuf> {
    let path = path.as_ref();
    let Reply::Path(real) = on(path, Op::Canonical)? else {
        return Err(Error::other("no path came back"));
    };
    match windows::project(path) {
        None => Ok(real),
        Some(p) => p
            .to_linux(&real.to_string_lossy())
            .ok_or_else(|| Error::other(format!("{} leads outside this project", path.display()))),
    }
}

/// A search by the helper, or `None` when this server should walk the tree.
pub async fn search(mut search: Search) -> Option<Result<String>> {
    let project = windows::project(&search.root)?;
    let run = move || {
        search.root = named(&project, &search.root)?;
        search.path = named(&project, &search.path)?;
        match windows::call(Op::Search(search))? {
            Reply::Text(found) => Ok(found),
            other => Err(unexpected(&other)),
        }
    };
    let ran = tokio::task::spawn_blocking(run).await;
    Some(ran.map_err(Error::other).and_then(|found| found))
}

/// What a finished `git` said.
pub struct Output {
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

/// Set for every Git command the factory or an agent runs. `git status` then
/// does not take the index lock to save what it learned, so one that is killed
/// leaves no lock behind. `git diff` ignores it.
pub const NO_OPTIONAL_LOCKS: (&str, &str) = ("GIT_OPTIONAL_LOCKS", "0");

/// Runs the project's Git: Git for Windows in a Windows project, whose line
/// endings, credentials and worktree paths are its own, and WSL's elsewhere.
pub async fn git(cwd: &Path, args: &[&str]) -> Result<Output> {
    git_with(cwd, args, &[], None).await
}

pub async fn git_with(
    cwd: &Path,
    args: &[&str],
    env: &[(&str, &str)],
    patience: Option<Duration>,
) -> Result<Output> {
    let Some(project) = windows::project(cwd) else {
        let mut command = tokio::process::Command::new("git");
        #[cfg(test)]
        command.env_remove(testing::INHERITED_CONFIG);
        command
            .args(args)
            .envs([NO_OPTIONAL_LOCKS])
            .envs(env.iter().copied())
            .current_dir(cwd)
            .stdin(Stdio::null())
            // Only one with a deadline is ended with its caller. A commit or a
            // merge must finish even if the request that asked for it has gone.
            .kill_on_drop(patience.is_some());
        let output = match patience {
            None => command.output().await?,
            Some(patience) => tokio::time::timeout(patience, command.output())
                .await
                .map_err(|_| late())??,
        };
        return Ok(Output {
            success: output.status.success(),
            stdout: output.stdout,
            stderr: output.stderr,
        });
    };
    let git = Git {
        cwd: named(&project, cwd)?,
        args: args.iter().map(|a| project.translate(a)).collect(),
        env: [NO_OPTIONAL_LOCKS]
            .iter()
            .chain(env)
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect(),
        timeout_ms: patience.map(|p| p.as_millis() as u64),
    };
    let started = std::time::Instant::now();
    // Held by the call itself: Git runs on when whoever asked has gone.
    let here = in_use(cwd).read_owned().await;
    let run = move || {
        let _here = here;
        windows::call(Op::Git(git))
    };
    let reply = tokio::task::spawn_blocking(run)
        .await
        .map_err(Error::other)??;
    let Reply::Exit {
        code,
        stdout,
        stderr,
    } = reply
    else {
        return Err(unexpected(&reply));
    };
    if code != Some(0) && patience.is_some_and(|p| started.elapsed() >= p) {
        return Err(late());
    }
    Ok(Output {
        success: code == Some(0),
        stdout: decode(&stdout)?,
        stderr: decode(&stderr)?,
    })
}

/// [`git`], for a caller that is not async and a command that is quick.
pub fn git_blocking(cwd: &Path, args: &[&str]) -> Result<Output> {
    let Some(project) = windows::project(cwd) else {
        let mut command = std::process::Command::new("git");
        #[cfg(test)]
        command.env_remove(testing::INHERITED_CONFIG);
        let output = command
            .args(args)
            .envs([NO_OPTIONAL_LOCKS])
            .current_dir(cwd)
            .stdin(Stdio::null())
            .output()?;
        return Ok(Output {
            success: output.status.success(),
            stdout: output.stdout,
            stderr: output.stderr,
        });
    };
    let (name, value) = NO_OPTIONAL_LOCKS;
    let reply = windows::call(Op::Git(Git {
        cwd: named(&project, cwd)?,
        args: args.iter().map(|a| project.translate(a)).collect(),
        env: [(name.to_string(), value.to_string())].into(),
        timeout_ms: None,
    }))?;
    let Reply::Exit {
        code,
        stdout,
        stderr,
    } = reply
    else {
        return Err(unexpected(&reply));
    };
    Ok(Output {
        success: code == Some(0),
        stdout: decode(&stdout)?,
        stderr: decode(&stderr)?,
    })
}

type InUse = Arc<tokio::sync::RwLock<()>>;

/// Read by each Git call standing in `dir`, and written by its removal: Windows
/// will not delete a folder that is any process's working directory. Waiting
/// for the write holds back later reads, so a busy page cannot starve it.
fn in_use(dir: &Path) -> InUse {
    static ALL: Mutex<BTreeMap<PathBuf, InUse>> = Mutex::new(BTreeMap::new());
    let mut all = ALL.lock().unwrap_or_else(|e| e.into_inner());
    // Nobody else has it, so nobody is in there.
    all.retain(|_, lock| Arc::strong_count(lock) > 1);
    all.entry(dir.to_path_buf()).or_default().clone()
}

/// How long a folder something else is standing in is retried for.
const REMOVAL_PATIENCE: Duration = Duration::from_secs(5);

/// Removes a worktree with the project's Git, and on Windows sees it through.
/// `Err` is what Git said.
pub async fn remove_worktree(project: &Path, tree: &Path) -> Result<()> {
    let _empty = match windows::project(tree) {
        Some(_) => Some(in_use(tree).write_owned().await),
        None => None,
    };
    if windows::project(tree).is_none() {
        let tmp = tree.join(".kingdom/tmp");
        let _ = tokio::task::spawn_blocking(move || {
            crate::namespaces::tmp::make_removable(&tmp);
        })
        .await;
    }
    let path = tree.to_string_lossy();
    let out = git(project, &["worktree", "remove", "--force", &path]).await?;
    if out.success {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if windows::project(tree).is_none() || !abandoned(project, tree).await? {
        return Err(Error::other(said));
    }
    // Git drops its record even when it could not delete the folder, so asking
    // it again would only be refused.
    let until = std::time::Instant::now() + REMOVAL_PATIENCE;
    while let Err(e) = remove_dir_all(tree) {
        if e.kind() == std::io::ErrorKind::NotFound {
            break;
        }
        if std::time::Instant::now() >= until {
            return Err(Error::other(said));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    git(project, &["worktree", "prune"]).await?;
    Ok(())
}

/// Whether Git has let go of a worktree it failed to remove. If not, it refused
/// before touching it, and what is there is not ours to delete.
async fn abandoned(project: &Path, tree: &Path) -> Result<bool> {
    let list = git(project, &["worktree", "list", "--porcelain"]).await?;
    if !list.success {
        return Ok(false);
    }
    // By its folder's name, which is unique: Git may spell the rest of the path
    // its own way, and a mismatch here would let a kept worktree be deleted.
    let kept = list
        .text()
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .any(|path| Path::new(path).file_name() == tree.file_name());
    Ok(!kept)
}

fn late() -> Error {
    std::io::ErrorKind::TimedOut.into()
}

/// A path Git printed, by the name this server uses.
pub fn printed(cwd: &Path, path: &str) -> PathBuf {
    let path = path.trim();
    windows::project(cwd)
        .and_then(|p| p.to_linux(path))
        .unwrap_or_else(|| cwd.join(path))
}

#[cfg(test)]
pub(crate) mod testing {
    /// Git reads its `GIT_CONFIG_KEY_n` and `GIT_CONFIG_VALUE_n` variables only
    /// when this one is set. A review sets them to refuse every push, which
    /// would also refuse a test's push to a repository it made itself.
    pub(crate) const INHERITED_CONFIG: &str = "GIT_CONFIG_COUNT";

    /// `git` for a test to run, without the configuration the suite inherited.
    pub(crate) fn git() -> std::process::Command {
        let mut command = std::process::Command::new("git");
        command.env_remove(INHERITED_CONFIG);
        command
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A request can be dropped while Git works, when a browser goes away. A
    /// commit or merge under it must still finish; only a push has a deadline.
    #[tokio::test]
    async fn git_outlives_the_request_that_asked_for_it() {
        use std::os::unix::fs::PermissionsExt as _;
        const AS: [&str; 6] = [
            "-c",
            "core.hooksPath=hooks",
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.com",
        ];
        for (patience, finishes) in [(None, true), (Some(Duration::from_secs(60)), false)] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            git(root, &["init", "-q"]).await.unwrap();
            std::fs::create_dir(root.join("hooks")).unwrap();
            let hook = root.join("hooks/pre-commit");
            std::fs::write(&hook, "#!/bin/sh\nsleep 1\n").unwrap();
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
            let commit = [&AS[..], &["commit", "-q", "--allow-empty", "-m", "x"]].concat();
            let asked = git_with(root, &commit, &[], patience);
            let gave_up = tokio::time::timeout(Duration::from_millis(300), asked).await;
            assert!(gave_up.is_err(), "the hook holds it for a second");
            tokio::time::sleep(Duration::from_secs(2)).await;
            let head = git(root, &["rev-parse", "--verify", "HEAD"]).await.unwrap();
            assert_eq!(head.success, finishes, "{patience:?}");
        }
    }
}
