//! Opening a folder or a proving ground, seating its plans, and keeping it inside the sandbox.

use super::*;

/// Returns the currently open kingdom, or an empty one if none is open.
///
/// [`kingdom_to_browser`], because this is the app's opening fetch and the
/// largest single transfer it makes: every plan at once, where a push carries
/// one. Stripping the model's opaque thinking here is what takes a real
/// kingdom's page from 13.9 MB down. Server state is untouched.
#[server(GetKingdom, "/api")]
pub async fn get_kingdom() -> Result<Kingdom, ServerFnError> {
    let kingdom = lock()?;
    Ok(kingdom_to_browser(&kingdom))
}

/// Opens a dev folder as the kingdom: scans it for cities and seats a model.
#[server(OpenKingdom, "/api")]
pub async fn open_kingdom(path: String) -> Result<Kingdom, ServerFnError> {
    use std::path::PathBuf;

    let expanded = expand_home(&path);
    let root = PathBuf::from(&expanded);

    if !root.is_dir() {
        return Err(ServerFnError::new(format!(
            "No such folder: {expanded}. Give an absolute path to your dev folder."
        )));
    }

    enforce_sandbox(&root)?;
    // `kingdom_to_browser` on the way out only. `assemble` has already stored
    // the whole kingdom, opaque thinking and all; what is narrowed and fitted
    // is the copy this browser is handed.
    assemble(&root, None).map(|k| kingdom_to_browser(&k))
}

/// Seeds a proving ground if needed and opens it.
///
/// The one-click path from a cold clone to a populated map. It exists so the
/// *safe* option is also the *easy* one: the opening screen otherwise demands an
/// absolute path to real work before showing anything at all, which makes
/// pointing the tool at real files the default first act.
#[server(EnterProvingGrounds, "/api")]
pub async fn enter_proving_grounds(fixture: Option<String>) -> Result<Kingdom, ServerFnError> {
    let name = fixture.unwrap_or_else(|| factory_core::mockdata::DEFAULT_FIXTURE.to_string());
    // `kingdom_to_browser` here and not inside `open_fixture`, which the boot
    // path also calls with no browser in sight. See `get_kingdom`.
    open_fixture(&name)
        .map(|k| kingdom_to_browser(&k))
        .map_err(ServerFnError::new)
}

/// Seeds a named proving ground if it is not already standing, and opens it.
///
/// Not `async`, and not a `#[server]` function, because the server itself needs
/// this too: `KINGDOM_REALM` opens a realm at boot, where there is no browser to
/// call anything. Both paths go through here rather than each doing its own
/// seed-then-scan, for the same reason [`assemble`] is shared -- two ways of
/// opening a realm would differ in some detail nobody notices until one of them
/// is wrong.
///
/// Errors are plain `String`s so the boot path can print one without dragging
/// `ServerFnError` into a context that has no server function in it.
#[cfg(feature = "ssr")]
pub fn open_fixture(name: &str) -> Result<Kingdom, String> {
    use factory_core::mockdata;

    let spec = mockdata::fixture(name).ok_or_else(|| {
        format!(
            "No such sample factory: {name}. Known samples: {}.",
            mockdata::fixture_names().join(", ")
        )
    })?;

    let root = crate::mock::fixture_path(name);

    // Only seed when it is not already there, so entering twice is instant and
    // does not silently discard a fixture the user has been poking at.
    if !crate::mock::is_proving_ground(&root) {
        crate::mock::seed(&spec, &root)
            .map_err(|e| format!("Could not create the sample factory: {e}"))?;
    }

    let root = root
        .canonicalize()
        .map_err(|e| format!("Could not resolve {}: {e}", root.display()))?;

    assemble_with_items(&root, Some(spec.starter_plans), Some(spec.starter_items))
        .map_err(|e| e.to_string())
}

/// Opens the kingdom the user last chose, if there is one on record.
///
/// Not a `#[server]` function, for the same reason [`open_fixture`] is not: the
/// caller is the boot path, where there is no browser to call anything.
///
/// `Ok(None)` means nothing was recorded -- the ordinary first run, and not a
/// problem. An `Err` means something *was* recorded and could not be honoured,
/// which is worth saying out loud before falling back to the picker.
///
/// The sandbox check is the part that matters: without it, `KINGDOM_SANDBOX=1`
/// would be quietly defeated by a root remembered from a session that ran
/// without it. It goes through the same canonicalising [`enforce_sandbox`] the
/// browser path uses rather than a second, looser rule.
#[cfg(feature = "ssr")]
pub fn open_last_kingdom() -> Result<Option<Kingdom>, String> {
    let Some(root) = crate::profile::last_kingdom() else {
        return Ok(None);
    };

    if !root.is_dir() {
        return Err(format!(
            "{} is no longer a folder. Choose a workspace folder again.",
            root.display()
        ));
    }

    enforce_sandbox(&root).map_err(|e| e.to_string())?;
    assemble(&root, None).map(Some).map_err(|e| e.to_string())
}

