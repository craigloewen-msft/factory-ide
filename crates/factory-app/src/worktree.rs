//! Preparing a place on disk for a plan to work, and disposing of it after.
//!
//! Server-only. Everything here shells out to `git` rather than linking a git
//! library: the operations are few, the CLI's behaviour is the contract users
//! already know, and its refusals are written in words worth showing the user
//! verbatim.
//!
//! A worktree is disposable exactly when its work has been dealt with -- landed
//! on the branch it was cut from, or preserved somewhere it can be recovered
//! from. Until then it persists under `.kingdom/`, because guessing at that
//! would throw away real work. [`merge`] and [`archive`] are the two answers.

use factory_core::{Outcome, UpstreamStart, Workspace, WorkspaceMode};
use native_ops::helper::Lock;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use native_ops::WORKTREE_DIR;

/// Prefix for branches Kingdom creates, so they are obvious in `git branch`.
pub(crate) const BRANCH_PREFIX: &str = "kingdom/";

#[derive(Debug, thiserror::Error)]
pub enum WorktreeError {
    #[error(
        "{0} is not a git repository, so it cannot be worked in a worktree. \
         Choose \"This folder\" instead, or run `git init` there."
    )]
    NotARepo(String),
    #[error("could not run git: {0}")]
    Spawn(String),
    #[error("could not look at {0}: {1}")]
    Disk(PathBuf, std::io::Error),
    #[error("could not reclaim Rust build artifacts at {0}: {1}")]
    BuildArtifacts(PathBuf, std::io::Error),
    /// git's own refusal, passed through untouched -- it is nearly always more
    /// specific than anything this layer could say about it.
    #[error("git refused: {0}")]
    Git(String),
    #[error(
        "{0} is in the way: {1} Try again once git has finished. If none is running, send \
         the order back to Build, so an agent can check the worktree and remove the file."
    )]
    Locked(PathBuf, String),
}

async fn remove_worktree(city_root: &Path, path: &str) -> Result<(), WorktreeError> {
    crate::disk::remove_worktree(city_root, Path::new(path))
        .await
        .map_err(|e| WorktreeError::Git(e.to_string()))
}

/// What is at `path`, if anything. Not knowing is an error, never "gone".
fn look(path: &Path) -> Result<Option<native_ops::helper::Stat>, WorktreeError> {
    crate::disk::stat(path).map_err(|e| WorktreeError::Disk(path.to_path_buf(), e))
}

/// Prepares the workspace a prompt asked for.
///
/// `city_root` is the absolute path to the project. `slug` is the plan's name in
/// git-safe form ([`factory_core::naming::slugify`]); a fresh workspace's branch
/// is cut from it. The returned [`Workspace`] is what the plan records and what
/// every later read is pointed at.
pub async fn prepare(
    city_root: &Path,
    mode: &WorkspaceMode,
    slug: &str,
) -> Result<Workspace, WorktreeError> {
    prepare_on(city_root, mode, slug, None).await
}

/// A fresh workspace cut from `origin`'s `branch`, whatever the project has
/// checked out and whatever local `branch` holds: for work that will go to
/// `branch` in a pull request, which must not carry anything else there.
pub async fn prepare_from_origin(
    city_root: &Path,
    branch: &str,
    slug: &str,
) -> Result<Workspace, WorktreeError> {
    prepare_on(city_root, &WorkspaceMode::Fresh, slug, Some(branch)).await
}

/// [`prepare`], or for a fresh workspace [`prepare_from_origin`].
async fn prepare_on(
    city_root: &Path,
    mode: &WorkspaceMode,
    slug: &str,
    origins: Option<&str>,
) -> Result<Workspace, WorktreeError> {
    if let WorkspaceMode::InPlace = mode {
        // No worktree to cut, but the workspace still gets a `.kingdom/` of its
        // own -- the artifacts a browser tool leaves for the user live there
        // (`tools::ARTIFACT_DIR`). In place, that directory is inside the
        // *user's own* project folder, so without this his `git status` sprouts
        // untracked files nobody asked for and `git add -A` would commit a
        // screenshot into his history. Same rule, same file, same best-effort
        // terms as the isolated path below.
        exclude_worktree_dir(city_root);
        return Ok(Workspace::in_place(city_root.to_string_lossy()));
    }

    if look(&city_root.join(".git"))?.is_none() {
        return Err(WorktreeError::NotARepo(
            city_root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("This project")
                .to_string(),
        ));
    }

    prune_orphaned_plan_targets(city_root).await?;

    // Kingdom's own scratch space must not show up as uncommitted work in the
    // repo it is isolating. `info/exclude` rather than `.gitignore`, because the
    // user's repository is not ours to commit to.
    exclude_worktree_dir(city_root);

    // Recorded now, while it is unambiguously true. Asking at merge time would
    // land the work wherever the user had wandered to since.
    let base = match origins {
        Some(branch) => Some(branch.to_string()),
        None => checked_out(city_root).await,
    };

    let id = uuid::Uuid::new_v4().to_string();
    let dir: PathBuf = city_root.join(WORKTREE_DIR).join(&id);
    let dir_arg = dir.to_string_lossy().to_string();

    let mut upstream = None;
    let mut cut_at = None;
    let branch = match mode {
        // A fresh worktree gets a branch of its own, so committing in it cannot
        // move a branch the user is using elsewhere.
        WorkspaceMode::Fresh => {
            if let Some(branch) = origins {
                upstream = Some(start_from_origin(city_root, branch).await?);
            } else if let Some(base) = &base {
                upstream = compare_with_upstream(city_root, base, FETCH_PATIENCE).await;
            }
            let from = upstream
                .as_ref()
                .and_then(|u| u.started_from.as_deref())
                .unwrap_or("HEAD");
            let branch = fresh_branch_at(city_root, slug, &id, &dir_arg, from).await?;
            cut_at = Some(head_of(&dir).await?);
            branch
        }
        // An existing branch is checked out as-is. git refuses if it is already
        // checked out in another worktree, and that refusal is the right answer:
        // two agents on one branch is the collision this feature exists to stop.
        WorkspaceMode::Branch(b) => {
            git(city_root, &["worktree", "add", &dir_arg, b]).await?;
            b.clone()
        }
        WorkspaceMode::PullRequest(pr) | WorkspaceMode::PullRequestFix(pr) => {
            let fixing = matches!(mode, WorkspaceMode::PullRequestFix(_));
            let slug = if fixing {
                format!("pr-{}-fix", pr.number)
            } else {
                format!("pr-{}-review", pr.number)
            };
            let branch = pull_request_branch(city_root, pr, &slug, &id, &dir_arg).await?;
            // The commit actually checked out, which is what the review is of.
            // Usually the one the user was shown; if somebody pushed in
            // between, it is the newer one, and the record says so.
            let mut pr = pr.clone();
            if let Ok(tip) = head_of(&dir).await {
                pr.head_sha = tip;
            }
            // A review is measured against the branch the pull request asks to
            // land on, not whatever the user happens to have checked out: that
            // is what the review is *of*. Nothing is ever merged into it from
            // here -- see `merge`.
            //
            // A fix is measured against the pull request's own tip, as a
            // commit: what the user approves is the fix, not the pull request
            // underneath it, and a sha is what `archive` needs to cut a patch
            // of exactly the fix.
            let (mode, base) = if fixing {
                (
                    WorkspaceMode::PullRequestFix(pr.clone()),
                    pr.head_sha.clone(),
                )
            } else {
                (WorkspaceMode::PullRequest(pr.clone()), pr.base.clone())
            };
            seed_plan_target(city_root, &dir).await;
            return Ok(Workspace {
                mode,
                path: dir_arg,
                branch: Some(branch),
                id: Some(id),
                base: Some(base),
                cut_at: None,
                upstream: None,
            });
        }
        WorkspaceMode::InPlace => unreachable!("handled above"),
    };
    seed_plan_target(city_root, &dir).await;

    Ok(Workspace {
        mode: mode.clone(),
        path: dir_arg,
        branch: Some(branch),
        id: Some(id),
        base,
        cut_at,
        upstream,
    })
}

/// The branch a repository has checked out, or `None` on a detached HEAD.
pub async fn checked_out(repo: &Path) -> Option<String> {
    git(repo, &["rev-parse", "--abbrev-ref", "HEAD"])
        .await
        .ok()
        .map(|b| b.trim().to_string())
        .filter(|b| !b.is_empty() && b != "HEAD")
}

/// Fetches `origin`'s `branch` and says how local `branch` compares, for work
/// that starts from origin's either way.
async fn start_from_origin(city_root: &Path, branch: &str) -> Result<UpstreamStart, WorktreeError> {
    let fetch_error = fetch_quietly(city_root, "origin", branch, FETCH_PATIENCE)
        .await
        .err();
    let tracking = format!("refs/remotes/origin/{branch}");
    // A commit rather than the ref, as in `compare_with_upstream`.
    let tip = git(city_root, &["rev-parse", "--verify", &tracking]).await?;
    let tip = tip.trim().to_string();
    let range = format!("refs/heads/{branch}...{tip}");
    // Fails when there is no local branch, which then has nothing to say.
    let counts = git(city_root, &["rev-list", "--left-right", "--count", &range])
        .await
        .unwrap_or_default();
    let mut counts = counts.split_whitespace().map(|n| n.parse().unwrap_or(0));
    Ok(UpstreamStart {
        name: format!("origin/{branch}"),
        started_from: Some(tip),
        ahead: counts.next().unwrap_or(0),
        behind: counts.next().unwrap_or(0),
        fetch_error,
    })
}

/// How long new work waits to hear from its base's upstream.
const FETCH_PATIENCE: Duration = Duration::from_secs(30);

/// Held while a repository is being fetched into. Git does not wait its turn:
/// of several fetches of one branch at once, most fail to update the ref.
fn fetch_turn(repo: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static ALL: Mutex<BTreeMap<PathBuf, Arc<tokio::sync::Mutex<()>>>> = Mutex::new(BTreeMap::new());
    let mut all = ALL.lock().unwrap_or_else(|e| e.into_inner());
    all.retain(|_, turn| Arc::strong_count(turn) > 1);
    all.entry(repo.to_path_buf()).or_default().clone()
}

/// Fetches the upstream of the local branch `base` and compares the two.
///
/// New work starts from the upstream only when `base` has nothing of its own:
/// otherwise the user's commits are what he expects it to build on. `base` and
/// the checkout are never moved. A fetch that fails, or takes longer than
/// `patience`, is recorded and the comparison goes by what was last fetched.
async fn compare_with_upstream(
    city_root: &Path,
    base: &str,
    patience: Duration,
) -> Option<UpstreamStart> {
    let local = format!("refs/heads/{base}");
    let format =
        "--format=%(upstream:remotename)%09%(upstream:remoteref)%09%(upstream)%09%(upstream:short)";
    let found = git(city_root, &["for-each-ref", format, &local])
        .await
        .ok()?;
    let mut fields = found.trim().split('\t');
    let (remote, branch, tracking, name) = (
        fields.next()?,
        fields.next()?,
        fields.next()?,
        fields.next()?,
    );
    // `.` is git's name for "this repository": there is nothing to fetch.
    if remote.is_empty() || remote == "." {
        return None;
    }

    let fetch_error = fetch_quietly(city_root, remote, branch, patience)
        .await
        .err();
    let mut start = UpstreamStart {
        name: name.to_string(),
        started_from: None,
        ahead: 0,
        behind: 0,
        fetch_error,
    };
    // A commit rather than the ref: a branch cut from the ref would track it,
    // and the ref can move between the count and the cut.
    let tip = git(city_root, &["rev-parse", "--verify", "--quiet", tracking]).await;
    let Ok(tip) = tip.map(|t| t.trim().to_string()) else {
        return start.fetch_error.is_some().then_some(start);
    };
    let range = format!("{local}...{tip}");
    let counts = git(city_root, &["rev-list", "--left-right", "--count", &range])
        .await
        .ok()?;
    let mut counts = counts.split_whitespace().map(|n| n.parse::<u64>().ok());
    (start.ahead, start.behind) = (counts.next()??, counts.next()??);
    if start.ahead == 0 && start.behind > 0 {
        start.started_from = Some(tip);
    }
    Some(start)
}

/// Fetches one branch, never prompting, within `patience`, which includes
/// waiting for another fetch to finish. `Err` is why not, in one line.
async fn fetch_quietly(
    repo: &Path,
    remote: &str,
    branch: &str,
    patience: Duration,
) -> Result<(), String> {
    let late = || {
        format!(
            "no answer from {remote} within {} seconds",
            patience.as_secs()
        )
    };
    let fetch = async {
        let _turn = fetch_turn(repo).lock_owned().await;
        let args = ["fetch", "--no-tags", remote, branch];
        crate::disk::git_with(repo, &args, &NEVER_ASK, Some(patience)).await
    };
    let output = match tokio::time::timeout(patience, fetch).await {
        Err(_) => return Err(late()),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::TimedOut => return Err(late()),
        Ok(Err(e)) => return Err(format!("git could not be run: {e}")),
        Ok(Ok(output)) => output,
    };
    if output.success {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&output.stderr);
    let lines = || said.lines().map(str::trim).filter(|l| !l.is_empty());
    Err(lines()
        .find(|l| l.starts_with("fatal:") || l.starts_with("error:"))
        .or_else(|| lines().next())
        .unwrap_or("the fetch failed")
        .to_string())
}

/// The newest commit of `base`'s upstream that `work` contains and local
/// `base` does not. Work started from the upstream has one, and so has work
/// that merged it in. What such work did is measured from there: from `base`,
/// upstream's own commits would count as the work's.
pub(crate) async fn absorbed_upstream(
    repo: &Path,
    workspace: &Workspace,
    base: &str,
    work: &str,
) -> Option<String> {
    let shared = git(repo, &["merge-base", work, &format!("{base}@{{upstream}}")])
        .await
        .ok()
        .map(|c| c.trim().to_string());
    // Where it was cut from still counts after the upstream is rewritten.
    let cut_from = workspace
        .upstream
        .as_ref()
        .filter(|_| workspace.base.as_deref() == Some(base))
        .and_then(|u| u.started_from.clone());

    let mut newest: Option<String> = None;
    for commit in [cut_from, shared].into_iter().flatten() {
        if is_ancestor(repo, &commit, base).await || !is_ancestor(repo, &commit, work).await {
            continue;
        }
        let newer = match &newest {
            Some(known) => is_ancestor(repo, known, &commit).await,
            None => true,
        };
        if newer {
            newest = Some(commit);
        }
    }
    newest
}

/// The build directory assigned to a plan, if its stored id is a single path
/// component. Persisted plans are untrusted enough that a traversal here must
/// never turn cleanup into a deletion outside the project's `target/plans`.
fn plan_target(city_root: &Path, workspace: &Workspace) -> Option<PathBuf> {
    let id = workspace.id.as_deref()?;
    let mut parts = Path::new(id).components();
    match (parts.next(), parts.next()) {
        (Some(Component::Normal(_)), None) => Some(city_root.join("target/plans").join(id)),
        _ => None,
    }
}

async fn remove_plan_target(path: PathBuf) -> Result<(), WorktreeError> {
    let shown = path.clone();
    tokio::task::spawn_blocking(move || match crate::disk::remove_dir_all(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    })
    .await
    .map_err(|error| {
        WorktreeError::BuildArtifacts(shown.clone(), std::io::Error::other(error.to_string()))
    })?
    .map_err(|error| WorktreeError::BuildArtifacts(shown, error))
}

async fn reclaim_plan_target(city_root: &Path, workspace: &Workspace) -> Result<(), WorktreeError> {
    if let Some(path) = plan_target(city_root, workspace) {
        remove_plan_target(path).await?;
    }
    Ok(())
}

/// Read while a plan's target is copied from the seed, and written by whatever
/// would change either under the copy.
static SEED: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

/// Where the third-party crates of the last plan to land are kept. No plan
/// builds in it.
fn seed(city_root: &Path) -> PathBuf {
    city_root.join("target/plan-seed")
}

/// Starts a new Rust worktree with the crates the last landed plan compiled.
/// Without them the first build is only slower, so a failure is not the plan's.
async fn seed_plan_target(city_root: &Path, worktree: &Path) {
    let (seed, worktree) = (seed(city_root), worktree.to_path_buf());
    let whole = SEED.read().await;
    let copied = tokio::task::spawn_blocking(move || {
        // Held by the copy itself: it runs on when whoever asked has gone.
        let _whole = whole;
        match crate::tools::plan_cargo_target(&worktree) {
            Some(target) => crate::disk::copy_dependencies(&seed, &target),
            None => Ok(()),
        }
    })
    .await;
    if let Err(e) = copied.map_err(std::io::Error::other).and_then(|r| r) {
        eprintln!("A worktree starts with an empty build directory: {e}");
    }
}

/// Keeps the third-party crates a plan compiled for the ones after it. Only
/// for work the user accepted: what a build script wrote is reused as it is.
async fn keep_dependencies(city_root: &Path, workspace: &Workspace) {
    let Some(target) = plan_target(city_root, workspace) else {
        return;
    };
    let (seed, lockfile) = (
        seed(city_root),
        Path::new(&workspace.path).join("Cargo.lock"),
    );
    let alone = SEED.write().await;
    let kept = tokio::task::spawn_blocking(move || {
        let _alone = alone;
        match crate::disk::found(&target)? && crate::disk::found(&lockfile)? {
            true => crate::disk::keep_dependencies(&target, &seed, &lockfile),
            false => Ok(()),
        }
    })
    .await;
    if let Err(e) = kept.map_err(std::io::Error::other).and_then(|r| r) {
        eprintln!("A plan's compiled dependencies were not kept: {e}");
    }
}

/// Throws away what a sealed plan compiled, so that [`land`] does not keep it
/// for the plans after it. They may run outside a seal, and a program it left
/// there shows in no diff. Call it once nothing of the plan's is running.
pub async fn discard_sealed_build(
    city_root: &Path,
    workspace: &Workspace,
) -> Result<(), WorktreeError> {
    let _alone = SEED.write().await;
    reclaim_plan_target(city_root, workspace).await
}

/// Removes plan targets left by worktrees that are already gone. Active plans
/// keep their matching `<city>/.kingdom/<id>` directory and are untouched.
async fn prune_orphaned_plan_targets(city_root: &Path) -> Result<usize, WorktreeError> {
    // A copy being made has a name of its own, which looks like an orphan's.
    let no_copies = SEED.write().await;
    let root = city_root.to_path_buf();
    let targets = root.join("target/plans");
    let shown = targets.clone();
    tokio::task::spawn_blocking(move || -> std::io::Result<usize> {
        let _no_copies = no_copies;
        let entries = match crate::disk::read_dir(&targets) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error),
        };

        let mut removed = 0;
        for (name, entry) in entries {
            if !entry.is_dir || entry.is_symlink {
                continue;
            }
            if crate::disk::found(root.join(WORKTREE_DIR).join(&name))? {
                continue;
            }
            remove_plan_target_sync(targets.join(&name))?;
            removed += 1;
        }
        Ok(removed)
    })
    .await
    .map_err(|error| {
        WorktreeError::BuildArtifacts(shown.clone(), std::io::Error::other(error.to_string()))
    })?
    .map_err(|error| WorktreeError::BuildArtifacts(shown, error))
}

