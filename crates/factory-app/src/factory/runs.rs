//! The agent runs that do a work item's stages.
//!
//! One run (a [`Plan`] with `managed_by` set) per item, opened the first time
//! an agent stage starts and kept for the item's life. The worktree and the
//! conversation carry over from stage to stage, so the builder can read what
//! reproduce found, and the user reads one log per item. What the model is
//! *shown* of earlier stages is narrower than the log -- see [`briefed`].
//!
//! A stage attempt is one turn: the run's remit is set from the stage, it is
//! told what the stage is for and which attempt this is, and the turn ends
//! when it calls `report_stage` (or runs out of rounds). The engine reads the
//! report afterwards; nothing here decides what happens next.

use crate::api::{lock, update};
use crate::llm::catalogue;
use factory_core::{
    Entry, ModelChoice, Plan, PlanId, Speaker, ToolCall, ToolOutcome, Turn, WorkItem, WorkItemId,
    WorkspaceMode,
};

/// The run an item's stages happen in, opened if it has none yet.
pub async fn ensure(item: &WorkItem) -> Result<PlanId, String> {
    if let Some(run) = &item.run {
        let kingdom = lock().map_err(|e| e.to_string())?;
        match kingdom.plan(run) {
            Some(plan) if !plan.status.is_settled() => return Ok(run.clone()),
            // A fix whose run already pushed and settled, sent back by Ship
            // (its pull request conflicts on GitHub): a fresh checkout of
            // the branch as it now stands, below.
            Some(_) if item.fixes.is_some() => {}
            Some(_) => {
                return Err(format!(
                    "{}'s workspace has already been closed, so there is nowhere to work.",
                    item.id
                ))
            }
            // Forgotten from the records -- open a fresh one below.
            None => {}
        }
    }
    open(item).await
}

async fn open(item: &WorkItem) -> Result<PlanId, String> {
    let choice = catalogue::run_choice(&catalogue::catalogue().await, &crate::profile::settings());

    let city_root = {
        let kingdom = lock().map_err(|e| e.to_string())?;
        let city = kingdom
            .city(&item.project)
            .ok_or_else(|| format!("{}'s project is no longer in this factory.", item.id))?;
        city.checkout(&kingdom.root)
    };

    let isolation = item.effective_isolation();
    refuse_sealed_on_windows(item)?;
    if isolation.is_isolated() {
        crate::namespaces::availability().map_err(|e| e.to_string())?;
    }

    // A restart between cutting the workspace and recording it would leave a
    // checkout nobody owns.
    let _whole = crate::self_update::unbreakable().await;
    let id = PlanId::new(format!("plan-{}", crate::api::next_plan_number()));
    let mut plan = match (pull_request_of(item), &item.fixes) {
        (Some(number), _) => open_on_pull_request(&id, item, &city_root, number, &choice).await?,
        (None, Some(pr)) => {
            let workspace = fix_workspace(&city_root, pr.number).await?;
            Plan::opened(
                id.clone(),
                item.project.clone(),
                &item.request,
                &choice,
                workspace,
                isolation,
            )
        }
        (None, None) => {
            let workspace = fresh_workspace(item, &city_root)
                .await
                .map_err(|e| format!("Could not cut a workspace for {}: {e}", item.id))?;
            Plan::opened(
                id.clone(),
                item.project.clone(),
                &item.request,
                &choice,
                workspace,
                isolation,
            )
        }
    };
    plan.title = item.title.clone();
    plan.managed_by = Some(item.id.clone());
    crate::api::open_plan(plan, None).map_err(|e| e.to_string())?;

    super::engine::set_run(&item.id, &id)?;
    Ok(id)
}

/// A checkout for new work. Work that will go to `origin`'s default branch in a
/// pull request starts from what is there, so that it carries nothing else. An
/// issue's fix always goes there; other work does unless the user is on a branch
/// of his own, which it then builds on.
///
/// If GitHub cannot be asked, the work starts from what is checked out. Ship
/// asks again, and takes only this work along whatever it was cut from.
async fn fresh_workspace(
    item: &WorkItem,
    city_root: &std::path::Path,
) -> Result<factory_core::Workspace, crate::worktree::WorktreeError> {
    let slug = factory_core::slug_for_prompt(&item.title);
    let base = super::ship::pull_request_base(item, city_root).await;
    if let Ok(Some(base)) = base {
        let on = crate::worktree::checked_out(city_root).await;
        if item.issue_number().is_some() || on.as_deref() == Some(base.as_str()) {
            if let Ok(Some(said)) | Err(said) =
                crate::worktree::level(city_root, "origin", &base).await
            {
                super::ship::note(&item.id, said);
            }
            return crate::worktree::prepare_from_origin(city_root, &base, &slug).await;
        }
    }
    crate::worktree::prepare(city_root, &WorkspaceMode::default(), &slug).await
}

