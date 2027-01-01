//! Drafting via GitHub Copilot's chat completions API, and the catalogue of
//! models it will serve.
//!
//! Both halves live here because they are the same backend's business: what
//! Copilot offers and how Copilot is called change together, and splitting them
//! was what made "which provider" a concept separate from "which model".
//!
//! Building a request and reading a reply are [`super::chat`]'s, shared with
//! every other provider that speaks that format.

use super::chat::{chat_from_stream, content_text, messages, request_body, send};
use super::{credential, Answer, Brief, Model, ModelError, Provider, ProviderCatalogue};
use factory_core::{CredentialState, ModelChoice, ModelEffort, ModelOption};
use serde_json::{json, Value};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const ENDPOINT: &str = "https://api.githubcopilot.com/chat/completions";
/// OpenAI's Responses API. Copilot serves its newer OpenAI, xAI and Microsoft
/// models (GPT-5.x/6.x, Grok, MAI) through this endpoint only.
const RESPONSES_URL: &str = "https://api.githubcopilot.com/responses";
const MODELS_ENDPOINT: &str = "https://api.githubcopilot.com/models";

/// The id namespace this provider owns. Every option it offers is `copilot/…`,
/// which is what routes a choice back here.
pub const NAMESPACE: &str = "copilot";

/// Copilot's gateway rejects requests that do not identify a known integration,
/// so these two headers are required, not decorative.
pub const INTEGRATION_ID: &str = "copilot-cli";
pub const EDITOR_VERSION: &str = "CopilotCLI/1.0.78";

/// How long a fetched catalogue is reused. Opening the picker must not cost an
/// HTTP round trip every time, and the model list moves far slower than this.
const TTL: Duration = Duration::from_secs(10 * 60);

/// Surfaced above the fold, and the pool the opening default is drawn from.
/// Everything else is still listed, behind the picker's "show all" toggle.
const RECOMMENDED: &[&str] = &[
    "claude-opus-5.5",
    "claude-sonnet-5.5",
    "gpt-6.1-sol",
    "gemini-3.6-flash",
];

/// Legacy models that add noise to the picker without adding capability, plus
/// one internal utility model that is not a chat model at all.
const SKIP: &[&str] = &[
    "gpt-3.5-turbo",
    "gpt-3.5-turbo-0613",
    "gpt-4",
    "gpt-4-0613",
    "gpt-4-o-preview",
    "gpt-4o-2024-05-13",
    "trajectory-compaction",
];

/// Copilot reports a raw model family; the user thinks in vendors.
const VENDOR_BY_PREFIX: &[(&str, &str)] = &[
    ("claude", "Anthropic"),
    ("gemini", "Google"),
    ("grok", "xAI"),
    ("mai-", "Microsoft"),
    ("gpt-", "OpenAI"),
    ("o1", "OpenAI"),
    ("o3", "OpenAI"),
];

/// The two wire formats we speak. A model offering neither is filtered out
/// rather than listed and broken; one offering both is sent chat completions.
const CHAT_ENDPOINT: &str = "/chat/completions";
const RESPONSES_ENDPOINT: &str = "/responses";

static CACHE: Mutex<Option<(Vec<ModelOption>, Instant)>> = Mutex::new(None);

/// Api names of models that must be called through `/responses`. Kept beside
/// the catalogue rather than on `ModelOption`, because which wire format a
/// model speaks is this provider's business, not the picker's.
static RESPONSES_ONLY: Mutex<Option<std::collections::HashSet<String>>> = Mutex::new(None);

/// Which endpoint a `/models` entry should be called through, if either.
/// Older models omit the endpoint list entirely; those are chat-only.
fn wire_of(model: &Value) -> Option<Wire> {
    let Some(endpoints) = model["supported_endpoints"].as_array() else {
        return Some(Wire::Chat);
    };
    let has = |name: &str| endpoints.iter().any(|e| e.as_str() == Some(name));
    if has(CHAT_ENDPOINT) {
        Some(Wire::Chat)
    } else if has(RESPONSES_ENDPOINT) {
        Some(Wire::Responses)
    } else {
        None
    }
}

/// The request format a model is spoken to in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wire {
    Chat,
    Responses,
}

