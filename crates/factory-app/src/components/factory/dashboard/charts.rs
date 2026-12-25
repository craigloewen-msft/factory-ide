use super::super::items::date_of;
use super::*;
use factory_core::metrics::ChartDay;

type Pick = RwSignal<Option<(String, Row, Unit)>>;

fn detail(pick: Pick) -> impl IntoView {
    move || {
        pick.get().map(|(title,row,unit)| view!{
        <div class="mark-detail">
            <div class="row small wrap"><b>{title}</b>{order_count(row.count)}
                <button class="btn sm right" on:click=move |_|pick.set(None)>"Clear"</button>
            </div>
            {contributors(&row.contributors,unit)}
        </div>
    })
    }
}

pub(super) fn outcomes(rows: &[Row], total: usize) -> impl IntoView {
    let pick = Pick::new(None);
    let mut offset = 0.;
    let arcs=rows.iter().map(|r|{
        let circumference=2.*std::f64::consts::PI*40.;
        let dash=format!("{} {circumference}",circumference*r.share);
        let off=-offset;
        offset+=circumference*r.share;
        let r=r.clone();
        let title=format!("{} · {} ({})",r.label,r.value,pct(Some(r.share)));
        view!{<circle class=format!("arc {}",tone(&r.key)) r="40" cx="50" cy="50"
            stroke-dasharray=dash stroke-dashoffset=off on:click=move |_|pick.set(Some((title.clone(),r.clone(),Unit::Count)))></circle>}
    }).collect_view();
    view! {
        <div class="gate-head">
            <svg class="donut" viewBox="0 0 100 100" aria-hidden="true">
                <circle class="track" r="40" cx="50" cy="50"></circle>
                <g transform="rotate(-90 50 50)">{arcs}</g>
                <text x="50" y="50" class="big">{total}</text>
                <text x="50" y="64" class="cap">"decisions"</text>
            </svg>
            <div class="legend">{legend(rows)}</div>
        </div>
        {detail(pick)}
    }
}

pub(super) fn stack(rows: &[Row]) -> impl IntoView {
    view! {<div class="stack">{rows.iter().map(|r|{
        let tip=format!("{}: {} ({})",r.label,r.value,pct(Some(r.share)));
        view!{<i class=tone(&r.key) title=tip style=format!("width:{}%",100.*r.share)></i>}
    }).collect_view()}</div>}
}

pub(super) fn comparisons(groups: Vec<Vec<Split>>, qc: bool) -> impl IntoView {
    let by = RwSignal::new(0);
    let labels: &'static [&str] = if qc {
        &["Project", "Model", "Line"]
    } else {
        &["Line", "Build model"]
    };
    view! {<details class="comparisons"><summary>{if qc{"Compare decisions by project, model or line"}else{"Compare shipments by line or build model"}}</summary>
        {toggle(labels,by)}
        {move ||groups[by.get()].iter().map(|s|{
            let fraction=qc.then(||format!("{} / {} first pass",s.first_time,s.first_reviews));
            view!{<details class="comparison"><summary><b>{s.name.clone()}</b>{stack(&s.rows)}<span>{format!("{} {}",s.total,if qc{"decisions"}else{"shipments"})}</span><span>{fraction}</span></summary>{legend(&s.rows)}</details>}
        }).collect_view()}
    </details>}
}

fn axis(range: DateRange) -> impl IntoView {
    view! {<div class="row tiny muted"><span>{label(range.from)}</span><span class="right">{label(range.to)}</span></div>}
}

/// A common pointer and keyboard target. The table and chart pick the same row.
fn mark(
    title: String,
    row: &Row,
    unit: Unit,
    pick: Pick,
    tip: RwSignal<String>,
    style: String,
) -> impl IntoView {
    let text = StoredValue::new(title.clone());
    let r = StoredValue::new(row.clone());
    let show = move || tip.set(text.get_value());
    let select = move || pick.set(Some((text.get_value(), r.get_value(), unit)));
    view! {<button class=format!("mark {}",tone(&row.key)) aria-label=title style=style
    on:mouseenter=move |_|show() on:focus=move |_|show() on:click=move |_|select()></button>}
}

