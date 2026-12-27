//! Keeping every plan's namespaces when the server restarts into an update.
//!
//! A namespace lives as long as its holder, and what an agent left running in
//! it -- a server started with `tmux_run` -- can be reached only through it.
//! The update replaces the program but keeps the process, so the holders are
//! still this process's own children afterwards. All the new program lacks is
//! the registry, which is written down here before the exec and read after it.

use super::{lock, net, Namespace};
use factory_core::PlanId;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::MutexGuard;
use std::time::Duration;

#[derive(Serialize, Deserialize)]
struct Handover {
    server: Process,
    kept: Vec<Kept>,
}

#[derive(Serialize, Deserialize)]
struct Kept {
    plan: PlanId,
    namespace: Namespace,
    /// Which network the holder was in, to know it again by.
    network: PathBuf,
    /// The processes this server started for it.
    processes: Vec<u32>,
}

/// One process, told apart from a later one given the same id. An exec
/// changes neither half.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Process {
    id: u32,
    started: u64,
}

struct Stat {
    parent: u32,
    group: u32,
    started: u64,
}

fn stat(pid: u32) -> Option<Stat> {
    parse_stat(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// Reads a `/proc/<pid>/stat` line. The program's name comes second and may
/// hold spaces and brackets, so the fields are counted from its last bracket.
fn parse_stat(line: &str) -> Option<Stat> {
    let fields: Vec<&str> = line.rsplit_once(')')?.1.split_whitespace().collect();
    Some(Stat {
        parent: fields.get(1)?.parse().ok()?,
        group: fields.get(2)?.parse().ok()?,
        started: fields.get(19)?.parse().ok()?,
    })
}

fn this_process() -> Option<Process> {
    let id = std::process::id();
    let started = stat(id)?.started;
    Some(Process { id, started })
}

fn network_of(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/ns/net")).ok()
}

fn path() -> PathBuf {
    crate::profile::home().join("handover.json")
}

/// The namespaces written down for the next program. The registry cannot
/// change while this is held; dropping it, because the restart failed, takes
/// the offer back.
pub struct Offer {
    _registry: MutexGuard<'static, HashMap<PlanId, Namespace>>,
    path: PathBuf,
    spared: HashSet<u32>,
}

impl Drop for Offer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Writes down every namespace for the program about to replace this one.
pub fn offer() -> Offer {
    offer_at(path())
}

fn offer_at(path: PathBuf) -> Offer {
    let mut registry = lock();
    let mut kept = Vec::new();
    for (plan, namespace) in registry.iter_mut() {
        // The browsers do not outlive the restart, so nor do their ports.
        for (_, port) in namespace.cdp_ports.drain() {
            if let Some(forward) = namespace.forwards.remove(&port) {
                forward.close();
            }
        }
        let Some(network) = network_of(namespace.holder) else {
            continue;
        };
        kept.push(Kept {
            plan: plan.clone(),
            namespace: namespace.clone(),
            network,
            processes: namespace.processes(),
        });
    }
    let mut spared = kept.iter().flat_map(|k| k.processes.clone()).collect();

    let written = this_process()
        .ok_or_else(|| "this process could not be identified".to_string())
        .and_then(|server| {
            serde_json::to_vec(&Handover { server, kept }).map_err(|e| e.to_string())
        })
        .and_then(|body| std::fs::write(&path, body).map_err(|e| e.to_string()));
    if let Err(e) = written {
        // Nobody would take these over, so they are lost: `ensure` ends each
        // when it replaces it.
        leptos::logging::warn!("the work orders' networks were not handed over: {e}");
        spared = HashSet::new();
    }
    Offer {
        _registry: registry,
        path,
        spared,
    }
}

impl Offer {
    /// Stops everything in this server's process group but itself and what it
    /// is handing over, and each command it runs in a group of its own: a check
    /// in a namespace, which would otherwise go on beside its replacement.
    ///
    /// Leaves its own group alone unless it leads it: otherwise the group is
    /// the shell it was started from.
    pub fn stop_the_rest(&self) {
        let me = std::process::id();
        let leads = stat(me).is_some_and(|s| s.group == me);
        for pid in processes() {
            if pid == me || self.spared.contains(&pid) {
                continue;
            }
            let Some(its) = stat(pid) else { continue };
            // SAFETY: signals to this server's own children and group. A child
            // not yet waited for keeps its number, so its group does too.
            unsafe {
                if its.parent == me && its.group == pid {
                    libc::killpg(pid as i32, libc::SIGKILL);
                } else if leads && its.group == me {
                    libc::kill(pid as i32, libc::SIGTERM);
                }
            }
        }
    }
}

fn processes() -> impl Iterator<Item = u32> {
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
}

impl Namespace {
    /// Every process this server started for this namespace. The holder's
    /// parent is the `unshare` that made it, which waits for it.
    fn processes(&self) -> Vec<u32> {
        let unshare = stat(self.holder).map(|s| s.parent);
        [self.holder, self.slirp]
            .into_iter()
            .chain(unshare)
            .chain(self.forwards.values().filter_map(|f| f.relay))
            .chain(self.wells.values().map(|w| w.pid))
            .collect()
    }
}

/// Takes over what the program this one replaced handed on. Called before any
/// work can resume, or that work would be given a new namespace.
///
/// One that is not whole is left alone: [`super::ensure`] replaces it, and
/// tells the agent what it lost.
pub async fn take_over() {
    take_over_from(&path()).await
}

async fn take_over_from(path: &Path) {
    let Ok(body) = std::fs::read(path) else {
        return;
    };
    let handover: Handover = match serde_json::from_slice(&body) {
        Ok(handover) => handover,
        Err(e) => {
            leptos::logging::warn!("the work orders' networks could not be taken over: {e}");
            let _ = std::fs::remove_file(path);
            return;
        }
    };
    // Written by another server, whose namespaces are not this one's to use.
    if this_process() != Some(handover.server) {
        return;
    }
    let _ = std::fs::remove_file(path);

    let mut children = Vec::new();
    for mut kept in handover.kept {
        children.extend(kept.processes);
        let is_whole = network_of(kept.namespace.holder).as_ref() == Some(&kept.network)
            && net::settle_forwards(&mut kept.namespace, &kept.network).await;
        if !is_whole {
            leptos::logging::warn!("{}'s network did not survive the restart", kept.plan);
            continue;
        }
        lock().insert(kept.plan.clone(), kept.namespace);
        net::watch(&kept.plan);
    }
    collect(children);
}

/// Collects inherited children as they end. The runtime waits only for
/// children it started itself, so these would stay zombies.
fn collect(mut children: Vec<u32>) {
    tokio::spawn(async move {
        while !children.is_empty() {
            tokio::time::sleep(Duration::from_secs(2)).await;
            // SAFETY: waits for one named child without blocking. An id that
            // is not a child's is an error, and is dropped from the list.
            children.retain(|pid| unsafe {
                libc::waitpid(*pid as i32, std::ptr::null_mut(), libc::WNOHANG) == 0
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stat_line_is_read_past_a_name_with_brackets() {
        let line = "42 (a) b (c)) S 7 40 40 0 -1 4194560 1 0 0 0 0 0 0 0 20 0 1 0 98765 1 1";
        let stat = parse_stat(line).unwrap();
        assert_eq!((stat.parent, stat.group, stat.started), (7, 40, 98765));
        assert!(parse_stat("42 (short) S 7").is_none());
    }

    fn handover(server: Process, plan: &str) -> Vec<u8> {
        let namespace: Namespace = serde_json::from_value(serde_json::json!({
            "holder": std::process::id(),
            "slirp": 0,
            "api_socket": "/run/nowhere.sock",
            // As versions that had slirp hold the host port wrote it.
            "forwards": {"3000": {"host_port": 40001, "id": 5, "relay": null}},
            "wells": {"5432": {"pid": 0, "target": "172.31.4.10:5432"}},
            "workdir": "/work",
            "scratch": null,
            "host_ports": 20016,
        }))
        .unwrap();
        serde_json::to_vec(&Handover {
            server,
            kept: vec![Kept {
                plan: PlanId::new(plan),
                namespace,
                network: network_of(std::process::id()).unwrap(),
                processes: vec![],
            }],
        })
        .unwrap()
    }

    #[tokio::test]
    async fn only_the_same_process_takes_a_handover() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("handover.json");
        let me = this_process().unwrap();
        for other in [
            Process {
                id: me.id + 1,
                ..me
            },
            Process {
                started: me.started + 1,
                ..me
            },
        ] {
            std::fs::write(&file, handover(other, "plan-of-another-server")).unwrap();
            take_over_from(&file).await;
            assert!(file.exists(), "another server's handover was used up");
        }
        std::fs::write(&file, handover(me, "plan-whose-slirp-died")).unwrap();
        take_over_from(&file).await;
        assert!(!file.exists());
        // Its slirp does not answer, so it is not whole.
        assert!(!lock().contains_key(&PlanId::new("plan-whose-slirp-died")));
        assert!(!lock().contains_key(&PlanId::new("plan-of-another-server")));
    }
}
