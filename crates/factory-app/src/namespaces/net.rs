//! A network of a plan's own: namespaces, and the ports they hold.
//!
//! # The problem
//!
//! Two agents both run `cargo leptos serve`; both want `:3000`; the second one
//! dies. That is the collision AGENTS.md names as the reason this product
//! exists, and until now Kingdom could only *watch* it happen.
//!
//! A plan opened with [`Isolation::Isolated`] gets a Linux network namespace
//! of its own. Inside it, `127.0.0.1:3000` is a different socket from the one
//! on the user's machine and from every other plan's, so nothing collides and
//! no agent has to be told to pick another port.
//!
//! # How it is put together
//!
//! Three processes per isolated plan, none of them privileged:
//!
//! ```text
//!   holder     unshare --user --net --mount --pid --fork sh -c ...
//!              Owns the namespaces, and is pid 1 of the plan's own process
//!              table: a `pkill` in the plan cannot reach anything outside it.
//!              Exists only so the namespace outlives the tool call that made
//!              it -- a namespace with no process in it is collected by the
//!              kernel.
//!
//!   slirp4netns  Gives the namespace a way OUT. A fresh namespace has only
//!              `lo`: no DNS, no crates.io, no git. slirp4netns puts a `tap0`
//!              at 10.0.2.100/24 in it and NATs from the host side, in
//!              userspace, with no root anywhere.
//!
//!   nsenter    How everything else gets IN. Prefixed to bash, tmux and
//!              Chrome so they start inside the namespace.
//! ```
//!
//! # Two things measured rather than assumed
//!
//! **`nsenter` needs `--preserve-credentials`.** Re-entering a namespace you
//! made yourself otherwise fails with `setgroups failed: Operation not
//! permitted`, because entering a user namespace ordinarily drops supplementary
//! groups and that is itself a privileged act. This one flag is the difference
//! between the feature working and not, and it is in none of the obvious
//! documentation.
//!
//! **Port discovery needs no entry at all.** `/proc/<holder>/net/tcp`, read from
//! the host, is the *namespace's* table, because `/proc/<pid>/net` is per
//! network namespace. So finding out what a plan is listening on costs one file
//! read and no subprocess. See [`listeners`] for the trap in that.
//!
//! # The namespace's loopback is a place to *put* things, not only to avoid
//!
//! `--disable-host-loopback` makes `127.0.0.1` inside a plan a dead end, and
//! [`crate::services`] is built around that: a shared database is reached at
//! its container address because a published port provably cannot be reached
//! from in here.
//!
//! But that same dead end is *empty and the plan's own*, which makes it the
//! best possible place to put the database. [`open_wells`] stands a relay on
//! `127.0.0.1:<the service's own port>` inside the namespace and splices it to
//! the container -- so `mongodb://localhost:27017` is true in this plan, false
//! on the user's machine, and true again with a different database in the plan
//! next door. Measured before it was written: a MongoDB handshake completed
//! through exactly this hop from inside a real plan.
//!
//! # A forward listens on the host, never in the plan
//!
//! The server opens the host port itself and hands the open socket to a relay
//! -- this same binary, put into the namespace in a hidden `--forward` mode
//! (see [`run_forward`]). A socket belongs to the network it was opened in, so
//! the relay accepts on the host and connects in the plan.
//!
//! slirp4netns can forward ports too, but only to `tap0`, and almost everything
//! a plan runs binds `127.0.0.1` instead. So a relay had to listen on `tap0`,
//! where it took the port it was forwarding: `/proc/<holder>/net/tcp` showed
//! it as a listener, so the forward was never removed, and a server restarting
//! on `0.0.0.0` found its own port in use.
//!
//! **The namespace lives in a process, not a name.** A daemon found again by a
//! stable name -- tmux's socket, most notably -- says nothing about which
//! *generation* of namespace it was last talking to. See
//! `tools::tmux::ensure_server` for the mismatch this causes and the fix.
//!
//! # What this is not
//!
//! **Not a security boundary.** A process in here still has the whole
//! filesystem and the user's own uid. It cannot take a port from another plan
//! or signal its processes; it can still delete his home directory. This is
//! collision avoidance, and saying so plainly is worth more than a guarantee
//! that does not hold -- `tools::Sandbox::root` makes the same admission about paths.

use super::{kill, lock, sanitise, wait_for_child, Namespace, NetworkError, Request};
use factory_core::PlanId;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// Where forwarded ports are drawn from.
///
/// High enough to sit above anything a project picks for itself, and above the
/// usual ephemeral range's busiest part, so a forward is unlikely to collide
/// with a socket the user's own machine opened a moment ago. Collisions are
/// retried rather than prevented -- see [`open_host_port`].
const HOST_PORT_LOW: u16 = 40000;
const HOST_PORT_HIGH: u16 = 49999;

/// Where the blocks of ports that keep their number on the host come from.
///
/// Below [`HOST_PORT_LOW`] and below Linux's usual ephemeral range (32768 up),
/// so neither a random forward nor an outgoing connection lands in one.
const HOST_BLOCKS_LOW: u16 = 20000;
const HOST_BLOCKS_HIGH: u16 = 29999;

/// How many ports one plan's block holds.
pub(super) const HOST_BLOCK: u16 = 16;

/// How many times a port draw is retried before giving up.
const PORT_ATTEMPTS: usize = 40;

/// Ports inside the namespace that are never forwarded to the user's badge.
///
/// Not a fixed list: the one port that must stay off the badge is Chrome's own
/// CDP port, and that number is chosen per plan at launch time rather than
/// known up front. It is tracked on [`Namespace::cdp_ports`] instead and
/// excluded there. This constant now names the *idea*, not any content -- kept
/// so a future private port has somewhere obvious to be added.
const NEVER_FORWARD: &[u16] = &[];

/// The address slirp4netns gives the namespace on `tap0`.
///
/// Fixed by slirp's own defaults rather than chosen here. A server may listen
/// on it instead of the loopback, so a forward tries both.
const GUEST_ADDR: &str = "10.0.2.100";

/// One shared service standing on a plan's own loopback.
///
/// # Why the target is kept and not just the pid
///
/// A plan's loopback has one socket per port, so only the **first** service on
/// a given port can be relayed -- and the user's own Redis and a project's are
/// both `:6379` by default, which makes that an ordinary case rather than a
/// corner. Recording only the port, as this once did, meant a second Redis was
/// told `127.0.0.1:6379` as well, and every read and write it made landed
/// silently in the *first* one's data.
///
/// So a well remembers which container it actually reaches, and
/// [`crate::services::address_for`] asks about that container rather than about
/// the number.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Well {
    /// The relay's pid inside the namespace, so it can be killed with the rest.
    pub(super) pid: u32,
    /// The container address it forwards to, as `host:port`.
    target: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Forward {
    pub(super) host_port: u16,
    /// The process carrying its connections, which holds the host port open.
    ///
    /// `None` only in a handover from a version that had slirp hold the port:
    /// see [`settle_forwards`].
    pub(super) relay: Option<u32>,
}

impl Namespace {
    /// Ports something inside the namespace is listening on.
    ///
    /// Read from the host, with no subprocess: `/proc/<pid>/net` is per network
    /// namespace, so this file *is* the namespace's table.
    ///
    /// **A well's port is not one of these, and the distinction is the whole
    /// reason `wells` is a separate field.** A well relay listens inside the
    /// namespace like anything else, so `/proc` reports it -- but it is the
    /// user's own database seen sideways, not a server this plan wrote.
    /// Forwarded, it would put a host port on the ports badge that opens a
    /// MongoDB wire protocol socket in a browser tab. Dropped here rather than
    /// hidden in [`forwards_of`], because unlike Chrome's CDP port there is no
    /// reason to carry it out of the namespace at all.
    fn listeners(&self) -> Vec<u16> {
        let open = open_sockets(&self.holder.to_string());
        let mut ports: Vec<u16> = open.into_iter().map(|(port, _)| port).collect();
        ports.sort_unstable();
        ports.dedup();
        forwardable(ports, &self.wells)
    }
}

/// Drops the ports that are listening but are not the plan's own server.
///
/// Pure, and separate from the `/proc` read for the reason [`parse_listeners`]
/// is: the suite runs on a bare machine, and this is the half worth pinning.
/// A well port that slipped through here would be forwarded to the user's
/// loopback and offered on his ports badge as something to open in a browser --
/// where it would answer his click in the MongoDB wire protocol.
fn forwardable(mut ports: Vec<u16>, wells: &HashMap<u16, Well>) -> Vec<u16> {
    ports.retain(|p| !NEVER_FORWARD.contains(p) && !wells.contains_key(p));
    ports
}

/// The listening sockets in the network of process `pid`, as [`parse_listeners`]
/// gives them.
fn open_sockets(pid: &str) -> Vec<(u16, u64)> {
    ["tcp", "tcp6"]
        .iter()
        .filter_map(|family| std::fs::read_to_string(format!("/proc/{pid}/net/{family}")).ok())
        .flat_map(|table| parse_listeners(&table))
        .collect()
}

/// What opens in a plan's network from one moment on, for telling the server
/// just started from one that was there before it.
pub struct PortWatch {
    owner: PlanId,
    own_network: bool,
    before: Vec<(u16, u64)>,
}

impl PortWatch {
    /// A subagent's network is its parent's. A plan with none of its own is on
    /// this machine's, where a port may be opened by anyone.
    pub fn start(plan: &PlanId) -> Self {
        // Read once: it copies the plan's record, and this is polled.
        let owner = super::owner_of(plan);
        let own_network = lock().contains_key(&owner);
        let mut watch = Self {
            owner,
            own_network,
            before: Vec::new(),
        };
        watch.before = watch.open();
        watch
    }

    pub fn own_network(&self) -> bool {
        self.own_network
    }

    fn open(&self) -> Vec<(u16, u64)> {
        if !self.own_network {
            return open_sockets("self");
        }
        // Nothing once the namespace has gone, rather than this machine's ports.
        let holder = lock().get(&self.owner).map(|ns| ns.holder);
        holder.map_or_else(Vec::new, |pid| open_sockets(&pid.to_string()))
    }

    /// Ports opened since the start, without shared services and browsers.
    pub fn opened(&self) -> Vec<u16> {
        let mut ports: Vec<u16> = self
            .open()
            .into_iter()
            .filter(|socket| !self.before.contains(socket))
            .map(|(port, _)| port)
            .collect();
        ports.sort_unstable();
        ports.dedup();
        if let Some(ns) = lock().get(&self.owner) {
            ports = forwardable(ports, &ns.wells);
            ports.retain(|port| !ns.cdp_ports.values().any(|cdp| cdp == port));
        }
        ports
    }

    /// Whether something that was listening on `port` at the start still is.
    pub fn still_held(&self, port: u16) -> bool {
        let open = self.open();
        self.before
            .iter()
            .any(|socket| socket.0 == port && open.contains(socket))
    }
}

