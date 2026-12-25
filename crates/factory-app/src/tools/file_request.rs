//! Filing a request about the project the agent is working on, straight into
//! intake rather than through a GitHub issue that no source may be reading.
//!
//! `factory::intake::file_on_own_project` decides whether this run may file;
//! triage takes the request from there like any other. Offered only to a run
//! that could file -- see `turn::converse`.

use super::file_factory_request::read;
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
         to: mention that in your report. File each problem once, on its own.\n\n\
         It will not be worked on during your stage. Carry on afterwards, and name what you \
         filed in your report.\n\n\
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
            Ok(id) => ToolOutcome::done(format!(
                "Filed as {}. Carry on with your work; it is worked on separately.",
                id.as_str()
            )),
            Err(refusal) => refusal.into(),
        }
    }
}