fn responses_only(payload: &Value) -> std::collections::HashSet<String> {
    payload["data"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter(|m| wire_of(m) == Some(Wire::Responses))
        .filter_map(|m| m["id"].as_str().map(str::to_string))
        .collect()
}

// ---------------------------------------------------------------------------
// The provider: what Copilot will serve, and how to open one of its models
// ---------------------------------------------------------------------------

pub struct CopilotProvider;

#[async_trait::async_trait]
impl Provider for CopilotProvider {
    fn namespace(&self) -> &'static str {
        NAMESPACE
    }

    /// Read live from `/models` rather than hard-coded, because the catalogue
    /// changes on the order of weeks and a stale local list would offer models
    /// that 404 while hiding ones that work.
    ///
    /// A failure yields no models and says why, rather than erroring: the
    /// picker stays usable and the user is told what to fix, which is more
    /// useful than an empty list and a toast.
    async fn catalogue(&self) -> ProviderCatalogue {
        if let Some(options) = cached() {
            return ProviderCatalogue {
                options,
                credential: CredentialState::Ready,
                detail: "Catalogue from GitHub Copilot.".to_string(),
            };
        }

        let cred = match credential::resolve(Some(credential::DEFAULT_COPILOT_HELPER)).await {
            Ok(cred) => cred,
            Err(credential::CredentialError::NotConfigured) => {
                return ProviderCatalogue {
                    options: Vec::new(),
                    credential: CredentialState::Missing,
                    detail: "No Copilot models: set KINGDOM_API_KEY to a token, or \
                             KINGDOM_API_KEY_HELPER to a command that prints one."
                        .to_string(),
                };
            }
            Err(e) => {
                return ProviderCatalogue {
                    options: Vec::new(),
                    credential: CredentialState::Failed,
                    detail: format!("No Copilot models: {e}."),
                };
            }
        };

        match fetch(&cred.token).await {
            Ok(options) => {
                store(&options);
                let detail = format!(
                    "{} models from GitHub Copilot, via {}.",
                    options.len(),
                    cred.source.describe()
                );
                ProviderCatalogue {
                    options,
                    credential: CredentialState::Ready,
                    detail,
                }
            }
            Err(e) => ProviderCatalogue {
                options: Vec::new(),
                credential: CredentialState::Failed,
                detail: e,
            },
        }
    }

    async fn open(&self, choice: &ModelChoice) -> Result<Box<dyn Model>, ModelError> {
        let cred = credential::resolve(Some(credential::DEFAULT_COPILOT_HELPER)).await?;
        // Read from the catalogue rather than recorded on the plan: whether a
        // model takes tools is a fact about the model that can change under us,
        // and a plan opened last week must not keep sending tools to something
        // that has since stopped accepting them. The catalogue is cached, so
        // this is normally free.
        let entry = self
            .catalogue()
            .await
            .options
            .into_iter()
            .find(|o| o.id == choice.model);
        let can_act = entry.as_ref().is_some_and(|o| o.can_act);
        let can_see = entry.as_ref().is_some_and(|o| o.can_see);
        // Read from the same live entry, and for the same reason: a plan opened
        // last week must be measured against the window the model has today,
        // not the one it had when the plan was recorded.
        let context_window = entry.as_ref().map_or(0, |o| o.context_window);
        // Same road as `can_act`, and for the same reason: a fact about the
        // model, read from the model, rather than a constant that is wrong for
        // everything except whatever it was tuned against.
        let max_output_tokens = entry.as_ref().and_then(|o| o.max_output_tokens);
        // A model that declares reasoning levels thinks before it answers. See
        // `ToolSpec::for_model` for why that decides whether it sees `think`.
        let reasons = entry.as_ref().is_some_and(|o| !o.efforts.is_empty());
        let api_name = choice
            .model
            .split_once('/')
            .map_or(&*choice.model, |(_, n)| n);
        let wire = match RESPONSES_ONLY.lock() {
            Ok(set) if set.as_ref().is_some_and(|s| s.contains(api_name)) => Wire::Responses,
            _ => Wire::Chat,
        };

        Ok(Box::new(
            CopilotModel::new(
                cred.token,
                &choice.model,
                choice.effort,
                can_act,
                can_see,
                context_window,
                max_output_tokens,
            )
            .reasoning(reasons)
            .wire(wire),
        ))
    }
}

async fn fetch(token: &str) -> Result<Vec<ModelOption>, String> {
    let response = reqwest::Client::new()
        .get(MODELS_ENDPOINT)
        .bearer_auth(token)
        .header("Copilot-Integration-Id", INTEGRATION_ID)
        .header("Editor-Version", EDITOR_VERSION)
        .send()
        .await
        .map_err(|e| format!("Could not reach the model catalogue: {e}."))?;

    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|e| format!("Could not read the model catalogue: {e}."))?;

    if !status.is_success() {
        return Err(format!(
            "Copilot returned {} for the model catalogue.",
            status.as_u16()
        ));
    }

    let parsed: Value =
        serde_json::from_str(&body).map_err(|e| format!("Unreadable model catalogue: {e}."))?;

    if let Ok(mut set) = RESPONSES_ONLY.lock() {
        *set = Some(responses_only(&parsed));
    }
    Ok(parse(&parsed))
}

