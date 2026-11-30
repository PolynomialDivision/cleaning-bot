//! The bot's private chats with residents: one per account, kept in `state.json`
//! (`private_chats`, as it is), found, checked, opened, invited to again and greeted on joining
//! through the fleet's register (`mxbot_common::private::Chats`) and its one verdict on whether a
//! chat is private. Never from names or `m.direct` hints alone.
//!
//! The bot's own rule on top: a private chat counts only while the bot and its person are in the
//! cleaning room now, asked of the server. When the server cannot say (the verdict or a
//! membership), nothing is opened, dropped or said in the cleaning room instead: the caller hands
//! the event back for later ([`ask_again`]).

use std::{path::PathBuf, sync::Arc};

use anyhow::Result;
use mxbot_common::{
    dispatch::Outcome,
    matrix_sdk::{
        ruma::{events::room::member::MembershipState, OwnedRoomId, OwnedUserId, RoomId, UserId},
        Client, Room, RoomState,
    },
    private::{self, Found, Kept, Membership, Opened, Privacy},
};
use tokio::sync::Mutex;

use crate::{
    state::{PrivateChat, State},
    BotContext,
};

/// Where the bot keeps its private chats: `private_chats` in `state.json`, by account. A chat
/// whose person was greeted counts as joined; one not greeted yet as not known either way (the
/// register then invites them again to it, or takes it if it is private: as before).
#[derive(Clone)]
pub struct Book {
    state: Arc<Mutex<State>>,
    path: PathBuf,
}

impl private::Book for Book {
    async fn chat_of(&self, user: &UserId) -> Result<Option<Kept>> {
        let state = self.state.lock().await;
        Ok(state.private_chats.get(user.as_str()).and_then(|chat| {
            Some(Kept {
                room: OwnedRoomId::try_from(chat.room_id.as_str()).ok()?,
                joined: chat.greeted.then_some(true),
            })
        }))
    }

    async fn owner_of(&self, room: &RoomId) -> Result<Option<OwnedUserId>> {
        let state = self.state.lock().await;
        Ok(state
            .private_chats
            .iter()
            .find(|(_, chat)| chat.room_id == room.as_str())
            .and_then(|(user, _)| OwnedUserId::try_from(user.as_str()).ok()))
    }

    async fn keep(&self, user: &UserId, room: &RoomId) -> Result<()> {
        let mut state = self.state.lock().await;
        state.private_chats.insert(
            user.to_string(),
            PrivateChat {
                room_id: room.to_string(),
                greeted: false,
            },
        );
        state.save(&self.path).await
    }

    async fn joined(&self, user: &UserId, room: &RoomId) -> Result<bool> {
        let mut state = self.state.lock().await;
        let Some(chat) = state
            .private_chats
            .get_mut(user.as_str())
            .filter(|chat| chat.room_id == room.as_str() && !chat.greeted)
        else {
            return Ok(false);
        };
        chat.greeted = true;
        state.save(&self.path).await?;
        Ok(true)
    }
}

/// The register of the bot's private chats.
pub type Chats = private::Chats<Book>;

impl BotContext {
    /// The register over the bot's private chats, judging with its one verdict: the chat the bot
    /// keeps for someone, or a direct chat they opened with it.
    pub fn chats(&self, client: &Client) -> Chats {
        let book = Book {
            state: Arc::clone(&self.state),
            path: self.state_path.clone(),
        };
        private::Chats::new(client.clone(), self.privacy.clone(), book).finding_direct_chats()
    }
}

/// Whether the bot may talk with someone in a private chat now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Yes,
    No,
    /// The server could not say: ask again later, and do nothing else meanwhile.
    Unsure,
}

/// What a handler returns when the server could not say.
pub fn ask_again() -> Outcome {
    Outcome::RetryIn(private::ASK_AGAIN)
}

