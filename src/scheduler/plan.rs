//! The weekly plan: build and render it, post and pin it, and keep it up to date in place.

use super::*;

/// The transaction ID of the weekly plan of `year`/`week`: posted once, also across a restart
/// or an update in the middle of the week.
pub(super) fn plan_txn(year: i32, week: u32) -> OwnedTransactionId {
    format!("weekly-{year}-{week}").into()
}

/// The buttons under the plan: ✅ done, 🆘 can't make it, 🙋 take one over.
pub(crate) const PLAN_BUTTONS: [&str; 4] = [
    "✅",
    crate::trades::ASK,
    crate::trades::SWAP,
    crate::trades::TAKE,
];

/// Edit the pinned weekly plan message (and that week's reminders) to
/// reflect the current completion state.
/// No-op if no plan has been sent for this week yet, or if the rendered
/// content already matches what was last sent (avoids a pointless Matrix edit).
pub(crate) async fn refresh_pinned_plan(ctx: &BotContext, room: &Room, year: i32, week: u32) {
    // The week's reminders show who's done, too: 🆘 requests close once
    // settled.
    refresh_reminders(ctx, room, year, week).await;
    crate::trades::tidy(ctx, room, false).await;
    // Turn menus show who has a turn now, and what was asked.
    crate::turn_menu::refresh_all(ctx, &room.client()).await;
    edit_plan(ctx, room, year, week).await;
    // This week's plan shows next week too.
    let this_week = current_iso_week();
    if add_weeks(year, week, -1) == this_week {
        edit_plan(ctx, room, this_week.0, this_week.1).await;
    }
}

/// Edit the plan message of `year`/`week` to what it should show now, if it
/// differs. Only people new on it are notified (a takeover, say), not
/// everyone again on every ✅, and not whoever a change notice will tell
/// (`notices`).
pub(super) async fn edit_plan(ctx: &BotContext, room: &Room, year: i32, week: u32) {
    let week_key = format!("{year}-W{week:02}");
    {
        let state = ctx.state.lock().await;
        if !state.weekly_plan_canonical.contains_key(&week_key) {
            return;
        }
        let plan = render_weekly_plan(&state, year, week, &plan_groups(&state, year, week));
        if state.weekly_plan_rendered.get(&week_key) == Some(&plan.text) {
            return;
        }
    }
    crate::tracked::update(ctx, &crate::tracked::plan(year, week), room.room_id()).await;
}

/// The groups in the plan of `year`/`week`.
pub(crate) fn plan_groups(state: &crate::state::State, year: i32, week: u32) -> Vec<CleaningGroup> {
    state
        .cleaning_groups
        .iter()
        .filter(|g| state.belongs_in_weekly_plan(g, year, week))
        .cloned()
        .collect()
}

/// Whether the plan of `year`/`week` has anything to show: a turn that
/// week, or next week's (the heads-up).
pub(super) fn plan_has_turns(state: &crate::state::State, year: i32, week: u32) -> bool {
    let next = add_weeks(year, week, 1);
    state.cleaning_groups.iter().any(|g| {
        state.belongs_in_weekly_plan(g, year, week)
            || state.belongs_in_weekly_plan(g, next.0, next.1)
    })
}

/// The mentions a plan message rendered from `text` carried.
pub(super) fn previous_mentions(text: &str) -> BTreeSet<OwnedUserId> {
    crate::format::extract_mxids(text)
        .into_iter()
        .filter_map(|m| m.parse::<OwnedUserId>().ok())
        .collect()
}

