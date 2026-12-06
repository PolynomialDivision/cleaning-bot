//! Reminders: which turns get one today, their text and links, sending them and keeping
//! them up to date.

use super::*;

/// The transaction ID of the `kind` reminder of `turns`: the same reminder, retried after a
/// crash, is sent only once, but a later one the same day (other turns) is a new message.
pub(super) fn reminder_txn(kind: &ReminderKind, turns: &[(CleaningGroup, Turn)]) -> String {
    let covered: Vec<String> = turns
        .iter()
        .map(|(g, t)| format!("{}:{}:{}:{}", g.id, t.year, t.week, t.shift))
        .collect();
    let txn = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, covered.join(",").as_bytes());
    format!("reminder-{kind:?}-{txn}")
}

/// The buttons under a reminder: ✅ done, 🆘 can't make it.
pub(crate) const REMINDER_BUTTONS: [&str; 2] = ["✅", crate::trades::ASK];

/// Turns that get a reminder of `kind` today and haven't had one:
/// - `Initial`: a shift that starts today and isn't the first of its week
///   (the first is announced by the weekly plan);
/// - `Final`: an open shift on its last day; an open whole-week turn on the
///   configured `final_reminder_weekday` (or, missed then, a day after).
pub(crate) fn turns_to_remind(
    state: &crate::state::State,
    today: chrono::NaiveDate,
    kind: &ReminderKind,
    final_weekday: u8,
) -> Vec<(CleaningGroup, Turn)> {
    let (year, week) = (today.iso_week().year(), today.iso_week().week());
    let weekday = today.weekday().num_days_from_monday() as u8;
    let mut due = Vec::new();
    for group in state.cleaning_groups.iter().filter(|g| g.is_active) {
        for turn in state.turns_in_week(group, year, week) {
            let Some(shift) = group.rhythm.for_week(year, week).shift(turn.shift) else {
                continue;
            };
            let wanted = match kind {
                ReminderKind::Initial => turn.shift > 0 && shift.start == weekday,
                ReminderKind::Final if group.rhythm.for_week(year, week).is_split() => {
                    shift.end == weekday
                }
                ReminderKind::Final => final_weekday <= weekday,
                ReminderKind::WeeklySummary => false,
            };
            // The consolidated final reminder of the old scheduler covered
            // every whole-week group of its week.
            let legacy_final = matches!(kind, ReminderKind::Final)
                && state.reminder_sent("*", year, week, 0, kind);
            if wanted
                && !legacy_final
                && !state.is_turn_done(group, turn)
                && !state.reminder_sent(&group.id, year, week, turn.shift, kind)
            {
                due.push((group.clone(), turn));
            }
        }
    }
    due
}

// ── Reminders ─────────────────────────────────────────────────────────────────

/// What became of a reminder ([`send_reminder`]).
#[derive(Debug, PartialEq)]
pub(crate) enum Reminder {
    /// No open turn has anyone assigned: nothing to send.
    Unneeded,
    /// It is out, as this event.
    Sent(OwnedEventId),
    /// It waits for the homeserver and goes out once it is back (that day).
    Waits,
}

#[cfg(test)]
impl Reminder {
    /// The event, if it is out.
    pub(crate) fn event(self) -> Option<OwnedEventId> {
        match self {
            Reminder::Sent(event) => Some(event),
            _ => None,
        }
    }
}

