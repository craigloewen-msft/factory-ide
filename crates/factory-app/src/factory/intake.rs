//! Intake: requests arriving, being triaged, and going onto lines.
//!
//! A request comes from a source -- a GitHub issue query, the pull requests
//! whose review was asked of the user, or an order typed into the factory --
//! and is kept, one JSON file each, beside the items. Triage is one tool-less
//! model call that answers with a [`TriageReport`]; `factory_core::intake::
//! decide` then says whether the request goes straight to its line or waits
//! for the user. Nothing here changes code or writes to GitHub: the most a
//! request can do is become a work item, and only on a line the factory has.
//!
//! The intake switch (`Settings::intake_paused`) stops polling and dispatch,
//! not triage: switched off, cleared requests from sources wait as `Ready`.
//! An order the user typed is dispatched whatever the switch says.
//!
//! An item that stops on a problem files a request too ([`investigate`]): a
//! second item, on the `investigate` line, finds out what is behind the stop.

use super::{engine, lines};
use crate::api::lock;
use crate::github;
use crate::llm::{Brief, Budget, CityBrief, Reply, SystemPrompt};
use crate::tools::runs_the_factory;
use factory_core::dependency::{self, Dependency};
use factory_core::intake::{
    decide, decide_investigation, decide_on_auto_run, Decision, DispatchReceipt, Estimate,
    IntakeAction, InvestigatedStop,
};
use factory_core::risk::{assess, RiskSignals};
use factory_core::{
    CityId, External, ExternalKind, IntakeOverview, ModelChoice, Pipeline, PlanId, Request,
    RequestId, RequestState, Size, SourceCard, SourceKind, SourceSpec, SourcesFile, Speaker,
    Timestamp, TriageReport, Trust, Turn, UncoveredProject, WorkItem, WorkItemId,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// How many requests are triaged at once.
const MOST_TRIAGING: usize = 2;

/// How often sources are polled when `sources.toml` does not say.
const POLL_DEFAULT: Duration = Duration::from_secs(300);

/// The fewest seconds between polls, whatever `sources.toml` says.
const POLL_FLOOR: u64 = 30;

/// The line an order with no other indication goes to.
const DEFAULT_LINE: &str = "bug-fix";

#[derive(Default)]
struct Desk {
    /// Requests being triaged now, by factory root.
    triaging: HashSet<(String, RequestId)>,
    /// Sources being polled now.
    polling: bool,
    last_poll: Option<Instant>,
    /// What each source's last poll found, by source name.
    polls: HashMap<String, PollStatus>,
}

#[derive(Default, Clone)]
struct PollStatus {
    at: Option<Timestamp>,
    trouble: Option<String>,
}

fn desk() -> MutexGuard<'static, Desk> {
    static DESK: OnceLock<Mutex<Desk>> = OnceLock::new();
    DESK.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------- storage --

fn requests_dir(root: &Path) -> PathBuf {
    crate::profile::kingdom_dir(root).join("requests")
}

pub fn save(root: &Path, request: &Request) -> std::io::Result<()> {
    let dir = requests_dir(root);
    std::fs::create_dir_all(&dir)?;
    let body = serde_json::to_vec_pretty(request)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp = dir.join(format!(".{}.tmp", request.id.as_str()));
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, dir.join(format!("{}.json", request.id.as_str())))
}

/// Every request recorded for the factory at `root`, oldest first.
pub fn load(root: &Path, items: &[WorkItem]) -> Vec<Request> {
    let Ok(entries) = std::fs::read_dir(requests_dir(root)) else {
        return Vec::new();
    };
    let mut requests: Vec<Request> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| {
            let text = std::fs::read_to_string(&p).ok()?;
            match serde_json::from_str::<Request>(&text) {
                Ok(mut r) => {
                    // Older failed assessments had no suggestion to review.
                    if r.triage.is_none()
                        && matches!(
                            r.state,
                            RequestState::NeedsYou { .. } | RequestState::Duplicate { .. }
                        )
                    {
                        r.triage = Some(fallback(&r, &lines::all().0));
                    }
                    move_off_removed_line(&mut r);
                    Some(r)
                }
                Err(e) => {
                    leptos::logging::warn!("skipping unreadable request {}: {e}", p.display());
                    None
                }
            }
        })
        .collect();
    // An order can outlive a failed request write. Repair before the engine
    // sees a stale Ready request, even if its file is still unwritable.
    let receipts: HashMap<_, _> = items
        .iter()
        .filter_map(|item| {
            let receipt = item.dispatch_receipt.as_deref()?;
            Some((item.from_request.as_ref()?, (item, receipt)))
        })
        .collect();
    for r in &mut requests {
        let Some(&(item, receipt)) = receipts.get(&r.id) else {
            continue;
        };
        if (r.state.is_open() || matches!(r.state, RequestState::Duplicate { .. }))
            && r.decisions.len() == receipt.revision
            && r.project == item.project
        {
            record_dispatch(root, r, item, receipt);
        }
    }
    requests.sort_by_key(Request::number);
    requests
}

/// The built-in `change` line was folded into `feature`. A request still to be
/// decided that suggests it would otherwise make the user pick a line again.
/// A line of the user's own called `change` is left alone.
fn move_off_removed_line(r: &mut Request) {
    if !r.state.is_open() && !matches!(r.state, RequestState::Duplicate { .. }) {
        return;
    }
    if let Some(t) = r.triage.as_mut().filter(|t| t.line == "change") {
        if !lines::own_file("change").exists() {
            t.line = "feature".into();
        }
    }
}

fn next_number(requests: &[Request]) -> u64 {
    requests.iter().map(Request::number).max().unwrap_or(0) + 1
}

/// Changes one request under the lock, saves it, and returns it.
fn change(
    id: &RequestId,
    f: impl FnOnce(&mut Request) -> Result<(), String>,
) -> Result<Request, String> {
    edit(id, |r| {
        f(r)?;
        r.updated_at = Timestamp::now();
        Ok(())
    })
}

/// [`change`] without the new `updated_at`, for what is not news about the
/// request. Writes nothing when nothing changed.
fn edit(
    id: &RequestId,
    f: impl FnOnce(&mut Request) -> Result<(), String>,
) -> Result<Request, String> {
    let mut k = lock().map_err(|e| e.to_string())?;
    let root = PathBuf::from(&k.root);
    let request = k
        .requests
        .iter_mut()
        .find(|r| &r.id == id)
        .ok_or_else(|| format!("{} is not in this factory.", id.as_str()))?;
    let mut saved = request.clone();
    f(&mut saved)?;
    if saved == *request {
        return Ok(saved);
    }
    save(&root, &saved).map_err(|e| format!("Could not record {}: {e}", id.as_str()))?;
    *request = saved.clone();
    Ok(saved)
}

/// The user has opened this request, so it is no longer an unread duplicate.
pub fn mark_read(id: &RequestId) -> Result<(), String> {
    edit(id, |r| {
        r.unread = false;
        Ok(())
    })
    .map(|_| ())
}

pub fn request(id: &RequestId) -> Option<Request> {
    lock().ok()?.request(id).cloned()
}

// --------------------------------------------------------------- settings --

pub fn sources_path() -> PathBuf {
    crate::profile::home().join("sources.toml")
}

/// What `sources.toml` says until there is one: every open pull request is taken
/// in for review, so they arrive without any setup.
const DEFAULT_SOURCES: &str = "[[source]]\nname = \"Pull requests\"\nkind = \"pull-requests\"\n";

fn sources_text() -> Result<String, String> {
    match std::fs::read_to_string(sources_path()) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(DEFAULT_SOURCES.into()),
        Err(e) => Err(format!("Could not read {}: {e}", sources_path().display())),
    }
}

/// The user's `sources.toml`.
pub fn sources() -> Result<SourcesFile, String> {
    SourcesFile::parse(&sources_text()?)
}

/// Whether some source reads `project`'s issues. One he has switched off
/// counts: he has already decided about that project.
fn reads_issues(file: &SourcesFile, project: &str) -> bool {
    file.sources
        .iter()
        .any(|s| s.kind == SourceKind::GithubIssues && s.covers(project))
}

/// The projects on GitHub whose issues no source reads, so nothing filed there
/// arrives. Empty when `sources.toml` cannot be read; [`overview`] says why.
pub async fn uncovered() -> Vec<UncoveredProject> {
    let Ok(file) = sources() else {
        return Vec::new();
    };
    let projects: Vec<(CityId, String, PathBuf)> = {
        let Ok(k) = lock() else {
            return Vec::new();
        };
        k.cities
            .iter()
            .filter(|c| !reads_issues(&file, &c.name))
            .map(|c| (c.id.clone(), c.name.clone(), c.checkout(&k.root)))
            .filter(|(_, _, path)| path.join(".git").exists())
            .collect()
    };
    let mut found = Vec::new();
    for (id, name, path) in projects {
        // Asked first: `gh` fails on a project that is not on GitHub, and that
        // is not news.
        if github::names_github(&path).await {
            found.push(UncoveredProject {
                id,
                name,
                repository: github::repository(&path).await,
            });
        }
    }
    found
}

/// Adds a source for `project`'s issues to `sources.toml`, and polls soon. The
/// rest of the file, comments included, stays as the user wrote it.
pub async fn take_in_issues(project: &CityId) -> Result<(), String> {
    let (name, path) = {
        let k = lock().map_err(|e| e.to_string())?;
        let city = k.city(project).ok_or("No such project in this factory.")?;
        (city.name.clone(), city.checkout(&k.root))
    };
    let repository = github::repository(&path).await?;
    {
        // Held across the read and the write, so two presses cannot lose one.
        let mut d = desk();
        let text = sources_text()?;
        let file = sources_path();
        let refused = |e: String| format!("{} was not changed: {e}", file.display());
        if reads_issues(&SourcesFile::parse(&text).map_err(refused)?, &name) {
            return Ok(());
        }
        let quoted = |s: &str| toml_edit::value(s).to_string();
        let text = format!(
            "{}\n\n# ---- {name} ({repository})\n[[source]]\nname = {}\nkind = \
             \"github-issues\"\nprojects = [{}]\nenabled = true\n",
            text.trim_end(),
            quoted(&format!("{name} issues")),
            quoted(&name),
        );
        SourcesFile::parse(&text).map_err(refused)?;
        let write = || {
            let tmp = file.with_file_name(".sources.toml.tmp");
            std::fs::create_dir_all(crate::profile::home())?;
            std::fs::write(&tmp, text.trim_start())?;
            std::fs::rename(&tmp, &file)
        };
        write().map_err(|e: std::io::Error| refused(e.to_string()))?;
        d.last_poll = None;
    }
    engine::nudge();
    Ok(())
}

pub fn is_on() -> bool {
    !crate::profile::settings().intake_paused
}

pub fn switch(on: bool) -> Result<(), String> {
    let mut settings = crate::profile::settings();
    settings.intake_paused = !on;
    crate::profile::save_settings(&settings).map_err(|e| e.to_string())?;
    if on {
        desk().last_poll = None;
        engine::nudge();
    }
    Ok(())
}

pub fn overview() -> IntakeOverview {
    let (file, trouble) = match sources() {
        Ok(f) => (f, None),
        Err(e) => (SourcesFile::default(), Some(e)),
    };
    let received: HashMap<String, usize> = lock()
        .map(|k| {
            let mut counts = HashMap::new();
            for r in &k.requests {
                *counts.entry(r.source.clone()).or_insert(0) += 1;
            }
            counts
        })
        .unwrap_or_default();
    let polls = desk().polls.clone();
    IntakeOverview {
        on: is_on(),
        file: sources_path().display().to_string(),
        trouble,
        sources: file
            .sources
            .iter()
            .map(|s| {
                let poll = polls.get(&s.name).cloned().unwrap_or_default();
                SourceCard {
                    name: s.name.clone(),
                    kind: s.kind,
                    projects: s.projects.clone(),
                    labels: s.labels.clone(),
                    advisories: s.reads_advisories(),
                    line: s.line().map(str::to_string),
                    trust: s.trust(),
                    enabled: s.enabled,
                    last_polled: poll.at,
                    trouble: poll.trouble,
                    received: received.get(&s.name).copied().unwrap_or(0),
                }
            })
            .collect(),
    }
}

// ---------------------------------------------------------------- arrival --

/// What a source hands intake.
pub struct Arrival {
    pub project: CityId,
    pub source: String,
    pub kind: SourceKind,
    pub trust: Trust,
    pub line_hint: Option<String>,
    pub title: String,
    pub body: String,
    pub author: Option<String>,
    pub labels: Vec<String>,
    pub external: Option<External>,
    /// The pull request the work is a fix for, if any.
    pub fixes: Option<External>,
    /// The head a pull request was last reviewed at, for a re-review.
    pub since: Option<String>,
    /// The work order whose agent filed it, if one did.
    pub filed_by: Option<WorkItemId>,
    /// The stop it asks about, for an investigation.
    pub investigates: Option<InvestigatedStop>,
    /// What must finish before the order it becomes starts.
    pub depends_on: Vec<Dependency>,
    /// When it was filed on GitHub, for one a source read there.
    pub filed_at: Option<Timestamp>,
}

/// Records a new request for triage. `None` when it is already recorded --
/// the same issue or pull request seen on an earlier poll.
pub fn receive(arrival: Arrival) -> Result<Option<Request>, String> {
    let mut k = lock().map_err(|e| e.to_string())?;
    let request = receive_locked(&mut k, arrival)?;
    drop(k);
    if request.is_some() {
        engine::nudge();
    }
    Ok(request)
}

