//! The line a work order is on, in the facts under its title, and the panel
//! that moves it to another.

use super::order::absorb;
use crate::app::KingdomState;
use factory_core::line_change::{self, stage_name, When};
use factory_core::{GatePolicy, Pipeline, StageKind, WorkItem};
use leptos::prelude::*;

/// The name of stage `i` of `line`, saying so if it is a review nobody is asked for.
fn named(line: &Pipeline, i: usize) -> Option<String> {
    let stage = line.stages.get(i)?;
    let unasked = stage.kind == StageKind::Qc && stage.gate == GatePolicy::Never;
    let note = if unasked {
        " (does not stop for you)"
    } else {
        ""
    };
    Some(format!("{}{note}", stage_name(line, i)?))
}

/// The stations of `line` an order walks, in order.
fn stations(line: &Pipeline) -> String {
    (0..line.stages.len())
        .filter(|&i| !matches!(line.stages[i].kind, StageKind::Triage | StageKind::Watch))
        .filter_map(|i| named(line, i))
        .collect::<Vec<_>>()
        .join(" \u{2192} ")
}

/// What picking `line` does to `item`, and whether it can be picked.
fn effect_of(item: &WorkItem, line: &Pipeline) -> (bool, String) {
    if line.id == item.line.id {
        let said = match &item.next_line {
            Some(next) => format!("Stay here instead of moving to {}.", next.name),
            None => "It is on this line now.".into(),
        };
        return (true, said);
    }
    let to = match line_change::plan(item, line) {
        Ok(to) => to,
        Err(why) => return (false, why.0),
    };
    let at = named(line, to.stage).unwrap_or_else(|| "its end".into());
    let mut said = match to.when {
        When::Now => format!("Goes to {at} now."),
        When::Stays => format!("Stays at {}.", stage_name(line, to.stage).unwrap_or(&at)),
        When::StageEnds => format!("Goes to {at} once {} ends.", item.stage_label()),
        When::Resumed => format!("Goes to {at} once it carries on."),
    };
    if !to.skips.is_empty() {
        let skipped: Vec<&str> = to.skips.iter().map(|k| k.label()).collect();
        said.push_str(&format!(
            " It will not go through {}.",
            skipped.join(" or ")
        ));
    }
    (true, said)
}

