//! The plant: what the machine is carrying and who holds what.
//!
//! Load and memory, the factory's run slots, every lease -- ports, check
//! seats, merge queues -- with its holders and who queues behind them, and how
//! each line's work is walled off. The shared containers a project declares
//! are on the resources screen, linked from here.

use super::project_href;
use crate::app::KingdomState;
use factory_core::{Isolation, LeaseMode, Leased, PlantStatus, ProjectIsolation};
use leptos::prelude::*;

const POLL_MS: u64 = 3_000;

fn percent(share: f32) -> String {
    format!("{:.0}%", (share * 100.0).clamp(0.0, 999.0))
}

fn meter_class(share: f32) -> &'static str {
    if share >= 0.9 {
        "bar red"
    } else if share >= 0.7 {
        "bar"
    } else {
        "bar green"
    }
}

/// What a lease is, in words: a port, the check seats, a project's queue.
pub(crate) fn describe(lease: &Leased) -> String {
    let r = &lease.resource;
    if let Some(port) = r.strip_prefix("tcp:") {
        format!("Port {port}")
    } else if let Some(project) = r.strip_prefix("merge:") {
        format!("Merge queue · {project}")
    } else if r == "seat:checks" {
        "Check seats".to_string()
    } else {
        r.clone()
    }
}

#[component]
pub fn PlantPage() -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let status = LocalResource::new(move || {
        let project = state.project.get().to_query();
        crate::unsent::in_background(async move { crate::factory_api::plant_status(project).await })
    });

    #[cfg(feature = "hydrate")]
    if let Ok(handle) = set_interval_with_handle(
        move || status.refetch(),
        std::time::Duration::from_millis(POLL_MS),
    ) {
        on_cleanup(move || handle.clear());
    }
    #[cfg(not(feature = "hydrate"))]
    let _ = POLL_MS;

    // Polling replaces the meters, not the form under the user's cursor.
    let defaults = Memo::new(move |previous: Option<&(String, Vec<ProjectIsolation>)>| {
        status.with(|value| match value {
            Some(Ok(p)) => (p.root.clone(), p.projects.clone()),
            None => previous.cloned().unwrap_or_default(),
            Some(Err(_)) => Default::default(),
        })
    });
    let lines = Memo::new(move |_| {
        status.with(|value| {
            value
                .as_ref()
                .and_then(|r| r.as_ref().ok())
                .map(|p| p.lines.clone())
                .unwrap_or_default()
        })
    });
    let body = move || {
        let Some(result) = status.get() else {
            return view! { <p class="sub">"Reading the plant…"</p> }.into_any();
        };
        match result {
            Err(e) => view! { <div class="callout red">{e.to_string()}</div> }.into_any(),
            Ok(plant) => view! { <Plant plant=plant/> }.into_any(),
        }
    };

    view! {
        <div class="factory-page plant">
            <div class="page-head">
                <div>
                    <h1>"Plant & resources"</h1>
                    <p>
                        "Choose how new work runs and see what this machine is carrying."
                    </p>
                </div>
                <div class="actions">
                    <a class="btn" href=move || project_href("/resources", &state.project.get())>
                        "Shared services →"
                    </a>
                </div>
            </div>
            <Show when=move || defaults.with(|(_, rows)| !rows.is_empty())>
                <div class="card isolation-defaults">
                    <h2>"Project defaults"</h2>
                    <p class="small sub">"Changes apply to new work only. Queued and active work keeps its settings."</p>
                    <div class="plant-scroll">
                        <table class="t small">
                            <thead><tr><th>"Project"</th><th>"Filesystem"</th><th>"Network"</th><th>"Source"</th><th>"Actions"</th></tr></thead>
                            <For each=move || {
                                let (root, rows) = defaults.get();
                                rows.into_iter().map(move |row| (root.clone(), row))
                            } key=|key| key.clone() let:entry>
                                <ProjectRow root=entry.0 project=entry.1 refresh=move || status.refetch()/>
                            </For>
                        </table>
                    </div>
                    <p class="sub small">"Shared files allow access to the host filesystem, not a shared worktree. An isolated network gives each run its own ports, process list and /tmp, not an internet block."</p>
                    <details>
                        <summary class="small">"Line settings & ports"{move || lines.with(|ls| {
                            let n = ls.iter().filter(|l| l.isolation != Isolation::PROJECT_DEFAULT).count();
                            if n == 0 { String::new() } else { format!(" · {n} with different isolation") }
                        })}</summary>
                        <p class="small sub">"Custom project settings override line defaults. Lines requiring isolated files and untrusted builds always use isolated files and networking."</p>
                        <table class="t small">
                            <thead><tr><th>"Line"</th><th>"Filesystem"</th><th>"Network"</th><th>"Ports"</th></tr></thead>
                            <tbody>{move || lines.get().into_iter().map(|l| view! {
                                <tr><td>{l.line}</td><td>{if l.isolation.is_sealed() { "Isolated (required)" } else { "Shared" }}</td>
                                    <td>{label(l.isolation.is_isolated())}</td>
                                    <td>{if l.ports.is_empty() { "—".into() } else { l.ports.iter().map(u16::to_string).collect::<Vec<_>>().join(", ") }}</td>
                                </tr>
                            }).collect_view()}</tbody>
                        </table>
                    </details>
                </div>
            </Show>
            <super::update::UpdateSwitch/>
            {body}
        </div>
    }
}

