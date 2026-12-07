use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;

use crate::{
    api::servers::fetch_full_for_user,
    auth::AuthUser,
    gateway::{broadcast_to_channel, broadcast_to_user},
    types::{new_id, now_unix, Category, Channel, GatewayEvent},
    AppState,
};

async fn can_manage(state: &AppState, server_id: &str, user_id: &str) -> bool {
    crate::api::roles::has_perm(
        state,
        server_id,
        user_id,
        crate::api::roles::perm::MANAGE_CHANNELS,
    )
    .await
}

/// Reload + broadcast the whole server so every client picks up structural changes.
async fn broadcast_server(state: &AppState, server_id: &str) {
    let members: Vec<String> =
        sqlx::query_scalar("SELECT user_id FROM server_members WHERE server_id = ?")
            .bind(server_id)
            .fetch_all(&state.db)
            .await
            .unwrap_or_default();
    for user_id in members {
        if let Ok(full) = fetch_full_for_user(server_id, state, &user_id).await {
            broadcast_to_user(&state.sessions, &user_id, &GatewayEvent::ServerCreate(full));
        }
    }
}

pub async fn list_channels(
    auth: AuthUser,
    Path(server_id): Path<String>,
    State(state): State<AppState>,
) -> Result<Json<Vec<Channel>>, (StatusCode, String)> {
    if !crate::api::servers::is_member(&state, &server_id, &auth.0).await {
        return Err((StatusCode::FORBIDDEN, "not a member of this server".into()));
    }
    let channels: Vec<Channel> = sqlx::query_as(
        "SELECT * FROM channels WHERE server_id = ? AND parent_id IS NULL ORDER BY position",
    )
    .bind(&server_id)
    .fetch_all(&state.db)
    .await
    .map_err(crate::api::error::internal)?;
    let mut visible = Vec::with_capacity(channels.len());
    for channel in channels {
        if crate::api::roles::has_channel_perm(
            &state,
            &channel.id,
            &auth.0,
            crate::api::roles::perm::VIEW_CHANNEL,
        )
        .await
        {
            visible.push(channel);
        }
    }

    Ok(Json(visible))
}

#[derive(Deserialize)]
pub struct CreateChannelBody {
    pub name: String,
    #[serde(default = "default_type")]
    pub channel_type: String,
    pub position: Option<i64>,
    pub topic: Option<String>,
    #[serde(default)]
    pub category_id: Option<String>,
}

fn default_type() -> String {
    "text".to_owned()
}

pub async fn create_channel(
    auth: AuthUser,
    Path(server_id): Path<String>,
    State(state): State<AppState>,
    Json(body): Json<CreateChannelBody>,
) -> Result<Json<Channel>, (StatusCode, String)> {
    if !can_manage(&state, &server_id, &auth.0).await {
        return Err((StatusCode::FORBIDDEN, "you can't manage channels".into()));
    }
    crate::api::limits::check_len(
        "channel name",
        body.name.trim(),
        crate::api::limits::CHANNEL_NAME,
    )?;
    if let Some(topic) = &body.topic {
        crate::api::limits::check_len("topic", topic, crate::api::limits::CHANNEL_TOPIC)?;
    }
    let id = new_id();
    let now = now_unix();
    let position = body.position.unwrap_or(0);
    let category_id = body.category_id.filter(|c| !c.is_empty());

    sqlx::query(
        "INSERT INTO channels (id, server_id, name, channel_type, position, topic, created_at, category_id)
         VALUES (?,?,?,?,?,?,?,?)",
    )
    .bind(&id)
    .bind(&server_id)
    .bind(body.name.trim())
    .bind(&body.channel_type)
    .bind(position)
    .bind(&body.topic)
    .bind(now)
    .bind(&category_id)
    .execute(&state.db)
    .await
    .map_err(crate::api::error::internal)?;

    let channel = Channel {
        id,
        server_id: Some(server_id),
        name: body.name,
        channel_type: body.channel_type,
        position,
        topic: body.topic,
        created_at: now,
        category_id,
        imported: false,
        disappearing_seconds: None,
        epoch: 0,
        owner_id: None,
        parent_id: None,
        thread_message_id: None,
        slowmode_seconds: 0,
    };

    broadcast_to_channel(
        &state,
        &channel.id,
        &GatewayEvent::ChannelCreate(channel.clone()),
    )
    .await;
    Ok(Json(channel))
}

