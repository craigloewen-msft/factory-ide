//! A deterministic, offline model.
//!
//! This exists so the whole drafting path -- busy mark, draft, transcript, status
//! transitions -- can be exercised without a credential, a network, or a bill.
//! It is an ordinary entry in the picker: a provider serving one model, chosen
//! the same way any other model is chosen. Being the only one that can never
//! fail to be available is what makes it the fallback, and that falls out of
//! the list rather than being written into it.
//!
//! Determinism is the entire point, so there is no randomness and no clock
//! here. The scenario is chosen from a byte sum of the prompt, and can be
//! pinned outright with a `[[scenario:NAME]]` marker, which is what makes
//! end-to-end flows authorable: a test can demand the blocked case rather than
//! hoping for it.

use super::{
    Act, Acts, Answer, Brief, Draft, Model, ModelError, Provider, ProviderCatalogue, Reply,
};
use crate::tools::{file_factory_request, file_request};
use factory_core::{CredentialState, ModelChoice, ModelOption, Speaker, Turn};

/// The namespaced id, which for a single-model provider is just its namespace.
pub const MODEL_ID: &str = "mock";

#[derive(Debug, Default)]
pub struct MockProvider;

#[derive(Debug, Default)]
pub struct MockModel;

#[async_trait::async_trait]
impl Provider for MockProvider {
    fn namespace(&self) -> &'static str {
        MODEL_ID
    }

    /// One model, always available, needing nothing.
    ///
    /// Not `recommended`, so it sinks below real models once any are on offer --
    /// but when a credential is missing it is the only entry, and therefore
    /// still what the user lands on.
    async fn catalogue(&self) -> ProviderCatalogue {
        ProviderCatalogue {
            options: vec![ModelOption {
                id: MODEL_ID.to_string(),
                label: "Mock (offline)".to_string(),
                vendor: "Offline".to_string(),
                context_window: 0,
                recommended: false,
                efforts: Vec::new(),
                // The mock drives the whole tool loop offline. That is the
                // point of it: without a model that can act and needs no
                // credential, the loop is only testable against a paid gateway.
                can_act: true,
                // Claimed for the same reason: `read_image` must be reachable
                // without a credential, or the only way to exercise the image
                // path is against a real gateway. The mock discards what it is
                // shown -- it has no eyes -- but the tool runs and the picture
                // travels, which is the part worth testing offline.
                can_see: true,
                // No wire, so no budget to declare. `None` exercises the
                // fallback path, which is the one every model that declines to
                // publish a limit takes.
                max_output_tokens: None,
            }],
            credential: CredentialState::Ready,
            detail: "The offline mock needs no credential.".to_string(),
        }
    }

    async fn open(&self, _choice: &ModelChoice) -> Result<Box<dyn Model>, ModelError> {
        Ok(Box::new(MockModel))
    }
}

/// The shapes of reply the UI needs to be able to render.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scenario {
    /// Describes the project. The common case.
    Survey,
    /// Proposes concrete changes to specific files.
    Plan,
    /// Declines the work.
    Refuse,
    /// Takes visible time, so the drafting state is observable.
    Slow,
    /// Fails, so the failure path is reachable on demand.
    Error,
    /// Asks the user a question, then answers from what he chose.
    ///
    /// The offline rehearsal for the one thing request/response could never do:
    /// the server speaking first, and a tool call that parks until a person
    /// replies.
    Ask,
    /// Asks the user *several* questions at once, one of them multi-select.
    ///
    /// Its own scenario rather than a bigger [`Scenario::Ask`], because the two
    /// rehearse genuinely different UI: one question is a card with a Submit
    /// under it, and several is a wizard with a place in it that has to survive
    /// every push the conversation receives. Without this the multi-question path
    /// could only be exercised against a real gateway, and the user's place in
    /// it could not be exercised at all.
    AskSeveral,
    /// Uses a tool, then answers from its result.
    ///
    /// The offline rehearsal for the whole turn loop: a first call that asks to
    /// act and a second that speaks, decided by what it finds in the
    /// transcript. Without this the loop could only be exercised against a real
    /// gateway, which is exactly the dependency the mock exists to remove.
    Work,
    /// Sends two subagents, then answers from what they report.
    ///
    /// The offline rehearsal for the fan-out: two sub-agents running at once,
    /// each a real plan with its own conversation. It exercises the part that
    /// has no other test -- subagents being created, drafted concurrently and
    /// collected -- and it is the only way to see the parent's subagent rows go
    /// live without a credential.
    Subagents,
    /// Proposes a plan, then carries it out once the user accepts.
    ///
    /// The offline rehearsal for the whole point of the product: a model that
    /// draws something up and stops, a user who reads it and says start, and
    /// the same conversation continuing with tools it did not have before.
    /// Without this the approval path could only be exercised against a real
    /// gateway, which is exactly the dependency the mock exists to remove --
    /// and this is now the most important path there is to rehearse.
    Propose,
    /// Reviews a pull request: looks at the history, writes findings, and hands
    /// them back -- and again, revised, after each follow-up.
    ///
    /// Chosen by the remit rather than by the prompt: a plan offered
    /// `submit_review` is a review whatever its words hash to, exactly as a
    /// plan that has proposed stays in [`Scenario::Propose`].
    Review,
}

impl Scenario {
    /// Picks a scenario for a prompt: an explicit marker if present, otherwise a
    /// stable hash so the same prompt always produces the same draft.
    pub fn for_prompt(prompt: &str) -> Scenario {
        if let Some(named) = Scenario::from_marker(prompt) {
            return named;
        }
        // Sum of bytes, not DefaultHasher: the latter is explicitly not stable
        // across Rust releases, which would break determinism silently.
        let sum: usize = prompt.trim().bytes().map(usize::from).sum();
        match sum % 3 {
            0 => Scenario::Survey,
            1 => Scenario::Plan,
            _ => Scenario::Survey,
        }
    }

    /// The raw `[[scenario:NAME]]` marker in a prompt, if any.
    fn marker(prompt: &str) -> Option<String> {
        let start = prompt.find("[[scenario:")? + "[[scenario:".len();
        let end = prompt[start..].find("]]")? + start;
        Some(prompt[start..end].trim().to_string())
    }

    fn from_marker(prompt: &str) -> Option<Scenario> {
        let start = prompt.find("[[scenario:")? + "[[scenario:".len();
        let rest = &prompt[start..];
        let end = rest.find("]]")?;
        match rest[..end].trim().to_ascii_lowercase().as_str() {
            "survey" => Some(Scenario::Survey),
            "plan" => Some(Scenario::Plan),
            "refuse" | "blocked" => Some(Scenario::Refuse),
            "slow" => Some(Scenario::Slow),
            "error" => Some(Scenario::Error),
            "work" | "tools" => Some(Scenario::Work),
            "subagent" | "subagents" | "errand" | "errands" => Some(Scenario::Subagents),
            "ask" => Some(Scenario::Ask),
            "ask-many" | "ask-several" => Some(Scenario::AskSeveral),
            "propose" | "proposal" => Some(Scenario::Propose),
            _ => None,
        }
    }
}

#[async_trait::async_trait]
impl Model for MockModel {
    fn can_see(&self) -> bool {
        true
    }

