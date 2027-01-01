//! A plan's namespaces: the holder that owns them, and the way in.
//!
//! # The problem
//!
//! Two agents both run `cargo leptos serve`; both want `:3000`; the second one
//! dies. Two agents both `rm -rf` a directory the other is reading. That is the
//! collision AGENTS.md names as the reason this product exists, and until
//! recently Kingdom could only *watch* it happen.
//!
//! A plan opened with an isolated [`factory_core::Isolation`] gets namespaces
//! of its own. This module owns what is true of all of them -- the holder
//! process, the registry, and the way back in -- and delegates the rest to one
//! submodule per kind:
//!
//! - [`net`] gives a plan its own loopback and its own ports, via
//!   `slirp4netns`, forwards and relays.
//! - [`mount`] gives a plan its own filesystem, via a mount namespace and a
//!   `pivot_root` over a set of allowed folders.
//!
//! # One holder, several namespaces
//!
//! There is exactly **one** holder process per plan, holding whichever
//! namespaces that plan asked for. Two holders -- one for the network, one for
//! the mounts -- was tried and rejected on a measurement: two separately
//! created user namespaces are *siblings*, and an unprivileged process may not
//! enter a sibling user namespace. It works only when the server happens to be
//! running as root, and where it fails it fails in the worst possible way, by
//! attaching the network and silently not the mounts -- a plan that believes it
//! is sealed and is not. Kingdom must not be quietly more capable as root.
//!
//! # How it is put together
//!
//! ```text
//!   holder     unshare --user --net [--mount --pid] --fork sleep infinity
//!              Owns the namespaces. Exists only so they outlive the tool call
//!              that made them -- a namespace with no process in it is
//!              collected by the kernel.
//!
//!   slirp4netns  Gives the network namespace a way OUT. See [`net`].
//!
//!   nsenter    How everything else gets IN. Prefixed to bash, tmux and
//!              Chrome so they start inside the namespaces.
//! ```
//!
//! # Two things measured rather than assumed
//!
//! **`nsenter` needs `--preserve-credentials`.** Re-entering a namespace you
//! made yourself otherwise fails with `setgroups failed: Operation not
//! permitted`, because entering a user namespace ordinarily drops supplementary
//! groups and that is itself a privileged act. This one flag is the difference
//! between the feature working and not, and it is in none of the obvious
//! documentation.
//!
//! **The namespace lives in a process, not a name.** A daemon found again by a
//! stable name -- tmux's socket, most notably -- says nothing about which
//! *generation* of namespace it was last talking to. See
//! `tools::tmux::ensure_server` for the mismatch this causes and the fix. A
//! restart into an update keeps the processes: see [`handover`].
//!
//! # What this is not
//!
//! **Not a security boundary, and how far short it falls depends on the mode.**
//! A plan with only a network of its own still has the whole filesystem and the
//! user's own uid: it cannot take a port from another plan or signal its
//! processes, but it can still delete his home directory. A sealed plan cannot,
//! because it cannot see it -- but a mount namespace is still not a jail, and
//! saying so plainly is worth more than a guarantee that does not hold.
//! `tools::Sandbox::root` makes the same admission about paths.

pub mod handover;
pub mod mount;
pub mod net;
pub mod tmp;

use factory_core::PlanId;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use net::{Forward, Well};

