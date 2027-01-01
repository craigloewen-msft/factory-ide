# Architecture

The crate-by-crate map of Kingdom. [`AGENTS.md`](../AGENTS.md) carries the
one-line version and the invariants; this is the reference behind it.

## The crates

Rust end to end. Axum server, Leptos (WASM) browser UI, one shared domain crate.

```
crates/
  factory-core/     Domain model. No I/O, no framework deps. Compiles to
                    BOTH native and wasm32 — keep it that way.
    ids.rs          Newtyped IDs (CityId, PlanId)
    model/          The domain model, one file per part, re-exported whole:
      site.rs       Kingdom (the opened folder), City, Folder/SourceFile/Language
      workspace.rs  Workspace, Isolation, ports and shared services
      plan.rs       Plan, Proposal, review notes, subagents
      transcript.rs Entry, ToolCall, ToolOutcome, Message, Note, Timestamp
      status.rs     PlanStatus, Attention, Outcome, Disposition
      catalogue.rs  ModelChoice, ModelEffort, ModelCatalogue
    permissions.rs  Permissions = what a plan may do to the world
    proposal.rs     Splitting a proposal into the blocks the user annotates,
                    and diffing a revision against its predecessor. Shared
                    deliberately: the browser splits to offer a target and the
                    server splits to quote it back, and two answers to "where
                    does a block begin" is how those come to disagree
    pull_request.rs A pull request as listed, the reference a review's
                    workspace carries, the agent's findings and their
                    recommendation, and the review's opening message. Pure
    review.rs       What a plan changed, and how one file differs, as pure
                    data, already paired for a side-by-side view. FileText and
                    FileStamp live here too: one file whole and byte-exact for
                    editing, and the cheap "is this still what I opened?"
    naming.rs       slugify — a plan's title turned into its branch name
    palette.rs      WHICH AGENT did this: one hue per plan, light for lines
                    added and dark for removed. The third colour axis, and it
                    needs its own: PlanStatus::color says what an agent is
                    DOING and Language::tint says what the code IS.
                    `assign_banners` is hash-with-de-collision — stable across
                    restarts, but two live plans are NEVER the same colour
    services.rs     The services/mounts manifest, its validation, the scopes,
                    and rendering a block back out. Pure and wasm-safe
    model_server.rs The user's own model servers, as models.toml lists them.
                    Pure
    work.rs         The factory's unit of work: WorkItem ("WO-n"), its
                    state, trail, report, checks, verdicts and cost. Pure
    pipeline.rs     A line: its stages, checks, gates and risk
                    rules, and the built-in lines. Pure
    flow.rs         The item state machine: advance(item, event) is the ONLY
                    way an item changes. Pure, table-tested
    stop.rs         Why an item stopped (StopKind), the remedies each stop
                    offers, loop detection and the time budget. Pure
    actions.rs      What the user can do to an item wherever it stands: the
                    one list the action bar draws. Pure
    guards.rs       Reading a unified diff for weakened tests and new
                    dependencies. Pure
    lease.rs        Who holds a port, a seat or a merge queue, and who
                    queues behind them (LeaseBook). Pure
    plant.rs        What the plant screen shows: machine, slots, leases,
                    project defaults, line isolation and active runs. Pure
    gate.rs         What a QC gate shows the user when it stops. Whether it
                    stops is the line's alone: `always` or `never`. Pure
    metrics.rs      Throughput, lead time, first-pass yield and its p-chart,
                    escapes, cost, the value stream -- from items; and one
                    order's cost by model and by stage. Pure
    insights.rs     What the metrics screen shows. `insights/time.rs` splits
                    each order's life into working and waiting time. Pure
    charter.rs      .factory/charter.md, and its sensitive-path globs. Pure
    sample.rs       Placeholder starter plans (proving grounds only)
    mockdata/       The Proving Grounds: synthetic fixtures, in Rust.
                    fixtures.rs is THE FAKE DATA

  factory-app/      Server + UI in one crate, split by feature flag.
    main.rs         Axum binary                              (ssr)
                    Also ties the server's lifetime to its parent's: cargo-leptos
                    spawns it into its own process group, so Ctrl+C never reaches
                    it directly and a parent that dies abruptly would otherwise
                    leave it holding the port forever
    bin/factory-seed.rs   Seeds a proving ground             (ssr)
    lib.rs          wasm entry point                         (hydrate)
    api/            #[server] functions — the browser/server bridge, and
                    nothing else, split by what they act on and re-exported
                    whole, so a caller still writes `api::say`:
      state.rs      The records live behind `lock`, `update`, `snapshot` and
                    `remember` here                          (ssr)
      open.rs       Opening a folder or a proving ground; the sandbox
      plans.rs      Starting a plan and cutting its workspace
      review.rs     Diffs, branches, pull requests
      turns.rs      Saying, stopping, drafting, answering a question
      notes.rs      Approving, setting aside, notes on a proposal or on code
      finish.rs     Landing or setting aside a plan's work
      resources.rs  Shared resources and mounts
      preferences.rs  The user's standing choices, models, briefings
    turn.rs         Taking turns with the model: the agent loop (`converse`),
                    the subagents it sends, and how a turn settles or stops.
                    Carved out of `api` because one is a request and the other
                    a conversation that outlives the request that started it.
                    Stopping is shared with api::stop_plan through turns.rs
                    rather than by either side reaching into the other   (ssr)
    scan.rs         Filesystem scanning                      (ssr)
    github.rs       Reading open pull requests through `gh`, and filing
                    the review comments the user picked (post_review,
                    event COMMENT, only on his press). Pushing a finished
                    fix is plain git, in worktree::push_fix      (ssr)
    factory/        The engine that moves work items down lines   (ssr)
      engine.rs     The loop: dispatch within slot and WIP limits, perform
                    each item's pending effect, feed the answer to
                    flow::advance (`apply`, the single funnel), and on
                    restart pick up effects nobody is performing
      runs.rs       One managed Plan per item (`managed_by`), one turn per
                    stage attempt, ended by the report_stage tool. What
                    each attempt is shown of earlier ones is `briefed`:
                    its own model's reported work in full, another
                    model's report only, an unreported attempt not at all
      executors.rs  Running a stage's checks (inside the run's namespaces
                    when it is walled off), logs kept as evidence; the
                    repro's red run and its red → green check
      ship.rs       Landing an item: squash onto the base, re-run checks on
                    that commit, then fast-forward. One ship per project,
                    through the project's merge-queue lease. An issue's fix
                    is then pushed to origin alone; if that made a copy of
                    it, the copy is merged back into the local branch. Where
                    origin takes pull requests only, it opens one instead
                    and lands nothing locally (see "Where only a pull
                    request will do")
      dependencies.rs  Orders waiting for other work to finish: ends each wait
                    when the rules in factory_core::dependency say so
      leases.rs     The live LeaseBook: waiting for ports (also tried on the
                    machine), check seats and merge queues, with patience
      store.rs      items/WO-n.json and events.jsonl in the profile
      lines.rs      Lines from .factory/lines/*.toml, ~/.factory/lines/,
                    then the built-ins; edits always land in the project's
                    own file (copied first), through toml_edit
      watch.rs      Noticing that a pull request Ship opened was merged, and
                    watching shipped work for escapes: a revert, its issue
                    reopened, red CI. gh failing is never a signal
      intake.rs     Requests: sources from ~/.factory/sources.toml polled
                    through gh, a one-shot triage call per request, and
                    dispatch onto a line (or "needs you"). Also what an
                    agent files: about its own project
                    (file_on_own_project), or from another project about the
                    factory (file_from_run), on the floor's factory checkout.
                    And what a stop files (investigate): an order that finds
                    out what is behind it; and a failed self-update
                    (file_failed_update)
                    And the GitHub projects no source reads (uncovered).
                    An issue source reads the repository's open security
                    advisories too; their fixes are never pushed.
                    A project's sources are read together and taken in by
                    the date filed, oldest first, up to most_open
                    (poll_project); past the 50 a listing shows, one light
                    call finds the oldest (unseen_backlog)
    factory_api.rs  The work-item, intake, remedy and plant server fns the
                    factory screens use                  (both targets)
    events.rs       Publishing a plan's changes to its watchers, and a digest
                    of every plan to the rail                 (ssr)
    watch.rs        The conversation's push socket, and the rail's
    screencast.rs   The user's live view of a plan's browser  (ssr)
    namespaces/     Namespaces of a plan's own. ssr, Linux only at runtime
      mod.rs        The holder, the registry, and enter_prefix. ONE holder
                    process per plan
      net.rs        slirp4netns, forwards and relays, and a watch on
                    /proc/<holder>/net/tcp for ports the agent opened
      mount.rs      The mount set, a pivot_root into it, a resolver of its own,
                    and the folders the user allows in
    terminal.rs     The user's own shell, in a plan's workspace and its
                    network. One shell per plan, outliving any socket
    artifact.rs     Serving a file a plan's work left behind, from
                    <workspace>/.kingdom/artifacts/ -- kept until the plan is
                    merged or archived                       (ssr)
    profile.rs      The user's own ~/.factory (moved once from ~/.kingdom);
                    profile::env reads FACTORY_* then KINGDOM_*  (ssr)
    review.rs       What a plan changed against the default branch, and one
                    file's diff, read with git                (ssr)
    store.rs        The kingdom's records on disk            (ssr)
    turns.rs        Which plans have a turn running in this process  (ssr)
    services.rs     The registry, the conversation with Docker, the ledger,
                    and the manifest writer                  (ssr)
    worktree.rs     Preparing and disposing of a plan's workspace. A plan
                    lands as ONE commit named for the plan, squashed and
                    rebased in its own worktree, then fast-forwarded into the
                    user's branch -- nothing naming the factory, and no merge
                    commit unless that branch and its upstream have parted
                    (see "Where new work starts").
                    A fix plan pushes that commit to its pull request  (ssr)
    llm/            Drafting plans with a model              (ssr)
                    mod.rs (Model/Provider traits, Brief, Reply/Answer),
                    system_prompt.rs (everything the model is told, ported from
                    Phoenix IDE, with permissions LAST), mock.rs (offline),
                    chat.rs (the chat completions format, shared by every
                    provider that speaks it), copilot.rs, custom.rs (servers in
                    the user's models.toml, such as Ollama; see models.md),
                    catalogue.rs, credential.rs
    skills.rs       Finding a project's skills on disk       (ssr)
    tools/          What the agent can do with its own hands (ssr)
                    mod.rs (Tool trait, Sandbox = the workspace boundary, the
                    one place Permissions become a list of tools, and
                    child_environment — what a plan's bash/tmux children get
                    beyond what the server inherited: empty for an ordinary
                    project, and for a checkout of this repo FACTORY_MODEL=mock,
                    a FACTORY_HOME inside the workspace and no TLS, so a rehearsal
                    server cannot spend the user's credential or write into his
                    profile, and answers plain http), think (not offered to a
                    model that reasons natively), read_file, read_image, search, skill,
                    bash, tmux, patch, browser, profile, propose_plan,
                    submit_review (a review's findings, ending the turn as
                    propose_plan does), spawn_agents, ask_user_question,
                    file_request (a bug in the project being worked on, into
                    intake; not for an order an agent filed; `wait_for_fix`
                    ends the turn and blocks the order until the fix ships,
                    and on the factory's own project until it is running),
                    file_factory_request (a problem with the factory itself;
                    only for a work order's run on another project, when the
                    factory's source is on the floor; its `wait_for_fix`
                    waits until the fix is running)

    app.rs          Shell, routes, shared UI state
    components/     factory/ (the shell: brand, top bar with the project
                    filter, left nav; the floor; intake; QC; the andon; the
                    action bar an order and its andon card share; the plant;
                    badges; metrics; the shipped ledger; lines, with a model
                    picker per station), prompt_bar.rs, conversation.rs
                    (a work order's page),
                    pull_requests.rs (`/pulls`: open pull requests and asking
                    for a review), review_report.rs (the findings card),
                    markdown.rs (the agent's prose: markdown, and mermaid
                    fences drawn as diagrams. Raw HTML is escaped, never passed
                    through — the text is model output and it lands via
                    inner_html), browser_view.rs, resizer.rs (the drag handle
                    the changes rail and the focused panel share),
                    changes_rail.rs over review_drawer.rs, and diff_view.rs
                    (that and the browser view are alternatives for one panel,
                    see `Aside`, and every line of a diff takes a note),
                    note_composer.rs (the one box a note is written in, shared
                    with the proposal's margin), review_notes.rs,
                    wells.rs (the shared-resources screen), ports_badge.rs,
                    when.rs (how every date and time is written, and the day
                    lines in the logs),
                    proposal/ (mod.rs the card, body.rs the annotatable blocks,
                    notes.rs the gathered margin, diff.rs a revision against
                    what it revises)

  factory-browser/  Headless Chrome over CDP. Native only.
                    The Tool impls over it live in factory-app.
    session.rs      Per-plan Chrome, finding one on the machine, and the
                    operations the tools call. Three things are load-bearing
                    and easy to undo: HOVER_SETTLE, which rests the pointer on
                    a target before pressing it (chromiumoxide moves and
                    presses in one CDP batch, so a page that decides what a
                    click means from what is hovered never sees the move —
                    which is why a canvas could not be clicked); DEFAULT_VIEWPORT,
                    chosen against the app's own responsive thresholds; and
                    WebGL, on by default, held affordable by two ceilings that
                    are both needed.
                    A session also ends: on the plan settling, after
                    FACTORY_BROWSER_IDLE, and by sweep_orphans at startup for
                    browsers a killed server never closed
    screencast.rs   CDP screencast, relayed to the browser view. Paced by holding
                    the CDP ack, the only throttle Chrome offers: unpaced it
                    ran at 68fps and doubled the cost of the browser it watched
    profile.rs      Metrics, CPU/trace/coverage, the per-run perf reading
    perf.rs         The in-page helper injected before any page script

style/main.scss     All styling
```

