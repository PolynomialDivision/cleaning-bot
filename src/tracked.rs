//! The bot's messages it keeps up to date by editing them, as live messages
//! (`mxbot_common::live`): the weekly plan and the reminders.
//!
//! Where each one is and what it shows stays in `state.json` as before: the plan by week
//! (`weekly_plan_canonical`, its text in `weekly_plan_rendered`), the reminders by event
//! (`reminder_messages`, their text in `rendered`). [`Tracked`] reads that for [`Live`]; the
//! text a message shows is written back once it shows it (`Source::showing`), and whom a plan
//! edit notifies is worked out from it as before (`scheduler::edit_mentions`).
//!
//! `Live` sends the posts of the plan (with its buttons; pinned once it is out, `posted`) and
//! every edit, through its own outbox (`live-outbox.json` next to `state.json`): an edit due
//! while the homeserver is away goes out once it is back, also after a restart, and an edit
//! never overtakes the one before it. A reminder is posted by the bot itself, as before.
//!
//! At the start `Live` is told what each message shows ([`open`]): no edit goes out after a
//! restart that would not have gone out before.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex as StdMutex, OnceLock},
};

use mxbot_common::{
    format::Message,
    live::{Live, Purpose, Shown, Source, View},
    matrix_sdk::{
        ruma::{EventId, OwnedEventId, OwnedRoomId, RoomId},
        Client, Room,
    },
    outbox::{json::JsonStore, Outbox},
};
use tracing::warn;

use crate::{
    reactions,
    scheduler::{self, PlanMessage},
    state::State,
    BotContext,
};

/// The bot's live messages.
pub type Messages = Live<Tracked>;

/// Where [`BotContext`] keeps them (set once at the start, [`open`]).
pub type Slot = Arc<OnceLock<Messages>>;

/// The live message of the plan of `year`/`week`.
pub fn plan(year: i32, week: u32) -> String {
    format!("plan:{}", week_key(year, week))
}

/// The live message of the reminder `event`.
pub fn reminder(event: &str) -> String {
    format!("reminder:{event}")
}

fn week_key(year: i32, week: u32) -> String {
    format!("{year}-W{week:02}")
}

/// `"2026-W49"` → (2026, 49).
fn parse_week(key: &str) -> Option<(i32, u32)> {
    let (year, week) = key.split_once("-W")?;
    Some((year.parse().ok()?, week.parse().ok()?))
}

/// What a message was rendered as last, until it shows it.
#[derive(Clone)]
enum Draft {
    Plan(PlanMessage),
    Text(String),
}

/// The bot's side of its live messages: where they are and what they show, from `state.json`.
#[derive(Clone)]
pub struct Tracked {
    ctx: BotContext,
    client: Client,
    drafts: Arc<StdMutex<HashMap<(String, OwnedRoomId), Draft>>>,
}

impl Tracked {
    fn draft(&self, id: &str, room: &RoomId, draft: Draft) {
        self.drafts
            .lock()
            .expect("drafts")
            .insert((id.to_owned(), room.to_owned()), draft);
    }

    fn taken(&self, id: &str, room: &RoomId) -> Option<Draft> {
        self.drafts
            .lock()
            .expect("drafts")
            .remove(&(id.to_owned(), room.to_owned()))
    }

    async fn render_plan(&self, id: &str, room: &Room, week: (i32, u32)) -> View {
        let (plan, notify) = {
            let state = self.ctx.state.lock().await;
            let plan = scheduler::render_weekly_plan(
                &state,
                week.0,
                week.1,
                &scheduler::plan_groups(&state, week.0, week.1),
            );
            let previous = state.weekly_plan_rendered.get(&week_key(week.0, week.1));
            let notify = scheduler::edit_mentions(
                &state,
                previous.map(String::as_str),
                &plan.shown,
                crate::state::today(),
            );
            (plan, notify)
        };
        let message = scheduler::mention_message(&self.ctx, &plan.text, &plan.mxids, room).await;
        self.draft(id, room.room_id(), Draft::Plan(plan));
        View::new(message)
            .buttons(&scheduler::PLAN_BUTTONS)
            .notify(notify)
    }

    async fn render_reminder(&self, id: &str, room: &Room, event: &str) -> Option<View> {
        let text = {
            let state = self.ctx.state.lock().await;
            reminder_now(&self.ctx, &state, event)?
        };
        let message = scheduler::mention_message(&self.ctx, &text, &[], room).await;
        self.draft(id, room.room_id(), Draft::Text(text));
        Some(View::new(message).buttons(&scheduler::REMINDER_BUTTONS))
    }

