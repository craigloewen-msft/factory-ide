//! Where the factory's decisions, tokens, time and tool calls went, broken
//! down by stage, project, model and line, with the orders behind each row.
//!
//! Pure like [`crate::metrics`]: items and tool calls in, figures out. The
//! server gathers [`ToolUse`]s from each item's conversation, because a
//! work item does not keep its tool calls itself.

use crate::metrics::{self, build_model, ChartDay, ModelRow, ModelUsage, DAY_MS};
use crate::pipeline::StageKind;
use crate::range::day_of;
use crate::work::{ItemState, QcVerdict, TrailKind, Verdict, WatchOutcome, WorkItem};
use crate::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Orders to show before expanding a row.
pub const CONTRIBUTORS: usize = 5;

/// Bytes of a tool's result per token it costs the next request, roughly.
pub const BYTES_PER_TOKEN: u64 = 4;

/// One tool call an item's run made.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolUse {
    pub item: String,
    pub tool: String,
    /// The model of the run that made it.
    pub model: String,
    pub at: Option<Timestamp>,
    /// How long it took, where both ends were written down.
    pub ms: Option<i64>,
    pub refused: bool,
    /// Cut off by a server restart or a halt rather than refused by the tool.
    /// Such a call is not `refused`.
    #[serde(default)]
    pub interrupted: bool,
    /// Size of what came back: what the model must read next.
    pub result_bytes: u64,
}

/// Which slice to measure. `None` means all.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Filter {
    /// One project, or several joined by commas.
    pub project: Option<String>,
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Insights {
    pub days: i64,
    /// Every project and model seen, for the filters.
    pub projects: Vec<String>,
    pub models: Vec<String>,
    /// Active orders led by the selected model. Dated events are filtered separately.
    pub items: usize,
    /// Orders whose tokens are measured: under a model filter,
    /// every order that model spent anything on. Equal to `items` otherwise.
    pub touched: usize,
    pub tokens: u64,
    pub usd: Option<f64>,
    /// Verdicts on proposals (a QC gate straight after a Spec stage).
    pub design: Decisions,
    /// Verdicts on finished work at QC.
    pub ship: Decisions,
    pub spend: Breakdown,
    pub time: Breakdown,
    pub tools: Vec<ToolRow>,
    /// Why the line stopped, most frequent first.
    pub stops: Vec<Row>,
    pub delivery: Delivery,
    pub usage: Vec<ModelUsage>,
    pub undated_actions: usize,
    pub undated_stops: usize,
    pub partial_usage: bool,
}

