//! The opened folder and the projects in it, as scanned from disk.

use super::*;
use serde::{Deserialize, Serialize};

/// The dev folder the user has opened. Everything else hangs off this.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Kingdom {
    /// Display name, normally the folder's own name.
    pub name: String,
    /// Absolute path to the dev folder on the host machine.
    pub root: String,
    pub cities: Vec<City>,
    /// Explicit registrations, including any unavailable on this open.
    /// None in a proving ground or a sandbox, where external paths are forbidden.
    #[serde(default)]
    pub windows_projects: Option<Vec<WindowsProject>>,
    pub plans: Vec<Plan>,
    /// True when this kingdom is a seeded proving ground rather than real work.
    ///
    /// The UI renders this loudly. A synthetic fixture is *designed* to be
    /// indistinguishable from a real one on the map, which makes an unlabelled
    /// one a trap -- for the user glancing at it, and equally for a model shown
    /// a screenshot of it later. Same instinct as `AGENTS.md` being explicit
    /// about what is real versus faked, applied to the running UI.
    #[serde(default)]
    pub sandbox: bool,
    /// Every work item the factory has taken in, oldest first.
    ///
    /// Kept beside the plans, under the same lock, because an item and the
    /// run working on it change together.
    #[serde(default)]
    pub items: Vec<crate::work::WorkItem>,
    /// Every request intake has received, oldest first.
    #[serde(default)]
    pub requests: Vec<crate::intake::Request>,
}

/// One browser test a plan ran, as [`Kingdom::browser_tests_of`] reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct BrowserTestRun {
    /// The tester's own plan, whose conversation is the whole session.
    pub plan: PlanId,
    /// What it was asked to check.
    pub task: String,
    pub status: PlanStatus,
    /// Its last words: the PASS/FAIL report, once it has one. None if it never
    /// had a browser, because then it is not a verdict on the page.
    pub report: Option<String>,
    /// Set when it was left without a browser.
    pub no_browser: Option<NoBrowser>,
    /// Workspace-relative paths of the screenshots it took.
    pub screenshots: Vec<String>,
}

/// What left a tester without a browser. See [`Plan::left_without_browser`].
#[derive(Debug, Clone, PartialEq)]
pub struct NoBrowser {
    pub why: String,
    /// Whether it had one earlier, so what it checked until then counts.
    pub had_one: bool,
}

impl std::fmt::Display for NoBrowser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = match self.had_one {
            false => "Not tested: the browser could not be started.",
            true => {
                "Not finished: the browser stopped and could not be started again. \
                 Anything not checked before that was not tested."
            }
        };
        write!(f, "{what} {}", self.why)
    }
}

impl Kingdom {
    /// An empty kingdom, shown before any folder has been chosen.
    pub fn unopened() -> Self {
        Self {
            name: "No folder".into(),
            root: String::new(),
            cities: Vec::new(),
            windows_projects: None,
            plans: Vec::new(),
            sandbox: false,
            items: Vec::new(),
            requests: Vec::new(),
        }
    }

    pub fn request(&self, id: &crate::intake::RequestId) -> Option<&crate::intake::Request> {
        self.requests.iter().find(|r| &r.id == id)
    }

    pub fn item(&self, id: &crate::work::WorkItemId) -> Option<&crate::work::WorkItem> {
        self.items.iter().find(|i| &i.id == id)
    }

    pub fn is_open(&self) -> bool {
        !self.root.is_empty()
    }

    pub fn project_label(&self, project: &City) -> String {
        if self
            .windows_projects
            .as_ref()
            .is_some_and(|list| list.iter().any(|p| p.id == project.id))
        {
            format!("{} · Windows", project.name)
        } else {
            project.name.clone()
        }
    }

    pub fn city(&self, id: &CityId) -> Option<&City> {
        self.cities.iter().find(|c| &c.id == id)
    }

