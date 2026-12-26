//! The andon: every stopped item, why it stopped, and the ways out of it.
//!
//! A stop waits for the user, unless auto run is due to start its stage again
//! (`stop::restart_due`). The page shows what pulled the cord and
//! offers the remedies the stop allows (`stop::remedies`) as buttons; the ones
//! that need words -- an answer, a note, a reason -- take them from the box
//! above the buttons. The same bar is on an item's own page.

use super::items::Decision;
use super::order::absorb;
use super::{project_href, rail_clock, since};
use crate::app::KingdomState;
use factory_core::{
    CityId, Finding, ItemState, ProjectFilter, RemedyKind, ReproChange, Request, RequestState,
    StopKind, Timestamp, TrailEntry, TrailKind, WorkItem, WorkItemId,
};
use leptos::prelude::*;

const DAY_MS: i64 = 24 * 60 * 60 * 1_000;

/// When the item stopped: its last stop in the trail.
fn stopped_at(item: &WorkItem) -> Option<Timestamp> {
    item.trail
        .iter()
        .rev()
        .find(|t| t.kind == TrailKind::Stopped)
        .and_then(|t| t.at)
}

/// How often each kind of stop happened in the last `days`, most first. A
/// kind that never happened is still listed, at nought, so the page says
/// what *can* pull the cord as well as what did.
pub(crate) fn stop_counts(items: &[WorkItem], now: Timestamp, days: i64) -> Vec<(StopKind, usize)> {
    let from = now.0 - days * DAY_MS;
    let mut counts: Vec<(StopKind, usize)> = StopKind::ALL.iter().map(|k| (*k, 0)).collect();
    for t in items.iter().flat_map(|i| &i.trail) {
        let (Some(kind), Some(at)) = (t.stop, t.at) else {
            continue;
        };
        if at.0 >= from {
            if let Some(c) = counts.iter_mut().find(|(k, _)| *k == kind) {
                c.1 += 1;
            }
        }
    }
    counts.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    counts
}

/// Stops answered in the last day, newest first.
pub(crate) fn resolved_since(items: &[WorkItem], now: Timestamp) -> Vec<(WorkItemId, TrailEntry)> {
    let mut out: Vec<(WorkItemId, TrailEntry)> = items
        .iter()
        .flat_map(|i| i.trail.iter().map(move |t| (i.id.clone(), t)))
        .filter(|(_, t)| {
            matches!(
                t.kind,
                TrailKind::Remedied | TrailKind::Resumed | TrailKind::Restarted
            )
        })
        .filter(|(_, t)| t.at.is_some_and(|at| at.0 >= now.0 - DAY_MS))
        .map(|(id, t)| (id, t.clone()))
        .collect();
    out.sort_by_key(|(_, t)| std::cmp::Reverse(t.at.map(|a| a.0)));
    out
}

/// The ids of every stopped item in `items`: what "Resume all" restarts.
pub(crate) fn resumable(items: &[WorkItem]) -> Vec<String> {
    items
        .iter()
        .filter(|i| matches!(i.state, ItemState::Stopped { .. }))
        .map(|i| i.id.to_string())
        .collect()
}

