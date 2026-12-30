//! What reaches the cleaning bot from Matrix and what it does, against the mock homeserver: the
//! cleaning room, Alice's private chat (encrypted, private as the server says), another room
//! and an admin's direct chat.
//!
//! The bot's sends into the encrypted chat are encrypted, so there they are counted, not read.
//! What the tests read besides is the bot's state.

use std::{collections::HashSet, sync::Arc, sync::Mutex as StdMutex};

use mxbot_common::{
    dispatch::InboundBuilder,
    matrix_sdk::{
        ruma::{
            events::{AnySyncTimelineEvent, AnyTimelineEvent},
            serde::Raw,
            MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UserId,
        },
        test_utils::mocks::RoomRelationsResponseTemplate,
    },
    testing::{
        deliver, deliver_after_gap, events, security, sync_timeline, wiremock, Homeserver, Sent,
        BOT_USER,
    },
    Bot,
};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::{
    analytics::DomainEvent,
    config::Config,
    domain::{AssignmentSource, CleaningGroup, Person},
    rhythm::Turn,
    state::{self, ReminderMessage, ReminderNote, State},
    BotContext,
};

mod corpus;
mod scheduled;
mod working;

const HOUSE: &str = "!house:example.org";
/// Alice's private chat with the bot: encrypted, and the server says it is just the two.
const CHAT: &str = "!alice-chat:example.org";
/// A room the bot is in that is neither the cleaning room nor a private chat.
const OTHER: &str = "!other:example.org";
const ADMIN_DM: &str = "!admin-dm:example.org";
const ADMIN: &str = "@admin:example.org";
const ALICE: &str = "@alice:example.org";
const BOB: &str = "@bob:example.org";
const CAROL: &str = "@carol:example.org";
const DAVE: &str = "@dave:example.org";

/// The plan of this week and one of this week's reminders, as the bot posted them.
const PLAN: &str = "$plan";
const REMINDER: &str = "$reminder";
/// A help board (`!help post`): reactions on it are buttons.
const BOARD: &str = "$board";

struct Bench {
    server: Homeserver,
    bot: Bot,
    ctx: BotContext,
    inbound: mxbot_common::dispatch::Inbound,
    group: CleaningGroup,
    /// How many of the server's sends the test has looked at.
    looked: StdMutex<usize>,
    _dir: tempfile::TempDir,
}

fn room(id: &str) -> &RoomId {
    <&RoomId>::try_from(id).unwrap()
}

fn user(id: &str) -> &UserId {
    <&UserId>::try_from(id).unwrap()
}

fn eid(id: &str) -> OwnedEventId {
    OwnedEventId::try_from(id).unwrap()
}

/// Sent this many minutes ago (milliseconds since the epoch).
fn minutes_ago(minutes: u64) -> u64 {
    u64::from(MilliSecondsSinceUnixEpoch::now().0) - minutes * 60_000
}

/// An event from its JSON (`origin_server_ts` now unless it says).
fn raw(mut event: Value) -> Raw<AnySyncTimelineEvent> {
    if event.get("origin_server_ts").is_none() {
        event["origin_server_ts"] = json!(minutes_ago(0));
    }
    Raw::from_json(serde_json::value::to_raw_value(&event).unwrap())
}

fn message(id: &str, sender: &str, content: Value) -> Raw<AnySyncTimelineEvent> {
    raw(json!({"type": "m.room.message", "event_id": id, "sender": sender, "content": content}))
}

fn text(id: &str, sender: &str, body: &str) -> Raw<AnySyncTimelineEvent> {
    message(id, sender, json!({"msgtype": "m.text", "body": body}))
}

fn old_text(id: &str, sender: &str, body: &str, minutes: u64) -> Raw<AnySyncTimelineEvent> {
    raw(
        json!({"type": "m.room.message", "event_id": id, "sender": sender,
               "origin_server_ts": minutes_ago(minutes),
               "content": {"msgtype": "m.text", "body": body}}),
    )
}

fn reaction(id: &str, sender: &str, target: &str, key: &str) -> Raw<AnySyncTimelineEvent> {
    raw(
        json!({"type": "m.reaction", "event_id": id, "sender": sender,
               "content": {"m.relates_to": {"rel_type": "m.annotation", "event_id": target,
                                            "key": key}}}),
    )
}

/// A redaction of `target`, named in its content (room version 11) or, `old`, in the event.
fn redaction(id: &str, sender: &str, target: &str, old: bool) -> Raw<AnySyncTimelineEvent> {
    if old {
        raw(
            json!({"type": "m.room.redaction", "event_id": id, "sender": sender,
                   "redacts": target, "content": {}}),
        )
    } else {
        raw(
            json!({"type": "m.room.redaction", "event_id": id, "sender": sender,
                   "content": {"redacts": target}}),
        )
    }
}

/// `who` joins; `before`, the membership the event replaces (a profile change, if `join`).
fn joins(id: &str, who: &str, before: Option<&str>) -> Raw<AnySyncTimelineEvent> {
    let mut event = json!({"type": "m.room.member", "event_id": id, "sender": who,
                           "state_key": who, "content": {"membership": "join"}});
    if let Some(before) = before {
        event["unsigned"] = json!({"prev_content": {"membership": before}});
    }
    raw(event)
}

fn image(id: &str, sender: &str) -> Raw<AnySyncTimelineEvent> {
    message(
        id,
        sender,
        json!({"msgtype": "m.image", "body": "plan.jpg", "url": "mxc://example.org/sheet",
               "info": {"mimetype": "image/jpeg", "size": 1000}}),
    )
}

/// One send, as `<room> <type> <first line>` (`<room>` without `!` and server).
fn describe(sent: &Sent) -> String {
    let room = sent.room.as_str();
    let room = room[1..].split(':').next().unwrap_or(room);
    match sent.event_type.as_str() {
        "m.room.message" => format!("{room} say {}", sent.first_line()),
        "m.reaction" => format!("{room} react {}", sent.key().unwrap_or_default()),
        "m.room.redaction" => format!("{room} redact {}", sent.redacts().unwrap_or_default()),
        other => format!("{room} {other}"),
    }
}

/// The server's `/state` of `chat`: exactly the bot and `resident`, joined, encrypted.
async fn private_chat(server: &Homeserver, chat: &str, resident: &str) {
    let member = |who: &str| {
        json!({"type": "m.room.member", "state_key": who, "sender": who,
               "content": {"membership": "join"}, "event_id": format!("$m-{who}"),
               "origin_server_ts": 0})
    };
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/_matrix/client/v3/rooms/{chat}/state"
        )))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!([
            member(BOT_USER),
            member(resident),
            {"type": "m.room.encryption", "state_key": "", "sender": BOT_USER,
             "content": {"algorithm": "m.megolm.v1.aes-sha2"}, "event_id": "$enc",
             "origin_server_ts": 0},
        ])))
        .mount(server.server().server())
        .await;
}

/// The server says `who` is joined to the cleaning room.
async fn in_the_house(server: &Homeserver, who: &str) {
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/_matrix/client/v3/rooms/{HOUSE}/state/m.room.member/{who}"
        )))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(json!({"membership": "join"})),
        )
        .mount(server.server().server())
        .await;
}

/// A weekly group "Floor" of Alice and Bob: this week Alice's turn, next week Bob's. The plan
/// and a reminder of this week are known; everyone has had their welcome.
fn plan() -> (State, CleaningGroup) {
    let people = [ALICE, BOB].map(Person::new_matrix);
    let mut group = CleaningGroup::new("Floor");
    group.member_ids = people.iter().map(|p| p.id.clone()).collect();
    let mut st = State::default();
    st.created_at = Some(chrono::Utc::now());
    st.persons = people.to_vec();
    st.cleaning_groups.push(group.clone());
    let (year, week) = state::current_iso_week();
    let next = state::add_weeks(year, week, 1);
    for ((year, week), who) in [((year, week), 0), (next, 1)] {
        st.apply_event(DomainEvent::SlotAssigned {
            group_id: group.id.clone(),
            slot_index: 0,
            iso_year: year,
            iso_week: week,
            shift: 0,
            person_id: Some(people[who].id.clone()),
            source: AssignmentSource::RoundRobin,
            actor_id: None,
            previous_person_id: None,
        })
        .unwrap();
    }
    st.weekly_plan_event_ids.insert(PLAN.into(), (year, week));
    st.reminder_messages.insert(
        REMINDER.into(),
        ReminderMessage {
            iso_year: year,
            iso_week: week,
            note: ReminderNote::StartsToday,
            turns: vec![(group.id.clone(), 0)],
            rendered: String::new(),
            sent_on: None,
        },
    );
    st.greeted_users = [ALICE, BOB, ADMIN].map(str::to_owned).into();
    // a help board, and the taps the bot's registers know as carried out
    st.help_boards.insert(BOARD.into());
    st.help_taps.insert("$board-before".into());
    st.trade_taps.insert("$sos-before".into());
    (st, group)
}

const CONFIG: &str = r#"
[matrix]
homeserver = "https://matrix.example.org"
user_id = "@bot:example.org"
access_token = "test"
device_id = "TEST"

[security]
admin_users = ["@admin:example.org"]

[schedule]
room_id = "!house:example.org"
interval_weeks = 1
materialize_weeks = 4
"#;

/// The bot in the cleaning room, Alice's private chat, another room and the admin's direct
/// chat, receiving as `main` does. Alice and the bot are in the cleaning room as the server
/// says; Bob is not asked about anywhere.
async fn cleaning_bot() -> Bench {
    cleaning_bot_with(|inbound| inbound).await
}

/// [`cleaning_bot`] with 👀 while it works, after `after` (`mxbot_common::working`).
async fn cleaning_bot_working(after: std::time::Duration) -> Bench {
    bench(|inbound| inbound, Some(after)).await
}

/// [`cleaning_bot`], its pipeline started through `first` (a clock in the past, say).
async fn cleaning_bot_with(first: impl FnOnce(InboundBuilder) -> InboundBuilder) -> Bench {
    bench(first, None).await
}

/// [`cleaning_bot_with`], 👀 while it works after `working` (none: switched off).
async fn bench(
    first: impl FnOnce(InboundBuilder) -> InboundBuilder,
    working: Option<std::time::Duration>,
) -> Bench {
    let server = Homeserver::new().await;
    let dir = tempfile::tempdir().unwrap();
    let bot = server
        .start_bot(
            dir.path(),
            &security(
                "admin_users = [\"@admin:example.org\"]\nallowed_rooms = \"all\"\n[admin_dm]\nrequire_encryption = false",
            ),
        )
        .await
        .unwrap();
    for joined in [HOUSE, CHAT, OTHER] {
        server.join(&bot, room(joined)).await;
    }
    sync_timeline(
        server.server(),
        &bot.client,
        room(CHAT),
        vec![events(room(CHAT), user(BOT_USER))
            .room_encryption()
            .event_id(eid("$encryption"))
            .into_raw_sync()],
    )
    .await;
    server.admin_dm(&bot, room(ADMIN_DM), user(ADMIN)).await;
    server.accept_sends().await;
    private_chat(&server, CHAT, ALICE).await;
    in_the_house(&server, ALICE).await;
    in_the_house(&server, BOT_USER).await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path_regex(r"/state/m\.room\.member/"))
        .respond_with(
            wiremock::ResponseTemplate::new(404)
                .set_body_json(json!({"errcode": "M_NOT_FOUND", "error": "no member"})),
        )
        .with_priority(6)
        .mount(server.server().server())
        .await;
    // The cleaning room's members, as the paper's check asks for them.
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/_matrix/client/v3/rooms/{HOUSE}/state"
        )))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!([
            {"type": "m.room.member", "state_key": ALICE, "sender": ALICE,
             "content": {"membership": "join"}, "event_id": "$m-alice", "origin_server_ts": 0},
        ])))
        .mount(server.server().server())
        .await;

    let config: Config = toml::from_str(CONFIG).unwrap();
    let (st, group) = plan();
    let state_path = dir.path().join("state.json");
    let ctx = BotContext {
        operations: Arc::new(Mutex::new(())),
        state: Arc::new(Mutex::new(st)),
        state_path,
        config: Arc::new(config),
        admin_users: HashSet::from([OwnedUserId::try_from(ADMIN).unwrap()]).into(),
        room_id: OwnedRoomId::try_from(HOUSE).unwrap(),
        directory: Default::default(),
        logins: Default::default(),
        acting: None,
        live: Default::default(),
        privacy: bot.privacy(),
        zone: mxbot_common::clock::Zone::UTC,
        working: match working {
            Some(after) => mxbot_common::working::Working::open_after(
                dir.path().join("working.json"),
                true,
                after,
            )
            .await
            .unwrap(),
            None => mxbot_common::working::Working::off(),
        },
    };
    crate::tracked::open(&ctx, &bot.client, fast_outbox(dir.path()))
        .await
        .unwrap();
    let inbound = first(crate::inbound(&bot, &ctx).await)
        .start()
        .await
        .unwrap();
    // the reactions read back at the start are in
    inbound.settled().await;
    Bench {
        server,
        bot,
        ctx,
        inbound,
        group,
        looked: StdMutex::new(0),
        _dir: dir,
    }
}

/// The live messages' outbox in `store`, one try a round and no pause (the tests' homeserver
/// answers at once or is away).
fn fast_outbox(
    store: &std::path::Path,
) -> mxbot_common::outbox::Outbox<mxbot_common::outbox::json::JsonStore> {
    crate::tracked::outbox(store)
        .unwrap()
        .with_policy(mxbot_common::outbox::Policy {
            retry: mxbot_common::send::Retry::default().attempts(1),
            backoff: std::time::Duration::ZERO,
            ..mxbot_common::outbox::Policy::default()
        })
}

/// [`cleaning_bot`] whose ledger was made `hours` ago, stopped then: not started again.
async fn started_hours_ago(hours: u64) -> Bench {
    let b = cleaning_bot_with(|inbound| {
        inbound.clock(move || {
            std::time::SystemTime::now() - std::time::Duration::from_secs(hours * 3600)
        })
    })
    .await;
    b.sends().await;
    b
}

/// [`cleaning_bot`] running for `hours` (its ledger made then): a recovery reads back what
/// was sent since.
async fn running_for_hours(hours: u64) -> Bench {
    let mut b = started_hours_ago(hours).await;
    b.restart().await;
    b
}

impl Bench {
    /// `events` in `room`, one sync, handled.
    async fn deliver(&self, room_id: &str, events: Vec<Raw<AnySyncTimelineEvent>>) {
        deliver(
            self.server.server(),
            &self.bot.client,
            &self.inbound,
            room(room_id),
            events,
        )
        .await;
    }

    /// What the bot sent since the last look.
    async fn sent(&self) -> Vec<Sent> {
        let all = self.server.sent().await;
        let mut looked = self.looked.lock().unwrap();
        let new = all[*looked..].to_vec();
        *looked = all.len();
        new
    }

    /// [`Self::sent`], one line each.
    async fn sends(&self) -> Vec<String> {
        self.sent().await.iter().map(describe).collect()
    }

    /// A gap in `room_id`'s sync: what the bot reads back is handled.
    async fn after_gap(&self, room_id: &str) {
        deliver_after_gap(
            self.server.server(),
            &self.bot.client,
            &self.inbound,
            room(room_id),
            "before-the-gap",
            vec![],
        )
        .await;
    }

    /// The process ends and starts again over the same store and ledger (the real clock), and
    /// the same outbox of the live messages.
    async fn restart(&mut self) {
        self.inbound.abort();
        self.ctx.live = Default::default();
        crate::tracked::open(&self.ctx, &self.bot.client, fast_outbox(self._dir.path()))
            .await
            .unwrap();
        self.inbound = crate::inbound(&self.bot, &self.ctx)
            .await
            .start()
            .await
            .unwrap();
        self.inbound.settled().await;
    }

    /// The server lists `reactions` as the reactions on `target`, the next time it is asked.
    async fn lists(&self, target: &str, reactions: Vec<Raw<AnyTimelineEvent>>) {
        self.server
            .server()
            .mock_room_relations()
            // the bot logs in with the test homeserver's token, not the SDK mock's default
            .expect_any_access_token()
            .match_target_event(eid(target))
            .ok(RoomRelationsResponseTemplate::default().events(reactions))
            .mock_once()
            .mount()
            .await;
    }

    async fn state(&self) -> State {
        self.ctx.state.lock().await.clone()
    }

    /// Whether this week's turn of the group is done.
    async fn done(&self) -> bool {
        let (year, week) = state::current_iso_week();
        self.state()
            .await
            .is_turn_slot_done(&self.group, 0, Turn::new(year, week, 0))
    }