/// Closes the kingdom, returning the user to the opening screen.
///
/// The door out of an auto-opened kingdom. Without it, remembering the folder
/// would make the picker unreachable -- the app only shows it when no kingdom
/// is open, and one always would be. Forgetting is deliberate rather than
/// incidental: the next start must ask again, not reopen the folder just left.
///
/// Nothing recorded is deleted. The plans stay in the profile and come back
/// with the kingdom.
#[server(LeaveKingdom, "/api")]
pub async fn leave_kingdom() -> Result<(), ServerFnError> {
    *lock()? = Kingdom::unopened();
    crate::profile::forget_kingdom();
    // The dedupe is keyed by plan id and would otherwise carry a closed
    // kingdom's answers into the next one, so plans that had not changed since
    // would open silently and their badges never arrive.
    crate::events::forget_pulses();
    // Every agent in that kingdom has just gone away, so its wells are stopped.
    // Without this they stayed up for the life of the server, claimed by plans
    // nobody had open -- the one gap where "stopped when the last plan is done"
    // was not true.
    //
    // Reconciled against an explicitly empty population rather than against the
    // unopened kingdom above. The two are the same answer, and this one says so
    // without taking the lock a second time.
    reconcile_wells(&Kingdom::unopened());
    Ok(())
}

/// Every fixture the user can enter, for the opening screen.
#[server(ListRealms, "/api")]
pub async fn list_fixtures() -> Result<Vec<(String, String)>, ServerFnError> {
    Ok(factory_core::mockdata::fixtures()
        .into_iter()
        .map(|r| (r.name.to_string(), r.blurb.to_string()))
        .collect())
}

/// Scans a folder and seats its recorded plans, then stores it as the kingdom.
///
/// Shared by the real-folder and proving-ground paths so the two cannot drift:
/// a proving ground goes through exactly the same scanner. Only a proving
/// ground passes `starter_plans`; a real folder is never given fabricated ones.
#[cfg(feature = "ssr")]
pub(crate) fn assemble(
    root: &std::path::Path,
    starter_plans: Option<factory_core::mockdata::StarterPlansFn>,
) -> Result<Kingdom, ServerFnError> {
    assemble_with_items(root, starter_plans, None)
}

/// Moves a plan opened when Windows projects still ran in WSL onto the
/// machine's network, and says so. Nothing it started has outlived the server.
/// `true` when that changed it; a sealed one is left, and refused when it runs.
#[cfg(feature = "ssr")]
pub(crate) fn on_windows_now(plan: &mut Plan) -> bool {
    let now = plan.isolation.on_windows();
    if plan.isolation == now {
        return false;
    }
    plan.isolation = now;
    plan.note(
        NoteKind::Workspace,
        format!(
            "This work no longer has a network of its own. {}",
            factory_core::Isolation::WINDOWS_WHY
        ),
    );
    true
}

