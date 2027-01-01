//! Long-lived work: dev servers, watchers and REPLs, on a tmux server of the
//! plan's own.
//!
//! `bash` already answers "run this and tell me what happened". What it cannot
//! answer is "start this and let me come back to it in an hour, and let the
//! user look at it too": its handles live in this process's memory, its output
//! is a captured pipe, and nothing the user can attach to exists. tmux gives
//! all three for free -- a real terminal, real scrollback, and a surface a
//! human can attach to from his own shell.
//!
//! # Why a socket per plan
//!
//! This is the whole reason this module is worth its length. The default tmux
//! server is *shared*: a plan that runs `tmux kill-server`, or names a window
//! `dev` that already exists, or lists windows to decide what to stop, is
//! reaching straight into the user's own session and into every other plan's.
//! Two plans each starting a dev server is precisely the collision this product
//! exists to make visible, and it would be absurd to introduce a fresh one
//! here.
//!
//! So every plan gets its own tmux server, on a socket derived from its plan
//! id, and the pass-through **refuses** `-L` and `-S` in the leading server
//! flags. Refusing rather than silently dropping them: a model that asked for
//! another socket wanted something, and told plainly that the socket is fixed
//! it adapts, where a quietly ignored flag would have it believe it had
//! reached a server it never touched.
//!
//! # Why the boundary is thin here, like `bash`
//!
//! A window starts in [`Sandbox::root`] and that is the whole of the
//! containment. The pane holds an interactive shell: it can `cd /`, name an
//! absolute path, or `ssh` away entirely, and nothing here stops it. Stated
//! plainly rather than implied away -- a guarantee people believe in and that
//! does not hold is worse than a limit they can see. Closing it means an
//! OS-level sandbox, a deliberate later decision.

use super::{Refusal, Sandbox, Tool};
use crate::namespaces::net::PortWatch;
use factory_core::{ToolOutcome, WaitBudget};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::OnceLock;
use std::time::Duration;

/// How long any single tmux CLI call is given.
///
/// tmux subcommands return at once -- except the ones that are *meant* to
/// block: `attach-session` waits for a terminal that will never exist here, and
/// `wait-for` waits for a signal nobody sends. Without this a model could hang
/// the turn forever with one plausible-looking call.
const CLI_TIMEOUT: Duration = Duration::from_secs(10);

/// How far back a pane is read when reporting on it.
///
/// The tail of the scrollback, not the visible screen: a dev server that
/// printed its port and then scrolled it away is the common case, and a report
/// showing only the last 24 rows would miss exactly the line the model wants.
const CAPTURE_START: &str = "-500";

/// How many lines of the pane a report shows. What a server says about itself
/// is at the end, and the rest is a `capture-pane` away.
const REPORT_LINES: usize = 80;

/// How many characters of the pane a report shows, because one line of a
/// bundle or a JSON log can fill the whole capture.
const REPORT_CHARS: usize = 8_000;

/// How often a readiness wait looks again.
///
/// Polling rather than tmux's own `wait-for`: readiness here is *text on a
/// screen* or *an open port*, and the command being waited on does not know
/// that anyone is waiting, so it cannot signal. 100ms is below human notice and costs nothing next to a process
/// that is starting up.
const POLL: Duration = Duration::from_millis(100);

/// [`POLL`] for a port on Windows, where each look is a call to the helper.
const WINDOWS_POLL: Duration = Duration::from_millis(500);

/// The longest a readiness wait may be asked to block.
///
/// A ceiling rather than trust, because the cost of a bad value is paid by the
/// user waiting on a turn that looks hung.
const MAX_READINESS_SECONDS: u64 = 300;

/// The session every window is created under.
///
/// One session rather than one per window, so `list-windows` without arguments
/// shows the model everything it has started.
const SESSION: &str = "main";

/// The argv prefix that puts a plan's tmux server in its own namespace --
/// refusing rather than silently falling through to the host network.
///
/// Adopts the same guard `terminal.rs` uses for the user's own shell: an
/// isolated plan whose prefix comes back empty must not get a tmux server on
/// the host network with a straight face about being isolated. That silent
/// fallback is the one outcome worse than a refusal -- a dev server started in
/// such a pane would bind the user's own `:3000` and answer for a project it
/// was never given.
fn isolated_enter_prefix(shop: &Sandbox) -> Result<Vec<String>, Refusal> {
    let enter = crate::namespaces::enter_prefix(shop.plan());
    let isolated = crate::api::snapshot(shop.plan()).is_some_and(|p| p.isolation.is_isolated());
    if isolated && enter.is_empty() {
        return Err(Refusal::Refused(
            "This plan's network could not be entered, so no tmux server was \
             started here. A server on the machine's own network would be \
             the wrong answer rather than a lesser one."
                .to_string(),
        ));
    }
    Ok(enter)
}

pub struct TmuxRun;
pub struct Tmux;