    /// `event` (the plan of `week`) shows `plan`: kept as the week's plan, unless it is
    /// already.
    async fn plan_shows(&self, week: (i32, u32), event: &EventId, plan: &PlanMessage) {
        let known = {
            let state = self.ctx.state.lock().await;
            let key = week_key(week.0, week.1);
            state.weekly_plan_canonical.get(&key).map(String::as_str) == Some(event.as_str())
                && state.weekly_plan_rendered.get(&key) == Some(&plan.text)
        };
        if known {
            return;
        }
        let event = event.to_owned();
        if let Err(e) =
            scheduler::register_weekly_plan_message(&self.ctx, week.0, week.1, plan, &event).await
        {
            warn!(
                "Failed to keep the plan of {}: {e}",
                week_key(week.0, week.1)
            );
        }
    }
}

/// What the reminder `event` is to show now; `None` when it is not one any more.
fn reminder_now(ctx: &BotContext, state: &State, event: &str) -> Option<String> {
    let r = state.reminder_messages.get(event)?;
    let week = (r.iso_year, r.iso_week);
    let link = scheduler::plan_permalink(ctx, state, week);
    scheduler::reminder_text(state, r.note, week, &r.turns, link.as_deref(), r.sent_on)
        .map(|(text, _)| text)
}

/// The live messages in `state` (the cleaning room `house`, in `this_week`), and whether taps
/// on them still count (read back after a restart or a gap): the plans and reminders of this
/// week, and of last week while one of its turns is still open.
pub(crate) fn shown_in(state: &State, house: &RoomId, this_week: (i32, u32)) -> Vec<Shown> {
    let mut shown = Vec::new();
    let taps = |shown: Shown, week: (i32, u32)| match reactions::taps_count(state, week, this_week)
    {
        true => shown.taps(),
        false => shown,
    };
    for (key, event) in &state.weekly_plan_canonical {
        if let (Ok(event), Some(week)) = (OwnedEventId::try_from(event.as_str()), parse_week(key)) {
            shown.push(taps(Shown::new(format!("plan:{key}"), house, &event), week));
        }
    }
    for (event, r) in &state.reminder_messages {
        if let Ok(event) = OwnedEventId::try_from(event.as_str()) {
            let week = (r.iso_year, r.iso_week);
            shown.push(taps(
                Shown::new(reminder(event.as_str()), house, &event),
                week,
            ));
        }
    }
    shown
}

impl Source for Tracked {
    async fn shown(&self) -> Vec<Shown> {
        let state = self.ctx.state.lock().await;
        shown_in(&state, &self.ctx.room_id, crate::state::current_iso_week())
    }

    async fn render(&self, id: &str, room_id: &RoomId, _purpose: Purpose) -> Option<View> {
        let room = self.ctx_room(room_id)?;
        match id.split_once(':')? {
            ("plan", key) => Some(self.render_plan(id, &room, parse_week(key)?).await),
            ("reminder", event) => self.render_reminder(id, &room, event).await,
            _ => None,
        }
    }

    async fn posted(&self, id: &str, room_id: &RoomId, event: &EventId) {
        if let Some(("plan", key)) = id.split_once(':') {
            let (Some(week), Some(Draft::Plan(plan))) = (parse_week(key), self.taken(id, room_id))
            else {
                return;
            };
            self.plan_shows(week, event, &plan).await;
            if let Some(room) = self.ctx_room(room_id) {
                scheduler::pin_weekly_plan(&self.ctx, &room, Some(&event.to_owned())).await;
            }
        }
    }

    async fn showing(&self, id: &str, room_id: &RoomId, event: &EventId, _complete: bool) {
        let Some(draft) = self.taken(id, room_id) else {
            return;
        };
        match (id.split_once(':'), draft) {
            (Some(("plan", key)), Draft::Plan(plan)) => {
                if let Some(week) = parse_week(key) {
                    self.plan_shows(week, event, &plan).await;
                }
            }
            (Some(("reminder", _)), Draft::Text(text)) => {
                let mut state = self.ctx.state.lock().await;
                match state.reminder_messages.get_mut(event.as_str()) {
                    Some(r) if r.rendered != text => r.rendered = text,
                    _ => return,
                }
                if let Err(e) = state.save(&self.ctx.state_path).await {
                    warn!("Failed to save an updated reminder: {e}");
                }
            }
            _ => {}
        }
    }
}

