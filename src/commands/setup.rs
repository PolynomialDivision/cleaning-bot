//! Admin setup: persons, Matrix links, floors, slots, rooms, weights, absences.

use super::*;

// ── Admin: !member add|remove <@user:server | name> <group> ──────────────────
//
// One command for both kinds of people: a Matrix ID adds/removes that Matrix
// user, anything else a person without Matrix (by name).

pub(crate) async fn cmd_member_add(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    match args.first() {
        Some(who) if who.starts_with('@') => add_matrix_participant(ctx, sender, args).await,
        _ => cmd_addperson(ctx, sender, args).await,
    }
}

pub(crate) async fn cmd_member_remove(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    match args.first() {
        Some(who) if who.starts_with('@') => remove_matrix_participant(ctx, sender, args).await,
        _ => cmd_removeperson(ctx, sender, args).await,
    }
}

// ── Admin: !groups slot|room|weight … ─────────────────────────────────────────

pub(crate) async fn cmd_groups_slot(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    match args.first().map(|a| a.to_ascii_lowercase()).as_deref() {
        Some("add") => cmd_addslot(ctx, sender, &args[1..]).await,
        Some("remove") => cmd_removeslot(ctx, sender, &args[1..]).await,
        _ => Ok(Some(
            "💡 Usage: !groups slot add|remove <group> <slot>".into(),
        )),
    }
}

pub(crate) async fn cmd_groups_room(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    match args.first().map(|a| a.to_ascii_lowercase()).as_deref() {
        Some("add") => cmd_addroom(ctx, sender, &args[1..]).await,
        Some("remove") => cmd_removeroom(ctx, sender, &args[1..]).await,
        _ => Ok(Some(
            "💡 Usage: !groups room add|remove <group> [<slot>] <room>".into(),
        )),
    }
}

/// `!groups weight <group> <factor>` or `!groups weight <group> <room> <factor>`.
pub(crate) async fn cmd_weight(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    match args.len() {
        2 => cmd_setgroupweight(ctx, sender, args).await,
        3 => cmd_setroomweight(ctx, sender, args).await,
        _ => Ok(Some(
            "💡 Usage: !groups weight <group> [<room>] <factor>  (e.g. 2.0 = twice the work; quote names with spaces)".into(),
        )),
    }
}

// ── Admin: !member add <name> <group> ─────────────────────────────────────────

pub(crate) async fn cmd_addperson(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    require_admin(ctx, sender)?;
    let (name, group_name) = match (args.first(), args.get(1)) {
        (Some(n), Some(f)) => (n.to_string(), f.to_string()),
        _ => {
            return Ok(Some(
                "💡 Usage: !member add <@user:server | name> <group>".into(),
            ))
        }
    };
    let mut state = ctx.state.lock().await;
    let group_id = match state.group_by_name(&group_name) {
        Some(g) => g.id.clone(),
        None => return Ok(Some(group_not_found(&group_name))),
    };
    let existing = match lookup_person(&state, &name) {
        Ok(found) => found.map(|p| p.id.clone()),
        Err(ambiguous) => return Ok(Some(ambiguous)),
    };
    let person_id = if let Some(id) = existing {
        id
    } else {
        state.apply_event(DomainEvent::PersonCreated {
            person_id: Uuid::new_v4().to_string(),
            display_name: name.clone(),
            matrix_id: None,
        })?;
        state
            .find_person(&name)
            .expect("created person must exist")
            .id
            .clone()
    };
    if state
        .group_by_id(&group_id)
        .map(|g| g.member_ids.contains(&person_id))
        .unwrap_or(false)
    {
        return Ok(Some(format!(
            "{name} is already in «{group_name}». No changes made."
        )));
    }
    crate::house::note_admin_choice(&mut state, &group_id, &person_id, true)?;
    let replanned_from = apply_group_join(ctx, &mut state, &group_id, &person_id)?;
    let summary = join_summary(&state, &group_id, &person_id, replanned_from);
    // Matched an existing person (possibly one with Matrix), or created a
    // new one without Matrix.
    let who = state
        .person_by_id(&person_id)
        .map(|p| match p.matrix_id.as_deref() {
            Some(mxid) => mxid.to_owned(),
            None => format!("{} (no Matrix)", crate::format::literal(&p.display_name)),
        })
        .unwrap_or(name);
    let group = group_name_of(&state, &group_id);
    state.save(&ctx.state_path).await?;
    Ok(Some(format!("✅ Added {who} to {group}\n{summary}")))
}

// ── Admin: !member remove <name> <group> ──────────────────────────────────────

