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
//! state changes, `today` passed in; the Matrix side is at the end.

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
mod requests;

use early::{duty_of, early_text};
pub use early::{moved, swap_early, when};
use requests::{
    askable, back, display_name, needs_admins, next_turn_to_give, prune, request_duty,
    request_text, settle, take, Back, Taken,
};
pub use requests::{new_request, open_request};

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

// ── "Take it over? ✅" ────────────────────────────────────────────────────────

/// What `take` would say if `helper` stepped in on `req` now (🔄 with
/// `swap`). Nothing changes.
pub fn could_take(
    state: &State,
    req: &HelpRequest,
    helper: &str,
    swap: bool,
    today: NaiveDate,
) -> Taken {
    let mut probe = req.clone();
    if settle(state, &mut probe, today) || probe.status != HelpStatus::Open {
        return Taken::NotOpen;
    }
    if helper == req.requester {
        return Taken::Own;
    }
    if req.swap_only && !swap {
        return Taken::SwapOnly;
    }
    if swap && swap_give(state, req, helper, today).is_none() {
        return Taken::NothingToSwap;
    }
    Taken::Done
}

fn menu_turn(d: &Duty) -> MenuTurn {
    MenuTurn {
        group_id: d.group.id.clone(),
        slot_index: d.slot_index,
        iso_year: d.turn.year,
        iso_week: d.turn.week,
        shift: d.turn.shift,
    }
}

/// The turn of `helper` a 🔄 on `req` would hand the one asking.
fn swap_give(state: &State, req: &HelpRequest, helper: &str, today: NaiveDate) -> Option<Duty> {
    let duty = request_duty(state, req)?;
    let helper_id = state.person_by_matrix_id(helper)?.id.clone();
    let requester_id = state.person_by_matrix_id(&req.requester)?.id.clone();
    next_turn_to_give(state, &helper_id, &requester_id, &duty, today)
}

/// A question as it reads now.
///
/// ```text
/// 🙋 bob, take over **Kitchen · 13 – 19 Oct** from alice?
/// Tap ✅ to confirm.
/// ```
pub fn card_text(state: &State, card: &ConfirmCard, today: NaiveDate) -> String {
    let Some(req) = state.help_requests.get(&card.request_id) else {
        return "⌛ Not open any more.".to_owned();
    };
    let Some(duty) = request_duty(state, req) else {
        return "⌛ Not open any more.".to_owned();
    };
    let you = match state.person_by_matrix_id(&card.user_id) {
        Some(p) => view::user_link(p),
        None => view::user_id_link(&card.user_id),
    };
    let theirs = req.helper.as_deref() == Some(card.user_id.as_str())
        && matches!(req.status, HelpStatus::Taken | HelpStatus::Swapped);
    if card.status == CardStatus::Done || theirs {
        return format!("✅ Done. Thanks, {you}! 💛");
    }
    let what = format!("**{} · {}**", duty.place(), when(&duty));
    let name = display_name(state, &req.requester);
    let note = card
        .note
        .as_ref()
        .map(|n| format!("\n{n}"))
        .unwrap_or_default();
    let text = match could_take(state, req, &card.user_id, card.swap, today) {
        Taken::Done if card.swap => match swap_give(state, req, &card.user_id, today) {
            Some(give) => format!(
                "🔄 {you}, swap with {name}?\n➡️ You do {what}\n⬅️ {name} does your **{} · {}**\nTap ✅ to swap.",
                give.place(),
                when(&give)
            ),
            None => "⌛ Not open any more.".to_owned(),
        },
        Taken::Done => format!("🙋 {you}, take over {what} from {name}?\nTap ✅ to confirm."),
        Taken::NothingToSwap => {
            format!("🤷 {you}, you have no turn of that group left to swap.")
        }
        _ => {
            return match req.helper.as_deref() {
                Some(helper) if matches!(req.status, HelpStatus::Taken | HelpStatus::Swapped) => {
                    format!(
                        "⌛ {} was quicker. Thanks anyway!",
                        display_name(state, helper)
                    )
                }
                _ => "⌛ Not open any more.".to_owned(),
            }
        }
    };
    format!("{text}{note}")
}

// ── 🙋 Taking a turn over, nobody asked ──────────────────────────────────────

/// What taking a turn over did.
#[derive(Debug, PartialEq)]
pub enum TakeOver {
    /// Theirs now, from someone who is told by `notice` (a request record,
    /// `unasked`, to post: its ↩️ lets them keep it).
    Notice(Box<HelpRequest>),
    /// Theirs now; it had a 🆘 request (this event ID), now sorted.
    Sorted(String),
    /// Theirs now; nobody held it.
    Quiet,
    /// Someone else holds it than when they picked it: nothing changed.
    Changed,
    /// Done already: nothing changed.
    Done,
    /// Over: nothing changed.
    Over,
    /// Theirs already.
    Own,
}

