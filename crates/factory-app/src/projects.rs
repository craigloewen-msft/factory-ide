//! External Windows checkouts registered for one open folder. Only the path
//! and ID are remembered: Git, the mount and the stack are checked on open.
use crate::{api, mock, profile, scan};
use factory_core::{City, CityId, Kingdom, WindowsProject};
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
};

fn enabled(root: &Path, sandbox: bool) -> bool {
    !sandbox && root.is_dir() && !mock::is_proving_ground(root)
}

fn read(file: &Path) -> Result<Vec<WindowsProject>, String> {
    match fs::read(file) {
        Ok(data) => {
            serde_json::from_slice(&data).map_err(|e| format!("Invalid projects.json: {e}"))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(format!("Cannot read projects.json: {e}")),
    }
}

fn save(file: &Path, projects: &[WindowsProject]) -> Result<(), String> {
    let mut records = projects.to_vec();
    for p in &mut records {
        p.error = None;
    }
    let bytes = serde_json::to_vec_pretty(&records).map_err(|e| e.to_string())?;
    let tmp = file.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    fs::write(&tmp, bytes)
        .and_then(|_| fs::rename(&tmp, file))
        .map_err(|e| format!("Cannot save projects.json: {e}"))
}

fn translate(path: &str) -> Result<PathBuf, String> {
    let out = Command::new("wslpath")
        .args(["-u", path])
        .output()
        .map_err(|_| "Run the Factory in WSL with wslpath installed.")?;
    if !out.status.success() {
        return Err("WSL could not translate this Windows path.".into());
    }
    Ok(PathBuf::from(
        String::from_utf8_lossy(&out.stdout).trim_end(),
    ))
}

fn resolve(
    path: &str,
    translate: impl Fn(&str) -> Result<PathBuf, String>,
) -> Result<PathBuf, String> {
    if !matches!(path.as_bytes(), [drive, b':', b'\\' | b'/', _, ..] if drive.is_ascii_alphabetic())
        || path.chars().any(char::is_control)
        || path.split(['/', '\\']).any(|c| c == "..")
    {
        return Err(r"Enter an absolute Windows path, such as C:\dev\my-app.".into());
    }
    let target = translate(path)?;
    let dir = target
        .canonicalize()
        .map_err(|_| "Checkout unavailable. Check the path and drive, then retry.")?;
    if !target.is_absolute() || !dir.join(".git").exists() {
        return Err("Choose the root of a Git checkout, not a file or subfolder.".into());
    }
    let git = Command::new("git")
        .current_dir(&dir)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|e| format!("Cannot run WSL Git: {e}"))?;
    if !git.status.success() || Path::new(String::from_utf8_lossy(&git.stdout).trim_end()) != dir {
        return Err("WSL Git could not verify the checkout root. Check git status in WSL.".into());
    }
    Ok(dir)
}

fn inspect(root: &Path, cities: &[City], id: &CityId, dir: &Path) -> Result<City, String> {
    let name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("Invalid project name.")?;
    if cities.iter().any(|c| {
        c.id != *id
            && (c.name.eq_ignore_ascii_case(name)
                || c.checkout(root).canonicalize().is_ok_and(|p| p == dir))
    }) {
        return Err(format!(
            "{name} or its checkout is already listed in this folder."
        ));
    }
    let mut project = scan::inspect(dir, name);
    project.id = id.clone();
    project.path = dir.to_str().ok_or("Invalid checkout path.")?.into();
    Ok(project)
}

pub(crate) fn load(root: &Path, cities: &mut Vec<City>) -> Option<Vec<WindowsProject>> {
    if !enabled(root, api::sandbox_enforced()) {
        return None;
    }
    let file = profile::kingdom_dir(root).join("projects.json");
    let mut projects = read(&file).unwrap_or_else(|e| {
        leptos::logging::warn!("{e}");
        vec![]
    });
    restore(root, cities, &mut projects, translate);
    connect(cities, &projects);
    Some(projects)
}

/// Sends the work of every project that is there to Windows. After they are
/// inspected, not before: opening the folder must not wait for the helper.
fn connect(cities: &[City], projects: &[WindowsProject]) {
    for p in projects.iter().filter(|p| p.error.is_none()) {
        if let Some(city) = cities.iter().find(|c| c.id == p.id) {
            crate::windows::register(Path::new(&city.path), &p.path);
        }
    }
}

fn restore(
    root: &Path,
    cities: &mut Vec<City>,
    projects: &mut [WindowsProject],
    translate: impl Fn(&str) -> Result<PathBuf, String>,
) {
    for p in projects {
        p.error = None;
        if !p.id.is_windows() || cities.iter().any(|c| c.id == p.id) {
            p.error = Some("Invalid or duplicate registration ID.".into());
            continue;
        }
        match resolve(&p.path, &translate).and_then(|dir| inspect(root, cities, &p.id, &dir)) {
            Ok(city) => cities.push(city),
            Err(error) => p.error = Some(error),
        }
    }
}

