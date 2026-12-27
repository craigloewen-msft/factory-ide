//! What the user can do to a work item from where it stands.
//!
//! The one list of an item's actions. The screens draw it as a single bar and
//! offer nothing else that decides the item, so a new way to act on one belongs
//! here, not beside the bar. Every list has at most one main action, which
//! comes first, and at most one that ends the item unfinished, which comes last.

use crate::intake::External;
use crate::pipeline::StageKind;
use crate::stop::{self, RemedyKind, SCRAP_DETAIL};
use crate::work::{IssueRecommendation, ItemState, WorkItem};
use crate::Recommendation;
use serde::{Deserialize, Serialize};

/// One thing the user can do to an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ActionKind {
    /// Pull the cord on work that is running or queued.
    Stop,
    Accept,
    /// Send it back with a note.
    Rework,
    /// Post the drafted comment on the issue or advisory instead of building a
    /// fix.
    AnswerIssue,
    /// Post the answers to a pull request's feedback, with nothing to build.
    AnswerFeedback,
    /// Move a pull request's review onto a line that fixes what it found.
    FixFindings,
    /// Post the review's comments on GitHub.
    FileReview,
    OpenOnGithub,
    /// Close it as seen. A new commit or comment brings it back.
    SetAside,
    Scrap,
    /// A way out of a stop.
    Remedy(RemedyKind),
}

/// What an action is to the item, which decides its place and its look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionRole {
    Main,
    Other,
    /// Ends the item without finishing its work.
    Closes,
}

/// An action as the bar offers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    pub kind: ActionKind,
    pub label: String,
    /// What it will do, in a sentence.
    pub detail: String,
    /// The question whose answer it needs, if it needs one.
    pub asks: Option<String>,
    pub role: ActionRole,
    /// Whether it gives an agent a note, and the item has a repro the user may
    /// change along with it.
    pub changes_repro: bool,
}

impl Action {
    /// Whether it opens a panel first, instead of acting on one press.
    pub fn opens_panel(&self) -> bool {
        self.asks.is_some() || matches!(self.kind, ActionKind::AnswerIssue | ActionKind::FileReview)
    }

    /// The words on its button.
    pub fn button(&self) -> String {
        if self.opens_panel() {
            format!("{}\u{2026}", self.label)
        } else {
            self.label.clone()
        }
    }
}

fn action(kind: ActionKind, label: &str, detail: &str) -> Action {
    Action {
        kind,
        label: label.into(),
        detail: detail.into(),
        asks: None,
        role: ActionRole::Other,
        changes_repro: false,
    }
}

fn asking(kind: ActionKind, label: &str, detail: &str, asks: &str) -> Action {
    Action {
        asks: Some(asks.into()),
        ..action(kind, label, detail)
    }
}

fn scrap() -> Action {
    asking(
        ActionKind::Scrap,
        "Scrap",
        SCRAP_DETAIL,
        "Why scrap it? (kept in the record)",
    )
}

/// Everything the user can do to `item` now, the main action first and the one
/// that closes it last. `findings` is what the review its run filed recommends,
/// if it filed one. Empty for finished work.
pub fn actions(item: &WorkItem, findings: Option<Recommendation>) -> Vec<Action> {
    let mut out = match &item.state {
        ItemState::Queued | ItemState::Running => {
            return vec![action(
                ActionKind::Stop,
                "Stop",
                "Stops it where it stands.",
            )]
        }
        ItemState::Shipped { .. } | ItemState::Done { .. } | ItemState::Scrapped { .. } => {
            return Vec::new()
        }
        ItemState::Stopped { .. } => stop::remedies(item)
            .into_iter()
            .map(|r| Action {
                kind: ActionKind::Remedy(r.kind),
                label: r.label,
                detail: r.detail,
                asks: r.asks,
                role: ActionRole::Other,
                changes_repro: false,
            })
            .collect(),
        ItemState::Waiting(gate) if gate.before => vec![
            action(
                ActionKind::Accept,
                "Start the build",
                "Lets the build begin.",
            ),
            asking(
                ActionKind::Rework,
                "Start with a note",
                "Lets the build begin, with your note for the builder.",
                "What should the builder know?",
            ),
            scrap(),
        ],
        ItemState::Waiting(_) if item.is_review_at_gate() => review(item, findings),
        ItemState::Waiting(_) => at_gate(item),
    };
    let last = out.len() - 1;
    out[0].role = ActionRole::Main;
    out[last].role = ActionRole::Closes;
    for a in &mut out {
        a.changes_repro = item.repro.is_some()
            && matches!(
                a.kind,
                ActionKind::Rework
                    | ActionKind::Remedy(RemedyKind::Answer)
                    | ActionKind::Remedy(RemedyKind::SendBack)
            );
    }
    out
}

