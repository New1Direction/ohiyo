use std::time::Duration;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};

use crate::{
    auth::AuthUser,
    types::{new_id, now_unix, Channel, PublicUser, User},
    AppState,
};

#[derive(Deserialize)]
pub struct UserSearchQuery {
    pub q: String,
}

/// GET /users/search?q=… — find people to DM by username or display name.
pub async fn search_users(
    auth: AuthUser,
    State(state): State<AppState>,
    Query(query): Query<UserSearchQuery>,
) -> Result<Json<Vec<PublicUser>>, (StatusCode, String)> {
    let term = query.q.trim();
    if term.is_empty() {
        return Ok(Json(vec![]));
    }
    // Escape LIKE metacharacters so input matches literally (usernames may contain
    // '_'), then search with an explicit ESCAPE clause.
    let escaped = term
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let pattern = format!("%{escaped}%");
    let prefix = format!("{escaped}%");

    let users: Vec<User> = sqlx::query_as(
        "SELECT * FROM users
         WHERE (username LIKE ? ESCAPE '\\' OR display_name LIKE ? ESCAPE '\\') AND id != ?
           AND is_bot = 0
         ORDER BY
           CASE WHEN username = ? THEN 0 WHEN username LIKE ? ESCAPE '\\' THEN 1 ELSE 2 END,
           length(username)
         LIMIT 20",
    )
    .bind(&pattern)
    .bind(&pattern)
    .bind(&auth.0)
    .bind(term)
    .bind(&prefix)
    .fetch_all(&state.db)
    .await
    .map_err(crate::api::error::internal)?;

    Ok(Json(users.into_iter().map(PublicUser::from).collect()))
}

pub async fn me(
    auth: AuthUser,
    State(state): State<AppState>,
) -> Result<Json<PublicUser>, (StatusCode, String)> {
    let user: User = sqlx::query_as("SELECT * FROM users WHERE id = ?")
        .bind(&auth.0)
        .fetch_one(&state.db)
        .await
        .map_err(|_| (StatusCode::NOT_FOUND, "user not found".into()))?;

    Ok(Json(user.into()))
}

#[derive(Serialize)]
pub struct FriendRelation {
    /// none | pending_outgoing | pending_incoming | friends
    pub status: String,
}

#[derive(Serialize)]
pub struct FriendItem {
    pub user: PublicUser,
    /// pending | accepted
    pub status: String,
    /// incoming/outgoing for pending requests; null for accepted friends.
    pub direction: Option<String>,
    pub updated_at: i64,
}

#[derive(sqlx::FromRow)]
struct FriendshipPairRow {
    requester_id: String,
    addressee_id: String,
    status: String,
}

#[derive(sqlx::FromRow)]
struct FriendshipUserRow {
    id: String,
    username: String,
    display_name: String,
    password_hash: String,
    avatar_url: Option<String>,
    created_at: i64,
    status: String,
    addressee_id: String,
    updated_at: i64,
}

fn relation_status(auth_id: &str, row: Option<FriendshipPairRow>) -> String {
    match row {
        None => "none".to_owned(),
        Some(r) if r.status == "accepted" => "friends".to_owned(),
        Some(r) if r.requester_id == auth_id => "pending_outgoing".to_owned(),
        Some(_) => "pending_incoming".to_owned(),
    }
}

async fn fetch_friendship_pair<'e>(
    db: impl sqlx::SqliteExecutor<'e>,
    a: &str,
    b: &str,
) -> Result<Option<FriendshipPairRow>, (StatusCode, String)> {
    sqlx::query_as(
        "SELECT requester_id, addressee_id, status FROM friendships
         WHERE (requester_id = ? AND addressee_id = ?) OR (requester_id = ? AND addressee_id = ?)
         LIMIT 1",
    )
    .bind(a)
    .bind(b)
    .bind(b)
    .bind(a)
    .fetch_optional(db)
    .await
    .map_err(crate::api::error::internal)
}

/// GET /users/@me/friends — friends plus incoming/outgoing pending requests.
pub async fn list_friends(
    auth: AuthUser,
    State(state): State<AppState>,
) -> Result<Json<Vec<FriendItem>>, (StatusCode, String)> {
    let rows: Vec<FriendshipUserRow> = sqlx::query_as(
        "SELECT u.*, f.status, f.addressee_id, f.updated_at
         FROM friendships f
         JOIN users u ON u.id = CASE WHEN f.requester_id = ? THEN f.addressee_id ELSE f.requester_id END
         WHERE f.requester_id = ? OR f.addressee_id = ?
         ORDER BY CASE WHEN f.status = 'pending' AND f.addressee_id = ? THEN 0
                       WHEN f.status = 'pending' THEN 1 ELSE 2 END,
                  f.updated_at DESC",
    )
    .bind(&auth.0)
    .bind(&auth.0)
    .bind(&auth.0)
    .bind(&auth.0)
    .fetch_all(&state.db)
    .await
    .map_err(crate::api::error::internal)?;

    Ok(Json(
        rows.into_iter()
            .map(|r| {
                let direction = if r.status == "pending" {
                    Some(
                        if r.addressee_id == auth.0 {
                            "incoming"
                        } else {
                            "outgoing"
                        }
                        .to_owned(),
                    )
                } else {
                    None
                };
                FriendItem {
                    user: PublicUser::from(User {
                        id: r.id,
                        username: r.username,
                        display_name: r.display_name,
                        password_hash: r.password_hash,
                        avatar_url: r.avatar_url,
                        created_at: r.created_at,
                        // A friend is a person: webhook accounts can't be befriended.
                        is_bot: false,
                    }),
                    status: r.status,
                    direction,
                    updated_at: r.updated_at,
                }
            })
            .collect(),
    ))
}

