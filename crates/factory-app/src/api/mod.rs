//! Server functions: the typed bridge between browser and server.
//!
//! Leptos `#[server]` functions compile to a real HTTP call on the client and
//! a direct invocation on the server, sharing one signature. That is the main
//! reason this project is Rust on both ends — there is no hand-written client,
//! no schema to keep in sync, and a domain type change breaks the build rather
//! than failing at runtime.

use factory_core::{Disposition, Kingdom, ModelCatalogue, ModelChoice, Plan, WorkspaceMode};
#[cfg(feature = "ssr")]
use factory_core::{NoteKind, PlanId};
use leptos::prelude::*;

mod finish;
mod notes;
mod open;
mod plans;
mod preferences;
mod resources;
mod review;
#[cfg(feature = "ssr")]
mod state;
mod turns;

pub use finish::*;
pub use notes::*;
pub use open::*;
pub use plans::*;
pub use preferences::*;
pub use resources::*;
pub use review::*;
#[cfg(feature = "ssr")]
pub use state::*;
pub use turns::*;

#[cfg(all(test, feature = "ssr"))]
pub(crate) mod tests {
    use super::*;
    use factory_core::Isolation;
    use std::path::PathBuf;

    /// Containment must survive traversal, not merely prefix-matching.
    ///
    /// This is the wall that keeps a session working on Kingdom IDE from
    /// opening the user's real projects -- and, once plans have hands, the wall
    /// that keeps an agent's first destructive command inside the proving
    /// grounds. The `..` case is the one that matters: a check written as a
    /// `starts_with` on the strings as typed would happily admit
    /// `<sandbox>/../../dev`, which is both a prefix match and completely
    /// outside the sandbox.
    #[test]
    fn the_sandbox_cannot_be_walked_out_of() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("kingdom-sandbox-{unique}"));
        let sandbox = base.join("realms");
        let fixture = sandbox.join("kingdom-mirror");
        let outside = base.join("real-work");
        std::fs::create_dir_all(&fixture).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        assert!(
            within_sandbox(&sandbox, &fixture).is_ok(),
            "a realm inside the sandbox must be openable"
        );

        assert!(
            within_sandbox(&sandbox, &outside).is_err(),
            "a folder outside the sandbox must be refused"
        );

        // Lexically inside, actually outside.
        let traversal: PathBuf = sandbox.join("..").join("real-work");
        assert!(
            within_sandbox(&sandbox, &traversal).is_err(),
            "a path that walks out with .. must be refused, not prefix-matched"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Only live, non-subagent plans are counted as holding a well.
    ///
    /// Both filters guard a real leak. A **settled** plan's worktree is gone,
    /// so a merged plan left in the count would pin a database open forever. A
    /// **subagent** is worse: `finish_plan` refuses to finish one, so nothing
    /// would ever take it back out of the count -- and it needs no claim of its
    /// own, because it works in its parent's worktree and reaches the well
    /// through the parent's.
    ///
    /// `Failed` deliberately counts as live: it can be retried and its
    /// workspace is still there.
    /// A stage that reports rather than proposes leaves its draft on disk;
    /// the work order page and a review read it through `draft_workspace`.
    #[test]
    fn a_plans_unproposed_draft_is_found_in_its_workspace() {
        use factory_core::{CityId, ModelChoice, PlanId, Workspace};

        let dir = tempfile::tempdir().unwrap();
        let mut kingdom = Kingdom::unopened();
        kingdom.root = dir.path().to_string_lossy().into_owned();
        kingdom.plans.push(Plan::opened(
            PlanId::new("p1"),
            CityId::new("c1"),
            "A request",
            &ModelChoice::new("mock", None),
            Workspace::in_place("wt"),
            Isolation::Shared,
        ));

        let found = |k: &Kingdom| {
            draft_workspace(k, &PlanId::new("p1"))
                .and_then(|w| crate::tools::propose_plan::draft_body(&w))
        };
        assert_eq!(found(&kingdom), None, "no draft yet");

        let path = dir
            .path()
            .join("wt")
            .join(crate::tools::propose_plan::DRAFT);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "# The plan").unwrap();
        assert_eq!(found(&kingdom).as_deref(), Some("# The plan"));
        assert!(draft_workspace(&kingdom, &PlanId::new("gone")).is_none());
    }

    #[test]
    fn only_live_agents_are_counted_as_drawing_from_a_well() {
        use factory_core::{
            City, CityId, CityKind, ModelChoice, Outcome, PlanId, PlanStatus, SpawnedBy, Workspace,
        };

        let mut kingdom = Kingdom::unopened();
        kingdom.root = "/dev".to_string();
        kingdom.cities = vec![City {
            id: CityId::new("c1"),
            name: "testburg".into(),
            path: "testburg".into(),
            kind: CityKind::Rust,
            file_count: 1,
            has_git: true,
            dirty_files: 0,
            structure: None,
        }];

        let of = |id: &str| {
            Plan::opened(
                PlanId::new(id),
                CityId::new("c1"),
                "A request",
                &ModelChoice::new("mock", None),
                Workspace::in_place("/dev/testburg"),
                Isolation::Shared,
            )
        };

        let working = of("plan-working");

        let mut failed = of("plan-failed");
        failed.status = PlanStatus::Failed;

        let mut merged = of("plan-merged");
        merged.settle(Outcome::Merged {
            commit: "0000000".into(),
            into: "main".into(),
        });

        let mut helper_plan = of("plan-subagent");
        helper_plan.spawned_by = Some(SpawnedBy {
            parent: working.id.clone(),
            tool_call: "call-1".to_string(),
        });

        kingdom.plans = vec![working, failed, merged, helper_plan];

        let drawing: Vec<String> = agents_drawing(&kingdom)
            .into_iter()
            .map(|(plan, _)| plan.to_string())
            .collect();

        assert_eq!(
            drawing,
            vec!["plan-working".to_string(), "plan-failed".to_string()],
            "a settled plan and a subagent must not hold a well open"
        );
    }

    /// Two agents in one city are two drawers of one well.
    ///
    /// The reference count has to be restored at its true depth, or the first
    /// plan to finish would stop a database the other four are still using.
    /// Both entries name the same city root, which is what `services::reconcile`
    /// groups on to raise the well exactly **once**.
    #[test]
    fn two_agents_in_one_city_both_hold_its_well() {
        use factory_core::{City, CityId, CityKind, ModelChoice, PlanId, Workspace};

        let mut kingdom = Kingdom::unopened();
        kingdom.root = "/dev".to_string();
        kingdom.cities = vec![City {
            id: CityId::new("c1"),
            name: "shopfront".into(),
            path: "shopfront".into(),
            kind: CityKind::Node,
            file_count: 1,
            has_git: true,
            dirty_files: 0,
            structure: None,
        }];
        kingdom.plans = ["plan-1", "plan-2"]
            .into_iter()
            .map(|id| {
                Plan::opened(
                    PlanId::new(id),
                    CityId::new("c1"),
                    "A request",
                    &ModelChoice::new("mock", None),
                    Workspace::in_place("/dev/shopfront"),
                    Isolation::Shared,
                )
            })
            .collect();

        let drawing = agents_drawing(&kingdom);
        assert_eq!(drawing.len(), 2, "both agents are counted");

        let roots: std::collections::HashSet<_> =
            drawing.iter().map(|(_, root)| root.clone()).collect();
        assert_eq!(
            roots.len(),
            1,
            "one city, so one scope to raise however many agents are in it"
        );
        assert_eq!(
            roots.into_iter().next().unwrap(),
            PathBuf::from("/dev/shopfront")
        );
    }

    /// A starter plan's workspace is relative to the kingdom root, and
    /// everything that opens a workspace assumes it is absolute.
    ///
    /// The gap is `sample::starter_plans`, which builds a `Workspace` out of
    /// `City::path` -- documented as relative -- and hands it to a field
    /// documented as absolute. The review drawer was the first thing to open
    /// that directory and find nothing there. Pinned because the fix is one
    /// call at one boundary, and losing it makes every placeholder plan report
    /// its workspace as missing.
    #[test]
    fn a_relative_workspace_is_put_back_on_the_disk() {
        use factory_core::Workspace;

        let relative = Workspace::in_place("almanac");
        assert_eq!(
            grounded("/realms/kingdom-mirror", &relative).path,
            "/realms/kingdom-mirror/almanac"
        );

        // A real plan's workspace already says where it is, and must be left
        // exactly as it stands -- joining a root onto it would corrupt it.
        let absolute = Workspace::in_place("/dev/testburg/.kingdom/abc");
        assert_eq!(grounded("/dev", &absolute), absolute);
    }

    /// `kingdom_to_browser` fits every plan while already holding the guard
    /// its own caller (`get_kingdom`) took -- it must resolve each plan's city
    /// through the kingdom it was handed, not by taking the lock a second
    /// time. A caller that got this wrong would deadlock the server while
    /// still holding the lock, exactly as `events::publishing_while_the_
    /// kingdom_is_held_does_not_deadlock` exists to catch for the per-plan
    /// path.
    ///
    /// Run on its own thread with a deadline, so a reintroduced deadlock is a
    /// failing test rather than a suite that never finishes.
    #[test]
    fn fitting_a_whole_kingdom_while_it_is_held_does_not_deadlock() {
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let kingdom = lock().expect("the kingdom locks");
            let _ = kingdom_to_browser(&kingdom);
            let _ = done.send(());
        });

        assert!(
            finished
                .recv_timeout(std::time::Duration::from_secs(10))
                .is_ok(),
            "fitting a whole kingdom while its own lock is held must return -- a \
             second lock from inside it deadlocks the whole server"
        );
    }

    /// The review drawer's diff routes are places an outsider names a path and
    /// the server opens it, so they are held to the same wall as the artifact
    /// route. Every one calls `within_workspace` and none has a resolver of its
    /// own, which is the property this pins.
    ///
    /// The refusal is what matters: a path that walks out of the workspace must
    /// be turned away *before* git or the filesystem is reached, because
    /// `git show` and `std::fs::read` will each happily take a file the user
    /// never meant to name. Tested through the predicate
    /// rather than through the server functions, which need a scanned kingdom
    /// and the process-global lock to reach -- the same split the sandbox test
    /// above uses.
    #[test]
    fn a_file_cannot_be_asked_for_outside_the_workspace() {
        use factory_core::Workspace;

        let workspace = Workspace::in_place("/dev/testburg");

        assert_eq!(
            within_workspace(&workspace, "src/main.rs").unwrap(),
            "src/main.rs",
            "an ordinary path passes through as the workspace-relative form"
        );
        assert_eq!(
            within_workspace(&workspace, "/dev/testburg/src/main.rs").unwrap(),
            "src/main.rs",
            "an absolute path already inside is relativised rather than refused"
        );

        assert!(
            within_workspace(&workspace, "../../etc/passwd").is_err(),
            "a path that walks out with .. must be refused"
        );
        assert!(
            within_workspace(&workspace, "/etc/passwd").is_err(),
            "an absolute path outside must be refused"
        );
        assert!(
            within_workspace(&workspace, "").is_err(),
            "the workspace root is not a file to read or diff"
        );
        // Lexically inside, actually outside -- the case a `starts_with` on the
        // strings as typed would admit.
        assert!(
            within_workspace(&workspace, "src/../../etc/passwd").is_err(),
            "a path that walks out mid-way must be refused, not prefix-matched"
        );
    }

    /// Every path-taking route goes through the one predicate.
    ///
    /// The test above pins what the predicate *decides*; this pins that nothing
    /// decides it privately. It is a source check rather than a behavioural one
    /// because the failure it guards against is a future route resolving a path
    /// itself -- which no amount of exercising the existing routes would catch.
    #[test]
    fn every_route_that_opens_a_named_file_resolves_it_through_one_predicate() {
        let source = include_str!("review.rs");

        for route in ["pub async fn plan_diff(", "pub async fn plan_diff_context("] {
            let start = source
                .find(route)
                .unwrap_or_else(|| panic!("{route} has been renamed; this test must follow it"));
            // To the end of that function: the next item at column zero.
            let body = &source[start..];
            let end = body.find("\n}\n").unwrap_or(body.len());
            assert!(
                body[..end].contains("within_workspace("),
                "{route} must resolve its path through within_workspace, not privately"
            );
        }
    }

    /// The prompt viewer must show what the model is actually given.
    ///
    /// Its whole value is diagnostic: a viewer rendering a second, similar
    /// prompt would answer "why did it do that?" with a text nothing was ever
    /// told. This pins the two facts that make it the real one -- it is built
    /// from the plan's own workspace, and it moves with the plan's permissions.
    ///
    /// One test rather than three because they share the process-global
    /// kingdom, which the server function reaches through `lock()`: separate
    /// tests would race each other for it.
    /// Serialises the tests that reach the process-global kingdom through
    /// `lock()`: each replaces its plans wholesale, so two at once would race.
    pub(crate) static GLOBAL_KINGDOM: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// `draft_plan` must answer once the turn has *started*, not once it ends.
    ///
    /// Awaiting the whole turn held the request open for minutes, and a
    /// browser allows only six HTTP/1.1 connections to one origin: six working
    /// plans took every slot and froze every other click in the app with the
    /// CPU idle. The turn's progress reaches the browser over the watch socket,
    /// so nothing needs the request to stay open.
    #[tokio::test]
    async fn drafting_answers_while_the_turn_is_still_running() {
        use factory_core::{City, CityId, CityKind, ModelChoice, PlanId, Workspace};

        let _gate = GLOBAL_KINGDOM.lock().await;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("kingdom-draft-{unique}"));
        let city_path = root.join("slowburg");
        std::fs::create_dir_all(&city_path).unwrap();

        let city = City {
            id: CityId::new("c1"),
            name: "slowburg".into(),
            path: "slowburg".into(),
            kind: CityKind::Rust,
            file_count: 1,
            has_git: false,
            dirty_files: 0,
            structure: None,
        };
        // The mock's slow scenario sleeps three seconds before it answers.
        let mut plan = Plan::opened(
            PlanId::new("plan-slow"),
            CityId::new("c1"),
            "Take your time [[scenario:slow]]",
            &ModelChoice::new("mock", None),
            Workspace::in_place(city_path.to_string_lossy()),
            Isolation::Shared,
        );
        plan.permissions = factory_core::Permissions::Propose;
        {
            let mut kingdom = lock().unwrap();
            kingdom.name = "proving".into();
            kingdom.root = root.to_string_lossy().to_string();
            kingdom.cities = vec![city];
            kingdom.plans = vec![plan];
        }

        let started = std::time::Instant::now();
        let answered = draft_plan("plan-slow".into()).await.unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "draft_plan waited {:?} -- it is holding the request open for the turn",
            started.elapsed()
        );
        assert!(
            answered.is_busy(),
            "the plan comes back marked busy, mid-turn"
        );

        // The turn still finishes on its own, unwatched by any request.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let busy = snapshot(&PlanId::new("plan-slow")).is_some_and(|p| p.is_busy());
            if !busy {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the turn never finished"
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn the_prompt_shown_is_the_prompt_sent() {
        let _gate = GLOBAL_KINGDOM.lock().await;
        use factory_core::{City, CityId, CityKind, ModelChoice, PlanId, Workspace};

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("kingdom-briefing-{unique}"));
        let city_path = root.join("testburg");
        std::fs::create_dir_all(&city_path).unwrap();

        let city = City {
            id: CityId::new("c1"),
            name: "testburg".into(),
            path: "testburg".into(),
            kind: CityKind::Rust,
            file_count: 1,
            has_git: false,
            dirty_files: 0,
            structure: None,
        };
        let mut plan = Plan::opened(
            PlanId::new("plan-briefing"),
            CityId::new("c1"),
            "Read the tests",
            &ModelChoice::new("mock", None),
            Workspace::in_place(city_path.to_string_lossy()),
            Isolation::Shared,
        );
        plan.permissions = factory_core::Permissions::Propose;

        {
            let mut kingdom = lock().unwrap();
            kingdom.name = "proving".into();
            kingdom.root = root.to_string_lossy().to_string();
            kingdom.cities = vec![city];
            kingdom.plans = vec![plan.clone()];
        }

        let proposing = plan_briefing("plan-briefing".into()).await.unwrap();
        assert!(
            proposing.contains(&city_path.to_string_lossy().to_string()),
            "the prompt must name the workspace the plan actually holds"
        );

        {
            let mut kingdom = lock().unwrap();
            plan.permissions = factory_core::Permissions::Full;
            kingdom.insert(plan);
        }
        let working = plan_briefing("plan-briefing".into()).await.unwrap();

        assert_ne!(
            proposing, working,
            "a plan that has gained its hands must not be shown a counsellor's \
             remit -- the widened permissions are the thing a reader opens this \
             to check"
        );

        assert!(
            plan_briefing("plan-nowhere".into()).await.is_err(),
            "an unknown plan is an error, not an empty prompt"
        );

        // A plan working in a **worktree** is still told about its project's
        // shared resources.
        //
        // The bug this pins was found by reading a real plan's prompt in a
        // browser: `assemble` was handed `CityBrief::path`, which is the
        // plan's workspace, and a shared resource is filed under the *city's*
        // key -- so the block came out empty and the agent was never told its
        // database existed. Survivable while `$MONGODB_URI` was also set;
        // since the prompt became the only channel, it is the whole feature
        // silently missing.
        crate::services::pretend_a_well_is_running(
            &PlanId::new("plan-briefing"),
            &city_path,
            27017,
        );
        let worktree = city_path.join(".kingdom").join("some-plan-id");
        std::fs::create_dir_all(&worktree).unwrap();
        {
            let mut kingdom = lock().unwrap();
            let mut in_a_worktree = kingdom.plan(&PlanId::new("plan-briefing")).unwrap().clone();
            in_a_worktree.workspace = Workspace::in_place(worktree.to_string_lossy());
            kingdom.insert(in_a_worktree);
        }

        let briefed = plan_briefing("plan-briefing".into()).await.unwrap();
        assert!(
            briefed.contains("27017"),
            "a plan in a worktree must still be told where its project's \
             database is -- the prompt is the only place it is said: {briefed}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A kingdom is opened many times; its model is fabricated once.
    ///
    /// Without this the second open would seat a fresh model *over* the stored
    /// one -- the user's real replies to a sample plan sitting beside a
    /// pristine copy of the same plan, multiplying on every restart. The
    /// opening model exists to give a new kingdom something to show, and a
    /// kingdom with records is not new.
    #[test]
    fn starter_plans_are_seeded_only_over_an_empty_store() {
        use factory_core::{CityId, ModelChoice, PlanId, Workspace};

        fn starter_plans(_: &[factory_core::City]) -> Vec<Plan> {
            vec![Plan::opened(
                PlanId::new("plan-fabricated"),
                CityId::new("c1"),
                "A fabricated request",
                &ModelChoice::new("mock", None),
                Workspace::in_place("/dev/testburg"),
                Isolation::Shared,
            )]
        }

        let seated = seed_starter_plans(Vec::new(), &[], starter_plans);
        assert_eq!(
            seated.len(),
            1,
            "a kingdom with no records gets an opening agent"
        );

        let recorded = vec![Plan::opened(
            PlanId::new("plan-1"),
            CityId::new("c1"),
            "The user's own request",
            &ModelChoice::new("mock", None),
            Workspace::in_place("/dev/testburg"),
            Isolation::Shared,
        )];
        assert_eq!(
            seed_starter_plans(recorded.clone(), &[], starter_plans),
            recorded,
            "a kingdom with records keeps them, and gets no second agent"
        );
    }

    /// A real folder never gets placeholder work orders: they named real
    /// projects ("The Great Refactoring of agent-dev-container") and came back
    /// on every open after being deleted.
    #[tokio::test]
    async fn a_real_folder_opens_with_no_fabricated_plans() {
        let _gate = GLOBAL_KINGDOM.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let _profile = crate::profile::testing::Profile::at(&dir.path().join("profile"));
        let root = dir.path().join("dev");
        std::fs::create_dir_all(root.join("shopfront")).unwrap();

        let kingdom = assemble(&root, None).unwrap();
        assert_eq!(kingdom.cities.len(), 1, "the project is still found");
        assert!(kingdom.plans.is_empty(), "no plans were fabricated");
        assert!(
            crate::store::load(&root).is_empty(),
            "and none were recorded to come back on the next open"
        );
    }

    /// Opening a proving ground must not replace the real folder boot
    /// reopens: one rehearsal under `FACTORY_REALM` otherwise sent every
    /// ordinary start afterwards back to the fake factory.
    #[tokio::test]
    async fn a_proving_ground_is_not_remembered_as_the_folder_to_reopen() {
        let _gate = GLOBAL_KINGDOM.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let _profile = crate::profile::testing::Profile::at(&dir.path().join("profile"));

        let real = dir.path().join("dev");
        std::fs::create_dir_all(real.join("shopfront")).unwrap();
        assemble(&real, None).unwrap();
        let remembered = crate::profile::last_kingdom();
        assert_eq!(remembered, Some(real.canonicalize().unwrap()));

        let fake = dir.path().join("realm");
        std::fs::create_dir_all(fake.join("shopfront")).unwrap();
        std::fs::write(fake.join(crate::mock::MARKER), "").unwrap();
        assert!(assemble(&fake, None).unwrap().sandbox);
        assert_eq!(
            crate::profile::last_kingdom(),
            remembered,
            "the real folder is still the one boot reopens"
        );
    }

    /// Speaking to a plan must be able to rescue a wedged one.
    ///
    /// `draft_plan` refuses to start a turn while `is_busy()`, and the
    /// conversation disables the composer while the plan is `Drafting` -- so a
    /// `working_on` left behind by a turn that died mid-flight locks the plan
    /// out of both doors at once. This is the state three real plans were found
    /// in on disk, and before the clear in `say` the only cure was restarting
    /// the server so `store::reconcile` could run.
    ///
    /// Pinned on `Plan` rather than through the `say` server function, which
    /// needs the process-global kingdom lock to reach: what matters is that the
    /// mark is gone and the plan is startable again.
    #[test]
    fn speaking_to_a_wedged_plan_makes_it_startable_again() {
        use factory_core::{CityId, ModelChoice, PlanId, Speaker, Workspace};

        let mut plan = Plan::opened(
            PlanId::new("plan-wedged"),
            CityId::new("c1"),
            "A request whose turn died",
            &ModelChoice::new("mock", None),
            Workspace::in_place("/dev/testburg"),
            Isolation::Shared,
        );

        // Exactly what a turn killed mid-flight leaves behind.
        plan.status = factory_core::PlanStatus::Drafting;
        plan.working_on = Some("bash: cargo build".to_string());
        assert!(plan.is_busy(), "the fixture must start out wedged");

        // What `say` does to it.
        plan.status = factory_core::PlanStatus::Drafting;
        plan.working_on = None;
        plan.say(Speaker::User, "try again");

        assert!(
            !plan.is_busy(),
            "a plan the user has just spoken to must not still look busy, or \
             `draft_plan` will refuse to start it"
        );
    }

    /// The user's notes reach the agent as one review, each against its own quote.
    ///
    /// The pairing is the whole payload. A request that let a note drift from the
    /// text it answers gives the model an objection with no target -- and the
    /// failure would be silent, because a plausible revision of the wrong
    /// paragraph looks exactly like work.
    #[test]
    fn notes_reach_the_agent_as_one_review_beside_what_they_answer() {
        use factory_core::ProposalNote;

        let note = |line: usize, quote: &str, body: &str| ProposalNote {
            id: format!("n{line}"),
            line,
            quote: quote.to_string(),
            body: body.to_string(),
            at: None,
        };

        let review = notes_as_prompt(&[
            note(1, "## The domain", "This should not touch `Plan::approve`."),
            note(9, "- `annotate(line, quote, body)`", "Why an Option?"),
        ]);

        assert!(
            review.contains("> ## The domain\n\nThis should not touch `Plan::approve`."),
            "each note follows the text it is against: {review}"
        );
        assert!(
            review.contains("> - `annotate(line, quote, body)`\n\nWhy an Option?"),
            "{review}"
        );
        assert!(
            review.starts_with("I have read the plan and written notes"),
            "the notes arrive as one review, not as five separate remarks: {review}"
        );

        // A wrapped quote is prefixed on every line. With only the first
        // prefixed, the quote reads as ending after one line and the rest reads
        // as the user speaking -- which is the model's cue to act on it.
        let wrapped = notes_as_prompt(&[note(3, "One line.\nAnd its second.", "Shorten this.")]);
        assert!(
            wrapped.contains("> One line.\n> And its second.\n"),
            "{wrapped}"
        );
        assert!(
            wrapped.starts_with("I have read the plan and written a note"),
            "one note is not addressed in the plural: {wrapped}"
        );
    }

    /// A note is not something the user has said until he sends it.
    ///
    /// The same exclusion `queued` has, and for the same reason: `Plan::turns`
    /// is the one door between a plan's log and a model, so a half-written note
    /// reaching it would put the user's private second thoughts to the agent
    /// while he was still deciding whether to make them.
    #[test]
    fn a_note_is_not_a_turn_until_it_is_sent() {
        let mut plan = a_plan();
        plan.status = factory_core::PlanStatus::AwaitingReview;
        plan.permissions = factory_core::Permissions::Propose;
        plan.propose("A plan", "# A plan\n\nDo the thing.");

        let before = plan.turns().count();
        plan.annotate(3, "Do the thing.", "Which thing?")
            .expect("a standing proposal can be annotated");

        assert_eq!(
            plan.turns().count(),
            before,
            "a note in the margin is not yet addressed to anyone"
        );
        assert!(
            !plan
                .turns()
                .any(|t| matches!(&t, factory_core::Turn::Message(m)
                if m.body.contains("Which thing?"))),
            "the note's text must not reach a model before it is sent"
        );

        // Sent, by the path `send_notes` takes: drained, composed, received.
        let notes = plan.take_notes();
        receive(&mut plan, notes_as_prompt(&notes), false);

        assert!(
            plan.turns()
                .any(|t| matches!(&t, factory_core::Turn::Message(m)
                if m.body.contains("Which thing?"))),
            "once sent, it is an ordinary thing the user said"
        );
    }

    /// A review of code reaches the agent as one request, grouped by file, each
    /// note standing beside the line it answers.
    ///
    /// The pairing is the whole payload, exactly as it is for marginal notes:
    /// an objection separated from its line is one the model has to guess the
    /// target of, and a plausible edit to the wrong line looks exactly like
    /// work.
    #[test]
    fn a_code_review_reaches_the_agent_grouped_by_file_and_ordered_by_line() {
        use factory_core::{NoteSide, ReviewNote};

        let note = |path: &str, line: u32, side, quote: &str, body: &str| ReviewNote {
            id: format!("{path}-{line}"),
            path: path.to_string(),
            line,
            side,
            quote: quote.to_string(),
            body: body.to_string(),
            at: None,
        };

        let review = file_notes_as_prompt(&[
            note(
                "src/lex.rs",
                42,
                NoteSide::Working,
                "let n = i + 1;",
                "This is the off-by-one.",
            ),
            note(
                "src/main.rs",
                7,
                NoteSide::Working,
                "run();",
                "Handle the error.",
            ),
            // Deliberately out of order and on an already-seen file: the
            // grouping has to gather it and the sort has to place it.
            note(
                "src/lex.rs",
                9,
                NoteSide::Working,
                "use std::io;",
                "Unused.",
            ),
        ]);

        assert!(
            review.starts_with("I have read the code and written notes"),
            "a review arrives as one review, not as three separate remarks: {review}"
        );

        // Grouped: one heading per file, in the order he first wrote against
        // them.
        let lex = review.find("## src/lex.rs").expect("a heading per file");
        let main = review.find("## src/main.rs").expect("a heading per file");
        assert!(lex < main, "files keep the order he read them in: {review}");
        assert_eq!(
            review.matches("## src/lex.rs").count(),
            1,
            "two notes on one file share one heading: {review}"
        );

        // Ordered within a file, so the model reads it the way it will edit it.
        let nine = review.find("Line 9:").expect("line 9 is reported");
        let forty_two = review.find("Line 42:").expect("line 42 is reported");
        assert!(nine < forty_two, "lines ascend within a file: {review}");
        assert!(
            nine > lex && forty_two < main,
            "both sit under their own file"
        );

        // Each note stands beside the line it answers.
        assert!(
            review.contains("> let n = i + 1;\n\nThis is the off-by-one."),
            "{review}"
        );
    }

    /// The two shapes that would otherwise be read as something the user said.
    ///
    /// A wrapped quote with only its first line prefixed reads as the quote
    /// ending and the user speaking -- which is the model's cue to *act* on the
    /// code rather than to read it. And a note on a blank line has no lines to
    /// iterate at all, so the quote would vanish and the note would arrive about
    /// nothing.
    #[test]
    fn a_quoted_line_cannot_be_mistaken_for_the_kings_own_words() {
        use factory_core::{NoteSide, ReviewNote};

        let note = |line: u32, side, quote: &str| ReviewNote {
            id: "n".into(),
            path: "src/lex.rs".into(),
            line,
            side,
            quote: quote.to_string(),
            body: "Fix this.".into(),
            at: None,
        };

        let wrapped = file_notes_as_prompt(&[note(
            3,
            NoteSide::Working,
            "fn long_signature(\n    a: usize,",
        )]);
        assert!(
            wrapped.contains("> fn long_signature(\n>     a: usize,\n"),
            "{wrapped}"
        );
        assert!(
            wrapped.starts_with("I have read the code and written a note"),
            "one note is not addressed in the plural: {wrapped}"
        );

        let blank = file_notes_as_prompt(&[note(3, NoteSide::Working, "")]);
        assert!(
            blank.contains("> (blank line)"),
            "a note on a blank line still says what it is against: {blank}"
        );

        // A note on the old side of a diff says which version it is about. A
        // bare line number would point the agent at whatever now occupies that
        // position in the file.
        let deleted = file_notes_as_prompt(&[note(88, NoteSide::Base, "self.cleanup();")]);
        assert!(
            deleted.contains("Line 88, in the version before your changes:"),
            "{deleted}"
        );
    }

    /// A review is not something the user has said until he sends it, and
    /// sending it takes the path every other message takes.
    #[test]
    fn a_code_review_is_not_a_turn_until_it_is_sent() {
        use factory_core::NoteSide;

        let mut plan = a_plan();
        plan.annotate_file(
            "src/lex.rs",
            42,
            NoteSide::Working,
            "let n = i + 1;",
            "This is the off-by-one.",
        )
        .expect("a plan in play can be annotated");

        assert!(
            !plan
                .turns()
                .any(|t| matches!(&t, factory_core::Turn::Message(m)
                if m.body.contains("off-by-one"))),
            "the note's text must not reach a model before it is sent"
        );

        // Sent, by the path `send_file_notes` takes: drained, composed,
        // received.
        let notes = plan.take_review_notes();
        receive(&mut plan, file_notes_as_prompt(&notes), false);

        assert!(
            plan.turns()
                .any(|t| matches!(&t, factory_core::Turn::Message(m)
                if m.body.contains("off-by-one"))),
            "once sent, it is an ordinary thing the user said"
        );
    }

    /// A plan is filed once, whichever way it ends.
    ///
    /// The two moments a plan can be filed -- approval, and merge or archive --
    /// meeting in the one outcome that matters: exactly one document, holding
    /// what the user agreed to. Approving and then merging must not file twice,
    /// and a plan that ends without ever being approved must still be filed.
    ///
    /// Tested through `store::file_plan` in the order `api` calls it, rather
    /// than through `finish_plan` itself, which needs a git repository, a
    /// scanned kingdom and a process-global lock to reach -- the same reason
    /// the subagent guard above is tested through its predicate. What the git
    /// work does to the draft is pinned in `worktree.rs`.
    #[test]
    fn a_plan_is_filed_once_however_it_ends() {
        use crate::profile::testing::Profile;
        use factory_core::PlanId;

        let dir = tempfile::tempdir().unwrap();
        let _profile = Profile::at(&dir.path().join("profile"));
        let root = dir.path().join("dev");
        std::fs::create_dir_all(&root).unwrap();

        // Approved, then merged: the user's terms are filed at the grant, and
        // finishing finds the document already there. The draft has moved on in
        // between, because after approval the agent may rewrite it freely.
        let mut approved = a_plan();
        approved.propose("The terms", "# The terms\n\nAs agreed.");
        assert!(approved.approve());

        crate::store::file_plan(&root, &approved, "# The terms\n\nAs agreed.\n").unwrap();
        let path =
            crate::store::file_plan(&root, &approved, "# Drifted\n\nSomething else.\n").unwrap();

        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("As agreed."), "{body}");
        assert!(
            !body.contains("Something else."),
            "finishing must not overwrite what the user approved: {body}"
        );

        // Archived having never been approved: nothing filed it earlier, so
        // this is its first and only filing. Without it the plan's document
        // would be lost entirely.
        let mut abandoned = a_plan();
        abandoned.id = PlanId::new("plan-2");
        abandoned.propose("Never accepted", "# Never accepted\n\nSet aside.");

        assert!(!crate::store::filed_plan(&root, &abandoned).exists());
        let path =
            crate::store::file_plan(&root, &abandoned, "# Never accepted\n\nSet aside.\n").unwrap();
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("Set aside."),
            "a plan that ended without approval is still worth keeping"
        );

        // And a plan that never drafted files nothing, rather than an empty
        // document -- what an abandoned plan legitimately looks like.
        let mut silent = a_plan();
        silent.id = PlanId::new("plan-3");
        assert!(crate::store::file_plan(&root, &silent, "").is_err());
        assert!(!crate::store::filed_plan(&root, &silent).exists());
    }

    /// The guard with the largest blast radius in the codebase.
    ///
    /// A subagent's workspace is a clone of its parent's, so finishing one
    /// would merge the parent's half-finished work and then delete the worktree
    /// from under a plan still running in it. The conversation never offers the
    /// button -- but "the UI does not offer it" is not a guarantee, and the
    /// thing being protected is the user's real work.
    ///
    /// Tested through the guard's own predicate rather than through
    /// `finish_plan`, which needs a git repository, a scanned kingdom and a
    /// process-global lock to reach: this pins the decision, and the git work
    /// below it is `worktree.rs`'s business and already has its own tests.
    #[test]
    fn a_subagent_is_never_finished_on_its_own() {
        use factory_core::{CityId, ModelChoice, PlanId, Workspace};

        let parent = Plan::opened(
            PlanId::new("plan-1"),
            CityId::new("c1"),
            "Make the tests pass",
            &ModelChoice::new("mock", None),
            Workspace {
                mode: factory_core::WorkspaceMode::Fresh,
                path: "/dev/testburg/.kingdom/abc".into(),
                branch: Some("kingdom/make-the-tests-pass".into()),
                id: Some("abc".into()),
                base: Some("main".into()),
            },
            Isolation::Shared,
        );
        let subagent = Plan::spawned(PlanId::new("plan-2"), &parent, "call-1", "Read the tests");

        assert_eq!(
            subagent.workspace, parent.workspace,
            "a subagent works in its parent's checkout -- which is precisely why \
             finishing it would destroy work that is not its own"
        );
        assert!(
            subagent.is_subagent(),
            "the predicate `finish_plan` refuses on must hold for a sent plan"
        );
        assert!(
            !parent.is_subagent(),
            "and must not hold for the plan that sent it, or the user could \
             never finish anything"
        );
    }

    /// The network feed must never reach for the kingdom lock twice.
    ///
    /// The fault this guards is the one `events::publish_within` was split out
    /// to fix, and it is worth restating because this feed is *new code on the
    /// same path*: the kingdom's mutex is a plain [`std::sync::Mutex`], so a
    /// thread that asks for it while already holding it deadlocks -- and it
    /// deadlocks **holding the lock**, so every later request in the process
    /// hangs behind it. The server answers once and then spins forever.
    ///
    /// `kingdom_network` reads two things that live outside the kingdom (the
    /// wells, and each namespace's forwards) and one that lives inside it (a
    /// plan's city root). The rule it follows is: take the guard once, collect
    /// everything, drop it, *then* ask the outside world. This holds the lock
    /// while calling the feed to prove the feed does not want it again.
    ///
    /// Run on its own thread with a deadline, so a reintroduced deadlock is a
    /// failing test rather than a suite that never finishes.
    #[test]
    fn the_network_feed_does_not_reach_for_the_kingdom_twice() {
        let (done, finished) = std::sync::mpsc::channel();

        std::thread::spawn(move || {
            // Held for the whole call, which is the shape `api::update` is in
            // when it publishes -- the situation that actually deadlocked.
            let kingdom = lock().expect("the kingdom locks");

            // The collecting half of the feed, run under the guard. If any of
            // it asked for the lock again this would never return.
            let agents: Vec<_> = kingdom
                .plans
                .iter()
                .filter(|plan| plan.is_live() && !plan.is_subagent())
                .map(|plan| {
                    (
                        plan.id.clone(),
                        plan.title.clone(),
                        plan.city.clone(),
                        plan.isolation,
                    )
                })
                .collect();
            for (plan, _, _, _) in &agents {
                let _ = city_root_in(&kingdom, plan);
            }

            drop(kingdom);
            let _ = done.send(());
        });

        assert!(
            finished
                .recv_timeout(std::time::Duration::from_secs(10))
                .is_ok(),
            "resolving every agent's city under the kingdom lock must return -- \
             a second lock from inside this path deadlocks the whole server"
        );
    }

    pub(crate) fn a_plan() -> Plan {
        Plan::opened(
            PlanId::new("plan-1"),
            factory_core::CityId::new("c1"),
            "Fix the parser",
            &factory_core::ModelChoice::new("mock", None),
            factory_core::Workspace::in_place("/dev/testburg"),
            Isolation::Shared,
        )
    }

    pub(crate) fn said(plan: &Plan) -> Vec<&str> {
        plan.transcript
            .iter()
            .filter_map(|e| match e {
                factory_core::Entry::Message(m) => Some(m.body.as_str()),
                _ => None,
            })
            .collect()
    }

    /// While a turn is running, the user's words wait rather than landing in a
    /// conversation the model is already halfway through reading.
    #[test]
    fn words_spoken_over_a_running_turn_are_queued() {
        let mut plan = a_plan();
        plan.working_on = Some("bash: cargo test".into());
        let before = plan.transcript.len();

        receive(&mut plan, "also check the tests".into(), true);

        assert_eq!(
            plan.transcript.len(),
            before,
            "the log must not gain an entry the running turn did not put there"
        );
        assert_eq!(plan.queued.len(), 1);
        assert!(
            plan.is_busy(),
            "queuing must leave the busy mark alone -- the turn holding it is \
             still running, and clearing it would let a second turn start"
        );
    }

    /// The regression the `is_running`/`is_busy` split exists to prevent.
    ///
    /// A plan whose busy mark outlived its turn -- a panic, a dropped future,
    /// a server killed mid-round -- *looks* busy and is not. If `say` decided
    /// by `is_busy()`, every message the user sent such a plan would be queued
    /// behind a turn that will never drain it, and the plan would be
    /// permanently mute. Deciding by whether a turn is genuinely running keeps
    /// speaking to it the cure it has always been.
    #[test]
    fn a_plan_wedged_by_a_dead_turn_is_still_rescued_by_speaking_to_it() {
        let mut plan = a_plan();
        plan.working_on = Some("bash: cargo test".into());

        // No turn is registered: the mark is stale.
        receive(&mut plan, "are you still there?".into(), false);

        assert!(
            !plan.is_busy(),
            "the stale mark must be cleared, or `draft_plan` keeps refusing"
        );
        assert!(
            plan.queued.is_empty(),
            "words to a wedged plan must not be queued -- nothing would drain them"
        );
        assert_eq!(plan.status, factory_core::PlanStatus::Drafting);
        assert!(said(&plan).contains(&"are you still there?"));
    }
}

/// The draft a plan's model has written at `.kingdom/draft.md` but not yet
/// put to the user, if any.
///
/// A factory stage writes a proposal or a review there and ends with
/// `report_stage` instead of `propose_plan` or `submit_review`, so the draft
/// never becomes a [`factory_core::Proposal`]. A pull-request review in progress
/// has one too. This lets the user read it anyway. An absent plan, or one with
/// no draft, is `None` rather than an error: a draft can be missing for many
/// ordinary reasons.
#[server(PlanDraft, "/api")]
pub async fn plan_draft(plan: String) -> Result<Option<String>, ServerFnError> {
    let workspace = draft_workspace(&*lock()?, &PlanId::new(plan));
    Ok(workspace.and_then(|w| crate::tools::propose_plan::draft_body(&w)))
}

/// Where [`plan_draft`] looks: the plan's workspace, grounded at the root.
#[cfg(feature = "ssr")]
fn draft_workspace(kingdom: &Kingdom, plan: &PlanId) -> Option<factory_core::Workspace> {
    let plan = kingdom.plan(plan)?;
    Some(grounded(&kingdom.root, &plan.workspace))
}
