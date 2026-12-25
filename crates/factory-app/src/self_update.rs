//! Replacing the running server with a newer build of its own source.
//!
//! When work lands on the project this server was started from, the landed
//! commit is built in a worktree of its own under the profile, tried out on a
//! spare port, and then `main` replaces this process with it. The process id
//! stays the same, so the `cargo leptos serve` that started the server goes on
//! waiting for it and its Ctrl+C still works.
//!
//! Nothing is built in the user's checkout: `cargo leptos build` empties the
//! site folder first, and the running server is still serving from it.
//!
//! [`Updater`] decides; [`Steps`] is what it needs done, so the decisions are
//! tested without compiling anything.

use factory_core::{RunningVersion, Timestamp, UpdatePhase, UpdateStatus};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::Notify;

const BEAT: Duration = Duration::from_secs(1);
/// How long a new build has to serve its first page.
const TRY_OUT: Duration = Duration::from_secs(90);

/// Set, as `FACTORY_...`, for a build that is only being tried out.
const TRIAL: &str = "UPDATE_TRIAL";

const COMMIT_FLAG: &str = "--updated-to";
const SITE_FLAG: &str = "--site-root";
const TAKEN_FLAG: &str = "--taken-at";

/// A finished build: the program and the site it serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Build {
    pub commit: String,
    pub exe: PathBuf,
    pub site: PathBuf,
    /// Just before `commit` was read from the checkout. Work that shipped
    /// later may not be in it, however long before the restart that was.
    pub taken_at: Option<Timestamp>,
}

impl Build {
    /// How the new program is told what it is. Arguments rather than the
    /// environment, which every agent's command inherits: a `LEPTOS_SITE_ROOT`
    /// naming the live site would have an agent's own build write into it.
    pub fn args(&self) -> Vec<std::ffi::OsString> {
        let mut args: Vec<std::ffi::OsString> = vec![
            COMMIT_FLAG.into(),
            self.commit.clone().into(),
            SITE_FLAG.into(),
            self.site.clone().into(),
        ];
        if let Some(at) = self.taken_at {
            args.extend([TAKEN_FLAG.into(), at.0.to_string().into()]);
        }
        args
    }
}

/// The value after `flag` in this process's arguments.
fn argument(args: &[String], flag: &str) -> Option<String> {
    let at = args.iter().position(|a| a == flag)?;
    args.get(at + 1).cloned()
}

/// The site folder this process was told to serve, if an update started it.
pub fn site_root() -> Option<String> {
    argument(&std::env::args().collect::<Vec<_>>(), SITE_FLAG)
}

/// When the commit this process was built from was read, if an update started
/// it.
pub(crate) fn taken_at() -> Option<Timestamp> {
    taken_at_in(&std::env::args().collect::<Vec<_>>())
}

/// When the checkout was last seen to hold nothing newer than this server.
pub(crate) fn up_to_date_at() -> Option<Timestamp> {
    updater().state().up_to_date_at
}

fn taken_at_in(args: &[String]) -> Option<Timestamp> {
    argument(args, TAKEN_FLAG)?.parse().ok().map(Timestamp)
}

// --------------------------------------------------------------- deciding --

/// What an update needs done.
#[async_trait::async_trait]
trait Steps: Send + Sync {
    /// The user's switch.
    fn on(&self) -> bool;
    /// The commit the checkout is at.
    async fn head(&self) -> Result<String, String>;
    /// Builds `commit` and proves that it starts.
    async fn build(&self, commit: &str) -> Result<Build, String>;
    /// `commit` did not build or start, and nothing newer is there to try.
    fn gave_up(&self, commit: &str, why: &str);
}

#[derive(Default)]
struct State {
    /// The commit this server was built from.
    current: String,
    /// When the checkout was last seen to be at `current`: everything that had
    /// shipped by then is in this server.
    up_to_date_at: Option<Timestamp>,
    phase: UpdatePhase,
    /// An update is being driven; another request only sets `again`.
    driving: bool,
    again: bool,
    /// Steps that must not be cut off: a landing, a push, a post to GitHub.
    unbreakable: usize,
    /// The restart is decided, so no new such step may begin.
    closing: bool,
}

