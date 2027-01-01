//! Work items: the unit the factory moves.
//!
//! A [`WorkItem`] is one request travelling down a [`crate::pipeline::Pipeline`]
//! -- "a work order" in the UI. It carries a snapshot of the line it runs on,
//! so a line edited mid-flight cannot shift the stage it is standing at, and
//! a trail of everything that happened to it, which is what the traveler and
//! the ledger read.
//!
//! The item holds no I/O and no clock of its own: every timestamp is handed in
//! by the server. Pure, so it compiles to wasm and the browser reads the same
//! type the engine writes.

use crate::pipeline::{Pipeline, StageKind};
use crate::{CityId, PlanId, Timestamp};
use serde::{Deserialize, Serialize};
use std::fmt;

/// `WO-<n>`, numbered per factory.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WorkItemId(pub String);

impl WorkItemId {
    pub const PREFIX: &'static str = "WO-";

    pub fn numbered(n: u64) -> Self {
        Self(format!("{}{n}", Self::PREFIX))
    }

    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The number, when the id is well formed.
    pub fn number(&self) -> Option<u64> {
        self.0.strip_prefix(Self::PREFIX)?.parse().ok()
    }

    /// Whether a route segment names a work item rather than a plan.
    pub fn looks_like(id: &str) -> bool {
        id.strip_prefix(Self::PREFIX)
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    }
}

impl fmt::Display for WorkItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// How much is riding on an item. Computed, never chosen by the builder
/// (SPEC §5.2); until triage exists it is set when the item is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub enum Risk {
    #[default]
    Low,
    Medium,
    High,
}

impl Risk {
    pub fn label(&self) -> &'static str {
        match self {
            Risk::Low => "LOW",
            Risk::Medium => "MED",
            Risk::High => "HIGH",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub enum Size {
    S,
    #[default]
    M,
    L,
    XL,
}

impl Size {
    pub fn label(&self) -> &'static str {
        match self {
            Size::S => "S",
            Size::M => "M",
            Size::L => "L",
            Size::XL => "XL",
        }
    }
}

/// Why an item is waiting on a person.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Gate {
    /// In the user's words: "This line reviews every item", "HIGH risk".
    /// Every reason, run together.
    pub why: String,
    /// Each reason on its own, for the QC packet's list.
    #[serde(default)]
    pub reasons: Vec<String>,
    /// Waiting for the go-ahead *before* its stage starts (an L0 line),
    /// rather than for a verdict on finished work.
    #[serde(default)]
    pub before: bool,
}

impl Gate {
    pub fn new(why: impl Into<String>) -> Self {
        let why = why.into();
        Self {
            reasons: vec![why.clone()],
            why,
            before: false,
        }
    }
}

/// What an item spent at one stage with one model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpendEntry {
    /// The stage, by index into the item's line.
    pub stage: usize,
    pub kind: StageKind,
    pub model: String,
    pub cost: Cost,
}

/// A verdict given at QC, kept so the line's first-pass yield can be read
/// back without parsing the trail.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QcVerdict {
    #[serde(default)]
    pub at: Option<Timestamp>,
    pub verdict: Verdict,
    /// The gate it was given at, by index. `None` on verdicts recorded
    /// before the gate was written down.
    #[serde(default)]
    pub stage: Option<usize>,
    /// Given on a proposal (a QC gate straight after a Spec stage) rather
    /// than on finished work. `None` when not recorded.
    #[serde(default)]
    pub design: Option<bool>,
}

/// What became of shipped work once it was out (SPEC §9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WatchOutcome {
    /// It is in a pull request the user has not merged yet, so there is
    /// nothing to watch. See [`WorkItem::opened`].
    AwaitingMerge,
    /// Shipped and inside its watch window.
    Watching { until: Option<Timestamp> },
    /// The window closed with nothing wrong.
    Verified { at: Option<Timestamp> },
    /// Something went wrong after it shipped: reverted, its issue reopened,
    /// the base branch's CI went red on it, or the user said so.
    Escaped {
        at: Option<Timestamp>,
        signal: String,
    },
}

impl WatchOutcome {
    pub fn label(&self) -> &'static str {
        match self {
            WatchOutcome::AwaitingMerge => "Awaiting merge",
            WatchOutcome::Watching { .. } => "Watching",
            WatchOutcome::Verified { .. } => "Verified",
            WatchOutcome::Escaped { .. } => "Escaped",
        }
    }

    pub fn key(&self) -> &'static str {
        match self {
            WatchOutcome::AwaitingMerge => "awaiting-merge",
            WatchOutcome::Watching { .. } => "watching",
            WatchOutcome::Verified { .. } => "verified",
            WatchOutcome::Escaped { .. } => "escaped",
        }
    }
}

/// Where an item is in its life. The stage it is at is [`WorkItem::stage`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ItemState {
    /// Waiting for a free slot at its stage.
    Queued,
    /// Its stage's executor is working on it.
    Running,
    /// At a gate, waiting for the user.
    Waiting(Gate),
    /// Stopped: something went wrong that needs a decision or a fix. Resumed
    /// by the user, through one of [`crate::stop::remedies`], or by the
    /// factory: once when an investigation has shipped a fix, and a few times
    /// when auto run finds the stage stuck.
    Stopped {
        why: String,
        #[serde(default)]
        kind: crate::stop::StopKind,
    },
    /// Landed on its base branch, or, while its outcome is
    /// [`WatchOutcome::AwaitingMerge`], in a pull request for it.
    Shipped { commit: String, into: String },
    /// Finished on a line that has nothing to land, such as a review.
    Done { note: String },
    /// Thrown away by the user.
    Scrapped { reason: String },
}

impl ItemState {
    /// Whether nothing more will happen to the item.
    pub fn is_settled(&self) -> bool {
        matches!(
            self,
            ItemState::Shipped { .. } | ItemState::Done { .. } | ItemState::Scrapped { .. }
        )
    }

    pub fn label(&self) -> &'static str {
        match self {
            ItemState::Queued => "Queued",
            ItemState::Running => "Running",
            ItemState::Waiting(_) => "Needs you",
            ItemState::Stopped { .. } => "Stopped",
            ItemState::Shipped { .. } => "Shipped",
            ItemState::Done { .. } => "Done",
            ItemState::Scrapped { .. } => "Scrapped",
        }
    }

    /// A lowercase key for CSS and filters.
    pub fn key(&self) -> &'static str {
        match self {
            ItemState::Queued => "queued",
            ItemState::Running => "running",
            ItemState::Waiting(_) => "waiting",
            ItemState::Stopped { .. } => "stopped",
            ItemState::Shipped { .. } => "shipped",
            ItemState::Done { .. } => "done",
            ItemState::Scrapped { .. } => "scrapped",
        }
    }
}