#[component]
pub fn AndonPage() -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let now = rail_clock();
    let scoped = Memo::new(move |_| super::items::filtered(state));
    let stopped = Memo::new(move |_| {
        let mut list: Vec<WorkItem> = scoped.with(|items| {
            items
                .iter()
                .filter(|i| matches!(i.state, ItemState::Stopped { .. }))
                .cloned()
                .collect()
        });
        list.sort_by_key(|i| stopped_at(i).map(|t| t.0));
        list
    });

    let resume = Action::new(move |ids: &Vec<String>| {
        let ids = ids.clone();
        async move {
            match crate::factory_api::resume_all(ids).await {
                Ok(items) => {
                    state.error.set(None);
                    for item in items {
                        absorb(state, item);
                    }
                }
                Err(e) => state.error.set(Some(e.to_string())),
            }
        }
    });
    let resume_all = move |_| {
        resume.dispatch(stopped.with(|s| resumable(s)));
    };

    let cords = move || {
        let Some(now) = now.get() else {
            return view! { <p class="small faint">"Counting…"</p> }.into_any();
        };
        let counts = scoped.with(|items| stop_counts(items, now, 7));
        view! {
            <table class="t small">
                {counts
                    .into_iter()
                    .map(|(kind, n)| {
                        view! {
                            <tr class:faint=n == 0>
                                <td>{kind.label()}</td>
                                <td class="faint">{kind.when()}</td>
                                <td class="num">{n}</td>
                            </tr>
                        }
                    })
                    .collect_view()}
            </table>
        }
        .into_any()
    };

    let resolved = move || {
        let Some(at) = now.get() else {
            return ().into_any();
        };
        let done = scoped.with(|items| resolved_since(items, at));
        if done.is_empty() {
            return view! { <p class="small faint">"Nothing has been unstuck today."</p> }
                .into_any();
        }
        done.into_iter()
            .map(|(id, t)| {
                view! {
                    <div class="check small">
                        <span class="ok">"✓"</span>
                        <b>{id.to_string()}</b>
                        " "
                        {t.note.clone()}
                        <span class="right faint">{since(Some(at), t.at)}</span>
                    </div>
                }
            })
            .collect_view()
            .into_any()
    };

    view! {
        <div class="factory-page andon">
            <div class="page-head">
                <div>
                    <h1>"Stopped work"</h1>
                    <p>
                        "Everything that stopped -- pulled by an agent, a check, a guard, the \
                         plant or a budget. Each says what happened and offers the ways out. \
                         A stop waits for you, except that auto run starts a stuck stage again."
                    </p>
                </div>
                <Show when=move || stopped.with(|s| !s.is_empty())>
                    <button
                        class="btn primary"
                        title="Start every stopped work order again at the stage it stopped in."
                        disabled=move || resume.pending().get()
                        on:click=resume_all
                    >
                        {move || format!("Resume all stopped ({})", stopped.with(Vec::len))}
                    </button>
                </Show>
            </div>
            <div class="grid g-main-side">
                <div class="andon-list">
                    <Show when=move || stopped.with(Vec::is_empty)>
                        <div class="card">
                            <p class="sub">"Nothing is stopped. The line is running."</p>
                        </div>
                    </Show>
                    <For
                        each=move || stopped.get()
                        // A card lasts as long as its stop, so words typed
                        // into it survive whatever else happens to the item.
                        key=Decision::of
                        children=move |i| view! { <StopCard item=i now=now/> }
                    />
                </div>
                <div>
                    <div class="card">
                        <h2>"What pulls the cord"</h2>
                        <p class="tiny faint">"Stops in the last seven days."</p>
                        {cords}
                    </div>
                    <div class="card">
                        <h2>"Resolved today"</h2>
                        {resolved}
                    </div>
                </div>
            </div>
        </div>
    }
}

#[component]
fn StopCard(item: WorkItem, now: Memo<Option<Timestamp>>) -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let ItemState::Stopped { why, kind } = item.state.clone() else {
        return ().into_any();
    };
    let at = stopped_at(&item);
    // The card outlives changes to its item, so what they can change is read
    // from the item as it is now.
    let live = {
        let id = item.id.clone();
        Memo::new(move |_| {
            state
                .items
                .with(|items| items.iter().find(|i| i.id == id).cloned())
        })
    };
    let href = project_href(
        &format!("/order/{}", item.id),
        &state.project.get_untracked(),
    );
    let stage = item
        .stage_kind()
        .map(|k| k.label().to_string())
        .unwrap_or_default();
    let tail = move || {
        live.with(|i| {
            let trail = i.as_ref().map_or(&[][..], |i| &i.trail);
            trail[trail.len().saturating_sub(4)..]
                .iter()
                .map(|t| {
                    let (kind, note) = (format!("{:?}", t.kind), t.note.clone());
                    view! { <li><span class="faint">{kind}</span>" "{note}</li> }
                })
                .collect_view()
        })
    };
    let waiting_on = move || {
        live.with(|i| i.as_ref()?.waiting_on.clone())
            .map(|w| format!(" · waiting on {w}"))
    };
    view! {
        <div class="card stop-card">
            <div class="row">
                <span class="pill red">{kind.label()}</span>
                <a class="faint tiny" href=href>{item.id.to_string()}</a>
                <b>{item.title.clone()}</b>
                <span class="right faint small">{move || since(now.get(), at)}</span>
            </div>
            <p class="stop-why">{why}</p>
            <div class="small muted">
                "Raised by "{kind.raised_by()}" at "<b>{stage}</b>
                {waiting_on}
            </div>
            <ul class="trail-tail tiny">{tail}</ul>
            <Investigation item=live/>
            <Restarts item=live/>
            <ReproControl item=live/>
            <RemedyBar item=live/>
        </div>
    }
    .into_any()
}