    /// Who has this week's turn of the group.
    async fn holder(&self) -> String {
        let (year, week) = state::current_iso_week();
        let st = self.state().await;
        st.slot_assignee(&self.group, 0, Turn::new(year, week, 0))
            .and_then(|p| p.matrix_id.clone())
            .unwrap_or_default()
    }

    /// How often the bot asked the server for a picture.
    async fn downloads(&self) -> usize {
        self.server.requests_to("/download/").await.len()
    }
}

/// Reaction `id` of `sender` with `key` on `target` in the cleaning room, sent `minutes` ago,
/// as the server lists it (`/relations`).
fn listed(id: &str, sender: &str, target: &str, key: &str, minutes: u64) -> Raw<AnyTimelineEvent> {
    events(room(HOUSE), user(sender))
        .server_ts(minutes_ago(minutes))
        .reaction(eid(target), key)
        .event_id(eid(id))
        .into_raw_timeline()
}

fn count(sent: &[String], prefix: &str) -> usize {
    sent.iter().filter(|s| s.starts_with(prefix)).count()
}

#[tokio::test]
async fn which_commands_are_run_where_and_how_often() {
    let b = cleaning_bot().await;
    let help = crate::commands::help_text();
    // the plain body: without the markdown
    let help_first = help.lines().next().unwrap().replace("**", "");

    // a command in the cleaning room: answered there, as a reply
    b.deliver(HOUSE, vec![text("$help", ALICE, "!help")]).await;
    let sent = b.sent().await;
    assert_eq!(
        sent.len(),
        1,
        "{:?}",
        sent.iter().map(describe).collect::<Vec<_>>()
    );
    assert_eq!(describe(&sent[0]), format!("house say {help_first}"));
    assert_eq!(sent[0].in_reply_to(), Some("$help"));

    // the same message again: nothing
    b.deliver(HOUSE, vec![text("$help", ALICE, "!help")]).await;
    assert_eq!(b.sends().await, Vec::<String>::new());

    // two `!` lines in one message: one answer with both
    b.deliver(HOUSE, vec![text("$two", ALICE, "Hello!\n!help\n  !groups")])
        .await;
    let sent = b.sent().await;
    assert_eq!(
        sent.len(),
        1,
        "{:?}",
        sent.iter().map(describe).collect::<Vec<_>>()
    );
    let body = sent[0].body();
    assert!(body.starts_with(&help_first), "{body}");
    assert!(body.contains("\n\n"), "{body}");
    assert!(body.len() > help.len(), "{body}");
    {
        let st = b.state().await;
        assert!(st.processed_commands.contains("$two:0"));
        assert!(st.processed_commands.contains("$two:1"));
        assert!(!st.processed_commands.contains("$two:2"));
    }

    // in a thread: answered in the thread
    b.deliver(
        HOUSE,
        vec![message(
            "$in-thread",
            ALICE,
            json!({"msgtype": "m.text", "body": "!help",
                   "m.relates_to": {"rel_type": "m.thread", "event_id": "$root"}}),
        )],
    )
    .await;
    let sent = b.sent().await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].rel_type(), Some("m.thread"));
    assert_eq!(sent[0].relates_to(), Some("$root"));

    // two days old: answered (the bot has no age limit)
    b.deliver(HOUSE, vec![old_text("$old", ALICE, "!help", 2 * 24 * 60)])
        .await;
    assert_eq!(b.sends().await, [format!("house say {help_first}")]);

    // nothing for: its own command, an edit to a command, a notice, text without a command,
    // a command in another room
    b.deliver(
        HOUSE,
        vec![
            text("$own", BOT_USER, "!help"),
            message(
                "$edit",
                ALICE,
                json!({"msgtype": "m.text", "body": "* !groups",
                       "m.new_content": {"msgtype": "m.text", "body": "!groups"},
                       "m.relates_to": {"rel_type": "m.replace", "event_id": "$help"}}),
            ),
            message(
                "$notice",
                ALICE,
                json!({"msgtype": "m.notice", "body": "!help"}),
            ),
            text("$chat", ALICE, "Who has the kitchen this week?"),
        ],
    )
    .await;
    b.deliver(OTHER, vec![text("$elsewhere", ALICE, "!help")])
        .await;
    assert_eq!(b.sends().await, Vec::<String>::new());

    // Alice's private chat: answered there (sent encrypted); in the clear into the encrypted
    // chat counts. Bob there: nothing.
    b.deliver(CHAT, vec![text("$private", ALICE, "!help")])
        .await;
    assert_eq!(b.sends().await, ["alice-chat m.room.encrypted"]);
    b.deliver(CHAT, vec![text("$not-bobs", BOB, "!help")]).await;
    assert_eq!(b.sends().await, Vec::<String>::new());

    // the admin's direct chat: the console answers its own, the bot the rest; Bob there gets
    // nothing
    b.deliver(ADMIN_DM, vec![text("$console", ADMIN, "!admin status")])
        .await;
    let sent = b.sends().await;
    assert_eq!(count(&sent, "admin-dm say "), 1, "{sent:?}");
    assert_eq!(sent.len(), 1, "{sent:?}");
    b.deliver(ADMIN_DM, vec![text("$admin-help", ADMIN, "!help")])
        .await;
    assert_eq!(b.sends().await, [format!("admin-dm say {help_first}")]);
    b.deliver(ADMIN_DM, vec![text("$bob-there", BOB, "!help")])
        .await;
    assert_eq!(b.sends().await, Vec::<String>::new());
}

/// From the admin's direct chat (the admin is not in the cleaning room): their `!` lines are
/// their commands, answered there; the rest counts only as in any private chat.
#[tokio::test]
async fn from_the_admins_chat_only_their_commands_count() {
    let b = cleaning_bot().await;
    b.sent().await;
    let downloads = b.downloads().await;
    b.deliver(
        ADMIN_DM,
        vec![
            text("$dm-text", ADMIN, "Who has the kitchen this week?"),
            reaction("$dm-tick", ADMIN, REMINDER, "✅"),
            reaction("$dm-board", ADMIN, BOARD, "📅"),
            image("$dm-photo", ADMIN),
            // a picture whose caption starts with `!`
            message(
                "$dm-bang-photo",
                ADMIN,
                json!({"msgtype": "m.image", "body": "!plan.jpg", "url": "mxc://example.org/sheet",
                       "info": {"mimetype": "image/jpeg", "size": 1000}}),
            ),
        ],
    )
    .await;
    assert_eq!(b.sends().await, Vec::<String>::new());
    assert_eq!(b.downloads().await, downloads);
    assert!(!b.done().await);
    // their commands: answered there, the console's by the console
    let help_first = crate::commands::help_text()
        .lines()
        .next()
        .unwrap()
        .replace("**", "");
    b.deliver(ADMIN_DM, vec![text("$dm-help", ADMIN, "!help")])
        .await;
    assert_eq!(b.sends().await, [format!("admin-dm say {help_first}")]);
    // a message that does not start with `!` is not theirs as admin: as in any private chat
    b.deliver(ADMIN_DM, vec![text("$dm-later-help", ADMIN, "Hi\n!help")])
        .await;
    assert_eq!(b.sends().await, Vec::<String>::new());
    b.deliver(ADMIN_DM, vec![text("$dm-console", ADMIN, "!admin status")])
        .await;
    let sent = b.sends().await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].starts_with("admin-dm say 🤖"), "{sent:?}");
}

#[tokio::test]
async fn a_tick_on_a_reminder_counts_and_taking_it_back_undoes_it() {
    let b = cleaning_bot().await;

    // Bob has no turn this week: told so, under the reminder
    b.deliver(HOUSE, vec![reaction("$bob-tick", BOB, REMINDER, "✅")])
        .await;
    let sent = b.sent().await;
    assert_eq!(
        sent.len(),
        1,
        "{:?}",
        sent.iter().map(describe).collect::<Vec<_>>()
    );
    assert_eq!(
        sent[0].body(),
        "bob 🤷 You have no open turn this week, nothing to mark." // the mention by name
    );
    assert_eq!(sent[0].in_reply_to(), Some(REMINDER));

    // Alice's ✅, taken back by a redaction naming it in its content
    b.deliver(HOUSE, vec![reaction("$tick-1", ALICE, REMINDER, "✅")])
        .await;
    assert!(b.done().await);
    b.deliver(HOUSE, vec![redaction("$undo-1", ALICE, "$tick-1", false)])
        .await;
    assert!(!b.done().await);

    // … and by one naming it in the event (older room versions)
    b.deliver(HOUSE, vec![reaction("$tick-2", ALICE, PLAN, "✅")])
        .await;
    assert!(b.done().await);
    b.deliver(HOUSE, vec![redaction("$undo-2", ALICE, "$tick-2", true)])
        .await;
    assert!(!b.done().await);

    // the bot's own redaction of a ✅ is no undo
    b.deliver(HOUSE, vec![reaction("$tick-3", ALICE, REMINDER, "✅")])
        .await;
    assert!(b.done().await);
    b.sent().await;
    b.deliver(HOUSE, vec![redaction("$bots", BOT_USER, "$tick-3", false)])
        .await;
    assert!(b.done().await);

    // the same ✅ again, a ✅ taken back already, and the ✅ of a reaction in another room:
    // nothing
    b.deliver(
        HOUSE,
        vec![
            reaction("$tick-3", ALICE, REMINDER, "✅"),
            reaction("$tick-1", ALICE, REMINDER, "✅"),
        ],
    )
    .await;
    b.deliver(OTHER, vec![reaction("$bob-elsewhere", BOB, REMINDER, "✅")])
        .await;
    assert_eq!(b.sends().await, Vec::<String>::new());
    assert!(b.done().await);
    assert_eq!(b.state().await.reaction_dones.len(), 1);
}

#[tokio::test]
async fn a_turn_is_handed_over_by_reactions() {
    let b = cleaning_bot().await;
    assert_eq!(b.holder().await, ALICE);

    // Alice's 🆘 on the reminder: a request
    b.deliver(HOUSE, vec![reaction("$sos", ALICE, REMINDER, "🆘")])
        .await;
    let requests: Vec<String> = b.state().await.help_requests.keys().cloned().collect();
    assert_eq!(requests.len(), 1);
    let request = requests[0].clone();
    b.sent().await;

    // the same 🆘 again: nothing (no "you already asked")
    b.deliver(HOUSE, vec![reaction("$sos", ALICE, REMINDER, "🆘")])
        .await;
    assert_eq!(b.sends().await, Vec::<String>::new());
    assert_eq!(b.state().await.help_requests.len(), 1);

    // Bob's 🙋 on it: the question whether he takes it over
    b.deliver(HOUSE, vec![reaction("$take", BOB, &request, "🙋")])
        .await;
    let cards: Vec<String> = b.state().await.confirm_cards.keys().cloned().collect();
    assert_eq!(cards.len(), 1);
    assert_eq!(b.holder().await, ALICE);

    // in another room his ✅ on it does nothing; in the cleaning room it goes through
    b.deliver(
        OTHER,
        vec![reaction("$yes-elsewhere", BOB, &cards[0], "✅")],
    )
    .await;
    assert_eq!(b.holder().await, ALICE);
    b.deliver(HOUSE, vec![reaction("$yes", BOB, &cards[0], "✅")])
        .await;
    assert_eq!(b.holder().await, BOB);
}

#[tokio::test]
async fn pictures_for_the_paper_and_joins() {
    let b = cleaning_bot().await;

    // a picture in the cleaning room is fetched for the paper; elsewhere not
    b.deliver(HOUSE, vec![image("$photo", ALICE)]).await;
    assert_eq!(b.downloads().await, 1);
    b.deliver(OTHER, vec![image("$photo-elsewhere", ALICE)])
        .await;
    assert_eq!(b.downloads().await, 1);
    b.sent().await;

    // a join: welcomed with a group selector; a profile change (joined before): nothing
    let selectors_of = |st: &State, who: &str| {
        st.group_selectors
            .values()
            .filter(|s| s.user_id == who)
            .count()
    };
    b.deliver(HOUSE, vec![joins("$carol", CAROL, None)]).await;
    let sent = b.sends().await;
    assert!(count(&sent, "house say ") >= 1, "{sent:?}");
    assert_eq!(selectors_of(&b.state().await, CAROL), 1);
    b.deliver(HOUSE, vec![joins("$dave", DAVE, Some("join"))])
        .await;
    assert_eq!(selectors_of(&b.state().await, DAVE), 0);
    assert_eq!(b.sends().await, Vec::<String>::new());
    // a join in another room: nothing
    b.deliver(OTHER, vec![joins("$dave-elsewhere", DAVE, None)])
        .await;
    assert_eq!(selectors_of(&b.state().await, DAVE), 0);
    assert_eq!(b.sends().await, Vec::<String>::new());
}

#[tokio::test]
async fn a_tap_the_bots_registers_know_is_not_carried_out_again() {
    let b = cleaning_bot().await;

    // a 🆘 and a help board tap carried out before: nothing
    b.deliver(
        HOUSE,
        vec![
            reaction("$sos-before", ALICE, REMINDER, "🆘"),
            reaction("$board-before", ALICE, BOARD, "📅"),
        ],
    )
    .await;
    assert_eq!(b.sends().await, Vec::<String>::new());
    assert!(b.state().await.help_requests.is_empty());

    // a new tap on the board: carried out
    b.deliver(HOUSE, vec![reaction("$board-new", ALICE, BOARD, "📅")])
        .await;
    let sent = b.sends().await;
    assert_eq!(
        sent.first().map(String::as_str),
        Some("house say 📅 Your next turns · alice"),
        "{sent:?}"
    );
}

#[tokio::test]
async fn a_tick_the_server_sends_twice_is_answered_once() {
    let b = cleaning_bot().await;
    b.deliver(HOUSE, vec![reaction("$bob-tick", BOB, REMINDER, "✅")])
        .await;
    b.deliver(HOUSE, vec![reaction("$bob-tick", BOB, REMINDER, "✅")])
        .await;
    assert_eq!(
        b.sends().await,
        ["house say bob 🤷 You have no open turn this week, nothing to mark."]
    );
}

#[tokio::test]
async fn ticks_in_a_gap_of_the_sync_count_once() {
    let b = running_for_hours(1).await;
    let ticks = || {
        vec![
            listed("$bob-tick", BOB, REMINDER, "✅", 2),
            listed("$alice-tick", ALICE, REMINDER, "✅", 5),
        ]
    };

    // a gap in the cleaning room with Alice's ✅ on this week's reminder in it, and Bob's (he
    // has no turn this week): her turn is done, he is told he has nothing open
    b.lists(REMINDER, ticks()).await;
    b.after_gap(HOUSE).await;
    assert!(b.done().await);
    let sent = b.sends().await;
    assert_eq!(count(&sent, "house say bob 🤷"), 1, "{sent:?}");

    // the same two live, and in a second gap: nothing more
    b.deliver(
        HOUSE,
        vec![
            reaction("$alice-tick", ALICE, REMINDER, "✅"),
            reaction("$bob-tick", BOB, REMINDER, "✅"),
        ],
    )
    .await;
    b.lists(REMINDER, ticks()).await;
    b.after_gap(HOUSE).await;
    assert_eq!(b.sends().await, Vec::<String>::new());
    assert_eq!(b.state().await.reaction_dones.len(), 1);
}

#[tokio::test]
async fn a_tick_given_while_the_bot_was_down_counts_unless_older_than_its_ledger() {
    // the ledger's first start two hours ago; then the bot was down for an hour
    let mut b = started_hours_ago(2).await;
    b.lists(
        REMINDER,
        vec![
            listed("$alice-tick", ALICE, REMINDER, "✅", 60),
            listed("$bob-before", BOB, REMINDER, "✅", 180),
        ],
    )
    .await;
    b.restart().await;
    // Alice's ✅ an hour old counts (no age limit); Bob's from before the ledger is not read
    // back (it would be answered)
    assert!(b.done().await);
    let sent = b.sends().await;
    assert_eq!(count(&sent, "house say bob"), 0, "{sent:?}");
    assert_eq!(b.state().await.reaction_dones.len(), 1);
}

