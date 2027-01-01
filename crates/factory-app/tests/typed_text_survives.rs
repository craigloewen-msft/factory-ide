//! Text being typed into a work order's boxes must survive the page's own
//! updates: another agent speaking, or a note on the order itself. And a tab
//! must reload once the server restarts into a newer build, without losing it.
//! An order's Metrics tab, which hides those boxes, must not lose it either.
//!
//! What empties a box is a view being rebuilt in the browser, which nothing
//! native can observe. So this starts the real server on a throwaway proving
//! ground and types into the real page. It needs Chrome and a built site, so it
//! is `#[ignore]`d:
//!
//! ```text
//! cargo leptos build && cargo test -p factory-app --test typed_text_survives -- --ignored
//! ```

use factory_browser::BrowserSessionManager;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PATIENCE: Duration = Duration::from_secs(30);
/// Longer than the page's two-second poll of the items.
const SETTLE: Duration = Duration::from_secs(3);
const TYPED: &str = "because it is flaky";
/// The plan that speaks. No order under test runs in it.
const SPEAKER: &str = "plan-foundations";
/// What an order is told to wait for, to change the order itself.
const WAITED_FOR: &str = "WO-151";

/// What `cargo leptos build` built.
fn site() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/site")
}

/// The server, killed when the test ends however it ends.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts the server with its profile in `home`, clear of the settings of
/// whoever runs the test.
fn serve(home: &Path, port: u16) -> Server {
    serve_as(home, port, None)
}

/// The same, as the build an update to `commit` would have started.
fn serve_as(home: &Path, port: u16, commit: Option<&str>) -> Server {
    let mut command = Command::new(env!("CARGO_BIN_EXE_factory-app"));
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy().into_owned();
        if ["FACTORY_", "KINGDOM_", "LEPTOS_"]
            .iter()
            .any(|p| name.starts_with(p))
        {
            command.env_remove(name);
        }
    }
    command
        .env("FACTORY_HOME", home)
        .env("FACTORY_REALM", "kingdom-mirror")
        .env("FACTORY_SANDBOX", "1")
        .env("FACTORY_MODEL", "mock")
        // No credential, so no model catalogue is fetched.
        .env("FACTORY_API_KEY_HELPER", "false")
        .env("LEPTOS_OUTPUT_NAME", "factory")
        .env("LEPTOS_SITE_ROOT", site())
        .env("LEPTOS_SITE_ADDR", format!("127.0.0.1:{port}"))
        // Where a test puts a `git` of its own.
        .env(
            "PATH",
            format!(
                "{}:{}",
                home.join("bin").display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        // Away from the checkout, whose `.factory.env` it would read.
        .current_dir(home)
        .args(commit.iter().flat_map(|c| ["--updated-to", c]))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut server = Server(command.spawn().expect("start the server"));
    let since = Instant::now();
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        if let Some(status) = server.0.try_wait().unwrap() {
            panic!("the server stopped before it listened: {status}");
        }
        assert!(since.elapsed() < PATIENCE, "the server never listened");
        std::thread::sleep(Duration::from_millis(100));
    }
    server
}

