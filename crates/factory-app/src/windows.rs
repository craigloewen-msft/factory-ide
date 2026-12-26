//! The server's end of a Windows project: which projects those are, and the
//! native helper (`crates/windows-helper`) their work goes through.
//!
//! A path is a Windows project's when it is under a registered checkout. That
//! is decided here and nowhere else; everything else asks [`project`]. There
//! is no fallback to Linux tools: a helper that will not start is an error.
use native_ops::helper::{Op, Reply, Request, Response, Run, NOT_RUN, NOT_RUN_CODE};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Error, Result, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

/// A registered checkout, by both of its names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    /// `/mnt/c/dev/app`
    pub linux: PathBuf,
    /// `C:\dev\app`
    pub windows: String,
}

fn registry() -> &'static RwLock<Vec<Project>> {
    static ALL: OnceLock<RwLock<Vec<Project>>> = OnceLock::new();
    ALL.get_or_init(RwLock::default)
}

/// Marks a checkout as a Windows project. Forgetting one is not needed: its
/// registration can only be removed once its work is finished.
pub fn register(linux: &Path, windows: &str) {
    let project = Project {
        linux: linux.to_path_buf(),
        windows: windows.trim_end_matches(['/', '\\']).replace('/', "\\"),
    };
    let mut all = registry().write().unwrap_or_else(|e| e.into_inner());
    all.retain(|p| p.linux != project.linux);
    all.push(project);
}

/// Starts the helper ahead of its first use, since building it takes a minute.
pub fn warm() {
    if registry().read().is_ok_and(|all| all.is_empty()) {
        return;
    }
    std::thread::spawn(|| {
        if let Err(e) = client() {
            leptos::logging::warn!("{e}");
        }
    });
}

/// The Windows project `path` is in, if it is in one.
pub fn project(path: &Path) -> Option<Project> {
    let all = registry().read().unwrap_or_else(|e| e.into_inner());
    all.iter()
        .filter(|p| path.starts_with(&p.linux))
        .max_by_key(|p| p.linux.as_os_str().len())
        .cloned()
}

impl Project {
    /// The Windows name of a path in this project.
    pub fn to_windows(&self, path: &Path) -> Option<String> {
        let rest = path.strip_prefix(&self.linux).ok()?;
        let mut out = self.windows.clone();
        for part in rest.components() {
            out.push('\\');
            out.push_str(&part.as_os_str().to_string_lossy());
        }
        Some(out)
    }