#[cfg(feature = "ssr")]
fn assemble_with_items(
    root: &std::path::Path,
    starter_plans: Option<factory_core::mockdata::StarterPlansFn>,
    starter_items: Option<factory_core::mockdata::StarterItemsFn>,
) -> Result<Kingdom, ServerFnError> {
    use crate::scan::scan_kingdom;

    let mut cities = scan_kingdom(root)
        .map_err(|e| ServerFnError::new(format!("Could not read {}: {e}", root.display())))?;

    // A kingdom recorded under the old layout -- inside its own root -- has its
    // records copied into the profile before anything reads them. Once only,
    // and the originals are left where they are; `profile::migrate` says why.
    if let Some(line) = crate::profile::migrate(root) {
        println!("  {line}");
    }

    let windows_projects = crate::projects::load(root, &mut cities);
    crate::windows::warm();
    // Cities are rescanned every time -- disk is their source of truth. Plans
    // are not: they are the one thing here that disk cannot tell us again.
    let recorded = crate::store::load(root);

    // Fabricated plans are for proving grounds only. A real folder opens with
    // exactly what was recorded for it: placeholder work orders about real
    // projects read as real work, and re-adding any the user deleted made them
    // impossible to get rid of.
    let plans = match starter_plans {
        None => recorded,
        Some(starter_plans) => {
            let seeding_starter_plans = recorded.is_empty();
            let mut plans = seed_starter_plans(recorded, &cities, starter_plans);
            // A fixture may gain a new scenario after it has already been
            // opened. Bring only the missing plans in; a saved scenario
            // (possibly edited by the user) remains authoritative and is never
            // rewritten.
            let mut added_plans = false;
            for plan in starter_plans(&cities) {
                if !plans.iter().any(|existing| existing.id == plan.id) {
                    plans.push(plan);
                    added_plans = true;
                }
            }

            // Written immediately so the next open reads it back as ordinary
            // history rather than seating a second one over the first.
            if (seeding_starter_plans || added_plans) && !plans.is_empty() {
                if let Err(e) = crate::store::save_all(root, &plans) {
                    leptos::logging::warn!("could not record the starter work orders: {e}");
                }
            }
            plans
        }
    };

    let mut plans = plans;
    for plan in plans
        .iter_mut()
        .filter(|p| p.city.is_windows() && p.is_live())
    {
        if on_windows_now(plan) {
            if let Err(e) = crate::store::save(root, plan) {
                leptos::logging::warn!("could not record {}'s isolation: {e}", plan.id);
            }
        }
    }

    // Ids resume above whatever is already recorded, so a restart cannot reissue
    // an id that a plan on disk is already using.
    global::PLAN_SEQ.store(
        crate::store::next_number(&plans),
        std::sync::atomic::Ordering::Relaxed,
    );

    let mut items = crate::factory::store::load(root);
    if let Some(starter_items) = starter_items {
        for item in starter_items(&cities, &plans) {
            if !items.iter().any(|existing| existing.id == item.id) {
                crate::factory::store::save(root, &item)
                    .map_err(|e| ServerFnError::new(format!("Could not seed a work order: {e}")))?;
                items.push(item);
            }
        }
    }

    let kingdom = Kingdom {
        name: root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Factory")
            .to_string(),
        root: root.to_string_lossy().to_string(),
        windows_projects,
        cities,
        plans,
        sandbox: crate::mock::is_proving_ground(root),
        // Work items, like plans, are history disk cannot tell us again.
        requests: crate::factory::intake::load(root, &items),
        items,
    };

    *lock()? = kingdom.clone();

    // The engine picks up from what was recorded: anything that was mid-stage
    // when the server stopped is carried on. Tests drive it by hand instead.
    #[cfg(not(test))]
    crate::factory::engine::start();

    // Recorded here rather than in each caller, so the real-folder and
    // proving-ground paths cannot drift -- and only ever *after* a folder has
    // actually opened, so a typo is never remembered and reopened at boot.
    // A proving ground is never remembered: it is a rehearsal, reached on
    // purpose through `FACTORY_REALM`, and remembering it would make every
    // ordinary start afterwards reopen fake work instead of the user's own.
    if !kingdom.sandbox {
        crate::profile::remember_kingdom(root);
    }

    // And the kingdom's wells are brought into line with the agents that are
    // actually alive in it, which is what makes a restart invisible: a
    // namespace lives in a process and a container does not, so five agents
    // that had a database before the server stopped must find it again without
    // any of them having to take a turn first.
    //
    // Here rather than in each caller for exactly the reason above -- every
    // path into a kingdom crosses this function.
    reconcile_wells(&kingdom);

    Ok(kingdom)
}

/// Brings the shared resources into line with this kingdom's live agents.
///
/// The one call every moment that changes the population makes: a kingdom
/// opened, a plan opened, a plan finished, a kingdom closed. It both raises and
/// stops, because `services::reconcile` computes the two from one input -- see
/// the invariant in that module.
///
/// # Why this is spawned rather than awaited
///
/// Raising a well can legitimately take minutes -- `services::READY_TIMEOUT` is
/// three of them, because the first run of an image includes pulling it. The
/// user must not sit on a folder picker for that, nor wait on `docker stop`
/// after pressing Merge: the screen moves at once and the wells follow, which
/// is also why `/resources` polls.
///
/// # Why the agents are collected here and not inside `services`
///
/// Because resolving a plan's city means reading the kingdom, and callers of
/// [`assemble`] hold its **non-reentrant** [`std::sync::Mutex`]. Going through
/// `city_root_of` would take that lock a second time on the same thread, which
/// is the deadlock [`city_root_in`] and [`kingdom_to_browser`] already exist to
/// avoid. So the population is read from the `Kingdom` value already in hand,
/// and only plain paths cross into the spawned task.
#[cfg(feature = "ssr")]
pub(crate) fn reconcile_wells(kingdom: &Kingdom) {
    let agents = agents_drawing(kingdom);
    let projects: Vec<std::path::PathBuf> = kingdom
        .cities
        .iter()
        .map(|c| c.checkout(&kingdom.root))
        .collect();

    // A test assembling a kingdom has no runtime, and panicking there would
    // make an unrelated test fail for a reason that has nothing to do with it.
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(crate::services::reconcile(agents, projects));
    }
}