/// Turns Copilot's `/models` payload into picker entries.
///
/// Every filter here is a refusal to guess: a model whose shape we do not
/// recognise is dropped rather than listed with invented capabilities, because
/// a listed-but-broken model costs the user a prompt to discover.
fn parse(payload: &Value) -> Vec<ModelOption> {
    let mut options: Vec<ModelOption> = payload["data"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter_map(parse_one)
        .collect();

    // Recommended first, then alphabetical: a stable order, so the picker does
    // not reshuffle itself between openings.
    options.sort_by(|a, b| {
        b.recommended
            .cmp(&a.recommended)
            .then_with(|| a.id.cmp(&b.id))
    });
    options
}

fn parse_one(model: &Value) -> Option<ModelOption> {
    let api_name = model["id"].as_str()?;
    if SKIP.contains(&api_name) {
        return None;
    }

    let capabilities = &model["capabilities"];
    if capabilities["type"].as_str() != Some("chat") {
        return None;
    }

    wire_of(model)?;

    // No declared window means we do not know how much this model can hold, and
    // a guess here would be a guess the user acts on.
    let context_window = capabilities["limits"]["max_context_window_tokens"].as_u64()? as usize;

    let efforts = capabilities["supports"]["reasoning_effort"]
        .as_array()
        .map(|levels| {
            let declared: Vec<ModelEffort> = levels
                .iter()
                .filter_map(|l| l.as_str())
                .filter_map(ModelEffort::from_wire)
                .collect();
            // Weakest first, whatever order the provider listed them in.
            ModelEffort::ALL
                .into_iter()
                .filter(|e| declared.contains(e))
                .collect()
        })
        .unwrap_or_default();

    Some(ModelOption {
        id: format!("{NAMESPACE}/{api_name}"),
        label: model["name"].as_str().unwrap_or(api_name).to_string(),
        vendor: vendor(api_name).to_string(),
        context_window,
        recommended: RECOMMENDED.contains(&api_name),
        efforts,
        // Absent is taken as "no", not as "probably": a model that cannot take
        // tools and is sent them anyway fails the whole turn with an opaque
        // gateway error, where one that can and is not merely answers in prose.
        // The costs of guessing wrong are not symmetric.
        can_act: capabilities["supports"]["tool_calls"]
            .as_bool()
            .unwrap_or(false),
        // Copilot spells this on the model itself rather than under `supports`,
        // so both are read: the catalogue is not ours and has moved this sort
        // of flag before. Absent from both is taken as "cannot see", for the
        // same asymmetry as `can_act` above.
        can_see: capabilities["supports"]["vision"]
            .as_bool()
            .or_else(|| capabilities["vision"].as_bool())
            .or_else(|| model["vision"].as_bool())
            .unwrap_or(false),
        // Several spellings, for the same reason `can_see` reads three: the
        // catalogue is not ours. Absent is a usable state here rather than
        // grounds to drop the model -- see the field's own doc.
        max_output_tokens: ["max_output_tokens", "max_completion_tokens"]
            .iter()
            .find_map(|key| capabilities["limits"][*key].as_u64())
            .map(|n| n as usize),
    })
}

fn vendor(api_name: &str) -> &'static str {
    VENDOR_BY_PREFIX
        .iter()
        .find(|(prefix, _)| api_name.starts_with(prefix))
        .map(|(_, vendor)| *vendor)
        .unwrap_or("Copilot")
}

fn cached() -> Option<Vec<ModelOption>> {
    let cache = CACHE.lock().ok()?;
    let (options, expires) = cache.as_ref()?;
    (Instant::now() < *expires).then(|| options.clone())
}

fn store(options: &[ModelOption]) {
    if let Ok(mut cache) = CACHE.lock() {
        *cache = Some((options.to_vec(), Instant::now() + TTL));
    }
}

// ---------------------------------------------------------------------------
// The model: one Copilot model, ready to draft
// ---------------------------------------------------------------------------

