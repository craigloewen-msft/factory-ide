//! One work order waiting for another to finish before it goes on.
//!
//! A [`Dependency`] names a work item or a request, because what is waited for
//! may still be in intake. [`standing`] says how it stands now, following a
//! request to the item it became, a repeat to what it repeats, and an item
//! restarted from intake to its request. The engine asks on every pass and
//! records the answer on the item, so the browser only reads it.

use crate::intake::{Request, RequestState};
use crate::work::{ItemState, TrailKind, WorkItem, WorkItemId};
use crate::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// The reason recorded when restarting a request scraps the item it became.
pub const RESTARTED: &str = "Restarted from intake";

/// Something to wait for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dependency {
    /// `WO-12` or `RQ-3`.
    pub on: String,
    /// A fix to the factory itself: it counts once the server has restarted
    /// since it shipped, because until then it is not what is running.
    #[serde(default)]
    pub needs_restart: bool,
    /// An agent filed it and ended its turn to wait for it. The user's own
    /// choices are not.
    #[serde(default)]
    pub by_agent: bool,
    /// Never waited for as such: the item had stopped, and this fixed the cause.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub after_stop: bool,
    /// What it is waiting for right now, in words: "WO-12, running at Build".
    #[serde(default)]
    pub note: String,
    /// How the wait ended. `None` while it lasts.
    #[serde(default)]
    pub ended: Option<DependencyEnd>,
    /// The stage that was first told how it ended.
    #[serde(default)]
    pub told_at: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DependencyEnd {
    /// It finished: which item it was in the end, and where it landed if it
    /// had anything to ship.
    Met {
        item: WorkItemId,
        commit: Option<String>,
    },
    /// The user chose to go on without it.
    Skipped,
    /// It was scrapped or declined, and the item stopped to ask.
    Lost { why: String },
}

impl Dependency {
    pub fn on(id: impl Into<String>) -> Self {
        Self {
            on: id.into(),
            needs_restart: false,
            by_agent: false,
            after_stop: false,
            note: String::new(),
            ended: None,
            told_at: None,
        }
    }

    /// An agent's wait for a fix it filed. `needs_restart` for one to the
    /// factory, which must be running to count.
    pub fn on_fix(id: impl Into<String>, needs_restart: bool) -> Self {
        Self {
            needs_restart,
            by_agent: true,
            ..Self::on(id)
        }
    }

    pub fn is_open(&self) -> bool {
        self.ended.is_none()
    }

    /// What it waits for, as shown.
    pub fn describe(&self) -> &str {
        if self.note.is_empty() {
            &self.on
        } else {
            &self.note
        }
    }
}

/// The waits in `all` that have not ended, in words. `None` if there are none.
pub fn waiting_for(all: &[Dependency]) -> Option<String> {
    let open: Vec<&str> = all
        .iter()
        .filter(|d| d.is_open())
        .map(Dependency::describe)
        .collect();
    (!open.is_empty()).then(|| open.join("; "))
}

/// How a dependency stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Standing {
    Met {
        item: WorkItemId,
        commit: Option<String>,
    },
    Waiting(String),
    /// It will never be met.
    Lost(String),
}