#[tokio::test]
async fn a_give_away_and_a_board_tap_in_a_gap_are_carried_out() {
    let b = running_for_hours(1).await;
    b.lists(REMINDER, vec![listed("$sos", ALICE, REMINDER, "🆘", 3)])
        .await;
    b.lists(BOARD, vec![listed("$board-tap", ALICE, BOARD, "📅", 1)])
        .await;
    b.after_gap(HOUSE).await;
    let st = b.state().await;
    assert_eq!(st.help_requests.len(), 1);
    assert_eq!(
        st.help_requests.values().next().unwrap().trigger.as_deref(),
        Some("$sos")
    );
    let sent = b.sends().await;
    assert!(
        sent.iter()
            .any(|s| s == "house say 📅 Your next turns · alice"),
        "{sent:?}"
    );
}

#[tokio::test]
async fn only_messages_that_still_wait_for_taps_are_read_back() {
    let (mut st, group) = plan();
    let (year, week) = state::current_iso_week();
    let today = state::today();
    // an old plan and reminder, three weeks ago
    let old = state::add_weeks(year, week, -3);
    st.weekly_plan_event_ids.insert("$old-plan".into(), old);
    st.reminder_messages.insert(
        "$old-reminder".into(),
        ReminderMessage {
            iso_year: old.0,
            iso_week: old.1,
            note: ReminderNote::StillOpen,
            turns: vec![(group.id.clone(), 0)],
            rendered: String::new(),
            sent_on: None,
        },
    );
    // Alice's request for this week's turn, open; one withdrawn
    let duty = crate::commands::Duty {
        group: group.clone(),
        slot_index: 0,
        turn: Turn::new(year, week, 0),
    };
    st.help_requests.insert(
        "$open".into(),
        crate::trades::new_request(&duty, ALICE, None),
    );
    let mut withdrawn = crate::trades::new_request(&duty, ALICE, None);
    withdrawn.status = state::HelpStatus::Withdrawn;
    st.help_requests.insert("$withdrawn".into(), withdrawn);
    // a group selector in Alice's private chat
    st.group_selectors.insert(
        "$selector".into(),
        state::GroupSelector {
            user_id: ALICE.into(),
            room_id: CHAT.into(),
            group_ids: vec![group.id.clone()],
            ..Default::default()
        },
    );
    // the live messages that take taps, and the other messages that wait for them
    let ids = |room_id: &str| -> Vec<String> {
        let mut ids: Vec<String> = crate::tracked::shown_in(&st, room(HOUSE), (year, week), today)
            .into_iter()
            .filter(|shown| shown.taps && shown.room == room(room_id))
            .map(|shown| shown.event.to_string())
            .chain(
                crate::reactions::awaited(&st, room(HOUSE), room(room_id), (year, week))
                    .iter()
                    .map(ToString::to_string),
            )
            .collect();
        ids.sort();
        ids.dedup();
        ids
    };
    assert_eq!(ids(HOUSE), [BOARD, "$open", PLAN, REMINDER]);
    assert_eq!(ids(CHAT), ["$selector"]);
    assert_eq!(ids(OTHER), Vec::<String>::new());
}

/// Two years of weekly plans: `shown` lists the plans the bot may still edit (from last week
/// on; an older one while a ✅ on it still marks an open turn, or while a ✅ on it can be taken
/// back), not the others; how long it takes is printed (`--nocapture`).
#[test]
fn shown_lists_the_plans_the_bot_may_still_edit() {
    let (mut st, group) = plan();
    let (year, week) = state::current_iso_week();
    let alice = st.persons[0].id.clone();
    for back in 1..=104 {
        let (y, w) = state::add_weeks(year, week, -back);
        st.apply_event(DomainEvent::SlotAssigned {
            group_id: group.id.clone(),
            slot_index: 0,
            iso_year: y,
            iso_week: w,
            shift: 0,
            person_id: Some(alice.clone()),
            source: AssignmentSource::RoundRobin,
            actor_id: None,
            previous_person_id: None,
        })
        .unwrap();
        // 30 weeks ago Alice did not tick her turn
        if back != 30 {
            st.apply_event(DomainEvent::CleaningCompleted {
                completed_on: None,
                group_id: group.id.clone(),
                slot_id: None,
                person_id: alice.clone(),
                responsible_person_ids: vec![alice.clone()],
                iso_year: y,
                iso_week: w,
                shift: 0,
            })
            .unwrap();
        }
        st.weekly_plan_canonical
            .insert(format!("{y}-W{w:02}"), format!("$plan-{back}"));
    }
    // her ✅ of 50 weeks ago can be taken back
    let old = state::add_weeks(year, week, -50);
    st.reaction_dones.insert(
        "$old-tick".into(),
        state::ReactionDone {
            group_id: group.id.clone(),
            completed_by_id: alice.clone(),
            iso_year: old.0,
            iso_week: old.1,
            marked: vec![],
        },
    );
    let started = std::time::Instant::now();
    let shown = crate::tracked::shown_in(&st, room(HOUSE), (year, week), state::today());
    let took = started.elapsed();
    eprintln!("shown: {} live messages in {took:?}", shown.len());
    let mut plans: Vec<String> = shown
        .iter()
        .filter(|shown| shown.id.starts_with("plan:"))
        .map(|shown| shown.event.to_string())
        .collect();
    plans.sort();
    assert_eq!(plans, ["$plan-1", "$plan-30", "$plan-50"]);
}

/// A ✅ on the plan of a week long over: where Alice's turn is still open it marks it and the
/// plan is edited (a live message still); where all is done it is answered as before
/// (nothing to mark), and nothing is edited.
#[tokio::test]
async fn a_tick_on_a_plan_long_over_marks_an_open_turn_and_is_answered_as_before_otherwise() {
    let b = cleaning_bot().await;
    let (year, week) = state::current_iso_week();
    let (open, closed) = (
        state::add_weeks(year, week, -30),
        state::add_weeks(year, week, -40),
    );
    {
        let mut st = b.ctx.state.lock().await;
        let alice = st.person_by_matrix_id(ALICE).unwrap().id.clone();
        for ((y, w), plan) in [(open, "$open-plan"), (closed, "$closed-plan")] {
            st.apply_event(DomainEvent::SlotAssigned {
                group_id: b.group.id.clone(),
                slot_index: 0,
                iso_year: y,
                iso_week: w,
                shift: 0,
                person_id: Some(alice.clone()),
                source: AssignmentSource::RoundRobin,
                actor_id: None,
                previous_person_id: None,
            })
            .unwrap();
            st.weekly_plan_event_ids.insert(plan.into(), (y, w));
            st.weekly_plan_canonical
                .insert(format!("{y}-W{w:02}"), plan.into());
        }
        st.apply_event(DomainEvent::CleaningCompleted {
            completed_on: None,
            group_id: b.group.id.clone(),
            slot_id: None,
            person_id: alice.clone(),
            responsible_person_ids: vec![alice],
            iso_year: closed.0,
            iso_week: closed.1,
            shift: 0,
        })
        .unwrap();
    }
    b.sends().await;

    b.deliver(
        HOUSE,
        vec![reaction("$tick-closed", ALICE, "$closed-plan", "✅")],
    )
    .await;
    let sent = b.sent().await;
    assert_eq!(
        sent.iter()
            .map(|s| (describe(s), s.in_reply_to().unwrap_or_default().to_owned()))
            .collect::<Vec<_>>(),
        [(
            "house say alice 🤷 You have no open turn this week, nothing to mark.".to_owned(),
            "$closed-plan".to_owned()
        )]
    );

    b.deliver(
        HOUSE,
        vec![reaction("$tick-open", ALICE, "$open-plan", "✅")],
    )
    .await;
    let st = b.state().await;
    assert!(st.is_turn_slot_done(&b.group, 0, Turn::new(open.0, open.1, 0)));
    drop(st);
    let edits: Vec<String> = b
        .sent()
        .await
        .iter()
        .filter(|s| s.rel_type() == Some("m.replace"))
        .map(|s| s.relates_to().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(edits, ["$open-plan"]);
}

// ── A tap handed over twice ───────────────────────────────────────────────────
//
// The pipeline hands an event over again at the next start when the process ended after its
// handler acted and before the ledger marked it done (`Origin::Resumed`). A second hand-over of
// the same tap must do nothing more: no second answer or menu (what the bot sends again goes
// out under the first one's transaction, which the homeserver answers with the event it has),
// no second change of the plan.

/// Answers each send and redaction with an event ID made from its transaction ID, as a
/// homeserver answers a transaction it has seen with the event it made then.
struct ByTransaction;

impl wiremock::Respond for ByTransaction {
    fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
        let txn = request.url.path().rsplit('/').next().unwrap_or_default();
        wiremock::ResponseTemplate::new(200)
            .set_body_json(json!({"event_id": format!("$tx-{txn}")}))
    }
}

impl Bench {
    /// From now on the server answers a send repeated under its transaction ID with the event
    /// it made the first time.
    async fn sends_by_transaction(&self) {
        for path in [r"/send/[^/]+/[^/]+$", r"/redact/[^/]+/[^/]+$"] {
            wiremock::Mock::given(wiremock::matchers::method("PUT"))
                .and(wiremock::matchers::path_regex(path))
                .respond_with(ByTransaction)
                .with_priority(1)
                .mount(self.server.server().server())
                .await;
        }
    }

    /// The bot's transactions so far (room and transaction ID), each once: what the server
    /// keeps of its sends.
    async fn transactions(&self) -> Vec<String> {
        let mut seen = Vec::new();
        for request in self
            .server
            .server()
            .server()
            .received_requests()
            .await
            .unwrap_or_default()
        {
            let path = request.url.path();
            if request.method.as_str() != "PUT"
                || !(path.contains("/send/") || path.contains("/redact/"))
            {
                continue;
            }
            let rooms = path.find("/rooms/").map_or(path, |i| &path[i + 7..]);
            let room = rooms.split('/').next().unwrap_or_default();
            let txn = path.rsplit('/').next().unwrap_or_default();
            let key = format!("{room} {txn}");
            if !seen.contains(&key) {
                seen.push(key);
            }
        }
        seen
    }

    /// Tap `id` (`sender`'s `key` on `target` in `room_id`) handed to the bot's handler, as at
    /// a start after a crash: `Origin::Resumed`.
    async fn hand_over(&self, room_id: &str, id: &str, sender: &str, target: &str, key: &str) {
        let event = mxbot_common::dispatch::Event {
            room: self.bot.client.get_room(room(room_id)).unwrap(),
            event_id: eid(id),
            sender: OwnedUserId::try_from(sender).unwrap(),
            sent_at: MilliSecondsSinceUnixEpoch::now(),
            encryption: None,
            origin: mxbot_common::dispatch::Origin::Resumed,
            console: false,
            raw: reaction(id, sender, target, key),
        };
        let tap = mxbot_common::dispatch::Reaction {
            target: eid(target),
            key: key.to_owned(),
        };
        crate::on_reaction(&self.ctx, event, tap).await;
    }

    /// `sender`'s redaction `id` of `target` handed to the bot's handler twice (as
    /// [`Self::twice`]): the second time neither sends nor changes anything.
    async fn undo_twice(&self, id: &str, sender: &str, target: &str) {
        let event = mxbot_common::dispatch::Event {
            room: self.bot.client.get_room(room(HOUSE)).unwrap(),
            event_id: eid(id),
            sender: OwnedUserId::try_from(sender).unwrap(),
            sent_at: MilliSecondsSinceUnixEpoch::now(),
            encryption: None,
            origin: mxbot_common::dispatch::Origin::Resumed,
            console: false,
            raw: redaction(id, sender, target, false),
        };
        let undo = mxbot_common::dispatch::Redaction {
            target: Some(eid(target)),
            reason: None,
        };
        crate::on_redaction(&self.ctx, event.clone(), undo.clone()).await;
        let (transactions, st) = (self.transactions().await, self.plan_state().await);
        crate::on_redaction(&self.ctx, event, undo).await;
        assert_eq!(self.transactions().await, transactions, "{id}: sent again");
        assert!(
            self.plan_state().await == st,
            "{id}: the state changed again"
        );
    }

    /// The state as saved, without when it was saved.
    async fn plan_state(&self) -> Value {
        let mut st = serde_json::to_value(self.state().await).unwrap();
        st.as_object_mut().unwrap().remove("last_modified");
        st
    }

    /// [`Self::hand_over`] twice: the second time must neither send nor change anything. What
    /// the first sent, one line each.
    async fn twice(
        &self,
        room_id: &str,
        id: &str,
        sender: &str,
        target: &str,
        key: &str,
    ) -> Vec<String> {
        self.sent().await;
        self.hand_over(room_id, id, sender, target, key).await;
        let first = self.sends().await;
        let (transactions, st) = (self.transactions().await, self.plan_state().await);
        self.hand_over(room_id, id, sender, target, key).await;
        let again = self.transactions().await;
        assert_eq!(
            &again[..],
            &transactions[..],
            "{id} {key}: sent again, after {first:?}"
        );
        assert!(
            self.plan_state().await == st,
            "{id} {key}: the state changed again"
        );
        first
    }
}

/// The open request Alice's 🆘 made (its event ID).
async fn alices_request(b: &Bench) -> String {
    let st = b.state().await;
    let ids: Vec<&String> = st.help_requests.keys().collect();
    assert_eq!(ids.len(), 1, "{ids:?}");
    ids[0].clone()
}

#[tokio::test]
async fn a_tick_or_a_photo_answer_handed_over_twice_counts_once() {
    let b = cleaning_bot().await;
    b.sends_by_transaction().await;

    // Bob's ✅ (no turn of his): told once
    let first = b.twice(HOUSE, "$bob-tick", BOB, REMINDER, "✅").await;
    assert_eq!(
        first,
        ["house say bob 🤷 You have no open turn this week, nothing to mark."]
    );

    // Alice's ✅ on the plan: done, once
    b.twice(HOUSE, "$alice-tick", ALICE, PLAN, "✅").await;
    assert!(b.done().await);
    assert_eq!(b.state().await.reaction_dones.len(), 1);

    // ❌ on a photo's preview: answered once
    b.ctx.state.lock().await.paper_scans.insert(
        "$preview".into(),
        crate::paper::Proposal {
            document: "doc".into(),
            page: 0,
            user: ALICE.into(),
            room: HOUSE.into(),
            source_event: "$photo".into(),
            changes: Vec::new(),
            created: chrono::Utc::now(),
            result: None,
        },
    );
    let first = b.twice(HOUSE, "$cancel", ALICE, "$preview", "❌").await;
    assert_eq!(count(&first, "house say "), 1, "{first:?}");
    assert!(b.state().await.paper_scans["$preview"].result.is_some());
}

#[tokio::test]
async fn a_give_away_handed_over_twice_asks_once() {
    let b = cleaning_bot().await;
    b.sends_by_transaction().await;

    // Alice's 🆘 on the reminder: one request, no "you already asked"
    b.twice(HOUSE, "$sos", ALICE, REMINDER, "🆘").await;
    let request = alices_request(&b).await;

    // her own 🙋 on it: told once that it is hers
    let first = b.twice(HOUSE, "$own-take", ALICE, &request, "🙋").await;
    assert_eq!(count(&first, "house say alice 🙃"), 1, "{first:?}");

    // Bob's 🙋: one question; his ✅ on it: the turn is his, once
    b.twice(HOUSE, "$take", BOB, &request, "🙋").await;
    let card: String = b.state().await.confirm_cards.keys().next().unwrap().clone();
    b.twice(HOUSE, "$yes", BOB, &card, "✅").await;
    assert_eq!(b.holder().await, BOB);

    // Bob's ↩️: too late, the turn has started; told once
    let first = b.twice(HOUSE, "$back", BOB, &request, "↩️").await;
    assert_eq!(first, ["house say bob ⌛ Too late, it has started."]);
    assert_eq!(b.holder().await, BOB);
}

#[tokio::test]
async fn a_swap_question_whose_turn_changed_is_not_confirmed_by_its_tap_handed_over_again() {
    let b = cleaning_bot().await;
    b.sends_by_transaction().await;

    // Alice asks for a swap (🔄 on the plan): one request
    b.twice(HOUSE, "$swap", ALICE, PLAN, "🔄").await;
    let request = alices_request(&b).await;
    // Bob's 🔄 on it: a question showing the turn he gives, which then changed
    b.twice(HOUSE, "$offer", BOB, &request, "🔄").await;
    let card: String = {
        let mut st = b.ctx.state.lock().await;
        let (id, card) = st.confirm_cards.iter_mut().next().unwrap();
        card.give = None;
        id.clone()
    };
    // his ✅: the question says it changed; the same ✅ again is no confirmation
    b.twice(HOUSE, "$yes", BOB, &card, "✅").await;
    let st = b.state().await;
    assert!(st.confirm_cards[&card].note.is_some());
    assert_eq!(st.help_requests[&request].status, state::HelpStatus::Open);
    assert_eq!(b.holder().await, ALICE);

    // Alice's ↩️: withdrawn, once
    b.twice(HOUSE, "$withdraw", ALICE, &request, "↩️").await;
    assert_eq!(
        b.state().await.help_requests[&request].status,
        state::HelpStatus::Withdrawn
    );
}

