use super::matrix::{edit_message, nudge_message, nudge_text, reply_message};
use super::requests::ADMIN_GRACE_HOURS;
use super::*;
use crate::{
    domain::{CleaningGroup, Person},
    rhythm::Rhythm,
    state::add_weeks,
};

/// A group cleaned Mon–Wed and Thu–Sun with alice, bob and carol, two
/// weeks ahead (so nothing the real clock does interferes), its turns
/// frozen: week 1 alice | bob, week 2 carol | alice.
fn split_week() -> (State, CleaningGroup, (i32, u32), [PersonId; 3]) {
    let people = ["@alice:x.org", "@bob:x.org", "@carol:x.org"].map(Person::new_matrix);
    let ids = people.clone().map(|p| p.id);
    let mut group = CleaningGroup::new("2nd Floor");
    group.rhythm = Rhythm {
        every_weeks: Some(1),
        shift_starts: vec![0, 3],
        ..Rhythm::weekly()
    };
    group.member_ids = ids.to_vec();
    let mut state = State::default();
    state.persons = people.to_vec();
    state.cleaning_groups.push(group.clone());
    let (y, w) = crate::state::current_iso_week();
    let week = add_weeks(y, w, 2);
    let next = add_weeks(week.0, week.1, 1);
    for ((year, wk), shift, who) in [(week, 0, 0), (week, 1, 1), (next, 0, 2), (next, 1, 0)] {
        state
            .apply_event(DomainEvent::SlotAssigned {
                group_id: group.id.clone(),
                slot_index: 0,
                iso_year: year,
                iso_week: wk,
                shift,
                person_id: Some(ids[who].clone()),
                source: AssignmentSource::RoundRobin,
                actor_id: None,
                previous_person_id: None,
            })
            .unwrap();
    }
    (state, group, week, ids)
}

fn day(week: (i32, u32), weekday: i64) -> NaiveDate {
    crate::rhythm::week_monday(week.0, week.1) + chrono::Duration::days(weekday)
}

fn who(state: &State, group: &CleaningGroup, week: (i32, u32), shift: u8) -> String {
    state
        .slot_assignee(group, 0, Turn::new(week.0, week.1, shift))
        .unwrap()
        .matrix_id
        .clone()
        .unwrap()
}

#[test]
fn cleaning_the_running_shift_early_swaps_and_can_be_undone_until_the_later_starts() {
    let (mut state, group, week, ids) = split_week();
    let tuesday = day(week, 1);
    // Bob (Thu–Sun) cleans on Tuesday, while alice's Mon–Wed is open.
    let (mut trade, cleaned) = swap_early(&mut state, &ids[1], "@bob:x.org", week, None, tuesday)
        .unwrap()
        .expect("a swap");
    assert_eq!(cleaned.len(), 1);
    assert_eq!(who(&state, &group, week, 0), "@bob:x.org");
    assert_eq!(who(&state, &group, week, 1), "@alice:x.org");
    assert!(state.is_turn_slot_done(&group, 0, Turn::new(week.0, week.1, 0)));
    assert!(!state.is_turn_slot_done(&group, 0, Turn::new(week.0, week.1, 1)));
    assert_eq!(moved(&state, &trade), ["@alice:x.org"]);
    let swap = EarlySwap {
        trade: trade.clone(),
        cleaner: "@bob:x.org".into(),
        moved: vec!["@alice:x.org".into()],
        reaction_id: None,
        rendered: String::new(),
    };
    let text = early_text(&state, &swap);
    assert!(text.starts_with("🔄 @alice:x.org, [bob]"), "{text}");
    assert!(text.contains("**2nd Floor · Mon–Wed**"), "{text}");
    assert!(text.contains("\nYou do **Thu–Sun ("), "{text}");
    assert!(text.contains("↩️"), "{text}");

    // Once Thursday came, it stays.
    assert!(!undoable(&state, &trade, day(week, 3)));
    // Before, it goes back. The cleaning stays recorded.
    assert!(undo(&mut state, &mut trade, "@alice:x.org", day(week, 2)).unwrap());
    assert_eq!(who(&state, &group, week, 0), "@alice:x.org");
    assert_eq!(who(&state, &group, week, 1), "@bob:x.org");
    assert!(state.is_turn_slot_done(&group, 0, Turn::new(week.0, week.1, 0)));
    assert!(!undo(&mut state, &mut trade, "@alice:x.org", day(week, 2)).unwrap());
    let text = early_text(&state, &EarlySwap { trade, ..swap });
    assert!(text.starts_with("↩️ Swapped back"), "{text}");
}

