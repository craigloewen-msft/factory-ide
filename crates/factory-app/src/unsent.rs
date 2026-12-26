//! Text typed into the page and not sent, kept across a reload.
//!
//! A tab whose server restarted into a newer build has to reload, and every
//! text box is a signal somewhere that a reload empties. So the boxes are
//! written to the tab's session storage as the page goes, and filled in again
//! as each one comes back.
//!
//! A text box counts once the user has edited it. What he ticks or picks is
//! not in a text box, so a form that waits for a button puts it in an
//! [`UnsentBox`].

use leptos::prelude::*;
#[cfg(any(test, feature = "hydrate"))]
use serde::{Deserialize, Serialize};

/// Choices not sent yet, in a text box of their own out of sight, which is
/// kept and filled in again like the ones the user types in.
///
/// A box whose text is in here as well says `data-kept`, so that it is not
/// kept twice.
#[component]
pub(crate) fn UnsentBox(
    /// Tells it from the others on the page.
    #[prop(into)]
    name: String,
    /// The choices as text. Empty when there is nothing to send.
    #[prop(into)]
    held: Signal<String>,
    /// Puts the choices back. Text it cannot use is to be ignored.
    #[prop(into)]
    put_back: Callback<String>,
) -> impl IntoView {
    view! {
        <input
            type="text"
            name=name
            data-unsent=""
            hidden
            prop:value=move || held.get()
            on:input=move |ev| {
                put_back.run(event_target_value(&ev));
                // Refused text would otherwise stay, and look unsent.
                #[cfg(feature = "hydrate")]
                event_target::<web_sys::HtmlInputElement>(&ev).set_value(&held.get_untracked());
            }
        />
    }
}

/// Runs a read the page makes by itself, on a timer or as an agent works,
/// without it holding the reload. Such a read costs nothing to cut off, and
/// while the server is slow the next one starts before the last is answered,
/// so a tab that waited for them would never reload.
pub(crate) async fn in_background<T>(read: impl std::future::Future<Output = T>) -> T {
    let mut read = std::pin::pin!(read);
    std::future::poll_fn(|cx| {
        #[cfg(feature = "hydrate")]
        let _uncounted = browser::Uncounted::begin();
        read.as_mut().poll(cx)
    })
    .await
}

/// The text boxes of one page.
#[cfg(any(test, feature = "hydrate"))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Kept {
    /// The path it was typed on. The same box on another page is another box.
    page: String,
    /// What each box is known by, and what it held.
    boxes: Vec<(String, String)>,
}

/// What tells one text box from another.
#[cfg(any(test, feature = "hydrate"))]
#[derive(Debug, Clone, Default)]
struct Kind {
    /// `TEXTAREA` or `INPUT`.
    node: String,
    /// The `type` of an input.
    input: String,
    class: String,
    name: String,
    /// Whether it is an [`UnsentBox`].
    choices: bool,
}

#[cfg(any(test, feature = "hydrate"))]
impl Kind {
    fn now(&self) -> String {
        format!("{}.{}.{}", self.node, self.class, self.name)
    }

    /// The same box to the builds that did not look at names, if they kept it.
    /// A tab of theirs reloads into this one, so what they stored is still
    /// read. It has one dot fewer, so it is never taken for a key of today's.
    fn before_names(&self) -> Option<String> {
        if self.choices {
            return (self.name == ORDER_PICKS).then(|| "INPUT.picks".to_string());
        }
        (self.input != "number").then(|| format!("{}.{}", self.node, self.class))
    }
}

/// The [`UnsentBox`] beside a new order, the only one with an older name.
pub(crate) const ORDER_PICKS: &str = "order-picks";

/// [`keys`] as the builds that did not look at names made them.
#[cfg(any(test, feature = "hydrate"))]
fn keys_before_names(kinds: &[Kind]) -> Vec<Option<String>> {
    let old: Vec<Option<String>> = kinds.iter().map(Kind::before_names).collect();
    let mut numbered = keys(&old.iter().flatten().cloned().collect::<Vec<_>>()).into_iter();
    old.into_iter()
        .map(|kind| kind.and_then(|_| numbered.next()))
        .collect()
}

/// What each box on a page is known by: its kind, and which of that kind it
/// is, since most boxes have no id.
#[cfg(any(test, feature = "hydrate"))]
fn keys(kinds: &[String]) -> Vec<String> {
    kinds
        .iter()
        .enumerate()
        .map(|(i, kind)| {
            let before = kinds[..i].iter().filter(|k| *k == kind).count();
            format!("{kind}#{before}")
        })
        .collect()
}

#[cfg(feature = "hydrate")]
pub(crate) use browser::{any, idle_ms, keep_on_leaving, look_again, start};

