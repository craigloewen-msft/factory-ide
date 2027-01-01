//! The engine: what moves work items down their lines.
//!
//! A loop that wakes on a nudge or every couple of seconds, finds items that
//! want a slot, dispatches them through the state machine
//! (`factory_core::flow`), and performs the effect the machine asked for in a
//! task of its own -- an agent turn, a set of checks, a ship. Whatever comes
//! back is fed to the machine as the next event. The machine decides; this
//! only carries out.
//!
//! Every item the machine marks Running carries the effect it is waiting on
//! (`pending_effect`), and the engine keeps an in-memory set of the ones it is
//! actually performing. An item Running with an effect nobody is performing --
//! after a restart, or a task that died -- is picked up again on the next tick:
//! a report already filed for that attempt is read, work already landed is
//! recognised, and anything else is simply done again.
//!
//! The kingdom lock is a plain mutex: it is never held across an await here.

use super::store;
use crate::api::lock;
use factory_core::flow::{self, Event};
use factory_core::work::SlotKind;
use factory_core::{
    stop, CityId, Effect, Entry, ItemState, PlanId, PlanStatus, Speaker, StageKind, StageReport,
    StopKind, Timestamp, TrailKind, WorkItem, WorkItemId,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::Notify;

/// The most agent runs in flight at once, unless the user set otherwise.
pub const DEFAULT_AGENTS: usize = 4;
/// The most agent-free effects (checks, commands, shipping) in flight at
/// once, unless the user set otherwise.
pub const DEFAULT_GENERAL: usize = 10;

static AGENT_CAP: AtomicUsize = AtomicUsize::new(0);
static GENERAL_CAP: AtomicUsize = AtomicUsize::new(0);

fn cap_of(kind: SlotKind) -> &'static AtomicUsize {
    match kind {
        SlotKind::Agent => &AGENT_CAP,
        SlotKind::General => &GENERAL_CAP,
    }
}

/// The range a cap on the pool `kind` may take.
pub fn cap_range(kind: SlotKind) -> (usize, usize) {
    match kind {
        SlotKind::Agent => (1, 32),
        SlotKind::General => (1, 64),
    }
}

/// `n` held inside the range allowed for `kind`.
pub fn clamp_cap(kind: SlotKind, n: usize) -> usize {
    let (lo, hi) = cap_range(kind);
    n.clamp(lo, hi)
}

/// The cap a pool starts with: what the user saved, else the default.
fn initial(kind: SlotKind, saved: Option<usize>) -> usize {
    let default = match kind {
        SlotKind::Agent => DEFAULT_AGENTS,
        SlotKind::General => DEFAULT_GENERAL,
    };
    clamp_cap(kind, saved.unwrap_or(default))
}

/// The cap on the pool `kind`, across the whole factory.
pub fn most(kind: SlotKind) -> usize {
    let cap = cap_of(kind);
    match cap.load(Ordering::SeqCst) {
        0 => {
            let s = crate::profile::settings();
            let saved = match kind {
                SlotKind::Agent => s.agent_slots,
                SlotKind::General => s.general_slots,
            };
            let n = initial(kind, saved);
            cap.store(n, Ordering::SeqCst);
            n
        }
        n => n,
    }
}

/// Sets the cap on the pool `kind`, remembers it, and wakes the engine so a
/// raised cap starts waiting work now. Lowering it interrupts nothing: the
/// pool drains down to the new cap. Returns the cap actually set.
pub fn set_most(kind: SlotKind, n: usize) -> std::io::Result<usize> {
    let n = clamp_cap(kind, n);
    let mut s = crate::profile::settings();
    match kind {
        SlotKind::Agent => s.agent_slots = Some(n),
        SlotKind::General => s.general_slots = Some(n),
    }
    crate::profile::save_settings(&s)?;
    cap_of(kind).store(n, Ordering::SeqCst);
    nudge();
    Ok(n)
}

/// How often the engine looks without being nudged.
#[cfg(not(test))]
const TICK: Duration = Duration::from_secs(2);
/// Tests wait on the engine; a short tick keeps them from idling.
#[cfg(test)]
const TICK: Duration = Duration::from_millis(20);

/// An item being worked on, by the root of the factory it belongs to: item
/// numbers start again in every factory, so `WO-1` alone is ambiguous once
/// the user has opened another folder.
type Slot = (String, WorkItemId);

struct Engine {
    wake: Notify,
    in_flight: Mutex<HashMap<Slot, SlotKind>>,
    /// Signalled whenever a slot is released or changes pool.
    freed: Notify,
    // Read only by `start`, which tests never call; see there.
    #[cfg_attr(test, allow(dead_code))]
    started: AtomicBool,
}

fn engine() -> &'static Engine {
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    ENGINE.get_or_init(|| Engine {
        wake: Notify::new(),
        in_flight: Mutex::new(HashMap::new()),
        freed: Notify::new(),
        started: AtomicBool::new(false),
    })
}

fn in_flight() -> std::sync::MutexGuard<'static, HashMap<Slot, SlotKind>> {
    engine().in_flight.lock().unwrap_or_else(|e| e.into_inner())
}

/// How many of the factory at `root`'s slots of `kind` are working now.
pub fn busy(root: &str, kind: SlotKind) -> usize {
    in_flight()
        .iter()
        .filter(|((r, _), k)| r == root && **k == kind)
        .count()
}

/// The slot each of the factory at `root`'s running items holds now.
pub fn holding(root: &str) -> Vec<(WorkItemId, SlotKind)> {
    in_flight()
        .iter()
        .filter(|((r, _), _)| r == root)
        .map(|((_, id), k)| (id.clone(), *k))
        .collect()
}

/// Moves the item `id`'s slot to the pool `kind`, because what its run is
/// waiting on changed: the model needs an agent slot, a tool call a general
/// one. Waits while that pool is full; frees the old slot as soon as it moves
/// so waiting work can start. Does nothing for an item holding no slot.
pub async fn shift(root: &str, id: &WorkItemId, kind: SlotKind) {
    let key = (root.to_string(), id.clone());
    loop {
        // Registered before looking, so a release between the look and the
        // wait is not missed.
        let freed = engine().freed.notified();
        if try_shift(&mut in_flight(), &key, kind, most(kind)) {
            engine().freed.notify_waiters();
            nudge();
            return;
        }
        tokio::select! {
            _ = freed => {}
            _ = tokio::time::sleep(TICK) => {}
        }
    }
}

/// The pure step of `shift`: `true` once `key` holds `kind` (or holds
/// nothing), `false` when `kind`'s pool is full and it must wait.
fn try_shift(held: &mut HashMap<Slot, SlotKind>, key: &Slot, kind: SlotKind, most: usize) -> bool {
    match held.get(key) {
        None => true,
        Some(k) if *k == kind => true,
        Some(_) => {
            let used = held
                .iter()
                .filter(|((r, _), k)| *r == key.0 && **k == kind)
                .count();
            if used >= most {
                return false;
            }
            held.insert(key.clone(), kind);
            true
        }
    }
}