/// [`receive`] for a caller already holding the lock, who nudges the engine.
fn receive_locked(
    k: &mut factory_core::Kingdom,
    arrival: Arrival,
) -> Result<Option<Request>, String> {
    let title = arrival.title.trim().to_string();
    if title.is_empty() && arrival.body.trim().is_empty() {
        return Err("A request cannot be empty.".into());
    }
    if k.city(&arrival.project).is_none() {
        return Err("No such project in this factory.".into());
    }
    if let Some(ext) = &arrival.external {
        if k.requests.iter().any(|r| {
            r.project == arrival.project && r.external.as_ref().is_some_and(|e| e.key == ext.key)
        }) {
            return Ok(None);
        }
    }
    let root = PathBuf::from(&k.root);
    let at = Timestamp::now();
    let request = Request {
        id: RequestId::numbered(next_number(&k.requests)),
        project: arrival.project,
        source: arrival.source,
        kind: arrival.kind,
        external: arrival.external,
        title: if title.is_empty() {
            factory_core::title_from_prompt(&arrival.body)
        } else {
            title
        },
        body: arrival.body,
        author: arrival.author,
        labels: arrival.labels,
        trust: arrival.trust,
        line_hint: arrival.line_hint,
        fixes: arrival.fixes,
        since: arrival.since,
        filed_by: arrival.filed_by,
        investigates: arrival.investigates,
        depends_on: arrival.depends_on,
        isolation_choice: None,
        state: RequestState::Triaging,
        triage: None,
        decisions: Vec::new(),
        passed_by_auto_run: None,
        confirmed: false,
        not_duplicate_of: Vec::new(),
        unread: false,
        trouble: None,
        filed_at: arrival.filed_at,
        received_at: at,
        updated_at: at,
    };
    save(&root, &request).map_err(|e| format!("Could not record the request: {e}"))?;
    k.requests.push(request.clone());
    Ok(Some(request))
}

/// How many requests about the factory one work order may file.
const MOST_FILED: usize = 3;

/// How many requests about its own project one work order may file. More than
/// about the factory, because here the user asked for them.
const MOST_FILED_HERE: usize = 10;

/// The project a run may file requests about the factory on: the first one on
/// the floor that is a checkout of the factory. `None` when there is none, when
/// the run is not a work order's own, or when it already works on the factory --
/// there, each filed order could file more without end.
pub fn factory_project_for(run: &PlanId) -> Option<CityId> {
    let (own, projects) = {
        let k = lock().ok()?;
        let item = k.plan(run)?.managed_by.clone()?;
        let projects: Vec<(CityId, PathBuf)> = k
            .cities
            .iter()
            .map(|c| (c.id.clone(), c.checkout(&k.root)))
            .collect();
        (k.item(&item)?.project.clone(), projects)
    };
    if projects
        .iter()
        .any(|(id, p)| *id == own && runs_the_factory(p))
    {
        return None;
    }
    projects
        .into_iter()
        .find(|(_, p)| runs_the_factory(p))
        .map(|(id, _)| id)
}

/// The project a run may file requests about its own work on: the one it is
/// working on. `None` when the run is not a work order's own, or when an agent,
/// a stop or a failed update filed that order -- otherwise filed work could file
/// more without end.
pub fn own_project_for(run: &PlanId) -> Option<CityId> {
    let k = lock().ok()?;
    let item = k.item(k.plan(run)?.managed_by.as_ref()?)?;
    let not_asked_for = item.from_request.as_ref().is_some_and(|id| {
        k.request(id)
            .is_none_or(|r| r.kind == SourceKind::AgentReport)
    });
    (!not_asked_for).then(|| item.project.clone())
}

/// Whether `project` is a checkout of the factory. Reads the disk, so never
/// call it holding the factory's lock.
pub(super) fn is_the_factory(project: &CityId) -> bool {
    engine::project_root(project).is_some_and(|p| runs_the_factory(&p))
}

/// What a request filed because an update failed says it came from.
const FAILED_UPDATES: &str = "Failed updates";

/// How many failed updates in a row are filed before it is left to the user.
const MOST_FAILED_UPDATES: usize = 2;

/// Files a request to fix `commit`, which this server could not update itself
/// to, on the project at `source`. One at a time: while a fix is on its way,
/// another failure is most likely the same one. `None` when nothing was filed.
///
/// Only what was filed since the running build was begun counts. An update that
/// succeeds ends a row of failures, and none fails while it is being built; the
/// user restarting the server ends one too.
pub(crate) fn file_failed_update(
    source: &Path,
    commit: &str,
    why: &str,
) -> Result<Option<RequestId>, String> {
    let since = running_since();
    let projects: Vec<(CityId, PathBuf)> = {
        let k = lock().map_err(|e| e.to_string())?;
        k.cities
            .iter()
            .map(|c| (c.id.clone(), c.checkout(&k.root)))
            .collect()
    };
    let Some((project, _)) = projects
        .into_iter()
        .find(|(_, p)| p.canonicalize().is_ok_and(|p| p == source))
    else {
        return Ok(None);
    };
    let mut k = lock().map_err(|e| e.to_string())?;
    let filed: Vec<&Request> = k
        .requests
        .iter()
        .filter(|r| r.source == FAILED_UPDATES && r.project == project && r.received_at >= since)
        .collect();
    // Still being fixed, or turned down by the user.
    let unfinished = filed.iter().any(|r| {
        !matches!(
            dependency::standing(&Dependency::on(r.id.as_str()), &k.items, &k.requests, None),
            dependency::Standing::Met { .. }
        )
    });
    if unfinished || filed.len() >= MOST_FAILED_UPDATES {
        return Ok(None);
    }
    let short: String = commit.chars().take(8).collect();
    let request = receive_locked(
        &mut k,
        Arrival {
            project,
            source: FAILED_UPDATES.into(),
            kind: SourceKind::AgentReport,
            trust: Trust::Trusted,
            line_hint: Some(DEFAULT_LINE.into()),
            title: format!("The factory cannot update itself to {short}"),
            body: format!(
                "What happened:\nCommit {commit} landed, and the running factory could not \
                 replace itself with a build of it. The version before it is still running, so \
                 nothing that landed since is in use.\n\n\
                 What was needed instead:\nThe latest commit builds with `cargo leptos build`, \
                 starts, and serves its page.\n\nEvidence:\n{why}"
            ),
            author: None,
            labels: Vec::new(),
            external: None,
            fixes: None,
            since: None,
            filed_by: None,
            investigates: None,
            depends_on: Vec::new(),
            filed_at: None,
        },
    )?;
    drop(k);
    engine::nudge();
    Ok(request.map(|r| r.id))
}

/// Takes in a request about the factory from the agent on `run`.
pub fn file_from_run(run: &PlanId, title: &str, body: &str) -> Result<RequestId, String> {
    let project = factory_project_for(run).ok_or(
        "Requests about the factory cannot be filed from here. Say what you found in your \
         report instead.",
    )?;
    file_on(project, MOST_FILED, run, title, body)
}

/// Takes in a request about the project the agent on `run` is working on.
pub fn file_on_own_project(run: &PlanId, title: &str, body: &str) -> Result<RequestId, String> {
    let project = own_project_for(run).ok_or(
        "Requests cannot be filed from here: only a work order's own run may, and not one an \
         agent filed. Say what you found in your report instead.",
    )?;
    file_on(project, MOST_FILED_HERE, run, title, body)
}

/// Records a request on `project` from the agent on `run`, which may file `most`
/// there. The same title filed twice by one work order is the same request.
fn file_on(
    project: CityId,
    most: usize,
    run: &PlanId,
    title: &str,
    body: &str,
) -> Result<RequestId, String> {
    let (item, name, id) = {
        let mut k = lock().map_err(|e| e.to_string())?;
        let item = k
            .plan(run)
            .and_then(|p| p.managed_by.as_ref())
            .and_then(|id| k.item(id))
            .cloned()
            .ok_or("This work order is no longer in the factory.")?;
        let filed: Vec<&Request> = k
            .requests
            .iter()
            .filter(|r| r.filed_by.as_ref() == Some(&item.id) && r.project == project)
            .collect();
        if let Some(same) = filed
            .iter()
            .find(|r| r.title.to_lowercase() == title.to_lowercase())
        {
            return Ok(same.id.clone());
        }
        let name = k.city(&project).map(|c| c.name.clone()).unwrap_or_default();
        if filed.len() >= most {
            return Err(format!(
                "{} has already filed {most} requests on {name}, the most one work order may. \
                 Put anything else in your report.",
                item.id
            ));
        }
        let trust = if reads_a_strangers_text(&item, &k.requests) {
            Trust::Untrusted
        } else {
            Trust::Trusted
        };
        let request = receive_locked(
            &mut k,
            Arrival {
                project,
                source: SourceKind::AgentReport.label().into(),
                kind: SourceKind::AgentReport,
                trust,
                line_hint: None,
                title: title.to_string(),
                body: body.to_string(),
                author: None,
                labels: Vec::new(),
                external: None,
                fixes: None,
                since: None,
                filed_by: Some(item.id.clone()),
                investigates: None,
                depends_on: Vec::new(),
                filed_at: None,
            },
        )?
        .ok_or("That request is already recorded.")?;
        (item.id, name, request.id)
    };
    // The request is recorded either way; a lost log line is not worth telling
    // the agent it failed, which would only have it file again.
    let noted = engine::amend(&item, |i| {
        let mut next = i.clone();
        next.log(
            Timestamp::now(),
            factory_core::TrailKind::Note,
            format!("Filed {} on {name}: {title}", id.as_str()),
        );
        Some(next)
    });
    if let Err(e) = noted {
        leptos::logging::warn!("{} was filed, but {item}'s log was not: {e}", id.as_str());
    }
    engine::nudge();
    Ok(id)
}

/// The line investigations take.
const INVESTIGATE_LINE: &str = "investigate";

/// Files a request to find out what is behind `item`'s stop, if stops of its
/// kind are investigated. Each item is investigated once per kind of stop, and
/// an investigation never is, so this cannot go round. A stop for the very same
/// reason as one already being looked into joins that one, unasked: an outage
/// that stops ten items is one investigation. A reason that names no cause
/// proves nothing, so triage reads the evidence for those.
pub(super) fn investigate(item: &WorkItem) -> Result<Option<RequestId>, String> {
    let factory_core::ItemState::Stopped { why, kind } = &item.state else {
        return Ok(None);
    };
    if !kind.is_investigated() || item.line.investigates() {
        return Ok(None);
    }
    let projects: Vec<(CityId, PathBuf)> = {
        let k = lock().map_err(|e| e.to_string())?;
        k.cities
            .iter()
            .map(|c| (c.id.clone(), c.checkout(&k.root)))
            .collect()
    };
    let is_the_factory = |id: &CityId| {
        projects
            .iter()
            .any(|(p, path)| p == id && runs_the_factory(path))
    };
    let project = if kind.is_about_the_factory() && !is_the_factory(&item.project) {
        projects
            .iter()
            .map(|(id, _)| id)
            .find(|id| is_the_factory(id))
            .unwrap_or(&item.project)
            .clone()
    } else {
        item.project.clone()
    };

    let id = {
        let mut k = lock().map_err(|e| e.to_string())?;
        if k.requests.iter().any(|r| {
            r.investigates
                .as_ref()
                .is_some_and(|s| s.item == item.id && s.kind == *kind)
        }) {
            return Ok(None);
        }
        let same = k
            .requests
            .iter()
            .filter(|r| kind.names_a_cause(why) && r.project == project)
            .filter(|r| {
                r.investigates
                    .as_ref()
                    .is_some_and(|s| s.kind == *kind && s.why == *why)
            })
            .find_map(|r| match &r.state {
                RequestState::Dispatched { item } => k
                    .item(item)
                    .filter(|i| !i.state.is_settled())
                    .map(|i| i.id.to_string()),
                state => state.is_open().then(|| r.id.as_str().to_string()),
            });
        let trust = if reads_a_strangers_text(item, &k.requests) {
            Trust::Untrusted
        } else {
            Trust::Trusted
        };
        let run = item.run.as_ref().and_then(|id| k.plan(id));
        let body = stop_evidence(item, *kind, why, run);
        let request = receive_locked(
            &mut k,
            Arrival {
                project,
                source: "Stopped work orders".into(),
                kind: SourceKind::AgentReport,
                trust,
                line_hint: Some(INVESTIGATE_LINE.into()),
                title: format!(
                    "Investigate {}: {}",
                    item.id,
                    clip(why.lines().next().unwrap_or(kind.label()), 100)
                ),
                body,
                author: None,
                labels: Vec::new(),
                external: None,
                fixes: None,
                since: None,
                filed_by: None,
                depends_on: Vec::new(),
                investigates: Some(InvestigatedStop {
                    item: item.id.clone(),
                    kind: *kind,
                    why: why.clone(),
                }),
                filed_at: None,
            },
        )?
        .ok_or("That stop is already recorded.")?;
        if let Some(of) = same {
            let root = PathBuf::from(&k.root);
            let joined = held_as_repeat(request.clone(), of, Timestamp::now());
            save(&root, &joined).map_err(|e| format!("Could not record the request: {e}"))?;
            if let Some(kept) = k.requests.iter_mut().find(|r| r.id == joined.id) {
                *kept = joined;
            }
        }
        request.id
    };
    engine::amend(&item.id, |i| {
        let mut next = i.clone();
        next.log(
            Timestamp::now(),
            factory_core::TrailKind::Note,
            format!("Filed {} to investigate this stop.", id.as_str()),
        );
        Some(next)
    })?;
    Ok(Some(id))
}

/// `request`, held because `of` is investigating the same stop already. Triage
/// and the hold are one moment, `at`, so its history lists them in that order.
fn held_as_repeat(mut request: Request, of: String, at: Option<Timestamp>) -> Request {
    request.triage = Some(TriageReport {
        duplicates: vec![of.clone()],
        confidence: 1.0,
        rationale: "The same stop is being investigated already.".into(),
        model: "rule".into(),
        at,
        ..fallback(&request, &lines::all().0)
    });
    request.state = RequestState::Duplicate { of };
    request.updated_at = at;
    request
}

/// How much of a stopped item's record its investigation is told.
const EVIDENCE_LOG: usize = 8;
const EVIDENCE_CALLS: usize = 6;