#[component]
fn Plant(plant: PlantStatus) -> impl IntoView {
    let m = &plant.machine;
    let cpu = m.cpu_pressure();
    let mem = m.memory_used();
    let slots = if plant.slots_total == 0 {
        0.0
    } else {
        plant.slots_used as f32 / plant.slots_total as f32
    };
    let general = if plant.general_slots_total == 0 {
        0.0
    } else {
        plant.general_slots_used as f32 / plant.general_slots_total as f32
    };
    let leases = plant.leases.clone();
    let runs = plant.runs;

    view! {
        <div class="grid g4">
            <div class="kpi">
                <div class="label">"CPU"</div>
                <div class="value">{percent(cpu)}</div>
                <div class=meter_class(cpu)><i style=format!("width:{}", percent(cpu.min(1.0)))></i></div>
                <div class="tiny faint">
                    {format!("load {:.2} {:.2} {:.2} on {} cores", m.load[0], m.load[1], m.load[2], m.cpus)}
                </div>
            </div>
            <div class="kpi">
                <div class="label">"Memory"</div>
                <div class="value">{percent(mem)}</div>
                <div class=meter_class(mem)><i style=format!("width:{}", percent(mem))></i></div>
                <div class="tiny faint">
                    {format!(
                        "{:.1} of {:.1} GiB free",
                        m.mem_available_kb as f64 / 1_048_576.0,
                        m.mem_total_kb as f64 / 1_048_576.0,
                    )}
                </div>
            </div>
            <div class="kpi">
                <div class="label">"Agent slots"</div>
                <div class="value">{format!("{} / {}", plant.slots_used, plant.slots_total)}</div>
                <div class=meter_class(slots)><i style=format!("width:{}", percent(slots))></i></div>
                <div class="tiny faint">"Agents working at once; the rest queue."</div>
            </div>
            <div class="kpi">
                <div class="label">"General slots"</div>
                <div class="value">{format!("{} / {}", plant.general_slots_used, plant.general_slots_total)}</div>
                <div class=meter_class(general)><i style=format!("width:{}", percent(general))></i></div>
                <div class="tiny faint">"Checks, builds and ships running at once, with no agent."</div>
            </div>
        </div>
        {plant.namespaces_problem.clone().map(|p| view! {
            <div class="callout">
                <b>"No network of its own here. "</b>{p}
                " Work that collides over a port can only wait its turn."
            </div>
        })}
        <div class="grid g2">
            <div class="card plant-scroll">
                <h2>"Active work"</h2>
                {if runs.is_empty() {
                    view! { <p class="sub small">"No active runs for these projects."</p> }.into_any()
                } else {
                    view! {
                        <table class="t small">
                            <thead><tr><th>"Project"</th><th>"Run"</th><th>"Filesystem"</th><th>"Network"</th></tr></thead>
                            <tbody>{runs.into_iter().map(|r| {
                                let (href, name) = match r.order {
                                    Some(id) => (format!("/order/{id}"), id.to_string()),
                                    None => (format!("/plan/{}", r.plan), r.plan.to_string()),
                                };
                                view! {
                                    <tr><td>{r.project}</td><td><a href=href>{name}</a>
                                        {r.reason.map(|why| view! { <div class="difference tiny">"Different · "{why}</div> })}</td>
                                        <td>{label(r.isolation.is_sealed())}</td><td>{label(r.isolation.is_isolated())}</td>
                                    </tr>
                                }
                            }).collect_view()}</tbody>
                        </table>
                    }.into_any()
                }}
            </div>
            <div class="card">
                <h2>"Leases"</h2>
                <Show
                    when={
                        let empty = leases.is_empty();
                        move || !empty
                    }
                    fallback=|| view! { <p class="sub small">"Nothing is held. Every port, seat and queue is free."</p> }
                >
                    <table class="t small leases">
                        <tr>
                            <th>"Resource"</th>
                            <th>"Held by"</th>
                            <th>"Waiting"</th>
                        </tr>
                        {leases
                            .iter()
                            .map(|l| {
                                let seats = match l.mode {
                                    LeaseMode::Exclusive => String::new(),
                                    LeaseMode::Counted(n) => format!(" ({} of {n})", l.holders.len()),
                                };
                                let held = l.holders.iter().map(|h| h.holder.clone()).collect::<Vec<_>>().join(", ");
                                let waiting = l.waiting.iter().map(|h| h.holder.clone()).collect::<Vec<_>>().join(", ");
                                let contested = !l.waiting.is_empty();
                                view! {
                                    <tr class:contested=contested>
                                        <td>{describe(l)}<span class="faint">{seats}</span></td>
                                        <td>{held}</td>
                                        <td class:red=contested>{if contested { waiting } else { "—".to_string() }}</td>
                                    </tr>
                                }
                            })
                            .collect_view()}
                    </table>
                </Show>
            </div>
        </div>
    }
}