#[async_trait::async_trait]
impl Tool for TmuxRun {
    fn name(&self) -> &'static str {
        "tmux_run"
    }

    fn description(&self) -> String {
        "Start a command in a named tmux window and return immediately with its \
         window id. For dev servers, watchers, REPLs -- anything that is meant \
         to keep running and be looked at later.\n\n\
         The window starts in the workspace, on a tmux server private to this \
         plan: no other plan and no session of the user's can see or kill it. \
         The pane stays inspectable after the command exits, so you can still \
         read why it died.\n\n\
         Give `readiness` to block until it is up, rather than guessing with \
         sleeps. For a server, wait for its `port`: that needs no guess at what \
         it prints. Wait for `text` for anything else. The wait ends early if \
         the command does.\n\n\
         Do not pipe a server through `tail`, which prints nothing until the \
         server ends. The answer is already short: the last 80 lines at most.\n\n\
         Come back to the window with the `tmux` tool: capture-pane to read it, \
         send-keys to type at it, kill-window to stop it."
            .to_string()
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["cmd"],
            "properties": {
                "cmd": {
                    "type": "string",
                    // Worded to match `bash`, but deliberately *without* its
                    // "you never need to `cd` there" sentence. A pane holds a
                    // live shell whose working directory persists across
                    // send-keys, so the claim bash can make truthfully would be
                    // false here after the first `cd`.
                    "description": "The command, run via `bash -lc` in your workspace root."
                },
                "name": {
                    "type": "string",
                    "description": "Window name. Defaults to a short name taken from the command. Use it to find the window again."
                },
                "port": {
                    "type": "integer",
                    "description": "Windows projects only, and not needed with `readiness.port`: the port this server will listen on. It is reserved first, so another work order's server is named instead of collided with."
                },
                "keep_open_on_exit": {
                    "type": "boolean",
                    "description": "Keep the pane readable after the command exits. Default true; set false only for windows you do not intend to inspect."
                },
                "readiness": {
                    "type": "object",
                    "description": "Block until the port opens or the text appears, whichever is first. Give at least one. Omit to return as soon as the window exists.",
                    "properties": {
                        "port": {
                            "type": "integer",
                            "description": "Port to wait for, e.g. 3000. Best for a server. One that was already listening does not count."
                        },
                        "text": {
                            "type": "string",
                            "description": "Substring of the output to wait for, e.g. `Compiled successfully`."
                        },
                        "timeout_seconds": {
                            "type": "integer",
                            "description": "How long to wait. Default 30, at most 300. Timing out is reported, not an error -- the window keeps running."
                        }
                    }
                }
            }
        })
    }

    async fn run(&self, input: Value, shop: &Sandbox) -> ToolOutcome {
        if let Err(refusal) = tmux_is_installed() {
            return refusal.into();
        }

        let Some(cmd) = input
            .get("cmd")
            .and_then(Value::as_str)
            .filter(|c| !c.trim().is_empty())
        else {
            return Refusal::BadArguments {
                tool: "tmux_run".to_string(),
                detail: "a non-empty `cmd` is required".to_string(),
            }
            .into();
        };

        let readiness = match readiness(&input) {
            Ok(r) => r,
            Err(refusal) => return refusal.into(),
        };
        let name = input
            .get("name")
            .and_then(Value::as_str)
            .map_or_else(|| name_from(cmd), sanitise_name);
        let keep_open = input
            .get("keep_open_on_exit")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        let enter = match isolated_enter_prefix(shop) {
            Ok(enter) => enter,
            Err(refusal) => return refusal.into(),
        };
        let on_windows = crate::windows::project(shop.root());
        if on_windows.is_some() {
            if let Err(e) = crate::windows::refuse_namespace(&enter) {
                return Refusal::Refused(e.to_string()).into();
            }
        }
        // Let go again by every return below until the server is there.
        let mut claims = Vec::new();
        if on_windows.is_some() {
            let waited_for = readiness.as_ref().and_then(|r| r.port).map(u64::from);
            let mut ports = vec![input.get("port").and_then(Value::as_u64), waited_for];
            ports.dedup();
            for port in ports.into_iter().flatten() {
                let claimed = match u16::try_from(port) {
                    Ok(port) => crate::factory::leases::claim_port(shop.plan(), port).await,
                    Err(_) => Err(format!("{port} is not a port.")),
                };
                match claimed {
                    Ok(claimed) => claims.push(claimed),
                    Err(why) => return Refusal::Refused(why).into(),
                }
            }
        }

        let socket = socket_for(shop);
        if let Err(reason) = ensure_server(&socket, shop.root(), shop.plan(), &enter).await {
            return Refusal::Refused(reason).into();
        }

        // `bash -lc` rather than bare exec: the model writes commands with
        // pipes and `&&` in them, and a login shell is also what puts the
        // user's toolchain managers on PATH -- a `cargo` that works in his
        // terminal and not in the pane is a bug report nobody can reproduce.
        let mut shell_command = format!("bash -lc {}", quote(cmd));
        // What this plan's children get beyond the server's own environment --
        // see [`super::child_environment`]. `-e` per variable rather than an
        // `export` prefixed onto the command, so nothing needs quoting twice
        // and the pane's own shell still sees them.
        let mut environment = super::child_environment(shop);
        let mut job = None;
        if let Some(project) = &on_windows {
            let name = format!("factory-server-{}", uuid::Uuid::new_v4());
            let env = std::mem::take(&mut environment);
            shell_command = match project.launch(&name, shop.root(), &["-lc", cmd], env) {
                Ok(argv) => argv.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" "),
                Err(e) => return Refusal::Refused(e.to_string()).into(),
            };
            job = Some(name);
        }
        let environment: Vec<String> = environment
            .into_iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect();
        let root = shop.root().to_string_lossy();
        let mut arguments = vec![
            "new-window",
            "-d",
            "-P",
            "-F",
            "#{window_id}",
            "-t",
            SESSION,
            "-n",
            &name,
            "-c",
            &root,
        ];
        for variable in &environment {
            arguments.push("-e");
            arguments.push(variable);
        }
        arguments.push(&shell_command);
        // Before the command starts, so that its own port is a new one.
        let mut ports = Ports::Plan(PortWatch::start(shop.plan()));
        let started = cli(&socket, &arguments).await;

        let started = match started {
            Ok(out) => out,
            Err(reason) => return Refusal::Refused(reason).into(),
        };
        if !started.status.success() {
            return ToolOutcome::done(format!(
                "tmux would not open a window for `{cmd}`:\n{}",
                text(&started.stderr)
            ));
        }

        let window = text(&started.stdout).trim().to_string();
        if let Some(job) = job {
            // Kept on the window, so it is known again after a restart. Without
            // it nothing could stop this server or free its port.
            let named = cli(&socket, &["set-option", "-w", "-t", &window, JOB, &job]).await;
            if !named.is_ok_and(|out| out.status.success()) {
                let _ = cli(&socket, &["kill-window", "-t", &window]).await;
                return Refusal::Refused(
                    "tmux could not record this server, so it was stopped.".into(),
                )
                .into();
            }
            for claim in claims {
                claim.serve(job.clone());
            }
            ports = Ports::Job(job);
        }

        if !keep_open {
            // Per-window, after the fact, because `new-window` has no flag for
            // it. A command that exits within the millisecond this takes will
            // still leave a dead pane behind -- harmless, and much cheaper than
            // flipping the server-wide default and racing every other window.
            let _ = cli(
                &socket,
                &["set-option", "-t", &window, "-w", "remain-on-exit", "off"],
            )
            .await;
        }

        let waited = match &readiness {
            Some(wanted) => Some(wait(&socket, &window, wanted, &ports).await),
            None => None,
        };
        let look = look(&socket, &window).await;
        ToolOutcome::done(report(&window, &name, cmd, waited.as_deref(), look))
    }

    /// Only when `readiness` was asked for: without it this returns as soon as
    /// the window is open, and a figure on the line would describe a wait that
    /// never happens.
    ///
    /// [`WaitBudget::Patience`], because the readiness wait is a wait on
    /// *watching*, not on the work. When it runs out the command is still
    /// running in its window and the model is told what was not seen -- the
    /// same shape as a `bash` handle, and not a failure to flag.
    fn waits_for(&self, input: &Value) -> Option<WaitBudget> {
        let wanted = readiness(input).ok().flatten()?;
        Some(WaitBudget::Patience {
            seconds: wanted.limit.as_secs(),
        })
    }
}

#[async_trait::async_trait]
impl Tool for Tmux {
    fn name(&self) -> &'static str {
        "tmux"
    }

    fn description(&self) -> String {
        "Run any tmux command against this plan's own tmux server.\n\n\
         Pass the subcommand and its flags as `args`, e.g.\n\
         [\"list-windows\"]\n\
         [\"capture-pane\", \"-p\", \"-t\", \"@3\", \"-S\", \"-200\"]\n\
         [\"send-keys\", \"-t\", \"@3\", \"q\", \"Enter\"]\n\
         [\"kill-window\", \"-t\", \"@3\"]\n\n\
         The server is chosen for you and is private to this plan; do not pass \
         `-L` or `-S` before the subcommand, they are refused. Nothing here \
         can see the user's tmux or another plan's.\n\n\
         Commands that wait for a terminal (`attach-session`) or for a signal \
         (`wait-for`) will simply time out -- there is no client attached."
            .to_string()
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["args"],
            "properties": {
                "args": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "The tmux command line, one argument per element. No shell quoting -- pass arguments already split."
                }
            }
        })
    }

    async fn run(&self, input: Value, shop: &Sandbox) -> ToolOutcome {
        if let Err(refusal) = tmux_is_installed() {
            return refusal.into();
        }

        let args = match args(&input) {
            Ok(args) => args,
            Err(refusal) => return refusal.into(),
        };

        let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
        match cli(&socket_for(shop), &borrowed).await {
            Err(reason) => Refusal::Refused(reason).into(),
            // A tmux that ran and complained has told the model something it
            // needs -- "can't find window @7" is how it learns the window is
            // gone. Only a call that never ran is a refusal.
            Ok(out) => ToolOutcome::done(joined(&out)),
        }
    }
}