## Why one crate builds two targets

`factory-app` compiles twice: natively with `--features ssr` into the Axum
server, and to `wasm32` with `--features hydrate` into the browser bundle.
A `#[server]` function is a real HTTP call on the client and a direct call on
the server, from **one** signature.

This is the main reason the project is Rust on both ends. There is no
hand-written API client and no schema to keep in sync: change a field on `City`
and both sides fail to compile together, rather than one side failing at runtime
in front of a user.

**Consequence to respect:** anything in `factory-core` must compile to wasm.
No `tokio`, no `std::fs`, no native-only crates. Server-only code goes in
`factory-app` behind `#[cfg(feature = "ssr")]`.

```mermaid
flowchart TB
  subgraph Browser["Browser — wasm32, feature: hydrate"]
    Floor["/floor, /intake, /qc, /plant, … — the factory screens"]
    Order["/order/:id — a work order and its conversation"]
  end
  subgraph Server["Axum — native, feature: ssr"]
    SF["server functions"]
    Scan["Project scanner"]
    Store["In-memory state"]
  end
  Core["factory-core — shared domain types"]
  FS[("Your dev folder")]

  Browser <-->|"typed calls"| Server
  Scan --> FS
  Core -.->|"compiled into both"| Browser
  Core -.-> Server
```