/// A checkout of pull request `number`'s own branch, for an item that fixes
/// it: read fresh from GitHub, refused up front if it could never be pushed.
async fn fix_workspace(
    city_root: &std::path::Path,
    number: u64,
) -> Result<factory_core::Workspace, String> {
    let (pull, remote) = crate::github::view(city_root, number).await?;
    let pr = factory_core::PullRequestRef::of(&pull, remote);
    if let Some(why) = pr.unpushable() {
        return Err(why);
    }
    crate::worktree::prepare(city_root, &WorkspaceMode::PullRequestFix(pr), "")
        .await
        .map_err(|e| format!("Could not check out #{number}'s branch: {e}"))
}

/// The pull request an item is about, if it is about one.
fn pull_request_of(item: &WorkItem) -> Option<u64> {
    item.external
        .as_ref()
        .filter(|e| e.key.starts_with("pr:"))
        .map(|e| e.number)
}

/// A run checked out on a pull request's head, as a pull request's review opens
/// one: read again from GitHub, fetched into its own worktree, with the
/// push-refusing hook written and the review's remit.
async fn open_on_pull_request(
    id: &PlanId,
    item: &WorkItem,
    city_root: &std::path::Path,
    number: u64,
    choice: &ModelChoice,
) -> Result<Plan, String> {
    use factory_core::{pull_request, PullRequestRef};

    let (pull, remote) = crate::github::view(city_root, number).await?;
    let discussion = crate::github::discussion(city_root, number).await;
    let mode = WorkspaceMode::PullRequest(PullRequestRef::of(&pull, remote));
    let workspace = crate::worktree::prepare(city_root, &mode, "")
        .await
        .map_err(|e| format!("Could not check out #{number} for {}: {e}", item.id))?;
    let mut pull = pull;
    if let Some(checked_out) = workspace.mode.pull_request() {
        pull.head_sha = checked_out.head_sha.clone();
    }
    let mut plan = Plan::opened_for_review(
        id.clone(),
        item.project.clone(),
        pull_request::review_title(&pull),
        pull_request::review_prompt(&pull, "", discussion.as_ref().ok()),
        choice,
        workspace,
        item.effective_isolation(),
    );
    if let Ok(d) = discussion {
        plan.pr_discussion = Some(d);
    }
    Ok(plan)
}

/// What the run is told at the start of a stage attempt.
///
/// `charter` is the project's `.factory/charter.md`. It is given whole once,
/// at the first attempt of the line's first agent stage -- the run keeps one
/// conversation for the whole item, so later stages already have it.
///
/// `request_told` says the run's conversation already holds the request --
/// it opens with it, or for a pull request with the review prompt that
/// quotes its description -- so the stage points back to it rather than
/// sending it again. A long PR body repeated at every stage and every
/// retry would otherwise fill the model's context.
pub fn stage_prompt(
    item: &WorkItem,
    stage: usize,
    attempt: u32,
    charter: Option<&str>,
    request_told: bool,
) -> String {
    let Some(s) = item.line.stages.get(stage) else {
        return String::new();
    };
    let mut out = format!(
        "{}\n\n{}",
        stage_header(&item.id, &item.title, s.kind.label(), attempt),
        item.line.brief_for(s.kind, &item.test_coverage)
    );
    if let Some(extra) = s.instructions.as_deref().filter(|t| !t.trim().is_empty()) {
        out.push_str("\n\n");
        out.push_str(extra.trim());
    }
    if let Some(coverage) = item.test_coverage.instructions(s.kind) {
        out.push_str(&format!("\n\n{coverage}"));
    } else if item.full_coverage_restored {
        out.push_str(
            "\n\nThe user has set this project's test coverage back to full. The minimal or \
             custom test coverage given earlier in this conversation no longer applies.",
        );
    }
    out.push_str(&format!("\n\n{TESTS_ARE_A_SETTING}"));
    // A sent-back attempt leads with what the user said this time; the
    // request itself is already in this run's conversation.
    if item.rework.is_none() {
        if request_told {
            out.push_str("\n\nThe request is at the start of this conversation.");
        } else {
            out.push_str(&format!("\n\nThe request:\n{}", item.request.trim()));
        }
    }
    let first_agent_stage = item
        .line
        .stages
        .iter()
        .position(|s| s.kind.executor() == factory_core::Executor::Agent);
    if let Some(charter) = charter.map(str::trim).filter(|c| !c.is_empty()) {
        if first_agent_stage == Some(stage) && attempt == 1 {
            out.push_str(&format!(
                "\n\nThe project's charter ({}), which every change here must keep to:\n{charter}",
                factory_core::charter::CHARTER_FILE
            ));
        }
    }
    if s.kind == factory_core::StageKind::Spec {
        if let Some(from) = item.answerable() {
            out.push_str(&format!("\n\n{}", issue_brief(from)));
        }
    }
    if item.advisory().is_some() {
        out.push_str(&format!("\n\n{ADVISORY_IS_PRIVATE}"));
    }
    if let Some(feedback) = &item.feedback {
        if s.kind.builds() && feedback.needs_build() {
            out.push_str(&format!(
                "\n\nThis is the user's own pull request, and you are on its branch. Make \
                 these changes, which answer its reviewers, and nothing else:\n{}",
                feedback.fix_list()
            ));
        }
    }
    if let Some(note) = &item.rework {
        out.push_str(&format!("\n\nThis was sent back to you:\n{note}"));
    }
    if let Some(note) = factory_core::stop::restart_brief(item) {
        out.push_str(&format!("\n\n{note}"));
    }
    out.push_str(&super::dependencies::brief(item));
    out.push_str(&repro_brief(item, s.kind));
    out.push_str(&format!(
        "\n\nWhen this stage's job is done, call report_stage with attempt {attempt}, \
         status \"done\", a short summary and your evidence. If you cannot finish it, \
         call report_stage with status \"blocked\" and say what is in the way."
    ));
    out
}

