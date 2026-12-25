//! Choosing what a work order or request waits for before it starts.

use super::order::{absorb, is_item_id};
use super::project_href;
use crate::app::KingdomState;
use factory_core::dependency::{self, Standing};
use factory_core::{CityId, Dependency, DependencyEnd, Request, WorkItem};
use leptos::prelude::*;

/// Open work `waiter` could wait for, as id and label: `project`'s own first,
/// then the newest first. Leaves out anything already waiting for `waiter`.
pub(crate) fn choices(
    state: KingdomState,
    project: Option<&CityId>,
    waiter: &str,
) -> Vec<(String, String)> {
    let mut all: Vec<(bool, u64, String, String)> = Vec::new();
    state.items.with(|items| {
        state.requests.with(|requests| {
            let open = items
                .iter()
                .filter(|i| !i.state.is_settled())
                .map(|i| (&i.project, i.id.number(), i.id.to_string(), &i.title))
                .chain(
                    requests
                        .iter()
                        .filter(|r| r.state.is_open())
                        .map(|r| (&r.project, r.id.number(), r.id.to_string(), &r.title)),
                );
            for (at, number, id, title) in open {
                if dependency::leads_to(&id, waiter, items, requests) {
                    continue;
                }
                let elsewhere = project != Some(at);
                let place = if elsewhere {
                    let name = state.kingdom.with(|k| k.city(at).map(|c| c.name.clone()));
                    format!(" ({})", name.unwrap_or_else(|| at.to_string()))
                } else {
                    String::new()
                };
                let label = format!("{id} {title}{place}");
                all.push((elsewhere, number.unwrap_or(0), id, label));
            }
        })
    });
    all.sort_by_key(|(elsewhere, n, ..)| (*elsewhere, std::cmp::Reverse(*n)));
    all.into_iter().map(|(_, _, id, l)| (id, l)).collect()
}

/// `open` with what is picked kept in it: a request is dispatched, and work
/// finishes, while the user is still writing.
pub(crate) fn with_picked(
    state: KingdomState,
    mut open: Vec<(String, String)>,
    picked: &str,
) -> Vec<(String, String)> {
    if !picked.is_empty() && !open.iter().any(|(id, _)| id == picked) {
        let label = state
            .items
            .with(|items| state.requests.with(|rs| label_now(picked, items, rs)));
        open.insert(0, (picked.to_string(), label));
    }
    open
}

/// What `on`, which is no longer open work itself, has become.
fn label_now(on: &str, items: &[WorkItem], requests: &[Request]) -> String {
    match dependency::standing(&Dependency::on(on), items, requests, None) {
        Standing::Waiting(note) => note,
        Standing::Met { .. } => format!("{on}, finished"),
        Standing::Lost(why) => why,
    }
}

/// Keeps `select` on what `picked` says, which must track the options too. Once
/// the user has picked, the browser keeps the *place* he picked when they
/// change; and a choice made before they load has nothing to show yet.
pub(crate) fn keep_shown(
    select: NodeRef<leptos::html::Select>,
    picked: impl Fn() -> String + 'static,
) {
    Effect::new(move |_| {
        let picked = picked();
        request_animation_frame(move || {
            if let Some(select) = select.try_get_untracked().flatten() {
                if select.value() != picked {
                    select.set_value(&picked);
                }
            }
        });
    });
}

/// A list of work to pick one from, with `none` for picking nothing.
#[component]
pub(crate) fn WorkPicker(
    choices: Memo<Vec<(String, String)>>,
    picked: RwSignal<String>,
    none: &'static str,
) -> impl IntoView {
    let select = NodeRef::new();
    keep_shown(select, move || {
        choices.track();
        picked.get()
    });
    view! {
        <select
            node_ref=select
            class="work-picker"
            aria-label="Start after"
            title="It is triaged now, and starts once this has finished"
            prop:value=move || picked.get()
            on:change=move |ev| picked.set(event_target_value(&ev))
        >
            <option value="">{none}</option>
            {move || {
                choices
                    .get()
                    .into_iter()
                    .map(|(id, label)| {
                        let selected = picked.get_untracked() == id;
                        view! { <option value=id selected=selected>{label}</option> }
                    })
                    .collect_view()
            }}
        </select>
    }
}