/// One measured row: a stage, a project, an outcome.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Row {
    pub key: String,
    pub label: String,
    /// Tokens, milliseconds or a count, as the table measures.
    pub value: f64,
    /// Of the table's total.
    pub share: f64,
    /// Orders behind it.
    pub count: usize,
    pub usd: Option<f64>,
    pub contributors: Vec<Contributor>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Contributor {
    pub id: String,
    pub value: f64,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Decisions {
    /// Verdicts given.
    pub verdicts: usize,
    /// Orders judged.
    pub items: usize,
    /// Accepted on their first-ever station verdict in the period.
    pub first_time: usize,
    /// Verdicts per order, on average.
    pub rounds: Option<f64>,
    /// Each kind of verdict, as a share of all given.
    pub outcomes: Vec<Row>,
    /// How the judged orders ended up.
    pub ended: Vec<Row>,
    /// The outcomes grouped by project, primary model and line.
    pub by_project: Vec<Split>,
    pub by_model: Vec<Split>,
    pub by_line: Vec<Split>,
    pub undated: usize,
    pub first_reviews: usize,
    pub attempts: Vec<Row>,
    pub daily: Series,
    pub weekly: Series,
    pub first: Series,
    pub chart: Vec<ChartDay>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Split {
    pub name: String,
    pub total: usize,
    pub first_reviews: usize,
    pub first_time: usize,
    pub rows: Vec<Row>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Delivery {
    pub finished: Series,
    pub floor: Vec<Row>,
    pub rework: Vec<Row>,
    pub completed: usize,
    pub lead: Series,
    pub median: Option<i64>,
    pub p90: Option<i64>,
    pub shipments: Vec<Row>,
    pub by_line: Vec<Split>,
    pub by_builder: Vec<Split>,
    pub escapes: Series,
    pub undated_escapes: usize,
    pub cost: Series,
    pub settled: Vec<Row>,
    pub partial: bool,
    pub builders: Vec<ModelRow>,
}

/// Sparse series indexed by UTC day (or start of a seven-day bucket).
pub type Series = BTreeMap<i64, Vec<Row>>;

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Breakdown {
    pub by_stage: Vec<Row>,
    pub by_project: Vec<Row>,
    pub by_model: Vec<Row>,
    pub by_line: Vec<Row>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ToolRow {
    pub tool: String,
    pub calls: usize,
    pub refused: usize,
    /// Calls cut off by a restart or a halt: not the tool's failure.
    #[serde(default)]
    pub interrupted: usize,
    /// Total time over the calls that were timed.
    pub ms: i64,
    pub avg_ms: Option<i64>,
    /// Estimated from result size: what reading the results costs.
    pub est_tokens: u64,
    pub items: usize,
    pub by_project: Vec<(String, usize)>,
    pub by_model: Vec<(String, usize)>,
    pub contributors: Vec<Contributor>,
}

/// The model an item mostly spent on: its costliest, else its build model.
pub fn item_model(item: &WorkItem) -> String {
    let mut by: BTreeMap<&str, u64> = BTreeMap::new();
    for e in &item.spend {
        *by.entry(e.model.as_str()).or_default() += e.cost.tokens();
    }
    by.into_iter()
        .max_by_key(|(_, t)| *t)
        .map(|(m, _)| m.to_string())
        .unwrap_or_else(|| build_model(item))
}

/// Whether a verdict was given on a proposal rather than finished work.
pub fn is_design(item: &WorkItem, v: &QcVerdict) -> bool {
    if let Some(d) = v.design {
        return d;
    }
    if let Some(stage) = v.stage {
        return item.line.spec_before_gate(stage).is_some();
    }
    // Recorded before the gate was: the trail entry written with it says.
    item.trail.iter().any(|t| {
        t.kind == TrailKind::Verdict
            && t.at == v.at
            && (t.note.starts_with("Proposal approved") || t.note.starts_with("Changes requested"))
    })
}

fn active_at(item: &WorkItem) -> Option<i64> {
    item.finished()
        .or(item.updated_at)
        .or(item.created_at)
        .map(|t| t.0)
}

/// Measures the items active within `days` of `now`, narrowed by `filter`.
pub fn compute(
    items: &[WorkItem],
    tools: &[ToolUse],
    now: Timestamp,
    days: i64,
    filter: &Filter,
) -> Insights {
    compute_between(
        items,
        tools,
        Timestamp(now.0 - days * DAY_MS),
        now,
        days,
        filter,
    )
}

/// Measures the items active between `start` and `now`, both inclusive.
pub fn compute_between(
    items: &[WorkItem],
    tools: &[ToolUse],
    start: Timestamp,
    now: Timestamp,
    days: i64,
    filter: &Filter,
) -> Insights {
    let from = start.0;
    let mut projects: Vec<String> = items.iter().map(|i| i.project.to_string()).collect();
    projects.sort();
    projects.dedup();
    let mut models: Vec<String> = items.iter().map(item_model).collect();
    models.extend(
        items
            .iter()
            .flat_map(|i| i.spend.iter().map(|e| e.model.clone())),
    );
    models.extend(tools.iter().map(|t| t.model.clone()));
    models.sort();
    models.dedup();

    let chosen = crate::ProjectFilter::from_query(filter.project.as_deref().unwrap_or(""));
    // Keep event populations independent of an order's last update.
    let scoped: Vec<_> = items
        .iter()
        .filter(|i| chosen.includes(&i.project))
        .collect();
    let model = filter.model.as_deref();
    let mine: Vec<_> = scoped
        .iter()
        .copied()
        .filter(|i| model.is_none_or(|m| item_model(i) == m))
        .collect();
    let active = |i: &&WorkItem| active_at(i).is_some_and(|t| (from..=now.0).contains(&t));
    let touched: Vec<_> = scoped
        .iter()
        .copied()
        .filter(active)
        .filter(|i| {
            model.is_none_or(|m| item_model(i) == m || i.spend.iter().any(|e| e.model == m))
        })
        .collect();
    let ids: std::collections::BTreeSet<_> = scoped.iter().map(|i| i.id.as_str()).collect();
    let mut undated_actions = 0;
    let tools: Vec<_> = tools
        .iter()
        .filter(|t| ids.contains(t.item.as_str()))
        .filter(|t| model.is_none_or(|m| t.model == m))
        .filter(|t| match t.at {
            Some(a) => (start..=now).contains(&a),
            None => {
                undated_actions += 1;
                false
            }
        })
        .collect();
    let settled: Vec<_> = mine
        .iter()
        .copied()
        .filter(|i| i.finished().is_some_and(|t| (start..=now).contains(&t)))
        .collect();
    let completed: Vec<_> = settled
        .iter()
        .copied()
        .filter(|i| !matches!(i.state, ItemState::Scrapped { .. }))
        .collect();
    let mut usage = metrics::model_usage(&touched);
    usage.retain(|r| model.is_none_or(|m| r.model == m));
    let spend = spend(&touched, filter.model.as_deref());
    let tokens = spend.by_project.iter().map(|r| r.value as u64).sum();
    let usd = sum(spend.by_project.iter().map(|r| r.usd));
    Insights {
        days,
        projects,
        models,
        items: mine.iter().copied().filter(active).count(),
        touched: touched.len(),
        tokens,
        usd,
        design: decisions(&mine, start, now, days, true),
        ship: decisions(&mine, start, now, days, false),
        spend,
        time: time(&completed),
        tools: tool_rows(&scoped, &tools),
        delivery: delivery(&mine, &settled, &completed, start, now),
        usage,
        undated_actions,
        undated_stops: mine
            .iter()
            .flat_map(|i| &i.trail)
            .filter(|e| e.kind == TrailKind::Stopped && e.at.is_none())
            .count(),
        partial_usage: touched.iter().any(|i| partial(i, model)),
        stops: stops(&mine, from, now),
    }
}

fn sum(values: impl Iterator<Item = Option<f64>>) -> Option<f64> {
    values.fold(None, |acc, v| match (acc, v) {
        (a, None) => a,
        (a, Some(v)) => Some(a.unwrap_or(0.0) + v),
    })
}

/// One row being tallied: its label, value, dollars, and who contributed.
type Tallied = (String, f64, Option<f64>, BTreeMap<String, f64>);

/// Accumulates values per key, remembering who contributed.
#[derive(Default)]
struct Tally {
    rows: BTreeMap<String, Tallied>,
}

impl Tally {
    fn add(&mut self, key: &str, label: &str, item: &WorkItem, value: f64, usd: Option<f64>) {
        let row = self
            .rows
            .entry(key.to_string())
            .or_insert_with(|| (label.to_string(), 0.0, None, BTreeMap::new()));
        row.1 += value;
        if let Some(u) = usd {
            row.2 = Some(row.2.unwrap_or(0.0) + u);
        }
        let c = row.3.entry(item.id.to_string()).or_default();
        *c += value;
    }

    /// Rows largest first. `order` keeps a fixed order instead, by key.
    fn rows(self, order: Option<&[&str]>) -> Vec<Row> {
        let total: f64 = self.rows.values().map(|r| r.1).sum();
        let mut rows: Vec<Row> = self
            .rows
            .into_iter()
            .map(|(key, (label, value, usd, who))| {
                let count = who.len();
                let mut contributors: Vec<Contributor> = who
                    .into_iter()
                    .map(|(id, value)| Contributor { id, value })
                    .collect();
                contributors.sort_by(|a, b| b.value.total_cmp(&a.value).then(a.id.cmp(&b.id)));

                Row {
                    key,
                    label,
                    value,
                    share: if total > 0.0 { value / total } else { 0.0 },
                    count,
                    usd,
                    contributors,
                }
            })
            .collect();
        match order {
            Some(order) => rows.sort_by_key(|r| {
                order
                    .iter()
                    .position(|k| *k == r.key)
                    .unwrap_or(order.len())
            }),
            None => rows.sort_by(|a, b| b.value.total_cmp(&a.value).then(a.key.cmp(&b.key))),
        }
        rows
    }
}

const DESIGN_ORDER: [&str; 4] = ["accepted", "changes", "scrapped", "other"];
const SHIP_ORDER: [&str; 6] = ["accepted", "rework", "fix", "closed", "scrapped", "other"];
const ENDED_ORDER: [&str; 6] = [
    "verified", "watching", "escaped", "done", "scrapped", "floor",
];

pub fn outcome_of(v: &Verdict, design: bool) -> (&'static str, &'static str) {
    match (v, design) {
        (Verdict::Accept, true) => ("accepted", "Approved"),
        (Verdict::Rework { .. }, true) => ("changes", "Changes requested"),
        (Verdict::Accept, false) => ("accepted", "Accepted"),
        (Verdict::Rework { .. }, false) => ("rework", "Sent back"),
        (Verdict::Reroute { .. }, _) => ("fix", "Turned into a fix"),
        (Verdict::Close { .. }, _) => ("closed", "Closed without shipping"),
        (Verdict::Scrap { .. }, _) => ("scrapped", "Scrapped"),
        (Verdict::Split, _) => ("other", "Other"),
    }
}

fn ended(item: &WorkItem) -> (&'static str, &'static str) {
    match (&item.state, &item.outcome) {
        (ItemState::Shipped { .. }, Some(WatchOutcome::Verified { .. })) => {
            ("verified", "Shipped and verified")
        }
        (ItemState::Shipped { .. }, Some(WatchOutcome::Escaped { .. })) => {
            ("escaped", "Shipped, then escaped")
        }
        (ItemState::Shipped { .. }, Some(WatchOutcome::Watching { .. })) => {
            ("watching", "Shipped, still watched")
        }
        (ItemState::Shipped { .. }, None) => ("unknown", "Shipped, outcome unrecorded"),
        (ItemState::Done { .. }, _) => ("done", "Done without shipping"),
        (ItemState::Scrapped { .. }, _) => ("scrapped", "Scrapped"),
        _ => ("floor", "Still on the floor"),
    }
}

#[derive(Default)]
struct Group {
    outcomes: Tally,
    first_reviews: usize,
    first_time: usize,
}

type Groups = BTreeMap<String, Group>;

fn splits(groups: Groups, order: &[&str]) -> Vec<Split> {
    let mut result: Vec<_> = groups
        .into_iter()
        .map(|(name, g)| {
            let rows = g.outcomes.rows(Some(order));
            Split {
                name,
                total: rows.iter().map(|r| r.value as usize).sum(),
                rows,
                first_reviews: g.first_reviews,
                first_time: g.first_time,
            }
        })
        .collect();
    result.sort_by(|a, b| b.total.cmp(&a.total).then(a.name.cmp(&b.name)));
    result
}

type Buckets = BTreeMap<i64, Tally>;
fn series(buckets: Buckets, order: &[&str]) -> Series {
    buckets
        .into_iter()
        .map(|(day, t)| (day, t.rows(Some(order))))
        .collect()
}

fn decisions(
    items: &[&WorkItem],
    start: Timestamp,
    now: Timestamp,
    days: i64,
    design: bool,
) -> Decisions {
    let order: &[&str] = if design { &DESIGN_ORDER } else { &SHIP_ORDER };
    let mut out = Decisions::default();
    let mut all = Tally::default();
    let mut ends = Tally::default();
    let mut attempts = Tally::default();
    let mut daily = Buckets::new();
    let mut weekly = Buckets::new();
    let mut first = Buckets::new();
    let mut projects = Groups::new();
    let mut models = Groups::new();
    let mut lines = Groups::new();
    for item in items {
        let mut count = 0;
        // Enumerate before filtering: the first verdict in a date window
        // isn't necessarily the first time the order reached this station.
        for (round, v) in item
            .verdicts
            .iter()
            .filter(|v| is_design(item, v) == design)
            .enumerate()
        {
            let Some(at) = v.at else {
                out.undated += 1;
                continue;
            };
            if !(start..=now).contains(&at) {
                continue;
            }
            let day = day_of(at);
            let week = day - (day - day_of(start)) % 7;
            let (key, label) = outcome_of(&v.verdict, design);
            count += 1;
            all.add(key, label, item, 1., None);
            daily
                .entry(day)
                .or_default()
                .add(key, label, item, 1., None);
            weekly
                .entry(week)
                .or_default()
                .add(key, label, item, 1., None);
            let passed = usize::from(v.verdict == Verdict::Accept);
            if round == 0 {
                out.first_reviews += 1;
                out.first_time += passed;
                first
                    .entry(day)
                    .or_default()
                    .add("first", "First reviews", item, 1., None);
            }
            for group in [
                projects.entry(item.project.to_string()).or_default(),
                models.entry(item_model(item)).or_default(),
                lines.entry(item.line.name.clone()).or_default(),
            ] {
                group.outcomes.add(key, label, item, 1., None);
                if round == 0 {
                    group.first_reviews += 1;
                    group.first_time += passed;
                }
            }
        }
        if count == 0 {
            continue;
        }
        out.items += 1;
        out.verdicts += count;
        let bucket = ["1", "2", "3", "4+"][count.min(4) - 1];
        attempts.add(
            bucket,
            &format!(
                "{bucket} {}",
                if count == 1 { "decision" } else { "decisions" }
            ),
            item,
            1.,
            None,
        );
        let (key, label) = ended(item);
        ends.add(key, label, item, 1., None);
    }
    out.rounds = (out.items > 0).then(|| out.verdicts as f64 / out.items as f64);
    out.outcomes = all.rows(Some(order));
    out.ended = ends.rows(Some(&ENDED_ORDER));
    out.attempts = attempts.rows(Some(&["1", "2", "3", "4+"]));
    out.daily = series(daily, order);
    out.weekly = series(weekly, order);
    out.first = series(first, &[]);
    out.chart = metrics::chart(items, now, days, Some(design));
    out.by_project = splits(projects, order);
    out.by_model = splits(models, order);
    out.by_line = splits(lines, order);
    out
}

fn partial(item: &WorkItem, model: Option<&str>) -> bool {
    let missing = |c: &crate::Cost| c.tokens() > 0 && c.usd.is_none();
    missing(&item.cost)
        || item
            .spend
            .iter()
            .any(|e| model.is_none_or(|m| m == e.model) && missing(&e.cost))
}

fn delivery(
    mine: &[&WorkItem],
    settled: &[&WorkItem],
    completed: &[&WorkItem],
    start: Timestamp,
    now: Timestamp,
) -> Delivery {
    let mut floor = Tally::default();
    let mut escapes = Buckets::new();
    let mut undated_escapes = 0;
    for i in mine {
        if !i.state.is_settled() {
            floor.add("floor", "On the floor now", i, 1., None);
        }
        if let Some(WatchOutcome::Escaped { at, .. }) = &i.outcome {
            match at {
                Some(at) if (start..=now).contains(at) => escapes
                    .entry(day_of(*at))
                    .or_default()
                    .add("escaped", "Escapes", i, 1., None),
                None => undated_escapes += 1,
                _ => {}
            }
        }
    }
    let mut finished = Buckets::new();
    let mut cost = Buckets::new();
    let mut total = Tally::default();
    let mut shipments = Tally::default();
    let mut lines = Groups::new();
    let mut builders = Groups::new();
    for i in settled {
        let day = day_of(i.finished().unwrap());
        let label = if matches!(i.state, ItemState::Done { .. }) {
            "Reviews done"
        } else {
            i.state.label()
        };
        finished
            .entry(day)
            .or_default()
            .add(i.state.key(), label, i, 1., None);
        for t in [&mut total, cost.entry(day).or_default()] {
            t.add(
                "cost",
                "Whole orders",
                i,
                i.cost.tokens() as f64,
                i.cost.usd,
            );
        }
        if matches!(i.state, ItemState::Shipped { .. }) {
            let (key, label) = match &i.outcome {
                Some(WatchOutcome::Watching { .. }) => ("watching", "Still watching"),
                Some(o) => (o.key(), o.label()),
                None => ("unknown", "Unrecorded"),
            };
            shipments.add(key, label, i, 1., None);
            for group in [
                lines.entry(i.line.name.clone()).or_default(),
                builders.entry(build_model(i)).or_default(),
            ] {
                group.outcomes.add(key, label, i, 1., None);
            }
        }
    }
    let mut rework = Tally::default();
    let mut lead = Buckets::new();
    let mut durations = Vec::new();
    for i in completed {
        if let Some(ms) = metrics::lead(i) {
            durations.push(ms);
            lead.entry(day_of(i.finished().unwrap())).or_default().add(
                "lead",
                "Lead time",
                i,
                ms as f64,
                None,
            );
        }
        let qc = i
            .verdicts
            .iter()
            .any(|v| matches!(v.verdict, Verdict::Rework { .. }));
        let checks = i.trail.iter().any(|t| t.kind == TrailKind::ChecksFailed);
        let (key, label) = match (qc, checks) {
            (true, true) => ("both", "Both"),
            (true, false) => ("rework", "QC send-back"),
            (false, true) => ("checks", "Failed checks"),
            (false, false) => continue,
        };
        rework.add(key, label, i, 1., None);
    }
    durations.sort_unstable();
    Delivery {
        finished: series(finished, &["shipped", "done", "scrapped"]),
        floor: floor.rows(None),
        rework: rework.rows(None),
        completed: completed.len(),
        lead: series(lead, &[]),
        median: metrics::percentile(&durations, 50),
        p90: metrics::percentile(&durations, 90),
        shipments: shipments.rows(Some(&ENDED_ORDER)),
        by_line: splits(lines, &ENDED_ORDER),
        by_builder: splits(builders, &ENDED_ORDER),
        escapes: series(escapes, &[]),
        undated_escapes,
        cost: series(cost, &[]),
        settled: total.rows(None),
        partial: settled.iter().any(|i| partial(i, None)),
        builders: metrics::models(settled),
    }
}

fn stage_order() -> Vec<&'static str> {
    let mut keys: Vec<&str> = vec!["queued"];
    keys.extend(StageKind::ALL.iter().map(|k| k.key()));
    keys.extend(["you", "stopped", "unattributed"]);
    keys
}

/// One slice of an item's spend: stage key and label, model, tokens, dollars.
type Part = (String, String, String, u64, Option<f64>);

/// Tokens and dollars by stage, project, model and line. Spend recorded
/// before it was split by stage shows as unattributed.
fn spend(items: &[&WorkItem], model: Option<&str>) -> Breakdown {
    let (mut stage, mut project, mut by_model, mut line) = (
        Tally::default(),
        Tally::default(),
        Tally::default(),
        Tally::default(),
    );
    for item in items {
        let mut parts: Vec<Part> = item
            .spend
            .iter()
            .filter(|e| model.is_none_or(|m| e.model == m))
            .map(|e| {
                (
                    e.kind.key().to_string(),
                    e.kind.label().to_string(),
                    e.model.clone(),
                    e.cost.tokens(),
                    e.cost.usd,
                )
            })
            .collect();
        let split: u64 = item.spend.iter().map(|e| e.cost.tokens()).sum();
        let rest = item.cost.tokens().saturating_sub(split);
        if rest > 0 && model.is_none_or(|m| item_model(item) == m) {
            let usd_rest = item
                .cost
                .usd
                .map(|u| u - item.spend.iter().filter_map(|e| e.cost.usd).sum::<f64>());
            parts.push((
                "unattributed".into(),
                "Not split by stage".into(),
                item_model(item),
                rest,
                usd_rest.filter(|u| *u > 0.0),
            ));
        }
        for (key, label, m, tokens, usd) in parts {
            let t = tokens as f64;
            stage.add(&key, &label, item, t, usd);
            project.add(item.project.as_str(), item.project.as_str(), item, t, usd);
            by_model.add(&m, &m, item, t, usd);
            line.add(&item.line.id, &item.line.name, item, t, usd);
        }
    }
    let order = stage_order();
    Breakdown {
        by_stage: stage.rows(Some(&order)),
        by_project: project.rows(None),
        by_model: by_model.rows(None),
        by_line: line.rows(None),
    }
}

/// Each phase of an item's life and how long it lasted, from its trail.
pub fn phases(item: &WorkItem) -> Vec<(&'static str, &'static str, i64)> {
    let mut out = Vec::new();
    let mut phase: (&str, &str) = ("queued", "Queued");
    let mut since = item.created_at.map(|t| t.0);
    for entry in &item.trail {
        let Some(at) = entry.at.map(|t| t.0) else {
            continue;
        };
        if let Some(start) = since {
            let ms = (at - start).max(0);
            if ms > 0 {
                out.push((phase.0, phase.1, ms));
            }
        }
        since = Some(at);
        phase = match entry.kind {
            TrailKind::Dispatched => {
                let kind = item
                    .line
                    .stages
                    .get(entry.stage)
                    .map(|s| s.kind)
                    .unwrap_or(StageKind::Build);
                (kind.key(), kind.label())
            }
            TrailKind::Gated => ("you", "Waiting on you"),
            TrailKind::Stopped => ("stopped", "Stopped"),
            TrailKind::Shipped | TrailKind::Scrapped => break,
            TrailKind::Note | TrailKind::Guarded => phase,
            _ => ("queued", "Queued"),
        };
    }
    out
}

fn time(items: &[&WorkItem]) -> Breakdown {
    let (mut stage, mut project, mut model, mut line) = (
        Tally::default(),
        Tally::default(),
        Tally::default(),
        Tally::default(),
    );
    for item in items {
        let m = item_model(item);
        for (key, label, ms) in phases(item) {
            let v = ms as f64;
            stage.add(key, label, item, v, None);
            project.add(item.project.as_str(), item.project.as_str(), item, v, None);
            model.add(&m, &m, item, v, None);
            line.add(&item.line.id, &item.line.name, item, v, None);
        }
    }
    let order = stage_order();
    Breakdown {
        by_stage: stage.rows(Some(&order)),
        by_project: project.rows(None),
        by_model: model.rows(None),
        by_line: line.rows(None),
    }
}

fn tool_rows(items: &[&WorkItem], tools: &[&ToolUse]) -> Vec<ToolRow> {
    let by_id: BTreeMap<&str, &WorkItem> = items.iter().map(|i| (i.id.as_str(), *i)).collect();
    let mut groups: BTreeMap<&str, Vec<&ToolUse>> = BTreeMap::new();
    for t in tools {
        groups.entry(t.tool.as_str()).or_default().push(t);
    }
    let count = |pairs: BTreeMap<String, usize>| {
        let mut v: Vec<(String, usize)> = pairs.into_iter().collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        v
    };
    let mut rows: Vec<ToolRow> = groups
        .into_iter()
        .map(|(tool, calls)| {
            let timed: Vec<i64> = calls.iter().filter_map(|c| c.ms).collect();
            let ms: i64 = timed.iter().sum();
            let mut projects: BTreeMap<String, usize> = BTreeMap::new();
            let mut models: BTreeMap<String, usize> = BTreeMap::new();
            let mut who = Tally::default();
            for c in &calls {
                *models.entry(c.model.clone()).or_default() += 1;
                if let Some(item) = by_id.get(c.item.as_str()) {
                    *projects.entry(item.project.to_string()).or_default() += 1;
                    who.add("calls", "calls", item, 1.0, None);
                }
            }
            let row = who.rows(None).into_iter().next();
            ToolRow {
                tool: tool.to_string(),
                calls: calls.len(),
                refused: calls.iter().filter(|c| c.refused).count(),
                interrupted: calls.iter().filter(|c| c.interrupted).count(),
                ms,
                avg_ms: (!timed.is_empty()).then(|| ms / timed.len() as i64),
                est_tokens: calls.iter().map(|c| c.result_bytes).sum::<u64>() / BYTES_PER_TOKEN,
                items: row.as_ref().map(|r| r.count).unwrap_or(0),
                by_project: count(projects),
                by_model: count(models),
                contributors: row.map(|r| r.contributors).unwrap_or_default(),
            }
        })
        .collect();
    rows.sort_by(|a, b| b.calls.cmp(&a.calls).then(a.tool.cmp(&b.tool)));
    rows
}

fn stops(items: &[&WorkItem], from: i64, now: Timestamp) -> Vec<Row> {
    let mut t = Tally::default();
    for item in items {
        for e in &item.trail {
            if e.kind != TrailKind::Stopped || e.at.is_none_or(|a| a.0 < from || a.0 > now.0) {
                continue;
            }
            match e.stop {
                Some(k) => t.add(k.key(), k.label(), item, 1.0, None),
                None => t.add("unknown", "Unrecorded", item, 1.0, None),
            }
        }
    }
    t.rows(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::Pipeline;
    use crate::work::{TrailEntry, WorkItemId};
    use crate::CityId;

    const NOW: Timestamp = Timestamp(10 * DAY_MS);

    fn item(n: u64, project: &str, line: Pipeline) -> WorkItem {
        let mut i = WorkItem::new(
            WorkItemId::numbered(n),
            CityId::new(project),
            "Do it",
            line,
            Some(Timestamp(NOW.0 - DAY_MS)),
        );
        i.updated_at = Some(Timestamp(NOW.0 - 1000));
        i
    }

    fn verdict(v: Verdict, stage: Option<usize>, design: Option<bool>) -> QcVerdict {
        QcVerdict {
            at: Some(Timestamp(NOW.0 - 2000)),
            verdict: v,
            stage,
            design,
        }
    }

    fn rework() -> Verdict {
        Verdict::Rework {
            note: "tidy".into(),
        }
    }

    #[test]
    fn historical_qc_is_station_specific_and_not_reset_by_the_window() {
        let mut i = item(1, "web", Pipeline::feature());
        let start = Timestamp(4 * DAY_MS);
        let end = Timestamp(6 * DAY_MS - 1);
        i.verdicts = vec![
            verdict(rework(), None, Some(true)),
            verdict(Verdict::Accept, None, Some(true)),
            verdict(Verdict::Accept, None, Some(false)),
            verdict(rework(), None, Some(false)),
        ];
        i.verdicts[0].at = Some(Timestamp(start.0 - 1));
        i.verdicts[1].at = Some(start);
        i.verdicts[2].at = Some(end);
        i.verdicts[3].at = None;
        let m = compute_between(&[i], &[], start, end, 2, &Filter::default());
        assert_eq!(
            (
                m.design.verdicts,
                m.design.first_reviews,
                m.design.first_time
            ),
            (1, 0, 0)
        );
        assert_eq!(m.design.chart[0].center, Some(0.));
        assert_eq!(
            (m.ship.first_reviews, m.ship.first_time, m.ship.undated),
            (1, 1, 1)
        );
        assert_eq!(m.ship.chart[1].p, Some(1.));
        assert_eq!(m.ship.daily[&5][0].key, "accepted");
        assert_eq!(m.ship.by_line[0].first_time, 1);
    }

    #[test]
    fn daily_weekly_and_drilldowns_reconcile_beyond_one_page() {
        let items: Vec<_> = (1..=8)
            .map(|n| {
                let mut i = item(n, "web", Pipeline::feature());
                i.verdicts = vec![
                    verdict(rework(), None, Some(true)),
                    verdict(Verdict::Accept, None, Some(true)),
                ];
                i.verdicts[0].at = Some(Timestamp(DAY_MS));
                i
            })
            .collect();
        let m = compute_between(&items, &[], Timestamp(0), NOW, 11, &Filter::default());
        assert_eq!(m.design.verdicts, 16);
        for series in [m.design.daily, m.design.weekly] {
            assert_eq!(series.len(), 2);
            for row in series.values().flatten() {
                assert_eq!(row.contributors.len(), 8);
                assert_eq!(
                    row.contributors.iter().map(|c| c.value).sum::<f64>(),
                    row.value
                );
            }
        }
        assert_eq!(m.design.attempts[0].key, "2");
        assert_eq!(m.design.first_time, 0);
    }

    #[test]
    fn shipments_and_detected_escapes_have_different_dates() {
        let mut i = item(1, "web", Pipeline::feature());
        i.note_usage("copilot/claude-opus-5", 100, 10);
        i.note_usage("unknown-helper", 7, 0);
        i.verdicts = vec![verdict(rework(), None, Some(true))];
        i.trail.push(TrailEntry {
            at: Some(Timestamp(2 * DAY_MS)),
            stage: 0,
            kind: TrailKind::ChecksFailed,
            note: String::new(),
            stop: None,
        });
        i.state = ItemState::Shipped {
            commit: "abc".into(),
            into: "main".into(),
        };
        i.created_at = Some(Timestamp(DAY_MS));
        i.finished_at = Some(Timestamp(3 * DAY_MS));
        i.outcome = Some(WatchOutcome::Escaped {
            at: Some(NOW),
            signal: "reverted".into(),
        });
        let items = [i];
        let at_finish = |filter: &Filter| {
            compute_between(
                &items,
                &[],
                Timestamp(3 * DAY_MS),
                Timestamp(4 * DAY_MS - 1),
                1,
                filter,
            )
        };
        let m = at_finish(&Filter::default()).delivery;
        assert_eq!(m.shipments[0].key, "escaped");
        assert!(m.escapes.is_empty());
        assert_eq!(m.median, Some(2 * DAY_MS));
        assert_eq!(m.rework[0].key, "both");
        assert_eq!(m.rework[0].count, 1);
        assert!(m.partial);
        assert_eq!(m.settled[0].value, 117.);
        let helper = at_finish(&Filter {
            model: Some("unknown-helper".into()),
            ..Default::default()
        });
        assert!(helper.delivery.settled.is_empty());
        assert_eq!(helper.tokens, 7);
        let detected = compute(&items, &[], NOW, 1, &Filter::default()).delivery;
        assert!(detected.shipments.is_empty());
        assert_eq!(detected.escapes[&10][0].count, 1);
    }

    #[test]
    fn design_and_ship_verdicts_are_counted_apart() {
        let mut a = item(1, "web", Pipeline::feature());
        a.verdicts = vec![
            verdict(rework(), None, Some(true)),
            verdict(Verdict::Accept, None, Some(true)),
            verdict(Verdict::Accept, None, Some(false)),
        ];
        let mut b = item(2, "api", Pipeline::feature());
        b.verdicts = vec![
            verdict(Verdict::Accept, None, Some(true)),
            verdict(
                Verdict::Scrap {
                    reason: "no".into(),
                },
                None,
                Some(false),
            ),
        ];
        b.state = ItemState::Scrapped {
            reason: "no".into(),
        };
        let m = compute(&[a, b], &[], NOW, 30, &Filter::default());
        assert_eq!(m.design.verdicts, 3);
        assert_eq!(m.design.items, 2);
        assert_eq!(m.design.first_time, 1);
        let changes = m
            .design
            .outcomes
            .iter()
            .find(|r| r.key == "changes")
            .unwrap();
        assert!((changes.share - 1.0 / 3.0).abs() < 1e-9);
        assert_eq!(changes.contributors[0].id, "WO-1");
        assert_eq!(m.ship.verdicts, 2);
        let keys: Vec<&str> = m.ship.ended.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(keys, ["scrapped", "floor"]);
        assert_eq!(m.ship.by_project.len(), 2);
    }

    #[test]
    fn a_legacy_verdict_is_classified_from_its_gate_or_its_trail() {
        let line = Pipeline::feature();
        let gate = (1..line.stages.len())
            .find(|g| line.spec_before_gate(*g).is_some())
            .expect("the feature line gates its proposal");
        let mut i = item(1, "web", line);
        assert!(is_design(&i, &verdict(Verdict::Accept, Some(gate), None)));
        let old = verdict(Verdict::Accept, None, None);
        assert!(!is_design(&i, &old));
        i.trail.push(TrailEntry {
            at: old.at,
            stage: gate,
            kind: TrailKind::Verdict,
            note: "Proposal approved.".into(),
            stop: None,
        });
        assert!(is_design(&i, &old));
    }

    #[test]
    fn spend_splits_by_stage_and_model_and_filters() {
        let mut a = item(1, "web", Pipeline::bug_fix());
        a.note_usage("gpt-x", 100, 10);
        a.stage = 1;
        a.note_usage("gpt-x", 50, 0);
        a.note_usage("claude-y", 5, 5);
        // Spent before the split was recorded.
        a.cost.tokens_in += 40;
        let mut b = item(2, "api", Pipeline::bug_fix());
        b.note_usage("claude-y", 1000, 0);
        let items = [a, b];
        let all = compute(&items, &[], NOW, 30, &Filter::default());
        assert_eq!(all.tokens, 1210);
        assert_eq!(all.spend.by_project[0].label, "api");
        assert_eq!(all.spend.by_model[0].key, "claude-y");
        assert!(all
            .spend
            .by_stage
            .iter()
            .any(|r| r.key == "unattributed" && r.value == 40.0));
        let gpt = compute(
            &items,
            &[],
            NOW,
            30,
            &Filter {
                model: Some("gpt-x".into()),
                ..Filter::default()
            },
        );
        assert_eq!(gpt.items, 1);
        assert_eq!(gpt.tokens, 200);
        // An order mostly on claude spent a little on gpt-x: its gpt-x
        // tokens count, but its verdicts and time are claude's.
        let mut c = item(3, "web", Pipeline::bug_fix());
        c.note_usage("claude-y", 900, 0);
        c.note_usage("gpt-x", 7, 0);
        c.verdicts.push(verdict(Verdict::Accept, None, Some(false)));
        let items = [items[0].clone(), items[1].clone(), c];
        let gpt = compute(
            &items,
            &[],
            NOW,
            30,
            &Filter {
                model: Some("gpt-x".into()),
                ..Filter::default()
            },
        );
        assert_eq!(gpt.tokens, 207);
        assert_eq!(gpt.items, 1, "the claude order is not counted as gpt-x's");
        assert_eq!(gpt.touched, 2, "but its gpt-x spend is");
        assert_eq!(gpt.ship.verdicts, 0);
        let claude = compute(
            &items,
            &[],
            NOW,
            30,
            &Filter {
                model: Some("claude-y".into()),
                ..Filter::default()
            },
        );
        assert_eq!(claude.ship.verdicts, 1);
        let web = compute(
            &items,
            &[],
            NOW,
            30,
            &Filter {
                project: Some("web".into()),
                ..Filter::default()
            },
        );
        assert_eq!(web.spend.by_project.len(), 1);
        let both = compute(
            &items,
            &[],
            NOW,
            30,
            &Filter {
                project: Some("web,api".into()),
                ..Filter::default()
            },
        );
        let every = compute(&items, &[], NOW, 30, &Filter::default());
        assert_eq!(both.tokens, every.tokens, "web and api are every project");
        assert_eq!(both.spend.by_project.len(), 2);
        let none = compute(
            &items,
            &[],
            NOW,
            30,
            &Filter {
                project: Some("docs,ops".into()),
                ..Filter::default()
            },
        );
        assert_eq!(none.tokens, 0);
    }

    #[test]
    fn time_goes_to_the_stage_that_was_working() {
        let mut i = item(1, "web", Pipeline::bug_fix());
        let start = i.created_at.unwrap().0;
        let at = |h: i64, stage, kind| TrailEntry {
            at: Some(Timestamp(start + h * 3_600_000)),
            stage,
            kind,
            note: String::new(),
            stop: None,
        };
        i.trail = vec![
            at(1, 0, TrailKind::Dispatched),
            at(4, 0, TrailKind::Gated),
            at(6, 0, TrailKind::Shipped),
        ];
        i.state = ItemState::Done {
            note: String::new(),
        };
        i.finished_at = Some(Timestamp(start + 6 * 3_600_000));
        let m = compute(&[i], &[], NOW, 30, &Filter::default());
        let get = |k: &str| m.time.by_stage.iter().find(|r| r.key == k).map(|r| r.value);
        assert_eq!(get("queued"), Some(3_600_000.0));
        assert_eq!(get("you"), Some(7_200_000.0));
        assert_eq!(
            m.time.by_stage.iter().map(|r| r.value).sum::<f64>(),
            6.0 * 3_600_000.0
        );
    }

    #[test]
    fn tools_are_ranked_by_use_with_their_cost() {
        let i = item(1, "web", Pipeline::bug_fix());
        let call = |tool: &str, ms, bytes, refused| ToolUse {
            item: "WO-1".into(),
            tool: tool.into(),
            model: "gpt-x".into(),
            at: Some(NOW),
            ms,
            refused,
            interrupted: false,
            result_bytes: bytes,
        };
        let tools = [
            call("bash", Some(1000), 400, false),
            call("bash", Some(3000), 400, true),
            call("read_file", None, 4000, false),
            ToolUse {
                interrupted: true,
                ..call("bash", None, 0, false)
            },
            ToolUse {
                item: "WO-9".into(),
                ..call("bash", None, 0, false)
            },
        ];
        let m = compute(&[i], &tools, NOW, 30, &Filter::default());
        assert_eq!(m.tools[0].tool, "bash");
        assert_eq!(
            m.tools[0].calls, 3,
            "a call from an unmeasured order is left out"
        );
        assert_eq!(m.tools[0].refused, 1);
        assert_eq!(m.tools[0].interrupted, 1, "a cut-off call is not a refusal");
        assert_eq!(m.tools[0].avg_ms, Some(2000));
        assert_eq!(m.tools[0].est_tokens, 200);
        assert_eq!(m.tools[1].est_tokens, 1000);
        assert_eq!(m.tools[0].by_project, vec![("web".to_string(), 3)]);

        let late = ToolUse {
            at: Some(Timestamp(NOW.0 + 1)),
            ..call("grep", None, 0, false)
        };
        let i = item(1, "web", Pipeline::bug_fix());
        let m = compute_between(&[i], &[late], Timestamp(0), NOW, 30, &Filter::default());
        assert!(m.tools.is_empty(), "a call after the range is left out");
    }
}