pub struct CopilotModel {
    token: String,
    /// The namespaced id, e.g. `copilot/claude-opus-5`. Stored namespaced and
    /// sliced for the wire name, so what the plan records and what is sent can
    /// never disagree.
    id: String,
    /// `None` means the model's own default, which is a *different request*
    /// from any explicit level -- see [`request_body`].
    effort: Option<ModelEffort>,
    /// Whether this model takes tools, as its catalogue entry declared.
    can_act: bool,
    /// Whether this model can be shown an image, as its catalogue declared.
    can_see: bool,
    /// Whether this model reasons natively, as its catalogue declared.
    reasons: bool,
    /// How much this model will hold, as its catalogue declared. `0` when it
    /// declared nothing, which yields no reading rather than a guess.
    context_window: usize,
    /// The model's declared output budget, or `None` to fall back. See
    /// [`factory_core::ModelOption::max_output_tokens`] and [`FALLBACK_OUTPUT_TOKENS`].
    max_output_tokens: Option<usize>,
    /// Which endpoint this model is spoken to through.
    wire: Wire,
    http: reqwest::Client,
}

impl CopilotModel {
    pub fn new(
        token: String,
        id: impl Into<String>,
        effort: Option<ModelEffort>,
        can_act: bool,
        can_see: bool,
        context_window: usize,
        max_output_tokens: Option<usize>,
    ) -> Self {
        Self {
            token,
            id: id.into(),
            effort,
            can_act,
            can_see,
            reasons: false,
            context_window,
            max_output_tokens,
            wire: Wire::Chat,
            http: reqwest::Client::new(),
        }
    }

    /// Records whether this model reasons natively. See [`Model::reasons`].
    pub fn reasoning(mut self, reasons: bool) -> Self {
        self.reasons = reasons;
        self
    }

    fn wire(mut self, wire: Wire) -> Self {
        self.wire = wire;
        self
    }

    /// The name Copilot knows this model by, with the namespace stripped.
    fn api_name(&self) -> &str {
        match self.id.split_once('/') {
            Some((_, name)) => name,
            None => &self.id,
        }
    }

    /// Sends one request to `url` and reads the reply.
    async fn post(&self, url: &str, request: &Value) -> Result<Answer, ModelError> {
        let http = self
            .http
            .post(url)
            .bearer_auth(&self.token)
            .header("Copilot-Integration-Id", INTEGRATION_ID)
            .header("Editor-Version", EDITOR_VERSION);
        let read = match self.wire {
            Wire::Chat => chat_from_stream,
            Wire::Responses => |body: &str| {
                serde_json::from_str(body)
                    .map(|parsed| chat_from_responses(&parsed))
                    .map_err(|e| ModelError::Transport(format!("unreadable response: {e}")))
            },
        };
        send("Copilot", &self.id, http, request, read).await
    }
}

