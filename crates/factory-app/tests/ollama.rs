#![cfg(all(unix, feature = "ssr"))]
//! The factory talks to a real Ollama that is already running.
//!
//! It needs one with `smollm2:135m` and `qwen3:0.6b` downloaded (see
//! `docs/models.md`), so it is `#[ignore]`d. It starts and downloads nothing:
//!
//! ```bash
//! OLLAMA_URL=http://127.0.0.1:11434/v1 \
//!     cargo test -p factory-app --no-default-features --features ssr \
//!     --test ollama -- --ignored --nocapture
//! ```

use factory_app::llm::{self, Brief, Budget, Reply, SystemPrompt, ToolSpec};
use factory_core::{Message, ModelChoice, Speaker, ToolCall, ToolOutcome, Turn};
use std::os::unix::process::CommandExt;
use std::process::Command;

const CHILD: &str = "real-ollama-fixture";
const NAME: &str = "a_real_ollama_answers_and_uses_a_tool";
const SMALLEST: &str = "custom/factory-test/smollm2:135m";
const WITH_TOOLS: &str = "custom/factory-test/qwen3:0.6b";

fn brief(turns: Vec<Turn>, tools: Vec<ToolSpec>) -> Brief {
    Brief {
        system_prompt: SystemPrompt::default(),
        turns,
        aside: None,
        tools,
        budget: Budget::FULL,
    }
}

fn said(body: &str) -> Turn {
    Turn::Message(Message::new(Speaker::User, body))
}

async fn rehearse() {
    let found = llm::catalogue::catalogue().await;
    println!("{}", found.detail);
    let options = found.options;
    let option = |id: &str| options.iter().find(|o| o.id == id).expect("not offered");
    assert!(!option(SMALLEST).can_act);
    assert!(option(WITH_TOOLS).can_act);
    assert!(option(WITH_TOOLS).context_window >= 8_192);

    let model = llm::open(&ModelChoice::new(SMALLEST, None)).await.unwrap();
    let asked = brief(vec![said("Say hello.")], Vec::new());
    let answer = model.take_turn(&asked).await.unwrap();
    let Reply::Spoke(draft) = &answer.reply else {
        panic!("{SMALLEST} has no tools to use: {:?}", answer.reply);
    };
    println!("{SMALLEST}: {}", draft.body);
    assert!(!draft.body.trim().is_empty() && answer.tokens.is_some());

    let model = llm::open(&ModelChoice::new(WITH_TOOLS, None))
        .await
        .unwrap();
    let tool = ToolSpec {
        name: "read_file".into(),
        description: "Reads a file and returns what it contains.".into(),
        schema: serde_json::json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"],
        }),
    };
    let question = said("Use read_file to read secret.txt, then tell me the number in it.");
    let asked = brief(vec![question.clone()], vec![tool.clone()]);
    // A model this small does not always do as it is asked.
    let mut acts = None;
    for _ in 0..3 {
        if let Reply::Acts(asked) = model.take_turn(&asked).await.unwrap().reply {
            acts = Some(asked);
            break;
        }
    }
    let act = acts.expect("it never used the tool").calls.remove(0);
    println!("{WITH_TOOLS}: {} {}", act.tool, act.input);
    assert_eq!(act.tool, "read_file");

    let mut call = ToolCall::started(act.id, act.tool, act.input);
    call.outcome = Some(ToolOutcome::done("The number is 7391."));
    let asked = brief(vec![question, Turn::Tool(call)], vec![tool]);
    let Reply::Spoke(draft) = model.take_turn(&asked).await.unwrap().reply else {
        panic!("it had its answer and did not give it");
    };
    println!("{WITH_TOOLS}: {}", draft.body);
    assert!(draft.body.contains("7391"));
}

#[tokio::test]
#[ignore = "needs a running Ollama with two small models"]
async fn a_real_ollama_answers_and_uses_a_tool() {
    if std::env::args_os().next().is_some_and(|arg| arg == CHILD) {
        return rehearse().await;
    }

    // In a process of its own, because the profile comes from the environment.
    let url = std::env::var("OLLAMA_URL").unwrap_or("http://127.0.0.1:11434/v1".into());
    let home = tempfile::tempdir().unwrap();
    let entry = format!("[[server]]\nname = \"factory-test\"\nurl = \"{url}\"\n");
    std::fs::write(home.path().join("models.toml"), entry).unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .arg0(CHILD)
        .args(["--exact", NAME, "--ignored", "--nocapture"])
        .env("FACTORY_HOME", home.path())
        .env("FACTORY_API_KEY_HELPER", "false")
        .env_remove("FACTORY_API_KEY")
        .env_remove("KINGDOM_API_KEY")
        .status()
        .unwrap();
    assert!(status.success());
}