#[tokio::test]
async fn a_menu_or_board_tap_handed_over_twice_posts_once() {
    let b = cleaning_bot().await;
    b.sends_by_transaction().await;
    let menus = |st: &State, who: &str| -> Vec<String> {
        st.turn_menus
            .iter()
            .filter(|(_, m)| m.user_id == who)
            .map(|(id, _)| id.clone())
            .collect()
    };

    // 📅 on the help board: one menu of Alice's turns
    let first = b.twice(HOUSE, "$board-next", ALICE, BOARD, "📅").await;
    assert_eq!(
        count(&first, "house say 📅 Your next turns"),
        1,
        "{first:?}"
    );
    let menu = menus(&b.state().await, ALICE);
    assert_eq!(menu.len(), 1);
    // 📋: the plan, once
    let first = b.twice(HOUSE, "$board-plan", ALICE, BOARD, "📋").await;
    assert_eq!(count(&first, "house say alice"), 1, "{first:?}");

    // on the menu: 1️⃣ picks her turn, 🆘 asks the room, each once; the menu keeps saying so
    b.twice(HOUSE, "$pick", ALICE, &menu[0], "1️⃣").await;
    b.twice(HOUSE, "$ask", ALICE, &menu[0], "🆘").await;
    alices_request(&b).await;
    let feedback = b.state().await.turn_menus[&menu[0]].feedback.clone();
    assert!(
        feedback
            .as_deref()
            .is_some_and(|f| f.starts_with("🆘 Asked")),
        "{feedback:?}"
    );

    // Bob's 🙋 on the plan: one menu of turns to take over, under the plan
    b.twice(HOUSE, "$take-menu", BOB, PLAN, "🙋").await;
    let take = menus(&b.state().await, BOB);
    assert_eq!(take.len(), 1);
    // 1️⃣ and ✅ there: Alice's turn is his, once (the menu goes)
    b.twice(HOUSE, "$take-pick", BOB, &take[0], "1️⃣").await;
    b.twice(HOUSE, "$take-yes", BOB, &take[0], "✅").await;
    assert_eq!(b.holder().await, BOB);
}

#[tokio::test]
async fn a_selector_tap_an_early_swap_undo_or_an_undo_handed_over_twice_counts_once() {
    let b = cleaning_bot().await;
    b.sends_by_transaction().await;
    let (year, week) = state::current_iso_week();
    let next = state::add_weeks(year, week, 1);
    let mut kitchen = CleaningGroup::new("Kitchen");
    kitchen.rhythm.every_weeks = Some(1);
    {
        let mut st = b.ctx.state.lock().await;
        st.cleaning_groups.push(kitchen.clone());
        st.group_selectors.insert(
            "$selector".into(),
            state::GroupSelector {
                user_id: ALICE.into(),
                room_id: HOUSE.into(),
                group_ids: vec![kitchen.id.clone()],
                ..Default::default()
            },
        );
        // Bob cleaned early: Alice was moved to his turn next week (by hand here)
        let (alice, bob) = (st.persons[0].id.clone(), st.persons[1].id.clone());
        st.early_swaps.insert(
            "$early".into(),
            state::EarlySwap {
                trade: state::Trade {
                    changes: vec![state::Reassignment {
                        group_id: b.group.id.clone(),
                        slot_index: 0,
                        iso_year: next.0,
                        iso_week: next.1,
                        shift: 0,
                        from: Some(alice),
                        from_source: AssignmentSource::RoundRobin,
                        to: Some(bob),
                        cleaned: false,
                    }],
                    undone: false,
                },
                cleaner: BOB.into(),
                moved: vec![ALICE.into()],
                reaction_id: None,
                rendered: String::new(),
            },
        );
    }

    // 1️⃣ on her selector: she joins the kitchen, once
    b.twice(HOUSE, "$tap", ALICE, "$selector", "1️⃣").await;
    let st = b.state().await;
    assert!(st.is_member(&kitchen.id, &st.persons[0].id));
    assert_eq!(st.group_selectors["$selector"].taps.len(), 1);

    // ↩️ on the early swap: swapped back, once
    b.twice(HOUSE, "$early-back", BOB, "$early", "↩️").await;
    assert!(b.state().await.early_swaps["$early"].trade.undone);

    // taken back, each twice: Alice's 🆘 is withdrawn once, her ✅ undone once, her selector
    // tap undone once (she leaves the kitchen again)
    b.deliver(HOUSE, vec![reaction("$sos", ALICE, REMINDER, "🆘")])
        .await;
    let request = alices_request(&b).await;
    b.undo_twice("$undo-sos", ALICE, "$sos").await;
    assert_eq!(
        b.state().await.help_requests[&request].status,
        state::HelpStatus::Withdrawn
    );
    b.deliver(HOUSE, vec![reaction("$tick", ALICE, PLAN, "✅")])
        .await;
    assert!(b.done().await);
    b.undo_twice("$undo-tick", ALICE, "$tick").await;
    assert!(!b.done().await);
    b.undo_twice("$undo-tap", ALICE, "$tap").await;
    let st = b.state().await;
    assert!(!st.is_member(&kitchen.id, &st.persons[0].id));
}

#[tokio::test]
async fn a_board_tap_is_taken_away_where_the_bot_may_redact() {
    let b = cleaning_bot().await;
    b.sends_by_transaction().await;

    // Without the room's power levels (and its creation, which they need) in the bot's store,
    // the bot does not know it may redact: the tap stays.
    b.deliver(HOUSE, vec![reaction("$plan-1", ALICE, BOARD, "📋")])
        .await;
    let sent = b.sends().await;
    assert_eq!(count(&sent, "house redact"), 0, "{sent:?}");

    // The room as made, and the bot's power to redact what others sent
    b.deliver(
        HOUSE,
        vec![
            raw(
                json!({"type": "m.room.create", "state_key": "", "sender": ADMIN,
                       "event_id": "$create",
                       "content": {"creator": ADMIN, "room_version": "10"}}),
            ),
            raw(
                json!({"type": "m.room.power_levels", "state_key": "", "sender": ADMIN,
                       "event_id": "$power",
                       "content": {"users": {ADMIN: 100, BOT_USER: 50}, "redact": 50}}),
            ),
        ],
    )
    .await;
    b.deliver(HOUSE, vec![reaction("$plan-2", ALICE, BOARD, "📋")])
        .await;
    let sent = b.sends().await;
    assert_eq!(count(&sent, "house say alice"), 1, "{sent:?}");
    assert_eq!(count(&sent, "house redact $plan-2"), 1, "{sent:?}");

    // handed over again: taken away under the same transaction
    let before = b.transactions().await;
    b.hand_over(HOUSE, "$plan-2", ALICE, BOARD, "📋").await;
    assert_eq!(b.transactions().await, before);
}

#[tokio::test]
async fn consume_tap_takes_a_tap_away_only_with_the_power_to_redact() {
    let b = cleaning_bot().await;
    b.sends_by_transaction().await;
    let house = b.bot.client.get_room(room(HOUSE)).unwrap();
    let power = |id: &str, bot_level: i64| {
        raw(
            json!({"type": "m.room.power_levels", "state_key": "", "sender": ADMIN,
                   "event_id": id,
                   "content": {"users": {ADMIN: 100, BOT_USER: bot_level}, "redact": 50}}),
        )
    };
    let create = raw(
        json!({"type": "m.room.create", "state_key": "", "sender": ADMIN, "event_id": "$create",
               "content": {"creator": ADMIN, "room_version": "10"}}),
    );

    // power levels known, but the bot below `redact`: the tap stays
    b.deliver(HOUSE, vec![create, power("$low", 0)]).await;
    crate::onboarding::consume_tap(&house, &eid("$tap")).await;
    assert_eq!(b.sends().await, Vec::<String>::new());

    // the bot at `redact`: taken away, once
    b.deliver(HOUSE, vec![power("$high", 50)]).await;
    crate::onboarding::consume_tap(&house, &eid("$tap")).await;
    assert_eq!(b.sends().await, ["house redact $tap"]);

    // asked again for the same tap (handed over again): the same transaction
    let before = b.transactions().await;
    crate::onboarding::consume_tap(&house, &eid("$tap")).await;
    assert_eq!(b.transactions().await, before);
    // another tap: a transaction of its own
    crate::onboarding::consume_tap(&house, &eid("$other")).await;
    assert_eq!(b.transactions().await.len(), before.len() + 1);
}

#[tokio::test]
async fn the_other_board_buttons_and_a_photo_tick_handed_over_twice_do_it_once() {
    let b = cleaning_bot().await;
    b.sends_by_transaction().await;

    // 👥 her groups, 🙋 turns to take over, 💬 a private chat: each once
    for (id, key) in [
        ("$board-groups", "👥"),
        ("$board-take", "🙋"),
        ("$board-chat", "💬"),
    ] {
        let first = b.twice(HOUSE, id, ALICE, BOARD, key).await;
        assert!(!first.is_empty(), "{key}: nothing done");
    }

    // 📄 the plan as PDF: sent once. The second hand-over renders it again and keeps that
    // document's mapping for scans too, though the server hands back the file sent first:
    // an unused entry in `paper_documents`, nothing else.
    let without_documents = |mut st: Value| {
        st.as_object_mut().unwrap().remove("paper_documents");
        st
    };
    b.sent().await;
    b.hand_over(HOUSE, "$board-pdf", ALICE, BOARD, "📄").await;
    let first = b.sends().await;
    assert_eq!(count(&first, "house m.room.message"), 0, "{first:?}");
    assert_eq!(first.len(), 1, "{first:?}");
    let (transactions, st) = (b.transactions().await, b.plan_state().await);
    b.hand_over(HOUSE, "$board-pdf", ALICE, BOARD, "📄").await;
    assert_eq!(b.transactions().await, transactions, "📄: sent again");
    assert!(without_documents(b.plan_state().await) == without_documents(st));
    assert_eq!(b.state().await.paper_documents.len(), 2);

    // ✅ on a photo's preview: applied and answered once
    b.ctx.state.lock().await.paper_scans.insert(
        "$preview".into(),
        crate::paper::Proposal {
            document: "doc".into(),
            page: 0,
            user: ALICE.into(),
            room: HOUSE.into(),
            source_event: "$photo".into(),
            changes: Vec::new(),
            created: chrono::Utc::now(),
            result: None,
        },
    );
    let first = b.twice(HOUSE, "$apply", ALICE, "$preview", "✅").await;
    assert_eq!(count(&first, "house say * 📷"), 1, "{first:?}");
    assert!(b.state().await.paper_scans["$preview"].result.is_some());
}

#[tokio::test]
async fn a_give_away_on_the_plan_with_two_turns_handed_over_twice_posts_one_menu() {
    let b = cleaning_bot().await;
    b.sends_by_transaction().await;
    // Alice also has this week's kitchen turn: 🆘 on the plan asks which one
    {
        let mut st = b.ctx.state.lock().await;
        let alice = st.persons[0].id.clone();
        let mut kitchen = CleaningGroup::new("Kitchen");
        kitchen.rhythm.every_weeks = Some(1);
        kitchen.member_ids = vec![alice.clone()];
        st.cleaning_groups.push(kitchen.clone());
        let (year, week) = state::current_iso_week();
        st.apply_event(DomainEvent::SlotAssigned {
            group_id: kitchen.id.clone(),
            slot_index: 0,
            iso_year: year,
            iso_week: week,
            shift: 0,
            person_id: Some(alice),
            source: AssignmentSource::RoundRobin,
            actor_id: None,
            previous_person_id: None,
        })
        .unwrap();
    }
    let first = b.twice(HOUSE, "$sos-plan", ALICE, PLAN, "🆘").await;
    let st = b.state().await;
    assert!(st.help_requests.is_empty(), "{:?}", st.help_requests);
    let menus: Vec<_> = st
        .turn_menus
        .values()
        .filter(|m| m.user_id == ALICE)
        .collect();
    assert_eq!(menus.len(), 1, "{first:?}");
    assert_eq!(count(&first, "house say "), 1, "{first:?}");
}

// ── Live messages: the plan, reminders, selectors, menus, the help board ─────────────────
//
// What the bot's messages that it edits in place do, starting from `state.json` as the image
// before left it: an edit of the same event (no new post, no buttons again) only when what it
// shows changes, notifying whom it did; after a restart the same. And how the plan, a board
// and a menu are posted with their buttons, and what the start-up check does with the plan.

/// `sent` as an edit: its target, its `m.mentions` and those of its new content.
fn edit_of(sent: &Sent) -> (String, Value, Value) {
    assert_eq!(sent.rel_type(), Some("m.replace"), "{sent:?}");
    (
        sent.relates_to().unwrap_or_default().to_owned(),
        sent.content["m.mentions"].clone(),
        sent.content["m.new_content"]["m.mentions"].clone(),
    )
}

/// The reactions among `sent`, as `target key`.
fn buttons_of(sent: &[Sent]) -> Vec<String> {
    sent.iter()
        .filter(|s| s.event_type == "m.reaction")
        .map(|s| {
            format!(
                "{} {}",
                s.relates_to().unwrap_or_default(),
                s.key().unwrap_or_default()
            )
        })
        .collect()
}

impl Bench {
    fn house(&self) -> mxbot_common::matrix_sdk::Room {
        self.bot.client.get_room(room(HOUSE)).unwrap()
    }

    /// This week's plan as the image before left it: `PLAN`, with the text it shows.
    async fn plan_as_left(&self) {
        let mut st = self.ctx.state.lock().await;
        let (year, week) = state::current_iso_week();
        let groups = crate::scheduler::plan_groups(&st, year, week);
        let text = crate::scheduler::render_weekly_plan(&st, year, week, &groups).text;
        let week_key = format!("{year}-W{week:02}");
        st.weekly_plan_canonical
            .insert(week_key.clone(), PLAN.into());
        st.weekly_plan_rendered.insert(week_key, text);
        drop(st);
        self.reminder_as_left().await;
    }

    /// `REMINDER` as the image before left it: with the text it shows.
    async fn reminder_as_left(&self) {
        let mut st = self.ctx.state.lock().await;
        let (year, week) = state::current_iso_week();
        let link = st
            .weekly_plan_canonical
            .get(&format!("{year}-W{week:02}"))
            .map(|plan| crate::scheduler::permalink(HOUSE, plan, Some("example.org")));
        let turns = st.reminder_messages[REMINDER].turns.clone();
        let (text, _) = crate::scheduler::reminder_text(
            &st,
            ReminderNote::StartsToday,
            (year, week),
            &turns,
            link.as_deref(),
            None,
        )
        .unwrap();
        st.reminder_messages.get_mut(REMINDER).unwrap().rendered = text;
    }

    /// The plan (and the week's reminders and menus) brought up to date, as after a change.
    async fn refresh_plan(&self) {
        let (year, week) = state::current_iso_week();
        crate::scheduler::refresh_pinned_plan(&self.ctx, &self.house(), year, week).await;
    }

    /// The message this week's plan is to show now, as the bot sends it.
    async fn plan_content(&self) -> Value {
        let (year, week) = state::current_iso_week();
        let plan = {
            let st = self.ctx.state.lock().await;
            let groups = crate::scheduler::plan_groups(&st, year, week);
            crate::scheduler::render_weekly_plan(&st, year, week, &groups)
        };
        crate::scheduler::mention_message(&self.ctx, &plan.text, &plan.mxids, &self.house())
            .await
            .to_json(None)
    }

    /// The server shows `content` for the plan `PLAN` (`None`: it is not there).
    async fn serves_plan(&self, content: Option<Value>) {
        let response = match content {
            Some(content) => wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "type": "m.room.message", "event_id": PLAN, "sender": BOT_USER,
                "room_id": HOUSE, "origin_server_ts": minutes_ago(60), "content": content,
            })),
            None => wiremock::ResponseTemplate::new(404)
                .set_body_json(json!({"errcode": "M_NOT_FOUND", "error": "gone"})),
        };
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/_matrix/client/v3/rooms/{HOUSE}/event/{PLAN}"
            )))
            .respond_with(response)
            .mount(self.server.server().server())
            .await;
    }

    /// Carol, a resident new to the plan, holds this week's turn of a new group, Kitchen.
    async fn carol_in_the_kitchen(&self) {
        let mut st = self.ctx.state.lock().await;
        let carol = Person::new_matrix(CAROL);
        let mut kitchen = CleaningGroup::new("Kitchen");
        kitchen.member_ids = vec![carol.id.clone()];
        st.persons.push(carol.clone());
        st.cleaning_groups.push(kitchen.clone());
        let (year, week) = state::current_iso_week();
        st.apply_event(DomainEvent::SlotAssigned {
            group_id: kitchen.id.clone(),
            slot_index: 0,
            iso_year: year,
            iso_week: week,
            shift: 0,
            person_id: Some(carol.id.clone()),
            source: AssignmentSource::RoundRobin,
            actor_id: None,
            previous_person_id: None,
        })
        .unwrap();
    }
}

