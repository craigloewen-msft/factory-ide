//! A `/tmp` of a plan's own, so that two agents picking the same scratch name
//! do not overwrite each other.
//!
//! Where a plan's temporary files go depends on what it runs in:
//!
//! - **Its own network, the user's files.** The holder mounts a folder in the
//!   plan's workspace over `/tmp`. See [`holder_script`].
//! - **Its own filesystem.** `/tmp` is private already: see [`super::mount`].
//! - **The machine's network.** There is no mount namespace, so `TMPDIR` names
//!   a folder of the plan's own instead. See [`own_folder`].
//!
//! The first is a mount and not only a `TMPDIR` because an agent types `/tmp`
//! itself, and because Cargo and Git take a temporary project inside a
//! workspace for part of it.

use super::mount::shell_quote;
use factory_core::PlanId;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

const TMP: &str = "/tmp";

/// Where a plan sees the machine's own `/tmp`, read-only.
pub const MACHINE_TMP: &str = "/tmp/.machine";

/// Where a plan's temporary files are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TempFiles {
    /// In a private `/tmp` that only the plan can see.
    Sealed,
    /// In a private `/tmp`, which is this folder of its workspace.
    Private(PathBuf),
    /// In the machine's `/tmp`, in this folder named by `TMPDIR`.
    Own(PathBuf),
}

/// The folder in a workspace that is a plan's `/tmp`. Named by plan because
/// plans working in place share a workspace.
pub fn private_folder(plan: &PlanId, workspace: &Path) -> PathBuf {
    workspace
        .join(".kingdom/tmp")
        .join(super::sanitise(plan.as_str()))
}

fn own_root() -> PathBuf {
    let uid = unsafe { libc::getuid() };
    std::env::temp_dir().join(format!("factory-tmp-{uid}"))
}

/// The folder a plan with no private `/tmp` keeps its temporary files in. Short,
/// because a Unix socket's whole path has to fit in 107 characters.
pub fn own_folder(plan: &PlanId) -> PathBuf {
    let name = crate::tools::tmux::fingerprint(plan.as_str());
    own_root().join(format!("{name:016x}"))
}

/// Makes a folder nobody else on this machine can read. An error if something
/// that is not ours is there already, since `/tmp` is open to every account.
pub fn make_private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};

    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let found = std::fs::symlink_metadata(dir)?;
    if !found.is_dir() || found.uid() != unsafe { libc::getuid() } {
        return Err(std::io::Error::other(format!(
            "{} belongs to somebody else",
            dir.display()
        )));
    }
    Ok(())
}

/// Makes an [`own_folder`], and gives it back if it can be used.
pub fn make_own_folder(dir: &Path) -> Option<PathBuf> {
    make_private(&own_root())
        .and_then(|()| make_private(dir))
        .map_err(|e| leptos::logging::warn!("no temporary folder could be made: {e}"))
        .ok()?;
    Some(dir.to_path_buf())
}

/// `sccache` with this server's own `TMPDIR`, for a plan on the machine's
/// network. Its background server is shared by every plan there and keeps the
/// `TMPDIR` it was started with, so it would fail once that plan's was deleted.
///
/// Called `sccache` because the `cc` crate looks for that name.
pub fn sccache() -> std::io::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;

    let script = format!(
        "#!/bin/sh\nTMPDIR={} exec sccache \"$@\"\n",
        shell_quote(&std::env::temp_dir().to_string_lossy())
    );
    let root = own_root();
    make_private(&root)?;
    let path = root.join("sccache");
    if std::fs::read_to_string(&path).is_ok_and(|there| there == script) {
        return Ok(path);
    }
    // Renamed into place: another plan may be running it.
    let new = root.join(format!("sccache-{}", uuid::Uuid::new_v4()));
    std::fs::write(&new, script)?;
    std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&new, &path)?;
    Ok(path)
}

/// What of the machine's `/tmp` a plan keeps at its usual path.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Shared {
    path: PathBuf,
    /// Whether the plan is refused without it.
    needed: bool,
}

