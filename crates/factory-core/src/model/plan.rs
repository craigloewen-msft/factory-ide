//! A plan: the unit of work and the unit of review, and what hangs off it.

use super::*;
use crate::permissions::Permissions;
use serde::{Deserialize, Serialize};

/// An architectural plan: a proposal drafted by a model, awaiting the user's
/// review.
///
/// A plan is deliberately the *only* agent-shaped noun in the model. An earlier
/// design had a separate `Architect` entity that owned plans, but the user
/// never reviews an architect -- he reviews a plan. Collapsing the two removes
/// a state machine that had to be kept in sync with this one for no gain: which
/// model is drafting is an attribute of the work, not an actor with a life of
/// its own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub id: PlanId,
    /// The city this plan is drawn up for.
    pub city: CityId,
    pub title: String,
    /// The title as a git-safe slug. The plan's branch is cut from this, so the
    /// name the user reads in the rail and the name he reads in `git branch`
    /// are the same name.
    ///
    /// `#[serde(default)]` because plan records written before plans had slugs
    /// are still on disk, and their branch already exists under its old name.
    #[serde(default)]
    pub slug: String,
    pub summary: String,
    /// The prompt that opened this plan, verbatim.
    pub prompt: String,
    /// Which model is drafting it, e.g. `"mock"` or `"copilot/claude-opus-5"`.
    pub model: String,
    /// How hard that model was asked to think. `None` is its own default,
    /// which is a different request from any explicit level.
    pub effort: Option<ModelEffort>,
    /// The chat log so far: what was said, and what happened, in order.
    pub transcript: Vec<Entry>,
    /// True on a copy whose log was left out, so a missing log is never taken
    /// for an empty one. See [`Plan::listed`]. Never true of the server's own
    /// plans, and so never written to a record.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub log_omitted: bool,
    pub status: PlanStatus,
    /// How it ended, and what it left behind. `None` while the plan is still in
    /// play; always present once the status is settled.
    #[serde(default)]
    pub outcome: Option<Outcome>,
    /// Where on disk this plan works. Settled when the plan opens and never
    /// changed afterwards.
    pub workspace: Workspace,
    /// How far this plan is walled off. Settled when the plan opens and never
    /// changed afterwards, for the same reason as `workspace`: the processes it
    /// started are already in those namespaces, and moving them is not a thing
    /// a namespace lets you do.
    ///
    /// `#[serde(default)]` -- `Shared` -- because the oldest plan records on
    /// disk predate the field entirely, and shared is what those plans in fact
    /// had.
    ///
    /// `alias = "network"` because this was called `network` while it only
    /// answered about the network. Every plan record written before the third
    /// mode existed says `network`, and the two variant names it can hold --
    /// `Shared` and `Isolated` -- are unchanged, so those records load exactly
    /// as they did. Dropping the alias would silently reset a live isolated
    /// plan to shared on the next restart, which is the one failure this whole
    /// area exists to prevent.
    #[serde(default, alias = "network")]
    pub isolation: Isolation,
    /// Exactly which folders this plan was opened with, when the user chose
    /// them.
    ///
    /// Only meaningful for a sealed plan; nothing else looks at it.
    ///
    /// # Why this is on the plan rather than read from a manifest
    ///
    /// It used to be neither: the isolation panel wrote every tick straight
    /// into `~/.kingdom/services.toml`, and the fence was re-read from that
    /// file on **every turn**. Two things followed, both wrong. Ticking a box
    /// for one plan silently changed what every *later* sealed plan could see;
    /// and editing that file while a plan ran moved the walls of a plan already
    /// running, which is precisely what [`Plan::workspace`] and
    /// [`Plan::isolation`] are settled-at-open to prevent.
    ///
    /// So the choice is recorded here, once, when the plan opens.
    ///
    /// # Why `Option` and not a bare `Vec`
    ///
    /// The two empty cases are different questions and a vector answers only
    /// one. `None` means "this plan never recorded a choice" -- every record
    /// written before this field existed, and every plan that is not sealed --
    /// and the manifests are read as they always were. `Some(vec![])` means the
    /// user looked at the list and unticked all of it, which must give a plan
    /// with nothing but its workspace and a read-only system.
    ///
    /// A project's own `<city>/.kingdom/services.toml` still applies either
    /// way: that is the project stating what it needs to run, not a preference
    /// this panel may overrule.
    #[serde(default)]
    pub mounts: Option<Vec<crate::services::MountSpec>>,
    /// Which of this plan's ports are reachable from the host right now.
    ///
    /// **Never persisted meaningfully and never read back from disk as truth.**
    /// A forward exists only as long as the relay process holding it, so
    /// a record of one restored from a file would name a host port that answers
    /// nothing. It is filled in only on the copy bound for a browser -- see
    /// `events::publish` -- and is empty on the plan Kingdom keeps and stores.
    ///
    /// It lives on `Plan` regardless, because that is what lets the ports badge
    /// arrive through the socket that already carries whole plans, rather than
    /// needing a second channel and a second thing to keep in step.
    #[serde(default)]
    pub ports: Vec<PortForward>,
    /// The shared services this plan's city has standing.
    ///
    /// Never persisted, for the reason [`Plan::ports`] is not -- see
    /// [`SharedService`]. It rides on `Plan` for the same reason too: the badge
    /// gets it through the socket that already carries whole plans, rather than
    /// needing a second channel and a second thing to keep in step.
    #[serde(default)]
    pub shared_services: Vec<SharedService>,
    /// What this plan is busy with right now, in plain language, or `None`
    /// when nothing is in flight.
    ///
    /// This is the whole of what the old lease machinery actually did: it
    /// answers "is someone working on this right now?", which is what stops a
    /// reload or a second tab starting a duplicate model call. It is a
    /// description rather than a lock -- nothing is arbitrated, and no other
    /// plan is prevented from working.
    #[serde(default)]
    pub working_on: Option<String>,
    /// What the user said while a turn was in flight, in the order they said
    /// it, waiting to be heard.
    ///
    /// Deliberately **not** in the transcript. The transcript is what was said
    /// and done; these are words nobody has heard yet. Keeping them apart is
    /// what lets the conversation draw them as pending, lets the user withdraw
    /// one before it lands, and -- most importantly -- keeps them out of
    /// [`Plan::turns`], so a turn already in flight cannot pick them up halfway
    /// through a round.
    ///
    /// They are moved across by [`Plan::hear_queued`], which the turn loop
    /// calls at a round boundary: the one moment where nothing is half-done.
    ///
    /// `#[serde(default)]` because every plan record already on disk predates
    /// the field.
    #[serde(default)]
    pub queued: Vec<QueuedMessage>,
    /// The call this plan was sent to answer, when it is a subagent.
    ///
    /// `None` for a plan the user opened, which is every plan they see in the
    /// rail or on the map. A subagent is a plan the *model* sent, to answer a
    /// question it had while working on its own.
    ///
    /// Being a plan rather than a type of its own is what gives a subagent a
    /// conversation, a watch socket and a record on disk for free -- see the
    /// module docs on [`Plan::spawned`] for what that buys and what it costs.
    #[serde(default)]
    pub spawned_by: Option<SpawnedBy>,
    /// The work item this plan is the run for, when the factory opened it.
    ///
    /// A managed run is driven stage by stage by the factory engine: the user
    /// does not approve, finish or set it aside directly, they judge the item
    /// at QC and the engine ships it.
    #[serde(default)]
    pub managed_by: Option<crate::work::WorkItemId>,
    /// The work item this plan is a side conversation about.
    ///
    /// Nothing opens one any more -- "Ask Copilot" replaced them with a
    /// terminal -- but records from before still carry it, and the engine
    /// still closes a live one when its item is settled.
    #[serde(default)]
    pub discusses: Option<crate::work::WorkItemId>,
    /// What this plan is allowed to do to the world, right now.
    ///
    /// The one field on a plan the user changes directly, and they change it
    /// exactly once: from [`Permissions::Propose`] to [`Permissions::Full`], by
    /// accepting a proposal. Everything else here is written by the model or by
    /// Kingdom.
    ///
    /// Defaults to `Full` when absent so a plan recorded before proposals
    /// existed keeps the tools it was drafted with. The opposite default would
    /// strand every old plan: reloaded without a proposal it could never make
    /// one, because the composer would only ever hand it back to a model with
    /// no `patch`.
    #[serde(default = "Permissions::full")]
    pub permissions: Permissions,
    /// The plan the model has put to the user, if there is one standing.
    ///
    /// A *standing* proposal is one that is still the live question in the
    /// conversation -- see [`Plan::propose`], [`Plan::approve`] and
    /// [`Plan::set_aside_proposal`] for the three transitions, which together
    /// are the whole of this state machine.
    #[serde(default)]
    pub proposal: Option<Proposal>,
    /// How full the model's context window stood at the end of the last turn.
    ///
    /// `None` until the agent has answered once -- and for a provider that
    /// reports no usage or declares no window, `None` forever. That is the
    /// honest reading: this is measured, not estimated, and there is nothing to
    /// show until something has actually been sent and counted.
    ///
    /// Overwritten each turn rather than accumulated. A conversation's cost is
    /// not a running total: every turn resends the whole exchange, so the last
    /// count *is* how full the window is.
    #[serde(default)]
    pub context: Option<ContextUsage>,
    /// What the user has written against individual lines of code, and has not
    /// yet sent.
    ///
    /// The same shape and the same three reasons as [`Plan::queued`] and
    /// [`Proposal::notes`]: a note typed and not sent must survive a reload, a
    /// second tab and a server restart; it is deliberately nowhere near the
    /// transcript until it is sent, which keeps it out of [`Plan::turns`]; and
    /// [`Plan::take_review_notes`] is the only way out, so nothing can compose
    /// the request and leave the notes standing to be sent twice.
    ///
    /// **On the plan rather than on a [`Proposal`]**, which is the one place
    /// this departs from marginal notes on a plan document. These are written
    /// against work in progress, so they must survive approval and outlive any
    /// proposal: reviewing what the agent has *built* is the case they exist
    /// for, and by then there is no standing proposal to hang them on.
    #[serde(default)]
    pub review_notes: Vec<ReviewNote>,
    /// The agent's findings on a pull request, when this plan is a review and
    /// has handed some back.
    ///
    /// `None` for every ordinary plan, and for every record written before
    /// reviews existed. See [`crate::pull_request`] for why this is not a
    /// [`Proposal`].
    #[serde(default)]
    pub pr_review: Option<crate::PullRequestReview>,
    /// What had been said on the pull request when this review last read it.
    /// The baseline the next "fetch latest comments" is measured against.
    #[serde(default)]
    pub pr_discussion: Option<crate::Discussion>,
    /// Ids of the comments the last refresh brought, so the view can mark them.
    #[serde(default)]
    pub pr_discussion_new: Vec<String>,
}

/// Something the user wrote against one line of one file.
///
/// The sibling of [`ProposalNote`]: the same act -- an objection pinned to the
/// thing it is about -- performed against code rather than against prose. Its
/// own type rather than a variant of that one because the anchor is genuinely
/// different: a proposal note names a markdown block in a document that exists
/// only on the plan, and this names a line of a file on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewNote {
    /// Names this note so it can be withdrawn before it is sent. Derived like
    /// [`Plan::queue`]'s id, and for the same purpose.
    pub id: String,
    /// Which file, relative to the plan's workspace. The same string the
    /// review drawer and the diff panel identify a file by.
    pub path: String,
    /// The line's number in its own file, 1-based, as an editor counts.
    pub line: u32,
    /// Which version of the file the line was read in.
    pub side: NoteSide,
    /// The line's own text, as it stood when the note was written.
    ///
    /// Carried rather than looked up again at sending time, for the reason
    /// [`ProposalNote::quote`] is -- and more urgently. A line number is a
    /// reference into a file that is about to be rewritten, and here the agent
    /// may be rewriting it *while the note is being typed*: by the time the
    /// review is sent, line 34 can be a different line. The text he actually
    /// annotated cannot move.
    pub quote: String,
    /// What he wrote.
    pub body: String,
    /// When he wrote it. See [`Timestamp`].
    #[serde(default)]
    pub at: Option<Timestamp>,
}

/// Which version of a file a [`ReviewNote`] is against.
///
/// A note in a source view is always [`NoteSide::Working`]. Only the *old*
/// column of a side-by-side diff can yield [`NoteSide::Base`], and that case is
/// worth naming rather than flattening: a note on a deleted line is an ordinary
/// review comment -- "why did this go?" -- and reported as a bare line number it
/// would point the agent at whatever now occupies that position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NoteSide {
    /// The file as it stands in the plan's workspace now.
    Working,
    /// The file as it stood before this plan touched it.
    Base,
}

