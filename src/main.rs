// Tests build fixtures by tweaking `Default` values field by field.
#![cfg_attr(test, allow(clippy::field_reassign_with_default))]
// tokio's test clock (`test-util`, a dev-dependency feature, which a build of all targets turns
// on for the bot too) nests the futures of the calendar sync deeper than the compiler's default
// layout depth.
#![recursion_limit = "256"]

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::Result;
use mxbot_common::{
    dispatch::{
        Command, Event, InboundBuilder, Kind, Lanes, Member, Outcome, Reaction, Redaction, Rooms,
        Said,
    },
    matrix_sdk::ruma::{
        events::room::message::{MessageType, RoomMessageEventContent},
        EventId, OwnedEventId, OwnedRoomId, OwnedUserId, UserId,
    },
    send::SendKey,
    supervise::{supervise, supervise_ticking},
    Bot,
};
use tokio::sync::Mutex;
use tracing::{error, info};

mod analytics;
mod calendars;
mod commands;
mod config;
mod directory;
mod domain;
mod format;
mod help_board;
mod house;
mod ical;
#[cfg(test)]
mod inbound_tests;
mod lang;
mod names;
mod notices;
mod onboarding;
mod paper;
mod pdf;
mod pdf_renderer;
mod private;
mod reactions;
mod resolver;
mod rhythm;
mod schedule;
mod scheduler;
mod state;
mod tracked;
mod trades;
mod turn_menu;
mod validate;
mod view;
mod web;

use config::Config;
use state::State;

/// Give every group without an explicit rhythm the old global
/// `interval_weeks`. Returns whether anything changed.
fn migrate_rhythms(state: &mut State, interval_weeks: u32) -> bool {
    let mut changed = false;
    for group in &mut state.cleaning_groups {
        if group.rhythm.every_weeks.is_none() {
            group.rhythm.every_weeks = Some(interval_weeks.max(1));
            changed = true;
        }
    }
    changed
}

/// How the bot answers a message: as a plain reply, visible in the room in
/// every client, or, when it was written in a thread, in that thread.
/// (Answers used to go into a thread always, which some clients tuck away
/// behind a reply counter.)
fn answer_relation(said: &Said, event_id: &EventId) -> commands::Answer {
    match said.thread_root() {
        Some(root) => commands::Answer::InThread {
            root: root.clone(),
            to: event_id.to_owned(),
        },
        None => commands::Answer::Reply(event_id.to_owned()),
    }
}

#[derive(Clone)]
pub struct BotContext {
    pub state: Arc<Mutex<State>>,
    /// One change of the plan at a time, across steps that wait on Matrix: the inbound
    /// handlers (one queue, `inbound`) against the scheduler's rounds, the reconcile at
    /// start-up, the directory's rounds and the calendars' bookkeeping; and one photo at a time
    /// (`paper::image`). The website only reads, under `state`.
    pub operations: Arc<Mutex<()>>,
    pub state_path: PathBuf,
    pub config: Arc<Config>,
    /// `[security] admin_users` and, while the directory read is fresh, the house accounts
    /// of `admin_groups` (never a linked account).
    pub admin_users: mxbot_common::admin::Admins,
    pub room_id: OwnedRoomId,
    /// The last good read of the house's directory (`[directory]`); `None` until the first.
    pub directory: directory::Shared,
    /// Every resident's directory login (`[directory]`); `None` until the directory was read
    /// once.
    pub logins: Arc<std::sync::RwLock<Option<Arc<directory::Logins>>>>,
    /// The Matrix account that sent the event being handled (`acting_as`), whichever person
    /// in the plan it counts as: admin rights are its own, never another account's.
    pub acting: Option<OwnedUserId>,
    /// The messages the bot keeps up to date by editing them (`tracked`), once open.
    pub live: tracked::Slot,
    /// The bot's one verdict on its private chats (`private`), shared with its admin console.
    pub privacy: mxbot_common::private::Verdicts,
    /// The house's zone: `[schedule] timezone`, else `TZ`, else Berlin (`Zone::or_env`).
    pub zone: mxbot_common::clock::Zone,
    /// 👀 on a `!plan pdf` and on a photo of the paper plan while the bot works on it
    /// (`[matrix] working_reaction`).
    pub working: mxbot_common::working::Working,
}