/// Said at every agent stage: how much to test is a setting of the project, not
/// a decision for the user in each work order.
const TESTS_ARE_A_SETTING: &str =
    "Do not ask the user which tests to write or run, in a proposal, a question or a report: \
     this project's settings decide that. Say what you will check or have checked. If he says \
     something about tests in this work order himself, do what he says.";

/// What an agent at a `kind` station is told about the item's repro: to leave
/// one, or to make the one there is pass. It may drop that one only where the
/// user has said something since that could contradict it.
fn repro_brief(item: &WorkItem, kind: factory_core::StageKind) -> String {
    let mut out = String::new();
    if !item.retired_repros.is_empty() {
        let retired: Vec<String> = item
            .retired_repros
            .iter()
            .map(|r| format!("`{r}`"))
            .collect();
        out.push_str(&format!(
            "\n\nNo longer required to pass, whatever this conversation said before: {}.",
            retired.join(", ")
        ));
    }
    let reproducing = kind == factory_core::StageKind::Reproduce;
    if reproducing && !item.waives(factory_core::stop::WAIVE_REPRO) {
        out.push_str(if item.test_coverage.is_full() {
            "\n\nLeave a test that fails because of the problem, and pass the one command \
             that runs it as `repro`. The factory runs it now, where it must fail, and \
             again after the fix, where it must pass."
        } else {
            "\n\nIf one command shows the problem, pass it as `repro`. The factory runs it now, \
             where it must fail, and the fix must make it pass. If there is none, leave `repro` \
             out."
        });
    } else if let Some(repro) = &item.repro {
        out.push_str(&format!(
            "\n\nThe problem is shown by `{repro}`, which fails now. It must pass when you \
             are done, and you must not weaken it."
        ));
        if item.can_drop_repro() {
            out.push_str(
                " The exception is when it contradicts what the user has asked for since, such \
                 as removing the test it runs. His latest word wins: do what he asked, do not \
                 ask him about the command, and report `done` with `drop_repro` saying what he \
                 asked for. A command that only fails is not a reason to drop it.",
            );
        }
    }
    out
}

/// What every stage is told about an item that came from a security advisory.
const ADVISORY_IS_PRIVATE: &str =
    "This is a security advisory that may not be public yet. Do not push, and do not mention \
     the vulnerability in an issue, a pull request, a commit message, the title of a filed \
     request or anywhere else outside this workspace and your report. The user publishes the \
     fix and the advisory himself.";

/// What Design is told about an item that came from a GitHub issue or
/// security advisory: a fix is one answer, a reply is the other, and the user
/// picks.
fn issue_brief(from: &factory_core::External) -> String {
    let noun = from.kind().noun();
    format!(
        "This came from GitHub {}. Fixing it in code is one answer; a reply is \
         the other. Recommend a reply when the {noun} is in the wrong place, asks for \
         something out of scope, needs more information before anyone can act, repeats \
         another {noun}, or is already fixed. Either way, pass `issue` to report_stage: \
         `recommendation` (`fix` or `comment`), `reason` (a sentence for the user), \
         `comment` (the reply to the {noun}'s author -- draft one even when you recommend \
         a fix, so the user can choose it) and `close` (whether to close the {noun} with \
         it). Nothing is posted until the user approves it; do not promise anything in \
         the comment the project has not decided.",
        from.label()
    )
}

/// The line a stage prompt opens with: `[WO-12 Title -- Build, attempt 2]`.
///
/// One function for the writer and for [`is_stage_prompt`], which finds where
/// each attempt begins in a run's conversation by this header; the two must
/// not drift apart.
fn stage_header(item: &WorkItemId, title: &str, stage: &str, attempt: u32) -> String {
    format!("[{item} {title} -- {stage}, attempt {attempt}]")
}

/// Whether `body` is a stage prompt for `item`, rather than words the user
/// said in its run.
fn is_stage_prompt(item: &WorkItemId, body: &str) -> bool {
    let Some(rest) = body.strip_prefix(&format!("[{item} ")) else {
        return false;
    };
    // The title is the user's and may hold anything, brackets included, so the
    // header is recognised by how it ends: "-- <stage>, attempt <n>]".
    rest.match_indices(", attempt ").any(|(at, sep)| {
        let tail = &rest[at + sep.len()..];
        let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
        digits > 0 && tail[digits..].starts_with(']') && rest[..at].contains(" -- ")
    })
}