/// A plan the model has drawn up and put to the user.
///
/// Held on the plan rather than only in the transcript, even though the tool
/// call that made it is already there. The transcript is the *record*; this is
/// the *question currently on the table*, and the conversation view needs to
/// answer "is there one, and has it been accepted?" without re-parsing tool
/// arguments to find out. It also means the body survives independently of how
/// the tool call was recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proposal {
    /// The model's own headline for the work.
    ///
    /// Applied to [`Plan::title`] by [`Plan::propose`]: it is the name the user
    /// read on the card, so it is the name the rail should show. The plan's
    /// `slug` deliberately does not follow it -- that is the git branch, and it
    /// is already cut on disk.
    pub title: String,
    /// The proposal itself, as markdown.
    pub body: String,
    /// When it was put to the user. See [`Timestamp`].
    #[serde(default)]
    pub at: Option<Timestamp>,
    /// True once the user has said to start with it.
    ///
    /// An approved proposal is no longer a question -- it is the plan being
    /// carried out, which is why it survives the model speaking again where an
    /// unapproved one does not.
    #[serde(default)]
    pub approved: bool,
    /// What the user has written in the margin, and has not yet sent.
    ///
    /// The same shape and the same reasoning as [`Plan::queued`]: a note typed
    /// but not sent must survive a reload, a second tab and a server restart,
    /// and it is deliberately nowhere near the transcript until it is sent.
    /// Nothing here is ever handed to a model -- [`Plan::take_notes`] is the
    /// only way out, and it empties this in the same breath as composing the
    /// message that carries it.
    ///
    /// Cleared by [`Plan::propose`] when a revision arrives: a note the agent
    /// has answered is no longer pending, and the request that carried it is in
    /// the transcript where the history of a plan lives.
    #[serde(default)]
    pub notes: Vec<ProposalNote>,
    /// The body of the proposal this one revises, when it revises one.
    ///
    /// `None` on a plan's first proposal, which is what the view reads to decide
    /// whether there is anything to show a diff against.
    ///
    /// A whole body rather than a stored diff. The diff is computed for display
    /// and thrown away; keeping one would be a second rendering of prose that
    /// already exists twice, free to drift from both -- the same liability
    /// `AGENTS.md` records against the old `approved/` ledger. Written exactly
    /// once, by [`Plan::propose`], from the body it is replacing.
    #[serde(default)]
    pub revises: Option<String>,
}

/// Something the user wrote against one part of a proposal.
///
/// Its own type rather than a bare string because a note without its anchor is
/// an opinion about an unnamed thing: the whole point is that the agent is told
/// *which* paragraph the objection is to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalNote {
    /// Names this note so it can be withdrawn before it is sent. Derived like
    /// [`Plan::queue`]'s id, and for the same purpose.
    pub id: String,
    /// Where the annotated block starts in [`Proposal::body`], 1-based.
    ///
    /// What orders the notes and what puts each one beside the right block
    /// while the card is open. See [`crate::proposal::blocks`].
    pub line: usize,
    /// The annotated text itself, as it stood when the note was written.
    ///
    /// Carried rather than looked up again at sending time, and that is the
    /// point of the field. A line number is a reference into a document that is
    /// about to be replaced: if the agent revises while a note is open, line 34
    /// is a different paragraph and the note would be put to the model against
    /// prose the user never read. The text he actually annotated cannot move.
    pub quote: String,
    /// What he wrote.
    pub body: String,
    /// When he wrote it. See [`Timestamp`].
    #[serde(default)]
    pub at: Option<Timestamp>,
}

impl Proposal {
    /// A proposal as the model has just made it: put, not yet accepted.
    pub fn put(title: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            body: body.into(),
            at: Timestamp::now(),
            approved: false,
            notes: Vec::new(),
            revises: None,
        }
    }

    /// The parts of this proposal the user can write against.
    ///
    /// Here rather than only in the view so the server quotes exactly what the
    /// browser offered -- see [`crate::proposal`] for why one answer to that
    /// question is worth more than two.
    pub fn blocks(&self) -> Vec<crate::proposal::Block> {
        crate::proposal::blocks(&self.body)
    }

    /// This proposal read against the one it revises, or `None` if it is the
    /// first.
    pub fn changes(&self) -> Option<Vec<crate::proposal::DiffLine>> {
        let previous = self.revises.as_deref()?;
        Some(crate::proposal::diff(previous, &self.body))
    }
}

/// How much of a model's context window a conversation is filling.
///
/// Both numbers are carried together, written at the same moment, because
/// separately they lie. A token count is meaningless without the window it was
/// measured against, and a window read from today's catalogue against a count
/// taken last week is a percentage of the wrong thing. Held as one value, they
/// cannot drift apart.
///
/// The count is the *provider's*, never ours -- see [`ContextUsage::percent`]
/// for why an estimate would be worse than nothing.
///
/// **Tokens are not the only bill, which is why [`ContextUsage::bytes`] rides
/// beside them.** A gateway enforces two separate limits and Kingdom has been
/// refused on each: a context window, counted in tokens, and a request size,
/// counted in bytes. A plan died three times on `413 Request Entity Too Large`
/// while this struct cheerfully reported 257k of 1M -- telling the truth about
/// the wrong quantity, which is worse than saying nothing, because the user had
/// a number in front of him and it said he was fine.
///
/// The two diverge because much of a request is not prose. Signed reasoning
/// blobs and base64 images are heavy on the wire and cheap or free in tokens;
/// an audit of four real plans found the signatures alone were 39-56% of every
/// request while the reported token count tracked only the visible content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextUsage {
    /// Tokens the last turn actually cost, as the provider reported them.
    pub tokens: usize,
    /// The window those tokens were measured against.
    pub window: usize,
    /// Bytes the last request actually weighed on the wire.
    ///
    /// Ours rather than the provider's, and the one number here that is not a
    /// report but a measurement: `copilot.rs` sizes the body before it sends it
    /// so a 413 can name its own size, and this is that figure kept rather than
    /// discarded.
    ///
    /// `#[serde(default)]` because every plan recorded before this field
    /// existed must still load -- `store::load` *skips* a document that will not
    /// parse, so a missing field would silently empty the user's rail. Zero
    /// reads as "not measured", which is what a reader should show as nothing
    /// rather than as an empty request.
    #[serde(default)]
    pub bytes: usize,
}

impl ContextUsage {
    /// How full the window is, rounded, or `None` when there is nothing
    /// truthful to say.
    ///
    /// A window of zero is a real, reachable state rather than a defensive
    /// check: the offline mock declares no window at all, and it is the model
    /// the user lands on whenever no credential works. `None` rather than a
    /// fabricated figure, because a percentage is precisely the sort of number
    /// a reader acts on -- deciding whether to keep going or start again.
    pub fn percent(&self) -> Option<u8> {
        if self.window == 0 {
            return None;
        }
        // Saturating rather than capped after the fact: a provider counting the
        // reply as well as the prompt can report slightly over its own limit,
        // and "104%" reads as a bug in Kingdom rather than as a full window.
        Some(((self.tokens * 100 / self.window).min(100)) as u8)
    }

    /// What the last request weighed, for a reader: `1.4 MB`, or `None`.
    ///
    /// `None` when nothing was measured, for the same reason [`Self::percent`]
    /// returns it for an undeclared window: a reader that prints this
    /// unconditionally should say nothing rather than claim a request of zero
    /// bytes. Plans recorded before this was measured are exactly that case.
    ///
    /// Megabytes past a megabyte and kilobytes below it, because the number
    /// exists to be compared against a limit that lives in megabytes -- and
    /// "1447 KB" makes a reader do the division that the failure it warns about
    /// gives him no time for.
    pub fn weight(&self) -> Option<String> {
        match self.bytes {
            0 => None,
            bytes if bytes >= 1024 * 1024 => {
                Some(format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0)))
            }
            bytes => Some(format!("{} KB", bytes / 1024)),
        }
    }
}

/// A context window as it is written for a reader: `1000K`.
///
/// One spelling, shared by the model picker and the conversation header. Two copies
/// of `w / 1000` is exactly how the number the user chose a model by and the
/// number he later measures a conversation against come to disagree.
///
/// An undeclared window is the empty string rather than `0K`, so a caller that
/// prints it unconditionally says nothing instead of claiming a limit of
/// nothing.
pub fn window_label(tokens: usize) -> String {
    match tokens {
        0 => String::new(),
        w => format!("{}K", w / 1000),
    }
}

/// What the user is recorded as saying when they accept a proposal.
///
/// The grant reaches the model as an ordinary [`Speaker::User`] turn rather
/// than as a new kind of message, so no provider has to learn anything -- and
/// it is also simply true, since they did say to start.
///
/// A constant because it is not only *written*. Anything that reasons about
/// what the user actually asked for has to be able to tell their prompt from
/// Kingdom's phrasing of their click, and comparing against a literal in two
/// places is how those two drift apart.
pub const APPROVAL: &str = "Approved. Carry out the plan as proposed. If you find it was \
                            wrong, say so rather than quietly doing something else.";

/// Which call a subagent was sent to answer.
///
/// The tool call is carried as well as the plan because a plan may send
/// subagents more than once: without it, a second round's conversation would
/// show the first round's subagents under its call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnedBy {
    /// The plan that sent this one.
    pub parent: PlanId,
    /// The [`ToolCall::id`] of the call that sent it.
    pub tool_call: String,
}

impl Plan {
    /// A plan that has just been opened by a prompt, before any drafting.
    pub fn opened(
        id: PlanId,
        city: CityId,
        prompt: impl Into<String>,
        choice: &ModelChoice,
        workspace: Workspace,
        isolation: Isolation,
    ) -> Self {
        let prompt = prompt.into();
        let title = title_from_prompt(&prompt);
        Self {
            id,
            city,
            // Derived here, beside the title, so the two cannot drift: a plan
            // whose branch does not match its rail label is exactly the
            // confusion this field exists to prevent.
            slug: slug_for_prompt(&prompt),
            title,
            summary: String::new(),
            transcript: vec![Entry::Message(Message::new(Speaker::User, prompt.clone()))],
            log_omitted: false,
            prompt,
            model: choice.model.clone(),
            effort: choice.effort,
            status: PlanStatus::Drafting,
            outcome: None,
            workspace,
            isolation,
            // Filled in by `begin_plan` when the user chose folders in the
            // isolation panel. `None` here rather than an empty vector: see the
            // field, where the two are deliberately different answers.
            mounts: None,
            ports: Vec::new(),
            shared_services: Vec::new(),
            working_on: None,
            queued: Vec::new(),
            spawned_by: None,
            managed_by: None,
            discusses: None,
            // A prompt opens under Propose: the model draws up a plan and puts
            // it to the user before it touches anything. This one line is what
            // inverts the product's stance -- the user reviews a proposal
            // rather than a fait accompli.
            permissions: Permissions::Propose,
            proposal: None,
            // Nothing has been sent yet, so there is nothing counted.
            context: None,
            review_notes: Vec::new(),
            pr_review: None,
            pr_discussion: None,
            pr_discussion_new: Vec::new(),
        }
    }

    /// A plan opened to review a pull request.
    ///
    /// [`Plan::opened`] with two things settled differently, both on purpose:
    /// the title names the pull request rather than being cut from the prompt,
    /// and the plan starts under [`Permissions::Review`] -- which it keeps for
    /// its whole life, because a review has nothing to approve.
    pub fn opened_for_review(
        id: PlanId,
        city: CityId,
        title: impl Into<String>,
        prompt: impl Into<String>,
        choice: &ModelChoice,
        workspace: Workspace,
        isolation: Isolation,
    ) -> Self {
        let mut plan = Self::opened(id, city, prompt, choice, workspace, isolation);
        plan.title = title.into();
        plan.permissions = Permissions::Review;
        plan
    }

    /// True while a turn is running or could still be: drafting, holding a
    /// turn, or with a tool call not yet settled.
    ///
    /// Wider than [`Plan::is_busy`], which only says a turn is held right now.
    /// A plan between rounds of a turn is still mid-turn.
    pub fn mid_turn(&self) -> bool {
        self.status == PlanStatus::Drafting
            || self.is_busy()
            || self
                .transcript
                .iter()
                .any(|e| matches!(e, Entry::Tool(t) if t.in_flight()))
    }

    /// The part of the transcript this plan wrote itself: everything after
    /// the history it inherited, if it inherited any, otherwise all of it.
    ///
    /// For questions about *this* plan's progress -- has its model started? --
    /// which inherited deeds would otherwise answer wrongly. Not for building
    /// a request: the model is meant to see the inherited part, and
    /// [`Plan::turns`] gives it.
    pub fn own_transcript(&self) -> &[Entry] {
        let seam = self
            .transcript
            .iter()
            .rposition(|e| matches!(e, Entry::Note(n) if n.kind == NoteKind::Carried));
        match seam {
            Some(at) => &self.transcript[at + 1..],
            None => &self.transcript,
        }
    }

    /// True once this plan's model has spoken or acted.
    ///
    /// Notes don't count: a plan is born with a workspace note already in its
    /// log. History inherited from another plan doesn't count either; see
    /// [`Plan::own_transcript`].
    pub fn model_has_moved(&self) -> bool {
        self.own_transcript().iter().any(|e| match e {
            Entry::Message(u) => u.speaker == Speaker::Assistant,
            Entry::Tool(_) => true,
            Entry::Note(_) => false,
        })
    }

    /// True when this plan is reviewing a pull request.
    pub fn is_review(&self) -> bool {
        self.workspace.mode.pull_request().is_some()
    }

    /// The agent hands its findings back.
    ///
    /// Replaces any earlier version: a revision is the agent answering a
    /// follow-up, and the earlier text is still in the transcript on the call
    /// that carried it.
    pub fn submit_review(
        &mut self,
        title: impl Into<String>,
        body: impl Into<String>,
        recommendation: crate::Recommendation,
        comments: Vec<crate::ReviewComment>,
    ) {
        let revision = self.pr_review.as_ref().map_or(1, |r| r.revision + 1);
        self.pr_review = Some(crate::PullRequestReview {
            title: title.into(),
            body: body.into(),
            recommendation,
            at: Timestamp::now(),
            revision,
            comments,
        });
    }

    /// The findings waiting for the user to read, if there are some.
    ///
    /// Only while the plan is awaiting review: a plan drafting may be in the
    /// middle of revising the very report being looked at, and its card goes
    /// quiet rather than showing a version the agent is busy replacing.
    pub fn standing_review(&self) -> Option<&crate::PullRequestReview> {
        if self.status != PlanStatus::AwaitingReview {
            return None;
        }
        self.pr_review.as_ref()
    }

