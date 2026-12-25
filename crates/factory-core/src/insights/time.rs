//! Where time went: each order's life cut into slices that were either
//! working or waiting, from its trail and from when its runs were active.
//!
//! A stage being open is not work. The server may be off, the machine asleep,
//! or the stage waiting on something outside, so a silence longer than
//! [`QUIET_MS`] inside a stage counts as waiting.

use super::{item_model, series, Breakdown, Buckets, Series, Tally};
use crate::metrics::{self, build_model, DAY_MS};
use crate::pipeline::{Executor, StageKind};
use crate::range::day_of;
use crate::work::{TrailEntry, TrailKind, WatchOutcome, WorkItem};
use crate::{Entry, Timestamp};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The longest silence inside a stage that still counts as work.
pub const QUIET_MS: i64 = 10 * 60 * 1000;

const NO_MODEL: &str = "No model";

/// A moment, or a stretch, when an item's run was doing something.
#[derive(Debug, Clone, PartialEq)]
pub struct Activity {
    pub item: String,
    /// The model behind it, where that was recorded.
    pub model: Option<String>,
    pub start: i64,
    /// `None` while it is still going.
    pub end: Option<i64>,
}

impl Activity {
    /// What one line of a run's log says about when it was active. A call cut
    /// off by a restart has no known end, so only its start counts. `model` is
    /// the run's own, for older calls that did not record theirs.
    pub fn of(item: &str, model: &str, entry: &Entry) -> Option<Self> {
        let (start, end, model): (_, _, Option<&str>) = match entry {
            Entry::Message(m) => (m.at?, m.at, None),
            Entry::Note(n) => (n.at?, n.at, None),
            Entry::Tool(t) => {
                let start = t.at?;
                let end = t.settled_at.or(t.outcome.as_ref().map(|_| start));
                (start, end, Some(t.model.as_deref().unwrap_or(model)))
            }
        };
        Some(Self {
            item: item.to_string(),
            model: model.map(str::to_string),
            start: start.0,
            end: end.map(|t| t.0),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct TimeSpent {
    pub working: Spent,
    pub waiting: Spent,
    pub both: Spent,
    /// Working time with orders that ran side by side counted once.
    pub clock_ms: i64,
    pub builders: Vec<BuildTime>,
    /// Orders finished in the period and now verified.
    pub verified: usize,
    /// Orders with no run log, whose stages count as working throughout.
    pub unlogged: usize,
}

/// One kind of time. `ms`, `daily` and `by` count only what fell inside the
/// period; the rest covers the whole life of orders that finished in it.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Spent {
    pub ms: i64,
    /// Orders with any of this time in the period.
    pub orders: usize,
    pub daily: Series,
    /// `by_stage` holds stages for working time and reasons for waiting time.
    pub by: Breakdown,
    /// Completed orders by finish date.
    pub finished: Series,
    pub median: Option<i64>,
    pub p90: Option<i64>,
    /// Over every settled order, scrapped ones included.
    pub settled_ms: i64,
}

/// Average times of the completed orders one model built.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct BuildTime {
    pub model: String,
    pub finished: usize,
    pub building_ms: i64,
    pub working_ms: i64,
    pub waiting_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
struct Slice {
    from: i64,
    to: i64,
    key: &'static str,
    label: &'static str,
    working: bool,
    model: String,
}

impl Slice {
    fn ms(&self) -> i64 {
        self.to - self.from
    }
}

/// What an item was doing between two trail entries.
#[derive(Clone, Copy)]
enum Phase {
    Stage(&'static str, &'static str, Option<StageKind>),
    Waiting(&'static str, &'static str),
}

const QUEUED: Phase = Phase::Waiting("queued", "In the queue");

/// The stage a dispatch started. Its note names it ("Build started."), which
/// outlives a review being turned into a fix; the index then points into the
/// item's new line, so it is only the fallback.
fn dispatched(item: &WorkItem, entry: &TrailEntry) -> Phase {
    let named = entry.note.split(" started").next().unwrap_or_default();
    // A station since removed, still in old trails.
    if named == "Verify" {
        return Phase::Stage("verify", "Verify", None);
    }
    let kind = StageKind::ALL
        .into_iter()
        .find(|k| k.label() == named)
        // What older trails called Design and Agent review.
        .or_else(|| StageKind::from_key(&named.to_lowercase()))
        .or_else(|| item.line.stages.get(entry.stage).map(|s| s.kind))
        .unwrap_or(StageKind::Build);
    Phase::Stage(kind.key(), kind.label(), Some(kind))
}

/// The model that ran a stage: the one behind most of its calls, else the one
/// that spent the most there. A stage no agent works has none.
fn stage_model(item: &WorkItem, kind: Option<StageKind>, active: &[&Activity]) -> String {
    let mut calls: BTreeMap<&str, u64> = BTreeMap::new();
    for m in active.iter().filter_map(|a| a.model.as_deref()) {
        *calls.entry(m).or_default() += 1;
    }
    if calls.is_empty() {
        for e in item.spend.iter().filter(|e| Some(e.kind) == kind) {
            *calls.entry(e.model.as_str()).or_default() += e.cost.tokens();
        }
    }
    match calls.into_iter().max_by_key(|(_, n)| *n) {
        Some((m, _)) => m.to_string(),
        None if kind.is_some_and(|k| k.executor() != Executor::Agent) => NO_MODEL.into(),
        None => item_model(item),
    }
}

/// The item's life from creation to finish, or to `now`, with no gaps.
fn slices(item: &WorkItem, log: &[&Activity], now: i64) -> Vec<Slice> {
    let Some(mut since) = item.created_at.map(|t| t.0) else {
        return Vec::new();
    };
    let logged = !log.is_empty();
    let commands: Vec<Activity> = item
        .commands
        .iter()
        .map(|c| (c.started, Some(c.finished.unwrap_or(c.started))))
        .chain(item.running.iter().map(|c| (c.started, c.finished)))
        .map(|(start, end)| Activity {
            item: String::new(),
            model: None,
            start,
            end,
        })
        .collect();
    let mut log: Vec<&Activity> = log.iter().copied().chain(&commands).collect();
    log.sort_by_key(|a| a.start);

    // A period in the past ends before what is known of the item does.
    let end = item.finished().map(|t| t.0).unwrap_or_else(|| {
        log.iter()
            .map(|a| a.end.unwrap_or(a.start))
            .chain(item.trail.iter().filter_map(|e| e.at.map(|t| t.0)))
            .fold(now, i64::max)
    });
    let waits_for = item_model(item);
    let mut out: Vec<Slice> = Vec::new();
    let mut close = |phase: Phase, from: i64, to: i64| {
        let mut push = |from: i64, to: i64, key, label, working, model: &str| {
            if to > from {
                out.push(Slice {
                    from,
                    to,
                    key,
                    label,
                    working,
                    model: model.to_string(),
                });
            }
        };
        let (key, label, kind) = match phase {
            Phase::Waiting(key, label) => return push(from, to, key, label, false, &waits_for),
            Phase::Stage(key, label, kind) => (key, label, kind),
        };
        let active: Vec<&Activity> = log
            .iter()
            .copied()
            .filter(|a| a.start <= to && a.end.unwrap_or(end) >= from)
            .collect();
        let model = stage_model(item, kind, &active);
        if !logged {
            return push(from, to, key, label, true, &model);
        }
        let mut at = from;
        let spans = active
            .iter()
            .map(|a| (a.start.max(from), a.end.unwrap_or(end).min(to)));
        for (start, stop) in spans.chain([(to, to)]) {
            if start - at > QUIET_MS {
                push(at, start, "quiet", "Went quiet", false, &waits_for);
                at = start;
            }
            push(at, stop, key, label, true, &model);
            at = at.max(stop);
        }
    };

    let mut phase = QUEUED;
    for entry in &item.trail {
        let Some(at) = entry.at.map(|t| t.0.min(end)) else {
            continue;
        };
        let next = match entry.kind {
            TrailKind::Note | TrailKind::Guarded => continue,
            TrailKind::Dispatched => dispatched(item, entry),
            TrailKind::Gated => Phase::Waiting("you", "On you"),
            TrailKind::Stopped => Phase::Waiting("stopped", "Stopped"),
            TrailKind::Blocked => Phase::Waiting("blocked", "Behind other work"),
            _ => QUEUED,
        };
        close(phase, since, at);
        since = since.max(at);
        phase = next;
        if matches!(entry.kind, TrailKind::Shipped | TrailKind::Scrapped) {
            return out;
        }
    }
    close(phase, since, end);
    out
}

/// One kind of time being tallied.
#[derive(Default)]
struct Tallies {
    ms: i64,
    all: Tally,
    stage: Tally,
    project: Tally,
    model: Tally,
    line: Tally,
    daily: Buckets,
    finished: Buckets,
    lives: Vec<i64>,
    settled_ms: i64,
}

impl Tallies {
    /// Adds a slice already cut to the period, split at midnight UTC.
    fn add(&mut self, item: &WorkItem, s: &Slice) {
        let v = s.ms() as f64;
        let project = item.project.as_str();
        self.ms += s.ms();
        self.all.add("all", "All", item, v, None);
        self.stage.add(s.key, s.label, item, v, None);
        self.project.add(project, project, item, v, None);
        self.model.add(&s.model, &s.model, item, v, None);
        self.line.add(&item.line.id, &item.line.name, item, v, None);
        let (key, label) = if s.working {
            ("working", "working")
        } else {
            ("waiting", "waiting")
        };
        let mut at = s.from;
        while at < s.to {
            let day = day_of(Timestamp(at));
            let to = s.to.min((day + 1) * DAY_MS);
            let bucket = self.daily.entry(day).or_default();
            bucket.add(key, label, item, (to - at) as f64, None);
            at = to;
        }
    }

    /// Adds the whole life of an order that completed in the period.
    fn complete(&mut self, item: &WorkItem, ms: i64) {
        self.lives.push(ms);
        if let Some(at) = item.finished() {
            let bucket = self.finished.entry(day_of(at)).or_default();
            bucket.add("order", "Order", item, ms as f64, None);
        }
    }

    fn finish(mut self) -> Spent {
        self.lives.sort_unstable();
        Spent {
            ms: self.ms,
            orders: self.all.rows(None).first().map_or(0, |r| r.count),
            daily: series(self.daily, &["working", "waiting"]),
            by: Breakdown {
                by_stage: self.stage.rows(Some(&super::stage_order())),
                by_project: self.project.rows(None),
                by_model: self.model.rows(None),
                by_line: self.line.rows(None),
            },
            finished: series(self.finished, &[]),
            median: metrics::percentile(&self.lives, 50),
            p90: metrics::percentile(&self.lives, 90),
            settled_ms: self.settled_ms,
        }
    }
}

/// How long the spans cover, counting an overlap once.
fn union(mut spans: Vec<(i64, i64)>) -> i64 {
    spans.sort_unstable();
    let (mut total, mut reached) = (0, i64::MIN);
    for (from, to) in spans {
        if to > reached {
            total += to - from.max(reached);
            reached = to;
        }
    }
    total
}

/// Measures `items` between `start` and `now`. `settled` and `completed` are
/// those of them that finished in it, with and without the scrapped.
pub(super) fn time(
    items: &[&WorkItem],
    settled: &[&WorkItem],
    completed: &[&WorkItem],
    activity: &[Activity],
    start: Timestamp,
    now: Timestamp,
) -> TimeSpent {
    let mut logs: BTreeMap<&str, Vec<&Activity>> = BTreeMap::new();
    for a in activity {
        logs.entry(a.item.as_str()).or_default().push(a);
    }
    let has = |set: &[&WorkItem], i: &WorkItem| set.iter().any(|s| s.id == i.id);
    let (mut working, mut waiting, mut both) =
        (Tallies::default(), Tallies::default(), Tallies::default());
    let mut busy = Vec::new();
    let mut unlogged = 0;
    let mut builders: BTreeMap<String, BuildTime> = BTreeMap::new();
    for &item in items {
        let log = logs.get(item.id.as_str()).map_or(&[][..], Vec::as_slice);
        let life = slices(item, log, now.0);
        let mut worked = false;
        for s in &life {
            // The period's last millisecond belongs to it.
            let (from, to) = (s.from.max(start.0), s.to.min(now.0 + 1));
            if to <= from {
                continue;
            }
            let s = Slice {
                from,
                to,
                ..s.clone()
            };
            both.add(item, &s);
            if s.working {
                working.add(item, &s);
                busy.push((from, to));
                worked = true;
            } else {
                waiting.add(item, &s);
            }
        }
        unlogged += usize::from(worked && log.is_empty());

        if !has(settled, item) {
            continue;
        }
        let total = |keep: &dyn Fn(&Slice) -> bool| -> i64 {
            life.iter().filter(|s| keep(s)).map(Slice::ms).sum()
        };
        let (work, wait) = (total(&|s| s.working), total(&|s| !s.working));
        let done = has(completed, item);
        for (t, ms) in [
            (&mut working, work),
            (&mut waiting, wait),
            (&mut both, work + wait),
        ] {
            t.settled_ms += ms;
            if done {
                t.complete(item, ms);
            }
        }
        if done {
            let b = builders.entry(build_model(item)).or_default();
            b.finished += 1;
            b.working_ms += work;
            b.waiting_ms += wait;
            b.building_ms +=
                total(&|s| s.working && StageKind::from_key(s.key).is_some_and(|k| k.builds()));
        }
    }
    let mut builders: Vec<BuildTime> = builders
        .into_iter()
        .map(|(model, b)| {
            let n = b.finished as i64;
            BuildTime {
                model,
                finished: b.finished,
                building_ms: b.building_ms / n,
                working_ms: b.working_ms / n,
                waiting_ms: b.waiting_ms / n,
            }
        })
        .collect();
    builders.sort_by(|a, b| b.finished.cmp(&a.finished).then(a.model.cmp(&b.model)));
    TimeSpent {
        working: working.finish(),
        waiting: waiting.finish(),
        both: both.finish(),
        clock_ms: union(busy),
        builders,
        verified: settled
            .iter()
            .filter(|i| matches!(i.outcome, Some(WatchOutcome::Verified { .. })))
            .count(),
        unlogged,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flow::{advance, Event};
    use crate::insights::{compute_between, Filter, Insights};
    use crate::pipeline::Pipeline;
    use crate::work::{ItemState, WorkItemId};
    use crate::{CityId, ToolCall, ToolOutcome};

    const MIN: i64 = 60_000;
    const HOUR: i64 = 60 * MIN;
    /// Ten in the morning, UTC.
    const T0: i64 = 20 * DAY_MS + 10 * HOUR;

    fn item(n: u64, trail: &[(i64, usize, TrailKind, &str)], done: Option<i64>) -> WorkItem {
        let mut i = WorkItem::new(
            WorkItemId::numbered(n),
            CityId::new("web"),
            "Do it",
            Pipeline::bug_fix(),
            Some(Timestamp(T0)),
        );
        i.trail = trail
            .iter()
            .map(|(at, stage, kind, note)| TrailEntry {
                at: Some(Timestamp(T0 + at)),
                stage: *stage,
                kind: *kind,
                note: note.to_string(),
                stop: None,
            })
            .collect();
        if let Some(at) = done {
            i.state = ItemState::Done {
                note: String::new(),
            };
            i.finished_at = Some(Timestamp(T0 + at));
        }
        i
    }

    fn act(n: u64, start: i64, end: Option<i64>) -> Activity {
        Activity {
            item: format!("WO-{n}"),
            model: Some("gpt-x".into()),
            start: T0 + start,
            end: end.map(|e| T0 + e),
        }
    }

    fn measure(items: &[WorkItem], log: &[Activity], from: i64, to: i64) -> TimeSpent {
        let m: Insights = compute_between(
            items,
            &[],
            log,
            Timestamp(from),
            Timestamp(to),
            30,
            &Filter::default(),
        );
        m.time
    }

    fn all(items: &[WorkItem], log: &[Activity]) -> TimeSpent {
        measure(items, log, 0, T0 + 9 * HOUR)
    }

    fn stage(s: &Spent, key: &str) -> i64 {
        let row = s.by.by_stage.iter().find(|r| r.key == key);
        row.map_or(0, |r| r.value as i64)
    }

    #[test]
    fn silence_is_waiting_but_a_long_action_is_working() {
        let i = item(
            1,
            &[
                (HOUR, 0, TrailKind::Dispatched, "Build started."),
                (5 * HOUR, 0, TrailKind::Gated, ""),
                (7 * HOUR, 0, TrailKind::Verdict, "Accepted."),
            ],
            Some(7 * HOUR),
        );
        // A 40-minute action, a pause for thought, then nobody home.
        let log = [
            act(1, HOUR, Some(HOUR + 40 * MIN)),
            act(1, HOUR + 49 * MIN, Some(2 * HOUR)),
            act(1, 5 * HOUR, Some(5 * HOUR)),
        ];
        let t = all(&[i], &log);
        assert_eq!(t.working.ms, HOUR);
        assert_eq!(stage(&t.working, "build"), HOUR);
        assert_eq!(stage(&t.waiting, "quiet"), 3 * HOUR);
        assert_eq!(stage(&t.waiting, "queued"), HOUR);
        assert_eq!(stage(&t.waiting, "you"), 2 * HOUR);
        assert_eq!(t.both.ms, 7 * HOUR, "the two add up to the whole life");
        assert_eq!(t.working.median, Some(HOUR));
        assert_eq!(t.waiting.median, Some(6 * HOUR));
        assert_eq!(t.working.by.by_model[0].key, "gpt-x");
        assert_eq!(t.builders[0].building_ms, HOUR);
        assert_eq!(t.builders[0].waiting_ms, 6 * HOUR);
        assert_eq!(t.unlogged, 0);
    }

    #[test]
    fn an_open_action_runs_to_now_and_a_cut_off_one_does_not() {
        let started = [(0, 0, TrailKind::Dispatched, "Build started.")];
        let call = |outcome| {
            Entry::Tool(ToolCall {
                at: Some(Timestamp(T0)),
                outcome,
                ..ToolCall::started("1", "bash", serde_json::json!({}))
            })
        };
        let run = |outcome| {
            let log = Activity::of("WO-1", "run-model", &call(outcome)).unwrap();
            all(&[item(1, &started, None)], &[log])
        };
        let open = run(None).working;
        assert_eq!(open.ms, 9 * HOUR);
        assert_eq!(open.by.by_model[0].key, "run-model", "the call named none");
        let cut = run(Some(ToolOutcome::interrupted("The server stopped")));
        assert_eq!(cut.working.ms, 0);
        assert_eq!(stage(&cut.waiting, "quiet"), 9 * HOUR);
    }

    #[test]
    fn time_is_split_at_midnight_and_cut_to_the_period() {
        // Working from ten in the morning until six the next.
        let i = item(
            1,
            &[(0, 0, TrailKind::Dispatched, "Build started.")],
            Some(20 * HOUR),
        );
        let log = [act(1, 0, Some(20 * HOUR))];
        let t = measure(std::slice::from_ref(&i), &log, 0, 30 * DAY_MS);
        let days: Vec<_> = t
            .working
            .daily
            .iter()
            .map(|(d, r)| (*d, r[0].value))
            .collect();
        assert_eq!(days, [(20, 14. * HOUR as f64), (21, 6. * HOUR as f64)]);

        let t = measure(&[i], &log, 21 * DAY_MS, 22 * DAY_MS - 1);
        assert_eq!(t.working.ms, 6 * HOUR);
        assert_eq!(t.working.daily.len(), 1);
        assert_eq!(t.working.median, Some(20 * HOUR), "an order's whole life");
    }

    #[test]
    fn orders_side_by_side_share_the_clock() {
        let run = |n| {
            item(
                n,
                &[(0, 0, TrailKind::Dispatched, "Build started.")],
                Some(HOUR),
            )
        };
        let log = [act(1, 0, Some(HOUR)), act(2, 0, Some(HOUR))];
        let t = all(&[run(1), run(2)], &log);
        assert_eq!((t.working.ms, t.clock_ms), (2 * HOUR, HOUR));
        assert_eq!(t.working.settled_ms, 2 * HOUR);
        assert_eq!(union(vec![(0, 2), (1, 3), (5, 6)]), 4);
    }

    #[test]
    fn time_held_behind_other_work_is_its_own_reason() {
        let i = item(
            1,
            &[
                (HOUR, 0, TrailKind::Blocked, "Blocked: waiting for WO-2."),
                (2 * HOUR, 0, TrailKind::Note, "Finished: WO-2."),
                (4 * HOUR, 0, TrailKind::Unblocked, "No longer blocked."),
                (5 * HOUR, 0, TrailKind::Dispatched, "Build started."),
            ],
            Some(6 * HOUR),
        );
        let t = all(&[i], &[]);
        assert_eq!(stage(&t.waiting, "blocked"), 3 * HOUR);
        assert_eq!(stage(&t.waiting, "queued"), 2 * HOUR);
        assert_eq!(t.working.ms, HOUR);
    }

    #[test]
    fn a_finished_order_stops_counting() {
        let i = item(
            1,
            &[
                (0, 0, TrailKind::Gated, ""),
                (HOUR, 0, TrailKind::Verdict, "Closed."),
                (8 * HOUR, 0, TrailKind::Note, "The pull request merged."),
            ],
            Some(HOUR),
        );
        let t = all(&[i], &[]);
        assert_eq!(t.waiting.ms, HOUR);
        assert_eq!(stage(&t.waiting, "queued"), 0);
    }

    #[test]
    fn a_stage_keeps_its_name_when_the_order_changes_line() {
        let mut i = item(1, &[], None);
        i.line = Pipeline::pr_review();
        i.stage = 1;
        i.state = ItemState::Queued;
        let mut i = advance(&i, Event::Dispatched, Some(Timestamp(T0))).unwrap();
        assert_eq!(i.current_stage().unwrap().kind, StageKind::Review);
        i.line = Pipeline::bug_fix();
        assert_ne!(i.line.stages[1].kind, StageKind::Review);
        let t = all(&[i], &[]);
        assert_eq!(stage(&t.working, "review"), 9 * HOUR);
        assert_eq!(t.unlogged, 1, "no log, so the whole stage counts");
    }

    #[test]
    fn older_trails_name_their_stages_differently() {
        for (note, key) in [
            ("Review started.", "review"),
            ("Spec started, attempt 2.", "spec"),
            ("Verify started.", "verify"),
            ("Started.", "ship"),
        ] {
            let ship = Pipeline::bug_fix()
                .stages
                .iter()
                .position(|s| s.kind == StageKind::Ship)
                .unwrap();
            let i = item(1, &[(0, ship, TrailKind::Dispatched, note)], Some(HOUR));
            assert_eq!(stage(&all(&[i], &[]).working, key), HOUR, "{note}");
        }
    }

    #[test]
    fn a_ship_command_is_work_with_no_model() {
        let mut i = item(
            1,
            &[(0, 3, TrailKind::Dispatched, "Ship started.")],
            Some(HOUR),
        );
        i.commands = vec![crate::work::CommandRun {
            finished: Some(T0 + HOUR),
            ..crate::work::CommandRun::new("checks", "cargo test", T0)
        }];
        let t = all(
            &[i],
            &[Activity {
                model: None,
                ..act(1, -HOUR, Some(-HOUR))
            }],
        );
        assert_eq!(stage(&t.working, "ship"), HOUR);
        assert_eq!(t.working.by.by_model[0].key, NO_MODEL);
    }
}
