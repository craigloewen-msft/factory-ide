//! The measurements [`crate::insights`] builds the metrics screen from
//! (SPEC §11): which model built an item, what each model spent, and the
//! first-pass-yield chart. Pure: items and a time in, figures out.
//!
//! First-pass yield is drawn as a p-chart: each day's share of reviewed items
//! accepted the first time, against a centre line and 3σ limits from the 60
//! days before it. A day outside its limits is flagged, with the likely cause
//! when the data shows one (the build model changed).

use crate::pipeline::StageKind;
use crate::work::{Cost, Verdict, WatchOutcome, WorkItem};
use crate::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// How many days before a chart day its limits are drawn from.
pub const BASELINE_DAYS: i64 = 60;

/// Shown for an item that recorded no build model call and whose line names
/// no model: older items, from before spend was kept per stage.
pub const UNRECORDED_MODEL: &str = "unrecorded";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelRow {
    /// The Build stage's model.
    pub model: String,
    pub finished: usize,
    pub first_pass_yield: Option<f64>,
    pub escapes: usize,
    /// This model's own spend per item it built: the calls it made, not
    /// the stages and subagents other models ran on the same orders.
    pub tokens_per_item: Option<u64>,
    pub usd_per_item: Option<f64>,
    /// What a whole order built on this model cost, every model included.
    pub order_usd_per_item: Option<f64>,
}

/// One model's share of the work: every stage and every subagent charged to
/// a finished item, under the model that made the calls.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ModelUsage {
    pub model: String,
    /// Finished items that called it at least once.
    pub items: usize,
    pub requests: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// Dollars, zero where no price is known.
    pub usd: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChartDay {
    /// The day's start.
    pub day: Timestamp,
    /// Items first judged that day.
    pub n: usize,
    pub p: Option<f64>,
    pub center: Option<f64>,
    pub lower: Option<f64>,
    pub upper: Option<f64>,
    /// Outside its limits.
    pub out: bool,
    pub cause: Option<String>,
}

pub(crate) fn lead(item: &WorkItem) -> Option<i64> {
    Some(item.finished()?.0 - item.created_at?.0).filter(|ms| *ms >= 0)
}

/// Nearest-rank percentile of sorted values.
pub(crate) fn percentile(sorted: &[i64], p: usize) -> Option<i64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = (p * sorted.len()).div_ceil(100).max(1);
    Some(sorted[rank - 1])
}

fn ratio(n: usize, of: usize) -> Option<f64> {
    (of > 0).then(|| n as f64 / of as f64)
}

fn first_pass(item: &WorkItem) -> Option<bool> {
    item.verdicts.first().map(|v| v.verdict == Verdict::Accept)
}

fn sum_usd(items: &[&WorkItem]) -> Option<f64> {
    let priced: Vec<f64> = items.iter().filter_map(|i| i.cost.usd).collect();
    (!priced.is_empty()).then(|| priced.iter().sum())
}

/// Usage per model across every finished item's per-stage spend, costliest
/// first. Unlike [`ModelRow`], no line is left out and no item is reduced to
/// one model, so a subagent's model gets a row of its own.
pub(crate) fn model_usage(finished: &[&WorkItem]) -> Vec<ModelUsage> {
    let mut rows: BTreeMap<&str, ModelUsage> = BTreeMap::new();
    for i in finished {
        let mut seen = std::collections::BTreeSet::new();
        for e in &i.spend {
            let row = rows.entry(e.model.as_str()).or_insert_with(|| ModelUsage {
                model: e.model.clone(),
                ..ModelUsage::default()
            });
            if seen.insert(e.model.as_str()) {
                row.items += 1;
            }
            row.requests += e.cost.requests;
            row.tokens_in += e.cost.tokens_in;
            row.tokens_out += e.cost.tokens_out;
            row.usd += e.cost.usd.unwrap_or(0.0);
        }
    }
    let mut rows: Vec<ModelUsage> = rows.into_values().collect();
    rows.sort_by(|a, b| {
        b.usd
            .total_cmp(&a.usd)
            .then((b.tokens_in + b.tokens_out).cmp(&(a.tokens_in + a.tokens_out)))
    });
    rows
}

/// One line of an order's own cost.
#[derive(Debug, Clone, PartialEq)]
pub struct SpendRow {
    pub label: String,
    pub cost: Cost,
    /// Of the order's dollars, or of its tokens when nothing it used has a
    /// known price. `None` for a cost with no price beside ones that have.
    pub share: Option<f64>,
}

