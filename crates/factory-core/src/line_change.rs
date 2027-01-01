//! Moving an item to another line without starting it over.
//!
//! What is finished is not done again, and a check the new line adds is not
//! skipped. A move waits while an agent works, and while the item is stopped:
//! the ways out of a stop count stages on the line it stopped on.

use crate::flow::{carries_retry_note, enter, Refused, Station};
use crate::pipeline::{Executor, GatePolicy, Pipeline, StageKind};
use crate::stop::WAIVE_REPRO;
use crate::work::{ItemState, TrailKind, WorkItem};
use crate::Timestamp;

/// When a move takes effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    Now,
    /// It waits for the user at the same gate, before and after.
    Stays,
    /// Once the agent at work on it ends its stage.
    StageEnds,
    /// Once the user has dealt with the stop it is at.
    Resumed,
}

/// What moving an item to a line does, worked out before it is done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Move {
    /// The stage of the new line it goes to.
    pub stage: usize,
    pub when: When,
    /// Agent stations it will now never go through, on either line.
    pub skips: Vec<StageKind>,
}

/// Why `item` cannot change line at all, if it cannot.
pub fn check(item: &WorkItem) -> Result<(), Refused> {
    let refuse = |why: &str| Err(Refused(format!("{} {why}", item.id)));
    if item.state.is_settled() {
        return refuse("is finished already.");
    }
    if !item.line.takes_requests() {
        return refuse(&format!(
            "is on the {} line, which an order cannot leave.",
            item.line.name
        ));
    }
    let end = (item.stage + 1).min(item.line.stages.len());
    let shipping = item.line.stages[..end]
        .iter()
        .any(|s| s.kind == StageKind::Ship);
    if shipping || item.stage_kind().is_none() {
        return refuse("is at Ship, so its work may already be landing.");
    }
    Ok(())
}

/// What moving `item` to `line` would do, or why it may not.
pub fn plan(item: &WorkItem, line: &Pipeline) -> Result<Move, Refused> {
    check(item)?;
    if !line.takes_requests() {
        return Err(Refused(format!(
            "The {} line does not take ordinary requests.",
            line.name
        )));
    }
    let (from, when) = match &item.state {
        ItemState::Running => (item.stage + 1, When::StageEnds),
        ItemState::Queued => (item.stage, When::Now),
        ItemState::Waiting(gate) if !gate.before => (item.stage, When::Now),
        _ => (item.stage, When::Resumed),
    };
    let old = &item.line;
    let built = has_built(old, from);
    if built && !line.builds() {
        return Err(Refused(format!(
            "It has been built, and the {} line builds nothing.",
            line.name
        )));
    }
    let undecided = (from..old.stages.len()).any(|i| {
        is_design_gate(old, i)
            && (old.stages[i].gate == GatePolicy::Always || item.design_needs_user)
    });
    let stops = (0..line.stages.len())
        .any(|i| is_design_gate(line, i) && line.stages[i].gate == GatePolicy::Always);
    if undecided && !stops {
        return Err(Refused(format!(
            "You have not approved its proposal yet, and the {} line has no Design QC.",
            line.name
        )));
    }

    let rework = item.rework.is_some() && when != When::StageEnds;
    let stage = landing(old, from, line, rework);
    let waiting = when == When::Now && matches!(item.state, ItemState::Waiting(_));
    let when = if waiting && station(line, stage) == station(old, from) {
        When::Stays
    } else {
        when
    };
    let asks_again = line.stages[stage..]
        .iter()
        .take_while(|s| s.kind != StageKind::Ship)
        .any(|s| s.kind == StageKind::Qc && s.gate == GatePolicy::Always);
    if waiting && when != When::Stays && !asks_again {
        return Err(Refused(format!(
            "The {} line would finish it without your review. Accept it here instead.",
            line.name
        )));
    }

    let agents = |line: &Pipeline, range: std::ops::Range<usize>| {
        line.stages[range]
            .iter()
            .map(|s| s.kind)
            .filter(|k| k.executor() == Executor::Agent)
            .collect::<Vec<_>>()
    };
    let end = from.min(old.stages.len());
    let done = agents(old, 0..end);
    let to_come = agents(line, stage..line.stages.len());
    let mut skips = Vec::new();
    for kind in agents(line, 0..stage)
        .into_iter()
        .chain(agents(old, end..old.stages.len()))
    {
        if !done.contains(&kind) && !to_come.contains(&kind) && !skips.contains(&kind) {
            skips.push(kind);
        }
    }
    Ok(Move { stage, when, skips })
}

