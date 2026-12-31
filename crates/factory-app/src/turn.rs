//! Taking turns with the model: the loop that turns a request into work.
//!
//! This is the agent loop, and everything it needs to answer for itself. It was
//! carved out of [`crate::api`], which had grown to 4,162 lines by holding two
//! unrelated jobs: the `#[server]` functions that *are* the browser/server wire
//! -- short, each one a request -- and this, which is not a request at all but a
//! conversation that outlives the one that started it.
//!
//! The seam between them is narrow and worth stating, because it is what made
//! the split possible:
//!
//! - [`api`](crate::api) calls **into** here at exactly two points:
//!   `draft_plan` starts [`converse`] for a plan the user opened, and
//!   `tools::spawn_agents` calls [`spawn_subagents`] for the subagents the agent
//!   sends. Both hand over a plan id and get a settled [`Plan`] back.
//! - Here calls **back into** [`api`](crate::api) only for the records:
//!   `lock`, `update`, `snapshot`, `remember`, `next_plan_number`.
//!   Those are the kingdom's shared state, and they stay where the state is.
//!
//! Nothing else crosses. In particular the *stopping* of a turn is shared with
//! `api::stop_plan` through [`crate::turns`] -- the registry of what is running
//! -- rather than by either module reaching into the other.
//!
//! ## Why the loop is here rather than behind the model
//!
//! A provider running its own tools would do so with nothing recording them:
//! the conversation would show a long silence and then an answer, and a crash
//! mid-way would leave no trace of what had already been done to the workspace.
//! Every step this loop takes is published to the conversation as it happens,
//! which is what makes a five-minute turn watchable instead of a spinner.

#![cfg(feature = "ssr")]

use crate::api::{city_root_of, lock, next_plan_number, remember, snapshot, update};
use factory_core::{Plan, PlanId};
use leptos::prelude::ServerFnError;

/// How many times the model may act before it must speak.
///
/// A loop that never ends is the failure mode worth being loud about: an agent
/// retrying a broken command against a paid model spends real money producing
/// nothing, and it does so quietly. Reaching this is recorded as a note, so the
/// user sees the plan stopped rather than finding a plausible answer that was
/// actually a truncation.
pub(crate) const MOST_ROUNDS: usize = 500;

/// How many times one round may ask the model before the turn gives up.
///
/// Three: the first ask and two more. Unrelated to [`MOST_ROUNDS`], which
/// bounds how many times the agent may *act*; this bounds how many times a
/// single round may be *asked for*, and only when the failure is one that
/// asking again could fix.
///
/// Small on purpose. A retry is a bet that the failure was a hiccup, and the
/// bet is paid for in the user's time and quota. Two extra attempts clear the
/// empty reply that killed a real plan three times in ninety seconds; a
/// dozen would turn a genuinely broken conversation into a long silence with a
/// large bill at the end of it.
const MOST_ATTEMPTS: usize = 3;

/// What the model is told when the turn before this one came back empty.
///
/// Sent as [`crate::llm::Brief::aside`] -- on the wire only, never as a `Turn`
/// and never in the transcript. It exists because the user's own retry would
/// otherwise resend the exact request that produced the silence: the note the
/// failure left is deliberately not part of what a model is handed, so without
/// this the second attempt is indistinguishable from the first.
///
/// Written as a fact rather than an instruction. "Your last reply was empty" is
/// something the model can act on; "do not send an empty reply" is a rule it
/// cannot check it is following, and prompts that scold tend to be argued with
/// rather than obeyed -- the mermaid hint in `system_prompt` is Kingdom's
/// standing lesson on that.
const AFTER_SILENCE: &str = "Your previous reply arrived with no content and no tool calls, so \
     the turn could not continue. Nothing you intended to say or do was recorded. Pick up where \
     the conversation above leaves off: if you were mid-investigation, carry on with the next \
     tool call; if you had reached an answer, give it.";

/// Whether a failed attempt is worth making again.
///
/// Split from [`converse`] so the judgement can be tested without a kingdom, a
/// credential or a running turn -- the same reason [`halted`] is split from
/// [`stopped`], and the same reason it matters: this decides whether a plan
/// recovers from a hiccup or dies on it, and that is not something a reader can
/// check by eye from inside a `tokio::select!`.
fn worth_asking_again(error: &crate::llm::ModelError, attempt: usize) -> bool {
    error.is_transient() && attempt < MOST_ATTEMPTS - 1
}

/// Whether the last thing the *agent* did was return an empty reply.
///
/// Not simply the last entry, and that distinction is the whole correctness of
/// this function. The sequence a real plan produces is `Note(EmptyReply)` and
/// then `Message(User, "Keep going")` -- [`receive`] appends the user's words
/// after the note -- so testing `transcript.last()` would answer `false` on
/// exactly the turn this exists to catch, and the whole fix would silently
/// never fire.
///
/// So the walk skips what the user said, because prodding a silent agent does
/// not change what it last did, and stops at the first thing anything *else*
/// put in the log. A deed or a reply means the model has answered since, and
/// the silence is history rather than the current state -- telling it about
/// that now would report old news as current.
///
/// This is what makes the user's own retry differ from the request that failed.
/// Everything else about the two is identical -- the note the failure left is
/// deliberately not a [`factory_core::Turn`] -- so without this, "keep going"
/// resends the exact bytes that came back empty and receives the same silence.
fn follows_silence(plan: &Plan) -> bool {
    use factory_core::{Entry, NoteKind, Speaker};

    plan.transcript.iter().rev().find_map(|entry| match entry {
        // The user prodding an agent that said nothing. Skipped: it is what
        // *caused* this turn, not evidence the silence was answered.
        Entry::Message(m) if m.speaker == Speaker::User => None,
        Entry::Note(n) if n.kind == NoteKind::EmptyReply => Some(true),
        // Anything else -- a deed, a reply, another sort of notice -- means the
        // conversation moved on.
        _ => Some(false),
    }) == Some(true)
}

