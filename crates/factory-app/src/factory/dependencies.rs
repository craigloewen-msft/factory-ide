//! Work orders that wait for other work to finish.
//!
//! The rules are pure and in `factory_core::dependency`. This keeps every
//! item's record of what it waits for up to date ([`tick`]), takes the user's
//! choice ([`set`]) and an agent's ([`await_fix`]), and tries a stopped item
//! again once what stopped it is fixed ([`retry_fixed`]).

use super::{engine, intake, store};
use crate::api::lock;
use factory_core::dependency::{self, Standing};
use factory_core::flow::Event;
use factory_core::{
    Dependency, DependencyEnd, Effect, PlanId, RequestId, RequestState, StopKind, Timestamp,
    TrailKind, WorkItem, WorkItemId,
};
use std::path::PathBuf;

/// One pass, before anything is dispatched: ends the waits that are over, and
/// stops the items whose wait can never be.
pub fn tick() {
    let mut lost: Vec<(WorkItemId, Vec<(usize, String)>)> = Vec::new();
    {
        let Ok(mut k) = lock() else { return };
        let root = PathBuf::from(&k.root);
        let since = intake::running_since();
        for n in 0..k.items.len() {
            let item = &k.items[n];
            if item.state.is_settled() || item.depends_on.is_empty() {
                continue;
            }
            let (next, gone) =
                dependency::settle(item, &k.items, &k.requests, since, Timestamp::now());
            if !gone.is_empty() {
                lost.push((item.id.clone(), gone));
            }
            if let Some(next) = next {
                if let Err(e) = store::save(&root, &next) {
                    leptos::logging::warn!("could not save {}: {e}", next.id);
                }
                k.items[n] = next;
            }
        }
    }
    for (id, gone) in lost {
        let why: Vec<&str> = gone.iter().map(|(_, why)| why.as_str()).collect();
        let stop = Event::Stop {
            why: format!(
                "It was waiting for work that will not finish. {}",
                why.join(" ")
            ),
            kind: StopKind::DependencyLost,
        };
        if engine::apply(&id, stop).is_err() {
            continue;
        }
        // Ended after the stop, so a crash in between stops it again rather
        // than letting it go on unasked.
        let _ = engine::amend(&id, |i| {
            let mut next = i.clone();
            for (n, why) in gone {
                if let Some(d) = next.depends_on.get_mut(n).filter(|d| d.is_open()) {
                    d.ended = Some(DependencyEnd::Lost { why });
                }
            }
            Some(next)
        });
    }
}

/// Tries each stopped item again, once, when the investigation of its stop has
/// shipped a fix -- and, when the fix is to the factory, once it is running.
pub fn retry_fixed() {
    let stuck: Vec<(WorkItemId, bool)> = {
        let Ok(k) = lock() else { return };
        k.items
            .iter()
            .filter_map(|i| {
                let elsewhere = dependency::investigation(i, &k.requests)?.project != i.project;
                Some((i.id.clone(), elsewhere))
            })
            .collect()
    };
    for (id, elsewhere) in stuck {
        // Filed on another project, the fix is to the factory. So is every fix
        // to the factory's own project, and this server is what tries again.
        let needs_restart =
            elsewhere || engine::item(&id).is_some_and(|i| intake::is_the_factory(&i.project));
        let fix = {
            let Ok(k) = lock() else { return };
            k.item(&id).and_then(|i| {
                let since = intake::running_since();
                dependency::fix_for_stop(i, &k.items, &k.requests, needs_restart, since)
            })
        };
        if let Some(fix) = fix {
            if needs_restart {
                leave_sealed_namespace(&id);
            }
            if let Err(e) = engine::apply(&id, Event::Fixed { fix }) {
                leptos::logging::warn!("{id} was not tried again: {e}");
            }
        }
    }
}

/// Ends the namespace of a stopped item's sealed run, so its next stage gets a
/// new one. An update keeps namespaces, and one made before the fix still has
/// only the folders the old server gave it.
fn leave_sealed_namespace(id: &WorkItemId) {
    let run = engine::item(id)
        .and_then(|i| i.run)
        .and_then(|run| crate::api::snapshot(&run))
        .filter(|p| p.isolation.is_sealed() && !crate::turns::is_running(&p.id));
    if let Some(run) = run {
        crate::terminal::shutdown(&run.id);
        crate::namespaces::shutdown(&run.id);
    }
}

