//! A server an agent started with `tmux_run` must still be reachable from its
//! work order after the factory restarts into an update. If the network it is in
//! is lost instead, it is stopped and the agent is told.
//!
//! This runs the real server through a real update of itself. Only the build is
//! pretended: a stand-in `cargo` hands back the program under test. It creates
//! real network namespaces, so it is `#[ignore]`d:
//!
//! ```text
//! cargo test -p factory-app --no-default-features --features ssr \
//!     --test servers_survive_an_update -- --ignored
//! ```
#![cfg(all(target_os = "linux", feature = "ssr"))]

use factory_app::api::{BeginPlan, DraftPlan, FinishPlan, OpenKingdom, Say};
use leptos::server_fn::ServerFn;
use serde_json::{json, Value};
use std::os::unix::{fs::PermissionsExt, process::CommandExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

const PATIENCE: Duration = Duration::from_secs(60);

/// What the stand-in `cargo` waits for before it finishes the build.
const BUILD_NOW: &str = "build-now";

/// A folder holding everything the server under test touches. Its sockets are
/// named after its plans, whose numbers a factory already running here uses too.
struct Scratch(
    tempfile::TempDir,
    #[allow(dead_code)] MutexGuard<'static, ()>,
);

/// Held by each test in turn. Every server here opens the same first plan, so
/// each would be given the same block of ports on this machine.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

impl Scratch {
    fn new() -> Self {
        let alone = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let scratch = Self(tempfile::tempdir().unwrap(), alone);
        for dir in ["profile", "tmp", "run", "bin", "site", "dev/shop"] {
            std::fs::create_dir_all(scratch.at(dir)).unwrap();
        }
        std::fs::write(scratch.at("dev/shop/package.json"), "{}").unwrap();

        let cargo = scratch.at("bin/cargo");
        std::fs::write(
            &cargo,
            format!(
                "#!/bin/sh\nset -e\n\
                 while [ ! -e '{go}' ]; do sleep 0.1; done\n\
                 mkdir -p \"$LEPTOS_SITE_ROOT/pkg\"\n\
                 echo > \"$LEPTOS_SITE_ROOT/pkg/factory.js\"\n\
                 for p in debug release; do\n\
                 mkdir -p \"$CARGO_TARGET_DIR/$p\"\n\
                 ln -sf '{exe}' \"$CARGO_TARGET_DIR/$p/factory-app\"\n\
                 done\n",
                go = scratch.at(BUILD_NOW).display(),
                exe = env!("CARGO_BIN_EXE_factory-app"),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
        scratch
    }

    fn at(&self, path: &str) -> PathBuf {
        self.0.path().join(path)
    }

    /// A checkout the server takes for its own source: the commit it runs, and
    /// the newer one it is to update to.
    fn source(&self) -> [String; 2] {
        let source = self.at("source");
        std::fs::create_dir_all(source.join("crates/factory-app")).unwrap();
        std::fs::write(source.join("crates/factory-app/Cargo.toml"), "").unwrap();
        git(&source, &["init", "--quiet"]);
        git(&source, &["add", "."]);
        ["running", "newer"].map(|message| {
            git(
                &source,
                &["commit", "--quiet", "--allow-empty", "-m", message],
            );
            git(&source, &["rev-parse", "HEAD"])
        })
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

struct Server<'a> {
    scratch: &'a Scratch,
    child: Child,
    port: u16,
}

impl Drop for Server<'_> {
    fn drop(&mut self) {
        // The agent's own tmux server is in no process group of ours.
        let sockets = std::fs::read_dir(self.scratch.at("tmp"))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("kingdom-tmux-"))
            .flat_map(|e| std::fs::read_dir(e.path()).into_iter().flatten().flatten());
        for socket in sockets {
            let _ = Command::new("tmux")
                .arg("-S")
                .arg(socket.path())
                .arg("kill-server")
                .stderr(Stdio::null())
                .status();
        }
        let group = self.child.id() as i32;
        // SAFETY: the server leads this group, and its id cannot be reused
        // before the `wait` below.
        unsafe { libc::killpg(group, libc::SIGTERM) };
        std::thread::sleep(Duration::from_secs(1));
        unsafe { libc::killpg(group, libc::SIGKILL) };
        let _ = self.child.wait();
    }
}

impl<'a> Server<'a> {
    /// Starts the server as `cargo leptos serve` does, leading a process group
    /// of its own, with a checkout that has moved on from `commit`.
    async fn start(scratch: &'a Scratch, commit: &str) -> Self {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .unwrap()
            .port();
        let mut command = Command::new(env!("CARGO_BIN_EXE_factory-app"));
        for (name, _) in std::env::vars_os() {
            let shown = name.to_string_lossy();
            if ["FACTORY_", "KINGDOM_", "LEPTOS_"]
                .iter()
                .any(|p| shown.starts_with(p))
            {
                command.env_remove(&name);
            }
        }
        let path = std::env::var("PATH").unwrap();
        let log = std::fs::File::create(scratch.at("log")).unwrap();
        command
            .args(["--updated-to", commit, "--site-root"])
            .arg(scratch.at("site"))
            .env("PATH", format!("{}:{path}", scratch.at("bin").display()))
            .env("FACTORY_HOME", scratch.at("profile"))
            .env("TMPDIR", scratch.at("tmp"))
            .env("XDG_RUNTIME_DIR", scratch.at("run"))
            .env("FACTORY_MODEL", "mock")
            // No credential, so no model catalogue is fetched.
            .env("FACTORY_API_KEY_HELPER", "false")
            .env("LEPTOS_OUTPUT_NAME", "factory")
            .env("LEPTOS_SITE_ADDR", format!("127.0.0.1:{port}"))
            .current_dir(scratch.at("source"))
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log);
        let mut server = Self {
            scratch,
            child: command.spawn().expect("start the server"),
            port,
        };
        server.until_running(commit).await;
        server
    }

    /// Has the agent start a web server on `port` in the window `web`.
    async fn serve(&self, plan: &str, port: &str) -> String {
        let cmd = format!("python3 -u -m http.server {port} --bind 127.0.0.1");
        let ready = json!({"text": "Serving HTTP"});
        let input = json!({"name": "web", "cmd": cmd, "readiness": ready});
        self.call(plan, "tmux_run", input).await
    }

    /// Opens a plan whose agent has done nothing but `echo` its block of ports.
    async fn open_plan(&self, isolation: &str) -> (String, u16) {
        let dev = self.scratch.at("dev");
        let opened = self
            .post::<OpenKingdom>(&[("path", dev.to_str().unwrap())])
            .await;
        let project = opened["cities"][0]["id"].as_str().expect("the project");
        let echo = named_call("bash", json!({"cmd": "echo base=$FACTORY_HOST_PORT_BASE."}));
        let plan = self
            .post::<BeginPlan>(&[
                ("prompt", &echo),
                ("city", project),
                ("workspace", "InPlace"),
                ("isolation", isolation),
            ])
            .await;
        let plan = plan["id"].as_str().expect("the plan").to_string();
        let said = self.turn(&plan).await;
        let base = said
            .split_once("base=")
            .and_then(|(_, b)| b.split_once('.'));
        (plan, base.unwrap().0.parse().expect("a block of ports"))
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.scratch.at("log")).unwrap_or_default()
    }

    /// Waits until this same process is running `commit` and listening.
    async fn until_running(&mut self, commit: &str) {
        let since = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("the server stopped: {status}\n{}", self.log());
            }
            let args = std::fs::read(format!("/proc/{}/cmdline", self.child.id()));
            let running = args.is_ok_and(|a| a.split(|b| *b == 0).any(|a| a == commit.as_bytes()));
            if running && std::net::TcpStream::connect(("127.0.0.1", self.port)).is_ok() {
                return;
            }
            assert!(
                since.elapsed() < PATIENCE,
                "the server never ran {commit}\n{}",
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn post<F: ServerFn>(&self, form: &[(&str, &str)]) -> Value {
        let sent = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{}{}", self.port, F::PATH))
            .header("accept", "application/json")
            .form(form)
            .send()
            .await
            .unwrap();
        let status = sent.status();
        let said = sent.text().await.unwrap();
        assert!(status.is_success(), "{} said {status}: {said}", F::PATH);
        serde_json::from_str(&said).unwrap()
    }

    /// Has the agent of `plan` take its turn, and gives what its one tool call
    /// came back with.
    async fn turn(&self, plan: &str) -> String {
        let before = self.calls(plan).len();
        self.post::<DraftPlan>(&[("plan", plan)]).await;
        let since = Instant::now();
        loop {
            let calls = self.calls(plan);
            if calls.len() > before && self.record(plan)["working_on"].is_null() {
                let outcome = &calls.last().unwrap()["outcome"];
                return outcome["Done"]["output"]
                    .as_str()
                    .unwrap_or_else(|| panic!("the call was refused: {outcome}"))
                    .to_string();
            }
            assert!(
                since.elapsed() < PATIENCE,
                "the turn never ended: {}\n{}",
                self.record(plan),
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn call(&self, plan: &str, tool: &str, input: Value) -> String {
        self.post::<Say>(&[("plan", plan), ("prompt", &named_call(tool, input))])
            .await;
        self.turn(plan).await
    }

    /// What the factory has on disk for `plan`.
    fn record(&self, plan: &str) -> Value {
        std::fs::read_dir(self.scratch.at("profile/kingdoms"))
            .into_iter()
            .flatten()
            .flatten()
            .find_map(|e| std::fs::read(e.path().join(format!("plans/{plan}.json"))).ok())
            .and_then(|record| serde_json::from_slice(&record).ok())
            .unwrap_or_default()
    }

    fn calls(&self, plan: &str) -> Vec<Value> {
        let record = self.record(plan);
        let entries = record["transcript"].as_array().cloned().unwrap_or_default();
        entries
            .into_iter()
            .filter_map(|e| e.get("Tool").cloned())
            .collect()
    }
}

/// A request that has the mock model make exactly this call.
fn named_call(tool: &str, input: Value) -> String {
    format!("[[call:{tool} {input}]]")
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "creates real namespaces; needs slirp4netns, tmux, curl and python3"]
async fn a_server_started_with_tmux_run_survives_an_update() {
    let scratch = Scratch::new();
    let [running, newer] = scratch.source();
    let mut server = Server::start(&scratch, &running).await;

    let dev = scratch.at("dev");
    let opened = server
        .post::<OpenKingdom>(&[("path", dev.to_str().unwrap())])
        .await;
    let project = opened["cities"][0]["id"].as_str().expect("the project");
    let start = named_call(
        "tmux_run",
        json!({
            "name": "web",
            "cmd": "python3 -u -m http.server 3000 --bind 127.0.0.1",
            "readiness": {"text": "Serving HTTP"},
        }),
    );
    let plan = server
        .post::<BeginPlan>(&[
            ("prompt", &start),
            ("city", project),
            ("workspace", "InPlace"),
            ("isolation", "Isolated"),
        ])
        .await;
    let plan = plan["id"].as_str().expect("the plan").to_string();
    server.turn(&plan).await;

    let request = json!({
        "cmd": "curl -s --noproxy '*' -m 5 -o /dev/null -w 'HTTP %{http_code}' http://127.0.0.1:3000/",
    });
    let before = server.call(&plan, "bash", request.clone()).await;
    assert!(
        before.contains("HTTP 200"),
        "the server never answered, so there is nothing to prove: {before}"
    );

    std::fs::write(scratch.at(BUILD_NOW), "").unwrap();
    server.until_running(&newer).await;

    let after = server.call(&plan, "bash", request).await;
    let windows = server
        .call(&plan, "tmux", json!({"args": ["list-windows"]}))
        .await;
    assert!(
        after.contains("HTTP 200"),
        "the agent's server cannot be reached after the update.\n\
         The request: {after}\nThe windows tmux still lists: {windows}"
    );
}

async fn answers_on_this_machine(port: u16) -> bool {
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for _ in 0..50 {
        let sent = client.get(format!("http://127.0.0.1:{port}/")).send().await;
        if sent.is_ok_and(|r| r.status().is_success()) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

/// Processes started from `scratch` whose command line holds `text`. Another
/// run of these tests may have the same command going.
fn running(scratch: &Scratch, text: &str) -> usize {
    let words = |path: PathBuf| {
        let read = std::fs::read(path).unwrap_or_default();
        String::from_utf8_lossy(&read).replace('\0', " ")
    };
    let ours = scratch.0.path().to_string_lossy().into_owned();
    let entries = std::fs::read_dir("/proc").unwrap().flatten();
    entries
        .filter(|e| words(e.path().join("cmdline")).contains(text))
        .filter(|e| words(e.path().join("environ")).contains(&ours))
        .count()
}

/// The children of `parent`, with any that ended and were never collected.
fn children(parent: u32) -> usize {
    let entries = std::fs::read_dir("/proc").unwrap().flatten();
    entries
        .filter_map(|e| std::fs::read_to_string(e.path().join("stat")).ok())
        .filter(|stat| {
            let after_name = stat.rsplit_once(')').map_or("", |(_, rest)| rest);
            after_name.split_whitespace().nth(1) == Some(&parent.to_string())
        })
        .count()
}

/// The port a server is forwarded to keeps its number, and a sealed plan's own
/// filesystem is still there for its file tools.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "creates real namespaces; needs slirp4netns, tmux, curl and python3"]
async fn a_sealed_plans_server_keeps_its_port_across_an_update() {
    let scratch = Scratch::new();
    let [older, newer] = scratch.source();
    let mut server = Server::start(&scratch, &older).await;
    let (plan, port) = server.open_plan("Sealed").await;
    server.serve(&plan, &port.to_string()).await;
    assert!(answers_on_this_machine(port).await, "never forwarded");

    std::fs::write(scratch.at(BUILD_NOW), "").unwrap();
    server.until_running(&newer).await;

    assert!(answers_on_this_machine(port).await, "{}", server.log());
    let read = json!({"path": "/app/package.json"});
    let read = server.call(&plan, "read_file", read).await;
    assert!(read.contains("{}"), "{read}");
    // One it starts now is in the same network, so the watcher forwards it.
    server.serve(&plan, &(port + 1).to_string()).await;
    assert!(answers_on_this_machine(port + 1).await, "{}", server.log());

    // Closing it stops all it had, though another program started most of it.
    server
        .post::<FinishPlan>(&[("plan", &plan), ("how", "Archive")])
        .await;
    let since = Instant::now();
    loop {
        // Of everything started from the scratch folder, only the server.
        let left = (running(&scratch, "") - 1, children(server.child.id()));
        if left == (0, 0) {
            break;
        }
        assert!(
            since.elapsed() < PATIENCE,
            "still running, and children not collected: {left:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "creates real namespaces; needs slirp4netns, tmux, curl and python3"]
async fn a_server_in_a_lost_network_is_stopped_and_its_agent_told() {
    for isolation in ["Isolated", "Sealed"] {
        // Ctrl+C ends the network itself. A crash leaves it running.
        for signal in [libc::SIGTERM, libc::SIGKILL] {
            lose_the_network_of(isolation, signal).await;
        }
    }
}

async fn lose_the_network_of(isolation: &str, signal: i32) {
    let scratch = Scratch::new();
    let [commit, _] = scratch.source();
    let mut server = Server::start(&scratch, &commit).await;
    let (plan, port) = server.open_plan(isolation).await;
    server.serve(&plan, &port.to_string()).await;
    let web = format!("-m http.server {port} --bind");
    assert_ne!(running(&scratch, &web), 0);

    // SAFETY: a signal to a child that has not been waited for.
    unsafe { libc::kill(server.child.id() as i32, signal) };
    server.child.wait().unwrap();
    let left = running(&scratch, &web) != 0;
    assert_eq!(left, signal == libc::SIGKILL, "{isolation}, {signal}");
    let server = Server::start(&scratch, &commit).await;

    server
        .post::<Say>(&[
            ("plan", &plan),
            ("prompt", &named_call("bash", json!({"cmd": "true"}))),
        ])
        .await;
    server.post::<DraftPlan>(&[("plan", &plan)]).await;
    let told = format!("they were stopped: `web` (`python3 -u {web} 127.0.0.1`). Start any");
    let since = Instant::now();
    while !server.record(&plan).to_string().contains(&told) {
        assert!(
            since.elapsed() < PATIENCE,
            "{isolation}, {signal}, never told: {}",
            server.record(&plan)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        running(&scratch, &web),
        0,
        "{isolation}, {signal}: the cut-off server was left running"
    );
}
