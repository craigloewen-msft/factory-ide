<div align="center">

# Factory

**A software factory: requests come in, agents build them on lines, and you do
quality control.**

[![Rust](https://img.shields.io/badge/Rust-1.97-000?logo=rust)](rust-toolchain.toml)
[![Leptos](https://img.shields.io/badge/UI-Leptos%20%2F%20WASM-ef3939)](https://leptos.dev)
[![License](https://img.shields.io/badge/license-MIT-blue)](Cargo.toml)
![Version](https://img.shields.io/badge/version-1.0-green)

</div>

> Formerly **Kingdom IDE**. The research, the spec, the UI mocks and the dev
> plan behind the factory are in [`docs/factory/`](docs/factory).

## What it is

Not an editor with AI in it, and not a map of your files. Open the folder that
holds your projects and the factory runs the work in it:

- **Requests** arrive — from you, GitHub issues, pull requests to review.
- Each becomes a **work order** that an agent builds in its own git worktree,
  with its own network and sandbox if it needs one.
- It stops only when it needs you, and the **floor** shows what every agent is
  doing, what is waiting for you and what has stopped.
- You do **quality control**: approve, send back with notes, or set aside.

It answers three questions at a glance:

1. What is every agent doing right now?
2. What shared resources are they holding, and who is blocked behind whom?
3. What needs my judgement, and is the evidence good enough to trust it?

## Key features

- **Isolation only for what matters.** Agents get isolated file access and
  network through Linux namespaces, but still use the tools already on your
  machine. Ten agents can all bind port 3000 without colliding.
- **Shared resources.** One Docker container as a test database, shared by
  every agent that needs it, instead of one per agent.
- **Review.** Diffs with line notes, a browser tool for agents to test their
  own work, and pull-request review that files comments only when you say so.

## Quick start

Prerequisites: Rust (the pinned toolchain installs itself from
`rust-toolchain.toml`) and `cargo-leptos`.

```bash
cargo install cargo-leptos
cargo leptos serve      # http://127.0.0.1:3000
```

Started this way from its own source, the factory rebuilds and restarts itself
when a work order ships to that source. The switch is on Plant & resources.

Point it at the folder holding your projects — or open a **proving ground**
for a synthetic one. No credential is needed: with none configured, the factory
falls back to an offline mock model. Copy `.factory.env.example` to
`.factory.env` to change that.

When pointing the factory at its own source, rehearse against a proving ground
instead:

```bash
FACTORY_REALM=kingdom-mirror FACTORY_SANDBOX=1 cargo leptos watch
```

- `FACTORY_SANDBOX=1` — refuse any folder outside the proving grounds.
- `FACTORY_REALM=<name>` — open that proving ground at startup.
- `cargo run -p factory-app --bin factory-seed -- --list` — seed them by hand.

Every `FACTORY_*` setting still reads its older `KINGDOM_*` name, and the
profile moves from `~/.kingdom` to `~/.factory` on first start.

The fixtures are plain Rust in `crates/factory-core/src/mockdata/fixtures.rs`;
edit and re-seed with `--force`.

### Add a Windows project from WSL

Open your usual dev folder. In the **All projects** menu, choose **Add Windows
project…**, paste the full path of a Git checkout (for example,
`C:\cDev\glazewm`), and select **Add**. The Factory remembers this path only
for the open folder. Work orders on it run on Windows, with your Windows Git
and toolchains, directly on this machine: private networks and isolated files
are Linux features.

This needs [Git for Windows](https://gitforwindows.org) and
[Rust on Windows](https://rustup.rs) with its stable toolchain. The Factory
uses that Rust to build a small helper the first time, which takes about a
minute.

Use the same menu to retry a disconnected drive or remove a registration.
Removing it leaves the checkout and work history intact. External projects
are disabled in proving grounds and sandbox mode.

## Project layout

```
crates/factory-core      Domain model. No I/O — compiles to native and wasm32.
crates/factory-app       Axum server + Leptos UI, split by feature flag.
crates/factory-browser   Headless Chrome over CDP (native only).
crates/native-ops        Disk and Git operations shared with the Windows helper.
crates/windows-helper    The Windows program a Windows project's work goes through.
style/main.scss          All styling.
```

## Development

```bash
cargo test-all           # the whole native suite
cargo fmt --all
cargo clippy --workspace --all-targets --no-default-features --features factory-app/ssr
cargo check -p factory-app --target wasm32-unknown-unknown --features hydrate --no-default-features
```

## Documentation

[`AGENTS.md`](./AGENTS.md) is the working guide: the product, the naming rule,
the crate map and the invariants. [`docs/`](docs) holds the references —
[architecture](docs/architecture.md), the [agent loop](docs/agent-loop.md)
and [shared resources](docs/shared-resources.md). [`docs/factory/`](docs/factory)
holds the factory's spec, mocks and dev plan.

## Acknowledgements

This was hugely based upon
[Scott Opell's `phoenix-ide`](https://github.com/scottopell/phoenix-ide/), which
was an amazing starting point. Thank you Scott!

## License

This project is licensed under the MIT License — see [LICENSE](LICENSE) for details.
