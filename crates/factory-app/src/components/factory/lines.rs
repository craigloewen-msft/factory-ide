//! The lines screen: each line laid along the seven stations every line
//! walks, the model each agent station runs on, which QC gates stop, and
//! its settings.
//!
//! Lines are global settings, the same for every project: every edit is
//! written to the user's own `~/.factory/lines/<id>.toml`, copied from the
//! built-in line first if need be. The exception is auto run, chosen per
//! project: new requests there pass triage's doubts, and their orders the QC
//! gates a line would stop them at and the guard against weakened tests. A
//! stage that gets stuck is started again. So is how much testing each
//! project wants, which every stage is told as it starts.

use crate::app::KingdomState;
use crate::factory_api::LineCard;
use crate::unsent::UnsentBox;
use factory_core::flow::Station;
use factory_core::{
    CityId, Executor, GatePolicy, Isolation, ModelEffort, ModelOption, Risk, StageKind,
    TestCoverage,
};
use leptos::prelude::*;
use std::collections::BTreeMap;

#[component]
pub fn LinesPage() -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let cards = LocalResource::new(crate::factory_api::line_cards);
    let (notice, set_notice) = signal(None::<String>);
    let models = LocalResource::new(|| async {
        let options = crate::api::list_models()
            .await
            .map(|c| c.options)
            .unwrap_or_default();
        let defaults = crate::factory_api::stage_defaults()
            .await
            .unwrap_or_default();
        Models { options, defaults }
    });
    provide_context(models);
    let auto_run = RwSignal::new(AutoRunNames::new());
    let reload_models = Callback::new(move |note: String| {
        set_notice.set(Some(note));
        models.refetch();
    });
    let tester_options =
        Memo::new(move |_| models.get().map(|m| m.options.clone()).unwrap_or_default());
    let reload = Callback::new(move |note: String| {
        set_notice.set(Some(note));
        cards.refetch();
    });

    let body = move || {
        match cards.get() {
        None => view! { <p class="sub">"Reading the lines\u{2026}"</p> }.into_any(),
        Some(Err(e)) => view! { <div class="callout red">{e.to_string()}</div> }.into_any(),
        Some(Ok((cards, problems))) => {
            view! {
                {(!problems.is_empty())
                    .then(|| {
                        view! {
                            <div class="callout amber small">
                                <b>"Some line files could not be read; the factory runs without them."</b>
                                <ul>{problems.into_iter().map(|p| view! { <li class="mono">{p}</li> }).collect_view()}</ul>
                            </div>
                        }
                    })}
                {cards
                    .into_iter()
                    .map(|card| view! { <LineView card=card auto_run=auto_run reload=reload/> })
                    .collect_view()}
            }
            .into_any()
        }
    }
    };

    view! {
        <div class="factory-page lines">
            <div class="page-head">
                <div>
                    <h1>"Lines"</h1>
                    <p>
                        "Settings for the whole factory, in every project: the defaults every \
                         agent uses, the stations that override them, then the lines work runs on."
                    </p>
                </div>
                <div class="actions">
                    <crate::components::prompt_bar::BrowserTesterRow options=tester_options/>
                </div>
            </div>
            {move || state.error.get().map(|e| view! { <div class="callout red small">{e}</div> })}
            {move || notice.get().map(|n| view! { <div class="callout green small">{n}</div> })}
            <FactoryDefaults reload=reload_models/>
            <DefaultModels reload=reload_models/>
            <AutoRun on=auto_run/>
            <Coverage/>
            <section class="lines-overview">
                <h2>"Lines in use"</h2>
                <p class="sub">"Each line's stations, in the order work walks them. Hover a station for what it does."</p>
                {body}
            </section>
        </div>
    }
}

/// The models on offer and each stage kind's default, loaded once a page.
#[derive(Debug, Clone, Default)]
struct Models {
    options: Vec<ModelOption>,
    defaults: Vec<crate::factory_api::StageDefault>,
}

