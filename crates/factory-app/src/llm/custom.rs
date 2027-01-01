//! Models from servers the user lists in `~/.factory/models.toml`.
//!
//! Anything that already answers OpenAI's chat API, such as an Ollama with its
//! models downloaded. The factory only asks a server what it has and talks to it;
//! it never starts one or changes what it holds. See
//! [`factory_core::model_server`] for the file.

use super::chat::{chat_from_stream, messages, request_body, root_cause, send};
use super::{Answer, Brief, Budget, Model, ModelError, Provider, ProviderCatalogue};
use factory_core::model_server::{DeclaredModel, ModelServer, ModelsFile, CUSTOM_NAMESPACE};
use factory_core::{CredentialState, ModelChoice, ModelOption};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How long what a server said about itself is trusted.
const TTL: Duration = Duration::from_secs(15);

/// How long a server has to say what it has. The picker waits for this.
const ASKING: Duration = Duration::from_secs(5);

/// How many bytes of a request are counted as one token.
///
/// Nobody here has the model's tokenizer. Recorded orders run at 4.4 bytes per
/// token, and nine in ten at 2.95 or more, so this errs towards sending less:
/// sending too much makes Ollama drop the oldest messages without a word.
const BYTES_PER_TOKEN: usize = 3;

/// What an Ollama that does not say how much context it serves is taken to.
///
/// The least that any version has defaulted to: 2,048 before 0.7, 4,096 or more
/// since. One that was started with more has to be described in `models.toml`.
const LEAST_OLLAMA_CONTEXT: usize = 2_048;

/// What one picture is counted as, whatever its size in bytes.
const TOKENS_PER_PICTURE: usize = 1_600;

pub(crate) fn models_path() -> PathBuf {
    crate::profile::home().join("models.toml")
}

/// What each server last offered, so that starting the factory while one is down
/// does not move the user's work to a model he did not choose.
fn remembered_path() -> PathBuf {
    crate::profile::home().join("model-servers.json")
}

fn models_file() -> Result<ModelsFile, String> {
    let path = models_path();
    match std::fs::read_to_string(&path) {
        Ok(text) => ModelsFile::parse(&text).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ModelsFile::default()),
        Err(e) => Err(format!("Could not read {}: {e}", path.display())),
    }
}

/// One model a server offers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Served {
    option: ModelOption,
    /// Whether it thinks before it answers. See [`Model::reasons`].
    reasons: bool,
}