/// Reads and vets the pass-through's arguments.
///
/// `-L`/`-S` are rejected only in the *leading* flags -- the ones tmux reads as
/// server selection, before the subcommand. Rejecting them everywhere would
/// break `capture-pane -S -200`, where `-S` is the scrollback start and has
/// nothing to do with sockets: the model would be told off for the single most
/// common call it makes.
fn args(input: &Value) -> Result<Vec<String>, Refusal> {
    let Some(items) = input.get("args").and_then(Value::as_array) else {
        return Err(Refusal::BadArguments {
            tool: "tmux".to_string(),
            detail: "`args` must be an array of strings, e.g. [\"list-windows\"]".to_string(),
        });
    };

    let mut args = Vec::with_capacity(items.len());
    for item in items {
        match item.as_str() {
            Some(s) => args.push(s.to_string()),
            None => {
                return Err(Refusal::BadArguments {
                    tool: "tmux".to_string(),
                    detail: format!("every element of `args` must be a string; {item} is not"),
                })
            }
        }
    }

    if args.is_empty() {
        return Err(Refusal::BadArguments {
            tool: "tmux".to_string(),
            detail: "`args` was empty; name a tmux subcommand, e.g. [\"list-windows\"]".to_string(),
        });
    }

    for arg in args.iter().take_while(|a| a.starts_with('-')) {
        if arg == "-L" || arg == "-S" {
            return Err(Refusal::Refused(format!(
                "{arg} would point tmux at a different server. This plan has a \
                 tmux server of its own and it is not negotiable -- it is what \
                 keeps its windows out of the user's session and out of other \
                 plans'. Drop {arg} and the rest of the command runs against \
                 the right server."
            )));
        }
    }

    Ok(args)
}

/// What a `tmux_run` waits for: whichever of the two comes first.
struct Readiness {
    text: Option<String>,
    port: Option<u16>,
    limit: Duration,
}

/// Reads the optional readiness wait.
fn readiness(input: &Value) -> Result<Option<Readiness>, Refusal> {
    let Some(readiness) = input.get("readiness").filter(|r| !r.is_null()) else {
        return Ok(None);
    };
    let refused = |detail: String| Refusal::BadArguments {
        tool: "tmux_run".to_string(),
        detail,
    };

    let port = match readiness.get("port").filter(|p| !p.is_null()) {
        None => None,
        Some(given) => match given.as_u64().and_then(|p| u16::try_from(p).ok()) {
            Some(port) if port != 0 => Some(port),
            _ => {
                return Err(refused(format!(
                    "`readiness.port` must be a port number; {given} is not"
                )))
            }
        },
    };
    let text = readiness
        .get("text")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    if text.is_none() && port.is_none() {
        return Err(refused(
            "`readiness` needs a `port` or a non-empty `text` to wait for; omit \
             `readiness` entirely to return straight away"
                .to_string(),
        ));
    }

    let seconds = readiness
        .get("timeout_seconds")
        .and_then(Value::as_u64)
        .unwrap_or(30);
    if seconds == 0 || seconds > MAX_READINESS_SECONDS {
        return Err(refused(format!(
            "`readiness.timeout_seconds` must be between 1 and \
             {MAX_READINESS_SECONDS}; {seconds} is not"
        )));
    }

    Ok(Some(Readiness {
        text,
        port,
        limit: Duration::from_secs(seconds),
    }))
}

/// Whether tmux is on this machine at all.
///
/// Answered once and remembered: the answer cannot change under a running
/// server, and a `which` per call is a fork per call. The refusal names the
/// package because the model cannot install it and the user can.
fn tmux_is_installed() -> Result<(), Refusal> {
    static FOUND: OnceLock<bool> = OnceLock::new();
    let found = *FOUND.get_or_init(|| {
        std::process::Command::new("tmux")
            .arg("-V")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok()
    });

    if found {
        Ok(())
    } else {
        Err(Refusal::Refused(
            "tmux is not installed on this machine, so there is nowhere to run \
             a window. Use the `bash` tool instead -- it can start a long \
             command and hand you a handle -- and tell the user that installing \
             tmux would give them panes they can attach to themselves."
                .to_string(),
        ))
    }
}

/// Kills the tmux server a plan was using, if it ever started one.
///
/// Called when a plan settles. Without this a dev server the model started
/// outlives the plan that owned it: still bound to port 3000, still holding a
/// target directory, and with nothing left in the records that knows what it
/// was for. That is precisely the orphaned-work collision this whole product
/// exists to prevent, so leaving it to the user to notice would be the product
/// committing its own founding mistake.
///
/// Deliberately infallible and quiet. It runs on the *success* path of merging
/// or archiving, where the work has already landed -- failing a completed merge
/// because a socket would not close would be a worse outcome than a stray tmux
/// server, which the user can kill himself and which dies with his next reboot.
pub async fn dismiss(plan: &factory_core::PlanId) {
    // The workspace is irrelevant here -- only the plan decides which socket to
    // knock on -- so a placeholder is honest rather than lazy.
    let shop =
        Sandbox::new(factory_core::Workspace::in_place(String::new())).for_plan(plan.clone());
    let socket = socket_for(&shop);
    let _ = std::fs::remove_file(note_beside(&socket));

    // Nothing was ever started, so there is nothing to kill and no reason to
    // fork a process to find that out.
    if !socket.exists() {
        return;
    }
    if tmux_is_installed().is_err() {
        return;
    }

    let _ = cli(&socket, &["kill-server"]).await;
    let _ = std::fs::remove_file(&socket);
}

/// Where a plan's windows are written down when its namespace is ended with
/// the server, for [`stop_cut_off`] to name them later.
fn note_beside(socket: &Path) -> PathBuf {
    socket.with_extension("cut-off")
}

/// Writes down the windows a plan has running, just before its namespace is
/// ended and tmux with it.
pub(crate) async fn note_running(plan: &factory_core::PlanId) {
    let socket = socket_of(plan);
    if !socket.exists() {
        return;
    }
    let running = running_windows(&socket).await;
    if !running.is_empty() {
        let _ = std::fs::write(note_beside(&socket), serde_json::json!(running).to_string());
    }
}

/// Names the windows a plan lost with its last namespace, and stops whatever
/// of it is still going.
///
/// Called only for a plan that has no namespace now. A tmux server never
/// stamped with one is on this machine's network, so it is not cut off.
pub(crate) async fn stop_cut_off(plan: &factory_core::PlanId) -> Vec<String> {
    let socket = socket_of(plan);
    let note = note_beside(&socket);
    let mut cut_off: Vec<String> = std::fs::read(&note)
        .ok()
        .and_then(|noted| serde_json::from_slice(&noted).ok())
        .unwrap_or_default();
    let _ = std::fs::remove_file(&note);
    if !socket.exists() {
        return cut_off;
    }
    let Ok(Some(network)) = stamp(&socket).await else {
        return cut_off;
    };
    cut_off.extend(running_windows(&socket).await);
    // tmux gives its id in the plan's own process table, which `stop_beside`
    // does not find in that network. Those processes go with the holder, which
    // `reclaim_previous` stops. This is for a server from before plans had one.
    let pid = cli(&socket, &["display-message", "-p", "#{pid}"]).await;
    let pid = pid.map(|out| text(&out.stdout)).unwrap_or_default();
    if let Ok(pid) = pid.trim().parse() {
        crate::namespaces::net::stop_beside(pid, Path::new(&network));
    }
    let _ = cli(&socket, &["kill-server"]).await;
    let _ = std::fs::remove_file(&socket);
    cut_off
}

async fn running_windows(socket: &Path) -> Vec<String> {
    let listed = cli(socket, &["list-panes", "-s", "-t", SESSION, "-F", RUNNING]).await;
    let listed = listed.map(|out| text(&out.stdout)).unwrap_or_default();
    listed.lines().filter_map(running_window).collect()
}

/// What [`running_window`] reads: one line for each pane.
const RUNNING: &str = "#{pane_dead}|#{b:default-shell}|#{pane_current_command}|#{window_name}|\
                       #{pane_start_command}";

/// Names a window and its command, unless it has ended or is a shell with
/// nothing running in it.
fn running_window(line: &str) -> Option<String> {
    let mut fields = line.splitn(5, '|');
    let (dead, shell, current) = (fields.next()?, fields.next()?, fields.next()?);
    let (name, started) = (fields.next()?, fields.next()?);
    if dead == "1" || (started.is_empty() && current == shell) {
        return None;
    }
    let command = if started.is_empty() {
        current.to_string()
    } else {
        given_command(started)
    };
    Some(format!("`{name}` (`{command}`)"))
}