/// `taker` (Matrix ID) takes `duty` over, nobody asked, as long as
/// `expected` still holds it (they saw it that way when they picked it).
pub fn take_over(
    state: &mut State,
    duty: &Duty,
    taker: &str,
    expected: Option<&PersonId>,
    today: NaiveDate,
) -> Result<TakeOver> {
    if duty.turn.dates(&duty.group.rhythm).1 < today {
        return Ok(TakeOver::Over);
    }
    if state.is_turn_slot_done(&duty.group, duty.slot_index, duty.turn) {
        return Ok(TakeOver::Done);
    }
    let current = holder(state, &duty.group, duty.slot_index, duty.turn);
    let taker_id = state.person_by_matrix_id(taker).map(|p| p.id.clone());
    if current.is_some() && current == taker_id {
        return Ok(TakeOver::Own);
    }
    if current.as_ref() != expected {
        return Ok(TakeOver::Changed);
    }
    // Asked for cover already: that request is the one that gets sorted.
    if let Some((id, req)) = open_request(state, duty)
        .filter(|(_, r)| !r.swap_only)
        .map(|(id, r)| (id.clone(), r.clone()))
    {
        let mut req = req;
        if take(state, &mut req, taker, false, today)? == Taken::Done {
            state.help_requests.insert(id.clone(), req);
            return Ok(TakeOver::Sorted(id));
        }
    }
    state.apply_event(DomainEvent::PersonCreated {
        person_id: uuid::Uuid::new_v4().to_string(),
        display_name: taker.into(),
        matrix_id: Some(taker.into()),
    })?;
    let taker_id = state
        .person_by_matrix_id(taker)
        .map(|p| p.id.clone())
        .ok_or_else(|| anyhow::anyhow!("{taker} has no person record"))?;
    let from_mxid = current
        .as_ref()
        .and_then(|id| state.person_by_id(id))
        .and_then(|p| p.matrix_id.clone());
    let mut trade = Trade::default();
    trade.changes.push(reassignment(
        state,
        &duty.group,
        duty.slot_index,
        duty.turn,
        &taker_id,
        false,
    ));
    apply(state, &trade, AssignmentSource::Takeover, taker)?;
    let Some(from) = from_mxid else {
        return Ok(TakeOver::Quiet);
    };
    let mut notice = new_request(duty, &from, None);
    notice.unasked = true;
    notice.status = HelpStatus::Taken;
    notice.helper = Some(taker.to_owned());
    notice.trade = Some(trade);
    Ok(TakeOver::Notice(Box::new(notice)))
}

// ── Matrix ────────────────────────────────────────────────────────────────────

/// Who of `mxids` is a Matrix ID.
fn user_ids(mxids: &[String]) -> Vec<OwnedUserId> {
    mxids.iter().filter_map(|m| m.parse().ok()).collect()
}

async fn content(ctx: &BotContext, room: &Room, text: &str, notify: &[String]) -> Message {
    let names = crate::names::labels(ctx, room, &format::extract_mxids(text)).await;
    format::addressed(text, &names, notify)
}

/// What a swap message (a request, a question, an early swap's note) shows, as a live message
/// (`tracked`): its text, whom it notifies, whom it notified when it was posted (an edit
/// notifies only who is new) and its buttons.
pub(crate) struct Swap {
    pub text: String,
    notify: Vec<String>,
    before: Vec<String>,
    buttons: &'static [&'static str],
}

/// A swap message as a live message's view, its pills labelled by `names`. An edit of it is
/// what [`edit_message`] pins.
pub(crate) fn view(swap: &Swap, names: &std::collections::HashMap<String, String>) -> View {
    View::new(format::addressed(&swap.text, names, &swap.notify))
        .buttons(swap.buttons)
        .notify(Notify::only_new(user_ids(&swap.before)))
}

/// The buttons under a request: ↩️ alone under a notice of a turn taken over unasked, 🔄 ↩️
/// under a swap, else 🙋 🔄 ↩️.
fn request_buttons(req: &HelpRequest) -> &'static [&'static str] {
    if req.unasked {
        &[UNDO]
    } else if req.swap_only {
        &[SWAP, UNDO]
    } else {
        &[TAKE, SWAP, UNDO]
    }
}

/// What the request `event` shows now: whom it notifies, edits notify who it did not mention
/// when it was posted.
pub(crate) fn request_swap(state: &State, event: &str) -> Option<Swap> {
    let req = state.help_requests.get(event)?;
    let (text, notify) = request_text(state, req);
    Some(Swap {
        text,
        notify,
        before: req.mentioned.clone(),
        buttons: request_buttons(req),
    })
}

