//! The user's review of a plan: approving it, setting it aside, and notes on its proposal and its code.

use super::*;

/// The user accepts the standing proposal, and the agent gains its hands.
///
/// The one place a plan's authority widens, and the only thing in Kingdom the
/// user changes on a plan directly. Everything else about a plan is written by
/// the agent or by Kingdom itself.
///
/// Makes **no model call**, exactly as [`begin_plan`] makes none: it grants and
/// returns, and the conversation then dispatches [`draft_plan`] the same way it does
/// after [`say`]. Splitting them is what lets the user see the grant land
/// immediately rather than watching a spinner for the first round of work.
#[server(ApprovePlan, "/api")]
pub async fn approve_plan(plan: String) -> Result<Plan, ServerFnError> {
    use factory_core::{NoteKind, PlanStatus, Speaker};

    let plan_id = PlanId::new(plan);
    let mut kingdom = lock()?;
    let root = std::path::PathBuf::from(&kingdom.root);
    refuse_managed(&kingdom, &plan_id)?;

    // Checked before the grant rather than inside it, so the refusal can say
    // *why*. A stale tab is the ordinary case here: the user left a proposal
    // open, revised it in another tab, and came back to press a button that no
    // longer refers to anything.
    match kingdom.plan(&plan_id) {
        None => {
            return Err(ServerFnError::new(
                "That work order is no longer in the records.",
            ))
        }
        Some(existing) if existing.standing_proposal().is_none() => {
            return Err(ServerFnError::new(
                "There is no plan awaiting your approval here. It may have been accepted in \
                 another tab, or the agent may have revised it since.",
            ))
        }
        Some(_) => {}
    }

    update(&mut kingdom, &plan_id, |p| {
        if !p.approve() {
            return;
        }

        // Authority changing is something that *happened*, not something anyone
        // said, so it is a note. The user must be able to see the moment his
        // agent gained the ability to change his files -- and see it in the log
        // rather than only in a header that reflects the present.
        //
        // The plan is filed in the same breath, at the one moment it is
        // unambiguously true. Doing it inside this closure means there is no
        // path that widens the permissions without also filing the document.
        //
        // The timing matters beyond tidiness: from the next line onward the
        // agent holds an unrestricted `patch` and could rewrite its own draft.
        // Filing here is what puts the text the user actually read safely on
        // disk before that becomes possible -- and `file_plan` is write-once,
        // so the copy made now is the copy that survives.
        match crate::tools::propose_plan::draft_body(&p.workspace)
            .and_then(|body| {
                body.ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "this plan's draft is missing or empty",
                    )
                })
            })
            .and_then(|body| crate::store::file_plan(&root, p, &body))
        {
            Ok(path) => {
                p.note(
                    NoteKind::Workspace,
                    format!(
                        "Approved. The agent may now change the project. \
                         Filed at {}.",
                        path.display()
                    ),
                );
            }
            // The approval stands: the user said yes and the permissions
            // widened. Refusing that over a bookkeeping failure would be the
            // worse outcome, so this reports the loss the way `remember` does.
            // Finishing the plan tries again, so a draft that is merely
            // unreadable right now is not necessarily lost for good.
            Err(e) => {
                p.note(
                    NoteKind::Workspace,
                    "Approved. The agent may now change the project.",
                );
                p.note(
                    NoteKind::Failed,
                    format!(
                        "Could not file this plan's document: {e}. The plan is \
                         approved regardless; only the filed copy was lost."
                    ),
                );
            }
        }

        // The grant reaches the model as an ordinary user turn. It could have
        // been a new kind of message with its own handling on the wire; making
        // it something the user said needs no provider to know anything, and is
        // also simply true.
        p.say(Speaker::User, factory_core::APPROVAL);
        p.status = PlanStatus::Drafting;
    })
    .map(|p| to_browser_in(&kingdom, p))
    .ok_or_else(|| ServerFnError::new("That work order vanished as it was being approved."))
}

