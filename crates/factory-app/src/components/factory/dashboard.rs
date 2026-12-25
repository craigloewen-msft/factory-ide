//! Question-led metrics views. Chart marks and table rows use the same contributors.
use super::metrics::{pct, span, usd};
use super::shell::project_href;
use crate::app::KingdomState;
use factory_core::insights::{
    self, Breakdown, Contributor, Decisions, Insights, Row, Series, Split, ToolRow,
};
use factory_core::range::{day_of, iso, label, DateRange};
use factory_core::{WatchOutcome, WorkItem};
use leptos::prelude::*;

mod charts;
mod time;
use charts::*;

#[derive(Clone, Copy, PartialEq)]
enum Unit {
    Tokens,
    Ms,
    Hours,
    HoursPerOrder,
    Count,
    Dollars,
}
pub(crate) fn tokens(n: f64) -> String {
    let n = n.max(0.0);
    if n >= 1e6 {
        format!("{:.1}M", n / 1e6)
    } else if n >= 1e3 {
        format!("{:.1}k", n / 1e3)
    } else {
        format!("{n:.0}")
    }
}

fn amount(unit: Unit, v: f64) -> String {
    match unit {
        Unit::Dollars => usd(Some(v)),
        Unit::Tokens => tokens(v),
        Unit::Ms => span(Some(v as i64)),
        Unit::Hours | Unit::HoursPerOrder => time::hours(v as i64),
        Unit::Count => format!("{v:.0}"),
    }
}

/// The colour an outcome is drawn in.
fn tone(key: &str) -> &'static str {
    match key {
        "accepted" | "verified" | "shipped" => "green",
        "changes" | "rework" | "watching" => "amber",
        "waiting" | "you" | "queued" | "blocked" | "stopped" | "quiet" => "amber",
        "fix" | "done" | "cost" | "working" => "blue",
        "closed" | "floor" => "violet",
        "scrapped" | "escaped" => "red",
        _ => "grey",
    }
}

fn history(order: &WorkItem) -> impl IntoView {
    let mut rounds = [0, 0];
    let verdicts = order
        .verdicts
        .iter()
        .map(|v| {
            let design = insights::is_design(order, v);
            let station = if design { "Design QC" } else { "Ship QC" };
            let n = &mut rounds[design as usize];
            *n += 1;
            let date =
                v.at.map(|a| iso(day_of(a)))
                    .unwrap_or_else(|| "Undated".into());
            let (_, result) = insights::outcome_of(&v.verdict, design);
            view! {<div>{format!("{date} · {station} #{n} · {result}")}</div>}
        })
        .collect_view();
    let finish = order
        .finished()
        .map(|t| format!("{} · {}", iso(day_of(t)), order.state.label()));
    let watch = order.outcome.as_ref().map(|o| match o {
        WatchOutcome::Escaped { at, signal } => format!(
            "{} · Escaped: {signal}",
            at.map(|a| iso(day_of(a)))
                .unwrap_or_else(|| "Undated".into())
        ),
        _ => o.label().into(),
    });
    view! {<div class="order-history muted">{verdicts}<div>{finish}</div><div>{watch}</div></div>}
}

/// Order histories already arrive through the shell. Resolve only the visible page.
fn contributors(list: &[Contributor], unit: Unit) -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let list = list.to_vec();
    let limit = RwSignal::new(insights::CONTRIBUTORS);
    move || {
        let page = &list[..list.len().min(limit.get())];
        let items = state.items.with(|orders| {
            page.iter().map(|c| {
                let href = project_href(&format!("/order/{}", c.id), &state.project.get_untracked());
                let order = orders.iter().find(|i| i.id.as_str() == c.id);
                let name = order.map(|i| format!("{} · {} · {}", i.title, i.project, i.state.label()));
                let value = if unit == Unit::Dollars {
                    usd(order.and_then(|o| o.cost.usd))
                } else if unit == Unit::Tokens {
                    format!("{} tokens", tokens(c.value))
                } else {
                    amount(unit, c.value)
                };
                view! {
                    <li>
                        <a href=href class="mono">{c.id.clone()}</a>
                        <details class="grow"><summary>{name}</summary>{order.map(history)}</details>
                        <span>{value}</span>
                    </li>
                }
            }).collect_view()
        });
        view! {<ul class="contributors">{items}</ul>
        {(page.len()<list.len()).then(||view!{<button class="btn sm" on:click=move |_|limit.update(|n|*n+=insights::CONTRIBUTORS)>"Show more"</button>})}}
    }
}

