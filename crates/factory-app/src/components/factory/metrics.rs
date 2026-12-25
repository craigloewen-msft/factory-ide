//! Shared filters and date navigation for all metrics views.

use crate::app::KingdomState;
use leptos::prelude::*;
use leptos_router::params::ParamsMap;
use leptos_router::NavigateOptions;

/// A share as "87%", or a dash when there is nothing to divide.
pub(crate) fn pct(x: Option<f64>) -> String {
    x.map(|x| format!("{:.0}%", x * 100.0))
        .unwrap_or_else(|| "\u{2014}".to_string())
}

/// A duration as "2d 4h", "3h 20m" or "12m".
pub(crate) fn span(ms: Option<i64>) -> String {
    let Some(ms) = ms else {
        return "\u{2014}".to_string();
    };
    if (0..1_000).contains(&ms) {
        return format!("{ms}ms");
    }
    if (1_000..60_000).contains(&ms) {
        return format!("{:.1}s", ms as f64 / 1000.);
    }
    let minutes = ms / 60_000;
    let (days, hours, mins) = (minutes / 1_440, minutes / 60 % 24, minutes % 60);
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{}m", mins.max(0))
    }
}

pub(super) fn usd(x: Option<f64>) -> String {
    x.map(|x| format!("${x:.2}"))
        .unwrap_or_else(|| "\u{2014}".to_string())
}

/// Today's day number, from the browser's clock.
fn today() -> i64 {
    factory_core::range::day_of(factory_core::Timestamp(super::items::clock()))
}

/// A bare metrics URL inherits the saved filter. Make that choice explicit
/// before leaving the entry, so Back won't inherit the next selection.
fn pin_project(query: &mut ParamsMap, current: &factory_core::ProjectFilter) -> bool {
    if query.get_str("project").is_some() {
        return false;
    }
    query.replace("project", current.to_query());
    true
}