#[test]
fn no_early_swap_when_the_running_shift_is_done_or_already_theirs() {
    let (mut state, group, week, ids) = split_week();
    // Alice holds the running shift herself: her ✅ marks that, no swap.
    assert!(swap_early(
        &mut state,
        &ids[0],
        "@alice:x.org",
        week,
        None,
        day(week, 1)
    )
    .unwrap()
    .is_none());
    // Bob on Thursday: his own shift is running, nothing earlier to take.
    assert!(
        swap_early(&mut state, &ids[1], "@bob:x.org", week, None, day(week, 3))
            .unwrap()
            .is_none()
    );
    // Alice already cleaned Mon–Wed.
    crate::commands::mark_duties_done(
        &mut state,
        &ids[0],
        &[Duty {
            group: group.clone(),
            slot_index: 0,
            turn: Turn::new(week.0, week.1, 0),
        }],
    )
    .unwrap();
    assert!(
        swap_early(&mut state, &ids[1], "@bob:x.org", week, None, day(week, 1))
            .unwrap()
            .is_none()
    );
    // Carol has nothing that week.
    assert!(swap_early(
        &mut state,
        &ids[2],
        "@carol:x.org",
        week,
        None,
        day(week, 1)
    )
    .unwrap()
    .is_none());
}

#[test]
fn someone_steps_in_and_it_can_be_undone_until_it_starts() {
    let (mut state, group, week, _) = split_week();
    let monday = day(week, 0);
    // Bob can't do his Thu–Sun.
    let duties = askable(
        &state,
        &state.person_by_matrix_id("@bob:x.org").unwrap().id.clone(),
        week,
        monday,
    );
    assert_eq!(duties.len(), 1);
    let mut req = new_request(&duties[0], "@bob:x.org", None);
    let (text, pings) = request_text(&state, &req);
    assert!(text.starts_with("🆘 **Who takes over?** [bob]"), "{text}");
    assert!(text.contains("**2nd Floor · Thu–Sun ("), "{text}");
    assert!(text.contains("🙋 I'll do it\n🔄 swap"), "{text}");
    assert_eq!(pings, ["@alice:x.org", "@carol:x.org"]);

    assert_eq!(
        take(&mut state, &mut req, "@bob:x.org", false, monday).unwrap(),
        Taken::Own
    );
    assert_eq!(
        take(&mut state, &mut req, "@carol:x.org", false, monday).unwrap(),
        Taken::Done
    );
    assert_eq!(who(&state, &group, week, 1), "@carol:x.org");
    assert_eq!(req.status, HelpStatus::Taken);
    let (text, pings) = request_text(&state, &req);
    assert!(text.starts_with("✅ **Sorted!** [carol]"), "{text}");
    assert_eq!(pings, ["@bob:x.org"]);
    // Someone else can't take it any more.
    assert_eq!(
        take(&mut state, &mut req, "@alice:x.org", false, monday).unwrap(),
        Taken::NotOpen
    );
    // Not alice's to undo; carol can, before Thursday.
    assert_eq!(
        back(&mut state, &mut req, "@alice:x.org", monday).unwrap(),
        Back::Nothing
    );
    assert_eq!(
        back(&mut state, &mut req, "@carol:x.org", monday).unwrap(),
        Back::Undone
    );
    // Carol can't after all: bob's request is open again.
    assert_eq!(req.status, HelpStatus::Open);
    assert_eq!(req.helper, None);
    assert_eq!(who(&state, &group, week, 1), "@bob:x.org");
    assert_eq!(req.status, HelpStatus::Open);
    // Bob can make it after all.
    assert_eq!(
        back(&mut state, &mut req, "@bob:x.org", monday).unwrap(),
        Back::Withdrawn
    );
    assert!(request_text(&state, &req).0.starts_with("👍 [bob]"));
}