/// Carries out the user's choice of `line`, or records it for when the item
/// next changes stage. Choosing the line it is on takes back one that waits.
pub(crate) fn change(
    item: &mut WorkItem,
    line: &Pipeline,
    at: Option<Timestamp>,
) -> Result<(), Refused> {
    if line.id == item.line.id {
        check(item)?;
        if item.next_line.take().is_some() {
            let note = format!("You kept it on the {} line.", line.name);
            item.log(at, TrailKind::Note, note);
        }
        return Ok(());
    }
    let to = plan(item, line)?;
    let note = format!("You moved it from {} to {}", item.line.name, line.name);
    match to.when {
        When::StageEnds | When::Resumed => {
            if item.next_line.as_ref().is_some_and(|l| l.id == line.id) {
                return Ok(());
            }
            let from = if to.when == When::StageEnds {
                format!("once {} ends", item.stage_label())
            } else {
                "once it carries on".to_string()
            };
            item.next_line = Some(Box::new(line.clone()));
            item.log(at, TrailKind::Note, format!("{note}, {from}."));
        }
        When::Stays => {
            item.log(at, TrailKind::Note, format!("{note}."));
            swap(item, line);
            item.stage = to.stage;
        }
        When::Now => {
            item.next_line = None;
            item.restarts = 0;
            item.log(at, TrailKind::Moved, format!("{note}."));
            leave_reproduce(item, item.stage, line, to.stage);
            swap(item, line);
            enter(item, to.stage, at);
            // Entering a stage reads as the end of a wait, which goes on.
            crate::dependency::mark(item, at);
        }
    }
    Ok(())
}

/// Makes a move that waited, now that `item` goes to stage `to` of the line it
/// is on. The stage it goes to instead.
pub(crate) fn take_waiting(item: &mut WorkItem, to: usize, at: Option<Timestamp>) -> usize {
    let Some(line) = item.next_line.take() else {
        return to;
    };
    let stage = landing(&item.line, to, &line, item.rework.is_some());
    let note = format!("Moved from {} to {}.", item.line.name, line.name);
    item.log(at, TrailKind::Note, note);
    leave_reproduce(item, to, &line, stage);
    swap(item, &line);
    stage
}

/// Drops a repro that was never seen to fail, when `item`, which has come to
/// stage `from` of its line, goes to `stage` of `line` with no Reproduce ahead.
/// It shows nothing, and no agent is left to write a better one.
fn leave_reproduce(item: &mut WorkItem, from: usize, line: &Pipeline, stage: usize) {
    let ahead = line.stages[stage..]
        .iter()
        .any(|s| s.kind == StageKind::Reproduce);
    if ahead || item.repro_red.is_some() {
        return;
    }
    item.repro = None;
    if carries_retry_note(item) {
        item.rework = None;
    }
    let unfinished = item.stage_kind() == Some(StageKind::Reproduce) && from == item.stage;
    if unfinished && !item.waives(WAIVE_REPRO) {
        item.doubts.push(format!(
            "no failing repro was kept (moved to the {} line)",
            line.name
        ));
    }
}

