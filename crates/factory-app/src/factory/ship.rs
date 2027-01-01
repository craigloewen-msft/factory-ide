//! The ship station: landing an item's work, safely.
//!
//! The same steps as the user's Merge button, with one more in the middle:
//! the work is squashed onto the tip of its base, the line's checks are run
//! again **on that commit**, and only then is the base moved forward. Two
//! items that each passed on their own can still break each other; this is
//! where that is caught, and the second goes back to be built again rather
//! than landing.
//!
//! One ship at a time per project, through the project's merge queue lease
//! (see `leases`), so the tip a re-check ran on is still the tip when the
//! base moves. The floor shows who is waiting behind whom.

use factory_core::flow::Event;
use factory_core::{ItemState, LeaseMode, Timestamp, WorkItem};
use std::path::Path;

/// Lands `item`'s work, or says why not. Always returns an event: shipping
/// cannot leave an item without an answer.
///
/// `cut_off` says a restart or a stop ended an earlier try. It may have rebased
/// the work and never compiled it, so the work is compiled whether or not this
/// try finds the base moved.
pub async fn ship(item: &WorkItem, cut_off: bool) -> Event {
    // A pull request lands on GitHub, but still waits its turn in the
    // project's merge queue: two merged at once is how the second ends up
    // conflicting. Nothing of the user's branch is touched until it merged.
    let who = item.id.clone();
    let _held = match super::leases::acquire(
        &super::leases::merge_queue(item.project.as_str()),
        LeaseMode::Exclusive,
        &super::leases::holder(&item.id),
        None,
        || super::engine::item(&item.id).is_some_and(|i| i.state == ItemState::Running),
        move |w| super::engine::note_waiting(&who, w),
    )
    .await
    {
        Ok(held) => held,
        // Stopped while it queued; this answer will be refused.
        Err(why) => return Event::ShipRefused { why },
    };
    if let Some(number) = pull_request_to_merge(item) {
        return ship_pull_request(item, number).await;
    }

    let Some(run) = item.run.clone() else {
        return Event::ShipRefused {
            why: format!("{} has no work to land: nothing was ever built.", item.id),
        };
    };
    let found = {
        let Ok(kingdom) = crate::api::lock() else {
            return Event::ShipRefused {
                why: "The factory's records could not be read.".into(),
            };
        };
        kingdom.plan(&run).and_then(|p| {
            let city = kingdom.city(&p.city)?;
            Some((
                p.workspace.clone(),
                city.checkout(&kingdom.root),
                std::path::PathBuf::from(&kingdom.root),
                p.status.is_settled(),
                p.isolation.is_sealed(),
            ))
        })
    };
    let Some((workspace, city_root, root, settled, sealed)) = found else {
        return Event::ShipRefused {
            why: format!("{}'s run is no longer in the records.", item.id),
        };
    };
    if settled {
        return Event::ShipRefused {
            why: format!("{}'s workspace was already closed.", item.id),
        };
    }

    let doing = |what: &str| super::engine::note_doing(&item.id, Some(what.to_string()));
    match pull_request_base(item, &city_root).await {
        Err(why) => return Event::ShipRefused { why },
        // Work begun on a side branch lands there, unless it is an issue's fix.
        Ok(Some(base))
            if workspace.is_isolated()
                && (item.issue_number().is_some() || workspace.base.as_ref() == Some(&base)) =>
        {
            let work = Work {
                run: &run,
                workspace: &workspace,
                city_root: &city_root,
                root: &root,
                sealed,
                cut_off,
            };
            return ship_in_pull_request(item, work, &base).await;
        }
        Ok(_) => {}
    }
    doing("bringing the work onto the latest base");
    let message = commit_message(item);
    // Shipping runs no tests: Build's agent ran them. It brings the work onto
    // the latest base, sends a conflict back to Build, and lands. When the base
    // moved, the rebased tree was never compiled, so a Rust project gets a
    // `cargo check` first: two orders can rebase cleanly yet not build together.
    let id = &item.id;
    super::engine::note_command_started(id, "ship: rebase onto base", "git rebase + squash");
    let ready = {
        // Cut off half-way, a rebase leaves a worktree no later try can use.
        let _whole = crate::self_update::unbreakable().await;
        crate::worktree::ready_to_land(&city_root, &workspace, &message).await
    };
    super::engine::note_command_finished(id, Some(if ready.is_ok() { 0 } else { 1 }));
    let expected = match ready {
        Ok(crate::worktree::Ready::Land { rebased, commit }) => {
            if rebased || cut_off {
                if let Some(why) = check_after_rebase(id, Path::new(&workspace.path), sealed).await
                {
                    return Event::ShipNeedsRework {
                        why,
                        results: Vec::new(),
                    };
                }
            }
            Some(commit)
        }
        Ok(crate::worktree::Ready::InPlace(_)) => None,
        Ok(crate::worktree::Ready::Refused(why)) => return Event::ShipRefused { why },
        Ok(crate::worktree::Ready::Diverged(why)) => {
            return Event::ShipNeedsRework {
                why: format!(
                    "It no longer applies cleanly on the latest base. Bring it up to date \
                     and resolve the conflicts.\n\n{why}"
                ),
                results: Vec::new(),
            }
        }
        Err(e) => {
            return Event::ShipRefused {
                why: format!("git failed while preparing to land: {e}"),
            }
        }
    };

    // To the end: a restart must not cut a landing in half.
    let _whole = crate::self_update::unbreakable().await;
    if !super::engine::item(id).is_some_and(|i| i.state == ItemState::Running) {
        // This answer will be refused, as above.
        return Event::ShipRefused {
            why: "Stopped before the work landed.".into(),
        };
    }
    doing("landing the commit");
    crate::terminal::shutdown(&run);
    crate::namespaces::shutdown(&run);
    if sealed {
        if let Err(e) = crate::worktree::discard_sealed_build(&city_root, &workspace).await {
            return Event::ShipRefused {
                why: format!("The sealed work's build folder could not be removed: {e}"),
            };
        }
    }

    super::engine::note_command_started(
        id,
        "ship: landing",
        if workspace.is_isolated() {
            "git land (fast-forward base)"
        } else {
            "git merge --squash"
        },
    );
    let finish = if let Some(commit) = expected {
        crate::worktree::land(&city_root, &workspace, &commit).await
    } else {
        crate::worktree::merge(&city_root, &workspace, &message).await
    };
    super::engine::note_command_finished(id, Some(if finish.is_ok() { 0 } else { 1 }));
    let finish = match finish {
        Ok(f) => f,
        Err(e) => {
            return Event::ShipRefused {
                why: format!("git failed while landing: {e}"),
            }
        }
    };

    let landed = match &finish {
        crate::worktree::Finish::Settled(factory_core::Outcome::Merged { commit, into })
        | crate::worktree::Finish::CleanupPending(
            factory_core::Outcome::Merged { commit, into },
            _,
        ) => Some((commit.clone(), into.clone())),
        _ => None,
    };
    let why = match &finish {
        crate::worktree::Finish::Refused(w) | crate::worktree::Finish::Diverged(w) => w.clone(),
        _ => String::new(),
    };
    note_warning(id, &finish);
    let _ = crate::api::conclude(&run, &workspace, &root, None, finish).await;

    match landed {
        Some((commit, into)) => {
            if let Some(n) = item.issue_number() {
                publish_issue_fix(item, &city_root, n, &commit, &into).await;
            }
            Event::Shipped { commit, into }
        }
        None if why.is_empty() => Event::ShipRefused {
            why: "The work did not land, and git gave no reason.".into(),
        },
        None => Event::ShipRefused { why },
    }
}