/// The command `tmux_run` was given, out of what tmux shows it started. Any
/// other command is left as tmux shows it.
fn given_command(started: &str) -> String {
    let inner = started
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(started);
    let mut plain = String::new();
    let mut letters = inner.chars();
    while let Some(c) = letters.next() {
        plain.push(match c {
            '\\' => match letters.next() {
                Some('n') => '\n',
                Some(escaped) => escaped,
                None => c,
            },
            _ => c,
        });
    }
    plain
        .strip_prefix("bash -lc '")
        .and_then(|s| s.strip_suffix('\''))
        .map(|s| s.replace(r"'\''", "'"))
        .unwrap_or_else(|| started.to_string())
}

/// The window option naming the Windows job its command runs in.
const JOB: &str = "@factory_job";

/// The Windows jobs still running in a plan's windows. Empty for a Linux
/// project's; a window kept open after its command ended is not running.
pub fn windows_jobs(plan: &factory_core::PlanId) -> Vec<String> {
    let all = windows_windows(plan).into_iter();
    all.filter_map(|(job, running)| running.then_some(job))
        .collect()
}

/// Each window whose command was started on Windows: its job, and whether it
/// is still running.
fn windows_windows(plan: &factory_core::PlanId) -> Vec<(String, bool)> {
    let socket = socket_of(plan);
    if !socket.exists() {
        return vec![];
    }
    let format = format!("#{{pane_dead}} #{{{JOB}}}");
    let listed = std::process::Command::new("tmux")
        .arg("-S")
        .arg(&socket)
        .args(["list-windows", "-a", "-F", &format])
        .stdin(std::process::Stdio::null())
        .output();
    let listed = listed.map(|out| text(&out.stdout)).unwrap_or_default();
    listed
        .lines()
        .filter_map(|line| line.trim().split_once(' '))
        .map(|(dead, job)| (job.to_string(), dead != "1"))
        .collect()
}

/// Closes a plan's windows when any ran on Windows, and with them the servers.
/// Even one that has ended: tmux itself is standing in the worktree.
pub fn stop_on_windows(plan: &factory_core::PlanId) {
    let windows = windows_windows(plan);
    if windows.is_empty() {
        return;
    }
    crate::windows::end(windows.into_iter().map(|(job, _)| job).collect());
    let _ = std::process::Command::new("tmux")
        .arg("-S")
        .arg(socket_of(plan))
        .arg("kill-server")
        .stderr(std::process::Stdio::null())
        .status();
}

/// Where this plan's tmux server listens.
///
/// Derived from the plan id rather than handed out and remembered, so the
/// answer survives a restart of this process: a server started yesterday is
/// found again today, and the windows in it are not orphaned.
///
/// The id is not trusted to be a filename -- it is sanitised for legibility and
/// a hash of the whole id is appended so that two ids that sanitise alike still
/// get separate servers. A collision here would be exactly the leak the whole
/// module is built to prevent, so it is closed by construction rather than by
/// assuming ids are tame.
fn socket_for(shop: &Sandbox) -> PathBuf {
    socket_of(shop.plan())
}

fn socket_of(plan: &factory_core::PlanId) -> PathBuf {
    let plan = plan.as_str();
    let readable: String = plan
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(24)
        .collect();

    // Under the user's own directory: /tmp is shared, and a socket another
    // account could connect to is not isolation.
    let dir = std::env::temp_dir().join(format!("kingdom-tmux-{}", unsafe { libc::getuid() }));
    let _ = std::fs::create_dir_all(&dir);

    dir.join(format!("{readable}-{:016x}.sock", fingerprint(plan)))
}

