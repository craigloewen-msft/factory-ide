#![cfg(all(unix, feature = "ssr"))]

use factory_app::services::{inventory, require};
use std::fs;
use std::os::unix::{fs::PermissionsExt, process::CommandExt};
use std::process::Command;

/// The container engine inside wslc's VM can stop while wslc itself still runs.
/// `wslc version` then succeeds, every question to the engine is
/// `E_UNEXPECTED`, and creating a network wslc remembers is
/// `ERROR_ALREADY_EXISTS`. That was reported as "no free subnet".
#[tokio::test]
async fn a_stopped_engine_is_named_rather_than_a_missing_subnet() {
    // Isolate PATH from the test runner and never call a real container runtime.
    const CHILD: &str = "wslc-engine-stopped-fixture";
    if std::env::args_os().next().is_some_and(|arg| arg == CHILD) {
        let project = std::env::current_dir().unwrap();
        let plan = serde_json::from_value(serde_json::json!("plan-1")).unwrap();
        let refused = require(&plan, &project).await.unwrap_err();
        fs::write("refused", refused.to_string()).unwrap();

        // No projects: the host's own manifest is enough to ask the runtime.
        let kingdom = serde_json::from_value(serde_json::json!({
            "name": "dev", "root": project, "cities": [], "plans": []
        }))
        .unwrap();
        let trouble = inventory(&kingdom).await.runtime_trouble;
        fs::write("trouble", trouble.unwrap_or_default()).unwrap();
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let manifest =
        "[[service]]\ntype = \"docker\"\nname = \"db\"\nimage = \"postgres:16\"\nport = 5432\n";
    for folder in [".kingdom", "profile"] {
        fs::create_dir(root.join(folder)).unwrap();
        fs::write(root.join(folder).join("services.toml"), manifest).unwrap();
    }
    let runtime = root.join("wslc");
    // The output of wslc 3.1.0 with its `dockerd` gone.
    fs::write(
        &runtime,
        r#"#!/bin/sh
printf '%s\n' "$*" >> calls
case "$1 $2" in
    'version '*) echo 'wslc 3.1.0.0'; exit 0 ;;
    'network create')
        echo 'Cannot create a file when that file already exists.' >&2
        echo 'Error code: ERROR_ALREADY_EXISTS' >&2 ;;
    *)
        echo 'Catastrophic failure' >&2
        echo 'Error code: E_UNEXPECTED' >&2 ;;
esac
exit 1
"#,
    )
    .unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o755)).unwrap();

    let status = Command::new(std::env::current_exe().unwrap())
        .arg0(CHILD)
        .args([
            "--exact",
            "a_stopped_engine_is_named_rather_than_a_missing_subnet",
        ])
        .env_clear()
        .env("PATH", &root)
        .env("HOME", &root)
        .env("FACTORY_HOME", root.join("profile"))
        .env("FACTORY_CONTAINER_RUNTIME", "wslc")
        .current_dir(&root)
        .status()
        .unwrap();
    assert!(status.success());

    let refused = fs::read_to_string(root.join("refused")).unwrap();
    let trouble = fs::read_to_string(root.join("trouble")).unwrap();
    let calls = fs::read_to_string(root.join("calls")).unwrap();
    let remedy = "wslc system session terminate";
    assert!(
        !refused.contains("no free subnet") && refused.contains(remedy) && trouble.contains(remedy),
        "a plan was refused with:\n{refused}\n\nPlant & resources warned:\n{trouble:?}\n\n\
         networks it tried to create: {}",
        calls.matches("network create").count()
    );
}
