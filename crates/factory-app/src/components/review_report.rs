//! The agent's findings on a pull request, as the user reads them.
//!
//! The sibling of [`super::ProposalCard`] and deliberately not a variant of it:
//! a proposal asks for authority and ends in "Start with this", and nothing
//! here grants anything. The user can act on findings two ways: himself, on
//! GitHub, or by asking for a fix -- which opens a *new* plan that has to earn
//! its authority the ordinary way, with a proposal he approves. The review
//! itself never gains any.
//!
//! Like the proposal card, **nothing here talks to the server**. Asking a
//! follow-up is the conversation's composer and closing the review is its Done
//! picker, both owned by `ConversationBody`, which passes its [`ReviewControls`].
//! On a work order there are none: its action bar decides it, and shares the
//! [`CommentDraft`] this card edits.
//!
//! "File comments" brings up an editor: one row per comment the agent
//! suggested, each with a checkbox and its text open to edit.

use crate::components::when::When;
use crate::components::Prose;
use crate::unsent::UnsentBox;
use factory_core::{
    comments_to_file, Discussion, PullRequestRef, PullRequestReview, ReviewComment, ReviewEvent,
    ReviewThread, ThreadComment,
};
use leptos::prelude::*;

/// The comments the user is about to file for a review, as he has edited them.
/// Shared by reference, so it outlives whichever view drops it first.
#[derive(Clone, PartialEq)]
pub(crate) struct CommentDraft {
    /// Whether the editor is up.
    pub filing: ArcRwSignal<bool>,
    pub outcome: ArcRwSignal<ReviewEvent>,
    rows: Vec<CommentRow>,
}

#[derive(Clone, PartialEq)]
struct CommentRow {
    ticked: ArcRwSignal<bool>,
    text: ArcRwSignal<String>,
    /// As the agent wrote it.
    comment: ReviewComment,
}

impl CommentDraft {
    pub fn new(review: &PullRequestReview) -> Self {
        Self {
            filing: ArcRwSignal::new(false),
            outcome: ArcRwSignal::new(ReviewEvent::Comment),
            rows: comments_to_file(review)
                .into_iter()
                .map(|comment| CommentRow {
                    ticked: ArcRwSignal::new(true),
                    text: ArcRwSignal::new(comment.body.clone()),
                    comment,
                })
                .collect(),
        }
    }

    /// The comments to post.
    pub fn chosen(&self) -> Vec<ReviewComment> {
        self.rows
            .iter()
            .filter(|r| r.ticked.get() && !r.text.with(|t| t.trim().is_empty()))
            .map(|r| ReviewComment {
                body: r.text.with(|t| t.trim().to_string()),
                ..r.comment.clone()
            })
            .collect()
    }

    pub fn can_be_posted(&self) -> bool {
        self.outcome.get().may_be_empty() || !self.chosen().is_empty()
    }

    pub fn post_label(&self) -> String {
        post_label(self.outcome.get(), self.chosen().len())
    }

    /// The user's changes as text, to outlive a reload. Empty if there are none.
    fn unsent(&self) -> String {
        let untouched = self.outcome.get() == ReviewEvent::Comment
            && self
                .rows
                .iter()
                .all(|r| r.ticked.get() && r.text.with(|t| *t == r.comment.body));
        if untouched {
            return String::new();
        }
        let edits: Vec<_> = self
            .rows
            .iter()
            .map(|r| (r.ticked.get(), r.text.get()))
            .collect();
        serde_json::to_string(&(edits, self.outcome.get())).unwrap_or_default()
    }

    fn put_back(&self, held: &str) {
        let Ok((edits, event)) = serde_json::from_str::<(Vec<(bool, String)>, ReviewEvent)>(held)
        else {
            return;
        };
        if self.rows.len() != edits.len() {
            return;
        }
        for (row, (ticked, text)) in self.rows.iter().zip(edits) {
            row.ticked.set(ticked);
            row.text.set(text);
        }
        self.outcome.set(event);
        self.filing.set(true);
    }
}

