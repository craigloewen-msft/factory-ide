//! A work order's page -- the one screen for an item, QC's packet included -- and the action bar the user decides it with.
//!
//! `/order/:id` names either a work item (`WO-7`) or, as before the factory, a
//! plan. A plan still opens its conversation; an item opens this page, which
//! embeds its run's conversation as the logbook.

use super::action_bar::{ActionBar, Drafts};
use super::andon::stopped_at;
use super::intake::{risk_class, RestartFromIntake};
use super::isolation::{is_latest, IsolationControl};
use super::items::{
    brought_up_at, check_tally, history, now_doing, outcome_of, pill_of, short_duration,
    ticking_clock, whereabouts, Decision, Stepper,
};
use super::line_control::LineControl;
use super::metrics::span;
use super::order_metrics::{model_calls, OrderMetrics};
use super::waits::Waits;
use crate::app::KingdomState;
use crate::components::conversation::ConversationOf;
use crate::components::review_report::{CommentDraft, ReviewReport};
use crate::components::terminal_view::TerminalView;
use crate::components::when::{day_lines, today, Clock, DayLine, Moments, When};
use crate::components::{Conversation, Prose};
use crate::factory_api::{ActiveCommand, ConsoleOutput, OutputSource};
use crate::unsent::UnsentBox;
use factory_core::{
    CheckOutcome, CommentPlan, ItemState, PlanId, Request, StageKind, Timestamp, TrailKind,
    WorkItem, WorkItemId,
};
use leptos::prelude::*;
use leptos_router::hooks::{use_params_map, use_query_map};

/// Whether an `/order/` id names a work item rather than a plan.
pub(crate) fn is_item_id(id: &str) -> bool {
    WorkItemId::looks_like(id)
}

#[component]
pub fn OrderPage() -> impl IntoView {
    let params = use_params_map();
    let id = Memo::new(move |_| params.with(|p| p.get("id").unwrap_or_default()));
    let item = Memo::new(move |_| is_item_id(&id.get()));
    let query = use_query_map();
    let metrics = Memo::new(move |_| query.with(|q| q.get_str("view") == Some("metrics")));
    view! {
        <Show when=move || item.get() fallback=|| view! { <Conversation/> }>
            <ItemPage id=id metrics=metrics/>
        </Show>
    }
}

/// Puts the item the server just returned into the shared list, so a screen
/// reacts at once rather than at the next poll.
pub(crate) fn absorb(state: KingdomState, item: WorkItem) {
    state
        .items
        .update(|items| match items.iter_mut().find(|i| i.id == item.id) {
            Some(slot) => *slot = item,
            None => items.push(item),
        });
}

#[component]
fn ItemPage(
    id: Memo<String>,
    /// Whether the Metrics tab is the one shown.
    #[prop(into)]
    metrics: Signal<bool>,
) -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let tab_href = move |query: &str| {
        let path = format!("/order/{}{query}", id.get());
        super::project_href(&path, &state.project.get())
    };
    let item = Memo::new(move |_| {
        let id = WorkItemId::new(id.get());
        state
            .items
            .with(|items| items.iter().find(|i| i.id == id).cloned())
    });
    let run = Memo::new(move |_| item.with(|i| i.as_ref().and_then(|i| i.run.clone())));
    let run_id = Memo::new(move |_| run.get());
    let drafts = drafts(state, item);
    let packet_at = Memo::new(move |_| metrics.get().then(|| tab_href("")));

    let status = move || {
        item.with(|i| {
            i.as_ref().map(|i| {
                let (label, tint) = pill_of(i);
                view! { <span class=format!("pill {tint}")>{label}</span> }
            })
        })
    };
    let facts = move || {
        item.get().map(|i| {
            let city = state
                .kingdom
                .with(|k| k.city(&i.project).map(|c| c.name.clone()))
                .unwrap_or_else(|| i.project.to_string());
            view! {
                <span class="faint">"\u{b7}"</span>
                <span>{city}</span>
                {i.external.clone().map(|e| view! {
                    <span class="faint">"\u{b7}"</span>
                    <a href=e.url.clone() target="_blank" rel="noopener">{e.label()}</a>
                })}
                {i.fixes.clone().map(|e| view! {
                    <span class="faint">"\u{b7}"</span>
                    <a href=e.url.clone() target="_blank" rel="noopener">
                        {format!("Fixes {}", e.label())}
                    </a>
                })}
                {i.opened.clone().map(|pr| view! {
                    <span class="faint">"\u{b7}"</span>
                    <a href=pr.url target="_blank" rel="noopener">
                        {format!("PR #{}", pr.number)}
                    </a>
                })}
            }
        })
    };
    let spent = move || {
        item.with(|i| {
            i.as_ref().map(|i| match i.cost.usd_label() {
                Some(usd) => format!("{usd} \u{b7} {}", model_calls(i.cost.requests)),
                None => model_calls(i.cost.requests),
            })
        })
    };
    // Only its parts follow the item, so an open panel stays open.
    let head = move || {
        view! {
            <div class="page-head">
                <div>
                    <h1>
                        <span class="faint">{move || id.get()}" "</span>
                        {move || item.with(|i| i.as_ref().map(|i| i.title.clone()))}
                    </h1>
                    <div class="row wrap facts">
                        {status}
                        <LineControl item=item/>
                        {facts}
                        <IsolationControl item=item/>
                        <span class="faint">"\u{b7}"</span>
                        <a class="small spent" href=move || tab_href("?view=metrics")>{spent}</a>
                    </div>
                    {move || item.with(|i| i.as_ref().map(dates))}
                </div>
            </div>
        }
    };

    view! {
        <div class="factory-page order">
            <Show
                when=move || item.with(|i| i.is_some())
                fallback=move || {
                    view! {
                        <div class="card">
                            <p class="muted">
                                {move || format!("Looking for {}\u{2026}", id.get())}
                            </p>
                        </div>
                    }
                }
            >
                <div class="item-top">
                    {head()}
                    <Stepper item=item/>
                    <ItemActions item=item drafts=drafts packet_at=packet_at/>
                </div>
                <nav class="tabs" aria-label="Work order views">
                    <a
                        href=move || tab_href("")
                        class:active=move || !metrics.get()
                        aria-current=move || (!metrics.get()).then_some("page")
                    >
                        "Work order"
                    </a>
                    <a
                        href=move || tab_href("?view=metrics")
                        class:active=move || metrics.get()
                        aria-current=move || metrics.get().then_some("page")
                    >
                        "Metrics"
                    </a>
                </nav>
                <Show when=move || metrics.get()>
                    <OrderMetrics item=item/>
                </Show>
                // Hidden rather than taken down, so that what the user has
                // typed or opened in it is there when he comes back.
                <div hidden=move || metrics.get()>
                    <div class="item-layout">
                        <div class="item-main">
                            <Packet item=item drafts=drafts/>
                        </div>
                        <ItemRail item=item/>
                    </div>
                    <details class="card logbook">
                        <summary>
                            <h2>"Logbook"</h2>
                            <span class="small muted">
                                {move || {
                                    if item.with(|i| i.as_ref().is_some_and(WorkItem::is_review_at_gate)) {
                                        "The review's conversation"
                                    } else {
                                        "The agent's full log"
                                    }
                                }}
                            </span>
                        </summary>
                        <div class="logbook-body">
                        <Show
                            when=move || run.with(|r| r.is_some())
                            fallback=|| {
                                view! {
                                    <p class="sub small">
                                        "No agent has worked on this yet. The logbook opens with its first run."
                                    </p>
                                }
                            }
                        >
                            <ConversationOf plan_id=run_id/>
                        </Show>
                        </div>
                    </details>
                </div>
            </Show>
        </div>
    }
}

/// When the order was filed and how it stands since, in one quiet line.
fn dates(item: &WorkItem) -> impl IntoView {
    let then = match &item.state {
        ItemState::Waiting(_) => brought_up_at(item).map(|at| ("With you since", at)),
        ItemState::Stopped { .. } => stopped_at(item).map(|at| ("Stopped", at)),
        state => item.finished().map(|at| (state.label(), at)),
    };
    let took = item
        .finished()
        .zip(item.created_at)
        .map(|(end, start)| format!(" \u{b7} took {}", span(Some(end.0 - start.0))));
    view! {
        <p class="small faint">
            {item.created_at.map(|at| view! { "Filed "<When at=Some(at)/> })}
            {then.map(|(what, at)| view! { " \u{b7} "{what}" "<When at=Some(at)/> })}
            {took}
        </p>
    }
}