struct Updater {
    state: Mutex<State>,
    beat: Duration,
}

impl Updater {
    fn new(beat: Duration) -> Self {
        Self {
            state: Mutex::default(),
            beat,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `true` when the caller should drive an update; `false` when one is
    /// under way, which will look again before it finishes.
    fn request(&self) -> bool {
        let mut s = self.state();
        if s.driving {
            s.again = true;
            return false;
        }
        s.driving = true;
        true
    }

    /// Ends the drive at `phase`, unless more was asked for meanwhile.
    fn finish(&self, phase: UpdatePhase) -> bool {
        let mut s = self.state();
        s.phase = phase;
        s.driving = s.again;
        !s.driving
    }

    /// Takes the checkout's commit to a build ready to restart into, or
    /// `None` when there is nothing to restart into.
    ///
    /// Work landing during a build does not discard it: the new server looks
    /// for newer work as it starts, and a steady run of landings would
    /// otherwise put the restart off for ever.
    async fn drive(&self, steps: &dyn Steps) -> Option<Build> {
        loop {
            self.state().again = false;
            let failed = |commit: &str, why| UpdatePhase::Failed {
                commit: commit.to_string(),
                why,
            };
            let taken_at = Timestamp::now();
            let head = steps.head().await;
            {
                let mut s = self.state();
                if head.as_ref() == Ok(&s.current) {
                    s.up_to_date_at = taken_at;
                }
            }
            let commit = match head {
                Ok(c) if steps.on() && c != self.state().current => c,
                Ok(_) => {
                    if self.finish(UpdatePhase::Idle) {
                        return None;
                    }
                    continue;
                }
                Err(why) => {
                    if self.finish(failed("", why)) {
                        return None;
                    }
                    continue;
                }
            };
            self.state().phase = UpdatePhase::Building {
                commit: commit.clone(),
            };
            let build = match steps.build(&commit).await {
                Ok(b) => b,
                Err(why) => {
                    if self.finish(failed(&commit, why.clone())) {
                        steps.gave_up(&commit, &why);
                        return None;
                    }
                    continue;
                }
            };
            if self.close(steps, &commit).await {
                return Some(Build { taken_at, ..build });
            }
            if self.finish(UpdatePhase::Idle) {
                return None;
            }
        }
    }

    /// Decides the restart into `commit`, whatever is running: work that is cut
    /// off carries on afterwards. Only an unbreakable step is waited for, with
    /// new work held meanwhile. `false` when the user switched updates off.
    async fn close(&self, steps: &dyn Steps, commit: &str) -> bool {
        loop {
            let on = steps.on();
            {
                let mut s = self.state();
                if !on {
                    return false;
                }
                s.phase = UpdatePhase::Restarting {
                    commit: commit.to_string(),
                };
                if s.unbreakable == 0 {
                    s.closing = true;
                    return true;
                }
            }
            tokio::time::sleep(self.beat).await;
        }
    }

    async fn unbreakable(&self) -> Unbreakable<'_> {
        loop {
            {
                let mut s = self.state();
                if !s.closing {
                    s.unbreakable += 1;
                    return Unbreakable(self);
                }
            }
            // The process is about to be replaced; the step runs after.
            tokio::time::sleep(self.beat).await;
        }
    }
}

/// Held over a step a restart must not cut off.
#[must_use]
pub(crate) struct Unbreakable<'a>(&'a Updater);

impl Drop for Unbreakable<'_> {
    fn drop(&mut self) {
        self.0.state().unbreakable -= 1;
    }
}

// ------------------------------------------------------------------ doing --

fn updater() -> &'static Updater {
    static UPDATER: OnceLock<Updater> = OnceLock::new();
    UPDATER.get_or_init(|| Updater::new(BEAT))
}

/// The checkout this server was started from. Unset when it cannot update
/// itself: see [`start`].
static SOURCE: OnceLock<PathBuf> = OnceLock::new();

/// What this server was built from. Kept for the life of the process: it must
/// not move when work lands, only when the server is replaced.
static VERSION: OnceLock<RunningVersion> = OnceLock::new();

/// The build `main` is to restart into.
fn ready() -> &'static (Mutex<Option<Build>>, Notify) {
    static READY: OnceLock<(Mutex<Option<Build>>, Notify)> = OnceLock::new();
    READY.get_or_init(Default::default)
}

