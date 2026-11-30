use chrono::{DateTime, Datelike, NaiveDate, Utc};
use matrix_sdk::{
    ruma::{OwnedEventId, OwnedTransactionId, OwnedUserId},
    Client, Room,
};
use mxbot_common::{
    format::{Message, Notify},
    matrix_sdk,
    pins::{PinOutcome, Pins},
    schedule::{self, Delivery, Every, Job, Ledger, Outcome, Rounds, Rule, Runner, Slot, Window},
    send::SendKey,
    supervise::Alive,
};
use std::{collections::BTreeSet, time::Duration};
use tracing::{error, info, warn};

use crate::{
    domain::{CleaningGroup, GroupId, PersonId},
    rhythm::Turn,
    state::{add_weeks, current_iso_week, ReminderKind, ReminderNote},
    view, BotContext,
};

pub(crate) async fn mention_message(
    ctx: &BotContext,
    text: &str,
    mention_mxids: &[String],
    room: &Room,
) -> Message {
    let names = crate::names::labels(ctx, room, &crate::format::extract_mxids(text)).await;
    crate::format::addressed(text, &names, mention_mxids)
}

/// The transaction ID of the weekly plan of `year`/`week`: posted once, also across a restart
/// or an update in the middle of the week.
fn plan_txn(year: i32, week: u32) -> OwnedTransactionId {
    format!("weekly-{year}-{week}").into()
}

/// The transaction ID of the `kind` reminder of `turns`: the same reminder, retried after a
/// crash, is sent only once, but a later one the same day (other turns) is a new message.
fn reminder_txn(kind: &ReminderKind, turns: &[(CleaningGroup, Turn)]) -> String {
    let covered: Vec<String> = turns
        .iter()
        .map(|(g, t)| format!("{}:{}:{}:{}", g.id, t.year, t.week, t.shift))
        .collect();
    let txn = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, covered.join(",").as_bytes());
    format!("reminder-{kind:?}-{txn}")
}

/// The buttons under the plan: ✅ done, 🆘 can't make it, 🙋 take one over.
pub(crate) const PLAN_BUTTONS: [&str; 4] = [
    "✅",
    crate::trades::ASK,
    crate::trades::SWAP,
    crate::trades::TAKE,
];
/// The buttons under a reminder: ✅ done, 🆘 can't make it.
pub(crate) const REMINDER_BUTTONS: [&str; 2] = ["✅", crate::trades::ASK];

/// How often the scheduler's upkeep runs, and how soon a day whose posts are out is looked at
/// again (a turn reopened, a group added).
const ROUND: Duration = Duration::from_secs(30 * 60);

/// The scheduler for the rest of the bot's life ([`Scheduler`] on `schedule::drive`): a round
/// at each day's reminder time, and every 30 minutes at least.
pub async fn run(ctx: BotContext, client: Client, alive: Alive) {
    info!(timezone = %ctx.zone, "Scheduler started");
    let scheduler = Scheduler::build(ctx, client, Some(alive.clone()));
    schedule::drive(scheduler, Some(alive), ROUND, None).await
}