## How far a plan is walled off

The first real answer to the product's second question — *what shared resources
are these agents holding?* — for two of them: **ports** and **the disk**.

**Plant & resources** sets the default for new work in each project: shared
files and an isolated network. An explicit project setting overrides ordinary
line defaults; a sealed line or untrusted build still requires isolated files.
An order snapshots the choice when created, including for a later review-to-fix
transition. Direct launches can override it for that launch only. Old plans
without an isolation field still deserialize as `Shared`.

An order whose files are isolated carries an **Isolated files** tag wherever
orders are listed. On its own page the tag opens a panel where the user changes
that one order (`Event::Isolate`):

- **His choice wins** over the line, the project and the request
  (`WorkItem::isolation_choice`), up or down. Nothing else sets it, and a review
  that becomes a fix drops it.
- **It takes effect when an agent stage next starts.** Until then it is
  `WorkItem::next_isolation`, because a running process cannot change namespace.
  Shipping does not bring it in. `runs::match_isolation` stops what the run
  started, moves it and tells the agent.
- **Leaving a seal throws away what was compiled in it**
  (`worktree::discard_sealed_build`), because later work would reuse and run it.
- **A scrapped order takes it too**, for the order its request becomes when he
  restarts it (`Request::isolation_choice`).
- A Windows project has nothing to change.

`Isolation` has three modes:

| Shown as | In code | What it gets |
|---|---|---|
| Host network, host machine | `Isolation::Shared` | Nothing of its own. |
| Its own network | `Isolation::Isolated` | Its own loopback and ports, forwarded back to the host, and its own process table (default) |
| Own file system | `Isolation::Sealed` | That, plus its own filesystem |

The user chooses on **two tabs** — Network and Files — because those are the two
questions he actually has. The panel is a projection of the one enum rather than
a second model of it: host/host is `Shared`, own/host is `Isolated`, own/own is
`Sealed`, and the fourth square does not exist because the holder is one
`unshare` that always takes `--net`. That square is said rather
than hidden — with Files on "own file system", the Network tab's host row is
disabled and carries the reason.

Its own axis rather than more `WorkspaceMode` variants, because "can this agent
trample my folder?" and "can it trample my port?" are independent questions.
Within the axis the three are a **ladder**, not a menu: each rung is the one
below plus more, which is what lets `is_isolated()` stay the single question
~100 call sites already ask. `Plan::isolation` carries
`#[serde(alias = "network")]`, because the field was called `network` while it
only answered about the network and plan records on disk say so.

### One holder, several namespaces

Exactly one holder process per plan, taking whichever namespaces that plan asked
for. Two holders — one for the network, one for the mounts — was tried and
**rejected on a measurement**: two separately created user namespaces are
siblings, and an unprivileged process may not enter a sibling user namespace. It
works only when the server happens to run as root, and where it fails it fails
in the worst way, attaching the network and silently not the mounts.

```mermaid
flowchart LR
  K["The user's browser"] -->|"127.0.0.1:47983"| R["relay (in the plan's network, host socket)"]
  R -->|"127.0.0.1:3000"| A["the agent's dev server"]
  H["Factory server"] -->|"opens the host port, starts the relay"| R
  H -.->|"polls /proc/holder/net/tcp"| A
```

Three unprivileged processes per isolated plan: an `unshare` **holder** that
owns the namespace and keeps it alive between tool calls, **slirp4netns** giving
it a way out, and `nsenter` putting everything else in. `bash`, `tmux`, Chrome
and the user's terminal all prepend `namespaces::enter_prefix`, which is **empty
for a shared-network plan** — that emptiness is what makes the shared path
behave exactly as it did before this existed.

Nine things learned by running it:

- **`nsenter` needs `--preserve-credentials`.** Re-entering a namespace you made
  yourself otherwise fails with `setgroups failed`. A test pins the flag: its
  absence is not a compile error, it is a tool that mysteriously will not run.
- **Port discovery costs one file read.** `/proc/<holder>/net/tcp` read from the
  host *is* the namespace's table. Only state `0A` counts.
- **A forward listens on the host, never in the plan.** The server opens the
  host port and gives the open socket to a relay in the plan's network, which
  only connects. slirp4netns can forward ports itself, but only to `tap0`, so a
  loopback server needed a relay listening there. That held the server's own
  port: the forward outlived the server, and a restart on `0.0.0.0` failed. The
  relay is this binary rather than `socat`, which would become a prerequisite.
- **The namespace lives in a process, not on disk.** A server started afresh has an
  empty registry while plan records still say `Isolated`, so every entry point
  calls `namespaces::ensure` before reading the prefix, and `reclaim_previous`
  kills what the last server left — identified by namespace and command line,
  never by pid alone. Skipping that `ensure` in `terminal.rs` was a real bug:
  the user got a shell on his *own* network while the header said otherwise.
  Nothing here may fall back to the host network silently. A second version of
  the same trap hit **tmux**, whose socket is named from the plan id and is
  found again after a restart regardless — so `ensure_server` compares the
  namespace stamped on the daemon against the one the plan should be in, and
  restarts on a mismatch rather than trusting that a live daemon is the right
  one. When a namespace is lost, by Ctrl+C or a crash, the agent is told which
  of its windows went before its next step (`tmux::stop_cut_off`). Ctrl+C ends
  tmux too, so `main` has the windows written down first.
- **A restart into an update keeps every namespace** (`namespaces/handover.rs`).
  The process id does not change, so the holders, slirp and relays are still the
  server's children. They are left out of what the restart stops, and the
  registry goes to the new program in `~/.factory/handover.json`, which only the
  same process may use. So a server an agent started with `tmux_run` stays
  reachable, on the same host port. Checks and browsers do not survive.
