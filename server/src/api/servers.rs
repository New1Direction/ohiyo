use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;

use crate::{
    auth::AuthUser,
    gateway::{broadcast_to_server, broadcast_to_user},
    types::{
        new_id, now_unix, Category, GatewayEvent, PublicUser, Server, ServerWithChannels, User,
    },
    AppState,
};

pub async fn list_servers(
    auth: AuthUser,
    State(state): State<AppState>,
) -> Result<Json<Vec<ServerWithChannels>>, (StatusCode, String)> {
    let servers: Vec<Server> = sqlx::query_as(
        "SELECT s.* FROM servers s
         JOIN server_members sm ON sm.server_id = s.id
         WHERE sm.user_id = ?",
    )
    .bind(&auth.0)
    .fetch_all(&state.db)
    .await
    .map_err(crate::api::error::internal)?;

    // Fetch each server's full payload concurrently (WAL + pooled connections) instead
    // of N serial round-trips, matching the concurrent pattern in the gateway Ready path.
    let out: Vec<ServerWithChannels> = futures_util::future::join_all(
        servers
            .iter()
            .map(|server| fetch_full_for_user(&server.id, &state, &auth.0)),
    )
    .await
    .into_iter()
    .collect::<Result<Vec<_>, _>>()?;
    Ok(Json(out))
}

/// True if the user is a member of the server.
pub async fn is_member(state: &AppState, server_id: &str, user_id: &str) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM server_members WHERE server_id = ? AND user_id = ?",
    )
    .bind(server_id)
    .bind(user_id)
    .fetch_one(&state.db)
    .await
    .map(|n| n > 0)
    .unwrap_or(false)
}

pub async fn get_server(
    auth: AuthUser,
    Path(id): Path<String>,
    State(state): State<AppState>,
) -> Result<Json<ServerWithChannels>, (StatusCode, String)> {
    if !is_member(&state, &id, &auth.0).await {
        return Err((StatusCode::FORBIDDEN, "not a member of this server".into()));
    }
    Ok(Json(fetch_full_for_user(&id, &state, &auth.0).await?))
}

#[derive(Deserialize)]
pub struct CreateServerBody {
    pub name: String,
}

#[derive(Deserialize)]
pub struct SetServerIconBody {
    pub file_id: String,
}

pub async fn create_server(
    auth: AuthUser,
    State(state): State<AppState>,
    Json(body): Json<CreateServerBody>,
) -> Result<Json<ServerWithChannels>, (StatusCode, String)> {
    if body.name.trim().is_empty() {
        return Err((StatusCode::BAD_REQUEST, "name required".into()));
    }
    crate::api::limits::check_len(
        "server name",
        body.name.trim(),
        crate::api::limits::SERVER_NAME,
    )?;

    let server_id = new_id();
    let now = now_unix();

    sqlx::query("INSERT INTO servers (id, name, owner_id, created_at) VALUES (?,?,?,?)")
        .bind(&server_id)
        .bind(body.name.trim())
        .bind(&auth.0)
        .bind(now)
        .execute(&state.db)
        .await
        .map_err(crate::api::error::internal)?;

    // Add owner as member.
    sqlx::query("INSERT INTO server_members (server_id, user_id, joined_at) VALUES (?,?,?)")
        .bind(&server_id)
        .bind(&auth.0)
        .bind(now)
        .execute(&state.db)
        .await
        .map_err(crate::api::error::internal)?;

    // Seed a fresh server so it feels alive on first open: a #general text
    // channel plus a "General" voice room — voice is one click away, no setup.
    let seed_channels: [(&str, &str, i64); 2] = [("general", "text", 0), ("General", "voice", 1)];
    for (name, kind, position) in seed_channels {
        sqlx::query(
            "INSERT INTO channels (id, server_id, name, channel_type, position, created_at) VALUES (?,?,?,?,?,?)",
        )
        .bind(new_id())
        .bind(&server_id)
        .bind(name)
        .bind(kind)
        .bind(position)
        .bind(now)
        .execute(&state.db)
        .await
        .map_err(crate::api::error::internal)?;
    }

    let full = fetch_full(&server_id, &state).await?;
    broadcast_to_server(
        &state,
        &full.server.id,
        &GatewayEvent::ServerCreate(full.clone()),
    )
    .await;
    Ok(Json(full))
}