pub(crate) async fn cmd_removeperson(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    require_admin(ctx, sender)?;
    let (query, group_name) = match (args.first(), args.get(1)) {
        (Some(n), Some(f)) => (n.to_string(), f.to_string()),
        _ => {
            return Ok(Some(
                "💡 Usage: !member remove <@user:server | name> <group>".into(),
            ))
        }
    };
    let mut state = ctx.state.lock().await;
    let person_id = match lookup_person(&state, &query) {
        Ok(Some(p)) => p.id.clone(),
        Ok(None) => return Ok(Some(format!("❌ Person «{query}» not found."))),
        Err(ambiguous) => return Ok(Some(ambiguous)),
    };
    let group_id = match state.group_by_name(&group_name) {
        Some(g) => g.id.clone(),
        None => return Ok(Some(group_not_found(&group_name))),
    };
    if !state
        .group_by_id(&group_id)
        .map(|g| g.member_ids.contains(&person_id))
        .unwrap_or(false)
    {
        return Ok(Some(format!(
            "{query} is not in «{group_name}». No changes made."
        )));
    }
    let open = current_open_assignments(&state, &group_id, &person_id);
    if !open.is_empty() {
        return Ok(Some(format!(
            "Cannot remove {query} from «{group_name}»: their current assignment is still open \
             ({}). Complete, skip, or manually reassign it first. No changes made.",
            open.join(", ")
        )));
    }
    crate::house::note_admin_choice(&mut state, &group_id, &person_id, false)?;
    state.apply_event(DomainEvent::PersonLeftGroup {
        person_id: person_id.clone(),
        group_id: group_id.clone(),
    })?;
    let departure = apply_group_departure(ctx, &mut state, &person_id, &group_id)?;
    let summary = departure_summary(&state, &group_id, &departure);
    let who = state
        .person_by_id(&person_id)
        .map(|p| crate::format::literal(&p.display_name))
        .unwrap_or_else(|| crate::format::literal(&query));
    let group = group_name_of(&state, &group_id);
    state.save(&ctx.state_path).await?;
    Ok(Some(format!("👋 Removed {who} from {group}\n{summary}")))
}

// ── Admin: !member link <name> <@user:server> ─────────────────────────────────
//
// Normally refuses when `name` already has a Matrix ID linked, but if that
// *existing* matrix_id doesn't even parse as a valid Matrix user ID (data
// corruption: a manual edit, an old bug, ...), there is nothing legitimate to
// protect, so this repairs it in place instead of refusing. A person whose
// existing matrix_id already parses correctly is never touched this way,
// only an invalid one may be replaced, never a valid one overwritten by
// another.

pub(crate) async fn cmd_linkmatrix(
    ctx: &BotContext,
    sender: &OwnedUserId,
    room: &Room,
    args: &[&str],
) -> Result<Option<String>> {
    require_admin(ctx, sender)?;
    let (name, mxid) = match (args.first(), args.get(1)) {
        (Some(n), Some(m)) => (n.to_string(), m.to_string()),
        _ => return Ok(Some("💡 Usage: !member link <name> <@user:server>".into())),
    };
    if !mxid.starts_with('@') || !mxid.contains(':') {
        return Ok(Some(format!(
            "«{mxid}» does not look like a Matrix ID (@user:server)."
        )));
    }

    // Fetch the Matrix display name immediately so the record looks the same
    // as one created via !member add from the start, from this room, else
    // their global profile (the bot need not share a room with them). This
    // is the only step that needs a live `Room`. Everything else is pure
    // state mutation, split out into `apply_linkmatrix` so that logic
    // (including the repair path) is directly unit-testable without a `Room`.
    let display_name = crate::names::live(
        &room.client(),
        Some(room),
        &[mxid.as_str()],
        crate::names::ONE,
    )
    .await
    .remove(mxid.as_str());

    apply_linkmatrix(ctx, &name, &mxid, display_name.as_deref()).await
}

/// True when `person_id` shows any sign of actually being used (group
/// membership, a slot assignment, or a completion) as opposed to an empty
/// placeholder (e.g. a stub someone created by joining a group themselves
/// before an admin linked them). Used to disambiguate between several people
/// sharing a display name; deliberately broader than the stub-merge check
/// below (which only looks at completions), since a mere "which of these
/// same-named records is actually somebody" question should also count
/// group membership and open assignments as "real".
pub(crate) fn person_has_activity(state: &crate::state::State, person_id: &str) -> bool {
    state
        .cleaning_groups
        .iter()
        .any(|g| g.member_ids.iter().any(|m| m == person_id))
        || state
            .slot_assignments
            .iter()
            .any(|a| a.person_id.as_deref() == Some(person_id))
        || state
            .completions
            .iter()
            .any(|c| c.completed_by_id == person_id)
}

