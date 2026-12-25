//! Leases on what items share: ports, check seats, the merge queue.
//!
//! The book itself is `factory_core::lease`, pure and tested there. This keeps
//! the one the server uses, wakes waiters when it changes, and adds what only
//! a server can know: whether a port is already taken by something outside
//! the factory.
//!
//! What is leased, and why:
//! - `tcp:<port>` for each port a line declares (`Pipeline::ports`), when the
//!   item works on this machine's own network. Held from the first stage that
//!   needs it until the item stops or settles, because a server an agent
//!   started keeps the port between stages.
//! - `tcp:<port>` for each port a Windows project's dev server listens on or
//!   was started for. Those have no network of their own to hide in.
//! - `seat:checks`, a few at a time, so six items' test suites do not all
//!   compile at once on one machine.
//! - `merge queue: <project>`, one ship at a time per project, so the tip a
//!   re-check ran on is still the tip when the base moves.

use factory_core::{Grant, LeaseBook, LeaseMode, Leased, Timestamp, WorkItem, WorkItemId};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// How long an item waits for a port before it stops and asks the user.
const DEFAULT_PATIENCE: Duration = Duration::from_secs(10 * 60);

static PATIENCE_MS: AtomicU64 = AtomicU64::new(DEFAULT_PATIENCE.as_millis() as u64);

/// Who holds a port no item holds.
pub const OUTSIDE: &str = "a process outside the factory";

struct Leases {
    book: Mutex<LeaseBook>,
    changed: Notify,
}

fn leases() -> &'static Leases {
    static LEASES: OnceLock<Leases> = OnceLock::new();
    LEASES.get_or_init(|| Leases {
        book: Mutex::new(LeaseBook::default()),
        changed: Notify::new(),
    })
}

fn book() -> MutexGuard<'static, LeaseBook> {
    leases().book.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn patience() -> Duration {
    Duration::from_millis(PATIENCE_MS.load(Ordering::Relaxed))
}

/// For tests: how long a port is waited for.
#[cfg(test)]
pub(crate) fn set_patience(patience: Duration) {
    PATIENCE_MS.store(patience.as_millis() as u64, Ordering::Relaxed);
}

pub fn port(port: u16) -> String {
    format!("tcp:{port}")
}

pub const CHECK_SEATS: &str = "seat:checks";

pub fn merge_queue(project: &str) -> String {
    format!("merge queue: {project}")
}

/// Seats for running checks: a quarter of the cores, and never fewer than two.
pub fn check_seats() -> LeaseMode {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    LeaseMode::Counted((cpus / 4).max(2))
}

/// Holds a lease until dropped.
#[must_use = "a lease is let go as soon as this is dropped"]
pub struct LeaseGuard {
    resource: String,
    holder: String,
    keep: bool,
}

impl LeaseGuard {
    /// Keeps holding after this guard is gone; let go with [`release_all`].
    pub fn keep(mut self) {
        self.keep = true;
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        if !self.keep {
            release(&self.resource, &self.holder);
        }
    }
}

fn release(resource: &str, holder: &str) {
    book().release(resource, holder, Timestamp::now());
    leases().changed.notify_waiters();
}

/// Lets go of everything `holder` holds or waits for.
pub fn release_all(holder: &str) {
    let changed = {
        let mut b = book();
        let had = b.rows().iter().any(|r| {
            r.holders.iter().any(|h| h.holder == holder)
                || r.waiting.iter().any(|h| h.holder == holder)
        });
        b.release_all(holder, Timestamp::now());
        had
    };
    if changed {
        leases().changed.notify_waiters();
    }
}

pub fn rows() -> Vec<Leased> {
    book().rows()
}