fn remembered() -> BTreeMap<String, Vec<Served>> {
    std::fs::read_to_string(remembered_path())
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// Best effort: what is lost when it fails is a restart's head start.
fn remember(server: &str, models: &[Served]) {
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = WRITING.lock();
    let mut all = remembered();
    if all.get(server).is_some_and(|known| known == models) {
        return;
    }
    all.insert(server.to_string(), models.to_vec());
    let path = remembered_path();
    let tmp = path.with_extension("json.tmp");
    let written = serde_json::to_vec_pretty(&all)
        .map_err(std::io::Error::other)
        .and_then(|body| std::fs::write(&tmp, body))
        .and_then(|()| std::fs::rename(&tmp, &path));
    if let Err(e) = written {
        eprintln!("  Could not write {}: {e}", path.display());
    }
}

// ------------------------------------------------------------ one server --

/// What is known of a server.
#[derive(Debug, Clone, Default)]
struct State {
    asked: Option<Instant>,
    /// Why it could not be asked last time.
    failed: Option<String>,
    /// What it last said it has, kept while it cannot be asked.
    models: Vec<Served>,
}

/// One listed server.
struct Server {
    config: ModelServer,
    http: reqwest::Client,
    state: tokio::sync::Mutex<State>,
}

/// The server an entry describes. One whose entry has changed starts afresh.
fn server_for(config: &ModelServer) -> Arc<Server> {
    static SERVERS: OnceLock<Mutex<HashMap<String, Arc<Server>>>> = OnceLock::new();
    let mut servers = SERVERS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match servers.get(&config.name) {
        Some(server) if server.config == *config => server.clone(),
        _ => {
            let server = Arc::new(Server::new(config.clone()));
            servers.insert(config.name.clone(), server.clone());
            server
        }
    }
}

impl Server {
    fn new(config: ModelServer) -> Self {
        let mut models = remembered().remove(&config.name).unwrap_or_default();
        models.retain(|m| config.offers(model_name(&m.option.id)));
        let state = State {
            models,
            ..State::default()
        };
        Self {
            config,
            http: reqwest::Client::new(),
            state: tokio::sync::Mutex::new(state),
        }
    }

    /// What it has, asked again unless it was asked a moment ago.
    async fn look(&self) -> State {
        let mut state = self.state.lock().await;
        if state.asked.is_none_or(|at| at.elapsed() > TTL) {
            let listed = tokio::time::timeout(ASKING, self.list())
                .await
                .unwrap_or_else(|_| Err("it took too long to answer".into()));
            match listed {
                Ok(models) => {
                    remember(&self.config.name, &models);
                    state.models = models;
                    state.failed = None;
                }
                Err(why) => state.failed = Some(why),
            }
            state.asked = Some(Instant::now());
        }
        state.clone()
    }

    fn url(&self, path: &str) -> String {
        format!("{}/{path}", self.config.url.trim_end_matches('/'))
    }

    fn signed(&self, request: reqwest::RequestBuilder) -> Result<reqwest::RequestBuilder, String> {
        match &self.config.api_key_env {
            None => Ok(request),
            Some(name) => match std::env::var(name) {
                Ok(key) if !key.trim().is_empty() => Ok(request.bearer_auth(key.trim())),
                _ => Err(format!("{name} is not set")),
            },
        }
    }

    /// Asks it something. `None` when it has nothing at that address.
    async fn ask(&self, request: reqwest::RequestBuilder) -> Result<Option<Value>, String> {
        let response = self
            .signed(request)?
            .send()
            .await
            .map_err(|e| format!("it did not answer: {}", root_cause(&e)))?;
        match response.status().as_u16() {
            404 | 405 | 501 => Ok(None),
            200..=299 => response
                .json()
                .await
                .map(Some)
                .map_err(|e| format!("its answer was not understood: {e}")),
            status => Err(format!("it returned {status}")),
        }
    }

    /// Every model it has that the entry asks for.
    async fn list(&self) -> Result<Vec<Served>, String> {
        let listed = self.ask(self.http.get(self.url("models"))).await?;
        let listed = listed.ok_or("it has no list of models at that `url`")?;
        let entries = listed["data"]
            .as_array()
            .ok_or("its list of models was not understood")?;

        // Ollama's own API says what each model can do. A server without it is
        // asked once. Any other failure is one, or a model would be taken for
        // one that has no tools and no limit.
        let base = self.config.url.trim_end_matches('/');
        let show = format!("{}/api/show", base.strip_suffix("/v1").unwrap_or(base));
        let mut describes = true;
        let mut models = Vec::new();
        for entry in entries {
            let Some(name) = entry["id"].as_str().filter(|id| self.config.offers(id)) else {
                continue;
            };
            let mut shown = None;
            if describes {
                let asked = self.http.post(&show).json(&json!({ "model": name }));
                shown = self.ask(asked).await?;
                describes = shown.is_some();
            }
            models.push(served(
                &self.config,
                name,
                entry,
                &shown.unwrap_or_default(),
            ));
        }
        models.sort_by(|a, b| a.option.id.cmp(&b.option.id));
        Ok(models)
    }

    /// One line for the picker.
    fn detail(&self, state: &State) -> String {
        let name = &self.config.name;
        if let Some(why) = &state.failed {
            return format!("{name} is not available: {}.", why.trim_end_matches('.'));
        }
        let count = match state.models.len() {
            1 => "1 model".to_string(),
            n => format!("{n} models"),
        };
        // Said rather than left as an absence: a typo looks like this.
        let has = |m: &DeclaredModel| state.models.iter().any(|l| m.is(model_name(&l.option.id)));
        let absent = self.config.models.iter().filter(|m| !has(m));
        match absent.map(DeclaredModel::name).collect::<Vec<_>>() {
            absent if absent.is_empty() => format!("{count} from {name}."),
            absent => format!(
                "{count} from {name}: it does not have {}.",
                absent.join(", ")
            ),
        }
    }
}

/// The server's own name for a model: `custom/<server>/<this>`.
fn model_name(id: &str) -> &str {
    id.splitn(3, '/').nth(2).unwrap_or(id)
}

/// Reads one model out of what the server listed and, for Ollama, showed.
///
/// What the user wrote wins, then what the server says -- except that no more
/// context is believed than the server gives, because Ollama drops what does not
/// fit without a word. A model nobody calls able to take tools is offered for
/// prose only: sent tools it cannot take, it refuses the whole request.
fn served(config: &ModelServer, name: &str, listed: &Value, shown: &Value) -> Served {
    let said = config.described(name);
    let can = |capability: &str| {
        shown["capabilities"]
            .as_array()
            .is_some_and(|all| all.iter().any(|c| c == capability))
    };
    let tokens = |value: &Value| value.as_u64().map(|n| n as usize);

    // What the model was made with, which is not what it is served with: it only
    // ever lowers another number.
    let most = shown["model_info"]
        .as_object()
        .and_then(|info| {
            info.iter()
                .find(|(key, _)| key.ends_with(".context_length"))
        })
        .and_then(|(_, value)| tokens(value));
    let reported = ["max_model_len", "context_length"]
        .iter()
        .find_map(|key| tokens(&listed[key]));
    let served = tokens(&shown["serving_context_length"]).or(reported);
    let wanted = said.and_then(|d| d.context).or(config.context);
    // An Ollama from before it said what it serves.
    let unsaid = wanted.or(served).is_none() && shown.is_object();
    let assumed = unsaid.then_some(LEAST_OLLAMA_CONTEXT);
    let context = [wanted, served, assumed, most]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(0);

    Served {
        option: ModelOption {
            id: config.id_of(name),
            label: name.to_string(),
            vendor: config.name.clone(),
            context_window: context,
            // Above the fold when he named it himself. Never picked for him:
            // see `catalogue::default_id`.
            recommended: !config.models.is_empty(),
            efforts: Vec::new(),
            can_act: said.and_then(|d| d.tools).unwrap_or_else(|| can("tools")),
            can_see: said.and_then(|d| d.images).unwrap_or_else(|| can("vision")),
            // The reply comes out of the same context as the request.
            max_output_tokens: (context > 0).then_some(context / 4),
        },
        reasons: can("thinking"),
    }
}

// --------------------------------------------------------- the provider --

pub struct CustomProvider;

#[async_trait::async_trait]
impl Provider for CustomProvider {
    fn namespace(&self) -> &'static str {
        CUSTOM_NAMESPACE
    }

    async fn catalogue(&self) -> ProviderCatalogue {
        catalogue_of(models_file()).await
    }

    async fn open(&self, choice: &ModelChoice) -> Result<Box<dyn Model>, ModelError> {
        open_from(models_file(), choice).await
    }
}