    /// A plan sent by another plan to answer one question.
    ///
    /// # What a subagent shares with its parent, and why
    ///
    /// Its **workspace, verbatim**. A subagent is another agent working in the
    /// same place on the same files, which is the whole point -- it is sent to
    /// look at the work in progress, not at a pristine copy of the project. It
    /// therefore owns nothing on disk and must never be finished: merging it
    /// would land its parent's half-done work and then delete the worktree from
    /// under a plan still running in it. `api::finish_plan` refuses on
    /// [`Plan::is_subagent`], and that guard is load-bearing.
    ///
    /// Its **model and effort**, so a fan-out is drafted by the thing the user
    /// chose rather than by whatever the default happens to be that day. A
    /// parent that wants otherwise says so with [`Plan::on_model`] -- sending
    /// one subagent to a second opinion is the case that asks for it.
    ///
    /// # Why the task is recorded as the user speaking
    ///
    /// It was the parent's model that said it, not the user, so this is a small
    /// lie -- and it is the right one. [`Speaker`] maps directly onto the
    /// wire's `user`/`assistant` roles, and a third variant would need a
    /// decision at every match over a transcript -- the provider, the mock, the
    /// store's repair pass, the conversation -- to buy nothing but a label. The
    /// label is fixed where labels belong: the conversation renders a
    /// subagent's own turns as "Commission".
    pub fn spawned(id: PlanId, parent: &Plan, tool_call: &str, task: impl Into<String>) -> Self {
        let task = task.into();
        Self {
            id,
            city: parent.city.clone(),
            slug: crate::naming::slugify(&title_from_prompt(&task)),
            title: title_from_prompt(&task),
            summary: String::new(),
            transcript: vec![Entry::Message(Message::new(Speaker::User, task.clone()))],
            log_omitted: false,
            prompt: task,
            model: parent.model.clone(),
            effort: parent.effort,
            status: PlanStatus::Drafting,
            outcome: None,
            workspace: parent.workspace.clone(),
            // The parent's isolation as well as the parent's workspace, and
            // for the same reason: a subagent is another agent working in the
            // same place. One that could not see the server its parent just
            // started would be unable to answer most of what it is sent to
            // answer.
            isolation: parent.isolation,
            // And the parent's folders, for the third time the same reason: a
            // subagent enters the namespace its parent already built, so a
            // different set here would describe a fence that is not the one it
            // is standing behind.
            mounts: parent.mounts.clone(),
            ports: Vec::new(),
            shared_services: Vec::new(),
            working_on: None,
            // A subagent answers to the model that sent it and renders no
            // composer, so nobody can queue anything against it.
            queued: Vec::new(),
            managed_by: None,
            discusses: None,
            spawned_by: Some(SpawnedBy {
                parent: parent.id.clone(),
                tool_call: tool_call.to_string(),
            }),
            // A subagent reads, reports and looks at pages, and never writes
            // -- which is the whole reason several may share one worktree
            // safely. Carried on the subagent rather than passed to the turn
            // loop, so the invariant lives on the thing it constrains.
            permissions: Permissions::Browse,
            // A subagent answers to the plan that sent it. Nothing about it is
            // ever put to the user.
            proposal: None,
            // Its own window, not its parent's: it is a separate conversation
            // with a separate exchange, sharing only the model.
            context: None,
            // Nothing is ever put to the user about a subagent, so there is
            // nothing for him to write against.
            review_notes: Vec::new(),
            pr_review: None,
            pr_discussion: None,
            pr_discussion_new: Vec::new(),
        }
    }

    /// True for a side conversation the user opened about a work item.
    pub fn is_discussion(&self) -> bool {
        self.discusses.is_some()
    }

    /// Sends this plan to a different model than it inherited.
    ///
    /// The one use is a subagent: a parent that wants a *second opinion* rather
    /// than a second copy of itself -- "go and check this in the browser with a
    /// different model" is worth nothing if the checker thinks exactly like the
    /// thing being checked.
    ///
    /// A builder rather than another parameter on [`Plan::spawned`] because
    /// overriding is the rare case: eleven of its twelve call sites want the
    /// parent's model, and an `Option<ModelChoice>` threaded through all of
    /// them would put `None` at every one of them to serve the twelfth.
    pub fn on_model(mut self, choice: ModelChoice) -> Self {
        self.model = choice.model;
        self.effort = choice.effort;
        self
    }

    /// True when this plan was spawned by another plan rather than opened by
    /// the user.
    ///
    /// Read by every guard and every filter that has to tell the user's work
    /// from the model's own: the rail, the map, `say`, `draft_plan` and -- most
    /// importantly -- `finish_plan`.
    pub fn is_subagent(&self) -> bool {
        self.spawned_by.is_some()
    }

    /// What left this plan without a browser, if its last attempt to use one
    /// could not start it. `None` for one that got it started in the end.
    pub fn left_without_browser(&self) -> Option<NoBrowser> {
        let mut had_one = false;
        let mut why = None;
        for entry in &self.transcript {
            let Entry::Tool(call) = entry else { continue };
            if !call.tool.starts_with("browser_") {
                continue;
            }
            let Some(outcome) = &call.outcome else {
                continue;
            };
            if let Some(reason) = outcome.why_no_browser() {
                why = Some(reason.to_string());
            } else if matches!(outcome, ToolOutcome::Done { .. }) {
                had_one = true;
                why = None;
            }
        }
        why.map(|why| NoBrowser { why, had_one })
    }

    /// True while a turn is in flight, so a second one is not started over it.
    pub fn is_busy(&self) -> bool {
        self.working_on.is_some()
    }

    /// What this plan is being drafted with, for re-use on the next turn.
    pub fn choice(&self) -> ModelChoice {
        ModelChoice {
            model: self.model.clone(),
            effort: self.effort,
        }
    }

    /// True while the plan is still in play, as opposed to settled history.
    pub fn is_live(&self) -> bool {
        !self.status.is_settled()
    }

    /// Closes the plan: records how it ended and moves it into history.
    ///
    /// The one door from live to settled, so a status and an outcome cannot
    /// disagree -- a `Merged` plan with no commit recorded would be a plan the
    /// conversation claims to have landed and cannot say where.
    pub fn settle(&mut self, outcome: Outcome) {
        self.status = match &outcome {
            // The work landed -- on the pull request's branch rather than a
            // local one, which the outcome's summary says.
            Outcome::Merged { .. } | Outcome::Pushed { .. } => PlanStatus::Merged,
            // Not a sixth status, for the reason `Attention` is not one: a
            // closed review is over and its work set aside, which is what
            // `Archived` already means to the rail and the map.
            Outcome::Archived { .. } | Outcome::Reviewed { .. } => PlanStatus::Archived,
        };
        self.working_on = None;
        self.outcome = Some(outcome);
    }

    /// Records words a participant produced. These, and only these, are ever
    /// sent to a model.
    pub fn say(&mut self, speaker: Speaker, body: impl Into<String>) {
        self.transcript
            .push(Entry::Message(Message::new(speaker, body)));
    }

    /// Records something Kingdom itself reports. Never leaves the machine.
    pub fn note(&mut self, kind: NoteKind, body: impl Into<String>) {
        self.transcript.push(Entry::Note(Note::new(kind, body)));
    }

    /// The user removes one entry from the record -- a message he does not
    /// want read back to the model, or a tool call whose result should stop
    /// influencing it.
    ///
    /// This is not a correction to something Kingdom got wrong; it is the
    /// user editing his own history, which is why it earns a [`NoteKind`] of
    /// its own rather than borrowing [`NoteKind::Workspace`] -- that one is for
    /// his edits to the *project*, this is for his edits to the *conversation*.
    /// The note is left standing in the transcript precisely so the erasure
    /// itself is not erased: a plan whose record can vanish without a trace of
    /// having vanished is not a record.
    ///
    /// Refuses three shapes of index, each for a reason a caller should report
    /// rather than have swallowed:
    /// - **out of range**, which is almost always a stale tab racing a second
    ///   deletion -- every index after the one already removed has shifted;
    /// - **a note**, so a deletion cannot be used to erase the fact that a
    ///   deletion happened, or any other thing Kingdom itself recorded;
    /// - **a tool call still running** (`outcome` is `None`), because the
    ///   agent has already sent that call and is waiting on its result --
    ///   cutting it from the transcript would not stop the call, it would only
    ///   make the log deny that the model is doing anything at all.
    ///
    /// A deleted call that shared a [`ToolCall::batch`] with others hands its
    /// [`ToolCall::narration`] and [`ToolCall::reasoning`] on to the next
    /// surviving call in that batch rather than losing them. Both belong to
    /// the *reply* that produced the batch, not to whichever one of its calls
    /// happens to carry them, and the reply is not gone just because one call
    /// in it was.
    pub fn delete_entry(&mut self, index: usize) -> Result<(), String> {
        match self.transcript.get(index) {
            None => return Err("That is no longer in the transcript.".to_string()),
            Some(Entry::Note(_)) => {
                return Err(
                    "A note the factory left about the conversation cannot be removed.".to_string(),
                )
            }
            Some(Entry::Tool(tool_call)) if tool_call.outcome.is_none() => {
                return Err("That call is still running and cannot be removed yet.".to_string())
            }
            Some(Entry::Message(_) | Entry::Tool(_)) => {}
        }

        let removed = self.transcript.remove(index);
        let description = match &removed {
            Entry::Message(message) => match message.speaker {
                Speaker::User => "a message you sent",
                Speaker::Assistant => "a message the agent sent",
            }
            .to_string(),
            Entry::Tool(tool_call) => {
                if let Some(batch) = tool_call.batch.clone() {
                    if let Some(sibling) =
                        self.transcript[index..]
                            .iter_mut()
                            .find_map(|entry| match entry {
                                Entry::Tool(t) if t.batch.as_deref() == Some(batch.as_str()) => {
                                    Some(t)
                                }
                                _ => None,
                            })
                    {
                        if sibling.narration.is_none() {
                            sibling.narration = tool_call.narration.clone();
                        }
                        if sibling.reasoning.is_none() {
                            sibling.reasoning = tool_call.reasoning.clone();
                        }
                    }
                }
                format!("a {} call", tool_call.tool)
            }
            Entry::Note(_) => unreachable!("refused above"),
        };
        self.note(
            NoteKind::Deleted,
            format!("You removed {description} from the record."),
        );
        Ok(())
    }

    /// Sets words aside to be heard when the agent next comes up for air.
    ///
    /// Returns the id naming them, which is how [`Plan::unqueue`] finds them
    /// again. The id is derived from the plan and the queue's length rather
    /// than from a random source, because this crate compiles to wasm and must
    /// not reach for one -- and it only has to be unique among the handful of
    /// messages waiting on *this* plan at *this* moment, which it is: a message
    /// only leaves the queue by being heard or withdrawn, and both are
    /// server-side under the kingdom lock.
    pub fn queue(&mut self, body: impl Into<String>) -> String {
        let at = Timestamp::now();
        let id = format!(
            "{}-{}-{}",
            self.id.as_str(),
            self.queued.len(),
            at.map(|Timestamp(ms)| ms).unwrap_or_default()
        );
        self.queued.push(QueuedMessage {
            id: id.clone(),
            body: body.into(),
            at,
        });
        id
    }

    /// Moves everything queued into the transcript, oldest first, and returns
    /// how many moved.
    ///
    /// The entries are stamped *now* rather than carrying the time they were
    /// queued, because now is when they entered the log -- which is the rule
    /// [`Message::new`] exists to enforce. The moment they were spoken is not
    /// lost: it stays on the [`QueuedMessage`] until this call, which is what
    /// the conversation shows while they wait.
    pub fn hear_queued(&mut self) -> usize {
        let heard = std::mem::take(&mut self.queued);
        let count = heard.len();
        for message in heard {
            self.say(Speaker::User, message.body);
        }
        count
    }

    /// Withdraws queued words before anyone has heard them.
    ///
    /// False when there is no such message, which is not an error: the caller
    /// raced [`Plan::hear_queued`] and lost, so the words are already in the
    /// transcript and withdrawing them would mean editing a conversation that
    /// has happened. The caller should say so rather than swallow it.
    pub fn unqueue(&mut self, id: &str) -> bool {
        let before = self.queued.len();
        self.queued.retain(|message| message.id != id);
        self.queued.len() != before
    }

    /// Puts a plan to the user, replacing whatever was standing before it.
    ///
    /// Replacing rather than accumulating is the point: there is one question
    /// on the table at a time. A revised proposal supersedes the one it
    /// revises, and the superseded version is not lost -- the tool call that
    /// made it is still in the transcript, which is where the history of a plan
    /// lives.
    ///
    /// The proposal also **names the plan**. Until it proposes, a plan is
    /// labelled with the opening request's first clause, which is a placeholder;
    /// the headline the model put to the user is the first name the work
    /// actually has. Renaming here rather than at the call site means a plan's
    /// name and its standing proposal cannot drift apart, and a revised
    /// proposal retitles for free.
    ///
    /// [`Plan::slug`] is left alone: the branch is already cut on disk under it,
    /// and renaming a branch mid-flight is its own decision.
    ///
    /// The body being replaced is carried onto the new proposal as
    /// [`Proposal::revises`], which is what lets the view show a revision
    /// against the plan the user actually annotated. Taking the old proposal
    /// rather than overwriting it also drops its notes, which is right: a note
    /// this revision answers is no longer pending, and the request that carried
    /// it is in the transcript.
    pub fn propose(&mut self, title: impl Into<String>, body: impl Into<String>) {
        let previous = self.proposal.take().map(|p| p.body);
        let mut proposal = Proposal::put(title, body);
        proposal.revises = previous;
        self.title = proposal.title.clone();
        self.proposal = Some(proposal);
    }