/// The branch `item`'s work must reach by pull request: `origin`'s default
/// branch, when that takes changes no other way. A commit on local `main` would
/// then never be the one GitHub ends up with, and the two would diverge.
///
/// `None` for a security advisory, whose fix never leaves the machine. `Err`
/// when GitHub could not be asked.
pub(super) async fn pull_request_base(
    item: &WorkItem,
    city_root: &Path,
) -> Result<Option<String>, String> {
    if item.advisory().is_some() || !crate::github::is_origin(city_root).await {
        return Ok(None);
    }
    let base = match crate::worktree::default_branch(city_root).await {
        Ok(base) => base,
        // GitHub may still answer for the branch last known to be the default.
        // With no rule there, the work lands here and says it was not published.
        Err(e) => {
            return match crate::worktree::last_known_default(city_root).await {
                Some(base)
                    if crate::github::requires_pull_request(city_root, &base).await
                        == Ok(false) =>
                {
                    Ok(None)
                }
                _ => Err(format!("origin could not be reached: {e}")),
            }
        }
    };
    let required = crate::github::requires_pull_request(city_root, &base).await?;
    Ok(required.then_some(base))
}

/// A run's finished work, and where it is.
struct Work<'a> {
    run: &'a factory_core::PlanId,
    workspace: &'a factory_core::Workspace,
    city_root: &'a Path,
    root: &'a Path,
    sealed: bool,
    cut_off: bool,
}

/// Ships work to a `base` that takes only pull requests: pushes it to a branch
/// of its own and opens one, for the user to merge. Nothing lands on local
/// `base`, which follows once he has (see `watch`).
///
/// The branch has the same name on every try, so one that was cut off is taken
/// up where it was: its branch is pushed to again, and its pull request reused.
async fn ship_in_pull_request(item: &WorkItem, work: Work<'_>, base: &str) -> Event {
    use crate::worktree::{Finish, Ready};
    let Work {
        run,
        workspace,
        city_root,
        root,
        sealed,
        cut_off,
    } = work;
    let id = &item.id;
    let doing = |what: &str| super::engine::note_doing(id, Some(what.to_string()));
    let refused = |why: String| Event::ShipRefused { why };

    let branch = pull_request_branch(item, workspace);
    doing("looking for its pull request on GitHub");
    let found = match crate::github::pull_request_from(city_root, &branch).await {
        Ok(found) => found,
        Err(why) => return refused(why),
    };
    let merged = found.as_ref().is_some_and(|(_, merged)| *merged);

    let mut commit;
    if merged {
        // The user merged what an earlier try had opened. Anything done since
        // is not in it, and closing the workspace would lose that.
        match crate::worktree::pushed_whole(workspace).await {
            Ok(Some(pushed)) => commit = pushed,
            Ok(None) => {
                return refused(format!(
                    "Its pull request from {branch} was merged, but the work has changed since. \
                     The rest is in {}.",
                    workspace.path
                ))
            }
            Err(e) => return refused(format!("git failed while reading the work: {e}")),
        }
    } else {
        doing("bringing the work onto the latest base");
        super::engine::note_command_started(id, "ship: rebase onto base", "git rebase + squash");
        let ready = {
            let _whole = crate::self_update::unbreakable().await;
            let message = commit_message(item);
            crate::worktree::ready_for_pull_request(city_root, workspace, base, &branch, &message)
                .await
        };
        super::engine::note_command_finished(id, Some(i32::from(ready.is_err())));
        match ready {
            Ok(Ready::Land {
                rebased,
                commit: made,
            }) => {
                if rebased || cut_off {
                    if let Some(why) =
                        check_after_rebase(id, Path::new(&workspace.path), sealed).await
                    {
                        return Event::ShipNeedsRework {
                            why,
                            results: Vec::new(),
                        };
                    }
                }
                commit = made;
            }
            Ok(Ready::Diverged(why)) => {
                return Event::ShipNeedsRework {
                    why: format!(
                        "It no longer applies cleanly on the latest origin/{base}. Bring it up to \
                         date and resolve the conflicts.\n\n{why}"
                    ),
                    results: Vec::new(),
                }
            }
            Ok(Ready::Refused(why)) => return refused(why),
            Ok(Ready::InPlace(_)) => return refused("The work has no branch of its own.".into()),
            Err(e) => return refused(format!("git failed while preparing the work: {e}")),
        }
    }

    // To the end: a restart must not cut this in half.
    let _whole = crate::self_update::unbreakable().await;
    if !super::engine::item(id).is_some_and(|i| i.state == ItemState::Running) {
        return refused("Stopped before the work was pushed.".into());
    }
    crate::terminal::shutdown(run);
    crate::namespaces::shutdown(run);
    if sealed {
        if let Err(e) = crate::worktree::discard_sealed_build(city_root, workspace).await {
            return refused(format!(
                "The sealed work's build folder could not be removed: {e}"
            ));
        }
    }

    let nothing_new =
        found.is_none() && crate::worktree::is_on_origin(city_root, base, &commit).await;
    let outcome = if nothing_new {
        note(
            id,
            format!(
                "origin/{base} already has everything in this work, so no pull request was opened."
            ),
        );
        // An earlier try may have opened one that was closed since.
        let _ = super::engine::amend(id, |i| {
            let mut next = i.clone();
            next.opened.take().map(|_| next)
        });
        factory_core::Outcome::Merged {
            commit: commit.clone(),
            into: base.to_string(),
        }
    } else {
        doing("putting the work in a pull request");
        super::engine::note_command_started(id, "ship: pull request", "git push + gh pr create");
        let opened = async {
            if !merged {
                commit = crate::worktree::push_for_pull_request(
                    city_root, workspace, base, &branch, &commit,
                )
                .await
                .map_err(|e| format!("The work could not be pushed to {branch} on origin: {e}"))?;
            }
            if let Some((url, _)) = &found {
                return Ok(url.clone());
            }
            let title = item.title.trim();
            let title = if title.is_empty() { "Update" } else { title };
            let body = item
                .issue_number()
                .map(|n| format!("Fixes #{n}"))
                .unwrap_or_default();
            crate::github::open_pull_request(city_root, base, &branch, title, &body)
                .await
                .map_err(|e| {
                    format!("The work is on {branch}, but no pull request could be opened: {e}")
                })
        }
        .await;
        super::engine::note_command_finished(id, Some(i32::from(opened.is_err())));
        let url = match opened {
            Ok(url) => url,
            Err(why) => return refused(why),
        };
        let number = url.rsplit('/').next().and_then(|n| n.parse().ok());
        let Some(number) = number else {
            return refused(format!(
                "GitHub gave no address for the pull request from {branch}: {url:?}"
            ));
        };
        let recorded = super::engine::amend(id, |i| {
            let mut next = i.clone();
            next.opened = Some(factory_core::OpenedPullRequest {
                number,
                url: url.clone(),
                base: base.to_string(),
            });
            Some(next)
        });
        if let Err(why) = recorded {
            return refused(why);
        }
        if let (Some(issue), None) = (item.issue_number(), &found) {
            let body = format!("A fix is up for review: {url}");
            if let Err(e) = crate::github::comment_issue(city_root, issue, &body).await {
                eprintln!("issue #{issue}: could not comment: {e}");
            }
        }
        factory_core::Outcome::Pushed {
            number,
            branch,
            commit: commit.clone(),
        }
    };

    let finish = match crate::worktree::close_published(city_root, workspace).await {
        None => Finish::Settled(outcome),
        Some(why) => Finish::CleanupPending(outcome, why),
    };
    note_warning(id, &finish);
    let _ = crate::api::conclude(run, workspace, root, None, finish).await;
    Event::Shipped {
        commit,
        into: base.to_string(),
    }
}