    /// The WSL name of a Windows path in this project, however it is spelled:
    /// Git says `C:/dev`, Windows says `C:\dev` and `\\?\C:\dev`.
    pub fn to_linux(&self, path: &str) -> Option<PathBuf> {
        let path = path.trim_start_matches(r"\\?\").replace('/', "\\");
        let head = path.get(..self.windows.len())?;
        let rest = &path[self.windows.len()..];
        if !head.eq_ignore_ascii_case(&self.windows) || !(rest.is_empty() || rest.starts_with('\\'))
        {
            return None;
        }
        let mut out = self.linux.clone();
        out.extend(rest.split('\\').filter(|part| !part.is_empty()));
        Some(out)
    }

    /// An argument or a variable's value, translated when it is a path here.
    pub fn translate(&self, value: &str) -> String {
        self.to_windows(Path::new(value))
            .unwrap_or_else(|| value.to_string())
    }

    /// The argv that runs Git Bash with `args` in `cwd`, on Windows. Killing
    /// it ends everything the command started. `job` names it for
    /// [`listening`].
    pub fn launch(
        &self,
        job: &str,
        cwd: &Path,
        args: &[&str],
        env: Vec<(String, String)>,
    ) -> Result<Vec<String>> {
        let installed = installed()?;
        let id = format!("run-{}", uuid::Uuid::new_v4());
        let mut args = args.to_vec();
        let mut command_file = None;
        if let ["-c" | "-lc", command, ..] = &mut args[..] {
            let name = format!("{id}.sh");
            save_command(&installed.linux.join(&name), command)?;
            *command = LOAD_COMMAND;
            let path = format!(r"{}\{name}", installed.windows);
            command_file = Some((COMMAND_FILE.to_string(), path));
        }
        let run = Run {
            job: job.to_string(),
            cwd: self
                .to_windows(cwd)
                .ok_or_else(|| Error::other(format!("{} is not in it", cwd.display())))?
                .into(),
            args: args
                .iter()
                .map(|arg| {
                    // Only the folder itself, which the terminal passes.
                    if Path::new(arg) == cwd {
                        self.translate(arg)
                    } else {
                        arg.to_string()
                    }
                })
                .collect(),
            env: env
                .into_iter()
                .map(|(name, value)| (name, self.translate(&value)))
                .chain(command_file)
                .collect(),
        };
        let spec = format!("{id}.json");
        std::fs::write(installed.linux.join(&spec), serde_json::to_vec(&run)?)?;
        Ok(vec![
            installed.exe().to_string_lossy().into_owned(),
            "run".into(),
            format!(r"{}\{spec}", installed.windows),
        ])
    }
}

/// Names the file [`LOAD_COMMAND`] reads.
const COMMAND_FILE: &str = "FACTORY_COMMAND_FILE";

/// What Git Bash is given in place of a command: it runs the one
/// [`save_command`] wrote, and deletes the file. A command on Bash's own
/// command line is changed on the way in, in silence: its runtime puts each
/// argument through a filename glob, which halves `\\` and drops all past 8192
/// characters. So this must stay short and hold no `\\`. It begins with
/// [`NOT_RUN`] when it ran nothing, for [`never_ran`].
const LOAD_COMMAND: &str = concat!(
    r#"__factory_command=$(<"$FACTORY_COMMAND_FILE") || "#,
    r#"{ echo "The Windows helper could not run this: its command could not be read" >&2; "#,
    r#"exit 126; }; /usr/bin/rm -f "$FACTORY_COMMAND_FILE"; unset FACTORY_COMMAND_FILE; "#,
    r#"eval "${__factory_command%.}""#,
);

/// Writes `command` for [`LOAD_COMMAND`]. The `.` it takes off again keeps the
/// newlines at the end, which `$(<file)` drops.
fn save_command(path: &Path, command: &str) -> Result<()> {
    if command.contains('\0') {
        // Bash would leave it out and run the rest.
        return Err(Error::other("A command cannot contain a NUL character."));
    }
    std::fs::write(path, format!("{command}."))
}

/// An argv, and the environment to give it.
pub type Shell = (Vec<String>, Vec<(String, String)>);

/// How to start Bash with `args` for a project's command: the argv, and the
/// environment to give it. The one place every shell the Factory starts goes
/// through, so a Windows project's always ends up on Windows.
///
/// `enter` is the Linux namespace prefix, refused for a Windows project.
pub fn shell(
    job: &str,
    cwd: &Path,
    enter: Vec<String>,
    args: &[&str],
    env: Vec<(String, String)>,
) -> Result<Shell> {
    match project(cwd) {
        Some(project) => {
            refuse_namespace(&enter)?;
            Ok((project.launch(job, cwd, args, env)?, vec![]))
        }
        None => {
            let mut argv = enter;
            argv.push("bash".into());
            argv.extend(args.iter().map(ToString::to_string));
            Ok((argv, env))
        }
    }
}

/// Why a command [`shell`] started never ran, or `None` when it did. Its exit
/// code alone cannot say: the helper, WSL and the command each have their own.
pub fn never_ran(argv: &[String], code: Option<i32>, stderr: &str) -> Option<String> {
    let [exe, run, spec] = argv else { return None };
    if run != "run" || !exe.ends_with(HELPER) {
        return None;
    }
    let left = Path::new(exe).with_file_name(spec.rsplit('\\').next()?);
    let command = left.with_extension("sh");
    if code == Some(NOT_RUN_CODE) {
        if let Some((_, why)) = stderr.rsplit_once(NOT_RUN) {
            let _ = std::fs::remove_file(command);
            return Some(format!("{NOT_RUN}{}", why.trim()));
        }
    }
    // The helper deletes its spec as it reads it, so one still there means WSL
    // could not start the helper at all.
    std::fs::remove_file(left).ok()?;
    let _ = std::fs::remove_file(command);
    let said = stderr.trim();
    Some(format!("WSL could not start the Windows helper. {said}"))
}

/// A command meant for a namespace cannot be put in one on Windows, and must
/// not run outside it instead.
pub fn refuse_namespace(enter: &[String]) -> Result<()> {
    if enter.is_empty() {
        return Ok(());
    }
    Err(Error::other(format!(
        "This work has a network or machine of its own, so nothing was started. {}",
        factory_core::Isolation::WINDOWS_WHY
    )))
}

/// The ports each named command listens on, in order.
pub fn listening(jobs: Vec<String>) -> Result<Vec<Vec<u16>>> {
    match call(Op::Listening(jobs))? {
        Reply::Ports(ports) => Ok(ports),
        other => Err(unexpected(&other)),
    }
}

/// Ends jobs on Windows, and returns once their processes have exited. Best
/// effort: killing their WSL side, which the callers do next, ends them too,
/// only without waiting.
pub fn end(jobs: Vec<String>) {
    if !jobs.is_empty() {
        let _ = call(Op::End(jobs));
    }
}

/// Whether something on Windows already listens on `port`.
pub fn port_taken(port: u16) -> Result<bool> {
    match call(Op::PortTaken(port))? {
        Reply::Ports(taken) => Ok(taken.iter().any(|ports| !ports.is_empty())),
        other => Err(unexpected(&other)),
    }
}

pub fn unexpected(reply: &Reply) -> Error {
    Error::other(format!("the Windows helper answered {reply:?}"))
}

/// Asks the helper to do one thing. Blocks, like the `std::fs` call it stands
/// in for. A call lost with the helper is an error, never sent again: a write
/// may already have happened.
///
/// [`std::io::ErrorKind::NotConnected`] is a helper that did not answer; any
/// other error is its answer.
pub fn call(op: Op) -> Result<Reply> {
    use tokio::runtime::{Handle, RuntimeFlavor::MultiThread};
    // Many callers are async, and the first call may wait for a build. This
    // hands the thread's other work on, so the server keeps answering.
    let answered = match Handle::try_current() {
        Ok(h) if h.runtime_flavor() == MultiThread => {
            tokio::task::block_in_place(|| call_blocking(op))
        }
        _ => call_blocking(op),
    };
    answered
        .map_err(|e| Error::new(std::io::ErrorKind::NotConnected, e.to_string()))?
        .result
        .map_err(Error::from)
}

fn call_blocking(op: Op) -> Result<Response> {
    let client = client()?;
    let (answer, answered) = mpsc::channel();
    let id = {
        let mut waiting = client.waiting.lock().unwrap_or_else(|e| e.into_inner());
        let Some(waiting) = waiting.as_mut() else {
            return Err(gone());
        };
        waiting.last += 1;
        waiting.calls.insert(waiting.last, answer);
        waiting.last
    };
    let mut line = serde_json::to_vec(&Request { id, op })?;
    line.push(b'\n');
    {
        let mut stdin = client.stdin.lock().unwrap_or_else(|e| e.into_inner());
        stdin.write_all(&line).and_then(|()| stdin.flush())?;
    }
    answered.recv().map_err(|_| gone())
}

fn gone() -> Error {
    Error::other("the Windows helper stopped before it answered; the next call starts it again")
}

struct Client {
    stdin: Mutex<ChildStdin>,
    /// `None` once the helper has gone.
    waiting: Mutex<Option<Waiting>>,
}

#[derive(Default)]
struct Waiting {
    last: u64,
    calls: HashMap<u64, mpsc::Sender<Response>>,
}

/// The running helper, started if it is not. The lock is held while it builds,
/// so callers wait for one build rather than each starting their own.
fn client() -> Result<Arc<Client>> {
    static CURRENT: Mutex<Option<Arc<Client>>> = Mutex::new(None);
    let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(client) = current.as_ref() {
        if client.waiting.lock().is_ok_and(|w| w.is_some()) {
            return Ok(client.clone());
        }
    }
    let installed = installed()?;
    let mut child: Child = Command::new(installed.exe())
        .arg("serve")
        .current_dir(&installed.linux)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| Error::other(format!("The Windows helper would not start: {e}")))?;
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(gone());
    };
    let client = Arc::new(Client {
        stdin: Mutex::new(stdin),
        waiting: Mutex::new(Some(Waiting::default())),
    });
    let reading = client.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(Ok(response)) = line.map(|l| serde_json::from_str::<Response>(&l)) else {
                break;
            };
            let mut waiting = reading.waiting.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(caller) = waiting.as_mut().and_then(|w| w.calls.remove(&response.id)) {
                let _ = caller.send(response);
            }
        }
        // Dropping the senders is what tells every waiting caller.
        *reading.waiting.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let _ = child.kill();
        let _ = child.wait();
    });
    *current = Some(client.clone());
    Ok(client)
}

