//! The factory's server functions: what the browser can ask of work items.
//!
//! Compiled on both targets, like `api`: the browser gets the call, the
//! server gets the body. The bodies are thin -- each hands one request to the
//! engine (`factory::engine`), which owns every change to an item.

use factory_core::{IntakeOverview, Pipeline, Request, UncoveredProject, Verdict, WorkItem};
use leptos::prelude::*;

#[cfg(feature = "ssr")]
fn fail(why: impl Into<String>) -> ServerFnError {
    ServerFnError::new(why.into())
}

#[cfg(feature = "ssr")]
fn project_root(project: &factory_core::CityId) -> Result<std::path::PathBuf, ServerFnError> {
    let k = crate::api::lock()?;
    let city = k
        .city(project)
        .ok_or_else(|| fail("No such project in this factory."))?;
    Ok(city.checkout(&k.root))
}

/// Only registration accepts a filesystem path. Work always selects an ID.
#[server(ChangeWindowsProject, "/api")]
pub async fn change_windows_project(
    root: String,
    path: Option<String>,
    remove: Option<String>,
) -> Result<(Vec<factory_core::City>, Vec<factory_core::WindowsProject>), ServerFnError> {
    tokio::task::spawn_blocking(move || {
        crate::projects::change(
            std::path::Path::new(&root),
            path,
            remove.map(factory_core::CityId::new),
        )
    })
    .await
    .map_err(|e| fail(e.to_string()))?
    .map_err(fail)
}

/// Every work item in the open factory, oldest first.
#[server(ListItems, "/api")]
pub async fn list_items() -> Result<Vec<WorkItem>, ServerFnError> {
    Ok(crate::api::lock()?.items.clone())
}

/// One work item.
#[server(GetItem, "/api")]
pub async fn get_item(id: String) -> Result<WorkItem, ServerFnError> {
    crate::factory::engine::item(&factory_core::WorkItemId::new(id))
        .ok_or_else(|| fail("That work order is not in this factory."))
}

/// The logs of the runs that worked on `item`, and of the subagents under them.
/// A page opens without them, so the order's own page asks here. `only` narrows
/// it to the runs named.
#[server(name = OrderRuns, prefix = "/api", input = server_fn::codec::Json)]
pub async fn order_runs(
    item: String,
    only: Option<Vec<factory_core::PlanId>>,
) -> Result<Vec<factory_core::Plan>, ServerFnError> {
    let item = factory_core::WorkItemId::new(item);
    let k = crate::api::lock()?;
    Ok(k.runs_of(&item)
        .filter(|p| only.as_ref().is_none_or(|ids| ids.contains(&p.id)))
        .map(|p| {
            let city_root = crate::api::city_root_in(&k, &p.id);
            crate::events::on_the_wire(p, city_root.as_deref())
        })
        .collect())
}

/// The lines work can run on: the user's, then the built-ins. The same for
/// every project; `project` is only checked to exist.
/// A line that would not parse is left out here and named in the server log.
#[server(ListLines, "/api")]
pub async fn list_lines(project: String) -> Result<Vec<Pipeline>, ServerFnError> {
    project_root(&factory_core::CityId::new(project))?;
    let (lines, errors) = crate::factory::lines::all();
    for e in errors {
        leptos::logging::warn!("a line did not load: {e:?}");
    }
    Ok(lines)
}

/// The "Start after" choice as a list: empty when nothing was picked.
#[cfg(feature = "ssr")]
fn chosen(after: Option<String>) -> Vec<String> {
    after.into_iter().filter(|a| !a.trim().is_empty()).collect()
}

/// What the work order or request `id` waits for from now on. Empty: nothing,
/// so a blocked order goes on.
#[server(name = SetDependencies, prefix = "/api", input = server_fn::codec::Json)]
pub async fn set_dependencies(id: String, after: Vec<String>) -> Result<(), ServerFnError> {
    crate::factory::dependencies::set(&id, &after).map_err(fail)
}

/// Puts a request on a line. `line` defaults to the bug-fix line; `after` is
/// what must finish before it starts.
#[server(CreateWorkItem, "/api")]
pub async fn create_work_item(
    project: String,
    request: String,
    line: Option<String>,
    after: Option<String>,
) -> Result<WorkItem, ServerFnError> {
    let project = factory_core::CityId::new(project);
    project_root(&project)?;
    let line_id = line
        .filter(|l| !l.trim().is_empty())
        .unwrap_or_else(|| "bug-fix".to_string());
    let line = crate::factory::lines::find(&line_id).map_err(fail)?;
    if line.needs_pull_request() {
        return Err(fail(format!(
            "The {} line works on a pull request; start it from the pull requests screen.",
            line.name
        )));
    }
    if !line.takes_requests() {
        return Err(fail(format!(
            "The {} line only takes work orders that stopped.",
            line.name
        )));
    }
    crate::factory::engine::create_after(&project, &request, line, &chosen(after)).map_err(fail)
}

/// The user's judgement on an item waiting at QC.
#[server(QcVerdict, "/api")]
pub async fn qc_verdict(id: String, verdict: Verdict) -> Result<WorkItem, ServerFnError> {
    let verdict = match verdict {
        Verdict::Rework { note } if note.trim().is_empty() => {
            return Err(fail("Say what needs to change, so the line knows."))
        }
        Verdict::Scrap { reason } if reason.trim().is_empty() => {
            return Err(fail("Say why it is being scrapped, for the record."))
        }
        v => v,
    };
    crate::factory::engine::apply(
        &factory_core::WorkItemId::new(id),
        factory_core::flow::Event::Verdict(verdict),
    )
    .map_err(fail)
}

