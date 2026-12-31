//! Testing a page through a cheaper model.
//!
//! Driving a browser is many small, mechanical rounds: navigate, wait, click,
//! screenshot, read the console. Spending the planning model's price on each of
//! them is waste, so the planning model does not drive a browser at all. It
//! says what to test, and a subagent on a cheaper model does the driving and
//! reports back.
//!
//! The subagent is an ordinary one from [`crate::turn::spawn_subagents`], so it
//! has its own Chrome, its own conversation the user can open, and
//! [`factory_core::Permissions::Browse`]. The only differences from
//! `spawn_agents` are the model it is sent to, chosen by
//! [`crate::llm::catalogue::browser_tester_id`], and a brief written for
//! testing.

use super::spawn_agents::SubagentTask;
use super::{Refusal, Sandbox, Tool};
use factory_core::{ModelChoice, Plan, ToolOutcome};
use serde_json::{json, Value};

/// The most tests one call may run at once. Each is a Chrome, so fewer than
/// `spawn_agents` allows.
const MOST_TESTS: usize = 4;

/// Rounds every tester gets. Fixed, not chosen by the caller: a browser pass is
/// many small steps (logging in alone is half a dozen), and callers that picked
/// their own figure picked 10 or 12 and got testers stopped before reporting.
pub const BROWSER_TEST_ROUNDS: usize = 500;

/// How long the caller waits for its testers: long enough for
/// [`BROWSER_TEST_ROUNDS`] to be reachable rather than a number on paper.
pub(crate) const PATIENCE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// What every tester is told on top of its task, so the caller need not repeat
/// it and the report comes back in a shape it can act on.
const BRIEF: &str = "You are testing a running web app in a browser. Do exactly what the task \
asks and nothing more. Take a screenshot at each meaningful step and whenever something looks \
wrong. Check the console for errors. Do not guess: if a page does not load or an element is \
missing, say so. Finish with a short report: PASS or FAIL for each thing asked, what you saw, \
any console errors, and the paths of the screenshots that show it.";

pub struct BrowserTest;

#[async_trait::async_trait]
impl Tool for BrowserTest {
    fn name(&self) -> &'static str {
        "browser_test"
    }

    fn description(&self) -> String {
        format!(
            "Test a running web page in a real browser by handing the work to a cheaper \
             agent. Describe what to check and where it is (the full URL). It navigates, \
             clicks, types, takes screenshots, reads the console, and reports PASS or FAIL \
             for each check with screenshot paths you can open with read_image. The app must \
             already be running: start it yourself first. Up to {MOST_TESTS} tests run in \
             parallel, each in its own browser, and each is listed in the conversation so the \
             user can open it."
        )
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["tasks"],
            "properties": {
                "tasks": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MOST_TESTS,
                    "items": {
                        "type": "object",
                        "required": ["task"],
                        "properties": {
                            "task": {
                                "type": "string",
                                "description": "What to test, in full: the URL, the steps, and \
                                                what should happen. The tester sees only this, \
                                                not your conversation."
                            }
                        }
                    }
                }
            }
        })
    }

    async fn run(&self, input: Value, shop: &Sandbox) -> ToolOutcome {
        let catalogue = crate::llm::catalogue::catalogue().await;
        let tester = crate::llm::catalogue::browser_tester_id(
            &catalogue.options,
            crate::profile::browser_model().as_deref(),
            &caller_model(shop),
        );

        let tasks = match tests(&input, tester.as_deref()) {
            Ok(t) => t,
            Err(detail) => {
                return Refusal::BadArguments {
                    tool: self.name().to_string(),
                    detail,
                }
                .into()
            }
        };

        let Some(tool_call) = shop.tool_call() else {
            return Refusal::Refused(
                "Browser tests can only be run during a turn, and this call is not part of one."
                    .to_string(),
            )
            .into();
        };

        match crate::turn::spawn_subagents(shop.plan(), tool_call, tasks, PATIENCE).await {
            Ok(testers) => settle(&testers),
            Err(why) => Refusal::Refused(why).into(),
        }
    }
}

