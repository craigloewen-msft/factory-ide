//! What the user can do to a work order, as one bar: the only place on the page
//! that decides it.
//!
//! `factory_core::actions` says what the order offers; this draws it. An action
//! that asks for something opens one panel under the buttons, with its question
//! and nothing else. What the user edits where he reads it -- a review's
//! comments, the answers to feedback -- stays in the packet, which shares it
//! with the bar as [`Drafts`].

use super::andon::{Investigation, Restarts};
use super::order::absorb;
use crate::app::KingdomState;
use crate::components::review_report::{CommentDraft, OutcomePicker};
use crate::unsent::UnsentBox;
use factory_core::actions::{self, Action, ActionKind, ActionRole};
use factory_core::{
    CommentPlan, ItemState, Recommendation, RemedyKind, ReviewComment, ReviewEvent, Verdict,
    WorkItem,
};
use leptos::prelude::*;
use serde::{Deserialize, Serialize};

/// What the packet edits and the bar sends.
#[derive(Clone, Copy)]
pub(crate) struct Drafts {
    pub comments: Memo<Option<CommentDraft>>,
    pub feedback: Memo<Option<ArcRwSignal<Vec<CommentPlan>>>>,
}

/// What the user has filled in and not sent. Each action keeps its own words,
/// so an answer never turns up as the reason for scrapping.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Draft {
    /// The panel that is open. "File comments" is kept by its own draft.
    open: Option<ActionKind>,
    words: Vec<(ActionKind, String)>,
    /// Whether to close the issue or advisory with the reply, once he has said.
    close: Option<bool>,
}

impl Draft {
    /// Whether anything in it would be missed.
    fn is_untouched(&self) -> bool {
        *self
            == Self {
                open: self.open,
                ..Self::default()
            }
    }

    fn words(&self, kind: ActionKind) -> Option<&str> {
        self.words
            .iter()
            .find(|(k, _)| *k == kind)
            .map(|(_, w)| w.as_str())
    }

    fn say(&mut self, kind: ActionKind, words: String) {
        self.words.retain(|(k, _)| *k != kind);
        // Cleared is not unsent, except for the reply the agent drafted.
        if !words.is_empty() || kind == ActionKind::AnswerIssue {
            self.words.push((kind, words));
        }
    }

    /// Forgets what `action`'s own panel shows, and nothing another one does.
    fn discard(&mut self, action: &Action) {
        self.words.retain(|(k, _)| *k != action.kind);
        if action.kind == ActionKind::AnswerIssue {
            self.close = None;
        }
    }
}

/// Everything an action sends to the server.
struct Order {
    id: String,
    words: String,
    close: bool,
    comments: Option<(Vec<ReviewComment>, ReviewEvent)>,
    feedback: Option<Vec<CommentPlan>>,
}

async fn carry_out(kind: ActionKind, order: Order) -> Result<WorkItem, ServerFnError> {
    use crate::factory_api as api;
    let id = order.id;
    // Approved or sent back, the answers are kept as the user left them.
    if let (ActionKind::Accept | ActionKind::Rework, Some(plan)) = (kind, &order.feedback) {
        api::edit_feedback(id.clone(), plan.clone()).await?;
    }
    match kind {
        ActionKind::Stop => api::stop_item(id, None).await,
        ActionKind::Accept => api::qc_verdict(id, Verdict::Accept).await,
        ActionKind::Rework => {
            let verdict = Verdict::Rework { note: order.words };
            api::qc_verdict(id, verdict).await
        }
        ActionKind::Scrap => {
            let verdict = Verdict::Scrap {
                reason: order.words,
            };
            api::qc_verdict(id, verdict).await
        }
        ActionKind::AnswerIssue => api::answer_issue(id, order.words, order.close).await,
        ActionKind::AnswerFeedback => {
            api::answer_feedback(id, order.feedback.unwrap_or_default()).await
        }
        ActionKind::FixFindings => api::fix_findings(id).await,
        ActionKind::FileReview => {
            let (comments, event) = order.comments.unwrap_or_default();
            api::file_review(id, comments, event).await
        }
        ActionKind::SetAside => api::set_aside_item(id).await,
        ActionKind::Remedy(remedy) => api::apply_remedy(id, remedy, order.words).await,
        // A link, which the browser follows by itself.
        ActionKind::OpenOnGithub => api::get_item(id).await,
    }
}