const RESTARTED: &str = "The factory restarted in the middle of this stage.";

/// What the run is told when a restart cut its stage attempt off. Not a stage
/// prompt: the attempt goes on, so [`briefed`] must keep all of it.
pub(crate) fn carry_on_prompt(attempt: u32) -> String {
    format!(
        "{RESTARTED} Your files and this conversation are as you left them. Commands, servers, \
         helpers and browsers you had running may be gone, and a git command may have been cut \
         off part-way. Check, then carry on from where you were.\n\nThis is still attempt \
         {attempt}: when the stage's job is done, call report_stage with attempt {attempt}, as \
         you were asked."
    )
}

const TEST_RESTARTED: &str = "The factory restarted in the middle of this browser test.";

/// What a `browser_test` subagent is told when a restart cut it off.
pub(crate) fn carry_on_test_prompt() -> String {
    format!(
        "{TEST_RESTARTED} This conversation and the screenshots you took are as you left them, \
         but your browser is a new one: open the page again, and log in again if you had. The \
         checks you had finished still stand. Do the one you were in the middle of again, then \
         the rest. Your final report must cover every check, including those from before the \
         restart, with the paths of their screenshots."
    )
}

/// Whether `body` is a [`carry_on_prompt`] or a [`carry_on_test_prompt`], which
/// begin no new request.
pub(crate) fn is_carry_on(body: &str) -> bool {
    body.starts_with(RESTARTED) || body.starts_with(TEST_RESTARTED)
}

/// The `browser_test` the server's end cut off in `plan`'s latest attempt, if
/// that was the last thing the attempt did.
fn cut_off_browser_test<'a>(plan: &'a Plan, item: &WorkItemId) -> Option<&'a ToolCall> {
    let last = plan.transcript.iter().rev().find(|e| match e {
        Entry::Note(_) => false,
        // What the user said meanwhile, or an earlier restart, but not the
        // prompt this attempt began with.
        Entry::Message(m) => m.speaker != Speaker::User || is_stage_prompt(item, &m.body),
        _ => true,
    })?;
    match last {
        Entry::Tool(c)
            if c.tool == "browser_test"
                && c.outcome.as_ref().is_some_and(ToolOutcome::is_interrupted) =>
        {
            Some(c)
        }
        _ => None,
    }
}

/// The browser test `run` must finish before its model is asked anything: only
/// for a run just told to carry on, whose test had sent its subagents.
pub(crate) fn browser_test_to_carry_on(run: &PlanId) -> Option<ToolCall> {
    let kingdom = lock().ok()?;
    let plan = kingdom.plan(run)?;
    let told = matches!(plan.transcript.last(), Some(Entry::Message(m)) if is_carry_on(&m.body));
    if !told {
        return None;
    }
    let call = cut_off_browser_test(plan, plan.managed_by.as_ref()?)?;
    kingdom.subagents_of(run, &call.id).next()?;
    Some(call.clone())
}

/// Whether the server's end cut `plan` off in the attempt `item` is on, with
/// `model` taking it. Another model's words are not replayed to this one as
/// its own; see [`briefed`].
fn was_cut_off(plan: &Plan, item: &WorkItem, model: &str) -> bool {
    if plan.status != factory_core::PlanStatus::Failed || plan.summary != crate::store::INTERRUPTED
    {
        return false;
    }
    let dispatched = item
        .trail
        .iter()
        .rfind(|t| t.kind == factory_core::TrailKind::Dispatched)
        .and_then(|t| t.at);
    let prompt = plan.transcript.iter().rposition(|e| {
        matches!(e, Entry::Message(m)
            if m.speaker == Speaker::User && is_stage_prompt(&item.id, &m.body))
    });
    let Some(at) = prompt else { return false };
    // An older prompt opened an attempt that is over.
    matches!(&plan.transcript[at], Entry::Message(m) if m.at >= dispatched)
        && plan.transcript[at..].iter().all(|e| match e {
            Entry::Tool(c) => c.model.as_deref().is_none_or(|m| m == model),
            _ => true,
        })
}