/// Learns what this server is and where its source lives, and picks up
/// anything that landed while it was starting. Called once, by `main`.
///
/// Does nothing when the server was not started from a git checkout of the
/// factory. Under `cargo leptos watch`, which rebuilds by itself, it learns the
/// version and no more.
pub async fn start() {
    let args: Vec<String> = std::env::args().collect();
    let Ok(here) = std::env::current_dir().and_then(|d| d.canonicalize()) else {
        return;
    };
    // A build being tried out must not go looking for the next one.
    if crate::profile::env(TRIAL).is_some() {
        return;
    }
    if !crate::tools::runs_the_factory(&here) || !here.join(".git").exists() {
        return;
    }
    let commit = match argument(&args, COMMIT_FLAG) {
        Some(commit) => commit,
        None => match git(&here, &["rev-parse", "HEAD"]).await {
            Ok(commit) => commit,
            Err(_) => return,
        },
    };
    if let Some(version) = version_at(&here, &commit).await {
        let _ = VERSION.set(version);
    }
    if std::env::var("LEPTOS_WATCH").is_ok_and(|v| v == "true") {
        return;
    }
    updater().state().current = commit;
    let _ = SOURCE.set(here);
    check();
}

/// The version `commit` is: how many work items had landed by then, counted by
/// the line `factory::ship` ends each one's commit with.
async fn version_at(source: &Path, commit: &str) -> Option<RunningVersion> {
    let count = ["rev-list", "--count", "--grep=^Factory-Order: ", commit];
    let landed = git(source, &count).await.ok()?.parse().ok()?;
    Some(RunningVersion {
        landed,
        commit: commit.to_string(),
    })
}

/// Resolves when a newer build is ready and it is time to restart into it.
pub async fn next_build() -> Build {
    let (build, notify) = ready();
    loop {
        if let Some(b) = build.lock().unwrap_or_else(|e| e.into_inner()).take() {
            return b;
        }
        notify.notified().await;
    }
}

/// Nothing in the factory's records can change while this is held.
pub struct Frozen(#[allow(dead_code)] Option<MutexGuard<'static, factory_core::Kingdom>>);

/// Stops the agents' commands and gives up their browsers, for a restart.
///
/// The records are frozen first. An agent whose command is killed under it
/// would otherwise go on for a moment, and put calls that could only fail on
/// its record -- enough of them to be stopped for going in circles, rather
/// than picked up again by the new server.
pub fn stop_work() -> Frozen {
    let frozen = Frozen(crate::api::lock().ok());
    crate::tools::bash::stop_all();
    factory_browser::disown_all();
    frozen
}

/// The restart could not be made: says so and lets work start again.
pub fn restart_failed(build: &Build, why: String) {
    let newer = {
        let mut s = updater().state();
        s.closing = false;
        s.driving = false;
        s.phase = UpdatePhase::Failed {
            commit: build.commit.clone(),
            why,
        };
        s.again
    };
    crate::factory::engine::nudge();
    // More landed while this one was built.
    if newer {
        check();
    }
}

/// Work landed in the project at `project`; updates if that is this server's
/// own source.
pub(crate) fn landed(project: &Path) {
    let Some(source) = SOURCE.get() else { return };
    if is_source(source, project) {
        check();
    }
}

fn is_source(source: &Path, project: &Path) -> bool {
    project.canonicalize().is_ok_and(|p| p == source)
}

/// Looks at the checkout now, and updates if it has moved on.
pub(crate) fn check() {
    let Some(source) = SOURCE.get() else { return };
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    if !updater().request() {
        return;
    }
    runtime.spawn(async move {
        let steps = Machine {
            source: source.clone(),
        };
        match updater().drive(&steps).await {
            Some(b) => {
                let (build, notify) = ready();
                *build.lock().unwrap_or_else(|e| e.into_inner()) = Some(b);
                notify.notify_one();
            }
            // Whatever was held may go on.
            None => crate::factory::engine::nudge(),
        }
    });
}

/// Answers a server function this build does not have: the caller is a tab
/// from an older one. Without this it would be sent the app's page, and show
/// the HTML as its error.
pub async fn no_such_call() -> impl axum::response::IntoResponse {
    use leptos::server_fn::error::{FromServerFnError, ServerFnError};
    let error: ServerFnError = ServerFnError::ServerError(
        "The factory was updated, so this tab is out of date. Reload it and try again.".into(),
    );
    (axum::http::StatusCode::GONE, error.ser())
}

/// Has the browser ask whether its copy of a file is still current before it
/// uses it. Without this it guesses from the file's age, and a tab reloading
/// into a new build is given the old bundle from its cache.
pub async fn ask_before_reusing(
    mut response: axum::response::Response,
) -> axum::response::Response {
    response
        .headers_mut()
        .entry(axum::http::header::CACHE_CONTROL)
        .or_insert(axum::http::HeaderValue::from_static("no-cache"));
    response
}

/// Whether new work must wait for a restart.
pub(crate) fn holds_work() -> bool {
    updater().state().phase.holds_work()
}

/// Holds a restart off until the guard drops.
pub(crate) async fn unbreakable() -> Unbreakable<'static> {
    updater().unbreakable().await
}