fn remove_plan_target_sync(path: PathBuf) -> std::io::Result<()> {
    match crate::disk::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// How many `-2`, `-3`, ... suffixes to try before falling back to the uuid.
///
/// Small on purpose. Past a handful of identically-named plans the number has
/// stopped being informative anyway, and the point of the bound is that a
/// prompt can never be refused merely for resembling an earlier one.
const MAX_ATTEMPTS: u32 = 20;

/// Cuts a fresh worktree at `from`, on a branch named after the plan.
///
/// Names collide routinely -- "fix the tests" twice in one afternoon is the
/// ordinary case, not the exotic one -- so a taken name is walked past rather
/// than reported. The uuid is kept as the last resort: an ugly branch name is a
/// far better outcome than a refused prompt, and it is also what happens for a
/// prompt with no ASCII in it at all, where every plan would otherwise be
/// fighting over `kingdom/plan`.
async fn fresh_branch_at(
    city_root: &Path,
    slug: &str,
    id: &str,
    dir_arg: &str,
    from: &str,
) -> Result<String, WorktreeError> {
    let taken = branches(city_root).await;

    let candidates = (1..=MAX_ATTEMPTS)
        .map(|n| match n {
            1 => format!("{BRANCH_PREFIX}{slug}"),
            n => format!("{BRANCH_PREFIX}{slug}-{n}"),
        })
        // Asking git first keeps the common case to a single `worktree add`.
        // It is not a guarantee -- another plan could take the name between the
        // listing and the add -- which is why the add's own refusal below is
        // still what actually decides.
        .filter(|b| !taken.contains(b))
        .chain(std::iter::once(format!("{BRANCH_PREFIX}{id}")));

    let mut last = None;
    for branch in candidates {
        let args = native_ops::fresh_worktree(&branch, dir_arg, from);
        match git(city_root, &args).await {
            Ok(_) => return Ok(branch),
            // Only a name clash is worth another attempt. Anything else -- a
            // repo we cannot write, a missing HEAD -- would fail identically for
            // every candidate, so retrying would only bury git's own words under
            // twenty repetitions of them.
            Err(e) if is_name_clash(&e) => last = Some(e),
            Err(e) => return Err(e),
        }
    }

    Err(last.unwrap_or_else(|| {
        WorktreeError::Git(format!("could not find a free branch name for {slug}"))
    }))
}

/// Whether git refused because the branch name is already taken.
///
/// Matched on the message because git offers no distinct exit code for it. The
/// cost of a wrong match is bounded both ways: a false positive tries the next
/// name and reports the same error if that fails too, and a false negative
/// surfaces git's refusal verbatim, which is what would have happened anyway.
fn is_name_clash(e: &WorktreeError) -> bool {
    let WorktreeError::Git(message) = e else {
        return false;
    };
    let message = message.to_lowercase();
    message.contains("already exists") || message.contains("already used by worktree")
}

/// Fetches a pull request and checks it out into a worktree of its own, on a
/// scratch branch named `slug` -- `pr-N-review` or `pr-N-fix`.
///
/// # Why a ref of our own rather than `FETCH_HEAD`
///
/// `FETCH_HEAD` is one file per repository. Two reviews starting at once --
/// the ordinary case for a user with a queue of pull requests -- would each
/// fetch into it and each check out whichever landed last. A uniquely named
/// ref under `refs/kingdom/` cannot be raced, and it is deleted the moment the
/// worktree's own branch holds the commit.
///
/// `pull/N/head` lives on the *base* repository, so a pull request from a fork
/// checks out exactly the same way and needs no remote for the fork.
///
/// The base branch is fetched too, best-effort, so the changes drawer can diff
/// against the remote's view of it -- which is what GitHub shows -- rather
/// than against a local copy that may be days stale.
async fn pull_request_branch(
    city_root: &Path,
    pr: &factory_core::PullRequestRef,
    slug: &str,
    id: &str,
    dir_arg: &str,
) -> Result<String, WorktreeError> {
    let scratch = format!("refs/kingdom/fetch/{id}");
    let spec = format!("+pull/{}/head:{scratch}", pr.number);
    git(city_root, &["fetch", "--no-tags", &pr.remote, &spec]).await?;
    let _ = git(city_root, &["fetch", "--no-tags", &pr.remote, &pr.base]).await;

    // If somebody pushed since the user looked, the fetched tip wins: the
    // review is of what is actually there, and `prepare` records it.
    let result = fresh_branch_at(city_root, slug, id, dir_arg, &scratch).await;
    let _ = git(city_root, &["update-ref", "-d", &scratch]).await;
    result
}

/// Moves a review's checkout to the pull request's new tip, `sha`.
///
/// Only for a review: its checkout holds no work, so a detached checkout of
/// the new commit loses nothing. Refused if the fetched tip is not `sha`, so
/// the record and the checkout cannot disagree.
pub async fn advance_review(
    dir: &Path,
    pr: &factory_core::PullRequestRef,
    sha: &str,
) -> Result<(), WorktreeError> {
    let spec = format!("pull/{}/head", pr.number);
    git(dir, &["fetch", "--no-tags", &pr.remote, &spec]).await?;
    let tip = git(dir, &["rev-parse", "FETCH_HEAD"]).await?;
    if tip.trim() != sha {
        return Err(WorktreeError::Git(format!(
            "GitHub said the tip is {sha}, but fetching gave {}",
            tip.trim()
        )));
    }
    free_index(dir).await?;
    git(dir, &["reset", "--hard", sha]).await?;
    Ok(())
}

/// What became of an attempt to finish a plan.
///
/// A refusal is **not** an `Err`. git declining to merge -- a conflict, a dirty
/// tree, the wrong branch checked out -- is a real event in the plan's life and
/// belongs in the plan's log, where the user is already looking. `Err` is kept
/// for the server being unable to do the work at all.
///
/// The two refusals are split by **whose move it is next**, which is the only
/// question the conversation asks of them. Kingdom declining to try is the
/// user's to settle; git trying and failing is work, and work is what an agent
/// is for.
pub enum Finish {
    /// It is done. The plan settles with this outcome.
    Settled(Outcome),
    /// Work was landed or preserved, but something after it needs the user:
    /// cleanup could not finish, or git could not put his uncommitted edits
    /// back over what landed.
    CleanupPending(Outcome, String),
    /// It could not be done, in words worth showing verbatim. The plan keeps
    /// whatever status it had, because nothing about it has changed.
    Refused(String),
    /// git attempted the merge and declined: the branch has diverged from its
    /// base. Like [`Finish::Refused`] in every respect that touches disk --
    /// the merge is aborted and the plan keeps its status -- and different in
    /// exactly one: this one names a job, so the conversation can offer to send the
    /// agent after the latest base branch rather than leaving the user to type
    /// the request himself.
    Diverged(String),
}

/// Lands a plan's work on the branch its workspace was cut from.
///
/// `message` is the one commit the work lands as -- the plan's title. It is the
/// user's commit in the user's history, so it reads like one he wrote: no
/// branch name, nothing saying which tool made it, and no merge commit unless
/// the base and its upstream have parted (see [`join`]).
///
/// Every failure stops the whole thing and leaves the city exactly as it was:
/// the work is squashed and rebased inside the plan's own worktree, and the
/// city only ever sees a fast-forward, so there is never a half-merged working
/// tree for the user to discover later.
pub async fn merge(
    city_root: &Path,
    workspace: &Workspace,
    message: &str,
) -> Result<Finish, WorktreeError> {
    // A review is never landed by Kingdom. The pull request is somebody's
    // proposal to the project, and merging it is a decision the user makes on
    // GitHub, where the people who wrote it can see it made. The conversation
    // never offers this, but the blast radius is his own branch, so the guard
    // lives here as well.
    if let Some(pr) = workspace.mode.pull_request() {
        return Ok(Finish::Refused(format!(
            "This plan is a review of pull request #{}, and Kingdom does not merge \
             pull requests. Merge it on GitHub if the findings say it is ready, then \
             close this review.",
            pr.number
        )));
    }

    // A fix lands on the pull request, not on any branch of the user's.
    if workspace.mode.fixing().is_some() {
        return push_fix(city_root, workspace, message).await;
    }

    // Working in place, there is nothing to merge -- the work is already in the
    // folder. Saying so plainly beats pretending to merge (a lie) or refusing
    // (a plan the user cannot close).
    match ready_to_land(city_root, workspace, message).await? {
        Ready::Land { commit, .. } => land(city_root, workspace, &commit).await,
        Ready::InPlace(outcome) => Ok(Finish::Settled(outcome)),
        Ready::Refused(why) => Ok(Finish::Refused(why)),
        Ready::Diverged(why) => Ok(Finish::Diverged(why)),
    }
}

/// Whether a plan's work can land, once it has been made one commit on top of
/// its base -- the first half of [`merge`].
///
/// Split out so the factory can re-run its checks on exactly the commit that
/// will land, between this and [`land`].
pub enum Ready {
    /// One commit on top of the base, which is checked out: [`land`] it.
    /// `rebased` says whether the base had moved, so the work was replayed
    /// onto commits it was never checked against. When it is false the tree
    /// that lands is the tree that was built and verified.
    Land {
        rebased: bool,
        /// Pin the revision before checks run rather than merging a moving branch.
        commit: String,
    },
    /// Working in place: there is nothing to land, it is already there.
    InPlace(Outcome),
    Refused(String),
    Diverged(String),
}

/// Never let Git discover the parent repository from a partially removed
/// checkout. In particular, retrying after a lost response must not run
/// `git add -A` against the user's own staged changes.
async fn checked_worktree(workspace: &Workspace) -> Result<&Path, WorktreeError> {
    let tree = Path::new(&workspace.path);
    if !look(&tree.join(".git"))?.is_some_and(|m| m.is_file)
        || git(tree, &["symbolic-ref", "--quiet", "HEAD"])
            .await?
            .trim()
            != format!(
                "refs/heads/{}",
                workspace.branch.as_deref().unwrap_or_default()
            )
    {
        return Err(WorktreeError::Git(format!(
            "The recorded worktree or branch at {} is no longer there. Check the project history before retrying.",
            workspace.path
        )));
    }
    Ok(tree)
}

/// Squashes an isolated plan's work onto the tip of its base, and checks the
/// base is what the project has checked out. Changes nothing in the project.
pub async fn ready_to_land(
    city_root: &Path,
    workspace: &Workspace,
    message: &str,
) -> Result<Ready, WorktreeError> {
    if workspace.branch.is_none() || !workspace.is_isolated() {
        return Ok(Ready::InPlace(Outcome::Merged {
            commit: head_of(city_root).await.unwrap_or_default(),
            into: "this folder".to_string(),
        }));
    }

    let Some(base) = workspace.base.as_deref() else {
        return Ok(Ready::Refused(
            "This plan does not record which branch it was cut from, so there is \
             nowhere certain to merge it. Merge it by hand."
                .to_string(),
        ));
    };

    // Merging requires the base branch to be the one checked out here. Checking
    // it out ourselves would move the user's working copy out from under him --
    // precisely the collision this product exists to prevent.
    let on = git(city_root, &["rev-parse", "--abbrev-ref", "HEAD"])
        .await?
        .trim()
        .to_string();
    if on != base {
        return Ok(Ready::Refused(format!(
            "This plan was cut from {base}, but {} has {on} checked out. \
             Switch back to {base} and try again.",
            city_root.file_name().unwrap_or_default().to_string_lossy(),
        )));
    }

    let worktree = checked_worktree(workspace).await?;
    free_index(worktree).await?;
    let squashed = match absorbed_upstream(worktree, workspace, base, "HEAD").await {
        // `base` is only behind, so it moves forward over upstream's commits.
        Some(upstream) if is_ancestor(worktree, base, &upstream).await => {
            squash_onto(worktree, &upstream, workspace.cut_at.as_deref(), message).await?
        }
        Some(upstream) => join(worktree, base, &upstream, message).await?,
        None => squash_onto(worktree, base, workspace.cut_at.as_deref(), message).await?,
    };
    match squashed {
        Squash::Diverged(why) => Ok(Ready::Diverged(why)),
        Squash::Ready { rebased } => Ok(Ready::Land {
            rebased,
            commit: head_of(worktree).await?,
        }),
    }
}

/// Moves the base forward to a plan's work, which [`ready_to_land`] has just
/// made ready, and removes the plan's worktree and branch -- the second half
/// of [`merge`].
pub async fn land(
    city_root: &Path,
    workspace: &Workspace,
    expected: &str,
) -> Result<Finish, WorktreeError> {
    let (Some(branch), Some(base)) = (workspace.branch.as_deref(), workspace.base.as_deref())
    else {
        return Ok(Finish::Refused(
            "This plan has no branch and base to land.".to_string(),
        ));
    };

    let tree = checked_worktree(workspace).await?;
    if head_of(tree).await? != expected {
        return Ok(Finish::Refused(
            "The order changed during verification. Verify it again before landing.".into(),
        ));
    }

    // Verification can take minutes. Git merges into the current checkout,
    // not necessarily the branch we saw when preparing the order.
    let destination = format!("refs/heads/{base}");
    let on_base = async || -> Result<bool, WorktreeError> {
        let head = git(city_root, &["rev-parse", "--symbolic-full-name", "HEAD"]).await?;
        Ok(head.trim() == destination)
    };
    if on_base().await? {
        if let Some(why) = checkout_in_the_way(city_root, base, expected).await? {
            return Ok(Finish::Refused(why));
        }
    }
    keep_dependencies(city_root, workspace).await;
    reclaim_plan_target(city_root, workspace).await?;

    if !on_base().await? {
        return Ok(Finish::Refused(format!(
            "The project is no longer on {base}. Switch back to {base} and try again."
        )));
    }

    let unrestored = match fast_forward(city_root, base, expected).await? {
        Forward::Moved { unrestored } => unrestored,
        Forward::Refused(why) => return Ok(Finish::Refused(why)),
    };

    // The fast-forward has already happened. A file held open on Windows,
    // for example, can still prevent Git from removing the checkout. Never
    // report this as a refused merge or retry the landing. Keep the branch
    // if its worktree could not be removed, and only ever delete with -d.
    let outcome = Outcome::Merged {
        commit: expected.to_string(),
        into: base.to_string(),
    };
    let cleanup = async {
        remove_worktree(city_root, &workspace.path).await?;
        git(city_root, &["branch", "-d", branch]).await
    }
    .await;
    let unclean = cleanup.err().map(|e| format!(
        "The commit landed on {base}. Cleanup is incomplete for {} (branch {branch}): {e}. Check the worktree and branch before removing either. Do not merge again.",
        workspace.path
    ));
    let warnings: Vec<String> = unrestored.into_iter().chain(unclean).collect();
    Ok(if warnings.is_empty() {
        Finish::Settled(outcome)
    } else {
        Finish::CleanupPending(outcome, warnings.join("\n\n"))
    })
}

/// What [`fast_forward`] did to the base.
enum Forward {
    /// It is at the plan's commit. `unrestored` says which of the user's edits
    /// git could not put back, and where it kept them.
    Moved {
        unrestored: Option<String>,
    },
    Refused(String),
}

/// Moves `base`, which is checked out, forward to `expected`.
///
/// Only ever a fast-forward: [`ready_to_land`] put the plan's one commit on
/// top of `base`. `--autostash` sets the user's own uncommitted edits aside and
/// puts them back, so an edit elsewhere in a file the plan touched does not
/// stop the landing. Git exits 0 even when putting them back conflicts, so the
/// checkout is read afterwards. [`checkout_in_the_way`] refuses that before it
/// happens; this catches an edit saved in between, or a git too old to ask.
async fn fast_forward(
    city_root: &Path,
    base: &str,
    expected: &str,
) -> Result<Forward, WorktreeError> {
    let before = autostashes(city_root).await;
    let merged = git(
        city_root,
        &["merge", "--ff-only", "--autostash", "--quiet", expected],
    )
    .await;

    let files = unmerged_files(city_root).await.unwrap_or_default();
    let kept: Vec<String> = autostashes(city_root)
        .await
        .into_iter()
        .filter(|a| !before.iter().any(|b| b.commit == a.commit))
        .map(|a| a.shown)
        .collect();
    let mut unrestored = String::new();
    if !files.is_empty() || !kept.is_empty() {
        unrestored.push_str("Git could not put your uncommitted edits back cleanly.");
        if !files.is_empty() {
            unrestored.push_str(&format!(" Files left in conflict: {}.", files.join(", ")));
        }
        if !kept.is_empty() {
            unrestored.push_str(&format!(" Your edits are kept in {}.", kept.join(", ")));
        }
        unrestored.push_str(" Sort them out before the next order lands.");
    }

    // Check the named ref, not HEAD: it may now identify a different branch.
    let destination = format!("refs/heads/{base}");
    let at = git(city_root, &["rev-parse", "--verify", &destination]).await?;
    if at.trim() == expected {
        return Ok(Forward::Moved {
            unrestored: (!unrestored.is_empty())
                .then(|| format!("The commit landed on {base}. {unrestored}")),
        });
    }
    let why = match merged {
        Err(e) => format!(
            "The work is ready to land on {base}, but git would not move {base} \
             forward in your checkout: {e}"
        ),
        Ok(_) => format!("Git completed but {base} is not at {expected}. Check the project history before retrying. The order worktree was kept."),
    };
    Ok(Forward::Refused(
        format!("{why}\n\n{unrestored}").trim_end().to_string(),
    ))
}

/// Why landing `expected` would leave the user's checkout conflicted, if it
/// would. Nothing in the checkout or its stash list changes to find out.
///
/// `None` is not a promise: where git cannot say, [`fast_forward`] still looks
/// at what it left behind.
async fn checkout_in_the_way(
    city_root: &Path,
    base: &str,
    expected: &str,
) -> Result<Option<String>, WorktreeError> {
    let files = unmerged_files(city_root).await?;
    if !files.is_empty() {
        let mut why = format!(
            "The work is ready to land on {base}, but your checkout has files with \
             unresolved conflicts: {}. An earlier landing or merge may have left them.",
            files.join(", ")
        );
        let kept: Vec<String> = autostashes(city_root)
            .await
            .into_iter()
            .map(|a| a.shown)
            .collect();
        if !kept.is_empty() {
            why.push_str(&format!(
                " Edits git set aside and did not put back are in {}.",
                kept.join(", ")
            ));
        }
        why.push_str(" Resolve the files, then ship again.");
        return Ok(Some(why));
    }

    // A base that has moved on is refused by the merge itself, and the user's
    // commits there must not be reported as uncommitted edits.
    if git(
        city_root,
        &["merge-base", "--is-ancestor", "HEAD", expected],
    )
    .await
    .is_err()
    {
        return Ok(None);
    }
    // The user's edits as a commit nothing points at, or nothing when there
    // are none. Git refuses for a state the merge refuses too.
    let edits = git(city_root, &["stash", "create"])
        .await
        .unwrap_or_default();
    let edits = edits.trim();
    if edits.is_empty() {
        return Ok(None);
    }
    // Exits 1 for a conflict, which is the answer wanted here: the tree, then
    // each conflicting file. A failure prints nothing.
    let merged = crate::disk::git(
        city_root,
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
            expected,
            edits,
        ],
    )
    .await
    .map_err(|e| WorktreeError::Spawn(e.to_string()))?;
    let files: Vec<String> = nul_separated(&merged.text()).skip(1).collect();
    if merged.success || files.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!(
        "The work is ready to land on {base}, but it conflicts with your uncommitted \
         edits in {}. Nothing in your checkout was touched. Commit, stash \
         or undo those edits, then ship again.",
        files.join(", ")
    )))
}

fn nul_separated(out: &str) -> impl Iterator<Item = String> + '_ {
    out.split('\0').filter(|s| !s.is_empty()).map(String::from)
}

/// The files a checkout holds unresolved conflicts in.
async fn unmerged_files(repo: &Path) -> Result<Vec<String>, WorktreeError> {
    let out = git(repo, &["diff", "--name-only", "--diff-filter=U", "-z"]).await?;
    Ok(nul_separated(&out).collect())
}

/// Edits an earlier `--autostash` could not put back.
struct Autostash {
    commit: String,
    /// Its stash name and when it was made.
    shown: String,
}

/// The autostashes in a repository's stash list, newest first.
async fn autostashes(repo: &Path) -> Vec<Autostash> {
    let list = git(repo, &["stash", "list", "--format=%H %ci %gs"])
        .await
        .unwrap_or_default();
    // Counted here because `%gd` shows a date under some users' `log.date`.
    list.lines()
        .enumerate()
        .filter_map(|(n, line)| {
            let (commit, rest) = line.split_once(' ')?;
            let made = rest.strip_suffix("autostash")?.trim_end();
            let made = made.get(.."2026-01-01 00:00:00 +0000".len())?;
            Some(Autostash {
                commit: commit.to_string(),
                shown: format!("stash@{{{n}}} ({made})"),
            })
        })
        .collect()
}

/// What [`squash_onto`] left behind.
enum Squash {
    /// The worktree's branch is now at most one commit, sitting on `upstream`.
    /// `rebased` is true when `upstream` had moved and the work was replayed.
    Ready { rebased: bool },
    /// Replaying the work onto `upstream` conflicted. The rebase was aborted,
    /// so the worktree holds the work as one commit on its old base.
    Diverged(String),
}

/// Where a plan's own work begins in its worktree: the last commit in its
/// history that is somebody else's.
///
/// Usually that is the last commit it shares with `upstream`. But `upstream`
/// may have been reset since the work was `cut_at` a commit it no longer has,
/// and that commit is not the plan's work either (WO-541).
async fn start_of_work(
    worktree: &Path,
    upstream: &str,
    cut_at: Option<&str>,
) -> Result<String, WorktreeError> {
    let shared = git(worktree, &["merge-base", "HEAD", upstream]).await?;
    let shared = shared.trim().to_string();
    // An agent that rebased its branch left the commit behind.
    let Some(cut_at) = cut_at else {
        return Ok(shared);
    };
    if !is_ancestor(worktree, cut_at, "HEAD").await || is_ancestor(worktree, cut_at, &shared).await
    {
        return Ok(shared);
    }
    if is_ancestor(worktree, &shared, cut_at).await {
        return Ok(cut_at.to_string());
    }
    // The work was brought up to date with the new `upstream` by a merge, so it
    // holds both. Neither is its own, and nor is what joining them makes.
    let Ok(tree) = git(worktree, &["merge-tree", "--write-tree", cut_at, &shared]).await else {
        return Ok(shared);
    };
    let args = [
        "commit-tree",
        tree.trim(),
        "-p",
        cut_at,
        "-p",
        &shared,
        "-m",
        "Start",
    ];
    Ok(git(worktree, &args).await?.trim().to_string())
}

/// Makes a plan's work one commit, titled `message`, on top of `upstream`.
/// `cut_at` is the commit the work was cut from, where that is known: nothing
/// up to it is taken along (see [`start_of_work`]).
///
/// Done entirely inside the plan's own worktree, which is the point: the
/// user's checkout is never the one left mid-rebase. `upstream` is anything
/// git can resolve -- a branch, a sha, a scratch ref.
///
/// # Why squash
///
/// The agent commits as it goes, under whatever messages it likes, and its
/// branch may carry merges of the base it was told to catch up with. None of
/// that is history the user wrote. One commit per plan, named for the plan, is
/// what makes "what did that plan land?" answerable afterwards -- the job the
/// old `--no-ff` merge commit did, without the merge.
///
/// # Why not `git merge --squash` in the city
///
/// Measured: it folds whatever the user has *staged* in his own checkout into
/// the plan's commit. Rebasing here and fast-forwarding there cannot.
async fn squash_onto(
    worktree: &Path,
    upstream: &str,
    cut_at: Option<&str>,
    message: &str,
) -> Result<Squash, WorktreeError> {
    commit_pending(worktree, message).await?;

    let fork = start_of_work(worktree, upstream, cut_at).await?;
    let ahead = git(worktree, &["rev-list", "--count", &format!("{fork}..HEAD")])
        .await?
        .trim()
        .parse::<u64>()
        .unwrap_or(0);
    if ahead > 0 {
        git(worktree, &["reset", "--soft", &fork]).await?;
        // Commits that undo each other net to nothing, and nothing is not a
        // commit worth making.
        let staged = git(worktree, &["diff", "--cached", "--name-only"]).await?;
        if !staged.trim().is_empty() {
            git(worktree, &["commit", "--quiet", "-m", message]).await?;
        }
    }

    let tip = git(worktree, &["rev-parse", upstream]).await?;
    if tip.trim() == fork {
        return Ok(Squash::Ready { rebased: false });
    }

    let args = ["rebase", "--quiet", "--onto", upstream, &fork];
    if let Err(e) = git(worktree, &args).await {
        return conflicted(worktree, "rebase", e).await;
    }
    Ok(Squash::Ready { rebased: true })
}

/// Makes a plan's work one commit on both `base` and `upstream`, each of which
/// has commits the other lacks, where the work already contains `upstream`.
///
/// The one landing that is a merge commit. On `base` alone, a single commit
/// would claim upstream's changes as the plan's and leave `base` still behind
/// the commits they came from.
async fn join(
    worktree: &Path,
    base: &str,
    upstream: &str,
    message: &str,
) -> Result<Squash, WorktreeError> {
    commit_pending(worktree, message).await?;
    // One commit throughout. If `base` moved after the merge, naming it as a
    // parent would claim changes this tree lacks, and so undo them.
    let base = git(worktree, &["rev-parse", "--verify", base]).await?;
    let base = base.trim();
    let moved = !is_ancestor(worktree, base, "HEAD").await;
    if moved {
        if let Err(e) = git(worktree, &["merge", "--no-edit", "--quiet", base]).await {
            return conflicted(worktree, "merge", e).await;
        }
    }
    let args = [
        "commit-tree",
        "HEAD^{tree}",
        "-p",
        base,
        "-p",
        upstream,
        "-m",
        message,
    ];
    let joined = git(worktree, &args).await?;
    git(worktree, &["reset", "--soft", joined.trim()]).await?;
    // `commit-tree` neither signs nor runs the project's hooks; every other
    // landing does.
    git(worktree, &["commit", "--amend", "--quiet", "-m", message]).await?;
    Ok(Squash::Ready { rebased: moved })
}

/// Abandons a `rebase` or `merge` that failed with `e`, naming what conflicted.
/// `Err` when it never started because of a lock, which no agent can resolve.
async fn conflicted(
    worktree: &Path,
    doing: &str,
    e: WorktreeError,
) -> Result<Squash, WorktreeError> {
    let conflicts = git(worktree, &["diff", "--name-only", "--diff-filter=U"])
        .await
        .unwrap_or_default();
    let _ = git(worktree, &[doing, "--abort"]).await;

    let mut refusal = e.to_string();
    let paths: Vec<&str> = conflicts
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if paths.is_empty() && refusal.contains("index.lock") {
        return Err(e);
    }
    if !paths.is_empty() {
        refusal.push_str("\n\nConflicting files:\n");
        for path in paths {
            refusal.push_str(&format!("  {path}\n"));
        }
    }
    Ok(Squash::Diverged(refusal))
}

/// Brings a fix up to date with its pull request before it is pushed.
///
/// A fix that merged the base in -- what Ship asks for when the pull request
/// conflicts -- keeps that merge: squashing or rebasing it flat leaves the base
/// out of the branch's history, and GitHub sees the same conflict again
/// (WO-160). Such a fix is pushed as it is, with the pull request's tip merged
/// in if somebody pushed meanwhile. Any other fix is squashed as before.
///
/// `head` is the pull request's own branch. That merge is named for it, because
/// git's own message would name `upstream` and the plan's branch on GitHub.
async fn onto_pull_request(
    worktree: &Path,
    upstream: &str,
    head: &str,
    message: &str,
) -> Result<Squash, WorktreeError> {
    commit_pending(worktree, message).await?;
    let merges = git(
        worktree,
        &[
            "rev-list",
            "--merges",
            "--count",
            &format!("{upstream}..HEAD"),
        ],
    )
    .await?;
    if merges.trim().parse::<u64>().unwrap_or(0) == 0 {
        return squash_onto(worktree, upstream, None, message).await;
    }
    if is_ancestor(worktree, upstream, "HEAD").await {
        return Ok(Squash::Ready { rebased: false });
    }
    let merged = format!("Merge branch '{head}'");
    if let Err(e) = git(worktree, &["merge", "--quiet", "-m", &merged, upstream]).await {
        return conflicted(worktree, "merge", e).await;
    }
    Ok(Squash::Ready { rebased: true })
}

/// Whether `ancestor` is already in `of`'s history.
async fn is_ancestor(repo: &Path, ancestor: &str, of: &str) -> bool {
    git(repo, &["merge-base", "--is-ancestor", ancestor, of])
        .await
        .is_ok()
}

/// How long a push may take before the user is told GitHub did not answer.
const PUSH_PATIENCE: Duration = Duration::from_secs(120);

/// Commits a fix plan's work and pushes it to its pull request's branch.
///
/// The one place Kingdom writes to GitHub, and it does so the way the user
/// would from a terminal: plain `git push` with his own credentials, **never
/// forced**. If somebody pushed to the pull request while the fix was being
/// made, the work is replayed onto their tip first; if that conflicts, it is a
/// [`Finish::Diverged`] the agent can be sent to settle, exactly like a local
/// merge.
///
/// Anything GitHub refuses for want of permission is a [`Finish::Refused`] that
/// says so, and the plan stays where it is -- the work is not lost because a
/// push was not allowed.
pub async fn push_fix(
    city_root: &Path,
    workspace: &Workspace,
    message: &str,
) -> Result<Finish, WorktreeError> {
    let Some(pr) = workspace.mode.fixing() else {
        return Ok(Finish::Refused(
            "This plan is not fixing a pull request, so there is nothing to push it to."
                .to_string(),
        ));
    };
    if let Some(why) = pr.unpushable() {
        return Ok(Finish::Refused(why));
    }
    let worktree = PathBuf::from(&workspace.path);
    if !look(&worktree)?.is_some_and(|m| m.is_dir) {
        return Ok(Finish::Refused(format!(
            "This plan's checkout at {} is gone, so there is nothing to push.",
            workspace.path
        )));
    }

    free_index(&worktree).await?;

    let target = match push_target(city_root, pr).await {
        Ok(target) => target,
        Err(why) => {
            return Ok(Finish::Refused(format!(
                "{why} so the fix was not pushed. Push it to `{}` by hand from {}.",
                pr.head, workspace.path
            )))
        }
    };

    // The pull request as it stands now, which may be ahead of what was
    // checked out. A scratch ref for `review_branch`'s reason.
    let scratch = format!(
        "refs/kingdom/fetch/{}",
        workspace.id.as_deref().unwrap_or("fix")
    );
    let spec = format!("+pull/{}/head:{scratch}", pr.number);
    if let Err(e) = git(city_root, &["fetch", "--no-tags", &pr.remote, &spec]).await {
        return Ok(Finish::Refused(format!(
            "Could not read pull request #{} from {} before pushing, so nothing was \
             pushed: {e}",
            pr.number, pr.remote
        )));
    }
    let squashed = onto_pull_request(&worktree, &scratch, &pr.head, message).await;
    let tip = git(city_root, &["rev-parse", &scratch])
        .await
        .map(|t| t.trim().to_string());
    let _ = git(city_root, &["update-ref", "-d", &scratch]).await;
    if let Squash::Diverged(why) = squashed? {
        return Ok(Finish::Diverged(format!(
            "Pull request #{} has moved on since this fix began, and the fix does not \
             apply cleanly on top of it.\n\n{why}",
            pr.number
        )));
    }

    let commit = head_of(&worktree).await?;
    if tip.as_deref().is_ok_and(|t| *t == commit) {
        return Ok(Finish::Refused(
            "This plan changed nothing, so there is nothing to push. Archive it instead."
                .to_string(),
        ));
    }

    // Reclaim before pushing: if cleanup fails, the work stays retryable.
    // Cleaning after a successful push would turn a retry into a misleading
    // "nothing to push" result.
    reclaim_plan_target(city_root, workspace).await?;

    let refspec = format!("HEAD:refs/heads/{}", pr.head);
    if let Err(said) = push(&worktree, &target, &refspec).await {
        return Ok(push_refusal(pr, &said));
    }

    // Pushed, so the checkout is done with. `-D`: the scratch branch was never
    // merged anywhere local, and its commit is safely on GitHub.
    remove_worktree(city_root, &workspace.path).await?;
    if let Some(branch) = workspace
        .branch
        .as_deref()
        .filter(|b| b.starts_with(BRANCH_PREFIX))
    {
        let _ = git(city_root, &["branch", "-D", branch]).await;
    }

    Ok(Finish::Settled(Outcome::Pushed {
        number: pr.number,
        branch: pr.head.clone(),
        commit,
    }))
}