/// GET /users/{user_id}/friendship — relationship between current user and profile.
pub async fn get_friendship(
    auth: AuthUser,
    State(state): State<AppState>,
    Path(user_id): Path<String>,
) -> Result<Json<FriendRelation>, (StatusCode, String)> {
    if user_id == auth.0 {
        return Ok(Json(FriendRelation {
            status: "self".to_owned(),
        }));
    }
    let row = fetch_friendship_pair(&state.db, &auth.0, &user_id).await?;
    Ok(Json(FriendRelation {
        status: relation_status(&auth.0, row),
    }))
}

/// POST /users/{user_id}/friend-request — request friendship; auto-accepts an incoming request.
pub async fn send_friend_request(
    auth: AuthUser,
    State(state): State<AppState>,
    Path(user_id): Path<String>,
) -> Result<Json<FriendRelation>, (StatusCode, String)> {
    if !state.rate.check(
        &format!("friend-request:{}", auth.0),
        20,
        Duration::from_secs(60),
    ) {
        return Err((StatusCode::TOO_MANY_REQUESTS, "slow down".into()));
    }
    if user_id == auth.0 {
        return Err((StatusCode::BAD_REQUEST, "You can't add yourself.".into()));
    }

    // A webhook's account (api::webhooks) is nobody to befriend.
    let exists: Option<(String,)> =
        sqlx::query_as("SELECT id FROM users WHERE id = ? AND is_bot = 0")
            .bind(&user_id)
            .fetch_optional(&state.db)
            .await
            .map_err(crate::api::error::internal)?;
    if exists.is_none() {
        return Err((StatusCode::NOT_FOUND, "User not found".into()));
    }

    let now = now_unix();
    // Look and write in one write transaction. Two people asking each other at the same
    // moment would otherwise both find no request, and the second insert would break the
    // one-request-per-pair rule. BEGIN IMMEDIATE takes the write lock before the look, so
    // the second finds the first's request and accepts it.
    let mut tx = state
        .db
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(crate::api::error::internal)?;
    if let Some(row) = fetch_friendship_pair(&mut *tx, &auth.0, &user_id).await? {
        if row.status == "accepted" {
            return Ok(Json(FriendRelation {
                status: "friends".to_owned(),
            }));
        }
        if row.addressee_id == auth.0 {
            sqlx::query("UPDATE friendships SET status = 'accepted', updated_at = ? WHERE requester_id = ? AND addressee_id = ?")
                .bind(now)
                .bind(&user_id)
                .bind(&auth.0)
                .execute(&mut *tx)
                .await
                .map_err(crate::api::error::internal)?;
            tx.commit().await.map_err(crate::api::error::internal)?;
            return Ok(Json(FriendRelation {
                status: "friends".to_owned(),
            }));
        }
        return Ok(Json(FriendRelation {
            status: "pending_outgoing".to_owned(),
        }));
    }

    sqlx::query(
        "INSERT INTO friendships (id, requester_id, addressee_id, status, created_at, updated_at)
         VALUES (?, ?, ?, 'pending', ?, ?)",
    )
    .bind(new_id())
    .bind(&auth.0)
    .bind(&user_id)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(crate::api::error::internal)?;
    tx.commit().await.map_err(crate::api::error::internal)?;

    Ok(Json(FriendRelation {
        status: "pending_outgoing".to_owned(),
    }))
}

/// POST /users/{user_id}/friend-request/accept — accept an incoming request.
pub async fn accept_friend_request(
    auth: AuthUser,
    State(state): State<AppState>,
    Path(user_id): Path<String>,
) -> Result<Json<FriendRelation>, (StatusCode, String)> {
    let now = now_unix();
    let res = sqlx::query(
        "UPDATE friendships SET status = 'accepted', updated_at = ?
         WHERE requester_id = ? AND addressee_id = ? AND status = 'pending'",
    )
    .bind(now)
    .bind(&user_id)
    .bind(&auth.0)
    .execute(&state.db)
    .await
    .map_err(crate::api::error::internal)?;

    if res.rows_affected() == 0 {
        let row = fetch_friendship_pair(&state.db, &auth.0, &user_id).await?;
        if matches!(row.as_ref().map(|r| r.status.as_str()), Some("accepted")) {
            return Ok(Json(FriendRelation {
                status: "friends".to_owned(),
            }));
        }
        return Err((StatusCode::NOT_FOUND, "No incoming friend request".into()));
    }

    Ok(Json(FriendRelation {
        status: "friends".to_owned(),
    }))
}

