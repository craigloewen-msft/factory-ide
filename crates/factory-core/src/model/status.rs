//! Where a plan stands, what it needs from the user, and how it ended.

use super::*;
use crate::permissions::Permissions;
use serde::{Deserialize, Serialize};

/// Where a plan stands.
///
/// This absorbs what a separate architect status used to carry: `Drafting` is
/// an agent working, `Failed` is one that could not finish. They were always
/// two views of one state machine.
///
/// There was a `Blocked` variant, for a plan that could not get a lease. It
/// went when lease arbitration did -- nothing could produce it any more, and an
/// unreachable state is a trap for whoever matches on it next. It comes back if
/// and when plans can genuinely block each other.
///
/// `Approved` and `Rejected` went the same way, and were replaced rather than
/// joined by the two states below. They named a judgement nobody could pass:
/// only `sample.rs` ever produced them, because there was no code path by which
/// the user could approve anything. `Merged` and `Archived` name what actually
/// happens to a branch, and both are reachable from the conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PlanStatus {
    /// A model is drafting it right now.
    Drafting,
    /// Drafted, and waiting on the user.
    AwaitingReview,
    /// The model could not be reached, or refused.
    Failed,
    /// Its work landed on the branch it was cut from. The worktree is gone.
    Merged,
    /// Set aside, with its work preserved. The worktree is gone.
    Archived,
}

impl PlanStatus {
    /// Every state, in the order the map legend lists them: live states first,
    /// then settled history.
    pub const ALL: [PlanStatus; 5] = [
        PlanStatus::Drafting,
        PlanStatus::AwaitingReview,
        PlanStatus::Failed,
        PlanStatus::Merged,
        PlanStatus::Archived,
    ];

    /// True once the plan is history rather than still in play.
    ///
    /// The single definition of "settled". The rail's filter, the map's plan
    /// list and the guards on `say`/`draft` all read it, so a sixth state cannot
    /// be added and quietly treated as live by one of them.
    pub fn is_settled(&self) -> bool {
        matches!(self, PlanStatus::Merged | PlanStatus::Archived)
    }

    pub fn label(&self) -> &'static str {
        match self {
            PlanStatus::Drafting => "Drafting",
            PlanStatus::AwaitingReview => "Awaiting review",
            PlanStatus::Failed => "Failed",
            PlanStatus::Merged => "Merged",
            PlanStatus::Archived => "Archived",
        }
    }

    pub fn color(&self) -> &'static str {
        match self {
            PlanStatus::Drafting => "#22c55e",
            PlanStatus::AwaitingReview => "#eab308",
            PlanStatus::Failed => "#f97316",
            PlanStatus::Merged => "#38bdf8",
            PlanStatus::Archived => "#64748b",
        }
    }

    /// CSS class suffix, e.g. `status-drafting`.
    pub fn css_suffix(&self) -> &'static str {
        match self {
            PlanStatus::Drafting => "drafting",
            PlanStatus::AwaitingReview => "review",
            PlanStatus::Failed => "failed",
            PlanStatus::Merged => "merged",
            PlanStatus::Archived => "archived",
        }
    }
}

/// What a plan wants of the user, when it wants something.
///
/// Deliberately *not* a sixth [`PlanStatus`]. A status is where a plan is in its
/// life -- drafting, awaiting review, merged -- and none of those change when a
/// model stops to ask a question: the plan is still `Drafting`, it is simply
/// blocked on a person. A sixth variant would have rippled through `ALL`, the
/// map legend, `is_settled` and every match on plan state to say one word.
///
/// An enum rather than a bool because the rail has to say *which* -- "Question"
/// and "Proposal" are different acts with different buttons behind them -- and
/// because the next thing that will want the user's attention (a plan blocked on
/// a port another plan is holding) is a variant here rather than a second flag
/// somewhere else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Attention {
    /// The agent has stopped mid-turn and is waiting on an answer.
    Question,
    /// A plan is standing in front of the user, waiting to be started.
    Proposal,
    /// A review of a pull request has come back and is waiting to be read.
    ///
    /// Its own variant rather than a [`Attention::Proposal`] because the act
    /// behind it is different: there is nothing to start, only something to
    /// read and decide about outside Kingdom.
    Report,
}

impl Attention {
    /// What the badge says.
    pub fn label(&self) -> &'static str {
        match self {
            Attention::Question => "Question",
            Attention::Proposal => "Proposal",
            Attention::Report => "Findings",
        }
    }

    /// CSS class suffix, e.g. `plan-asking`.
    ///
    /// A proposal keeps the review colour it has always had: it *is* the
    /// awaiting-review state, said more precisely. A question gets its own,
    /// because the plan asking one is still `Drafting` and would otherwise be
    /// painted the working green -- indistinguishable from a plan cheerfully
    /// running a build while it sits blocked on the user.
    pub fn css_suffix(&self) -> &'static str {
        match self {
            Attention::Question => "asking",
            Attention::Proposal => "review",
            // The same colour as a proposal: both are the awaiting-review
            // state, and both mean "your move, and it is a reading".
            Attention::Report => "review",
        }
    }
}