#[tokio::test]
async fn the_plan_is_edited_in_place_when_it_changes_and_notifies_only_who_is_new() {
    let mut b = cleaning_bot().await;
    b.plan_as_left().await;
    b.sends().await;

    // nothing changed: no edit, also after a restart
    b.refresh_plan().await;
    b.restart().await;
    b.refresh_plan().await;
    assert_eq!(b.sends().await, Vec::<String>::new());

    // Alice's ✅ on the plan: the week's reminder, then the plan, edited, ping nobody new
    b.deliver(HOUSE, vec![reaction("$alice-done", ALICE, PLAN, "✅")])
        .await;
    let sent = b.sent().await;
    assert_eq!(
        sent.len(),
        2,
        "{:?}",
        sent.iter().map(describe).collect::<Vec<_>>()
    );
    assert_eq!(
        edit_of(&sent[0]),
        (REMINDER.to_owned(), json!({}), json!({}))
    );
    assert_eq!(
        edit_of(&sent[1]),
        (
            PLAN.to_owned(),
            json!({}),
            json!({"user_ids": [ALICE, BOB]})
        )
    );
    let shown = sent[1].content["m.new_content"]["body"].as_str().unwrap();
    assert!(shown.contains("✨ All done"), "{shown}");

    // Carol new on it: pinged by the edit, nobody else
    b.carol_in_the_kitchen().await;
    b.refresh_plan().await;
    let sent = b.sent().await;
    assert_eq!(
        sent.len(),
        1,
        "{:?}",
        sent.iter().map(describe).collect::<Vec<_>>()
    );
    assert_eq!(
        edit_of(&sent[0]),
        (
            PLAN.to_owned(),
            json!({"user_ids": [CAROL]}),
            json!({"user_ids": [ALICE, BOB, CAROL]})
        )
    );

    // after a restart: the same message, nothing again
    b.restart().await;
    b.refresh_plan().await;
    assert_eq!(b.sends().await, Vec::<String>::new());
    let st = b.state().await;
    let (year, week) = state::current_iso_week();
    assert_eq!(
        st.weekly_plan_canonical[&format!("{year}-W{week:02}")],
        PLAN
    );
}

#[tokio::test]
async fn a_reminder_is_edited_in_place_when_it_changes_and_notifies_nobody() {
    let mut b = cleaning_bot().await;
    b.reminder_as_left().await;
    b.sends().await;
    b.refresh_plan().await;
    assert_eq!(b.sends().await, Vec::<String>::new());

    // Alice's ✅: the reminder says so, pinging nobody
    b.deliver(HOUSE, vec![reaction("$alice-done", ALICE, REMINDER, "✅")])
        .await;
    let sent = b.sent().await;
    assert_eq!(
        sent.len(),
        1,
        "{:?}",
        sent.iter().map(describe).collect::<Vec<_>>()
    );
    assert_eq!(
        edit_of(&sent[0]),
        (REMINDER.to_owned(), json!({}), json!({}))
    );
    let shown = sent[0].content["m.new_content"]["body"].as_str().unwrap();
    assert!(shown.starts_with("✨ All done. Thanks!"), "{shown}");

    // a restart: nothing; taking it back: the reminder as it was
    b.restart().await;
    b.refresh_plan().await;
    assert_eq!(b.sends().await, Vec::<String>::new());
    b.deliver(HOUSE, vec![redaction("$undo", ALICE, "$alice-done", false)])
        .await;
    let sent = b.sent().await;
    assert_eq!(
        sent.len(),
        1,
        "{:?}",
        sent.iter().map(describe).collect::<Vec<_>>()
    );
    assert_eq!(
        edit_of(&sent[0]),
        (REMINDER.to_owned(), json!({}), json!({}))
    );
}

#[tokio::test]
async fn a_group_selector_is_edited_in_place_by_a_tap_and_notifies_nobody() {
    let mut b = cleaning_bot().await;
    b.plan_as_left().await;
    {
        let mut st = b.ctx.state.lock().await;
        let mut selector = crate::onboarding::new_selector(&st, ALICE, false);
        selector.room_id = HOUSE.into();
        selector.rendered = crate::onboarding::selector_text(&st, &selector);
        st.group_selectors.insert("$selector".into(), selector);
    }
    b.sends().await;
    crate::onboarding::refresh_all_selectors(&b.ctx, &b.bot.client).await;
    b.restart().await;
    crate::onboarding::refresh_all_selectors(&b.ctx, &b.bot.client).await;
    assert_eq!(b.sends().await, Vec::<String>::new());

    // Alice taps 1️⃣ (she is in Floor, with a turn): asked to confirm, in the selector
    b.deliver(HOUSE, vec![reaction("$one", ALICE, "$selector", "1️⃣")])
        .await;
    let sent = b.sent().await;
    assert_eq!(
        sent.len(),
        1,
        "{:?}",
        sent.iter().map(describe).collect::<Vec<_>>()
    );
    assert_eq!(
        edit_of(&sent[0]),
        ("$selector".to_owned(), json!({}), json!({}))
    );
    let rendered = b.state().await.group_selectors["$selector"]
        .rendered
        .clone();
    assert_eq!(
        sent[0].content["m.new_content"]["body"].as_str(),
        Some(
            crate::format::message(&rendered).to_json(None)["body"]
                .as_str()
                .unwrap()
        )
    );

    // after a restart: nothing
    b.restart().await;
    crate::onboarding::refresh_all_selectors(&b.ctx, &b.bot.client).await;
    assert_eq!(b.sends().await, Vec::<String>::new());
}

#[tokio::test]
async fn a_turn_menu_is_edited_in_place_and_a_replaced_one_says_so() {
    let mut b = cleaning_bot().await;
    b.plan_as_left().await;
    {
        let mut st = b.ctx.state.lock().await;
        let mut menu = crate::turn_menu::new_menu(&st, ALICE, HOUSE, 3).unwrap();
        menu.rendered = crate::turn_menu::menu_text(&st, &menu, true, state::today());
        st.turn_menus.insert("$menu".into(), menu);
    }
    b.sends().await;
    crate::turn_menu::refresh_all(&b.ctx, &b.bot.client).await;
    b.restart().await;
    crate::turn_menu::refresh_all(&b.ctx, &b.bot.client).await;
    assert_eq!(b.sends().await, Vec::<String>::new());

    // Alice picks 1️⃣: the menu, edited, pings nobody
    b.deliver(HOUSE, vec![reaction("$pick", ALICE, "$menu", "1️⃣")])
        .await;
    let sent = b.sent().await;
    assert_eq!(
        sent.len(),
        1,
        "{:?}",
        sent.iter().map(describe).collect::<Vec<_>>()
    );
    assert_eq!(
        edit_of(&sent[0]),
        ("$menu".to_owned(), json!({}), json!({}))
    );
    b.restart().await;
    crate::turn_menu::refresh_all(&b.ctx, &b.bot.client).await;
    assert_eq!(b.sends().await, Vec::<String>::new());

    // !next: a new menu with its buttons; the old one says it was replaced
    b.deliver(HOUSE, vec![text("$next", ALICE, "!next")]).await;
    let sent = b.sent().await;
    let lines: Vec<String> = sent.iter().map(describe).collect();
    let menu = b
        .state()
        .await
        .turn_menus
        .keys()
        .find(|id| *id != "$menu")
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        count(&lines, "house say 📅 Your next turns"),
        1,
        "{lines:?}"
    );
    let turns = b.state().await.turn_menus[&menu].turns.len();
    let keys: Vec<String> = crate::onboarding::NUMBERS[..turns]
        .iter()
        .chain(&[crate::trades::SWAP, crate::trades::ASK])
        .map(|key| format!("{menu} {key}"))
        .collect();
    assert_eq!(buttons_of(&sent), keys, "{lines:?}");
    let retired: Vec<&Sent> = sent
        .iter()
        .filter(|s| s.rel_type() == Some("m.replace"))
        .collect();
    assert_eq!(retired.len(), 1, "{lines:?}");
    assert_eq!(
        edit_of(retired[0]),
        ("$menu".to_owned(), json!({}), json!({}))
    );
    assert_eq!(
        retired[0].content["m.new_content"]["body"],
        "⌛ Replaced by a newer menu."
    );
    assert!(!b.state().await.turn_menus.contains_key("$menu"));
}

#[tokio::test]
async fn a_help_board_is_posted_with_its_buttons_and_never_edited() {
    let b = cleaning_bot().await;
    b.sends().await;
    b.deliver(HOUSE, vec![text("$post", ADMIN, "!help post")])
        .await;
    let sent = b.sent().await;
    let lines: Vec<String> = sent.iter().map(describe).collect();
    let boards: Vec<String> = b
        .state()
        .await
        .help_boards
        .iter()
        .filter(|id| *id != BOARD)
        .cloned()
        .collect();
    assert_eq!(boards.len(), 1, "{lines:?}");
    let board = &boards[0];
    assert_eq!(count(&lines, "house say "), 1, "{lines:?}");
    assert!(sent[0].body().starts_with("🧹 Cleaning bot"), "{lines:?}");
    assert_eq!(sent[0].content["m.mentions"], json!({}));
    assert_eq!(
        buttons_of(&sent),
        crate::help_board::BUTTONS.map(|(emoji, _)| format!("{board} {emoji}")),
    );

    // a tap on it: an answer, the board as it is
    b.deliver(HOUSE, vec![reaction("$plan-tap", ALICE, board, "📋")])
        .await;
    let sent = b.sent().await;
    assert!(
        sent.iter().all(|s| s.rel_type() != Some("m.replace")),
        "{:?}",
        sent.iter().map(describe).collect::<Vec<_>>()
    );
    assert_eq!(
        count(
            &sent.iter().map(describe).collect::<Vec<_>>(),
            "house say alice"
        ),
        1
    );
}

#[tokio::test]
async fn the_start_up_check_leaves_the_plan_edits_it_or_posts_it_anew() {
    // as it should be: nothing
    let b = cleaning_bot().await;
    b.plan_as_left().await;
    b.serves_plan(Some(b.plan_content().await)).await;
    b.sends().await;
    crate::scheduler::reconcile_on_startup(&b.ctx, &b.bot.client).await;
    assert_eq!(b.sends().await, Vec::<String>::new());

    // showing something else: edited in place, pinging nobody it showed
    let b = cleaning_bot().await;
    b.plan_as_left().await;
    let mut stale = b.plan_content().await;
    stale["body"] = json!("🧹 an old plan");
    stale["formatted_body"] = json!("🧹 an old plan");
    b.serves_plan(Some(stale)).await;
    b.sends().await;
    crate::scheduler::reconcile_on_startup(&b.ctx, &b.bot.client).await;
    let sent = b.sent().await;
    assert_eq!(
        sent.len(),
        1,
        "{:?}",
        sent.iter().map(describe).collect::<Vec<_>>()
    );
    assert_eq!(
        edit_of(&sent[0]),
        (
            PLAN.to_owned(),
            json!({}),
            json!({"user_ids": [ALICE, BOB]})
        )
    );

    // gone: posted anew with its buttons and pinned
    let b = cleaning_bot().await;
    b.plan_as_left().await;
    b.serves_plan(None).await;
    b.sends().await;
    crate::scheduler::reconcile_on_startup(&b.ctx, &b.bot.client).await;
    let sent = b.sent().await;
    let lines: Vec<String> = sent.iter().map(describe).collect();
    assert_eq!(count(&lines, "house say 🧹"), 1, "{lines:?}");
    let (year, week) = state::current_iso_week();
    let plan = b.state().await.weekly_plan_canonical[&format!("{year}-W{week:02}")].clone();
    assert_ne!(plan, PLAN);
    assert_eq!(
        buttons_of(&sent),
        ["✅", "🆘", "🔄", "🙋"].map(|key| format!("{plan} {key}"))
    );
    assert_eq!(
        sent[0].content["m.mentions"],
        json!({"user_ids": [ALICE, BOB]})
    );
    assert!(!b
        .server
        .requests_to("m.room.pinned_events")
        .await
        .is_empty());
}

#[tokio::test]
async fn the_weekly_plan_is_posted_once_with_its_buttons_and_pinned() {
    let mut b = cleaning_bot().await;
    let config: Config = toml::from_str(&format!(
        "{CONFIG}reminder_time = \"00:00\"\nreminder_weekday = 0\nfinal_reminder_weekday = 6\n"
    ))
    .unwrap();
    b.ctx.config = Arc::new(config);
    {
        let mut st = b.ctx.state.lock().await;
        st.weekly_plan_event_ids.clear();
        st.reminder_messages.clear();
    }
    b.sends_by_transaction().await;
    b.sends().await;
    crate::scheduler::tick(&b.ctx, &b.bot.client).await.unwrap();
    let sent = b.sent().await;
    let lines: Vec<String> = sent.iter().map(describe).collect();
    assert_eq!(count(&lines, "house say 🧹"), 1, "{lines:?}");
    let (year, week) = state::current_iso_week();
    let plan = b.state().await.weekly_plan_canonical[&format!("{year}-W{week:02}")].clone();
    assert_eq!(plan, format!("$tx-weekly-{year}-{week}"));
    // only the plan's own buttons: on the final reminder's weekday that reminder is due too
    let plan_buttons: Vec<String> = buttons_of(&sent)
        .into_iter()
        .filter(|b| b.starts_with(&plan))
        .collect();
    assert_eq!(
        plan_buttons,
        ["✅", "🆘", "🔄", "🙋"].map(|key| format!("{plan} {key}"))
    );
    assert_eq!(
        sent[0].content["m.mentions"],
        json!({"user_ids": [ALICE, BOB]})
    );
    assert!(!b
        .server
        .requests_to("m.room.pinned_events")
        .await
        .is_empty());
    let transactions = b.transactions().await;

    // the next round: nothing again
    crate::scheduler::tick(&b.ctx, &b.bot.client).await.unwrap();
    b.restart().await;
    crate::scheduler::tick(&b.ctx, &b.bot.client).await.unwrap();
    assert_eq!(b.transactions().await, transactions);
}

impl Bench {
    /// From now on message sends get 503 while `away` says so.
    async fn away_for_messages(&self) -> mxbot_common::testing::Away {
        let away = mxbot_common::testing::Away::default();
        away.set(true);
        wiremock::Mock::given(wiremock::matchers::path_regex(r"/send/m\.room\.message/"))
            .respond_with(away.clone())
            .with_priority(1)
            .mount(self.server.server().server())
            .await;
        away
    }

    /// A round of the live messages' outbox (what `Live::run` does now and then).
    async fn live_round(&self) {
        self.ctx.live.get().unwrap().deliver().await.unwrap();
    }
}