/// Every agent that should be holding a well, with the city it works in.
///
/// Pure, and separate from [`reconcile_wells`], so the rule can be tested
/// without a Docker daemon, a tokio runtime or the process-global kingdom.
///
/// Two filters, both load-bearing:
///
/// - **`is_live`** -- a settled plan's worktree is gone and it is history. A
///   merged plan left holding a database would pin it open for the life of the
///   process. `Failed` still counts: it can be retried and its workspace is still
///   there.
/// - **`!is_subagent`** -- this one is not tidiness. A subagent works in its
///   parent's worktree and reaches the well through the parent's claim, and
///   [`finish_plan`] *refuses* to finish one. So a subagent recorded as a drawer
///   could never be released, and would hold its well open forever.
#[cfg(feature = "ssr")]
pub(crate) fn agents_drawing(kingdom: &Kingdom) -> Vec<(PlanId, std::path::PathBuf)> {
    kingdom
        .plans
        .iter()
        .filter(|plan| plan.is_live() && !plan.is_subagent() && !plan.is_discussion())
        .filter_map(|plan| Some((plan.id.clone(), city_root_in(kingdom, &plan.id)?)))
        .collect()
}

/// The plans a freshly opened kingdom starts with.
///
/// A model is seated **only over an empty store**. Fabricating one every time
/// would duplicate the whole opening model on the second open -- the user's
/// real replies to a sample plan sitting beside a pristine copy of the same
/// plan. Split out from [`assemble`] so the rule is testable without the
/// process-global kingdom.
#[cfg(feature = "ssr")]
pub(super) fn seed_starter_plans(
    recorded: Vec<Plan>,
    cities: &[factory_core::City],
    starter_plans: factory_core::mockdata::StarterPlansFn,
) -> Vec<Plan> {
    if recorded.is_empty() {
        starter_plans(cities)
    } else {
        recorded
    }
}

/// Refuses any folder outside the sandbox when `KINGDOM_SANDBOX` is set.
///
/// This is the setting for a session where Kingdom IDE is working on Kingdom
/// IDE. It turns "I meant to open the fake one" from something the user must
/// remember into something the server enforces -- and when plans get hands, it
/// is the wall that keeps an agent's first destructive command inside the
/// proving grounds.
///
/// Both sides are `canonicalize`d before comparing. Comparing the strings as
/// typed would let `sandbox/../../home/you/dev` through, which is precisely the
/// case that matters.
#[cfg(feature = "ssr")]
pub(super) fn enforce_sandbox(root: &std::path::Path) -> Result<(), ServerFnError> {
    if !sandbox_enforced() {
        return Ok(());
    }
    within_sandbox(&crate::mock::sandbox_root(), root).map_err(ServerFnError::new)
}

/// Whether `requested` lies inside `sandbox`, both fully resolved.
///
/// Split out from [`enforce_sandbox`] so the containment rule can be tested
/// directly: the environment variable it keys off is process-global, and a test
/// that mutated it would race every other test in the binary.
///
/// Both sides are `canonicalize`d before comparing, which is the whole substance
/// of the check. Comparing the strings as typed would admit
/// `sandbox/../../home/you/dev` -- a path that *starts with* the sandbox root
/// and resolves nowhere near it.
#[cfg(feature = "ssr")]
pub(super) fn within_sandbox(
    sandbox: &std::path::Path,
    requested: &std::path::Path,
) -> Result<(), String> {
    // A sandbox root that cannot be resolved contains nothing, so nothing may be
    // opened. Failing *open* here would quietly disable the whole protection at
    // exactly the moment it is misconfigured.
    let allowed = sandbox.canonicalize().map_err(|e| {
        format!(
            "KINGDOM_SANDBOX is set but the sandbox root {} is unusable: {e}. \
             Seed a sample factory first.",
            sandbox.display()
        )
    })?;

    let requested = requested
        .canonicalize()
        .map_err(|e| format!("Could not resolve {}: {e}", requested.display()))?;

    if !requested.starts_with(&allowed) {
        return Err(format!(
            "KINGDOM_SANDBOX is set: only folders inside {} may be opened. {} is outside it.",
            allowed.display(),
            requested.display()
        ));
    }

    Ok(())
}

#[cfg(feature = "ssr")]
pub(crate) fn sandbox_enforced() -> bool {
    matches!(
        crate::profile::env("SANDBOX")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}
