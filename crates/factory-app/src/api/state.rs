//! The in-memory record of the open folder, and the one door through which a plan changes.

use super::*;

/// In-memory kingdom state, backed by the records on disk.
///
/// A process-global `Mutex` is the right amount of machinery for a single-user
/// local tool: it is the read path, and [`crate::store`] is the write-through
/// behind it. Both sit behind these server functions, so swapping in SQLite
/// later touches only that module.
#[cfg(feature = "ssr")]
pub(super) mod global {
    use factory_core::Kingdom;
    use std::sync::atomic::AtomicU64;
    use std::sync::{Mutex, OnceLock};

    static KINGDOM: OnceLock<Mutex<Kingdom>> = OnceLock::new();

    pub fn get() -> &'static Mutex<Kingdom> {
        KINGDOM.get_or_init(|| Mutex::new(Kingdom::unopened()))
    }

    /// Monotonic counter behind plan ids, seeded from the records on disk when a
    /// kingdom is opened so a restart cannot reissue an id already in use.
    pub static PLAN_SEQ: AtomicU64 = AtomicU64::new(1);
}

/// Locks the kingdom, turning a poisoned mutex into a server error.
#[cfg(feature = "ssr")]
pub(crate) fn lock() -> Result<std::sync::MutexGuard<'static, Kingdom>, ServerFnError> {
    global::get()
        .lock()
        .map_err(|e| ServerFnError::new(format!("factory state poisoned: {e}")))
}

