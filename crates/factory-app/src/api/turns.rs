//! The conversation: what the user says, stopping a turn, drafting, and answering a question.

use super::*;

/// Records another prompt on an existing plan, without drafting a reply.
///
/// Paired with [`draft_plan`] for the same reason as [`begin_plan`]: the user's
/// own words appear in the conversation the instant he sends them, rather than
/// only once the model has finished thinking.
#[server(Say, "/api")]
pub async fn say(plan: String, prompt: String) -> Result<Plan, ServerFnError> {
    let prompt = prompt.trim().to_string();
    if prompt.is_empty() {
        return Err(ServerFnError::new("A request cannot be empty."));
    }

    let plan_id = PlanId::new(plan);
    let mut kingdom = lock()?;

    // A settled plan is history, and its workspace is gone from disk. A stale
    // tab must not be able to reopen a conversation whose checkout no longer
    // exists -- the reply would be drafted against nothing.
    if let Some(existing) = kingdom.plan(&plan_id) {
        if existing.status.is_settled() {
            return Err(ServerFnError::new(format!(
                "That work order is {} and its workspace has been cleared. \
                 Start a new work order to carry the work on.",
                existing.status.label().to_lowercase()
            )));
        }

        // A subagent answers to the model that sent it, not to the user. Its
        // conversation renders no composer, so this is only reachable from a
        // stale tab or a hand-made request -- but the damage is real: the
        // parent is blocked on a tool call whose conversation would now have
        // two hands on it, and would be handed a report on a conversation that
        // changed underneath it.
        if existing.is_subagent() {
            return Err(ServerFnError::new(
                "This is a sub-task the agent started, not a work order you opened. \
                 Say what you want in the work order that started it.",
            ));
        }
    }

    update(&mut kingdom, &plan_id, |p| {
        // The one question that matters here is whether a turn is *actually*
        // running -- not whether the plan says it is busy. See `turns` for why
        // those differ, and why answering with `is_busy()` would turn today's
        // recoverable wedge into a permanent one.
        //
        // Asked *inside* the closure, so the registry is read under the same
        // kingdom lock that `converse` deregisters under. Sampling it at the
        // call site would leave a window in which a turn ends between the
        // answer and the write, and the words would be queued for a turn that
        // has already gone.
        let running = crate::turns::is_running(&plan_id);
        receive(p, prompt, running);
    })
    .map(|p| to_browser_in(&kingdom, p))
    .ok_or_else(|| ServerFnError::new("That work order is no longer in the records."))
}

/// Puts the user's words either in the queue or straight into the log.
///
/// Split out from [`say`] so the branch can be tested without a live turn and
/// without the kingdom singleton: `turn_running` is the only thing the two
/// paths differ on, and it is the one fact the caller must establish.
#[cfg(feature = "ssr")]
pub(crate) fn receive(plan: &mut Plan, prompt: String, turn_running: bool) {
    use factory_core::{PlanStatus, Speaker};

    if turn_running {
        // Heard at the top of the agent's next round, by `converse`.
        //
        // Deliberately not appended to the transcript here. The turn in flight
        // rebuilds its brief from the transcript on every pass, so writing
        // straight into it would splice the user's words between a tool call
        // and its result -- handing the model a conversation that never
        // happened, and doing it mid-deed rather than at a boundary.
        plan.queue(prompt);
        return;
    }

    // Anything a turn left queued when it ended goes in first, so the log can
    // never carry the user's words out of the order they said them. This is the
    // path words take when a turn failed while they were waiting: `converse`
    // deliberately does not drain on its failure exits, because looping a
    // queued message back into a provider that just errored would burn the
    // round budget against a broken model.
    plan.hear_queued();

    plan.status = PlanStatus::Drafting;
    // The busy mark is cleared, not merely overwritten by the status.
    //
    // `draft_plan` refuses to start a turn over a plan that `is_busy()`, and
    // `is_busy()` is exactly `working_on.is_some()`. So a mark left behind by a
    // turn that died without clearing it -- a panic, a dropped future -- makes
    // the plan unstartable, and before this line the sole cure was restarting
    // the server. `store::reconcile` repairs it too, but only on load.
    //
    // Safe because this branch is reached only when no turn is running: there
    // is nothing in flight for the clearing to interrupt, which is a stronger
    // guarantee than this line used to rest on.
    plan.working_on = None;
    plan.say(Speaker::User, prompt);
}

