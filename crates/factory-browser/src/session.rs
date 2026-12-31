//! Per-plan Chrome sessions and the CDP operations shared by browser tools.
//!
//! The manager owns state instead of each tool value because Kingdom rebuilds
//! its tool list for every Tool call. State on a tool would therefore look
//! persistent in one call and vanish in the next, breaking login and any other
//! flow whose meaning spans multiple browser actions.

use crate::profile::{PerfReading, ProfilingState};
use crate::screencast::{ScreencastBroker, ScreencastEvent};
use chromiumoxide::{
    async_process::Child,
    browser::{Browser, BrowserConfig},
    cdp::{
        browser_protocol::{
            emulation::SetDeviceMetricsOverrideParams,
            input::{DispatchKeyEventParams, DispatchKeyEventType},
            page::CaptureScreenshotFormat,
        },
        js_protocol::runtime::{EvaluateParams, EventConsoleApiCalled},
    },
    handler::{viewport::Viewport, HandlerConfig},
    page::ScreenshotParams,
    Handler, Page,
};
use futures::StreamExt;
use serde_json::Value;
use std::{
    collections::{HashMap, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio::{io::AsyncBufReadExt as _, sync::RwLock, task::JoinHandle};

const INIT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CONSOLE_LOGS: usize = 1_000;

/// How long a browser is given to close politely before it is killed.
///
/// Short on purpose. This runs on paths where the decision is already made --
/// the plan has settled, or the session has gone cold -- so the only question
/// is whether Chrome gets to flush its profile on the way out. Waiting minutes
/// for a wedged socket to answer that would hold up every session behind it.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// How often the reaper looks for sessions that have gone cold.
///
/// Much shorter than the idle window it enforces, so that a browser is closed
/// near the moment it qualifies rather than up to a full window later.
const REAP_INTERVAL: Duration = Duration::from_secs(60);

/// The viewport a plan's browser opens at, unless [`VIEWPORT_VAR`] says
/// otherwise.
///
/// Chosen against *Kingdom's own* responsive thresholds rather than picked as a
/// round number. `factory_app::app::RAIL_FOLDS_BELOW` folds the cities rail
/// under 1250px and `style/components/_file-tree.scss` hides the files rail
/// under its own; the previous default of 1024x768 sat on the wrong side of
/// both, so a plan opening the conversation to check its work was shown a *folded*
/// interface and had to resize before its first screenshot was worth taking.
/// 1440x900 clears every threshold this product has, with room to spare for the
/// next one.
const DEFAULT_VIEWPORT: (u32, u32) = (1440, 900);

/// Reads a `FACTORY_*` setting, falling back to its older `KINGDOM_*` name.
fn setting(name: &str) -> Result<String, std::env::VarError> {
    std::env::var(name).or_else(|_| {
        let legacy = name.replacen("FACTORY_", "KINGDOM_", 1);
        std::env::var(legacy)
    })
}

/// Overrides [`DEFAULT_VIEWPORT`], as `WIDTHxHEIGHT` -- for deliberately
/// testing a narrow layout, which is the one case the default is wrong for.
pub const VIEWPORT_VAR: &str = "FACTORY_BROWSER_VIEWPORT";

/// Takes WebGL *away* from a plan's browser, for a machine that wants it back.
///
/// **On by default**, which is the opposite of what this variable used to mean,
/// and the reversal is worth explaining because the old default was chosen from
/// a measurement that blamed the wrong thing.
///
/// # What was actually expensive
///
/// Not WebGL. Pace. A headless browser has no GPU, so Chrome rasterises in
/// SwiftShader on the CPU, where cost is very nearly linear in frames drawn --
/// measured on one full-viewport WebGL page at 1440x900: 5.46 cores uncapped,
/// 1.04 at ten frames a second, 0.20 at two.
///
/// The app's former map made the point sharply: 9.50 cores on its own screen
/// and 0.00 when the same scene was drawn less often. Pace, not WebGL, is the
/// cost.
///
/// # What turning it off still buys
///
/// A plan sent to *someone else's* WebGL page -- a globe, a game, a three.js
/// demo -- meets whatever frame rate that page asks for, and pays the uncapped
/// price for it. `FACTORY_BROWSER_WEBGL=off` is the blunt instrument for that, and for any
/// machine where a plan has no business rendering at all.
///
/// [`crate::session::CPUS_VAR`] is the gentler answer to the same worry: it
/// bounds what any page can take without taking WebGL from all of them.
pub const WEBGL_VAR: &str = "FACTORY_BROWSER_WEBGL";

/// How many CPUs a plan's browser may spread itself across.
///
/// Defaults to [`DEFAULT_BROWSER_CPUS`]. `0` -- or any of the usual words for
/// no -- lifts the limit entirely.
///
/// # Why a browser is confined at all, measured
///
/// Because of how software rendering scales, which is the opposite of the way
/// one would hope. With no GPU, Chrome rasterises in SwiftShader, and
/// SwiftShader sizes its thread pool from the machine: on a twenty-core box it
/// will happily use most of them, whether or not the page needs it.
///
/// Kingdom's own map, headless, world already standing and nothing happening:
///
/// | CPUs allowed | Cost |
/// |---|---|
/// | all twenty | 7.5 cores |
/// | six | 2.06 cores |
/// | four | 1.72 cores |
/// | two | 1.29 cores |
///
/// Note what that table is *not*. It is not the frame rate -- the same map at
/// one frame a second still cost 4.09 cores unconfined. Most of what
/// SwiftShader spends is spent whether or not there is a frame to draw, which
/// is why pacing alone could not fix this and why the ceiling is a default
/// rather than an option.
///
/// A count, not a mask: the CPUs chosen are this process's own, so a Kingdom
/// already confined to some cores hands out a subset of those rather than
/// escaping onto cores it was denied.
pub const CPUS_VAR: &str = "FACTORY_BROWSER_CPUS";

/// How many CPUs a browser gets unless [`CPUS_VAR`] says otherwise.
///
/// Four, from the table above: the knee of the curve. Two is cheaper still but
/// slows the work that is genuinely *bounded* -- a world took eight seconds to
/// stand on two CPUs against about five on four -- and that is time a plan
/// spends waiting rather than cost the machine absorbs. Four keeps a browser
/// under two cores while leaving enough parallelism to get the expensive,
/// finite things over with.
const DEFAULT_BROWSER_CPUS: usize = 4;

/// How long a browser may sit untouched before it is closed, as a duration.
///
/// See [`idle_timeout`] for the default and the reasoning.
pub const IDLE_VAR: &str = "FACTORY_BROWSER_IDLE";

/// How long the pointer rests on a target before the button goes down.
///
/// Not politeness: a hover-driven UI cannot react to a press that arrives in
/// the same batch as the move. chromiumoxide's `click` dispatches `mouseMoved`
/// and `mousePressed` back to back over one CDP connection, so a page whose
/// click handler reads *what is currently hovered* -- Kingdom's own map is one,
/// and so is every tooltip and menu that opens on hover -- sees the press
/// before any frame has been drawn with the pointer in its new place. A beat
/// between the two is what makes a synthetic click behave like a human one.
const HOVER_SETTLE: Duration = Duration::from_millis(120);

/// The viewport to launch at: the environment's, else [`DEFAULT_VIEWPORT`].
///
/// A value that will not parse falls back rather than failing the launch. A
/// typo'd size is worth ignoring; it is not worth leaving a plan with no
/// browser at all, and the fallback is a working viewport rather than a guess.
fn configured_viewport() -> (u32, u32) {
    let Ok(raw) = setting(VIEWPORT_VAR) else {
        return DEFAULT_VIEWPORT;
    };
    parse_viewport(&raw).unwrap_or(DEFAULT_VIEWPORT)
}

fn parse_viewport(raw: &str) -> Option<(u32, u32)> {
    let (width, height) = raw.trim().split_once(['x', 'X'])?;
    let width: u32 = width.trim().parse().ok()?;
    let height: u32 = height.trim().parse().ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

/// Whether this machine's browsers are to have WebGL, per [`WEBGL_VAR`].
///
/// Yes unless explicitly refused. The asymmetry with the old reading is
/// deliberate: a typo in this variable now leaves a *working* browser rather
/// than a silently crippled one, which is the right way round for a setting
/// whose failure mode used to be "the map never appears and nobody knows why".
fn webgl_wanted() -> bool {
    !setting(WEBGL_VAR).is_ok_and(|raw| reads_as_no(&raw))
}

/// Whether a setting's value is an explicit no.
///
/// Separated from the environment read so it can be tested without mutating
/// process-wide state, which two tests running in parallel would race over.
///
/// Only an unambiguous no counts, in the same spirit the old yes-reading had:
/// a value nobody can read as a refusal leaves the default alone.
fn reads_as_no(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "off" | "0" | "false" | "no"
    )
}

/// How many CPUs to confine a browser to, per [`CPUS_VAR`].
///
/// `None` means do not confine at all, which the user can ask for with `0` or
/// with any of the words [`reads_as_no`] accepts. Anything unparsable falls
/// back to [`DEFAULT_BROWSER_CPUS`] rather than to no limit, because a typo
/// should not quietly hand a browser the whole machine.
fn configured_cpus() -> Option<usize> {
    let Ok(raw) = setting(CPUS_VAR) else {
        return Some(DEFAULT_BROWSER_CPUS);
    };
    parse_cpus(&raw)
}

/// Reads a CPU ceiling, separated from the environment so it can be tested.
///
/// `None` for an explicit refusal; [`DEFAULT_BROWSER_CPUS`] for anything that
/// does not parse as a number of CPUs.
fn parse_cpus(raw: &str) -> Option<usize> {
    let trimmed = raw.trim();
    if reads_as_no(trimmed) {
        return None;
    }
    match trimmed.parse::<usize>() {
        Ok(0) => None,
        Ok(count) => Some(count),
        Err(_) => Some(DEFAULT_BROWSER_CPUS),
    }
}

/// How long a session may go untouched before the reaper closes it.
///
/// Fifteen minutes, not one. Relaunching is cheap in time -- a quarter of a
/// second to a live CDP socket -- but it is not cheap in *meaning*: a session
/// carries the cookies and page state that make a multi-step flow testable, and
/// that is the whole reason sessions are per-plan rather than per-call. The
/// window is therefore long enough that a model thinking between Tool calls
/// never loses its login, and short enough that a plan which browsed once this
/// morning is not still holding nine processes tonight.
///
/// `0` disables the reaper, for anyone who would rather keep every browser.
fn idle_timeout() -> Option<Duration> {
    const DEFAULT: Duration = Duration::from_secs(15 * 60);
    let Ok(raw) = setting(IDLE_VAR) else {
        return Some(DEFAULT);
    };
    match parse_idle(&raw) {
        // An explicit zero is an instruction, not a failure: keep everything.
        Some(zero) if zero.is_zero() => None,
        Some(wanted) => Some(wanted),
        // Unparseable falls back rather than failing, exactly as the viewport
        // does -- a typo is not worth leaving every browser immortal.
        None => Some(DEFAULT),
    }
}

/// Reads an idle window: bare seconds, or a `s`/`m`/`h` suffix.
fn parse_idle(raw: &str) -> Option<Duration> {
    let raw = raw.trim();
    let (number, scale) = match raw.strip_suffix(['s', 'S']) {
        Some(number) => (number, 1),
        None => match raw.strip_suffix(['m', 'M']) {
            Some(number) => (number, 60),
            None => match raw.strip_suffix(['h', 'H']) {
                Some(number) => (number, 60 * 60),
                None => (raw, 1),
            },
        },
    };
    let value: u64 = number.trim().parse().ok()?;
    Some(Duration::from_secs(value.checked_mul(scale)?))
}

#[derive(Debug, Error)]
pub enum BrowserError {
    #[error("Chrome is not available. Install Google Chrome or Chromium, or set FACTORY_CHROME_EXECUTABLE to its executable path. Details: {0}")]
    ChromeUnavailable(String),
    #[error("browser operation failed: {0}")]
    Operation(String),
    #[error("browser operation timed out after {0:?}")]
    Timeout(Duration),
}

impl From<chromiumoxide::error::CdpError> for BrowserError {
    fn from(error: chromiumoxide::error::CdpError) -> Self {
        Self::Operation(error.to_string())
    }
}

#[derive(Debug, Clone)]
pub struct ConsoleEntry {
    pub level: String,
    pub text: String,
}

pub struct Screenshot {
    pub png: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyMethod {
    Cdp,
    Js,
}

struct BrowserSession {
    // Dropping this handle closes Chrome. Keeping it beside the page makes that
    // lifetime explicit; retaining only `Page` produces a dead CDP connection.
    //
    // Not `_browser` any more: [`BrowserSession::shut_down`] needs it by
    // mutable reference to ask Chrome to leave politely before killing it.
    browser: Browser,
    /// Chrome, or the `nsenter` it was launched through.
    child: Child,
    handler: JoinHandle<()>,
    console_task: JoinHandle<()>,
    /// This session's user-data directory, so closing can take it with it.
    profile: PathBuf,
    /// When this session was last asked to do anything.
    ///
    /// Read by the reaper, written by every operation that goes through
    /// [`BrowserSessionManager::session`]. A `Mutex` rather than the session's
    /// own `RwLock` because touching must be possible under a *read* guard --
    /// browser calls hold one for their whole duration, and a clock that
    /// required exclusive access would serialise them all behind each other.
    last_used: Mutex<Instant>,
    page: Page,
    console: Arc<Mutex<VecDeque<ConsoleEntry>>>,
    /// The live screencast, if anyone is watching.
    ///
    /// `Weak` deliberately: the viewers own the broker, so it dies when the last
    /// of them goes and Chrome stops painting frames nobody is looking at. A
    /// strong reference here would keep every screencast alive for the life of
    /// the session, which is the exact cost the lazy start exists to avoid.
    ///
    /// It is also what pins a session against the reaper: a browser somebody is
    /// *watching* is a browser in use, whatever the clock says.
    screencast: tokio::sync::Mutex<std::sync::Weak<ScreencastBroker>>,
    /// Which profiling machines this session has running.
    ///
    /// On the session because that is their scope: a CPU profile belongs to a
    /// browser, not to the call that started it, and the call that stops it is
    /// a different one entirely.
    profiling: Arc<Mutex<ProfilingState>>,
}

impl BrowserSession {
    /// Attaches a viewer, starting the screencast if this is the first.
    async fn watch(
        &self,
    ) -> Result<
        (
            Arc<ScreencastBroker>,
            tokio::sync::broadcast::Receiver<ScreencastEvent>,
            Option<String>,
        ),
        BrowserError,
    > {
        let mut slot = self.screencast.lock().await;
        if let Some(broker) = slot.upgrade() {
            let (frames, url) = broker.subscribe().await;
            return Ok((broker, frames, url));
        }
        // First viewer pays for starting the capture; the rest share it.
        let broker = ScreencastBroker::start(self.page.clone()).await?;
        *slot = Arc::downgrade(&broker);
        let (frames, url) = broker.subscribe().await;
        Ok((broker, frames, url))
    }

    /// Marks this session as in use, now.
    fn touch(&self) {
        *self
            .last_used
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now();
    }

    /// How long this session has been left alone.
    fn idle_for(&self) -> Duration {
        self.last_used
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .elapsed()
    }

    /// Whether anybody is watching this session's screencast.
    ///
    /// The `Weak` upgrading is the whole answer: viewers hold the only strong
    /// references, so a broker that still upgrades has at least one viewer.
    async fn is_watched(&self) -> bool {
        self.screencast.lock().await.upgrade().is_some()
    }

    /// Ends this browser and everything it was holding.
    ///
    /// Asks Chrome to close first and kills only if that does not take: a
    /// browser given the chance to exit flushes its profile and reaps its own
    /// children, where a kill leaves both to the operating system. Bounded,
    /// because a wedged CDP socket must not stall the reaper behind it.
    ///
    /// Deliberately infallible. Every caller is on a path where the work is
    /// already done -- a plan has settled, or a session has gone cold -- and
    /// there is nothing useful to do with a failure to close something that is
    /// being thrown away.
    async fn shut_down(&mut self, plan: &str) {
        // Stop reading before stopping the browser, so neither task wakes up to
        // find its socket gone and logs about it.
        self.console_task.abort();

        let closed = tokio::time::timeout(SHUTDOWN_TIMEOUT, self.browser.close())
            .await
            .is_ok();
        if !closed {
            let _ = self.child.kill().await;
        }
        // Either way, collect the child rather than leaving a zombie.
        let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, self.child.wait()).await;
        // In a namespace the child is `nsenter`, and killing it leaves Chrome.
        kill_holders_of(&self.profile);

        self.handler.abort();

        // The profile is this session's alone -- named from the plan id -- so
        // it goes with it. This is the reclaim that keeps /tmp from filling.
        // From inside too: a walled-off plan's profile is in its private /tmp. If
        // its namespace has gone, that went with it.
        if !enter_prefix(plan).is_empty() {
            let _ = inside(plan, r#"rm -rf -- "$1""#, &[&self.profile]).await;
        }
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}

/// How a plan's Chrome is placed inside that plan's network namespace: given a
/// plan id, the argv prefix to launch under, or empty for no namespace.
type EnterNamespace = Box<dyn Fn(&str) -> Vec<String> + Send + Sync>;

/// How a plan's Chrome is placed inside that plan's network namespace.
///
/// A hook rather than a direct call because `factory-browser` must not know
/// what a network namespace is: it is the crate that drives a browser, and
/// `factory-app` is the crate that owns namespaces. `factory-app` installs this
/// at startup and this crate simply asks.
///
/// **Why Chrome must be in the namespace at all.** A plan with its own network
/// runs its dev server on *its* `127.0.0.1:3000`. A Chrome on the host asked to
/// navigate there would reach the host's `:3000` -- which belongs to the user,
/// or to another plan entirely -- and screenshot the wrong project while
/// reporting success. That is a silent wrong answer, which is worse than a
/// failure, so the browser goes where the server is.
static ENTER_NAMESPACE: OnceLock<EnterNamespace> = OnceLock::new();

/// Teaches this crate how to enter a plan's network namespace.
///
/// Called once, by `factory-app`, before any browser is launched. A process
/// that never calls it gets ordinary host-network browsers, which is exactly
/// what a plan on the shared network should have.
pub fn on_enter_namespace(hook: impl Fn(&str) -> Vec<String> + Send + Sync + 'static) {
    let _ = ENTER_NAMESPACE.set(Box::new(hook));
}

/// How a plan reserves a fixed CDP port inside its own namespace, and puts a
/// relay in place that lets the host reach it.
///
/// A companion to [`ENTER_NAMESPACE`] rather than folded into it, because the
/// two questions are asked at different times: the namespace prefix is needed
/// to launch Chrome at all, where the port has to be **known before launch**,
/// since it is handed to Chrome as `--remote-debugging-port` and cannot be
/// read back afterwards the way a kernel-chosen one can. `None` from the hook,
/// or no hook installed, means an ordinary kernel-chosen port -- the ordinary
/// path is unaffected.
type ReserveCdpPort = Box<
    dyn Fn(&str) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<u16>> + Send>>
        + Send
        + Sync,
>;

static RESERVE_CDP_PORT: OnceLock<ReserveCdpPort> = OnceLock::new();

/// Teaches this crate how to reserve a plan's CDP port. Called once, beside
/// [`on_enter_namespace`], by `factory-app`.
pub fn on_reserve_cdp_port<F, Fut>(hook: F)
where
    F: Fn(&str) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Option<u16>> + Send + 'static,
{
    let _ = RESERVE_CDP_PORT.set(Box::new(move |plan| Box::pin(hook(plan))));
}

async fn reserved_cdp_port(plan: &str) -> Option<u16> {
    match RESERVE_CDP_PORT.get() {
        Some(hook) => hook(plan).await,
        None => None,
    }
}

/// The argv prefix that puts this plan's Chrome in its own namespace, if any.
fn enter_prefix(plan: &str) -> Vec<String> {
    ENTER_NAMESPACE
        .get()
        .map(|hook| hook(plan))
        .unwrap_or_default()
}

impl BrowserSession {
    async fn launch(plan: &str) -> Result<Self, BrowserError> {
        let chrome = browser_program()?;
        // Profiles persist between Tool calls because the Chrome process
        // persists. Reusing one after a server crash leaves Chromium's
        // SingletonLock behind and turns every future launch into a false
        // "Chrome missing" -- so the profile is removed before every launch.
        //
        // From inside the plan's namespace first, because that is where Chrome
        // keeps it: a walled-off plan's `/tmp` is its own. This directory, at the
        // same path out here, then holds only the claim and the launcher.
        let profile = profile_dir(plan);
        let chrome = prepare_inside(plan, &profile, &chrome).await?;
        let _ = std::fs::remove_dir_all(&profile);
        let _ = std::fs::create_dir_all(&profile);
        // Claim it for this server, so [`sweep_orphans`] can tell a browser that
        // is still owned from one whose owner died. Before the launch, because a
        // server in another process table cannot see that Chrome is using it.
        claim(&profile);
        let (width, height) = configured_viewport();
        let viewport = Viewport {
            width,
            height,
            device_scale_factor: Some(1.0),
            emulating_mobile: false,
            is_landscape: true,
            has_touch: false,
        };

        // A fixed CDP port, only for a plan with a namespace of its own. See
        // `on_reserve_cdp_port` for why this has to be known *before* launch:
        // handed to Chrome as `--remote-debugging-port` via `BrowserConfig`'s
        // own `port()`, so the address Chrome prints is right out here too.
        // `None` here, the ordinary case, keeps `port: 0` and
        // today's ephemeral-port behaviour exactly.
        let cdp_port = reserved_cdp_port(plan).await;

        let mut builder = BrowserConfig::builder()
            .new_headless_mode()
            .no_sandbox()
            // chromiumoxide's `arg()` already prepends "--" to the key it is
            // given, so passing "--disable-gpu" here produced the literal flag
            // "----disable-gpu" -- unknown to Chrome, and silently ignored.
            // Spelled correctly it turns off *hardware* acceleration, which a
            // headless browser on a server has no use for.
            //
            // It does NOT stop the software GPU. Chrome falls back to ANGLE's
            // SwiftShader and rasterises WebGL on the CPU regardless of this
            // flag -- so on a machine with no usable GPU, which is every
            // machine a headless plan browser runs on, this changes nothing
            // about what WebGL costs. What that costs is decided by how many
            // frames a page asks for; see [`WEBGL_VAR`].
            .arg("disable-gpu")
            // Caps the disk caches. Chromium's own default is a fraction of
            // free space, which on a developer machine is enormous: six
            // navigations to Kingdom's own conversation grew one profile to 167 MB,
            // and the profiles left behind in /tmp reached 672 MB each, almost
            // all of it `Default/Code Cache`. Capped, the same six navigations
            // leave 3 MB. A plan's browser is a scratch browser; it does not
            // need a year of compiled JavaScript.
            .arg("disk-cache-size=52428800")
            .arg("media-cache-size=52428800")
            .viewport(viewport.clone())
            .user_data_dir(profile.clone());

        if let Some(port) = cdp_port {
            builder = builder.port(port);
        }

        // Withheld only when the user has asked for it to be, which is the
        // reverse of how this once read.
        //
        // Without the software rasteriser there is no WebGL at all on a
        // headless browser -- there is no hardware path to fall back to -- so
        // this flag is the difference between a plan that can look at
        // Kingdom's own map and one that watches a loading card forever. The
        // cost that once justified it belonged to *pace*, and is now held down
        // where it arises, in the engine. See [`WEBGL_VAR`] for the figures.
        if !webgl_wanted() {
            builder = builder.arg("disable-software-rasterizer");
        }

        let executable = match launch_script(&enter_prefix(plan), cpu_limit(), &chrome) {
            Some(script) => write_launcher(&profile, &script)?,
            None => chrome,
        };
        builder = builder.chrome_executable(executable);

        let config = builder.build().map_err(BrowserError::ChromeUnavailable)?;
        let (browser, mut child, mut handler) = start(&config, viewport).await.map_err(|why| {
            kill_holders_of(&profile);
            BrowserError::ChromeUnavailable(why)
        })?;

        let handler_task =
            tokio::spawn(async move { while let Some(_event) = handler.next().await {} });
        let page = match tokio::time::timeout(INIT_TIMEOUT, browser.new_page("about:blank")).await {
            Ok(Ok(page)) => page,
            Ok(Err(error)) => {
                handler_task.abort();
                let _ = child.kill().await;
                kill_holders_of(&profile);
                return Err(BrowserError::ChromeUnavailable(error.to_string()));
            }
            Err(_) => {
                handler_task.abort();
                let _ = child.kill().await;
                kill_holders_of(&profile);
                return Err(BrowserError::ChromeUnavailable(
                    "Chrome launched but its first page timed out".to_string(),
                ));
            }
        };

        // Install the in-page helper into every future document, before the
        // page's own scripts. React registers its fiber roots into whatever
        // hook exists at startup, and the longtask observer has to be running
        // before there is any work to observe -- so installing it when
        // profiling begins would be too late for both. Harmless on a page that
        // uses neither.
        //
        // Best effort and bounded: the browser is perfectly usable without it,
        // and a wedged socket here must not hang the launch.
        let helper =
            chromiumoxide::cdp::browser_protocol::page::AddScriptToEvaluateOnNewDocumentParams::new(
                crate::perf::HELPER_SCRIPT.to_string(),
            );
        let _ = tokio::time::timeout(INIT_TIMEOUT, page.execute(helper)).await;

        let console = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_CONSOLE_LOGS)));
        let mut events = page.event_listener::<EventConsoleApiCalled>().await?;
        let captured = Arc::clone(&console);
        let console_task = tokio::spawn(async move {
            while let Some(event) = events.next().await {
                let text = event
                    .args
                    .iter()
                    .map(|arg| {
                        arg.value
                            .as_ref()
                            .map(|value| match value {
                                Value::String(text) => text.clone(),
                                other => other.to_string(),
                            })
                            .or_else(|| arg.description.clone())
                            .unwrap_or_else(|| "undefined".to_string())
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                let mut logs = captured
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if logs.len() == MAX_CONSOLE_LOGS {
                    logs.pop_front();
                }
                logs.push_back(ConsoleEntry {
                    level: format!("{:?}", event.r#type).to_lowercase(),
                    text,
                });
            }
        });

        Ok(Self {
            browser,
            child,
            handler: handler_task,
            console_task,
            profile,
            last_used: Mutex::new(Instant::now()),
            page,
            console,
            screencast: tokio::sync::Mutex::new(std::sync::Weak::new()),
            profiling: Arc::new(Mutex::new(ProfilingState::default())),
        })
    }
}

/// Owns one live Chrome session per plan.
///
/// A process-global browser would leak cookies and page state between plans;
/// per-Tool call browsers lose exactly the continuity these tools exist to
/// inspect. The plan id is therefore the session boundary, just as it is for
/// tmux.
///
/// # A session ends
///
/// It did not, once, and that was the largest cost this crate imposed: an
/// insert-only map meant a plan which took one screenshot in the morning still
/// held nine processes and most of a gigabyte at midnight. There are now three
/// endings, and between them they cover every way a browser stops being
/// wanted:
///
/// - [`Self::close`], when a plan settles -- the browser's work is over
///   because the plan's is;
/// - [`Self::reap_idle`], when nobody has used one for a while and nobody is
///   watching it;
/// - [`sweep_orphans`] at startup, for the browsers a previous server did not
///   live long enough to close.
pub struct BrowserSessionManager {
    sessions: RwLock<HashMap<String, Arc<RwLock<BrowserSession>>>>,
}

impl Default for BrowserSessionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BrowserSessionManager {
    #[must_use]
    pub fn new() -> Self {
        Self {
            sessions: RwLock::new(HashMap::new()),
        }
    }

    async fn session(&self, plan: &str) -> Result<Arc<RwLock<BrowserSession>>, BrowserError> {
        if let Some(session) = self.sessions.read().await.get(plan).cloned() {
            // Every operation goes through here, so this is the one place that
            // has to remember to wind the clock the reaper reads.
            session.read().await.touch();
            return Ok(session);
        }
        // Keep the write lock through launch. Launch is rare, and allowing two
        // concurrent first Tool calls to race would orphan one Chrome process.
        let mut sessions = self.sessions.write().await;
        if let Some(session) = sessions.get(plan).cloned() {
            session.read().await.touch();
            return Ok(session);
        }
        let session = Arc::new(RwLock::new(BrowserSession::launch(plan).await?));
        sessions.insert(plan.to_string(), Arc::clone(&session));
        Ok(session)
    }

    /// Closes a plan's browser, if it has one.
    ///
    /// The counterpart of `factory_app::tools::tmux::dismiss`, and called from
    /// the same place for the same reason: when a plan settles, the resources
    /// it was holding are nobody's, and leaving them for the user to notice
    /// would be this product committing the exact mistake it exists to prevent.
    ///
    /// Idempotent and quiet. Closing a plan that never browsed does nothing,
    /// which is what an honest answer to "end this" looks like when there is
    /// nothing to end.
    pub async fn close(&self, plan: &str) {
        // Taken out of the map first, under the write lock, so that a Tool call
        // arriving mid-shutdown launches a fresh browser rather than finding a
        // half-closed one.
        let removed = self.sessions.write().await.remove(plan);
        let Some(session) = removed else {
            return;
        };
        session.write().await.shut_down(plan).await;
    }

    /// Closes every session that has gone cold.
    ///
    /// "Cold" is idle for longer than [`IDLE_VAR`] *and* unwatched: a browser
    /// the user has the browser view open on is in use by definition, whatever the
    /// clock says, and closing one out from under him would replace a picture
    /// with an error while he was looking at it.
    ///
    /// Returns which plans were closed, for the test and for anyone who wants
    /// to log it.
    pub async fn reap_idle(&self, after: Duration) -> Vec<String> {
        // Decided under a read lock, so a long-running browser call is not
        // blocked behind a survey it is not part of.
        let mut cold = Vec::new();
        for (plan, session) in self.sessions.read().await.iter() {
            let guard = session.read().await;
            if guard.idle_for() >= after && !guard.is_watched().await {
                cold.push(plan.clone());
            }
        }

        // `close` re-checks under the write lock, so a session that was touched
        // between the survey and here is simply closed a minute later instead.
        let mut closed = Vec::new();
        for plan in cold {
            self.close(&plan).await;
            closed.push(plan);
        }
        closed
    }

    /// Starts the reaper, and returns the handle that stops it.
    ///
    /// Spawned rather than driven by the caller because there is no loop in
    /// this process that a browser could hang its housekeeping off: Tool calls
    /// arrive and finish, and the thing being cleaned up is precisely what is
    /// left when they stop arriving.
    ///
    /// Takes `&'static self` because that is how the manager is actually held
    /// -- one `OnceLock` for the life of the server, shared by the tools and
    /// the screencast. Asking for an `Arc` instead would mean wrapping a value
    /// that already outlives everything, purely to satisfy a spawn.
    ///
    /// `None` when [`IDLE_VAR`] disables reaping, so "no reaper is running" is
    /// visible in the type rather than being a task that wakes to do nothing.
    pub fn start_reaper(&'static self) -> Option<JoinHandle<()>> {
        let after = idle_timeout()?;
        Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(REAP_INTERVAL).await;
                self.reap_idle(after).await;
            }
        }))
    }

    /// How many browsers are alive. For diagnostics and tests.
    pub async fn live(&self) -> usize {
        self.sessions.read().await.len()
    }

    /// Attaches a viewer to a plan's browser, if it already has one.
    ///
    /// **Never launches Chrome.** `Ok(None)` means this plan has no browser and
    /// the caller should say so. That restraint is the point: looking must not
    /// be an act that spawns a process. A screencast that started a browser by
    /// being opened would manufacture exactly the invisible resource this
    /// product exists to make visible -- and the user would be watching a blank
    /// page his model never asked for.
    ///
    /// The returned `Arc` is what keeps the screencast alive; dropping it
    /// detaches this viewer, and dropping the last one stops the capture.
    pub async fn watch(
        &self,
        plan: &str,
    ) -> Result<
        Option<(
            Arc<ScreencastBroker>,
            tokio::sync::broadcast::Receiver<ScreencastEvent>,
            Option<String>,
        )>,
        BrowserError,
    > {
        let Some(session) = self.sessions.read().await.get(plan).cloned() else {
            return Ok(None);
        };
        let guard = session.read().await;
        guard.watch().await.map(Some)
    }

    /// Runs one profiling operation against a plan's browser.
    ///
    /// The whole profiling surface goes through one method taking a closure,
    /// rather than a dozen forwarding methods, because every one of them wants
    /// the same two things -- the page, and the session's profiling state -- and
    /// writing that pairing out a dozen times is a dozen chances to take the
    /// locks in a different order.
    pub async fn profiling<T, F>(&self, plan: &str, work: F) -> Result<T, BrowserError>
    where
        F: for<'a> FnOnce(
            &'a Page,
            Arc<Mutex<ProfilingState>>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<T, BrowserError>> + Send + 'a>,
        >,
    {
        let session = self.session(plan).await?;
        let guard = session.read().await;
        let state = Arc::clone(&guard.profiling);
        work(&guard.page, state).await
    }

    /// Opens a measurement window, runs `steps`, and reads what happened.
    ///
    /// The bracket is here rather than in the caller so that the window cannot
    /// be left open: whatever `steps` does, the read happens.
    pub async fn measure<F>(&self, plan: &str, steps: F) -> Result<PerfReading, BrowserError>
    where
        F: for<'a> FnOnce(
            &'a Page,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(), BrowserError>> + Send + 'a>,
        >,
    {
        let session = self.session(plan).await?;
        let guard = session.read().await;
        crate::profile::perf_reset(&guard.page).await?;
        steps(&guard.page).await?;
        Ok(crate::profile::perf_read(&guard.page).await)
    }

    pub async fn navigate(
        &self,
        plan: &str,
        url: &str,
        timeout: Duration,
    ) -> Result<(), BrowserError> {
        let session = self.session(plan).await?;
        let guard = session.read().await;
        timed(timeout, guard.page.goto(url)).await?;
        Ok(())
    }

    pub async fn evaluate(
        &self,
        plan: &str,
        expression: &str,
        await_promise: bool,
        timeout: Duration,
    ) -> Result<String, BrowserError> {
        let params = EvaluateParams::builder()
            .expression(expression)
            .await_promise(await_promise)
            .build()
            .map_err(|error| BrowserError::Operation(error.to_string()))?;
        let session = self.session(plan).await?;
        let guard = session.read().await;
        let result = timed(timeout, guard.page.evaluate(params)).await?;
        Ok(match result.value() {
            Some(value) => {
                serde_json::to_string_pretty(value).unwrap_or_else(|_| "null".to_string())
            }
            None => "undefined".to_string(),
        })
    }

    pub async fn screenshot(
        &self,
        plan: &str,
        selector: Option<&str>,
        timeout: Duration,
    ) -> Result<Screenshot, BrowserError> {
        let session = self.session(plan).await?;
        let guard = session.read().await;
        let png = match selector {
            Some(selector) => {
                let element = timed(timeout, guard.page.find_element(selector)).await?;
                timed(timeout, element.screenshot(CaptureScreenshotFormat::Png)).await?
            }
            None => {
                timed(
                    timeout,
                    guard.page.screenshot(ScreenshotParams::builder().build()),
                )
                .await?
            }
        };
        Ok(Screenshot { png })
    }

    pub async fn resize(
        &self,
        plan: &str,
        width: u32,
        height: u32,
        timeout: Duration,
    ) -> Result<(), BrowserError> {
        let params = SetDeviceMetricsOverrideParams::builder()
            .width(width)
            .height(height)
            .device_scale_factor(1.0)
            .mobile(false)
            .build()
            .map_err(|error| BrowserError::Operation(error.to_string()))?;
        let session = self.session(plan).await?;
        let guard = session.read().await;
        timed(timeout, guard.page.execute(params)).await?;
        Ok(())
    }

    pub async fn wait_for_selector(
        &self,
        plan: &str,
        selector: &str,
        visible: bool,
        timeout: Duration,
    ) -> Result<(), BrowserError> {
        let session = self.session(plan).await?;
        let guard = session.read().await;
        timed(timeout, Self::poll_selector(&guard.page, selector, visible)).await
    }

    // The caller sets one deadline around the entire poll, including any
    // evaluation that never returns, and (for clicks) the subsequent input.
    async fn poll_selector(page: &Page, selector: &str, visible: bool) -> Result<(), BrowserError> {
        let quoted = serde_json::to_string(selector).expect("a string always serializes");
        let script = if visible {
            format!("(() => {{ const el=document.querySelector({quoted}); if(!el) return false; const s=getComputedStyle(el); const r=el.getBoundingClientRect(); return s.display!=='none' && s.visibility!=='hidden' && s.opacity!=='0' && r.width>0 && r.height>0; }})()")
        } else {
            format!("document.querySelector({quoted}) !== null")
        };
        loop {
            let found = page
                .evaluate(script.clone())
                .await?
                .into_value::<bool>()
                .unwrap_or(false);
            if found {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub async fn click(
        &self,
        plan: &str,
        selector: &str,
        wait: bool,
        timeout: Duration,
    ) -> Result<(), BrowserError> {
        let session = self.session(plan).await?;
        let guard = session.read().await;
        let page = &guard.page;
        timed(timeout, async {
            if wait {
                Self::poll_selector(page, selector, true).await?;
            }
            // chromiumoxide dispatches mousePressed/mouseReleased through CDP. JS
            // `click()` is intentionally not used: it bypasses the trusted input
            // path frameworks and browser defaults listen to.
            //
            // The pointer is moved onto the element and left there for a beat
            // before the press -- see [`HOVER_SETTLE`]. `Element::click` would move
            // and press in one batch, which a page that decides what a click means
            // from what is hovered cannot answer in time. That is also why the
            // point is resolved here and clicked through the page: it is the only
            // way to put a wait between the two.
            let point = page
                .find_element(selector)
                .await?
                .scroll_into_view()
                .await?
                .clickable_point()
                .await?;
            page.move_mouse(point).await?;
            tokio::time::sleep(HOVER_SETTLE).await;
            page.click(point).await?;
            Ok::<_, BrowserError>(())
        })
        .await
    }

    /// Clicks a point in the viewport, for what no selector can name.
    ///
    /// The map is the case this exists for: it is one `<canvas>`, so every town
    /// and every holding on it is the same element and a selector cannot
    /// distinguish them. Coordinates are the only handle a caller has.
    ///
    /// Same settle as [`Self::click`], and for the map the same *reason* --
    /// what a click there means is decided by what the engine has drawn under
    /// the pointer.
    pub async fn click_at(
        &self,
        plan: &str,
        x: f64,
        y: f64,
        timeout: Duration,
    ) -> Result<(), BrowserError> {
        let session = self.session(plan).await?;
        let guard = session.read().await;
        let point = chromiumoxide::layout::Point { x, y };
        timed(timeout, guard.page.move_mouse(point)).await?;
        tokio::time::sleep(HOVER_SETTLE).await;
        timed(timeout, guard.page.click(point)).await?;
        Ok(())
    }

    pub async fn type_text(
        &self,
        plan: &str,
        selector: &str,
        text: &str,
        clear: bool,
        timeout: Duration,
    ) -> Result<(), BrowserError> {
        let session = self.session(plan).await?;
        let guard = session.read().await;
        let element = timed(timeout, guard.page.find_element(selector)).await?;
        timed(timeout, element.click()).await?;
        if clear {
            dispatch_key(&guard.page, "a", &["ctrl".to_string()]).await?;
            dispatch_key(&guard.page, "Backspace", &[]).await?;
        }
        for (index, part) in text.split('\n').enumerate() {
            if index > 0 {
                dispatch_key(&guard.page, "Enter", &[]).await?;
            }
            if !part.is_empty() {
                timed(timeout, element.type_str(part)).await?;
            }
        }
        Ok(())
    }

    pub async fn key_press(
        &self,
        plan: &str,
        key: &str,
        modifiers: &[String],
        method: KeyMethod,
    ) -> Result<(), BrowserError> {
        let session = self.session(plan).await?;
        let guard = session.read().await;
        match method {
            KeyMethod::Cdp => dispatch_key(&guard.page, key, modifiers).await,
            KeyMethod::Js => {
                let (key, code, _) = key_info(key)?;
                let lower: Vec<String> = modifiers.iter().map(|m| m.to_lowercase()).collect();
                let script = format!(
                    "(() => {{ const o={{key:{},code:{},ctrlKey:{},shiftKey:{},altKey:{},metaKey:{},bubbles:true,cancelable:true,composed:true}}; window.dispatchEvent(new KeyboardEvent('keydown',o)); window.dispatchEvent(new KeyboardEvent('keyup',o)); }})()",
                    serde_json::to_string(&key).unwrap(), serde_json::to_string(&code).unwrap(),
                    lower.iter().any(|m| m == "ctrl" || m == "control"), lower.iter().any(|m| m == "shift"),
                    lower.iter().any(|m| m == "alt"), lower.iter().any(|m| m == "meta" || m == "cmd" || m == "command")
                );
                guard.page.evaluate(script).await?;
                Ok(())
            }
        }
    }

    pub async fn console_logs(
        &self,
        plan: &str,
        limit: usize,
    ) -> Result<Vec<ConsoleEntry>, BrowserError> {
        let session = self.session(plan).await?;
        let guard = session.read().await;
        let logs = guard
            .console
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(logs.iter().rev().take(limit).cloned().collect())
    }

    pub async fn clear_console_logs(&self, plan: &str) -> Result<usize, BrowserError> {
        let session = self.session(plan).await?;
        let guard = session.read().await;
        let mut logs = guard
            .console
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let count = logs.len();
        logs.clear();
        Ok(count)
    }
}

async fn timed<T, E>(
    timeout: Duration,
    future: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, BrowserError>
where
    E: Into<BrowserError>,
{
    tokio::time::timeout(timeout, future)
        .await
        .map_err(|_| BrowserError::Timeout(timeout))?
        .map_err(Into::into)
}

/// Where the local browser caches keep a Chromium, relative to `$HOME`.
///
/// These are the ones a developer machine tends to already have because some
/// other tool downloaded them. Searched only after the ordinary places, so a
/// real system Chrome always wins.
const CACHED_BROWSERS: &[&str] = &[
    ".cache/ms-playwright",
    ".cache/puppeteer",
    ".local/share/ms-playwright",
];

/// The `taskset` that confines a browser to a few CPUs, and the last of them.
///
/// `None` whenever confinement was turned off or would need a tool this machine
/// does not have. That is a reason to run an *unconfined* browser rather than
/// no browser: the limit is a precaution, not a guarantee anyone relies on.
fn cpu_limit() -> Option<(PathBuf, usize)> {
    let cpus = configured_cpus()?;
    let taskset = which_taskset()?;
    // Clamped to what this process may actually use, so a server already
    // confined hands out a subset of its own CPUs rather than naming ones it
    // was denied. `taskset -c` takes an inclusive range, hence the minus one.
    let available = std::thread::available_parallelism().map_or(1, |count| count.get());
    Some((taskset, cpus.min(available).saturating_sub(1)))
}

/// The script Chrome is launched through, or `None` when it needs none.
///
/// chromiumoxide takes an *executable* and builds the argument list itself, so
/// there is nowhere to put `taskset`, or `nsenter` and its flags, except inside
/// something that looks like a browser.
///
/// The order is `taskset -> nsenter -> chrome`, and all of it is here:
///
/// - The script runs out here, so a plan with a filesystem of its own needs to
///   see Chrome and nothing else. It used to be two scripts with one of them
///   run *inside*, which a sealed plan's private `/tmp` hid.
/// - The CPU limit is set before Chrome exists, so it cannot lose a race with
///   the children Chrome forks at once, and it survives entering a namespace.
/// - `exec`, so the pid waited on is not a shell's. Killing it
///   still does not kill a Chrome in a namespace: see [`kill_holders_of`].
/// - `"$@"` quoted, because Chrome's flags contain paths with spaces in them.
fn launch_script(
    enter: &[String],
    limit: Option<(PathBuf, usize)>,
    chrome: &Path,
) -> Option<String> {
    let mut argv = Vec::new();
    if let Some((taskset, last)) = limit {
        argv.extend([
            taskset.to_string_lossy().into_owned(),
            "-c".to_string(),
            format!("0-{last}"),
        ]);
    }
    argv.extend_from_slice(enter);
    if argv.is_empty() {
        return None;
    }
    argv.push(chrome.to_string_lossy().into_owned());
    let argv: Vec<String> = argv.iter().map(|part| shell_quote(part)).collect();
    Some(format!("#!/bin/sh\nexec {} \"$@\"\n", argv.join(" ")))
}

/// Starts Chrome and connects to it. `Err` says why it could not, in Chrome's
/// own words where it had any.
///
/// Not `Browser::launch`, which stops reading as soon as Chrome exits and so
/// loses the reason whenever the exit is noticed first.
async fn start(
    config: &BrowserConfig,
    viewport: Viewport,
) -> Result<(Browser, Child, Handler), String> {
    let (mut child, address, said) = run_until_ready(config).await?;
    let config = HandlerConfig {
        viewport: Some(viewport),
        ..HandlerConfig::default()
    };
    let connected = Browser::connect_with_config(address, config);
    let problem = match tokio::time::timeout(INIT_TIMEOUT, connected).await {
        Ok(Ok((browser, handler))) => return Ok((browser, child, handler)),
        Ok(Err(error)) => format!("Chrome started but could not be reached: {error}"),
        Err(_) => "Chrome started but could not be reached in time".to_string(),
    };
    let _ = child.kill().await;
    Err(with_output(&problem, &said))
}

/// Starts Chrome and waits until it can be connected to. Returns the address it
/// gave for that, and everything it had printed by then.
async fn run_until_ready(config: &BrowserConfig) -> Result<(Child, String, Vec<u8>), String> {
    let mut child = config
        .launch()
        .map_err(|error| format!("Chrome could not be run: {error}"))?;
    let mut said = Vec::new();
    let address = tokio::time::timeout(INIT_TIMEOUT, devtools_address(&mut child, &mut said)).await;
    let problem = match address {
        Ok(Some(address)) => return Ok((child, address, said)),
        Ok(None) => "Chrome stopped before it was ready",
        Err(_) => "Chrome was not ready in time",
    };
    let _ = child.kill().await;
    Err(with_output(problem, &said))
}

fn with_output(problem: &str, said: &[u8]) -> String {
    match String::from_utf8_lossy(said).trim() {
        "" => format!("{problem}. It printed no reason."),
        said => format!("{problem}. It printed: {said}"),
    }
}

/// The address Chrome prints once it can be connected to, or `None` if its
/// output ended first. Everything it printed until then is left in `said`.
async fn devtools_address(child: &mut Child, said: &mut Vec<u8>) -> Option<String> {
    let mut output = tokio::io::BufReader::new(child.stderr.take()?.into_inner());
    loop {
        let start = said.len();
        if output.read_until(b'\n', said).await.ok()? == 0 {
            return None;
        }
        let line = String::from_utf8_lossy(&said[start..]);
        if let Some((_, address)) = line.rsplit_once("listening on ") {
            if address.starts_with("ws") {
                return Some(address.trim().to_string());
            }
        }
    }
}

fn write_launcher(profile: &Path, script: &str) -> Result<PathBuf, BrowserError> {
    use std::os::unix::fs::PermissionsExt as _;
    let path = profile.join("launch.sh");
    std::fs::write(&path, script)
        .and_then(|()| std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)))
        .map_err(|error| {
            BrowserError::ChromeUnavailable(format!(
                "The browser's launcher {} could not be written: {error}",
                path.display()
            ))
        })?;
    Ok(path)
}

/// Runs a shell script where the plan's Chrome runs, and returns what it
/// printed. `Err` says why it could not be run there.
async fn inside(plan: &str, script: &str, args: &[&Path]) -> Result<String, String> {
    let mut argv = enter_prefix(plan);
    argv.extend(["sh", "-c", script, "sh"].map(String::from));
    let mut command = tokio::process::Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(INIT_TIMEOUT, command.output())
        .await
        .map_err(|_| "it did not answer in time".to_string())?
        .map_err(|error| error.to_string())?;
    match output.status.success() {
        true => Ok(String::from_utf8_lossy(&output.stdout).into_owned()),
        false => Err(String::from_utf8_lossy(&output.stderr).trim().to_string()),
    }
}

/// Clears what an earlier launch left at `profile`, and returns the path Chrome
/// has where it will run: its own, or the one its links lead to.
///
/// Asked before launching, because a Chrome that is not there otherwise shows
/// up as an `env` or `nsenter` error that names neither the cause nor a remedy.
async fn prepare_inside(
    plan: &str,
    profile: &Path,
    chrome: &Path,
) -> Result<PathBuf, BrowserError> {
    const SCRIPT: &str = r#"rm -rf -- "$1"; shift
for chrome; do [ -x "$chrome" ] && { printf %s "$chrome"; exit 0; }; done; exit 0"#;

    if enter_prefix(plan).is_empty() {
        return Ok(chrome.to_path_buf());
    }
    let real = std::fs::canonicalize(chrome).unwrap_or_else(|_| chrome.to_path_buf());
    let found = inside(plan, SCRIPT, &[profile, chrome, &real])
        .await
        .map_err(|why| {
            BrowserError::ChromeUnavailable(format!(
                "The place this work order's browser runs in could not be entered: {why}"
            ))
        })?;
    if found.is_empty() {
        return Err(BrowserError::ChromeUnavailable(format!(
            "The browser program {} cannot be run from inside this work order's private \
             filesystem. If the work order was already open when the factory was last updated, \
             its workspace has to be opened again.",
            chrome.display()
        )));
    }
    Ok(PathBuf::from(found))
}

/// Where `taskset` is, if this machine has one.
///
/// Looked up rather than assumed at `/usr/bin/taskset`: it is `util-linux` on
/// most distributions but not all.
fn which_taskset() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|directory| directory.join("taskset"))
        .find(|candidate| candidate.is_file())
}