/// Where a push to `pr`'s branch goes. A pull request from this repository
/// pushes to the remote it was fetched from; one from a fork pushes to the
/// fork, spelled the way the user's remote is so his credentials answer for it.
async fn push_target(
    city_root: &Path,
    pr: &factory_core::PullRequestRef,
) -> Result<String, String> {
    if !pr.from_fork {
        return Ok(pr.remote.clone());
    }
    let url = git(city_root, &["remote", "get-url", &pr.remote])
        .await
        .map(|u| u.trim().to_string())
        .unwrap_or_default();
    pr.head_repository
        .as_deref()
        .and_then(|repo| crate::github::fork_url(&url, repo))
        .ok_or_else(|| {
            format!(
                "Pull request #{} comes from a fork, and the factory could not work out \
                 where that fork is,",
                pr.number
            )
        })
}

/// What [`catch_up_pull_request`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum CatchUp {
    /// The base merged in cleanly and the result was pushed to the branch,
    /// which is now at this commit.
    Pushed(String),
    /// The base conflicts with the branch on these files; nothing was pushed.
    Conflicts(Vec<String>),
    /// It could not be tried, and why.
    Refused(String),
}

/// Brings pull request `pr`'s branch up to date with `base` by merging the
/// base into it, in a scratch checkout, and pushing the merge with a plain
/// `git push` -- never a rebase, so nobody's history is rewritten and no push
/// is ever forced. A conflict is aborted and named, leaving nothing behind.
pub async fn catch_up_pull_request(
    city_root: &Path,
    pr: &factory_core::PullRequestRef,
    base: &str,
    scratch_name: &str,
) -> Result<CatchUp, WorktreeError> {
    if let Some(why) = pr.unpushable() {
        return Ok(CatchUp::Refused(why));
    }
    let target = match push_target(city_root, pr).await {
        Ok(t) => t,
        Err(why) => return Ok(CatchUp::Refused(format!("{why} so it was not updated."))),
    };
    let head_ref = format!("refs/kingdom/catch-up/{scratch_name}/head");
    let base_ref = format!("refs/kingdom/catch-up/{scratch_name}/base");
    let fetched = git(
        city_root,
        &[
            "fetch",
            "--no-tags",
            &pr.remote,
            &format!("+pull/{}/head:{head_ref}", pr.number),
            &format!("+refs/heads/{base}:{base_ref}"),
        ],
    )
    .await;
    if let Err(e) = fetched {
        return Ok(CatchUp::Refused(format!(
            "Could not read #{} and {base} from {}: {e}",
            pr.number, pr.remote
        )));
    }
    let checkout = city_root
        .join(WORKTREE_DIR)
        .join(format!("catch-up-{scratch_name}"));
    let path = checkout.to_string_lossy().to_string();
    let _ = remove_worktree(city_root, &path).await;
    let result = async {
        git(
            city_root,
            &["worktree", "add", "--detach", "--quiet", &path, &head_ref],
        )
        .await?;
        if is_ancestor(&checkout, &base_ref, "HEAD").await {
            return Ok(CatchUp::Pushed(head_of(&checkout).await?));
        }
        let message = format!("Merge {base} into {}", pr.head);
        if git(
            &checkout,
            &["merge", "--no-edit", "-m", &message, &base_ref],
        )
        .await
        .is_err()
        {
            let conflicts = git(&checkout, &["diff", "--name-only", "--diff-filter=U"])
                .await
                .unwrap_or_default();
            let _ = git(&checkout, &["merge", "--abort"]).await;
            return Ok(CatchUp::Conflicts(
                conflicts
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(String::from)
                    .collect(),
            ));
        }
        let refspec = format!("HEAD:refs/heads/{}", pr.head);
        Ok(match push(&checkout, &target, &refspec).await {
            Ok(()) => CatchUp::Pushed(head_of(&checkout).await?),
            Err(said) => CatchUp::Refused(format!(
                "Merging {base} into `{}` worked, but the push was refused:\n{said}",
                pr.head
            )),
        })
    }
    .await;
    let _ = remove_worktree(city_root, &path).await;
    let _ = git(city_root, &["update-ref", "-d", &head_ref]).await;
    let _ = git(city_root, &["update-ref", "-d", &base_ref]).await;
    result
}

/// Where a shipped commit ended up on GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Published {
    /// On `origin`'s default branch, as this commit.
    Default { branch: String, commit: String },
    /// The default branch refused a direct push; the work is on this new
    /// branch instead, waiting for a pull request.
    Branch { branch: String, base: String },
}

/// Publishes one shipped `commit` to `origin`, on top of origin's **default**
/// branch and never on whatever branch the project happens to have checked
/// out. Only this commit's change travels: if origin has moved, or the commit
/// was made on a stale branch, it is cherry-picked onto origin's tip in a
/// throwaway worktree. The default branch is pushed (never forced). If that is
/// refused, as on a protected branch, it is pushed to `fallback` instead.
pub async fn publish_commit(
    city_root: &Path,
    commit: &str,
    fallback: &str,
) -> Result<Published, String> {
    let e = |e: WorktreeError| e.to_string();
    git(city_root, &["fetch", "-q", "origin"])
        .await
        .map_err(e)?;
    let base = default_branch(city_root).await?;
    let tip = format!("refs/remotes/origin/{base}");
    let parent = git(city_root, &["rev-parse", &format!("{commit}^")])
        .await
        .map_err(e)?;
    let origin_tip = git(city_root, &["rev-parse", &tip]).await.map_err(e)?;
    let target = if parent.trim() == origin_tip.trim() {
        commit.trim().to_string()
    } else {
        rebase_one(city_root, commit, &tip).await?
    };
    match push(city_root, "origin", &format!("{target}:refs/heads/{base}")).await {
        Ok(()) => Ok(Published::Default {
            branch: base,
            commit: target,
        }),
        Err(_) => {
            push(
                city_root,
                "origin",
                &format!("{target}:refs/heads/{fallback}"),
            )
            .await?;
            Ok(Published::Branch {
                branch: fallback.to_string(),
                base,
            })
        }
    }
}

/// Runs `git ls-remote`, never prompting, within [`FETCH_PATIENCE`].
async fn ask_origin(city_root: &Path, args: &[&str]) -> Result<String, String> {
    let args = [&["ls-remote"], args].concat();
    let out = crate::disk::git_with(city_root, &args, &NEVER_ASK, Some(FETCH_PATIENCE))
        .await
        .map_err(|e| format!("git could not ask origin: {e}"))?;
    if out.success {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// `origin`'s default branch, as the remote itself says.
pub async fn default_branch(city_root: &Path) -> Result<String, String> {
    let out = ask_origin(city_root, &["--symref", "origin", "HEAD"]).await?;
    out.lines()
        .find_map(|l| l.strip_prefix("ref: refs/heads/"))
        .and_then(|l| l.split_whitespace().next())
        .map(str::to_string)
        .ok_or_else(|| "origin has no default branch".to_string())
}

/// Makes a plan's work one commit on `origin`'s latest `base`, for a pull
/// request from `branch`. The project's checkout and local `base` have no part
/// in it, so what the project has checked out does not matter.
pub async fn ready_for_pull_request(
    city_root: &Path,
    workspace: &Workspace,
    base: &str,
    branch: &str,
    message: &str,
) -> Result<Ready, WorktreeError> {
    let worktree = checked_worktree(workspace).await?;
    free_index(worktree).await?;
    if let Err(why) = fetch_quietly(city_root, "origin", base, FETCH_PATIENCE).await {
        return Ok(Ready::Refused(format!(
            "origin/{base} could not be fetched, so no pull request was opened: {why}"
        )));
    }
    // An earlier try that was cut off may have pushed the branch. Anything on it
    // that did not come from here is somebody's, and is not to be undone.
    let ours = pushed_ref(workspace);
    match pushed_tip(city_root, branch).await {
        Ok(Some(tip))
            if !is_ancestor(worktree, &tip, "HEAD").await
                && !is_ancestor(worktree, &tip, &ours).await =>
        {
            return Ok(Ready::Refused(format!(
                "Somebody has pushed to {branch} on GitHub since this work was first pushed \
                 there, so nothing more was. Bring those commits into {}, then ship again.",
                workspace.path
            )))
        }
        Ok(_) => {}
        Err(why) => return Ok(Ready::Refused(why)),
    }

    // Work opened before `cut_at` was recorded was cut from local `base`.
    let mut cut_at = workspace.cut_at.clone();
    if let (None, Some(base)) = (&cut_at, &workspace.base) {
        let shared = git(worktree, &["merge-base", "HEAD", base]).await;
        cut_at = shared.ok().map(|c| c.trim().to_string());
    }
    let upstream = format!("refs/remotes/origin/{base}");
    match squash_onto(worktree, &upstream, cut_at.as_deref(), message).await? {
        Squash::Diverged(why) => Ok(Ready::Diverged(why)),
        Squash::Ready { rebased } => Ok(Ready::Land {
            rebased,
            commit: head_of(worktree).await?,
        }),
    }
}

/// Names the last commit pushed for a plan's pull request, so that a later try
/// knows its own push from somebody else's.
fn pushed_ref(workspace: &Workspace) -> String {
    let id = workspace.id.as_deref().unwrap_or("work");
    format!("refs/kingdom/pushed/{id}")
}

/// The commit pushed for a plan's pull request, if it is all of its work: `None`
/// when nothing was pushed, or the worktree has changed since.
pub async fn pushed_whole(workspace: &Workspace) -> Result<Option<String>, WorktreeError> {
    let worktree = checked_worktree(workspace).await?;
    let ours = pushed_ref(workspace);
    let Ok(pushed) = git(worktree, &["rev-parse", "--verify", "--quiet", &ours]).await else {
        return Ok(None);
    };
    let dirty = git(worktree, &["status", "--porcelain"]).await?;
    let same = git(worktree, &["diff", "--quiet", &ours, "HEAD"]).await;
    let whole = dirty.trim().is_empty() && same.is_ok();
    Ok(whole.then(|| pushed.trim().to_string()))
}

/// Where `branch` is on `origin`, fetched so that it can be compared, if it is
/// there at all.
async fn pushed_tip(city_root: &Path, branch: &str) -> Result<Option<String>, String> {
    let name = format!("refs/heads/{branch}");
    let said = ask_origin(city_root, &["origin", &name]).await?;
    let Some(tip) = said.split_whitespace().next().map(str::to_string) else {
        return Ok(None);
    };
    fetch_quietly(city_root, "origin", &name, FETCH_PATIENCE).await?;
    Ok(Some(tip))
}

/// Pushes `commit`, from [`ready_for_pull_request`], to `branch` on `origin`,
/// and returns the commit that is there afterwards. Never forced: on a branch
/// an earlier try pushed, the work goes on top of what that one left.
pub async fn push_for_pull_request(
    city_root: &Path,
    workspace: &Workspace,
    base: &str,
    branch: &str,
    commit: &str,
) -> Result<String, String> {
    let e = |e: WorktreeError| e.to_string();
    let worktree = Path::new(&workspace.path);
    let mut commit = commit.to_string();
    if let Some(tip) = pushed_tip(city_root, branch).await? {
        let base = format!("refs/remotes/origin/{base}");
        let current = is_ancestor(worktree, &base, &tip).await;
        let same = git(worktree, &["diff", "--quiet", &tip, &commit]).await;
        if current && same.is_ok() {
            return Ok(tip);
        }
        if !is_ancestor(worktree, &tip, &commit).await {
            let tree = format!("{commit}^{{tree}}");
            let message = git(worktree, &["log", "-1", "--format=%B", &commit])
                .await
                .map_err(e)?;
            let mut args = vec!["commit-tree", &tree, "-p", &tip];
            if !current {
                args.extend(["-p", &base]);
            }
            args.extend(["-m", message.trim()]);
            commit = git(worktree, &args).await.map_err(e)?.trim().to_string();
        }
    }
    // Before the push: one cut off after it must still be known as ours.
    git(worktree, &["update-ref", &pushed_ref(workspace), &commit])
        .await
        .map_err(e)?;
    push(worktree, "origin", &format!("{commit}:refs/heads/{branch}")).await?;
    Ok(commit)
}

/// Whether `origin`'s `base` has `commit` already, as last fetched.
pub async fn is_on_origin(city_root: &Path, base: &str, commit: &str) -> bool {
    is_ancestor(city_root, commit, &format!("refs/remotes/origin/{base}")).await
}

/// Reclaims the worktree and scratch branch of work that is safely on GitHub.
/// `Some` is what could not be cleaned up, which does not undo that.
pub async fn close_published(city_root: &Path, workspace: &Workspace) -> Option<String> {
    keep_dependencies(city_root, workspace).await;
    let _ = git(city_root, &["update-ref", "-d", &pushed_ref(workspace)]).await;
    let cleanup = async {
        reclaim_plan_target(city_root, workspace).await?;
        remove_worktree(city_root, &workspace.path).await?;
        match workspace.branch.as_deref() {
            // `-D`: it was never merged into anything local.
            Some(branch) if branch.starts_with(BRANCH_PREFIX) => {
                git(city_root, &["branch", "-D", branch]).await.map(|_| ())
            }
            _ => Ok(()),
        }
    }
    .await;
    cleanup.err().map(|e| {
        format!(
            "The work is on GitHub. Cleanup is incomplete for {}: {e}",
            workspace.path
        )
    })
}

/// `origin`'s default branch as last heard, or else the branch checked out: for
/// when origin itself does not answer.
pub async fn last_known_default(city_root: &Path) -> Option<String> {
    let args = ["symbolic-ref", "--short", "refs/remotes/origin/HEAD"];
    match git(city_root, &args).await {
        Ok(name) => name.trim().strip_prefix("origin/").map(str::to_string),
        Err(_) => checked_out(city_root).await,
    }
}

/// Joins a fix [`publish_commit`] pushed as a copy back into the project's own
/// `base`, which it landed on as `commit`. Without this `base` lacks the copy,
/// and so has diverged from origin. Nothing is pushed.
///
/// The merge is made in a throwaway worktree. A `base` that does not track
/// origin's branch of that name is left alone, and so is one the merge
/// conflicts with. Returns what was done, for the record, or `None` when there
/// was nothing to join.
pub async fn join_published(
    city_root: &Path,
    base: &str,
    commit: &str,
    published: &str,
) -> Option<String> {
    let local = format!("refs/heads/{base}");
    let tracks = git(city_root, &["for-each-ref", "--format=%(upstream)", &local])
        .await
        .unwrap_or_default();
    if tracks.trim() != format!("refs/remotes/origin/{base}")
        || is_ancestor(city_root, published, &local).await
    {
        return None;
    }
    Some(match try_join(city_root, base, commit, published).await {
        Ok(None) => format!("Joined origin/{base} into {base}."),
        Ok(Some(unrestored)) => format!("Joined origin/{base} into {base}. {unrestored}"),
        Err(why) => format!(
            "{base} has diverged from origin/{base}, because it could not be joined to it: {why}"
        ),
    })
}

/// The work of [`join_published`]. `Ok` carries what [`fast_forward`] could not
/// put back of the user's edits.
async fn try_join(
    city_root: &Path,
    base: &str,
    commit: &str,
    published: &str,
) -> Result<Option<String>, String> {
    let e = |e: WorktreeError| e.to_string();
    let local = format!("refs/heads/{base}");
    let at = git(city_root, &["rev-parse", "--verify", &local])
        .await
        .map_err(e)?;
    let at = at.trim();

    // What origin had before this fix that `base` lacks even under another
    // hash. When that is nothing, `base` already holds everything, so its files
    // stay exactly as they are and the merge cannot conflict.
    let range = format!("{at}...{published}^");
    let args = [
        "rev-list",
        "--count",
        "--right-only",
        "--cherry-pick",
        &range,
    ];
    let unknown = git(city_root, &args).await.map_err(e)?;
    let holds_all = unknown.trim() == "0" && is_ancestor(city_root, commit, at).await;

    let tree = throwaway(city_root, at).await?;
    let message = format!("Merge origin/{base}");
    let mut args = vec!["merge", "--quiet", "--no-ff", "-m", &message];
    if holds_all {
        args.extend(["-s", "ours"]);
    }
    args.push(published);
    let merged = match git(&tree, &args).await {
        Ok(_) => head_of(&tree).await.map_err(e),
        Err(said) => {
            let files = unmerged_files(&tree).await.unwrap_or_default();
            Err(if files.is_empty() {
                said.to_string()
            } else {
                format!("the two conflict in {}.", files.join(", "))
            })
        }
    };
    let _ = remove_worktree(city_root, &tree.display().to_string()).await;
    let merged = merged?;

    if holds_all {
        // The same files, so only the branch moves, and only if nobody else
        // has moved it. The user's index and edits are not touched.
        let args = ["update-ref", "-m", &message, &local, &merged, at];
        git(city_root, &args).await.map_err(e)?;
        return Ok(None);
    }
    let on = git(city_root, &["rev-parse", "--symbolic-full-name", "HEAD"])
        .await
        .map_err(e)?;
    if on.trim() != local {
        return Err(format!("{base} is no longer checked out."));
    }
    if checkout_in_the_way(city_root, base, &merged)
        .await
        .map_err(e)?
        .is_some()
    {
        return Err(
            "your checkout has unresolved conflicts, or uncommitted edits to the \
             same lines. Nothing in it was touched."
                .to_string(),
        );
    }
    match fast_forward(city_root, base, &merged).await.map_err(e)? {
        Forward::Moved { unrestored } => Ok(unrestored),
        Forward::Refused(why) => Err(why),
    }
}

/// A worktree at `at` for one step of publishing, which the caller removes.
/// The project's own checkout is not touched.
async fn throwaway(city_root: &Path, at: &str) -> Result<PathBuf, String> {
    let git_dir = git(city_root, &["rev-parse", "--absolute-git-dir"])
        .await
        .map_err(|e| e.to_string())?;
    let tree = crate::disk::printed(city_root, &git_dir)
        .join(format!("factory-publish-{}", std::process::id()));
    let _ = crate::disk::remove_dir_all(&tree);
    let tree_s = tree.display().to_string();
    git(
        city_root,
        &["worktree", "add", "-q", "--detach", &tree_s, at],
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(tree)
}

/// Cherry-picks `commit` onto `onto` in a throwaway worktree and returns the
/// new commit. The project's own checkout is not touched.
async fn rebase_one(city_root: &Path, commit: &str, onto: &str) -> Result<String, String> {
    let tree = throwaway(city_root, onto).await?;
    // Against its first parent, the project's own branch, when it has two (see
    // `join`): what came from upstream is in origin already.
    let picked = git(&tree, &["cherry-pick", "--allow-empty", "-m", "1", commit]).await;
    let head = match picked {
        Ok(_) => git(&tree, &["rev-parse", "HEAD"])
            .await
            .map_err(|e| e.to_string()),
        Err(e) => Err(format!("the fix does not apply to origin's latest: {e}")),
    };
    let _ = remove_worktree(city_root, &tree.display().to_string()).await;
    head.map(|h| h.trim().to_string())
}

/// There is no terminal to type a password into. Without this a missing
/// credential hangs until the timeout instead of saying so.
const NEVER_ASK: [(&str, &str); 2] = [("GIT_TERMINAL_PROMPT", "0"), ("GCM_INTERACTIVE", "never")];

/// Runs `git push`, never prompting, within [`PUSH_PATIENCE`]. `Err` carries
/// what git said.
async fn push(worktree: &Path, target: &str, refspec: &str) -> Result<(), String> {
    let args = ["push", "--porcelain", target, refspec];
    let output = match crate::disk::git_with(worktree, &args, &NEVER_ASK, Some(PUSH_PATIENCE)).await
    {
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
            return Err(format!(
                "GitHub did not answer within {} seconds.",
                PUSH_PATIENCE.as_secs()
            ))
        }
        Err(e) => return Err(format!("git could not be run: {e}")),
        Ok(output) => output,
    };
    if output.success {
        return Ok(());
    }
    let said = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stderr).trim(),
        String::from_utf8_lossy(&output.stdout).trim()
    );
    Err(said.trim().to_string())
}

/// What to tell the user when a push is refused.
///
/// Only git's own words for "the branch moved" make it a divergence the agent
/// can settle. Everything else is a refusal shown in GitHub's words; the
/// permission cases -- the ones the user asked to be told about plainly -- get
/// a sentence of their own above them.
fn push_refusal(pr: &factory_core::PullRequestRef, said: &str) -> Finish {
    let lower = said.to_lowercase();
    if lower.contains("non-fast-forward") || lower.contains("fetch first") {
        return Finish::Diverged(format!(
            "Somebody pushed to `{}` while this fix was being pushed, so GitHub refused \
             it rather than overwrite their work.\n\n{said}",
            pr.head
        ));
    }
    let denied = [
        "permission to",
        "permission denied",
        "denied to",
        "403",
        "gh006",
        "protected branch",
        "authentication failed",
        "could not read username",
        "could not read password",
        "repository not found",
        "write access",
        "not allowed to push",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase));
    if denied {
        return Finish::Refused(format!(
            "You don't have permission to push to `{}` on pull request #{}, so the fix \
             was not pushed. The work is still here: get push access and press Push \
             again, or archive this plan to keep it as a patch.\n\nGitHub said:\n{said}",
            pr.head, pr.number
        ));
    }
    Finish::Refused(format!(
        "The push to `{}` on pull request #{} was refused, so the fix was not pushed. \
         The work is still here.\n\ngit said:\n{said}",
        pr.head, pr.number
    ))
}

