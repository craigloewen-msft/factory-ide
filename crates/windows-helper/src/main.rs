//! The native half of a Windows project. The server stays in WSL and starts
//! this program two ways:
//!
//! - `serve`: one warm process answering `native_ops::helper` requests.
//! - `run <spec.json>`: one command in Git for Windows' Bash. It puts itself in
//!   a job object first, so when WSL stops it Windows ends everything it began.
#[cfg(windows)]
mod job;

#[cfg(windows)]
use native_ops::helper::Op;
use native_ops::helper::{handle, Request, Response, Run, NOT_RUN, NOT_RUN_CODE};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{exit, Command};
use std::sync::{Arc, Mutex};

fn main() {
    let mut args = std::env::args().skip(1);
    let ended = match (args.next().as_deref(), args.next()) {
        (Some("serve"), None) => serve(),
        (Some("run"), Some(spec)) => run(&spec),
        _ => Err("usage: factory-helper serve | run <spec.json>".into()),
    };
    match ended {
        Ok(code) => exit(code),
        Err(e) => {
            eprintln!("{NOT_RUN}{e}");
            exit(NOT_RUN_CODE);
        }
    }
}

/// Ends at end of input, which is what WSL gives it when the server goes.
fn serve() -> Result<i32, String> {
    let out = Arc::new(Mutex::new(std::io::stdout()));
    for line in std::io::stdin().lock().lines() {
        let line = line.map_err(|e| e.to_string())?;
        let request: Request = serde_json::from_str(&line).map_err(|e| e.to_string())?;
        let out = out.clone();
        std::thread::spawn(move || {
            let answer = Response {
                id: request.id,
                result: match request.op {
                    #[cfg(windows)]
                    Op::Listening(jobs) => job::listening(&jobs)
                        .map(native_ops::helper::Reply::Ports)
                        .map_err(Into::into),
                    #[cfg(windows)]
                    Op::PortTaken(port) => job::port_taken(port)
                        .map(|taken| native_ops::helper::Reply::Ports(vec![taken]))
                        .map_err(Into::into),
                    #[cfg(windows)]
                    Op::End(jobs) => {
                        job::end(&jobs);
                        Ok(native_ops::helper::Reply::Done)
                    }
                    op => handle(op),
                },
            };
            let mut line = serde_json::to_vec(&answer).expect("a response is plain data");
            line.push(b'\n');
            if let Ok(mut out) = out.lock() {
                let _ = out.write_all(&line).and_then(|()| out.flush());
            }
        });
    }
    Ok(0)
}

/// The spec is deleted once read: it carries the command's environment.
fn run(path: &str) -> Result<i32, String> {
    let body = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let _ = std::fs::remove_file(path);
    let spec: Run = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    #[cfg(windows)]
    job::own_everything(&spec.job).map_err(|e| format!("no job object: {e}"))?;
    let status = Command::new(bash()?)
        .args(&spec.args)
        .envs(spec.env)
        .current_dir(&spec.cwd)
        .status()
        .map_err(|e| format!("Git Bash in {}: {e}", spec.cwd.display()))?;
    Ok(status.code().unwrap_or(1))
}

/// Git for Windows' Bash, found beside its `git.exe`. A bare `bash.exe` on
/// `PATH` is usually WSL's, which would put the command back in Linux.
fn bash() -> Result<PathBuf, String> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .filter(|dir| dir.join("git.exe").is_file())
        .flat_map(|dir| {
            dir.ancestors()
                .skip(1)
                .take(2)
                .map(|root| root.join("bin").join("bash.exe"))
                .collect::<Vec<_>>()
        })
        .chain([PathBuf::from(r"C:\Program Files\Git\bin\bash.exe")])
        .find(|bash| bash.is_file())
        .ok_or_else(|| "Git for Windows is not installed (https://gitforwindows.org)".into())
}
