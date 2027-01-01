//! Model access: what the user can see about which model drafts and how hard it thinks.

use serde::{Deserialize, Serialize};

/// Whether a credential could be obtained.
///
/// This is a *description* of the credential's state, never the credential
/// itself -- it crosses the wire to the browser, so it must stay free of
/// anything secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CredentialState {
    /// Not needed, or successfully obtained.
    Ready,
    /// Nothing configured to obtain one with.
    Missing,
    /// Something was configured, and it failed.
    Failed,
}

/// How hard a model is asked to think.
///
/// Deliberately *not* a number: providers name discrete levels and accept only
/// the ones a given model declares, so an ordering with arbitrary intermediate
/// values would invent requests no gateway would accept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ModelEffort {
    /// Every level, weakest first. Used to keep the picker's row in a stable,
    /// meaningful order regardless of what order a provider lists them in.
    pub const ALL: [ModelEffort; 7] = [
        ModelEffort::None,
        ModelEffort::Minimal,
        ModelEffort::Low,
        ModelEffort::Medium,
        ModelEffort::High,
        ModelEffort::Xhigh,
        ModelEffort::Max,
    ];

    /// The name the provider expects on the wire.
    pub fn wire_name(&self) -> &'static str {
        match self {
            ModelEffort::None => "none",
            ModelEffort::Minimal => "minimal",
            ModelEffort::Low => "low",
            ModelEffort::Medium => "medium",
            ModelEffort::High => "high",
            ModelEffort::Xhigh => "xhigh",
            ModelEffort::Max => "max",
        }
    }

    /// Parses a level as a provider spells it. Unknown levels are dropped
    /// rather than guessed at: sending an invented one earns an opaque 400.
    pub fn from_wire(name: &str) -> Option<ModelEffort> {
        ModelEffort::ALL
            .into_iter()
            .find(|e| e.wire_name().eq_ignore_ascii_case(name.trim()))
    }
}

/// What a prompt is drafted with.
///
/// `effort: None` means *the model's own default*, which is a different request
/// from any explicit level -- the field is omitted entirely rather than sent as
/// `"none"`, which is itself a level some models accept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelChoice {
    /// Namespaced model id, e.g. `"copilot/claude-opus-5"` or `"mock"`.
    pub model: String,
    pub effort: Option<ModelEffort>,
}

impl ModelChoice {
    pub fn new(model: impl Into<String>, effort: Option<ModelEffort>) -> Self {
        Self {
            model: model.into(),
            effort,
        }
    }

    /// Which backend serves this model. Derived from the id rather than held
    /// separately, so the backend and the model can never disagree -- a plan
    /// drawn by Copilot cannot be re-drafted by the mock because some other
    /// setting drifted.
    ///
    /// The segment before the `/`, or the whole id when there is none:
    /// `copilot/claude-opus-5` is served by `copilot`, `mock` by `mock`.
    pub fn namespace(&self) -> &str {
        match self.model.split_once('/') {
            Some((namespace, _)) => namespace,
            None => &self.model,
        }
    }

    /// The name the provider knows this model by, with the namespace stripped.
    pub fn api_name(&self) -> &str {
        match self.model.split_once('/') {
            Some((_, name)) => name,
            None => &self.model,
        }
    }

    /// The same standing wish, aimed at another model.
    ///
    /// The effort is carried across **unfiltered**, on purpose. Whether a level
    /// can actually be sent is [`ModelCatalogue::resolve`]'s decision, and it
    /// makes it on every path that reaches a provider -- the chip's own memo and
    /// `api::begin_plan`. Filtering a second time here would not make the wire
    /// any safer; it would only mean that passing through a model with no effort
    /// control destroys a preference the user set deliberately.
    ///
    /// So the stored effort is a *standing wish*, not a promise about the model
    /// currently selected: forgotten when the user asks for the model's own
    /// default, and at no other time.
    pub fn with_model(&self, model: impl Into<String>) -> ModelChoice {
        ModelChoice {
            model: model.into(),
            effort: self.effort,
        }
    }

    /// How the choice reads in the rail and on the map, e.g.
    /// `claude-opus-5 · high`.
    pub fn label(&self) -> String {
        match self.effort {
            Some(effort) => format!("{} \u{b7} {}", self.api_name(), effort.wire_name()),
            None => self.api_name().to_string(),
        }
    }
}