    /// Plans drawn up in a given city.
    ///
    /// Subagents are excluded, and this is the reader that decides it for the
    /// map. A subagent holds no worktree of its own -- it works in its parent's
    /// -- so a second pip on the same city would draw one piece of work twice.
    pub fn plans_in<'a>(&'a self, id: &'a CityId) -> impl Iterator<Item = &'a Plan> + 'a {
        self.plans
            .iter()
            .filter(move |p| &p.city == id && !p.is_subagent() && !p.is_discussion())
    }

    /// The subagents one call sent, in the order they were sent.
    ///
    /// Keyed by the tool call as well as the parent, so a plan that sends
    /// subagents twice does not show the first round's under the second round's
    /// call.
    ///
    /// This is the *only* way the parent's conversation finds its subagents,
    /// and the direction is deliberate: the link is a field on the subagent
    /// rather than a list on the [`ToolCall`], so there is one place it can be
    /// wrong. A list on the tool call would have to be kept in step with the
    /// plans themselves, and the failure -- a named subagent that does not
    /// exist, or a subagent no call admits to -- would be silent.
    pub fn subagents_of<'a>(
        &'a self,
        parent: &'a PlanId,
        tool_call: &'a str,
    ) -> impl Iterator<Item = &'a Plan> + 'a {
        self.plans.iter().filter(move |p| match &p.spawned_by {
            Some(subagent) => &subagent.parent == parent && subagent.tool_call == tool_call,
            None => false,
        })
    }

    /// Every browser test a plan ran, in the order it ran them: what each
    /// tester was asked, its own conversation, its last words and the
    /// screenshots it took. A review's findings card shows these so the user
    /// can see for himself that the change works, not only read that it does.
    pub fn browser_tests_of(&self, parent: &PlanId) -> Vec<BrowserTestRun> {
        let Some(plan) = self.plan(parent) else {
            return Vec::new();
        };
        self.browser_tests_in(parent, &plan.transcript)
    }

    /// The screenshots from the browser tests that belong to the plan's latest
    /// piece of work, and not to an earlier attempt at it.
    ///
    /// With `reported`, that is the tests run between the last two
    /// `report_stage` calls -- the ones behind the report the user is reading.
    /// Without it, the tests since the user last spoke, which is what a plain
    /// conversation's final answer rests on.
    pub fn latest_browser_shots(&self, parent: &PlanId, reported: bool) -> Vec<String> {
        let Some(plan) = self.plan(parent) else {
            return Vec::new();
        };
        let t = &plan.transcript;
        let (start, end) = if reported {
            let reports: Vec<usize> = t
                .iter()
                .enumerate()
                .filter(|(_, e)| matches!(e, Entry::Tool(c) if c.tool == "report_stage"))
                .map(|(i, _)| i)
                .collect();
            match reports.as_slice() {
                [] => (0, t.len()),
                [only] => (0, *only),
                [.., before, last] => (*before + 1, *last),
            }
        } else {
            let start = t
                .iter()
                .rposition(|e| matches!(e, Entry::Message(m) if m.speaker == Speaker::User))
                .map_or(0, |i| i + 1);
            (start, t.len())
        };
        self.browser_tests_in(parent, &t[start..end])
            .into_iter()
            .flat_map(|run| run.screenshots)
            .collect()
    }

    fn browser_tests_in(&self, parent: &PlanId, entries: &[Entry]) -> Vec<BrowserTestRun> {
        let mut out = Vec::new();
        for entry in entries {
            let Entry::Tool(call) = entry else { continue };
            if call.tool != "browser_test" {
                continue;
            }
            for tester in self.subagents_of(parent, &call.id) {
                let mut screenshots = Vec::new();
                let mut report = None;
                for e in &tester.transcript {
                    match e {
                        Entry::Tool(t) => screenshots.extend(
                            t.artifacts()
                                .iter()
                                .filter(|a| a.is_image())
                                .map(|a| a.path.clone()),
                        ),
                        Entry::Message(m)
                            if m.speaker == Speaker::Assistant && !m.body.trim().is_empty() =>
                        {
                            report = Some(m.body.clone());
                        }
                        _ => {}
                    }
                }
                let no_browser = tester.left_without_browser();
                if no_browser.as_ref().is_some_and(|n| !n.had_one) {
                    report = None;
                }
                out.push(BrowserTestRun {
                    plan: tester.id.clone(),
                    task: tester.prompt.clone(),
                    status: tester.status,
                    report,
                    no_browser,
                    screenshots,
                });
            }
        }
        out
    }

    /// Files a plan into the kingdom, replacing whatever was there under its id.
    ///
    /// The receiving half of push: the server publishes a whole plan and the
    /// browser absorbs it. Replacing rather than merging is the point -- see
    /// `events.rs` for why the wire carries whole plans rather than deltas.
    ///
    /// An unknown id is appended rather than dropped, so a plan opened in one
    /// tab appears in another without a full refetch.
    pub fn insert(&mut self, plan: Plan) {
        match self.plans.iter_mut().find(|p| p.id == plan.id) {
            Some(existing) => *existing = plan,
            None => self.plans.push(plan),
        }
    }

    /// Applies a pulse to the plan it names, if this kingdom holds it.
    ///
    /// Returns false when it does not -- a plan opened in another tab, most
    /// likely -- which the browser reads as "refetch", because a pulse carries
    /// too little to invent a plan from and inventing a half-one would put a row
    /// in the rail that leads to an empty conversation.
    ///
    /// Only the fields a pulse actually carries are touched. Everything else on
    /// the plan -- above all its transcript -- is left exactly as it was, which
    /// is what makes this safe to apply to the very plan whose conversation is open:
    /// the two sockets write different parts of the same record and cannot
    /// clobber each other.
    pub fn apply(&mut self, pulse: &PlanPulse) -> bool {
        match self.plans.iter_mut().find(|p| p.id == pulse.id) {
            Some(plan) => {
                plan.title = pulse.title.clone();
                plan.status = pulse.status;
                plan.working_on = pulse.working_on.clone();
                // The stage the rail badges. It moves exactly once, on
                // approval, and it moves *without* the status moving -- so a
                // plan accepted in another tab would go on reading "Exploring"
                // here until a full refetch if this line were missing.
                plan.permissions = pulse.permissions;
                true
            }
            None => false,
        }
    }

    /// This kingdom as a list: every plan without its log ([`Plan::listed`]),
    /// and no items or requests, which the browser asks for separately.
    ///
    /// What a page opens with. The logs are nearly all of a kingdom's size and
    /// grow with every plan, so they are sent only for what the user opens.
    pub fn listing(&self) -> Self {
        Self {
            name: self.name.clone(),
            root: self.root.clone(),
            cities: self.cities.clone(),
            windows_projects: self.windows_projects.clone(),
            plans: self.plans.iter().map(Plan::listed).collect(),
            sandbox: self.sandbox,
            items: Vec::new(),
            requests: Vec::new(),
        }
    }

    /// Takes a newer [`listing`](Self::listing), keeping the logs already
    /// here, so an open conversation does not go blank.
    ///
    /// Only within one folder: another folder's plans can have the same ids.
    pub fn refresh(&mut self, listing: Self) {
        let held = std::mem::replace(self, listing);
        if held.root != self.root {
            return;
        }
        let mut logs: std::collections::HashMap<PlanId, Vec<Entry>> = held
            .plans
            .into_iter()
            .filter(|p| !p.log_omitted)
            .map(|p| (p.id, p.transcript))
            .collect();
        for plan in self.plans.iter_mut().filter(|p| p.log_omitted) {
            if let Some(log) = logs.remove(&plan.id) {
                plan.transcript = log;
                plan.log_omitted = false;
            }
        }
    }

    /// Takes the logs of `plans`, and nothing else about a plan already here.
    ///
    /// A log that is here is replaced only by a newer one: the plan's own
    /// socket may have brought a later copy while these were on their way.
    pub fn fill_logs(&mut self, plans: Vec<Plan>) {
        for plan in plans {
            match self.plans.iter_mut().find(|p| p.id == plan.id) {
                Some(held) => {
                    if held.log_omitted || plan.last_activity() > held.last_activity() {
                        held.transcript = plan.transcript;
                        held.log_omitted = plan.log_omitted;
                    }
                }
                None => self.plans.push(plan),
            }
        }
    }

    /// Every plan that worked on `item`: its runs, and the subagents under them.
    pub fn runs_of<'a>(
        &'a self,
        item: &'a crate::work::WorkItemId,
    ) -> impl Iterator<Item = &'a Plan> + 'a {
        // Indexed once: `managing_item` looks each parent up by scanning, which
        // over every plan is the square of how many there are.
        let by_id: std::collections::HashMap<&PlanId, &Plan> =
            self.plans.iter().map(|p| (&p.id, p)).collect();
        self.plans.iter().filter(move |p| {
            let mut plan = *p;
            for _ in 0..16 {
                if let Some(managed_by) = &plan.managed_by {
                    return managed_by == item;
                }
                let sent_by = plan.spawned_by.as_ref();
                match sent_by.and_then(|s| by_id.get(&s.parent)) {
                    Some(parent) => plan = parent,
                    None => return false,
                }
            }
            false
        })
    }

    pub fn plan(&self, id: &PlanId) -> Option<&Plan> {
        self.plans.iter().find(|p| &p.id == id)
    }

    /// The plan `id` works for: itself, or for a subagent the one at the top of
    /// the chain that sent it. Bounded like [`Self::managing_item`].
    pub fn root_of<'a>(&'a self, id: &'a PlanId) -> &'a PlanId {
        let mut root = id;
        for _ in 0..16 {
            match self.plan(root).and_then(|p| p.spawned_by.as_ref()) {
                Some(sent) => root = &sent.parent,
                None => break,
            }
        }
        root
    }

    /// Every plan at work in `id`'s checkout: itself, the subagents under it,
    /// and discussions of the item it runs.
    pub fn sharing_checkout(&self, id: &PlanId) -> Vec<PlanId> {
        let item = self.plan(id).and_then(|p| p.managed_by.as_ref());
        let mut all = vec![id.clone()];
        all.extend(
            self.plans
                .iter()
                .filter(|p| &p.id != id)
                .filter(|p| {
                    let root = self.root_of(&p.id);
                    let discusses = self.plan(root).and_then(|r| r.discusses.as_ref());
                    root == id || (item.is_some() && discusses == item)
                })
                .map(|p| p.id.clone()),
        );
        all
    }

    /// The work item `id` is spending for: its own, or -- for a subagent such
    /// as a browser test -- the nearest parent's. Bounded so a bad chain of
    /// parents cannot loop.
    pub fn managing_item(&self, id: &PlanId) -> Option<crate::work::WorkItemId> {
        let mut plan = self.plan(id)?;
        for _ in 0..16 {
            if let Some(item) = &plan.managed_by {
                return Some(item.clone());
            }
            plan = self.plan(&plan.spawned_by.as_ref()?.parent)?;
        }
        None
    }
}

