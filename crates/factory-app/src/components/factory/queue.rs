//! The queue: every unfinished work order in the order the line takes them,
//! split by the slot each waits for (an agent or a general slot), with the
//! size of each pool, which the user can change, and buttons to move an order
//! to the front, up, down or to the back.

use super::items::{filtered, pill_of, whereabouts};
use super::project_href;
use crate::app::KingdomState;
use factory_core::queue::{lanes, Move};
use factory_core::work::SlotKind;
use factory_core::{ItemState, WorkItem};
use leptos::prelude::*;

const POLL_MS: u64 = 3_000;

#[component]
pub fn QueuePage() -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let status = LocalResource::new(move || {
        state.items.track();
        crate::unsent::in_background(async move {
            crate::factory_api::plant_status(String::new()).await.ok()
        })
    });
    // A running order sits in the lane of the slot it holds now, which
    // follows what its agent is waiting on: the model, or a tool call.
    let split = Memo::new(move |_| {
        let holding = status
            .get()
            .flatten()
            .map(|p| p.holding)
            .unwrap_or_default();
        lanes(&filtered(state), &holding)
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
    let pool = move |kind: SlotKind| {
        status.get().flatten().map(|p| match kind {
            SlotKind::Agent => (p.slots_used, p.slots_total),
            SlotKind::General => (p.general_slots_used, p.general_slots_total),
        })
    };
    let shift = Action::new(move |(id, motion): &(String, Move)| {
        let (id, motion) = (id.clone(), *motion);
        async move {
            match crate::factory_api::move_in_queue(id, motion).await {
                Ok(items) => {
                    state.error.set(None);
                    state.items.set(items);
                }
                Err(e) => state.error.set(Some(e.to_string())),
            }
        }
    });
    let resize = Action::new(move |(kind, n): &(SlotKind, usize)| {
        let (kind, n) = (*kind, *n);
        async move {
            match crate::factory_api::set_slot_cap(kind, n).await {
                Ok(_) => {
                    state.error.set(None);
                    status.refetch();
                }
                Err(e) => state.error.set(Some(e.to_string())),
            }
        }
    });

    view! {
        <div class="factory-page queue">
            <div class="page-head">
                <div>
                    <h1>"Queue"</h1>
                    <p>
                        "Every unfinished work order, in the order the line takes them, split by \
                         the slot it waits for. Move one up to have it start sooner when a slot frees."
                    </p>
                </div>
            </div>
            {move || state.error.get().map(|e| view! { <div class="callout red small">{e}</div> })}
            <div class="grid g2 queue-pools">
                <PoolCard kind=SlotKind::Agent title="Agent slots"
                    pool=Signal::derive(move || pool(SlotKind::Agent))
                    waiting=Signal::derive(move || split.with(|l| waiting(&l.agent)))
                    resize=resize/>
                <PoolCard kind=SlotKind::General title="General slots"
                    pool=Signal::derive(move || pool(SlotKind::General))
                    waiting=Signal::derive(move || split.with(|l| waiting(&l.general)))
                    resize=resize/>
            </div>
            <Lane title="Waiting for an agent" rows=Signal::derive(move || split.get().agent) shift=shift/>
            <Lane title="Waiting for a general slot" rows=Signal::derive(move || split.get().general) shift=shift/>
            <Lane title="Not waiting for a slot" rows=Signal::derive(move || split.get().other) shift=shift/>
        </div>
    }
}

/// How many of `rows` are waiting rather than already holding a slot.
fn waiting(rows: &[WorkItem]) -> usize {
    rows.iter().filter(|i| !is_running(i)).count()
}

fn is_running(item: &WorkItem) -> bool {
    matches!(item.state, ItemState::Running)
}

#[component]
fn PoolCard(
    kind: SlotKind,
    title: &'static str,
    pool: Signal<Option<(usize, usize)>>,
    waiting: Signal<usize>,
    resize: Action<(SlotKind, usize), ()>,
) -> impl IntoView {
    let draft = RwSignal::new(String::new());
    let (lo, hi, field_id) = match kind {
        SlotKind::Agent => (1, 32, "agent-slots-max"),
        SlotKind::General => (1, 64, "general-slots-max"),
    };
    let save = move || {
        if let Ok(n) = draft.get_untracked().trim().parse::<usize>() {
            resize.dispatch((kind, n));
            draft.set(String::new());
        }
    };
    view! {
        <div class="kpi pool">
            <div class="label">{title}</div>
            <div class="value">
                {move || match pool.get() {
                    Some((used, total)) => format!("{used} / {total} in use"),
                    None => "\u{2026}".to_string(),
                }}
            </div>
            <div class="small muted">{move || format!("{} waiting", waiting.get())}</div>
            <div class="pool-size">
                <label class="small muted" for=field_id>"Max slots"</label>
                <input id=field_id class="input" type="number" min=lo max=hi
                    placeholder=move || pool.get().map(|(_, t)| t.to_string()).unwrap_or_default()
                    prop:value=move || draft.get()
                    on:input=move |ev| draft.set(event_target_value(&ev))
                    on:keydown=move |ev| if ev.key() == "Enter" { save() }
                />
                <button class="btn sm" on:click=move |_| save()>"Save"</button>
            </div>
        </div>
    }
}

#[component]
fn Lane(
    title: &'static str,
    rows: Signal<Vec<WorkItem>>,
    shift: Action<(String, Move), ()>,
) -> impl IntoView {
    view! {
        <h2 class="lane-head">{title}" "<span class="faint">{move || format!("({})", rows.with(|r| r.len()))}</span></h2>
        <Show
            when=move || rows.with(|r| !r.is_empty())
            fallback=|| view! { <div class="card"><p class="muted">"Nothing here."</p></div> }
        >
            <div class="card flush">
                <table class="t queue-table">
                    <thead>
                        <tr>
                            <th>"#"</th>
                            <th>"Order"</th>
                            <th>"State"</th>
                            <th>"Where"</th>
                            <th></th>
                        </tr>
                    </thead>
                    <tbody>
                        <For
                            each=move || {
                                let mut place = 0;
                                rows.get().into_iter().map(move |i| {
                                    let at = if is_running(&i) { None } else { place += 1; Some(place) };
                                    (at, i)
                                }).collect::<Vec<_>>()
                            }
                            key=|(n, i)| format!("{n:?}|{}|{}|{}", i.id, pill_of(i).0, whereabouts(i))
                            let:row
                        >
                            <QueueRow place=row.0 item=row.1 shift=shift/>
                        </For>
                    </tbody>
                </table>
            </div>
        </Show>
    }
}

#[component]
fn QueueRow(
    place: Option<usize>,
    item: WorkItem,
    shift: Action<(String, Move), ()>,
) -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let href = project_href(
        &format!("/order/{}", item.id),
        &state.project.get_untracked(),
    );
    let (label, tint) = pill_of(&item);
    let at = whereabouts(&item);
    let id = item.id.to_string();
    let button = move |motion: Move, text: &'static str, title: &'static str| {
        let id = id.clone();
        view! {
            <button class="btn sm" title=title on:click=move |_| { shift.dispatch((id.clone(), motion)); }>
                {text}
            </button>
        }
    };
    view! {
        <tr>
            <td class="faint">{place.map(|p| p.to_string()).unwrap_or_else(|| "running".to_string())}</td>
            <td><a href=href>{item.id.to_string()}" \u{b7} "{item.title.clone()}</a></td>
            <td><span class=format!("pill {tint}")>{label}</span></td>
            <td class="small">{at}</td>
            <td class="actions">
                {button(Move::Top, "\u{2912} Top", "Promote to the front of the queue")}
                {button(Move::Up, "\u{2191}", "Move up one place")}
                {button(Move::Down, "\u{2193}", "Move down one place")}
                {button(Move::Bottom, "\u{2913}", "Send to the back of the queue")}
            </td>
        </tr>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The opening tag of the size field in a rendered pool card.
    fn size_field(kind: SlotKind) -> String {
        let html = Owner::new().with(|| {
            let resize = Action::new(|_: &(SlotKind, usize)| async {});
            view! {
                <PoolCard kind=kind title="Slots"
                    pool=Signal::derive(|| Some((2, 8)))
                    waiting=Signal::derive(|| 3)
                    resize=resize/>
            }
            .to_html()
        });
        let field = html.split_once("<input").expect("a size field").1;
        field.split_once('>').unwrap().0.to_string()
    }

    /// Without the shared field class the browser draws its own white box on
    /// the dark card.
    #[test]
    fn pool_size_fields_use_the_shared_field_style() {
        for kind in [SlotKind::Agent, SlotKind::General] {
            let field = size_field(kind);
            let classes = field
                .split_once("class=\"")
                .and_then(|(_, rest)| rest.split_once('"'))
                .map_or("", |(classes, _)| classes);
            assert!(
                classes.split_whitespace().any(|c| c == "input"),
                "the {kind:?} size field is left as a browser default: <input{field}>"
            );
        }
    }
}