fn station_blurb(station: Station) -> &'static str {
    match station {
        Station::Triage => "Classifies and routes the request",
        Station::Design => "Designs the change",
        Station::DesignQc => "You approve the design, or send it back",
        Station::Build => "Builds what the design says",
        Station::AgentReview => "Another agent reviews; real findings go back to Build",
        Station::ShipQc => "You approve the result for shipping",
        Station::Ship => "Rebase, merge, watch",
    }
}

/// The names of the projects on auto run.
type AutoRunNames = BTreeMap<CityId, String>;

/// `auto_run` names the projects whose orders pass this line's gates.
fn policy_label(gate: GatePolicy, auto_run: &[String]) -> String {
    match (gate, auto_run) {
        (GatePolicy::Never, _) => "never stops".into(),
        (GatePolicy::Always, []) => "stops every item".into(),
        (GatePolicy::Always, [one]) => format!("stops, except in {one}"),
        (GatePolicy::Always, [one, two]) => format!("stops, except in {one} and {two}"),
        (GatePolicy::Always, many) => format!("stops, except in {} projects", many.len()),
    }
}

/// Which projects' new requests pass triage, Design QC and Ship QC without
/// the user.
/// `on` is the page's copy of the choice, which the lines below read too.
#[component]
fn AutoRun(on: RwSignal<AutoRunNames>) -> impl IntoView {
    let choices = LocalResource::new(crate::factory_api::auto_run_projects);
    let error = RwSignal::new(None::<String>);
    Effect::new(move |_| {
        if let Some(Ok(c)) = choices.get() {
            on.set(
                c.projects
                    .into_iter()
                    .filter(|p| p.on)
                    .map(|p| (p.id, p.name))
                    .collect(),
            );
        }
    });
    view! {
        <section class="default-models auto-run">
            <div class="auto-run-head">
                <h2>"Auto run"</h2>
                {move || {
                    let total = choices.get()?.ok()?.projects.len();
                    (total > 0).then(|| view! {
                        <span class="count">
                            {move || on.with(|s| s.len())} " of " {total}
                            {if total == 1 { " project on" } else { " projects on" }}
                        </span>
                    })
                }}
            </div>
            <p class="sub">
                "New requests in these projects start even when triage has doubts, pass Design QC \
                 and Ship QC without you, and ship on their own, even when they weaken tests. That \
                 includes problems agents report and fixes for orders that stopped, even when \
                 they came from work that read a stranger's text. Windows projects cannot isolate \
                 such work, so there only the fix for an order you let continue on this machine \
                 starts. A stage whose agent goes in circles or never reports is started again, up \
                 to three times."
            </p>
            {move || match choices.get() {
                None => view! { <p class="sub">"Reading the projects\u{2026}"</p> }.into_any(),
                Some(Err(e)) => view! { <div class="callout red small" role="alert">{e.to_string()}</div> }.into_any(),
                Some(Ok(c)) if c.projects.is_empty() => view! { <p class="sub">"No projects in this folder."</p> }.into_any(),
                Some(Ok(c)) => view! {
                    <div class="auto-run-projects">
                        {c.projects
                            .into_iter()
                            .map(|p| view! { <AutoRunBox root=c.root.clone() id=p.id name=p.name on=on error=error/> })
                            .collect_view()}
                    </div>
                    <p class="auto-run-waits">
                        <b>"Still waits for you:"</b>
                        " any other stop, requests already waiting, existing orders, approving \
                         anything tied to a pull request, a request from an untrusted source that \
                         would change code, one triage would decline, and an issue Design would \
                         answer rather than fix."
                    </p>
                }
                .into_any(),
            }}
            {move || error.get().map(|e| view! { <div class="callout red small" role="alert">{e}</div> })}
        </section>
    }
}

