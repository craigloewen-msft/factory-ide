//! The domain model: the opened folder, its projects, plans and their logs.

use crate::ids::*;

/// The tool a model calls to stop and ask the user something.
///
/// Named here rather than only in `factory-app::tools::ask_user_question`
/// because three different places have to recognise a parked question by name:
/// the tool itself, the server describing what a plan is doing, and the browser
/// deciding to draw the question rather than a deed. Two of those compile to
/// wasm and cannot see the tool, so the string was written out three times and
/// a rename would have broken the other two silently.
pub const ASK_USER_QUESTION: &str = "ask_user_question";

/// What a tool call is doing, in a few words: "bash: cargo test", "Waiting on you".
/// Shared by the agent loop (for `Plan::working_on`) and the activity views.
pub fn describe_action(tool: &str, input: &serde_json::Value) -> String {
    // Waiting on a person is not the same kind of busy as running a command,
    // and "who is blocked behind whom" is one of the three questions this
    // product exists to answer. It gets said in those words rather than being
    // rendered as another tool name.
    if tool == ASK_USER_QUESTION {
        return "Waiting on you".to_string();
    }

    // Likewise a plan put to him. Not a command running and not a question
    // either: the turn is over and the next move is his, which is a different
    // sort of "busy" again and worth its own words.
    if tool == "propose_plan" {
        return "Waiting for your go-ahead".to_string();
    }

    // Findings, which are the same kind of ending: the turn is over and the
    // next move is a reading.
    if tool == "submit_review" {
        return "Handing you its findings".to_string();
    }

    let subject = ["cmd", "path", "pattern", "url", "selector", "query"]
        .iter()
        .find_map(|k| input.get(*k).and_then(|v| v.as_str()))
        .unwrap_or_default()
        .trim();

    if subject.is_empty() {
        return format!("Running {tool}");
    }

    let short: String = subject.chars().take(60).collect();
    format!("{tool}: {short}")
}

mod catalogue;
mod plan;
mod site;
mod status;
mod transcript;
mod workspace;