/// Room-independent core of `!member link`: resolves `name`, decides whether
/// to link fresh, repair an invalid existing `matrix_id`, or refuse, then
/// performs the stub auto-merge and the actual `PersonMatrixLinked` event.
/// Everything `cmd_linkmatrix` does except the live display-name fetch
/// (passed in as `fetched_display_name` so this stays testable without a
/// `Room`).
pub(crate) async fn apply_linkmatrix(
    ctx: &BotContext,
    name: &str,
    mxid: &str,
    fetched_display_name: Option<&str>,
) -> Result<Option<String>> {
    let (person_id, was_repair) = {
        let state = ctx.state.lock().await;

        // `name` can match more than one person (e.g. a real participant
        // with a corrupted matrix_id and an unrelated stub that happens to
        // share their display name): `find_person` alone would just return
        // whichever comes first in storage order, which is exactly what let
        // an unrelated already-linked stub silently block repairing the real
        // participant. Consider every match instead.
        let matches: Vec<&Person> = state
            .persons
            .iter()
            .filter(|p| p.id == name || p.matches(name))
            .collect();
        let Some(&first) = matches.first() else {
            return Ok(Some(format!("🔍 No person named «{name}» found.")));
        };

        // Only records whose *current* matrix_id is missing or doesn't even
        // parse are candidates for linking/repair. A match that already has
        // a valid, different matrix_id is never a target for this command.
        let repairable: Vec<&Person> = matches
            .iter()
            .filter(|p| {
                p.matrix_id
                    .as_deref()
                    .is_none_or(|m| validate_matrix_user_id(m).is_err())
            })
            .copied()
            .collect();
        let Some(&chosen) = repairable.first() else {
            return Ok(Some(format!(
                "«{}» already has a Matrix account linked.",
                first.display_name
            )));
        };

        let chosen = if repairable.len() == 1 {
            chosen
        } else {
            // More than one same-named record needs a link. Auto-pick only
            // if exactly one of them shows real activity. An empty
            // placeholder among them is skipped, never preferred. Two (or
            // more) with real activity is genuine ambiguity: refuse rather
            // than silently guess which one the admin meant.
            let real: Vec<&Person> = repairable
                .iter()
                .copied()
                .filter(|p| person_has_activity(&state, &p.id))
                .collect();
            match real.as_slice() {
                [only] => *only,
                [] => chosen, // none has activity: equally arbitrary, pick deterministically (first by storage order)
                _ => {
                    let ids = real
                        .iter()
                        .map(|p| p.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Ok(Some(format!(
                        "Multiple people named «{name}» need a Matrix link and more than one has real \
                         activity (group membership, an assignment, or a completion): refusing to guess. \
                         Re-run with the exact PersonId instead of the name: {ids}"
                    )));
                }
            }
        };

        let is_repair = chosen.matrix_id.is_some();
        (chosen.id.clone(), is_repair)
    };

    let mut state = ctx.state.lock().await;

    // Auto-merge: if the MXID belongs to a stub person created on their own (the
    // group selector, !join, a ✅, !ical) with no cleaning history, remove it so
    // the link can proceed cleanly.
    if let Some(stub_id) = state.person_by_matrix_id(mxid).map(|p| p.id.clone()) {
        let has_history = state
            .completions
            .iter()
            .any(|c| c.completed_by_id == stub_id);
        if has_history {
            return Ok(Some(format!(
                "{mxid} is linked to another person who already has cleaning history. Cannot auto-merge."
            )));
        }
        let stub_group_ids: Vec<String> = state
            .cleaning_groups
            .iter()
            .filter(|g| g.member_ids.contains(&stub_id))
            .map(|g| g.id.clone())
            .collect();
        for gid in &stub_group_ids {
            state.apply_event(DomainEvent::PersonLeftGroup {
                person_id: stub_id.clone(),
                group_id: gid.clone(),
            })?;
            apply_group_departure(ctx, &mut state, &stub_id, gid)?;
        }
        state.persons.retain(|p| p.id != stub_id);
    }

    state.apply_event(DomainEvent::PersonMatrixLinked {
        person_id: person_id.clone(),
        matrix_id: mxid.to_owned(),
    })?;
    if let Some(dn) = fetched_display_name {
        if let Some(p) = state.persons.iter_mut().find(|p| p.id == person_id) {
            p.display_name = dn.to_owned();
        }
    }
    state.save(&ctx.state_path).await?;

    let shown = fetched_display_name.unwrap_or(name);
    let verb = if was_repair { "repaired" } else { "linked" };
    Ok(Some(format!(
        "✅ {shown} ({mxid}) {verb}. All previous history preserved."
    )))
}

// ── Admin: !groups add <name> ───────────────────────────────────────────────────

pub(crate) async fn cmd_addfloor(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    require_admin(ctx, sender)?;
    let name = match args.first() {
        Some(n) => n.to_string(),
        None => return Ok(Some("💡 Usage: !groups add <name>".into())),
    };
    let mut state = ctx.state.lock().await;
    if state.group_by_name(&name).is_some() {
        return Ok(Some(format!("ℹ️ Group «{name}» already exists.")));
    }
    let group_id = uuid::Uuid::new_v4().to_string();
    state.apply_event(DomainEvent::GroupCreated {
        group_id: group_id.clone(),
        name: name.clone(),
    })?;
    // New groups start weekly, or in the configured default interval.
    let every = ctx.config.schedule.interval_weeks.max(1);
    if every != 1 {
        state.apply_event(DomainEvent::RhythmSet {
            group_id,
            rhythm: crate::rhythm::Rhythm {
                every_weeks: Some(every),
                shift_starts: Vec::new(),
                ..Default::default()
            },
        })?;
    }
    state.save(&ctx.state_path).await?;
    Ok(Some(format!(
        "✅ Created cleaning group «{name}». Change how often it is cleaned with !groups rhythm {name} …"
    )))
}

// ── Admin: !groups remove <name> ────────────────────────────────────────────────

pub(crate) async fn cmd_removefloor(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    require_admin(ctx, sender)?;
    let (name, confirmed) = match args {
        [name] => (name.to_string(), false),
        [name, confirm] if confirm.eq_ignore_ascii_case("confirm") => (name.to_string(), true),
        _ => return Ok(Some("💡 Usage: !groups remove <name> [confirm]".into())),
    };
    let mut state = ctx.state.lock().await;
    let group = match state.group_by_name(&name) {
        Some(g) => g.clone(),
        None => return Ok(Some(group_not_found(&name))),
    };
    let history = state
        .completions
        .iter()
        .filter(|c| c.group_id == group.id)
        .count();
    let planned = state
        .slot_assignments
        .iter()
        .filter(|a| a.group_id == group.id)
        .count();
    if !confirmed && (!group.member_ids.is_empty() || history > 0 || planned > 0) {
        return Ok(Some(format!(
            "⚠️ «{}» has {} member(s), {history} done/skipped mark(s) and {planned} planned week(s). \
             Deleting removes all of that for good.\n\
             To stop scheduling it but keep its history: !groups disable {}\n\
             To delete it anyway: !groups remove {} confirm",
            group.name,
            group.member_ids.len(),
            group.name,
            group.name
        )));
    }
    state.apply_event(DomainEvent::GroupDeleted {
        group_id: group.id.clone(),
    })?;
    // Who lived only in that group isn't a resident anymore.
    crate::house::sync(ctx, &mut state, crate::house::Leavers::Go)?;
    state.save(&ctx.state_path).await?;
    Ok(Some(format!("✅ Removed group «{}».", group.name)))
}

// ── Admin: !groups slot add <group> <slot_name> ──────────────────────────────────────

// ── Admin: !plan reset <group> ─────────────────────────────────────────────────
// Clears all future (>= today) slot assignments for a group and rematerializes.
// Use this after the initial setup when you've added all members and want the
// rotation to distribute fairly from now on.  Safe to run at any time: past
// completed weeks are never touched.

pub(crate) async fn cmd_resetplan(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    require_admin(ctx, sender)?;
    let group_name = match args.first() {
        Some(n) => n.to_string(),
        None => return Ok(Some("💡 Usage: !plan reset <group>".into())),
    };
    let mut state = ctx.state.lock().await;
    let group_id = match state.group_by_name(&group_name) {
        Some(g) => g.id.clone(),
        None => return Ok(Some(group_not_found(&group_name))),
    };
    let cleared = reset_and_rematerialize(ctx, &mut state, &group_id)?;
    let next = next_assignment_summary(&state, &group_id);
    state.save(&ctx.state_path).await?;
    let mut reply = format!("✅ Plan reset for «{group_name}». {next}");
    if let Some(note) = discarded_pins_note(&cleared) {
        reply.push('\n');
        reply.push_str(&note);
    }
    Ok(Some(reply))
}

// ── Admin: !plan replan <group> ────────────────────────────────────────────────

pub(crate) async fn cmd_replan(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    require_admin(ctx, sender)?;
    let Some(group_name) = args.first() else {
        return Ok(Some("💡 Usage: !plan replan <group>".into()));
    };
    let mut state = ctx.state.lock().await;
    let Some(group_id) = state.group_by_name(group_name).map(|g| g.id.clone()) else {
        return Ok(Some(group_not_found(group_name)));
    };
    let redrawn = replan_rotation(&mut state, &group_id)?;
    let next = next_assignment_summary(&state, &group_id);
    state.save(&ctx.state_path).await?;
    Ok(Some(format!(
        "✅ «{}»: {redrawn} rotation turn(s) after this week drawn again, whoever cleaned longest \
         ago first; imported, assigned and swapped weeks stay. {next}",
        group_name_of(&state, &group_id)
    )))
}

pub(crate) async fn cmd_addslot(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    require_admin(ctx, sender)?;
    const USAGE: &str =
        "💡 Usage: !groups slot add <group> <slot> [x2] · x2: two people clean it together";
    let (group_name, slot_name) = match (args.first(), args.get(1..).map(|s| s.join(" "))) {
        (Some(g), Some(s)) if !s.is_empty() => (g.to_string(), s),
        _ => return Ok(Some(USAGE.into())),
    };
    // "Tannhof x2": two slots, "Tannhof 1" and "Tannhof 2", at place "Tannhof".
    let count = |word: &str| {
        let digits = word.strip_prefix(['x', 'X', '×'])?;
        (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .then(|| digits.parse::<usize>().ok())
    };
    let (slot_name, people) = match slot_name.rsplit_once(' ') {
        Some((name, word)) if !name.trim().is_empty() => match count(word) {
            Some(Some(n @ 1..=6)) => (name.trim().to_owned(), n),
            Some(_) => return Ok(Some(format!("{USAGE} (1 to 6 people)"))),
            None => (slot_name.clone(), 1),
        },
        _ => (slot_name, 1),
    };
    let mut state = ctx.state.lock().await;
    let group_id = match state.group_by_name(&group_name) {
        Some(g) => g.id.clone(),
        None => return Ok(Some(group_not_found(&group_name))),
    };
    let names: Vec<String> = match people {
        1 => vec![slot_name.clone()],
        n => (1..=n).map(|i| format!("{slot_name} {i}")).collect(),
    };
    if let Some(taken) = state.group_by_id(&group_id).and_then(|g| {
        names
            .iter()
            .chain(std::iter::once(&slot_name))
            .find(|n| !g.slots_at(n).is_empty())
    }) {
        return Ok(Some(format!(
            "Slot «{taken}» already exists in «{group_name}»."
        )));
    }
    for name in &names {
        state.apply_event(DomainEvent::SlotAdded {
            group_id: group_id.clone(),
            slot_id: uuid::Uuid::new_v4().to_string(),
            slot_name: name.clone(),
            place: (people > 1).then(|| slot_name.clone()),
        })?;
    }
    state.save(&ctx.state_path).await?;
    Ok(Some(if people > 1 {
        format!(
            "✅ Added «{slot_name}» to «{group_name}» for {people} people: {}. \
             Rooms and weights given for «{slot_name}» go to all of them.",
            names.join(", ")
        )
    } else {
        format!("✅ Added slot «{slot_name}» to «{group_name}».")
    }))
}

// ── Admin: !groups slot remove <group> <slot_name> ───────────────────────────────────

pub(crate) async fn cmd_removeslot(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    require_admin(ctx, sender)?;
    let (group_name, slot_name) = match (args.first(), args.get(1..).map(|s| s.join(" "))) {
        (Some(g), Some(s)) if !s.is_empty() => (g.to_string(), s),
        _ => return Ok(Some("💡 Usage: !groups slot remove <group> <slot>".into())),
    };
    let mut state = ctx.state.lock().await;
    let (group_id, slot_ids) = match state.group_by_name(&group_name) {
        Some(g) => match g.slots_at(&slot_name) {
            ids if !ids.is_empty() => (g.id.clone(), ids),
            _ => {
                return Ok(Some(format!(
                    "Slot «{slot_name}» not found in «{group_name}»."
                )))
            }
        },
        None => return Ok(Some(group_not_found(&group_name))),
    };
    for slot_id in slot_ids {
        state.apply_event(DomainEvent::SlotRemoved {
            group_id: group_id.clone(),
            slot_id,
        })?;
    }
    state.save(&ctx.state_path).await?;
    Ok(Some(format!(
        "✅ Removed slot «{slot_name}» from «{group_name}»."
    )))
}

// ── Admin: !groups room add <group> [<slot>] <room> ──────────────────────────────────
//
// If the group has slots and the second argument matches a slot name, the room
// is added to that slot.  Otherwise the room is added to the group directly
// (single-slot mode, or a group-level room for backwards compatibility).

pub(crate) async fn cmd_addroom(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    require_admin(ctx, sender)?;
    if args.len() < 2 {
        return Ok(Some(
            "💡 Usage: !groups room add <group> [<slot>] <room>".into(),
        ));
    }
    let group_name = args[0].to_string();
    let mut state = ctx.state.lock().await;
    let group_id = match state.group_by_name(&group_name) {
        Some(g) => g.id.clone(),
        None => return Ok(Some(group_not_found(&group_name))),
    };

    // Detect slot targeting: if args[1] names a slot (or a place several
    // slots share) and there are more args, route to it.
    let (slot_ids, room_name) = {
        let g = state.group_by_id(&group_id).unwrap();
        if args.len() >= 3 {
            match g.slots_at(args[1]) {
                ids if !ids.is_empty() => {
                    (ids.into_iter().map(Some).collect(), args[2..].join(" "))
                }
                _ => (vec![None], args[1..].join(" ")),
            }
        } else if g.is_multi_slot() {
            return Ok(Some(format!(
                "«{group_name}» has slots. Usage: !groups room add \"{group_name}\" <slot> <room>.\nSlots: {}",
                g.slots.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join(", ")
            )));
        } else {
            (vec![None], args[1..].join(" "))
        }
    };

    for slot_id in slot_ids {
        state.apply_event(DomainEvent::RoomAdded {
            group_id: group_id.clone(),
            slot_id,
            room_name: room_name.clone(),
        })?;
    }
    state.save(&ctx.state_path).await?;
    Ok(Some(format!("✅ Added room «{room_name}».")))
}

// ── Admin: !groups room remove <group> [<slot>] <room> ───────────────────────────────

pub(crate) async fn cmd_removeroom(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    require_admin(ctx, sender)?;
    if args.len() < 2 {
        return Ok(Some(
            "💡 Usage: !groups room remove <group> [<slot>] <room>".into(),
        ));
    }
    let group_name = args[0].to_string();
    let mut state = ctx.state.lock().await;
    let group_id = match state.group_by_name(&group_name) {
        Some(g) => g.id.clone(),
        None => return Ok(Some(group_not_found(&group_name))),
    };

    let (slot_ids, room_name) = {
        let g = state.group_by_id(&group_id).unwrap();
        match g.slots_at(args[1]) {
            ids if args.len() >= 3 && !ids.is_empty() => {
                (ids.into_iter().map(Some).collect(), args[2..].join(" "))
            }
            _ => (vec![None], args[1..].join(" ")),
        }
    };

    for slot_id in slot_ids {
        state.apply_event(DomainEvent::RoomRemoved {
            group_id: group_id.clone(),
            slot_id,
            room_name: room_name.clone(),
        })?;
    }
    state.save(&ctx.state_path).await?;
    Ok(Some(format!(
        "✅ Removed room «{room_name}» from «{group_name}»."
    )))
}

// ── Admin: !groups weight <group> <room> <weight> ────────────────────────────

pub(crate) async fn cmd_setroomweight(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    require_admin(ctx, sender)?;
    let (group_name, room_name, weight_str) =
        match (args.first(), args.get(1), args.get(2)) {
            (Some(g), Some(r), Some(w)) => (*g, *r, *w),
            _ => return Ok(Some(
                "💡 Usage: !groups weight <group> <room> <factor>  (e.g. 2.0 for twice the load)"
                    .into(),
            )),
        };
    let weight: f64 = match weight_str.parse() {
        Ok(w) if w > 0.0 => w,
        _ => {
            return Ok(Some(
                "Weight must be a positive number (e.g. 1.5 or 0.5).".into(),
            ))
        }
    };
    let mut state = ctx.state.lock().await;
    let Some(g) = state.group_by_name(group_name) else {
        return Ok(Some(group_not_found(group_name)));
    };
    // The room at group level, else in every slot that has it (all the
    // slots of a place, say), canonicalized from the stored name.
    let stored = |rooms: &[String]| {
        rooms
            .iter()
            .find(|r| r.eq_ignore_ascii_case(room_name))
            .cloned()
    };
    let targets: Vec<(Option<crate::domain::SlotId>, String)> = match stored(&g.room_names) {
        Some(room) => vec![(None, room)],
        None => g
            .slots
            .iter()
            .filter_map(|s| stored(&s.room_names).map(|room| (Some(s.id.clone()), room)))
            .collect(),
    };
    let group_id = g.id.clone();
    let Some(canonical) = targets.first().map(|(_, room)| room.clone()) else {
        return Ok(Some(format!(
            "Room «{room_name}» not found in «{group_name}»."
        )));
    };
    for (slot_id, room) in targets {
        state.apply_event(DomainEvent::RoomWeightSet {
            group_id: group_id.clone(),
            slot_id,
            room_name: room,
            weight,
        })?;
    }
    state.save(&ctx.state_path).await?;
    Ok(Some(format!(
        "✅ Room «{canonical}» in «{group_name}» weight set to {weight:.2}×."
    )))
}

// ── Admin: !groups house <group> on|off ──────────────────────────────────────

/// `!groups house <group> on|off`: a house-wide group has every resident as
/// a member, kept so by the bot (`house`); off makes it an ordinary group
/// with the members it has.
pub(crate) async fn cmd_groups_house(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    require_admin(ctx, sender)?;
    const USAGE: &str =
        "💡 Usage: !groups house <group> on|off · on: everyone living here is in it, in turn";
    let (group_name, on) = match args {
        [group, on] if on.eq_ignore_ascii_case("on") => (*group, true),
        [group, off] if off.eq_ignore_ascii_case("off") => (*group, false),
        _ => return Ok(Some(USAGE.into())),
    };
    let mut state = ctx.state.lock().await;
    let Some(group) = state.group_by_name(group_name).cloned() else {
        return Ok(Some(group_not_found(group_name)));
    };
    if on && group.directory_group.is_some() {
        return Ok(Some(format!(
            "📇 «{}» follows the house directory; it can't be for the whole house too \
             (!groups directory {} off first).",
            group.name, group.name
        )));
    }
    if group.house_wide == on {
        return Ok(Some(format!(
            "«{}» is {} house-wide. No changes made.",
            group.name,
            if on { "already" } else { "not" }
        )));
    }
    state.apply_event(DomainEvent::HouseWideSet {
        group_id: group.id.clone(),
        house_wide: on,
        excused: Vec::new(),
        added: Vec::new(),
    })?;
    let changes = crate::house::sync(ctx, &mut state, crate::house::Leavers::Go)?;
    let group = state.group_by_id(&group.id).cloned().unwrap_or(group);
    let next = next_assignment_summary(&state, &group.id);
    state.save(&ctx.state_path).await?;
    Ok(Some(if on {
        let joined: usize = changes.iter().map(|c| c.joined.len()).sum();
        format!(
            "🏠 «{}» is for the whole house now: everyone in a group is in it ({} joined), \
             newcomers too; who leaves their last group leaves it. \
             !member remove excuses someone, !member add adds someone in no other group.\n\
             Turns are given with everyone's other duties in view: nobody gets two in one week \
             if it can be helped.\n{next}",
            group.name, joined
        )
    } else {
        format!(
            "«{}» is an ordinary group again, with its {} members.",
            group.name,
            group.member_ids.len()
        )
    }))
}

// ── Admin: !groups weight <group> <weight> ───────────────────────────────────

pub(crate) async fn cmd_setgroupweight(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    require_admin(ctx, sender)?;
    let (group_name, weight_str) = match (args.first(), args.get(1)) {
        (Some(g), Some(w)) => (*g, *w),
        _ => {
            return Ok(Some(
                "💡 Usage: !groups weight <group> <factor>  (e.g. 2.0 for twice the load)".into(),
            ))
        }
    };
    let weight: f64 = match weight_str.parse() {
        Ok(w) if w > 0.0 => w,
        _ => {
            return Ok(Some(
                "Weight must be a positive number (e.g. 1.5 or 0.5).".into(),
            ))
        }
    };
    let mut state = ctx.state.lock().await;
    let group_id = match state.group_by_name(group_name) {
        Some(g) => g.id.clone(),
        None => return Ok(Some(group_not_found(group_name))),
    };
    state.apply_event(DomainEvent::GroupWeightSet { group_id, weight })?;
    state.save(&ctx.state_path).await?;
    Ok(Some(format!(
        "✅ «{group_name}» workload weight set to {weight:.2}×."
    )))
}

// ── Admin: !member away <person> [group] [weeks] ───────────────────────────────────
//
// Records an `Absence`, which `resolver::materialize` reads: for any
// not-yet-frozen due week that falls in the absence range, the person is
// skipped when picking who's next: passed over in place, not removed from
// or requeued in `rotation_queue`, so they keep their turn and are simply
// due again once the absence ends (see `resolver::materialize`'s tests).
//
// Deliberately does NOT touch weeks that are already frozen (existing
// `SlotAssignment`s): same "automatic rotation never rewrites an
// already-frozen week" rule as everywhere else. If the person is already
// assigned for the current week when this is called, that assignment
// stands; get someone else onto it with !takeover, !swap, or !plan assign.

pub(crate) async fn cmd_absent(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    require_admin(ctx, sender)?;
    let person_query = match args.first() {
        Some(u) => u.to_string(),
        None => {
            return Ok(Some(
                "💡 Usage: !member away <person> [weeks]  (default 4)".into(),
            ))
        }
    };

    let mut state = ctx.state.lock().await;
    let person = match lookup_person(&state, &person_query) {
        Ok(Some(p)) => p.clone(),
        Ok(None) => return Ok(Some(format!("❌ {person_query} not found."))),
        Err(ambiguous) => return Ok(Some(ambiguous)),
    };

    // Parse optional weeks (last numeric arg).
    let weeks: u32 = args.iter().rev().find_map(|s| s.parse().ok()).unwrap_or(4);

    let groups = state
        .groups_for_person(&person.id)
        .iter()
        .map(|g| g.id.clone())
        .collect::<Vec<_>>();
    if groups.is_empty() {
        return Ok(Some(format!(
            "{} is not in any group.",
            crate::format::literal(&person.display_name)
        )));
    }

    let (from_y, from_w) = current_iso_week();
    for group_id in &groups {
        state.apply_event(DomainEvent::AbsenceRecorded {
            person_id: person.id.clone(),
            group_id: group_id.clone(),
            from_year: from_y,
            from_week: from_w,
            duration_weeks: weeks,
        })?;
    }
    state.save(&ctx.state_path).await?;

    let end = add_weeks(from_y, from_w, weeks as i64);

    // Weeks already planned stay as they are: point out the ones still on
    // this person so someone can take them over.
    let mut still_planned: Vec<((i32, u32), String)> = state
        .slot_assignments
        .iter()
        .filter(|a| a.person_id.as_deref() == Some(person.id.as_str()))
        .filter(|a| (a.iso_year, a.iso_week) >= (from_y, from_w) && (a.iso_year, a.iso_week) < end)
        .filter_map(|a| {
            let group = state.group_by_id(&a.group_id)?;
            let turn = Turn::new(a.iso_year, a.iso_week, a.shift);
            let duty = Duty {
                group: group.clone(),
                slot_index: a.slot_index,
                turn,
            };
            (!state.is_turn_slot_done(group, a.slot_index, turn)).then(|| {
                (
                    (a.iso_year, a.iso_week),
                    format!("week {} {}", a.iso_week, duty.label()),
                )
            })
        })
        .collect();
    still_planned.sort();
    let note = if still_planned.is_empty() {
        String::new()
    } else {
        format!(
            "\n⚠️ Still planned for them: {}. Hand these over with !takeover, !swap or !plan assign.",
            still_planned
                .into_iter()
                .map(|(_, l)| l)
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    Ok(Some(format!(
        "🌴 {} away for {weeks} week{} · back week {} ({}){note}",
        crate::format::literal(&person.display_name),
        if weeks == 1 { "" } else { "s" },
        end.1,
        week_dates(end.0, end.1)
    )))
}

// ── Admin: !member back <person> ─────────────────────────────────────────────────────

pub(crate) async fn cmd_back(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    require_admin(ctx, sender)?;
    let query = match args.first() {
        Some(u) => u.to_string(),
        None => return Ok(Some("💡 Usage: !member back <person>".into())),
    };
    let mut state = ctx.state.lock().await;
    let person_id = match lookup_person(&state, &query) {
        Ok(Some(p)) => p.id.clone(),
        Ok(None) => return Ok(Some(format!("❌ {query} not found."))),
        Err(ambiguous) => return Ok(Some(ambiguous)),
    };
    if !state.absences.iter().any(|a| a.person_id == person_id) {
        return Ok(Some(format!("{query} has no active absence.")));
    }
    state.apply_event(DomainEvent::AbsenceCancelled { person_id })?;
    state.save(&ctx.state_path).await?;
    Ok(Some(format!("✅ {query} is back.")))
}

// ── Admin: !groups rhythm <group> [weekly | <N>x | every <N> | <days…>] ──────
//
// How often a group is cleaned. `2x` splits every due week into two shifts
// (Mon–Tue, Thu–Fri, the other days free), each with its own person from
// the rotation; `every 2` cleans every second week; windows set the shifts
// explicitly (`mon-tue thu-fri`, the first starting Monday), plain weekdays
// set where back-to-back shifts start (`mon thu` = Mon–Wed, Thu–Sun). Parts
// combine with the rhythm set last: `every 2 2x`, or `weekly every 2` to
// start afresh. A change applies from next week; one set for next week can
// still be replaced. Changes that would move an imported, assigned or done
// turn are refused.

pub(crate) async fn cmd_groups_rhythm(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    let usage =
        "💡 Usage: !groups rhythm <group> weekly | <N>x | every <N> | <day-day…> | <weekdays…>  \
                 (e.g. `2x` = Mon–Tue + Thu–Fri, `every 2`, `mon-tue thu-fri`, `mon thu`)";
    let Some((&group_name, spec)) = args.split_first() else {
        return Ok(Some(usage.into()));
    };
    let mut state = ctx.state.lock().await;
    let Some(group) = state.group_by_name(group_name).cloned() else {
        return Ok(Some(group_not_found(group_name)));
    };
    if spec.is_empty() {
        return Ok(Some(format!(
            "«{}» is cleaned {}.\n{usage}",
            group.name,
            group.rhythm.describe_on(crate::state::today())
        )));
    }
    require_admin(ctx, sender)?;

    let rhythm = match parse_rhythm(&group.rhythm, spec) {
        Ok(r) => r,
        Err(e) => return Ok(Some(format!("{e}\n{usage}"))),
    };
    if rhythm.shifts() == group.rhythm.shifts()
        && rhythm.every_weeks() == group.rhythm.every_weeks()
    {
        return Ok(Some(format!(
            "«{}» is already cleaned {}.",
            group.name,
            rhythm.describe()
        )));
    }
    if let Err(e) = apply_rhythm_change(ctx, &mut state, &group.id, rhythm.clone()) {
        return Ok(Some(format!("⚠️ {e}")));
    }
    let next = next_assignment_summary(&state, &group.id);
    state.save(&ctx.state_path).await?;
    Ok(Some(format!(
        "✅ «{}» will be cleaned {} from next week.\n\
         This week's dates and duties stay unchanged; future rotation turns were re-planned.\n{next}",
        group.name,
        rhythm.describe()
    )))
}

/// Apply a rhythm spec to `current`: `weekly`, `daily`, `<N>x`, `every <N>
/// [weeks]`, weekday names.
pub(crate) fn parse_rhythm(
    current: &crate::rhythm::Rhythm,
    spec: &[&str],
) -> std::result::Result<crate::rhythm::Rhythm, String> {
    let mut rhythm = current.clone();
    rhythm.previous.clear();
    rhythm.effective_from = None;
    rhythm.every_weeks = Some(current.every_weeks());
    let mut days: Vec<u8> = Vec::new();
    let mut windows = Vec::new();
    let mut i = 0;
    while i < spec.len() {
        let token = spec[i].to_ascii_lowercase();
        if token == "weekly" {
            rhythm = crate::rhythm::Rhythm::weekly();
        } else if token == "daily" {
            rhythm.shift_starts = crate::rhythm::Rhythm::times_per_week(7);
            rhythm.shift_ends.clear();
        } else if token == "every" {
            let n: u32 = spec
                .get(i + 1)
                .and_then(|n| n.parse().ok())
                .filter(|n| (1..=52).contains(n))
                .ok_or("`every` needs a number of weeks (1–52).")?;
            rhythm.every_weeks = Some(n);
            i += 1;
            if spec
                .get(i + 1)
                .is_some_and(|w| w.eq_ignore_ascii_case("weeks") || w.eq_ignore_ascii_case("week"))
            {
                i += 1;
            }
        } else if let Some(n) = token
            .strip_suffix('x')
            .or_else(|| token.strip_suffix('×'))
            .and_then(|n| n.parse::<u8>().ok())
        {
            if !(1..=7).contains(&n) {
                return Err("Between 1x and 7x per week.".into());
            }
            rhythm.shift_starts = crate::rhythm::Rhythm::times_per_week(n);
            rhythm.shift_ends = if n == 2 { vec![1, 4] } else { Vec::new() };
        } else if let Some((start, end)) = token.split_once('-') {
            let start = parse_weekday(start).ok_or("Unknown window start day")?;
            let end = parse_weekday(end).ok_or("Unknown window end day")?;
            if end < start {
                return Err("Windows cannot wrap across weeks.".into());
            }
            windows.push((start, end));
        } else if let Some(day) = parse_weekday(&token) {
            days.push(day);
        } else {
            return Err(format!("Don't understand «{}».", spec[i]));
        }
        i += 1;
    }
    if !windows.is_empty() {
        windows.sort_unstable();
        if !days.is_empty() || windows[0].0 != 0 || windows.windows(2).any(|w| w[0].1 >= w[1].0) {
            return Err("Use non-overlapping windows, starting on Monday: mon-tue thu-fri.".into());
        }
        rhythm.shift_starts = windows.iter().map(|w| w.0).collect();
        rhythm.shift_ends = windows.iter().map(|w| w.1).collect();
    }
    if !days.is_empty() {
        days.push(0);
        days.sort_unstable();
        days.dedup();
        rhythm.shift_starts = if days.len() == 1 { Vec::new() } else { days };
        rhythm.shift_ends.clear();
    }
    if rhythm.shift_count() == 1 && rhythm.shift_ends.is_empty() {
        rhythm.shift_starts = Vec::new();
    }
    Ok(rhythm)
}
