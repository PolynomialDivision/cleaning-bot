//! The bot's messages it keeps up to date by editing them, as live messages
//! (`mxbot_common::live`): the weekly plan, the reminders, the group selectors, the turn menus,
//! the help boards (posted with their buttons, never edited), the swap requests, the questions
//! about them and the notes of early swaps (`trades`), and the answers to photos of a sheet
//! (`paper`).
//!
//! Where each one is and what it shows stays in `state.json` as before: the plan by week
//! (`weekly_plan_canonical`, its text in `weekly_plan_rendered`), the reminders by event
//! (`reminder_messages`, their text in `rendered`), selectors and menus by event
//! (`group_selectors`, `turn_menus`, with `rendered`), boards in `help_boards`, requests,
//! questions and early swaps by event (`help_requests`, `confirm_cards`, `early_swaps`, with
//! `rendered`), photo answers by event (`paper_scans`, which shows its `result` once there is
//! one). [`Tracked`] reads that for [`Live`]; the text a message shows is written back once it
//! shows it (`Source::showing`), and whom an edit notifies is worked out from it as before (a
//! plan: `scheduler::edit_mentions`; a request: who it did not mention when it was posted).
//!
//! `Live` sends the posts of the plan (with its buttons; pinned once it is out, `posted`) and
//! every edit, through its own outbox (`live-outbox.json` next to `state.json`): an edit due
//! while the homeserver is away goes out once it is back, also after a restart, and an edit
//! never overtakes the one before it. A reminder and a group selector are posted by `Live` too,
//! under a name that says what they are ([`NewReminder`], [`NewSelector`], in the outbox row
//! only; a first welcome by the `pending_welcomes` entry it had before); once out they are kept
//! under their event as before and edited as `reminder:<event>`, `selector:<event>`. A menu, a
//! request, a question, an early swap's note and a photo's answer are posted by the bot itself,
//! as before (what they show is made when they are asked for and is not in `state.json` before
//! they are out); their buttons go with `reaction::seed` and `live` is told what they show. An old menu that
//! a newer one replaced says so in one last edit (kept in memory until it is out).
//!
//! At the start `Live` is told what each message shows ([`open`]): no edit goes out after a
//! restart that would not have gone out before.

use std::{
    collections::{HashMap, HashSet},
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
    state::{CardStatus, HelpStatus, ReminderNote, State},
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

/// The live message of the group selector `event`.
pub fn selector(event: &str) -> String {
    format!("selector:{event}")
}

/// The live message of the turn menu `event`.
pub fn menu(event: &str) -> String {
    format!("menu:{event}")
}

/// A reminder to post: what it is about, and the transaction it goes with (so that the same
/// reminder asked for again is the same post). Its name says all of it, so that it can wait in
/// the outbox across a restart without anything in `state.json`.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct NewReminder {
    pub txn: String,
    pub week: (i32, u32),
    pub note: ReminderNote,
    pub turns: Vec<(crate::domain::GroupId, u8)>,
    pub sent_on: chrono::NaiveDate,
}

/// The live message of the reminder `new`, until it is out (then `reminder:<event>`).
pub fn new_reminder(new: &NewReminder) -> String {
    format!(
        "reminder-new:{}",
        serde_json::to_string(new).expect("a reminder serializes")
    )
}

/// A group selector to post that is not a first welcome: whose, whether with the welcome's
/// intro, and the transaction it goes with. Made from the state when it goes out.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct NewSelector {
    pub user: String,
    pub welcome: bool,
    pub txn: String,
}

/// The live message of the selector `new`, until it is out (then `selector:<event>`).
pub fn new_selector(new: &NewSelector) -> String {
    format!(
        "selector-new:{}",
        serde_json::to_string(new).expect("a selector serializes")
    )
}

/// The live message of the first welcome waiting in `pending_welcomes` under `pending_key`
/// (`<room>|<user>`), until it is out (then `selector:<event>`).
pub fn welcome(pending_key: &str) -> String {
    format!("welcome:{pending_key}")
}

/// The live message of the swap request `event`.
pub fn request(event: &str) -> String {
    format!("request:{event}")
}

/// The live message of the question `event` ("take it over?", about a request).
pub fn question(event: &str) -> String {
    format!("question:{event}")
}

/// The live message of the note of the early swap `event`.
pub fn early(event: &str) -> String {
    format!("early:{event}")
}

