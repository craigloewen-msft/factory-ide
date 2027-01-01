//! `models.toml`: the model servers the user keeps beside GitHub Copilot.
//!
//! Anything that already answers OpenAI's chat API can be listed. Starting a
//! server and downloading its models are the user's: the factory only talks to it.
//!
//! Pure, like the rest of this crate. `factory_app::llm::custom` talks to them.

use serde::Deserialize;

/// The namespace of every model served this way: `custom/<server>/<model>`.
pub const CUSTOM_NAMESPACE: &str = "custom";

/// Whether a model id names one of these servers' models.
pub fn is_custom(id: &str) -> bool {
    id.split_once('/')
        .is_some_and(|(namespace, _)| namespace == CUSTOM_NAMESPACE)
}

/// The whole file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelsFile {
    #[serde(default, rename = "server")]
    pub servers: Vec<ModelServer>,
}

/// One `[[server]]`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelServer {
    /// What the user calls it, and the middle of its models' ids.
    pub name: String,
    /// The API's base, `/v1` included.
    pub url: String,
    /// The environment variable holding the key. Never the key itself.
    pub api_key_env: Option<String>,
    /// How many tokens of context it was started with, for one that does not say.
    pub context: Option<usize>,
    /// The models to offer. Empty offers everything the server lists.
    #[serde(default)]
    pub models: Vec<DeclaredModel>,
}

/// A model in an entry: its name, or its name and what it can do.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum DeclaredModel {
    Name(String),
    Described(DescribedModel),
}

/// What a server may not be able to say about a model, said by the user.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DescribedModel {
    pub name: String,
    pub tools: Option<bool>,
    pub images: Option<bool>,
    pub context: Option<usize>,
}

impl DeclaredModel {
    pub fn name(&self) -> &str {
        match self {
            Self::Name(name) => name,
            Self::Described(model) => &model.name,
        }
    }

    /// Whether the server's own `id` is this model. Ollama lists a model that
    /// was asked for without a tag as `:latest`.
    pub fn is(&self, id: &str) -> bool {
        id == self.name() || id.strip_suffix(":latest") == Some(self.name())
    }
}

impl ModelServer {
    /// The id a model of this server has in the catalogue.
    pub fn id_of(&self, model: &str) -> String {
        format!("{CUSTOM_NAMESPACE}/{}/{model}", self.name)
    }

    /// Whether this model is one to offer.
    pub fn offers(&self, model: &str) -> bool {
        self.models.is_empty() || self.models.iter().any(|m| m.is(model))
    }

    /// What the user said about a model, if he said anything.
    pub fn described(&self, model: &str) -> Option<&DescribedModel> {
        self.models.iter().find_map(|m| match m {
            DeclaredModel::Described(d) if m.is(model) => Some(d),
            _ => None,
        })
    }

    fn check(&self) -> Result<(), String> {
        let name = &self.name;
        // It becomes part of a model's id.
        let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        if !name.starts_with(|c: char| c.is_ascii_alphanumeric()) || !name.chars().all(plain) {
            return Err(format!(
                "server name \"{name}\" must be lowercase letters, digits and dashes"
            ));
        }
        if !self.url.starts_with("http://") && !self.url.starts_with("https://") {
            return Err(format!(
                "server \"{name}\": `url` must start with http:// or https://"
            ));
        }
        if self.models.iter().any(|m| m.name().trim().is_empty()) {
            return Err(format!("server \"{name}\" lists a model with no name"));
        }
        Ok(())
    }
}

impl ModelsFile {
    pub fn parse(text: &str) -> Result<Self, String> {
        let file: Self = toml::from_str(text).map_err(|e| e.to_string())?;
        for (at, server) in file.servers.iter().enumerate() {
            server.check()?;
            if file.servers[..at].iter().any(|s| s.name == server.name) {
                return Err(format!("two servers are called \"{}\"", server.name));
            }
        }
        Ok(file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_lists_servers_and_what_to_offer_from_them() {
        let file = ModelsFile::parse(
            r#"
            [[server]]
            name = "ollama"
            url = "http://127.0.0.1:11434/v1"

            [[server]]
            name = "my-vllm"
            url = "http://localhost:8000/v1"
            api_key_env = "MY_VLLM_KEY"
            models = [{ name = "acme/big", tools = true, context = 65536 }, "small"]
            "#,
        )
        .unwrap();
        let [ollama, vllm] = &file.servers[..] else {
            panic!("two servers, got {file:?}");
        };
        assert_eq!(ollama.id_of("qwen3:0.6b"), "custom/ollama/qwen3:0.6b");
        assert!(ollama.offers("whatever it has"));
        assert!(vllm.offers("small") && !vllm.offers("other"));
        assert_eq!(vllm.described("acme/big").unwrap().tools, Some(true));
        assert!(ModelsFile::parse("").unwrap().servers.is_empty());
    }

    #[test]
    fn a_mistake_is_named() {
        for (text, said) in [
            ("name = \"a\"", "url"),
            ("name = \"a\"\nurl = \"localhost:80\"", "http://"),
            ("name = \"A b\"\nurl = \"http://x\"", "lowercase"),
            (
                "name = \"a\"\nurl = \"http://x\"\napi_key = \"s\"",
                "api_key",
            ),
            (
                "name = \"a\"\nurl = \"http://x\"\nmodels = [\"\"]",
                "no name",
            ),
        ] {
            let error = ModelsFile::parse(&format!("[[server]]\n{text}")).unwrap_err();
            assert!(error.contains(said), "{text}: {error}");
        }
        let twice = "[[server]]\nname = \"a\"\nurl = \"http://x\"\n".repeat(2);
        assert!(ModelsFile::parse(&twice)
            .unwrap_err()
            .contains("two servers"));
    }

    #[test]
    fn a_model_asked_for_without_a_tag_is_the_latest() {
        let asked = DeclaredModel::Name("qwen3".into());
        assert!(asked.is("qwen3:latest") && asked.is("qwen3") && !asked.is("qwen3:8b"));
    }

    #[test]
    fn only_the_namespace_makes_a_model_custom() {
        assert!(is_custom("custom/ollama/ministral"));
        assert!(!is_custom("copilot/custom") && !is_custom("mock") && !is_custom("custom"));
    }
}
