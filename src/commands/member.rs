//! Member commands: !done, `!stats <person>`, !join, !leave.

use super::*;

// ── !done [group] ─────────────────────────────────────────────────────────────
//
// Marks the sender's own open turns of this week. Those that have started,
// or the next one if none has (see `markable_duties`). With a group named,
// only that group; a member of a group without slots may also mark its
// running turn for someone else (credit goes to whoever marks it). With
// their own shift still to come and the running one of the same slot open,
// they swap onto the running one (`trades`), told in the cleaning room.

pub(crate) async fn cmd_done(
    ctx: &BotContext,
    sender: &OwnedUserId,
    room: &Room,
    args: &[&str],
) -> Result<Option<String>> {
    let (reply, swapped) = mark_done(ctx, sender, args).await?;
    if let (Some(trade), Some(main)) = (swapped, room.client().get_room(&ctx.room_id)) {
        crate::trades::post_early_swap(
            ctx,
            &main,
            sender.as_str(),
            trade,
            None,
            &mxbot_common::send::SendKey::fresh(),
        )
        .await;
    }
    Ok(reply)
}

/// `!done` without telling anyone in the room: the answer, and the early
/// swap made, if one was.
pub(crate) async fn mark_done(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<(Option<String>, Option<crate::state::Trade>)> {
    let current = current_iso_week();
    let mut state = ctx.state.lock().await;

    let Some(sender_person_id) = state
        .person_by_matrix_id(sender.as_str())
        .map(|p| p.id.clone())
    else {
        return Ok((
            Some("❌ You're not on the plan yet.\n👉 !mygroups to join a group.".into()),
            None,
        ));
    };

    let group = if args.is_empty() {
        None
    } else {
        let name = args.join(" ");
        match state.group_by_name(&name) {
            Some(g) => Some(g.clone()),
            None => return Ok((Some(group_not_found(&name)), None)),
        }
    };

    let mut duties = markable_duties(
        &state,
        &sender_person_id,
        current,
        group.as_ref().map(|g| &g.id),
    );
    if duties.is_empty() {
        if let Some((trade, cleaned)) = crate::trades::swap_early(
            &mut state,
            &sender_person_id,
            sender.as_str(),
            current,
            group.as_ref().map(|g| &g.id),
            crate::state::today(),
        )? {
            state.save(&ctx.state_path).await?;
            let moved = crate::trades::moved(&state, &trade).join(", ");
            let labels: Vec<String> = cleaned.iter().map(Duty::label).collect();
            let reply = format!(
                "✨ Cleaned: {}. Thanks!\n🔄 Your own shift was still to come, so you swapped: \
                 {moved} takes it now.",
                labels.join(", ")
            );
            return Ok((Some(reply), Some(trade)));
        }
        // Covering for someone: a member of a group without slots may mark
        // its running turn (or, bare, their only such group's).
        let covering: Vec<CleaningGroup> = match &group {
            Some(g) => vec![g.clone()],
            None => state
                .groups_for_person(&sender_person_id)
                .into_iter()
                .filter(|g| g.is_active && !g.is_multi_slot())
                .filter(|g| state.current_turn(g).is_some())
                .cloned()
                .collect(),
        };
        match covering.as_slice() {
            [g] if !g.is_multi_slot() && g.member_ids.contains(&sender_person_id) => {
                if let Some(turn) = state.current_turn(g) {
                    if state.is_turn_done(g, turn) {
                        return Ok((
                            Some(format!(
                                "✅ Already done: {}",
                                Duty {
                                    group: g.clone(),
                                    slot_index: 0,
                                    turn
                                }
                                .label()
                            )),
                            None,
                        ));
                    }
                    duties.push(Duty {
                        group: g.clone(),
                        slot_index: 0,
                        turn,
                    });
                }
            }
            [g] if !g.member_ids.contains(&sender_person_id) => {
                return Ok((
                    Some(format!("❌ You are not a member of «{}».", g.name)),
                    None,
                ))
            }
            [g] if g.is_multi_slot() => {
                return Ok((
                    Some(format!(
                "You have no open slot in «{}» this week. (!take {} <slot> to take one over.)",
                g.name, g.name
            )),
                    None,
                ))
            }
            _ if state.groups_for_person(&sender_person_id).is_empty() => {
                return Ok((Some("🤷 You are not in any cleaning group.".into()), None))
            }
            _ => {}
        }
    }
    if duties.is_empty() {
        return Ok((
            Some(
                "Nothing open for you this week. (!status shows who cleans what; \
             !done <group> marks a group you cleaned for someone else.)"
                    .into(),
            ),
            None,
        ));
    }

    mark_duties_done(&mut state, &sender_person_id, &duties)?;
    state.save(&ctx.state_path).await?;
    let labels: Vec<String> = duties.iter().map(Duty::label).collect();
    Ok((
        Some(format!("✨ Cleaned: {}. Thanks!", labels.join(", "))),
        None,
    ))
}

// ── !stats <person> ────────────────────────────────────────────────────────────

pub(crate) async fn cmd_stats(ctx: &BotContext, args: &[&str]) -> Result<Option<String>> {
    let state = ctx.state.lock().await;
    let (start_y, start_w) = state.tracking_start();

    // Per-person view.
    if !args.is_empty() {
        let query = args.join(" ");
        let query = query.as_str();
        let person_id = match lookup_person(&state, query) {
            Ok(Some(p)) => p.id.clone(),
            Ok(None) => return Ok(Some(format!("❌ Person «{query}» not found."))),
            Err(ambiguous) => return Ok(Some(ambiguous)),
        };
        let ps = match analytics::person_stats(&state, &person_id) {
            Some(s) => s,
            None => return Ok(Some(format!("{query} is not in any cleaning group."))),
        };
        let mut completions: Vec<_> = state
            .completions
            .iter()
            .filter(|c| c.completed_by_id == person_id && !c.skipped)
            .collect();
        completions.sort_by_key(|c| std::cmp::Reverse(c.completed_at));
        let pct = (ps.completion_rate * 100.0).round() as u32;
        let streak_str = if ps.streak >= 2 {
            format!(" 🔥{}", ps.streak)
        } else {
            String::new()
        };
        let mut lines = vec![
            format!(
                "📊 **Stats** · {} · since W{start_w} ({})",
                crate::format::literal(&ps.display_name),
                week_dates(start_y, start_w)
            ),
            format!("Groups: {}", ps.group_names),
            format!(
                "Own turns cleaned: {}/{} ({}%){streak_str}",
                ps.completed, ps.due_weeks, pct
            ),
            format!(
                "Missed: {} · Skipped: {} · Helped others: {}",
                ps.missed, ps.skipped, ps.helped
            ),
        ];
        if ps.swaps_given > 0 || ps.swaps_taken > 0 {
            lines.push(format!(
                "Swaps: given {} · taken {}",
                ps.swaps_given, ps.swaps_taken
            ));
        }
        if let Some(last) = completions.first() {
            lines.push(format!(
                "Last: week {} ({})",
                last.iso_week,
                week_dates(last.iso_year, last.iso_week)
            ));
        }
        if completions.len() > 1 {
            lines.push("Recent:".into());
            for c in completions.iter().take(5) {
                let gname = state
                    .group_by_id(&c.group_id)
                    .map(|g| g.name.as_str())
                    .unwrap_or("?");
                lines.push(format!(
                    "  • {gname} · week {} ({})",
                    c.iso_week,
                    week_dates(c.iso_year, c.iso_week)
                ));
            }
        }
        return Ok(Some(lines.join("\n")));
    }

    Ok(Some(
        "💡 Usage: !stats [person | group | fairness | load]".into(),
    ))
}

// ── !mygroups ────────────────────────────────────────────────────────────

/// `!help post` (admin). The help board, with its buttons, in the cleaning
/// room (see `help_board`).
pub(crate) async fn cmd_help_post(
    ctx: &BotContext,
    sender: &OwnedUserId,
    room: &Room,
) -> Result<Option<RoomMessageEventContent>> {
    require_admin(ctx, sender)?;
    let Some(cleaning_room) = room.client().get_room(&ctx.room_id) else {
        return Ok(Some(format::content("❌ I'm not in the cleaning room.")));
    };
    crate::help_board::post(ctx, &cleaning_room).await?;
    // In the room the board speaks for itself; a direct chat gets word.
    Ok((room.room_id() != ctx.room_id)
        .then(|| format::content("✅ Help board posted in the cleaning room.")))
}

/// `!mygroups`: the group selector again (the welcome, the first time).
pub(crate) async fn cmd_mygroups(
    ctx: &BotContext,
    sender: &OwnedUserId,
    room: &Room,
) -> Result<Option<RoomMessageEventContent>> {
    let welcome = !ctx
        .state
        .lock()
        .await
        .greeted_users
        .contains(sender.as_str());
    crate::onboarding::post_selector(
        ctx,
        room,
        sender.as_str(),
        welcome,
        &mxbot_common::send::SendKey::fresh(),
    )
    .await?;
    Ok(None)
}

// ── !member welcome <person> ─────────────────────────────────────────────

/// `!member welcome <name | @user:server>` (admin). The full welcome with
/// the group list for someone, in the cleaning room, even if they've had
/// it before. It replaces their previous list, like `!mygroups`.
pub(crate) async fn cmd_member_welcome(
    ctx: &BotContext,
    sender: &OwnedUserId,
    room: &Room,
    args: &[&str],
) -> Result<Option<RoomMessageEventContent>> {
    require_admin(ctx, sender)?;
    let target = {
        let mut state = ctx.state.lock().await;
        match welcome_target(&state, &args.join(" ")) {
            Ok(mxid) => {
                crate::onboarding::claim_welcome(&mut state, &mxid);
                state.save(&ctx.state_path).await?;
                mxid
            }
            Err(why) => return Ok(Some(format::content(&why))),
        }
    };
    let Some(cleaning_room) = room.client().get_room(&ctx.room_id) else {
        return Ok(Some(format::content("❌ I'm not in the cleaning room.")));
    };
    crate::onboarding::post_selector(
        ctx,
        &cleaning_room,
        &target,
        true,
        &mxbot_common::send::SendKey::fresh(),
    )
    .await?;
    // In the room the welcome speaks for itself; a direct chat gets word.
    Ok((room.room_id() != ctx.room_id).then(|| {
        format::content(&format!(
            "✅ Welcome sent to {}.",
            crate::view::user_id_link(&target)
        ))
    }))
}

/// Whom `!member welcome <query>` is for: a known person with Matrix, or
/// any valid Matrix ID (someone who isn't on the plan yet). `Err` is the
/// reply when there's nobody to send it to.
pub(crate) fn welcome_target(
    state: &crate::state::State,
    query: &str,
) -> std::result::Result<String, String> {
    if query.is_empty() {
        return Err("💡 Usage: !member welcome <name | @user:server>".into());
    }
    match lookup_person(state, query)? {
        Some(person) => person.matrix_id.clone().ok_or_else(|| {
            format!(
                "🔗 {} has no Matrix account. Link one first (!member link).",
                crate::format::literal(&person.display_name)
            )
        }),
        None if query.starts_with('@') => {
            validate_matrix_user_id(query)?;
            Ok(query.to_owned())
        }
        None => Err(format!("❌ {query} is not registered.")),
    }
}

// ── !join <group> / !leave <group> ──────────────────────────────────────

pub(crate) async fn cmd_joinfloor(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    let Some(group_name) = args.first() else {
        return Ok(Some("💡 Usage: !join <group>".into()));
    };
    let mut state = ctx.state.lock().await;
    let Some(group_id) = state.group_by_name(group_name).map(|g| g.id.clone()) else {
        return Ok(Some(group_not_found(group_name)));
    };
    let reply = match join_group(ctx, &mut state, sender.as_str(), &group_id)? {
        Ok(summary) => format!(
            "✅ You joined {}\n{summary}",
            group_name_of(&state, &group_id)
        ),
        Err(why) => return Ok(Some(why)),
    };
    state.save(&ctx.state_path).await?;
    Ok(Some(reply))
}

pub(crate) async fn cmd_leavefloor(
    ctx: &BotContext,
    sender: &OwnedUserId,
    args: &[&str],
) -> Result<Option<String>> {
    let Some(group_name) = args.first() else {
        return Ok(Some("💡 Usage: !leave <group>".into()));
    };
    let mut state = ctx.state.lock().await;
    if state.person_by_matrix_id(sender.as_str()).is_none() {
        return Ok(Some("❌ You are not registered in any group.".into()));
    }
    let Some(group_id) = state.group_by_name(group_name).map(|g| g.id.clone()) else {
        return Ok(Some(group_not_found(group_name)));
    };
    let confirmed = args
        .get(1)
        .is_some_and(|a| a.eq_ignore_ascii_case("confirm"));
    if !confirmed {
        if let Some(turns) = leave_needs_confirmation(&state, sender.as_str(), &group_id) {
            let name = group_name_of(&state, &group_id);
            let typed = if name.contains(char::is_whitespace) {
                format!("\"{name}\"")
            } else {
                name.clone()
            };
            return Ok(Some(format!(
                "⚠️ Leaving «{name}» hands your turns there ({turns}) on to others.\n\
                 👉 To leave: !leave {typed} confirm"
            )));
        }
    }
    let reply = match leave_group(ctx, &mut state, sender.as_str(), &group_id)? {
        Ok(summary) => format!(
            "👋 You left {}\n{summary}",
            group_name_of(&state, &group_id)
        ),
        Err(why) => return Ok(Some(why)),
    };
    state.save(&ctx.state_path).await?;
    Ok(Some(reply))
}

/// A Matrix user joins a group on their own (`!join`, the group selector):
/// their person is created if it doesn't exist yet (never a second one)
/// and the rotation re-planned from the next cycle (`apply_group_join`).
/// `Ok(summary)` for the reply, `Err(why)` when nothing changed.
pub(crate) fn join_group(
    ctx: &BotContext,
    state: &mut crate::state::State,
    mxid: &str,
    group_id: &GroupId,
) -> Result<std::result::Result<String, String>> {
    if !state.group_by_id(group_id).is_some_and(|g| g.is_active) {
        return Ok(Err("⚠️ This group is paused.".into()));
    }
    if let Some(why) =
        house_wide_refusal(state, group_id).or_else(|| directory_refusal(state, group_id))
    {
        return Ok(Err(why));
    }
    // PersonCreated is idempotent: safe even if this Matrix user already exists.
    state.apply_event(DomainEvent::PersonCreated {
        person_id: uuid::Uuid::new_v4().to_string(),
        display_name: mxid.to_owned(),
        matrix_id: Some(mxid.to_owned()),
    })?;
    let person_id = state
        .person_by_matrix_id(mxid)
        .map(|p| p.id.clone())
        .ok_or_else(|| anyhow::anyhow!("no person for {mxid} after PersonCreated"))?;
    if state.is_member(group_id, &person_id) {
        return Ok(Err(format!(
            "You are already in «{}».",
            group_name_of(state, group_id)
        )));
    }
    let replanned_from = apply_group_join(ctx, state, group_id, &person_id)?;
    Ok(Ok(join_summary(
        state,
        group_id,
        &person_id,
        replanned_from,
    )))
}

/// Whether `mxid` leaving `group_id` on their own needs a second yes (the
/// group selector's ✅, `!leave <group> confirm`): when the leave would go
/// through and hand on turns of theirs, those ("Week 45 · 2 – 8 Nov, Week
/// 53 · …"). A stray tap once gave someone's turn to a person with the
/// next week already (2026-10-15).
pub(crate) fn leave_needs_confirmation(
    state: &crate::state::State,
    mxid: &str,
    group_id: &GroupId,
) -> Option<String> {
    if house_wide_refusal(state, group_id)
        .or_else(|| directory_refusal(state, group_id))
        .is_some()
    {
        return None;
    }
    let group = state.group_by_id(group_id)?;
    let person_id = state
        .person_by_matrix_id(mxid)
        .map(|p| p.id.clone())
        .filter(|pid| group.member_ids.contains(pid))?;
    if !current_open_assignments(state, group_id, &person_id).is_empty() {
        return None;
    }
    let current = crate::state::current_iso_week();
    let mut turns: Vec<Turn> = state
        .slot_assignments
        .iter()
        .filter(|a| {
            a.group_id == *group_id
                && a.person_id.as_ref() == Some(&person_id)
                && (a.iso_year, a.iso_week) > current
        })
        .map(|a| Turn::new(a.iso_year, a.iso_week, a.shift))
        .collect();
    if turns.is_empty() {
        return None;
    }
    turns.sort();
    let mut named: Vec<String> = turns
        .iter()
        .take(3)
        .map(|t| crate::view::turn_label(*t, &group.rhythm))
        .collect();
    if turns.len() > 3 {
        named.push(format!("{} more", turns.len() - 3));
    }
    Some(named.join(", "))
}

/// A Matrix user leaves a group on their own (`!leave`, the group
/// selector): refused while their turn of this week is still open; their
/// upcoming turns are handed on (`apply_group_departure`). `Ok(summary)`
/// for the reply, `Err(why)` when nothing changed.
pub(crate) fn leave_group(
    ctx: &BotContext,
    state: &mut crate::state::State,
    mxid: &str,
    group_id: &GroupId,
) -> Result<std::result::Result<String, String>> {
    let group_name = group_name_of(state, group_id);
    if let Some(why) =
        house_wide_refusal(state, group_id).or_else(|| directory_refusal(state, group_id))
    {
        return Ok(Err(why));
    }
    let Some(person_id) = state
        .person_by_matrix_id(mxid)
        .map(|p| p.id.clone())
        .filter(|pid| state.is_member(group_id, pid))
    else {
        return Ok(Err(format!("❌ You are not in «{group_name}».")));
    };
    let open = current_open_assignments(state, group_id, &person_id);
    if !open.is_empty() {
        return Ok(Err(format!(
            "❌ You cannot leave «{group_name}» while your current assignment is open ({}). \
             Complete or skip it first.",
            open.join(", ")
        )));
    }
    state.apply_event(DomainEvent::PersonLeftGroup {
        person_id: person_id.clone(),
        group_id: group_id.clone(),
    })?;
    let departure = apply_group_departure(ctx, state, &person_id, group_id)?;
    Ok(Ok(departure_summary(state, group_id, &departure)))
}

/// Why nobody joins or leaves a group that follows the house directory on their own: it is
/// who is in that group there (a kitchen, `directory::reconcile`).
fn directory_refusal(state: &crate::state::State, group_id: &GroupId) -> Option<String> {
    let group = state.group_by_id(group_id)?;
    let wanted = group.directory_group.as_deref()?;
    Some(format!(
        "📇 «{}» is whoever is in «{wanted}» in the house directory. Moved? The admins change \
         it there, and the plan follows.",
        group.name
    ))
}

/// Why nobody joins or leaves a house-wide group on their own: everyone
/// living here is in it (`house`), from their first group on.
fn house_wide_refusal(state: &crate::state::State, group_id: &GroupId) -> Option<String> {
    state
        .group_by_id(group_id)
        .filter(|g| g.house_wide)
        .map(|g| {
            format!(
                "🏠 «{}» is for the whole house: everyone in a group is in it, in turn. \
                 Can't take part? An admin can excuse you.",
                g.name
            )
        })
}