/// What the work order or request `id` waits for, with controls to change it.
#[component]
pub(crate) fn Waits(#[prop(into)] id: String) -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let id = StoredValue::new(id);
    let is_item = is_item_id(&id.get_value());
    // Both the project and the waits, from whichever list holds it.
    let of = Memo::new(move |_| {
        id.with_value(|id| {
            if is_item {
                state.items.with(|all| {
                    all.iter()
                        .find(|i| i.id.as_str() == id)
                        .map(|i| (i.project.clone(), i.depends_on.clone()))
                })
            } else {
                state.requests.with(|all| {
                    all.iter()
                        .find(|r| r.id.as_str() == id)
                        .map(|r| (r.project.clone(), r.depends_on.clone()))
                })
            }
        })
    });
    let waits = Memo::new(move |_| of.get().map(|(_, d)| d).unwrap_or_default());
    let open = move || -> Vec<String> {
        waits.with(|all| {
            all.iter()
                .filter(|d| d.is_open())
                .map(|d| d.on.clone())
                .collect()
        })
    };
    let blocked = Memo::new(move |_| {
        state.items.with(|all| {
            id.with_value(|id| all.iter().any(|i| i.id.as_str() == id && i.is_blocked()))
        })
    });
    let choices = Memo::new(move |_| {
        let project = of.get().map(|(p, _)| p);
        let taken = open();
        let mut all = id.with_value(|id| choices(state, project.as_ref(), id));
        all.retain(|(id, _)| !taken.contains(id));
        all
    });

    let set = Action::new(move |after: &Vec<String>| {
        let after = after.clone();
        let id = id.get_value();
        async move {
            if let Err(e) = crate::factory_api::set_dependencies(id.clone(), after).await {
                state.error.set(Some(e.to_string()));
                return;
            }
            state.error.set(None);
            if is_item {
                if let Ok(item) = crate::factory_api::get_item(id).await {
                    absorb(state, item);
                }
            } else if let Ok((requests, _)) = crate::factory_api::list_requests().await {
                state.requests.set(requests);
            }
        }
    });
    // Picking one adds it at once.
    let picked = RwSignal::new(String::new());
    Effect::new(move |_| {
        let on = picked.get();
        if !on.is_empty() {
            let mut after = open_untracked(waits);
            after.push(on);
            set.dispatch(after);
            picked.set(String::new());
        }
    });

    let row = move |dep: Dependency| {
        let href = target(&dep).map(|h| project_href(&h, &state.project.get_untracked()));
        let on = dep.on.clone();
        let (text, tint) = match &dep.ended {
            None if is_item => (dep.describe().to_string(), ""),
            None => (dep.on.clone(), ""),
            Some(DependencyEnd::Met { .. }) => (format!("{} finished", dep.on), "ok"),
            Some(DependencyEnd::Skipped) => (format!("Went on without {}", dep.on), "faint"),
            Some(DependencyEnd::Lost { why }) => (why.clone(), "faint"),
        };
        view! {
            <li class=tint>
                <a href=href>{text}</a>
                {dep.is_open().then(|| view! {
                    <button
                        class="btn sm ghost"
                        title=format!("Stop waiting for {on}")
                        aria-label=format!("Stop waiting for {on}")
                        disabled=move || set.pending().get()
                        on:click=move |_| {
                            let mut after = open_untracked(waits);
                            after.retain(|o| *o != on);
                            set.dispatch(after);
                        }
                    >
                        "\u{2715}"
                    </button>
                })}
            </li>
        }
    };

    view! {
        <div class="waits small">
            <span class="muted">{if is_item { "Waits for" } else { "Start after" }}</span>
            <ul>{move || waits.get().into_iter().map(row).collect_view()}</ul>
            <WorkPicker choices=choices picked=picked none="Add a work order\u{2026}"/>
            // A stopped order goes on by its remedy, not by this.
            <Show when=move || blocked.get()>
                <button
                    class="btn sm"
                    title="Start without waiting for anything"
                    disabled=move || set.pending().get()
                    on:click=move |_| {
                        set.dispatch(Vec::new());
                    }
                >
                    "Continue now"
                </button>
            </Show>
        </div>
    }
}

fn open_untracked(waits: Memo<Vec<Dependency>>) -> Vec<String> {
    waits.with_untracked(|all| {
        all.iter()
            .filter(|d| d.is_open())
            .map(|d| d.on.clone())
            .collect()
    })
}

/// The page of what `dep` waits for.
fn target(dep: &Dependency) -> Option<String> {
    let id = &dep.on;
    Some(if is_item_id(id) {
        format!("/order/{id}")
    } else {
        format!("/intake?request={id}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use factory_core::{ItemState, Pipeline, WorkItemId};

    #[test]
    fn a_pick_that_moved_on_says_what_it_is_now() {
        let mut item = WorkItem::new(
            WorkItemId::numbered(1),
            CityId::new("p"),
            "x",
            Pipeline::feature(),
            None,
        );
        let label = |i: &WorkItem| label_now("WO-1", std::slice::from_ref(i), &[]);
        assert!(label(&item).starts_with("WO-1, queued"));
        item.state = ItemState::Done { note: "x".into() };
        assert_eq!(label(&item), "WO-1, finished");
        item.state = ItemState::Scrapped {
            reason: "no".into(),
        };
        assert_eq!(label(&item), "WO-1 was scrapped: no");
    }
}