/// Starts the engine, once. Safe to call from anywhere on the server; outside
/// a tokio runtime it does nothing.
///
/// Its one caller, `api::open`, is `#[cfg(not(test))]` -- tests drive the
/// engine by hand -- so a test build sees no caller.
#[cfg_attr(test, allow(dead_code))]
pub fn start() {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    if engine().started.swap(true, Ordering::SeqCst) {
        nudge();
        return;
    }
    runtime.spawn(super::leases::watch_windows_servers());
    runtime.spawn(async {
        loop {
            tick();
            tokio::select! {
                _ = engine().wake.notified() => {}
                _ = tokio::time::sleep(TICK) => {}
            }
        }
    });
}

/// Asks the engine to look now rather than at its next tick.
pub fn nudge() {
    engine().wake.notify_one();
}

/// One item, as the factory has it now.
pub fn item(id: &WorkItemId) -> Option<WorkItem> {
    lock().ok()?.item(id).cloned()
}

/// Where a project in the open factory lives on disk.
pub fn project_root(project: &CityId) -> Option<std::path::PathBuf> {
    let k = lock().ok()?;
    let city = k.city(project)?;
    Some(city.checkout(&k.root))
}

/// One pass: dispatch what can be, and pick up anything orphaned.
pub fn tick() {
    // The server is about to restart into a newer build: nothing new starts
    // until it is back.
    let held = crate::self_update::holds_work();
    if !held {
        super::intake::tick();
        super::dependencies::tick();
        super::dependencies::retry_fixed();
    }
    watchdog();
    if held {
        return;
    }
    restart_stuck();
    super::watch::tick();
    let (root, mut items): (String, Vec<WorkItem>) = match lock() {
        Ok(k) => (k.root.clone(), k.items.clone()),
        Err(_) => return,
    };
    // Dispatch in the order the user set on the queue screen.
    factory_core::queue::sort(&mut items);

    // Orphans first: an effect the machine is waiting on that nobody is
    // performing. They already hold a slot, by the machine's reckoning.
    for item in &items {
        let Some(effect) = item.pending_effect.clone() else {
            continue;
        };
        if item.state != ItemState::Running || !claim(&root, &item.id, effect.slot_kind()) {
            continue;
        }
        spawn(root.clone(), item.id.clone(), effect, true);
    }

    let mut agents = busy(&root, SlotKind::Agent);
    let mut general = busy(&root, SlotKind::General);
    for item in items.iter().filter(|i| flow::wants_slot(i)) {
        let Some(kind) = item.waiting_for() else {
            continue;
        };
        // A full pool skips only its own kind, so a queued Ship never waits
        // behind four agents.
        if !has_room(kind, agents, general) {
            if !has_room(SlotKind::Agent, agents, general)
                && !has_room(SlotKind::General, agents, general)
            {
                break;
            }
            continue;
        }
        if let Some(wip) = item.line.wip.filter(|w| *w > 0) {
            let on_line = items
                .iter()
                .filter(|o| {
                    o.line.id == item.line.id
                        && o.project == item.project
                        && o.state == ItemState::Running
                })
                .count();
            if on_line >= wip as usize {
                continue;
            }
        }
        if !claim(&root, &item.id, kind) {
            continue;
        }
        match apply(&item.id, Event::Dispatched) {
            Ok(next) => match next.pending_effect.clone() {
                Some(effect) => {
                    match kind {
                        SlotKind::Agent => agents += 1,
                        SlotKind::General => general += 1,
                    }
                    spawn(root.clone(), item.id.clone(), effect, false);
                }
                None => release(&root, &item.id),
            },
            Err(_) => release(&root, &item.id),
        }
    }
}

/// Stops work that has gone wrong without anyone noticing: an agent making
/// the same call over and over, or an item past its line's time budget.
fn watchdog() {
    let Ok(k) = lock() else { return };
    let now = Timestamp::now();
    let mut stops: Vec<(WorkItemId, String, StopKind)> = Vec::new();
    for item in &k.items {
        if let Some(why) = now.and_then(|now| stop::over_budget(item, now)) {
            stops.push((item.id.clone(), why, StopKind::BudgetExceeded));
            continue;
        }
        if !matches!(item.pending_effect, Some(Effect::StartRun { .. })) {
            continue;
        }
        let Some(plan) = item.run.as_ref().and_then(|r| k.plan(r)) else {
            continue;
        };
        // This attempt's calls only: everything since the factory last spoke,
        // and since the attempt was dispatched. One just dispatched has not
        // been told its stage yet, so the last calls are another attempt's.
        let dispatched = item
            .trail
            .iter()
            .rfind(|t| t.kind == TrailKind::Dispatched)
            .and_then(|t| t.at);
        let start = plan
            .transcript
            .iter()
            .rposition(|e| matches!(e, Entry::Message(m) if m.speaker == Speaker::User))
            .map_or(0, |i| i + 1);
        let calls: Vec<(&str, &serde_json::Value)> = plan.transcript[start..]
            .iter()
            .filter_map(|e| match e {
                Entry::Tool(c) if c.at >= dispatched => Some((c.tool.as_str(), &c.input)),
                _ => None,
            })
            .collect();
        if stop::going_in_circles(calls.iter().copied()) {
            let (tool, _) = calls[calls.len() - 1];
            stops.push((
                item.id.clone(),
                format!(
                    "The agent made the same `{tool}` call {} times in a row, so it was \
                     stopped.",
                    stop::SAME_CALLS
                ),
                StopKind::LoopDetected,
            ));
        }
    }
    drop(k);
    for (id, why, kind) in stops {
        let _ = apply(&id, Event::Stop { why, kind });
    }
}

/// Starts again each stuck stage that auto run is due to.
fn restart_stuck() {
    let (root, due) = {
        let Ok(k) = lock() else { return };
        let Some(now) = Timestamp::now() else { return };
        let due: Vec<(WorkItemId, CityId)> = k
            .items
            .iter()
            .filter(|i| stop::restart_due(i).is_some_and(|at| at <= now))
            .map(|i| (i.id.clone(), i.project.clone()))
            .collect();
        (std::path::PathBuf::from(&k.root), due)
    };
    for (id, project) in due {
        if on_auto_run(&root, &project) {
            // Refused is ordinary: the user got to it first.
            let _ = apply(&id, Event::AutoRestarted);
        }
    }
}

/// Records what an item is waiting behind, for the floor to show. Not an
/// event: nothing about the item's place on its line has changed.
pub fn note_waiting(id: &WorkItemId, waiting_on: Option<String>) {
    let Ok(mut k) = lock() else { return };
    let root = std::path::PathBuf::from(&k.root);
    if let Some(item) = k.items.iter_mut().find(|i| &i.id == id) {
        if item.waiting_on != waiting_on {
            item.waiting_since = match (&item.waiting_on, &waiting_on) {
                (_, None) => None,
                (None, Some(_)) => Some(now_ms()),
                (Some(_), Some(_)) => item.waiting_since,
            };
            item.waiting_on = waiting_on;
            let saved = item.clone();
            let _ = store::save(&root, &saved);
        }
    }
}