    /// Always untallied: the mock has no gateway to count anything, and
    /// inventing a number would put a bar on screen measuring nothing. It
    /// declares no context window either, so there would be nothing to measure
    /// it against.
    async fn take_turn(&self, brief: &Brief) -> Result<Answer, ModelError> {
        self.reply_to(brief).await.map(Answer::untallied)
    }

    fn id(&self) -> &str {
        MODEL_ID
    }
}

impl MockModel {
    /// The scenario's reply, before it is wrapped with what it cost.
    ///
    /// Split out only so the cost is added in one place rather than at every
    /// `Ok` in the match below.
    async fn reply_to(&self, brief: &Brief) -> Result<Reply, ModelError> {
        let prompt = latest_prompt(brief);
        // A conversation that has put a plan to the user and not been approved
        // is still *in* the proposing conversation, whatever their latest words
        // hash to. Without this the mock falls out of the scenario the moment
        // they ask for a change -- and the revision loop, which is half of what
        // this scenario exists to rehearse, could never be exercised offline.
        // A run on a factory line answers to the stage it was given, whatever
        // its request hashes to: act once, then report. See `managed_reply`.
        // Told apart by the stage header too, since a plain conversation's
        // full tool list includes `report_stage` before `turn` filters it.
        if brief.tools.iter().any(|t| t.name == "report_stage")
            && prompt.starts_with(&format!("[{}", factory_core::WorkItemId::PREFIX))
        {
            return Ok(managed_reply(brief, &prompt));
        }
        if brief.tools.is_empty() && prompt.starts_with("[TRIAGE") {
            return Ok(triage_reply(&prompt));
        }
        // A browsing subagent -- what `browser_test` sends -- drives the browser,
        // so a rehearsal exercises the real Chrome path end to end.
        if brief.tools.iter().any(|t| t.name == "browser_navigate")
            && !brief.tools.iter().any(|t| t.name == "bash")
        {
            if tested_already(brief) && Scenario::marker(&prompt).as_deref() == Some(SLOW_TEST) {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            }
            return Ok(browse_reply(brief, &prompt));
        }
        if let Some((tool, input)) = named_call(&prompt) {
            return Ok(match done_since_last_word(brief) {
                None => Reply::Acts(Acts::plain(vec![Act {
                    id: format!("mock-named-call-{}", brief.turns.len()),
                    tool,
                    input,
                }])),
                Some(result) => Reply::Spoke(Draft {
                    summary: format!("Called {tool}."),
                    body: result,
                }),
            });
        }
        let reviewing = brief.tools.iter().any(|t| t.name == "submit_review");
        // A plan fixing a review's findings is the propose-approve-work path
        // whatever its prompt hashes to, so that path can be rehearsed offline
        // end to end: findings, Fix, proposal, approval, Push.
        let fixing = brief.system_prompt.workspace.contains(FIXING_MARK);
        let scenario = if reviewing {
            Scenario::Review
        } else if fixing || (proposed_already(brief) && !approved(brief)) {
            Scenario::Propose
        } else {
            Scenario::for_prompt(&prompt)
        };

        if scenario == Scenario::Slow {
            // Long enough for the drafting state to be visible on the floor, short
            // enough not to make testing tedious.
            // Tests only need the turn to be visibly in flight, not for long.
            let delay = if cfg!(test) { 300 } else { 3000 };
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }

        let city = &brief.system_prompt.city;

        match scenario {
            Scenario::Error => Err(ModelError::Transport(
                "the mock model was asked to fail (scenario: error)".to_string(),
            )),

            Scenario::Refuse => Err(ModelError::Refused(format!(
                "This request cannot be drafted for {}: the mock model was asked to refuse \
                 (scenario: refuse).",
                city.name
            ))),

            Scenario::Ask => Ok(match done_already(brief) {
                None => Reply::Acts(
                    Acts::plain(vec![Act {
                        id: "mock-question-1".to_string(),
                        tool: factory_core::ASK_USER_QUESTION.to_string(),
                        input: serde_json::json!({
                            "questions": [{
                                "question": format!(
                                    "There are two ways to go about {}. Which do you want?",
                                    city.name
                                ),
                                "header": "Approach",
                                "options": [
                                    {
                                        "label": "The careful way",
                                        "description": "Read everything first, change one thing, \
                                                        and check it before going further."
                                    },
                                    {
                                        "label": "The quick way",
                                        "description": "Make the obvious change and see whether \
                                                        it builds."
                                    }
                                ]
                            }]
                        }),
                    }])
                    // A remark above a question the user has to answer: the
                    // sentence that says why he is being asked, which is the
                    // moment it is worth the most.
                    .saying(format!(
                        "Before I go further on {}, there's a fork here I'd rather not \
                         guess at.",
                        city.name
                    )),
                ),
                Some(chosen) => Reply::Spoke(Draft {
                    summary: format!("Asked the user, who chose: {}", chosen.trim()),
                    body: format!(
                        "You chose \"{}\", so that is how I would proceed on {}.\n\n\
                         (Drafted by the mock model \u{2014} no real work was done.)",
                        chosen.trim(),
                        city.name
                    ),
                }),
            }),

            // Several at once, one of them multi-select. The conversation puts them
            // to the user one at a time; what comes back here is the composed
            // answer, which is why the reply quotes it whole rather than
            // pretending it was a single choice.
            Scenario::AskSeveral => Ok(match done_already(brief) {
                None => Reply::Acts(
                    Acts::plain(vec![Act {
                        id: "mock-question-many".to_string(),
                        tool: factory_core::ASK_USER_QUESTION.to_string(),
                        input: serde_json::json!({
                            "questions": [
                                {
                                    "question": format!(
                                        "How should I approach {}?",
                                        city.name
                                    ),
                                    "header": "Approach",
                                    "options": [
                                        {
                                            "label": "The careful way",
                                            "description": "Read everything first, change \
                                                            one thing, and check it."
                                        },
                                        {
                                            "label": "The quick way",
                                            "description": "Make the obvious change and see \
                                                            whether it builds."
                                        }
                                    ]
                                },
                                {
                                    "question": "Which of these should I leave alone?",
                                    "header": "Untouched",
                                    "multi_select": true,
                                    "options": [
                                        { "label": "The tests" },
                                        { "label": "The build files" },
                                        {
                                            "label": "The styles",
                                            "description": "Anything under style/."
                                        }
                                    ]
                                },
                                {
                                    "question": "And how would you like it proved?",
                                    "header": "Proof",
                                    "options": [
                                        { "label": "Tests only" },
                                        {
                                            "label": "Tests and a screenshot",
                                            "description": "Slower, but you see it."
                                        }
                                    ]
                                }
                            ]
                        }),
                    }])
                    .saying(format!(
                        "There are a few things about {} I would rather have from you than \
                         guess at.",
                        city.name
                    )),
                ),
                Some(chosen) => Reply::Spoke(Draft {
                    summary: "Asked the user three things, and heard back.".to_string(),
                    body: format!(
                        "You said:\n\n{}\n\nSo that is how I would proceed on {}.\n\n\
                         (Drafted by the mock model \u{2014} no real work was done.)",
                        chosen.trim(),
                        city.name
                    ),
                }),
            }),

            // Act on the first pass, speak on the second. Which pass this is
            // comes from the transcript rather than from any state held here:
            // the model is asked afresh each time, so a mock that remembered
            // would be rehearsing something the real loop does not do.
            Scenario::Work => Ok(match done_already(brief) {
                None => Reply::Acts(
                    Acts::plain(vec![Act {
                        id: "mock-call-1".to_string(),
                        tool: "think".to_string(),
                        input: serde_json::json!({
                            "thoughts": format!(
                                "The request is {prompt:?}. {} is a {} project, so I \
                                 should start by reading what is already there.",
                                city.name, city.stack
                            )
                        }),
                    }])
                    // The words a real reply carries alongside its calls. Here
                    // so the conversation's remark is reachable offline: without a
                    // provider saying anything, the one state that view exists
                    // to draw could not be seen in a proving ground at all.
                    .saying(format!(
                        "I'll start by working out the shape of {} before I touch anything \
                         \u{2014} it's a {} project, and I don't yet know what calls what.",
                        city.name, city.stack
                    ))
                    .thinking(format!(
                        "The request is {prompt:?}.\n\
                         Two ways at this: read the entry point and follow it outwards, or \
                         search for the names in the request and work back from there.\n\
                         Following the entry point in {} costs little, and it gives me \
                         the call graph rather than a pile of matches.\n\
                         Starting there.",
                        city.name
                    )),
                ),
                Some(result) => Reply::Spoke(Draft {
                    summary: format!("Used a tool, then reported on {}.", city.name),
                    body: format!(
                        "On the request \"{}\":\n\n\
                         I thought it through first, and concluded:\n\n  {}\n\n\
                         (Drafted by the mock model \u{2014} no real work was done.)",
                        prompt.trim(),
                        result.trim()
                    ),
                }),
            }),

            // Send on the first pass, speak on the second -- the same shape as
            // `Work`, and read from the transcript for the same reason.
            //
            // The subagents themselves are drafted by this same mock: their
            // task text hashes to an ordinary speaking scenario, which is
            // exactly the behaviour being rehearsed.
            Scenario::Subagents => Ok(match done_already(brief) {
                None => Reply::Acts(
                    Acts::plain(vec![Act {
                        id: "mock-subagent-1".to_string(),
                        tool: "spawn_agents".to_string(),
                        input: serde_json::json!({
                            "tasks": [
                                {
                                    "task": format!(
                                        "Survey the shape of {}: what kind of project is \
                                         it, and what are its largest parts?",
                                        city.name
                                    )
                                },
                                {
                                    "task": format!(
                                        "Look for anything in {} that looks unfinished \
                                         or inconsistent, and say where it is.",
                                        city.name
                                    )
                                }
                            ]
                        }),
                    }])
                    // A remark on a call the conversation draws as something other
                    // than a deed line -- which is the case the view's grouping
                    // has to get right, and the one nothing else rehearses.
                    .saying(format!(
                        "Two questions about {} that don't depend on each other, so I'll \
                         send them out together rather than answer them in turn.",
                        city.name
                    )),
                ),
                Some(reports) => Reply::Spoke(Draft {
                    summary: format!(
                        "Sent two helper agents into {} and read them back.",
                        city.name
                    ),
                    body: format!(
                        "On the request \"{}\":\n\n\
                         I sent two helper agents to look at {} in parallel. They \
                         reported:\n\n{}\n\n\
                         (Drafted by the mock model \u{2014} no real work was done.)",
                        prompt.trim(),
                        city.name,
                        reports.trim()
                    ),
                }),
            }),

            Scenario::Plan | Scenario::Slow => Ok(Reply::Spoke(Draft {
                summary: format!("Proposes a starting point in {}.", city.name),
                body: format!(
                    "On the request \"{}\":\n\n\
                         {} is a {} project. I would begin at its entry point and \
                         work outwards.\n\n\
                         (Drafted by the mock model — no real work was done.)",
                    prompt.trim(),
                    city.name,
                    city.stack,
                ),
            })),

            // Propose on the first pass; once the user has accepted, act and
            // then speak. Which stage this is comes entirely from the
            // transcript, for the same reason as `Work` -- and here it matters
            // more, because the real thing genuinely spans two separate turns
            // with a human decision between them.
            //
            // Two calls, in the order the real flow takes them: the plan is
            // written to the draft and then proposed by path. The mock is the
            // offline demonstration of the flow, so a mock that proposed out of
            // thin air would show a workflow that no longer exists -- and would
            // be refused, since `propose_plan` reads the file.
            Scenario::Propose if !approved(brief) => {
                // A revision quotes what they asked for, so the user can see their
                // feedback was actually read rather than a fresh plan appearing
                // that happens to look the same.
                let revising = revision_note(brief);
                let nth = proposals_so_far(brief) + 1;
                let draft = crate::tools::propose_plan::DRAFT;
                let body = format!(
                    "# Tidy the edges of {}\n\n\
                     {revising}On the request \"{}\":\n\n\
                     ## What I would do\n\n\
                     {} is a {} project. I would work through it in \
                     three steps, checking after each.\n\n\
                     ## The changes\n\n\
                     1. Read the entry point and map what calls what.\n\
                     2. Make the change itself, in one place.\n\
                     3. Run the tests and report what moved.\n\n\
                     ## What I am assuming\n\n\
                     That the tests currently pass. I have not run them.\n\n\
                     (Drafted by the mock model \u{2014} no real work was done.)",
                    city.name,
                    prompt.trim(),
                    city.name,
                    city.stack
                );

                Ok(Reply::Acts(
                    Acts::plain(vec![
                        Act {
                            id: format!("mock-draft-{nth}"),
                            tool: "patch".to_string(),
                            input: serde_json::json!({
                                "path": draft,
                                "patches": [{ "operation": "overwrite", "newText": body }]
                            }),
                        },
                        Act {
                            id: format!("mock-proposal-{nth}"),
                            tool: "propose_plan".to_string(),
                            input: serde_json::json!({ "draft": draft }),
                        },
                    ])
                    // Two calls, one reply, one remark. The conversation must draw
                    // this sentence above the first deed and not above both,
                    // which is the whole of what `remark` is guarding.
                    .saying(
                        "I'll write the plan down and then put it to you \u{2014} it's easier \
                         to argue with on the page than in a paragraph.",
                    ),
                ))
            }

            Scenario::Propose => Ok(match done_since_approval(brief) {
                // Approved, and nothing done since: the model now has tools it
                // did not have a moment ago, so it uses one.
                None => Reply::Acts(Acts::plain(vec![Act {
                    id: "mock-approved-1".to_string(),
                    tool: "think".to_string(),
                    input: serde_json::json!({
                        "thoughts": format!(
                            "The user approved the plan for {}. Step one was to read the \
                             entry point, so that is where I start.",
                            city.name
                        )
                    }),
                }])),
                Some(result) => Reply::Spoke(Draft {
                    summary: format!("Carried out the approved plan for {}.", city.name),
                    body: format!(
                        "The plan is done.\n\n\
                         I began as proposed, and concluded:\n\n  {}\n\n\
                         (Drafted by the mock model \u{2014} no real work was done.)",
                        result.trim()
                    ),
                }),
            }),

            Scenario::Review => Ok(match done_since_last_word(brief) {
                // A real reviewer starts by looking; so does the rehearsal, so
                // the conversation shows a deed before the findings.
                None => Reply::Acts(
                    Acts::plain(vec![Act {
                        id: format!("mock-review-look-{}", reviews_so_far(brief) + 1),
                        tool: "bash".to_string(),
                        input: serde_json::json!({
                            "cmd": "git log --oneline -5 && git status --short | head -20",
                            "wait_seconds": 15
                        }),
                    }])
                    .saying("I'll look at what this pull request changed before I judge it."),
                ),
                Some(_) if !tried_in_browser(brief) => browser_test_act(
                    format!("mock-review-browse-{}", reviews_so_far(brief) + 1),
                    false,
                ),
                Some(_) => {
                    let looked = latest_report_of(brief, "bash").unwrap_or_default();
                    let tried = latest_report_of(brief, "browser_test").unwrap_or_default();
                    let nth = reviews_so_far(brief) + 1;
                    let draft = crate::tools::propose_plan::DRAFT;
                    let asked = if nth > 1 {
                        format!(
                            "Revised, having read: \"{}\".\n\n",
                            latest_prompt(brief).trim()
                        )
                    } else {
                        String::new()
                    };
                    let body = format!(
                        "# Works as described, with one thing to tidy\n\n\
                         {asked}## Summary\n\n\
                         A rehearsal review of {} by the mock model. The history it read:\n\n\
                         ```\n{}\n```\n\n\
                         ## Tested in the browser\n\n\
                         The mock model sent the factory's own page to `browser_test`. \
                         What came back:\n\n{}\n\n\
                         ## Findings\n\n\
                         - **Should fix** \u{2014} `src/lib.rs:1`: an example finding, so the \
                         card has something to show.\n\n\
                         ## Recommendations\n\n\
                         1. Address the finding above, then merge.\n\n\
                         ## Suggested review comments\n\n\
                         - `src/lib.rs:1` \u{2014} \"Could this handle the empty case?\"\n\n\
                         (Drafted by the mock model \u{2014} no real review was done.)",
                        city.name,
                        looked.trim(),
                        tried.trim(),
                    );
                    Reply::Acts(
                        Acts::plain(vec![
                            Act {
                                id: format!("mock-review-draft-{nth}"),
                                tool: "patch".to_string(),
                                input: serde_json::json!({
                                    "path": draft,
                                    "patches": [{ "operation": "overwrite", "newText": body }]
                                }),
                            },
                            Act {
                                id: format!("mock-review-{nth}"),
                                tool: "submit_review".to_string(),
                                input: serde_json::json!({
                                    "report": draft,
                                    "recommendation": "changes",
                                    "comments": [
                                        { "body": "Thanks for this. A couple of small points below. (Drafted by the mock model.)" },
                                        { "path": "README.md", "line": 1, "body": "Could this handle the empty case?" }
                                    ]
                                }),
                            },
                        ])
                        .saying("I'll write the findings down and hand them to you."),
                    )
                }
            }),

            Scenario::Survey => Ok(Reply::Spoke(Draft {
                summary: format!("A reading of {} as it stands.", city.name),
                body: format!(
                    "On the request \"{}\":\n\n\
                     {} sits at {}. It is a {} project, {}.\n\n\
                     (Drafted by the mock model — no real work was done.)",
                    prompt.trim(),
                    city.name,
                    city.path,
                    city.stack,
                    if city.has_git {
                        format!("under git with {} uncommitted file(s)", city.dirty_files)
                    } else {
                        "not under git".to_string()
                    }
                ),
            })),
        }
    }
}