/// The branch `item`'s pull request is from. Others see it on GitHub, so it
/// names neither the factory nor the item, and it is the same on every try.
fn pull_request_branch(item: &WorkItem, workspace: &factory_core::Workspace) -> String {
    let id = workspace.id.as_deref().unwrap_or_default();
    let tag: String = id.chars().take(7).collect();
    match item.issue_number() {
        Some(n) => format!("fix-issue-{n}-{tag}"),
        None => format!("{}-{tag}", factory_core::slug_for_prompt(&item.title)),
    }
}

/// The one commit an item lands as. Others read it on GitHub, so it names
/// neither the factory nor the item. It never names a security advisory: the
/// user may push it before he publishes that.
fn commit_message(item: &WorkItem) -> String {
    let title = item.title.trim();
    let title = if title.is_empty() { "Update" } else { title };
    match item.issue_number() {
        Some(n) => format!("{title}\n\nFixes #{n}"),
        None => title.to_string(),
    }
}

/// Takes a shipped fix for a GitHub issue to GitHub. Only the fix itself is
/// published, on top of origin's default branch (see
/// [`crate::worktree::publish_commit`]). If it lands there, the issue is told
/// and closed. If a direct push is refused, a pull request that `Fixes #n` is
/// opened, and the issue is left for that merge to close. A failure here does
/// not undo the ship: the work has already landed locally, on `into`. What
/// reached GitHub, and whether `into` was joined to it, goes on the trail.
async fn publish_issue_fix(
    item: &WorkItem,
    city_root: &Path,
    number: u64,
    landed: &str,
    into: &str,
) {
    use crate::worktree::Published;
    // Shown on the pull request. The commit keeps a second fix for the same
    // issue from meeting the first one's branch.
    let short: String = landed.chars().take(7).collect();
    let fallback = format!("fix-issue-{number}-{short}");
    match crate::worktree::publish_commit(city_root, landed, &fallback).await {
        Err(e) => note(
            &item.id,
            format!("The fix landed on {into}, but could not be published to origin: {e}"),
        ),
        Ok(Published::Default { branch, commit }) => {
            let short: String = commit.chars().take(12).collect();
            let mut said = format!("Published to origin/{branch} as {short}.");
            if into == branch {
                let joined =
                    crate::worktree::join_published(city_root, into, landed, &commit).await;
                if let Some(joined) = joined {
                    said = format!("{said} {joined}");
                }
            }
            note(&item.id, said);
            let body = format!("Fixed in {short} on `{branch}`.");
            if let Err(e) = crate::github::comment_issue(city_root, number, &body).await {
                eprintln!("issue #{number}: could not comment: {e}");
            }
            if let Err(e) = crate::github::close_issue(city_root, number).await {
                eprintln!("issue #{number}: could not close: {e}");
            }
        }
        Ok(Published::Branch { branch, base }) => {
            let title = item.title.trim();
            let body = format!("Fixes #{number}");
            let args = [
                "pr",
                "create",
                "--head",
                branch.as_str(),
                "--base",
                base.as_str(),
                "--title",
                title,
                "--body",
                body.as_str(),
            ];
            match crate::github::gh_text(city_root, &args).await {
                Ok(url) => {
                    let url = url.trim();
                    note(
                        &item.id,
                        format!("origin refused a push to {base}, so the fix is in {url}."),
                    );
                    let body = format!("A fix is up for review: {url}");
                    if let Err(e) = crate::github::comment_issue(city_root, number, &body).await {
                        eprintln!("issue #{number}: could not comment: {e}");
                    }
                }
                Err(e) => note(
                    &item.id,
                    format!(
                        "origin refused a push to {base}, so the fix is on its branch {branch}. \
                         A pull request could not be opened: {e}"
                    ),
                ),
            }
        }
    }
}