/// DELETE /users/{user_id}/friendship — cancel, decline, or remove a friend.
pub async fn delete_friendship(
    auth: AuthUser,
    State(state): State<AppState>,
    Path(user_id): Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    sqlx::query(
        "DELETE FROM friendships
         WHERE (requester_id = ? AND addressee_id = ?) OR (requester_id = ? AND addressee_id = ?)",
    )
    .bind(&auth.0)
    .bind(&user_id)
    .bind(&user_id)
    .bind(&auth.0)
    .execute(&state.db)
    .await
    .map_err(crate::api::error::internal)?;

    Ok(StatusCode::NO_CONTENT)
}

pub async fn list_dms(
    auth: AuthUser,
    State(state): State<AppState>,
) -> Result<Json<Vec<Channel>>, (StatusCode, String)> {
    let dms: Vec<Channel> = sqlx::query_as(
        "SELECT c.* FROM channels c
         JOIN dm_participants dp ON dp.channel_id = c.id
         WHERE dp.user_id = ?
         ORDER BY c.created_at DESC",
    )
    .bind(&auth.0)
    .fetch_all(&state.db)
    .await
    .map_err(crate::api::error::internal)?;

    Ok(Json(dms))
}

#[derive(Deserialize)]
pub struct OpenDmBody {
    pub recipient_id: String,
}

pub async fn open_dm(
    auth: AuthUser,
    State(state): State<AppState>,
    Json(body): Json<OpenDmBody>,
) -> Result<Json<Channel>, (StatusCode, String)> {
    if !state
        .rate
        .check(&format!("open-dm:{}", auth.0), 20, Duration::from_secs(60))
    {
        return Err((StatusCode::TOO_MANY_REQUESTS, "slow down".into()));
    }
    if body.recipient_id == auth.0 {
        return Err((StatusCode::BAD_REQUEST, "You can't DM yourself.".into()));
    }
    // The recipient must exist before we create participant rows for them.
    // A webhook's account (api::webhooks) is nobody to message.
    let recipient_exists: Option<String> =
        sqlx::query_scalar("SELECT id FROM users WHERE id = ? AND is_bot = 0")
            .bind(&body.recipient_id)
            .fetch_optional(&state.db)
            .await
            .map_err(crate::api::error::internal)?;
    if recipient_exists.is_none() {
        return Err((StatusCode::NOT_FOUND, "User not found".into()));
    }
    if crate::api::abuse::is_blocked_pair(&state, &auth.0, &body.recipient_id).await {
        return Err((StatusCode::FORBIDDEN, "you can't message this user".into()));
    }

    // Look for the pair's DM and make one in a single write transaction. Two opens at once
    // (a double tap, or both people starting the chat together) would otherwise both find
    // none and make two. BEGIN IMMEDIATE takes the write lock before the look.
    let mut tx = state
        .db
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(crate::api::error::internal)?;
    let existing: Option<Channel> = sqlx::query_as(
        "SELECT c.* FROM channels c
         JOIN dm_participants dp1 ON dp1.channel_id = c.id AND dp1.user_id = ?
         JOIN dm_participants dp2 ON dp2.channel_id = c.id AND dp2.user_id = ?
         WHERE c.channel_type = 'dm'
         LIMIT 1",
    )
    .bind(&auth.0)
    .bind(&body.recipient_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::api::error::internal)?;

    if let Some(ch) = existing {
        return Ok(Json(ch));
    }

    let id = new_id();
    let now = now_unix();

    sqlx::query(
        "INSERT INTO channels (id, name, channel_type, position, created_at) VALUES (?,?,?,?,?)",
    )
    .bind(&id)
    .bind("dm")
    .bind("dm")
    .bind(0i64)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(crate::api::error::internal)?;

    for uid in [&auth.0, &body.recipient_id] {
        sqlx::query("INSERT INTO dm_participants (channel_id, user_id) VALUES (?,?)")
            .bind(&id)
            .bind(uid)
            .execute(&mut *tx)
            .await
            .map_err(crate::api::error::internal)?;
    }
    tx.commit().await.map_err(crate::api::error::internal)?;

    let channel = Channel {
        id,
        server_id: None,
        name: "dm".to_owned(),
        channel_type: "dm".to_owned(),
        position: 0,
        topic: None,
        created_at: now,
        category_id: None,
        imported: false,
        disappearing_seconds: None,
        epoch: 0,
        owner_id: None,
        parent_id: None,
        thread_message_id: None,
        slowmode_seconds: 0,
    };

    // Tell both people live, like a new group chat: the person being messaged lists it
    // at once instead of after a reload, and so do the starter's other devices.
    for uid in [&auth.0, &body.recipient_id] {
        crate::gateway::broadcast_to_user(
            &state.sessions,
            uid,
            &crate::types::GatewayEvent::ChannelCreate(channel.clone()),
        );
    }

    Ok(Json(channel))
}