/// "Post comment" on an issue's decision at the gate after Design: posts the
/// comment (as the user edited it) on the issue, closes it if `close`, and
/// finishes the order without building. Returns the order.
#[server(AnswerIssue, "/api")]
pub async fn answer_issue(
    id: String,
    comment: String,
    close: bool,
) -> Result<WorkItem, ServerFnError> {
    crate::factory::engine::answer_issue(&factory_core::WorkItemId::new(id), &comment, close)
        .await
        .map_err(fail)
}

/// "Review" on the Pull requests screen: the pull request becomes a work
/// order on the PR review line. Returns it.
#[server(ReviewPullRequest, "/api")]
pub async fn review_pull_request(project: String, number: u64) -> Result<WorkItem, ServerFnError> {
    crate::factory::intake::review_pull_request(&factory_core::CityId::new(project), number)
        .await
        .map_err(fail)
}

/// "Take it in": a pull request, by its address, becomes a work order --
/// answering the comments on the user's own, reviewing (or re-reviewing)
/// anyone else's. Returns it.
#[server(TakePullRequest, "/api")]
pub async fn take_pull_request(url: String) -> Result<WorkItem, ServerFnError> {
    crate::factory::intake::take_pull_request(&url)
        .await
        .map_err(fail)
}

/// The gate after Design on feedback with nothing to build: post the
/// answers -- as edited, ticked or not -- and finish the order.
#[server(AnswerFeedback, "/api")]
pub async fn answer_feedback(
    id: String,
    plan: Vec<factory_core::CommentPlan>,
) -> Result<WorkItem, ServerFnError> {
    crate::factory::engine::answer_feedback(&factory_core::WorkItemId::new(id), plan)
        .await
        .map_err(fail)
}

/// Saves the user's edits to a feedback plan -- replies, ticks -- before he
/// approves it to be built or shipped.
#[server(EditFeedback, "/api")]
pub async fn edit_feedback(
    id: String,
    plan: Vec<factory_core::CommentPlan>,
) -> Result<WorkItem, ServerFnError> {
    crate::factory::engine::edit_feedback(&factory_core::WorkItemId::new(id), plan).map_err(fail)
}

/// "Fix these changes" on a pull request's review: the SAME order leaves
/// the PR review line for the one triage picks from the findings (a bug
/// fix, a change, a feature) and starts that line's work on the pull
/// request's branch; its Ship pushes there. Returns the order.
#[server(FixFindings, "/api")]
pub async fn fix_findings(id: String) -> Result<WorkItem, ServerFnError> {
    let id = factory_core::WorkItemId::new(id);
    let (item, findings) = review_and_findings(&id)?;
    let pr = item
        .external
        .clone()
        .filter(|e| e.key.starts_with("pr:"))
        .ok_or_else(|| fail("Only a pull request's review has findings to fix."))?;
    let body = format!("{}\n\n{}", findings.title.trim(), findings.body.trim());
    let line = crate::factory::intake::fix_line(&item.project, &pr, &item.title, &body).await;
    crate::factory::engine::apply(
        &id,
        factory_core::flow::Event::Verdict(Verdict::Reroute { line, note: body }),
    )
    .map_err(fail)
}

/// "File comments" on a pull request's review: files them on GitHub, marks
/// the review with what the pull request looked like, and closes it. A new
/// commit or comment after this brings it back through intake as a
/// re-review. Returns the review.
#[server(FileReview, "/api")]
pub async fn file_review(
    id: String,
    comments: Vec<factory_core::ReviewComment>,
    event: factory_core::ReviewEvent,
) -> Result<WorkItem, ServerFnError> {
    let id = factory_core::WorkItemId::new(id);
    let (item, _) = review_and_findings(&id)?;
    let run = item
        .run
        .clone()
        .ok_or_else(|| fail("This review has no run."))?;
    let url = crate::api::post_review_comments(run.to_string(), comments, event).await?;
    let number = item.external.as_ref().map(|e| e.number).unwrap_or(0);
    let root = project_root(&item.project)?;
    // What it looks like now, counting what was just filed. If GitHub cannot
    // be read, the review's own head stands in, and the next poll's count is
    // then "new" -- one extra re-review, rather than a missed one.
    let (head, count) = match crate::github::activity(&root, number).await {
        Ok(a) => a,
        Err(_) => {
            let head = crate::api::lock()?
                .plan(&run)
                .and_then(|p| {
                    p.workspace
                        .mode
                        .pull_request()
                        .map(|pr| pr.head_sha.clone())
                })
                .unwrap_or_default();
            (head, 0)
        }
    };
    crate::factory::engine::amend(&id, |i| {
        let mut next = i.clone();
        next.reviewed = Some(factory_core::ReviewedMark {
            head,
            comments: count,
            at: factory_core::Timestamp::now(),
            seen_only: false,
        });
        Some(next)
    })
    .map_err(fail)?;
    crate::factory::engine::apply(
        &id,
        factory_core::flow::Event::Verdict(Verdict::Close {
            note: format!(
                "Reviewed on GitHub: {url}. A new commit or comment brings it back for a re-review."
            ),
        }),
    )
    .map_err(fail)
}

/// "Seen, no action" on a work order about a pull request or issue: marks
/// it as it stands on GitHub now and closes it. A new commit or comment
/// brings it back through intake. Returns the order.
#[server(SetAsideItem, "/api")]
pub async fn set_aside_item(id: String) -> Result<WorkItem, ServerFnError> {
    let id = factory_core::WorkItemId::new(id);
    let item = crate::factory::engine::item(&id)
        .ok_or_else(|| fail("That work order is not in this factory."))?;
    let external = factory_core::actions::can_set_aside(&item)
        .cloned()
        .ok_or_else(|| fail(format!("{id} cannot be closed as seen where it is now.")))?;
    let mark = crate::factory::intake::seen_mark(&item.project, &external)
        .await
        .map_err(fail)?;
    crate::factory::engine::amend(&id, |i| {
        let mut next = i.clone();
        next.reviewed = Some(mark.clone());
        Some(next)
    })
    .map_err(fail)?;
    crate::factory::engine::apply(
        &id,
        factory_core::flow::Event::Verdict(Verdict::Close {
            note: crate::factory::intake::SEEN_NOTE.into(),
        }),
    )
    .map_err(fail)
}