/// A factory run's reply to one stage.
///
/// Read from the transcript since the stage's prompt, like every other
/// scenario: the first pass acts (a build stage writes a file, so there is
/// something to ship), the second reports. Markers in the request rehearse
/// what goes wrong:
///
/// - `[[scenario:report-blocked]]` -- reports `blocked` at once.
/// - `[[scenario:report-stale]]` -- reports the wrong attempt first, is
///   refused, then reports the right one.
/// - `[[scenario:no-report]]` -- ends the turn in prose, never reporting.
/// - `[[scenario:no-repro]]` -- Reproduce reports without a repro.
/// - `[[scenario:repro-green]]` -- Reproduce's repro passes before the fix.
/// - `[[scenario:repro-change]]` -- in the note a Build is sent back with: asks
///   for the repro to be replaced, for as long as it is the one Reproduce left.
/// - `[[scenario:weaken-tests]]` -- Build also adds a test that keeps the others from running.
/// - `[[scenario:loop]]` -- makes the same call over and over, never reporting.
/// - `[[scenario:loop-once]]` -- the same, until it is told it went in circles.
/// - `[[scenario:slow-build]]` -- Build runs one command for two minutes after
///   its first, so there is something for a restart to cut off.
/// - `[[scenario:slow-test]]` -- Agent review's browser test takes 30 seconds
///   over its report, for the same reason.
/// - `[[scenario:factory-request]]` -- files a request about the factory first,
///   where the run is offered the tool.
/// - `[[scenario:file-request]]` -- the same, about the project it works on.
/// - `[[scenario:factory-wait]]`, `[[scenario:file-wait]]` -- each of those, once,
///   and waits for the fix.
///
/// An investigation of a stopped order reads `[[finding:NAME]]` out of that
/// order's request, which its own quotes: `fix` (the default), `outside`,
/// `none`, or `blocked` to stop in its turn.
///
/// Otherwise Reproduce leaves `.factory-demo/<item>.repro.sh`, which fails
/// until Build has written `.factory-demo/<item>.md`: red, then green.
fn managed_reply(brief: &Brief, prompt: &str) -> Reply {
    let header = prompt.lines().next().unwrap_or_default();
    let attempt: u64 = header
        .rsplit("attempt ")
        .next()
        .and_then(|t| t.trim_end_matches(']').trim().parse().ok())
        .unwrap_or(1);
    let item = header
        .trim_start_matches('[')
        .split_whitespace()
        .next()
        .unwrap_or("WO-0")
        .to_string();
    let building = header.contains(" -- Build,");
    let reproducing = header.contains(" -- Reproduce,");
    // By its opening sentence: the rest is reworded by the project's coverage.
    let investigating = factory_core::pipeline::INVESTIGATE_BRIEF
        .split_once(". ")
        .is_some_and(|(opening, _)| prompt.contains(opening));
    let finding = investigating.then(|| finding_asked(brief));
    let marker = match finding.as_deref() {
        Some("blocked") => "report-blocked".to_string(),
        _ => Scenario::marker(prompt).unwrap_or_default(),
    };

    let since: Vec<&factory_core::ToolCall> = brief
        .turns
        .iter()
        .rev()
        .take_while(|t| {
            !matches!(t, Turn::Message(u)
                if u.speaker == Speaker::User && !crate::factory::runs::is_carry_on(&u.body))
        })
        .filter_map(|t| match t {
            // A call a restart cut off is made again.
            Turn::Tool(d) if d.outcome.as_ref().is_some_and(|o| !o.is_interrupted()) => Some(d),
            _ => None,
        })
        .collect();

    // A report refused because the item has moved on (scrapped, say) is final:
    // asking again only spins the turn loop until it is stopped.
    if let Some(refused) = since.iter().find(|d| {
        d.tool == "report_stage"
            && matches!(&d.outcome, Some(factory_core::ToolOutcome::Refused { reason }) if reason.contains("is not waiting on a stage report"))
    }) {
        return Reply::Spoke(Draft {
            summary: "Stopped: the stage report was refused.".into(),
            body: refused.report().to_string(),
        });
    }

    let finding = finding.filter(|f| f != "blocked");
    let repro_script = format!(".factory-demo/{item}.repro.sh");
    let repro = (reproducing && marker != "no-repro").then(|| format!("bash {repro_script}"));
    let report = |id: &str, attempt: u64, status: &str, summary: String, evidence: Vec<String>| {
        let mut input = serde_json::json!({
            "attempt": attempt,
            "status": status,
            "summary": summary,
            "evidence": evidence,
        });
        if let Some(repro) = &repro {
            input["repro"] = serde_json::Value::String(repro.clone());
        }
        if let Some(finding) = &finding {
            input["finding"] = serde_json::Value::String(finding.clone());
        }
        Reply::Acts(Acts::plain(vec![Act {
            id: id.to_string(),
            tool: "report_stage".to_string(),
            input,
        }]))
    };

    let waited = brief.turns.iter().any(|t| {
        matches!(t, Turn::Tool(c) if c.outcome.as_ref()
            .is_some_and(|o| file_factory_request::ended_the_turn(&c.tool, o)))
    });

    match marker.as_str() {
        "report-blocked" => {
            return report(
                "mock-report-blocked",
                attempt,
                "blocked",
                "I cannot tell which of two behaviours the request wants; it needs a decision."
                    .into(),
                vec![],
            )
        }
        "repro-change" if building && prompt.contains("The problem is shown by `") => {
            return Reply::Acts(Acts::plain(vec![Act {
                id: "mock-repro-change".to_string(),
                tool: "report_stage".to_string(),
                input: serde_json::json!({
                    "attempt": attempt,
                    "status": "blocked",
                    "summary": "You asked for no added tests, but the repro only passes with them.",
                    "repro_change": { "action": "replace", "command": "ls .factory-demo" },
                }),
            }]))
        }
        "no-report" => {
            return Reply::Spoke(Draft {
                summary: "Finished without reporting.".into(),
                body: "I looked into it and stopped here. (The mock model was asked never to \
                       report: scenario no-report.)"
                    .into(),
            })
        }
        "loop" | "loop-once"
            if marker == "loop" || !prompt.contains(factory_core::stop::WENT_IN_CIRCLES) =>
        {
            // The pause makes a rehearsal look like work; a test only needs the repeats.
            let cmd = if cfg!(test) {
                "echo still looking"
            } else {
                "sleep 1; echo still looking"
            };
            return Reply::Acts(Acts::plain(vec![Act {
                id: format!("mock-loop-{}", since.len()),
                tool: "bash".to_string(),
                input: serde_json::json!({
                    "op": "run",
                    "cmd": cmd,
                    "wait_seconds": 30,
                }),
            }]));
        }
        "factory-request" | "factory-wait"
            if brief
                .tools
                .iter()
                .any(|t| t.name == file_factory_request::NAME)
                && !since.iter().any(|d| d.tool == file_factory_request::NAME)
                && !waited =>
        {
            return Reply::Acts(Acts::plain(vec![Act {
                id: "mock-factory-request".to_string(),
                tool: file_factory_request::NAME.to_string(),
                input: serde_json::json!({
                    "title": "Waiting on a long command fails when the server restarts",
                    "what_happened": "I waited on a background command and its handle was gone.",
                    "needed": "The handle should survive a restart, or the call should say why not.",
                    "evidence": "bash op=wait: no such handle",
                    "wait_for_fix": marker == "factory-wait",
                }),
            }]));
        }
        "file-request" | "file-wait"
            if brief.tools.iter().any(|t| t.name == file_request::NAME)
                && !since.iter().any(|d| d.tool == file_request::NAME)
                && !waited =>
        {
            return Reply::Acts(Acts::plain(vec![Act {
                id: "mock-file-request".to_string(),
                tool: file_request::NAME.to_string(),
                input: serde_json::json!({
                    "title": "The test command runs no tests",
                    "what_happened": "I ran the tests and none were found, yet it passed.",
                    "needed": "It should run the tests, or fail when there are none.",
                    "evidence": "test result: ok. 0 passed; 0 failed",
                    "wait_for_fix": marker == "file-wait",
                }),
            }]));
        }
        "report-stale" if since.is_empty() => {
            return report(
                "mock-report-stale",
                attempt + 7,
                "done",
                "A report for an attempt that is not this one.".into(),
                vec![],
            )
        }
        _ => {}
    }

    // A review stage files its findings with `submit_review` before it
    // reports, as a review conversation does; QC then shows them.
    let reviewing = header.contains(" -- Agent review,")
        && brief.tools.iter().any(|t| t.name == "submit_review");
    if reviewing && !cfg!(test) && !since.iter().any(|d| d.tool == "browser_test") {
        return browser_test_act("mock-line-review-browse".to_string(), marker == SLOW_TEST);
    }
    if reviewing && !since.iter().any(|d| d.tool == "submit_review") {
        return managed_review(&brief.system_prompt.city.name);
    }

    if !since.iter().any(|d| d.tool != "report_stage") {
        let act = if reproducing {
            let check = if marker == "repro-green" {
                "true".to_string()
            } else {
                format!("test -f .factory-demo/{item}.md")
            };
            Act {
                id: "mock-repro-1".to_string(),
                tool: "bash".to_string(),
                input: serde_json::json!({
                    "op": "run",
                    "cmd": format!(
                        "mkdir -p .factory-demo && printf '%s\\n' '{check}' > {repro_script} && cat {repro_script}"
                    ),
                    "wait_seconds": 30,
                }),
            }
        } else if building && marker == "weaken-tests" {
            let file = format!(".factory-demo/{item}.md");
            let test = format!(
                ".factory-demo/{}_test.rs",
                item.to_lowercase().replace('-', "_")
            );
            Act {
                id: "mock-build-1".to_string(),
                tool: "bash".to_string(),
                input: serde_json::json!({
                    "op": "run",
                    "cmd": format!(
                        "mkdir -p .factory-demo && printf '%s\\n' 'Work for {item}.' > {file} && printf '%s\\n' 'it.only(\"still broken\", () => {{}});' > {test}"
                    ),
                    "wait_seconds": 30,
                }),
            }
        } else if building {
            let file = format!(".factory-demo/{item}.md");
            Act {
                id: "mock-build-1".to_string(),
                tool: "bash".to_string(),
                input: serde_json::json!({
                    "op": "run",
                    "cmd": format!(
                        "mkdir -p .factory-demo && printf '%s\\n' 'Work for {item}, attempt {attempt}.' > {file} && cat {file}"
                    ),
                    "wait_seconds": 30,
                }),
            }
        } else {
            Act {
                id: "mock-think-1".to_string(),
                tool: "think".to_string(),
                input: serde_json::json!({
                    "thoughts": format!("Working through {header} before reporting.")
                }),
            }
        };
        return Reply::Acts(Acts::plain(vec![act]));
    }

    if building && marker == "slow-build" && !since.iter().any(|d| d.id == "mock-slow-1") {
        return Reply::Acts(Acts::plain(vec![Act {
            id: "mock-slow-1".to_string(),
            tool: "bash".to_string(),
            input: serde_json::json!({
                "op": "run",
                "cmd": "sleep 120; echo finished",
                "wait_seconds": 180,
            }),
        }]));
    }

    let evidence = since
        .iter()
        .filter(|d| d.tool != "report_stage")
        .map(|d| {
            format!(
                "{}: {}",
                d.tool,
                d.report().lines().next().unwrap_or("").trim()
            )
        })
        .collect();
    report(
        "mock-report-1",
        attempt,
        "done",
        format!(
            "{} done for {item} (attempt {attempt}). Drafted by the mock model; no real \
             work was judged.",
            header
                .split(" -- ")
                .nth(1)
                .and_then(|t| t.split(',').next())
                .unwrap_or("Stage")
        ),
        evidence,
    )
}

