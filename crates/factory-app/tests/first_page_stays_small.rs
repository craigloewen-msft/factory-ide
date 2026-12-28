//! The first page must open quickly however much work the factory has recorded.
//!
//! It used to carry the whole log of every agent that had ever run, so it grew
//! with every work order until it was hundreds of megabytes, and it showed the
//! folder picker while the browser read them. This runs the real server on a
//! profile of its own and measures the page's size, not the time it takes: the
//! size is the cause, and it is the same on every machine.
#![cfg(feature = "ssr")]

use factory_app::api::{BeginPlan, OpenKingdom};
use leptos::server_fn::ServerFn;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PATIENCE: Duration = Duration::from_secs(60);

/// How much log the one recorded run has.
const LOG_BYTES: usize = 4_000_000;

/// Far more than one run's details need, and far less than its log.
const MOST_PAGE_BYTES: usize = 1_000_000;

struct Server {
    child: Child,
    port: u16,
    log: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    async fn start(scratch: &Path) -> Self {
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
        let log = scratch.join("log");
        let out = std::fs::File::create(&log).unwrap();
        command
            .env("FACTORY_HOME", scratch.join("profile"))
            .env("TMPDIR", scratch.join("tmp"))
            .env("FACTORY_MODEL", "mock")
            // No credential, so no model catalogue is fetched.
            .env("FACTORY_API_KEY_HELPER", "false")
            .env("LEPTOS_OUTPUT_NAME", "factory")
            .env("LEPTOS_SITE_ROOT", scratch.join("site"))
            .env("LEPTOS_SITE_ADDR", format!("127.0.0.1:{port}"))
            .current_dir(scratch)
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out);
        let mut server = Self {
            child: command.spawn().expect("start the server"),
            port,
            log,
        };
        let since = Instant::now();
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            let stopped = server.child.try_wait().unwrap();
            assert!(
                stopped.is_none() && since.elapsed() < PATIENCE,
                "the server never listened ({stopped:?})\n{}",
                server.said()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        server
    }

    fn said(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    async fn post<F: ServerFn>(&self, form: &[(&str, &str)]) -> Value {
        let sent = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{}{}", self.port, F::PATH))
            .header("accept", "application/json")
            .timeout(PATIENCE)
            .form(form)
            .send()
            .await
            .unwrap();
        let status = sent.status();
        let said = sent.text().await.unwrap();
        assert!(status.is_success(), "{} said {status}: {said}", F::PATH);
        serde_json::from_str(&said).unwrap()
    }

    async fn first_page(&self) -> String {
        let got = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{}/", self.port))
            .timeout(PATIENCE)
            .send()
            .await
            .unwrap();
        assert!(got.status().is_success(), "{}", got.status());
        got.text().await.unwrap()
    }
}

/// A server reopened on a folder with one recorded run, whose log is
/// [`LOG_BYTES`] long, and that run's id.
async fn reopened_on_a_long_log(scratch: &Path) -> (Server, String) {
    for dir in ["profile", "tmp", "site", "dev/shop"] {
        std::fs::create_dir_all(scratch.join(dir)).unwrap();
    }
    std::fs::write(scratch.join("dev/shop/package.json"), "{}").unwrap();

    let server = Server::start(scratch).await;
    let dev = scratch.join("dev");
    let opened = server
        .post::<OpenKingdom>(&[("path", dev.to_str().unwrap())])
        .await;
    let project = opened["cities"][0]["id"].as_str().expect("the project");
    let plan = server
        .post::<BeginPlan>(&[
            ("prompt", "Tidy the shop"),
            ("city", project),
            ("workspace", "InPlace"),
            ("isolation", "Shared"),
        ])
        .await;
    let id = plan["id"].as_str().expect("the plan").to_string();
    drop(server);

    let record = std::fs::read_dir(scratch.join("profile/kingdoms"))
        .unwrap()
        .flatten()
        .map(|e| e.path().join(format!("plans/{id}.json")))
        .find(|p| p.exists())
        .expect("the run's record");
    let mut plan: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    let line = "x".repeat(LOG_BYTES / 200);
    let log = plan["transcript"].as_array_mut().expect("its log");
    log.extend((0..200).map(|_| json!({"Message": {"speaker": "Assistant", "body": line}})));
    std::fs::write(&record, plan.to_string()).unwrap();

    let server = Server::start(scratch).await;
    (server, id)
}

#[tokio::test]
async fn the_first_page_does_not_carry_the_agents_logs() {
    let scratch = tempfile::tempdir().unwrap();
    let (server, id) = reopened_on_a_long_log(scratch.path()).await;

    let page = server.first_page().await;
    assert!(
        page.contains(&id),
        "the page should still list the run\n{}",
        server.said()
    );
    assert!(
        page.len() < MOST_PAGE_BYTES,
        "the first page is {} bytes with one run whose log is {LOG_BYTES}: it carries the log",
        page.len()
    );
}

#[tokio::test]
async fn the_first_page_does_not_ask_for_a_folder_that_is_already_open() {
    let scratch = tempfile::tempdir().unwrap();
    let (server, id) = reopened_on_a_long_log(scratch.path()).await;

    let page = server.first_page().await;
    assert!(page.contains(&id), "no folder is open\n{}", server.said());
    assert!(
        !page.contains("Name the folder that holds your projects"),
        "the page shows the folder picker while it loads a folder that is open"
    );
}