/// What is known about a stop, for the agent that investigates it.
fn stop_evidence(
    item: &WorkItem,
    kind: factory_core::StopKind,
    why: &str,
    run: Option<&factory_core::Plan>,
) -> String {
    let mut out = format!(
        "{} stopped at {} on the {} line. Find out whether there is a real problem behind it.\n\n\
         Kind of stop: {}. {}\n\nThe reason it gave:\n{}\n\nWhat {} was asked to do:\n{}\n",
        item.id,
        item.stage_label(),
        item.line.name,
        kind.label(),
        kind.when(),
        clip(why, 4000),
        item.id,
        clip(item.request.trim(), 2000),
    );
    out.push_str("\nThe end of its log:\n");
    let from = item.trail.len().saturating_sub(EVIDENCE_LOG);
    for entry in &item.trail[from..] {
        out.push_str(&format!("- {}\n", clip(&entry.note, 400)));
    }
    let Some(run) = run else { return out };
    let calls: Vec<_> = run
        .transcript
        .iter()
        .filter_map(|e| match e {
            factory_core::Entry::Tool(call) => Some(call),
            _ => None,
        })
        .collect();
    if !calls.is_empty() {
        out.push_str("\nIts agent's last tool calls:\n");
        for call in &calls[calls.len().saturating_sub(EVIDENCE_CALLS)..] {
            out.push_str(&format!(
                "- {} {}\n  {}\n",
                call.tool,
                clip(&call.input.to_string(), 300),
                clip(call.report().trim(), 500).replace('\n', "\n  ")
            ));
        }
    }
    let branch = run.workspace.branch.as_deref().unwrap_or("no branch");
    out.push_str(&format!(
        "\nIts work so far is on {branch}, in {}.\n",
        run.workspace.path
    ));
    out
}

/// `text`, cut to at most `most` characters with a mark where it was cut.
fn clip(text: &str, most: usize) -> String {
    match text.char_indices().nth(most) {
        Some((end, _)) => format!("{}\u{2026}", &text[..end]),
        None => text.to_string(),
    }
}

/// Whether the agent on `item` works from words the user did not write or
/// vouch for: a pull request, or a request from an untrusted source. Such text
/// could talk it into filing something, so what it files is untrusted
/// too -- even when he let the work itself go ahead.
fn reads_a_strangers_text(item: &WorkItem, requests: &[Request]) -> bool {
    let about_a_pull = item
        .external
        .as_ref()
        .is_some_and(|e| e.key.starts_with("pr:"));
    let source = item
        .from_request
        .as_ref()
        .and_then(|id| requests.iter().find(|r| &r.id == id));
    let untrusted_source = match source {
        Some(r) => r.trust == Trust::Untrusted,
        None => item.external.is_some() || item.from_request.is_some(),
    };
    about_a_pull || item.fixes.is_some() || item.feedback.is_some() || untrusted_source
}

/// Since when what ships may not be in the running binary: when the commit it
/// was built from was read, or for a server the user started, when it started.
/// Not the start after an update: work can land while that is being built. It
/// moves on when the checkout is seen to hold nothing newer than the server.
pub(super) fn running_since() -> Option<Timestamp> {
    static SINCE: OnceLock<Option<Timestamp>> = OnceLock::new();
    let started = SINCE.get_or_init(|| crate::self_update::taken_at().or_else(Timestamp::now));
    crate::self_update::up_to_date_at().max(*started)
}

/// Whether `item` is work a new request might repeat: open work, or -- for one an
/// agent filed -- a fix that shipped after `since`, or work the user scrapped.
/// Agents keep hitting a problem he has turned down, and each would otherwise
/// start it again.
///
/// Never the request's own order: restarting a request scraps that one.
fn may_be_repeated(item: &WorkItem, request: &Request, since: Option<Timestamp>) -> bool {
    use factory_core::ItemState;
    if item.from_request.as_ref() == Some(&request.id) {
        return false;
    }
    !item.state.is_settled()
        || (request.kind == SourceKind::AgentReport
            && match item.state {
                ItemState::Shipped { .. } => since.is_some() && item.finished_at >= since,
                ItemState::Scrapped { .. } => true,
                _ => false,
            })
}

/// The same for an `earlier` request: one still open, or -- for a request an
/// agent filed -- one the user declined.
fn request_may_be_repeated(earlier: &Request, request: &Request) -> bool {
    earlier.state.is_open()
        || (request.kind == SourceKind::AgentReport
            && matches!(earlier.state, RequestState::Declined { .. }))
}

/// An order typed into the factory with no line chosen: triage picks one.
/// `after` names what must finish before it starts.
pub fn order(project: &CityId, text: &str, after: &[String]) -> Result<Request, String> {
    let text = text.trim();
    let mut k = lock().map_err(|e| e.to_string())?;
    let depends_on = dependency::choose("", &[], after, &k.items, &k.requests)?;
    let arrival = Arrival {
        project: project.clone(),
        source: "Manual".into(),
        kind: SourceKind::Manual,
        trust: Trust::Trusted,
        line_hint: None,
        title: factory_core::title_from_prompt(text),
        body: text.to_string(),
        author: None,
        labels: Vec::new(),
        external: None,
        fixes: None,
        since: None,
        filed_by: None,
        investigates: None,
        depends_on,
        filed_at: None,
    };
    let request = receive_locked(&mut k, arrival)?;
    drop(k);
    engine::nudge();
    request.ok_or_else(|| "That order is already recorded.".to_string())
}

/// The user asked, from the Pull requests screen, for pull request `number`
/// to be reviewed: it is taken in as the poller would take it in, and put
/// straight onto the PR review line, since his press is the triage. Returns
/// the work order -- the one already reviewing it, if there is one.
pub async fn review_pull_request(project: &CityId, number: u64) -> Result<WorkItem, String> {
    let root = {
        let k = lock().map_err(|e| e.to_string())?;
        let city = k.city(project).ok_or("No such project in this factory.")?;
        city.checkout(&k.root)
    };
    let repository = github::repository(&root).await?;
    let (pull, _) = github::view(&root, number).await?;
    let base = format!("pr:{repository}#{number}");
    let live = {
        let k = lock().map_err(|e| e.to_string())?;
        k.items
            .iter()
            .filter(|i| &i.project == project && !i.state.is_settled())
            .find(|i| {
                [&i.external, &i.fixes].iter().any(|e| {
                    e.as_ref()
                        .is_some_and(|e| e.key == base || e.key.starts_with(&format!("{base}@")))
                })
            })
            .cloned()
    };
    if let Some(item) = live {
        return Ok(item);
    }
    let (key, since) = match reviewed_mark(project, &base) {
        Some(mark) => {
            let comments = github::activity(&root, number)
                .await
                .map(|(_, c)| c)
                .unwrap_or(mark.comments + 1);
            (
                factory_core::ReviewedMark::rereview_key(&base, &pull.head_sha, comments),
                Some(mark.head),
            )
        }
        None => (base, None),
    };
    // His press is the decision: a key already recorded -- the same head
    // reviewed before, or a request since dismissed -- is not a reason to
    // refuse, so the retake gets a key of its own.
    let key = {
        let k = lock().map_err(|e| e.to_string())?;
        retake_key(&key, |candidate| {
            k.requests.iter().any(|r| {
                &r.project == project && r.external.as_ref().is_some_and(|e| e.key == candidate)
            })
        })
    };
    let received = receive(Arrival {
        project: project.clone(),
        source: "Pull requests".into(),
        kind: SourceKind::PullRequests,
        trust: Trust::Trusted,
        line_hint: Some("pr-review".into()),
        title: pull.title.clone(),
        body: pull.body.clone(),
        author: Some(pull.author.clone()).filter(|a| !a.is_empty()),
        labels: Vec::new(),
        external: Some(External {
            key,
            number,
            url: pull.url.clone(),
        }),
        fixes: None,
        since,
        filed_by: None,
        investigates: None,
        depends_on: Vec::new(),
        filed_at: None,
    })?
    .ok_or("That pull request is already taken in; see Intake.")?;
    dispatch(&received.id, Dispatch::DirectReview)
}

/// `key`, or -- when `taken` says it is already recorded -- the first free
/// `retake` variant of it. The part before the first `@` is kept, since that
/// is what names the pull request everywhere else.
pub(crate) fn retake_key(key: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(key) {
        return key.to_string();
    }
    let sep = if key.contains('@') { '+' } else { '@' };
    (2..)
        .map(|n| format!("{key}{sep}retake{n}"))
        .find(|k| !taken(k))
        .expect("an unbounded range has a free key")
}

/// Where a pasted pull request goes: the user's own is answered, anyone
/// else's is reviewed -- or reviewed again, if he has reviewed it before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PullRoute {
    Feedback,
    Review,
}

/// The route for a pull request by `author`, read by `me`.
pub(crate) fn pull_route(author: &str, me: &str) -> PullRoute {
    if author.eq_ignore_ascii_case(me) {
        PullRoute::Feedback
    } else {
        PullRoute::Review
    }
}

/// The user pasted a pull request's address (`https://github.com/o/r/pull/12`
/// or `o/r#12`) into Intake. The project is the one whose GitHub repository it
/// is. His own pull request becomes a work order answering its open comments;
/// anyone else's goes onto the PR review line, as a re-review of what moved
/// when he has reviewed it before. Returns the work order -- the one already
/// on it, if there is one.
pub async fn take_pull_request(url: &str) -> Result<WorkItem, String> {
    let (wanted, number) = github::parse_pull_request_url(url).ok_or(
        "That is not a pull request's address. Paste one like \
         https://github.com/owner/repo/pull/12.",
    )?;
    let projects: Vec<(CityId, PathBuf)> = {
        let k = lock().map_err(|e| e.to_string())?;
        k.cities
            .iter()
            .map(|c| (c.id.clone(), c.checkout(&k.root)))
            .collect()
    };
    let mut found = None;
    for (id, root) in projects {
        if github::repository(&root)
            .await
            .is_ok_and(|r| r.to_lowercase() == wanted)
        {
            found = Some((id, root));
            break;
        }
    }
    let (project, root) = found.ok_or_else(|| {
        format!("No project on this floor is a clone of {wanted}. Open the folder that holds it.")
    })?;
    let (pull, _) = github::view(&root, number).await?;
    let me = github::viewer(&root).await?;
    if pull_route(&pull.author, &me) == PullRoute::Review {
        return review_pull_request(&project, number).await;
    }
    let base = format!("pr:{wanted}#{number}");
    let live = {
        let k = lock().map_err(|e| e.to_string())?;
        k.items
            .iter()
            .filter(|i| i.project == project && !i.state.is_settled())
            .find(|i| {
                i.intake_key()
                    .is_some_and(|e| factory_core::sync::about(&base, &e.key))
            })
            .cloned()
    };
    if let Some(item) = live {
        return Ok(item);
    }
    let discussion = github::discussion(&root, number).await?;
    let feedback = factory_core::Feedback::from_discussion(&discussion, &pull.author);
    if feedback.open.is_empty() {
        return Err(format!(
            "#{number} has no open comments from anyone else, so there is nothing to answer."
        ));
    }
    let line = lines::find("pr-feedback")?;
    let pr = External {
        key: base,
        number,
        url: pull.url.clone(),
    };
    let request = format!(
        "Address the feedback on my pull request #{number}: {}\n\n{}",
        pull.title.trim(),
        feedback.brief()
    );
    engine::create_with(&project, &request, line, |item| {
        item.title = format!("Feedback on #{number}: {}", pull.title.trim());
        item.fixes = Some(pr);
        item.feedback = Some(feedback);
    })
    .inspect(|_| engine::nudge())
}

#[cfg(test)]
mod repeat_tests {
    use super::*;

    /// However long after it came in the request is held, it was triaged first.
    #[test]
    fn a_stop_already_being_investigated_is_triaged_before_it_is_held() {
        let request: Request = serde_json::from_value(serde_json::json!({
            "id": "RQ-2", "project": "p", "source": "Stopped work orders",
            "kind": "agent-report", "title": "t", "body": "b", "labels": [],
            "trust": "trusted", "state": "Triaging",
            "received_at": 100, "updated_at": 100,
        }))
        .unwrap();
        let held = held_as_repeat(request, "RQ-1".into(), Some(Timestamp(250)));
        let told: Vec<_> = held
            .history()
            .into_iter()
            .map(|(at, what)| (at.0, what))
            .collect();
        assert_eq!(
            told,
            [
                (100, "Came in".to_string()),
                (250, "Triaged by a rule".to_string()),
                (250, "Held as a repeat of RQ-1".to_string()),
            ]
        );
    }
}

#[cfg(test)]
mod pull_route_tests {
    use super::*;

    #[test]
    fn his_own_pull_request_is_answered_and_anyone_elses_is_reviewed() {
        assert_eq!(pull_route("Craig", "craig"), PullRoute::Feedback);
        assert_eq!(pull_route("someone", "craig"), PullRoute::Review);
        assert_eq!(pull_route("", "craig"), PullRoute::Review);
    }

    #[test]
    fn a_retake_of_an_already_recorded_key_gets_a_fresh_one_naming_the_same_pull_request() {
        let none = |_: &str| false;
        assert_eq!(retake_key("pr:o/r#4", none), "pr:o/r#4");
        let taken = ["pr:o/r#4", "pr:o/r#4@retake2"];
        let k = retake_key("pr:o/r#4", |c| taken.contains(&c));
        assert_eq!(k, "pr:o/r#4@retake3");
        let k = retake_key("pr:o/r#4@abc:3", |c| c == "pr:o/r#4@abc:3");
        assert_eq!(k, "pr:o/r#4@abc:3+retake2");
        assert_eq!(k.split('@').next(), Some("pr:o/r#4"));
    }
}

