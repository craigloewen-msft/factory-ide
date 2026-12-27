//! Stops: why an item stopped, and what can be done about it (SPEC §7).
//!
//! Every stop carries a [`StopKind`], and every kind has its own short list of
//! [`Remedy`]s. The list is computed here, from the item alone, so the screen
//! that offers a remedy and the state machine that applies one agree on what
//! is allowed: [`crate::flow::advance`] refuses a remedy that [`remedies`] does
//! not offer.

use crate::pipeline::Executor;
use crate::work::{ItemState, TrailKind, WorkItem};
use crate::{Isolation, Timestamp};
use serde::{Deserialize, Serialize};

/// Why a run went silent, when its turn ended with nothing wrong to show.
pub const ENDED_WITHOUT_REPORTING: &str = "the turn ended without calling report_stage";
/// Why an item stopped when the engine's own task for it crashed.
pub const INTERNAL_ERROR: &str = "The factory hit an internal error carrying this out.";

/// What pulled the cord.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum StopKind {
    /// An agent reported `blocked`: it needs a decision only the user can make.
    Question,
    /// An agent stage ended again and again without reporting.
    NoReport,
    /// Review or Ship's merge sent the work back as often as the line
    /// allows, and it still is not right.
    RepairLoopExhausted,
    /// Shipping found something an agent cannot clear.
    ShipRefused,
    /// A guard found tests deleted, skipped or weakened.
    TestWeakened,
    /// Reproduce did not leave a command that fails before the fix.
    NoRepro,
    /// Waited too long for a resource another holder kept: a port, mostly.
    ResourceCollision,
    /// Ran past the line's time or cost budget.
    BudgetExceeded,
    /// The agent repeated the same call over and over.
    LoopDetected,
    /// Work it was waiting for was scrapped or declined.
    DependencyLost,
    /// It must be sealed, and its project is a Windows one, where nothing can be.
    CannotSeal,
    /// The user pulled the cord.
    #[default]
    Pulled,
    /// The factory could not carry out a step: a workspace that would not
    /// open, an internal error.
    Fault,
}