/// Waits for `resource`, telling `on_wait` what it is waiting behind each
/// time that changes. `patience` of `None` waits as long as it takes;
/// `wanted` going false gives up at once, as when the item is stopped while
/// it waits.
///
/// A port is also tried on the machine before it is granted: something the
/// factory did not start may already be listening there.
pub async fn acquire(
    resource: &str,
    mode: LeaseMode,
    holder: &str,
    patience: Option<Duration>,
    wanted: impl Fn() -> bool,
    mut on_wait: impl FnMut(Option<String>),
) -> Result<LeaseGuard, String> {
    let deadline = patience.map(|p| Instant::now() + p);
    let mut said: Option<String> = None;
    let mut say = |now: Option<String>, on_wait: &mut dyn FnMut(Option<String>)| {
        if now != said {
            said = now.clone();
            on_wait(now);
        }
    };
    loop {
        // Registered before the book is read, so a release between the read
        // and the wait still wakes this.
        let changed = leases().changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();

        if !wanted() {
            book().withdraw(resource, holder);
            return Err(format!("Stopped waiting for {resource}."));
        }

        let held_already = book().holds(resource, holder);
        let grant = book().request(resource, mode, holder, Timestamp::now());
        let waiting_on = match grant {
            Grant::Granted => {
                let busy = !held_already && port_of(resource).is_some_and(|p| taken_for(holder, p));
                if !busy {
                    say(None, &mut on_wait);
                    return Ok(LeaseGuard {
                        resource: resource.to_string(),
                        holder: holder.to_string(),
                        keep: false,
                    });
                }
                // Something outside the factory has the port. Give the lease
                // back, so an item that does not need the port is not held
                // behind this one, and look again shortly.
                release(resource, holder);
                format!("{resource}, held by {OUTSIDE}")
            }
            Grant::Queued { behind, position } => {
                if position > 1 {
                    format!("{resource}, behind {behind} and {} more", position - 1)
                } else {
                    format!("{resource}, behind {behind}")
                }
            }
        };
        say(Some(waiting_on.clone()), &mut on_wait);

        let wait = Duration::from_millis(500);
        let wait = match deadline {
            Some(d) => {
                let left = d.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    book().withdraw(resource, holder);
                    say(None, &mut on_wait);
                    return Err(format!(
                        "Waited {} for {waiting_on}, and it is still taken.",
                        describe(patience.unwrap_or_default())
                    ));
                }
                wait.min(left)
            }
            None => wait,
        };
        let _ = tokio::time::timeout(wait, changed).await;
    }
}

fn describe(d: Duration) -> String {
    let secs = d.as_secs();
    if secs >= 60 {
        format!("{} minutes", secs / 60)
    } else {
        format!("{secs} seconds")
    }
}

fn port_of(resource: &str) -> Option<u16> {
    resource.strip_prefix("tcp:")?.parse().ok()
}

/// Whether something is already listening on `port`, on either loopback or
/// every interface.
fn port_taken(port: u16) -> bool {
    ["127.0.0.1", "0.0.0.0"]
        .iter()
        .any(|host| std::net::TcpListener::bind((*host, port)).is_err())
}

/// [`port_taken`], and on Windows too for a Windows project's item.
fn taken_for(holder: &str, port: u16) -> bool {
    port_taken(port)
        || (super::engine::item(&WorkItemId::new(holder)).is_some_and(|i| i.project.is_windows())
            && crate::windows::port_taken(port).unwrap_or(true))
}

/// Who a Windows project's run leases its servers' ports as: its item, or the
/// plan the user opened. A subagent's are its parent's, which outlives it.
fn holder_of(k: &factory_core::Kingdom, plan: &factory_core::PlanId) -> String {
    k.managing_item(plan)
        .map_or_else(|| k.root_of(plan).to_string(), |item| holder(&item))
}

/// A port taken for a server that is being started. Let go when dropped,
/// unless [`Self::serve`] says the server is there.
#[must_use = "the port is let go as soon as this is dropped"]
#[derive(Debug)]
pub struct PortClaim {
    port: u16,
    holder: String,
    /// Already this holder's, so not this claim's to let go.
    held: bool,
}

impl PortClaim {
    /// Hands the port to the server running in `job`, and to
    /// [`watch_windows_servers`], which lets it go when that job has ended.
    pub fn serve(mut self, job: String) {
        self.held = true;
        let holder = self.holder.clone();
        claims().push((job, (holder, self.port)));
    }
}

impl Drop for PortClaim {
    fn drop(&mut self) {
        if !self.held {
            release(&port(self.port), &self.holder);
        }
    }
}

type Claims = Vec<(String, (String, u16))>;