/// Pulls the listening ports out of a `/proc/net/tcp` table, each with the
/// inode of its socket. That tells a server from the one that had its port
/// before it.
///
/// Split from the reading so it can be tested without a kernel -- the suite has
/// to run on a bare machine, per AGENTS.md.
///
/// Only state `0A` (`TCP_LISTEN`) counts. Every other line is an established
/// connection or a socket on its way down, and forwarding to those would
/// produce host ports that answer nothing.
fn parse_listeners(table: &str) -> Vec<(u16, u64)> {
    table
        .lines()
        .skip(1) // the header
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let local = fields.nth(1)?; // `local_address`, as ADDR:PORT in hex
            let state = fields.nth(1)?; // `st`, two hex digits
            if state != "0A" {
                return None;
            }
            let port = u16::from_str_radix(local.rsplit(':').next()?, 16).ok()?;
            let inode = fields.nth(5)?.parse().ok()?;
            Some((port, inode))
        })
        .filter(|(port, _)| *port != 0)
        .collect()
}

/// What a plan currently has forwarded, for the ports badge.
///
/// Chrome's CDP port is excluded, deliberately: it is forwarded like any other
/// listener so the relay can reach it, but it is not a port the user ever
/// wants to click -- it speaks CDP, not HTTP, and showing it would be a badge
/// entry that always fails to open in a browser. *Every* such port is
/// excluded, not just one: a subagent borrowing this namespace has a Chrome of
/// its own in it, and its port is no more clickable than its parent's.
pub fn forwards_of(plan: &PlanId) -> Vec<(u16, u16)> {
    let registry = lock();
    let Some(namespace) = registry.get(plan) else {
        return Vec::new();
    };
    let mut out: Vec<(u16, u16)> = namespace
        .forwards
        .iter()
        .filter(|(guest, _)| !namespace.cdp_ports.values().any(|cdp| cdp == *guest))
        .map(|(guest, forward)| (*guest, forward.host_port))
        .collect();
    out.sort_unstable();
    out
}

/// Brings the forward table into line with what the plan is actually listening
/// on: adds what is new, removes what has gone.
///
/// Returns true when anything changed, so the caller can avoid publishing an
/// event for a poll that found nothing.
pub async fn reconcile(plan: &PlanId) -> bool {
    let (listening, known, holder, cdp, host_ports) = {
        let registry = lock();
        let Some(namespace) = registry.get(plan) else {
            return false;
        };
        (
            namespace.listeners(),
            namespace.forwards.clone(),
            namespace.holder,
            namespace.cdp_ports.values().copied().collect::<Vec<u16>>(),
            namespace.host_ports,
        )
    };

    let (gone, new) = forward_changes(&listening, &known, &cdp);
    let mut changed = false;

    // Gone: the agent stopped its server, so the host port must stop answering.
    // Told to stop and forgotten under one lock, so a restart into an update
    // cannot hand on a forward that is already closing.
    if let Some(ns) = lock().get_mut(plan) {
        for guest in &gone {
            if let Some(forward) = ns.forwards.remove(guest) {
                forward.close();
                changed = true;
            }
        }
    }

    // New: something started listening, so give it a door on the host.
    for guest in new {
        if let Some(forward) = add_forward(holder, guest, host_ports).await {
            changed |= record_forward(plan, holder, guest, forward, |_| {});
        }
    }

    changed
}

/// Which forwards [`reconcile`] should remove and which it should add.
///
/// Chrome's CDP ports are left out of **both** answers. `reserve_cdp_port`
/// adds that forward *before* Chrome is listening -- it has to, since the port
/// is handed to Chrome at launch -- so for the seconds a launch takes the
/// forward exists with no listener behind it. Treating it as "gone" then tore
/// it down mid-launch, and the host's connection to Chrome was refused; plan
/// 114's subagent reported that as "the app is not running". Re-adding it as
/// "new" would be just as wrong: it would draw a random host port that matches
/// nothing Chrome printed. Those forwards belong to `reserve_cdp_port` alone.
fn forward_changes(
    listening: &[u16],
    known: &HashMap<u16, Forward>,
    cdp: &[u16],
) -> (Vec<u16>, Vec<u16>) {
    let mut gone: Vec<u16> = known
        .keys()
        .filter(|guest| !cdp.contains(guest) && !listening.contains(guest))
        .copied()
        .collect();
    gone.sort_unstable();
    let new = listening
        .iter()
        .filter(|guest| !cdp.contains(guest) && !known.contains_key(guest))
        .copied()
        .collect();
    (gone, new)
}

/// How often a plan's namespace is asked what it is listening on.
///
/// A poll rather than a subscription because the kernel offers no "a socket
/// started listening" notification for another namespace. One `read` of a small
/// `/proc` file per second per isolated plan is cheap enough that a smarter
/// scheme would be optimising the wrong thing.
const POLL: std::time::Duration = std::time::Duration::from_secs(1);

/// Starts watching a plan's namespace for ports, if nothing is watching yet.
///
/// Idempotent, and that matters: this is called at the top of every turn, and a
/// second watcher would mean two tasks racing to forward the same port.
pub fn watch(plan: &PlanId) {
    {
        let mut watched = match watchers().lock() {
            Ok(w) => w,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !watched.insert(plan.clone()) {
            return;
        }
    }

    let plan = plan.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(POLL).await;

            // The namespace is gone -- the plan was merged or archived. Stop,
            // and let a future turn start a fresh watcher.
            if !lock().contains_key(&plan) {
                break;
            }

            // Only publish when something actually changed: this runs once a
            // second forever, and pushing an unchanged plan down every open
            // socket would repaint the conversation for nothing.
            if reconcile(&plan).await {
                if let Some(current) = crate::api::snapshot(&plan) {
                    crate::events::publish(&current);
                }
            }
        }

        if let Ok(mut watched) = watchers().lock() {
            watched.remove(&plan);
        }
    });
}

/// Plans that already have a watcher running.
static WATCHERS: OnceLock<Mutex<std::collections::HashSet<PlanId>>> = OnceLock::new();

fn watchers() -> &'static Mutex<std::collections::HashSet<PlanId>> {
    WATCHERS.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

impl Forward {
    /// Closes the host port. Connections already open run to their end.
    pub(super) fn close(&self) {
        if let Some(relay) = self.relay {
            // SAFETY: a signal to a process this module started.
            unsafe { libc::kill(relay as i32, libc::SIGTERM) };
        }
    }
}

/// Forwards a plan's port to a free port on the host.
async fn add_forward(holder: u32, guest: u16, host_ports: Option<u16>) -> Option<Forward> {
    let listener = open_host_port(guest, host_ports)?;
    start_forward(holder, guest, listener).await
}

/// Records a forward, along with whatever `also` notes about it. If the
/// namespace it leads into was closed while it was being made, nothing would
/// ever end it, so it is ended here instead.
fn record_forward(
    plan: &PlanId,
    holder: u32,
    guest: u16,
    forward: Forward,
    also: impl FnOnce(&mut Namespace),
) -> bool {
    let mut registry = lock();
    match registry.get_mut(plan) {
        Some(namespace) if namespace.holder == holder => {
            namespace.forwards.insert(guest, forward);
            also(namespace);
            true
        }
        _ => {
            if let Some(relay) = forward.relay {
                kill(relay);
            }
            false
        }
    }
}

/// Opens a port on the host for a plan's port `guest`.
///
/// The retry is the point. A host port is chosen at random rather than
/// allocated, so two plans can pick the same number; rather than coordinate,
/// this asks and moves on when refused, which is both simpler and correct under
/// a race with a process that is not ours at all.
///
/// A port in the plan's own block (`host_ports`) asks for its own number
/// first. If something else has taken it since, a random one is still better
/// than no forward: the user can open the server from the ports badge.
fn open_host_port(guest: u16, host_ports: Option<u16>) -> Option<std::net::TcpListener> {
    let keeps_number = host_ports.is_some_and(|first| in_block(first, guest));
    if keeps_number {
        if let Ok(listener) = std::net::TcpListener::bind(("127.0.0.1", guest)) {
            return Some(listener);
        }
    }
    let listener = open_random_port()?;
    if keeps_number {
        leptos::logging::warn!(
            "port {guest} is taken on this machine, so a plan's server on it \
             was forwarded to {} instead",
            listener.local_addr().ok()?.port()
        );
    }
    Some(listener)
}

fn open_random_port() -> Option<std::net::TcpListener> {
    (0..PORT_ATTEMPTS).find_map(|_| std::net::TcpListener::bind(("127.0.0.1", random_port())).ok())
}

/// Starts the relay that carries connections from `listener`, a socket on the
/// host, to port `guest` in the plan's network. See [`run_forward`].
async fn start_forward(
    holder: u32,
    guest: u16,
    listener: std::net::TcpListener,
) -> Option<Forward> {
    let host_port = listener.local_addr().ok()?.port();
    let socket = std::os::fd::OwnedFd::from(listener);
    let mode = ["--forward", &guest.to_string()];
    let relay = spawn_relay(holder, &mode, socket.into()).await?;
    Some(Forward {
        host_port,
        relay: Some(relay),
    })
}

/// The argv that starts one relay inside a plan's namespace.
///
/// Split out from the spawning so the *direction of travel* can be tested
/// without a kernel, which is worth a test of its own: a relay with its bind
/// and target the wrong way round starts happily, listens on an address
/// nothing uses, and does nothing at all.
///
/// This binary rather than `socat`: `socat` is not a listed prerequisite in
/// AGENTS.md, and the binary can do the job itself.
fn relay_argv(holder: u32, exe: &str, mode: &[&str]) -> Vec<String> {
    let mut argv = vec![
        "nsenter".to_string(),
        "--preserve-credentials".to_string(),
        format!("--user=/proc/{holder}/ns/user"),
        format!("--net=/proc/{holder}/ns/net"),
        "--".to_string(),
        exe.to_string(),
    ];
    argv.extend(mode.iter().map(|arg| arg.to_string()));
    argv
}

/// Starts this binary inside a plan's network in one of its relay modes.
///
/// Returns the pid only when the process is still alive a moment later: an
/// immediate exit means it could not be started or, for a well, that the
/// address it was to listen on is taken, and the caller must not claim it
/// works.
async fn spawn_relay(holder: u32, mode: &[&str], stdin: std::process::Stdio) -> Option<u32> {
    use crate::tools::inside;

    // Run from an open file: a rebuild may have replaced this program on disk
    // since it started, which leaves its old path naming nothing.
    let program = inside::open_program().ok()?;
    let argv = relay_argv(holder, &inside::path_of(&program), mode);

    let mut command = tokio::process::Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(stdin)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(false);
    inside::keep_open(&mut command, &program);
    let mut child = command.spawn().ok()?;
    // This holds a forward's host port open for as long as it lives.
    drop(command);
    let pid = child.id()?;

    // Short: this only has to outlast the bind syscall, not the process's
    // whole life, and every forward already waits on this before it is usable.
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    match child.try_wait() {
        Ok(Some(_)) => None,
        Ok(None) => Some(pid),
        // Could not even ask. A relay we cannot account for is a leak.
        Err(_) => {
            kill(pid);
            None
        }
    }
}

/// Whether a port is in the block starting at `first`.
fn in_block(first: u16, port: u16) -> bool {
    (first..first + HOST_BLOCK).contains(&port)
}

/// Picks the block of ports that keep their number on the host for a plan.
///
/// Every other forward gets a random host port, which is no use to a program
/// outside the plan that is told to connect to the number the server bound --
/// the WSL container runtime VM connecting back to `127.0.0.1` is the case this
/// was made for. A block per plan lets several plans do that at once.
///
/// `held` is the first port of every block other plans have. The search starts
/// at a place set by the plan's id, so a plan usually gets the same block again
/// after a server restart.
pub(super) fn choose_host_ports(plan: &PlanId, held: &[u16]) -> Option<u16> {
    choose_block(plan, |first| {
        !held.contains(&first)
            && (first..first + HOST_BLOCK)
                .all(|port| std::net::TcpListener::bind(("127.0.0.1", port)).is_ok())
    })
}