/// One project's checkbox. It is saved as it is ticked, and goes back to
/// what it was if that fails.
#[component]
fn AutoRunBox(
    root: String,
    id: CityId,
    name: String,
    on: RwSignal<AutoRunNames>,
    error: RwSignal<Option<String>>,
) -> impl IntoView {
    let label = name.clone();
    let mark = move |id: CityId, ticked: bool| {
        let name = name.clone();
        on.try_update(|s| {
            if ticked {
                s.insert(id, name)
            } else {
                s.remove(&id)
            }
        });
    };
    let project = id.clone();
    let unmark = mark.clone();
    let save = Action::new(move |ticked: &bool| {
        let (ticked, id) = (*ticked, project.clone());
        let mark = unmark.clone();
        let request = crate::factory_api::set_auto_run(root.clone(), id.to_string(), ticked);
        async move {
            match request.await {
                Ok(()) => {
                    error.try_set(None);
                }
                Err(e) => {
                    mark(id, !ticked);
                    error.try_set(Some(e.to_string()));
                }
            }
        }
    });
    let pending = save.pending();
    let shown = id.clone();
    view! {
        <label>
            <span>{label}</span>
            <input
                type="checkbox"
                role="switch"
                prop:checked=move || on.with(|s| s.contains_key(&shown))
                disabled=move || pending.get()
                on:change=move |ev| {
                    let ticked = event_target_checked(&ev);
                    mark(id.clone(), ticked);
                    save.dispatch(ticked);
                }
            />
        </label>
    }
}

/// How much testing each project wants.
#[component]
fn Coverage() -> impl IntoView {
    let choices = LocalResource::new(crate::factory_api::test_coverages);
    view! {
        <section class="default-models test-coverage">
            <h2>"Test coverage"</h2>
            <p class="sub">
                "How much testing agents do in each project. "<b>"Full"</b>
                " adds tests with every change, and shows a bug with a failing test before it is \
                 fixed. "<b>"Minimal"</b>
                " adds none: it checks that the project compiles and runs the checks it already \
                 has. "<b>"Custom"</b>
                " follows your own words. A change reaches running work orders at their next stage. \
                 Leaving Full drops the repro commands recorded under it. Weakening tests that \
                 already exist is still caught."
            </p>
            {move || match choices.get() {
                None => view! { <p class="sub">"Reading the projects\u{2026}"</p> }.into_any(),
                Some(Err(e)) => view! { <div class="callout red small" role="alert">{e.to_string()}</div> }.into_any(),
                Some(Ok(c)) if c.projects.is_empty() => view! { <p class="sub">"No projects in this folder."</p> }.into_any(),
                Some(Ok(c)) => c.projects
                    .into_iter()
                    .map(|p| view! { <CoverageRow root=c.root.clone() project=p/> })
                    .collect_view()
                    .into_any(),
            }}
        </section>
    }
}