/// The times an order went through on its way here, oldest first.
///
/// A request restarted from intake has been triaged again since, for a later
/// order, so only what came before this one was filed is about it.
fn moments(item: &WorkItem, request: Option<&Request>) -> Vec<(Timestamp, String)> {
    let before = |at: &Timestamp| item.created_at.is_none_or(|filed| *at <= filed);
    let came_in = request.and_then(|r| r.received_at).filter(before);
    let triage = request.and_then(|r| r.triage.as_ref());
    let triaged = triage.and_then(|t| Some((t.at.filter(before)?, t.says())));
    [
        came_in.map(|at| (at, "Came in".to_string())),
        triaged,
        item.created_at
            .map(|at| (at, format!("Filed on the {} line", item.filed_on()))),
        item.finished()
            .map(|at| (at, item.state.label().to_string())),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Which history the side rail shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RailTab {
    Activity,
    Traveler,
    Trail,
    Copilot,
}

/// The item's history in one bounded, tabbed rail beside the packet: long
/// logs scroll inside it instead of stretching the page.
#[component]
fn ItemRail(item: Memo<Option<WorkItem>>) -> impl IntoView {
    let running = item.get_untracked().is_some_and(|i| i.run.is_some());
    let tab = RwSignal::new(if running {
        RailTab::Activity
    } else {
        RailTab::Traveler
    });
    let button = move |t: RailTab, label: &'static str| {
        view! {
            <button
                class=move || if tab.get() == t { "rail-tab on" } else { "rail-tab" }
                on:click=move |_| tab.set(t)
            >
                {label}
            </button>
        }
    };
    view! {
            <aside class="item-rail">
                <div class="rail-tabs">
                    {button(RailTab::Activity, "Activity")}
                    {button(RailTab::Traveler, "Traveler")}
                    {button(RailTab::Trail, "Trail")}
    <Show when=move || item.with(|i| i.as_ref().is_some_and(crate::factory_api::can_discuss))>
                        {button(RailTab::Copilot, "Ask Copilot")}
                    </Show>
                </div>
                <div class="rail-body">
                    {move || match tab.get() {
                        RailTab::Activity => view! { <Activity item=item/> }.into_any(),
                        RailTab::Traveler => view! { <Traveler item=item/> }.into_any(),
                        RailTab::Trail => view! { <Trail item=item/> }.into_any(),
                        RailTab::Copilot => view! { <AskCopilot item=item/> }.into_any(),
                    }}
                </div>
            </aside>
        }
}

/// Whether the item's run has filed a pull-request review. Tracked, because an
/// item can arrive before its plan does.
fn has_findings(state: KingdomState, item: &WorkItem) -> bool {
    super::action_bar::recommended(state, item).is_some()
}

/// The decision an item waits for. The action bar is redrawn only when this
/// changes, because what the user is typing goes with it.
fn decision(item: Memo<Option<WorkItem>>) -> Memo<Option<Decision>> {
    Memo::new(move |_| item.with(|i| i.as_ref().map(Decision::of)))
}

/// What the user edits in the packet, for the action bar to send. Made afresh
/// for each decision, and for findings the agent has revised.
fn drafts(state: KingdomState, item: Memo<Option<WorkItem>>) -> Drafts {
    let card = review_card(state, item);
    let review = Memo::new(move |_| {
        let (decision, run) = card.get()?;
        let found = state
            .kingdom
            .with(|k| k.plan(&run).and_then(|p| p.pr_review.clone()))?;
        Some((decision, found))
    });
    let feedback = feedback_card(item);
    Drafts {
        comments: Memo::new(move |_| review.with(|r| Some(CommentDraft::new(&r.as_ref()?.1)))),
        feedback: Memo::new(move |_| {
            feedback.get()?;
            let plan =
                item.with_untracked(|i| Some(i.as_ref()?.feedback.as_ref()?.plan.clone()))?;
            Some(ArcRwSignal::new(plan))
        }),
    }
}

/// Where a scrapped item's request has got to since, once it was restarted, and
/// the page that shows it.
fn after_restart(item: &WorkItem, requests: &[Request]) -> Option<(String, String)> {
    use factory_core::RequestState;
    let request = requests
        .iter()
        .find(|r| Some(&r.id) == item.from_request.as_ref())?;
    match &request.state {
        RequestState::Dispatched { item: now } if now == &item.id => None,
        RequestState::Dispatched { item: now } => {
            Some((format!("Restarted as {now}"), format!("/order/{now}")))
        }
        _ => Some((
            "Its request is in intake".into(),
            format!("/intake?request={}", request.id),
        )),
    }
}

/// The colour and heading of the action bar.
fn standing(item: &WorkItem) -> (&'static str, &'static str) {
    match &item.state {
        ItemState::Waiting(g) if g.before => ("callout blue", "Waiting for your go-ahead"),
        ItemState::Waiting(_) => ("callout blue", "Waiting for your judgement"),
        ItemState::Stopped { .. } => ("callout red", "Stopped"),
        _ if item.is_blocked() => ("callout", "Blocked"),
        ItemState::Running | ItemState::Queued => ("callout green", "On the line"),
        ItemState::Shipped { .. } if item.awaiting_merge().is_some() => {
            ("callout blue", "Waiting for you to merge it")
        }
        ItemState::Shipped { .. } | ItemState::Done { .. } => ("callout green", "Finished"),
        ItemState::Scrapped { .. } => ("callout", "Scrapped"),
    }
}

/// What the user can do to an item from where it stands.
#[component]
fn ItemActions(
    item: Memo<Option<WorkItem>>,
    drafts: Drafts,
    /// See [`ActionBar`].
    packet_at: Memo<Option<String>>,
) -> impl IntoView {
    let state = expect_context::<KingdomState>();

    // Its own memo, so a new state does not close the picker.
    let waits_id = Memo::new(move |_| {
        item.with(|i| {
            i.as_ref()
                .filter(|i| !i.state.is_settled())
                .map(|i| i.id.to_string())
        })
    });

    let looks = Memo::new(move |_| item.with(|i| i.as_ref().map(standing).unwrap_or_default()));
    // Its own memo, so its question stays open while the item changes.
    let restart = Memo::new(move |_| {
        item.with(|i| {
            let i = i.as_ref()?;
            let pr = i.pull_request_number();
            let settled = i.state.is_settled();
            i.from_request
                .as_ref()
                .filter(|_| {
                    let scrapped = matches!(i.state, ItemState::Scrapped { .. });
                    !settled || ((scrapped || pr.is_some()) && is_latest(state, i))
                })
                .map(|r| (r.to_string(), i.id.to_string(), pr.filter(|_| settled)))
        })
    });
    let decision = decision(item);
    let went_on = Memo::new(move |_| {
        item.with(|i| {
            let i = i.as_ref()?;
            let scrapped = matches!(i.state, ItemState::Scrapped { .. });
            state
                .requests
                .with(|all| after_restart(i, all))
                .filter(|_| scrapped)
        })
    });

    view! {
        <div class="item-actions">
            <div class=move || looks.get().0>
                <div class="row">
                    <b>{move || looks.get().1}</b>
                    <span class="muted">{move || item.with(|i| i.as_ref().map(whereabouts))}</span>
                </div>
                {move || decision.get().map(|_| view! { <ActionBar item=item drafts=drafts packet_at=packet_at/> })}
                <div class="row wrap quiet-actions">
                    {move || restart.get().map(|(request, item, pr)| view! {
                        <RestartFromIntake request=request item=item pr=pr/>
                    })}
                    {move || went_on.get().map(|(said, path)| {
                        let href = super::project_href(&path, &state.project.get());
                        view! { <a class="small" href=href>{said}</a> }
                    })}
                    {move || waits_id.get().map(|id| view! { <Waits id=id/> })}
                </div>
            </div>
            {move || state.error.get().map(|e| view! { <div class="callout red small">{e}</div> })}
        </div>
    }
}

/// Recreate the history window and console only when navigating to another order.
#[component]
fn Activity(item: Memo<Option<WorkItem>>) -> impl IntoView {
    let id = Memo::new(move |_| item.with(|i| i.as_ref().map(|i| i.id.to_string())));
    move || id.get().map(|id| view! { <ActivityLog item=item id=id/> })
}

#[component]
fn ActivityLog(item: Memo<Option<WorkItem>>, id: String) -> impl IntoView {
    use super::items::{ActivityRow, History, INITIAL_ACTIONS, MORE_ACTIONS};
    let state = expect_context::<KingdomState>();
    let now = ticking_clock();
    let poll = Memo::new(move |_| now.get() / 2000);
    let id = StoredValue::new(id);
    let limit = RwSignal::new(INITIAL_ACTIONS);
    let active = RwSignal::new(Vec::<ActiveCommand>::new());
    let selected = RwSignal::new(None::<ActiveCommand>);
    let expanded = RwSignal::new(None::<OutputSource>);
    let busy = RwSignal::new(false);
    Effect::new(move |_| {
        let _ = poll.get();
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        leptos::task::spawn_local(async move {
            let Some(id) = id.try_get_value() else { return };
            if let Ok(commands) = crate::factory_api::active_commands(id).await {
                if active.try_with_untracked(|old| *old != commands) == Some(true) {
                    active.set(commands);
                }
            }
            busy.try_set(false);
        });
    });
    // The page opens without the runs' logs. All of them are asked for once,
    // since one read on an earlier visit may have grown, and after that only a
    // run that is new to this page. Each beat asks again for what is missing,
    // which is also what retries a request that failed.
    let missing = Memo::new(move |_| {
        let id = WorkItemId::new(id.get_value());
        state.kingdom.with(|k| {
            k.runs_of(&id)
                .filter(|p| p.log_omitted)
                .map(|p| p.id.clone())
                .collect::<Vec<_>>()
        })
    });
    let asked = RwSignal::new(false);
    let reading = RwSignal::new(false);
    Effect::new(move |_| {
        let _ = poll.get();
        let only = missing.get();
        let first = !asked.get_untracked();
        if reading.get_untracked() || (only.is_empty() && !first) {
            return;
        }
        reading.set(true);
        leptos::task::spawn_local(async move {
            let Some(id) = id.try_get_value() else { return };
            let only = (!first).then_some(only);
            if let Ok(runs) = crate::factory_api::order_runs(id, only).await {
                state.kingdom.update(|k| k.fill_logs(runs));
                asked.try_set(true);
            }
            reading.try_set(false);
        });
    });
    let current = move || {
        item.with(|i| {
            let i = i.as_ref()?;
            state
                .kingdom
                .with(|k| now_doing(i, i.run.as_ref().and_then(|p| k.plan(p)), now.get()))
                .map(|(text, _)| format!("Now: {text}"))
        })
    };
    let today = today();
    // Only the timers and console depend on the clock, not the history DOM.
    let rows = Memo::new(move |_| {
        item.with(|i| {
            let Some(i) = i else {
                return History::default();
            };
            state.kingdom.with(|k| {
                let runs: Vec<_> = k
                    .runs_of(&i.id)
                    .map(|p| {
                        (
                            p,
                            p.spawned_by
                                .as_ref()
                                .map(|_| format!("helper: {}", p.title)),
                        )
                    })
                    .collect();
                active.with(|jobs| history(i, &runs, jobs, limit.get()))
            })
        })
    });
    let watch = move |command| {
        expanded.set(None);
        selected.set(Some(command));
    };
    view! {
        <div class="card activity small">
            <h2>"Activity"</h2>
            <div class="mono now">{current}</div>
            {move || active.get().into_iter().enumerate().map(|(n, command)| {
                let label = command.label.clone();
                let source = command.source.clone();
                view! {
                    <button type="button" class="btn sm watch-command"
                        aria-pressed=move || selected.with(|s| s.as_ref().is_some_and(|c| c.source == source)).to_string()
                        on:click=move |_| watch(command.clone())>
                        <strong>{if n == 0 { "View live output" } else { "Watch" }}</strong>
                        <span class="mono">{label}</span>
                    </button>
                }
            }).collect_view()}
            {move || selected.get().map(|c| view! {
                <div class="watch-panel">
                    <div class="row wrap"><strong>{c.label}</strong>
                        <button type="button" class="btn sm ghost" on:click=move |_| selected.set(None)>"Close"</button>
                    </div>
                    <CommandOutput id=id source=c.source started=Some(c.started) poll=poll now=now/>
                </div>
            })}
            <div class="faint activity-count">{move || rows.with(|h| if missing.with(|m| !m.is_empty()) {
                "Reading the log\u{2026}".to_string()
            } else if h.total == 0 {
                "No activity yet.".to_string()
            } else {
                format!("Showing {} of {} actions · {} running", h.rows.len(), h.total, h.running)
            })}</div>
            <div class="activity-timeline mono">
                {move || {
                let rows = rows.get().rows;
                // A call recorded before calls were timed has none.
                let time = |r: &ActivityRow| (r.at > 0).then_some(Timestamp(r.at));
                let days = day_lines(rows.iter().map(time), today.get());
                rows.into_iter().zip(days).map(|(r, day)| {
                    let at = r.at;
                    let shown_at = time(&r);
                    let live = r.live;
                    let result = r.result;
                    let action = view! {
                        {r.by.map(|by| view! { <span class="faint">{by}" · "</span> })}
                        {r.what}
                    };
                    let control = match r.source {
                        Some(source) => {
                            let key = source.clone();
                            let is_open = move || expanded.with(|s| s.as_ref() == Some(&key));
                            let output = source.clone();
                            let toggle = move || {
                                if let Some(command) = active.with(|list| list.iter().find(|c| c.source == source).cloned()) {
                                    watch(command);
                                    #[cfg(feature = "hydrate")]
                                    request_animation_frame(move || {
                                        if let Some(panel) = document().query_selector(".watch-panel").ok().flatten() {
                                            panel.scroll_into_view_with_bool(false);
                                        }
                                    });
                                } else {
                                    selected.set(None);
                                    expanded.update(|open| *open = (open.as_ref() != Some(&source)).then(|| source.clone()));
                                }
                            };
                            let on_key = toggle.clone();
                            let shown = is_open.clone();
                            view! {
                                <button type="button" class="output-toggle" title="Show output"
                                    aria-expanded=move || shown().to_string() on:click=move |_| toggle()
                                    on:keydown=move |ev| if ev.key() == "Enter" {
                                        ev.prevent_default();
                                        if !ev.repeat() { on_key(); }
                                    }>
                                    <span aria-hidden="true">{let open = is_open.clone(); move || if open() { "▾ " } else { "▸ " }}</span>
                                    {action}
                                </button>
                                {move || is_open().then(|| view! {
                                    <CommandOutput id=id source=output.clone() started=None poll=poll now=now/>
                                })}
                            }.into_any()
                        }
                        None => view! { <div class="action-name">{action}</div> }.into_any(),
                    };
                    view! {
                        <DayLine day=day/>
                        <div class="activity-entry" class:live=live class:failed=r.failed>
                            <span class="faint"><Clock at=shown_at/></span>
                            <span class="result">{move || if live && at > 0 {
                                format!("running · {}", short_duration(now.get() - at))
                            } else { result.clone() }}</span>
                            {control}
                        </div>
                    }
                }).collect_view()
                }}
            </div>
            {move || rows.with(|h| (h.rows.len() < h.total).then(|| view! {
                <button type="button" class="btn sm load-more"
                    on:click=move |_| limit.update(|n| *n += MORE_ACTIONS)>"Load more"</button>
            }))}
        </div>
    }
}

#[derive(Default)]
struct ConsoleState {
    latest: Option<ConsoleOutput>,
    // The server's tail rolls forward even at a fixed scroll offset.
    paused_text: Option<String>,
    error: Option<String>,
    expired: bool,
}

impl ConsoleState {
    fn refresh(&mut self, result: Result<Option<ConsoleOutput>, ServerFnError>) {
        self.error = match result {
            Ok(Some(output)) => {
                self.latest = Some(output);
                None
            }
            Ok(None) => {
                self.expired = true;
                Some("This preview has expired.".into())
            }
            Err(e) => Some(format!("Could not read output. Retrying… {e}")),
        };
    }

    fn should_poll(&self) -> bool {
        !self.expired && self.latest.as_ref().is_none_or(|o| o.running)
    }

    fn set_following(&mut self, follow: bool) {
        if follow {
            self.paused_text = None;
        } else if self.paused_text.is_none() {
            self.paused_text = self.latest.as_ref().map(|o| o.text.clone());
        }
    }

    fn text(&self) -> &str {
        if let Some(text) = &self.paused_text {
            return text;
        }
        match &self.latest {
            Some(o) if o.text.is_empty() && !o.running => "No output.",
            Some(o) => &o.text,
            None if self.error.is_some() => "",
            None => "Loading…",
        }
    }

    fn status(&self, started: Option<i64>, now: impl FnOnce() -> i64) -> Option<String> {
        let o = self.latest.as_ref()?;
        if self.error.is_some() {
            return Some("Output is stale".into());
        }
        let start = started?;
        if !o.running {
            return Some("Finished".into());
        }
        let quiet = o.quiet_ms.map_or_else(
            || "No output yet".into(),
            |ms| format!("Last output {} ago", short_duration(ms)),
        );
        Some(format!(
            "Running {} · {quiet}",
            short_duration(now() - start)
        ))
    }
}

/// This component owns one selection. Its signals are disposed when closed
/// or switched, so a late reply cannot overwrite a different command.
#[component]
fn CommandOutput(
    id: StoredValue<String>,
    source: OutputSource,
    started: Option<i64>,
    poll: Memo<i64>,
    now: RwSignal<i64>,
) -> impl IntoView {
    let state = RwSignal::new(ConsoleState::default());
    let following = Memo::new(move |_| state.with(|s| s.paused_text.is_none()));
    let text = Memo::new(move |_| state.with(|s| s.text().to_owned()));
    let pending = RwSignal::new(false);
    let console = NodeRef::<leptos::html::Pre>::new();
    Effect::new(move |_| {
        let _ = poll.get();
        if pending.get_untracked() || !state.with_untracked(ConsoleState::should_poll) {
            return;
        }
        pending.set(true);
        let source = source.clone();
        let item = id.get_value();
        leptos::task::spawn_local(async move {
            let result = crate::factory_api::tool_output(item, source, started.is_some()).await;
            state.try_update(|s| s.refresh(result));
            pending.try_set(false);
        });
    });
    #[cfg(feature = "hydrate")]
    Effect::new(move |_| {
        text.track();
        if following.get() {
            request_animation_frame(move || {
                if following.try_get_untracked() == Some(true) {
                    if let Some(el) = console.try_get_untracked().flatten() {
                        el.set_scroll_top(el.scroll_height());
                    }
                }
            });
        }
    });
    let status = move || state.with(|s| s.status(started, || now.get()));
    view! {
        <div class="command-output">
            <div class="muted">{status}</div>
            <div role="alert">{move || state.with(|s| s.error.clone())}</div>
            <pre class="live-output mono" node_ref=console tabindex="0" on:scroll=move |_| {
                #[cfg(feature = "hydrate")]
                if let Some(el) = console.try_get_untracked().flatten() {
                    let at_bottom = el.scroll_height() - el.client_height() - el.scroll_top() <= 4;
                    if following.get_untracked() != at_bottom {
                        state.update(|s| s.set_following(at_bottom));
                    }
                }
            }>{move || text.get()}</pre>
            {move || (!following.get()).then(|| view! {
                <button type="button" class="btn sm" on:click=move |_| state.update(|s| s.set_following(true))>"Jump to latest"</button>
            })}
        </div>
    }
}

/// Ask Copilot: `agency copilot`, run in the work order's own folder and
/// network, shown in a large overlay rather than squeezed into the rail.
///
/// Nothing here moves the item or reaches its log. Hiding the overlay only
/// detaches; "End" stops copilot.
#[component]
fn AskCopilot(item: Memo<Option<WorkItem>>) -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let shown = RwSignal::new(false);
    let plan = Memo::new(move |_| item.with(|i| i.as_ref().and_then(|i| i.run.clone())));
    let isolated = move || {
        plan.with(|p| {
            p.as_ref().is_some_and(|p| {
                state
                    .kingdom
                    .with(|k| k.plan(p).is_some_and(|p| p.isolation.is_isolated()))
            })
        })
    };
    let end = Action::new(move |plan: &PlanId| {
        let plan = plan.to_string();
        async move {
            if let Err(e) = crate::api::end_copilot(plan).await {
                state.error.set(Some(e.to_string()));
            }
        }
    });
    hide_on_escape(shown);
    view! {
        <div class="ask-copilot">
            <p class="small muted">
                "Opens " <code>"agency copilot"</code>
                " in this work order's folder, so you can ask it about the change. \
                 Nothing said there changes the work order or its log."
            </p>
            <button
                class="btn primary"
                disabled=move || plan.with(|p| p.is_none())
                on:click=move |_| shown.set(true)
            >
                "Ask Copilot"
            </button>
        </div>
        {move || {
            let p = plan.get()?;
            shown.get().then(|| {
                let isolated = isolated();
                view! {
                    // A portal so the sticky rail's stacking context cannot
                    // put the page header on top of the overlay.
                    <leptos::portal::Portal>
                    <div class="copilot-sheet-backdrop" on:click=move |_| shown.set(false)></div>
                    <div class="copilot-sheet">
                        <TerminalView
                            plan=p.clone()
                            isolated=isolated
                            width=RwSignal::new(0.0)
                            focused=Signal::derive(|| true)
                            on_focus=Callback::new(move |_| shown.set(false))
                            on_close=Callback::new(move |_| {
                                if let Some(p) = plan.get_untracked() {
                                    end.dispatch(p);
                                }
                                shown.set(false);
                            })
                            copilot=true
                        />
                    </div>
                    </leptos::portal::Portal>
                }
            })
        }}
    }
}

