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
const MERGE_POLL: std::time::Duration = std::time::Duration::from_secs(30);
/// How many times Ship brings a pull request up to date before giving up.
const MAX_UPDATES: u32 = 3;

/// How many times Ship re-runs checks that failed on something other than
/// the code -- a rate limit, the network -- before it hands the failure on.
const MAX_RERUNS: u32 = 2;
const MERGE_PATIENCE: std::time::Duration = std::time::Duration::from_secs(3 * 60 * 60);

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

    // 2. Approve it and ask GitHub to merge it.
    doing(format!("approving #{number} and asking GitHub to merge it"));
    super::engine::note_command_started(
        id,
        "ship: approve and merge",
        "gh pr review + gh pr merge",
    );
    let asked = {
        let _whole = crate::self_update::unbreakable().await;
        crate::github::approve_and_merge(&city_root, number).await
    };
    super::engine::note_command_finished(id, Some(i32::from(asked.is_err())));
    // A pull request that conflicts or is behind comes back unapproved, and
    // is approved and merged once Ship has cleared that.
    let mut merge_asked = asked.as_ref().is_ok_and(crate::github::should_approve);
    let mut state = match asked {
        Ok(state) => state,
        // GitHub may refuse to merge, or even queue, a pull request that
        // conflicts or is behind; clear that below and ask again.
        Err(why) => match crate::github::pull_state(&city_root, number).await {
            Ok(state @ PullState::Open { blocked: Some(_) }) => state,
            _ => return Event::ShipRefused { why },
        },
    };

    // 3. Watch until it has merged: auto-merge waits on required checks.
    let mut started = std::time::Instant::now();
    let mut updates = 0;
    let mut reruns = 0;
    while let PullState::Open { blocked } = state {
        match blocked {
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
            }
            Some(Blocked::Conflicting) => {
                if let Some(answer) = resolve_conflicts(item, number, pr.as_ref(), &city_root).await
                {
                    return answer;
                }
            }
            Some(Blocked::ChecksFailed(failed)) => {
                let mut evidence = String::new();
                let mut transient = true;
                let mut runs = Vec::new();
                for check in &failed {
                    let log = match check.run_id {
                        Some(run_id) => {
                            runs.push(run_id);
                            crate::github::failed_log(&city_root, run_id)
                                .await
                                .unwrap_or_default()
                        }
                        None => String::new(),
                    };
                    transient &=
                        check.run_id.is_some() && crate::github::is_transient_failure(&log);
                    evidence.push_str(&format!("\n\n{} failed: {}\n{log}", check.name, check.url));
                }
                let names = failed
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                if transient && reruns < MAX_RERUNS {
                    reruns += 1;
                    runs.sort_unstable();
                    runs.dedup();
                    doing(format!("re-running {names} on #{number}"));
                    super::engine::note_command_started(
                        id,
                        "ship: re-run checks",
                        "gh run rerun --failed",
                    );
                    let mut asked = Ok(());
                    for run_id in runs {
                        asked = asked.and(crate::github::rerun_failed(&city_root, run_id).await);
                    }
                    super::engine::note_command_finished(id, Some(i32::from(asked.is_err())));
                    if let Err(e) = asked {
                        return Event::ShipRefused {
                            why: format!("{names} failed on #{number} for a reason outside the code, and GitHub would not re-run it: {e}{evidence}"),
                        };
                    }
                    note(
                        id,
                        format!("{names} failed on #{number} for a reason outside the code (a rate limit or the network); asked GitHub to re-run it."),
                    );
                    started = std::time::Instant::now();
                } else if transient {
                    return Event::ShipRefused {
                        why: format!("{names} on #{number} still fails for a reason outside the code after {MAX_RERUNS} re-runs. Look at the CI service, then retry.{evidence}"),
                    };
                } else if item.fixes.is_some() {
                    return Event::ShipNeedsRework {
                        why: format!("{names} failed on #{number}. Fix what it reports.{evidence}"),
                        results: Vec::new(),
                    };
                } else {
                    return Event::ShipRefused {
                        why: format!(
                            "{names} failed on #{number}, so GitHub will not merge it.{evidence}"
                        ),
                    };
                }
            }
            None if !merge_asked => {
                super::engine::note_command_started(id, "ship: merge", "gh pr merge");
                let asked = {
                    let _whole = crate::self_update::unbreakable().await;
                    crate::github::approve_and_merge(&city_root, number).await
                };
                super::engine::note_command_finished(id, Some(i32::from(asked.is_err())));
                match asked {
                    Ok(_) => merge_asked = true,
                    Err(why) => return Event::ShipRefused { why },
                }
            }
            None => {}
        }
        if started.elapsed() > MERGE_PATIENCE {
            return Event::ShipRefused {
                why: format!(
                    "#{number} is approved and set to merge, but GitHub has not merged it \
                     yet -- most likely its checks are still running or failed. Retry to \
                     look again."
                ),
            };
        }
        doing(format!(
            "waiting for GitHub to merge #{number} (its checks may be running)"
        ));
        tokio::time::sleep(MERGE_POLL).await;
        if !super::engine::item(id).is_some_and(|i| i.state == ItemState::Running) {
            return Event::ShipRefused {
                why: "Stopped while waiting for the merge.".into(),
            };
        }
        state = match crate::github::pull_state(&city_root, number).await {
            Ok(s) => s,
            // A gh hiccup is no answer; look again next time.
            Err(_) => PullState::OPEN,
        };
    }
    let (commit, into) = match state {
        PullState::Merged { commit, into } => (commit, into),
        _ => {
            return Event::ShipRefused {
                why: format!("#{number} was closed on GitHub without being merged."),
            }
        }
    };

    let _whole = crate::self_update::unbreakable().await;
    // 4. Locally: the review's checkout goes, and the base catches up.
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