/// The user's judgement at QC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Verdict {
    Accept,
    Rework {
        note: String,
    },
    Split,
    Scrap {
        reason: String,
    },
    /// Finished at QC with nothing to ship: a pull request's review the user
    /// answered on GitHub, or turned into a fix that is its own order.
    Close {
        note: String,
    },
    /// A pull request's findings, to be fixed by this same item: it leaves
    /// the PR review line for `line` (a bug fix, a change, a feature) and
    /// starts that line's work on the pull request's branch.
    Reroute {
        line: Pipeline,
        note: String,
    },
}

impl Verdict {
    pub fn label(&self) -> &'static str {
        match self {
            Verdict::Accept => "Accepted",
            Verdict::Rework { .. } => "Sent back for rework",
            Verdict::Split => "Split",
            Verdict::Scrap { .. } => "Scrapped",
            Verdict::Close { .. } => "Closed",
            Verdict::Reroute { .. } => "Fixing",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReportStatus {
    /// The stage's job is done.
    Done,
    /// The agent cannot finish it without help.
    Blocked,
}

/// What an agent hands back at the end of a stage, through `report_stage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageReport {
    /// Which stage the report is for: its index in the item's line.
    pub stage: usize,
    /// Which attempt at that stage. A report for an older attempt is stale.
    pub attempt: u32,
    pub status: ReportStatus,
    pub summary: String,
    #[serde(default)]
    pub evidence: Vec<String>,
    /// From Reproduce: the command that shows the problem, and must fail now.
    #[serde(default)]
    pub repro: Option<String>,
    /// From a build stage: why the repro no longer has to pass, when the user's
    /// note contradicts it. See [`WorkItem::check_drop_repro`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drop_repro: Option<String>,
    /// From Review: the blocking and should-fix findings, one per entry. On a
    /// line that builds, they are sent back to be fixed before QC.
    #[serde(default)]
    pub fixes: Vec<String>,
    /// From Design, for an item about a GitHub issue: whether to fix it or
    /// answer it, and the comment drafted either way.
    #[serde(default)]
    pub issue: Option<IssueVerdict>,
    /// From Design, for feedback on the user's own pull request: what to do
    /// about each open comment.
    #[serde(default)]
    pub feedback: Vec<crate::feedback::CommentPlan>,
    /// From Design, for an investigation: what is behind the stop.
    #[serde(default)]
    pub finding: Option<Finding>,
    /// The few screenshots the agent picked as showing the change, so the
    /// user sees them at the end of the report without opening the log.
    #[serde(default)]
    pub screenshots: Vec<Screenshot>,
    /// The kind of stage it is for, kept once the item has left the line
    /// `stage` counts along. Read it with [`WorkItem::reported_by`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub station: Option<StageKind>,
}

/// One screenshot a stage report points at: a workspace-relative image path
/// and a line saying what it shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Screenshot {
    pub path: String,
    #[serde(default)]
    pub caption: String,
}

/// What an investigation concluded about the stop it looked into. Anything
/// but `Fix` ends the investigation there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Finding {
    /// A real problem this project can fix. The user approves the fix first.
    Fix,
    /// A real problem whose fix is not a change to this project.
    Outside,
    NoProblem,
}

impl Finding {
    /// Reads the key `report_stage` takes.
    pub fn from_key(key: &str) -> Option<Self> {
        match key.trim() {
            "fix" => Some(Finding::Fix),
            "outside" => Some(Finding::Outside),
            "none" => Some(Finding::NoProblem),
            _ => None,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Finding::Fix => "Found a problem to fix",
            Finding::Outside => "Found a problem that cannot be fixed here",
            Finding::NoProblem => "Found no problem",
        }
    }
}

/// What Design recommends for a GitHub issue or security advisory: build a
/// fix, or answer it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueRecommendation {
    #[serde(alias = "Fix")]
    Fix,
    #[serde(alias = "Comment")]
    Comment,
}

impl IssueRecommendation {
    /// What it advises, as the user reads it.
    pub fn advice(&self) -> &'static str {
        match self {
            IssueRecommendation::Fix => "fix it",
            IssueRecommendation::Comment => "reply without building a fix",
        }
    }

    pub fn key(&self) -> &'static str {
        match self {
            IssueRecommendation::Fix => "fix",
            IssueRecommendation::Comment => "comment",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key.trim() {
            "fix" => Some(IssueRecommendation::Fix),
            "comment" => Some(IssueRecommendation::Comment),
            _ => None,
        }
    }
}

/// Design's verdict on a GitHub issue or security advisory, which the user decides at the gate
/// after it: approve the fix, or post the comment (edited if he likes) and
/// close the issue or not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueVerdict {
    pub recommendation: IssueRecommendation,
    /// Why, in a sentence or two, for the user.
    #[serde(default)]
    pub reason: String,
    /// The reply to the person who filed the issue.
    pub comment: String,
    /// Whether the agent suggests closing the issue with the comment.
    #[serde(default)]
    pub close: bool,
}

/// One check run before shipping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    pub name: String,
    /// The command, or empty for a named check that has no command yet.
    #[serde(default)]
    pub cmd: String,
    pub outcome: CheckOutcome,
    /// The log's file name in the item's evidence folder, if one was kept.
    #[serde(default)]
    pub log: Option<String>,
    #[serde(default)]
    pub millis: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckOutcome {
    Passed,
    Failed,
    /// Could not be run, so it proves nothing either way. Makes the item
    /// "uncertain", which sends it to QC.
    Skipped,
}

/// What the item's runs have cost so far.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Cost {
    #[serde(default)]
    pub tokens_in: u64,
    #[serde(default)]
    pub tokens_out: u64,
    #[serde(default)]
    pub requests: u64,
    /// Dollars, where a price is known for the models used.
    #[serde(default)]
    pub usd: Option<f64>,
}

impl Cost {
    pub fn tokens(&self) -> u64 {
        self.tokens_in + self.tokens_out
    }

    /// Adds one model call, pricing it when `model` has a known price.
    pub fn add(&mut self, model: &str, tokens_in: u64, tokens_out: u64) {
        self.requests += 1;
        self.tokens_in += tokens_in;
        self.tokens_out += tokens_out;
        if let Some((per_in, per_out)) = price_per_million(model) {
            let usd = (tokens_in as f64 * per_in + tokens_out as f64 * per_out) / 1_000_000.0;
            self.usd = Some(self.usd.unwrap_or(0.0) + usd);
        }
    }

    /// Adds what was spent elsewhere, already priced.
    pub fn join(&mut self, other: &Cost) {
        self.tokens_in += other.tokens_in;
        self.tokens_out += other.tokens_out;
        self.requests += other.requests;
        if let Some(usd) = other.usd {
            self.usd = Some(self.usd.unwrap_or(0.0) + usd);
        }
    }

    /// What one model call costs, priced when `model` has a known price.
    pub fn of(model: &str, tokens_in: u64, tokens_out: u64) -> Self {
        let mut c = Cost::default();
        c.add(model, tokens_in, tokens_out);
        c
    }

    /// Dollars as the user reads them: `$0.48`, or `None` when unpriced.
    pub fn usd_label(&self) -> Option<String> {
        self.usd.map(|u| format!("${u:.2}"))
    }
}

