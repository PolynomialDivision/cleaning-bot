//! When the scheduler posts: the weekly plan, the turn reminders, the change notices and the
//! admins' word on a 🆘 nobody took, each round at a time the test gives, in Berlin, over a
//! restart, a time the bot was down and both days the clocks change (2027).

use chrono::{DateTime, Utc};

use super::*;
use crate::{
    domain::SlotAssignment,
    rhythm::Rhythm,
    scheduler::Scheduler,
    state::{HelpRequest, HelpStatus},
};

const KITCHEN: &str = "kitchen";
const BATH: &str = "bath";

fn utc(at: &str) -> DateTime<Utc> {
    at.parse().unwrap()
}

/// One round of `scheduler` at `at` (UTC).
async fn at(scheduler: &mut Scheduler, at: &str) {
    let _ = scheduler.round_at(utc(at)).await;
}

/// Kitchen (whole weeks: Alice) and Bath (Mon–Wed: Bob, Thu–Sun: Carol), frozen in weeks
/// 12–15 and 43–46 of 2027; the weeks the clocks change end on their Sundays (28 March, 31
/// October).
fn house() -> State {
    let people = [ALICE, BOB, CAROL].map(Person::new_matrix);
    let mut kitchen = CleaningGroup::new("Kitchen");
    kitchen.id = KITCHEN.into();
    let mut bath = CleaningGroup::new("Bath");
    bath.id = BATH.into();
    bath.rhythm = Rhythm {
        every_weeks: Some(1),
        shift_starts: vec![0, 3],
        shift_ends: vec![2, 6],
        ..Default::default()
    };
    for group in [&mut kitchen, &mut bath] {
        group.member_ids = people.iter().map(|p| p.id.clone()).collect();
    }
    let mut st = State::default();
    st.created_at = Some(utc("2027-01-01T00:00:00Z"));
    for week in (12..=15).chain(43..=46) {
        for (group, shift, who) in [(KITCHEN, 0, 0), (BATH, 0, 1), (BATH, 1, 2)] {
            st.slot_assignments.push(SlotAssignment {
                group_id: group.into(),
                slot_index: 0,
                iso_year: 2027,
                iso_week: week,
                shift,
                person_id: Some(people[who].id.clone()),
                source: Default::default(),
            });
        }
    }
    st.persons = people.to_vec();
    st.cleaning_groups = vec![kitchen, bath];
    st.greeted_users = [ALICE, BOB, CAROL, ADMIN].map(str::to_owned).into();
    st
}

impl Bench {
    /// The cleaning room of [`house`] in Berlin: the plan on Mondays, reminders from 09:00, the
    /// last one of a whole week on Saturday (as house-infra configures it), and `extra`. Saved,
    /// and the server answers each send by its transaction.
    async fn in_berlin(&mut self, extra: &str) {
        let config: Config = toml::from_str(&format!(
            "{CONFIG}timezone = \"Europe/Berlin\"\nreminder_time = \"09:00\"\nfinal_reminder_weekday = 5\n{extra}"
        ))
        .unwrap();
        self.ctx.zone =
            mxbot_common::clock::Zone::or_env_from(config.schedule.timezone, None).unwrap();
        self.ctx.config = Arc::new(config);
        self.keep(house()).await;
        self.sends_by_transaction().await;
        self.sends().await;
    }

    /// `st` as the bot's state, saved as the bot saves it.
    async fn keep(&self, mut st: State) {
        st.save(&self.ctx.state_path).await.unwrap();
        *self.ctx.state.lock().await = st;
    }

    fn scheduler(&self) -> Scheduler {
        Scheduler::new(self.ctx.clone(), self.bot.client.clone())
    }

    /// The process ends and starts again with the state file as it left it: a new scheduler.
    async fn started_again(&mut self) -> Scheduler {
        self.restart().await;
        let st = State::load(&self.ctx.state_path).await.unwrap();
        *self.ctx.state.lock().await = st;
        self.scheduler()
    }