/// Compiles a Rust project rebased onto a moved base. `Some` is why it must go
/// back to Build; a project that is not Rust is not checked.
///
/// This runs outside the seal, and cargo runs the build programs it finds in
/// its target. So `sealed` work gets an empty one: the agent could have left a
/// program in its own that no diff shows.
pub(crate) async fn check_after_rebase(
    id: &factory_core::WorkItemId,
    tree: &Path,
    sealed: bool,
) -> Option<String> {
    match crate::disk::stat(tree.join("Cargo.toml")) {
        Ok(Some(m)) if m.is_file => {}
        Ok(_) => return None,
        Err(e) => {
            return Some(format!(
                "The work could not be checked after the rebase, because its files could not \
                 be read: {e}"
            ))
        }
    }
    super::engine::note_doing(id, Some("compiling the work on the latest base".into()));
    let started = super::engine::note_command_started(
        id,
        "ship: re-check after rebase",
        "cargo check --workspace --all-targets",
    );
    // Use the same target as Build, not one inherited from an outer build.
    let mut target = crate::tools::plan_cargo_target(tree);
    let mut clean = None;
    if let Some(plans) = target.as_deref().and_then(Path::parent).filter(|_| sealed) {
        // Beside `plans`, where a target no worktree owns is pruned mid-check.
        // One name per plan, so the next try removes what a restart cut off.
        let name = tree.file_name().unwrap_or_default().to_string_lossy();
        let dir = plans.with_file_name(format!("ship-check-{name}"));
        let old = dir.clone();
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(old)).await;
        if dir.exists() {
            let why = format!(
                "The work could not be checked after the rebase, because {} could not be removed.",
                dir.display()
            );
            super::engine::note_command_finished(id, Some(1));
            return Some(why);
        }
        target = Some(dir.clone());
        clean = Some(dir);
    }
    let env = target
        .map(|target| ("CARGO_TARGET_DIR".into(), target.display().to_string()))
        .into_iter()
        .collect();
    let check = "exec cargo check --workspace --all-targets --quiet";
    let job = format!("factory-check-{}", uuid::Uuid::new_v4());
    let out = match crate::windows::shell(&job, tree, vec![], &["-c", check], env) {
        Ok((argv, env)) => {
            let mut cargo = tokio::process::Command::new(&argv[0]);
            cargo
                .args(&argv[1..])
                .envs(env)
                .current_dir(tree)
                .stdin(std::process::Stdio::null());
            super::console::capture(id, started, &mut cargo).await
        }
        Err(e) => Err(e),
    };
    let (code, why) = match out {
        Ok(o) if o.status.success() => (0, None),
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr);
            let tail: Vec<&str> = err.lines().rev().take(60).collect();
            let tail: Vec<&str> = tail.into_iter().rev().collect();
            (
                o.status.code().unwrap_or(1),
                Some(format!(
                    "It rebased cleanly onto the latest base, but no longer compiles there. \
                     Fix it on top of the new base.\n\n{}",
                    tail.join("\n")
                )),
            )
        }
        Err(e) => (
            1,
            Some(format!("`cargo check` could not run after the rebase: {e}")),
        ),
    };
    super::engine::note_command_finished(id, Some(code));
    if let Some(dir) = clean {
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(dir)).await;
    }
    why
}

/// The pull request Ship merges for `item`: the one it reviewed, or the one
/// its work fixes.
pub(crate) fn pull_request_to_merge(item: &WorkItem) -> Option<u64> {
    item.pull_request_number()
}

/// How often a merge waiting on GitHub is checked, and for how long.
const MERGE_POLL: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(50)
} else {
    std::time::Duration::from_secs(30)
};
const MERGE_PATIENCE: std::time::Duration = std::time::Duration::from_secs(3 * 60 * 60);
/// How many times in a row GitHub may refuse the merge with no check left to
/// wait for. More than once, because it can lag behind what has just changed.
const MAX_REFUSALS: u32 = 3;
/// How many polls GitHub gets to show a commit that was just pushed.
const HEAD_POLLS: u32 = 10;
/// How many times Ship brings a pull request up to date before giving up.
const MAX_UPDATES: u32 = 3;

/// How many times Ship re-runs checks that failed on something other than
/// the code -- a rate limit, the network -- before it hands the failure on.
const MAX_RERUNS: u32 = 2;

/// Where Ship's request to merge a pull request stands.
enum Ask {
    /// Not made yet for the commit its branch is at.
    First,
    /// GitHub took it, and merges once it can.
    Accepted,
    /// GitHub refused it this many `times` in a row with no check to wait
    /// for, last for this reason.
    Refused { times: u32, why: String },
}

/// What Ship does next about a pull request with nothing for it to clear.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    /// Ask GitHub to merge it.
    Ask,
    /// Look again at the next poll.
    Wait,
    /// Waiting will not help.
    Stop(String),
}

/// Whether `check` has to pass. Every check does where GitHub would not say
/// which are `required`.
fn is_required(required: Option<&[String]>, check: &str) -> bool {
    required.is_none_or(|names| names.iter().any(|n| n == check))
}

/// The checks on `pull` a merge does, or does not, need, each with how it
/// stands: `None` is one GitHub requires that has not reported.
fn standings<'a>(
    pull: &'a crate::github::Pull,
    required: Option<&'a [String]>,
    needed: bool,
) -> std::collections::BTreeMap<&'a str, Option<crate::github::Standing>> {
    let mut out = std::collections::BTreeMap::new();
    if needed {
        out.extend(required.into_iter().flatten().map(|n| (n.as_str(), None)));
    }
    for (name, standing) in &pull.checks {
        if is_required(required, name) == needed {
            let worst = out.entry(name.as_str()).or_insert(None);
            *worst = (*worst).max(Some(*standing));
        }
    }
    out
}