// Dot-prefixed IDs cannot collide with a local project: the scanner skips
// hidden folders. A later local folder of the same name never inherits work.
fn prepare(
    root: &Path,
    cities: &[City],
    projects: &[WindowsProject],
    path: &str,
    dir: &Path,
) -> Result<(City, WindowsProject), String> {
    let mut project = projects
        .iter()
        .find(|p| {
            p.path.eq_ignore_ascii_case(path)
                || cities
                    .iter()
                    .any(|c| c.id == p.id && c.checkout(root) == dir)
        })
        .cloned()
        .unwrap_or_else(|| WindowsProject {
            id: CityId::new(format!(
                "{}{}",
                CityId::WINDOWS_PREFIX,
                uuid::Uuid::new_v4()
            )),
            path: path.into(),
            error: None,
        });
    if projects.iter().any(|p| {
        p.id != project.id
            && p.path.rsplit(['/', '\\']).next().is_some_and(|name| {
                dir.file_name()
                    .is_some_and(|n| name.eq_ignore_ascii_case(&n.to_string_lossy()))
            })
    }) {
        return Err(
            "That project name is already registered. Remove the old registration first.".into(),
        );
    }
    project.error = None;
    let city = inspect(root, cities, &project.id, dir)?;
    Ok((city, project))
}

fn check_open(k: &Kingdom, root: &Path) -> Result<(), String> {
    if !k.is_open() || k.sandbox || k.windows_projects.is_none() || Path::new(&k.root) != root {
        return Err("Open a real project folder and refresh before changing registrations.".into());
    }
    Ok(())
}

fn apply(
    k: &mut Kingdom,
    file: &Path,
    add: Option<(City, WindowsProject)>,
    remove: Option<CityId>,
) -> Result<(), String> {
    let projects = k
        .windows_projects
        .as_mut()
        .ok_or("External projects are disabled.")?;
    let mut next = projects.clone();
    let id = match (&add, remove) {
        (Some((_, p)), None) => p.id.clone(),
        (None, Some(id)) if projects.iter().any(|p| p.id == id) => {
            if k.items
                .iter()
                .any(|i| i.project == id && !i.state.is_settled())
                || k.plans.iter().any(|p| p.city == id && p.is_live())
                || k.requests
                    .iter()
                    .any(|r| r.project == id && r.state.is_open())
            {
                return Err("Finish the open work for this project before removing it.".into());
            }
            id
        }
        _ => return Err("Select one Windows project.".into()),
    };
    next.retain(|p| p.id != id);
    if let Some((_, p)) = &add {
        next.push(p.clone());
    }
    save(file, &next)?;
    *projects = next;
    k.cities.retain(|c| c.id != id);
    if let Some((city, _)) = add {
        k.cities.push(city);
    }
    Ok(())
}

pub(crate) fn change(
    root: &Path,
    path: Option<String>,
    remove: Option<CityId>,
) -> Result<(Vec<City>, Vec<WindowsProject>), String> {
    if !enabled(root, api::sandbox_enforced()) {
        return Err("External projects are disabled.".into());
    }
    // Do not keep the engine lock across a Windows filesystem scan.
    let (cities, projects) = {
        let k = api::lock().map_err(|e| e.to_string())?;
        check_open(&k, root)?;
        (
            k.cities.clone(),
            k.windows_projects.clone().unwrap_or_default(),
        )
    };
    let file = profile::kingdom_dir(root).join("projects.json");
    let add = path
        .map(|path| {
            let path = path.trim().trim_end_matches(['/', '\\']);
            prepare(root, &cities, &projects, path, &resolve(path, translate)?)
        })
        .transpose()?;
    let mut k = api::lock().map_err(|e| e.to_string())?;
    check_open(&k, root)?;
    if k.windows_projects.as_ref() != Some(&projects)
        || !read(&file)?
            .iter()
            .map(|p| (&p.id, &p.path))
            .eq(projects.iter().map(|p| (&p.id, &p.path)))
    {
        return Err("Projects changed. Reopen this folder and try again.".into());
    }
    apply(&mut k, &file, add, remove)?;
    connect(&k.cities, k.windows_projects.as_deref().unwrap_or_default());
    crate::windows::warm();
    Ok((
        k.cities.clone(),
        k.windows_projects.clone().unwrap_or_default(),
    ))
}

/// The one-shot CLI uses the same validation, discovery and write path.
pub fn register(root: &Path, path: &str) -> Result<City, String> {
    if !enabled(root, api::sandbox_enforced()) {
        return Err("Open a real dev folder outside sandbox mode.".into());
    }
    let mut k = Kingdom::unopened();
    k.root = root.to_string_lossy().into_owned();
    k.cities = scan::scan_kingdom(root).map_err(|e| e.to_string())?;
    k.windows_projects = load(root, &mut k.cities);
    let path = path.trim().trim_end_matches(['/', '\\']);
    let projects = k
        .windows_projects
        .as_deref()
        .ok_or("External projects disabled.")?;
    let file = profile::kingdom_dir(root).join("projects.json");
    read(&file)?;
    let add = prepare(root, &k.cities, projects, path, &resolve(path, translate)?)?;
    let city = add.0.clone();
    apply(&mut k, &file, Some(add), None)?;
    Ok(city)
}

