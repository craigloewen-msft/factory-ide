//! A project on a Windows drive, driven through the factory's own code paths
//! the way WO-360 drove `C:\cDev\fun\guitar-practice-tool`.
//!
//! Each test builds a throwaway repository under the Windows `%TEMP%`, created
//! by Windows git under its own `core.autocrlf=true` (what Git for Windows
//! installs system-wide), so
//! its files are CRLF on disk and LF in the index -- exactly the state of the
//! user's own Windows checkouts.
//!
//! Ignored by default: they need WSL with Windows interop, Git for Windows and
//! a Windows Rust toolchain, which the ordinary suite must not assume. Run:
//!
//! ```text
//! cargo test -p factory-app --no-default-features --features ssr --lib windows_tests -- --ignored
//! ```

use crate::tools::{bash::Bash, patch::Patch, Sandbox, Tool};
use factory_core::{ToolOutcome, Workspace, WorkspaceMode};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The Windows `%TEMP%`, as WSL sees it.
fn windows_temp() -> PathBuf {
    let out = Command::new("cmd.exe")
        .args(["/c", "echo %TEMP%"])
        .current_dir("/mnt/c")
        .output()
        .expect("cmd.exe must run: these tests need WSL with Windows interop");
    let windows = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let out = Command::new("wslpath")
        .args(["-u", &windows])
        .output()
        .expect("wslpath");
    PathBuf::from(String::from_utf8_lossy(&out.stdout).trim())
}

/// The Windows form of a WSL path, `C:\...`.
fn windows_path(path: &Path) -> String {
    let out = Command::new("wslpath")
        .arg("-w")
        .arg(path)
        .output()
        .expect("wslpath");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Windows git, run in `dir`. Returns (succeeded, stdout + stderr).
fn git_exe(dir: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new("git.exe")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git.exe must run: these tests need Git for Windows");
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

const MAIN_RS: &str = "fn main() {\r\n    println!(\"hello\");\r\n}\r\n";

/// A Rust project on `C:`, committed by Windows git the way the user's are.
fn windows_repo() -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("factory-win-")
        .tempdir_in(windows_temp())
        .expect("a folder under the Windows %TEMP%");
    let root = dir.path();
    for args in [
        vec!["init", "-q", "-b", "main"],
        vec!["config", "user.email", "user@factory.test"],
        vec!["config", "user.name", "The user"],
    ] {
        let (ok, out) = git_exe(root, &args);
        assert!(ok, "git.exe {args:?}: {out}");
    }
    // Not set here: like the user's checkouts, it comes from Git for Windows'
    // own system config, which only Windows git reads.
    let (_, autocrlf) = git_exe(root, &["config", "--get", "core.autocrlf"]);
    assert_eq!(
        autocrlf.trim(),
        "true",
        "these tests model Git for Windows' default, core.autocrlf=true"
    );
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\r\nname = \"hello\"\r\nversion = \"0.1.0\"\r\nedition = \"2021\"\r\n",
    )
    .unwrap();
    std::fs::write(root.join("src/main.rs"), MAIN_RS).unwrap();
    std::fs::write(root.join(".gitignore"), "/target\r\n/.kingdom\r\n").unwrap();
    for args in [vec!["add", "."], vec!["commit", "-q", "-m", "first"]] {
        let (ok, out) = git_exe(root, &args);
        assert!(ok, "git.exe {args:?}: {out}");
    }
    let (_, status) = git_exe(root, &["status", "--porcelain"]);
    assert_eq!(
        status.trim(),
        "",
        "the fixture must start clean to Windows git"
    );
    crate::windows::register(root, &windows_path(root));
    dir
}

async fn fresh_worktree(root: &Path) -> Workspace {
    crate::worktree::prepare(root, &WorkspaceMode::Fresh, "windows-work")
        .await
        .expect("the factory must cut a worktree for a Windows project")
}

fn done(outcome: ToolOutcome) -> String {
    match outcome {
        ToolOutcome::Done { output, .. } => output,
        ToolOutcome::Refused { reason } => panic!("refused: {reason}"),
    }
}