pub(crate) fn status() -> UpdateStatus {
    UpdateStatus {
        supported: SOURCE.get().is_some(),
        on: !crate::profile::settings().self_update_off,
        phase: updater().state().phase.clone(),
        version: VERSION.get().cloned(),
    }
}

/// The commit this server runs, or empty when it cannot update itself.
pub(crate) fn running_build() -> String {
    updater().state().current.clone()
}

pub(crate) fn switch(on: bool) -> std::io::Result<()> {
    let mut settings = crate::profile::settings();
    settings.self_update_off = !on;
    crate::profile::save_settings(&settings)?;
    if on {
        check();
    }
    Ok(())
}

struct Machine {
    source: PathBuf,
}

#[async_trait::async_trait]
impl Steps for Machine {
    fn on(&self) -> bool {
        !crate::profile::settings().self_update_off
    }

    async fn head(&self) -> Result<String, String> {
        git(&self.source, &["rev-parse", "HEAD"]).await
    }

    async fn build(&self, commit: &str) -> Result<Build, String> {
        let dir = crate::profile::home().join("self-update");
        let build = compile(&self.source, &dir, commit).await?;
        try_out(&build, &self.source).await?;
        prune(&dir.join("builds"), &[commit, &running_build()]);
        Ok(build)
    }

    fn gave_up(&self, commit: &str, why: &str) {
        if let Err(e) = crate::factory::intake::file_failed_update(&self.source, commit, why) {
            leptos::logging::warn!("the failed update to {commit} was not filed: {e}");
        }
    }
}

async fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    run(Command::new("git").args(args).current_dir(dir), "git")
        .await
        .map(|out| out.trim().to_string())
}

/// Runs a command to its end: its stdout, or the end of what it said.
async fn run(command: &mut Command, what: &str) -> Result<String, String> {
    let out = command
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| format!("Could not run {what}: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if out.status.success() {
        return Ok(stdout);
    }
    let said = format!("{stdout}{}", String::from_utf8_lossy(&out.stderr));
    Err(format!("{what} failed.\n{}", tail(&said)))
}

/// The last lines of a command's output, without its colours.
fn tail(said: &str) -> String {
    static COLOUR: OnceLock<regex::Regex> = OnceLock::new();
    let colour = COLOUR.get_or_init(|| regex::Regex::new("\x1b\\[[0-9;]*m").unwrap());
    let plain = colour.replace_all(said, "");
    let lines: Vec<&str> = plain.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(40)..].join("\n")
}

/// Whether an environment variable is what cargo, cargo-leptos or rustup told
/// this server about its own build, which is not about the one being made.
/// `RUSTUP_TOOLCHAIN` above all: it overrides the `rust-toolchain.toml` of the
/// commit being built.
fn of_this_build(name: &str) -> bool {
    matches!(
        name,
        "CARGO" | "RUSTUP_TOOLCHAIN" | "RUSTUP_TOOLCHAIN_SOURCE"
    ) || ["LEPTOS_", "CARGO_PKG_", "CARGO_MANIFEST_"]
        .iter()
        .any(|p| name.starts_with(p))
}

