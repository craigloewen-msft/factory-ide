//! Carries compiled third-party crates from one Cargo target directory to the
//! next, so a new worktree does not start by compiling them all again.
//!
//! Only packages with a `source` in `Cargo.lock` are carried. Cargo decides
//! whether a workspace's own crate is fresh by modification times, so one built
//! in another checkout can pass for this one's and its old program be run.
//!
//! Nor is a package carried if what it built names the old target directory,
//! which is about to go: see [`tied`].
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, TryLockError};
use std::io::{self, Error};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

/// Its modification time is when the first of a line of copies was compiled.
const STARTED: &str = ".seed-started";

/// Old versions and toolchains pile up as a seed is passed on, so a line of
/// copies ends after this long and the next one starts from nothing.
const LIFETIME: Duration = Duration::from_secs(14 * 24 * 60 * 60);

/// Cargo holds these while it builds in a profile's directory. The first is in
/// every version, and is how a profile's directory is recognised here.
const CARGO_LOCKS: [&str; 3] = [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"];

const COPIERS: usize = 8;

/// Moves the third-party crates in the target directory `from` to `to`,
/// replacing what is there unless that holds more. `lockfile` is the
/// `Cargo.lock` that `from` was built with. `from` needs a name found nowhere
/// else, such as a plan's id: a package that mentions it is left behind. If it
/// fails, both are as they were.
pub fn keep(from: &Path, to: &Path, lockfile: &Path) -> io::Result<()> {
    if expired(from) {
        return Ok(());
    }
    let lockfile = fs::read_to_string(lockfile).map_err(naming(lockfile))?;
    let mut packages = third_party(&lockfile);
    let profiles = profiles(from)?;
    let _idle = lock(&profiles)?;
    let tied = tied(from, &profiles)?;
    packages.retain(|name| !tied.contains(*name));
    let found = select(&profiles, &packages)?;
    let held = match expired(to) {
        true => 0,
        false => select(&self::profiles(to)?, &packages)?.len(),
    };
    if found.is_empty() || found.len() < held {
        return Ok(());
    }

    let filling = beside(to)?;
    let mut moved = Vec::new();
    let done = loose(from, &profiles)
        .and_then(|loose| {
            let found = found.into_iter().chain(loose).collect();
            gather(from, &filling, &profiles, found, &mut moved)
        })
        .and_then(|()| swap(&filling, to));
    if done.is_err() {
        // What cannot be put back is left where it is, not deleted.
        let stuck = moved
            .iter()
            .rev()
            .filter(|(was, now)| fs::rename(now, was).is_err());
        if stuck.count() == 0 {
            let _ = remove(&filling);
        }
    }
    done
}

/// Moves `found` from the target directory `from` to `filling`, and adds what
/// else a target directory needs. `moved` is where each was and now is.
fn gather(
    from: &Path,
    filling: &Path,
    profiles: &[PathBuf],
    mut found: Vec<PathBuf>,
    moved: &mut Vec<(PathBuf, PathBuf)>,
) -> io::Result<()> {
    let place = |path: &Path| -> io::Result<PathBuf> {
        let path = filling.join(path.strip_prefix(from).map_err(Error::other)?);
        fs::create_dir_all(path.parent().unwrap_or(filling))?;
        Ok(path)
    };
    // Cargo writes the tag, which backups skip, only to a directory it made.
    let marks = ["CACHEDIR.TAG", STARTED].map(|name| from.join(name));
    found.extend(marks.into_iter().filter(|path| path.is_file()));
    for item in found {
        let now = place(&item)?;
        fs::rename(&item, &now).map_err(naming(&item))?;
        moved.push((item, now));
    }
    for profile in profiles {
        File::create(place(&profile.join(CARGO_LOCKS[0]))?)?;
    }
    if !filling.join(STARTED).is_file() {
        File::create(filling.join(STARTED))?;
    }
    Ok(())
}

/// Copies what [`keep`] kept into the target directory `to`. Modification times
/// come too: without them Cargo compiles much of it again. Does nothing if
/// there is nothing to copy, or it is too old.
pub fn copy(from: &Path, to: &Path) -> io::Result<()> {
    if !from.is_dir() || expired(from) {
        return Ok(());
    }
    let filling = beside(to)?;
    let done = copy_files(from, &filling).and_then(|()| swap(&filling, to));
    if done.is_err() {
        let _ = remove(&filling);
    }
    done
}

/// Where to make a directory that [`swap`] then puts in `to`'s place. So `to`
/// is only ever whole: Cargo could take half a library for a good one.
fn beside(to: &Path) -> io::Result<PathBuf> {
    let filling = to.with_extension("new");
    remove(&filling)?;
    Ok(filling)
}

/// Puts `filling` where `to` is. What was there goes only once that is done.
fn swap(filling: &Path, to: &Path) -> io::Result<()> {
    let old = to.with_extension("old");
    remove(&old)?;
    let replaced = match fs::rename(to, &old) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(naming(to)(e)),
    };
    if let Err(e) = fs::rename(filling, to) {
        if replaced {
            let _ = fs::rename(&old, to);
        }
        return Err(naming(filling)(e));
    }
    // The next swap tries again.
    let _ = remove(&old);
    Ok(())
}