/// The Chrome a browser is launched from, wherever on this machine it is.
///
/// Public because a sealed plan has to be let see it: `factory-app` mounts the
/// folder it is in.
pub fn browser_program() -> Result<PathBuf, BrowserError> {
    match chrome_executable()? {
        Some(path) => Ok(path),
        None => chromiumoxide::detection::default_executable(Default::default())
            .map_err(BrowserError::ChromeUnavailable),
    }
}

/// A folder a running Chrome was loaded from.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct BrowserFolder {
    /// The folder itself, with no links in its path.
    pub source: PathBuf,
    /// Where it is looked for, which differs when there is a link on the way.
    pub at: PathBuf,
}

/// The folders the browser behind a script is loaded from, or none if `program`
/// is not a script: then its own folder is all there is to know.
///
/// Found by starting it, on a blank page with a profile of its own, and asking
/// the kernel what it loaded. A script can work out its path in any way it
/// likes, and can add a folder of libraries, so reading it would be a guess.
pub async fn browser_folders(program: &Path) -> Result<Vec<BrowserFolder>, BrowserError> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static TRIALS: AtomicU64 = AtomicU64::new(0);

    if !is_script(program) {
        return Ok(Vec::new());
    }
    let trial = TRIALS.fetch_add(1, Ordering::Relaxed);
    let owner = owner_record(std::process::id());
    let profile = TrialProfile(profile_dir(&format!("trial {trial} of {owner}")));
    let _ = std::fs::remove_dir_all(&profile.0);
    let _ = std::fs::create_dir_all(&profile.0);
    claim(&profile.0);

    let config = BrowserConfig::builder()
        .new_headless_mode()
        .no_sandbox()
        .arg("disable-gpu")
        .user_data_dir(&profile.0)
        // Chrome is killed here, and would leave its scratch folder behind.
        .env("TMPDIR", profile.0.to_string_lossy())
        .chrome_executable(program)
        .build()
        .map_err(BrowserError::ChromeUnavailable)?;
    // Held until the end, because dropping it kills Chrome.
    let _running = run_until_ready(&config)
        .await
        .map_err(BrowserError::ChromeUnavailable)?;

    let mut folders = std::collections::BTreeSet::new();
    let mut asked = Vec::new();
    for pid in holders_of(&profile.0) {
        let maps = std::fs::read(format!("/proc/{pid}/maps")).unwrap_or_default();
        folders.extend(folders_loaded(&String::from_utf8_lossy(&maps)));
        asked.extend(started_as(pid));
    }
    let mut found: Vec<BrowserFolder> = folders
        .iter()
        .map(|folder| BrowserFolder {
            source: folder.clone(),
            at: folder.clone(),
        })
        .collect();
    for program in asked {
        let Some(folder) = program.parent().and_then(without_steps_up) else {
            continue;
        };
        if let Ok(real) = std::fs::canonicalize(&folder) {
            found.extend(through_links(&folders, &folder, &real));
        }
    }
    found.sort();
    found.dedup();
    Ok(found)
}