/// One stage's cost, and what each model spent there.
#[derive(Debug, Clone, PartialEq)]
pub struct StageSpend {
    pub row: SpendRow,
    /// Spent on the review, before the order moved to the line that fixes
    /// its findings.
    pub before_fix: bool,
    pub models: Vec<SpendRow>,
}

/// What one order cost, by model and by stage. The rows of each, with
/// `unsplit`, add up to `total`.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderSpend {
    pub total: Cost,
    /// Costliest first.
    pub models: Vec<SpendRow>,
    /// In the order the line runs them.
    pub stages: Vec<StageSpend>,
    /// Recorded before spend was kept per stage and model.
    pub unsplit: Option<SpendRow>,
    /// Some of it has no known price, so the dollars are not all of it.
    pub partial: bool,
}

fn unpriced(cost: &Cost) -> bool {
    cost.tokens() > 0 && cost.usd.is_none()
}

pub fn order_spend(item: &WorkItem) -> OrderSpend {
    let total = item.cost;
    let dollars = total.usd.filter(|usd| *usd > 0.0);
    let row = |label: String, cost: Cost| SpendRow {
        label,
        share: match dollars {
            Some(all) => cost.usd.map(|usd| usd / all),
            None => (total.tokens() > 0).then(|| cost.tokens() as f64 / total.tokens() as f64),
        },
        cost,
    };
    let rows = |by: BTreeMap<&str, Cost>| {
        let mut rows: Vec<SpendRow> = by.into_iter().map(|(m, c)| row(m.into(), c)).collect();
        rows.sort_by(|a, b| {
            let usd = |r: &SpendRow| r.cost.usd.unwrap_or(0.0);
            usd(b)
                .total_cmp(&usd(a))
                .then(b.cost.tokens().cmp(&a.cost.tokens()))
        });
        rows
    };

    let mut split = Cost::default();
    let mut models: BTreeMap<&str, Cost> = BTreeMap::new();
    // By what sorts them: what came before the fix first, then the line's order.
    type Key = (bool, usize, &'static str);
    let mut stages: BTreeMap<Key, (StageKind, Cost, BTreeMap<&str, Cost>)> = BTreeMap::new();
    for e in &item.spend {
        split.join(&e.cost);
        models.entry(&e.model).or_default().join(&e.cost);
        let on_line = item
            .line
            .stages
            .get(e.stage)
            .is_some_and(|s| s.kind == e.kind);
        let (_, cost, by) = stages
            .entry((on_line, e.stage, e.kind.key()))
            .or_insert_with(|| (e.kind, Cost::default(), BTreeMap::new()));
        cost.join(&e.cost);
        by.entry(&e.model).or_default().join(&e.cost);
    }
    let stages = stages
        .into_iter()
        .map(|((on_line, index, _), (kind, cost, by))| {
            let of_kind = |upto: usize| {
                let stages = item.line.stages.iter().take(upto);
                stages.filter(|s| s.kind == kind).count()
            };
            // A line may have two stages of a kind.
            let label = if on_line && of_kind(usize::MAX) > 1 {
                format!("{} {}", kind.label(), of_kind(index + 1))
            } else {
                kind.label().to_string()
            };
            StageSpend {
                row: row(label, cost),
                before_fix: !on_line,
                models: rows(by),
            }
        })
        .collect();

    let rest = Cost {
        tokens_in: total.tokens_in.saturating_sub(split.tokens_in),
        tokens_out: total.tokens_out.saturating_sub(split.tokens_out),
        requests: total.requests.saturating_sub(split.requests),
        // The two sums are of the same prices, added in another order.
        usd: total
            .usd
            .map(|usd| usd - split.usd.unwrap_or(0.0))
            .filter(|usd| *usd > 1e-6),
    };
    let unsplit = (rest.tokens() > 0 || rest.requests > 0)
        .then(|| row("Not split by stage and model".into(), rest));
    OrderSpend {
        total,
        partial: item.spend.iter().any(|e| unpriced(&e.cost))
            || unsplit.as_ref().is_some_and(|r| unpriced(&r.cost)),
        models: rows(models),
        stages,
        unsplit,
    }
}

/// The model that built an item: the one that made most of its building
/// stages' model calls, as recorded in its spend. An item with no such
/// record falls back to the model its line names, then to
/// [`UNRECORDED_MODEL`].
pub fn build_model(item: &WorkItem) -> String {
    let mut by: BTreeMap<&str, (u64, u64)> = BTreeMap::new();
    for e in item.spend.iter().filter(|e| e.kind.builds()) {
        let t = by.entry(e.model.as_str()).or_default();
        t.0 += e.cost.requests;
        t.1 += e.cost.tokens_in + e.cost.tokens_out;
    }
    // Most requests, then most tokens; the BTreeMap order breaks a full tie.
    if let Some((m, _)) = by.iter().rev().max_by_key(|(_, t)| **t) {
        return m.to_string();
    }
    item.line
        .stages
        .iter()
        .find(|s| s.kind.builds())
        .and_then(|s| s.model.clone())
        .unwrap_or_else(|| UNRECORDED_MODEL.to_string())
}

pub(crate) fn models(finished: &[&WorkItem]) -> Vec<ModelRow> {
    let mut by: BTreeMap<String, Vec<&WorkItem>> = BTreeMap::new();
    for i in finished.iter().filter(|i| i.line.builds()) {
        by.entry(build_model(i)).or_default().push(i);
    }
    let mut rows: Vec<ModelRow> = by
        .into_iter()
        .map(|(model, mine)| {
            let reviewed = mine.iter().filter(|i| !i.verdicts.is_empty()).count();
            let first = mine.iter().filter(|i| first_pass(i) == Some(true)).count();
            let (tokens, usd) = own_spend(&model, &mine);
            ModelRow {
                model,
                finished: mine.len(),
                first_pass_yield: ratio(first, reviewed),
                escapes: mine
                    .iter()
                    .filter(|i| matches!(i.outcome, Some(WatchOutcome::Escaped { .. })))
                    .count(),
                tokens_per_item: (!mine.is_empty()).then(|| tokens / mine.len() as u64),
                usd_per_item: usd.map(|u| u / mine.len() as f64),
                order_usd_per_item: sum_usd(&mine).map(|u| u / mine.len() as f64),
            }
        })
        .collect();
    rows.sort_by(|a, b| b.finished.cmp(&a.finished).then(a.model.cmp(&b.model)));
    rows
}

/// What `model` itself spent on `items`. An item from before spend was
/// split by model is counted whole, as the only record there is.
fn own_spend(model: &str, items: &[&WorkItem]) -> (u64, Option<f64>) {
    let (mut tokens, mut usd, mut priced) = (0, 0.0, false);
    for i in items {
        if i.spend.is_empty() {
            tokens += i.cost.tokens();
            if let Some(u) = i.cost.usd {
                usd += u;
                priced = true;
            }
            continue;
        }
        for e in i.spend.iter().filter(|e| e.model == model) {
            tokens += e.cost.tokens();
            if let Some(u) = e.cost.usd {
                usd += u;
                priced = true;
            }
        }
    }
    (tokens, priced.then_some(usd))
}

/// One judged item: the day of its first verdict, whether it passed, and
/// the model that built it.
struct Judged {
    day: i64,
    passed: bool,
    model: String,
}

pub(crate) fn chart(
    items: &[&WorkItem],
    now: Timestamp,
    days: i64,
    design: Option<bool>,
) -> Vec<ChartDay> {
    let judged: Vec<Judged> = items
        .iter()
        .filter_map(|i| {
            let first = i
                .verdicts
                .iter()
                .find(|v| design.is_none_or(|d| crate::insights::is_design(i, v) == d))?;
            Some(Judged {
                day: first.at?.0.div_euclid(DAY_MS),
                passed: first.verdict == Verdict::Accept,
                model: build_model(i),
            })
        })
        .collect();
    let today = now.0.div_euclid(DAY_MS);
    (today - days + 1..=today)
        .map(|day| {
            let on: Vec<&Judged> = judged.iter().filter(|j| j.day == day).collect();
            let base: Vec<&Judged> = judged
                .iter()
                .filter(|j| j.day < day && j.day >= day - BASELINE_DAYS)
                .collect();
            let n = on.len();
            let p = ratio(on.iter().filter(|j| j.passed).count(), n);
            let center = ratio(base.iter().filter(|j| j.passed).count(), base.len());
            let (lower, upper) = match center {
                Some(c) if n > 0 => {
                    let sigma = (c * (1.0 - c) / n as f64).sqrt();
                    (
                        Some((c - 3.0 * sigma).max(0.0)),
                        Some((c + 3.0 * sigma).min(1.0)),
                    )
                }
                _ => (None, None),
            };
            let out = match (p, lower, upper) {
                (Some(p), Some(l), Some(u)) => p < l - 1e-9 || p > u + 1e-9,
                _ => false,
            };
            let cause = out
                .then(|| {
                    let now_model = dominant(on.iter().map(|j| j.model.as_str()))?;
                    let was = dominant(base.iter().map(|j| j.model.as_str()))?;
                    (now_model != was).then(|| format!("build model changed: {was} → {now_model}"))
                })
                .flatten();
            ChartDay {
                day: Timestamp(day * DAY_MS),
                n,
                p,
                center,
                lower,
                upper,
                out,
                cause,
            }
        })
        .collect()
}

fn dominant<'a>(models: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for m in models {
        *counts.entry(m).or_default() += 1;
    }
    counts.into_iter().max_by_key(|(_, n)| *n).map(|(m, _)| m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::Pipeline;
    use crate::work::{ItemState, QcVerdict, WorkItemId};
    use crate::CityId;

    const H: i64 = 60 * 60 * 1000;

    #[test]
    fn build_model_is_the_model_that_actually_ran() {
        let mut i = shipped(1, 0, 1, None);
        i.stage = i.line.build_stage_before(i.line.stages.len()).unwrap();
        i.note_usage("copilot/claude-opus-5", 100, 50);
        assert_eq!(build_model(&i), "copilot/claude-opus-5");
    }

    #[test]
    fn the_model_that_ran_beats_the_one_the_line_names() {
        let mut i = shipped(1, 0, 1, None);
        let b = i.line.build_stage_before(i.line.stages.len()).unwrap();
        i.line.stages[b].model = Some("named".into());
        assert_eq!(build_model(&i), "named");
        i.stage = b;
        i.note_usage("ran-a", 10, 10);
        i.note_usage("ran-b", 10, 10);
        i.note_usage("ran-b", 10, 10);
        assert_eq!(build_model(&i), "ran-b");
    }

    /// A bug fix opened at `start`, shipped `hours` later, judged `first`.
    fn shipped(n: u64, start: i64, hours: i64, first: Option<Verdict>) -> WorkItem {
        let mut i = WorkItem::new(
            WorkItemId::numbered(n),
            CityId::new("web"),
            "Fix it",
            Pipeline::bug_fix(),
            Some(Timestamp(start)),
        );
        i.state = ItemState::Shipped {
            commit: "abc".into(),
            into: "main".into(),
        };
        let end = start + hours * H;
        i.finished_at = Some(Timestamp(end));
        if let Some(v) = first {
            i.verdicts.push(QcVerdict {
                at: Some(Timestamp(end)),
                verdict: v,
                stage: None,
                design: None,
            });
        }
        i.cost.tokens_in = 1000;
        i
    }

    #[test]
    fn a_models_per_item_spend_never_exceeds_what_it_spent_in_total() {
        // WO-294: flash builds, opus does the rest; flash showed $17/item
        // while the model usage table had it at about $2 in all.
        let mut item = shipped(1, 9 * DAY_MS, 1, None);
        item.cost = Default::default();
        let flash = "copilot/mai-code-2-flash";
        let opus = "copilot/claude-opus-5.5";
        item.stage = item
            .line
            .build_stage_before(item.line.stages.len())
            .unwrap();
        item.note_usage(flash, 100_000, 10_000);
        item.stage = 0;
        item.note_usage(opus, 2_000_000, 200_000);
        let usages = model_usage(&[&item]);
        for row in &models(&[&item]) {
            let usage = usages.iter().find(|u| u.model == row.model).unwrap();
            let per = row.usd_per_item.unwrap_or(0.0);
            assert!(
                per * row.finished as f64 <= usage.usd + 1e-9,
                "{}: ${per:.2}/item over {} items, but ${:.2} in total",
                row.model,
                row.finished,
                usage.usd
            );
            let tok = row.tokens_per_item.unwrap_or(0) * row.finished as u64;
            assert!(
                tok <= usage.tokens_in + usage.tokens_out,
                "{}: tokens",
                row.model
            );
        }
    }

    #[test]
    fn model_usage_lists_every_model_a_review_order_and_its_subagents_used() {
        let mut item = shipped(1, 9 * DAY_MS, 1, None);
        item.cost = Default::default();
        // WO-271: a review-only line, the parent on opus, a subagent on flash.
        item.stage = 1;
        item.note_usage("copilot/claude-opus-5.5", 1000, 100);
        item.note_usage("copilot/mai-code-2-flash", 5000, 0);
        item.note_usage("copilot/mai-code-2-flash", 3000, 0);
        let usage = model_usage(&[&item]);
        let flash = usage
            .iter()
            .find(|u| u.model == "copilot/mai-code-2-flash")
            .expect("the subagent's model is in the model usage table");
        assert_eq!(
            (
                flash.items,
                flash.requests,
                flash.tokens_in,
                flash.tokens_out
            ),
            (1, 2, 8000, 0)
        );
        assert!(usage.iter().any(|u| u.model == "copilot/claude-opus-5.5"));
        let usd: f64 = usage.iter().map(|u| u.usd).sum();
        assert!(
            (usd - item.cost.usd.unwrap_or(0.0)).abs() < 1e-9,
            "the rows add up to the order's cost"
        );
    }

    const OPUS: &str = "copilot/claude-opus-5.5";
    const FLASH: &str = "copilot/mai-code-2-flash";
    const NO_PRICE: &str = "copilot/mai-code-2";

    /// An order on `line` after `(stage, model, input, output)` calls.
    fn spent(line: Pipeline, calls: &[(usize, &str, u64, u64)]) -> WorkItem {
        let id = WorkItemId::numbered(1);
        let mut i = WorkItem::new(id, CityId::new("web"), "Fix it", line, None);
        for (stage, model, tokens_in, tokens_out) in calls {
            i.stage = *stage;
            i.note_usage(model, *tokens_in, *tokens_out);
        }
        i
    }

    /// Checks that each breakdown adds up to the order, and returns it with
    /// its stages' names.
    fn adds_up(item: &WorkItem) -> (OrderSpend, Vec<String>) {
        let s = order_spend(item);
        let stages: Vec<&SpendRow> = s.stages.iter().map(|s| &s.row).collect();
        let within: Vec<&SpendRow> = s.stages.iter().flat_map(|s| &s.models).collect();
        for rows in [s.models.iter().collect(), stages, within] {
            let mut sum = Cost::default();
            let mut share = 0.0;
            for r in rows.into_iter().chain(&s.unsplit) {
                sum.join(&r.cost);
                share += r.share.unwrap_or(0.0);
            }
            let counts = |c: &Cost| (c.tokens_in, c.tokens_out, c.requests);
            assert_eq!(counts(&sum), counts(&item.cost));
            assert_eq!(sum.usd.is_some(), item.cost.usd.is_some());
            let apart = sum.usd.unwrap_or(0.0) - item.cost.usd.unwrap_or(0.0);
            assert!(apart.abs() < 1e-9, "off by ${apart}");
            assert!((share - 1.0).abs() < 1e-9, "shares add up to {share}");
        }
        let names = s.stages.iter().map(|s| s.row.label.clone()).collect();
        (s, names)
    }

    #[test]
    fn an_orders_cost_is_split_by_model_and_by_stage_with_its_helpers() {
        let (s, stages) = adds_up(&spent(
            Pipeline::bug_fix(),
            &[
                (4, FLASH, 90_000, 0),
                (4, OPUS, 50_000, 900),
                (1, OPUS, 10_000, 500),
                (4, FLASH, 80_000, 0),
            ],
        ));
        assert_eq!(stages, ["Design", "Build"], "in the line's order");
        let names = |rows: &[SpendRow]| rows.iter().map(|r| r.label.clone()).collect::<Vec<_>>();
        assert_eq!(names(&s.models), [OPUS, FLASH], "costliest first");
        assert_eq!(names(&s.stages[1].models), [OPUS, FLASH]);
        assert!(!s.partial && s.unsplit.is_none());
    }

    #[test]
    fn a_model_with_no_price_has_no_share_of_the_dollars() {
        let calls = [(1, OPUS, 1_000, 100), (4, NO_PRICE, 9_000, 0)];
        let (s, _) = adds_up(&spent(Pipeline::bug_fix(), &calls));
        assert!(s.partial);
        assert_eq!((s.models[1].cost.usd, s.models[1].share), (None, None));
        // With no price at all the tokens are shared out instead.
        let calls = [(1, NO_PRICE, 1_000, 0), (4, NO_PRICE, 3_000, 0)];
        let (s, _) = adds_up(&spent(Pipeline::bug_fix(), &calls));
        assert_eq!(s.stages[1].row.share, Some(0.75));
    }

    #[test]
    fn spend_from_before_it_was_split_is_kept_apart() {
        let mut old = spent(Pipeline::bug_fix(), &[]);
        assert_eq!(order_spend(&old).unsplit, None, "nothing spent yet");
        old.cost.add(OPUS, 5_000, 200);
        let (s, stages) = adds_up(&old);
        assert!(stages.is_empty() && s.models.is_empty());
        assert_eq!(s.unsplit.unwrap().cost, old.cost);
        // One that went on after the split was first recorded has both.
        old.stage = 4;
        old.note_usage(OPUS, 1_000, 50);
        let (s, stages) = adds_up(&old);
        assert_eq!(stages, ["Build"]);
        assert_eq!(s.unsplit.unwrap().cost.requests, 1);
    }

    #[test]
    fn a_review_that_became_a_fix_keeps_its_own_row() {
        let mut i = spent(Pipeline::pr_review(), &[(1, OPUS, 9_000, 90)]);
        i.line = Pipeline::feature();
        for stage in [1, 3, 4] {
            i.stage = stage;
            i.note_usage(OPUS, 1_000, 10);
        }
        let (s, stages) = adds_up(&i);
        assert_eq!(stages, ["Agent review", "Design", "Build", "Agent review"]);
        let before: Vec<bool> = s.stages.iter().map(|s| s.before_fix).collect();
        assert_eq!(before, [true, false, false, false]);
    }

    #[test]
    fn two_stages_of_a_kind_are_told_apart() {
        let mut line = Pipeline::feature();
        let build = line.stages[3].clone();
        line.stages.insert(4, build);
        let (_, stages) = adds_up(&spent(line, &[(3, OPUS, 10, 1), (4, OPUS, 10, 1)]));
        assert_eq!(stages, ["Build 1", "Build 2"]);
    }

    #[test]
    fn a_day_outside_its_limits_is_flagged_with_a_model_change() {
        let mut items = Vec::new();
        // Sixty days at 90% first-pass on the default model ...
        for d in 0..60 {
            for k in 0..10 {
                let v = if k == 0 {
                    Verdict::Rework { note: "x".into() }
                } else {
                    Verdict::Accept
                };
                items.push(shipped((d * 10 + k) as u64, d * DAY_MS, 1, Some(v)));
            }
        }
        // ... then a day at 20% on a new model.
        for k in 0..10 {
            let mut line = Pipeline::bug_fix();
            line.stages[4].model = Some("cheap-1".into());
            let mut i = shipped(1000 + k, 60 * DAY_MS, 1, None);
            i.line = line;
            i.verdicts.push(QcVerdict {
                stage: None,
                design: None,
                at: Some(Timestamp(60 * DAY_MS + H)),
                verdict: if k < 2 {
                    Verdict::Accept
                } else {
                    Verdict::Rework { note: "x".into() }
                },
            });
            items.push(i);
        }
        let items: Vec<&WorkItem> = items.iter().collect();
        let days = chart(&items, Timestamp(60 * DAY_MS + 2 * H), 3, None);
        assert_eq!(days.len(), 3);
        let last = days.last().unwrap();
        assert_eq!(last.n, 10);
        assert!(last.out, "{last:?}");
        assert!((last.center.unwrap() - 0.9).abs() < 1e-9);
        assert_eq!(
            last.cause.as_deref(),
            Some("build model changed: unrecorded → cheap-1")
        );
        assert!(!days[1].out, "{:?}", days[1]);
    }

    #[test]
    fn a_models_row_is_read_from_the_items_it_built() {
        let mut items = [
            shipped(1, 0, 1, Some(Verdict::Accept)),
            shipped(2, 0, 2, Some(Verdict::Rework { note: "x".into() })),
            shipped(3, 0, 3, None),
        ];
        items[2].outcome = Some(WatchOutcome::Escaped {
            at: None,
            signal: "reverted".into(),
        });
        let rows = models(&items.iter().collect::<Vec<_>>());
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.model, UNRECORDED_MODEL);
        assert_eq!((row.finished, row.escapes), (3, 1));
        assert_eq!(row.first_pass_yield, Some(0.5), "of the two judged");
        assert_eq!(row.tokens_per_item, Some(1000));
    }

    #[test]
    fn nothing_judged_is_no_figures_rather_than_zeroes() {
        let days = chart(&[], Timestamp(DAY_MS), 7, None);
        assert_eq!(days.len(), 7);
        assert!(days.iter().all(|d| d.n == 0 && d.p.is_none() && !d.out));
        assert_eq!(percentile(&[], 50), None);
        assert!(models(&[]).is_empty() && model_usage(&[]).is_empty());
    }
}