    /// The user writes a note against one part of the standing proposal.
    ///
    /// Returns the note's id, or `None` when there is nothing standing to
    /// annotate -- a stale tab, or a proposal the agent has revised since the
    /// browser drew it. The caller reports that rather than swallowing it: a
    /// note silently written onto nothing is one the user believes he has made.
    ///
    /// Only ever the *standing* proposal. Annotating an approved one would be
    /// marking up work already under way, which is a different act with a
    /// different answer -- speaking to the plan.
    pub fn annotate(
        &mut self,
        line: usize,
        quote: impl Into<String>,
        body: impl Into<String>,
    ) -> Option<String> {
        // The same three conditions `standing_proposal` reads, asked here
        // because that returns a shared borrow and this needs a unique one.
        if self.permissions.is_full() || self.status != PlanStatus::AwaitingReview {
            return None;
        }
        let proposal = self.proposal.as_mut().filter(|p| !p.approved)?;

        let at = Timestamp::now();
        let id = format!(
            "{}-note-{}-{}",
            self.id.as_str(),
            proposal.notes.len(),
            at.map(|Timestamp(ms)| ms).unwrap_or_default()
        );
        proposal.notes.push(ProposalNote {
            id: id.clone(),
            line,
            quote: quote.into(),
            body: body.into(),
            at,
        });
        Some(id)
    }

    /// Takes a note back before the agent has been told of it.
    ///
    /// False when there is no such note, which the caller should report for the
    /// same reason [`Plan::unqueue`] does: it means the note has already been
    /// sent, and quietly doing nothing would leave the user believing he had
    /// withdrawn something the model is about to read.
    pub fn unannotate(&mut self, id: &str) -> bool {
        let Some(proposal) = self.proposal.as_mut() else {
            return false;
        };
        let before = proposal.notes.len();
        proposal.notes.retain(|note| note.id != id);
        proposal.notes.len() != before
    }

    /// Empties the margin, for the moment the notes are put to the agent.
    ///
    /// Draining rather than reading is deliberate: the one way notes leave a
    /// proposal is by being sent, so there is no path that composes the message
    /// and then leaves the notes standing to be sent a second time.
    pub fn take_notes(&mut self) -> Vec<ProposalNote> {
        self.proposal
            .as_mut()
            .map(|p| std::mem::take(&mut p.notes))
            .unwrap_or_default()
    }

    /// What the user has written in the margin and not yet sent.
    pub fn notes(&self) -> &[ProposalNote] {
        self.proposal.as_ref().map_or(&[], |p| &p.notes)
    }

    /// The user writes a note against one line of one file.
    ///
    /// The sibling of [`Plan::annotate`], and it differs in exactly one way:
    /// there is no standing proposal to check. These notes are written against
    /// work in progress, so the only state that can refuse one is a *settled*
    /// plan -- its workspace has been cleared from disk, so the file the note
    /// names is gone and there is nothing to change in answer to it.
    ///
    /// Returns the note's id, or `None` when the plan is settled. The caller
    /// reports that rather than swallowing it, for the reason [`Plan::annotate`]
    /// does: a note silently written onto nothing is one the user believes he
    /// has made.
    pub fn annotate_file(
        &mut self,
        path: impl Into<String>,
        line: u32,
        side: NoteSide,
        quote: impl Into<String>,
        body: impl Into<String>,
    ) -> Option<String> {
        if self.status.is_settled() {
            return None;
        }

        let at = Timestamp::now();
        let id = format!(
            "{}-line-{}-{}",
            self.id.as_str(),
            self.review_notes.len(),
            at.map(|Timestamp(ms)| ms).unwrap_or_default()
        );
        self.review_notes.push(ReviewNote {
            id: id.clone(),
            path: path.into(),
            line,
            side,
            quote: quote.into(),
            body: body.into(),
            at,
        });
        Some(id)
    }

    /// Takes a line note back before the agent has been told of it.
    ///
    /// False when there is no such note, which the caller should report for the
    /// same reason [`Plan::unannotate`] does: it means the review has already
    /// been sent, and quietly doing nothing would leave the user believing he
    /// had withdrawn something the model is about to read.
    pub fn unannotate_file(&mut self, id: &str) -> bool {
        let before = self.review_notes.len();
        self.review_notes.retain(|note| note.id != id);
        self.review_notes.len() != before
    }

    /// Empties the review, for the moment it is put to the agent.
    ///
    /// Draining rather than reading, exactly as [`Plan::take_notes`] is: the
    /// one way these leave a plan is by being sent, so there is no path that
    /// composes the request and then leaves the notes standing to be sent a
    /// second time.
    pub fn take_review_notes(&mut self) -> Vec<ReviewNote> {
        std::mem::take(&mut self.review_notes)
    }

    /// What the user has written against lines of code and not yet sent.
    pub fn review_notes(&self) -> &[ReviewNote] {
        &self.review_notes
    }

    /// The user accepts the standing proposal, and the model gains its tools.
    ///
    /// The single door from proposing to working, so a plan cannot end up with
    /// `Permissions::Full` and no accepted proposal to answer for it. Returns
    /// false when nothing was standing, which the caller must report rather
    /// than swallow: granting authority on a question that is no longer being
    /// asked is exactly the mistake worth being loud about.
    pub fn approve(&mut self) -> bool {
        match &mut self.proposal {
            Some(proposal) => {
                proposal.approved = true;
                self.permissions = Permissions::Full;
                true
            }
            None => false,
        }
    }

    /// Clears a proposal the user has not accepted.
    ///
    /// Called when they set one aside, and again whenever the model speaks --
    /// see [`Plan::standing_proposal`] for why the second case matters. An
    /// *approved* proposal is deliberately untouched: it is no longer a
    /// question, it is the work in progress.
    pub fn set_aside_proposal(&mut self) {
        if self.proposal.as_ref().is_some_and(|p| !p.approved) {
            self.proposal = None;
        }
    }

    /// The proposal awaiting the user's word, if there is one.
    ///
    /// The single reader behind the conversation view's card, so "is there a
    /// decision to make here?" is answered the same way everywhere. Three
    /// conditions, and each rules out a card that would be wrong rather than
    /// merely redundant: a proposal already accepted is the work in progress
    /// and not a question; a plan that already has full permissions has nothing
    /// left to grant; and a plan still drafting may be in the middle of
    /// revising the very proposal being looked at.
    pub fn standing_proposal(&self) -> Option<&Proposal> {
        if self.permissions.is_full() || self.status != PlanStatus::AwaitingReview {
            return None;
        }
        self.proposal.as_ref().filter(|p| !p.approved)
    }

    /// The proposal the model is carrying out, if the user accepted one.
    ///
    /// What the conversation header names while the work is under way, and what
    /// tells the system prompt to remind the model whose plan it is following.
    pub fn approved_proposal(&self) -> Option<&Proposal> {
        self.proposal.as_ref().filter(|p| p.approved)
    }

    /// The question this plan has stopped to ask, if one is still standing.
    ///
    /// A single reader, for the same reason [`Plan::standing_proposal`] is one:
    /// the browser draws a question instead of a deed and the rail badges the
    /// plan for it, and two answers to "is there a question here?" is how those
    /// come to disagree.
    ///
    /// In flight is the whole test. Once answered the call carries an outcome
    /// and is ordinary history, which is what stops the user being asked the
    /// same thing twice.
    pub fn open_question(&self) -> Option<&ToolCall> {
        self.transcript.iter().rev().find_map(|e| match e {
            Entry::Tool(d) if d.tool == ASK_USER_QUESTION && d.in_flight() => Some(d),
            _ => None,
        })
    }

    /// When anything last happened in this plan, of any kind.
    ///
    /// Words spoken, a deed settling, one of Kingdom's own notices -- all of
    /// them count, and that is the point. The question the rail asks with this
    /// is *has this agent gone quiet?*, and a plan grinding through a build has
    /// not gone quiet even though nobody has said anything for ten minutes.
    ///
    /// The **maximum** rather than the last entry that carries a stamp, because
    /// position in the log and time do not agree. An entry is stamped when it
    /// is appended, but a deed is dated by [`Entry::at`] from when it *settled*
    /// -- so a batch of parallel deeds finishes in an order that has nothing to
    /// do with the order it was written down in, and reading the last one would
    /// report a plan as older than it is.
    ///
    /// `None` for a plan whose log predates timing entirely. The rail renders
    /// that as silence: no number at all is the right rendering of "not known",
    /// where any number would be a claim.
    pub fn last_activity(&self) -> Option<Timestamp> {
        self.transcript.iter().rev().filter_map(Entry::at).max()
    }

    /// What this plan wants of the user, if anything.
    ///
    /// The one place "does this need me?" is decided, and the reason it is here
    /// rather than in the rail is that three surfaces ask it: the rail's badge,
    /// the conversation's header, and [`Plan::pulse`], which carries the answer to
    /// every open browser. A rail that decided this for itself would disagree
    /// with the conversation the moment either changed.
    ///
    /// A question outranks a proposal because it is the narrower interruption:
    /// a parked question is holding a turn open, where a proposal has already
    /// ended one. In practice both cannot stand at once -- `propose_plan` ends
    /// the turn -- but ranking them is cheaper than relying on that.
    ///
    /// Never for a subagent. A subagent reports to the model that sent it and
    /// nothing about it is ever put to the user, which is the same rule
    /// the rail's own filter keeps.
    pub fn wants_attention(&self) -> Option<Attention> {
        if self.is_subagent() {
            return None;
        }
        if self.open_question().is_some() {
            return Some(Attention::Question);
        }
        if self.standing_review().is_some() {
            return Some(Attention::Report);
        }
        self.standing_proposal().map(|_| Attention::Proposal)
    }

    /// This plan as the rail needs it: what it is, what it is doing, and what
    /// it wants.
    ///
    /// See [`PlanPulse`] for why the kingdom-wide channel carries this rather
    /// than the plan itself.
    pub fn pulse(&self) -> PlanPulse {
        PlanPulse {
            id: self.id.clone(),
            city: self.city.clone(),
            title: self.title.clone(),
            status: self.status,
            working_on: self.working_on.clone(),
            permissions: self.permissions,
            needs: self.wants_attention(),
            is_subagent: self.is_subagent(),
            last_activity: self.last_activity(),
        }
    }

    /// Just the messages, in order.
    ///
    /// What the user and the model *said*, with tool calls and Kingdom's own
    /// notices both left out. Useful for questions about the conversation --
    /// "has the model replied yet?" -- rather than for building a request.
    /// [`Plan::turns`] is what a model is handed.
    pub fn messages(&self) -> impl Iterator<Item = &Message> {
        self.transcript.iter().filter_map(|e| match e {
            Entry::Message(u) => Some(u),
            Entry::Note(_) | Entry::Tool(_) => None,
        })
    }