/// WO-360's worktree had `gitdir: /mnt/c/...` in its `.git` file, so Windows
/// git -- and with it the user's own tools, and the Windows `cargo` that
/// reads git metadata -- refused it outright.
#[tokio::test]
#[ignore = "needs WSL, Git for Windows and a Windows Rust toolchain"]
async fn windows_project_worktree_is_one_windows_git_can_read() {
    let repo = windows_repo();
    let workspace = fresh_worktree(repo.path()).await;

    let (ok, out) = git_exe(Path::new(&workspace.path), &["status", "--porcelain"]);
    assert!(
        ok,
        "Windows git must be able to read the plan's worktree at {}:\n{out}",
        windows_path(Path::new(&workspace.path))
    );
    assert_eq!(out.trim(), "", "a fresh worktree has no changes");
}

/// The heart of WO-360: the plan's `cargo build` ran the Linux toolchain
/// against `/mnt/c` (sccache failed writing there; crates.io was unreachable
/// without the Windows cargo config; ALSA was missing). A Windows project
/// must be built by the Windows toolchain, into its per-plan target folder.
#[tokio::test]
#[ignore = "needs WSL, Git for Windows and a Windows Rust toolchain"]
async fn windows_project_builds_with_the_windows_toolchain() {
    let repo = windows_repo();
    let workspace = fresh_worktree(repo.path()).await;
    let shop = Sandbox::new(workspace.clone());

    let host = done(
        Bash.run(json!({"cmd": "rustc -vV", "wait_seconds": 60}), &shop)
            .await,
    );
    assert!(
        host.contains("host: x86_64-pc-windows-msvc"),
        "a Windows project's commands must use the Windows toolchain:\n{host}"
    );

    let built = done(
        Bash.run(json!({"cmd": "cargo build", "wait_seconds": 600}), &shop)
            .await,
    );
    assert!(
        built.contains("exit code: 0"),
        "cargo build failed:\n{built}"
    );

    let id = workspace.id.as_deref().expect("a fresh worktree has an id");
    let exe = repo
        .path()
        .join("target/plans")
        .join(id)
        .join("debug/hello.exe");
    assert!(
        exe.is_file(),
        "the build must produce a Windows executable at {}:\n{built}",
        exe.display()
    );
}