fn copy_files(from: &Path, to: &Path) -> io::Result<()> {
    let mut files = Vec::new();
    list(from, to, &mut files)?;
    let next = AtomicUsize::new(0);
    let work = || -> io::Result<()> {
        while let Some((from, to)) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
            fs::copy(from, to).map_err(naming(from))?;
            // Windows' own copy keeps the time.
            #[cfg(not(windows))]
            File::open(to)?.set_modified(fs::metadata(from)?.modified()?)?;
        }
        Ok(())
    };
    std::thread::scope(|scope| {
        let copiers: Vec<_> = (0..COPIERS).map(|_| scope.spawn(work)).collect();
        copiers.into_iter().try_for_each(|copier| {
            copier
                .join()
                .unwrap_or_else(|_| Err(Error::other("a copy stopped early")))
        })
    })
}

/// Makes every directory of `from` in `to`, and lists the files to copy.
fn list(from: &Path, to: &Path, files: &mut Vec<(PathBuf, PathBuf)>) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for (name, path) in entries(from)? {
        match path.is_dir() {
            true => list(&path, &to.join(name), files)?,
            false => files.push((path, to.join(name))),
        }
    }
    Ok(())
}

fn expired(target: &Path) -> bool {
    let started = fs::metadata(target.join(STARTED)).and_then(|m| m.modified());
    started.is_ok_and(|at| {
        SystemTime::now()
            .duration_since(at)
            .is_ok_and(|age| age > LIFETIME)
    })
}

/// The packages in a `Cargo.lock` that came from a registry or a repository. A
/// name the workspace also uses is left out: the two cannot be told apart.
fn third_party(lockfile: &str) -> HashSet<&str> {
    let (mut theirs, mut ours) = (HashSet::new(), HashSet::new());
    for package in lockfile.split("[[package]]").skip(1) {
        // The last package is followed by other tables, with sources of their own.
        let lines = package.lines().take_while(|line| !line.starts_with('['));
        let field = |key: &str| lines.clone().find_map(|line| line.strip_prefix(key));
        let Some(name) = field("name = ") else {
            continue;
        };
        match field("source = ") {
            Some(_) => theirs.insert(name.trim_matches('"')),
            None => ours.insert(name.trim_matches('"')),
        };
    }
    theirs.retain(|name| !ours.contains(name));
    theirs
}

/// The directories Cargo has built a profile in, such as `debug` and
/// `front/wasm32-unknown-unknown/debug`.
fn profiles(target: &Path) -> io::Result<Vec<PathBuf>> {
    fn look(dir: &Path, deeper: u32, found: &mut Vec<PathBuf>) -> io::Result<()> {
        for (_, path) in entries(dir)? {
            if path.join(CARGO_LOCKS[0]).is_file() {
                found.push(path);
            } else if deeper > 0 && path.is_dir() {
                look(&path, deeper - 1, found)?;
            }
        }
        Ok(())
    }
    let mut found = Vec::new();
    look(target, 2, &mut found)?;
    Ok(found)
}

/// Holds Cargo's locks, or fails if a build has one.
fn lock(profiles: &[PathBuf]) -> io::Result<Vec<File>> {
    let mut held = Vec::new();
    for path in profiles
        .iter()
        .flat_map(|dir| CARGO_LOCKS.map(|name| dir.join(name)))
        .filter(|path| path.is_file())
    {
        let file = File::open(&path).map_err(naming(&path))?;
        file.try_lock().map_err(|e| match e {
            TryLockError::WouldBlock => Error::other("a build is still running in it"),
            TryLockError::Error(e) => e,
        })?;
        held.push(file);
    }
    Ok(held)
}

/// Everything Cargo wrote for `packages`. It has two layouts:
///
/// - `.fingerprint/<package>-<hash>`, `build/<package>-<hash>` and
///   `deps/<file>-<hash>.<ext>`, where the file is named for the crate rather
///   than the package, so only the hash says whose it is.
/// - `build/<package>/<hash>`, with all of it inside. Seen in Cargo 1.100.
fn select(profiles: &[PathBuf], packages: &HashSet<&str>) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for profile in profiles {
        let mut hashes = HashSet::new();
        for (name, path) in entries(&profile.join(".fingerprint"))? {
            if let Some((package, hash)) = hashed(&name) {
                if packages.contains(package) {
                    hashes.insert(hash.to_string());
                    found.push(path);
                }
            }
        }
        for (name, path) in entries(&profile.join("build"))? {
            if !is_folder(&path) {
                continue;
            }
            if packages.contains(name.as_str()) {
                found.extend(entries(&path)?.into_iter().map(|(_, path)| path));
            } else if hashed(&name).is_some_and(|(package, _)| packages.contains(package)) {
                found.push(path);
            }
        }
        for (name, path) in entries(&profile.join("deps"))? {
            if hashed(&name).is_some_and(|(_, hash)| hashes.contains(hash)) {
                found.push(path);
            }
        }
    }
    Ok(found)
}

