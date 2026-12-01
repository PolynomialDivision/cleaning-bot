//! Handing turns around without typing commands: two ways, both by
//! reaction in the cleaning room:
//!
//!   * **Cleaning early.** Someone ✅s (or `!done`s) while their own shift of
//!     the week is still to come and the running shift of the same slot is
//!     still open: they did the running one, so they swap. They get the
//!     running shift (done), its holder gets their later one. A message
//!     tells the one moved; ↩️ on it swaps back until the later shift
//!     starts, and taking the ✅ back undoes it all.
//!   * **🆘 Who steps in?** 🆘 on the plan or a reminder, or `!sos` for a
//!     later week: asks the room to cover one of your turns. 🙋 on the
//!     request takes it over; 🔄 takes it and gives you the helper's next
//!     turn of that group in return. ↩️ withdraws an open request, or undoes
//!     the handover until its turns start. If nobody has stepped in by the
//!     time it starts, the admins are told.
//!
//! Every handover is a `Trade`: frozen assignments (`SlotAssigned`) from
//! someone to someone, undone together or not at all. The logic is plain
//! state changes, `today` passed in; the Matrix side is in `matrix.rs`.

use std::collections::HashSet;

use anyhow::Result;
use chrono::NaiveDate;
use mxbot_common::matrix_sdk::{
    ruma::{EventId, OwnedEventId, OwnedUserId, UserId},
    Room,
};
use mxbot_common::{
    dispatch::Outcome,
    format::{Message, Notify},
    live::View,
    private::Found,
    reaction,
    send::SendKey,
};

use crate::{
    analytics::DomainEvent,
    commands::Duty,
    domain::{AssignmentSource, CleaningGroup, GroupId, PersonId},
    format,
    rhythm::{date_range, Turn},
    state::{
        CardStatus, ConfirmCard, EarlySwap, HelpRequest, HelpStatus, MenuTurn, Reassignment, State,
        Trade,
    },
    view, BotContext,
};

mod early;
mod matrix;
mod requests;
mod take_over;

use early::{duty_of, early_text};
pub use early::{moved, swap_early, when};
pub(crate) use matrix::{early_swap, question_swap, request_swap, update_request, view, Swap};
pub use matrix::{on_reaction, on_redaction, post_early_swap, post_request, tidy};
use requests::{
    askable, back, display_name, needs_admins, next_turn_to_give, prune, request_duty,
    request_text, settle, take, Back, Taken,
};
pub use requests::{new_request, open_request};
use take_over::{card_text, could_take, menu_turn, swap_give};
pub use take_over::{take_over, TakeOver};

/// 🆘 on the plan or a reminder: "I can't make it".
pub const ASK: &str = "🆘";
/// 🙋 on a request: "I'll do it".
pub const TAKE: &str = "🙋";
/// 🔄 on a request: "I'll do it, you do my next one".
pub const SWAP: &str = "🔄";
/// ↩️ on a request or an early swap: withdraw, or undo.
pub const UNDO: &str = "↩️";

pub(crate) fn is_ask(key: &str) -> bool {
    reaction::is_one_of(key, &[ASK])
}

/// 🙋 in any skin tone, 🙋‍♀️ and 🙋‍♂️ too.
fn is_take(key: &str) -> bool {
    key.starts_with(TAKE)
}

pub(crate) fn is_swap(key: &str) -> bool {
    reaction::is_one_of(key, &[SWAP])
}

fn is_undo(key: &str) -> bool {
    reaction::is_one_of(key, &[UNDO])
}

/// ✅ on a "Take it over?" question: yes.
fn is_confirm(key: &str) -> bool {
    reaction::is_one_of(key, &["✅"])
}

// ── Trades ────────────────────────────────────────────────────────────────────

fn holder(state: &State, group: &CleaningGroup, slot_index: usize, turn: Turn) -> Option<PersonId> {
    state
        .slot_assignee(group, slot_index, turn)
        .map(|p| p.id.clone())
}

/// One slot of `turn` going to `to`, from whoever holds it now.
fn reassignment(
    state: &State,
    group: &CleaningGroup,
    slot_index: usize,
    turn: Turn,
    to: &PersonId,
    cleaned: bool,
) -> Reassignment {
    let from_source = state
        .slot_assignments
        .iter()
        .find(|a| {
            a.group_id == group.id
                && a.slot_index == slot_index
                && (a.iso_year, a.iso_week, a.shift) == (turn.year, turn.week, turn.shift)
        })
        .map(|a| a.source.clone())
        .unwrap_or_default();
    Reassignment {
        group_id: group.id.clone(),
        slot_index,
        iso_year: turn.year,
        iso_week: turn.week,
        shift: turn.shift,
        from: holder(state, group, slot_index, turn),
        from_source,
        to: Some(to.clone()),
        cleaned,
    }
}