/// A review stage's findings: the report written, then submitted.
fn managed_review(city: &str) -> Reply {
    let draft = crate::tools::propose_plan::DRAFT;
    let body = format!(
        "# Works as described, with one thing to tidy\n\n\
         ## Summary\n\n\
         A rehearsal review of {city} by the mock model, run on a factory line.\n\n\
         ## Findings\n\n\
         - **Should fix** \u{2014} `README.md:1`: an example finding, so the packet has \
         something to show.\n\n\
         ## Recommendations\n\n\
         1. Address the finding above, then merge.\n\n\
         (Drafted by the mock model \u{2014} no real review was done.)"
    );
    Reply::Acts(
        Acts::plain(vec![
            Act {
                id: "mock-line-review-draft".to_string(),
                tool: "patch".to_string(),
                input: serde_json::json!({
                    "path": draft,
                    "patches": [{ "operation": "overwrite", "newText": body }]
                }),
            },
            Act {
                id: "mock-line-review".to_string(),
                tool: "submit_review".to_string(),
                input: serde_json::json!({
                    "report": draft,
                    "recommendation": "changes",
                    "comments": [
                        { "body": "Thanks for this. One small point below. (Drafted by the mock model.)" },
                        { "path": "README.md", "line": 1, "body": "Could this handle the empty case?" }
                    ]
                }),
            },
        ])
        .saying("I'll write the findings down and file them."),
    )
}