/// Who an edit of the plan doesn't notify again: everyone the `previous`
/// text mentioned, and whoever a change notice is still to tell about a
/// slot the plan shows (`notices::notice_pending`). [`Notify::Everyone`] for a plan the bot
/// has no earlier text of.
pub(crate) fn edit_mentions(
    state: &crate::state::State,
    previous: Option<&str>,
    shown: &[ShownSlot],
    today: chrono::NaiveDate,
) -> Notify {
    // Not pinged by the edit: whom a change notice is still to tell, and who
    // knows already (they did it, or a swap or takeover message told them).
    let pending: Vec<OwnedUserId> = shown
        .iter()
        .filter(|s| s.pending(state, today) || (previous.is_some() && s.known(state)))
        .filter_map(|s| s.mxid.as_ref()?.parse().ok())
        .collect();
    if previous.is_none() && pending.is_empty() {
        return Notify::Everyone;
    }
    let mut before = previous.map(previous_mentions).unwrap_or_default();
    before.extend(pending);
    Notify::only_new(before)
}

/// Record `plan` as the canonical, rendered plan message for `(year, week)`:
/// registers `event_id` in both id maps (so it's the single active plan/edit
/// target and reactions on it are recognized), snapshots the text it now
/// shows, marks the week's initial reminder as sent, records who was told
/// about each slot it shows (but a change notice still to come), and
/// persists. Callers are responsible for actually sending/editing the
/// message beforehand. This only updates bookkeeping. Shared by the
/// first-ever post of a week's plan, `refresh_pinned_plan`, `!plan
/// announce`, and startup reconciliation.
pub(crate) async fn register_weekly_plan_message(
    ctx: &BotContext,
    year: i32,
    week: u32,
    plan: &PlanMessage,
    event_id: &OwnedEventId,
) -> anyhow::Result<()> {
    let msg = plan.text.as_str();
    let week_key = format!("{year}-W{week:02}");
    let mut state = ctx.state.lock().await;
    state
        .weekly_plan_event_ids
        .retain(|_, &mut (y, w)| (y, w) != (year, week));
    state
        .weekly_plan_event_ids
        .insert(event_id.to_string(), (year, week));
    state
        .weekly_plan_canonical
        .insert(week_key.clone(), event_id.to_string());
    state.weekly_plan_rendered.insert(week_key, msg.to_owned());
    if !state.reminder_sent("*", year, week, 0, &ReminderKind::Initial) {
        state.mark_reminder_sent("*", year, week, 0, ReminderKind::Initial);
    }
    record_shown(&mut state, &plan.shown, crate::state::today());
    state.save(&ctx.state_path).await
}

/// Record that the people a plan message shows were told about their slots,
/// except where a change notice is still to come (it tells the one before
/// them too).
pub(super) fn record_shown(
    state: &mut crate::state::State,
    shown: &[ShownSlot],
    today: chrono::NaiveDate,
) {
    for slot in shown {
        if !slot.pending(state, today) {
            state.mark_told(
                &slot.group_id,
                slot.slot_index,
                slot.turn,
                slot.holder.as_ref(),
            );
        }
    }
}

// ── Announce helper (used by scheduler tick and !plan announce command) ────────

/// Send a consolidated weekly plan for `(year, week)`, replacing any previous
/// plan for that week in state, pinning the new message, and adding a ✅ reaction.
///
/// Behaviour:
/// - Removes ALL existing `weekly_plan_event_ids` entries for `(year, week)` so
///   reactions on stale messages no longer trigger completions.
/// - Updates `weekly_plan_canonical` to the new event_id (single active plan).
/// - Marks the week's `Initial` reminder as sent so the scheduler doesn't re-fire.
/// - Returns `None` when no active group is due this week or next.
pub(crate) async fn announce_weekly_plan(
    ctx: &BotContext,
    room: &Room,
    year: i32,
    week: u32,
) -> anyhow::Result<Option<OwnedEventId>> {
    if !plan_has_turns(&*ctx.state.lock().await, year, week) {
        return Ok(None);
    }
    // Posted anew (the old one stays where it is), kept and pinned once it is out (`tracked`).
    let how = mxbot_common::live::Show::anew(false);
    if !crate::tracked::show(ctx, &crate::tracked::plan(year, week), room.room_id(), how).await? {
        anyhow::bail!("announce send failed: the homeserver has not taken it yet");
    }
    let state = ctx.state.lock().await;
    Ok(state
        .weekly_plan_canonical
        .get(&format!("{year}-W{week:02}"))
        .and_then(|id| id.parse().ok()))
}