/// POST /servers/{id}/icon — set a real server logo shown in the rail/invites.
pub async fn set_server_icon(
    auth: AuthUser,
    Path(id): Path<String>,
    State(state): State<AppState>,
    Json(body): Json<SetServerIconBody>,
) -> Result<Json<ServerWithChannels>, (StatusCode, String)> {
    if !crate::api::roles::has_perm(&state, &id, &auth.0, crate::api::roles::perm::MANAGE_SERVER)
        .await
    {
        return Err((
            StatusCode::FORBIDDEN,
            "you don't have permission for that".into(),
        ));
    }

    let file: Option<(String,)> =
        sqlx::query_as("SELECT content_type FROM files WHERE id = ? AND uploader_id = ?")
            .bind(&body.file_id)
            .bind(&auth.0)
            .fetch_optional(&state.db)
            .await
            .map_err(crate::api::error::internal)?;

    let Some((content_type,)) = file else {
        return Err((StatusCode::NOT_FOUND, "File not found".into()));
    };
    if !content_type.starts_with("image/") {
        return Err((
            StatusCode::BAD_REQUEST,
            "Server logo must be an image".into(),
        ));
    }

    let prev_icon: Option<Option<String>> =
        sqlx::query_scalar("SELECT icon_url FROM servers WHERE id = ?")
            .bind(&id)
            .fetch_optional(&state.db)
            .await
            .map_err(crate::api::error::internal)?;

    let icon_url = crate::signed_file_url(&crate::public_base_url(), &body.file_id);
    sqlx::query("UPDATE servers SET icon_url = ? WHERE id = ?")
        .bind(&icon_url)
        .bind(&id)
        .execute(&state.db)
        .await
        .map_err(crate::api::error::internal)?;

    if let Some(old_id) = prev_icon
        .flatten()
        .as_deref()
        .and_then(crate::api::files::file_id_in_url)
        .filter(|old_id| old_id != &body.file_id)
    {
        crate::api::files::release_files_in_batches(
            &state.db,
            state.blob_store.as_ref(),
            &[old_id],
        )
        .await;
    }

    let full = fetch_full_for_user(&id, &state, &auth.0).await?;
    broadcast_full_server_to_members(&state, &id).await;
    Ok(Json(full))
}

pub async fn leave_server(
    auth: AuthUser,
    Path(id): Path<String>,
    State(state): State<AppState>,
) -> Result<StatusCode, (StatusCode, String)> {
    // The owner can't abandon their server (it would be left unownable).
    let owner_id: Option<String> = sqlx::query_scalar("SELECT owner_id FROM servers WHERE id = ?")
        .bind(&id)
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten();
    if owner_id.as_deref() == Some(auth.0.as_str()) {
        return Err((
            StatusCode::BAD_REQUEST,
            "delete the server instead of leaving — you own it".into(),
        ));
    }

    // Same teardown as a kick: announce (the leaver still receives it as a member),
    // then drop the membership with its roles and voice seats.
    remove_member(&state, &id, &auth.0).await?;

    Ok(StatusCode::NO_CONTENT)
}

/// Shared: caller must hold `flag` and the target must not be the owner.
async fn require_mod_action(
    state: &AppState,
    server_id: &str,
    actor_id: &str,
    target_id: &str,
    flag: i64,
) -> Result<(), (StatusCode, String)> {
    let owner_id: Option<String> = sqlx::query_scalar("SELECT owner_id FROM servers WHERE id = ?")
        .bind(server_id)
        .fetch_optional(&state.db)
        .await
        .map_err(crate::api::error::internal)?;
    let owner_id = owner_id.ok_or((StatusCode::NOT_FOUND, "server not found".into()))?;
    if target_id == owner_id {
        return Err((StatusCode::BAD_REQUEST, "the owner can't be removed".into()));
    }
    if !crate::api::roles::has_perm(state, server_id, actor_id, flag).await {
        return Err((
            StatusCode::FORBIDDEN,
            "you don't have permission for that".into(),
        ));
    }
    // Hierarchy: you can only act on members ranked below you.
    let actor_rank = crate::api::roles::member_top_position(state, server_id, actor_id).await;
    let target_rank = crate::api::roles::member_top_position(state, server_id, target_id).await;
    if actor_rank <= target_rank {
        return Err((
            StatusCode::FORBIDDEN,
            "that member ranks too high for you to act on".into(),
        ));
    }
    Ok(())
}