/// Hides the overlay on Escape. Listens in the capture phase, because the
/// focused terminal stops keys before they would bubble to the window.
#[cfg(feature = "hydrate")]
fn hide_on_escape(shown: RwSignal<bool>) {
    use wasm_bindgen::{closure::Closure, JsCast as _};
    let Some(window) = web_sys::window() else {
        return;
    };
    let listener = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
        let escape = js_sys::Reflect::get(&ev, &"key".into())
            .ok()
            .and_then(|k| k.as_string())
            .is_some_and(|k| k == "Escape");
        if escape && shown.try_get_untracked() == Some(true) {
            shown.set(false);
        }
    });
    let function: js_sys::Function = listener
        .as_ref()
        .unchecked_ref::<js_sys::Function>()
        .clone();
    let _ = window.add_event_listener_with_callback_and_bool("keydown", &function, true);
    let held = StoredValue::new_local((listener, function));
    on_cleanup(move || {
        held.with_value(|(_, function)| {
            if let Some(window) = web_sys::window() {
                let _ =
                    window.remove_event_listener_with_callback_and_bool("keydown", function, true);
            }
        });
    });
}

#[cfg(not(feature = "hydrate"))]
fn hide_on_escape(_shown: RwSignal<bool>) {}

/// The screenshots at the end of a report: the ones the agent picked, or, if
/// it picked none, the last few its browser tests took -- so a change tested
/// in a browser always reaches QC with pictures of what it did.
#[component]
pub(crate) fn ReportShots(
    run: PlanId,
    picked: Vec<factory_core::Screenshot>,
    /// Whether this sits under a stage report (scope the fallback to the tests
    /// behind that report) or at the end of a plain conversation (the tests
    /// since the user last spoke).
    #[prop(default = true)]
    reported: bool,
) -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let from_tests = picked.is_empty();
    let parent = run.clone();
    let shots = Memo::new(move |_| {
        if !from_tests {
            return picked.clone();
        }
        let taken = state
            .kingdom
            .with(|k| k.latest_browser_shots(&parent, reported));
        let skip = taken.len().saturating_sub(MAX_FALLBACK_SHOTS);
        taken
            .into_iter()
            .skip(skip)
            .map(|path| factory_core::Screenshot {
                path,
                caption: String::new(),
            })
            .collect()
    });
    move || {
        let shots = shots.get();
        (!shots.is_empty()).then(|| {
            let head = if from_tests {
                "Screenshots from the browser tests"
            } else {
                "Screenshots"
            };
            let items = shots
                .into_iter()
                .map(|s| {
                    let link = crate::artifact::url(&run, &s.path);
                    let image = link.clone();
                    let alt = if s.caption.is_empty() {
                        "A screenshot of the change".to_string()
                    } else {
                        s.caption.clone()
                    };
                    view! {
                        <figure class="report-shot">
                            <a class="deed-sight" href=link target="_blank" rel="noreferrer">
                                <img src=image alt=alt/>
                            </a>
                            <figcaption class="small muted">{s.caption}</figcaption>
                        </figure>
                    }
                })
                .collect_view();
            view! {
                <div class="report-shots">
                    <div class="small muted">{head}</div>
                    <div class="report-browser-shots">{items}</div>
                </div>
            }
        })
    }
}