/// Where the investigation of a stop has got to: the request or order looking
/// into it, as a link, and what to say after its number.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Progress {
    id: String,
    path: String,
    says: String,
    /// The project whose request `path` opens. Intake shows only the projects
    /// in the filter, and an investigation may be on the factory's own.
    project: Option<CityId>,
    /// It looked into an earlier stop of this kind, not the one shown.
    earlier: bool,
}

impl Progress {
    /// The link, under a filter wide enough to show what it opens.
    fn href(&self, filter: &ProjectFilter) -> String {
        let mut filter = filter.clone();
        if let Some(p) = self.project.as_ref().filter(|p| !filter.includes(p)) {
            filter.toggle(p);
        }
        project_href(&self.path, &filter)
    }
}

/// Follows `item`'s stop to whatever is looking into it. An investigation that
/// repeats another leads to that one. `None` if nothing was filed for the stop.
fn investigation_of(
    item: &WorkItem,
    requests: &[Request],
    items: &[WorkItem],
    intake_on: bool,
) -> Option<Progress> {
    let ItemState::Stopped { kind, why } = &item.state else {
        return None;
    };
    let (mut request, stop) = requests.iter().find_map(|r| {
        let stop = r.investigates.as_ref()?;
        (stop.item == item.id && stop.kind == *kind).then_some((r, stop))
    })?;
    // One investigation per kind of stop, so this may be a later stop. The
    // same words mean the same stop only if they name a cause; failing that,
    // it is the one the request was filed after.
    let stopped = factory_core::stop::stuck_since(item);
    let before_this = |at: Option<Timestamp>| at.zip(stopped).is_some_and(|(at, s)| at < s);
    let filed_before = before_this(request.received_at);
    let same_cause = stop.why == *why && kind.names_a_cause(why);
    let earlier = stop.why != *why || (!same_cause && filed_before);
    // A repeat only ever names something older, so this ends; the bound is
    // for a record edited by hand.
    for _ in 0..requests.len() {
        let on = match &request.state {
            RequestState::Dispatched { item } => item.to_string(),
            RequestState::Duplicate { of } => of.clone(),
            state => {
                let says = match state {
                    RequestState::NeedsYou { why } => {
                        format!("would investigate, and waits for you in Intake. {why}")
                    }
                    RequestState::Declined { .. } => "would have investigated; declined.".into(),
                    RequestState::Ready if !intake_on => {
                        "will investigate once intake is on.".into()
                    }
                    _ => "will investigate.".into(),
                };
                let id = request.id.as_str().to_string();
                return Some(Progress {
                    path: format!("/intake?request={id}"),
                    id,
                    says,
                    project: Some(request.project.clone()),
                    earlier,
                });
            }
        };
        if let Some(next) = requests.iter().find(|r| r.id.as_str() == on) {
            request = next;
            continue;
        }
        let found = items.iter().find(|i| i.id.as_str() == on);
        // It was over when the same thing stopped the item once more. A fix
        // that shipped before the request was even filed is not this: triage
        // knew of it, and the factory is still running the build without it.
        let came_back =
            same_cause && filed_before && found.is_some_and(|i| before_this(i.finished_at));
        // Tried again by itself once the fix is in: see `retry_fixed`.
        let tried_again = factory_core::dependency::investigation(item, requests).is_some();
        let says = match found {
            Some(i) if came_back && matches!(i.state, ItemState::Shipped { .. }) => {
                "shipped a fix, but this order stopped again for the same reason.".into()
            }
            Some(i) => progress_of(i, tried_again),
            None => "is investigating.".into(),
        };
        return Some(Progress {
            path: format!("/order/{on}"),
            id: on,
            says,
            project: None,
            earlier: earlier || came_back,
        });
    }
    None
}