/// Builds `commit` in a worktree of its own and keeps the result under
/// `builds/<commit>`, where the next build will not touch it.
async fn compile(source: &Path, dir: &Path, commit: &str) -> Result<Build, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("Could not make {}: {e}", dir.display()))?;
    let tree = dir.join("src");
    let tree_arg = tree.to_string_lossy().into_owned();
    let moved = tree.join(".git").exists()
        && git(
            &tree,
            &["checkout", "--quiet", "--force", "--detach", commit],
        )
        .await
        .is_ok();
    if !moved {
        let _ = std::fs::remove_dir_all(&tree);
        let _ = git(source, &["worktree", "prune"]).await;
        git(
            source,
            &["worktree", "add", "--force", "--detach", &tree_arg, commit],
        )
        .await?;
    }

    let target = dir.join("target");
    let site = target.join("site");
    let mut cargo = Command::new("cargo");
    cargo.args(["leptos", "build"]).current_dir(&tree);
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        cargo.arg("--release");
        "release"
    };
    for (name, _) in std::env::vars_os() {
        if of_this_build(&name.to_string_lossy()) {
            cargo.env_remove(name);
        }
    }
    cargo
        .env("CARGO_TARGET_DIR", &target)
        .env("LEPTOS_SITE_ROOT", &site);
    run(&mut cargo, "cargo leptos build").await?;

    let kept = dir.join("builds").join(commit);
    let build = Build {
        commit: commit.to_string(),
        exe: kept.join("factory-app"),
        site: kept.join("site"),
        taken_at: None,
    };
    // A retry of the running commit's folder must not write over its program.
    let _ = std::fs::remove_dir_all(&kept);
    std::fs::create_dir_all(&kept).map_err(|e| format!("Could not keep the build: {e}"))?;
    run(
        Command::new("cp").args(["-r", "--reflink=auto"]).args([
            &target.join(profile).join("factory-app"),
            &site,
            &kept,
        ]),
        "Keeping the build",
    )
    .await?;
    Ok(build)
}