/// How many of the browser tests' own screenshots to show when the agent
/// picked none.
const MAX_FALLBACK_SHOTS: usize = 4;

/// What travels with the item: its request, the last report, its checks.
#[component]
fn Traveler(item: Memo<Option<WorkItem>>) -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let today = today();
    // Apart from the rest, which intake's own news must not redraw.
    let times = Memo::new(move |_| {
        item.with(|i| {
            i.as_ref().map(|i| {
                state.requests.with(|all| {
                    let from = i.from_request.as_ref();
                    moments(i, all.iter().find(|r| Some(&r.id) == from))
                })
            })
        })
        .unwrap_or_default()
    });
    view! {
        <div class="card traveler">
            <h2>"Traveler"</h2>
            {move || {
                item.get()
                    .map(|i| {
                        let run = i.run.clone();
                        let report = i.report.clone().map(|r| {
                            let stage = i.reported_by().map(|k| k.label()).unwrap_or("");
                            view! {
                                <dt>"Last report"</dt>
                                <dd>
                                    <div class="small muted">
                                        {format!("{stage}, attempt {} \u{2014} {:?}", r.attempt, r.status)}
                                    </div>
                                    <div>{r.summary.clone()}</div>
                                    {report_evidence(&r.evidence)}
                                    {run.map(|run| view! { <ReportShots run=run picked=r.screenshots.clone()/> })}
                                </dd>
                            }
                        });
                        let checks = (!i.checks.is_empty())
                            .then(|| {
                                let id = i.id.to_string();
                                view! {
                                    <dt>"Checks"</dt>
                                    <dd>
                                        <div class="small muted">
                                            {check_tally(&i).unwrap_or_default()}
                                        </div>
                                        {i
                                            .checks
                                            .iter()
                                            .map(|c| {
                                                let (mark, class) = match c.outcome {
                                                    CheckOutcome::Passed => ("\u{2713}", "ok"),
                                                    CheckOutcome::Failed => ("\u{2717}", "no"),
                                                    CheckOutcome::Skipped => ("\u{2013}", "wait"),
                                                };
                                                let log = c.log.clone().map(|name| {
                                                    view! { <CheckLog id=id.clone() name=name/> }
                                                });
                                                view! {
                                                    <div class="check">
                                                        <span class=class>{mark}</span>
                                                        <span>{c.name.clone()}</span>
                                                        <code class="small faint">{c.cmd.clone()}</code>
                                                        {log}
                                                    </div>
                                                }
                                            })
                                            .collect_view()}
                                    </dd>
                                }
                            });
                        let rework = i.rework.clone().map(|note| {
                            view! {
                                <dt>"Sent back"</dt>
                                <dd>{note}</dd>
                            }
                        });
                        let doubts = (!i.doubts.is_empty())
                            .then(|| {
                                view! {
                                    <dt>"Why it needs you"</dt>
                                    <dd>
                                        <ul class="small">
                                            {i
                                                .doubts
                                                .iter()
                                                .map(|d| view! { <li>{d.clone()}</li> })
                                                .collect_view()}
                                        </ul>
                                    </dd>
                                }
                            });
                        let merged = i.awaiting_merge().is_none();
                        let landed = i.landed.clone().filter(|_| merged).map(|l| {
                            view! {
                                <dt>"Landed"</dt>
                                <dd class="mono">{format!("{} on {}", l.commit, l.into)}</dd>
                            }
                        });
                        let outcome = outcome_of(&i, today.get()).map(|(label, tint, detail)| {
                            view! {
                                <dt>"Since shipping"</dt>
                                <dd>
                                    <span class=format!("pill {tint}")>{label}</span>
                                    " "
                                    <span class="small muted">{detail}</span>
                                </dd>
                            }
                        });
                        let verdicts = (!i.verdicts.is_empty()).then(|| {
                            view! {
                                <dt>"QC verdicts"</dt>
                                <dd class="small">
                                    {i
                                        .verdicts
                                        .iter()
                                        .enumerate()
                                        .map(|(n, v)| view! {
                                            {(n > 0).then_some(" \u{2192} ")}
                                            {v.verdict.label()}
                                            " "
                                            <span class="faint"><When at=v.at/></span>
                                        })
                                        .collect_view()}
                                </dd>
                            }
                        });
                        view! {
                            <dl class="kv">
                                <dt>"Request"</dt>
                                <dd class="request">{i.request.clone()}</dd>
                                <dt>"When"</dt>
                                <dd>{move || view! { <Moments list=times.get()/> }}</dd>
                                {outcome}
                                {verdicts}
                                {doubts}
                                {rework}
                                {report}
                                {checks}
                                {landed}
                            </dl>
                        }
                    })
            }}
        </div>
    }
}

/// A check's saved log, fetched when asked for.
#[component]
fn CheckLog(id: String, name: String) -> impl IntoView {
    let (text, set_text) = signal(None::<String>);
    let load = Action::new(move |(id, name): &(String, String)| {
        let (id, name) = (id.clone(), name.clone());
        async move {
            let body = crate::factory_api::item_log(id, name)
                .await
                .unwrap_or_else(|e| e.to_string());
            set_text.set(Some(body));
        }
    });
    let key = (id, name);
    view! {
        <button
            class="btn sm ghost right"
            on:click=move |_| {
                if text.get_untracked().is_some() {
                    set_text.set(None);
                } else {
                    load.dispatch(key.clone());
                }
            }
        >
            {move || if text.get().is_some() { "hide log" } else { "log" }}
        </button>
        {move || text.get().map(|t| view! { <pre class="check-log">{t}</pre> })}
    }
}