// ── Room pin management ───────────────────────────────────────────────────────

/// Make `plan` the bot's only pinned message: every other message the bot
/// sent (old plans and reminders of any age or format) is unpinned.
/// Messages people pinned stay.
///
/// Sent as one `m.room.pinned_events` event, computed from the list as the
/// server has it now (`pins::apply`). (`Room::pin_event`/`unpin_event` each start from the
/// locally cached list, which sync hasn't updated between two calls: a loop
/// of them wrote the earlier pins back, and old plans piled up.)
pub(crate) async fn pin_weekly_plan(ctx: &BotContext, room: &Room, plan: Option<&OwnedEventId>) {
    let known: Vec<OwnedEventId> = {
        let state = ctx.state.lock().await;
        state
            .weekly_plan_canonical
            .values()
            .chain(state.weekly_plan_event_ids.keys())
            .chain(state.reminder_messages.keys())
            .filter_map(|id| id.parse().ok())
            .collect()
    };
    match mxbot_common::pins::apply(room, &plan_pins(&known, plan)).await {
        Ok(PinOutcome::Changed(_)) => info!("Pins: the bot's other messages unpinned, plan pinned"),
        Ok(PinOutcome::Unchanged) => {}
        Ok(PinOutcome::Forbidden) => warn!("Pins: not allowed to change the pinned messages"),
        Err(e) => warn!("Pins: could not update the pinned messages: {e}"),
    }
}

/// The change that leaves `plan` the bot's only pin: its `known` messages and every other one
/// it sent (or that is gone) unpinned, `plan` last (newest). When unsure whose a pin is (a
/// network error), it stays.
fn plan_pins(known: &[OwnedEventId], plan: Option<&OwnedEventId>) -> Pins {
    let change = Pins::new()
        .unpin(known.iter().map(|id| &**id))
        .unpin_own()
        .unpin_gone();
    match plan {
        Some(plan) => change.pin(plan),
        None => change,
    }
}

/// The pinned list without the bot's messages (`bots`), `plan` last (newest): what
/// `pins::apply` makes of [`plan_pins`].
#[cfg(test)]
pub(super) fn wanted_pins(
    pinned: &[OwnedEventId],
    plan: Option<&OwnedEventId>,
    bots: &std::collections::HashSet<OwnedEventId>,
) -> Vec<OwnedEventId> {
    plan_pins(&[], plan).merge(pinned, bots)
}

/// On startup: only the newest plan (this week's, or the last one before
/// it) stays pinned of the bot's messages.
pub async fn tidy_pins_on_startup(ctx: &BotContext, room: &Room) {
    let plan = newest_plan(&*ctx.state.lock().await, current_iso_week());
    pin_weekly_plan(ctx, room, plan.as_ref()).await;
}

/// The plan of `week`, or else the newest one before it.
pub(super) fn newest_plan(
    state: &crate::state::State,
    (year, week): (i32, u32),
) -> Option<OwnedEventId> {
    let this_week = format!("{year}-W{week:02}");
    state
        .weekly_plan_canonical
        .iter()
        .filter(|(key, _)| key.as_str() <= this_week.as_str())
        .max_by(|a, b| a.0.cmp(b.0))
        .and_then(|(_, id)| id.parse().ok())
}

// ── Message builders ──────────────────────────────────────────────────────────

/// One slot a plan message shows, and who it shows on it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ShownSlot {
    pub(crate) group_id: GroupId,
    pub(crate) slot_index: usize,
    pub(crate) turn: Turn,
    pub(crate) holder: Option<PersonId>,
    pub(crate) mxid: Option<String>,
}