/// How the order looking into a stop stands, to follow its number. `tried_again`
/// is whether the stopped order starts again by itself once the fix is in.
fn progress_of(found: &WorkItem, tried_again: bool) -> String {
    let fixing = found.finding == Some(Finding::Fix) || !found.line.investigates();
    match &found.state {
        ItemState::Done { note } => format!("is done. {note}"),
        ItemState::Shipped { .. } if tried_again => {
            "fixed the problem. This order starts again once the fix is running.".into()
        }
        ItemState::Shipped { .. } => "fixed the problem.".into(),
        ItemState::Scrapped { .. } => "was looking into it, and was scrapped.".into(),
        ItemState::Stopped { .. } => "was looking into it, and has stopped too.".into(),
        ItemState::Waiting(_) if found.line.spec_before_gate(found.stage).is_some() => {
            "found a problem and proposes a fix. It waits for your approval.".into()
        }
        ItemState::Waiting(_) => "has a fix waiting for you.".into(),
        ItemState::Running | ItemState::Queued if fixing && tried_again => {
            "is fixing the problem. This order starts again once the fix is in.".into()
        }
        ItemState::Running | ItemState::Queued if fixing => "is fixing the problem.".into(),
        ItemState::Running | ItemState::Queued => "is investigating.".into(),
    }
}

/// What is looking into a stop, and what it found.
#[component]
pub(crate) fn Investigation(item: Memo<Option<WorkItem>>) -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let progress = Memo::new(move |_| {
        let item = item.get()?;
        state.requests.with(|requests| {
            state
                .items
                .with(|items| investigation_of(&item, requests, items, state.intake_on.get()))
        })
    });
    move || {
        progress.get().map(|p| {
            let href = p.href(&state.project.get());
            view! {
                <p class="investigation small">
                    {p.earlier.then_some("This stop was not investigated. An earlier one like it was: ")}
                    <a href=href>{p.id}</a>
                    " "{p.says}
                </p>
            }
        })
    }
}

/// What auto run will do about `item`'s stop, or has done, if it is one auto
/// run restarts. `now` is unknown until the browser's clock is read.
fn restarts_say(item: &WorkItem, now: Option<Timestamp>) -> Option<String> {
    let most = factory_core::stop::RESTART_AFTER_MINUTES.len();
    if let Some(due) = factory_core::stop::restart_due(item) {
        let minutes = (due.0 - now?.0 + 59_999).div_euclid(60_000);
        let when = match minutes {
            ..=0 => "now".to_string(),
            1 => "within a minute".to_string(),
            n => format!("in {n} minutes"),
        };
        return Some(format!(
            "Auto run starts this stage again {when} (restart {} of {most}). You can act sooner.",
            item.restarts + 1
        ));
    }
    let spent = item.auto_run
        && item.restarts as usize >= most
        && item.stop_kind()?.is_restarted_by_auto_run();
    spent.then(|| format!("Auto run started this stage again {most} times. It waits for you now."))
}

/// Says when auto run starts a stuck stage again, while its project is on it.
#[component]
pub(crate) fn Restarts(item: Memo<Option<WorkItem>>) -> impl IntoView {
    let now = rail_clock();
    let projects = LocalResource::new(crate::factory_api::auto_run_projects);
    move || {
        let on = projects.get()?.ok()?.projects;
        item.with(|i| {
            let i = i.as_ref()?;
            on.iter()
                .any(|p| p.on && p.id == i.project)
                .then(|| restarts_say(i, now.get()))?
        })
        .map(|says| view! { <p class="investigation small">{says}</p> })
    }
}

