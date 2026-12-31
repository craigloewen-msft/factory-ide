//! Closing a plan: landing its work or setting it aside, and the commit it lands as.

use super::*;

/// Closes a plan: lands its work, or sets it aside.
///
/// The two endings share this one function because they share their whole
/// shape -- check the plan can be closed, do the git work, settle or report --
/// and differ only in which disposal runs. Splitting them would duplicate the
/// guards, and a guard that exists in one copy is a guard that will be missed
/// in the other.
///
/// A refusal from git comes back as `Ok`, with the reason recorded in the
/// plan's log. `Err` means the server could not do the work at all.
#[server(FinishPlan, "/api")]
pub async fn finish_plan(plan: String, how: Disposition) -> Result<Plan, ServerFnError> {
    let plan_id = PlanId::new(plan);

    let (workspace, city_root, root, message, sealed) = {
        let kingdom = lock()?;
        let Some(existing) = kingdom.plan(&plan_id) else {
            return Err(ServerFnError::new(
                "That work order is no longer in the records.",
            ));
        };

        // A draft in flight is mid-write: merging under it would land half a
        // thought, and removing its worktree would pull the floor out.
        if existing.is_busy() {
            return Err(ServerFnError::new(
                "This work order's plan is still being drafted. Wait for it to finish.",
            ));
        }

        // Already settled: its worktree is gone, so there is nothing left to do
        // and repeating the disposal would only produce confusing git errors.
        if existing.status.is_settled() {
            return Ok(existing.clone());
        }

        // A subagent's workspace is a *clone of its parent's* -- same path,
        // same branch, same id -- because a subagent works alongside the plan
        // that sent it rather than in a checkout of its own.
        //
        // So finishing one would merge the parent's half-finished work and then
        // delete the worktree out from under a plan still running in it. The
        // conversation never offers the button, but the blast radius here is
        // the user's actual work, so the guard is here rather than in the UI.
        if existing.is_subagent() {
            return Err(ServerFnError::new(
                "This is a sub-task, and it works in the worktree of the work order \
                 that started it -- it has nothing of its own to merge or archive. \
                 Finish the work order that started it instead.",
            ));
        }

        // A discussion reads the run's worktree; finishing it would merge or
        // archive work it does not own. It is closed instead.
        if existing.is_discussion() {
            return Err(ServerFnError::new(
                "This is a discussion about a work order; close it instead.",
            ));
        }

        if let Some(item) = &existing.managed_by {
            return Err(ServerFnError::new(format!(
                "This run belongs to {item}, and the factory lands or scraps it from \
                 there. Accept, rework or scrap {item} instead."
            )));
        }

        let Some(city) = kingdom.city(&existing.city) else {
            return Err(ServerFnError::new("That work order's project is gone."));
        };

        (
            existing.workspace.clone(),
            city.checkout(&kingdom.root),
            std::path::PathBuf::from(&kingdom.root),
            commit_message(existing),
            existing.isolation.is_sealed(),
        )
    };

    // Read before the disposal, because the disposal is what destroys it:
    // `worktree remove --force` takes `.kingdom/draft.md` with the checkout, and
    // the draft was never committed to be recoverable from the branch. This is
    // the last moment the plan's own document exists.
    //
    // Read unconditionally, even for a merge that git may refuse. Holding a few
    // kilobytes that turn out not to be needed costs nothing; discovering after
    // a successful teardown that the file should have been read costs the
    // document.
    let draft = crate::tools::propose_plan::draft_body(&workspace)
        .map_err(|e| ServerFnError::new(format!("This plan's draft could not be read: {e}")))?;

    // A restart into a newer build must not cut the disposal in half.
    let _whole = crate::self_update::unbreakable().await;

    // The user's own shell in this plan goes first of all. It has the worktree
    // as its working directory, so `git worktree remove` below would be
    // fighting a live process; and a shell in a namespace about to be torn down
    // is a shell into nowhere. Nothing happens for a plan he never opened one
    // in.
    crate::terminal::shutdown(&plan_id);

    // The plan's network goes before its worktree does. Ordered deliberately:
    // the namespace holds whatever the agent left running -- a dev server, a
    // watcher -- and those processes have the worktree as their working
    // directory. Killing them first means `git worktree remove` is not fighting
    // a process still writing into the directory it is trying to delete.
    //
    // Unconditional, like the draft read above: a plan on the shared network
    // has no namespace and this does nothing at all.
    crate::namespaces::shutdown(&plan_id);

    // The city's shared services are **not** touched here. They are reconciled
    // once the plan has actually been settled below -- see the call after
    // `update`. Letting go here would be wrong twice over: the plan is still
    // live at this point, so a reconcile would immediately re-enrol it; and a
    // merge git refuses leaves the plan in play, still needing its database.

    let finish = match how {
        // A review is closed rather than archived: nothing of the agent's is
        // meant to be kept, and the branch is Kingdom's scratch copy of
        // somebody else's. `merge` refuses a review on its own account.
        Disposition::Archive if workspace.mode.pull_request().is_some() => {
            let patch = crate::store::archive_patch(&root, &plan_id);
            crate::worktree::close_review(&city_root, &workspace, &patch).await
        }
        Disposition::Merge => {
            let ready = match sealed {
                true => crate::worktree::discard_sealed_build(&city_root, &workspace).await,
                false => Ok(()),
            };
            match ready {
                Ok(()) => crate::worktree::merge(&city_root, &workspace, &message).await,
                Err(e) => Err(e),
            }
        }
        Disposition::Archive => {
            let patch = crate::store::archive_patch(&root, &plan_id);
            crate::worktree::archive(&city_root, &workspace, &patch, &message).await
        }
    }
    .map_err(|e| ServerFnError::new(e.to_string()))?;

    let merged = matches!(how, Disposition::Merge);
    let plan = conclude(&plan_id, &workspace, &root, draft, finish).await;
    if merged {
        crate::self_update::landed(&city_root);
    }
    plan.map(to_browser)
}