#[derive(Deserialize)]
pub struct OpenGroupDmBody {
    pub recipient_ids: Vec<String>,
    #[serde(default)]
    pub name: Option<String>,
}

/// POST /users/@me/group-dms — create a group DM with several people. Group E2E
/// (sender keys) layers on top of this channel; the server stays blind to content.
pub async fn open_group_dm(
    auth: AuthUser,
    State(state): State<AppState>,
    Json(body): Json<OpenGroupDmBody>,
) -> Result<Json<Channel>, (StatusCode, String)> {
    if !state.rate.check(
        &format!("open-group-dm:{}", auth.0),
        20,
        Duration::from_secs(60),
    ) {
        return Err((StatusCode::TOO_MANY_REQUESTS, "slow down".into()));
    }
    if let Some(name) = &body.name {
        crate::api::limits::check_len("group name", name, crate::api::limits::GROUP_DM_NAME)?;
    }
    let mut members: Vec<String> = body
        .recipient_ids
        .into_iter()
        .filter(|u| !u.is_empty() && u != &auth.0)
        .collect();
    members.sort();
    members.dedup();
    if members.is_empty() || members.len() > 20 {
        return Err((StatusCode::BAD_REQUEST, "need 1–20 other people".into()));
    }

    // Every recipient must exist before we create participant rows for them. Count the
    // matching user rows in one query; a mismatch means at least one id is unknown.
    let placeholders = std::iter::repeat_n("?", members.len())
        .collect::<Vec<_>>()
        .join(",");
    let existing_sql =
        format!("SELECT COUNT(*) FROM users WHERE id IN ({placeholders}) AND is_bot = 0");
    let mut existing_q = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(existing_sql));
    for uid in &members {
        existing_q = existing_q.bind(uid);
    }
    let existing_count: i64 = existing_q
        .fetch_one(&state.db)
        .await
        .map_err(crate::api::error::internal)?;
    if existing_count != members.len() as i64 {
        return Err((StatusCode::NOT_FOUND, "One or more users not found".into()));
    }
    for uid in &members {
        if crate::api::abuse::is_blocked_pair(&state, &auth.0, uid).await {
            return Err((
                StatusCode::FORBIDDEN,
                "you can't add a blocked user to a group DM".into(),
            ));
        }
    }

    let id = new_id();
    let now = now_unix();
    let name = body
        .name
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| "Group".to_owned());

    sqlx::query(
        "INSERT INTO channels (id, name, channel_type, position, created_at, owner_id) VALUES (?,?,?,?,?,?)",
    )
    .bind(&id)
    .bind(&name)
    .bind("group_dm")
    .bind(0i64)
    .bind(now)
    .bind(&auth.0)
    .execute(&state.db)
    .await
    .map_err(crate::api::error::internal)?;

    let participants: Vec<String> = std::iter::once(auth.0.clone()).chain(members).collect();
    for uid in &participants {
        sqlx::query("INSERT INTO dm_participants (channel_id, user_id) VALUES (?,?)")
            .bind(&id)
            .bind(uid)
            .execute(&state.db)
            .await
            .map_err(crate::api::error::internal)?;
    }

    let channel = Channel {
        id,
        server_id: None,
        name,
        channel_type: "group_dm".to_owned(),
        position: 0,
        topic: None,
        created_at: now,
        category_id: None,
        imported: false,
        disappearing_seconds: None,
        epoch: 0,
        owner_id: Some(auth.0.clone()),
        parent_id: None,
        thread_message_id: None,
        slowmode_seconds: 0,
    };

    // Tell every participant about the new group live.
    for uid in &participants {
        crate::gateway::broadcast_to_user(
            &state.sessions,
            uid,
            &crate::types::GatewayEvent::ChannelCreate(channel.clone()),
        );
    }

    Ok(Json(channel))
}

/// GET /channels/{channel_id}/recipients — the participant list of a DM / group DM
/// (so a member can fan out sender-key distributions to everyone).
pub async fn list_recipients(
    auth: AuthUser,
    axum::extract::Path(channel_id): axum::extract::Path<String>,
    State(state): State<AppState>,
) -> Result<Json<Vec<PublicUser>>, (StatusCode, String)> {
    if !crate::api::messages::user_can_access(&state, &channel_id, &auth.0).await {
        return Err((StatusCode::FORBIDDEN, "no access to this channel".into()));
    }
    let users: Vec<User> = sqlx::query_as(
        "SELECT u.* FROM users u
         JOIN dm_participants dp ON dp.user_id = u.id
         WHERE dp.channel_id = ?",
    )
    .bind(&channel_id)
    .fetch_all(&state.db)
    .await
    .map_err(crate::api::error::internal)?;
    Ok(Json(users.into_iter().map(PublicUser::from).collect()))
}

