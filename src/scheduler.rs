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

mod plan;

#[cfg(test)]
pub(crate) use plan::build_weekly_plan;
pub(crate) use plan::{
    announce_weekly_plan, edit_mentions, pin_weekly_plan, plan_groups, refresh_pinned_plan,
    register_weekly_plan_message, render_weekly_plan, tidy_pins_on_startup, PlanMessage,
    PLAN_BUTTONS,
};
use plan::{edit_plan, plan_has_turns, plan_txn};

pub(crate) async fn mention_message(
    ctx: &BotContext,
    text: &str,
    mention_mxids: &[String],
    room: &Room,
) -> Message {
    let names = crate::names::labels(ctx, room, &crate::format::extract_mxids(text)).await;
    crate::format::addressed(text, &names, mention_mxids)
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

#[cfg(test)]
mod tests;