/// One project's choice. Full and Minimal are saved as they are picked, and
/// Custom once its words are. The picker goes back if that fails.
#[component]
fn CoverageRow(root: String, project: crate::factory_api::ProjectCoverage) -> impl IntoView {
    let kinds = || {
        [
            TestCoverage::Full,
            TestCoverage::Minimal,
            TestCoverage::Custom(String::new()),
        ]
    };
    let words = RwSignal::new(match &project.coverage {
        TestCoverage::Custom(w) => w.clone(),
        _ => String::new(),
    });
    let picked = RwSignal::new(project.coverage.label());
    let saved = RwSignal::new(project.coverage);
    let error = RwSignal::new(None::<String>);
    let id = project.id.to_string();
    let save = Action::new(move |coverage: &TestCoverage| {
        let coverage = coverage.clone();
        let request =
            crate::factory_api::set_test_coverage(root.clone(), id.clone(), coverage.clone());
        async move {
            match request.await {
                Ok(()) => {
                    saved.try_set(coverage);
                    error.try_set(None);
                }
                Err(e) => {
                    picked.try_set(saved.get_untracked().label());
                    error.try_set(Some(e.to_string()));
                }
            }
        }
    });
    let pending = save.pending();
    let custom = move || picked.get() == TestCoverage::Custom(String::new()).label();
    let typed = move || TestCoverage::Custom(words.with(|w| w.trim().to_string()));
    let label = format!("Test coverage for {}", project.name);
    let words_label = format!("What testing {} wants", project.name);
    view! {
        <div class="coverage-row">
            <span class="kind">{project.name}</span>
            <select
                class="stage-model"
                aria-label=label
                prop:value=move || picked.get()
                disabled=move || pending.get()
                on:change=move |ev| {
                    let value = event_target_value(&ev);
                    let Some(kind) = kinds().into_iter().find(|k| k.label() == value) else {
                        return;
                    };
                    picked.set(kind.label());
                    if !matches!(kind, TestCoverage::Custom(_)) {
                        save.dispatch(kind);
                    }
                }
            >
                {kinds().map(|k| {
                    let l = k.label();
                    view! { <option value=l selected=l == picked.get_untracked()>{l}</option> }
                }).collect_view()}
            </select>
            <Show when=custom>
                <div class="coverage-words">
                    <textarea
                        rows="3"
                        aria-label=words_label.clone()
                        placeholder="For example: only check that it compiles, with cargo build --workspace --locked"
                        prop:value=move || words.get()
                        on:input=move |ev| words.set(event_target_value(&ev))
                    ></textarea>
                    <div class="row">
                        <button
                            class="btn sm primary"
                            disabled=move || {
                                pending.get() || words.with(|w| w.trim().is_empty()) || typed() == saved.get()
                            }
                            on:click=move |_| { save.dispatch(typed()); }
                        >
                            "Save"
                        </button>
                        <span class="faint small">
                            {move || if typed() == saved.get() {
                                "Saved.".to_string()
                            } else {
                                format!("Not saved yet; {} still applies.", saved.with(|s| s.label()))
                            }}
                        </span>
                    </div>
                </div>
            </Show>
            {move || error.get().map(|e| view! { <div class="callout red small" role="alert">{e}</div> })}
        </div>
    }
}

/// The run's own model and reasoning level: what every agent station runs on
/// unless a station override below says otherwise.
#[component]
fn FactoryDefaults(reload: Callback<String>) -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let models = expect_context::<LocalResource<Models>>();
    let prefs =
        LocalResource::new(|| async { crate::api::load_preferences().await.unwrap_or_default() });
    let save = Action::new(move |change: &(Option<String>, Option<String>)| {
        let change = change.clone();
        async move {
            let mut p = crate::api::load_preferences().await.unwrap_or_default();
            if let Some(m) = change.0 {
                p.model = (!m.is_empty()).then_some(m);
                p.effort = None;
            }
            if let Some(e) = change.1 {
                p.effort = (!e.is_empty()).then_some(e);
            }
            p.project = None;
            match crate::api::save_preferences(p.clone()).await {
                Ok(()) => {
                    state.error.set(None);
                    state.sync_model(&p);
                    prefs.refetch();
                    reload.run("Factory default saved.".to_string());
                }
                Err(e) => state.error.set(Some(e.to_string())),
            }
        }
    });
    view! {
        <section class="default-models factory-defaults">
            <h2>"Factory defaults"</h2>
            <p class="sub">"The model and reasoning every agent uses, unless a station says otherwise."</p>
            {move || {
                let m = models.get().unwrap_or_default();
                let p = prefs.get().unwrap_or_default();
                let chosen = p.model.clone().unwrap_or_default();
                let effort = p.effort.as_deref().and_then(ModelEffort::from_wire);
                let ids: Vec<String> = m.options.iter().filter(|o| o.can_act).map(|o| o.id.clone()).collect();
                let unavailable = !chosen.is_empty() && !ids.contains(&chosen);
                let levels = levels_for(&m, Some(chosen.clone()).filter(|c| !c.is_empty()), effort);
                view! {
                    <div class="default-model-row">
                        <span class="kind">"Every agent"</span>
                        <select class="stage-model" on:change=move |ev| { save.dispatch((Some(event_target_value(&ev)), None)); }>
                            <option value="" selected=chosen.is_empty()>"Recommended"</option>
                            {unavailable.then(|| view! {
                                <option value=chosen.clone() selected disabled>{format!("{chosen} (unavailable)")}</option>
                            })}
                            {ids.into_iter().map(|id| {
                                let on = id == chosen;
                                view! { <option value=id.clone() selected=on>{id.clone()}</option> }
                            }).collect_view()}
                        </select>
                        <EffortPick levels=levels effort=effort on_pick=Callback::new(move |e: Option<ModelEffort>| {
                            save.dispatch((None, Some(e.map(|e| e.wire_name().to_string()).unwrap_or_default())));
                        })/>
                    </div>
                }
            }}
        </section>
    }
}