/// What the question `event` shows now (`today`): it notifies nobody.
pub(crate) fn question_swap(state: &State, event: &str, today: NaiveDate) -> Option<Swap> {
    let card = state.confirm_cards.get(event)?;
    Some(Swap {
        text: card_text(state, card, today),
        notify: Vec::new(),
        before: Vec::new(),
        buttons: &["✅"],
    })
}

/// What the note of the early swap `event` shows now: an edit notifies nobody.
pub(crate) fn early_swap(state: &State, event: &str) -> Option<Swap> {
    let swap = state.early_swaps.get(event)?;
    Some(Swap {
        text: early_text(state, swap),
        notify: Vec::new(),
        before: Vec::new(),
        buttons: &[UNDO],
    })
}

/// The edit of a swap message `id` to `text`, notifying who of `notify` wasn't in `before`:
/// what `live` sends for [`view`].
#[cfg(test)]
fn edit_message(
    id: &EventId,
    text: &str,
    names: &std::collections::HashMap<String, String>,
    notify: &[String],
    before: &[String],
) -> Message {
    format::addressed(text, names, notify).edit(id, Notify::only_new(user_ids(before)))
}

/// `text` for `user`, as a reply to `to`: it pings them.
fn reply_message(to: &EventId, user: &str, text: &str) -> Message {
    format::message(&format!("{user} {text}")).reply_to(to)
}

/// A short answer to `user`, as a reply to `to`, under `key`.
async fn reply(room: &Room, to: &str, user: &str, text: &str, key: &SendKey) {
    let Ok(id) = to.parse::<OwnedEventId>() else {
        return;
    };
    let content = reply_message(&id, user, text);
    if let Err(e) = mxbot_common::send::post(room, &content, key).await {
        tracing::warn!("Failed to answer a swap reaction: {e}");
    }
}

/// The buttons `keys` under `event_id`, which the bot posted showing `message` (under `key`, so
/// that the same post again adds none), and `live` told what it shows.
async fn seed(
    ctx: &BotContext,
    room: &Room,
    event_id: &OwnedEventId,
    message: &Message,
    keys: &[&str],
    key: &SendKey,
) {
    let buttons = reaction::seed(room, event_id, keys, key).await;
    crate::tracked::posted_by_the_bot(ctx, room.room_id(), event_id, message, buttons);
}

async fn save(ctx: &BotContext, state: &mut State) -> bool {
    match state.save(&ctx.state_path).await {
        Ok(()) => true,
        Err(e) => {
            tracing::error!("Failed to save a swap: {e}");
            false
        }
    }
}

async fn refresh_plan(ctx: &BotContext, room: &Room) {
    let (year, week) = crate::state::current_iso_week();
    crate::scheduler::refresh_pinned_plan(ctx, room, year, week).await;
}

/// Tell whoever an early swap moved (under `key`), and keep the message for ↩️.
pub async fn post_early_swap(
    ctx: &BotContext,
    room: &Room,
    cleaner: &str,
    trade: Trade,
    reaction_id: Option<String>,
    key: &SendKey,
) {
    let (text, notify, record) = {
        let state = ctx.state.lock().await;
        let mut record = EarlySwap {
            moved: moved(&state, &trade),
            trade,
            cleaner: cleaner.to_owned(),
            reaction_id,
            rendered: String::new(),
        };
        record.rendered = early_text(&state, &record);
        (record.rendered.clone(), record.moved.clone(), record)
    };
    let message = content(ctx, room, &text, &notify).await;
    let event_id = match mxbot_common::send::post(room, &message, key).await {
        Ok(event_id) => event_id,
        Err(e) => {
            tracing::warn!("Failed to tell about an early swap: {e}");
            return;
        }
    };
    {
        let mut state = ctx.state.lock().await;
        state.early_swaps.insert(event_id.to_string(), record);
        save(ctx, &mut state).await;
    }
    seed(
        ctx,
        room,
        &event_id,
        &message,
        &[UNDO],
        &key.part("buttons"),
    )
    .await;
}

/// Post a request for `req` in the cleaning room, under `key`.
pub async fn post_request(
    ctx: &BotContext,
    room: &Room,
    mut req: HelpRequest,
    key: &SendKey,
) -> Option<OwnedEventId> {
    let (text, notify) = request_text(&*ctx.state.lock().await, &req);
    let message = content(ctx, room, &text, &notify).await;
    let event_id = match mxbot_common::send::post(room, &message, key).await {
        Ok(event_id) => event_id,
        Err(e) => {
            tracing::warn!("Failed to post a 🆘 request: {e}");
            return None;
        }
    };
    let buttons = request_buttons(&req);
    req.rendered = text;
    req.mentioned = notify;
    {
        let mut state = ctx.state.lock().await;
        state.help_requests.insert(event_id.to_string(), req);
        save(ctx, &mut state).await;
    }
    seed(
        ctx,
        room,
        &event_id,
        &message,
        buttons,
        &key.part("buttons"),
    )
    .await;
    Some(event_id)
}

