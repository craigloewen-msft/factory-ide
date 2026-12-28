//! The `/watch/plan/{id}` socket: one conversation, watching one plan.
//!
//! The transport. [`crate::events`] decides *what* is published and why;
//! this decides how it reaches a browser.
//!
//! Deliberately one-way. The user's half of the conversation still goes through
//! `#[server]` functions over ordinary HTTP, because those are typed end to end
//! and a socket message is not -- hand-rolling a request/response protocol over
//! this socket would throw away the main reason this project is Rust on both
//! ends. The socket exists for what HTTP cannot do: let the server speak first.
//!
//! # What is where
//!
//! The two [`ROUTE`] constants compile into **both** targets and the handlers
//! into the server only, for the reason `artifact.rs` does the same: the browser
//! is what builds the address and the server is what answers it, and two copies
//! of a path string is how those come to disagree. The failure mode is a socket
//! that silently never connects.

#[cfg(feature = "ssr")]
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
#[cfg(feature = "ssr")]
use axum::extract::Path;
#[cfg(feature = "ssr")]
use axum::response::Response;
#[cfg(feature = "ssr")]
use factory_core::PlanId;
#[cfg(feature = "ssr")]
use tokio::sync::broadcast::error::RecvError;

/// The path the conversation connects to. One plan per socket.
pub const ROUTE: &str = "/watch/plan/{id}";

/// The path the rail connects to. One socket, every plan.
///
/// The counterpart to [`ROUTE`] and deliberately not keyed by anything: its job
/// is to carry news of plans whose conversations are *closed*, which is precisely
/// what a per-plan socket cannot do. See [`crate::events`] for why this one
/// carries a digest rather than a plan.
pub const KINGDOM_ROUTE: &str = "/watch/kingdom";

#[cfg(feature = "ssr")]
pub async fn upgrade(ws: WebSocketUpgrade, Path(id): Path<String>) -> Response {
    ws.on_upgrade(move |socket| watch(socket, PlanId::new(id)))
}

#[cfg(feature = "ssr")]
async fn watch(mut socket: WebSocket, id: PlanId) {
    'connected: loop {
        let (mut updates, plans) = crate::events::watch_snapshot(&id);
        for plan in plans {
            if send(&mut socket, &plan).await.is_err() {
                break 'connected;
            }
        }

        loop {
            tokio::select! {
                heard = updates.recv() => match heard {
                    Ok(plan) => {
                        if send(&mut socket, &plan).await.is_err() {
                            break 'connected;
                        }
                    }
                    // A parent update cannot replace a missed subagent. Resume
                    // from a new snapshot, discarding the stale queue.
                    Err(RecvError::Lagged(_)) => continue 'connected,
                    Err(RecvError::Closed) => break 'connected,
                },

                // Drive the read half for Close and ping/pong even when idle.
                from_browser = socket.recv() => match from_browser {
                    Some(Ok(_)) => continue,
                    _ => break 'connected,
                },
            }
        }
    }

    crate::events::forget_if_unwatched(&id);
}

#[cfg(feature = "ssr")]
async fn send(socket: &mut WebSocket, plan: &factory_core::Plan) -> Result<(), ()> {
    // A plan that will not serialise is a bug in the domain type, not something
    // the user can act on, so it closes this socket rather than poisoning the
    // stream with a message the conversation cannot parse.
    let Ok(json) = serde_json::to_string(plan) else {
        return Err(());
    };
    socket
        .send(Message::Text(json.into()))
        .await
        .map_err(|_| ())
}

/// The rail's socket: every plan in the kingdom, as little as will do.
///
/// Shaped exactly like [`watch`] above and for the same reasons -- subscribe
/// before the snapshot, drive the read half, whole messages with nothing to
/// reconcile -- with one difference worth stating. **Every message is a list**,
/// including the single-plan updates. There is therefore no message kind to tag
/// and no branch on the receiving side: the opening snapshot and an update are
/// the same shape, and a rail that reconnects simply receives a longer one.
#[cfg(feature = "ssr")]
pub async fn upgrade_kingdom(ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(watch_kingdom)
}

#[cfg(feature = "ssr")]
async fn watch_kingdom(mut socket: WebSocket) {
    // Before the snapshot, so a plan that moves between the two is queued
    // rather than missed. Same window, same reasoning as `watch`.
    let mut pulses = crate::events::subscribe_to_pulses();

    let build = factory_core::ServerBuild {
        build: crate::self_update::running_build(),
    };
    let Ok(build) = serde_json::to_string(&build) else {
        return;
    };
    if socket.send(Message::Text(build.into())).await.is_err() {
        return;
    }

    // What makes reconnection free here too: the rail is handed every plan's
    // state as its first message and is immediately correct, with nothing to
    // replay.
    //
    // Built under the lock rather than from a copy of the kingdom, which would
    // copy every plan's whole log for each tab that connects.
    let opening: Vec<factory_core::PlanPulse> = crate::api::lock()
        .map(|kingdom| {
            kingdom
                .plans
                .iter()
                .filter(|p| !p.is_subagent())
                .map(factory_core::Plan::pulse)
                .collect()
        })
        .unwrap_or_default();

    if send_pulses(&mut socket, &opening).await.is_err() {
        return;
    }

    loop {
        tokio::select! {
            heard = pulses.recv() => match heard {
                Ok(pulse) => {
                    if send_pulses(&mut socket, std::slice::from_ref(&pulse)).await.is_err() {
                        break;
                    }
                }
                // A pulse replaces the complete digest of the plan it names.
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            },

            // Nothing is expected from the browser, but the read half still has
            // to be driven -- it is what delivers Close. See `watch`.
            from_browser = socket.recv() => match from_browser {
                Some(Ok(_)) => continue,
                _ => break,
            },
        }
    }
}