/// Removes every kept build but those named.
fn prune(builds: &Path, keep: &[&str]) {
    for entry in std::fs::read_dir(builds).into_iter().flatten().flatten() {
        if !keep.iter().any(|k| entry.file_name() == *k) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Waits until the server on `port` answers with its page and its script.
///
/// `limit` covers the requests too: a server that takes the connection and
/// then hangs would otherwise hold this, and every later update, for ever.
async fn serves(port: u16, limit: Duration) -> Result<(), String> {
    let probe = async {
        loop {
            let mut served = true;
            for path in ["", "pkg/factory.js"] {
                let page = reqwest::get(format!("http://127.0.0.1:{port}/{path}")).await;
                served &= page.is_ok_and(|r| r.status().is_success());
            }
            if served {
                return;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };
    tokio::time::timeout(limit, probe)
        .await
        .map_err(|_| "The new version started but never served its page.".to_string())
}

/// Starts `build` on a spare port, with an empty profile and the offline
/// model, and asks it for its page and its script.
async fn try_out(build: &Build, source: &Path) -> Result<(), String> {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map_err(|e| format!("No spare port to try the new version on: {e}"))?
        .port();
    let home = build.site.with_file_name("trial");
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).map_err(|e| e.to_string())?;
    let log = home.join("log");
    let out = std::fs::File::create(&log).map_err(|e| e.to_string())?;
    let err = out.try_clone().map_err(|e| e.to_string())?;

    let mut command = Command::new(&build.exe);
    command
        .args(build.args())
        .current_dir(source)
        .env("FACTORY_HOME", &home)
        .env("FACTORY_MODEL", "mock")
        .env(format!("FACTORY_{TRIAL}"), "1")
        .env("LEPTOS_OUTPUT_NAME", "factory")
        .env("LEPTOS_SITE_ADDR", format!("127.0.0.1:{port}"))
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .kill_on_drop(true);
    // Set and empty, so neither the environment nor `.factory.env` has it
    // open a folder or serve HTTPS.
    for name in ["REALM", "TLS_CERT", "TLS_KEY"] {
        command.env(format!("FACTORY_{name}"), "");
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("The new version could not be started: {e}"))?;

    let result = tokio::select! {
        served = serves(port, TRY_OUT) => served,
        ended = child.wait() => Err(match ended {
            Ok(status) => format!("The new version stopped as it started ({status})."),
            Err(e) => format!("The new version could not be watched: {e}"),
        }),
    };
    let _ = child.kill().await;
    let said = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&home);
    result.map_err(|why| format!("{why}\n{}", tail(&said)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    use std::sync::Arc;

    /// A checkout and a builder that only pretend.
    #[derive(Default)]
    struct Fake {
        head: Mutex<String>,
        off: AtomicBool,
        /// Building this commit fails.
        bad: Option<&'static str>,
        slow: bool,
        built: Mutex<Vec<String>>,
        gave_up: Mutex<Vec<String>>,
    }

    impl Fake {
        fn at(head: &str) -> Arc<Self> {
            Arc::new(Self {
                head: Mutex::new(head.into()),
                ..Default::default()
            })
        }
        fn built(&self) -> Vec<String> {
            self.built.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl Steps for Fake {
        fn on(&self) -> bool {
            !self.off.load(SeqCst)
        }
        async fn head(&self) -> Result<String, String> {
            Ok(self.head.lock().unwrap().clone())
        }
        async fn build(&self, commit: &str) -> Result<Build, String> {
            self.built.lock().unwrap().push(commit.into());
            if self.slow {
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
            if self.bad == Some(commit) {
                return Err("does not compile".into());
            }
            Ok(Build {
                commit: commit.into(),
                exe: "exe".into(),
                site: "site".into(),
                taken_at: None,
            })
        }
        fn gave_up(&self, commit: &str, why: &str) {
            self.gave_up
                .lock()
                .unwrap()
                .push(format!("{commit}: {why}"));
        }
    }

    fn updater() -> Arc<Updater> {
        let u = Updater::new(Duration::from_millis(5));
        u.state().current = "old".into();
        Arc::new(u)
    }

    fn drive(u: &Arc<Updater>, f: &Arc<Fake>) -> tokio::task::JoinHandle<Option<Build>> {
        assert!(u.request());
        let (u, f) = (u.clone(), f.clone());
        tokio::spawn(async move { u.drive(&*f).await })
    }

    async fn pause() {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    #[tokio::test]
    async fn a_new_commit_is_built_and_restarted_into() {
        let (u, f) = (updater(), Fake::at("new"));
        assert_eq!(drive(&u, &f).await.unwrap().unwrap().commit, "new");
        assert!(u.state().phase.holds_work());
    }

    #[tokio::test]
    async fn an_unmoved_checkout_or_the_switch_off_builds_nothing() {
        let (u, f) = (updater(), Fake::at("old"));
        assert_eq!(drive(&u, &f).await.unwrap(), None);
        let f2 = Fake::at("new");
        f2.off.store(true, SeqCst);
        assert_eq!(drive(&u, &f2).await.unwrap(), None);
        assert!(f.built().is_empty() && f2.built().is_empty());
        assert_eq!(u.state().phase, UpdatePhase::Idle);
    }

    /// Work can be in the build and yet be recorded as shipped only after its
    /// commit was read. Seeing nothing newer in the checkout settles that.
    #[tokio::test]
    async fn everything_shipped_is_running_once_the_checkout_has_nothing_newer() {
        let u = updater();
        let off = Fake::at("new");
        off.off.store(true, SeqCst);
        assert_eq!(drive(&u, &off).await.unwrap(), None);
        assert_eq!(u.state().up_to_date_at, None, "there is something newer");
        let before = Timestamp::now();
        assert_eq!(drive(&u, &Fake::at("old")).await.unwrap(), None);
        assert!(u.state().up_to_date_at >= before);
    }

    #[tokio::test]
    async fn work_landing_during_a_build_does_not_put_the_restart_off() {
        let u = updater();
        let f = Arc::new(Fake {
            head: Mutex::new("one".into()),
            slow: true,
            ..Default::default()
        });
        let run = drive(&u, &f);
        pause().await;
        *f.head.lock().unwrap() = "two".into();
        assert!(!u.request());
        let landed = Timestamp::now();
        let build = run.await.unwrap().unwrap();
        assert_eq!(build.commit, "one");
        assert_eq!(f.built(), ["one"], "the new server builds the newer one");

        // The new server does not take what landed meanwhile for running.
        use factory_core::dependency::{standing, Dependency, Standing};
        let args: Vec<String> = build
            .args()
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        let since = taken_at_in(&args);
        assert!(since.is_some() && since < landed);
        let mut fix = factory_core::WorkItem::new(
            factory_core::WorkItemId::numbered(1),
            factory_core::CityId::new("factory"),
            "fix it",
            factory_core::Pipeline::bug_fix(),
            None,
        );
        fix.state = factory_core::ItemState::Shipped {
            commit: "two".into(),
            into: "main".into(),
        };
        fix.finished_at = landed;
        let wait = Dependency::on_fix("WO-1", true);
        assert!(matches!(
            standing(&wait, &[fix], &[], since),
            Standing::Waiting(_)
        ));
    }

    #[tokio::test]
    async fn a_failed_build_keeps_the_server_and_can_be_retried() {
        let u = updater();
        let f = Arc::new(Fake {
            head: Mutex::new("bad".into()),
            bad: Some("bad"),
            ..Default::default()
        });
        assert_eq!(drive(&u, &f).await.unwrap(), None);
        assert!(matches!(&u.state().phase, UpdatePhase::Failed { commit, .. } if commit == "bad"));
        assert!(!u.state().phase.holds_work());
        assert_eq!(*f.gave_up.lock().unwrap(), ["bad: does not compile"]);
        *f.head.lock().unwrap() = "good".into();
        assert!(drive(&u, &f).await.unwrap().is_some());
        assert_eq!(f.gave_up.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_failure_is_not_reported_when_something_newer_landed_meanwhile() {
        let u = updater();
        let f = Arc::new(Fake {
            head: Mutex::new("bad".into()),
            bad: Some("bad"),
            slow: true,
            ..Default::default()
        });
        let run = drive(&u, &f);
        pause().await;
        *f.head.lock().unwrap() = "good".into();
        assert!(!u.request());
        assert_eq!(run.await.unwrap().unwrap().commit, "good");
        assert!(f.gave_up.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn switching_off_during_a_build_or_the_wait_prevents_the_restart() {
        let u = updater();
        let f = Arc::new(Fake {
            head: Mutex::new("new".into()),
            slow: true,
            ..Default::default()
        });
        let run = drive(&u, &f);
        pause().await;
        f.off.store(true, SeqCst);
        assert_eq!(run.await.unwrap(), None);
        assert_eq!(f.built(), ["new"]);
        assert!(!u.state().phase.holds_work());

        let f = Fake::at("new");
        let _landing = u.unbreakable().await;
        let run = drive(&u, &f);
        pause().await;
        assert!(u.state().phase.holds_work());
        f.off.store(true, SeqCst);
        assert_eq!(run.await.unwrap(), None);
        assert!(!u.state().phase.holds_work());
    }

    #[tokio::test]
    async fn a_landing_is_never_cut_off_and_none_begins_once_decided() {
        let (u, f) = (updater(), Fake::at("new"));
        let landing = u.unbreakable().await;
        let run = drive(&u, &f);
        pause().await;
        assert!(!run.is_finished(), "a landing is waited for");
        assert!(u.state().phase.holds_work(), "and nothing new starts");
        drop(landing);
        assert!(run.await.unwrap().is_some());

        let next = tokio::time::timeout(Duration::from_millis(30), u.unbreakable()).await;
        assert!(next.is_err(), "the restart is decided");
    }

    #[tokio::test]
    async fn the_version_counts_the_work_landed_in_the_running_commit() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git(repo, &["init", "--quiet"]).await.unwrap();
        let commit = async |message: &str| {
            let who = ["-c", "user.name=t", "-c", "user.email=t@t"];
            let what = ["commit", "--quiet", "--allow-empty", "-m", message];
            git(repo, &[&who[..], &what[..]].concat()).await.unwrap();
            git(repo, &["rev-parse", "HEAD"]).await.unwrap()
        };
        commit("One\n\nFactory-Order: WO-1").await;
        commit("By hand, about the Factory-Order: line").await;
        let running = commit("Two\n\nFixes #7\nFactory-Order: WO-2").await;
        let newer = commit("Three\n\nFactory-Order: WO-3").await;

        // Work that has landed since is not in the build that is running.
        let version = version_at(repo, &running).await.unwrap();
        assert_eq!((version.landed, version.commit), (2, running));
        assert_eq!(version_at(repo, &newer).await.unwrap().landed, 3);
        assert_eq!(version_at(repo, "no-such-commit").await, None);
    }

    #[test]
    fn only_this_servers_own_source_counts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (mine, other) = (root.join("mine"), root.join("other"));
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        assert!(is_source(&mine, &root.join("other/../mine")));
        assert!(!is_source(&mine, &other));
        assert!(!is_source(&mine, &root.join("gone")));
    }

    #[test]
    fn a_build_tells_the_new_program_what_it_is() {
        let build = Build {
            commit: "abc".into(),
            exe: "exe".into(),
            site: "/a site".into(),
            taken_at: Some(Timestamp(7)),
        };
        let args: Vec<String> = build
            .args()
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        assert_eq!(argument(&args, COMMIT_FLAG).as_deref(), Some("abc"));
        assert_eq!(argument(&args, SITE_FLAG).as_deref(), Some("/a site"));
        assert_eq!(taken_at_in(&args), Some(Timestamp(7)));
        assert_eq!(argument(&args[..1], COMMIT_FLAG), None);
    }

    #[test]
    fn a_build_does_not_inherit_the_toolchain_of_this_one() {
        for name in [
            "RUSTUP_TOOLCHAIN",
            "RUSTUP_TOOLCHAIN_SOURCE",
            "CARGO",
            "CARGO_MANIFEST_DIR",
            "LEPTOS_SITE_ROOT",
        ] {
            assert!(of_this_build(name), "{name} should not be passed on");
        }
        // The user's own settings are.
        for name in ["PATH", "CARGO_HOME", "RUSTUP_HOME", "RUSTC_WRAPPER"] {
            assert!(!of_this_build(name), "{name} should be passed on");
        }
    }

    #[tokio::test]
    async fn a_call_from_an_older_tab_is_answered_in_words() {
        use axum::response::IntoResponse;
        use leptos::server_fn::error::{FromServerFnError, ServerFnError};
        let answer = no_such_call().await.into_response();
        assert_eq!(answer.status(), 410);
        let body = axum::body::to_bytes(answer.into_body(), 10_000).await;
        let error: ServerFnError = FromServerFnError::de(body.unwrap());
        assert!(matches!(error, ServerFnError::ServerError(m) if m.contains("Reload")));
    }

    #[tokio::test]
    async fn a_browser_asks_before_reusing_a_file_unless_told_otherwise() {
        use axum::http::header::CACHE_CONTROL;
        use axum::response::IntoResponse;
        let plain = ask_before_reusing("bundle".into_response()).await;
        assert_eq!(plain.headers()[CACHE_CONTROL], "no-cache");
        let own = ([(CACHE_CONTROL, "max-age=60")], "picture").into_response();
        let own = ask_before_reusing(own).await;
        assert_eq!(own.headers()[CACHE_CONTROL], "max-age=60");
    }

    #[test]
    fn only_the_named_builds_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a", "b", "c"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        prune(dir.path(), &["a", "c"]);
        assert!(dir.path().join("a").exists() && dir.path().join("c").exists());
        assert!(!dir.path().join("b").exists());
    }

    #[tokio::test]
    async fn a_server_that_never_answers_is_given_up_on() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let silent = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        // The outer limit only keeps a regression from hanging the suite.
        let given_up = tokio::time::timeout(
            Duration::from_secs(10),
            serves(port, Duration::from_millis(200)),
        )
        .await
        .expect("the limit covers a request that is never answered");
        assert!(given_up.unwrap_err().contains("never served"));
        silent.abort();
    }

    #[tokio::test]
    async fn a_server_that_answers_passes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new().fallback(|| async { "page" });
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        assert_eq!(serves(port, Duration::from_secs(10)).await, Ok(()));
        server.abort();
    }

    #[test]
    fn a_failure_is_shown_without_its_colours() {
        assert_eq!(tail("\x1b[31merror\x1b[0m: no\n\n"), "error: no");
    }
}