#[cfg(feature = "hydrate")]
mod browser {
    use super::{keys, keys_before_names, Kept, Kind};
    use std::cell::{Cell, RefCell};
    use wasm_bindgen::closure::Closure;
    use wasm_bindgen::{JsCast, JsValue};

    const STORED: &str = "factory.unsent";
    /// The boxes the user can lose something from. A terminal's is its own: the
    /// shell behind it went with the server.
    const BOXES: &str = "textarea:not(.xterm-helper-textarea), input[type=text], \
        input[type=number], input:not([type])";
    /// Set on a box: what it held before the user's first edit, and that he
    /// has edited it.
    const WAS: &str = "factoryWas";
    const EDITED: &str = "factoryEdited";
    const LOOK_EVERY_MS: i32 = 250;
    /// Less than the screens that poll leave between two calls.
    const READING_MS: i32 = 200;
    /// How many looks after filling a box it is filled again if found empty:
    /// a box still being hydrated is reset by its signal.
    const SETTLE: u8 = 8;

    thread_local! {
        /// When the user last pressed a key or clicked.
        static LAST_USED: Cell<Option<f64>> = const { Cell::new(None) };
        /// Calls to the server that it has not answered.
        static IN_FLIGHT: Cell<usize> = const { Cell::new(0) };
        /// Whether the code running now is a read [`super::in_background`].
        static UNCOUNTED: Cell<bool> = const { Cell::new(false) };
        /// Kept from the page before this one, and not back in a box yet.
        static PENDING: RefCell<Option<Kept>> = const { RefCell::new(None) };
    }

    /// While it lives, calls to the server are not counted.
    pub(super) struct Uncounted(bool);

    impl Uncounted {
        pub(super) fn begin() -> Self {
            Self(UNCOUNTED.replace(true))
        }
    }

    impl Drop for Uncounted {
        fn drop(&mut self) {
            UNCOUNTED.set(self.0);
        }
    }

    struct TextBox {
        key: String,
        /// See [`Kind::before_names`].
        old_key: Option<String>,
        node: web_sys::Node,
    }

    impl TextBox {
        fn is(&self, key: &str) -> bool {
            self.key == key || self.old_key.as_deref() == Some(key)
        }

        fn read(node: &web_sys::Node, name: &str) -> String {
            js_sys::Reflect::get(node, &name.into())
                .ok()
                .and_then(|v| v.as_string())
                .unwrap_or_default()
        }

        fn value(&self) -> String {
            Self::read(&self.node, "value")
        }

        fn flag(node: &web_sys::Node, name: &str) -> bool {
            js_sys::Reflect::get(node, &name.into()).is_ok_and(|v| v.is_truthy())
        }

        /// Notes what the box holds, while the user has not edited it.
        fn about_to_edit(node: &web_sys::Node) {
            if !Self::flag(node, EDITED) {
                let held = JsValue::from_str(&Self::read(node, "value"));
                let _ = js_sys::Reflect::set(node, &WAS.into(), &held);
            }
        }

        fn edited(node: &web_sys::Node) {
            let _ = js_sys::Reflect::set(node, &EDITED.into(), &JsValue::TRUE);
        }

        fn has(node: &web_sys::Node, attribute: &str) -> bool {
            node.dyn_ref::<web_sys::Element>()
                .is_some_and(|e| e.has_attribute(attribute))
        }

        fn unsent(&self) -> bool {
            // Its text is in an [`super::UnsentBox`] as well.
            if Self::has(&self.node, "data-kept") {
                return false;
            }
            let value = self.value();
            if Self::has(&self.node, "data-unsent") {
                return !value.is_empty();
            }
            let was = Self::read(&self.node, WAS);
            Self::flag(&self.node, EDITED)
                && value != was
                && !(value.trim().is_empty() && was.trim().is_empty())
        }

        /// Fills the box as typing would, so the signal behind it hears.
        fn fill(&self, text: &str) {
            Self::about_to_edit(&self.node);
            Self::edited(&self.node);
            let _ = js_sys::Reflect::set(&self.node, &"value".into(), &JsValue::from_str(text));
            let init = web_sys::EventInit::new();
            init.set_bubbles(true);
            if let Ok(event) = web_sys::Event::new_with_event_init_dict("input", &init) {
                let _ = self.node.dispatch_event(&event);
            }
        }
    }