/// Stays mounted while the item changes, so an open panel stays open.
#[component]
pub(super) fn LineControl(item: Memo<Option<WorkItem>>) -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let id = Memo::new(move |_| item.with(|i| i.as_ref().map(|i| i.id.to_string())));
    let project = Memo::new(move |_| item.with(|i| i.as_ref().map(|i| i.project.to_string())));
    let can_change = Memo::new(move |_| {
        item.with(|i| i.as_ref().is_some_and(|i| line_change::check(i).is_ok()))
    });
    let name = move || item.with(|i| i.as_ref().map(|i| format!("{} line", i.line.name)));
    let picked = Memo::new(move |_| {
        item.with(|i| {
            let i = i.as_ref()?;
            Some(i.next_line.as_ref().map_or(&i.line.id, |l| &l.id).clone())
        })
    });
    let open = RwSignal::new(false);
    let close = move || open.set(false);
    // Another order's page starts closed.
    Effect::new(move |_| {
        id.track();
        close();
    });
    // Read each time it is opened: a line may have been edited since.
    let lines = LocalResource::new(move || {
        let project = project.get().filter(|_| open.get());
        async move {
            let Some(project) = project else {
                return Ok(Vec::new());
            };
            let all = crate::factory_api::list_lines(project).await;
            all.map(|all| {
                all.into_iter()
                    .filter(Pipeline::takes_requests)
                    .collect::<Vec<_>>()
            })
        }
    });
    let set = Action::new(move |line: &String| {
        let line = line.clone();
        let id = id.get_untracked().unwrap_or_default();
        async move {
            match crate::factory_api::change_line(id, line).await {
                Ok(item) => {
                    state.error.set(None);
                    absorb(state, item);
                }
                Err(e) => state.error.set(Some(e.to_string())),
            }
            close();
        }
    });
    #[cfg(feature = "hydrate")]
    {
        let escape = window_event_listener(leptos::ev::keydown, move |e| {
            if e.key() == "Escape" {
                close();
            }
        });
        on_cleanup(move || escape.remove());
    }

    let choice = move |line: Pipeline| {
        let line = StoredValue::new(line);
        let effect = Memo::new(move |_| {
            item.with(|i| {
                i.as_ref()
                    .map(|i| line.with_value(|l| effect_of(i, l)))
                    .unwrap_or_default()
            })
        });
        let on = move || line.with_value(|l| picked.with(|p| p.as_ref() == Some(&l.id)));
        view! {
            <button
                class="level"
                class:on=on
                aria-pressed=move || on().to_string()
                disabled=move || set.pending().get() || !effect.get().0
                on:click=move |_| {
                    if picked.get_untracked() == Some(line.with_value(|l| l.id.clone())) {
                        close();
                    } else {
                        set.dispatch(line.with_value(|l| l.id.clone()));
                    }
                }
            >
                <b>{line.with_value(|l| l.name.clone())}</b>
                <span class="small muted">{line.with_value(stations)}</span>
                <span class="small">{move || effect.get().1}</span>
            </button>
        }
    };
    let panel = move || {
        view! {
            <div class="order-pick-scrim" on:click=move |_| close()></div>
            <div class="order-pick-panel" role="dialog" aria-label="Line of this order">
                <p class="small muted">"Move this order to another line. It keeps what is done."</p>
                {move || match lines.get() {
                    None => view! { <p class="small muted">"Loading\u{2026}"</p> }.into_any(),
                    Some(Err(e)) => view! { <p class="small">{e.to_string()}</p> }.into_any(),
                    Some(Ok(all)) => all.into_iter().map(choice).collect_view().into_any(),
                }}
            </div>
        }
    };

    view! {
        <Show when=move || can_change.get() fallback=move || view! { <span>{name}</span> }>
            <span class="order-pick">
                <button
                    class="pill"
                    title="Move this order to another line"
                    aria-haspopup="dialog"
                    aria-expanded=move || open.get().to_string()
                    on:click=move |_| open.update(|o| *o = !*o)
                >
                    {name}
                    " \u{25be}"
                </button>
                {move || item.with(|i| {
                    let i = i.as_ref()?;
                    let next = i.next_line.as_ref()?;
                    let when = if matches!(i.state, factory_core::ItemState::Stopped { .. }) {
                        "once it carries on"
                    } else {
                        "from the next stage"
                    };
                    Some(view! {
                        <span class="small">{format!("\u{2192} {} {when}", next.name)}</span>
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
    use factory_core::{CityId, ItemState, WorkItemId};

    fn at(kind: StageKind, state: ItemState) -> WorkItem {
        let line = Pipeline::bug_fix();
        let mut item = WorkItem::new(
            WorkItemId::numbered(1),
            CityId::new("web"),
            "Fix it",
            line,
            None,
        );
        let last = item.line.stages.iter().rposition(|s| s.kind == kind);
        item.stage = last.unwrap();
        item.state = state;
        item
    }

    #[test]
    fn the_panel_says_where_the_order_will_go() {
        let feature = Pipeline::feature();
        assert_eq!(
            stations(&feature),
            "Design \u{2192} Design QC \u{2192} Build \u{2192} Agent review \u{2192} Ship QC \u{2192} Ship"
        );
        let says = |item: &WorkItem| effect_of(item, &feature);
        let waiting = || ItemState::Waiting(Default::default());
        let (can, said) = says(&at(StageKind::Qc, waiting()));
        assert_eq!((can, said.as_str()), (true, "Goes to Agent review now."));
        let (_, said) = says(&at(StageKind::Build, ItemState::Running));
        assert_eq!(said, "Goes to Agent review once Build ends.");
        let (_, said) = says(&at(StageKind::Spec, ItemState::Queued));
        assert_eq!(
            said,
            "Goes to Design now. It will not go through Reproduce."
        );

        let mut item = at(StageKind::Build, ItemState::Running);
        item.next_line = Some(Box::new(feature.clone()));
        let (can, said) = effect_of(&item, &Pipeline::bug_fix());
        assert!(can && said.contains("instead of moving to Feature change"));

        let mut unasked = feature.clone();
        unasked.id = "unasked".into();
        unasked.stages[5].gate = GatePolicy::Never;
        assert!(stations(&unasked).contains("Ship QC (does not stop for you)"));
        assert!(!stations(&unasked).contains("Design QC (does"));
        let (can, said) = effect_of(&at(StageKind::Qc, waiting()), &unasked);
        assert!(!can && said.contains("without your review"), "{said}");

        let mut bold = feature;
        bold.id = "bold".into();
        bold.stages.remove(2);
        let (can, said) = effect_of(&at(StageKind::Spec, ItemState::Queued), &bold);
        assert!(!can && said.contains("no Design QC"), "{said}");
    }
}