/// A single project directory: one city in the kingdom.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct City {
    pub id: CityId,
    pub name: String,
    /// Local folder name, or the absolute WSL path of a validated registration.
    pub path: String,
    pub kind: CityKind,
    /// Whether the project is a git repository.
    pub has_git: bool,
    /// Uncommitted changes, if known.
    pub dirty_files: usize,
}

/// Only the ID and Windows path are durable. Availability is checked on open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsProject {
    pub id: CityId,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl City {
    /// An absolute project path replaces the base; local names stay relative.
    pub fn checkout(&self, root: impl AsRef<std::path::Path>) -> std::path::PathBuf {
        root.as_ref().join(&self.path)
    }
}

/// The language a file is written in, which tints it in the review drawer.
///
/// Colour is the fastest channel the user has for reading what a change
/// touches at a glance, so this is a small, visually distinct set rather than an
/// exhaustive language list; anything unrecognised falls to
/// [`Language::Other`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Language {
    Rust,
    Web,
    Python,
    Go,
    Systems,
    Shell,
    Markup,
    Style,
    Config,
    Docs,
    Other,
}

impl Language {
    /// Every language, in legend order.
    pub const ALL: [Language; 11] = [
        Language::Rust,
        Language::Web,
        Language::Python,
        Language::Go,
        Language::Systems,
        Language::Shell,
        Language::Markup,
        Language::Style,
        Language::Config,
        Language::Docs,
        Language::Other,
    ];