/// The repro an order waiting for the user must pass, and his say over it: he
/// can drop it or put another command in its place before he answers or sends
/// the work back. An agent cannot, so what one asks for is shown here too.
#[component]
pub(crate) fn ReproControl(item: Memo<Option<WorkItem>>) -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let shown = Memo::new(move |_| {
        item.with(|i| {
            let i = i.as_ref().filter(|i| i.repro_can_change())?;
            Some((
                i.id.to_string(),
                i.repro.clone()?,
                i.repro_by_user,
                i.repro_change_asked().cloned(),
            ))
        })
    });
    let (command, set_command) = signal(String::new());
    let change = Action::new(move |(id, change): &(String, ReproChange)| {
        let (id, change) = (id.clone(), change.clone());
        async move {
            match crate::factory_api::change_repro(id, change).await {
                Ok(item) => {
                    state.error.set(None);
                    set_command.set(String::new());
                    absorb(state, item);
                }
                Err(e) => state.error.set(Some(e.to_string())),
            }
        }
    });
    let busy = change.pending();
    move || {
        let (id, repro, by_user, asked) = shown.get()?;
        let to_replace = id.clone();
        Some(view! {
            <div class="repro-control">
                <div class="small">
                    <b>{if by_user { "The check you chose: " } else { "Repro that must pass: " }}</b>
                    <code>{repro}</code>
                </div>
                {asked.map(|asked| view! {
                    <div class="small repro-asked">
                        {match asked.command() {
                            Some(cmd) => view! {
                                <b>"The agent asks to replace it with: "</b><code>{cmd.to_string()}</code>
                            }.into_any(),
                            None => view! { <b>"The agent asks to drop it."</b> }.into_any(),
                        }}
                    </div>
                })}
                <div class="row">
                    <input
                        class="grow mono"
                        aria-label="Command to replace the repro with"
                        placeholder="Another command that must pass instead"
                        prop:value=move || command.get()
                        on:input=move |ev| set_command.set(event_target_value(&ev))
                    />
                    <button
                        class="btn sm"
                        title="The order must pass this command instead. Kept in its log as your decision."
                        disabled=move || busy.get() || command.with(|c| c.trim().is_empty())
                        on:click=move |_| {
                            let new = command.with_untracked(|c| c.trim().to_string());
                            change.dispatch((to_replace.clone(), ReproChange::Replace(new)));
                        }
                    >
                        "Replace it"
                    </button>
                    <button
                        class="btn sm"
                        title="The order no longer has to pass it. Kept in its log as your decision."
                        disabled=move || busy.get()
                        on:click=move |_| { change.dispatch((id.clone(), ReproChange::Drop)); }
                    >
                        "Drop it"
                    </button>
                </div>
            </div>
        })
    }
}