/// The first block that is `free`, in the order this plan tries them.
fn choose_block(plan: &PlanId, free: impl Fn(u16) -> bool) -> Option<u16> {
    use std::hash::{DefaultHasher, Hash as _, Hasher as _};

    let blocks = (HOST_BLOCKS_HIGH - HOST_BLOCKS_LOW + 1) / HOST_BLOCK;
    let mut hasher = DefaultHasher::new();
    plan.as_str().hash(&mut hasher);
    let start = (hasher.finish() % u64::from(blocks)) as u16;
    (0..blocks)
        .map(|step| HOST_BLOCKS_LOW + (start + step) % blocks * HOST_BLOCK)
        .find(|first| free(*first))
}

/// A port in the forwarding range.
///
/// Seeded from the clock rather than pulled from a crate: this needs to be
/// unpredictable enough to avoid a collision, which is a much weaker
/// requirement than randomness, and it saves a dependency. Collisions are
/// caught and retried by the caller regardless.
fn random_port() -> u16 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos.wrapping_mul(6364136223846793005).rotate_left(17);
    HOST_PORT_LOW + (mixed % port_span()) as u16
}

/// How many ports the forwarding range holds.
fn port_span() -> u64 {
    (HOST_PORT_HIGH - HOST_PORT_LOW) as u64 + 1
}

impl Namespace {
    pub(super) async fn create(plan: &PlanId, request: &Request) -> Result<Self, NetworkError> {
        use tokio::process::Command;

        // Whatever a *previous* server left behind for this plan. A namespace
        // lives in a process, not on disk, so a server that restarts has no
        // registry -- but the holder and slirp it started are still running,
        // still holding ports, and now unreachable. Reclaimed here, keyed by
        // the plan, in the spirit of `factory_browser::sweep_orphans`.
        reclaim_previous(plan);

        // What the holder will be, which is the whole of the difference
        // between the two isolated kinds. A sealed plan's script builds it a
        // filesystem, where the other's mounts a fresh `/proc` and `/tmp`; everything
        // below this point -- slirp, the api socket, the pidfile, the registry
        // entry -- is identical for both, which is the point of building it
        // this way rather than as two `create`s.
        let sealed = request.isolation.is_sealed();
        let mount_plan = if sealed {
            let mounts = super::mount::MountPlan::with_allowed(
                plan.as_str(),
                &request.workspace,
                request.city_root.as_deref(),
                &request.allowed,
            );
            // A machine with no browser is not a reason to refuse the plan.
            Some(match factory_browser::browser_program() {
                Ok(program) => {
                    let folders = factory_browser::browser_folders(&program).await;
                    let folders = folders.unwrap_or_else(|why| {
                        leptos::logging::warn!(
                            "{plan} may not be able to start a browser: what {} runs could not \
                             be found out. {why}",
                            program.display()
                        );
                        Vec::new()
                    });
                    mounts.with_browser(
                        &program,
                        &folders,
                        &request.workspace,
                        &super::mount::home_directory(),
                    )
                }
                Err(_) => mounts,
            })
        } else {
            None
        };

        // A sealed plan's `/tmp` is private already.
        let tmp = match sealed {
            true => None,
            false => Some(
                super::tmp::prepare(plan, &request.workspace, request.city_root.as_deref())
                    .map_err(|e| {
                        NetworkError::Failed(format!(
                            "its own /tmp could not be made in {}: {e}",
                            request.workspace.display()
                        ))
                    })?,
            ),
        };

        // `--pid` gives the plan a process table of its own, so a `pkill` in it
        // cannot reach the user's server or another plan's. `--mount` is what
        // lets it have a `/proc` that shows that table. The holder is pid 1.
        let unshare_args = [
            "--user",
            "--map-root-user",
            "--net",
            "--mount",
            // A drive the user mounts later still appears in the plan, and
            // nothing the plan mounts appears outside it.
            "--propagation",
            "slave",
            "--pid",
            "--fork",
            "--",
        ];

        // `lo` up: a plan's own server on 127.0.0.1 is the entire point, and a
        // fresh namespace's loopback is DOWN. A sealed plan's script does the
        // same thing at its end, after it has a filesystem to do it from.
        let script = match (&mount_plan, &tmp) {
            (Some(mount_plan), _) => super::mount::holder_script(mount_plan),
            (None, Some((_, mounts))) => isolated_holder(mounts),
            (None, None) => unreachable!("a plan is sealed or has a /tmp made for it"),
        };

        // The holder. `--map-root-user` so the agent is root *inside* its own
        // namespace, which is what lets it bring up `lo` -- and, for a sealed
        // plan, mount and pivot_root at all. It is still the user's uid
        // everywhere that matters, because a user namespace maps rather than
        // grants: measured, a write to `/usr/bin` from inside is refused.
        let mut holder = Command::new("unshare")
            .args(unshare_args)
            .arg("sh")
            .arg("-c")
            .arg(&script)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            // Read only if it fails. An isolated plan's script lets go of it
            // before anything runs in there.
            .stderr(match sealed {
                true => std::process::Stdio::null(),
                false => std::process::Stdio::piped(),
            })
            .kill_on_drop(false)
            .spawn()
            .map_err(|e| NetworkError::Failed(format!("could not run unshare: {e}")))?;

        let holder_pid = holder
            .id()
            .ok_or_else(|| NetworkError::Failed("unshare exited immediately".to_string()))?;

        // `--fork` means the namespace belongs to a *child* of the process just
        // spawned, so wait for that child to exist before naming it.
        let inner = match wait_for_child(holder_pid).await {
            Some(pid) => pid,
            None => {
                kill(holder_pid);
                return Err(NetworkError::Unprivileged(format!(
                    "unshare could not create the namespace{}",
                    last_words(holder).await
                )));
            }
        };

        let api_socket = api_socket_path(plan);
        if let Some(parent) = api_socket.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::remove_file(&api_socket);

        let slirp = Command::new("slirp4netns")
            .args([
                "--configure",
                "--mtu=65520",
                // The namespace must not reach back into the host's own
                // loopback: that is where the user's services live, and
                // reaching them is exactly the collision being prevented.
                "--disable-host-loopback",
                "--api-socket",
            ])
            .arg(&api_socket)
            .arg(inner.to_string())
            .arg("tap0")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(false)
            .spawn()
            .map_err(|e| NetworkError::Failed(format!("could not run slirp4netns: {e}")))?;

        let slirp_pid = slirp
            .id()
            .ok_or_else(|| NetworkError::Failed("slirp4netns exited immediately".to_string()))?;

        // slirp writes the socket once it is ready to be asked things. Waiting
        // for the file is what stops the first forward racing the daemon.
        if !wait_for_socket(&api_socket).await {
            kill(slirp_pid);
            // Killing `unshare` alone would leave the holder behind.
            kill(inner);
            let _ = holder.start_kill();
            return Err(NetworkError::Failed(format!(
                "slirp4netns did not come up; its API socket never appeared{}",
                last_words(holder).await
            )));
        }

        // Recorded so a future server can find these two again. Written only
        // once both are up: a pidfile naming a process that never started is
        // worse than none.
        remember_pids(&api_socket, inner, slirp_pid);

        // A plan is not ready when its holder *exists* -- it is ready when the
        // holder's script has finished. A command let in before `/proc` is
        // mounted would see the user's processes, and a sealed plan has more
        // to wait for: between those two moments its script is still mounting,
        // and `pivot_root` has not happened, so anything entering sees a
        // half-built namespace: the old root, no private `/tmp`, no resolver.
        // Measured as an intermittent failure of the live test (`/proc/1/comm`
        // answering `sh` rather than `sleep`), which is exactly that window
        // seen from outside.
        //
        // The holder changes its name as the very last thing it does, which is
        // the script's own report that it finished. Waited for here rather
        // than in each of the ~100 callers of `enter_prefix`.
        let ready = if sealed { "sleep" } else { ISOLATED_READY };
        if !wait_for_holder(inner, ready).await {
            kill(slirp_pid);
            kill(inner);
            let _ = holder.start_kill();
            let what = if sealed {
                "the sealed plan's filesystem was never finished"
            } else {
                "this machine would not give it a process list and a /tmp of its own"
            };
            return Err(NetworkError::Failed(format!(
                "{what}{}",
                last_words(holder).await
            )));
        }

        Ok(Self {
            holder: inner,
            slirp: slirp_pid,
            api_socket,
            forwards: HashMap::new(),
            cdp_ports: HashMap::new(),
            wells: HashMap::new(),
            // Recorded only for a sealed plan, and it is what every later
            // `enter_prefix` reads to know this namespace has a filesystem of
            // its own.
            scratch: mount_plan.as_ref().map(|plan| plan.root.clone()),
            cargo_home: mount_plan.as_ref().and_then(|p| p.cargo_home.clone()),
            tmp: tmp.map(|(folder, _)| folder),
            workdir: mount_plan.map_or_else(|| request.workspace.clone(), |plan| plan.workdir),
            // `ensure` picks these, once it can see what other plans hold.
            host_ports: None,
        })
    }

    pub(super) fn tear_down(&self) {
        // What namespace this is, read while the holder is still alive --
        // `/proc/<holder>/ns/net` is the only name it has, and it goes when the
        // holder does. Captured first so the sweep below has something to
        // match against after the kills have started.
        let theirs = std::fs::read_link(format!("/proc/{}/ns/net", self.holder)).ok();

        // Relays first: killing each before the holder avoids a moment where it
        // is still accepting into a namespace whose holder is already gone.
        for forward in self.forwards.values() {
            if let Some(pid) = forward.relay {
                kill(pid);
            }
        }
        // The well relays are relays too, and leak in exactly the same way if
        // they are missed -- one process per shared service per plan, holding
        // an open socket to a database, for the life of the server.
        for well in self.wells.values() {
            kill(well.pid);
        }

        // Anything else on that network. What the plan ran goes with the holder
        // below, which is pid 1 of their process table; this is for a relay
        // that lost its place in the lists above.
        //
        // Swept BEFORE the holder is killed, deliberately: while the holder
        // lives the namespace cannot be collected, so its inode cannot be
        // recycled under a different namespace and a pid matched here is
        // provably still in this one. See [`sweep`].
        if let Some(theirs) = &theirs {
            sweep(theirs, self.holder);
        }

        // slirp next: it holds a descriptor on the namespace, and killing the
        // holder while it watches produces a noisy log for no benefit.
        kill(self.slirp);
        end_holder(self.holder);
        let _ = std::fs::remove_file(&self.api_socket);
        let _ = std::fs::remove_file(pid_path(&self.api_socket));

        // The scratch root a sealed plan was assembled in. Empty by now: every
        // mount in it belonged to the holder's own mount namespace and went
        // with the holder, and `pivot_root` left the directories themselves
        // behind. Found by looking after a live test rather than by reasoning
        // -- four skeleton roots were sitting under `$XDG_RUNTIME_DIR`, one per
        // plan ever sealed, for the life of the machine.
        //
        // `remove_dir_all` is safe here precisely because it is empty: if a
        // mount somehow survived, the directory would be non-empty and busy,
        // and the removal fails rather than reaching through a live bind into
        // the user's own files. Best effort, like everything else here.
        if let Some(root) = &self.scratch {
            let _ = std::fs::remove_dir_all(root);
        }
    }
}