impl StopKind {
    pub const ALL: [StopKind; 13] = [
        StopKind::Question,
        StopKind::RepairLoopExhausted,
        StopKind::TestWeakened,
        StopKind::NoRepro,
        StopKind::ResourceCollision,
        StopKind::BudgetExceeded,
        StopKind::LoopDetected,
        StopKind::DependencyLost,
        StopKind::CannotSeal,
        StopKind::NoReport,
        StopKind::ShipRefused,
        StopKind::Pulled,
        StopKind::Fault,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            StopKind::Question => "Question",
            StopKind::NoReport => "No report",
            StopKind::RepairLoopExhausted => "Repair loops spent",
            StopKind::ShipRefused => "Ship refused",
            StopKind::TestWeakened => "Tests weakened",
            StopKind::NoRepro => "No failing repro",
            StopKind::ResourceCollision => "Resource collision",
            StopKind::BudgetExceeded => "Over budget",
            StopKind::LoopDetected => "Going in circles",
            StopKind::DependencyLost => "Dependency lost",
            StopKind::CannotSeal => "Cannot be isolated",
            StopKind::Pulled => "Stopped by you",
            StopKind::Fault => "Factory fault",
        }
    }

    /// A lowercase key for CSS and filters.
    pub fn key(&self) -> &'static str {
        match self {
            StopKind::Question => "question",
            StopKind::NoReport => "no-report",
            StopKind::RepairLoopExhausted => "repair-loops",
            StopKind::ShipRefused => "ship-refused",
            StopKind::TestWeakened => "tests-weakened",
            StopKind::NoRepro => "no-repro",
            StopKind::ResourceCollision => "collision",
            StopKind::BudgetExceeded => "budget",
            StopKind::LoopDetected => "loop",
            StopKind::DependencyLost => "dependency",
            StopKind::CannotSeal => "cannot-isolate",
            StopKind::Pulled => "pulled",
            StopKind::Fault => "fault",
        }
    }

    /// Who or what raises it.
    pub fn raised_by(&self) -> &'static str {
        match self {
            StopKind::Question => "an agent",
            StopKind::NoReport | StopKind::LoopDetected => "the watchdog",
            StopKind::RepairLoopExhausted => "a check",
            StopKind::ShipRefused => "the ship station",
            StopKind::TestWeakened => "a guard",
            StopKind::NoRepro => "the repro check",
            StopKind::ResourceCollision | StopKind::CannotSeal => "the plant",
            StopKind::BudgetExceeded => "a budget",
            StopKind::DependencyLost => "the work it waited for",
            StopKind::Pulled => "you",
            StopKind::Fault => "the factory",
        }
    }

    /// When it is raised, in one sentence.
    pub fn when(&self) -> &'static str {
        match self {
            StopKind::Question => "An agent cannot finish without a decision.",
            StopKind::NoReport => "A stage ended three times without reporting.",
            StopKind::RepairLoopExhausted => {
                "Shipping still fails after every repair loop the line allows."
            }
            StopKind::ShipRefused => "Landing failed for a reason an agent cannot fix.",
            StopKind::TestWeakened => "The change deletes, skips or weakens tests.",
            StopKind::NoRepro => "Reproduce left no command that fails before the fix.",
            StopKind::ResourceCollision => "A port or other resource stayed held too long.",
            StopKind::BudgetExceeded => "An order ran past its line's time or cost budget.",
            StopKind::LoopDetected => "An agent made the same call over and over.",
            StopKind::DependencyLost => "Work it was waiting for was scrapped or declined.",
            StopKind::CannotSeal => {
                "An order needs a machine of its own, and Windows projects have none."
            }
            StopKind::Pulled => "You stopped it.",
            StopKind::Fault => "The factory could not carry out a step.",
        }
    }

    /// Whether a stop of this kind is investigated by an order of its own.
    /// Not when the stop is a decision already: a guard's finding the user
    /// judges, a limit he set, work he dropped that this waited for, a wall his
    /// project cannot have, or his own cord.
    pub fn is_investigated(&self) -> bool {
        match self {
            StopKind::Question
            | StopKind::ShipRefused
            | StopKind::RepairLoopExhausted
            | StopKind::NoRepro
            | StopKind::NoReport
            | StopKind::LoopDetected
            | StopKind::ResourceCollision
            | StopKind::Fault => true,
            StopKind::TestWeakened
            | StopKind::BudgetExceeded
            | StopKind::DependencyLost
            | StopKind::CannotSeal
            | StopKind::Pulled => false,
        }
    }

    /// Whether auto run starts the stage again after a stop of this kind: the
    /// agent got stuck, and a fresh attempt may not. Every other kind says
    /// something the same attempt would only run into again.
    pub fn is_restarted_by_auto_run(&self) -> bool {
        matches!(self, StopKind::NoReport | StopKind::LoopDetected)
    }

    /// Whether the cause is likelier in the factory than in the project the
    /// item works on, so its investigation belongs on the factory's own.
    pub fn is_about_the_factory(&self) -> bool {
        matches!(
            self,
            StopKind::NoReport
                | StopKind::LoopDetected
                | StopKind::ResourceCollision
                | StopKind::Fault
        )
    }

    /// Whether `why`, the reason a stop of this kind gave, says what went
    /// wrong, so two stops in the same words have the same cause. Some reasons
    /// are a fixed sentence that says only how the item stopped.
    pub fn names_a_cause(&self, why: &str) -> bool {
        match self {
            StopKind::LoopDetected | StopKind::NoRepro => false,
            StopKind::NoReport => !why.ends_with(ENDED_WITHOUT_REPORTING),
            StopKind::Fault => why != INTERNAL_ERROR,
            _ => true,
        }
    }

    /// The waiver an "allow once" remedy records, for the kinds that have one.
    pub fn waiver(&self) -> Option<&'static str> {
        match self {
            StopKind::TestWeakened => Some(WAIVE_TESTS),
            StopKind::NoRepro => Some(WAIVE_REPRO),
            StopKind::BudgetExceeded => Some(WAIVE_BUDGET),
            StopKind::CannotSeal => Some(WAIVE_SEAL),
            _ => None,
        }
    }
}