/// Keep every group's frozen plan `materialize_weeks` deep as time passes.
/// The same additive fill startup does, so how far ahead the plan is fixed
/// no longer depends on when the bot last restarted. Never changes a turn
/// that is already frozen.
pub(crate) async fn roll_planning_horizon(ctx: &BotContext) -> anyhow::Result<()> {
    let mut state = ctx.state.lock().await;
    // A failed sync must not stop reminders and plans: logged, tried again next tick.
    let moved = match crate::house::sync(ctx, &mut state, crate::house::Leavers::Go) {
        Ok(changes) => !changes.is_empty(),
        Err(e) => {
            tracing::error!("House-wide groups: {e}");
            true
        }
    };
    let events =
        crate::resolver::materialize(&state, ctx.config.schedule.materialize_weeks as usize);
    if events.is_empty() && !moved {
        return Ok(());
    }
    for ev in events {
        state.apply_event(ev)?;
    }
    state.save(&ctx.state_path).await
}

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
async fn edit_plan(ctx: &BotContext, room: &Room, year: i32, week: u32) {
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
fn plan_has_turns(state: &crate::state::State, year: i32, week: u32) -> bool {
    let next = add_weeks(year, week, 1);
    state.cleaning_groups.iter().any(|g| {
        state.belongs_in_weekly_plan(g, year, week)
            || state.belongs_in_weekly_plan(g, next.0, next.1)
    })
}

/// The mentions a plan message rendered from `text` carried.
fn previous_mentions(text: &str) -> BTreeSet<OwnedUserId> {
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
fn record_shown(state: &mut crate::state::State, shown: &[ShownSlot], today: chrono::NaiveDate) {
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

/// What the scheduler does, round by round (a test gives each round its time):
///
/// * the day's posts (a job at the reminder time, until the day ends): the weekly plan on its
///   weekday (missed, a later day of that week) and the reminders of the turns that start or
///   end that day. What is out is what the state already records ([`DayDone`]); a day whose
///   posts are out is looked at again every 30 minutes while it lasts, for a turn that
///   reopened or a group added since;
/// * the upkeep, every 30 minutes ([`upkeep`]).
pub(crate) struct Scheduler {
    ctx: BotContext,
    client: Client,
    day: Runner,
    upkeep: Every,
    alive: Option<Alive>,
}

impl Scheduler {
    /// Without reporting (a test's).
    #[cfg(test)]
    pub(crate) fn new(ctx: BotContext, client: Client) -> Self {
        Self::build(ctx, client, None)
    }

    /// With `alive`: the day's posts and each upkeep reported for the status file.
    fn build(ctx: BotContext, client: Client, alive: Option<Alive>) -> Self {
        let at = ctx.config.schedule.reminder_time;
        let job = Job::new(
            "plan and reminders",
            ctx.zone,
            Delivery::AtLeastOnce,
            Duration::ZERO,
            move || Some(Rule::daily(at)),
        )
        .until_day_end()
        .look_again_every(ROUND)
        .max_sleep(ROUND);
        let mut day = Runner::new(job);
        if let Some(alive) = &alive {
            day = day.report_to(alive.clone());
        }
        Self {
            ctx,
            client,
            day,
            upkeep: Every::new("upkeep", ROUND),
            alive,
        }
    }

    /// One round at `now`; returns when the next is due.
    pub(crate) async fn round_at(&mut self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let ctx = &self.ctx;
        let _operation = ctx.operations.lock().await;
        let room = self.client.get_room(&ctx.room_id);
        let alive = self.alive.as_ref();
        let here = room.as_ref();
        let upkept = self
            .upkeep
            .round(now, &mut || async move {
                match upkeep(ctx, here, now).await {
                    Ok(()) => {
                        alive.inspect(|alive| alive.ok());
                        Outcome::Done
                    }
                    Err(e) => {
                        error!("Scheduler error: {e}");
                        alive.inspect(|alive| alive.failed("scheduler round failed"));
                        Outcome::RetryIn(ROUND)
                    }
                }
            })
            .await;
        let Some(room) = room else {
            return Some(upkept);
        };
        let posted = self
            .day
            .round(&DayDone(ctx), now, &mut |slot| day(ctx, &room, slot))
            .await;
        schedule::earliest([Some(upkept), posted])
    }
}

impl Rounds for Scheduler {
    async fn round(&mut self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.round_at(now).await
    }
}

/// A round of a scheduler that has just started, at the current time.
#[cfg(test)]
pub(crate) async fn tick(ctx: &BotContext, client: &Client) -> anyhow::Result<()> {
    Scheduler::new(ctx.clone(), client.clone())
        .round_at(Utc::now())
        .await;
    Ok(())
}

/// The ISO week of `date`.
fn iso_week(date: NaiveDate) -> (i32, u32) {
    (date.iso_week().year(), date.iso_week().week())
}

/// The upkeep, every 30 minutes: the plan's horizon, records no longer needed, the change
/// notices (`notices`, not at night), and from the reminder time until midnight the 🆘
/// requests (the admins hear of one nobody took) and this week's plan as it reads now (a
/// change to next week's turns shows in it).
async fn upkeep(ctx: &BotContext, room: Option<&Room>, now: DateTime<Utc>) -> anyhow::Result<()> {
    roll_planning_horizon(ctx).await?;
    let Some(room) = room else {
        warn!("Scheduler: bot is not in room {}", ctx.room_id);
        return Ok(());
    };
    let local_now = now.with_timezone(&ctx.zone.tz());
    let today = local_now.date_naive();
    let (year, week) = iso_week(today);
    {
        let mut state = ctx.state.lock().await;
        let told = state.prune_told_holders(today);
        if state.prune_sent_reminders((year, week)) || told {
            state.save(&ctx.state_path).await?;
        }
    }
    // Who holds a turn coming up changed: tell them (not at night).
    // A failed notice is tried again next time; it must not hold up the plan.
    if let Err(e) = crate::notices::run(ctx, room, local_now).await {
        warn!("Change notice: {e}");
    }
    if !from_reminder_time(ctx, now) {
        return Ok(());
    }
    // 🆘 requests: close settled ones; nobody stepped in by the start of
    // the turn → tell the admins.
    crate::trades::tidy(ctx, room, true).await;
    edit_plan(ctx, room, year, week).await;
    Ok(())
}

/// Whether today's reminder time has come (until midnight): the day's slot is open.
fn from_reminder_time(ctx: &BotContext, now: DateTime<Utc>) -> bool {
    Rule::daily(ctx.config.schedule.reminder_time)
        .due_in(ctx.zone, now, Window::DayEnd)
        .is_some()
}

/// Whether the weekly plan is still to go out on `date`: its week has turns, the day is the
/// plan's weekday or later, and it is not out yet ([`weekly_plan_due`]).
fn plan_due(state: &crate::state::State, ctx: &BotContext, date: NaiveDate) -> bool {
    let (year, week) = iso_week(date);
    let weekday = date.weekday().num_days_from_monday() as u8;
    plan_has_turns(state, year, week)
        && weekly_plan_due(
            state,
            year,
            week,
            weekday,
            ctx.config.schedule.reminder_weekday,
        )
}

/// The ledger of the day's posts: what the state records of them, as the version before the
/// shared scheduler wrote it (nothing new on disk). A day is done when its week's plan needs no
/// post that day and none of its turns needs a reminder.
struct DayDone<'a>(&'a BotContext);

impl Ledger for DayDone<'_> {
    async fn is_done(&self, _entry: &str, slot: &Slot) -> anyhow::Result<bool> {
        let date = slot.local.date();
        let fw = self.0.config.schedule.final_reminder_weekday;
        let state = self.0.state.lock().await;
        Ok(!plan_due(&state, self.0, date)
            && [ReminderKind::Initial, ReminderKind::Final]
                .iter()
                .all(|kind| turns_to_remind(&state, date, kind, fw).is_empty()))
    }

    async fn mark_done(&self, _entry: &str, _slot: &Slot) -> anyhow::Result<()> {
        // the plan and the reminders record themselves as they go out
        Ok(())
    }
}

/// The day's posts on the day of `slot`: the weekly plan if it is due ([`plan_due`]), then the
/// reminders of the turns that start or end that day ([`turns_to_remind`]). What failed is tried
/// again in 30 minutes, that day.
async fn day(ctx: &BotContext, room: &Room, slot: Slot) -> Outcome {
    let date = slot.local.date();
    let (year, week) = iso_week(date);
    let mut posted = false;
    let mut failed = false;
    // ── Weekly plan: every turn of the week and next week's, posted and pinned once
    if plan_due(&*ctx.state.lock().await, ctx, date) {
        // Posted with its buttons, kept and pinned once it is out (`tracked`); while the
        // homeserver is away it waits, also across a restart, and goes out once.
        let how = mxbot_common::live::Show::default().keyed(SendKey::stored(plan_txn(year, week)));
        match crate::tracked::show(ctx, &crate::tracked::plan(year, week), room.room_id(), how)
            .await
        {
            Ok(true) => info!("Sent consolidated weekly plan for week {week}/{year}"),
            Ok(false) => warn!("The weekly plan for week {week}/{year} waits for the homeserver"),
            Err(e) => {
                warn!("The weekly plan for week {week}/{year}: {e:#}");
                failed = true;
            }
        }
        posted |= !failed;
    }

    // ── Turn reminders: a shift starting today, open turns ending today ──────
    for kind in [ReminderKind::Initial, ReminderKind::Final] {
        let turns = {
            let state = ctx.state.lock().await;
            turns_to_remind(
                &state,
                date,
                &kind,
                ctx.config.schedule.final_reminder_weekday,
            )
        };
        if turns.is_empty() {
            continue;
        }
        let note = match kind {
            ReminderKind::Initial => ReminderNote::StartsToday,
            _ => ReminderNote::EndsToday,
        };
        let txn = reminder_txn(&kind, &turns);
        let turn_ids = turns.iter().map(|(g, t)| (g.id.clone(), t.shift)).collect();
        // Kept as sent also while it waits for the homeserver: it goes out once it is back.
        match send_reminder(ctx, room, note, (year, week), turn_ids, Some(txn)).await {
            Ok(Reminder::Waits) => warn!("The {kind:?} reminder waits for the homeserver"),
            Ok(_) => {}
            Err(e) => {
                error!("Scheduler error: {e}");
                return Outcome::RetryIn(ROUND);
            }
        }
        let mut state = ctx.state.lock().await;
        for (group, turn) in &turns {
            state.mark_reminder_sent(&group.id, turn.year, turn.week, turn.shift, kind.clone());
        }
        if let Err(e) = state.save(&ctx.state_path).await {
            error!("Scheduler error: {e}");
            return Outcome::RetryIn(ROUND);
        }
        info!("Sent {kind:?} reminder for {} turn(s)", turns.len());
        posted = true;
    }
    if failed {
        Outcome::RetryIn(ROUND)
    } else if posted {
        Outcome::Done
    } else {
        Outcome::Skipped
    }
}

/// Whether the weekly plan of `year`/`week` is still to be posted on
/// `weekday`: on the configured `plan_weekday` (or later that week, when
/// the bot was down then) but only once (also across a restart).
pub(crate) fn weekly_plan_due(
    state: &crate::state::State,
    year: i32,
    week: u32,
    weekday: u8,
    plan_weekday: u8,
) -> bool {
    // Per-group initial reminders are from the scheduler before the
    // consolidated plan; a week that has them needs no plan.
    let any_per_group_sent = state
        .cleaning_groups
        .iter()
        .any(|g| state.reminder_sent(&g.id, year, week, 0, &ReminderKind::Initial));
    weekday >= plan_weekday
        && !state.reminder_sent("*", year, week, 0, &ReminderKind::Initial)
        && !any_per_group_sent
        && !state
            .weekly_plan_canonical
            .contains_key(&format!("{year}-W{week:02}"))
}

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
fn wanted_pins(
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
fn newest_plan(state: &crate::state::State, (year, week): (i32, u32)) -> Option<OwnedEventId> {
    let this_week = format!("{year}-W{week:02}");
    state
        .weekly_plan_canonical
        .iter()
        .filter(|(key, _)| key.as_str() <= this_week.as_str())
        .max_by(|a, b| a.0.cmp(b.0))
        .and_then(|(_, id)| id.parse().ok())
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
async fn refresh_reminders(ctx: &BotContext, room: &Room, year: i32, week: u32) {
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
                directory_id: None,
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

// ── Startup reconciliation ──────────────────────────────────────────────────

/// Startup self-healing for the current week's pinned plan message: what the server shows
/// for it (its newest edit) is compared with what persisted state says it should show, and
/// it is edited in place where it differs (`Live::reconcile_where`). Gone (redacted, not
/// found) while the week still has turns: posted anew, with its buttons, and pinned. State is
/// authoritative throughout: the server is only read to check the message. A message that
/// could not be read is left as it is.
///
/// Called once, after the initial sync completes and before the scheduler loop starts
/// ticking. A failure here is logged and does not prevent the bot from starting.
pub async fn reconcile_on_startup(ctx: &BotContext, client: &Client) {
    let _operation = ctx.operations.lock().await;
    let Some(room) = client.get_room(&ctx.room_id) else {
        warn!(
            "Reconcile: bot is not in room {}, skipping startup reconciliation",
            ctx.room_id
        );
        return;
    };
    let (year, week) = current_iso_week();
    let week_key = format!("{year}-W{week:02}");
    let (tracked, due) = {
        let state = ctx.state.lock().await;
        (
            state.weekly_plan_canonical.contains_key(&week_key),
            plan_has_turns(&state, year, week),
        )
    };
    if !tracked {
        info!("Reconcile: no weekly plan tracked for {week_key}, nothing to check");
        return;
    }
    let Some(live) = ctx.live.get() else {
        warn!("Reconcile: the live messages are not open");
        return;
    };
    let id = crate::tracked::plan(year, week);
    let gone = match live.reconcile_where(|shown| shown.id == id).await {
        Ok(gone) => gone,
        Err(e) => {
            error!("Reconcile: could not check the {week_key} plan message: {e:#}");
            return;
        }
    };
    if !gone.iter().any(|shown| shown.id == id) {
        info!("Reconcile: {week_key} plan message checked against what the server shows");
        return;
    }
    if !due {
        return;
    }
    warn!("Reconcile: stored plan event for {week_key} is missing/inaccessible, recreating");
    match live
        .show_as(&id, room.room_id(), mxbot_common::live::Show::anew(false))
        .await
    {
        Ok(true) => info!("Reconcile: recreated the {week_key} plan message and pinned it"),
        Ok(false) => {
            warn!("Reconcile: the recreated {week_key} plan message waits for the homeserver")
        }
        Err(e) => error!("Reconcile: failed to recreate {week_key} plan message: {e:#}"),
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{CleaningGroup, Person, SlotAssignment},
        state::{Absence, State},
    };
    use matrix_sdk::ruma::events::room::message::{Relation, RoomMessageEventContent};
    use std::collections::{HashMap, HashSet};

    #[test]
    fn only_the_newest_plan_stays_pinned_of_the_bots_messages() {
        let id = |s: &str| OwnedEventId::try_from(s).unwrap();
        let pinned = [
            id("$plan38"),
            id("$house_rules"),
            id("$plan39"),
            id("$plan40"),
        ];
        let bots: HashSet<_> = [id("$plan38"), id("$plan39")].into();
        // People's pins stay where they were; the plan goes last (newest).
        let wanted = wanted_pins(&pinned, Some(&id("$plan40")), &bots);
        assert_eq!(wanted, [id("$house_rules"), id("$plan40")]);
        // Applying it again changes nothing. No needless state event.
        assert_eq!(wanted_pins(&wanted, Some(&id("$plan40")), &bots), wanted);
        // No plan yet: only the bot's pins go.
        assert_eq!(
            wanted_pins(&pinned, None, &bots),
            [id("$house_rules"), id("$plan40")]
        );

        // On startup: this week's plan, else the newest before it.
        let mut state = State::default();
        for (key, eid) in [
            ("2026-W38", "$plan38"),
            ("2026-W39", "$plan39"),
            ("2026-W41", "$plan41"),
        ] {
            state.weekly_plan_canonical.insert(key.into(), eid.into());
        }
        assert_eq!(newest_plan(&state, (2026, 40)), Some(id("$plan39")));
        assert_eq!(newest_plan(&state, (2026, 41)), Some(id("$plan41")));
        assert_eq!(newest_plan(&state, (2026, 37)), None);
    }

    #[test]
    fn a_reminder_is_short_pings_only_whos_open_and_shows_whos_done() {
        let alice = Person::new_matrix("@alice:example.org");
        let bob = Person::new_matrix("@bob:example.org");
        let dan = Person::new_named("Dan");
        let mut floor = CleaningGroup::new("Floor");
        floor.slots = vec![
            crate::domain::CleaningSlot::new("Tannhof"),
            crate::domain::CleaningSlot::new("Birke"),
        ];
        let kitchen = CleaningGroup::new("Kitchen");
        let mut hall = CleaningGroup::new("Hall");
        hall.member_ids = vec![dan.id.clone()];
        let (year, week) = (2024, 10);
        let mut state = State::default();
        for (group, slot, who) in [
            (&floor, 0, Some(&alice.id)),
            (&floor, 1, Some(&bob.id)),
            (&kitchen, 0, Some(&dan.id)),
            (&hall, 0, None),
        ] {
            state.slot_assignments.push(SlotAssignment {
                group_id: group.id.clone(),
                slot_index: slot,
                iso_year: year,
                iso_week: week,
                shift: 0,
                person_id: who.cloned(),
                source: Default::default(),
            });
        }
        let turns: Vec<_> = [&floor, &kitchen, &hall]
            .iter()
            .map(|g| (g.id.clone(), 0))
            .collect();
        let (floor_id, alice_id) = (floor.id.clone(), alice.id.clone());
        state.persons = vec![alice, bob, dan];
        state.cleaning_groups = vec![floor, kitchen, hall.clone()];

        let (text, mxids) = reminder_text(
            &state,
            ReminderNote::EndsToday,
            (year, week),
            &turns,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            text,
            "⏰ Still open, ends today: @alice:example.org (Floor · Tannhof) · \
             @bob:example.org (Floor · Birke) · Dan (Kitchen)\n\
             ✅ here or on the plan when done · 🆘 give away"
        );
        assert_eq!(mxids, ["@alice:example.org", "@bob:example.org"]);

        // With the plan posted, "the plan" links to it.
        let link = permalink("!room:example.org", "$ab/c+d", Some("example.org"));
        assert_eq!(
            link,
            "https://matrix.to/#/!room:example.org/$ab%2Fc%2Bd?via=example.org"
        );
        let (text, _) = reminder_text(
            &state,
            ReminderNote::EndsToday,
            (year, week),
            &turns,
            Some(&link),
            None,
        )
        .unwrap();
        assert!(
            text.ends_with(&format!(
                "✅ here or on [the plan]({link}) when done · 🆘 give away"
            )),
            "{text}"
        );
        let content = crate::format::intentional(crate::format::mentionify(&text));
        let html = &content.msgtype;
        let html = match html {
            matrix_sdk::ruma::events::room::message::MessageType::Text(t) => {
                t.formatted.as_ref().unwrap().body.clone()
            }
            _ => unreachable!(),
        };
        assert!(
            html.contains(&format!(r#"<a href="{link}">the plan</a>"#)),
            "{html}"
        );
        // The link pings nobody.
        assert_eq!(
            content.mentions.unwrap().user_ids.len(),
            2,
            "only Alice and Bob, who are open"
        );

        // Alice is done: she moves to the ✅ line, as a pill that pings nobody.
        state
            .apply_event(crate::analytics::DomainEvent::CleaningCompleted {
                completed_on: None,
                group_id: floor_id.clone(),
                slot_id: Some(state.cleaning_groups[0].slots[0].id.clone()),
                person_id: alice_id,
                responsible_person_ids: vec![],
                iso_year: year,
                iso_week: week,
                shift: 0,
            })
            .unwrap();
        let (text, mxids) = reminder_text(
            &state,
            ReminderNote::EndsToday,
            (year, week),
            &turns,
            None,
            None,
        )
        .unwrap();
        assert!(
            text.contains(
                "\n✅ [alice](https://matrix.to/#/@alice:example.org) (Floor · Tannhof)\n"
            ),
            "{text}"
        );
        assert_eq!(mxids, ["@bob:example.org"]);

        // Everyone done (or excused): it says so, and asks nothing more.
        state.completions.clear();
        let all_done: Vec<_> = state
            .cleaning_groups
            .iter()
            .map(|g| {
                (
                    g.id.clone(),
                    g.slots.iter().map(|s| s.id.clone()).collect::<Vec<_>>(),
                )
            })
            .collect();
        for (group_id, slots) in all_done {
            let slots = if slots.is_empty() {
                vec![None]
            } else {
                slots.into_iter().map(Some).collect()
            };
            for slot_id in slots {
                state
                    .apply_event(crate::analytics::DomainEvent::CleaningCompleted {
                        completed_on: None,
                        group_id: group_id.clone(),
                        slot_id,
                        person_id: state.persons[2].id.clone(),
                        responsible_person_ids: vec![],
                        iso_year: year,
                        iso_week: week,
                        shift: 0,
                    })
                    .unwrap();
            }
        }
        let (text, mxids) = reminder_text(
            &state,
            ReminderNote::EndsToday,
            (year, week),
            &turns,
            None,
            None,
        )
        .unwrap();
        assert!(text.starts_with("✨ All done. Thanks!\n✅ "), "{text}");
        assert!(!text.contains("when done"), "{text}");
        assert!(mxids.is_empty());

        // Only unassigned turns: nobody to remind.
        assert!(reminder_text(
            &state,
            ReminderNote::StillOpen,
            (year, week),
            &[(hall.id, 0)],
            None,
            None
        )
        .is_none());
    }

    #[test]
    fn a_missed_weekly_plan_is_caught_up_once_also_after_a_restart() {
        let mut state = State::default();
        state.cleaning_groups.push(CleaningGroup::new("Hall"));
        let (year, week) = (2026, 40);
        // Plan day Wednesday: not before, but any later day of the week.
        assert!(!weekly_plan_due(&state, year, week, 1, 2));
        assert!(weekly_plan_due(&state, year, week, 2, 2));
        assert!(weekly_plan_due(&state, year, week, 5, 2));
        // Posted (on Saturday, after downtime): never again that week.
        state
            .weekly_plan_canonical
            .insert(format!("{year}-W{week:02}"), "$plan".into());
        let restored: State =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert!(!weekly_plan_due(&restored, year, week, 6, 2));
        assert!(weekly_plan_due(&restored, year, week + 1, 2, 2));
    }

    #[test]
    fn a_plan_with_nothing_due_says_so() {
        let state = State::default();
        let (plan, mxids) = build_weekly_plan(&state, 2026, 40, &[]);
        assert!(plan.ends_with("\nNo cleaning due this week."), "{plan}");
        assert!(mxids.is_empty());
    }

    #[test]
    fn plan_marks_an_already_frozen_but_now_absent_assignee_as_away() {
        // The frozen assignment itself is untouched by the absence (see
        // resolver::materialize's tests). This only checks that the
        // dashboard additionally surfaces it, so someone knows a
        // takeover/swap/assign is expected instead of Alice showing up.
        let alice = Person::new_matrix("@alice:example.org");
        let aid = alice.id.clone();
        let mut group = CleaningGroup::new("Kitchen");
        let gid = group.id.clone();
        group.member_ids = vec![aid.clone()];

        let mut state = State::default();
        state.persons.push(alice);
        let year = 2024;
        let week = 10;
        state.slot_assignments.push(SlotAssignment {
            group_id: gid.clone(),
            slot_index: 0,
            iso_year: year,
            iso_week: week,
            shift: 0,
            person_id: Some(aid.clone()),
            source: Default::default(),
        });
        state.absences.push(Absence {
            person_id: aid,
            group_id: gid.clone(),
            from_year: year,
            from_week: week,
            duration_weeks: 1,
        });
        state.cleaning_groups.push(group);

        let (plan, _mxids) = build_weekly_plan(&state, year, week, &state.cleaning_groups);
        assert!(plan.contains("🌴 away"), "{plan}");
    }

    #[test]
    fn refreshing_the_plan_after_completion_keeps_the_person_visible_as_done() {
        // Reproduces the group-disappears-on-refresh bug: `refresh_pinned_plan`
        // and `announce_weekly_plan` used to select which groups to render via
        // `is_due` alone. Once the sole responsible person marked their task
        // done, `is_due` flipped to false and the whole group (including the
        // person who just finished) dropped out of the re-rendered message
        // instead of showing "✅ ... cleaned". `belongs_in_weekly_plan` is what
        // both call sites now filter on; this checks it end-to-end through
        // `build_weekly_plan`.
        let bob = Person::new_matrix("@bob:example.org");
        let bid = bob.id.clone();
        let mut group = CleaningGroup::new("Kitchen");
        let gid = group.id.clone();
        group.member_ids = vec![bid.clone()];

        let mut state = State::default();
        state.persons.push(bob);
        let year = 2024;
        let week = 10;
        state.slot_assignments.push(SlotAssignment {
            group_id: gid.clone(),
            slot_index: 0,
            iso_year: year,
            iso_week: week,
            shift: 0,
            person_id: Some(bid.clone()),
            source: Default::default(),
        });
        state.completions.push(crate::state::Completion {
            completed_on: None,
            group_id: gid.clone(),
            slot_id: None,
            completed_by_id: bid,
            responsible_person_ids: vec![],
            iso_year: year,
            iso_week: week,
            shift: 0,
            completed_at: chrono::Utc::now(),
            skipped: false,
        });
        state.cleaning_groups.push(group);

        // What refresh_pinned_plan / announce_weekly_plan now render.
        let due_groups: Vec<_> = state
            .cleaning_groups
            .iter()
            .filter(|g| state.belongs_in_weekly_plan(g, year, week))
            .cloned()
            .collect();
        assert_eq!(
            due_groups.len(),
            1,
            "the completed group must still be included"
        );

        let (plan, _mxids) = build_weekly_plan(&state, year, week, &due_groups);
        assert!(
            plan.contains("✅ bob") || plan.contains("✅ @bob:example.org"),
            "{plan}"
        );
    }

    // ── Mentions ──────────────────────────────────────────────────────────────
    //
    // Regression coverage for a bug where `build_weekly_plan` rendered a
    // *completed* assignee's line with `p.display_name` instead of
    // `person_label(p)`. Since `person_label` is what puts the raw
    // `@mxid:server` token into the text for `extract_mxids`/`mentionify_*`
    // to find, the completed line silently stopped producing a real Matrix
    // mention (no `m.mentions` entry, no clickable pill). It just showed
    // plain display-name text, even though the person was still a room
    // member with a valid Matrix ID.

    fn plan_body(c: &RoomMessageEventContent) -> (String, Option<String>) {
        use matrix_sdk::ruma::events::room::message::MessageType;
        match &c.msgtype {
            MessageType::Text(t) => (t.body.clone(), t.formatted.as_ref().map(|f| f.body.clone())),
            _ => panic!("unexpected msgtype"),
        }
    }

    fn uid(s: &str) -> OwnedUserId {
        <&matrix_sdk::ruma::UserId>::try_from(s).unwrap().to_owned()
    }

    #[test]
    fn weekly_plan_mentions_a_completed_room_member_with_a_real_mxid_pill() {
        let alice = Person::new_matrix("@alice:example.org");
        let aid = alice.id.clone();
        let mut group = CleaningGroup::new("Kitchen");
        let gid = group.id.clone();
        group.member_ids = vec![aid.clone()];

        let mut state = State::default();
        state.persons.push(alice);
        let (year, week) = (2024, 10);
        state.slot_assignments.push(SlotAssignment {
            group_id: gid.clone(),
            slot_index: 0,
            iso_year: year,
            iso_week: week,
            shift: 0,
            person_id: Some(aid.clone()),
            source: Default::default(),
        });
        state.completions.push(crate::state::Completion {
            completed_on: None,
            group_id: gid.clone(),
            slot_id: None,
            completed_by_id: aid,
            responsible_person_ids: vec![],
            iso_year: year,
            iso_week: week,
            shift: 0,
            completed_at: chrono::Utc::now(),
            skipped: false,
        });
        state.cleaning_groups.push(group);

        let due_groups: Vec<_> = state
            .cleaning_groups
            .iter()
            .filter(|g| state.belongs_in_weekly_plan(g, year, week))
            .cloned()
            .collect();
        let (raw_msg, mxids) = build_weekly_plan(&state, year, week, &due_groups);
        assert!(
            mxids.contains(&"@alice:example.org".to_string()),
            "{mxids:?}"
        );

        let mut names = HashMap::new();
        names.insert("@alice:example.org".to_string(), "Alice".to_string());
        let content = crate::format::mentionify_with_names(&raw_msg, &names);

        let mentions = content
            .mentions
            .clone()
            .expect("completed member must still produce m.mentions");
        assert!(
            mentions.user_ids.contains(&uid("@alice:example.org")),
            "{mentions:?}"
        );

        let (_, html) = plan_body(&content);
        let html = html.expect("should have an HTML body with a mention pill");
        assert!(
            html.contains(r#"href="https://matrix.to/#/@alice:example.org""#),
            "expected a real mention pill, got: {html}"
        );
        assert!(
            html.contains(">Alice<"),
            "pill should show the display name: {html}"
        );
    }

    #[test]
    fn weekly_plan_mentions_every_assigned_room_member_across_groups() {
        let alice = Person::new_matrix("@alice:example.org");
        let bob = Person::new_matrix("@bob:example.org");
        let (aid, bid) = (alice.id.clone(), bob.id.clone());

        let mut kitchen = CleaningGroup::new("Kitchen");
        kitchen.member_ids = vec![aid.clone()];
        let mut bath = CleaningGroup::new("Bathroom");
        bath.member_ids = vec![bid.clone()];
        let (kid, wid) = (kitchen.id.clone(), bath.id.clone());

        let mut state = State::default();
        state.persons.push(alice);
        state.persons.push(bob);
        let (year, week) = (2024, 10);
        state.slot_assignments.push(SlotAssignment {
            group_id: kid,
            slot_index: 0,
            iso_year: year,
            iso_week: week,
            shift: 0,
            person_id: Some(aid),
            source: Default::default(),
        });
        state.slot_assignments.push(SlotAssignment {
            group_id: wid,
            slot_index: 0,
            iso_year: year,
            iso_week: week,
            shift: 0,
            person_id: Some(bid),
            source: Default::default(),
        });
        state.cleaning_groups.push(kitchen);
        state.cleaning_groups.push(bath);

        let (raw_msg, mxids) = build_weekly_plan(&state, year, week, &state.cleaning_groups);
        assert_eq!(mxids.len(), 2, "{mxids:?}");

        let mut names = HashMap::new();
        names.insert("@alice:example.org".to_string(), "Alice".to_string());
        names.insert("@bob:example.org".to_string(), "Bob".to_string());
        let content = crate::format::mentionify_with_names(&raw_msg, &names);

        let mentions = content.mentions.expect("m.mentions must be set");
        assert_eq!(mentions.user_ids.len(), 2, "{mentions:?}");
        assert!(mentions.user_ids.contains(&uid("@alice:example.org")));
        assert!(mentions.user_ids.contains(&uid("@bob:example.org")));
    }

    #[test]
    fn weekly_plan_falls_back_to_plain_text_for_an_unresolvable_or_matrix_less_person() {
        // No Matrix ID at all: `person_label` falls back to the plain
        // display name, so the text never contains an `@mxid` token. The
        // message must still render without panicking and without a bogus
        // mention.
        let mut carol = Person::new_matrix("@carol:example.org");
        carol.matrix_id = None;
        let cid = carol.id.clone();
        let mut group = CleaningGroup::new("Kitchen");
        let gid = group.id.clone();
        group.member_ids = vec![cid.clone()];

        let mut state = State::default();
        state.persons.push(carol);
        let (year, week) = (2024, 10);
        state.slot_assignments.push(SlotAssignment {
            group_id: gid,
            slot_index: 0,
            iso_year: year,
            iso_week: week,
            shift: 0,
            person_id: Some(cid),
            source: Default::default(),
        });
        state.cleaning_groups.push(group);

        let (raw_msg, mxids) = build_weekly_plan(&state, year, week, &state.cleaning_groups);
        assert!(
            mxids.is_empty(),
            "person without a Matrix ID must not be listed for mention: {mxids:?}"
        );

        // Even if a stale/unresolvable mxid ended up in the text, `names::labels`
        // falls back to its localpart: `mentionify_with_names` must
        // still degrade gracefully (no panic, message still sendable) rather
        // than dropping the line or failing.
        let content = crate::format::mentionify_with_names(&raw_msg, &HashMap::new());
        let (plain, _) = plan_body(&content);
        assert!(plain.contains("carol"), "{plain}");
    }

    #[test]
    fn refreshing_the_plan_to_completed_preserves_the_mention_across_the_edit() {
        // The same `build_weekly_plan` + `mentionify_with_names` pipeline is
        // reused by the initial send, `refresh_pinned_plan`'s edit path, and
        // startup reconciliation's edit/recreate path, so a mention present
        // before completion must still be present in the re-rendered text
        // used for the edit after completion.
        let dave = Person::new_matrix("@dave:example.org");
        let did = dave.id.clone();
        let mut group = CleaningGroup::new("Kitchen");
        let gid = group.id.clone();
        group.member_ids = vec![did.clone()];

        let mut state = State::default();
        state.persons.push(dave);
        let (year, week) = (2024, 10);
        state.slot_assignments.push(SlotAssignment {
            group_id: gid.clone(),
            slot_index: 0,
            iso_year: year,
            iso_week: week,
            shift: 0,
            person_id: Some(did.clone()),
            source: Default::default(),
        });
        state.cleaning_groups.push(group.clone());

        let mut names = HashMap::new();
        names.insert("@dave:example.org".to_string(), "Dave".to_string());

        // Before completion.
        let (msg_open, mxids_open) = build_weekly_plan(&state, year, week, &state.cleaning_groups);
        assert!(mxids_open.contains(&"@dave:example.org".to_string()));
        let mentions_open = crate::format::mentionify_with_names(&msg_open, &names)
            .mentions
            .expect("m.mentions must be set before completion");
        assert!(mentions_open.user_ids.contains(&uid("@dave:example.org")));

        // Dave marks his task done. This is what triggers the edit/refresh.
        state.completions.push(crate::state::Completion {
            completed_on: None,
            group_id: gid.clone(),
            slot_id: None,
            completed_by_id: did,
            responsible_person_ids: vec![],
            iso_year: year,
            iso_week: week,
            shift: 0,
            completed_at: chrono::Utc::now(),
            skipped: false,
        });

        let due_groups: Vec<_> = state
            .cleaning_groups
            .iter()
            .filter(|g| state.belongs_in_weekly_plan(g, year, week))
            .cloned()
            .collect();
        let (msg_done, mxids_done) = build_weekly_plan(&state, year, week, &due_groups);
        assert!(
            mxids_done.contains(&"@dave:example.org".to_string()),
            "{mxids_done:?}"
        );

        let content_done = crate::format::mentionify_with_names(&msg_done, &names);
        let mentions_done = content_done
            .mentions
            .clone()
            .expect("m.mentions must survive the edit after completion");
        assert!(mentions_done.user_ids.contains(&uid("@dave:example.org")));

        let (_, html_done) = plan_body(&content_done);
        let html_done = html_done.expect("edited message should still carry a mention pill");
        assert!(
            html_done.contains(r#"href="https://matrix.to/#/@dave:example.org""#),
            "{html_done}"
        );
    }

    #[test]
    fn a_plan_edit_only_notifies_people_new_on_the_plan() {
        // Dave was on the plan; Erin just took over a turn. The edit keeps
        // both pills, but only Erin gets a notification.
        let before = "🧹 Week 10\n⬜ @dave:example.org";
        let after = "🧹 Week 10\n✅ @dave:example.org\n⬜ @erin:example.org";
        let edit = crate::format::message(after)
            .edit(
                &plan1_event_id(),
                Notify::only_new(previous_mentions(before)),
            )
            .render(None);
        let notified = edit.mentions.expect("the edit carries mentions");
        assert_eq!(
            notified.user_ids.into_iter().collect::<Vec<_>>(),
            vec![uid("@erin:example.org")]
        );
        let Some(Relation::Replacement(replacement)) = edit.relates_to else {
            panic!("an edit");
        };
        let shown = replacement
            .new_content
            .mentions
            .expect("new content mentions");
        assert!(shown.user_ids.contains(&uid("@dave:example.org")));
    }

    #[test]
    fn weekly_plan_reads_well_on_a_phone() {
        // Rooms are an indented subtitle (of the group, or of each slot)
        // instead of a long tail on every line; done lines keep their slot.
        let alice = Person::new_matrix("@alice:example.org");
        let bob = Person::new_named("Bob");
        let mut hall = CleaningGroup::new("Hall");
        hall.room_names = vec!["Stairs".into(), "Entrance".into()];
        hall.member_ids = vec![bob.id.clone()];
        let mut floor = CleaningGroup::new("Floor");
        let mut tannhof = crate::domain::CleaningSlot::new("Tannhof");
        tannhof.room_names = vec!["Toilet".into(), "Shower".into()];
        floor.slots = vec![tannhof, crate::domain::CleaningSlot::new("Birke")];
        floor.member_ids = vec![alice.id.clone(), bob.id.clone()];
        let mut state = State::default();
        let (year, week) = (2024, 10);
        for (group, slot, who) in [
            (&hall, 0, &bob.id),
            (&floor, 0, &alice.id),
            (&floor, 1, &bob.id),
        ] {
            state.slot_assignments.push(SlotAssignment {
                group_id: group.id.clone(),
                slot_index: slot,
                iso_year: year,
                iso_week: week,
                shift: 0,
                person_id: Some(who.clone()),
                source: Default::default(),
            });
        }
        state.completions.push(crate::state::Completion {
            completed_on: None,
            group_id: floor.id.clone(),
            slot_id: Some(floor.slots[0].id.clone()),
            completed_by_id: alice.id.clone(),
            responsible_person_ids: vec![],
            iso_year: year,
            iso_week: week,
            shift: 0,
            completed_at: chrono::Utc::now(),
            skipped: false,
        });
        state.persons = vec![alice, bob];
        state.cleaning_groups = vec![hall, floor];
        let (plan, mxids) = build_weekly_plan(&state, year, week, &state.cleaning_groups);
        let i = view::INDENT;
        // This week's part (next week's: `next_week_is_a_heads_up_with_one_ping_each`).
        let (plan, _) = plan.split_once("\n\n👀").unwrap();
        assert_eq!(
            plan,
            format!(
                "🧹 **{}**\n✅ done · 🆘 give away · 🔄 swap · 🙋 take over\n\n\
                 **Hall**\n{i}🧽 Stairs, Entrance\n❌ Bob · missed\n\n\
                 **Floor**\n✅ Tannhof: @alice:example.org · {}\n{i}🚽 Toilet · 🚿 Shower\n❌ Birke: Bob · missed",
                view::week_label(year, week), crate::state::local_time(state.completions[0].completed_at).format("%a %-d %b")
            )
        );
        assert_eq!(mxids, vec!["@alice:example.org".to_owned()]);

        // Once every part is done (or excused), the plan says thanks
        // instead of asking for reactions.
        let hall_id = state.cleaning_groups[0].id.clone();
        let floor_id = state.cleaning_groups[1].id.clone();
        let birke = state.cleaning_groups[1].slots[1].id.clone();
        let bob_id = state.persons[1].id.clone();
        for (group_id, slot_id, skipped) in [(hall_id, None, true), (floor_id, Some(birke), false)]
        {
            state.completions.push(crate::state::Completion {
                completed_on: None,
                group_id,
                slot_id,
                completed_by_id: bob_id.clone(),
                responsible_person_ids: vec![],
                iso_year: year,
                iso_week: week,
                shift: 0,
                completed_at: chrono::Utc::now(),
                skipped,
            });
        }
        let (plan, _) = build_weekly_plan(&state, year, week, &state.cleaning_groups);
        assert_eq!(
            plan.lines().nth(1),
            Some("✨ All done for this week. Thanks! 💛"),
            "{plan}"
        );
    }

    fn plan1_event_id() -> OwnedEventId {
        "$plan1:example.org".parse().unwrap()
    }

    // ── Next week's heads-up, last reminders ───────────────────────────────────

    fn freeze(state: &mut State, group: &CleaningGroup, slot: usize, turn: Turn, who: &Person) {
        state.slot_assignments.push(SlotAssignment {
            group_id: group.id.clone(),
            slot_index: slot,
            iso_year: turn.year,
            iso_week: turn.week,
            shift: turn.shift,
            person_id: Some(who.id.clone()),
            source: Default::default(),
        });
    }

    fn done(state: &mut State, group: &CleaningGroup, turn: Turn, by: &Person) {
        state.completions.push(crate::state::Completion {
            completed_on: None,
            group_id: group.id.clone(),
            slot_id: None,
            completed_by_id: by.id.clone(),
            responsible_person_ids: vec![],
            iso_year: turn.year,
            iso_week: turn.week,
            shift: turn.shift,
            completed_at: chrono::Utc::now(),
            skipped: false,
        });
    }

    /// Kitchen (whole weeks), Bath (Mon–Wed, Thu–Sun) and a paused Attic,
    /// this week and next: Alice has Kitchen both weeks, Bob a Bath shift
    /// both weeks, Dan this week's other one, Carol cleaned next week's
    /// first Bath shift already.
    fn two_weeks() -> (State, (i32, u32), (i32, u32)) {
        let [alice, bob, carol] =
            ["alice", "bob", "carol"].map(|n| Person::new_matrix(&format!("@{n}:example.org")));
        let dan = Person::new_named("Dan");
        let kitchen = CleaningGroup::new("Kitchen");
        let mut bath = CleaningGroup::new("Bath");
        bath.rhythm = crate::rhythm::Rhythm {
            every_weeks: Some(1),
            shift_starts: crate::rhythm::Rhythm::times_per_week(2),
            ..Default::default()
        };
        let mut attic = CleaningGroup::new("Attic");
        attic.is_active = false;
        let this = current_iso_week();
        let next = add_weeks(this.0, this.1, 1);
        let turn = |(y, w): (i32, u32), shift| Turn::new(y, w, shift);
        let mut state = State::default();
        freeze(&mut state, &kitchen, 0, turn(this, 0), &alice);
        freeze(&mut state, &bath, 0, turn(this, 0), &dan);
        freeze(&mut state, &bath, 0, turn(this, 1), &bob);
        freeze(&mut state, &kitchen, 0, turn(next, 0), &alice);
        freeze(&mut state, &bath, 0, turn(next, 0), &carol);
        freeze(&mut state, &bath, 0, turn(next, 1), &bob);
        freeze(&mut state, &attic, 0, turn(next, 0), &dan);
        done(&mut state, &bath, turn(next, 0), &carol);
        state.persons = vec![alice, bob, carol, dan];
        state.cleaning_groups = vec![kitchen, bath, attic];
        (state, this, next)
    }

    #[test]
    fn next_week_is_a_heads_up_with_one_ping_each() {
        let (state, this, next) = two_weeks();
        let plan = render_weekly_plan(&state, this.0, this.1, &plan_groups(&state, this.0, this.1));
        let monday = crate::rhythm::week_monday(next.0, next.1);
        let (_, heads_up) = plan.text.split_once("\n\n👀").unwrap();
        // Carol's done shift shows as done; the paused Attic not at all.
        assert_eq!(
            format!("👀{heads_up}"),
            format!(
                "👀 **Next week** · {}\n\
                 Kitchen: @alice:example.org\n\
                 ✅ Bath · Mon–Wed: @carol:example.org\n\
                 Bath · Thu–Sun: @bob:example.org",
                crate::rhythm::date_range(monday, monday + chrono::Duration::days(6))
            )
        );
        assert!(
            plan.text.starts_with("🧹 **Week ")
                && plan
                    .text
                    .contains("\n✅ done · 🆘 give away · 🔄 swap · 🙋 take over\n")
        );
        // Alice and Bob are on both weeks: one ping each. Carol is done.
        assert_eq!(plan.mxids, ["@alice:example.org", "@bob:example.org"]);
        let content = crate::format::intentional(crate::format::mentionify(&plan.text));
        assert_eq!(
            content.mentions.unwrap().user_ids.len(),
            3,
            "pills; pings are `mxids`"
        );
        // Every slot shown, both weeks.
        let weeks: Vec<_> = plan
            .shown
            .iter()
            .map(|s| (s.turn.week(), s.turn.shift))
            .collect();
        assert_eq!(
            weeks,
            [
                (this, 0),
                (this, 0),
                (this, 1),
                (next, 0),
                (next, 0),
                (next, 1)
            ]
        );
        assert_eq!(
            plan.shown[4].mxid.as_deref(),
            Some("@carol:example.org"),
            "{:?}",
            plan.shown
        );

        // A week without next week's turns has no heads-up; a week with
        // nothing of its own still shows next week's.
        let mut lone = state.clone();
        lone.slot_assignments
            .retain(|a| (a.iso_year, a.iso_week) == this);
        lone.cleaning_groups[1].member_ids.clear();
        let after = add_weeks(next.0, next.1, 1);
        assert!(plan_has_turns(&lone, next.0, next.1));
        let (text, _) = build_weekly_plan(&lone, after.0, after.1, &[]);
        assert!(
            text.contains("No cleaning due this week.\n\n👀 **Next week**"),
            "{text}"
        );
        lone.cleaning_groups
            .iter_mut()
            .for_each(|g| g.is_active = false);
        assert!(!plan_has_turns(&lone, this.0, this.1));
        let (text, _) = build_weekly_plan(&lone, this.0, this.1, &[]);
        assert!(!text.contains("👀"), "{text}");
    }

    #[test]
    fn a_check_on_the_plan_only_counts_for_its_own_week() {
        let (mut state, this, next) = two_weeks();
        // Alice reacts ✅ on this week's plan: this week's Kitchen, not next week's.
        let outcome =
            crate::reactions::plan_done(&mut state, "$check", "@alice:example.org", this).unwrap();
        assert!(matches!(outcome, crate::reactions::PlanDone::Marked));
        let kitchen = state.cleaning_groups[0].clone();
        assert!(state.is_turn_done(&kitchen, Turn::new(this.0, this.1, 0)));
        assert!(!state.is_turn_done(&kitchen, Turn::new(next.0, next.1, 0)));
        assert!(state
            .completions
            .iter()
            .all(|c| (c.iso_year, c.iso_week) == this || c.completed_by_id == state.persons[2].id));
    }

    #[test]
    fn a_plan_edit_leaves_a_pending_change_to_the_notice() {
        let (mut state, this, next) = two_weeks();
        let today = crate::state::today();
        let groups = plan_groups(&state, this.0, this.1);
        let before = render_weekly_plan(&state, this.0, this.1, &groups);
        record_shown(&mut state, &before.shown, today);
        let kitchen = state.cleaning_groups[0].clone();
        let next_kitchen = Turn::new(next.0, next.1, 0);
        let erin = Person::new_matrix("@erin:example.org");
        let (alice, bob) = (state.persons[0].id.clone(), erin.id.clone());
        state.persons.push(erin);
        assert_eq!(
            state
                .told_holders
                .get(&crate::state::slot_key(&kitchen.id, 0, next_kitchen)),
            Some(&Some(alice.clone()))
        );

        // An admin gives next week's Kitchen to Erin: the notice tells her and
        // Alice, so the edit pings nobody and keeps Alice as told.
        state
            .slot_assignments
            .iter_mut()
            .find(|a| a.group_id == kitchen.id && (a.iso_year, a.iso_week) == next)
            .unwrap()
            .person_id = Some(bob.clone());
        let after = render_weekly_plan(&state, this.0, this.1, &groups);
        let mentioned = edit_mentions(&state, Some(&before.text), &after.shown, today);
        let edit = crate::format::message(&after.text)
            .edit(&plan1_event_id(), mentioned)
            .render(None);
        assert!(edit.mentions.unwrap().user_ids.is_empty());
        record_shown(&mut state, &after.shown, today);
        assert_eq!(
            state
                .told_holders
                .get(&crate::state::slot_key(&kitchen.id, 0, next_kitchen)),
            Some(&Some(alice.clone()))
        );
        assert_eq!(
            crate::notices::scan(&state, today).changes.len(),
            1,
            "the notice still comes"
        );

        // Told by a takeover message already (`mark_told`), or she took it
        // herself: the edit doesn't ping her again.
        state.mark_told(&kitchen.id, 0, next_kitchen, Some(&bob));
        let mentioned = edit_mentions(&state, Some(&before.text), &after.shown, today);
        let edit = crate::format::message(&after.text)
            .edit(&plan1_event_id(), mentioned)
            .render(None);
        assert!(edit.mentions.unwrap().user_ids.is_empty());
        // A first post (no earlier text) mentions everyone.
        assert_eq!(
            edit_mentions(&state, None, &after.shown, today),
            Notify::Everyone
        );
    }

    /// Kitchen (whole weeks: Alice) and Bath (Mon–Wed, Thu–Sat: Bob), week
    /// 10 of 2024 (Monday 4 March).
    fn kitchen_and_short_bath() -> (State, Vec<(crate::domain::GroupId, u8)>) {
        let alice = Person::new_matrix("@alice:example.org");
        let bob = Person::new_matrix("@bob:example.org");
        let kitchen = CleaningGroup::new("Kitchen");
        let mut bath = CleaningGroup::new("Bath");
        bath.rhythm = crate::rhythm::Rhythm {
            every_weeks: Some(1),
            shift_starts: vec![0, 3],
            shift_ends: vec![2, 5],
            ..Default::default()
        };
        let mut state = State::default();
        freeze(&mut state, &kitchen, 0, Turn::new(2024, 10, 0), &alice);
        freeze(&mut state, &bath, 0, Turn::new(2024, 10, 0), &bob);
        freeze(&mut state, &bath, 0, Turn::new(2024, 10, 1), &bob);
        let turns = vec![(kitchen.id.clone(), 0), (bath.id.clone(), 1)];
        state.persons = vec![alice, bob];
        state.cleaning_groups = vec![kitchen, bath];
        (state, turns)
    }

    #[test]
    fn the_last_reminder_says_when_each_turn_ends() {
        let (state, turns) = kitchen_and_short_bath();
        let day = |d| chrono::NaiveDate::from_ymd_opt(2024, 3, d).unwrap();
        let text = |turns: &[(crate::domain::GroupId, u8)], sent_on| {
            reminder_text(
                &state,
                ReminderNote::EndsToday,
                (2024, 10),
                turns,
                None,
                sent_on,
            )
            .unwrap()
            .0
        };
        // Saturday: Bath's shift ends today, Kitchen's week tomorrow.
        assert_eq!(
            text(&turns, Some(day(9))),
            "⏰ Still open, ends today: @bob:example.org (Bath · Thu–Sat)\n\
             ⏰ Still open until tomorrow: @alice:example.org (Kitchen)\n\
             ✅ here or on the plan when done · 🆘 give away"
        );
        // Kitchen alone: on Sunday "ends today", earlier the weekday.
        let kitchen = &turns[..1];
        assert!(text(kitchen, Some(day(10))).starts_with("⏰ Still open, ends today: @alice"));
        assert!(text(kitchen, Some(day(8))).starts_with("⏰ Still open until Sunday: @alice"));
        // Reminders from before the day was kept read as they did.
        assert!(text(kitchen, None).starts_with("⏰ Still open, ends today: @alice"));
        for t in [text(&turns, Some(day(9))), text(kitchen, Some(day(8)))] {
            assert!(!t.contains('—') && !t.contains(" – "), "{t}");
        }
    }

    #[test]
    fn a_whole_week_is_reminded_on_saturday_or_the_day_after() {
        let (mut state, _) = kitchen_and_short_bath();
        let day = |d| chrono::NaiveDate::from_ymd_opt(2024, 3, d).unwrap();
        let names = |due: Vec<(CleaningGroup, Turn)>| -> Vec<(String, u8)> {
            due.into_iter().map(|(g, t)| (g.name, t.shift)).collect()
        };
        let last = ReminderKind::Final;
        assert!(turns_to_remind(&state, day(8), &last, 5).is_empty());
        // Saturday: the week, and Bath's shift on its last day.
        assert_eq!(
            names(turns_to_remind(&state, day(9), &last, 5)),
            [("Kitchen".to_owned(), 0), ("Bath".to_owned(), 1)]
        );
        // Missed on Saturday (the bot was down): Sunday catches the week up.
        assert_eq!(
            names(turns_to_remind(&state, day(10), &last, 5)),
            [("Kitchen".to_owned(), 0)]
        );
        // Sent: never again.
        let kitchen = state.cleaning_groups[0].id.clone();
        state.mark_reminder_sent(&kitchen, 2024, 10, 0, last.clone());
        assert!(turns_to_remind(&state, day(10), &last, 5).is_empty());
    }

    // ── What the scheduler sends, pinned ─────────────────────────────────────

    fn json(message: &Message) -> serde_json::Value {
        message.to_json(None)
    }

    fn plan_names() -> HashMap<String, String> {
        HashMap::from([
            ("@dave:example.org".to_owned(), "Dave D.".to_owned()),
            ("@erin:example.org".to_owned(), "Erin".to_owned()),
        ])
    }

    const PLAN: &str =
        "🧹 **Week 10**\n✅ @dave:example.org · Kitchen\n⬜ @erin:example.org · Bath";

    const PLAN_HTML: &str = "🧹 <strong>Week 10</strong><br>✅ <a href=\"https://matrix.to/#/@dave:example.org\">Dave D.</a> · Kitchen<br>⬜ <a href=\"https://matrix.to/#/@erin:example.org\">Erin</a> · Bath";

    #[test]
    fn a_plan_or_reminder_notifies_exactly_who_it_is_meant_for() {
        let names = plan_names();
        let notify = ["@erin:example.org".to_owned()];
        let post = crate::format::addressed(PLAN, &names, &notify);
        assert_eq!(
            json(&post),
            serde_json::json!({
                "msgtype": "m.text",
                "body": "🧹 Week 10\n✅ Dave D. · Kitchen\n⬜ Erin · Bath",
                "format": "org.matrix.custom.html",
                "formatted_body": PLAN_HTML,
                "m.mentions": { "user_ids": ["@erin:example.org"] },
            })
        );
        // Nobody to tell (a notice about someone who moved out): empty, not missing.
        let nobody = crate::format::addressed("🔄 Kitchen: Alice ➡️ Bob", &names, &[]);
        assert_eq!(
            json(&nobody),
            serde_json::json!({
                "msgtype": "m.text",
                "body": "🔄 Kitchen: Alice ➡️ Bob",
                "m.mentions": {},
            })
        );
    }

    #[test]
    fn plan_and_reminder_edits_notify_as_before() {
        let names = plan_names();
        let all = [
            "@dave:example.org".to_owned(),
            "@erin:example.org".to_owned(),
        ];
        let new_content = serde_json::json!({
            "msgtype": "m.text",
            "body": "🧹 Week 10\n✅ Dave D. · Kitchen\n⬜ Erin · Bath",
            "format": "org.matrix.custom.html",
            "formatted_body": PLAN_HTML,
            "m.mentions": { "user_ids": ["@dave:example.org", "@erin:example.org"] },
        });
        // A plan edit: only who is new on it (Erin); Dave was there before.
        let edit = crate::format::addressed(PLAN, &names, &all).edit(
            &plan1_event_id(),
            Notify::only_new(previous_mentions("⬜ @dave:example.org")),
        );
        assert_eq!(
            json(&edit),
            serde_json::json!({
                "msgtype": "m.text",
                "body": "* 🧹 Week 10\n✅ Dave D. · Kitchen\n⬜ Erin · Bath",
                "format": "org.matrix.custom.html",
                "formatted_body": format!("* {PLAN_HTML}"),
                "m.mentions": { "user_ids": ["@erin:example.org"] },
                "m.new_content": new_content,
                "m.relates_to": { "rel_type": "m.replace", "event_id": "$plan1:example.org" },
            })
        );
        // The first edit of a plan the bot has no text of: everyone again.
        let edit =
            crate::format::addressed(PLAN, &names, &all).edit(&plan1_event_id(), Notify::Everyone);
        assert_eq!(
            json(&edit)["m.mentions"],
            serde_json::json!({ "user_ids": ["@dave:example.org", "@erin:example.org"] })
        );
        assert_eq!(json(&edit)["m.new_content"], new_content);
        // A reminder brought up to date: nobody, in the new content too, pills kept.
        let edit =
            crate::format::addressed(PLAN, &names, &[]).edit(&plan1_event_id(), Notify::Nobody);
        let edit = json(&edit);
        assert_eq!(edit["m.mentions"], serde_json::json!({}));
        assert_eq!(edit["m.new_content"]["m.mentions"], serde_json::json!({}));
        assert_eq!(edit["m.new_content"]["formatted_body"], PLAN_HTML);
    }

    #[test]
    fn scheduled_sends_keep_their_transaction_ids() {
        let mut kitchen = CleaningGroup::new("Kitchen");
        kitchen.id = "kitchen".into();
        let mut bath = CleaningGroup::new("Bath");
        bath.id = "bath".into();
        let room = matrix_sdk::ruma::room_id!("!cleaning:example.org");
        assert_eq!(
            SendKey::stored(plan_txn(2026, 9)).txn_in(room).as_str(),
            "weekly-2026-9"
        );
        let turns = vec![
            (kitchen.clone(), Turn::new(2026, 9, 0)),
            (bath.clone(), Turn::new(2026, 9, 1)),
        ];
        assert_eq!(
            SendKey::stored(reminder_txn(&ReminderKind::Initial, &turns))
                .txn_in(room)
                .as_str(),
            "reminder-Initial-878667b1-cb77-5789-bd01-f0ccee047f9c"
        );
        assert_eq!(
            SendKey::stored(reminder_txn(&ReminderKind::Final, &turns[..1]))
                .txn_in(room)
                .as_str(),
            "reminder-Final-b3e87ce3-f617-5927-99fe-5e7a3077259f"
        );
    }
}