// ── Group-DM membership management (with rekey) ─────────────────────────────────

fn internal(e: impl std::fmt::Display) -> (StatusCode, String) {
    crate::api::error::internal(e)
}

/// (channel_type, owner_id) for a channel, or 404 if it doesn't exist.
async fn channel_meta(
    state: &AppState,
    channel_id: &str,
) -> Result<(String, Option<String>), (StatusCode, String)> {
    sqlx::query_as("SELECT channel_type, owner_id FROM channels WHERE id = ?")
        .bind(channel_id)
        .fetch_optional(&state.db)
        .await
        .map_err(internal)?
        .ok_or((StatusCode::NOT_FOUND, "no such channel".into()))
}

/// Bump a group's rekey epoch and return the new value. Atomic increment-and-read
/// (RETURNING, SQLite ≥3.35) so concurrent membership changes can't observe a torn
/// epoch — the value always moves strictly forward.
pub(crate) async fn bump_epoch(
    state: &AppState,
    channel_id: &str,
) -> Result<i64, (StatusCode, String)> {
    sqlx::query_scalar("UPDATE channels SET epoch = epoch + 1 WHERE id = ? RETURNING epoch")
        .bind(channel_id)
        .fetch_one(&state.db)
        .await
        .map_err(internal)
}

async fn participant_users(state: &AppState, channel_id: &str) -> Vec<PublicUser> {
    let users: Vec<User> = sqlx::query_as(
        "SELECT u.* FROM users u JOIN dm_participants dp ON dp.user_id = u.id WHERE dp.channel_id = ?",
    )
    .bind(channel_id)
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();
    users.into_iter().map(PublicUser::from).collect()
}

fn members_event(
    channel_id: &str,
    epoch: i64,
    participants: Vec<PublicUser>,
) -> crate::types::GatewayEvent {
    crate::types::GatewayEvent::GroupMembersUpdate {
        channel_id: channel_id.to_owned(),
        epoch,
        participants,
    }
}

/// Tell the current participants their group's membership/epoch changed (so they rotate).
pub(crate) async fn broadcast_members(state: &AppState, channel_id: &str, epoch: i64) {
    let participants = participant_users(state, channel_id).await;
    crate::gateway::broadcast_to_channel(
        state,
        channel_id,
        &members_event(channel_id, epoch, participants),
    )
    .await;
}

#[derive(Deserialize)]
pub struct AddRecipientBody {
    pub user_id: String,
}

/// POST /channels/{channel_id}/recipients — add someone to a group DM. Any current
/// member may add. Bumps the rekey epoch so everyone rotates, and hands the newcomer
/// the channel itself.
pub async fn add_recipient(
    auth: AuthUser,
    axum::extract::Path(channel_id): axum::extract::Path<String>,
    State(state): State<AppState>,
    Json(body): Json<AddRecipientBody>,
) -> Result<StatusCode, (StatusCode, String)> {
    let new_user = body.user_id.trim().to_owned();
    if new_user.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "missing user_id".into()));
    }
    let (kind, _owner) = channel_meta(&state, &channel_id).await?;
    if kind != "group_dm" {
        return Err((StatusCode::BAD_REQUEST, "not a group DM".into()));
    }
    if !crate::api::messages::user_can_access(&state, &channel_id, &auth.0).await {
        return Err((StatusCode::FORBIDDEN, "no access to this channel".into()));
    }
    let exists: Option<String> =
        sqlx::query_scalar("SELECT id FROM users WHERE id = ? AND is_bot = 0")
            .bind(&new_user)
            .fetch_optional(&state.db)
            .await
            .map_err(internal)?;
    if exists.is_none() {
        return Err((StatusCode::NOT_FOUND, "no such user".into()));
    }
    // The same check as starting a group with them.
    if crate::api::abuse::is_blocked_pair(&state, &auth.0, &new_user).await {
        return Err((
            StatusCode::FORBIDDEN,
            "you can't add a blocked user to a group DM".into(),
        ));
    }
    // Look, count and add in one write transaction: two adds at once would otherwise both
    // find them missing (the second insert failing), or both fit under the size limit.
    let mut tx = state
        .db
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(internal)?;
    let already: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM dm_participants WHERE channel_id = ? AND user_id = ?")
            .bind(&channel_id)
            .bind(&new_user)
            .fetch_optional(&mut *tx)
            .await
            .map_err(internal)?;
    if already.is_some() {
        return Ok(StatusCode::NO_CONTENT); // already a member → idempotent
    }
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM dm_participants WHERE channel_id = ?")
            .bind(&channel_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(internal)?;
    if count >= 21 {
        return Err((StatusCode::BAD_REQUEST, "group is full (max 21)".into()));
    }
    sqlx::query("INSERT INTO dm_participants (channel_id, user_id) VALUES (?,?)")
        .bind(&channel_id)
        .bind(&new_user)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    let epoch = bump_epoch(&state, &channel_id).await?;
    // The newcomer has no row for this channel yet — send them the channel first.
    if let Some(ch) = sqlx::query_as::<_, Channel>("SELECT * FROM channels WHERE id = ?")
        .bind(&channel_id)
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten()
    {
        crate::gateway::broadcast_to_user(
            &state.sessions,
            &new_user,
            &crate::types::GatewayEvent::ChannelCreate(ch),
        );
    }
    broadcast_members(&state, &channel_id, epoch).await;
    Ok(StatusCode::NO_CONTENT)
}

