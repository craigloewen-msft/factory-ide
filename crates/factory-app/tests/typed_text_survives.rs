//! Text being typed into a work order's boxes must survive the page's own
//! updates: another agent speaking, or a note on the order itself.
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
        // Away from the checkout, whose `.factory.env` it would read.
        .current_dir(home)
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

struct Page {
    browsers: BrowserSessionManager,
    base: String,
    say: String,
    set_dependencies: String,
}

impl Page {
    const NAME: &'static str = "typed-text-survives";

    async fn eval(&self, js: &str) -> Value {
        let said = self
            .browsers
            .evaluate(Self::NAME, js, true, PATIENCE)
            .await
            .unwrap_or_else(|e| panic!("the page could not run `{js}`: {e}"));
        serde_json::from_str(&said).unwrap_or(Value::Null)
    }

    async fn until(&self, js: &str, what: &str) {
        let since = Instant::now();
        while self.eval(js).await != json!(true) {
            assert!(since.elapsed() < PATIENCE, "never happened: {what}");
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
            .navigate(Self::NAME, &format!("{}{path}", self.base), PATIENCE)
            .await
            .expect("the page loads");
        // Some boxes are behind a button, which does nothing until the page is
        // live, so it is pressed until the box is there.
        let press = case.behind.map_or(String::new(), |label| {
            format!(
                "if (!({field})) [...document.querySelectorAll('button')]\
                 .find(b => b.textContent.trim().startsWith({label:?}))?.click();"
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
    const VERDICT: &str = "document.querySelector('.item-actions textarea')";
    const CARD: &str = "[...document.querySelectorAll('.stop-card')]\
        .find(c => c.querySelector('a.faint')?.textContent === 'WO-160')";
    const CARD_BOX: &str = "[...document.querySelectorAll('.stop-card')]\
        .find(c => c.querySelector('a.faint')?.textContent === 'WO-160')\
        ?.querySelector('textarea')";

    let bundle = std::fs::read(site().join("pkg/factory.wasm"))
        .expect("no built site: run `cargo leptos build` first");
    let home = tempfile::tempdir().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .unwrap()
        .port();

    // Once to seed, then again on orders given what the seeded ones lack: a
    // run, and the decisions that bring the other boxes up.
    let seeding = serve(home.path(), port);
    let items = items_dir(home.path());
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
    let _server = serve(home.path(), port);

    let page = Page {
        browsers: BrowserSessionManager::new(),
        base: format!("http://127.0.0.1:{port}"),
        say: address(&bundle, "say"),
        set_dependencies: address(&bundle, "set_dependencies"),
    };
    let cases = [
        Case {
            name: "stopped order, another plan speaks",
            path: "/order/WO-164",
            field: VERDICT,
            behind: None,
            change: Change::AnotherPlanSpeaks,
        },
        Case {
            name: "order waiting at QC, another plan speaks",
            path: "/order/WO-151",
            field: VERDICT,
            behind: None,
            change: Change::AnotherPlanSpeaks,
        },
        Case {
            name: "stopped order, its own waits change",
            path: "/order/WO-164",
            field: VERDICT,
            behind: None,
            change: waits("WO-164"),
        },
        Case {
            name: "stopped work page, the order's own waits change",
            path: "/andon",
            field: CARD_BOX,
            behind: None,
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
            field: "document.querySelector('.issue-rework input')",
            behind: None,
            change: Change::AnotherPlanSpeaks,
        },
        Case {
            name: "issue decision, its own waits change",
            path: "/order/WO-150",
            field: "document.querySelector('.issue-rework input')",
            behind: None,
            change: waits("WO-150"),
        },
        Case {
            name: "feedback reply, its own waits change",
            path: "/order/WO-152",
            field: "document.querySelector('textarea.feedback-reply')",
            behind: None,
            change: waits("WO-152"),
        },
        Case {
            name: "review comment to file, its own waits change",
            path: "/order/WO-120",
            field: "document.querySelector('.report-comment-text')",
            behind: Some("File comments"),
            change: waits("WO-120"),
        },
    ];
    let mut lost = Vec::new();
    for case in &cases {
        lost.extend(page.try_box(case).await);
    }
    page.browsers.close(Page::NAME).await;
    assert!(
        lost.is_empty(),
        "typed text was lost in {} of {} boxes:\n  {}",
        lost.len(),
        cases.len(),
        lost.join("\n  ")
    );
}