/// List price in dollars per million (input, output) tokens for a model,
/// matched on its family. `None` for a model with no known price -- the
/// offline mock among them -- so an unknown model shows no cost rather
/// than a made-up one. A model on the user's own server has no list price,
/// whatever its name resembles.
pub fn price_per_million(model: &str) -> Option<(f64, f64)> {
    if crate::model_server::is_custom(model) {
        return None;
    }
    let m = model.to_ascii_lowercase();
    // Opus dropped from $15/$75 to $5/$25 at 4.5; only the older ones keep
    // the legacy price, so a newer Opus is not billed at three times its cost.
    if m.contains("opus") {
        let legacy = [
            "opus-3", "3-opus", "opus-4.0", "opus-4-0", "opus-4.1", "opus-4-1",
        ]
        .iter()
        .any(|k| m.contains(k))
            || m.ends_with("opus-4")
            || m.contains("opus-4-2025");
        return Some(if legacy { (15.0, 75.0) } else { (5.0, 25.0) });
    }
    let table: &[(&str, (f64, f64))] = &[
        ("sonnet", (3.0, 15.0)),
        ("haiku", (0.8, 4.0)),
        ("gpt-4.1-mini", (0.4, 1.6)),
        ("gpt-5-mini", (0.25, 2.0)),
        ("mini", (0.4, 1.6)),
        ("flash", (0.3, 2.5)),
        ("gemini", (1.25, 10.0)),
        ("gpt-4o", (2.5, 10.0)),
        ("gpt-4.1", (2.0, 8.0)),
        ("gpt-", (1.25, 10.0)),
        ("o3", (2.0, 8.0)),
        ("o4", (1.1, 4.4)),
    ];
    table
        .iter()
        .find(|(k, _)| m.contains(k))
        .map(|(_, price)| *price)
}

#[cfg(test)]
mod cost_tests {
    use super::*;

    #[test]
    fn a_model_on_the_users_own_server_has_no_price() {
        assert!(price_per_million("copilot/gpt-5-mini").is_some());
        assert_eq!(price_per_million("custom/ollama/ministral-3:3b"), None);
        assert_eq!(Cost::of("custom/ollama/gemini-local", 1000, 10).usd, None);
    }

    /// WO-51: 86 requests re-sending ~63k tokens of context each were priced
    /// at the legacy Opus rate ($15/M, no cache discount) and showed $81.97.
    /// Current Opus models list at $5/M input, and a repeated prompt prefix
    /// is billed as cached input at a fraction of that.
    #[test]
    fn wo_51_current_opus_is_not_priced_at_the_legacy_rate() {
        let mut c = Cost::default();
        for _ in 0..86 {
            c.add("copilot/claude-opus-5.5", 63_539, 0);
        }
        let usd = c.usd.unwrap();
        assert!(usd < 30.0, "5.46M input tokens priced at ${usd:.2}");
    }

    #[test]
    fn a_priced_model_adds_dollars_and_an_unpriced_one_does_not() {
        let mut c = Cost::default();
        c.add("mock", 1_000_000, 0);
        assert_eq!(c.usd, None);
        assert_eq!(c.requests, 1);
        c.add("claude-sonnet-5.5", 1_000_000, 100_000);
        assert_eq!(c.usd_label().as_deref(), Some("$4.50"));
        assert_eq!(c.tokens(), 2_100_000);
    }

    #[test]
    fn the_family_decides_the_price() {
        assert_eq!(price_per_million("claude-opus-5"), Some((5.0, 25.0)));
        assert_eq!(price_per_million("claude-opus-4-1"), Some((15.0, 75.0)));
        assert_eq!(price_per_million("gpt-5-mini"), Some((0.25, 2.0)));
        assert_eq!(price_per_million("mock"), None);
    }
}

/// Side effects the engine has promised to carry out for an item.
///
/// Written to the item *before* the effect starts (the outbox), so a restart
/// knows exactly what was in flight and can check whether it happened before
/// doing it again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Effect {
    /// Run the agent for `stage`, attempt `attempt`.
    StartRun { stage: usize, attempt: u32 },
    /// Rebase, sort out the merge, land.
    Ship { stage: usize, attempt: u32 },
    /// Run the repro Reproduce reported, which must fail before any fix.
    ConfirmRed { stage: usize, attempt: u32 },
}

/// Which queue a work item waits in: for an agent, or for anything else
/// (checks, builds, commands, shipping), which only the machine limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SlotKind {
    Agent,
    General,
}

impl SlotKind {
    /// The pool the stage `kind` runs in.
    pub fn of_stage(kind: StageKind) -> Self {
        match kind.executor() {
            crate::pipeline::Executor::Agent => SlotKind::Agent,
            _ => SlotKind::General,
        }
    }

    /// The queue's name as shown.
    pub fn label(&self) -> &'static str {
        match self {
            SlotKind::Agent => "an agent",
            SlotKind::General => "a general slot",
        }
    }
}

impl Effect {
    pub fn slot_kind(&self) -> SlotKind {
        match self {
            Effect::StartRun { .. } => SlotKind::Agent,
            Effect::Ship { .. } | Effect::ConfirmRed { .. } => SlotKind::General,
        }
    }

    pub fn stage(&self) -> usize {
        match self {
            Effect::StartRun { stage, .. }
            | Effect::Ship { stage, .. }
            | Effect::ConfirmRed { stage, .. } => *stage,
        }
    }

    pub fn attempt(&self) -> u32 {
        match self {
            Effect::StartRun { attempt, .. }
            | Effect::Ship { attempt, .. }
            | Effect::ConfirmRed { attempt, .. } => *attempt,
        }
    }
}

/// Where shipped work landed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Landed {
    pub commit: String,
    pub into: String,
}

/// The pull request Ship opened for an item's work, because its project takes
/// changes to `base` no other way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenedPullRequest {
    pub number: u64,
    pub url: String,
    pub base: String,
}

/// What kind of thing happened, for the trail and `events.jsonl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrailKind {
    Created,
    Entered,
    Skipped,
    Dispatched,
    Reported,
    ChecksPassed,
    ChecksFailed,
    Gated,
    Verdict,
    Shipped,
    Stopped,
    Resumed,
    Scrapped,
    Note,
    /// A guard looked at the change.
    Guarded,
    /// The user applied a remedy to a stop.
    Remedied,
    /// Auto run started a stuck stage again.
    Restarted,
    /// It started waiting for other work to finish.
    Blocked,
    /// Nothing it waited for is outstanding any more.
    Unblocked,
    /// The user moved it to another line, which set it going again.
    Moved,
}

/// One line of an item's history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrailEntry {
    #[serde(default)]
    pub at: Option<Timestamp>,
    /// The stage it happened at, by index.
    pub stage: usize,
    pub kind: TrailKind,
    pub note: String,
    /// For a stop: what kind it was, so the andon can count them.
    #[serde(default)]
    pub stop: Option<crate::stop::StopKind>,
    /// The kind of stage it was, kept once the item has left the line `stage`
    /// counts along. Read it with [`WorkItem::station_of`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub station: Option<StageKind>,
}