/// Withdraws words the user queued, before the agent has heard them.
///
/// Racing the drain is expected rather than exceptional: the turn may reach a
/// round boundary while the request is in flight. Losing that race is reported
/// rather than swallowed -- the words are in the transcript by then, and
/// quietly doing nothing would leave the user believing they had been taken
/// back.
#[server(Unqueue, "/api")]
pub async fn unqueue(plan: String, queued_id: String) -> Result<Plan, ServerFnError> {
    let plan_id = PlanId::new(plan);
    let mut kingdom = lock()?;

    let mut withdrawn = false;
    let updated = update(&mut kingdom, &plan_id, |p| {
        withdrawn = p.unqueue(&queued_id);
    })
    .ok_or_else(|| ServerFnError::new("That work order is no longer in the records."))?;

    if !withdrawn {
        return Err(ServerFnError::new(
            "The agent has already read that. It is in the log now.",
        ));
    }

    Ok(to_browser_in(&kingdom, updated))
}

/// The user calls a halt on a turn that is running.
///
/// Two outcomes, and the difference is diagnosis rather than failure:
///
/// - A turn is genuinely running: it is signalled, and it cleans up after
///   itself. Deliberately *not* cleaned up from here -- the turn owns its own
///   writes to the plan, and a second writer racing it is how the in-flight
///   deed would end up settled twice, once with a real outcome and once as
///   stopped.
/// - Nothing is running, but the plan says it is busy: the mark has outlived
///   its turn, and this repairs it. So Stop is also the cure for a wedged plan,
///   which until now needed a server restart to reach `store::reconcile`.
#[server(StopPlan, "/api")]
pub async fn stop_plan(plan: String) -> Result<Plan, ServerFnError> {
    use factory_core::{NoteKind, PlanStatus};

    let plan_id = PlanId::new(plan);

    // The subagents the agent sent are stopped with it. Without this, "Stop"
    // leaves subagents running against a turn nobody is waiting for any more --
    // and the spend they carry on making is a large part of why the button
    // exists at all. Read before the parent is halted, because a subagent's own
    // turn is what keeps it in the registry.
    let subagents: Vec<PlanId> = {
        let kingdom = lock()?;
        kingdom
            .plans
            .iter()
            .filter(|p| {
                p.spawned_by
                    .as_ref()
                    .is_some_and(|sent| sent.parent == plan_id)
            })
            .map(|p| p.id.clone())
            .collect()
    };

    // A subagent with no turn behind it is wedged in exactly the way the
    // parent is repaired for below, and for the same reason -- most often the
    // server stopped while it was mid-round. Repairing it here too is what
    // stops "Stop" reporting success on a parent while leaving a child stuck
    // `Drafting` forever, which nothing else would ever come back to clear.
    let mut stale = Vec::new();
    for subagent in &subagents {
        if !crate::turns::halt(subagent) {
            stale.push(subagent.clone());
        }
    }
    if !stale.is_empty() {
        let mut kingdom = lock()?;
        for subagent in &stale {
            update(&mut kingdom, subagent, |p| {
                if p.is_busy() {
                    p.working_on = None;
                    p.status = PlanStatus::AwaitingReview;
                }
            });
        }
    }

    if crate::turns::halt(&plan_id) {
        // The turn will publish its own stopped state in a moment. Returning
        // the plan as it stands keeps this caller honest about what it knows.
        return snapshot(&plan_id)
            .map(to_browser)
            .ok_or_else(|| ServerFnError::new("That work order is no longer in the records."));
    }

    let mut kingdom = lock()?;
    update(&mut kingdom, &plan_id, |p| {
        // Only worth saying anything if the plan claimed to be working. A Stop
        // that lands just after a turn finished on its own is a no-op, and
        // should not write a note about a halt that halted nothing.
        if !p.is_busy() {
            return;
        }
        p.working_on = None;
        p.status = PlanStatus::AwaitingReview;
        p.note(
            NoteKind::Stopped,
            "This work order was marked as working, but no turn was running -- most \
             likely the server stopped while it was mid-request. It has been \
             set right. Say something to send the agent round again.",
        );
    })
    .map(|p| to_browser_in(&kingdom, p))
    .ok_or_else(|| ServerFnError::new("That work order is no longer in the records."))
}