const HELPER: &str = "factory-helper.exe";

/// Where the built helper is, by both names.
#[derive(Clone)]
struct Installed {
    linux: PathBuf,
    windows: String,
}

impl Installed {
    fn exe(&self) -> PathBuf {
        self.linux.join(HELPER)
    }
}

/// The helper's source, carried in the server so an installed Factory needs no
/// checkout. The workspace manifest is trimmed to the two crates it needs.
const SOURCE: &[(&str, &str)] = &[
    ("Cargo.lock", include_str!("../../../Cargo.lock")),
    (
        "crates/native-ops/Cargo.toml",
        include_str!("../../native-ops/Cargo.toml"),
    ),
    (
        "crates/native-ops/src/lib.rs",
        include_str!("../../native-ops/src/lib.rs"),
    ),
    (
        "crates/native-ops/src/helper.rs",
        include_str!("../../native-ops/src/helper.rs"),
    ),
    (
        "crates/native-ops/src/seed.rs",
        include_str!("../../native-ops/src/seed.rs"),
    ),
    (
        "crates/windows-helper/Cargo.toml",
        include_str!("../../windows-helper/Cargo.toml"),
    ),
    (
        "crates/windows-helper/src/main.rs",
        include_str!("../../windows-helper/src/main.rs"),
    ),
    (
        "crates/windows-helper/src/job.rs",
        include_str!("../../windows-helper/src/job.rs"),
    ),
];

