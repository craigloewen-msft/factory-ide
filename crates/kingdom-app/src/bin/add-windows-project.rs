//! One-shot registration for an existing dev folder, without opening a server.
fn main() -> Result<(), String> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [root, path] = args.as_slice() else {
        return Err("Usage: add-windows-project DEV_FOLDER 'C:\\path\\to\\checkout'".into());
    };
    let root = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
    let project = kingdom_app::projects::register(&root, path)?;
    println!("{}: {} → {}", root.display(), project.name, project.path);
    Ok(())
}