/// Takes turns with the model until it speaks, proposes, runs out of rope, or
/// fails.
///
/// The loop lives here rather than behind the [`crate::llm::Model`] trait
/// because this is where the plan is. A provider running its own tools would do
/// so with nothing recording them: the conversation would show a long silence
/// and then an answer, and a crash mid-way would leave no trace of what had
/// already been done to the workspace.
///
/// Two callers: [`crate::api::draft_plan`], for a plan the user opened, and
/// [`spawn_subagents`], for each subagent the model sends. They differ only in
/// the `cap` handed in -- a subagent gets fewer rounds. The *permissions* are
/// no longer a parameter: they are read back off the plan each pass, because
/// they can change mid-conversation when the user accepts a proposal. Sharing
/// the loop is the point: a subagent that drafted through a second, simpler
/// path would be a second place for the busy mark, the tool call recording and
/// the push to drift.
///
/// `halt` is the turn's registration, taken by the caller because only it knows
/// when a Stop must start to reach this turn.
pub(crate) async fn converse(
    plan_id: PlanId,
    mut halt: crate::turns::TurnGuard,
    city: crate::llm::CityBrief,
    workspace: factory_core::Workspace,
    city_name: String,
    choice: factory_core::ModelChoice,
    cap: usize,
) -> Result<Plan, ServerFnError> {
    use crate::llm::{Brief, Reply, SystemPrompt, ToolSpec};
    use crate::tools::Sandbox;
    use factory_core::work::SlotKind;
    use factory_core::{NoteKind, ToolCall, ToolOutcome};

    let Prepared {
        kingdom_root,
        model,
        city_root,
        isolation,
    } = match prepare(&plan_id, &workspace, &choice).await {
        Ok(prepared) => prepared,
        Err(settled) => return settled,
    };

    // A browser test this plan was waiting on when the server stopped is
    // finished before the model is asked anything, so it reads the report of
    // the call it made rather than making it again. After `prepare`, because
    // the subagents work in this plan's network.
    if let Some(call) = crate::factory::runs::browser_test_to_carry_on(&plan_id) {
        let ended = carry_on_browser_test(&plan_id, &call, &city, &city_name, &mut halt).await?;
        if let Some(plan) = ended {
            return Ok(plan);
        }
    }

    // Distinguishes this turn's rounds from every other turn's on the same
    // plan. See `batch_id`.
    let turn = uuid::Uuid::new_v4().to_string();

    for round in 0..cap {
        // A halt that landed between the two long awaits below is caught here
        // rather than being held until the next one. Without this, stopping a
        // turn during the brief window where it is neither calling the model
        // nor running a tool would appear to do nothing until the *next* model
        // call had already been paid for.
        if halt.was_halted() {
            return stopped(plan_id, None);
        }

        // The conversation is rebuilt from the plan each pass rather than
        // accumulated in a local. The tool calls recorded below are already in
        // it, and reading them back is what makes this loop's state the plan's
        // state -- so a reader of the transcript sees exactly what the model
        // saw.
        //
        // The *remit* is read back for the same reason, and it is the reason
        // this read now yields more than turns. A plan can gain its hands
        // mid-conversation: the user accepts a proposal, `approve_plan` widens
        // the remit, and the very next pass must offer the tools that grant
        // implies. Resolving the tools once before the loop -- as this used to
        // -- would have left an approved plan holding a counsellor's toolbox.
        let (turns, permissions, approved, after_silence, managed) = {
            let mut kingdom = lock()?;

            // The user spoke while the agent was working. Their words join the
            // log *before* it is read back, so this round's brief carries them.
            //
            // Here rather than anywhere else because this is the one moment in
            // a turn where nothing is half-done: the last deed is settled and
            // the next has not been asked for. Splicing them in mid-deed would
            // hand the model a conversation in which a tool call and its result
            // are separated by something nobody said at the time.
            //
            // Guarded rather than called unconditionally: `update` saves and
            // publishes, and a write per round with nothing in it would push a
            // whole plan over every watch socket for no news.
            if kingdom.plan(&plan_id).is_some_and(|p| !p.queued.is_empty()) {
                update(&mut kingdom, &plan_id, |p| {
                    p.hear_queued();
                });
            }

            let Some(plan) = kingdom.plan(&plan_id) else {
                return Err(ServerFnError::new("That work order disappeared mid-turn."));
            };
            let turns = plan.turns().collect::<Vec<_>>();
            // A factory run's earlier stage attempts are passed on by what
            // they are worth to this one. See `factory::runs::briefed`.
            let turns = match &plan.managed_by {
                Some(item) => crate::factory::runs::briefed(turns, item, model.id()),
                None => turns,
            };
            (
                turns,
                plan.permissions,
                plan.approved_proposal().is_some(),
                follows_silence(plan),
                plan.managed_by.clone().map(|id| (kingdom.root.clone(), id)),
            )
        };

        // Whether the agent has actually done anything yet is no longer asked:
        // a reply with prose and no tool call ends the turn, full stop.
        // A model that narrates instead of acting is answering the user early,
        // and the user can say so.

        // A model that cannot call tools still drafts perfectly good prose, so
        // it gets a prose-only turn rather than an error; one that cannot see is
        // not offered the tool that hands back a picture; and a plan under a
        // narrower remit is not offered the tools it may not run. All three
        // narrowings live in `ToolSpec::for_model`, so the reasoning is in one
        // place and no caller has to remember any of them.
        let mut tools = ToolSpec::for_model(model.as_ref(), permissions);
        // A run the factory manages ends each stage by reporting, and has no
        // one waiting on it to read a proposal, findings or a question: when it
        // is stuck it reports `blocked`, and the item stops on the line. Every
        // other plan never sees `report_stage`.
        // The exception is a review stage: its findings are what QC posts, so
        // it hands them back with `submit_review` and then reports.
        let may_file =
            managed.is_some() && crate::factory::intake::factory_project_for(&plan_id).is_some();
        let may_file_here =
            managed.is_some() && crate::factory::intake::own_project_for(&plan_id).is_some();
        tools.retain(|t| {
            if t.name == crate::tools::file_request::NAME {
                return may_file_here;
            }
            if t.name == crate::tools::file_factory_request::NAME {
                return may_file;
            }
            if managed.is_some() {
                match t.name.as_str() {
                    "propose_plan" | "ask_user_question" => false,
                    "submit_review" => permissions == factory_core::Permissions::Review,
                    _ => true,
                }
            } else {
                t.name != "report_stage"
            }
        });
        let shop = Sandbox::new(workspace.clone())
            .for_plan(plan_id.clone())
            .under(permissions)
            // A sealed plan's workspace has a second name inside its namespace,
            // and the model is told to use it. Without this every tool that
            // takes a path refuses the plan's own files. See
            // `Sandbox::resolve`.
            .walled_off_by(isolation)
            // The fourth narrowing, and the one that could not live in
            // `for_model`: `browser_take_screenshot` is offered to every model
            // -- the user sees the picture either way -- but only a sighted one
            // is handed the base64 with it. See `Sandbox::sighted`.
            .seen_by_a_sighted_model(model.can_see());

        let mut system_prompt = SystemPrompt::assemble(
            &plan_id,
            &city,
            &workspace,
            permissions,
            approved,
            &kingdom_root,
            // The project, not the worktree. A plan with no resolvable city
            // has no shared resources either, so the workspace is a
            // harmless fallback -- `services_block` finds nothing under it
            // and says nothing, which is the truth for such a plan.
            city_root
                .as_deref()
                .unwrap_or_else(|| std::path::Path::new(&workspace.path)),
            // What the model is allowed to see. A sealed plan is told so,
            // because a filesystem that is not the user's reads as a broken
            // machine to a model that was not told.
            isolation,
            // And which folders, so a sealed plan knows where its fence is
            // rather than only that it has one. The plan's own choice, so
            // what it is told matches what it was actually given.
            crate::services::mounts_for_plan(
                city_root.as_deref(),
                std::path::Path::new(&workspace.path),
                snapshot(&plan_id).and_then(|p| p.mounts).as_deref(),
            ),
        );
        // A discussion at QC is told it answers questions and changes nothing,
        // rather than that it is a sub-agent reporting to another model.
        if snapshot(&plan_id).is_some_and(|p| p.is_discussion()) {
            system_prompt.permissions = crate::llm::system_prompt::DISCUSSION.to_string();
        }
        let brief = Brief {
            system_prompt,
            turns,
            // Set only on the first round of a turn that follows a silent one.
            // Later rounds have a reply behind them and nothing to explain.
            aside: (after_silence && round == 0).then(|| AFTER_SILENCE.to_string()),
            tools: tools.clone(),
            // Every turn starts willing to carry the lot. A turn that is refused
            // for size lowers this and asks again; it deliberately does not
            // persist, because the next turn may be shorter than this one and
            // starting it pre-shrunk would shed a picture nobody needed to lose.
            budget: crate::llm::Budget::FULL,
        };

        // Raced against the halt so a Stop lands while the model is still
        // thinking, rather than after a reply nobody wants has been paid for.
        // Dropping the future drops the HTTP request, which is what Phoenix
        // achieves by aborting the task -- the same effect, with no task to
        // abort and with every careful clearing below still on the return path.
        //
        // `biased` so a halt already signalled wins deterministically instead
        // of by coin-flip against a reply that happened to arrive at once.
        //
        // Retried, but only for the failures a retry can actually fix. A reply
        // that came back empty is the absence of an answer rather than an
        // answer, and the same request resampled usually produces one -- yet
        // this loop used to return `settle(Err)` on the first of them, killing
        // a plan mid-investigation over a hiccup. A refusal or a missing
        // credential still fails at once: see `ModelError::is_transient`.
        //
        // A request the gateway would not read is the third case, and it is
        // neither of those. Resending it unchanged is pointless, so it is not
        // transient; but the request is ours, so `brief` is rebuilt with a
        // tighter budget and asked again. That is why `brief` is `mut` here.
        let mut brief = brief;
        let mut attempt = 0;
        let answer = loop {
            let outcome = tokio::select! {
                biased;
                _ = halt.halted() => return stopped(plan_id, None),
                answer = async {
                    // Asking the model: the item's slot is an agent's.
                    if let Some((root, id)) = &managed {
                        crate::factory::engine::shift(root, id, SlotKind::Agent).await;
                    }
                    model.take_turn(&brief).await
                } => answer,
            };

            match outcome {
                Ok(answer) => break answer,
                // Too large, and there is still something left to shed. No
                // backoff: nothing is unwell and there is nothing to wait for --
                // the next request is simply a smaller one, and pausing before
                // sending it would only make a recoverable turn feel broken.
                Err(e) if e.is_shrinkable() => {
                    let Some(tighter) = brief.budget.tighter() else {
                        // Everything sheddable is already shed. Saying so beats
                        // reporting the gateway's bare refusal, which names no
                        // number and suggests no remedy.
                        return settle(plan_id, Err(e));
                    };
                    brief.budget = tighter;

                    let mut kingdom = lock()?;
                    update(&mut kingdom, &plan_id, |p| {
                        p.working_on = Some("Trimming the request and asking again".into());
                    });
                }
                Err(e) if worth_asking_again(&e, attempt) => {
                    attempt += 1;
                    // Told while it is happening rather than afterwards: a turn
                    // that goes quiet for a few seconds should say why, and this
                    // is the same channel `working_on` uses for everything else.
                    {
                        let mut kingdom = lock()?;
                        update(&mut kingdom, &plan_id, |p| {
                            p.working_on =
                                Some(format!("Asking again ({attempt} of {})", MOST_ATTEMPTS - 1));
                        });
                    }
                    // Raced against the halt for the same reason as the call
                    // itself: a Stop during the pause must not wait it out.
                    tokio::select! {
                        biased;
                        _ = halt.halted() => return stopped(plan_id, None),
                        _ = tokio::time::sleep(std::time::Duration::from_millis(
                            500 * (1 << (attempt - 1)),
                        )) => {}
                    }
                }
                // Out of attempts, or never worth one.
                Err(e) => return settle(plan_id, Err(e)),
            }
        };

        // Recorded before the reply is acted on, and in a write of its own.
        // Folding it into the tool-call recording below would tie it to *acts*
        // rather than to rounds: a round with three calls would write the same
        // reading three times, and a round that only speaks would never write
        // it at all.
        //
        // Being its own `update` also means `events::publish` pushes it, so the
        // header's bar climbs while a long tool loop is still running -- which
        // is exactly when the user wants to see it moving.
        //
        // Both numbers or neither: a count with no window is a percentage of
        // nothing. See `factory_core::ContextUsage`.
        //
        // The byte weight rides along rather than being written separately,
        // for the same reason and one more: it is the *other* limit a gateway
        // enforces, and the two are only comparable when they describe the same
        // request. Written here, they always do.
        if let Some(tokens) = answer.tokens {
            let window = model.context_window();
            let bytes = answer.bytes;
            let mut kingdom = lock()?;
            update(&mut kingdom, &plan_id, |p| {
                p.context = Some(factory_core::ContextUsage {
                    tokens,
                    window,
                    bytes,
                });
            });
        }

        // A run on a factory line rolls what it cost up into its work item.
        // Billed input and output where the provider said; otherwise the
        // window's fill stands in for input, as it always has.
        let (tokens_in, tokens_out) = answer
            .usage
            .unwrap_or((answer.tokens.unwrap_or(0) as u64, 0));
        crate::factory::engine::note_usage(&plan_id, model.id(), tokens_in, tokens_out);

        match answer.reply {
            Reply::Spoke(draft) => {
                // Prose with no tool call ends the turn, as it does in Phoenix.
                // Kingdom used to intercept a narration-only first reply and
                // send it back round with an instruction appended; that was a
                // Kingdom invention and it is gone.
                // `settle` still records the reply and parks the plan; its
                // return value is deliberately discarded, because the decision
                // below must be made against a fresher read than it can give.
                settle(plan_id.clone(), Ok(draft))?;

                // ...unless the user got a word in while the agent was
                // working. `settle` has already recorded the reply and parked
                // the plan, so nothing is lost if this is the last pass; but
                // words left queued here would be waited on by nobody, because
                // the turn that was going to hear them is this one.
                //
                // The queue is re-read under the lock rather than taken from
                // `answered`, and the turn deregisters in the same critical
                // section. That pairing is the whole correctness argument, and
                // the snapshot alone was not enough: `settle` releases the lock
                // before returning, so `say` could see a turn still running,
                // queue against it, and have this branch then consult a
                // snapshot taken before those words existed -- stranding them
                // behind a turn already on its way out.
                //
                // `say` reads the registry under this same lock, so after this
                // block it either queued (and we see it) or found no turn (and
                // takes the direct path, starting a fresh one). There is no
                // third case.
                let mut kingdom = lock()?;
                let waiting = kingdom.plan(&plan_id).is_some_and(|p| !p.queued.is_empty());

                // Going round again costs a round, so a drain on the last one
                // would fall through to the out-of-rope branch below and report
                // a turn that actually answered as having run out. The words
                // stay queued instead, exactly as they do when a turn fails
                // with some waiting: the next thing the user says flushes them.
                if !waiting || round + 1 >= cap {
                    halt.stand_down();
                    return kingdom.plan(&plan_id).cloned().ok_or_else(|| {
                        ServerFnError::new("That work order disappeared mid-turn.")
                    });
                }

                update(&mut kingdom, &plan_id, |p| {
                    p.status = factory_core::PlanStatus::Drafting;
                    p.working_on = Some("Hearing what you added".to_string());
                });
                drop(kingdom);
                continue;
            }

            Reply::Acts(acts) => {
                // One id for everything this reply asked for, so the calls can
                // be replayed as the single decision they were rather than as a
                // sequence the model deliberated through. See
                // `factory_core::ToolCall::batch` and `batch_id`.
                let batch = batch_id(&plan_id, &turn, round);
                let mut first = true;

                for act in acts.calls {
                    // Recorded *before* it runs, and published by `update`, so
                    // the conversation shows the command while it is still
                    // going. This is the answer to "what is this agent doing
                    // right now", and it only works because the tool call is
                    // written down first.
                    {
                        let mut kingdom = lock()?;
                        // The thinking rides on the first call of the batch and
                        // nowhere else: one reply produced one piece of
                        // reasoning, however many things it asked for, and
                        // copying it onto each would replay it several times
                        // over as though the model had thought it repeatedly.
                        let reasoning = first.then(|| acts.reasoning.clone()).flatten();
                        let narration = first.then(|| acts.narration.clone()).flatten();
                        first = false;

                        update(&mut kingdom, &plan_id, |p| {
                            p.working_on =
                                Some(factory_core::describe_action(&act.tool, &act.input));
                            p.begin_tool_call(
                                ToolCall::started(
                                    act.id.clone(),
                                    act.tool.clone(),
                                    act.input.clone(),
                                )
                                .in_reply(batch.clone(), reasoning.clone(), narration.clone())
                                .by(model.id())
                                // Asked of the tool itself, from the same
                                // arguments the deed is being recorded with, so
                                // what the conversation tells the user it is waiting
                                // for and what the tool actually waits for
                                // cannot disagree. Read here rather than when
                                // the line is drawn, because a budget that
                                // arrives with the result would appear only
                                // once it no longer mattered.
                                .waiting(crate::tools::waits_for(&act.tool, &act.input, &shop)),
                            );
                        });
                    }

                    // Read off the arguments *before* they are handed to the
                    // tool, and from the same value the deed was recorded with
                    // a moment ago -- so what the transcript shows and what the
                    // conversation offers cannot disagree.
                    //
                    // Reads the draft the call names, which is why it takes the
                    // sandbox: the plan's body lives in a file now, not in the
                    // arguments. See `tools::propose_plan`.
                    let put = (act.tool == "propose_plan")
                        .then(|| crate::tools::propose_plan::proposed(&act.input, &shop))
                        .flatten();
                    // The same, for a review's findings. Read here for the
                    // same reason and from the same arguments.
                    let found = (act.tool == "submit_review")
                        .then(|| crate::tools::submit_review::submitted(&act.input, &shop))
                        .flatten();

                    // The lock is deliberately not held across this. A tool can
                    // take minutes -- and `ask_user_question` waits on a person
                    // -- so a held lock would freeze every other plan and every
                    // conversation in the kingdom behind it.
                    //
                    // Bound to this tool call, so a tool that has to reach back
                    // out to the user has something the browser can name when
                    // it answers.
                    // Raced against the halt for the same reason as the model
                    // call, and with one deliberate consequence: a stopped
                    // `bash` keeps its process. Phoenix documents the same
                    // choice, and here the `JOBS` registry means the handle
                    // survives, so a later turn can still peek at it or kill
                    // it. Killing on stop is a separate decision about what a
                    // halt means -- see the task's out-of-scope note.
                    // Bound before the race rather than inside it: a temporary
                    // built in a `select!` arm is dropped at the end of the
                    // statement, and `invoke` borrows it for the length of the
                    // call.
                    let bench = shop.for_tool_call(&act.id);
                    let outcome = tokio::select! {
                        biased;
                        _ = halt.halted() => return stopped(plan_id, Some(&act.id)),
                        outcome = async {
                            // Waiting on a tool, not the model: a general slot.
                            if let Some((root, id)) = &managed {
                                crate::factory::engine::shift(root, id, SlotKind::General).await;
                            }
                            crate::tools::invoke(&act.tool, act.input, &bench).await
                        } => outcome,
                    };

                    let mut kingdom = lock()?;
                    let mut proposed = None;
                    let mut reported = None;
                    update(&mut kingdom, &plan_id, |p| {
                        if !p.settle_tool_call(&act.id, outcome.clone()) {
                            // Cannot happen -- the tool call was recorded a
                            // moment ago under the same id -- but a silently
                            // dropped result would leave the model waiting
                            // forever for a call the transcript says it never
                            // made.
                            p.note(
                                NoteKind::Failed,
                                format!(
                                    "A result arrived for a call ({}) that is not in this \
                                     plan's log. This is a bug in Kingdom.",
                                    act.id
                                ),
                            );
                        }

                        // A plan put to the user ends the turn.
                        //
                        // The outcome is checked as well as the arguments: a
                        // refused call -- bad arguments, or the wrong remit --
                        // is one the model should be told about and allowed to
                        // correct on the next round, not one that parks the
                        // plan in front of the user with nothing to read.
                        let accepted = matches!(&outcome, ToolOutcome::Done { output, .. }
                            if output == crate::tools::propose_plan::PROPOSED);
                        if let (Some((title, body)), true) = (put.clone(), accepted) {
                            p.propose(title, body);
                            p.working_on = None;
                            p.status = factory_core::PlanStatus::AwaitingReview;
                            proposed = Some(p.clone());
                        }

                        // Findings handed back end the turn exactly as a
                        // proposal does, and park the plan the same way: the
                        // next move is the user's, and it is a reading.
                        let handed_back = matches!(&outcome, ToolOutcome::Done { output, .. }
                            if output == crate::tools::submit_review::SUBMITTED);
                        if let (Some(f), true) = (found.clone(), handed_back) {
                            p.submit_review(f.title, f.body, f.recommendation, f.comments);
                            // A factory review goes on to report its stage;
                            // the findings wait for QC.
                            if p.managed_by.is_none() {
                                p.working_on = None;
                                p.status = factory_core::PlanStatus::AwaitingReview;
                                proposed = Some(p.clone());
                            }
                        }

                        // A factory stage reported ends the turn too. The
                        // report itself was kept by the tool, against the item;
                        // the engine reads it once this returns.
                        let stage_reported = matches!(&outcome, ToolOutcome::Done { output, .. }
                            if output == crate::tools::report_stage::REPORTED);
                        // So does a wait for a fix it filed.
                        let waiting =
                            crate::tools::file_factory_request::ended_the_turn(&act.tool, &outcome);
                        if stage_reported || waiting {
                            p.working_on = None;
                            p.status = factory_core::PlanStatus::AwaitingReview;
                            reported = Some(p.clone());
                        }
                    });

                    // Unlike a proposal, words queued meanwhile do not keep the
                    // turn going: they are heard at the start of the next
                    // stage, which is briefed with them.
                    if let Some(plan) = reported {
                        halt.stand_down();
                        return Ok(plan);
                    }

                    // Nothing is parked and no request stays open: the plan is
                    // on disk with its proposal, and the conversation has been told.
                    // A server restart mid-review therefore loses nothing --
                    // see the module docs on `tools::propose_plan` for why that
                    // is worth more than resuming in place would have been.
                    if let Some(plan) = proposed {
                        // Unless the user was already speaking. A proposal
                        // parks the turn *for review*, and words queued during
                        // it are that review arriving early -- the same path
                        // `say` + `draft_plan` take for notes sent back on a
                        // proposal, without the round trip.
                        //
                        // Safe to read off `plan` here, unlike the prose path
                        // above: `proposed` was cloned inside the `update`
                        // that ran under the lock this scope still holds, so
                        // no `say` can have run since. `stand_down` happens
                        // under that same lock for the reason given there.
                        //
                        // The round check matches the prose path: draining
                        // costs a round, and spending the last one would report
                        // a plan that did propose as having run out of rope.
                        if plan.queued.is_empty() || round + 1 >= cap {
                            halt.stand_down();
                            return Ok(plan);
                        }
                        update(&mut kingdom, &plan_id, |p| {
                            p.status = factory_core::PlanStatus::Drafting;
                            p.working_on = Some("Hearing what you added".to_string());
                        });
                        break;
                    }
                }

                // Back round to ask again, now with the results in the log.
            }
        }
    }

    // Out of rope. Recorded as a note rather than a reply: nothing was said,
    // and dressing a truncation as counsel would hand the user an answer that
    // is really an unfinished job.
    let mut kingdom = lock()?;
    let updated = update(&mut kingdom, &plan_id, |p| {
        p.working_on = None;
        p.status = factory_core::PlanStatus::Failed;
        p.summary = format!("Stopped after {cap} rounds without an answer.");
        p.note(
            NoteKind::Failed,
            format!(
                "The agent acted {cap} times in {city_name} without reaching an \
                 answer, and was stopped. Its work so far is still in the workspace; \
                 say something to send it round again."
            ),
        );
    });

    updated.ok_or_else(|| ServerFnError::new("That work order disappeared mid-turn."))
}