/// The profile of a browser started only to be looked at. Both go when this is
/// dropped, so a caller that is cancelled leaves neither.
struct TrialProfile(PathBuf);

impl Drop for TrialProfile {
    fn drop(&mut self) {
        // A process that is still going could write to the folder as it is
        // deleted. They are gone within milliseconds.
        for _ in 0..50 {
            kill_holders_of(&self.0);
            if !is_held(&self.0) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn is_script(program: &Path) -> bool {
    use std::io::Read as _;
    let mut start = [0; 2];
    std::fs::File::open(program)
        .and_then(|mut file| file.read_exact(&mut start))
        .is_ok_and(|()| start == *b"#!")
}

/// The folders of the programs and libraries in one `/proc/<pid>/maps`.
fn folders_loaded(maps: &str) -> Vec<PathBuf> {
    maps.lines()
        .filter(|line| {
            let access = line.split_whitespace().nth(1);
            access.is_some_and(|access| access.contains('x'))
        })
        .filter_map(|line| Path::new(&line[line.find('/')?..]).parent())
        .map(Path::to_path_buf)
        .collect()
}

/// The path a process was started by, which its `exe` link gives only with the
/// links in it followed. `None` if that was not a full path.
///
/// Read from the process's memory, where the kernel puts it. Not from its
/// command line, which Chrome overwrites.
fn started_as(pid: u32) -> Option<PathBuf> {
    use std::os::unix::{ffi::OsStringExt as _, fs::FileExt as _};
    const WORD: usize = size_of::<usize>();
    /// `AT_EXECFN` in `<linux/auxvec.h>`.
    const STARTED_AS: usize = 31;

    let facts = std::fs::read(format!("/proc/{pid}/auxv")).ok()?;
    let word = |bytes: &[u8]| bytes.try_into().ok().map(usize::from_ne_bytes);
    let address = facts
        .chunks_exact(2 * WORD)
        .find(|fact| word(&fact[..WORD]) == Some(STARTED_AS))
        .and_then(|fact| word(&fact[WORD..]))?;
    let mut path = vec![0; 4096];
    let memory = std::fs::File::open(format!("/proc/{pid}/mem")).ok()?;
    let read = memory.read_at(&mut path, address as u64).ok()?;
    path.truncate(path[..read].iter().position(|byte| *byte == 0)?);
    let path = PathBuf::from(std::ffi::OsString::from_vec(path));
    path.is_absolute().then_some(path)
}

/// The same path with each `..` followed, as in `bin/../share`. Its other links
/// are kept. Somewhere to mount a folder must not have a `..` in it, because
/// below another root that can lead back out.
fn without_steps_up(path: &Path) -> Option<PathBuf> {
    let mut plain = PathBuf::new();
    for part in path.components() {
        if part == std::path::Component::ParentDir {
            plain = std::fs::canonicalize(&plain).ok()?;
            plain.pop();
        } else {
            plain.push(part);
        }
    }
    Some(plain)
}

/// Where a script that starts Chrome from `asked`, which leads to `real`, looks
/// for each of `folders`. Empty if there is no link in between.
///
/// A link such as `current` usually stands for a whole version, so libraries
/// beside Chrome are looked for through it too.
fn through_links(
    folders: &std::collections::BTreeSet<PathBuf>,
    asked: &Path,
    real: &Path,
) -> Vec<BrowserFolder> {
    if asked == real {
        return Vec::new();
    }
    let (mut link, mut target) = (asked, real);
    while link.file_name() == target.file_name() {
        let (Some(above_link), Some(above_target)) = (link.parent(), target.parent()) else {
            break;
        };
        (link, target) = (above_link, above_target);
    }
    let beside = folders.iter().filter_map(|folder| {
        let rest = folder.strip_prefix(target).ok()?;
        Some(BrowserFolder {
            source: folder.clone(),
            at: link.join(rest),
        })
    });
    // Chrome's own may be missing from those, if the link was to the program.
    let own = BrowserFolder {
        source: real.to_path_buf(),
        at: asked.to_path_buf(),
    };
    beside.chain([own]).collect()
}

/// Which Chrome to launch, or `None` to let chromiumoxide decide.
///
/// Three steps, most explicit first:
///
/// 1. `KINGDOM_CHROME_EXECUTABLE`, if set. The override for a machine where the
///    guessing is wrong; pointing it at something that is not a file is a
///    mistake worth reporting rather than silently falling through.
/// 2. Nothing -- chromiumoxide's own detection, which covers `$CHROME`, the
///    usual binary names on `PATH`, and the standard install locations. That is
///    the common case and needs no help from us.
/// 3. Only if that finds nothing: the caches below, because a machine with no
///    system Chrome very often still has one that Playwright or Puppeteer
///    downloaded.
///
/// Step 3 is why this function exists. Without it the browser tools are dead on
/// a machine that demonstrably *can* run a browser, and the user is told to go
/// and install something he already has.
fn chrome_executable() -> Result<Option<PathBuf>, BrowserError> {
    if let Ok(executable) = setting("FACTORY_CHROME_EXECUTABLE") {
        let path = PathBuf::from(&executable);
        if !path.is_file() {
            return Err(BrowserError::ChromeUnavailable(format!(
                "FACTORY_CHROME_EXECUTABLE points to {}, which is not a file",
                path.display()
            )));
        }
        return Ok(Some(path));
    }

    // Let chromiumoxide look first: PATH and the standard installs are where a
    // browser usually is, and its detection is already thorough there.
    if chromiumoxide::detection::default_executable(Default::default()).is_ok() {
        return Ok(None);
    }

    Ok(cached_chrome())
}

/// Single-quotes a string for `/bin/sh`.
///
/// The one escape that matters: a `'` inside is closed, escaped and reopened.
/// Paths here come from `PATH` lookups and a plan id, so this is belt and
/// braces rather than a live threat -- but a browser that fails to launch
/// because someone's home directory has an apostrophe in it is a miserable bug
/// to track down.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// Hunts for a Chromium that some other tool downloaded.
///
/// Deliberately shallow and ordered: each cache holds one directory per
/// installed version with a known layout inside. Walking the whole tree would
/// be slower and would risk turning up something that is not a browser.
///
/// Newest first, by sorting the version directories in reverse -- these caches
/// accumulate versions, and the most recent is the likeliest to work.
fn cached_chrome() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);

    for cache in CACHED_BROWSERS {
        let Ok(entries) = std::fs::read_dir(home.join(cache)) else {
            continue;
        };
        let mut versions: Vec<PathBuf> = entries.filter_map(|e| e.ok()).map(|e| e.path()).collect();
        versions.sort();
        versions.reverse();

        for version in versions {
            // Playwright's layouts, then Puppeteer's. `headless_shell` is a real
            // Chromium with no UI, which is exactly what a headless session
            // wants.
            for relative in [
                "chrome-linux/chrome",
                "chrome-linux/headless_shell",
                "chrome-linux64/chrome",
                "chrome-headless-shell-linux64/chrome-headless-shell",
                "chrome-mac/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
            ] {
                let candidate = version.join(relative);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    None
}

/// Where a plan's browser keeps its profile.
///
/// Derived from the plan id rather than handed out and remembered, on the same
/// reasoning as tmux's `socket_for`: the answer has to survive a restart of
/// this process, so that a directory left behind yesterday is recognisable
/// today. [`sweep_orphans`] depends on exactly that.
///
/// For a walled-off plan this names two directories. Chrome's is in the plan's
/// private `/tmp`; the one out here holds the claim and the launcher. Nothing is
/// shared between them, so either can be deleted and made again at any time.
pub fn profile_dir(plan: &str) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    plan.hash(&mut hasher);
    Path::new("/tmp").join(format!("{PROFILE_PREFIX}{:016x}", hasher.finish()))
}

/// The prefix every Kingdom profile directory carries.
///
/// Named because two things depend on it agreeing: [`profile_dir`] writes it
/// and [`sweep_orphans`] matches on it. A sweep that disagreed with the naming
/// would either miss every orphan or, far worse, delete something that was
/// never ours.
///
/// Not the older `kingdom-chrome-`: a server from before owners recorded their
/// process table would take one of these for abandoned if it ran in a plan.
const PROFILE_PREFIX: &str = "factory-chrome-";

/// What profiles were called by servers from before that. See [`fate_of_older`].
const OLDER_PROFILE_PREFIX: &str = "kingdom-chrome-";

/// The file inside a profile that says which server owns it.
const OWNER_FILE: &str = "kingdom-owner";

/// Records this server as the owner of a profile directory.
///
/// Best effort. A profile with no claim reads as unowned, which makes it
/// sweepable -- the safe direction: the cost of sweeping a live browser is
/// bounded by the claim being written before launch, while the cost of *never*
/// sweeping is the eleven gigabytes this was written to reclaim.
fn claim(profile: &Path) {
    let _ = std::fs::write(profile.join(OWNER_FILE), owner_record(std::process::id()));
}

/// What a claim by process `pid` of this server's process table says: the id,
/// then the table it is a number in. A server running inside a plan has a table
/// of its own, where this one's id means nothing.
fn owner_record(pid: u32) -> String {
    format!("{pid}\n{}", own_process_table().unwrap_or_default())
}

fn own_process_table() -> Option<String> {
    let link = std::fs::read_link("/proc/self/ns/pid").ok()?;
    Some(link.to_string_lossy().into_owned())
}

/// Gives up every profile this server owns, for one about to replace itself.
///
/// The server that follows has the same process id, so to its
/// [`sweep_orphans`] these browsers would still look owned and be left running.
pub fn disown_all() {
    disown_in(Path::new("/tmp"));
}

fn disown_in(root: &Path) {
    let mine = owner_record(std::process::id());
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let named = entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(PROFILE_PREFIX));
        let owner = entry.path().join(OWNER_FILE);
        if named && std::fs::read_to_string(&owner).is_ok_and(|o| o == mine) {
            // No process has the id 0, so this owner reads as dead.
            let _ = std::fs::write(&owner, owner_record(0));
        }
    }
}

/// Whether a process is alive, without disturbing it.
///
/// `/proc` rather than `kill(pid, 0)`: no unsafe, no signal, and no dependency
/// on the process being ours to signal.
fn is_alive(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).is_dir()
}