#[cfg(feature = "ssr")]
async fn send_pulses(socket: &mut WebSocket, pulses: &[factory_core::PlanPulse]) -> Result<(), ()> {
    let Ok(json) = serde_json::to_string(pulses) else {
        return Err(());
    };
    socket
        .send(Message::Text(json.into()))
        .await
        .map_err(|_| ())
}

#[cfg(all(test, feature = "ssr"))]
mod tests {
    use super::*;
    use factory_core::{CityId, Entry, Isolation, Kingdom, ModelChoice, Plan, ToolCall, Workspace};
    use futures_util::StreamExt;
    use std::time::Duration;

    type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    fn test_parent(id: &str) -> Plan {
        Plan::opened(
            PlanId::new(id),
            CityId::new("city"),
            "Check the page",
            &ModelChoice::new("mock", None),
            Workspace::in_place("/tmp/city"),
            Isolation::Shared,
        )
    }

    async fn connect(id: &PlanId) -> (tokio::task::JoinHandle<()>, Client) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/watch/plan/{}", listener.local_addr().unwrap(), id);
        let app = axum::Router::new().route(ROUTE, axum::routing::get(upgrade));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        (server, socket)
    }

    async fn next_plan(socket: &mut Client) -> Plan {
        let frame = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("missing plan update")
            .unwrap()
            .unwrap();
        serde_json::from_str(frame.to_text().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn a_slow_watcher_recovers_only_its_own_subagents_and_resumes_live_updates() {
        let _gate = crate::api::tests::GLOBAL_KINGDOM.lock().await;
        let mut parent = test_parent("watch-lag-parent");
        crate::api::lock().unwrap().insert(parent.clone());
        let (server, mut socket) = connect(&parent.id).await;
        assert_eq!(next_plan(&mut socket).await.id, parent.id);

        let first = Plan::spawned(PlanId::new("watch-lag-first"), &parent, "browser", "First");
        let mut second = Plan::spawned(
            PlanId::new("watch-lag-second"),
            &parent,
            "browser",
            "Second",
        );
        let mut helper = Plan::spawned(PlanId::new("watch-lag-helper"), &parent, "helper", "Done");
        helper.status = factory_core::PlanStatus::AwaitingReview;
        let other = Plan::spawned(
            PlanId::new("watch-lag-other"),
            &test_parent("elsewhere"),
            "browser",
            "Other",
        );
        {
            // No await on this single-thread runtime until the queue has
            // overflowed and only parent updates remain in it.
            let mut state = crate::api::lock().unwrap();
            for p in [&first, &other, &second, &helper] {
                state.insert(p.clone());
                crate::events::publish_within(p, None);
            }
            for n in 0..64 {
                parent.working_on = Some(n.to_string());
                crate::events::publish_within(&parent, None);
            }
            state.insert(parent.clone());
        }
        assert_eq!(next_plan(&mut socket).await.working_on, parent.working_on);
        for p in [&first, &second, &helper] {
            let got = next_plan(&mut socket).await;
            assert_eq!(got.id, p.id);
            assert_eq!(got.status, p.status);
        }
        second.working_on = Some("Reading the page".into());
        crate::events::publish(&second);
        let live = next_plan(&mut socket).await;
        assert_eq!(live.id, second.id);
        assert_eq!(live.working_on, second.working_on);
        server.abort();
        crate::api::lock()
            .unwrap()
            .plans
            .retain(|p| !p.id.to_string().starts_with("watch-lag-"));
    }

    #[tokio::test]
    async fn reopening_a_plan_links_an_already_running_browser_test() {
        let _gate = crate::api::tests::GLOBAL_KINGDOM.lock().await;
        let mut parent = test_parent("watch-browser-parent");
        let mut client = Kingdom::unopened();
        client.insert(parent.clone());

        // The test started while the user was looking elsewhere. It won't
        // publish another update during this test to repair a missing link.
        let task = "Check the title at http://localhost:3000";
        parent.begin_tool_call(ToolCall::started(
            "call-browser",
            "browser_test",
            serde_json::json!({"tasks": [{"task": task}]}),
        ));
        let child = Plan::spawned(
            PlanId::new("watch-browser-child"),
            &parent,
            "call-browser",
            task,
        );
        {
            let mut server = crate::api::lock().unwrap();
            server.insert(parent.clone());
            server.insert(child.clone());
        }

        let (server, mut socket) = connect(&parent.id).await;

        // A live parent update sent after the first frame marks the end of
        // the opening snapshot, without guessing how long to wait for a child.
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut first = true;
            loop {
                let frame = socket.next().await.unwrap().unwrap();
                let plan: Plan = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                if first {
                    assert_eq!(plan.id, parent.id);
                    assert!(matches!(plan.transcript.last(), Some(Entry::Tool(call)) if call.in_flight()));
                    parent.working_on = Some("after opening".into());
                    crate::events::publish(&parent);
                    first = false;
                } else if plan.id == parent.id && plan.working_on == parent.working_on {
                    break;
                }
                client.insert(plan);
            }
        }).await.expect("the live parent update should arrive");
        server.abort();
        crate::api::lock()
            .unwrap()
            .plans
            .retain(|p| p.id != parent.id && p.id != child.id);

        // This is the lookup that chooses a link over the grey “sending…” row.
        assert_eq!(
            client
                .subagents_of(&parent.id, "call-browser")
                .next()
                .map(|p| &p.id),
            Some(&child.id),
            "the opening snapshot must supply the running browser test's link target"
        );
    }
}