/// Where the pids of a plan's two processes are recorded.
fn pid_path(api_socket: &std::path::Path) -> PathBuf {
    api_socket.with_extension("pid")
}

/// Kills everything still inside a namespace this server made, except `keep`.
///
/// # Why this has to exist
///
/// A namespace is collected when the last process in it exits -- so one
/// survivor keeps it, and everything in it, alive for the life of the machine.
/// Killing the holder is not enough, because the holder is not the only thing
/// in there.
///
/// What a plan runs is in a process namespace too, where the kernel ends the
/// whole table the moment pid 1 dies. But the relays are not: they enter only
/// the network, so that nothing in the plan can signal them. Nor is anything a
/// server from before plans had a process table left behind, and that is what
/// this was written for: whatever daemonised simply carried on, reparented to
/// the user's `systemd --user`, off every process tree Kingdom knows about,
/// pinning a namespace nothing can name any more.
///
/// Measured on a developer machine: **20 stray `dbus-daemon --session`
/// processes**, in three batches matching three plans torn down over two days,
/// all in one orphaned network namespace with no holder, no slirp and no relay
/// left. Nothing had autolaunched them on purpose -- a session bus is what
/// libdbus starts by itself when a program that wants one finds
/// `DBUS_SESSION_BUS_ADDRESS` unset, which inside a fresh namespace it always
/// is. That is the shape of the bug in general: Kingdom cannot enumerate what
/// an agent might start, so teardown must be defined over *the namespace*
/// rather than over a list of processes Kingdom remembers starting.
///
/// # Why it cannot run away
///
/// Two things bound it, and both matter:
///
/// - **It refuses to sweep our own network.** If the namespace being torn down
///   reads as the one this server is in, the pids matching it are the user's
///   whole session -- his editor, his browser, his terminal. That is the one
///   mistake here that would be catastrophic rather than merely wrong, so it is
///   checked explicitly and the sweep abandoned. It is also the condition that
///   makes a *stale* namespace harmless, exactly as `reclaim_previous` already
///   argues for a single recorded pid.
/// - **The namespace is pinned while it reads.** Callers sweep before killing
///   the holder, so the namespace cannot be collected mid-scan and its inode
///   cannot be recycled under something else. Without that, `net:[4026533208]`
///   read from two processes a moment apart would not provably mean the same
///   namespace.
///
/// `slirp4netns` is never caught by this: it stays on the *host* network and
/// only puts a `tap0` in the plan's, so it reads as ours and is filtered by the
/// first rule anyway. It is killed by name, by the caller, as it always was.
fn sweep(theirs: &std::path::Path, keep: u32) {
    // The check that makes everything below safe. A failure to read our own
    // namespace is treated as "do not sweep": the guard is the whole defence,
    // and a sweep that cannot prove it is pointed elsewhere must not run.
    let Ok(ours) = std::fs::read_link("/proc/self/ns/net") else {
        return;
    };
    if theirs == ours {
        return;
    }

    let Ok(entries) = std::fs::read_dir("/proc") else {
        return;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        // The holder is the caller's to kill, and killing it here would
        // unpin the namespace in the middle of the scan.
        if pid == keep || pid == std::process::id() {
            continue;
        }
        if std::fs::read_link(format!("/proc/{pid}/ns/net"))
            .ok()
            .as_deref()
            == Some(theirs)
        {
            kill(pid);
        }
    }
}

/// The process table `pid` is in, as the kernel names it. `pid` may be `self`.
fn process_table(pid: impl std::fmt::Display) -> Option<String> {
    let link = std::fs::read_link(format!("/proc/{pid}/ns/pid")).ok()?;
    Some(link.to_string_lossy().into_owned())
}

/// Kills a holder and, with it, everything in its process table.
///
/// Returns once they have gone, so that the caller can remove their files. A
/// copy of this server that ran in there may have left browser profiles that
/// no later server could tell were abandoned, so those go too.
fn end_holder(holder: u32) {
    let theirs = process_table(holder);
    kill(holder);
    let Some(theirs) = theirs.filter(|t| process_table("self").is_some_and(|ours| ours != *t))
    else {
        return;
    };
    for _ in 0..40 {
        if !std::path::Path::new(&format!("/proc/{holder}")).exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    factory_browser::sweep_namespace(&theirs);
}

/// Stops everything that shares `network` with `pid`, but not `pid` itself --
/// which keeps the namespace from being collected meanwhile, as [`sweep`]
/// needs. Does nothing if `pid` is not in that network.
pub(crate) fn stop_beside(pid: u32, network: &std::path::Path) {
    let its = std::fs::read_link(format!("/proc/{pid}/ns/net")).ok();
    if its.as_deref() == Some(network) {
        sweep(network, pid);
    }
}

fn remember_pids(api_socket: &std::path::Path, holder: u32, slirp: u32) {
    let table = process_table("self").unwrap_or_default();
    let _ = std::fs::write(
        pid_path(api_socket),
        format!("{holder}\n{slirp}\n{table}\n"),
    );
}

/// The holder and slirp a pidfile names, if they are numbers in the process
/// table `ours`. A copy of this server inside a plan has its own numbering but
/// shares the runtime directory. A file with no table is from before plans had
/// one, and is taken at its word.
fn recorded_pids(recorded: &str, ours: Option<&str>) -> (Option<u32>, Option<u32>) {
    let mut lines = recorded.lines().map(str::trim);
    let mut pid = || lines.next().and_then(|line| line.parse().ok());
    let pids = (pid(), pid());
    match lines.next() {
        Some(table) if !table.is_empty() && Some(table) != ours => (None, None),
        _ => pids,
    }
}

/// Kills the holder, slirp and any relays a previous server left for this
/// plan.
///
/// Best effort throughout, and **paranoid about pid reuse**: a pid is a
/// recycled number, so a stale file naming 4242 must not kill whatever happens
/// to be 4242 today. Each process is therefore identified before it is
/// signalled, and by something specific to *this* plan:
///
/// - slirp by its command line, which carries this plan's api-socket path.
/// - the holder by its network namespace differing from our own. It cannot be
///   matched on its command line: `unshare --fork` runs it through a shell that
///   `exec`s `sleep`, which replaces the argv, so the word "unshare" is on the
///   *parent* and never on the process actually holding the namespace.
/// - a relay, found by scanning for our own binary's `--relay` argv whose net
///   namespace matches the holder's. Like the holder, a relay left running
///   keeps its namespace alive on its own -- the same trap this whole design
///   exists to close for tmux, reproduced here if it were left unhandled.
///
/// That last one is now the general case rather than a special one: anything
/// still in the namespace keeps it alive, whether Kingdom started it or an
/// agent did, so the scan matches on the namespace and not on argv. See
/// [`sweep`].
fn reclaim_previous(plan: &PlanId) {
    let api_socket = api_socket_path(plan);
    let Ok(recorded) = std::fs::read_to_string(pid_path(&api_socket)) else {
        return;
    };

    let (holder, slirp) = recorded_pids(&recorded, process_table("self").as_deref());

    // slirp first, as in `tear_down`: it watches the namespace, and killing
    // what it watches out from under it logs noise for no benefit.
    if let Some(pid) = slirp {
        let ours = api_socket.to_string_lossy();
        if let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) {
            if String::from_utf8_lossy(&cmdline).contains(ours.as_ref()) {
                kill(pid);
            }
        }
    }

    // Everything still in there, before the holder: relays, and anything the
    // agent left daemonised beside them. Identified by the namespace rather
    // than by argv -- a relay was recognisable by its `--relay`, but a stray
    // session bus is not recognisable by anything, and the namespace is what
    // they actually have in common. Swept while the holder still pins it; see
    // [`sweep`] for both halves of why that is safe.
    if let Some(holder_pid) = holder {
        if let Ok(theirs) = std::fs::read_link(format!("/proc/{holder_pid}/ns/net")) {
            sweep(&theirs, holder_pid);
        }
    }

    if let Some(pid) = holder {
        let theirs = std::fs::read_link(format!("/proc/{pid}/ns/net")).ok();
        let ours = std::fs::read_link("/proc/self/ns/net").ok();
        // A process on our own network is not a holder of anything, whatever
        // the file says. This is the check that makes a stale pid harmless.
        if theirs.is_some() && theirs != ours {
            end_holder(pid);
        }
    }

    let _ = std::fs::remove_file(&api_socket);
    let _ = std::fs::remove_file(pid_path(&api_socket));
}

/// Where a plan's slirp control socket lives.
///
/// Under the runtime directory rather than the plan's worktree: it is a socket
/// belonging to a running process, not part of the work, and a stray socket
/// file in a worktree would show up in `git status` and in the review drawer.
fn api_socket_path(plan: &PlanId) -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("kingdom-netns")
        .join(format!("{}.sock", sanitise(plan.as_str())))
}