/// The bot's own rule: the bot and `account` are in the cleaning room now, as the server says.
pub async fn in_cleaning_room(ctx: &BotContext, client: &Client, account: &UserId) -> Access {
    let Some(bot) = client.user_id() else {
        return Access::No;
    };
    for who in [bot, account] {
        match private::membership_now(client, &ctx.room_id, who).await {
            Membership::Joined => {}
            Membership::NotJoined => return Access::No,
            Membership::Unknown => return Access::Unsure,
        }
    }
    Access::Yes
}

/// `user` and the other accounts of their resident the directory recognises (`directory`).
fn accounts_of(ctx: &BotContext, user: &UserId) -> Vec<OwnedUserId> {
    let mut accounts = vec![user.to_owned()];
    accounts.extend(ctx.recognised(user).into_iter().filter(|a| a != user));
    accounts
}

/// Whether `room` is a private chat of `user`'s resident (`user`, or another account of theirs)
/// the bot may talk in now: private with that account (the one verdict), and the bot and that
/// account in the cleaning room now.
pub async fn check(ctx: &BotContext, room: &Room, user: &UserId) -> Access {
    if room.room_id() == ctx.room_id || room.state() != RoomState::Joined {
        return Access::No;
    }
    let client = room.client();
    let chats = ctx.chats(&client);
    // the chat's own member first, as the bot's store knows the room: a verdict asked about
    // another account first would drop the one held for it
    let mut accounts = accounts_of(ctx, user);
    let mut members = Vec::new();
    for account in &accounts {
        if let Ok(Some(member)) = room.get_member_no_sync(account).await {
            if *member.membership() == MembershipState::Join {
                members.push(account.clone());
            }
        }
    }
    accounts.sort_by_key(|a| !members.contains(a));
    let mut unsure = false;
    for account in &accounts {
        match chats.check(room, account).await {
            Privacy::Private => match in_cleaning_room(ctx, &client, account).await {
                Access::Yes => return Access::Yes,
                Access::Unsure => unsure = true,
                Access::No => {}
            },
            Privacy::Unknown => unsure = true,
            Privacy::NotPrivate(_) => {}
        }
    }
    if unsure {
        Access::Unsure
    } else {
        Access::No
    }
}

/// [`check`] is [`Access::Yes`].
pub async fn authorized(ctx: &BotContext, room: &Room, user: &UserId) -> bool {
    check(ctx, room, user).await == Access::Yes
}

/// The private chat of the first of `accounts` that has one the bot may talk in now: the one the
/// bot keeps for them or a direct chat of theirs (the register), with the bot and that account in
/// the cleaning room now. Unsure while the server could not say for one of them and none is sure.
pub async fn find(ctx: &BotContext, client: &Client, accounts: &[OwnedUserId]) -> Found {
    let chats = ctx.chats(client);
    let mut unsure = false;
    for account in accounts {
        match chats.find(account).await {
            Ok(Found::Private(room)) => match in_cleaning_room(ctx, client, account).await {
                Access::Yes => return Found::Private(room),
                Access::Unsure => unsure = true,
                Access::No => {}
            },
            Ok(Found::Unsure) => unsure = true,
            Ok(Found::None) => {}
            Err(e) => {
                tracing::warn!("Could not read the private chat of {account}: {e:#}");
                unsure = true;
            }
        }
    }
    if unsure {
        Found::Unsure
    } else {
        Found::None
    }
}

/// [`find`] over `user` and the other accounts of their resident: one the bot opened for another
/// account of theirs counts too (their address moved to the account they chose, `directory`).
pub async fn find_for(ctx: &BotContext, client: &Client, user: &UserId) -> Found {
    find(ctx, client, &accounts_of(ctx, user)).await
}

/// `user`'s private chat, opened: one of their resident's ([`find_for`]); else the register
/// invites them again to the one the bot keeps for them (until they joined it), or opens a new
/// one, greeted when they join. Nothing while the server cannot say.
pub async fn open(ctx: &BotContext, client: &Client, user: &UserId) -> Result<Opened> {
    match find_for(ctx, client, user).await {
        Found::Private(room) => Ok(Opened::Existing(room)),
        Found::Unsure => Ok(Opened::Unsure),
        Found::None => ctx.chats(client).open(user).await,
    }
}