/// WO-390: each plan compiled every dependency again. The Windows Cargo must
/// take the ones the last landed plan compiled, and still build this plan's own
/// program, though its sources are older than the other's build.
#[tokio::test]
#[ignore = "needs WSL, Git for Windows, a Windows Rust toolchain and crates.io"]
async fn a_new_plan_on_windows_reuses_the_last_ones_dependencies() {
    let repo = windows_repo();
    let root = repo.path();
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    // Its build script writes down a path in the target directory it ran in,
    // which has gone by the time the second plan's reads it.
    let lists = windows_repo();
    let dep = lists.path();
    let named = "[package]\nname = \"lists\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    std::fs::write(
        dep.join("Cargo.toml"),
        format!("{named}links = \"lists\"\n"),
    )
    .unwrap();
    std::fs::write(dep.join("src/lib.rs"), "").unwrap();
    std::fs::write(
        dep.join("build.rs"),
        "fn main() { let out = std::env::var(\"OUT_DIR\").unwrap(); \
         std::fs::write(format!(\"{out}/data\"), \"fine\").unwrap(); \
         std::fs::write(format!(\"{out}/list\"), format!(\"{out}/data\")).unwrap(); \
         println!(\"cargo:LIST={out}/list\"); }",
    )
    .unwrap();
    assert!(git_exe(dep, &["add", "."]).0);
    assert!(git_exe(dep, &["commit", "-q", "-m", "lists"]).0);
    // Its build script puts a library beside the packages, and leaves a file it
    // does not include, which alone would have it built again.
    let loads = windows_repo();
    let dep = loads.path();
    std::fs::write(dep.join("Cargo.toml"), named.replace("lists", "loads")).unwrap();
    std::fs::write(
        dep.join("src/lib.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/made.rs\"));",
    )
    .unwrap();
    std::fs::write(
        dep.join("build.rs"),
        "fn main() { let out = std::path::PathBuf::from(std::env::var_os(\"OUT_DIR\").unwrap()); \
         std::fs::write(out.join(\"made.rs\"), \"pub fn made() {}\").unwrap(); \
         std::fs::write(out.join(\"left\"), \"x\").unwrap(); \
         let build = out.ancestors().find(|dir| dir.ends_with(\"build\")).unwrap(); \
         std::fs::write(build.join(\"loaded.dll\"), \"x\").unwrap(); }",
    )
    .unwrap();
    assert!(git_exe(dep, &["add", "."]).0);
    assert!(git_exe(dep, &["commit", "-q", "-m", "loads"]).0);
    let url = |repo: &Path| windows_path(repo).replace('\\', "/");
    let manifest = manifest
        + &format!(
            "[dependencies]\r\nanyhow = \"1\"\r\nlists = {{ git = \"file:///{}\" }}\r\n\
             loads = {{ git = \"file:///{}\" }}\r\n",
            url(lists.path()),
            url(loads.path())
        );
    std::fs::write(root.join("Cargo.toml"), manifest).unwrap();
    std::fs::write(
        root.join("build.rs"),
        "fn main() { let list = std::env::var(\"DEP_LISTS_LIST\").unwrap(); \
         std::fs::read_to_string(std::fs::read_to_string(list).unwrap()).unwrap(); }",
    )
    .unwrap();
    assert!(git_exe(root, &["add", "."]).0);
    assert!(git_exe(root, &["commit", "-q", "-m", "dependencies"]).0);
    let run = async |plan: &Workspace| {
        let input = json!({"cmd": "cargo run", "wait_seconds": 600});
        let said = done(Bash.run(input, &Sandbox::new(plan.clone())).await);
        assert!(said.contains("exit code: 0"), "{said}");
        said
    };
    let first = fresh_worktree(root).await;
    let main = Path::new(&first.path).join("src/main.rs");
    std::fs::write(main, MAIN_RS.replace("hello", "the first")).unwrap();
    let said = run(&first).await;
    assert!(said.contains("Compiling anyhow"), "{said}");
    let landed = crate::worktree::merge(root, &first, "First").await.unwrap();
    assert!(matches!(landed, crate::worktree::Finish::Settled(_)));

    let second = fresh_worktree(root).await;
    let main = Path::new(&second.path).join("src/main.rs");
    std::fs::write(&main, MAIN_RS.replace("hello", "the second")).unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let main = std::fs::File::options().write(true).open(main).unwrap();
    main.set_modified(old).unwrap();
    drop(main);
    let said = run(&second).await;
    assert!(!said.contains("Compiling anyhow"), "{said}");
    assert!(!said.contains("Compiling loads"), "{said}");
    assert!(said.contains("Compiling lists"), "{said}");
    assert!(said.contains("the second"), "{said}");
    let target = crate::tools::plan_cargo_target(Path::new(&second.path)).unwrap();
    assert!(target.join("debug/build/loaded.dll").is_file());
}

/// WSL git saw 30 modified files in guitar-practice-tool where Windows git
/// saw none: every CRLF file looks changed to a git that does not apply the
/// checkout's `core.autocrlf`. What QC shows the user must be the real change.
#[tokio::test]
#[ignore = "needs WSL, Git for Windows and a Windows Rust toolchain"]
async fn windows_project_review_does_not_count_line_endings_as_changes() {
    let repo = windows_repo();

    let summary =
        crate::review::changes(&Workspace::in_place(repo.path().display().to_string())).await;
    let shown: Vec<&str> = summary.files.iter().map(|f| f.path.as_str()).collect();
    assert!(
        shown.is_empty(),
        "nothing has changed, but review lists {shown:?} (note: {:?})",
        summary.note
    );
}

/// WO-404: the panel compared the LF commit with the CRLF file, so one edited
/// line made every line of the file red and green.
#[tokio::test]
#[ignore = "needs WSL, Git for Windows and a Windows Rust toolchain"]
async fn windows_project_diff_marks_only_the_edited_line() {
    let repo = windows_repo();
    std::fs::write(
        repo.path().join("src/main.rs"),
        MAIN_RS.replace("hello", "goodbye"),
    )
    .unwrap();

    let space = Workspace::in_place(repo.path().display().to_string());
    let diff = crate::review::diff(&space, "src/main.rs").await;
    let rows: Vec<_> = diff.hunks.iter().flat_map(|h| &h.rows).collect();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows.iter().filter(|r| !r.is_context()).count(), 1);
    assert!(!diff.endings_rewritten);
}