/// What a review outside a work order can be answered with, on the card itself.
#[derive(Clone, Copy)]
pub(crate) struct ReviewControls {
    /// Files the ticked, edited comments on GitHub with the chosen outcome,
    /// then closes the review.
    pub on_post: Callback<(Vec<ReviewComment>, ReviewEvent)>,
    /// Closes the review without filing anything.
    pub on_archive: Callback<()>,
    /// True while comments are being filed or the review closed.
    pub posting: Signal<bool>,
    /// Reads the thread again and, if anything moved, has the agent re-review.
    pub on_refresh: Callback<()>,
    pub refreshing: Signal<bool>,
}

/// The findings, to read. With `controls` it also carries their buttons; with
/// `comments` it edits the ones a work order's action bar files.
#[component]
pub(crate) fn ReviewReport(
    review: PullRequestReview,
    /// The reviewing plan, whose browser tests are shown with the findings.
    plan: factory_core::PlanId,
    /// The pull request the findings are about, as it was checked out.
    pull: PullRequestRef,
    #[prop(optional_no_strip)] controls: Option<ReviewControls>,
    #[prop(optional_no_strip)] comments: Option<CommentDraft>,
    /// What had been said on the pull request when the review last read it.
    #[prop(into)]
    discussion: Signal<Option<Discussion>>,
    /// Ids of the comments the last read brought.
    #[prop(into)]
    new_ids: Signal<Vec<String>>,
) -> impl IntoView {
    // Seeded once per card: a revised review is a new card, so edits never
    // outlive the findings they were made against.
    let comments = comments.or_else(|| controls.map(|_| CommentDraft::new(&review)));
    let box_name = format!("review-{}", review.revision);
    // Opens full, for the proposal's reason: reading this is the user's one
    // job at this moment. Collapsible, because the deeds behind it -- the
    // screenshots especially -- are often what he wants to check.
    let (full, set_full) = signal(true);
    let revised = review.revision > 1;
    let recommendation = review.recommendation;
    let url = pull.url.clone();
    let number = pull.number;

    view! {
        <div class="chat-proposal chat-report" class:full=move || full.get()>
            <div class="proposal-head">
                <span class="proposal-mark">"\u{1F50E}"</span>
                <span class="proposal-who">
                    {if revised { "The agent's findings, revised" } else { "The agent's findings" }}
                </span>
                <span class=format!("report-verdict verdict-{}", recommendation.css_suffix())>
                    {recommendation.label()}
                </span>
                <span class="proposal-at">
                    <When at=review.at/>
                </span>
                <button
                    class="proposal-expand"
                    title="Show the conversation behind these findings"
                    on:click=move |_| set_full.update(|f| *f = !*f)
                >
                    {move || if full.get() { "Show conversation" } else { "Read in full" }}
                </button>
            </div>

            <p class="proposal-title">{review.title}</p>
            <p class="report-of">
                {format!("#{} \u{2014} {} \u{00b7} at ", pull.number, pull.title)}
                <code>{pull.short_sha().to_string()}</code>
                {format!(" \u{00b7} {} \u{2192} {}", pull.head, pull.base)}
            </p>

            // On a work order the bar above files these, so they come first.
            {comments.clone().filter(|_| controls.is_none()).map(|comments| {
                let filing = comments.filing.clone();
                view! {
                    <Show when=move || filing.get()>
                        <div class="report-comments"><CommentRows comments=comments.clone()/></div>
                    </Show>
                }
            })}

            <Prose text=without_headline(&review.body) class="proposal-body"/>

            <BrowserTests plan=plan/>

            <ThreadView discussion=discussion new_ids=new_ids/>
            {comments.clone().map(|comments| {
                let held = comments.clone();
                view! {
                    <UnsentBox
                        name=box_name
                        held=Signal::derive(move || held.unsent())
                        put_back=move |held: String| comments.put_back(&held)
                    />
                }
            })}
            {controls.zip(comments).map(|(controls, comments)| view! {
                <ReviewButtons controls=controls comments=comments url=url number=number/>
            })}
        </div>
    }
}