/// What a turn needs before its first round, settled once.
struct Prepared {
    kingdom_root: std::path::PathBuf,
    model: Box<dyn crate::llm::Model>,
    city_root: Option<std::path::PathBuf>,
    isolation: factory_core::Isolation,
}

/// Readies a turn: opens the model and raises what the plan is promised -- its
/// namespaces and its project's shared services -- before any round runs.
///
/// `Err` carries the plan already settled as failed, for [`converse`] to hand
/// straight back: anything that goes wrong here is a settled answer (no
/// credential, no `slirp4netns`, no Docker), never a reason to start a round.
async fn prepare(
    plan_id: &PlanId,
    workspace: &factory_core::Workspace,
    choice: &factory_core::ModelChoice,
) -> Result<Prepared, Result<Plan, ServerFnError>> {
    // Read once, outside the loop: the kingdom's root cannot move while a turn
    // runs, and it bounds the guidance walk in every round's prompt. See
    // `SystemPrompt::assemble`.
    let kingdom_root = {
        let kingdom = lock().map_err(Err)?;
        std::path::PathBuf::from(&kingdom.root)
    };

    let model = match crate::llm::open(choice).await {
        Ok(model) => model,
        // A missing credential surfaces as a failed plan the user can see and
        // retry, rather than an error attached to nothing.
        Err(e) => return Err(settle(plan_id.clone(), Err(e))),
    };

    // The *project's* root, read once into a binding because three things
    // below need it and they must agree: the namespaces are built from it, the
    // services are required for the city, and the prompt is told where they
    // are. A `CityBrief`'s own path is the plan's worktree, so it cannot answer
    // this.
    //
    // Read **before** the namespaces are raised, because a sealed plan's mount
    // set is built from it: a worktree's `.git` lives in the city, not in the
    // workspace, and a sealed plan without it has no working `git` at all.
    let city_root = city_root_of(plan_id);

    // How far this plan is walled off, read once for the same reason as
    // `city_root` and with a stronger guarantee behind it: `Plan::isolation` is
    // settled when the plan opens and never changes during a turn -- the
    // processes it started are already in those namespaces, and moving them is
    // not a thing a namespace lets you do. (The factory may raise it *between*
    // turns, after stopping everything the run started; see
    // `factory::runs::raise_isolation`.) Three things below must agree about it: the
    // namespaces raised for the plan, the sandbox every tool is handed, and the
    // prompt that tells the model what it can see. They used to read it
    // separately, which is how the sandbox came to be the one that did not.
    let isolation = snapshot(plan_id).map(|p| p.isolation).unwrap_or_default();

    // The namespaces this plan was opened with, if any. Raised here -- once per
    // turn, before the first round -- rather than inside each tool, because all
    // of them must land in the *same* namespace and a per-call check would be
    // three chances to forget.
    //
    // **Not for a subagent.** It inherits its parent's isolation (see
    // `Plan::spawned`), but raising a *second* namespace for it would put its
    // browser on a different network from the server its parent just started --
    // so `localhost:3000` would mean two different things to a parent and the
    // subagent it sent to check the page. It borrows its parent's instead; see
    // `namespaces::owner_of`. The parent is blocked inside the `spawn_agents`
    // call for as long as the subagent runs, so that namespace cannot go away
    // underneath it.
    //
    // A failure here is fatal to the turn on purpose. The alternative is
    // running the agent on the shared network, or on the user's own
    // filesystem, after he asked for isolation -- the one outcome this feature
    // must never produce silently: he would find out when it took the port he
    // was using, or deleted something he needed.
    if isolation.is_isolated()
        && crate::windows::project(std::path::Path::new(&workspace.path)).is_some()
    {
        return Err(settle(
            plan_id.clone(),
            Err(crate::llm::ModelError::Refused(
                factory_core::Isolation::WINDOWS_WHY.into(),
            )),
        ));
    }
    let is_subagent = snapshot(plan_id).map(|p| p.is_subagent()).unwrap_or(false);
    if isolation.is_isolated() && !is_subagent {
        let request = crate::namespaces::Request {
            isolation,
            workspace: std::path::PathBuf::from(&workspace.path),
            city_root: city_root.clone(),
            // The folders this plan was opened with, when the user chose
            // them; otherwise the ones his manifests declare. Empty for a plan
            // that is not sealed, which never looks at them.
            allowed: crate::services::mounts_for_plan(
                city_root.as_deref(),
                std::path::Path::new(&workspace.path),
                snapshot(plan_id).and_then(|p| p.mounts).as_deref(),
            ),
        };
        if let Err(e) = crate::namespaces::ensure(plan_id, &request).await {
            // `Refused` rather than `Transport`: a missing slirp4netns or a
            // kernel that forbids namespaces is a settled answer, and
            // `is_transient` must not send the turn round again to be told the
            // same thing. The message names the package to install.
            return Err(settle(
                plan_id.clone(),
                Err(crate::llm::ModelError::Refused(e.to_string())),
            ));
        }
        crate::namespaces::net::watch(plan_id);
    }

    // The shared services this city declares. **Not raised here** -- a well is
    // raised when a kingdom or a plan opens, which is the only place that knows
    // the whole live population. This waits for any such pass already in flight
    // and then checks, so a turn beginning a second after boot does not refuse
    // over a database that was seconds from being up.
    //
    // A failure is still fatal to the turn, on the reasoning that has not
    // changed: a plan whose project declares a database, running with no
    // database and no word said, fails later in a way that reads as a bug in
    // its own code.
    //
    // A city with no manifest costs nothing here -- `require` reads one absent
    // file and returns before waiting on anything.
    if let Some(city_root) = &city_root {
        if let Err(e) = crate::services::require(plan_id, city_root).await {
            // `Refused` for the same reason as above: a missing Docker daemon
            // is a settled answer, and retrying the turn would only be told it
            // again.
            return Err(settle(
                plan_id.clone(),
                Err(crate::llm::ModelError::Refused(e.to_string())),
            ));
        }
    }

    Ok(Prepared {
        kingdom_root,
        model,
        city_root,
        isolation,
    })
}