/// Records how a plan's work was disposed of, and lets go of everything it
/// held once it is over -- the half of [`finish_plan`] after git has spoken.
///
/// Shared with the factory, whose ship station lands work by the same steps
/// (see `factory::ship`), so a plan the factory
/// lands is settled exactly as one the user merged.
#[cfg(feature = "ssr")]
pub(crate) async fn conclude(
    plan_id: &PlanId,
    workspace: &factory_core::Workspace,
    root: &std::path::Path,
    draft: Option<String>,
    finish: crate::worktree::Finish,
) -> Result<Plan, ServerFnError> {
    use crate::worktree::Finish;

    // Read before `finish` is consumed by the `update` below, so both the
    // teardown above and the artifact sweep further down can ask the same
    // question of the same answer.
    let settled = matches!(finish, Finish::Settled(_) | Finish::CleanupPending(..));
    let warning = match &finish {
        Finish::CleanupPending(_, why) => Some(why.clone()),
        _ => None,
    };

    // Only once the work has actually landed. A refused merge leaves the plan
    // in play, and killing the model's dev server under a plan the user is
    // about to retry would take away the thing he needs to see to fix it.
    //
    // The browser goes with it, for the same reason and on the same terms: a
    // settled plan's Chrome is holding nine processes and most of a gigabyte on
    // behalf of work that is over.
    if settled {
        crate::factory::leases::release_all(plan_id.as_str());
        crate::tools::tmux::dismiss(plan_id).await;
        crate::tools::browser::dismiss(plan_id).await;
        crate::namespaces::tmp::forget(plan_id, std::path::Path::new(&workspace.path)).await;
    }

    let mut kingdom = lock()?;
    let mut filed = false;
    let plan = update(&mut kingdom, plan_id, |p| match finish {
        Finish::Settled(outcome) | Finish::CleanupPending(outcome, _) => {
            // The plan's document outlives the checkout it was written in.
            // Usually this is a no-op -- `file_plan` is write-once and an
            // approved plan was filed at the moment of the grant -- but a plan
            // archived while still awaiting review, or set aside and then
            // archived, was never approved and is filed here for the first and
            // only time. That is the case this exists for.
            //
            // A plan that never drafted files nothing, and that is not a
            // failure: it is what an abandoned plan looks like.
            if let Some(body) = &draft {
                match crate::store::file_plan(root, p, body) {
                    Ok(path) => {
                        filed = true;
                        p.note(
                            NoteKind::Merge,
                            format!("Plan filed at {}.", path.display()),
                        );
                    }
                    // Reported rather than fatal, exactly as at approval: the
                    // work has already landed and cannot be un-landed over a
                    // bookkeeping failure.
                    Err(e) => p.note(
                        NoteKind::Failed,
                        format!("Could not file this plan's document: {e}."),
                    ),
                }
            }

            p.note(NoteKind::Merge, outcome.summary());
            if let Some(why) = warning {
                p.note(NoteKind::Merge, why);
            }
            p.settle(outcome);
        }
        // Nothing about the plan has changed, so nothing about its status
        // does either: it is still awaiting review, because it is.
        Finish::Refused(why) => p.note(NoteKind::Merge, why),
        // The same on disk, and a different kind on purpose. This is the one
        // refusal an agent can clear, and the conversation finds it by matching on
        // the kind -- see `NoteKind::MergeConflict`.
        Finish::Diverged(why) => p.note(NoteKind::MergeConflict, why),
    })
    .ok_or_else(|| ServerFnError::new("That work order vanished mid-request."))?;

    // A plan working *in place* has no worktree to tear down, so nothing has
    // removed its draft -- it would be left sitting in the user's own project
    // folder. `discard_draft` is a no-op for an isolated plan, whose whole
    // checkout is already gone.
    //
    // Guarded on the filing having actually succeeded, because this deletes the
    // only remaining copy. If filing failed, the draft stays exactly where it
    // is and the note above says why -- a file the user has to tidy up himself
    // is a far better outcome than a plan deleted twice over.
    if filed {
        crate::tools::propose_plan::discard_draft(workspace);
    }

    // The pictures the agent took go here, and *only* here. They are kept for
    // the whole life of the plan precisely so the user can still look at them
    // after the work is done -- the one thing that ends them is the plan itself
    // ending. Guarded on `Settled` for the same reason the browser and the tmux
    // server are: a merge git refused leaves the plan in play, and taking away
    // what he is reading while he decides what to do about the conflict would
    // be the worst possible moment for it.
    //
    // A worktree is already gone by now, so this is really about a plan working
    // in place. See `tools::discard_artifacts`.
    if settled {
        crate::tools::discard_artifacts(workspace);
    }

    // Now that the plan is settled -- and only now -- the wells are reconciled
    // against who is left. A container is stopped only if *nobody* is drawing
    // from it: five plans on one project share one database, and four of them
    // finishing must not take it away from the fifth. Its named volume is kept
    // regardless, because the user's data is the whole reason it existed.
    //
    // After `update` rather than before, because that is what makes this plan
    // absent from the population. A merge git *refused* leaves the plan live
    // and its database standing, which is right: he is going to try again.
    reconcile_wells(&kingdom);

    Ok(plan)
}

/// The one commit a plan's work lands as: its title, as the user read it in
/// the rail.
///
/// It goes into the user's history (or onto a pull request), so it is written
/// to read like a commit he made himself. It names the work, never the tool
/// that did it. A plan with no usable title falls back to the first line of
/// the prompt that opened it.
#[cfg(feature = "ssr")]
pub(super) fn commit_message(plan: &Plan) -> String {
    let title = plan.title.trim();
    if !title.is_empty() {
        return title.to_string();
    }
    plan.prompt
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.chars().take(72).collect())
        .unwrap_or_else(|| "Update".to_string())
}