/// The buttons of a review outside a work order, and the editor they give way
/// to.
#[component]
fn ReviewButtons(
    controls: ReviewControls,
    comments: CommentDraft,
    url: String,
    number: u64,
) -> impl IntoView {
    let ReviewControls {
        on_post,
        on_archive,
        posting,
        on_refresh,
        refreshing,
    } = controls;
    let filing = comments.filing.clone();
    let file = comments.filing.clone();
    view! {
        <Show
            when=move || filing.get()
            fallback=move || {
                let file = file.clone();
                view! {
                    <div class="proposal-actions">
                        <button
                            class="report-file"
                            title="Choose and edit the comments to post on the pull request"
                            on:click=move |_| file.set(true)
                        >
                            "File comments"
                        </button>
                        <button
                            class="report-refresh"
                            title="Read the pull request's comments, threads and commits again. If \
                                   anything is new, the agent re-evaluates and revises its review."
                            disabled=move || refreshing.get()
                            on:click=move |_| on_refresh.run(())
                        >
                            {move || if refreshing.get() { "Reading\u{2026}" } else { "Fetch latest comments" }}
                        </button>
                        <a
                            class="report-open"
                            href=url.clone()
                            target="_blank"
                            rel="noopener noreferrer"
                            title="Open the pull request on GitHub, to act on these findings yourself"
                        >
                            {format!("Open #{number} on GitHub \u{2197}")}
                        </a>
                        <span class="proposal-hint">
                            "Nothing has been posted to GitHub. Ask about any of it below, have \
                             the agent fix it, file its comments, or close the review with Done."
                        </span>
                    </div>
                }
            }
        >
            {
                let (ready, label, posted, back) =
                    (comments.clone(), comments.clone(), comments.clone(), comments.filing.clone());
                view! {
                    <div class="report-comments">
                        <CommentRows comments=comments.clone()/>
                        <OutcomePicker comments=comments.clone() busy=posting/>
                        <div class="proposal-actions">
                            <button
                                class="proposal-accept report-post"
                                title="Post the ticked comments as one review on GitHub, then archive this review"
                                disabled=move || posting.get() || !ready.can_be_posted()
                                on:click=move |_| on_post.run(untrack(|| (posted.chosen(), posted.outcome.get())))
                            >
                                {move || if posting.get() { "Posting\u{2026}".to_string() } else { label.post_label() }}
                            </button>
                            <button
                                class="report-archive"
                                title="Post nothing and archive this review"
                                disabled=move || posting.get()
                                on:click=move |_| on_archive.run(())
                            >
                                "Archive"
                            </button>
                            <button
                                class="report-back"
                                disabled=move || posting.get()
                                on:click=move |_| back.set(false)
                            >
                                "Back"
                            </button>
                            <span class="proposal-hint">
                                "Posted as one review in your name, with the outcome chosen above. \
                                 Either way the review is archived."
                            </span>
                        </div>
                    </div>
                }
            }
        </Show>
    }
}

/// A row per comment to file: whether it goes, and its text.
#[component]
fn CommentRows(comments: CommentDraft) -> impl IntoView {
    let rows = comments.rows.into_iter().map(|row| {
        let CommentRow {
            ticked,
            text,
            comment,
        } = row;
        let (off, checked, disabled) = (ticked.clone(), ticked.clone(), ticked.clone());
        let shown = text.clone();
        view! {
            <div class="report-comment" class:off=move || !off.get()>
                <label class="report-comment-head">
                    <input
                        type="checkbox"
                        prop:checked=move || checked.get()
                        on:change=move |ev| ticked.set(event_target_checked(&ev))
                    />
                    <code class="report-comment-at">{comment.location()}</code>
                </label>
                <textarea
                    class="report-comment-text"
                    data-kept=""
                    rows="4"
                    prop:value=move || shown.get()
                    disabled=move || !disabled.get()
                    on:input=move |ev| text.set(event_target_value(&ev))
                ></textarea>
            </div>
        }
    });
    view! {
        <p class="report-comments-lead">
            "Comments to file on the pull request. Untick any you do not want \
             posted, and edit the rest as you like."
        </p>
        <div class="report-comment-list">{rows.collect_view()}</div>
    }
}