/// Ports claimed for servers that may not be listening yet, by job.
fn claims() -> MutexGuard<'static, Claims> {
    static CLAIMS: Mutex<Claims> = Mutex::new(vec![]);
    CLAIMS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Takes `wanted` for a server a Windows project's run is about to start, or
/// says who has it. It does not wait: the model can pick another port.
pub async fn claim_port(plan: &factory_core::PlanId, wanted: u16) -> Result<PortClaim, String> {
    let holder = holder_of(&*crate::api::lock().map_err(|e| e.to_string())?, plan);
    let taken = tokio::task::spawn_blocking(move || {
        crate::windows::port_taken(wanted).map(|there| there || port_taken(wanted))
    });
    claim(
        wanted,
        &holder,
        taken
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?,
    )
}

fn claim(wanted: u16, holder: &str, taken: bool) -> Result<PortClaim, String> {
    let resource = port(wanted);
    let claimed = |held| PortClaim {
        port: wanted,
        holder: holder.to_string(),
        held,
    };
    if book().holds(&resource, holder) {
        return Ok(claimed(true));
    }
    let refused = |who: &str| {
        Err(format!(
            "Port {wanted} is held by {who}, so the server was not started. Use another port, \
             or say so if the project needs this one."
        ))
    };
    // Bound first: in the `if let` itself the book would stay locked below.
    let grant = book().request(&resource, LeaseMode::Exclusive, holder, Timestamp::now());
    if let Grant::Queued { behind, .. } = grant {
        book().withdraw(&resource, holder);
        return refused(&behind);
    }
    if taken {
        release(&resource, holder);
        return refused(OUTSIDE);
    }
    Ok(claimed(false))
}

/// How often the ports of Windows dev servers are read.
const SERVER_POLL: Duration = Duration::from_secs(3);

/// Keeps the book true to what Windows dev servers really listen on: a port
/// nobody declared is added, and one whose server has gone is let go. Reading
/// them is also how the book is right again after a restart.
pub async fn watch_windows_servers() {
    let mut seen = BTreeSet::new();
    loop {
        tokio::time::sleep(SERVER_POLL).await;
        let runs: Vec<(factory_core::PlanId, String)> = {
            let Ok(k) = crate::api::lock() else { continue };
            k.plans
                .iter()
                .filter(|p| p.city.is_windows() && p.is_live())
                .map(|p| (p.id.clone(), holder_of(&k, &p.id)))
                .collect()
        };
        // Taken before the windows are listed, so one opened since is not
        // mistaken for one that has gone.
        let claimed = claims().clone();
        if runs.is_empty() && seen.is_empty() && claimed.is_empty() {
            continue;
        }
        let read = tokio::task::spawn_blocking(move || {
            let (jobs, holders): (Vec<_>, Vec<_>) = runs
                .into_iter()
                .flat_map(|(plan, holder)| {
                    let jobs = crate::tools::tmux::windows_jobs(&plan);
                    jobs.into_iter().map(move |job| (job, holder.clone()))
                })
                .unzip();
            if jobs.is_empty() {
                return Ok((jobs, BTreeSet::new()));
            }
            let ports = crate::windows::listening(jobs.clone())?;
            let pairs = holders.into_iter().zip(ports);
            let open = pairs
                .flat_map(|(holder, ports)| ports.into_iter().map(move |p| (holder.clone(), p)))
                .collect();
            Ok::<_, std::io::Error>((jobs, open))
        });
        // A helper that could not say has not said the servers are gone.
        if let Ok(Ok((jobs, mut open))) = read.await {
            settle_claims(claimed, &jobs, &mut seen, &mut open);
            record(&mut seen, open);
        }
    }
}

/// One pass of [`watch_windows_servers`] over `holder`'s claims alone.
#[cfg(test)]
pub fn settle_ended(holder: &str, jobs: &[String]) {
    // Copied out first: settling takes the claims' lock again.
    let mut mine = claims().clone();
    mine.retain(|(_, (who, _))| who == holder);
    let (mut seen, mut open) = (Servers::new(), Servers::new());
    settle_claims(mine, jobs, &mut seen, &mut open);
    record(&mut seen, open);
}