/// Puts `item` on `line`. Its history gives stages by their place on the line,
/// so what each entry was about is written down before the places change.
pub(crate) fn swap(item: &mut WorkItem, line: &Pipeline) {
    let old = std::mem::replace(&mut item.line, line.clone());
    item.line.isolation = line.isolation.for_project(item.project_isolation);
    let kind_at = |stage: usize| old.stages.get(stage).map(|s| s.kind);
    for entry in &mut item.trail {
        entry.station = entry.station.or_else(|| kind_at(entry.stage));
    }
    if let Some(report) = &mut item.report {
        report.station = report.station.or_else(|| kind_at(report.stage));
    }
    for verdict in &mut item.verdicts {
        verdict.design = verdict
            .design
            .or_else(|| Some(old.spec_before_gate(verdict.stage?).is_some()));
    }
    let moved = |stage: usize| {
        let kind = kind_at(stage)?;
        line.stages.iter().position(|s| s.kind == kind)
    };
    item.spec_approved = item.spec_approved.map(|s| moved(s).unwrap_or(s));
    for dependency in &mut item.depends_on {
        // Told at a station this line lacks: past its end, no stage is told again.
        dependency.told_at = dependency
            .told_at
            .map(|s| moved(s).unwrap_or(line.stages.len()));
    }
}

/// Where an item that has come to stage `from` of `old` goes on `new`: the
/// first stage whose job is not done. What comes before building counts as
/// done once anything is built, because it is too late for it then. `rework` is
/// for an agent that builds, so it is not passed by.
fn landing(old: &Pipeline, from: usize, new: &Pipeline, rework: bool) -> usize {
    let built = has_built(old, from);
    let here = old.stages.get(from).map(|s| s.kind);
    if rework && here.is_some_and(|k| k.builds() && !new.stages.iter().any(|s| s.kind == k)) {
        if let Some(build) = new.build_stage_before(new.stages.len()) {
            return build;
        }
    }
    let end = from.min(old.stages.len());
    let passed = |kind| here != Some(kind) && old.stages[..end].iter().any(|s| s.kind == kind);
    let approved = (0..end).any(|i| is_design_gate(old, i));
    let building = first_build(new);
    (0..new.stages.len())
        .find(|&i| {
            let before = building.is_none_or(|b| i < b);
            let done = match new.stages[i].kind {
                StageKind::Triage => true,
                StageKind::Qc if before => built || (approved && is_design_gate(new, i)),
                // The user's last look is never taken for given.
                StageKind::Qc => false,
                kind if before => built || passed(kind),
                kind => built && passed(kind),
            };
            !done
        })
        .unwrap_or(new.stages.len())
}

fn first_build(line: &Pipeline) -> Option<usize> {
    line.stages.iter().position(|s| s.kind.builds())
}

/// Whether an item at stage `from` of `line` has been built, or may be in part.
fn has_built(line: &Pipeline, from: usize) -> bool {
    first_build(line).is_some_and(|b| from >= b)
}

fn station(line: &Pipeline, stage: usize) -> Option<Station> {
    Station::of_line_stage(line, stage)
}

fn is_design_gate(line: &Pipeline, stage: usize) -> bool {
    station(line, stage) == Some(Station::DesignQc)
}