/// The files directly in a profile's `build`, beside the packages. A build
/// script puts one there for the programs that load it, and does not run again
/// when what it built is reused. Links, and text that names `target`, stay.
fn loose(target: &Path, profiles: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    let id = target.file_name().unwrap_or_default().to_string_lossy();
    let mut found = Vec::new();
    for profile in profiles {
        for (_, path) in entries(&profile.join("build"))? {
            if !is_folder(&path) && !stays(&id, &path)? {
                found.push(path);
            }
        }
    }
    Ok(found)
}

/// The packages that would look for something in `target` after it has gone.
/// Cargo builds them again, and whatever depends on them. It corrects a build
/// script's own `OUT_DIR` in what the script printed, but not:
///
/// - a path in a file the script wrote, or a symlink it made. Any link will do:
///   one that dangles, loops or leads out of `target` cannot be copied;
/// - another package's `OUT_DIR`, or its own spelt differently, in what it
///   printed;
/// - a path compiled into the crate, such as `env!("OUT_DIR")`. That is harmless
///   if it was only used to include files, as most are.
///
/// The directory is looked for by its name alone, which is the same however the
/// path around it is written. Binary files are passed over: a compiler records
/// where it ran in every object file, and nothing looks there.
fn tied(target: &Path, profiles: &[PathBuf]) -> io::Result<HashSet<String>> {
    let id = target.file_name().unwrap_or_default().to_string_lossy();
    let mut tied = HashSet::new();
    for profile in profiles {
        let mut owners = HashMap::new();
        for (name, _) in entries(&profile.join(".fingerprint"))? {
            if let Some((package, hash)) = hashed(&name) {
                owners.insert(hash.to_string(), package.to_string());
            }
        }
        for (name, path) in entries(&profile.join("deps"))? {
            let owner = hashed(&name).and_then(|(_, hash)| owners.get(hash));
            if let Some(package) = owner.filter(|_| name.ends_with(".d")) {
                if compiled_in(target, &id, &path)? {
                    tied.insert(package.clone());
                }
            }
        }
        for (name, path) in entries(&profile.join("build"))? {
            if !is_folder(&path) {
                continue;
            }
            if let Some((package, _)) = hashed(&name) {
                if script_names(&id, &path, &path.join("output"), &path.join("root-output"))? {
                    tied.insert(package.to_string());
                }
                continue;
            }
            for (_, unit) in entries(&path)? {
                if !is_folder(&unit) {
                    if stays(&id, &unit)? {
                        tied.insert(name.clone());
                    }
                    continue;
                }
                let run = unit.join("run");
                let mut names =
                    script_names(&id, &unit, &run.join("stdout"), &run.join("root-output"))?;
                if !run.is_dir() {
                    for (file, path) in entries(&unit.join("out"))? {
                        names |= file.ends_with(".d") && compiled_in(target, &id, &path)?;
                    }
                }
                if names {
                    tied.insert(name.clone());
                }
            }
        }
    }
    Ok(tied)
}