#[test]
fn a_swap_gives_the_helpers_next_turn_back() {
    let (mut state, group, week, _) = split_week();
    let next = add_weeks(week.0, week.1, 1);
    let monday = day(week, 0);
    let bob = state.person_by_matrix_id("@bob:x.org").unwrap().id.clone();
    let mut req = new_request(&askable(&state, &bob, week, monday)[0], "@bob:x.org", None);
    // Carol swaps: she takes bob's Thu–Sun, bob takes her Mon–Wed next week.
    assert_eq!(
        take(&mut state, &mut req, "@carol:x.org", true, monday).unwrap(),
        Taken::Done
    );
    assert_eq!(who(&state, &group, week, 1), "@carol:x.org");
    assert_eq!(who(&state, &group, next, 0), "@bob:x.org");
    let (text, _) = request_text(&state, &req);
    assert!(
        text.starts_with("✅ **Swapped!** Thanks! 💛\n➡️ [carol]"),
        "{text}"
    );
    assert!(text.contains("\n⬅️ [bob]"), "{text}");
    assert!(text.contains(" does **2nd Floor · Mon–Wed ("), "{text}");
    // Undone by bob, who asked: both go back, and he keeps his (no new request).
    assert_eq!(
        back(&mut state, &mut req, "@bob:x.org", monday).unwrap(),
        Back::Undone
    );
    assert_eq!(who(&state, &group, week, 1), "@bob:x.org");
    assert_eq!(who(&state, &group, next, 0), "@carol:x.org");
    assert_eq!(req.status, HelpStatus::Withdrawn);
}

#[test]
fn a_swap_needs_a_turn_to_give() {
    let (mut state, group, week, _) = split_week();
    state
        .apply_event(DomainEvent::PersonCreated {
            person_id: "dan".into(),
            display_name: "dan".into(),
            matrix_id: Some("@dan:x.org".into()),
        })
        .unwrap();
    let monday = day(week, 0);
    let bob = state.person_by_matrix_id("@bob:x.org").unwrap().id.clone();
    let mut req = new_request(&askable(&state, &bob, week, monday)[0], "@bob:x.org", None);
    // Dan isn't in the group: nothing to swap, but he can take it.
    assert_eq!(
        take(&mut state, &mut req, "@dan:x.org", true, monday).unwrap(),
        Taken::NothingToSwap
    );
    assert_eq!(req.status, HelpStatus::Open);
    assert_eq!(who(&state, &group, week, 1), "@bob:x.org");
    assert_eq!(
        take(&mut state, &mut req, "@dan:x.org", false, monday).unwrap(),
        Taken::Done
    );
    assert_eq!(who(&state, &group, week, 1), "@dan:x.org");
}

#[test]
fn an_open_request_closes_once_settled_and_tells_the_admins_when_it_starts() {
    let (mut state, group, week, _) = split_week();
    let bob = state.person_by_matrix_id("@bob:x.org").unwrap().id.clone();
    let mut req = new_request(
        &askable(&state, &bob, week, day(week, 0))[0],
        "@bob:x.org",
        None,
    );
    let asked = req.asked_at.unwrap();
    let later = asked + chrono::Duration::hours(ADMIN_GRACE_HOURS);
    assert!(!needs_admins(&state, &req, day(week, 2), later));
    // Started: the group gets a few hours first.
    assert!(!needs_admins(&state, &req, day(week, 3), asked));
    assert!(needs_admins(&state, &req, day(week, 3), later));
    assert!(!settle(&state, &mut req, day(week, 6)));
    // Over.
    assert!(settle(&state, &mut req.clone(), day(week, 7)));
    // Done after all.
    crate::commands::mark_duties_done(
        &mut state,
        &bob,
        &[Duty {
            group: group.clone(),
            slot_index: 0,
            turn: Turn::new(week.0, week.1, 1),
        }],
    )
    .unwrap();
    assert!(settle(&state, &mut req, day(week, 4)));
    assert_eq!(req.status, HelpStatus::Closed);
    assert!(request_text(&state, &req).0.starts_with("✨ "));
}