/// Everything that has happened to the item, newest last.
#[component]
fn Trail(item: Memo<Option<WorkItem>>) -> impl IntoView {
    let today = today();
    view! {
        <div class="card">
            <h2>"Trail"</h2>
            <div class="log">
                {move || {
                    item.get()
                        .map(|i| {
                            let days = day_lines(i.trail.iter().map(|t| t.at), today.get());
                            i.trail
                                .iter()
                                .zip(days)
                                .map(|(t, day)| {
                                    let stage = i.station_of(t).map(|k| k.label()).unwrap_or("");
                                    view! {
                                        <DayLine day=day/>
                                        <div class="ev">
                                            <span class="t"><Clock at=t.at/></span>
                                            <span class="who">{stage}</span>
                                            <span class="what">{t.note.clone()}</span>
                                        </div>
                                    }
                                })
                                .collect_view()
                        })
                }}
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::{ConsoleOutput, ConsoleState, ServerFnError};

    fn tail(first: usize, running: bool) -> ConsoleOutput {
        ConsoleOutput {
            text: (first..first + 200)
                .map(|n| format!("line {n}\n"))
                .collect(),
            running,
            quiet_ms: Some(1000),
        }
    }

    #[test]
    fn expired_preview_keeps_last_text_but_stops_polling() {
        let mut state = ConsoleState::default();
        state.refresh(Ok(Some(tail(1, true))));
        state.refresh(Ok(None));
        assert!(!state.should_poll());
        assert_eq!(state.text(), tail(1, true).text);
        assert_eq!(
            state.status(Some(0), || 5000).as_deref(),
            Some("Output is stale")
        );
        assert!(state.error.unwrap().contains("expired"));
    }

    #[test]
    fn temporary_preview_error_retries_and_recovers() {
        let mut state = ConsoleState::default();
        state.refresh(Ok(Some(tail(1, true))));
        state.refresh(Err(ServerFnError::new("offline")));
        assert!(state.should_poll());
        assert_eq!(state.text(), tail(1, true).text);
        assert_eq!(
            state.status(Some(0), || 5000).as_deref(),
            Some("Output is stale")
        );
        state.refresh(Ok(Some(tail(51, true))));
        assert!(state.error.is_none());
        assert!(state
            .status(Some(0), || 7000)
            .unwrap()
            .starts_with("Running"));
        assert_eq!(state.text(), tail(51, true).text);
    }

    #[test]
    fn paused_scrollback_survives_rollover_and_completion() {
        let mut state = ConsoleState::default();
        state.refresh(Ok(Some(tail(1, true))));
        state.set_following(false);
        state.refresh(Ok(Some(tail(51, true))));
        assert_eq!(state.text(), tail(1, true).text);
        assert!(state.should_poll());
        state.refresh(Ok(Some(tail(101, false))));
        assert!(!state.should_poll());
        assert_eq!(state.text(), tail(1, true).text);
        assert_eq!(state.status(Some(0), || 9000).as_deref(), Some("Finished"));
        state.set_following(true);
        assert_eq!(state.text(), tail(101, false).text);
    }

    /// On a screen with room to spare, the header scrolls away and the
    /// activity rail is bounded and scrolls inside; smaller screens scroll
    /// as one page (see `tests/item_page_small_screens.rs`).
    #[test]
    fn history_rail_is_bounded_and_scrolls() {
        let css = include_str!("../../../../../style/factory/_floor.scss");
        let big = &css[css
            .find("@media (min-width: 1101px) and (min-height: 900px)")
            .expect("large-screen rule")..];
        let big = &big[..big.find("\n}").unwrap()];
        let rail = &big[big.find(".item-rail {").expect("rail rule")..];
        assert!(rail.contains("max-height"), "rail has no height cap");
        assert!(rail.contains("overflow-y: auto"), "rail does not scroll");
        assert!(!big.contains(".item-top"), "the header must not be pinned");
    }

    /// The packet's action rows wrap inside the narrower main column.
    #[test]
    fn main_column_action_rows_wrap() {
        let css = include_str!("../../../../../style/factory/_floor.scss");
        let main = &css[css.find(".item-main {").expect("main rule")..];
        let main = &main[..main.find("\n}").unwrap()];
        assert!(main.contains(".proposal-actions") && main.contains("flex-wrap: wrap"));
        // The same rows inside the logbook's review card wrap too.
        let proposal = include_str!("../../../../../style/components/_proposal.scss");
        let row = &proposal[proposal.find(".proposal-actions {").unwrap()..];
        assert!(row[..row.find('}').unwrap()].contains("flex-wrap: wrap"));
    }

    /// The review's conversation sits folded at the foot of the page, not
    /// behind a link that opens it in full elsewhere.
    #[test]
    fn review_conversation_starts_folded_at_the_foot() {
        let src = include_str!("order.rs");
        let page = &src[src.find("fn ItemPage(").unwrap()..src.find("enum RailTab").unwrap()];
        assert!(page.contains("<details class=\"card logbook\">"));
        assert!(page.contains("\"The review's conversation\""));
        let packet = &src[src.find("fn ReviewPacket(").unwrap()..];
        let packet = &packet[..packet.find("\n}\n").unwrap()];
        assert!(
            !packet.contains("\"/plan/{}\""),
            "the review packet must not link away"
        );
    }

    /// Actions come before the packet, and history lives only in the rail.
    #[test]
    fn actions_lead_and_history_sits_in_the_rail() {
        let src = include_str!("order.rs");
        let page = &src[src.find("fn ItemPage(").unwrap()..src.find("enum RailTab").unwrap()];
        let actions = page.find("<ItemActions").unwrap();
        assert!(actions < page.find("<Packet").unwrap());
        assert!(!page.contains("<Traveler") && !page.contains("<Activity"));
        assert!(page.contains("<ItemRail"));
        assert!(page.contains("<details class=\"card logbook\">"));
    }
}

fn report_evidence(evidence: &[String]) -> Option<impl IntoView> {
    (!evidence.is_empty()).then(|| view! {
        <ul class="small evidence">
            {evidence.iter().map(|e| view! { <li class="mono">{e.clone()}</li> }).collect_view()}
        </ul>
    })
}

/// At the gate after implementation, lead with the result rather than the plan.
fn final_report(item: &WorkItem) -> Option<impl IntoView> {
    if !matches!(&item.state, ItemState::Waiting(g) if !g.before)
        || item.stage_kind() != Some(StageKind::Qc)
        || is_spec(item)
        || item.line.reviews_pull_request()
    {
        return None;
    }
    let summary = item.delivered()?.trim();
    let report = item.report.as_ref()?;
    let kind = item.reported_by()?;
    let review = kind == StageKind::Review;
    if summary.is_empty() || !(kind.builds() || review) {
        return None;
    }

    // Review replaces the build report, but each completed attempt left its summary.
    let built = if review {
        item.trail
            .iter()
            .rev()
            .find(|t| {
                t.kind == TrailKind::Reported && item.station_of(t).is_some_and(|k| k.builds())
            })
            .map(|t| t.note.trim())
            .filter(|s| !s.is_empty() && *s != summary)
            .map(|s| view! { <Prose text=s.to_string()/> })
    } else {
        None
    };
    Some(view! {
        <section>
            <h3>"Final report"</h3>
            {built}
            {review.then(|| view! { <h4>"Agent review"</h4> })}
            <Prose text=summary.to_string()/>
            {report_evidence(&report.evidence)}
        </section>
    })
}

/// What a work item brings to the user. It decides nothing: the action bar
/// does, and sends what he edits here.
///
/// The parts he only reads are redrawn whenever the item changes. The cards he
/// types in stand outside them, each drawn once per [`Decision`].
#[component]
fn Packet(item: Memo<Option<WorkItem>>, drafts: Drafts) -> impl IntoView {
    let state = expect_context::<KingdomState>();
    // Tracked, not read once: the item can arrive before its plan does (a
    // fresh load), and the card must appear when the findings land (WO-152).
    let has_review =
        Memo::new(move |_| item.with(|i| i.as_ref().is_some_and(|i| has_findings(state, i))));
    let review = review_card(state, item);
    let settled_note = Memo::new(move |_| {
        item.with(|i| {
            let i = i.as_ref().filter(|_| has_review.get())?;
            review_outcome(i)
        })
    });

    view! {
        <div class="card packet">
            <h2>"Packet"</h2>
            {move || item.get().map(|i| view! { <PacketLead item=i/> })}
            {move || review.get().map(|(_, run)| view! { <ReviewPacket run=run drafts=drafts/> })}
            {move || {
                settled_note.get().map(|note| view! { <p class="muted small review-settled">{note}</p> })
            }}
            {move || drafts.feedback.get().and_then(|plan| {
                let feedback = item.with_untracked(|i| i.as_ref()?.feedback.clone())?;
                Some(view! { <FeedbackAnswers feedback=feedback plan=plan/> })
            })}
            {move || item.get().map(|i| view! { <PacketFacts item=i/> })}
        </div>
    }
}

/// The run whose findings an item waits for a verdict on. None once it is given:
/// the item has left QC, and the card must not offer what it can no longer do.
fn review_card(
    state: KingdomState,
    item: Memo<Option<WorkItem>>,
) -> Memo<Option<(Decision, PlanId)>> {
    Memo::new(move |_| {
        item.with(|i| {
            let i = i.as_ref().filter(|i| i.is_review_at_gate())?;
            let run = i.run.clone().filter(|_| has_findings(state, i))?;
            Some((Decision::of(i), run))
        })
    })
}

/// The decision on its feedback an item waits for. Not the plan itself: the
/// user's edits are saved to it before a verdict, and the card must not be
/// redrawn by that.
fn feedback_card(item: Memo<Option<WorkItem>>) -> Memo<Option<Decision>> {
    Memo::new(move |_| {
        item.with(|i| {
            i.as_ref()
                .filter(|i| i.is_feedback_at_gate())
                .map(Decision::of)
        })
    })
}

/// Where a pull-request review went once its verdict was given. None before
/// that, and for any other work: its run files findings too, on itself.
fn review_outcome(item: &WorkItem) -> Option<&'static str> {
    if !item.line.reviews_pull_request() {
        return None;
    }
    let judged = item
        .line
        .stages
        .iter()
        .take(item.stage)
        .any(|s| s.kind == StageKind::Qc);
    match &item.state {
        ItemState::Shipped { .. } => Some("Approved and merged."),
        ItemState::Done { .. } => Some("This review is finished."),
        ItemState::Scrapped { .. } => Some("This review was closed."),
        _ if !judged => None,
        ItemState::Stopped { .. } => Some("Approved, but the merge stopped \u{2014} see above."),
        _ => Some("Approved \u{2014} on the line to merge. Nothing more is needed from you here."),
    }
}

/// The top of the packet: why it needs the user, and the result or proposal.
#[component]
fn PacketLead(item: WorkItem) -> impl IntoView {
    let (reasons_needed, before) = match &item.state {
        ItemState::Waiting(g) => (
            g.reasons
                .iter()
                .map(|r| factory_core::gate::without_line_rule(r))
                .filter(|r| r != factory_core::gate::WAITING)
                .collect(),
            g.before,
        ),
        _ => (Vec::new(), false),
    };
    let report = final_report(&item);
    let proposal = item.line.spec_before_gate(item.stage).is_some().then(|| {
        item.spec
            .clone()
            .unwrap_or_else(|| item.delivered().unwrap_or_default().to_string())
    });

    view! {
            {(!reasons_needed.is_empty())
                .then(|| {
                    view! {
                        <div class="callout blue small why-needed">
                            <b>{packet_heading(&item, before)}</b>
                            <ul>
                                {reasons_needed
                                    .into_iter()
                                    .map(|r| view! { <li>{r}</li> })
                                    .collect_view()}
                            </ul>
                        </div>
                    }
                })}
            {report}
            {item.awaits_issue_decision().then(|| item.issue_verdict.clone()).flatten().map(|v| view! {
                <p class="issue-advice">
                    <b>{format!("The agent recommends: {}. ", v.recommendation.advice())}</b>
                    {v.reason}
                    {item.advisory().map(|_| " A fix lands on your local branch only. It is not pushed to \
                                               GitHub: you do that when you publish the advisory.")}
                </p>
            })}
            {proposal
                .map(|text| {
                    view! {
                        <section class="proposal">
                            <h3>"The agent's proposal"</h3>
                            <p class="muted small">
                                "Nothing has been built yet. Approve it and the line runs to shipping, \
                                 stopping again only if something goes wrong; or ask for changes and \
                                 the agent revises it."
                            </p>
                            <Prose text=text class="proposal-body"/>
                        </section>
                    }
                })}
    }
}

/// The facts under it: risk, request, spec, checks and changes.
#[component]
fn PacketFacts(item: WorkItem) -> impl IntoView {
    let changes = LocalResource::new({
        let run = item.run.clone();
        move || {
            let run = run.clone();
            async move {
                match run {
                    Some(r) => crate::api::plan_changes(r.to_string()).await.ok(),
                    None => None,
                }
            }
        }
    });
    let spec = is_spec(&item);
    let spec_gate = item.line.spec_before_gate(item.stage).is_some();
    let show_spec = final_report(&item).is_none();
    let summary = item
        .delivered()
        .filter(|_| !spec_gate && show_spec)
        .map(str::to_string);
    let reasons = item.risk_reasons.clone();
    let external = item.external.clone();
    let check = item.repro.clone().map(|cmd| (cmd, repro_says(&item)));

    view! {
            <dl class="kv">
                <dt>"Risk"</dt>
                <dd>
                    <span class=risk_class(item.risk)>{item.risk.label()}</span>
                    {(!reasons.is_empty())
                        .then(|| {
                            view! {
                                <ul class="small">
                                    {reasons.iter().map(|r| view! { <li>{r.clone()}</li> }).collect_view()}
                                </ul>
                            }
                        })}
                </dd>
                {external
                    .map(|e| {
                        view! {
                            <dt>"From"</dt>
                            <dd>
                                <a href=e.url target="_blank" rel="noopener">{e.key}</a>
                            </dd>
                        }
                    })}
                <dt>"Request"</dt>
                <dd class="request">{item.request.clone()}</dd>
                {summary
                    .map(|s| {
                        let label = if spec { "Proposed plan" } else { "Delivered" };
                        view! { <dt>{label}</dt><dd class="request">{s}</dd> }
                    })}
                {item
                    .spec
                    .clone()
                    .filter(|_| !spec)
                    .map(|s| {
                        view! {
                            <dt class="kv-wide">"Spec"</dt>
                            <dd class="spec kv-wide">
                                <details open=show_spec>
                                    <summary class="small muted">"What the spec promised"</summary>
                                    <Prose text=s/>
                                </details>
                            </dd>
                        }
                    })}
                {(!item.doubts.is_empty())
                    .then(|| {
                        view! {
                            <dt>"Doubts"</dt>
                            <dd>
                                <ul class="small">
                                    {item
                                        .doubts
                                        .iter()
                                        .map(|d| view! { <li>{d.clone()}</li> })
                                        .collect_view()}
                                </ul>
                            </dd>
                        }
                    })}
                {check.map(|(cmd, says)| view! {
                    <dt>"Check"</dt>
                    <dd><code>{cmd}</code>" "<span class="muted small">{says}</span></dd>
                })}
                {(!item.retired_repros.is_empty()).then(|| view! {
                    <dt>"Dropped check"</dt>
                    <dd>
                        {item.retired_repros.iter().map(|cmd| view! {
                            <div>
                                <code>{cmd.clone()}</code>
                                " "<span class="muted small">"This command no longer has to pass. The trail says why."</span>
                            </div>
                        }).collect_view()}
                    </dd>
                })}
                {check_tally(&item).map(|t| view! { <dt>"Checks"</dt><dd>{t}</dd> })}
                <dt style:display=spec_gate.then_some("none")>"Changes"</dt>
                <dd style:display=spec_gate.then_some("none")>
                    <Suspense fallback=|| view! { <span class="muted small">"Reading\u{2026}"</span> }>
                        {move || {
                            changes
                                .get()
                                .map(|c| match c {
                                    Some(c) if !c.files.is_empty() => {
                                        view! {
                                            <ul class="small mono">
                                                {c
                                                    .files
                                                    .iter()
                                                    .map(|f| {
                                                        view! {
                                                            <li>
                                                                {f.path.clone()}
                                                                <span class="ok">{format!(" +{}", f.added)}</span>
                                                                <span class="no">{format!(" -{}", f.removed)}</span>
                                                            </li>
                                                        }
                                                    })
                                                    .collect_view()}
                                            </ul>
                                        }
                                            .into_any()
                                    }
                                    Some(c) => {
                                        view! {
                                            <span class="muted small">
                                                {c.note.unwrap_or_else(|| "No changes.".into())}
                                            </span>
                                        }
                                            .into_any()
                                    }
                                    None => {
                                        view! { <span class="muted small">"No run yet."</span> }
                                            .into_any()
                                    }
                                })
                        }}
                    </Suspense>
                </dd>
            </dl>
    }
}