#[cfg(feature = "ssr")]
pub(crate) fn next_plan_number() -> u64 {
    global::PLAN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Applies a change to one plan, records it, publishes it, and returns the
/// result, so callers hand the browser the same value that was just stored.
///
/// The single funnel for plan mutations, which is why both persistence and push
/// hang off it: a caller cannot change a plan and forget to write it, and
/// equally cannot change a plan and forget to tell the conversation watching
/// it. See [`crate::events`] for why that second one had to live here rather
/// than at each call site.
#[cfg(feature = "ssr")]
pub(crate) fn update(
    kingdom: &mut Kingdom,
    id: &PlanId,
    change: impl FnOnce(&mut Plan),
) -> Option<Plan> {
    let root = std::path::PathBuf::from(&kingdom.root);
    // Resolved before the plan is borrowed mutably, and passed down rather than
    // looked up again: publishing attaches the city's shared services, and the
    // kingdom lock this caller is holding cannot be taken a second time.
    let city_root = city_root_in(kingdom, id);
    let plan = kingdom.plans.iter_mut().find(|p| &p.id == id)?;
    change(plan);
    remember(&root, plan);
    // After `remember`, not before: a failed write appends a note to the plan,
    // and the conversation should be told the thing that was actually stored
    // rather than an optimistic version of it.
    crate::events::publish_within(plan, city_root.as_deref());
    Some(plan.clone())
}

/// One plan as the server currently has it.
///
/// Returns `None` rather than erroring for an unknown id: a conversation may
/// connect to a plan that has since been forgotten, and an empty stream is the
/// honest answer.
#[cfg(feature = "ssr")]
pub fn snapshot(id: &PlanId) -> Option<Plan> {
    lock().ok()?.plan(id).cloned()
}

/// A plan's workspace folder as an absolute path, the way [`grounded`] reads
/// it: a seeded starter plan records one relative to the kingdom root.
#[cfg(feature = "ssr")]
pub fn workspace_dir(id: &PlanId) -> Option<std::path::PathBuf> {
    let kingdom = lock().ok()?;
    let plan = kingdom.plan(id)?;
    Some(grounded(&kingdom.root, &plan.workspace).path.into())
}

/// The whole kingdom as the server currently has it.
///
/// The counterpart to [`snapshot`], and there for the same reason: the map's
/// route is a plain Axum handler already inside the server, so it needs the
/// state without going out through a `#[server]` function.
#[cfg(feature = "ssr")]
pub fn kingdom_snapshot() -> Option<Kingdom> {
    lock().ok().map(|kingdom| kingdom.clone())
}

/// Where a plan's *project* lives, as opposed to where the plan works.
///
/// The distinction is the whole point. A plan works in its own worktree under
/// `<city>/.kingdom/`, but its shared services belong to the **city** -- so
/// five plans on one project must resolve to one path here, or they would each
/// raise a well of their own and share nothing.
///
/// It is also why the services manifest is read from here rather than from the
/// worktree: a plan that edits `services.toml` does not thereby get a private
/// database mid-flight. Its change takes effect when the work is merged.
#[cfg(feature = "ssr")]
pub fn city_root_of(id: &PlanId) -> Option<std::path::PathBuf> {
    let kingdom = lock().ok()?;
    city_root_in(&kingdom, id)
}

/// [`city_root_of`] for a caller that is already holding the kingdom.
///
/// The kingdom's mutex is a plain [`std::sync::Mutex`], which is **not**
/// reentrant: a thread that asks for it twice deadlocks itself and leaves the
/// lock held forever, so every later request hangs too. [`update`] runs with the
/// guard in hand and publishes from inside it, so anything on that path -- which
/// now includes resolving a plan's city for its shared services -- must take the
/// kingdom as an argument rather than reaching for the lock again.
#[cfg(feature = "ssr")]
pub fn city_root_in(kingdom: &Kingdom, id: &PlanId) -> Option<std::path::PathBuf> {
    let plan = kingdom.plan(id)?;
    let city = kingdom.city(&plan.city)?;
    Some(city.checkout(&kingdom.root))
}

/// A plan on its way to a browser and nowhere else.
///
/// Every `#[server]` function below hands back the plan it just changed, and
/// the browser does exactly what the watch socket's receiver does with it:
/// `Kingdom::insert`. So they are the same wire, and they carry the same
/// needless weight -- [`Plan::for_wire`] has the measurements.
///
/// It matters most on [`say`], which is the user *typing*: without this, every
/// message he sends is answered with a copy of the entire transcript including
/// megabytes of provider signatures, parsed and cloned in the same frame as his
/// next keystroke.
///
/// This is also where the plan's runtime facts -- ports, shared services --
/// are fitted, exactly as the watch socket's push path does it (see
/// `crate::events::on_the_wire`). A reply that skipped this used to be how a
/// browser's own request for a fresh copy of a plan overwrote a good,
/// ports-carrying copy the watch socket had just pushed: this function and
/// [`to_browser_in`] are now the one seam every route to a browser must cross,
/// and `Plan::for_wire` alone is never enough.
///
/// Named rather than inlined so that the rule is visible at each call site, and
/// so a function that is ever consumed server-side is an obvious exception
/// rather than a silent one. Nothing here changes what is stored.
#[cfg(feature = "ssr")]
pub(crate) fn to_browser(plan: Plan) -> Plan {
    let city_root = city_root_of(&plan.id);
    crate::events::on_the_wire(&plan, city_root.as_deref())
}

/// [`to_browser`] for a caller that is already holding the kingdom.
///
/// The kingdom's mutex is a plain [`std::sync::Mutex`], not reentrant -- the
/// same reason [`city_root_in`] exists next to [`city_root_of`]. A caller with
/// the guard in hand resolves the city through that guard rather than through
/// `to_browser`, which would deadlock the server while holding the lock.
#[cfg(feature = "ssr")]
pub(super) fn to_browser_in(kingdom: &Kingdom, plan: Plan) -> Plan {
    let city_root = city_root_in(kingdom, &plan.id);
    crate::events::on_the_wire(&plan, city_root.as_deref())
}

/// Writes a plan to the records, turning a failed write into something the user
/// can see rather than something that fails his prompt.
///
/// Refusing the work because the disk was full would be a worse outcome than an
/// unsaved plan he can see is unsaved -- the work itself is on a branch either
/// way, and it is only the bookkeeping that was lost.
#[cfg(feature = "ssr")]
pub(crate) fn remember(root: &std::path::Path, plan: &mut Plan) {
    if let Err(e) = crate::store::save(root, plan) {
        plan.note(
            NoteKind::Failed,
            format!(
                "Could not record this work order under {}: {e}. \
                 It will be forgotten when the server restarts.",
                root.display()
            ),
        );
    }
}

/// [`to_browser_in`] for a caller that has an entire [`Kingdom`], not one
/// plan -- `get_kingdom`, `open_kingdom`, `enter_proving_grounds`. Fits every
/// plan's runtime facts the same way, resolving each plan's city through the
/// kingdom it was already given rather than re-locking, so it is safe to call
/// whether or not the caller holds the global guard.
///
/// Without this, a whole-kingdom reply overwrote a plan's ports and shared
/// services with nothing the moment it crossed: the browser's own refetches
/// after `speak`, `finish`, `send_review` and `draft` were exactly how the
/// ports badge went blank the instant a turn ended, because each of those
/// asks for the whole kingdom again right after the good, ports-carrying copy
/// the watch socket had just pushed.
#[cfg(feature = "ssr")]
pub(super) fn kingdom_to_browser(kingdom: &Kingdom) -> Kingdom {
    let mut wire = kingdom.for_wire();
    for plan in wire.plans.iter_mut() {
        let city_root = city_root_in(kingdom, &plan.id);
        *plan = crate::events::on_the_wire(plan, city_root.as_deref());
    }
    wire
}