fn undated(n: usize, noun: &'static str) -> impl IntoView {
    (n>0).then(||view!{<p class="small muted">{format!("Excluded {n} undated {noun} from the timeline.")}</p>})
}

fn order_count(n: usize) -> String {
    format!("{n} {}", if n == 1 { "order" } else { "orders" })
}

fn ratio(n: usize, total: usize) -> String {
    pct((total > 0).then(|| n as f64 / total as f64))
}

fn toggle(labels: &'static [&'static str], selected: RwSignal<usize>) -> impl IntoView {
    view! {<div class="seg row wrap">{labels.iter().enumerate().map(move |(i,label)|view!{
        <button class="btn sm" class:on=move ||selected.get()==i aria-pressed=move ||(selected.get()==i).to_string() on:click=move |_|selected.set(i)>{*label}</button>
    }).collect_view()}</div>}
}

#[component]
fn Card(#[prop(into)] title: String, children: Children) -> impl IntoView {
    let wide = RwSignal::new(false);
    let table = RwSignal::new(false);
    view! {<section class="card measure" class:wide=move ||wide.get() class:tabular=move ||table.get()>
        <h2>{title}</h2>
        {children()}
        <div class="card-options">
            <button on:click=move |_|table.update(|v| *v = !*v)>{move ||if table.get(){"View as chart"}else{"View as table"}}</button>
            <button on:click=move |_|wide.update(|v| *v = !*v)>{move ||if wide.get(){"Collapse"}else{"Expand"}}</button>
        </div>
    </section>}
}
/// Ranked bars; each opens onto the orders that contributed.
fn ranked(rows: &[Row], unit: Unit) -> AnyView {
    if rows.is_empty() {
        return view! { <p class="muted small">"Nothing measured in this window."</p> }.into_any();
    }
    let top = rows
        .iter()
        .map(|r| r.value)
        .fold(f64::MIN_POSITIVE, f64::max);
    rows.iter()
        .map(|r| {
            let tip = if unit == Unit::HoursPerOrder {
                format!("{} · {}", amount(unit, r.value), order_count(r.count))
            } else if unit == Unit::Count && r.value == r.count as f64 {
                format!("{} · {}", order_count(r.count), pct(Some(r.share)))
            } else {
                format!(
                    "{} \u{b7} {} \u{b7} {}{}",
                    amount(unit, r.value),
                    pct(Some(r.share)),
                    order_count(r.count),
                    r.usd
                        .map(|u| format!(" \u{b7} ${u:.2}"))
                        .unwrap_or_default()
                )
            };
            rank(r, tip, r.value / top, unit)
        })
        .collect_view()
        .into_any()
}

fn rank(r: &Row, tip: String, fraction: f64, unit: Unit) -> impl IntoView {
    let open = RwSignal::new(false);
    let list = r.contributors.clone();
    view! {
        <details class="rank" on:toggle=move |e|open.set(event_target::<web_sys::HtmlDetailsElement>(&e).open())>
            <summary>
                <span class="rank-label">{r.label.clone()}</span>
                <span class="rank-bar"><i class=tone(&r.key) style=format!("width:{:.1}%", fraction * 100.0)></i></span>
                <span class="rank-value">{tip}</span>
            </summary>
            {move ||open.get().then(||contributors(&list,unit))}
        </details>
    }
}