/// One isolated plan's network.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Namespace {
    /// The holder process. Killing it collects the namespace.
    holder: u32,
    /// The `slirp4netns` process giving that namespace a way out.
    slirp: u32,
    /// Its JSON control socket, which answers for as long as it is running.
    api_socket: PathBuf,
    /// Guest port -> the host port, and the relay carrying its connections.
    forwards: HashMap<u16, Forward>,
    /// The CDP port of each Chrome launched inside this namespace, keyed by
    /// the plan whose session it is.
    ///
    /// A map rather than one port because a namespace can hold more than one
    /// browser: a subagent borrows its parent's namespace (see
    /// [`super::owner_of`]) and drives a Chrome of its own in it, so a single
    /// slot would have handed the subagent's session the parent's port and left
    /// one of the two forwards stranded.
    ///
    /// Every entry is excluded from [`forwards_of`] -- see its own docs for
    /// why the user's badge must never show one.
    #[serde(skip)]
    cdp_ports: HashMap<PlanId, u16>,
    /// Service port -> the relay putting a shared service on this namespace's
    /// own loopback. See [`open_wells`].
    ///
    /// Kept apart from `forwards` because it is the opposite direction of
    /// travel and has to be treated as such everywhere: a forward carries the
    /// plan's own server *out* to the user, where a well carries a container
    /// *in* to the plan. [`Namespace::listeners`] is where that distinction
    /// earns its keep.
    wells: HashMap<u16, Well>,
    /// Where commands start: the workspace, or where a sealed plan's own
    /// filesystem has it. See [`Namespace::enter_prefix`].
    workdir: PathBuf,
    /// Where a sealed plan's root was assembled, so it can be swept away with
    /// the plan. `None` for a plan that has no filesystem of its own, which is
    /// what tells the two isolated kinds apart.
    scratch: Option<PathBuf>,
    /// The first of the [`net::HOST_BLOCK`] ports that keep their number on
    /// the host. Chosen in [`ensure`]; `None` only when every block was taken.
    host_ports: Option<u16>,
    /// Where `cargo` keeps its downloads in here, for a sealed Rust worktree.
    /// See [`mount::private_cargo_home`].
    cargo_home: Option<PathBuf>,
    /// The folder mounted over `/tmp` in here. `None` for a sealed plan, whose
    /// `/tmp` is private anyway, and for a namespace made before there was one.
    tmp: Option<PathBuf>,
}

/// The variable telling a plan's commands where its block of ports that keep
/// their number on the host begins. See [`net::choose_host_ports`].
const HOST_PORT_VARIABLE: &str = "FACTORY_HOST_PORT_BASE";

/// Every namespace this server is holding.
///
/// Process-global for the reason `tools::bash`'s `JOBS` is: a namespace must
/// outlive the tool call that created it, because the whole point is that the
/// *next* call lands in the same one.
static NAMESPACES: OnceLock<Mutex<HashMap<PlanId, Namespace>>> = OnceLock::new();

fn namespaces() -> &'static Mutex<HashMap<PlanId, Namespace>> {
    NAMESPACES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Why an isolated plan could not be started.
///
/// Written for the user, because he is the one who has to act on it: every
/// variant either names a package to install or a kernel setting to change.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NetworkError {
    #[error(
        "slirp4netns is not installed. A plan with its own network needs it to \
         reach anything outside -- without it there would be no DNS, no \
         crates.io and no git. Install it with `sudo pacman -S slirp4netns` \
         (Arch), `sudo apt install slirp4netns` (Debian/Ubuntu) or `sudo dnf \
         install slirp4netns` (Fedora)."
    )]
    SlirpMissing,

    #[error(
        "this kernel will not let an ordinary user create a network namespace \
         ({0}). On Debian and its derivatives this is usually \
         `kernel.unprivileged_userns_clone=0`; enable it with `sudo sysctl -w \
         kernel.unprivileged_userns_clone=1`."
    )]
    Unprivileged(String),

    #[error("the network namespace could not be created: {0}")]
    Failed(String),
}

/// Whether this machine can give a plan a network of its own, and why not.
///
/// Checked before a plan is opened rather than when its first command runs, so
/// the user is told at the moment he chooses -- a plan that accepted the
/// setting and then quietly ran shared would be exactly the invisible isolation
/// this feature exists to end.
pub fn availability() -> Result<(), NetworkError> {
    if !cfg!(target_os = "linux") {
        return Err(NetworkError::Unprivileged(
            "network namespaces are a Linux feature".to_string(),
        ));
    }
    if which("slirp4netns").is_none() {
        return Err(NetworkError::SlirpMissing);
    }
    if which("unshare").is_none() || which("nsenter").is_none() {
        return Err(NetworkError::Failed(
            "`unshare` and `nsenter` are needed; install util-linux".to_string(),
        ));
    }
    Ok(())
}