/// The reasoning levels to offer for `model`, or for any model if unknown,
/// keeping `current` even when the model does not list it.
fn levels_for(m: &Models, model: Option<String>, current: Option<ModelEffort>) -> Vec<ModelEffort> {
    let mut levels = match model {
        Some(id) => m
            .options
            .iter()
            .find(|o| o.id == id)
            .map(|o| o.efforts.clone())
            .unwrap_or_default(),
        None => ModelEffort::ALL.to_vec(),
    };
    if let Some(e) = current {
        if !levels.contains(&e) {
            levels.push(e);
        }
    }
    levels
}

/// A reasoning-level picker; the empty choice is the model's own default.
#[component]
fn EffortPick(
    levels: Vec<ModelEffort>,
    effort: Option<ModelEffort>,
    on_pick: Callback<Option<ModelEffort>>,
) -> impl IntoView {
    view! {
        <select
            class="stage-effort"
            title="How hard the model reasons"
            on:change=move |ev| on_pick.run(ModelEffort::from_wire(&event_target_value(&ev)))
        >
            <option value="" selected=effort.is_none()>"Reasoning: default"</option>
            {levels
                .into_iter()
                .map(|e| {
                    let on = Some(e) == effort;
                    view! { <option value=e.wire_name() selected=on>{format!("Reasoning: {}", e.wire_name())}</option> }
                })
                .collect_view()}
        </select>
    }
}