/// A pull request's review item waiting at QC, and its findings.
#[cfg(feature = "ssr")]
fn review_and_findings(
    id: &factory_core::WorkItemId,
) -> Result<(WorkItem, factory_core::PullRequestReview), ServerFnError> {
    let item = crate::factory::engine::item(id)
        .ok_or_else(|| fail("That work order is not in this factory."))?;
    if !matches!(item.state, factory_core::ItemState::Waiting(_)) {
        return Err(fail(format!("{id} is not waiting for your judgement.")));
    }
    let findings = item
        .run
        .as_ref()
        .and_then(|r| crate::api::lock().ok()?.plan(r)?.pr_review.clone())
        .ok_or_else(|| fail("This review has no findings yet."))?;
    Ok((item, findings))
}

/// Moves an item in the queue, and returns every item, as the queue now stands.
#[server(MoveInQueue, "/api")]
pub async fn move_in_queue(
    id: String,
    motion: factory_core::queue::Move,
) -> Result<Vec<WorkItem>, ServerFnError> {
    crate::factory::engine::reorder(&factory_core::WorkItemId::new(id), motion).map_err(fail)?;
    Ok(crate::api::lock()?.items.clone())
}

/// Sets how many slots of `kind` the factory runs at once, and returns the
/// cap actually set (held inside its allowed range).
#[server(SetSlotCap, "/api")]
pub async fn set_slot_cap(
    kind: factory_core::work::SlotKind,
    n: usize,
) -> Result<usize, ServerFnError> {
    crate::factory::engine::set_most(kind, n).map_err(|e| fail(e.to_string()))
}

/// Pulls the cord on one item: whatever it is doing stops, and it waits.
#[server(StopItem, "/api")]
pub async fn stop_item(id: String, why: Option<String>) -> Result<WorkItem, ServerFnError> {
    let why = why
        .filter(|w| !w.trim().is_empty())
        .unwrap_or_else(|| "Stopped by you.".to_string());
    crate::factory::engine::apply(
        &factory_core::WorkItemId::new(id),
        factory_core::flow::Event::Stop {
            why,
            kind: factory_core::StopKind::Pulled,
        },
    )
    .map_err(fail)
}

/// Starts every named stopped item again, each at the stage it stopped in.
/// Returns the items that moved; one that would not resume is skipped, not fatal.
#[server(ResumeAll, "/api")]
pub async fn resume_all(ids: Vec<String>) -> Result<Vec<WorkItem>, ServerFnError> {
    let moved: Vec<WorkItem> = ids
        .into_iter()
        .filter_map(|id| {
            crate::factory::engine::apply(
                &factory_core::WorkItemId::new(id),
                factory_core::flow::Event::Resume,
            )
            .ok()
        })
        .collect();
    crate::factory::engine::nudge();
    Ok(moved)
}

/// Answers a stop with one of the remedies it offers (`stop::remedies`). The
/// kinds that ask for words -- an answer, a note, a reason -- refuse to go on
/// without them.
#[server(ApplyRemedy, "/api")]
pub async fn apply_remedy(
    id: String,
    kind: factory_core::RemedyKind,
    text: String,
) -> Result<WorkItem, ServerFnError> {
    let remedy = factory_core::flow::Event::Remedy(factory_core::Remedy::new(kind, text));
    let item =
        crate::factory::engine::apply(&factory_core::WorkItemId::new(id), remedy).map_err(fail)?;
    crate::factory::engine::nudge();
    Ok(item)
}

/// Sets how far one work order is walled off, whatever its line, its project or
/// its request would have it. Only the user's own page asks for this.
#[server(SetIsolation, "/api")]
pub async fn set_isolation(
    id: String,
    to: factory_core::Isolation,
) -> Result<WorkItem, ServerFnError> {
    let id = factory_core::WorkItemId::new(id);
    let item = crate::factory::engine::item(&id)
        .ok_or_else(|| fail("That work order is not in this factory."))?;
    if let Some(request) = item
        .from_request
        .as_ref()
        .filter(|_| item.state.is_settled())
    {
        crate::factory::intake::is_latest_order(request, &id).map_err(fail)?;
    }
    if to.is_isolated() {
        crate::namespaces::availability().map_err(|e| fail(e.to_string()))?;
    }
    crate::factory::engine::apply(&id, factory_core::flow::Event::Isolate { to }).map_err(fail)
}

/// Moves one work order to another line, keeping what is done. Only the user's
/// own page asks for this.
#[server(ChangeLine, "/api")]
pub async fn change_line(id: String, line: String) -> Result<WorkItem, ServerFnError> {
    let id = factory_core::WorkItemId::new(id);
    let item = crate::factory::engine::item(&id)
        .ok_or_else(|| fail("That work order is not in this factory."))?;
    // The line it is on may have been deleted since, and it may still stay.
    let line = if line == item.line.id {
        item.line
    } else {
        crate::factory::lines::find(&line).map_err(fail)?
    };
    crate::factory::engine::apply(&id, factory_core::flow::Event::ChangeLine { line }).map_err(fail)
}

/// The project default for a direct launch, without a line.
#[cfg(feature = "ssr")]
pub(crate) fn direct_isolation(
    k: &factory_core::Kingdom,
    project: &factory_core::CityId,
) -> Result<factory_core::Isolation, ServerFnError> {
    if k.city(project).is_none() {
        return Err(fail("No such project in this factory."));
    }
    if project.is_windows() {
        return Ok(factory_core::Isolation::Shared);
    }
    let choices =
        crate::profile::project_isolations(std::path::Path::new(&k.root)).map_err(fail)?;
    Ok(factory_core::Isolation::PROJECT_DEFAULT.for_project(choices.get(project).copied()))
}

