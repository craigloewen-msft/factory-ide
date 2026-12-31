//! Where a plan works: its checkout, its isolation, and the resources it reaches.

use serde::{Deserialize, Serialize};

/// How isolated a plan's working copy is.
///
/// This is the user's answer to "can this agent trample the folder I am in?".
/// It is chosen per prompt because the honest answer differs per prompt: a
/// survey wants the folder as it stands, a change wants somewhere of its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspaceMode {
    /// A throwaway worktree cut from the city's current HEAD, or from its
    /// upstream when HEAD is only behind it.
    Fresh,
    /// A named branch, checked out into its own worktree.
    Branch(String),
    /// The project directory itself. No isolation.
    InPlace,
    /// A pull request, fetched from its remote and checked out into a worktree
    /// of its own, to be reviewed.
    ///
    /// A variant here rather than a [`WorkspaceMode::Branch`] because it is
    /// different in every way that touches disk: the branch is fetched rather
    /// than found, it is Kingdom's own scratch name rather than the user's, it
    /// must never be merged into anything, and it is diffed against the pull
    /// request's base on the remote rather than the user's local `main`.
    PullRequest(crate::PullRequestRef),
    /// A pull request's own branch, checked out to fix what a review found.
    ///
    /// Not a [`WorkspaceMode::PullRequest`] with a flag, because everything a
    /// review guards against is exactly what this one is for: it is worked on
    /// under an approved proposal, and finishing it pushes to the pull
    /// request's branch rather than refusing to land anything. Keeping the two
    /// apart is what lets [`WorkspaceMode::pull_request`] go on meaning "a
    /// review", so no review guard had to learn a second case.
    PullRequestFix(crate::PullRequestRef),
}

impl WorkspaceMode {
    /// The pull request this workspace holds, if it is a review.
    pub fn pull_request(&self) -> Option<&crate::PullRequestRef> {
        match self {
            WorkspaceMode::PullRequest(pr) => Some(pr),
            _ => None,
        }
    }

    /// The pull request this workspace is fixing, if it is a fix plan.
    pub fn fixing(&self) -> Option<&crate::PullRequestRef> {
        match self {
            WorkspaceMode::PullRequestFix(pr) => Some(pr),
            _ => None,
        }
    }
}

impl WorkspaceMode {
    /// Short label for the prompt bar's chip and the conversation header.
    pub fn label(&self) -> String {
        match self {
            WorkspaceMode::Fresh => "fresh worktree".to_string(),
            WorkspaceMode::Branch(b) => format!("branch: {b}"),
            WorkspaceMode::InPlace => "in place".to_string(),
            WorkspaceMode::PullRequest(pr) => format!("pull request #{}", pr.number),
            WorkspaceMode::PullRequestFix(pr) => format!("fixing pull request #{}", pr.number),
        }
    }
}

impl Default for WorkspaceMode {
    /// Isolation by default: the surprising outcome should be the one the user
    /// asked for, not the one that quietly edits the folder he is sitting in.
    fn default() -> Self {
        WorkspaceMode::Fresh
    }
}

/// How far a plan is walled off from the machine and from its siblings.
///
/// A **separate axis** from [`WorkspaceMode`], deliberately, rather than more
/// variants of it. The two answer different questions -- "can this agent
/// trample the folder I am in?" and "can this agent trample the port I am
/// serving on?" -- and the honest answers are independent: a plan can want a
/// fresh worktree while still talking to the machine's real network, and a
/// plan working in place can still want its own `:3000`.
///
/// Folding them together would have made most of the combinations unsayable.
///
/// # Why one enum rather than a set of flags
///
/// The three are a **ladder**, not a menu: each rung is the one below it plus
/// more. That is what lets [`Self::is_isolated`] stay a single question every
/// existing call site already asks, and it is why a plan cannot ask for its own
/// filesystem while sharing the user's network -- a combination nothing wants
/// and every caller would have to think about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum Isolation {
    /// The machine's network and the machine's filesystem, as every plan had
    /// them before any of this existed. Ports are shared, so two plans that
    /// both bind 3000 collide.
    #[default]
    Shared,
    /// A network namespace of the plan's own: its own loopback, its own set of
    /// ports, and its listeners forwarded to the host on ports Kingdom picks.
    ///
    /// The filesystem is still the user's own, whole and writable.
    Isolated,
    /// A network namespace **and** a filesystem of the plan's own: its own
    /// mount and PID namespaces, rooted on a set of folders it is allowed to
    /// see rather than on the user's whole disk.
    ///
    /// Named for what it is from the outside -- nothing gets in or out that was
    /// not asked for -- rather than for the namespaces it happens to use.
    Sealed,
}