fn apply(state: &mut State, trade: &Trade, source: AssignmentSource, actor: &str) -> Result<()> {
    for c in &trade.changes {
        state.apply_event(DomainEvent::SlotAssigned {
            group_id: c.group_id.clone(),
            slot_index: c.slot_index,
            iso_year: c.iso_year,
            iso_week: c.iso_week,
            shift: c.shift,
            person_id: c.to.clone(),
            source: source.clone(),
            actor_id: Some(actor.to_owned()),
            previous_person_id: c.from.clone(),
        })?;
        // Whoever gets a turn here knows: they did it, or the message about
        // it tells them (`notices` doesn't tell them again).
        state.mark_told(&c.group_id, c.slot_index, c.turn(), c.to.as_ref());
    }
    Ok(())
}

/// Whether `trade` can still be undone on `today`: everything it handed
/// over is still where it went, and none of it has started or been done,
/// except a turn that was already cleaned when traded.
pub fn undoable(state: &State, trade: &Trade, today: NaiveDate) -> bool {
    !trade.undone
        && trade.changes.iter().all(|c| {
            let Some(group) = state.group_by_id(&c.group_id) else {
                return false;
            };
            let turn = c.turn();
            holder(state, group, c.slot_index, turn) == c.to
                && (c.cleaned
                    || (turn.dates(&group.rhythm).0 > today
                        && !state.is_turn_slot_done(group, c.slot_index, turn)))
        })
}

/// Whether a turn taken over unasked can still go back: still the taker's,
/// not done, not over. (Started is fine: its holder may have planned the
/// weekend for it.)
pub fn keepable(state: &State, trade: &Trade, today: NaiveDate) -> bool {
    !trade.undone
        && trade.changes.iter().all(|c| {
            let Some(group) = state.group_by_id(&c.group_id) else {
                return false;
            };
            let turn = c.turn();
            holder(state, group, c.slot_index, turn) == c.to
                && turn.dates(&group.rhythm).1 >= today
                && !state.is_turn_slot_done(group, c.slot_index, turn)
        })
}

/// Whether a tap on request `req` still does something today: open, it can be taken (🙋, 🔄)
/// or withdrawn (↩️); handed over, ↩️ undoes it while that can still go back (as `back`).
pub fn awaits_taps(state: &State, req: &HelpRequest, today: NaiveDate) -> bool {
    match req.status {
        HelpStatus::Open => true,
        HelpStatus::Taken | HelpStatus::Swapped => req.trade.as_ref().is_some_and(|trade| {
            if req.unasked {
                keepable(state, trade, today)
            } else {
                undoable(state, trade, today)
            }
        }),
        HelpStatus::Withdrawn | HelpStatus::Closed => false,
    }
}

/// Hand everything back, if `undoable`. Returns whether it did.
fn undo(state: &mut State, trade: &mut Trade, actor: &str, today: NaiveDate) -> Result<bool> {
    if !undoable(state, trade, today) {
        return Ok(false);
    }
    hand_back(state, trade, actor)
}

/// Hand everything back, whether or not `undoable`. Returns `true`.
fn hand_back(state: &mut State, trade: &mut Trade, actor: &str) -> Result<bool> {
    for c in &trade.changes {
        state.apply_event(DomainEvent::SlotAssigned {
            group_id: c.group_id.clone(),
            slot_index: c.slot_index,
            iso_year: c.iso_year,
            iso_week: c.iso_week,
            shift: c.shift,
            person_id: c.from.clone(),
            source: c.from_source.clone(),
            actor_id: Some(actor.to_owned()),
            previous_person_id: c.to.clone(),
        })?;
    }
    // Who took their turn back knows; anyone else gets a change notice.
    let actor_id = state.person_by_matrix_id(actor).map(|p| p.id.clone());
    for c in &trade.changes {
        if actor_id.is_some() && c.from == actor_id {
            state.mark_told(&c.group_id, c.slot_index, c.turn(), c.from.as_ref());
        }
    }
    trade.undone = true;
    Ok(true)
}

#[cfg(test)]
mod tests;
