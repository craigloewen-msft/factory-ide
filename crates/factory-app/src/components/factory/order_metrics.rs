//! A work order's Metrics tab: what it cost, by model and by stage.

use super::dashboard::tokens;
use super::metrics::{pct, usd};
use factory_core::metrics::{order_spend, OrderSpend, SpendRow};
use factory_core::{Cost, WorkItem};
use leptos::prelude::*;

#[component]
pub(super) fn OrderMetrics(item: Memo<Option<WorkItem>>) -> impl IntoView {
    let spend = Memo::new(move |_| item.with(|i| i.as_ref().map(order_spend)));
    view! { <div class="dashboard order-metrics">{move || spend.get().map(breakdown)}</div> }
}

fn breakdown(s: OrderSpend) -> AnyView {
    if s.total.requests == 0 && s.total.tokens() == 0 {
        return view! {
            <div class="card"><p class="muted">"No model calls yet."</p></div>
        }
        .into_any();
    }
    let rest = || s.unsplit.iter().map(|r| row("within", r));
    let models: Vec<_> = s.models.iter().map(|r| row("", r)).chain(rest()).collect();
    let stages: Vec<_> = s
        .stages
        .iter()
        .flat_map(|stage| {
            let mut whole = stage.row.clone();
            if stage.before_fix {
                whole.label += ", before the fix";
            }
            let within = stage.models.iter().map(|r| row("within", r));
            std::iter::once(row("stage", &whole)).chain(within)
        })
        .chain(rest())
        .collect();
    let split = !s.models.is_empty();
    view! {
        <div class="card">
            <div class="summary-stat">
                <strong>{price(&s.total)}</strong>
                {format!(
                    "{} \u{b7} {} tokens in \u{b7} {} tokens out",
                    model_calls(s.total.requests),
                    tokens(s.total.tokens_in as f64),
                    tokens(s.total.tokens_out as f64),
                )}
            </div>
            {(s.partial && s.total.usd.is_some()).then(|| view! {
                <p class="small amber">"Dollars cover only the models with a known price."</p>
            })}
            {(s.unsplit.is_some() && !split).then(|| view! {
                <p class="small">"This order is from before cost was recorded by stage and model, so only its total is known."</p>
            })}
            <p class="small muted">
                "Counts the agents at each stage and their helpers, at list prices. Intake's triage and Ask Copilot are not included."
            </p>
        </div>
        {split.then(|| view! {
            {table("Cost by model", "Model", models)}
            {table("Cost by stage", "Stage", stages)}
        })}
    }
    .into_any()
}

fn table(title: &'static str, what: &'static str, rows: Vec<AnyView>) -> impl IntoView {
    view! {
        <div class="card table-wrap">
            <h2>{title}</h2>
            <table class="t small spend-table">
                <thead><tr>
                    <th>{what}</th><th>"Cost"</th><th>"Share"</th>
                    <th>"Calls"</th><th>"Tokens in"</th><th>"Tokens out"</th>
                </tr></thead>
                <tbody>{rows}</tbody>
            </table>
        </div>
    }
}

fn row(class: &'static str, r: &SpendRow) -> AnyView {
    let width = r.share.unwrap_or(0.0) * 100.0;
    view! {
        <tr class=class>
            <td>{r.label.clone()}</td>
            <td>{price(&r.cost)}</td>
            <td class="bar-cell">
                <i class="blue" style=format!("width:{width:.1}%")></i>
                <span>{share(r.share)}</span>
            </td>
            <td>{r.cost.requests}</td>
            <td>{tokens(r.cost.tokens_in as f64)}</td>
            <td>{tokens(r.cost.tokens_out as f64)}</td>
        </tr>
    }
    .into_any()
}

pub(super) fn model_calls(n: u64) -> String {
    format!("{n} model call{}", if n == 1 { "" } else { "s" })
}

fn price(cost: &Cost) -> String {
    match cost.usd {
        None => "No price".into(),
        Some(x) if x > 0.0 && x < 0.005 => "<$0.01".into(),
        known => usd(known),
    }
}

fn share(x: Option<f64>) -> String {
    match x {
        Some(x) if x > 0.0 && x < 0.005 => "<1%".into(),
        x => pct(x),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use factory_core::{CityId, Pipeline, WorkItemId};

    const OPUS: &str = "copilot/claude-opus-5.5";

    fn order(line: Pipeline, stage: usize) -> WorkItem {
        let id = WorkItemId::numbered(1);
        let mut item = WorkItem::new(id, CityId::new("web"), "Fix dates", line, None);
        item.stage = stage;
        item
    }

    /// The tab's words, a space between one element and the next.
    fn words(item: &WorkItem) -> String {
        let html = Owner::new().with(|| breakdown(order_spend(item)).to_html());
        let text = html.split('<').filter_map(|t| t.split_once('>'));
        let text: Vec<&str> = text.map(|(_, t)| t.trim()).collect();
        let text: Vec<&str> = text.into_iter().filter(|t| !t.is_empty()).collect();
        text.join(" ").replace("&lt;", "<")
    }

    #[test]
    fn each_model_and_stage_has_its_figures() {
        let mut item = order(Pipeline::bug_fix(), 1);
        item.note_usage(OPUS, 1_000_000, 0);
        item.stage = 4;
        item.note_usage(OPUS, 3_000_000, 0);
        item.note_usage("copilot/mai-code-2-flash", 1_000, 0);
        let words = words(&item);
        for want in [
            "$20.00 3 model calls \u{b7} 4.0M tokens in \u{b7} 0 tokens out",
            "copilot/claude-opus-5.5 $20.00 100% 2 4.0M 0",
            "Design $5.00 25% 1 1.0M 0",
            "Build $15.00 75% 2 3.0M 0",
            "copilot/mai-code-2-flash <$0.01 <1% 1 1.0k 0",
        ] {
            assert!(words.contains(want), "no {want:?} in {words}");
        }
        assert!(!words.contains("known price") && !words.contains("Not split"));
    }

    #[test]
    fn what_cannot_be_priced_or_split_says_so() {
        let mut item = order(Pipeline::bug_fix(), 4);
        assert!(words(&item).contains("No model calls yet"));

        item.note_usage("copilot/mai-code-2", 2_000, 0);
        let unpriced = words(&item);
        assert!(unpriced.contains("copilot/mai-code-2 No price 100% 1"));
        item.note_usage(OPUS, 1_000_000, 0);
        let mixed = words(&item);
        assert!(mixed.contains("copilot/mai-code-2 No price \u{2014} 1"));
        assert!(mixed.contains("only the models with a known price"));

        let mut old = order(Pipeline::bug_fix(), 4);
        old.cost.add(OPUS, 1_000_000, 0);
        let total = words(&old);
        assert!(
            total.contains("$5.00 1 model call \u{b7}")
                && total.contains("only its total is known")
        );
        assert!(!total.contains("Cost by"), "no empty tables: {total}");
        old.note_usage(OPUS, 1_000_000, 0);
        assert!(words(&old).contains("Not split by stage and model $5.00 50%"));

        let mut fix = order(Pipeline::pr_review(), 1);
        fix.note_usage(OPUS, 1_000_000, 0);
        fix.line = Pipeline::feature();
        assert!(words(&fix).contains("Agent review, before the fix $5.00"));
    }
}