/// Finds an executable on `PATH`.
///
/// Hand-rolled rather than shelling out to `which`, which is itself a program
/// that may not be installed -- and spawning a process to ask whether we can
/// spawn a process is a strange thing to do.
fn which(program: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(program))
            .find(|candidate| candidate.is_file())
    })
}

/// Whose namespace a plan actually works in.
///
/// Itself, for every plan the user opened. Its **parent**, for a subagent: a
/// subagent is another agent working in the same place as the plan that sent it,
/// and a network of its own would undo that -- the parent starts a server and
/// the subagent sent to look at it finds nothing on `localhost`. So the subagent is
/// never given one (see `turn::converse`) and borrows instead.
///
/// One helper rather than a check at each of `bash`, `tmux` and the browser,
/// for the reason [`enter_prefix`] already gives: a call site that has to
/// remember is a call site that will forget.
///
/// The kingdom is read *before* the namespace registry is locked, deliberately.
/// Both are process-global mutexes and neither is reentrant; taking them in one
/// order here and the other order anywhere else is a deadlock that would only
/// appear under load.
fn owner_of(plan: &PlanId) -> PlanId {
    match crate::api::snapshot(plan).and_then(|p| p.spawned_by) {
        Some(sent_by) => sent_by.parent,
        None => plan.clone(),
    }
}

/// The argv prefix that puts a command inside a plan's namespace.
///
/// **Empty for a shared-network plan**, which is what makes every call site a
/// no-op by default: `bash`, `tmux` and the browser all prepend this
/// unconditionally and get exactly their old behaviour when the plan has no
/// namespace. That is deliberate -- a call site that had to *remember* to check
/// is a call site that will forget, and the one that forgets is the one that
/// starts a server on the user's own `:3000`.
///
/// For a subagent this is its *parent's* prefix. See [`owner_of`].
///
/// Commands start in the workspace. Use [`enter_prefix_in`] for one that
/// starts anywhere else: the caller's own working directory does not survive
/// the entry.
pub fn enter_prefix(plan: &PlanId) -> Vec<String> {
    prefix_of(plan, None)
}

/// [`enter_prefix`], for a command that starts in `dir`. A sealed plan's
/// commands start in its workspace whatever `dir` says.
pub fn enter_prefix_in(plan: &PlanId, dir: &Path) -> Vec<String> {
    prefix_of(plan, Some(dir))
}

fn prefix_of(plan: &PlanId, dir: Option<&Path>) -> Vec<String> {
    let owner = owner_of(plan);
    let registry = match namespaces().lock() {
        Ok(r) => r,
        Err(poisoned) => poisoned.into_inner(),
    };
    registry
        .get(&owner)
        .map(|ns| ns.enter_prefix(dir))
        .unwrap_or_default()
}

/// This plan's own network namespace, for comparing against something that
/// claims to be in it -- the check `tools::tmux::daemon_belongs_here` needs to
/// tell a live daemon from a stale one.
///
/// `None` for a shared-network plan, the same as `enter_prefix`'s empty
/// vector, and for the same reason: there is nothing of the plan's own to
/// compare against. A subagent answers with its parent's, so that a thing
/// started in the borrowed namespace is recognised as belonging there.
pub fn holder_ns(plan: &PlanId) -> Option<PathBuf> {
    let owner = owner_of(plan);
    let registry = lock();
    let namespace = registry.get(&owner)?;
    std::fs::read_link(format!("/proc/{}/ns/net", namespace.holder)).ok()
}