/// The name of stage `stage` of `line` as the user knows it: its two QC gates
/// are told apart.
pub fn stage_name(line: &Pipeline, stage: usize) -> Option<&'static str> {
    let kind = line.stages.get(stage)?.kind;
    Some(match kind {
        StageKind::Qc => station(line, stage)?.label(),
        _ => kind.label(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flow::{advance, Event};
    use crate::gate::review_reasons;
    use crate::pipeline::Stage;
    use crate::stop::{Remedy, RemedyKind};
    use crate::work::{
        CheckOutcome, CheckResult, Effect, Gate, ReportStatus, StageReport, Verdict, WorkItemId,
    };
    use crate::{CityId, Dependency, DependencyEnd, Isolation, StopKind};
    use StageKind::{Build, Integrate, Qc, Reproduce, Review, Ship, Spec, Triage};

    const AT: Option<Timestamp> = Some(Timestamp(1));

    fn go(item: &WorkItem, event: Event) -> WorkItem {
        advance(item, event, AT).unwrap_or_else(|e| panic!("{e}"))
    }

    fn to(item: &WorkItem, line: Pipeline) -> WorkItem {
        go(item, Event::ChangeLine { line })
    }

    fn start(line: Pipeline) -> WorkItem {
        let mut item = WorkItem::new(
            WorkItemId::numbered(1),
            CityId::new("web"),
            "The date picker shows the wrong month",
            line,
            AT,
        );
        enter(&mut item, 0, AT);
        item
    }

    fn done(item: &WorkItem) -> StageReport {
        StageReport {
            stage: item.stage,
            attempt: item.attempts,
            status: ReportStatus::Done,
            summary: format!("{} done", item.stage_label()),
            evidence: vec![],
            repro: None,
            drop_repro: None,
            fixes: vec![],
            issue: None,
            finding: None,
            feedback: vec![],
            screenshots: vec![],
            station: None,
        }
    }

    /// The agent at work reports it is done.
    fn report(item: &WorkItem) -> WorkItem {
        let reproducing = item.stage_kind() == Some(Reproduce);
        let next = go(
            item,
            Event::Reported(StageReport {
                repro: reproducing.then(|| "cargo test dates".into()),
                ..done(item)
            }),
        );
        if !matches!(next.pending_effect, Some(Effect::ConfirmRed { .. })) {
            return next;
        }
        let result = CheckResult {
            name: "repro".into(),
            cmd: "cargo test dates".into(),
            outcome: CheckOutcome::Failed,
            log: None,
            millis: 0,
        };
        go(&next, Event::ReproChecked { result })
    }

    fn step(item: &WorkItem) -> WorkItem {
        match &item.state {
            ItemState::Queued => go(item, Event::Dispatched),
            ItemState::Running => report(item),
            _ => go(item, Event::Verdict(Verdict::Accept)),
        }
    }

    /// `line` walked until it has come to `name`, queued or waiting there.
    fn at(line: Pipeline, name: &str) -> WorkItem {
        let mut item = start(line);
        while stage_name(&item.line, item.stage) != Some(name) {
            item = step(&item);
        }
        item
    }

    fn where_is(item: &WorkItem) -> &'static str {
        stage_name(&item.line, item.stage).unwrap_or("past the end")
    }

    fn own(kinds: &[StageKind]) -> Pipeline {
        Pipeline {
            id: "own".into(),
            name: "My line".into(),
            stages: kinds.iter().copied().map(Stage::of).collect(),
            ..Pipeline::feature()
        }
    }

    #[test]
    fn a_line_change_goes_to_the_first_stage_not_done() {
        let (bug, feature) = (Pipeline::bug_fix, Pipeline::feature);
        // Where it is, where it goes at once, where it goes if an agent works there.
        for (old, new, from, queued, running) in [
            (bug(), feature(), "Design", "Design", Some("Design QC")),
            (bug(), feature(), "Design QC", "Design QC", None),
            (bug(), feature(), "Reproduce", "Build", Some("Build")),
            (bug(), feature(), "Build", "Build", Some("Agent review")),
            (bug(), feature(), "Ship QC", "Agent review", None),
            (feature(), bug(), "Design", "Design", Some("Design QC")),
            (feature(), bug(), "Design QC", "Design QC", None),
            (feature(), bug(), "Build", "Build", Some("Ship QC")),
            (feature(), bug(), "Agent review", "Ship QC", Some("Ship QC")),
            (feature(), bug(), "Ship QC", "Ship QC", None),
        ] {
            let item = at(old, from);
            let promised = plan(&item, &new).unwrap();
            let moved = to(&item, new.clone());
            assert_eq!(where_is(&moved), queued, "{from}");
            assert_eq!(moved.stage, promised.stage, "{from}");
            assert_eq!(moved.line.id, new.id);

            let Some(running) = running else { continue };
            let item = go(&item, Event::Dispatched);
            let promised = plan(&item, &new).unwrap();
            assert_eq!(promised.when, When::StageEnds);
            let waiting = to(&item, new.clone());
            assert_eq!(waiting.pending_effect, item.pending_effect, "not cut off");
            assert_eq!(waiting.line, item.line);
            let moved = report(&waiting);
            assert_eq!(where_is(&moved), running, "after {from}");
            assert_eq!(moved.stage, promised.stage, "after {from}");
            assert_eq!((&moved.line.id, moved.next_line), (&new.id, None));
        }
    }

    #[test]
    fn a_bug_fix_moved_at_ship_qc_is_reviewed_and_comes_back() {
        let mut item = at(Pipeline::bug_fix(), "Ship QC");
        item.run = Some(crate::PlanId::new("plan-1"));
        item.spec = Some("the proposal".into());
        let moved = to(&item, Pipeline::feature());
        assert_eq!(moved.state, ItemState::Queued);
        assert_eq!(plan(&item, &Pipeline::feature()).unwrap().skips, []);
        assert_eq!(moved.run, item.run);
        assert_eq!(moved.spec, item.spec);
        assert_eq!(moved.repro.as_deref(), Some("cargo test dates"));
        assert!(moved.repro_red.is_some());
        assert!(moved.verdicts == item.verdicts, "a move is no verdict");

        let back = step(&step(&moved));
        assert_eq!(where_is(&back), "Ship QC");
        assert_eq!(where_is(&step(&back)), "Ship");
    }

    /// Entries before a move are of the line the item was on then.
    #[test]
    fn what_happened_before_a_move_keeps_its_station() {
        let mut item = at(Pipeline::bug_fix(), "Ship QC");
        item.log(AT, TrailKind::Guarded, "a test was deleted");
        let before: Vec<_> = item.trail.iter().map(|t| item.station_of(t)).collect();
        let warned = review_reasons(&item);
        assert!(!warned.is_empty());

        let moved = to(&item, Pipeline::feature());
        let after: Vec<_> = moved.trail.iter().map(|t| moved.station_of(t)).collect();
        assert_eq!(after[..before.len()], before[..]);
        assert_eq!(moved.reported_by(), Some(Build));
        assert_eq!(review_reasons(&moved), warned);
        // And through a second move.
        let again = to(&moved, Pipeline::bug_fix());
        let after: Vec<_> = again.trail.iter().map(|t| again.station_of(t)).collect();
        assert_eq!(after[..before.len()], before[..]);
        assert_eq!(review_reasons(&again), warned);
    }

    #[test]
    fn spend_stays_with_the_stage_it_was_for() {
        let mut item = at(Pipeline::bug_fix(), "Build");
        item.note_usage("m", 10, 1);
        let mut moved = to(&step(&step(&item)), Pipeline::feature());
        // Agent review stands where Build stood.
        assert_eq!(moved.stage, item.stage);
        moved.note_usage("m", 20, 2);
        let split: Vec<_> = moved
            .spend
            .iter()
            .map(|e| (e.kind, e.cost.tokens_in))
            .collect();
        assert_eq!(split, [(Build, 10), (Review, 20)]);
    }

    #[test]
    fn choosing_its_own_line_takes_a_waiting_move_back() {
        let item = go(&at(Pipeline::bug_fix(), "Build"), Event::Dispatched);
        let waiting = to(&item, Pipeline::feature());
        let kept = to(&waiting, Pipeline::bug_fix());
        assert_eq!(kept.next_line, None);
        assert_eq!(where_is(&report(&kept)), "Ship QC");
        // Choosing twice says nothing new.
        assert_eq!(
            to(&waiting, Pipeline::feature()).trail.len(),
            waiting.trail.len()
        );
        assert_eq!(to(&item, Pipeline::bug_fix()).trail, item.trail);
    }

    #[test]
    fn a_waiting_move_comes_before_a_gate_that_stops_nothing() {
        let mut line = Pipeline::bug_fix();
        line.stages[5].gate = GatePolicy::Never;
        let item = go(&at(line, "Build"), Event::Dispatched);
        let moved = report(&to(&item, Pipeline::feature()));
        assert_eq!(where_is(&moved), "Agent review");
    }

    #[test]
    fn a_stopped_order_moves_once_it_carries_on() {
        for (name, goes) in [("Reproduce", "Build"), ("Build", "Build")] {
            let running = go(&at(Pipeline::bug_fix(), name), Event::Dispatched);
            let stopped = go(
                &running,
                Event::Stop {
                    why: "which month?".into(),
                    kind: StopKind::Question,
                },
            );
            let chosen = to(&stopped, Pipeline::feature());
            assert_eq!(chosen.state, stopped.state);
            assert_eq!(chosen.line.id, "bug-fix");
            assert_eq!(
                crate::stop::remedies(&chosen),
                crate::stop::remedies(&stopped)
            );
            let resumed = go(&chosen, Event::Resume);
            assert_eq!(
                (where_is(&resumed), resumed.line.id.as_str()),
                (goes, "feature")
            );
        }
    }

    /// The agent at Reproduce reports a test that passes before any fix.
    fn shows_nothing(item: &WorkItem) -> WorkItem {
        let run = go(item, Event::Dispatched);
        let checking = go(
            &run,
            Event::Reported(StageReport {
                repro: Some("cargo test dates".into()),
                ..done(&run)
            }),
        );
        let result = CheckResult {
            name: "repro".into(),
            cmd: "cargo test dates".into(),
            outcome: CheckOutcome::Passed,
            log: None,
            millis: 0,
        };
        go(&checking, Event::ReproChecked { result })
    }

    fn remedy(item: &WorkItem, kind: RemedyKind, text: &str) -> WorkItem {
        go(
            item,
            Event::Remedy(Remedy {
                kind,
                text: text.into(),
            }),
        )
    }

    #[test]
    fn a_repro_that_never_failed_is_left_behind() {
        let feature = Pipeline::feature;
        let queued = shows_nothing(&at(Pipeline::bug_fix(), "Reproduce"));
        assert!(queued.repro.is_some() && queued.rework.is_some());
        let mut stopped = queued.clone();
        while stopped.stop_kind().is_none() {
            stopped = shows_nothing(&stopped);
        }
        assert_eq!(stopped.stop_kind(), Some(StopKind::NoRepro));
        let chosen = to(&stopped, feature());
        assert_eq!(chosen.repro, stopped.repro, "not before it moves");

        for moved in [to(&queued, feature()), go(&chosen, Event::Resume)] {
            assert_eq!(where_is(&moved), "Build");
            assert_eq!((&moved.repro, &moved.rework), (&None, &None));
            assert_eq!(
                moved.doubts,
                ["no failing repro was kept (moved to the Feature change line)"]
            );
            let at_qc = step(&step(&step(&step(&moved))));
            assert_eq!(where_is(&at_qc), "Ship QC");
            assert!(review_reasons(&at_qc)
                .iter()
                .any(|r| matches!(r, crate::ReviewReason::Doubt(_))));
        }

        // What the user wrote himself is still passed on.
        let answered = remedy(&chosen, RemedyKind::Answer, "Only in leap years.");
        assert_eq!(where_is(&answered), "Build");
        assert_eq!(answered.repro, None);
        assert_eq!(answered.rework.as_deref(), Some("Only in leap years."));
        // He allowed it, which is said once.
        let allowed = remedy(&chosen, RemedyKind::AllowOnce, "It is a typo.");
        assert_eq!((where_is(&allowed), &allowed.repro), ("Build", &None));
        assert_eq!(allowed.doubts.len(), 1);

        // A line that reproduces it too still has that to do.
        let again = to(
            &queued,
            own(&[Triage, Spec, Qc, Reproduce, Build, Qc, Ship]),
        );
        assert_eq!(where_is(&again), "Reproduce");
        assert_eq!((&again.rework, again.doubts.len()), (&queued.rework, 0));
    }

    /// An agent's work that review sends back still goes to an agent that builds.
    #[test]
    fn work_sent_back_is_moved_with_its_note() {
        let item = go(&at(Pipeline::feature(), "Agent review"), Event::Dispatched);
        let waiting = to(&item, Pipeline::bug_fix());
        let mut found = done(&item);
        found.fixes = vec!["dates.rs:3 is wrong".into()];
        let back = go(&waiting, Event::Reported(found));
        assert_eq!(
            (where_is(&back), back.line.id.as_str()),
            ("Build", "bug-fix")
        );
        assert!(back.rework.unwrap().contains("dates.rs:3"));
    }

    #[test]
    fn lines_the_user_wrote_do_not_repeat_or_lose_work() {
        let merging = own(&[Triage, Spec, Qc, Build, Integrate, Review, Qc, Ship]);
        // Built, so leaving out Integrate does not build it again.
        let item = at(merging.clone(), "Integrate");
        assert_eq!(where_is(&to(&item, Pipeline::feature())), "Agent review");
        // But a note for the agent at Integrate goes to one that builds.
        let mut noted = item;
        noted.rework = Some("resolve the conflict".into());
        assert_eq!(where_is(&to(&noted, Pipeline::feature())), "Build");
        // A gate before Build is not for work that is built.
        let late = own(&[Triage, Spec, Qc, Reproduce, Qc, Build, Qc, Ship]);
        let built = at(Pipeline::feature(), "Ship QC");
        assert_eq!(to(&built, late.clone()).stage, 6);
    }

    #[test]
    fn what_it_will_not_go_through_is_said() {
        let skips = |item: &WorkItem, line| plan(item, &line).unwrap().skips;
        let design = at(Pipeline::bug_fix(), "Design");
        assert_eq!(skips(&design, Pipeline::feature()), [Reproduce]);
        let review = at(Pipeline::feature(), "Agent review");
        assert_eq!(skips(&review, Pipeline::bug_fix()), [Reproduce, Review]);
        let design = at(Pipeline::feature(), "Design QC");
        assert_eq!(skips(&design, Pipeline::bug_fix()), [Review]);
    }

    #[test]
    fn a_move_never_passes_over_the_users_say() {
        let bold = own(&[Triage, Spec, Build, Qc, Ship]);
        for name in ["Design", "Design QC"] {
            let why = plan(&at(Pipeline::bug_fix(), name), &bold).unwrap_err();
            assert!(why.0.contains("no Design QC"), "{why}");
        }
        assert!(plan(&at(Pipeline::bug_fix(), "Build"), &bold).is_ok());
        // Nor to a line that ends, or ships, with nobody having looked.
        let blind = own(&[Triage, Spec, Qc, Build, Ship]);
        let why = plan(&at(Pipeline::bug_fix(), "Ship QC"), &blind).unwrap_err();
        assert!(why.0.contains("without your review"), "{why}");
        // Nor after another agent has looked.
        let mut never = Pipeline::feature();
        never.stages[5].gate = GatePolicy::Never;
        let missing = own(&[Triage, Spec, Qc, Build, Review, Ship]);
        for line in [never.clone(), missing] {
            let why = plan(&at(Pipeline::bug_fix(), "Ship QC"), &line).unwrap_err();
            assert!(why.0.contains("without your review"), "{why}");
            // Nobody has asked for his review yet, and the line says it will not.
            assert!(plan(&at(Pipeline::bug_fix(), "Build"), &line).is_ok());
        }
        // At the gate itself it goes on waiting for him.
        let stays = to(&at(Pipeline::feature(), "Ship QC"), {
            never.id = "never".into();
            never
        });
        assert!(matches!(stays.state, ItemState::Waiting(_)));
        let reading = own(&[Triage, Spec, Qc]);
        let why = plan(&at(Pipeline::bug_fix(), "Build"), &reading).unwrap_err();
        assert!(why.0.contains("builds nothing"), "{why}");
    }

    #[test]
    fn only_orders_for_ordinary_requests_move_and_not_once_shipping() {
        let bug = at(Pipeline::bug_fix(), "Build");
        for line in [
            Pipeline::pr_review(),
            Pipeline::pr_feedback(),
            Pipeline::investigate(),
        ] {
            assert!(plan(&bug, &line).is_err(), "{}", line.id);
            assert!(check(&start(line)).is_err());
        }
        let shipping = at(Pipeline::bug_fix(), "Ship");
        for item in [shipping.clone(), go(&shipping, Event::Dispatched)] {
            let event = Event::ChangeLine {
                line: Pipeline::feature(),
            };
            assert!(advance(&item, event, AT).unwrap_err().0.contains("landing"));
        }
        let over = go(&bug, Event::Verdict(Verdict::Scrap { reason: "x".into() }));
        assert!(check(&over).is_err());
    }

    #[test]
    fn a_move_keeps_the_isolation_and_what_it_waits_for() {
        let mut item = at(Pipeline::bug_fix(), "Build");
        item.isolation = Some(Isolation::Sealed);
        item.project_isolation = Some(Isolation::Shared);
        item.depends_on = vec![
            Dependency::on("WO-7"),
            Dependency {
                ended: Some(DependencyEnd::Skipped),
                told_at: Some(3),
                ..Dependency::on("WO-6")
            },
        ];
        crate::dependency::mark(&mut item, AT);
        let moved = to(&item, Pipeline::feature());
        assert_eq!(moved.effective_isolation(), Isolation::Sealed);
        assert_eq!(moved.line.isolation, Isolation::Shared);
        assert!(moved.is_blocked());
        assert_eq!(moved.trail.last().unwrap().kind, TrailKind::Blocked);
        // Told at Reproduce, which is where Build stands now.
        assert_ne!(moved.depends_on[1].told_at, Some(moved.stage));

        item.isolation_choice = Some(Isolation::Isolated);
        let moved = to(&item, Pipeline::feature());
        assert_eq!(moved.effective_isolation(), Isolation::Isolated);
    }

    /// Time spent waiting for the user is not the agents' time.
    #[test]
    fn a_move_from_a_gate_starts_the_time_budget_again() {
        let item = at(Pipeline::bug_fix(), "Ship QC");
        let event = Event::ChangeLine {
            line: Pipeline::feature(),
        };
        let moved = advance(&item, event.clone(), Some(Timestamp(900))).unwrap();
        assert_eq!(crate::stop::busy_since(&moved), Some(Timestamp(900)));
        // At the same gate it still waits for him, and has since it came there.
        let item = at(Pipeline::feature(), "Ship QC");
        let event = Event::ChangeLine {
            line: Pipeline::bug_fix(),
        };
        let stays = advance(&item, event, Some(Timestamp(900))).unwrap();
        assert!(matches!(stays.state, ItemState::Waiting(Gate { .. })));
        assert_eq!(crate::stop::busy_since(&stays), AT);
    }

    #[test]
    fn an_order_saved_before_lines_could_change_still_loads() {
        let item = at(Pipeline::bug_fix(), "Build");
        let saved = serde_json::to_value(&item).unwrap();
        assert!(saved.get("next_line").is_none());
        assert!(saved["trail"][0].get("station").is_none());
        assert_eq!(serde_json::from_value::<WorkItem>(saved).unwrap(), item);
    }
}