impl Isolation {
    /// New work gets private ports. `Default` stays Shared for legacy plans.
    pub const PROJECT_DEFAULT: Self = Self::Isolated;

    /// A sealed line is a requirement, not a preference.
    pub fn for_project(self, choice: Option<Self>) -> Self {
        if self.is_sealed() {
            self
        } else {
            choice.unwrap_or(self)
        }
    }

    /// Why a Windows project's work cannot be walled off.
    pub const WINDOWS_WHY: &str = "Windows projects run directly on this machine: private \
         networks and isolated files are Linux features.";

    /// What a Windows project gets when this was asked for. Namespaces are
    /// Linux's, so a network of its own is given up; a filesystem of its own is
    /// a safeguard, so that is kept, and the work refused where it would start.
    pub fn on_windows(self) -> Self {
        if self.is_sealed() {
            self
        } else {
            Self::Shared
        }
    }

    /// What each level is called where the user picks one for an order. It
    /// names the files, which are what differs in practice: nearly all work has
    /// a network of its own.
    pub fn level_name(self) -> &'static str {
        match self {
            Isolation::Shared => "No isolation",
            Isolation::Isolated => "Shared files",
            Isolation::Sealed => "Isolated files",
        }
    }

    /// Whether this walls work off less than `other` does.
    pub fn is_weaker_than(self, other: Isolation) -> bool {
        self.at_least(other) != self
    }

    /// The stronger of the two: a rung up the ladder never comes back down.
    pub fn at_least(self, other: Isolation) -> Isolation {
        let rank = |i: Isolation| match i {
            Isolation::Shared => 0,
            Isolation::Isolated => 1,
            Isolation::Sealed => 2,
        };
        if rank(other) > rank(self) {
            other
        } else {
            self
        }
    }

    /// Short label for the prompt bar's isolation panel. The chip itself reads
    /// "Isolation" whatever this says.
    pub fn label(&self) -> &'static str {
        match self {
            Isolation::Shared => "no isolation",
            Isolation::Isolated => "own network",
            Isolation::Sealed => "own machine",
        }
    }

    /// Whether this plan has namespaces of its own at all.
    ///
    /// **True for both isolated kinds**, and that is the point: every existing
    /// caller -- the turn loop, the terminal, `bash`, `tmux`, the ports badge,
    /// the map -- asks exactly this question and means "is there a namespace to
    /// enter, and are its ports its own?". A sealed plan answers yes to that in
    /// precisely the way an isolated one does, so adding the third variant left
    /// every one of those call sites correct without touching it.
    pub fn is_isolated(&self) -> bool {
        !matches!(self, Isolation::Shared)
    }

    /// Whether this plan has a filesystem of its own.
    ///
    /// The genuinely new question, asked only where the answer changes what
    /// happens: building the holder, entering it, and telling the model what it
    /// can see.
    pub fn is_sealed(&self) -> bool {
        matches!(self, Isolation::Sealed)
    }
}

/// A port an isolated plan is listening on, and the host port it answers on.
///
/// Runtime truth rather than record: it is filled in on the way to a browser
/// and is empty everywhere else. See [`Plan::ports`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortForward {
    /// What the agent bound, inside its own namespace -- typically 3000.
    pub guest: u16,
    /// Where the user reaches it, on his own loopback.
    pub host: u16,
}