/// Sets a plan's work aside, preserved, and reclaims its checkout.
///
/// The promise is that the checkout goes and the work does not: a patch of the
/// branch is written to `patch_path`, replayable with `git am`, and it is that
/// patch -- not the branch -- that is the record. Once it is safely on disk the
/// branch goes too, so archiving a dozen plans does not leave a dozen
/// `kingdom/<uuid>` entries in the user's `git branch`.
pub async fn archive(
    city_root: &Path,
    workspace: &Workspace,
    patch_path: &Path,
    message: &str,
) -> Result<Finish, WorktreeError> {
    // Nothing was isolated, so there is no checkout to reclaim and no branch to
    // keep. Archiving is then purely a matter of record.
    let (Some(branch), Some(base)) = (workspace.branch.as_deref(), workspace.base.as_deref())
    else {
        let tip = head_of(city_root).await.unwrap_or_default();
        return Ok(Finish::Settled(Outcome::Archived {
            branch: workspace.branch.clone().unwrap_or_else(|| "none".into()),
            base_commit: tip.clone(),
            tip,
            base: workspace.base.clone().unwrap_or_else(|| "none".into()),
            patch: None,
            pruned: false,
        }));
    };

    let worktree = checked_worktree(workspace).await?;
    // Committed first, or `worktree remove --force` would throw the work away --
    // which would make archiving a destructive act wearing a gentle name.
    commit_pending(worktree, message).await?;

    let tip = head_of(worktree).await?;

    // The branch `base` names will have moved by the time anyone restores, so
    // the sha is recorded now -- it is what the patch was cut from, and what a
    // `git am` would have to sit on top of.
    let mut base_commit = git(city_root, &["rev-parse", base])
        .await
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let upstream = absorbed_upstream(city_root, workspace, base, branch).await;
    if let Some(upstream) = &upstream {
        if is_ancestor(city_root, base, upstream).await
            || !is_ancestor(city_root, base, branch).await
        {
            base_commit = upstream.clone();
        }
    }

    // `base` may have been reset since, and then lacks commits that were there
    // before the work was.
    let mut before = None;
    if let Some(cut_at) = workspace.cut_at.as_deref() {
        if is_ancestor(city_root, cut_at, branch).await
            && !is_ancestor(city_root, cut_at, base).await
        {
            before = Some(format!("^{cut_at}"));
            if upstream.is_none() {
                base_commit = cut_at.to_string();
            }
        }
    }

    // `format-patch` rather than `diff`: it keeps each commit's message and
    // author and replays with `git am`. That is the difference between
    // recovering a change and recovering the work. `--binary` because without
    // it git writes "Binary files differ", which restores nothing.
    let range = format!("{base}..{branch}");
    let mut args = vec!["format-patch", "--binary", "--stdout", &range];
    let not_ours = upstream.map(|u| format!("^{u}"));
    args.extend(not_ours.as_deref());
    args.extend(before.as_deref());
    // Counted, because a patch leaves merges out: one that holds nothing else
    // is empty, and the branch is then the only record of it.
    let mut count = vec!["rev-list", "--count", &range];
    count.extend(not_ours.as_deref());
    count.extend(before.as_deref());
    let no_work = git(city_root, &count).await.is_ok_and(|n| n.trim() == "0");
    let patch = match git(city_root, &args).await {
        Ok(body) if !body.trim().is_empty() => {
            let written = patch_path
                .parent()
                .is_none_or(|d| crate::disk::create_dir_all(d).is_ok())
                && crate::disk::write(patch_path, &body).is_ok();
            written.then(|| patch_path.to_string_lossy().to_string())
        }
        // A plan that changed nothing has no patch, and that is not a failure.
        // Nor is an unwritable path -- but the branch is then the only record
        // there is, and must be left alone.
        _ => None,
    };

    reclaim_plan_target(city_root, workspace).await?;

    let removal = remove_worktree(city_root, &workspace.path).await;
    // Windows can remove the .git link and unregister the worktree before
    // failing to delete an open file. A retry in that directory would now
    // operate on the parent checkout. Settle only with a verified branch.
    let warning = if let Err(error) = removal {
        let saved = git(
            city_root,
            &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
        )
        .await?;
        if saved.trim() != tip {
            return Err(error);
        }
        Some(format!(
            "Archived on {branch}, but cleanup is incomplete for {}: {error}. Keep the branch and check the remaining files before removing them.",
            workspace.path
        ))
    } else {
        None
    };

    // Two conditions, both load-bearing. Without a patch the branch is the only
    // copy of the work, unless there was no work. And a branch Kingdom did not create is the user's own:
    // deleting that would be destroying his work, not tidying up after ours.
    let recorded = patch.is_some() || no_work;
    let pruned = if warning.is_none() && recorded && branch.starts_with(BRANCH_PREFIX) {
        // `-D`, because the branch was never merged -- that is the whole point.
        // A failure here is untidiness, not lost work, so it does not fail the
        // archive; the branch simply stays, and the outcome says so.
        git(city_root, &["branch", "-D", branch]).await.is_ok()
    } else {
        false
    };

    let outcome = Outcome::Archived {
        branch: branch.to_string(),
        tip,
        base: base.to_string(),
        base_commit,
        patch,
        pruned,
    };
    Ok(match warning {
        Some(why) => Finish::CleanupPending(outcome, why),
        None => Finish::Settled(outcome),
    })
}

/// Closes a review: its checkout and its scratch branch go, and nothing lands.
///
/// The agent is told not to edit a pull request it is reviewing, and holds no
/// unrestricted `patch` -- but it does hold `bash`, and a build can leave
/// tracked files changed. Anything it left is kept as a patch at `patch_path`
/// before the worktree is removed, on `archive`'s rule: removing a checkout
/// must never be the thing that destroys work.
///
/// Only a `kingdom/` branch is ever deleted, so a bug here cannot take a branch
/// the user made.
pub async fn close_review(
    city_root: &Path,
    workspace: &Workspace,
    patch_path: &Path,
) -> Result<Finish, WorktreeError> {
    let Some(pr) = workspace.mode.pull_request() else {
        return Ok(Finish::Refused(
            "This plan is not a review, so it cannot be closed as one.".to_string(),
        ));
    };
    let worktree = PathBuf::from(&workspace.path);

    let mut patch = None;
    if look(&worktree)?.is_some() {
        // Tracked changes only: untracked files in a review checkout are build
        // output, `node_modules` and the like, and none of it is the agent's
        // work worth keeping.
        // Asked before the checkout goes: a diff that could not be read is not
        // an empty one.
        let diff = git(&worktree, &["diff", "--binary", "HEAD"]).await?;
        if !diff.trim().is_empty() {
            let written = patch_path
                .parent()
                .is_none_or(|d| crate::disk::create_dir_all(d).is_ok())
                && crate::disk::write(patch_path, &diff).is_ok();
            if !written {
                return Ok(Finish::Refused(format!(
                    "The agent left changes in this review's checkout and they could \
                     not be saved to {}, so the checkout was left where it is. Look at \
                     {} before closing it.",
                    patch_path.display(),
                    workspace.path
                )));
            }
            patch = Some(patch_path.to_string_lossy().to_string());
        }

        remove_worktree(city_root, &workspace.path).await?;
    } else {
        // Already gone -- removed by hand, perhaps. Tidy git's record of it so
        // the branch below can be deleted.
        let _ = git(city_root, &["worktree", "prune"]).await;
    }

    reclaim_plan_target(city_root, workspace).await?;

    if let Some(branch) = workspace
        .branch
        .as_deref()
        .filter(|b| b.starts_with(BRANCH_PREFIX))
    {
        // `-D`: a review branch is never merged, by design. Failure is untidy
        // rather than harmful, so it does not fail the close.
        let _ = git(city_root, &["branch", "-D", branch]).await;
    }

    Ok(Finish::Settled(Outcome::Reviewed {
        number: pr.number,
        head: pr.head_sha.clone(),
        patch,
    }))
}

/// Commits whatever is uncommitted in a worktree, if anything is.
///
/// Both endings do this first. Refusing until the user tidies up would strand
/// work behind a UI that offers no way to tidy; a commit on a throwaway branch
/// is fully reversible, and a discarded edit is not.
async fn commit_pending(worktree: &Path, message: &str) -> Result<bool, WorktreeError> {
    let dirty = git(worktree, &["status", "--porcelain"]).await?;
    if dirty.trim().is_empty() {
        return Ok(false);
    }

    free_index(worktree).await?;
    git(worktree, &["add", "-A"]).await?;
    git(worktree, &["commit", "-m", message]).await?;
    Ok(true)
}

/// How long [`free_index`] waits for a lock that may be in use.
const LOCK_PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 10 });