    /// Classifies a file by extension.
    pub fn from_path(path: &str) -> Language {
        let name = path.rsplit('/').next().unwrap_or(path);

        // Extensionless files that are nonetheless recognisable.
        match name {
            "Makefile" | "Dockerfile" | "Justfile" | "justfile" => return Language::Config,
            "LICENSE" | "NOTICE" | "AUTHORS" => return Language::Docs,
            _ => {}
        }

        let ext = match name.rsplit_once('.') {
            // A leading dot means a dotfile, not an extension.
            Some((stem, ext)) if !stem.is_empty() => ext.to_ascii_lowercase(),
            _ => return Language::Config,
        };

        match ext.as_str() {
            "rs" => Language::Rust,
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "vue" | "svelte" => Language::Web,
            "py" | "pyi" | "ipynb" => Language::Python,
            "go" => Language::Go,
            "c" | "h" | "cc" | "cpp" | "hpp" | "cxx" | "zig" | "java" | "kt" | "swift" | "cs" => {
                Language::Systems
            }
            "sh" | "bash" | "zsh" | "fish" | "ps1" | "bat" => Language::Shell,
            "html" | "htm" | "xml" | "svg" | "jsx.html" => Language::Markup,
            "css" | "scss" | "sass" | "less" | "styl" => Language::Style,
            "toml" | "json" | "yaml" | "yml" | "ini" | "cfg" | "conf" | "lock" | "env" => {
                Language::Config
            }
            "md" | "mdx" | "txt" | "rst" | "adoc" => Language::Docs,
            _ => Language::Other,
        }
    }