/// The line that fixes what a review found on pull request `pr`: triage
/// reads the findings as it reads any request and picks among the lines
/// that build. A bug fix when it cannot be asked or picks none of them.
pub async fn fix_line(project: &CityId, pr: &External, title: &str, findings: &str) -> Pipeline {
    let found = (|| {
        let k = lock().ok()?;
        let city = k.city(project)?;
        Some((city.name.clone(), city.checkout(&k.root)))
    })();
    let Some((name, _root)) = found else {
        return Pipeline::bug_fix();
    };
    let (lines, _) = lines::all();
    let request = Request {
        id: RequestId::new("RQ-0"),
        project: project.clone(),
        source: "Review findings".into(),
        kind: SourceKind::Manual,
        external: None,
        title: format!("Fix the review of {}: {}", pr.label(), title.trim()),
        body: findings.trim().to_string(),
        author: None,
        labels: Vec::new(),
        trust: Trust::Trusted,
        line_hint: None,
        fixes: Some(pr.clone()),
        not_duplicate_of: Vec::new(),
        unread: false,
        since: None,
        filed_by: None,
        investigates: None,
        depends_on: Vec::new(),
        isolation_choice: None,
        state: RequestState::Triaging,
        triage: None,
        decisions: Vec::new(),
        passed_by_auto_run: None,
        confirmed: true,
        trouble: None,
        filed_at: None,
        received_at: None,
        updated_at: None,
    };
    let chosen = ask_model(&request, &name, &lines, &[]).await.ok();
    pick_fix_line(&lines, chosen.as_ref().map(|r| r.line.as_str()))
}

/// The line `chosen` names, if it builds and works on a branch; else the
/// project's bug-fix line.
pub(crate) fn pick_fix_line(lines: &[Pipeline], chosen: Option<&str>) -> Pipeline {
    let fits = |l: &&Pipeline| l.builds() && l.takes_requests();
    chosen
        .and_then(|id| lines.iter().filter(fits).find(|l| l.id == id))
        .or_else(|| lines.iter().filter(fits).find(|l| l.id == "bug-fix"))
        .cloned()
        .unwrap_or_else(Pipeline::bug_fix)
}

// ------------------------------------------------------------------- tick --

/// One pass: poll if it is time, triage what is waiting, dispatch what is
/// cleared. Called from the engine's tick; the slow parts are spawned.
pub fn tick() {
    running_since();
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let (root, waiting, ready) = match lock() {
        Ok(k) => (
            k.root.clone(),
            k.requests
                .iter()
                .filter(|r| r.state == RequestState::Triaging)
                .map(|r| r.id.clone())
                .collect::<Vec<_>>(),
            // A typed order is the user asking now; only what sources
            // bring in waits for the switch.
            k.requests
                .iter()
                .filter(|r| r.state == RequestState::Ready)
                .map(|r| (r.id.clone(), r.kind == SourceKind::Manual))
                .collect::<Vec<_>>(),
        ),
        Err(_) => return,
    };
    if root.is_empty() {
        return;
    }
    let on = is_on();

    for (id, typed) in ready {
        if on || typed {
            if let Err(e) = dispatch(&id, Dispatch::Automatic) {
                let _ = change(&id, |r| {
                    if r.state != RequestState::Ready {
                        return Err(e);
                    }
                    r.state = RequestState::NeedsYou {
                        why: format!("It could not go onto its line: {e}"),
                    };
                    Ok(())
                });
            }
        }
    }

    {
        let mut d = desk();
        for id in waiting {
            let busy = d.triaging.iter().filter(|(r, _)| *r == root).count();
            if busy >= MOST_TRIAGING {
                break;
            }
            if d.triaging.insert((root.clone(), id.clone())) {
                let root = root.clone();
                runtime.spawn(async move {
                    triage(&id).await;
                    desk().triaging.remove(&(root, id));
                    engine::nudge();
                });
            }
        }
    }

    if on && poll_due() {
        runtime.spawn(async {
            let _ = poll().await;
        });
    }
}

fn poll_due() -> bool {
    let every = sources()
        .ok()
        .and_then(|f| f.poll_seconds)
        .map(|s| Duration::from_secs(s.max(POLL_FLOOR)))
        .unwrap_or(POLL_DEFAULT);
    let d = desk();
    !d.polling && d.last_poll.is_none_or(|t| t.elapsed() >= every)
}

// ------------------------------------------------------------------- poll --

/// Polls every enabled source once. Returns how many new requests arrived.
pub async fn poll() -> Result<usize, String> {
    {
        let mut d = desk();
        if d.polling {
            return Ok(0);
        }
        d.polling = true;
        d.last_poll = Some(Instant::now());
    }
    let result = poll_all().await;
    desk().polling = false;
    result
}

async fn poll_all() -> Result<usize, String> {
    let file = sources()?;
    let (root, projects): (PathBuf, Vec<(CityId, String, PathBuf)>) = {
        let k = lock().map_err(|e| e.to_string())?;
        let root = PathBuf::from(&k.root);
        let projects = k
            .cities
            .iter()
            .map(|c| (c.id.clone(), c.name.clone(), c.checkout(&root)))
            .collect();
        (root, projects)
    };
    if root.as_os_str().is_empty() {
        return Ok(0);
    }
    let sources: Vec<&SourceSpec> = file.sources.iter().filter(|s| s.enabled).collect();
    // What went wrong, for each of `sources`.
    let mut trouble = vec![Vec::new(); sources.len()];
    let mut arrived = 0;
    for (id, name, path) in &projects {
        let covering: Vec<usize> = (0..sources.len())
            .filter(|&n| sources[n].covers(name))
            .collect();
        if path.join(".git").exists() {
            arrived += poll_project(
                &sources,
                &covering,
                id,
                name,
                path,
                file.most_open(),
                &mut trouble,
            )
            .await;
            continue;
        }
        for n in covering {
            if !sources[n].projects.is_empty() {
                trouble[n].push(format!("{name} is not a git repository."));
            }
        }
    }
    for (source, trouble) in sources.iter().zip(trouble) {
        desk().polls.insert(
            source.name.clone(),
            PollStatus {
                at: Timestamp::now(),
                trouble: (!trouble.is_empty()).then(|| trouble.join(" ")),
            },
        );
    }
    if arrived > 0 {
        engine::nudge();
    }
    Ok(arrived)
}

/// Brings one project into line with GitHub, then takes in what is new from
/// all of its sources together, oldest filed first, until `most_open` are
/// open. `covering` are the `sources` that read it, and `trouble` is kept for
/// each of those. Returns how many requests arrived.
async fn poll_project(
    sources: &[&SourceSpec],
    covering: &[usize],
    project: &CityId,
    name: &str,
    path: &Path,
    most_open: usize,
    trouble: &mut [Vec<String>],
) -> usize {
    // One failing says nothing about the others: each is read on its own.
    let said = |kind: ExternalKind, e: String| match kind {
        ExternalKind::Advisory => format!("{name} security advisories: {e}"),
        _ => format!("{name}: {e}"),
    };
    let mut new: Vec<(usize, Found)> = Vec::new();
    let mut longer = Vec::new();
    for &n in covering {
        for &kind in polled_kinds(sources[n]) {
            let mut listing = match read_listing(sources[n], kind, project, path).await {
                Ok(listing) => listing,
                Err(e) => {
                    trouble[n].push(said(kind, e));
                    continue;
                }
            };
            let listed = std::mem::take(&mut listing.listed);
            for l in listed {
                match follow(sources[n], &listing, l, project, path).await {
                    Ok(found) => new.extend(found.map(|f| (n, f))),
                    Err(e) => trouble[n].push(said(kind, e)),
                }
            }
            if listing.more {
                longer.push((n, listing));
            }
        }
    }

    // Only now is it known what GitHub closed, and so how much room there is.
    for (n, listing) in longer {
        let room = most_open.saturating_sub(open_in(project));
        if room == 0 {
            break;
        }
        let unseen = match unseen_backlog(sources[n], &listing, project, path).await {
            Ok(unseen) => unseen,
            // What the listing showed can still come in.
            Err(e) => {
                trouble[n].push(said(listing.kind, format!("the oldest were not read: {e}")));
                continue;
            }
        };
        // One that turns out to need nothing takes no room, so the next
        // oldest is read in its place.
        let mut found = 0;
        for reference in unseen.iter().take(room.max(MOST_LOOKED_UP)) {
            if found == room {
                break;
            }
            // One that cannot be read is tried again on the next poll.
            let Ok(l) = read_one(path, listing.kind, reference).await else {
                continue;
            };
            match follow(sources[n], &listing, l, project, path).await {
                Ok(Some(f)) => {
                    found += 1;
                    new.push((n, f));
                }
                Ok(None) => {}
                Err(e) => trouble[n].push(said(listing.kind, e)),
            }
        }
    }

    new.sort_by_key(|(_, f)| (f.listed.filed_at, f.listed.number));
    let mut arrived = 0;
    let mut held = vec![0; sources.len()];
    let mut full = false;
    for (n, f) in new {
        // Asked again: another source may have brought it in since.
        let (local, action) = match decide_on(project, &f) {
            Ok((local, Some(action))) if takes_in(&action) => (local, action),
            Ok(_) => continue,
            Err(e) => {
                trouble[n].push(format!("{name}: {e}"));
                continue;
            }
        };
        if is_recorded(project, &arrival_key(&f, local.as_ref(), &action)) {
            continue;
        }
        // Once one is held so is every later one, or room made meanwhile
        // would go to a newer one.
        full = full || open_in(project) >= most_open;
        if full {
            held[n] += 1;
            continue;
        }
        match apply_sync(sources[n], project, f, local, action) {
            Ok(came) => arrived += usize::from(came),
            Err(e) => trouble[n].push(format!("{name}: {e}")),
        }
    }
    for &n in covering {
        if held[n] > 0 {
            trouble[n].push(format!(
                "{name}: holding {} new at the limit of {most_open} open; \
                 the oldest come in as open ones finish.",
                held[n]
            ));
        }
    }
    arrived
}

/// How many items a listing no longer shows one poll reads one by one. Each
/// is a `gh` call; the rest wait for the next poll.
const MOST_LOOKED_UP: usize = 20;

/// What `source` takes in.
fn polled_kinds(source: &SourceSpec) -> &'static [ExternalKind] {
    match source.kind {
        SourceKind::GithubIssues if source.reads_advisories() => {
            &[ExternalKind::Advisory, ExternalKind::Issue]
        }
        SourceKind::GithubIssues => &[ExternalKind::Issue],
        SourceKind::ReviewRequests | SourceKind::PullRequests => &[ExternalKind::PullRequest],
        SourceKind::Manual | SourceKind::AgentReport => &[],
    }
}

/// What one source shows of one kind of thing on a project's repository.
struct Listing {
    kind: ExternalKind,
    /// What every key of this kind starts with, on this repository.
    prefix: String,
    /// Who `gh` is signed in as; empty when unread, or not a pull request.
    viewer: String,
    listed: Vec<github::Listed>,
    /// The references GitHub listed as open.
    shown: HashSet<String>,
    /// GitHub gave as many as were asked for, so there may be older ones.
    more: bool,
}

/// One thing on GitHub, and how it stands there.
struct Found {
    base: String,
    listed: github::Listed,
    remote: factory_core::sync::Remote,
}

/// Reads what `source` shows of `kind`, and what it no longer shows that the
/// factory still has a stake in.
async fn read_listing(
    source: &SourceSpec,
    kind: ExternalKind,
    project: &CityId,
    path: &Path,
) -> Result<Listing, String> {
    let (repository, mut listed) = match kind {
        ExternalKind::Issue => github::issues(path, &source.labels).await?,
        ExternalKind::Advisory => github::advisories(path).await?,
        ExternalKind::PullRequest => {
            github::review_requests(path, source.kind == SourceKind::ReviewRequests).await?
        }
    };
    let prefix = format!("{}:{repository}#", kind.prefix());
    // Every advisory is read, however many there are.
    let more = kind != ExternalKind::Advisory && listed.len() >= github::MOST_POLLED;

    // What the listing no longer shows -- reviewed, closed, merged -- is
    // read one by one, while the factory still has a stake in it.
    let shown: HashSet<String> = listed.iter().map(|l| l.reference.clone()).collect();
    let stale = unlisted(project, &prefix, &shown);
    for reference in stale.into_iter().take(MOST_LOOKED_UP) {
        // Unread is no news: nothing is closed because `gh` failed.
        if let Ok(l) = read_one(path, kind, &reference).await {
            listed.push(l);
        }
    }

    let viewer = if kind == ExternalKind::PullRequest {
        github::viewer(path).await.unwrap_or_default()
    } else {
        String::new()
    };
    Ok(Listing {
        kind,
        prefix,
        viewer,
        listed,
        shown,
        more,
    })
}

/// The references of what GitHub has open that `listing` was too short to
/// show and the factory has never taken in, oldest filed first.
async fn unseen_backlog(
    source: &SourceSpec,
    listing: &Listing,
    project: &CityId,
    path: &Path,
) -> Result<Vec<String>, String> {
    let open = github::oldest_open(
        path,
        listing.kind == ExternalKind::PullRequest,
        &source.labels,
        source.kind == SourceKind::ReviewRequests,
    )
    .await?;
    Ok(open
        .into_iter()
        .map(|number| number.to_string())
        .filter(|r| !listing.shown.contains(r))
        .filter(|r| !is_known(project, &format!("{}{r}", listing.prefix)))
        .collect())
}

