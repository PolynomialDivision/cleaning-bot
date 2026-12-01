//! 🆘 Who steps in? Asking the room to cover a turn, taking it over (🙋, 🔄), handing it back
//! (↩️), and what the request says.

use super::*;

// ── 🆘 Who steps in? ──────────────────────────────────────────────────────────

/// `person_id`'s turns in `week` that a 🆘 asks cover for: not done, not over.
pub fn askable(
    state: &State,
    person_id: &PersonId,
    (year, week): (i32, u32),
    today: NaiveDate,
) -> Vec<Duty> {
    let mut duties = Vec::new();
    for group in state.cleaning_groups.iter().filter(|g| g.is_active) {
        for turn in state.turns_in_week(group, year, week) {
            if turn.dates(&group.rhythm).1 < today {
                continue;
            }
            for slot_index in state.held_slots(group, person_id, turn) {
                if !state.is_turn_slot_done(group, slot_index, turn) {
                    duties.push(Duty {
                        group: group.clone(),
                        slot_index,
                        turn,
                    });
                }
            }
        }
    }
    duties
}

/// The open request about `duty`, if there is one.
pub fn open_request<'s>(state: &'s State, duty: &Duty) -> Option<(&'s String, &'s HelpRequest)> {
    state.help_requests.iter().find(|(_, r)| {
        r.status == HelpStatus::Open
            && r.group_id == duty.group.id
            && r.slot_index == duty.slot_index
            && r.turn() == duty.turn
    })
}

pub fn new_request(duty: &Duty, requester: &str, trigger: Option<String>) -> HelpRequest {
    HelpRequest {
        tap: None,
        requester: requester.to_owned(),
        group_id: duty.group.id.clone(),
        slot_index: duty.slot_index,
        iso_year: duty.turn.year,
        iso_week: duty.turn.week,
        shift: duty.turn.shift,
        status: HelpStatus::Open,
        helper: None,
        trade: None,
        trigger,
        swap_only: false,
        admins_told: false,
        mentioned: Vec::new(),
        unasked: false,
        given_back: false,
        asked_at: Some(chrono::Utc::now()),
        rendered: String::new(),
    }
}

pub(super) fn request_duty(state: &State, req: &HelpRequest) -> Option<Duty> {
    Some(Duty {
        group: state.group_by_id(&req.group_id)?.clone(),
        slot_index: req.slot_index,
        turn: req.turn(),
    })
}

/// Everyone a new request about `req` notifies: the group's members but
/// the one asking.
pub fn request_pings(state: &State, req: &HelpRequest) -> Vec<String> {
    let Some(group) = state.group_by_id(&req.group_id) else {
        return Vec::new();
    };
    state
        .members_of(group)
        .into_iter()
        .filter_map(|p| p.matrix_id.clone())
        .filter(|mxid| mxid != &req.requester)
        .collect()
}

fn requester_link(state: &State, req: &HelpRequest) -> String {
    match state.person_by_matrix_id(&req.requester) {
        Some(p) => view::user_link(p),
        None => view::user_id_link(&req.requester),
    }
}

/// `mxid`'s name, or the ID itself.
pub(super) fn display_name(state: &State, mxid: &str) -> String {
    state
        .person_by_matrix_id(mxid)
        .map(|p| crate::format::literal(&p.display_name))
        .unwrap_or_else(|| mxid.to_owned())
}

fn helper_link(state: &State, req: &HelpRequest) -> String {
    let mxid = req.helper.as_deref().unwrap_or_default();
    match state.person_by_matrix_id(mxid) {
        Some(p) => view::user_link(p),
        None => view::user_id_link(mxid),
    }
}