fn model_usage(rows: &[Row]) -> AnyView {
    let mut models: Vec<_> = rows.iter().collect();
    models.sort_by(|a, b| {
        b.usd
            .partial_cmp(&a.usd)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let Some(top) = models.first().and_then(|r| r.usd) else {
        return view! {
            {(!rows.is_empty()).then(|| view! { <h3>"Token usage · no prices available"</h3> })}
            {ranked(rows, Unit::Tokens)}
        }
        .into_any();
    };
    let total: f64 = models.iter().filter_map(|r| r.usd).sum();
    let ranks = models
        .into_iter()
        .map(|r| {
            let cost = match r.usd {
                Some(value) if total > 0.0 => {
                    format!("{} · {}", usd(r.usd), pct(Some(value / total)))
                }
                Some(_) => usd(r.usd),
                None => "Price unavailable".into(),
            };
            let tip = format!(
                "{cost} · {} tokens · {}",
                tokens(r.value),
                order_count(r.count)
            );
            let fraction = if top > 0.0 {
                r.usd.unwrap_or_default() / top
            } else {
                0.0
            };
            // Per-order contributions are model tokens, not the whole order's cost.
            rank(r, tip, fraction, Unit::Tokens)
        })
        .collect_view();
    view! { <h3>"Spend by model"</h3>{ranks} }.into_any()
}

fn legend(rows: &[Row]) -> impl IntoView {
    rows.iter()
        .map(|r| {
            let open = RwSignal::new(false);
            let list = r.contributors.clone();
            view! {
                <details class="legend-row" on:toggle=move |e|open.set(event_target::<web_sys::HtmlDetailsElement>(&e).open())>
                    <summary>
                        <span class=format!("swatch {}", tone(&r.key))></span>
                        <span class="grow">{r.label.clone()}</span>
                        <b>{pct(Some(r.share))}</b>
                        <span class="tiny faint">{format!("{:.0}", r.value)}</span>
                    </summary>
                    {move ||open.get().then(||contributors(&list,Unit::Count))}
                </details>
            }
        })
        .collect_view()
}

pub(super) fn panel(
    m: &Insights,
    tab: &str,
    design: bool,
    range: DateRange,
    model: &str,
    kind: &str,
) -> AnyView {
    let led = if model.is_empty() {
        "All models".into()
    } else {
        format!("Orders led by {model} · most tokens, otherwise build model")
    };
    let body = match tab {
        "flow" => flow(m, range),
        "quality" => quality(m, range),
        "cost" => cost(m, range, model),
        "time" => time::time(m, range, kind),
        _ => performance(
            if design {
                m.design.clone()
            } else {
                m.ship.clone()
            },
            design,
            range,
        ),
    };
    view! {<div class="scope-note tiny muted">{led}" · UTC dates"</div>{body}}.into_any()
}

fn performance(d: Decisions, design: bool, range: DateRange) -> AnyView {
    let station = if design { "Design QC" } else { "Ship QC" };
    if d.verdicts == 0 {
        return view!{<div class="card"><h2>{format!("No {station} decisions in this period")}</h2><p class="small muted">"Try another station, date range, project or model."</p>{undated(d.undated,"decisions")}</div>}.into_any();
    }
    let title = format!("What were the outcomes at {station}?");
    let first = format!("{} of {}", d.first_time, d.first_reviews);
    let intro = format!(
        "{} {} on {}",
        d.verdicts,
        if d.verdicts == 1 {
            "decision"
        } else {
            "decisions"
        },
        order_count(d.items)
    );
    let trend_view = trend(&d, range);
    view!{
        {undated(d.undated,"decisions")}
        <div class="measure-grid">
            <Card title=title>
                <div class="small muted">{intro}" · Open a result for orders"</div>
                {outcomes(&d.outcomes,d.verdicts)}
            </Card>
            <Card title="How did the outcome mix change?">{trend_view}</Card>
            <Card title="How often did work pass on the first try?">
                <div class="summary-stat"><strong>{ratio(d.first_time,d.first_reviews)}</strong>{format!("{first} first reviews at {station}")}</div>
                {first_pass(&d.chart,&d.first,range)}
            </Card>
            <Card title="Which orders needed several rounds?">
                <div class="small muted">"Decisions per order in this period. Expand for full histories."</div>
                <div class="ranks">{ranked(&d.attempts,Unit::Count)}</div>
                <h3>"Where are those orders now?"</h3>{stack(&d.ended)}{legend(&d.ended)}
            </Card>
        </div>
        {comparisons(vec![d.by_project,d.by_model,d.by_line],true)}
    }.into_any()
}

fn flow(m: &Insights, range: DateRange) -> AnyView {
    let d = m.delivery.clone();
    let stopped = m.stops.clone();
    let missing = m.undated_stops;
    let n: usize = d.rework.iter().map(|r| r.count).sum();
    let floor = d.floor.first().map_or(0, |r| r.count);
    let totals = |key: &str| {
        d.finished
            .values()
            .flatten()
            .filter(|r| r.key == key)
            .map(|r| r.count)
            .sum::<usize>()
    };
    let (shipped, done, scrapped) = (totals("shipped"), totals("done"), totals("scrapped"));
    view!{
        <div class="measure-grid">
            <Card title="How much work finished?">
                <div class="summary-stat"><strong>{d.completed}</strong><span class="green">{format!("{shipped} shipped")}</span><span class="blue">{format!("{done} reviews done")}</span><span class="red">{format!("{scrapped} scrapped")}</span></div>
                {columns(&d.finished,range,1,Unit::Count,false)}
                <details class="small"><summary>{format!("On the floor now · {floor} live orders")}</summary>{d.floor.first().map(|r|contributors(&r.contributors,Unit::Count))}</details>
            </Card>
            <Card title="How long did completed orders take?">
                <div class="summary-stat"><span class="green">{format!("Median {}",span(d.median))}</span><span class="amber">{format!("90th percentile {}",span(d.p90))}</span></div>
                {lead(&d.lead,range,Unit::Ms)}
            </Card>
            <Card title="What stopped work or sent it back?">
                <h3>"Stops in this period"</h3>{ranked(&stopped,Unit::Count)}{undated(missing,"stops")}
                <h3>{format!("Rework · {} of {} completed orders ({})",n,d.completed,ratio(n,d.completed))}</h3>
                {ranked(&d.rework,Unit::Count)}
            </Card>
        </div>
    }.into_any()
}

fn quality(m: &Insights, range: DateRange) -> AnyView {
    let d = m.delivery.clone();
    let n: usize = d.shipments.iter().map(|r| r.count).sum();
    let escapes: usize = d.escapes.values().flatten().map(|r| r.count).sum();
    view!{
        <div class="measure-grid">
            <Card title="Of the orders we shipped, how many held up?">
                <div class="summary-stat"><strong>{n}</strong>"shipped in this period · status today"</div>
                {stack(&d.shipments)}{legend(&d.shipments)}
                <p class="small muted">"Still watching means the outcome is pending. An escape is a problem found after shipping."</p>
            </Card>
            <Card title="When did problems surface?">
                <div class="summary-stat"><strong>{escapes}</strong>"detected in this period, including earlier shipments"</div>
                {columns(&d.escapes,range,1,Unit::Count,false)}{undated(d.undated_escapes,"escapes")}
            </Card>
        </div>
        {(n>0).then(||comparisons(vec![d.by_line,d.by_builder],false))}
    }.into_any()
}

fn cost(m: &Insights, range: DateRange, model: &str) -> AnyView {
    let d = m.delivery.clone();
    let spend = m.spend.clone();
    let total = d.settled.first().cloned().unwrap_or_default();
    let verified = d
        .shipments
        .iter()
        .find(|r| r.key == "verified")
        .cloned()
        .unwrap_or_default();
    let currency = RwSignal::new(usize::from(total.usd.is_none()));
    let scope = if model.is_empty() {
        "all models"
    } else {
        model
    };
    let usage = format!(
        "Usage by {scope} · {} orders · {} tokens · {}",
        m.touched,
        m.tokens,
        usd(m.usd)
    );
    let partial = m.partial_usage;
    let models = m.usage.clone();
    view!{
        <div class="measure-grid">
            <Card title="What did each verified outcome cost?">
                {toggle(&["Dollars","Tokens"],currency)}
                {move ||{
                    let dollars=currency.get()==0;
                    let unit=if dollars{Unit::Dollars}else{Unit::Tokens};
                    let cost=if dollars{usd(total.usd)}else{tokens(total.value)};
                    let per=if verified.count==0 {"—".into()}else if dollars {usd(total.usd.map(|u|u/verified.count as f64))}else{tokens(total.value/verified.count as f64)};
                    view!{
                        <div class="summary-stat"><strong>{per}</strong>"per verified order"</div>
                        <details class="small"><summary>{format!("{cost} across {} settled orders, including scrap and escapes",total.count)}</summary>{contributors(&total.contributors,unit)}</details>
                        <details class="small"><summary>{format!("Divided by {} now verified",verified.count)}</summary>{contributors(&verified.contributors,Unit::Count)}</details>
                        <h3>"Total spend by finish date"</h3>
                        {columns(&d.cost,range,1,unit,false)}
                    }
                }}
                {d.partial.then(||view!{<p class="small amber">"Incomplete pricing · dollar totals and build costs include known prices only."</p>})}
            </Card>
            <Card title="Which stages and models used the most?">
                <p class="small">{usage}</p>
                <p class="small muted">"Orders finished or last updated in this period. Includes helper calls, not other models’ usage."</p>
                {partial.then(||view!{<p class="small amber">"Incomplete pricing · known prices only."</p>})}
                {breakdown(spend,Unit::Tokens,0,&["Stage","Project","Model","Line"])}
                {models.into_iter().map(|r|view!{<details class="small"><summary>{format!("{} · {} requests",r.model,r.requests)}</summary>{format!("{} orders · {} input tokens · {} output tokens",r.items,r.tokens_in,r.tokens_out)}</details>}).collect_view()}
            </Card>
        </div>
        {(!d.builders.is_empty()).then(||view!{<div class="card table-wrap"><h2>"What did the builder cost versus the whole order?"</h2>
            <table class="t small"><thead><tr><th>"Build model"</th><th>"Settled"</th><th>"Builder / order"</th><th>"Whole order"</th></tr></thead>
            <tbody>{d.builders.into_iter().map(|b|view!{<tr><td>{b.model}</td><td>{b.finished}</td><td>{usd(b.usd_per_item)}</td><td>{usd(b.order_usd_per_item)}</td></tr>}).collect_view()}</tbody></table>
        </div>})}
        <ToolsTab rows=m.tools.clone()/>{undated(m.undated_actions,"actions")}
    }.into_any()
}

/// Stage times are contributions to the average order. For a group of orders,
/// only the measured orders in that group belong in the average.
fn time_per_order(rows: &mut [Row], all_orders: Option<usize>) {
    for row in rows.iter_mut() {
        let count = all_orders.unwrap_or(row.count);
        row.value /= count as f64;
    }
    if all_orders.is_none() {
        rows.sort_by(|a, b| b.value.total_cmp(&a.value));
    }
}

/// `orders` offers an average per order; 0 offers none.
fn breakdown(
    b: Breakdown,
    unit: Unit,
    orders: usize,
    groups: &'static [&'static str],
) -> impl IntoView {
    breakdown_with_selection(b, unit, orders, groups, RwSignal::new(0))
}

fn breakdown_with_selection(
    b: Breakdown,
    unit: Unit,
    orders: usize,
    groups: &'static [&'static str],
    by: RwSignal<usize>,
) -> impl IntoView {
    let avg = RwSignal::new(0);
    let is_model_usage = move || unit == Unit::Tokens && by.get() == 2;
    let views = [b.by_stage, b.by_project, b.by_model, b.by_line];
    view! {
        <div class="row wrap">{toggle(groups,by)}
            {(orders>0).then(||toggle(&["Total","Per order"],avg))}
        </div>
        <div class="ranks" class:model-usage=is_model_usage>{move ||{
            let group = by.get();
            let rows = &views[group];
            if is_model_usage() {
                model_usage(rows)
            } else if avg.get() == 1 {
                let mut averages = rows.clone();
                time_per_order(&mut averages, (group == 0).then_some(orders));
                ranked(&averages, Unit::HoursPerOrder)
            } else {
                ranked(rows, unit)
            }
        }}</div>
    }
}
#[derive(Clone, Copy, PartialEq)]
enum Sort {
    Calls,
    Time,
    Tokens,
    Refused,
}