/// The ways out of a stop, as buttons, with a box for the words the ones that
/// ask for them need. One bar is for one stop: the caller draws a new one for
/// the next, and until then only the buttons follow the item.
#[component]
pub(crate) fn RemedyBar(item: Memo<Option<WorkItem>>) -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let options = Memo::new(move |_| {
        item.with(|i| i.as_ref().map(factory_core::stop::remedies))
            .unwrap_or_default()
    });
    let prompts = Memo::new(move |_| {
        options.with(|all| {
            all.iter()
                .filter_map(|o| o.asks.clone())
                .collect::<Vec<_>>()
        })
    });
    let (text, set_text) = signal(String::new());
    let act = Action::new(move |kind: &RemedyKind| {
        let kind = *kind;
        let id = item.with_untracked(|i| i.as_ref().map(|i| i.id.to_string()).unwrap_or_default());
        let words = text.get_untracked();
        async move {
            match crate::factory_api::apply_remedy(id, kind, words).await {
                Ok(item) => {
                    state.error.set(None);
                    set_text.set(String::new());
                    absorb(state, item);
                }
                Err(e) => state.error.set(Some(e.to_string())),
            }
        }
    });

    let buttons = move || {
        options
            .get()
            .into_iter()
            .map(|o| {
                let needs_words = o.asks.is_some();
                let class = if o.primary {
                    "btn sm primary"
                } else if o.kind == RemedyKind::Scrap {
                    "btn sm danger"
                } else {
                    "btn sm"
                };
                let kind = o.kind;
                let title = match &o.asks {
                    Some(asks) => format!("{} ({asks})", o.detail),
                    None => o.detail.clone(),
                };
                view! {
                    <button
                        class=class
                        title=title
                        disabled=move || {
                            act.pending().get() || (needs_words && text.with(|t| t.trim().is_empty()))
                        }
                        on:click=move |_| {
                            act.dispatch(kind);
                        }
                    >
                        {o.label}
                    </button>
                }
            })
            .collect_view()
    };

    view! {
        <div class="remedy-bar">
            <Show when=move || prompts.with(|p| !p.is_empty())>
                <textarea
                    class="verdict-note"
                    rows="2"
                    placeholder=move || prompts.with(|p| p.join(" · "))
                    prop:value=move || text.get()
                    on:input=move |ev| set_text.set(event_target_value(&ev))
                ></textarea>
            </Show>
            <div class="row wrap">{buttons}</div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use factory_core::Pipeline;

    fn stop(at: i64, kind: StopKind) -> TrailEntry {
        TrailEntry {
            at: Some(Timestamp(at)),
            stage: 0,
            kind: TrailKind::Stopped,
            note: String::new(),
            stop: Some(kind),
        }
    }

    #[test]
    fn resume_all_takes_only_the_stopped() {
        let make = |id: &str| {
            WorkItem::new(
                WorkItemId::new(id),
                CityId::new("c"),
                "x",
                Pipeline::bug_fix(),
                None,
            )
        };
        let mut stopped = make("WO-1");
        stopped.state = ItemState::Stopped {
            why: "boom".into(),
            kind: StopKind::Question,
        };
        let running = make("WO-2");
        assert_eq!(resumable(&[stopped, running]), vec!["WO-1".to_string()]);
    }

    #[test]
    fn a_stop_leads_to_what_is_looking_into_it() {
        let make = |id: &str, line: Pipeline, state: ItemState| {
            let mut i = WorkItem::new(WorkItemId::new(id), CityId::new("c"), "x", line, None);
            i.state = state;
            i
        };
        let stopped = make(
            "WO-1",
            Pipeline::bug_fix(),
            ItemState::Stopped {
                why: "boom".into(),
                kind: StopKind::Question,
            },
        );
        let request = |id: &str, item: &str, state: RequestState| -> Request {
            let mut r: Request = serde_json::from_value(serde_json::json!({
                "id": id, "project": "c", "source": "s", "kind": "agent-report",
                "title": "t", "body": "b", "trust": "trusted", "state": "Triaging",
                "investigates": { "item": item, "kind": "Question", "why": "boom" },
            }))
            .unwrap();
            r.state = state;
            r
        };
        let of = |requests: &[Request], items: &[WorkItem], on| {
            investigation_of(&stopped, requests, items, on).map(|p| (p.path, p.says))
        };

        assert_eq!(of(&[], &[], true), None);
        let (path, says) = of(&[request("RQ-1", "WO-1", RequestState::Ready)], &[], false).unwrap();
        assert_eq!(path, "/intake?request=RQ-1");
        assert!(says.contains("once intake is on"), "{says}");

        // Its own request repeats another order's, which was dispatched.
        let joined = [
            request(
                "RQ-1",
                "WO-9",
                RequestState::Dispatched {
                    item: WorkItemId::new("WO-2"),
                },
            ),
            request(
                "RQ-2",
                "WO-1",
                RequestState::Duplicate { of: "RQ-1".into() },
            ),
        ];
        let line = Pipeline::investigate;
        let running = make("WO-2", line(), ItemState::Running);
        let (path, says) = of(&joined, &[running], true).unwrap();
        assert_eq!(path, "/order/WO-2");
        assert_eq!(says, "is investigating.");
        let done = make(
            "WO-2",
            line(),
            ItemState::Done {
                note: "Found no problem: a typo.".into(),
            },
        );
        let (_, says) = of(&joined, &[done], true).unwrap();
        assert_eq!(says, "is done. Found no problem: a typo.");

        // Resumed, and stopped again for another reason: that was not looked into.
        let earlier = |item: &WorkItem, r: &Request| {
            investigation_of(item, std::slice::from_ref(r), &[], true)
                .unwrap()
                .earlier
        };
        let mut again = stopped.clone();
        let mut own = request("RQ-1", "WO-1", RequestState::Ready);
        own.received_at = Some(Timestamp(5));
        again.trail = vec![stop(9, StopKind::Question)];
        assert!(!earlier(&again, &own), "the same cause, still there");
        again.state = ItemState::Stopped {
            why: "bang".into(),
            kind: StopKind::Question,
        };
        assert!(earlier(&again, &own));

        // The same words again, when they name no cause.
        let looped = StopKind::LoopDetected;
        own.investigates.as_mut().unwrap().kind = looped;
        again.state = ItemState::Stopped {
            why: "boom".into(),
            kind: looped,
        };
        assert!(earlier(&again, &own));
        again.trail = vec![stop(4, looped)];
        assert!(!earlier(&again, &own), "filed for this very stop");
        again.trail.push(stop(9, looped));
        assert!(earlier(&again, &own));
        again.restarts = 1;
        assert!(!earlier(&again, &own), "auto run only tried it again");

        // A fix shipped, and the same thing stopped the order after it.
        let mut fixed = make(
            "WO-2",
            line(),
            ItemState::Shipped {
                commit: "c".into(),
                into: "main".into(),
            },
        );
        fixed.finished_at = Some(Timestamp(7));
        let told = |filed: i64, stopped_at: i64| {
            let mut item = stopped.clone();
            item.trail = vec![stop(stopped_at, StopKind::Question)];
            let on = RequestState::Dispatched {
                item: fixed.id.clone(),
            };
            let mut r = request("RQ-1", "WO-1", on);
            r.received_at = Some(Timestamp(filed));
            let p = investigation_of(&item, &[r], std::slice::from_ref(&fixed), true).unwrap();
            (p.earlier, p.says)
        };
        let again = "fixed the problem. This order starts again once the fix is running.";
        assert_eq!(told(5, 4), (false, again.into()));
        let (earlier, says) = told(5, 9);
        assert!(earlier && says.contains("stopped again"), "{says}");
        assert_eq!(
            told(9, 9),
            (false, again.into()),
            "joined to a fix that had already shipped"
        );

        let mut round = joined;
        round[0].state = RequestState::Duplicate { of: "RQ-2".into() };
        assert_eq!(of(&round, &[], true), None, "a loop in the record ends");
    }

    #[test]
    fn a_stuck_stage_says_when_auto_run_starts_it_again() {
        let looped = StopKind::LoopDetected;
        let mut item = WorkItem::new(
            WorkItemId::new("WO-1"),
            CityId::new("c"),
            "x",
            Pipeline::bug_fix(),
            None,
        );
        item.state = ItemState::Stopped {
            why: "bang".into(),
            kind: looped,
        };
        item.stage = 1;
        item.auto_run = true;
        item.trail = vec![stop(0, looped)];
        let says = |i: &WorkItem, now| restarts_say(i, Some(Timestamp(now))).unwrap_or_default();
        assert_eq!(restarts_say(&item, None), None);
        assert!(says(&item, 1_000).contains("within a minute (restart 1 of 3)"));
        assert!(says(&item, 60_000).contains("again now"));
        item.restarts = 1;
        assert!(says(&item, 1_000).contains("in 5 minutes (restart 2 of 3)"));
        item.restarts = 3;
        assert!(says(&item, 0).contains("It waits for you now."));
        item.auto_run = false;
        assert_eq!(says(&item, 0), "");
    }

    #[test]
    fn a_link_to_a_request_shows_the_project_it_is_on() {
        let link = |project: Option<&str>, filter: &str| {
            Progress {
                id: "RQ-1".into(),
                path: "/intake?request=RQ-1".into(),
                says: String::new(),
                project: project.map(CityId::new),
                earlier: false,
            }
            .href(&ProjectFilter::from_query(filter))
        };
        assert_eq!(link(Some("b"), "a"), "/intake?request=RQ-1&project=a,b");
        assert_eq!(link(Some("a"), "a"), "/intake?request=RQ-1&project=a");
        assert_eq!(link(Some("b"), ""), "/intake?request=RQ-1");
        assert_eq!(link(None, "a"), "/intake?request=RQ-1&project=a");
    }

    #[test]
    fn only_this_weeks_stops_are_counted_and_every_kind_is_listed() {
        let now = Timestamp(30 * DAY_MS);
        let mut item = WorkItem::new(
            WorkItemId::new("WO-1"),
            CityId::new("c"),
            "x",
            Pipeline::bug_fix(),
            None,
        );
        item.trail = vec![
            stop(now.0 - DAY_MS, StopKind::ResourceCollision),
            stop(now.0 - 2 * DAY_MS, StopKind::ResourceCollision),
            stop(now.0 - 3 * DAY_MS, StopKind::Question),
            stop(now.0 - 8 * DAY_MS, StopKind::Question),
        ];
        let counts = stop_counts(&[item], now, 7);
        assert_eq!(counts.len(), StopKind::ALL.len());
        assert_eq!(counts[0], (StopKind::ResourceCollision, 2));
        assert_eq!(counts[1], (StopKind::Question, 1));
        assert!(counts[2..].iter().all(|(_, n)| *n == 0));
    }
}