/// Counts a claimed port as open while its server's job runs, listening yet or
/// not. One whose job has ended counts as seen, so that [`record`] frees it.
fn settle_claims(claimed: Claims, jobs: &[String], seen: &mut Servers, open: &mut Servers) {
    for (job, server) in claimed {
        if jobs.contains(&job) {
            open.insert(server);
        } else {
            claims().retain(|(claimed, _)| *claimed != job);
            seen.insert(server);
        }
    }
}

type Servers = BTreeSet<(String, u16)>;

fn record(seen: &mut Servers, open: Servers) {
    for (holder, p) in open.difference(seen) {
        let resource = port(*p);
        let grant = book().request(&resource, LeaseMode::Exclusive, holder, Timestamp::now());
        if grant != Grant::Granted {
            // Already listening, so there is nothing to wait for.
            book().withdraw(&resource, holder);
        }
    }
    for (holder, p) in seen.difference(&open) {
        // A port its line declares stays its own between servers.
        let item = super::engine::item(&WorkItemId::new(holder.as_str()));
        if item.is_some_and(|i| ports_for(&i).contains(p)) {
            continue;
        }
        release(&port(*p), holder);
    }
    *seen = open;
}

/// The holder name an item leases under.
pub fn holder(id: &WorkItemId) -> String {
    id.to_string()
}

/// The ports `item` must lease before it runs anything: its line's, when it
/// works on this machine's own network. An item with a network of its own
/// has every port to itself.
pub fn ports_for(item: &WorkItem) -> Vec<u16> {
    if item.effective_isolation().is_isolated() {
        return Vec::new();
    }
    item.line.ports.clone()
}

/// Whether `id` is still being worked on, and so still wants what it waits for.
fn still_running(id: &WorkItemId) -> bool {
    super::engine::item(id).is_some_and(|i| i.state == factory_core::ItemState::Running)
}

/// Takes every port `item` needs, and keeps them until the item stops,
/// waits on a person or settles. `Err` is why one could not be had in time.
pub async fn hold_ports(item: &WorkItem) -> Result<(), String> {
    let holder = holder(&item.id);
    for p in ports_for(item) {
        let id = item.id.clone();
        let guard = acquire(
            &port(p),
            LeaseMode::Exclusive,
            &holder,
            Some(patience()),
            || still_running(&item.id),
            move |w| super::engine::note_waiting(&id, w),
        )
        .await?;
        guard.keep();
    }
    Ok(())
}