/// A reaction in the cleaning room that may be about swapping: 🆘 on the
/// plan or a reminder; 🙋, 🔄 or ↩️ on a request; ↩️ on an early swap.
/// Returns, when it was one of these (and so needs nothing else), what became of it. What it
/// sends goes out under `tap`, the tap's own key.
pub async fn on_reaction(
    ctx: &BotContext,
    room: &Room,
    reaction_id: &EventId,
    sender: &UserId,
    reacted_to: &str,
    key: &str,
    tap: &SendKey,
) -> Option<Outcome> {
    let what = {
        let state = ctx.state.lock().await;
        let on_request = state.help_requests.contains_key(reacted_to);
        let plan_week = state.weekly_plan_event_ids.get(reacted_to).copied();
        if state.confirm_cards.contains_key(reacted_to) && is_confirm(key) {
            Some(Tap::Confirm)
        } else if on_request && is_undo(key) {
            Some(Tap::Request)
        } else if on_request && (is_take(key) || is_swap(key)) {
            Some(Tap::Offer(is_swap(key)))
        } else if state.early_swaps.contains_key(reacted_to) && is_undo(key) {
            Some(Tap::EarlyUndo)
        } else if is_ask(key) {
            match plan_week {
                Some(week) => Some(Tap::Ask(week, true, false)),
                None => state
                    .reminder_messages
                    .get(reacted_to)
                    .map(|r| Tap::Ask((r.iso_year, r.iso_week), false, false)),
            }
        } else if is_swap(key) && plan_week.is_some() {
            plan_week.map(|week| Tap::Ask(week, true, true))
        } else if is_take(key) && plan_week.is_some() {
            Some(Tap::TakeMenu)
        } else {
            None
        }
    };
    let what = what?;
    let today = crate::state::today();
    match what {
        Tap::Ask(week, on_plan, swap) => {
            let asking = Asking {
                week,
                on_plan,
                swap,
            };
            ask(
                ctx,
                room,
                reaction_id,
                sender,
                reacted_to,
                asking,
                today,
                tap,
            )
            .await;
            if swap {
                // 🔄 is a button; 🆘 stays, taking it back withdraws.
                consume(room, reaction_id).await;
            }
        }
        Tap::Request => on_request(ctx, room, sender, reacted_to, today, tap).await,
        Tap::Offer(swap) => {
            offer(ctx, room, sender, reacted_to, swap, today, tap).await;
            consume(room, reaction_id).await;
        }
        Tap::Confirm => {
            confirm(ctx, room, reaction_id, sender, reacted_to, today).await;
            consume(room, reaction_id).await;
        }
        Tap::TakeMenu => {
            if let Outcome::RetryIn(after) = take_menu(ctx, room, sender, reacted_to, tap).await {
                return Some(Outcome::RetryIn(after));
            }
            consume(room, reaction_id).await;
        }
        Tap::EarlyUndo => {
            undo_early(ctx, room, sender.as_str(), reacted_to, None, today, tap).await
        }
    }
    Some(Outcome::Done)
}

/// What a 🆘 or 🔄 on the plan or a reminder asks for.
struct Asking {
    week: (i32, u32),
    /// On the plan: its week and the next.
    on_plan: bool,
    /// 🔄: a swap only.
    swap: bool,
}

enum Tap {
    /// 🆘 on the plan (`true`) or a reminder of that week; 🔄 on the plan
    /// (`true`, `true`).
    Ask((i32, u32), bool, bool),
    /// ↩️ on a request.
    Request,
    /// 🙋 or 🔄 (`true`) on a request: ask them to confirm.
    Offer(bool),
    /// ✅ on a "Take it over?" question.
    Confirm,
    /// 🙋 on the plan: the menu of turns to take over.
    TakeMenu,
    EarlyUndo,
}

/// Take a button press back, so the button can be pressed again.
async fn consume(room: &Room, reaction_id: &EventId) {
    crate::onboarding::consume_tap(room, &reaction_id.to_owned()).await;
}