/// Waived: the guard that stops an item for weakened tests.
pub const WAIVE_TESTS: &str = "tests-weakened";
/// Waived: the rule that Reproduce must leave a failing command.
pub const WAIVE_REPRO: &str = "repro";
/// Waived: the line's budget, for this item.
pub const WAIVE_BUDGET: &str = "budget";
/// Waived: that this item is sealed, on a Windows project, which cannot do it.
pub const WAIVE_SEAL: &str = "seal";

/// One way out of a stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RemedyKind {
    /// Start the stage it stopped in again, as it was.
    Retry,
    /// Start the stage again with the user's words as its note.
    Answer,
    /// Send it back to its build stage with a note, with fresh repair loops.
    SendBack,
    /// Let it past the rule that stopped it, this once, with a reason
    /// where the remedy asks for one.
    AllowOnce,
    /// Give it a network of its own, so it needs no shared port.
    OwnNetwork,
    /// Make the change to the repro that the agent asked for, and start the
    /// stage again.
    ChangeRepro,
    Scrap,
}

/// A remedy as the user applies it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remedy {
    pub kind: RemedyKind,
    /// The answer, note or reason, for the kinds that ask for one.
    #[serde(default)]
    pub text: String,
}

impl Remedy {
    pub fn new(kind: RemedyKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
        }
    }
}

/// A remedy as the andon offers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemedyOption {
    pub kind: RemedyKind,
    pub label: String,
    /// What it will do, in a sentence.
    pub detail: String,
    /// The prompt for the words it needs, if it needs any.
    pub asks: Option<String>,
}

fn option(kind: RemedyKind, label: &str, detail: &str, asks: Option<&str>) -> RemedyOption {
    RemedyOption {
        kind,
        label: label.into(),
        detail: detail.into(),
        asks: asks.map(str::to_string),
    }
}

/// What scrapping an item does, wherever it is offered.
pub(crate) const SCRAP_DETAIL: &str = "Throws the order away; its work is kept as a patch.";