/// One line in the overview: its stations in order, with what each does.
#[component]
fn LineView(
    card: LineCard,
    auto_run: RwSignal<AutoRunNames>,
    reload: Callback<String>,
) -> impl IntoView {
    let line = card.line.clone();
    // Auto run never approves work tied to a pull request.
    let own_work = !line.needs_pull_request();
    let investigates = line.investigates();
    let track = Station::ALL
        .into_iter()
        .filter_map(|station| {
            let here: Vec<usize> = (0..line.stages.len())
                .filter(|&i| Station::of_line_stage(&line, i) == Some(station))
                .collect();
            if here.is_empty() {
                return None;
            }
            let stages: Vec<_> = here.iter().map(|&i| line.stages[i].clone()).collect();
            // What an investigation proposes stops whatever the gate says,
            // unless auto run passes it.
            let always_stops = investigates && station == Station::DesignQc;
            let note = move || {
                let auto: Vec<String> = if own_work {
                    auto_run.with(|s| s.values().cloned().collect())
                } else {
                    Vec::new()
                };
                stages
                    .iter()
                    .map(|s| match s.kind.executor() {
                        Executor::Gate if always_stops => policy_label(GatePolicy::Always, &auto),
                        Executor::Gate => policy_label(s.gate, &auto),
                        _ => s.kind.label().to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            Some(view! {
                <span class="line-step" class:gate=station.is_gate() title=station_blurb(station)>
                    <b>{station.label()}</b>
                    {move || {
                        let note = note();
                        (note != station.label()).then(|| view! { <span class="tiny muted">{format!(" {note}")}</span> })
                    }}
                </span>
            })
        })
        .collect::<Vec<_>>();
    let n = track.len();
    let track = track
        .into_iter()
        .enumerate()
        .map(|(i, v)| view! { {v} {(i + 1 < n).then(|| view! { <span class="faint">" \u{2192} "</span> })} })
        .collect_view();

    view! {
        <div class="card line-card">
            <div class="row line-head">
                <h3>{line.name.clone()}</h3>
                {(!line.accepts.is_empty())
                    .then(|| view! { <span class="small muted">{format!("takes {}", line.accepts.join(", "))}</span> })}
                <span class="right small muted">{format!("{} on the line now", card.in_flight)}</span>
            </div>
            <div class="line-track small">{track}</div>
            <details class="line-more">
                <summary class="small muted">"Settings"</summary>
                <Settings card=card.clone() reload=reload/>
                <RawEditor card=card reload=reload/>
            </details>
        </div>
    }
}

/// The model each kind of agent station runs on when a line names none,
/// for every project, with a picker to change it. Kept in the user's profile.
#[component]
fn DefaultModels(reload: Callback<String>) -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let reset = Action::new(move |kind: &StageKind| {
        let kind = *kind;
        async move {
            match crate::factory_api::reset_stage_default(kind).await {
                Ok(()) => {
                    state.error.set(None);
                    reload.run(format!("{} now uses the factory defaults.", kind.label()));
                }
                Err(e) => state.error.set(Some(e.to_string())),
            }
        }
    });
    let set_effort = Action::new(move |(kind, effort): &(StageKind, Option<ModelEffort>)| {
        let (kind, effort) = (*kind, *effort);
        async move {
            match crate::factory_api::set_stage_default_effort(kind, effort).await {
                Ok(()) => {
                    state.error.set(None);
                    let what = effort.map_or("the inherited level", |e| e.wire_name());
                    reload.run(format!("{} now reasons at {what}.", kind.label()));
                }
                Err(e) => state.error.set(Some(e.to_string())),
            }
        }
    });
    let models = expect_context::<LocalResource<Models>>();
    let set = Action::new(move |(kind, model): &(StageKind, String)| {
        let (kind, model) = (*kind, model.clone());
        async move {
            match crate::factory_api::set_stage_default(kind, model.clone()).await {
                Ok(()) => {
                    state.error.set(None);
                    let what = if model.is_empty() {
                        "the factory setting".to_string()
                    } else {
                        model
                    };
                    reload.run(format!("{} now defaults to {what}.", kind.label()));
                }
                Err(e) => state.error.set(Some(e.to_string())),
            }
        }
    });
    view! {
        <section class="default-models">
            <h2>"Station overrides"</h2>
            <p class="sub">
                "Pick a model or reasoning level for one kind of station; it wins over the \
                 factory defaults on every line."
            </p>
            {move || {
                let m = models.get().unwrap_or_default();
                let m2 = m.clone();
                let ids: Vec<String> = m
                    .options
                    .iter()
                    .filter(|o| o.can_act)
                    .map(|o| o.id.clone())
                    .collect();
                m.defaults
                    .clone()
                    .into_iter()
                    .map(|d| {
                        let kind = d.kind;
                        let chosen = d.chosen.clone().unwrap_or_default();
                        let label = if d.from_profile { "Factory" } else { "Recommended" };
                        let inherited = format!("{label} ({})", d.inherited);
                        let now = if !chosen.is_empty() && chosen != d.model {
                            format!("Using {} instead", d.model)
                        } else {
                            d.model.clone()
                        };
                        let mut ids = ids.clone();
                        if !chosen.is_empty() && !ids.contains(&chosen) {
                            ids.push(chosen.clone());
                        }
                        let custom = !chosen.is_empty() || d.effort.is_some();
                        view! {
                            <div class="default-model-row">
                                <span class="kind">{kind.label()}</span>
                                <select
                                    class="stage-model"
                                    title="The model this kind of station runs on by default"
                                    on:change=move |ev| {
                                        set.dispatch((kind, event_target_value(&ev)));
                                    }
                                >
                                    <option value="" selected=chosen.is_empty()>{inherited}</option>
                                    {ids
                                        .into_iter()
                                        .map(|id| {
                                            let on = id == chosen;
                                            view! { <option value=id.clone() selected=on>{id.clone()}</option> }
                                        })
                                        .collect_view()}
                                </select>
                                <EffortPick
                                    levels=levels_for(&m2, Some(d.model.clone()), d.effort)
                                    effort=d.effort
                                    on_pick=Callback::new(move |e| { set_effort.dispatch((kind, e)); })
                                />
                                <span class="now mono">{now}</span>
                                {custom.then(|| view! {
                                    <button class="btn sm" on:click=move |_| { reset.dispatch(kind); }>
                                        "Reset"
                                    </button>
                                })}
                            </div>
                        }
                    })
                    .collect_view()
            }}
        </section>
    }
}

fn isolation_key(i: Isolation) -> &'static str {
    match i {
        Isolation::Shared => "shared",
        Isolation::Isolated => "isolated",
        Isolation::Sealed => "sealed",
    }
}

fn risk_key(r: Risk) -> &'static str {
    match r {
        Risk::Low => "low",
        Risk::Medium => "med",
        Risk::High => "high",
    }
}