/// At a gate that judges a proposal or finished work.
fn at_gate(item: &WorkItem) -> Vec<Action> {
    let design = item.line.spec_before_gate(item.stage).is_some();
    let feedback = item
        .feedback
        .as_ref()
        .filter(|_| item.is_feedback_at_gate());
    let mut out = match feedback {
        Some(f) if design && !f.needs_build() => vec![action(
            ActionKind::AnswerFeedback,
            "Post the answers and finish",
            "Posts the ticked answers on the pull request as you. Nothing is built.",
        )],
        Some(_) if design => vec![action(
            ActionKind::Accept,
            "Build the fixes",
            "Builds the changes below. The answers go out when they ship.",
        )],
        Some(_) => vec![action(
            ActionKind::Accept,
            "Ship the fixes and post the answers",
            "Pushes the fixes to the pull request and posts the ticked answers as you.",
        )],
        None if item.awaits_issue_decision() => {
            let noun = item.answerable().map_or("issue", |e| e.kind().noun());
            let fix = action(
                ActionKind::Accept,
                "Approve fix",
                if item.advisory().is_some() {
                    "Builds the fix as proposed and lands it on your local branch. It is not \
                     pushed to GitHub."
                } else {
                    "Builds the fix as proposed and ships it."
                },
            );
            let reply = action(
                ActionKind::AnswerIssue,
                &format!("Reply on the {noun}"),
                &format!("Posts a comment on the {noun} as you and finishes. Nothing is built."),
            );
            let answer = item
                .issue_verdict
                .as_ref()
                .is_some_and(|v| v.recommendation == IssueRecommendation::Comment);
            if answer {
                vec![reply, fix]
            } else {
                vec![fix, reply]
            }
        }
        None if design => vec![action(
            ActionKind::Accept,
            "Approve proposal",
            "Builds it as proposed and ships it.",
        )],
        None => {
            let ships = item.line.stages[item.stage..]
                .iter()
                .any(|s| s.kind == StageKind::Ship);
            vec![if ships {
                let does = if item.advisory().is_some() {
                    "Lands the work on your local branch. It is not pushed to GitHub."
                } else {
                    "Lands the work."
                };
                action(ActionKind::Accept, "Accept and ship", does)
            } else {
                action(ActionKind::Accept, "Accept", "Passes it on down the line.")
            }]
        }
    };
    if design {
        out.push(asking(
            ActionKind::Rework,
            "Request changes",
            "Sends the proposal back to be revised.",
            "What should the proposal change?",
        ));
    } else if let Some(build) = item.line.build_stage_before(item.stage) {
        let label = if feedback.is_some() {
            "Request changes"
        } else {
            "Send back"
        };
        out.push(asking(
            ActionKind::Rework,
            label,
            &format!(
                "Sends it back to {} with your note.",
                item.line.stages[build].kind
            ),
            "What should change?",
        ));
    }
    out.push(if design && item.external.is_some() {
        set_aside()
    } else {
        scrap()
    });
    out
}