#[async_trait::async_trait]
impl Model for CopilotModel {
    async fn take_turn(&self, brief: &Brief) -> Result<Answer, ModelError> {
        let request = request_body(
            self.api_name(),
            self.effort,
            messages(brief, self.can_see),
            &brief.tools,
            self.max_output_tokens,
        );
        let (request, url) = match self.wire {
            Wire::Chat => (request, ENDPOINT),
            Wire::Responses => (responses_body(&request), RESPONSES_URL),
        };
        self.post(url, &request).await
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn can_act(&self) -> bool {
        self.can_act
    }

    fn can_see(&self) -> bool {
        self.can_see
    }

    fn reasons(&self) -> bool {
        self.reasons
    }

    fn context_window(&self) -> usize {
        self.context_window
    }
}

/// Translates a finished chat-completions request into the Responses API.
///
/// Done as a translation of the chat body rather than a second history walker,
/// so shedding, batching and picture placement are decided once, in
/// [`messages`], for both wire formats.
fn responses_body(chat: &Value) -> Value {
    let mut instructions = Vec::new();
    let mut input = Vec::new();

    for message in chat["messages"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        match message["role"].as_str().unwrap_or_default() {
            "system" => instructions.push(content_text(&message["content"])),
            "tool" => input.push(json!({
                "type": "function_call_output",
                "call_id": message["tool_call_id"],
                "output": content_text(&message["content"]),
            })),
            role => {
                let assistant = role == "assistant";
                let parts: Vec<Value> = match &message["content"] {
                    Value::String(text) if !text.is_empty() => vec![text_part(text, assistant)],
                    Value::Array(parts) => parts
                        .iter()
                        .filter_map(|part| match part["type"].as_str() {
                            Some("text") => part["text"].as_str().map(|t| text_part(t, assistant)),
                            Some("image_url") => Some(json!({
                                "type": "input_image",
                                "image_url": part["image_url"]["url"],
                            })),
                            _ => None,
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                if !parts.is_empty() {
                    input.push(json!({ "type": "message", "role": role, "content": parts }));
                }
                for call in message["tool_calls"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": call["id"],
                        "name": call["function"]["name"],
                        "arguments": call["function"]["arguments"],
                    }));
                }
            }
        }
    }

    let mut body = json!({
        "model": chat["model"],
        "instructions": instructions.join("\n\n"),
        "input": input,
        "max_output_tokens": chat["max_tokens"],
        "store": false,
    });
    if let Some(effort) = chat["reasoning_effort"].as_str() {
        body["reasoning"] = json!({ "effort": effort, "summary": "auto" });
    }
    if let Some(tools) = chat["tools"].as_array() {
        body["tools"] = json!(tools
            .iter()
            .map(|t| json!({
                "type": "function",
                "name": t["function"]["name"],
                "description": t["function"]["description"],
                "parameters": t["function"]["parameters"],
                // Said outright because this API assumes `true`, which makes
                // every optional argument required and leaves the model to
                // invent a value for each.
                "strict": false,
            }))
            .collect::<Vec<_>>());
        body["tool_choice"] = chat["tool_choice"].clone();
        body["parallel_tool_calls"] = chat["parallel_tool_calls"].clone();
    }
    body
}

/// Assistant history is `output_text`; everything the user said is `input_text`.
fn text_part(text: &str, assistant: bool) -> Value {
    json!({
        "type": if assistant { "output_text" } else { "input_text" },
        "text": text,
    })
}

/// Reshapes a Responses API reply as a chat-completions one, so [`answer_from`]
/// -- and every diagnosis it makes of an empty, truncated or filtered reply --
/// serves both wire formats.
fn chat_from_responses(response: &Value) -> Value {
    let mut text = Vec::new();
    let mut calls = Vec::new();
    let mut thinking = Vec::new();

    for item in response["output"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        match item["type"].as_str() {
            Some("message") => {
                for part in item["content"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                {
                    if let Some(t) = part["text"].as_str() {
                        text.push(t.to_string());
                    } else if let Some(r) = part["refusal"].as_str() {
                        text.push(r.to_string());
                    }
                }
            }
            Some("function_call") => calls.push(json!({
                "id": item["call_id"],
                "type": "function",
                "function": { "name": item["name"], "arguments": item["arguments"] },
            })),
            Some("reasoning") => {
                for part in item["summary"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                {
                    if let Some(t) = part["text"].as_str() {
                        thinking.push(t.to_string());
                    }
                }
            }
            _ => {}
        }
    }

    let reason = response["incomplete_details"]["reason"].as_str();
    let finish = match (response["status"].as_str(), reason) {
        (Some("incomplete"), Some("max_output_tokens")) => "length",
        (Some("incomplete"), Some("content_filter")) => "content_filter",
        _ if !calls.is_empty() => "tool_calls",
        _ => "stop",
    };

    let mut message = json!({ "role": "assistant", "content": text.join("") });
    if !calls.is_empty() {
        message["tool_calls"] = json!(calls);
    }
    if !thinking.is_empty() {
        message["reasoning_text"] = json!(thinking.join("\n\n"));
    }

    let usage = &response["usage"];
    let mut chat = json!({ "choices": [{ "message": message, "finish_reason": finish }] });
    // Input and output apart as well as the total: they are priced apart.
    for (name, chat_name) in [
        ("input_tokens", "prompt_tokens"),
        ("output_tokens", "completion_tokens"),
        ("total_tokens", "total_tokens"),
    ] {
        if let Some(n) = usage[name].as_u64() {
            chat["usage"][chat_name] = json!(n);
        }
    }
    chat
}

#[cfg(test)]
mod tests {
    use super::super::chat::answer_from;
    use super::super::chat::tests::{
        a_streamed_reply, assert_is_the_streamed_reply, brief_with, streamed,
    };
    use super::super::{Acts, Reply, ToolSpec};
    use super::*;
    use factory_core::Turn;

    /// Where a model's declared vision lives in the payload is not settled --
    /// the catalogue is not ours, and this sort of flag has moved between
    /// `capabilities.supports` and the model itself before. All three spellings
    /// are read, and absence means "cannot see".
    ///
    /// Worth pinning because both failure directions are silent: read the wrong
    /// key and every model looks blind, so `read_image` is quietly never
    /// offered and the feature simply does not exist. Guess the other way and
    /// the user's turn dies on a gateway rejection.
    #[test]
    fn vision_is_recognised_wherever_the_catalogue_declares_it() {
        let seeing = |model: Value| parse_one(&model).expect("a usable model").can_see;

        let base = |supports: Value, extra: Value| {
            let mut capabilities = serde_json::json!({
                "type": "chat",
                "limits": {"max_context_window_tokens": 1000},
                "supports": supports,
            });
            if let Some(pairs) = extra.as_object() {
                for (k, v) in pairs {
                    capabilities[k] = v.clone();
                }
            }
            serde_json::json!({ "id": "m", "name": "M", "capabilities": capabilities })
        };

        assert!(seeing(base(
            serde_json::json!({"vision": true}),
            serde_json::json!({})
        )));
        assert!(seeing(base(
            serde_json::json!({}),
            serde_json::json!({"vision": true})
        )));
        assert!(
            !seeing(base(serde_json::json!({}), serde_json::json!({}))),
            "undeclared must mean blind: sending an image to a model that \
             cannot take one fails the whole turn"
        );
    }

    #[test]
    fn a_responses_request_carries_the_whole_conversation() {
        let chat = json!({
            "model": "gpt-6.1-sol",
            "max_tokens": 1000,
            "reasoning_effort": "high",
            "messages": [
                {"role": "system", "content": "Be good."},
                {"role": "user", "content": "Read two files."},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "a", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"x\"}"}},
                    {"id": "b", "type": "function", "function": {"name": "read_file", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "a", "content": "X"},
                {"role": "tool", "tool_call_id": "b", "content": "Y"},
                {"role": "user", "content": [
                    {"type": "text", "text": "Picture:"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA"}}
                ]}
            ],
            "tools": [{"type": "function", "function": {"name": "read_file", "description": "d", "parameters": {}}}],
            "tool_choice": "auto",
            "parallel_tool_calls": true
        });
        let body = responses_body(&chat);
        assert_eq!(body["instructions"], "Be good.");
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["max_output_tokens"], 1000);
        assert_eq!(body["tools"][0]["name"], "read_file");
        let kinds: Vec<&str> = body["input"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["type"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            [
                "message",
                "function_call",
                "function_call",
                "function_call_output",
                "function_call_output",
                "message"
            ]
        );
        assert_eq!(body["input"][1]["call_id"], "a");
        assert_eq!(body["input"][4]["call_id"], "b");
        assert_eq!(body["input"][5]["content"][1]["type"], "input_image");
    }

    #[test]
    fn a_responses_reply_is_read_like_a_chat_reply() {
        let acted = chat_from_responses(&json!({
            "status": "completed",
            "output": [
                {"type": "reasoning", "summary": [{"type": "summary_text", "text": "Hmm."}]},
                {"type": "message", "content": [{"type": "output_text", "text": "Looking."}]},
                {"type": "function_call", "call_id": "c1", "name": "read_file", "arguments": "{\"path\":\"a\"}"}
            ],
            "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}
        }));
        let answer = answer_from(&acted).unwrap();
        assert_eq!(answer.tokens, Some(15), "the window's fill is the total");
        assert_eq!(answer.usage, Some((10, 5)), "billed apart");
        match answer.reply {
            Reply::Acts(acts) => {
                assert_eq!(acts.calls[0].id, "c1");
                assert_eq!(acts.calls[0].input["path"], "a");
                assert_eq!(acts.narration.as_deref(), Some("Looking."));
                assert!(acts.reasoning.is_some());
            }
            _ => panic!("expected tool calls"),
        }

        let spoke = chat_from_responses(&json!({
            "status": "completed",
            "output": [{"type": "message", "content": [{"type": "output_text", "text": "Done."}]}]
        }));
        assert!(matches!(
            answer_from(&spoke).unwrap().reply,
            Reply::Spoke(_)
        ));

        let cut = chat_from_responses(&json!({
            "status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"},
            "output": []
        }));
        assert!(matches!(answer_from(&cut), Err(ModelError::Refused(_))));

        let empty = chat_from_responses(&json!({"status": "completed", "output": []}));
        assert!(matches!(answer_from(&empty), Err(ModelError::Empty(_))));
    }

    /// The most room a call nobody can read may take up, wherever it is kept.
    const SHORT: usize = 2_000;

    /// A browser tester's reply, as it reached WO-365: arguments that lose their
    /// way inside `timeout` and trail off into 128,000 characters of blank.
    fn a_garbled_reply(arguments: String) -> Acts {
        let parsed = chat_from_responses(&json!({
            "status": "completed",
            "output": [{
                "type": "function_call",
                "call_id": "c1",
                "name": "browser_resize",
                "arguments": arguments
            }]
        }));
        match answer_from(&parsed).unwrap().reply {
            Reply::Acts(acts) => acts,
            _ => panic!("expected tool calls"),
        }
    }

    fn garbled_arguments() -> String {
        let start = "{\"height\":900,\"timeout\":   \"width1440} कार्य? Wait malformed. Let's do.";
        format!("{start}{}", " \r".repeat(64_000))
    }

    #[test]
    fn garbled_call_is_recorded_short() {
        let acts = a_garbled_reply(garbled_arguments());
        let kept = acts.calls[0].input.to_string();
        assert!(kept.contains("width1440}"), "what it began with is kept");
        assert!(kept.len() < SHORT, "recorded {} bytes", kept.len());

        // Wherever the cut lands, it must not land inside a character.
        for shift in 0..3 {
            let start = format!("{{{}", "x".repeat(shift));
            let acts = a_garbled_reply(format!("{start}{}", "क".repeat(40_000)));
            let kept = acts.calls[0].input.to_string();
            assert!(kept.len() < SHORT, "recorded {} bytes", kept.len());
        }
    }

    #[tokio::test]
    async fn garbled_call_is_refused_in_a_short_message() {
        let act = a_garbled_reply(garbled_arguments()).calls.remove(0);
        let shop = crate::tools::Sandbox::new(factory_core::Workspace::in_place("/tmp"))
            .under(factory_core::Permissions::Browse);
        match crate::tools::invoke(&act.tool, act.input, &shop).await {
            factory_core::ToolOutcome::Refused { reason } => {
                assert!(reason.len() < SHORT, "refused in {} bytes", reason.len());
                assert!(reason.contains("not valid JSON"), "{reason}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn garbled_call_is_replayed_as_a_short_object() {
        let act = a_garbled_reply(garbled_arguments()).calls.remove(0);
        let mut tool_call = factory_core::ToolCall::started(act.id, act.tool, act.input);
        tool_call.outcome = Some(factory_core::ToolOutcome::Refused {
            reason: "unreadable".into(),
        });
        let messages = messages(&brief_with(vec![Turn::Tool(tool_call)]), false);
        let sent = messages
            .iter()
            .find_map(|m| m["tool_calls"][0]["function"]["arguments"].as_str())
            .expect("the call is replayed");
        assert!(sent.len() < SHORT, "replayed {} bytes", sent.len());
        assert!(
            serde_json::from_str::<Value>(sent).unwrap().is_object(),
            "arguments go back as an object, not a bare string"
        );
    }

    /// Left unsaid, the Responses API makes every argument required, so a model
    /// has to invent a `timeout` it had no wish to give.
    #[test]
    fn garbled_call_is_not_invited_by_strict_tools() {
        let body = responses_body(&json!({
            "model": "m",
            "messages": [],
            "tools": [{"type": "function", "function": {"name": "browser_resize", "description": "d", "parameters": {}}}]
        }));
        assert_eq!(body["tools"][0]["strict"], json!(false));
    }

    #[test]
    fn garbled_call_handling_reads_blank_arguments_as_none() {
        for blank in ["", " \r\n"] {
            let acts = a_garbled_reply(blank.to_string());
            assert_eq!(acts.calls[0].input, json!({}), "{blank:?}");
        }
    }

    /// Being long is not being garbled: a big edit must arrive whole.
    #[test]
    fn garbled_call_limits_leave_a_long_valid_call_alone() {
        let input = json!({ "path": "a.rs", "newText": "x".repeat(200_000) });
        let acts = a_garbled_reply(input.to_string());
        assert_eq!(acts.calls[0].input, input);
    }

    /// The `/models` shape is not ours and cannot fail at compile time, so the
    /// filters that keep unusable models out of the picker are pinned here.
    /// Each dropped case below costs the user a wasted prompt if it leaks
    /// through: a non-chat model, a Responses-only model, and one whose context
    /// window we would otherwise have to invent.
    #[test]
    fn the_catalogue_lists_only_models_it_can_actually_use() {
        let payload = serde_json::json!({"data": [
            {
                "id": "claude-opus-5.5",
                "name": "Claude Opus 5.5",
                "capabilities": {
                    "type": "chat",
                    "limits": {"max_context_window_tokens": 1000000},
                    "supports": {"reasoning_effort": ["high", "low", "max"]}
                },
                "supported_endpoints": ["/chat/completions"]
            },
            {
                "id": "claude-haiku-4.5",
                "name": "Claude Haiku 4.5",
                "capabilities": {
                    "type": "chat",
                    "limits": {"max_context_window_tokens": 200000},
                    "supports": {"tool_calls": true}
                }
            },
            {
                "id": "text-embedding-3-small",
                "capabilities": {"type": "embeddings", "limits": {"max_inputs": 16}}
            },
            {
                "id": "gpt-5.6-luna",
                "capabilities": {
                    "type": "chat",
                    "limits": {"max_context_window_tokens": 1050000}
                },
                "supported_endpoints": ["/responses"]
            },
            {
                "id": "mystery-model",
                "capabilities": {"type": "chat", "limits": {}}
            },
            {
                "id": "gpt-4",
                "capabilities": {
                    "type": "chat",
                    "limits": {"max_context_window_tokens": 8000}
                }
            }
        ]});

        let options = parse(&payload);
        let ids: Vec<&str> = options.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "copilot/claude-opus-5.5",
                "copilot/claude-haiku-4.5",
                "copilot/gpt-5.6-luna"
            ],
            "embeddings, window-less and skipped models must not be offered"
        );
        assert_eq!(
            responses_only(&payload),
            ["gpt-5.6-luna".to_string()].into_iter().collect(),
            "a Responses-only model must be remembered as one"
        );

        let opus = &options[0];
        assert_eq!(opus.vendor, "Anthropic");
        assert_eq!(opus.context_window, 1_000_000);
        assert_eq!(
            opus.efforts,
            vec![ModelEffort::Low, ModelEffort::High, ModelEffort::Max],
            "declared efforts are ordered weakest-first, not in the provider's order"
        );

        assert!(
            options[1].efforts.is_empty(),
            "a model that declares no reasoning_effort must offer no effort control"
        );

        // Sending tools to a model that does not take them fails the whole turn
        // with an opaque gateway error; not sending them to one that does
        // merely gets prose. The costs are not symmetric, so an undeclared
        // capability must read as "no".
        assert!(
            !opus.can_act,
            "a model that does not declare tool_calls must not be sent tools"
        );
        assert!(options[1].can_act, "a declared capability must be honoured");
    }

    /// The whole road, against a server on this machine that sends the reply in
    /// small writes, so pieces are split mid-line and mid-character.
    #[tokio::test]
    async fn streamed_reply_is_read_from_a_server() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.set_nodelay(true).unwrap();
            let mut request = Vec::new();
            while !String::from_utf8_lossy(&request).contains("\"stream\":true") {
                let read = socket.read_buf(&mut request).await.unwrap();
                assert!(read > 0, "the request never asked for a stream");
            }
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                      connection: close\r\n\r\n",
                )
                .await
                .unwrap();
            for part in streamed(&a_streamed_reply()).as_bytes().chunks(7) {
                socket.write_all(part).await.unwrap();
                tokio::task::yield_now().await;
            }
        });

