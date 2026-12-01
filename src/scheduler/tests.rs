use super::plan::{newest_plan, previous_mentions, record_shown, wanted_pins};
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
        text.contains("\n✅ [alice](https://matrix.to/#/@alice:example.org) (Floor · Tannhof)\n"),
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
    let restored: State = serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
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
    for (group_id, slot_id, skipped) in [(hall_id, None, true), (floor_id, Some(birke), false)] {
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

const PLAN: &str = "🧹 **Week 10**\n✅ @dave:example.org · Kitchen\n⬜ @erin:example.org · Bath";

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
    let edit = crate::format::addressed(PLAN, &names, &[]).edit(&plan1_event_id(), Notify::Nobody);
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