/// 🙋 or 🔄 (`swap`) on request `request_id`: ask the sender to confirm
/// with a ✅, or say why not.
async fn offer(
    ctx: &BotContext,
    room: &Room,
    sender: &UserId,
    request_id: &str,
    swap: bool,
    today: NaiveDate,
    key: &SendKey,
) {
    let who = sender.as_str();
    let (check, swap_only, asked_already) = {
        let state = ctx.state.lock().await;
        let Some(req) = state.help_requests.get(request_id) else {
            return;
        };
        let asked_already = state.confirm_cards.values().any(|c| {
            c.user_id == who
                && c.request_id == request_id
                && c.swap == swap
                && c.status == CardStatus::Asking
        });
        (
            could_take(&state, req, who, swap, today),
            req.swap_only,
            asked_already,
        )
    };
    let answer = match check {
        Taken::Done if asked_already => return,
        Taken::Done => None,
        Taken::Own => Some("🙃 That's your own request. ↩️ withdraws it."),
        Taken::NothingToSwap if swap_only => {
            Some("🤷 You have no upcoming turn in that group to swap.")
        }
        Taken::NothingToSwap => {
            Some("🤷 You have no upcoming turn in that group to swap. 🙋 takes it over instead.")
        }
        Taken::SwapOnly => {
            Some("🔄 This one is a swap: 🔄 takes it and gives them your next turn.")
        }
        Taken::NotOpen => Some("⌛ That one is sorted already."),
    };
    if let Some(text) = answer {
        reply(room, request_id, who, text, &key.part("answer")).await;
        return;
    }
    let mut card = ConfirmCard {
        user_id: who.to_owned(),
        request_id: request_id.to_owned(),
        swap,
        give: None,
        note: None,
        noted_tap: None,
        status: CardStatus::Asking,
        rendered: String::new(),
    };
    {
        let state = ctx.state.lock().await;
        if swap {
            card.give = state
                .help_requests
                .get(request_id)
                .and_then(|req| swap_give(&state, req, who, today))
                .map(|d| menu_turn(&d));
        }
        card.rendered = card_text(&state, &card, today);
    }
    let Ok(request_event) = request_id.parse::<OwnedEventId>() else {
        return;
    };
    let names = crate::names::labels(ctx, room, &format::extract_mxids(&card.rendered)).await;
    let shows = format::addressed(&card.rendered, &names, &[]);
    let message = shows.clone().reply_to(&request_event);
    let key = key.part("question");
    let event_id = match mxbot_common::send::post(room, &message, &key).await {
        Ok(event_id) => event_id,
        Err(e) => {
            tracing::warn!("Failed to ask to confirm a takeover: {e}");
            return;
        }
    };
    {
        let mut state = ctx.state.lock().await;
        state.confirm_cards.insert(event_id.to_string(), card);
        if !save(ctx, &mut state).await {
            return;
        }
    }
    seed(ctx, room, &event_id, &shows, &["✅"], &key.part("buttons")).await;
}

/// ✅ on question `card_id`: by the one asked, it goes through (if it still
/// can; the question then says why not). Anyone else's ✅ does nothing.
async fn confirm(
    ctx: &BotContext,
    room: &Room,
    reaction_id: &EventId,
    sender: &UserId,
    card_id: &str,
    today: NaiveDate,
) {
    let request_id = {
        let mut state = ctx.state.lock().await;
        let Some(mut card) = state.confirm_cards.get(card_id).cloned() else {
            return;
        };
        if card.user_id != sender.as_str()
            || card.status != CardStatus::Asking
            || card.noted_tap.as_deref() == Some(reaction_id.as_str())
        {
            return;
        }
        let Some(mut req) = state.help_requests.get(&card.request_id).cloned() else {
            return;
        };
        // A swap goes through only with the turn it showed.
        let give = card
            .swap
            .then(|| swap_give(&state, &req, sender.as_str(), today))
            .flatten()
            .map(|d| menu_turn(&d));
        if card.swap && give.is_some() && give != card.give {
            card.give = give;
            card.note = Some("🔀 That changed, see above. ✅ again if it suits you.".to_owned());
            // This ✅ saw the old turn: handed over again, it confirms nothing.
            card.noted_tap = Some(reaction_id.to_string());
            let request_id = card.request_id.clone();
            state.confirm_cards.insert(card_id.to_owned(), card);
            if save(ctx, &mut state).await {
                drop(state);
                update_cards(ctx, room, Some(&request_id)).await;
            }
            return;
        }
        card.note = None;
        match take(&mut state, &mut req, sender.as_str(), card.swap, today) {
            Ok(Taken::Done) => {
                card.status = CardStatus::Done;
                state.help_requests.insert(card.request_id.clone(), req);
            }
            Ok(_) => {}
            Err(e) => {
                tracing::error!("A confirmed takeover failed: {e}");
                return;
            }
        }
        let request_id = card.request_id.clone();
        state.confirm_cards.insert(card_id.to_owned(), card);
        if !save(ctx, &mut state).await {
            return;
        }
        request_id
    };
    update_request(ctx, room, &request_id).await;
    refresh_plan(ctx, room).await;
}

