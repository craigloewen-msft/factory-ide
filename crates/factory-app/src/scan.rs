//! Filesystem scanning: turning a real dev folder into a Kingdom.
//!
//! Server-only. This is the one place where the metaphor touches the disk.

use factory_core::{City, CityId, CityKind};
use std::path::Path;

/// Directories that are never projects and are expensive to walk.
///
pub(crate) const SKIP_DIRS: &[&str] = &[
    "node_modules",
    "target",
    ".git",
    // A city's own `.kingdom/` holds the worktrees plans are cut into, which
    // are entire further copies of the project. Expensive to walk, and on
    // the rail actively confusing: a plan browsing its own workspace
    // would be offered every *other* plan's checkout beneath it.
    ".kingdom",
    ".svn",
    "dist",
    "build",
    "venv",
    ".venv",
    "__pycache__",
    ".next",
    ".cache",
    "vendor",
];

/// Scans a dev folder, treating each immediate subdirectory as a city.
///
/// Only one level down: the kingdom is a flat collection of projects. Nested
/// structures (`work/`, `personal/`) would need districts, which is a
/// deliberate later decision rather than something to guess at now.
pub fn scan_kingdom(root: &Path) -> std::io::Result<Vec<City>> {
    let mut cities = Vec::new();

    for entry in std::fs::read_dir(root)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();

        if !path.is_dir() {
            continue;
        }

        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };

        // Hidden folders and known build detritus are not projects.
        if name.starts_with('.') || SKIP_DIRS.contains(&name) {
            continue;
        }

        cities.push(inspect(&path, name));
    }

    // Alphabetical, so map positions stay stable across scans.
    cities.sort_by_key(|c| c.name.to_lowercase());
    Ok(cities)
}

/// What a project is, from a few marker files in its root.
///
/// Deliberately shallow: nothing the user sees needs the project's file tree,
/// and walking every project on every open was the costliest thing an open did.
pub(crate) fn inspect(path: &Path, name: &str) -> City {
    City {
        id: CityId::new(name),
        name: name.to_string(),
        path: name.to_string(),
        kind: detect_kind(path),
        has_git: path.join(".git").exists(),
        // Real git status needs a git library or subprocess; deferred until
        // the agent layer is real, since that is what will make it matter.
        dirty_files: 0,
    }
}

/// Infers a project's stack from marker files in its root.
fn detect_kind(path: &Path) -> CityKind {
    let has = |f: &str| path.join(f).exists();

    let mut kinds = Vec::new();
    if has("Cargo.toml") {
        kinds.push(CityKind::Rust);
    }
    if has("package.json") {
        kinds.push(CityKind::Node);
    }
    if has("pyproject.toml") || has("requirements.txt") || has("setup.py") {
        kinds.push(CityKind::Python);
    }
    if has("go.mod") {
        kinds.push(CityKind::Go);
    }

    match kinds.len() {
        0 => CityKind::Unknown,
        1 => kinds[0],
        _ => CityKind::Mixed,
    }
}