/// The remedies for a stopped item, the likeliest first. Empty for an item
/// that is not stopped.
pub fn remedies(item: &WorkItem) -> Vec<RemedyOption> {
    let ItemState::Stopped { kind, .. } = &item.state else {
        return Vec::new();
    };
    let stage = item.stage_label();
    let retry = |label: &str| {
        option(
            RemedyKind::Retry,
            label,
            &format!("Starts {stage} again, as it was."),
            None,
        )
    };
    let answer = |label: &str, asks: &str| {
        option(
            RemedyKind::Answer,
            label,
            &format!("Starts {stage} again with your words as its note."),
            Some(asks),
        )
    };
    let send_back = |label: &str| {
        item.line.build_stage_before(item.stage).map(|b| {
            option(
                RemedyKind::SendBack,
                label,
                &format!(
                    "Back to {} with your note, and the line's repair loops counted afresh.",
                    item.line.stages[b].kind
                ),
                Some("What must change?"),
            )
        })
    };
    let allow = |label: &str, detail: &str| {
        option(
            RemedyKind::AllowOnce,
            label,
            detail,
            Some("Why is this all right? (kept in the record)"),
        )
    };

    let mut out: Vec<RemedyOption> = match kind {
        StopKind::Question => vec![
            item.repro_change_asked().map(|change| {
                let (label, does) = match change.command() {
                    Some(cmd) => (
                        "Replace the check and start again",
                        format!("The order must pass `{cmd}` instead"),
                    ),
                    None => (
                        "Drop the check and start again",
                        "The order no longer has to pass it".to_string(),
                    ),
                };
                option(
                    RemedyKind::ChangeRepro,
                    label,
                    &format!("{does}. Starts {stage} again."),
                    None,
                )
            }),
            Some(answer("Answer it", "Your answer")),
            Some(retry("Ask it to try again")),
        ]
        .into_iter()
        .flatten()
        .collect(),
        StopKind::NoReport | StopKind::LoopDetected => vec![
            Some(answer(
                "Nudge it with a note",
                "What should it do differently?",
            )),
            Some(retry("Start the stage again")),
        ]
        .into_iter()
        .flatten()
        .collect(),
        StopKind::RepairLoopExhausted => vec![
            send_back("Send back with a note"),
            Some(retry(&format!("Run {stage} again (flaky?)"))),
        ]
        .into_iter()
        .flatten()
        .collect(),
        StopKind::ShipRefused => vec![
            Some(retry("Try shipping again")),
            send_back("Send back to Build"),
        ]
        .into_iter()
        .flatten()
        .collect(),
        StopKind::TestWeakened => vec![
            send_back("Reject the change"),
            Some(allow(
                "Allow it, with a justification",
                "Runs the checks again with this guard waived for this order. Its risk stays \
                 HIGH, so QC still sees it.",
            )),
        ]
        .into_iter()
        .flatten()
        .collect(),
        StopKind::NoRepro => vec![
            answer("Try again with a hint", "How can the problem be shown?"),
            allow(
                "Continue without a repro",
                "Goes on to the build unproven. QC will see that no repro was kept.",
            ),
        ],
        StopKind::ResourceCollision => {
            let mut v = Vec::new();
            if item.effective_isolation() == Isolation::Shared && !item.project.is_windows() {
                v.push(option(
                    RemedyKind::OwnNetwork,
                    "Give it a network of its own",
                    "Runs it in its own network namespace, where its ports are its own, and \
                     starts the stage again.",
                    None,
                ));
            }
            v.push(retry("Queue behind the holder again"));
            v
        }
        StopKind::BudgetExceeded => vec![allow(
            "Raise the budget for this order",
            "Lets this order run on past its line's budget.",
        )],
        StopKind::Pulled => vec![
            Some(retry("Resume")),
            Some(answer("Resume with a note", "What should it know?")),
        ]
        .into_iter()
        .flatten()
        .collect(),
        StopKind::DependencyLost => vec![option(
            RemedyKind::Retry,
            "Continue without it",
            &format!("Starts {stage} without waiting for it."),
            None,
        )],
        StopKind::CannotSeal => vec![option(
            RemedyKind::AllowOnce,
            "Continue on this machine",
            &format!(
                "Starts {stage} again without a machine of its own. This order will not ask \
                 again. If it stops while its project is on auto run, the investigation and \
                 its fix run on this machine too, without asking."
            ),
            None,
        )],
        StopKind::Fault => vec![retry("Try again")],
    };
    // A ship stop is not an agent's to answer.
    if item.stage_kind().map(|k| k.executor()) == Some(Executor::Ship) {
        out.retain(|o| o.kind != RemedyKind::Answer);
    }
    out.push(option(
        RemedyKind::Scrap,
        "Scrap",
        SCRAP_DETAIL,
        Some("Why scrap it? (kept in the record)"),
    ));
    out
}

/// How long after each stop in a row auto run starts the stage again, in
/// minutes. The waits grow to give an outage time to pass; once they are
/// spent, the item waits for the user.
pub const RESTART_AFTER_MINUTES: [i64; 3] = [1, 5, 15];

/// When auto run starts `item`'s stage again, if it does. Whether the project
/// is still on auto run is for the caller to ask.
pub fn restart_due(item: &WorkItem) -> Option<Timestamp> {
    let stuck = item.auto_run
        && item
            .stop_kind()
            .is_some_and(|k| k.is_restarted_by_auto_run())
        && item.stage_kind().map(|k| k.executor()) == Some(Executor::Agent);
    let wait = RESTART_AFTER_MINUTES.get(item.restarts as usize)?;
    let stopped = item
        .trail
        .iter()
        .rfind(|t| t.kind == TrailKind::Stopped)?
        .at?;
    stuck.then_some(Timestamp(stopped.0 + wait * 60_000))
}