/// What the sweep may do with one profile directory.
///
/// Three outcomes rather than a boolean, because the honest answer differs in a
/// way that a boolean hid -- and hid dangerously. Discovered by running the
/// sweep against a real machine: an unclaimed profile is *not* the same thing
/// as an abandoned one. A server built before profiles were claimed writes
/// none, and its browsers are alive and in use. Collapsing those two cases
/// killed forty-six live Chrome processes belonging to a running Kingdom.
#[derive(Debug, PartialEq, Eq)]
enum Fate {
    /// Not ours, or owned by a server that is still running. Untouched.
    Keep,
    /// Ours, and its owning server is gone. Whatever still holds it is an
    /// orphan: kill it, then delete the directory.
    Abandoned,
    /// Ours, but with no claim to say whose. Delete it only if nothing is
    /// holding it, and never kill anything -- the holder may be a live browser
    /// belonging to a server from before claims existed.
    Unclaimed,
}

/// Decides what may be done with one directory.
///
/// The whole safety argument of the sweep lives here, which is why it is a
/// named function with tests rather than an `if` inside a loop:
///
/// - the name must be ours, so nothing outside Kingdom is ever a candidate;
/// - a claim naming a *live* pid means a running server is using it, so it is
///   left alone. That is what lets two Kingdoms share a machine, which a sweep
///   matching on Chrome's command line could not do;
/// - a claim naming a *dead* pid is the case this was built for: that server
///   died without closing its browsers, and they are still running;
/// - a claim from another process table cannot be checked from here, so it is
///   left to whoever ends that table: see [`sweep_namespace`];
/// - no claim at all is the ambiguous case, and it is resolved conservatively
///   by [`Fate::Unclaimed`] rather than by guessing.
fn fate_of(dir: &Path) -> Fate {
    let name = dir.file_name().and_then(|name| name.to_str()).unwrap_or("");
    if !dir.is_dir() {
        return Fate::Keep;
    }
    if name.starts_with(OLDER_PROFILE_PREFIX) {
        return fate_of_older(dir);
    }
    if !name.starts_with(PROFILE_PREFIX) {
        return Fate::Keep;
    }

    match std::fs::read_to_string(dir.join(OWNER_FILE)) {
        Ok(owner) => {
            let (pid, table) = owner.split_once('\n').unwrap_or((&owner, ""));
            if !table.is_empty() && own_process_table().is_none_or(|ours| ours != table) {
                return Fate::Keep;
            }
            match pid.trim().parse::<u32>() {
                Ok(pid) if is_alive(pid) => Fate::Keep,
                Ok(_) => Fate::Abandoned,
                // A claim we cannot read tells us nothing, so it is treated as
                // no claim rather than as permission.
                Err(_) => Fate::Unclaimed,
            }
        }
        Err(_) => Fate::Unclaimed,
    }
}