/// Whether the review is filed as a comment, an approval or a request for
/// changes.
#[component]
pub(crate) fn OutcomePicker(
    comments: CommentDraft,
    #[prop(into)] busy: Signal<bool>,
) -> impl IntoView {
    let choices = ReviewEvent::ALL.into_iter().map(|event| {
        let outcome = comments.outcome.clone();
        let (chosen, checked) = (outcome.clone(), outcome.clone());
        view! {
            <label class="report-outcome-choice" class:chosen=move || chosen.get() == event>
                <input
                    type="radio"
                    name="report-outcome"
                    prop:checked=move || checked.get() == event
                    disabled=move || busy.get()
                    on:change=move |_| outcome.set(event)
                />
                {event.label()}
            </label>
        }
    });
    view! {
        <div class="report-outcome" role="radiogroup" aria-label="Outcome">
            <span class="report-outcome-lead">"File as"</span>
            {choices.collect_view()}
        </div>
    }
}

/// What has been said on the pull request: reviews, conversation, and inline
/// threads with their replies. Collapsed by default; newly fetched comments
/// are marked.
#[component]
fn ThreadView(
    discussion: Signal<Option<Discussion>>,
    new_ids: Signal<Vec<String>>,
) -> impl IntoView {
    let (open, set_open) = signal(false);
    let is_new = move |id: &str| new_ids.with(|n| n.iter().any(|i| i == id));
    let comment = move |c: ThreadComment, reply: bool| {
        let fresh = is_new(&c.id);
        view! {
            <div class="thread-comment" class:thread-reply=reply class:thread-new=fresh>
                <span class="thread-who">{format!("@{}", c.author)}</span>
                {fresh.then(|| view! { <span class="thread-new-mark">"new"</span> })}
                <Prose text=c.body class="thread-body"/>
            </div>
        }
    };
    let thread = move |t: ReviewThread| {
        let location = t.location();
        view! {
            <div class="thread-inline" class:thread-resolved=t.resolved class:thread-outdated=t.outdated>
                <p class="thread-where">
                    <code>{location}</code>
                    {t.resolved.then_some(" \u{00b7} resolved")}
                    {t.outdated.then_some(" \u{00b7} outdated")}
                </p>
                {t.comments.into_iter().enumerate().map(|(i, c)| comment(c, i > 0)).collect_view()}
            </div>
        }
    };
    view! {
        {move || discussion.get().map(|d| {
            let count = d.count();
            let fresh = new_ids.with(Vec::len);
            let read_at = d.fetched_at;
            let summary = match (count, fresh) {
                (0, _) => "Nobody has commented on the pull request yet".to_string(),
                (n, 0) => format!("The thread \u{00b7} {n} comment(s)"),
                (n, f) => format!("The thread \u{00b7} {n} comment(s), {f} new"),
            };
            let has_any = count != 0;
            let d2 = d.clone();
            view! {
                <div class="report-thread">
                    <button class="thread-toggle" on:click=move |_| set_open.update(|o| *o = !*o)>
                        {move || if open.get() { "\u{25be} " } else { "\u{25b8} " }}
                        {summary}
                    </button>
                    <span class="thread-read-at">"last read "<When at=read_at/></span>
                    <Show when=move || open.get() && has_any>
                        {
                            let d = d2.clone();
                            view! {
                                <div class="thread-list">
                                    {d.reviews.into_iter().map(|r| {
                                        let fresh = is_new(&r.id);
                                        view! {
                                            <div class="thread-comment thread-review" class:thread-new=fresh>
                                                <span class="thread-who">{format!("@{}", r.author)}</span>
                                                <span class=format!("thread-verdict verdict-{}", r.state.to_lowercase())>
                                                    {r.verdict()}
                                                </span>
                                                {fresh.then(|| view! { <span class="thread-new-mark">"new"</span> })}
                                                {(!r.body.trim().is_empty()).then(|| view! {
                                                    <Prose text=r.body.clone() class="thread-body"/>
                                                })}
                                            </div>
                                        }
                                    }).collect_view()}
                                    {d.comments.into_iter().map(|c| comment(c, false)).collect_view()}
                                    {d.threads.into_iter().map(thread).collect_view()}
                                </div>
                            }
                        }
                    </Show>
                </div>
            }
        })}
    }
}