/// Draws up the plan: marks it busy, then takes turns with the model until it
/// has something to say.
///
/// A turn is no longer one call. The model may act -- read a file, run a
/// command -- and each act is recorded, run, and answered before the model is
/// asked again. This request returns as soon as the turn has started: every
/// step is published to the conversation over its watch socket as it happens,
/// which is what makes a five-minute turn watchable instead of a spinner -- and
/// what lets the request not hold one of the browser's six connections for it.
#[server(DraftPlan, "/api")]
pub async fn draft_plan(plan: String) -> Result<Plan, ServerFnError> {
    use factory_core::PlanStatus;

    let plan_id = PlanId::new(plan);

    let (city_brief, workspace, city_name, choice) = {
        let mut kingdom = lock()?;

        let Some(existing) = kingdom.plan(&plan_id).cloned() else {
            return Err(ServerFnError::new(
                "That work order is no longer in the records.",
            ));
        };

        // A plan already busy means a turn is in flight: the conversation view
        // kicks drafting off on mount, so a reload or a second tab would
        // otherwise start a second one -- a duplicate model call, and a
        // duplicate bill. More serious now than it was: a second loop would
        // also run the same commands twice.
        if existing.is_busy() {
            return Ok(existing);
        }

        // Likewise a settled plan: the conversation mounts the same way for
        // history as for live work, and drafting against a workspace that has
        // been cleared from disk would brief the model on nothing.
        if existing.status.is_settled() {
            return Ok(existing);
        }

        // A subagent is driven by the call that sent it, which is already
        // running one of these loops over it. The conversation mounts
        // identically for a subagent, so without this, a user who opens one
        // while it works would start a second loop over the same plan.
        if existing.is_subagent() {
            return Ok(existing);
        }

        // A factory run is driven by the engine, one stage at a time; the
        // conversation mounts the same way for it, and words said to it are
        // heard at the start of its next stage.
        if existing.managed_by.is_some() {
            return Ok(existing);
        }

        let Some(city) = kingdom.city(&existing.city).cloned() else {
            return Err(ServerFnError::new("That work order's project is gone."));
        };
        // Briefed on the workspace it actually holds, not the project it was cut
        // from: an isolated plan naming files in somebody else's checkout would
        // be worse than useless. The same workspace bounds every tool it runs.
        let city_brief = crate::llm::CityBrief::from_city(&city, &existing.workspace);

        update(&mut kingdom, &plan_id, |p| {
            p.status = PlanStatus::Drafting;
            p.working_on = Some(format!("Reading {} to draft a plan", city.name));
        });

        // Drafting keeps whatever the plan is already being drawn by: switching
        // model silently mid-conversation would make the transcript a record of
        // nothing in particular. The choice was settled when the plan opened.
        (
            city_brief,
            existing.workspace.clone(),
            city.name,
            existing.choice(),
        )
    };

    // Spawned rather than awaited inline, because the plan is already marked
    // busy. If the browser navigates away mid-turn, Axum drops this request's
    // future -- which would cancel the conversation *after* the mark and
    // *before* it is cleared, leaving a plan permanently Drafting that no later
    // prompt could restart. A detached task loses only this caller's view of
    // the result, never the clearing; and since every step is pushed to the
    // conversation, that view was never the only way to see it.
    let handle = tokio::spawn({
        let plan_id = plan_id.clone();
        async move {
            let halt = crate::turns::begin(&plan_id);
            crate::turn::converse(
                plan_id,
                halt,
                city_brief,
                workspace,
                city_name,
                choice,
                crate::turn::MOST_ROUNDS,
            )
            .await
        }
    });

    // A panic inside the turn is the other way the busy mark outlives the task
    // that set it. `converse` clears it on every path it controls, but it
    // cannot clear it on a path that unwound -- and the plan left behind is the
    // wedged one described on `say`. Clearing it here means the failure is
    // visible and the plan is restartable, rather than needing a server restart
    // to reach `store::reconcile`.
    //
    // Watched from a task of its own rather than awaited by this request, and
    // that is the point of this function returning early. Awaiting the turn
    // held this HTTP request open for the whole of it -- minutes -- and a
    // browser allows only six HTTP/1.1 connections to one origin. Six working
    // plans therefore took every slot, and every other click in the app (open,
    // close, a new plan) queued silently behind them with the CPU idle. The
    // browser loses nothing by not waiting: every step of the turn, its end
    // and its failure included, reaches it over the plan's watch socket.
    tokio::spawn({
        let plan_id = plan_id.clone();
        async move {
            if handle.await.is_err() {
                repair_after_panic(&plan_id);
            }
        }
    });

    let kingdom = lock()?;
    kingdom
        .plan(&plan_id)
        .cloned()
        .map(|p| to_browser_in(&kingdom, p))
        .ok_or_else(|| ServerFnError::new("That work order is no longer in the records."))
}