/// Where the temporary files of a plan in `workspace` are, or will be once it
/// has a namespace. A subagent's are with its parent's, in the same `/tmp`.
///
/// Reads the plan's record, so never call it holding the factory's lock.
pub fn temp_files_of(
    plan: &PlanId,
    isolation: factory_core::Isolation,
    workspace: &Path,
) -> tmp::TempFiles {
    use tmp::TempFiles;

    let owner = owner_of(plan);
    if let Some(namespace) = lock().get(&owner) {
        return match &namespace.tmp {
            _ if namespace.scratch.is_some() => TempFiles::Sealed,
            Some(dir) => TempFiles::Private(dir.clone()),
            // Made by a version that left it the machine's `/tmp`.
            None => TempFiles::Own(tmp::own_folder(&owner)),
        };
    }
    match isolation {
        factory_core::Isolation::Sealed => TempFiles::Sealed,
        factory_core::Isolation::Isolated => {
            TempFiles::Private(tmp::private_folder(&owner, workspace))
        }
        factory_core::Isolation::Shared => TempFiles::Own(tmp::own_folder(&owner)),
    }
}

impl Namespace {
    fn enter_prefix(&self, dir: Option<&Path>) -> Vec<String> {
        let workdir = match dir {
            Some(dir) if self.scratch.is_none() => dir,
            _ => &self.workdir,
        };
        let mut argv = vec![
            "nsenter".to_string(),
            // Load-bearing. See the module docs: without it, re-entering our
            // own user namespace fails on setgroups.
            "--preserve-credentials".to_string(),
            format!("--user=/proc/{}/ns/user", self.holder),
            format!("--net=/proc/{}/ns/net", self.holder),
            // The mounts are what give the process table a `/proc` that shows
            // it, and are a sealed plan's whole filesystem.
            format!("--mount=/proc/{}/ns/mnt", self.holder),
            format!("--pid=/proc/{}/ns/pid", self.holder),
        ];

        // `--wdns` is the load-bearing one here, and it took a measurement to
        // find. Every caller -- `bash`, `tmux`, the user's terminal -- sets the
        // working directory on the **host** side, with `Command::current_dir`
        // or tmux's own `-c`. That path is resolved before `nsenter` enters the
        // mount namespace, so inside it is silently ignored and the command runs
        // in `/`. Measured: with the workspace bound at its
        // own path inside, `pwd` still answered `/`. `--wd` does not help --
        // it resolves on the host too and fails outright. `--wdns` resolves
        // *in the namespace*, which is the only one of the three that is
        // correct here.
        //
        // An agent quietly running every build in `/` is the failure this
        // prevents, and nothing about it would look like an error.
        argv.push(format!("--wdns={}", workdir.display()));

        argv.push("--".to_string());

        // Set here rather than in `tools::child_environment`, so everything
        // that enters the namespace gets it and nothing outside one does.
        let ports = self
            .host_ports
            .map(|first| format!("{HOST_PORT_VARIABLE}={first}"));
        let cargo = self
            .cargo_home
            .as_ref()
            .map(|dir| format!("CARGO_HOME={}", dir.display()));
        let environment: Vec<String> = ports.into_iter().chain(cargo).collect();
        if !environment.is_empty() {
            argv.push("env".to_string());
            argv.extend(environment);
        }
        argv
    }
}

/// What a plan is asking for, which is everything its namespaces are built
/// from.
///
/// A small struct rather than three arguments because two of the three matter
/// only for one mode, and a call site passing `(&plan, &workspace, None)` for
/// an ordinary isolated plan reads as though it forgot something.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// How far this plan is walled off.
    pub isolation: factory_core::Isolation,
    /// Where the plan works, which is both what gets mounted and where
    /// commands start.
    pub workspace: PathBuf,
    /// The project the workspace belongs to, when there is one.
    ///
    /// Not the same as the workspace, and the difference is load-bearing: an
    /// isolated plan's workspace is a worktree under `<city>/.kingdom/`, whose
    /// `.git` lives back in the city. See [`mount::MountPlan::built_in`].
    pub city_root: Option<PathBuf>,
    /// The folders the user has allowed a sealed plan to see, beyond the ones
    /// every sealed plan gets.
    ///
    /// Read from the manifests by `services::mounts_for` and passed in rather
    /// than read here, so this module does no I/O of its own and the whole of
    /// what a namespace will be is visible in its argument.
    pub allowed: Vec<factory_core::services::MountSpec>,
}