/// What a run's model is shown of its conversation so far.
///
/// One run carries every stage of an item -- spec, build, review, build again,
/// review again -- so after a few round trips most of its conversation is
/// attempts that are over. Each is passed on by what it is worth to the one
/// now running:
///
/// - **This attempt**: in full.
/// - **An earlier attempt by this same model that reported**: in full. It is
///   this model's own reading and reasoning, and dropping it would have every
///   build that review sends back re-read the files the last one read. Results
///   from settled stages already go on the wire short (`SETTLED_REPLAYED` in
///   `llm/chat.rs`), so keeping them is cheap.
/// - **An earlier attempt by another model that reported**: its prompt and its
///   report, without the narration and thinking that came with them. Another
///   model's words replayed to this one as its own is what tripped the
///   gateway's safety filter on every retry of WO-164, and the report is what
///   that stage was for.
/// - **An earlier attempt that ended to wait for a fix**: as one that reported.
///   It was going well, and the next attempt carries on from it.
/// - **An earlier attempt that never reported**: only the user's own words.
///   Whatever it held -- a filtered reply, a loop, a run out of rounds -- is
///   what the next attempt is retrying, and resending it is how three retries
///   became three identical failures. Its edits are still in the worktree.
///
/// The user's own words are never dropped, and everything before the first
/// stage prompt -- the request -- is kept as it is. A call recorded before
/// [`ToolCall::model`] existed counts as this model's. Only the wire is
/// affected; the record on disk keeps everything.
pub fn briefed(turns: Vec<Turn>, item: &WorkItemId, model: &str) -> Vec<Turn> {
    let starts: Vec<usize> = turns
        .iter()
        .enumerate()
        .filter(|(_, t)| {
            matches!(t, Turn::Message(m) if m.speaker == Speaker::User && is_stage_prompt(item, &m.body))
        })
        .map(|(i, _)| i)
        .collect();
    let (Some(&first), Some(&current)) = (starts.first(), starts.last()) else {
        return turns;
    };

    let mut out = turns[..first].to_vec();
    for bounds in starts.windows(2) {
        let attempt = &turns[bounds[0]..bounds[1]];
        let calls = || {
            attempt.iter().filter_map(|t| match t {
                Turn::Tool(c) => Some(c),
                Turn::Message(_) => None,
            })
        };
        let ended = |c: &ToolCall| {
            accepted_report(c)
                || c.outcome
                    .as_ref()
                    .is_some_and(|o| crate::tools::file_factory_request::ended_the_turn(&c.tool, o))
        };
        let reported = calls().any(ended);
        let own = calls().all(|c| c.model.as_deref().is_none_or(|m| m == model));
        if reported && own {
            out.extend_from_slice(attempt);
            continue;
        }
        for (i, turn) in attempt.iter().enumerate() {
            match turn {
                // The prompt itself only where there is a report answering it.
                Turn::Message(m) if m.speaker == Speaker::User && (i > 0 || reported) => {
                    out.push(turn.clone())
                }
                Turn::Tool(c) if reported && ended(c) => {
                    let mut report = c.clone();
                    report.narration = None;
                    report.reasoning = None;
                    out.push(Turn::Tool(report));
                }
                _ => {}
            }
        }
    }
    out.extend_from_slice(&turns[current..]);
    out
}

/// A `report_stage` call the engine took, as opposed to one it refused.
fn accepted_report(call: &ToolCall) -> bool {
    call.tool == "report_stage"
        && matches!(
            &call.outcome,
            Some(ToolOutcome::Done { output, .. }) if output == crate::tools::report_stage::REPORTED
        )
}

/// Brings `item` up to date with how much testing its project wants now, which
/// may have changed since its last stage. `None` if it was stopped meanwhile.
fn cover(item: WorkItem) -> Result<Option<WorkItem>, String> {
    let root = lock().map_err(|e| e.to_string())?.root.clone();
    let coverage = crate::profile::test_coverages(std::path::Path::new(&root))
        .map_err(|e| format!("The project's test coverage could not be read: {e}"))?
        .remove(&item.project)
        .unwrap_or_default();
    if coverage == item.test_coverage {
        return Ok(Some(item));
    }
    let event = factory_core::flow::Event::Covered { coverage };
    Ok(super::engine::apply(&item.id, event).ok())
}