/// The user picks what `id` -- a work item or a request -- waits for from now
/// on. An empty list lets it go on.
pub fn set(id: &str, wanted: &[String]) -> Result<(), String> {
    if !WorkItemId::looks_like(id) {
        return intake::set_dependencies(&RequestId::new(id), wanted);
    }
    let changed = {
        let mut k = lock().map_err(|e| e.to_string())?;
        let index = k
            .items
            .iter()
            .position(|i| i.id.as_str() == id)
            .ok_or_else(|| format!("There is no {id} in this factory."))?;
        let item = &k.items[index];
        if item.state.is_settled() {
            return Err(format!("{id} is finished already."));
        }
        let mut next = item.clone();
        next.depends_on = dependency::choose(id, &item.depends_on, wanted, &k.items, &k.requests)?;
        if next == *item {
            return Ok(());
        }
        let at = Timestamp::now();
        next.log(
            at,
            TrailKind::Note,
            match wanted {
                [] => "You told it to wait for nothing else.".to_string(),
                ids => format!("You told it to wait for {}.", ids.join(", ")),
            },
        );
        dependency::mark(&mut next, at);
        store::save(&PathBuf::from(&k.root), &next)
            .map_err(|e| format!("Could not record {id}: {e}"))?;
        k.items[index] = next.clone();
        next
    };
    if changed.is_blocked() {
        engine::let_go(&changed);
    }
    engine::nudge();
    Ok(())
}

/// The agent on `run` cannot finish its stage without the fix it filed as
/// `request`: its item waits for that fix once the turn has ended. Refused,
/// with what to tell the agent, when there is nothing to wait for.
pub fn await_fix(run: &PlanId, request: &RequestId) -> Result<(), String> {
    let on_the_factory = intake::own_project_for(run).is_some_and(|p| intake::is_the_factory(&p));
    let mut k = lock().map_err(|e| e.to_string())?;
    let root = PathBuf::from(&k.root);
    let id = k
        .plan(run)
        .and_then(|p| p.managed_by.clone())
        .ok_or("This is not a work order, so it cannot wait.")?;
    let index = k
        .items
        .iter()
        .position(|i| i.id == id)
        .ok_or_else(|| format!("{id} is no longer in the factory."))?;
    let item = &k.items[index];
    if !matches!(item.pending_effect, Some(Effect::StartRun { .. })) {
        return Err(format!("{id} is not at a stage that can wait."));
    }
    let before = item
        .depends_on
        .iter()
        .position(|d| d.on == request.as_str());
    // A fix in the item's own project is merged into its branch once it ships;
    // one to the factory only helps when the server runs it. An item on the
    // factory's own project needs both.
    let elsewhere = k
        .request(request)
        .is_some_and(|r| r.project != item.project);
    let needs_restart = elsewhere || on_the_factory;
    let finished = |commit: &Option<String>| {
        let mut place = String::new();
        if needs_restart {
            place.push_str(", and the fix is running");
        }
        if let Some(c) = commit.as_ref().filter(|_| !elsewhere) {
            place.push_str(&format!(
                ". It landed as {c}: merge that commit into this branch"
            ));
        }
        format!(
            "{request} is finished already{place}. If the problem is still there after that, \
             file it again under a new title that says so."
        )
    };
    match before.map(|n| &item.depends_on[n].ended) {
        Some(Some(DependencyEnd::Met { commit, .. })) => return Err(finished(commit)),
        Some(Some(_)) => {
            return Err(format!(
                "This work order was told to go on without {request}."
            ))
        }
        Some(None) | None => {}
    }
    let mut dep = Dependency::on_fix(request.as_str(), needs_restart);
    match dependency::standing(&dep, &k.items, &k.requests, intake::running_since()) {
        Standing::Waiting(note) => dep.note = note,
        Standing::Met { commit, .. } => return Err(finished(&commit)),
        Standing::Lost(why) => return Err(why),
    }
    if dependency::leads_to(&dep.on, id.as_str(), &k.items, &k.requests) {
        return Err(format!("{request} is waiting for this work order."));
    }
    let mut next = item.clone();
    match before {
        // The user had it wait for this already; now it is the agent's wait.
        Some(n) => next.depends_on[n] = dep,
        None => next.depends_on.push(dep),
    }
    store::save(&root, &next).map_err(|e| format!("Could not record {id}: {e}"))?;
    k.items[index] = next;
    Ok(())
}