/// Sends a set of subagents and waits for them all to report.
///
/// Called by the `spawn_agents` tool, which is itself running inside its
/// parent's [`converse`] loop -- so this is the turn loop calling itself, one
/// level down, with narrower permissions. That shape is why `converse` is
/// `pub(crate)` rather than private.
///
/// Each subagent is a real plan: recorded, watched and pushed like any other,
/// which is what lets the user open one and read it while it works -- and,
/// since it holds the browser tools, watch its browser view. They run
/// concurrently, which is only safe because a subagent is born under
/// [`factory_core::Permissions::Browse`] and so cannot write -- see
/// [`Plan::spawned`], which is where that is now settled, and
/// `tools::spawn_agents`.
///
/// Returns the subagents as they ended, for [`report`] or
/// `tools::browser_test::settle` to put to the model, or `Err` with a reason to
/// report to it when no subagent could be sent at all.
pub(crate) async fn spawn_subagents(
    parent_id: &PlanId,
    tool_call: &str,
    tasks: Vec<crate::tools::spawn_agents::SubagentTask>,
    patience: std::time::Duration,
) -> Result<Vec<Plan>, String> {
    // Everything the subagents need is read once, under one lock: the parent
    // they are cut from, and the city they work in. Holding it across the model
    // calls below would freeze every other plan in the kingdom.
    let (subagents, city_brief, city_name) = {
        let mut kingdom = lock().map_err(|e| e.to_string())?;

        let Some(parent) = kingdom.plan(parent_id).cloned() else {
            return Err(
                "The work order that started these helper agents is no longer in the records."
                    .to_string(),
            );
        };
        let Some(city) = kingdom.city(&parent.city).cloned() else {
            return Err("That plan's city is gone.".to_string());
        };

        // A subagent is briefed on the *workspace*, exactly as its parent is:
        // it is sent to look at the work in progress, not at a pristine copy.
        let city_brief = crate::llm::CityBrief::from_city(&city, &parent.workspace);
        // The city as a path, for publishing. Taken from the city already in
        // hand rather than looked up: the kingdom lock is held here and is not
        // reentrant, so `city_root_of` from inside this block would deadlock the
        // whole server. See `events::publish_within`.
        let city_root = city.checkout(&kingdom.root);

        let mut subagents = Vec::new();
        for helper_plan in tasks {
            let id = PlanId::new(format!("plan-{}", next_plan_number()));
            let mut subagent =
                Plan::spawned(id.clone(), &parent, tool_call, helper_plan.task.clone());
            // A second opinion, when the parent asked for one. Applied here
            // rather than inside `Plan::spawned` because the choice arrives
            // with the subagent, not with the parent -- see `Plan::on_model`.
            if let Some(choice) = helper_plan.choice.clone() {
                subagent = subagent.on_model(choice);
            }
            let root = std::path::PathBuf::from(&kingdom.root);
            remember(&root, &mut subagent);
            // Pushed as well as recorded, so the parent's conversation can draw
            // the subagent the instant it exists rather than when it first
            // speaks.
            crate::events::publish_within(&subagent, Some(&city_root));
            kingdom.plans.push(subagent);
            subagents.push((id, helper_plan.max_turns));
        }

        (subagents, city_brief, city.name)
    };

    run_subagents(&subagents, &city_brief, &city_name, patience).await;

    // Read from the record rather than from what each turn returned: a subagent
    // that timed out may still have said something, and its record is where that
    // would be.
    Ok(subagents
        .iter()
        .filter_map(|(id, _)| snapshot(id))
        .collect())
}