/// One plan, as small as the rail can be told about it.
///
/// The kingdom-wide channel carries these rather than whole plans, and that is a
/// deliberate departure from `events.rs`'s own rule. Publishing whole plans is
/// free on a *per-plan* socket, where there is one watcher looking at exactly
/// that plan. A kingdom-wide socket is the case that reasoning does not cover:
/// every open tab would be woken with every plan's entire transcript on every
/// round of every turn, to redraw a badge.
///
/// So this is the digest the rail actually renders, and nothing more. It is not
/// a plan and cannot be mistaken for one -- a browser handed a pulse can update
/// a row and cannot draw a conversation, which is the point. The conversation still
/// has its own socket carrying everything.
///
/// `city` and `title` ride along so a pulse for a plan this browser has never
/// seen -- one opened in another tab -- says enough to be worth refetching for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanPulse {
    pub id: PlanId,
    pub city: CityId,
    pub title: String,
    pub status: PlanStatus,
    /// What the plan is doing right now, in the words `api::describe` chose.
    pub working_on: Option<String>,
    /// What stage of the work it is at. See [`Permissions::label`].
    ///
    /// Here because it is the one thing separating an agent still exploring
    /// from one carrying out an accepted plan, and both are
    /// [`PlanStatus::Drafting`]. It rides along rather than being derived by
    /// the browser for the reason `last_activity` does: this channel is all a
    /// rail ever hears about a plan whose conversation is shut.
    ///
    /// Defaulted for a pulse from an older server, on the same terms as the
    /// field it copies -- a plan whose stage is unknown has always had hands.
    #[serde(default = "Permissions::full")]
    pub permissions: Permissions,
    /// What it wants of the user, if anything. See [`Attention`].
    pub needs: Option<Attention>,
    /// Subagents are excluded from the rail, so a pulse says which it is rather
    /// than making the rail look the plan up to find out.
    pub is_subagent: bool,
    /// When anything last happened in this plan. See [`Plan::last_activity`].
    ///
    /// Here rather than derived by the browser because the browser *cannot*
    /// derive it: this channel is the only thing that speaks about a plan whose
    /// conversation is shut, and it carries no transcript to read. A rail left to
    /// work it out from the plans it holds would report the age of the opening
    /// fetch forever, which is worse than reporting nothing.
    ///
    /// It is also the one field here that moves on its own, and so the one that
    /// costs the dedupe something. Not much: a plan actually working already
    /// pulses about once per deed, because `working_on` changes with it, and a
    /// plan doing nothing publishes nothing at all -- which is the case the
    /// dedupe was defending.
    ///
    /// `#[serde(default)]` so a browser from before this field still parses a
    /// pulse, and vice versa.
    #[serde(default)]
    pub last_activity: Option<Timestamp>,
}

/// What the user chose to do with a plan when he closed it.
///
/// Crosses the wire, so it lives here rather than in the server. Two options
/// because there are two honest endings: the work belongs in the project, or it
/// does not and should be kept somewhere it can be found again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Disposition {
    /// Land the work on the branch the workspace was cut from.
    Merge,
    /// Set the work aside, preserved, and reclaim the checkout.
    Archive,
}

/// How a plan ended, and what it left behind.
///
/// Held separately from [`PlanStatus`] because the two answer different
/// questions. A status is a `Copy` label the rail and the map paint; this is the
/// *evidence* -- the sha to `git show`, the branch to restore from. Folding the
/// detail into the status enum would make every match on state carry a payload
/// it does not want, and would cost `PlanStatus` its `Copy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    /// The work landed. `commit` is the merge commit, `into` the branch it
    /// landed on.
    Merged { commit: String, into: String },
    /// The work was set aside but kept. Everything needed to bring it back is
    /// here: a patch of `base..tip` on disk at `patch`, and `base_commit` --
    /// the sha it was cut from, which `base` (a branch *name*) will have
    /// wandered away from by the time anyone restores.
    ///
    /// `pruned` says whether the branch was reclaimed along with the checkout.
    /// It is only ever true when a patch was actually written, or there was no
    /// work to write one of, so the work is recoverable either way -- but the user must not be told to check out a
    /// branch that is no longer there.
    Archived {
        branch: String,
        tip: String,
        base: String,
        base_commit: String,
        patch: Option<String>,
        pruned: bool,
    },
    /// A review of a pull request was closed. Nothing was landed and nothing
    /// was posted; the checkout is gone and the findings are filed.
    ///
    /// `patch` is set only if the agent left edits in the checkout despite its
    /// remit -- kept rather than thrown away, on the rule [`Outcome::Archived`]
    /// keeps, because a discarded edit cannot be had back.
    Reviewed {
        number: u64,
        head: String,
        #[serde(default)]
        patch: Option<String>,
    },
    /// A fix plan's work was committed and pushed to its pull request's
    /// branch. `commit` is the new tip of `branch` on GitHub.
    Pushed {
        number: u64,
        branch: String,
        commit: String,
    },
}

impl Outcome {
    /// How the conversation's footer states what became of the plan.
    pub fn summary(&self) -> String {
        match self {
            Outcome::Merged { commit, into } => {
                format!("Merged into {into} as {}.", short_sha(commit))
            }
            Outcome::Archived {
                branch,
                tip,
                pruned,
                patch,
                ..
            } => {
                if *pruned && patch.is_none() {
                    format!("Closed at {}. It changed nothing.", short_sha(tip))
                } else if *pruned {
                    format!("Archived at {}, kept as a patch.", short_sha(tip))
                } else {
                    format!("Archived on {branch}, at {}.", short_sha(tip))
                }
            }
            Outcome::Reviewed {
                number,
                head,
                patch,
            } => match patch {
                None => format!(
                    "Review of #{number} closed at {}. Nothing was posted to GitHub.",
                    short_sha(head)
                ),
                Some(path) => format!(
                    "Review of #{number} closed at {}. Edits left in the checkout were \
                     kept as a patch at {path}. Nothing was posted to GitHub.",
                    short_sha(head)
                ),
            },
            Outcome::Pushed {
                number,
                branch,
                commit,
            } => format!("Pushed to {branch} on #{number} as {}.", short_sha(commit)),
        }
    }
}

/// Abbreviates a sha the way git does, leaving anything shorter untouched.
fn short_sha(sha: &str) -> &str {
    match sha.char_indices().nth(7) {
        Some((i, _)) => &sha[..i],
        None => sha,
    }
}