/// Send a reminder of `turns` (group, shift) in `week` (short, pinging only
/// whoever is still open) and keep it to be updated as they finish
/// (`refresh_reminders`). Posted by the live messages (`tracked`) under `txn_id` (or a fresh
/// one), with ✅ and 🆘: while the homeserver is away it waits, also across a restart, and
/// goes out once it is back that day.
pub(crate) async fn send_reminder(
    ctx: &BotContext,
    room: &Room,
    note: ReminderNote,
    week: (i32, u32),
    turns: Vec<(crate::domain::GroupId, u8)>,
    txn_id: Option<String>,
) -> anyhow::Result<Reminder> {
    let sent_on = crate::state::today();
    let due = {
        let state = ctx.state.lock().await;
        reminder_text(&state, note, week, &turns, None, Some(sent_on)).is_some()
    };
    if !due {
        return Ok(Reminder::Unneeded);
    }
    let key = match txn_id {
        Some(txn_id) => SendKey::stored(txn_id),
        None => SendKey::fresh(),
    };
    let new = crate::tracked::NewReminder {
        txn: key.txn_in(room.room_id()).to_string(),
        week,
        note,
        turns,
        sent_on,
    };
    let id = crate::tracked::new_reminder(&new);
    let how = mxbot_common::live::Show::default().keyed(key);
    if !crate::tracked::show(ctx, &id, room.room_id(), how).await? {
        return Ok(Reminder::Waits);
    }
    Ok(match crate::tracked::posted_event(ctx, &id) {
        Some(event) => Reminder::Sent(event),
        None => Reminder::Unneeded,
    })
}

/// A link to the plan message of `week`: `None` before it is posted.
pub(crate) fn plan_permalink(
    ctx: &BotContext,
    state: &crate::state::State,
    (year, week): (i32, u32),
) -> Option<String> {
    let event_id = state
        .weekly_plan_canonical
        .get(&format!("{year}-W{week:02}"))?;
    // The bot's own server surely knows the room.
    let via = ctx
        .config
        .matrix
        .user_id
        .split_once(':')
        .map(|(_, server)| server);
    Some(permalink(ctx.room_id.as_str(), event_id, via))
}

/// `https://matrix.to/#/<room>/<event>?via=<server>`: clients open it at
/// that message (Element, FluffyChat). IDs are percent-encoded as matrix.to
/// expects: older event IDs may contain `/` or `+`.
/// A link to the room itself (matrix.to), `via` its server.
pub(crate) fn room_link(room_id: &str, via: Option<&str>) -> String {
    let link = permalink(room_id, "", via);
    // permalink's event part is empty here: "…/!room:x/?via=" → "…/!room:x?via=".
    link.replacen("/?", "?", 1).trim_end_matches('/').to_owned()
}

pub(crate) fn permalink(room_id: &str, event_id: &str, via: Option<&str>) -> String {
    let encode = |id: &str| {
        id.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || "-._~!$:@".contains(c) {
                    c.to_string()
                } else {
                    let mut buf = [0u8; 4];
                    c.encode_utf8(&mut buf)
                        .bytes()
                        .map(|b| format!("%{b:02X}"))
                        .collect()
                }
            })
            .collect::<String>()
    };
    let via = via
        .map(|server| format!("?via={}", encode(server)))
        .unwrap_or_default();
    format!(
        "https://matrix.to/#/{}/{}{via}",
        encode(room_id),
        encode(event_id)
    )
}

/// Bring the reminders of `week` up to date: who is done, who is still
/// open. The edits notify nobody.
pub(super) async fn refresh_reminders(ctx: &BotContext, room: &Room, year: i32, week: u32) {
    let stale: Vec<String> = {
        let state = ctx.state.lock().await;
        state
            .reminder_messages
            .iter()
            .filter(|(_, r)| (r.iso_year, r.iso_week) == (year, week))
            .filter_map(|(id, r)| {
                let link = plan_permalink(ctx, &state, (year, week));
                let (text, _) = reminder_text(
                    &state,
                    r.note,
                    (year, week),
                    &r.turns,
                    link.as_deref(),
                    r.sent_on,
                )?;
                (text != r.rendered).then(|| id.clone())
            })
            .collect()
    };
    for id in stale {
        crate::tracked::update(ctx, &crate::tracked::reminder(&id), room.room_id()).await;
    }
}