/// Runs subagents already in the records, each for at most the rounds beside
/// it, and waits up to `patience` for them all to finish.
///
/// Boxed because [`converse`] reaches this, and this runs `converse`: the
/// compiler cannot name a future that holds itself.
fn run_subagents<'a>(
    subagents: &'a [(PlanId, usize)],
    city_brief: &'a crate::llm::CityBrief,
    city_name: &'a str,
    patience: std::time::Duration,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
    Box::pin(async move {
        // All at once. The permissions are what make this safe: they share one
        // worktree and none of them can write to it. That is settled on the
        // subagent itself, by `Plan::spawned`, and read back by the loop -- so the
        // invariant travels with the plan rather than with this call site.
        let running: Vec<_> = subagents
            .iter()
            .map(|(id, cap)| {
                let id = id.clone();
                let city_brief = city_brief.clone();
                let city_name = city_name.to_string();
                // Per subagent rather than one figure for the batch, so a cheap
                // lookup can be capped short without shortening the survey running
                // beside it.
                let cap = *cap;
                // Read back rather than carried down, so a subagent is drafted by
                // what its own record says -- the same rule `draft_plan` follows.
                let found = snapshot(&id).map(|p| (p.workspace.clone(), p.choice()));
                // Registered before the task starts, so a halt always finds it.
                let halt = crate::turns::begin(&id);
                tokio::spawn(async move {
                    let Some((workspace, choice)) = found else {
                        return Err(ServerFnError::new(
                            "That helper agent disappeared before it began.",
                        ));
                    };
                    converse(id, halt, city_brief, workspace, city_name, choice, cap).await
                })
            })
            .collect();

        // One deadline across the whole call rather than one per subagent: they run
        // concurrently, so the bound that matters is how long the *parent* waits.
        // One that misses it does not cost the others what they found.
        let deadline = tokio::time::Instant::now() + patience;
        for handle in running {
            let _ = tokio::time::timeout_at(deadline, handle).await;
        }

        // Every subagent's browser is closed here. `api::finish_plan` is where a
        // plan's Chrome is normally dismissed -- and a subagent is never finished,
        // by design (`Plan::is_subagent` guards it), because merging one would land
        // its parent's half-done work. So without this each browsing subagent
        // leaves nine processes and most of a gigabyte held by a plan that can
        // never reach the path that would free them: exactly the orphaned resource
        // this product exists to prevent.
        //
        // After the deadline rather than before, so a subagent that timed out is
        // still shut down; `dismiss` is deliberately quiet and infallible, and
        // closing a session that was never opened costs nothing.
        for (id, _) in subagents {
            crate::tools::browser::dismiss(id).await;
        }
    })
}

/// Whether the server's end stopped this subagent before it had finished: part
/// way through, or before its first round. Only for a subagent with no turn
/// running, as every one is when the server has just started.
fn left_unfinished(subagent: &Plan) -> bool {
    use factory_core::PlanStatus;
    match subagent.status {
        PlanStatus::Drafting => true,
        PlanStatus::Failed => subagent.summary == crate::store::INTERRUPTED,
        _ => false,
    }
}