/// The checks a merge does, or does not, need that have not passed, in words.
/// Empty when there are none.
fn outstanding(pull: &crate::github::Pull, required: Option<&[String]>, needed: bool) -> String {
    use crate::github::Standing;
    standings(pull, required, needed)
        .into_iter()
        .filter_map(|(name, standing)| {
            let how = match standing {
                None => "has not reported",
                Some(Standing::Pending) => "is still running",
                Some(Standing::NeedsAction) => "needs somebody to act on it",
                Some(Standing::Failed) => "failed",
                Some(Standing::Passed) => return None,
            };
            Some(format!("`{name}` {how}"))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// What to do about pull request `number`, approved but refused a merge
/// `times` in a row, last for the reason `why`. Failed required checks are
/// dealt with before this is asked.
fn after_refusal(
    number: u64,
    pull: &crate::github::Pull,
    required: Option<&[String]>,
    times: u32,
    why: &str,
) -> Next {
    use crate::github::Standing;
    let settle = |what: String| Next::Stop(format!("{what} Settle that on GitHub, then retry."));
    if pull.draft {
        return settle(format!(
            "GitHub will not merge #{number}, because it is a draft."
        ));
    }
    // GitHub can take a moment to count the approval it was just given.
    let review = match pull.review.as_str() {
        "REVIEW_REQUIRED" => Some("it still needs an approving review"),
        "CHANGES_REQUESTED" => Some("a reviewer has requested changes"),
        _ => None,
    };
    if let Some(review) = review {
        return if times < MAX_REFUSALS {
            Next::Ask
        } else {
            settle(format!("GitHub will not merge #{number}: {review}."))
        };
    }
    let checks = outstanding(pull, required, true);
    if checks.is_empty() {
        return if times < MAX_REFUSALS {
            Next::Ask
        } else {
            Next::Stop(why.to_string())
        };
    }
    let needed = standings(pull, required, true);
    if needed.values().any(|s| *s == Some(Standing::NeedsAction)) {
        return settle(format!(
            "#{number} is approved, but GitHub will not merge it. Checks it needs: {checks}."
        ));
    }
    Next::Wait
}

/// Why Ship gives up on pull request `number` once [`MERGE_PATIENCE`] is over.
fn out_of_patience(number: u64, pull: &crate::github::Pull, required: Option<&[String]>) -> String {
    let checks = match outstanding(pull, required, true) {
        c if c.is_empty() => String::new(),
        c => format!(" Checks it needs: {c}."),
    };
    format!(
        "#{number} is approved, but GitHub has not merged it after {} hours.{checks} Retry to \
         look again.",
        MERGE_PATIENCE.as_secs() / 3600
    )
}

/// Ships a pull request: pushes a fix's work to its branch, approves it and
/// asks GitHub to merge it with the user's `gh`, waits until it has, then
/// brings the project's own base up to date. Each step that is already done
/// -- a fix already pushed, a pull request already merged -- is skipped, so
/// a retry picks up where a refusal left off.
async fn ship_pull_request(item: &WorkItem, number: u64) -> Event {
    use crate::github::{Blocked, PullState};
    use crate::worktree::Finish;

    let Some(run) = item.run.clone() else {
        return Event::ShipRefused {
            why: format!("{} has no run, so there is nothing to merge.", item.id),
        };
    };
    let found = {
        let Ok(kingdom) = crate::api::lock() else {
            return Event::ShipRefused {
                why: "The factory's records could not be read.".into(),
            };
        };
        kingdom.plan(&run).and_then(|p| {
            let city = kingdom.city(&p.city)?;
            Some((
                p.workspace.clone(),
                city.checkout(&kingdom.root),
                std::path::PathBuf::from(&kingdom.root),
                p.status.is_settled(),
            ))
        })
    };
    let Some((workspace, city_root, root, settled)) = found else {
        return Event::ShipRefused {
            why: format!("{}'s run is no longer in the records.", item.id),
        };
    };
    let pr = workspace
        .mode
        .fixing()
        .or(workspace.mode.pull_request())
        .cloned();
    let id = &item.id;
    let doing = |what: String| super::engine::note_doing(id, Some(what));
    // The commit the pull request's branch was last pushed to from here.
    let mut pushed_to: Option<String> = None;

    // 1. A fix goes to the pull request's branch first.
    if item.fixes.is_some() && !settled {
        if workspace.mode.fixing().is_none() {
            return Event::ShipRefused {
                why: format!(
                    "{id} fixes #{number}, but its run was not cut on that pull request's \
                     branch, so there is nowhere to push it."
                ),
            };
        }
        let _whole = crate::self_update::unbreakable().await;
        doing(format!("pushing the fix to #{number}"));
        crate::terminal::shutdown(&run);
        crate::namespaces::shutdown(&run);
        super::engine::note_command_started(id, "ship: push to the pull request", "git push");
        let pushed = crate::worktree::push_fix(&city_root, &workspace, &commit_message(item)).await;
        super::engine::note_command_finished(
            id,
            Some(i32::from(!matches!(
                pushed,
                Ok(Finish::Settled(_) | Finish::CleanupPending(..))
            ))),
        );
        match pushed {
            Ok(finish @ (Finish::Settled(_) | Finish::CleanupPending(..))) => {
                note_warning(id, &finish);
                if let Finish::Settled(factory_core::Outcome::Pushed { commit, .. })
                | Finish::CleanupPending(factory_core::Outcome::Pushed { commit, .. }, _) =
                    &finish
                {
                    pushed_to = Some(commit.clone());
                }
                let _ = crate::api::conclude(&run, &workspace, &root, None, finish).await;
            }
            Ok(Finish::Diverged(why)) => {
                return Event::ShipNeedsRework {
                    why,
                    results: Vec::new(),
                }
            }
            Ok(Finish::Refused(why)) => return Event::ShipRefused { why },
            Err(e) => {
                return Event::ShipRefused {
                    why: format!("git failed while pushing to #{number}: {e}"),
                }
            }
        }
    }

    // The user's own pull request, answering its feedback: the fixes are on
    // its branch, so the answers go out and it is done here. It is never
    // approved or merged -- it waits on its reviewers, not on the factory.
    if item.feedback.is_some() {
        doing(format!("posting the answers to the feedback on #{number}"));
        super::engine::note_command_started(id, "ship: answer the feedback", "gh api graphql");
        let posted = super::engine::post_feedback_at_ship(item).await;
        super::engine::note_command_finished(id, Some(i32::from(posted.is_err())));
        let posted = match posted {
            Ok(note) => note,
            Err(why) => return Event::ShipRefused { why },
        };
        note(id, posted);
        let (commit, into) = match crate::github::view(&city_root, number).await {
            Ok((pull, _)) => (pull.head_sha, pull.head),
            Err(_) => (String::new(), format!("#{number}")),
        };
        return Event::Shipped { commit, into };
    }

    // 2. Approve it, ask GitHub to merge it, and watch until it has. Where
    // the repository has auto-merge off, GitHub refuses until the required
    // checks have passed, so ask again then.
    let mut pull = match crate::github::read_pull(&city_root, number).await {
        Ok(pull) => pull,
        Err(why) => return Event::ShipRefused { why },
    };
    let mut started = std::time::Instant::now();
    let mut updates = 0;
    let mut reruns = 0;
    // The commit approved. An approval outlives the commit it was for, so
    // only one whose head is final gets it, and only that one is merged.
    let mut approved: Option<String> = None;
    let mut ask = Ask::First;
    // The head an update or a cleared conflict replaces, until GitHub shows
    // another.
    let mut left: Option<String> = None;
    let mut unseen = 0;
    let mut required: Option<Vec<String>> = None;
    let mut unsure = false;
    let mut told = String::new();
    while let PullState::Open { blocked } = pull.state.clone() {
        let mut waiting = format!("waiting for GitHub to merge #{number}");
        if pushed_to.as_ref() == Some(&pull.head) {
            pushed_to = None;
        }
        if left.as_ref() != Some(&pull.head) {
            left = None;
        }
        match blocked {
            _ if approved.as_ref().is_some_and(|a| *a != pull.head) => {
                let still = match ask {
                    Ask::Accepted => " GitHub may still merge it, because it was asked to.",
                    _ => "",
                };
                return Event::ShipRefused {
                    why: format!(
                        "New commits were pushed to #{number} after it was approved, so it was \
                         not merged from here.{still} Look at them, then retry to approve it as \
                         it is now."
                    ),
                };
            }
            // What it says about that branch would be the old commit's.
            _ if left.is_some() && unseen < HEAD_POLLS => {
                unseen += 1;
                waiting = format!("waiting for GitHub to show the latest commit on #{number}");
            }
            Some(Blocked::Conflicting) => {
                match resolve_conflicts(item, number, pr.as_ref(), &city_root).await {
                    Ok(commit) => {
                        left = (commit != pull.head).then(|| pull.head.clone());
                        pushed_to = Some(commit);
                    }
                    Err(answer) => return *answer,
                }
                unseen = 0;
                approved = None;
                ask = Ask::First;
            }
            // Likewise after a fix, except for a conflict: that is read from
            // the branches themselves.
            _ if pushed_to.is_some() && unseen < HEAD_POLLS => {
                unseen += 1;
                waiting = format!("waiting for GitHub to show the latest commit on #{number}");
            }
            _ if pushed_to.is_some() => {
                return Event::ShipRefused {
                    why: format!(
                        "#{number} does not show the commit Ship pushed to it, so it was not \
                         approved. Somebody may have pushed after it. Look at it on GitHub, \
                         then retry."
                    ),
                };
            }
            Some(Blocked::Behind) if updates >= MAX_UPDATES => {
                return Event::ShipRefused {
                    why: format!(
                        "#{number} is still behind its base after {MAX_UPDATES} updates -- \
                         its base is moving faster than it can merge. Retry when it settles."
                    ),
                };
            }
            Some(Blocked::Behind) => {
                updates += 1;
                doing(format!("bringing #{number} up to date with its base"));
                super::engine::note_command_started(
                    id,
                    "ship: update branch",
                    "gh pr update-branch",
                );
                let asked = crate::github::update_branch(&city_root, number).await;
                super::engine::note_command_finished(id, Some(i32::from(asked.is_err())));
                if let Err(e) = asked {
                    return Event::ShipRefused {
                        why: format!(
                            "#{number} is behind its base and GitHub would not bring it up \
                             to date: {e}\nUpdate the branch on GitHub, then retry."
                        ),
                    };
                }
                note(
                    id,
                    format!("#{number} was behind its base; asked GitHub to update it."),
                );
                left = Some(pull.head.clone());
                unseen = 0;
                approved = None;
                ask = Ask::First;
            }
            blocked => {
                if required.is_none() {
                    match crate::github::required_checks(&city_root, &pull.base).await {
                        Ok(names) => required = Some(names),
                        Err(why) if !unsure => {
                            unsure = true;
                            note(
                                id,
                                format!(
                                    "GitHub did not say which checks #{number} needs, so Ship \
                                     takes every one as required. {why}"
                                ),
                            );
                        }
                        Err(_) => {}
                    }
                }
                let required = required.as_deref();
                let mut failed = match blocked {
                    Some(Blocked::ChecksFailed(failed)) => failed,
                    _ => Vec::new(),
                };
                failed.retain(|c| is_required(required, &c.name));
                let checks = outstanding(&pull, required, true);
                let optional = outstanding(&pull, required, false);
                let next = match &ask {
                    _ if !failed.is_empty() => {
                        if let Some(answer) =
                            rerun_or_give_up(item, number, &city_root, &failed, &mut reruns).await
                        {
                            return answer;
                        }
                        started = std::time::Instant::now();
                        Next::Wait
                    }
                    Ask::Accepted => Next::Wait,
                    // Asked whatever its checks say: `--auto` waits on them.
                    Ask::First => Next::Ask,
                    Ask::Refused { times, why } => {
                        after_refusal(number, &pull, required, *times, why)
                    }
                };
                match next {
                    Next::Stop(why) => return Event::ShipRefused { why },
                    Next::Wait => {
                        if let Ask::Refused { times, .. } = &mut ask {
                            *times = 0;
                        }
                        if !checks.is_empty() {
                            waiting.push_str(&format!(". Checks it needs: {checks}"));
                        }
                    }
                    Next::Ask => {
                        if approved.is_none() {
                            doing(format!("approving #{number}"));
                            super::engine::note_command_started(
                                id,
                                "ship: approve",
                                "gh pr review",
                            );
                            let done = {
                                let _whole = crate::self_update::unbreakable().await;
                                crate::github::approve(&city_root, number).await
                            };
                            super::engine::note_command_finished(
                                id,
                                Some(i32::from(done.is_err())),
                            );
                            if let Err(why) = done {
                                return Event::ShipRefused { why };
                            }
                            approved = Some(pull.head.clone());
                        }
                        if !optional.is_empty() && told != optional {
                            note(
                                id,
                                format!(
                                    "Asking GitHub to merge #{number} without waiting for \
                                     checks it does not require: {optional}."
                                ),
                            );
                            told.clone_from(&optional);
                        }
                        doing(format!("asking GitHub to merge #{number}"));
                        super::engine::note_command_started(id, "ship: merge", "gh pr merge");
                        let asked = {
                            let _whole = crate::self_update::unbreakable().await;
                            crate::github::merge(&city_root, number, &pull.head).await
                        };
                        super::engine::note_command_finished(id, Some(i32::from(asked.is_err())));
                        match asked {
                            Ok(()) => {
                                ask = Ask::Accepted;
                                // Most often it has merged by now.
                                if let Ok(now) = crate::github::read_pull(&city_root, number).await
                                {
                                    pull = now;
                                }
                                continue;
                            }
                            Err(why) => {
                                let times = match ask {
                                    Ask::Refused { times, .. } => times + 1,
                                    _ => 1,
                                };
                                ask = Ask::Refused { times, why };
                                waiting = format!("GitHub would not merge #{number} yet");
                                if !checks.is_empty() {
                                    waiting.push_str(&format!(". Checks it needs: {checks}"));
                                }
                            }
                        }
                    }
                }
                if !optional.is_empty() {
                    waiting.push_str(&format!(". Not required: {optional}"));
                }
            }
        }
        doing(waiting);
        pull = loop {
            if started.elapsed() > MERGE_PATIENCE {
                return Event::ShipRefused {
                    why: out_of_patience(number, &pull, required.as_deref()),
                };
            }
            tokio::time::sleep(MERGE_POLL).await;
            if !super::engine::item(id).is_some_and(|i| i.state == ItemState::Running) {
                return Event::ShipRefused {
                    why: "Stopped while waiting for the merge.".into(),
                };
            }
            // A gh hiccup is no answer; look again next time.
            if let Ok(now) = crate::github::read_pull(&city_root, number).await {
                break now;
            }
        };
    }
    let (commit, into) = match pull.state {
        PullState::Merged { commit, into } => (commit, into),
        _ => {
            return Event::ShipRefused {
                why: format!("#{number} was closed on GitHub without being merged."),
            }
        }
    };

    let _whole = crate::self_update::unbreakable().await;
    // 3. Locally: the review's checkout goes, and the base catches up.
    if item.fixes.is_none() && !settled {
        crate::terminal::shutdown(&run);
        crate::namespaces::shutdown(&run);
        let patch = crate::store::archive_patch(&root, &run);
        if let Ok(finish) = crate::worktree::close_review(&city_root, &workspace, &patch).await {
            let _ = crate::api::conclude(&run, &workspace, &root, None, finish).await;
        }
    }
    let tidied = match &pr {
        Some(pr) => crate::worktree::catch_up_after_merge(&city_root, &pr.remote, &into).await,
        None => String::new(),
    };
    let _ = super::engine::amend(id, |i| {
        let mut next = i.clone();
        let note = format!("Merged #{number} on GitHub. {tidied}");
        next.log(Timestamp::now(), factory_core::TrailKind::Note, note.trim());
        Some(next)
    });
    if let Some(fixes) = &item.fixes {
        note_on_review(item, fixes, number);
    }
    Event::Shipped { commit, into }
}

/// Checks pull request `number` needs have `failed`. Asks GitHub to re-run
/// them where the cause was outside the code, and returns `None` to keep
/// waiting. Otherwise a fix goes back to Build, and anything else stops.
async fn rerun_or_give_up(
    item: &WorkItem,
    number: u64,
    city_root: &Path,
    failed: &[crate::github::FailedCheck],
    reruns: &mut u32,
) -> Option<Event> {
    let id = &item.id;
    let mut evidence = String::new();
    let mut transient = true;
    let mut runs = Vec::new();
    for check in failed {
        let log = match check.run_id {
            Some(run_id) => {
                runs.push(run_id);
                crate::github::failed_log(city_root, run_id)
                    .await
                    .unwrap_or_default()
            }
            None => String::new(),
        };
        transient &= check.run_id.is_some() && crate::github::is_transient_failure(&log);
        evidence.push_str(&format!("\n\n{} failed: {}\n{log}", check.name, check.url));
    }
    let names = failed
        .iter()
        .map(|c| c.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if transient && *reruns < MAX_RERUNS {
        *reruns += 1;
        runs.sort_unstable();
        runs.dedup();
        super::engine::note_doing(id, Some(format!("re-running {names} on #{number}")));
        super::engine::note_command_started(id, "ship: re-run checks", "gh run rerun --failed");
        let mut asked = Ok(());
        for run_id in runs {
            asked = asked.and(crate::github::rerun_failed(city_root, run_id).await);
        }
        super::engine::note_command_finished(id, Some(i32::from(asked.is_err())));
        if let Err(e) = asked {
            return Some(Event::ShipRefused {
                why: format!(
                    "{names} failed on #{number} for a reason outside the code, and GitHub \
                     would not re-run it: {e}{evidence}"
                ),
            });
        }
        note(
            id,
            format!(
                "{names} failed on #{number} for a reason outside the code (a rate limit or the \
                 network); asked GitHub to re-run it."
            ),
        );
        return None;
    }
    Some(if transient {
        Event::ShipRefused {
            why: format!(
                "{names} on #{number} still fails for a reason outside the code after \
                 {MAX_RERUNS} re-runs. Look at the CI service, then retry.{evidence}"
            ),
        }
    } else if item.fixes.is_some() {
        Event::ShipNeedsRework {
            why: format!("{names} failed on #{number}. Fix what it reports.{evidence}"),
            results: Vec::new(),
        }
    } else {
        Event::ShipRefused {
            why: format!("{names} failed on #{number}, so GitHub will not merge it.{evidence}"),
        }
    })
}

/// Puts what a finished landing left for the user on `id`'s trail. The run's
/// own log has it too, but the order is what he reads.
fn note_warning(id: &factory_core::WorkItemId, finish: &crate::worktree::Finish) {
    if let crate::worktree::Finish::CleanupPending(_, why) = finish {
        note(id, why.clone());
    }
}

/// Adds a note to `id`'s trail.
pub(super) fn note(id: &factory_core::WorkItemId, text: String) {
    let _ = super::engine::amend(id, |i| {
        let mut next = i.clone();
        next.log(
            Timestamp::now(),
            factory_core::TrailKind::Note,
            text.clone(),
        );
        Some(next)
    });
}

/// Pull request `number` conflicts with its base on GitHub. Merges the base
/// into its branch and pushes that when it goes cleanly, and returns the commit
/// that is now its head. A real conflict sends a fix back to Build to resolve,
/// where the line shows the resolution before it ships again; someone
/// else's pull request, which the factory has no work on, stops for its
/// author.
async fn resolve_conflicts(
    item: &WorkItem,
    number: u64,
    pr: Option<&factory_core::PullRequestRef>,
    city_root: &Path,
) -> Result<String, Box<Event>> {
    let id = &item.id;
    let Some(pr) = pr else {
        return Err(Box::new(Event::ShipRefused {
            why: format!("#{number} has merge conflicts on GitHub, and the factory does not know its branch to fix them."),
        }));
    };
    super::engine::note_doing(
        id,
        Some(format!(
            "merging {} into #{number} to clear its conflicts",
            pr.base
        )),
    );
    super::engine::note_command_started(
        id,
        "ship: merge base into the pull request",
        "git merge + git push",
    );
    let _whole = crate::self_update::unbreakable().await;
    let tried = crate::worktree::catch_up_pull_request(city_root, pr, &pr.base, id.as_str()).await;
    super::engine::note_command_finished(
        id,
        Some(i32::from(!matches!(
            tried,
            Ok(crate::worktree::CatchUp::Pushed(_))
        ))),
    );
    match tried {
        Ok(crate::worktree::CatchUp::Pushed(commit)) => {
            note(
                id,
                format!(
                    "#{number} conflicted with {} on GitHub; merged {} in cleanly and pushed it.",
                    pr.base, pr.base
                ),
            );
            Ok(commit)
        }
        Ok(crate::worktree::CatchUp::Conflicts(files)) => {
            let list = files.iter().map(|f| format!("  {f}\n")).collect::<String>();
            let why = format!(
                "#{number} has merge conflicts with {} on GitHub that need resolving by hand. \
                 Merge {} into `{}`, resolve them and push.\n\nConflicting files:\n{list}",
                pr.base, pr.base, pr.head
            );
            Err(Box::new(if item.fixes.is_some() {
                Event::ShipNeedsRework {
                    why,
                    results: Vec::new(),
                }
            } else {
                Event::ShipRefused {
                    why: format!("{why}\nThis is someone else's pull request, so its author must resolve them."),
                }
            }))
        }
        Ok(crate::worktree::CatchUp::Refused(why)) => Err(Box::new(Event::ShipRefused {
            why: format!(
                "#{number} has merge conflicts on GitHub, and they could not be cleared: {why}"
            ),
        })),
        Err(e) => Err(Box::new(Event::ShipRefused {
            why: format!("git failed while clearing #{number}'s merge conflicts: {e}"),
        })),
    }
}

/// Tells the review a fix came from that the fix has merged.
fn note_on_review(item: &WorkItem, fixes: &factory_core::External, number: u64) {
    let reviews: Vec<_> = crate::api::lock()
        .map(|k| {
            k.items
                .iter()
                .filter(|i| i.project == item.project && i.id != item.id)
                .filter(|i| {
                    i.external.as_ref().is_some_and(|e| {
                        e.key == fixes.key || e.key.starts_with(&format!("{}@", fixes.key))
                    })
                })
                .map(|i| i.id.clone())
                .collect()
        })
        .unwrap_or_default();
    for review in reviews {
        let _ = super::engine::amend(&review, |i| {
            let mut next = i.clone();
            next.log(
                Timestamp::now(),
                factory_core::TrailKind::Note,
                format!("{} fixed its findings, and #{number} merged.", item.id),
            );
            Some(next)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{after_refusal, out_of_patience, pull_request_to_merge, Next, MAX_REFUSALS};
    use factory_core::{CityId, External, Pipeline, WorkItem, WorkItemId};

    fn ext(key: &str, n: u64) -> External {
        External {
            key: key.into(),
            number: n,
            url: String::new(),
        }
    }

    /// What Ship does once GitHub has refused a merge, and what it says.
    #[test]
    fn a_refused_merge_waits_only_for_what_waiting_can_settle() {
        use crate::github::{Pull, PullState, Standing};
        let pull = |checks: &[(&str, Standing)]| Pull {
            state: PullState::OPEN,
            head: "abc".into(),
            base: "main".into(),
            draft: false,
            review: "APPROVED".into(),
            checks: checks.iter().map(|(n, s)| (n.to_string(), *s)).collect(),
        };
        let build = ["build".to_string()];
        let needs = Some(build.as_slice());
        let after = |p: &Pull, needs, times| after_refusal(7, p, needs, times, "GitHub said no");
        let says = |next: Next, words: &str| match next {
            Next::Stop(why) => assert!(why.contains(words), "{why}"),
            other => panic!("{other:?} is not a stop"),
        };

        let cla = ("license/cla", Standing::Pending);
        let running = pull(&[("build", Standing::Pending), cla]);
        assert_eq!(after(&running, needs, MAX_REFUSALS), Next::Wait);
        assert_eq!(after(&pull(&[cla]), needs, MAX_REFUSALS), Next::Wait);
        // Of two checks with one name, the one that has not passed counts.
        let twice = pull(&[("build", Standing::Passed), ("build", Standing::Pending)]);
        assert_eq!(after(&twice, needs, 1), Next::Wait);

        // Only a check nobody requires is left: ask, but not for ever.
        let passed = pull(&[("build", Standing::Passed), cla]);
        assert_eq!(after(&passed, needs, 1), Next::Ask);
        says(after(&passed, needs, MAX_REFUSALS), "GitHub said no");
        // Where GitHub would not say what it requires, all of them count.
        assert_eq!(after(&passed, None, 1), Next::Wait);

        let act = pull(&[("build", Standing::NeedsAction)]);
        says(after(&act, needs, 1), "`build` needs somebody to act on it");
        let mut other = running.clone();
        other.draft = true;
        says(after(&other, needs, 1), "draft");
        let mut other = running.clone();
        other.review = "REVIEW_REQUIRED".into();
        assert_eq!(after(&other, needs, 1), Next::Ask, "it may just be behind");
        says(after(&other, needs, MAX_REFUSALS), "approving review");

        let why = out_of_patience(7, &running, needs);
        assert!(why.contains("`build` is still running"), "{why}");
        assert!(!why.contains("cla"), "{why}");
        let why = out_of_patience(7, &pull(&[cla]), needs);
        assert!(why.contains("`build` has not reported"), "{why}");
    }

    // WO-308: a nested Cargo check must not queue behind builds in the
    // invoking test runner's target. Use a file there to fail fast instead.
    #[tokio::test]
    async fn rebase_check_uses_the_worktrees_own_target() {
        use std::fs;

        // Re-enter just this test in the fixture so only the child inherits
        // the unusable target, never other tests running in parallel.
        let root = std::env::current_dir().unwrap();
        if root.join("wo-308-parent-target").is_file() {
            let tree = root.join(".kingdom/rebased");
            if let Some(why) =
                super::check_after_rebase(&WorkItemId::new("WO-308"), &tree, false).await
            {
                panic!("{why}");
            }
            return;
        }

        let project = tempfile::tempdir().unwrap();
        let tree = project.path().join(".kingdom/rebased");
        fs::create_dir_all(tree.join("src")).unwrap();
        fs::write(
            tree.join("Cargo.toml"),
            "[package]\nname = \"rebased\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
        )
        .unwrap();
        fs::write(tree.join("src/lib.rs"), "pub fn valid() {}\n").unwrap();
        let parent = project.path().join("wo-308-parent-target");
        fs::write(&parent, "busy").unwrap();

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "factory::ship::tests::rebase_check_uses_the_worktrees_own_target",
            ])
            .current_dir(project.path())
            .env("CARGO_TARGET_DIR", &parent)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read_to_string(parent).unwrap(), "busy");
        assert!(project
            .path()
            .join("target/plans/rebased/debug/deps")
            .is_dir());
    }

    /// The check runs outside the seal, so it must not use a target the sealed
    /// agent could write to.
    #[tokio::test]
    async fn rebase_check_of_sealed_work_uses_a_clean_target() {
        use std::fs;

        let project = tempfile::tempdir().unwrap();
        let tree = project.path().join(".kingdom/sealed");
        fs::create_dir_all(tree.join("src")).unwrap();
        fs::write(
            tree.join("Cargo.toml"),
            "[package]\nname = \"sealed\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
        )
        .unwrap();
        fs::write(tree.join("src/lib.rs"), "pub fn valid() {}\n").unwrap();
        let theirs = project.path().join("target/plans/sealed");
        fs::create_dir_all(&theirs).unwrap();
        // As a check cut off by a restart leaves it. Cargo would fail on it.
        let cut_off = project.path().join("target/ship-check-sealed");
        fs::create_dir_all(&cut_off).unwrap();
        fs::write(cut_off.join("debug"), "not a folder").unwrap();

        let why = super::check_after_rebase(&WorkItemId::new("WO-407"), &tree, true).await;
        assert_eq!(why, None);
        assert_eq!(fs::read_dir(&theirs).unwrap().count(), 0, "not used");
        let left = fs::read_dir(project.path().join("target")).unwrap().count();
        assert_eq!(left, 1, "the clean target is removed");
    }

    #[test]
    fn ship_merges_the_pull_request_a_review_or_a_fix_is_about() {
        let mut i = WorkItem::new(
            WorkItemId::new("WO-1"),
            CityId::new("p"),
            "r",
            Pipeline::bug_fix(),
            None,
        );
        assert_eq!(pull_request_to_merge(&i), None, "plain work lands locally");
        i.external = Some(ext("issue:o/r#2", 2));
        assert_eq!(
            pull_request_to_merge(&i),
            None,
            "an issue is not merged on GitHub"
        );
        i.fixes = Some(ext("pr:o/r#7", 7));
        assert_eq!(pull_request_to_merge(&i), Some(7));
        i.fixes = None;
        i.external = Some(ext("pr:o/r#9@abc+1", 9));
        assert_eq!(pull_request_to_merge(&i), Some(9));
    }
}