#[server(ProjectDefault, "/api")]
pub async fn project_default(project: String) -> Result<factory_core::Isolation, ServerFnError> {
    let k = crate::api::lock()?;
    direct_isolation(&k, &factory_core::CityId::new(project))
}

#[server(SetProjectIsolation, "/api")]
pub async fn set_project_isolation(
    root: String,
    project: String,
    mode: Option<factory_core::Isolation>,
) -> Result<(), ServerFnError> {
    let k = crate::api::lock()?;
    let project = factory_core::CityId::new(project);
    if k.root != root || k.city(&project).is_none() {
        return Err(fail(
            "This project is no longer open. Refresh Plant and try again.",
        ));
    }
    if project.is_windows() {
        return Err(fail(factory_core::Isolation::WINDOWS_WHY));
    }
    crate::profile::save_project_isolation(std::path::Path::new(&k.root), project, mode)
        .map_err(fail)
}

/// How much testing each project wants, for the lines screen.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TestCoverages {
    /// The folder these projects are in, handed back with a change.
    pub root: String,
    pub projects: Vec<ProjectCoverage>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProjectCoverage {
    pub id: factory_core::CityId,
    pub name: String,
    pub coverage: factory_core::TestCoverage,
}

#[server(ProjectTestCoverages, "/api")]
pub async fn test_coverages() -> Result<TestCoverages, ServerFnError> {
    let k = crate::api::lock()?;
    let mut choices =
        crate::profile::test_coverages(std::path::Path::new(&k.root)).map_err(fail)?;
    Ok(TestCoverages {
        root: k.root.clone(),
        projects: k
            .cities
            .iter()
            .map(|c| ProjectCoverage {
                id: c.id.clone(),
                name: k.project_label(c),
                coverage: choices.remove(&c.id).unwrap_or_default(),
            })
            .collect(),
    })
}

/// Read by each stage as it starts, so it reaches orders already on the line.
#[server(SetTestCoverage, "/api")]
pub async fn set_test_coverage(
    root: String,
    project: String,
    coverage: factory_core::TestCoverage,
) -> Result<(), ServerFnError> {
    let k = crate::api::lock()?;
    let project = factory_core::CityId::new(project);
    if k.root != root || k.city(&project).is_none() {
        return Err(fail(
            "This project is no longer open. Refresh Lines and try again.",
        ));
    }
    crate::profile::save_test_coverage(std::path::Path::new(&k.root), project, coverage)
        .map_err(fail)
}

/// Which projects are on auto run, for the lines screen.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AutoRun {
    /// The folder these projects are in, handed back with a change.
    pub root: String,
    pub projects: Vec<AutoRunProject>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AutoRunProject {
    pub id: factory_core::CityId,
    pub name: String,
    pub on: bool,
}

#[server(AutoRunProjects, "/api")]
pub async fn auto_run_projects() -> Result<AutoRun, ServerFnError> {
    let k = crate::api::lock()?;
    let on = crate::profile::auto_run_projects(std::path::Path::new(&k.root)).map_err(fail)?;
    Ok(AutoRun {
        root: k.root.clone(),
        projects: k
            .cities
            .iter()
            .map(|c| AutoRunProject {
                id: c.id.clone(),
                name: k.project_label(c),
                on: on.contains(&c.id),
            })
            .collect(),
    })
}

/// Whether new requests in `project` pass triage, Design QC and Ship QC on
/// their own.
#[server(SetAutoRun, "/api")]
pub async fn set_auto_run(root: String, project: String, on: bool) -> Result<(), ServerFnError> {
    let k = crate::api::lock()?;
    let project = factory_core::CityId::new(project);
    if k.root != root || k.city(&project).is_none() {
        return Err(fail(
            "This project is no longer open. Refresh Lines and try again.",
        ));
    }
    crate::profile::save_auto_run(std::path::Path::new(&k.root), project, on).map_err(fail)
}

/// Global lines, project choices and actual live runs are distinct: a default
/// can change without any of the running work changing with it.
#[server(PlantStatusNow, "/api")]
pub async fn plant_status(project: String) -> Result<factory_core::PlantStatus, ServerFnError> {
    use factory_core::{LineIsolation, PlantStatus, ProjectIsolation, RunIsolation};
    let project = factory_core::ProjectFilter::from_query(&project);
    let mut projects = Vec::new();
    let mut runs = Vec::new();
    let root = {
        let k = crate::api::lock()?;
        let choices =
            crate::profile::project_isolations(std::path::Path::new(&k.root)).map_err(fail)?;
        for c in k.cities.iter().filter(|c| project.includes(&c.id)) {
            let choice = choices.get(&c.id).copied();
            let expected = if c.id.is_windows() {
                factory_core::Isolation::Shared
            } else {
                choice.unwrap_or(factory_core::Isolation::PROJECT_DEFAULT)
            };
            projects.push(ProjectIsolation {
                id: c.id.clone(),
                name: k.project_label(c),
                choice,
            });
            for p in k.plans_in(&c.id).filter(|p| p.is_live()) {
                let item = p.managed_by.as_ref().and_then(|id| k.item(id));
                if item.is_some_and(|i| i.state.is_settled() || i.run.as_ref() != Some(&p.id)) {
                    continue;
                }
                let reason = if p.isolation == expected {
                    None
                } else if let Some(i) = item {
                    let of_order = [i.isolation_choice, i.isolation].contains(&Some(p.isolation));
                    Some(if of_order {
                        i.isolation_reason().into()
                    } else {
                        format!("{} · saved settings", i.line.name)
                    })
                } else {
                    Some("Launch settings".into())
                };
                runs.push(RunIsolation {
                    project: k.project_label(c),
                    plan: p.id.clone(),
                    order: p.managed_by.clone(),
                    isolation: p.isolation,
                    reason,
                });
            }
        }
        k.root.clone()
    };
    let (found, _) = crate::factory::lines::all();
    let lines = found
        .into_iter()
        .map(|l| LineIsolation {
            line: l.name,
            isolation: l.isolation,
            ports: l.ports,
        })
        .collect();
    Ok(PlantStatus {
        machine: machine(),
        slots_used: crate::factory::engine::busy(&root, factory_core::work::SlotKind::Agent),
        slots_total: crate::factory::engine::most(factory_core::work::SlotKind::Agent),
        general_slots_used: crate::factory::engine::busy(
            &root,
            factory_core::work::SlotKind::General,
        ),
        general_slots_total: crate::factory::engine::most(factory_core::work::SlotKind::General),
        leases: crate::factory::leases::rows(),
        lines,
        namespaces_problem: crate::namespaces::availability()
            .err()
            .map(|e| e.to_string()),
        holding: crate::factory::engine::holding(&root),
        root,
        projects,
        runs,
    })
}