/// Runs one attempt at an agent stage, to the end of its turn.
///
/// `Ok` means the turn ran; whether it reported is for the caller to read off
/// the item. `Err` is a stage that could not even start. An attempt a restart
/// cut off carries on where it was.
pub async fn run_stage(id: &WorkItemId, stage: usize, attempt: u32) -> Result<(), String> {
    let item = super::engine::item(id).ok_or_else(|| format!("{id} is gone."))?;
    let run = ensure(&item).await?;
    let Some(spec) = item.line.stages.get(stage).cloned() else {
        return Err(format!("{id} has no stage {stage}."));
    };

    let model_override = routine_model(&run, &spec).await;

    let moved = match_isolation(&run, &item).await?;
    if spec.permissions == factory_core::Permissions::Review {
        refuse_pushes(&run)?;
    }

    let charter = match super::engine::project_root(&item.project) {
        Some(root) => crate::disk::read_optional(root.join(factory_core::charter::CHARTER_FILE))
            .map_err(|e| format!("The project's charter could not be read: {e}"))?,
        None => None,
    };
    // An attempt a restart cut off is not told its stage again, so it goes on
    // under the test coverage it was given.
    let cut_off = crate::api::snapshot(&run).is_some_and(|plan| {
        let choice = model_override.clone().unwrap_or_else(|| plan.choice());
        was_cut_off(&plan, &item, &choice.model)
    });
    let item = if cut_off { Some(item) } else { cover(item)? };
    let Some(item) = item else {
        return Ok(());
    };
    let may_file = super::intake::factory_project_for(&run).is_some();
    let own_project = super::intake::own_project_for(&run);
    let may_file_here = own_project.is_some();
    let on_the_factory = own_project.is_some_and(|p| super::intake::is_the_factory(&p));
    let (halt, brief, workspace, city_name, choice) = {
        let mut kingdom = lock().map_err(|e| e.to_string())?;
        // Stopped or scrapped while the stage was starting. The turn is
        // registered under this same lock, so a stop either shows here or
        // finds a turn to halt.
        if !kingdom
            .item(id)
            .is_some_and(|i| i.is_on_attempt(stage, attempt))
        {
            return Ok(());
        }
        let plan = kingdom
            .plan(&run)
            .cloned()
            .ok_or_else(|| format!("{id}'s run is gone."))?;
        let city = kingdom
            .city(&plan.city)
            .cloned()
            .ok_or_else(|| format!("{id}'s project is gone."))?;
        let brief = crate::llm::CityBrief::from_city(&city, &plan.workspace);
        let choice = model_override.unwrap_or_else(|| plan.choice());
        let request_told = plan
            .transcript
            .iter()
            .any(|e| matches!(e, Entry::Message(m) if m.speaker == Speaker::User));
        let mut prompt = stage_prompt(&item, stage, attempt, charter.as_deref(), request_told);
        if may_file_here {
            prompt.push_str(
                "\n\nIf the request asks for bugs or follow-up work in this project to be filed, \
                 file each with file_request, not as a GitHub issue, unless it asks for GitHub. \
                 Do not file what it did not ask for, with one exception: if this stage cannot be \
                 finished until a separate bug in this project is fixed, and fixing it is not part \
                 of this request, file that bug with wait_for_fix as true. This work order is then \
                 held until the fix has shipped.",
            );
        }
        if on_the_factory {
            prompt.push_str(
                "\n\nThis project is the factory that is running you, so there is a second \
                 exception: if the factory itself gets in your way -- a fault or a missing \
                 feature in its tools, workspace, networking or stages -- file that with \
                 file_request too, asked for or not, then carry on. Leave out what this request \
                 is itself about. If you wait for the fix, this work order is held until the fix \
                 is running.",
            );
        }
        if may_file {
            prompt.push_str(
                "\n\nIf the factory itself gets in your way -- a fault or a missing feature in \
                 its tools, workspace, networking or stages, not in this project -- file it with \
                 file_factory_request, then carry on. Only if this stage cannot be finished \
                 without the fix, pass wait_for_fix as true: this work order is then held until \
                 the fix is running.",
            );
        }
        if cut_off {
            prompt = carry_on_prompt(attempt);
            let testing = cut_off_browser_test(&plan, id)
                .is_some_and(|c| kingdom.subagents_of(&run, &c.id).next().is_some());
            if testing {
                prompt.push_str(
                    "\n\nThe browser_test you were waiting on was carried on after the restart. \
                     Its report is above, as the result of that call, so there is no need to run \
                     it again.",
                );
            }
        }
        if let Some(moved) = moved {
            prompt.push_str(&format!("\n\n{moved}"));
        }
        update(&mut kingdom, &run, |p| {
            p.permissions = spec.permissions;
            p.hear_queued();
            p.status = factory_core::PlanStatus::Drafting;
            p.working_on = Some(format!("{}, attempt {attempt}", spec.kind.label()));
            p.say(Speaker::User, prompt);
        });
        (
            crate::turns::begin(&run),
            brief,
            plan.workspace.clone(),
            city.name,
            choice,
        )
    };

    super::dependencies::told(id);

    // Spawned so a panic inside the turn is caught here rather than taking
    // the engine's task down with it; see `api::draft_plan`.
    let handle = tokio::spawn({
        let run = run.clone();
        async move {
            crate::turn::converse(
                run,
                halt,
                brief,
                workspace,
                city_name,
                choice,
                crate::turn::MOST_ROUNDS,
            )
            .await
        }
    });
    match handle.await {
        Ok(_) => Ok(()),
        Err(_) => {
            crate::api::repair_after_panic(&run);
            Ok(())
        }
    }
}

/// Re-read defaults on each attempt, even when the run predates a change.
async fn routine_model(run: &PlanId, stage: &factory_core::Stage) -> Option<ModelChoice> {
    if crate::api::snapshot(run)?.model == crate::llm::mock::MODEL_ID {
        return None;
    }
    Some(catalogue::stage_choice(
        &catalogue::catalogue().await,
        &crate::profile::settings(),
        stage,
        None,
    ))
}

/// Work that must be sealed cannot run on a Windows project, where nothing can
/// seal it, until the user lets this order run unsealed. Asked before every
/// stage, since a verdict can move an order to a sealed line after its run was
/// opened.
pub(super) fn refuse_sealed_on_windows(item: &WorkItem) -> Result<(), String> {
    if !item.project.is_windows() || !item.effective_isolation().is_sealed() {
        return Ok(());
    }
    Err(format!(
        "This work must have its own machine, because its line requires that or it came from \
         someone you don't trust. {} If you continue, its agent and the commands it runs can \
         reach anything your Windows account can.",
        factory_core::Isolation::WINDOWS_WHY
    ))
}

