//! What a plan has changed, and the pull requests and branches it works against.

use super::*;

/// The open pull requests on a city's GitHub repository.
///
/// Never an `Err` for an ordinary absence -- see [`factory_core::PullRequestList`].
/// The lock is released before `gh` runs: it is a network call, and holding
/// the kingdom's mutex across it would freeze every plan behind GitHub.
#[server(ListPullRequests, "/api")]
pub async fn list_pull_requests(
    city: String,
) -> Result<factory_core::PullRequestList, ServerFnError> {
    let city_id = factory_core::CityId::new(city);
    let root = {
        let kingdom = lock()?;
        let Some(city) = kingdom.city(&city_id) else {
            return Ok(factory_core::PullRequestList::Unavailable(
                "That project is no longer in this factory.".to_string(),
            ));
        };
        city.checkout(&kingdom.root)
    };
    Ok(crate::github::list(&root).await)
}

/// Files the comments the user picked and edited from a review's findings, as
/// one GitHub review with the outcome he chose. Returns its address.
///
/// The second of Kingdom's two writes to GitHub (the other is pushing a fix),
/// and like that one it happens only on the user's own press. It runs here,
/// with the server's -- the user's -- `gh`; the review plan itself is cut off
/// from GitHub and stays so. The browser archives the review after.
#[server(PostReviewComments, "/api")]
pub async fn post_review_comments(
    review: String,
    comments: Vec<factory_core::ReviewComment>,
    #[server(default)] event: factory_core::ReviewEvent,
) -> Result<String, ServerFnError> {
    let review_id = PlanId::new(review);
    let comments: Vec<_> = comments
        .into_iter()
        .filter(|c| !c.body.trim().is_empty())
        .collect();
    if comments.is_empty() && !event.may_be_empty() {
        return Err(ServerFnError::new(
            "There is nothing to file: every comment is unchecked or empty. Only an approval may be filed without one.",
        ));
    }
    let (city_root, pr) = {
        let kingdom = lock()?;
        let Some(reviewing) = kingdom.plan(&review_id) else {
            return Err(ServerFnError::new(
                "That review is no longer in the records.",
            ));
        };
        let Some(pr) = reviewing.workspace.mode.pull_request() else {
            return Err(ServerFnError::new(
                "Only a review of a pull request has comments to file.",
            ));
        };
        if reviewing.pr_review.is_none() {
            return Err(ServerFnError::new("This review has no findings yet."));
        }
        if reviewing.mid_turn() {
            return Err(ServerFnError::new(
                "The review is still working. Wait for it to finish before filing comments.",
            ));
        }
        let Some(city) = kingdom.city(&reviewing.city) else {
            return Err(ServerFnError::new("That review's project is gone."));
        };
        (city.checkout(&kingdom.root), pr.clone())
    };

    let _whole = crate::self_update::unbreakable().await;
    let url = crate::github::post_review(&city_root, pr.number, &pr.head_sha, &comments, event)
        .await
        .map_err(ServerFnError::new)?;

    let mut kingdom = lock()?;
    let filed = comments.len();
    update(&mut kingdom, &review_id, |p| {
        p.note(
            NoteKind::Workspace,
            format!(
                "{} #{} with {filed} comment{} as a GitHub review: {url}",
                match event {
                    factory_core::ReviewEvent::Comment => "Commented on",
                    factory_core::ReviewEvent::Approve => "Approved",
                    factory_core::ReviewEvent::RequestChanges => "Requested changes on",
                },
                pr.number,
                if filed == 1 { "" } else { "s" },
            ),
        );
    });
    Ok(url)
}

/// Whether this machine can give a plan a network of its own.
///
/// `None` when it can; the string is what to tell the user when it cannot, and
/// it names the package to install. Asked by the prompt bar so the option can
/// be offered as *disabled with a reason* rather than offered and then refused
/// after he has typed his prompt.
#[server(NetworkAvailable, "/api")]
pub async fn network_available() -> Result<Option<String>, ServerFnError> {
    Ok(crate::namespaces::availability()
        .err()
        .map(|e| e.to_string()))
}

/// Local branches in a city's repository, for the workspace picker.
///
/// Offered as a list so the user picks a branch that exists rather than typing
/// one that does not. A city with no git yields an empty list, which the picker
/// reads as "nothing to offer here".
#[server(ListBranches, "/api")]
pub async fn list_branches(city: String) -> Result<Vec<String>, ServerFnError> {
    use factory_core::CityId;

    let city_id = CityId::new(city);
    let root = {
        let kingdom = lock()?;
        let Some(city) = kingdom.city(&city_id) else {
            return Ok(Vec::new());
        };
        city.checkout(&kingdom.root)
    };

    Ok(crate::worktree::branches(&root).await)
}