/// The `[[finding:NAME]]` a stopped order's request asks its investigation for.
fn finding_asked(brief: &Brief) -> String {
    brief
        .turns
        .iter()
        .filter_map(|t| match t {
            Turn::Message(m) if m.speaker == Speaker::User => Some(m.body.as_str()),
            _ => None,
        })
        .find_map(|body| Some(body.split_once("[[finding:")?.1.split_once("]]")?.0))
        .unwrap_or("fix")
        .to_string()
}

/// Triage, rehearsed: a deterministic reading of a `[TRIAGE …]` prompt.
///
/// Words like "bug", "crash", "broken" or "fix" read as a bug for the bug-fix
/// line, anything else as a feature. An exact title match against the
/// work listed is a duplicate. Markers steer it: `[[triage:unsure]]` (low
/// confidence), `[[triage:large]]` (XL), `[[triage:risky]]` (HIGH) and
/// `[[triage:out-of-scope]]`.
fn triage_reply(prompt: &str) -> Reply {
    let request = prompt
        .split_once("\nThe request:\n")
        .map(|(_, r)| r)
        .unwrap_or_default();
    let lower = request.to_ascii_lowercase();
    let title = request
        .lines()
        .find_map(|l| l.strip_prefix("Title: "))
        .unwrap_or_default()
        .trim();
    let lines: Vec<&str> = prompt
        .split_once("\nLines:\n")
        .map(|(_, rest)| rest)
        .unwrap_or_default()
        .lines()
        .take_while(|l| l.starts_with("- "))
        .filter_map(|l| l[2..].split(':').next())
        .collect();
    let duplicates: Vec<String> = prompt
        .split_once("\nWork it might repeat:\n")
        .map(|(_, rest)| rest)
        .unwrap_or_default()
        .lines()
        .take_while(|l| l.starts_with("- "))
        .filter_map(|l| l[2..].split_once(": "))
        .filter(|(_, t)| !title.is_empty() && t.trim().eq_ignore_ascii_case(title))
        .map(|(id, _)| id.to_string())
        .collect();
    let has = |m: &str| lower.contains(&format!("[[triage:{m}]]"));
    let bug = ["bug", "crash", "broken", "fix", "error", "fails"]
        .iter()
        .any(|w| lower.contains(w));
    let (kind, wanted) = if has("out-of-scope") {
        ("out-of-scope", "bug-fix")
    } else if bug {
        ("bug", "bug-fix")
    } else {
        ("feature", "feature")
    };
    let line = if lines.contains(&wanted) {
        wanted
    } else {
        lines.first().copied().unwrap_or(wanted)
    };
    let report = serde_json::json!({
        "kind": kind,
        "size": if has("large") { "XL" } else { "S" },
        "risk": if has("risky") { "HIGH" } else { "LOW" },
        "confidence": if has("unsure") { 0.55 } else { 0.92 },
        "duplicates": duplicates,
        "line": line,
        "priority": 3,
        "rationale": format!(
            "Reads as a {kind}; the mock model sorted it by its words, not its meaning."
        ),
        "reply": if kind == "out-of-scope" {
            serde_json::Value::from("Thanks for raising this. It is outside what this project \
                                     takes on, so we are closing it. (Drafted by the mock model.)")
        } else {
            serde_json::Value::Null
        },
    });
    Reply::Spoke(Draft {
        summary: format!("Triaged as a {kind}."),
        body: report.to_string(),
    })
}