/// The machine's cores, load and memory, from `/proc`. Zeros where it cannot
/// be read, rather than an error: the rest of the plant is still worth seeing.
#[cfg(feature = "ssr")]
fn machine() -> factory_core::Machine {
    let mut m = factory_core::Machine {
        cpus: std::thread::available_parallelism().map_or(0, |n| n.get()),
        ..Default::default()
    };
    if let Ok(load) = std::fs::read_to_string("/proc/loadavg") {
        for (slot, v) in m.load.iter_mut().zip(load.split_whitespace()) {
            *slot = v.parse().unwrap_or(0.0);
        }
    }
    if let Ok(info) = std::fs::read_to_string("/proc/meminfo") {
        for line in info.lines() {
            let kb = || {
                line.split_whitespace()
                    .nth(1)
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0)
            };
            if line.starts_with("MemTotal:") {
                m.mem_total_kb = kb();
            } else if line.starts_with("MemAvailable:") {
                m.mem_available_kb = kb();
            }
        }
    }
    m
}

/// One saved check log for an item, by file name.
#[server(ItemLog, "/api")]
pub async fn item_log(id: String, name: String) -> Result<String, ServerFnError> {
    let root = std::path::PathBuf::from(&crate::api::lock()?.root);
    crate::factory::executors::read_log(&root, &factory_core::WorkItemId::new(id), &name)
        .ok_or_else(|| fail("There is no such log for that work order."))
}

// ---------------------------------------------------------------- intake --

#[cfg(feature = "ssr")]
fn request_id(id: String) -> factory_core::RequestId {
    factory_core::RequestId::new(id)
}

/// Every intake request, oldest first, and whether intake is switched on.
#[server(ListRequests, "/api")]
pub async fn list_requests() -> Result<(Vec<Request>, bool), ServerFnError> {
    let requests = crate::api::lock()?.requests.clone();
    Ok((requests, crate::factory::intake::is_on()))
}

/// The intake switch, and every configured source with how its last poll went.
#[server(IntakeStatus, "/api")]
pub async fn intake_status() -> Result<IntakeOverview, ServerFnError> {
    Ok(crate::factory::intake::overview())
}

/// Switches intake on or off. Off, nothing is polled or dispatched; triage
/// still runs, so what arrived is ready when it comes back on.
#[server(SetIntakeOn, "/api")]
pub async fn set_intake_on(on: bool) -> Result<(), ServerFnError> {
    crate::factory::intake::switch(on).map_err(fail)
}

/// Where the server is in updating itself.
#[server(GetUpdateStatus, "/api")]
pub async fn update_status() -> Result<factory_core::UpdateStatus, ServerFnError> {
    Ok(crate::self_update::status())
}

#[server(SetSelfUpdate, "/api")]
pub async fn set_self_update(on: bool) -> Result<(), ServerFnError> {
    crate::self_update::switch(on).map_err(|e| fail(e.to_string()))
}

/// Tries a failed update again.
#[server(RetryUpdate, "/api")]
pub async fn retry_update() -> Result<(), ServerFnError> {
    crate::self_update::check();
    Ok(())
}

/// Polls every source now rather than at the next interval.
#[server(PollSources, "/api")]
pub async fn poll_sources() -> Result<usize, ServerFnError> {
    crate::factory::intake::poll().await.map_err(fail)
}

/// The projects on GitHub whose issues no source reads.
#[server(UncoveredProjects, "/api")]
pub async fn uncovered_projects() -> Result<Vec<UncoveredProject>, ServerFnError> {
    Ok(crate::factory::intake::uncovered().await)
}

/// Adds a source for a project's GitHub issues to `sources.toml`.
#[server(TakeInIssues, "/api")]
pub async fn take_in_issues(project: String) -> Result<(), ServerFnError> {
    crate::factory::intake::take_in_issues(&factory_core::CityId::new(project))
        .await
        .map_err(fail)
}

/// An order for triage to route: the user's words, no line chosen. `after` is
/// what must finish before it starts.
#[server(SubmitRequest, "/api")]
pub async fn submit_request(
    project: String,
    text: String,
    after: Option<String>,
) -> Result<Request, ServerFnError> {
    let project = factory_core::CityId::new(project);
    project_root(&project)?;
    crate::factory::intake::order(&project, &text, &chosen(after)).map_err(fail)
}

/// Dispatch also confirms that an untrusted request may be worked.
#[server(name = DispatchRequest, prefix = "/api", input = server_fn::codec::Json)]
pub async fn dispatch_request(
    id: String,
    revision: usize,
    estimate: factory_core::intake::Estimate,
) -> Result<WorkItem, ServerFnError> {
    crate::factory::intake::confirm(&request_id(id), revision, estimate).map_err(fail)
}