/// [`fate_of`], for a profile whose owner did not record its process table.
///
/// An owner that cannot be found may be running outside the plan this server
/// is in, so that alone proves nothing. It is abandoned if it was given up, as
/// a server does when it replaces itself with this one, or if the browser
/// using it can be seen from here: then its owner would be seen too.
fn fate_of_older(dir: &Path) -> Fate {
    let owner = std::fs::read_to_string(dir.join(OWNER_FILE)).unwrap_or_default();
    match owner.trim().parse::<u32>() {
        Ok(0) => Fate::Abandoned,
        Ok(pid) if !is_alive(pid) && is_held(dir) => Fate::Abandoned,
        _ => Fate::Keep,
    }
}

/// Kills the browsers a previous server did not live long enough to close, and
/// deletes what they left behind.
///
/// # Why this is necessary at all
///
/// chromiumoxide sets `kill_on_drop`, which only fires on a *graceful* drop. A
/// SIGKILLed server -- or a `cargo leptos watch` restart, which happens on
/// every save -- leaves the whole Chrome tree running: measured, ten processes
/// survived the death of the process that spawned them. That is how one machine
/// accumulated forty-two profile directories totalling thirteen gigabytes.
///
/// # Why it is safe
///
/// Every decision goes through [`fate_of`], which never kills anything whose
/// owning server is alive, and never kills anything whose owner is *unknown*.
/// The worst it can do to a browser it should not have touched is nothing.
///
/// Runs at startup, from the server binary. Returns how many profiles were
/// reclaimed, so the caller can say so in its banner.
pub fn sweep_orphans() -> usize {
    sweep_in(Path::new("/tmp"))
}