/// The last thing the user *asked for*, which is what a scenario is chosen from.
///
/// Read out of the transcript rather than handed over separately, because after
/// a tool call the most recent turn is a tool call, not a prompt -- and the
/// scenario must stay the one the user asked for across every pass of the loop,
/// or the mock would change its mind halfway through its own rehearsal.
///
/// Accepting a proposal is skipped for exactly that reason. It is recorded as
/// the user speaking (see [`factory_core::APPROVAL`]) because that is the
/// honest shape and it needs no provider to learn a new message type -- but it
/// is Kingdom's phrasing of a click rather than a prompt, and treating it as
/// one would have every approved plan re-roll its scenario from a sentence the
/// user never typed.
/// Words only a fix plan's workspace block says. See
/// `system_prompt::workspace_block`.
const FIXING_MARK: &str = "You are fixing what a review of it found.";

fn latest_prompt(brief: &Brief) -> String {
    brief
        .turns
        .iter()
        .rev()
        .find_map(|t| match t {
            Turn::Message(u)
                if u.speaker == Speaker::User
                    && u.body != factory_core::APPROVAL
                    && !crate::factory::runs::is_carry_on(&u.body) =>
            {
                Some(u.body.clone())
            }
            _ => None,
        })
        .unwrap_or_default()
}

/// True once the model has put a plan to the user in this conversation.
fn proposed_already(brief: &Brief) -> bool {
    proposals_so_far(brief) > 0
}