fn now_ms() -> i64 {
    Timestamp::now().map(|t| t.0).unwrap_or_default()
}

/// Records that a station started running `cmd` for an item. Not an event.
pub fn note_command_started(id: &WorkItemId, label: &str, cmd: &str) -> i64 {
    let started = now_ms();
    with_item(id, |item| {
        item.command_started(factory_core::CommandRun::new(label, cmd, started))
    });
    started
}

/// Records that the item's running command ended with `exit`.
pub fn note_command_finished(id: &WorkItemId, exit: Option<i32>) {
    with_item(id, |item| item.command_finished(now_ms(), exit));
}

fn with_item(id: &WorkItemId, change: impl FnOnce(&mut WorkItem)) {
    let Ok(mut k) = lock() else { return };
    let root = std::path::PathBuf::from(&k.root);
    if let Some(item) = k.items.iter_mut().find(|i| &i.id == id) {
        change(item);
        let saved = item.clone();
        let _ = store::save(&root, &saved);
    }
}

/// Records what an item's station is doing for it right now, for the floor
/// and the item page. Not an event, like [`note_waiting`].
pub fn note_doing(id: &WorkItemId, doing: Option<String>) {
    let Ok(mut k) = lock() else { return };
    let root = std::path::PathBuf::from(&k.root);
    if let Some(item) = k.items.iter_mut().find(|i| &i.id == id) {
        if item.doing != doing {
            item.doing = doing;
            let saved = item.clone();
            let _ = store::save(&root, &saved);
        }
    }
}

/// Whether the pool `kind` has a free slot, given how many of each are busy.
fn has_room(kind: SlotKind, agents: usize, general: usize) -> bool {
    room_within(
        kind,
        agents,
        general,
        most(SlotKind::Agent),
        most(SlotKind::General),
    )
}

/// Whether the pool `kind` has a free slot under the caps given.
fn room_within(
    kind: SlotKind,
    agents: usize,
    general: usize,
    most_agents: usize,
    most_general: usize,
) -> bool {
    match kind {
        SlotKind::Agent => agents < most_agents,
        SlotKind::General => general < most_general,
    }
}

fn claim(root: &str, id: &WorkItemId, kind: SlotKind) -> bool {
    let mut slots = in_flight();
    let key = (root.to_string(), id.clone());
    if slots.contains_key(&key) {
        return false;
    }
    slots.insert(key, kind);
    true
}

fn release(root: &str, id: &WorkItemId) {
    in_flight().remove(&(root.to_string(), id.clone()));
    engine().freed.notify_waiters();
}

/// Whether the factory at `root` is still the one open.
fn still_open(root: &str) -> bool {
    lock().is_ok_and(|k| k.root == root)
}

fn spawn(root: String, id: WorkItemId, effect: Effect, resumed: bool) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        release(&root, &id);
        return;
    };
    runtime.spawn(async move {
        // In a task of its own, so a panic in the effect still releases the
        // slot and the item is picked up again rather than held forever.
        let work = tokio::spawn({
            let id = id.clone();
            let effect = effect.clone();
            async move { perform(&id, effect, resumed).await }
        });
        let event = match work.await {
            Ok(Some(event)) => Some(event),
            Ok(None) => None,
            Err(_) => Some(Event::Stop {
                why: stop::INTERNAL_ERROR.into(),
                kind: StopKind::Fault,
            }),
        };
        release(&root, &id);
        // Another folder opened meanwhile: this answer is for an item that
        // is not on the floor any more, and its own file restarts it.
        if let Some(event) = event.filter(|_| still_open(&root)) {
            // Refused is ordinary here: the item was stopped or scrapped
            // while the effect ran, and its answer no longer applies. Work
            // that landed all the same is not refused for a stop.
            let _ = apply(&id, event);
        }
        nudge();
    });
}

/// Carries out one effect and says what happened. `None` means "nothing to
/// say yet" -- the item is left as it is and looked at again next tick.
async fn perform(id: &WorkItemId, effect: Effect, resumed: bool) -> Option<Event> {
    let item = item(id)?;
    match effect {
        Effect::StartRun { stage, attempt } => {
            if resumed {
                // Its turn may still be going, and this is asked every tick.
                if !item.run.as_ref().is_some_and(crate::turns::is_running) {
                    clear_leftover_lock(&item).await;
                }
                if let Some(event) = reported(&item, stage, attempt) {
                    return past_the_guards(&item, event).await;
                }
                if super::dependencies::turn_ended_to_wait(&item) {
                    return Some(Event::AwaitFix);
                }
                if item.run.as_ref().is_some_and(crate::turns::is_running) {
                    return None;
                }
            }
            if let Err(why) = super::runs::refuse_sealed_on_windows(&item) {
                return Some(Event::Stop {
                    why,
                    kind: StopKind::CannotSeal,
                });
            }
            if let Err(why) = super::leases::hold_ports(&item).await {
                return Some(collision(why));
            }
            if let Err(why) = super::runs::run_stage(id, stage, attempt).await {
                return Some(Event::Stop {
                    why,
                    kind: StopKind::Fault,
                });
            }
            let after = self::item(id)?;
            clear_leftover_lock(&after).await;
            let Some(event) = reported(&after, stage, attempt) else {
                if super::dependencies::turn_ended_to_wait(&after) {
                    return Some(Event::AwaitFix);
                }
                return Some(Event::NoReport {
                    why: why_silent(&after),
                });
            };
            past_the_guards(&after, event).await
        }
        Effect::Ship { .. } => {
            if let Some(event) = landed_already(&item) {
                return Some(event);
            }
            if let Err(why) = super::leases::hold_ports(&item).await {
                return Some(collision(why));
            }
            clear_leftover_lock(&item).await;
            let cut_off = resumed || stopped_here_before(&item);
            Some(super::ship::ship(&item, cut_off).await)
        }
        Effect::ConfirmRed { attempt, .. } => {
            let Some(cmd) = item.repro.clone() else {
                return Some(fault(format!("{id} has no repro to run.")));
            };
            let bench = match super::executors::Bench::for_item(&item) {
                Ok(b) => b,
                Err(why) => return Some(fault(why)),
            };
            if let Err(why) = super::leases::hold_ports(&item).await {
                return Some(collision(why));
            }
            let label = format!("reproduce-{attempt}");
            Some(
                match super::executors::confirm_red(&bench, &cmd, &label).await {
                    Ok(result) => Event::ReproChecked { result },
                    // Not a red repro: nothing ran that could have failed.
                    Err(why) => fault(format!("The repro was not run, so it shows nothing: {why}")),
                },
            )
        }
    }
}