/// Deletes the profiles of servers that ran in a process table which has ended,
/// named as the kernel names it (`pid:[...]`). [`sweep_orphans`] leaves them,
/// because it cannot tell an ended table from one it cannot see.
pub fn sweep_namespace(table: &str) {
    sweep_namespace_in(Path::new("/tmp"), table);
}

fn sweep_namespace_in(root: &Path, table: &str) {
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let named = entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(PROFILE_PREFIX));
        let theirs = std::fs::read_to_string(entry.path().join(OWNER_FILE))
            .is_ok_and(|o| o.split_once('\n').is_some_and(|(_, t)| t == table));
        if named && theirs {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// The sweep, against a given directory.
///
/// Split from [`sweep_orphans`] so it can be tested against a directory the
/// test made, rather than against the real `/tmp` -- where the things it deletes
/// are the developer's own running browsers.
fn sweep_in(root: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };

    let mut reclaimed = 0;
    for entry in entries.filter_map(Result::ok) {
        let dir = entry.path();
        match fate_of(&dir) {
            Fate::Keep => continue,
            Fate::Abandoned => {
                kill_holders_of(&dir);
            }
            Fate::Unclaimed => {
                // Somebody is using it, and we cannot prove it is not a live
                // browser from an older build. Leave both alone.
                if is_held(&dir) {
                    continue;
                }
            }
        }
        if std::fs::remove_dir_all(&dir).is_ok() {
            reclaimed += 1;
        }
    }
    reclaimed
}

/// Every live process holding this profile as its `--user-data-dir`.
///
/// # Why this is not a simple argument comparison
///
/// It was, and it silently never matched anything. Chrome **rewrites its own
/// `argv` into one contiguous string** to set its process title, so by the time
/// a Chrome process appears in `/proc` its `cmdline` is a single field of
/// thirteen hundred bytes rather than the sixty NUL-separated arguments it was
/// launched with. Comparing whole arguments therefore found nothing, the
/// "is anything using this?" guard never fired, and the sweep deleted profiles
/// out from under running browsers.
///
/// So the search is a substring search, bounded at the end. The boundary is not
/// optional: `/tmp/factory-chrome-abc` is a prefix of
/// `/tmp/factory-chrome-abcd`, and without it a sweep of the first would
/// consider the second's browser to be holding it.
fn holders_of(profile: &Path) -> Vec<u32> {
    let Some(profile) = profile.to_str() else {
        return Vec::new();
    };
    let wanted = format!("--user-data-dir={profile}");

    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let pid = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())?;
            let cmdline = std::fs::read(entry.path().join("cmdline")).ok()?;
            mentions(&cmdline, wanted.as_bytes()).then_some(pid)
        })
        .collect()
}

/// Whether a command line names exactly this argument.
///
/// Separated out because it is the whole of the correctness of the sweep's
/// guard, and because it can be tested against the two shapes a command line
/// really takes -- NUL-separated as most programs leave it, and one flat string
/// as Chrome rewrites it.
///
/// A match must be followed by a separator or the end of the buffer, so that a
/// path is never mistaken for one that merely begins with it.
fn mentions(cmdline: &[u8], argument: &[u8]) -> bool {
    cmdline
        .windows(argument.len())
        .enumerate()
        .filter(|(_, window)| *window == argument)
        .any(|(at, _)| {
            matches!(
                cmdline.get(at + argument.len()),
                // The end of the command line, or the end of this argument.
                None | Some(0) | Some(b' ')
            )
        })
}

/// Whether anything at all is using this profile.
fn is_held(profile: &Path) -> bool {
    !holders_of(profile).is_empty()
}

