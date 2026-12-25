//! Filing a request about the project the agent is working on, straight into
//! intake rather than through a GitHub issue that no source may be reading.
//!
//! `factory::intake::file_on_own_project` decides whether this run may file;
//! triage takes the request from there like any other. As with
//! `file_factory_request`, `wait_for_fix` ends the turn and holds the work order.
//! Offered only to a run that could file -- see `turn::converse`.

use super::file_factory_request::{filed as answer, read};
use super::{Refusal, Sandbox, Tool};
use factory_core::ToolOutcome;
use serde_json::{json, Value};

pub struct FileRequest;

pub const NAME: &str = "file_request";

#[async_trait::async_trait]
impl Tool for FileRequest {
    fn name(&self) -> &'static str {
        NAME
    }

    fn description(&self) -> String {
        "File a bug or a piece of follow-up work in the project you are working on. It goes \
         straight to the factory's intake, where it is triaged and becomes a work order of its \
         own. Use it when the request you were given asks for problems to be filed, instead of \
         opening a GitHub issue, unless it asks for GitHub. Do not file what you were not asked \
         to, except as below or as your stage's instructions say: mention that in your report. \
         File each problem once, on its own.\n\n\
         It will not be worked on during your stage. Carry on afterwards, and name what you \
         filed in your report.\n\n\
         Set `wait_for_fix` to true only when this stage cannot be finished until that bug is \
         fixed, and fixing it is not part of your request. You may file such a bug without being \
         asked. Your turn then ends, and this work order is held until the fix has shipped, which \
         can take hours. The same stage then starts again with your work so far, and is told \
         which commit to merge in. Do that instead of reporting `blocked`, which waits for a \
         person.\n\n\
         The title may become a public commit message. Never put a secret in any field."
            .into()
    }

    fn input_schema(&self) -> Value {
        let text = |d: &str| json!({ "type": "string", "description": d });
        json!({
            "type": "object",
            "properties": {
                "title": text("The problem, in one short line."),
                "what_happened": text("What happens now, and how to make it happen."),
                "needed": text("What should happen instead."),
                "evidence": text("The command or code, and the exact error or output."),
                "wait_for_fix": {
                    "type": "boolean",
                    "description": "Hold this work order until the fix has shipped. Ends your \
                                    turn. Default false.",
                },
            },
            "required": ["title", "what_happened", "needed", "evidence"]
        })
    }

    async fn run(&self, input: Value, shop: &Sandbox) -> ToolOutcome {
        let filed = read(NAME, &input).and_then(|(title, body)| {
            crate::factory::intake::file_on_own_project(shop.plan(), &title, &body)
                .map_err(Refusal::Refused)
        });
        match filed {
            Ok(id) => answer(
                &id,
                &input,
                shop,
                "Carry on with your work; it is worked on separately.",
            ),
            Err(refusal) => refusal.into(),
        }
    }
}