/// Looks for an `index.lock` left in the item's worktree, removes it if it was
/// abandoned, and says on the item's trail which stage it was found at. The
/// landing would clear it too, but by then nobody can tell what left it.
async fn clear_leftover_lock(item: &WorkItem) {
    use native_ops::helper::Lock;
    let workspace = super::executors::Bench::for_item(item).map(|b| b.workspace);
    let Ok(Some(workspace)) = workspace else {
        return;
    };
    let age = |modified_ms: u64| {
        let now = Timestamp::now().map_or(0, |t| t.0);
        match (now - modified_ms as i64) / 60_000 {
            ..1 => "less than a minute old".to_string(),
            1 => "a minute old".to_string(),
            minutes @ ..120 => format!("{minutes} minutes old"),
            minutes => format!("{} hours old", minutes / 60),
        }
    };
    let what = match crate::worktree::clear_index_lock(&workspace).await {
        Ok(Lock::Removed { modified_ms }) => format!(
            "{}. Nothing was using it, so it was removed.",
            age(modified_ms)
        ),
        Ok(Lock::Written { modified_ms }) => format!(
            "{}. It was kept, because a commit may still be using it. Shipping needs it gone.",
            age(modified_ms)
        ),
        // One in use is ordinary, and one that cannot be read is dealt with
        // where it is in the way.
        Ok(Lock::Absent | Lock::Open) | Err(_) => return,
    };
    let found = match item.stage_kind() {
        Some(StageKind::Ship) => "Ship started and found".to_string(),
        Some(kind) => format!("{} ended with", kind.label()),
        None => "The factory found".to_string(),
    };
    let _ = amend(&item.id, |i| {
        let mut next = i.clone();
        let note = format!("{found} git's index.lock left in the worktree, {what}");
        next.log(Timestamp::now(), TrailKind::Note, note);
        Some(next)
    });
}

fn fault(why: String) -> Event {
    Event::Stop {
        why,
        kind: StopKind::Fault,
    }
}

fn collision(why: String) -> Event {
    Event::Stop {
        why: format!(
            "{why} Another item, or something outside the factory, is using it. Give this \
             work a network of its own, or try again once it is free."
        ),
        kind: StopKind::ResourceCollision,
    }
}

/// `report`, once the guards have read a builder's change: one that weakens the
/// tests stops here, and its risk is scored for QC. Also for a report found
/// after a restart, which may have come before the guards were done.
async fn past_the_guards(item: &WorkItem, report: Event) -> Option<Event> {
    if !item.stage_kind().is_some_and(|k| k.builds()) {
        return Some(report);
    }
    let bench = match super::executors::Bench::for_item(item) {
        Ok(b) => b,
        Err(why) => return Some(fault(why)),
    };
    match guard(item, &bench).await {
        Ok(true) => Some(report),
        Ok(false) => None,
        Err(why) => Some(fault(format!(
            "The change could not be read, so its guards did not run: {why}"
        ))),
    }
}

/// Runs the guards over the item's change and tells the machine what they
/// found. `false` when that stopped the item, so its report should not be taken.
/// `Err` when they could not look, which must not pass for finding nothing.
async fn guard(item: &WorkItem, bench: &super::executors::Bench) -> Result<bool, String> {
    let Some(workspace) = &bench.workspace else {
        return Ok(true);
    };
    let Some(diff) = crate::review::unified(workspace).await? else {
        return Ok(true);
    };
    let findings = factory_core::guards::inspect(&diff);
    // The project's charter can name more sensitive paths than the defaults.
    let charter = match project_root(&item.project) {
        Some(root) => crate::disk::read_optional(root.join(factory_core::charter::CHARTER_FILE))
            .map_err(|e| format!("the project's charter: {e}"))?,
        None => None,
    };
    let assessed = factory_core::risk::assess(&findings.signals(factory_core::risk::RiskSignals {
        size: item.size,
        sensitive: factory_core::charter::sensitive(charter.as_deref()),
        ..Default::default()
    }));
    let root = lock().map_err(|e| e.to_string())?.root.clone();
    let event = Event::Guarded {
        trips: findings.trips.iter().map(|t| t.describe()).collect(),
        weakened: findings.weakened(),
        auto_run: on_auto_run(std::path::Path::new(&root), &item.project),
        risk: assessed.risk,
        reasons: assessed.reasons,
    };
    Ok(match apply(&item.id, event) {
        Ok(next) => !matches!(next.state, ItemState::Stopped { .. }),
        // Stopped or scrapped meanwhile: no checks either way.
        Err(_) => false,
    })
}

/// The report the run filed for this attempt, as an event.
fn reported(item: &WorkItem, stage: usize, attempt: u32) -> Option<Event> {
    item.report
        .as_ref()
        .filter(|r| r.stage == stage && r.attempt == attempt)
        .map(|r| Event::Reported(r.clone()))
}

fn why_silent(item: &WorkItem) -> String {
    let plan = item
        .run
        .as_ref()
        .and_then(|r| lock().ok()?.plan(r).cloned());
    match plan {
        Some(p) if p.status == PlanStatus::Failed && !p.summary.is_empty() => p.summary,
        _ => stop::ENDED_WITHOUT_REPORTING.into(),
    }
}

/// Whether an earlier try at the stage `item` is at was stopped. That Ship may
/// have rebased the work and not compiled it.
fn stopped_here_before(item: &WorkItem) -> bool {
    item.trail
        .iter()
        .any(|t| t.kind == TrailKind::Stopped && item.station_of(t) == item.stage_kind())
}

/// The landing of work an earlier Ship landed before the item heard, because
/// a restart or a stop came in between.
fn landed_already(item: &WorkItem) -> Option<Event> {
    let k = lock().ok()?;
    let plan = k.plan(item.run.as_ref()?)?;
    match &plan.outcome {
        Some(factory_core::Outcome::Merged { commit, into }) => Some(Event::Shipped {
            commit: commit.clone(),
            into: into.clone(),
        }),
        // On its way through a pull request Ship opened, not one it fixes.
        Some(factory_core::Outcome::Pushed { commit, .. }) => Some(Event::Shipped {
            commit: commit.clone(),
            into: item.opened.as_ref()?.base.clone(),
        }),
        _ => None,
    }
}