/// 🙋 on the plan (`plan_id`): the sender's menu of turns to take over, in
/// their private chat if they have one, else under the plan. While the server cannot say
/// whether their chat is private: nothing yet, handed back for later.
async fn take_menu(
    ctx: &BotContext,
    room: &Room,
    sender: &UserId,
    plan_id: &str,
    key: &SendKey,
) -> Outcome {
    let private =
        match crate::help_board::private_chat(ctx, &room.client(), &sender.to_owned()).await {
            Found::Private(chat) => Some(chat),
            Found::None => None,
            Found::Unsure => return crate::private::ask_again(),
        };
    let target = private.as_ref().unwrap_or(room);
    let relation = match (&private, plan_id.parse::<OwnedEventId>()) {
        (None, Ok(plan)) => Some(crate::commands::Answer::Reply(plan)),
        _ => None,
    };
    match crate::turn_menu::post_take(ctx, target, sender, relation, &key.part("menu")).await {
        Ok(true) => {}
        Ok(false) => {
            reply(
                room,
                plan_id,
                sender.as_str(),
                crate::turn_menu::NOTHING_TO_TAKE,
                &key.part("answer"),
            )
            .await
        }
        Err(e) => tracing::warn!("Failed to post a take menu: {e}"),
    }
    Outcome::Done
}

/// Bring the questions about `request_id` (all, without one) up to date: edited where what
/// they show changed (`tracked`, which keeps `rendered` once the edit is out).
pub(crate) async fn update_cards(ctx: &BotContext, room: &Room, request_id: Option<&str>) {
    let today = crate::state::today();
    let stale: Vec<String> = {
        let state = ctx.state.lock().await;
        state
            .confirm_cards
            .iter()
            .filter(|(_, c)| request_id.is_none_or(|r| c.request_id == r))
            .filter(|(_, c)| card_text(&state, c, today) != c.rendered)
            .map(|(id, _)| id.clone())
            .collect()
    };
    for id in stale {
        crate::tracked::update(ctx, &crate::tracked::question(&id), room.room_id()).await;
    }
}

/// 🆘 (or 🔄) on the plan (its week and the next) or a reminder of its
/// week: a request for the sender's open turn. Several on the plan: their
/// menu to pick one; several on a reminder: a request each.
#[allow(clippy::too_many_arguments)]
async fn ask(
    ctx: &BotContext,
    room: &Room,
    reaction_id: &EventId,
    sender: &UserId,
    reacted_to: &str,
    asking: Asking,
    today: NaiveDate,
    key: &SendKey,
) {
    let Asking {
        week,
        on_plan,
        swap,
    } = asking;
    let (fresh, asked) = {
        let state = ctx.state.lock().await;
        // This tap asked already (handed over again): its requests stand.
        if state
            .help_requests
            .values()
            .any(|r| r.tap.as_deref() == Some(reaction_id.as_str()))
        {
            return;
        }
        let mut weeks = vec![week];
        if on_plan {
            weeks.push(crate::state::add_weeks(week.0, week.1, 1));
        }
        let duties: Vec<Duty> = state
            .person_by_matrix_id(sender.as_str())
            .map(|p| {
                weeks
                    .iter()
                    .flat_map(|w| askable(&state, &p.id, *w, today))
                    .collect()
            })
            .unwrap_or_default();
        let asked = duties.len();
        let fresh: Vec<HelpRequest> = duties
            .iter()
            .filter(|d| open_request(&state, d).is_none())
            .map(|d| {
                // A 🔄 is consumed: its reaction can't withdraw.
                let trigger = (!swap).then(|| reaction_id.to_string());
                let mut req = new_request(d, sender.as_str(), trigger);
                req.swap_only = swap;
                req.tap = Some(reaction_id.to_string());
                req
            })
            .collect();
        (fresh, asked)
    };
    if asked == 0 {
        let text = if on_plan {
            "🤷 Nothing open of yours this week or next. Later turns: 📅 !next"
        } else {
            "🤷 Nothing open of yours this week."
        };
        reply(room, reacted_to, sender.as_str(), text, &key.part("answer")).await;
        return;
    }
    if fresh.is_empty() {
        reply(
            room,
            reacted_to,
            sender.as_str(),
            "☝️ You already asked, see your 🆘 above.",
            &key.part("answer"),
        )
        .await;
        return;
    }
    if on_plan && fresh.len() > 1 {
        let menu = {
            let state = ctx.state.lock().await;
            crate::turn_menu::new_menu(
                &state,
                sender.as_str(),
                room.room_id().as_str(),
                crate::turn_menu::DEFAULT,
            )
        };
        if let (Some(mut menu), Ok(plan)) = (menu, reacted_to.parse::<OwnedEventId>()) {
            menu.feedback = Some(if swap {
                "🤔 Which one? Tap its number, then 🔄.".to_owned()
            } else {
                "🤔 Which one? Tap its number, then 🆘.".to_owned()
            });
            let relation = Some(crate::commands::Answer::Reply(plan));
            if let Err(e) =
                crate::turn_menu::post_menu(ctx, room, menu, relation, &key.part("menu")).await
            {
                tracing::warn!("Failed to post a turn menu for a 🆘: {e}");
            }
            return;
        }
    }
    for (n, req) in fresh.into_iter().enumerate() {
        post_request(ctx, room, req, &key.part("request").part(n)).await;
    }
}