/// What the review `item`'s run filed recommends, if it filed one. Tracked,
/// because an item can arrive before its run does.
pub(crate) fn recommended(state: KingdomState, item: &WorkItem) -> Option<Recommendation> {
    let run = item.run.as_ref()?;
    state
        .kingdom
        .with(|k| Some(k.plan(run)?.pr_review.as_ref()?.recommendation))
}

/// What `item` offers now, redrawn only when that changes.
fn offered(state: KingdomState, item: Memo<Option<WorkItem>>) -> Memo<Vec<Action>> {
    Memo::new(move |_| {
        item.with(|i| {
            i.as_ref()
                .map(|i| actions::actions(i, recommended(state, i)))
                .unwrap_or_default()
        })
    })
}

fn look(action: &Action) -> &'static str {
    match (action.role, action.kind) {
        (ActionRole::Main, _) => "btn primary",
        (_, ActionKind::Stop | ActionKind::Scrap | ActionKind::Remedy(RemedyKind::Scrap)) => {
            "btn danger"
        }
        _ => "btn",
    }
}

/// The actions of one decision. The caller draws a new bar for the next one, so
/// what is typed here is never sent as the answer to another question.
#[component]
pub(crate) fn ActionBar(
    item: Memo<Option<WorkItem>>,
    #[prop(optional)] drafts: Option<Drafts>,
    /// Where the packet is, while the page shows something else in its place.
    #[prop(optional, into)]
    packet_at: Signal<Option<String>>,
) -> impl IntoView {
    let state = expect_context::<KingdomState>();
    let now = item.get_untracked();
    let id = now.as_ref().map(|i| i.id.to_string()).unwrap_or_default();
    let stopped = now
        .as_ref()
        .is_some_and(|i| matches!(i.state, ItemState::Stopped { .. }));
    let url = now
        .as_ref()
        .and_then(|i| i.external.as_ref())
        .map(|e| e.url.clone());
    let noun = now
        .as_ref()
        .and_then(|i| i.answerable())
        .map_or("issue", |e| e.kind().noun());
    let issue = StoredValue::new(now.and_then(|i| i.issue_verdict));
    let id = StoredValue::new(id);

    let offered = offered(state, item);
    let draft = RwSignal::new(Draft::default());
    let comments = move || drafts.and_then(|d| d.comments.get());
    let comments_now = move || drafts.and_then(|d| d.comments.get_untracked());
    // Sends what the user edits in the packet, so not while he cannot see it.
    let out_of_sight = move |kind: ActionKind| {
        let from_packet = match kind {
            ActionKind::FileReview | ActionKind::AnswerFeedback => true,
            ActionKind::Accept => drafts.is_some_and(|d| d.feedback.with(Option::is_some)),
            _ => false,
        };
        packet_at.get().filter(|_| from_packet)
    };
    let open = Memo::new(move |_| {
        let filing = comments().is_some_and(|c| c.filing.get());
        let kind = if filing {
            ActionKind::FileReview
        } else {
            draft.with(|d| d.open)?
        };
        let offered = offered.with(|all| all.iter().any(|a| a.kind == kind));
        (offered && out_of_sight(kind).is_none()).then_some(kind)
    });
    let show = move |kind: Option<ActionKind>| {
        let filing = kind == Some(ActionKind::FileReview);
        if let Some(c) = comments_now() {
            c.filing.set(filing);
        }
        draft.update(|d| d.open = kind.filter(|_| !filing));
    };

    // What was typed for it goes too, or it would hold the tab's reload unseen.
    // Edited comments stay, as the packet's own.
    let cancel = move |action: &Action| {
        show(None);
        draft.update(|d| d.discard(action));
    };

    let words = move |d: &Draft, kind: ActionKind| match d.words(kind) {
        Some(words) => words.to_string(),
        None if kind == ActionKind::AnswerIssue => {
            issue.with_value(|v| v.as_ref().map(|v| v.comment.clone()).unwrap_or_default())
        }
        None => String::new(),
    };
    let close = move |d: &Draft| {
        d.close
            .unwrap_or_else(|| issue.with_value(|v| v.as_ref().is_some_and(|v| v.close)))
    };

    let act = leptos::prelude::Action::new(move |action: &Action| {
        let kind = action.kind;
        let order = draft.with_untracked(|d| Order {
            id: id.get_value(),
            words: words(d, kind),
            close: close(d),
            comments: comments_now().map(|c| untrack(|| (c.chosen(), c.outcome.get()))),
            feedback: drafts
                .and_then(|d| d.feedback.get_untracked())
                .map(|f| f.get_untracked()),
        });
        async move {
            match carry_out(kind, order).await {
                Ok(item) => {
                    state.error.set(None);
                    absorb(state, item);
                }
                Err(e) => state.error.set(Some(e.to_string())),
            }
        }
    });
    let busy = act.pending();

    let buttons = move || {
        offered
            .get()
            .into_iter()
            .map(|action| {
                let class = look(&action);
                let label = action.button();
                let title = action.detail.clone();
                let kind = action.kind;
                if kind == ActionKind::OpenOnGithub {
                    return view! {
                        <a class=class href=url.clone() title=title target="_blank" rel="noopener noreferrer">
                            {label}
                        </a>
                    }
                    .into_any();
                }
                let opens = action.opens_panel();
                if let Some(packet) = out_of_sight(kind).filter(|_| opens) {
                    return view! {
                        <a class=class href=packet title=title on:click=move |_| show(Some(kind))>
                            {label}
                        </a>
                    }
                    .into_any();
                }
                view! {
                    <button
                        class=class
                        title=title
                        aria-expanded=move || opens.then(|| (open.get() == Some(kind)).to_string())
                        disabled=move || busy.get() || out_of_sight(kind).is_some()
                        on:click=move |_| {
                            if !opens {
                                act.dispatch(action.clone());
                            } else if open.get_untracked() == Some(kind) {
                                show(None);
                            } else {
                                show(Some(kind));
                            }
                        }
                    >
                        {label}
                    </button>
                }
                .into_any()
            })
            .collect_view()
    };

    // The one that opens a panel leads to the packet by itself.
    let elsewhere = move || {
        let (label, packet) = offered.get().into_iter().find_map(|a| {
            let packet = out_of_sight(a.kind).filter(|_| !a.opens_panel())?;
            Some((a.label, packet))
        })?;
        Some(view! {
            <p class="small muted">
                {format!("\u{201c}{label}\u{201d} sends the answers on the ")}
                <a href=packet>"Work order tab"</a>
                ". Check them there first."
            </p>
        })
    };

    let panel = move || {
        let kind = open.get()?;
        let action = offered.with_untracked(|all| all.iter().find(|a| a.kind == kind).cloned())?;
        let filing = comments_now().filter(|_| kind == ActionKind::FileReview);
        let cancelled = action.clone();
        let label = action.label.clone();
        let asks = match kind {
            ActionKind::AnswerIssue => Some(format!(
                "Posted on the {noun} as you, with your GitHub login."
            )),
            _ => action.asks.clone(),
        };
        let ready = {
            let filing = filing.clone();
            move || match &filing {
                Some(comments) => comments.can_be_posted(),
                None => draft.with(|d| !words(d, kind).trim().is_empty()),
            }
        };
        let send = {
            let filing = filing.clone();
            move || match &filing {
                Some(comments) => comments.post_label(),
                None if kind != ActionKind::AnswerIssue => label.clone(),
                None if draft.with(close) => "Post comment and close".into(),
                None => "Post comment".into(),
            }
        };
        Some(view! {
            <div class="action-panel">
                {asks.map(|asks| view! { <Words asks=asks kind=kind draft=draft words=Signal::derive(move || draft.with(|d| words(d, kind)))/> })}
                {(kind == ActionKind::AnswerIssue).then(|| view! {
                    <label class="small">
                        <input
                            type="checkbox"
                            prop:checked=move || draft.with(close)
                            on:change=move |ev| draft.update(|d| d.close = Some(event_target_checked(&ev)))
                        />
                        {format!(" Close the {noun}")}
                    </label>
                })}
                {filing.map(|comments| view! {
                    <p class="small muted">
                        "Tick and edit the comments in the packet below. They are posted as one \
                         review in your name, and this order closes."
                    </p>
                    <OutcomePicker comments=comments busy=busy/>
                })}
                <div class="row wrap">
                    <button
                        class="btn primary send"
                        disabled=move || busy.get() || !ready()
                        on:click=move |_| { act.dispatch(action.clone()); }
                    >
                        {send}
                    </button>
                    <button class="btn ghost" on:click=move |_| cancel(&cancelled)>"Cancel"</button>
                </div>
            </div>
        })
    };

    let held = Signal::derive(move || {
        draft.with(|d| {
            if d.is_untouched() {
                return String::new();
            }
            serde_json::to_string(d).unwrap_or_default()
        })
    });
    let put_back = move |held: String| {
        if let Ok(kept) = serde_json::from_str(&held) {
            draft.set(kept);
        }
    };

    view! {
        <div class="action-bar">
            {stopped.then(|| view! {
                <Investigation item=item/>
                <Restarts item=item/>
            })}
            <div class="row wrap action-buttons">{buttons}</div>
            {elsewhere}
            {panel}
            <UnsentBox name=format!("actions-{}", id.get_value()) held=held put_back=put_back/>
        </div>
    }
}