/// Feeds one event to the machine for one item, and records the result.
///
/// The single funnel for item changes, as `api::update` is for plans: the
/// item is saved, the transition is appended to the event log, and the engine
/// is nudged, in one place.
pub fn apply(id: &WorkItemId, mut event: Event) -> Result<WorkItem, String> {
    let (before, next) = {
        let mut k = lock().map_err(|e| e.to_string())?;
        let root = std::path::PathBuf::from(&k.root);
        let index = k
            .items
            .iter()
            .position(|i| &i.id == id)
            .ok_or_else(|| format!("There is no {id} in this factory."))?;
        let before = k.items[index].clone();
        // Apply the same protection as direct intake when an order for a
        // stranger's text comes to another line, which may build where the
        // first only read.
        let to = match &mut event {
            Event::Verdict(factory_core::Verdict::Reroute { line, .. })
            | Event::ChangeLine { line } => Some(line),
            _ => None,
        };
        if let Some(line) = to {
            if before
                .from_request
                .as_ref()
                .and_then(|id| k.request(id))
                .is_some_and(|r| r.trust == factory_core::Trust::Untrusted)
            {
                line.isolation = factory_core::Isolation::Sealed;
            }
        }
        let mut next = flow::advance(&before, event.clone(), Timestamp::now()).map_err(|r| r.0)?;
        let mut steps = vec![(before.stage, event, next.clone())];
        // An event that brings an item to a gate, not one it takes while there.
        // Auto run passes it in the same step, so it is never saved, or
        // shown, as waiting on the user.
        let arrived = before.stage != next.stage || before.state != next.state;
        while arrived && auto_run_now(&root, &next) {
            let stage = next.stage;
            next = flow::advance(&next, Event::AutoApproved, Timestamp::now()).map_err(|r| r.0)?;
            steps.push((stage, Event::AutoApproved, next.clone()));
        }
        // What is still at a gate waits for the user, who expects auto run to
        // have passed it.
        if matches!(next.state, ItemState::Waiting(_)) && on_auto_run(&root, &next.project) {
            flow::explain_auto_run_hold(&mut next);
            if let Some((_, _, after)) = steps.last_mut() {
                *after = next.clone();
            }
        }
        k.items[index] = next.clone();
        if let Err(e) = store::save(&root, &next) {
            leptos::logging::warn!("could not save {id}: {e}");
        }
        for (stage, event, after) in steps {
            let _ = store::append_event(
                &root,
                &store::EventRecord {
                    at: Timestamp::now(),
                    item: id.clone(),
                    line: after.line.id.clone(),
                    stage,
                    event,
                    state: after.state,
                    to_stage: after.stage,
                },
            );
        }
        // A discussion reads the run's worktree, which a verdict may merge,
        // set aside or hand back to the line: once the item leaves QC, any
        // discussion about it is halted and closed.
        if matches!(before.state, ItemState::Waiting(_))
            && !matches!(next.state, ItemState::Waiting(_))
        {
            close_discussions(&mut k, id);
        }
        (before, next)
    };

    // A run whose item is over without landing has nothing left to do: its
    // work is set aside as a patch, the way an archived plan's is.
    let ended = !before.state.is_settled() && next.state.is_settled();
    if ended && !matches!(next.state, ItemState::Shipped { .. }) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let item = next.clone();
            runtime.spawn(async move { super::runs::retire(&item).await });
        }
    }

    if matches!(next.state, ItemState::Shipped { .. }) {
        if let Some(root) = project_root(&next.project) {
            crate::self_update::landed(&root);
        }
    }

    // A stopped item's turn is told to stop too, so a run the user halted
    // does not go on working.
    if matches!(next.state, ItemState::Stopped { .. }) {
        if let Some(run) = &next.run {
            crate::turns::halt(run);
        }
    }

    if !matches!(before.state, ItemState::Stopped { .. }) {
        if let Err(e) = super::intake::investigate(&next) {
            leptos::logging::warn!("{id} stopped, but no investigation was filed: {e}");
        }
    }

    // Nothing to hold any more: a stopped item or one at a gate waits on a
    // person, a blocked one on other work, and one that settled is done.
    if !matches!(next.state, ItemState::Queued | ItemState::Running) || next.is_blocked() {
        let_go(&next);
    }

    nudge();
    Ok(next)
}

/// Whether auto run passes the gate `item` is at. The project is asked about
/// now as well as when the item was created, so turning auto run off holds
/// the item at its next gate. A setting that cannot be read means no.
fn auto_run_now(root: &std::path::Path, item: &WorkItem) -> bool {
    flow::auto_approvable(item) && on_auto_run(root, &item.project)
}

/// Whether the user has `project` on auto run now.
pub(super) fn on_auto_run(root: &std::path::Path, project: &CityId) -> bool {
    match crate::profile::auto_run_projects(root) {
        Ok(on) => on.contains(project),
        Err(e) => {
            leptos::logging::warn!("auto run is off: {e}");
            false
        }
    }
}

/// Gives up everything `item` holds. The servers it started go with its ports.
/// Takes the factory's lock on Windows, so never call it holding that.
pub(super) fn let_go(item: &WorkItem) {
    let holder = super::leases::holder(&item.id);
    let held_ports = super::leases::rows()
        .iter()
        .any(|r| r.resource.starts_with("tcp:") && r.holders.iter().any(|h| h.holder == holder));
    if let Some(run) = &item.run {
        if item.project.is_windows() {
            // Not his own terminal: only what the run started.
            crate::tools::stop_on_windows(run);
        } else if held_ports {
            crate::terminal::shutdown(run);
        }
    }
    super::leases::release_all(&holder);
}

/// Changes an item outside the state machine's events: the watch on shipped
/// work closing or catching an escape, or its line snapshot being lowered.
/// `change` returns `None` to leave it as it is. Saved, and returned.
pub fn amend(
    id: &WorkItemId,
    change: impl FnOnce(&WorkItem) -> Option<WorkItem>,
) -> Result<Option<WorkItem>, String> {
    let mut k = lock().map_err(|e| e.to_string())?;
    let root = std::path::PathBuf::from(&k.root);
    let index = k
        .items
        .iter()
        .position(|i| &i.id == id)
        .ok_or_else(|| format!("There is no {id} in this factory."))?;
    let Some(next) = change(&k.items[index]) else {
        return Ok(None);
    };
    store::save(&root, &next).map_err(|e| format!("Could not record {id}: {e}"))?;
    k.items[index] = next.clone();
    Ok(Some(next))
}

/// Moves an item in the queue. Every item whose place changes is saved.
pub fn reorder(id: &WorkItemId, motion: factory_core::queue::Move) -> Result<(), String> {
    let mut k = lock().map_err(|e| e.to_string())?;
    if !k.items.iter().any(|i| &i.id == id) {
        return Err(format!("There is no {id} in this factory."));
    }
    let root = std::path::PathBuf::from(&k.root);
    for (moved, priority) in factory_core::queue::reorder(&k.items, id, motion) {
        if let Some(item) = k.items.iter_mut().find(|i| i.id == moved) {
            item.priority = priority;
            store::save(&root, item).map_err(|e| format!("Could not record {moved}: {e}"))?;
        }
    }
    drop(k);
    nudge();
    Ok(())
}

/// Opens a new item on `line` for `project`. The line is snapshotted: an item
/// finishes on the line it started on, whatever is edited meanwhile.
#[cfg(test)]
pub fn create(
    project: &CityId,
    request: &str,
    line: factory_core::Pipeline,
) -> Result<WorkItem, String> {
    create_with(project, request, line, |_| {})
}

