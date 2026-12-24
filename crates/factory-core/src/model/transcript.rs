//! A plan's log: what was said, what was done, and what happened.

use serde::{Deserialize, Serialize};

/// One line of a plan's chat log: something was said, something was done, or
/// something happened.
///
/// A notice is deliberately **not** a third [`Speaker`]. Nothing utters it,
/// nothing can reply to it, and it is never part of the exchange -- it is
/// information *about* the chat, shown inside the chat. As a speaker variant it
/// would have to be excluded by hand at every match, and the first place that
/// forgot would feed Kingdom's own plumbing back to a model as its own prior
/// words. Splitting it out one level up makes that mistake unrepresentable.
///
/// A [`ToolCall`] is not a speaker either, for the first half of the same
/// reason: nobody said it. But it parts company with a note on the second half
/// -- a tool call **does** go back to the model, because a tool result the
/// model is never shown is a tool call it will immediately make again. So the
/// log now holds three kinds of thing and exactly two of them are addressed to
/// a model; see [`Plan::turns`], which is the only door between this log and
/// one.
// A tool call is several times the size of a message -- it carries the model's
// own JSON arguments and everything that came back -- so a transcript of mostly
// messages pays for the largest variant on every entry. That has always been
// true; adding the two timing fields is only what pushed the gap past clippy's
// threshold. Boxing the variant is the fix, and it is deliberately not done
// here: it changes every `Entry::Tool(d)` and `Turn::Tool(d)` match across both
// crates, which is a refactor of its own rather than a rider on a UI change.
// The cost until then is tens of kilobytes on a long transcript.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Entry {
    /// Words a participant produced.
    Message(Message),
    /// Something Kingdom itself reports: a failed call or a workspace cut.
    /// Never sent anywhere.
    Note(Note),
    /// Something the model did with its own hands, and what came back.
    Tool(ToolCall),
}

impl Entry {
    /// When this line of the log happened.
    ///
    /// A deed answers with `settled_at` where it has one, because a deed is
    /// dated by when it *finished*: a `cargo build` that started ten minutes
    /// ago and returned a second ago is a plan that moved a second ago. One
    /// still running has only its start, which is the honest answer for it --
    /// the thing that last happened in that plan is that the call was made.
    ///
    /// `None` where nothing was recorded: an entry written before the log was
    /// timed, or a deed `store::reconcile` settled after a server died. See
    /// [`Timestamp`] on why that absence is never papered over with a zero.
    pub fn at(&self) -> Option<Timestamp> {
        match self {
            Entry::Message(m) => m.at,
            Entry::Note(n) => n.at,
            Entry::Tool(t) => t.settled_at.or(t.at),
        }
    }
}

/// A tool call the model made, and its result.
///
/// Both halves live in one entry rather than two. A call and its outcome are
/// one event in the user's reading of the conversation -- "it ran the tests,
/// and they failed" -- and splitting them would let the log hold a result with
/// no call, or two results for one call, neither of which is a thing that can
/// happen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    /// The provider's own correlation id for this call.
    ///
    /// Not ours to invent: it is what the next request must quote back so the
    /// model can match a result to the call it made. Two calls in one turn are
    /// otherwise indistinguishable.
    pub id: String,
    /// Which instrument: `"bash"`, `"patch"`, `"browser_click"`.
    pub tool: String,
    /// The arguments, as the model sent them.
    ///
    /// JSON rather than a typed shape because this is not a shape we declared --
    /// each tool has its own, and a model is perfectly capable of sending one
    /// that fits none of them. When the arguments will not even parse, the raw
    /// text is kept here as a JSON string: a record of what was actually
    /// attempted is worth more than a tidy `None`.
    pub input: serde_json::Value,
    /// What came back. `None` while the call is still running, which is a state
    /// the conversation renders -- it is how the user sees what an agent is
    /// doing *right now* rather than only what it did.
    pub outcome: Option<ToolOutcome>,
    /// When the call was made. See [`Timestamp`].
    #[serde(default)]
    pub at: Option<Timestamp>,
    /// When the result came back. See [`Timestamp`].
    ///
    /// Written down rather than derived, because nothing else can tell us
    /// again: a settled call's duration is not recoverable from a plan document
    /// that only records when it began, so a reload would lose every figure the
    /// user had been watching.
    ///
    /// `None` while the call is in flight, and also `None` on one settled by
    /// `store::reconcile` -- a server that died mid-call genuinely does not know
    /// when the work stopped, and stamping the moment of *loading* would report
    /// the length of the outage as the length of the command.
    #[serde(default)]
    pub settled_at: Option<Timestamp>,
    /// How long this call said it would wait, where it said anything.
    ///
    /// Recorded on the call rather than worked out when the conversation draws
    /// it, because the answer comes from the tool's own arguments and defaults
    /// -- see `Tool::waits_for`. Read once, where the call is recorded, so what
    /// the conversation claims and what the tool actually does cannot drift apart.
    #[serde(default)]
    pub waits: Option<WaitBudget>,
    /// Which reply this call arrived in, if the provider told us.
    ///
    /// A model routinely asks for several things at once -- read these three
    /// files -- and those calls are one decision, not three. Without a marker
    /// there is no way to tell "three calls in one reply" from "three replies
    /// with one call each" when the log is read back, and replaying the second
    /// shape teaches the model it deliberated between reads it actually made
    /// together.
    ///
    /// `None` on a record written before this field existed, which is read as
    /// "stands alone" -- the behaviour those records already had.
    #[serde(default)]
    pub batch: Option<String>,
    /// The model's own thinking, as it arrived with this call.
    ///
    /// Carried on the *first* call of a [`ToolCall::batch`] and `None` on the
    /// rest, because one reply produced one piece of reasoning however many
    /// calls it asked for. See [`Reasoning`] for why this is kept at all.
    #[serde(default)]
    pub reasoning: Option<Reasoning>,
    /// What the model said in words alongside asking for this call.
    ///
    /// A model often narrates the move it is about to make -- "I'll check how
    /// the sidebar reads its title" -- in the same reply as the call. That is
    /// its statement of intent, and dropping it leaves the next round with the
    /// action and no reason for it. Carried on the first call of a batch, for
    /// the same reason as [`ToolCall::reasoning`].
    #[serde(default)]
    pub narration: Option<String>,
    /// Which model asked for this call, as its namespaced id.
    ///
    /// A factory run's stages can each use a different model, and one model's
    /// words replayed to another as its own were enough to trip a gateway's
    /// safety filter on every retry (WO-164). `factory::runs::briefed` reads
    /// this to tell its own earlier work from another model's. `None` on a
    /// record written before it existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// A model's own reasoning, kept so it can be handed back to it.
///
/// **Why this is in the domain at all.** It looks like provider bookkeeping,
/// and half of it is. But a reasoning model that is not shown its own prior
/// thinking loses the thread of its investigation between rounds: on round N it
/// sees N tool results and no record of why it asked for any of them, so it
/// re-derives a strategy from raw output and re-reads what it has already read.
/// The thinking is part of the exchange, so it lives with the exchange.
///
/// **Why two fields.** Some providers return reasoning as text; some return an
/// additionally signed or encrypted blob that must be echoed back *unmodified*
/// or the next request is rejected. We can read the first and must not touch
/// the second, and a shape that conflated them would invite something to
/// normalise a value whose whole purpose is to survive unchanged.
///
/// **Why the opaque half is a map and not a bare value.** "Echoed back
/// unmodified" includes *the key it arrived under*. A blob read from
/// `signature` and written back as `reasoning_opaque` is as unusable to the
/// gateway as one whose bytes were rewritten: it looks like an unknown field,
/// the thinking block it signs is discarded, and the model is handed its own
/// tool results with its reasoning stripped. That failure is silent -- the
/// request stays well-formed and the gateway keeps accepting it -- and it is
/// what made long investigations wander and repeat themselves. Keeping the key
/// beside the value makes the round trip total: whatever came in goes back out
/// under the same name, and there is no branch left that can invent one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Reasoning {
    /// The thinking as prose, where the provider gave us prose.
    #[serde(default)]
    pub text: Option<String>,
    /// Provider-opaque fields that must be quoted back exactly as they came --
    /// a signature, an encrypted trace -- each under the key it arrived under.
    /// Never parsed, never rewritten, never re-keyed: it is carried, not
    /// understood.
    #[serde(default, deserialize_with = "opaque_fields")]
    pub opaque: std::collections::BTreeMap<String, serde_json::Value>,
}

