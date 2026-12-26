//! Starting a plan: opening it, cutting its workspace, and seating it in the records.

use super::*;

/// Opens a plan and returns immediately, before any drafting happens.
///
/// The split between opening and drafting is what lets the user land in the
/// plan's conversation the moment he presses Start: the plan has an id, a
/// title and his own words in its transcript before the model has been called
/// at all. [`draft_plan`] then does the slow half.
///
/// Makes **no model call**. It does, however, prepare the workspace. A workspace
/// that cannot be cut must fail loudly *before* a plan exists, rather than
/// leaving a plan pointing nowhere.
#[server(BeginPlan, "/api")]
pub async fn begin_plan(
    prompt: String,
    city: Option<String>,
    choice: Option<ModelChoice>,
    workspace: Option<WorkspaceMode>,
    isolation: Option<factory_core::Isolation>,
    mounts: Option<Vec<factory_core::services::MountSpec>>,
) -> Result<Plan, ServerFnError> {
    use factory_core::CityId;

    let prompt = prompt.trim().to_string();
    if prompt.is_empty() {
        return Err(ServerFnError::new("A request cannot be empty."));
    }
    // A pull request is reviewed, never worked on: it opens as a work order
    // on the PR review line, whose run settles the read-only remit. Letting
    // it in here would open one under `Propose`, one approval away from
    // editing somebody else's branch.
    if matches!(workspace, Some(WorkspaceMode::PullRequest(_))) {
        return Err(ServerFnError::new(
            "A pull request is opened for review from the Pull requests screen.",
        ));
    }
    // A fix is the review's own work order, moved onto a line that builds.
    if matches!(workspace, Some(WorkspaceMode::PullRequestFix(_))) {
        return Err(ServerFnError::new(
            "A pull request is fixed from its review's work order, with \"Fix these changes\".",
        ));
    }

    let city_id = CityId::new(
        city.ok_or_else(|| ServerFnError::new("Choose a project before sending a request."))?,
    );
    let mode = workspace.unwrap_or_default();

    // Resolved here rather than at draft time so the plan records what it will
    // actually be drawn by from the instant it appears in the rail. A model the
    // user's browser remembers but Copilot no longer serves degrades to the
    // default rather than failing the prompt outright.
    let choice = crate::llm::catalogue::catalogue()
        .await
        .resolve(choice.as_ref());

    let plan_id = PlanId::new(format!("plan-{}", next_plan_number()));

    let (city_root, isolation) = {
        let kingdom = lock()?;
        let Some(city) = kingdom.city(&city_id) else {
            return Err(ServerFnError::new("No such project in this factory."));
        };
        let isolation = match isolation {
            Some(mode) => mode,
            None => crate::factory_api::direct_isolation(&kingdom, &city_id)?,
        };
        (city.checkout(&kingdom.root), isolation)
    };

    // Refused *before* a plan exists, not when its first command runs. A plan
    // that took the setting and then quietly ran on the shared network would be
    // exactly the invisible isolation this feature exists to end -- and the
    // user would only find out when two agents collided on 3000 anyway.
    if isolation.is_isolated() && city_id.is_windows() {
        return Err(ServerFnError::new(factory_core::Isolation::WINDOWS_WHY));
    }
    if isolation.is_isolated() {
        crate::namespaces::availability().map_err(|e| ServerFnError::new(e.to_string()))?;
    }

    // The branch is named after the plan, so the name has to be settled before
    // the workspace is cut. `slug_for_prompt` is the same derivation
    // `Plan::opened` uses below, so the plan's `slug` and its branch agree.
    let workspace =
        crate::worktree::prepare(&city_root, &mode, &factory_core::slug_for_prompt(&prompt))
            .await
            .map_err(|e| ServerFnError::new(e.to_string()))?;

    let plan = Plan::opened(
        plan_id,
        city_id,
        &prompt,
        &choice,
        workspace.clone(),
        isolation,
    );
    open_plan(plan, mounts)
}