/// What an id leads to once requests, repeats and restarts are followed.
enum Found<'a> {
    Item(&'a WorkItem),
    Request(&'a Request),
    Lost(String),
}

fn follow<'a>(on: &str, items: &'a [WorkItem], requests: &'a [Request]) -> Found<'a> {
    let mut at = on.to_string();
    let mut seen = HashSet::new();
    while seen.insert(at.clone()) {
        if let Some(item) = items.iter().find(|i| i.id.as_str() == at) {
            // Restarted: the request carries on, and so does the wait.
            let request = item
                .from_request
                .as_ref()
                .and_then(|id| requests.iter().find(|r| &r.id == id));
            match (&item.state, request) {
                (ItemState::Scrapped { reason }, Some(r)) if reason == RESTARTED => {
                    if matches!(&r.state, RequestState::Dispatched { item: now } if *now == item.id)
                    {
                        // Scrapped, and not yet back in triage.
                        return Found::Request(r);
                    }
                    at = r.id.to_string();
                    continue;
                }
                _ => return Found::Item(item),
            }
        }
        let Some(request) = requests.iter().find(|r| r.id.as_str() == at) else {
            return Found::Lost(format!("{at} is no longer in the factory."));
        };
        match &request.state {
            RequestState::Dispatched { item } => at = item.to_string(),
            RequestState::Duplicate { of } => at = of.clone(),
            RequestState::Declined { reason } => {
                return Found::Lost(format!("{at} was declined: {reason}"))
            }
            _ => return Found::Request(request),
        }
    }
    Found::Lost(format!("{on} leads back to itself."))
}

/// How `dep` stands. `running_since` is for a fix that must be running: one
/// that shipped after it is not in the server's build.
pub fn standing(
    dep: &Dependency,
    items: &[WorkItem],
    requests: &[Request],
    running_since: Option<Timestamp>,
) -> Standing {
    // Named as it was asked for, with what it became when that differs.
    let named = |id: &str| {
        if id == dep.on {
            id.to_string()
        } else {
            format!("{} ({id})", dep.on)
        }
    };
    match follow(&dep.on, items, requests) {
        Found::Lost(why) => Standing::Lost(why),
        Found::Request(r) => {
            let where_now = match &r.state {
                RequestState::NeedsYou { .. } => "which needs your decision in Intake",
                RequestState::Ready => "triaged; it starts when intake is on",
                _ => "in triage",
            };
            Standing::Waiting(format!("{}, {where_now}", named(r.id.as_str())))
        }
        Found::Item(item) => {
            let name = named(item.id.as_str());
            match &item.state {
                ItemState::Scrapped { reason } => {
                    Standing::Lost(format!("{name} was scrapped: {reason}"))
                }
                ItemState::Done { .. } => Standing::Met {
                    item: item.id.clone(),
                    commit: None,
                },
                ItemState::Shipped { commit, .. } => {
                    // Work started now would not have it.
                    if let Some(pr) = item.awaiting_merge() {
                        return Standing::Waiting(format!(
                            "{name}, waiting for you to merge pull request #{}",
                            pr.number
                        ));
                    }
                    let running = match (running_since, item.finished()) {
                        (Some(since), Some(shipped)) => since > shipped,
                        _ => true,
                    };
                    if dep.needs_restart && !running {
                        return Standing::Waiting(format!(
                            "{name}, shipped and waiting for the factory to restart"
                        ));
                    }
                    Standing::Met {
                        item: item.id.clone(),
                        commit: Some(commit.clone()),
                    }
                }
                state => Standing::Waiting(format!(
                    "{name}, {} at {}",
                    if item.is_blocked() {
                        "blocked".to_string()
                    } else {
                        state.label().to_lowercase()
                    },
                    item.stage_label()
                )),
            }
        }
    }
}

/// `item` with its dependencies brought up to date, and why each one that can
/// never be met is lost, by its place in `depends_on`. `None` when nothing
/// changed.
///
/// Only a queued item loses one, because only then is there a stage it holds
/// back; and nothing ends under a running stage, whose turn may be ending to
/// wait for exactly that.
pub fn settle(
    item: &WorkItem,
    items: &[WorkItem],
    requests: &[Request],
    running_since: Option<Timestamp>,
    at: Option<Timestamp>,
) -> (Option<WorkItem>, Vec<(usize, String)>) {
    let mut next = item.clone();
    let mut lost = Vec::new();
    let mut ended = Vec::new();
    let queued = item.state == ItemState::Queued;
    let running = item.state == ItemState::Running;
    for (n, dep) in next.depends_on.iter_mut().enumerate() {
        if !dep.is_open() {
            continue;
        }
        let stands = if queued && leads_to(&dep.on, item.id.as_str(), items, requests) {
            Standing::Lost(format!(
                "{} is waiting for {}, so neither would start.",
                dep.on, item.id
            ))
        } else {
            standing(dep, items, requests, running_since)
        };
        match stands {
            Standing::Waiting(note) => dep.note = note,
            Standing::Lost(why) if queued => lost.push((n, why)),
            Standing::Lost(why) => dep.note = why,
            Standing::Met { .. } if running => {}
            Standing::Met { item: met, commit } => {
                ended.push(if dep.on == met.as_str() {
                    dep.on.clone()
                } else {
                    format!("{} ({met})", dep.on)
                });
                // A commit in another repository is no use to this one.
                let here = items
                    .iter()
                    .any(|i| i.id == met && i.project == item.project);
                dep.ended = Some(DependencyEnd::Met {
                    item: met,
                    commit: commit.filter(|_| here),
                });
            }
        }
    }
    if !ended.is_empty() {
        next.log(
            at,
            TrailKind::Note,
            format!("Finished: {}.", ended.join(", ")),
        );
    }
    if lost.is_empty() {
        mark(&mut next, at);
    }
    ((next != *item).then_some(next), lost)
}

/// The request that looks into the stop `item` is at now. `None` when it was
/// filed for an earlier one: then the item has been tried again since, by the
/// user or with a fix, and another try is his to order. Auto run starting the
/// stage again does not count: see [`crate::stop::stuck_since`].
pub fn investigation<'a>(item: &WorkItem, requests: &'a [Request]) -> Option<&'a Request> {
    let ItemState::Stopped { kind, why } = &item.state else {
        return None;
    };
    let stopped = crate::stop::stuck_since(item);
    requests.iter().find(|r| {
        r.investigates
            .as_ref()
            .is_some_and(|s| s.item == item.id && s.kind == *kind && s.why == *why)
            && !r.received_at.zip(stopped).is_some_and(|(at, s)| at < s)
    })
}