fn data_table(rows: Vec<(String, Row)>, unit: Unit, pick: Pick) -> impl IntoView {
    view! {<div class="chart-table"><table class="t small"><thead><tr><th>"Period · result"</th><th>"Orders"</th></tr></thead><tbody>
        {rows.into_iter().map(|(title,row)|{
            let text=title.clone();let n=row.count;
            view!{<tr><td><button class="btn sm" on:click=move |_|pick.set(Some((title.clone(),row.clone(),unit)))>{text}</button></td><td>{n}</td></tr>}
        }).collect_view()}
    </tbody></table></div>}
}

pub(super) fn columns(
    series: &Series,
    range: DateRange,
    step: usize,
    unit: Unit,
    share: bool,
) -> AnyView {
    if series.is_empty() {
        return view! {<p class="small muted">"No matching records in this period."</p>}.into_any();
    }
    let pick = Pick::new(None);
    let value = |r: &Row| {
        if unit == Unit::Dollars {
            r.usd.unwrap_or_default()
        } else {
            r.value
        }
    };
    let max = series
        .values()
        .map(|rows| rows.iter().map(value).sum::<f64>())
        .fold(0., f64::max);
    let peak = if share {
        "100%".into()
    } else if max == 0. && unit == Unit::Dollars {
        "No priced usage".into()
    } else {
        amount(unit, max)
    };
    let tip = RwSignal::new(String::new());
    let mut table = vec![];
    let bars = (range.from..=range.to)
        .step_by(step)
        .map(|day| {
            let period = DateRange {
                from: day,
                to: (day + step as i64 - 1).min(range.to),
            }
            .describe();
            let parts = series
                .get(&day)
                .into_iter()
                .flatten()
                .map(|r| {
                    let height = if share {
                        r.share
                    } else {
                        value(r) / max.max(f64::EPSILON)
                    };
                    let text = match unit {
                        Unit::Count => format!("{} {} · {}", r.value, r.label, pct(Some(r.share))),
                        Unit::Dollars => usd(r.usd),
                        Unit::Hours => format!("{} {}", amount(unit, r.value), r.label),
                        _ => format!("{} tokens", r.value),
                    };
                    let title = format!("{period} · {text}");
                    table.push((title.clone(), r.clone()));
                    mark(
                        title,
                        r,
                        unit,
                        pick,
                        tip,
                        format!("height:{}%", height * 100.),
                    )
                })
                .collect_view();
            view! {<div class="bucket">{parts}</div>}
        })
        .collect_view();
    view!{
        <div class="plot"><div class="row tiny muted"><span>{peak}</span><span class="right">{tip}</span></div>
            <div class="columns">{bars}</div>{axis(range)}
        </div>
        {data_table(table,unit,pick)}{detail(pick)}
    }.into_any()
}

pub(super) fn trend(d: &Decisions, range: DateRange) -> impl IntoView {
    let (daily, weekly_data) = (d.daily.clone(), d.weekly.clone());
    let weekly = RwSignal::new(usize::from(range.days() > 60));
    let share = RwSignal::new(0);
    view! {<div class="row wrap modes">{toggle(&["Day","Week"],weekly)}{toggle(&["Count","%"],share)}</div>
    {move ||{
        let (data,step)=if weekly.get()==0 {(&daily,1)}else{(&weekly_data,7)};
        columns(data,range,step,Unit::Count,share.get()==1)
    }}}
}

/// Each mark opens the population used for that day's statistic.
struct Point {
    day: i64,
    values: [Option<f64>; 5],
    title: String,
    row: Row,
    out: bool,
}