/// The few settings worth a form. Anything else is in the file below it.
#[component]
fn Settings(card: LineCard, reload: Callback<String>) -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let line = card.line.clone();
    let opt = |x: Option<String>| x.unwrap_or_default();
    let start: Vec<(&'static str, String)> = vec![
        ("wip", opt(line.wip.map(|w| w.to_string()))),
        ("repair_loops", line.repair_loops.to_string()),
        ("isolation", isolation_key(line.isolation).to_string()),
        ("auto_dispatch", risk_key(line.auto_dispatch).to_string()),
        ("budget.usd", opt(line.budget.usd.map(|u| u.to_string()))),
        (
            "budget.wall_minutes",
            opt(line.budget.wall_minutes.map(|m| m.to_string())),
        ),
    ];
    let fields: Vec<(&'static str, RwSignal<String>)> = start
        .iter()
        .map(|(k, v)| (*k, RwSignal::new(v.clone())))
        .collect();
    let field = {
        let fields = fields.clone();
        move |key: &str| {
            fields
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, s)| *s)
                .unwrap()
        }
    };
    let start = StoredValue::new(start);
    let fields = StoredValue::new(fields);
    let (saved, set_saved) = signal(None::<&'static str>);

    let edits = move || -> Vec<(String, String)> {
        fields.with_value(|fields| {
            start.with_value(|start| {
                fields
                    .iter()
                    .zip(start)
                    .map(|((k, now), (_, was))| (k, now.get().trim().to_string(), was))
                    .filter(|(_, now, was)| now != *was)
                    .map(|(k, now, _)| (k.to_string(), now))
                    .collect()
            })
        })
    };
    let unsent = Signal::derive(move || {
        let edits = edits();
        if edits.is_empty() {
            return String::new();
        }
        serde_json::to_string(&edits).unwrap_or_default()
    });
    let put_back = move |held: String| {
        let kept: Vec<(String, String)> = serde_json::from_str(&held).unwrap_or_default();
        fields.with_value(|fields| {
            for (key, value) in kept {
                if let Some((_, field)) = fields.iter().find(|(k, _)| *k == key) {
                    field.set(value);
                }
            }
        });
    };

    let save = Action::new(move |line: &String| {
        let edits = untrack(edits);
        let line = line.clone();
        async move {
            if edits.is_empty() {
                set_saved.set(Some("Nothing changed."));
                return;
            }
            match crate::factory_api::set_line_fields(line.clone(), edits).await {
                Ok(_) => {
                    state.error.set(None);
                    reload.run(format!("Settings written to ~/.factory/lines/{line}.toml."));
                }
                Err(e) => state.error.set(Some(e.to_string())),
            }
        }
    });

    let isolation = field("isolation");
    let dispatch = field("auto_dispatch");
    let number = move |key: &'static str, label: &'static str, hint: &'static str| {
        let s = field(key);
        view! {
            <label>
                <span>{label}</span>
                <input
                    inputmode="decimal"
                    data-kept=""
                    placeholder=hint
                    prop:value=move || s.get()
                    on:input=move |ev| s.set(event_target_value(&ev))
                />
            </label>
        }
    };
    let key = line.id.clone();

    view! {
        <form class="line-settings" on:submit=move |ev| {
            ev.prevent_default();
            save.dispatch(key.clone());
        }>
            <UnsentBox name=format!("settings-{}", line.id) held=unsent put_back=put_back/>
            {number("wip", "Most at once", "no limit")}
            {number("repair_loops", "Repair attempts", "3")}
            <label>
                <span title="Project settings on Plant override this unless the line requires isolated files.">"Line isolation"</span>
                <select on:change=move |ev| isolation.set(event_target_value(&ev))>
                    {[("shared", "Shared files and network"), ("isolated", "Shared files, isolated network"), ("sealed", "Require isolated files and network")]
                        .into_iter()
                        .map(|(k, label)| view! { <option value=k selected=move || isolation.get() == k>{label}</option> })
                        .collect_view()}
                </select>
            </label>
            <label>
                <span>"Starts unasked up to"</span>
                <select on:change=move |ev| dispatch.set(event_target_value(&ev))>
                    {[("low", "Low risk"), ("med", "Medium risk"), ("high", "High risk")]
                        .into_iter()
                        .map(|(k, label)| view! { <option value=k selected=move || dispatch.get() == k>{label}</option> })
                        .collect_view()}
                </select>
            </label>
            {number("budget.usd", "Budget, $ per item", "none")}
            {number("budget.wall_minutes", "Budget, minutes per item", "none")}
            <div class="row">
                <button class="btn sm primary" type="submit" disabled=move || save.pending().get()>
                    "Save settings"
                </button>
                <span class="tiny faint">{move || saved.get()}</span>
            </div>
        </form>
    }
}