/// How many of a browser test's rounds `subagent` has not used yet. At least
/// one, so it can always give its report.
fn rounds_left(subagent: &Plan) -> usize {
    let mut replies = std::collections::HashSet::new();
    let mut alone = 0;
    for entry in &subagent.transcript {
        if let factory_core::Entry::Tool(call) = entry {
            match &call.batch {
                Some(batch) => {
                    replies.insert(batch);
                }
                None => alone += 1,
            }
        }
    }
    crate::tools::browser_test::BROWSER_TEST_ROUNDS
        .saturating_sub(replies.len() + alone)
        .max(1)
}

/// Finishes a `browser_test` that the server's end cut off, and settles the
/// call with the report it would have had.
///
/// The subagents and everything they did are in the records; only their turns
/// and their browsers are gone. Those that had finished are not run again.
///
/// `Some` when the user stopped the plan meanwhile, which ends its turn.
async fn carry_on_browser_test(
    parent: &PlanId,
    call: &factory_core::ToolCall,
    city: &crate::llm::CityBrief,
    city_name: &str,
    halt: &mut crate::turns::TurnGuard,
) -> Result<Option<Plan>, ServerFnError> {
    use factory_core::{PlanStatus, Speaker};

    let (all, unfinished, managed) = {
        let mut kingdom = lock()?;
        let subagents: Vec<Plan> = kingdom.subagents_of(parent, &call.id).cloned().collect();
        let managed = kingdom
            .plan(parent)
            .and_then(|p| p.managed_by.clone())
            .map(|item| (kingdom.root.clone(), item));
        update(&mut kingdom, parent, |p| {
            p.reopen_tool_call(&call.id);
            p.working_on = Some(factory_core::describe_action(&call.tool, &call.input));
        });
        let mut unfinished = Vec::new();
        for subagent in subagents.iter().filter(|s| left_unfinished(s)) {
            update(&mut kingdom, &subagent.id, |p| {
                // One that never began has only its task, and needs no more.
                if p.status == PlanStatus::Failed {
                    p.say(Speaker::User, crate::factory::runs::carry_on_test_prompt());
                }
                p.status = PlanStatus::Drafting;
                p.working_on = Some("Carrying on after a restart".to_string());
            });
            unfinished.push((subagent.id.clone(), rounds_left(subagent)));
        }
        let all: Vec<PlanId> = subagents.into_iter().map(|s| s.id).collect();
        (all, unfinished, managed)
    };

    let stopped_by_user = tokio::select! {
        biased;
        _ = halt.halted() => true,
        _ = async {
            if let Some((root, item)) = &managed {
                let slot = factory_core::work::SlotKind::General;
                crate::factory::engine::shift(root, item, slot).await;
            }
            let patience = crate::tools::browser_test::PATIENCE;
            run_subagents(&unfinished, city, city_name, patience).await
        } => false,
    };
    if stopped_by_user {
        for (id, _) in &unfinished {
            if !crate::turns::halt(id) {
                // Not started yet, or just finished.
                let mut kingdom = lock()?;
                update(&mut kingdom, id, |p| {
                    if p.status == PlanStatus::Drafting {
                        halted(p, None);
                    }
                });
            }
            crate::tools::browser::dismiss(id).await;
        }
        return stopped(parent.clone(), Some(&call.id)).map(Some);
    }

    let found: Vec<Plan> = all.iter().filter_map(snapshot).collect();
    let outcome = crate::tools::browser_test::settle(&found);
    let mut kingdom = lock()?;
    update(&mut kingdom, parent, |p| {
        p.settle_tool_call(&call.id, outcome);
    });
    Ok(None)
}

/// Renders what the subagents found, for the model that sent them.
///
/// Each block names the subagent's plan id, which is what lets the parent refer
/// to one in its own reply -- and what lets the user find the same conversation
/// the parent read.
///
/// `restarted` when the server's end cut the call off, so that a subagent it
/// caught unfinished is not said to have run out of rounds.
pub(crate) fn report(subagents: &[Plan], restarted: bool) -> String {
    report_with(subagents, restarted, |_| None)
}

/// [`report`], for the subagents of a `browser_test`. One left without a
/// browser is marked so, and one that never had one gives no verdict.
pub(crate) fn report_tests(testers: &[Plan], restarted: bool) -> String {
    report_with(testers, restarted, Plan::left_without_browser)
}

fn report_with(
    subagents: &[Plan],
    restarted: bool,
    no_browser: impl Fn(&Plan) -> Option<factory_core::NoBrowser>,
) -> String {
    use factory_core::Speaker;

    let mut out = String::new();
    for (i, subagent) in subagents.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&format!(
            "--- helper agent {} ({}) ---\nTask: {}\n\n",
            i + 1,
            subagent.id,
            subagent.prompt
        ));

        if let Some(none) = no_browser(subagent) {
            out.push_str(&format!("{none}\n"));
            if !none.had_one {
                continue;
            }
            out.push('\n');
        }

        // The last thing the *model* said is the subagent's answer. Read with a
        // fold rather than `next_back` because `messages()` yields a plain
        // forward iterator; taking the last match is the whole intent.
        let answer = subagent
            .messages()
            .filter(|u| u.speaker == Speaker::Assistant)
            .last();
        match answer {
            Some(said) => out.push_str(&said.body),
            None => out.push_str(&unfinished(
                subagent,
                restarted && left_unfinished(subagent),
            )),
        }
        out.push('\n');
    }
    out
}

/// What to hand back for a subagent that stopped without a final answer.
///
/// A subagent cut off by its round cap or the deadline has still usually done
/// something worth knowing -- said what it saw as it went, taken screenshots.
/// Throwing that away and saying only "did not report back" left the parent
/// with nothing, so its last remarks and its files are passed on instead.
fn unfinished(plan: &Plan, restarted: bool) -> String {
    // A restart can come at any point, so more of what it had checked is worth
    // passing on than when it had all its rounds.
    let (why, last_remarks) = if restarted {
        ("the factory restarted", 20)
    } else {
        ("it ran out of rounds or time", 5)
    };
    let mut out = format!(
        "This helper agent stopped before giving a final report ({why}). \
         What it had done so far:"
    );
    let calls: Vec<&factory_core::ToolCall> = plan
        .transcript
        .iter()
        .filter_map(|e| match e {
            factory_core::Entry::Tool(t) => Some(t),
            _ => None,
        })
        .collect();
    if calls.is_empty() {
        out.push_str("\nNothing; carry on without it, or ask something narrower.");
        return out;
    }
    out.push_str(&format!("\n{} tool calls.", calls.len()));
    let remarks: Vec<&str> = calls
        .iter()
        .filter_map(|t| t.narration.as_deref())
        .collect();
    if !remarks.is_empty() {
        out.push_str("\nIts last remarks:");
        for r in &remarks[remarks.len().saturating_sub(last_remarks)..] {
            out.push_str(&format!("\n- {}", r.trim()));
        }
    }
    let files: Vec<&str> = calls
        .iter()
        .flat_map(|t| t.artifacts().iter().map(|a| a.path.as_str()))
        .collect();
    if !files.is_empty() {
        out.push_str("\nFiles it left (relative to the workspace):");
        for f in files {
            out.push_str(&format!("\n- {f}"));
        }
    }
    out
}

/// Plain-language "what is happening right now", for the rail and the map.
///
/// The tool's name alone is close to useless to the user -- "bash" tells him
/// nothing that "an agent is working" did not. The argument is the information,
/// so it is what gets shown.
/// Records a drafting outcome on the plan and marks it no longer busy.
///
/// The clearing must happen on the failure path too: a plan left marked busy
/// could never be retried, because `draft_plan` would keep short-circuiting.
fn settle(
    plan_id: PlanId,
    outcome: Result<crate::llm::Draft, crate::llm::ModelError>,
) -> Result<Plan, ServerFnError> {
    use factory_core::{NoteKind, PlanStatus, Speaker};

    let mut kingdom = lock()?;

    let updated = update(&mut kingdom, &plan_id, |plan| {
        plan.working_on = None;
        // Closed while this turn was in flight (a discussion whose work order
        // left QC): it stays closed, and a late reply is dropped.
        if plan.status.is_settled() {
            return;
        }
        match &outcome {
            Ok(draft) => {
                // The title is deliberately *not* touched here. It was written
                // once from the request and is rewritten only when the agent
                // proposes -- see `Plan::propose`. Setting it from whatever
                // heading the model happened to lead this reply with made the
                // rail label change under the user on every turn.
                plan.summary = draft.summary.clone();
                plan.status = PlanStatus::AwaitingReview;
                plan.say(Speaker::Assistant, draft.body.clone());
                // The model has spoken, so any proposal the user had not
                // accepted is no longer the question on the table. Without
                // this, a plan that proposed, was asked something, and answered
                // in prose would still be offering to start work the
                // conversation has moved past. An accepted proposal is left
                // alone -- it is not a question, it is the job in hand.
                plan.set_aside_proposal();
            }
            Err(e) => {
                // A failure is Kingdom reporting, not the model speaking -- so
                // the next turn must not replay it as prior counsel.
                let message = e.to_string();
                plan.status = PlanStatus::Failed;
                plan.summary = message.clone();
                // An empty reply is noted as *itself*, so the next turn can
                // find it and tell the model what happened. Every other failure
                // stays a plain `Failed`: a refusal or a missing credential is
                // not something to explain to a model, it is something for the
                // user to fix. See `AFTER_SILENCE` and `converse`.
                let kind = match &e {
                    crate::llm::ModelError::Empty(_) => NoteKind::EmptyReply,
                    _ => NoteKind::Failed,
                };
                plan.note(kind, message);
            }
        }
    });

    updated.ok_or_else(|| ServerFnError::new("That work order disappeared mid-turn."))
}