    fn on_page() -> Vec<TextBox> {
        let Some(found) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.query_selector_all(BOXES).ok())
        else {
            return Vec::new();
        };
        let nodes: Vec<web_sys::Node> = (0..found.length()).filter_map(|i| found.item(i)).collect();
        let kinds: Vec<Kind> = nodes
            .iter()
            .map(|n| Kind {
                node: n.node_name(),
                input: TextBox::read(n, "type"),
                class: TextBox::read(n, "className"),
                name: TextBox::read(n, "name"),
                choices: TextBox::has(n, "data-unsent"),
            })
            .collect();
        keys(&kinds.iter().map(Kind::now).collect::<Vec<_>>())
            .into_iter()
            .zip(keys_before_names(&kinds))
            .zip(nodes)
            .map(|((key, old_key), node)| TextBox { key, old_key, node })
            .collect()
    }

    fn page() -> String {
        web_sys::window()
            .and_then(|w| w.location().pathname().ok())
            .unwrap_or_default()
    }

    fn storage() -> Option<web_sys::Storage> {
        web_sys::window()?.session_storage().ok().flatten()
    }

    fn store(kept: &Kept) {
        let Some(storage) = storage() else { return };
        if kept.boxes.is_empty() {
            let _ = storage.remove_item(STORED);
        } else if let Ok(json) = serde_json::to_string(kept) {
            let _ = storage.set_item(STORED, &json);
        }
    }

    /// Whether the page holds something the user has not sent, or the server
    /// has not answered yet. A page that goes cancels the calls it is waiting
    /// for, and most boxes are emptied as their text is sent.
    pub(crate) fn any() -> bool {
        IN_FLIGHT.get() > 0 || on_page().iter().any(TextBox::unsent)
    }

    /// Counts the calls to the server. Every server function goes through the
    /// page's `fetch`, so that is where they are counted: one that nobody
    /// remembered to count would be cut off. Only [`super::in_background`]
    /// leaves one out.
    fn count_calls() {
        let page = js_sys::global();
        let Some(fetch) = js_sys::Reflect::get(&page, &"fetch".into())
            .ok()
            .and_then(|f| f.dyn_into::<js_sys::Function>().ok())
        else {
            return;
        };
        // The page still has to read the answer, and may call again over it: a
        // message is said first and the agent asked next.
        let answered = Closure::<dyn FnMut(JsValue)>::new(|_| {
            look_again(READING_MS, || {
                IN_FLIGHT.set(IN_FLIGHT.get().saturating_sub(1));
                false
            });
        });
        let counted = Closure::<dyn FnMut(JsValue, JsValue) -> Result<JsValue, JsValue>>::new({
            let page = page.clone();
            move |what: JsValue, how: JsValue| {
                let answer = fetch.call2(&page, &what, &how)?;
                if UNCOUNTED.get() {
                    return Ok(answer);
                }
                if let Some(promise) = answer.dyn_ref::<js_sys::Promise>() {
                    IN_FLIGHT.set(IN_FLIGHT.get() + 1);
                    let _ = promise.then2(&answered, &answered);
                }
                Ok(answer)
            }
        });
        let _ = js_sys::Reflect::set(&page, &"fetch".into(), counted.as_ref());
        // Called as long as the page lives.
        counted.forget();
    }

    /// How long ago the user last pressed a key or clicked, if he has.
    pub(crate) fn idle_ms() -> Option<f64> {
        LAST_USED.get().map(|at| js_sys::Date::now() - at)
    }

    /// Called once, as the page comes up.
    pub(crate) fn start() {
        fn listen(name: &str, mut hear: impl FnMut(web_sys::Event) + 'static) {
            let Some(document) = web_sys::window().and_then(|w| w.document()) else {
                return;
            };
            let hear = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev| hear(ev));
            // Capturing, so a box that stops the event is heard too.
            let _ = document.add_event_listener_with_callback_and_bool(
                name,
                hear.as_ref().unchecked_ref(),
                true,
            );
            // Listens as long as the page lives.
            hear.forget();
        }
        fn node(ev: &web_sys::Event) -> Option<web_sys::Node> {
            ev.target()?.dyn_into().ok()
        }
        for name in ["focusin", "beforeinput"] {
            listen(name, |ev| {
                if let Some(node) = node(&ev) {
                    TextBox::about_to_edit(&node);
                }
            });
        }
        listen("input", |ev| {
            if let Some(node) = node(&ev) {
                TextBox::edited(&node);
            }
        });
        for name in ["keydown", "pointerdown"] {
            listen(name, |_| LAST_USED.set(Some(js_sys::Date::now())));
        }
        count_calls();
        restore();
    }

    /// From now on, keeps what is unsent when the page goes, however it goes:
    /// the Reload button or the browser's own.
    pub(crate) fn keep_on_leaving() {
        let Some(window) = web_sys::window() else {
            return;
        };
        let keep = Closure::<dyn FnMut()>::new(|| {
            let page = page();
            let on_page = on_page();
            let mut boxes: Vec<(String, String)> = on_page
                .iter()
                .filter(|b| b.unsent())
                .map(|b| (b.key.clone(), b.value()))
                .collect();
            // What the last reload kept for a box that has not come up yet.
            PENDING.with_borrow(|pending| {
                if let Some(pending) = pending.as_ref().filter(|p| p.page == page) {
                    let missing = |key: &String| !on_page.iter().any(|b| b.is(key));
                    boxes.extend(pending.boxes.iter().filter(|(k, _)| missing(k)).cloned());
                }
            });
            if !boxes.is_empty() {
                store(&Kept { page, boxes });
            }
        });
        let _ = window.add_event_listener_with_callback("pagehide", keep.as_ref().unchecked_ref());
        // The page is on its way out; the listener lives as long as it does.
        keep.forget();
    }

    /// Fills the boxes of the last page in again. A box that is not there yet
    /// -- its data is loading, or it is behind a button -- is filled when it
    /// appears.
    fn restore() {
        let kept = storage()
            .and_then(|s| s.get_item(STORED).ok().flatten())
            .and_then(|json| serde_json::from_str::<Kept>(&json).ok());
        let Some(mut kept) = kept else { return };
        PENDING.set(Some(kept.clone()));
        let mut settling: Vec<(String, String, u8)> = Vec::new();
        let look = move || {
            if page() == kept.page {
                let boxes = on_page();
                settling.retain_mut(|(key, text, left)| {
                    if let Some(b) = boxes.iter().find(|b| b.is(key)) {
                        if b.value().is_empty() {
                            b.fill(text);
                        }
                    }
                    *left -= 1;
                    *left > 0
                });
                let before = kept.boxes.len();
                kept.boxes.retain(|(key, text)| {
                    let Some(b) = boxes.iter().find(|b| b.is(key)) else {
                        return true;
                    };
                    b.fill(text);
                    settling.push((key.clone(), text.clone(), SETTLE));
                    false
                });
                if kept.boxes.len() != before {
                    store(&kept);
                    PENDING.set(Some(kept.clone()));
                }
            }
            !kept.boxes.is_empty() || !settling.is_empty()
        };
        look_again(LOOK_EVERY_MS, look);
    }

    /// Calls `look` every `ms` until it returns false.
    pub(crate) fn look_again(ms: i32, mut look: impl FnMut() -> bool + 'static) {
        let Some(window) = web_sys::window() else {
            return;
        };
        let again = Closure::once_into_js(move || {
            if look() {
                look_again(ms, look);
            }
        });
        let _ =
            window.set_timeout_with_callback_and_timeout_and_arguments_0(again.unchecked_ref(), ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boxes_of_one_kind_are_told_apart_by_their_order() {
        let kinds = ["A.reply", "A.note", "A.reply"].map(String::from);
        assert_eq!(keys(&kinds), ["A.reply#0", "A.note#0", "A.reply#1"]);
    }

    /// The update that brought names in reloads tabs of the build before it.
    #[test]
    fn a_box_is_still_found_by_the_key_it_had_before_names() {
        let area = |class: &str, name: &str| Kind {
            node: "TEXTAREA".into(),
            input: "textarea".into(),
            class: class.into(),
            name: name.into(),
            choices: false,
        };
        let input = |kind: &str, name: &str, choices| Kind {
            node: "INPUT".into(),
            input: kind.into(),
            name: name.into(),
            choices,
            ..Default::default()
        };
        let page = [
            area("", ""),
            input("text", ORDER_PICKS, true),
            area("mono", "bug-fix"),
            input("text", "settings-bug-fix", true),
            input("number", "", false),
            input("text", "", false),
            area("mono", "feature"),
        ];
        let old = keys_before_names(&page);
        let old: Vec<Option<&str>> = old.iter().map(Option::as_deref).collect();
        assert_eq!(
            old,
            [
                Some("TEXTAREA.#0"),
                Some("INPUT.picks#0"),
                Some("TEXTAREA.mono#0"),
                None,
                None,
                Some("INPUT.#0"),
                Some("TEXTAREA.mono#1"),
            ]
        );
        let now = keys(&page.iter().map(Kind::now).collect::<Vec<_>>());
        assert_eq!(now[0], "TEXTAREA..#0");
        assert!(
            now.iter().all(|k| !old.contains(&Some(k))),
            "a key of one kind was taken for the other: {now:?}"
        );
    }

    #[test]
    fn what_was_kept_reads_back_the_same() {
        let kept = Kept {
            page: "/floor".into(),
            boxes: vec![("A.note#0".into(), "two\n\"lines\"".into())],
        };
        let json = serde_json::to_string(&kept).unwrap();
        assert_eq!(serde_json::from_str::<Kept>(&json).unwrap(), kept);
    }
}