impl Tracked {
    fn ctx_room(&self, room: &RoomId) -> Option<Room> {
        self.client.get_room(room)
    }
}

/// The outbox of the live messages: `live-outbox.json` under `store`.
pub fn outbox(store: &std::path::Path) -> anyhow::Result<Outbox<JsonStore>> {
    Ok(Outbox::new(
        "live messages",
        JsonStore::open(store.join("live-outbox.json"))?,
    ))
}

/// Open the bot's live messages on `outbox` (rows a stop interrupted go again), keep them in
/// `ctx`, and tell them what each message shows as `state.json` says. The rounds for what had
/// to wait are the caller's to run (`Live::run`).
pub async fn open(
    ctx: &BotContext,
    client: &Client,
    outbox: Outbox<JsonStore>,
) -> anyhow::Result<Messages> {
    outbox.reconcile().await?;
    let tracked = Tracked {
        ctx: ctx.clone(),
        client: client.clone(),
        drafts: Arc::default(),
    };
    let live = Live::new(client.clone(), tracked, outbox);
    if ctx.live.set(live.clone()).is_err() {
        anyhow::bail!("the live messages are open already");
    }
    know_shown(ctx, &live, client).await;
    Ok(live)
}

/// Tell `live` what each message shows: the text `state.json` keeps for it, as it was sent.
async fn know_shown(ctx: &BotContext, live: &Messages, client: &Client) {
    let Some(house) = client.get_room(&ctx.room_id) else {
        return;
    };
    let (plans, reminders) = {
        let state = ctx.state.lock().await;
        let plans: Vec<(OwnedEventId, String)> = state
            .weekly_plan_canonical
            .iter()
            .filter_map(|(key, event)| {
                let text = state.weekly_plan_rendered.get(key)?;
                Some((OwnedEventId::try_from(event.as_str()).ok()?, text.clone()))
            })
            .collect();
        let reminders: Vec<(OwnedEventId, String)> = state
            .reminder_messages
            .iter()
            .filter(|(_, r)| !r.rendered.is_empty())
            .filter_map(|(event, r)| {
                Some((
                    OwnedEventId::try_from(event.as_str()).ok()?,
                    r.rendered.clone(),
                ))
            })
            .collect();
        (plans, reminders)
    };
    for (event, text) in plans.into_iter().chain(reminders) {
        let message = scheduler::mention_message(ctx, &text, &[], &house).await;
        live.know_shown(house.room_id(), &event, &message);
    }
}

/// The live messages, if open (they are, but in tests that need no Matrix).
fn messages(ctx: &BotContext) -> Option<&Messages> {
    let live = ctx.live.get();
    if live.is_none() {
        warn!("The live messages are not open: nothing is posted or edited");
    }
    live
}

/// The bot's messages in `room` whose taps it still acts on: the live ones (`Live::tracked`)
/// and the others (`reactions::awaited`). For the inbound pipeline's read-back.
pub async fn taps_awaited(ctx: &BotContext, room: &RoomId) -> Vec<OwnedEventId> {
    let mut ids = match ctx.live.get() {
        Some(live) => live.tracked(room).await,
        None => Vec::new(),
    };
    let state = ctx.state.lock().await;
    ids.extend(reactions::awaited(
        &state,
        &ctx.room_id,
        room,
        crate::state::today(),
        crate::state::current_iso_week(),
    ));
    ids.sort();
    ids.dedup();
    ids
}

/// Edit the live message `id` in `room` to what it shows now (`Live::update`).
pub async fn update(ctx: &BotContext, id: &str, room: &RoomId) {
    if let Some(live) = messages(ctx) {
        if let Err(e) = live.update(id, room).await {
            warn!("Failed to edit a message in {room}: {e:#}");
        }
    }
}

/// Post or edit `id` in `room` as `how` says (`Live::show_as`): whether it is out.
pub async fn show(
    ctx: &BotContext,
    id: &str,
    room: &RoomId,
    how: mxbot_common::live::Show,
) -> anyhow::Result<bool> {
    match messages(ctx) {
        Some(live) => live.show_as(id, room, how).await,
        None => Ok(false),
    }
}

/// Tell the live messages what `event` in `room` shows and which buttons it has, after the
/// bot posted it itself.
pub fn posted_by_the_bot(
    ctx: &BotContext,
    room: &RoomId,
    event: &EventId,
    message: &Message,
    buttons: mxbot_common::reaction::Buttons,
) {
    if let Some(live) = ctx.live.get() {
        live.know_shown(room, event, message);
        live.know_buttons(room, event, buttons);
    }
}