/// The line file itself, for anything the form does not cover.
#[component]
fn RawEditor(card: LineCard, reload: Callback<String>) -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let text = RwSignal::new(card.raw.clone());
    let save = Action::new(move |line: &String| {
        let line = line.clone();
        let body = text.get_untracked();
        async move {
            match crate::factory_api::save_line_raw(line.clone(), body).await {
                Ok(_) => {
                    state.error.set(None);
                    reload.run(format!("Wrote ~/.factory/lines/{line}.toml."));
                }
                Err(e) => state.error.set(Some(e.to_string())),
            }
        }
    });
    let key = card.line.id.clone();
    let heading = if card.own_file {
        "Edit the file"
    } else {
        "Edit the file (saving keeps your own copy, for every project)"
    };

    view! {
        <details class="raw-line">
            <summary class="small">{heading}</summary>
            <textarea
                class="mono"
                name=card.line.id.clone()
                rows="18"
                spellcheck="false"
                prop:value=move || text.get()
                on:input=move |ev| text.set(event_target_value(&ev))
            ></textarea>
            <div class="row">
                <button
                    class="btn sm"
                    disabled=move || save.pending().get()
                    on:click=move |_| {
                        save.dispatch(key.clone());
                    }
                >
                    "Save file"
                </button>
            </div>
        </details>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gate_names_the_projects_that_pass_it() {
        let names = ["docs", "site", "tools"].map(String::from);
        let label = |n: usize| policy_label(GatePolicy::Always, &names[..n]);
        assert_eq!(label(0), "stops every item");
        assert_eq!(label(1), "stops, except in docs");
        assert_eq!(label(2), "stops, except in docs and site");
        assert_eq!(label(3), "stops, except in 3 projects");
        assert_eq!(policy_label(GatePolicy::Never, &names), "never stops");
    }
}