pub use catalogue::*;
pub use plan::*;
pub use site::*;
pub use status::*;
pub use transcript::*;
pub use workspace::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_off_call_is_told_apart_from_a_refusal() {
        assert!(ToolOutcome::interrupted("The server stopped").is_interrupted());
        let legacy = ToolOutcome::Refused {
            reason:
                "The King called a halt while this was running. Whether it finished is unknown."
                    .into(),
        };
        assert!(
            legacy.is_interrupted(),
            "records written before the constructor count"
        );
        assert!(!ToolOutcome::Refused {
            reason: "no such handle".into()
        }
        .is_interrupted());
        assert!(!ToolOutcome::done("Whether it finished is unknown.").is_interrupted());
    }
    fn catalogue() -> ModelCatalogue {
        ModelCatalogue {
            options: vec![
                ModelOption {
                    id: "mock".into(),
                    label: "Mock (offline)".into(),
                    vendor: "Offline".into(),
                    context_window: 0,
                    recommended: false,
                    efforts: Vec::new(),
                    can_act: true,
                    can_see: false,
                    max_output_tokens: None,
                },
                ModelOption {
                    id: "copilot/claude-opus-5".into(),
                    label: "Claude Opus 5".into(),
                    vendor: "Anthropic".into(),
                    context_window: 1_000_000,
                    recommended: true,
                    efforts: vec![ModelEffort::Low, ModelEffort::High],
                    can_act: true,
                    can_see: true,
                    max_output_tokens: Some(64_000),
                },
            ],
            default_id: "copilot/claude-opus-5".into(),
            pinned_offline: false,
            credential: CredentialState::Ready,
            detail: String::new(),
        }
    }

    /// The user's browser remembers a choice for longer than any catalogue
    /// lives. A withdrawn model or an effort a model no longer declares must
    /// degrade quietly -- if either could error, last week's localStorage would
    /// wedge today's dock, and sending an undeclared effort earns an opaque 400.
    ///
    /// The invariant is precisely: *the resolved choice never carries an effort
    /// the resolved model does not declare.* Not "a fallback drops the effort" --
    /// that was only ever true by accident, back when the fallback was the mock
    /// and the mock declares no efforts at all.
    #[test]
    fn a_stale_remembered_choice_degrades_rather_than_erroring() {
        let catalogue = catalogue();

        let withdrawn = ModelChoice::new("copilot/gone-last-year", Some(ModelEffort::High));
        assert_eq!(
            catalogue.resolve(Some(&withdrawn)),
            ModelChoice::new("copilot/claude-opus-5", Some(ModelEffort::High)),
            "an unknown model falls back to the default, keeping an effort that \
             default also declares"
        );

        let undeclared = ModelChoice::new("copilot/claude-opus-5", Some(ModelEffort::Max));
        assert_eq!(
            catalogue.resolve(Some(&undeclared)),
            ModelChoice::new("copilot/claude-opus-5", None),
            "an effort the model does not declare falls back to the model's own default"
        );

        // The two degradations compounding: an unknown model *and* an effort the
        // fallback does not declare. This is the case that would reach the wire
        // as a 400 if `resolve` checked the effort against the remembered model
        // rather than the resolved one.
        let doubly_stale = ModelChoice::new("copilot/gone-last-year", Some(ModelEffort::Max));
        assert_eq!(
            catalogue.resolve(Some(&doubly_stale)),
            ModelChoice::new("copilot/claude-opus-5", None)
        );

        let good = ModelChoice::new("copilot/claude-opus-5", Some(ModelEffort::Low));
        assert_eq!(catalogue.resolve(Some(&good)), good);
        assert_eq!(
            catalogue.resolve(None),
            ModelChoice::new("copilot/claude-opus-5", None)
        );
    }

    /// A level the user set is a *standing wish*, not a promise about whichever
    /// model happens to be selected. Passing through a model that declares no
    /// efforts at all -- the offline mock, which is exactly where a user lands
    /// whenever no credential works -- must not destroy it.
    ///
    /// This pins the division of labour the bug came from: the picker
    /// **remembers**, `resolve` **decides**. Re-adding a filter to the
    /// remembering half looks like belt-and-braces and is actually the whole
    /// defect, because the wish is stored and outlives the round trip.
    #[test]
    fn a_standing_effort_survives_a_model_that_cannot_honour_it() {
        let catalogue = catalogue();
        let wish = ModelChoice::new("copilot/claude-opus-5", Some(ModelEffort::High));

        // Onto the mock, which declares nothing. The wish is kept...
        let on_mock = wish.with_model("mock");
        assert_eq!(on_mock.effort, Some(ModelEffort::High));

        // ...and yet never reaches the wire, because resolving still drops it.
        assert_eq!(
            catalogue.resolve(Some(&on_mock)),
            ModelChoice::new("mock", None),
            "a level the resolved model does not declare is still never sent"
        );

        // Back to a model that does declare it, and the wish is honoured again.
        let back = on_mock.with_model("copilot/claude-opus-5");
        assert_eq!(
            catalogue.resolve(Some(&back)),
            ModelChoice::new("copilot/claude-opus-5", Some(ModelEffort::High)),
            "the round trip through an effortless model must not have erased it"
        );
    }

    /// The mock declares a context window of zero, and it is the model the user
    /// lands on whenever no credential works -- so "a window of nothing" is a
    /// state the header genuinely renders, not a defensive hypothetical.
    ///
    /// `None` is the whole point: it is what makes the bar *absent* rather than
    /// drawn at some fabricated fraction of a limit nobody declared. The other
    /// half pinned here is the cap, because a provider that counts its own
    /// reply can report past its limit, and "104% of 200K" reads as a bug in
    /// Kingdom rather than as a full window.
    #[test]
    fn a_window_nobody_declared_yields_no_reading() {
        assert_eq!(
            ContextUsage {
                tokens: 4_000,
                window: 0,
                bytes: 0,
            }
            .percent(),
            None
        );

        assert_eq!(
            ContextUsage {
                tokens: 50_000,
                window: 200_000,
                bytes: 0,
            }
            .percent(),
            Some(25)
        );

        assert_eq!(
            ContextUsage {
                tokens: 208_000,
                window: 200_000,
                bytes: 0,
            }
            .percent(),
            Some(100),
            "a full window reads as full, never as more than full"
        );
    }

    /// The other limit, reported in the unit it is actually enforced in.
    ///
    /// A gateway refuses on a token window *and* on a request size, and Kingdom
    /// has met both. The second killed a plan three times in ninety seconds
    /// while `percent()` reported 26% of a million -- true, and about the wrong
    /// quantity. This is the number that would have said why.
    ///
    /// The zero case is the one that matters for correctness rather than
    /// presentation: every plan recorded before this field existed loads with
    /// `bytes: 0` via `#[serde(default)]`, and a header that printed "0 KB" for
    /// those would be claiming a measurement nobody took.
    #[test]
    fn an_unmeasured_request_weighs_nothing_rather_than_zero() {
        let unmeasured = ContextUsage {
            tokens: 4_000,
            window: 1_000_000,
            bytes: 0,
        };
        assert_eq!(
            unmeasured.weight(),
            None,
            "a plan recorded before this was measured must say nothing, not '0 KB'"
        );

        // Below a megabyte, kilobytes. The unit a small request is legible in.
        assert_eq!(
            ContextUsage {
                bytes: 442 * 1024,
                ..unmeasured
            }
            .weight()
            .as_deref(),
            Some("442 KB")
        );

        // Past it, megabytes -- because the limit this exists to warn about is
        // quoted in megabytes, and a reader meeting it has no time to divide.
        // 1,520,435 is a real figure: the last request of a real plan, which is
        // 1.45 MB and so reads as 1.4 rather than 1.5. Rounding down at the
        // tenth is the right direction for a number compared against a ceiling.
        assert_eq!(
            ContextUsage {
                bytes: 1_520_435,
                ..unmeasured
            }
            .weight()
            .as_deref(),
            Some("1.4 MB")
        );
    }

    /// The backend is read off the id so the two cannot disagree; a plan drawn
    /// by Copilot must never be re-drafted by the mock because a separate
    /// setting drifted.
    #[test]
    fn a_choice_routes_by_its_own_id() {
        let copilot = ModelChoice::new("copilot/claude-opus-5", None);
        assert_eq!(copilot.namespace(), "copilot");
        assert_eq!(copilot.api_name(), "claude-opus-5");

        // The mock is not special-cased: a bare id is its own namespace, which
        // is what lets it be listed and chosen like any other model.
        let mock = ModelChoice::new("mock", None);
        assert_eq!(mock.namespace(), "mock");
        assert_eq!(mock.api_name(), "mock");
    }
}