/// The call's outcome, once its testers have ended.
///
/// Refused when none of them had a browser: nothing was tested, and an answer
/// that reads as a test would be taken for a fault in the page.
pub(crate) fn settle(testers: &[Plan]) -> ToolOutcome {
    let mut reasons = Vec::new();
    for tester in testers {
        match tester.left_without_browser() {
            Some(none) if !none.had_one => {
                if !reasons.contains(&none.why) {
                    reasons.push(none.why);
                }
            }
            _ => return ToolOutcome::done(crate::turn::report_tests(testers, false)),
        }
    }
    if reasons.is_empty() {
        return ToolOutcome::done(crate::turn::report_tests(testers, false));
    }
    Refusal::Refused(format!(
        "The browser could not be started, so nothing was tested. This says nothing about the \
         page.\n\n{}",
        reasons.join("\n\n")
    ))
    .into()
}

/// The model the calling plan runs on, or empty if it cannot be read.
fn caller_model(shop: &Sandbox) -> String {
    crate::api::lock()
        .ok()
        .and_then(|k| k.plan(shop.plan()).map(|p| p.model.clone()))
        .unwrap_or_default()
}

/// Reads the call into subagents for `tester`, or says what was wrong.
///
/// `tester` is passed in so this can be tested without a catalogue; `None`
/// sends each test to the caller's own model.
fn tests(input: &Value, tester: Option<&str>) -> Result<Vec<SubagentTask>, String> {
    let given = input
        .get("tasks")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();

    let subagent_tasks: Vec<SubagentTask> = given
        .iter()
        .take(MOST_TESTS)
        .filter_map(|t| {
            let task = t.get("task").and_then(Value::as_str)?.trim();
            (!task.is_empty()).then(|| SubagentTask {
                task: format!("{BRIEF}\n\nTask: {task}"),
                // Any `max_turns` the caller sends is ignored; see the const.
                max_turns: BROWSER_TEST_ROUNDS,
                choice: tester.map(|id| ModelChoice::new(id, None)),
            })
        })
        .collect();

    if subagent_tasks.is_empty() {
        return Err("no `tasks` were given, so there was nothing to test".to_string());
    }
    Ok(subagent_tasks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_test_goes_to_the_tester_with_the_brief() {
        let sent = tests(
            &json!({ "tasks": [
                { "task": "Open http://127.0.0.1:3000 and click Save" },
                { "task": "  " },
                { "task": "Check the footer", "max_turns": 5 }
            ]}),
            Some("copilot/claude-haiku-4.5"),
        )
        .unwrap();

        assert_eq!(sent.len(), 2, "a blank task is dropped");
        assert!(sent[0].task.starts_with(BRIEF));
        assert!(sent[0].task.ends_with("click Save"));
        assert_eq!(
            sent[1].max_turns, BROWSER_TEST_ROUNDS,
            "a caller cannot starve it"
        );
        for e in &sent {
            assert_eq!(
                e.choice.as_ref().map(|c| c.model.as_str()),
                Some("copilot/claude-haiku-4.5")
            );
        }
    }

    #[test]
    fn with_no_cheap_model_a_test_uses_the_callers_own() {
        let sent = tests(&json!({ "tasks": [{ "task": "Look" }] }), None).unwrap();
        assert!(sent[0].choice.is_none());
    }

    /// The Reproduce station can prove a bug in the browser, and the clicking
    /// goes to a cheap model rather than the expensive one planning the work:
    /// its agent holds `browser_test`, not the raw browser tools, and the tester
    /// picked from a catalogue offering both is the cheap one.
    #[test]
    fn reproducing_in_the_browser_goes_to_a_cheaper_model() {
        use factory_core::pipeline::StageKind;
        use factory_core::ModelOption;

        let at_reproduce = StageKind::Reproduce.default_permissions();
        let names: Vec<&str> = super::super::all(at_reproduce)
            .iter()
            .map(|t| t.name())
            .collect();
        assert!(names.contains(&"browser_test"), "Reproduce can test a page");
        assert!(
            !names.contains(&"browser_click"),
            "and does not click at its own model's price"
        );

        let model = |id: &str| ModelOption {
            id: id.to_string(),
            label: id.to_string(),
            vendor: "Test".to_string(),
            context_window: 0,
            recommended: false,
            efforts: Vec::new(),
            can_act: true,
            can_see: false,
            max_output_tokens: None,
        };
        let offered = [
            model("copilot/claude-opus-4.5"),
            model("copilot/claude-haiku-4.5"),
        ];
        let tester =
            crate::llm::catalogue::browser_tester_id(&offered, None, "copilot/claude-opus-4.5");
        assert_eq!(tester.as_deref(), Some("copilot/claude-haiku-4.5"));

        let sent = tests(
            &json!({ "tasks": [{ "task": "Open http://127.0.0.1:3000, click Save, report the console error" }] }),
            tester.as_deref(),
        )
        .unwrap();
        assert_eq!(
            sent[0].choice.as_ref().map(|c| c.model.as_str()),
            Some("copilot/claude-haiku-4.5")
        );
    }

    #[test]
    fn nothing_to_test_is_refused() {
        assert!(tests(&json!({ "tasks": [] }), Some("mock")).is_err());
    }

    const STAND_IN_DIR: &str = "STAND_IN_BROWSER_DIR";
    const PARENT: &str = "plan-that-tests-a-page";

    /// Runs the named test again in a child process whose browser is a program
    /// that notes which filesystem it was started in and then exits. The child
    /// gets the folder it all happens in; the parent gets `None`.
    ///
    /// In a child because the browser is chosen by an environment variable. The
    /// program is outside the workspace, as a real Chrome is.
    fn with_a_browser_that_exits(test: &str) -> Option<std::path::PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        if let Some(dir) = std::env::var_os(STAND_IN_DIR) {
            return Some(dir.into());
        }
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("dev/testburg");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir(dir.path().join("browser")).unwrap();
        let browser = dir.path().join("browser/chrome");
        let script = format!(
            "#!/bin/sh\nreadlink /proc/self/ns/mnt >> '{}/started'\n\
             echo 'the stand-in browser gave up' >&2\nexit 1\n",
            workspace.display()
        );
        std::fs::write(&browser, script).unwrap();
        std::fs::set_permissions(&browser, PermissionsExt::from_mode(0o755)).unwrap();

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--include-ignored", "--nocapture", test])
            .env(STAND_IN_DIR, dir.path())
            .env("FACTORY_CHROME_EXECUTABLE", &browser)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        // The count too: a renamed test would otherwise pass by not running.
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        None
    }

    /// Has a plan of `isolation` call `browser_test` on one page. Its namespace,
    /// if it has one, must be up already.
    async fn test_a_page(dir: &std::path::Path, isolation: factory_core::Isolation) -> ToolOutcome {
        use factory_core::{City, CityId, CityKind, Kingdom, PlanId, Workspace};

        // Profiles are named after the helper's number, so stay clear of those a
        // factory on this machine, or another of these tests, may be using.
        let clear = 1_000_000 + u64::from(std::process::id());
        while crate::api::next_plan_number() < clear {}
        let _profile = crate::profile::testing::Profile::at(&dir.join("profile"));
        let workspace = Workspace::in_place(dir.join("dev/testburg").to_string_lossy());
        let mut kingdom = Kingdom::unopened();
        kingdom.root = dir.join("dev").to_string_lossy().into_owned();
        kingdom.cities = vec![City {
            id: CityId::new("c1"),
            name: "testburg".into(),
            path: "testburg".into(),
            kind: CityKind::Unknown,
            has_git: false,
            dirty_files: 0,
        }];
        kingdom.plans = vec![Plan::opened(
            PlanId::new(PARENT),
            CityId::new("c1"),
            "Check the page",
            &ModelChoice::new(crate::llm::mock::MODEL_ID, None),
            workspace.clone(),
            isolation,
        )];
        *crate::api::lock().unwrap() = kingdom;

        let shop = Sandbox::new(workspace)
            .for_plan(PlanId::new(PARENT))
            .walled_off_by(isolation)
            .for_tool_call("call-1");
        let input = json!({ "tasks": [{ "task": "Open http://127.0.0.1:3000 and look" }] });
        let outcome = BrowserTest.run(input, &shop).await;

        for plan in &crate::api::lock().unwrap().plans {
            let _ = std::fs::remove_dir_all(factory_browser::profile_dir(plan.id.as_str()));
        }
        outcome
    }

    /// WO-508: a helper works in its parent's namespace but has an id of its
    /// own, and everything its browser is started from must be visible there.
    #[tokio::test]
    #[ignore = "creates a real namespace; needs unshare, nsenter and user namespaces"]
    async fn a_sealed_plans_tester_starts_its_browser_inside() {
        use factory_core::{Isolation, PlanId};
        let Some(dir) = with_a_browser_that_exits(
            "tools::browser_test::tests::a_sealed_plans_tester_starts_its_browser_inside",
        ) else {
            return;
        };
        // As `start_housekeeping` does, without its sweep of the real `/tmp`.
        factory_browser::on_enter_namespace(|plan| {
            crate::namespaces::enter_prefix(&PlanId::new(plan))
        });
        let parent = PlanId::new(PARENT);
        let workspace = dir.join("dev/testburg");
        let request = crate::namespaces::Request {
            isolation: Isolation::Sealed,
            workspace: workspace.clone(),
            city_root: None,
            allowed: Vec::new(),
        };
        crate::namespaces::ensure(&parent, &request).await.unwrap();
        let mut argv = crate::namespaces::enter_prefix(&parent);
        argv.extend(["readlink", "/proc/self/ns/mnt"].map(String::from));
        let inside = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .output()
            .unwrap();

        let outcome = test_a_page(&dir, Isolation::Sealed).await;
        crate::namespaces::shutdown(&parent);

        let inside = String::from_utf8(inside.stdout).unwrap();
        assert!(inside.starts_with("mnt:["), "{inside}");
        let started = std::fs::read_to_string(workspace.join("started")).unwrap_or_default();
        assert!(
            !started.is_empty(),
            "the browser program was never started: {outcome:#?}"
        );
        assert!(
            started.lines().all(|l| l == inside.trim()),
            "started outside the sealed filesystem {inside}: {started}"
        );
    }

    /// WO-508: with no browser nothing was tested, so the caller is told that
    /// rather than given a verdict on its page.
    #[tokio::test]
    async fn a_browser_that_does_not_start_is_not_a_failed_check() {
        let Some(dir) = with_a_browser_that_exits(
            "tools::browser_test::tests::a_browser_that_does_not_start_is_not_a_failed_check",
        ) else {
            return;
        };
        let outcome = test_a_page(&dir, factory_core::Isolation::Shared).await;

        assert!(
            dir.join("dev/testburg/started").exists(),
            "the stand-in browser was not used: {outcome:#?}"
        );
        let ToolOutcome::Refused { reason } = &outcome else {
            panic!("a browser that never started was reported as a test: {outcome:#?}");
        };
        assert!(reason.contains("the stand-in browser gave up"), "{reason}");
    }

    /// Testers that had no browser are told apart from those that did, and what
    /// was checked before a browser was lost is kept.
    #[test]
    fn only_a_test_that_had_a_browser_counts_as_one() {
        use factory_core::{CityId, Isolation, PlanId, Speaker, ToolCall, Workspace};
        let parent = Plan::opened(
            PlanId::new("plan-1"),
            CityId::new("c1"),
            "Build it",
            &ModelChoice::new("mock", None),
            Workspace::in_place("/dev/testburg"),
            Isolation::Shared,
        );
        let tester = |id: &str, said: &str, outcomes: Vec<ToolOutcome>| {
            let mut plan = Plan::spawned(PlanId::new(id), &parent, "call-1", "Look");
            for (i, outcome) in outcomes.into_iter().enumerate() {
                let call = format!("s{i}");
                plan.begin_tool_call(ToolCall::started(&call, "browser_navigate", json!({})));
                plan.settle_tool_call(&call, outcome);
            }
            plan.say(Speaker::Assistant, said);
            plan
        };
        let gone = || ToolOutcome::no_browser("no such file");
        let there = || ToolOutcome::done("Navigated");
        let never = tester("plan-2", "FAIL: never", vec![gone()]);
        let worked = tester("plan-3", "PASS: worked", vec![there()]);
        let lost = tester("plan-4", "PASS: first half", vec![there(), gone()]);
        let recovered = tester("plan-5", "PASS: recovered", vec![gone(), there()]);

        let ToolOutcome::Refused { reason } = settle(&[never.clone(), never.clone()]) else {
            panic!("nothing was tested");
        };
        assert_eq!(reason.matches("no such file").count(), 1, "{reason}");
        assert!(!reason.contains("FAIL"), "{reason}");

        let ToolOutcome::Done { output, .. } = settle(&[never, worked, lost, recovered]) else {
            panic!("some of these were tested");
        };
        assert!(!output.contains("FAIL: never"), "{output}");
        assert_eq!(output.matches("Not tested:").count(), 1, "{output}");
        assert_eq!(output.matches("Not finished:").count(), 1, "{output}");
        for kept in ["PASS: worked", "PASS: first half", "PASS: recovered"] {
            assert!(output.contains(kept), "{output}");
        }
    }
}