#[test]
fn a_swap_only_request_takes_no_plain_takeover() {
    let (mut state, group, week, _) = split_week();
    let monday = day(week, 0);
    let bob = state.person_by_matrix_id("@bob:x.org").unwrap().id.clone();
    let mut req = new_request(&askable(&state, &bob, week, monday)[0], "@bob:x.org", None);
    req.swap_only = true;
    let (text, pings) = request_text(&state, &req);
    assert!(text.starts_with("🔄 **Who swaps?** [bob]"), "{text}");
    assert!(!text.contains("🙋"), "{text}");
    assert_eq!(pings, ["@alice:x.org", "@carol:x.org"]);
    assert_eq!(
        take(&mut state, &mut req, "@carol:x.org", false, monday).unwrap(),
        Taken::SwapOnly
    );
    assert_eq!(who(&state, &group, week, 1), "@bob:x.org");
    assert_eq!(
        take(&mut state, &mut req, "@carol:x.org", true, monday).unwrap(),
        Taken::Done
    );
    assert_eq!(req.status, HelpStatus::Swapped);
}

#[test]
fn reaction_keys_are_recognised_in_their_variants() {
    assert!(is_ask("🆘") && is_ask("🆘\u{fe0f}"));
    assert!(is_take("🙋") && is_take("🙋🏽") && is_take("🙋\u{200d}♀\u{fe0f}"));
    assert!(is_swap("🔄") && is_swap("🔄\u{fe0f}"));
    assert!(is_undo("↩️") && is_undo("↩"));
    assert!(!is_undo("✅") && !is_take("✅"));
}

fn duty(group: &CleaningGroup, week: (i32, u32), shift: u8) -> Duty {
    Duty {
        group: group.clone(),
        slot_index: 0,
        turn: Turn::new(week.0, week.1, shift),
    }
}

#[test]
fn a_turn_is_taken_over_without_asking_and_its_holder_can_keep_it() {
    let (mut state, group, week, ids) = split_week();
    let monday = day(week, 0);
    // Carol takes bob's Thu–Sun, as she saw it: bob's.
    let thu = duty(&group, week, 1);
    let TakeOver::Notice(notice) =
        take_over(&mut state, &thu, "@carol:x.org", Some(&ids[1]), monday).unwrap()
    else {
        panic!("bob is told");
    };
    let mut notice = *notice;
    assert_eq!(who(&state, &group, week, 1), "@carol:x.org");
    assert!(notice.unasked);
    assert_eq!(notice.requester, "@bob:x.org");
    let (text, pings) = request_text(&state, &notice);
    assert!(
        text.starts_with(
            "🙋 [carol](https://matrix.to/#/@carol:x.org) takes over **2nd Floor · Thu–Sun ("
        ),
        "{text}"
    );
    assert!(text.contains("from [bob]"), "{text}");
    assert!(text.ends_with("\nbob: ↩️ to keep it"), "{text}");
    assert!(!text.contains('—'), "{text}");
    assert_eq!(pings, ["@bob:x.org"]);
    // Carol knows, she did it: no change notice for her.
    assert_eq!(
        state
            .told_holders
            .get(&crate::state::slot_key(&group.id, 0, thu.turn)),
        Some(&Some(ids[2].clone()))
    );

    // Someone else's ↩️ does nothing; bob's keeps it.
    assert_eq!(
        back(&mut state, &mut notice, "@alice:x.org", monday).unwrap(),
        Back::Nothing
    );
    assert_eq!(
        back(&mut state, &mut notice, "@bob:x.org", monday).unwrap(),
        Back::Undone
    );
    assert_eq!(who(&state, &group, week, 1), "@bob:x.org");
    assert_eq!(notice.status, HelpStatus::Withdrawn);
    let (text, pings) = request_text(&state, &notice);
    assert!(text.starts_with("↩️ [bob]"), "{text}");
    assert!(text.contains("keeps **2nd Floor · Thu–Sun ("), "{text}");
    assert_eq!(pings, ["@carol:x.org"]);
    // Undone is undone: no second ↩️.
    assert_eq!(
        back(&mut state, &mut notice, "@bob:x.org", monday).unwrap(),
        Back::Nothing
    );
}