/// The box for the words an action asks for, ready to type in.
#[component]
fn Words(
    asks: String,
    kind: ActionKind,
    draft: RwSignal<Draft>,
    words: Signal<String>,
) -> impl IntoView {
    let field = NodeRef::<leptos::html::Textarea>::new();
    Effect::new(move |_| {
        if let Some(field) = field.get() {
            let _ = field.focus();
        }
    });
    view! {
        <label class="action-words">
            <span class="small">{asks}</span>
            <textarea
                node_ref=field
                data-kept=""
                rows=if kind == ActionKind::AnswerIssue { "6" } else { "3" }
                prop:value=move || words.get()
                on:input=move |ev| draft.update(|d| d.say(kind, event_target_value(&ev)))
            ></textarea>
        </label>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_action_keeps_its_own_words_and_an_open_panel_is_nothing_unsent() {
        let mut draft = Draft {
            open: Some(ActionKind::Rework),
            ..Draft::default()
        };
        assert!(draft.is_untouched());
        draft.say(ActionKind::Rework, "Louder".into());
        draft.say(ActionKind::Rework, "Louder.".into());
        assert_eq!(draft.words(ActionKind::Rework), Some("Louder."));
        assert_eq!(draft.words(ActionKind::Scrap), None);
        let kept = serde_json::to_string(&draft).unwrap();
        assert_eq!(serde_json::from_str::<Draft>(&kept).unwrap(), draft);
        draft.say(ActionKind::Rework, String::new());
        assert!(draft.is_untouched());
        // An emptied reply is not the one the agent drafted.
        draft.say(ActionKind::AnswerIssue, String::new());
        assert_eq!(draft.words(ActionKind::AnswerIssue), Some(""));
    }

    #[test]
    fn cancelling_one_action_leaves_what_the_others_were_told() {
        let action = |kind| Action {
            kind,
            label: String::new(),
            detail: String::new(),
            asks: Some(String::new()),
            role: ActionRole::Other,
        };
        let rework = action(ActionKind::Rework);
        let answer = action(ActionKind::AnswerIssue);
        let scrap = action(ActionKind::Scrap);
        let mut draft = Draft {
            close: Some(true),
            ..Draft::default()
        };
        for a in [&rework, &answer] {
            draft.say(a.kind, "words".into());
        }
        let told = draft.clone();
        draft.say(scrap.kind, "never mind".into());
        draft.discard(&scrap);
        assert_eq!(draft, told);

        draft.discard(&answer);
        assert_eq!((draft.close, draft.words(answer.kind)), (None, None));
        assert_eq!(draft.words(rework.kind), Some("words"));

        let mut draft = told;
        draft.discard(&rework);
        assert_eq!(draft.words(rework.kind), None);
        assert_eq!(draft.words(answer.kind), Some("words"));
        assert_eq!(draft.close, Some(true));
    }
}