/// A shared service this plan's city has standing, and where to reach it.
///
/// The browser-facing view of one container. Distinct from the two types on the
/// server side because it answers a different question: `ServiceSpec` is what a
/// project *declared*, `services::RunningService` is what the daemon is
/// actually running, and this is what the user needs to see -- an address to
/// copy and a count of who else is using it.
///
/// Runtime truth rather than record, exactly like [`PortForward`]: it is filled
/// in on the way to a browser and is empty everywhere else, because a container
/// belongs to a running Docker daemon rather than to the plan. One written to
/// disk would name an address that answers nothing.
///
/// The address is an **IP**, not a name, and that is not an oversight: Docker's
/// DNS resolves service names only between containers on the same network, so
/// neither the user's machine nor a plan's namespace can look one up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedService {
    /// The service's name from the city's manifest, e.g. `db`.
    pub name: String,
    /// The one line saying what it is, e.g. `mongo:7` for a container.
    ///
    /// Named `what` rather than `image` because this type crosses to the
    /// browser and the browser draws it: a field called `image` is a promise
    /// that every shared resource is a container, made to code that has no way
    /// of checking. What it contains for a given kind is
    /// [`crate::services::ResourceKind::what`].
    ///
    /// Still reads `image`, which is what it was called before there were
    /// kinds. One word, and it means a browser holding an older bundle open
    /// across a server upgrade still draws its badge rather than failing to
    /// parse the plan it is watching.
    #[serde(alias = "image")]
    pub what: String,
    /// Where to reach it, as `host:port`.
    pub address: String,
    /// How many plans are using it right now, this one included.
    ///
    /// The answer to "who else is in here?", which is the question the user
    /// actually has when he is about to change something in a shared database.
    pub users: usize,
    /// Which level it is shared at.
    ///
    /// The badge's second question, and the reason it is worth carrying: "three
    /// plans are using this" means something quite different when the three are
    /// on three different projects. Defaults to [`ServiceScope::City`], which is
    /// what every service was before there were two levels.
    #[serde(default = "city_scope")]
    pub scope: crate::services::ServiceScope,
    /// The absolute path of the manifest it is declared in.
    ///
    /// So a user who spots a well in a conversation can go and edit it without first
    /// working out which of two files it came from. Empty when unknown, which
    /// is what a record written before this field carried.
    #[serde(default)]
    pub manifest_path: String,
}

/// The scope an older record is read as.
///
/// A named function because `#[serde(default)]` on an enum wants one, and a
/// `Default` impl on [`crate::services::ServiceScope`] would be a claim about
/// the type rather than about this field: nothing else has a sensible default
/// scope, and a form defaulting to "the whole machine" by accident is the one
/// mistake that shares a project's database with every other project.
fn city_scope() -> crate::services::ServiceScope {
    crate::services::ServiceScope::City
}

/// A prepared place on disk for one plan to work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    pub mode: WorkspaceMode,
    /// Absolute path the plan actually reads and writes.
    pub path: String,
    /// The branch checked out there, when there is one.
    pub branch: Option<String>,
    /// The GUID naming the worktree folder, for `Fresh` and `Branch`.
    pub id: Option<String>,
    /// The branch this workspace was cut from, recorded at the moment it was
    /// true.
    ///
    /// This is what makes "merge this work back" honest. Reading the city's
    /// current HEAD at merge time would land a plan wherever the user happens
    /// to have wandered since it was opened -- which is the collision this
    /// product exists to prevent, committed by the product itself.
    #[serde(default)]
    pub base: Option<String>,
    /// The commit a fresh branch was cut at. Everything up to it is somebody
    /// else's work, wherever `base` is moved to later. `None` for every other
    /// mode, and for work opened before this was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut_at: Option<String>,
    /// How `base` compared with its upstream when a fresh branch was cut.
    /// `None` when it has no upstream, and for every other mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<UpstreamStart>,
}

/// What a fresh branch found upstream of the branch it was cut from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamStart {
    /// The upstream's name, e.g. `origin/main`.
    pub name: String,
    /// The upstream commit the branch was cut from. `None` when it was cut from
    /// the local branch.
    pub started_from: Option<String>,
    /// Commits the local branch had that its upstream did not.
    pub ahead: u64,
    /// Commits the upstream had that the local branch did not.
    pub behind: u64,
    /// Why the upstream could not be fetched, in git's words. The counts are
    /// then against whatever was last fetched.
    pub fetch_error: Option<String>,
}