type FilterChanges = Vec<(&'static str, String)>;

/// Both the shell picker and the controls on this page update the same URL.
pub(super) fn use_metrics_filters(state: KingdomState) -> Callback<FilterChanges> {
    let query = leptos_router::hooks::use_query_map();
    let navigate = leptos_router::hooks::use_navigate();
    Callback::new(move |changes: FilterChanges| {
        let mut q = query.get_untracked();
        if state
            .project
            .with_untracked(|current| pin_project(&mut q, current))
        {
            navigate(
                &format!("/metrics{}", q.to_query_string()),
                NavigateOptions {
                    replace: true,
                    scroll: false,
                    ..Default::default()
                },
            );
        }
        for (key, value) in changes {
            if key == "project" {
                state.set_project(factory_core::ProjectFilter::from_query(&value));
                state.remember_project();
            }
            q.replace(key, value);
        }
        navigate(
            &format!("/metrics{}", q.to_query_string()),
            NavigateOptions {
                scroll: false,
                ..Default::default()
            },
        );
    })
}

#[component]
pub fn MetricsPage() -> impl IntoView {
    use factory_core::range::{iso, parse_iso, DateRange};
    let state = expect_context::<KingdomState>();
    let query = leptos_router::hooks::use_query_map();
    let update = use_metrics_filters(state);
    // The range lives in the address, so a reload or a shared link keeps it.
    let range = Memo::new(move |_| {
        let q = query.get();
        let today = today();
        match (
            q.get("from").and_then(|s| parse_iso(&s)),
            q.get("to").and_then(|s| parse_iso(&s)),
        ) {
            (Some(from), Some(to)) => DateRange { from, to }.clamp(today),
            _ => DateRange::last(30, today),
        }
    });
    let change = Callback::new(move |pair| update.run(vec![pair]));
    let set_range = Callback::new(move |r: DateRange| {
        let r = r.clamp(today());
        update.run(vec![("from", iso(r.from)), ("to", iso(r.to))]);
    });
    let param =
        move |key: &'static str| Memo::new(move |_| query.with(|q| q.get(key)).unwrap_or_default());
    let (model, tab, station, time) = (
        param("model"),
        param("tab"),
        param("station"),
        param("time"),
    );
    let project = Memo::new(move |_| {
        query
            .with(|q| q.get("project"))
            .unwrap_or_else(|| state.project.get().to_query())
    });
    let selection = Memo::new(move |_| (project.get(), model.get(), range.get()));
    let data = LocalResource::new(move || {
        let key = selection.get();
        let (p, m, r) = key.clone();
        async move {
            let result = crate::factory_api::factory_insights(
                Some(p),
                Some(m).filter(|s| !s.is_empty()),
                iso(r.from),
                iso(r.to),
            )
            .await;
            (key, result)
        }
    });
    let filters = move || {
        let (mut projects, mut models) = data
            .with(|d| {
                d.as_ref()
                    .and_then(|(_, result)| result.as_ref().ok())
                    .map(|i| (i.projects.clone(), i.models.clone()))
            })
            .unwrap_or_default();
        let picker = move |label: &'static str,
                           key: &'static str,
                           options: &mut Vec<String>,
                           value: String| {
            if !value.is_empty() && !options.contains(&value) {
                options.insert(0, value.clone());
            }
            // History navigation must update live selectedness, not just the
            // default selected attribute, after a user has changed the picker.
            view! {
                <label class="dash-filter"><span class="tiny muted">{label}</span>
                    <select autocomplete="off" on:change=move |e| change.run((key, event_target_value(&e)))>
                        <option value="" prop:selected=value.is_empty()>{format!("All {key}s")}</option>
                        {options.iter().map(|name|view!{
                            <option value=name.clone() prop:selected=*name==value>{name.clone()}</option>
                        }).collect_view()}
                    </select>
                </label>
            }
        };
        (
            picker("Project", "project", &mut projects, project.get()),
            picker("Model", "model", &mut models, model.get()),
        )
    };
    let switch = move |name: &'static str,
                       selected: Memo<String>,
                       choices: &'static [(&'static str, &'static str)]| {
        choices.iter().map(move |&(value,label)|{
            let active=move || selected.with(|s|s==value || (value==choices[0].0 && !choices.iter().any(|(k,_)|k==s)));
            view!{<button class="dash-tab" class:on=active aria-pressed=move ||active().to_string() on:click=move |_|change.run((name,value.into()))>{label}</button>}
        }).collect_view()
    };
    let body = move || {
        let key = selection.get();
        data.with(|result| match result.as_ref().filter(|(k, _)| k == &key) {
            Some((_, Ok(m))) => super::dashboard::panel(
                m,
                &tab.get(),
                station.get() != "ship",
                key.2,
                &key.1,
                &time.get(),
            ),
            Some((_, Err(e))) => view! {<div class="callout red">{e.to_string()}</div>}.into_any(),
            None => view! {<p class="sub">"Measuring…"</p>}.into_any(),
        })
    };
    view! {
        <div class="factory-page metrics">
            <div class="dashboard">
                <div class="dash-filters">
                    <h1>"Metrics"</h1>
                    {filters}
                    <RangePicker range=range set_range=set_range/>
                </div>
                <div class="metric-nav">
                    <div class="dash-tabs" role="group" aria-label="Metrics views">
                        {switch("tab",tab,&[("performance","Performance"),("flow","Flow"),("quality","Quality after shipping"),("cost","Cost & usage"),("time","Time spent")])}
                    </div>
                    <Show when=move || !matches!(tab.get().as_str(),"flow"|"quality"|"cost"|"time")>
                        <div class="dash-tabs station-switch" role="group" aria-label="QC station">
                            {switch("station",station,&[("design","Design QC"),("ship","Ship QC")])}
                        </div>
                    </Show>
                    <Show when=move || tab.get() == "time">
                        <div class="dash-tabs station-switch" role="group" aria-label="Kind of time">
                            {switch("time",time,&[("working","Working"),("waiting","Waiting"),("both","Both")])}
                        </div>
                    </Show>
                </div>
                {body}
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_pins_the_inherited_project_but_keeps_explicit_links() {
        use factory_core::ProjectFilter;
        for initial in ["", "almanac", "almanac,orchard"] {
            let mut query = ParamsMap::new();
            query.replace("tab", "flow".into());
            assert!(pin_project(&mut query, &ProjectFilter::from_query(initial)));
            assert!(!pin_project(
                &mut query,
                &ProjectFilter::from_query("forge")
            ));
            assert_eq!(query.get_str("project"), Some(initial));
            assert_eq!(query.get_str("tab"), Some("flow"));
        }
    }

    #[test]
    fn a_span_reads_in_the_largest_units_that_fit() {
        assert_eq!(span(Some(700)), "700ms");
        assert_eq!(span(Some(1500)), "1.5s");
        assert_eq!(span(Some(12 * 60_000)), "12m");
        assert_eq!(span(Some(200 * 60_000)), "3h 20m");
        assert_eq!(span(Some((52 * 60 + 5) * 60_000)), "2d 4h");
        assert_eq!(span(None), "\u{2014}");
    }
}

/// The range control: a button naming the range, arrows that step it by its
/// own length, and a panel of presets and a custom from/to.
#[component]
fn RangePicker(
    range: Memo<factory_core::range::DateRange>,
    set_range: Callback<factory_core::range::DateRange>,
) -> impl IntoView {
    use factory_core::range::{iso, parse_iso, presets, DateRange};
    let (open, set_open) = signal(false);
    let (from, set_from) = signal(String::new());
    let (to, set_to) = signal(String::new());
    let show = move |_| {
        let r = range.get_untracked();
        set_from.set(iso(r.from));
        set_to.set(iso(r.to));
        set_open.update(|o| *o = !*o);
    };
    let custom = move || match (parse_iso(&from.get()), parse_iso(&to.get())) {
        (Some(f), Some(t)) if f <= t => Some(DateRange { from: f, to: t }),
        _ => None,
    };
    let apply = move |_| {
        if let Some(r) = custom() {
            set_range.run(r);
            set_open.set(false);
        }
    };
    let today_iso = move || iso(today());
    let escape = window_event_listener(leptos::ev::keydown, move |e| {
        if e.key() == "Escape" {
            set_open.set(false);
        }
    });
    on_cleanup(move || escape.remove());
    view! {
        <div class="range-picker">
            <button class="btn sm" title="Earlier" aria-label="Earlier"
                on:click=move |_| set_range.run(range.get_untracked().shift(-1))>"\u{2039}"</button>
            <button class="btn sm range-trigger" aria-haspopup="dialog" aria-expanded=move || open.get().to_string() on:click=show>
                {move || {
                    let r = range.get();
                    let name = presets(today())
                        .into_iter()
                        .find(|(_, p)| *p == r)
                        .map(|(n, _)| n.to_string());
                    format!("{} \u{00b7} {}", r.describe(), name.unwrap_or_else(|| format!("{} days", r.days())))
                }}
            </button>
            <button class="btn sm" title="Later" aria-label="Later"
                disabled=move || { range.get().to >= today() }
                on:click=move |_| set_range.run(range.get_untracked().shift(1))>"\u{203a}"</button>
            <Show when=move || open.get()>
                <div class="range-scrim" on:click=move |_| set_open.set(false)></div>
                <div class="range-panel" role="dialog" aria-label="Pick a date range">
                    <div class="range-presets">
                        {presets(today())
                            .into_iter()
                            .map(|(name, r)| view! {
                                <button class="btn sm" class:on=move || range.get() == r
                                    on:click=move |_| { set_range.run(r); set_open.set(false); }>{name}</button>
                            })
                            .collect_view()}
                    </div>
                    <div class="range-custom">
                        <label>"From"
                            <input type="date" prop:value=from max=move || to.get()
                                on:input=move |e| set_from.set(event_target_value(&e))/>
                        </label>
                        <label>"To"
                            <input type="date" prop:value=to min=move || from.get() max=today_iso
                                on:input=move |e| set_to.set(event_target_value(&e))/>
                        </label>
                        <p class="muted small">{move || match custom() {
                            Some(r) if r.days() > factory_core::range::MAX_DAYS =>
                                format!("{} days; the last 365 will be measured.", r.days()),
                            Some(r) => format!("{} days", r.days()),
                            None => "Pick a start on or before the end.".to_string(),
                        }}</p>
                        <div class="range-actions">
                            <button class="btn sm" on:click=move |_| set_open.set(false)>"Cancel"</button>
                            <button class="btn sm on" disabled=move || custom().is_none() on:click=apply>"Apply"</button>
                        </div>
                    </div>
                </div>
            </Show>
        </div>
    }
}