/// At the gate of a pull request's review.
fn review(item: &WorkItem, findings: Option<Recommendation>) -> Vec<Action> {
    let merge = action(
        ActionKind::Accept,
        "Approve and merge",
        "Approves the pull request on GitHub and merges it once its checks pass.",
    );
    let fix = action(
        ActionKind::FixFindings,
        "Fix these changes",
        "Moves this order to a line that builds the fix and ships it to the pull request's branch.",
    );
    let file = action(
        ActionKind::FileReview,
        "File comments",
        "Posts the ticked comments on GitHub as one review, and closes this order.",
    );
    let mut out = match findings {
        None => vec![merge],
        Some(Recommendation::Merge) => vec![merge, fix, file],
        Some(Recommendation::Changes) => vec![fix, file, merge],
        Some(Recommendation::Discuss) => vec![file, fix, merge],
    };
    if item.reviewed_pull_request().is_none() {
        out.retain(|a| a.kind != ActionKind::FixFindings);
    }
    if item.external.is_some() {
        out.push(action(
            ActionKind::OpenOnGithub,
            "Open on GitHub",
            "Opens the pull request, to act on it there yourself.",
        ));
        out.push(set_aside());
    } else {
        out.push(scrap());
    }
    out
}

fn set_aside() -> Action {
    action(
        ActionKind::SetAside,
        "Seen \u{2014} no action",
        "Closes it without acting. A new commit or comment brings it back.",
    )
}