/// How many plans the model has put to the user so far.
///
/// Also what gives each `propose_plan` call a distinct id. Reusing one id
/// across a revision would leave the second call unable to settle -- the loop
/// looks for a deed *still in flight* under that id, and the first one is long
/// since answered.
fn proposals_so_far(brief: &Brief) -> usize {
    brief
        .turns
        .iter()
        .filter(|t| matches!(t, Turn::Tool(d) if d.tool == "propose_plan"))
        .count()
}

/// A line acknowledging the user's notes, for a revised proposal.
///
/// Empty on a first proposal. The mock cannot actually revise anything, but it
/// can show the shape a real revision takes -- and the user seeing their own
/// words quoted back is the difference between a rehearsal of the feedback loop
/// and a plan that merely reappeared.
fn revision_note(brief: &Brief) -> String {
    if !proposed_already(brief) {
        return String::new();
    }
    match latest_prompt(brief) {
        notes if notes.is_empty() => String::new(),
        notes => format!("Revised, having read: \"{}\".\n\n", notes.trim()),
    }
}

/// True once the user has accepted a proposal in this conversation.
///
/// The mock's stand-in for the real signal the loop uses (`Plan::remit`), which
/// a model is deliberately never handed: what a plan may do is Kingdom's
/// business, not something a provider gets to read. The transcript is what a
/// model actually sees, so this is what a model could actually know.
fn approved(brief: &Brief) -> bool {
    approval_at(brief).is_some()
}

/// Where the user's acceptance sits in the exchange, if they have given one.
fn approval_at(brief: &Brief) -> Option<usize> {
    brief.turns.iter().position(|t| {
        matches!(t, Turn::Message(u)
            if u.speaker == Speaker::User && u.body == factory_core::APPROVAL)
    })
}

/// The result of a tool call made *after* the user accepted the plan.
///
/// Deliberately not [`done_already`], and the difference is the whole reason
/// this exists. The `propose_plan` call is itself a settled deed sitting in the
/// transcript, so "has a tool been used?" is always true once a proposal has
/// been made -- and the mock would skip straight from approval to a closing
/// speech, rehearsing none of the work it had just been given permission to do.
fn done_since_approval(brief: &Brief) -> Option<String> {
    let at = approval_at(brief)?;
    brief.turns.iter().skip(at).rev().find_map(|t| match t {
        Turn::Tool(d) if !d.in_flight() => Some(d.report().to_string()),
        _ => None,
    })
}

/// How many times findings have been handed back in this conversation.
fn reviews_so_far(brief: &Brief) -> usize {
    brief
        .turns
        .iter()
        .filter(|t| matches!(t, Turn::Tool(d) if d.tool == "submit_review"))
        .count()
}

/// The one tool call a prompt spells out, as `[[call:TOOL {"its": "input"}]]`,
/// for a rehearsal that needs a particular call made.
fn named_call(prompt: &str) -> Option<(String, serde_json::Value)> {
    let (_, rest) = prompt.split_once("[[call:")?;
    let (call, _) = rest.rsplit_once("]]")?;
    let (tool, input) = call.split_once(' ')?;
    Some((tool.to_string(), serde_json::from_str(input).ok()?))
}

/// The result of a tool call made since the user last spoke, if there is one.
///
/// What makes a follow-up question start the review loop over -- look, then
/// write -- rather than finding the previous round's `submit_review` and
/// concluding there is nothing left to do.
fn done_since_last_word(brief: &Brief) -> Option<String> {
    let at = brief
        .turns
        .iter()
        .rposition(|t| matches!(t, Turn::Message(u) if u.speaker == Speaker::User))?;
    brief.turns.iter().skip(at).rev().find_map(|t| match t {
        Turn::Tool(d) if !d.in_flight() => Some(d.report().to_string()),
        _ => None,
    })
}

/// Where a rehearsal points the browser: the factory's own page, which is
/// the one thing certain to be serving while the mock model is in use.
const MOCK_BROWSE_URL: &str = "http://127.0.0.1:3000/";

/// A review trying the change in a browser, as its remit asks, before it
/// files findings.
fn browser_test_act(id: String, slow: bool) -> Reply {
    let marker = match slow {
        true => format!(" [[scenario:{SLOW_TEST}]]"),
        false => String::new(),
    };
    Reply::Acts(
        Acts::plain(vec![Act {
            id,
            tool: "browser_test".to_string(),
            input: serde_json::json!({
                "tasks": [{ "task": format!(
                    "Open {MOCK_BROWSE_URL}, take a screenshot, and report PASS if the \
                     page loads. (Sent by the mock model.){marker}"
                ) }]
            }),
        }])
        .saying("I'll try the change in a browser before I read its code."),
    )
}

/// The marker that has a browser test take its time. See [`managed_reply`].
const SLOW_TEST: &str = "slow-test";

/// Whether a browsing subagent has done all it will before it reports. One
/// carried on after a restart opens the page again, as its browser is new --
/// but not in unit tests, which launch no browser.
fn tested_already(brief: &Brief) -> bool {
    let carried_on = brief.turns.iter().any(|t| {
        matches!(t, Turn::Message(u)
            if u.speaker == Speaker::User && crate::factory::runs::is_carry_on(&u.body))
    });
    done_since_last_word(brief).is_some() || (cfg!(test) && carried_on)
}

/// Whether this review has tried the change in a browser since the user
/// last spoke.
fn tried_in_browser(brief: &Brief) -> bool {
    // Unit tests skip the browser: it launches a real Chrome, seconds a time.
    cfg!(test) || latest_report_of(brief, "browser_test").is_some()
}

/// The report of the latest finished call to `tool` since the user last spoke.
fn latest_report_of(brief: &Brief, tool: &str) -> Option<String> {
    let at = brief
        .turns
        .iter()
        .rposition(|t| matches!(t, Turn::Message(u) if u.speaker == Speaker::User))?;
    brief.turns.iter().skip(at).rev().find_map(|t| match t {
        Turn::Tool(d) if !d.in_flight() && d.tool == tool => Some(d.report().to_string()),
        _ => None,
    })
}

/// A browsing subagent: navigate to the first URL in the brief and take a
/// screenshot, then report what came back.
fn browse_reply(brief: &Brief, prompt: &str) -> Reply {
    match tested_already(brief) {
        false => {
            let url = prompt
                .split_whitespace()
                .find(|w| w.starts_with("http://") || w.starts_with("https://"))
                .map(|w| w.trim_end_matches([',', '.', ')', ';']))
                .unwrap_or(MOCK_BROWSE_URL);
            Reply::Acts(
                Acts::plain(vec![
                    Act {
                        id: format!("mock-browse-navigate-{}", brief.turns.len()),
                        tool: "browser_navigate".to_string(),
                        input: serde_json::json!({ "url": url }),
                    },
                    Act {
                        id: format!("mock-browse-screenshot-{}", brief.turns.len()),
                        tool: "browser_take_screenshot".to_string(),
                        input: serde_json::json!({}),
                    },
                ])
                .saying("I'll open the page and look at it."),
            )
        }
        true => {
            let navigated = latest_report_of(brief, "browser_navigate").unwrap_or_default();
            let shot = latest_report_of(brief, "browser_take_screenshot").unwrap_or_default();
            let verdict = if navigated.starts_with("Navigated") {
                "PASS"
            } else {
                "FAIL"
            };
            Reply::Spoke(Draft {
                summary: format!("{verdict}: the page was opened in the browser."),
                body: format!(
                    "{verdict}\n\n- Navigate: {}\n- Screenshot: {}\n\n\
                     (Reported by the mock model.)",
                    navigated.trim(),
                    shot.trim()
                ),
            })
        }
    }
}