/// Gets `index.lock` out of the way in a plan's own worktree: removes one that
/// was abandoned, and waits for one that may be in use.
///
/// A git killed outright leaves its lock behind, and every later write to the
/// index is then refused. Never call this on the user's checkout, where the
/// lock may be his editor's.
async fn free_index(worktree: &Path) -> Result<(), WorktreeError> {
    let path = index_lock(worktree).await?;
    let until = std::time::Instant::now() + LOCK_PATIENCE;
    loop {
        let why = match crate::disk::clear_lock(&path) {
            Ok(Lock::Absent | Lock::Removed { .. }) => return Ok(()),
            Ok(Lock::Open) => "a git command has it open.".to_string(),
            Ok(Lock::Written { .. }) => "git wrote it but has not finished with it. A commit may \
                 be waiting on a hook, or was cut off part-way."
                .to_string(),
            Err(e) => format!("it could not be checked ({e})."),
        };
        if std::time::Instant::now() >= until {
            return Err(WorktreeError::Locked(path, why));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn index_lock(worktree: &Path) -> Result<PathBuf, WorktreeError> {
    let path = git(worktree, &["rev-parse", "--git-path", "index.lock"]).await?;
    Ok(crate::disk::printed(worktree, &path))
}

/// Looks once for a lock left in a plan's worktree, and removes it if it was
/// abandoned. [`Lock::Absent`] when the plan has no worktree of its own.
pub async fn clear_index_lock(workspace: &Workspace) -> Result<Lock, WorktreeError> {
    let tree = Path::new(&workspace.path);
    // Without its `.git` file, git would answer for the user's checkout.
    if !workspace.is_isolated() || !look(&tree.join(".git"))?.is_some_and(|m| m.is_file) {
        return Ok(Lock::Absent);
    }
    let path = index_lock(tree).await?;
    crate::disk::clear_lock(&path).map_err(|e| WorktreeError::Disk(path, e))
}

/// The commit a repository's HEAD points at.
async fn head_of(repo: &Path) -> Result<String, WorktreeError> {
    Ok(git(repo, &["rev-parse", "HEAD"]).await?.trim().to_string())
}

/// Local branches in a repository, HEAD's branch first.
///
/// Offered to the picker so the user chooses a branch that exists rather than
/// typing one that does not. A non-git or unreadable folder yields an empty list
/// rather than an error: the picker simply has nothing to offer, which is true.
pub async fn branches(city_root: &Path) -> Vec<String> {
    if !crate::disk::exists(city_root.join(".git")) {
        return Vec::new();
    }

    let Ok(out) = git(
        city_root,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    )
    .await
    else {
        return Vec::new();
    };

    let mut names: Vec<String> = out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        // Branches Kingdom cut for its own worktrees are noise in a list whose
        // whole purpose is picking work the user already has in flight.
        .filter(|l| !l.starts_with(BRANCH_PREFIX))
        .map(str::to_string)
        .collect();

    if let Ok(head) = git(city_root, &["rev-parse", "--abbrev-ref", "HEAD"]).await {
        let head = head.trim().to_string();
        if let Some(i) = names.iter().position(|n| n == &head) {
            names.remove(i);
            names.insert(0, head);
        }
    }

    names
}

/// Excludes Kingdom's scratch folder from the repository, while keeping the
/// one file in it that belongs to the project.
///
/// # Why this is not simply `.kingdom/`
///
/// It was, until a city's shared services got a manifest at
/// `.kingdom/services.toml`. That file is the *project's* -- it says what the
/// project needs standing in order to run -- so it must be committable, while
/// the worktrees beside it must stay hidden.
///
/// **git cannot re-include a file whose parent directory is excluded.** A
/// `.kingdom/` rule excludes the directory itself and git never looks inside,
/// so a later `!.kingdom/services.toml` has nothing to act on. The form that
/// works is to exclude the directory's *contents* -- `.kingdom/*` -- and then
/// negate the one path. Measured against a real repository, not inferred:
/// under the old rule `git status` reported nothing at all.
///
/// Best-effort: a repo whose `info/exclude` cannot be written still works, it
/// just shows Kingdom's scratch folder as untracked. That is cosmetic, and not a
/// reason to refuse the user a workspace.
fn exclude_worktree_dir(city_root: &Path) {
    // A folder that is not a repository has nothing to exclude from, and
    // writing would leave a stray `.git/info/` in somebody's directory. In
    // place, that folder is the user's own, and it may well not be a repo --
    // the isolated path refuses such a city before reaching here, the in-place
    // path does not.
    if !crate::disk::exists(city_root.join(".git")) {
        return;
    }

    let contents = format!("{WORKTREE_DIR}/*");
    let keep = format!("!{}", factory_core::services::MANIFEST_PATH);
    let exclude = city_root.join(".git").join("info").join("exclude");

    // Rewritten whole below, so one that could not be read is left alone.
    let Ok(previous) = crate::disk::read_optional(&exclude) else {
        return;
    };
    let previous = previous.unwrap_or_default();
    if previous.lines().any(|l| l.trim() == contents) {
        return;
    }

    // A repository excluded by the *old* rule keeps it forever otherwise, and
    // its manifest stays invisible. Dropped rather than left in place, because
    // `.kingdom/` and `.kingdom/*` do not compose -- the first one still hides
    // the directory and wins.
    let carried: String = previous
        .lines()
        .filter(|line| line.trim() != format!("{WORKTREE_DIR}/"))
        .collect::<Vec<_>>()
        .join("\n");

    let _ = crate::disk::create_dir_all(exclude.parent().unwrap_or(city_root));
    let separator = if carried.is_empty() || carried.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let _ = crate::disk::write(
        &exclude,
        format!(
            "{carried}{separator}# Kingdom IDE worktrees, but not the project's \
             own service manifest\n{contents}\n{keep}\n"
        ),
    );
}

/// After GitHub merged a pull request into `base`: [`level`], as a sentence for
/// the record.
pub async fn catch_up_after_merge(city_root: &Path, remote: &str, base: &str) -> String {
    match level(city_root, remote, base).await {
        Ok(None) => format!("{base} is up to date with {remote}/{base}."),
        Ok(Some(said)) | Err(said) => said,
    }
}

/// Moves local `base` to where `remote` has it, when nothing would be lost by
/// it. Says what it did, or `None` when there was nothing to do. `Err` is why
/// `base` was left exactly where it was.
///
/// A pull request that was squashed or rebased on GitHub is a commit local
/// `base` never had, so `base` can have diverged and still hold nothing of its
/// own. That is so when merging the two would give what `remote` already has.
pub async fn level(city_root: &Path, remote: &str, base: &str) -> Result<Option<String>, String> {
    let theirs = format!("{remote}/{base}");
    let left = |why: String| format!("Local {base} was left where it is: {why}");
    // Orders start side by side, and git does not wait its turn for the index.
    static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _turn = TURN.lock().await;
    fetch_quietly(city_root, remote, base, FETCH_PATIENCE)
        .await
        .map_err(|e| left(format!("{theirs} could not be fetched. {e}")))?;
    let local = format!("refs/heads/{base}");
    let Ok(at) = git(city_root, &["rev-parse", "--verify", "--quiet", &local]).await else {
        return Ok(None);
    };
    let at = at.trim();
    let tip = git(
        city_root,
        &["rev-parse", "--verify", &format!("refs/remotes/{theirs}")],
    )
    .await
    .map_err(|e| left(e.to_string()))?;
    let tip = tip.trim();
    if is_ancestor(city_root, tip, at).await {
        return Ok(None);
    }

    let behind = is_ancestor(city_root, at, tip).await;
    if !behind {
        let args = ["for-each-ref", "--format=%(upstream)", &local];
        let tracks = git(city_root, &args).await.unwrap_or_default();
        if !tracks.trim().is_empty() && tracks.trim() != format!("refs/remotes/{theirs}") {
            return Err(left(format!("it follows {}, not {theirs}.", tracks.trim())));
        }
        let merged = git(city_root, &["merge-tree", "--write-tree", tip, at]).await;
        let has = git(city_root, &["rev-parse", &format!("{tip}^{{tree}}")]).await;
        let adds_nothing = matches!((&merged, &has), (Ok(m), Ok(h)) if m.trim() == h.trim());
        if !adds_nothing {
            let range = format!("{tip}...{at}");
            let args = [
                "log",
                "--right-only",
                "--cherry-pick",
                "--no-merges",
                "--format=%h %s",
                &range,
            ];
            let own = git(city_root, &args).await.unwrap_or_default();
            let named: Vec<&str> = own.lines().take(3).collect();
            let more = own.lines().count().saturating_sub(named.len());
            let more = if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            };
            return Err(left(format!(
                "it has work that {theirs} does not: {}{more}.",
                named.join("; ")
            )));
        }
    }

    if checked_out(city_root).await.as_deref() == Some(base) {
        let edits = git(
            city_root,
            &["status", "--porcelain", "--untracked-files=no"],
        )
        .await
        .map_err(|e| left(e.to_string()))?;
        if !edits.trim().is_empty() {
            return Err(left("you have uncommitted changes there.".into()));
        }
        // Refuses, and changes nothing, if an untracked file is in the way.
        git(city_root, &["reset", "--quiet", "--keep", tip]).await
    } else {
        // Refuses if another worktree has it, or a rebase is under way on it.
        git(city_root, &["branch", "--force", base, tip]).await
    }
    .map_err(|e| left(e.to_string()))?;

    let was = at.get(..7).unwrap_or(at);
    Ok(Some(if behind {
        format!("Moved local {base} forward to {theirs}.")
    } else {
        format!(
            "Moved local {base} to {theirs}. It had diverged, but held nothing {theirs} lacks. \
             It was at {was}."
        )
    }))
}

/// Runs one git command in a repository, returning its stdout.
async fn git(cwd: &Path, args: &[&str]) -> Result<String, WorktreeError> {
    let _turn = match args.first() {
        Some(&"fetch") => Some(fetch_turn(cwd).lock_owned().await),
        _ => None,
    };
    let output = crate::disk::git(cwd, args)
        .await
        .map_err(|e| WorktreeError::Spawn(e.to_string()))?;

    if !output.success {
        let message = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(WorktreeError::Git(if message.is_empty() {
            format!("`git {}` failed", args.join(" "))
        } else {
            message
        }));
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        for args in [
            vec!["init", "-b", "main"],
            vec!["config", "user.email", "king@kingdom.test"],
            vec!["config", "user.name", "The user"],
        ] {
            git(root, &args).await.expect("git setup");
        }
        std::fs::write(root.join("README.md"), "hello").unwrap();
        git(root, &["add", "."]).await.unwrap();
        git(root, &["commit", "-m", "first"]).await.unwrap();
        dir
    }

    /// A project whose `main` is two commits behind `origin/main` and has none
    /// of its own. `fetched` says whether the project has already heard of the
    /// two. Returns the project, its remote, and upstream's tip.
    async fn repo_behind_its_upstream(
        fetched: bool,
    ) -> (tempfile::TempDir, tempfile::TempDir, String) {
        let (dir, remote) = (repo().await, tempfile::tempdir().expect("tempdir"));
        let root = dir.path();
        let url = remote.path().to_string_lossy().to_string();
        git(remote.path(), &["init", "--bare", "-b", "main"])
            .await
            .unwrap();
        git(root, &["remote", "add", "origin", &url]).await.unwrap();
        git(root, &["push", "-u", "origin", "main"]).await.unwrap();
        let old = head_of(root).await.unwrap();

        for name in ["fix-one", "fix-two"] {
            std::fs::write(root.join(name), name).unwrap();
            git(root, &["add", name]).await.unwrap();
            git(root, &["commit", "-m", name]).await.unwrap();
        }
        let upstream = head_of(root).await.unwrap();
        git(root, &["push", "origin", "main"]).await.unwrap();
        git(root, &["reset", "--hard", &old]).await.unwrap();
        if !fetched {
            git(root, &["update-ref", "refs/remotes/origin/main", &old])
                .await
                .unwrap();
        }
        (dir, remote, upstream)
    }

    /// Fresh work starts at upstream's tip, and the user's own checkout, branch
    /// and unsaved edit stay where they were.
    async fn assert_fresh_work_starts_from_upstream(fetched: bool) {
        let (dir, _remote, upstream) = repo_behind_its_upstream(fetched).await;
        let root = dir.path();
        let local = head_of(root).await.unwrap();
        std::fs::write(root.join("README.md"), "the user's unsaved edit").unwrap();

        let workspace = prepare(root, &WorkspaceMode::Fresh, "new-work")
            .await
            .unwrap();

        assert_eq!(head_of(root).await.unwrap(), local, "local main moved");
        assert_eq!(
            std::fs::read_to_string(root.join("README.md")).unwrap(),
            "the user's unsaved edit"
        );
        assert!(!root.join("fix-one").exists(), "the user's checkout moved");
        assert_eq!(
            head_of(Path::new(&workspace.path)).await.unwrap(),
            upstream,
            "new work must start from upstream's tip, not the stale local main ({local})"
        );
    }

    #[tokio::test]
    async fn fresh_work_starts_from_an_upstream_already_fetched() {
        assert_fresh_work_starts_from_upstream(true).await;
    }

    #[tokio::test]
    async fn fresh_work_starts_from_an_upstream_not_yet_fetched() {
        assert_fresh_work_starts_from_upstream(false).await;
    }

    async fn save(dir: &Path, name: &str, text: &str) -> String {
        std::fs::write(dir.join(name), text).unwrap();
        git(dir, &["add", name]).await.unwrap();
        git(dir, &["commit", "-m", name]).await.unwrap();
        head_of(dir).await.unwrap()
    }

    /// The files one commit changed against its first parent.
    async fn files_in(root: &Path, commit: &str) -> Vec<String> {
        let range = [&format!("{commit}^1"), commit];
        let out = git(root, &["diff", "--name-only", range[0], range[1]]).await;
        out.unwrap().lines().map(str::to_string).collect()
    }

    async fn parents(root: &Path, commit: &str) -> Vec<String> {
        let out = git(root, &["rev-parse", &format!("{commit}^@")]).await;
        out.unwrap().lines().map(str::to_string).collect()
    }

    async fn drawer(workspace: &Workspace) -> (Vec<String>, Option<String>) {
        let changes = crate::review::changes(workspace).await;
        let files = changes.files.into_iter().map(|f| f.path).collect();
        (files, changes.note)
    }

    fn landed(finish: Finish) -> String {
        match finish {
            Finish::Settled(Outcome::Merged { commit, .. }) => commit,
            Finish::Refused(why) | Finish::Diverged(why) => panic!("did not land: {why}"),
            _ => panic!("did not land"),
        }
    }

    #[tokio::test]
    async fn work_from_upstream_does_not_track_it() {
        let (dir, _remote, upstream) = repo_behind_its_upstream(false).await;
        let ws = fresh(dir.path()).await;
        let start = ws.upstream.unwrap();
        assert_eq!(start.started_from, Some(upstream));
        assert_eq!((start.ahead, start.behind), (0, 2));
        assert_eq!(start.fetch_error, None);
        let tracking = git(Path::new(&ws.path), &["rev-parse", "@{upstream}"]).await;
        assert!(tracking.is_err(), "a plain push there must not reach main");
    }

    #[tokio::test]
    async fn fresh_work_keeps_a_local_branch_with_commits_of_its_own() {
        // Diverged, then the same project once it is only ahead.
        let (dir, _remote, upstream) = repo_behind_its_upstream(false).await;
        let root = dir.path();
        let own = save(root, "own", "own").await;
        let ws = fresh(root).await;
        assert_eq!(head_of(Path::new(&ws.path)).await.unwrap(), own);
        let start = ws.upstream.unwrap();
        assert_eq!((start.ahead, start.behind), (1, 2));
        assert_eq!((start.started_from, start.fetch_error), (None, None));

        git(root, &["reset", "--hard", &upstream]).await.unwrap();
        let own = save(root, "own", "own").await;
        let ws = fresh(root).await;
        assert_eq!(head_of(Path::new(&ws.path)).await.unwrap(), own);
        assert_eq!(ws.started(), None, "nothing worth saying");
    }

    #[tokio::test]
    async fn fresh_work_with_nothing_upstream_starts_from_head() {
        let dir = repo().await;
        let root = dir.path();
        assert_eq!(fresh(root).await.upstream, None);

        let (dir, _remote, _) = repo_behind_its_upstream(true).await;
        let root = dir.path();
        git(root, &["checkout", "--detach"]).await.unwrap();
        let ws = fresh(root).await;
        assert_eq!((ws.upstream, ws.base), (None, None));
        assert_eq!(
            head_of(Path::new(&ws.path)).await.unwrap(),
            head_of(root).await.unwrap()
        );
    }

    #[tokio::test]
    async fn fresh_work_goes_by_the_last_fetch_when_upstream_is_unreachable() {
        for fetched in [true, false] {
            let (dir, remote, upstream) = repo_behind_its_upstream(fetched).await;
            let root = dir.path();
            let local = head_of(root).await.unwrap();
            drop(remote);
            let ws = fresh(root).await;
            let expected = if fetched { upstream } else { local };
            assert_eq!(head_of(Path::new(&ws.path)).await.unwrap(), expected);
            let said = ws.started().unwrap();
            assert!(said.contains("could not be fetched"), "{said}");
            assert_eq!(said.contains("Started from origin/main"), fetched, "{said}");
        }
    }

    /// The limit covers the wait for a turn too, or one stuck fetch would hold
    /// up every new plan in the project.
    #[tokio::test]
    async fn a_fetch_that_never_answers_is_given_up_on() {
        let (dir, _remote, upstream) = repo_behind_its_upstream(true).await;
        let root = dir.path();
        let _stuck = fetch_turn(root).lock_owned().await;
        let patience = Duration::from_millis(50);
        let start = compare_with_upstream(root, "main", patience).await.unwrap();
        assert!(start.fetch_error.unwrap().contains("no answer from origin"));
        assert_eq!(start.started_from, Some(upstream));
    }

    #[tokio::test]
    async fn plans_opened_together_all_start_from_upstream() {
        let (dir, _remote, upstream) = repo_behind_its_upstream(false).await;
        let root = dir.path();
        let all = tokio::join!(
            fresh(root),
            fresh(root),
            fresh(root),
            fresh(root),
            fresh(root),
            fresh(root)
        );
        for ws in [all.0, all.1, all.2, all.3, all.4, all.5] {
            let start = ws.upstream.unwrap();
            assert_eq!(start.fetch_error, None);
            assert_eq!(start.started_from.as_ref(), Some(&upstream));
        }
    }

    #[tokio::test]
    async fn work_from_upstream_lands_as_one_commit_on_top_of_it() {
        let (dir, _remote, upstream) = repo_behind_its_upstream(false).await;
        let root = dir.path();
        let ws = fresh(root).await;
        let tree = Path::new(&ws.path);
        save(tree, "work-a", "a").await;
        std::fs::write(tree.join("work-b"), "b").unwrap();

        assert_eq!(
            drawer(&ws).await,
            (vec!["work-a".into(), "work-b".into()], None)
        );
        let guarded = crate::review::unified(&ws).await.unwrap().unwrap();
        assert!(guarded.contains("work-a") && !guarded.contains("fix-one"));

        let commit = landed(merge(root, &ws, "The work").await.unwrap());
        assert_eq!(head_of(root).await.unwrap(), commit);
        assert_eq!(parents(root, &commit).await, [upstream]);
        assert_eq!(files_in(root, &commit).await, ["work-a", "work-b"]);
    }

    /// What an agent does by hand when it finds its branch is behind.
    #[tokio::test]
    async fn work_that_merged_upstream_itself_lands_the_same_way() {
        let (dir, _remote, upstream) = repo_behind_its_upstream(false).await;
        let root = dir.path();
        let local = head_of(root).await.unwrap();
        let mut ws = fresh(root).await;
        ws.upstream = None;
        let tree = PathBuf::from(&ws.path);
        git(&tree, &["reset", "--hard", &local]).await.unwrap();
        save(&tree, "work", "w").await;
        git(&tree, &["merge", "--no-edit", "origin/main"])
            .await
            .unwrap();

        assert_eq!(drawer(&ws).await, (vec!["work".into()], None));
        let commit = landed(merge(root, &ws, "The work").await.unwrap());
        assert_eq!(parents(root, &commit).await, [upstream]);
        assert_eq!(files_in(root, &commit).await, ["work"]);
    }

    #[tokio::test]
    async fn work_from_upstream_joins_a_local_branch_that_has_since_moved() {
        let (dir, _remote, upstream) = repo_behind_its_upstream(false).await;
        let root = dir.path();
        let ws = fresh(root).await;
        let tree = Path::new(&ws.path);
        save(tree, "work", "w").await;
        let own = save(root, "own", "own").await;

        // Prepared twice, as when a check between the two halves fails.
        let first = ready_to_land(root, &ws, "The work").await.unwrap();
        assert!(matches!(first, Ready::Land { rebased: true, .. }));
        let (files, note) = drawer(&ws).await;
        assert!(files.contains(&"work".to_string()));
        assert!(note.unwrap().contains("commits from the upstream of main"));
        let again = ready_to_land(root, &ws, "The work").await.unwrap();
        assert!(matches!(again, Ready::Land { rebased: false, .. }));

        let commit = landed(merge(root, &ws, "The work").await.unwrap());
        assert_eq!(parents(root, &commit).await, [own, upstream.clone()]);
        for name in ["fix-one", "fix-two", "own", "work"] {
            assert!(root.join(name).exists(), "{name} is missing");
        }
        let subject = git(root, &["log", "-1", "--format=%s"]).await.unwrap();
        assert_eq!(subject.trim(), "The work");

        // An issue's fix travels to origin alone, without the user's commit.
        let published = publish_commit(root, &commit, "fallback").await.unwrap();
        let Published::Default { commit, .. } = published else {
            panic!("a bare remote takes a direct push");
        };
        assert_eq!(parents(root, &commit).await, [upstream]);
        assert_eq!(files_in(root, &commit).await, ["work"]);
    }

    /// A project tracking origin, whose `main` has a commit origin must not get.
    async fn repo_with_a_private_commit() -> (tempfile::TempDir, tempfile::TempDir) {
        let (dir, remote, _) = repo_behind_its_upstream(true).await;
        let root = dir.path();
        git(root, &["merge", "--ff-only", "origin/main"])
            .await
            .unwrap();
        save(root, "private", "private").await;
        (dir, remote)
    }

    /// Publishes `commit`, which landed on `main`, and joins what was pushed.
    async fn publish_and_join(root: &Path, commit: &str) -> Option<String> {
        let published = publish_commit(root, commit, "fallback").await.unwrap();
        let Published::Default {
            branch,
            commit: copy,
        } = published
        else {
            panic!("a bare remote takes a direct push");
        };
        join_published(root, &branch, commit, &copy).await
    }

    /// Someone else pushes `name` to origin's main.
    async fn someone_pushes(remote: &Path, name: &str, text: &str) {
        let other = tempfile::tempdir().unwrap();
        let url = remote.to_string_lossy().to_string();
        let to = other.path();
        git(to, &["clone", "-q", &url, "."]).await.unwrap();
        git(to, &["config", "user.email", "o@o"]).await.unwrap();
        git(to, &["config", "user.name", "o"]).await.unwrap();
        save(to, name, text).await;
        git(to, &["push", "-q", "origin", "main"]).await.unwrap();
    }

    async fn missing_from_main(root: &Path) -> String {
        git(root, &["log", "--format=%s", "main..origin/main"])
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn published_copies_are_joined_without_touching_the_users_edits() {
        let (dir, _remote) = repo_with_a_private_commit().await;
        let root = dir.path();
        for name in ["issue-one", "issue-two"] {
            let fix = save(root, name, name).await;
            std::fs::write(root.join("README.md"), "unsaved").unwrap();
            std::fs::write(root.join("staged"), "staged").unwrap();
            git(root, &["add", "staged"]).await.unwrap();
            let before = git(root, &["status", "--porcelain"]).await.unwrap();

            let said = publish_and_join(root, &fix).await;
            assert_eq!(said.as_deref(), Some("Joined origin/main into main."));
            assert_eq!(missing_from_main(root).await, "");
            assert_eq!(git(root, &["status", "--porcelain"]).await.unwrap(), before);
            let changed = git(root, &["diff", "--name-only", &fix, "HEAD"]).await;
            assert_eq!(changed.unwrap(), "", "the join changed main's files");
            git(root, &["reset", "-q", "--hard"]).await.unwrap();
        }
        let origin = git(root, &["ls-tree", "--name-only", "origin/main"]).await;
        let origin = origin.unwrap();
        assert!(origin.contains("issue-two"), "{origin}");
        assert!(!origin.contains("private"), "{origin}");
    }

    #[tokio::test]
    async fn a_published_fix_that_is_the_same_commit_needs_no_join() {
        let (dir, _remote, _) = repo_behind_its_upstream(true).await;
        let root = dir.path();
        git(root, &["merge", "--ff-only", "origin/main"])
            .await
            .unwrap();
        let fix = save(root, "issue", "issue").await;
        assert_eq!(publish_and_join(root, &fix).await, None);
        assert_eq!(head_of(root).await.unwrap(), fix);
    }

    #[tokio::test]
    async fn joining_brings_in_what_someone_else_pushed() {
        let (dir, remote) = repo_with_a_private_commit().await;
        let root = dir.path();
        someone_pushes(remote.path(), "theirs", "theirs").await;
        let fix = save(root, "issue", "issue").await;
        std::fs::write(root.join("README.md"), "unsaved").unwrap();

        let said = publish_and_join(root, &fix).await;
        assert_eq!(said.as_deref(), Some("Joined origin/main into main."));
        assert_eq!(missing_from_main(root).await, "");
        for name in ["theirs", "issue", "private"] {
            assert!(root.join(name).exists(), "{name} is missing");
        }
        let edit = std::fs::read_to_string(root.join("README.md")).unwrap();
        assert_eq!(edit, "unsaved");
    }

    #[tokio::test]
    async fn a_join_that_conflicts_leaves_main_alone_and_says_so() {
        let (dir, remote) = repo_with_a_private_commit().await;
        let root = dir.path();
        someone_pushes(remote.path(), "private", "theirs").await;
        let fix = save(root, "issue", "issue").await;

        let said = publish_and_join(root, &fix).await.unwrap();
        assert!(said.contains("conflict in private"), "{said}");
        assert_eq!(head_of(root).await.unwrap(), fix);
        assert_eq!(git(root, &["status", "--porcelain"]).await.unwrap(), "");
        let trees = git(root, &["worktree", "list"]).await.unwrap();
        assert_eq!(trees.lines().count(), 1, "{trees}");
    }

    #[tokio::test]
    async fn edits_in_the_way_of_a_join_are_left_alone() {
        let (dir, remote) = repo_with_a_private_commit().await;
        let root = dir.path();
        someone_pushes(remote.path(), "README.md", "theirs").await;
        let fix = save(root, "issue", "issue").await;
        std::fs::write(root.join("README.md"), "unsaved").unwrap();

        let said = publish_and_join(root, &fix).await.unwrap();
        assert!(said.contains("uncommitted edits"), "{said}");
        assert_eq!(head_of(root).await.unwrap(), fix);
        let edit = std::fs::read_to_string(root.join("README.md")).unwrap();
        assert_eq!(edit, "unsaved");
    }

    #[tokio::test]
    async fn a_branch_that_does_not_track_origin_is_not_joined() {
        let (dir, _remote) = repo_with_a_private_commit().await;
        let root = dir.path();
        git(root, &["branch", "--unset-upstream"]).await.unwrap();
        let fix = save(root, "issue", "issue").await;
        assert_eq!(publish_and_join(root, &fix).await, None);
        assert_eq!(head_of(root).await.unwrap(), fix);
    }

    #[tokio::test]
    async fn a_join_that_conflicts_goes_back_with_the_work_intact() {
        let (dir, _remote, upstream) = repo_behind_its_upstream(false).await;
        let root = dir.path();
        let ws = fresh(root).await;
        let tree = Path::new(&ws.path);
        let work = save(tree, "README.md", "theirs").await;
        let own = save(root, "README.md", "ours").await;

        let Finish::Diverged(why) = merge(root, &ws, "The work").await.unwrap() else {
            panic!("a conflict is the agent's to settle");
        };
        assert!(why.contains("README.md"), "{why}");
        assert_eq!(head_of(tree).await.unwrap(), work);
        assert_eq!(head_of(root).await.unwrap(), own);

        // Settled as Build would, by merging main in.
        let _ = git(tree, &["merge", "main"]).await;
        save(tree, "README.md", "both").await;
        let commit = landed(merge(root, &ws, "The work").await.unwrap());
        assert_eq!(parents(root, &commit).await, [own, upstream]);
        assert_eq!(
            files_in(root, &commit).await,
            ["README.md", "fix-one", "fix-two"]
        );
    }

    #[tokio::test]
    async fn archiving_work_from_upstream_keeps_only_the_work() {
        let (dir, _remote, upstream) = repo_behind_its_upstream(false).await;
        let root = dir.path();
        let ws = fresh(root).await;
        save(Path::new(&ws.path), "work", "w").await;
        let file = root.join("saved.patch");
        let Finish::Settled(Outcome::Archived {
            base_commit,
            patch: Some(_),
            ..
        }) = archive(root, &ws, &file, "The work").await.unwrap()
        else {
            panic!("expected a patch");
        };
        assert_eq!(base_commit, upstream);
        let patch = std::fs::read_to_string(&file).unwrap();
        assert!(
            patch.contains("work") && !patch.contains("fix-one"),
            "{patch}"
        );
        git(root, &["reset", "--hard", &base_commit]).await.unwrap();
        git(root, &["am", "saved.patch"]).await.unwrap();
        assert!(root.join("work").exists());
    }

    #[tokio::test]
    async fn landing_reclaims_the_plans_build_artifacts() {
        let dir = repo().await;
        let root = dir.path();
        let workspace = prepare(root, &WorkspaceMode::Fresh, "build-something")
            .await
            .unwrap();
        let target = plan_target(root, &workspace).unwrap();
        std::fs::create_dir_all(target.join("debug")).unwrap();
        std::fs::write(target.join("debug/output"), "large build output").unwrap();

        std::fs::write(Path::new(&workspace.path).join("answer.txt"), "42").unwrap();
        git(Path::new(&workspace.path), &["add", "."])
            .await
            .unwrap();
        git(
            Path::new(&workspace.path),
            &["commit", "-m", "build something"],
        )
        .await
        .unwrap();

        assert!(matches!(
            merge(root, &workspace, "Build something").await.unwrap(),
            Finish::Settled(Outcome::Merged { .. })
        ));
        assert!(
            !target.exists(),
            "a settled plan must not retain its build directory"
        );
    }

    #[tokio::test]
    async fn preparing_a_worktree_prunes_only_orphaned_build_targets() {
        let dir = repo().await;
        let root = dir.path();
        let active = prepare(root, &WorkspaceMode::Fresh, "active")
            .await
            .unwrap();
        let active_target = plan_target(root, &active).unwrap();
        let orphan_target = root.join("target/plans/orphan");
        std::fs::create_dir_all(&active_target).unwrap();
        std::fs::create_dir_all(&orphan_target).unwrap();

        prepare(root, &WorkspaceMode::Fresh, "another")
            .await
            .unwrap();

        assert!(active_target.is_dir(), "a live worktree keeps its build");
        assert!(
            !orphan_target.exists(),
            "a target without a worktree must be pruned"
        );
    }

    /// Runs Cargo in a plan's worktree as its tools would, and returns what it
    /// and the program it built said.
    fn cargo_run(root: &Path, workspace: &Workspace) -> String {
        let tree = Path::new(&workspace.path);
        let out = std::process::Command::new(env!("CARGO"))
            .args(["run", "--manifest-path"])
            .arg(tree.join("Cargo.toml"))
            .current_dir(tree)
            // The dependency is a repository on this disk; its checkout must
            // not end up in the user's own Cargo home.
            .env("CARGO_HOME", root.join("target/cargo-home"))
            .env("CARGO_TARGET_DIR", plan_target(root, workspace).unwrap())
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("RUSTC_WRAPPER")
            .output()
            .unwrap();
        let said = [out.stdout, out.stderr].concat();
        let said = String::from_utf8(said).unwrap();
        assert!(out.status.success(), "{said}");
        said
    }

    /// The repository of [`repo`], as a program that depends on a crate from
    /// another repository, which has a build script.
    async fn rust_repo() -> (tempfile::TempDir, tempfile::TempDir) {
        let (dir, theirs) = (repo().await, repo().await);
        let manifest = |name: &str, more: &str| {
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{more}")
        };
        let write = |root: &Path, path: &str, body: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        let dep = theirs.path();
        write(dep, "Cargo.toml", &manifest("their-dep", ""));
        write(
            dep,
            "build.rs",
            "fn main() { let out = std::env::var(\"OUT_DIR\").unwrap(); \
             std::fs::write(out + \"/made.rs\", \"\\\"from their build script\\\"\").unwrap(); }",
        );
        write(
            dep,
            "src/lib.rs",
            "pub const MADE: &str = include!(concat!(env!(\"OUT_DIR\"), \"/made.rs\"));",
        );
        let root = dir.path();
        let needs = format!(
            "[dependencies]\ntheir-dep = {{ git = \"file://{}\" }}\n",
            dep.display()
        );
        write(root, "Cargo.toml", &manifest("ours", &needs));
        write(root, "src/main.rs", &program("the base"));
        write(root, ".gitignore", "/target\n");
        for at in [dep, root] {
            git(at, &["add", "."]).await.unwrap();
            git(at, &["commit", "-m", "a crate"]).await.unwrap();
        }
        (dir, theirs)
    }

    fn program(says: &str) -> String {
        format!("fn main() {{ println!(\"{says}, {{}}\", their_dep::MADE); }}\n")
    }

    async fn fresh(root: &Path) -> Workspace {
        prepare(root, &WorkspaceMode::Fresh, "work").await.unwrap()
    }

    /// With real Cargo, since what may be reused is Cargo's decision.
    #[tokio::test]
    async fn a_new_plan_reuses_only_the_dependencies_the_last_one_compiled() {
        let (dir, _theirs) = rust_repo().await;
        let root = dir.path();
        // Cut first, so its sources are older than everything the other builds:
        // Cargo would take the other's program for its own.
        let waiting = fresh(root).await;
        let first = fresh(root).await;
        assert!(!plan_target(root, &first).unwrap().exists(), "nothing kept");
        std::fs::write(
            Path::new(&first.path).join("src/main.rs"),
            program("the first"),
        )
        .unwrap();
        let said = cargo_run(root, &first);
        assert!(said.contains("Compiling their-dep"), "{said}");
        assert!(
            said.contains("the first, from their build script"),
            "{said}"
        );
        let landed = merge(root, &first, "First").await.unwrap();
        assert!(matches!(landed, Finish::Settled(_)));
        assert!(!plan_target(root, &first).unwrap().exists());
        seed_plan_target(root, Path::new(&waiting.path)).await;

        let (second, third) = tokio::join!(fresh(root), fresh(root));
        std::fs::remove_dir_all(plan_target(root, &third).unwrap()).unwrap();
        for (plan, says) in [(&waiting, "the base"), (&second, "the first")] {
            let said = cargo_run(root, plan);
            assert!(!said.contains("Compiling their-dep"), "{said}");
            assert!(said.contains("Compiling ours"), "{said}");
            assert!(said.contains(&format!("{says}, from their build script")));
        }
    }

    /// Each of these crates holds a path into the landed plan's target, which has
    /// gone, in a way Cargo does not correct.
    #[tokio::test]
    async fn a_new_plan_builds_again_the_dependencies_that_name_the_last_ones_target() {
        let (dir, theirs) = rust_repo().await;
        let (root, dep) = (dir.path(), theirs.path());
        let write = |root: &Path, path: &str, body: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        let script = |body: &str| {
            format!(
                "use std::{{env::var, fs::write}};\nfn main() {{\n\
                 let out = var(\"OUT_DIR\").unwrap();\n\
                 write(format!(\"{{out}}/data\"), \"fine\").unwrap();\n{body}\n}}\n"
            )
        };
        for (name, needs, build, lib) in [
            ("plain", "", "println!(\"cargo:DIR={out}\");", ""),
            (
                "lists",
                "",
                "write(format!(\"{out}/list\"), format!(\"{out}/data\")).unwrap();\n\
                 println!(\"cargo:LIST={out}/list\");",
                "",
            ),
            (
                "passes",
                "[dependencies]\nplain = { path = \"../plain\" }\n",
                "println!(\"cargo:FROM={}\", var(\"DEP_PLAIN_DIR\").unwrap());",
                "",
            ),
            (
                "linked",
                "",
                "let link = |to: &str, at: &str| {\n\
                 let _ = std::fs::remove_file(format!(\"{out}/{at}\"));\n\
                 std::os::unix::fs::symlink(to, format!(\"{out}/{at}\")).unwrap();\n};\n\
                 link(&format!(\"{out}/data\"), \"file\");\nlink(&out, \"folder\");",
                "",
            ),
            (
                "reads",
                "",
                "",
                "pub fn read() -> String { \
                 std::fs::read_to_string(concat!(env!(\"OUT_DIR\"), \"/data\")).unwrap() }",
            ),
        ] {
            let manifest = format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
                 links = \"{name}\"\n{needs}"
            );
            write(dep, &format!("{name}/Cargo.toml"), &manifest);
            write(dep, &format!("{name}/build.rs"), &script(build));
            write(dep, &format!("{name}/src/lib.rs"), lib);
        }
        let manifest = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
        let git_dep = |name: &str| format!("{name} = {{ git = \"file://{}\" }}\n", dep.display());
        let more = ["lists", "passes", "linked", "reads"].map(git_dep).concat();
        write(root, "Cargo.toml", &(manifest + &more));
        write(
            root,
            "build.rs",
            "use std::{env::var, fs::read_to_string};\nfn main() {\n\
             let list = read_to_string(var(\"DEP_LISTS_LIST\").unwrap()).unwrap();\n\
             read_to_string(list).unwrap();\n\
             read_to_string(var(\"DEP_PASSES_FROM\").unwrap() + \"/data\").unwrap();\n}\n",
        );
        write(
            root,
            "src/main.rs",
            "fn main() { println!(\"{}, {}\", their_dep::MADE, reads::read()); }\n",
        );
        for at in [dep, root] {
            git(at, &["add", "."]).await.unwrap();
            git(at, &["commit", "-m", "paths"]).await.unwrap();
        }

        let first = fresh(root).await;
        cargo_run(root, &first);
        let landed = merge(root, &first, "First").await.unwrap();
        assert!(matches!(landed, Finish::Settled(_)));

        let second = fresh(root).await;
        let said = cargo_run(root, &second);
        assert!(said.contains("from their build script, fine"), "{said}");
        for (name, again) in [
            ("their-dep", false),
            ("plain", false),
            ("lists", true),
            ("passes", true),
            ("linked", true),
            ("reads", true),
        ] {
            let compiled = said.contains(&format!("Compiling {name} "));
            assert_eq!(compiled, again, "{name}: {said}");
        }
    }

    /// What the user did not accept must leave nothing for later plans to run.
    #[tokio::test]
    async fn an_archived_plans_dependencies_are_not_kept() {
        let (dir, _theirs) = rust_repo().await;
        let root = dir.path();
        let plan = fresh(root).await;
        cargo_run(root, &plan);
        let patch = root.join("target/plan.patch");
        archive(root, &plan, &patch, "Not this").await.unwrap();
        assert!(!plan_target(root, &plan).unwrap().exists());
        assert!(!seed(root).exists());
    }

    /// A sealed plan can write anything to its target, and later plans run what
    /// is kept.
    #[tokio::test]
    async fn a_sealed_plans_dependencies_are_not_kept() {
        let (dir, _theirs) = rust_repo().await;
        let root = dir.path();
        let plan = fresh(root).await;
        cargo_run(root, &plan);
        discard_sealed_build(root, &plan).await.unwrap();
        let landed = merge(root, &plan, "Sealed").await.unwrap();
        assert!(matches!(landed, Finish::Settled(_)));
        assert!(!seed(root).exists());
    }

    #[tokio::test]
    async fn a_seed_that_cannot_be_copied_leaves_the_plan_to_start_empty() {
        let (dir, _theirs) = rust_repo().await;
        let root = dir.path();
        std::fs::create_dir_all(seed(root).join("debug")).unwrap();
        std::os::unix::fs::symlink("gone", seed(root).join("debug/dangling")).unwrap();
        let plan = fresh(root).await;
        assert!(Path::new(&plan.path).is_dir());
        assert!(!plan_target(root, &plan).unwrap().exists());
    }

    #[test]
    fn persisted_plan_ids_cannot_escape_the_build_target() {
        let workspace = Workspace {
            id: Some("../outside".to_string()),
            ..Workspace::in_place("/dev/city/.kingdom/a-plan")
        };
        assert_eq!(plan_target(Path::new("/dev/city"), &workspace), None);
    }

    /// The whole point of the feature: each mode must put the plan somewhere
    /// that really is what it claims to be, and two isolated plans must never
    /// land in the same directory. The user's trust that an agent is fenced in
    /// rests on this being true on disk rather than merely in the type.
    #[tokio::test]
    async fn each_mode_prepares_the_checkout_it_promises() {
        let dir = repo().await;
        let root = dir.path();
        let head = git(root, &["rev-parse", "HEAD"]).await.unwrap();

        // In place: the city itself, and nothing created.
        let here = prepare(root, &WorkspaceMode::InPlace, "here")
            .await
            .unwrap();
        assert_eq!(here.path, root.to_string_lossy());
        assert!(!here.is_isolated());
        assert!(
            !root.join(WORKTREE_DIR).exists(),
            "working in place must cut nothing"
        );

        // Fresh: its own directory, its own branch, the same commit.
        let fresh = prepare(root, &WorkspaceMode::Fresh, "tidy-the-sidebar")
            .await
            .unwrap();
        let fresh_path = PathBuf::from(&fresh.path);
        assert!(
            fresh_path.join("README.md").is_file(),
            "a fresh workspace must be a real checkout"
        );
        assert_eq!(
            git(&fresh_path, &["rev-parse", "HEAD"]).await.unwrap(),
            head,
            "a fresh worktree is cut from the city's current HEAD"
        );
        assert_ne!(
            fresh.branch.as_deref(),
            Some("main"),
            "a fresh worktree must not move a branch the user is using"
        );

        assert_eq!(
            fresh.branch.as_deref(),
            Some("kingdom/tidy-the-sidebar"),
            "a plan's branch is named after the plan, not after a uuid"
        );

        // A second fresh worktree must not collide with the first -- and with
        // names rather than uuids, an identical prompt collides by default, so
        // this is the ordinary case rather than a rare one.
        let other = prepare(root, &WorkspaceMode::Fresh, "tidy-the-sidebar")
            .await
            .unwrap();
        assert_ne!(
            fresh.path, other.path,
            "two plans must not share a checkout"
        );
        assert_eq!(
            other.branch.as_deref(),
            Some("kingdom/tidy-the-sidebar-2"),
            "a taken name is walked past, not refused"
        );

        // Branch: that branch, checked out.
        git(root, &["branch", "fix/parser"]).await.unwrap();
        let named = prepare(
            root,
            &WorkspaceMode::Branch("fix/parser".into()),
            "fix-the-parser",
        )
        .await
        .unwrap();
        assert_eq!(
            git(
                &PathBuf::from(&named.path),
                &["rev-parse", "--abbrev-ref", "HEAD"]
            )
            .await
            .unwrap()
            .trim(),
            "fix/parser"
        );

        // Where it was cut from, recorded while it is unambiguously true. This
        // is what a later merge trusts instead of asking the city's HEAD, which
        // by then may have moved.
        assert_eq!(
            fresh.base.as_deref(),
            Some("main"),
            "a workspace records the branch it was cut from"
        );

        // Isolation must not itself dirty the repo it is isolating.
        assert_eq!(
            git(root, &["status", "--porcelain"]).await.unwrap().trim(),
            "",
            "cutting worktrees must leave the city clean"
        );
    }

    /// The pictures the agent takes must be invisible to git, in every mode.
    ///
    /// This is the load-bearing half of keeping a screenshot until the user has
    /// finished with it. A file git reports as untracked sits in the middle of
    /// the plan's own `git status`, and the agent cleared exactly such files
    /// away mid-plan -- measured, in four real plans. Worse, `commit_pending`
    /// runs `git add -A` before merging, so anything left would land in the
    /// user's history.
    ///
    /// Asserted through git itself rather than by reading `info/exclude`,
    /// because what matters is git's answer, not the rule's spelling. Both
    /// modes, because in place the directory is in the user's own folder --
    /// which is precisely where an untracked file is least welcome.
    #[tokio::test]
    async fn a_plans_pictures_are_invisible_to_git_in_every_mode() {
        let dir = repo().await;
        let root = dir.path();

        for mode in [WorkspaceMode::Fresh, WorkspaceMode::InPlace] {
            let workspace = prepare(root, &mode, "look-at-the-sidebar").await.unwrap();
            let workspace_root = PathBuf::from(&workspace.path);

            let shots = workspace_root.join(crate::tools::ARTIFACT_DIR);
            std::fs::create_dir_all(&shots).unwrap();
            std::fs::write(shots.join("browser-screenshot-1.png"), "pretend").unwrap();

            assert_eq!(
                git(&workspace_root, &["status", "--porcelain"])
                    .await
                    .unwrap()
                    .trim(),
                "",
                "{mode:?}: a picture git can see is a picture the agent deletes"
            );

            // And the consequence that would outlive the plan: the commit both
            // endings make must not carry it.
            assert!(
                !commit_pending(&workspace_root, "Look at the sidebar")
                    .await
                    .unwrap(),
                "{mode:?}: there must be nothing to commit, so nothing to land"
            );
        }
    }

    /// The user asked to be fenced in. Quietly handing him the live folder
    /// instead would be the exact failure this feature exists to prevent, so a
    /// non-git city must refuse rather than downgrade.
    #[tokio::test]
    async fn a_city_without_git_refuses_isolation_rather_than_downgrading() {
        let dir = tempfile::tempdir().unwrap();
        let outcome = prepare(dir.path(), &WorkspaceMode::Fresh, "tidy-the-sidebar").await;
        assert!(matches!(outcome, Err(WorktreeError::NotARepo(_))));
    }

    /// Writes a file in a repository and commits it.
    async fn commit(repo: &Path, name: &str, body: &str) {
        std::fs::write(repo.join(name), body).unwrap();
        git(repo, &["add", "."]).await.unwrap();
        git(repo, &["commit", "-m", &format!("edit {name}")])
            .await
            .unwrap();
    }

    /// `rebased` says whether the base moved under the work, so it must be
    /// true exactly when it moved.
    #[tokio::test]
    async fn ready_to_land_says_whether_the_base_moved() {
        let dir = repo().await;
        let root = dir.path();

        let still = prepare(root, &WorkspaceMode::Fresh, "still").await.unwrap();
        commit(&PathBuf::from(&still.path), "a.txt", "a").await;
        let Ready::Land { rebased, .. } = ready_to_land(root, &still, "A").await.unwrap() else {
            panic!("must be ready to land");
        };
        assert!(
            !rebased,
            "nothing landed on the base, so nothing to re-check"
        );

        let moved = prepare(root, &WorkspaceMode::Fresh, "moved").await.unwrap();
        commit(&PathBuf::from(&moved.path), "b.txt", "b").await;
        commit(root, "c.txt", "c").await;
        let Ready::Land { rebased, .. } = ready_to_land(root, &moved, "B").await.unwrap() else {
            panic!("must be ready to land");
        };
        assert!(rebased, "the base moved, so the work must be re-checked");
    }

    /// Leaves what a git killed outright leaves in a worktree: an empty
    /// `index.lock` that no process has open.
    async fn abandon_index_lock(worktree: &Path) -> PathBuf {
        let path = git(worktree, &["rev-parse", "--git-path", "index.lock"])
            .await
            .unwrap();
        let lock = worktree.join(path.trim());
        std::fs::File::create_new(&lock).unwrap();
        lock
    }

    /// Lands `ws` past an abandoned lock, and checks `file` reached the base.
    async fn assert_lands_past_an_abandoned_lock(root: &Path, ws: &Workspace, file: &str) {
        let lock = abandon_index_lock(Path::new(&ws.path)).await;
        let commit = match ready_to_land(root, ws, "The work").await {
            Ok(Ready::Land { commit, .. }) => commit,
            Ok(Ready::Diverged(why)) => panic!("reported as a conflict: {why}"),
            Ok(_) => panic!("must be ready to land"),
            Err(e) => panic!("refused: {e}"),
        };
        assert!(!lock.exists(), "the abandoned lock is still there");
        landed(land(root, ws, &commit).await.unwrap());
        assert!(root.join(file).exists(), "{file} did not land");
    }

    #[tokio::test]
    async fn an_abandoned_index_lock_does_not_stop_uncommitted_work_landing() {
        let dir = repo().await;
        let root = dir.path();
        let ws = fresh(root).await;
        std::fs::write(Path::new(&ws.path).join("work"), "w").unwrap();

        assert_lands_past_an_abandoned_lock(root, &ws, "work").await;
    }

    #[tokio::test]
    async fn an_abandoned_index_lock_does_not_stop_committed_work_on_a_moved_base() {
        let dir = repo().await;
        let root = dir.path();
        let ws = fresh(root).await;
        commit(Path::new(&ws.path), "work", "w").await;
        commit(root, "other", "o").await;

        assert_lands_past_an_abandoned_lock(root, &ws, "work").await;
    }

    #[tokio::test]
    async fn an_abandoned_index_lock_is_not_reported_as_a_conflict_with_the_base() {
        let (dir, _remote, _upstream) = repo_behind_its_upstream(false).await;
        let root = dir.path();
        let ws = fresh(root).await;
        commit(Path::new(&ws.path), "work", "w").await;
        commit(root, "own", "o").await;

        assert_lands_past_an_abandoned_lock(root, &ws, "work").await;
    }

    /// Why `ws` cannot land, which must be a lock and not a conflict.
    async fn locked_out(root: &Path, ws: &Workspace) -> String {
        match ready_to_land(root, ws, "The work").await {
            Err(e @ WorktreeError::Locked(..)) => e.to_string(),
            Err(e) => panic!("the wrong error: {e}"),
            Ok(_) => panic!("landed past a lock that may be in use"),
        }
    }

    #[tokio::test]
    async fn a_lock_let_go_while_landing_waits_does_not_stop_it() {
        let dir = repo().await;
        let root = dir.path();
        let ws = fresh(root).await;
        commit(Path::new(&ws.path), "work", "w").await;
        let lock = index_lock(Path::new(&ws.path)).await.unwrap();
        std::fs::write(&lock, "an index").unwrap();

        let let_go = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            std::fs::remove_file(&lock).unwrap();
        };
        let (ready, ()) = tokio::join!(ready_to_land(root, &ws, "The work"), let_go);
        assert!(matches!(ready.unwrap(), Ready::Land { .. }));
    }

    #[tokio::test]
    async fn a_lock_that_may_be_in_use_is_kept_and_explained() {
        let dir = repo().await;
        let root = dir.path();
        let ws = fresh(root).await;
        let tree = Path::new(&ws.path);
        commit(tree, "work", "w").await;
        let lock = index_lock(tree).await.unwrap();

        let held = std::fs::File::create_new(&lock).unwrap();
        let why = locked_out(root, &ws).await;
        assert!(why.contains("has it open"), "{why}");
        assert!(why.contains(&*lock.to_string_lossy()), "{why}");
        assert!(lock.exists());
        drop(held);
        std::fs::remove_file(&lock).unwrap();

        // A commit has written its index and closed it, and waits on a hook.
        use std::os::unix::fs::PermissionsExt as _;
        let hook = dir.path().join(".git/hooks/pre-commit");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, "#!/bin/sh\nwhile [ ! -e go ]; do sleep 0.1; done\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(tree.join("work"), "more").unwrap();
        let committing = async { git(tree, &["commit", "-qam", "more"]).await.unwrap() };
        let landing = async {
            while std::fs::metadata(&lock).map_or(0, |m| m.len()) == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let why = locked_out(root, &ws).await;
            assert!(why.contains("waiting on a hook"), "{why}");
            assert!(lock.exists());
            std::fs::write(tree.join("go"), "").unwrap();
        };
        tokio::join!(committing, landing);
        assert!(!lock.exists(), "the commit finished undisturbed");
    }

    /// One that cannot be cleared does not hold up an archive with nothing to
    /// commit: the worktree is going anyway.
    #[tokio::test]
    async fn a_kept_lock_does_not_stop_a_clean_worktree_being_archived() {
        let dir = repo().await;
        let root = dir.path();
        let ws = fresh(root).await;
        commit(Path::new(&ws.path), "work", "w").await;
        let lock = index_lock(Path::new(&ws.path)).await.unwrap();
        std::fs::write(&lock, "an index").unwrap();
        let patch = root.join("work.patch");
        let done = archive(root, &ws, &patch, "The work").await.unwrap();
        assert!(matches!(done, Finish::Settled(_)));
        assert!(patch.exists());
    }

    /// A lock taken after the check is still not a conflict.
    #[tokio::test]
    async fn a_merge_refused_by_a_lock_is_not_called_a_conflict() {
        let dir = repo().await;
        let root = dir.path();
        let ws = fresh(root).await;
        let tree = Path::new(&ws.path);
        commit(tree, "work", "w").await;
        commit(root, "other", "o").await;
        for doing in ["rebase", "merge"] {
            abandon_index_lock(tree).await;
            let base = ws.base.as_deref().unwrap();
            let e = git(tree, &[doing, base]).await.unwrap_err();
            assert!(conflicted(tree, doing, e).await.is_err(), "{doing}");
            clear_index_lock(&ws).await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_lock_in_the_users_own_checkout_is_never_removed() {
        let dir = repo().await;
        let root = dir.path();
        let ws = fresh(root).await;
        commit(Path::new(&ws.path), "work", "w").await;
        let lock = abandon_index_lock(root).await;

        let here = Workspace::in_place(root.display().to_string());
        assert_eq!(clear_index_lock(&here).await.unwrap(), Lock::Absent);
        assert!(lock.exists());
        let finish = merge(root, &ws, "The work").await.unwrap();
        assert!(matches!(finish, Finish::Refused(_)));
        assert!(lock.exists());
        assert!(!root.join("work").exists());
    }

    #[tokio::test]
    async fn a_status_does_not_write_the_index() {
        let dir = repo().await;
        let root = dir.path();
        commit(root, "f", "same").await;
        let shop = crate::tools::Sandbox::new(Workspace::in_place(root.display().to_string()));
        let index = || std::fs::read(root.join(".git/index")).unwrap();
        let before = index();
        // Its old size and content with a new time, which a status would save.
        let touched = std::fs::File::options().write(true).open(root.join("f"));
        let old = std::time::SystemTime::now() - Duration::from_secs(3600);
        touched.unwrap().set_modified(old).unwrap();

        git(root, &["status"]).await.unwrap();
        assert!(index() == before, "the factory's own");
        let agent = || {
            let mut git = crate::disk::testing::git();
            git.arg("status").current_dir(root);
            git
        };
        agent()
            .envs(crate::tools::child_environment(&shop))
            .output()
            .unwrap();
        assert!(index() == before, "an agent's");
        // The same command without the setting does, so the above shows something.
        agent().env_remove("GIT_OPTIONAL_LOCKS").output().unwrap();
        assert!(index() != before);
    }

    /// The invariant the whole feature rests on: a merge that cannot be done
    /// must leave the user's project exactly as it was found.
    ///
    /// A half-merged working tree discovered hours later is far worse than a
    /// refusal read now -- the user would have no way of telling which of the
    /// files in front of him were his own work and which an agent's. So the
    /// abort matters as much as the refusal, and both are pinned here along
    /// with the worktree surviving, so the work is still there to retry with.
    #[tokio::test]
    async fn a_conflicted_merge_leaves_the_city_exactly_as_it_was() {
        let dir = repo().await;
        let root = dir.path();

        let workspace = prepare(root, &WorkspaceMode::Fresh, "tidy-the-sidebar")
            .await
            .unwrap();
        let worktree = PathBuf::from(&workspace.path);

        // The same file, edited two different ways.
        commit(&worktree, "README.md", "the plan's version").await;
        commit(root, "README.md", "the user's version").await;

        let before = head_of(root).await.unwrap();

        let finish = merge(root, &workspace, "Tidy the sidebar").await.unwrap();
        // `Diverged` and not `Refused`: git was asked and declined, which is the
        // one merge refusal an agent can clear. The conversation offers to send the
        // agent after the base branch on exactly this distinction, so a
        // regression that collapsed the two would take that button away.
        let Finish::Diverged(why) = finish else {
            panic!("a conflicting merge must be refused, not performed");
        };
        assert!(
            why.contains("README.md"),
            "the refusal must name the conflicting file; got: {why}"
        );

        assert_eq!(
            head_of(root).await.unwrap(),
            before,
            "a refused merge must not move the city's HEAD"
        );
        assert_eq!(
            git(root, &["status", "--porcelain"]).await.unwrap().trim(),
            "",
            "a refused merge must leave no conflict markers behind"
        );
        assert!(
            !root.join(".git").join("MERGE_HEAD").exists(),
            "a refused merge must be aborted, not left half-done"
        );
        assert!(
            worktree.join("README.md").is_file(),
            "the plan's work must survive a refusal, so it can be retried"
        );
    }

    /// The other side of that distinction, and the reason it is worth a variant.
    ///
    /// A city with the wrong branch checked out is refused **before git is ever
    /// asked to merge**, and it is the user's to clear: no agent can switch the
    /// branch in his own working copy, and moving it out from under him is
    /// precisely the collision this product exists to prevent. So it stays
    /// `Refused`, and the conversation offers no "catch up" button beside it -- which
    /// would point at the wrong hand entirely.
    #[tokio::test]
    async fn the_wrong_branch_checked_out_is_the_users_to_clear_not_the_agents() {
        let dir = repo().await;
        let root = dir.path();

        let workspace = prepare(root, &WorkspaceMode::Fresh, "tidy-the-sidebar")
            .await
            .unwrap();

        // The user wandered off `main` in his own checkout, which is his to do.
        git(root, &["checkout", "-b", "experiment"]).await.unwrap();

        let finish = merge(root, &workspace, "Tidy the sidebar").await.unwrap();
        let Finish::Refused(why) = finish else {
            panic!(
                "a city on the wrong branch is refused, and is not a divergence \
                 an agent could merge away"
            );
        };
        assert!(
            why.contains("main") && why.contains("experiment"),
            "the refusal must name both branches, or he cannot act on it: {why}"
        );

        // And a plan that never recorded a base is the third case: nowhere
        // certain to merge it, so nobody -- user or agent -- can be pointed at a
        // next move, and it stays `Refused` too.
        let mut baseless = workspace.clone();
        baseless.base = None;
        let Finish::Refused(_) = merge(root, &baseless, "Tidy the sidebar").await.unwrap() else {
            panic!("a plan with no recorded base has no divergence to settle");
        };
    }

    #[tokio::test]
    async fn landing_refuses_a_switched_or_detached_destination_after_verification() {
        let dir = repo().await;
        let root = dir.path();
        let ws = prepare(root, &WorkspaceMode::Fresh, "verified")
            .await
            .unwrap();
        let tree = Path::new(&ws.path);
        std::fs::write(tree.join("extra.txt"), "verified").unwrap();
        let Ready::Land {
            commit: expected, ..
        } = ready_to_land(root, &ws, "land").await.unwrap()
        else {
            panic!("expected a prepared commit");
        };
        let before = head_of(root).await.unwrap();
        assert_ne!(expected, before);
        git(root, &["branch", "other"]).await.unwrap();
        for target in ["other", "--detach"] {
            git(root, &["switch", target]).await.unwrap();
            let checkout = git(root, &["rev-parse", "--abbrev-ref", "HEAD"])
                .await
                .unwrap();
            assert!(matches!(
                land(root, &ws, &expected).await.unwrap(),
                Finish::Refused(_)
            ));
            assert_eq!(
                git(root, &["rev-parse", "--abbrev-ref", "HEAD"])
                    .await
                    .unwrap(),
                checkout
            );
            for name in ["main", "other", "HEAD"] {
                assert_eq!(
                    git(root, &["rev-parse", name]).await.unwrap().trim(),
                    before
                );
            }
            assert!(!root.join("extra.txt").exists());
            assert_eq!(head_of(tree).await.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn landing_requires_the_prepared_commit_on_the_named_base() {
        let dir = repo().await;
        let root = dir.path();
        let ws = prepare(root, &WorkspaceMode::Fresh, "verify-tip")
            .await
            .unwrap();
        let tree = Path::new(&ws.path);
        let Ready::Land {
            commit: expected, ..
        } = ready_to_land(root, &ws, "no changes").await.unwrap()
        else {
            panic!("expected a prepared commit");
        };
        // Git will return success (already up to date), but the destination
        // is now a different commit from the one we verified.
        commit(root, "user.txt", "user").await;
        let before = head_of(root).await.unwrap();
        let Finish::Refused(why) = land(root, &ws, &expected).await.unwrap() else {
            panic!("a successful git exit is not enough");
        };
        assert!(why.contains(&expected));
        assert_eq!(head_of(tree).await.unwrap(), expected);
        assert_eq!(head_of(root).await.unwrap(), before);
    }

    #[tokio::test]
    async fn landing_does_not_merge_a_new_unverified_order_tip() {
        let dir = repo().await;
        let root = dir.path();
        let ws = prepare(root, &WorkspaceMode::Fresh, "new-tip")
            .await
            .unwrap();
        let tree = Path::new(&ws.path);
        let Ready::Land {
            commit: expected, ..
        } = ready_to_land(root, &ws, "land").await.unwrap()
        else {
            panic!("expected a prepared commit");
        };
        commit(tree, "unchecked.txt", "new").await;
        assert!(matches!(
            land(root, &ws, &expected).await.unwrap(),
            Finish::Refused(_)
        ));
        assert_eq!(head_of(root).await.unwrap(), expected);
        assert!(tree.join("unchecked.txt").exists());
    }

    #[tokio::test]
    async fn a_changed_order_branch_refuses_writes() {
        let dir = repo().await;
        let root = dir.path();
        let ws = prepare(root, &WorkspaceMode::Fresh, "changed")
            .await
            .unwrap();
        let tree = Path::new(&ws.path);
        git(tree, &["switch", "-c", "personal"]).await.unwrap();
        std::fs::write(tree.join("personal.txt"), "personal").unwrap();
        assert!(ready_to_land(root, &ws, "land").await.is_err());
        assert!(land(root, &ws, &head_of(tree).await.unwrap())
            .await
            .is_err());
        assert!(archive(root, &ws, &root.join("archive.patch"), "archive")
            .await
            .is_err());
        assert_eq!(
            git(tree, &["status", "--porcelain"]).await.unwrap().trim(),
            "?? personal.txt"
        );
    }

    #[tokio::test]
    async fn a_partial_checkout_cannot_commit_the_parent_on_retry() {
        let dir = repo().await;
        let root = dir.path();
        let ws = prepare(root, &WorkspaceMode::Fresh, "interrupted")
            .await
            .unwrap();
        let tree = Path::new(&ws.path);
        std::fs::write(tree.join("extra.txt"), "order").unwrap();
        // The caller missed the successful landing. Recreate the directory
        // left behind when Windows couldn't unlink a file during removal.
        assert!(matches!(
            merge(root, &ws, "land").await.unwrap(),
            Finish::Settled(_)
        ));
        std::fs::create_dir_all(tree).unwrap();
        std::fs::write(tree.join("extra.txt"), "order").unwrap();
        std::fs::write(root.join("mine.txt"), "staged").unwrap();
        git(root, &["add", "mine.txt"]).await.unwrap();
        let head = head_of(root).await.unwrap();
        let staged = git(root, &["diff", "--cached"]).await.unwrap();
        let retry = ready_to_land(root, &ws, "retry").await;
        assert_eq!(head_of(root).await.unwrap(), head);
        assert!(retry.is_err());
        assert!(archive(root, &ws, &root.join("retry.patch"), "retry")
            .await
            .is_err());
        assert_eq!(head_of(root).await.unwrap(), head);
        assert_eq!(git(root, &["diff", "--cached"]).await.unwrap(), staged);
    }

    #[tokio::test]
    async fn a_locked_worktree_does_not_turn_a_landing_into_a_refusal() {
        let dir = repo().await;
        let root = dir.path();
        let ws = prepare(root, &WorkspaceMode::Fresh, "locked")
            .await
            .unwrap();
        let tree = Path::new(&ws.path);
        std::fs::write(tree.join("extra.txt"), "new").unwrap();
        // Like an open Windows handle, a Git lock denies removal after merge.
        git(root, &["worktree", "lock", &ws.path]).await.unwrap();
        let finish = merge(root, &ws, "Add extra").await.unwrap();
        let Finish::CleanupPending(Outcome::Merged { commit, into }, warning) = finish else {
            panic!("expected the landed commit with a cleanup warning");
        };
        assert_eq!(into, "main");
        assert_eq!(commit, head_of(root).await.unwrap());
        assert_eq!(
            std::fs::read_to_string(root.join("extra.txt")).unwrap(),
            "new"
        );
        assert!(warning.contains(&ws.path));
        assert!(tree.exists());
        assert_eq!(
            git(root, &["rev-parse", &ws.branch.unwrap()])
                .await
                .unwrap()
                .trim(),
            commit
        );
    }

    /// The happy path, and the answer to the question this module deferred:
    /// a worktree is disposable exactly when its work has landed.
    #[tokio::test]
    async fn a_clean_merge_lands_the_work_and_disposes_of_the_worktree() {
        let dir = repo().await;
        let root = dir.path();

        let workspace = prepare(root, &WorkspaceMode::Fresh, "tidy-the-sidebar")
            .await
            .unwrap();
        let worktree = PathBuf::from(&workspace.path);
        let branch = workspace.branch.clone().unwrap();

        // Uncommitted on purpose: the user should not have to tidy up before he
        // can finish, and a UI that offers no way to tidy would strand the work.
        std::fs::write(worktree.join("tower.rs"), "fn build() {}").unwrap();

        let finish = merge(root, &workspace, "Tidy the sidebar").await.unwrap();
        let Finish::Settled(Outcome::Merged { commit, into }) = finish else {
            panic!("a clean merge must settle as merged");
        };

        assert_eq!(into, "main");
        assert_eq!(commit, head_of(root).await.unwrap());
        assert!(
            root.join("tower.rs").is_file(),
            "the work must actually be in the project afterwards"
        );
        assert!(
            !worktree.exists(),
            "a landed worktree is disposable, and must be disposed of"
        );
        assert!(
            !branches(root).await.contains(&branch),
            "the plan's branch goes with its worktree once merged"
        );
    }

    /// The user's own uncommitted edit to a file the plan also changed, in a
    /// different place, must not stop the work landing -- and must survive it.
    #[tokio::test]
    async fn the_users_own_edit_elsewhere_in_a_file_does_not_stop_landing() {
        let dir = repo().await;
        let root = dir.path();
        let lines: Vec<String> = (1..=30).map(|n| format!("line {n}")).collect();
        std::fs::write(root.join("a.rs"), lines.join("\n") + "\n").unwrap();
        git(root, &["add", "."]).await.unwrap();
        git(root, &["commit", "-m", "a"]).await.unwrap();

        let workspace = prepare(root, &WorkspaceMode::Fresh, "edit-top")
            .await
            .unwrap();
        let worktree = PathBuf::from(&workspace.path);
        let mut theirs = lines.clone();
        theirs[0] = "plan's line".into();
        std::fs::write(worktree.join("a.rs"), theirs.join("\n") + "\n").unwrap();

        let mut mine = lines.clone();
        mine[29] = "user's line".into();
        std::fs::write(root.join("a.rs"), mine.join("\n") + "\n").unwrap();

        let finish = merge(root, &workspace, "Edit top").await.unwrap();
        match finish {
            Finish::Settled(Outcome::Merged { .. }) => {}
            Finish::Refused(why) => panic!("refused: {why}"),
            _ => panic!("the work must land"),
        }
        let text = std::fs::read_to_string(root.join("a.rs")).unwrap();
        assert!(text.contains("plan's line"), "{text}");
        assert!(
            text.contains("user's line"),
            "the user's edit is kept: {text}"
        );
    }

    /// An order that changes the only line of `a.rs`, ready to land.
    async fn order_changing_a_file(root: &Path) -> Workspace {
        std::fs::write(root.join("a.rs"), "original\n").unwrap();
        git(root, &["add", "."]).await.unwrap();
        git(root, &["commit", "-m", "a"]).await.unwrap();
        let workspace = fresh(root).await;
        std::fs::write(Path::new(&workspace.path).join("a.rs"), "plan's line\n").unwrap();
        workspace
    }

    /// Git exits 0 when putting autostashed edits back conflicts, so a landing
    /// must find the collision itself, before it touches the checkout.
    #[tokio::test]
    async fn unsafe_landing_over_a_colliding_edit_is_refused_untouched() {
        for staged in [false, true] {
            let dir = repo().await;
            let root = dir.path();
            let workspace = order_changing_a_file(root).await;
            std::fs::write(root.join("a.rs"), "user's line\n").unwrap();
            if staged {
                git(root, &["add", "a.rs"]).await.unwrap();
            }
            let head = head_of(root).await.unwrap();
            let status = git(root, &["status", "--porcelain"]).await.unwrap();

            let finish = merge(root, &workspace, "Edit a").await.unwrap();

            let text = std::fs::read_to_string(root.join("a.rs")).unwrap();
            assert_eq!(text, "user's line\n", "the user's file is untouched");
            assert_eq!(git(root, &["status", "--porcelain"]).await.unwrap(), status);
            assert_eq!(git(root, &["stash", "list"]).await.unwrap().trim(), "");
            assert_eq!(head_of(root).await.unwrap(), head, "main did not move");
            let Finish::Refused(why) = finish else {
                panic!("a landing over a colliding edit must be refused");
            };
            assert!(why.contains("a.rs"), "names the file: {why}");

            // Nothing was lost: with the edit gone, the same order lands.
            git(root, &["checkout", "HEAD", "--", "a.rs"])
                .await
                .unwrap();
            landed(merge(root, &workspace, "Edit a").await.unwrap());
        }
    }

    /// A checkout an earlier landing left conflicted: the refusal has to say
    /// which file is in the way and where the user's edits went.
    #[tokio::test]
    async fn unsafe_landing_over_unmerged_files_names_them_and_the_autostash() {
        let dir = repo().await;
        let root = dir.path();
        let earlier = order_changing_a_file(root).await;
        let next = fresh(root).await;
        std::fs::write(Path::new(&next.path).join("b.rs"), "next\n").unwrap();

        // Git's own doing, not `land`'s, so this holds however `land` behaves.
        git(Path::new(&earlier.path), &["commit", "-am", "earlier"])
            .await
            .unwrap();
        let tip = head_of(Path::new(&earlier.path)).await.unwrap();
        std::fs::write(root.join("a.rs"), "user's line\n").unwrap();
        git(root, &["merge", "--ff-only", "--autostash", &tip])
            .await
            .expect("git reports success although the edits conflict");
        let unmerged = git(root, &["diff", "--name-only", "--diff-filter=U"]).await;
        assert_eq!(unmerged.unwrap().trim(), "a.rs");

        let Finish::Refused(why) = merge(root, &next, "Add b").await.unwrap() else {
            panic!("a conflicted checkout cannot take a landing");
        };
        assert!(why.contains("a.rs"), "names the unmerged file: {why}");
        assert!(why.contains("stash@{0}"), "names the autostash: {why}");
        assert_eq!(head_of(root).await.unwrap(), tip, "main did not move");
    }

    /// An edit saved after the check: the work has landed, so it is reported
    /// as landed, and the user is told what git did to his edits.
    #[tokio::test]
    async fn a_conflict_putting_edits_back_is_reported_with_the_landing() {
        let dir = repo().await;
        let root = dir.path();
        let workspace = order_changing_a_file(root).await;
        let tree = Path::new(&workspace.path);
        git(tree, &["commit", "-am", "Edit a"]).await.unwrap();
        let tip = head_of(tree).await.unwrap();
        std::fs::write(root.join("a.rs"), "user's line\n").unwrap();

        let Forward::Moved {
            unrestored: Some(warning),
        } = fast_forward(root, "main", &tip).await.unwrap()
        else {
            panic!("main moved, and the edits did not go back");
        };
        assert_eq!(head_of(root).await.unwrap(), tip);
        assert!(warning.contains("a.rs"), "names the file: {warning}");
        assert!(warning.contains("stash@{0}"), "names the stash: {warning}");
    }

    #[tokio::test]
    async fn an_archive_with_failed_cleanup_keeps_the_branch_and_patch() {
        let dir = repo().await;
        let root = dir.path();
        let ws = prepare(root, &WorkspaceMode::Fresh, "busy").await.unwrap();
        let patch = root.join("saved.patch");
        std::fs::write(Path::new(&ws.path).join("extra.txt"), "saved").unwrap();
        git(root, &["worktree", "lock", &ws.path]).await.unwrap();
        let finish = archive(root, &ws, &patch, "Save work").await.unwrap();
        let Finish::CleanupPending(
            Outcome::Archived {
                branch,
                tip,
                pruned: false,
                ..
            },
            warning,
        ) = finish
        else {
            panic!("expected the saved branch with a cleanup warning");
        };
        assert!(warning.contains(&ws.path));
        assert_eq!(
            git(root, &["rev-parse", &branch]).await.unwrap().trim(),
            tip
        );
        git(root, &["apply", "--check", "saved.patch"])
            .await
            .unwrap();
        assert!(!root.join("extra.txt").exists());
    }

    /// WO-541: the user reset `main` to GitHub's while an order ran. The order
    /// then landed the commits he had just dropped as if they were its own.
    #[tokio::test]
    async fn work_lands_only_its_own_changes_after_its_base_is_reset() {
        let dir = repo().await;
        let root = dir.path();
        let first = head_of(root).await.unwrap();
        save(root, "other-order.md", "somebody else's work").await;
        let ws = prepare(root, &WorkspaceMode::Fresh, "mine").await.unwrap();
        save(Path::new(&ws.path), "mine.md", "this order's work").await;
        git(root, &["reset", "--hard", &first]).await.unwrap();

        let commit = landed(merge(root, &ws, "Mine").await.unwrap());

        assert_eq!(files_in(root, &commit).await, ["mine.md"]);
    }

    /// The same, when the agent has merged the reset `main` in meanwhile.
    #[tokio::test]
    async fn work_that_merged_its_reset_base_lands_only_its_own_changes() {
        let dir = repo().await;
        let root = dir.path();
        let first = head_of(root).await.unwrap();
        save(root, "other-order.md", "somebody else's work").await;
        let ws = prepare(root, &WorkspaceMode::Fresh, "mine").await.unwrap();
        let tree = Path::new(&ws.path);
        save(tree, "mine.md", "this order's work").await;
        git(root, &["reset", "--hard", &first]).await.unwrap();
        save(root, "new.md", "what main has now").await;
        git(tree, &["merge", "--no-edit", "main"]).await.unwrap();

        let commit = landed(merge(root, &ws, "Mine").await.unwrap());

        assert_eq!(files_in(root, &commit).await, ["mine.md"]);
        assert!(root.join("new.md").exists());
    }

    /// A project cloned from `origin`, whose `main` then moves on by a commit
    /// that holds `theirs`, as a squash merge does.
    async fn behind_origin(theirs: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let dir = repo().await;
        let origin = dir.path().to_path_buf();
        let root = origin.join("clone");
        git(&origin, &["clone", "-q", ".", "clone"]).await.unwrap();
        for (key, value) in [("user.email", "k@t"), ("user.name", "King")] {
            git(&root, &["config", key, value]).await.unwrap();
        }
        let on = checked_out(&origin).await.unwrap();
        git(&root, &["branch", "-M", &on]).await.unwrap();
        for (name, text) in theirs {
            std::fs::write(origin.join(name), text).unwrap();
            git(&origin, &["add", name]).await.unwrap();
        }
        git(&origin, &["commit", "-qm", "Squashed (#12)"])
            .await
            .unwrap();
        (dir, root)
    }

    async fn same(root: &Path, a: &str, b: &str) -> bool {
        git(root, &["rev-parse", a]).await.unwrap() == git(root, &["rev-parse", b]).await.unwrap()
    }

    #[tokio::test]
    async fn a_diverged_base_that_holds_nothing_new_is_levelled() {
        let (_dir, root) = behind_origin(&[("a.md", "a"), ("b.md", "b")]).await;
        let base = checked_out(&root).await.unwrap();
        // The same work, as two commits GitHub never had.
        save(&root, "a.md", "a").await;
        save(&root, "b.md", "b").await;

        let said = level(&root, "origin", &base).await.unwrap().unwrap();

        assert!(said.contains("had diverged"), "{said}");
        assert!(same(&root, "HEAD", &format!("origin/{base}")).await);
        assert_eq!(level(&root, "origin", &base).await, Ok(None));
    }

    #[tokio::test]
    async fn a_base_with_the_users_own_work_is_left_alone() {
        let (_dir, root) = behind_origin(&[("a.md", "a")]).await;
        let base = checked_out(&root).await.unwrap();
        save(&root, "a.md", "a").await;
        let own = save(&root, "own.md", "not pushed").await;

        let why = level(&root, "origin", &base).await.unwrap_err();

        assert!(why.contains("own.md"), "names the commit: {why}");
        assert_eq!(head_of(&root).await.unwrap(), own);
    }

    #[tokio::test]
    async fn a_base_under_uncommitted_edits_is_left_alone() {
        let (_dir, root) = behind_origin(&[("a.md", "a")]).await;
        let base = checked_out(&root).await.unwrap();
        save(&root, "mine.md", "one").await;
        git(&root, &["reset", "-q", "--soft", "HEAD^"])
            .await
            .unwrap();
        let at = head_of(&root).await.unwrap();

        let why = level(&root, "origin", &base).await.unwrap_err();
        assert!(why.contains("uncommitted"), "{why}");
        assert_eq!(head_of(&root).await.unwrap(), at);

        // An untracked file GitHub's version would replace stops it too.
        git(&root, &["reset", "-q"]).await.unwrap();
        std::fs::write(root.join("a.md"), "my notes").unwrap();
        assert!(level(&root, "origin", &base).await.is_err());
        assert_eq!(head_of(&root).await.unwrap(), at);
        assert_eq!(
            std::fs::read_to_string(root.join("a.md")).unwrap(),
            "my notes"
        );
    }

    #[tokio::test]
    async fn a_base_that_is_not_checked_out_is_levelled_too() {
        let (_dir, root) = behind_origin(&[("a.md", "a")]).await;
        let base = checked_out(&root).await.unwrap();
        git(&root, &["checkout", "-qb", "side"]).await.unwrap();

        level(&root, "origin", &base).await.unwrap().unwrap();

        assert!(same(&root, &base, &format!("origin/{base}")).await);
        assert_eq!(checked_out(&root).await.as_deref(), Some("side"));
    }

    /// A reviewer's commit on the pull request's branch is not pushed over.
    #[tokio::test]
    async fn a_pull_request_branch_somebody_pushed_to_is_left_alone() {
        let (_dir, root) = behind_origin(&[("a.md", "a")]).await;
        let base = checked_out(&root).await.unwrap();
        let ws = prepare_from_origin(&root, &base, "mine").await.unwrap();
        let tree = PathBuf::from(&ws.path);
        save(&tree, "mine.md", "work").await;
        let ready = async || {
            ready_for_pull_request(&root, &ws, &base, "topic", "Mine")
                .await
                .unwrap()
        };
        let Ready::Land { commit, .. } = ready().await else {
            panic!("it is ready");
        };
        let pushed = push_for_pull_request(&root, &ws, &base, "topic", &commit).await;
        assert_eq!(pushed.as_ref(), Ok(&commit));
        assert_eq!(pushed_whole(&ws).await.unwrap(), Some(commit));

        // More work goes on top of what is there.
        save(&tree, "more.md", "more").await;
        assert_eq!(pushed_whole(&ws).await.unwrap(), None);
        let Ready::Land { commit, .. } = ready().await else {
            panic!("it is ready again");
        };
        push_for_pull_request(&root, &ws, &base, "topic", &commit)
            .await
            .unwrap();

        git(&root, &["fetch", "-q", "origin"]).await.unwrap();
        git(&root, &["checkout", "-qb", "topic", "origin/topic"])
            .await
            .unwrap();
        save(&root, "theirs.md", "a reviewer's").await;
        git(&root, &["push", "-q", "origin", "topic"])
            .await
            .unwrap();
        assert!(matches!(ready().await, Ready::Refused(why) if why.contains("topic")));
    }

    /// WO-552: a closed order that changed nothing left its branch behind, and
    /// one project had collected 76 of them.
    #[tokio::test]
    async fn archiving_work_that_changed_nothing_leaves_no_branch() {
        let dir = repo().await;
        let root = dir.path();
        let ws = prepare(root, &WorkspaceMode::Fresh, "only-looked")
            .await
            .unwrap();
        let branch = ws.branch.clone().unwrap();
        let patch = root.join("archive").join("plan-1.patch");

        archive(root, &ws, &patch, "Only looked").await.unwrap();

        // Not `branches`, which leaves out the ones cut for worktrees.
        let left = git(root, &["branch", "--list", &branch]).await.unwrap();
        assert!(
            left.trim().is_empty(),
            "{branch} has no work on it, and was left behind"
        );
    }

    /// Archiving's whole promise: the checkout goes, the work does not.
    ///
    /// "This didn't work out" must never mean "and so it was deleted". The
    /// branch is reclaimed along with the checkout -- but only because the patch
    /// has been written first, so what is checked here is that the patch really
    /// does carry the work it is now solely responsible for.
    #[tokio::test]
    async fn archiving_keeps_the_work_recoverable() {
        let dir = repo().await;
        let root = dir.path();

        let workspace = prepare(root, &WorkspaceMode::Fresh, "tidy-the-sidebar")
            .await
            .unwrap();
        let worktree = PathBuf::from(&workspace.path);
        let target = plan_target(root, &workspace).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(worktree.join("folly.rs"), "fn doomed() {}").unwrap();

        let patch_path = dir.path().join("archive").join("plan-1.patch");
        let finish = archive(root, &workspace, &patch_path, "Tidy the sidebar")
            .await
            .unwrap();
        let Finish::Settled(Outcome::Archived {
            branch,
            tip,
            base_commit,
            patch,
            pruned,
            ..
        }) = finish
        else {
            panic!("archiving must settle as archived");
        };

        assert!(
            !worktree.exists(),
            "reclaiming the checkout is the point of archiving"
        );
        assert!(!target.exists(), "archiving reclaims the plan's build");
        assert!(pruned, "the plan's branch goes with its worktree");
        assert!(
            !branches(root).await.contains(&branch),
            "an archived plan must not leave its branch cluttering the city"
        );
        assert!(
            !root.join("folly.rs").exists(),
            "archived work must not land in the project"
        );

        // The shas are the only remaining coordinates of the work, so they have
        // to be real ones: `tip` for `git show`, `base_commit` for `git am` to
        // sit on top of.
        for sha in [&tip, &base_commit] {
            assert!(
                git(root, &["cat-file", "-e", sha]).await.is_ok(),
                "the outcome must record a commit that exists; got: {sha}"
            );
        }

        let patch = patch.expect("a plan that changed something has a patch");
        let body = std::fs::read_to_string(&patch).expect("the patch is on disk");
        assert!(
            body.contains("folly.rs") && body.contains("fn doomed()"),
            "the patch must carry the work, or it recovers nothing"
        );
    }

    /// A worktree is hidden from the repository; the service manifest is not.
    ///
    /// Both halves matter and they pull against each other, which is why this
    /// is pinned against real `git status` rather than by reading the exclude
    /// file back. The obvious rule -- `.kingdom/` -- silently fails the second
    /// half: git excludes the *directory* and never looks inside, so a
    /// negation for the manifest has nothing to act on and the project cannot
    /// commit the file that says what it needs to run.
    #[tokio::test]
    async fn the_service_manifest_stays_visible_while_worktrees_are_hidden() {
        let dir = repo().await;
        let root = dir.path();

        prepare(root, &WorkspaceMode::Fresh, "raise-the-well")
            .await
            .unwrap();

        let manifest = root.join(factory_core::services::MANIFEST_PATH);
        std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        std::fs::write(&manifest, "[[service]]\nname = \"db\"\n").unwrap();

        let status = git(root, &["status", "--porcelain", "--untracked-files=all"])
            .await
            .expect("git status");

        assert!(
            status.contains("services.toml"),
            "the project must be able to commit its own service manifest; \
             git said: {status:?}"
        );
        assert!(
            !status.contains("worktree") && !status.contains("draft"),
            "Kingdom's scratch folder must stay out of the repository; \
             git said: {status:?}"
        );
    }

    /// A repository excluded by the old rule is brought forward.
    ///
    /// Every project any previous Kingdom touched carries a bare `.kingdom/`
    /// line. Left in place it still hides the directory and wins over the new
    /// rule, so those projects -- the existing ones, the ones that matter --
    /// would never be able to commit a manifest.
    #[tokio::test]
    async fn a_repository_excluded_by_the_old_rule_is_brought_forward() {
        let dir = repo().await;
        let root = dir.path();

        // Exactly what a previous version of Kingdom wrote.
        let exclude = root.join(".git").join("info").join("exclude");
        std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
        std::fs::write(&exclude, "# something the user added\n*.tmp\n.kingdom/\n").unwrap();

        prepare(root, &WorkspaceMode::Fresh, "raise-the-well")
            .await
            .unwrap();

        let rules = std::fs::read_to_string(&exclude).unwrap();
        assert!(
            !rules.lines().any(|l| l.trim() == ".kingdom/"),
            "the old rule must go, or it still hides the manifest: {rules:?}"
        );
        assert!(
            rules.lines().any(|l| l.trim() == "*.tmp"),
            "the user's own rules must survive: {rules:?}"
        );

        let manifest = root.join(factory_core::services::MANIFEST_PATH);
        std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        std::fs::write(&manifest, "[[service]]\nname = \"db\"\n").unwrap();
        let status = git(root, &["status", "--porcelain", "--untracked-files=all"])
            .await
            .expect("git status");
        assert!(status.contains("services.toml"), "git said: {status:?}");
    }

    /// The draft dies with the checkout, which is why it must be read first.
    ///
    /// The whole timing constraint on filing a plan, pinned against real git
    /// rather than argued for in a comment. `.kingdom/` is excluded from the
    /// repository, so the draft is never committed and cannot be recovered from
    /// the branch or the patch -- and `worktree remove --force` then deletes
    /// it. Read before the disposal it survives; read after, it is gone.
    ///
    /// If this ever fails, `api::finish_plan` is filing nothing and every plan
    /// archived without approval loses its document.
    #[tokio::test]
    async fn a_draft_is_destroyed_with_the_worktree_that_held_it() {
        let dir = repo().await;
        let root = dir.path();

        let workspace = prepare(root, &WorkspaceMode::Fresh, "tidy-the-sidebar")
            .await
            .unwrap();
        let worktree = PathBuf::from(&workspace.path);

        let draft = worktree.join(crate::tools::propose_plan::DRAFT);
        std::fs::create_dir_all(draft.parent().unwrap()).unwrap();
        std::fs::write(&draft, "# The plan\n\nWhat I would do.\n").unwrap();

        // What `finish_plan` does, in the order it does it.
        let kept = crate::tools::propose_plan::draft_body(&workspace)
            .unwrap()
            .expect("the draft is readable while the worktree stands");

        let patch_path = dir.path().join("archive").join("plan-1.patch");
        archive(root, &workspace, &patch_path, "Tidy the sidebar")
            .await
            .unwrap();

        assert!(
            !draft.exists(),
            "the draft goes with the checkout -- this is what filing exists to survive"
        );
        assert!(
            crate::tools::propose_plan::draft_body(&workspace)
                .unwrap()
                .is_none(),
            "and there is nothing left to read afterwards"
        );
        assert!(
            kept.contains("What I would do."),
            "the copy read beforehand is the one that survives: {kept}"
        );

        // Not merely deleted -- never recoverable from git either, which is why
        // reading it out is the only option.
        let patch = std::fs::read_to_string(&patch_path).unwrap_or_default();
        assert!(
            !patch.contains("draft.md"),
            "an excluded file is never committed, so the patch cannot carry it"
        );
    }

    /// The destructive edge of pruning: a plan working on a branch the user
    /// named is working on *his* branch, which almost certainly has a life
    /// beyond this plan. Tidying up after ourselves must never reach that far.
    #[tokio::test]
    async fn archiving_never_deletes_a_branch_the_user_named() {
        let dir = repo().await;
        let root = dir.path();

        git(root, &["branch", "fix/parser"]).await.unwrap();
        let workspace = prepare(
            root,
            &WorkspaceMode::Branch("fix/parser".into()),
            "fix-the-parser",
        )
        .await
        .unwrap();
        let worktree = PathBuf::from(&workspace.path);
        std::fs::write(worktree.join("parser.rs"), "fn parse() {}").unwrap();

        let patch_path = dir.path().join("archive").join("plan-2.patch");
        let finish = archive(root, &workspace, &patch_path, "Tidy the sidebar")
            .await
            .unwrap();
        let Finish::Settled(Outcome::Archived { pruned, .. }) = finish else {
            panic!("archiving must settle as archived");
        };

        assert!(!pruned, "the user's own branch is not ours to reclaim");
        assert!(
            branches(root).await.contains(&"fix/parser".to_string()),
            "archiving must leave a branch the user named exactly where it was"
        );
    }

    /// A repository with a remote that carries `refs/pull/7/head`, the way
    /// GitHub does, one commit ahead of `main`. Returns the city and the sha.
    async fn repo_with_a_pull_request() -> (tempfile::TempDir, String) {
        let dir = repo().await;
        let root = dir.path();
        let remote = root.join(".remote.git");
        let remote_arg = remote.to_string_lossy().to_string();
        git(root, &["init", "-q", "--bare", &remote_arg])
            .await
            .unwrap();
        git(root, &["remote", "add", "origin", &remote_arg])
            .await
            .unwrap();
        git(root, &["push", "-q", "origin", "main"]).await.unwrap();

        // The author's change, made on a branch and pushed only as the pull
        // ref -- the user has no local branch for it, exactly as with a fork.
        git(root, &["checkout", "-q", "-b", "author"])
            .await
            .unwrap();
        std::fs::write(root.join("login.rs"), "fn login() {}").unwrap();
        git(root, &["add", "login.rs"]).await.unwrap();
        git(root, &["commit", "-q", "-m", "Add login"])
            .await
            .unwrap();
        let sha = head_of(root).await.unwrap();
        git(root, &["push", "-q", "origin", "author:refs/pull/7/head"])
            .await
            .unwrap();
        git(root, &["checkout", "-q", "main"]).await.unwrap();
        git(root, &["branch", "-D", "author"]).await.unwrap();
        (dir, sha)
    }

    fn pull_seven(sha: &str) -> factory_core::PullRequestRef {
        factory_core::PullRequestRef {
            number: 7,
            title: "Add login".into(),
            url: "https://github.com/o/r/pull/7".into(),
            base: "main".into(),
            head: "author".into(),
            head_sha: sha.into(),
            remote: "origin".into(),
            from_fork: false,
            head_repository: None,
            maintainer_can_modify: false,
        }
    }

    /// The whole checkout half of a review: the pull request lands in a
    /// worktree of its own at exactly its commit, on a scratch branch, with no
    /// stray fetch ref left behind -- and the user's checkout does not move.
    #[tokio::test]
    async fn a_pull_request_is_checked_out_at_its_own_commit() {
        let (dir, sha) = repo_with_a_pull_request().await;
        let root = dir.path();

        let mode = WorkspaceMode::PullRequest(pull_seven("stale"));
        let workspace = prepare(root, &mode, "").await.unwrap();
        let worktree = PathBuf::from(&workspace.path);

        assert_eq!(head_of(&worktree).await.unwrap(), sha);
        assert!(
            worktree.join("login.rs").is_file(),
            "the change is there to run"
        );
        assert_eq!(workspace.branch.as_deref(), Some("kingdom/pr-7-review"));
        assert_eq!(workspace.base.as_deref(), Some("main"));
        assert_eq!(
            workspace.mode.pull_request().map(|p| p.head_sha.as_str()),
            Some(sha.as_str()),
            "the record names the commit actually checked out, not the stale one asked for"
        );
        let scratch = git(root, &["for-each-ref", "refs/kingdom"]).await.unwrap();
        assert!(scratch.trim().is_empty(), "left behind: {scratch}");
        assert!(!root.join("login.rs").exists(), "the user's checkout moved");

        // A second review of the same pull request does not collide.
        let again = prepare(root, &mode, "").await.unwrap();
        assert_eq!(again.branch.as_deref(), Some("kingdom/pr-7-review-2"));
        assert_ne!(again.path, workspace.path);
    }

    /// Kingdom never merges a pull request, even when asked directly.
    #[tokio::test]
    async fn a_review_is_never_merged() {
        let (dir, sha) = repo_with_a_pull_request().await;
        let root = dir.path();
        let workspace = prepare(root, &WorkspaceMode::PullRequest(pull_seven(&sha)), "")
            .await
            .unwrap();
        let before = head_of(root).await.unwrap();

        let finish = merge(root, &workspace, "Tidy the sidebar").await.unwrap();
        assert!(matches!(finish, Finish::Refused(ref why) if why.contains("does not merge")));
        assert_eq!(head_of(root).await.unwrap(), before, "main moved");
        assert!(
            PathBuf::from(&workspace.path).is_dir(),
            "the review was torn down"
        );
    }

    /// Closing a review clears the checkout and its scratch branch -- and keeps
    /// anything the agent left in it, rather than throwing it away.
    #[tokio::test]
    async fn closing_a_review_clears_it_and_keeps_stray_edits() {
        let (dir, sha) = repo_with_a_pull_request().await;
        let root = dir.path();
        let workspace = prepare(root, &WorkspaceMode::PullRequest(pull_seven(&sha)), "")
            .await
            .unwrap();
        let worktree = PathBuf::from(&workspace.path);
        let target = plan_target(root, &workspace).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(worktree.join("login.rs"), "fn login() { todo!() }").unwrap();

        let patch_path = dir.path().join("archive").join("plan-9.patch");
        let finish = close_review(root, &workspace, &patch_path).await.unwrap();
        let Finish::Settled(Outcome::Reviewed {
            number,
            head,
            patch,
        }) = finish
        else {
            panic!("closing a review must settle as reviewed");
        };

        assert_eq!((number, head.as_str()), (7, sha.as_str()));
        assert_eq!(patch.as_deref(), Some(&*patch_path.to_string_lossy()));
        assert!(std::fs::read_to_string(&patch_path)
            .unwrap()
            .contains("todo!()"));
        assert!(!worktree.exists(), "the checkout is gone");
        assert!(!target.exists(), "closing a review reclaims its build");
        assert!(
            !git(root, &["branch", "--list", "kingdom/pr-7-review"])
                .await
                .unwrap()
                .contains("pr-7"),
            "the scratch branch is gone"
        );
    }

    /// The changes drawer shows a review exactly the pull request's own
    /// change -- measured against its base on the remote, so a commit the user
    /// has on his local `main` and the remote does not is not attributed to
    /// the author.
    #[tokio::test]
    async fn a_reviews_changes_are_the_pull_requests_alone() {
        let (dir, sha) = repo_with_a_pull_request().await;
        let root = dir.path();
        // Local work the remote has never seen.
        std::fs::write(root.join("mine.rs"), "fn mine() {}").unwrap();
        git(root, &["add", "mine.rs"]).await.unwrap();
        git(root, &["commit", "-q", "-m", "Mine"]).await.unwrap();

        let workspace = prepare(root, &WorkspaceMode::PullRequest(pull_seven(&sha)), "")
            .await
            .unwrap();
        let summary = crate::review::changes(&workspace).await;
        let paths: Vec<&str> = summary.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["login.rs"], "{summary:?}");
    }

    /// A clean review leaves no patch behind.
    #[tokio::test]
    async fn a_clean_review_closes_without_a_patch() {
        let (dir, sha) = repo_with_a_pull_request().await;
        let root = dir.path();
        let workspace = prepare(root, &WorkspaceMode::PullRequest(pull_seven(&sha)), "")
            .await
            .unwrap();
        let patch_path = dir.path().join("archive").join("plan-10.patch");

        let finish = close_review(root, &workspace, &patch_path).await.unwrap();
        assert!(matches!(
            finish,
            Finish::Settled(Outcome::Reviewed { patch: None, .. })
        ));
        assert!(!patch_path.exists());
    }

    /// Every commit message reachable from HEAD, newest first.
    async fn log(repo: &Path) -> Vec<String> {
        git(repo, &["log", "--format=%s"])
            .await
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The user asked for commits that read like his own: one per plan, named
    /// for the plan, with no merge commit and nothing about the tool.
    #[tokio::test]
    async fn a_merge_lands_as_one_plain_commit_named_for_the_plan() {
        let dir = repo().await;
        let root = dir.path();
        let workspace = prepare(root, &WorkspaceMode::Fresh, "tidy-the-sidebar")
            .await
            .unwrap();
        let worktree = PathBuf::from(&workspace.path);

        // The agent commits as it likes, and leaves some work uncommitted.
        commit(&worktree, "a.rs", "fn a() {}").await;
        commit(&worktree, "b.rs", "fn b() {}").await;
        std::fs::write(worktree.join("c.rs"), "fn c() {}").unwrap();

        let finish = merge(root, &workspace, "Tidy the sidebar").await.unwrap();
        assert!(matches!(finish, Finish::Settled(Outcome::Merged { .. })));

        assert_eq!(log(root).await, vec!["Tidy the sidebar", "first"]);
        let everything = git(root, &["log", "--format=%an %ae %s %b"]).await.unwrap();
        assert!(
            !everything.to_lowercase().contains("kingdom/")
                && !everything.contains("Kingdom")
                && !everything.contains("Merge"),
            "no trace of the tool in the user's history: {everything}"
        );
        for file in ["a.rs", "b.rs", "c.rs"] {
            assert!(root.join(file).is_file(), "{file} landed");
        }
    }

    /// The user's branch moved on while the plan worked, without touching the
    /// same lines: the work is replayed on top and still lands as one commit,
    /// with nothing left mid-rebase anywhere.
    #[tokio::test]
    async fn a_base_that_moved_cleanly_is_caught_up_without_a_merge_commit() {
        let dir = repo().await;
        let root = dir.path();
        let workspace = prepare(root, &WorkspaceMode::Fresh, "tidy-the-sidebar")
            .await
            .unwrap();
        let worktree = PathBuf::from(&workspace.path);

        commit(&worktree, "tower.rs", "fn tower() {}").await;
        commit(root, "wall.rs", "fn wall() {}").await;

        let finish = merge(root, &workspace, "Raise the tower").await.unwrap();
        assert!(matches!(finish, Finish::Settled(Outcome::Merged { .. })));
        assert_eq!(
            log(root).await,
            vec!["Raise the tower", "edit wall.rs", "first"]
        );
        assert!(root.join("tower.rs").is_file() && root.join("wall.rs").is_file());
        assert_eq!(
            git(root, &["status", "--porcelain"]).await.unwrap().trim(),
            ""
        );
    }

    /// The user's own *staged* work must never be swept into a plan's commit.
    /// The reason the city only ever fast-forwards.
    #[tokio::test]
    async fn the_kings_staged_work_stays_his() {
        let dir = repo().await;
        let root = dir.path();
        let workspace = prepare(root, &WorkspaceMode::Fresh, "tidy-the-sidebar")
            .await
            .unwrap();
        commit(&PathBuf::from(&workspace.path), "tower.rs", "fn tower() {}").await;

        std::fs::write(root.join("mine.rs"), "fn mine() {}").unwrap();
        git(root, &["add", "mine.rs"]).await.unwrap();

        merge(root, &workspace, "Raise the tower").await.unwrap();
        let landed = git(root, &["show", "--name-only", "--format=", "HEAD"])
            .await
            .unwrap();
        assert_eq!(
            landed.trim(),
            "tower.rs",
            "only the plan's work is in its commit"
        );
        assert!(git(root, &["status", "--porcelain"])
            .await
            .unwrap()
            .contains("A  mine.rs"));
    }

    /// [`repo_with_a_pull_request`], with the pull request's branch also on
    /// the remote under its own name, as GitHub has it -- which is what a fix
    /// is pushed to. Returns the bare remote's path too.
    /// Git in a bare repository, named with `--git-dir` so a user's
    /// `safe.bareRepository=explicit` does not refuse it.
    async fn git_bare(repo: &Path, args: &[&str]) -> Result<String, WorktreeError> {
        let dir = format!("--git-dir={}", repo.display());
        let mut all = vec![dir.as_str()];
        all.extend_from_slice(args);
        git(repo.parent().unwrap(), &all).await
    }

    async fn repo_with_a_pushable_pull_request() -> (tempfile::TempDir, String, PathBuf) {
        let (dir, sha) = repo_with_a_pull_request().await;
        let remote = dir.path().join(".remote.git");
        git_bare(&remote, &["update-ref", "refs/heads/author", &sha])
            .await
            .unwrap();
        (dir, sha, remote)
    }

    /// Somebody else pushes to the pull request: GitHub moves the branch and
    /// its `pull/N/head` together.
    async fn push_to_the_pull_request(root: &Path, remote: &Path, name: &str, body: &str) {
        let other = root.join(".someone-else");
        let remote_arg = remote.to_string_lossy().to_string();
        let other_arg = other.to_string_lossy().to_string();
        git(
            root,
            &["clone", "-q", "-b", "author", &remote_arg, &other_arg],
        )
        .await
        .unwrap();
        for args in [
            vec!["config", "user.email", "ada@example.test"],
            vec!["config", "user.name", "Ada"],
        ] {
            git(&other, &args).await.unwrap();
        }
        commit(&other, name, body).await;
        git(
            &other,
            &["push", "-q", "origin", "author", "author:refs/pull/7/head"],
        )
        .await
        .unwrap();
    }

    fn fixing_seven(sha: &str) -> WorkspaceMode {
        WorkspaceMode::PullRequestFix(pull_seven(sha))
    }

    /// A fix is cut from the pull request's own tip, on a branch of its own,
    /// and measured from that tip -- so the drawer shows the fix alone.
    #[tokio::test]
    async fn a_fix_is_cut_from_the_pull_requests_tip() {
        let (dir, sha, _) = repo_with_a_pushable_pull_request().await;
        let root = dir.path();
        let workspace = prepare(root, &fixing_seven("stale"), "").await.unwrap();

        assert_eq!(head_of(Path::new(&workspace.path)).await.unwrap(), sha);
        assert_eq!(workspace.branch.as_deref(), Some("kingdom/pr-7-fix"));
        assert_eq!(workspace.base.as_deref(), Some(sha.as_str()));
        assert_eq!(
            workspace.mode.fixing().map(|p| p.head_sha.as_str()),
            Some(sha.as_str())
        );
        assert!(
            workspace.mode.pull_request().is_none(),
            "a fix is not a review"
        );

        std::fs::write(
            Path::new(&workspace.path).join("login.rs"),
            "fn login(ok: bool) {}",
        )
        .unwrap();
        let summary = crate::review::changes(&workspace).await;
        let paths: Vec<&str> = summary.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["login.rs"], "only the fix: {summary:?}");
    }

    /// The whole of the feature: finishing a fix puts one plain commit on the
    /// pull request's branch on GitHub, and clears the checkout away.
    #[tokio::test]
    async fn finishing_a_fix_pushes_one_commit_to_the_pull_request() {
        let (dir, sha, remote) = repo_with_a_pushable_pull_request().await;
        let root = dir.path();
        let workspace = prepare(root, &fixing_seven(&sha), "").await.unwrap();
        let worktree = PathBuf::from(&workspace.path);
        let target = plan_target(root, &workspace).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        commit(&worktree, "login.rs", "fn login(user: &str) {}").await;
        std::fs::write(worktree.join("tests.rs"), "#[test] fn t() {}").unwrap();

        let finish = merge(root, &workspace, "Fix #7: Add login").await.unwrap();
        let Finish::Settled(Outcome::Pushed {
            number,
            branch,
            commit,
        }) = finish
        else {
            panic!("a clean fix must settle as pushed");
        };
        assert_eq!((number, branch.as_str()), (7, "author"));

        let tip = git_bare(&remote, &["rev-parse", "refs/heads/author"])
            .await
            .unwrap();
        assert_eq!(
            tip.trim(),
            commit,
            "the pull request's branch holds the fix"
        );
        assert_eq!(
            git_bare(&remote, &["log", "--format=%s", "-2", "author"])
                .await
                .unwrap(),
            "Fix #7: Add login\nAdd login\n",
            "one plain commit on top of the author's"
        );
        assert!(!worktree.exists(), "a pushed fix's checkout is disposed of");
        assert!(!target.exists(), "a pushed fix's build is disposed of");
        assert!(!git(root, &["branch", "--list", "kingdom/*"])
            .await
            .unwrap()
            .contains("pr-7-fix"));
        assert_eq!(
            git(root, &["for-each-ref", "refs/kingdom"])
                .await
                .unwrap()
                .trim(),
            "",
            "no scratch ref is left behind"
        );
    }

    /// WO-160: Ship sends a conflicting pull request back to be brought up to
    /// date, the fix merges the base in and resolves the conflict, and that
    /// merge must reach the pull request's branch. Squashing it flat leaves the
    /// base out of the branch's history, so GitHub still sees the conflict.
    #[tokio::test]
    async fn a_fix_that_merges_the_base_keeps_the_merge_when_pushed() {
        let (dir, sha, remote) = repo_with_a_pushable_pull_request().await;
        let root = dir.path();
        // The base moves on and touches the same file as the author.
        commit(root, "login.rs", "fn login(base: bool) {}").await;
        git(root, &["push", "-q", "origin", "main"]).await.unwrap();
        let base_tip = head_of(root).await.unwrap();

        let workspace = prepare(root, &fixing_seven(&sha), "").await.unwrap();
        let worktree = PathBuf::from(&workspace.path);
        git(&worktree, &["fetch", "-q", "origin", "main"])
            .await
            .unwrap();
        // Conflicts; resolve it the way Build would.
        let _ = git(&worktree, &["merge", "FETCH_HEAD"]).await;
        std::fs::write(
            worktree.join("login.rs"),
            "fn login(base: bool) { /* both */ }",
        )
        .unwrap();
        git(&worktree, &["add", "login.rs"]).await.unwrap();
        git(&worktree, &["commit", "-q", "--no-edit"])
            .await
            .unwrap();

        let finish = merge(root, &workspace, "Fix #7: Add login").await.unwrap();
        assert!(
            matches!(finish, Finish::Settled(Outcome::Pushed { .. })),
            "the fix must push"
        );
        let contains_base = git_bare(
            &remote,
            &[
                "merge-base",
                "--is-ancestor",
                &base_tip,
                "refs/heads/author",
            ],
        )
        .await;
        assert!(
            contains_base.is_ok(),
            "the pushed branch must hold the base it was brought up to date with, \
             or GitHub still sees the conflict"
        );
    }

    /// Every commit a fix pushes is read on GitHub, so neither the merge the
    /// agent makes nor the one made here may name the plan's branch or a ref of
    /// ours.
    #[tokio::test]
    async fn no_merge_a_fix_pushes_names_the_factorys_own_branches() {
        let (dir, sha, remote) = repo_with_a_pushable_pull_request().await;
        let root = dir.path();
        commit(root, "login.rs", "fn login(base: bool) {}").await;
        git(root, &["push", "-q", "origin", "main"]).await.unwrap();

        let workspace = prepare(root, &fixing_seven(&sha), "").await.unwrap();
        assert!(workspace.branch.as_deref().unwrap().starts_with("kingdom/"));
        let worktree = PathBuf::from(&workspace.path);
        let env = crate::tools::child_environment(&crate::tools::Sandbox::new(workspace.clone()));
        let agent = |args: &[&str]| {
            crate::disk::testing::git()
                .args(args)
                .current_dir(&worktree)
                .envs(env.clone())
                .output()
                .unwrap()
                .status
                .success()
        };
        assert!(!agent(&["merge", "-q", "origin/main"]), "it conflicts");
        std::fs::write(worktree.join("login.rs"), "fn login() { /* both */ }").unwrap();
        assert!(agent(&["add", "login.rs"]));
        assert!(agent(&["commit", "-q", "--no-edit"]));
        // Somebody pushes meanwhile, so the push merges their work in too.
        push_to_the_pull_request(root, &remote, "docs.md", "how to log in").await;

        let finish = merge(root, &workspace, "Fix #7: Add login").await.unwrap();
        assert!(matches!(finish, Finish::Settled(Outcome::Pushed { .. })));
        let pushed = format!("{sha}..author");
        let merges = ["log", "--merges", "--format=%s", &pushed];
        assert_eq!(
            git_bare(&remote, &merges).await.unwrap(),
            "Merge branch 'author'\nMerge remote-tracking branch 'origin/main'\n"
        );
        let all = git_bare(&remote, &["log", "--format=%B", &pushed])
            .await
            .unwrap();
        assert!(!all.contains("kingdom"), "{all}");
    }

    /// The case the user named: no permission to push is said plainly, and
    /// the work stays where it is so nothing is lost.
    #[tokio::test]
    async fn a_push_github_refuses_for_permission_is_said_plainly() {
        let (dir, sha, remote) = repo_with_a_pushable_pull_request().await;
        let root = dir.path();
        let hook = remote.join("hooks").join("pre-receive");
        std::fs::write(
            &hook,
            "#!/bin/sh\necho 'Permission to o/r.git denied to someone.' >&2\nexit 1\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let workspace = prepare(root, &fixing_seven(&sha), "").await.unwrap();
        let worktree = PathBuf::from(&workspace.path);
        commit(&worktree, "login.rs", "fn login(user: &str) {}").await;

        let Finish::Refused(why) = merge(root, &workspace, "Fix #7").await.unwrap() else {
            panic!("a refused push must be refused, not settled or diverged");
        };
        assert!(why.contains("don't have permission"), "{why}");
        assert!(
            why.contains("Permission to o/r.git denied"),
            "GitHub's words: {why}"
        );
        assert_eq!(
            git_bare(&remote, &["rev-parse", "author"])
                .await
                .unwrap()
                .trim(),
            sha,
            "nothing reached the branch"
        );
        assert!(
            worktree.join("login.rs").is_file(),
            "the work is still here"
        );
    }

    /// A fork closed to maintainers is refused before git is asked anything.
    #[tokio::test]
    async fn a_fork_closed_to_maintainers_is_refused_before_pushing() {
        let (dir, sha, remote) = repo_with_a_pushable_pull_request().await;
        let root = dir.path();
        let mut pr = pull_seven(&sha);
        pr.from_fork = true;
        pr.head_repository = Some("ada/r".into());
        let mut workspace = prepare(root, &WorkspaceMode::PullRequestFix(pr.clone()), "")
            .await
            .unwrap();
        workspace.mode = WorkspaceMode::PullRequestFix(pr);
        commit(Path::new(&workspace.path), "login.rs", "fn login() { ok }").await;

        let Finish::Refused(why) = merge(root, &workspace, "Fix #7").await.unwrap() else {
            panic!("must refuse");
        };
        assert!(why.contains("Allow edits by maintainers"), "{why}");
        assert_eq!(
            git_bare(&remote, &["rev-parse", "author"])
                .await
                .unwrap()
                .trim(),
            sha
        );
    }

    /// Somebody pushed to the pull request meanwhile, elsewhere in the code:
    /// the fix goes on top of their work. Never forced, never lost.
    #[tokio::test]
    async fn a_pull_request_that_moved_cleanly_takes_the_fix_on_top() {
        let (dir, sha, remote) = repo_with_a_pushable_pull_request().await;
        let root = dir.path();
        let workspace = prepare(root, &fixing_seven(&sha), "").await.unwrap();
        commit(
            Path::new(&workspace.path),
            "login.rs",
            "fn login(u: &str) {}",
        )
        .await;
        push_to_the_pull_request(root, &remote, "docs.md", "how to log in").await;

        let finish = merge(root, &workspace, "Fix #7").await.unwrap();
        assert!(
            matches!(finish, Finish::Settled(Outcome::Pushed { .. })),
            "clean"
        );
        assert_eq!(
            git_bare(&remote, &["log", "--format=%s", "-3", "author"])
                .await
                .unwrap(),
            "Fix #7\nedit docs.md\nAdd login\n"
        );
    }

    /// The same, touching the same lines: a divergence the agent can be sent to
    /// settle, and the author's push is untouched.
    #[tokio::test]
    async fn a_pull_request_that_moved_into_the_fix_is_a_divergence() {
        let (dir, sha, remote) = repo_with_a_pushable_pull_request().await;
        let root = dir.path();
        let workspace = prepare(root, &fixing_seven(&sha), "").await.unwrap();
        let worktree = PathBuf::from(&workspace.path);
        commit(&worktree, "login.rs", "fn login(mine: &str) {}").await;
        push_to_the_pull_request(root, &remote, "login.rs", "fn login(theirs: u8) {}").await;
        let theirs = git_bare(&remote, &["rev-parse", "author"]).await.unwrap();

        let Finish::Diverged(why) = merge(root, &workspace, "Fix #7").await.unwrap() else {
            panic!("a conflicting move must be a divergence");
        };
        assert!(
            why.contains("login.rs") && why.contains("moved on"),
            "{why}"
        );
        assert_eq!(
            git_bare(&remote, &["rev-parse", "author"]).await.unwrap(),
            theirs
        );
        let rebasing = git(&worktree, &["rev-parse", "--git-path", "rebase-merge"])
            .await
            .unwrap();
        let rebasing = worktree.join(rebasing.trim());
        assert!(
            !rebasing.exists()
                && git(&worktree, &["status", "--porcelain"])
                    .await
                    .unwrap()
                    .trim()
                    .is_empty(),
            "nothing is left mid-rebase"
        );
        assert!(std::fs::read_to_string(worktree.join("login.rs"))
            .unwrap()
            .contains("mine"));
    }

    /// Moves `main` on the remote, as another merge would.
    async fn move_main(root: &Path, name: &str, body: &str) {
        git(root, &["checkout", "-q", "main"]).await.unwrap();
        commit(root, name, body).await;
        git(root, &["push", "-q", "origin", "main"]).await.unwrap();
    }

    /// A pull request behind its base takes a merge of it, pushed plainly.
    #[tokio::test]
    async fn a_pull_request_behind_its_base_is_caught_up_with_a_merge() {
        let (dir, sha, remote) = repo_with_a_pushable_pull_request().await;
        let root = dir.path();
        move_main(root, "docs.md", "elsewhere").await;
        let got = catch_up_pull_request(root, &pull_seven(&sha), "main", "WO-1")
            .await
            .unwrap();
        assert!(matches!(got, CatchUp::Pushed(_)), "{got:?}");
        let tip = git_bare(&remote, &["rev-parse", "author"]).await.unwrap();
        let main = git_bare(&remote, &["rev-parse", "main"]).await.unwrap();
        assert!(git_bare(
            &remote,
            &["merge-base", "--is-ancestor", main.trim(), tip.trim()]
        )
        .await
        .is_ok());
        assert!(
            git_bare(&remote, &["merge-base", "--is-ancestor", &sha, tip.trim()])
                .await
                .is_ok(),
            "the author's commit is kept, not rewritten"
        );
        assert!(!root.join(WORKTREE_DIR).join("catch-up-WO-1").exists());
    }

    /// A real conflict is named and nothing is pushed or left behind.
    #[tokio::test]
    async fn a_pull_request_conflicting_with_its_base_names_the_files() {
        let (dir, sha, remote) = repo_with_a_pushable_pull_request().await;
        let root = dir.path();
        move_main(root, "login.rs", "fn login(other: u8) {}").await;
        let got = catch_up_pull_request(root, &pull_seven(&sha), "main", "WO-1")
            .await
            .unwrap();
        assert_eq!(got, CatchUp::Conflicts(vec!["login.rs".into()]));
        assert_eq!(
            git_bare(&remote, &["rev-parse", "author"])
                .await
                .unwrap()
                .trim(),
            sha
        );
        assert!(!root.join(WORKTREE_DIR).join("catch-up-WO-1").exists());
    }

    /// Only git's words for a moved branch are a divergence; the rest are the
    /// user's to read, and permission ones say so first.
    #[test]
    fn push_refusals_are_sorted_by_whose_move_it_is() {
        let pr = pull_seven("abc");
        assert!(matches!(
            push_refusal(&pr, "! [rejected] HEAD -> author (non-fast-forward)"),
            Finish::Diverged(_)
        ));
        for said in [
            "remote: Permission to o/r.git denied to ada.\nfatal: ... 403",
            "remote: error: GH006: Protected branch update failed for refs/heads/author.",
            "fatal: could not read Username for 'https://github.com': terminal prompts disabled",
            "git@github.com: Permission denied (publickey).",
        ] {
            let Finish::Refused(why) = push_refusal(&pr, said) else {
                panic!("{said}");
            };
            assert!(why.contains("don't have permission"), "{said} -> {why}");
        }
        let Finish::Refused(why) = push_refusal(&pr, "fatal: the remote hung up") else {
            panic!("an unknown refusal is still a refusal");
        };
        assert!(why.contains("the remote hung up") && !why.contains("permission"));
    }
}
