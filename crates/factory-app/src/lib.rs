//! The factory: one person steering many agents across many projects.
//!
//! One crate, two targets. Built natively with the `ssr` feature it is an Axum
//! server; built for `wasm32` with the `hydrate` feature it is the browser
//! bundle. The `#[server]` functions in [`api`] span both.
//!
//! # Public only where something outside the crate reaches in
//!
//! A module is `pub` here only because `main.rs`, a binary in `src/bin/` or a
//! test in `tests/` uses it; everything else is `pub(crate)`. That is what lets
//! rustc's `dead_code` lint see into the crate: an unused `pub` item in a
//! public module is never reported, and dead code accumulates silently. See
//! "Finding dead code" in `AGENTS.md`.

// Deeply nested Leptos views exceed the default query depth when laying out
// the browser's release-mode hydration futures.
#![recursion_limit = "512"]

pub mod api;
// The factory's server functions, on both targets like `api`.
pub mod app;
pub(crate) mod components;
pub(crate) mod factory_api;

// Taking turns with the model. Carved out of `api`, which was holding both the
// `#[server]` wire and the agent loop; see the module's own note on the seam
// between the two.
#[cfg(feature = "ssr")]
pub(crate) mod turn;

// Both targets: the browser builds the link, the server answers it. See the
// module's own note on what inside it is server-only.
pub mod artifact;

#[cfg(feature = "ssr")]
pub(crate) mod events;
// Work items moving down lines, and the engine that moves them.
#[cfg(feature = "ssr")]
pub(crate) mod factory;
// Pull requests, read through `gh`. Server-only: it spawns a process.
#[cfg(feature = "ssr")]
pub(crate) mod github;
#[cfg(feature = "ssr")]
pub mod llm;
#[cfg(feature = "ssr")]
pub mod mock;
// A network of a plan's own. Server-only and Linux-only: it spawns `unshare`
// and `slirp4netns`, neither of which has any meaning in a browser.
#[cfg(feature = "ssr")]
pub mod namespaces;
#[cfg(feature = "ssr")]
pub mod profile;
#[cfg(feature = "ssr")]
pub mod projects;
#[cfg(feature = "ssr")]
pub(crate) mod review;
#[cfg(feature = "ssr")]
pub(crate) mod scan;
// Restarting into a newer build of the factory's own source.
#[cfg(feature = "ssr")]
pub mod screencast;
#[cfg(feature = "ssr")]
pub mod self_update;
// The well: containers a whole city shares. Server-only, for the same reason
// `namespaces` is -- it spawns `docker`, which has no meaning in a browser.
#[cfg(feature = "ssr")]
pub mod services;
#[cfg(feature = "ssr")]
pub(crate) mod skills;
#[cfg(feature = "ssr")]
pub(crate) mod store;
#[cfg(feature = "ssr")]
pub mod tls;
#[cfg(feature = "ssr")]
pub mod tools;
#[cfg(feature = "ssr")]
pub(crate) mod turns;
// Both targets: the browser builds the socket's address from `terminal::ROUTE`,
// the server answers it -- the same split as `watch`, for the same reason.
pub mod terminal_route {
    /// The path the terminal socket lives at. One shell per socket.
    ///
    /// Here rather than in `terminal` because that module is server-only (it
    /// forks a shell) while the browser still has to know where to connect.
    pub const ROUTE: &str = "/watch/plan/{id}/terminal";
}
#[cfg(feature = "ssr")]
pub mod terminal;
// Both targets: the browser builds the socket's address from `watch::ROUTE`,
// the server answers it. See the module's own note on why the constants cross
// and the handlers do not.
#[cfg(feature = "ssr")]
pub(crate) mod disk;
pub mod watch;
// Text typed and not sent, kept when an outdated tab reloads.
#[cfg(any(test, feature = "hydrate"))]
pub(crate) mod unsent;
#[cfg(feature = "ssr")]
pub(crate) mod windows;
#[cfg(all(test, feature = "ssr"))]
mod windows_tests;
#[cfg(feature = "ssr")]
pub(crate) mod worktree;

/// Entry point for the wasm bundle. Called by the browser once the script loads.
#[cfg(feature = "hydrate")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn hydrate() {
    console_error_panic_hook::set_once();
    leptos::mount::hydrate_body(app::App);
}