/// Records a freshly opened plan and announces it: the half of opening that
/// [`begin_plan`] and the factory's runs share.
///
/// One function rather than two copies, because everything here is a promise
/// the user relies on -- that isolation is written in the log, that a sealed
/// plan's folders are fixed at open, that another tab hears about it, that the
/// city's wells are raised -- and a review that skipped one of them would be a
/// plan quietly different from every other.
#[cfg(feature = "ssr")]
pub(crate) fn open_plan(
    mut plan: Plan,
    mounts: Option<Vec<factory_core::services::MountSpec>>,
) -> Result<Plan, ServerFnError> {
    use factory_core::NoteKind;

    let isolation = plan.isolation;
    let workspace = plan.workspace.clone();
    // What the user ticked in the isolation panel, recorded on the plan so it
    // is settled for the plan's whole life -- see [`Plan::mounts`]. Only for a
    // sealed plan: nothing else reads it, and storing a list against a plan
    // that has the user's whole filesystem anyway would be a fence it does not
    // have.
    plan.mounts = isolation.is_sealed().then_some(mounts).flatten();
    // Where an agent is fenced in is not something it said, it is something that
    // happened -- and isolation the user cannot see is isolation he cannot
    // trust, so it is recorded in the log rather than only in the header.
    plan.note(
        NoteKind::Workspace,
        match (&workspace.branch, workspace.mode.pull_request()) {
            (Some(branch), Some(pr)) => format!(
                "Checked out pull request #{} at {} in {} on {branch}. This checkout \
                 cannot push, and nothing the agent finds is posted to GitHub.",
                pr.number,
                pr.short_sha(),
                workspace.path
            ),
            (Some(branch), None) if workspace.mode.fixing().is_some() => {
                let pr = workspace.mode.fixing().expect("matched above");
                format!(
                    "Checked out pull request #{} at {} in {} on {branch}, to fix what its \
                     review found. Finishing this work order pushes the work to `{}` on GitHub.",
                    pr.number,
                    pr.short_sha(),
                    workspace.path,
                    pr.head
                )
            }
            (Some(branch), None) => {
                let mut said = format!("Working in {} on {branch}.", workspace.path);
                if let Some(start) = workspace.started() {
                    said.push_str(&format!(" {start}"));
                }
                said
            }
            (None, _) => format!("Working directly in {}, with no isolation.", workspace.path),
        },
    );
    // The same argument, for the other axis. A plan with its own network can
    // bind whatever port it likes, and the user needs to know that the `:3000`
    // this plan talks about is not the `:3000` in his own browser -- and a
    // sealed plan cannot see his files at all, which changes what it is
    // reasonable to ask of it.
    match isolation {
        factory_core::Isolation::Shared => {}
        factory_core::Isolation::Isolated => plan.note(
            NoteKind::Workspace,
            "On a network of its own: ports it opens belong to this work order alone, \
             and are forwarded to the host on ports shown in the log."
                .to_string(),
        ),
        factory_core::Isolation::Sealed => plan.note(
            NoteKind::Workspace,
            "On a machine of its own: its own network, and its own filesystem. \
             It sees this workspace, a read-only system and the folders you \
             allow in -- nothing else of yours is there to be changed."
                .to_string(),
        ),
    }

    let mut kingdom = lock()?;
    let root = std::path::PathBuf::from(&kingdom.root);
    remember(&root, &mut plan);
    kingdom.plans.push(plan.clone());
    // Opening does not go through `update`, so nothing else would announce it.
    // Without this a plan opened in one tab is invisible in another's rail
    // until something refetches the kingdom.
    crate::events::pulse(&plan);
    // A plan opened after the kingdom was has never crossed `assemble`, so this
    // is what enrols it as a drawer -- and raises the city's wells if it is the
    // first agent there. Taking its first turn no longer does this.
    reconcile_wells(&kingdom);

    Ok(plan)
}