- **Every walled-off plan has its own process table.** Agents clear up with
  `pkill -f`, and one that had rehearsed a copy of the factory stopped the
  user's own server with it: a network of its own did not stop a signal. The
  holder is pid 1 of that table. It ignores signals, so nothing in the plan can
  end the plan's namespaces, and it collects orphans. Four things follow:
  - `nsenter` forks to enter the table, so killing only `nsenter` leaves the
    command running. A check, a browser and a `bash` call are each ended by
    process group, or by whoever still holds the profile.
  - A process id means nothing without its table. Browser profiles and the
    holder's pidfile record both, because a copy of the factory rehearsed inside
    a plan shares the runtime directory but not the numbers.
  - The plan's tmux starts without the user's session bus. tmux asks systemd
    there to move each new pane by its process id, and systemd moved unrelated
    processes of the user's that had the same number.
  - The holder ignores the signal that stops everything else, so `main` calls
    `namespaces::shutdown_all` on the way out, except into an update.
- **Every plan has temporary files of its own** (`namespaces/tmp.rs`). Two
  agents each wrote `/tmp/core.py`, and one applied the other's edits to its own
  worktree. The holder mounts `<workspace>/.kingdom/tmp/<plan>/` over `/tmp`,
  and a plan whose mount fails is refused. A `TMPDIR` in the workspace is not
  enough: agents type `/tmp` themselves, and Cargo and Git take a project in
  there for part of the worktree. The tmux sockets, the display's, whatever in
  `/tmp` the server's environment names, and a project that is in `/tmp` stay at
  their usual paths. The rest of the machine's `/tmp` is read-only at
  `/tmp/.machine`. A plan on the machine's network has no mount namespace, so it
  gets a `TMPDIR` in `/tmp/factory-tmp-<uid>/` and is told to use it. There
  `sccache` runs through a wrapper that keeps the server's own `TMPDIR`, because
  its daemon outlives the plan that started it. The files go when the plan lands
  or is archived.
- **Teardown is defined over the namespace, not over a list of pids.** A
  namespace dies when its *last* process does, so one survivor keeps it alive
  for the life of the machine. Killing the holder ends the plan's process table,
  but the relays are outside it, and so is anything left by a server from before
  plans had one. Found as twenty stray `dbus-daemon --session` processes — a session
  bus libdbus autolaunches by itself when `DBUS_SESSION_BUS_ADDRESS` is unset,
  which inside a fresh namespace it always is — pinning one orphaned namespace
  with no holder, slirp or relay left. `net::sweep` therefore kills every pid
  whose `/proc/<pid>/ns/net` matches, and is bounded by two rules: it refuses
  to sweep the server's *own* network (where that set is the user's whole
  session), and it runs while the holder still pins the namespace, so the
  inode cannot be recycled mid-scan.
- **The browser is launched through one script, and it runs outside.**
  chromiumoxide takes one executable, so CPU confinement (`taskset`) and
  namespace entry (`nsenter`) share a script: `taskset -> nsenter -> chrome`. An
  isolated plan's browser is confined *and* in its own network, and nothing but
  Chrome has to be visible inside (`launch_script` in `factory-browser`).

**An isolated plan cannot reach the host's loopback**, by design: slirp4netns
runs with `--disable-host-loopback`, so the user's own `127.0.0.1:3000` answers
nothing from inside. That is the collision being prevented, with one surprising
consequence: such a plan cannot browse the factory's own server.

**Sixteen ports keep their number on the host.** Every listener in an isolated
or sealed plan is forwarded to the host's `127.0.0.1`, normally on a random port
from 40000 to 49999. That is no use to a program that is told to connect back to
the number the server bound, which is what the WSL container runtime VM does. So
each plan also gets a block of 16 ports from 20000-29999, forwarded at the same
number, and its commands find the first in `FACTORY_HOST_PORT_BASE`:

```bash
python3 -m http.server "$FACTORY_HOST_PORT_BASE" --bind 127.0.0.1
```

A project's own script can write `${FACTORY_HOST_PORT_BASE:-14500}` to work
outside the factory too. Read it each time: the block can change when the server
restarts. A new listener takes a second or two to answer on the host. If another
program has taken the number, the server logs it and uses a random port. A
program whose port cannot be changed still needs the host network, set per
project on Plant & resources.

**It is not a security boundary.** A process in the namespace still has the
whole filesystem and the user's uid. It cannot take another plan's port or
signal its processes; it can still delete his home directory. The same admission `Sandbox::root` makes about
paths: a limit people can see beats a guarantee that does not hold.

`slirp4netns` is **required**, not optional. Without it a namespace has only
`lo` — no DNS, no crates.io, no git — so Kingdom refuses to open an isolated
plan and names the package, rather than degrading to something that breaks every
build.

### What a sealed plan can see

Its workspace and its project's `.git` (writable), a read-only `/usr` and
`/etc`, a private `/tmp`, a fresh `/proc` — and whatever folders the user has
allowed in, declared as `[[mount]]` blocks in the same manifests that declare
shared services. [`shared-resources.md`](shared-resources.md) has the format.

A Rust worktree also gets what it needs to build:

- its own `target/plans/<id>`, writable, because `CARGO_TARGET_DIR` points there
  and the sealed root is in memory. Shipping runs outside the seal, so its check
  after a rebase uses an empty target instead of this one;
- when nobody chose its folders, as for every plan the factory opens itself, the
  user's `~/.cargo/bin` and `~/.rustup`, read-only. They go in as an overlay, not
  a bind: the plan is root in its own namespaces and can remount a read-only bind
  as writable;
- unless it was given `~/.cargo`, a `CARGO_HOME` in its workspace. The rest of
  `~/.cargo` can hold a saved login, so it is not shared.

It never uses `sccache`, whose cache would fill the in-memory root.

The isolation panel's **Files** tab offers a checkbox per folder, built from his
own `PATH`, because that is the only honest answer to "which tools do I have". A
recognised entry brings the folders its tool actually needs — `~/.cargo` without
`~/.rustup` gives a `cargo` that re-downloads the toolchain, measured — and an
unrecognised one is offered read-only. Windows folders under `/mnt/c` are
dropped: WSL appends the whole Windows `PATH`, which put twenty-five unusable
`.exe` directories in front of the four that mattered.

A box ticks **and unticks**: `services::declare_mount` appends the block and
`services::withdraw_mount` cuts it out again, both editing the text rather than
re-serialising, so the comments in the file survive either. A folder the
*project* declared is shown ticked and fixed — part of what the plan will see,
and living in somebody's committed manifest, which a picker must not edit
because a box was clicked. A folder shared by hand is listed too, even if its
tool has left `PATH` or the folder is gone: a stale line is the one most worth
clearing.

Seven things about the mount namespace that were measured rather than assumed,
each a silent wrong answer rather than an error:

- **`nsenter --wdns`, not `--wd` and not `current_dir`.** Every caller sets the
  working directory host-side, and that path is resolved *before* the mount
  namespace is entered — so a sealed plan ran every command in `/`.
- **The host-side path check has to know about `/app` as well.** The workspace
  has two names *inside* the namespace, and the prompt tells the model to use
  the short one — but `tools::Sandbox::resolve` runs out in the server, where
  only the real path exists. It refused `/app/public/index.html` as "outside
  this plan's workspace" while naming a root the prompt had just called the
  same directory. Every tool that takes a path was affected and only for sealed
  plans, because `bash` and `tmux` execute *inside*, where `/app` is real.
  `resolve` now maps the alias onto the root **after** normalising `..` away
  and **before** the boundary check, so `/app/../etc/passwd` is still refused.
- **tmux is stamped with its holder** rather than asked for `#{pid}`, which in a
  PID namespace is that namespace's numbering and named an unrelated host
  process.
- **The tmux socket directory crosses the private `/tmp`**, or the daemon is
  invisible to the 14 host-side calls that drive it.
- **The browser's folder is let in, and its profile is not shared.** The folder
  Chrome is in is mounted with a read-only overlay the plan cannot remount
  (`MountPlan::with_browser`), unless that would show it the user's home, the
  workspace's parents or the whole of `/tmp`. A browser on `PATH` is often a
  script that starts a Chrome installed elsewhere, so a script is started once
  outside, as the plan's root is planned, and the folders the kernel says it
  loaded from are let in on the same terms (`factory_browser::browser_folders`).
  The profile stays in the plan's
  private `/tmp` and is cleared from inside. It used to be bound in by the
  plan's id, which failed for every helper, because a helper has an id of its
  own; and a bind holds an inode, so the sweep at a restart broke it for the
  plan itself. A browser that cannot start is a `ToolOutcome::no_browser`, and
  `browser_test` then refuses rather than passing on a verdict
  (`browser_test::settle`).
- **A resolver of our own, installed *after* the pivot**: `/etc/resolv.conf` is
  an **absolute** symlink to somewhere unmounted on both WSL and
  systemd-resolved machines, so DNS fails while the network is perfectly up.
  Done before `pivot_root` the kernel resolves that symlink against the *host's*
  root, so the bind lands outside the new root entirely; `/etc` is read-only
  besides, so there is no binding over the link. What works is filling in the
  file the link already points at, once inside. This survived a long time
  because the test only asserted the script *contained* `10.0.2.3` and
  `/etc/resolv.conf` — true of a script whose bind never worked. The ordering is
  now what is asserted, and the failure is reported rather than swallowed by
  `|| true`.
- **`/bin` is a symlink and must not be mounted.** Every current distribution is
  merged-usr; only a genuinely split-usr host gets binds.

Two further bugs were found only by running it: the private `/tmp` was mounted
*after* the binds beneath it, hiding a workspace under `/tmp`; and `/proc` was
never created in the new root, which killed the holder and surfaced a second
later as an unrelated `nsenter` error. Both have regression tests.

A third was found the same way, and only under parallel load: **a sealed plan is
ready when its holder has finished building its root, not when the holder
exists.** `ensure` used to return as soon as slirp's API socket appeared, while
the script was still mounting and had not yet pivoted — so a caller entering in
that window saw the old root, no private `/tmp` and no resolver. The holder
`exec`s `sleep` as its last act, so pid 1 becoming `sleep` is the script's own
report that it finished, and that is what is now waited for.

The live tests that prove all of this are opt-in, because the suite must run on
a bare machine:

```bash
cargo test-all -- --ignored live::
```

Three of them need the server binary built first, because the helper below *is*
that binary and `current_exe` under the test harness is the harness. Two of
those, `a_helpers_browser_opens_its_parents_page` and
`a_browser_behind_a_script_opens_the_page`, also need a Chrome:

```bash
cargo build -p factory-app --bin factory-app --no-default-features --features ssr
FACTORY_HELPER_BINARY=target/debug/factory-app \
  cargo test-all -- --ignored live::
```

### The file tools run inside the plan, not beside it

`bash`, `tmux` and the user's terminal enter the namespace through `nsenter`.
The tools that take a *path* — `read_file`, `patch`, `search`, `read_image` —
did not: they ran in the server process, on the user's own filesystem, held
inside the workspace by the string comparison in `tools::Sandbox::resolve`.

That is the honest boundary for a plan working on the user's machine, and it is
what `Sandbox::root` has always admitted to. For a **sealed** plan it was a
promise the mechanism could not keep, and one measurement shows why — a symlink
at `<workspace>/innocent.txt` pointing outside:

```text
  host-side std::fs::read : Ok("the user's private key\n")
  inside the namespace    : No such file or directory
```

The path named is genuinely inside the workspace, so `resolve` passes it and the
kernel follows the link. The agent can create that link itself — `bash` runs
inside, and writing a symlink needs no target — and the workspace is
bind-mounted, so it appears on the host where the file tools would follow it.
Both halves are ordinary; only their meeting point was wrong.

So those four now run inside too. `tools::inside` re-enters **this same binary**
in a hidden `--tool` mode, the way `main.rs` already does for `--relay`, and the
tool runs on a filesystem where only mounted things exist. `ToolOutcome` is
already `Serialize`, so the wire format is the domain type and there is no
second shape to keep in step. Four things this pays for:

- **The binary is run from an open file** (`/proc/self/fd/N`), because it has no
  path in there. It is not mounted: a namespace is kept across a restart into an
  update, and would go on running the old program's tools.
- **Permissions travel with the call.** They decide *which* `patch` exists —
  under `Propose` it may write only the plan's draft — so a helper defaulting to
  `Full` would hand a proposing plan the unrestricted editor.
- **Clipboards travel out and back.** They live in the server's memory because
  they outlive one call; the helper is a fresh process each time. Dropped, the
  thing clipboards exist for — moving code between two files — would paste
  nothing.
- **A helper that cannot be reached is a refusal, never a fall-back.** Running
  on the user's filesystem after he asked for a machine of its own is the
  outcome the feature exists to prevent, and it is the same rule `bash` and
  `terminal.rs` already apply to a network they cannot enter.

It applies only to sealed plans: `Shared` and `Isolated` have no filesystem of
their own to enter, so there is nothing to gain and a subprocess to lose.

## Windows projects: one server, not two

A project on a Windows drive can be registered beside the Linux ones
(`projects.rs`). The server stays in WSL, and that project's work goes through a
small Windows program, `crates/windows-helper`. A second copy of the server,
compiled for Windows, was considered in WO-363 and turned down.

**The compiler is not the obstacle.** A type check of the server for
`x86_64-pc-windows-gnu` finds 23 errors in seven files, in three rounds as each
set is stubbed out:

| File | Errors |
|---|---|
| `tools/bash.rs` | 7 |
| `main.rs` | 7 |
| `factory-browser/src/session.rs` | 4 |
| `namespaces/` (`mod.rs`, `net.rs`, `mount.rs`) | 4 |
| `tools/tmux.rs` | 1 |