async fn wait_for_socket(path: &std::path::Path) -> bool {
    for _ in 0..100 {
        if path.exists() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    false
}

/// What a holder that failed had to say, to go after the error it caused.
async fn last_words(holder: tokio::process::Child) -> String {
    let said = tokio::time::timeout(std::time::Duration::from_secs(2), holder.wait_with_output());
    match said.await {
        Ok(Ok(out)) if !out.stderr.is_empty() => {
            format!(": {}", String::from_utf8_lossy(&out.stderr).trim())
        }
        _ => String::new(),
    }
}

/// The script an isolated plan's holder runs, as pid 1 of its process table.
/// `mounts` gives it its `/tmp`: see [`super::tmp`].
///
/// It must outlive anything the plan does, so it ignores the signals a plan's
/// command could send it. It stays a shell because pid 1 inherits every orphan
/// and has to collect it: a bare `sleep` there leaves each one a zombie.
fn isolated_holder(mounts: &str) -> String {
    format!(
        "set -e\nmount -t proc proc /proc\n{mounts}ip link set lo up\n\
         trap '' HUP INT QUIT TERM; set +e; exec 2>/dev/null\n\
         printf {ISOLATED_READY} > /proc/self/comm\n\
         while :; do sleep infinity & wait; done"
    )
}

/// What [`isolated_holder`] calls itself once it is ready.
const ISOLATED_READY: &str = "plan-init";

/// Waits for a holder's script to finish, which it reports by becoming `ready`.
///
/// A sealed plan's ends in `exec sleep infinity`, which replaces the shell
/// **in place** -- so the moment `/proc/<holder>/comm` reads `sleep`, every
/// mount is made and the `pivot_root` is done. Before that it reads `sh`, and
/// anything entering lands in a namespace that is still being assembled. An
/// isolated plan's names itself instead: see [`isolated_holder`].
///
/// Read from the host's `/proc` on purpose: from out here `holder` names the
/// holder by its real pid; inside its own PID namespace it is pid 1.
async fn wait_for_holder(holder: u32, ready: &str) -> bool {
    for _ in 0..250 {
        match std::fs::read_to_string(format!("/proc/{holder}/comm")) {
            Ok(comm) if comm.trim() == ready => return true,
            // Gone entirely: the script failed -- a refused resolver, most
            // likely. Nothing to wait for, and the caller reports it.
            Err(_) => return false,
            Ok(_) => {}
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    false
}

async fn remove_hostfwd(api_socket: &std::path::Path, id: i64) -> Result<(), String> {
    let request = serde_json::json!({
        "execute": "remove_hostfwd",
        "arguments": { "id": id }
    });
    ask(api_socket, &request).await.map(|_| ())
}

/// Checks that a namespace taken over from the program this one replaced still
/// has its way out, and that each of its forwards is still carried. False when
/// slirp does not answer.
///
/// A version before [`run_forward`] had slirp hold the host ports, with a relay
/// listening inside the namespace. Those are closed, and opened again on the
/// same host port the way they are made now.
pub(super) async fn settle_forwards(namespace: &mut Namespace, network: &std::path::Path) -> bool {
    let request = serde_json::json!({ "execute": "list_hostfwd" });
    let asked = ask(&namespace.api_socket, &request);
    let answered = tokio::time::timeout(std::time::Duration::from_secs(5), asked).await;
    let Ok(Ok(reply)) = answered else {
        return false;
    };
    let entries = reply["return"]["entries"].as_array();
    let Some(entries) = entries.or(reply["entries"].as_array()) else {
        return false;
    };
    for id in entries.iter().filter_map(|e| e["id"].as_i64()) {
        let _ = remove_hostfwd(&namespace.api_socket, id).await;
    }
    let held_by_slirp = |port: u16| entries.iter().any(|e| e["host_port"] == port);

    for (guest, forward) in std::mem::take(&mut namespace.forwards) {
        let host_port = forward.host_port;
        let settled = if held_by_slirp(host_port) {
            if let Some(relay) = forward.relay {
                kill(relay);
            }
            match std::net::TcpListener::bind(("127.0.0.1", host_port)) {
                Ok(listener) => start_forward(namespace.holder, guest, listener).await,
                Err(_) => None,
            }
        } else {
            let relay = forward.relay.map(|pid| format!("/proc/{pid}/ns/net"));
            let carried = relay
                .and_then(|path| std::fs::read_link(path).ok())
                .is_some_and(|its| its == network);
            carried.then_some(forward)
        };
        // One that is dropped here is made afresh by the watcher.
        if let Some(forward) = settled {
            namespace.forwards.insert(guest, forward);
        }
    }
    true
}

async fn ask(
    api_socket: &std::path::Path,
    request: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut stream = tokio::net::UnixStream::connect(api_socket)
        .await
        .map_err(|e| format!("slirp's control socket would not open: {e}"))?;
    stream
        .write_all(request.to_string().as_bytes())
        .await
        .map_err(|e| format!("slirp would not take the request: {e}"))?;
    // slirp reads until the write half closes, then answers.
    stream
        .shutdown()
        .await
        .map_err(|e| format!("slirp's socket would not flush: {e}"))?;

    let mut reply = Vec::new();
    stream
        .read_to_end(&mut reply)
        .await
        .map_err(|e| format!("slirp gave no answer: {e}"))?;

    let reply: serde_json::Value =
        serde_json::from_slice(&reply).map_err(|e| format!("slirp's answer was not JSON: {e}"))?;
    if let Some(error) = reply.get("error") {
        return Err(error.to_string());
    }
    Ok(reply)
}

/// Runs this process as a relay: one TCP splice from `bind` to `target`, and
/// nothing else.
///
/// This is how a shared service stands on a plan's own loopback; see
/// [`open_wells`]. Never returns: it serves connections until killed, which is
/// what [`Namespace::tear_down`] and [`reclaim_previous`] do to end its life.
pub async fn run_relay(bind: &str, target: &str) {
    let listener = match tokio::net::TcpListener::bind(bind).await {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("relay could not bind {bind}: {e}");
            std::process::exit(1);
        }
    };
    relay(listener, vec![target.to_string()], std::future::pending()).await;
}

/// Runs this process as the relay behind one forward: it accepts from the host
/// socket it was given as its standard input, and connects to `guest` in the
/// network it was started in. It listens on nothing itself, so the port stays
/// the plan's own.
///
/// SIGTERM closes the host port and lets the open connections finish; a second
/// one ends it at once.
pub async fn run_forward(guest: u16) {
    use std::os::fd::FromRawFd as _;
    use tokio::signal::unix::{signal, SignalKind};

    // SAFETY: standard input is open, and nothing else in this process uses it.
    let listener = unsafe { std::net::TcpListener::from_raw_fd(0) };
    let ready = listener
        .set_nonblocking(true)
        .and_then(|()| tokio::net::TcpListener::from_std(listener))
        .and_then(|listener| {
            let term = || signal(SignalKind::terminate());
            Ok((listener, term()?, term()?))
        });
    let (listener, mut stop, mut end) = match ready {
        Ok(ready) => ready,
        Err(e) => {
            eprintln!("could not forward to {guest}: {e}");
            std::process::exit(1);
        }
    };

    let targets = ["127.0.0.1", GUEST_ADDR].map(|address| format!("{address}:{guest}"));
    tokio::select! {
        () = relay(listener, targets.to_vec(), async { stop.recv().await; }) => {}
        () = async { end.recv().await; end.recv().await; } => {}
    }
}

/// Carries each connection `listener` takes to the first of `targets` that
/// accepts it. On `stop` it stops listening, and returns when the connections
/// it already has are done.
async fn relay(
    listener: tokio::net::TcpListener,
    targets: Vec<String>,
    stop: impl std::future::Future<Output = ()>,
) {
    let mut connections = tokio::task::JoinSet::new();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            () = &mut stop => break,
            accepted = listener.accept() => {
                if let Ok((inbound, _)) = accepted {
                    connections.spawn(carry(inbound, targets.clone()));
                }
            }
            Some(_) = connections.join_next() => {}
        }
    }
    drop(listener);
    while connections.join_next().await.is_some() {}
}

async fn carry(mut inbound: tokio::net::TcpStream, targets: Vec<String>) {
    for target in &targets {
        match tokio::net::TcpStream::connect(target).await {
            Ok(mut outbound) => {
                let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                return;
            }
            // Closing the client with no word reads, at the far end, as a
            // protocol error; say here which address was dead.
            Err(e) => eprintln!("relay -> {target}: {e}"),
        }
    }
}

/// Puts a city's shared services on this plan's own loopback, so an agent can
/// reach its database at the address it would reach it at anywhere else.
///
/// # Why this is the right place for a database
///
/// [`crate::services`] hands a plan its well as a container address --
/// `172.31.4.10:27017` -- because a container published to the user's loopback
/// is provably unreachable through `--disable-host-loopback`. That is true and
/// stays true. But it means every project with a well must teach every agent a
/// rule that contradicts what every agent already knows, and the failure when
/// it is forgotten reads as a broken database rather than a wrong address.
///
/// A plan's loopback is nobody else's. A relay standing on it makes
/// `mongodb://localhost:27017` *true here* -- while the same address on the
/// user's machine is still his own, and in the plan next door is that plan's.
/// Isolation is what makes the ordinary address safe to hand out, rather than
/// the reason it cannot be.
///
/// # Isolated plans only, and not by accident
///
/// A plan with no namespace gets nothing from this: there is no loopback of its
/// own to bind, so the relay would take the user's real `127.0.0.1:27017` --
/// the precise port collision this product exists to prevent, committed by the
/// product. Such a plan keeps the container address, which works and always
/// has.
///
/// # Idempotent, because it runs at the top of every turn
///
/// A port already relayed is left alone. Re-spawning would be a bind conflict
/// against our own relay, and the second process would exit having achieved
/// nothing while looking like a failure.
///
/// Returns the container addresses that are now answering on the loopback,
/// which is what [`crate::services::address_for`] needs in order to promise
/// `localhost` only where it is true.
pub async fn open_wells(plan: &PlanId, services: &[(String, u16)]) -> Vec<String> {
    let (holder, mut standing) = {
        let registry = lock();
        let Some(namespace) = registry.get(plan) else {
            // No namespace: a shared-network plan, deliberately left with the
            // container address. See the note above.
            return Vec::new();
        };
        (
            namespace.holder,
            namespace
                .wells
                .iter()
                .map(|(port, well)| (*port, well.target.clone()))
                .collect::<Vec<_>>(),
        )
    };

    // A well aimed at an address no service has any more is a dead relay: under
    // the wslc runtime a service's address is a host tunnel whose port changes
    // whenever the tunnel is rebuilt, and the old relay accepts every
    // connection only to close it (`SSLRequest: 0x00`, WO-193). Stop it and
    // free the port, so the loop below aims a new relay at the live address.
    let stale = stale_wells(&standing, services);
    if !stale.is_empty() {
        let mut registry = lock();
        if let Some(namespace) = registry.get_mut(plan) {
            for port in &stale {
                if let Some(well) = namespace.wells.remove(port) {
                    kill(well.pid);
                }
            }
        }
        standing.retain(|(port, _)| !stale.contains(port));
    }

    for (target, port) in services {
        // Already relayed -- either this very container, in which case there is
        // nothing to do, or a *different* one holding the port. Both are the
        // same decision here: do not spawn a second relay onto a socket that is
        // taken. The second service keeps the container address, which is the
        // honest answer rather than a `localhost` pointing into the first
        // service's data.
        if standing.iter().any(|(taken, _)| taken == port) {
            continue;
        }
        let bind = format!("127.0.0.1:{port}");
        let mode = ["--relay", bind.as_str(), target.as_str()];
        let Some(pid) = spawn_relay(holder, &mode, std::process::Stdio::null()).await else {
            // The bind was refused, so this port is *not* answering on the
            // loopback and must not be recorded as if it were. The caller
            // falls back to the container address, which is what every plan
            // had before this existed -- a worse address, but a working one.
            continue;
        };
        let mut registry = lock();
        let Some(namespace) = registry.get_mut(plan) else {
            // The plan was closed while we were spawning. Nothing will ever
            // tear this down, so do it here rather than leak it.
            kill(pid);
            continue;
        };
        namespace.wells.insert(
            *port,
            Well {
                pid,
                target: target.clone(),
            },
        );
        standing.push((*port, target.clone()));
    }

    let mut open: Vec<String> = standing.into_iter().map(|(_, target)| target).collect();
    open.sort();
    open.dedup();
    open
}

/// The ports of the wells in `standing` whose target is no longer the address
/// of any service in `services`, and so need a new relay.
///
/// A port held by a target that *is* still live stays, even when another
/// service also wants that port: that is two real databases on one port, and
/// the second keeps its container address (see [`open_wells`]).
fn stale_wells(standing: &[(u16, String)], services: &[(String, u16)]) -> Vec<u16> {
    standing
        .iter()
        .filter(|(_, target)| !services.iter().any(|(live, _)| live == target))
        .map(|(port, _)| *port)
        .collect()
}

/// Which shared services are answering on this plan's own loopback, by the
/// container address each one reaches.
///
/// Asked by [`crate::services::address_for`] on every command a plan runs, so
/// it is a map lookup rather than anything that touches the network: the
/// question is "did the relay come up", and the registry is where that was
/// recorded.
///
/// Answers with **targets** rather than ports because a port is not unique --
/// see [`Well`]. Two services on `:6379` are two different databases, and only
/// one of them is on the loopback.
pub fn wells_of(plan: &PlanId) -> Vec<String> {
    let registry = lock();
    let Some(namespace) = registry.get(plan) else {
        return Vec::new();
    };
    let mut targets: Vec<String> = namespace
        .wells
        .values()
        .map(|well| well.target.clone())
        .collect();
    targets.sort();
    targets
}