/// A seat to run checks in. Never times out: every seat is let go when its
/// checks end, and checks have their own time limit. `None` when the item
/// stopped while it waited.
pub async fn check_seat(id: &WorkItemId) -> Option<LeaseGuard> {
    let who = id.clone();
    acquire(
        CHECK_SEATS,
        check_seats(),
        &holder(id),
        None,
        || still_running(id),
        move |w| super::engine::note_waiting(&who, w),
    )
    .await
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_port_taken_outside_the_factory_is_waited_for() {
        // Every interface, since `port_taken` checks 0.0.0.0 too: a port
        // free only on loopback may be in use elsewhere once we let go.
        let listener = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let p = listener.local_addr().unwrap().port();
        let mut seen = Vec::new();
        let refused = acquire(
            &port(p),
            LeaseMode::Exclusive,
            "WO-test-outside",
            Some(Duration::from_millis(300)),
            || true,
            |w| seen.push(w),
        )
        .await;
        let Err(why) = refused else {
            panic!("the port was taken")
        };
        assert!(why.contains(OUTSIDE));
        assert!(seen.iter().flatten().any(|w| w.contains(OUTSIDE)));
        assert!(!rows().iter().any(|r| r.resource == port(p)));

        drop(listener);
        // Inside a plan with a network of its own, the factory mirrors every
        // port a process listens on to the host side and keeps holding it, so
        // the port is genuinely still taken after the drop. There is nothing to
        // grant then; the refusal above is the part of the test that matters.
        if port_taken(p) {
            return;
        }
        let after = acquire(
            &port(p),
            LeaseMode::Exclusive,
            "WO-test-outside",
            Some(Duration::from_secs(2)),
            || true,
            |_| {},
        )
        .await;
        // Once let go it is granted -- unless a test running alongside was
        // handed the same ephemeral port meanwhile, which is still "taken".
        match after {
            Ok(held) => drop(held),
            Err(why) => assert!(why.contains(OUTSIDE) && port_taken(p), "{why}"),
        }
    }

    #[test]
    fn a_dev_servers_port_is_held_until_its_server_goes() {
        let holds = |who: &str, p| book().holds(&port(p), who);
        let first = claim(61_001, "WO-dev-a", false).unwrap();
        drop(claim(61_001, "WO-dev-a", true).expect("it is its own"));
        assert!(
            holds("WO-dev-a", 61_001),
            "a second server lets go of nothing"
        );
        let why = claim(61_001, "WO-dev-b", false).unwrap_err();
        assert!(why.contains("held by WO-dev-a"), "{why}");
        assert!(claim(61_002, "WO-dev-b", true)
            .unwrap_err()
            .contains(OUTSIDE));
        assert!(!holds("WO-dev-b", 61_002));

        // One declared, one not: both are seen, then their server stops.
        first.serve("job-a".into());
        claims().retain(|(job, _)| job != "job-a");
        let mut seen = Servers::new();
        let open = [
            ("WO-dev-a".to_string(), 61_001),
            ("WO-dev-a".into(), 61_003),
        ];
        record(&mut seen, open.into());
        assert!(holds("WO-dev-a", 61_003));
        record(&mut seen, Servers::new());
        assert!(!holds("WO-dev-a", 61_001) && !holds("WO-dev-a", 61_003));
        drop(claim(61_001, "WO-dev-b", false).unwrap());
        assert!(!holds("WO-dev-b", 61_001), "its server never started");
    }

    #[test]
    fn a_claimed_port_is_let_go_when_its_server_ends_before_it_listens() {
        let holds = || book().holds(&port(61_005), "WO-dev-c");
        let mine = || -> Claims {
            let all = claims().clone();
            all.into_iter().filter(|(job, _)| job == "job-c").collect()
        };
        claim(61_005, "WO-dev-c", false)
            .unwrap()
            .serve("job-c".into());
        let mut seen = Servers::new();
        let mut pass = |jobs: &[String]| {
            let mut open = Servers::new();
            settle_claims(mine(), jobs, &mut seen, &mut open);
            record(&mut seen, open);
        };
        pass(&["job-c".into()]);
        assert!(holds(), "still starting up");
        pass(&[]);
        assert!(!holds());
        assert!(mine().is_empty());
    }

    #[test]
    fn a_subagents_port_is_its_parents() {
        use factory_core::{Isolation, ModelChoice, Plan, PlanId, Workspace};
        let mut k = factory_core::Kingdom::unopened();
        let mut run = Plan::opened(
            PlanId::new("run"),
            factory_core::CityId::new("c1"),
            "x",
            &ModelChoice::new("mock", None),
            Workspace::in_place("wt"),
            Isolation::Shared,
        );
        let child = Plan::spawned(PlanId::new("child"), &run, "call", "look");
        let grandchild = Plan::spawned(PlanId::new("grandchild"), &child, "call", "look");
        k.plans = vec![run.clone(), child.clone(), grandchild];
        assert_eq!(holder_of(&k, &PlanId::new("grandchild")), "run");
        let shared = k.sharing_checkout(&run.id);
        assert_eq!(shared.len(), 3, "{shared:?}");
        assert_eq!(k.sharing_checkout(&PlanId::new("grandchild")).len(), 1);

        run.managed_by = Some(WorkItemId::new("WO-9"));
        k.plans[0] = run;
        assert_eq!(holder_of(&k, &child.id), "WO-9");
    }

    #[tokio::test]
    async fn a_waiter_is_woken_when_the_holder_lets_go() {
        let resource = "tcp-free:test-wake";
        let first = acquire(resource, LeaseMode::Exclusive, "A", None, || true, |_| {})
            .await
            .unwrap();
        let waiter = tokio::spawn(async move {
            let mut seen = Vec::new();
            let g = acquire(
                resource,
                LeaseMode::Exclusive,
                "B",
                None,
                || true,
                |w| seen.push(w),
            )
            .await
            .unwrap();
            drop(g);
            seen
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(first);
        let seen = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("woken")
            .unwrap();
        assert_eq!(
            seen.first().cloned().flatten().as_deref(),
            Some("tcp-free:test-wake, behind A")
        );
        assert_eq!(seen.last().cloned().flatten(), None);
    }
}