pub(super) fn first_pass(chart: &[ChartDay], first: &Series, range: DateRange) -> impl IntoView {
    let points = chart
        .iter()
        .filter_map(|d| {
            let day = day_of(d.day);
            let row = first.get(&day)?.first()?.clone();
            let title = format!(
                "{} · {} first pass ({} orders) · limits {}–{}",
                date_of(Some(d.day)),
                pct(d.p),
                d.n,
                pct(d.lower),
                pct(d.upper)
            );
            Some(Point {
                day,
                values: [d.p, None, d.lower, d.upper, d.center],
                title,
                row,
                out: d.out,
            })
        })
        .collect();
    let flags=chart.iter().filter(|d|d.out).map(|d|view!{<div class="small no">{format!("{} · Outside limits · {} {}",label(day_of(d.day)),pct(d.p),d.cause.as_deref().unwrap_or_default())}</div>}).collect_view();
    view! {{lines(points,range,1.,Unit::Count)}<div class="limits-note tiny muted">"Dashed lines: previous 60 days’ average and 3σ limits."{flags}</div>}
}

pub(super) fn lead(series: &Series, range: DateRange, unit: Unit) -> impl IntoView {
    let mut max = 1.;
    let points = series
        .iter()
        .map(|(&day, rows)| {
            let row = rows[0].clone();
            // Contributors are sorted longest first. Use nearest-rank percentiles.
            let at = |p: usize| row.contributors[row.count - (row.count * p).div_ceil(100)].value;
            let (median, p90) = (at(50), at(90));
            max = f64::max(max, p90);
            let title = format!(
                "{} · median {} · P90 {}",
                label(day),
                amount(unit, median),
                amount(unit, p90)
            );
            Point {
                day,
                values: [Some(median), Some(p90), None, None, None],
                title,
                row,
                out: false,
            }
        })
        .collect();
    lines(points, range, max, unit)
}

fn lines(points: Vec<Point>, range: DateRange, max: f64, unit: Unit) -> AnyView {
    if points.is_empty() {
        return view! {<p class="small muted">"No matching observations in this period."</p>}
            .into_any();
    }
    let pick = Pick::new(None);
    let peak = if unit == Unit::Count {
        "100%".into()
    } else {
        amount(unit, max)
    };
    let tip = RwSignal::new(String::new());
    let x = |day: i64| (day - range.from) as f64 * 98. / (range.days() - 1).max(1) as f64 + 1.;
    let y = |v: f64| 96. - 92. * v / max;
    let paths = ["yield", "slow", "limit", "limit", "center"]
        .iter()
        .enumerate()
        .map(|(i, class)| {
            let mut path = String::new();
            let mut previous = None;
            for p in &points {
                if let Some(v) = p.values[i] {
                    let command = if previous == Some(p.day - 1) {
                        "L"
                    } else {
                        "M"
                    };
                    path.push_str(&format!("{command}{} {} ", x(p.day), y(v)));
                    previous = Some(p.day);
                }
            }
            view! {<path class=*class d=path></path>}
        })
        .collect_view();
    let mut marks = vec![];
    for p in &points {
        for (i, v) in p.values[..2].iter().enumerate() {
            if let Some(v) = v {
                let mut row = p.row.clone();
                row.key = if p.out {
                    "escaped"
                } else if i == 0 {
                    "accepted"
                } else {
                    "changes"
                }
                .into();
                marks.push(mark(
                    p.title.clone(),
                    &row,
                    unit,
                    pick,
                    tip,
                    format!("top:{}%;left:{}%", y(*v), x(p.day)),
                ));
            }
        }
    }
    let table = points.into_iter().map(|p| (p.title, p.row)).collect();
    view!{<div class="plot">
        <div class="row tiny muted"><span>{peak}</span><span class="right">{tip}</span></div>
        <div class="line-plot"><svg class="pchart" viewBox="0 0 100 100" preserveAspectRatio="none">{paths}</svg>{marks}</div>
        {axis(range)}
    </div>{data_table(table,unit,pick)}{detail(pick)}}.into_any()
}