/// The result of a tool call already made, if there is one.
fn done_already(brief: &Brief) -> Option<String> {
    brief.turns.iter().rev().find_map(|t| match t {
        Turn::Tool(d) if !d.in_flight() => Some(d.report().to_string()),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::CityBrief;

    fn brief(prompt: &str) -> Brief {
        Brief {
            system_prompt: crate::llm::SystemPrompt {
                city: CityBrief {
                    name: "Testburg".into(),
                    path: "/dev/testburg".into(),
                    stack: "Rust".into(),
                    has_git: true,
                    dirty_files: 2,
                },
                ..Default::default()
            },
            turns: vec![Turn::Message(factory_core::Message::new(
                Speaker::User,
                prompt,
            ))],
            aside: None,
            tools: Vec::new(),
            budget: crate::llm::Budget::FULL,
        }
    }

    fn spoken(answer: Answer) -> Draft {
        match answer.reply {
            Reply::Spoke(d) => d,
            Reply::Acts(a) => panic!("expected words, got {} tool call(s)", a.calls.len()),
        }
    }

    /// Being predictable is the mock's entire reason to exist: a test that
    /// drives the UI must get the same draft every run, and a marker must be
    /// able to demand a specific case rather than hoping the hash lands on it.
    #[tokio::test]
    async fn drafts_are_deterministic_and_markers_pin_the_scenario() {
        let model = MockModel;

        let first = spoken(
            model
                .take_turn(&brief("What is this project?"))
                .await
                .unwrap(),
        );
        let second = spoken(
            model
                .take_turn(&brief("What is this project?"))
                .await
                .unwrap(),
        );
        assert_eq!(first.body, second.body);

        let refused = model
            .take_turn(&brief("anything [[scenario:refuse]]"))
            .await;
        assert!(matches!(refused, Err(ModelError::Refused(_))));

        let failed = model.take_turn(&brief("anything [[scenario:error]]")).await;
        assert!(matches!(failed, Err(ModelError::Transport(_))));
    }

    /// The whole turn loop, offline. This is what the mock is *for* now: the
    /// loop is the hard part of the feature, and without a model that can act
    /// and needs no credential it could only be exercised against a paid
    /// gateway.
    ///
    /// The two passes must be driven by the transcript alone. A mock that
    /// remembered which pass it was on would rehearse something the real loop
    /// never does -- each call to a real model is stateless, and the whole
    /// conversation is rebuilt from the plan every time.
    #[tokio::test]
    async fn the_work_scenario_acts_first_and_speaks_second() {
        let model = MockModel;
        let mut brief = brief("Do some work [[scenario:work]]");

        let Reply::Acts(acts) = model.take_turn(&brief).await.unwrap().reply else {
            panic!("the first pass must ask to act, not speak");
        };
        assert_eq!(acts.calls.len(), 1);
        assert_eq!(acts.calls[0].tool, "think");

        // Exactly what the loop does between passes: record the call, settle it
        // with a result, ask again.
        let mut tool_call = factory_core::ToolCall::started(
            acts.calls[0].id.clone(),
            acts.calls[0].tool.clone(),
            acts.calls[0].input.clone(),
        );
        tool_call.outcome = Some(factory_core::ToolOutcome::done("a conclusion was reached"));
        brief.turns.push(Turn::Tool(tool_call));

        let draft = spoken(model.take_turn(&brief).await.unwrap());
        assert!(
            draft.body.contains("a conclusion was reached"),
            "the second pass must answer *from* the tool's result, not ignore it: {}",
            draft.body
        );
    }

    #[tokio::test]
    async fn a_named_call_is_made_once_each_time_it_is_asked_for() {
        let model = MockModel;
        let asked = r#"Look [[call:bash {"cmd": "[[ -d . ]] && ls"}]]"#;
        let mut brief = brief(asked);

        let Reply::Acts(acts) = model.take_turn(&brief).await.unwrap().reply else {
            panic!("the named call must be made");
        };
        assert_eq!(acts.calls[0].tool, "bash");
        assert_eq!(acts.calls[0].input["cmd"], "[[ -d . ]] && ls");

        let mut call = factory_core::ToolCall::started(
            acts.calls[0].id.clone(),
            "bash",
            acts.calls[0].input.clone(),
        );
        call.outcome = Some(factory_core::ToolOutcome::done("Cargo.toml"));
        brief.turns.push(Turn::Tool(call));
        assert_eq!(
            spoken(model.take_turn(&brief).await.unwrap()).body,
            "Cargo.toml"
        );
    }

    /// A fix plan opens carrying its review's whole conversation -- deeds,
    /// findings and all -- so the mock must read it as the start of a
    /// proposing conversation, not as a review to carry on with. It is told
    /// apart by what it is offered (no `submit_review`) and where it works.
    #[tokio::test]
    async fn a_fix_carrying_its_reviews_history_proposes_rather_than_reviews() {
        use factory_core::{Message, ToolCall, ToolOutcome};

        let mut look = ToolCall::started("mock-review-look-1", "bash", serde_json::json!({}));
        look.outcome = Some(ToolOutcome::done("abc123 Fix login"));
        let mut submitted =
            ToolCall::started("mock-review-1", "submit_review", serde_json::json!({}));
        submitted.outcome = Some(ToolOutcome::done("Findings handed to the user."));

        let mut fixing = brief("Review pull request #42");
        fixing.turns.extend([
            Turn::Tool(look),
            Turn::Tool(submitted),
            Turn::Message(Message::new(
                Speaker::User,
                "Now fix what your review found.",
            )),
        ]);
        fixing.system_prompt.workspace = format!("Pull request #42. {FIXING_MARK}");
        fixing.tools = crate::llm::ToolSpec::all(factory_core::Permissions::Propose);

        let answer = MockModel.take_turn(&fixing).await.unwrap();
        let Reply::Acts(acts) = answer.reply else {
            panic!("expected the draft-and-propose pair");
        };
        let tools: Vec<&str> = acts.calls.iter().map(|a| a.tool.as_str()).collect();
        assert_eq!(tools, ["patch", "propose_plan"]);
    }

    /// The subagent `browser_test` sends is a Browse plan: the mock must drive
    /// the browser there, or the tester does nothing.
    #[tokio::test]
    async fn a_browsing_subagent_drives_the_browser() {
        let mut helper_plan = brief("[test] open http://127.0.0.1:3000 and check it loads");
        helper_plan.tools = crate::llm::ToolSpec::all(factory_core::Permissions::Browse);
        let Reply::Acts(acts) = MockModel.take_turn(&helper_plan).await.unwrap().reply else {
            panic!("a browsing subagent should act");
        };
        assert!(
            acts.calls.iter().any(|a| a.tool == "browser_navigate"),
            "got {:?}",
            acts.calls
                .iter()
                .map(|a| a.tool.as_str())
                .collect::<Vec<_>>()
        );
    }
}