/// When the trouble `item` is stopped by began: its last stop, or, when auto run
/// has started the stage again since, the first of that row. Those tries are the
/// same trouble still, so what looks into the first stop answers the last.
pub fn stuck_since(item: &WorkItem) -> Option<Timestamp> {
    item.trail
        .iter()
        .rev()
        .filter(|t| t.kind == TrailKind::Stopped)
        .nth(item.restarts as usize)?
        .at
}

/// What an agent is told when auto run starts its stage again after a loop.
pub const WENT_IN_CIRCLES: &str = "The last attempt at this stage was going in circles.";

/// What to tell the agent about the attempt auto run is starting again.
pub fn restart_brief(item: &WorkItem) -> Option<String> {
    if item.restarts == 0 {
        return None;
    }
    let last = item
        .trail
        .iter()
        .rfind(|t| t.kind == TrailKind::Stopped)
        .filter(|t| t.stop == Some(StopKind::LoopDetected))?;
    Some(format!(
        "{WENT_IN_CIRCLES} {} Look at what that call returned, and try another way \
         instead of making it again.",
        last.note
    ))
}

/// Whether an agent's recent calls are going in circles: the same call, with
/// the same arguments, [`SAME_CALLS`] times in a row at the end.
pub fn going_in_circles<'a>(
    calls: impl DoubleEndedIterator<Item = (&'a str, &'a serde_json::Value)>,
) -> bool {
    let mut tail = calls.rev();
    let Some(last) = tail.next() else {
        return false;
    };
    1 + tail.take_while(|c| *c == last).count() >= SAME_CALLS
}

/// How many identical calls in a row count as a loop.
pub const SAME_CALLS: usize = 5;

/// When the factory last started working on `item` unattended: the last time
/// the user acted on it, or when it was ordered.
pub fn busy_since(item: &WorkItem) -> Option<Timestamp> {
    item.trail
        .iter()
        .rev()
        .find(|t| {
            matches!(
                t.kind,
                TrailKind::Verdict | TrailKind::Remedied | TrailKind::Resumed
            )
        })
        .and_then(|t| t.at)
        .or(item.created_at)
}

/// How long `item` was held behind other work, or stopped until auto run
/// started it again, between `since` and `now`.
fn blocked_ms(item: &WorkItem, since: Timestamp, now: Timestamp) -> i64 {
    let mut total = 0;
    let mut from: Option<i64> = None;
    for entry in &item.trail {
        let Some(at) = entry.at else { continue };
        match entry.kind {
            TrailKind::Blocked | TrailKind::Stopped => from = from.or(Some(at.0)),
            TrailKind::Note => {}
            _ => {
                if let Some(start) = from.take() {
                    total += (at.0 - start.max(since.0)).max(0);
                }
            }
        }
    }
    total + from.map_or(0, |start| (now.0 - start.max(since.0)).max(0))
}