#[test]
fn a_running_turn_taken_over_can_be_kept_until_done_or_over() {
    let (mut state, group, week, ids) = split_week();
    let friday = day(week, 4);
    let thu = duty(&group, week, 1);
    // Friday, bob's Thu–Sun is running; carol takes it.
    let TakeOver::Notice(notice) =
        take_over(&mut state, &thu, "@carol:x.org", Some(&ids[1]), friday).unwrap()
    else {
        panic!("bob is told");
    };
    let mut kept = *notice;
    // Bob wanted to clean on Saturday: he keeps it.
    assert_eq!(
        back(&mut state, &mut kept, "@bob:x.org", day(week, 5)).unwrap(),
        Back::Undone
    );
    assert_eq!(who(&state, &group, week, 1), "@bob:x.org");

    // Taken again and cleaned: then it stays.
    let TakeOver::Notice(notice) =
        take_over(&mut state, &thu, "@carol:x.org", Some(&ids[1]), friday).unwrap()
    else {
        panic!("bob is told");
    };
    let mut done = *notice;
    crate::commands::mark_duties_done(&mut state, &ids[2], std::slice::from_ref(&thu)).unwrap();
    assert_eq!(
        back(&mut state, &mut done, "@bob:x.org", day(week, 5)).unwrap(),
        Back::TooLate
    );
    assert_eq!(who(&state, &group, week, 1), "@carol:x.org");
}

#[test]
fn a_turn_taken_over_and_given_back_tells_its_holder() {
    let (mut state, group, week, ids) = split_week();
    let monday = day(week, 0);
    let thu = duty(&group, week, 1);
    let TakeOver::Notice(notice) =
        take_over(&mut state, &thu, "@carol:x.org", Some(&ids[1]), monday).unwrap()
    else {
        panic!("bob is told");
    };
    let mut notice = *notice;
    assert_eq!(
        back(&mut state, &mut notice, "@carol:x.org", monday).unwrap(),
        Back::Undone
    );
    assert_eq!(who(&state, &group, week, 1), "@bob:x.org");
    let (text, pings) = request_text(&state, &notice);
    assert!(text.starts_with("↩️ [carol]"), "{text}");
    assert!(text.contains(" gives **2nd Floor · Thu–Sun ("), "{text}");
    assert!(
        text.ends_with(" back to [bob](https://matrix.to/#/@bob:x.org)."),
        "{text}"
    );
    assert_eq!(pings, ["@bob:x.org"]);
    // The edit tells bob: no change notice on top.
    assert_eq!(
        state
            .told_holders
            .get(&crate::state::slot_key(&group.id, 0, thu.turn)),
        Some(&Some(ids[1].clone()))
    );
}

#[test]
fn a_takeover_only_goes_through_while_the_turn_is_still_as_picked() {
    let (mut state, group, week, ids) = split_week();
    let monday = day(week, 0);
    let thu = duty(&group, week, 1);
    // Carol and alice both picked bob's Thu–Sun; carol confirms first.
    assert!(matches!(
        take_over(&mut state, &thu, "@carol:x.org", Some(&ids[1]), monday).unwrap(),
        TakeOver::Notice(_)
    ));
    assert_eq!(
        take_over(&mut state, &thu, "@alice:x.org", Some(&ids[1]), monday).unwrap(),
        TakeOver::Changed
    );
    assert_eq!(who(&state, &group, week, 1), "@carol:x.org");
    // Seeing it's carol's now, alice can still take it.
    assert!(matches!(
        take_over(&mut state, &thu, "@alice:x.org", Some(&ids[2]), monday).unwrap(),
        TakeOver::Notice(_)
    ));
    assert_eq!(who(&state, &group, week, 1), "@alice:x.org");
    assert_eq!(
        take_over(&mut state, &thu, "@alice:x.org", Some(&ids[0]), monday).unwrap(),
        TakeOver::Own
    );
    // Over, or done: nothing changes.
    let mon = duty(&group, week, 0);
    assert_eq!(
        take_over(&mut state, &mon, "@bob:x.org", Some(&ids[0]), day(week, 3)).unwrap(),
        TakeOver::Over
    );
    crate::commands::mark_duties_done(&mut state, &ids[0], std::slice::from_ref(&mon)).unwrap();
    assert_eq!(
        take_over(&mut state, &mon, "@bob:x.org", Some(&ids[0]), monday).unwrap(),
        TakeOver::Done
    );
    assert_eq!(who(&state, &group, week, 0), "@alice:x.org");
}