/// The checkout is CRLF. An edit must not leave the file half LF, which on
/// Windows is a whole-file diff to any tool that does not normalise.
#[tokio::test]
#[ignore = "needs WSL, Git for Windows and a Windows Rust toolchain"]
async fn windows_project_edit_keeps_the_files_line_endings() {
    let repo = windows_repo();
    let workspace = fresh_worktree(repo.path()).await;
    let shop = Sandbox::new(workspace.clone());
    let file = Path::new(&workspace.path).join("src/main.rs");

    let before = std::fs::read_to_string(&file).unwrap();
    assert_eq!(
        before, MAIN_RS,
        "a Windows checkout of a CRLF file must be CRLF on disk"
    );

    done(
        Patch::unrestricted()
            .run(
                json!({
                    "path": "src/main.rs",
                    "patches": [{
                        "operation": "insert_after",
                        "oldText": "println!(\"hello\");",
                        "newText": "\n    println!(\"again\");"
                    }]
                }),
                &shop,
            )
            .await,
    );

    let after = std::fs::read_to_string(&file).unwrap();
    assert_eq!(
        after, "fn main() {\r\n    println!(\"hello\");\r\n    println!(\"again\");\r\n}\r\n",
        "the edit must keep the file CRLF"
    );
}

async fn run(shop: &Sandbox, cmd: &str) -> String {
    let input = json!({"cmd": cmd, "wait_seconds": 60});
    done(Bash.run(input, shop).await)
}

/// Longer than Git Bash's runtime keeps of an argument (8192) and than Windows
/// allows a whole command line (32767). Ends by writing `end.txt`.
fn long_command() -> String {
    let line = "// it's a \"line\" of $text\n".repeat(600);
    let mut command = String::new();
    for n in 0..3 {
        command += &format!("cat > f{n}.txt <<'E'\n{line}E\n");
    }
    command += "printf '%s' 'a\\\\b' > end.txt\n";
    assert!(command.len() > 40_000);
    command
}

/// WO-403: only the first 8 KB ran, and it was reported as a success.
#[tokio::test]
#[ignore = "needs WSL, Git for Windows and a Windows Rust toolchain"]
async fn a_long_command_runs_whole_on_windows() {
    let repo = windows_repo();
    let workspace = fresh_worktree(repo.path()).await;
    let shop = Sandbox::new(workspace.clone());
    let end = Path::new(&workspace.path).join("end.txt");

    let said = run(&shop, &format!("{}exit 7", long_command())).await;
    assert!(said.contains("exit code: 7"), "{said}");
    assert_eq!(std::fs::read_to_string(&end).unwrap(), r"a\\b");
    let last = std::fs::read_to_string(end.with_file_name("f2.txt")).unwrap();
    assert_eq!(last.lines().count(), 600);
}

fn pings() -> usize {
    let out = Command::new("tasklist.exe")
        .args(["/FI", "IMAGENAME eq PING.EXE", "/NH"])
        .output()
        .expect("tasklist.exe");
    String::from_utf8_lossy(&out.stdout)
        .matches("PING.EXE")
        .count()
}

/// Killing the WSL side of a command ends its Windows children too.
#[tokio::test]
#[ignore = "needs WSL, Git for Windows and a Windows Rust toolchain"]
async fn a_stopped_command_leaves_nothing_running_on_windows() {
    let repo = windows_repo();
    let plan = factory_core::PlanId::new("windows-stop-test");
    let shop = Sandbox::new(fresh_worktree(repo.path()).await)
        .for_plan(plan.clone())
        .for_tool_call("call-1");
    let before = pings();
    let two = "(ping -n 60 127.0.0.1 & ping -n 60 127.0.0.1) >/dev/null";
    Bash.run(json!({"cmd": two, "wait_seconds": 3}), &shop)
        .await;
    assert_eq!(pings(), before + 2);
    crate::terminal::shutdown(&plan);
    assert_eq!(pings(), before);
}