/// What the command an item must pass is, in a sentence.
fn repro_says(item: &WorkItem) -> &'static str {
    if item.repro_red.is_some() {
        "This command failed before the fix and must pass after it."
    } else {
        "The work must pass this command."
    }
}

/// Whether two plans propose the same, whatever the user changed in either.
fn same_proposal(a: &[CommentPlan], b: &[CommentPlan]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(a, b)| (&a.id, a.action, &a.fix) == (&b.id, b.action, &b.fix))
}

/// The feedback on the user's own pull request, at a gate: one card per open
/// comment with what is proposed for it, its reply editable and ticked to go
/// out. The action bar sends them.
#[component]
fn FeedbackAnswers(
    feedback: factory_core::Feedback,
    plan: ArcRwSignal<Vec<CommentPlan>>,
) -> impl IntoView {
    use factory_core::FeedbackAction;
    let plan = RwSignal::from(plan);
    let proposed = StoredValue::new(feedback.plan.clone());
    let unsent = Signal::derive(move || {
        plan.with(|now| {
            if proposed.with_value(|p| p == now) {
                return String::new();
            }
            serde_json::to_string(now).unwrap_or_default()
        })
    });
    let put_back = move |held: String| {
        let Ok(kept) = serde_json::from_str::<Vec<CommentPlan>>(&held) else {
            return;
        };
        // Design may have answered again since: then these are about its old plan.
        if proposed.with_value(|p| same_proposal(p, &kept)) {
            plan.set(kept);
        }
    };
    let cards = feedback
        .plan
        .iter()
        .enumerate()
        .map(|(n, p)| {
            let open = feedback.comment(&p.id).cloned();
            let (location, author, said) = open
                .map(|c| (c.location, c.author, c.said))
                .unwrap_or_default();
            let action = p.action;
            let fix = p.fix.clone();
            view! {
                <li class="feedback-comment">
                    <div class="row">
                        <label class="small">
                            <input
                                type="checkbox"
                                prop:checked=move || plan.with(|p| p[n].post)
                                on:change=move |ev| plan.update(|p| p[n].post = event_target_checked(&ev))
                            />
                            " Send"
                        </label>
                        <b>{location}</b>
                        <span class="muted small">"by " {author}</span>
                        <span class="right"></span>
                        <span class=format!("report-verdict feedback-{}", action.key())>{action.label()}</span>
                    </div>
                    <blockquote class="feedback-said small">{said}</blockquote>
                    {(!fix.is_empty()).then(|| view! { <p class="small"><b>"Change: "</b>{fix}</p> })}
                    {(action != FeedbackAction::Resolve).then(|| view! {
                        <textarea
                            class="feedback-reply"
                            data-kept=""
                            rows="3"
                            prop:value=move || plan.with(|p| p[n].reply.clone())
                            on:input=move |ev| plan.update(|p| p[n].reply = event_target_value(&ev))
                        ></textarea>
                    })}
                    <label class="small">
                        <input
                            type="checkbox"
                            prop:checked=move || plan.with(|p| p[n].resolve)
                            on:change=move |ev| plan.update(|p| p[n].resolve = event_target_checked(&ev))
                        />
                        " Resolve the thread"
                    </label>
                </li>
            }
        })
        .collect_view();
    view! {
        <section class="feedback-decision">
            <h3>"Answers to the feedback"</h3>
            <p class="muted small">
                "Ticked answers are posted on the pull request as you, with your GitHub login. It is never approved or merged."
            </p>
            <ul class="feedback-list">{cards}</ul>
            <UnsentBox name="feedback" held=unsent put_back=put_back/>
        </section>
    }
}

/// The findings of a pull-request review waiting at QC, with the comments the
/// action bar files.
#[component]
fn ReviewPacket(run: PlanId, drafts: Drafts) -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let run = StoredValue::new(run);
    let found = Memo::new(move |_| {
        state.kingdom.with(|k| {
            k.plan(&run.get_value()).and_then(|p| {
                Some((
                    p.pr_review.clone()?,
                    p.workspace.mode.pull_request()?.clone(),
                ))
            })
        })
    });
    let discussion = Memo::new(move |_| {
        state.kingdom.with(|k| {
            k.plan(&run.get_value())
                .map(|p| (p.pr_discussion.clone(), p.pr_discussion_new.clone()))
        })
    });

    move || {
        found.get().map(|(review, pull)| {
            view! {
                <div class="review-packet">
                    <ReviewReport
                        review=review
                        plan=run.get_value()
                        pull=pull
                        comments=drafts.comments.get()
                        discussion=Signal::derive(move || discussion.get().and_then(|d| d.0))
                        new_ids=Signal::derive(move || discussion.get().map(|d| d.1).unwrap_or_default())
                    />
                </div>
            }
        })
    }
}

/// Whether the item waits at its line's Spec stage: what it brings is a plan,
/// not finished work.
fn is_spec(item: &WorkItem) -> bool {
    item.stage_kind() == Some(StageKind::Spec) || item.line.spec_before_gate(item.stage).is_some()
}

/// The heading over the reasons a packet needs the user. A spec says it is a
/// plan to approve, so it never reads like finished work.
fn packet_heading(item: &WorkItem, before: bool) -> &'static str {
    if is_spec(item) {
        "A plan to approve before anything is built:"
    } else if before {
        "Asks before it builds:"
    } else {
        "Why this needs you:"
    }
}

#[cfg(test)]
mod packet_tests {
    use super::*;
    use factory_core::{CityId, Pipeline, StageKind};

    fn at_qc(line: Pipeline, after: StageKind) -> WorkItem {
        let stage = line.stages.iter().position(|s| s.kind == after).unwrap();
        let mut item = WorkItem::new(
            WorkItemId::numbered(1),
            CityId::new("web"),
            "Fix dates",
            line,
            None,
        );
        item.stage = stage + 1;
        item.state = ItemState::Waiting(Default::default());
        item.spec = Some("Original proposal".into());
        item.report = Some(
            serde_json::from_value(serde_json::json!({
                "stage": stage, "attempt": 1, "status": "Done",
                "summary": "Fixed **dates**.", "evidence": ["212 passed", "lint skipped"]
            }))
            .unwrap(),
        );
        item
    }

    #[test]
    fn ship_qc_renders_the_result_and_evidence() {
        let item = at_qc(Pipeline::bug_fix(), StageKind::Build);
        let html = Owner::new().with(|| final_report(&item).unwrap().to_html());
        assert!(html.contains("Final report"));
        assert!(html.contains("Fixed <strong>dates</strong>"));
        assert!(html.contains("212 passed") && html.contains("lint skipped"));
        assert!(!html.contains("Original proposal"));
    }

    #[test]
    fn review_follows_only_the_latest_build_summary() {
        let mut item = at_qc(Pipeline::feature(), StageKind::Review);
        let gate = item.stage;
        item.stage = item.line.build_stage_before(gate).unwrap();
        item.log(None, TrailKind::Reported, "Old fix");
        item.log(None, TrailKind::Reported, "Revised fix");
        item.stage = gate;
        let report = item.report.as_mut().unwrap();
        report.summary = "No findings".into();
        report.evidence.clear();
        let html = Owner::new().with(|| final_report(&item).unwrap().to_html());
        assert!(html.find("Revised fix").unwrap() < html.find("Agent review").unwrap());
        assert!(html.contains("No findings"));
        assert!(!html.contains("Old fix") && !html.contains("<ul"));
    }

    #[test]
    fn only_completed_work_gets_a_final_report() {
        assert!(final_report(&at_qc(Pipeline::bug_fix(), StageKind::Spec)).is_none());
        assert!(final_report(&at_qc(Pipeline::pr_review(), StageKind::Review)).is_none());
        let mut item = at_qc(Pipeline::feature(), StageKind::Review);
        item.report.as_mut().unwrap().status = factory_core::ReportStatus::Blocked;
        assert!(final_report(&item).is_none());
        item.report = None;
        assert!(final_report(&item).is_none());
    }

    /// WO-142: once "Approve and merge" moves a pull-request review off QC, the
    /// bar must stop offering its verdict, and the packet its comments.
    #[test]
    fn approving_a_review_retires_its_actions() {
        let mut i = at_qc(Pipeline::pr_review(), StageKind::Review);
        i.run = Some(PlanId::new("mine"));
        let after = factory_core::flow::advance(
            &i,
            factory_core::flow::Event::Verdict(factory_core::Verdict::Accept),
            None,
        )
        .unwrap();
        Owner::new().with(|| {
            let page = Shown::new(i);
            page.state
                .kingdom
                .update(|k| k.plans.push(a_reviewed_run()));
            let comments = drafts(page.state, page.item).comments;
            assert!(comments.get_untracked().is_some());
            assert!(page.bar().contains("Approve and merge"));
            page.change(|i| (i.stage, i.state) = (after.stage, after.state));
            assert!(comments.get_untracked().is_none());
            assert!(!page.bar().contains("Approve and merge"));
        });
    }