/// A request as it reads now, and whom it notifies.
///
/// ```text
/// 🆘 **Who takes over?** alice can't make it:
/// **2nd Floor / Tannhof · Thu–Sun (8 – 11 Oct)**
/// 🙋 I'll do it
/// 🔄 swap: you take it, alice takes your next one
/// alice: ↩️ if you can after all
/// @bob @carl
/// ```
pub fn request_text(state: &State, req: &HelpRequest) -> (String, Vec<String>) {
    let Some(duty) = request_duty(state, req) else {
        return ("⌛ Closed. That group is gone.".to_owned(), Vec::new());
    };
    let what = format!("**{} · {}**", duty.place(), when(&duty));
    let asker = requester_link(state, req);
    match req.status {
        HelpStatus::Open => {
            let pings = request_pings(state, req);
            let name = display_name(state, &req.requester);
            let mut lines = if req.swap_only {
                vec![
                    format!("🔄 **Who swaps?** {asker} would like to swap:"),
                    what,
                    format!("🔄 you do this, {name} does your next one"),
                    format!("{name}: ↩️ to cancel"),
                ]
            } else {
                vec![
                    format!("🆘 **Who takes over?** {asker} can't make it:"),
                    what,
                    "🙋 I'll do it".to_owned(),
                    format!("🔄 swap: you do this, {name} does your next one"),
                    format!("{name}: ↩️ to cancel"),
                ]
            };
            if !pings.is_empty() {
                lines.push(pings.join(" "));
            }
            (lines.join("\n"), pings)
        }
        HelpStatus::Taken if req.unasked => {
            let name = display_name(state, &req.requester);
            let mut text = format!(
                "🙋 {} takes over {what} from {asker}. Thanks! 💛",
                helper_link(state, req),
            );
            if req
                .trade
                .as_ref()
                .is_some_and(|t| keepable(state, t, crate::state::today()))
            {
                text.push_str(&format!("\n{name}: ↩️ to keep it"));
            }
            (text, vec![req.requester.clone()])
        }
        HelpStatus::Withdrawn if req.unasked && req.given_back => (
            format!(
                "↩️ {} gives {what} back to {asker}.",
                helper_link(state, req)
            ),
            vec![req.requester.clone()],
        ),
        HelpStatus::Withdrawn if req.unasked => (
            format!(
                "↩️ {asker} keeps {what}. Thanks anyway, {}! 💛",
                helper_link(state, req)
            ),
            req.helper.iter().cloned().collect(),
        ),
        HelpStatus::Taken => (
            format!(
                "✅ **Sorted!** {} does {what} for {asker}. Thanks! 💛\n↩️ to undo, until it starts",
                helper_link(state, req),
            ),
            vec![req.requester.clone()],
        ),
        HelpStatus::Swapped => {
            let mut lines = vec![
                "✅ **Swapped!** Thanks! 💛".to_owned(),
                format!("➡️ {} does {what}", helper_link(state, req)),
            ];
            if let Some(d) = req
                .trade
                .as_ref()
                .and_then(|t| t.changes.get(1))
                .and_then(|c| duty_of(state, c))
            {
                lines.push(format!("⬅️ {asker} does **{} · {}**", d.place(), when(&d)));
            }
            lines.push("↩️ to undo, until it starts".to_owned());
            (lines.join("\n"), vec![req.requester.clone()])
        }
        HelpStatus::Withdrawn if req.swap_only => (
            format!("👍 {asker} keeps {what} after all."),
            Vec::new(),
        ),
        HelpStatus::Withdrawn => (
            format!("👍 {asker} can make it after all: {what}."),
            Vec::new(),
        ),
        HelpStatus::Closed => {
            let done = state.is_turn_slot_done(&duty.group, duty.slot_index, duty.turn);
            (
                if done {
                    format!("✨ {what} got done. Closed.")
                } else {
                    format!("⌛ Closed: {what} ({asker}).")
                },
                Vec::new(),
            )
        }
    }
}

/// What a 🙋 or 🔄 on a request did.
#[derive(Debug, PartialEq)]
pub enum Taken {
    /// Handed over (and, with 🔄, a turn handed back).
    Done,
    /// Not open (anymore): nothing changed.
    NotOpen,
    /// The one asking tapped it themselves.
    Own,
    /// 🔄, but the helper has no upcoming turn of that group to give.
    NothingToSwap,
    /// 🙋 on a request that only asks for a swap.
    SwapOnly,
}