async fn catalogue_of(file: Result<ModelsFile, String>) -> ProviderCatalogue {
    let mut options = Vec::new();
    let mut details = Vec::new();
    match file {
        Err(why) => details.push(why),
        Ok(file) => {
            let servers: Vec<_> = file.servers.iter().map(server_for).collect();
            // All at once, so that several that are down cost one wait.
            for server in servers.clone() {
                tokio::spawn(async move { server.look().await });
            }
            for server in servers {
                let state = server.look().await;
                details.push(server.detail(&state));
                options.extend(state.models.into_iter().map(|m| m.option));
            }
        }
    }
    ProviderCatalogue {
        options,
        // A server that is down is not a credential to go and fix.
        credential: CredentialState::Ready,
        detail: details.join(" "),
    }
}

async fn open_from(
    file: Result<ModelsFile, String>,
    choice: &ModelChoice,
) -> Result<Box<dyn Model>, ModelError> {
    let file = file.map_err(ModelError::Refused)?;
    let Some(config) = file
        .servers
        .iter()
        .find(|s| choice.model == s.id_of(model_name(&choice.model)))
    else {
        return Err(ModelError::Refused(format!(
            "No server in {} serves \"{}\".",
            models_path().display(),
            choice.model
        )));
    };
    let server = server_for(config);
    let state = server.look().await;
    match state.models.iter().find(|m| m.option.id == choice.model) {
        Some(served) => Ok(Box::new(CustomModel {
            served: served.clone(),
            server,
        })),
        None => {
            let why = format!(
                "\"{}\" is not on offer. {}",
                choice.model,
                server.detail(&state)
            );
            // One that is down may be back in a moment.
            Err(match state.failed {
                Some(_) => ModelError::Transport(why),
                None => ModelError::Refused(why),
            })
        }
    }
}