/// One request travelling down a line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkItem {
    pub id: WorkItemId,
    pub project: CityId,
    pub title: String,
    /// What was asked for, as it was asked.
    pub request: String,
    /// The line, as it stood when the item was put on it.
    pub line: Pipeline,
    /// The line the user picked for it, until it next changes stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_line: Option<Box<Pipeline>>,
    #[serde(default)]
    pub risk: Risk,
    #[serde(default)]
    pub size: Size,
    /// Index into `line.stages`. Equal to the length once past the last one.
    pub stage: usize,
    pub state: ItemState,
    /// Attempts made at the current stage.
    #[serde(default)]
    pub attempts: u32,
    /// Times in a row auto run has started this stage again after it got stuck.
    /// Nought again once the stage reports or the user acts on a stop.
    #[serde(default)]
    pub restarts: u32,
    /// Times review has sent the item back to Build since it was last at Ship.
    #[serde(default)]
    pub repairs: u32,
    /// Times Ship has sent it back. Counted apart, so that review rounds do not
    /// leave a first merge conflict with no repair loop.
    #[serde(default)]
    pub ship_repairs: u32,
    /// The agent conversation this item's work happens in.
    #[serde(default)]
    pub run: Option<PlanId>,
    /// The effect the engine has promised and not yet seen finish.
    #[serde(default)]
    pub pending_effect: Option<Effect>,
    /// What the next Build prompt must address: a failed check, a QC note.
    #[serde(default)]
    pub rework: Option<String>,
    /// The latest report from an agent stage.
    #[serde(default)]
    pub report: Option<StageReport>,
    /// What the Spec stage proposed, as markdown: kept so QC can judge the
    /// delivered work against it.
    #[serde(default)]
    pub spec: Option<String>,
    /// The Spec stage whose proposal was approved, by the user or by auto
    /// run. After that the rework knows the plan was already agreed.
    #[serde(default)]
    pub spec_approved: Option<usize>,
    /// The latest checks, from Ship.
    #[serde(default)]
    pub checks: Vec<CheckResult>,
    /// Reasons a human should look when a gate stops: shown, never deciding.
    #[serde(default)]
    pub doubts: Vec<String>,
    /// Where Ship landed the work, once it has.
    #[serde(default)]
    pub landed: Option<Landed>,
    /// The pull request Ship opened to carry the work, if it needed one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened: Option<OpenedPullRequest>,
    #[serde(default)]
    pub trail: Vec<TrailEntry>,
    #[serde(default)]
    pub cost: Cost,
    /// The same spend, split by stage and model. Empty on items from before
    /// it was recorded.
    #[serde(default)]
    pub spend: Vec<SpendEntry>,
    /// The intake request it was dispatched from, if it came through intake.
    #[serde(default)]
    pub from_request: Option<crate::intake::RequestId>,
    /// Recovery record for the corresponding intake update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_receipt: Option<Box<crate::intake::DispatchReceipt>>,
    /// What must finish before its next stage starts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<crate::dependency::Dependency>,
    /// The issue or pull request it is about, if any.
    #[serde(default)]
    pub external: Option<crate::intake::External>,
    /// Design's recommendation for the GitHub issue the item is about.
    #[serde(default)]
    pub issue_verdict: Option<IssueVerdict>,
    /// For an investigation: what Design found behind the stop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding: Option<Finding>,
    /// The pull request this item's work is a fix for. Its run is cut on the
    /// pull request's branch, and Ship pushes there and merges it on GitHub.
    #[serde(default)]
    pub fixes: Option<crate::intake::External>,
    /// For the user's own pull request: the comments on it to answer, and
    /// Design's plan for each.
    #[serde(default)]
    pub feedback: Option<crate::feedback::Feedback>,
    /// For a pull request reviewed before: the head it was reviewed at, so
    /// this review reads only what changed since.
    #[serde(default)]
    pub since: Option<String>,
    /// Set when the user filed this review on GitHub: what the pull request
    /// looked like then, so a later commit or comment brings it back.
    #[serde(default)]
    pub reviewed: Option<crate::intake::ReviewedMark>,
    /// Why its risk is what it is, in the user's words.
    #[serde(default)]
    pub risk_reasons: Vec<String>,
    /// How much testing its project wanted when its current stage started.
    #[serde(default, skip_serializing_if = "crate::TestCoverage::is_full")]
    pub test_coverage: crate::TestCoverage,
    /// Its project went back to full coverage after an earlier stage was told
    /// otherwise. The run's conversation still says so, so later stages are
    /// told that it no longer applies.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub full_coverage_restored: bool,
    /// The command Reproduce left that shows the problem, which must fail
    /// before the fix and pass after it.
    #[serde(default)]
    pub repro: Option<String>,
    /// The user has sent a note or an answer since [`Self::repro`] was
    /// recorded, so what he asked for may contradict it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub noted_since_repro: bool,
    /// Commands that were its repro and are not any more. The run's
    /// conversation still demands them, so later stages are told otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retired_repros: Vec<String>,
    /// The repro's run before the fix: the "red" of red → green.
    #[serde(default)]
    pub repro_red: Option<CheckResult>,
    /// Rules the user let this item past, by [`crate::stop::StopKind::waiver`].
    #[serde(default)]
    pub waived: Vec<String>,
    /// Saved for a review that later changes lines without changing orders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_isolation: Option<crate::Isolation>,
    /// Whether its project was on auto run when it was created. Only such an
    /// item can be approved without the user, so turning auto run on never
    /// touches work that already exists. See [`crate::flow::auto_approvable`].
    #[serde(default)]
    pub auto_run: bool,
    /// It was filed by an agent or a stop that worked from a stranger's text,
    /// so its design waits to be approved, by the user or by auto run, even at
    /// a gate that never stops. See [`crate::intake::Request::design_waits_for_the_user`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub design_needs_user: bool,
    /// Stronger isolation than its line's, when the item needs it: untrusted
    /// text, or a port it could not share.
    #[serde(default)]
    pub isolation: Option<crate::Isolation>,
    /// The isolation the user picked for this one item. It wins over its line,
    /// its project and [`Self::isolation`], up or down. Only he sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation_choice: Option<crate::Isolation>,
    /// What he has picked since, not in force yet: it becomes
    /// [`Self::isolation_choice`] when an agent stage next starts, because what
    /// a run has started cannot be moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_isolation: Option<crate::Isolation>,
    /// What it is queued behind right now, while it waits for a resource:
    /// "tcp:3000, held by WO-2".
    #[serde(default)]
    pub waiting_on: Option<String>,
    /// What its station is doing for it right now, while it runs without an
    /// agent to watch: "re-running tests on the latest base".
    #[serde(default)]
    pub doing: Option<String>,
    /// When it started waiting behind [`Self::waiting_on`], in milliseconds.
    #[serde(default)]
    pub waiting_since: Option<i64>,
    /// The command its station is running right now, if any.
    #[serde(default)]
    pub running: Option<CommandRun>,
    /// Commands its stations ran, oldest first, the last [`COMMAND_HISTORY`].
    #[serde(default)]
    pub commands: Vec<CommandRun>,
    /// Every verdict given at QC, oldest first.
    #[serde(default)]
    pub verdicts: Vec<QcVerdict>,
    /// What became of it after it shipped.
    #[serde(default)]
    pub outcome: Option<WatchOutcome>,
    /// On an L0 line, the stage the user said may start: the go-ahead is
    /// for that stage, once.
    #[serde(default)]
    pub cleared: Option<usize>,
    /// When it shipped, finished or was scrapped.
    #[serde(default)]
    pub finished_at: Option<Timestamp>,
    /// Where the user put it in the queue: higher is dispatched sooner.
    /// Zero for anything he has not moved.
    #[serde(default)]
    pub priority: i64,
    #[serde(default)]
    pub created_at: Option<Timestamp>,
    #[serde(default)]
    pub updated_at: Option<Timestamp>,
}