/// What one plan has changed against its city's default branch.
///
/// Keyed on the **plan** rather than the city, because the comparison is of the
/// plan's own workspace: an isolated plan works in a worktree, and the city's
/// checkout would show the user somebody else's files.
///
/// Never an error for an ordinary absence -- a disposed worktree, a project
/// without git, a repository with no default branch all come back as an empty
/// summary carrying a note that says which. The drawer exists to say what is
/// true, and "this is not a repository" is an answer rather than a failure. A
/// plan the records no longer hold is the one real error, because there is then
/// no workspace to name.
#[server(PlanChanges, "/api")]
pub async fn plan_changes(plan: String) -> Result<factory_core::ChangeSummary, ServerFnError> {
    let plan_id = PlanId::new(plan);
    let workspace = {
        let kingdom = lock()?;
        let Some(plan) = kingdom.plan(&plan_id) else {
            return Err(ServerFnError::new(
                "That work order is no longer in the records.",
            ));
        };
        grounded(&kingdom.root, &plan.workspace)
    };

    Ok(crate::review::changes(&workspace).await)
}

/// One changed file, as a side-by-side diff against the same base.
///
/// # The boundary
///
/// This is a place where an outsider names a path and the server opens it, so
/// the path is resolved through a [`crate::tools::Sandbox`] rooted at the
/// plan's workspace -- exactly as [`crate::artifact`] does -- so
/// `a/../../etc/passwd` is refused lexically, before git or the filesystem sees
/// it. What goes on to git is the *workspace-relative* form the sandbox agreed
/// to, never the string as it arrived.
#[server(PlanDiff, "/api")]
pub async fn plan_diff(
    plan: String,
    path: String,
) -> Result<factory_core::FileDiff, ServerFnError> {
    let plan_id = PlanId::new(plan);
    let workspace = {
        let kingdom = lock()?;
        let Some(plan) = kingdom.plan(&plan_id) else {
            return Err(ServerFnError::new(
                "That work order is no longer in the records.",
            ));
        };
        grounded(&kingdom.root, &plan.workspace)
    };

    let inside = within_workspace(&workspace, &path).map_err(ServerFnError::new)?;

    Ok(crate::review::diff(&workspace, &inside).await)
}

/// The lines a diff left out, when the user asks to see further.
///
/// The panel keeps a change and three lines either side of it, which is often
/// not enough to say *where* a change is -- the function it sits inside starts
/// above the first row shown. This is how the strip between two hunks fills
/// itself in.
///
/// # Why this is a request at all
///
/// Sending the whole file with the diff and folding it in the browser would be
/// simpler and would undo the row cap the panel is built around: a 40,000-line
/// file with one changed line is cheap today precisely because the unchanged
/// 39,990 never leave the server. So the user pays for what he asks to see,
/// when he asks -- and [`crate::review::context`] caps one answer in turn.
///
/// # The boundary
///
/// The sixth place in Kingdom where an outsider names a path and the server
/// opens it, held to the rule the other five keep: resolved through
/// [`within_workspace`] before git or the filesystem sees it.
#[server(PlanDiffContext, "/api")]
pub async fn plan_diff_context(
    plan: String,
    path: String,
    /// Where the run begins in each version, 1-based, and how long it is. Three
    /// numbers rather than a `Gap` because a server function's arguments are a
    /// wire format, and the browser holds the `Gap` they were taken from either
    /// way -- see [`factory_core::Gap`] for why both files are named.
    old_from: u32,
    new_from: u32,
    count: u32,
) -> Result<Vec<factory_core::DiffRow>, ServerFnError> {
    let plan_id = PlanId::new(plan);
    let workspace = {
        let kingdom = lock()?;
        let Some(plan) = kingdom.plan(&plan_id) else {
            return Err(ServerFnError::new(
                "That work order is no longer in the records.",
            ));
        };
        grounded(&kingdom.root, &plan.workspace)
    };

    let inside = within_workspace(&workspace, &path).map_err(ServerFnError::new)?;

    let gap = factory_core::Gap {
        old_from,
        new_from,
        count,
    };

    crate::review::context(&workspace, &inside, gap)
        .await
        .map_err(ServerFnError::new)
}

/// Puts a workspace on the actual disk, when its path does not already say
/// where it is.
///
/// [`factory_core::Workspace::path`] is documented as absolute, and every
/// workspace [`crate::worktree::prepare`] builds is -- but the *placeholder*
/// plans a kingdom opens with are made by `sample::starter_plans`, which has
/// only `City::path`, and that is relative to the kingdom root. So a starter
/// plan claims to work in `almanac` rather than in `/…/realms/…/almanac`, and
/// anything that opens the directory finds nothing there.
///
/// Resolved here rather than in `review.rs` because the kingdom root is what
/// closes the gap and this is the layer that holds it. It is a no-op for every
/// real plan, since an absolute path is already grounded.
#[cfg(feature = "ssr")]
pub(super) fn grounded(root: &str, workspace: &factory_core::Workspace) -> factory_core::Workspace {
    if std::path::Path::new(&workspace.path).is_absolute() {
        return workspace.clone();
    }

    let mut grounded = workspace.clone();
    grounded.path = std::path::Path::new(root)
        .join(&workspace.path)
        .to_string_lossy()
        .into_owned();
    grounded
}