/// DELETE /channels/{channel_id}/recipients/{user_id} — remove a member (owner only)
/// or leave the group yourself. Bumps the rekey epoch so the remaining members rotate
/// their sender keys; the removed member can decrypt no future message.
pub async fn remove_recipient(
    auth: AuthUser,
    axum::extract::Path((channel_id, target)): axum::extract::Path<(String, String)>,
    State(state): State<AppState>,
) -> Result<StatusCode, (StatusCode, String)> {
    let (kind, owner) = channel_meta(&state, &channel_id).await?;
    if kind != "group_dm" {
        return Err((StatusCode::BAD_REQUEST, "not a group DM".into()));
    }
    if !crate::api::messages::user_can_access(&state, &channel_id, &auth.0).await {
        return Err((StatusCode::FORBIDDEN, "no access to this channel".into()));
    }
    let is_self = target == auth.0;
    let is_owner = owner.as_deref() == Some(auth.0.as_str());
    if !is_self && !is_owner {
        return Err((
            StatusCode::FORBIDDEN,
            "only the group owner can remove others".into(),
        ));
    }
    let removed = sqlx::query("DELETE FROM dm_participants WHERE channel_id = ? AND user_id = ?")
        .bind(&channel_id)
        .bind(&target)
        .execute(&state.db)
        .await
        .map_err(internal)?
        .rows_affected();
    if removed == 0 {
        return Ok(StatusCode::NO_CONTENT); // wasn't a member → nothing to do
    }
    // Out of the group's call too, as a server kick takes them out of its voice rooms.
    // First, so no later step that fails and returns early can leave them in it.
    crate::gateway::evict_from_voice_rooms(
        &state,
        &std::collections::HashSet::from([channel_id.clone()]),
        &target,
    )
    .await;
    // If the owner just left, hand ownership to the earliest-joined remaining member so
    // the group stays administerable (otherwise nobody could remove anyone afterward).
    // Clients pick up the new owner on their next Ready/refetch.
    if owner.as_deref() == Some(target.as_str()) {
        let next_owner: Option<String> = sqlx::query_scalar(
            "SELECT user_id FROM dm_participants WHERE channel_id = ? ORDER BY rowid LIMIT 1",
        )
        .bind(&channel_id)
        .fetch_optional(&state.db)
        .await
        .map_err(internal)?;
        sqlx::query("UPDATE channels SET owner_id = ? WHERE id = ?")
            .bind(&next_owner) // None → NULL when the group is now empty
            .bind(&channel_id)
            .execute(&state.db)
            .await
            .map_err(internal)?;
    }
    let epoch = bump_epoch(&state, &channel_id).await?;
    // Remaining members rotate. The query for broadcast resolves the *current* member
    // set, so the removed user is already excluded here.
    broadcast_members(&state, &channel_id, epoch).await;
    // Notify the removed user directly (they're no longer a channel recipient): they
    // see themselves absent from `participants` and drop the channel locally.
    let participants = participant_users(&state, &channel_id).await;
    crate::gateway::broadcast_to_user(
        &state.sessions,
        &target,
        &members_event(&channel_id, epoch, participants),
    );
    Ok(StatusCode::NO_CONTENT)
}

// ── Dead-man's switch (account-level inactivity wipe) ───────────────────────────

/// Refresh a user's liveness timestamp. Called on gateway connect and on message send,
/// so an active user never trips their own dead-man's switch.
pub async fn touch_active(db: &sqlx::SqlitePool, user_id: &str) {
    let _ = sqlx::query("UPDATE users SET last_active_at = ? WHERE id = ?")
        .bind(now_unix())
        .bind(user_id)
        .execute(db)
        .await;
}

#[derive(Deserialize)]
pub struct DeadmanBody {
    /// Inactivity window in seconds; null/0 disables the switch.
    pub seconds: Option<i64>,
    /// 'history' (wipe my messages) or 'keys' (also wipe my server-side E2E directory).
    #[serde(default)]
    pub scope: Option<String>,
    /// The account's password: needed to arm, change or turn off the switch.
    #[serde(default)]
    pub password: Option<String>,
}