        let model = CopilotModel::new("t".into(), "copilot/m", None, true, false, 0, None);
        let request = request_body("m", None, Vec::new(), &[], None);
        let answer = model.post(&url, &request).await.unwrap();
        server.await.unwrap();
        assert!(answer.bytes > 0, "the request is still weighed");
        assert_is_the_streamed_reply(answer);
    }

    /// The plan records a namespaced id, but the gateway must receive a bare
    /// name. Storing one and deriving the other is what stops them drifting --
    /// sending `copilot/claude-opus-5` as the model name earns a 404.
    #[test]
    fn the_recorded_id_is_namespaced_and_the_wire_name_is_not() {
        let model = CopilotModel::new(
            "t".into(),
            "copilot/claude-opus-5",
            None,
            true,
            true,
            0,
            None,
        );
        assert_eq!(model.id(), "copilot/claude-opus-5");
        assert_eq!(model.api_name(), "claude-opus-5");
    }

    /// A model that reasons natively is not offered `think`: Claude 5.5 stops
    /// with a `reasoning_extraction` refusal when it is. One that does not
    /// still gets it.
    #[test]
    fn think_is_offered_only_to_a_model_that_does_not_reason_natively() {
        let offered = |reasons: bool| {
            let model = CopilotModel::new("t".into(), "copilot/m", None, true, true, 0, None)
                .reasoning(reasons);
            ToolSpec::for_model(&model, crate::tools::Permissions::Full)
                .into_iter()
                .map(|t| t.name)
                .collect::<Vec<_>>()
        };

        let reasoning = offered(true);
        assert!(
            !reasoning.iter().any(|t| t == "think"),
            "a model that reasons natively must not be offered think: {reasoning:?}"
        );
        assert!(
            reasoning.iter().any(|t| t == "bash"),
            "only think is withheld"
        );
        assert!(offered(false).iter().any(|t| t == "think"));
    }
}