#[server(DeclineRequest, "/api")]
pub async fn decline_request(id: String, reason: String) -> Result<Request, ServerFnError> {
    crate::factory::intake::decline(&request_id(id), &reason).map_err(fail)
}

/// "Seen, no action" on a request from GitHub: closes it, watched, so a new
/// commit or comment brings it back.
#[server(SetAsideRequest, "/api")]
pub async fn set_aside_request(id: String) -> Result<Request, ServerFnError> {
    crate::factory::intake::set_aside(&request_id(id))
        .await
        .map_err(fail)
}

/// The user says a request triage held as a repeat is not one.
#[server(OverruleDuplicate, "/api")]
pub async fn overrule_duplicate(id: String) -> Result<Request, ServerFnError> {
    crate::factory::intake::overrule_duplicate(&request_id(id)).map_err(fail)
}

/// The user has opened a request, so its duplicate badge can go.
#[server(MarkRequestRead, "/api")]
pub async fn mark_request_read(id: String) -> Result<(), ServerFnError> {
    crate::factory::intake::mark_read(&request_id(id)).map_err(fail)
}

/// Sends a request through triage again.
#[server(RetriageRequest, "/api")]
pub async fn retriage_request(id: String) -> Result<Request, ServerFnError> {
    crate::factory::intake::retriage(&request_id(id)).map_err(fail)
}

/// Scraps `item`, the work order a request became, and sends the request back to
/// the start of intake.
#[server(RestartRequest, "/api")]
pub async fn restart_request(id: String, item: String) -> Result<Request, ServerFnError> {
    let id = request_id(id);
    crate::factory::intake::is_latest_order(&id, &factory_core::WorkItemId::new(item))
        .map_err(fail)?;
    crate::factory::intake::restart(&id).await.map_err(fail)
}

/// Accepts every one of `ids` that is still waiting at QC, low risk and
/// green. Returns how many were accepted; anything that has changed since
/// the user looked is left for him.
#[server(AcceptBatch, "/api")]
pub async fn accept_batch(ids: Vec<String>) -> Result<usize, ServerFnError> {
    let mut accepted = 0;
    for id in ids {
        let id = factory_core::WorkItemId::new(id);
        let ok = crate::factory::engine::item(&id).is_some_and(|i| i.batch_acceptable());
        if ok
            && crate::factory::engine::apply(
                &id,
                factory_core::flow::Event::Verdict(Verdict::Accept),
            )
            .is_ok()
        {
            accepted += 1;
        }
    }
    Ok(accepted)
}

// ------------------------------------------------------ measure & improve --

/// A line as the lines screen shows it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LineCard {
    pub line: Pipeline,
    /// The file every project runs it from, as text.
    pub raw: String,
    /// Whether the user already has his own file for it.
    pub own_file: bool,
    pub in_flight: usize,
}

/// Reads a "YYYY-MM-DD" pair into a range, put right against today.
#[cfg(feature = "ssr")]
fn date_range(
    from: &str,
    to: &str,
    now: factory_core::Timestamp,
) -> Result<factory_core::range::DateRange, ServerFnError> {
    use factory_core::range::{day_of, parse_iso, DateRange};
    let read = |s: &str| parse_iso(s).ok_or_else(|| fail(format!("\"{s}\" is not a date.")));
    Ok(DateRange {
        from: read(from)?,
        to: read(to)?,
    }
    .clamp(day_of(now)))
}

/// Shared metrics snapshot for all tabs, including references to contributing orders.
#[server(FactoryInsights, "/api")]
pub async fn factory_insights(
    project: Option<String>,
    model: Option<String>,
    from: String,
    to: String,
) -> Result<factory_core::insights::Insights, ServerFnError> {
    use factory_core::insights::{Activity, Filter, ToolUse};
    use factory_core::{Entry, ToolOutcome};
    let k = crate::api::lock()?;
    let mut tools = Vec::new();
    let mut activity = Vec::new();
    for plan in &k.plans {
        let Some(item) = &plan.managed_by else {
            continue;
        };
        activity.extend(
            plan.transcript
                .iter()
                .filter_map(|e| Activity::of(item.as_str(), &plan.model, e)),
        );
        for entry in &plan.transcript {
            let Entry::Tool(t) = entry else { continue };
            let Some(outcome) = &t.outcome else { continue };
            let interrupted = outcome.is_interrupted();
            let (refused, result_bytes) = match outcome {
                ToolOutcome::Done { output, .. } => (false, output.len() as u64),
                ToolOutcome::Refused { reason } => (!interrupted, reason.len() as u64),
            };
            tools.push(ToolUse {
                item: item.to_string(),
                tool: t.tool.clone(),
                model: t.model.clone().unwrap_or_else(|| plan.model.clone()),
                at: t.at,
                ms: t.at.zip(t.settled_at).map(|(a, b)| (b.0 - a.0).max(0)),
                refused,
                interrupted,
                result_bytes,
            });
        }
    }
    let now = factory_core::Timestamp::now().ok_or_else(|| fail("The clock is unreadable."))?;
    let range = date_range(&from, &to, now)?;
    Ok(factory_core::insights::compute_between(
        &k.items,
        &tools,
        &activity,
        range.start(),
        range.end(now),
        range.days(),
        &Filter { project, model },
    ))
}

/// Every line, for the lines screen. Lines are global: one set for all projects.
#[server(LineCards, "/api")]
pub async fn line_cards() -> Result<(Vec<LineCard>, Vec<String>), ServerFnError> {
    let items = crate::api::lock()?.items.clone();
    let (lines, errors) = crate::factory::lines::all();
    let cards = lines
        .into_iter()
        .map(|line| LineCard {
            raw: crate::factory::lines::raw(&line.id).unwrap_or_default(),
            own_file: crate::factory::lines::own_file(&line.id).exists(),
            in_flight: items
                .iter()
                .filter(|i| i.line.id == line.id && !i.state.is_settled())
                .count(),
            line,
        })
        .collect();
    Ok((cards, errors.iter().map(|e| e.to_string()).collect()))
}