/// Remove a member from a server, announcing it before the row disappears. Their roles
/// and member-level channel/category overwrites go in the same transaction (so
/// rejoining starts from @everyone), and they are evicted from the server's live voice
/// rooms.
async fn remove_member(
    state: &AppState,
    server_id: &str,
    target_id: &str,
) -> Result<(), (StatusCode, String)> {
    broadcast_to_server(
        state,
        server_id,
        &GatewayEvent::MemberLeave {
            server_id: server_id.to_string(),
            user_id: target_id.to_string(),
        },
    )
    .await;
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(crate::api::error::internal)?;
    sqlx::query("DELETE FROM server_members WHERE server_id = ? AND user_id = ?")
        .bind(server_id)
        .bind(target_id)
        .execute(&mut *tx)
        .await
        .map_err(crate::api::error::internal)?;
    sqlx::query("DELETE FROM member_roles WHERE server_id = ? AND user_id = ?")
        .bind(server_id)
        .bind(target_id)
        .execute(&mut *tx)
        .await
        .map_err(crate::api::error::internal)?;
    sqlx::query(
        "DELETE FROM permission_overwrites
         WHERE server_id = ? AND target_type = 'member' AND target_id = ?",
    )
    .bind(server_id)
    .bind(target_id)
    .execute(&mut *tx)
    .await
    .map_err(crate::api::error::internal)?;
    tx.commit().await.map_err(crate::api::error::internal)?;
    crate::gateway::evict_from_server_voice(state, server_id, target_id).await;
    Ok(())
}