/// `helper` (Matrix ID) steps in on `req`, with `swap`, giving their next
/// turn of the group for it.
pub fn take(
    state: &mut State,
    req: &mut HelpRequest,
    helper: &str,
    swap: bool,
    today: NaiveDate,
) -> Result<Taken> {
    if settle(state, req, today) || req.status != HelpStatus::Open {
        return Ok(Taken::NotOpen);
    }
    if helper == req.requester {
        return Ok(Taken::Own);
    }
    if req.swap_only && !swap {
        return Ok(Taken::SwapOnly);
    }
    let Some(duty) = request_duty(state, req) else {
        return Ok(Taken::NotOpen);
    };
    state.apply_event(DomainEvent::PersonCreated {
        person_id: uuid::Uuid::new_v4().to_string(),
        display_name: helper.into(),
        matrix_id: Some(helper.into()),
    })?;
    let helper_id = state
        .person_by_matrix_id(helper)
        .map(|p| p.id.clone())
        .ok_or_else(|| anyhow::anyhow!("{helper} has no person record"))?;
    let requester_id = state
        .person_by_matrix_id(&req.requester)
        .map(|p| p.id.clone())
        .ok_or_else(|| anyhow::anyhow!("{} has no person record", req.requester))?;
    let mut trade = Trade::default();
    trade.changes.push(reassignment(
        state,
        &duty.group,
        duty.slot_index,
        duty.turn,
        &helper_id,
        false,
    ));
    if swap {
        let Some(give) = next_turn_to_give(state, &helper_id, &requester_id, &duty, today) else {
            return Ok(Taken::NothingToSwap);
        };
        trade.changes.push(reassignment(
            state,
            &give.group,
            give.slot_index,
            give.turn,
            &requester_id,
            false,
        ));
    }
    let source = if swap {
        AssignmentSource::Swap
    } else {
        AssignmentSource::Takeover
    };
    apply(state, &trade, source, helper)?;
    req.status = if swap {
        HelpStatus::Swapped
    } else {
        HelpStatus::Taken
    };
    req.helper = Some(helper.to_owned());
    req.trade = Some(trade);
    Ok(Taken::Done)
}

/// The helper's next turn of the same group to give in return: not yet
/// started or done, not the turn asked about, and not one in which the one
/// asking already cleans.
pub(super) fn next_turn_to_give(
    state: &State,
    helper_id: &PersonId,
    requester_id: &PersonId,
    asked: &Duty,
    today: NaiveDate,
) -> Option<Duty> {
    use chrono::Datelike;
    let from = (today.iso_week().year(), today.iso_week().week());
    let horizon = crate::state::add_weeks(asked.turn.year, asked.turn.week, 52);
    state
        .turns_between(&asked.group, from, horizon)
        .into_iter()
        .filter(|t| *t != asked.turn && t.dates(&asked.group.rhythm).0 > today)
        .filter(|t| state.held_slots(&asked.group, requester_id, *t).is_empty())
        .find_map(|turn| {
            state
                .held_slots(&asked.group, helper_id, turn)
                .into_iter()
                .find(|&slot| !state.is_turn_slot_done(&asked.group, slot, turn))
                .map(|slot_index| Duty {
                    group: asked.group.clone(),
                    slot_index,
                    turn,
                })
        })
}

/// What a ↩️ on a request did.
#[derive(Debug, PartialEq)]
pub enum Back {
    /// The one asking withdrew the open request.
    Withdrawn,
    /// The handover was undone; the request is open again.
    Undone,
    /// Too late to undo: it has started (or changed since).
    TooLate,
    /// Not theirs to take back, or nothing to: nothing changed.
    Nothing,
}

