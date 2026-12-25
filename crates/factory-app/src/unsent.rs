//! Text typed into the page and not sent, kept across a reload.
//!
//! A tab whose server restarted into a newer build has to reload, and every
//! text box is a signal somewhere that a reload empties. So the boxes are
//! written to the tab's session storage as the page goes, and filled in again
//! as each one comes back.

use serde::{Deserialize, Serialize};

/// The text boxes of one page.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Kept {
    /// The path it was typed on. The same box on another page is another box.
    page: String,
    /// What each box is known by, and what it held.
    boxes: Vec<(String, String)>,
}

/// What each box on a page is known by: its kind, and which of that kind it
/// is, since most boxes have no id.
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
pub(crate) use browser::{any, keep_on_leaving, restore};

#[cfg(feature = "hydrate")]
mod browser {
    use super::{keys, Kept};
    use wasm_bindgen::closure::Closure;
    use wasm_bindgen::{JsCast, JsValue};

    const STORED: &str = "factory.unsent";
    const LOOK_EVERY_MS: i32 = 250;
    /// How many looks after filling a box it is filled again if found empty:
    /// a box still being hydrated is reset by its signal.
    const SETTLE: u8 = 8;

    struct TextBox {
        key: String,
        node: web_sys::Node,
    }

    impl TextBox {
        fn read(node: &web_sys::Node, name: &str) -> String {
            js_sys::Reflect::get(node, &name.into())
                .ok()
                .and_then(|v| v.as_string())
                .unwrap_or_default()
        }

        fn value(&self) -> String {
            Self::read(&self.node, "value")
        }

        fn typed(&self) -> bool {
            let value = self.value();
            !value.trim().is_empty() && value != Self::read(&self.node, "defaultValue")
        }

        /// Fills the box as typing would, so the signal behind it hears.
        fn fill(&self, text: &str) {
            let _ = js_sys::Reflect::set(&self.node, &"value".into(), &JsValue::from_str(text));
            let init = web_sys::EventInit::new();
            init.set_bubbles(true);
            if let Ok(event) = web_sys::Event::new_with_event_init_dict("input", &init) {
                let _ = self.node.dispatch_event(&event);
            }
        }
    }

    fn on_page() -> Vec<TextBox> {
        let Some(found) = web_sys::window().and_then(|w| w.document()).and_then(|d| {
            d.query_selector_all("textarea, input[type=text], input:not([type])")
                .ok()
        }) else {
            return Vec::new();
        };
        let nodes: Vec<web_sys::Node> = (0..found.length()).filter_map(|i| found.item(i)).collect();
        let kinds: Vec<String> = nodes
            .iter()
            .map(|n| format!("{}.{}", n.node_name(), TextBox::read(n, "className")))
            .collect();
        keys(&kinds)
            .into_iter()
            .zip(nodes)
            .map(|(key, node)| TextBox { key, node })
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

    /// Whether a text box on the page holds something the user typed.
    pub(crate) fn any() -> bool {
        on_page().iter().any(TextBox::typed)
    }

    /// From now on, keeps what is typed when the page goes, however it goes:
    /// the Reload button or the browser's own.
    pub(crate) fn keep_on_leaving() {
        let Some(window) = web_sys::window() else {
            return;
        };
        let keep = Closure::<dyn FnMut()>::new(|| {
            store(&Kept {
                page: page(),
                boxes: on_page()
                    .into_iter()
                    .filter(TextBox::typed)
                    .map(|b| (b.key.clone(), b.value()))
                    .collect(),
            });
        });
        let _ = window.add_event_listener_with_callback("pagehide", keep.as_ref().unchecked_ref());
        // The page is on its way out; the listener lives as long as it does.
        keep.forget();
    }

    /// Fills the boxes of the last page in again. A box that is not there yet
    /// -- its data is loading, or it is behind a button -- is filled when it
    /// appears.
    pub(crate) fn restore() {
        let kept = storage()
            .and_then(|s| s.get_item(STORED).ok().flatten())
            .and_then(|json| serde_json::from_str::<Kept>(&json).ok());
        let Some(mut kept) = kept else { return };
        let mut settling: Vec<(String, String, u8)> = Vec::new();
        let look = move || {
            if page() == kept.page {
                let boxes = on_page();
                settling.retain_mut(|(key, text, left)| {
                    if let Some(b) = boxes.iter().find(|b| b.key == *key) {
                        if b.value().is_empty() {
                            b.fill(text);
                        }
                    }
                    *left -= 1;
                    *left > 0
                });
                let before = kept.boxes.len();
                kept.boxes.retain(|(key, text)| {
                    let Some(b) = boxes.iter().find(|b| b.key == *key) else {
                        return true;
                    };
                    b.fill(text);
                    settling.push((key.clone(), text.clone(), SETTLE));
                    false
                });
                if kept.boxes.len() != before {
                    store(&kept);
                }
            }
            !kept.boxes.is_empty() || !settling.is_empty()
        };
        look_again(look);
    }

    /// Calls `look` every so often until it returns false.
    fn look_again(mut look: impl FnMut() -> bool + 'static) {
        let Some(window) = web_sys::window() else {
            return;
        };
        let again = Closure::once_into_js(move || {
            if look() {
                look_again(look);
            }
        });
        let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(
            again.unchecked_ref(),
            LOOK_EVERY_MS,
        );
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