    /// A feature's own review stage files findings on its run, and its packet
    /// said it was approved while its bar asked for a verdict.
    #[test]
    fn only_a_judged_pull_request_review_is_called_approved() {
        let packet = |mut item: WorkItem| {
            item.run = Some(PlanId::new("mine"));
            Owner::new().with(|| {
                let page = Shown::new(item);
                page.state
                    .kingdom
                    .update(|k| k.plans.push(a_reviewed_run()));
                provide_context(page.state);
                let (item, drafts) = (page.item, drafts(page.state, page.item));
                view! { <Packet item=item drafts=drafts/> }.to_html()
            })
        };
        let note = "review-settled";
        for (line, after) in [
            (Pipeline::feature(), StageKind::Review),
            (Pipeline::bug_fix(), StageKind::Build),
        ] {
            let mut item = at_qc(line, after);
            assert!(!packet(item.clone()).contains(note));
            item.state = ItemState::Shipped {
                commit: "abc".into(),
                into: "main".into(),
            };
            assert!(!packet(item).contains(note));
        }

        let review = at_qc(Pipeline::pr_review(), StageKind::Review);
        assert!(!packet(review.clone()).contains(note));
        let stopped = || ItemState::Stopped {
            why: "boom".into(),
            kind: factory_core::StopKind::Fault,
        };
        // Its findings are filed before its stage ends, which is no verdict.
        for state in [ItemState::Running, stopped()] {
            let mut early = review.clone();
            (early.stage, early.state) = (review.stage - 1, state);
            assert!(!packet(early).contains(note));
        }
        for (state, says) in [
            (ItemState::Running, "on the line to merge"),
            (stopped(), "the merge stopped"),
        ] {
            let mut approved = review.clone();
            (approved.stage, approved.state) = (review.stage + 1, state);
            assert!(packet(approved).contains(says));
        }
    }

    /// WO-147: the review card holds the "File comments" editor in local
    /// signals, so it must only be rebuilt when *this* plan's review or pull
    /// request changes -- not on every change to the folder. `ReviewPacket`'s
    /// lookup must therefore be a `Memo`, not a plain closure over
    /// `state.kingdom` that re-runs (and rebuilds the card) on any change.
    #[test]
    fn review_card_survives_unrelated_changes() {
        let src = include_str!("order.rs");
        let start = src.find("fn ReviewPacket(").unwrap();
        let body = &src[start..start + src[start..].find("let discussion =").unwrap()];
        assert!(
            body.contains("let found = Memo::new"),
            "ReviewPacket rebuilds the review card (closing File comments) on any change to the folder"
        );
    }

    /// WO-419: an order has one bar with its set list of actions, and nothing in
    /// the packet decides it. WO-172 asked for a review's actions together in one
    /// row; they are, in the bar.
    #[test]
    fn everything_that_decides_an_order_is_in_its_bar() {
        let qc = |line: Pipeline, after| {
            let mut i = at_qc(line, after);
            i.external = Some(factory_core::External {
                key: "issue:o/r#7".into(),
                number: 7,
                url: "https://github.com/o/r/issues/7".into(),
            });
            i.repro = Some("cargo test dates".into());
            i
        };
        let finished = qc(Pipeline::bug_fix(), StageKind::Build);
        let mut issue = qc(Pipeline::bug_fix(), StageKind::Spec);
        issue.issue_verdict = Some(factory_core::IssueVerdict {
            recommendation: factory_core::IssueRecommendation::Comment,
            reason: "It works as documented.".into(),
            comment: "Thanks".into(),
            close: false,
        });
        let mut answers = at_qc(Pipeline::pr_feedback(), StageKind::Review);
        answers.feedback = some_feedback();
        let mut review = qc(Pipeline::pr_review(), StageKind::Review);
        review.run = Some(PlanId::new("mine"));
        let mut stopped = qc(Pipeline::bug_fix(), StageKind::Build);
        stopped.state = ItemState::Stopped {
            why: "boom".into(),
            kind: factory_core::StopKind::Question,
        };
        for item in [finished, issue, answers, review, stopped] {
            Owner::new().with(|| {
                let page = Shown::new(item.clone());
                page.state
                    .kingdom
                    .update(|k| k.plans.push(a_reviewed_run()));
                let found = super::super::action_bar::recommended(page.state, &item);
                let bar = page.bar();
                let row = bar.split("action-buttons").nth(1).unwrap();
                let mut from = 0;
                for a in factory_core::actions::actions(&item, found) {
                    let at = row[from..].find(&a.button());
                    from += at.unwrap_or_else(|| panic!("{} in {row}", a.button()));
                }
                assert_eq!(bar.matches("action-buttons").count(), 1);
                assert!(!bar.contains("action-panel"), "a panel opens when asked");

                let item = page.item;
                let drafts = drafts(page.state, item);
                let packet = view! { <Packet item=item drafts=drafts/> }.to_html();
                assert!(!packet.contains("class=\"btn"), "{packet}");
                assert!(!packet.contains("proposal-actions"), "{packet}");
            });
        }
    }

    #[test]
    fn an_advisorys_packet_says_its_fix_is_not_pushed() {
        let packet = |key: &str| {
            let mut item = at_qc(Pipeline::bug_fix(), StageKind::Spec);
            item.external = Some(factory_core::External {
                key: key.into(),
                number: 0,
                url: "u".into(),
            });
            item.issue_verdict = Some(factory_core::IssueVerdict {
                recommendation: factory_core::IssueRecommendation::Fix,
                reason: "It is real.".into(),
                comment: "Thanks".into(),
                close: false,
            });
            Owner::new().with(|| view! { <PacketLead item=item/> }.to_html())
        };
        assert!(packet("advisory:o/r#GHSA-9qgv-qcqj-rh6p").contains("not pushed to"));
        let issue = packet("issue:o/r#7");
        assert!(issue.contains("It is real.") && !issue.contains("not pushed to"));
    }

    #[test]
    fn the_packet_explains_the_repro() {
        let mut item = at_qc(Pipeline::bug_fix(), StageKind::Build);
        let red = factory_core::CheckResult {
            name: "repro".into(),
            cmd: "cargo test dates".into(),
            outcome: CheckOutcome::Failed,
            log: None,
            millis: 0,
        };
        item.repro_red = Some(red);
        assert!(repro_says(&item).contains("failed before the fix"));

        // Dropped because of a note: said, and nothing asked.
        item.repro = None;
        item.repro_red = None;
        item.retired_repros = vec!["cargo test dates".into()];
        Owner::new().with(|| {
            let page = Shown::new(item);
            provide_context(page.state);
            let (item, drafts) = (page.item, drafts(page.state, page.item));
            let html = view! { <Packet item=item drafts=drafts/> }.to_html();
            assert!(html.contains("cargo test dates"), "{html}");
            assert!(html.contains("no longer has to pass"), "{html}");
        });
    }

    /// A request restarted from intake was triaged again for a later order, so
    /// the first one must not claim that triage.
    #[test]
    fn an_order_lists_only_the_times_that_led_to_it() {
        let mut item = at_qc(Pipeline::feature(), StageKind::Build);
        item.created_at = Some(Timestamp(300));
        let mut request: Request = serde_json::from_value(serde_json::json!({
            "id": "RQ-3", "project": "web", "source": "typed", "kind": "manual",
            "title": "t", "body": "b", "labels": [], "trust": "trusted",
            "state": "Triaging", "received_at": 100,
            "triage": {
                "kind": "bug", "size": "S", "risk": "Low", "confidence": 0.9,
                "line": "feature", "rationale": "Clear.", "model": "opus", "at": 200
            },
        }))
        .unwrap();
        let said = |item: &WorkItem, r: Option<&Request>| -> Vec<(i64, String)> {
            moments(item, r)
                .into_iter()
                .map(|(at, what)| (at.0, what))
                .collect()
        };
        let line = format!("Filed on the {} line", item.line.name);
        assert_eq!(
            said(&item, Some(&request)),
            [
                (100, "Came in".into()),
                (200, "Triaged by opus".into()),
                (300, line.clone())
            ]
        );

        request.triage.as_mut().unwrap().at = Some(Timestamp(500));
        item.state = ItemState::Shipped {
            commit: "abc".into(),
            into: "main".into(),
        };
        item.finished_at = Some(Timestamp(400));
        assert_eq!(
            said(&item, Some(&request)),
            [
                (100, "Came in".into()),
                (300, line.clone()),
                (400, "Shipped".into())
            ]
        );
        // Filed by hand: there is no request behind it. The line it was moved to
        // since is not the one it was filed on.
        item.line = Pipeline::bug_fix();
        assert_eq!(said(&item, None), [(300, line), (400, "Shipped".into())]);
    }

    /// One order on the page, and how often a view drawn from a memo of it is
    /// redrawn.
    struct Shown {
        state: KingdomState,
        item: Memo<Option<WorkItem>>,
    }

    impl Shown {
        fn new(item: WorkItem) -> Self {
            let state = KingdomState::new();
            let id = item.id.clone();
            state.items.set(vec![item]);
            let item = Memo::new(move |_| {
                state
                    .items
                    .with(|items| items.iter().find(|i| i.id == id).cloned())
            });
            Self { state, item }
        }

        /// The action bar as it is drawn now.
        fn bar(&self) -> String {
            provide_context(self.state);
            let (item, drafts) = (self.item, drafts(self.state, self.item));
            view! { <ActionBar item=item drafts=drafts/> }.to_html()
        }

        fn change(&self, change: impl FnOnce(&mut WorkItem)) {
            self.state.items.update(|items| change(&mut items[0]));
        }