/// Records a plan as having wells on its loopback, without a kernel.
///
/// Test-only, and deliberately in this module rather than reached for through a
/// public field: what [`crate::services::address_for`] and the system prompt
/// need to be told is exactly what [`open_wells`] records, and a test that
/// built its own idea of that state would pass while the real pair drifted.
/// The holder's pid is above the highest Linux allows, so `tear_down` reaches
/// nothing. A relay's could be real, so do not tear down one that has any.
///
/// Takes the **targets** the relays reach, in `host:port` form, for the reason
/// [`Well`] gives: a port alone cannot distinguish two services that share one.
#[cfg(test)]
pub(crate) fn pretend_wells_are_open(plan: &PlanId, targets: &[&str]) {
    let mut registry = lock();
    let namespace = registry.entry(plan.clone()).or_insert_with(|| Namespace {
        holder: 5_000_000,
        slirp: 5_000_000,
        api_socket: PathBuf::from("/run/nowhere.sock"),
        forwards: HashMap::new(),
        cdp_ports: HashMap::new(),
        wells: HashMap::new(),
        workdir: PathBuf::from("/"),
        scratch: None,
        host_ports: None,
        cargo_home: None,
        tmp: None,
    });
    for (index, target) in targets.iter().enumerate() {
        let port = target
            .rsplit(':')
            .next()
            .and_then(|p| p.parse().ok())
            .expect("a well target is `host:port`");
        namespace.wells.insert(
            port,
            Well {
                pid: 900_000 + index as u32,
                target: (*target).to_string(),
            },
        );
    }
}

/// Undoes [`pretend_wells_are_open`], so one test cannot leak into another
/// through this process-global registry.
#[cfg(test)]
pub(crate) fn forget_namespace(plan: &PlanId) {
    lock().remove(plan);
}