#[derive(Deserialize)]
pub struct CreateCategoryBody {
    pub name: String,
}

/// POST /servers/{server_id}/categories — add a category (needs MANAGE_CHANNELS).
pub async fn create_category(
    auth: AuthUser,
    Path(server_id): Path<String>,
    State(state): State<AppState>,
    Json(body): Json<CreateCategoryBody>,
) -> Result<Json<Category>, (StatusCode, String)> {
    if !can_manage(&state, &server_id, &auth.0).await {
        return Err((StatusCode::FORBIDDEN, "you can't manage channels".into()));
    }
    let name = body.name.trim();
    if name.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "category name required".into()));
    }
    crate::api::limits::check_len("category name", name, crate::api::limits::CATEGORY_NAME)?;
    let position: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(position), 0) + 1 FROM categories WHERE server_id = ?",
    )
    .bind(&server_id)
    .fetch_one(&state.db)
    .await
    .unwrap_or(1);
    let category = Category {
        id: new_id(),
        server_id: server_id.clone(),
        name: name.to_owned(),
        position,
        created_at: now_unix(),
    };
    sqlx::query(
        "INSERT INTO categories (id, server_id, name, position, created_at) VALUES (?,?,?,?,?)",
    )
    .bind(&category.id)
    .bind(&category.server_id)
    .bind(&category.name)
    .bind(category.position)
    .bind(category.created_at)
    .execute(&state.db)
    .await
    .map_err(crate::api::error::internal)?;

    broadcast_server(&state, &server_id).await;
    Ok(Json(category))
}