/// The same locks a review has on Linux. Two of them are *empty* variables,
/// which WSL would drop if they were passed as environment.
#[tokio::test]
#[ignore = "needs WSL, Git for Windows and a Windows Rust toolchain"]
async fn a_review_on_windows_cannot_push_or_use_gh() {
    let repo = windows_repo();
    let workspace = fresh_worktree(repo.path()).await;
    let root = PathBuf::from(&workspace.path);
    crate::tools::write_review_hooks(&root).unwrap();
    let shop = Sandbox::new(workspace).under(factory_core::Permissions::Review);
    let said = run(
        &shop,
        "echo \"[${GH_TOKEN-unset}]\"; git config core.hooksPath",
    )
    .await;
    assert!(said.contains("[]"), "{said}");
    assert!(said.contains("review-hooks"), "{said}");
    // Only for this project: a repository its tests make keeps its own.
    let said = run(
        &shop,
        "git init -q scratch && cd scratch && git config core.hooksPath .husky && \
         git config core.hooksPath; cd .. && rm -rf scratch",
    )
    .await;
    assert!(
        said.contains(".husky") && !said.contains("review-hooks"),
        "{said}"
    );
    let bare = windows_path(repo.path()) + "-origin.git";
    let push = format!("git init -q --bare '{bare}'; git push '{bare}' HEAD:refs/heads/x");
    let said = run(&shop, &push).await;
    assert!(!said.contains("exit code: 0"), "it pushed: {said}");
    run(&shop, &format!("rm -rf '{bare}'")).await;
}

/// A dev server in a tmux window: its port is found, and closing it frees it.
#[tokio::test]
#[ignore = "needs WSL, Git for Windows and a Windows Rust toolchain"]
async fn a_windows_dev_server_is_seen_listening_and_stops_with_its_plan() {
    let repo = windows_repo();
    let plan = factory_core::PlanId::new("windows-server-test");
    let workspace = fresh_worktree(repo.path()).await;
    let shop = Sandbox::new(workspace).for_plan(plan.clone());
    let serve = "powershell -NoProfile -Command \"\\$l=[Net.Sockets.TcpListener]::new(\
                 [Net.IPAddress]::Loopback,38477);\\$l.Start();'is up';Start-Sleep 60\"";
    let input = json!({
        "cmd": serve, "readiness": {"port": 38477, "timeout_seconds": 60},
    });
    let said = done(crate::tools::tmux::TmuxRun.run(input, &shop).await);
    assert!(said.contains("it is ready"), "{said}");
    let jobs = crate::tools::tmux::windows_jobs(&plan);
    assert_eq!(jobs.len(), 1, "{said}");
    let open = crate::windows::listening(jobs).unwrap();
    assert_eq!(open, [vec![38477]], "{said}");

    // A start that fails lets its port go again: here the folder is missing.
    let gone = repo.path().join("gone");
    let bad = factory_core::PlanId::new("windows-server-bad");
    let nowhere = Sandbox::new(Workspace::in_place(gone.to_str().unwrap())).for_plan(bad.clone());
    let input = json!({"cmd": "exit 0", "port": 38478});
    let said = crate::tools::tmux::TmuxRun.run(input, &nowhere).await;
    // Its window stays open to be read, but no longer counts as running.
    let mut jobs = crate::tools::tmux::windows_jobs(&bad);
    for _ in 0..50 {
        if jobs.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        jobs = crate::tools::tmux::windows_jobs(&bad);
    }
    assert!(jobs.is_empty(), "{jobs:?}: {said:?}");
    crate::factory::leases::settle_ended(bad.as_str(), &jobs);
    let other = factory_core::PlanId::new("windows-server-rival");
    let free = crate::factory::leases::claim_port(&other, 38478).await;
    drop(free.expect("its server never started"));
    crate::terminal::shutdown(&bad);

    let why = crate::factory::leases::claim_port(&other, 38477).await;
    assert!(why.unwrap_err().contains("windows-server-test"));

    crate::terminal::shutdown(&plan);
    assert!(!crate::windows::port_taken(38477).unwrap());
    crate::factory::leases::release_all(plan.as_str());
}