    /// Everything addressed to a model, in order: what was said and what was
    /// done, interleaved exactly as it happened.
    ///
    /// The single doorway between a plan's log and anything that talks to a
    /// model. Because it yields [`Turn`] rather than [`Entry`], a caller
    /// downstream of it *cannot* forward a note by accident -- the exclusion is
    /// the type, not a filter each caller has to remember.
    ///
    /// Order is the point, and is why this is not two separate iterators: a
    /// provider rebuilding the conversation must see a tool call before its
    /// result and both before the words that followed them, or the model is
    /// handed a history that never happened.
    pub fn turns(&self) -> impl Iterator<Item = Turn> + '_ {
        self.transcript.iter().filter_map(|e| match e {
            Entry::Message(u) => Some(Turn::Message(u.clone())),
            Entry::Tool(d) => Some(Turn::Tool(d.clone())),
            Entry::Note(_) => None,
        })
    }

    /// This plan as a browser should receive it.
    ///
    /// The one boundary between server state and a watching conversation, and
    /// the reason it exists is bandwidth rather than secrecy. `events.rs` is
    /// deliberate about the wire carrying whole plans, and that decision is
    /// what makes reconnection free -- but it also means a plan's every byte is
    /// re-sent, re-parsed and re-cloned on every round of every turn. On a real
    /// kingdom that was 2.3 MB per push, and 41% of it was
    /// [`Reasoning::opaque`], which nothing in the UI has ever drawn.
    ///
    /// So this drops exactly that and nothing else. It is *not* a general
    /// "trim what a plan carries on the wire": everything the conversation renders
    /// is still here, including the thinking's prose and the images a deed left
    /// behind, and a browser handed this can still draw the whole conversation.
    ///
    /// **Never on the way to disk, and never on the way to a model.** The
    /// opaque half must survive both round trips byte for byte; see
    /// [`Reasoning::without_opaque`] for what is lost when it does not.
    pub fn for_wire(&self) -> Self {
        let mut plan = self.clone();
        for entry in &mut plan.transcript {
            if let Entry::Tool(tool_call) = entry {
                tool_call.reasoning = tool_call.reasoning.take().map(Reasoning::without_opaque);
            }
        }
        plan
    }

    /// This plan without its log, for a list of many plans.
    ///
    /// Calls still in flight are kept: a card says how long one has been
    /// running, and an unanswered question is one. The log is never cloned,
    /// because this runs over every plan while the server's lock is held.
    pub fn listed(&self) -> Self {
        Self {
            id: self.id.clone(),
            city: self.city.clone(),
            title: self.title.clone(),
            slug: self.slug.clone(),
            summary: self.summary.clone(),
            prompt: self.prompt.clone(),
            model: self.model.clone(),
            effort: self.effort,
            transcript: self
                .transcript
                .iter()
                .filter_map(|e| match e {
                    Entry::Tool(t) if t.in_flight() => Some(Entry::Tool(ToolCall {
                        reasoning: None,
                        ..t.clone()
                    })),
                    _ => None,
                })
                .collect(),
            log_omitted: true,
            status: self.status,
            outcome: self.outcome.clone(),
            workspace: self.workspace.clone(),
            isolation: self.isolation,
            mounts: self.mounts.clone(),
            ports: self.ports.clone(),
            shared_services: self.shared_services.clone(),
            working_on: self.working_on.clone(),
            queued: self.queued.clone(),
            spawned_by: self.spawned_by.clone(),
            managed_by: self.managed_by.clone(),
            discusses: self.discusses.clone(),
            permissions: self.permissions,
            proposal: self.proposal.clone(),
            context: self.context,
            review_notes: self.review_notes.clone(),
            pr_review: self.pr_review.clone(),
            pr_discussion: self.pr_discussion.clone(),
            pr_discussion_new: self.pr_discussion_new.clone(),
        }
    }

    /// Records a tool call as begun, before it has run.
    ///
    /// Written down *before* the work rather than after it, so the conversation
    /// can show a command while it is still running. A tool call recorded only
    /// on completion would make a five-minute build look like five minutes of
    /// an agent doing nothing at all, which is the exact question this product
    /// exists to answer.
    pub fn begin_tool_call(&mut self, tool_call: ToolCall) {
        self.transcript.push(Entry::Tool(tool_call));
    }

    /// Settles a tool call that was begun earlier.
    ///
    /// Returns false if there is no such call still in flight, which the caller
    /// should treat as a bug rather than ignore: it means a result arrived for
    /// something never recorded as started, and the log the user reads is
    /// missing an event the model believes happened.
    pub fn settle_tool_call(&mut self, id: &str, outcome: ToolOutcome) -> bool {
        self.close_tool_call(id, outcome, Timestamp::now())
    }

    /// Settles a call whose end time is not known.
    ///
    /// The one caller is `store::reconcile`, closing a call the server died
    /// during. It reaches for this rather than [`Plan::settle_tool_call`]
    /// because *now* is the moment the server came back, not the moment the
    /// work stopped: stamping it would report the length of the outage as the
    /// length of the command, and a plan interrupted overnight would read as a
    /// nine-hour `cargo build`.
    pub fn settle_tool_call_at_an_unknown_time(&mut self, id: &str, outcome: ToolOutcome) -> bool {
        self.close_tool_call(id, outcome, None)
    }

    /// Puts a settled call back in flight, because its work is going on after
    /// all. Returns false if there is no such call to reopen.
    pub fn reopen_tool_call(&mut self, id: &str) -> bool {
        for entry in self.transcript.iter_mut().rev() {
            if let Entry::Tool(tool_call) = entry {
                if tool_call.id == id && !tool_call.in_flight() {
                    tool_call.outcome = None;
                    tool_call.settled_at = None;
                    return true;
                }
            }
        }
        false
    }

    fn close_tool_call(&mut self, id: &str, outcome: ToolOutcome, at: Option<Timestamp>) -> bool {
        for entry in self.transcript.iter_mut().rev() {
            if let Entry::Tool(tool_call) = entry {
                if tool_call.id == id && tool_call.in_flight() {
                    tool_call.outcome = Some(outcome);
                    tool_call.settled_at = at;
                    return true;
                }
            }
        }
        false
    }
}

/// The slug a prompt will produce, before there is a [`Plan`] to ask.
///
/// Exists because of an ordering knot: the branch is named from the slug, but a
/// plan cannot be built until its workspace -- and therefore its branch --
/// exists. Rather than let the caller derive the name its own way and hope it
/// matches, both it and [`Plan::opened`] go through here.
pub fn slug_for_prompt(prompt: &str) -> String {
    crate::naming::slugify(&title_from_prompt(prompt))
}

/// A first-line title for a freshly opened plan, before the model has proposed
/// a better one. Keeps the sidebar readable during the seconds a draft takes.
pub fn title_from_prompt(prompt: &str) -> String {
    let trimmed = prompt.trim();
    if trimmed.chars().count() <= 60 {
        return trimmed.to_string();
    }
    let cut: String = trimmed.chars().take(57).collect();
    // Break on a word boundary so the ellipsis does not land mid-word.
    match cut.rsplit_once(' ') {
        Some((head, _)) if head.chars().count() > 20 => format!("{head}…"),
        _ => format!("{cut}…"),
    }
}

#[cfg(test)]
mod proposal_tests {
    use super::*;
    use crate::*;

    fn proposing() -> Plan {
        let mut plan = Plan::opened(
            PlanId::new("plan-1"),
            CityId::new("c1"),
            "Fix the parser",
            &ModelChoice::new("mock", None),
            Workspace::in_place("/dev/testburg"),
            Isolation::Shared,
        );
        plan.propose("Fix the off-by-one", "Change `lex.rs` line 42.");
        plan.status = PlanStatus::AwaitingReview;
        plan
    }

    /// The whole of the standing-proposal state machine, in the order a plan
    /// actually moves through it.
    ///
    /// Every branch here is one the conversation view renders, and getting any
    /// of them wrong shows the user a button that lies. The last is the subtle
    /// one: a proposal the user has *not* accepted is cleared when the model
    /// speaks
    /// again, because otherwise a plan that proposed, was asked a question, and
    /// answered it in prose would still be offering to start work the
    /// conversation had already moved past. An accepted proposal survives that,
    /// because it is no longer a question -- it is the work in progress, and
    /// the header names it for the rest of the plan's life.
    #[test]
    fn a_proposal_stands_until_it_is_accepted_or_superseded() {
        let mut plan = proposing();
        assert!(
            plan.standing_proposal().is_some(),
            "a fresh proposal awaiting review is the question on the table"
        );

        // Still drafting means the model may be mid-revision: nothing to
        // decide on yet.
        plan.status = PlanStatus::Drafting;
        assert!(plan.standing_proposal().is_none());
        plan.status = PlanStatus::AwaitingReview;

        // The user accepts. The question is settled and the tools are granted.
        assert!(plan.approve(), "there was a proposal to accept");
        assert_eq!(plan.permissions, Permissions::Full);
        assert!(
            plan.standing_proposal().is_none(),
            "an accepted proposal is the work, not a decision to make"
        );
        assert!(plan.approved_proposal().is_some());

        // Speaking does not revoke work already approved.
        plan.set_aside_proposal();
        assert!(
            plan.approved_proposal().is_some(),
            "the plan being carried out must survive the model speaking"
        );

        // An unapproved one does not survive it.
        let mut fresh = proposing();
        fresh.set_aside_proposal();
        assert!(
            fresh.proposal.is_none(),
            "an unaccepted proposal is superseded when the model speaks again"
        );
        assert_eq!(
            fresh.permissions,
            Permissions::Propose,
            "setting a proposal aside must not hand over the tools"
        );
        assert!(
            !fresh.approve(),
            "approving nothing must be reported, not silently granted"
        );
        assert_eq!(fresh.permissions, Permissions::Propose);
    }

    /// A proposal names the plan.
    ///
    /// The regression this pins is the rail: before, a plan kept whatever the
    /// opening request was truncated to, while the name the user actually read
    /// on the proposal card was never used. The branch is deliberately not
    /// renamed with it -- it is already cut on disk.
    #[test]
    fn a_proposal_retitles_the_plan_but_not_its_branch() {
        let mut plan = proposing();
        assert_eq!(plan.title, "Fix the off-by-one");
        assert_eq!(plan.slug, naming::slugify("Fix the parser"));

        plan.propose("Rewrite the lexer instead", "Bigger than it looked.");
        assert_eq!(
            plan.title, "Rewrite the lexer instead",
            "a revised proposal renames the plan too"
        );
        assert_eq!(
            plan.slug,
            naming::slugify("Fix the parser"),
            "the branch is already cut and must not drift"
        );
    }

    /// A plan recorded before proposals existed keeps the tools it was drafted
    /// with. The opposite default would strand every plan already on disk: no
    /// proposal to accept, and no `patch` to make one with.
    #[test]
    fn a_plan_recorded_before_proposals_still_has_its_tools() {
        let before_proposals = r#"{
            "id": "plan-1",
            "city": "c1",
            "title": "Old work",
            "summary": "",
            "prompt": "Do the thing",
            "model": "mock",
            "effort": null,
            "transcript": [],
            "status": "AwaitingReview",
            "workspace": {
                "mode": "InPlace",
                "path": "/dev/testburg",
                "branch": null,
                "id": null
            },
            "working_on": null
        }"#;

        let plan: Plan =
            serde_json::from_str(before_proposals).expect("an older plan record must still load");

        assert_eq!(plan.permissions, Permissions::Full);
        assert!(plan.proposal.is_none());
        assert!(
            plan.standing_proposal().is_none(),
            "an old plan must not sprout a proposal card it can never satisfy"
        );
    }

    /// The margin: written on, withdrawn from, and drained exactly once.
    ///
    /// The draining half is the one that matters. Notes leave a proposal only
    /// by being sent, so if `take_notes` left them standing, the next send would
    /// put the same objections to the agent a second time -- and the user would
    /// have no way to tell that from the agent ignoring them.
    #[test]
    fn notes_gather_in_the_margin_and_leave_it_only_once() {
        let mut plan = proposing();

        let first = plan
            .annotate(1, "# Fix the off-by-one", "Call it what it is.")
            .expect("a standing proposal can be annotated");
        let second = plan
            .annotate(
                3,
                "Change `lex.rs` line 42.",
                "Which line, in today's file?",
            )
            .expect("more than one note may stand at a time");
        assert_ne!(first, second, "each note is separately withdrawable");
        assert_eq!(plan.notes().len(), 2);

        assert!(plan.unannotate(&first));
        assert!(
            !plan.unannotate(&first),
            "withdrawing a note twice must be reported, not silently accepted"
        );
        assert_eq!(plan.notes().len(), 1);

        let sent = plan.take_notes();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].quote, "Change `lex.rs` line 42.");
        assert!(
            plan.notes().is_empty(),
            "sending the notes empties the margin, so nothing is put twice"
        );
    }

    /// A note is only ever written on the question actually on the table.
    ///
    /// Each branch is a stale tab: the user left a card open and something moved
    /// underneath it. Writing the note anyway would leave him believing he had
    /// objected to work that is already under way.
    #[test]
    fn there_is_nothing_to_annotate_unless_a_proposal_stands() {
        let mut nothing = Plan::opened(
            PlanId::new("plan-2"),
            CityId::new("c1"),
            "Fix the parser",
            &ModelChoice::new("mock", None),
            Workspace::in_place("/dev/testburg"),
            Isolation::Shared,
        );
        assert!(
            nothing.annotate(1, "anything", "a note").is_none(),
            "a plan with no proposal has nothing to write against"
        );

        let mut drafting = proposing();
        drafting.status = PlanStatus::Drafting;
        assert!(
            drafting.annotate(1, "anything", "a note").is_none(),
            "the agent may be mid-revision of the very block being annotated"
        );

        let mut approved = proposing();
        assert!(approved.approve());
        assert!(
            approved.annotate(1, "anything", "a note").is_none(),
            "marking up approved work is speaking to the plan, not annotating it"
        );
    }

    /// A revision remembers what it revised, and forgets what it answered.
    ///
    /// `revises` is the whole basis of the diff view, and it is written in
    /// exactly one place. The forgetting half is the other guarantee: a note the
    /// agent has now answered must not still be standing in the margin of the
    /// answer, waiting to be sent back a second time.
    #[test]
    fn a_revision_remembers_the_plan_it_replaces() {
        let mut plan = proposing();
        assert!(
            plan.proposal.as_ref().unwrap().revises.is_none(),
            "a first proposal has nothing to be read against"
        );

        plan.annotate(3, "Change `lex.rs` line 42.", "Which line?")
            .expect("a standing proposal can be annotated");

        plan.propose("Fix the off-by-one", "Change `lex.rs` line 43.");

        let revised = plan.proposal.as_ref().unwrap();
        assert_eq!(
            revised.revises.as_deref(),
            Some("Change `lex.rs` line 42."),
            "the body being replaced is carried forward for the diff"
        );
        assert!(
            revised.notes.is_empty(),
            "a note this revision answers is no longer pending"
        );

        let changes = revised.changes().expect("a revision can be read as a diff");
        assert!(
            !proposal::unchanged(&changes),
            "a revision that moved a line must read as having moved it"
        );
    }

    /// A proposal recorded before the margin existed still loads.
    ///
    /// The same guarantee `#[serde(default)]` gives everywhere else in this
    /// file, pinned on the two fields added last -- a record on disk that failed
    /// to load is a plan the user has lost, and disk cannot tell us again.
    #[test]
    fn a_proposal_recorded_before_notes_existed_still_loads() {
        let before_notes = r#"{
            "title": "Fix the off-by-one",
            "body": "Change `lex.rs` line 42.",
            "at": 1700000000000,
            "approved": false
        }"#;

        let proposal: Proposal =
            serde_json::from_str(before_notes).expect("an older proposal must still load");

        assert!(proposal.notes.is_empty());
        assert!(
            proposal.revises.is_none(),
            "an older proposal has no predecessor recorded, so it shows no diff"
        );
        assert!(proposal.changes().is_none());
    }
}

/// Notes written against lines of code, which is a different act from writing
/// in a plan's margin and outlives the proposal that margin belongs to.
#[cfg(test)]
mod review_note_tests {
    use super::*;