impl ShownSlot {
    fn of(a: &crate::schedule::AssignmentInstance) -> Self {
        ShownSlot {
            group_id: a.group_id.clone(),
            slot_index: a.slot_index,
            turn: Turn::new(a.iso_year, a.iso_week, a.shift),
            holder: a.assignee.as_ref().map(|p| p.id.clone()),
            mxid: a.assignee.as_ref().and_then(|p| p.mxid.clone()),
        }
    }

    /// Its holder was told about it already (`State::told_holders`).
    fn known(&self, state: &crate::state::State) -> bool {
        self.holder.is_some()
            && state.told_holders.get(&crate::state::slot_key(
                &self.group_id,
                self.slot_index,
                self.turn,
            )) == Some(&self.holder)
    }

    /// A change notice is still to tell about this slot (`notices`).
    fn pending(&self, state: &crate::state::State, today: chrono::NaiveDate) -> bool {
        crate::notices::notice_pending(
            state,
            &self.group_id,
            self.slot_index,
            self.turn,
            self.holder.as_ref(),
            today,
        )
    }
}

/// A weekly plan message: its text, who it notifies, and the slots it shows.
#[derive(Clone)]
pub(crate) struct PlanMessage {
    pub(crate) text: String,
    pub(crate) mxids: Vec<String>,
    pub(crate) shown: Vec<ShownSlot>,
}

/// The plan of `year`/`week`: its text and the Matrix IDs it notifies.
#[cfg(test)]
pub(crate) fn build_weekly_plan(
    state: &crate::state::State,
    year: i32,
    week: u32,
    due_groups: &[CleaningGroup],
) -> (String, Vec<String>) {
    let plan = render_weekly_plan(state, year, week, due_groups);
    (plan.text, plan.mxids)
}

/// The plan of `year`/`week`: every turn of `due_groups` that week, then a
/// heads-up of next week's turns (of the groups in next week's plan), so
/// everyone hears of their turn a week ahead.
///
/// ```text
/// 🧹 **Week 41 · 6 – 12 Oct**
/// ✅ done · 🆘 give away · 🔄 swap · 🙋 take over
///
/// **Kitchen**
/// ⬜ @alice
///
/// 👀 **Next week** · 13 – 19 Oct
/// Kitchen: @bob
/// Bath · Thu–Sun: @carol
/// ```
pub(crate) fn render_weekly_plan(
    state: &crate::state::State,
    year: i32,
    week: u32,
    due_groups: &[CleaningGroup],
) -> PlanMessage {
    let snapshot = crate::schedule::build_schedule_from(state, (year, week), 1);
    let all_done = due_groups.iter().all(|g| {
        state
            .turns_in_week(g, year, week)
            .into_iter()
            .all(|t| state.is_turn_done(g, t))
    });
    let mut lines = vec![
        format!("🧹 **{}**", view::week_label(year, week)),
        if due_groups.is_empty() {
            "No cleaning due this week.".to_owned()
        } else if all_done {
            "✨ All done for this week. Thanks! 💛".to_owned()
        } else {
            "✅ done · 🆘 give away · 🔄 swap · 🙋 take over".to_owned()
        },
    ];
    let mut all_mxids: Vec<String> = Vec::new();
    let mut shown: Vec<ShownSlot> = snapshot
        .assignments
        .iter()
        .filter(|a| due_groups.iter().any(|g| g.id == a.group_id))
        .map(ShownSlot::of)
        .collect();
    for group in due_groups {
        lines.push(String::new());
        lines.extend(group_heading(group));
        for turn in state.turns_in_week(group, year, week) {
            for (line, mxid) in turn_lines(&snapshot, group, turn, true) {
                lines.push(line);
                all_mxids.extend(mxid);
            }
        }
    }
    let (next_lines, next_mxids, next_shown) = next_week_lines(state, add_weeks(year, week, 1));
    if !next_lines.is_empty() {
        lines.push(String::new());
        lines.extend(next_lines);
        all_mxids.extend(next_mxids);
        shown.extend(next_shown);
    }
    all_mxids.sort();
    all_mxids.dedup();
    PlanMessage {
        text: lines.join("\n"),
        mxids: all_mxids,
        shown,
    }
}