/// [`create`], with `shape` setting what the order carries beyond its text
/// -- its risk, its size, where it came from -- before it enters the line, so
/// the line's first decision already sees them.
pub fn create_with(
    project: &CityId,
    request: &str,
    line: factory_core::Pipeline,
    shape: impl FnOnce(&mut WorkItem),
) -> Result<WorkItem, String> {
    let mut k = lock().map_err(|e| e.to_string())?;
    let item = create_locked(&mut k, project, request, line, shape)?;
    nudge();
    Ok(item)
}

/// Opens a new item that starts only once everything in `after` has finished.
pub fn create_after(
    project: &CityId,
    request: &str,
    line: factory_core::Pipeline,
    after: &[String],
) -> Result<WorkItem, String> {
    let mut k = lock().map_err(|e| e.to_string())?;
    let deps = factory_core::dependency::choose("", &[], after, &k.items, &k.requests)?;
    let item = create_locked(&mut k, project, request, line, |i| i.depends_on = deps)?;
    nudge();
    Ok(item)
}

/// Intake holds the same lock from checking a request to recording its order.
pub(super) fn create_locked(
    k: &mut factory_core::Kingdom,
    project: &CityId,
    request: &str,
    line: factory_core::Pipeline,
    shape: impl FnOnce(&mut WorkItem),
) -> Result<WorkItem, String> {
    let request = request.trim();
    if request.is_empty() {
        return Err("A request cannot be empty.".into());
    }
    if k.city(project).is_none() {
        return Err("No such project in this factory.".into());
    }
    let root = std::path::PathBuf::from(&k.root);
    let number = store::next_number(&k.items);
    let at = Timestamp::now();
    let mut item = WorkItem::new(
        WorkItemId::new(format!("{}{number}", WorkItemId::PREFIX)),
        project.clone(),
        request,
        line,
        at,
    );
    item.project_isolation = crate::profile::project_isolations(&root)?
        .get(project)
        .copied();
    item.line.isolation = item.line.isolation.for_project(item.project_isolation);
    item.auto_run = on_auto_run(&root, project);
    shape(&mut item);
    flow::enter(&mut item, 0, at);
    store::save(&root, &item).map_err(|e| format!("Could not record the order: {e}"))?;
    k.items.push(item.clone());
    Ok(item)
}

/// Records an item that is already settled by `event` -- a pull request the
/// user reviewed on GitHub before the factory saw it -- in one step, so the
/// engine never sees it queued and never starts work on it.
pub fn record_settled(
    project: &CityId,
    request: &str,
    line: factory_core::Pipeline,
    shape: impl FnOnce(&mut WorkItem),
    event: Event,
) -> Result<WorkItem, String> {
    let mut k = lock().map_err(|e| e.to_string())?;
    if k.city(project).is_none() {
        return Err("No such project in this factory.".into());
    }
    let root = std::path::PathBuf::from(&k.root);
    let at = Timestamp::now();
    let mut item = WorkItem::new(
        WorkItemId::new(format!(
            "{}{}",
            WorkItemId::PREFIX,
            store::next_number(&k.items)
        )),
        project.clone(),
        request,
        line,
        at,
    );
    shape(&mut item);
    flow::enter(&mut item, 0, at);
    let item = flow::advance(&item, event, at).map_err(|r| r.0)?;
    store::save(&root, &item).map_err(|e| format!("Could not record the order: {e}"))?;
    k.items.push(item.clone());
    Ok(item)
}

/// Keeps a report from a run's `report_stage` call against its item, if it
/// is the report the item is waiting for. Called from the tool, outside any
/// lock; the engine turns it into an event once the turn has ended.
pub fn accept_report(
    run: &PlanId,
    report: crate::tools::report_stage::Report,
) -> Result<(), String> {
    // Read before the lock is taken: on Windows this may wait for the helper.
    let draft = crate::api::workspace_dir(run)
        .map(|dir| crate::disk::read_optional(dir.join(crate::tools::propose_plan::DRAFT)));
    let mut k = lock().map_err(|e| e.to_string())?;
    let root = std::path::PathBuf::from(&k.root);
    let Some(id) = k.plan(run).and_then(|p| p.managed_by.clone()) else {
        return Err(
            "This work is not on a factory line, so there is no stage to report. Answer in \
             your reply instead."
                .into(),
        );
    };
    let findings_missing = k
        .plan(run)
        .is_some_and(|p| p.is_review() && p.pr_review.is_none());
    let item = k
        .items
        .iter_mut()
        .find(|i| i.id == id)
        .ok_or_else(|| format!("{id} is no longer in the factory."))?;
    let Some(Effect::StartRun { stage, attempt }) = item.pending_effect.clone() else {
        return Err(format!(
            "{id} is not waiting on a stage report right now ({}).",
            item.state.label().to_lowercase()
        ));
    };
    if report.attempt != attempt {
        return Err(format!(
            "That report is for attempt {}, but this is attempt {attempt}. Report again \
             with attempt {attempt}.",
            report.attempt
        ));
    }
    if item
        .report
        .as_ref()
        .is_some_and(|r| r.stage == stage && r.attempt == attempt)
    {
        // The first report stands; saying it again is harmless, and refusing
        // would only keep the turn going.
        return Ok(());
    }
    if let Some(reason) = &report.drop_repro {
        item.check_drop_repro(report.status, reason)?;
    }
    // A pull request's review is judged at QC from its findings; without them
    // the user would be handed nothing to act on.
    if item.line.stages.get(stage).map(|s| s.kind) == Some(StageKind::Review)
        && matches!(report.status, factory_core::ReportStatus::Done)
        && findings_missing
    {
        return Err(
            "This review has no findings filed yet. Call `submit_review` with your findings \
             first, then report the stage done."
                .into(),
        );
    }
    if item.line.stages.get(stage).map(|s| s.kind) == Some(StageKind::Spec)
        && matches!(report.status, factory_core::ReportStatus::Done)
    {
        if let Some(feedback) = &item.feedback {
            feedback.check(&report.feedback).map_err(|why| {
                format!(
                    "This is feedback on the user's own pull request. Pass `feedback` with \
                     an action for every open comment, then report again. {why}"
                )
            })?;
        }
    }
    if item.line.stages.get(stage).map(|s| s.kind) == Some(StageKind::Spec)
        && matches!(report.status, factory_core::ReportStatus::Done)
        && report.issue.is_none()
    {
        if let Some(from) = item.answerable() {
            return Err(format!(
                "This work is about GitHub {}. Pass `issue` with your recommendation (`fix` \
                 or `comment`), why, the comment to its author and whether to close it, then \
                 report again.",
                from.label()
            ));
        }
    }
    if item.line.stages.get(stage).map(|s| s.kind) == Some(StageKind::Spec)
        && item.line.investigates()
        && matches!(report.status, factory_core::ReportStatus::Done)
        && report.finding.is_none()
    {
        return Err(
            "This work investigates a stopped work order. Pass `finding` (`fix`, `outside` or \
             `none`), then report again."
                .into(),
        );
    }
    if item.line.stages.get(stage).map(|s| s.kind) == Some(StageKind::Spec) {
        let written = draft
            .transpose()
            .map_err(|e| format!("Your draft could not be read, so report again: {e}"))?
            .flatten()
            .filter(|t| !t.trim().is_empty());
        item.spec = written.or_else(|| Some(report.summary.clone()));
    }
    item.report = Some(StageReport {
        stage,
        attempt,
        status: report.status,
        summary: report.summary,
        evidence: report.evidence,
        repro: report.repro,
        drop_repro: report.drop_repro,
        fixes: report.fixes,
        issue: report.issue,
        finding: report.finding,
        feedback: report.feedback,
        screenshots: report.screenshots,
        station: None,
    });
    let saved = item.clone();
    store::save(&root, &saved).map_err(|e| format!("Could not keep the report: {e}"))?;
    Ok(())
}