struct CustomModel {
    server: Arc<Server>,
    served: Served,
}

#[async_trait::async_trait]
impl Model for CustomModel {
    async fn take_turn(&self, brief: &Brief) -> Result<Answer, ModelError> {
        let request = fitted(&self.served.option, brief)?;
        let http = self.server.http.post(self.server.url("chat/completions"));
        let http = self.server.signed(http).map_err(ModelError::Refused)?;
        let name = &self.server.config.name;
        send(name, self.id(), http, &request, chat_from_stream).await
    }

    fn id(&self) -> &str {
        &self.served.option.id
    }

    fn can_act(&self) -> bool {
        self.served.option.can_act
    }

    fn can_see(&self) -> bool {
        self.served.option.can_see
    }

    fn reasons(&self) -> bool {
        self.served.reasons
    }

    fn context_window(&self) -> usize {
        self.served.option.context_window
    }
}

/// The request, trimmed to the context the model is served with.
///
/// Trimming is [`messages`]' own, given a budget that comes from the context. If
/// what may never be dropped is still too much, the turn is refused: the server
/// would otherwise drop the start of it, instructions first.
fn fitted(model: &ModelOption, brief: &Brief) -> Result<Value, ModelError> {
    let name = model_name(&model.id);
    let build = |brief: &Brief| {
        request_body(
            name,
            None,
            messages(brief, model.can_see),
            &brief.tools,
            model.max_output_tokens,
        )
    };
    if model.context_window == 0 {
        let mut body = build(brief);
        // No limit to work one out from, and a guess may be refused.
        if let Some(body) = body.as_object_mut() {
            body.remove("max_tokens");
        }
        return Ok(body);
    }

    let room = model.context_window - model.max_output_tokens.unwrap_or(0);
    let mut brief = brief.clone();
    let turns = std::mem::take(&mut brief.turns);
    let fixed = tokens_in(&build(&brief));
    brief.turns = turns;

    let text = room.saturating_sub(fixed) * BYTES_PER_TOKEN;
    let pictures = picture_bytes(&build(&brief));
    let most = brief.budget.bytes;
    let mut needs = fixed;
    // Pictures weigh far more in bytes than in tokens, so they are allowed for
    // on top of the text -- and given up if the text alone is already too much.
    for bytes in [text + pictures, text] {
        brief.budget = Budget {
            bytes: bytes.min(most),
        };
        let body = build(&brief);
        needs = tokens_in(&body);
        if needs <= room {
            return Ok(body);
        }
        if pictures == 0 {
            break;
        }
    }
    Err(ModelError::Refused(format!(
        "This work needs about {needs} tokens, and {name} has room for {room} of its {} once its \
         reply is allowed for. Start its server with more context, and set `context` in {} if \
         the server does not report it. Or choose a model that holds more.",
        model.context_window,
        models_path().display()
    )))
}

/// Every picture in a request, as the data URL it is sent as.
fn pictures(body: &Value) -> impl Iterator<Item = &str> {
    let messages = body["messages"].as_array().into_iter().flatten();
    messages
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .filter_map(|part| part["image_url"]["url"].as_str())
}

fn picture_bytes(body: &Value) -> usize {
    pictures(body).map(str::len).sum()
}

fn tokens_in(body: &Value) -> usize {
    let text = body.to_string().len() - picture_bytes(body);
    text.div_ceil(BYTES_PER_TOKEN) + pictures(body).count() * TOKENS_PER_PICTURE
}

#[cfg(test)]
mod tests {
    use super::super::chat::tests::{
        a_streamed_reply, assert_is_the_streamed_reply, brief_with, streamed,
    };
    use super::*;
    use axum::{http::StatusCode, routing::get, routing::post, Json, Router};
    use factory_core::{Message, Speaker, ToolCall, ToolImage, ToolOutcome, Turn};