/// Where the seeded items are kept, once the server has written `WO-164`.
fn items_dir(home: &Path) -> PathBuf {
    let since = Instant::now();
    loop {
        let found = std::fs::read_dir(home.join("kingdoms"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path().join("items"))
            .find(|p| p.join("WO-164.json").is_file());
        if let Some(dir) = found {
            return dir;
        }
        assert!(since.elapsed() < PATIENCE, "the items were never seeded");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Sets one field of a seeded item, while no server is running.
fn amend(items: &Path, id: &str, field: &str, value: Value) {
    let path = items.join(format!("{id}.json"));
    let mut item: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    item[field] = value;
    std::fs::write(&path, serde_json::to_vec(&item).unwrap()).unwrap();
}

/// The address of a server function, which ends in a hash, as the built page
/// calls it.
fn address(bundle: &[u8], name: &str) -> String {
    let start = format!("/api/{name}");
    bundle
        .windows(start.len())
        .enumerate()
        .filter(|(_, w)| *w == start.as_bytes())
        .find_map(|(at, _)| {
            let hash: String = bundle[at + start.len()..]
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .map(|b| char::from(*b))
                .collect();
            (!hash.is_empty()).then(|| format!("{start}{hash}"))
        })
        .unwrap_or_else(|| panic!("the built page calls no `{name}`"))
}

fn spare_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .unwrap()
        .port()
}

fn seed(home: &Path, port: u16) {
    // Once to seed, then again on orders given what the seeded ones lack: a
    // run, and the decisions that bring the other boxes up.
    let seeding = serve(home, port);
    let items = items_dir(home);
    drop(seeding);
    amend(&items, "WO-164", "run", json!("plan-aqueduct"));
    amend(&items, "WO-151", "run", json!("plan-ramparts"));
    amend(
        &items,
        "WO-150",
        "external",
        json!({"key": "issue:orchard/orchard#88", "number": 88,
               "url": "https://github.com/orchard/orchard/issues/88"}),
    );
    amend(
        &items,
        "WO-150",
        "issue_verdict",
        json!({"recommendation": "Comment", "reason": "r", "comment": "Thanks", "close": false}),
    );
    amend(
        &items,
        "WO-152",
        "feedback",
        json!({"open": [{"id": "c1", "author": "sam", "said": "Why?"}],
               "plan": [{"id": "c1", "action": "reply", "reply": "Because."}]}),
    );
}

struct Page {
    name: &'static str,
    browsers: BrowserSessionManager,
    base: String,
    say: String,
    set_dependencies: String,
}

impl Page {
    async fn ask(&self, js: &str) -> Result<Value, String> {
        self.browsers
            .evaluate(self.name, js, true, PATIENCE)
            .await
            .map(|said| serde_json::from_str(&said).unwrap_or(Value::Null))
            .map_err(|e| e.to_string())
    }

    async fn eval(&self, js: &str) -> Value {
        self.ask(js)
            .await
            .unwrap_or_else(|e| panic!("the page could not run `{js}`: {e}"))
    }

    async fn until(&self, js: &str, what: &str) {
        let since = Instant::now();
        loop {
            // A page in the middle of reloading cannot answer.
            let said = self.ask(js).await;
            if said == Ok(json!(true)) {
                return;
            }
            assert!(
                since.elapsed() < PATIENCE,
                "never happened: {what} (last: {said:?})"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn post(&self, address: &str, content: &str, body: &str) {
        let sent = self
            .eval(&format!(
                "fetch({address:?}, {{method: 'POST', headers: {{'content-type': {content:?}}}, \
                 body: {body:?}}}).then(r => r.status)"
            ))
            .await;
        assert_eq!(sent, json!(200), "{address} was refused");
    }

    /// Types into the box `field` finds, makes `change` happen, and says what
    /// was lost, if anything. Panics when the change never reached the page:
    /// a box that outlives nothing proves nothing.
    async fn try_box(&self, case: &Case) -> Option<String> {
        let Case { path, field, .. } = case;
        self.browsers
            .navigate(self.name, &format!("{}{path}", self.base), PATIENCE)
            .await
            .expect("the page loads");
        // Some boxes are behind a button, which does nothing until the page is
        // live, so it is pressed until the box is there.
        let press = case.behind.map_or(String::new(), |label| {
            format!(
                "if (!({field})) {{ const at = {within}; [...(at?.querySelectorAll('button') ?? [])]\
                 .find(b => b.textContent.trim().startsWith({label:?}))?.click(); }}",
                within = case.within,
            )
        });
        self.until(
            &format!("(() => {{ {press} return !!({field}) }})()"),
            &format!("the box on {path}"),
        )
        .await;
        // The same socket the page listens on, to know when it was told.
        self.eval(
            "window.pushes = 0; \
             window.ear = new WebSocket(location.origin.replace('http', 'ws') + '/watch/kingdom'); \
             ear.onmessage = () => pushes++; true",
        )
        .await;
        tokio::time::sleep(SETTLE).await;
        self.eval(&format!(
            "(() => {{ const b = {field}; b.focus(); b.select(); \
             return document.execCommand('insertText', false, {TYPED:?}) }})()"
        ))
        .await;
        tokio::time::sleep(SETTLE).await;
        let held = format!(
            "(() => {{ const b = {field}; \
             return [b?.value ?? null, !!b && document.activeElement === b] }})()"
        );
        assert_eq!(
            self.eval(&held).await,
            json!([TYPED, true]),
            "{}: the text did not even survive the page idling",
            case.name
        );

        match &case.change {
            Change::AnotherPlanSpeaks => {
                self.eval("window.pushes = 0; true").await;
                self.post(
                    &self.say,
                    "application/x-www-form-urlencoded",
                    &format!("plan={SPEAKER}&prompt=hello"),
                )
                .await;
                self.until("window.pushes > 0", "the other plan's update")
                    .await;
            }
            Change::ItsOwnWaits { id, shown } => {
                self.post(
                    &self.set_dependencies,
                    "application/json",
                    &json!({"id": id, "after": [WAITED_FOR]}).to_string(),
                )
                .await;
                self.until(shown, &format!("{id} shown waiting for {WAITED_FOR}"))
                    .await;
            }
        }
        tokio::time::sleep(SETTLE).await;
        let after = self.eval(&held).await;
        (after != json!([TYPED, true]))
            .then(|| format!("{}: [text, focused] became {after}", case.name))
    }
}

enum Change {
    AnotherPlanSpeaks,
    /// `shown` is true once the page has the change.
    ItsOwnWaits {
        id: &'static str,
        shown: String,
    },
}

struct Case {
    name: &'static str,
    path: &'static str,
    /// JavaScript that finds the box.
    field: &'static str,
    /// The button that brings the box up, if one does.
    behind: Option<&'static str>,
    /// JavaScript that finds what that button is in.
    within: &'static str,
    change: Change,
}

/// The order's own page, told to wait for something else.
fn waits(id: &'static str) -> Change {
    Change::ItsOwnWaits {
        id,
        shown: format!(
            "!!document.querySelector('.waits ul')?.textContent.includes('{WAITED_FOR}')"
        ),
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "launches a real browser and needs `cargo leptos build`"]
async fn typed_text_survives_the_pages_own_updates() {
    const WORDS: &str = "document.querySelector('.item-actions textarea')";
    const CARD: &str = "[...document.querySelectorAll('.stop-card')]\
        .find(c => c.querySelector('a.faint')?.textContent === 'WO-160')";
    const CARD_BOX: &str = "[...document.querySelectorAll('.stop-card')]\
        .find(c => c.querySelector('a.faint')?.textContent === 'WO-160')\
        ?.querySelector('textarea')";

    let bundle = std::fs::read(site().join("pkg/factory.wasm"))
        .expect("no built site: run `cargo leptos build` first");
    let home = tempfile::tempdir().unwrap();
    let port = spare_port();

    seed(home.path(), port);
    let _server = serve(home.path(), port);

    let page = Page {
        name: "typed-text-survives",
        browsers: BrowserSessionManager::new(),
        base: format!("http://127.0.0.1:{port}"),
        say: address(&bundle, "say"),
        set_dependencies: address(&bundle, "set_dependencies"),
    };
    let cases = [
        Case {
            name: "stopped order, another plan speaks",
            path: "/order/WO-164",
            field: WORDS,
            behind: Some("Reject the change"),
            within: "document",
            change: Change::AnotherPlanSpeaks,
        },
        Case {
            name: "order waiting at QC, another plan speaks",
            path: "/order/WO-151",
            field: WORDS,
            behind: Some("Send back"),
            within: "document",
            change: Change::AnotherPlanSpeaks,
        },
        Case {
            name: "stopped order, its own waits change",
            path: "/order/WO-164",
            field: WORDS,
            behind: Some("Reject the change"),
            within: "document",
            change: waits("WO-164"),
        },
        Case {
            name: "stopped work page, the order's own waits change",
            path: "/andon",
            field: CARD_BOX,
            behind: Some("Answer it"),
            within: CARD,
            change: Change::ItsOwnWaits {
                id: "WO-160",
                shown: format!(
                    "!!{CARD}?.textContent.includes('You told it to wait for {WAITED_FOR}')"
                ),
            },
        },
        Case {
            name: "issue decision, another plan speaks",
            path: "/order/WO-150",
            field: WORDS,
            behind: Some("Request changes"),
            within: "document",
            change: Change::AnotherPlanSpeaks,
        },
        Case {
            name: "issue decision, its own waits change",
            path: "/order/WO-150",
            field: WORDS,
            behind: Some("Request changes"),
            within: "document",
            change: waits("WO-150"),
        },
        Case {
            name: "feedback reply, its own waits change",
            path: "/order/WO-152",
            field: "document.querySelector('textarea.feedback-reply')",
            behind: None,
            within: "document",
            change: waits("WO-152"),
        },
        Case {
            name: "review comment to file, its own waits change",
            path: "/order/WO-120",
            field: "document.querySelector('.report-comment-text')",
            behind: Some("File comments"),
            within: "document",
            change: waits("WO-120"),
        },
    ];
    let mut lost = Vec::new();
    for case in &cases {
        lost.extend(page.try_box(case).await);
    }
    page.browsers.close(page.name).await;
    assert!(
        lost.is_empty(),
        "typed text was lost in {} of {} boxes:\n  {}",
        lost.len(),
        cases.len(),
        lost.join("\n  ")
    );
}

/// The Metrics tab hides the rest of an order's page: what is typed there stays,
/// a diagram in it is drawn once it can be measured, and what its packet holds
/// is not sent from where it cannot be read.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "launches a real browser and needs `cargo leptos build`"]
async fn an_orders_page_outlives_its_metrics_tab() {
    const REPLY: &str = "document.querySelector('textarea.feedback-reply')";
    const POST: &str = "document.querySelector('.action-panel .send')";
    let tab = |name: &str| {
        format!(
            "[...document.querySelectorAll('nav.tabs a')]\
             .find(a => a.textContent.trim() === {name:?})"
        )
    };
    let button = |label: &str| {
        format!(
            "[...document.querySelectorAll('.action-buttons > *')]\
             .find(b => b.textContent.trim().startsWith({label:?}))"
        )
    };

    let home = tempfile::tempdir().unwrap();
    let port = spare_port();
    seed(home.path(), port);
    let diagram = "```mermaid\nflowchart LR\n  A[\"Request comes in\"] --> B[\"Build it\"]\n```";
    amend(
        &items_dir(home.path()),
        "WO-152",
        "report",
        json!({"stage": 4, "attempt": 1, "status": "Done", "summary": diagram}),
    );
    let _server = serve(home.path(), port);
    let page = Page {
        name: "metrics-tab",
        browsers: BrowserSessionManager::new(),
        base: format!("http://127.0.0.1:{port}"),
        say: String::new(),
        set_dependencies: String::new(),
    };
    let open = async |path: &str| {
        let url = format!("{}{path}", page.base);
        let opened = page.browsers.navigate(page.name, &url, PATIENCE).await;
        opened.expect("the page loads");
        page.until(
            "!!document.querySelector('.spend-table, .order-metrics')",
            path,
        )
        .await;
        tokio::time::sleep(SETTLE).await;
    };

    open("/order/WO-152?view=metrics").await;
    let ship = button("Ship the fixes");
    assert_eq!(page.eval(&format!("{ship}.disabled")).await, json!(true));
    page.eval(&format!("{}.click()", tab("Work order"))).await;
    page.until(
        "[...document.querySelectorAll('pre.mermaid foreignObject')]\
         .filter(l => l.textContent.trim() && l.getBoundingClientRect().width > 40).length === 2",
        "the diagram's two labels have a size",
    )
    .await;
    assert_eq!(page.eval(&format!("{ship}.disabled")).await, json!(false));
    page.eval(&format!(
        "(() => {{ const b = {REPLY}; b.focus(); b.select(); \
         return document.execCommand('insertText', false, {TYPED:?}) }})()"
    ))
    .await;
    for name in ["Metrics", "Work order"] {
        page.eval(&format!("{}.click()", tab(name))).await;
        tokio::time::sleep(SETTLE).await;
        let hidden = page
            .eval(&format!("!{REPLY}.getClientRects().length"))
            .await;
        assert_eq!(hidden, json!(name == "Metrics"));
        let text = page.eval(&format!("{REPLY}.value")).await;
        assert_eq!(text, json!(TYPED), "on {name}");
    }

    open("/order/WO-120?view=metrics").await;
    page.eval(&format!("{}.click()", button("File comments")))
        .await;
    let comment = "!!document.querySelector('.report-comment-text')?.getClientRects().length";
    page.until(
        &format!("!!{POST} && {comment}"),
        "the form and its comments",
    )
    .await;
    page.eval(&format!("{}.click()", tab("Metrics"))).await;
    page.until(&format!("!{POST}"), "no posting what is hidden")
        .await;
    page.eval(&format!("{}.click()", tab("Work order"))).await;
    page.until(&format!("!!{POST} && {comment}"), "the form comes back")
        .await;
    page.browsers.close(page.name).await;
}

/// See [`Updating::slow`].
struct Slow(
    std::sync::mpsc::Sender<()>,
    Option<std::thread::JoinHandle<()>>,
);

impl Drop for Slow {
    fn drop(&mut self) {
        let _ = self.0.send(());
        if let Some(pulse) = self.1.take() {
            let _ = pulse.join();
        }
    }
}

/// A server that restarts into another build under an open tab.
struct Updating {
    page: Page,
    home: tempfile::TempDir,
    port: u16,
    server: Option<Server>,
    builds: usize,
}

impl Updating {
    fn stop(&mut self) {
        self.server = None;
    }

    /// Starts the server again, as the same build.
    fn start(&mut self) {
        let commit = format!("{:040}", self.builds);
        self.server = Some(serve_as(self.home.path(), self.port, Some(&commit)));
    }

    /// Freezes the server, or lets it go on: `STOP` or `CONT`.
    fn signal(&self, signal: &str) {
        let pid = self.server.as_ref().expect("a server").0.id();
        let sent = Command::new("kill")
            .args([format!("-{signal}"), pid.to_string()])
            .status();
        assert!(sent.unwrap().success());
    }

    /// Makes the server take about a second over every call, until dropped.
    fn slow(&self) -> Slow {
        let pid = self.server.as_ref().expect("a server").0.id();
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let send = move |signal: &str| {
            let _ = Command::new("kill")
                .args([signal.to_string(), pid.to_string()])
                .status();
        };
        let pulse = std::thread::spawn(move || loop {
            send("-STOP");
            let over = stopped.recv_timeout(Duration::from_millis(1_000)).is_ok();
            send("-CONT");
            if over || stopped.recv_timeout(Duration::from_millis(60)).is_ok() {
                return;
            }
        });
        Slow(stop, Some(pulse))
    }

    fn update(&mut self) {
        self.stop();
        self.builds += 1;
        self.start();
    }

    /// Opens `path` and waits until the page listens to the server.
    async fn open(&self, path: &str) {
        self.page
            .browsers
            .navigate(
                self.page.name,
                &format!("{}{path}", self.page.base),
                PATIENCE,
            )
            .await
            .expect("the page loads");
        self.page
            .until("!!document.querySelector('.topbar')", "the page is up")
            .await;
        tokio::time::sleep(SETTLE).await;
        self.page.eval("window.old = true").await;
    }

    async fn reloads(&self, what: &str) {
        self.page
            .until(
                "!window.old && !!document.querySelector('.topbar')",
                &format!("the tab reloads: {what}"),
            )
            .await;
        self.page.eval("window.again = true").await;
        tokio::time::sleep(SETTLE).await;
        assert_eq!(
            self.page.eval("window.again").await,
            json!(true),
            "{what}: it reloaded more than once"
        );
    }

    /// The tab says it is out of date, and stays.
    async fn holds(&self, what: &str) {
        self.page
            .until(
                "!!document.querySelector('.update-notice')",
                &format!("the notice: {what}"),
            )
            .await;
        // Longer than the pause after a key press.
        tokio::time::sleep(Duration::from_secs(7)).await;
        assert_eq!(
            self.page.eval("window.old").await,
            json!(true),
            "{what}: it reloaded over something unsent"
        );
    }

    async fn press(&self, label: &str) {
        self.page
            .until(
                &format!(
                    "(() => {{ const b = [...document.querySelectorAll('button')]\
                     .find(b => b.textContent.trim() === {label:?}); b?.click(); return !!b }})()"
                ),
                &format!("the button {label:?}"),
            )
            .await;
    }

    async fn type_into(&self, field: &str, text: &str) {
        let typed = self
            .page
            .eval(&format!(
                "(() => {{ const b = {field}; b.focus(); b.select(); \
                 return document.execCommand('insertText', false, {text:?}) }})()"
            ))
            .await;
        assert_eq!(typed, json!(true), "could not type into {field}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "launches a real browser and needs `cargo leptos build`"]
async fn a_tab_reloads_into_the_build_that_answers() {
    const REQUEST: &str = "document.querySelector('.order-composer textarea')";
    const TICK: &str = "document.querySelector('.report-comment input[type=checkbox]')";
    const COMMENT: &str = "document.querySelector('.report-comment-text')";
    const SAY: &str = "document.querySelector('textarea.prompt-input')";
    const WIP: &str = "document.querySelector('.line-settings input[inputmode]')";
    const FILE: &str = "document.querySelector('.raw-line textarea')";

    let home = tempfile::tempdir().unwrap();
    let port = spare_port();
    seed(home.path(), port);
    // What makes a folder the factory's own source, so the server knows its
    // build; and no updating, so it does not look for the next one.
    std::fs::create_dir_all(home.path().join(".git")).unwrap();
    std::fs::create_dir_all(home.path().join("crates/factory-app")).unwrap();
    std::fs::write(home.path().join("crates/factory-app/Cargo.toml"), "").unwrap();
    let settings = home.path().join("settings.json");
    let mut set: Value = std::fs::read(&settings)
        .ok()
        .and_then(|s| serde_json::from_slice(&s).ok())
        .unwrap_or_else(|| json!({}));
    set["self_update_off"] = json!(true);
    std::fs::write(&settings, set.to_string()).unwrap();

    let mut tab = Updating {
        page: Page {
            name: "tab-reloads",
            browsers: BrowserSessionManager::new(),
            base: format!("http://127.0.0.1:{port}"),
            say: String::new(),
            set_dependencies: String::new(),
        },
        home,
        port,
        server: None,
        builds: 1,
    };
    tab.start();

    // Watched, not touched. Lines fills its own boxes in.
    for path in ["/floor", "/lines", "/order/WO-151", "/intake", "/plant"] {
        tab.open(path).await;
        tab.update();
        tab.reloads(path).await;
    }

    // The same build again is no reason to.
    tab.open("/floor").await;
    tab.stop();
    tab.start();
    tokio::time::sleep(SETTLE * 2).await;
    assert_eq!(tab.page.eval("window.old").await, json!(true));

    // The page is judged by the build that served it, not the first it heard.
    tab.page
        .eval("document.querySelector('meta[name=factory-build]').content = 'before'")
        .await;
    tab.stop();
    tab.start();
    tab.reloads("a page from before the restart").await;

    // Text holds the tab until it is gone.
    tab.open("/floor").await;
    tab.type_into(REQUEST, "half a request").await;
    tab.update();
    tab.holds("half a request").await;
    // The notice gives way in a narrow window, and its button stays in sight.
    for (width, fits) in [(1280, true), (1100, true), (390, false)] {
        tab.page
            .browsers
            .resize(tab.page.name, width, 800, PATIENCE)
            .await
            .unwrap();
        let shown = tab
            .page
            .eval(
                "(() => { const bar = document.querySelector('.topbar'); \
                 const b = document.querySelector('.update-notice button').getBoundingClientRect(); \
                 const order = [...bar.querySelectorAll('a')].at(-1); \
                 return [bar.scrollWidth <= bar.clientWidth \
                         && order.getBoundingClientRect().height <= bar.clientHeight, \
                         b.width > 0 && b.right <= innerWidth] })()",
            )
            .await;
        assert_eq!(shown[1], json!(true), "at {width}: the button is cut off");
        assert!(!fits || shown[0] == json!(true), "at {width}: overflows");
    }
    tab.page
        .browsers
        .resize(tab.page.name, 1400, 850, PATIENCE)
        .await
        .unwrap();
    // The page never stops asking what is new, and a slow server is always
    // behind with the answers. That must not hold the tab as well.
    let slow = tab.slow();
    tokio::time::sleep(SETTLE * 2).await;
    tab.page
        .eval(&format!(
            "{REQUEST}.select(); document.execCommand('delete')"
        ))
        .await;
    tab.page
        .until("!window.old", "the tab reloads from a slow server")
        .await;
    drop(slow);
    tab.reloads("the request was cleared").await;

    // A message sent from an outdated tab gets there.
    tab.open(&format!("/plan/{SPEAKER}")).await;
    tab.type_into(SAY, "carry on please").await;
    tab.update();
    tab.holds("a message not sent").await;
    // The server is slower to take it than the pause after a key press.
    tab.page
        .eval("window.left = false; addEventListener('beforeunload', () => left = true); true")
        .await;
    tab.signal("STOP");
    tab.page
        .browsers
        .key_press(tab.page.name, "Enter", &[], factory_browser::KeyMethod::Cdp)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(9)).await;
    let there = tab.page.eval(&format!("[{SAY}.value, left]")).await;
    tab.signal("CONT");
    assert_eq!(there, json!(["", false]), "it left a message on its way");
    tab.reloads("the message was sent").await;
    tab.page
        .until(
            "document.body.innerText.includes('carry on please')",
            "the message in the conversation",
        )
        .await;

    // What the build before names kept is found by the one after.
    tab.open("/floor").await;
    let picks = json!({"project": null, "line": "bug-fix", "after": ""}).to_string();
    let kept = json!({
        "page": "/floor",
        "boxes": [["TEXTAREA.#0", "from before"], ["INPUT.picks#0", picks]],
    });
    tab.page
        .eval(&format!(
            "sessionStorage.setItem('factory.unsent', {:?}); location.reload(); true",
            kept.to_string()
        ))
        .await;
    tab.page
        .until(
            &format!(
                "!window.old && {REQUEST}?.value === 'from before' && \
                 [...document.querySelectorAll('.order-composer select')]\
                 .some(s => s.value === 'bug-fix')"
            ),
            "the text and the line picked in the older build",
        )
        .await;

    // A direct request keeps its isolation, and outlasts a slow start.
    let bin = tab.home.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(
        bin.join("git"),
        "#!/bin/sh\ncase \" $* \" in *\" worktree add \"*) sleep 9;; esac\n\
         PATH=\"${PATH#*:}\" exec git \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(
        bin.join("git"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    const HOST: &str = "[...document.querySelectorAll('.isolation-picker .workspace-row')]\
         .find(b => b.textContent.startsWith('Host network'))";
    const OPEN_PICKER: &str = "(() => { document.querySelector('details.direct').open = true; \
         if (!document.querySelector('.isolation-picker')) \
         document.querySelector('.isolation-chip').click(); return true })()";
    tab.open("/floor?project=almanac").await;
    tab.page.eval(OPEN_PICKER).await;
    tab.type_into(SAY, "look around slowly").await;
    tab.page
        .until(
            &format!("!!{HOST} && !{HOST}.classList.contains('chosen')"),
            "another network to begin with",
        )
        .await;
    tab.page.eval(&format!("{HOST}.click()")).await;
    tab.update();
    tab.holds("a direct request").await;
    tab.press("Reload now").await;
    tab.reloads("asked to").await;
    tab.page.eval(OPEN_PICKER).await;
    tab.page
        .until(
            &format!(
                "{SAY}.value === 'look around slowly' && !!{HOST} && \
                 {HOST}.classList.contains('chosen')"
            ),
            "the direct request and its network",
        )
        .await;
    tab.page.eval("window.old = true").await;
    tab.update();
    tab.holds("a direct request, again").await;
    tab.press("Start").await;
    tab.reloads("the direct request was started").await;
    tab.page
        .until(
            "location.pathname.startsWith('/plan/') && \
             document.body.innerText.includes('look around slowly')",
            "the work order it opened",
        )
        .await;

    // A comment unticked stays unticked, or it would be posted.
    tab.open("/order/WO-120").await;
    tab.press("File comments\u{2026}").await;
    tab.type_into(COMMENT, "edited").await;
    tab.page.eval(&format!("{TICK}.click()")).await;
    tab.update();
    tab.holds("a comment unticked").await;
    tab.press("Reload now").await;
    tab.reloads("asked to").await;
    tab.page
        .until(&format!("!!{TICK}"), "the comments come back up")
        .await;
    assert_eq!(
        tab.page
            .eval(&format!("[{TICK}.checked, {COMMENT}.value]"))
            .await,
        json!([false, "edited"])
    );

    // So does what else waits for a button.
    for (path, tick) in [
        (
            "/order/WO-150",
            "document.querySelector('.action-panel input[type=checkbox]')",
        ),
        (
            "/order/WO-152",
            "document.querySelector('.feedback-comment input[type=checkbox]')",
        ),
    ] {
        tab.open(path).await;
        if path == "/order/WO-150" {
            tab.press("Reply on the issue\u{2026}").await;
        }
        let before = tab.page.eval(&format!("{tick}.checked")).await;
        tab.page.eval(&format!("{tick}.click()")).await;
        tab.update();
        tab.holds(path).await;
        tab.press("Reload now").await;
        tab.reloads(path).await;
        tab.page
            .until(
                &format!("{tick}?.checked === {}", before != json!(true)),
                &format!("the tick on {path} comes back"),
            )
            .await;
    }

    // A line's setting comes back, but not the file nobody touched: the update
    // may have changed it.
    tab.open("/lines").await;
    let file = tab.page.eval(&format!("{FILE}.value")).await;
    let id = tab.page.eval(&format!("{FILE}.name")).await;
    let changed = format!("# changed by the update\n{}", file.as_str().unwrap());
    tab.page
        .eval("document.querySelector('.line-more').open = true")
        .await;
    tab.type_into(WIP, "7").await;
    let lines = tab.home.path().join("lines");
    std::fs::create_dir_all(&lines).unwrap();
    std::fs::write(
        lines.join(format!("{}.toml", id.as_str().unwrap())),
        &changed,
    )
    .unwrap();
    tab.update();
    tab.holds("a line's setting").await;
    tab.press("Reload now").await;
    tab.reloads("asked to").await;
    tab.page
        .until(&format!("{WIP}?.value === '7'"), "the setting comes back")
        .await;
    assert_eq!(
        tab.page.eval(&format!("{FILE}.value")).await,
        json!(changed)
    );

    // Saving it lets the tab go.
    tab.page.eval("window.old = true").await;
    tab.update();
    tab.holds("a line's setting, again").await;
    tab.page
        .eval("document.querySelector('.line-settings').requestSubmit()")
        .await;
    tab.reloads("the setting was saved").await;
    tab.page
        .until(&format!("{WIP}?.value === '7'"), "the saved setting")
        .await;

    tab.page.browsers.close(tab.page.name).await;
}