/// Reads the opaque half, tolerating the shape that came before it had keys.
///
/// Records written earlier hold a bare value here rather than a map. That is
/// not a curiosity to be tidied later: [`crate::Plan`] documents are loaded with
/// `serde_json::from_str(..).ok()` and a document that will not parse is
/// **skipped**, so rejecting the old shape would not surface as an error the
/// user could act on -- it would silently empty his rail of every plan that ever
/// thought with a signed model.
///
/// The stale value is dropped rather than given an invented key. It cannot be
/// replayed whatever we do -- nothing recorded which field it belonged to, which
/// is precisely the bug this map exists to fix -- and guessing `signature` would
/// hand a gateway a blob under a name it may never have used. The prose half
/// still loads, so the plan keeps the part of its thinking that can be shown.
fn opaque_fields<'de, D>(
    deserializer: D,
) -> Result<std::collections::BTreeMap<String, serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Object(fields) => fields.into_iter().collect(),
        _ => std::collections::BTreeMap::new(),
    })
}

impl Reasoning {
    /// True when there is nothing here worth sending, so a caller can skip it
    /// rather than emit an empty object a gateway may reject.
    pub fn is_empty(&self) -> bool {
        self.text.as_ref().is_none_or(|t| t.trim().is_empty()) && self.opaque.is_empty()
    }

    /// The same thinking with only the half a reader can use.
    ///
    /// For the **wire**, and only for the wire. [`Reasoning::opaque`] is a
    /// signature or an encrypted trace: it is carried for the provider, is
    /// never drawn, and is the single largest thing in a long plan -- 41% of
    /// the bytes across a real kingdom's records, and 1.35 MB of one 2.43 MB
    /// plan. The conversation reads `text` alone, so every one of those bytes
    /// crosses to a browser that has no use for it, is re-parsed on every push,
    /// and is then deep-copied by each memo that reads the plan.
    ///
    /// The exact counterpart of [`ToolOutcome::without_images`], and the
    /// asymmetry between them is the thing to keep straight. Images are
    /// stripped for **disk** and kept on the wire, because the conversation draws
    /// them; this is stripped for the **wire** and kept on disk, because the
    /// model needs it echoed back byte for byte or the gateway silently
    /// discards the thinking it signs -- the failure this type's own docs
    /// describe.
    pub fn without_opaque(self) -> Self {
        Self {
            text: self.text,
            opaque: std::collections::BTreeMap::new(),
        }
    }
}

impl ToolCall {
    /// Records a call as made *now* and still in flight, for the same reason as
    /// [`Message::new`].
    pub fn started(
        id: impl Into<String>,
        tool: impl Into<String>,
        input: serde_json::Value,
    ) -> Self {
        Self {
            id: id.into(),
            tool: tool.into(),
            input,
            outcome: None,
            at: Timestamp::now(),
            settled_at: None,
            waits: None,
            batch: None,
            reasoning: None,
            narration: None,
            model: None,
        }
    }

    /// Marks which model asked for this call. See [`ToolCall::model`].
    pub fn by(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// Marks this call as part of one reply, optionally with the thinking and
    /// narration that came with it.
    ///
    /// Builder rather than more parameters on [`ToolCall::started`]: every
    /// caller records a call, and only the one driving a provider has any of
    /// this to say.
    pub fn in_reply(
        mut self,
        batch: impl Into<String>,
        reasoning: Option<Reasoning>,
        narration: Option<String>,
    ) -> Self {
        self.batch = Some(batch.into());
        // An empty reasoning is dropped rather than stored: it would serialise
        // into every plan document for no gain and read as "the model thought
        // nothing" rather than "the provider sent nothing".
        self.reasoning = reasoning.filter(|r| !r.is_empty());
        self.narration = narration.filter(|n| !n.trim().is_empty());
        self
    }

    /// True when this call and `other` came from the same reply.
    ///
    /// Two calls with no batch are never grouped, even though they are equal as
    /// `None`: a record written before batches existed says nothing about how
    /// its calls arrived, and guessing they were together would invent a
    /// deliberation that may not have happened.
    pub fn same_reply_as(&self, other: &ToolCall) -> bool {
        match (&self.batch, &other.batch) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        }
    }

    /// Says how long this call will wait before it stops waiting.
    ///
    /// Builder rather than a parameter on [`ToolCall::started`] for the same
    /// reason as [`ToolCall::in_reply`]: every caller records a call, and only
    /// the one that has just asked a tool about its own arguments has this to
    /// say.
    pub fn waiting(mut self, waits: Option<WaitBudget>) -> Self {
        self.waits = waits;
        self
    }

    /// True while this call is still running.
    pub fn in_flight(&self) -> bool {
        self.outcome.is_none()
    }

    /// How long this call took, in milliseconds, where both ends are known.
    ///
    /// `None` covers three genuinely different things -- still running, a record
    /// written before the end was kept, and a call the server died during -- and
    /// they collapse to one answer on purpose: the honest rendering of all three
    /// is to show nothing. A `0` would be a claim, and a wrong one.
    ///
    /// A negative span is `None` too. It should be impossible, but the two
    /// stamps are wall-clock readings taken minutes apart, and a clock that
    /// steps backwards between them must not produce a deed that took less than
    /// no time.
    ///
    /// **Two wall-clock stamps rather than a monotonic reading.** Phoenix times
    /// its tool calls with `Instant::elapsed`, which no clock adjustment can
    /// disturb, and reports the figure rather than the endpoints. That is
    /// strictly more accurate and was not copied, for a reason worth stating: an
    /// `Instant` cannot be serialised, so it would be a *third* field carrying
    /// the duration alongside the two stamps -- and the stamps have to stay,
    /// because the conversation counts up from `at` while the call is still
    /// running. The exposure that buys is narrow. Both stamps are taken by the
    /// same process, so nothing here cares what any other machine's clock says;
    /// only a step *during* a single call distorts anything, and the guard above
    /// keeps the worst case to a missing figure rather than a wrong one.
    pub fn elapsed_ms(&self) -> Option<i64> {
        let (Some(Timestamp(from)), Some(Timestamp(to))) = (self.at, self.settled_at) else {
            return None;
        };
        (to >= from).then_some(to - from)
    }

    /// What the model should be told this call produced.
    ///
    /// A refusal is reported to the model as text rather than withheld, because
    /// "that path is outside the workspace" is information it can act on: the
    /// alternative is a model that retries the same rejected call forever,
    /// having been told only silence.
    pub fn report(&self) -> &str {
        match &self.outcome {
            Some(ToolOutcome::Done { output, .. }) => output,
            Some(ToolOutcome::Refused { reason }) => reason,
            None => "",
        }
    }