    /// The plans (🧹), reminders (🔔 ⏰), change notices (🔀) and admins' words (👀) the bot
    /// posted in the cleaning room since the last look (not edits), their bodies.
    async fn posts(&self) -> Vec<String> {
        self.sent()
            .await
            .into_iter()
            .filter(|sent| {
                sent.room == HOUSE
                    && sent.event_type == "m.room.message"
                    && sent.rel_type() != Some("m.replace")
            })
            .map(|sent| sent.body().to_owned())
            .filter(|body| {
                ["🧹", "🔔", "⏰", "🔀", "👀"]
                    .iter()
                    .any(|p| body.starts_with(p))
            })
            .collect()
    }

    /// [`Self::posts`] but change notices. (A slot that comes into view can be told in one:
    /// `a_change_notice_waits_for_the_day_and_goes_out_once` is about them.)
    async fn said(&self) -> Vec<String> {
        let mut posts = self.posts().await;
        posts.retain(|post| !post.starts_with('🔀'));
        posts
    }
}

/// The kind of each post: 🧹 with its week, 🔔, ⏰, 🔀, 👀.
fn kinds(posts: &[String]) -> Vec<String> {
    posts
        .iter()
        .map(|post| match post.strip_prefix("🧹 ") {
            Some(plan) => format!(
                "🧹 {}",
                plan.trim_start_matches('*')
                    .split(" ·")
                    .next()
                    .unwrap_or_default()
            ),
            None => post.chars().next().unwrap().to_string(),
        })
        .collect()
}

/// Whom a reminder or notice names, by their localpart, in the order it names them.
fn names(post: &str) -> Vec<&'static str> {
    let mut found: Vec<(usize, &'static str)> = ["alice", "bob", "carol"]
        .into_iter()
        .filter_map(|name| post.find(name).map(|at| (at, name)))
        .collect();
    found.sort();
    found.into_iter().map(|(_, name)| name).collect()
}