#[cfg(test)]
mod tests {
    use super::*;
    use factory_core::{CityKind, Isolation, ModelChoice, Plan, PlanId, Workspace, WorkspaceMode};

    #[test]
    fn only_absolute_drive_paths_to_git_roots_are_accepted() {
        let tmp = tempfile::tempdir().unwrap();
        for bad in [
            "",
            "app",
            "C:app",
            "/mnt/c/app",
            r"\\server\share",
            r"C:\..\app",
        ] {
            assert!(resolve(bad, |_| panic!("invalid input reached wslpath")).is_err());
        }
        for input in [r"C:\My App", "d:/My App"] {
            let dir = tmp.path().join("demo");
            assert!(resolve(input, |_| Ok(dir.clone())).is_err());
            fs::create_dir_all(&dir).unwrap();
            assert!(resolve(input, |_| Ok(dir.clone())).is_err());
            fs::write(dir.join(".git"), "not a repository").unwrap();
            assert!(resolve(input, |_| Ok(dir.clone())).is_err());
        }
    }

    #[test]
    fn external_projects_require_the_same_real_open_folder() {
        let root = tempfile::tempdir().unwrap();
        let mut k = Kingdom::unopened();
        assert!(!enabled(root.path(), true));
        assert!(enabled(root.path(), false));
        assert!(check_open(&k, root.path()).is_err());
        k.root = root.path().to_string_lossy().into_owned();
        k.windows_projects = Some(vec![]);
        assert!(check_open(&k, root.path()).is_ok());
        assert!(check_open(&k, &root.path().join("other")).is_err());
        fs::write(root.path().join(mock::MARKER), "").unwrap();
        assert!(!enabled(root.path(), false));
        k.sandbox = true;
        assert!(check_open(&k, root.path()).is_err());
    }

    #[tokio::test]
    async fn registration_survives_reopen_and_routes_work_to_the_original_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let _profile = profile::testing::Profile::at(&tmp.path().join("profile"));
        let root = tmp.path().join("dev");
        fs::create_dir_all(root.join("local")).unwrap();
        let dir = tmp.path().join("My App");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("Cargo.toml"), "").unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["add", "Cargo.toml"],
            &[
                "-c",
                "user.email=a@example.org",
                "-c",
                "user.name=test",
                "commit",
                "-qm",
                "first",
            ],
        ] {
            assert!(Command::new("git")
                .current_dir(&dir)
                .args(args)
                .status()
                .unwrap()
                .success());
        }
        let path = r"C:\dev\My App";
        let translate = |p: &str| {
            assert_eq!(p, path);
            Ok(dir.clone())
        };
        let resolved = resolve(path, translate).unwrap();
        let file = profile::kingdom_dir(&root).join("projects.json");
        let mut k = Kingdom::unopened();
        k.root = root.to_string_lossy().into_owned();
        k.cities = scan::scan_kingdom(&root).unwrap();
        k.windows_projects = Some(vec![]);
        for _ in 0..2 {
            let add = prepare(
                &root,
                &k.cities,
                k.windows_projects.as_ref().unwrap(),
                path,
                &resolved,
            )
            .unwrap();
            apply(&mut k, &file, Some(add), None).unwrap();
        }
        let mut records = read(&file).unwrap();
        assert_eq!(records.len(), 1);
        let id = records[0].id.clone();
        assert_eq!(k.cities.len(), 2);
        assert!(
            read(&profile::kingdom_dir(tmp.path()).join("projects.json"))
                .unwrap()
                .is_empty()
        );
        k.cities = scan::scan_kingdom(&root).unwrap();
        restore(&root, &mut k.cities, &mut records, translate);
        let project = k.city(&id).unwrap();
        assert_eq!(project.kind, CityKind::Rust);
        assert_eq!(k.project_label(project), "My App · Windows");
        assert_eq!(project.checkout(&root), resolved);
        let tree =
            crate::worktree::prepare(&project.checkout(&root), &WorkspaceMode::Fresh, "demo")
                .await
                .unwrap();
        assert!(Path::new(&tree.path).starts_with(dir.join(".kingdom")));
        assert!(!root.join("My App").exists());
        k.plans.push(Plan::opened(
            PlanId::new("example"),
            id.clone(),
            "example",
            &ModelChoice::new("mock", None),
            Workspace::in_place(&tree.path),
            Isolation::Shared,
        ));
        assert!(apply(&mut k, &file, None, Some(id.clone())).is_err());
        k.plans.clear();
        let mut local = scan::scan_kingdom(&root).unwrap();
        restore(&root, &mut local, &mut records, |_| Err("offline".into()));
        assert!(records[0].error.is_some());
        assert_eq!(local.len(), 1);
        fs::create_dir(root.join("My App")).unwrap();
        local = scan::scan_kingdom(&root).unwrap();
        restore(&root, &mut local, &mut records, translate);
        assert!(records[0].error.is_some());
        assert!(local.iter().all(|c| c.id != id));
        apply(&mut k, &file, None, Some(id)).unwrap();
        assert!(read(&file).unwrap().is_empty());
        assert!(dir.join("Cargo.toml").exists());
    }
}