/// FNV-1a over the plan id.
///
/// Not a cryptographic hash and does not need to be: nothing here defends
/// against a chosen collision, it only has to keep two honest ids apart. A
/// crypto hash would mean a dependency for eight lines of arithmetic.
pub(crate) fn fingerprint(s: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in s.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

/// Makes sure the plan's server and its session exist, and that they belong
/// to the namespace this plan is in *right now*.
///
/// Done before every start rather than once, because the server is a process
/// like any other: the user may have killed it, or the machine may have
/// rebooted, and a cached "it exists" would turn that into a confusing failure
/// on the next window instead of a silent recovery.
///
/// **The mismatch this exists to catch.** A namespace lives in a process, not
/// on disk (see `namespaces::net::reclaim_previous`), so a server restart gives the plan
/// a *fresh* namespace while this daemon -- named from the plan id alone, and
/// found again on disk regardless of restarts -- is still the one from before.
/// `has-session` succeeding said nothing about which namespace answered.
/// Measured directly: kill the holder a restart would kill, and the daemon
/// answers `has-session` for a full minute afterwards, its every future window
/// landing in the orphaned namespace -- no slirp, no DNS, unreachable from
/// anything in the new one. So once the daemon is confirmed alive, its own
/// network namespace is compared against the one this plan should be in, and a
/// mismatch means starting over.
async fn ensure_server(
    socket: &Path,
    root: &Path,
    plan: &factory_core::PlanId,
    enter: &[String],
) -> Result<(), String> {
    let alive = cli(socket, &["has-session", "-t", SESSION]).await?;
    if alive.status.success() {
        if daemon_belongs_here(socket, plan).await {
            return Ok(());
        }
        // Wrong generation: this daemon's panes cannot reach anywhere the
        // *current* namespace can, and nothing later in this plan will notice
        // until a dev server it starts answers nothing. Starting over is the
        // only correct move -- there is no way to move a live pane to a
        // different namespace.
        let _ = cli(socket, &["kill-server"]).await;
        let _ = std::fs::remove_file(socket);
    }

    // The *server* is what has to be inside the namespace, not each window: a
    // tmux server is a daemon, and every pane it later opens is its child and
    // inherits its network. Entering per-window would be both redundant and
    // wrong -- the first `new-session` already forked the daemon outside.
    //
    // Without the user's session bus: tmux asks the systemd there to move each
    // new pane into a scope of its own, by process id. An id from the plan's
    // process table can be anybody's out here -- measured, it moved unrelated
    // processes of the user's. The panes are given the bus back below.
    let mut enter = enter.to_vec();
    let entered = !enter.is_empty();
    if entered {
        enter.push("env".to_string());
        enter.push(format!("{SESSION_BUS}=disabled:"));
    }
    let created = enter_cli(
        &enter,
        socket,
        &[
            "new-session",
            "-d",
            "-s",
            SESSION,
            // Nobody is attached to give it a size, and tmux's own 80 columns
            // wrap most paths.
            "-x",
            "200",
            "-y",
            "50",
            "-c",
            &root.to_string_lossy(),
        ],
    )
    .await?;
    if !created.status.success() {
        return Err(format!(
            "this plan's tmux server would not start: {}",
            text(&created.stderr).trim()
        ));
    }

    if entered {
        let bus = std::env::var(SESSION_BUS);
        let restore = match &bus {
            Ok(bus) => vec!["set-environment", "-g", SESSION_BUS, bus],
            Err(_) => vec!["set-environment", "-g", "-u", SESSION_BUS],
        };
        let _ = cli(socket, &restore).await;
    }

    // Stamped with the namespace this server was started in, so a later call
    // can tell it from one a previous Kingdom left behind. Written before the
    // options below because it is the thing that makes the daemon
    // *identifiable*: a server that came up but was never stamped is treated as
    // stale and restarted, which is correct but wasteful.
    //
    // Skipped for a plan with no namespace of its own, which has nothing to be
    // stale against -- `daemon_belongs_here` returns early for those.
    if let Some(holder) = crate::namespaces::holder_ns(plan) {
        let _ = cli(
            socket,
            &[
                "set-environment",
                "-g",
                HOLDER_STAMP,
                &holder.to_string_lossy(),
            ],
        )
        .await;
    }

    // Set on the server's window defaults, once, so a command that exits
    // instantly still leaves its output readable. Without it the window
    // vanishes with the process and the model is left with nothing to explain
    // why its dev server is not there.
    let _ = cli(socket, &["set-option", "-g", "-w", "remain-on-exit", "on"]).await;
    // Deep scrollback: a build that scrolls its error off the top is a build
    // whose failure the model cannot read.
    let _ = cli(socket, &["set-option", "-g", "history-limit", "20000"]).await;
    Ok(())
}

/// Where a program finds the user's session bus.
const SESSION_BUS: &str = "DBUS_SESSION_BUS_ADDRESS";

/// The tmux environment variable carrying the holder this server was started
/// under.
///
/// Written once at creation and read back to tell a live daemon from a stale
/// one. See [`daemon_belongs_here`] for why `#{pid}` cannot do this job.
const HOLDER_STAMP: &str = "KINGDOM_HOLDER_NS";

/// Whether a live tmux daemon is in the same namespaces this plan is meant to
/// be in.
///
/// A **shared plan is never mismatched**: it has no namespace of its own to
/// compare against, so any live daemon belongs to it by definition, and this
/// returns `true` without asking tmux anything more. Only an isolated plan can
/// have a daemon that has fallen behind a server restart.
///
/// # Why the daemon is stamped rather than asked for its pid
///
/// This used to read `#{pid}` and `readlink /proc/<pid>/ns/net`, which is
/// **silently wrong**: a walled-off plan's tmux runs in a PID namespace, so `#{pid}` is a number
/// in *its* numbering, not the host's. Measured -- tmux reported `21`, and
/// `readlink /proc/21/ns/net` on the host fails or, far worse, names an
/// unrelated process that happens to be pid 21.
///
/// Every failure path here returns `true`, so the mismatch would be read as
/// "this daemon is fine" and the exact stale-daemon trap `docs/architecture.md`
/// documents would come back wearing a different hat: every window opened
/// afterwards lands in an orphaned namespace.
///
/// So the *holder* is stamped into the server's own environment when it is
/// created, and compared as a string. It crosses both namespaces because it is
/// the user's own number for the holder, recorded from out here where that
/// number means something.
async fn daemon_belongs_here(socket: &Path, plan: &factory_core::PlanId) -> bool {
    let Some(current) = crate::namespaces::holder_ns(plan) else {
        // Not isolated, or isolation not yet (re-)established for this call --
        // either way there is no namespace of the plan's own to disagree with.
        return true;
    };

    let Ok(stamped) = stamp(socket).await else {
        return true;
    };
    let Some(stamped) = stamped else {
        // No stamp at all: a daemon from before this was introduced, or one
        // whose creation did not get this far. Either way it cannot be shown
        // to belong here, and restarting it is the cheap, safe answer.
        return false;
    };

    stamped == current.to_string_lossy()
}

/// The network a tmux server was stamped with, if it was. An error when tmux
/// could not be asked.
async fn stamp(socket: &Path) -> Result<Option<String>, String> {
    let out = cli(socket, &["show-environment", "-g", HOLDER_STAMP]).await?;
    Ok(text(&out.stdout)
        .trim()
        .strip_prefix(&format!("{HOLDER_STAMP}="))
        .map(str::to_string))
}

/// One tmux invocation, always against this plan's socket.
///
/// The socket flag is prepended here, in the single place every call passes
/// through, so no caller -- and no model -- can arrange for a tmux that talks
/// to somebody else's server.
async fn cli(socket: &Path, args: &[&str]) -> Result<Output, String> {
    enter_cli(&[], socket, args).await
}

/// One tmux invocation, optionally inside a plan's network namespace.
///
/// Only the call that *starts* the server passes a prefix; every later call
/// talks to that daemon over its socket, and a UNIX socket crosses a network
/// namespace freely -- so the rest of this module needs no knowledge of any of
/// this.
async fn enter_cli(enter: &[String], socket: &Path, args: &[&str]) -> Result<Output, String> {
    let mut command = match enter.split_first() {
        Some((program, rest)) => {
            let mut command = std::process::Command::new(program);
            command.args(rest).arg("tmux");
            command
        }
        None => std::process::Command::new("tmux"),
    };
    command
        .arg("-S")
        .arg(socket)
        .args(args)
        .stdin(std::process::Stdio::null());

    // `spawn_blocking` rather than an async child: this crate's tokio has no
    // `io-util`, so a child's pipes cannot be read asynchronously -- the same
    // constraint `bash.rs` meets with reader threads. tmux calls return at
    // once, so one blocking thread each is a cheaper answer than a pipe pump.
    let run = tokio::task::spawn_blocking(move || command.output());

    match tokio::time::timeout(CLI_TIMEOUT, run).await {
        Ok(Ok(Ok(output))) => Ok(output),
        Ok(Ok(Err(e))) => Err(format!("tmux could not be run: {e}")),
        Ok(Err(e)) => Err(format!("tmux could not be run: {e}")),
        // The blocking call is left to finish on its own thread; there is
        // nothing to kill and nothing waiting on it.
        Err(_) => Err(format!(
            "tmux did not return within {}s. Commands that wait for a terminal \
             (attach-session) or a signal (wait-for) never will here -- there \
             is no client attached. Read the pane with capture-pane instead.",
            CLI_TIMEOUT.as_secs()
        )),
    }
}

/// What a window is doing, and what is in its pane.
struct Look {
    state: State,
    pane: String,
}

enum State {
    Running,
    /// Its command has ended, and how: ` with code 1`, or nothing if unknown.
    Ended(String),
    /// The window closed, and its output went with it.
    Closed,
}

/// Reads a window's state and its pane in one call, so that the two agree.
///
/// An error is tmux not answering, which says nothing about the window.
async fn look(socket: &Path, window: &str) -> Result<Look, String> {
    // The exit code is tmux's own, so the command could not have faked it.
    const STATE: &str = "#{window_id}|#{pane_dead}|#{pane_dead_status}|#{pane_dead_signal}";
    // `-J` joins the lines tmux wrapped, so a long one is matched whole.
    let out = cli(
        socket,
        &[
            "display-message",
            "-p",
            "-t",
            window,
            STATE,
            ";",
            "capture-pane",
            "-p",
            "-J",
            "-t",
            window,
            "-S",
            CAPTURE_START,
        ],
    )
    .await?;
    let said = text(&out.stdout);
    let (state, pane) = said.split_once('\n').unwrap_or((&said, ""));
    let mut fields = state.trim().split('|');
    // tmux answers with empty fields for a window that is not there.
    let state = if fields.next() != Some(window) {
        State::Closed
    } else if fields.next() != Some("1") {
        State::Running
    } else {
        let mut next = || fields.next().filter(|f| !f.is_empty());
        State::Ended(match (next(), next()) {
            (_, Some(signal)) => format!(" on signal {signal}"),
            (Some(code), None) => format!(" with code {code}"),
            (None, None) => String::new(),
        })
    };
    Ok(Look {
        state,
        pane: pane.to_string(),
    })
}

/// Where the ports a command opens are read.
enum Ports {
    /// The plan's network, or this machine's when it has none of its own.
    Plan(PortWatch),
    /// The Windows job the command runs in.
    Job(String),
}

impl Ports {
    async fn opened(&self) -> Result<Vec<u16>, String> {
        match self {
            Ports::Plan(watch) => Ok(watch.opened()),
            Ports::Job(job) => {
                let job = vec![job.clone()];
                tokio::task::spawn_blocking(move || crate::windows::listening(job))
                    .await
                    .map_err(|e| e.to_string())?
                    .map(|ports| ports.into_iter().flatten().collect())
                    .map_err(|e| e.to_string())
            }
        }
    }
}

/// Waits for the port or the text, for as long as the command runs, and says
/// what came of it.
///
/// Running out of time is deliberately not an error: the command is still
/// running, and the model's next move depends on what the pane says, which it
/// is about to be shown either way.
async fn wait(socket: &Path, window: &str, wanted: &Readiness, ports: &Ports) -> String {
    let deadline = std::time::Instant::now() + wanted.limit;
    let poll = match ports {
        Ports::Job(_) if wanted.port.is_some() => WINDOWS_POLL,
        _ => POLL,
    };
    loop {
        let seen = look(socket, window).await;
        let mut unread = None;
        let mut met = None;
        if let (Some(text), Ok(seen)) = (&wanted.text, &seen) {
            if seen.pane.contains(text.as_str()) {
                met = Some(format!("`{text}` appeared"));
            }
        }
        if let (Some(port), None) = (wanted.port, &met) {
            match ports.opened().await {
                Ok(open) if open.contains(&port) => met = Some(format!("Port {port} opened")),
                Ok(_) => {}
                Err(why) => unread = Some(why),
            }
        }

        if let Some(met) = met {
            // Looked at once more: a server that says it is starting and then
            // fails is not ready.
            tokio::time::sleep(POLL).await;
            return match look(socket, window).await.map(|l| l.state) {
                Ok(State::Running) => format!("{met}, so it is ready."),
                Err(_) => format!("{met}."),
                Ok(_) => format!("{met}, but the command has ended, so check what is still up."),
            };
        }

        let ended = seen.is_ok_and(|s| !matches!(s.state, State::Running));
        if ended || std::time::Instant::now() >= deadline {
            return missed(wanted, ports, ended, unread).await;
        }
        tokio::time::sleep(poll).await;
    }
}

/// What is said of a wait that saw neither the port nor the text.
async fn missed(wanted: &Readiness, ports: &Ports, ended: bool, unread: Option<String>) -> String {
    let text = wanted.text.as_ref().map(|t| format!("`{t}` appeared"));
    let port = wanted.port.map(|p| format!("port {p} opened"));
    let awaited: Vec<String> = text.into_iter().chain(port).collect();
    let awaited = awaited.join(" or ");
    let mut said = if ended {
        format!("It ended before {awaited}.")
    } else {
        format!(
            "{}s passed before {awaited}. It was NOT stopped -- read the pane below and decide.",
            wanted.limit.as_secs()
        )
    };
    if let Some(why) = unread {
        said.push_str(&format!(" Its ports could not be read: {why}"));
    }
    if let Ports::Plan(watch) = ports {
        if let Some(port) = wanted.port.filter(|port| watch.still_held(*port)) {
            said.push_str(&format!(
                " Port {port} is still held by something that was listening before this started."
            ));
        }
        // On this machine's own network they could be anybody's.
        let opened = watch.opened();
        if !ended && watch.own_network() && !opened.is_empty() {
            let opened: Vec<String> = opened.iter().map(u16::to_string).collect();
            said.push_str(&format!(
                " Opened meanwhile: port {}, so it may be up.",
                opened.join(", ")
            ));
        }
    }
    said
}

/// What the model is told about a window it just started.
fn report(
    window: &str,
    name: &str,
    cmd: &str,
    waited: Option<&str>,
    look: Result<Look, String>,
) -> String {
    let (state, pane) = match look {
        Ok(look) => (Some(look.state), look.pane),
        Err(why) => (None, why),
    };
    let mut out = match &state {
        Some(State::Running) => format!("{window} ({name}) is running `{cmd}`."),
        Some(State::Ended(how)) => format!(
            "{window} ({name}) ran `{cmd}` and it has already exited{how}. The pane is kept so \
             you can still read it."
        ),
        Some(State::Closed) => format!(
            "{window} ({name}) ran `{cmd}` and its window has closed, so its output is gone."
        ),
        None => format!("{window} ({name}) was started with `{cmd}`."),
    };
    if let Some(waited) = waited {
        out.push(' ');
        out.push_str(waited);
    }
    if matches!(state, Some(State::Closed)) {
        return out;
    }

    let (pane, cut) = end_of(&pane);
    let more = if cut {
        format!(
            " Only the end of its output is below, at most {REPORT_LINES} lines and {REPORT_CHARS} \
             characters; add \"-S\", \"{CAPTURE_START}\" for more."
        )
    } else {
        String::new()
    };
    out.push_str(&format!(
        "\nRead it again with tmux [\"capture-pane\", \"-p\", \"-t\", \"{window}\"], \
         stop it with tmux [\"kill-window\", \"-t\", \"{window}\"].{more}\n\n"
    ));
    if !pane.is_empty() {
        out.push_str(&pane);
    } else if matches!(state, Some(State::Running)) && held_by_tail(cmd) {
        out.push_str(
            "(the pane is empty: `tail` prints nothing until the command before it ends. To see \
             the output, start it again without `| tail`)",
        );
    } else {
        out.push_str("(the pane is empty so far)");
    }
    out
}

/// The end of a pane, with each run of blank lines made one, and whether that
/// left anything out.
fn end_of(pane: &str) -> (String, bool) {
    let mut lines: Vec<&str> = pane.trim_end().lines().map(str::trim_end).collect();
    lines.dedup_by(|a, b| a.is_empty() && b.is_empty());
    let from = lines.len().saturating_sub(REPORT_LINES);
    let mut end = lines[from..].join("\n");
    // Where the last `REPORT_CHARS` characters start, if there are more.
    let start = end.char_indices().rev().nth(REPORT_CHARS - 1);
    let start = start.map_or(0, |(at, _)| at);
    end.drain(..start);
    (end, from > 0 || start > 0)
}

/// Whether a command pipes its output into a `tail` that waits for the end.
fn held_by_tail(cmd: &str) -> bool {
    // `||` is an "or", so what follows it is not fed by what came before.
    let mut fed = cmd.split("||").flat_map(|list| list.split('|').skip(1));
    fed.any(|stage| {
        // `|&` is a pipe too.
        let stage = stage.strip_prefix('&').unwrap_or(stage);
        let mut words = stage.split_whitespace();
        let follows = |w: &str| {
            w.starts_with("--follow")
                || (w.starts_with('-') && !w.starts_with("--") && w.contains(['f', 'F']))
        };
        words.next() == Some("tail") && !words.any(follows)
    })
}

/// A window name taken from the command.
///
/// The first word, because that is what a human scanning `list-windows` for
/// "the one running the server" is looking for.
fn name_from(cmd: &str) -> String {
    let word = cmd.split_whitespace().next().unwrap_or("cmd");
    let word = word.rsplit('/').next().unwrap_or(word);
    sanitise_name(word)
}

/// Keeps a name usable as a tmux target.
///
/// `.` and `:` are tmux's own window/pane separators, so a name containing them
/// produces a window the model can create and then never address again.
fn sanitise_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(32)
        .collect();
    if cleaned.trim_matches('-').is_empty() {
        "cmd".to_string()
    } else {
        cleaned
    }
}