/// The user sets aside a proposal without accepting it.
///
/// Deliberately **not** a terminal state. The plan stays where it was, with its
/// composer live, so he can say what he actually wants instead. Archiving is
/// how a plan ends, and it is reached the way it always is -- conflating "not
/// this plan" with "not this work" would make the dismissive click the
/// destructive one.
#[server(SetAsidePlan, "/api")]
pub async fn set_aside_plan(plan: String) -> Result<Plan, ServerFnError> {
    let plan_id = PlanId::new(plan);
    let mut kingdom = lock()?;
    refuse_managed(&kingdom, &plan_id)?;

    update(&mut kingdom, &plan_id, |p| p.set_aside_proposal())
        .map(|p| to_browser_in(&kingdom, p))
        .ok_or_else(|| ServerFnError::new("That work order is no longer in the records."))
}

/// The user writes a note against one part of a standing proposal.
///
/// Recorded on the plan rather than held in the browser, for the same reason
/// queued words are: a note typed and not sent must survive a reload, a second
/// tab and a server restart. Going through [`update`] means it is stored and
/// pushed to every watcher like everything else, so a note written in one tab
/// appears in the other.
///
/// `line` and `quote` both travel because they answer different questions.
/// The line puts the note beside the right block while the card is open; the
/// quote is what is actually put to the model, and is the half that cannot go
/// stale -- see [`factory_core::ProposalNote::quote`].
#[server(AnnotateProposal, "/api")]
pub async fn annotate_proposal(
    plan: String,
    line: usize,
    quote: String,
    note: String,
) -> Result<Plan, ServerFnError> {
    let note = note.trim().to_string();
    if note.is_empty() {
        return Err(ServerFnError::new("An empty note says nothing."));
    }

    let plan_id = PlanId::new(plan);
    let mut kingdom = lock()?;

    let mut written = false;
    let updated = update(&mut kingdom, &plan_id, |p| {
        written = p.annotate(line, quote, note).is_some();
    })
    .ok_or_else(|| ServerFnError::new("That work order is no longer in the records."))?;

    // The ordinary case here is a stale tab: the user left a card open and the
    // agent revised it, or he accepted it elsewhere. Reported rather than
    // swallowed, because a note silently written onto nothing is one he
    // believes he has made.
    if !written {
        return Err(ServerFnError::new(
            "There is no plan awaiting your approval here. The agent may have revised it \
             since, or it may have been accepted in another tab.",
        ));
    }

    Ok(to_browser_in(&kingdom, updated))
}

/// The user removes one entry from a plan's transcript -- a message, or a
/// settled tool call -- rather than living with something in the record he
/// does not want read back to the model.
///
/// `index` is a position in [`Plan::transcript`] as the browser last drew it.
/// That is honest rather than fragile: the transcript only ever grows or has
/// entries removed from it by this very call, so a stale index either still
/// names the entry the user meant, or [`factory_core::Plan::delete_entry`]
/// refuses it outright -- there is no third case where it silently names
/// something else. See that method for what else it refuses and why.
#[server(DeleteEntry, "/api")]
pub async fn delete_entry(plan: String, index: usize) -> Result<Plan, ServerFnError> {
    let plan_id = PlanId::new(plan);
    let mut kingdom = lock()?;

    // A settled plan is history and its workspace is gone; there is no reason
    // to prune a conversation nothing will ever read again, and refusing here
    // matches every other edit a settled plan already turns away.
    if let Some(existing) = kingdom.plan(&plan_id) {
        if existing.status.is_settled() {
            return Err(ServerFnError::new(format!(
                "That work order is {} and its record is closed.",
                existing.status.label().to_lowercase()
            )));
        }
    }

    let mut outcome = Ok(());
    let updated = update(&mut kingdom, &plan_id, |p| {
        outcome = p.delete_entry(index);
    })
    .ok_or_else(|| ServerFnError::new("That work order is no longer in the records."))?;

    outcome.map_err(ServerFnError::new)?;
    Ok(to_browser_in(&kingdom, updated))
}