fn tools_by(rows: &[ToolRow], sort: Sort) -> Vec<ToolRow> {
    let mut v = rows.to_vec();
    match sort {
        Sort::Calls => v.sort_by_key(|t| std::cmp::Reverse(t.calls)),
        Sort::Time => v.sort_by_key(|t| std::cmp::Reverse(t.avg_ms)),
        Sort::Tokens => v.sort_by_key(|t| std::cmp::Reverse(t.est_tokens)),
        Sort::Refused => v.sort_by_key(|t| std::cmp::Reverse(t.refused)),
    }
    v
}

#[component]
fn ToolsTab(rows: Vec<ToolRow>) -> impl IntoView {
    if rows.is_empty() {
        return view! {
            <div class="card"><p class="muted small">"No actions recorded in this window."</p></div>
        }
        .into_any();
    }
    let (sort, set_sort) = signal(Sort::Calls);
    let rows = StoredValue::new(rows);
    let max = |f: fn(&ToolRow) -> f64| {
        rows.with_value(|r| r.iter().map(f).fold(f64::MIN_POSITIVE, f64::max))
    };
    let (top_calls, top_ms, top_tok) = (
        max(|t| t.calls as f64),
        max(|t| t.avg_ms.unwrap_or_default() as f64),
        max(|t| t.est_tokens as f64),
    );
    let head = move |label: &'static str, s: Sort| {
        view! {
            <th class="sortable" class:on=move || sort.get() == s ><button class="sort-btn" on:click=move |_| set_sort.set(s)>{label}</button></th>
        }
    };
    let body = move || {
        rows.with_value(|r| tools_by(r, sort.get()))
            .into_iter()
            .map(|t| {
                let cell = |v: f64, top: f64, text: String, tone: &'static str| view! {
                    <td class="bar-cell">
                        <i class=tone style=format!("width:{:.1}%", v / top * 100.0)></i>
                        <span>{text}</span>
                    </td>
                };
                let fail = pct((t.calls > 0).then(|| t.refused as f64 / t.calls as f64));
                let projects = t.by_project.iter().map(|(p, n)| format!("{p} {n}")).collect::<Vec<_>>().join(", ");
                let models = t.by_model.iter().map(|(p, n)| format!("{p} {n}")).collect::<Vec<_>>().join(", ");
                view! {
                    <tr>
                        <td class="mono">
                            <details>
                                <summary>{t.tool.clone()}</summary>
                                <div class="tiny faint">{format!("Projects: {projects}")}</div>
                                <div class="tiny faint">{format!("Models: {models}")}</div>
                                {contributors(&t.contributors, Unit::Count)}
                            </details>
                        </td>
                        {cell(t.calls as f64, top_calls, t.calls.to_string(), "blue")}
                        {cell(t.avg_ms.unwrap_or_default() as f64, top_ms, span(t.avg_ms), "amber")}
                        {cell(t.est_tokens as f64, top_tok, tokens(t.est_tokens as f64), "violet")}
                        <td class:no={t.refused > 0} title="Cut off: calls stopped by a server restart or a halt, not failed by the tool.">
                            {format!("{} ({fail})", t.refused)}
                            {(t.interrupted > 0).then(|| view! { <div class="tiny faint">{format!("{} cut off", t.interrupted)}</div> })}
                        </td>
                        <td>{t.items}</td>
                    </tr>
                }
            })
            .collect_view()
    };
    view! {
        <div class="card">
            <h2>"Which actions do agents use most?"</h2>
            <p class="sub small">
                "Actions by date of use. Tokens are estimated from the size of \
                 what came back, which the next request has to carry. Click a heading to sort; \
                 open a tool for the orders that used it most."
            </p>
            <table class="t small tools-table">
                <thead>
                    <tr>
                        <th>"Tool"</th>
                        {head("Calls", Sort::Calls)}
                        {head("Avg time", Sort::Time)}
                        {head("Est. tokens", Sort::Tokens)}
                        {head("Refused", Sort::Refused)}
                        <th>"Orders"</th>
                    </tr>
                </thead>
                <tbody>{body}</tbody>
            </table>
        </div>
    }
    .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_bar_widths_follow_spend_not_token_counts() {
        let model = |name: &str, tokens: f64, cost: f64| Row {
            key: name.into(),
            label: name.into(),
            value: tokens,
            share: tokens / 1_100.0,
            count: 1,
            usd: Some(cost),
            ..Default::default()
        };
        let spend = Breakdown {
            by_model: vec![
                model("high-volume", 1_000.0, 4.0),
                model("high-cost", 100.0, 12.0),
            ],
            ..Default::default()
        };
        let html = Owner::new().with(|| {
            let by = RwSignal::new(2); // Model
            breakdown_with_selection(spend, Unit::Tokens, 0, &["Stage"], by)
                .into_view()
                .to_html()
        });
        let width = |name: &str| {
            let row = html
                .split_once(name)
                .unwrap()
                .1
                .split_once("</summary>")
                .unwrap()
                .0;
            let fill = row.split_once("width:").unwrap().1;
            fill.split_once('%')
                .unwrap()
                .0
                .trim()
                .parse::<f64>()
                .unwrap()
        };
        let expensive = width("high-cost");
        let cheap = width("high-volume");
        assert!(
            (expensive - 100.0).abs() < 0.1 && (cheap - 100.0 / 3.0).abs() < 0.1,
            "expected $12 and $4 bars to fill 100% and 33.3% of their tracks, got {expensive}% and {cheap}%"
        );
        assert!(html.find("high-cost").unwrap() < html.find("high-volume").unwrap());
        assert!(html.contains("$12.00 · 75% · 100 tokens"));
        assert!(html.contains("$4.00 · 25% · 1.0k tokens"));
    }

    #[test]
    fn model_usage_compares_only_known_costs() {
        let render = |prices: &[Option<f64>]| {
            let rows: Vec<_> = prices
                .iter()
                .map(|&usd| Row {
                    value: 50.0,
                    usd,
                    ..Default::default()
                })
                .collect();
            Owner::new().with(|| model_usage(&rows).to_html())
        };
        let mixed = render(&[None, Some(0.), Some(2.), Some(2.)]);
        assert_eq!(mixed.matches("$2.00 · 50%").count(), 2);
        assert_eq!(mixed.matches("width:100.0%").count(), 2);
        assert_eq!(mixed.matches("width:0.0%").count(), 2);
        assert!(mixed.contains("$0.00 · 0%"));
        assert!(mixed.contains("Price unavailable"));
        let zero = render(&[Some(0.)]);
        assert!(zero.contains("width:0.0%"));
        assert!(zero.contains("$0.00 · 50 tokens"));
        assert!(render(&[Some(0.01)]).contains("$0.01 · 100%"));
        let unknown = render(&[None]);
        assert!(unknown.contains("Token usage · no prices available"));
        assert!(unknown.contains("width:100.0%"));
        assert!(render(&[]).contains("Nothing measured"));
    }

    #[test]
    fn per_order_ranks_groups_by_their_own_measured_orders() {
        let mut rows = [
            Row {
                value: 360.,
                count: 6,
                ..Default::default()
            },
            Row {
                value: 252.,
                count: 1,
                ..Default::default()
            },
        ];
        let mut stages = rows.clone();
        time_per_order(&mut rows, None);
        assert_eq!(rows[0].count, 1);
        assert_eq!(rows[0].value, 252.);
        assert_eq!(rows[1].value, 60.);

        time_per_order(&mut stages, Some(7));
        assert_eq!(stages[1].value, 36.);
    }

    #[test]
    fn tokens_read_in_thousands_and_millions() {
        assert_eq!(tokens(950.0), "950");
        assert_eq!(tokens(12_300.0), "12.3k");
        assert_eq!(tokens(4_200_000.0), "4.2M");
    }
}
