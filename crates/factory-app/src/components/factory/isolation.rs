//! How far a work order is walled off: the tag that marks one whose files are
//! isolated, and the control on its own page that changes it.

use super::order::absorb;
use crate::app::KingdomState;
use factory_core::{Isolation, ItemState, RequestState, WorkItem, WorkItemId};
use leptos::prelude::*;

/// Strongest first, as the panel lists them.
const LEVELS: [Isolation; 3] = [Isolation::Sealed, Isolation::Isolated, Isolation::Shared];

/// Marks an item whose files are isolated, with why. Nothing marks a network of
/// its own: nearly every item has one.
pub(super) fn isolation_tag(item: &WorkItem) -> Option<impl IntoView> {
    item.has_isolated_files().then(|| {
        view! {
            <span class="pill violet" title=item.isolation_reason()>
                {Isolation::Sealed.level_name()}
            </span>
        }
    })
}

/// Whether `item` is the order its request became last, so that restarting the
/// request restarts this one.
pub(super) fn is_latest(state: KingdomState, item: &WorkItem) -> bool {
    let Some(request) = &item.from_request else {
        return false;
    };
    state.requests.with(|all| {
        all.iter().any(|r| {
            &r.id == request
                && matches!(&r.state, RequestState::Dispatched { item: of } if of == &item.id)
        })
    })
}

/// Whether the user may still change `item`'s isolation: until it is over, and
/// on a scrapped one he can restart.
fn can_change(state: KingdomState, item: &WorkItem) -> bool {
    let restartable = matches!(item.state, ItemState::Scrapped { .. }) && is_latest(state, item);
    !item.project.is_windows() && (!item.state.is_settled() || restartable)
}

fn describe(level: Isolation) -> &'static str {
    match level {
        Isolation::Sealed => {
            "Its own files and network. It cannot reach your other files, or Windows programs."
        }
        Isolation::Isolated => "Your files and programs, with a network of its own.",
        Isolation::Shared => "Your files, programs and network.",
    }
}

/// What the user takes on by going from `from` down to `to`.
fn risk_of(from: Isolation, to: Isolation) -> String {
    let mut said = Vec::new();
    if from.is_sealed() {
        said.push(
            "Its agent will be able to read and change your files, and run your programs, \
             including Windows ones.",
        );
    }
    if !to.is_isolated() {
        said.push("Its ports can clash with yours and with other work.");
    }
    said.join(" ")
}

#[derive(Clone, PartialEq)]
struct Facts {
    id: WorkItemId,
    now: Isolation,
    next: Option<Isolation>,
    reason: &'static str,
    /// It has a run or is over, so a change waits.
    waits: bool,
    scrapped: bool,
    can_change: bool,
}

impl Facts {
    fn of(state: KingdomState, item: &WorkItem) -> Self {
        Self {
            id: item.id.clone(),
            now: item.effective_isolation(),
            next: item.next_isolation,
            reason: item.isolation_reason(),
            waits: item.run.is_some() || item.state != ItemState::Queued,
            scrapped: item.state.is_settled(),
            can_change: can_change(state, item),
        }
    }

    fn picked(&self) -> Isolation {
        self.next.unwrap_or(self.now)
    }

    fn when(&self) -> &'static str {
        if self.scrapped {
            "if restarted"
        } else {
            "from the next stage"
        }
    }
}