/// The user takes a note back before the agent has been told of it.
///
/// The sibling of [`unqueue`], and it loses its race the same way: the notes may
/// have been sent while this request was in flight. Saying so is the point --
/// quietly doing nothing would leave him believing he had withdrawn something
/// the model is already reading.
#[server(WithdrawNote, "/api")]
pub async fn withdraw_note(plan: String, note_id: String) -> Result<Plan, ServerFnError> {
    let plan_id = PlanId::new(plan);
    let mut kingdom = lock()?;

    let mut withdrawn = false;
    let updated = update(&mut kingdom, &plan_id, |p| {
        withdrawn = p.unannotate(&note_id);
    })
    .ok_or_else(|| ServerFnError::new("That work order is no longer in the records."))?;

    if !withdrawn {
        return Err(ServerFnError::new(
            "That note is no longer in the margin. It may already have gone to the agent.",
        ));
    }

    Ok(to_browser_in(&kingdom, updated))
}

/// The user sends his notes back for the agent to answer.
///
/// The margin is drained and becomes **one** [`factory_core::Speaker::User`]
/// turn, composed by [`notes_as_decree`]. One turn rather than one per note
/// because they are one review: a model handed five separate messages would
/// answer the last one and treat the rest as history.
///
/// Deliberately reuses [`receive`], which [`say`] already splits out for exactly
/// this decision -- whether a turn is genuinely running, and therefore whether
/// the words go into the queue or straight into the log. Notes sent into a
/// working conversation are heard at the next round boundary with no second branch to
/// get wrong, and a plan wedged by a stale busy mark is un-wedged by the same
/// line that un-wedges it for `say`.
///
/// Makes no model call. The conversation dispatches `draft_plan` afterwards, exactly
/// as it does after speaking -- which is what lets the user watch his notes land
/// rather than watching a spinner for the first round of work.
#[server(SendNotes, "/api")]
pub async fn send_notes(plan: String) -> Result<Plan, ServerFnError> {
    let plan_id = PlanId::new(plan);
    let mut kingdom = lock()?;

    // Checked before the drain rather than inside it, so a refusal can say why
    // and the notes are still there to try again with.
    match kingdom.plan(&plan_id) {
        None => {
            return Err(ServerFnError::new(
                "That work order is no longer in the records.",
            ))
        }
        Some(existing) if existing.notes().is_empty() => {
            return Err(ServerFnError::new(
                "There are no notes to send. Write against a part of the plan first.",
            ))
        }
        Some(_) => {}
    }

    update(&mut kingdom, &plan_id, |p| {
        let notes = p.take_notes();
        if notes.is_empty() {
            return;
        }
        // Asked inside the closure, under the same lock `converse` deregisters
        // under -- see `say` for why sampling it at the call site would leave a
        // window where words are queued for a turn that has already gone.
        let running = crate::turns::is_running(&plan_id);
        receive(p, notes_as_prompt(&notes), running);
    })
    .map(|p| to_browser_in(&kingdom, p))
    .ok_or_else(|| ServerFnError::new("That work order vanished as its notes were sent."))
}

/// The user's marginal notes as one thing he said.
///
/// Ordinary prose in his own voice, blockquoting the part each note is against.
/// No new message kind and nothing for a provider to learn -- the same call
/// [`factory_core::APPROVAL`] makes, and true in the same way: he did write
/// these.
///
/// The quote is what makes a note answerable. "This is wrong" against nothing is
/// an objection the model has to guess the target of; against the paragraph it
/// is about, it is an instruction.
///
/// Split out and tested because the shape is the whole payload: a request that
/// separated a note from its quote would be read by the model as two unrelated
/// remarks.
#[cfg(feature = "ssr")]
pub(super) fn notes_as_prompt(notes: &[factory_core::ProposalNote]) -> String {
    let mut review = String::new();
    review.push_str(match notes.len() {
        1 => {
            "I have read the plan and written a note against part of it. \
             Revise the draft to answer it, then propose again.\n"
        }
        _ => {
            "I have read the plan and written notes against parts of it. \
             Revise the draft to answer them, then propose again.\n"
        }
    });

    for note in notes {
        review.push('\n');
        // Every line of the quote is prefixed, not just the first: a wrapped
        // paragraph quoted with one `>` reads as a quote that ends after its
        // first line, with the rest apparently the user speaking.
        for line in note.quote.lines() {
            review.push_str("> ");
            review.push_str(line);
            review.push('\n');
        }
        review.push('\n');
        review.push_str(note.body.trim());
        review.push('\n');
    }

    review
}