/// Whether what a build script printed or wrote names the directory `id`, or
/// may through a symlink. `own` holds the `OUT_DIR` it was given, and is there
/// only if one ran to its end.
fn script_names(id: &str, unit: &Path, printed: &Path, own: &Path) -> io::Result<bool> {
    let Some(files) = files(&unit.join("out"))? else {
        return Ok(true);
    };
    if !own.is_file() {
        return Ok(false);
    }
    let own = String::from_utf8_lossy(&fs::read(own).map_err(naming(own))?).into_owned();
    let printed = fs::read(printed).map_err(naming(printed))?;
    if String::from_utf8_lossy(&printed)
        .replace(own.trim(), "")
        .contains(id)
    {
        return Ok(true);
    }
    for file in files {
        if stays(id, &file)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether a file is a link, or text that names the directory `id`.
fn stays(id: &str, file: &Path) -> io::Result<bool> {
    if fs::symlink_metadata(file)
        .map_err(naming(file))?
        .is_symlink()
    {
        return Ok(true);
    }
    let wrote = fs::read(file).map_err(naming(file))?;
    Ok(!wrote.contains(&0) && String::from_utf8_lossy(&wrote).contains(id))
}

/// Whether a crate was compiled with a path into `target` that it may use when
/// it runs: one to a file that was not included, unless its source shows that
/// it only includes. `dep_info` is what rustc wrote about it, with a line for
/// each variable and each file it read.
fn compiled_in(target: &Path, id: &str, dep_info: &Path) -> io::Result<bool> {
    let slashes = |text: &str| text.replace('\\', "/").replace("//", "/");
    let text = String::from_utf8_lossy(&fs::read(dep_info).map_err(naming(dep_info))?).into_owned();
    let (variables, read): (Vec<_>, Vec<_>) = text
        .lines()
        .partition(|line| line.starts_with("# env-dep:"));
    let read = slashes(&read.join("\n"));
    for variable in variables {
        let Some((_, inside)) = variable.split_once(id) else {
            continue;
        };
        let path = target.join(slashes(inside).trim_matches('/'));
        if !path.exists() {
            return Ok(true);
        }
        let Some(files) = files(&path)? else {
            return Ok(true);
        };
        let mut all_read = true;
        for file in files {
            let inside = file.strip_prefix(target).map_err(Error::other)?;
            all_read &= read.contains(&format!("{id}/{}", slashes(&inside.to_string_lossy())));
        }
        let out_dir = variable.starts_with("# env-dep:OUT_DIR=");
        if !all_read && !(out_dir && only_includes(&text)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether every `"OUT_DIR"` in the files a crate was compiled from is there to
/// include a file. One that names it nowhere got it from another crate's macro,
/// which could do anything with it. The compiled crate cannot answer this: one
/// that reads from the directory can hold the same paths as one that does not.
fn only_includes(dep_info: &str) -> bool {
    let include =
        r#"\binclude(_str|_bytes)?\s*!\s*\(\s*concat\s*!\s*\(\s*env\s*!\s*\(\s*"OUT_DIR""#;
    let Ok(include) = regex::Regex::new(include) else {
        return false;
    };
    let mut included = 0;
    for line in dep_info.lines().filter(|line| !line.starts_with('#')) {
        let Some(source) = line.strip_suffix(':') else {
            continue;
        };
        let source = PathBuf::from(source.replace("\\ ", " "));
        // A relative one is relative to where Cargo ran, which is not known.
        let Some(text) = source
            .is_absolute()
            .then(|| fs::read(&source).ok())
            .flatten()
        else {
            return false;
        };
        let text = String::from_utf8_lossy(&text);
        let includes = include.find_iter(&text).count();
        if includes != text.matches("\"OUT_DIR\"").count() {
            return false;
        }
        included += includes;
    }
    included > 0
}

/// Every file in a directory, or the file itself. `None` if any is a symlink,
/// which is not followed.
fn files(path: &Path) -> io::Result<Option<Vec<PathBuf>>> {
    let kind = match fs::symlink_metadata(path) {
        Ok(meta) => meta.file_type(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Some(Vec::new())),
        Err(e) => return Err(naming(path)(e)),
    };
    if kind.is_symlink() {
        return Ok(None);
    }
    if !kind.is_dir() {
        return Ok(Some(vec![path.to_path_buf()]));
    }
    let mut found = Vec::new();
    for (_, path) in entries(path)? {
        let Some(inside) = files(&path)? else {
            return Ok(None);
        };
        found.extend(inside);
    }
    Ok(Some(found))
}

/// Splits `serde-0123456789abcdef.d` into `serde` and the hash.
fn hashed(name: &str) -> Option<(&str, &str)> {
    let (name, rest) = name.rsplit_once('-')?;
    let hash = rest.split('.').next()?;
    (hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then_some((name, hash))
}

/// What is in a directory, which is nothing if it is not there.
fn entries(dir: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    let found = match fs::read_dir(dir) {
        Ok(found) => found,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(naming(dir)(e)),
    };
    found
        .map(|entry| {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            Ok((name, entry.path()))
        })
        .collect()
}

/// Whether this is a directory, and not a link to one.
fn is_folder(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

fn remove(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(naming(dir)(e)),
        _ => Ok(()),
    }
}

/// Adds the path to an error, which does not say what it was about.
fn naming(path: &Path) -> impl FnOnce(Error) -> Error + '_ {
    move |e| Error::new(e.kind(), format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "0123456789abcdef";
    const OURS: &str = "fedcba9876543210";
    const ID: &str = "e0ef52d5-eebf-42e1-82e3-64d1e3945324";
    /// As Git for Windows checks it out.
    const LOCKFILE: &str = "version = 4\r\n\r\n[[package]]\r\nname = \"app\"\r\n\
        version = \"0.1.0\"\r\ndependencies = [\r\n \"md-5\",\r\n]\r\n\r\n\
        [[package]]\r\nname = \"md-5\"\r\nversion = \"1.0.0\"\r\n\
        source = \"registry+https://example.com\"\r\n";

    struct Bench(tempfile::TempDir);

    impl Bench {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join("Cargo.lock"), LOCKFILE).unwrap();
            Self(dir)
        }

        fn at(&self, path: &str) -> PathBuf {
            self.0.path().join(path)
        }

        fn write(&self, path: &str) {
            let path = self.at(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "built").unwrap();
        }

        /// Whether `md-5` is carried from a target directory holding `files`.
        fn carries(files: &[(&str, &str)]) -> bool {
            let bench = Self::new();
            bench.built(ID);
            for (path, body) in files {
                bench.write(&format!("{ID}/debug/{path}"));
                fs::write(bench.at(ID).join("debug").join(path), body).unwrap();
            }
            bench.keep(ID).unwrap();
            bench.at("seed").exists()
        }

        /// A target directory holding one build of `md-5`, and of `app`.
        fn built(&self, target: &str) {
            for file in [
                ".cargo-lock".to_string(),
                format!(".fingerprint/md-5-{HASH}/lib-md5"),
                format!(".fingerprint/app-{OURS}/bin-app"),
                format!("build/md-5-{HASH}/output"),
                format!("build/app-{OURS}/output"),
                format!("deps/libmd5-{HASH}.rlib"),
                format!("deps/app-{OURS}"),
                "incremental/app-1a2b3c/s-1/query-cache.bin".to_string(),
                "app".to_string(),
            ] {
                self.write(&format!("{target}/debug/{file}"));
            }
        }

        fn keep(&self, target: &str) -> io::Result<()> {
            keep(&self.at(target), &self.at("seed"), &self.at("Cargo.lock"))
        }

        fn age(&self, path: &str, days: u64) {
            let then = SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60);
            let file = File::options().write(true).open(self.at(path)).unwrap();
            file.set_modified(then).unwrap();
        }
    }

    #[test]
    fn only_third_party_crates_are_kept_and_their_times_with_them() {
        let bench = Bench::new();
        bench.built("one");
        let rlib = format!("debug/deps/libmd5-{HASH}.rlib");
        bench.age(&format!("one/{rlib}"), 3);
        let modified = |target: &str| {
            let meta = fs::metadata(bench.at(target).join(&rlib)).unwrap();
            meta.modified().unwrap()
        };
        let built = modified("one");

        bench.keep("one").unwrap();
        copy(&bench.at("seed"), &bench.at("two")).unwrap();

        assert_eq!(modified("two"), built);
        assert!(bench
            .at("two/debug/.fingerprint")
            .join(format!("md-5-{HASH}/lib-md5"))
            .is_file());
        assert!(bench
            .at("two/debug/build")
            .join(format!("md-5-{HASH}/output"))
            .is_file());
        let mut files = Vec::new();
        list(&bench.at("two"), &bench.at("ignored"), &mut files).unwrap();
        assert_eq!(
            files.len(),
            5,
            "three of md-5's, a lock, the start: {files:?}"
        );
    }

    #[test]
    fn the_layout_with_a_folder_for_each_package_is_kept_too() {
        let bench = Bench::new();
        bench.write("one/wasm32-unknown-unknown/debug/.cargo-lock");
        for package in ["md-5", "app"] {
            bench.write(&format!(
                "one/wasm32-unknown-unknown/debug/build/{package}/{HASH}/out/lib"
            ));
        }
        bench.keep("one").unwrap();
        let build = bench.at("seed/wasm32-unknown-unknown/debug/build");
        assert!(build.join(format!("md-5/{HASH}/out/lib")).is_file());
        assert!(!build.join("app").exists());
    }

    /// A dependency's build script can put a library its programs load there. It
    /// does not run again for a build that reuses it, so the file has to come.
    #[test]
    fn files_beside_the_package_folders_are_carried_with_them() {
        let hashed = format!("libother-{HASH}.dll");
        for package in [
            format!("md-5-{HASH}/output"),
            format!("md-5/{HASH}/out/lib"),
        ] {
            for loose in ["wslcsdk.dll", "gateway.tar", &hashed] {
                let bench = Bench::new();
                bench.write("one/debug/.cargo-lock");
                bench.write(&format!("one/debug/build/{package}"));
                bench.write(&format!("one/debug/build/{loose}"));

                let kept = bench.keep("one");
                assert!(kept.is_ok(), "{loose} beside {package}: {kept:?}");
                copy(&bench.at("seed"), &bench.at("two")).unwrap();
                let build = bench.at("two/debug/build");
                assert!(build.join(&package).is_file(), "{package}");
                assert!(build.join(loose).is_file(), "{loose} beside {package}");
            }
        }
    }

    #[test]
    fn a_keep_that_fails_partway_loses_nothing() {
        let bench = Bench::new();
        bench.built("one");
        // The fingerprint is moved first. Then this folder cannot be, because
        // no folder can be moved into itself.
        let seed = format!("one/debug/build/md-5-{HASH}/seed");
        bench.write(&format!("{seed}/debug/.cargo-lock"));
        bench.write(&format!("{seed}/debug/deps/libolder-{HASH}.rlib"));
        let held = || {
            let mut held = files(&bench.at("one")).unwrap().unwrap();
            held.sort();
            held
        };
        let before = held();

        keep(&bench.at("one"), &bench.at(&seed), &bench.at("Cargo.lock")).unwrap_err();
        assert_eq!(held(), before);
    }

    /// Beside its own folder is where a script that looks one level less far up
    /// puts its file, in the layout with a folder for each package.
    #[test]
    fn a_file_in_a_package_folder_goes_with_the_package() {
        for (wrote, carried) in [("a library", true), (ID, false)] {
            let bench = Bench::new();
            let build = format!("{ID}/debug/build/md-5");
            bench.write(&format!("{ID}/debug/.cargo-lock"));
            bench.write(&format!("{build}/{HASH}/out/lib"));
            fs::write(bench.at(&build).join("loose"), wrote).unwrap();
            bench.keep(ID).unwrap();
            let kept = bench.at("seed/debug/build/md-5/loose").is_file();
            assert_eq!(kept, carried, "{wrote}");
            assert_eq!(bench.at("seed").exists(), carried, "{wrote}");
        }
    }

    #[test]
    fn a_loose_file_that_leads_to_the_old_directory_is_left_and_no_other() {
        let bench = Bench::new();
        bench.built(ID);
        let build = bench.at(ID).join("debug/build");
        fs::write(build.join("list"), format!("/p/{ID}/debug/x")).unwrap();
        fs::write(build.join("fine"), "x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("fine", build.join("link")).unwrap();

        bench.keep(ID).unwrap();
        let mut kept: Vec<_> = entries(&bench.at("seed/debug/build"))
            .unwrap()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        kept.sort();
        assert_eq!(kept, ["fine".to_string(), format!("md-5-{HASH}")]);
    }

    /// They are not worth a seed, nor do they make one build larger than another.
    #[test]
    fn loose_files_do_not_count_as_dependencies() {
        let bench = Bench::new();
        bench.write("only/debug/.cargo-lock");
        bench.write("only/debug/build/loose");
        bench.keep("only").unwrap();
        assert!(!bench.at("seed").exists());

        bench.built("large");
        bench.keep("large").unwrap();
        bench.write("small/debug/.cargo-lock");
        bench.write(&format!("small/debug/.fingerprint/md-5-{HASH}/lib-md5"));
        for loose in ["a", "b", "c"] {
            bench.write(&format!("small/debug/build/{loose}"));
        }
        bench.keep("small").unwrap();
        assert!(!bench.at("seed/debug/build/a").exists());
    }

    #[test]
    fn a_swap_that_fails_leaves_the_source_and_the_last_seed() {
        let bench = Bench::new();
        bench.built("one");
        bench.keep("one").unwrap();
        let seed = files(&bench.at("seed")).unwrap().unwrap();
        bench.built("two");
        let two = files(&bench.at("two")).unwrap().unwrap();
        let same = |target: &str, before: &[PathBuf]| {
            let now = files(&bench.at(target)).unwrap().unwrap();
            assert_eq!(
                HashSet::<&PathBuf>::from_iter(&now),
                before.iter().collect()
            );
        };

        // Not a folder, so the last seed cannot be put aside there.
        bench.write("seed.old");
        let why = bench.keep("two").unwrap_err().to_string();
        assert!(why.contains("seed.old"), "{why}");
        same("two", &two);
        same("seed", &seed);
        assert!(!bench.at("seed.new").exists());
        fs::remove_file(bench.at("seed.old")).unwrap();

        // Nor can it be replaced by what is not there.
        swap(&bench.at("gone"), &bench.at("seed")).unwrap_err();
        same("seed", &seed);

        bench.keep("two").unwrap();
        assert!(!bench.at("seed.old").exists());
    }

    #[test]
    fn a_copy_that_fails_leaves_nothing_behind() {
        let bench = Bench::new();
        copy(&bench.at("seed"), &bench.at("none")).unwrap();
        assert!(!bench.at("none").exists(), "there was nothing to copy");

        bench.built("one");
        bench.keep("one").unwrap();
        // Listed like any file, and cannot be read.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("gone", bench.at("seed/debug/dangling")).unwrap();
            copy(&bench.at("seed"), &bench.at("two")).unwrap_err();
            assert!(!bench.at("two").exists());
            assert!(!bench.at("two.new").exists());
        }
    }

    #[test]
    fn a_name_the_workspace_also_uses_is_not_third_party() {
        let both = "[[package]]\nname = \"a\"\n[[package]]\nname = \"a\"\nsource = \"git+x\"\n";
        assert!(third_party(both).is_empty());
    }

    #[test]
    fn a_table_after_the_last_package_is_not_part_of_it() {
        let lockfile = "[[package]]\nname = \"theirs\"\nsource = \"git+x\"\n\n\
            [[package]]\nname = \"zapp\"\ndependencies = [\n \"theirs\",\n]\n\n\
            [[patch.unused]]\nname = \"unused\"\nsource = \"git+y\"\n";
        for lockfile in [lockfile.to_string(), lockfile.replace('\n', "\r\n")] {
            assert_eq!(third_party(&lockfile), HashSet::from(["theirs"]));
        }
    }

    #[test]
    fn a_package_whose_build_script_names_the_old_directory_is_left() {
        let own = format!("/p/{ID}/debug/build/md-5-{HASH}/out");
        let windows = own.replace('/', "\\");
        let run = |printed: &str, wrote: &str| {
            let at = |file: &str| format!("build/md-5-{HASH}/{file}");
            Bench::carries(&[
                (&at("root-output"), &own),
                (&at("output"), printed),
                (&at("out/deeper/list"), wrote),
            ])
        };
        assert!(run(&format!("cargo:DIR={own}/x"), "nothing"));
        assert!(run("", &format!("\0 an object file, built in {own}")));
        for path in [&own, &windows, &windows.replace('\\', "\\\\")] {
            assert!(!run("", &format!("[\"{path}/perm.toml\"]")), "{path}");
        }
        assert!(!run(&format!("cargo:DIR={windows}"), ""));
        let other = own.replace("md-5", "other");
        assert!(!run(&format!("cargo:DIR={own}\ncargo:FROM={other}"), ""));

        // The other layout.
        let run = |wrote: &str| {
            let at = |file: &str| format!("build/md-5/{HASH}/{file}");
            Bench::carries(&[
                (&at("run/root-output"), &own),
                (&at("run/stdout"), ""),
                (&at("out/list"), wrote),
            ])
        };
        assert!(run("nothing"));
        assert!(!run(&windows));
    }

    /// Following a link would hide where it leads, and one that cannot be
    /// copied would cost every other package its copy.
    #[cfg(unix)]
    #[test]
    fn a_package_whose_build_script_made_a_link_is_left_and_no_other() {
        let elsewhere = tempfile::tempdir().unwrap();
        fs::write(elsewhere.path().join("big"), "not ours").unwrap();
        for unit in [
            format!("one/debug/build/linked-{HASH}"),
            format!("one/debug/build/linked/{HASH}"),
        ] {
            for link in ["file", "folder", "loop", "outside"] {
                let bench = Bench::new();
                let real = bench.at(&unit).join("out/real");
                let leads = match link {
                    "file" => real.join("file"),
                    "folder" => real,
                    "loop" => PathBuf::from("."),
                    _ => elsewhere.path().to_path_buf(),
                };
                let lockfile =
                    format!("{LOCKFILE}[[package]]\nname = \"linked\"\nsource = \"git+x\"\n");
                fs::write(bench.at("Cargo.lock"), lockfile).unwrap();
                bench.built("one");
                bench.write(&format!("{unit}/out/real/file"));
                let at = bench.at(&unit).join("out/deeper");
                fs::create_dir_all(&at).unwrap();
                std::os::unix::fs::symlink(leads, at.join("link")).unwrap();

                bench.keep("one").unwrap();
                fs::remove_dir_all(bench.at("one")).unwrap();
                copy(&bench.at("seed"), &bench.at("two")).unwrap();
                let build = bench.at("two/debug/build");
                assert!(
                    build.join(format!("md-5-{HASH}/output")).is_file(),
                    "{link}"
                );
                assert_eq!(entries(&build).unwrap().len(), 1, "{link}");
            }
        }
    }

    #[test]
    fn a_crate_that_may_look_in_the_old_directory_is_left() {
        let out = format!("build/md-5-{HASH}/out");
        let made = format!("{out}/made.rs");
        let old = [format!("/p/{ID}/debug"), format!("C:\\p\\{ID}\\debug")];
        for info in [
            format!("deps/md5-{HASH}.d"),
            format!("build/md-5/{OURS}/out/md5.d"),
        ] {
            for old in &old {
                let carries = |read: &str, variable: &str| {
                    let said = format!("md5.d: src/lib.rs {read}\n\n# env-dep:{variable}\n");
                    Bench::carries(&[(&made, ""), (&info, &said)])
                };
                let included = format!("{old}/{made}");
                assert!(carries("", "CARGO_PKG_NAME=md-5"));
                assert!(carries(&included, &format!("OUT_DIR={old}/{out}")));
                assert!(carries(&included, &format!("MADE={old}/{made}")));
                assert!(!carries("", &format!("OUT_DIR={old}/{out}")));
                assert!(!carries("", &format!("MADE={old}/{made}")));
                assert!(!carries(&included, &format!("FLAGS=-L {old}/{out} -lx")));
            }
        }
    }

    #[test]
    fn a_crate_that_only_includes_from_the_old_directory_is_kept() {
        let sources = tempfile::tempdir().unwrap();
        let (one, two) = (sources.path().join("a b.rs"), sources.path().join("two.rs"));
        let out = format!("build/md-5-{HASH}/out");
        let carries = |first: &str, second: &str, variable: &str| {
            fs::write(&one, first).unwrap();
            fs::write(&two, second).unwrap();
            let said = format!(
                "md5.d: x\n\n{}:\n{}:\n\n# env-dep:{variable}=/p/{ID}/debug/{out}\n",
                one.display().to_string().replace(' ', "\\ "),
                two.display()
            );
            // Not among the files read, so only the source can clear it.
            let left = format!("{out}/left");
            Bench::carries(&[(&left, ""), (&format!("deps/md5-{HASH}.d"), &said)])
        };
        let include = r#"include!(concat!(env!("OUT_DIR"), "/made.rs"));"#;
        assert!(carries(include, "", "OUT_DIR"));
        assert!(carries("", &format!("// Made\n{include}"), "OUT_DIR"));
        for name in ["include_str", "include_bytes"] {
            let spread = format!("{name}!(\n  concat!(\n    env!(\"OUT_DIR\"), \"/x\"))");
            assert!(carries(include, &spread, "OUT_DIR"), "{name}");
        }

        assert!(!carries(include, "", "OTHER"));
        assert!(!carries("", "", "OUT_DIR"), "another crate's macro");
        for other in [
            r#"std::fs::read(concat!(env!("OUT_DIR"), "/left"))"#,
            r#"my_include!(concat!(env!("OUT_DIR"), "/left"))"#,
            r#"const OUT: &str = env!("OUT_DIR");"#,
        ] {
            assert!(!carries(include, other, "OUT_DIR"), "{other}");
        }

        // Nor if one of the files cannot be read, or found.
        for source in ["/gone/lib.rs", "src/lib.rs"] {
            fs::write(&one, include).unwrap();
            let known = one.display().to_string().replace(' ', "\\ ");
            let info = format!("{known}:\n{source}:\n");
            assert!(!only_includes(&info), "{source}");
        }
    }

    #[test]
    fn a_smaller_build_does_not_replace_a_larger_one() {
        let bench = Bench::new();
        bench.built("large");
        bench.keep("large").unwrap();
        let output = format!("debug/build/md-5-{HASH}/output");
        bench.write("small/debug/.cargo-lock");
        bench.write(&format!("small/debug/.fingerprint/md-5-{HASH}/lib-md5"));
        bench.keep("small").unwrap();
        assert!(bench.at("seed").join(&output).is_file());

        // Once the larger one is too old to use, the smaller one is better.
        bench.age("seed/.seed-started", 15);
        bench.keep("small").unwrap();
        assert!(!bench.at("seed").join(&output).exists());
        assert!(bench.at("seed/debug/.fingerprint").is_dir());
    }

    /// The age is that of the first build, however often it is passed on.
    #[test]
    fn a_line_of_copies_ends_after_its_lifetime() {
        let bench = Bench::new();
        bench.built("one");
        bench.keep("one").unwrap();
        bench.age("seed/.seed-started", 13);
        copy(&bench.at("seed"), &bench.at("two")).unwrap();
        bench.keep("two").unwrap();
        copy(&bench.at("seed"), &bench.at("three")).unwrap();
        assert!(bench.at("three/debug").is_dir());

        for target in ["seed", "three"] {
            bench.age(&format!("{target}/.seed-started"), 15);
        }
        copy(&bench.at("seed"), &bench.at("four")).unwrap();
        assert!(!bench.at("four").exists());
        fs::remove_dir_all(bench.at("seed")).unwrap();
        bench.keep("three").unwrap();
        assert!(!bench.at("seed").exists());
    }

    #[test]
    fn nothing_is_taken_from_under_a_running_build() {
        let bench = Bench::new();
        bench.built("one");
        let build = File::open(bench.at("one/debug/.cargo-lock")).unwrap();
        build.lock().unwrap();
        let why = bench.keep("one").unwrap_err().to_string();
        assert!(why.contains("still running"), "{why}");
        assert!(!bench.at("seed").exists());
        drop(build);
        bench.keep("one").unwrap();
        assert!(bench.at("seed").is_dir());
    }
}