/// `needed` and then `wanted`, less whatever is not in `/tmp` or is inside
/// something already listed.
fn shared(needed: Vec<PathBuf>, wanted: Vec<PathBuf>) -> Vec<Shared> {
    let mut out: Vec<Shared> = Vec::new();
    let all = needed
        .into_iter()
        .map(|path| (path, true))
        .chain(wanted.into_iter().map(|path| (path, false)));
    let mut all: Vec<_> = all
        .filter(|(path, _)| path.starts_with(TMP) && path != Path::new(TMP))
        .filter(|(path, _)| !path.components().any(|c| c.as_os_str() == ".."))
        .collect();
    // A folder comes before what is in it, and is needed if that is.
    all.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    for (path, needed) in all {
        match out.iter_mut().find(|held| path.starts_with(&held.path)) {
            Some(held) => held.needed |= needed,
            None => out.push(Shared { path, needed }),
        }
    }
    out
}

/// The paths in `/tmp` that this server's environment names, such as an SSH
/// agent's socket. What a plan inherits from it must still be there.
fn named_in(environment: impl Iterator<Item = (OsString, OsString)>) -> Vec<PathBuf> {
    const NOT_THESE: [&str; 5] = ["TMPDIR", "TMP", "TEMP", "PWD", "OLDPWD"];
    environment
        .filter(|(name, _)| !NOT_THESE.iter().any(|skip| name == skip))
        .flat_map(|(_, value)| {
            // Apart at `:` for a list and `=` and `,` for a D-Bus address.
            value
                .to_string_lossy()
                .split([':', '=', ','])
                .filter(|part| part.starts_with("/tmp/"))
                .map(PathBuf::from)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Makes a plan's `/tmp` and says how its holder is to mount it.
pub(super) fn prepare(
    plan: &PlanId,
    workspace: &Path,
    project: Option<&Path>,
) -> std::io::Result<(PathBuf, String)> {
    if [Some(workspace), project].contains(&Some(Path::new(TMP))) {
        return Err(std::io::Error::other("the project is /tmp itself"));
    }
    let folder = private_folder(plan, workspace);
    make_private(&folder)?;

    let mut needed = vec![super::mount::tmux_socket_dir()];
    for path in [Some(workspace), project].into_iter().flatten() {
        needed.push(path.to_path_buf());
        // A link into `/tmp` needs what it leads to.
        needed.extend(std::fs::canonicalize(path));
    }
    let mut wanted = named_in(std::env::vars_os());
    wanted.extend(["/tmp/.X11-unix", "/tmp/.ICE-unix"].map(PathBuf::from));
    wanted.retain(|path| path.exists());

    let script = holder_script(&folder, &shared(needed, wanted));
    Ok((folder, script))
}

/// Mounts `folder` over `/tmp`, for a shell that has `set -e` and a `/proc`.
///
/// The machine's `/tmp` is kept on `/sys` meanwhile, which every machine has
/// and nothing here reads. Not in `folder`: that is in the workspace, where a
/// `rm -rf .kingdom` would reach through whatever was left mounted.
fn holder_script(folder: &Path, shared: &[Shared]) -> String {
    let mut out = format!(
        "mount --rbind {TMP} /sys\nmount --bind {} {TMP}\n",
        shell_quote(&folder.to_string_lossy())
    );
    for Shared { path, needed } in shared {
        let inside = path.strip_prefix(TMP).expect("only what is in /tmp");
        let from = shell_quote(&Path::new("/sys").join(inside).to_string_lossy());
        let to = shell_quote(&path.to_string_lossy());
        if *needed {
            // The tmux folder is made when a window is first opened.
            out.push_str(&format!(
                "mkdir -p {from} {to}\nmount --rbind {from} {to}\n"
            ));
        } else {
            out.push_str(&format!(
                "{{ if [ -d {from} ]; then mkdir -p {to}; \
                 else mkdir -p \"$(dirname {to})\" && touch {to}; fi \
                 && mount --rbind {from} {to}; }} || true\n"
            ));
        }
    }
    // Read-only, with everything mounted in it, or not there at all. The flags
    // it already has must be named again, or the kernel refuses.
    out.push_str(&format!(
        r#"mkdir -p {MACHINE_TMP}
mount --rbind /sys {MACHINE_TMP}
cat /proc/self/mountinfo | while read -r _ _ _ _ at has _; do
    at=$(printf '%b' "$at")
    case "$at/" in {MACHINE_TMP}/*) ;; *) continue ;; esac
    flags=ro
    for flag in nosuid nodev noexec; do
        case ",$has," in *",$flag,"*) flags="$flags,$flag" ;; esac
    done
    mount -o "remount,bind,$flags" "$at" || exit 1
done || umount -l {MACHINE_TMP}
umount -l /sys
"#
    ));
    out
}

/// Deletes a finished plan's temporary files. Best effort.
pub async fn forget(plan: &PlanId, workspace: &Path) {
    let private = private_folder(plan, workspace);
    let own = own_folder(plan);
    let _ = tokio::task::spawn_blocking(move || {
        if crate::windows::project(&private).is_none() {
            make_removable(&private);
        }
        make_removable(&own);
        let _ = crate::disk::remove_dir_all(&private);
        let _ = std::fs::remove_dir_all(&own);
    })
    .await;
}

/// Lets everything under `dir` be deleted. A read-only folder, such as Go's
/// module cache, otherwise keeps what is in it, and its worktree with it.
pub fn make_removable(dir: &Path) {
    use std::os::unix::fs::PermissionsExt as _;

    let Ok(found) = std::fs::symlink_metadata(dir) else {
        return;
    };
    if !found.is_dir() {
        return;
    }
    let mode = found.permissions().mode();
    if mode & 0o700 != 0o700 {
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o700));
    }
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        make_removable(&entry.path());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn paths(of: &[&str]) -> Vec<PathBuf> {
        of.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn only_what_is_in_tmp_is_shared_and_only_once() {
        let shared = shared(
            paths(&["/tmp/city/.kingdom/p1", "/home/him/city", "/tmp"]),
            paths(&["/tmp/city", "/tmp/ssh-a/agent.1", "/tmp/../etc", "/tmpfoo"]),
        );
        let shared: Vec<_> = shared
            .iter()
            .map(|s| (s.path.to_str().unwrap(), s.needed))
            .collect();
        // The workspace comes with the project around it, which is then needed.
        assert_eq!(shared, [("/tmp/city", true), ("/tmp/ssh-a/agent.1", false)]);
    }

    #[test]
    fn what_the_environment_names_in_tmp_is_found() {
        let environment = [
            ("SSH_AUTH_SOCK", "/tmp/ssh-a/agent.1"),
            (
                "DBUS_SESSION_BUS_ADDRESS",
                "unix:path=/tmp/dbus-x,guid=0123",
            ),
            ("PATH", "/usr/bin:/tmp/tools/bin"),
            ("HOME", "/home/him"),
            ("TMPDIR", "/tmp/a-parents-own"),
        ]
        .map(|(name, value)| (OsString::from(name), OsString::from(value)));
        assert_eq!(
            named_in(environment.into_iter()),
            paths(&["/tmp/ssh-a/agent.1", "/tmp/dbus-x", "/tmp/tools/bin"])
        );
    }

    #[test]
    fn a_folder_is_only_ours_to_use_if_we_own_it() {
        let dir = tempfile::tempdir().unwrap();
        let ours = dir.path().join("ours");
        for _ in 0..2 {
            make_private(&ours).unwrap();
        }
        let mode = std::fs::metadata(&ours).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);

        // As another account could leave in `/tmp`, to be written through.
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&ours, &link).unwrap();
        assert!(make_private(&link).is_err());
    }

    #[test]
    fn a_project_that_is_tmp_itself_is_refused() {
        let plan = PlanId::new("plan-in-tmp");
        assert!(prepare(&plan, Path::new("/tmp"), None).is_err());
    }

    #[tokio::test]
    async fn a_finished_plan_leaves_no_temporary_files() {
        let dir = tempfile::tempdir().unwrap();
        let plan = PlanId::new(format!("plan-tmp-gone-{}", uuid::Uuid::new_v4()));
        let other = PlanId::new("plan-still-working");
        let mine = private_folder(&plan, dir.path());
        let theirs = private_folder(&other, dir.path());
        let own = make_own_folder(&own_folder(&plan)).unwrap();
        for folder in [&mine, &theirs, &own] {
            // As Go leaves its module cache.
            let module = folder.join("mod/pkg");
            std::fs::create_dir_all(&module).unwrap();
            std::fs::write(module.join("go.mod"), "module x").unwrap();
            for read_only in [&module, &folder.join("mod")] {
                std::fs::set_permissions(read_only, std::fs::Permissions::from_mode(0o555))
                    .unwrap();
            }
        }
        // Not to be followed: what it leads to is somebody else's.
        std::os::unix::fs::symlink(&theirs, mine.join("link")).unwrap();

        forget(&plan, dir.path()).await;

        assert!(!mine.exists() && !own.exists());
        let kept = std::fs::metadata(theirs.join("mod")).unwrap();
        assert_eq!(kept.permissions().mode() & 0o777, 0o555);
        make_removable(&theirs);
    }

    /// `sccache` must not be started with a folder that goes with one plan.
    #[test]
    fn sccache_is_given_this_servers_own_temporary_folder() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("sccache");
        std::fs::write(&program, "#!/bin/sh\necho \"$TMPDIR|$*\"\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();

        let out = std::process::Command::new(sccache().unwrap())
            .args(["rustc", "--edition 2021"])
            .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
            .env("TMPDIR", "/tmp/of-one-plan")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            format!("{}|rustc --edition 2021", std::env::temp_dir().display())
        );
    }

    /// What has to cross into a private `/tmp`, and what must not come back.
    #[tokio::test]
    #[ignore = "creates a real namespace; needs slirp4netns and user namespaces"]
    async fn the_machines_tmp_can_be_read_and_not_changed() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().canonicalize().unwrap();
        assert!(workspace.starts_with(TMP), "a project in /tmp is the point");
        let users = tempfile::Builder::new().prefix("users-").tempdir().unwrap();
        std::fs::write(users.path().join("note"), "his").unwrap();
        let socket = users.path().join("agent.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let _ = client.and_then(|mut c| c.write_all(b"answered"));
            }
        });

        let plan = PlanId::new(format!("plan-machine-tmp-{}", uuid::Uuid::new_v4()));
        let request = crate::namespaces::Request {
            workspace: workspace.clone(),
            ..crate::namespaces::Request::network_only()
        };
        crate::namespaces::ensure(&plan, &request)
            .await
            .expect("a namespace must come up");
        let run = |script: &str| {
            let enter = crate::namespaces::enter_prefix(&plan);
            let out = std::process::Command::new(&enter[0])
                .args(&enter[1..])
                .args(["bash", "-c", script])
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (said, String::from_utf8_lossy(&out.stderr).to_string())
        };
        let there = Path::new(MACHINE_TMP).join(users.path().strip_prefix(TMP).unwrap());
        let there = there.display();

        let read = run(&format!("cat {there}/note"));
        let changed = run(&format!("rm -f {there}/note; echo mine > {there}/note"));
        let hidden = run(&format!("ls {}", users.path().display()));
        let asked = run(&format!(
            "python3 -c \"import socket; s = socket.socket(socket.AF_UNIX); \
             s.connect('{there}/agent.sock'); print(s.recv(99).decode())\""
        ));
        let here = run("pwd; touch made-inside; echo x > /tmp/scratch; ls /sys/kernel | head -1");
        let scratch = private_folder(&plan, &workspace).join("scratch");
        let seen_outside = std::fs::read_to_string(&scratch);
        let note = std::fs::read_to_string(users.path().join("note"));
        crate::namespaces::shutdown(&plan);

        assert_eq!(read.0, "his", "{}", read.1);
        assert!(changed.1.contains("Read-only file system"), "{}", changed.1);
        assert_eq!(note.unwrap(), "his");
        assert_eq!(hidden.0, "", "only where it says it is the machine's");
        assert_eq!(asked.0, "answered", "{}", asked.1);
        assert!(here.0.starts_with(workspace.to_str().unwrap()), "{here:?}");
        assert!(here.0.lines().count() > 1, "/sys is as it was: {here:?}");
        assert!(workspace.join("made-inside").exists());
        assert_eq!(seen_outside.unwrap().trim(), "x", "the file tools read it");
    }
}