/// Records that the user called a halt, and marks the plan no longer busy.
///
/// The sibling of [`settle`], and it differs in exactly one judgement: the plan
/// is left `AwaitingReview`, not `Failed`. Nothing failed. The user chose this,
/// and painting a deliberate act in the colour of a breakage misreports who did
/// what -- besides putting the plan into the status the conversation offers a
/// retry against, which is not what he asked for.
///
/// `in_flight` names the deed the halt interrupted, when it interrupted one. It
/// is settled as [`ToolOutcome::Refused`] -- the same variant `store::reconcile`
/// uses for a call the server died during, for the same reason: a call left
/// unsettled is replayed to the model on every later turn as though it were
/// still running, and the model waits forever for a result nobody will send.
fn stopped(plan_id: PlanId, in_flight: Option<&str>) -> Result<Plan, ServerFnError> {
    // A question parked in front of the user belongs to a turn that has now
    // stopped. Clearing it keeps `PENDING` from holding a oneshot that nothing
    // will ever answer, and stops a stale question in an open tab from
    // resolving a call that is already settled below.
    if let Some(id) = in_flight {
        crate::tools::ask_user_question::abandon(&plan_id, id);
    }

    let mut kingdom = lock()?;

    let updated = update(&mut kingdom, &plan_id, |plan| halted(plan, in_flight));

    updated.ok_or_else(|| ServerFnError::new("That work order disappeared mid-turn."))
}

/// What a halt leaves on the plan. Split from [`stopped`] so the judgement can
/// be tested without a kingdom or a running turn.
fn halted(plan: &mut Plan, in_flight: Option<&str>) {
    use factory_core::{NoteKind, PlanStatus, ToolOutcome};

    plan.working_on = None;
    // A plan closed under its turn stays closed: the halt is what closing it
    // asked for, not a reason to reopen it.
    if !plan.status.is_settled() {
        plan.status = PlanStatus::AwaitingReview;
    }

    if let Some(id) = in_flight {
        plan.settle_tool_call(id, ToolOutcome::interrupted("You stopped it"));
    }

    // A note rather than a reply: the agent did not say this, the factory did.
    // Recording it as counsel would replay it to the model next turn as
    // something it had told the user itself.
    plan.note(
        NoteKind::Stopped,
        "You stopped it. The agent stopped where it stood; anything it had already \
         done is still in its workspace. Say something to set it going again.",
    );
}

/// The id shared by every call in one reply.
///
/// Scoped to the *turn* as well as the round, and that is the whole point of it
/// being a function. `round` restarts at zero each time the user sets a plan
/// going again, so an id built from the round alone repeats within one plan --
/// and [`crate::llm`]'s replay groups *consecutive* calls that share one.
///
/// [`factory_core::Plan::turns`] filters notes out, so a turn that ended on a
/// note rather than a message leaves its last call directly adjacent to the
/// next turn's first. The `Failed` note left behind when the server stops
/// mid-turn is exactly that shape, and it is common: the user says "keep
/// going", the new turn opens at round 0, and it collides with whatever the
/// dead turn ended on. Two separate decisions then replay as one assistant
/// message -- and the second's thinking is dropped, because only the first call
/// of a batch carries any.
fn batch_id(plan: &PlanId, turn: &str, round: usize) -> String {
    format!("{}-{turn}-{round}", plan.as_str())
}
#[cfg(all(test, feature = "ssr"))]
mod tests {
    use super::*;
    // The two fixtures are shared with `api`'s own tests, which still need them
    // for the paths that stayed there. Imported rather than copied: a second
    // `a_plan()` drifting from the first is how two suites end up disagreeing
    // about what an opened plan looks like.
    use crate::api::receive;
    use crate::api::tests::{a_plan, said};

    /// A subagent cut off before answering still hands back what it saw and
    /// the screenshots it took, rather than "did not report back".
    #[test]
    fn a_subagent_stopped_early_reports_what_it_had() {
        use factory_core::{Entry, ToolArtifact, ToolCall, ToolOutcome};
        let mut plan = a_plan();
        let mut call = ToolCall::started("t1", "browser_take_screenshot", serde_json::json!({}))
            .in_reply("b1", None, Some("Logged in; the Cases page shows".into()));
        call.outcome = Some(ToolOutcome::produced(
            "saved",
            vec![ToolArtifact {
                path: ".kingdom/artifacts/shot.png".into(),
                media_type: "image/png".into(),
            }],
        ));
        plan.transcript.push(Entry::Tool(call));

        let said = unfinished(&plan, false);
        assert!(said.contains("Logged in; the Cases page shows"));
        assert!(said.contains(".kingdom/artifacts/shot.png"));
        assert!(said.contains("ran out of rounds or time"));
        assert!(unfinished(&plan, true).contains("the factory restarted"));
        assert!(unfinished(&a_plan(), false).contains("Nothing"));
    }

    /// Rounds are replies, however many calls each one made.
    #[test]
    fn a_browser_test_carried_on_gets_only_the_rounds_it_had_left() {
        use crate::tools::browser_test::BROWSER_TEST_ROUNDS;
        let mut plan = a_plan();
        assert_eq!(rounds_left(&plan), BROWSER_TEST_ROUNDS);
        for (id, batch) in [("1", "a"), ("2", "a"), ("3", "b")] {
            let call = factory_core::ToolCall::started(id, "browser_eval", serde_json::json!({}));
            plan.begin_tool_call(call.in_reply(batch, None, None));
        }
        assert_eq!(rounds_left(&plan), BROWSER_TEST_ROUNDS - 2);
        for n in 0..BROWSER_TEST_ROUNDS {
            let call = factory_core::ToolCall::started("x", "browser_eval", serde_json::json!({}));
            plan.begin_tool_call(call.in_reply(format!("c{n}"), None, None));
        }
        assert_eq!(rounds_left(&plan), 1, "it can still report");
    }

    /// Two turns must not be able to claim the same batch id.
    ///
    /// The replay groups consecutive calls that share one, and `round` starts
    /// again at zero on every turn -- so without the turn in the id, the first
    /// call after "keep going" collides with the last call of the turn that
    /// died. The two decisions merge into one assistant message and the later
    /// one's thinking is discarded. See [`batch_id`].
    #[test]
    fn a_batch_id_is_not_reused_by_the_next_turn() {
        let plan = PlanId::new("plan-7");

        // The shape that bit: a turn that ended at round 0, then a new turn
        // opening at round 0 after the user said "keep going".
        assert_ne!(
            batch_id(&plan, "turn-a", 0),
            batch_id(&plan, "turn-b", 0),
            "round 0 of one turn must not be round 0 of the next"
        );

        // Within one turn the round still separates replies, or every call a
        // turn ever made would replay as a single vast decision.
        assert_ne!(
            batch_id(&plan, "turn-a", 0),
            batch_id(&plan, "turn-a", 1),
            "two replies in one turn are still two decisions"
        );

        // And calls from one reply still share an id, which is the grouping the
        // whole mechanism exists for.
        assert_eq!(batch_id(&plan, "turn-a", 3), batch_id(&plan, "turn-a", 3));
    }

    /// The regression this whole task exists for: a plan must not die on a
    /// reply that simply never arrived.
    ///
    /// A real plan was killed three times in ninety seconds by
    /// `Copilot returned an empty reply`, and every retry failed identically
    /// because the loop returned `settle(Err)` on the first failure of any
    /// kind. An empty reply is the absence of an answer, and the same request
    /// resampled usually produces one.
    ///
    /// The bound matters as much as the retry: this must give up, or a
    /// genuinely broken conversation becomes a long silence with a large bill.
    #[test]
    fn silence_is_asked_again_and_then_given_up_on() {
        let empty = crate::llm::ModelError::Empty("Copilot returned an empty reply.".into());

        assert!(
            worth_asking_again(&empty, 0),
            "the first empty reply must not kill the plan"
        );
        assert!(worth_asking_again(&empty, MOST_ATTEMPTS - 2));
        assert!(
            !worth_asking_again(&empty, MOST_ATTEMPTS - 1),
            "the retry must be bounded, or a broken conversation never stops costing"
        );
    }