/// Walls the run off as the item now asks -- the user gave it a network of its
/// own after it collided over a port, or picked another isolation for it. Only
/// between turns: what the run already started is stopped first, because a
/// process cannot be moved into a namespace or out of one.
///
/// Down only on the user's word: his choice for this item, or, on a Windows
/// project, his letting it run unsealed. It never ran sealed there.
///
/// Returns what to tell the agent, whose conversation describes the old place.
async fn match_isolation(run: &PlanId, item: &WorkItem) -> Result<Option<&'static str>, String> {
    refuse_sealed_on_windows(item)?;
    let wanted = item.effective_isolation();
    let current = crate::api::snapshot(run)
        .map(|p| p.isolation)
        .unwrap_or_default();
    let unsealed = item.project.is_windows() && item.waives(factory_core::stop::WAIVE_SEAL);
    let may_lower = unsealed || item.isolation_choice == Some(wanted);
    if current == wanted || (wanted.is_weaker_than(current) && !may_lower) {
        return Ok(None);
    }
    if wanted.is_isolated() {
        crate::namespaces::availability().map_err(|e| e.to_string())?;
    }
    crate::tools::tmux::dismiss(run).await;
    crate::tools::browser::dismiss(run).await;
    crate::terminal::shutdown(run);
    crate::namespaces::shutdown(run);
    if current.is_sealed() && !item.project.is_windows() {
        // From here on the run counts as unsealed, so what it compiles is kept
        // for later work and run on this machine. What it left while sealed
        // must not be: no diff shows it.
        discard_build(run).await?;
    }
    let mut kingdom = lock().map_err(|e| e.to_string())?;
    update(&mut kingdom, run, |p| {
        p.isolation = wanted;
        p.note(
            factory_core::NoteKind::Workspace,
            format!(
                "Isolation changed from \u{201c}{}\u{201d} to \u{201c}{}\u{201d}. Anything \
                 this work had running was stopped.",
                current.level_name(),
                wanted.level_name()
            ),
        );
    });
    Ok(Some(told_of_isolation(wanted)))
}

/// What the agent is told when its run has been moved to `now`.
fn told_of_isolation(now: factory_core::Isolation) -> &'static str {
    use factory_core::Isolation;
    match now {
        Isolation::Sealed => {
            "The isolation of this work has changed: you now have a filesystem and a network of \
             your own, and only the folders you are told of are shared with you. Anything you \
             had running was stopped."
        }
        Isolation::Isolated => {
            "The isolation of this work has changed: you now share this machine's files and \
             programs, and have a network of your own. What this conversation says of files or \
             programs you could or could not reach may no longer hold, so check again. Use the \
             workspace path you were given, not `/app`. Anything you had running was stopped."
        }
        Isolation::Shared => {
            "The isolation of this work has changed: you now share this machine's files, programs \
             and network with the user and other work. What this conversation says of what you \
             could or could not reach may no longer hold, so check again. Use the workspace path \
             you were given, not `/app`. Anything you had running was stopped."
        }
    }
}

/// Throws away what `run` has compiled.
async fn discard_build(run: &PlanId) -> Result<(), String> {
    let (workspace, city_root) = {
        let kingdom = lock().map_err(|e| e.to_string())?;
        let plan = kingdom.plan(run).ok_or("Its run is gone.")?;
        let city = kingdom.city(&plan.city).ok_or("Its project is gone.")?;
        (plan.workspace.clone(), city.checkout(&kingdom.root))
    };
    crate::worktree::discard_sealed_build(&city_root, &workspace)
        .await
        .map_err(|e| {
            format!("What it compiled while its files were isolated could not be removed: {e}")
        })
}

/// Writes the hook that refuses a review's pushes. The review goes ahead
/// without it, since its other locks hold, and its log says so.
fn refuse_pushes(run: &PlanId) -> Result<(), String> {
    let Some(plan) = crate::api::snapshot(run) else {
        return Ok(());
    };
    let root = std::path::Path::new(&plan.workspace.path);
    if let Err(e) = crate::tools::write_review_hooks(root) {
        let mut kingdom = lock().map_err(|e| e.to_string())?;
        update(&mut kingdom, run, |p| {
            p.note(
                factory_core::NoteKind::Failed,
                format!("The hook that stops this checkout pushing could not be written ({e})."),
            )
        });
    }
    Ok(())
}