/// Sets fields of a line, by key. See `lines::set_fields`.
#[server(SetLineFields, "/api")]
pub async fn set_line_fields(
    line: String,
    edits: Vec<(String, String)>,
) -> Result<Pipeline, ServerFnError> {
    let edits: Vec<(&str, &str)> = edits
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    crate::factory::lines::set_fields(&line, &edits).map_err(fail)
}

/// Replaces the user's line file with `text`, if it reads as a line.
#[server(SaveLineRaw, "/api")]
pub async fn save_line_raw(line: String, text: String) -> Result<Pipeline, ServerFnError> {
    Pipeline::from_toml(
        &line,
        &format!("{line}.toml"),
        &text,
        factory_core::LineOrigin::default(),
    )
    .map_err(|e| fail(e.to_string()))?;
    crate::factory::lines::write_raw(&line, &text).map_err(fail)
}

/// Sets the model one station of a line runs on; empty for the default.
#[server(SetStageModel, "/api")]
pub async fn set_stage_model(
    line: String,
    stage: usize,
    model: String,
) -> Result<Pipeline, ServerFnError> {
    crate::factory::lines::set_stage_model(&line, stage, model.trim()).map_err(fail)
}

/// Sets how hard one station's model reasons; `None` for the model's default.
#[server(SetStageEffort, "/api")]
pub async fn set_stage_effort(
    line: String,
    stage: usize,
    effort: Option<factory_core::ModelEffort>,
) -> Result<Pipeline, ServerFnError> {
    crate::factory::lines::set_stage_effort(&line, stage, effort).map_err(fail)
}

/// One kind of agent stage's default model, for the lines screen.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StageDefault {
    pub kind: factory_core::StageKind,
    /// The effective model, including any station override.
    pub model: String,
    /// The model inherited without this station's override.
    pub inherited: String,
    /// Whether the inherited model is a valid explicit preference.
    pub from_profile: bool,
    /// The user's own choice, if he made one.
    pub chosen: Option<String>,
    /// The station's reasoning override, if any.
    pub effort: Option<factory_core::ModelEffort>,
}

/// The agent stage kinds a model can be chosen for, in line order.
#[cfg(feature = "ssr")]
pub const MODEL_STAGE_KINDS: [factory_core::StageKind; 6] = [
    factory_core::StageKind::Triage,
    factory_core::StageKind::Reproduce,
    factory_core::StageKind::Spec,
    factory_core::StageKind::Build,
    factory_core::StageKind::Integrate,
    factory_core::StageKind::Review,
];

/// The model each agent stage kind gets when a line names none, for the
/// lines screen to show and edit.
#[server(StageDefaults, "/api")]
pub async fn stage_defaults() -> Result<Vec<StageDefault>, ServerFnError> {
    use crate::llm::catalogue::{catalogue, run_choice, stage_choice};
    let catalogue = catalogue().await;
    let settings = crate::profile::settings();
    let mut base = settings.clone();
    base.stage_models.clear();
    let run = run_choice(&catalogue, &base);
    let from_profile = base.model.as_deref() == Some(&run.model);
    Ok(MODEL_STAGE_KINDS
        .into_iter()
        .map(|kind| {
            let stage = factory_core::Stage::of(kind);
            StageDefault {
                kind,
                model: stage_choice(&catalogue, &settings, &stage, None).model,
                inherited: stage_choice(&catalogue, &base, &stage, None).model,
                from_profile,
                chosen: settings.stage_model(kind).map(str::to_string),
                effort: settings.stage_effort(kind),
            }
        })
        .collect())
}

/// Sets the user's default model for a kind of agent stage; empty returns it
/// to the inherited default.
#[server(SetStageDefault, "/api")]
pub async fn set_stage_default(
    kind: factory_core::StageKind,
    model: String,
) -> Result<(), ServerFnError> {
    if !MODEL_STAGE_KINDS.contains(&kind) {
        return Err(ServerFnError::new(format!(
            "{} does not run on a model",
            kind.label()
        )));
    }
    crate::profile::remember_stage_model(kind, Some(model)).map_err(|e| fail(e.to_string()))
}

/// Clear both overrides in one settings write so neither restores the other.
#[server(ResetStageDefault, "/api")]
pub async fn reset_stage_default(kind: factory_core::StageKind) -> Result<(), ServerFnError> {
    let mut settings = crate::profile::settings();
    settings.stage_models.remove(kind.key());
    settings.stage_efforts.remove(kind.key());
    crate::profile::save_settings(&settings).map_err(|e| fail(e.to_string()))
}

/// Sets the reasoning level for a kind of agent stage; `None` to inherit.
#[server(SetStageDefaultEffort, "/api")]
pub async fn set_stage_default_effort(
    kind: factory_core::StageKind,
    effort: Option<factory_core::ModelEffort>,
) -> Result<(), ServerFnError> {
    if !MODEL_STAGE_KINDS.contains(&kind) {
        return Err(ServerFnError::new(format!(
            "{} does not run on a model",
            kind.label()
        )));
    }
    crate::profile::remember_stage_effort(kind, effort).map_err(|e| fail(e.to_string()))
}

/// The user saying shipped work was wrong after all.
#[server(ReportEscape, "/api")]
pub async fn report_escape(id: String, signal: String) -> Result<WorkItem, ServerFnError> {
    crate::factory::watch::escape(&factory_core::WorkItemId::new(id), &signal).map_err(fail)
}

/// Whether "Ask Copilot" is offered on `item`: only while its finished work
/// waits for the user's verdict, so it never opens on a retired worktree.
pub fn can_discuss(item: &WorkItem) -> bool {
    item.run.is_some() && matches!(&item.state, factory_core::ItemState::Waiting(g) if !g.before)
}