    fn working() -> Plan {
        Plan::opened(
            PlanId::new("plan-1"),
            CityId::new("c1"),
            "Fix the parser",
            &ModelChoice::new("mock", None),
            Workspace::in_place("/dev/testburg"),
            Isolation::Shared,
        )
    }

    /// The exact analogue of `a_note_is_not_a_turn_until_it_is_sent`, and the
    /// one test that keeps a private second thought out of a model's context.
    ///
    /// `Plan::turns` is the single doorway between a plan's log and anything
    /// that talks to a model. A review note reaching it would put the user's
    /// half-formed objection to the agent while he was still deciding whether
    /// to make it.
    #[test]
    fn a_line_note_is_not_a_turn_until_it_is_sent() {
        let mut plan = working();

        let before = plan.turns().count();
        plan.annotate_file(
            "src/lex.rs",
            42,
            NoteSide::Working,
            "let n = i + 1;",
            "This is the off-by-one.",
        )
        .expect("a plan in play can be annotated");

        assert_eq!(
            plan.turns().count(),
            before,
            "a note against a line is not yet addressed to anyone"
        );
        assert!(
            !plan.turns().any(|t| matches!(&t, Turn::Message(m)
                if m.body.contains("off-by-one"))),
            "the note's text must not reach a model before it is sent"
        );
    }

    /// What separates these from `ProposalNote`, and the reason they live on the
    /// plan rather than on the proposal.
    ///
    /// Reviewing what the agent has *built* is the case they exist for, and by
    /// then the proposal has been accepted -- or set aside. Either clearing the
    /// review would throw away work the user has done, at the exact moment he
    /// most wants it.
    #[test]
    fn a_review_outlives_the_proposal_it_was_written_beside() {
        let mut plan = working();
        plan.propose("Fix it", "# Fix it\n\nChange `lex.rs`.");
        plan.status = PlanStatus::AwaitingReview;
        plan.annotate_file("src/lex.rs", 42, NoteSide::Working, "let n = i;", "Wrong.")
            .expect("annotatable");

        plan.approve();
        assert_eq!(
            plan.review_notes().len(),
            1,
            "approving a plan must not discard the user's review of its code"
        );

        // And the other ending: a proposal cleared away takes its own margin
        // with it (`Proposal::notes`) and leaves this alone.
        let mut aside = working();
        aside.propose("Fix it", "# Fix it\n\nChange `lex.rs`.");
        aside.status = PlanStatus::AwaitingReview;
        aside
            .annotate_file("src/lex.rs", 1, NoteSide::Working, "a", "b")
            .expect("annotatable");
        aside.set_aside_proposal();
        assert_eq!(aside.review_notes().len(), 1);
    }

    /// A settled plan's workspace has been cleared from disk, so the file a
    /// note would name is gone. Refused rather than recorded: a note written
    /// onto nothing is one the user believes he has made.
    #[test]
    fn a_settled_plan_has_no_code_left_to_annotate() {
        for status in [PlanStatus::Merged, PlanStatus::Archived] {
            let mut plan = working();
            plan.status = status;
            assert!(
                plan.annotate_file("src/lex.rs", 1, NoteSide::Working, "a", "b")
                    .is_none(),
                "{status:?} has no workspace to read line 1 of"
            );
            assert!(plan.review_notes().is_empty());
        }

        // Every state still in play takes one, including Failed -- a plan that
        // failed is exactly one the user may want to write against.
        for status in [
            PlanStatus::Drafting,
            PlanStatus::AwaitingReview,
            PlanStatus::Failed,
        ] {
            let mut plan = working();
            plan.status = status;
            assert!(
                plan.annotate_file("src/lex.rs", 1, NoteSide::Working, "a", "b")
                    .is_some(),
                "{status:?} is still in play"
            );
        }
    }

    /// Withdrawing reports whether it found anything, and draining empties.
    ///
    /// Both halves are the caller's cue: a withdrawal that found nothing means
    /// the review has already gone to the agent, and saying so is the whole
    /// point -- `unqueue` and `unannotate` lose the same race the same way.
    #[test]
    fn a_note_can_be_taken_back_and_the_review_is_drained_once() {
        let mut plan = working();
        let id = plan
            .annotate_file("src/lex.rs", 42, NoteSide::Working, "let n = i;", "Wrong.")
            .expect("annotatable");
        plan.annotate_file("src/main.rs", 7, NoteSide::Base, "gone()", "Why?")
            .expect("annotatable");

        assert!(plan.unannotate_file(&id), "a standing note is withdrawable");
        assert!(
            !plan.unannotate_file(&id),
            "withdrawing it twice must report the miss rather than shrug"
        );

        let taken = plan.take_review_notes();
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].side, NoteSide::Base);
        assert!(
            plan.review_notes().is_empty(),
            "draining leaves nothing to be sent a second time"
        );
    }

    /// A plan recorded before line review existed must still load. Written as
    /// literal JSON rather than by serialising a `Plan`, because the point is
    /// what is *absent* from a document already on disk.
    #[test]
    fn a_plan_recorded_before_line_review_still_loads() {
        let before = r#"{
            "id": "plan-old",
            "city": "c1",
            "title": "An older plan",
            "summary": "",
            "prompt": "Do the thing",
            "model": "mock",
            "effort": null,
            "transcript": [],
            "status": "AwaitingReview",
            "workspace": {
                "mode": "InPlace",
                "path": "/dev/testburg",
                "branch": null,
                "id": null
            },
            "working_on": null
        }"#;

        let plan: Plan = serde_json::from_str(before).expect("an older record must still load");
        assert!(plan.review_notes().is_empty());
        assert!(plan.pr_review.is_none(), "an older plan is not a review");
        assert!(!plan.is_review());
    }
}

#[cfg(test)]
mod pull_request_review_tests {
    use super::*;
    use crate::*;
    use crate::{PullRequestRef, Recommendation};

    fn review() -> Plan {
        let pr = PullRequestRef {
            number: 42,
            title: "Fix login".into(),
            url: "https://github.com/o/r/pull/42".into(),
            base: "main".into(),
            head: "fix-login".into(),
            head_sha: "0123456789".into(),
            remote: "origin".into(),
            from_fork: false,
            head_repository: None,
            maintainer_can_modify: false,
        };
        let workspace = Workspace {
            mode: WorkspaceMode::PullRequest(pr),
            path: "/dev/r/.kingdom/abc".into(),
            branch: Some("kingdom/pr-42-review".into()),
            id: Some("abc".into()),
            base: Some("main".into()),
            cut_at: None,
            upstream: None,
        };
        Plan::opened_for_review(
            PlanId::new("plan-7"),
            CityId::new("c1"),
            "Review #42: Fix login",
            "Review pull request #42",
            &ModelChoice::new("mock", None),
            workspace,
            Isolation::Shared,
        )
    }

    /// A review opens reading and stays reading: there is no proposal for it
    /// to make, so no approval can widen it.
    #[test]
    fn a_review_opens_under_its_own_remit_and_cannot_be_approved_into_work() {
        let mut plan = review();
        assert_eq!(plan.permissions, Permissions::Review);
        assert_eq!(plan.title, "Review #42: Fix login");
        assert!(plan.is_review());
        assert!(!plan.approve(), "nothing is standing to approve");
        assert_eq!(plan.permissions, Permissions::Review);
    }

    /// Findings handed back want the user's attention, under their own name,
    /// and stop wanting it while the agent revises them.
    #[test]
    fn findings_ask_for_the_user_until_the_agent_is_working_again() {
        let mut plan = review();
        plan.submit_review(
            "# Works",
            "# Works\n\nbody",
            Recommendation::Merge,
            Vec::new(),
        );
        assert_eq!(plan.wants_attention(), None, "still drafting");

        plan.status = PlanStatus::AwaitingReview;
        assert_eq!(plan.wants_attention(), Some(Attention::Report));
        assert_eq!(plan.standing_review().unwrap().revision, 1);
        assert!(plan.standing_proposal().is_none());

        plan.status = PlanStatus::Drafting;
        plan.submit_review("Revised", "# Revised", Recommendation::Changes, Vec::new());
        plan.status = PlanStatus::AwaitingReview;
        let latest = plan.standing_review().unwrap();
        assert_eq!(latest.revision, 2);
        assert_eq!(latest.recommendation, Recommendation::Changes);
    }

    /// A closed review reads as set aside, not as merged.
    #[test]
    fn a_closed_review_is_archived_and_says_nothing_was_posted() {
        let mut plan = review();
        let outcome = Outcome::Reviewed {
            number: 42,
            head: "0123456789".into(),
            patch: None,
        };
        assert!(outcome.summary().contains("Nothing was posted to GitHub"));
        plan.settle(outcome);
        assert_eq!(plan.status, PlanStatus::Archived);
    }

    /// A review round-trips through its record intact, workspace and all.
    #[test]
    fn a_review_survives_being_written_and_read_back() {
        let mut plan = review();
        plan.submit_review("Works", "# Works", Recommendation::Discuss, Vec::new());
        let back: Plan = serde_json::from_str(&serde_json::to_string(&plan).unwrap()).unwrap();
        assert_eq!(back, plan);
        assert_eq!(back.workspace.mode.label(), "pull request #42");
    }

    /// A fix plan is not a review: it proposes like any plan, and finishing it
    /// lands -- on GitHub -- rather than setting anything aside.
    #[test]
    fn a_fix_plan_is_an_ordinary_plan_that_lands_by_pushing() {
        let reviewing = review();
        let pr = reviewing.workspace.mode.pull_request().unwrap().clone();
        let mut workspace = reviewing.workspace.clone();
        workspace.mode = WorkspaceMode::PullRequestFix(pr);
        let mut plan = Plan::opened(
            PlanId::new("plan-8"),
            CityId::new("c1"),
            "Fix what the review found",
            &ModelChoice::new("mock", None),
            workspace,
            Isolation::Shared,
        );
        assert!(!plan.is_review(), "a fix is not a review");
        assert_eq!(plan.permissions, Permissions::Propose);
        assert_eq!(plan.workspace.mode.fixing().map(|p| p.number), Some(42));
        assert_eq!(plan.workspace.mode.label(), "fixing pull request #42");

        let outcome = Outcome::Pushed {
            number: 42,
            branch: "fix-login".into(),
            commit: "abcdef0123456".into(),
        };
        assert_eq!(outcome.summary(), "Pushed to fix-login on #42 as abcdef0.");
        plan.settle(outcome);
        assert_eq!(plan.status, PlanStatus::Merged);
    }
}

#[cfg(test)]
mod attention_tests {
    use super::*;
    use crate::*;

    fn plan() -> Plan {
        Plan::opened(
            PlanId::new("plan-1"),
            CityId::new("c1"),
            "Fix the parser",
            &ModelChoice::new("mock", None),
            Workspace::in_place("/dev/testburg"),
            Isolation::Shared,
        )
    }

    fn asking() -> ToolCall {
        ToolCall::started("q1", ASK_USER_QUESTION, serde_json::json!({}))
    }

    /// The fault this whole feature exists for: a plan parked on a question is
    /// still `Drafting`, so nothing about its *status* says the user is being
    /// waited on. The rail read the status and said "Drafting" -- the same word
    /// it uses for a plan happily running a build.
    #[test]
    fn a_parked_question_is_something_the_status_alone_cannot_say() {
        let mut plan = plan();
        plan.begin_tool_call(asking());

        assert_eq!(
            plan.status,
            PlanStatus::Drafting,
            "asking does not move a plan's status, which is exactly why \
             `wants_attention` is a separate question"
        );
        assert_eq!(plan.wants_attention(), Some(Attention::Question));
        assert!(plan.open_question().is_some());
    }

    /// Answered is history. The same call must stop demanding attention the
    /// instant it settles, or the badge outlives the question and the user goes
    /// looking for something that is no longer being asked.
    #[test]
    fn an_answered_question_wants_nothing() {
        let mut plan = plan();
        plan.begin_tool_call(asking());
        plan.settle_tool_call("q1", ToolOutcome::done("Left"));

        assert!(plan.open_question().is_none());
        assert_eq!(plan.wants_attention(), None);
    }

    /// A question outranks a proposal, and a proposal is still reported when
    /// there is no question. Both halves matter: the rail draws one badge, so
    /// the ranking is what decides which word it shows.
    #[test]
    fn a_question_outranks_a_proposal() {
        let mut plan = plan();
        plan.propose("Fix the off-by-one", "Change `lex.rs` line 42.");
        plan.status = PlanStatus::AwaitingReview;
        assert_eq!(plan.wants_attention(), Some(Attention::Proposal));

        plan.begin_tool_call(asking());
        assert_eq!(
            plan.wants_attention(),
            Some(Attention::Question),
            "a parked turn is the narrower interruption and is what the badge says"
        );
    }

    /// Nothing about a subagent is ever put to the user -- it reports to the
    /// model that sent it. The rail excludes them, so a subagent that somehow
    /// asked a question must not light up its parent's city either.
    #[test]
    fn a_subagent_never_asks_the_king_for_anything() {
        let parent = plan();
        let mut helper_plan = Plan::spawned(
            PlanId::new("plan-subagent"),
            &parent,
            "Read the parser",
            "call-1",
        );
        helper_plan.begin_tool_call(asking());

        assert!(
            helper_plan.open_question().is_some(),
            "the call is there; it is the *attention* that is withheld"
        );
        assert_eq!(helper_plan.wants_attention(), None);
    }