    /// What this call produced that a model could look at.
    ///
    /// Empty for all but a handful of tools, and empty for every call still in
    /// flight. A provider that cannot carry an image ignores this and sends
    /// [`ToolCall::report`] alone, which is why the two are separate accessors.
    pub fn shown(&self) -> &[ToolImage] {
        match &self.outcome {
            Some(ToolOutcome::Done { images, .. }) => images,
            _ => &[],
        }
    }

    /// What this call left on disk that the *user* could look at.
    ///
    /// The counterpart to [`ToolCall::shown`], and deliberately not the same
    /// accessor: that one feeds a model for one turn and is dropped on save,
    /// this one feeds the conversation and outlives the process. See
    /// [`ToolArtifact`].
    pub fn artifacts(&self) -> &[ToolArtifact] {
        match &self.outcome {
            Some(ToolOutcome::Done { artifacts, .. }) => artifacts,
            _ => &[],
        }
    }
}

/// A file a tool produced that is worth looking at.
///
/// A path rather than the bytes, and that is the whole design. The file is
/// already in the plan's workspace, so naming it keeps a plan's record small
/// enough to rewrite on every update -- which is what [`ToolImage`] cannot be,
/// and why `store.rs` drops those and keeps these.
///
/// The two channels answer different questions. `images` is *what the model
/// was shown*, true for one turn. This is *what the work left behind*, true
/// for as long as the file exists.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolArtifact {
    /// Where the file is, relative to the plan's workspace.
    ///
    /// Relative because an absolute path is a fact about one machine, and this
    /// is written into a record that outlives it -- and because a viewer
    /// resolves it against the plan's own workspace, which is the only
    /// boundary that makes serving it safe.
    pub path: String,
    /// `image/png`, `image/jpeg`, and so on.
    pub media_type: String,
}

impl ToolArtifact {
    /// True when this is something a conversation could render inline.
    ///
    /// Artifacts are not all pictures -- a tool that saves a JSON payload may
    /// reasonably name it -- and the view needs to tell them apart without
    /// parsing paths.
    pub fn is_image(&self) -> bool {
        self.media_type.starts_with("image/")
    }
}

/// An image a tool produced, for a model with eyes.
///
/// Base64 rather than bytes because this type crosses the wasm boundary and is
/// serialised into a plan document; a `Vec<u8>` would become a JSON array of
/// integers, which is several times larger than the base64 it is trying to
/// avoid. No `data:` prefix -- the media type is a field, and gluing the two
/// together is the wire format's job, not the domain's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolImage {
    /// `image/png`, `image/jpeg`, and so on.
    pub media_type: String,
    /// The image, base64-encoded.
    pub data: String,
}

/// How long a tool call is prepared to wait, and what happens when that runs
/// out.
///
/// **Why this is a type rather than a number.** The tools mean two genuinely
/// different things by "wait". A browser call that reaches its timeout has
/// failed and there is nothing left to come back to; a `bash` call that reaches
/// `wait_seconds` has not failed at all -- the command runs on and the model is
/// handed a handle for it, which is the whole design of that module. One number
/// for both would put the same figure on the user's line for "this is about to
/// go wrong" and "this is working exactly as intended", and he would learn to
/// ignore it.
///
/// Seconds, because every tool that has one of these states it in seconds and
/// nothing here is finer-grained than the once-a-second tick that draws it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WaitBudget {
    /// The call gives up at this point and the deed fails. A call still running
    /// past a deadline is worth the user's attention.
    Deadline { seconds: u64 },
    /// The call stops *watching* at this point, but the work carries on and can
    /// be returned to. Passing it is ordinary, not a problem.
    Patience { seconds: u64 },
}

impl WaitBudget {
    /// How long, whichever kind this is.
    pub fn seconds(&self) -> u64 {
        match self {
            WaitBudget::Deadline { seconds } | WaitBudget::Patience { seconds } => *seconds,
        }
    }

    /// True when running past this budget means something has gone wrong.
    ///
    /// The one question the conversation asks of this type, kept here so the
    /// view never matches on the variants itself -- a third kind of waiting
    /// would otherwise need finding in the components as well as here.
    pub fn overrunning_is_a_problem(&self) -> bool {
        matches!(self, WaitBudget::Deadline { .. })
    }
}

/// The sentence that marks a [`ToolOutcome::interrupted`] call.
const INTERRUPTED: &str = "Whether it finished is unknown.";

/// How a tool call ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ToolOutcome {
    /// The tool ran. Note that a command exiting non-zero is still `Done` -- a
    /// failing test suite is a successful tool call with bad news in it, and
    /// conflating the two would have the conversation cry error over exactly
    /// the result the user asked for.
    Done {
        output: String,
        /// Pictures the tool produced.
        ///
        /// A separate channel from `output` rather than encoded into it. The
        /// text is what the conversation renders and what a model without
        /// vision is told; a megabyte of base64 spliced into it would be
        /// unreadable in the one place and useless in the other. Keeping them
        /// apart is also what lets the store drop the pictures and keep the
        /// words -- see `store.rs`.
        ///
        /// Almost every tool leaves this empty, so it is skipped on the wire:
        /// a document written before this field existed still loads, and one
        /// written after is not littered with `"images": []`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ToolImage>,
        /// Files the tool left in the workspace that are worth looking at.
        ///
        /// Named, not carried: see [`ToolArtifact`]. This is the channel the
        /// *conversation* reads, so unlike `images` it survives being written
        /// to disk -- a screenshot the user was shown must still be there when
        /// he reloads the plan tomorrow.
        ///
        /// Skipped on the wire when empty, on the same terms as `images`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        artifacts: Vec<ToolArtifact>,
    },
    /// The tool would not run: unknown name, unparseable arguments, or a path
    /// outside the workspace.
    Refused { reason: String },
}

impl ToolOutcome {
    /// A call the factory itself cut off -- the server stopped, or the user
    /// halted the run -- so whether it finished is unknown. It is written as a
    /// refusal so the model is told, but it is not the tool failing, and the
    /// metrics count it apart.
    pub fn interrupted(why: &str) -> Self {
        ToolOutcome::Refused {
            reason: format!("{why} while this was running. {INTERRUPTED}"),
        }
    }

    /// Whether this is a call [`ToolOutcome::interrupted`] settled. Reads the
    /// wording, so records written before the constructor existed count too.
    pub fn is_interrupted(&self) -> bool {
        matches!(self, ToolOutcome::Refused { reason } if reason.ends_with(INTERRUPTED))
    }

    /// A tool that ran and produced words.
    ///
    /// The constructor exists so that the next field added to `Done` is one
    /// line of change rather than forty. Nearly every tool wants this; the two
    /// that have pictures to show reach for [`ToolOutcome::seen`] instead.
    pub fn done(output: impl Into<String>) -> Self {
        ToolOutcome::Done {
            output: output.into(),
            images: Vec::new(),
            artifacts: Vec::new(),
        }
    }

    /// A tool that ran and produced something to look at.
    ///
    /// The words are still required: they are what the conversation shows, what
    /// the store keeps, and what a model that cannot see is given instead.
    pub fn seen(output: impl Into<String>, images: Vec<ToolImage>) -> Self {
        ToolOutcome::Done {
            output: output.into(),
            images,
            artifacts: Vec::new(),
        }
    }

    /// A tool that ran and left something behind worth looking at.
    ///
    /// Sibling of [`ToolOutcome::seen`], and the distinction is the point: that
    /// one hands a picture to the model, this one tells the conversation where
    /// a file is. A tool that does both -- `read_image` -- says both.
    pub fn produced(output: impl Into<String>, artifacts: Vec<ToolArtifact>) -> Self {
        ToolOutcome::Done {
            output: output.into(),
            images: Vec::new(),
            artifacts,
        }
    }

