//! "Time spent": the questions Cost & usage asks, answered in hours. One
//! switch for the whole tab picks working time, waiting time or both.
use super::*;
use factory_core::insights::{BuildTime, Spent, TimeSpent, QUIET_MS};

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Working,
    Waiting,
    Both,
}

/// Hours however long, since "4d 12h" of work would read as calendar days.
pub(super) fn hours(ms: i64) -> String {
    let minutes = ms / 60_000;
    if minutes < 60 {
        span(Some(ms))
    } else {
        format!("{}h {}m", minutes / 60, minutes % 60)
    }
}

pub(super) fn time(m: &Insights, range: DateRange, kind: &str) -> AnyView {
    let t = &m.time;
    let kind = match kind {
        "waiting" => Kind::Waiting,
        "both" => Kind::Both,
        _ => Kind::Working,
    };
    if t.both.ms == 0 {
        return view! {<div class="card"><h2>"No time recorded in this period"</h2><p class="small muted">"Try another date range, project or model."</p></div>}.into_any();
    }
    let spent = match kind {
        Kind::Working => &t.working,
        Kind::Waiting => &t.waiting,
        Kind::Both => &t.both,
    }
    .clone();
    let groups: &'static [&'static str] = if kind == Kind::Waiting {
        &["Reason", "Project", "Model", "Line"]
    } else {
        &["Stage", "Project", "Model", "Line"]
    };
    // A card's contents are built before it, since a card outlives `m`.
    let head = headline(t, kind).into_any();
    let daily = columns(&spent.daily, range, 1, Unit::Hours, false);
    let per_order = one_order(&spent, t.verified).into_any();
    let finished = lead(&spent.finished, range, Unit::Hours).into_any();
    view! {
        {split(t).into_any()}
        <div class="measure-grid" class:waiting=kind == Kind::Waiting>
            <Card title="How much time went in each day?">{head}{daily}</Card>
            <Card title="Where did the time go?">
                {(kind != Kind::Working).then(|| view! {<p class="small muted">"On you is elapsed time, not active review."</p>})}
                {breakdown(spent.by, Unit::Hours, spent.orders, groups)}
            </Card>
            <Card title="How long does one order take?">{per_order}{finished}</Card>
            {building(t.builders.clone())}
        </div>
        {(kind != Kind::Waiting).then(|| actions(&m.tools).into_any())}
    }
    .into_any()
}

/// Both totals, whichever the switch shows, so what is hidden stays in sight.
fn split(t: &TimeSpent) -> impl IntoView {
    let row = |key: &str, label: &str, s: &Spent| Row {
        key: key.into(),
        label: label.into(),
        value: s.ms as f64,
        share: s.ms as f64 / t.both.ms as f64,
        ..Default::default()
    };
    let rows = [
        row("working", "Working", &t.working),
        row("waiting", "Waiting", &t.waiting),
    ];
    let bars = rows
        .iter()
        .map(|r| view! {<i class=tone(&r.key) style=format!("width:{:.1}%", r.share * 100.)></i>})
        .collect_view();
    let key = rows
        .iter()
        .map(|r| {
            view! {<span><span class=format!("swatch {}", tone(&r.key))></span>{format!("{} ", r.label)}<b>{hours(r.value as i64)}</b>{format!(" · {}", pct(Some(r.share)))}</span>}
        })
        .collect_view();
    let unlogged = (t.unlogged > 0).then(|| {
        let n = order_count(t.unlogged);
        view! {<div class="tiny muted">{format!("No activity log for {n}: every open stage counts as working.")}</div>}
    });
    view! {<div class="time-split">
        <div class="time-key small">{key}</div>
        <div class="stack" aria-hidden="true">{bars}</div>
        <div class="tiny muted">{format!("Working: an agent or station was active. Waiting: on you, in the queue, behind other work, stopped, or quiet for over {} minutes.", QUIET_MS / 60_000)}</div>
        {unlogged}
    </div>}
}

fn headline(t: &TimeSpent, kind: Kind) -> impl IntoView {
    let (ms, text) = match kind {
        Kind::Working => {
            let at_once = t.working.ms as f64 / t.clock_ms.max(1) as f64;
            let side = if at_once >= 1.05 {
                format!(" · about {at_once:.1} orders at once")
            } else {
                String::new()
            };
            (
                t.working.ms,
                format!("of work, in {} on the clock{side}", hours(t.clock_ms)),
            )
        }
        Kind::Waiting => (
            t.waiting.ms,
            format!("of waiting across {}", order_count(t.waiting.orders)),
        ),
        Kind::Both => (
            t.both.ms,
            format!("in all across {}", order_count(t.both.orders)),
        ),
    };
    view! {<div class="summary-stat"><strong>{hours(ms)}</strong>{text}</div>}
}