/// Reserves a fixed port for Chrome's CDP inside a plan's namespace, and
/// records it so the user's ports badge can exclude it.
///
/// Called instead of leaving the port at 0 (kernel-chosen) only when the plan
/// has a namespace: chromiumoxide reads the DevTools URL Chrome prints to its
/// own stderr and connects to whatever address it says, which is
/// `127.0.0.1:<port>` -- true inside the namespace and false for the host
/// client that actually issues CDP calls. A *known* port can be forwarded to
/// the same number on the host, so the URL Chrome printed is already correct
/// there and chromiumoxide's ordinary `connect()` path needs no rewriting.
///
/// Idempotent for a given plan: a session relaunching keeps its previous port
/// rather than drawing a new one and leaving the old forward stranded.
///
/// The *namespace* is the plan's owner's -- a subagent has none of its own and
/// works in its parent's, see [`super::owner_of`] -- but the port is recorded
/// against the plan whose **session** it is. Both halves matter: the forward
/// has to be added to the namespace the browser will actually run in, and two
/// browsers in one namespace must not be handed the same number.
pub async fn reserve_cdp_port(plan: &PlanId) -> Option<u16> {
    let owner = super::owner_of(plan);
    let holder = {
        let registry = lock();
        let namespace = registry.get(&owner)?;
        if let Some(port) = namespace.cdp_ports.get(plan) {
            return Some(*port);
        }
        namespace.holder
    };

    // Drawn from what is free on the host. Inside, the plan is as unlikely to
    // hold it as anything on the host was.
    let listener = open_random_port()?;
    let port = listener.local_addr().ok()?.port();
    let forward = start_forward(holder, port, listener).await?;
    record_forward(&owner, holder, port, forward, |namespace| {
        namespace.cdp_ports.insert(plan.clone(), port);
    })
    .then_some(port)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::namespaces;
    use super::*;

    /// The sweep refuses to touch the network this server is on.
    ///
    /// This is the one mistake in [`sweep`] that would be catastrophic rather
    /// than merely wrong: on the host network, "every pid in this namespace"
    /// is the user's whole session -- his editor, his browser, the server
    /// running this test. A stale pidfile naming a holder that has since died
    /// and been replaced by an ordinary process is exactly how that would be
    /// reached in the wild, so the guard is pinned with a live process rather
    /// than argued for in a comment.
    ///
    /// Written as a real spawn because the assertion has to be "it is still
    /// running": a `sweep` that silently did nothing and a `sweep` that killed
    /// the machine are indistinguishable from their return value, which is
    /// `()`.
    #[test]
    fn our_own_network_is_never_swept() {
        let mut victim = std::process::Command::new("sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("sleep should be spawnable");

        let ours = std::fs::read_link("/proc/self/ns/net")
            .expect("a Linux test machine has /proc/self/ns/net");

        // The whole host, named as though it were a plan's.
        sweep(&ours, std::process::id());

        // Still there. `try_wait` reports None while it lives.
        let alive = victim
            .try_wait()
            .expect("try_wait should succeed")
            .is_none();
        let _ = victim.kill();
        let _ = victim.wait();
        assert!(
            alive,
            "sweep killed a process on our own network -- the guard is gone"
        );
    }

    /// A namespace that cannot be read is not swept.
    ///
    /// `sweep` is best effort like everything else in teardown, and the failure
    /// it must not have is "matched nothing, so killed everything". A path that
    /// no `/proc/<pid>/ns/net` will ever equal stands in for a holder that died
    /// before its namespace could be named.
    #[test]
    fn a_namespace_nothing_is_in_kills_nothing() {
        let mut bystander = std::process::Command::new("sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("sleep should be spawnable");

        sweep(std::path::Path::new("net:[0]"), std::process::id());

        let alive = bystander
            .try_wait()
            .expect("try_wait should succeed")
            .is_none();
        let _ = bystander.kill();
        let _ = bystander.wait();
        assert!(alive, "sweep killed a process outside the named namespace");
    }

    /// The bug itself, against a real namespace: a daemonised stray is reaped.
    ///
    /// Everything about this leak is invisible to a fixture. The stray has to
    /// genuinely double-fork, so it genuinely reparents to pid 1 and leaves
    /// Kingdom's process tree; the namespace has to be a real one, so that
    /// "still in it" means what the kernel means by it. Reproduced by hand
    /// before this was written -- holder killed, stray still running, namespace
    /// still alive -- which is the state twenty stray session buses were found
    /// in.
    ///
    /// `#[ignore]` like the other live tests here: it needs `unshare`,
    /// `nsenter` and unprivileged user namespaces, which the suite does not
    /// assume. Run it with `cargo test -p factory-app -- --ignored`.
    #[test]
    #[ignore = "creates a real namespace; needs unshare, nsenter and user namespaces"]
    fn a_daemonised_stray_does_not_outlive_its_namespace() {
        let mut unshared = std::process::Command::new("unshare")
            .args(["--user", "--map-root-user", "--net", "--fork", "--"])
            .args(["sh", "-c", "ip link set lo up; exec sleep infinity"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("unshare should be spawnable");

        // The namespace belongs to the child `--fork` made, not to the pid we
        // just got back. Same wait the real `create` does.
        let parent = unshared.id();
        let mut holder = None;
        for _ in 0..50 {
            let children =
                std::fs::read_to_string(format!("/proc/{parent}/task/{parent}/children"));
            if let Ok(children) = children {
                if let Some(pid) = children
                    .split_whitespace()
                    .next()
                    .and_then(|p| p.parse::<u32>().ok())
                {
                    holder = Some(pid);
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let holder = holder.expect("unshare should have forked a holder");
        let theirs = std::fs::read_link(format!("/proc/{holder}/ns/net"))
            .expect("the holder should have a network namespace");
        assert_ne!(
            theirs,
            std::fs::read_link("/proc/self/ns/net").unwrap(),
            "the holder must not be on our own network, or the test proves nothing"
        );

        // The stray. Double-forked exactly as `dbus-launch` daemonises, so it
        // is reparented away and no longer any child of ours.
        let _ = std::process::Command::new("nsenter")
            .arg("--preserve-credentials")
            .arg(format!("--user=/proc/{holder}/ns/user"))
            .arg(format!("--net=/proc/{holder}/ns/net"))
            .args(["--", "sh", "-c", "( ( exec sleep 600 ) & ) &"])
            .status();
        std::thread::sleep(std::time::Duration::from_millis(500));

        let inside = |ns: &std::path::Path| -> Vec<u32> {
            let mut found = Vec::new();
            if let Ok(entries) = std::fs::read_dir("/proc") {
                for entry in entries.flatten() {
                    if let Some(pid) = entry
                        .file_name()
                        .to_str()
                        .and_then(|n| n.parse::<u32>().ok())
                    {
                        if std::fs::read_link(format!("/proc/{pid}/ns/net"))
                            .ok()
                            .as_deref()
                            == Some(ns)
                        {
                            found.push(pid);
                        }
                    }
                }
            }
            found
        };

        let strays: Vec<u32> = inside(&theirs)
            .into_iter()
            .filter(|pid| *pid != holder && *pid != parent)
            .collect();
        assert!(
            !strays.is_empty(),
            "the stray never started, so there is nothing to prove"
        );

        // What teardown now does, in the order it does it: sweep while the
        // holder still pins the namespace, then kill the holder.
        sweep(&theirs, holder);
        kill(holder);
        let _ = unshared.wait();
        std::thread::sleep(std::time::Duration::from_millis(500));

        assert!(
            inside(&theirs).is_empty(),
            "a process survived in the namespace, which is what keeps it alive"
        );
    }

    /// The `/proc/net/tcp` shape, pinned against a real capture.
    ///
    /// This is the exact text the kernel produced for a namespace holding one
    /// listener on 3000 plus an established connection, and it is a fixture
    /// rather than a live read because the suite must run on a machine with no
    /// namespace in it.
    #[test]
    fn only_listening_sockets_are_forwarded() {
        let table = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000:0BB8 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 53694 1 0000000000000000 100 0 0 10 0
   1: 0100007F:1F90 0100007F:C350 01 00000000:00000000 00:00000000 00000000  1000        0 53695 1 0000000000000000 100 0 0 10 0
";
        // 0x0BB8 is 3000. The second row is state 01 -- ESTABLISHED -- and a
        // forward to it would answer nothing.
        assert_eq!(parse_listeners(table), vec![(3000, 53694)]);
    }

    /// Takes a port that was just let go. Another test starting a process can
    /// hold the old socket for a moment more.
    pub(crate) fn bind_again(at: std::net::SocketAddr) -> std::net::TcpListener {
        for _ in 0..100 {
            if let Ok(listener) = std::net::TcpListener::bind(at) {
                return listener;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("{at} was not let go")
    }

    /// A server that had the port first is not the one just started, and the
    /// one that takes the port after it is, on either kind of address.
    #[test]
    fn only_a_port_opened_since_the_start_counts() {
        use std::net::TcpListener;

        let plan = PlanId::new("plan-watching-ports");
        for address in ["127.0.0.1:0", "[::1]:0"] {
            // A machine without IPv6 has nothing to check there.
            let Ok(old) = TcpListener::bind(address) else {
                continue;
            };
            let at = old.local_addr().unwrap();
            let watch = PortWatch::start(&plan);
            assert!(!watch.own_network());
            assert!(!watch.opened().contains(&at.port()), "{at} was there first");
            assert!(watch.still_held(at.port()));

            drop(old);
            let _new = bind_again(at);
            assert!(watch.opened().contains(&at.port()), "{at} is a new one");
            assert!(!watch.still_held(at.port()));
        }
    }

    /// A header alone yields nothing, rather than panicking on a missing field.
    #[test]
    fn an_empty_table_holds_no_ports() {
        let header = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
        assert!(parse_listeners(header).is_empty());
        assert!(parse_listeners("").is_empty());
    }

    /// Ragged input is skipped, not panicked on.
    ///
    /// This parser reads a kernel file that has changed format before, and a
    /// short line must not take the server down with an index-out-of-bounds.
    #[test]
    fn a_malformed_row_is_skipped() {
        let table = "header\n   0: garbage\n   1: \n";
        assert!(parse_listeners(table).is_empty());
    }

    /// Every drawn port is inside the forwarding range.
    ///
    /// The range matters twice: below it are ports projects choose for
    /// themselves, and a forward landing on one would collide with the very
    /// thing this feature exists to prevent.
    #[test]
    fn a_drawn_port_is_always_in_the_forwarding_range() {
        for _ in 0..500 {
            let port = random_port();
            assert!(
                (HOST_PORT_LOW..=HOST_PORT_HIGH).contains(&port),
                "{port} is outside {HOST_PORT_LOW}..={HOST_PORT_HIGH}"
            );
        }
    }

    /// The span is the count of ports, not the distance between the ends.
    ///
    /// An off-by-one here would make the top port unreachable, which is the
    /// kind of thing nobody notices and nobody can debug later.
    #[test]
    fn the_range_counts_both_of_its_ends() {
        assert_eq!(port_span(), 10_000);
    }

    /// A plan id becomes a filename without ever escaping its directory.
    ///
    /// The id reaches this from a URL, so a `../` in one must not put a socket
    /// somewhere else on the disk.
    #[test]
    fn a_plan_id_cannot_escape_the_socket_directory() {
        assert_eq!(sanitise("plan-1"), "plan-1");
        assert_eq!(sanitise("../../etc/passwd"), "------etc-passwd");
        assert_eq!(sanitise("a/b"), "a-b");

        let path = api_socket_path(&PlanId::new("../escape"));
        assert!(
            path.parent().is_some_and(|p| p.ends_with("kingdom-netns")),
            "{} left the runtime directory",
            path.display()
        );
    }

    /// The pidfile sits beside the socket rather than replacing it.
    #[test]
    fn the_pidfile_is_named_from_the_socket() {
        let socket = PathBuf::from("/run/user/1000/kingdom-netns/plan-7.sock");
        assert_eq!(
            pid_path(&socket),
            PathBuf::from("/run/user/1000/kingdom-netns/plan-7.pid")
        );
    }

    /// Chrome's CDP port is forwarded like any other listener -- the relay
    /// needs the forward to reach it -- but never shown on the user's badge.
    /// A badge entry that speaks CDP, not HTTP, would be one the user clicks
    /// and gets nothing useful from.
    ///
    /// Two of them here, not one: a subagent borrows its parent's namespace
    /// and drives a browser of its own in it, so the exclusion has to be over
    /// every recorded CDP port rather than a single slot. With a lone
    /// `Option<u16>` the subagent's port was the one that leaked onto the badge.
    #[test]
    fn no_cdp_port_reaches_the_badge() {
        let mut registry = HashMap::new();
        let plan = PlanId::new("plan-with-a-browser");
        let helper_plan = PlanId::new("plan-subagent");
        let mut forwards = HashMap::new();
        forwards.insert(
            3000,
            Forward {
                host_port: 40001,
                relay: None,
            },
        );
        forwards.insert(
            9222,
            Forward {
                host_port: 40002,
                relay: Some(9999),
            },
        );
        forwards.insert(
            9333,
            Forward {
                host_port: 40003,
                relay: Some(9998),
            },
        );
        let mut cdp_ports = HashMap::new();
        cdp_ports.insert(plan.clone(), 9222);
        cdp_ports.insert(helper_plan, 9333);
        registry.insert(
            plan.clone(),
            Namespace {
                holder: 1,
                slirp: 2,
                api_socket: PathBuf::from("/run/nowhere.sock"),
                forwards,
                cdp_ports,
                wells: HashMap::new(),
                workdir: PathBuf::from("/"),
                scratch: None,
                host_ports: None,
                cargo_home: None,
                tmp: None,
            },
        );
        *namespaces().lock().unwrap() = registry;

        assert_eq!(forwards_of(&plan), vec![(3000, 40001)]);
    }

    /// A browser's DevTools forward survives the seconds before Chrome
    /// listens on it, and is never re-added under a random host port.
    #[test]
    fn a_cdp_forward_is_left_alone_while_chrome_starts() {
        let mut known = HashMap::new();
        for guest in [3000, 9222, 4000] {
            known.insert(
                guest,
                Forward {
                    host_port: 40000 + guest,
                    relay: None,
                },
            );
        }
        // 9222 is Chrome mid-launch: forwarded, not yet listening. 9333 is a
        // second subagent's Chrome, listening but deliberately not in `known`'s
        // ordinary sense. 4000 stopped; 5000 just started.
        let listening = [3000, 5000, 9333];
        let (gone, new) = forward_changes(&listening, &known, &[9222, 9333]);
        assert_eq!(gone, vec![4000]);
        assert_eq!(new, vec![5000]);
    }

    /// A well relay listens inside the namespace, and must not be mistaken for
    /// the plan's own server.
    ///
    /// This is the trap in putting a database on the plan's loopback:
    /// `/proc/<holder>/net/tcp` cannot tell a relay from a dev server, so
    /// without this filter `reconcile` forwards 27017 to a host port and the
    /// ports badge invites the user to open his own database in a browser tab.
    #[test]
    fn a_wells_port_is_never_forwarded_as_a_server_of_the_plans_own() {
        let mut wells = HashMap::new();
        wells.insert(
            27017,
            Well {
                pid: 5555,
                target: "172.31.4.10:27017".to_string(),
            },
        );

        // What `/proc` would report inside a plan running a server with a well
        // open: its own :3000, and the relay carrying the database.
        assert_eq!(forwardable(vec![3000, 27017], &wells), vec![3000]);

        // And with no wells open, nothing is dropped -- the filter must not
        // cost a shared-network plan anything.
        assert_eq!(
            forwardable(vec![3000, 27017], &HashMap::new()),
            vec![3000, 27017]
        );
    }

    /// A well relay binds the plan's loopback and reaches out to the container,
    /// never the reverse.
    ///
    /// Worth pinning because both addresses are `host:port` strings of the same
    /// shape, so swapping them is a one-line mistake that compiles, starts a
    /// process, and silently relays nothing: the relay would listen on the
    /// container's address -- which it cannot bind -- or, worse, bind the
    /// container's port and forward the loopback to itself.
    #[test]
    fn a_well_relay_listens_on_the_loopback_and_reaches_the_container() {
        let argv = relay_argv(
            4242,
            "/usr/bin/kingdom",
            &["--relay", "127.0.0.1:27017", "172.31.4.10:27017"],
        );

        // Entered into the plan's namespace, or it would bind the user's own
        // loopback -- the collision this whole product exists to prevent.
        assert_eq!(argv.first().map(String::as_str), Some("nsenter"));
        assert!(argv.iter().any(|p| p == "--net=/proc/4242/ns/net"));
        assert!(argv.iter().any(|p| p == "--preserve-credentials"));

        // The order is the direction of travel: bind first, target second.
        let relay = argv.iter().position(|p| p == "--relay").expect("--relay");
        assert_eq!(argv[relay + 1], "127.0.0.1:27017", "binds the loopback");
        assert_eq!(argv[relay + 2], "172.31.4.10:27017", "reaches the well");
    }

    /// A stopped forward gives its host port up at once, without cutting off
    /// whoever is still being served through it.
    #[tokio::test]
    async fn a_stopped_relay_closes_its_port_and_finishes_what_is_open() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::{TcpListener, TcpStream};

        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap();
        let targets = vec![server.local_addr().unwrap().to_string()];
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let relaying = tokio::spawn(relay(listener, targets, async {
            let _ = stopped.await;
        }));

        let mut client = TcpStream::connect(host).await.unwrap();
        let (mut served, _) = server.accept().await.unwrap();
        stop.send(()).unwrap();
        let since = std::time::Instant::now();
        while TcpStream::connect(host).await.is_ok() {
            assert!(since.elapsed().as_secs() < 5, "still listening");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let mut heard = [0; 5];
        client.write_all(b"hello").await.unwrap();
        served.read_exact(&mut heard).await.unwrap();
        assert_eq!(&heard, b"hello");
        assert!(!relaying.is_finished(), "a connection is still open");
        drop((client, served));
        relaying.await.unwrap();
    }

    /// A server that listens on `tap0` and not on the loopback still answers.
    #[tokio::test]
    async fn a_relay_tries_the_next_address_when_one_refuses() {
        use tokio::io::AsyncReadExt as _;
        use tokio::net::{TcpListener, TcpStream};

        let server = TcpListener::bind("127.0.0.2:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap();
        let targets = ["127.0.0.3", "127.0.0.2"].map(|a| format!("{a}:{port}"));
        tokio::spawn(relay(listener, targets.to_vec(), std::future::pending()));

        let mut client = TcpStream::connect(host).await.unwrap();
        let accepted = tokio::time::timeout(std::time::Duration::from_secs(5), server.accept());
        drop(accepted.await.expect("never reached").unwrap());
        assert_eq!(client.read(&mut [0; 1]).await.unwrap(), 0);
    }

    /// A plan with no namespace gets no well relay at all.
    ///
    /// The refusal is the feature. Such a plan's `127.0.0.1` *is* the user's,
    /// so a relay there would take his real port 27017 -- Kingdom committing
    /// the exact collision it exists to surface.
    #[tokio::test]
    async fn a_shared_network_plan_is_given_no_loopback_well() {
        let plan = PlanId::new("plan-on-the-machines-network");
        namespaces().lock().unwrap().remove(&plan);

        let opened = open_wells(&plan, &[("172.31.4.10:27017".to_string(), 27017)]).await;

        assert!(
            opened.is_empty(),
            "binding the user's own loopback is the one outcome worth refusing"
        );
        assert!(wells_of(&plan).is_empty());
    }

    #[test]
    fn only_a_well_whose_target_is_gone_is_stale() {
        let standing = vec![
            (5432, "192.168.1.175:40773".to_string()),
            (6379, "172.31.4.11:6379".to_string()),
        ];
        // The tunnel to 5432 moved; redis is unchanged.
        let services = vec![
            ("192.168.1.175:45375".to_string(), 5432),
            ("172.31.4.11:6379".to_string(), 6379),
        ];
        assert_eq!(stale_wells(&standing, &services), vec![5432]);

        // A second, live service wanting a held port does not unseat the first.
        let services = vec![
            ("192.168.1.175:40773".to_string(), 5432),
            ("172.31.9.10:5432".to_string(), 5432),
        ];
        assert!(stale_wells(&standing[..1], &services).is_empty());
    }

    /// A well whose tunnel has moved is replaced, not kept pointing at the dead
    /// address.
    ///
    /// Under the wslc runtime a service's address is a host tunnel on a random
    /// port, and that port changes whenever the tunnel is rebuilt (a server
    /// restart, a service raised again). A relay left on `127.0.0.1:5432` aimed
    /// at the old port accepts every connection and closes it at once -- which
    /// Postgres clients report as `unexpected response from SSLRequest: 0x00`
    /// (WO-193). The stale relay must go, and the plan must stop being told its
    /// loopback reaches the old address.
    #[tokio::test]
    async fn a_well_whose_tunnel_moved_is_not_kept_on_the_dead_address() {
        let plan = PlanId::new("plan-whose-tunnel-moved");
        // Stands in for the old relay, so the test can see whether it was
        // stopped without signalling anything it does not own.
        let mut old_relay = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep should be spawnable");
        let mut wells = HashMap::new();
        wells.insert(
            5432,
            Well {
                pid: old_relay.id(),
                target: "192.168.1.175:40773".to_string(),
            },
        );
        namespaces().lock().unwrap().insert(
            plan.clone(),
            Namespace {
                // No such holder: the new relay cannot be spawned here, which
                // keeps the test free of a kernel namespace.
                holder: u32::MAX,
                slirp: u32::MAX,
                api_socket: PathBuf::from("/run/nowhere.sock"),
                forwards: HashMap::new(),
                cdp_ports: HashMap::new(),
                wells,
                workdir: PathBuf::from("/"),
                scratch: None,
                host_ports: None,
                cargo_home: None,
                tmp: None,
            },
        );

        let opened = open_wells(&plan, &[("192.168.1.175:45375".to_string(), 5432)]).await;

        let mut stopped = false;
        for _ in 0..20 {
            if matches!(old_relay.try_wait(), Ok(Some(_))) {
                stopped = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let _ = old_relay.kill();
        let _ = old_relay.wait();
        namespaces().lock().unwrap().remove(&plan);

        assert!(
            !opened.contains(&"192.168.1.175:40773".to_string()),
            "the dead tunnel is still reported as the plan's loopback: {opened:?}"
        );
        assert!(stopped, "the relay to the dead tunnel was left running");
    }

    /// Two plans never share a block, and a block in use on the host is skipped.
    #[test]
    fn each_plan_gets_a_free_block_of_its_own() {
        let plan = PlanId::new("plan-with-ports");
        let first = choose_block(&plan, |_| true).expect("every block is free");
        assert_eq!(choose_block(&plan, |_| true), Some(first), "it is stable");

        let mut seen = std::collections::HashSet::new();
        while let Some(block) = choose_block(&plan, |b| !seen.contains(&b)) {
            assert!(block >= HOST_BLOCKS_LOW && block + (HOST_BLOCK - 1) <= HOST_BLOCKS_HIGH);
            assert_eq!((block - HOST_BLOCKS_LOW) % HOST_BLOCK, 0, "blocks overlap");
            seen.insert(block);
        }
        assert_eq!(seen.len(), 625, "every block is tried before giving up");

        assert_ne!(choose_host_ports(&plan, &[first]), Some(first), "held");
        // Another program may have any one block, so use the first plan whose
        // block has the port free, and keep it.
        let (plan, ours, _busy) = (0..1000)
            .find_map(|n| {
                let plan = PlanId::new(format!("plan-with-ports-{n}"));
                let first = choose_block(&plan, |_| true)?;
                let busy = std::net::TcpListener::bind(("127.0.0.1", first + 7)).ok()?;
                Some((plan, first, busy))
            })
            .expect("some port is free");
        assert_ne!(choose_host_ports(&plan, &[]), Some(ours), "busy");
    }

    /// A port in the plan's block keeps its number unless it is taken; any
    /// other port never does, or a plan's `:3000` would take the user's.
    #[test]
    fn only_a_port_in_the_block_keeps_its_number() {
        let port = |l: &std::net::TcpListener| l.local_addr().unwrap().port();
        let open = |guest, block| open_host_port(guest, block).expect("some port is free");
        // Kept open throughout. Once let go, a port can be taken by another
        // program, or still be held by a child another test is starting.
        let (first, _held) = (HOST_BLOCKS_LOW..=HOST_BLOCKS_HIGH)
            .step_by(HOST_BLOCK.into())
            .find_map(|first| {
                let ends = [first, first + HOST_BLOCK - 1];
                let held = ends.map(|guest| open(guest, Some(first)));
                (held.each_ref().map(port) == ends).then_some((first, held))
            })
            .expect("a port in a free block keeps its number");

        let elsewhere = HOST_PORT_LOW..=HOST_PORT_HIGH;
        for (guest, block, why) in [
            (first + HOST_BLOCK, Some(first), "past the block"),
            (3000, Some(first), "below the block"),
            (first + 1, None, "no block"),
            (first, Some(first), "taken"),
        ] {
            assert!(elsewhere.contains(&port(&open(guest, block))), "{why}");
        }
    }

    /// WO-586: the two tests above failed when something else on the machine had
    /// the port they were about to open. Here that is other copies of the test.
    #[test]
    fn the_block_tests_pass_whatever_else_runs() {
        let tests: [(&str, fn()); 2] = [
            (
                "keeps its number",
                only_a_port_in_the_block_keeps_its_number,
            ),
            ("free block", each_plan_gets_a_free_block_of_its_own),
        ];
        let failed = tests.map(|(name, test)| {
            let copies: Vec<_> = (0..16).map(|_| std::thread::spawn(test)).collect();
            let failed = copies.into_iter().filter_map(|c| c.join().err()).count();
            (name, failed)
        });
        assert!(failed.iter().all(|(_, n)| *n == 0), "of 16: {failed:?}");
    }

    /// A plan clearing up with `pkill` stops its own server and nobody else's.
    ///
    /// An agent that had rehearsed a copy of this server ran `pkill -INT -f
    /// "cargo leptos serve"`, and the user's own server matched it too. Both
    /// processes here carry a name made up for this run, so the pattern cannot
    /// match anything else on the machine.
    #[tokio::test]
    #[ignore = "creates a real namespace; needs slirp4netns, pkill and user namespaces"]
    async fn a_plans_pkill_does_not_reach_a_process_outside_it() {
        use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
        use std::process::{Child, Command, Stdio};

        let name = format!("stand-in-server-{}", uuid::Uuid::new_v4());
        // Waits on its stdin, so it goes by itself if this test panics.
        let serve = |enter: &[String]| -> Child {
            let mut argv = enter.to_vec();
            argv.extend(["sh", "-c", "echo ready; read _"].map(String::from));
            argv.push(name.clone());
            let mut command = Command::new(&argv[0]);
            command
                .args(&argv[1..])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped());
            // A test run started in the background inherits an ignored SIGINT,
            // which would let the process outside survive for the wrong reason.
            unsafe {
                command.pre_exec(|| {
                    libc::signal(libc::SIGINT, libc::SIG_DFL);
                    Ok(())
                });
            }
            let mut child = command.spawn().expect("the stand-in must start");
            let mut said = String::new();
            std::io::BufRead::read_line(
                &mut std::io::BufReader::new(child.stdout.take().unwrap()),
                &mut said,
            )
            .unwrap();
            assert_eq!(said.trim(), "ready");
            child
        };
        let ended = |child: &mut Child| {
            for _ in 0..20 {
                if let Some(status) = child.try_wait().unwrap() {
                    return Some(status);
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            None
        };

        let plan = PlanId::new("plan-pkill-live");
        let dir = tempfile::tempdir().unwrap();
        let request = Request {
            workspace: dir.path().canonicalize().unwrap(),
            ..Request::network_only()
        };
        super::super::ensure(&plan, &request)
            .await
            .expect("a network namespace must come up");
        let enter = super::super::enter_prefix(&plan);
        let mut outside = serve(&[]);
        let mut inside = serve(&enter);

        let pkill = Command::new(&enter[0])
            .args(&enter[1..])
            .args(["pkill", "-INT", "-f", &name])
            .status();
        let inside_ended = ended(&mut inside);
        let outside_ended = ended(&mut outside);

        super::super::shutdown(&plan);
        for child in [&mut inside, &mut outside] {
            let _ = child.kill();
            let _ = child.wait();
        }

        assert!(pkill.unwrap().success(), "pkill matched nothing at all");
        assert!(inside_ended.is_some(), "the plan's own server kept running");
        assert!(
            outside_ended.is_none(),
            "a pkill inside the plan stopped a process outside it, with signal {:?}",
            outside_ended.and_then(|status| status.signal())
        );
    }

    /// What a plan's commands can rely on now that they are in a process table
    /// of their own, and what ending the plan does to it.
    #[tokio::test]
    #[ignore = "creates a real namespace; needs slirp4netns, pkill and user namespaces"]
    async fn a_plans_process_table_outlives_its_commands_and_not_the_plan() {
        use std::process::Command;

        let root = std::env::temp_dir().join(format!("factory-pid-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("inner")).unwrap();
        let root = root.canonicalize().unwrap();
        let plan = PlanId::new("plan-process-table-live");
        let request = Request {
            workspace: root.clone(),
            ..Request::network_only()
        };
        super::super::ensure(&plan, &request)
            .await
            .expect("a namespace must come up");
        let holder = lock().get(&plan).unwrap().holder;
        let run = |enter: Vec<String>, script: &str| {
            let out = Command::new(&enter[0])
                .args(&enter[1..])
                .args(["bash", "-c", script])
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (said, out.status.code())
        };
        let here = || super::super::enter_prefix(&plan);
        let inner = super::super::enter_prefix_in(&plan, &root.join("inner"));

        let at_root = run(here(), "pwd; exit 7");
        let at_inner = run(inner, "pwd");
        // Everything a plan could send its own pid 1, then two orphans for it.
        run(
            here(),
            "for s in KILL TERM INT HUP QUIT; do kill -$s 1; done; pkill -KILL -x sleep; \
             (setsid sleep 0.05 &); (setsid sleep 0.05 &); sleep 0.4",
        );
        let zombies = run(here(), "ps -eo stat= | grep -c Z");
        // One that daemonised, by its number out here.
        let table = process_table(holder).unwrap();
        run(here(), "setsid sleep 600 >/dev/null 2>&1 &");
        let inside = || {
            std::fs::read_dir("/proc")
                .unwrap()
                .flatten()
                .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
                .filter(|pid| process_table(pid).as_deref() == Some(table.as_str()))
                .count()
        };
        let before = inside();
        super::super::shutdown(&plan);
        let after = inside();
        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(at_root, (root.display().to_string(), Some(7)));
        assert_eq!(at_inner.0, root.join("inner").display().to_string());
        assert_eq!(zombies.0, "0", "the holder must collect orphans");
        assert!(
            before >= 3,
            "the holder, its sleep and the daemon: {before}"
        );
        assert_eq!(after, 0, "ending the plan left something running");
    }

    /// A number recorded in another process table names a different process
    /// here, so it must never be signalled.
    #[test]
    fn only_pids_from_this_process_table_are_reclaimed() {
        let ours = Some("pid:[2]");
        assert_eq!(
            recorded_pids("41\n42\npid:[2]\n", ours),
            (Some(41), Some(42))
        );
        assert_eq!(recorded_pids("41\n42\npid:[1]\n", ours), (None, None));
        assert_eq!(recorded_pids("41\n42\npid:[1]\n", None), (None, None));
        // Written before plans had a table of their own.
        assert_eq!(recorded_pids("41\n42\n", ours), (Some(41), Some(42)));
    }
}