/// POST /servers/{server_id}/bans/{user_id} — ban (and remove) a member. The optional body
/// gives a reason and how far back to delete their messages ({"reason", "delete_message_seconds"});
/// no body means neither, as older apps send it.
pub async fn ban_member(
    auth: AuthUser,
    Path((server_id, target_id)): Path<(String, String)>,
    State(state): State<AppState>,
    body: axum::body::Bytes,
) -> Result<StatusCode, (StatusCode, String)> {
    require_mod_action(
        &state,
        &server_id,
        &auth.0,
        &target_id,
        crate::api::roles::perm::BAN_MEMBERS,
    )
    .await?;
    let options = crate::api::bans::ban_options(&body)?;

    sqlx::query(
        "INSERT OR IGNORE INTO server_bans (server_id, user_id, banned_by, banned_at, reason) VALUES (?,?,?,?,?)",
    )
    .bind(&server_id)
    .bind(&target_id)
    .bind(&auth.0)
    .bind(now_unix())
    .bind(&options.reason)
    .execute(&state.db)
    .await
    .map_err(crate::api::error::internal)?;

    remove_member(&state, &server_id, &target_id).await?;
    let metadata = serde_json::json!({
        "reason": options.reason,
        "delete_message_seconds": options.delete_message_seconds,
    })
    .to_string();
    crate::api::abuse::log_action(
        &state,
        crate::api::abuse::ActionLog {
            server_id: Some(&server_id),
            actor_id: &auth.0,
            action: "ban_member",
            target_type: "user",
            target_id: &target_id,
            report_id: None,
            metadata: Some(&metadata),
        },
    )
    .await?;
    crate::api::bans::delete_recent_messages(
        &state,
        &server_id,
        &target_id,
        options.delete_message_seconds,
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

/// DELETE /servers/{server_id}/bans/{user_id} — a moderator lifts a ban.
pub async fn unban_member(
    auth: AuthUser,
    Path((server_id, target_id)): Path<(String, String)>,
    State(state): State<AppState>,
) -> Result<StatusCode, (StatusCode, String)> {
    // No rank-hierarchy check here: the target is a banned user, no longer a member, so
    // `member_top_position` resolves to the "no roles" floor — comparing ranks would
    // wrongly block every unban. Gate purely on the BAN_MEMBERS permission instead.
    if !crate::api::roles::has_perm(
        &state,
        &server_id,
        &auth.0,
        crate::api::roles::perm::BAN_MEMBERS,
    )
    .await
    {
        return Err((
            StatusCode::FORBIDDEN,
            "you don't have permission for that".into(),
        ));
    }
    sqlx::query("DELETE FROM server_bans WHERE server_id = ? AND user_id = ?")
        .bind(&server_id)
        .bind(&target_id)
        .execute(&state.db)
        .await
        .map_err(crate::api::error::internal)?;
    crate::api::abuse::log_action(
        &state,
        crate::api::abuse::ActionLog {
            server_id: Some(&server_id),
            actor_id: &auth.0,
            action: "unban_member",
            target_type: "user",
            target_id: &target_id,
            report_id: None,
            metadata: None,
        },
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// True if a user is banned from a server.
pub async fn is_banned(state: &AppState, server_id: &str, user_id: &str) -> bool {
    let row: Option<(i64,)> =
        sqlx::query_as("SELECT 1 FROM server_bans WHERE server_id = ? AND user_id = ?")
            .bind(server_id)
            .bind(user_id)
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten();
    row.is_some()
}

/// DELETE /servers/{id}/members/{user_id} — owner removes (kicks) a member.
pub async fn kick_member(
    auth: AuthUser,
    Path((server_id, target_id)): Path<(String, String)>,
    State(state): State<AppState>,
) -> Result<StatusCode, (StatusCode, String)> {
    require_mod_action(
        &state,
        &server_id,
        &auth.0,
        &target_id,
        crate::api::roles::perm::KICK_MEMBERS,
    )
    .await?;
    remove_member(&state, &server_id, &target_id).await?;
    crate::api::abuse::log_action(
        &state,
        crate::api::abuse::ActionLog {
            server_id: Some(&server_id),
            actor_id: &auth.0,
            action: "kick_member",
            target_type: "user",
            target_id: &target_id,
            report_id: None,
            metadata: None,
        },
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn delete_server(
    auth: AuthUser,
    Path(id): Path<String>,
    State(state): State<AppState>,
    Json(body): Json<crate::api::auth::PasswordBody>,
) -> Result<StatusCode, (StatusCode, String)> {
    let server: Option<Server> =
        sqlx::query_as("SELECT * FROM servers WHERE id = ? AND owner_id = ?")
            .bind(&id)
            .bind(&auth.0)
            .fetch_optional(&state.db)
            .await
            .map_err(crate::api::error::internal)?;

    if server.is_none() {
        return Err((StatusCode::FORBIDDEN, "not the owner".into()));
    }
    crate::api::auth::require_password(&state, &auth.0, body.password).await?;

    let mut conn = state
        .db
        .acquire()
        .await
        .map_err(crate::api::error::internal)?;
    let files = crate::api::files::files_of_server(&mut conn, &id)
        .await
        .map_err(crate::api::error::internal)?;
    drop(conn);

    // Notify members BEFORE deleting — the cascade removes server_members rows,
    // so we must resolve recipients while they still exist.
    broadcast_to_server(&state, &id, &GatewayEvent::ServerDelete { id: id.clone() }).await;

    // Everyone's notification settings for the space go in the same transaction.
    let mut tx = state
        .db
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(crate::api::error::internal)?;
    crate::api::notifications::forget_space(&mut *tx, &id)
        .await
        .map_err(crate::api::error::internal)?;
    sqlx::query("DELETE FROM servers WHERE id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await
        .map_err(crate::api::error::internal)?;
    tx.commit().await.map_err(crate::api::error::internal)?;
    crate::api::files::release_files_in_batches(&state.db, state.blob_store.as_ref(), &files).await;

    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct UpdateServerBody {
    #[serde(default)]
    pub name: Option<String>,
}

/// PATCH /servers/{id} — rename a space (Manage server). Everyone in it sees the new name live.
pub async fn update_server(
    auth: AuthUser,
    Path(id): Path<String>,
    State(state): State<AppState>,
    Json(body): Json<UpdateServerBody>,
) -> Result<Json<ServerWithChannels>, (StatusCode, String)> {
    if !crate::api::roles::has_perm(&state, &id, &auth.0, crate::api::roles::perm::MANAGE_SERVER)
        .await
    {
        return Err((StatusCode::FORBIDDEN, "you can't manage this space".into()));
    }
    if let Some(name) = body.name.as_deref() {
        let name = name.trim();
        if name.is_empty() {
            return Err((StatusCode::BAD_REQUEST, "a space needs a name".into()));
        }
        crate::api::limits::check_len("server name", name, crate::api::limits::SERVER_NAME)?;
        sqlx::query("UPDATE servers SET name = ? WHERE id = ?")
            .bind(name)
            .bind(&id)
            .execute(&state.db)
            .await
            .map_err(crate::api::error::internal)?;
        crate::api::abuse::log_action(
            &state,
            crate::api::abuse::ActionLog {
                server_id: Some(&id),
                actor_id: &auth.0,
                action: "rename_space",
                target_type: "server",
                target_id: &id,
                report_id: None,
                metadata: Some(&serde_json::json!({ "name": name }).to_string()),
            },
        )
        .await?;
    }
    broadcast_full_server_to_members(&state, &id).await;
    Ok(Json(fetch_full_for_user(&id, &state, &auth.0).await?))
}

// ── Internal helper ───────────────────────────────────────────────────────────

pub(crate) async fn broadcast_full_server_to_members(state: &AppState, server_id: &str) {
    let members: Vec<String> =
        sqlx::query_scalar("SELECT user_id FROM server_members WHERE server_id = ?")
            .bind(server_id)
            .fetch_all(&state.db)
            .await
            .unwrap_or_default();
    let online_members: Vec<String> = {
        let map = state.sessions.read().unwrap_or_else(|e| e.into_inner());
        members
            .into_iter()
            .filter(|uid| map.get(uid).is_some_and(|c| !c.is_empty()))
            .collect()
    };
    for user_id in online_members {
        if let Ok(full) = fetch_full_for_user(server_id, state, &user_id).await {
            broadcast_to_user(&state.sessions, &user_id, &GatewayEvent::ServerCreate(full));
        }
    }
}

pub async fn fetch_full(
    server_id: &str,
    state: &AppState,
) -> Result<ServerWithChannels, (StatusCode, String)> {
    fetch_full_inner(server_id, state, None).await
}

pub async fn fetch_full_for_user(
    server_id: &str,
    state: &AppState,
    user_id: &str,
) -> Result<ServerWithChannels, (StatusCode, String)> {
    fetch_full_inner(server_id, state, Some(user_id)).await
}

async fn fetch_full_inner(
    server_id: &str,
    state: &AppState,
    viewer_id: Option<&str>,
) -> Result<ServerWithChannels, (StatusCode, String)> {
    // A read that fails is an error, not an empty list: a space sent without its channels
    // or members looks emptied to the person who gets it.
    let server: Server = sqlx::query_as("SELECT * FROM servers WHERE id = ?")
        .bind(server_id)
        .fetch_optional(&state.db)
        .await
        .map_err(crate::api::error::internal)?
        .ok_or((StatusCode::NOT_FOUND, "server not found".into()))?;

    // Threads hang off their channels and are listed with them, not in the sidebar.
    let mut channels: Vec<crate::types::Channel> = sqlx::query_as(
        "SELECT * FROM channels WHERE server_id = ? AND parent_id IS NULL ORDER BY position",
    )
    .bind(server_id)
    .fetch_all(&state.db)
    .await
    .map_err(crate::api::error::internal)?;
    if let Some(user_id) = viewer_id {
        channels = crate::api::roles::viewable_channels(state, server_id, user_id, channels)
            .await
            .map_err(crate::api::error::internal)?;
    }

    let members: Vec<User> = sqlx::query_as(
        "SELECT u.* FROM users u
         JOIN server_members sm ON sm.user_id = u.id
         WHERE sm.server_id = ?",
    )
    .bind(server_id)
    .fetch_all(&state.db)
    .await
    .map_err(crate::api::error::internal)?;

    let categories: Vec<Category> =
        sqlx::query_as("SELECT * FROM categories WHERE server_id = ? ORDER BY position")
            .bind(server_id)
            .fetch_all(&state.db)
            .await
            .map_err(crate::api::error::internal)?;

    let roles: Vec<crate::types::Role> =
        sqlx::query_as("SELECT * FROM roles WHERE server_id = ? ORDER BY position, created_at")
            .bind(server_id)
            .fetch_all(&state.db)
            .await
            .map_err(crate::api::error::internal)?;
    let member_roles: Vec<crate::types::MemberRole> =
        sqlx::query_as("SELECT user_id, role_id FROM member_roles WHERE server_id = ?")
            .bind(server_id)
            .fetch_all(&state.db)
            .await
            .map_err(crate::api::error::internal)?;

    Ok(ServerWithChannels {
        server,
        channels,
        members: members.into_iter().map(PublicUser::from).collect(),
        categories,
        roles,
        member_roles,
    })
}
