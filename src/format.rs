//! Message formatting, on the fleet's outbound port (`mxbot_common::format`).
//!
//! Two ways to show a Matrix user, both rendered as a user pill:
//!   * `@user:server` (`view::mention`). A pill *and* an `m.mentions`
//!     entry: notifies them. For messages addressed to someone (the weekly
//!     plan, reminders, swap requests).
//!   * `[name](https://matrix.to/#/@user:server)` (`view::user_link`). The
//!     same pill, no `m.mentions` entry: notifies nobody. For read-only views.
//!
//! The texts are the bot's own markup ([`Text::trusted_markup`]). A value from outside (a
//! display name, what someone typed) goes in through [`literal`]: shown as it is.
//!
//! `m.mentions` is always set, even empty: an event without it falls back to the legacy push
//! rules, which highlight anyone whose display name or username merely appears in the body.
//! The names in a plan, say.

use std::collections::HashMap;

#[cfg(test)]
use mxbot_common::matrix_sdk::ruma::events::Mentions;
use mxbot_common::matrix_sdk::ruma::{events::room::message::RoomMessageEventContent, OwnedUserId};

// Display names: `crate::names` (room member, global profile, stored name).
pub use mxbot_common::format::{extract_mxids, literal, Message, Text};
// The old path, kept for tests that compare with it.
#[cfg(test)]
pub use mxbot_common::format::{mentionify, mentionify_with_names};

/// `text` (the bot's markup) as a message: notifies exactly who it mentions with `@user:server`.
pub fn message(text: &str) -> Message {
    Message::text(Text::new().trusted_markup(quoted_as_is(text)))
}

/// [`message`] as event content: a command's answer, sent by whoever handles the command.
pub fn content(text: &str) -> RoomMessageEventContent {
    message(text).render(None)
}

/// [`message`] with its pills labelled by `names` (Matrix ID → display name).
pub fn named(text: &str, names: &HashMap<String, String>) -> Message {
    Message::text(Text::new().trusted_markup(quoted_as_is(text)).names(names))
}

/// `text` with what it quotes in «…» shown as it is ([`literal`]): what someone typed («Bath
/// 2»), a name from the directory or a group's name, never markup or a mention.
fn quoted_as_is(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('«') {
        let after = &rest[open + '«'.len_utf8()..];
        let Some(close) = after.find('»') else {
            break;
        };
        out.push_str(&rest[..open + '«'.len_utf8()]);
        out.push_str(&literal(&after[..close]));
        out.push('»');
        rest = &after[close + '»'.len_utf8()..];
    }
    out.push_str(rest);
    out
}

/// `text` with its pills labelled by `names`, notifying exactly `notify` (Matrix IDs; not
/// everyone it shows: a plan names people who are done too).
pub fn addressed(text: &str, names: &HashMap<String, String>, notify: &[String]) -> Message {
    named(text, names).notify_only(notify.iter().filter_map(|s| s.parse::<OwnedUserId>().ok()))
}

/// The old path's "notify exactly who `content` mentions", for tests that compare with it.
#[cfg(test)]
pub fn intentional(mut content: RoomMessageEventContent) -> RoomMessageEventContent {
    content.mentions.get_or_insert_with(Mentions::new);
    content
}

/// The old path's "notify nobody", for tests that compare with it.
#[cfg(test)]
pub fn quiet(mut content: RoomMessageEventContent) -> RoomMessageEventContent {
    content.mentions = Some(Mentions::new());
    content
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_edit_notifies_only_who_is_new_and_a_quiet_one_nobody() {
        use mxbot_common::matrix_sdk::ruma::{
            events::room::message::ReplacementMetadata, owned_event_id, owned_user_id,
        };
        let text = "⬜ @alice:example.org\n⬜ @bob:example.org";
        let before = Mentions::with_user_ids([owned_user_id!("@alice:example.org")]);
        let edit = |content: RoomMessageEventContent| {
            let metadata = ReplacementMetadata::new(owned_event_id!("$plan"), Some(before.clone()));
            serde_json::to_value(content.make_replacement(metadata)).unwrap()
        };
        // A takeover put Bob on the plan: he is told, Alice not again.
        let json = edit(intentional(mentionify(text)));
        assert_eq!(
            json["m.mentions"],
            serde_json::json!({ "user_ids": ["@bob:example.org"] })
        );
        let json = edit(quiet(mentionify(text)));
        assert_eq!(json["m.mentions"], serde_json::json!({}));
        assert_eq!(json["m.new_content"]["m.mentions"], serde_json::json!({}));
    }

    #[test]
    fn only_mxid_pills_notify_and_m_mentions_is_always_set() {
        let mention = intentional(mentionify("⬜ @mia:example.org"));
        let ids: Vec<String> = mention
            .mentions
            .unwrap()
            .user_ids
            .iter()
            .map(|u| u.to_string())
            .collect();
        assert_eq!(ids, ["@mia:example.org"]);

        let link = intentional(mentionify(
            "⬜ [mia](https://matrix.to/#/@mia:example.org) · Dan",
        ));
        assert!(link.mentions.as_ref().unwrap().user_ids.is_empty());
        let json = serde_json::to_value(&link).unwrap();
        assert_eq!(json["m.mentions"], serde_json::json!({}));
        assert_eq!(json["body"], "⬜ mia · Dan");
        assert_eq!(
            json["formatted_body"],
            r#"⬜ <a href="https://matrix.to/#/@mia:example.org">mia</a> · Dan"#
        );
    }
}