/// Why `item` is over its line's time budget at `now`, if it is. Only work
/// the factory is doing counts: an item waiting on the user is not over
/// budget for it.
pub fn over_budget(item: &WorkItem, now: Timestamp) -> Option<String> {
    let minutes = item.line.budget.wall_minutes?;
    if !matches!(item.state, ItemState::Queued | ItemState::Running)
        || item.is_blocked()
        || item.waives(WAIVE_BUDGET)
    {
        return None;
    }
    let since = busy_since(item)?;
    let spent = (now.0 - since.0 - blocked_ms(item, since, now)) / 60_000;
    (spent >= i64::from(minutes)).then(|| {
        format!(
            "{} has been in the works for {spent} minutes without a person, and the {} line \
             allows {minutes}.",
            item.id, item.line.name
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{Pipeline, StageKind};
    use crate::{CityId, WorkItemId};

    fn stopped(kind: StopKind, at: StageKind) -> WorkItem {
        let line = Pipeline::bug_fix();
        let mut item = WorkItem::new(
            WorkItemId::new("WO-1"),
            CityId::new("p"),
            "fix it",
            line.clone(),
            None,
        );
        item.stage = line.stages.iter().position(|s| s.kind == at).unwrap();
        item.state = ItemState::Stopped {
            why: "because".into(),
            kind,
        };
        item
    }

    #[test]
    fn a_stop_that_is_already_a_decision_is_not_investigated() {
        let left_alone: Vec<_> = StopKind::ALL
            .into_iter()
            .filter(|k| !k.is_investigated())
            .collect();
        assert_eq!(
            left_alone,
            [
                StopKind::TestWeakened,
                StopKind::BudgetExceeded,
                StopKind::DependencyLost,
                StopKind::CannotSeal,
                StopKind::Pulled
            ]
        );
        assert!(StopKind::ALL
            .iter()
            .all(|k| k.is_investigated() || !k.is_about_the_factory()));
    }

    #[test]
    fn a_fixed_sentence_names_no_cause() {
        let silent = format!("Build ended 3 times. Last time: {ENDED_WITHOUT_REPORTING}");
        assert!(!StopKind::NoReport.names_a_cause(&silent));
        assert!(StopKind::NoReport.names_a_cause("Last time: the gateway gave no answer."));
        assert!(!StopKind::Fault.names_a_cause(INTERNAL_ERROR));
        assert!(StopKind::Fault.names_a_cause("No workspace"));
        assert!(!StopKind::LoopDetected.names_a_cause("The same `bash` call 5 times."));
        assert!(StopKind::ShipRefused.names_a_cause("GitHub is down"));
    }

    fn kinds(item: &WorkItem) -> Vec<RemedyKind> {
        remedies(item).iter().map(|o| o.kind).collect()
    }

    #[test]
    fn every_stop_can_be_scrapped() {
        for kind in StopKind::ALL {
            let item = stopped(kind, StageKind::Build);
            let options = remedies(&item);
            assert_eq!(options.last().unwrap().kind, RemedyKind::Scrap, "{kind:?}");
        }
    }

    #[test]
    fn remedies_fit_the_kind() {
        use RemedyKind::*;
        let q = stopped(StopKind::Question, StageKind::Reproduce);
        assert_eq!(kinds(&q), vec![Answer, Retry, Scrap]);
        let tw = stopped(StopKind::TestWeakened, StageKind::Build);
        assert_eq!(kinds(&tw), vec![SendBack, AllowOnce, Scrap]);
        let mut rc = stopped(StopKind::ResourceCollision, StageKind::Build);
        rc.line.isolation = Isolation::Shared;
        assert_eq!(kinds(&rc), vec![OwnNetwork, Retry, Scrap]);
        let mut isolated = rc.clone();
        isolated.isolation = Some(Isolation::Isolated);
        assert_eq!(kinds(&isolated), vec![Retry, Scrap]);
        let unsealed = stopped(StopKind::CannotSeal, StageKind::Build);
        assert_eq!(kinds(&unsealed), vec![AllowOnce, Scrap]);
        assert_eq!(remedies(&unsealed)[0].asks, None, "one press is enough");
        let ship = stopped(StopKind::Pulled, StageKind::Ship);
        assert_eq!(kinds(&ship), vec![Retry, Scrap], "a ship is not an agent's");
    }

    #[test]
    fn nothing_to_send_back_to_before_the_build() {
        let item = stopped(StopKind::RepairLoopExhausted, StageKind::Reproduce);
        assert!(!kinds(&item).contains(&RemedyKind::SendBack));
    }

    #[test]
    fn a_running_item_has_no_remedies() {
        let mut item = stopped(StopKind::Pulled, StageKind::Build);
        item.state = ItemState::Running;
        assert!(remedies(&item).is_empty());
    }

    #[test]
    fn auto_run_restarts_only_a_stuck_agent_and_waits_longer_each_time() {
        let stuck = |kind| {
            let mut item = stopped(kind, StageKind::Build);
            item.auto_run = true;
            item.log(Some(Timestamp(0)), TrailKind::Stopped, "because");
            item
        };
        let restarted: Vec<_> = StopKind::ALL
            .into_iter()
            .filter(|k| restart_due(&stuck(*k)).is_some())
            .collect();
        assert_eq!(restarted, [StopKind::LoopDetected, StopKind::NoReport]);

        let mut item = stuck(StopKind::NoReport);
        let mut waits = Vec::new();
        while let Some(due) = restart_due(&item) {
            waits.push(due.0 / 60_000);
            item.restarts += 1;
        }
        assert_eq!(waits, [1, 5, 15], "then it waits for the user");

        item.restarts = 0;
        item.auto_run = false;
        assert_eq!(restart_due(&item), None, "made before auto run");
        item.auto_run = true;
        item.stage = item.line.stages.len() - 1;
        assert_eq!(restart_due(&item), None, "no agent works there");
    }

    #[test]
    fn five_identical_calls_in_a_row_are_a_loop() {
        let a = serde_json::json!({"cmd": "ls"});
        let b = serde_json::json!({"cmd": "pwd"});
        let calls = |n: usize| {
            let mut v = vec![("bash", &b)];
            v.extend(std::iter::repeat_n(("bash", &a), n));
            v
        };
        assert!(!going_in_circles(calls(4).into_iter()));
        assert!(going_in_circles(calls(5).into_iter()));
        assert!(!going_in_circles(std::iter::empty()));
        let mut broken = calls(5);
        broken.push(("bash", &b));
        assert!(!going_in_circles(broken.into_iter()));
    }

    #[test]
    fn the_budget_counts_unattended_time_only() {
        let mut line = Pipeline::bug_fix();
        line.budget.wall_minutes = Some(30);
        let mut item = WorkItem::new(
            WorkItemId::new("WO-9"),
            CityId::new("p"),
            "fix it",
            line,
            Some(Timestamp(0)),
        );
        item.state = ItemState::Running;
        let minute = 60_000;
        assert!(over_budget(&item, Timestamp(29 * minute)).is_none());
        assert!(over_budget(&item, Timestamp(30 * minute)).is_some());

        // The user acting on it starts the clock again.
        item.log(
            Some(Timestamp(20 * minute)),
            TrailKind::Verdict,
            "Accepted.",
        );
        assert!(over_budget(&item, Timestamp(40 * minute)).is_none());

        // Nor is a stop auto run waited out, though it is not the user acting.
        let mut waited = item.clone();
        for (at, kind) in [(25, TrailKind::Stopped), (40, TrailKind::Restarted)] {
            waited.log(Some(Timestamp(at * minute)), kind, "");
        }
        assert!(over_budget(&waited, Timestamp(64 * minute)).is_none());
        assert!(over_budget(&waited, Timestamp(65 * minute)).is_some());

        // Waiting on a person is not the factory's time.
        item.state = ItemState::Waiting(crate::work::Gate::new("QC"));
        assert!(over_budget(&item, Timestamp(90 * minute)).is_none());

        // Nor is time spent behind other work.
        item.state = ItemState::Queued;
        item.depends_on = vec![crate::Dependency::on("WO-2")];
        assert!(over_budget(&item, Timestamp(90 * minute)).is_none());
        item.log(Some(Timestamp(10 * minute)), TrailKind::Blocked, "b");
        item.log(Some(Timestamp(80 * minute)), TrailKind::Unblocked, "u");
        item.depends_on[0].ended = Some(crate::DependencyEnd::Skipped);
        assert!(over_budget(&item, Timestamp(90 * minute)).is_none());
        assert!(over_budget(&item, Timestamp(900 * minute)).is_some());

        item.state = ItemState::Queued;
        item.waived.push(WAIVE_BUDGET.into());
        assert!(over_budget(&item, Timestamp(90 * minute)).is_none());
    }
}
