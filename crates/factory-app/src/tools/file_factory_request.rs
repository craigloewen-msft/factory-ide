//! Filing a request about the factory itself, from work on another project.
//!
//! The agent carries on afterwards, unless it says it cannot finish without the
//! fix (`wait_for_fix`): then its turn ends and its work order waits for it.
//! `factory::intake::file_from_run` decides whether this run may file and where
//! the request goes; triage takes it from there like any other. Offered only to
//! a run that could file -- see `turn::converse`.

use super::{file_request, Refusal, Sandbox, Tool};
use factory_core::{RequestId, ToolOutcome};
use serde_json::{json, Value};

pub struct FileFactoryRequest;

pub const NAME: &str = "file_factory_request";

/// How the answer to a call that ended the turn to wait ends.
const WAITING: &str = "This work order now waits for the fix, and your turn ends here. The same \
                       stage starts again, with your work so far, once the fix is in.";

/// Whether a call to `tool`, this or `file_request`, ended its turn to wait for
/// the fix it filed.
pub fn ended_the_turn(tool: &str, outcome: &ToolOutcome) -> bool {
    [NAME, file_request::NAME].contains(&tool)
        && matches!(outcome, ToolOutcome::Done { output, .. } if output.ends_with(WAITING))
}

/// The answer to a call that filed `id`: `carry_on`, unless it asked to wait for
/// the fix. Shared with `file_request`.
pub(super) fn filed(id: &RequestId, input: &Value, shop: &Sandbox, carry_on: &str) -> ToolOutcome {
    if input.get("wait_for_fix").and_then(Value::as_bool) != Some(true) {
        return ToolOutcome::done(format!("Filed as {id}. {carry_on}"));
    }
    match crate::factory::dependencies::await_fix(shop.plan(), id) {
        Ok(()) => ToolOutcome::done(format!("Filed as {id}. {WAITING}")),
        Err(why) => ToolOutcome::done(format!(
            "Recorded as {id}, but this work order is not waiting for it: {why} Carry on if you \
             can, or call report_stage with status `blocked`."
        )),
    }
}

#[async_trait::async_trait]
impl Tool for FileFactoryRequest {
    fn name(&self) -> &'static str {
        NAME
    }

    fn description(&self) -> String {
        "File a request to fix or improve the factory: the system running you, which gives \
         you your tools, workspace, networking, shared resources and stages. Use it when a \
         fault or a missing feature in the factory gets in the way of your work. Do not use \
         it for bugs in the project you are working on (see file_request), for a package or program this machine \
         lacks, or for a mistake of your own that you can correct. File each problem once.\n\n\
         The request goes to the factory's own project and is triaged there; it will not be \
         fixed during your stage. Carry on with your work afterwards.\n\n\
         Set `wait_for_fix` to true only when this stage cannot be finished without the fix and \
         there is no way around it. Your turn then ends, and this work order is held until the \
         fix is in the running factory, which can take hours. The same stage then starts again \
         with your work so far. Do that instead of reporting `blocked`, which waits for a \
         person.\n\n\
         The title may become a public commit message, so keep project names, code and \
         secrets out of it. Never put a secret in any field."
            .into()
    }

    fn input_schema(&self) -> Value {
        let text = |d: &str| json!({ "type": "string", "description": d });
        json!({
            "type": "object",
            "properties": {
                "title": text("The problem in the factory, in one short line."),
                "what_happened": text("What you were doing and what the factory did."),
                "needed": text("What the factory should have done instead."),
                "evidence": text("The tool call or command, and the exact error or output."),
                "wait_for_fix": {
                    "type": "boolean",
                    "description": "Hold this work order until the fix is running. Ends your turn. \
                                    Default false.",
                },
            },
            "required": ["title", "what_happened", "needed", "evidence"]
        })
    }

    async fn run(&self, input: Value, shop: &Sandbox) -> ToolOutcome {
        let filed = read(NAME, &input).and_then(|(title, body)| {
            crate::factory::intake::file_from_run(shop.plan(), &title, &body)
                .map_err(Refusal::Refused)
        });
        match filed {
            Ok(id) => self::filed(
                &id,
                &input,
                shop,
                "Carry on with your work; it will not be fixed during this stage.",
            ),
            Err(refusal) => refusal.into(),
        }
    }
}

/// The title on one line, and the body as the request keeps it. Shared with
/// `file_request`, which takes the same fields.
pub(super) fn read(tool: &str, input: &Value) -> Result<(String, String), Refusal> {
    let text = |key: &str| {
        input
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| Refusal::BadArguments {
                tool: tool.to_string(),
                detail: format!("`{key}` is missing or empty"),
            })
    };
    let title = text("title")?
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let body = format!(
        "What happened:\n{}\n\nWhat was needed instead:\n{}\n\nEvidence:\n{}",
        text("what_happened")?,
        text("needed")?,
        text("evidence")?
    );
    Ok((title, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_field_is_needed_and_the_title_is_one_line() {
        let full = json!({
            "title": " Ports\n collide ", "what_happened": "a", "needed": "b", "evidence": "c",
        });
        let (title, body) = read(NAME, &full).unwrap();
        assert_eq!(title, "Ports collide");
        assert_eq!(
            body,
            "What happened:\na\n\nWhat was needed instead:\nb\n\nEvidence:\nc"
        );
        for key in ["title", "what_happened", "needed", "evidence"] {
            let mut missing = full.clone();
            missing[key] = json!("  ");
            let why = read(NAME, &missing).unwrap_err().to_string();
            assert!(why.contains(key), "{why}");
        }
    }
}