    /// A pulse carries what the rail draws, and the attention is computed from
    /// the plan rather than trusted from a field somebody has to remember to
    /// set.
    #[test]
    fn a_pulse_says_what_the_rail_needs_and_no_more() {
        let mut plan = plan();
        plan.working_on = Some("Waiting on you".into());
        plan.begin_tool_call(asking());

        let pulse = plan.pulse();
        assert_eq!(pulse.id, plan.id);
        assert_eq!(pulse.needs, Some(Attention::Question));
        assert_eq!(pulse.working_on.as_deref(), Some("Waiting on you"));
        assert_eq!(pulse.permissions, plan.permissions);
        assert!(!pulse.is_subagent);
    }

    /// The stage rides the pulse, because it is the one fact the rail badges a
    /// live plan with and the status cannot carry it.
    ///
    /// A plan is `Drafting` on both sides of an approval -- that is the whole
    /// reason the badge reads permissions -- so a pulse without this field
    /// would say precisely nothing had changed when the user granted his agent
    /// hands in another tab.
    #[test]
    fn a_pulse_carries_the_stage_across_an_approval() {
        let mut plan = plan();
        plan.propose("A plan", "What I would do");

        let before = plan.pulse();
        assert_eq!(before.permissions, Permissions::Propose);

        assert!(plan.approve());
        let after = plan.pulse();
        assert_eq!(after.permissions, Permissions::Full);
        assert_eq!(
            after.status, before.status,
            "the status is unmoved by an approval, which is exactly why the \
             stage has to travel on its own"
        );
        assert_ne!(
            after, before,
            "a pulse that compared equal here would be swallowed by the dedupe \
             in events.rs and the rail would never hear about the grant"
        );
    }

    /// The half that makes two sockets safe on one plan: a pulse touches only
    /// the fields it carries. If it replaced the plan, the rail's cheap channel
    /// would wipe the transcript the conversation's expensive one just delivered.
    #[test]
    fn applying_a_pulse_leaves_the_transcript_alone() {
        let mut kingdom = Kingdom::unopened();
        let mut plan = plan();
        plan.begin_tool_call(asking());
        kingdom.plans.push(plan.clone());

        let mut moved = plan.clone();
        moved.working_on = Some("bash: cargo test".into());
        moved.status = PlanStatus::AwaitingReview;
        // Granted elsewhere -- another tab, most likely. This channel is the
        // only thing that would ever say so about a plan whose conversation is shut.
        moved.permissions = Permissions::Full;

        assert!(kingdom.apply(&moved.pulse()));
        let stored = kingdom.plan(&plan.id).expect("the plan is still there");
        assert_eq!(stored.status, PlanStatus::AwaitingReview);
        assert_eq!(stored.working_on.as_deref(), Some("bash: cargo test"));
        assert_eq!(
            stored.permissions,
            Permissions::Full,
            "a plan approved in another tab must stop reading as exploring here"
        );
        assert_eq!(
            stored.transcript.len(),
            plan.transcript.len(),
            "a pulse must never be able to shorten a conversation"
        );
    }

    /// A pulse for a plan this kingdom has never heard of is reported rather
    /// than invented. Half a plan in the rail would be a row leading to an
    /// empty conversation.
    #[test]
    fn a_pulse_for_an_unknown_plan_is_reported() {
        let mut kingdom = Kingdom::unopened();
        assert!(!kingdom.apply(&plan().pulse()));
        assert!(kingdom.plans.is_empty());
    }

    /// What the rail's age line is read from: the newest moment in the log,
    /// whoever or whatever made it.
    ///
    /// The maximum rather than the last stamped entry, and this is the case
    /// that separates them -- a deed is dated from when it *settled*, so a
    /// long-running call recorded before a later note can still be the most
    /// recent thing that happened. Reading the end of the log would report the
    /// plan as older than it is, which is the one direction of error that
    /// matters: it says an agent has gone quiet when it has not.
    #[test]
    fn the_newest_moment_wins_wherever_it_sits_in_the_log() {
        let mut plan = plan();
        plan.transcript.clear();

        plan.transcript.push(Entry::Message(Message {
            speaker: Speaker::User,
            body: "Start".into(),
            at: Some(Timestamp(1_000)),
        }));

        let mut deed = ToolCall::started("t1", "bash", serde_json::json!({}));
        deed.at = Some(Timestamp(2_000));
        deed.settled_at = Some(Timestamp(9_000));
        deed.outcome = Some(ToolOutcome::done("ok"));
        plan.transcript.push(Entry::Tool(deed));

        plan.transcript.push(Entry::Note(Note {
            kind: NoteKind::Failed,
            body: "Could not reach the model".into(),
            at: Some(Timestamp(5_000)),
        }));

        assert_eq!(
            plan.last_activity(),
            Some(Timestamp(9_000)),
            "the deed settled last, even though the note was written down after it"
        );
    }

    /// A deed still running is dated from when it began, because that is the
    /// last thing that actually happened in the plan. The number therefore
    /// climbs while a build runs -- which is the reading that lets a wedged
    /// agent be spotted from the rail.
    #[test]
    fn a_running_deed_is_dated_from_when_it_started() {
        let mut deed = ToolCall::started("t1", "bash", serde_json::json!({}));
        deed.at = Some(Timestamp(4_000));
        deed.settled_at = None;

        assert_eq!(Entry::Tool(deed).at(), Some(Timestamp(4_000)));
    }

    /// Nothing recorded reads as nothing known. A plan whose log predates timing
    /// must not be given a moment it never had -- the rail draws no number at
    /// all rather than claiming the epoch.
    #[test]
    fn a_log_with_no_stamps_reports_no_moment() {
        let mut plan = plan();
        plan.transcript = vec![Entry::Message(Message {
            speaker: Speaker::Assistant,
            body: "From before entries were timed".into(),
            at: None,
        })];

        assert_eq!(plan.last_activity(), None);
        assert_eq!(plan.pulse().last_activity, None);
    }

    /// The age rides on the pulse, and that is the whole reason it is on the
    /// wire: the rail's channel is the only thing that speaks about a plan whose
    /// conversation is shut, and it carries no transcript for the browser to read.
    #[test]
    fn a_pulse_carries_when_the_plan_last_moved() {
        let mut plan = plan();
        plan.transcript = vec![Entry::Message(Message {
            speaker: Speaker::Assistant,
            body: "Drafted".into(),
            at: Some(Timestamp(7_000)),
        })];

        assert_eq!(plan.pulse().last_activity, Some(Timestamp(7_000)));
    }
}

#[cfg(test)]
mod isolation_tests {
    use super::*;
    use crate::*;

    fn older_record(extra: serde_json::Value) -> serde_json::Value {
        let mut base = serde_json::json!({
            "id": "plan-from-an-older-kingdom",
            "city": "shopfront",
            "slug": "an-older-plan",
            "title": "An older plan",
            "summary": "",
            "transcript": [],
            "prompt": "do the thing",
            "model": "mock",
            "effort": "medium",
            "status": "Drafting",
            "workspace": { "mode": "InPlace", "path": "/dev/testburg", "branch": null, "id": null },
        });
        if let (Some(base), Some(extra)) = (base.as_object_mut(), extra.as_object()) {
            for (k, v) in extra {
                base.insert(k.clone(), v.clone());
            }
        }
        base
    }

    /// A plan recorded before the third mode existed still loads, isolation
    /// intact.
    ///
    /// The field was called `network` for as long as it only answered about the
    /// network, and every plan already on the user's disk says so. Without the
    /// serde alias this falls to `#[serde(default)]` -- `Shared` -- and a live
    /// isolated plan silently comes back on the machine's own network after a
    /// restart. Pinned because nothing else would notice: it compiles, it
    /// parses, and it is wrong only once something binds a port.
    #[test]
    fn a_plan_recorded_before_the_rename_still_loads_isolated() {
        let json = older_record(serde_json::json!({ "network": "Isolated" }));
        let plan: Plan = serde_json::from_value(json).expect("an older plan must still load");

        assert_eq!(plan.isolation, Isolation::Isolated);
        assert!(plan.isolation.is_isolated());
        assert!(!plan.isolation.is_sealed());
    }

    /// A record from before isolation existed at all is shared, which is what
    /// those plans in fact had.
    #[test]
    fn a_plan_recorded_before_isolation_existed_is_shared() {
        let plan: Plan = serde_json::from_value(older_record(serde_json::json!({})))
            .expect("an older plan must still load");

        assert_eq!(plan.isolation, Isolation::Shared);
        assert!(!plan.isolation.is_isolated());
    }

    /// "Never chose" and "chose nothing" are different answers, and the record
    /// has to keep them apart.
    ///
    /// This is why [`Plan::mounts`] is an `Option` rather than a `Vec`. A plan
    /// written before the isolation panel recorded anything must fall back to
    /// reading the user's manifests, exactly as it always did. A plan whose
    /// user looked at the list and unticked every row must get **nothing** --
    /// and if the two collapsed into one empty vector, that second plan would
    /// silently be handed his whole toolchain instead.
    #[test]
    fn a_plan_that_chose_nothing_is_not_a_plan_that_never_chose() {
        let never: Plan = serde_json::from_value(older_record(serde_json::json!({})))
            .expect("an older plan must still load");
        assert_eq!(
            never.mounts, None,
            "a record predating the choice must read the manifests as before"
        );

        let emptied: Plan =
            serde_json::from_value(older_record(serde_json::json!({ "mounts": [] })))
                .expect("a plan with an explicit empty choice must load");
        assert_eq!(
            emptied.mounts,
            Some(Vec::new()),
            "unticking everything must survive as an explicit empty list"
        );
    }

    /// What the user ticked survives a round trip, mode and all.
    ///
    /// The mode is the half worth pinning: a folder that comes back read-only
    /// when he asked for writable is a build that fails deep inside a turn,
    /// naming a permission error rather than a setting.
    #[test]
    fn the_chosen_folders_survive_a_round_trip() {
        use crate::services::{MountMode, MountSpec};

        let mut plan: Plan = serde_json::from_value(older_record(serde_json::json!({})))
            .expect("an older plan must still load");
        plan.mounts = Some(vec![
            MountSpec {
                path: "~/.cargo".to_string(),
                mode: MountMode::Rw,
            },
            MountSpec {
                path: "/srv/fixtures".to_string(),
                mode: MountMode::Ro,
            },
        ]);

        let text = serde_json::to_string(&plan).expect("a plan must serialise");
        let back: Plan = serde_json::from_str(&text).expect("and load again");

        assert_eq!(back.mounts, plan.mounts);
        let chosen = back.mounts.expect("the choice is recorded");
        assert!(
            chosen[0].mode.is_writable(),
            "a cache the user made writable must come back writable"
        );
        assert!(!chosen[1].mode.is_writable());
    }

    /// The ladder holds: `is_isolated` is the question ~100 existing call sites
    /// already ask, and a sealed plan must answer it exactly as an isolated one
    /// does.
    ///
    /// If this ever came apart, every one of those callers would run a sealed
    /// plan on the user's own network while the conversation claimed it was sealed.
    #[test]
    fn sealed_is_isolated_too() {
        assert!(!Isolation::Shared.is_isolated());
        assert!(Isolation::Isolated.is_isolated());
        assert!(Isolation::Sealed.is_isolated());

        assert!(!Isolation::Shared.is_sealed());
        assert!(!Isolation::Isolated.is_sealed());
        assert!(Isolation::Sealed.is_sealed());
    }

    /// A sealed plan survives being written and read back, which is what a
    /// server restart is.
    #[test]
    fn sealed_survives_a_round_trip() {
        let plan = Plan::opened(
            PlanId::new("plan-sealed"),
            CityId::new("c1"),
            "Seal me in",
            &ModelChoice::new("mock", None),
            Workspace::in_place("/dev/testburg"),
            Isolation::Sealed,
        );

        let text = serde_json::to_string(&plan).expect("a plan must serialise");
        let back: Plan = serde_json::from_str(&text).expect("and come back");

        assert_eq!(back.isolation, Isolation::Sealed);
    }

    /// A browser test's own helper still charges the work item at the root.
    #[test]
    fn a_subagent_of_a_subagent_spends_for_the_roots_item() {
        let mut root = Plan::opened(
            PlanId::new("plan-root"),
            CityId::new("c1"),
            "Root",
            &ModelChoice::new("mock", None),
            Workspace::in_place("/dev/testburg"),
            Isolation::Shared,
        );
        root.managed_by = Some(WorkItemId::numbered(7));
        let child = Plan::spawned(PlanId::new("plan-c"), &root, "call-1", "Look");
        let grandchild = Plan::spawned(PlanId::new("plan-g"), &child, "call-2", "Click");
        let mut k = Kingdom::unopened();
        k.plans = vec![root, child.clone(), grandchild.clone()];
        assert_eq!(
            k.managing_item(&grandchild.id),
            Some(WorkItemId::numbered(7))
        );

        // An unmanaged loop of parents ends rather than spinning.
        let mut a = child.clone();
        a.spawned_by.as_mut().unwrap().parent = grandchild.id.clone();
        k.plans = vec![a, grandchild.clone()];
        assert_eq!(k.managing_item(&grandchild.id), None);
    }

    /// A subagent inherits its parent's isolation, sealed included: it works in
    /// the parent's workspace and namespaces, and one that did not could not
    /// see the server its parent had just started.
    #[test]
    fn a_subagent_is_sealed_when_its_parent_is() {
        let parent = Plan::opened(
            PlanId::new("plan-parent"),
            CityId::new("c1"),
            "Parent",
            &ModelChoice::new("mock", None),
            Workspace::in_place("/dev/testburg"),
            Isolation::Sealed,
        );
        let child = Plan::spawned(PlanId::new("plan-child"), &parent, "call-1", "Go and look");

        assert_eq!(child.isolation, Isolation::Sealed);
    }