With all of them stubbed out in a throwaway copy, the library and every binary
type-check. That shows only that the types line up: nothing was linked or run,
and `ring`'s C code was skipped. Code that starts `tmux`, `nsenter` or
`slirp4netns`, or reads `/proc`, compiles for Windows and then fails there.

**The state is the obstacle.** The server holds the plans, the records in the
profile and the `LeaseBook`, which includes each project's merge queue and the
seats that limit how many test suites run at once. Two servers mean two of each.
The user gets two floors to watch, and each server fills its check seats as if
it had the machine to itself.

Ports are a smaller problem. `leases::acquire` tries to bind a port before
granting it, and with WSL's `networkingMode=Consomme` a port bound on
`127.0.0.1` in WSL is refused to a Windows process, and the other way round. So
a second server would normally notice a port in use. What is left is the gap
between the grant and the dev server binding, and only for items on the shared
network whose line declares ports.

**So the choice is made below the server, once per project.** `windows.rs` keeps
the registered checkouts and answers one question: is this path in one of them?
Everything else asks it.

| What | Where it is routed |
|---|---|
| File reads, writes and deletes | `disk.rs`, named like `std::fs` |
| Git | `disk::git`: Git for Windows there, WSL's Git elsewhere |
| Search | `disk::search`, the same `native-ops` walk on either side |
| Shell, QC checks, the check before shipping, the user's terminal | `windows::shell` |
| Dev servers | `Project::launch`, inside the plan's usual `tmux` window |

The helper has two modes. `serve` is one warm process that answers JSON lines on
stdin and stdout (`native_ops::helper`). `run` starts one command in Git Bash
inside a Windows job object, so killing the WSL side ends everything the command
started. Its command and environment travel in a file, because WSL drops empty
variables and a review's GitHub lock-out is made of them. The command has a file
of its own, which a short fixed loader reads, because Git Bash changes a long
argument without saying so: its runtime keeps only the first 8 KB and halves
every `\\` (`LOAD_COMMAND` in `windows.rs`).

The server carries the helper's source and builds it with the user's Windows
Rust (`cargo +stable`), once per version of that source, into
`%LOCALAPPDATA%\Factory\helper\<hash>`. **There is no fallback.** If the helper
cannot be built or started, the call fails and says why. A call lost with a
helper that died is not sent again, since a write may already have happened.

**A worktree in use.** Windows will not delete a folder that is any process's
working directory, and an open page asks Git what changed there every few
seconds. `disk::remove_worktree` waits for the Factory's own Git calls to leave,
holds new ones back, and retries for a few seconds for anything else.

**"Not there" and "could not ask" are different answers.** `disk::exists`,
`is_dir` and `is_file` say `false` for both, so use them only where a wrong
`false` does no harm. Code that decides something by a file's absence, such as
whether to run a check or rewrite a manifest, uses `disk::stat`, `found` or
`read_optional`, which return the helper's failure as an error. Likewise
`windows::never_ran` tells a command that failed from one that never started.

**Ports.** A Windows project's dev servers share the machine's ports, so they are
in the lease book. `tmux_run` takes a `port`, or a `readiness.port` to wait for,
which is claimed before the server starts and let go if the server does not start
or ends. A subagent's port is leased to its parent's work, and what it runs is
stopped with its parent.
`leases::watch_windows_servers` also reads what each server's job is
listening on, which finds undeclared ports and puts the book right after a
restart. The job's name is kept on its `tmux` window for that. A port is tested
on both sides, because one bound in WSL can look free from Windows.

What a Windows project gives up:

- **No network or machine of its own.** Namespaces are a Linux kernel feature.
  Its work runs directly on this machine, and work that must be sealed stops
  (`StopKind::CannotSeal`) until the user lets that one order run unsealed.
  On auto run an investigation of that order may too (`intake::allowed_unsealed`).
  Turning a pull request's review into its fix asks again.
- **Registration still checks the checkout with WSL's Git**, so that opening a
  folder never waits for the helper to build.

The tests against real Windows are in `windows_tests.rs`. They are ignored by
default:

```bash
cargo test -p factory-app --no-default-features --features ssr --lib windows_tests -- --ignored --test-threads=1
```

## A database of the city's own

The other half of the second question. Network isolation stops agents colliding
over a port; this is for the resources that are meant to be **shared**. A
project's database is not a collision to prevent — it is a common good every
agent must reach, started once and stopped once.

Shown to the user as **the well**; a shared service in code. What he can do and
every field of a manifest is in
[`shared-resources.md`](shared-resources.md); what follows is the mechanism.

`services::reconcile` is the only thing that starts or stops one, driven by the
**live agent population** rather than by any single plan: handed every live,
non-subagent plan, it raises what they can reach (once per scope) and stops what
nobody is left drawing from. `api::reconcile_wells` calls it at the four moments
that population changes — a kingdom opened, a plan opened, a plan finished, a
kingdom closed — which is what makes a server restart invisible to five agents
that had a database. Taking a turn and opening a shell call `services::require`,
which waits for a raise in flight and refuses if a promised well is missing; it
raises no container, but it *is* where `namespaces::net::open_wells` stands the
relay onto an isolated plan's own loopback — that relay belongs to one plan's
namespace, so it cannot be done by the per-scope pass.