#[test]
fn taking_over_a_turn_its_holder_asked_cover_for_sorts_the_request() {
    let (mut state, group, week, ids) = split_week();
    let monday = day(week, 0);
    let thu = duty(&group, week, 1);
    state
        .help_requests
        .insert("$sos".into(), new_request(&thu, "@bob:x.org", None));
    assert_eq!(
        take_over(&mut state, &thu, "@carol:x.org", Some(&ids[1]), monday).unwrap(),
        TakeOver::Sorted("$sos".into())
    );
    let req = &state.help_requests["$sos"];
    assert_eq!(req.status, HelpStatus::Taken);
    assert_eq!(req.helper.as_deref(), Some("@carol:x.org"));
    assert_eq!(who(&state, &group, week, 1), "@carol:x.org");
}

#[test]
fn a_tap_on_a_request_asks_first_and_only_the_first_confirm_wins() {
    let (mut state, group, week, _) = split_week();
    let monday = day(week, 0);
    let thu = duty(&group, week, 1);
    state
        .help_requests
        .insert("$sos".into(), new_request(&thu, "@bob:x.org", None));
    let card = |user: &str, swap: bool| ConfirmCard {
        user_id: user.to_owned(),
        request_id: "$sos".into(),
        swap,
        give: None,
        note: None,
        noted_tap: None,
        status: CardStatus::Asking,
        rendered: String::new(),
    };
    let req = state.help_requests["$sos"].clone();
    assert_eq!(
        could_take(&state, &req, "@bob:x.org", false, monday),
        Taken::Own
    );
    assert_eq!(
        could_take(&state, &req, "@carol:x.org", false, monday),
        Taken::Done
    );
    // Asking changes nothing.
    assert_eq!(who(&state, &group, week, 1), "@bob:x.org");

    let carols = card("@carol:x.org", false);
    let text = card_text(&state, &carols, monday);
    assert!(
        text.starts_with(
            "🙋 [carol](https://matrix.to/#/@carol:x.org), take over **2nd Floor · Thu–Sun ("
        ),
        "{text}"
    );
    assert!(text.ends_with(" from bob?\nTap ✅ to confirm."), "{text}");

    // Carol swaps: she does bob's Thu–Sun, he her Mon–Wed next week.
    let swap = card_text(&state, &card("@carol:x.org", true), monday);
    assert!(swap.starts_with("🔄 [carol]"), "{swap}");
    assert!(
        swap.contains(", swap with bob?\n➡️ You do **2nd Floor · Thu–Sun ("),
        "{swap}"
    );
    assert!(
        swap.contains("\n⬅️ bob does your **2nd Floor · Mon–Wed ("),
        "{swap}"
    );
    assert!(swap.ends_with("\nTap ✅ to swap."), "{swap}");

    // Alice confirms first.
    let mut req = state.help_requests["$sos"].clone();
    assert_eq!(
        take(&mut state, &mut req, "@alice:x.org", false, monday).unwrap(),
        Taken::Done
    );
    state.help_requests.insert("$sos".into(), req.clone());
    assert_eq!(
        card_text(&state, &carols, monday),
        "⌛ alice was quicker. Thanks anyway!"
    );
    assert_eq!(
        could_take(&state, &req, "@carol:x.org", false, monday),
        Taken::NotOpen
    );
    let alices = card("@alice:x.org", false);
    assert!(card_text(&state, &alices, monday).starts_with("✅ Done. Thanks, [alice]"));
    assert_eq!(who(&state, &group, week, 1), "@alice:x.org");
}

#[test]
fn whoever_gets_a_turn_by_a_trade_counts_as_told() {
    let (mut state, group, week, ids) = split_week();
    let monday = day(week, 0);
    let thu = duty(&group, week, 1);
    let mut req = new_request(&thu, "@bob:x.org", None);
    assert_eq!(
        take(&mut state, &mut req, "@carol:x.org", true, monday).unwrap(),
        Taken::Done
    );
    let told = |state: &State, shift_week: (i32, u32), shift: u8| {
        state
            .told_holders
            .get(&crate::state::slot_key(
                &group.id,
                0,
                Turn::new(shift_week.0, shift_week.1, shift),
            ))
            .cloned()
    };
    let next = add_weeks(week.0, week.1, 1);
    // Carol has bob's Thu–Sun, bob carol's Mon–Wed next week.
    assert_eq!(told(&state, week, 1), Some(Some(ids[2].clone())));
    assert_eq!(told(&state, next, 0), Some(Some(ids[1].clone())));
    // Bob takes it back: he knows, and carol is told by a reply.
    assert_eq!(
        back(&mut state, &mut req, "@bob:x.org", monday).unwrap(),
        Back::Undone
    );
    assert_eq!(told(&state, week, 1), Some(Some(ids[1].clone())));
    assert_eq!(told(&state, next, 0), Some(Some(ids[2].clone())));
}