/// Turns away a change the factory makes itself, for a run it manages.
#[cfg(feature = "ssr")]
pub(super) fn refuse_managed(kingdom: &Kingdom, plan_id: &PlanId) -> Result<(), ServerFnError> {
    match kingdom.plan(plan_id).and_then(|p| p.managed_by.as_ref()) {
        Some(item) => Err(ServerFnError::new(format!(
            "This run belongs to {item}, and the factory moves it on. Use {item}'s \
             own controls instead."
        ))),
        None => Ok(()),
    }
}

/// Clears the busy mark a panicked turn left behind and says so on the plan.
#[cfg(feature = "ssr")]
pub(crate) fn repair_after_panic(plan_id: &PlanId) {
    let Ok(mut kingdom) = lock() else { return };
    update(&mut kingdom, plan_id, |p| {
        p.working_on = None;
        p.status = factory_core::PlanStatus::Failed;
        p.summary = "The turn stopped unexpectedly.".to_string();
        p.note(
            NoteKind::Failed,
            "This work order's turn stopped unexpectedly. Anything it had already done is \
             still in its workspace. Say something to set it going again.",
        );
    });
}

/// Carries the user's answer to a question the model is waiting on.
///
/// Deliberately a `#[server]` function rather than a message on the watch
/// socket. The socket exists for what HTTP cannot do -- let the server speak
/// first -- and this direction is an ordinary request the browser initiates.
/// Sending it over the socket would mean hand-rolling a request/response
/// protocol with no type checking across it, throwing away the main reason this
/// project is Rust on both ends.
///
/// Returns the plan, so the caller sees the same state everything else does.
/// The tool call is settled by the turn loop when the parked call resumes, not
/// here: this only unblocks it. Recording the outcome in two places is how a
/// transcript ends up disagreeing with itself.
#[server(AnswerQuestion, "/api")]
pub async fn answer_question(
    plan: String,
    tool_call: String,
    answer: String,
) -> Result<Plan, ServerFnError> {
    let plan_id = PlanId::new(plan);

    if !crate::tools::ask_user_question::answer(&plan_id, &tool_call, answer) {
        return Err(ServerFnError::new(
            "Nothing is waiting on that answer. It may have been answered in \
             another tab, or the server may have restarted since it was asked.",
        ));
    }

    snapshot(&plan_id)
        .map(to_browser)
        .ok_or_else(|| ServerFnError::new("That work order is no longer in the records."))
}