impl UpstreamStart {
    /// What to say about it, to the user and to the model. `None` when the
    /// upstream was read and had nothing new.
    pub fn tell(&self, base: &str) -> Option<String> {
        let name = &self.name;
        let commits = |n: u64| match n {
            1 => "1 commit".to_string(),
            n => format!("{n} commits"),
        };
        let behind = commits(self.behind);
        let mut said = Vec::new();
        if let Some(why) = &self.fetch_error {
            said.push(format!(
                "{name} could not be fetched, so this goes by what was last fetched and newer \
                 commits may be missing. Git said: {}.",
                why.trim_end_matches('.')
            ));
        }
        let started_from = self.started_from.as_ref();
        if let Some(commit) = started_from.filter(|_| self.ahead > 0) {
            let short = commit.get(..7).unwrap_or(commit);
            said.push(format!(
                "Started from {name} at {short}, because {base} takes changes only through pull \
                 requests. Local {base} has {} of its own, which this work does not include. \
                 Local {base} was not moved.",
                commits(self.ahead)
            ));
        } else if let Some(commit) = started_from.filter(|_| self.behind > 0) {
            let short = commit.get(..7).unwrap_or(commit);
            said.push(format!(
                "Started from {name} at {short}, because local {base} was {behind} behind it. \
                 Local {base} was not moved; landing this work brings {} into it.",
                if self.behind == 1 {
                    "that commit"
                } else {
                    "those commits"
                }
            ));
        } else if self.behind > 0 && started_from.is_none() {
            said.push(format!(
                "Started from local {base}, which was {behind} behind {name} and had {} of its own.",
                commits(self.ahead)
            ));
        }
        (!said.is_empty()).then(|| said.join(" "))
    }
}

impl Workspace {
    /// The city's own directory, untouched.
    pub fn in_place(path: impl Into<String>) -> Self {
        Self {
            mode: WorkspaceMode::InPlace,
            path: path.into(),
            branch: None,
            id: None,
            base: None,
            cut_at: None,
            upstream: None,
        }
    }

    /// True when this plan has a checkout of its own, and so cannot collide
    /// with a plan working elsewhere in the same repository.
    pub fn is_isolated(&self) -> bool {
        self.id.is_some()
    }

    /// Where a fresh branch was started from, when that is worth saying: see
    /// [`UpstreamStart::tell`].
    pub fn started(&self) -> Option<String> {
        self.upstream.as_ref()?.tell(self.base.as_deref()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(ahead: u64, behind: u64) -> UpstreamStart {
        UpstreamStart {
            name: "origin/main".into(),
            started_from: (ahead == 0 && behind > 0).then(|| "83fa548aaaa".into()),
            ahead,
            behind,
            fetch_error: None,
        }
    }

    #[test]
    fn an_upstream_is_mentioned_only_when_it_matters() {
        assert_eq!(start(0, 0).tell("main"), None);
        assert_eq!(start(3, 0).tell("main"), None);

        let behind = start(0, 2).tell("main").unwrap();
        assert!(
            behind.contains("origin/main at 83fa548") && behind.contains("2 commits behind"),
            "{behind}"
        );
        let diverged = start(1, 2).tell("main").unwrap();
        assert!(
            diverged.contains("local main, which was 2 commits behind origin/main")
                && diverged.contains("1 commit of its own"),
            "{diverged}"
        );
        // Work for a pull request starts upstream whatever local main holds.
        let from_upstream = |ahead, behind| UpstreamStart {
            started_from: Some("83fa548aaaa".into()),
            ..start(ahead, behind)
        };
        assert_eq!(from_upstream(0, 0).tell("main"), None);
        let own = from_upstream(1, 2).tell("main").unwrap();
        assert!(
            own.contains("1 commit of its own, which this work does not include"),
            "{own}"
        );
        let offline = UpstreamStart {
            fetch_error: Some("fatal: no route to host.".into()),
            ..start(0, 0)
        };
        let offline = offline.tell("main").unwrap();
        assert!(
            offline.ends_with("Git said: fatal: no route to host."),
            "{offline}"
        );
    }

    #[test]
    fn a_workspace_recorded_before_upstreams_still_loads() {
        let old = r#"{"mode":"Fresh","path":"/p","branch":"b","id":"i","base":"main"}"#;
        let workspace: Workspace = serde_json::from_str(old).unwrap();
        assert_eq!(workspace.upstream, None);
        assert!(!serde_json::to_string(&workspace)
            .unwrap()
            .contains("upstream"));
    }
}