fn label(isolated: bool) -> &'static str {
    if isolated {
        "Isolated"
    } else {
        "Shared"
    }
}

#[component]
fn ProjectRow(
    root: String,
    project: ProjectIsolation,
    refresh: impl Fn() + Copy + Send + Sync + 'static,
) -> impl IntoView {
    if project.id.is_windows() {
        return view! {
            <tbody>
                <tr>
                    <td><b>{project.name}</b></td>
                    <td>{label(false)}</td>
                    <td>{label(false)}</td>
                    <td><span class="pill">"Fixed"</span></td>
                    <td class="sub">{Isolation::WINDOWS_WHY}</td>
                </tr>
            </tbody>
        }
        .into_any();
    }
    let initial = project.choice.unwrap_or(Isolation::PROJECT_DEFAULT);
    let custom = project.choice.is_some();
    let editing = RwSignal::new(false);
    let mode = RwSignal::new(initial);
    let error = RwSignal::new(None::<String>);
    let save = Action::new(move |choice: &Option<Isolation>| {
        let request = crate::factory_api::set_project_isolation(
            root.clone(),
            project.id.to_string(),
            *choice,
        );
        async move {
            match request.await {
                Ok(()) => {
                    refresh();
                }
                Err(e) => {
                    error.try_set(Some(e.to_string()));
                }
            }
        }
    });
    let pending = save.pending();
    let sealed = move || mode.get().is_sealed();
    view! {
        <tbody>
            <tr>
                <td><b>{project.name}</b></td>
                <td>
                    <Show when=move || editing.get() fallback=move || label(initial.is_sealed())>
                        <select aria-label="Filesystem" disabled=move || pending.get()
                            on:change=move |ev| mode.set(if event_target_value(&ev) == "isolated" { Isolation::Sealed } else { Isolation::Isolated })>
                            <option value="shared" selected=move || !sealed()>"Shared"</option>
                            <option value="isolated" selected=sealed>"Isolated"</option>
                        </select>
                    </Show>
                </td>
                <td>
                    <Show when=move || editing.get() fallback=move || label(initial.is_isolated())>
                        <select aria-label="Network" disabled=move || pending.get() || sealed()
                            on:change=move |ev| mode.set(if event_target_value(&ev) == "isolated" { Isolation::Isolated } else { Isolation::Shared })>
                            <option value="shared" prop:selected=move || !mode.get().is_isolated()>"Shared"</option>
                            <option value="isolated" prop:selected=move || mode.get().is_isolated()>"Isolated"</option>
                        </select>
                    </Show>
                </td>
                <td><span class="pill" class:blue=custom>{if custom { "Custom" } else { "Default" }}</span></td>
                <td><div class="row wrap">
                    <Show when=move || !editing.get()>
                        <button class="btn sm" disabled=move || pending.get() on:click=move |_| {error.set(None); editing.set(true);}>"Edit"</button>
                        {custom.then(|| view! {
                            <button class="btn sm ghost" disabled=move || pending.get() on:click=move |_| {error.set(None); save.dispatch(None);}>"Reset to default"</button>
                        })}
                    </Show>
                    <Show when=move || editing.get()>
                        <button class="btn sm primary" disabled=move || pending.get() || Some(mode.get()) == project.choice
                            on:click=move |_| {error.set(None); save.dispatch(Some(mode.get()));}>"Save"</button>
                        <button class="btn sm" disabled=move || pending.get() on:click=move |_| {mode.set(initial); error.set(None); editing.set(false);}>"Cancel"</button>
                    </Show>
                    {move || pending.get().then_some("Saving…")}
                </div></td>
            </tr>
            <Show when=move || editing.get() && sealed()>
                <tr><td colspan="5" class="sub">"An isolated filesystem requires an isolated network. Choose shared files to enable shared networking."</td></tr>
            </Show>
            {move || error.get().map(|why| view! { <tr><td colspan="5" class="red" role="alert">{why}</td></tr> })}
        </tbody>
    }
    .into_any()
}