/// "Post comment" on an issue's or advisory's decision: posts `comment` there
/// with the user's own `gh`, closes it if `close`, and finishes the item without
/// building anything. Only while it waits at the gate after Design with a
/// recommendation; the agent never posts.
pub async fn answer_issue(id: &WorkItemId, comment: &str, close: bool) -> Result<WorkItem, String> {
    let comment = comment.trim();
    if comment.is_empty() {
        return Err("Write the comment to post, or choose Fix.".into());
    }
    let item = item(id).ok_or_else(|| format!("{id} is no longer in the factory."))?;
    if !item.awaits_issue_decision() {
        return Err(format!("{id} is not waiting for a decision on its issue."));
    }
    let from = item
        .answerable()
        .ok_or("It is not about an issue or advisory.")?;
    let label = from.label();
    let advisory = item.advisory().map(|e| e.reference());
    let root = project_root(&item.project).ok_or_else(|| format!("{id}'s project is gone."))?;
    let _whole = crate::self_update::unbreakable().await;
    let url = match advisory {
        Some(ghsa) => crate::github::comment_advisory(&root, ghsa, comment).await?,
        None => crate::github::comment_issue(&root, from.number, comment).await?,
    };
    let note = if close {
        match advisory {
            Some(ghsa) => crate::github::close_advisory(&root, ghsa).await,
            None => crate::github::close_issue(&root, from.number).await,
        }
        .map_err(|e| format!("The comment is posted ({url}), but closing {label} failed: {e}"))?;
        format!("Commented on {label} and closed it: {url}")
    } else {
        format!("Commented on {label}: {url}")
    };
    apply(id, Event::Answered { note })
}

/// The user's edits to `id`'s feedback plan: every open comment still
/// answered, and only at a gate where he can see it.
pub fn edit_feedback(
    id: &WorkItemId,
    plan: Vec<factory_core::CommentPlan>,
) -> Result<WorkItem, String> {
    let mut refused = None;
    let saved = amend(id, |i| {
        let at_gate = matches!(i.state, ItemState::Waiting(_));
        let Some(feedback) = i.feedback.as_ref().filter(|_| at_gate) else {
            refused = Some(format!("{id} is not waiting with feedback to answer."));
            return None;
        };
        if let Err(why) = feedback.check(&plan) {
            refused = Some(why);
            return None;
        }
        let mut next = i.clone();
        if let Some(f) = next.feedback.as_mut() {
            f.plan = plan.clone();
        }
        Some(next)
    })?;
    match (saved, refused) {
        (Some(item), _) => Ok(item),
        (None, why) => Err(why.unwrap_or_else(|| format!("{id} could not be changed."))),
    }
}

/// Posts the answers to the feedback on `id`'s pull request with the user's
/// own `gh`. Returns what went out, in words for the trail.
async fn post_feedback(item: &WorkItem) -> Result<String, String> {
    let feedback = item
        .feedback
        .as_ref()
        .ok_or("There is no feedback to answer.")?;
    let number = item
        .pull_request_number()
        .ok_or("It is not about a pull request.")?;
    let root =
        project_root(&item.project).ok_or_else(|| format!("{}'s project is gone.", item.id))?;
    let _whole = crate::self_update::unbreakable().await;
    let posts = crate::github::feedback_posts(feedback);
    let id = item.id.clone();
    let sent = crate::github::post_feedback(&root, number, &posts, |key| {
        // Recorded as each lands: a retry after GitHub refuses one later
        // must not post this one twice.
        let _ = amend(&id, |i| {
            let mut next = i.clone();
            next.feedback.as_mut()?.posted.push(key.clone());
            Some(next)
        });
    })
    .await?;
    Ok(format!(
        "Posted {sent} answer(s) to the feedback on #{number}."
    ))
}

/// The gate after Design, on feedback that needs no code: the replies go
/// out as the user edited them and the order is done. Refused when any
/// answer is a fix -- that one is approved and built.
pub async fn answer_feedback(
    id: &WorkItemId,
    plan: Vec<factory_core::CommentPlan>,
) -> Result<WorkItem, String> {
    let item = edit_feedback(id, plan)?;
    if !item.awaits_feedback_decision() {
        return Err(format!(
            "{id} is not waiting for a decision on its feedback."
        ));
    }
    if item.feedback.as_ref().is_some_and(|f| f.needs_build()) {
        return Err("Some answers are fixes to the code; approve it to have them built.".into());
    }
    let note = post_feedback(&item).await?;
    apply(id, Event::Answered { note })
}

/// Ship's last step for feedback whose fixes have been pushed: the answers
/// go out. Ship never approves or merges the user's own pull request.
pub(crate) async fn post_feedback_at_ship(item: &WorkItem) -> Result<String, String> {
    post_feedback(item).await
}

/// Records which run an item's stages happen in.
pub fn set_run(id: &WorkItemId, run: &PlanId) -> Result<(), String> {
    let mut k = lock().map_err(|e| e.to_string())?;
    let root = std::path::PathBuf::from(&k.root);
    let item = k
        .items
        .iter_mut()
        .find(|i| &i.id == id)
        .ok_or_else(|| format!("{id} is gone."))?;
    item.run = Some(run.clone());
    let saved = item.clone();
    store::save(&root, &saved).map_err(|e| e.to_string())
}

/// Rolls a run's model usage up into its item's cost.
pub fn note_usage(run: &PlanId, model: &str, tokens_in: u64, tokens_out: u64) {
    let Ok(mut k) = lock() else { return };
    let root = std::path::PathBuf::from(&k.root);
    let Some(id) = k.managing_item(run) else {
        return;
    };
    if let Some(item) = k.items.iter_mut().find(|i| i.id == id) {
        item.note_usage(model, tokens_in, tokens_out);
        let saved = item.clone();
        let _ = store::save(&root, &saved);
    }
}

/// Halts and closes every live discussion about `item`.
pub(crate) fn close_discussions(k: &mut factory_core::Kingdom, item: &WorkItemId) {
    let open: Vec<_> = k
        .plans
        .iter()
        .filter(|p| p.discusses.as_ref() == Some(item) && p.is_live())
        .map(|p| p.id.clone())
        .collect();
    for plan in open {
        close_discussion(k, &plan);
    }
}