/// A reminder as it should read now, with the Matrix IDs to notify (those
/// still open):
///
/// ```text
/// ⏰ Still open, ends today: @bob (Bath · Thu–Sat)
/// ⏰ Still open until tomorrow: Dan (Kitchen)
/// ✅ alice (2nd Floor)
/// ✅ here or on the plan when done · 🆘 give away
/// ```
///
/// "the plan" links to that week's plan message (`plan_link`), if any. An
/// `EndsToday` reminder says when each turn ends, counted from `sent_on`
/// (without it: today).
///
/// Once everyone is done: "✨ All done. Thanks!" over the ✅ line. `None`
/// when none of the turns has anyone assigned.
pub(crate) fn reminder_text(
    state: &crate::state::State,
    note: ReminderNote,
    week: (i32, u32),
    turns: &[(crate::domain::GroupId, u8)],
    plan_link: Option<&str>,
    sent_on: Option<chrono::NaiveDate>,
) -> Option<(String, Vec<String>)> {
    let snapshot = crate::schedule::build_schedule_from(state, week, 1);
    let duties: Vec<_> = snapshot
        .assignments
        .iter()
        .filter(|a| turns.iter().any(|(g, s)| *g == a.group_id && *s == a.shift))
        .filter(|a| a.assignee.is_some() && !a.is_skipped)
        .collect();
    if duties.is_empty() {
        return None;
    }
    let what = |a: &crate::schedule::AssignmentInstance| {
        let mut parts = vec![a.group_name.clone()];
        parts.extend(a.shift_label.clone());
        parts.extend(a.place.clone());
        parts.join(" · ")
    };
    // Open turns by when they end, for "ends today" and "until tomorrow".
    let mut open: Vec<(chrono::NaiveDate, String)> = Vec::new();
    let mut done = Vec::new();
    let mut mxids = Vec::new();
    for a in duties {
        let person = a.assignee.as_ref().expect("filtered above");
        if a.is_completed {
            let link = view::user_link(&crate::domain::Person {
                id: person.id.clone(),
                display_name: person.name.clone(),
                active: true,
                matrix_id: person.mxid.clone(),
                directory_user: None,
                legacy_directory_id: None,
            });
            done.push(format!("{link} ({})", what(a)));
        } else {
            open.push((
                a.end,
                format!(
                    "{} ({})",
                    person
                        .mxid
                        .clone()
                        .unwrap_or_else(|| crate::format::literal(&person.name)),
                    what(a)
                ),
            ));
            mxids.extend(person.mxid.clone());
        }
    }
    let mut lines = Vec::new();
    if open.is_empty() {
        lines.push("✨ All done. Thanks!".to_owned());
    } else {
        let title = |end: chrono::NaiveDate| match note {
            ReminderNote::StartsToday => "🔔 Your turn starts today:".to_owned(),
            ReminderNote::EndsToday => ends_title(end, sent_on),
            ReminderNote::StillOpen => "🔔 Still open this week:".to_owned(),
        };
        // One line per wording, the soonest end first.
        let mut by_title: Vec<(chrono::NaiveDate, String, Vec<String>)> = Vec::new();
        for (end, who) in open.iter().cloned() {
            let title = title(end);
            match by_title.iter_mut().find(|(_, t, _)| *t == title) {
                Some((_, _, all)) => all.push(who),
                None => by_title.push((end, title, vec![who])),
            }
        }
        by_title.sort_by_key(|(end, _, _)| *end);
        for (_, title, who) in by_title {
            lines.push(format!("{title} {}", who.join(" · ")));
        }
    }
    if !done.is_empty() {
        lines.push(format!("✅ {}", done.join(" · ")));
    }
    if !open.is_empty() {
        let plan = plan_link.map_or_else(|| "the plan".to_owned(), |l| format!("[the plan]({l})"));
        lines.push(format!("✅ here or on {plan} when done · 🆘 give away"));
    }
    mxids.sort();
    mxids.dedup();
    Some((lines.join("\n"), mxids))
}

/// The start of a last reminder's line: "⏰ Still open, ends today:",
/// "⏰ Still open until tomorrow:", "⏰ Still open until Sunday:", counted
/// from the day it was sent (unknown: today).
fn ends_title(end: chrono::NaiveDate, sent_on: Option<chrono::NaiveDate>) -> String {
    match sent_on.map(|day| (end - day).num_days()) {
        None | Some(..=0) => "⏰ Still open, ends today:".to_owned(),
        Some(1) => "⏰ Still open until tomorrow:".to_owned(),
        Some(_) => format!("⏰ Still open until {}:", end.format("%A")),
    }
}