fn one_order(s: &Spent, verified: usize) -> impl IntoView {
    let show = |ms: Option<i64>| ms.map_or_else(|| "\u{2014}".to_string(), hours);
    let per = show((verified > 0).then(|| s.settled_ms / verified as i64));
    view! {
        <div class="summary-stat"><span class="green">{format!("Median {}", show(s.median))}</span><span class="amber">{format!("90th percentile {}", show(s.p90))}</span></div>
        <p class="small muted">{format!("Whole life of orders completed in this period. {per} per verified order, counting scrap and escapes.")}</p>
    }
}

fn building(rows: Vec<BuildTime>) -> impl IntoView {
    (!rows.is_empty()).then(|| view! {<div class="card measure table-wrap"><h2>"How much of an order is building?"</h2>
        <p class="small muted">"Average per completed order, by the model that built it."</p>
        <table class="t small"><thead><tr><th>"Build model"</th><th>"Completed"</th><th>"Building"</th><th>"All working"</th><th>"Waiting"</th></tr></thead>
        <tbody>{rows.into_iter().map(|b| view! {<tr><td>{b.model}</td><td>{b.finished}</td><td>{hours(b.building_ms)}</td><td>{hours(b.working_ms)}</td><td>{hours(b.waiting_ms)}</td></tr>}).collect_view()}</tbody></table>
    </div>})
}

fn actions(tools: &[ToolRow]) -> impl IntoView {
    let mut rows: Vec<ToolRow> = tools.iter().filter(|t| t.ms > 0).cloned().collect();
    rows.sort_by_key(|t| std::cmp::Reverse(t.ms));
    let top = rows.first().map_or(1, |t| t.ms) as f64;
    (!rows.is_empty()).then(|| view! {<div class="card table-wrap">
        <h2>"Which actions take the most time?"</h2>
        <p class="sub small">"Actions by date of use. Ones that ran side by side each count in full. Open a tool for its slowest orders."</p>
        <table class="t small tools-table">
            <thead><tr><th>"Tool"</th><th>"Total time"</th><th>"Average"</th><th>"Calls"</th><th>"Orders"</th></tr></thead>
            <tbody>{rows.into_iter().map(|t| view! {<tr>
                <td class="mono"><details><summary>{t.tool}</summary>{contributors(&t.by_time, Unit::Hours)}</details></td>
                <td class="bar-cell"><i class="blue" style=format!("width:{:.1}%", t.ms as f64 / top * 100.)></i><span>{hours(t.ms)}</span></td>
                <td>{span(t.avg_ms)}</td><td>{t.calls}</td><td>{t.items}</td>
            </tr>}).collect_view()}</tbody>
        </table>
    </div>})
}

#[cfg(test)]
mod tests {
    use super::*;
    use factory_core::insights::Breakdown;

    const HOUR: i64 = 3_600_000;

    fn spent(ms: i64, key: &str, label: &str) -> Spent {
        let row = |key: &str, label: &str| Row {
            key: key.into(),
            label: label.into(),
            value: ms as f64,
            share: 1.,
            count: 1,
            ..Default::default()
        };
        Spent {
            ms,
            orders: 1,
            daily: Series::from([(5, vec![row("working", "working")])]),
            by: Breakdown {
                by_stage: vec![row(key, label)],
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn html(kind: &str) -> String {
        let m = Insights {
            time: TimeSpent {
                working: spent(108 * HOUR, "build", "Build"),
                waiting: spent(200 * HOUR, "quiet", "Went quiet"),
                both: spent(308 * HOUR, "build", "Build"),
                clock_ms: 54 * HOUR,
                ..Default::default()
            },
            tools: vec![ToolRow {
                tool: "bash".into(),
                ms: 30 * HOUR,
                ..Default::default()
            }],
            ..Default::default()
        };
        let range = DateRange { from: 1, to: 9 };
        Owner::new().with(|| {
            provide_context(KingdomState::new());
            panel(&m, "time", false, range, "", kind).to_html()
        })
    }

    #[test]
    fn the_switch_picks_the_time_shown_and_opens_on_working() {
        let working = html("");
        assert_eq!(working, html("working"));
        assert!(working.contains("in 54h 0m on the clock · about 2.0 orders at once"));
        assert!(working.contains("Which actions take the most time?"));
        assert!(!working.contains("Went quiet"));

        let waiting = html("waiting");
        assert!(waiting.contains("Went quiet") && waiting.contains("Reason"));
        assert!(!waiting.contains("Which actions take the most time?"));
        for page in [&working, &waiting, &html("both")] {
            assert!(page.contains("108h 0m") && page.contains("200h 0m"));
            assert!(!page.contains("tokens"), "a column of time is not tokens");
        }
    }

    #[test]
    fn time_reads_in_hours_not_days() {
        assert_eq!(hours(108 * HOUR + 36 * 60_000), "108h 36m");
        assert_eq!(hours(11 * 60_000), "11m");
    }
}