// ── What swaps send, pinned ──────────────────────────────────────────────

fn json(message: &Message) -> serde_json::Value {
    message.to_json(None)
}

fn request_event() -> OwnedEventId {
    "$request:example.org".parse().unwrap()
}

#[test]
fn swap_messages_notify_as_before() {
    let names = std::collections::HashMap::from([
        ("@alice:example.org".to_owned(), "Alice A.".to_owned()),
        ("@bob:example.org".to_owned(), "Bob".to_owned()),
    ]);
    // A request brought up to date: Bob took it, Alice asked; only Bob is new.
    let text = "✅ @bob:example.org takes over from @alice:example.org";
    let edit = edit_message(
        &request_event(),
        text,
        &names,
        &[
            "@alice:example.org".to_owned(),
            "@bob:example.org".to_owned(),
        ],
        &["@alice:example.org".to_owned()],
    );
    let html = "✅ <a href=\"https://matrix.to/#/@bob:example.org\">Bob</a> takes over from <a href=\"https://matrix.to/#/@alice:example.org\">Alice A.</a>";
    assert_eq!(
        json(&edit),
        serde_json::json!({
            "msgtype": "m.text",
            "body": "* ✅ Bob takes over from Alice A.",
            "format": "org.matrix.custom.html",
            "formatted_body": format!("* {html}"),
            "m.mentions": { "user_ids": ["@bob:example.org"] },
            "m.new_content": {
                "msgtype": "m.text",
                "body": "✅ Bob takes over from Alice A.",
                "format": "org.matrix.custom.html",
                "formatted_body": html,
                "m.mentions": { "user_ids": ["@alice:example.org", "@bob:example.org"] },
            },
            "m.relates_to": { "rel_type": "m.replace", "event_id": "$request:example.org" },
        })
    );
    // Nothing new to tell: an edit that pings nobody.
    let quiet = edit_message(&request_event(), "⌛ Sorted.", &names, &[], &[]);
    assert_eq!(json(&quiet)["m.mentions"], serde_json::json!({}));
    assert_eq!(
        json(&quiet)["m.new_content"]["m.mentions"],
        serde_json::json!({})
    );

    // A short answer pings who reacted, as a reply.
    let answer = reply_message(
        &request_event(),
        "@bob:example.org",
        "🤷 That one is yours already.",
    );
    assert_eq!(
        json(&answer),
        serde_json::json!({
            "msgtype": "m.text",
            "body": "bob 🤷 That one is yours already.",
            "format": "org.matrix.custom.html",
            "formatted_body": "<a href=\"https://matrix.to/#/@bob:example.org\">bob</a> 🤷 That one is yours already.",
            "m.mentions": { "user_ids": ["@bob:example.org"] },
            "m.relates_to": { "m.in_reply_to": { "event_id": "$request:example.org" } },
        })
    );

    // Nobody stepped in: the admins, pinged, as a reply to the request.
    let admins = ["@admin:example.org".to_owned()];
    let text = nudge_text(Some("Kitchen · Week 10"), &admins);
    let nudge = nudge_message(&request_event(), &text, &names, &admins);
    assert_eq!(
        json(&nudge),
        serde_json::json!({
            "msgtype": "m.text",
            "body": "👀 Still nobody for Kitchen · Week 10.\nadmin, can you sort it? (!plan assign)",
            "format": "org.matrix.custom.html",
            "formatted_body": "👀 Still nobody for <strong>Kitchen · Week 10</strong>.<br><a href=\"https://matrix.to/#/@admin:example.org\">admin</a>, can you sort it? (!plan assign)",
            "m.mentions": { "user_ids": ["@admin:example.org"] },
            "m.relates_to": { "m.in_reply_to": { "event_id": "$request:example.org" } },
        })
    );
}