/// What fixed the stop `item` is at, once the fix is in: ended, and ready to
/// record on it. An investigation that shipped nothing has fixed nothing.
/// `needs_restart` is for a fix that must be running to count.
pub fn fix_for_stop(
    item: &WorkItem,
    items: &[WorkItem],
    requests: &[Request],
    needs_restart: bool,
    running_since: Option<Timestamp>,
) -> Option<Dependency> {
    let on = investigation(item, requests)?.id.to_string();
    let dep = Dependency {
        needs_restart,
        after_stop: true,
        ..Dependency::on(on)
    };
    let Standing::Met {
        item: met,
        commit: Some(commit),
    } = standing(&dep, items, requests, running_since)
    else {
        return None;
    };
    let here = items
        .iter()
        .any(|i| i.id == met && i.project == item.project);
    Some(Dependency {
        note: format!("{} ({met})", dep.on),
        ended: Some(DependencyEnd::Met {
            item: met,
            commit: here.then_some(commit),
        }),
        ..dep
    })
}

/// Logs that `item` became blocked, or stopped being blocked, if its trail
/// does not say so already.
pub fn mark(item: &mut WorkItem, at: Option<Timestamp>) {
    if item.state != ItemState::Queued {
        return;
    }
    let said = item
        .trail
        .iter()
        .rev()
        .find(|t| t.kind != TrailKind::Note)
        .is_some_and(|t| t.kind == TrailKind::Blocked);
    match (item.is_blocked(), said) {
        (true, false) => {
            let what = waiting_for(&item.depends_on).unwrap_or_default();
            item.log(
                at,
                TrailKind::Blocked,
                format!("Blocked: waiting for {what}."),
            );
        }
        (false, true) => item.log(at, TrailKind::Unblocked, "No longer blocked."),
        _ => {}
    }
}

/// Whether waiting for `on` would, directly or through others' waits, be
/// waiting for `waiter` itself.
pub fn leads_to(on: &str, waiter: &str, items: &[WorkItem], requests: &[Request]) -> bool {
    let mut next = vec![on.to_string()];
    let mut seen = HashSet::new();
    while let Some(id) = next.pop() {
        let (now, waits) = match follow(&id, items, requests) {
            Found::Item(i) => (i.id.as_str(), &i.depends_on),
            Found::Request(r) => (r.id.as_str(), &r.depends_on),
            Found::Lost(_) => continue,
        };
        if now == waiter || id == waiter {
            return true;
        }
        if seen.insert(now.to_string()) {
            next.extend(waits.iter().filter(|d| d.is_open()).map(|d| d.on.clone()));
        }
    }
    false
}