/// The item's isolation in the line under its title, and the panel that changes
/// it. Stays mounted while the item changes, so an open panel stays open.
#[component]
pub(super) fn IsolationControl(item: Memo<Option<WorkItem>>) -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let facts = Memo::new(move |_| item.with(|i| i.as_ref().map(|i| Facts::of(state, i))));
    let can_change = Memo::new(move |_| facts.with(|f| f.as_ref().is_some_and(|f| f.can_change)));
    let id = Memo::new(move |_| facts.with(|f| f.as_ref().map(|f| f.id.to_string())));
    let open = RwSignal::new(false);
    let asking = RwSignal::new(None::<Isolation>);
    let close = move || {
        open.set(false);
        asking.set(None);
    };
    // Another order's page starts closed.
    Effect::new(move |_| {
        id.track();
        close();
    });
    let set = Action::new(move |to: &Isolation| {
        let to = *to;
        let id = id.get_untracked().unwrap_or_default();
        async move {
            match crate::factory_api::set_isolation(id, to).await {
                Ok(item) => {
                    state.error.set(None);
                    absorb(state, item);
                }
                Err(e) => state.error.set(Some(e.to_string())),
            }
            close();
        }
    });
    let choose = move |to: Isolation| {
        let Some(picked) = facts.with_untracked(|f| f.as_ref().map(Facts::picked)) else {
            return;
        };
        if to == picked {
            close();
        } else if to.is_weaker_than(picked) {
            asking.set(Some(to));
        } else {
            set.dispatch(to);
        }
    };
    #[cfg(feature = "hydrate")]
    {
        let escape = window_event_listener(leptos::ev::keydown, move |e| {
            if e.key() == "Escape" {
                close();
            }
        });
        on_cleanup(move || escape.remove());
    }

    let level = move |to: Isolation| {
        let on = move || facts.with(|f| f.as_ref().is_some_and(|f| f.picked() == to));
        view! {
            <button
                class="level"
                class:on=on
                aria-pressed=move || on().to_string()
                disabled=move || set.pending().get()
                on:click=move |_| choose(to)
            >
                <b>{to.level_name()}</b>
                <span class="small muted">{describe(to)}</span>
            </button>
        }
    };
    let question = move |to: Isolation| {
        let from = facts
            .with_untracked(|f| f.as_ref().map(Facts::picked))
            .unwrap_or_default();
        view! {
            <p>
                <b>{format!("Change to \u{201c}{}\u{201d}?", to.level_name())}</b>
            </p>
            <p class="small">{risk_of(from, to)}</p>
            <div class="row">
                <button
                    class="btn sm danger"
                    disabled=move || set.pending().get()
                    on:click=move |_| {
                        set.dispatch(to);
                    }
                >
                    "Confirm"
                </button>
                <button class="btn sm ghost" on:click=move |_| asking.set(None)>
                    "Cancel"
                </button>
            </div>
        }
    };
    let panel = move || {
        view! {
            <div class="order-pick-scrim" on:click=move |_| close()></div>
            <div class="order-pick-panel" role="dialog" aria-label="Isolation of this order">
                {move || match asking.get() {
                    Some(to) => question(to).into_any(),
                    None => view! {
                        <p class="small muted">
                            {move || facts.with(|f| f.as_ref().map(|f| f.reason))}
                        </p>
                        {LEVELS.map(level).collect_view()}
                        <p class="tiny faint">
                            {move || facts.with(|f| f.as_ref().map(|f| match (f.scrapped, f.waits) {
                                (true, _) => "This order is over. A change applies if you restart it from intake.",
                                (false, true) => "A change applies from its agent's next stage.",
                                (false, false) => "A change applies at once: nothing has started yet.",
                            }))}
                        </p>
                    }
                        .into_any(),
                }}
            </div>
        }
    };

    view! {
        <Show
            when=move || can_change.get()
            fallback=move || item.with(|i| i.as_ref().and_then(isolation_tag))
        >
            <span class="order-pick">
                <button
                    class=move || {
                        let sealed = facts.with(|f| f.as_ref().is_some_and(|f| f.now.is_sealed()));
                        if sealed { "pill violet" } else { "pill" }
                    }
                    title=move || facts.with(|f| f.as_ref().map(|f| f.reason))
                    aria-haspopup="dialog"
                    aria-expanded=move || open.get().to_string()
                    on:click=move |_| if open.get_untracked() { close() } else { open.set(true) }
                >
                    {move || facts.with(|f| f.as_ref().map(|f| f.now.level_name()))}
                    " \u{25be}"
                </button>
                {move || facts.with(|f| {
                    let f = f.as_ref()?;
                    let next = f.next?;
                    Some(view! {
                        <span class="small">
                            {format!("\u{2192} {} {}", next.level_name(), f.when())}
                        </span>
                    })
                })}
                <Show when=move || open.get()>{panel()}</Show>
            </span>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn going_down_says_what_the_agent_can_then_reach() {
        use Isolation::{Isolated, Sealed, Shared};
        let files = "read and change your files";
        let ports = "ports can clash";
        let said = |from, to| {
            let said = risk_of(from, to);
            (said.contains(files), said.contains(ports))
        };
        assert_eq!(said(Sealed, Isolated), (true, false));
        assert_eq!(said(Sealed, Shared), (true, true));
        assert_eq!(said(Isolated, Shared), (false, true));
    }
}