    /// The same outcome, additionally naming what it left on disk.
    ///
    /// For the one caller that has both: `read_image` hands the model the
    /// bytes *and* names the file, so the user sees the picture the agent was
    /// looking at rather than a line saying it looked.
    pub fn leaving(self, artifacts: Vec<ToolArtifact>) -> Self {
        match self {
            ToolOutcome::Done { output, images, .. } => ToolOutcome::Done {
                output,
                images,
                artifacts,
            },
            refused => refused,
        }
    }

    /// Suffix for the CSS class the conversation styles a settled tool call
    /// with.
    pub fn css_suffix(&self) -> &'static str {
        match self {
            ToolOutcome::Done { .. } => "done",
            ToolOutcome::Refused { .. } => "refused",
        }
    }

    /// The same outcome with nothing to look at.
    ///
    /// For the write path: a plan's record on disk keeps what was said about an
    /// image, not the image. See the note in `store.rs`.
    ///
    /// **Artifacts are kept.** They are paths, not payloads -- a handful of
    /// bytes each, and the only thing that lets a reloaded conversation show a
    /// screenshot again. Dropping them here would silently undo the feature
    /// they exist for, which is why they are named rather than falling out of
    /// a `..` pattern.
    pub fn without_images(self) -> Self {
        match self {
            ToolOutcome::Done {
                output, artifacts, ..
            } => ToolOutcome::produced(output, artifacts),
            refused => refused,
        }
    }
}

/// One turn of the exchange between the user and the model: the entries that
/// are addressed to a model, and only those.
///
/// This exists so that "what goes to the model" is a type rather than a filter
/// each caller remembers to apply. A [`Note`] cannot be built into one, so a
/// caller downstream of [`Plan::turns`] cannot replay Kingdom's own plumbing to
/// a model as its prior words even by accident.
///
/// Owned rather than borrowed because its one consumer builds a request inside
/// a detached task that outlives the lock the plan was read under. Cloning a
/// transcript costs a handful of small allocations on the way into an HTTP call
/// to a language model, which is not a cost worth a lifetime parameter.
/// See the note on [`Entry`]: the same size gap, for the same reason.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum Turn {
    Message(Message),
    Tool(ToolCall),
}

/// Something a participant said.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub speaker: Speaker,
    pub body: String,
    /// When these words entered the log. See [`Timestamp`].
    #[serde(default)]
    pub at: Option<Timestamp>,
}

impl Message {
    /// Records words as said *now*, which is the only way a caller should make
    /// one: a message whose time is chosen by hand is a message that can
    /// disagree with its own position in the log.
    pub fn new(speaker: Speaker, body: impl Into<String>) -> Self {
        Self {
            speaker,
            body: body.into(),
            at: Timestamp::now(),
        }
    }
}

/// Words the user spoke while a turn was in flight, waiting to be heard.
///
/// Not a [`Message`] because it is not in the log yet, and the difference
/// matters to three readers: [`Plan::turns`] must not offer it to a model, the
/// conversation must draw it as pending rather than as said, and
/// [`Plan::unqueue`] must be able to find one by name -- which a [`Message`],
/// having no id, could not support.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueuedMessage {
    /// Names this message so it can be withdrawn before it is heard. See
    /// [`Plan::queue`] for how it is derived.
    pub id: String,
    pub body: String,
    /// When the user spoke, which is *not* when it enters the log. See
    /// [`Plan::hear_queued`].
    #[serde(default)]
    pub at: Option<Timestamp>,
}

/// Something that happened, reported by Kingdom itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Note {
    pub kind: NoteKind,
    pub body: String,
    /// When this happened. See [`Timestamp`].
    #[serde(default)]
    pub at: Option<Timestamp>,
}

impl Note {
    /// Records something as having happened *now*, for the same reason as
    /// [`Message::new`].
    pub fn new(kind: NoteKind, body: impl Into<String>) -> Self {
        Self {
            kind,
            body: body.into(),
            at: Timestamp::now(),
        }
    }
}

/// When something entered a plan's log: milliseconds since the Unix epoch, UTC.
///
/// A bare integer rather than a date type, because this crate compiles to wasm
/// and every calendar crate wants a clock the browser does not hand out the
/// same way. Turning this into a local wall-clock time is the browser's job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Timestamp(pub i64);