    /// A failure that asking again cannot fix must fail at once.
    ///
    /// The other half of the judgement, and the one that keeps the retry
    /// honest. A missing credential stays missing and a refusal is a considered
    /// answer; retrying either spends the user's time and quota three times to
    /// be told the same thing, and delays the message he actually needs to act
    /// on.
    #[test]
    fn a_failure_that_will_not_change_is_not_asked_again() {
        let refused = crate::llm::ModelError::Refused("This request cannot be drafted.".into());
        assert!(
            !worth_asking_again(&refused, 0),
            "a refusal is an answer, not a hiccup"
        );

        let no_credential = crate::llm::ModelError::Credential(
            crate::llm::credential::CredentialError::NotConfigured,
        );
        assert!(
            !worth_asking_again(&no_credential, 0),
            "a credential that is missing stays missing"
        );
    }

    /// The user's own retry has to reach the model as a different request.
    ///
    /// This is the half that made the bug feel unfixable. `settle` records the
    /// failure as a note, notes are deliberately excluded from `Plan::turns`,
    /// and so "keep going" rebuilt a byte-identical payload and received a
    /// byte-identical silence. Finding the note is what lets the next turn say
    /// something the failed one did not.
    #[test]
    fn a_turn_after_silence_knows_it_is_following_silence() {
        use factory_core::NoteKind;

        let mut plan = a_plan();
        assert!(!follows_silence(&plan), "a fresh plan follows nothing");

        plan.note(NoteKind::EmptyReply, "Copilot returned an empty reply.");
        assert!(follows_silence(&plan));

        // The sequence a real plan actually produces, and the one that nearly
        // shipped broken: `receive` appends the user's words *after* the note,
        // so the note is never the last entry by the time the next turn starts.
        // Reading `transcript.last()` answers `false` here -- on precisely the
        // turn this exists to catch.
        plan.say(factory_core::Speaker::User, "Keep going");
        assert!(
            follows_silence(&plan),
            "prodding a silent agent does not change what it last did"
        );

        // And again, exactly as plan-15 recorded it.
        plan.note(NoteKind::EmptyReply, "Copilot returned an empty reply.");
        plan.say(factory_core::Speaker::User, "Keep going!");
        assert!(follows_silence(&plan));

        // Answered since: the silence is history, not the current state, and
        // telling the model about it now would report old news as current.
        plan.say(factory_core::Speaker::Assistant, "Here is what I found.");
        assert!(!follows_silence(&plan));
    }

    /// Only silence earns the explanation. Every other failure is something for
    /// the user to fix, not something to explain to a model -- and a plan that
    /// failed on a bad credential must not open its next turn apologising for a
    /// reply that was never empty.
    #[test]
    fn an_ordinary_failure_is_not_mistaken_for_silence() {
        use factory_core::NoteKind;

        let mut plan = a_plan();
        plan.note(NoteKind::Failed, "no credential: none configured");
        assert!(!follows_silence(&plan));

        plan.say(factory_core::Speaker::User, "try again");
        assert!(
            !follows_silence(&plan),
            "the walk past the user's words must not reach past an ordinary failure"
        );
    }

    /// A deed between the silence and now means the agent has since acted, so
    /// there is nothing to explain. Pins the other end of the walk: stopping
    /// only at a user message is what keeps this from reporting an empty reply
    /// from ten rounds ago as though it had just happened.
    #[test]
    fn silence_the_agent_has_already_moved_past_is_not_reported() {
        use factory_core::{NoteKind, ToolCall, ToolOutcome};

        let mut plan = a_plan();
        plan.note(NoteKind::EmptyReply, "Copilot returned an empty reply.");
        plan.say(factory_core::Speaker::User, "Keep going");

        // The retry worked: the agent acted.
        plan.begin_tool_call(ToolCall::started("call-1", "bash", serde_json::json!({})));
        plan.settle_tool_call("call-1", ToolOutcome::done("ok"));

        assert!(!follows_silence(&plan));
    }

    /// A turn can fail with words still waiting -- `converse` deliberately does
    /// not drain on its failure exits. Those words must not then be overtaken
    /// by whatever the user says next, or the agent reads his instructions in
    /// an order he never gave them.
    #[test]
    fn words_left_over_from_a_failed_turn_are_heard_before_newer_ones() {
        let mut plan = a_plan();
        plan.working_on = Some("thinking".into());

        receive(&mut plan, "first, while it worked".into(), true);
        receive(&mut plan, "second, while it worked".into(), true);

        // The turn dies without draining, as a failed one does.
        plan.working_on = None;
        plan.status = factory_core::PlanStatus::Failed;

        receive(&mut plan, "third, after it stopped".into(), false);

        let said = said(&plan);
        let ordered: Vec<&str> = said
            .into_iter()
            .filter(|body| body.contains("while it worked") || body.contains("after it stopped"))
            .collect();
        assert_eq!(
            ordered,
            vec![
                "first, while it worked",
                "second, while it worked",
                "third, after it stopped",
            ]
        );
        assert!(plan.queued.is_empty());
    }

    /// What a halt must leave behind, and the one thing it must not.
    ///
    /// The status is the judgement worth pinning: `Failed` would paint a
    /// deliberate act in the colour of a breakage, and it is also the status
    /// the conversation offers a retry against -- so a stopped plan would
    /// invite the user to restart the thing he just stopped.
    ///
    /// The deed must be settled for a harder reason: `Plan::turns` replays
    /// in-flight calls to the model on every later round, so a call left open
    /// is one the agent waits on forever, in every turn the plan ever takes
    /// again.
    #[test]
    fn a_halt_closes_the_deed_it_interrupted_without_calling_it_a_failure() {
        use factory_core::{Entry, NoteKind, PlanStatus, ToolCall, Turn};

        let mut plan = a_plan();
        plan.working_on = Some("bash: cargo test".into());
        plan.begin_tool_call(ToolCall::started(
            "call-1",
            "bash",
            serde_json::json!({ "cmd": "cargo test" }),
        ));

        halted(&mut plan, Some("call-1"));

        assert_eq!(
            plan.status,
            PlanStatus::AwaitingReview,
            "the user stopped this on purpose -- it did not fail"
        );
        assert!(
            !plan.is_busy(),
            "the busy mark must go, or nothing can restart"
        );
        assert!(
            plan.turns()
                .all(|t| !matches!(t, Turn::Tool(d) if d.in_flight())),
            "an unsettled call is replayed to the model as still running, forever"
        );
        assert!(
            plan.transcript
                .iter()
                .any(|e| matches!(e, Entry::Note(n) if n.kind == NoteKind::Stopped)),
            "the user must be able to see why the agent stopped"
        );
    }

    /// A halt between deeds has no call to close, and must still park the plan
    /// rather than falling through to a no-op. This is the path taken when Stop
    /// lands while the model is thinking.
    /// A discussion closed while its turn was in flight is archived first and
    /// halted after; the halt must not reopen it.
    #[test]
    fn a_halt_leaves_a_closed_plan_closed() {
        let mut plan = a_plan();
        plan.working_on = Some("thinking".into());
        plan.status = factory_core::PlanStatus::Archived;

        halted(&mut plan, None);

        assert_eq!(plan.status, factory_core::PlanStatus::Archived);
        assert!(!plan.is_busy());
    }

    #[test]
    fn a_halt_with_no_deed_in_flight_still_parks_the_plan() {
        let mut plan = a_plan();
        plan.working_on = Some("thinking".into());

        halted(&mut plan, None);

        assert_eq!(plan.status, factory_core::PlanStatus::AwaitingReview);
        assert!(!plan.is_busy());
    }

    /// Stopping does not throw away what the user had already queued. The two
    /// are deliberately independent: he may have stopped the agent precisely
    /// *because* of what he typed, and discarding it would lose the correction
    /// along with the work.
    #[test]
    fn a_halt_leaves_queued_words_waiting() {
        let mut plan = a_plan();
        plan.working_on = Some("thinking".into());
        plan.queue("stop and do this instead");

        halted(&mut plan, None);

        assert_eq!(plan.queued.len(), 1);

        // And the next thing he says flushes them, in order.
        receive(&mut plan, "here is the rest of it".into(), false);
        let ordered: Vec<&str> = said(&plan)
            .into_iter()
            .filter(|b| b.contains("instead") || b.contains("the rest"))
            .collect();
        assert_eq!(
            ordered,
            vec!["stop and do this instead", "here is the rest of it"]
        );
    }
}