/// A ✅ while the homeserver restarts: counted, and the plan shows it once the server is back,
/// also when the bot restarted meanwhile (before: the edit was lost after its tries).
#[tokio::test]
async fn a_tick_while_the_homeserver_is_away_shows_on_the_plan_once_it_is_back() {
    let mut b = cleaning_bot().await;
    b.plan_as_left().await;
    b.sends().await;
    let away = b.away_for_messages().await;
    b.deliver(HOUSE, vec![reaction("$alice-done", ALICE, PLAN, "✅")])
        .await;
    assert!(b.done().await);
    b.sends().await;

    b.restart().await;
    away.set(false);
    b.live_round().await;
    b.live_round().await;
    let sent = b.sent().await;
    let edits: Vec<String> = sent
        .iter()
        .filter(|s| s.rel_type() == Some("m.replace"))
        .map(|s| s.relates_to().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(
        edits,
        [REMINDER, PLAN],
        "{:?}",
        sent.iter().map(describe).collect::<Vec<_>>()
    );
    let (year, week) = state::current_iso_week();
    let st = b.state().await;
    assert!(st.weekly_plan_rendered[&format!("{year}-W{week:02}")].contains("✨ All done"));
    assert!(st.reminder_messages[REMINDER]
        .rendered
        .starts_with("✨ All done"));
}

/// An edit that waited for the homeserver while what the message is to show went back to what
/// it shows: after a restart nothing goes out (the bot told `live` what each message shows).
#[tokio::test]
async fn after_a_restart_a_waiting_edit_back_to_what_the_message_shows_is_not_sent() {
    let mut b = cleaning_bot().await;
    b.plan_as_left().await;
    b.sends().await;
    let away = b.away_for_messages().await;
    b.deliver(HOUSE, vec![reaction("$alice-done", ALICE, PLAN, "✅")])
        .await;
    b.deliver(HOUSE, vec![redaction("$undo", ALICE, "$alice-done", false)])
        .await;
    assert!(!b.done().await);
    b.sends().await;

    b.restart().await;
    away.set(false);
    b.live_round().await;
    b.live_round().await;
    let sent = b.sends().await;
    assert_eq!(sent, Vec::<String>::new());
}

/// A reminder sent again after a crash (the same transaction): its buttons are not added again.
#[tokio::test]
async fn a_reminder_sent_again_after_a_crash_gets_its_buttons_once() {
    let b = cleaning_bot().await;
    b.sends_by_transaction().await;
    let (year, week) = state::current_iso_week();
    let turns = vec![(b.group.id.clone(), 0)];
    let house = b.house();
    let send = || {
        crate::scheduler::send_reminder(
            &b.ctx,
            &house,
            ReminderNote::StillOpen,
            (year, week),
            turns.clone(),
            Some("reminder-test".to_owned()),
        )
    };
    let first = send().await.unwrap().event().unwrap();
    let sent = b.sent().await;
    assert_eq!(
        buttons_of(&sent),
        ["✅", "🆘"].map(|key| format!("{first} {key}"))
    );
    let transactions = b.transactions().await;
    let again = send().await.unwrap().event().unwrap();
    assert_eq!(again, first);
    assert_eq!(b.transactions().await, transactions);
}

/// A selector in a room the server does not say is the person's private chat: not edited, as
/// before every edit there (`private`); one in the cleaning room is.
#[tokio::test]
async fn a_selector_outside_a_private_chat_is_not_edited() {
    let b = cleaning_bot().await;
    b.plan_as_left().await;
    {
        let mut st = b.ctx.state.lock().await;
        for (event, room_id) in [("$elsewhere", OTHER), ("$here", HOUSE)] {
            let mut selector = crate::onboarding::new_selector(&st, ALICE, false);
            selector.room_id = room_id.into();
            selector.rendered = "an older text".into();
            st.group_selectors.insert(event.into(), selector);
        }
    }
    b.sends().await;
    crate::onboarding::refresh_all_selectors(&b.ctx, &b.bot.client).await;
    let sent = b.sent().await;
    let edited: Vec<String> = sent.iter().map(|s| edit_of(s).0).collect();
    assert_eq!(edited, ["$here"]);
    let st = b.state().await;
    assert_eq!(st.group_selectors["$elsewhere"].rendered, "an older text");
}

/// The weekly plan due while the homeserver is away: posted once it is back, also after a
/// restart, under its transaction ID, with its buttons (before: the next round tried again).
#[tokio::test]
async fn a_plan_due_while_the_homeserver_is_away_is_posted_once_it_is_back() {
    let mut b = cleaning_bot().await;
    let config: Config = toml::from_str(&format!(
        "{CONFIG}reminder_time = \"00:00\"\nreminder_weekday = 0\nfinal_reminder_weekday = 6\n"
    ))
    .unwrap();
    b.ctx.config = Arc::new(config);
    b.ctx.state.lock().await.weekly_plan_event_ids.clear();
    let away = b.away_for_messages().await;
    crate::scheduler::tick(&b.ctx, &b.bot.client).await.unwrap();
    let (year, week) = state::current_iso_week();
    let week_key = format!("{year}-W{week:02}");
    assert!(!b
        .state()
        .await
        .weekly_plan_canonical
        .contains_key(&week_key));
    b.sends().await;

    b.restart().await;
    away.set(false);
    b.live_round().await;
    b.live_round().await;
    let sent = b.sent().await;
    let lines: Vec<String> = sent.iter().map(describe).collect();
    assert_eq!(count(&lines, "house say 🧹"), 1, "{lines:?}");
    let plan = b.state().await.weekly_plan_canonical[&week_key].clone();
    assert_eq!(plan, format!("$ev-weekly-{year}-{week}"));
    // only the plan's own buttons: on the final reminder's weekday that reminder is due too
    let plan_buttons: Vec<String> = buttons_of(&sent)
        .into_iter()
        .filter(|b| b.starts_with(&plan))
        .collect();
    assert_eq!(
        plan_buttons,
        ["✅", "🆘", "🔄", "🙋"].map(|key| format!("{plan} {key}"))
    );
}

/// `!plan announce` twice while the homeserver is away: one plan once it is back (the second
/// is the post that waits, not one more). What the command runs, without its answer (which
/// would wait for the server through all its tries).
#[tokio::test]
async fn two_announcements_while_the_homeserver_is_away_post_one_plan() {
    let b = cleaning_bot().await;
    b.plan_as_left().await;
    let away = b.away_for_messages().await;
    let (year, week) = state::current_iso_week();
    for _ in 0..2 {
        let announced =
            crate::scheduler::announce_weekly_plan(&b.ctx, &b.house(), year, week).await;
        assert!(announced.is_err(), "{announced:?}");
    }
    b.sends().await;

    away.set(false);
    b.live_round().await;
    b.live_round().await;
    let sent = b.sent().await;
    let lines: Vec<String> = sent.iter().map(describe).collect();
    assert_eq!(count(&lines, "house say 🧹"), 1, "{lines:?}");
    let plan = b.state().await.weekly_plan_canonical[&format!("{year}-W{week:02}")].clone();
    assert_ne!(plan, PLAN);
    assert_eq!(
        buttons_of(&sent),
        ["✅", "🆘", "🔄", "🙋"].map(|key| format!("{plan} {key}"))
    );
}

// ── Live messages: requests, questions, early swaps, a photo's answer ─────────────────
//
// The swap messages (a 🆘 request, the question "take it over?", the note of an early swap) and
// the answer to a photo of a sheet: posted with their buttons, edited in place when what they
// show changes, notifying whom they did; after a restart the same, also from `state.json` as the
// image before left it (no new post, no buttons again).

/// The edits among `sent` of `target`: their new body's first line, the `m.mentions` outside and
/// those of the new content.
fn edits_to(sent: &[Sent], target: &str) -> Vec<(String, Value, Value)> {
    sent.iter()
        .filter(|s| s.rel_type() == Some("m.replace") && s.relates_to() == Some(target))
        .map(|s| {
            let new = &s.content["m.new_content"];
            (
                new["body"]
                    .as_str()
                    .unwrap_or_default()
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned(),
                s.content["m.mentions"].clone(),
                new["m.mentions"].clone(),
            )
        })
        .collect()
}

/// The messages among `sent` that are no edits or reactions.
fn posts_of(sent: &[Sent]) -> Vec<&Sent> {
    sent.iter()
        .filter(|s| s.event_type == "m.room.message" && s.rel_type() != Some("m.replace"))
        .collect()
}

/// Whether anything among `sent` is a reaction on `target`.
fn reacts_on(sent: &[Sent], target: &str) -> bool {
    sent.iter()
        .any(|s| s.event_type == "m.reaction" && s.relates_to() == Some(target))
}

fn mentions(users: &[&str]) -> Value {
    json!({ "user_ids": users })
}

/// Bob's 🆘 on the plan: a request for his turn next week, with its three buttons; Alice's 🙋 a
/// question to her (a reply, its ✅); her ✅ edits both (the request notifies only who it did not
/// before); her ↩️ edits the request back. A restart between any two of them changes nothing.
#[tokio::test]
async fn a_request_and_its_question_are_posted_with_their_buttons_and_edited_in_place() {
    let mut b = cleaning_bot().await;
    b.sends_by_transaction().await;
    b.sends().await;

    b.deliver(HOUSE, vec![reaction("$sos", BOB, PLAN, "🆘")])
        .await;
    let sent = b.sent().await;
    let request = {
        let st = b.state().await;
        let ids: Vec<&String> = st.help_requests.keys().collect();
        assert_eq!(ids.len(), 1, "{ids:?}");
        ids[0].clone()
    };
    let posts = posts_of(&sent);
    assert_eq!(posts.len(), 1, "{sent:?}");
    assert!(posts[0].first_line().starts_with("🆘 Who takes over? bob"));
    assert_eq!(posts[0].content["m.mentions"], mentions(&[ALICE]));
    assert_eq!(
        buttons_of(&sent),
        ["🙋", "🔄", "↩️"].map(|key| format!("{request} {key}"))
    );
    let st = b.state().await;
    assert_eq!(st.help_requests[&request].mentioned, [ALICE]);
    assert!(st.help_requests[&request]
        .rendered
        .starts_with("🆘 **Who takes over?**"));

    b.restart().await;
    assert_eq!(b.sends().await, Vec::<String>::new());

    b.deliver(HOUSE, vec![reaction("$take", ALICE, &request, "🙋")])
        .await;
    let sent = b.sent().await;
    let card: String = b.state().await.confirm_cards.keys().next().unwrap().clone();
    let posts = posts_of(&sent);
    assert_eq!(posts.len(), 1, "{sent:?}");
    assert_eq!(posts[0].in_reply_to(), Some(request.as_str()));
    assert!(posts[0].first_line().starts_with("🙋 alice, take over"));
    assert_eq!(posts[0].content["m.mentions"], json!({}));
    assert_eq!(buttons_of(&sent), [format!("{card} ✅")]);
    assert!(edits_to(&sent, &request).is_empty());

    b.restart().await;
    assert_eq!(b.sends().await, Vec::<String>::new());

    // her ✅: the request says it is sorted (notifying Bob, who it did not before), the question
    // says done (nobody); no buttons again, nothing posted
    b.deliver(HOUSE, vec![reaction("$yes", ALICE, &card, "✅")])
        .await;
    let sent = b.sent().await;
    let edits = edits_to(&sent, &request);
    assert_eq!(edits.len(), 1, "{sent:?}");
    assert!(
        edits[0].0.starts_with("✅ Sorted! alice does Floor ·"),
        "{edits:?}"
    );
    assert!(edits[0].0.ends_with("for bob. Thanks! 💛"), "{edits:?}");
    assert_eq!(
        (edits[0].1.clone(), edits[0].2.clone()),
        (mentions(&[BOB]), mentions(&[BOB]))
    );
    assert_eq!(
        edits_to(&sent, &card),
        [(
            "✅ Done. Thanks, alice! 💛".to_owned(),
            json!({}),
            json!({})
        )]
    );
    assert!(!reacts_on(&sent, &request) && !reacts_on(&sent, &card));
    assert!(posts_of(&sent).is_empty(), "{sent:?}");
    let st = b.state().await;
    assert!(st.help_requests[&request]
        .rendered
        .starts_with("✅ **Sorted!**"));
    assert_eq!(st.help_requests[&request].mentioned, [ALICE]);
    assert_eq!(
        st.confirm_cards[&card].rendered,
        "✅ Done. Thanks, [alice](https://matrix.to/#/@alice:example.org)! 💛"
    );

    b.restart().await;
    assert_eq!(b.sends().await, Vec::<String>::new());

    // her ↩️: the turn is Bob's again, his request open; the edit notifies nobody new (Alice
    // was mentioned when the request was posted), a reply tells Bob
    b.deliver(HOUSE, vec![reaction("$back", ALICE, &request, "↩️")])
        .await;
    let sent = b.sent().await;
    let edits = edits_to(&sent, &request);
    assert_eq!(edits.len(), 1, "{sent:?}");
    assert!(
        edits[0].0.starts_with("🆘 Who takes over? bob"),
        "{edits:?}"
    );
    assert_eq!(
        (edits[0].1.clone(), edits[0].2.clone()),
        (json!({}), mentions(&[ALICE]))
    );
    let posts = posts_of(&sent);
    assert_eq!(posts.len(), 1, "{sent:?}");
    assert!(posts[0]
        .first_line()
        .starts_with("bob ↩️ alice can't after all"));
    assert!(!reacts_on(&sent, &request));
    assert_eq!(
        b.state().await.help_requests[&request].status,
        state::HelpStatus::Open
    );

    // the same again: nothing
    b.restart().await;
    crate::trades::update_request(&b.ctx, &b.house(), &request).await;
    assert_eq!(b.sends().await, Vec::<String>::new());
}

/// Bob's request as the image before left it in `state.json` (under `$request`, its text and
/// mentions kept, its buttons on the server): after the update it is edited in place, its
/// buttons are not set again, nothing is posted anew.
#[tokio::test]
async fn a_request_the_image_before_left_is_edited_in_place_without_its_buttons_again() {
    let mut b = cleaning_bot().await;
    b.sends_by_transaction().await;
    b.deliver(HOUSE, vec![reaction("$sos", BOB, PLAN, "🆘")])
        .await;
    {
        let mut st = b.ctx.state.lock().await;
        let id = st.help_requests.keys().next().unwrap().clone();
        let request = st.help_requests.remove(&id).unwrap();
        st.help_requests.insert("$request".into(), request);
    }
    b.restart().await;
    b.sends().await;

    b.deliver(HOUSE, vec![reaction("$take", ALICE, "$request", "🙋")])
        .await;
    let card: String = b.state().await.confirm_cards.keys().next().unwrap().clone();
    b.deliver(HOUSE, vec![reaction("$yes", ALICE, &card, "✅")])
        .await;
    let sent = b.sent().await;
    let edits = edits_to(&sent, "$request");
    assert_eq!(edits.len(), 1, "{sent:?}");
    assert!(
        edits[0].0.starts_with("✅ Sorted! alice does Floor ·"),
        "{edits:?}"
    );
    assert_eq!(
        (edits[0].1.clone(), edits[0].2.clone()),
        (mentions(&[BOB]), mentions(&[BOB]))
    );
    assert!(!reacts_on(&sent, "$request"));
    // the question (a reply to it) and nothing else
    let posts = posts_of(&sent);
    assert_eq!(posts.len(), 1, "{sent:?}");
    assert_eq!(posts[0].in_reply_to(), Some("$request"));
    assert_eq!(b.holder_next_week().await, ALICE);
}

impl Bench {
    /// Who has next week's turn of the group.
    async fn holder_next_week(&self) -> String {
        let (year, week) = state::current_iso_week();
        let (year, week) = state::add_weeks(year, week, 1);
        let st = self.state().await;
        st.slot_assignee(&self.group, 0, Turn::new(year, week, 0))
            .and_then(|p| p.matrix_id.clone())
            .unwrap_or_default()
    }

    /// Bob cleaned Alice's turn of this week early, so she has his next week: in the plan, and
    /// the trade for the note of it.
    async fn bob_cleaned_early(&self) -> state::Trade {
        let (year, week) = state::current_iso_week();
        let next = state::add_weeks(year, week, 1);
        let mut st = self.ctx.state.lock().await;
        let (alice, bob) = (st.persons[0].id.clone(), st.persons[1].id.clone());
        let change =
            |(year, week): (i32, u32), from: &str, to: &str, cleaned: bool| state::Reassignment {
                group_id: self.group.id.clone(),
                slot_index: 0,
                iso_year: year,
                iso_week: week,
                shift: 0,
                from: Some(from.into()),
                from_source: AssignmentSource::RoundRobin,
                to: Some(to.into()),
                cleaned,
            };
        let trade = state::Trade {
            changes: vec![
                change((year, week), &alice, &bob, true),
                change(next, &bob, &alice, false),
            ],
            undone: false,
        };
        for c in &trade.changes {
            st.apply_event(DomainEvent::SlotAssigned {
                group_id: c.group_id.clone(),
                slot_index: 0,
                iso_year: c.iso_year,
                iso_week: c.iso_week,
                shift: 0,
                person_id: c.to.clone(),
                source: AssignmentSource::Swap,
                actor_id: None,
                previous_person_id: c.from.clone(),
            })
            .unwrap();
        }
        trade
    }
}

/// The note of an early swap: posted notifying who it moved, with ↩️; Bob's ↩️ after a restart
/// edits it in place, notifying nobody, its button not set again; a second ↩️ does nothing.
#[tokio::test]
async fn an_early_swap_is_posted_with_its_button_and_edited_in_place_when_swapped_back() {
    let mut b = cleaning_bot().await;
    b.sends_by_transaction().await;
    let trade = b.bob_cleaned_early().await;
    b.sends().await;
    let key = mxbot_common::send::SendKey::new("cleaning:test", "early");
    crate::trades::post_early_swap(
        &b.ctx,
        &b.house(),
        BOB,
        trade,
        Some("$bob-done".into()),
        &key,
    )
    .await;
    let sent = b.sent().await;
    let note = b.state().await.early_swaps.keys().next().unwrap().clone();
    let posts = posts_of(&sent);
    assert_eq!(posts.len(), 1, "{sent:?}");
    assert!(posts[0].first_line().starts_with("🔄 alice, bob cleaned"));
    assert_eq!(posts[0].content["m.mentions"], mentions(&[ALICE]));
    assert_eq!(buttons_of(&sent), [format!("{note} ↩️")]);
    assert!(b.state().await.early_swaps[&note]
        .rendered
        .ends_with("↩️ swaps back"));

    b.restart().await;
    assert_eq!(b.sends().await, Vec::<String>::new());

    b.deliver(HOUSE, vec![reaction("$undo", BOB, &note, "↩️")])
        .await;
    let sent = b.sent().await;
    let edits = edits_to(&sent, &note);
    assert_eq!(edits.len(), 1, "{sent:?}");
    assert!(
        edits[0].0.starts_with("↩️ Swapped back: alice keeps"),
        "{edits:?}"
    );
    assert_eq!(
        (edits[0].1.clone(), edits[0].2.clone()),
        (json!({}), json!({}))
    );
    assert!(!reacts_on(&sent, &note));
    assert!(posts_of(&sent).is_empty(), "{sent:?}");
    let st = b.state().await;
    assert!(st.early_swaps[&note].trade.undone);
    assert!(st.early_swaps[&note]
        .rendered
        .starts_with("↩️ Swapped back:"));
    assert_eq!(b.holder_next_week().await, BOB);

    b.restart().await;
    b.deliver(HOUSE, vec![reaction("$undo-2", BOB, &note, "↩️")])
        .await;
    assert!(edits_to(&b.sent().await, &note).is_empty());
}

/// The answer to a photo of a sheet, as the image before left it (`paper_scans`, no result yet):
/// Alice's ❌ edits it in place to say so, notifying nobody, its buttons not set again; someone
/// else's tap does nothing. Another tap of hers sends no edit (it shows that already; before, the
/// same edit went again under the tap's transaction); after a restart, where what it shows is not
/// known, the same edit goes again under the transaction of the first.
#[tokio::test]
async fn a_photo_answer_is_edited_in_place_by_its_senders_tap() {
    let mut b = cleaning_bot().await;
    b.sends_by_transaction().await;
    b.ctx.state.lock().await.paper_scans.insert(
        "$preview".into(),
        crate::paper::Proposal {
            document: "doc".into(),
            page: 0,
            user: ALICE.into(),
            room: HOUSE.into(),
            source_event: "$photo".into(),
            changes: Vec::new(),
            created: chrono::Utc::now(),
            result: None,
        },
    );
    b.restart().await;
    b.sends().await;

    b.deliver(HOUSE, vec![reaction("$bob-no", BOB, "$preview", "❌")])
        .await;
    assert!(edits_to(&b.sent().await, "$preview").is_empty());

    b.deliver(HOUSE, vec![reaction("$no", ALICE, "$preview", "❌")])
        .await;
    let sent = b.sent().await;
    let cancelled = ("📷 Cleaning sheet".to_owned(), json!({}), json!({}));
    assert_eq!(
        edits_to(&sent, "$preview"),
        std::slice::from_ref(&cancelled)
    );
    let edit = sent
        .iter()
        .find(|s| s.relates_to() == Some("$preview") && s.rel_type() == Some("m.replace"))
        .unwrap();
    assert_eq!(
        edit.content["m.new_content"]["body"],
        "📷 Cleaning sheet\nCancelled · nothing changed"
    );
    assert!(!reacts_on(&sent, "$preview"));
    assert!(posts_of(&sent).is_empty(), "{sent:?}");
    assert_eq!(
        b.state().await.paper_scans["$preview"].result.as_deref(),
        Some("Cancelled · nothing changed")
    );

    let transactions = b.transactions().await;
    b.deliver(HOUSE, vec![reaction("$yes", ALICE, "$preview", "✅")])
        .await;
    assert!(edits_to(&b.sent().await, "$preview").is_empty());
    b.restart().await;
    b.deliver(HOUSE, vec![reaction("$yes-2", ALICE, "$preview", "✅")])
        .await;
    assert_eq!(edits_to(&b.sent().await, "$preview"), [cancelled]);
    assert_eq!(b.transactions().await, transactions);
    assert_eq!(
        b.state().await.paper_scans["$preview"].result.as_deref(),
        Some("Cancelled · nothing changed")
    );
}

/// The answer to a photo sent again after a crash (the same transaction): its buttons are not
/// added again (before: ✅ and ❌ went with fresh transactions each time).
#[tokio::test]
async fn a_photo_answer_sent_again_after_a_crash_gets_its_buttons_once() {
    let b = cleaning_bot().await;
    b.sends_by_transaction().await;
    let proposal = crate::paper::Proposal {
        document: "doc".into(),
        page: 0,
        user: ALICE.into(),
        room: HOUSE.into(),
        source_event: "$photo".into(),
        changes: Vec::new(),
        created: chrono::Utc::now(),
        result: None,
    };
    let (house, photo) = (b.house(), eid("$photo"));
    let answer = || {
        crate::paper::answer(
            &b.ctx,
            &house,
            &photo,
            "📷 Cleaning sheet recognized",
            proposal.clone(),
        )
    };
    answer().await.unwrap();
    let sent = b.sent().await;
    let preview = b.state().await.paper_scans.keys().next().unwrap().clone();
    assert_eq!(
        buttons_of(&sent),
        ["✅", "❌"].map(|key| format!("{preview} {key}"))
    );
    let transactions = b.transactions().await;
    answer().await.unwrap();
    assert_eq!(b.transactions().await, transactions);
}

/// Alice's ✅ on Bob's question while the homeserver restarts: the turn is hers, and the
/// request and the question say so once the server is back, also when the bot restarted
/// meanwhile (before: the edits were lost after their tries until something changed again).
#[tokio::test]
async fn a_request_edit_while_the_homeserver_is_away_goes_out_once_it_is_back() {
    let mut b = cleaning_bot().await;
    b.deliver(HOUSE, vec![reaction("$sos", BOB, PLAN, "🆘")])
        .await;
    let request = b.state().await.help_requests.keys().next().unwrap().clone();
    b.deliver(HOUSE, vec![reaction("$take", ALICE, &request, "🙋")])
        .await;
    let card = b.state().await.confirm_cards.keys().next().unwrap().clone();
    b.sends().await;
    let away = b.away_for_messages().await;
    b.deliver(HOUSE, vec![reaction("$yes", ALICE, &card, "✅")])
        .await;
    assert_eq!(b.holder_next_week().await, ALICE);
    b.sends().await;

    b.restart().await;
    away.set(false);
    b.live_round().await;
    b.live_round().await;
    let sent = b.sent().await;
    let edits = edits_to(&sent, &request);
    assert_eq!(edits.len(), 1, "{sent:?}");
    assert!(
        edits[0].0.starts_with("✅ Sorted! alice does Floor ·"),
        "{edits:?}"
    );
    assert_eq!(
        (edits[0].1.clone(), edits[0].2.clone()),
        (mentions(&[BOB]), mentions(&[BOB]))
    );
    assert_eq!(edits_to(&sent, &card).len(), 1, "{sent:?}");
    let st = b.state().await;
    assert!(st.help_requests[&request]
        .rendered
        .starts_with("✅ **Sorted!**"));
    assert!(st.confirm_cards[&card].rendered.starts_with("✅ Done."));
}

// ── Posts the bot makes and live then edits: a reminder, a welcome and a selector ──────

/// A reminder, from the tick or `!plan remind`: posted under its transaction (the tick's), with
/// ✅ and 🆘, notifying who it names, kept under its event with the text it shows; a restart
/// edits nothing, a change edits that event.
#[tokio::test]
async fn a_reminder_is_posted_with_its_buttons_and_then_edited_in_place() {
    let mut b = cleaning_bot().await;
    b.sends_by_transaction().await;
    b.sends().await;
    let (year, week) = state::current_iso_week();
    let turns = vec![(b.group.id.clone(), 0)];
    let event = crate::scheduler::send_reminder(
        &b.ctx,
        &b.house(),
        ReminderNote::StillOpen,
        (year, week),
        turns.clone(),
        Some("reminder-test".to_owned()),
    )
    .await
    .unwrap()
    .event()
    .unwrap();
    assert_eq!(event.as_str(), "$tx-reminder-test");
    let sent = b.sent().await;
    let posts = posts_of(&sent);
    assert_eq!(posts.len(), 1, "{sent:?}");
    assert_eq!(posts[0].content["m.mentions"], mentions(&[ALICE]));
    assert_eq!(
        buttons_of(&sent),
        ["✅", "🆘"].map(|key| format!("{event} {key}"))
    );
    let kept = b.state().await.reminder_messages[event.as_str()].clone();
    assert_eq!((kept.iso_year, kept.iso_week), (year, week));
    assert_eq!(kept.turns, turns);
    assert_eq!(kept.sent_on, Some(state::today()));
    assert!(kept
        .rendered
        .starts_with("🔔 Still open this week: @alice:example.org (Floor)"));
    assert_eq!(
        posts[0].first_line(),
        "🔔 Still open this week: alice (Floor)"
    );

    b.restart().await;
    b.refresh_plan().await;
    assert!(edits_to(&b.sent().await, event.as_str()).is_empty());
    b.deliver(HOUSE, vec![reaction("$done", ALICE, event.as_str(), "✅")])
        .await;
    let edits = edits_to(&b.sent().await, event.as_str());
    assert_eq!(edits.len(), 1);
    assert!(edits[0].0.starts_with("✨ All done"), "{edits:?}");
    assert_eq!(
        (edits[0].1.clone(), edits[0].2.clone()),
        (json!({}), json!({}))
    );

    // an admin's `!plan remind` with Bob's turn open: answered, a reminder for him
    b.deliver(HOUSE, vec![redaction("$undo", ALICE, "$done", false)])
        .await;
    b.sent().await;
    b.deliver(HOUSE, vec![text("$remind", ADMIN, "!plan remind")])
        .await;
    let sent = b.sent().await;
    let lines: Vec<String> = sent.iter().map(describe).collect();
    assert_eq!(count(&lines, "house say ✅ Reminder sent."), 1, "{lines:?}");
    assert_eq!(posts_of(&sent).len(), 2, "{lines:?}");
    assert_eq!(buttons_of(&sent).len(), 2, "{lines:?}");
    assert_eq!(b.state().await.reminder_messages.len(), 3);
}

/// A welcome: Carol joins, a selector greets her (under the welcome's transaction, numbers to
/// tap), kept under its event, nothing pending; a restart sends nothing; `!mygroups` posts a
/// new selector that replaces it in the state.
#[tokio::test]
async fn a_welcome_and_a_selector_are_posted_with_their_numbers_and_replace_the_old_one() {
    let mut b = cleaning_bot().await;
    b.sends_by_transaction().await;
    b.sends().await;
    b.deliver(HOUSE, vec![joins("$carol", CAROL, None)]).await;
    let sent = b.sent().await;
    let txn = crate::onboarding::welcome_txn(&format!("{HOUSE}|{CAROL}"));
    let welcome = format!("$tx-{txn}");
    let posts = posts_of(&sent);
    assert_eq!(posts.len(), 1, "{sent:?}");
    assert!(posts[0].first_line().starts_with("👋 Welcome"), "{sent:?}");
    assert_eq!(posts[0].content["m.mentions"], mentions(&[CAROL]));
    assert_eq!(buttons_of(&sent), [format!("{welcome} 1️⃣")]);
    let st = b.state().await;
    assert!(st.greeted_users.contains(CAROL));
    assert!(st.pending_welcomes.is_empty());
    assert!(st.group_selectors[&welcome].welcome);
    assert_eq!(st.group_selectors[&welcome].user_id, CAROL);

    b.restart().await;
    assert_eq!(b.sends().await, Vec::<String>::new());
    b.deliver(HOUSE, vec![joins("$carol-again", CAROL, None)])
        .await;
    assert_eq!(b.sends().await, Vec::<String>::new());

    b.deliver(HOUSE, vec![text("$mine", CAROL, "!mygroups")])
        .await;
    let sent = b.sent().await;
    let posts = posts_of(&sent);
    assert_eq!(posts.len(), 1, "{sent:?}");
    let st = b.state().await;
    let carols: Vec<&String> = st
        .group_selectors
        .iter()
        .filter(|(_, s)| s.user_id == CAROL)
        .map(|(id, _)| id)
        .collect();
    assert_eq!(carols.len(), 1);
    assert_ne!(carols[0], &welcome);
    assert!(!st.group_selectors[carols[0]].welcome);
    assert_eq!(buttons_of(&sent), [format!("{} 1️⃣", carols[0])]);
}

/// A reminder due while the homeserver is away: posted once it is back, also after a restart,
/// under its transaction, with its buttons, kept under its event (before: the tick gave up and
/// tried again 30 minutes later). One that waited past its day is not sent.
#[tokio::test]
async fn a_reminder_due_while_the_homeserver_is_away_is_posted_once_it_is_back() {
    let mut b = cleaning_bot().await;
    let (year, week) = state::current_iso_week();
    let turns = vec![(b.group.id.clone(), 0)];
    let away = b.away_for_messages().await;
    let reminded = crate::scheduler::send_reminder(
        &b.ctx,
        &b.house(),
        ReminderNote::StillOpen,
        (year, week),
        turns.clone(),
        Some("reminder-test".to_owned()),
    )
    .await
    .unwrap();
    assert_eq!(reminded, crate::scheduler::Reminder::Waits);
    b.sends().await;

    b.restart().await;
    away.set(false);
    b.live_round().await;
    b.live_round().await;
    let sent = b.sent().await;
    assert_eq!(posts_of(&sent).len(), 1, "{sent:?}");
    assert_eq!(
        buttons_of(&sent),
        ["✅", "🆘"].map(|key| format!("$ev-reminder-test {key}"))
    );
    assert!(b
        .state()
        .await
        .reminder_messages
        .contains_key("$ev-reminder-test"));

    // one asked for yesterday that waited: not sent
    let yesterday = crate::tracked::NewReminder {
        txn: "reminder-yesterday".into(),
        week: (year, week),
        note: ReminderNote::StillOpen,
        turns,
        sent_on: state::today() - chrono::Duration::days(1),
    };
    let id = crate::tracked::new_reminder(&yesterday);
    let how = mxbot_common::live::Show::default();
    crate::tracked::show(&b.ctx, &id, room(HOUSE), how)
        .await
        .unwrap();
    assert!(posts_of(&b.sent().await).is_empty());
}

/// A welcome due while the homeserver is away: posted once it is back, also after a restart,
/// under the welcome's transaction, kept as her selector (before: it waited in
/// `pending_welcomes` until she did something again).
#[tokio::test]
async fn a_welcome_due_while_the_homeserver_is_away_is_posted_once_it_is_back() {
    let mut b = cleaning_bot().await;
    let away = b.away_for_messages().await;
    b.deliver(HOUSE, vec![joins("$carol", CAROL, None)]).await;
    assert!(!b.state().await.greeted_users.contains(CAROL));
    b.sends().await;

    b.restart().await;
    away.set(false);
    b.live_round().await;
    b.live_round().await;
    let sent = b.sent().await;
    let txn = crate::onboarding::welcome_txn(&format!("{HOUSE}|{CAROL}"));
    let welcome = format!("$ev-{txn}");
    assert_eq!(posts_of(&sent).len(), 1, "{sent:?}");
    assert_eq!(buttons_of(&sent), [format!("{welcome} 1️⃣")]);
    let st = b.state().await;
    assert!(st.greeted_users.contains(CAROL));
    assert!(st.pending_welcomes.is_empty());
    assert_eq!(st.group_selectors[&welcome].user_id, CAROL);
}

// ── Private chats ───────────────────────────────────────────────────────────

impl Bench {
    /// The bot's state as an older image left it in `state.json`, with `private_chats` as it
    /// writes them: read the way the bot reads it at the start.
    async fn keeps_chats(&self, private_chats: Value) {
        let mut st = serde_json::to_value(self.state().await).unwrap();
        st["private_chats"] = private_chats;
        let path = self._dir.path().join("state-before.json");
        std::fs::write(&path, serde_json::to_vec(&st).unwrap()).unwrap();
        *self.ctx.state.lock().await = State::load(&path).await.unwrap();
    }

    /// The private chats in the bot's state, as `state.json` has them.
    async fn chats(&self) -> Value {
        serde_json::to_value(self.state().await).unwrap()["private_chats"].clone()
    }

    /// How often the bot asked the server for `verb` on a path with `part`.
    async fn asked(&self, verb: &str, part: &str) -> usize {
        self.server
            .requests_to(part)
            .await
            .iter()
            .filter(|r| r.method.as_str() == verb)
            .count()
    }

    /// No chat opened, nobody invited, no room left.
    async fn opened_nothing(&self) {
        assert_eq!(self.asked("POST", "/createRoom").await, 0, "no chat opened");
        assert_eq!(self.asked("POST", "/invite").await, 0, "nobody invited");
        assert_eq!(self.asked("POST", "/leave").await, 0, "no room left");
    }
}

/// The private chats in a `state.json` as today's image writes it: the bot writes into them, opens
/// none anew, leaves none and greets nobody again.
#[tokio::test]
async fn the_chats_from_before_the_update_are_written_into_none_is_opened_left_or_greeted_again() {
    let b = cleaning_bot().await;
    let chats = json!({ALICE: {"room_id": CHAT, "greeted": true}});
    b.keeps_chats(chats.clone()).await;
    b.sends().await;

    // 📋 on the help board: the plan in her chat, nothing in the cleaning room
    b.deliver(HOUSE, vec![reaction("$board-plan", ALICE, BOARD, "📋")])
        .await;
    let sent = b.sends().await;
    assert_eq!(count(&sent, "alice-chat m.room.encrypted"), 1, "{sent:?}");
    assert_eq!(count(&sent, "house say"), 0, "{sent:?}");
    // 💬: she is there already ("Here I am"), in her chat
    b.deliver(HOUSE, vec![reaction("$board-chat", ALICE, BOARD, "💬")])
        .await;
    let sent = b.sends().await;
    assert_eq!(count(&sent, "alice-chat m.room.encrypted"), 1, "{sent:?}");
    assert_eq!(count(&sent, "house say"), 0, "{sent:?}");
    // a command in her chat: answered there
    b.deliver(CHAT, vec![text("$private-next", ALICE, "!plan")])
        .await;
    assert_eq!(b.sends().await, ["alice-chat m.room.encrypted"]);
    // her join coming again: no second greeting
    b.deliver(CHAT, vec![joins("$joined-again", ALICE, Some("invite"))])
        .await;
    assert_eq!(b.sends().await, Vec::<String>::new());

    b.opened_nothing().await;
    assert_eq!(b.chats().await, chats);
}

/// A chat the bot opened and its person has not joined yet (as today's image keeps it): greeted
/// exactly once when they join.
#[tokio::test]
async fn a_chat_not_joined_yet_is_greeted_once_when_they_join() {
    let b = cleaning_bot().await;
    b.keeps_chats(json!({ALICE: {"room_id": CHAT, "greeted": false}}))
        .await;
    b.sends().await;

    b.deliver(CHAT, vec![joins("$joined", ALICE, Some("invite"))])
        .await;
    // the hello and her groups, with their button
    assert_eq!(
        b.sends().await,
        [
            "alice-chat m.room.encrypted",
            "alice-chat m.room.encrypted",
            "alice-chat react 1\u{fe0f}\u{20e3}"
        ]
    );
    assert_eq!(
        b.chats().await,
        json!({ALICE: {"room_id": CHAT, "greeted": true}})
    );

    // her join again, and after a restart: nothing
    b.deliver(CHAT, vec![joins("$joined-again", ALICE, Some("invite"))])
        .await;
    assert_eq!(b.sends().await, Vec::<String>::new());
    let mut b = b;
    b.restart().await;
    b.deliver(CHAT, vec![joins("$joined-later", ALICE, Some("leave"))])
        .await;
    assert_eq!(b.sends().await, Vec::<String>::new());
    b.opened_nothing().await;
}

/// The server's `/state` of Alice's chat, failing (502, as often as asked) while `down` says so,
/// else private (the bot and Alice, encrypted).
#[derive(Clone, Default)]
struct Down(Arc<std::sync::atomic::AtomicBool>);

impl Down {
    fn set(&self, down: bool) {
        self.0.store(down, std::sync::atomic::Ordering::SeqCst);
    }
}

impl wiremock::Respond for Down {
    fn respond(&self, _: &wiremock::Request) -> wiremock::ResponseTemplate {
        if self.0.load(std::sync::atomic::Ordering::SeqCst) {
            return wiremock::ResponseTemplate::new(502);
        }
        let member = |who: &str| {
            json!({"type": "m.room.member", "state_key": who, "sender": who,
                   "content": {"membership": "join"}, "event_id": format!("$m-{who}"),
                   "origin_server_ts": 0})
        };
        wiremock::ResponseTemplate::new(200).set_body_json(json!([
            member(BOT_USER),
            member(ALICE),
            {"type": "m.room.encryption", "state_key": "", "sender": BOT_USER,
             "content": {"algorithm": "m.megolm.v1.aes-sha2"}, "event_id": "$enc",
             "origin_server_ts": 0},
        ]))
    }
}

impl Bench {
    /// From now on the server cannot say what Alice's chat's state is, until [`Down::set`] says
    /// otherwise; what the bot held about it is forgotten (it asks).
    async fn her_chat_state_down(&self) -> Down {
        let down = Down::default();
        down.set(true);
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/_matrix/client/v3/rooms/{CHAT}/state"
            )))
            .respond_with(down.clone())
            .with_priority(1)
            .mount(self.server.server().server())
            .await;
        self.bot.privacy().forget(room(CHAT));
        down
    }

    /// `events` in `room_id`, one sync, handled; the server gives each out again when asked (a
    /// retry fetches it).
    async fn deliver_kept(&self, room_id: &str, events: Vec<Raw<AnySyncTimelineEvent>>) {
        for event in &events {
            let body: Value = serde_json::from_str(event.json().get()).unwrap();
            let id = body["event_id"].as_str().unwrap().to_owned();
            // the ID as it is in the path: `$` encoded or not
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path_regex(format!(
                    r"/rooms/[^/]+/event/[^/]*{}$",
                    &id[1..]
                )))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
                .mount(self.server.server().server())
                .await;
        }
        self.deliver(room_id, events).await;
    }

    /// What the bot sent within 15 seconds, waiting for `n` lines that start with `what` (a second
    /// message into her chat waits about ten seconds for the encryption's key query in these
    /// tests, as in `a_chat_not_joined_yet_is_greeted_once_when_they_join`).
    async fn sent_until(&self, what: &str, n: usize) -> Vec<String> {
        let mut sent = Vec::new();
        for _ in 0..300 {
            sent.extend(self.sends().await);
            if count(&sent, what) >= n {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        sent
    }

    /// Whether `user` is noted as greeted, at the latest in a few seconds: the bot notes it once
    /// the server has answered, a moment after the welcome is among [`Self::sent_until`]'s.
    async fn greeted_soon(&self, user: &str) -> bool {
        for _ in 0..300 {
            if self.state().await.greeted_users.contains(user) {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        false
    }
}

/// [`cleaning_bot`] whose pipeline's clock goes with tokio's (which [`pass`] moves on).
async fn cleaning_bot_on_tokio_clock() -> Bench {
    let (base, start) = (std::time::SystemTime::now(), tokio::time::Instant::now());
    cleaning_bot_with(move |inbound| inbound.clock(move || base + start.elapsed())).await
}

/// Let `secs` pass for the pipeline's clock (an event handed back comes again). The clock goes
/// on at once: what the handlers then send runs on real time (paused, a request's timeout would
/// fire at once).
async fn pass(secs: u64) {
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(secs)).await;
    tokio::time::resume();
}

/// A tap on the help board or on the plan while the server cannot say whether her chat is
/// private: no answer in the cleaning room instead (before: the plan and her menu there), both
/// come in her chat once the server can.
#[tokio::test]
async fn taps_while_the_server_cannot_say_whether_her_chat_is_private_are_answered_there_later() {
    let b = cleaning_bot_on_tokio_clock().await;
    b.keeps_chats(json!({ALICE: {"room_id": CHAT, "greeted": true}}))
        .await;
    let down = b.her_chat_state_down().await;
    b.sends().await;

    b.deliver_kept(HOUSE, vec![reaction("$board-plan", ALICE, BOARD, "📋")])
        .await;
    b.deliver_kept(HOUSE, vec![reaction("$take", ALICE, PLAN, "🙋")])
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let sent = b.sends().await;
    assert_eq!(
        count(&sent, "house say"),
        0,
        "nothing in the cleaning room: {sent:?}"
    );
    assert_eq!(count(&sent, "alice-chat"), 0, "not yet: {sent:?}");

    down.set(false);
    pass(31).await;
    let sent = b.sent_until("alice-chat m.room.encrypted", 2).await;
    assert_eq!(count(&sent, "alice-chat m.room.encrypted"), 2, "{sent:?}");
    assert_eq!(count(&sent, "house say"), 0, "{sent:?}");
    b.opened_nothing().await;
}

/// 💬 while the server cannot say whether her chat is private: no second chat (before: a new
/// one), "here I am" in her chat once the server can.
#[tokio::test]
async fn opening_her_chat_while_the_server_cannot_say_whether_it_is_private_opens_no_second() {
    let b = cleaning_bot_on_tokio_clock().await;
    b.keeps_chats(json!({ALICE: {"room_id": CHAT, "greeted": true}}))
        .await;
    let down = b.her_chat_state_down().await;
    b.sends().await;

    b.deliver_kept(HOUSE, vec![reaction("$board-chat", ALICE, BOARD, "💬")])
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(b.asked("POST", "/createRoom").await, 0, "no second chat");
    let sent = b.sends().await;
    assert_eq!(count(&sent, "house say"), 0, "{sent:?}");

    down.set(false);
    pass(31).await;
    let sent = b.sent_until("alice-chat m.room.encrypted", 1).await;
    assert_eq!(count(&sent, "alice-chat m.room.encrypted"), 1, "{sent:?}");
    assert_eq!(count(&sent, "house say"), 0, "{sent:?}");
    b.opened_nothing().await;
    assert_eq!(
        b.chats().await,
        json!({ALICE: {"room_id": CHAT, "greeted": true}})
    );
}

/// Her joining the chat the bot opened while the server cannot say whether it is private: greeted
/// once the server can (before: never).
#[tokio::test]
async fn her_join_while_the_server_cannot_say_whether_her_chat_is_private_is_greeted_later() {
    let b = cleaning_bot_on_tokio_clock().await;
    b.keeps_chats(json!({ALICE: {"room_id": CHAT, "greeted": false}}))
        .await;
    let down = b.her_chat_state_down().await;
    b.sends().await;

    b.deliver_kept(CHAT, vec![joins("$joined", ALICE, Some("invite"))])
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(b.sends().await, Vec::<String>::new(), "not yet");
    assert_eq!(
        b.chats().await,
        json!({ALICE: {"room_id": CHAT, "greeted": false}})
    );

    down.set(false);
    pass(31).await;
    let sent = b.sent_until("alice-chat m.room.encrypted", 2).await;
    assert_eq!(count(&sent, "alice-chat m.room.encrypted"), 2, "{sent:?}");
    assert_eq!(
        b.chats().await,
        json!({ALICE: {"room_id": CHAT, "greeted": true}})
    );
    b.opened_nothing().await;
}

/// Her first visit to the cleaning room while the server cannot say whether her direct chat with
/// the bot is private: no welcome in the cleaning room instead (before: there), it comes in her
/// chat once the server can.
#[tokio::test]
async fn a_welcome_while_the_server_cannot_say_whether_her_chat_is_private_comes_there_later() {
    let b = cleaning_bot_on_tokio_clock().await;
    b.server.direct(&b.bot, room(CHAT), user(ALICE)).await;
    b.ctx.state.lock().await.greeted_users.remove(ALICE);
    let down = b.her_chat_state_down().await;
    b.sends().await;

    b.deliver_kept(HOUSE, vec![joins("$alice-comes", ALICE, None)])
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let sent = b.sends().await;
    assert_eq!(
        count(&sent, "house"),
        0,
        "nothing in the cleaning room: {sent:?}"
    );
    assert!(!b.state().await.greeted_users.contains(ALICE));

    down.set(false);
    pass(31).await;
    let sent = b.sent_until("alice-chat m.room.encrypted", 1).await;
    assert_eq!(count(&sent, "alice-chat m.room.encrypted"), 1, "{sent:?}");
    assert_eq!(count(&sent, "house"), 0, "{sent:?}");
    assert!(b.greeted_soon(ALICE).await);
    b.opened_nothing().await;
}

/// Her command in her chat while the server cannot say whether it is private: answered there once
/// the server can (before: never).
#[tokio::test]
async fn her_command_while_the_server_cannot_say_whether_her_chat_is_private_is_answered_later() {
    let b = cleaning_bot_on_tokio_clock().await;
    let down = b.her_chat_state_down().await;
    b.sends().await;

    b.deliver_kept(CHAT, vec![text("$private-plan", ALICE, "!plan")])
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(b.sends().await, Vec::<String>::new(), "not yet");

    down.set(false);
    pass(31).await;
    let sent = b.sent_until("alice-chat m.room.encrypted", 1).await;
    assert_eq!(sent, ["alice-chat m.room.encrypted"]);
}

/// Her selector in her chat, edited while the server cannot say whether the chat is private: the
/// edit waits and goes out once the server can (before: dropped until the next change).
#[tokio::test]
async fn a_selector_edit_while_the_server_cannot_say_whether_her_chat_is_private_waits() {
    let b = cleaning_bot().await;
    b.plan_as_left().await;
    {
        let mut st = b.ctx.state.lock().await;
        let mut selector = crate::onboarding::new_selector(&st, ALICE, false);
        selector.room_id = CHAT.into();
        selector.rendered = "an older text".into();
        st.group_selectors.insert("$in-her-chat".into(), selector);
    }
    let down = b.her_chat_state_down().await;
    b.sends().await;

    crate::onboarding::refresh_all_selectors(&b.ctx, &b.bot.client).await;
    assert_eq!(b.sends().await, Vec::<String>::new(), "not yet");
    assert_eq!(
        b.state().await.group_selectors["$in-her-chat"].rendered,
        "an older text"
    );

    down.set(false);
    b.live_round().await;
    assert_eq!(b.sends().await, ["alice-chat m.room.encrypted"]);
    assert_ne!(
        b.state().await.group_selectors["$in-her-chat"].rendered,
        "an older text"
    );
    b.opened_nothing().await;
}

/// A notice for the admins goes into the admin's direct chat only; without one, into the
/// cleaning room with the admins' IDs under it.
#[tokio::test]
async fn a_notice_for_the_admins_goes_into_their_direct_chats_else_into_the_cleaning_room() {
    let b = cleaning_bot().await;
    b.sent().await;
    crate::directory::reconcile::tell_admins(&b.ctx, &b.bot.client, "📇 Held: **two** leave").await;
    let sent = b.sent().await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].room.as_str(), ADMIN_DM);
    assert_eq!(
        sent[0].content,
        json!({"msgtype": "m.text", "body": "📇 Held: two leave",
               "format": "org.matrix.custom.html",
               "formatted_body": "📇 Held: <strong>two</strong> leave", "m.mentions": {}})
    );

    let others = BotContext {
        admin_users: HashSet::from([
            OwnedUserId::try_from("@zoe:example.org").unwrap(),
            OwnedUserId::try_from("@yann:example.org").unwrap(),
        ])
        .into(),
        ..b.ctx.clone()
    };
    crate::directory::reconcile::tell_admins(&others, &b.bot.client, "📇 Held: **two** leave")
        .await;
    let sent = b.sent().await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].room.as_str(), HOUSE);
    assert_eq!(
        sent[0].content,
        json!({"msgtype": "m.text", "body": "📇 Held: two leave\nyann zoe",
               "format": "org.matrix.custom.html",
               "formatted_body": "📇 Held: <strong>two</strong> leave<br>\
                   <a href=\"https://matrix.to/#/@yann:example.org\">yann</a> \
                   <a href=\"https://matrix.to/#/@zoe:example.org\">zoe</a>",
               "m.mentions": {"user_ids": ["@yann:example.org", "@zoe:example.org"]}})
    );
}
