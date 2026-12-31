//! The user's standing choices, the model catalogue, and a few per-plan odds and ends.

use super::*;

/// Every model the user can choose between, and what each will accept.
///
/// Read live from each provider rather than hard-coded, so the picker cannot
/// offer a model that has been withdrawn or hide one that has just landed. It
/// also carries the credential state, which is why there is no separate status
/// call: "what can draft this?" and "will it work?" are one question.
#[server(ListModels, "/api")]
pub async fn list_models() -> Result<ModelCatalogue, ServerFnError> {
    Ok(crate::llm::catalogue::catalogue().await)
}

/// The user's standing choices for a new plan, kept in his profile so every
/// browser and every port he opens Kingdom on starts from them.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Preferences {
    /// Catalogue id of the model last chosen.
    pub model: Option<String>,
    /// Effort by wire name; `None` is the model's own default.
    pub effort: Option<String>,
    pub isolation: Option<factory_core::Isolation>,
    /// The project filter. `None` is "not said"; an empty string is every
    /// project.
    #[serde(default)]
    pub project: Option<String>,
}

impl Preferences {
    /// Whether nothing has been recorded yet.
    pub fn is_empty(&self) -> bool {
        self.model.is_none() && self.effort.is_none() && self.isolation.is_none()
    }
}

/// Reads the user's standing choices from `settings.json`.
#[server(LoadPreferences, "/api")]
pub async fn load_preferences() -> Result<Preferences, ServerFnError> {
    Ok(crate::profile::preferences())
}

/// Records the user's standing choices in `settings.json`.
/// JSON keeps the all-`None` preference object when resetting to Recommended;
/// form encoding would omit the entire argument.
#[server(name = SavePreferences, prefix = "/api", input = server_fn::codec::Json)]
pub async fn save_preferences(preferences: Preferences) -> Result<(), ServerFnError> {
    crate::profile::remember_preferences(&preferences)
        .map_err(|e| ServerFnError::new(format!("could not remember your choices: {e}")))
}

/// The project last chosen for a new work order.
#[server(LoadOrderProject, "/api")]
pub async fn load_order_project() -> Result<Option<String>, ServerFnError> {
    Ok(crate::profile::last_order_project())
}

/// Records the project for the next new work order.
#[server(SaveOrderProject, "/api")]
pub async fn save_order_project(project: String) -> Result<(), ServerFnError> {
    crate::profile::remember_order_project(&project)
        .map_err(|e| ServerFnError::new(format!("could not remember the project: {e}")))
}

/// The model browser tests go to, as saved; `None` is automatic.
///
/// Kept apart from [`Preferences`] because those are saved whole by the
/// browser, and a model change there must not erase this.
#[server(LoadBrowserModel, "/api")]
pub async fn load_browser_model() -> Result<Option<String>, ServerFnError> {
    Ok(crate::profile::settings().browser_model)
}

/// Records the model browser tests go to; `None` returns it to automatic.
#[server(SaveBrowserModel, "/api")]
pub async fn save_browser_model(model: Option<String>) -> Result<(), ServerFnError> {
    crate::profile::remember_browser_model(model)
        .map_err(|e| ServerFnError::new(format!("could not remember the tester: {e}")))
}

/// Ends the user's shell in a plan, deliberately.
///
/// The panel's close button, and nothing else. A shell now outlives its socket
/// (see [`crate::terminal`]), so the browser can no longer end one by
/// disconnecting -- which is the whole point, since navigating to a diff
/// disconnects too. Closing has to be said out loud.
///
/// Takes no lock and answers `()`: it neither reads nor changes the records,
/// and a plan that has no shell is not an error, it is the ordinary case.
#[server(EndTerminal, "/api")]
pub async fn end_terminal(plan: String) -> Result<(), ServerFnError> {
    crate::terminal::end(&PlanId::new(plan), false);
    Ok(())
}