/// The user writes a note against one line of one file.
///
/// The sibling of [`annotate_proposal`], and it takes the same path for the same
/// reasons: through [`update`], so the note is stored and pushed to every
/// watcher like everything else, which is what makes a note written in one tab
/// appear in the other.
///
/// `line`, `side` and `quote` all travel because they answer different
/// questions. The line and the side put the note beside the right row while the
/// panel is open; the quote is what is actually put to the model, and is the
/// half that cannot go stale -- see [`factory_core::ReviewNote::quote`], which
/// matters more here than it does for a proposal because the agent may be
/// rewriting the file while the note is being typed.
#[server(AnnotateFile, "/api")]
pub async fn annotate_file(
    plan: String,
    path: String,
    line: u32,
    side: factory_core::NoteSide,
    quote: String,
    note: String,
) -> Result<Plan, ServerFnError> {
    let note = note.trim().to_string();
    if note.is_empty() {
        return Err(ServerFnError::new("An empty note says nothing."));
    }

    let plan_id = PlanId::new(plan);
    let mut kingdom = lock()?;

    let mut written = false;
    let updated = update(&mut kingdom, &plan_id, |p| {
        written = p.annotate_file(path, line, side, quote, note).is_some();
    })
    .ok_or_else(|| ServerFnError::new("That work order is no longer in the records."))?;

    // The only way to fail here is a plan that has been settled since the panel
    // was opened -- its workspace is gone, so the file the note names is gone
    // too. Reported rather than swallowed, because a note silently written onto
    // nothing is one the user believes he has made.
    if !written {
        return Err(ServerFnError::new(
            "This work order has been closed and its workspace cleared, so there is no \
             longer a file here to write against.",
        ));
    }

    Ok(updated)
}

/// The user takes a line note back before the agent has been told of it.
///
/// The sibling of [`withdraw_note`], and it loses its race the same way: the
/// review may have been sent while this request was in flight. Saying so is the
/// point -- quietly doing nothing would leave him believing he had withdrawn
/// something the model is already reading.
#[server(WithdrawFileNote, "/api")]
pub async fn withdraw_file_note(plan: String, note_id: String) -> Result<Plan, ServerFnError> {
    let plan_id = PlanId::new(plan);
    let mut kingdom = lock()?;

    let mut withdrawn = false;
    let updated = update(&mut kingdom, &plan_id, |p| {
        withdrawn = p.unannotate_file(&note_id);
    })
    .ok_or_else(|| ServerFnError::new("That work order is no longer in the records."))?;

    if !withdrawn {
        return Err(ServerFnError::new(
            "That note is no longer in the review. It may already have gone to the agent.",
        ));
    }

    Ok(updated)
}

/// The user sends his line notes to the agent as one review.
///
/// The sibling of [`send_notes`] and identical in shape, which is the point: the
/// review is drained and becomes **one** [`factory_core::Speaker::User`] turn,
/// composed by [`file_notes_as_decree`]. One turn rather than one per note
/// because they are one review -- a model handed nine separate messages would
/// answer the last and treat the rest as history.
///
/// Deliberately reuses [`receive`], the branch [`say`] already splits out.
/// Notes sent into a working conversation queue and are heard at the next round
/// boundary with no second code path to get wrong, and a plan wedged by a stale
/// busy mark is un-wedged by the same line that un-wedges it for `say`.
///
/// Makes no model call. The conversation dispatches `draft_plan` afterwards, exactly
/// as it does after speaking -- which is what lets the user watch his review
/// land rather than watching a spinner for the first round of work.
#[server(SendFileNotes, "/api")]
pub async fn send_file_notes(plan: String) -> Result<Plan, ServerFnError> {
    let plan_id = PlanId::new(plan);
    let mut kingdom = lock()?;

    // Checked before the drain rather than inside it, so a refusal can say why
    // and the notes are still there to try again with.
    match kingdom.plan(&plan_id) {
        None => {
            return Err(ServerFnError::new(
                "That work order is no longer in the records.",
            ))
        }
        Some(existing) if existing.review_notes().is_empty() => {
            return Err(ServerFnError::new(
                "There is nothing to send. Write against a line of a file first.",
            ))
        }
        // A settled plan's workspace is gone, so there is nothing left to change
        // in answer to the review -- the same guard `say` keeps, for the same
        // reason. The notes are deliberately left standing rather than drained
        // into a refusal.
        Some(existing) if existing.status.is_settled() => {
            return Err(ServerFnError::new(format!(
                "That work order is {} and its workspace has been cleared, so there is \
                 nothing left to change. Start a new work order to carry the work on.",
                existing.status.label().to_lowercase()
            )))
        }
        Some(_) => {}
    }

    update(&mut kingdom, &plan_id, |p| {
        let notes = p.take_review_notes();
        if notes.is_empty() {
            return;
        }
        // Asked inside the closure, under the same lock `converse` deregisters
        // under -- see `say` for why sampling it at the call site would leave a
        // window where words are queued for a turn that has already gone.
        let running = crate::turns::is_running(&plan_id);
        receive(p, file_notes_as_prompt(&notes), running);
    })
    .ok_or_else(|| ServerFnError::new("That work order vanished as its review was sent."))
}