/// The live message of the answer `event` to a photo of a sheet.
pub fn paper(event: &str) -> String {
    format!("paper:{event}")
}

/// The live message of a help board (posted anew each time, never edited).
pub const BOARD: &str = "board";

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
    Selector(crate::state::GroupSelector),
}

/// The bot's side of its live messages: where they are and what they show, from `state.json`.
#[derive(Clone)]
pub struct Tracked {
    ctx: BotContext,
    client: Client,
    drafts: Arc<StdMutex<HashMap<(String, OwnedRoomId), Draft>>>,
    /// Menus a newer one replaced, until their last edit is out: id → room, event, buttons.
    retired: Arc<StdMutex<HashMap<String, Retired>>>,
    /// Reminders that are out, until their sender asks for the event: id → event.
    posts: Arc<StdMutex<HashMap<String, OwnedEventId>>>,
}

/// A menu a newer one replaced: where it is and the buttons it has.
type Retired = (OwnedRoomId, OwnedEventId, Vec<String>);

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

    /// What the live message `id` in `room_id` shows now (`Source::render`; a private chat is
    /// checked before, `Source::render_or_wait`).
    async fn view(&self, id: &str, room_id: &RoomId, purpose: Purpose) -> Option<View> {
        let room = self.ctx_room(room_id)?;
        if id == BOARD {
            let buttons = crate::help_board::BUTTONS.map(|(emoji, _)| emoji);
            return Some(
                View::new(crate::format::message(&crate::help_board::board_text()))
                    .buttons(&buttons),
            );
        }
        match id.split_once(':')? {
            ("plan", key) => Some(self.render_plan(id, &room, parse_week(key)?).await),
            ("reminder", event) => self.render_reminder(id, &room, event).await,
            ("selector", event) => self.render_selector(id, &room, event).await,
            ("menu", event) => self.render_menu(id, &room, event).await,
            ("welcome" | "selector-new", _) if purpose == Purpose::Post => {
                self.render_new_selector(id, &room).await
            }
            ("reminder-new", new) if purpose == Purpose::Post => {
                self.render_new_reminder(id, &room, &serde_json::from_str(new).ok()?)
                    .await
            }
            // posted by the bot itself (`trades`, `paper`), only edited here
            _ if purpose == Purpose::Post => None,
            ("request" | "question" | "early", event) => {
                let swap = {
                    let state = self.ctx.state.lock().await;
                    let today = crate::state::today();
                    match id.split_once(':')?.0 {
                        "request" => crate::trades::request_swap(&state, event)?,
                        "question" => crate::trades::question_swap(&state, event, today)?,
                        _ => crate::trades::early_swap(&state, event)?,
                    }
                };
                Some(self.render_swap(id, &room, swap).await)
            }
            ("paper", event) => {
                let state = self.ctx.state.lock().await;
                crate::paper::result_view(state.paper_scans.get(event)?)
            }
            _ => None,
        }
    }

    /// The person of a selector `id` in a private chat (not the cleaning room), for the check
    /// before it is posted or edited there.
    async fn private_selector_of(
        &self,
        id: &str,
        room_id: &RoomId,
        purpose: Purpose,
    ) -> Option<String> {
        if room_id == self.ctx.room_id {
            return None;
        }
        let state = self.ctx.state.lock().await;
        match id.split_once(':')? {
            ("selector", event) => Some(state.group_selectors.get(event)?.user_id.clone()),
            ("welcome" | "selector-new", _) if purpose == Purpose::Post => {
                Some(self.selector_now(&state, id, room_id)?.user_id)
            }
            _ => None,
        }
    }

    async fn render_selector(&self, id: &str, room: &Room, event: &str) -> Option<View> {
        // in a private chat only while it is one: `render_or_wait`
        let (text, buttons) = {
            let state = self.ctx.state.lock().await;
            let selector = state.group_selectors.get(event)?;
            let text = crate::onboarding::selector_text(&state, selector);
            (text, selector.group_ids.len())
        };
        let numbers = &crate::onboarding::NUMBERS[..buttons.min(crate::onboarding::NUMBERS.len())];
        let view = View::new(crate::format::message(&text)).buttons(numbers);
        self.draft(id, room.room_id(), Draft::Text(text));
        Some(view)
    }

    async fn render_menu(&self, id: &str, room: &Room, event: &str) -> Option<View> {
        let retired = self.retired.lock().expect("retired").get(id).cloned();
        if let Some((_, _, buttons)) = retired {
            return Some(
                View::new(crate::format::message(crate::turn_menu::REPLACED)).buttons(&buttons),
            );
        }
        let (text, buttons) = {
            let state = self.ctx.state.lock().await;
            let menu = state.turn_menus.get(event)?;
            let in_cleaning_room = menu.room_id == self.ctx.room_id.as_str();
            let text =
                crate::turn_menu::menu_text(&state, menu, in_cleaning_room, crate::state::today());
            (text, crate::turn_menu::buttons(menu))
        };
        let names =
            crate::names::labels(&self.ctx, room, &crate::format::extract_mxids(&text)).await;
        let view = View::new(crate::format::named(&text, &names)).buttons(&buttons);
        self.draft(id, room.room_id(), Draft::Text(text));
        Some(view)
    }

    /// The selector `id` (a first welcome or a new one) as it is now, if it is to go out.
    fn selector_now(
        &self,
        state: &State,
        id: &str,
        room: &RoomId,
    ) -> Option<crate::state::GroupSelector> {
        match id.split_once(':')? {
            ("welcome", pending_key) => state.pending_welcomes.get(pending_key).cloned(),
            ("selector-new", new) => {
                let new: NewSelector = serde_json::from_str(new).ok()?;
                let mut selector = crate::onboarding::new_selector(state, &new.user, new.welcome);
                selector.room_id = room.to_string();
                selector.rendered = crate::onboarding::selector_text(state, &selector);
                Some(selector)
            }
            _ => None,
        }
    }

    /// A selector as it is posted: it pings who it mentions, a number per group. In a private
    /// chat only while it is one (`private`), as before every post there.
    async fn render_new_selector(&self, id: &str, room: &Room) -> Option<View> {
        let selector = {
            let state = self.ctx.state.lock().await;
            self.selector_now(&state, id, room.room_id())?
        };
        // in a private chat only while it is one: `render_or_wait`
        let numbers = &crate::onboarding::NUMBERS[..selector
            .group_ids
            .len()
            .min(crate::onboarding::NUMBERS.len())];
        let view =
            View::new(crate::onboarding::selector_message(&selector.rendered)).buttons(numbers);
        self.draft(id, room.room_id(), Draft::Selector(selector));
        Some(view)
    }

    /// The selector `id` is out as `event`: kept under its event (it replaces the person's
    /// previous one in that room), the person greeted, a waiting welcome done.
    async fn selector_posted(&self, id: &str, room: &RoomId, event: &EventId) {
        let drafted = match self.taken(id, room) {
            Some(Draft::Selector(selector)) => Some(selector),
            _ => None,
        };
        let mut state = self.ctx.state.lock().await;
        let Some(selector) = drafted.or_else(|| self.selector_now(&state, id, room)) else {
            return;
        };
        if let Some(("welcome", pending_key)) = id.split_once(':') {
            state.pending_welcomes.remove(pending_key);
        }
        let user = selector.user_id.clone();
        state.greeted_users.insert(user.clone());
        if !state.group_selectors.contains_key(event.as_str()) {
            state.group_selectors.retain(|_, s| {
                s.user_id != user || !crate::onboarding::in_room(s, room, &self.ctx)
            });
            state.group_selectors.insert(event.to_string(), selector);
        }
        if let Err(e) = state.save(&self.ctx.state_path).await {
            warn!("Failed to save a group selector: {e}");
        }
    }

    /// The reminder `new` as it is posted: notifying who it names, with ✅ and 🆘. Not on
    /// another day than the one it was asked for (a reminder that waited for the homeserver
    /// past its day is not sent, as before).
    async fn render_new_reminder(&self, id: &str, room: &Room, new: &NewReminder) -> Option<View> {
        if new.sent_on != crate::state::today() {
            return None;
        }
        let (text, mxids) = {
            let state = self.ctx.state.lock().await;
            let link = scheduler::plan_permalink(&self.ctx, &state, new.week);
            scheduler::reminder_text(
                &state,
                new.note,
                new.week,
                &new.turns,
                link.as_deref(),
                Some(new.sent_on),
            )?
        };
        let message = scheduler::mention_message(&self.ctx, &text, &mxids, room).await;
        self.draft(id, room.room_id(), Draft::Text(text));
        Some(View::new(message).buttons(&scheduler::REMINDER_BUTTONS))
    }

    /// The reminder `new` is out as `event`: kept under its event with what it shows (once,
    /// also when told again), and the event noted for whoever asked for it.
    async fn reminder_posted(&self, id: &str, room: &Room, new: NewReminder, event: &EventId) {
        let text = match self.taken(id, room.room_id()) {
            Some(Draft::Text(text)) => Some(text),
            _ => {
                let state = self.ctx.state.lock().await;
                let link = scheduler::plan_permalink(&self.ctx, &state, new.week);
                scheduler::reminder_text(
                    &state,
                    new.note,
                    new.week,
                    &new.turns,
                    link.as_deref(),
                    Some(new.sent_on),
                )
                .map(|(text, _)| text)
            }
        };
        {
            let mut state = self.ctx.state.lock().await;
            let now = crate::state::current_iso_week();
            let last_week = crate::state::add_weeks(now.0, now.1, -1);
            state
                .reminder_messages
                .retain(|_, r| (r.iso_year, r.iso_week) >= last_week);
            state
                .reminder_messages
                .entry(event.to_string())
                .or_insert_with(|| crate::state::ReminderMessage {
                    iso_year: new.week.0,
                    iso_week: new.week.1,
                    note: new.note,
                    turns: new.turns,
                    rendered: text.unwrap_or_default(),
                    sent_on: Some(new.sent_on),
                });
            if let Err(e) = state.save(&self.ctx.state_path).await {
                warn!("Failed to save a reminder: {e}");
            }
        }
        self.posts
            .lock()
            .expect("posts")
            .insert(id.to_owned(), event.to_owned());
    }

    /// A swap message showing `text` (`trades`): its pills labelled, notifying `notify` when
    /// posted; an edit notifies who of them was not in `before`.
    async fn render_swap(&self, id: &str, room: &Room, swap: crate::trades::Swap) -> View {
        let names =
            crate::names::labels(&self.ctx, room, &crate::format::extract_mxids(&swap.text)).await;
        let view = crate::trades::view(&swap, &names);
        self.draft(id, room.room_id(), Draft::Text(swap.text));
        view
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
///
/// Besides: every group selector (a tap on any of them counts), the turn menus that are still
/// live (`turn_menu::live`, `today`), the help boards, the requests, questions and early swaps
/// a tap still changes, and the photo answers that wait for ✅ or ❌.
pub(crate) fn shown_in(
    state: &State,
    house: &RoomId,
    this_week: (i32, u32),
    today: chrono::NaiveDate,
) -> Vec<Shown> {
    let mut shown = Vec::new();
    let taps = |shown: Shown, week: (i32, u32)| match reactions::taps_count(state, week, this_week)
    {
        true => shown.taps(),
        false => shown,
    };
    // the plans the bot may still edit: from last week on; an older one while a ✅ on it still
    // marks an open turn, or while a ✅ on it can be taken back
    let last_week = crate::state::add_weeks(this_week.0, this_week.1, -1);
    let undoable: HashSet<(i32, u32)> = (state.reaction_dones.values())
        .map(|done| (done.iso_year, done.iso_week))
        .collect();
    let open = reactions::open_weeks(state);
    for (key, event) in &state.weekly_plan_canonical {
        if let (Ok(event), Some(week)) = (OwnedEventId::try_from(event.as_str()), parse_week(key)) {
            if week < last_week && !undoable.contains(&week) && !open(week) {
                continue;
            }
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
    for (event, selector_of) in &state.group_selectors {
        let room = match selector_of.room_id.as_str() {
            "" => Some(house.to_owned()),
            room => OwnedRoomId::try_from(room).ok(),
        };
        if let (Ok(event), Some(room)) = (OwnedEventId::try_from(event.as_str()), room) {
            shown.push(Shown::new(selector(event.as_str()), &room, &event).taps());
        }
    }
    for (event, m) in &state.turn_menus {
        if let (Ok(event), Ok(room)) = (
            OwnedEventId::try_from(event.as_str()),
            OwnedRoomId::try_from(m.room_id.as_str()),
        ) {
            let shown_menu = Shown::new(menu(event.as_str()), &room, &event);
            shown.push(match crate::turn_menu::live(state, m, today) {
                true => shown_menu.taps(),
                false => shown_menu,
            });
        }
    }
    for event in &state.help_boards {
        if let Ok(event) = OwnedEventId::try_from(event.as_str()) {
            shown.push(Shown::new(BOARD, house, &event).taps());
        }
    }
    // requests, questions and early swaps (in the cleaning room) while a tap still changes them
    let mut swaps = |id: String, event: &str, taps: bool| {
        if let Ok(event) = OwnedEventId::try_from(event) {
            let swap = Shown::new(id, house, &event);
            shown.push(if taps { swap.taps() } else { swap });
        }
    };
    for (event, r) in &state.help_requests {
        let taps = crate::trades::awaits_taps(state, r, today);
        swaps(request(event), event, taps);
    }
    for (event, c) in &state.confirm_cards {
        let taps = c.status == CardStatus::Asking
            && state
                .help_requests
                .get(&c.request_id)
                .is_some_and(|r| r.status == HelpStatus::Open);
        swaps(question(event), event, taps);
    }
    for (event, s) in &state.early_swaps {
        let taps = crate::trades::undoable(state, &s.trade, today);
        swaps(early(event), event, taps);
    }
    // photo answers (in any room) while they wait for ✅ or ❌
    for (event, p) in &state.paper_scans {
        if let (Ok(event), Ok(room)) = (
            OwnedEventId::try_from(event.as_str()),
            OwnedRoomId::try_from(p.room.as_str()),
        ) {
            let answer = Shown::new(paper(event.as_str()), &room, &event);
            shown.push(match p.result {
                None => answer.taps(),
                Some(_) => answer,
            });
        }
    }
    shown
}

impl Source for Tracked {
    async fn shown(&self) -> Vec<Shown> {
        let mut shown = {
            let state = self.ctx.state.lock().await;
            shown_in(
                &state,
                &self.ctx.room_id,
                crate::state::current_iso_week(),
                crate::state::today(),
            )
        };
        let retired = self.retired.lock().expect("retired");
        for (id, (room, event, _)) in retired.iter() {
            shown.push(Shown::new(id.clone(), room, event));
        }
        shown
    }

    async fn render(&self, id: &str, room_id: &RoomId, purpose: Purpose) -> Option<View> {
        self.render_or_wait(id, room_id, purpose)
            .await
            .ok()
            .flatten()
    }

    /// A selector in a private chat only while it is one (`private`), as before every post and
    /// edit there; not yet (it waits) while the server cannot say.
    async fn render_or_wait(
        &self,
        id: &str,
        room_id: &RoomId,
        purpose: Purpose,
    ) -> Result<Option<View>, String> {
        if let Some(user) = self.private_selector_of(id, room_id, purpose).await {
            let Some((room, user)) = self
                .ctx_room(room_id)
                .zip(mxbot_common::matrix_sdk::ruma::OwnedUserId::try_from(user.as_str()).ok())
            else {
                return Ok(None);
            };
            match crate::private::check(&self.ctx, &room, &user).await {
                crate::private::Access::Yes => {}
                crate::private::Access::No => return Ok(None),
                crate::private::Access::Unsure => {
                    return Err(
                        "the server could not say whether the private chat is private".to_owned(),
                    )
                }
            }
        }
        Ok(self.view(id, room_id, purpose).await)
    }

    async fn posted(&self, id: &str, room_id: &RoomId, event: &EventId) {
        if id == BOARD {
            let mut state = self.ctx.state.lock().await;
            state.help_boards.insert(event.to_string());
            if let Err(e) = state.save(&self.ctx.state_path).await {
                warn!("Failed to save a help board: {e}");
            }
            return;
        }
        if matches!(id.split_once(':'), Some(("welcome" | "selector-new", _))) {
            self.selector_posted(id, room_id, event).await;
            return;
        }
        if let Some(("reminder-new", new)) = id.split_once(':') {
            let (Ok(new), Some(room)) = (serde_json::from_str(new), self.ctx_room(room_id)) else {
                return;
            };
            self.reminder_posted(id, &room, new, event).await;
            return;
        }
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
        // a replaced menu's last edit is out
        if self.retired.lock().expect("retired").remove(id).is_some() {
            return;
        }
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
            (Some(("selector", _)), Draft::Text(text)) => {
                let mut state = self.ctx.state.lock().await;
                match state.group_selectors.get_mut(event.as_str()) {
                    Some(s) if s.rendered != text => s.rendered = text,
                    _ => return,
                }
                if let Err(e) = state.save(&self.ctx.state_path).await {
                    warn!("Failed to save a refreshed group selector: {e}");
                }
            }
            (Some(("menu", _)), Draft::Text(text)) => {
                let mut state = self.ctx.state.lock().await;
                match state.turn_menus.get_mut(event.as_str()) {
                    Some(m) if m.rendered != text => m.rendered = text,
                    _ => return,
                }
                if let Err(e) = state.save(&self.ctx.state_path).await {
                    warn!("Failed to save an updated turn menu: {e}");
                }
            }
            (Some((kind @ ("request" | "question" | "early"), _)), Draft::Text(text)) => {
                let mut state = self.ctx.state.lock().await;
                let rendered = match kind {
                    "request" => state
                        .help_requests
                        .get_mut(event.as_str())
                        .map(|r| &mut r.rendered),
                    "question" => state
                        .confirm_cards
                        .get_mut(event.as_str())
                        .map(|c| &mut c.rendered),
                    _ => state
                        .early_swaps
                        .get_mut(event.as_str())
                        .map(|s| &mut s.rendered),
                };
                match rendered {
                    Some(rendered) if *rendered != text => *rendered = text,
                    _ => return,
                }
                if let Err(e) = state.save(&self.ctx.state_path).await {
                    warn!("Failed to save an updated swap message: {e}");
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
        retired: Arc::default(),
        posts: Arc::default(),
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
    let (selectors, menus) = {
        let state = ctx.state.lock().await;
        let shown = |room: &str, event: &str, text: &str| {
            let room = match room {
                "" => ctx.room_id.clone(),
                room => OwnedRoomId::try_from(room).ok()?,
            };
            (!text.is_empty()).then_some(())?;
            Some((room, OwnedEventId::try_from(event).ok()?, text.to_owned()))
        };
        let selectors: Vec<_> = state
            .group_selectors
            .iter()
            .filter_map(|(event, s)| shown(&s.room_id, event, &s.rendered))
            .collect();
        let mut menus: Vec<_> = state
            .turn_menus
            .iter()
            .filter_map(|(event, m)| shown(&m.room_id, event, &m.rendered))
            .collect();
        // the swap messages are in the cleaning room, with their pills labelled as menus are
        let swaps = state
            .help_requests
            .iter()
            .map(|(event, r)| (event, &r.rendered))
            .chain(
                state
                    .confirm_cards
                    .iter()
                    .map(|(event, c)| (event, &c.rendered)),
            )
            .chain(
                state
                    .early_swaps
                    .iter()
                    .map(|(event, s)| (event, &s.rendered)),
            )
            .filter_map(|(event, text)| shown("", event, text));
        menus.extend(swaps);
        (selectors, menus)
    };
    for (room, event, text) in selectors {
        live.know_shown(&room, &event, &crate::format::message(&text));
    }
    for (room_id, event, text) in menus {
        let Some(room) = client.get_room(&room_id) else {
            continue;
        };
        let names = crate::names::labels(ctx, &room, &crate::format::extract_mxids(&text)).await;
        live.know_shown(&room_id, &event, &crate::format::named(&text, &names));
    }
}

/// The menu `event` in `room` was replaced by a newer one: it says so in one last edit, its
/// `buttons` as they are.
pub async fn retire_menu(ctx: &BotContext, room: &RoomId, event: &EventId, buttons: Vec<String>) {
    let Some(live) = messages(ctx) else {
        return;
    };
    let id = menu(event.as_str());
    live.source()
        .retired
        .lock()
        .expect("retired")
        .insert(id.clone(), (room.to_owned(), event.to_owned(), buttons));
    if let Err(e) = live.update(&id, room).await {
        warn!("Failed to retire an old turn menu: {e:#}");
    }
}

/// `event` in `room` is gone (the bot redacted it): nothing of it is kept.
pub fn forget(ctx: &BotContext, room: &RoomId, event: &EventId) {
    if let Some(live) = ctx.live.get() {
        live.forget(room, event);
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

/// The event of the live message `id` that went out (a reminder), once.
pub fn posted_event(ctx: &BotContext, id: &str) -> Option<OwnedEventId> {
    ctx.live
        .get()?
        .source()
        .posts
        .lock()
        .expect("posts")
        .remove(id)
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