/// A tool is identified by its owning run and call. Stations run one check
/// per work order at a time; its start stamp identifies the invocation.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum OutputSource {
    Tool(String, String),
    Check(i64),
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ActiveCommand {
    pub source: OutputSource,
    pub label: String,
    pub started: i64,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ConsoleOutput {
    pub text: String,
    pub running: bool,
    pub quiet_ms: Option<i64>,
}

/// A background job can still be running long after its tool call returned.
/// Discover it independently of the browser's current history window.
#[server(ActiveCommands, "/api")]
pub async fn active_commands(item: String) -> Result<Vec<ActiveCommand>, ServerFnError> {
    let item = factory_core::WorkItemId::new(item);
    let jobs = crate::tools::bash::running_calls();
    let k = crate::api::lock()?;
    let mut active = Vec::new();
    for (plan, call) in jobs {
        if k.managing_item(&plan).as_ref() != Some(&item) {
            continue;
        }
        let Some(p) = k.plan(&plan) else { continue };
        let Some(t) = p.transcript.iter().rev().find_map(|e| match e {
            factory_core::Entry::Tool(t) if t.id == call => Some(t),
            _ => None,
        }) else {
            continue;
        };
        let who = if p.spawned_by.is_some() {
            format!("helper: {}", p.title)
        } else {
            "agent".into()
        };
        active.push(ActiveCommand {
            source: OutputSource::Tool(plan.to_string(), call),
            label: format!(
                "{who} · {}",
                factory_core::describe_action(&t.tool, &t.input)
            ),
            started: t.at.map_or(0, |at| at.0),
        });
    }
    if let Some(r) = k
        .items
        .iter()
        .find(|i| i.id == item)
        .and_then(|i| i.running.as_ref())
    {
        if crate::factory::console::preview(&item, r.started).is_some() {
            active.push(ActiveCommand {
                source: OutputSource::Check(r.started),
                label: format!("factory · {}: {}", r.label, r.cmd),
                started: r.started,
            });
        }
    }
    active.sort_by_key(|c| std::cmp::Reverse(c.started));
    Ok(active)
}

/// Only read a command or a saved result that belongs to this work order.
/// `None` means the preview is gone for good, unlike a failed request.
#[server(name = ToolOutput, prefix = "/api", input = server_fn::codec::Json)]
pub async fn tool_output(
    item: String,
    source: OutputSource,
    live: bool,
) -> Result<Option<ConsoleOutput>, ServerFnError> {
    let item = factory_core::WorkItemId::new(item);
    let k = crate::api::lock()?;
    let unknown = || {
        if live {
            Ok(None)
        } else {
            Err(fail("That action is not part of this work order."))
        }
    };
    match source {
        OutputSource::Check(started) => {
            let Some(i) = k.items.iter().find(|i| i.id == item) else {
                return unknown();
            };
            let running = i.running.as_ref().is_some_and(|r| r.started == started);
            if !running && !i.commands.iter().any(|r| r.started == started) {
                return unknown();
            }
            drop(k);
            Ok(crate::factory::console::preview(&item, started)
                .map(|preview| preview.lock().unwrap().snapshot(running)))
        }
        OutputSource::Tool(plan, call) => {
            let plan = factory_core::PlanId::new(plan);
            if k.managing_item(&plan).as_ref() != Some(&item) {
                return unknown();
            }
            let Some(t) = k.plan(&plan).and_then(|p| {
                p.transcript.iter().rev().find_map(|e| match e {
                    factory_core::Entry::Tool(t) if t.id == call => Some(t),
                    _ => None,
                })
            }) else {
                return unknown();
            };
            if live {
                drop(k);
                return Ok(crate::tools::bash::live_output(&plan, &call));
            }
            Ok(Some(ConsoleOutput {
                text: t.report().into(),
                running: t.outcome.is_none(),
                quiet_ms: None,
            }))
        }
    }
}

#[cfg(all(test, feature = "ssr"))]
mod tests {
    use super::*;
    use factory_core::{CityId, Isolation, ModelChoice, Plan, PlanId, Speaker, Workspace};

    #[tokio::test]
    async fn an_orders_logs_are_sent_whole_and_only_its_own() {
        let _gate = crate::api::tests::GLOBAL_KINGDOM.lock().await;
        let a_run = |id: &str, order: &str| {
            let mut run = Plan::opened(
                PlanId::new(id),
                CityId::new("c1"),
                "do it",
                &ModelChoice::new("mock", None),
                Workspace::in_place("/dev/testburg"),
                Isolation::Shared,
            );
            run.managed_by = Some(factory_core::WorkItemId::new(order));
            run.say(Speaker::Assistant, "done");
            run
        };
        let mine = a_run("runs-mine", "WO-9001");
        let helper = Plan::spawned(PlanId::new("runs-helper"), &mine, "c", "look");
        let other = a_run("runs-other", "WO-9002");
        {
            let mut k = crate::api::lock().unwrap();
            for p in [&mine, &helper, &other] {
                k.insert(p.clone());
            }
        }

        let all = order_runs("WO-9001".into(), None).await.unwrap();
        let one = order_runs(
            "WO-9001".into(),
            Some(vec![helper.id.clone(), other.id.clone()]),
        )
        .await
        .unwrap();
        crate::api::lock()
            .unwrap()
            .plans
            .retain(|p| !p.id.as_str().starts_with("runs-"));

        let ids = |runs: &[Plan]| runs.iter().map(|p| p.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&all), [mine.id.clone(), helper.id.clone()]);
        assert_eq!(all[0].transcript, mine.transcript);
        assert!(all.iter().all(|p| !p.log_omitted));
        assert_eq!(ids(&one), [helper.id]);
    }
}