        /// What reading it returns is how many times it has been drawn.
        fn draws<T: Clone + PartialEq + Send + Sync + 'static>(of: Memo<T>) -> Memo<usize> {
            Memo::new(move |drawn: Option<&usize>| {
                of.with(|_| ());
                drawn.map_or(1, |n| n + 1)
            })
        }
    }

    fn a_run(id: &str) -> factory_core::Plan {
        factory_core::Plan::opened(
            PlanId::new(id),
            CityId::new("web"),
            "do it",
            &factory_core::ModelChoice::new("mock", None),
            factory_core::Workspace::in_place("/tmp/web"),
            factory_core::Isolation::Shared,
        )
    }

    fn some_feedback() -> Option<factory_core::Feedback> {
        serde_json::from_value(serde_json::json!({
            "open": [{"id": "c1", "author": "sam", "said": "Why?"}],
            "plan": [{"id": "c1", "action": "reply", "reply": "Because."}]
        }))
        .unwrap()
    }

    fn a_reviewed_run() -> factory_core::Plan {
        let mut run = a_run("mine");
        run.submit_review("t", "b", factory_core::Recommendation::Discuss, Vec::new());
        run
    }

    /// WO-385: another agent speaking, or a note on the order, must not redraw
    /// the box the user is typing in. A new stop must.
    #[test]
    fn the_action_bar_is_redrawn_only_for_a_new_decision() {
        Owner::new().with(|| {
            let mut stopped = at_qc(Pipeline::bug_fix(), StageKind::Build);
            stopped.run = Some(PlanId::new("mine"));
            stopped.state = ItemState::Stopped {
                why: "boom".into(),
                kind: factory_core::StopKind::Question,
            };
            let page = Shown::new(stopped);
            let draws = Shown::draws(decision(page.item));
            assert_eq!(draws.get_untracked(), 1);

            page.state
                .kingdom
                .update(|k| k.plans.extend([a_run("mine"), a_run("another")]));
            page.change(|i| {
                i.log(None, TrailKind::Note, "You told it to wait for WO-2.");
                i.depends_on.push(factory_core::Dependency::on("WO-2"));
                i.note_usage("mock", 10, 10);
            });
            assert_eq!(draws.get_untracked(), 1);

            page.change(|i| i.log(None, TrailKind::Stopped, "boom"));
            assert_eq!(draws.get_untracked(), 2, "a second stop kept the old box");

            page.change(|i| i.state = ItemState::Running);
            assert_eq!(draws.get_untracked(), 3);
        });
    }

    /// WO-152: findings that reach the page after the order did bring up their
    /// card and their actions.
    #[test]
    fn late_findings_bring_up_their_card_and_actions() {
        Owner::new().with(|| {
            let mut review = at_qc(Pipeline::pr_review(), StageKind::Review);
            review.run = Some(PlanId::new("mine"));
            let page = Shown::new(review);
            let comments = drafts(page.state, page.item).comments;
            assert!(!page.bar().contains("File comments"));
            assert!(comments.get_untracked().is_none());
            page.state
                .kingdom
                .update(|k| k.plans.push(a_reviewed_run()));
            assert!(page.bar().contains("File comments"));
            let draft = comments.get_untracked();
            assert!(draft.is_some());
            // Another agent speaking leaves the edits alone.
            page.state
                .kingdom
                .update(|k| k.plans.push(a_run("another")));
            assert!(comments.get_untracked() == draft);
        });
    }

    /// What posts to GitHub from the packet cannot be pressed on the Metrics
    /// tab, which hides what would be posted.
    #[test]
    fn what_the_packet_holds_is_not_sent_while_it_is_hidden() {
        let bar = |item: WorkItem, filing: bool, packet_at: Option<&str>| {
            let packet_at = packet_at.map(String::from);
            Owner::new().with(|| {
                let page = Shown::new(item);
                page.state
                    .kingdom
                    .update(|k| k.plans.push(a_reviewed_run()));
                provide_context(page.state);
                let (item, drafts) = (page.item, drafts(page.state, page.item));
                if let Some(c) = drafts.comments.get_untracked() {
                    c.filing.set(filing);
                }
                view! { <ActionBar item=item drafts=drafts packet_at=packet_at/> }.to_html()
            })
        };
        let hidden = Some("/order/WO-1");
        // The tag `label` is on.
        let tag = |html: &str, label: &str| {
            let before = html.split(label).next().unwrap();
            before[before.rfind('<').unwrap()..].to_string()
        };

        let mut review = at_qc(Pipeline::pr_review(), StageKind::Review);
        review.run = Some(PlanId::new("mine"));
        assert!(bar(review.clone(), true, None).contains("action-panel"));
        let html = bar(review, true, hidden);
        assert!(!html.contains("action-panel"), "{html}");
        let file = tag(&html, "File comments");
        assert!(file.contains("href=\"/order/WO-1\""), "{file}");

        let mut design = at_qc(Pipeline::pr_feedback(), StageKind::Spec);
        design.feedback = some_feedback();
        let mut done = at_qc(Pipeline::pr_feedback(), StageKind::Review);
        done.feedback = some_feedback();
        for (item, label) in [
            (design, "Post the answers and finish"),
            (done, "Ship the fixes and post the answers"),
        ] {
            let html = bar(item.clone(), false, None);
            assert!(!tag(&html, label).contains(" disabled"), "{html}");
            assert!(!html.contains("Work order tab"), "{html}");
            let html = bar(item, false, hidden);
            assert!(tag(&html, label).contains(" disabled"), "{html}");
            assert!(html.contains("Work order tab"), "{html}");
            let rework = tag(&html, "Request changes");
            assert!(!rework.contains(" disabled"), "{rework}");
        }

        // Nothing else is held back.
        let html = bar(at_qc(Pipeline::bug_fix(), StageKind::Build), false, hidden);
        assert!(!html.contains(" disabled"), "{html}");
    }

    /// The user's edits to the answers are saved before a verdict is sent, so
    /// neither that nor a note may redraw their card. The next gate must.
    #[test]
    fn the_feedback_card_is_not_redrawn_by_its_own_save() {
        Owner::new().with(|| {
            let mut waiting = at_qc(Pipeline::bug_fix(), StageKind::Build);
            waiting.feedback = some_feedback();
            let page = Shown::new(waiting);
            let card = feedback_card(page.item);
            let draws = Shown::draws(card);
            assert!(card.get_untracked().is_some());
            assert_eq!(draws.get_untracked(), 1);
            page.change(|i| {
                i.feedback.as_mut().unwrap().plan[0].reply = "Edited.".into();
                i.log(None, TrailKind::Note, "a note");
            });
            assert_eq!(draws.get_untracked(), 1);
            page.change(|i| i.log(None, TrailKind::Gated, "Waiting for QC."));
            assert_eq!(draws.get_untracked(), 2);
        });
    }

    /// WO-55: a spec waiting at Quality control must say it is the plan to
    /// approve, not read like finished work.
    #[test]
    fn a_spec_waiting_for_review_is_called_a_plan_to_approve() {
        let line = Pipeline::built_ins()
            .into_iter()
            .find(|l| l.stages.iter().any(|s| s.kind == StageKind::Spec))
            .unwrap();
        let spec_at = line
            .stages
            .iter()
            .position(|s| s.kind == StageKind::Spec)
            .unwrap();
        let mut i = WorkItem::new(
            WorkItemId::numbered(1),
            CityId::new("web"),
            "Add x",
            line,
            None,
        );
        i.stage = spec_at;
        i.state = ItemState::Waiting(Default::default());
        assert_eq!(i.stage_kind(), Some(StageKind::Spec));
        let h = packet_heading(&i, false).to_lowercase();
        assert!(
            h.contains("plan") || h.contains("spec"),
            "heading was {h:?}"
        );
    }
}

/// WO-551: an order whose files are isolated looked like any other, and its
/// isolation could not be changed.
#[cfg(test)]
mod isolated_orders {
    use super::*;
    use crate::components::factory::{andon, items, ledger, qc};
    use factory_core::{CityId, Isolation, Pipeline, StopKind};

    const TAG: &str = "Isolated files";

    fn order(isolation: Option<Isolation>, state: ItemState) -> WorkItem {
        let mut item = WorkItem::new(
            WorkItemId::numbered(1),
            CityId::new("web"),
            "Fix dates",
            Pipeline::bug_fix(),
            None,
        );
        item.isolation = isolation;
        item.state = state;
        item
    }

    fn waiting() -> ItemState {
        ItemState::Waiting(Default::default())
    }

    fn scrapped() -> ItemState {
        ItemState::Scrapped {
            reason: "Scrapped".into(),
        }
    }

    /// What `screen` draws while `item` is the only order there is.
    fn drawn<V: IntoView>(item: &WorkItem, screen: impl FnOnce() -> V) -> String {
        Owner::new().with(|| {
            let state = KingdomState::new();
            state.items.set(vec![item.clone()]);
            provide_context(state);
            screen().into_view().to_html()
        })
    }

    fn page(item: &WorkItem) -> String {
        let id = item.id.to_string();
        drawn(
            item,
            || view! { <ItemPage id=Memo::new(move |_| id.clone()) metrics=false/> },
        )
    }

    /// Whether something the user can press has `label` on it.
    fn can_press(html: &str, label: &str) -> bool {
        ["button", "summary"].iter().any(|tag| {
            html.split(&format!("<{tag}")).skip(1).any(|rest| {
                rest.split(&format!("</{tag}>"))
                    .next()
                    .is_some_and(|inside| inside.contains(label))
            })
        })
    }

    #[test]
    fn every_list_tags_an_order_with_isolated_files() {
        let stopped = ItemState::Stopped {
            why: "boom".into(),
            kind: StopKind::Question,
        };
        let shipped = ItemState::Shipped {
            commit: "abc".into(),
            into: "main".into(),
        };
        type Screen = fn(&WorkItem) -> String;
        let screens: [(&str, ItemState, Screen); 4] = [
            ("the floor", ItemState::Running, |i| {
                let item = i.clone();
                drawn(i, || view! { <items::ItemCard item=item/> })
            }),
            ("quality control", waiting(), |i| {
                drawn(i, || view! { <qc::QcInbox/> })
            }),
            ("stopped work", stopped, |i| {
                drawn(i, || view! { <andon::AndonPage/> })
            }),
            ("the ledger", shipped, |i| {
                drawn(i, || view! { <ledger::LedgerPage/> })
            }),
        ];
        let mut untagged = Vec::new();
        for (name, state, screen) in screens {
            let sealed = screen(&order(Some(Isolation::Sealed), state.clone()));
            assert!(sealed.contains("Fix dates"), "{name} drew no order");
            if !sealed.contains(TAG) {
                untagged.push(name);
            }
            // A network of its own is the usual case, and is not tagged.
            let usual = screen(&order(None, state));
            assert!(!usual.contains(TAG), "{name} tagged shared files");
        }
        assert!(untagged.is_empty(), "no \"{TAG}\" tag on: {untagged:?}");
    }

    #[test]
    fn the_order_page_has_a_control_for_its_isolation() {
        let isolated = page(&order(Some(Isolation::Sealed), waiting()));
        assert!(isolated.contains("Fix dates"), "no order was drawn");
        assert!(can_press(&isolated, TAG), "no \"{TAG}\" control");
        let shared = page(&order(None, waiting()));
        assert!(
            can_press(&shared, "Shared files"),
            "no \"Shared files\" control"
        );
    }

    /// WO-544 was scrapped, so changing its isolation is of use only if it can
    /// then be restarted.
    #[test]
    fn a_scrapped_order_can_be_changed_and_restarted_from_its_page() {
        let mut item = order(Some(Isolation::Sealed), scrapped());
        let request: Request = serde_json::from_value(serde_json::json!({
            "id": "RQ-3", "project": "web", "source": "issues", "kind": "github-issues",
            "title": "t", "body": "b", "labels": [], "trust": "untrusted",
            "state": {"Dispatched": {"item": item.id}},
        }))
        .unwrap();
        item.from_request = Some(request.id.clone());
        let id = item.id.to_string();
        let html = drawn(&item, || {
            expect_context::<KingdomState>().requests.set(vec![request]);
            view! { <ItemPage id=Memo::new(move |_| id.clone()) metrics=false/> }
        });
        assert!(html.contains("Fix dates"), "no order was drawn");
        assert!(
            can_press(&html, "Restart from intake"),
            "a scrapped order offers no restart"
        );
        assert!(can_press(&html, TAG), "no \"{TAG}\" control");
    }
}