/// Opt-in: a real Chrome in real namespaces. See `namespaces::mount::live`,
/// which is run the same way.
#[cfg(test)]
mod live {
    use super::*;

    /// A real Chrome, for a helper of each kind of plan: it opens a page only
    /// its parent's network has, and starts again after being closed and after
    /// a restart's sweep has taken its folder in `/tmp`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "launches a real browser in real namespaces; needs FACTORY_HELPER_BINARY"]
    async fn a_helpers_browser_opens_its_parents_page() {
        use factory_core::{CityId, Isolation, PlanId, Workspace};
        crate::tools::browser::teach_namespaces();
        let program = factory_browser::browser_program().expect("this test needs a Chrome");
        let program = program.canonicalize().unwrap();

        for (n, isolation) in [Isolation::Shared, Isolation::Isolated, Isolation::Sealed]
            .into_iter()
            .enumerate()
        {
            let dir = tempfile::tempdir().unwrap();
            let work = dir.path().to_path_buf();
            std::fs::write(work.join("index.html"), "<title>only in here</title>").unwrap();
            let unique = format!("{}-{n}", std::process::id());
            let parent_id = PlanId::new(format!("plan-with-a-page-{unique}"));
            let helper = PlanId::new(format!("plan-helper-{unique}"));
            let parent = Plan::opened(
                parent_id.clone(),
                CityId::new("c1"),
                "Build it",
                &ModelChoice::new("mock", None),
                Workspace::in_place(work.to_string_lossy()),
                isolation,
            );
            let spawned = Plan::spawned(helper.clone(), &parent, "call-1", "Look");
            crate::api::lock().unwrap().plans.extend([parent, spawned]);
            if isolation != Isolation::Shared {
                let request = crate::namespaces::Request {
                    isolation,
                    workspace: work.clone(),
                    city_root: None,
                    allowed: Vec::new(),
                };
                crate::namespaces::ensure(&parent_id, &request)
                    .await
                    .unwrap();
            }
            let inside = |script: &str| {
                let mut argv = crate::namespaces::enter_prefix(&parent_id);
                argv.extend(["sh", "-c", script].map(String::from));
                let mut command = std::process::Command::new(&argv[0]);
                command.args(&argv[1..]);
                command
            };
            let port = 18_500 + n;
            let mut server = inside(&format!(
                "exec python3 -m http.server {port} --bind 127.0.0.1 -d '{}'",
                work.display()
            ))
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;

            let profile = factory_browser::profile_dir(helper.as_str());
            let patience = std::time::Duration::from_secs(20);
            let browsers = crate::tools::browser::browsers();
            for launch in ["first", "after closing", "after a sweep"] {
                let url = format!("http://127.0.0.1:{port}/");
                let opened = browsers.navigate(helper.as_str(), &url, patience).await;
                assert!(opened.is_ok(), "{isolation:?}, {launch}: {opened:?}");
                let title = browsers
                    .evaluate(helper.as_str(), "document.title", false, patience)
                    .await
                    .unwrap();
                assert!(title.contains("only in here"), "{isolation:?}: {title}");
                let private = !profile.join("Default").exists();
                assert_eq!(private, isolation.is_sealed(), "{isolation:?}, {launch}");
                browsers.close(helper.as_str()).await;
                assert!(!profile.exists(), "{isolation:?}, {launch}");
                let left = inside(&format!("ls -d '{}'", profile.display()));
                let left = { left }.output().unwrap();
                assert!(!left.status.success(), "its profile was left inside");
                if launch == "after closing" {
                    // What `sweep_orphans` does to a profile nobody owns.
                    let _ = std::fs::remove_dir_all(&profile);
                }
            }

            if isolation.is_sealed() {
                let folder = program.parent().unwrap().display().to_string();
                let write = format!(
                    "mount -o remount,rw '{folder}'; mount -o remount,bind,rw '{folder}'; \
                     touch '{folder}/changed'"
                );
                assert!(!inside(&write).output().unwrap().status.success());
                assert!(!program.with_file_name("changed").exists());
            }
            let _ = server.kill();
            let _ = server.wait();
            crate::namespaces::shutdown(&parent_id);
        }
    }
}