/// Brings the factory into line with what GitHub says about one thing:
/// [`factory_core::sync::reconcile`] decides, this reads and does. Returned
/// when it would open new work, which the caller takes in as it has room.
async fn follow(
    source: &SourceSpec,
    listing: &Listing,
    mut l: github::Listed,
    project: &CityId,
    path: &Path,
) -> Result<Option<Found>, String> {
    let kind = listing.kind;
    let viewer = &listing.viewer;
    let pull = kind == ExternalKind::PullRequest;
    // Published is an advisory's proper end, not its closing: it starts
    // nothing, and leaves an order under way to finish.
    if l.state == github::PUBLISHED {
        return Ok(None);
    }
    let base = format!("{}{}", listing.prefix, l.reference);
    // The listing's reviews do not say which commit each was of; the
    // REST API does. Asked only where the user has reviewed at all, or
    // anyone has requested changes.
    if pull
        && l.reviews.iter().any(|r| {
            (!viewer.is_empty() && r.author.eq_ignore_ascii_case(viewer))
                || (l.decision == "CHANGES_REQUESTED" && r.state == "CHANGES_REQUESTED")
        })
    {
        match github::reviews(path, l.number).await {
            Ok(rows) => l.reviews = rows,
            // Unread is no news: without the commits the reviews were
            // of, nothing about this one is decided until a later poll.
            Err(_) => return Ok(None),
        }
    }
    // Only an advisory set aside as seen comes back on a new comment, so
    // only then are they counted.
    if kind == ExternalKind::Advisory && watched_as_seen(project, &base) {
        match github::advisory_comments(path, &l.reference).await {
            Ok(n) => l.comments = n,
            Err(_) => return Ok(None),
        }
    }
    let remote = factory_core::sync::Remote {
        state: factory_core::sync::RemoteState::from_github(&l.state),
        draft: l.draft,
        head: l.head.clone(),
        activity: l.comments,
        reviewed: factory_core::sync::reviewed_at_head(viewer, &l.head, &l.reviews, &l.said),
        reviewed_since: factory_core::sync::latest_review_at(viewer, &l.reviews),
        awaiting_author: pull
            && factory_core::sync::awaiting_author(
                &l.decision,
                &l.author,
                &l.head,
                &l.reviews,
                &l.said,
            ),
        heard_from_viewer: !viewer.is_empty()
            && (l
                .reviews
                .iter()
                .any(|r| r.author.eq_ignore_ascii_case(viewer))
                || l.said.iter().any(|c| c.author.eq_ignore_ascii_case(viewer))),
    };
    // A request still in intake follows GitHub too: one for something
    // closed, merged, already reviewed, a draft or waiting on its author
    // there is declined.
    let settled = match remote.state {
        factory_core::sync::RemoteState::Closed => Some(factory_core::sync::CLOSED_NOTE),
        factory_core::sync::RemoteState::Merged => Some(factory_core::sync::MERGED_NOTE),
        factory_core::sync::RemoteState::Open => match remote.reviewed {
            Some(_) => Some("Already reviewed on GitHub."),
            None if pull && remote.draft => Some(factory_core::sync::DRAFT_NOTE),
            None if remote.awaiting_author => Some(factory_core::sync::AWAITING_NOTE),
            None => None,
        },
    };
    if let Some(reason) = settled {
        decline_waiting(project, &base, reason)?;
    }
    if pull {
        backfill_accepted(project, &base)?;
    }
    let found = Found {
        base,
        listed: l,
        remote,
    };
    match decide_on(project, &found)? {
        (_, None) => Ok(None),
        (_, Some(action)) if takes_in(&action) => Ok(Some(found)),
        (local, Some(action)) => {
            apply_sync(source, project, found, local, action)?;
            Ok(None)
        }
    }
}

/// The newest item about a thing on GitHub, as reconciling reads it.
type LocalItem = (WorkItemId, factory_core::sync::Local);

/// What to do about `found`, given the newest item for it.
fn decide_on(
    project: &CityId,
    found: &Found,
) -> Result<(Option<LocalItem>, Option<factory_core::sync::Sync>), String> {
    let k = lock().map_err(|e| e.to_string())?;
    let local = factory_core::sync::Local::of(&k.items, project, &found.base)
        .map(|(i, l)| (i.id.clone(), l));
    let action = factory_core::sync::reconcile(&found.remote, local.as_ref().map(|(_, l)| l));
    Ok((local, action))
}

/// Whether `action` opens new work, and so counts against the limit.
fn takes_in(action: &factory_core::sync::Sync) -> bool {
    use factory_core::sync::Sync;
    matches!(action, Sync::Create | Sync::Reopen | Sync::Rereview { .. })
}

/// How many GitHub issues, pull requests and advisories `project` has open.
/// Unread counts as full: nothing is taken in on a guess.
fn open_in(project: &CityId) -> usize {
    lock()
        .map(|k| factory_core::intake::open_external(&k.requests, &k.items, project))
        .unwrap_or(usize::MAX)
}

/// Whether a request is recorded under exactly `key`, whatever became of it.
fn is_recorded(project: &CityId, key: &str) -> bool {
    lock().is_ok_and(|k| {
        k.requests
            .iter()
            .any(|r| &r.project == project && r.external.as_ref().is_some_and(|e| e.key == key))
    })
}

/// Whether the factory has ever had a request or an item about `base`.
fn is_known(project: &CityId, base: &str) -> bool {
    lock().is_ok_and(|k| {
        factory_core::sync::Local::of(&k.items, project, base).is_some()
            || k.requests.iter().any(|r| {
                &r.project == project
                    && r.external
                        .as_ref()
                        .is_some_and(|e| factory_core::sync::about(base, &e.key))
            })
    })
}

/// Whether the newest item about `base` was set aside as seen.
fn watched_as_seen(project: &CityId, base: &str) -> bool {
    lock().is_ok_and(|k| {
        factory_core::sync::Local::of(&k.items, project, base)
            .is_some_and(|(_, l)| l.mark.is_some())
    })
}

/// One pull request, issue or advisory, read whatever its state.
async fn read_one(
    path: &Path,
    kind: ExternalKind,
    reference: &str,
) -> Result<github::Listed, String> {
    if kind == ExternalKind::Advisory {
        return github::one_advisory(path, reference).await;
    }
    let number = reference
        .parse()
        .map_err(|_| format!("\"{reference}\" is not a number."))?;
    github::one(path, kind == ExternalKind::PullRequest, number).await
}

/// The references of pull requests, issues or advisories under `prefix` the
/// factory still has a stake in -- a request in intake, an open item, or a
/// reviewed one it watches -- that `shown` does not list. Lowest number first.
fn unlisted(project: &CityId, prefix: &str, shown: &HashSet<String>) -> Vec<String> {
    let Ok(k) = lock() else { return Vec::new() };
    let reference = |e: &External| e.key.starts_with(prefix).then(|| e.reference().to_string());
    let waiting: Vec<String> = k
        .requests
        .iter()
        .filter(|r| &r.project == project && r.state.is_open())
        .filter_map(|r| reference(r.external.as_ref()?))
        .collect();
    let mut found: Vec<String> = k
        .items
        .iter()
        .filter(|i| &i.project == project)
        .filter_map(|i| reference(i.external.as_ref()?))
        .filter(|n| {
            let base = format!("{prefix}{n}");
            factory_core::sync::Local::of(&k.items, project, &base)
                .is_some_and(|(_, l)| l.open || (l.mark.is_some() && !l.closed_on_github))
        })
        .chain(waiting)
        .filter(|n| !shown.contains(n))
        .collect();
    // Shorter first, so that numbers sort as numbers.
    found.sort_unstable_by(|a, b| (a.len(), a).cmp(&(b.len(), b)));
    found.dedup();
    found
}

/// Declines every request still in intake about `base`, for `reason`.
fn decline_waiting(project: &CityId, base: &str, reason: &str) -> Result<(), String> {
    let waiting: Vec<RequestId> = {
        let k = lock().map_err(|e| e.to_string())?;
        k.requests
            .iter()
            .filter(|r| &r.project == project && r.state.is_open())
            .filter(|r| {
                r.external
                    .as_ref()
                    .is_some_and(|e| factory_core::sync::about(base, &e.key))
            })
            .map(|r| r.id.clone())
            .collect()
    };
    for id in waiting {
        close(&id, reason, None)?;
    }
    Ok(())
}

/// The key a request for `found` is recorded under, when `action` opens one.
fn arrival_key(
    found: &Found,
    local: Option<&LocalItem>,
    action: &factory_core::sync::Sync,
) -> String {
    use factory_core::sync::Sync;
    let Found { base, remote, .. } = found;
    match action {
        Sync::Reopen => format!("{base}~{}", local.map(|(_, l)| l.number).unwrap_or(0)),
        Sync::Rereview { .. } => {
            factory_core::ReviewedMark::rereview_key(base, &remote.head, remote.activity)
        }
        _ => base.clone(),
    }
}

/// Carries out what reconciling decided. Whether a request arrived.
fn apply_sync(
    source: &SourceSpec,
    project: &CityId,
    found: Found,
    local: Option<LocalItem>,
    action: factory_core::sync::Sync,
) -> Result<bool, String> {
    use factory_core::sync::Sync;
    let key = arrival_key(&found, local.as_ref(), &action);
    let Found {
        base,
        listed: l,
        remote,
    } = found;
    let mark = || factory_core::ReviewedMark {
        head: remote.head.clone(),
        comments: remote.activity,
        at: Timestamp::now(),
        seen_only: false,
    };
    let item = local.as_ref().map(|(id, _)| id.clone());
    let arrive = |title: String, since: Option<String>| {
        receive(Arrival {
            project: project.clone(),
            source: source.name.clone(),
            kind: source.kind,
            trust: source.trust(),
            line_hint: source.line().map(str::to_string),
            title,
            body: l.body.clone(),
            author: Some(l.author.clone()).filter(|a| !a.is_empty()),
            labels: l.labels.clone(),
            external: Some(External {
                key,
                number: l.number,
                url: l.url.clone(),
            }),
            fixes: None,
            since,
            filed_by: None,
            investigates: None,
            depends_on: Vec::new(),
            filed_at: l.filed_at,
        })
        .map(|r| r.is_some())
    };
    match action {
        Sync::Create => arrive(l.title.clone(), None),
        Sync::Reopen => arrive(format!("Reopened: {}", l.title), None),
        Sync::Rereview { since } => arrive(format!("Re-review: {}", l.title), Some(since)),
        Sync::CreateReviewed => {
            record_reviewed(source, project, &base, &l, mark())?;
            Ok(false)
        }
        Sync::MarkAndClose { verdict } => {
            let id = item.ok_or("no item to close")?;
            engine::amend(&id, |i| {
                let mut next = i.clone();
                next.reviewed = Some(mark());
                Some(next)
            })?;
            engine::apply(
                &id,
                factory_core::flow::Event::Answered {
                    note: format!(
                        "Reviewed on GitHub: you {verdict}. A new commit or comment \
                         brings it back for a re-review."
                    ),
                },
            )?;
            Ok(false)
        }
        Sync::Remark => {
            let id = item.ok_or("no item to mark")?;
            engine::amend(&id, |i| {
                let mut next = i.clone();
                next.reviewed = Some(mark());
                next.log(
                    Timestamp::now(),
                    factory_core::work::TrailKind::Note,
                    "Reviewed again on GitHub; watching from the new head.",
                );
                Some(next)
            })?;
            Ok(false)
        }
        Sync::Close { note } => {
            let id = item.ok_or("no item to close")?;
            engine::apply(
                &id,
                factory_core::flow::Event::Answered { note: note.into() },
            )?;
            Ok(false)
        }
        Sync::NoteClosed { note } => {
            let id = item.ok_or("no item to note")?;
            engine::amend(&id, |i| {
                let mut next = i.clone();
                next.log(Timestamp::now(), factory_core::work::TrailKind::Note, note);
                Some(next)
            })?;
            Ok(false)
        }
    }
}

/// A pull request first seen already reviewed by the user: recorded as a
/// review he filed, with no work for an agent, so it is watched from here.
fn record_reviewed(
    source: &SourceSpec,
    project: &CityId,
    base: &str,
    l: &github::Listed,
    mark: factory_core::ReviewedMark,
) -> Result<(), String> {
    let external = External {
        key: base.to_string(),
        number: l.number,
        url: l.url.clone(),
    };
    engine::record_settled(
        project,
        &format!("Review {}: {}", external.label(), l.title),
        Pipeline::pr_review(),
        |item| {
            item.title = l.title.clone();
            item.external = Some(external.clone());
            item.reviewed = Some(mark);
            item.log(
                Timestamp::now(),
                factory_core::work::TrailKind::Note,
                format!("Taken in from {}.", source.name),
            );
        },
        factory_core::flow::Event::Answered {
            note: "Already reviewed on GitHub. A new commit or comment brings it back for a \
                   re-review."
                .into(),
        },
    )?;
    Ok(())
}

/// The latest review the user filed of the pull request keyed `base`, if he
/// has filed one: what it looked like then.
fn reviewed_mark(project: &CityId, base: &str) -> Option<factory_core::ReviewedMark> {
    let k = lock().ok()?;
    latest_mark(&k.items, project, base)
}

/// The mark of the newest item about `base` (or a re-review of it) -- `None`
/// if the newest has none, since that one is still being reviewed.
pub(crate) fn latest_mark(
    items: &[WorkItem],
    project: &CityId,
    base: &str,
) -> Option<factory_core::ReviewedMark> {
    let reviewed_by = |key: &str| key == base || key.starts_with(&format!("{base}@"));
    items
        .iter()
        .filter(|i| &i.project == project)
        .filter(|i| i.external.as_ref().is_some_and(|e| reviewed_by(&e.key)))
        .max_by_key(|i| i.id.number().unwrap_or(0))?
        .reviewed
        .clone()
}

// ----------------------------------------------------------------- triage --

/// Triages one request and records what was decided. Never fails: a triage
/// that cannot be done leaves the request with the user, saying why.
pub async fn triage(id: &RequestId) {
    let outcome = assess_request(id).await;
    let _ = change(id, |r| {
        // A direct review or background reconciliation can finish first.
        if r.state != RequestState::Triaging {
            return Err("No longer triaging.".into());
        }
        let (report, decision, passed) = match outcome {
            Ok(result) => result,
            Err(e) => {
                r.trouble = Some(e);
                (
                    fallback(r, &lines::all().0),
                    Decision::NeedsYou {
                        why: "Triage failed. Review the provisional estimates before dispatch."
                            .into(),
                    },
                    None,
                )
            }
        };
        r.passed_by_auto_run = passed;
        // Joining an investigation is routine: nothing for the user to read.
        r.unread = r.investigates.is_none() && matches!(decision, Decision::Duplicate { .. });
        r.state = match decision {
            Decision::Dispatch => RequestState::Ready,
            Decision::Duplicate { of } => RequestState::Duplicate { of },
            Decision::NeedsYou { why } => RequestState::NeedsYou { why },
        };
        r.triage = Some(TriageReport {
            at: Timestamp::now(),
            ..report
        });
        Ok(())
    });
}