/// The heads-up of `next` week in a plan: a line per slot of the groups in
/// that week's plan ("Bath · Thu–Sun: @bob", done ones with ✅), the Matrix
/// IDs of those still to clean, and the slots shown. Nothing when no group
/// is due then.
fn next_week_lines(
    state: &crate::state::State,
    next: (i32, u32),
) -> (Vec<String>, Vec<String>, Vec<ShownSlot>) {
    let groups = plan_groups(state, next.0, next.1);
    if groups.is_empty() {
        return Default::default();
    }
    let monday = crate::rhythm::week_monday(next.0, next.1);
    let mut lines = vec![format!(
        "👀 **Next week** · {}",
        crate::rhythm::date_range(monday, monday + chrono::Duration::days(6))
    )];
    let mut mxids = Vec::new();
    let mut shown = Vec::new();
    let snapshot = crate::schedule::build_schedule_from(state, next, 1);
    for a in snapshot
        .assignments
        .iter()
        .filter(|a| groups.iter().any(|g| g.id == a.group_id))
    {
        let mut what = a.group_name.clone();
        if let Some(slot) = &a.slot_name {
            what = format!("{what} / {slot}");
        }
        if let Some(shift) = &a.shift_label {
            what = format!("{what} · {shift}");
        }
        lines.push(match &a.assignee {
            None => format!("⚠️ {what}: nobody yet · 🙋 takes it"),
            Some(p) => {
                let icon = if a.is_skipped {
                    "⏭️ "
                } else if a.is_completed {
                    "✅ "
                } else {
                    mxids.extend(p.mxid.clone());
                    ""
                };
                let away = if a.is_away && !a.is_completed {
                    " 🌴 away"
                } else {
                    ""
                };
                let who = p
                    .mxid
                    .clone()
                    .unwrap_or_else(|| crate::format::literal(&p.name));
                format!("{icon}{what}: {who}{away}")
            }
        });
        shown.push(ShownSlot::of(a));
    }
    (lines, mxids, shown)
}

/// A group's heading, with its rooms as an indented subtitle when they
/// belong to the whole group (a group with slots lists them per slot).
pub(crate) fn group_heading(group: &CleaningGroup) -> Vec<String> {
    let mut lines = vec![format!("**{}**", group.name)];
    if !group.is_multi_slot() && !group.room_names.is_empty() {
        lines.push(format!(
            "{}{}",
            view::INDENT,
            view::rooms(&group.room_names)
        ));
    }
    lines
}

/// One line per slot of a turn, with the assignee's MXID for mentions
/// ("⬜ @bob", "✅ Tannhof: @alice", "⬜ Thu–Sun: @carol 🌴 away") each
/// slot's rooms indented below it. `with_done` also lists finished slots.
fn turn_lines(
    snapshot: &crate::schedule::ScheduleSnapshot,
    group: &CleaningGroup,
    turn: Turn,
    with_done: bool,
) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let duties: Vec<_> = snapshot
        .assignments
        .iter()
        .filter(|a| a.group_id == group.id && a.shift == turn.shift)
        .filter(|a| with_done || !a.is_completed)
        .collect();
    for (i, a) in duties.iter().enumerate() {
        out.push((
            a.matrix_line(false, true),
            a.assignee.as_ref().and_then(|p| p.mxid.clone()),
        ));
        // A place cleaned by several people lists its rooms once, below them all.
        let place_goes_on = duties.get(i + 1).is_some_and(|b| b.place == a.place);
        if a.slot_name.is_some() && !a.room_names.is_empty() && !place_goes_on {
            out.push((
                format!("{}{}", view::INDENT, view::rooms(&a.room_names)),
                None,
            ));
        }
    }
    out
}