#[cfg(test)]
impl Request {
    /// What an ordinary isolated plan asks for: a network, and nothing else.
    pub(crate) fn network_only() -> Self {
        Self {
            isolation: factory_core::Isolation::Isolated,
            workspace: PathBuf::from("/"),
            city_root: None,
            allowed: Vec::new(),
        }
    }
}

/// Gives a plan the namespaces it asked for.
///
/// Idempotent: a plan that already has them keeps them, because the processes
/// it has already started are in there and there is no way to move them.
///
/// Called when a plan's first tool runs rather than when it is opened, so a
/// plan that never executes anything never pays for the processes.
///
/// # Why it takes the whole shape of the request
///
/// A sealed plan needs to know *what to mount* before its holder exists, and
/// the answer -- the workspace, the city, the folders the user allows -- is not
/// derivable from a [`PlanId`]. Passing it in keeps this module free of any
/// lookup into the plan registry, which is what lets the whole of it be reasoned
/// about from its arguments.
pub async fn ensure(plan: &PlanId, request: &Request) -> Result<(), NetworkError> {
    if lock().contains_key(plan) {
        return Ok(());
    }

    availability()?;

    // What the agent had running under an earlier server of the factory's, in
    // a namespace that is lost.
    let cut_off = crate::tools::tmux::stop_cut_off(plan).await;
    if !cut_off.is_empty() {
        tell_of_cut_off(plan, &cut_off);
    }

    let mut namespace = Namespace::create(plan, request).await?;

    let mut registry = lock();
    // Another turn may have raced us here while we were spawning. Keep the one
    // already registered and tear this one down, rather than overwriting it and
    // leaking a holder nobody can reach.
    if registry.contains_key(plan) {
        namespace.tear_down();
        return Ok(());
    }
    // Chosen under the registry lock, so two plans starting together cannot be
    // given the same block.
    let held: Vec<u16> = registry.values().filter_map(|ns| ns.host_ports).collect();
    namespace.host_ports = net::choose_host_ports(plan, &held);
    registry.insert(plan.clone(), namespace);
    Ok(())
}

/// Tells the agent which of its windows went with its old namespace. Heard
/// before its next step, so it does not go looking for a server that is gone.
fn tell_of_cut_off(plan: &PlanId, windows: &[String]) {
    let Ok(mut kingdom) = crate::api::lock() else {
        return;
    };
    crate::api::update(&mut kingdom, plan, |p| {
        p.queue(format!(
            "The factory restarted and this work order has a new private network. These tmux \
             windows were in the old one, where nothing could reach them, so they were stopped: \
             {}. Start any you still need again with tmux_run.",
            windows.join(", ")
        ));
    });
}

fn lock() -> std::sync::MutexGuard<'static, HashMap<PlanId, Namespace>> {
    match namespaces().lock() {
        Ok(r) => r,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Tears down a plan's network and everything still running in it.
///
/// Called when a plan is merged or archived. Without it, a holder and a
/// slirp4netns survive for the life of the server for every isolated plan ever
/// opened -- and, worse, so does whatever the agent left listening.
pub fn shutdown(plan: &PlanId) {
    let namespace = lock().remove(plan);
    if let Some(namespace) = namespace {
        namespace.tear_down();
    }
}

/// Writes down what every plan has running in tmux, for a server about to call
/// [`shutdown_all`]. Each agent is told by [`ensure`] when it next needs a
/// namespace.
pub async fn note_running_windows() {
    let plans: Vec<PlanId> = lock().keys().cloned().collect();
    let mut noted = tokio::task::JoinSet::new();
    for plan in plans {
        noted.spawn(async move { crate::tools::tmux::note_running(&plan).await });
    }
    // Whoever is stopping this server does not wait for long.
    let all = async { while noted.join_next().await.is_some() {} };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), all).await;
}