/// How the first entry in an item's log starts.
const OPENED_ON: &str = "Opened on the ";

impl WorkItem {
    /// What it was taken in from on GitHub: its `external`, or -- for
    /// feedback on the user's own pull request -- the pull request it answers.
    /// Sync and duplicate checks look items up by this.
    pub fn intake_key(&self) -> Option<&crate::intake::External> {
        self.external
            .as_ref()
            .or(self.fixes.as_ref().filter(|_| self.feedback.is_some()))
    }

    /// The pull request this item is attached to: the one it fixes, or the
    /// one it was taken in from. An issue is not one.
    pub fn pull_request_number(&self) -> Option<u64> {
        self.fixes
            .as_ref()
            .or(self.external.as_ref().filter(|e| e.key.starts_with("pr:")))
            .map(|e| e.number)
    }

    /// The pull request its work is in, while the user has yet to merge it.
    pub fn awaiting_merge(&self) -> Option<&OpenedPullRequest> {
        self.opened
            .as_ref()
            .filter(|_| self.outcome == Some(WatchOutcome::AwaitingMerge))
    }

    /// The GitHub issue it is about, if it is about one.
    pub fn issue_number(&self) -> Option<u64> {
        self.external
            .as_ref()
            .filter(|e| e.key.starts_with("issue:"))
            .map(|e| e.number)
    }

    /// The GitHub issue or security advisory it came from, which can be
    /// answered with a comment instead of a fix.
    pub fn answerable(&self) -> Option<&crate::intake::External> {
        use crate::intake::ExternalKind;
        self.external
            .as_ref()
            .filter(|e| matches!(e.kind(), ExternalKind::Issue | ExternalKind::Advisory))
    }

    /// The security advisory it came from, if it came from one. Its fix is
    /// never pushed: that could reveal the problem before the user publishes.
    pub fn advisory(&self) -> Option<&crate::intake::External> {
        self.external
            .as_ref()
            .filter(|e| e.kind() == crate::intake::ExternalKind::Advisory)
    }

    /// Whether it waits at the gate after Design with a choice to make about
    /// a GitHub issue or advisory: fix it, or answer it with a comment.
    pub fn awaits_issue_decision(&self) -> bool {
        self.issue_verdict.is_some()
            && self.answerable().is_some()
            && matches!(self.state, ItemState::Waiting(_))
            && self.line.spec_before_gate(self.stage).is_some()
    }

    /// Whether it waits at the gate after Design with a plan for the
    /// feedback on the user's own pull request.
    pub fn awaits_feedback_decision(&self) -> bool {
        self.feedback.as_ref().is_some_and(|f| !f.plan.is_empty())
            && matches!(self.state, ItemState::Waiting(_))
            && self.line.spec_before_gate(self.stage).is_some()
    }

    /// Whether it waits at QC, before or after the build, with a plan for the
    /// feedback on the user's own pull request.
    pub fn is_feedback_at_gate(&self) -> bool {
        self.feedback.as_ref().is_some_and(|f| !f.plan.is_empty()) && self.is_at_qc()
    }

    /// Whether it is a pull request's review waiting at QC for the user's
    /// verdict.
    pub fn is_review_at_gate(&self) -> bool {
        self.line.reviews_pull_request() && self.is_at_qc()
    }

    fn is_at_qc(&self) -> bool {
        matches!(&self.state, ItemState::Waiting(g) if !g.before)
            && self.stage_kind() == Some(StageKind::Qc)
    }

    /// The pull request it reviews, if this item can become the work that
    /// fixes it: only the built-in review line hands its findings on.
    pub fn reviewed_pull_request(&self) -> Option<&crate::intake::External> {
        self.external
            .as_ref()
            .filter(|_| self.line.id == "pr-review")
    }

    /// A new item at the first stage of `line`.
    pub fn new(
        id: WorkItemId,
        project: CityId,
        request: impl Into<String>,
        line: Pipeline,
        at: Option<Timestamp>,
    ) -> Self {
        let request = request.into();
        let title = crate::title_from_prompt(&request);
        let mut item = Self {
            id,
            project,
            title,
            request,
            line,
            next_line: None,
            risk: Risk::default(),
            size: Size::default(),
            stage: 0,
            state: ItemState::Queued,
            attempts: 0,
            restarts: 0,
            repairs: 0,
            ship_repairs: 0,
            run: None,
            pending_effect: None,
            rework: None,
            report: None,
            spec: None,
            spec_approved: None,
            checks: Vec::new(),
            doubts: Vec::new(),
            landed: None,
            opened: None,
            trail: Vec::new(),
            cost: Cost::default(),
            spend: Vec::new(),
            from_request: None,
            dispatch_receipt: None,
            depends_on: Vec::new(),
            external: None,
            issue_verdict: None,
            finding: None,
            fixes: None,
            feedback: None,
            since: None,
            reviewed: None,
            risk_reasons: Vec::new(),
            test_coverage: crate::TestCoverage::default(),
            full_coverage_restored: false,
            repro: None,
            noted_since_repro: false,
            retired_repros: Vec::new(),
            repro_red: None,
            waived: Vec::new(),
            project_isolation: None,
            auto_run: false,
            design_needs_user: false,
            isolation: None,
            isolation_choice: None,
            next_isolation: None,
            waiting_on: None,
            doing: None,
            waiting_since: None,
            running: None,
            commands: Vec::new(),
            verdicts: Vec::new(),
            outcome: None,
            cleared: None,
            finished_at: None,
            priority: 0,
            created_at: at,
            updated_at: at,
        };
        let note = format!("{OPENED_ON}{} line.", item.line.name);
        item.log(at, TrailKind::Created, note);
        item
    }