    /// The building's face colour.
    ///
    /// Deliberately avoids the status palette (green/amber/red), which is
    /// reserved for what agents are doing; language colour says what the code
    /// *is*. The third axis is [`crate::palette`], which says *which agent* --
    /// see its docs for why the three may not be collapsed into one another,
    /// and for the test that keeps them apart.
    pub fn tint(&self) -> &'static str {
        match self {
            Language::Rust => "#fb923c",
            Language::Web => "#38bdf8",
            Language::Python => "#60a5fa",
            Language::Go => "#2dd4bf",
            Language::Systems => "#c084fc",
            Language::Shell => "#a3e635",
            Language::Markup => "#f472b6",
            Language::Style => "#818cf8",
            Language::Config => "#94a3b8",
            Language::Docs => "#cbd5e1",
            Language::Other => "#546076",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Language::Rust => "Rust",
            Language::Web => "JS/TS",
            Language::Python => "Python",
            Language::Go => "Go",
            Language::Systems => "Systems",
            Language::Shell => "Shell",
            Language::Markup => "Markup",
            Language::Style => "Styles",
            Language::Config => "Config",
            Language::Docs => "Docs",
            Language::Other => "Other",
        }
    }
}

/// What sort of project a city is, inferred from marker files.
///
/// Only named to the model today, but it is the natural
/// hook for per-stack behaviour later, e.g. knowing that two Rust cities will
/// contend for the same `~/.cargo` lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CityKind {
    Rust,
    Node,
    Python,
    Go,
    Mixed,
    Unknown,
}

impl CityKind {
    pub fn label(&self) -> &'static str {
        match self {
            CityKind::Rust => "Rust",
            CityKind::Node => "Node",
            CityKind::Python => "Python",
            CityKind::Go => "Go",
            CityKind::Mixed => "Mixed",
            CityKind::Unknown => "Unknown",
        }
    }
}