/// The browser tests the review ran: what each checked, its report, and its
/// screenshots, each a link to the tester's own conversation. Live, because a
/// tester's record arrives on the same signal as everything else.
#[component]
fn BrowserTests(plan: factory_core::PlanId) -> impl IntoView {
    let state = expect_context::<crate::app::KingdomState>();
    let parent = plan.clone();
    let runs = Memo::new(move |_| state.kingdom.with(|k| k.browser_tests_of(&parent)));
    let parent = plan.clone();
    let reading = Memo::new(move |_| {
        state
            .kingdom
            .with(|k| k.plan(&parent).is_some_and(|p| p.log_omitted))
    });
    view! {
        <div class="report-browser">
            <p class="report-browser-head">"Tested in the browser"</p>
            <Show
                when=move || !runs.get().is_empty()
                fallback=move || view! {
                    <p class="report-browser-none">
                        {move || if reading.get() {
                            "Reading the log\u{2026}"
                        } else {
                            "The agent did not test this in the browser."
                        }}
                    </p>
                }
            >
                {
                    let plan = plan.clone();
                    move || runs.get().into_iter().map(|run| {
                        let href = format!("/plan/{}", run.plan);
                        let shots = run.screenshots.iter()
                            .map(|path| {
                                let src = crate::artifact::url(&plan, path);
                                view! {
                                    <a class="deed-sight" href=src.clone() target="_blank" rel="noreferrer">
                                        <img src=src.clone() alt="A screenshot the browser test took"/>
                                    </a>
                                }
                            })
                            .collect_view();
                        view! {
                            <div class="report-browser-run">
                                <a class="subagent-link" href=href>
                                    {format!("{} \u{00b7} {}", run.task, run.status.label())}
                                    " \u{2192} the test's chat"
                                </a>
                                {run.no_browser.map(|n| view! {
                                    <p class="report-browser-none">{n.to_string()}</p>
                                })}
                                {run.report.map(|r| view! { <Prose text=r class="thread-body"/> })}
                                <div class="report-browser-shots">{shots}</div>
                            </div>
                        }
                    }).collect_view()
                }
            </Show>
        </div>
    }
}

/// The post button's words for an outcome and a number of comments.
fn post_label(event: ReviewEvent, count: usize) -> String {
    let comments = match count {
        1 => "1 comment".to_string(),
        n => format!("{n} comments"),
    };
    match (event, count) {
        (ReviewEvent::Comment, _) => format!("Post {comments}"),
        (ReviewEvent::Approve, 0) => "Approve".to_string(),
        (ReviewEvent::Approve, _) => format!("Approve with {comments}"),
        (ReviewEvent::RequestChanges, _) => format!("Request changes ({comments})"),
    }
}

/// The report without its own `# H1`, which the card already shows as its
/// title. Printed twice, the headline read as two reports.
fn without_headline(body: &str) -> String {
    let mut lines = body.lines();
    let mut out = Vec::new();
    for line in lines.by_ref() {
        if line.trim().starts_with("# ") {
            break;
        }
        // Blank lines before the headline go with it; anything else means the
        // report has no leading headline, so it is kept whole.
        if !line.trim().is_empty() {
            return body.to_string();
        }
    }
    out.extend(lines);
    out.join("\n").trim_start().to_string()
}

#[cfg(test)]
mod tests {
    use super::{post_label, without_headline};
    use factory_core::ReviewEvent;

    #[test]
    fn the_post_button_names_the_outcome() {
        assert_eq!(post_label(ReviewEvent::Comment, 1), "Post 1 comment");
        assert_eq!(post_label(ReviewEvent::Approve, 0), "Approve");
        assert_eq!(
            post_label(ReviewEvent::Approve, 3),
            "Approve with 3 comments"
        );
        assert_eq!(
            post_label(ReviewEvent::RequestChanges, 2),
            "Request changes (2 comments)"
        );
    }

    #[test]
    fn the_headline_is_shown_once() {
        assert_eq!(
            without_headline("# Works\n\n## Summary\nok"),
            "## Summary\nok"
        );
        assert_eq!(without_headline("\n# Works\nbody"), "body");
        assert_eq!(without_headline("Preamble\n# Works"), "Preamble\n# Works");
    }
}