/// Lets go of an item's run without landing it: its work is archived as a
/// patch, as a user's archived plan is. For an item scrapped, or done without
/// anything to land.
pub async fn retire(item: &WorkItem) {
    let Some(run) = &item.run else { return };
    let found = {
        let Ok(kingdom) = lock() else { return };
        kingdom
            .plan(run)
            .filter(|p| !p.status.is_settled())
            .and_then(|p| {
                let city = kingdom.city(&p.city)?;
                Some((
                    p.workspace.clone(),
                    city.checkout(&kingdom.root),
                    std::path::PathBuf::from(&kingdom.root),
                ))
            })
    };
    let Some((workspace, city_root, root)) = found else {
        return;
    };
    // Nothing would archive it again.
    let _whole = crate::self_update::unbreakable().await;
    if crate::turns::is_running(run) {
        crate::turns::halt(run);
    }
    crate::terminal::shutdown(run);
    crate::namespaces::shutdown(run);
    let patch = crate::store::archive_patch(&root, run);
    let finish = match crate::worktree::archive(&city_root, &workspace, &patch, &item.title).await {
        Ok(f) => f,
        Err(e) => crate::worktree::Finish::Refused(e.to_string()),
    };
    let _ = crate::api::conclude(run, &workspace, &root, None, finish).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::catalogue::{tests::option, TEST_CATALOGUE};
    use factory_core::{CityId, CredentialState, Isolation, ModelCatalogue, StageKind, Workspace};

    #[tokio::test]
    async fn build_inherits_the_saved_factory_model_instead_of_recommended_opus() {
        let _gate = crate::api::tests::GLOBAL_KINGDOM.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let _profile = crate::profile::testing::Profile::at(dir.path());
        let astra = "copilot/gpt-6.3-astra";
        let opus = "copilot/claude-opus-5.5";
        let catalogue = ModelCatalogue {
            options: vec![option(astra, false), option(opus, true)],
            default_id: opus.into(),
            pinned_offline: false,
            credential: CredentialState::Ready,
            detail: String::new(),
        };
        crate::profile::remember_preferences(&crate::api::Preferences {
            model: Some(astra.into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(crate::profile::preferences().model.as_deref(), Some(astra));
        assert_eq!(
            crate::profile::settings().stage_model(StageKind::Build),
            None
        );

        // Even a run opened on Astra can be switched to Opus at Build.
        let run = PlanId::new("plan-inherit-model");
        let current = ModelChoice::new(astra, None);
        lock().unwrap().insert(Plan::opened(
            run.clone(),
            CityId::new("c1"),
            "Add a greeting",
            &current,
            Workspace::in_place(dir.path().to_string_lossy()),
            Isolation::Shared,
        ));
        let choice = TEST_CATALOGUE
            .scope(
                catalogue.clone(),
                routine_model(&run, &factory_core::Stage::of(StageKind::Build)),
            )
            .await
            .unwrap_or(current);
        assert_eq!(choice.model, astra);

        // Retrying on the same run must pick up a newly saved default.
        crate::profile::remember_preferences(&crate::api::Preferences {
            model: Some(opus.into()),
            ..Default::default()
        })
        .unwrap();
        let retry = TEST_CATALOGUE
            .scope(
                catalogue,
                routine_model(&run, &factory_core::Stage::of(StageKind::Build)),
            )
            .await
            .unwrap_or(choice);
        lock().unwrap().plans.retain(|p| p.id != run);
        assert_eq!(retry.model, opus);
    }

    /// Only the attempt a restart cut off, and only on the model that was
    /// taking it, carries on; anything else is told the stage in full.
    #[test]
    fn only_the_attempt_a_restart_cut_off_carries_on() {
        use factory_core::{PlanStatus, Timestamp, TrailEntry, TrailKind};
        let line = factory_core::Pipeline::bug_fix();
        let id = WorkItemId::new("WO-7");
        let mut item = WorkItem::new(id, CityId::new("c1"), "x", line, None);
        let dispatched = |at| TrailEntry {
            at: Some(Timestamp(at)),
            stage: 0,
            kind: TrailKind::Dispatched,
            note: String::new(),
            stop: None,
            station: None,
        };
        item.trail.push(dispatched(1));
        let mut plan = Plan::opened(
            PlanId::new("plan-7"),
            CityId::new("c1"),
            "x",
            &ModelChoice::new("a", None),
            Workspace::in_place("/x"),
            Isolation::Shared,
        );
        plan.say(Speaker::User, stage_prompt(&item, 0, 1, None, true));
        plan.begin_tool_call(ToolCall::started("c", "bash", serde_json::json!({})).by("a"));
        plan.status = PlanStatus::Failed;
        plan.summary = "The model failed.".into();
        assert!(!was_cut_off(&plan, &item, "a"), "it failed by itself");
        plan.summary = crate::store::INTERRUPTED.into();
        assert!(was_cut_off(&plan, &item, "a"));
        assert!(!was_cut_off(&plan, &item, "b"), "the model has changed");
        plan.say(Speaker::User, carry_on_prompt(1));
        assert!(was_cut_off(&plan, &item, "a"), "cut off a second time");
        // Sent back meanwhile: attempt 1 again, but not that attempt 1.
        item.trail.push(dispatched(i64::MAX));
        assert!(!was_cut_off(&plan, &item, "a"));
    }
}