/// Kills whatever is still holding a profile that is finished with.
///
/// Deleting the directory alone would leave the orphaned browser running with
/// its files pulled out from under it -- still holding memory, still burning
/// CPU, and now unable to say why.
fn kill_holders_of(profile: &Path) {
    for pid in holders_of(profile) {
        // SIGKILL rather than SIGTERM: this process has already lost the server
        // that could have shut it down politely, and a browser that ignored a
        // TERM would keep the resources this is reclaiming.
        //
        // Safe: `kill` takes a pid and a signal and touches no memory. The pid
        // came from /proc and may have exited since, which is reported as ESRCH
        // and deliberately ignored -- there is nothing to do about a process
        // that died on its own before we asked it to.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    }
}

fn key_info(key: &str) -> Result<(String, String, i64), BrowserError> {
    let named = match key {
        "Escape" => ("Escape", "Escape", 27),
        "Enter" => ("Enter", "Enter", 13),
        "Tab" => ("Tab", "Tab", 9),
        "Backspace" => ("Backspace", "Backspace", 8),
        "Delete" => ("Delete", "Delete", 46),
        "Home" => ("Home", "Home", 36),
        "End" => ("End", "End", 35),
        "PageUp" => ("PageUp", "PageUp", 33),
        "PageDown" => ("PageDown", "PageDown", 34),
        "ArrowUp" => ("ArrowUp", "ArrowUp", 38),
        "ArrowDown" => ("ArrowDown", "ArrowDown", 40),
        "ArrowLeft" => ("ArrowLeft", "ArrowLeft", 37),
        "ArrowRight" => ("ArrowRight", "ArrowRight", 39),
        key if key.starts_with('F')
            && key[1..].parse::<u8>().is_ok_and(|n| (1..=12).contains(&n)) =>
        {
            let n = key[1..].parse::<i64>().unwrap();
            return Ok((key.to_string(), key.to_string(), 111 + n));
        }
        key if key.chars().count() == 1 => {
            let character = key.chars().next().unwrap();
            if character.is_ascii_alphabetic() {
                let upper = character.to_ascii_uppercase();
                return Ok((key.to_string(), format!("Key{upper}"), upper as i64));
            }
            if character.is_ascii_digit() {
                return Ok((
                    key.to_string(),
                    format!("Digit{character}"),
                    character as i64,
                ));
            }
            return Err(BrowserError::Operation(format!("unsupported key `{key}`")));
        }
        _ => return Err(BrowserError::Operation(format!("unsupported key `{key}`"))),
    };
    Ok((named.0.to_string(), named.1.to_string(), named.2))
}

async fn dispatch_key(page: &Page, key: &str, modifiers: &[String]) -> Result<(), BrowserError> {
    let (key_name, code, virtual_key) = key_info(key)?;
    let mask = modifiers.iter().fold(0_i64, |mask, modifier| {
        match modifier.to_lowercase().as_str() {
            "alt" => mask | 1,
            "ctrl" | "control" => mask | 2,
            "meta" | "cmd" | "command" => mask | 4,
            "shift" => mask | 8,
            _ => mask,
        }
    });
    let printable = key.chars().count() == 1 && !key.chars().next().unwrap().is_control();
    for event_type in [
        DispatchKeyEventType::RawKeyDown,
        DispatchKeyEventType::KeyDown,
        DispatchKeyEventType::KeyUp,
    ] {
        if event_type == DispatchKeyEventType::KeyDown && !printable {
            continue;
        }
        let mut builder = DispatchKeyEventParams::builder()
            .r#type(event_type.clone())
            .key(key_name.clone())
            .code(code.clone())
            .windows_virtual_key_code(virtual_key)
            .native_virtual_key_code(virtual_key)
            .modifiers(mask);
        // RawKeyDown carries shortcuts; KeyDown carries printable text. Sending
        // text on RawKeyDown duplicates characters in inputs, while omitting
        // KeyDown makes a plain `a` chord observable but unable to type.
        if event_type == DispatchKeyEventType::KeyDown {
            builder = builder.text(key.to_string());
        }
        let params = builder
            .build()
            .map_err(|error| BrowserError::Operation(error.to_string()))?;
        page.execute(params).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_pending_browser_operation_expires_without_another_response() {
        let budget = Duration::from_millis(10);
        let pending = std::future::pending::<Result<(), BrowserError>>();
        let result = tokio::time::timeout(Duration::from_secs(2), timed(budget, pending))
            .await
            .expect("the browser deadline must interrupt a pending operation");
        assert!(matches!(result, Err(BrowserError::Timeout(t)) if t == budget));
    }

    /// One script does both jobs, and the plan's namespace is entered last, so
    /// nothing but Chrome has to be visible inside it.
    #[test]
    fn the_launcher_limits_the_cpus_then_enters_then_runs_chrome() {
        let enter = ["nsenter", "--mount=/proc/7/ns/mnt", "--"].map(String::from);
        let limit = Some((PathBuf::from("/usr/bin/taskset"), 3));
        let chrome = Path::new("/home/o'brien/chrome");

        assert_eq!(
            launch_script(&enter, limit.clone(), chrome).unwrap(),
            "#!/bin/sh\nexec '/usr/bin/taskset' '-c' '0-3' 'nsenter' \
             '--mount=/proc/7/ns/mnt' '--' '/home/o'\\''brien/chrome' \"$@\"\n"
        );
        // Either alone still gets a script, and neither needs none.
        assert!(launch_script(&enter, None, chrome).is_some());
        assert!(launch_script(&[], limit, chrome).is_some());
        assert_eq!(launch_script(&[], None, chrome), None);
    }

    /// A path with an apostrophe in it does not break out of its quoting.
    ///
    /// Belt and braces rather than a live threat — these come from `PATH`
    /// lookups — but a home directory with an apostrophe is a real thing and
    /// the resulting launch failure would be baffling.
    #[test]
    fn a_quoted_path_survives_an_apostrophe() {
        assert_eq!(
            shell_quote("/home/o'brien/chrome"),
            r"'/home/o'\''brien/chrome'"
        );
    }

    /// The default viewport must clear Kingdom's own responsive thresholds.
    ///
    /// This is the whole reason the number changed: at 1024 wide the cities
    /// rail folds (`RAIL_FOLDS_BELOW` is 1250) and a plan checking its work in
    /// the conversation is shown a narrowed interface it did not ask for. Pinned
    /// here so that lowering the default is a deliberate act with a test to
    /// argue with, rather than a tidy-up.
    #[test]
    fn the_default_viewport_is_wider_than_anything_kingdom_folds_at() {
        assert!(
            DEFAULT_VIEWPORT.0 >= 1250,
            "the default viewport {}px folds the cities rail",
            DEFAULT_VIEWPORT.0
        );
    }

    /// The override is read, in both spellings of the separator.
    #[test]
    fn a_viewport_can_be_asked_for() {
        assert_eq!(parse_viewport("800x600"), Some((800, 600)));
        assert_eq!(parse_viewport(" 1920 X 1080 "), Some((1920, 1080)));
    }

    /// A size that will not parse yields nothing, so the caller can fall back.
    ///
    /// Zero is refused along with the nonsense: a viewport with no area is a
    /// browser that can render nothing, which is a worse outcome than ignoring
    /// the setting.
    #[test]
    fn a_viewport_that_makes_no_sense_is_not_offered() {
        for bad in ["", "wide", "1440", "1440x", "0x900", "1440x0", "-1x-1"] {
            assert_eq!(parse_viewport(bad), None, "{bad} was accepted");
        }
    }

    /// Detection must only ever name a file that exists.
    ///
    /// The caches below are searched by guessing at known layouts, and a guess
    /// that returns a plausible-looking path to nothing would be handed to
    /// Chrome and fail at launch -- reported as "Chrome is not available" on a
    /// machine where it demonstrably is. Machine-independent: it asserts a
    /// property of whatever is found, not that anything is.
    #[test]
    fn detection_never_names_a_path_that_is_not_there() {
        if let Some(found) = cached_chrome() {
            assert!(
                found.is_file(),
                "detection offered {}, which is not a file",
                found.display()
            );
        }
    }

    /// A viewer must never be what launches a browser.
    ///
    /// The panel is opened by curiosity -- the user wondering what a plan is
    /// doing -- and if looking spawned a Chrome, then the act of looking would
    /// itself manufacture the kind of invisible resource this product exists to
    /// surface. `Ok(None)` is the honest answer for a plan that has never
    /// browsed, and the socket turns it into "no browser here".
    #[tokio::test]
    async fn watching_a_plan_that_never_browsed_launches_nothing() {
        let manager = BrowserSessionManager::new();

        let attached = manager.watch("never-browsed").await;

        assert!(
            matches!(attached, Ok(None)),
            "attaching a viewer must not create a session"
        );
    }

    /// Closing a plan that never browsed is a no-op, not a failure.
    ///
    /// `finish_plan` calls this for *every* settled plan, and most plans never
    /// open a browser at all. If closing nothing were an error -- or worse, if
    /// it launched a browser in order to close it -- then merging an ordinary
    /// plan would start a Chrome.
    #[tokio::test]
    async fn closing_a_plan_that_never_browsed_does_nothing() {
        let manager = BrowserSessionManager::new();

        manager.close("never-browsed").await;

        assert_eq!(manager.live().await, 0, "closing must not create a session");
    }

    /// The reaper must not close what it cannot see, and must not invent work.
    ///
    /// With no sessions there is nothing cold, whatever the window. Pinned
    /// because the reaper runs on a timer forever: a version of it that did
    /// something on an empty map would do that thing every minute for the life
    /// of the server.
    #[tokio::test]
    async fn reaping_an_empty_manager_closes_nothing() {
        let manager = BrowserSessionManager::new();

        let closed = manager.reap_idle(Duration::from_secs(0)).await;

        assert!(closed.is_empty(), "nothing was open, so nothing may close");
    }

    /// An idle window is read in the spellings a person would write.
    #[test]
    fn an_idle_window_can_be_asked_for() {
        assert_eq!(parse_idle("30"), Some(Duration::from_secs(30)));
        assert_eq!(parse_idle("45s"), Some(Duration::from_secs(45)));
        assert_eq!(parse_idle(" 15m "), Some(Duration::from_secs(900)));
        assert_eq!(parse_idle("2h"), Some(Duration::from_secs(7200)));
    }

    /// A window that makes no sense yields nothing, so the caller can fall back.
    ///
    /// The same stance as the viewport: the cost of misreading this setting is
    /// browsers that live forever or die instantly, and both are worse than
    /// ignoring a typo.
    #[test]
    fn an_idle_window_that_makes_no_sense_is_not_offered() {
        for bad in ["", "soon", "m", "-5", "5 minutes"] {
            assert_eq!(parse_idle(bad), None, "{bad} was accepted");
        }
    }

    /// WebGL goes away only when somebody says so, in so many words.
    ///
    /// The direction of this test is the change: WebGL is now on by default,
    /// so what must be deliberate is *refusing* it. The negative cases are the
    /// point, as they were before -- a misspelt value must leave the browser
    /// able to render rather than silently blind, which is the failure mode
    /// that made the map untestable in the first place.
    #[test]
    fn webgl_is_only_ever_switched_off_deliberately() {
        for no in ["off", "0", "false", "NO", " Off "] {
            assert!(reads_as_no(no), "{no} should have been read as no");
        }
        for yes in ["", "on", "1", "true", "yes", "offf", "no thanks"] {
            assert!(!reads_as_no(yes), "{yes} should not have been read as no");
        }
    }

    /// A CPU ceiling is read, and a mistyped one does not lift the limit.
    ///
    /// The asymmetry is the point. An explicit `0` or `off` means the user has
    /// decided to let a browser have the machine, and is obeyed. Nonsense means
    /// he did not decide anything, and falls back to the default rather than to
    /// no limit -- because this ceiling is what keeps a software-rendered page
    /// from taking seven cores, and a typo should not silently surrender it.
    #[test]
    fn a_mistyped_cpu_ceiling_falls_back_rather_than_lifting_the_limit() {
        assert_eq!(parse_cpus("3"), Some(3));
        assert_eq!(parse_cpus(" 12 "), Some(12));
        assert_eq!(parse_cpus("1"), Some(1));

        // Deliberate refusals, which are obeyed.
        for lifted in ["0", "off", "no", "false", " OFF "] {
            assert_eq!(parse_cpus(lifted), None, "{lifted} should lift the limit");
        }

        // Nonsense, which must not.
        for nonsense in ["", "-2", "half", "3.5", "3 cpus", "lots"] {
            assert_eq!(
                parse_cpus(nonsense),
                Some(DEFAULT_BROWSER_CPUS),
                "{nonsense} should have fallen back to the default"
            );
        }
    }

    /// A command line is searched in both the shapes one really takes.
    ///
    /// This is the bug that deleted profiles out from under running browsers,
    /// pinned so it cannot come back. Most programs leave `argv` as the kernel
    /// stored it, NUL-separated. **Chrome does not**: it rewrites its own argv
    /// into one contiguous string to set its process title, so its `/proc`
    /// entry is a single field. A matcher that split on NUL found nothing at
    /// all in a real Chrome, which made the sweep's "is anybody using this?"
    /// guard silently always answer no.
    ///
    /// The prefix case is the other half: paths here differ only in a hash, so
    /// one profile's name is very often a prefix of another's.
    #[test]
    fn a_command_line_is_searched_in_both_shapes_it_really_takes() {
        let wanted = b"--user-data-dir=/tmp/factory-chrome-abc";

        // As the kernel stores it for an ordinary program.
        let separated = b"/usr/bin/chromium\0--headless\0--user-data-dir=/tmp/factory-chrome-abc\0--no-sandbox\0";
        assert!(mentions(separated, wanted), "NUL-separated argv missed");

        // As Chrome rewrites it for its process title.
        let flattened =
            b"/usr/bin/chromium --headless --user-data-dir=/tmp/factory-chrome-abc --no-sandbox";
        assert!(mentions(flattened, wanted), "flattened argv missed");

        // At the very end, with nothing after it.
        let at_the_end = b"/usr/bin/chromium --user-data-dir=/tmp/factory-chrome-abc";
        assert!(mentions(at_the_end, wanted), "a trailing argument missed");

        // A different profile that merely begins with this one's name must
        // not count as using it.
        let longer = b"/usr/bin/chromium --user-data-dir=/tmp/factory-chrome-abcdef --no-sandbox";
        assert!(
            !mentions(longer, wanted),
            "a longer path was mistaken for this one"
        );

        // And an unrelated browser is not a holder either.
        let other = b"/usr/bin/chromium --user-data-dir=/tmp/factory-chrome-zzz";
        assert!(!mentions(other, wanted), "an unrelated profile matched");
    }

    #[test]
    fn only_what_was_loaded_to_run_counts_as_the_browsers() {
        let maps = "\
55d0-55d1 r--p 00000000 08:20 11   /opt/data/icudtl.dat
55d1-55d2 r-xp 00001000 08:20 12   /home/him/My Apps/v1/chrome
7f00-7f01 r-xp 00000000 08:20 13   /home/him/libs/libnss3.so
7f01-7f02 rwxp 00000000 00:00 0
7ffc-7ffd r-xp 00000000 00:00 0    [vdso]
";
        let folders = ["/home/him/My Apps/v1", "/home/him/libs"].map(PathBuf::from);
        assert_eq!(folders_loaded(maps), folders);
    }

    #[test]
    fn a_linked_version_is_looked_for_through_its_link() {
        let folders = ["/c/v1/bin", "/c/v1/lib", "/usr/lib"].map(PathBuf::from);
        let folders = std::collections::BTreeSet::from(folders);
        let through = |asked: &str, real: &str| -> Vec<(String, String)> {
            through_links(&folders, Path::new(asked), Path::new(real))
                .iter()
                .map(|f| (f.source.display().to_string(), f.at.display().to_string()))
                .collect()
        };
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());

        assert_eq!(through("/c/v1/bin", "/c/v1/bin"), []);
        let found = through("/c/current/bin", "/c/v1/bin");
        assert!(found.contains(&pair("/c/v1/bin", "/c/current/bin")));
        assert!(found.contains(&pair("/c/v1/lib", "/c/current/lib")));
        assert!(!found.iter().any(|(source, _)| source == "/usr/lib"));
    }

    /// A stand-in browser: a script that starts a real program, a copy of the
    /// shell, in another folder and through a link.
    #[tokio::test]
    async fn the_browser_behind_a_script_is_found_by_starting_it() {
        let root = std::fs::canonicalize(test_dir("behind-a-script")).unwrap();
        let write = |name: &str, text: &str| {
            use std::os::unix::fs::PermissionsExt as _;
            let path = root.join(name);
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let version = root.join("v1");
        std::fs::create_dir_all(&version).unwrap();
        std::fs::copy("/bin/sh", version.join("chrome")).unwrap();
        std::os::unix::fs::symlink("v1", root.join("current")).unwrap();
        let arguments = root.join("arguments");
        let pretend = |then: &str| format!("echo \"$@\" > '{}'\n{then}\n", arguments.display());
        write(
            "ready",
            &pretend("echo 'DevTools listening on ws://127.0.0.1:9/' >&2; read _ < /dev/zero"),
        );
        write("broken", &pretend("echo 'no such thing' >&2"));
        // By way of a `..`, as a script that looks beside itself does.
        let starts = |what: &str| {
            let root = root.display();
            format!("#!/bin/sh\nexec '{root}/v1/../current/chrome' '{root}/{what}' \"$@\"\n")
        };
        // Its folder, which has to be gone with everything that was using it.
        let profile = || {
            let said = std::fs::read_to_string(&arguments).unwrap();
            let (_, after) = said.split_once("--user-data-dir=").unwrap();
            PathBuf::from(after.split_whitespace().next().unwrap())
        };

        let found = browser_folders(&write("good.sh", &starts("ready"))).await;
        let found = found.unwrap();
        for at in ["v1", "current"] {
            let at = root.join(at);
            let source = version.clone();
            assert!(found.contains(&BrowserFolder { source, at }), "{found:?}");
        }
        let up = std::path::Component::ParentDir;
        assert!(found.iter().all(|f| f.at.components().all(|c| c != up)));
        assert!(!profile().exists() && !is_held(&profile()));

        let failed = browser_folders(&write("bad.sh", &starts("broken"))).await;
        assert!(failed.unwrap_err().to_string().contains("no such thing"));
        assert!(!profile().exists() && !is_held(&profile()));

        // A program that is not a script says where it is by itself.
        std::fs::remove_file(&arguments).unwrap();
        let none = browser_folders(&version.join("chrome")).await.unwrap();
        assert_eq!(none, []);
        assert!(!arguments.exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The sweep only ever considers directories that are ours.
    ///
    /// This is the guard that keeps [`sweep_orphans`] from deleting somebody
    /// else's data. It matters far more than finding every orphan: missing one
    /// costs disk space, and a false positive costs a stranger's files.
    #[test]
    fn nothing_outside_kingdoms_own_naming_is_ever_touched() {
        let root = test_dir("naming");
        let stranger = root.join("important-user-data");
        std::fs::create_dir_all(&stranger).expect("the test needs a directory");

        assert_eq!(
            fate_of(&stranger),
            Fate::Keep,
            "a directory not named like ours must never be swept"
        );
        assert_eq!(sweep_in(&root), 0, "the sweep must have left it alone");
        assert!(stranger.is_dir(), "the stranger's directory is gone");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A profile claimed by a living server is left alone.
    ///
    /// This is what lets two Kingdom servers share a machine: the sweep at
    /// one's startup must not touch the browsers of the other, which is
    /// running.
    #[test]
    fn a_profile_owned_by_a_living_server_survives() {
        let root = test_dir("living");
        let mine = root.join(format!("{PROFILE_PREFIX}0000000000000001"));
        std::fs::create_dir_all(&mine).expect("the test needs a directory");

        // This very test process is the living owner -- no more convincing
        // "alive" pid exists than the one running the assertion.
        claim(&mine);

        assert_eq!(fate_of(&mine), Fate::Keep);
        assert_eq!(sweep_in(&root), 0);
        assert!(mine.is_dir(), "a live server's profile was deleted");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_this_servers_own_profiles_are_given_up() {
        let root = test_dir("disown");
        let mine = root.join(format!("{PROFILE_PREFIX}000000000000000a"));
        let theirs = root.join(format!("{PROFILE_PREFIX}000000000000000b"));
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::create_dir_all(&theirs).unwrap();
        claim(&mine);
        std::fs::write(theirs.join(OWNER_FILE), "1").unwrap();

        disown_in(&root);

        assert_eq!(fate_of(&mine), Fate::Abandoned);
        assert_eq!(fate_of(&theirs), Fate::Keep);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A server inside a plan cannot see the processes outside it, so an owner
    /// it cannot find is not one that has died.
    #[test]
    fn a_profile_owned_in_another_process_table_survives() {
        let root = test_dir("elsewhere");
        let theirs = root.join(format!("{PROFILE_PREFIX}000000000000000e"));
        let mine = root.join(format!("{PROFILE_PREFIX}000000000000000f"));
        std::fs::create_dir_all(&theirs).unwrap();
        std::fs::create_dir_all(&mine).unwrap();
        // No process has the id 0, so only the table can save it.
        std::fs::write(theirs.join(OWNER_FILE), "0\npid:[1]").unwrap();
        claim(&mine);

        assert_eq!(sweep_in(&root), 0);
        assert!(theirs.is_dir());

        // Until that table ends, which takes its profiles and nobody else's.
        sweep_namespace_in(&root, "pid:[1]");
        assert!(!theirs.exists());
        assert!(mine.is_dir());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The update that brings the new names in must still end the browsers the
    /// server before it gave up, and must not take one it cannot judge.
    #[test]
    fn an_older_profile_is_reclaimed_only_when_it_was_given_up() {
        let root = test_dir("older");
        let profile = |n: u32, owner: &str| {
            let dir = root.join(format!("{OLDER_PROFILE_PREFIX}{n:016x}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(OWNER_FILE), owner).unwrap();
            dir
        };
        // Past the largest process id Linux gives out.
        const NOBODY: &str = "4194305";
        let given_up = profile(1, "0");
        let owned = profile(2, &std::process::id().to_string());
        let unseen = profile(3, NOBODY);
        let orphan = profile(4, NOBODY);
        let mut browser = std::process::Command::new("sh")
            .args(["-c", "while :; do sleep 1; done"])
            .arg(format!("--user-data-dir={}", orphan.display()))
            .spawn()
            .unwrap();

        let reclaimed = sweep_in(&root);
        // Looked at before this test ends it itself.
        let mut ended = false;
        for _ in 0..100 {
            ended = browser.try_wait().unwrap().is_some();
            if ended {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = browser.kill();
        let _ = browser.wait();

        assert_eq!(reclaimed, 2);
        assert!(!given_up.exists() && !orphan.exists());
        assert!(owned.is_dir() && unseen.is_dir());
        assert!(ended, "the abandoned browser was left running");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A profile whose owner is gone is reclaimed.
    ///
    /// The case the sweep exists for: a server killed without closing its
    /// browsers leaves them running and their profiles behind.
    #[test]
    fn a_profile_whose_owner_died_is_reclaimed() {
        let root = test_dir("dead");
        let dead = root.join(format!("{PROFILE_PREFIX}0000000000000002"));
        std::fs::create_dir_all(&dead).expect("the test needs a directory");
        // A pid that cannot be a Kingdom: pid 0 is the scheduler, and never
        // appears in /proc as a process directory.
        std::fs::write(dead.join(OWNER_FILE), "0").expect("the test needs a claim");

        assert_eq!(fate_of(&dead), Fate::Abandoned);
        assert_eq!(sweep_in(&root), 1);
        assert!(!dead.exists(), "the abandoned profile was not reclaimed");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// An unclaimed profile is deleted only when nothing is using it, and its
    /// holder is never killed.
    ///
    /// Found by running the sweep against a real machine rather than by
    /// reasoning about it. A server built before profiles carried a claim
    /// writes none, and its browsers are alive and in use -- forty-six
    /// processes, in the case that caught this. Treating "no claim" as
    /// "abandoned" would have killed every one of them.
    ///
    /// So the ambiguity is resolved by asking the operating system who is
    /// actually using the directory, and doing nothing whenever the answer is
    /// "somebody".
    #[test]
    fn an_unclaimed_profile_in_use_is_left_entirely_alone() {
        let root = test_dir("unclaimed");
        let held = root.join(format!("{PROFILE_PREFIX}0000000000000003"));
        let idle = root.join(format!("{PROFILE_PREFIX}0000000000000004"));
        for dir in [&held, &idle] {
            std::fs::create_dir_all(dir).expect("the test needs directories");
        }

        // A real process, really holding the profile, exactly as a browser
        // from an older build would: the argument is on its command line, and
        // `holders_of` finds it by reading /proc.
        //
        // The loop matters. `sh -c 'sleep 30' ARG` *execs* sleep and replaces
        // its own command line, taking the argument with it -- which the
        // assertion below caught. A shell that stays a shell keeps it.
        let mut holder = std::process::Command::new("sh")
            .arg("-c")
            .arg("while :; do sleep 1; done")
            .arg(format!("--user-data-dir={}", held.display()))
            .spawn()
            .expect("the test needs a process to stand in for a browser");

        // The stand-in is only meaningful if it is really running and really
        // holding the directory -- checked, because a holder that failed to
        // start would make the rest of this test pass for the wrong reason.
        assert_eq!(
            holders_of(&held),
            vec![holder.id()],
            "the stand-in process is not holding the profile"
        );

        assert_eq!(fate_of(&held), Fate::Unclaimed);
        assert_eq!(fate_of(&idle), Fate::Unclaimed);

        // Only the unheld one is reclaimed.
        assert_eq!(sweep_in(&root), 1);
        assert!(held.is_dir(), "a profile in use was deleted");
        assert!(!idle.exists(), "an unused profile was not reclaimed");

        // And the holder is still running: an unclaimed profile never earns
        // anything a signal.
        assert!(
            holder
                .try_wait()
                .expect("the holder must be waitable")
                .is_none(),
            "the sweep killed a process it could not prove was abandoned"
        );

        let _ = holder.kill();
        let _ = holder.wait();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A directory of this test's own, named so parallel tests cannot collide.
    fn test_dir(what: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "kingdom-sweep-{what}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("the test needs its own directory");
        root
    }
}