/// Wraps a command so tmux hands it to the shell whole.
///
/// tmux re-splits the command string it is given, so a command with spaces or
/// quotes in it would arrive at `bash -lc` in pieces. Single quotes with the
/// `'\''` escape are the one form no shell reinterprets.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// stdout and stderr as the model sees them.
///
/// Interleaved into one answer, and stderr is *not* dropped on success: tmux
/// reports "no server running" and "can't find window" there, which is the
/// information the model most needs.
fn joined(out: &Output) -> String {
    let mut body = text(&out.stdout);
    let err = text(&out.stderr);
    if !err.trim().is_empty() {
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(&err);
    }
    if body.trim().is_empty() {
        "(tmux said nothing)".to_string()
    } else {
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use factory_core::{PlanId, Workspace};

    /// Every test here needs a real tmux. Skipping rather than failing when
    /// there is none: a machine without tmux is a machine where these tools
    /// refuse politely, which is correct behaviour and not a broken build.
    fn have_tmux() -> bool {
        tmux_is_installed().is_ok()
    }

    fn shop_for(plan: &str, root: &Path) -> Sandbox {
        Sandbox::new(Workspace::in_place(root.to_str().unwrap()))
            .for_plan(PlanId::new(plan.to_string()))
    }

    fn done(outcome: ToolOutcome) -> String {
        match outcome {
            ToolOutcome::Done { output, .. } => output,
            ToolOutcome::Refused { reason } => panic!("refused: {reason}"),
        }
    }

    /// The point of the whole module. Two plans running dev servers that can
    /// see each other's windows -- and so kill them, or collide on a name --
    /// is the exact failure this product exists to prevent; introducing it in
    /// the tool that runs dev servers would be the worst possible place.
    #[tokio::test]
    async fn one_plans_window_is_invisible_to_another() {
        if !have_tmux() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mine = shop_for("plan-alpha", dir.path());
        let theirs = shop_for("plan-beta", dir.path());

        let started = done(
            TmuxRun
                .run(json!({"cmd": "sleep 30", "name": "secret"}), &mine)
                .await,
        );
        assert!(started.contains("secret"), "{started}");

        let seen_by_owner = done(Tmux.run(json!({"args": ["list-windows"]}), &mine).await);
        assert!(seen_by_owner.contains("secret"), "{seen_by_owner}");

        let seen_by_other = done(Tmux.run(json!({"args": ["list-windows"]}), &theirs).await);
        assert!(
            !seen_by_other.contains("secret"),
            "another plan must not see this window: {seen_by_other}"
        );

        let _ = cli(&socket_for(&mine), &["kill-server"]).await;
        let _ = cli(&socket_for(&theirs), &["kill-server"]).await;
    }

    /// A window in a walled-off plan starts in the workspace, in the plan's own
    /// process table, and with the session bus its tmux was started without.
    #[tokio::test]
    #[ignore = "creates a real namespace; needs tmux, slirp4netns and user namespaces"]
    async fn a_window_in_a_namespace_is_in_its_process_table() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let shop = shop_for("plan-tmux-live", &root);
        let request = crate::namespaces::Request {
            workspace: root.clone(),
            ..crate::namespaces::Request::network_only()
        };
        crate::namespaces::ensure(shop.plan(), &request)
            .await
            .expect("a namespace must come up");

        let cmd = format!(
            "echo \"$(cat /proc/1/comm)|$PWD|${{{SESSION_BUS}-unset}}\" > seen; echo finished"
        );
        let outcome = TmuxRun
            .run(
                json!({"cmd": cmd, "readiness": {"text": "finished", "timeout_seconds": 20}}),
                &shop,
            )
            .await;
        let seen = std::fs::read_to_string(root.join("seen"));
        crate::namespaces::shutdown(shop.plan());
        let _ = std::fs::remove_file(socket_for(&shop));

        done(outcome);
        let bus = std::env::var(SESSION_BUS).unwrap_or_else(|_| "unset".to_string());
        assert_eq!(
            seen.unwrap().trim(),
            format!("plan-init|{}|{bus}", root.display())
        );
    }

    /// The lines are as tmux 3.6 writes them.
    #[test]
    fn a_running_window_is_named_with_the_command_it_was_given() {
        for (line, named) in [
            (
                r#"0|bash|cargo|factory|"bash -lc 'cargo leptos serve'""#,
                Some("`factory` (`cargo leptos serve`)"),
            ),
            (
                r#"0|bash|python3|web|"bash -lc 'serve \"\$X\" | sed '\\''s/a|b/c/'\\'''""#,
                Some(r#"`web` (`serve "$X" | sed 's/a|b/c/'`)"#),
            ),
            ("0|bash|top|bash|", Some("`bash` (`top`)")),
            // An idle shell, and a command that has ended.
            ("0|bash|bash|bash|", None),
            (r#"1|bash|bash|dead|"bash -lc true""#, None),
        ] {
            assert_eq!(running_window(line).as_deref(), named, "{line}");
        }
    }

    /// The isolation is only as good as the pass-through's refusal to be
    /// steered elsewhere. A `-L` that were merely ignored would leave the model
    /// believing it had reached another server.
    #[tokio::test]
    async fn a_server_flag_in_the_pass_through_is_refused() {
        let shop = shop_for("plan-alpha", Path::new("/tmp"));
        for escape in [
            json!({"args": ["-L", "default", "list-sessions"]}),
            json!({"args": ["-S", "/tmp/other.sock", "kill-server"]}),
        ] {
            assert!(
                matches!(
                    Tmux.run(escape.clone(), &shop).await,
                    ToolOutcome::Refused { .. }
                ),
                "{escape} must not be allowed to choose a server"
            );
        }
    }

    /// The other half: `-S` after the subcommand is scrollback depth, not a
    /// socket. Refusing it would break the single most common call the model
    /// makes against a window it started.
    #[test]
    fn scrollback_depth_is_not_a_server_flag() {
        assert!(args(&json!({"args": ["capture-pane", "-p", "-t", "@1", "-S", "-200"]})).is_ok());
    }

    /// Readiness is the reason this tool is not just `bash` with a pane: the
    /// model needs to know a server is *up*, not merely started, and the
    /// alternative it reaches for otherwise is a sleep long enough to be wrong
    /// in both directions.
    #[tokio::test]
    async fn a_wait_for_text_returns_when_the_text_appears() {
        if !have_tmux() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let shop = shop_for("plan-ready", dir.path());

        let output = done(
            TmuxRun
                .run(
                    json!({
                        "cmd": "echo listening on 3000; sleep 30",
                        "name": "server",
                        "readiness": {"text": "listening on", "timeout_seconds": 10}
                    }),
                    &shop,
                )
                .await,
        );

        assert!(output.contains("it is ready"), "{output}");
        let _ = cli(&socket_for(&shop), &["kill-server"]).await;
    }

    /// Runs `input` in a plan of its own, and ends its tmux server after.
    async fn ran(plan: &str, input: Value) -> String {
        let dir = tempfile::tempdir().unwrap();
        let shop = shop_for(plan, dir.path());
        let said = done(TmuxRun.run(input, &shop).await);
        let _ = cli(&socket_for(&shop), &["kill-server"]).await;
        said
    }

    /// The port is seen though `tail` holds the output back, and the report
    /// says why the pane is empty.
    #[tokio::test]
    async fn a_wait_for_a_port_returns_when_it_opens() {
        if !have_tmux() {
            return;
        }
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = free.local_addr().unwrap();
        drop(free);
        // Opened from here, so that the test needs no server program.
        let server = tokio::task::spawn_blocking(move || {
            std::thread::sleep(Duration::from_secs(1));
            crate::namespaces::net::tests::bind_again(at)
        });

        let said = ran(
            "plan-port",
            json!({
                "cmd": "(echo up; sleep 60) | tail -20",
                "readiness": {"port": at.port(), "timeout_seconds": 30}
            }),
        )
        .await;
        drop(server.await.unwrap());

        let ready = format!("Port {} opened, so it is ready", at.port());
        assert!(said.contains(&ready), "{said}");
        assert!(said.contains("without `| tail`"), "{said}");
    }

    #[tokio::test]
    async fn a_server_that_was_there_before_is_not_the_one_waited_for() {
        if !have_tmux() {
            return;
        }
        let old = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = old.local_addr().unwrap().port();
        let said = ran(
            "plan-old-port",
            json!({"cmd": "sleep 30", "readiness": {"port": port, "timeout_seconds": 1}}),
        )
        .await;
        assert!(said.contains("was NOT stopped"), "{said}");
        assert!(said.contains("still held by something"), "{said}");
    }

    #[tokio::test]
    async fn a_wait_ends_with_the_command() {
        if !have_tmux() {
            return;
        }
        let wait = json!({"text": "listening", "timeout_seconds": 120});
        let started = std::time::Instant::now();
        let died = ran(
            "plan-died",
            json!({"cmd": "echo no such file; exit 3", "readiness": wait}),
        )
        .await;
        assert!(died.contains("exited with code 3"), "{died}");
        assert!(died.contains("ended before `listening` appeared"), "{died}");
        assert!(died.contains("no such file"), "{died}");

        let closed = ran(
            "plan-closed",
            json!({"cmd": "sleep 1", "keep_open_on_exit": false, "readiness": wait}),
        )
        .await;
        assert!(closed.contains("its window has closed"), "{closed}");
        assert!(started.elapsed() < Duration::from_secs(60));
    }

    #[tokio::test]
    async fn a_command_that_has_ended_is_not_called_ready() {
        if !have_tmux() {
            return;
        }
        let said = ran(
            "plan-not-ready",
            json!({"cmd": "echo starting; exit 1", "readiness": {"text": "starting"}}),
        )
        .await;
        assert!(said.contains("`starting` appeared, but"), "{said}");
        assert!(!said.contains("it is ready"), "{said}");
    }

    /// A line longer than the window is matched whole.
    #[tokio::test]
    async fn a_report_shows_the_end_of_a_long_pane() {
        if !have_tmux() {
            return;
        }
        let long = "x".repeat(300);
        let said = ran(
            "plan-long",
            json!({
                "cmd": format!("seq 1000 1300; echo {long}; sleep 30"),
                "readiness": {"text": long, "timeout_seconds": 30}
            }),
        )
        .await;
        assert!(said.contains("it is ready"), "{said}");
        assert!(said.contains("Only the end of its output"), "{said}");
        assert!(
            said.contains("\n1300\n") && !said.contains("\n1200\n"),
            "{said}"
        );
    }

    /// One line can fill the whole capture. The text is still found before the
    /// part that is shown.
    #[tokio::test]
    async fn a_report_of_a_very_long_line_is_cut() {
        if !have_tmux() {
            return;
        }
        let said = ran(
            "plan-long-line",
            json!({
                "cmd": "x=$(head -c 50000 /dev/zero | tr '\\0' x); printf 'early\\n%s\\nlate\\n' $x; sleep 30",
                "readiness": {"text": "early", "timeout_seconds": 30}
            }),
        )
        .await;
        assert!(said.contains("`early` appeared, so it is ready"), "{said}");
        assert!(said.contains("Only the end of its output"), "{said}");
        assert!(said.ends_with("x\nlate"), "{said}");
        assert!(said.len() < REPORT_CHARS + 1_000, "{}", said.len());
    }

    #[test]
    fn a_report_is_cut_by_lines_and_by_characters() {
        assert_eq!(end_of("a\n\n\n\nb  \n\n"), ("a\n\nb".to_string(), false));
        let fits = "é".repeat(REPORT_CHARS);
        assert_eq!(end_of(&fits), (fits.clone(), false));
        assert_eq!(end_of(&format!("a{fits}")), (fits, true));
        // Few enough lines, but long ones.
        let (end, cut) = end_of(&vec!["y".repeat(1_000); REPORT_LINES].join("\n"));
        assert_eq!((end.chars().count(), cut), (REPORT_CHARS, true));
    }

    #[test]
    fn a_wait_needs_a_port_or_a_text() {
        let read = |wait: Value| readiness(&json!({ "readiness": wait }));
        for bad in [
            json!({}),
            json!({"text": ""}),
            json!({"port": 0}),
            json!({"port": 70000}),
            json!({"port": "3000"}),
            json!({"port": 3000, "timeout_seconds": 301}),
        ] {
            assert!(read(bad.clone()).is_err(), "{bad}");
        }
        assert!(read(Value::Null).unwrap().is_none());
        let both = read(json!({"text": "up", "port": 3000})).unwrap().unwrap();
        assert_eq!((both.text.as_deref(), both.port), (Some("up"), Some(3000)));
    }

    #[test]
    fn only_a_tail_that_waits_for_the_end_holds_output_back() {
        for cmd in [
            "serve 2>&1 | tail -20",
            "serve | grep -v x | tail -n 5",
            "serve |& tail -5",
            "build || serve | tail -5",
        ] {
            assert!(held_by_tail(cmd), "{cmd}");
        }
        for cmd in [
            "serve",
            "serve | tee log",
            "cat log | tail -f",
            "tail -5 log",
            "sleep 20 || tail app.log",
            "serve | tee log || tail log",
        ] {
            assert!(!held_by_tail(cmd), "{cmd}");
        }
    }

    /// In a network of its own, a wait finds the plan's server there, and one
    /// for the wrong words names the port that opened instead.
    #[tokio::test]
    #[ignore = "creates a real namespace; needs tmux, slirp4netns, python3 and user namespaces"]
    async fn a_port_is_waited_for_in_the_plans_own_network() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let shop = shop_for("plan-tmux-port-live", &root);
        let request = crate::namespaces::Request {
            workspace: root.clone(),
            ..crate::namespaces::Request::network_only()
        };
        crate::namespaces::ensure(shop.plan(), &request)
            .await
            .expect("a namespace must come up");
        // Taken out here, which must make no difference in there.
        let _outside = std::net::TcpListener::bind("127.0.0.1:38611");

        let serve = |port: u16, wait: Value| {
            let cmd = format!("python3 -m http.server {port} --bind 127.0.0.1");
            TmuxRun.run(json!({"cmd": cmd, "readiness": wait}), &shop)
        };
        let found = serve(38611, json!({"port": 38611, "timeout_seconds": 30})).await;
        let guessed = serve(38612, json!({"text": "listening", "timeout_seconds": 5})).await;
        crate::namespaces::shutdown(shop.plan());
        let _ = std::fs::remove_file(socket_for(&shop));

        let found = done(found);
        assert!(
            found.contains("Port 38611 opened, so it is ready"),
            "{found}"
        );
        let guessed = done(guessed);
        assert!(
            guessed.contains("Opened meanwhile: port 38612,"),
            "{guessed}"
        );
    }

    /// A window starts where the plan works. Anywhere else and the model's
    /// first `cargo build` runs against somebody else's checkout.
    #[tokio::test]
    async fn a_window_starts_in_the_workspace() {
        if !have_tmux() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let marker = "kingdom-was-here";
        let shop = shop_for("plan-cwd", dir.path());

        done(
            TmuxRun
                .run(
                    json!({
                        "cmd": format!("touch {marker}; sleep 30"),
                        "readiness": {"text": "$", "timeout_seconds": 1}
                    }),
                    &shop,
                )
                .await,
        );

        let landed = tokio::time::timeout(Duration::from_secs(5), async {
            while !dir.path().join(marker).exists() {
                tokio::time::sleep(POLL).await;
            }
        })
        .await;
        assert!(landed.is_ok(), "the window did not start in the workspace");
        let _ = cli(&socket_for(&shop), &["kill-server"]).await;
    }
}

#[cfg(test)]
mod environment_tests {
    use super::*;
    use factory_core::Workspace;
    use serde_json::json;

    /// A rehearsal server started in a pane must inherit the mock, and keep its
    /// records inside the workspace.
    ///
    /// Against a real tmux, because the mechanism *is* the `-e` flag: a unit
    /// test over `child_environment` alone would still pass if these arguments
    /// were assembled wrongly, and assembling them wrongly is the whole risk.
    /// Verified to fail when the environment is dropped from the call.
    #[tokio::test]
    async fn a_pane_in_a_factory_checkout_is_pointed_at_the_mock() {
        let dir = tempfile::tempdir().expect("a temporary workspace");
        let marker = dir.path().join("crates").join("factory-app");
        std::fs::create_dir_all(&marker).expect("the marker's directory");
        std::fs::write(marker.join("Cargo.toml"), "[package]\n").expect("the marker");

        let shop = Sandbox::new(Workspace::in_place(dir.path().display().to_string()))
            .for_plan(factory_core::PlanId::new("plan-env".to_string()));

        let outcome = TmuxRun
            .run(
                json!({
                    "cmd": "echo model=$KINGDOM_MODEL home=$KINGDOM_HOME",
                    "name": "env-check",
                    "readiness": {"text": "model=", "timeout_seconds": 10}
                }),
                &shop,
            )
            .await;

        let said = format!("{outcome:?}");
        assert!(said.contains("model=mock"), "{said}");
        assert!(
            said.contains(&format!("home={}", dir.path().display())),
            "the pane kept its records outside the workspace: {said}"
        );

        let _ = cli(&socket_for(&shop), &["kill-server"]).await;
    }
}