    /// The name of the line it was first on. Once it has been moved, only its
    /// log still says.
    pub fn filed_on(&self) -> &str {
        self.trail
            .iter()
            .find(|t| t.kind == TrailKind::Created)
            .and_then(|t| t.note.strip_prefix(OPENED_ON)?.strip_suffix(" line."))
            .unwrap_or(&self.line.name)
    }

    /// Whether it is running `attempt` at the agent stage `stage` now.
    pub fn is_on_attempt(&self, stage: usize, attempt: u32) -> bool {
        self.state == ItemState::Running
            && self.pending_effect == Some(Effect::StartRun { stage, attempt })
    }

    /// Starts recording `run` as the command running now. One that was
    /// still marked running is filed unfinished.
    pub fn command_started(&mut self, run: CommandRun) {
        if let Some(old) = self.running.take() {
            self.file_command(old);
        }
        self.running = Some(run);
    }

    /// Ends the running command at `at` with `exit` (`None`: it could not be
    /// run, or was cut off) and files it in the history.
    pub fn command_finished(&mut self, at: i64, exit: Option<i32>) {
        if let Some(mut run) = self.running.take() {
            run.finished = Some(at);
            run.exit = exit;
            self.file_command(run);
        }
    }

    fn file_command(&mut self, run: CommandRun) {
        self.commands.push(run);
        let over = self.commands.len().saturating_sub(COMMAND_HISTORY);
        self.commands.drain(..over);
    }

    /// When it settled; for an item written before that was recorded, its
    /// last update.
    pub fn finished(&self) -> Option<Timestamp> {
        if !self.state.is_settled() {
            return None;
        }
        self.finished_at.or(self.updated_at)
    }

    /// Adds one model call to the item's cost, attributed to its current
    /// stage and `model`.
    pub fn note_usage(&mut self, model: &str, tokens_in: u64, tokens_out: u64) {
        self.cost.add(model, tokens_in, tokens_out);
        let stage = self.stage;
        let kind = self
            .line
            .stages
            .get(stage)
            .map(|s| s.kind)
            .unwrap_or(StageKind::Build);
        let call = Cost::of(model, tokens_in, tokens_out);
        // The kind too: a review moved onto the line that fixes its findings
        // has another kind of stage at the same index.
        match self
            .spend
            .iter_mut()
            .find(|e| e.stage == stage && e.kind == kind && e.model == model)
        {
            Some(e) => e.cost.join(&call),
            None => self.spend.push(SpendEntry {
                stage,
                kind,
                model: model.to_string(),
                cost: call,
            }),
        }
    }

    pub fn log(&mut self, at: Option<Timestamp>, kind: TrailKind, note: impl Into<String>) {
        self.trail.push(TrailEntry {
            at,
            stage: self.stage,
            kind,
            note: note.into(),
            stop: None,
            station: None,
        });
        if at.is_some() {
            self.updated_at = at;
        }
    }

    /// The isolation its runs and checks get: what the user picked for it, else
    /// its line's, or stronger. On a Windows project, sealed work the user let
    /// run unsealed is shared.
    pub fn effective_isolation(&self) -> crate::Isolation {
        if let Some(choice) = self.isolation_choice.filter(|_| !self.project.is_windows()) {
            return choice;
        }
        let wanted = match self.isolation {
            Some(i) => self.line.isolation.at_least(i),
            None => self.line.isolation,
        };
        if self.project.is_windows() {
            if self.waives(crate::stop::WAIVE_SEAL) {
                return crate::Isolation::Shared;
            }
            wanted.on_windows()
        } else {
            wanted
        }
    }

    /// Whether its runs have a filesystem of their own. Never on a Windows
    /// project, which has none to give: work that needs one stops there.
    pub fn has_isolated_files(&self) -> bool {
        !self.project.is_windows() && self.effective_isolation().is_sealed()
    }

    /// Why it has the isolation it has, for the user.
    pub fn isolation_reason(&self) -> &'static str {
        use crate::Isolation::{Isolated, Sealed};
        let of_line = self.line.isolation;
        if self.isolation_choice.is_some() {
            "You chose this for this order."
        } else if self.isolation == Some(Sealed) {
            "Its request was written by someone else, or is based on text that was."
        } else if self.isolation == Some(Isolated) && !of_line.is_isolated() {
            "It was given its own network after a port was busy."
        } else if of_line.is_sealed() && self.project_isolation != Some(Sealed) {
            // A fix of someone else's pull request is sealed on its line.
            if self.fixes.is_some() {
                "It fixes a pull request from someone else, or its line requires this."
            } else {
                "Its line requires this."
            }
        } else if self.project_isolation == Some(of_line) {
            "This is its project's default."
        } else {
            "This is its line's default."
        }
    }

    /// Whether the agent at work on it may drop its repro: only a build stage,
    /// and only once the user has said something since it was recorded.
    pub fn can_drop_repro(&self) -> bool {
        self.repro.is_some()
            && self.noted_since_repro
            && self.stage_kind().is_some_and(|k| k.builds())
    }

    /// Why a report may not drop the repro for `reason`, if it may not. An
    /// agent must not be able to drop a check just because it fails.
    pub fn check_drop_repro(&self, status: ReportStatus, reason: &str) -> Result<(), String> {
        let why = if self.repro.is_none() {
            "This work order has no repro to drop."
        } else if !self.can_drop_repro() {
            "The repro can be dropped only by a build stage, after the user has sent a note that \
             contradicts it. It must still pass."
        } else if status != ReportStatus::Done {
            "The repro is dropped only with work that is done."
        } else if reason.trim().is_empty() {
            "Say in `drop_repro` what the user asked for that the repro contradicts."
        } else {
            return Ok(());
        };
        Err(why.into())
    }

    pub fn waives(&self, rule: &str) -> bool {
        self.waived.iter().any(|w| w == rule)
    }

    /// Whether other work must finish before its next stage starts.
    pub fn is_blocked(&self) -> bool {
        self.state == ItemState::Queued && self.depends_on.iter().any(|d| d.is_open())
    }

    /// The kind of stop it is in, if it is stopped.
    pub fn stop_kind(&self) -> Option<crate::stop::StopKind> {
        match &self.state {
            ItemState::Stopped { kind, .. } => Some(*kind),
            _ => None,
        }
    }

    /// The stage the item is at, unless it is past the end.
    pub fn current_stage(&self) -> Option<&crate::pipeline::Stage> {
        self.line.stages.get(self.stage)
    }

    pub fn stage_kind(&self) -> Option<StageKind> {
        self.current_stage().map(|s| s.kind)
    }

    /// What it is waiting on: the queue it is in while queued, or the slot it
    /// holds while its effect runs. `None` when it needs no slot.
    pub fn waiting_for(&self) -> Option<SlotKind> {
        match (&self.state, &self.pending_effect) {
            (ItemState::Running, Some(effect)) => Some(effect.slot_kind()),
            (ItemState::Queued, _) if self.is_blocked() => None,
            (ItemState::Queued, _) => {
                let kind = self.stage_kind()?;
                match kind.executor() {
                    crate::pipeline::Executor::Pass | crate::pipeline::Executor::Gate => None,
                    _ => Some(SlotKind::of_stage(kind)),
                }
            }
            _ => None,
        }
    }

    /// The kind of stage `entry` was logged at, on whichever line that was.
    pub fn station_of(&self, entry: &TrailEntry) -> Option<StageKind> {
        entry.station.or_else(|| self.kind_at(entry.stage))
    }

    /// The kind of stage its latest report is for.
    pub fn reported_by(&self) -> Option<StageKind> {
        let report = self.report.as_ref()?;
        report.station.or_else(|| self.kind_at(report.stage))
    }

    fn kind_at(&self, stage: usize) -> Option<StageKind> {
        self.line.stages.get(stage).map(|s| s.kind)
    }

    /// The stage's name as shown, or the final state's.
    pub fn stage_label(&self) -> &str {
        match self.current_stage() {
            Some(s) => s.kind.label(),
            None => self.state.label(),
        }
    }

    pub fn number(&self) -> u64 {
        self.id.number().unwrap_or(0)
    }

    /// What the agent says it delivered, from its latest Done report.
    pub fn delivered(&self) -> Option<&str> {
        self.report
            .as_ref()
            .filter(|r| r.status == ReportStatus::Done)
            .map(|r| r.summary.as_str())
    }

    /// Whether it is waiting at QC with nothing to make a person look twice:
    /// LOW risk, no check that failed, no doubts. Such items can be
    /// accepted together.
    pub fn batch_acceptable(&self) -> bool {
        matches!(self.state, ItemState::Waiting(_))
            && self.stage_kind() == Some(StageKind::Qc)
            && self.risk == Risk::Low
            && self.doubts.is_empty()
            && self
                .checks
                .iter()
                .all(|c| c.outcome == CheckOutcome::Passed)
    }
}