fn workspace_manifest() -> String {
    let all = include_str!("../../../Cargo.toml");
    let rest = all.find("[workspace.package]").map_or("", |at| &all[at..]);
    format!(
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/native-ops\", \
         \"crates/windows-helper\"]\n\n{rest}"
    )
}

/// Builds the helper with the user's Windows Rust the first time, and again
/// when its source changes: the folder is named for a hash of it.
///
/// A failure is remembered for a while: one screen can ask for many files, and
/// each would otherwise wait for its own failing build.
fn installed() -> Result<Installed> {
    const RETRY: Duration = Duration::from_secs(60);
    static DONE: Mutex<Option<Installed>> = Mutex::new(None);
    static FAILED: Mutex<Option<(Instant, String)>> = Mutex::new(None);
    let mut done = DONE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(done) = done.as_ref() {
        return Ok(done.clone());
    }
    let mut failed = FAILED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, why)) = failed.as_ref().filter(|(at, _)| at.elapsed() < RETRY) {
        return Err(Error::other(why.clone()));
    }
    let found = install().inspect_err(|e| *failed = Some((Instant::now(), e.to_string())))?;
    *done = Some(found.clone());
    Ok(found)
}

fn install() -> Result<Installed> {
    let manifest = workspace_manifest();
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    // The lock is left out: it changes with every other crate's dependencies.
    let hashed = SOURCE.iter().skip(1).map(|(_, body)| *body);
    for byte in hashed.flat_map(str::bytes) {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    let local = cmd(Path::new("/"), &["echo %LOCALAPPDATA%"])?;
    let windows = format!(
        r"{}\Factory\helper\{hash:016x}",
        local.lines().last().unwrap_or_default().trim()
    );
    let linux = Command::new("wslpath").args(["-u", &windows]).output()?;
    let linux = PathBuf::from(String::from_utf8_lossy(&linux.stdout).trim_end());
    let found = Installed { linux, windows };
    if !found.exe().is_file() {
        let source = found.linux.join("source");
        for (name, body) in SOURCE.iter().copied().chain([("Cargo.toml", &*manifest)]) {
            let path = source.join(name);
            std::fs::create_dir_all(path.parent().unwrap_or(&source))?;
            std::fs::write(path, body)?;
        }
        cmd(
            &source,
            &["cargo +stable build --release -p windows-helper --target-dir ..\\target"],
        )
        .map_err(|e| {
            Error::other(format!(
                "The Windows helper could not be built. A Windows project needs \
                 Rust on Windows (https://rustup.rs) with its stable toolchain. {e}"
            ))
        })?;
        let built = found.linux.join("target/release/factory-helper.exe");
        // Renamed into place, so a build that was cut short is not used.
        let part = found.linux.join("factory-helper.part");
        std::fs::copy(built, &part)?;
        std::fs::rename(part, found.exe())?;
        let _ = std::fs::remove_dir_all(found.linux.join("target"));
    }
    Ok(found)
}

/// Runs one `cmd.exe` line in `dir`.
fn cmd(dir: &Path, line: &[&str]) -> Result<String> {
    let out = Command::new("cmd.exe")
        .arg("/c")
        .args(line)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Error::other(format!("WSL could not start a Windows program: {e}")))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    let tail: Vec<&str> = said.lines().rev().take(8).collect();
    let tail: Vec<&str> = tail.into_iter().rev().collect();
    Err(Error::other(tail.join("\n")))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn a_path_maps_both_ways_only_inside_a_registered_project() {
        let root = Path::new("/mnt/c/test-maps/My App");
        register(root, r"C:\test-maps\My App\");
        let app = project(&root.join("src/a b.rs")).unwrap();
        assert!(project(Path::new("/mnt/c/test-maps/My App 2")).is_none());
        assert_eq!(
            app.to_windows(&root.join("src/a b.rs")).unwrap(),
            r"C:\test-maps\My App\src\a b.rs"
        );
        for spelled in [r"\\?\C:\test-maps\My App\src", "c:/test-maps/my app/src"] {
            assert_eq!(app.to_linux(spelled).unwrap(), root.join("src"));
        }
        assert!(app.to_linux(r"C:\test-maps\My App 2").is_none());
        assert_eq!(app.translate("--porcelain"), "--porcelain");
        assert_eq!(app.translate(""), "");
    }

    /// Runs the named test again in a child where no Windows program can be
    /// found, so `PATH` is only changed there. `true` in that child.
    pub(crate) fn without_helper(test: &str) -> bool {
        const CHILD: &str = "FACTORY_TEST_WITHOUT_HELPER";
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture", test])
            .env(CHILD, "1")
            .env("PATH", "/nonexistent")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{said}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(said.contains("1 passed"), "the child ran nothing: {said}");
        false
    }

    /// Everything is refused, even a file this side could read, and nothing
    /// that decides by a file's absence takes the failure for one.
    #[tokio::test]
    async fn a_missing_helper_is_a_refusal_and_never_a_fallback() {
        if !without_helper("windows::tests::a_missing_helper_is_a_refusal_and_never_a_fallback") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Cargo.toml"), "broken").unwrap();
        std::fs::create_dir_all(root.join(".kingdom")).unwrap();
        std::fs::write(root.join(".kingdom/draft.md"), "# Mine").unwrap();
        std::fs::write(root.join(".kingdom/services.toml"), "# mine").unwrap();
        register(root, r"C:\test-missing");
        let refused = |why: String| {
            assert!(why.contains("could not start a Windows program"), "{why}");
        };
        let file = root.join("Cargo.toml");
        refused(crate::disk::read(&file).unwrap_err().to_string());
        refused(crate::disk::stat(&file).unwrap_err().to_string());
        refused(crate::disk::read_optional(&file).unwrap_err().to_string());
        let command = shell("job", root, vec![], &["-c", "true"], vec![]);
        refused(command.unwrap_err().to_string());
        let git = crate::disk::git(root, &["status"]).await;
        refused(git.err().unwrap().to_string());

        let workspace = factory_core::Workspace::in_place(root.to_str().unwrap());
        refused(crate::review::unified(&workspace).await.unwrap_err());
        refused(crate::review::changes(&workspace).await.note.unwrap());
        let id = factory_core::WorkItemId::new("WO-missing");
        let check = crate::factory::ship::check_after_rebase(&id, root, false).await;
        refused(check.expect("not checked is not passed"));
        let fresh = factory_core::WorkspaceMode::Fresh;
        let cut = crate::worktree::prepare(root, &fresh, "x").await;
        refused(cut.unwrap_err().to_string());
        let draft = crate::tools::propose_plan::draft_body(&workspace);
        refused(draft.unwrap_err().to_string());
        let services = crate::services::manifest_in(&crate::services::Scope::City(root.into()));
        refused(services.unwrap_err().to_string());
    }

    #[test]
    fn a_command_the_helper_never_started_is_told_from_one_that_failed() {
        let dir = tempfile::tempdir().unwrap();
        let spec = dir.path().join("run-1.json");
        let command = dir.path().join("run-1.sh");
        std::fs::write(&command, "true.").unwrap();
        let argv = [
            dir.path().join(HELPER).to_string_lossy().into_owned(),
            "run".into(),
            r"C:\helper\run-1.json".into(),
        ];
        let refused = format!("warning: x\n{NOT_RUN}Git for Windows is not installed\n");
        let why = never_ran(&argv, Some(NOT_RUN_CODE), &refused).unwrap();
        assert_eq!(why, format!("{NOT_RUN}Git for Windows is not installed"));
        assert!(!command.exists(), "Bash never ran to delete it");
        // The command's own exits, including the code the helper also uses.
        assert_eq!(never_ran(&argv, Some(1), "test failed"), None);
        assert_eq!(never_ran(&argv, Some(NOT_RUN_CODE), "not executable"), None);
        // Its spec was never read, so the helper never ran.
        std::fs::write(&spec, "{}").unwrap();
        std::fs::write(&command, "true.").unwrap();
        assert!(never_ran(&argv, Some(1), "interop failed")
            .unwrap()
            .contains("interop failed"));
        assert!(!spec.exists(), "it holds the command's environment");
        assert!(!command.exists());
        let linux = ["bash".to_string(), "-lc".into(), "x".into()];
        assert_eq!(never_ran(&linux, Some(NOT_RUN_CODE), &refused), None);
    }

    /// What `cmd.exe`, `wslpath` and the built helper are replaced with, so
    /// [`shell`] can be followed all the way to Bash without Windows.
    const CMD: &str = "#!/bin/sh\ncase \"$2\" in\n\
        *LOCALAPPDATA*) echo \"$STAND_IN_DIR\" ;;\n\
        cargo*) mkdir -p ../target/release\n\
        cp \"$STAND_IN_DIR/helper\" ../target/release/factory-helper.exe ;;\nesac\n";
    const WSLPATH: &str = "#!/bin/sh\nprintf '%s\\n' \"$2\" | tr '\\\\' '/'\n";
    const RUN: &str = "#!/bin/sh\nSTAND_IN_SPEC=$(printf '%s' \"$2\" | tr '\\\\' '/')\n\
        export STAND_IN_SPEC\n\
        exec \"$STAND_IN_EXE\" --exact windows::tests::stand_in_helper --nocapture\n";

    /// Not a test of its own: the helper's `run`, started by [`RUN`]. It gives
    /// Bash its arguments as Git for Windows' Bash receives them. Its runtime
    /// puts each through a filename glob, which halves `\\` and keeps only what
    /// fits a buffer of 8192, in silence (`glob.cc` in msys2-runtime 3.6.6).
    #[test]
    fn stand_in_helper() {
        const KEPT: usize = 8186;
        let Some(spec) = std::env::var_os("STAND_IN_SPEC") else {
            return;
        };
        let dir = std::env::var("STAND_IN_DIR").unwrap();
        let run: Run = serde_json::from_slice(&std::fs::read(&spec).unwrap()).unwrap();
        std::fs::remove_file(&spec).unwrap();
        let received = run.args.iter().map(|arg| {
            let halved = arg.replace(r"\\", r"\");
            halved.chars().take(KEPT).collect::<String>()
        });
        // Windows opens a path spelled with either slash.
        let env = run.env.into_iter().map(|(name, value)| {
            let path = value.starts_with(&dir);
            (
                name,
                if path {
                    value.replace('\\', "/")
                } else {
                    value
                },
            )
        });
        let status = Command::new("bash")
            .args(received)
            .envs(env)
            .env_remove("STAND_IN_SPEC")
            .current_dir(run.cwd.to_string_lossy().replace('\\', "/"))
            .status()
            .unwrap();
        std::process::exit(status.code().unwrap_or(1));
    }

    /// WO-403: a command over 8 KB was cut short and still reported success,
    /// and `\\` lost a backslash at any length.
    #[test]
    fn a_command_reaches_git_bash_whole() {
        use std::os::unix::fs::PermissionsExt;
        const NAME: &str = "windows::tests::a_command_reaches_git_bash_whole";
        let Some(dir) = std::env::var_os("STAND_IN_DIR") else {
            let dir = tempfile::tempdir().unwrap();
            for (name, body) in [("cmd.exe", CMD), ("wslpath", WSLPATH), ("helper", RUN)] {
                let path = dir.path().join(name);
                std::fs::write(&path, body).unwrap();
                std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
            }
            let exe = std::env::current_exe().unwrap();
            let path = std::env::var("PATH").unwrap();
            // In a child, so `PATH` is only changed there.
            let out = Command::new(&exe)
                .args(["--exact", "--nocapture", NAME])
                .env("STAND_IN_DIR", dir.path())
                .env("STAND_IN_EXE", &exe)
                .env("PATH", format!("{}:{path}", dir.path().display()))
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        };
        let root = Path::new(&dir).join("project");
        std::fs::create_dir(&root).unwrap();
        register(&root, root.to_str().unwrap());
        let mut wrong = vec![];
        for flag in ["-c", "-lc"] {
            for files in [0, 400] {
                let mut command = String::new();
                for n in 0..files {
                    command += &format!("cat > f{n} <<'E'\n// it's \"line\" {n}\nE\n");
                }
                command += "printf '%s' 'a\\\\b' > end\nexit 7\n";
                let _ = std::fs::remove_file(root.join("end"));
                let (argv, env) = shell("job", &root, vec![], &[flag, &command], vec![]).unwrap();
                let out = Command::new(&argv[0])
                    .args(&argv[1..])
                    .envs(env)
                    .stdin(Stdio::null())
                    .output()
                    .unwrap();
                let end = std::fs::read_to_string(root.join("end")).ok();
                if out.status.code() != Some(7) || end.as_deref() != Some(r"a\\b") {
                    wrong.push(format!(
                        "bash {flag}, {} characters: exit {:?} (wanted 7), last file {end:?}\n{}",
                        command.len(),
                        out.status.code(),
                        String::from_utf8_lossy(&out.stderr)
                    ));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// Runs Bash with "in" on stdin: its exit code, stdout and stderr.
    fn bash(args: &[&str], file: Option<&Path>) -> (Option<i32>, String, String) {
        let mut child = Command::new("bash")
            .args(args)
            .envs(file.map(|path| (COMMAND_FILE, path)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // One that never reads it may be gone already.
        let _ = child.stdin.take().unwrap().write_all(b"in\n");
        let out = child.wait_with_output().unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    #[test]
    fn a_command_read_from_a_file_runs_as_it_would_on_the_command_line() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("it's \"a\" é $x.sh");
        for command in [
            "",
            "# only a comment",
            r#"echo 'a\\b' "q\"$HOME" é `echo c` \$x {1,2} %"#,
            r#"echo "$0" $# "$1""#,
            "read x; echo \"[$x]\"",
            "set -e; false; echo no",
            "trap 'echo bye' EXIT; exit 4",
            "exec echo hi",
            "false\n\n",
            "nosuchcommand",
            "echo a\nif then\necho b",
            "if then",
            // What is at the very end counts: a `\`, and blank lines.
            "echo a\\",
            "echo a\\\n",
            "cat <<E\nhalf\n\n\n",
            // What the command starts sees nothing of the loader's.
            "env | grep -ci factory_command",
        ] {
            for flag in ["-c", "-lc"] {
                let (code, stdout, stderr) = bash(&[flag, command, "name", "an arg"], None);
                save_command(&file, command).unwrap();
                let loaded = bash(&[flag, LOAD_COMMAND, "name", "an arg"], Some(&file));
                let expected = (code, stdout, stderr.replace(": -c:", ": eval:"));
                assert_eq!(loaded, expected, "bash {flag} {command:?}");
                assert!(!file.exists(), "left behind by {command:?}");
            }
        }
    }

    #[test]
    fn a_command_that_cannot_be_read_whole_is_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("run-1.sh");
        let (code, stdout, stderr) = bash(&["-c", LOAD_COMMAND], Some(&file));
        let argv = [
            dir.path().join(HELPER).to_string_lossy().into_owned(),
            "run".into(),
            r"C:\helper\run-1.json".into(),
        ];
        let why = never_ran(&argv, code, &stderr).unwrap();
        assert_eq!(why, format!("{NOT_RUN}its command could not be read"));
        assert_eq!(stdout, "");

        assert!(save_command(&file, "echo a\0b").is_err());
        assert!(!file.exists());
    }

    #[test]
    fn a_namespace_is_refused_on_windows_rather_than_dropped() {
        let root = Path::new("/mnt/c/test-namespace");
        let enter = vec!["nsenter".to_string()];
        let start = |enter| shell("job", root, enter, &["-c", "true"], vec![]);
        assert_eq!(start(enter.clone()).unwrap().0[0], "nsenter");
        register(root, r"C:\test-namespace");
        let why = start(enter).unwrap_err().to_string();
        assert!(why.contains("Linux features"), "{why}");
    }

    #[test]
    fn the_helper_builds_from_a_workspace_of_its_own_two_crates() {
        let manifest: toml_edit::DocumentMut = workspace_manifest().parse().unwrap();
        let workspace = manifest["workspace"].as_table().unwrap();
        assert_eq!(workspace["members"].as_array().unwrap().len(), 2);
        assert!(workspace.contains_key("lints"));
    }
}