/// DELETE /servers/{server_id}/categories/{category_id} — channels become uncategorized.
pub async fn delete_category(
    auth: AuthUser,
    Path((server_id, category_id)): Path<(String, String)>,
    State(state): State<AppState>,
) -> Result<StatusCode, (StatusCode, String)> {
    if !can_manage(&state, &server_id, &auth.0).await {
        return Err((StatusCode::FORBIDDEN, "you can't manage channels".into()));
    }
    sqlx::query("DELETE FROM categories WHERE id = ? AND server_id = ?")
        .bind(&category_id)
        .bind(&server_id)
        .execute(&state.db)
        .await
        .map_err(crate::api::error::internal)?;
    broadcast_server(&state, &server_id).await;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct MoveChannelBody {
    pub category_id: Option<String>,
}

/// PUT /servers/{server_id}/channels/{channel_id}/category — move a channel.
pub async fn set_channel_category(
    auth: AuthUser,
    Path((server_id, channel_id)): Path<(String, String)>,
    State(state): State<AppState>,
    Json(body): Json<MoveChannelBody>,
) -> Result<StatusCode, (StatusCode, String)> {
    if !can_manage(&state, &server_id, &auth.0).await {
        return Err((StatusCode::FORBIDDEN, "you can't manage channels".into()));
    }
    let category_id = body.category_id.filter(|c| !c.is_empty());
    sqlx::query("UPDATE channels SET category_id = ? WHERE id = ? AND server_id = ?")
        .bind(&category_id)
        .bind(&channel_id)
        .bind(&server_id)
        .execute(&state.db)
        .await
        .map_err(crate::api::error::internal)?;
    broadcast_server(&state, &server_id).await;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct UpdateChannelBody {
    #[serde(default)]
    pub name: Option<String>,
    /// An empty topic clears it.
    #[serde(default)]
    pub topic: Option<String>,
}

/// PATCH /channels/{id} — rename a space's channel or change its topic (Manage channels on
/// that channel). Threads are renamed from their own menu; DMs have no name to edit.
pub async fn update_channel(
    auth: AuthUser,
    Path(id): Path<String>,
    State(state): State<AppState>,
    Json(body): Json<UpdateChannelBody>,
) -> Result<Json<Channel>, (StatusCode, String)> {
    let channel: Option<Channel> = sqlx::query_as("SELECT * FROM channels WHERE id = ?")
        .bind(&id)
        .fetch_optional(&state.db)
        .await
        .map_err(crate::api::error::internal)?;
    let Some(mut channel) = channel else {
        return Err((StatusCode::NOT_FOUND, "channel not found".into()));
    };
    let Some(server_id) = channel.server_id.clone() else {
        return Err((StatusCode::FORBIDDEN, "you can't manage channels".into()));
    };
    if !crate::api::roles::has_channel_perm(
        &state,
        &id,
        &auth.0,
        crate::api::roles::perm::MANAGE_CHANNELS,
    )
    .await
    {
        return Err((StatusCode::FORBIDDEN, "you can't manage channels".into()));
    }
    if channel.parent_id.is_some() {
        return Err((
            StatusCode::BAD_REQUEST,
            "rename a thread from its own menu".into(),
        ));
    }
    if let Some(name) = body.name.as_deref() {
        let name = name.trim();
        if name.is_empty() {
            return Err((StatusCode::BAD_REQUEST, "a channel needs a name".into()));
        }
        crate::api::limits::check_len("channel name", name, crate::api::limits::CHANNEL_NAME)?;
        channel.name = name.to_owned();
    }
    if let Some(topic) = body.topic.as_deref() {
        let topic = topic.trim();
        crate::api::limits::check_len("topic", topic, crate::api::limits::CHANNEL_TOPIC)?;
        channel.topic = (!topic.is_empty()).then(|| topic.to_owned());
    }
    sqlx::query("UPDATE channels SET name = ?, topic = ? WHERE id = ?")
        .bind(&channel.name)
        .bind(&channel.topic)
        .bind(&id)
        .execute(&state.db)
        .await
        .map_err(crate::api::error::internal)?;
    crate::api::abuse::log_action(
        &state,
        crate::api::abuse::ActionLog {
            server_id: Some(&server_id),
            actor_id: &auth.0,
            action: "update_channel",
            target_type: "channel",
            target_id: &id,
            report_id: None,
            metadata: Some(&serde_json::json!({ "name": channel.name }).to_string()),
        },
    )
    .await?;
    broadcast_server(&state, &server_id).await;
    Ok(Json(channel))
}

pub async fn delete_channel(
    auth: AuthUser,
    Path(id): Path<String>,
    State(state): State<AppState>,
) -> Result<StatusCode, (StatusCode, String)> {
    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT server_id FROM channels WHERE id = ?")
            .bind(&id)
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten();
    let can = match row.and_then(|(s,)| s) {
        Some(_sid) => {
            crate::api::roles::has_channel_perm(
                &state,
                &id,
                &auth.0,
                crate::api::roles::perm::MANAGE_CHANNELS,
            )
            .await
        }
        None => false,
    };
    if !can {
        return Err((StatusCode::FORBIDDEN, "you can't manage channels".into()));
    }

    let mut conn = state
        .db
        .acquire()
        .await
        .map_err(crate::api::error::internal)?;
    let mut files = crate::api::files::files_of_channel(&mut conn, &id)
        .await
        .map_err(crate::api::error::internal)?;
    // Its threads go with it, and so do the files their messages held.
    let threads: Vec<String> = sqlx::query_scalar("SELECT id FROM channels WHERE parent_id = ?")
        .bind(&id)
        .fetch_all(&mut *conn)
        .await
        .map_err(crate::api::error::internal)?;
    for thread in &threads {
        files.extend(
            crate::api::files::files_of_channel(&mut conn, thread)
                .await
                .map_err(crate::api::error::internal)?,
        );
    }
    drop(conn);
    // Everyone's notification settings for it and its threads go in the same transaction.
    let mut tx = state
        .db
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(crate::api::error::internal)?;
    crate::api::notifications::forget_channel(&mut *tx, &id)
        .await
        .map_err(crate::api::error::internal)?;
    sqlx::query("DELETE FROM channels WHERE parent_id = ? OR id = ?")
        .bind(&id)
        .bind(&id)
        .execute(&mut *tx)
        .await
        .map_err(crate::api::error::internal)?;
    tx.commit().await.map_err(crate::api::error::internal)?;
    crate::api::files::release_files_in_batches(&state.db, state.blob_store.as_ref(), &files).await;

    Ok(StatusCode::NO_CONTENT)
}