#[tokio::test]
async fn the_plan_goes_out_on_its_day_from_its_time_once_also_after_a_restart() {
    let mut b = cleaning_bot().await;
    b.in_berlin("").await;
    let mut s = b.scheduler();
    // Monday 22 March, 08:59 in Berlin (UTC+1): not yet
    at(&mut s, "2027-03-22T07:59:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
    // 09:00: the plan of week 12 with next week's heads-up, once
    at(&mut s, "2027-03-22T08:00:00Z").await;
    let posts = b.said().await;
    assert_eq!(kinds(&posts), ["🧹 Week 12"]);
    assert!(
        posts[0].contains("\n👀 Next week · 29 Mar – 4 Apr\n"),
        "{posts:?}"
    );
    let st = b.state().await;
    assert_eq!(st.weekly_plan_canonical["2027-W12"], "$tx-weekly-2027-12");
    assert!(st.reminder_sent("*", 2027, 12, 0, &state::ReminderKind::Initial));
    at(&mut s, "2027-03-22T08:30:00Z").await;
    at(&mut s, "2027-03-22T20:00:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
    // started again the same day and later in the week: nothing again
    let mut s = b.started_again().await;
    at(&mut s, "2027-03-22T09:00:00Z").await;
    at(&mut s, "2027-03-23T08:00:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
}

#[tokio::test]
async fn a_plan_missed_on_its_day_goes_out_later_that_week_from_its_time_never_the_week_after() {
    // down all Monday: Tuesday from 09:00, not before
    let mut b = cleaning_bot().await;
    b.in_berlin("").await;
    let mut s = b.scheduler();
    at(&mut s, "2027-03-23T07:30:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
    at(&mut s, "2027-03-23T08:00:00Z").await;
    assert_eq!(kinds(&b.said().await), ["🧹 Week 12"]);

    // down the whole week: next Monday (summer time now) week 13's plan from 09:00, never
    // week 12's
    let mut b = cleaning_bot().await;
    b.in_berlin("").await;
    let mut s = b.scheduler();
    at(&mut s, "2027-03-29T06:30:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
    at(&mut s, "2027-03-29T07:00:00Z").await;
    assert_eq!(kinds(&b.said().await), ["🧹 Week 13"]);
    assert!(!b
        .state()
        .await
        .weekly_plan_canonical
        .contains_key("2027-W12"));
}

#[tokio::test]
async fn the_reminders_go_out_on_their_days_from_their_time_once() {
    let mut b = cleaning_bot().await;
    b.in_berlin("").await;
    let mut s = b.scheduler();
    at(&mut s, "2027-03-22T08:00:00Z").await;
    assert_eq!(kinds(&b.said().await), ["🧹 Week 12"]);
    // Wednesday: Bob's Mon–Wed shift ends today
    at(&mut s, "2027-03-24T07:59:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
    at(&mut s, "2027-03-24T08:00:00Z").await;
    let posts = b.said().await;
    assert_eq!(kinds(&posts), ["⏰"]);
    assert_eq!(names(&posts[0]), ["bob"]);
    // Thursday, after a restart: Carol's shift starts today
    let mut s = b.started_again().await;
    at(&mut s, "2027-03-25T07:59:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
    at(&mut s, "2027-03-25T08:00:00Z").await;
    let posts = b.said().await;
    assert_eq!(kinds(&posts), ["🔔"]);
    assert_eq!(names(&posts[0]), ["carol"]);
    // Friday: nothing
    at(&mut s, "2027-03-26T08:00:00Z").await;
    at(&mut s, "2027-03-26T15:00:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
    // Saturday: the last reminder of Alice's week
    at(&mut s, "2027-03-27T08:00:00Z").await;
    let posts = b.said().await;
    assert_eq!(kinds(&posts), ["⏰"]);
    assert_eq!(names(&posts[0]), ["alice"]);
    // Sunday the clocks go forward: 09:00 is 07:00 UTC; Carol's shift ends today
    at(&mut s, "2027-03-28T06:59:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
    at(&mut s, "2027-03-28T07:00:00Z").await;
    let posts = b.said().await;
    assert_eq!(kinds(&posts), ["⏰"]);
    assert_eq!(names(&posts[0]), ["carol"]);
    let mut s = b.started_again().await;
    at(&mut s, "2027-03-28T12:00:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
    // Monday: week 13's plan at 09:00 summer time
    at(&mut s, "2027-03-29T06:59:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
    at(&mut s, "2027-03-29T07:00:00Z").await;
    assert_eq!(kinds(&b.said().await), ["🧹 Week 13"]);
}

/// A turn that is done when its reminder is due, and open again later that day (the ✅ taken
/// back): reminded then, once.
#[tokio::test]
async fn a_turn_open_again_later_that_day_is_reminded_then() {
    let mut b = cleaning_bot().await;
    b.in_berlin("").await;
    let mut s = b.scheduler();
    at(&mut s, "2027-03-22T08:00:00Z").await;
    assert_eq!(kinds(&b.said().await), ["🧹 Week 12"]);
    let carol = b.state().await.persons[2].id.clone();
    b.ctx
        .state
        .lock()
        .await
        .completions
        .push(crate::state::Completion {
            completed_on: None,
            group_id: BATH.into(),
            slot_id: None,
            completed_by_id: carol,
            responsible_person_ids: vec![],
            iso_year: 2027,
            iso_week: 12,
            shift: 1,
            completed_at: utc("2027-03-25T07:00:00Z"),
            skipped: false,
        });
    // Thursday 09:00: Carol's shift is done, nothing to remind
    at(&mut s, "2027-03-25T08:00:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
    // taken back: reminded at the next look, once
    b.ctx.state.lock().await.completions.clear();
    at(&mut s, "2027-03-25T09:00:00Z").await;
    let posts = b.said().await;
    assert_eq!(kinds(&posts), ["🔔"]);
    assert_eq!(names(&posts[0]), ["carol"]);
    at(&mut s, "2027-03-25T10:00:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
}

#[tokio::test]
async fn missed_reminders_are_caught_up_that_day_and_the_last_one_of_a_week_the_day_after() {
    let mut b = cleaning_bot().await;
    b.in_berlin("").await;
    let mut s = b.scheduler();
    at(&mut s, "2027-03-22T08:00:00Z").await;
    b.said().await;
    // down all Wednesday: Bob's last reminder is not caught up on Thursday; Carol's start is,
    // late that evening
    let mut s2 = b.started_again().await;
    at(&mut s2, "2027-03-25T20:30:00Z").await;
    let posts = b.said().await;
    assert_eq!(kinds(&posts), ["🔔"]);
    assert_eq!(names(&posts[0]), ["carol"]);
    // down all Saturday: Sunday catches Alice's week up, with Carol's end
    let mut s3 = b.started_again().await;
    at(&mut s3, "2027-03-28T06:30:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
    at(&mut s3, "2027-03-28T07:30:00Z").await;
    let posts = b.said().await;
    assert_eq!(kinds(&posts), ["⏰"]);
    assert_eq!(names(&posts[0]), ["alice", "carol"]);

    // down Saturday and Sunday: Monday says nothing of last week
    let mut b = cleaning_bot().await;
    b.in_berlin("").await;
    let mut s = b.scheduler();
    at(&mut s, "2027-03-26T08:00:00Z").await;
    assert_eq!(kinds(&b.said().await), ["🧹 Week 12"]);
    let mut s = b.started_again().await;
    at(&mut s, "2027-03-29T07:00:00Z").await;
    assert_eq!(kinds(&b.said().await), ["🧹 Week 13"]);
    let st = b.state().await;
    assert!(!st.reminder_sent(KITCHEN, 2027, 12, 0, &state::ReminderKind::Final));
}

#[tokio::test]
async fn on_the_autumn_change_the_reminders_keep_their_local_time() {
    let mut b = cleaning_bot().await;
    b.in_berlin("").await;
    let mut s = b.scheduler();
    at(&mut s, "2027-10-25T07:00:00Z").await;
    assert_eq!(kinds(&b.said().await), ["🧹 Week 43"]);
    // Saturday 09:00 is still summer time (07:00 UTC)
    at(&mut s, "2027-10-30T06:59:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
    at(&mut s, "2027-10-30T07:00:00Z").await;
    let posts = b.said().await;
    assert_eq!(kinds(&posts), ["⏰"]);
    assert_eq!(names(&posts[0]), ["alice"]);
    // Sunday the clocks go back: 09:00 is 08:00 UTC
    at(&mut s, "2027-10-31T07:00:00Z").await;
    at(&mut s, "2027-10-31T07:59:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
    at(&mut s, "2027-10-31T08:00:00Z").await;
    let posts = b.said().await;
    assert_eq!(kinds(&posts), ["⏰"]);
    assert_eq!(names(&posts[0]), ["carol"]);
    let mut s = b.started_again().await;
    at(&mut s, "2027-10-31T20:00:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
}

#[tokio::test]
async fn a_time_in_the_hour_the_clocks_change_runs_once() {
    // the plan on Sunday at 02:30, with the last reminders of the week
    let extra = "reminder_weekday = 6\n";
    let mut b = cleaning_bot().await;
    b.in_berlin(extra).await;
    let config: Config = toml::from_str(&format!(
        "{CONFIG}timezone = \"Europe/Berlin\"\nreminder_time = \"02:30\"\nfinal_reminder_weekday = 5\n{extra}"
    ))
    .unwrap();
    b.ctx.config = Arc::new(config);
    // spring: 02:30 does not exist; it runs at 03:00 summer time (01:00 UTC)
    let mut s = b.scheduler();
    at(&mut s, "2027-03-28T00:59:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
    at(&mut s, "2027-03-28T01:00:00Z").await;
    assert_eq!(kinds(&b.said().await), ["🧹 Week 12", "⏰"]);
    let mut s = b.started_again().await;
    at(&mut s, "2027-03-28T02:00:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
    // autumn: 02:30 comes twice; it runs at the first (00:30 UTC), not again at the second
    at(&mut s, "2027-10-31T00:29:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
    at(&mut s, "2027-10-31T00:30:00Z").await;
    assert_eq!(kinds(&b.said().await), ["🧹 Week 43", "⏰"]);
    let mut s = b.started_again().await;
    at(&mut s, "2027-10-31T01:30:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
}

#[tokio::test]
async fn a_change_notice_waits_for_the_day_and_goes_out_once() {
    let mut b = cleaning_bot().await;
    b.in_berlin("").await;
    let mut s = b.scheduler();
    // Saturday 27 March: the week after next (14) is in view
    at(&mut s, "2027-03-27T12:00:00Z").await;
    b.posts().await;
    // its Kitchen goes from Alice to Bob in the evening
    {
        let mut st = b.ctx.state.lock().await;
        let bob = st.persons[1].id.clone();
        let kitchen = st
            .slot_assignments
            .iter_mut()
            .find(|a| a.group_id == KITCHEN && a.iso_week == 14)
            .unwrap();
        kitchen.person_id = Some(bob);
        st.save(&b.ctx.state_path).await.unwrap();
    }
    let notices = |posts: Vec<String>| -> Vec<String> {
        posts.into_iter().filter(|p| p.starts_with('🔀')).collect()
    };
    // 21:30 in Berlin: not at night
    at(&mut s, "2027-03-27T20:30:00Z").await;
    assert_eq!(notices(b.posts().await), Vec::<String>::new());
    // the next morning (summer time) before 09:00: not yet, also after a restart
    let mut s = b.started_again().await;
    at(&mut s, "2027-03-28T06:00:00Z").await;
    assert_eq!(notices(b.posts().await), Vec::<String>::new());
    // from 09:00: once
    at(&mut s, "2027-03-28T07:00:00Z").await;
    let told = notices(b.posts().await);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("Kitchen"), "{told:?}");
    assert_eq!(names(&told[0]), ["alice", "bob"]);
    at(&mut s, "2027-03-28T08:00:00Z").await;
    let mut s = b.started_again().await;
    at(&mut s, "2027-03-28T09:00:00Z").await;
    assert_eq!(notices(b.posts().await), Vec::<String>::new());
}

#[tokio::test]
async fn the_admins_hear_of_an_open_request_only_from_the_reminder_time() {
    let mut b = cleaning_bot().await;
    b.in_berlin("").await;
    // Alice asked for help with this (real) week's Kitchen five hours ago; nobody stepped in
    {
        let mut st = b.ctx.state.lock().await;
        let (year, week) = state::current_iso_week();
        let alice = st.persons[0].id.clone();
        st.slot_assignments.push(SlotAssignment {
            group_id: KITCHEN.into(),
            slot_index: 0,
            iso_year: year,
            iso_week: week,
            shift: 0,
            person_id: Some(alice),
            source: Default::default(),
        });
        st.help_requests.insert(
            "$sos".into(),
            HelpRequest {
                requester: ALICE.into(),
                group_id: KITCHEN.into(),
                slot_index: 0,
                iso_year: year,
                iso_week: week,
                shift: 0,
                status: HelpStatus::Open,
                helper: None,
                trade: None,
                trigger: None,
                swap_only: false,
                admins_told: false,
                mentioned: vec![],
                unasked: false,
                given_back: false,
                asked_at: Some(Utc::now() - chrono::Duration::hours(5)),
                tap: None,
                rendered: String::new(),
            },
        );
        st.save(&b.ctx.state_path).await.unwrap();
    }
    let mut s = b.scheduler();
    // a Tuesday morning before 09:00 in Berlin: not yet
    at(&mut s, "2027-03-23T07:00:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
    // from 09:00: once
    at(&mut s, "2027-03-23T08:00:00Z").await;
    assert_eq!(
        kinds(&b.said().await)
            .into_iter()
            .filter(|k| k == "👀")
            .count(),
        1
    );
    at(&mut s, "2027-03-23T09:00:00Z").await;
    let mut s = b.started_again().await;
    at(&mut s, "2027-03-23T10:00:00Z").await;
    assert!(!kinds(&b.said().await).contains(&"👀".to_owned()));
    assert!(b.state().await.help_requests["$sos"].admins_told);
}

/// The state file as the image before the shared scheduler left it on Wednesday of week 12
/// (the plan out on Monday, Bob's last reminder that morning): taken over as it is.
const WEDNESDAY: &str = include_str!("../../tests/state-2027-w12-wednesday.json");

#[tokio::test]
async fn a_bot_started_with_the_state_file_of_the_image_before_posts_nothing_twice() {
    let mut b = cleaning_bot().await;
    b.in_berlin("").await;
    std::fs::write(&b.ctx.state_path, WEDNESDAY).unwrap();
    // started again Wednesday afternoon: neither the plan nor Bob's reminder again
    let mut s = b.started_again().await;
    at(&mut s, "2027-03-24T14:00:00Z").await;
    at(&mut s, "2027-03-24T20:30:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
    // and on: Carol's start on Thursday, Alice's last reminder on Saturday, once each
    at(&mut s, "2027-03-25T08:00:00Z").await;
    let posts = b.said().await;
    assert_eq!(kinds(&posts), ["🔔"]);
    assert_eq!(names(&posts[0]), ["carol"]);
    let mut s = b.started_again().await;
    at(&mut s, "2027-03-25T12:00:00Z").await;
    at(&mut s, "2027-03-27T08:00:00Z").await;
    let posts = b.said().await;
    assert_eq!(kinds(&posts), ["⏰"]);
    assert_eq!(names(&posts[0]), ["alice"]);
    let st = b.state().await;
    assert_eq!(st.weekly_plan_canonical["2027-W12"], "$tx-weekly-2027-12");
}

/// The autumn change with the time at 02:30, the bot down over the first 02:30 and up at 02:10
/// of the second hour: the slot ran at its time (the first 02:30), so it goes out at once
/// (before: the scheduler waited for the second 02:30, 20 minutes on).
#[tokio::test]
async fn in_the_repeated_hour_a_slot_missed_at_its_time_goes_out_at_once() {
    let mut b = cleaning_bot().await;
    b.in_berlin("").await;
    let config: Config = toml::from_str(&format!(
        "{CONFIG}timezone = \"Europe/Berlin\"\nreminder_time = \"02:30\"\nfinal_reminder_weekday = 5\nreminder_weekday = 6\n"
    ))
    .unwrap();
    b.ctx.config = Arc::new(config);
    let mut s = b.started_again().await;
    at(&mut s, "2027-10-31T01:10:00Z").await;
    assert_eq!(kinds(&b.said().await), ["🧹 Week 43", "⏰"]);
    at(&mut s, "2027-10-31T01:40:00Z").await;
    assert_eq!(b.said().await, Vec::<String>::new());
}

/// The status file shows the scheduler as scheduled: a round a day expected at least, the next
/// time it posts due (before: ticking every 30 minutes, no time due).
#[tokio::test]
async fn the_status_file_shows_when_the_scheduler_posts_next() {
    use mxbot_common::supervise;
    let b = cleaning_bot().await;
    let alive = supervise::report("cleaning scheduler under test");
    let task = || {
        supervise::snapshot()
            .into_iter()
            .find(|t| t.name == "cleaning scheduler under test")
            .unwrap()
    };
    let run = tokio::spawn(crate::scheduler::run(
        b.ctx.clone(),
        b.bot.client.clone(),
        alive,
    ));
    for _ in 0..500 {
        if task().next_due.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    run.abort();
    let task = task();
    let day = std::time::Duration::from_secs(24 * 60 * 60);
    assert_eq!(task.kind, supervise::Kind::Scheduled);
    assert_eq!(task.expected, Some(day));
    // the bench's room posts at 09:00 UTC: today's or tomorrow's
    let due: DateTime<Utc> = task.next_due.expect("a time due").into();
    let today = Utc::now()
        .date_naive()
        .and_hms_opt(9, 0, 0)
        .unwrap()
        .and_utc();
    assert!(
        due == today || due == today + chrono::Duration::days(1),
        "{due}"
    );
}