/// Every id `deps` name, and what each has become: none is a repeat of the
/// work that waits for it.
pub fn named(deps: &[Dependency], items: &[WorkItem], requests: &[Request]) -> HashSet<String> {
    deps.iter()
        .flat_map(|d| {
            let now = match follow(&d.on, items, requests) {
                Found::Item(i) => Some(i.id.to_string()),
                Found::Request(r) => Some(r.id.to_string()),
                Found::Lost(_) => None,
            };
            std::iter::once(d.on.clone()).chain(now)
        })
        .collect()
}

/// The dependencies `waiter` has once the user picks `wanted` as what it still
/// waits for: ended ones are kept for the record, one he keeps is untouched,
/// and a fix he drops is remembered as skipped, so the agent that asked for it
/// is told. Refuses work that will never finish, or that would wait back. Work
/// that has finished is taken: the next [`settle`] ends that wait and records
/// where it landed.
pub fn choose(
    waiter: &str,
    current: &[Dependency],
    wanted: &[String],
    items: &[WorkItem],
    requests: &[Request],
) -> Result<Vec<Dependency>, String> {
    let mut out = Vec::new();
    for d in current {
        if !d.is_open() || wanted.contains(&d.on) {
            out.push(d.clone());
        } else if d.by_agent {
            out.push(Dependency {
                ended: Some(DependencyEnd::Skipped),
                ..d.clone()
            });
        }
    }
    for on in wanted {
        if out.iter().any(|d| d.is_open() && d.on == *on) {
            continue;
        }
        let dep = Dependency::on(on.clone());
        match standing(&dep, items, requests, None) {
            Standing::Lost(why) => return Err(format!("It cannot wait for {on}: {why}")),
            Standing::Met { .. } => out.push(dep),
            Standing::Waiting(note) => {
                if leads_to(on, waiter, items, requests) {
                    return Err(format!(
                        "{on} is waiting for {waiter}, so neither would ever start."
                    ));
                }
                out.push(Dependency { note, ..dep });
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intake::{RequestId, SourceKind, Trust};
    use crate::{CityId, Pipeline};

    fn item(n: u64, state: ItemState) -> WorkItem {
        let mut i = WorkItem::new(
            WorkItemId::numbered(n),
            CityId::new("p"),
            "do it",
            Pipeline::feature(),
            None,
        );
        i.stage = 1;
        i.state = state;
        i
    }

    fn request(n: u64, state: RequestState) -> Request {
        Request {
            id: RequestId::numbered(n),
            project: CityId::new("p"),
            source: "Manual".into(),
            kind: SourceKind::Manual,
            external: None,
            title: "t".into(),
            body: String::new(),
            author: None,
            labels: vec![],
            trust: Trust::Trusted,
            line_hint: None,
            fixes: None,
            since: None,
            filed_by: None,
            investigates: None,
            depends_on: Vec::new(),
            isolation_choice: None,
            state,
            triage: None,
            decisions: Vec::new(),
            passed_by_auto_run: None,
            confirmed: false,
            not_duplicate_of: Vec::new(),
            unread: false,
            trouble: None,
            filed_at: None,
            received_at: None,
            updated_at: None,
        }
    }

    fn shipped() -> ItemState {
        ItemState::Shipped {
            commit: "abc".into(),
            into: "main".into(),
        }
    }

    fn scrapped(reason: &str) -> ItemState {
        ItemState::Scrapped {
            reason: reason.into(),
        }
    }

    fn at(on: &str, items: &[WorkItem], requests: &[Request]) -> Standing {
        standing(&Dependency::on(on), items, requests, None)
    }

    fn waits(s: &Standing, words: &str) -> bool {
        matches!(s, Standing::Waiting(w) if w.contains(words))
    }

    fn lost(s: &Standing, words: &str) -> bool {
        matches!(s, Standing::Lost(w) if w.contains(words))
    }

    #[test]
    fn it_waits_until_the_others_pull_request_is_merged() {
        let mut one = item(1, shipped());
        one.opened = Some(crate::OpenedPullRequest {
            number: 12,
            url: String::new(),
            base: "main".into(),
        });
        one.outcome = Some(crate::WatchOutcome::AwaitingMerge);
        assert!(waits(&at("WO-1", &[one.clone()], &[]), "pull request #12"));
        one.outcome = None;
        assert!(matches!(at("WO-1", &[one], &[]), Standing::Met { .. }));
    }

    #[test]
    fn it_ends_when_the_other_ships_or_finishes_and_is_lost_when_scrapped() {
        let items = [
            item(1, shipped()),
            item(2, ItemState::Done { note: "x".into() }),
            item(3, ItemState::Running),
            item(4, scrapped("no")),
        ];
        assert_eq!(
            at("WO-1", &items, &[]),
            Standing::Met {
                item: WorkItemId::numbered(1),
                commit: Some("abc".into())
            }
        );
        assert_eq!(
            at("WO-2", &items, &[]),
            Standing::Met {
                item: WorkItemId::numbered(2),
                commit: None
            }
        );
        assert!(waits(&at("WO-3", &items, &[]), "WO-3, running at Design"));
        assert!(lost(&at("WO-4", &items, &[]), "scrapped: no"));
        assert!(lost(&at("WO-9", &items, &[]), "no longer"));
    }

    #[test]
    fn a_request_is_followed_to_its_order_and_to_what_it_repeats() {
        let items = [item(1, ItemState::Running)];
        let requests = [
            request(1, RequestState::Triaging),
            request(2, RequestState::NeedsYou { why: "?".into() }),
            request(
                3,
                RequestState::Dispatched {
                    item: WorkItemId::numbered(1),
                },
            ),
            request(4, RequestState::Duplicate { of: "RQ-3".into() }),
            request(
                5,
                RequestState::Declined {
                    reason: "no".into(),
                },
            ),
            request(6, RequestState::Duplicate { of: "RQ-7".into() }),
            request(7, RequestState::Duplicate { of: "RQ-6".into() }),
        ];
        let of = |on: &str| at(on, &items, &requests);
        assert!(waits(&of("RQ-1"), "in triage"));
        assert!(waits(&of("RQ-2"), "needs your decision"));
        assert!(waits(&of("RQ-3"), "RQ-3 (WO-1), running"));
        assert!(waits(&of("RQ-4"), "RQ-4 (WO-1), running"));
        assert!(lost(&of("RQ-5"), "declined: no"));
        assert!(lost(&of("RQ-6"), "leads back"));
    }

    #[test]
    fn a_restart_from_intake_is_followed_to_the_new_order() {
        let mut old = item(1, scrapped(RESTARTED));
        old.from_request = Some(RequestId::numbered(1));
        let dispatched = |n| RequestState::Dispatched {
            item: WorkItemId::numbered(n),
        };
        // Between the scrap and the request going back to triage.
        let mid = at(
            "WO-1",
            std::slice::from_ref(&old),
            &[request(1, dispatched(1))],
        );
        assert!(matches!(mid, Standing::Waiting(_)), "{mid:?}");
        let triaging = [request(1, RequestState::Triaging)];
        assert!(waits(
            &at("WO-1", std::slice::from_ref(&old), &triaging),
            "in triage"
        ));
        let items = [old, item(2, shipped())];
        assert!(matches!(
            at("WO-1", &items, &[request(1, dispatched(2))]),
            Standing::Met { item, .. } if item == WorkItemId::numbered(2)
        ));
    }

    #[test]
    fn a_stop_is_fixed_once_and_only_by_something_that_shipped() {
        use crate::stop::StopKind;
        let mut stuck = item(
            1,
            ItemState::Stopped {
                why: "boom".into(),
                kind: StopKind::Fault,
            },
        );
        stuck.log(Some(Timestamp(10)), TrailKind::Stopped, "boom");
        let mut looked = request(
            1,
            RequestState::Dispatched {
                item: WorkItemId::numbered(2),
            },
        );
        looked.received_at = Some(Timestamp(10));
        looked.investigates = Some(crate::InvestigatedStop {
            item: stuck.id.clone(),
            kind: StopKind::Fault,
            why: "boom".into(),
        });
        let mut fix = item(2, shipped());
        fix.finished_at = Some(Timestamp(20));
        let fixed = |stuck: &WorkItem, fix: &WorkItem, restart, since| {
            fix_for_stop(
                stuck,
                std::slice::from_ref(fix),
                std::slice::from_ref(&looked),
                restart,
                Some(Timestamp(since)),
            )
        };
        assert_eq!(fixed(&stuck, &fix, true, 5), None, "not running yet");
        let dep = fixed(&stuck, &fix, true, 30).unwrap();
        assert!(!dep.is_open() && dep.after_stop);
        assert!(matches!(
            fixed(&stuck, &fix, false, 5).unwrap().ended,
            Some(DependencyEnd::Met {
                commit: Some(_),
                ..
            })
        ));
        let nothing = item(2, ItemState::Done { note: "x".into() });
        assert_eq!(fixed(&stuck, &nothing, false, 30), None);
        // Tried again, and stopped by the very same thing.
        stuck.log(Some(Timestamp(40)), TrailKind::Stopped, "boom");
        assert_eq!(fixed(&stuck, &fix, true, 50), None);
        // Unless it was auto run that tried it, without the fix.
        stuck.restarts = 1;
        assert!(fixed(&stuck, &fix, true, 50).is_some());
    }

    #[test]
    fn a_factory_fix_counts_only_once_it_is_running() {
        let mut fix = item(1, shipped());
        fix.finished_at = Some(Timestamp(100));
        let items = [fix];
        let with = |dep: Dependency, since| standing(&dep, &items, &[], Some(Timestamp(since)));
        assert!(waits(
            &with(Dependency::on_fix("WO-1", true), 50),
            "restart"
        ));
        assert!(matches!(
            with(Dependency::on_fix("WO-1", true), 150),
            Standing::Met { .. }
        ));
        // One in the agent's own project is there as soon as it ships.
        assert!(matches!(
            with(Dependency::on_fix("WO-1", false), 50),
            Standing::Met { .. }
        ));
        assert!(matches!(
            with(Dependency::on("WO-1"), 50),
            Standing::Met { .. }
        ));
    }

    #[test]
    fn a_choice_that_would_wait_back_or_never_end_is_refused() {
        let mut a = item(1, ItemState::Queued);
        a.depends_on = vec![Dependency::on("RQ-1")];
        let mut r = request(1, RequestState::Triaging);
        r.depends_on = vec![Dependency::on("WO-2")];
        let items = [a, item(2, ItemState::Queued), item(3, scrapped("no"))];
        let requests = [r];
        let pick = |waiter: &str, on: &str| {
            choose(waiter, &[], &[on.to_string()], &items, &requests).map(|d| d.len())
        };
        assert!(pick("WO-2", "WO-1").unwrap_err().contains("neither"));
        assert!(pick("WO-2", "WO-2").is_err(), "itself");
        assert!(pick("WO-2", "WO-3").is_err(), "scrapped");
        assert_eq!(pick("WO-4", "WO-1"), Ok(1));
    }

    /// What was picked can move on before the choice is filed.
    #[test]
    fn a_choice_is_followed_to_what_it_has_become() {
        let dispatched = |n| RequestState::Dispatched {
            item: WorkItemId::numbered(n),
        };
        let items = [item(1, ItemState::Running), item(2, shipped())];
        let requests = [
            request(1, dispatched(1)),
            request(2, RequestState::Duplicate { of: "RQ-1".into() }),
            request(3, dispatched(2)),
            request(
                4,
                RequestState::Declined {
                    reason: "no".into(),
                },
            ),
        ];
        let pick = |on: &str| choose("", &[], &[on.to_string()], &items, &requests);
        for on in ["RQ-1", "RQ-2"] {
            let waits = pick(on).unwrap();
            assert!(waits[0].is_open() && waits[0].note.contains("(WO-1), running"));
        }
        let why = pick("RQ-4").unwrap_err();
        assert!(why.contains("RQ-4 was declined: no"), "{why}");

        // Finished: taken, and over on the next pass, with where it landed.
        let mut next = item(9, ItemState::Queued);
        next.depends_on = pick("RQ-3").unwrap();
        let (settled, lost) = settle(&next, &items, &requests, None, None);
        let settled = settled.unwrap();
        assert!(lost.is_empty() && !settled.is_blocked());
        assert_eq!(
            settled.depends_on[0].ended,
            Some(DependencyEnd::Met {
                item: WorkItemId::numbered(2),
                commit: Some("abc".into())
            })
        );
    }

    #[test]
    fn settling_blocks_then_releases_and_only_loses_what_holds_a_stage() {
        let mut waiting = item(9, ItemState::Queued);
        waiting.depends_on = vec![Dependency::on("WO-1")];
        assert!(waiting.is_blocked() && !crate::flow::wants_slot(&waiting));

        let busy = [waiting.clone(), item(1, ItemState::Running)];
        let (blocked, lost) = settle(&waiting, &busy, &[], None, None);
        let blocked = blocked.unwrap();
        assert!(lost.is_empty());
        assert_eq!(blocked.trail.last().unwrap().kind, TrailKind::Blocked);
        assert_eq!(settle(&blocked, &busy, &[], None, None), (None, vec![]));

        let done = [blocked.clone(), item(1, shipped())];
        let (free, _) = settle(&blocked, &done, &[], None, None);
        let free = free.unwrap();
        assert!(!free.is_blocked() && crate::flow::wants_slot(&free));
        assert_eq!(free.trail.last().unwrap().kind, TrailKind::Unblocked);
        let mut running = blocked.clone();
        running.state = ItemState::Running;
        assert_eq!(settle(&running, &done, &[], None, None).0, None);

        let gone = [blocked.clone(), item(1, scrapped("no"))];
        let (_, lost) = settle(&blocked, &gone, &[], None, None);
        assert_eq!(lost.len(), 1);
        running.state = ItemState::Waiting(crate::Gate::new("QC"));
        assert!(settle(&running, &gone, &[], None, None).1.is_empty());
    }

    #[test]
    fn a_loop_that_forms_later_is_lost_rather_than_waited_out() {
        let mut a = item(1, ItemState::Queued);
        a.depends_on = vec![Dependency::on("RQ-1")];
        let requests = [request(1, RequestState::Duplicate { of: "WO-1".into() })];
        let (_, lost) = settle(&a, std::slice::from_ref(&a), &requests, None, None);
        assert_eq!(lost.len(), 1, "{lost:?}");
    }

    #[test]
    fn records_from_before_dependencies_still_load() {
        let mut json = serde_json::to_value(item(1, ItemState::Queued)).unwrap();
        assert!(json.as_object_mut().unwrap().get("depends_on").is_none());
        let back: WorkItem = serde_json::from_value(json).unwrap();
        assert!(back.depends_on.is_empty() && !back.is_blocked());
    }

    #[test]
    fn dropping_a_fix_is_remembered_and_dropping_a_choice_is_not() {
        let items = [
            item(1, ItemState::Queued),
            item(2, ItemState::Queued),
            item(3, ItemState::Queued),
        ];
        let current = [Dependency::on_fix("WO-1", false), Dependency::on("WO-2")];
        let kept = choose("WO-9", &current, &["WO-3".into()], &items, &[]).unwrap();
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].ended, Some(DependencyEnd::Skipped));
        assert_eq!((kept[1].on.as_str(), kept[1].is_open()), ("WO-3", true));
    }
}