/// Whether `item`, taken in from `external`, can be closed as seen now.
pub fn can_set_aside(item: &WorkItem) -> Option<&External> {
    actions(item, None)
        .iter()
        .any(|a| a.kind == ActionKind::SetAside)
        .then_some(item.external.as_ref())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feedback::{CommentPlan, Feedback, FeedbackAction};
    use crate::flow::{advance, Event};
    use crate::pipeline::Pipeline;
    use crate::stop::{Remedy, StopKind};
    use crate::work::{Gate, IssueVerdict, Verdict};
    use crate::{CityId, WorkItemId};

    const REPRO: &str = "cargo test dates";
    const SEEN: &str = "Seen — no action";

    fn at(line: Pipeline, stage: usize, state: ItemState) -> WorkItem {
        let id = WorkItemId::new("WO-1");
        let mut item = WorkItem::new(id, CityId::new("p"), "fix it", line, None);
        item.stage = stage;
        item.state = state;
        item
    }

    fn waiting() -> ItemState {
        ItemState::Waiting(Gate::new("QC"))
    }

    /// At the first QC gate of `line`, or the last.
    fn at_gate(line: Pipeline, last: bool) -> WorkItem {
        let mut gates = (0..line.stages.len()).filter(|i| line.stages[*i].kind == StageKind::Qc);
        let gate = if last {
            gates.next_back()
        } else {
            gates.next()
        };
        let gate = gate.unwrap();
        at(line, gate, waiting())
    }

    fn from(mut item: WorkItem, key: &str) -> WorkItem {
        item.external = Some(External {
            key: key.into(),
            number: 7,
            url: "https://github.com/o/r/7".into(),
        });
        item
    }

    fn review() -> WorkItem {
        from(at_gate(Pipeline::pr_review(), true), "pr:o/r#7")
    }

    fn about_issue(recommendation: IssueRecommendation) -> WorkItem {
        let mut item = from(at_gate(Pipeline::bug_fix(), false), "issue:o/r#7");
        item.issue_verdict = Some(IssueVerdict {
            recommendation,
            reason: "r".into(),
            comment: "c".into(),
            close: false,
        });
        item
    }

    fn feedback(action: FeedbackAction, last: bool) -> WorkItem {
        let mut item = at_gate(Pipeline::pr_feedback(), last);
        let plan: CommentPlan =
            serde_json::from_value(serde_json::json!({"id": "c1", "action": action})).unwrap();
        item.feedback = Some(Feedback {
            plan: vec![plan],
            ..Default::default()
        });
        item
    }

    fn buttons(item: &WorkItem, findings: Option<Recommendation>) -> Vec<String> {
        actions(item, findings).iter().map(Action::button).collect()
    }

    /// The set lists. SPEC §5.4 has the same table.
    #[test]
    fn each_line_offers_its_set_list_wherever_it_waits() {
        for line in [
            Pipeline::bug_fix(),
            Pipeline::feature(),
            Pipeline::investigate(),
        ] {
            assert_eq!(
                buttons(&at_gate(line.clone(), false), None),
                ["Approve proposal", "Request changes…", "Scrap…"]
            );
            // WO-419: finished work about an issue, with a repro.
            let mut done = from(at_gate(line, true), "issue:o/r#7");
            done.repro = Some(REPRO.into());
            assert_eq!(
                buttons(&done, None),
                ["Accept and ship", "Send back…", "Scrap…"]
            );
        }

        let (fix, reply) = ("Approve fix", "Reply on the issue…");
        for (says, [first, second]) in [
            (IssueRecommendation::Fix, [fix, reply]),
            (IssueRecommendation::Comment, [reply, fix]),
        ] {
            assert_eq!(
                buttons(&about_issue(says), None),
                [first, second, "Request changes…", SEEN]
            );
        }

        let (merge, fix) = ("Approve and merge", "Fix these changes");
        let (file, open) = ("File comments…", "Open on GitHub");
        for (found, expected) in [
            (Recommendation::Merge, [merge, fix, file]),
            (Recommendation::Changes, [fix, file, merge]),
            (Recommendation::Discuss, [file, fix, merge]),
        ] {
            let expected = [&expected[..], &[open, SEEN]].concat();
            assert_eq!(buttons(&review(), Some(found)), expected);
        }
        assert_eq!(buttons(&review(), None), [merge, open, SEEN]);

        for (action, last, main) in [
            (FeedbackAction::Reply, false, "Post the answers and finish"),
            (FeedbackAction::Fix, false, "Build the fixes"),
            (
                FeedbackAction::Fix,
                true,
                "Ship the fixes and post the answers",
            ),
        ] {
            assert_eq!(
                buttons(&feedback(action, last), None),
                [main, "Request changes…", "Scrap…"]
            );
        }

        for state in [ItemState::Running, ItemState::Queued] {
            assert_eq!(buttons(&at(Pipeline::bug_fix(), 4, state), None), ["Stop"]);
        }
        let done = ItemState::Done { note: "n".into() };
        assert!(actions(&at(Pipeline::bug_fix(), 6, done), None).is_empty());
    }

    /// A security advisory offers what an issue does, in its own name, and says
    /// that its fix stays off GitHub.
    #[test]
    fn an_advisory_offers_what_an_issue_does() {
        let key = "advisory:o/r#GHSA-9qgv-qcqj-rh6p";
        let design = from(about_issue(IssueRecommendation::Fix), key);
        assert_eq!(
            buttons(&design, None),
            [
                "Approve fix",
                "Reply on the advisory…",
                "Request changes…",
                SEEN
            ]
        );
        assert!(can_set_aside(&design).is_some());
        let done = from(at_gate(Pipeline::bug_fix(), true), key);
        assert_eq!(
            buttons(&done, None),
            ["Accept and ship", "Send back…", "Scrap…"]
        );
        for item in [design, done] {
            assert!(actions(&item, None)[0].detail.contains("not pushed"));
        }
    }

    /// A line of the user's own may have no build stage to send work back to.
    #[test]
    fn send_back_is_offered_only_with_a_build_stage_behind_it() {
        let mut line = Pipeline::feature();
        line.id = "mine".into();
        line.stages
            .retain(|s| !s.kind.builds() && s.kind != StageKind::Spec);
        assert_eq!(
            buttons(&at_gate(line, true), None),
            ["Accept and ship", "Scrap…"]
        );
    }

    /// Every place an item can stand with a decision to make about it, each
    /// with a repro.
    fn everywhere() -> Vec<(WorkItem, Option<Recommendation>)> {
        let mut out = Vec::new();
        for line in Pipeline::built_ins() {
            for stage in 0..line.stages.len() {
                let mut before = Gate::new("ask");
                before.before = true;
                let stops = StopKind::ALL.map(|kind| ItemState::Stopped {
                    why: "because".into(),
                    kind,
                });
                let states = stops
                    .into_iter()
                    .chain([waiting(), ItemState::Waiting(before)]);
                out.extend(states.map(|s| (at(line.clone(), stage, s), None)));
            }
        }
        for says in [IssueRecommendation::Fix, IssueRecommendation::Comment] {
            out.push((about_issue(says), None));
        }
        for action in [FeedbackAction::Reply, FeedbackAction::Fix] {
            out.extend([false, true].map(|last| (feedback(action, last), None)));
        }
        out.push((review(), None));
        out.extend(Recommendation::ALL.map(|r| (review(), Some(r))));
        for (item, _) in &mut out {
            item.repro = Some(REPRO.into());
        }
        out
    }

    #[test]
    fn one_action_leads_and_one_closes() {
        for (item, findings) in everywhere() {
            let place = format!("{} {:?} {:?}", item.line.id, item.stage_kind(), item.state);
            let all = actions(&item, findings);
            let (closes, rest) = all.split_last().unwrap();
            assert_eq!(rest[0].role, ActionRole::Main, "{place}");
            assert!(
                rest[1..].iter().all(|a| a.role == ActionRole::Other),
                "{place}"
            );
            assert_eq!(closes.role, ActionRole::Closes, "{place}");
            assert!(
                matches!(
                    closes.kind,
                    ActionKind::Scrap
                        | ActionKind::SetAside
                        | ActionKind::Remedy(RemedyKind::Scrap)
                ),
                "{place}: {:?}",
                closes.kind
            );
            for (n, a) in all.iter().enumerate() {
                assert!(
                    all[..n].iter().all(|b| b.label != a.label),
                    "{place}: {} is there twice",
                    a.label
                );
            }
        }
    }

    /// Nothing is offered that the state machine then refuses, alone or with a
    /// change to the repro; and that change goes with nothing else.
    #[test]
    fn whatever_is_offered_is_taken() {
        for (item, findings) in everywhere() {
            for a in actions(&item, findings) {
                let words = "words".to_string();
                let event = match a.kind {
                    ActionKind::Stop | ActionKind::OpenOnGithub => continue,
                    ActionKind::Accept => Event::Verdict(Verdict::Accept),
                    ActionKind::Rework => Event::Verdict(Verdict::Rework { note: words }),
                    ActionKind::Scrap => Event::Verdict(Verdict::Scrap { reason: words }),
                    ActionKind::Remedy(kind) => Event::Remedy(Remedy::new(kind, words)),
                    ActionKind::FixFindings => Event::Verdict(Verdict::Reroute {
                        line: Pipeline::bug_fix(),
                        note: words,
                    }),
                    ActionKind::FileReview | ActionKind::SetAside => {
                        Event::Verdict(Verdict::Close { note: words })
                    }
                    ActionKind::AnswerIssue | ActionKind::AnswerFeedback => {
                        Event::Answered { note: words }
                    }
                };
                let place = format!("{:?} on {} {:?}", a.kind, item.line.id, item.state);
                let alone = advance(&item, event.clone(), None);
                assert!(alone.is_ok(), "{place}: {alone:?}");
                let with_change = Event::ReproChanged {
                    change: crate::ReproChange::Drop,
                    then: Box::new(event),
                };
                let changed = advance(&item, with_change, None);
                assert_eq!(changed.is_ok(), a.changes_repro, "{place}: {changed:?}");
            }
        }
    }

    #[test]
    fn only_an_order_offered_it_can_be_set_aside() {
        assert!(can_set_aside(&about_issue(IssueRecommendation::Fix)).is_some());
        assert!(can_set_aside(&review()).is_some());
        let finished = from(at_gate(Pipeline::bug_fix(), true), "issue:o/r#7");
        assert!(can_set_aside(&finished).is_none());
        assert!(can_set_aside(&at_gate(Pipeline::bug_fix(), false)).is_none());
    }
}