/// The order the QC inbox reads in: highest risk first, then oldest.
pub fn qc_order(a: &WorkItem, b: &WorkItem) -> std::cmp::Ordering {
    b.risk
        .cmp(&a.risk)
        .then(a.created_at.cmp(&b.created_at))
        .then(a.number().cmp(&b.number()))
}

/// Lightweight notice that an item changed, for the floor's live view.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ItemPulse {
    pub id: WorkItemId,
    pub project: CityId,
    pub stage: usize,
    pub state: ItemState,
    pub title: String,
    #[serde(default)]
    pub at: Option<Timestamp>,
}

impl ItemPulse {
    pub fn of(item: &WorkItem) -> Self {
        Self {
            id: item.id.clone(),
            project: item.project.clone(),
            stage: item.stage,
            state: item.state.clone(),
            title: item.title.clone(),
            at: item.updated_at,
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_stored_report_without_screenshots_still_loads() {
        let r: StageReport =
            serde_json::from_str(r#"{"stage":0,"attempt":1,"status":"Done","summary":"s"}"#)
                .unwrap();
        assert!(r.screenshots.is_empty());
    }

    use super::*;

    /// WO-570: a review became a fix, and Design ran at the index the review
    /// had, on the same model.
    #[test]
    fn a_fixs_design_is_not_charged_to_the_review_it_came_from() {
        let mut item = at_qc(1, Risk::Low, 0);
        item.line = Pipeline::pr_review();
        item.stage = 1;
        item.note_usage("m", 100, 10);
        item.line = Pipeline::feature();
        item.note_usage("m", 7, 1);
        item.note_usage("m", 7, 1);
        let spent: Vec<_> = item
            .spend
            .iter()
            .map(|e| (e.kind, e.cost.tokens_in, e.cost.requests))
            .collect();
        assert_eq!(
            spent,
            [(StageKind::Review, 100, 1), (StageKind::Spec, 14, 2)]
        );
    }

    #[test]
    fn an_item_is_attached_to_a_pull_request_only_through_one() {
        let ext = |key: &str, number| crate::intake::External {
            key: key.into(),
            number,
            url: String::new(),
        };
        let mut item = at_qc(1, Risk::Low, 0);
        assert_eq!(item.pull_request_number(), None);
        item.external = Some(ext("issue:o/r#12", 12));
        assert_eq!(item.pull_request_number(), None, "an issue is not a PR");
        item.external = Some(ext("pr:o/r#40", 40));
        assert_eq!(item.pull_request_number(), Some(40));
        item.fixes = Some(ext("pr:o/r#41", 41));
        assert_eq!(item.pull_request_number(), Some(41));
    }

    #[test]
    fn feedback_on_my_own_pull_request_is_found_by_its_pull_request() {
        let mut item = at_qc(1, Risk::Low, 0);
        item.fixes = Some(crate::intake::External {
            key: "pr:o/r#41".into(),
            number: 41,
            url: String::new(),
        });
        assert_eq!(item.intake_key(), None, "a fix is not taken in from it");
        item.feedback = Some(crate::Feedback::default());
        assert_eq!(item.intake_key().map(|e| e.number), Some(41));
        let project = item.project.clone();
        let items = [item];
        assert!(
            crate::sync::Local::of(&items, &project, "pr:o/r#41").is_none(),
            "it is not a review, so a poll never marks or closes it as one"
        );
        assert_eq!(crate::intake::open_external(&[], &items, &project), 1);
    }

    #[test]
    fn a_waiting_item_records_which_queue_it_is_in() {
        let mut item = at_qc(1, Risk::Low, 0);
        let at = |item: &mut WorkItem, kind: StageKind| {
            item.stage = item
                .line
                .stages
                .iter()
                .position(|s| s.kind == kind)
                .unwrap();
        };
        item.state = ItemState::Queued;
        at(&mut item, StageKind::Build);
        assert_eq!(item.waiting_for(), Some(SlotKind::Agent));
        at(&mut item, StageKind::Ship);
        assert_eq!(item.waiting_for(), Some(SlotKind::General));
        at(&mut item, StageKind::Qc);
        assert_eq!(item.waiting_for(), None, "a gate takes no slot");
        // Running, the effect it carries decides: a repro check is general.
        item.state = ItemState::Running;
        item.pending_effect = Some(Effect::ConfirmRed {
            stage: 0,
            attempt: 1,
        });
        assert_eq!(item.waiting_for(), Some(SlotKind::General));
    }

    #[test]
    fn only_agent_runs_take_an_agent_slot() {
        assert_eq!(
            Effect::StartRun {
                stage: 0,
                attempt: 1
            }
            .slot_kind(),
            SlotKind::Agent
        );
        for e in [
            Effect::Ship {
                stage: 0,
                attempt: 1,
            },
            Effect::ConfirmRed {
                stage: 0,
                attempt: 1,
            },
        ] {
            assert_eq!(e.slot_kind(), SlotKind::General);
        }
        assert_eq!(SlotKind::of_stage(StageKind::Build), SlotKind::Agent);
        assert_eq!(SlotKind::of_stage(StageKind::Ship), SlotKind::General);
    }

    fn at_qc(n: u64, risk: Risk, made: i64) -> WorkItem {
        let mut item = WorkItem::new(
            WorkItemId::numbered(n),
            CityId::new("web"),
            "A change",
            Pipeline::feature(),
            Some(Timestamp(made)),
        );
        item.stage = item
            .line
            .stages
            .iter()
            .position(|s| s.kind == StageKind::Qc)
            .unwrap();
        item.state = ItemState::Waiting(Gate::new("x"));
        item.risk = risk;
        item.checks = vec![CheckResult {
            name: "tests".into(),
            cmd: "true".into(),
            outcome: CheckOutcome::Passed,
            log: None,
            millis: 1,
        }];
        item
    }

    #[test]
    fn qc_reads_highest_risk_first_then_oldest() {
        let mut items = [
            at_qc(1, Risk::Low, 10),
            at_qc(2, Risk::High, 30),
            at_qc(3, Risk::Medium, 20),
            at_qc(4, Risk::High, 5),
        ];
        items.sort_by(qc_order);
        let order: Vec<u64> = items.iter().map(WorkItem::number).collect();
        assert_eq!(order, vec![4, 2, 3, 1]);
    }

    #[test]
    fn only_low_risk_all_green_items_batch_accept() {
        assert!(at_qc(1, Risk::Low, 1).batch_acceptable());
        assert!(!at_qc(1, Risk::Medium, 1).batch_acceptable());

        let mut doubted = at_qc(1, Risk::Low, 1);
        doubted.doubts.push("tests were skipped".into());
        assert!(!doubted.batch_acceptable());

        // No station runs checks now, so an item with none recorded batches.
        let mut unchecked = at_qc(1, Risk::Low, 1);
        unchecked.checks.clear();
        assert!(unchecked.batch_acceptable());

        let mut skipped = at_qc(1, Risk::Low, 1);
        skipped.checks[0].outcome = CheckOutcome::Skipped;
        assert!(!skipped.batch_acceptable());
    }

    #[test]
    fn ids_number_and_are_recognised() {
        let id = WorkItemId::numbered(12);
        assert_eq!(id.as_str(), "WO-12");
        assert_eq!(id.number(), Some(12));
        assert!(WorkItemId::looks_like("WO-12"));
        assert!(!WorkItemId::looks_like("WO-"));
        assert!(!WorkItemId::looks_like("plan-3"));
    }

    #[test]
    fn an_item_survives_a_round_trip() {
        let mut item = WorkItem::new(
            WorkItemId::numbered(1),
            CityId::new("web"),
            "The date picker shows the wrong month",
            Pipeline::bug_fix(),
            Some(Timestamp(5)),
        );
        item.state = ItemState::Waiting(Gate::new("This line reviews every item."));
        item.pending_effect = Some(Effect::Ship {
            stage: 4,
            attempt: 1,
        });
        item.report = Some(StageReport {
            stage: 1,
            attempt: 2,
            status: ReportStatus::Done,
            summary: "Fixed the off-by-one".into(),
            evidence: vec!["test output".into()],
            repro: None,
            drop_repro: None,
            fixes: vec![],
            issue: None,
            finding: None,
            feedback: Vec::new(),
            screenshots: Vec::new(),
            station: None,
        });
        item.checks.push(CheckResult {
            name: "tests".into(),
            cmd: "cargo test".into(),
            outcome: CheckOutcome::Passed,
            log: Some("check-1.log".into()),
            millis: 10,
        });
        let json = serde_json::to_string(&item).unwrap();
        let back: WorkItem = serde_json::from_str(&json).unwrap();
        assert_eq!(back, item);
        assert_eq!(back.trail[0].kind, TrailKind::Created);
        assert_eq!(back.delivered(), Some("Fixed the off-by-one"));
    }
}

/// How many past commands an item keeps.
pub const COMMAND_HISTORY: usize = 30;

/// One command a station ran for an item: a check, a repro, a git step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandRun {
    /// What it was for: "repro", "ship: landing".
    pub label: String,
    pub cmd: String,
    /// Milliseconds since the epoch.
    pub started: i64,
    #[serde(default)]
    pub finished: Option<i64>,
    #[serde(default)]
    pub exit: Option<i32>,
}

impl CommandRun {
    pub fn new(label: impl Into<String>, cmd: impl Into<String>, started: i64) -> Self {
        Self {
            label: label.into(),
            cmd: cmd.into(),
            started,
            finished: None,
            exit: None,
        }
    }

    /// How long it ran, or has been running as of `now`.
    pub fn elapsed_ms(&self, now: i64) -> i64 {
        (self.finished.unwrap_or(now) - self.started).max(0)
    }
}

#[cfg(test)]
mod command_tests {
    use super::*;

    #[test]
    fn an_issue_recommendation_reads_either_spelling_and_writes_lowercase() {
        for (text, want) in [
            ("\"fix\"", IssueRecommendation::Fix),
            ("\"Fix\"", IssueRecommendation::Fix),
            ("\"comment\"", IssueRecommendation::Comment),
            ("\"Comment\"", IssueRecommendation::Comment),
        ] {
            let got: IssueRecommendation = serde_json::from_str(text).unwrap();
            assert_eq!(got, want);
        }
        assert_eq!(
            serde_json::to_string(&IssueRecommendation::Comment).unwrap(),
            "\"comment\""
        );
    }

    fn item() -> WorkItem {
        let mut v = serde_json::to_value(WorkItem::new(
            WorkItemId::numbered(1),
            CityId::new("web"),
            "A change",
            Pipeline::feature(),
            None,
        ))
        .unwrap();
        let o = v.as_object_mut().unwrap();
        o.remove("running");
        o.remove("commands");
        o.remove("waiting_since");
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn an_item_written_before_commands_were_recorded_still_loads() {
        let i = item();
        assert!(i.running.is_none() && i.commands.is_empty() && i.waiting_since.is_none());
    }

    #[test]
    fn a_finished_command_moves_to_the_history_with_its_exit() {
        let mut i = item();
        i.command_started(CommandRun::new("verify: tests", "cargo test", 1_000));
        assert_eq!(i.running.as_ref().unwrap().elapsed_ms(4_000), 3_000);
        i.command_finished(2_500, Some(1));
        assert!(i.running.is_none());
        assert_eq!(i.commands.len(), 1);
        assert_eq!(i.commands[0].exit, Some(1));
        assert_eq!(i.commands[0].elapsed_ms(99_999), 1_500);
    }

    #[test]
    fn the_history_keeps_only_the_newest() {
        let mut i = item();
        for n in 0..(COMMAND_HISTORY as i64 + 5) {
            i.command_started(CommandRun::new("x", format!("c{n}"), n));
            i.command_finished(n + 1, Some(0));
        }
        assert_eq!(i.commands.len(), COMMAND_HISTORY);
        assert_eq!(
            i.commands.last().unwrap().cmd,
            format!("c{}", COMMAND_HISTORY + 4)
        );
        assert_eq!(i.commands[0].cmd, "c5");
    }
}