impl Timestamp {
    /// The current time, where there is a clock to read.
    ///
    /// `None` on wasm, and that absence is deliberately not papered over with a
    /// zero: **the browser never authors a log entry**. Every message and note
    /// is made server-side, so the wasm arm is unreachable in practice, and a
    /// `0` sentinel would render an impossible line as "01:00, 1 Jan 1970"
    /// rather than as the missing thing it actually is.
    pub fn now() -> Option<Self> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|d| Timestamp(d.as_millis() as i64))
        }

        #[cfg(target_arch = "wasm32")]
        {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NoteKind {
    /// The model could not be reached, or refused.
    Failed,
    /// Where this plan is working, and how it was prepared.
    Workspace,
    /// What happened when the user moved to finish the plan: work landing, a
    /// worktree disposed of, a refusal only the user can clear.
    Merge,
    /// git attempted the merge and declined: the branch has diverged from the
    /// one it was cut from.
    ///
    /// Its own kind rather than [`NoteKind::Merge`] for [`NoteKind::EmptyReply`]'s
    /// reason -- something has to be able to *find* it. This is the one merge
    /// refusal the agent can fix by itself, so the conversation offers to send
    /// it after the latest base branch, and it decides that by matching on this
    /// kind. Sniffing the note's prose for the word "conflict" would break the
    /// first time git reworded its own message.
    ///
    /// The other two refusals stay [`NoteKind::Merge`] on purpose: a plan with
    /// no recorded base, and a city with the wrong branch checked out, are both
    /// the user's to settle, and offering to send an agent at them would point
    /// at the wrong hand.
    MergeConflict,
    /// The user called a halt on a turn that was running.
    ///
    /// Its own kind rather than [`NoteKind::Failed`] because nothing failed:
    /// the user chose this, and dressing a deliberate act in the colour of a
    /// breakage misreports who did what. It is also what keeps the plan out of
    /// [`PlanStatus::Failed`], which is the status the conversation offers a
    /// retry against.
    Stopped,
    /// The model answered, and the answer had nothing in it.
    ///
    /// Its own kind rather than [`NoteKind::Failed`] because the next turn has
    /// to be able to *find* it. A plan whose reply came back empty must not
    /// resend a byte-identical request -- that is the loop that made this
    /// failure feel unfixable -- so `converse` reads the last entry of the
    /// transcript and, seeing this, tells the model what happened. Matching on
    /// a kind is how that stays honest; sniffing the note's prose for the word
    /// "empty" would break the first time the wording improved.
    EmptyReply,
    /// The user removed a message or a tool call from the transcript.
    ///
    /// Left standing rather than silently dropping the gap, so the record
    /// shows that something was taken out even though it can no longer show
    /// what. See [`Plan::delete_entry`].
    Deleted,
    /// Where the history this plan inherited from another ends and its own
    /// begins.
    ///
    /// Its own kind so [`Plan::own_transcript`] can find it. Only this plan's
    /// side of the seam says whether its model has started, and a plan that
    /// read its inherited deeds as its own would never begin its first turn.
    Carried,
}

impl NoteKind {
    /// Suffix for the CSS class the conversation styles a note with.
    pub fn css_suffix(self) -> &'static str {
        match self {
            NoteKind::Failed => "failed",
            NoteKind::Workspace => "workspace",
            NoteKind::Merge => "merge",
            // Identical to a plain merge note, because to a reader it is the
            // same event. The kind exists to be matched on, not to be coloured
            // differently -- exactly as `EmptyReply` is below.
            NoteKind::MergeConflict => "merge",
            NoteKind::Stopped => "stopped",
            // Styled as a failure because it is one. The kind exists to be
            // matched on by the turn loop, not to be coloured differently.
            NoteKind::EmptyReply => "failed",
            NoteKind::Deleted => "workspace",
            NoteKind::Carried => "workspace",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Speaker {
    /// The user.
    User,
    /// The model drafting the plan.
    Assistant,
}

#[cfg(test)]
mod transcript_tests {
    use super::*;
    use crate::*;

    /// Kingdom's own notices must never reach a model.
    ///
    /// This is the bug the `Entry`/`Note` split exists to make unrepresentable.
    /// When every log line was a message, app notices and failed calls were
    /// stored as things the *model* had said, and the next turn replayed them
    /// to it as its own prior words -- teaching it to answer in the voice of
    /// the plumbing. `messages()` is the only door between a plan's log and a
    /// model, so it is the thing worth pinning: notes never come through it,
    /// ordering survives, and the last user turn is still findable as the live
    /// prompt.
    #[test]
    fn notes_never_reach_the_model_and_the_prompt_survives_them() {
        let mut plan = Plan::opened(
            PlanId::new("plan-1"),
            CityId::new("c1"),
            "First question",
            &ModelChoice::new("mock", None),
            Workspace::in_place("/dev/testburg"),
            Isolation::Shared,
        );
        plan.note(
            NoteKind::Workspace,
            "Working in /dev/testburg/.kingdom/abc.",
        );
        plan.say(Speaker::Assistant, "First answer");
        plan.note(NoteKind::Failed, "The first request failed.");
        plan.say(Speaker::User, "Second question");

        let messages: Vec<_> = plan.messages().cloned().collect();
        assert_eq!(
            messages.iter().map(|u| u.body.as_str()).collect::<Vec<_>>(),
            vec!["First question", "First answer", "Second question"],
            "only utterances pass, and they keep their order"
        );

        // The prompt is the last thing the user said, even though a note landed
        // between the turns.
        let i = messages
            .iter()
            .rposition(|u| u.speaker == Speaker::User)
            .expect("the user has spoken");
        assert_eq!(messages[i].body, "Second question");
    }

    /// The same exclusion, now that the log holds a third kind of thing. A tool
    /// call must reach the model (a tool result it never sees is a tool call it
    /// makes again) while a note still must not, and both must arrive in the
    /// order they happened -- a provider that sees a result before its call is
    /// rebuilding a conversation that never took place.
    #[test]
    fn tool_calls_reach_the_model_in_order_and_notes_still_do_not() {
        let mut plan = Plan::opened(
            PlanId::new("plan-1"),
            CityId::new("c1"),
            "Run the tests",
            &ModelChoice::new("mock", None),
            Workspace::in_place("/dev/testburg"),
            Isolation::Shared,
        );
        plan.begin_tool_call(ToolCall::started(
            "call-1",
            "bash",
            serde_json::json!({ "cmd": "cargo test" }),
        ));
        plan.note(NoteKind::Failed, "The disk filled up.");
        assert!(plan.settle_tool_call("call-1", ToolOutcome::done("ok")));
        plan.say(Speaker::Assistant, "The tests pass.");

        let turns: Vec<_> = plan
            .turns()
            .map(|t| match t {
                Turn::Message(u) => format!("said:{}", u.body),
                Turn::Tool(d) => format!("did:{}:{}", d.tool, d.report()),
            })
            .collect();

        assert_eq!(
            turns,
            vec!["said:Run the tests", "did:bash:ok", "said:The tests pass.",],
            "a deed reaches the model, in place; a note does not reach it at all"
        );
    }

    /// Plans are the one thing disk cannot tell us again, so a record written
    /// before tool calls existed must still load. `Entry` is externally tagged,
    /// which makes a new variant additive -- but "should be additive" and "is"
    /// are different claims, and the cost of being wrong is a kingdom that will
    /// not open.
    #[test]
    fn a_plan_recorded_before_the_model_had_hands_still_loads() {
        let before_tool_calls = r#"{
            "id": "plan-old",
            "city": "c1",
            "title": "An older plan",
            "summary": "Drawn up before any of this",
            "prompt": "Do the thing",
            "model": "mock",
            "effort": null,
            "transcript": [
                { "Message": { "speaker": "User", "body": "Do the thing", "at": 1 } },
                { "Note": { "kind": "Workspace", "body": "Working in /tmp", "at": 2 } }
            ],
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
            serde_json::from_str(before_tool_calls).expect("an older plan record must still load");

        assert_eq!(plan.transcript.len(), 2);
        assert_eq!(
            plan.turns().count(),
            1,
            "the note is still excluded, and nothing invented a deed that never happened"
        );
    }

    /// A plan recorded before tool calls could name what they left behind must
    /// still load, and must not sprout artifacts nobody wrote.
    ///
    /// Same reasoning as the record above, and worth its own test for the same
    /// reason: `#[serde(default)]` *should* make the field additive, but
    /// "should" and "does" are different claims and the cost of being wrong is
    /// a kingdom that will not open.
    #[test]
    fn a_plan_recorded_before_artifacts_existed_still_loads() {
        let before_artifacts = r#"{
            "id": "plan-old",
            "city": "c1",
            "title": "An older plan",
            "summary": "",
            "prompt": "Look at the page",
            "model": "mock",
            "effort": null,
            "transcript": [
                { "Tool": {
                    "id": "call-1",
                    "tool": "browser_take_screenshot",
                    "input": {},
                    "outcome": { "Done": { "output": "Screenshot saved to /tmp/a.png." } },
                    "at": 1
                } }
            ],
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
            serde_json::from_str(before_artifacts).expect("an older plan record must still load");

        let Some(Entry::Tool(tool_call)) = plan.transcript.first() else {
            panic!("the deed must survive the load");
        };
        assert_eq!(tool_call.report(), "Screenshot saved to /tmp/a.png.");
        assert!(
            tool_call.artifacts().is_empty(),
            "absent means nothing was left behind, not a parse failure"
        );
    }

    /// Thinking recorded before opaque fields carried their key must still load.
    ///
    /// Older records hold `opaque` as a bare string, and `store::load` *skips a
    /// plan it cannot parse* rather than failing loudly -- so a deserialiser
    /// that rejected the old shape would not raise an error, it would quietly
    /// empty the user's rail. The stale blob itself is unreplayable (nothing
    /// recorded which field it arrived in, which is the whole bug this shape
    /// fixes) but losing a signature must not mean losing the plan.
    #[test]
    fn thinking_recorded_before_opaque_fields_were_keyed_still_loads() {
        let before_keys = r#"{ "text": "the title is read in sidebar.rs", "opaque": "c2lnbmVk" }"#;

        let reasoning: Reasoning =
            serde_json::from_str(before_keys).expect("an older record must still load");

        assert_eq!(
            reasoning.text.as_deref(),
            Some("the title is read in sidebar.rs"),
            "the prose is the half that can still be replayed, so it must survive"
        );
        assert!(
            reasoning.opaque.is_empty(),
            "an unkeyed blob cannot go back under a key it never recorded"
        );
    }

    /// What the browser is handed keeps the thinking it draws and drops the
    /// blob it cannot.
    ///
    /// The whole of the wire-size fix, pinned at the type that performs it. A
    /// long plan's record is mostly `opaque` -- 41% of the bytes across a real
    /// kingdom -- and none of it is ever rendered, so it is stripped on the way
    /// to a conversation. `text` must survive, because the conversation folds it
    /// away behind `thinking (N lines)` and a reader can open it.
    #[test]
    fn a_plan_bound_for_a_browser_keeps_its_prose_and_sheds_its_signature() {
        let mut thinking = Reasoning {
            text: Some("the title is read in sidebar.rs".to_string()),
            ..Reasoning::default()
        };
        thinking.opaque.insert(
            "signature".to_string(),
            serde_json::json!("c2lnbmVkLXRoaW5raW5n"),
        );

        let mut plan = Plan::opened(
            PlanId::new("plan-1"),
            CityId::new("c1"),
            "Fix the parser",
            &ModelChoice::new("mock", None),
            Workspace::in_place("/dev/testburg"),
            Isolation::Shared,
        );
        plan.begin_tool_call(
            ToolCall::started("call-1", "bash", serde_json::json!({})).in_reply(
                "reply-1",
                Some(thinking),
                None,
            ),
        );

        let sent = plan.for_wire();
        let Some(Entry::Tool(deed)) = sent.transcript.last() else {
            panic!("the deed must survive the crossing");
        };
        let carried = deed
            .reasoning
            .as_ref()
            .expect("the thinking is still there");

        assert_eq!(
            carried.text.as_deref(),
            Some("the title is read in sidebar.rs"),
            "the conversation draws the prose, so it must cross"
        );
        assert!(
            carried.opaque.is_empty(),
            "the signature is for the provider and is never drawn -- it must not cross"
        );
    }

    /// And the plan the *server* holds is untouched by having been sent.
    ///
    /// The failure this guards against is silent and expensive: the opaque half
    /// must be echoed back to the gateway byte for byte, and a gateway handed a
    /// thinking block whose signature has gone discards it and keeps accepting
    /// the request. So stripping in place -- rather than on a copy -- would
    /// not error anywhere. It would make long investigations wander and repeat
    /// themselves, which is the exact bug `Reasoning`'s own docs describe.
    #[test]
    fn sending_a_plan_to_a_browser_does_not_blind_the_one_the_server_keeps() {
        let mut thinking = Reasoning::default();
        thinking
            .opaque
            .insert("signature".to_string(), serde_json::json!("c2lnbmVk"));

        let mut plan = Plan::opened(
            PlanId::new("plan-1"),
            CityId::new("c1"),
            "Fix the parser",
            &ModelChoice::new("mock", None),
            Workspace::in_place("/dev/testburg"),
            Isolation::Shared,
        );
        plan.begin_tool_call(
            ToolCall::started("call-1", "bash", serde_json::json!({})).in_reply(
                "reply-1",
                Some(thinking),
                None,
            ),
        );

        let _sent = plan.for_wire();

        let Some(Entry::Tool(deed)) = plan.transcript.last() else {
            panic!("the deed is still on the server's plan");
        };
        assert_eq!(
            deed.reasoning
                .as_ref()
                .and_then(|r| r.opaque.get("signature")),
            Some(&serde_json::json!("c2lnbmVk")),
            "the plan the model is replayed from must keep its signature, under its own key"
        );
    }

    /// Nothing said is not the same as saying nothing, and only one of them is
    /// worth recording.
    ///
    /// A gateway that returns `""` or a stray newline beside its tool calls is
    /// not an agent that chose its words carefully. Stored, it would serialise
    /// into every plan document for no gain, replay to the model as an assistant
    /// turn that spoke to say nothing, and draw the user a bordered stripe of
    /// padding above a deed with no words in it.
    #[test]
    fn a_reply_that_said_nothing_records_nothing() {
        let blank = ToolCall::started("call-1", "bash", serde_json::json!({})).in_reply(
            "reply-1",
            None,
            Some("  \n ".to_string()),
        );
        assert_eq!(blank.narration, None, "whitespace is not a statement");

        let said = ToolCall::started("call-2", "bash", serde_json::json!({})).in_reply(
            "reply-1",
            None,
            Some("Running the tests before I touch anything.".to_string()),
        );
        assert_eq!(
            said.narration.as_deref(),
            Some("Running the tests before I touch anything."),
            "words the agent actually wrote are kept exactly as it wrote them"
        );
    }

    /// An outcome that names a file round-trips, and the two channels stay
    /// apart on the way through.
    ///
    /// The failure this pins is the one the design turns on: if artifacts ever
    /// serialise as images (or the reverse), `store.rs` would either drop the
    /// paths the conversation needs or persist the megabytes it must not.
    #[test]
    fn an_outcome_can_name_what_it_left_behind() {
        let outcome = ToolOutcome::produced(
            "Screenshot saved to shot.png.",
            vec![ToolArtifact {
                path: ".kingdom-browser-screenshot-1.png".into(),
                media_type: "image/png".into(),
            }],
        );

        let json = serde_json::to_string(&outcome).expect("an outcome must serialise");
        let read: ToolOutcome = serde_json::from_str(&json).expect("and come back");
        assert_eq!(read, outcome);

        let ToolOutcome::Done {
            images, artifacts, ..
        } = read
        else {
            panic!("a produced outcome is Done");
        };
        assert!(
            images.is_empty(),
            "naming a file must not put its bytes in front of a model"
        );
        assert_eq!(artifacts.len(), 1);
        assert!(artifacts[0].is_image());

        // An empty artifact list stays off the wire, so a plan document is not
        // littered with a key nearly every deed would carry empty.
        let plain = serde_json::to_string(&ToolOutcome::done("ok")).expect("serialises");
        assert!(!plain.contains("artifacts"), "got {plain}");
    }

    /// Stripping the pictures keeps the paths.
    ///
    /// The write path calls this on every save. Dropping artifacts alongside
    /// images would compile, pass every other test, and silently leave a
    /// reloaded conversation with nothing to show -- which is the whole feature.
    #[test]
    fn dropping_the_pictures_keeps_the_paths() {
        let outcome = ToolOutcome::seen(
            "Looked at shot.png.",
            vec![ToolImage {
                media_type: "image/png".into(),
                data: "aGVsbG8=".into(),
            }],
        )
        .leaving(vec![ToolArtifact {
            path: "shot.png".into(),
            media_type: "image/png".into(),
        }]);

        let ToolOutcome::Done {
            images, artifacts, ..
        } = outcome.without_images()
        else {
            panic!("still Done");
        };
        assert!(images.is_empty(), "the bytes must not reach the disk");
        assert_eq!(
            artifacts,
            vec![ToolArtifact {
                path: "shot.png".into(),
                media_type: "image/png".into(),
            }],
            "the path must survive, or a reloaded conversation has nothing to show"
        );
    }

    /// A subagent is a plan the user never asked for, so the readers that build
    /// *his* views must not show it -- while the reader the parent's
    /// conversation uses must find exactly the subagents of the call that sent
    /// them.
    ///
    /// Worth one test because this is a filter applied in several places from
    /// one predicate: the map reads `plans_in`, the rail reads `plans` with the
    /// same condition, and the tool call line reads `subagents_of`. The failure
    /// is silent in both directions -- a subagent in the rail is clutter, a
    /// subagent missing from `subagents_of` is a conversation that shows a call
    /// sending nothing.
    #[test]
    fn subagents_are_hidden_from_the_users_views_and_found_by_their_call() {
        let city = CityId::new("c1");
        let parent = Plan::opened(
            PlanId::new("plan-1"),
            city.clone(),
            "Work out what is slow",
            &ModelChoice::new("mock", None),
            Workspace::in_place("/dev/testburg"),
            Isolation::Shared,
        );

        let mut first = Plan::spawned(PlanId::new("plan-2"), &parent, "call-1", "Read the parser");
        first.status = PlanStatus::AwaitingReview;
        let second = Plan::spawned(PlanId::new("plan-3"), &parent, "call-1", "Read the loader");
        // A second round of subagents, under a different call.
        let later = Plan::spawned(PlanId::new("plan-4"), &parent, "call-2", "Read the cache");

        let kingdom = Kingdom {
            name: "Testburg".into(),
            root: "/dev".into(),
            cities: Vec::new(),
            windows_projects: None,
            plans: vec![parent.clone(), first, second, later],
            sandbox: false,
            items: Vec::new(),
            requests: Vec::new(),
        };

        assert_eq!(
            kingdom
                .plans_in(&city)
                .map(|p| p.id.clone())
                .collect::<Vec<_>>(),
            vec![PlanId::new("plan-1")],
            "the map must draw the requested plan only: subagents share its worktree, \
             so drawing them too would count one piece of work four times"
        );

        assert_eq!(
            kingdom.pending_plans().count(),
            0,
            "a subagent reports to the agent that sent it, never to the user"
        );

        assert_eq!(
            kingdom
                .subagents_of(&parent.id, "call-1")
                .map(|p| p.id.clone())
                .collect::<Vec<_>>(),
            vec![PlanId::new("plan-2"), PlanId::new("plan-3")],
            "a call finds its own subagents, in the order they were sent, and not \
             the ones a later call sent"
        );
    }

    /// A settled call must know when it ended, and a call the server died
    /// during must admit that it does not.
    ///
    /// The second half is the one worth pinning. Both paths settle a call and
    /// both look right in the transcript, but only one of them was actually
    /// watching a clock -- and the failure is silent: a plan interrupted
    /// overnight would report a nine-hour deed, which is wrong in a way that
    /// reads as information.
    #[test]
    fn a_settled_call_records_when_it_ended_unless_nobody_was_watching() {
        let mut plan = Plan::opened(
            PlanId::new("plan-1"),
            CityId::new("c1"),
            "Run the tests",
            &ModelChoice::new("mock", None),
            Workspace::in_place("/dev/testburg"),
            Isolation::Shared,
        );

        plan.begin_tool_call(ToolCall::started("call-1", "bash", serde_json::json!({})));
        plan.begin_tool_call(ToolCall::started("call-2", "bash", serde_json::json!({})));

        let in_flight = tool_call(&plan, "call-1");
        assert!(
            in_flight.settled_at.is_none() && in_flight.elapsed_ms().is_none(),
            "a call still running has not taken any length of time yet"
        );

        assert!(plan.settle_tool_call("call-1", ToolOutcome::done("ok")));
        let settled = tool_call(&plan, "call-1");
        assert!(
            settled.settled_at.is_some(),
            "a settled call knows when it ended"
        );
        assert!(
            settled.elapsed_ms().is_some_and(|ms| ms >= 0),
            "and can say how long it took"
        );

        assert!(plan.settle_tool_call_at_an_unknown_time("call-2", ToolOutcome::done("ok")));
        let reconciled = tool_call(&plan, "call-2");
        assert!(
            reconciled.settled_at.is_none() && reconciled.elapsed_ms().is_none(),
            "a call the server died during must not claim to have been timed: \
             stamping the moment of recovery would report the outage as the deed"
        );
    }

    /// A record written before deeds were timed must still load, and must not
    /// have a duration invented for it. Both fields are `#[serde(default)]`,
    /// which is a claim rather than a fact until something checks.
    #[test]
    fn a_deed_recorded_before_it_was_timed_still_loads() {
        let before_timing = r#"{
            "id": "plan-old",
            "city": "c1",
            "title": "An older plan",
            "summary": "Drawn up before anyone was counting",
            "prompt": "Do the thing",
            "model": "mock",
            "effort": null,
            "transcript": [
                { "Tool": {
                    "id": "call-1",
                    "tool": "bash",
                    "input": { "cmd": "cargo test" },
                    "outcome": { "Done": { "output": "ok" } },
                    "at": 1
                } }
            ],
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
            serde_json::from_str(before_timing).expect("an older plan record must still load");

        let call = tool_call(&plan, "call-1");
        assert!(call.settled_at.is_none() && call.waits.is_none());
        assert!(
            call.elapsed_ms().is_none(),
            "a deed nobody timed shows nothing, rather than a figure of zero"
        );
    }

    /// The distinction the whole rendering rests on: overrunning is a problem
    /// for a deadline and ordinary for patience. Inverting this is a one-word
    /// edit that no other test would catch, and it would have the conversation cry
    /// alarm over every long-running build.
    #[test]
    fn only_a_deadline_makes_overrunning_a_problem() {
        assert!(WaitBudget::Deadline { seconds: 15 }.overrunning_is_a_problem());
        assert!(!WaitBudget::Patience { seconds: 30 }.overrunning_is_a_problem());
        assert_eq!(WaitBudget::Patience { seconds: 30 }.seconds(), 30);
    }

    /// The one deed with a given id, for the tests above.
    fn tool_call<'a>(plan: &'a Plan, id: &str) -> &'a ToolCall {
        plan.transcript
            .iter()
            .find_map(|e| match e {
                Entry::Tool(d) if d.id == id => Some(d),
                _ => None,
            })
            .expect("the deed is in the log")
    }

    /// Plans are the one thing disk cannot tell us again, and `spawned_by` is a
    /// new field on a type that is already recorded. Additive-serde is a claim,
    /// not a fact, and the cost of being wrong is a kingdom that will not open.
    #[test]
    fn a_plan_recorded_before_subagents_existed_still_loads() {
        let before_subagents = r#"{
            "id": "plan-old",
            "city": "c1",
            "title": "An older plan",
            "summary": "Drawn up before the agent could send anyone",
            "prompt": "Do the thing",
            "model": "mock",
            "effort": null,
            "transcript": [
                { "Message": { "speaker": "User", "body": "Do the thing", "at": 1 } }
            ],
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
            serde_json::from_str(before_subagents).expect("an older plan record must still load");

        assert!(
            !plan.is_subagent(),
            "a plan recorded before subagents existed is the user's own work, and \
             must not be mistaken for something the agent sent"
        );
    }

    /// A plan with nothing but its opening request in the log.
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

    /// A discussion reads its run's worktree, can change nothing, and is kept
    /// off the map and out of the review queue: it is not work.
    #[test]
    fn a_discussion_is_read_only_and_is_not_work() {
        let run = working();
        let item = crate::work::WorkItemId::numbered(3);
        let talk = Plan::discussing(PlanId::new("plan-2"), &run, &item, "Fix it", "Why?");
        assert_eq!(talk.permissions, Permissions::ReadOnly);
        assert_eq!(talk.workspace, run.workspace);
        assert!(talk.is_discussion() && !talk.is_subagent());
        assert_eq!(talk.managed_by, None);

        let mut waiting = talk.clone();
        waiting.status = PlanStatus::AwaitingReview;
        let kingdom = Kingdom {
            name: "Testburg".into(),
            root: "/dev".into(),
            cities: Vec::new(),
            windows_projects: None,
            plans: vec![waiting],
            sandbox: false,
            items: Vec::new(),
            requests: Vec::new(),
        };
        assert_eq!(kingdom.plans_in(&run.city).count(), 0);
        assert_eq!(kingdom.pending_plans().count(), 0);
    }

    /// Queued words are heard oldest-first, and only when asked for.
    ///
    /// The order is the whole contract. `converse` drains at a round boundary
    /// and hands the result straight to the model, so a queue that reversed --
    /// or that dropped one in the middle -- would put the user's instructions
    /// in an order he never spoke them in, and the agent would act on the wrong
    /// one last.
    #[test]
    fn queued_words_are_heard_in_the_order_they_were_spoken() {
        let mut plan = working();
        let before = plan.transcript.len();

        plan.queue("first");
        plan.queue("second");
        plan.queue("third");

        assert_eq!(
            plan.transcript.len(),
            before,
            "queuing must not touch the log -- nobody has heard these yet"
        );

        assert_eq!(plan.hear_queued(), 3);
        assert!(
            plan.queued.is_empty(),
            "hearing must empty the queue, or the next round hears them twice"
        );

        let said: Vec<String> = plan.transcript[before..]
            .iter()
            .map(|entry| match entry {
                Entry::Message(m) => {
                    assert_eq!(m.speaker, Speaker::User);
                    m.body.clone()
                }
                other => panic!("queued words must land as messages, got {other:?}"),
            })
            .collect();
        assert_eq!(said, vec!["first", "second", "third"]);

        assert_eq!(
            plan.hear_queued(),
            0,
            "hearing an empty queue is a no-op, not a repeat"
        );
    }

    /// The user can take words back, and only the ones he named.
    #[test]
    fn withdrawing_queued_words_leaves_their_neighbours_alone() {
        let mut plan = working();
        let first = plan.queue("first");
        let second = plan.queue("second");
        let third = plan.queue("third");

        assert!(plan.unqueue(&second));
        assert!(
            !plan.unqueue(&second),
            "withdrawing the same words twice must be reported, not silently \
             accepted -- the second call is a race with the drain, already lost"
        );
        assert!(!plan.unqueue("plan-1-nothing-like-this"));

        let left: Vec<&str> = plan.queued.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(left, vec![first.as_str(), third.as_str()]);

        plan.hear_queued();
        let said: Vec<&str> = plan
            .transcript
            .iter()
            .filter_map(|e| match e {
                Entry::Message(m) => Some(m.body.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            !said.contains(&"second"),
            "words withdrawn before they were heard must never reach the agent"
        );
    }

    /// The invariant that keeps a queue out of a turn already in flight.
    ///
    /// [`Plan::turns`] is the single doorway between a plan's log and anything
    /// that talks to a model, and `converse` reads it afresh on every round. A
    /// queued message visible there would be picked up mid-round and spliced
    /// between a tool call and its result -- a conversation that never
    /// happened -- which is the whole reason the queue is a field of its own
    /// rather than an early `say`.
    #[test]
    fn queued_words_are_not_a_turn_until_they_are_heard() {
        let mut plan = working();
        let before = plan.turns().count();

        plan.queue("do not read this yet");
        assert_eq!(
            plan.turns().count(),
            before,
            "a queued message must be invisible to anything briefing a model"
        );

        plan.hear_queued();
        assert_eq!(
            plan.turns().count(),
            before + 1,
            "and visible the moment it is heard"
        );
    }

    /// A plan written before the user could speak over the agent still loads,
    /// with nothing waiting on it. Being wrong here is a kingdom that will not
    /// open, which is why the claim is tested rather than assumed of
    /// `#[serde(default)]`.
    #[test]
    fn a_plan_recorded_before_words_could_be_queued_still_loads() {
        let before_queueing = r#"{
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

        let plan: Plan =
            serde_json::from_str(before_queueing).expect("an older plan record must still load");

        assert!(
            plan.queued.is_empty(),
            "a plan from before the queue existed has nothing waiting on it"
        );
    }

    /// The ordinary case: a message, gone, and the model never sees it again.
    #[test]
    fn deleting_a_message_removes_it_from_what_a_model_is_shown() {
        let mut plan = working();
        plan.say(Speaker::Assistant, "I will start by reading the file");
        let index = plan.transcript.len() - 1;

        plan.delete_entry(index)
            .expect("an ordinary message can be removed");

        assert!(
            plan.messages()
                .all(|m| m.body != "I will start by reading the file"),
            "a deleted message must not be replayed to the model"
        );
        assert!(
            plan.transcript
                .iter()
                .any(|e| matches!(e, Entry::Note(n) if n.kind == NoteKind::Deleted)),
            "the record shows that something was removed, even though it \
             cannot show what"
        );
    }

    /// A tool call still running has no result yet to judge, and the agent has
    /// already sent it -- removing it from the log would not stop the call, it
    /// would only make the record deny the model is doing anything at all.
    #[test]
    fn a_call_still_running_cannot_be_deleted() {
        let mut plan = working();
        plan.begin_tool_call(ToolCall::started("t1", "bash", serde_json::json!({})));
        let index = plan.transcript.len() - 1;

        assert!(
            plan.delete_entry(index).is_err(),
            "a call with no outcome yet must be refused"
        );
        assert_eq!(
            plan.transcript.len(),
            index + 1,
            "a refused deletion must leave the transcript untouched"
        );
    }

    /// Kingdom's own notices are the plan's honest record of what happened to
    /// it, including of a deletion. A deletion that could remove *itself*
    /// would let the erasure of a message erase its own trace as well.
    #[test]
    fn a_note_kingdom_left_cannot_be_deleted() {
        let mut plan = working();
        plan.note(NoteKind::Workspace, "Working in /dev/testburg.");
        let index = plan.transcript.len() - 1;

        assert!(
            plan.delete_entry(index).is_err(),
            "a note is Kingdom's own record and must not be erasable"
        );
    }

    /// An index that no longer names anything -- past the end, most often a
    /// stale tab racing a second deletion -- is refused rather than panicking
    /// or silently doing nothing.
    #[test]
    fn deleting_an_out_of_range_index_is_refused() {
        let mut plan = working();
        assert!(plan.delete_entry(99).is_err());
    }

    /// A reply that asked for three things at once is one decision, and the
    /// narration explaining it belongs to the reply, not to whichever one of
    /// its calls happens to carry it. Deleting the first call of that batch
    /// must not take the explanation down with it.
    #[test]
    fn deleting_the_first_call_of_a_batch_hands_its_narration_on() {
        let mut plan = working();
        let mut first = ToolCall::started("t1", "bash", serde_json::json!({"cmd": "ls"}));
        first.batch = Some("batch-1".to_string());
        first.narration = Some("I'll look at what's here first.".to_string());
        plan.begin_tool_call(first);
        plan.settle_tool_call(
            "t1",
            ToolOutcome::Done {
                output: "Cargo.toml".to_string(),
                artifacts: Vec::new(),
                images: Vec::new(),
            },
        );

        let mut second = ToolCall::started("t2", "bash", serde_json::json!({"cmd": "pwd"}));
        second.batch = Some("batch-1".to_string());
        plan.begin_tool_call(second);
        plan.settle_tool_call(
            "t2",
            ToolOutcome::Done {
                output: "/dev/testburg".to_string(),
                artifacts: Vec::new(),
                images: Vec::new(),
            },
        );

        let first_index = plan
            .transcript
            .iter()
            .position(|e| matches!(e, Entry::Tool(t) if t.id == "t1"))
            .unwrap();
        plan.delete_entry(first_index)
            .expect("a settled call can be removed");

        let Some(Entry::Tool(survivor)) = plan
            .transcript
            .iter()
            .find(|e| matches!(e, Entry::Tool(t) if t.id == "t2"))
        else {
            panic!("the surviving call of the batch must still be in the transcript");
        };
        assert_eq!(
            survivor.narration.as_deref(),
            Some("I'll look at what's here first."),
            "the reply's own words must not vanish with one of its calls"
        );
    }
}