    fn config(text: &str) -> ModelServer {
        let file = ModelsFile::parse(&format!("[[server]]\n{text}")).unwrap();
        file.servers.into_iter().next().unwrap()
    }

    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        format!("http://{address}/v1")
    }

    /// Answers as Ollama 0.40.26 did for these two models.
    fn ollama() -> Router {
        let listed = json!({ "data": [{ "id": "qwen3:0.6b" }, { "id": "smollm2:135m" }] });
        Router::new()
            .route("/v1/models", get(move || async { Json(listed) }))
            .route(
                "/api/show",
                post(|Json(asked): Json<Value>| async move {
                    Json(if asked["model"] == "qwen3:0.6b" {
                        json!({
                            "capabilities": ["completion", "tools", "thinking"],
                            "model_info": { "qwen3.context_length": 40960 },
                            "serving_context_length": 32768,
                        })
                    } else {
                        json!({
                            "capabilities": ["completion"],
                            "model_info": { "llama.context_length": 8192 },
                            "serving_context_length": 8192,
                        })
                    })
                }),
            )
    }

    fn said(body: &str) -> Turn {
        Turn::Message(Message::new(Speaker::User, body))
    }

    fn server(entry: &str) -> Server {
        Server::new(config(entry))
    }

    async fn taken(server: Server) -> Result<Answer, ModelError> {
        let served = served(&server.config, "m", &Value::Null, &Value::Null);
        let server = Arc::new(server);
        CustomModel { server, served }
            .take_turn(&brief_with(vec![said("Hello")]))
            .await
    }

    #[tokio::test]
    async fn what_each_model_can_do_comes_from_its_server() {
        let url = serve(ollama()).await;
        let server = server(&format!("name = \"t-list\"\nurl = \"{url}\""));
        let state = server.look().await;
        let [qwen, smol] = &state.models[..] else {
            panic!("two models, got {state:?}");
        };
        assert_eq!(qwen.option.id, "custom/t-list/qwen3:0.6b");
        assert!(qwen.option.can_act && qwen.reasons && !qwen.option.can_see);
        assert_eq!(qwen.option.context_window, 32_768);
        // Its template has no place for tools, and it refuses a request with any.
        assert!(!smol.option.can_act && !smol.reasons);
        assert_eq!(smol.option.context_window, 8_192);
        assert_eq!(server.detail(&state), "2 models from t-list.");
    }

    #[tokio::test]
    async fn a_server_that_only_lists_names_is_taken_at_the_users_word() {
        let listed =
            json!({ "data": [{ "id": "acme/big", "max_model_len": 9000 }, { "id": "b" }] });
        let app = Router::new().route("/v1/models", get(move || async { Json(listed) }));
        let url = serve(app).await;
        let server = server(&format!(
            "name = \"t-plain\"\nurl = \"{url}/\"\n\
             models = [{{ name = \"acme/big\", tools = true }}, \"absent\"]"
        ));
        let state = server.look().await;
        assert_eq!(state.models.len(), 1, "only what was asked for is offered");
        let big = &state.models[0].option;
        assert_eq!(model_name(&big.id), "acme/big");
        assert!(big.can_act && !big.can_see);
        assert_eq!(big.context_window, 9_000);
        assert!(server.detail(&state).contains("does not have absent"));
    }

    /// Taken for a server without Ollama's API, it would lose its models' tools
    /// and, worse, their limits.
    #[tokio::test]
    async fn an_ollama_that_fails_to_describe_a_model_is_not_taken_for_another_server() {
        let listed = json!({ "data": [{ "id": "qwen3:0.6b" }] });
        let app = Router::new()
            .route("/v1/models", get(move || async { Json(listed) }))
            .route(
                "/api/show",
                post(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
            );
        let url = serve(app).await;
        let server = server(&format!("name = \"t-show\"\nurl = \"{url}\""));
        let state = server.look().await;
        assert!(state.models.is_empty());
        assert!(server.detail(&state).contains("it returned 500"));
    }

    #[tokio::test]
    async fn a_turn_is_answered_through_the_shared_chat_format() {
        let reply = streamed(&a_streamed_reply());
        let app = Router::new().route(
            "/v1/chat/completions",
            post(|Json(asked): Json<Value>| async move {
                assert_eq!(asked["model"], "m", "the server's own name for it");
                assert!(asked["max_tokens"].is_null(), "no context, so no cap");
                reply
            }),
        );
        let url = serve(app).await;
        let server = server(&format!("name = \"t-turn\"\nurl = \"{url}\""));
        assert_is_the_streamed_reply(taken(server).await.unwrap());
    }

    #[tokio::test]
    async fn a_failure_names_the_server_and_says_whether_to_ask_again() {
        for (status, again) in [
            (StatusCode::INTERNAL_SERVER_ERROR, true),
            (StatusCode::BAD_REQUEST, false),
        ] {
            let app = Router::new().route(
                "/v1/chat/completions",
                post(move || async move { (status, r#"{"error":{"message":"no such luck"}}"#) }),
            );
            let url = serve(app).await;
            let server = server(&format!("name = \"t-fail\"\nurl = \"{url}\""));
            let error = taken(server).await.unwrap_err();
            assert_eq!(error.is_transient(), again);
            let error = error.to_string();
            assert!(error.contains("t-fail returned") && error.contains("no such luck"));
        }
    }

    #[tokio::test]
    async fn a_server_that_goes_down_keeps_its_models_and_is_asked_again() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let entry = format!("name = \"t-down\"\nurl = \"http://{address}/v1\"");

        let error = taken(server(&entry)).await.unwrap_err();
        assert!(error.is_transient());
        assert!(
            error.to_string().contains("t-down did not answer"),
            "{error}"
        );

        // Chosen before it ever answered: worth trying again, and says why.
        let choice = ModelChoice::new("custom/t-down/qwen3:0.6b", None);
        let file = || ModelsFile::parse(&format!("[[server]]\n{entry}"));
        let error = open_from(file(), &choice).await.err().unwrap();
        assert!(error.is_transient());
        assert!(
            error.to_string().contains("t-down is not available"),
            "{error}"
        );

        // It comes up, and is found once it is asked again.
        let listener = tokio::net::TcpListener::bind(address).await.unwrap();
        let running = tokio::spawn(async move { axum::serve(listener, ollama()).await });
        let server = server_for(&config(&entry));
        server.state.lock().await.asked = None;
        assert!(open_from(file(), &choice).await.is_ok());

        // It goes away again: what it had is still on offer, with the reason.
        running.abort();
        let _ = running.await;
        let gone = Server::new(config(&entry.replace(&address.to_string(), "127.0.0.1:1")));
        gone.state.lock().await.models = server.look().await.models;
        let state = gone.look().await;
        assert_eq!(state.models.len(), 2);
        assert!(gone.detail(&state).contains("is not available"));
    }

    #[tokio::test]
    async fn a_key_that_is_not_set_is_named() {
        let state = server(
            "name = \"t-key\"\nurl = \"http://127.0.0.1:1/v1\"\n\
             api_key_env = \"FACTORY_TEST_KEY_NOBODY_SETS\"",
        )
        .look()
        .await;
        let why = state.failed.unwrap();
        assert!(why.contains("FACTORY_TEST_KEY_NOBODY_SETS is not set"));
    }

    #[test]
    fn no_more_context_is_believed_than_the_server_gives() {
        let none = Value::Null;
        let window = |entry: &str, listed: &Value, shown: &Value| {
            let config = config(&format!(
                "name = \"t-context\"\nurl = \"http://x/v1\"\n{entry}"
            ));
            served(&config, "m", listed, shown).option.context_window
        };
        let own = |n: usize| format!("models = [{{ name = \"m\", context = {n} }}]");

        // An Ollama that says what it serves. The user can lower it, not raise it.
        let says = json!({
            "serving_context_length": 32768,
            "model_info": { "qwen3.context_length": 40960 },
        });
        assert_eq!(window("", &none, &says), 32_768);
        assert_eq!(window(&own(40_000), &none, &says), 32_768);
        assert_eq!(window("context = 40000", &none, &says), 32_768);
        assert_eq!(window(&own(8_000), &none, &says), 8_000);

        // One from before it did, as 0.40.0 answers. What the model could hold is
        // not what it was given.
        let silent = json!({ "model_info": { "qwen3.context_length": 40960 } });
        assert_eq!(window("", &none, &silent), LEAST_OLLAMA_CONTEXT);
        assert_eq!(window("context = 16384", &none, &silent), 16_384);
        assert_eq!(window("context = 65536", &none, &silent), 40_960);
        assert_eq!(window(&own(8_000), &none, &silent), 8_000);

        // Any other: what it lists, or else the user's word.
        let listed = json!({ "max_model_len": 9000 });
        assert_eq!(window(&own(64_000), &listed, &none), 9_000);
        assert_eq!(window(&own(64_000), &none, &none), 64_000);
        assert_eq!(window("", &none, &none), 0);
    }

    #[tokio::test]
    async fn a_restart_remembers_what_each_server_offered() {
        let home = tempfile::tempdir().unwrap();
        let _profile = crate::profile::testing::Profile::at(home.path());
        let entry = "name = \"t-kept\"\nurl = \"http://127.0.0.1:1/v1\"";
        let shown = json!({ "capabilities": ["tools"] });
        let models = ["a", "b"].map(|m| served(&config(entry), m, &Value::Null, &shown));
        remember("t-kept", &models);

        let state = server(entry).look().await;
        assert!(state.failed.is_some());
        assert_eq!(state.models, models);
        // One he has since taken off the list is not offered.
        let fewer = server(&format!("{entry}\nmodels = [\"b\"]"));
        assert_eq!(fewer.look().await.models, models[1..]);
    }

    #[tokio::test]
    async fn a_broken_file_is_reported_and_offers_nothing() {
        let found = catalogue_of(ModelsFile::parse("[[server]]\nname = \"a\"")).await;
        assert!(found.options.is_empty());
        assert!(found.detail.contains("url"));
        let choice = ModelChoice::new("custom/gone/m", None);
        let error = open_from(Ok(ModelsFile::default()), &choice).await;
        assert!(error.err().unwrap().to_string().contains("custom/gone/m"));
    }

    fn holding(context: usize, can_see: bool) -> ModelOption {
        let config = config("name = \"t-fit\"\nurl = \"http://x\"");
        let listed = json!({ "context_length": context });
        let mut option = served(&config, "m", &listed, &Value::Null).option;
        option.can_see = can_see;
        option
    }

    fn read(id: usize, outcome: ToolOutcome) -> Turn {
        let mut call = ToolCall::started(format!("c{id}"), "read_file", json!({ "path": "a" }));
        call.outcome = Some(outcome);
        Turn::Tool(call)
    }

    #[test]
    fn a_long_conversation_is_trimmed_to_the_models_context() {
        let long = (0..12).map(|i| read(i, ToolOutcome::done("line of output\n".repeat(600))));
        let brief = brief_with(std::iter::once(said("Look")).chain(long).collect());
        let model = holding(16_384, false);
        let body = fitted(&model, &brief).unwrap();
        assert!(tokens_in(&body) + model.max_output_tokens.unwrap() <= 16_384);
        assert!(body["messages"].to_string().contains("Look"));
        // With room for it, nothing is lost.
        let whole = fitted(&holding(1_000_000, false), &brief).unwrap();
        assert!(tokens_in(&whole) > tokens_in(&body));
    }

    #[test]
    fn a_request_that_cannot_fit_is_refused_rather_than_cut_by_the_server() {
        let brief = brief_with(vec![said(&"word ".repeat(20_000))]);
        let error = fitted(&holding(8_192, false), &brief).unwrap_err();
        assert!(!error.is_transient() && !error.is_shrinkable());
        let error = error.to_string();
        assert!(
            error.contains("of its 8192") && error.contains("models.toml"),
            "{error}"
        );
        // Nobody said how much it holds, so nothing is claimed.
        assert!(fitted(&holding(0, false), &brief).is_ok());
    }

    /// A screenshot is a megabyte and about a thousand tokens.
    #[test]
    fn a_picture_is_counted_by_what_it_costs_the_model() {
        let picture = ToolImage {
            media_type: "image/png".into(),
            data: "A".repeat(900_000),
        };
        let brief = brief_with(vec![
            said("Look"),
            read(1, ToolOutcome::seen("Looked.", vec![picture])),
        ]);
        let body = fitted(&holding(32_768, true), &brief).unwrap();
        assert_eq!(pictures(&body).count(), 1);
    }
}