/// `who` (Matrix ID) reacted ↩️ on `req`.
pub fn back(state: &mut State, req: &mut HelpRequest, who: &str, today: NaiveDate) -> Result<Back> {
    match req.status {
        HelpStatus::Open if who == req.requester => {
            req.status = HelpStatus::Withdrawn;
            Ok(Back::Withdrawn)
        }
        HelpStatus::Taken | HelpStatus::Swapped
            if who == req.requester || req.helper.as_deref() == Some(who) =>
        {
            let Some(mut trade) = req.trade.clone() else {
                return Ok(Back::Nothing);
            };
            let undone = if req.unasked {
                keepable(state, &trade, today) && hand_back(state, &mut trade, who)?
            } else {
                undo(state, &mut trade, who, today)?
            };
            if !undone {
                return Ok(Back::TooLate);
            }
            // Both know: who tapped, and the other one by the reply
            // (`on_request`) or the edit.
            for c in &trade.changes {
                state.mark_told(&c.group_id, c.slot_index, c.turn(), c.from.as_ref());
            }
            if req.unasked {
                // Nobody asked: undone, the turn is back where it was. Given
                // back by the one who took it, the edit tells its holder.
                req.given_back = req.helper.as_deref() == Some(who);
                if req.given_back {
                    for c in &trade.changes {
                        state.mark_told(&c.group_id, c.slot_index, c.turn(), c.from.as_ref());
                    }
                }
                req.status = HelpStatus::Withdrawn;
                req.trade = Some(trade);
                return Ok(Back::Undone);
            }
            if who == req.requester {
                // The one who asked does it after all.
                req.status = HelpStatus::Withdrawn;
                req.trade = Some(trade);
                return Ok(Back::Undone);
            }
            // The helper can't after all: open again.
            req.status = HelpStatus::Open;
            req.helper = None;
            req.trade = None;
            Ok(Back::Undone)
        }
        _ => Ok(Back::Nothing),
    }
}

/// Close an open request that settled otherwise: done, over, or no longer
/// the asker's. Returns whether it closed.
pub fn settle(state: &State, req: &mut HelpRequest, today: NaiveDate) -> bool {
    if req.status != HelpStatus::Open {
        return false;
    }
    let still_theirs = request_duty(state, req).is_some_and(|d| {
        d.turn.dates(&d.group.rhythm).1 >= today
            && !state.is_turn_slot_done(&d.group, d.slot_index, d.turn)
            && state
                .slot_assignee(&d.group, d.slot_index, d.turn)
                .and_then(|p| p.matrix_id.as_deref())
                == Some(req.requester.as_str())
    });
    if still_theirs {
        return false;
    }
    req.status = HelpStatus::Closed;
    true
}

/// How long the group has to step in before the admins hear of a request
/// whose turn has started.
pub(super) const ADMIN_GRACE_HOURS: i64 = 4;

/// An open request whose turn has started, asked a while ago (`now`): time
/// to tell the admins.
pub(super) fn needs_admins(
    state: &State,
    req: &HelpRequest,
    today: NaiveDate,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    req.status == HelpStatus::Open
        && !req.admins_told
        && req
            .asked_at
            .is_none_or(|at| now - at >= chrono::Duration::hours(ADMIN_GRACE_HOURS))
        && request_duty(state, req).is_some_and(|d| d.turn.dates(&d.group.rhythm).0 <= today)
}

/// Requests and early swaps whose turns are long over are forgotten.
/// Returns whether any were.
pub(super) fn prune(state: &mut State, today: NaiveDate) -> bool {
    let before = state.help_requests.len() + state.early_swaps.len();
    let cutoff = today - chrono::Duration::days(14);
    let current = |year: i32, week: u32| {
        crate::rhythm::week_monday(year, week) + chrono::Duration::days(6) >= cutoff
    };
    state
        .help_requests
        .retain(|_, r| current(r.iso_year, r.iso_week));
    state.early_swaps.retain(|_, s| {
        s.trade
            .changes
            .iter()
            .any(|c| current(c.iso_year, c.iso_week))
    });
    let requests: HashSet<String> = state.help_requests.keys().cloned().collect();
    let cards = state.confirm_cards.len();
    state
        .confirm_cards
        .retain(|_, c| requests.contains(&c.request_id));
    state.help_requests.len() + state.early_swaps.len() != before
        || state.confirm_cards.len() != cards
}