/// Search, edit, review, and landing on a base that moved, on Windows' Git.
#[tokio::test]
#[ignore = "needs WSL, Git for Windows and a Windows Rust toolchain"]
async fn windows_project_work_lands_on_a_base_that_moved() {
    let repo = windows_repo();
    let root = repo.path();
    let workspace = fresh_worktree(root).await;
    let shop = Sandbox::new(workspace.clone());
    let found = done(
        crate::tools::search::Search
            .run(json!({"pattern": "println"}), &shop)
            .await,
    );
    assert!(found.starts_with("src/main.rs:2:"), "{found}");
    let edit = json!({"path": "src/main.rs", "patches": [
        {"operation": "replace", "oldText": "hello", "newText": "landed"}]});
    done((Patch::unrestricted()).run(edit, &shop).await);
    let changed = crate::review::changes(&workspace).await;
    assert_eq!(changed.files.len(), 1, "{:?}", changed.note);

    std::fs::write(root.join("NOTES.md"), "moved\r\n").unwrap();
    for args in [vec!["add", "."], vec!["commit", "-q", "-m", "moved"]] {
        assert!(git_exe(root, &args).0);
    }
    let finish = crate::worktree::merge(root, &workspace, "Land it")
        .await
        .unwrap();
    assert!(matches!(finish, crate::worktree::Finish::Settled(_)));
    let landed = std::fs::read_to_string(root.join("src/main.rs")).unwrap();
    assert_eq!(landed, MAIN_RS.replace("hello", "landed"));
    assert!(!Path::new(&workspace.path).exists());
    let (_, status) = git_exe(root, &["status", "--porcelain"]);
    assert_eq!(status.trim(), "");
}

/// QC's checks and the check before shipping use the Windows toolchain, and
/// their failures come back.
#[tokio::test]
#[ignore = "needs WSL, Git for Windows and a Windows Rust toolchain"]
async fn checks_on_a_windows_project_run_on_windows() {
    let repo = windows_repo();
    let workspace = fresh_worktree(repo.path()).await;
    let dir = PathBuf::from(&workspace.path);
    let item = factory_core::WorkItemId::new("WO-windows-check");
    let evidence = tempfile::tempdir().unwrap();
    let bench = crate::factory::executors::Bench {
        item: item.clone(),
        dir: dir.clone(),
        workspace: Some(workspace),
        evidence: evidence.path().to_path_buf(),
        run: None,
        isolation: factory_core::Isolation::Shared,
        city_root: repo.path().to_path_buf(),
    };
    // Starts with the project's own path: a command is passed on as written.
    let cmd = format!("{}/x || rustc -vV; exit 3", dir.display());
    let red = crate::factory::executors::confirm_red(&bench, &cmd, "t")
        .await
        .unwrap();
    assert_eq!(red.outcome, factory_core::CheckOutcome::Failed);
    let log = std::fs::read_to_string(evidence.path().join(red.log.unwrap())).unwrap();
    assert!(log.contains("host: x86_64-pc-windows-msvc"), "{log}");
    assert!(log.contains(&format!("{}/x", dir.display())), "{log}");

    // A long check fails on its last line, not passes on its first 8 KB.
    let long = format!("{}exit 3", long_command());
    let red = crate::factory::executors::confirm_red(&bench, &long, "t").await;
    assert_eq!(
        red.unwrap().outcome,
        factory_core::CheckOutcome::Failed,
        "it was cut short"
    );
    assert!(dir.join("end.txt").is_file());

    // Exiting with the helper's own code is still the command's answer.
    let not_runnable = crate::factory::executors::confirm_red(&bench, "exit 126", "t").await;
    let outcome = not_runnable.unwrap().outcome;
    assert_eq!(outcome, factory_core::CheckOutcome::Skipped);
    // The helper starts, but cannot start Bash where it was asked to.
    let gone = dir.join("gone");
    let (argv, _) = crate::windows::shell("t", &gone, vec![], &["-c", "true"], vec![]).unwrap();
    let out = Command::new(&argv[0]).args(&argv[1..]).output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    let why = crate::windows::never_ran(&argv, out.status.code(), &said);
    assert!(why.is_some_and(|why| why.contains("Git Bash in")), "{said}");

    let check = || crate::factory::ship::check_after_rebase(&item, &dir, false);
    assert_eq!(check().await, None);
    std::fs::write(dir.join("src/main.rs"), "fn main() { nope }\r\n").unwrap();
    assert!(check().await.unwrap().contains("nope"));
}