/// Turns a path from the browser into one relative to the plan's workspace, or
/// refuses it.
///
/// Split out from [`plan_diff`] so the refusal can be tested without a kingdom
/// in global state -- the same split, for the same reason, as
/// `artifact::from_workspace`.
#[cfg(feature = "ssr")]
pub(super) fn within_workspace(
    workspace: &factory_core::Workspace,
    requested: &str,
) -> Result<String, String> {
    let shop = crate::tools::Sandbox::new(workspace.clone());
    let resolved = shop
        .resolve(requested)
        .map_err(|_| format!("{requested} is outside this work order's workspace."))?;

    shop.relative(&resolved)
        .filter(|inside| !inside.is_empty())
        .ok_or_else(|| format!("{requested} is outside this work order's workspace."))
}

/// Reads a review's pull request again -- its comments, its threads and its
/// tip -- and, if anything moved, asks the model to re-review.
///
/// Nothing new costs no model turn: a note says so and the plan is returned.
/// Otherwise the new tip (if any) is checked out into the review's own
/// worktree, the fresh discussion becomes the baseline, and what changed is
/// recorded as the user's next message. The caller then drafts, exactly as
/// after [`say`].
///
/// Returns the plan and whether a draft is wanted.
#[server(RefreshDiscussion, "/api")]
pub async fn refresh_discussion(plan: String) -> Result<(Plan, bool), ServerFnError> {
    use factory_core::NoteKind;

    let plan_id = PlanId::new(plan);
    let (city_root, workspace_path, pr, before) = {
        let kingdom = lock()?;
        let Some(p) = kingdom.plan(&plan_id) else {
            return Err(ServerFnError::new(
                "That review is no longer in the records.",
            ));
        };
        let Some(pr) = p.workspace.mode.pull_request() else {
            return Err(ServerFnError::new(
                "Only a review of a pull request has comments to fetch.",
            ));
        };
        if p.status.is_settled() {
            return Err(ServerFnError::new(
                "That review is closed. Open a new one to read the thread again.",
            ));
        }
        if p.mid_turn() || crate::turns::is_running(&plan_id) {
            return Err(ServerFnError::new(
                "The review is still working. Wait for it to finish, then fetch again.",
            ));
        }
        let Some(city) = kingdom.city(&p.city) else {
            return Err(ServerFnError::new("That review's project is gone."));
        };
        (
            city.checkout(&kingdom.root),
            p.workspace.path.clone(),
            pr.clone(),
            p.pr_discussion.clone(),
        )
    };

    let mut fresh = crate::github::discussion(&city_root, pr.number)
        .await
        .map_err(ServerFnError::new)?;
    // The baseline for a review opened before comments were read is its
    // checked-out commit and nothing said, so the whole thread reads as new.
    let before = before.unwrap_or_else(|| factory_core::Discussion {
        head_sha: pr.head_sha.clone(),
        ..Default::default()
    });

    // A push since: move the review's checkout to it. A review checkout holds
    // no work of its own, so nothing is lost.
    let mut new_head = None;
    let mut checkout_trouble = None;
    if !fresh.head_sha.is_empty() && fresh.head_sha != pr.head_sha {
        match crate::worktree::advance_review(
            std::path::Path::new(&workspace_path),
            &pr,
            &fresh.head_sha,
        )
        .await
        {
            Ok(()) => new_head = Some(fresh.head_sha.clone()),
            Err(e) => checkout_trouble = Some(e.to_string()),
        }
    }
    if checkout_trouble.is_some() {
        // Not claimed as moved: the model is still looking at the old commit.
        fresh.head_sha = pr.head_sha.clone();
    }

    let delta = fresh.new_since(&before);
    let new_ids: Vec<String> = {
        let old: std::collections::HashSet<String> = before.ids().into_iter().collect();
        fresh
            .ids()
            .into_iter()
            .filter(|i| !old.contains(i))
            .collect()
    };
    let wants_draft = !delta.is_empty();

    let mut kingdom = lock()?;
    update(&mut kingdom, &plan_id, |p| {
        if let Some(sha) = &new_head {
            if let WorkspaceMode::PullRequest(r) = &mut p.workspace.mode {
                r.head_sha = sha.clone();
            }
        }
        if let Some(e) = &checkout_trouble {
            p.note(
                NoteKind::Failed,
                format!(
                    "New commits were pushed, but the checkout could not be moved to them ({e})."
                ),
            );
        }
        p.pr_discussion = Some(fresh);
        p.pr_discussion_new = new_ids;
        if wants_draft {
            receive(p, delta.brief(), false);
        } else {
            p.note(
                NoteKind::Workspace,
                "Read the pull request again: nothing new since the last read.",
            );
        }
    })
    .map(|p| (to_browser_in(&kingdom, p), wants_draft))
    .ok_or_else(|| ServerFnError::new("That review is no longer in the records."))
}