impl BotContext {
    /// The account the plan knows `user`'s resident by (`directory`).
    pub async fn person_account(&self, user: &OwnedUserId) -> OwnedUserId {
        let snapshot = directory::read(&self.directory);
        let state = self.state.lock().await;
        directory::person_account(snapshot.as_deref().map(|s| &s.people), &state, user)
    }

    /// Every account of `user`'s resident the directory recognises, `user` among them; empty
    /// when it doesn't know `user` (`directory::recognised`).
    pub fn recognised(&self, user: &UserId) -> Vec<OwnedUserId> {
        let snapshot = directory::read(&self.directory);
        directory::recognised(snapshot.as_deref().map(|s| &s.people), user)
    }

    /// This context for an event `account` sent (see `acting`).
    pub fn acting_as(&self, account: &UserId) -> BotContext {
        BotContext {
            acting: Some(account.to_owned()),
            ..self.clone()
        }
    }

    /// An admin: one of `[security] admin_users`, as the account that wrote. The person
    /// `user` stands for in the plan (their address) never makes another of their accounts
    /// an admin: rights never come from a link.
    pub fn is_admin(&self, user: &UserId) -> bool {
        self.admin_users
            .contains(self.acting.as_deref().unwrap_or(user))
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    mxbot_common::health::check_if_asked();
    mxbot_common::logging::init("cleaning_bot");

    let config: Config =
        mxbot_common::config::load_toml(&mxbot_common::config::config_path_from_args())?;
    anyhow::ensure!(
        (1..=52).contains(&config.schedule.interval_weeks),
        "interval_weeks must be 1–52"
    );
    anyhow::ensure!(
        config.schedule.reminder_weekday < 7 && config.schedule.final_reminder_weekday < 7,
        "Reminder weekdays must be 0–6"
    );
    anyhow::ensure!(
        config.schedule.fill_strategy == config::FillStrategy::RoundRobin,
        "least_loaded_first is not implemented; use round_robin"
    );
    anyhow::ensure!(
        (1..=104).contains(&config.schedule.materialize_weeks),
        "materialize_weeks must be 1–104"
    );
    config.web.validate()?;
    // The website needs the proxy's secret: refused at startup, not on the first visit.
    let web_secret = if config.web.enabled {
        Some(web::proxy_secret_from_env()?)
    } else {
        None
    };
    let config = Arc::new(config);

    // Must happen before any `current_iso_week()` call (materialize below,
    // state load, etc.) so "what week is it" is decided in the configured
    // local timezone from the very first use, not just once the scheduler
    // ticks.
    let zone = mxbot_common::clock::Zone::or_env(config.schedule.timezone)?;
    state::set_timezone(zone.tz());

    let store_path = mxbot_common::config::store_path_from_env();
    tokio::fs::create_dir_all(&store_path).await?;

    let state_path = store_path.join("state.json");
    let mut st = State::load(&state_path).await?;
    if st.created_at.is_none() {
        st.created_at = Some(chrono::Utc::now());
        st.save(&state_path).await?;
    }

    // Everyone who already used the bot has had their first time.
    if onboarding::migrate_welcomes(&mut st) {
        st.save(&state_path).await?;
    }

    let room_id =
        mxbot_common::rooms::parse_room_id("[schedule] room_id", &config.schedule.room_id)?;
    // Groups from before per-group rhythms keep the old global interval.
    if migrate_rhythms(&mut st, config.schedule.interval_weeks) {
        st.save(&state_path).await?;
    }

    // Plans made before the start of a split week took turns: re-seat the
    // weeks from next week on once, so nobody keeps always starting.
    if !st.shifts_rebalanced {
        let (year, week) = state::current_iso_week();
        let next = state::add_weeks(year, week, 1);
        let n = resolver::rebalance_shifts(&mut st, next)?;
        st.shifts_rebalanced = true;
        st.save(&state_path).await?;
        tracing::info!("Re-seated {n} turns so the start of split weeks takes turns.");
    }

    // Materialize future assignments (idempotent, skips already-stored turns).
    {
        let mat_events = resolver::materialize(&st, config.schedule.materialize_weeks as usize);
        let n = mat_events.len();
        for ev in mat_events {
            st.apply_event(ev).ok();
        }
        if n > 0 {
            st.save(&state_path).await?;
            tracing::info!("Materialized {n} slot assignments.");
        }
    }

    // Validate on startup: log issues but never abort.
    {
        let report = validate::validate_state(&st);
        if !report.errors.is_empty() {
            tracing::error!("State validation errors on startup:\n{}", report.summary());
        } else if !report.warnings.is_empty() {
            tracing::warn!(
                "State validation warnings on startup:\n{}",
                report.summary()
            );
        } else {
            tracing::info!("State validation passed.");
        }
    }

    let state = Arc::new(Mutex::new(st));
    // Filled by `directory::run` once the bot is up; the website reads it too.
    let directory_read: directory::Shared = Arc::default();

    // ── Optional website (its own listener, behind the house login) ─────────────
    if let Some(secret) = web_secret {
        let site = web::Web::new(
            state.clone(),
            directory_read.clone(),
            web::Settings::new(
                &config.web,
                secret,
                &config.schedule.room_id,
                &config.matrix.user_id,
            ),
            &config.matrix.user_id,
        )?;
        supervise("website", web::serve(site));
    }

    let bot = Bot::builder("cleaning-bot", env!("CARGO_PKG_VERSION"))
        .store_path(&store_path)
        .admin_help("Any admin command of the cleaning plan (!help admin lists them), e.g. !member add, !plan assign, !groups")
        .start(&config.matrix, &config.security)
        .await?;
    let client = bot.client.clone();

    let ctx = BotContext {
        operations: Arc::new(Mutex::new(())),
        state: state.clone(),
        state_path,
        config: Arc::clone(&config),
        admin_users: bot.admin.admin_list().clone(),
        room_id: room_id.clone(),
        directory: directory_read,
        logins: Arc::default(),
        acting: None,
        live: Arc::default(),
        privacy: bot.privacy(),
        zone,
        working: mxbot_common::working::Working::open(
            store_path.join("working.json"),
            config.matrix.working_reaction,
        )
        .await?,
    };
    // The plan, the reminders and the other messages edited in place (`tracked`); what had to
    // wait goes out in its own task.
    let live = tracked::open(&ctx, &client, tracked::outbox(&store_path)?).await?;
    supervise("live messages", live.run());
    // The plan follows the directory once the first sync is done (the rooms are known).
    let synced = Arc::new(std::sync::atomic::AtomicBool::new(false));
    if let Some(cfg) = config.directory.clone() {
        if let Some(directory) = directory::open(&ctx, &cfg) {
            // Three missed reads (each gives up after 30 s) before the bot counts as stuck. A
            // directory that can't be read is Authentik's outage, not the bot's: the task is
            // "unavailable" in the status file, never unhealthy, and nothing follows it.
            let within = (cfg.reader.refresh() + Duration::from_secs(60)) * 3;
            let synced = Arc::clone(&synced);
            let admin_groups = config.security.admin_groups.clone();
            supervise_ticking("directory sync", within, |alive| {
                directory::run(
                    ctx.clone(),
                    client.clone(),
                    directory,
                    cfg,
                    admin_groups,
                    alive,
                    synced,
                )
            });
        }
    }

    // Commands, reactions, redactions and joins, off the sync loop (`inbound`).
    let inbound = inbound(&bot, &ctx).await.start().await?;

    // ── Initial sync ──────────────────────────────────────────────────────────
    bot.initial_sync().await;
    // What it brought is handled before the start-up below, as when the sync ran the handlers.
    inbound.settled().await;
    info!("Initial sync complete");
    // A 👀 a stop in the middle of a long job left behind goes.
    tokio::spawn({
        let (working, client) = (ctx.working.clone(), client.clone());
        async move { working.tidy(&client).await }
    });
    synced.store(true, std::sync::atomic::Ordering::Release);

    // Show real Matrix display names in !status/!groups right away instead
    // of Matrix usernames until each person sends their first command:
    // also for people the bot shares no room with (their global profile).
    // Bounded in time; saved when a name changed.
    names::refresh(&ctx, &client, client.get_room(&ctx.room_id).as_ref()).await;

    // Self-heal the current week's plan message against persisted state
    // before the scheduler loop (or any further event handling) starts, so
    // this can never race a concurrent refresh/announce/tick for the same
    // week. A failure here is logged but never prevents startup.
    scheduler::reconcile_on_startup(&ctx, &client).await;
    // Of the bot's messages, only the newest plan stays pinned.
    if let Some(room) = client.get_room(&ctx.room_id) {
        scheduler::tidy_pins_on_startup(&ctx, &room).await;
    }
    // Group selectors catch up with anything that changed while down.
    onboarding::refresh_all_selectors(&ctx, &client).await;

    // Every resident's turns in a calendar of their own in the cloud (`[nextcloud]`).
    // Without it, nobody is told their turns are there any more.
    let nextcloud = config
        .nextcloud
        .clone()
        .and_then(|cfg| calendars::connect(&ctx, &cfg).map(|nc| (cfg, nc)));
    if let Some((cfg, nc)) = nextcloud {
        // A look every 30 s; a complete comparison (every request up to 30 s) can take minutes.
        supervise_ticking("calendar sync", Duration::from_secs(30 * 60), |alive| {
            calendars::run(ctx.clone(), client.clone(), cfg, nc, alive)
        });
    } else {
        calendars::not_managed(&ctx, &client).await;
    }

    // A round every 30 minutes; two hours without one and the bot counts as stuck.
    supervise_ticking(
        "cleaning scheduler",
        Duration::from_secs(2 * 60 * 60),
        |alive| scheduler::run(ctx, client.clone(), alive),
    );

    bot.run().await
}

/// Whether the bot takes `event` (of `kind`) from its room: anything from the cleaning room.
/// From any other room only a private chat of the sender's counts, as the one verdict says (or
/// one the server could not say about yet: the handler asks again, `private::check`, with the
/// bot's rule), and of messages there only commands and pictures, the ones the bot acts on:
/// other text and edits are not asked about. A join counts in every room (welcome and greeting
/// look at the room themselves).
async fn takes(ctx: &BotContext, event: &Event, kind: Kind) -> bool {
    if event.room.room_id() == ctx.room_id {
        return true;
    }
    match kind {
        Kind::Member => true,
        Kind::Edit => false,
        Kind::Message | Kind::Command => {
            let acts_on = event
                .message_event()
                .is_some_and(|ev| match &ev.content.msgtype {
                    MessageType::Image(_) => true,
                    MessageType::Text(text) => !commands::COMMANDS.split(&text.body).is_empty(),
                    _ => false,
                });
            acts_on && maybe_private(ctx, &event.room, &event.sender).await
        }
        Kind::Reaction | Kind::Redaction => maybe_private(ctx, &event.room, &event.sender).await,
    }
}

/// `room` is `sender`'s private chat as the one verdict says, or the server could not say yet.
async fn maybe_private(
    ctx: &BotContext,
    room: &mxbot_common::matrix_sdk::Room,
    sender: &UserId,
) -> bool {
    !matches!(
        ctx.privacy.of(room, sender).await,
        mxbot_common::private::Privacy::NotPrivate(_)
    )
}

/// An event from another room than the cleaning room, which `takes` let through: acted on only
/// in a private chat of the sender's the bot may talk in now (`private::check`); handed back for
/// later while the server cannot say.
async fn from_private_chat(ctx: &BotContext, event: &Event) -> Option<Outcome> {
    if event.room.room_id() == ctx.room_id {
        return None;
    }
    match private::check(ctx, &event.room, &event.sender).await {
        private::Access::Yes => None,
        private::Access::No => Some(Outcome::Done),
        private::Access::Unsure => Some(private::ask_again()),
    }
}

/// The bot's way in from Matrix (`mxbot_common::dispatch`): commands and pictures, reactions,
/// redactions and joins, from the rooms `takes` names. One queue for the whole bot: its plan is
/// one state across all rooms, and the handlers change it in steps that must not interleave
/// (as when the sync ran them one after another). The scheduler, the directory and the
/// calendars still meet the handlers at `BotContext::operations`.
///
/// What the bot's registers knew as carried out (`State::help_taps`, `State::trade_taps`) is
/// handled before for the pipeline's ledger; the registers stay in `state.json` as they were.
///
/// Taps missed while the bot was down or in a gap of the sync are read back from the messages
/// that still wait for them (`tracked::taps_awaited`), at the start and after each gap.
async fn inbound(bot: &Bot, ctx: &BotContext) -> InboundBuilder {
    let handled_before: Vec<OwnedEventId> = {
        let state = ctx.state.lock().await;
        state
            .help_taps
            .iter()
            .chain(state.trade_taps.iter())
            .filter_map(|id| OwnedEventId::try_from(id).ok())
            .collect()
    };
    bot.inbound()
        .lanes(Lanes::One)
        // from an admin's direct chat only their `!` messages pass as theirs; the rest counts
        // only as `takes` says
        .console_commands_only()
        .handled_before(handled_before)
        .recover_reactions({
            let ctx = ctx.clone();
            move |room: OwnedRoomId| {
                let ctx = ctx.clone();
                async move { tracked::taps_awaited(&ctx, &room).await }
            }
        })
        .rooms(Rooms::check_kind({
            let ctx = ctx.clone();
            move |event: Event, kind: Kind| {
                let ctx = ctx.clone();
                async move { takes(&ctx, &event, kind).await }
            }
        }))
        .commands(commands::COMMANDS)
        .on_command({
            let ctx = ctx.clone();
            move |event: Event, command: Command| {
                let ctx = ctx.clone();
                async move { on_command(&ctx, event, command).await }
            }
        })
        .on_message({
            let ctx = ctx.clone();
            move |event: Event, said: Said| {
                let ctx = ctx.clone();
                async move { on_message(&ctx, event, said).await }
            }
        })
        .on_reaction({
            let ctx = ctx.clone();
            move |event: Event, reaction: Reaction| {
                let ctx = ctx.clone();
                async move { on_reaction(&ctx, event, reaction).await }
            }
        })
        .on_redaction({
            let ctx = ctx.clone();
            move |event: Event, redaction: Redaction| {
                let ctx = ctx.clone();
                async move { on_redaction(&ctx, event, redaction).await }
            }
        })
        .on_member({
            let ctx = ctx.clone();
            move |event: Event, member: Member| {
                let ctx = ctx.clone();
                async move { on_member(&ctx, event, member).await }
            }
        })
}

/// Pictures for the paper (a message with commands goes to [`on_command`]).
async fn on_message(ctx: &BotContext, event: Event, said: Said) -> Outcome {
    if let Some(outcome) = from_private_chat(ctx, &event).await {
        return outcome;
    }
    let room = &event.room;
    // The resident, whichever of their accounts wrote (`directory`). `event.sender` stays the
    // account, for the private-chat checks and for admin rights (`BotContext::acting`).
    let ctx = ctx.acting_as(&event.sender);
    let sender = ctx.person_account(&event.sender).await;
    if let MessageType::Image(image) = said.msgtype() {
        if let Err(e) = paper::image(&ctx, room, &sender, &event.event_id, image).await {
            error!("Paper scan failed: {e}");
        }
    }
    Outcome::Done
}

/// A message's commands (each line that starts with `!`, [`commands::COMMANDS`]): run one after
/// the other, each once, and answered in one message.
async fn on_command(ctx: &BotContext, event: Event, command: Command) -> Outcome {
    // An admin's `!` message in their direct chat (the console passed it, `console_commands_only`):
    // their commands, answered there.
    if !event.console {
        if let Some(outcome) = from_private_chat(ctx, &event).await {
            return outcome;
        }
    }
    let room = &event.room;
    let client = room.client();
    // The resident, whichever of their accounts wrote (`directory`). `event.sender` stays the
    // account, for the private-chat checks and for admin rights (`BotContext::acting`).
    let ctx = ctx.acting_as(&event.sender);
    let sender = ctx.person_account(&event.sender).await;
    let private = room.room_id() != ctx.room_id;
    let _operation = ctx.operations.lock().await;

    let answer_to = answer_relation(&command.said, &event.event_id);

    let mut replies: Vec<RoomMessageEventContent> = Vec::new();
    for (index, (_, line)) in command.all().enumerate() {
        // Each command of a message runs at most once, also when it comes again after a
        // crash between two of them.
        let key = format!("{}:{index}", event.event_id);
        {
            let mut state = ctx.state.lock().await;
            if state.processed_commands.contains(&key) {
                continue;
            }
            state.active_command = Some(key.clone());
        }
        match commands::handle(&ctx, &sender, room, line, answer_to.clone()).await {
            Ok(Some(reply)) => replies.push(reply),
            Err(e) if e.is::<mxbot_common::admin::NotAdmin>() => replies.push(format::content(
                "❌ This command requires admin privileges.",
            )),
            Ok(None) => {}
            Err(e) => {
                // Marked processed only if it already saved a change.
                ctx.state.lock().await.active_command = None;
                error!("Command error: {e}");
                continue;
            }
        }
        let mut state = ctx.state.lock().await;
        state.active_command = None;
        state.processed_commands.insert(key);
        if let Err(e) = state.save(&ctx.state_path).await {
            error!("Cannot persist command replay guard: {e}");
            return Outcome::Done;
        }
    }
    if !replies.is_empty() {
        let target = if private {
            Some(room.clone())
        } else {
            client.get_room(&ctx.room_id)
        };
        if let Some(r) = target {
            let content = if replies.len() == 1 {
                replies.remove(0)
            } else {
                let joined = replies
                    .iter()
                    .filter_map(|c| {
                        if let MessageType::Text(t) = &c.msgtype {
                            Some(t.body.as_str())
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");
                format::content(&joined)
            };
            let content = commands::answer_message(content, (!private).then_some(&answer_to));
            if let Err(e) =
                mxbot_common::send::post(&r, &content, &mxbot_common::send::SendKey::fresh()).await
            {
                error!("Failed to answer {sender}: {e}");
            }
        }
    }
    if !private {
        // the commands are done (`processed_commands`): handed back, they are not run again
        if let Outcome::RetryIn(after) = onboarding::welcome_if_new(&ctx, room, &sender).await {
            return Outcome::RetryIn(after);
        }
    }
    onboarding::refresh_all_selectors(&ctx, &client).await;
    Outcome::Done
}

/// A reaction: a paper confirmation, a selector, turn menu or help board button, a swap, or a
/// ✅ on the plan or a reminder.
async fn on_reaction(ctx: &BotContext, event: Event, reaction: Reaction) -> Outcome {
    if let Some(outcome) = from_private_chat(ctx, &event).await {
        return outcome;
    }
    let room = &event.room;
    let client = room.client();
    let _operation = ctx.operations.lock().await;
    let ctx = ctx.acting_as(&event.sender);
    let sender = ctx.person_account(&event.sender).await;

    // Taken back before it came (or consumed by the bot): nothing to do.
    if ctx
        .state
        .lock()
        .await
        .redacted_reactions
        .contains(event.event_id.as_str())
    {
        return Outcome::Done;
    }
    let reacted_to = reaction.target.to_string();
    let emoji_key = reaction.key.clone();
    let sender_mxid = sender.as_str().to_owned();
    // What the bot sends for this tap goes out under transaction IDs of its own: handed over
    // again (after a crash before the ledger marked it done), the homeserver answers a send
    // repeated with the event it has.
    let key = SendKey::new("cleaning:tap", &event.event_id);

    match paper::reaction(&ctx, room, &sender, &reacted_to, &emoji_key).await {
        Ok(true) => {
            onboarding::consume_tap(room, &event.event_id).await;
            return Outcome::Done;
        }
        Err(e) => {
            error!("Paper confirmation failed: {e}");
            return Outcome::Done;
        }
        Ok(false) => {}
    }

    // A first reaction here is a first visit too. Handed back before the tap did anything.
    if room.room_id() == ctx.room_id {
        if let Outcome::RetryIn(after) = onboarding::welcome_if_new(&ctx, room, &sender).await {
            return Outcome::RetryIn(after);
        }
    }

    // ── Group selector tap ────────────────────────────────────────
    {
        let mut state = ctx.state.lock().await;
        if state
            .group_selectors
            .get(&reacted_to)
            .is_some_and(|s| onboarding::in_room(s, room.room_id(), &ctx))
        {
            let reply = onboarding::tap(
                &ctx,
                &mut state,
                &reacted_to,
                event.event_id.as_str(),
                &sender_mxid,
                &emoji_key,
            );
            let saved = match state.save(&ctx.state_path).await {
                Ok(()) => true,
                Err(e) => {
                    tracing::error!("Failed to save after a group selector tap: {e}");
                    false
                }
            };
            let recorded = state.group_selectors.get(&reacted_to).is_some_and(|s| {
                s.taps
                    .get(event.event_id.as_str())
                    .is_some_and(|t| !t.undone)
            });
            drop(state);
            match reply {
                Ok(Some(_)) => {
                    // The answer is edited into the selector itself.
                    onboarding::refresh_all_selectors(&ctx, &client).await;
                    if let Some(r) = client.get_room(&ctx.room_id) {
                        let (year, week) = state::current_iso_week();
                        scheduler::refresh_pinned_plan(&ctx, &r, year, week).await;
                    }
                }
                Ok(None) => {}
                Err(e) => tracing::error!("Group selector tap failed: {e}"),
            }
            // Only once the tap is safely saved: take the reaction away, so the same number
            // can be tapped again. Never an undo, see the redaction handler.
            if saved && recorded {
                onboarding::consume_tap(room, &event.event_id).await;
            }
            return Outcome::Done;
        }
    }

    // ── Turn menu tap (in the cleaning room or a private chat) ─────
    if turn_menu::on_reaction(
        &ctx,
        room,
        &event.event_id,
        &sender,
        &reacted_to,
        &emoji_key,
        &key,
    )
    .await
    {
        return Outcome::Done;
    }

    // ── Help board button ─────────────────────────────────────────
    let on_board =
        room.room_id() == ctx.room_id && ctx.state.lock().await.help_boards.contains(&reacted_to);
    if on_board {
        let Some(action) = help_board::action_for(&emoji_key) else {
            return Outcome::Done;
        };
        let outcome = help_board::run(
            &ctx,
            &client,
            room,
            &reaction.target,
            &event.sender,
            &sender,
            action,
            &key,
        )
        .await;
        if let Outcome::RetryIn(after) = outcome {
            return Outcome::RetryIn(after);
        }
        // Take the button press back, so it can be pressed again.
        onboarding::consume_tap(room, &event.event_id).await;
        return Outcome::Done;
    }

    // ── Swapping: 🆘 on the plan, taps on a request or an early swap ──
    if room.room_id() == ctx.room_id {
        if let Some(outcome) = trades::on_reaction(
            &ctx,
            room,
            &event.event_id,
            &sender,
            &reacted_to,
            &emoji_key,
            &key,
        )
        .await
        {
            return outcome;
        }
    }

    if room.room_id() != ctx.room_id || emoji_key != "✅" {
        return Outcome::Done;
    }

    // ── Consolidated weekly plan reaction ─────────────────────────
    let mut state = ctx.state.lock().await;
    // ✅ on the plan, or on one of that week's reminders.
    let Some(plan_week) = state
        .weekly_plan_event_ids
        .get(&reacted_to)
        .copied()
        .or_else(|| {
            state
                .reminder_messages
                .get(&reacted_to)
                .map(|r| (r.iso_year, r.iso_week))
        })
    else {
        return Outcome::Done;
    };
    match reactions::plan_done(&mut state, event.event_id.as_str(), &sender_mxid, plan_week) {
        Ok(reactions::PlanDone::Seen) => {}
        Ok(reactions::PlanDone::NothingOpen) => {
            drop(state);
            // Said to them, as a reply to what they reacted on.
            let content = format::message(&format!(
                "{sender_mxid} 🤷 You have no open turn this week, nothing to mark."
            ))
            .reply_to(&reaction.target);
            if let Some(r) = client.get_room(&ctx.room_id) {
                if let Err(e) =
                    mxbot_common::send::post(&r, &content, &key.part("nothing-open")).await
                {
                    error!("Failed to answer {sender_mxid}'s ✅: {e}");
                }
            }
        }
        Ok(outcome @ (reactions::PlanDone::Marked | reactions::PlanDone::SwappedEarly(_))) => {
            if let Err(e) = state.save(&ctx.state_path).await {
                tracing::error!("Failed to save after plan reaction: {e}");
                return Outcome::Done;
            }
            drop(state);
            if let Some(r) = client.get_room(&ctx.room_id) {
                if let reactions::PlanDone::SwappedEarly(trade) = outcome {
                    trades::post_early_swap(
                        &ctx,
                        &r,
                        &sender_mxid,
                        trade,
                        Some(event.event_id.to_string()),
                        &key.part("early-swap"),
                    )
                    .await;
                }
                let (year, week) = plan_week;
                scheduler::refresh_pinned_plan(&ctx, &r, year, week).await;
            }
        }
        Err(e) => tracing::error!("Marking plan reaction done failed: {e}"),
    }
    Outcome::Done
}

/// A redaction: undo a ✅, a 🆘 or a group selector tap. (The bot's own redactions, which
/// only clear consumed taps, go to no handler.)
async fn on_redaction(ctx: &BotContext, event: Event, redaction: Redaction) -> Outcome {
    if let Some(outcome) = from_private_chat(ctx, &event).await {
        return outcome;
    }
    let room = &event.room;
    let client = room.client();
    let _operation = ctx.operations.lock().await;
    let ctx = ctx.acting_as(&event.sender);
    let sender = ctx.person_account(&event.sender).await;

    let Some(redacted_id) = redaction.target.as_ref().map(ToString::to_string) else {
        return Outcome::Done;
    };
    let mut state = ctx.state.lock().await;
    let outcome = reactions::redaction(
        &ctx,
        &mut state,
        room.room_id(),
        sender.as_str(),
        &redacted_id,
    );
    if outcome == reactions::Redaction::Refused {
        return Outcome::Done;
    }
    if let Err(e) = state.save(&ctx.state_path).await {
        error!("Failed to save after a redaction: {e}");
    }
    drop(state);
    let refresh = match outcome {
        reactions::Redaction::TapUndone => {
            onboarding::refresh_all_selectors(&ctx, &client).await;
            Some(state::current_iso_week())
        }
        reactions::Redaction::DoneUndone { year, week } => Some((year, week)),
        _ => None,
    };
    if let (Some((year, week)), Some(r)) = (refresh, client.get_room(&ctx.room_id)) {
        scheduler::refresh_pinned_plan(&ctx, &r, year, week).await;
    }
    // A ✅ behind an early swap swaps back; a 🆘 withdraws.
    if room.room_id() == ctx.room_id {
        trades::on_redaction(&ctx, room, sender.as_str(), &redacted_id).await;
    }
    Outcome::Done
}

/// A join (not a profile change): welcome new users, greet one accepting the private chat the
/// bot opened for them.
async fn on_member(ctx: &BotContext, event: Event, member: Member) -> Outcome {
    if !member.joined() {
        return Outcome::Done;
    }
    let _operation = ctx.operations.lock().await;
    let person = ctx.person_account(&member.user).await;
    if let Outcome::RetryIn(after) = onboarding::welcome_if_new(ctx, &event.room, &person).await {
        return Outcome::RetryIn(after);
    }
    // Someone accepting the private chat the bot opened for them.
    help_board::greet_on_join(ctx, &event.room, &member).await
}