/// ↩️ on a request: withdraw it (the one asking), or undo the handover
/// (either of the two), or keep a turn taken over unasked (its holder).
async fn on_request(
    ctx: &BotContext,
    room: &Room,
    sender: &UserId,
    request_id: &str,
    today: NaiveDate,
    key: &SendKey,
) {
    let who = sender.as_str();
    let mut state = ctx.state.lock().await;
    let Some(mut req) = state.help_requests.get(request_id).cloned() else {
        return;
    };
    let before = req.clone();
    let too_late = match back(&mut state, &mut req, who, today) {
        Ok(outcome) => outcome == Back::TooLate,
        Err(e) => {
            tracing::error!("A swap tap failed: {e}");
            return;
        }
    };
    let changed = req != before;
    // Who an undo leaves holding or losing the turn without having done it:
    // the edit wouldn't notify them (they were in the first message), so a
    // reply does.
    let what = request_duty(&state, &req).map(|d| format!("**{} · {}**", d.place(), when(&d)));
    let handed_over = matches!(before.status, HelpStatus::Taken | HelpStatus::Swapped);
    let tell = match (&what, changed && handed_over, req.status) {
        (Some(what), true, HelpStatus::Withdrawn) if req.unasked && req.given_back => Some((
            req.requester.clone(),
            format!("↩️ it's yours again: {what}"),
        )),
        (Some(_), true, HelpStatus::Withdrawn) if req.unasked => None,
        (Some(what), true, HelpStatus::Withdrawn) => before.helper.clone().map(|helper| {
            (
                helper,
                format!(
                    "↩️ {} does {what} after all. Thanks anyway! 💛",
                    display_name(&state, &req.requester)
                ),
            )
        }),
        (Some(what), true, HelpStatus::Open) => Some((
            req.requester.clone(),
            format!(
                "↩️ {} can't after all: {what} is yours again. Your 🆘 is open.",
                before
                    .helper
                    .as_deref()
                    .map(|h| display_name(&state, h))
                    .unwrap_or_default()
            ),
        )),
        _ => None,
    };
    if changed {
        state.help_requests.insert(request_id.to_owned(), req);
        if !save(ctx, &mut state).await {
            return;
        }
    }
    drop(state);
    if let Some((user, text)) = tell {
        reply(room, request_id, &user, &text, &key.part("told")).await;
    }
    if too_late {
        reply(
            room,
            request_id,
            who,
            "⌛ Too late, it has started.",
            &key.part("too-late"),
        )
        .await;
    }
    if changed {
        update_request(ctx, room, request_id).await;
        refresh_plan(ctx, room).await;
    }
}

/// Bring a request's message up to date (edited where what it shows changed, `tracked`), and
/// the questions about it.
pub(crate) async fn update_request(ctx: &BotContext, room: &Room, request_id: &str) {
    let changed = {
        let state = ctx.state.lock().await;
        let Some(req) = state.help_requests.get(request_id) else {
            return;
        };
        request_text(&state, req).0 != req.rendered
    };
    if changed {
        crate::tracked::update(ctx, &crate::tracked::request(request_id), room.room_id()).await;
    }
    update_cards(ctx, room, Some(request_id)).await;
}

