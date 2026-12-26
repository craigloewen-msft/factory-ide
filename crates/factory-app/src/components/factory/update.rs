//! The factory updating itself: its version, the line in the top bar, and the
//! switch.

use crate::app::KingdomState;
use factory_core::{RunningVersion, UpdatePhase};
use leptos::prelude::*;

fn short(commit: &str) -> String {
    commit.chars().take(7).collect()
}

/// The version as it is shown, and what hovering over it says.
fn version_label(version: &RunningVersion) -> (String, String) {
    let RunningVersion { landed, commit } = version;
    (
        format!("v{landed}"),
        format!(
            "Work orders built into the running factory: {landed}. Commit {}.",
            short(commit)
        ),
    )
}

/// The running build's version, beside the factory's name.
#[component]
pub fn Version() -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let version = Memo::new(move |_| state.update.with(|u| u.version.clone()));
    move || {
        version.get().map(|v| {
            let (label, title) = version_label(&v);
            view! { <small title=title>{label}</small> }
        })
    }
}

/// What the top bar says while `phase` lasts. `None` when there is nothing.
fn line(phase: &UpdatePhase) -> Option<String> {
    Some(match phase {
        UpdatePhase::Idle => return None,
        UpdatePhase::Building { commit } => format!("Building update {}", short(commit)),
        UpdatePhase::Restarting { .. } => "Restarting into the update".into(),
        UpdatePhase::Failed { .. } => "Update failed".into(),
    })
}

/// Runs a server call and shows what went wrong, if anything did.
fn send<F>(state: KingdomState, call: F)
where
    F: std::future::Future<Output = Result<(), ServerFnError>> + 'static,
{
    leptos::task::spawn_local(async move {
        if let Err(e) = call.await {
            state.error.set(Some(e.to_string()));
        }
    });
}

const OUTDATED: &str = "The factory was updated · this tab reloads when you finish";

#[component]
pub fn UpdateNotice() -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let phase = Memo::new(move |_| state.update.with(|u| u.phase.clone()));

    move || {
        if state.outdated.get() {
            return view! {
                <span class="stat update-notice outdated">
                    <span class="dot amber"></span>
                    <span class="said" title=OUTDATED>{OUTDATED}</span>
                    <button title="What you typed and picked is kept." on:click=move |_| {
                        #[cfg(feature = "hydrate")]
                        if let Some(w) = web_sys::window() {
                            let _ = w.location().reload();
                        }
                    }>"Reload now"</button>
                </span>
            }
            .into_any();
        }
        let phase = phase.get();
        let Some(said) = line(&phase) else {
            return ().into_any();
        };
        match phase {
            UpdatePhase::Failed { commit, why } => view! {
                <details class="stat update-notice">
                    <summary><span class="dot red"></span>{said}</summary>
                    <div class="update-why">
                        <p>
                            {format!("Commit {} did not work, so the version before it is still running.", short(&commit))}
                        </p>
                        <pre>{why}</pre>
                        <button on:click=move |_| {
                            send(state, crate::factory_api::retry_update());
                        }>"Retry"</button>
                    </div>
                </details>
            }
            .into_any(),
            _ => view! {
                <span class="stat update-notice">
                    <span class="dot amber pulse"></span>
                    {said}
                </span>
            }
            .into_any(),
        }
    }
}

#[component]
pub fn UpdateSwitch() -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let on = Memo::new(move |_| state.update.with(|u| u.on));
    view! {
        <Show when=move || state.update.with(|u| u.supported)>
            <div class="card self-update">
                <label>
                    <input type="checkbox" prop:checked=move || on.get() on:change=move |ev| {
                        let on = event_target_checked(&ev);
                        state.update.update(|u| u.on = on);
                        send(state, crate::factory_api::set_self_update(on));
                    }/>
                    " Update the factory when its own work ships"
                </label>
                <p class="small sub">
                    "Builds the new version in the background, then restarts into it straight away and reloads your tabs. Work in progress carries on where it was."
                </p>
            </div>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_version_is_the_number_of_landed_work_orders() {
        let (label, title) = version_label(&RunningVersion {
            landed: 157,
            commit: "0123456789abcdef".into(),
        });
        assert_eq!(label, "v157");
        assert_eq!(
            title,
            "Work orders built into the running factory: 157. Commit 0123456."
        );
    }

    #[test]
    fn the_top_bar_speaks_only_while_something_is_happening() {
        assert_eq!(line(&UpdatePhase::Idle), None);
        let commit = "0123456789abcdef".to_string();
        assert_eq!(
            line(&UpdatePhase::Building {
                commit: commit.clone()
            })
            .unwrap(),
            "Building update 0123456"
        );
        assert_eq!(
            line(&UpdatePhase::Restarting { commit }).unwrap(),
            "Restarting into the update"
        );
    }
}