#[derive(serde::Serialize)]
pub struct DeadmanConfig {
    pub seconds: Option<i64>,
    pub scope: String,
}

/// GET /users/@me/deadman — current dead-man's-switch configuration.
pub async fn get_deadman(
    auth: AuthUser,
    State(state): State<AppState>,
) -> Result<Json<DeadmanConfig>, (StatusCode, String)> {
    let row: Option<(Option<i64>, Option<String>)> =
        sqlx::query_as("SELECT deadman_seconds, deadman_scope FROM users WHERE id = ?")
            .bind(&auth.0)
            .fetch_optional(&state.db)
            .await
            .map_err(crate::api::error::internal)?;
    let (seconds, scope) = row.unwrap_or((None, None));
    Ok(Json(DeadmanConfig {
        seconds,
        scope: scope.unwrap_or_else(|| "history".to_owned()),
    }))
}

/// Minimum dead-man inactivity window. The switch performs an IRREVERSIBLE wipe, so we
/// refuse anything shorter than an hour — a too-small value (a bug, or a hostile API
/// call) would otherwise delete a user's data almost the instant they went offline.
const MIN_DEADMAN_SECS: i64 = 3600; // 1 hour
const MAX_DEADMAN_SECS: i64 = 365 * 86_400; // 1 year

/// Normalise a requested dead-man window: `None`/0/negative disables the switch;
/// otherwise clamp into `[MIN_DEADMAN_SECS, MAX_DEADMAN_SECS]`.
fn clamp_deadman(seconds: Option<i64>) -> Option<i64> {
    seconds
        .filter(|s| *s > 0)
        .map(|s| s.clamp(MIN_DEADMAN_SECS, MAX_DEADMAN_SECS))
}

/// POST /users/@me/deadman — arm/disarm the switch. Resets liveness so it can't fire
/// immediately on configuration.
pub async fn set_deadman(
    auth: AuthUser,
    State(state): State<AppState>,
    Json(body): Json<DeadmanBody>,
) -> Result<StatusCode, (StatusCode, String)> {
    // Arming it, changing it and turning it off all need the password: whoever holds an
    // unlocked device must not be able to arm a wipe, or quietly disarm one.
    crate::api::auth::require_password(&state, &auth.0, body.password).await?;
    let scope = match body.scope.as_deref() {
        Some("keys") => "keys",
        _ => "history",
    };
    // None/0/negative disables; otherwise clamp into the safe range. The floor is an
    // HOUR, not seconds, because tripping the switch is irreversible — see clamp_deadman.
    let secs = clamp_deadman(body.seconds);
    sqlx::query(
        "UPDATE users SET deadman_seconds = ?, deadman_scope = ?, last_active_at = ? WHERE id = ?",
    )
    .bind(secs)
    .bind(scope)
    .bind(now_unix())
    .bind(&auth.0)
    .execute(&state.db)
    .await
    .map_err(crate::api::error::internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Delete every message a user wrote, then release each attached file that nothing else
/// references any more. The message deletion commits first and the files are released
/// afterwards in small batches, so the write lock is never held for a whole history's
/// reference scans. A crash between the two steps leaves unreferenced files behind,
/// which only costs disk space.
async fn wipe_authored_messages(state: &AppState, user_id: &str) -> Result<(), sqlx::Error> {
    // Write lock up front: this reads before it writes (see `publish_keys`).
    let mut tx = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let attachments: Vec<String> = sqlx::query_scalar(
        "SELECT attachments FROM messages WHERE author_id = ? AND attachments IS NOT NULL",
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM messages WHERE author_id = ?")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let file_ids: Vec<String> = attachments
        .iter()
        .flat_map(|raw| crate::api::files::attachment_file_ids(Some(raw)))
        .collect();
    crate::api::files::release_files_in_batches(&state.db, state.blob_store.as_ref(), &file_ids)
        .await;
    Ok(())
}

/// Wipe data for users whose dead-man's switch has tripped (inactive past their window).
/// Driven by the periodic task in `main`. 'history' deletes their authored messages;
/// 'keys' also clears their server-side Signal directory + legacy public key.
/// An outage longer than this is credited to everyone with the switch armed. A restart
/// for a deploy takes seconds.
const OUTAGE_THRESHOLD_SECS: i64 = 120;
/// After an outage, extra time for everyone's apps to reconnect before a switch can fire.
const RECONNECT_GRACE_SECS: i64 = 600;

/// Note that the server is up. `credit_downtime` reads it at the next start.
/// Skips redundant SQLite writes when no dead-man's switch is armed and < 300 s elapsed.
async fn record_heartbeat(state: &AppState, now: i64, force: bool) {
    use std::sync::atomic::Ordering;
    if !force {
        let prev = state.last_heartbeat_write.load(Ordering::Relaxed);
        if prev > 0 && now - prev < 300 {
            let any_armed: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM users WHERE deadman_seconds IS NOT NULL)",
            )
            .fetch_one(&state.db)
            .await
            .unwrap_or(false);
            if !any_armed {
                return;
            }
        }
    }
    state.last_heartbeat_write.store(now, Ordering::Relaxed);
    if let Err(e) = sqlx::query(
        "INSERT INTO server_heartbeat (id, at) VALUES (1, ?)
         ON CONFLICT(id) DO UPDATE SET at = excluded.at",
    )
    .bind(now)
    .execute(&state.db)
    .await
    {
        tracing::warn!("couldn't record the server heartbeat: {e}");
    }
}

/// Run once at start-up, before the first sweep. While the server was down nobody could
/// open Ohiyo, so that time must not count towards anyone's dead-man window: move every
/// armed user's last-seen time forward by the outage, plus time for their apps to
/// reconnect (never past now). Returns the seconds credited; 0 after a quick restart.
pub async fn credit_downtime(state: &AppState) -> i64 {
    let now = now_unix();
    let last_up: Option<i64> = sqlx::query_scalar("SELECT at FROM server_heartbeat WHERE id = 1")
        .fetch_optional(&state.db)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!("couldn't read the server heartbeat: {e}");
            None
        });
    let credit = match last_up {
        Some(at) if now - at > OUTAGE_THRESHOLD_SECS => now - at + RECONNECT_GRACE_SECS,
        _ => 0,
    };
    if credit > 0 {
        match sqlx::query(
            "UPDATE users SET last_active_at = MIN(last_active_at + ?, ?)
             WHERE deadman_seconds IS NOT NULL AND last_active_at IS NOT NULL",
        )
        .bind(credit)
        .bind(now)
        .execute(&state.db)
        .await
        {
            Ok(done) => tracing::warn!(
                seconds = credit,
                users = done.rows_affected(),
                "the server was down: the outage is credited to armed dead-man's switches"
            ),
            Err(e) => tracing::error!("couldn't credit the outage to dead-man's switches: {e}"),
        }
    }
    record_heartbeat(state, now, true).await;
    credit
}