/// Whether the turn of the stage now running ended to wait for a fix it filed.
///
/// No stage starts while a wait is open and none ends under a running one, so
/// an agent's open wait can only be this turn's -- or one the user dropped
/// before the turn's end was read. A wait the user adds meanwhile is not one.
pub fn turn_ended_to_wait(item: &WorkItem) -> bool {
    item.depends_on.iter().any(|d| {
        d.by_agent
            && (d.is_open() || (d.ended == Some(DependencyEnd::Skipped) && d.told_at.is_none()))
    })
}

/// What a stage is told about waits that ended since an agent last worked on
/// the item. Empty when there is nothing to tell. Every attempt at that stage is
/// told, because one that never reports is dropped from what the next one sees.
pub fn brief(item: &WorkItem) -> String {
    let mut out = String::new();
    for d in item
        .depends_on
        .iter()
        .filter(|d| d.told_at.is_none_or(|s| s == item.stage))
    {
        let on = &d.on;
        let line = match &d.ended {
            None => continue,
            Some(DependencyEnd::Met { commit, .. }) if d.needs_restart || d.after_stop => {
                let why = if d.after_stop {
                    format!("This stage stopped on a problem that {on} looked into and fixed.")
                } else {
                    format!("You stopped to wait for the factory problem you filed as {on}.")
                };
                let running = if d.needs_restart {
                    " Its fix is now running."
                } else {
                    ""
                };
                let landed = match commit {
                    Some(c) if item.pull_request_number().is_none() => format!(
                        " The fix landed as {c}: if `git merge-base --is-ancestor {c} HEAD` \
                         fails, merge that commit into this branch first."
                    ),
                    _ => String::new(),
                };
                format!(
                    "{why}{running}{landed} Your work so far is in the workspace: carry on from \
                     it, and check that the problem is gone."
                )
            }
            Some(DependencyEnd::Met { item: met, commit }) => {
                let name = if on == met.as_str() {
                    on.clone()
                } else {
                    format!("{on} ({met})")
                };
                let (waited, resume) = if d.by_agent {
                    (
                        format!("You stopped to wait for the problem you filed as {name}"),
                        " Your work so far is in the workspace: carry on from it, and check \
                         that the problem is gone.",
                    )
                } else {
                    (format!("This waited for {name}"), "")
                };
                let landed = match commit {
                    None => ", which has finished.".to_string(),
                    Some(c) if item.pull_request_number().is_some() => {
                        format!(", which landed as {c}.")
                    }
                    Some(c) => format!(
                        ", which landed as {c}. Build on it: if \
                         `git merge-base --is-ancestor {c} HEAD` fails, merge that commit into \
                         this branch first."
                    ),
                };
                format!("{waited}{landed}{resume}")
            }
            Some(DependencyEnd::Skipped) => format!(
                "The user chose to go on without {on}. Work around it, and say in your report \
                 what you could not do."
            ),
            Some(DependencyEnd::Lost { why }) => format!(
                "This waited for {on}, which will not be done ({why}). The user chose to go on \
                 without it."
            ),
        };
        out.push_str("\n\n");
        out.push_str(&line);
    }
    out
}

/// Records that the stage starting now has been told what [`brief`] says.
pub fn told(id: &WorkItemId) {
    let _ = engine::amend(id, |i| {
        let mut next = i.clone();
        for d in next.depends_on.iter_mut().filter(|d| !d.is_open()) {
            d.told_at = d.told_at.or(Some(i.stage));
        }
        (next != *i).then_some(next)
    });
}

/// Whether what a request waits for may still be changed.
pub(super) fn still_changeable(state: &RequestState) -> bool {
    state.is_open() || matches!(state, RequestState::Duplicate { .. })
}
