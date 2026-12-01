//! Cleaning early: a ✅ on a later turn of one's own while the running shift is open swaps
//! the two.

use super::*;

// ── Cleaning early ────────────────────────────────────────────────────────────

/// One early swap: `person` holds `slot_index` in the `later` shift, while
/// the `running` one is still open with `holder` on it.
struct Early {
    group: CleaningGroup,
    slot_index: usize,
    running: Turn,
    later: Turn,
    holder: PersonId,
}

fn early_swaps(
    state: &State,
    person_id: &PersonId,
    (year, week): (i32, u32),
    only_group: Option<&GroupId>,
    today: NaiveDate,
) -> Vec<Early> {
    let mut found = Vec::new();
    for group in state.cleaning_groups.iter().filter(|g| g.is_active) {
        if only_group.is_some_and(|id| id != &group.id) {
            continue;
        }
        let turns = state.turns_in_week(group, year, week);
        let Some(running) = turns.iter().copied().find(|t| {
            let (start, end) = t.dates(&group.rhythm);
            start <= today && today <= end
        }) else {
            continue;
        };
        let mut used = HashSet::new();
        for later in turns.iter().filter(|t| t.dates(&group.rhythm).0 > today) {
            for slot_index in state.held_slots(group, person_id, *later) {
                if used.contains(&slot_index)
                    || state.is_turn_slot_done(group, slot_index, *later)
                    || state.is_turn_slot_done(group, slot_index, running)
                {
                    continue;
                }
                let Some(holder) = holder(state, group, slot_index, running) else {
                    continue;
                };
                if &holder == person_id {
                    continue;
                }
                used.insert(slot_index);
                found.push(Early {
                    group: group.clone(),
                    slot_index,
                    running,
                    later: *later,
                    holder,
                });
            }
        }
    }
    found
}

/// `person_id` (`mxid`) cleaned in `week` with nothing of theirs running:
/// if the running shift of a slot they hold later is still open, swap.
/// They take it, marked done; its holder takes their later shift. `None`
/// when there's nothing to swap. Only for someone with no started turn
/// open (`commands::markable_duties` is empty).
pub fn swap_early(
    state: &mut State,
    person_id: &PersonId,
    mxid: &str,
    week: (i32, u32),
    only_group: Option<&GroupId>,
    today: NaiveDate,
) -> Result<Option<(Trade, Vec<Duty>)>> {
    let found = early_swaps(state, person_id, week, only_group, today);
    if found.is_empty() {
        return Ok(None);
    }
    let mut trade = Trade::default();
    let mut cleaned = Vec::new();
    for e in found {
        // In pairs: the running shift, then the later one.
        trade.changes.push(reassignment(
            state,
            &e.group,
            e.slot_index,
            e.running,
            person_id,
            true,
        ));
        trade.changes.push(reassignment(
            state,
            &e.group,
            e.slot_index,
            e.later,
            &e.holder,
            false,
        ));
        cleaned.push(Duty {
            group: e.group,
            slot_index: e.slot_index,
            turn: e.running,
        });
    }
    apply(state, &trade, AssignmentSource::Swap, mxid)?;
    crate::commands::mark_duties_done(state, person_id, &cleaned)?;
    Ok(Some((trade, cleaned)))
}

/// Who an early swap moved to a later shift (Matrix IDs).
pub fn moved(state: &State, trade: &Trade) -> Vec<String> {
    let mut out: Vec<String> = trade
        .changes
        .iter()
        .filter(|c| c.cleaned)
        .filter_map(|c| c.from.as_ref())
        .filter_map(|id| state.person_by_id(id)?.matrix_id.clone())
        .collect();
    out.dedup();
    out
}

/// A person as a pill that notifies (`@mxid`) or not (a link).
fn person(state: &State, id: Option<&PersonId>, notify: bool) -> String {
    match id.and_then(|id| state.person_by_id(id)) {
        Some(p) => match (&p.matrix_id, notify) {
            (Some(mxid), true) => mxid.clone(),
            _ => view::user_link(p),
        },
        None => "nobody".to_owned(),
    }
}

pub(super) fn duty_of(state: &State, c: &Reassignment) -> Option<Duty> {
    Some(Duty {
        group: state.group_by_id(&c.group_id)?.clone(),
        slot_index: c.slot_index,
        turn: c.turn(),
    })
}

/// "Thu–Sun (8 – 11 Oct)". A shift of a group split into shifts, else the
/// week's dates.
pub fn when(duty: &Duty) -> String {
    let (start, end) = duty.turn.dates(&duty.group.rhythm);
    match duty.turn.shift_label(&duty.group.rhythm) {
        Some(shift) => format!("{shift} ({})", date_range(start, end)),
        None => date_range(start, end),
    }
}

/// The message to whoever an early swap moved.
///
/// ```text
/// 🔄 @bob, alice already cleaned **2nd Floor / Tannhof · Mon–Wed** for you, so you two swapped: you're on **Thu–Sun (8 – 11 Oct)** now.
/// Doesn't suit you? React ↩️ and I'll swap you back.
/// ```
pub fn early_text(state: &State, swap: &EarlySwap) -> String {
    let mut lines = Vec::new();
    for pair in swap.trade.changes.chunks(2) {
        let [running, later] = pair else { continue };
        let (Some(done), Some(theirs)) = (duty_of(state, running), duty_of(state, later)) else {
            continue;
        };
        let moved = person(state, running.from.as_ref(), true);
        let cleaner = person(state, running.to.as_ref(), false);
        lines.push(if swap.trade.undone {
            format!(
                "↩️ Swapped back: {moved} keeps **{}**, {cleaner} keeps **{}**.",
                done.label(),
                when(&theirs)
            )
        } else {
            format!(
                "🔄 {moved}, {cleaner} cleaned **{}** for you.\nYou do **{}** instead.",
                done.label(),
                when(&theirs)
            )
        });
    }
    if !swap.trade.undone {
        lines.push("↩️ swaps back".to_owned());
    }
    lines.join("\n")
}