pub async fn sweep_deadman(state: &AppState) {
    let now = now_unix();
    record_heartbeat(state, now, false).await;
    let tripped: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT id, deadman_scope FROM users
         WHERE deadman_seconds IS NOT NULL
           AND last_active_at IS NOT NULL
           AND last_active_at < ? - deadman_seconds",
    )
    .bind(now)
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();

    for (uid, scope) in tripped {
        // A live gateway session means the user is online, whatever last_active_at says.
        let online = state
            .sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&uid);
        if online {
            continue;
        }
        // Leave an audit trail in the logs before the irreversible wipe.
        tracing::warn!(user_id = %uid, scope = ?scope, "dead-man's switch tripped — wiping data");
        if let Err(e) = wipe_authored_messages(state, &uid).await {
            // Left armed, so the next sweep tries again.
            tracing::error!(user_id = %uid, "dead-man's switch: message wipe failed: {e}");
            continue;
        }
        if scope.as_deref() == Some("keys") {
            for q in [
                "DELETE FROM signal_identity WHERE user_id = ?",
                "DELETE FROM signal_one_time_prekeys WHERE user_id = ?",
                "UPDATE users SET public_key = NULL WHERE id = ?",
            ] {
                let _ = sqlx::query(q).bind(&uid).execute(&state.db).await;
            }
        }
        // It fires once. Left armed, it would wipe and log again every sweep, and delete
        // the keys someone publishes on coming back.
        if let Err(e) = sqlx::query("UPDATE users SET deadman_seconds = NULL WHERE id = ?")
            .bind(&uid)
            .execute(&state.db)
            .await
        {
            tracing::error!(user_id = %uid, "dead-man's switch: couldn't turn it off after firing: {e}");
        }
    }
}

#[cfg(test)]
mod deadman_tests {
    use super::*;

    #[test]
    fn disables_on_none_zero_or_negative() {
        assert_eq!(clamp_deadman(None), None);
        assert_eq!(clamp_deadman(Some(0)), None);
        assert_eq!(clamp_deadman(Some(-100)), None);
    }

    #[test]
    fn enforces_one_hour_floor() {
        // A dangerously short window is raised to the safe minimum, not honored.
        assert_eq!(clamp_deadman(Some(5)), Some(MIN_DEADMAN_SECS));
        assert_eq!(
            clamp_deadman(Some(MIN_DEADMAN_SECS - 1)),
            Some(MIN_DEADMAN_SECS)
        );
    }

    #[test]
    fn passes_through_and_caps_reasonable_windows() {
        let week = 7 * 86_400;
        assert_eq!(clamp_deadman(Some(week)), Some(week));
        assert_eq!(
            clamp_deadman(Some(MAX_DEADMAN_SECS + 1)),
            Some(MAX_DEADMAN_SECS)
        );
    }
}