fn fallback(request: &Request, lines: &[Pipeline]) -> TriageReport {
    let default = match request.kind {
        SourceKind::PullRequests | SourceKind::ReviewRequests => "pr-review",
        _ => DEFAULT_LINE,
    };
    let eligible = |id: &str| lines.iter().find(|l| l.id == id && request.can_use(l));
    let line = request
        .line_hint
        .as_deref()
        .and_then(eligible)
        .or_else(|| eligible(default))
        .or_else(|| lines.iter().find(|l| request.can_use(l)));
    let size = Size::M;
    let risk = assess(&RiskSignals {
        size,
        untrusted_work: request.trust == Trust::Untrusted && line.is_some_and(Pipeline::builds),
        ..Default::default()
    })
    .risk;
    TriageReport {
        kind: "request".into(),
        size,
        risk,
        confidence: 0.0,
        duplicates: vec![],
        line: line.map(|l| l.id.clone()).unwrap_or_default(),
        priority: 3,
        rationale: "Provisional: standard size and route, with risk based on size and source."
            .into(),
        reply: None,
        model: "fallback".into(),
        at: None,
    }
}

/// What triage read and what to do about it, with the doubt that auto run
/// passed over, if it did.
type Assessment = (TriageReport, Decision, Option<String>);

async fn assess_request(id: &RequestId) -> Result<Assessment, String> {
    let on_the_factory = request(id).is_some_and(|r| is_the_factory(&r.project));
    let (request, project_name, _project_root, candidates) = {
        let k = lock().map_err(|e| e.to_string())?;
        let request = k
            .request(id)
            .cloned()
            .ok_or_else(|| format!("{} is gone.", id.as_str()))?;
        let city = k
            .city(&request.project)
            .ok_or("Its project is no longer in this factory.")?;
        // Only the factory runs an old build after a fix ships. In any other
        // project, meeting the problem again means it is not fixed.
        let stopped = request.investigates.as_ref().map(|s| &s.item);
        let filed_by = request.filed_by.as_ref().or(stopped);
        let about_own_project = k
            .items
            .iter()
            .any(|i| Some(&i.id) == filed_by && i.project == request.project);
        // An update that failed did have the fix for the last one in it.
        let had_the_fix = about_own_project && !on_the_factory || request.source == FAILED_UPDATES;
        let since = if had_the_fix { None } else { running_since() };
        // What it waits for is related work, not the same work. Nor is an order
        // that waits for it: as a repeat, each would wait for the other.
        let awaited = dependency::named(&request.depends_on, &k.items, &k.requests);
        let waits_for_it = |i: &WorkItem| {
            i.depends_on
                .iter()
                .any(|d| d.is_open() && d.on == request.id.as_str())
        };
        let candidates: Vec<(String, String)> = k
            .requests
            .iter()
            // Only older requests: two arriving together must not each
            // name the other.
            .filter(|r| {
                r.project == request.project
                    && r.number() < request.number()
                    && request_may_be_repeated(r, &request)
            })
            .map(|r| (r.id.as_str().to_string(), r.title.clone()))
            .chain(
                k.items
                    .iter()
                    .filter(|i| {
                        i.project == request.project
                            && may_be_repeated(i, &request, since)
                            && !waits_for_it(i)
                    })
                    .map(|i| (i.id.to_string(), i.title.clone())),
            )
            // The user has said it is not these, and the item whose stop is
            // being looked into is not itself the looking.
            .filter(|(id, _)| {
                !request.not_duplicate_of.contains(id)
                    && stopped.is_none_or(|item| item.as_str() != id)
                    && !awaited.contains(id)
            })
            .collect();
        (
            request,
            city.name.clone(),
            city.checkout(&k.root),
            candidates,
        )
    };
    let (lines, _) = lines::all();
    let take = |id: &str| lines.iter().find(|l| l.id == id && request.can_use(l));

    // A review request is exactly what it says; there is nothing to guess.
    let mut report = if matches!(
        request.kind,
        SourceKind::ReviewRequests | SourceKind::PullRequests
    ) {
        TriageReport {
            kind: "pr".into(),
            size: Size::S,
            risk: factory_core::Risk::Low,
            confidence: 1.0,
            duplicates: Vec::new(),
            line: request
                .line_hint
                .clone()
                .unwrap_or_else(|| "pr-review".into()),
            priority: 3,
            rationale: "A pull request whose review was asked of you.".into(),
            reply: None,
            model: "rule".into(),
            at: None,
        }
    } else {
        ask_model(&request, &project_name, &lines, &candidates).await?
    };
    // The source's own line wins over triage's guess: it is the user's word.
    if let Some(hint) = &request.line_hint {
        if take(hint).is_some() {
            report.line = hint.clone();
        }
    }
    // A duplicate must name something that exists.
    report
        .duplicates
        .retain(|d| candidates.iter().any(|(id, _)| id == d));
    if take(&report.line).is_none() {
        let why = format!("The suggested line '{}' is unavailable for this request. Review the provisional route.", report.line);
        report.line = fallback(&request, &lines).line;
        report.model = "fallback".into();
        return Ok((report, Decision::NeedsYou { why }, None));
    }
    let line = take(&report.line);
    // Asked after the model has answered, so a change made meanwhile counts.
    let (on_auto_run, unsealed) = {
        let k = lock().map_err(|e| e.to_string())?;
        (
            engine::on_auto_run(Path::new(&k.root), &request.project),
            allowed_unsealed(&request, &k.items),
        )
    };
    // An untrusted request may start once the user has said so, or where its
    // design is approved before any code changes.
    let may_start = |unsealed| {
        request.confirmed || line.is_some_and(|l| request.may_start_unconfirmed(l, unsealed))
    };
    let held = decide_request(&request, &report, line, may_start(false));
    let Decision::NeedsYou { why } = &held else {
        return Ok((report, held, None));
    };
    let doubt = why.clone();
    let may_start = may_start(unsealed);
    let on_auto = if request.investigates.is_some() {
        // An investigation has a rule of its own.
        decide_request(&request, &report, line, may_start)
    } else {
        decide_on_auto_run(held.clone(), &report, line, request.trust, may_start)
    };
    let starts = on_auto == Decision::Dispatch;
    Ok(if on_auto_run {
        // What still holds it may be another reason than the one passed over.
        (report, on_auto, starts.then_some(doubt))
    } else if starts {
        let why = format!("{doubt} {AUTO_RUN_WAS_OFF}");
        (report, Decision::NeedsYou { why }, None)
    } else {
        (report, held, None)
    })
}

/// Added to why a request waits, when auto run would have started it.
const AUTO_RUN_WAS_OFF: &str = "Auto run was off for this project when this was triaged.";

/// Whether the user let the order `request` investigates run unsealed, on a
/// Windows project, which cannot seal it. On auto run the investigation has
/// that permission too: it reads no more of a stranger's text than the order.
fn allowed_unsealed(request: &Request, items: &[WorkItem]) -> bool {
    request.project.is_windows()
        && request.investigates.as_ref().is_some_and(|stop| {
            items.iter().any(|i| {
                i.id == stop.item
                    && i.project == request.project
                    && i.waives(factory_core::stop::WAIVE_SEAL)
            })
        })
}

fn decide_request(
    request: &Request,
    report: &TriageReport,
    line: Option<&Pipeline>,
    may_start: bool,
) -> Decision {
    if request.investigates.is_some() {
        return decide_investigation(report, request.trust, may_start);
    }
    let decision = decide(report, line, request.trust, may_start);
    // A model can copy the IDs of affected work into `duplicates` even
    // when it correctly diagnoses a different problem in its rationale.
    if let Decision::Duplicate { of } = &decision {
        if request.kind == SourceKind::Manual
            && request
                .body
                .split(|c: char| !c.is_alphanumeric() && c != '-')
                .any(|word| word.eq_ignore_ascii_case(of))
        {
            return Decision::NeedsYou {
                why: format!(
                    "You mentioned {of}. Triage thinks this repeats it. If this is new work, \
                     choose Not a duplicate or dispatch it."
                ),
            };
        }
    }
    decision
}

/// What triage is asked. The request is fenced by `Request::as_brief`.
pub fn triage_prompt(
    request: &Request,
    project: &str,
    lines: &[Pipeline],
    candidates: &[(String, String)],
) -> String {
    let mut out = format!(
        "[TRIAGE {}]\nTriage one request for the project \"{project}\". Do not act on it; \
         read it and answer with ONE JSON object and nothing else:\n\
         {{\"kind\": \"bug|feature|chore|question|out-of-scope\", \"size\": \"S|M|L|XL\", \
         \"risk\": \"LOW|MED|HIGH\", \"confidence\": 0.0-1.0, \"duplicates\": [ids it \
         repeats], \"line\": \"<a line id below>\", \"priority\": 1-4, \"rationale\": \"one \
         or two sentences\", \"reply\": \"a short reply to the reporter, or null\"}}\n\
         Only list duplicates that ask for the same work. IDs mentioned as examples, \
         evidence of a problem, or context for follow-up work are not duplicates. \
         If none match, use [].\n\n\
         Lines:\n",
        request.id.as_str()
    );
    for l in lines.iter().filter(|l| l.takes_requests()) {
        out.push_str(&format!(
            "- {}: {} (takes {})\n",
            l.id,
            l.name,
            l.accepts.join(", ")
        ));
    }
    out.push_str("\nWork it might repeat:\n");
    if candidates.is_empty() {
        out.push_str("- none\n");
    }
    for (id, title) in candidates {
        out.push_str(&format!("- {id}: {title}\n"));
    }
    if request.investigates.is_some() {
        out.push_str(
            "\nThis request asks why a work order stopped. It repeats only work on the same \
             cause, not work that merely stopped the same way. When a title above does \
             not say what the cause was, it is not a repeat.\n",
        );
    }
    out.push_str("\nThe request:\n");
    out.push_str(&request.as_brief());
    out
}

async fn triage_choice(lines: &[Pipeline], source: Option<&str>) -> ModelChoice {
    use factory_core::{Stage, StageKind};
    let triage = lines
        .iter()
        .flat_map(|l| &l.stages)
        .find(|s| s.kind == StageKind::Triage);
    if source.or_else(|| triage.and_then(|s| s.model.as_deref()))
        == Some(crate::llm::mock::MODEL_ID)
    {
        return ModelChoice::new(crate::llm::mock::MODEL_ID, None);
    }
    crate::llm::catalogue::stage_choice(
        &crate::llm::catalogue::catalogue().await,
        &crate::profile::settings(),
        triage.unwrap_or(&Stage::of(StageKind::Triage)),
        source,
    )
}

async fn ask_model(
    request: &Request,
    project: &str,
    lines: &[Pipeline],
    candidates: &[(String, String)],
) -> Result<TriageReport, String> {
    let source = sources().ok().and_then(|f| f.triage_model);
    let choice = triage_choice(lines, source.as_deref()).await;
    let model = crate::llm::open(&choice)
        .await
        .map_err(|e| format!("the triage model would not open: {e}"))?;
    let prompt = triage_prompt(request, project, lines, candidates);
    let brief = Brief {
        system_prompt: SystemPrompt {
            city: CityBrief {
                name: project.to_string(),
                ..Default::default()
            },
            ..Default::default()
        },
        turns: vec![Turn::Message(factory_core::Message::new(
            Speaker::User,
            prompt,
        ))],
        aside: None,
        tools: Vec::new(),
        budget: Budget::FULL,
    };
    let answer = model
        .take_turn(&brief)
        .await
        .map_err(|e| format!("the triage model failed: {e}"))?;
    // The body is the whole reply; the summary is only a prefix of it, which
    // can end inside the JSON and so must not be read ahead of it.
    let text = match answer.reply {
        Reply::Spoke(draft) => draft.body,
        Reply::Acts(_) => return Err("the triage model tried to act instead of answering".into()),
    };
    let mut report = TriageReport::from_reply(&text)?;
    report.model = choice.model.clone();
    Ok(report)
}

// --------------------------------------------------------------- decisions --

enum Dispatch {
    Automatic,
    DirectReview,
    Manual { revision: usize, estimate: Estimate },
}

pub fn confirm(id: &RequestId, revision: usize, estimate: Estimate) -> Result<WorkItem, String> {
    dispatch(id, Dispatch::Manual { revision, estimate })
}