    /// A subagent is born able to look at a page, and unable to change
    /// anything.
    ///
    /// The remit is what makes a subagent useful for verification -- it holds
    /// the `browser_*` tools -- and it is also the invariant that lets several
    /// subagents share one worktree: `Browse` cannot write. Pinned here, on the
    /// constructor, because that is the one place it is decided.
    #[test]
    fn a_subagent_may_browse_and_may_not_write() {
        let parent = Plan::opened(
            PlanId::new("plan-parent"),
            CityId::new("c1"),
            "Parent",
            &ModelChoice::new("mock", None),
            Workspace::in_place("/dev/testburg"),
            Isolation::Shared,
        );
        let child = Plan::spawned(PlanId::new("plan-child"), &parent, "call-1", "Go and look");

        assert_eq!(child.permissions, Permissions::Browse);
        assert!(!child.permissions.is_full());
    }

    /// A subagent can be sent to a model other than its parent's -- and takes
    /// its parent's when it is not.
    ///
    /// The whole value of sending one to *check* something is that it is not a
    /// copy of the thing being checked, so a model that silently came back as
    /// the parent's would answer a question nobody asked.
    #[test]
    fn a_subagent_takes_its_parents_model_unless_it_is_given_another() {
        let parent = Plan::opened(
            PlanId::new("plan-parent"),
            CityId::new("c1"),
            "Parent",
            &ModelChoice::new("copilot/claude-opus-5", Some(ModelEffort::Low)),
            Workspace::in_place("/dev/testburg"),
            Isolation::Shared,
        );

        let inherited = Plan::spawned(PlanId::new("plan-a"), &parent, "call-1", "Read it");
        assert_eq!(inherited.choice(), parent.choice());

        let second_opinion = Plan::spawned(PlanId::new("plan-b"), &parent, "call-1", "Check it")
            .on_model(ModelChoice::new("mock", Some(ModelEffort::High)));
        assert_eq!(second_opinion.model, "mock");
        assert_eq!(second_opinion.effort, Some(ModelEffort::High));
        assert_eq!(
            second_opinion.workspace, parent.workspace,
            "a different model is still the same worktree -- only the thinking changes"
        );
        assert_eq!(second_opinion.permissions, Permissions::Browse);
    }
}

#[cfg(test)]
mod browser_test_tests {
    use super::*;

    /// A review's browser tests are found through its `browser_test` calls,
    /// with each tester's screenshots and final report -- what the findings
    /// card puts in front of the user.
    #[test]
    fn a_plans_browser_tests_carry_their_screenshots_and_report() {
        let mut parent = Plan::opened(
            PlanId::new("plan-1"),
            CityId::new("c1"),
            "Review #7",
            &ModelChoice::new("mock", None),
            Workspace::in_place("/dev/testburg"),
            Isolation::Shared,
        );
        parent.begin_tool_call(ToolCall::started(
            "call-1",
            "browser_test",
            serde_json::json!({}),
        ));
        parent.begin_tool_call(ToolCall::started("call-2", "bash", serde_json::json!({})));

        let mut tester = Plan::spawned(PlanId::new("plan-2"), &parent, "call-1", "Click save");
        tester.begin_tool_call(ToolCall::started(
            "s1",
            "browser_screenshot",
            serde_json::json!({}),
        ));
        tester.settle_tool_call(
            "s1",
            ToolOutcome::produced(
                "shot",
                vec![ToolArtifact {
                    path: ".kingdom/artifacts/shot-1.png".into(),
                    media_type: "image/png".into(),
                }],
            ),
        );
        tester.transcript.push(Entry::Message(Message::new(
            Speaker::Assistant,
            "PASS: saved",
        )));
        let other = Plan::spawned(PlanId::new("plan-3"), &parent, "call-2", "unrelated");

        let mut kingdom = Kingdom::unopened();
        kingdom.plans = vec![parent, tester, other];

        let runs = kingdom.browser_tests_of(&PlanId::new("plan-1"));
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].plan, PlanId::new("plan-2"));
        assert_eq!(runs[0].task, "Click save");
        assert_eq!(runs[0].screenshots, vec![".kingdom/artifacts/shot-1.png"]);
        assert_eq!(runs[0].report.as_deref(), Some("PASS: saved"));
        assert_eq!(runs[0].no_browser, None);
    }

    /// A tester with no browser has no verdict on the page. One that lost its
    /// browser keeps what it had checked, and one that got it back is ordinary.
    #[test]
    fn a_tester_without_a_browser_gives_no_verdict() {
        let run = |outcomes: Vec<ToolOutcome>| {
            let mut parent = Plan::opened(
                PlanId::new("plan-1"),
                CityId::new("c1"),
                "Build it",
                &ModelChoice::new("mock", None),
                Workspace::in_place("/dev/testburg"),
                Isolation::Shared,
            );
            parent.begin_tool_call(ToolCall::started(
                "call-1",
                "browser_test",
                serde_json::json!({}),
            ));
            let mut tester = Plan::spawned(PlanId::new("plan-2"), &parent, "call-1", "Look");
            for (i, outcome) in outcomes.into_iter().enumerate() {
                let id = format!("s{i}");
                tester.begin_tool_call(ToolCall::started(
                    &id,
                    "browser_navigate",
                    serde_json::json!({}),
                ));
                tester.settle_tool_call(&id, outcome);
            }
            tester.say(Speaker::Assistant, "FAIL: it did not load");
            let mut kingdom = Kingdom::unopened();
            kingdom.plans = vec![parent, tester];
            kingdom.browser_tests_of(&PlanId::new("plan-1")).remove(0)
        };
        let gone = || ToolOutcome::no_browser("no such file");
        let there = || ToolOutcome::done("Navigated");
        let refused = || ToolOutcome::Refused {
            reason: "bad arguments".into(),
        };

        let never = run(vec![gone(), refused(), gone()]);
        assert_eq!(never.report, None);
        assert_eq!(
            never.no_browser.unwrap().to_string(),
            "Not tested: the browser could not be started. no such file"
        );

        let lost = run(vec![there(), gone()]);
        assert!(lost.report.is_some());
        assert!(lost.no_browser.unwrap().had_one);

        let recovered = run(vec![gone(), there()]);
        assert!(recovered.report.is_some());
        assert_eq!(recovered.no_browser, None);
    }

    /// Only the browser tests behind the latest report (or since the user
    /// last spoke) count, so a rework does not show an earlier attempt's UI.
    #[test]
    fn latest_browser_shots_skip_earlier_attempts() {
        let mut parent = Plan::opened(
            PlanId::new("p"),
            CityId::new("c1"),
            "Fix",
            &ModelChoice::new("mock", None),
            Workspace::in_place("/dev/testburg"),
            Isolation::Shared,
        );
        let call = |p: &mut Plan, id: &str, tool: &str| {
            p.begin_tool_call(ToolCall::started(id, tool, serde_json::json!({})))
        };
        call(&mut parent, "t1", "browser_test");
        call(&mut parent, "r1", "report_stage");
        parent
            .transcript
            .push(Entry::Message(Message::new(Speaker::User, "again")));
        call(&mut parent, "t2", "browser_test");
        let tester = |id: &str, on: &str, shot: &str, parent: &Plan| {
            let mut t = Plan::spawned(PlanId::new(id), parent, on, "look");
            t.begin_tool_call(ToolCall::started(
                "s",
                "browser_screenshot",
                serde_json::json!({}),
            ));
            t.settle_tool_call(
                "s",
                ToolOutcome::produced(
                    "shot",
                    vec![ToolArtifact {
                        path: shot.into(),
                        media_type: "image/png".into(),
                    }],
                ),
            );
            t
        };
        let old = tester("a", "t1", "old.png", &parent);
        let new = tester("b", "t2", "new.png", &parent);
        let mut kingdom = Kingdom::unopened();
        kingdom.plans = vec![parent.clone(), old.clone(), new.clone()];
        let id = PlanId::new("p");
        assert_eq!(kingdom.latest_browser_shots(&id, false), vec!["new.png"]);
        // Before the second report the "latest report" is the first one.
        assert_eq!(kingdom.latest_browser_shots(&id, true), vec!["old.png"]);
        call(&mut parent, "r2", "report_stage");
        kingdom.plans = vec![parent, old, new];
        assert_eq!(kingdom.latest_browser_shots(&id, true), vec!["new.png"]);
    }
}

/// What a page opens with: every plan, and none of their logs.
#[cfg(test)]
mod listing_tests {
    use super::*;

    fn a_plan(id: &str) -> Plan {
        Plan::opened(
            PlanId::new(id),
            CityId::new("c1"),
            "Tidy up",
            &ModelChoice::new("mock", None),
            Workspace::in_place("/dev/testburg"),
            Isolation::Shared,
        )
    }

    fn a_kingdom(plans: Vec<Plan>) -> Kingdom {
        Kingdom {
            root: "/dev".into(),
            plans,
            ..Kingdom::unopened()
        }
    }

    #[test]
    fn a_listing_is_the_same_size_however_long_the_logs_are() {
        let short = a_kingdom(vec![a_plan("p")]);
        let mut long = short.clone();
        for _ in 0..100 {
            long.plans[0].say(Speaker::Assistant, "x".repeat(10_000));
        }
        assert_eq!(short.listing(), long.listing());
        assert!(serde_json::to_string(&long.listing()).unwrap().len() < 5_000);
    }

    #[test]
    fn a_listed_plan_keeps_its_open_calls_and_says_its_log_is_missing() {
        let mut plan = a_plan("p");
        for id in ["done", "open"] {
            plan.begin_tool_call(ToolCall::started(id, "bash", serde_json::json!({})));
        }
        plan.settle_tool_call("done", ToolOutcome::done("ok"));
        plan.begin_tool_call(ToolCall::started(
            "asked",
            ASK_USER_QUESTION,
            serde_json::json!({}),
        ));

        let sent = serde_json::to_string(&plan.listed()).unwrap();
        let listed: Plan = serde_json::from_str(&sent).unwrap();
        let calls: Vec<_> = listed
            .transcript
            .iter()
            .map(|e| match e {
                Entry::Tool(t) => t.id.as_str(),
                _ => "not a call",
            })
            .collect();
        assert_eq!(calls, ["open", "asked"]);
        assert!(listed.log_omitted);
        assert_eq!(listed.wants_attention(), Some(Attention::Question));
        assert!(
            !serde_json::to_string(&plan)
                .unwrap()
                .contains("log_omitted"),
            "a record never carries the mark"
        );
    }

    #[test]
    fn a_refresh_keeps_the_logs_already_here_and_takes_everything_else() {
        let mut server = a_kingdom(vec![a_plan("read"), a_plan("unread")]);
        let mut browser = server.listing();
        browser.insert(server.plans[0].clone());

        server.plans[0].title = "Renamed".into();
        server.plans.push(a_plan("new"));
        browser.refresh(server.listing());

        let read = browser.plan(&PlanId::new("read")).unwrap();
        assert_eq!(read.title, "Renamed");
        assert_eq!(read.transcript, server.plans[0].transcript);
        assert!(!read.log_omitted);
        assert!(browser.plan(&PlanId::new("unread")).unwrap().log_omitted);
        assert!(browser.plan(&PlanId::new("new")).is_some());

        server.root = "/other".into();
        browser.refresh(server.listing());
        assert!(
            browser.plans.iter().all(|p| p.log_omitted),
            "another folder's plan was given this one's log"
        );
    }

    #[test]
    fn logs_that_arrive_late_do_not_undo_newer_ones() {
        let mut old = a_plan("p");
        old.say(Speaker::Assistant, "first");
        for e in &mut old.transcript {
            if let Entry::Message(m) = e {
                m.at = Some(Timestamp(1));
            }
        }
        let mut new = old.clone();
        new.say(Speaker::Assistant, "second");

        let mut browser = a_kingdom(vec![old.clone()]).listing();
        browser.plans[0].status = PlanStatus::AwaitingReview;
        browser.fill_logs(vec![old.clone()]);
        assert_eq!(browser.plans[0].transcript, old.transcript);
        assert!(!browser.plans[0].log_omitted);
        assert_eq!(browser.plans[0].status, PlanStatus::AwaitingReview);

        browser.fill_logs(vec![new.clone()]);
        assert_eq!(browser.plans[0].transcript, new.transcript);
        browser.fill_logs(vec![old]);
        assert_eq!(browser.plans[0].transcript, new.transcript);
    }

    #[test]
    fn an_orders_runs_are_its_own_and_their_subagents() {
        let order = crate::work::WorkItemId::new("WO-1");
        let mut first = a_plan("first");
        first.managed_by = Some(order.clone());
        let mut second = a_plan("second");
        second.managed_by = Some(order.clone());
        let mut elsewhere = a_plan("elsewhere");
        elsewhere.managed_by = Some(crate::work::WorkItemId::new("WO-2"));
        let helper = Plan::spawned(PlanId::new("helper"), &second, "c", "look");
        let under = Plan::spawned(PlanId::new("under"), &helper, "c", "look closer");
        let other = Plan::spawned(PlanId::new("other"), &elsewhere, "c", "look");
        let kingdom = a_kingdom(vec![
            first,
            second,
            elsewhere,
            helper,
            under,
            other,
            a_plan("alone"),
        ]);
        let runs: Vec<_> = kingdom.runs_of(&order).map(|p| p.id.to_string()).collect();
        assert_eq!(runs, ["first", "second", "helper", "under"]);
        for p in &kingdom.plans {
            assert_eq!(
                kingdom.managing_item(&p.id).as_ref() == Some(&order),
                runs.contains(&p.id.to_string()),
                "{} disagrees with managing_item",
                p.id
            );
        }
    }
}