/// Tears down every plan's network, for a server that is about to stop.
///
/// A holder ignores the signals that stop the rest of what this server
/// started, so it has to be ended by name.
pub fn shutdown_all() {
    let all: Vec<Namespace> = lock().drain().map(|(_, namespace)| namespace).collect();
    for namespace in all {
        namespace.tear_down();
    }
}

/// Keeps a plan id to characters that are safe in a filename.
fn sanitise(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// The pid of the namespace-owning child `unshare --fork` made.
async fn wait_for_child(parent: u32) -> Option<u32> {
    for _ in 0..50 {
        let path = format!("/proc/{parent}/task/{parent}/children");
        if let Ok(children) = std::fs::read_to_string(&path) {
            if let Some(pid) = children
                .split_whitespace()
                .next()
                .and_then(|p| p.parse().ok())
            {
                return Some(pid);
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    None
}

fn kill(pid: u32) {
    // SAFETY: a pid this module spawned. A stale pid at worst signals nothing;
    // it cannot reach another user's process, since Kingdom is unprivileged.
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// The `--preserve-credentials` flag is not optional.
    ///
    /// Pinned as a *test* rather than left to a comment because its absence
    /// does not fail to compile and does not fail loudly: `nsenter` refuses
    /// with `setgroups failed: Operation not permitted`, which surfaces as a
    /// tool that mysteriously will not run. Measured on a real kernel before
    /// this module was written.
    #[test]
    fn entering_a_namespace_preserves_credentials() {
        let namespace = Namespace {
            holder: 4242,
            slirp: 4243,
            api_socket: PathBuf::from("/run/nowhere.sock"),
            forwards: HashMap::new(),
            cdp_ports: HashMap::new(),
            wells: HashMap::new(),
            workdir: PathBuf::from("/work"),
            scratch: None,
            host_ports: None,
            cargo_home: None,
            tmp: None,
        };
        let prefix = namespace.enter_prefix(None);

        assert_eq!(prefix.first().map(String::as_str), Some("nsenter"));
        assert!(
            prefix.iter().any(|part| part == "--preserve-credentials"),
            "without this flag nsenter cannot re-enter our own user namespace"
        );
        // Both namespaces, named from the holder: the user namespace is what
        // makes the net namespace enterable unprivileged.
        assert!(prefix.iter().any(|p| p == "--user=/proc/4242/ns/user"));
        assert!(prefix.iter().any(|p| p == "--net=/proc/4242/ns/net"));
        // And the process table, without which a `pkill` in the plan reaches
        // the user's own processes.
        assert!(prefix.iter().any(|p| p == "--pid=/proc/4242/ns/pid"));
        assert!(prefix.iter().any(|p| p == "--mount=/proc/4242/ns/mnt"));
        // Entering resets the working directory, so it is always named.
        assert!(prefix.iter().any(|p| p == "--wdns=/work"));
        let elsewhere = namespace.enter_prefix(Some(Path::new("/work/crates")));
        assert!(elsewhere.iter().any(|p| p == "--wdns=/work/crates"));
        // The terminator, so a command starting with a dash is not read as a
        // flag to nsenter itself.
        assert_eq!(prefix.last().map(String::as_str), Some("--"));

        // The plan's own ports are announced after it, to the command itself.
        let namespace = Namespace {
            host_ports: Some(20_016),
            ..namespace
        };
        assert!(namespace
            .enter_prefix(None)
            .ends_with(&["--", "env", "FACTORY_HOST_PORT_BASE=20016"].map(String::from)));
    }

    /// A plan with no namespace gets an empty prefix.
    ///
    /// The invariant the whole design rests on: every call site prepends this
    /// unconditionally, so "empty" is what makes a shared-network plan behave
    /// exactly as it did before this module existed.
    #[test]
    fn a_shared_network_plan_is_never_wrapped() {
        let nobody = PlanId::new("plan-that-was-never-isolated");
        assert!(enter_prefix(&nobody).is_empty());
    }

    /// A subagent works in its **parent's** namespace, not one of its own.
    ///
    /// This is the failure the whole borrowing arrangement exists to prevent,
    /// and it is invisible when it happens: a subagent inherits its parent's
    /// isolation, so before this it raised a second network and its browser
    /// went there. `http://127.0.0.1:3000` then meant the parent's server to
    /// the parent and nothing at all to the subagent sent to check it -- which
    /// reads as "the page is broken" rather than as a wiring mistake.
    ///
    /// Registered by hand rather than by opening a real namespace: this pins
    /// the *lookup*, and creating one needs slirp4netns and a kernel that
    /// allows it.
    #[test]
    fn a_subagent_enters_the_namespace_its_parent_is_working_in() {
        let parent_id = PlanId::new("plan-parent-with-a-network");
        let subagent_id = PlanId::new("plan-subagent-borrowing-it");

        // The records the lookup reads: a subagent that names its parent.
        {
            let mut kingdom = crate::api::lock().expect("kingdom");
            let parent = factory_core::Plan::opened(
                parent_id.clone(),
                factory_core::CityId::new("c1"),
                "Parent",
                &factory_core::ModelChoice::new("mock", None),
                factory_core::Workspace::in_place("/dev/testburg"),
                factory_core::Isolation::Isolated,
            );
            let helper_plan =
                factory_core::Plan::spawned(subagent_id.clone(), &parent, "call-1", "Go and look");
            kingdom.plans.push(parent);
            kingdom.plans.push(helper_plan);
        }

        lock().insert(
            parent_id.clone(),
            Namespace {
                holder: 4242,
                slirp: 4243,
                api_socket: PathBuf::from("/run/nowhere.sock"),
                forwards: HashMap::new(),
                cdp_ports: HashMap::new(),
                wells: HashMap::new(),
                workdir: PathBuf::from("/"),
                scratch: None,
                host_ports: Some(20_000),
                cargo_home: None,
                tmp: None,
            },
        );

        assert_eq!(owner_of(&subagent_id), parent_id, "a subagent borrows");
        assert_eq!(owner_of(&parent_id), parent_id, "a plan of the user's owns");

        let borrowed = enter_prefix(&subagent_id);
        assert!(
            !borrowed.is_empty(),
            "a subagent of an isolated plan must not run on the host network"
        );
        assert_eq!(
            borrowed,
            enter_prefix(&parent_id),
            "and must land in exactly the network its parent is in, not a second one"
        );

        assert!(
            net::PortWatch::start(&subagent_id).own_network(),
            "a port it waits for is looked for in that network"
        );

        // Its scratch files are its parent's too. That namespace has no `/tmp`,
        // so it is one from before they did, and must not be called private.
        let files =
            |plan| temp_files_of(plan, factory_core::Isolation::Isolated, Path::new("/work"));
        assert_eq!(
            files(&subagent_id),
            tmp::TempFiles::Own(tmp::own_folder(&parent_id))
        );
        assert_eq!(files(&subagent_id), files(&parent_id));

        // Leave the process-global registries as they were found: these are
        // shared with every other test in this binary.
        lock().remove(&parent_id);
        if let Ok(mut kingdom) = crate::api::lock() {
            kingdom
                .plans
                .retain(|p| p.id != parent_id && p.id != subagent_id);
        }
    }
}