/// Validate and record under one lock so a tick and a click cannot both win.
fn dispatch(id: &RequestId, mode: Dispatch) -> Result<WorkItem, String> {
    let mut k = lock().map_err(|e| e.to_string())?;
    let index = k
        .requests
        .iter()
        .position(|r| &r.id == id)
        .ok_or("Request not found.")?;
    let mut request = k.requests[index].clone();
    let automatic = matches!(mode, Dispatch::Automatic);
    if automatic && request.state == RequestState::Ready {
        // Auto run was turned off before it started, so the doubt counts again.
        let root = Path::new(&k.root);
        if request.passed_by_auto_run.is_some() && !engine::on_auto_run(root, &request.project) {
            let why = request.passed_by_auto_run.take().unwrap_or_default();
            request.state = RequestState::NeedsYou { why: why.clone() };
            request.updated_at = Timestamp::now();
            save(root, &request).map_err(|e| e.to_string())?;
            k.requests[index] = request;
            return Err(why);
        }
    }
    let overruled = matches!(request.state, RequestState::Duplicate { .. });
    let decision = match mode {
        Dispatch::Automatic if request.state == RequestState::Ready => {
            Some(request.decision(IntakeAction::AutoDispatch))
        }
        // The PR screen explicitly requests a review, not acceptance of an estimate.
        Dispatch::DirectReview
            if matches!(request.state, RequestState::Triaging | RequestState::Ready) =>
        {
            None
        }
        Dispatch::Manual { revision, estimate }
            if revision == request.decisions.len()
                && (matches!(
                    request.state,
                    RequestState::Ready | RequestState::NeedsYou { .. }
                ) || overruled)
                && request.triage.is_some() =>
        {
            let mut decision = request.decision(if overruled {
                IntakeAction::DispatchAnyway
            } else {
                IntakeAction::Dispatch
            });
            decision.submitted = Some(estimate);
            Some(decision)
        }
        _ => return Err("This request changed. Review it again before dispatching.".into()),
    };
    let estimate = match &decision {
        Some(d) => d
            .submitted
            .clone()
            .or_else(|| d.suggested.clone())
            .ok_or("Triage is incomplete.")?,
        None => Estimate {
            size: Size::M,
            risk: Default::default(),
            line: "pr-review".into(),
        },
    };
    let line = lines::find(&estimate.line)?;
    if !request.can_use(&line) {
        return Err(format!("This request cannot use the {} line.", line.name));
    }
    let size = estimate.size;
    let triage_risk = estimate.risk;
    let untrusted_work = request.trust == Trust::Untrusted && line.builds();
    let unconfirmed = untrusted_work
        && !request.confirmed
        && decision
            .as_ref()
            .is_some_and(|d| d.action == IntakeAction::AutoDispatch);
    let unsealed = allowed_unsealed(&request, &k.items)
        && engine::on_auto_run(Path::new(&k.root), &request.project)
        && request.may_start_unconfirmed(&line, true);
    // The line may have lost its design gate since triage relied on it, or the
    // order it investigates the permission to run unsealed.
    if unconfirmed && !request.may_start_unconfirmed(&line, unsealed) {
        if request.design_waits_for_the_user(&line) {
            return Err(
                "It comes from an untrusted source, and a Windows project cannot isolate it."
                    .into(),
            );
        }
        return Err(format!(
            "It comes from an untrusted source, and the {} line would change code before a \
             design is approved.",
            line.name
        ));
    }
    let assessed = assess(&RiskSignals {
        size,
        untrusted_work,
        ..Default::default()
    });
    let mut reasons = assessed.reasons;
    if triage_risk > assessed.risk {
        reasons.insert(
            0,
            format!("Estimated at dispatch: {} risk.", triage_risk.label()),
        );
    }
    let risk = triage_risk.max(assessed.risk);
    // Dispatching it himself does not approve a design nobody has written yet.
    let design_needs_user = request.design_waits_for_the_user(&line);

    let text = request.as_brief();
    let item = engine::create_locked(&mut k, &request.project, &text, line, |item| {
        item.title = request.title.clone();
        item.size = size;
        item.risk = risk;
        item.risk_reasons = reasons;
        item.from_request = Some(request.id.clone());
        item.dispatch_receipt = Some(Box::new(DispatchReceipt {
            revision: request.decisions.len(),
            decision: decision.map(|mut d| {
                d.applied = Some(Estimate { risk, ..estimate });
                d.item = Some(item.id.clone());
                d
            }),
        }));
        item.external = request.external.clone();
        item.fixes = request.fixes.clone();
        item.since = request.since.clone();
        item.depends_on = request.depends_on.clone();
        if let Some(doubt) = request.passed_by_auto_run.as_ref().filter(|_| automatic) {
            item.log(
                item.created_at,
                factory_core::work::TrailKind::Skipped,
                format!("Triage approved by auto run. Without it, this would have waited: {doubt}"),
            );
        }
        // Text from a stranger steers this work: it gets a machine of its
        // own, with nothing of the user's it was not given.
        if untrusted_work {
            item.isolation = Some(factory_core::Isolation::Sealed);
        }
        if let Some(stop) = request.investigates.as_ref().filter(|_| unsealed) {
            item.waived.push(factory_core::stop::WAIVE_SEAL.into());
            item.log(
                item.created_at,
                factory_core::work::TrailKind::Note,
                format!(
                    "Runs on this machine without isolation, as you allowed for {}.",
                    stop.item
                ),
            );
        }
        item.design_needs_user = design_needs_user;
        if let Some(chosen) = request.isolation_choice {
            item.isolation_choice = Some(chosen);
            item.log(
                item.created_at,
                factory_core::work::TrailKind::Note,
                format!(
                    "Its isolation is what you chose before the restart: {}.",
                    chosen.level_name()
                ),
            );
        }
    })?;
    record_dispatch(
        Path::new(&k.root),
        &mut request,
        &item,
        item.dispatch_receipt
            .as_deref()
            .expect("set at order creation"),
    );
    k.requests[index] = request;
    engine::nudge();
    Ok(item)
}

fn record_dispatch(root: &Path, request: &mut Request, item: &WorkItem, receipt: &DispatchReceipt) {
    if let RequestState::Duplicate { of } = &request.state {
        if !request.not_duplicate_of.contains(of) {
            request.not_duplicate_of.push(of.clone());
        }
    }
    request.confirmed |= !matches!(
        receipt.decision.as_ref().map(|d| d.action),
        Some(IntakeAction::AutoDispatch)
    );
    if let Some(d) = &receipt.decision {
        request.decisions.push(d.clone());
    }
    request.state = RequestState::Dispatched {
        item: item.id.clone(),
    };
    request.updated_at = item.created_at;
    // The order and its receipt are already durable. Don't report a failed
    // dispatch to the caller or invite another attempt.
    if let Err(e) = save(root, request) {
        leptos::logging::warn!(
            "Could not save dispatch of {} to {}: {e}; will recover on open",
            request.id,
            item.id
        );
    }
}

/// What a pull request, issue or advisory set aside as seen is closed with.
pub const SEEN_NOTE: &str = "Seen, no action. A new commit or comment brings it back.";

/// The base key (`pr:o/r#4`) an external key is about, without any
/// re-review or reopening suffix.
fn base_key(key: &str) -> &str {
    key.split(['@', '~']).next().unwrap_or(key)
}

/// How `external` stands on GitHub now, as a seen-only mark. Refuses when
/// GitHub cannot be read: a guessed mark would bring it back at once, or never.
pub async fn seen_mark(
    project: &CityId,
    external: &External,
) -> Result<factory_core::ReviewedMark, String> {
    let root = {
        let k = lock().map_err(|e| e.to_string())?;
        k.city(project)
            .map(|c| c.checkout(&k.root))
            .ok_or("No such project in this factory.")?
    };
    let unread = |e| format!("Could not read it from GitHub, so it is not set aside: {e}");
    let mut l = read_one(&root, external.kind(), external.reference())
        .await
        .map_err(unread)?;
    if external.kind() == ExternalKind::Advisory {
        l.comments = github::advisory_comments(&root, &l.reference)
            .await
            .map_err(unread)?;
    }
    Ok(factory_core::ReviewedMark {
        head: l.head,
        comments: l.comments,
        at: Timestamp::now(),
        seen_only: true,
    })
}

/// Sets a request from GitHub aside as seen: records it as a closed work
/// order carrying a seen-only mark, so intake watches it, and closes the
/// request.
pub async fn set_aside(id: &RequestId) -> Result<Request, String> {
    let r = request(id).ok_or_else(|| format!("{} is not in this factory.", id.as_str()))?;
    if !r.state.is_open() {
        return Err(format!("{} is not waiting in intake.", id.as_str()));
    }
    let ext = r
        .external
        .clone()
        .ok_or("Only a pull request, issue or advisory can be set aside as seen.")?;
    let mark = seen_mark(&r.project, &ext).await?;
    let pull = ext.key.starts_with("pr:");
    let watched = External {
        key: base_key(&ext.key).to_string(),
        ..ext
    };
    engine::record_settled(
        &r.project,
        &r.title,
        if pull {
            Pipeline::pr_review()
        } else {
            Pipeline::feature()
        },
        |item| {
            item.title = r.title.clone();
            item.external = Some(watched);
            item.reviewed = Some(mark);
        },
        factory_core::flow::Event::Answered {
            note: SEEN_NOTE.into(),
        },
    )?;
    close(id, "Seen, no action.", Some(IntakeAction::Seen))
}

pub fn decline(id: &RequestId, reason: &str) -> Result<Request, String> {
    close(id, reason, Some(IntakeAction::Decline))
}

fn close(id: &RequestId, reason: &str, action: Option<IntakeAction>) -> Result<Request, String> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err("Say why it is declined, for the record.".into());
    }
    change(id, |r| {
        if !r.state.is_open() && !matches!(r.state, RequestState::Duplicate { .. }) {
            return Err("No longer waiting in intake.".into());
        }
        if let Some(action) = action {
            r.decisions.push(r.decision(action));
        }
        r.state = RequestState::Declined {
            reason: reason.to_string(),
        };
        Ok(())
    })
}

/// Whether a request's work order lets it be restarted, and if so whether
/// it must be scrapped first. An unsettled one is scrapped; one the user
/// scrapped is left as it is. One attached to a pull request may be revived
/// only while that is open (`pr_open`, asked of GitHub by the caller).
pub(crate) fn may_restart(
    item: Option<&WorkItem>,
    pr_open: Option<Result<bool, String>>,
) -> Result<bool, String> {
    let Some(item) = item else { return Ok(false) };
    if !item.state.is_settled() {
        return Ok(true);
    }
    let Some(number) = item.pull_request_number() else {
        if matches!(item.state, factory_core::ItemState::Scrapped { .. }) {
            return Ok(false);
        }
        return Err(format!(
            "{} is completed and has no pull request to revive it for.",
            item.id.as_str()
        ));
    };
    match pr_open {
        Some(Ok(true)) => Ok(false),
        Some(Ok(false)) => Err(format!(
            "PR #{number} is no longer open, so {} cannot be revived.",
            item.id.as_str()
        )),
        Some(Err(e)) => Err(format!("Could not ask GitHub about PR #{number}: {e}")),
        None => Err(format!("Could not ask GitHub about PR #{number}.")),
    }
}

/// Refuses unless `item` is the order `id` became last. A page still open on an
/// older one must not scrap or steer what came after it.
pub fn is_latest_order(id: &RequestId, item: &WorkItemId) -> Result<(), String> {
    match request(id).map(|r| r.state) {
        Some(RequestState::Dispatched { item: latest }) if &latest == item => Ok(()),
        Some(RequestState::Dispatched { item: latest }) => Err(format!(
            "{} has become {latest} since. Open that instead.",
            id.as_str()
        )),
        _ => Err(format!(
            "{} is back in intake, so {item} can no longer be changed.",
            id.as_str()
        )),
    }
}

/// Takes a request back to the very start: scraps the work order it was
/// dispatched as, if that is still unsettled, and sends it through triage
/// again with nothing confirmed. A completed work order is revived this way
/// only while its pull request is still open. The isolation the user picked for
/// the order goes with it.
pub async fn restart(id: &RequestId) -> Result<Request, String> {
    let r = request(id).ok_or_else(|| format!("{} is not in this factory.", id.as_str()))?;
    let mut depends_on = r.depends_on.clone();
    let mut isolation_choice = r.isolation_choice;
    if let RequestState::Dispatched { item } = &r.state {
        let found = engine::item(item);
        // What the user has the order waiting for now, not when it was filed.
        // A fix its agent asked for is not carried: a new agent may not need it.
        if let Some(i) = &found {
            depends_on = i.depends_on.clone();
            depends_on.retain(|d| d.is_open() && !d.by_agent);
            isolation_choice = i.next_isolation.or(i.isolation_choice);
        }
        let pr_open = match &found {
            Some(i) if i.state.is_settled() => {
                match (i.pull_request_number(), engine::project_root(&i.project)) {
                    (Some(n), Some(root)) => Some(
                        github::pull_state(&root, n)
                            .await
                            .map(|s| matches!(s, github::PullState::Open { .. })),
                    ),
                    _ => None,
                }
            }
            _ => None,
        };
        if may_restart(found.as_ref(), pr_open)? {
            engine::apply(
                item,
                factory_core::flow::Event::Verdict(factory_core::Verdict::Scrap {
                    reason: dependency::RESTARTED.into(),
                }),
            )?;
        }
    }
    let previous = r.state;
    let r = change(id, |r| {
        if r.state != previous {
            return Err("This request changed.".into());
        }
        r.decisions.push(r.decision(IntakeAction::Restart));
        r.state = RequestState::Triaging;
        r.triage = None;
        r.trouble = None;
        r.confirmed = false;
        r.depends_on = depends_on;
        r.isolation_choice = isolation_choice;
        Ok(())
    })?;
    engine::nudge();
    Ok(r)
}

/// Every request or item triage says `r` repeats: the one it was held as a
/// repeat of, and all those triage listed. Empty if it is not held as one.
pub(crate) fn claimed_repeats(r: &Request) -> Vec<String> {
    let listed = r.triage.iter().flat_map(|t| t.duplicates.iter().cloned());
    let mut all: Vec<String> = match &r.state {
        RequestState::Duplicate { of } => std::iter::once(of.clone()).chain(listed).collect(),
        RequestState::NeedsYou { .. } => listed.collect(),
        _ => Vec::new(),
    };
    let mut seen = Vec::new();
    all.retain(|id| {
        let new = !seen.contains(id);
        seen.push(id.clone());
        new
    });
    all
}

/// The user says a request triage held as a repeat is not one: it is
/// triaged again on its own, and never named a repeat of that one again.
pub fn overrule_duplicate(id: &RequestId) -> Result<Request, String> {
    let r = change(id, |r| {
        let repeats = claimed_repeats(r);
        if repeats.is_empty() {
            return Err(format!("{} is not held as a repeat.", id.as_str()));
        }
        r.decisions.push(r.decision(IntakeAction::NotDuplicate));
        for of in &repeats {
            if !r.not_duplicate_of.contains(of) {
                r.not_duplicate_of.push(of.clone());
            }
        }
        r.state = RequestState::Triaging;
        r.triage = None;
        r.trouble = None;
        Ok(())
    })?;
    engine::nudge();
    Ok(r)
}