/// What a subagent started goes when its parent's work ends: it stands in the
/// parent's worktree, which Windows would then refuse to delete.
#[tokio::test]
#[ignore = "needs WSL, Git for Windows and a Windows Rust toolchain"]
async fn a_subagents_commands_and_servers_stop_with_its_parent() {
    use factory_core::{CityId, Isolation, ModelChoice, Plan, PlanId};
    let _gate = crate::api::tests::GLOBAL_KINGDOM.lock().await;
    let repo = windows_repo();
    let workspace = fresh_worktree(repo.path()).await;
    let parent = Plan::opened(
        PlanId::new("windows-parent"),
        CityId::new(".win-parent"),
        "x",
        &ModelChoice::new("mock", None),
        workspace.clone(),
        Isolation::Shared,
    );
    let child = Plan::spawned(PlanId::new("windows-child"), &parent, "call", "look");
    let (run, sub) = (parent.id.clone(), child.id.clone());
    crate::api::lock().unwrap().plans.extend([parent, child]);

    let shop = Sandbox::new(workspace.clone())
        .for_plan(sub.clone())
        .for_tool_call("call-1");
    let before = pings();
    let ping = "ping -n 60 127.0.0.1 >/dev/null";
    Bash.run(json!({"cmd": ping, "wait_seconds": 2}), &shop)
        .await;
    let server = json!({"cmd": ping, "port": 38479});
    done(crate::tools::tmux::TmuxRun.run(server, &shop).await);
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    assert_eq!(pings(), before + 2);
    // The port is the parent's, so it is let go with the parent's.
    let other = PlanId::new("windows-server-rival");
    let why = crate::factory::leases::claim_port(&other, 38479).await;
    assert!(why.unwrap_err().contains("windows-parent"));

    std::fs::write(Path::new(&workspace.path).join("new.txt"), "x\r\n").unwrap();
    crate::terminal::shutdown(&run);
    let finish = crate::worktree::merge(repo.path(), &workspace, "Land it").await;
    assert!(matches!(
        finish.unwrap(),
        crate::worktree::Finish::Settled(_)
    ));
    assert!(!Path::new(&workspace.path).exists());
    assert_eq!(pings(), before);
    crate::factory::leases::release_all(run.as_str());
    let mut k = crate::api::lock().unwrap();
    k.plans.retain(|p| p.id != run && p.id != sub);
}

/// Windows will not delete a folder anything is standing in. An open page keeps
/// asking what changed, and something outside the Factory may be there too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WSL, Git for Windows and a Windows Rust toolchain"]
async fn a_worktree_in_use_is_still_removed_with_its_branch() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let branches = |root: &Path| git_exe(root, &["branch", "--list", "kingdom/*"]).1;

    let repo = windows_repo();
    let workspace = fresh_worktree(repo.path()).await;
    std::fs::write(Path::new(&workspace.path).join("new.txt"), "x\r\n").unwrap();
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let pages: Vec<_> = (0..2)
        .map(|_| {
            let (stop, workspace) = (stop.clone(), workspace.clone());
            tokio::spawn(async move {
                while !stop.load(SeqCst) {
                    crate::review::changes(&workspace).await;
                }
            })
        })
        .collect();
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    let finish = crate::worktree::merge(repo.path(), &workspace, "Land it").await;
    stop.store(true, SeqCst);
    for page in pages {
        page.await.unwrap();
    }
    match finish.unwrap() {
        crate::worktree::Finish::Settled(_) => {}
        crate::worktree::Finish::CleanupPending(_, why) => panic!("{why}"),
        _ => panic!("it did not land"),
    }
    assert!(!Path::new(&workspace.path).exists());
    assert_eq!(branches(repo.path()).trim(), "");

    // Something the Factory's own locks know nothing of, gone in two seconds.
    let workspace = fresh_worktree(repo.path()).await;
    let tree = Path::new(&workspace.path);
    let sleep = ["-c", "sleep 2"];
    let (argv, _) =
        crate::windows::shell("windows-squatter", tree, vec![], &sleep, vec![]).unwrap();
    let mut squatter = Command::new(&argv[0]).args(&argv[1..]).spawn().unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    let removed = crate::disk::remove_worktree(repo.path(), tree).await;
    squatter.wait().unwrap();
    removed.unwrap();
    assert!(!tree.exists());

    // One Git refuses to remove is left alone, not deleted behind its back.
    let workspace = fresh_worktree(repo.path()).await;
    let tree = Path::new(&workspace.path);
    let locked = crate::disk::git(repo.path(), &["worktree", "lock", &workspace.path]).await;
    assert!(locked.unwrap().success);
    let refused = crate::disk::remove_worktree(repo.path(), tree).await;
    assert!(refused.unwrap_err().to_string().contains("locked"));
    assert!(tree.join("src/main.rs").exists());
}