/// Halts and files one discussion, leaving the item's others open.
pub(crate) fn close_discussion(k: &mut factory_core::Kingdom, plan: &PlanId) {
    crate::turns::halt(plan);
    crate::api::update(k, plan, |p| {
        p.status = PlanStatus::Archived;
        p.working_on = None;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A change nobody could read has not been found harmless.
    #[tokio::test]
    async fn guards_do_not_pass_a_change_they_could_not_read() {
        const NAME: &str =
            "factory::engine::tests::guards_do_not_pass_a_change_they_could_not_read";
        if !crate::windows::tests::without_helper(NAME) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        crate::windows::register(dir.path(), r"C:\\test-guards");
        let id = WorkItemId::new("WO-guards");
        let line = factory_core::Pipeline::bug_fix();
        let item = WorkItem::new(id.clone(), CityId::new("c1"), "x", line, None);
        let bench = super::super::executors::Bench {
            item: id,
            dir: dir.path().into(),
            workspace: Some(factory_core::Workspace::in_place(
                dir.path().to_str().unwrap(),
            )),
            evidence: dir.path().into(),
            run: None,
            isolation: factory_core::Isolation::Shared,
            city_root: dir.path().into(),
        };
        let why = guard(&item, &bench).await.unwrap_err();
        assert!(why.contains("could not start a Windows program"), "{why}");
    }

    /// A repro that was never started has not shown the bug.
    #[tokio::test]
    async fn a_repro_that_could_not_start_stops_the_item_and_is_not_red() {
        const NAME: &str =
            "factory::engine::tests::a_repro_that_could_not_start_stops_the_item_and_is_not_red";
        if !crate::windows::tests::without_helper(NAME) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        crate::windows::register(dir.path(), r"C:\test-repro");
        let id = WorkItemId::new("WO-repro");
        let mut city = crate::scan::inspect(dir.path(), "x");
        city.id = CityId::new("c1");
        let line = factory_core::Pipeline::bug_fix();
        let mut item = WorkItem::new(id.clone(), city.id.clone(), "x", line, None);
        item.repro = Some("cargo test".into());
        {
            let mut k = lock().unwrap();
            k.root = dir.path().to_string_lossy().into_owned();
            k.cities.push(city);
            k.items.push(item);
        }
        let effect = Effect::ConfirmRed {
            stage: 3,
            attempt: 1,
        };
        let Some(Event::Stop { why, kind }) = perform(&id, effect, false).await else {
            panic!("it must stop");
        };
        assert_eq!(kind, StopKind::Fault);
        assert!(why.contains("could not start a Windows program"), "{why}");
    }

    /// A browser test or helper agent is a subagent of the item's run; what it
    /// spends is the item's cost, and its model must show up in the item's spend.
    #[test]
    fn a_subagents_usage_is_charged_to_the_item_its_parent_runs() {
        use factory_core::pipeline::Pipeline;
        use factory_core::work::{WorkItem, WorkItemId};
        use factory_core::{CityId, Isolation, ModelChoice, Plan, PlanId, Workspace};

        let dir = tempfile::tempdir().unwrap();
        let item_id = WorkItemId::numbered(9001);
        let mut run = Plan::opened(
            PlanId::new("plan-wo-run"),
            CityId::new("c1"),
            "Fix it",
            &ModelChoice::new("mock", None),
            Workspace::in_place(dir.path().to_string_lossy()),
            Isolation::Shared,
        );
        run.managed_by = Some(item_id.clone());
        let tester = Plan::spawned(PlanId::new("plan-wo-tester"), &run, "call-1", "Click save");
        let item = WorkItem::new(
            item_id.clone(),
            CityId::new("c1"),
            "Fix it",
            Pipeline::bug_fix(),
            None,
        );
        {
            let mut k = lock().unwrap();
            k.root = dir.path().to_string_lossy().into_owned();
            k.plans.push(run.clone());
            k.plans.push(tester.clone());
            k.items.push(item);
        }

        note_usage(&run.id, "build-model", 100, 10);
        note_usage(&tester.id, "browser-model", 40, 4);

        let k = lock().unwrap();
        let item = k.items.iter().find(|i| i.id == item_id).unwrap();
        assert_eq!(item.cost.tokens(), 154, "the helper's tokens count too");
        assert!(
            item.spend.iter().any(|e| e.model == "browser-model"),
            "the browser model is in the item's spend: {:?}",
            item.spend
        );
    }

    #[test]
    fn a_full_pool_leaves_the_other_open() {
        let (a, g) = (DEFAULT_AGENTS, DEFAULT_GENERAL);
        assert!(!room_within(SlotKind::Agent, a, 0, a, g));
        assert!(room_within(SlotKind::General, a, 0, a, g));
        assert!(room_within(SlotKind::Agent, 0, g, a, g));
        assert!(!room_within(SlotKind::General, 0, g, a, g));
        assert_eq!((DEFAULT_AGENTS, DEFAULT_GENERAL), (4, 10));
    }

    #[test]
    fn a_changed_cap_is_respected_and_clamped() {
        assert!(!room_within(SlotKind::Agent, 2, 0, 2, 10));
        assert!(room_within(SlotKind::Agent, 2, 0, 6, 10));
        assert_eq!(clamp_cap(SlotKind::Agent, 0), 1);
        assert_eq!(clamp_cap(SlotKind::Agent, 500), 32);
        assert_eq!(clamp_cap(SlotKind::General, 500), 64);
        assert_eq!(initial(SlotKind::Agent, None), 4);
        assert_eq!(initial(SlotKind::General, None), 10);
        assert_eq!(initial(SlotKind::Agent, Some(7)), 7);
        assert_eq!(initial(SlotKind::Agent, Some(0)), 1);
    }

    #[test]
    fn a_run_moves_between_pools_with_what_it_waits_on() {
        let key = |n| ("/r".to_string(), WorkItemId::numbered(n));
        let mut held = HashMap::new();
        held.insert(key(1), SlotKind::Agent);
        held.insert(key(2), SlotKind::Agent);
        // Into a tool call: a general slot, freeing the agent one.
        assert!(try_shift(&mut held, &key(1), SlotKind::General, 10));
        assert_eq!(held[&key(1)], SlotKind::General);
        // Back to the model with the agent pool full (cap 1, WO-2 holds it).
        assert!(!try_shift(&mut held, &key(1), SlotKind::Agent, 1));
        assert_eq!(held[&key(1)], SlotKind::General);
        held.remove(&key(2));
        assert!(try_shift(&mut held, &key(1), SlotKind::Agent, 1));
        // An item holding no slot is left alone.
        assert!(try_shift(&mut held, &key(3), SlotKind::General, 0));
        assert!(!held.contains_key(&key(3)));
    }
}