/// The user's line notes as one thing he said.
///
/// Ordinary prose in his own voice, grouped by file and ordered by line, each
/// note quoting the line it answers. No new message kind and nothing for a
/// provider to learn -- the same call [`notes_as_decree`] makes, and true in the
/// same way: he did write these.
///
/// **Grouped by file rather than left in the order they were written.** A review
/// is read as a set of changes to make, and a model given nine notes shuffled
/// across four files has to sort them before it can start. Ordering within a
/// file is by line, so the model reads a file the way it will edit it.
///
/// A [`factory_core::NoteSide::Base`] note says in words which version it is
/// about. A note on a deleted line is an ordinary review comment -- "why did this
/// go?" -- and a bare line number would point the agent at whatever now occupies
/// that position.
///
/// Split out and tested because the shape is the whole payload: a request that
/// separated a note from its line would be read as an objection with no target.
#[cfg(feature = "ssr")]
pub(super) fn file_notes_as_prompt(notes: &[factory_core::ReviewNote]) -> String {
    use factory_core::NoteSide;

    let mut review = String::new();
    review.push_str(match notes.len() {
        1 => {
            "I have read the code and written a note against one line. \
             Make the change it asks for.\n"
        }
        _ => {
            "I have read the code and written notes against some lines. \
             Make the changes they ask for.\n"
        }
    });

    // Grouped without sorting the caller's slice: files appear in the order the
    // user first wrote against them, which is the order he was reading in, and
    // within a file the notes are ordered by line.
    let mut files: Vec<&str> = Vec::new();
    for note in notes {
        if !files.contains(&note.path.as_str()) {
            files.push(&note.path);
        }
    }

    for path in files {
        review.push_str("\n## ");
        review.push_str(path);
        review.push('\n');

        let mut on_this_file: Vec<&factory_core::ReviewNote> =
            notes.iter().filter(|n| n.path == path).collect();
        on_this_file.sort_by_key(|n| n.line);

        for note in on_this_file {
            review.push('\n');
            review.push_str(&match note.side {
                NoteSide::Working => format!("Line {}:\n", note.line),
                NoteSide::Base => {
                    format!("Line {}, in the version before your changes:\n", note.line)
                }
            });
            // Every line of the quote is prefixed, not just the first: a quote
            // whose second line is unprefixed reads as the quote ending and the
            // user speaking, which is the model's cue to act on it. The same
            // rule `notes_as_decree` is tested for.
            for line in note.quote.lines() {
                review.push_str("> ");
                review.push_str(line);
                review.push('\n');
            }
            // A line that is empty, or all whitespace, has no lines to iterate,
            // so the quote would vanish and the note would read as being about
            // nothing. Said instead.
            if note.quote.lines().next().is_none() {
                review.push_str("> (blank line)\n");
            }
            review.push('\n');
            review.push_str(note.body.trim());
            review.push('\n');
        }
    }

    review
}
