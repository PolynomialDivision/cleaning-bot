//! Taking a turn over from the turn menu: what it would do (the "Take it over? ✅" card), and
//! doing it, asked or not.

use super::*;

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

pub(super) fn menu_turn(d: &Duty) -> MenuTurn {
    MenuTurn {
        group_id: d.group.id.clone(),
        slot_index: d.slot_index,
        iso_year: d.turn.year,
        iso_week: d.turn.week,
        shift: d.turn.shift,
    }
}

/// The turn of `helper` a 🔄 on `req` would hand the one asking.
pub(super) fn swap_give(
    state: &State,
    req: &HelpRequest,
    helper: &str,
    today: NaiveDate,
) -> Option<Duty> {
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