/// ↩️ on an early swap (by the cleaner or one moved), or the ✅ behind it
/// taken back (`reaction`, by the cleaner): swap back.
async fn undo_early(
    ctx: &BotContext,
    room: &Room,
    who: &str,
    notice_id: &str,
    reaction: Option<&str>,
    today: NaiveDate,
    key: &SendKey,
) {
    let mut state = ctx.state.lock().await;
    let Some(mut swap) = state.early_swaps.get(notice_id).cloned() else {
        return;
    };
    let allowed =
        swap.cleaner == who || (reaction.is_none() && swap.moved.iter().any(|m| m == who));
    if !allowed || swap.trade.undone {
        return;
    }
    match undo(&mut state, &mut swap.trade, who, today) {
        Ok(true) => {}
        Ok(false) => {
            drop(state);
            if reaction.is_none() {
                reply(
                    room,
                    notice_id,
                    who,
                    "⌛ Too late, it has started.",
                    &key.part("too-late"),
                )
                .await;
            }
            return;
        }
        Err(e) => {
            tracing::error!("Swapping back failed: {e}");
            return;
        }
    }
    state.early_swaps.insert(notice_id.to_owned(), swap);
    if !save(ctx, &mut state).await {
        return;
    }
    drop(state);
    crate::tracked::update(ctx, &crate::tracked::early(notice_id), room.room_id()).await;
    refresh_plan(ctx, room).await;
}

/// A reaction taken back (`redacted_id`, by `sender`): a ✅ behind an early
/// swap swaps back; a 🆘 withdraws its open requests.
pub async fn on_redaction(ctx: &BotContext, room: &Room, sender: &str, redacted_id: &str) {
    let today = crate::state::today();
    let (early, requests) = {
        let mut state = ctx.state.lock().await;
        let early = state
            .early_swaps
            .iter()
            .find(|(_, s)| s.reaction_id.as_deref() == Some(redacted_id))
            .map(|(id, _)| id.clone());
        let mut requests = Vec::new();
        for (id, req) in state.help_requests.iter_mut() {
            if req.trigger.as_deref() == Some(redacted_id)
                && req.requester == sender
                && req.status == HelpStatus::Open
            {
                req.status = HelpStatus::Withdrawn;
                requests.push(id.clone());
            }
        }
        if !requests.is_empty() && !save(ctx, &mut state).await {
            return;
        }
        (early, requests)
    };
    if let Some(notice) = early {
        // a ✅ taken back: it says nothing
        undo_early(
            ctx,
            room,
            sender,
            &notice,
            Some(redacted_id),
            today,
            &SendKey::fresh(),
        )
        .await;
    }
    for id in requests {
        update_request(ctx, room, &id).await;
    }
}

/// Close requests that settled otherwise, tell the admins about open ones
/// whose turn has started (`nudge`), and forget old ones.
pub async fn tidy(ctx: &BotContext, room: &Room, nudge: bool) {
    let today = crate::state::today();
    let (stale, nudges) = {
        let mut state = ctx.state.lock().await;
        let mut changed = prune(&mut state, today);
        let mut requests = std::mem::take(&mut state.help_requests);
        let mut nudges = Vec::new();
        for (id, req) in requests.iter_mut() {
            changed |= settle(&state, req, today);
            if nudge && needs_admins(&state, req, today, chrono::Utc::now()) {
                req.admins_told = true;
                changed = true;
                nudges.push((id.clone(), request_duty(&state, req).map(|d| d.label())));
            }
        }
        state.help_requests = requests;
        if changed && !save(ctx, &mut state).await {
            return;
        }
        let stale: Vec<String> = state
            .help_requests
            .iter()
            .filter(|(_, r)| request_text(&state, r).0 != r.rendered)
            .map(|(id, _)| id.clone())
            .collect();
        (stale, nudges)
    };
    for id in stale {
        update_request(ctx, room, &id).await;
    }
    let mut admins: Vec<String> = ctx
        .admin_users
        .current()
        .iter()
        .map(|u| u.to_string())
        .collect();
    admins.sort();
    if nudges.is_empty() || admins.is_empty() {
        return;
    }
    for (id, label) in nudges {
        let Ok(event_id) = id.parse::<OwnedEventId>() else {
            continue;
        };
        let text = nudge_text(label.as_deref(), &admins);
        let names = crate::names::labels(ctx, room, &admins).await;
        let message = nudge_message(&event_id, &text, &names, &admins);
        if let Err(e) = mxbot_common::send::post(room, &message, &SendKey::fresh()).await {
            tracing::warn!("Failed to tell the admins about a 🆘: {e}");
        }
    }
}

/// Asks the admins to sort out a 🆘 nobody took (`label`: the turn).
fn nudge_text(label: Option<&str>, admins: &[String]) -> String {
    format!(
        "👀 Still nobody for **{}**.\n{}, can you sort it? (!plan assign)",
        label.unwrap_or_default(),
        admins.join(" ")
    )
}

/// [`nudge_text`] as a reply to the request `to`, pinging the admins.
fn nudge_message(
    to: &EventId,
    text: &str,
    names: &std::collections::HashMap<String, String>,
    admins: &[String],
) -> Message {
    format::addressed(text, names, admins).reply_to(to)
}

#[cfg(test)]
mod tests;