/// The user picks what a request's order will wait for. Like [`edit`], it leaves
/// `updated_at` alone: a new one would discard his unsubmitted edits on the page.
pub(super) fn set_dependencies(id: &RequestId, wanted: &[String]) -> Result<(), String> {
    let mut k = lock().map_err(|e| e.to_string())?;
    let index = k
        .requests
        .iter()
        .position(|r| &r.id == id)
        .ok_or_else(|| format!("{id} is not in this factory."))?;
    let mut next = k.requests[index].clone();
    if !super::dependencies::still_changeable(&next.state) {
        return Err(format!("{id} is no longer waiting in intake."));
    }
    next.depends_on =
        dependency::choose(id.as_str(), &next.depends_on, wanted, &k.items, &k.requests)?;
    save(Path::new(&k.root), &next).map_err(|e| format!("Could not record {id}: {e}"))?;
    k.requests[index] = next;
    Ok(())
}

/// Sends a request back through triage.
pub fn retriage(id: &RequestId) -> Result<Request, String> {
    let r = change(id, |r| {
        if !matches!(
            r.state,
            RequestState::NeedsYou { .. } | RequestState::Ready | RequestState::Duplicate { .. }
        ) {
            return Err("No longer awaiting a decision.".into());
        }
        r.decisions.push(r.decision(IntakeAction::Retriage));
        r.state = RequestState::Triaging;
        r.triage = None;
        r.trouble = None;
        Ok(())
    })?;
    engine::nudge();
    Ok(r)
}

/// Gives a settled, accepted pull-request review that was never posted the
/// mark of the head `plan_head` its plan read, so the pull request is watched
/// like a posted review. A review accepted at QC rather than posted left none,
/// and without one a pull request that moved on was never raised again.
/// Anything else -- scrapped, still open, already marked -- is left alone.
pub(crate) fn backfill_mark(item: &mut WorkItem, plan_head: &str) {
    let accepted = matches!(item.state, factory_core::ItemState::Done { .. });
    let pull = item
        .external
        .as_ref()
        .is_some_and(|e| e.key.starts_with("pr:"));
    if accepted && pull && item.reviewed.is_none() && !plan_head.is_empty() {
        item.reviewed = Some(factory_core::ReviewedMark {
            head: plan_head.to_string(),
            comments: 0,
            at: Timestamp::now(),
            seen_only: false,
        });
    }
}

/// Fills in the mark [`backfill_mark`] describes for the item about `base`,
/// from the head its review plan read.
fn backfill_accepted(project: &CityId, base: &str) -> Result<(), String> {
    let found = {
        let k = lock().map_err(|e| e.to_string())?;
        factory_core::sync::Local::of(&k.items, project, base).and_then(|(i, _)| {
            let head = k
                .plan(i.run.as_ref()?)?
                .workspace
                .mode
                .pull_request()?
                .head_sha
                .clone();
            Some((i.id.clone(), head))
        })
    };
    let Some((id, head)) = found else {
        return Ok(());
    };
    engine::amend(&id, |i| {
        let mut next = i.clone();
        backfill_mark(&mut next, &head);
        (next.reviewed != i.reviewed).then_some(next)
    })?;
    Ok(())
}

#[tokio::test]
async fn triage_and_lines_inherit_the_same_saved_model_until_overridden() {
    use crate::factory_api::{reset_stage_default, stage_defaults};
    use crate::llm::catalogue::{tests::option, TEST_CATALOGUE};
    use factory_core::{CredentialState, ModelCatalogue, ModelEffort, StageKind};
    let dir = tempfile::tempdir().unwrap();
    let _profile = crate::profile::testing::Profile::at(dir.path());
    let catalogue = ModelCatalogue {
        options: vec![
            option("astra", false),
            option("opus", true),
            option("haiku", false),
        ],
        default_id: "opus".into(),
        pinned_offline: false,
        credential: CredentialState::Ready,
        detail: String::new(),
    };
    TEST_CATALOGUE
        .scope(catalogue, async {
            crate::profile::remember_preferences(&crate::api::Preferences {
                model: Some("astra".into()),
                ..Default::default()
            })
            .unwrap();
            assert_eq!(triage_choice(&[], None).await.model, "astra");
            let mut lines = [Pipeline::feature()];
            lines[0].stages[0].model = Some("opus".into());
            assert_eq!(triage_choice(&lines, None).await.model, "opus");
            assert_eq!(triage_choice(&lines, Some("haiku")).await.model, "haiku");
            crate::profile::remember_stage_model(StageKind::Review, Some("opus".into())).unwrap();
            crate::profile::remember_stage_effort(StageKind::Review, Some(ModelEffort::Low))
                .unwrap();
            for row in stage_defaults().await.unwrap() {
                assert_eq!(row.inherited, "astra");
                assert!(row.from_profile);
                assert_eq!(
                    row.model,
                    if row.kind == StageKind::Review {
                        "opus"
                    } else {
                        "astra"
                    }
                );
            }
            reset_stage_default(StageKind::Review).await.unwrap();
            assert!(stage_defaults()
                .await
                .unwrap()
                .iter()
                .all(|row| row.model == "astra" && row.effort.is_none()));
            crate::profile::remember_preferences(&crate::api::Preferences::default()).unwrap();
            assert_eq!(triage_choice(&[], None).await.model, "haiku");
        })
        .await;
}

#[cfg(test)]
mod pr_tests {
    use super::latest_mark;

    /// Only what opens new work waits for room under the limit; closing and
    /// marking still follow GitHub, which is what frees room.
    #[test]
    fn only_new_work_counts_against_the_open_limit() {
        use factory_core::sync::Sync;
        assert!(super::takes_in(&Sync::Create));
        assert!(super::takes_in(&Sync::Reopen));
        assert!(super::takes_in(&Sync::Rereview { since: "h".into() }));
        assert!(!super::takes_in(&Sync::Close { note: "x" }));
        assert!(!super::takes_in(&Sync::Remark));
        assert!(!super::takes_in(&Sync::CreateReviewed));
    }

    /// WO-171: a request set aside is watched under the pull request's own
    /// key, whichever re-review or reopening it arrived as.
    #[test]
    fn set_aside_watches_the_base_key() {
        assert_eq!(super::base_key("pr:o/r#4"), "pr:o/r#4");
        assert_eq!(super::base_key("pr:o/r#4@abc+3"), "pr:o/r#4");
        assert_eq!(super::base_key("issue:o/r#9~12"), "issue:o/r#9");
    }
    use factory_core::{CityId, External, Pipeline, ReviewedMark, WorkItem, WorkItemId};

    fn review(n: u64, key: &str, mark: Option<&str>) -> WorkItem {
        let mut i = WorkItem::new(
            WorkItemId::new(format!("WO-{n}")),
            CityId::new("p"),
            "r",
            Pipeline::pr_review(),
            None,
        );
        i.external = Some(External {
            key: key.into(),
            number: 4,
            url: String::new(),
        });
        i.reviewed = mark.map(|h| ReviewedMark {
            head: h.into(),
            comments: 1,
            at: None,
            seen_only: false,
        });
        i
    }

    /// WO-149 (PR 56): a review accepted at QC without being posted left no
    /// mark, so when the pull request moved on no re-review was raised and the
    /// open pull request was shown nowhere. A poll must fill in the mark from
    /// the head the review's plan read, and then raise the re-review.
    #[test]
    fn an_accepted_unposted_review_comes_back_when_the_pull_request_moves() {
        use factory_core::sync::{reconcile, Local, Remote, RemoteState, Sync};
        let p = CityId::new("p");
        let base = "pr:o/r#4";
        let mut accepted = review(1, base, None);
        accepted.state = factory_core::ItemState::Done {
            note: "Every stage is done.".into(),
        };
        let moved = Remote {
            state: RemoteState::Open,
            draft: false,
            head: "h2".into(),
            activity: 0,
            reviewed: None,
            awaiting_author: false,
            heard_from_viewer: false,
            reviewed_since: None,
        };
        let mut items = vec![accepted];
        super::backfill_mark(&mut items[0], "h1");
        let (_, local) = Local::of(&items, &p, base).unwrap();
        assert_eq!(
            reconcile(&moved, Some(&local)),
            Some(Sync::Rereview { since: "h1".into() }),
            "PR moved past the accepted review; it must come back"
        );
        // Unmoved, but GitHub never heard from him (WO-158, PR 62): it
        // still needs his review there, so it comes back.
        let still = Remote {
            head: "h1".into(),
            ..moved.clone()
        };
        assert_eq!(reconcile(&still, Some(&local)), Some(Sync::Reopen));
        // Unmoved and he did post: nothing to raise.
        let posted = Remote {
            heard_from_viewer: true,
            ..still.clone()
        };
        assert_eq!(reconcile(&posted, Some(&local)), None);

        // A scrapped review stays the user's call: no mark, nothing raised.
        let mut scrapped = review(2, base, None);
        scrapped.state = factory_core::ItemState::Scrapped {
            reason: "no".into(),
        };
        let mut items = vec![scrapped];
        super::backfill_mark(&mut items[0], "h1");
        assert!(items[0].reviewed.is_none());
        let (_, local) = Local::of(&items, &p, base).unwrap();
        assert_eq!(reconcile(&moved, Some(&local)), None);
    }

    #[test]
    fn provisional_estimates_use_compatible_hints_and_source_risk() {
        use factory_core::{Request, Risk, Size};
        let mut r: Request = serde_json::from_value(serde_json::json!({
            "id":"RQ-1", "project":"p", "source":"issues", "kind":"github-issues",
            "title":"Broken link", "body":"", "trust":"untrusted", "state":"Triaging",
            "line_hint":"feature"
        }))
        .unwrap();
        let lines = Pipeline::built_ins();
        let report = super::fallback(&r, &lines);
        assert_eq!((report.size, report.risk), (Size::M, Risk::High));
        assert_eq!(report.line, "feature");
        assert!(matches!(
            factory_core::intake::decide(&report, Some(&Pipeline::feature()), r.trust, false),
            factory_core::intake::Decision::NeedsYou { .. }
        ));
        r.line_hint = Some("pr-review".into());
        assert_eq!(super::fallback(&r, &lines).line, "bug-fix");
        assert!(super::fallback(&r, &[Pipeline::pr_review()])
            .line
            .is_empty());
    }

    #[test]
    fn a_fix_goes_on_the_line_triage_picked_if_it_builds() {
        let lines = [
            Pipeline::bug_fix(),
            Pipeline::feature(),
            Pipeline::pr_review(),
        ];
        assert_eq!(super::pick_fix_line(&lines, Some("feature")).id, "feature");
        assert_eq!(
            super::pick_fix_line(&lines, Some("pr-review")).id,
            "bug-fix"
        );
        assert_eq!(super::pick_fix_line(&lines, Some("nope")).id, "bug-fix");
        assert_eq!(super::pick_fix_line(&lines, None).id, "bug-fix");
        assert_eq!(super::pick_fix_line(&[], None).id, "bug-fix");
    }

    #[test]
    fn the_newest_review_of_a_pull_request_decides_whether_it_comes_back() {
        let p = CityId::new("p");
        let base = "pr:o/r#4";
        assert_eq!(latest_mark(&[], &p, base), None, "never reviewed");
        let first = review(1, base, Some("a"));
        assert_eq!(
            latest_mark(std::slice::from_ref(&first), &p, base)
                .unwrap()
                .head,
            "a"
        );
        // A re-review under way, not yet filed: nothing to raise again.
        let again = review(2, &format!("{base}@b+2"), None);
        assert_eq!(latest_mark(&[first.clone(), again], &p, base), None);
        let filed = review(2, &format!("{base}@b+2"), Some("b"));
        assert_eq!(latest_mark(&[first, filed], &p, base).unwrap().head, "b");
        // Another pull request is not mistaken for this one.
        assert_eq!(
            latest_mark(&[review(3, "pr:o/r#40", Some("z"))], &p, base),
            None
        );
    }
}

#[cfg(test)]
mod restart_tests {
    use super::may_restart;
    use factory_core::intake::External;
    use factory_core::{CityId, ItemState, Pipeline, WorkItem, WorkItemId};

    fn item(settled: bool, pr: bool) -> WorkItem {
        let mut i = WorkItem::new(
            WorkItemId::numbered(7),
            CityId::new("web"),
            "A change",
            Pipeline::feature(),
            None,
        );
        if settled {
            i.state = ItemState::Scrapped {
                reason: "done with".into(),
            };
        }
        if pr {
            i.external = Some(External {
                key: "pr:o/r#40".into(),
                number: 40,
                url: String::new(),
            });
        }
        i
    }

    #[test]
    fn an_unsettled_work_order_is_scrapped_first() {
        assert_eq!(may_restart(Some(&item(false, false)), None), Ok(true));
        assert_eq!(may_restart(None, None), Ok(false));
    }

    #[test]
    fn a_completed_work_order_is_revived_only_while_its_pr_is_open() {
        let done = item(true, true);
        assert_eq!(may_restart(Some(&done), Some(Ok(true))), Ok(false));
        assert!(may_restart(Some(&done), Some(Ok(false))).is_err());
        assert!(may_restart(Some(&done), Some(Err("gh down".into()))).is_err());
        let mut shipped = item(true, false);
        shipped.state = ItemState::Done {
            note: "done".into(),
        };
        assert!(may_restart(Some(&shipped), None).is_err());
    }

    #[test]
    fn a_scrapped_work_order_without_a_pr_is_restarted_as_it_is() {
        assert_eq!(may_restart(Some(&item(true, false)), None), Ok(false));
    }
}