/// Ends a plan's Ask Copilot session, leaving its ordinary shell alone.
#[server(EndCopilot, "/api")]
pub async fn end_copilot(plan: String) -> Result<(), ServerFnError> {
    crate::terminal::end(&PlanId::new(plan), true);
    Ok(())
}

/// The system prompt a plan's model is given, rendered exactly as a turn would
/// send it.
///
/// Goes through the same [`crate::llm::SystemPrompt::assemble`] and `render`
/// that [`crate::turn::converse`] uses, with the plan's own workspace, permissions and
/// approval. A second rendering path would drift from the real one the first
/// time either was touched, and showing the user a prompt the model never
/// received is worse than showing nothing.
///
/// Derived on demand rather than stored on the plan: the text is a function of
/// the plan, the city on disk and every `AGENTS.md` found on the way up, so a
/// copy frozen into `plans/<id>.json` would grow every write and go stale.
///
/// **This is the prompt as it would be assembled *now*.** A plan approved since
/// its last turn shows the widened permissions -- the honest answer to what the
/// next round will be told, rather than what the first round read.
#[server(PlanBriefing, "/api")]
pub async fn plan_briefing(plan: String) -> Result<String, ServerFnError> {
    use crate::llm::{CityBrief, SystemPrompt};

    let plan_id = PlanId::new(plan);
    let kingdom = lock()?;

    let Some(plan) = kingdom.plan(&plan_id) else {
        return Err(ServerFnError::new(
            "That work order is no longer in the records.",
        ));
    };
    let Some(city) = kingdom.city(&plan.city) else {
        return Err(ServerFnError::new("That work order's project is gone."));
    };

    // Briefed on the workspace the plan actually holds, exactly as `draft_plan`
    // does -- an isolated plan's prompt names files in its worktree, and a
    // viewer showing the city's checkout instead would be quietly wrong.
    let brief = CityBrief::from_city(city, &plan.workspace);
    let root = std::path::PathBuf::from(&kingdom.root);
    // The project's own root. `brief.path` is the plan's *workspace*, which for
    // an isolated plan is a worktree under `.kingdom/` -- and a shared resource
    // belongs to the project, so looking one up under the worktree finds
    // nothing. This viewer must render what `turn::converse` sends, so it
    // resolves the city root the same way.
    let city_root = city.checkout(&root);
    let plan = plan.clone();
    // Assembling looks the plan up again, which waits for this lock.
    drop(kingdom);

    Ok(SystemPrompt::assemble(
        &plan_id,
        &brief,
        &plan.workspace,
        plan.permissions,
        plan.approved_proposal().is_some(),
        &root,
        &city_root,
        plan.isolation,
        crate::services::mounts_for_plan(
            Some(&city_root),
            std::path::Path::new(&plan.workspace.path),
            plan.mounts.as_deref(),
        ),
    )
    .render())
}

/// A suggested starting folder, so the user is not typing a path from scratch.
#[server(SuggestRoot, "/api")]
pub async fn suggest_root() -> Result<String, ServerFnError> {
    // The folder last opened, above any guess: if the user has told us once,
    // that answer beats probing for a folder called `dev`. Reached only when
    // the picker is showing at all -- boot reopens it without asking.
    if let Some(last) = crate::profile::last_kingdom() {
        if last.is_dir() {
            return Ok(last.to_string_lossy().to_string());
        }
    }

    let home = std::env::var("HOME").unwrap_or_default();
    for candidate in ["dev", "Development", "projects", "code", "src", "repos"] {
        let p = std::path::Path::new(&home).join(candidate);
        if p.is_dir() {
            return Ok(p.to_string_lossy().to_string());
        }
    }
    Ok(home)
}

/// Expands a leading `~` to the user's home directory.
#[cfg(feature = "ssr")]
pub(super) fn expand_home(path: &str) -> String {
    let trimmed = path.trim();
    if let Some(rest) = trimmed.strip_prefix("~") {
        if let Ok(home) = std::env::var("HOME") {
            return format!("{home}{rest}");
        }
    }
    trimmed.to_string()
}