A resource declares **what kind of thing it is** — `ResourceKind`, carrying what
that kind needs, which for the one kind there is (`docker`) is an image and a
volume. The split that follows from it is the one that matters: `services/mod.rs`
holds what is true of *sharing* — the reference count, the two levels,
`reconcile`'s invariant, the ledger — and `services/docker.rs` holds the
conversation with a daemon. There is no trait: one runtime behind a `dyn` proves
nothing, and an exhaustive `match` makes the compiler name every place a second
kind must decide something. See
[`shared-resources.md`](shared-resources.md#what-kind-of-thing-it-is-type).

A well is declared at one of **two levels**, and the level decides only which
file the declaration lives in:

| Level | File | Reached by | Registry key |
|---|---|---|---|
| a project | `<city>/.kingdom/services.toml`, committed | plans on that project | the city's key |
| the user's machine | `$FACTORY_HOME/services.toml`, never committed | plans on **every** project | `host` |

Everything downstream is a function of that key — the network `kingdom-<key>`,
the container `kingdom-<key>-<name>`, the `/24` hashed from it, the reference
count. So the second level cost a `Scope` type rather than a branch in six
places, and a host well is stopped when the last plan *anywhere* lets go.
`scopes_for` returns host first so a project's own declaration wins where the
two collide: the more specific statement is the one the project meant.

The plant & resources screen lists every well with the plans drawing from it,
which is what makes "isolated, yet still reaching the database" visible.

```mermaid
flowchart LR
  subgraph Plans["five plans, five namespaces"]
    P1["plan 1 :3000"]
    P2["plan 2 :3000"]
    P5["plan 5 :3000"]
  end
  W["mongo:7 @ 172.31.x.10:27017"]
  P1 --> W
  P2 --> W
  P5 --> W
  K["user's machine"] -->|"direct, via the bridge route"| W
  K -->|"forwarded ports"| Plans
```

The design turns on **one measurement**, taken from inside a real namespace:

| Probe | Result |
|---|---|
| namespace → container on a bridge (`172.17.0.2`, `172.31.77.10`) | **reachable** |
| namespace → host loopback (`127.0.0.1`, a published port) | **refused** |

`slirp4netns --disable-host-loopback` blocks `127.0.0.1` and *nothing else*, so
a Docker bridge is just another host route. The obvious design is therefore the
one that cannot work: publishing the container and pointing plans at
`127.0.0.1` is exactly the second line. Kingdom publishes **nothing** and gives
each service a fixed address on a per-scope network instead. The converse is
what lets a plan use the friendly address anyway: the loopback that is refused
is the **host's**, and the plan's own is empty and free, so Kingdom relays each
service onto it.

Seven things worth knowing:

- **The address is assigned, not allocated** — from the service's position in
  the manifest, which is what makes it knowable *before* the container exists,
  and therefore printable in the badge and reachable by the relay.
- **It is an IP, not a name.** Docker's DNS resolves service names only between
  containers on the same network; neither the host nor a plan's namespace can
  resolve `db`.
- **Plans find it at `localhost`, and nowhere else.** No environment variable is
  set for a shared resource: one address, learned one way. `services::address_for`
  is the single place that decides it, read by the system prompt, the ports
  badge and the resources screen alike.
- **An isolated plan is given `localhost`, not the IP** — `open_wells` stands a
  relay on `127.0.0.1:<port>` *inside that plan's namespace*. A plan on the
  machine's network keeps the IP, because binding its `127.0.0.1` would take the
  user's real port. Matched by **container**, not port number: two resources can
  want `:6379`, only one gets the loopback, and the other must not be sent into
  the first one's data.
- **A well's port is never forwarded back to the user.** Its relay listens
  inside the namespace, so `forwardable` drops it, or the ports badge would
  offer him a MongoDB socket to open in a browser tab.
- **Reference counted by plan id, not by an integer.** A plan closed twice
  cannot decrement twice and strand the four still using it. A test pins that.
- **Adopted on restart, not killed** — the one place this deliberately differs
  from `reclaim_previous`. A stale namespace is worthless; a stale database
  holds state. The container is stopped rather than removed and its named volume
  kept.

**The host needs nothing built.** `docker network create --subnet` installs a
host route via its own `br-*` interface, so the user can open the address
directly. An in-process TCP proxy was drafted for this and deleted: it re-solved
a problem the kernel had already solved.

**Not a sandbox**, the same admission `namespaces/` makes: a container Kingdom
starts is an ordinary container, visible to `docker ps`, and a plan can run
`docker` itself. **Docker missing is a refusal**, on the rule
`NetworkError::SlirpMissing` sets — a city that declares a database and silently
runs without one fails later in a way that reads as a bug in the project.

The `shopfront` realm is the rehearsal: one city, one MongoDB, and a real
runnable Node ledger for five agents to write to at once. Unlike every other
fixture its files are real code, because a claim about the network cannot be
tested with sized filler.

## Updating itself

When work lands on the project the server was started from, `self_update.rs`
replaces the running server with a build of it. In order:

1. The landed commit is built with `cargo leptos build` in a worktree and target
   directory under `~/.factory/self-update/`, never in the checkout: that build
   empties the site folder the running server serves from.
2. The new program is started on a spare port with an empty profile and the
   mock model, and must serve its page. A failure here or in the build leaves
   the old server running, shows why in the top bar, and is filed as a bug on
   the factory's project: one at a time, and at most two in a row.
3. The restart follows at once, whatever is running. Only the steps that hold
   `self_update::unbreakable` are waited for, with nothing new started
   meanwhile: a landing and the rebase before it, a push, a post to GitHub, and
   opening or archiving a workspace. Work that landed during the build does not
   discard it; the new server looks for newer work as it starts. It is told when
   its commit was read, so a fix that shipped after that does not count as
   running (`intake::running_since`).
4. The records are frozen, the agents' commands and browsers are stopped, and
   `main` execs the new program. Their networks and `tmux` windows are kept,
   but a stopped sealed order that is tried again because of the update gets a
   new workspace, with the folders the new program shares.
   The process id does not change, so `cargo leptos serve` goes on waiting for
   it. A stage that was cut off carries on at the same attempt with its
   conversation kept (`factory::runs::was_cut_off`), or starts again if its
   model has changed. A `browser_test` it was waiting on is finished first, by
   the same subagents with new browsers (`turn::carry_on_browser_test`). Where
   that cannot be done, the call's result lists what they had found
   (`store::pass_on_what_was_found`). A ship that was cut off compiles the work again before it
   lands.
5. Each page carries the id of the build that served it, and hears the
   answering build's id on the factory-wide socket. When they differ the tab
   reloads, once nothing in it is unsent, the server has answered every call it
   made (but for reads marked `unsent::in_background`), and the user has not
   pressed a key or clicked for five seconds. Until then the top bar says so and
   offers to reload at once, which keeps what was typed (`unsent.rs`). A form
   whose ticks or picks wait for a button puts them in an `UnsentBox`, so that
   they hold the reload and are kept too.

The version at the top left is how many commits are in the running build, counted
once at start from the commit the server was built from. A commit does not say
which work item made it, because others read it on GitHub. So the number moves
when an update is running, not when work lands.

Updating is off under `cargo leptos watch`, and the switch is on Plant & resources.
The exec keeps the environment, so a changed `.factory.env` value still needs a
manual restart.

## Where state lives

Everything Kingdom records about itself lives in the user's own profile —
`~/.factory/`, or wherever `FACTORY_HOME` points — rather than inside the folder
he opened:

```
~/.factory/
  settings.json                  durable IDE settings: last kingdom, model, effort, project filter
  services.toml                  shared resources the user keeps for every project
  sources.toml                   where requests come from, and the triage model
  self-update/                   the factory's builds of its own source (below)
  kingdoms/<key>/
    kingdom.json                 which root this folder is for
    isolation.json               project isolation overrides keyed by project ID
    auto-run.json                IDs of the projects whose new requests pass triage and QC on their own
    test-coverage.json           how much testing each project wants, where that is not all of it
    plans/<plan-id>.json         one document per plan
    plans/<id>--<slug>.md        the plan itself, filed when its worktree goes
    items/WO-n.json              one document per work item
    requests/RQ-n.json           one document per request intake took in
    events.jsonl                 every item transition, appended
    evidence/WO-n/               check logs, kept after the worktree goes
    archive/<plan-id>.patch      the work an archived plan set aside
  realms/<name>/                 the proving grounds
```

`services.toml` sits at the top rather than under `kingdoms/<key>/` because a
host well is offered to every kingdom the user opens — that is the whole
difference between it and a project's own. It also means a plan rehearsing
Kingdom itself declares and sees its own, since `tools::child_environment`
points such a plan at a `FACTORY_HOME` inside its workspace.

`<key>` is the folder's own name plus a hash of its resolved path, so two
projects both called `dev` do not share a drawer. It is derived and never
authoritative: `kingdom.json` holds the real root.

Cities are rescanned on every open, because disk is their source of truth.
`projects.json` in the same drawer holds only the IDs and Windows paths of
explicitly added checkouts. Unavailable registrations stay in the project menu
for retry or removal, not in the list of targets for new work. Plans are
stored because a plan owns a worktree and forgetting it orphans real work.

**Why out here.** Which folder was last opened is the one fact that cannot be
read from inside a kingdom not yet opened, so it has nowhere else to live — and
that is what lets the server come up on the floor instead of the folder picker.
The rest followed it: a plan record is Kingdom's bookkeeping, not the user's
repository's, and `realms/` used to default to a *relative* path, so which
proving grounds existed depended on where the server was launched from.

**Where new work starts.** A fresh branch is cut after fetching the upstream of
the branch the project has checked out (30 seconds at most, never prompting).
If the local branch is only behind, the work starts from the upstream commit;
if it has commits of its own, from the local branch. A failed fetch is not a
refusal: the last fetched state is used. `Workspace::upstream` records which it
was, and the log and the agent's prompt both say so. Starting work never moves
the user's branch or checkout.

Such work contains commits the local branch lacks, so landing, archiving, the
changes drawer and the guards all measure from the newest of them
(`worktree::absorbed_upstream`); measured from the local branch, upstream's
commits would be squashed into the plan's own. Landing then fast-forwards the
local branch over upstream's commits to the plan's one commit. If the local
branch has meanwhile gained commits of its own, that one commit has two parents,
the local branch and the upstream commit (`worktree::join`).

Whatever its branch was cut at (`Workspace::cut_at`) is not the plan's either.
If the local branch is reset while the plan runs, the commits it dropped are left
out of what lands (`worktree::start_of_work`).

**Where only a pull request will do.** When GitHub's rules let changes into
`origin`'s default branch only through a pull request, a commit on the local
branch would never be the one GitHub ends up with, and the two would diverge. So
`ship.rs` asks for the rule (`github::requires_pull_request`) and then:

- An issue's fix starts from `origin`'s default branch whatever is checked out.
  Other orders do when that branch is checked out; on a side branch they build
  and land there as before.
- Ship pushes the work to a branch of its own and opens a pull request. The user
  merges it. Until then the order is `Shipped` with the outcome `AwaitingMerge`,
  is not watched, and orders that wait for it go on waiting.
- `watch.rs` sees the merge, starts the watch and moves the local branch to
  `origin`'s (`worktree::level`). A diverged one moves too when merging the two
  would give exactly what `origin` has. One with work of its own, or uncommitted
  edits, is left where it is, and the order says why.

If GitHub cannot be asked, Ship stops rather than guess. A user who cannot push
to the repository, and a security advisory's fix, land locally as before.

**Merging a pull request that waits on checks.** Ship approves a pull request
once, for the commit its branch is at, and merges only that commit
(`--match-head-commit`). Where the repository allows auto-merge, GitHub does the
waiting. Where it does not, GitHub refuses the merge until the required checks
pass, so `ship_pull_request` polls and asks again. `github::required_checks`
reads which those are from both branch protection and rulesets, because each
leaves out the other's, and includes checks that have not reported.

- It stops when a required check fails for good or needs somebody to act, when a
  review is missing, when new commits arrive, after three refusals in a row with
  no check left to wait for, or after `MERGE_PATIENCE` (3 hours). The reason
  names the check. A failed check sends a fix back to Build, as before.
- A check that is not required is named on the order and never waited for, even
  when it failed.
- If GitHub will not say what is required, every check counts as required.
- The project's merge queue is held throughout, so its other orders wait.

**Landing over uncommitted edits.** The landing sets the user's own edits aside
and puts them back (`git merge --autostash`). Git exits 0 even when that
conflicts, so `worktree::land` first merges the edits with the incoming commit in
memory, and refuses without touching the checkout if they collide or if files
are already unmerged. It reads the checkout again afterwards: an edit saved in
between still lands, with a warning on the order naming the files and the stash.

**A leftover `index.lock`.** Git killed outright leaves this file in the
worktree, and every later commit or rebase there is refused. The factory removes
one only if it is empty and no process has it open (`disk::clear_lock`): git has
the file open until it has written it, but a `git commit` waiting on a hook has a
written lock that nothing has open. Landing, pushing a fix and archiving clear an
abandoned one and wait up to 10 seconds for any other (`worktree::free_index`).
The engine also looks when an agent's stage ends and when Ship starts, and notes
what it found on the order. The user's own checkout is never touched. Git run by
the factory and by agents has `GIT_OPTIONAL_LOCKS=0`, so a killed `git status`
leaves no lock; `git diff` ignores that setting.

**Rust build output stays in the project.** Each plan builds in a target
directory of its own, `<city>/target/plans/<id>`, which goes when the plan ends.
When a plan *lands*, the third-party crates it compiled move to
`<city>/target/plan-seed` first, and each new worktree starts with a copy
(`native_ops::seed`). What to know before changing it:

- **Never carry the workspace's own crates.** Cargo judges those by modification
  time, so one built in another checkout can pass as fresh and its old program
  be run.
- **Never carry a package that names the old target directory**, in what its
  build script wrote or printed or in the crate itself. That directory goes when
  the plan lands, so Cargo builds those packages again (`seed::tied`). One whose
  build script made a symlink is left too, wherever the link leads. A crate that
  uses `OUT_DIR` only to include files is carried: its source says so, and the
  compiled crate cannot.
- **Files directly in a profile's `build/` are carried.** A dependency's build
  script puts a library there for the programs that load it, and does not run
  again when it is reused.
- **A failure loses nothing.** What was moved goes back, and the last seed stays
  until the new one is in its place.
- **Copies keep modification times.** Without them Cargo compiles again.
- **Only landed work is kept**, because build scripts' output is reused as is.
  Never a sealed plan's (`worktree::discard_sealed_build`): it could have left a
  program there that no diff shows, for a later plan to run outside a seal.
- **A seed ends 14 days after its first build**, or old versions would pile up.
- **Incremental builds are on**, as Cargo has them by default, so an edit does
  not compile a whole crate again. They take disk: for this repository a plan's
  directory is about 12 GB after its first builds rather than 6.6 GB, and grows
  from there (16 GB has been seen). They are never in the seed. Do not set
  `CARGO_INCREMENTAL=1`: sccache then refuses to run.
- A seed that is missing or cannot be copied leaves the target empty.

A kingdom recorded under the old layout is migrated on open. It **copies** and
never deletes — a plan record is the one thing disk cannot tell us again, so a
bug in that path must be survivable.