/// One selectable model, as the picker renders it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOption {
    /// Namespaced id, matching [`ModelChoice::model`].
    pub id: String,
    /// Human name, e.g. `"Claude Opus 5"`.
    pub label: String,
    /// Who makes it, for grouping: `"Anthropic"`, `"OpenAI"`, `"Offline"`.
    pub vendor: String,
    pub context_window: usize,
    /// Surfaced above the fold, before the user expands the full list.
    pub recommended: bool,
    /// The effort levels this model declares. Empty means it has no effort
    /// control at all, and the picker hides the row rather than offering
    /// levels that would be refused.
    pub efforts: Vec<ModelEffort>,
    /// Whether this model can be handed tools.
    ///
    /// A model that cannot is still offered -- it drafts perfectly good prose,
    /// and the user choosing a cheaper model should get a weaker answer rather
    /// than an error. What it changes is the request: sending tools to a model
    /// that does not take them earns an opaque rejection from the gateway, so
    /// the turn is built without them and the system prompt says so.
    ///
    /// Defaults to false on the wire so a record written before this field
    /// existed degrades to the safe direction: prose, rather than a request the
    /// gateway refuses.
    #[serde(default)]
    pub can_act: bool,
    /// Whether this model can be shown a picture.
    ///
    /// Same shape and same asymmetry as [`ModelOption::can_act`]: a model that
    /// cannot see is still perfectly good at everything else, so it stays in
    /// the picker and is simply never offered `read_image`. Sending an image to
    /// one that cannot take it fails the whole turn with a gateway error, while
    /// withholding it from one that could merely means the user's model works
    /// the way it did last week. The costs of guessing wrong are not
    /// symmetric, so absent is taken as "no".
    #[serde(default)]
    pub can_see: bool,
    /// The most output tokens this model will produce in one reply, as its
    /// catalogue entry declared.
    ///
    /// Reasoning is billed against this budget, so it is not merely "how long
    /// an answer can be": a model at high effort can spend the whole of a small
    /// budget thinking and return empty content, which reads as a refusal and
    /// fails the plan. A fixed constant here was wrong in both directions --
    /// too small for a reasoning model, wasteful for a small one -- and went
    /// stale as the catalogue moved.
    ///
    /// **Absent means fall back, not drop.** [`ModelOption::context_window`]
    /// treats a missing value as grounds to omit the model entirely, reasoning
    /// that a guess is something the user acts on. That does not apply here:
    /// this number is never shown to anyone, it only sizes a request, and
    /// hiding a working model over a field its provider declined to declare
    /// would be the worse outcome. So `None` is a usable state and the caller
    /// picks a generous default.
    #[serde(default)]
    pub max_output_tokens: Option<usize>,
}

/// Everything the picker needs, plus why it might be shorter than expected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalogue {
    pub options: Vec<ModelOption>,
    /// What a user who has never chosen gets.
    pub default_id: String,
    /// Whether the environment pins the offline model, as it does for a
    /// rehearsal. Told apart from a default that is offline only because no
    /// credential works, where a model the user chose is still his choice.
    #[serde(default)]
    pub pinned_offline: bool,
    pub credential: CredentialState,
    /// Plain-language detail: where the catalogue came from, or why it is thin.
    pub detail: String,
}

impl ModelCatalogue {
    pub fn option(&self, id: &str) -> Option<&ModelOption> {
        self.options.iter().find(|o| o.id == id)
    }

    /// Resolves a remembered choice against what is actually available now.
    ///
    /// A model that has left the catalogue, or an effort it no longer declares,
    /// degrades to the nearest valid thing instead of erroring. The user's
    /// browser storage outlives any given catalogue, so a stale value there must
    /// never be able to wedge the dock.
    pub fn resolve(&self, wanted: Option<&ModelChoice>) -> ModelChoice {
        let id = wanted
            .map(|c| c.model.as_str())
            .filter(|id| self.option(id).is_some())
            .unwrap_or(&self.default_id)
            .to_string();

        // Only keep an effort the chosen model actually offers -- an effort
        // carried over from a different model is exactly how you earn a 400.
        let effort = wanted.and_then(|c| c.effort).filter(|e| {
            self.option(&id)
                .is_some_and(|option| option.efforts.contains(e))
        });

        ModelChoice { model: id, effort }
    }
}

// ---------------------------------------------------------------------------
// Crown Resources & Leases -- removed, deliberately
// ---------------------------------------------------------------------------
//
// This file used to carry `Resource`, `ResourceKind`, `Lease`, `LeaseMode` and
// a lease compatibility matrix, on the theory that arbitrating shared machine
// resources was the core of the product.
//
// They were removed because they never arbitrated anything. Exactly one code
// path ever took a lease (drafting, to read a city), it only ever asked for
// `Shared`, and shared always composes with shared -- so a refusal required an
// `Exclusive` holder that no runtime code ever created. Every blocked plan and
// every red thread on the map came from fabricated sample data. A mechanism
// nobody can reach is worse than no mechanism: it invites building on a
// guarantee that was never enforced.
//
// What survives is the half that was real: a plan records what it is busy with
// while it works. See `Plan::working_on`.
//
// Arbitration earns its place back the moment plans get hands -- running a
// command, binding a port, writing a file. That is when two plans can genuinely
// collide, and it should be rebuilt then, against a real collision, rather than
// kept warm for a caller that does not exist yet.