/// Puts what a finished landing left for the user on `id`'s trail. The run's
/// own log has it too, but the order is what he reads.
fn note_warning(id: &factory_core::WorkItemId, finish: &crate::worktree::Finish) {
    if let crate::worktree::Finish::CleanupPending(_, why) = finish {
        note(id, why.clone());
    }
}

/// Adds a note to `id`'s trail.
fn note(id: &factory_core::WorkItemId, text: String) {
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
/// into its branch and pushes that when it goes cleanly, and returns `None`
/// to keep waiting. A real conflict sends a fix back to Build to resolve,
/// where the line shows the resolution before it ships again; someone
/// else's pull request, which the factory has no work on, stops for its
/// author.
async fn resolve_conflicts(
    item: &WorkItem,
    number: u64,
    pr: Option<&factory_core::PullRequestRef>,
    city_root: &Path,
) -> Option<Event> {
    let id = &item.id;
    let Some(pr) = pr else {
        return Some(Event::ShipRefused {
            why: format!("#{number} has merge conflicts on GitHub, and the factory does not know its branch to fix them."),
        });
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
            Ok(crate::worktree::CatchUp::Pushed)
        ))),
    );
    match tried {
        Ok(crate::worktree::CatchUp::Pushed) => {
            note(
                id,
                format!(
                    "#{number} conflicted with {} on GitHub; merged {} in cleanly and pushed it.",
                    pr.base, pr.base
                ),
            );
            None
        }
        Ok(crate::worktree::CatchUp::Conflicts(files)) => {
            let list = files.iter().map(|f| format!("  {f}\n")).collect::<String>();
            let why = format!(
                "#{number} has merge conflicts with {} on GitHub that need resolving by hand. \
                 Merge {} into `{}`, resolve them and push.\n\nConflicting files:\n{list}",
                pr.base, pr.base, pr.head
            );
            Some(if item.fixes.is_some() {
                Event::ShipNeedsRework {
                    why,
                    results: Vec::new(),
                }
            } else {
                Event::ShipRefused {
                    why: format!("{why}\nThis is someone else's pull request, so its author must resolve them."),
                }
            })
        }
        Ok(crate::worktree::CatchUp::Refused(why)) => Some(Event::ShipRefused {
            why: format!(
                "#{number} has merge conflicts on GitHub, and they could not be cleared: {why}"
            ),
        }),
        Err(e) => Some(Event::ShipRefused {
            why: format!("git failed while clearing #{number}'s merge conflicts: {e}"),
        }),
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
    use super::pull_request_to_merge;
    use factory_core::{CityId, External, Pipeline, WorkItem, WorkItemId};

    fn ext(key: &str, n: u64) -> External {
        External {
            key: key.into(),
            number: n,
            url: String::new(),
        }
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
