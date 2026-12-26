//! Content-free push relay primitives.
//!
//! The relay stores device endpoints and queues wake-up nudges that say only
//! "you have activity". It intentionally never stores message text, filenames,
//! channel names, invite codes, or encryption keys.

use std::sync::{Mutex, OnceLock};

use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    Json,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use futures_util::stream::{self, StreamExt};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use openssl::{bn::BigNumContext, ec::PointConversionForm, nid::Nid, pkey::PKey};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::{
    auth::AuthUser,
    types::{new_id, now_unix},
    AppState,
};

const MAX_DISPATCH_BATCH: i64 = 100;
const MAX_DELIVERY_ATTEMPTS: i64 = 5;
/// Push devices one account keeps; registering another replaces the least recently used.
const MAX_PUSH_DEVICES: i64 = 10;
/// Device registrations per account per minute.
const PUSH_REGISTER_MAX_PER_MIN: usize = 20;
/// A nudge still waiting after this long is no use to anyone, and is cleaned up.
const QUEUED_NUDGE_MAX_AGE_SECS: i64 = 7 * 86_400;
const CONTENT_FREE_TITLE: &str = "Ohiyo";
const CONTENT_FREE_BODY: &str = "You have new activity.";

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct PushDevice {
    pub id: String,
    pub user_id: String,
    pub platform: String,
    pub endpoint: String,
    pub p256dh: Option<String>,
    pub auth: Option<String>,
    pub device_name: Option<String>,
    pub enabled: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, sqlx::FromRow)]
struct DeliveryJob {
    id: String,
    device_id: Option<String>,
    kind: String,
    attempts: i64,
    platform: Option<String>,
    endpoint: Option<String>,
    p256dh: Option<String>,
    auth: Option<String>,
    /// Whether the device was registered by the account's current session generation.
    /// None when the device is gone.
    current_session: Option<bool>,
}

#[derive(Serialize)]
pub struct PushConfig {
    pub enabled: bool,
    pub vapid_public_key: Option<String>,
    pub privacy_note: String,
}

#[derive(Deserialize)]
pub struct RegisterPushDeviceBody {
    pub platform: String,
    pub endpoint: String,
    pub p256dh: Option<String>,
    pub auth: Option<String>,
    pub device_name: Option<String>,
}

#[derive(Deserialize)]
pub struct RelayPushBody {
    pub recipient_ids: Vec<String>,
    pub kind: Option<String>,
}

#[derive(Serialize)]
pub struct RelayResult {
    pub queued: i64,
    pub skipped_online: i64,
    pub skipped_no_device: i64,
}

#[derive(Debug, Default, Serialize)]
pub struct DispatchResult {
    pub attempted: i64,
    pub delivered: i64,
    pub retried: i64,
    pub failed: i64,
    pub disabled_devices: i64,
    pub skipped_missing_device: i64,
    pub skipped_missing_provider: i64,
    pub skipped_invalid_endpoint: i64,
    /// Queued for a device whose session has since ended: not sent.
    pub skipped_signed_out: i64,
}

#[derive(Debug)]
struct SendFailure {
    retryable: bool,
    invalid_token: bool,
    reason: String,
}

enum ProviderSendResult {
    Sent,
    MissingProvider(String),
    Failed(SendFailure),
}

fn public_device(row: PushDevice) -> PushDevice {
    row
}

fn valid_platform(platform: &str) -> bool {
    matches!(platform, "web" | "apns" | "fcm")
}

/// Web push services a `platform=web` endpoint may name exactly.
const WEB_PUSH_HOSTS: &[&str] = &[
    "fcm.googleapis.com",
    "jmt17.google.com",
    "updates.push.services.mozilla.com",
    "web.push.apple.com",
];

/// Web push services a `platform=web` endpoint may name any subdomain of.
const WEB_PUSH_HOST_SUFFIXES: &[&str] = &[
    ".push.services.mozilla.com",
    ".notify.windows.com",
    ".push.apple.com",
];

/// An `https` URL on a known web push service. The relay POSTs to whatever a device
/// registers, so anything else would let a user point it at internal addresses.
fn is_web_push_endpoint(endpoint: &str) -> bool {
    let Ok(url) = url::Url::parse(endpoint) else {
        return false;
    };
    if url.scheme() != "https" {
        return false;
    }
    let Some(url::Host::Domain(host)) = url.host() else {
        return false;
    };
    WEB_PUSH_HOSTS.contains(&host)
        || WEB_PUSH_HOST_SUFFIXES
            .iter()
            .any(|suffix| host.len() > suffix.len() && host.ends_with(suffix))
}

/// APNs device tokens are hex; the token becomes part of the provider URL path.
fn is_apns_token(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether the relay may deliver to `endpoint` on `platform`. Checked when a device
/// registers and again at dispatch, for rows stored before the check existed.
fn endpoint_allowed(platform: &str, endpoint: &str) -> bool {
    match platform {
        "web" => is_web_push_endpoint(endpoint),
        "apns" => is_apns_token(endpoint),
        _ => true,
    }
}

fn env_truthy(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn dispatch_enabled() -> bool {
    env_truthy("OHIYO_PUSH_DISPATCH_ENABLED")
}

fn relay_secret_ok(headers: &HeaderMap) -> bool {
    let Some(secret) = std::env::var("OHIYO_PUSH_RELAY_SECRET")
        .ok()
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let Some(value) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    value
        .strip_prefix("Bearer ")
        .map(|got| constant_time_eq(got.as_bytes(), secret.as_bytes()))
        .unwrap_or(false)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

fn is_user_online(state: &AppState, user_id: &str) -> bool {
    state
        .sessions
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(user_id)
        .map(|m| !m.is_empty())
        .unwrap_or(false)
}

fn content_free_payload(kind: &str) -> serde_json::Value {
    json!({
        "title": CONTENT_FREE_TITLE,
        "body": match kind {
            "test" => "This is a test Ohiyo notification.",
                    "call" => CALL_BODY,
            _ => CONTENT_FREE_BODY,
        },
        "tag": "ohiyo-activity",
        "data": { "kind": kind },
    })
}

fn web_push_key(value: &str) -> String {
    value
        .trim()
        .replace('+', "-")
        .replace('/', "_")
        .trim_end_matches('=')
        .to_owned()
}

fn privacy_note() -> String {
    "Push notifications are content-free: the relay may learn device endpoint, recipient id, and delivery time, but not message text, filenames, channel names, or E2E keys.".into()
}

pub async fn config() -> Json<PushConfig> {
    let key = std::env::var("OHIYO_WEB_PUSH_PUBLIC_KEY")
        .ok()
        .filter(|s| !s.is_empty());
    Json(PushConfig {
        enabled: key.is_some(),
        vapid_public_key: key,
        privacy_note: privacy_note(),
    })
}

pub async fn list_devices(
    auth: AuthUser,
    State(state): State<AppState>,
) -> Result<Json<Vec<PushDevice>>, (StatusCode, String)> {
    let rows = sqlx::query_as::<_, PushDevice>(
        "SELECT d.* FROM push_devices d JOIN users u ON u.id = d.user_id
         WHERE d.user_id = ? AND d.enabled = 1 AND d.token_version = u.token_version
         ORDER BY d.updated_at DESC",
    )
    .bind(&auth.0)
    .fetch_all(&state.db)
    .await
    .map_err(crate::api::error::internal)?;
    Ok(Json(rows.into_iter().map(public_device).collect()))
}

pub async fn register_device(
    auth: AuthUser,
    State(state): State<AppState>,
    Json(body): Json<RegisterPushDeviceBody>,
) -> Result<Json<PushDevice>, (StatusCode, String)> {
    let platform = body.platform.trim().to_lowercase();
    let endpoint = body.endpoint.trim();
    if !valid_platform(&platform) {
        return Err((
            StatusCode::BAD_REQUEST,
            "platform must be web, apns, or fcm".into(),
        ));
    }
    if endpoint.is_empty() || endpoint.len() > 2048 {
        return Err((StatusCode::BAD_REQUEST, "endpoint is required".into()));
    }
    if !endpoint_allowed(&platform, endpoint) {
        if platform == "web" {
            // The host only, so a push service missing from the allowlist shows up in the
            // logs; the rest of the URL is the subscription's secret and is never logged.
            let url = url::Url::parse(endpoint).ok();
            let host = url.as_ref().and_then(|u| u.host_str()).unwrap_or("(none)");
            tracing::warn!(host, "push: refused a web push endpoint");
        }
        return Err((
            StatusCode::BAD_REQUEST,
            if platform == "apns" {
                "APNs device token must be hex"
            } else {
                "web push endpoint must be an https URL on a known push service"
            }
            .into(),
        ));
    }
    if platform == "web"
        && (body.p256dh.as_deref().unwrap_or_default().is_empty()
            || body.auth.as_deref().unwrap_or_default().is_empty())
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "web push requires p256dh and auth keys".into(),
        ));
    }

    // Counted once the request is valid: a refused one stores nothing.
    if !state.rate.check(
        &format!("push-register:{}", auth.0),
        PUSH_REGISTER_MAX_PER_MIN,
        std::time::Duration::from_secs(60),
    ) {
        return Err((StatusCode::TOO_MANY_REQUESTS, "slow down".into()));
    }
    let id = new_id();
    let now = now_unix();
    sqlx::query(
        "INSERT INTO push_devices (id, user_id, platform, endpoint, p256dh, auth, device_name, enabled, created_at, updated_at, token_version)
         VALUES (?,?,?,?,?,?,?,?,?,?, (SELECT token_version FROM users WHERE id = ?))
         ON CONFLICT(user_id, endpoint) DO UPDATE SET
           platform=excluded.platform,
           p256dh=excluded.p256dh,
           auth=excluded.auth,
           device_name=excluded.device_name,
           enabled=1,
           updated_at=excluded.updated_at,
           token_version=excluded.token_version",
    )
    .bind(&id)
    .bind(&auth.0)
    .bind(&platform)
    .bind(endpoint)
    .bind(body.p256dh.as_deref())
    .bind(body.auth.as_deref())
    .bind(body.device_name.as_deref())
    .bind(1_i64)
    .bind(now)
    .bind(now)
    .bind(&auth.0)
    .execute(&state.db)
    .await
    .map_err(crate::api::error::internal)?;

    // Keep the newest MAX_PUSH_DEVICES: every device costs a queued nudge for each
    // message the account is sent.
    sqlx::query(
        "DELETE FROM push_devices WHERE user_id = ? AND id NOT IN (
           SELECT id FROM push_devices WHERE user_id = ?
           ORDER BY updated_at DESC, rowid DESC LIMIT ?)",
    )
    .bind(&auth.0)
    .bind(&auth.0)
    .bind(MAX_PUSH_DEVICES)
    .execute(&state.db)
    .await
    .map_err(crate::api::error::internal)?;

    let row = sqlx::query_as::<_, PushDevice>(
        "SELECT * FROM push_devices WHERE user_id = ? AND endpoint = ?",
    )
    .bind(&auth.0)
    .bind(endpoint)
    .fetch_one(&state.db)
    .await
    .map_err(crate::api::error::internal)?;
    Ok(Json(public_device(row)))
}

pub async fn delete_device(
    auth: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    let res =
        sqlx::query("UPDATE push_devices SET enabled=0, updated_at=? WHERE id=? AND user_id=?")
            .bind(now_unix())
            .bind(id)
            .bind(&auth.0)
            .execute(&state.db)
            .await
            .map_err(crate::api::error::internal)?;
    if res.rows_affected() == 0 {
        return Err((StatusCode::NOT_FOUND, "push device not found".into()));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn queue_for_users(
    state: &AppState,
    recipient_ids: &[String],
    kind: &str,
    skip_online: bool,
) -> Result<RelayResult, sqlx::Error> {
    let offline: Vec<&String> = recipient_ids
        .iter()
        .filter(|user_id| !(skip_online && is_user_online(state, user_id)))
        .collect();
    let mut result = RelayResult {
        queued: 0,
        skipped_online: (recipient_ids.len() - offline.len()) as i64,
        skipped_no_device: 0,
    };
    if offline.is_empty() {
        return Ok(result);
    }
    // One statement for everyone: a space can have thousands of phones to wake.
    let ids = serde_json::to_string(&offline).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    let with_device: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM json_each(?) r WHERE EXISTS (
           SELECT 1 FROM push_devices d JOIN users u ON u.id = d.user_id
            WHERE d.user_id = r.value AND d.enabled = 1 AND d.token_version = u.token_version)",
    )
    .bind(&ids)
    .fetch_one(&state.db)
    .await?;
    result.skipped_no_device = offline.len() as i64 - with_device;
    if with_device == 0 {
        return Ok(result);
    }
    // A nudge is a wake-up: a device with one already waiting needs no other (except
    // incoming calls, which bypass queued message nudges).
    result.queued = sqlx::query(
        "INSERT INTO push_deliveries (id, user_id, device_id, kind, status, attempts, created_at)
         SELECT lower(hex(randomblob(16))), d.user_id, d.id, ?1, 'queued', 0, ?2
           FROM push_devices d JOIN users u ON u.id = d.user_id
          WHERE d.user_id IN (SELECT value FROM json_each(?3))
            AND d.enabled = 1 AND d.token_version = u.token_version
            AND NOT EXISTS (
              SELECT 1 FROM push_deliveries q WHERE q.device_id = d.id AND q.status = 'queued'
                AND (?1 != 'call' OR q.kind = 'call'))",
    )
    .bind(kind)
    .bind(now_unix())
    .bind(&ids)
    .execute(&state.db)
    .await?
    .rows_affected() as i64;
    if result.queued > 0 {
        state.push_notify.notify_one();
    }
    Ok(result)
}

/// Called by hosted community servers or the control plane. Auth uses a shared relay
/// secret so sleeping per-community instances can ask the always-on relay to notify
/// devices without exposing any message content.
pub async fn relay_content_free(
    headers: HeaderMap,
    State(state): State<AppState>,
    Json(body): Json<RelayPushBody>,
) -> Result<Json<RelayResult>, (StatusCode, String)> {
    if !relay_secret_ok(&headers) {
        return Err((
            StatusCode::UNAUTHORIZED,
            "missing or invalid push relay secret".into(),
        ));
    }
    let kind = body.kind.as_deref().unwrap_or("message");
    if !matches!(kind, "message" | "test") {
        return Err((
            StatusCode::BAD_REQUEST,
            "kind must be message or test".into(),
        ));
    }
    let result = queue_for_users(&state, &body.recipient_ids, kind, true)
        .await
        .map_err(crate::api::error::internal)?;
    Ok(Json(result))
}

pub async fn dispatch_content_free(
    headers: HeaderMap,
    State(state): State<AppState>,
) -> Result<Json<DispatchResult>, (StatusCode, String)> {
    if !relay_secret_ok(&headers) {
        return Err((
            StatusCode::UNAUTHORIZED,
            "missing or invalid push relay secret".into(),
        ));
    }
    let result = dispatch_queued(&state, MAX_DISPATCH_BATCH)
        .await
        .map_err(crate::api::error::internal)?;
    Ok(Json(result))
}

/// Internal hook for a newly-created message. Figures out the channel audience,
/// removes the author, skips online users and anyone whose notification settings say this
/// message shouldn't reach them, and queues content-free nudges. `content` is only read
/// for @mentions in space channels (their messages aren't end-to-end encrypted); a DM or
/// group chat is muted as a whole.
pub async fn enqueue_message_pushes(
    state: &AppState,
    channel_id: &str,
    author_id: &str,
    content: &str,
    // False for a webhook's message: naming people doesn't count as mentioning them.
    mentions_count: bool,
) {
    let rows: Result<Vec<(String, String)>, sqlx::Error> = sqlx::query_as(
        "SELECT sm.user_id, u.username
           FROM channels c JOIN server_members sm ON sm.server_id = c.server_id
           JOIN users u ON u.id = sm.user_id
          WHERE c.id = ? AND c.server_id IS NOT NULL
            AND EXISTS (
              SELECT 1 FROM push_devices d
               WHERE d.user_id = u.id AND d.enabled = 1 AND d.token_version = u.token_version
            )
         UNION
         SELECT dp.user_id, u.username
           FROM dm_participants dp JOIN channels c ON c.id = dp.channel_id
           JOIN users u ON u.id = dp.user_id
          WHERE c.id = ? AND c.server_id IS NULL
            AND EXISTS (
              SELECT 1 FROM push_devices d
               WHERE d.user_id = u.id AND d.enabled = 1 AND d.token_version = u.token_version
            )",
    )
    .bind(channel_id)
    .bind(channel_id)
    .fetch_all(&state.db)
    .await;

    let Ok(rows) = rows else {
        return;
    };
    let candidate_rows: Vec<(String, String)> = rows
        .into_iter()
        .filter(|(id, _)| id != author_id && !is_user_online(state, id))
        .collect();
    if candidate_rows.is_empty() {
        return;
    }
    // A thread follows the notification settings of the channel it hangs off, and wakes only
    // the people who follow it (and anyone it mentions).
    let parent = crate::api::roles::thread_parent(state, channel_id).await;
    let settings_channel = parent.as_deref().unwrap_or(channel_id);
    let followers: Option<std::collections::HashSet<String>> = match &parent {
        Some(_) => Some(
            sqlx::query_scalar::<_, String>(
                "SELECT user_id FROM thread_follows WHERE thread_id = ?",
            )
            .bind(channel_id)
            .fetch_all(&state.db)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect(),
        ),
        None => None,
    };
    let server_id: Option<String> =
        sqlx::query_scalar::<_, Option<String>>("SELECT server_id FROM channels WHERE id = ?")
            .bind(channel_id)
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten()
            .flatten();
    let is_server_channel = server_id.is_some();
    // Everyone's settings for this channel and its space, in one query.
    let settings: std::collections::HashMap<(String, String), crate::types::NotificationSetting> =
        sqlx::query_as::<_, (String, String, String, Option<String>, bool, Option<i64>)>(
            "SELECT user_id, target_type, target_id, level, muted, muted_until
           FROM notification_settings
          WHERE (target_type = 'channel' AND target_id = ?)
             OR (target_type = 'server' AND target_id = ?)",
        )
        .bind(settings_channel)
        .bind(server_id.as_deref().unwrap_or(""))
        .fetch_all(&state.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(
            |(user_id, target_type, target_id, level, muted, muted_until)| {
                let key = (user_id, target_type.clone());
                let setting = crate::types::NotificationSetting {
                    target_type,
                    target_id,
                    level,
                    muted,
                    muted_until,
                };
                (key, setting)
            },
        )
        .collect();
    // Nobody hears from someone they blocked, or who blocked them.
    let blocked: std::collections::HashSet<String> = sqlx::query_scalar(
        "SELECT blocked_id FROM user_blocks WHERE blocker_id = ?
         UNION SELECT blocker_id FROM user_blocks WHERE blocked_id = ?",
    )
    .bind(author_id)
    .bind(author_id)
    .fetch_all(&state.db)
    .await
    .unwrap_or_default()
    .into_iter()
    .collect();
    let now = now_unix();
    let mut recipients = Vec::new();
    for (id, username) in candidate_rows {
        let setting_for = |target_type: &str| settings.get(&(id.clone(), target_type.to_owned()));
        let mentioned = mentions_count
            && is_server_channel
            && crate::api::notifications::mentions(content, &username);
        if let Some(followers) = &followers {
            if !mentioned && !followers.contains(&id) {
                continue;
            }
        }
        if !crate::api::notifications::should_push(
            is_server_channel,
            mentioned,
            setting_for("server"),
            setting_for("channel"),
            now,
        ) {
            continue;
        }
        if blocked.contains(&id) {
            continue;
        }
        recipients.push(id);
    }
    if is_server_channel {
        recipients = match crate::api::roles::who_can_view(state, channel_id, recipients).await {
            Ok(recipients) => recipients,
            Err(e) => {
                tracing::warn!("push permissions query failed for channel {channel_id}: {e}");
                return;
            }
        };
    }
    if recipients.is_empty() {
        return;
    }
    if let Err(e) = queue_for_users(state, &recipients, "message", true).await {
        tracing::warn!("content-free push enqueue failed for channel {channel_id}: {e}");
    }
}

/// What a push for a ringing call says. Content-free like every push: no caller, no chat.
const CALL_BODY: &str = "Incoming call on Ohiyo.";

/// Wake the phones of people an event reminder or cancellation is for, if they're offline.
/// Uses the content-free "message" nudge (`push_deliveries` permits 'message', 'test', 'call').
pub async fn queue_event_pushes(state: &AppState, recipient_ids: &[String]) {
    if recipient_ids.is_empty() {
        return;
    }
    if let Err(e) = queue_for_users(state, recipient_ids, "message", true).await {
        tracing::warn!("event push enqueue failed: {e}");
    }
}

pub async fn queue_call_pushes(state: &AppState, recipient_ids: &[String]) {
    if recipient_ids.is_empty() {
        return;
    }
    if let Err(e) = queue_for_users(state, recipient_ids, "call", true).await {
        tracing::warn!("call push enqueue failed: {e}");
    }
}

pub async fn dispatch_queued(state: &AppState, limit: i64) -> Result<DispatchResult, sqlx::Error> {
    let now = now_unix();
    let rows: Vec<DeliveryJob> = sqlx::query_as(
        "SELECT pd.id, pd.device_id, pd.kind, pd.attempts,
                d.platform, d.endpoint, d.p256dh, d.auth,
                (d.token_version = u.token_version) AS current_session
         FROM push_deliveries pd
         LEFT JOIN push_devices d ON d.id = pd.device_id AND d.enabled = 1
         LEFT JOIN users u ON u.id = d.user_id
         WHERE pd.status = 'queued'
           AND (pd.next_attempt_at IS NULL OR pd.next_attempt_at <= ?)
         ORDER BY pd.created_at ASC
         LIMIT ?",
    )
    .bind(now)
    .bind(limit.clamp(1, MAX_DISPATCH_BATCH))
    .fetch_all(&state.db)
    .await?;

    let mut result = DispatchResult::default();
    let http = dispatch_client();
    let mut to_send: Vec<(DeliveryJob, String)> = Vec::new();
    for job in rows {
        result.attempted += 1;
        let Some(platform) = job.platform.clone() else {
            mark_failed(state, &job, now, "device missing or disabled", false, false).await?;
            result.skipped_missing_device += 1;
            result.failed += 1;
            continue;
        };
        // Queued while the device's session was live, but it has ended since.
        if job.current_session == Some(false) {
            mark_skipped(state, &job.id, now, "the device's session has ended").await?;
            result.skipped_signed_out += 1;
            continue;
        }
        // Skipped, not deleted: the device row stays as it is.
        if !endpoint_allowed(&platform, job.endpoint.as_deref().unwrap_or_default()) {
            mark_failed(state, &job, now, "push endpoint not allowed", false, false).await?;
            result.skipped_invalid_endpoint += 1;
            result.failed += 1;
            continue;
        }
        to_send.push((job, platform));
    }

    let outcomes: Vec<(DeliveryJob, ProviderSendResult)> = stream::iter(to_send)
        .map(|(job, platform)| {
            let http = http.clone();
            async move {
                let send_result = send_job(&http, &job, &platform).await;
                (job, send_result)
            }
        })
        .buffer_unordered(16)
        .collect()
        .await;

    for (job, send_result) in outcomes {
        match send_result {
            ProviderSendResult::Sent => {
                mark_delivered(state, &job.id, now).await?;
                result.delivered += 1;
            }
            ProviderSendResult::MissingProvider(reason) => {
                result.skipped_missing_provider += 1;
                if job.attempts + 1 < MAX_DELIVERY_ATTEMPTS {
                    mark_retry(state, &job, now, &reason).await?;
                    result.retried += 1;
                } else {
                    mark_failed(state, &job, now, &reason, false, true).await?;
                    result.failed += 1;
                }
            }
            ProviderSendResult::Failed(failure) => {
                if failure.invalid_token {
                    if let Some(device_id) = job.device_id.as_deref() {
                        disable_device(state, device_id, now).await?;
                        result.disabled_devices += 1;
                    }
                }
                if failure.retryable && job.attempts + 1 < MAX_DELIVERY_ATTEMPTS {
                    mark_retry(state, &job, now, &failure.reason).await?;
                    result.retried += 1;
                } else {
                    mark_failed(
                        state,
                        &job,
                        now,
                        &failure.reason,
                        failure.invalid_token,
                        true,
                    )
                    .await?;
                    result.failed += 1;
                }
            }
        }
    }
    Ok(result)
}

/// How long one provider request may take before dispatch gives up on it.
const DISPATCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The HTTP client for provider requests: reused across batches, bounded in time, and never
/// follows a redirect, so a provider response can't send the relay somewhere else.
fn dispatch_client() -> Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .timeout(DISPATCH_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("push dispatch http client")
        })
        .clone()
}

async fn send_job(http: &Client, job: &DeliveryJob, platform: &str) -> ProviderSendResult {
    match platform {
        "web" => send_web_push(http, job).await,
        "apns" => send_apns(http, job).await,
        "fcm" => send_fcm(http, job).await,
        _ => ProviderSendResult::Failed(SendFailure {
            retryable: false,
            invalid_token: false,
            reason: "unknown push platform".to_owned(),
        }),
    }
}

async fn send_web_push(http: &Client, job: &DeliveryJob) -> ProviderSendResult {
    let private_key = match std::env::var("OHIYO_WEB_PUSH_PRIVATE_KEY_PEM")
        .or_else(|_| std::env::var("OHIYO_WEB_PUSH_PRIVATE_KEY"))
    {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            return ProviderSendResult::MissingProvider(
                "web push VAPID private key missing".to_owned(),
            )
        }
    };
    let subject = std::env::var("OHIYO_WEB_PUSH_SUBJECT")
        .unwrap_or_else(|_| "mailto:security@ohiyo.gg".to_owned());
    let request = match web_push_request(http, job, &private_key, &subject) {
        Ok(request) => request,
        Err(failure) => return failure,
    };
    match request.send().await {
        Ok(res) if res.status().is_success() => ProviderSendResult::Sent,
        Ok(res) if res.status().as_u16() == 404 || res.status().as_u16() == 410 => {
            ProviderSendResult::Failed(SendFailure {
                retryable: false,
                invalid_token: true,
                reason: "web push endpoint expired".to_owned(),
            })
        }
        Ok(res) if res.status().is_server_error() || res.status().as_u16() == 429 => {
            ProviderSendResult::Failed(transient("web push provider unavailable"))
        }
        Ok(res) => ProviderSendResult::Failed(permanent(&format!(
            "web push delivery rejected with status {}",
            res.status().as_u16()
        ))),
        Err(_) => ProviderSendResult::Failed(transient("web push request failed")),
    }
}

/// Build the wire request without changing existing VAPID keys or subscriptions.
/// ECE still owns encryption; jsonwebtoken's AWS-LC provider owns ES256 signing.
fn web_push_request(
    http: &Client,
    job: &DeliveryJob,
    private_key: &str,
    subject: &str,
) -> Result<reqwest::RequestBuilder, ProviderSendResult> {
    let Some(endpoint) = job.endpoint.as_deref() else {
        return Err(ProviderSendResult::Failed(permanent(
            "web push endpoint missing",
        )));
    };
    let Some(p256dh) = job.p256dh.as_deref() else {
        return Err(ProviderSendResult::Failed(permanent(
            "web push p256dh missing",
        )));
    };
    let Some(auth) = job.auth.as_deref() else {
        return Err(ProviderSendResult::Failed(permanent(
            "web push auth missing",
        )));
    };
    let endpoint = url::Url::parse(endpoint)
        .map_err(|_| ProviderSendResult::Failed(permanent("web push request rejected")))?;
    let authorization = (|| -> anyhow::Result<String> {
        // Accept both the original SEC1 PEM and PKCS#8; conversion keeps the key.
        let key = PKey::private_key_from_pem(private_key.as_bytes())?;
        let ec = key.ec_key()?;
        anyhow::ensure!(ec.group().curve_name() == Some(Nid::X9_62_PRIME256V1));
        ec.check_key()?;
        let mut context = BigNumContext::new()?;
        let public = ec.public_key().to_bytes(
            ec.group(),
            PointConversionForm::UNCOMPRESSED,
            &mut context,
        )?;
        let encoding_key = EncodingKey::from_ec_pem(&key.private_key_to_pem_pkcs8()?)?;
        let now = now_unix();
        // Preserve web-push 0.11's audience (scheme + host, without path or port).
        let audience = format!(
            "{}://{}",
            endpoint.scheme(),
            endpoint
                .host_str()
                .ok_or_else(|| anyhow::anyhow!("missing push host"))?
        );
        let token = jsonwebtoken::encode(
            &Header::new(Algorithm::ES256),
            &json!({"aud": audience, "sub": subject, "exp": now + 43_200, "iat": now, "nbf": now}),
            &encoding_key,
        )?;
        Ok(format!(
            "vapid t={token}, k={}",
            URL_SAFE_NO_PAD.encode(public)
        ))
    })()
    .map_err(|_| {
        ProviderSendResult::MissingProvider("web push VAPID key or signature invalid".to_owned())
    })?;
    let body = (|| -> anyhow::Result<Vec<u8>> {
        let p256dh = URL_SAFE_NO_PAD.decode(web_push_key(p256dh))?;
        let auth = URL_SAFE_NO_PAD.decode(web_push_key(auth))?;
        let payload = content_free_payload(&job.kind).to_string();
        // Retain the wrapper's conservative single-message limit.
        anyhow::ensure!(payload.len() <= 3052);
        Ok(ece::encrypt(&p256dh, &auth, payload.as_bytes())?)
    })()
    .map_err(|_| ProviderSendResult::Failed(permanent("web push delivery failed")))?;
    let ttl = if job.kind == "call" { "60" } else { "86400" };
    Ok(http
        .post(endpoint)
        .header("TTL", ttl)
        .header("Content-Encoding", "aes128gcm")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::AUTHORIZATION, authorization)
        .body(body))
}

#[derive(Serialize)]
struct ApnsClaims {
    iss: String,
    iat: i64,
}

async fn send_apns(http: &Client, job: &DeliveryJob) -> ProviderSendResult {
    let key_id = match std::env::var("OHIYO_APNS_KEY_ID") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => return ProviderSendResult::MissingProvider("APNs key id missing".to_owned()),
    };
    let team_id = match std::env::var("OHIYO_APNS_TEAM_ID") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => return ProviderSendResult::MissingProvider("APNs team id missing".to_owned()),
    };
    let topic = match std::env::var("OHIYO_APNS_TOPIC") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => return ProviderSendResult::MissingProvider("APNs topic missing".to_owned()),
    };
    let p8 = match std::env::var("OHIYO_APNS_PRIVATE_KEY_P8") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => return ProviderSendResult::MissingProvider("APNs private key missing".to_owned()),
    };
    let Some(token) = job.endpoint.as_deref() else {
        return ProviderSendResult::Failed(permanent("APNs token missing"));
    };
    let Some(jwt) = apns_jwt(key_id, team_id, &p8, now_unix()) else {
        return ProviderSendResult::MissingProvider("APNs private key invalid".to_owned());
    };
    let host = if env_truthy("OHIYO_APNS_SANDBOX") {
        "https://api.sandbox.push.apple.com"
    } else {
        "https://api.push.apple.com"
    };
    let url = format!("{host}/3/device/{token}");
    let payload = apns_payload(&job.kind);
    let res = http
        .post(url)
        .bearer_auth(jwt)
        .header("apns-topic", topic)
        .header("apns-push-type", "alert")
        .header("apns-priority", "10")
        .json(&payload)
        .send()
        .await;
    let Ok(res) = res else {
        return ProviderSendResult::Failed(transient("APNs request failed"));
    };
    let status = res.status();
    if status.is_success() {
        return ProviderSendResult::Sent;
    }
    let body: serde_json::Value = res.json().await.unwrap_or_else(|_| json!({}));
    let reason = body
        .get("reason")
        .and_then(|v| v.as_str())
        .unwrap_or("APNs rejected notification");
    let invalid = matches!(
        reason,
        "BadDeviceToken" | "Unregistered" | "DeviceTokenNotForTopic"
    );
    ProviderSendResult::Failed(SendFailure {
        retryable: status.is_server_error() || status.as_u16() == 429,
        invalid_token: invalid,
        reason: if invalid {
            "APNs token invalid"
        } else {
            "APNs delivery failed"
        }
        .to_owned(),
    })
}

/// The ES256 provider token APNs expects, signed with the `.p8` key and cached up to 45 min
/// so batches don't re-sign EC keys on every notification (`kid` is the key id, `iss` the team id).
type CachedPushToken = Option<(Vec<u8>, i64, String)>;

fn apns_jwt(key_id: String, team_id: String, p8: &str, iat: i64) -> Option<String> {
    const APNS_JWT_TTL_SECS: i64 = 45 * 60;
    static CACHE: OnceLock<Mutex<CachedPushToken>> = OnceLock::new();
    let cache_key = Sha256::new()
        .chain_update(key_id.as_bytes())
        .chain_update(b":")
        .chain_update(team_id.as_bytes())
        .chain_update(b":")
        .chain_update(p8.as_bytes())
        .finalize()
        .to_vec();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((k, cached_iat, token)) = guard.as_ref() {
            if k == &cache_key && (iat - cached_iat).abs() < APNS_JWT_TTL_SECS {
                return Some(token.clone());
            }
        }
    }
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some(key_id);
    let encoding_key = EncodingKey::from_ec_pem(p8.as_bytes()).ok()?;
    let token =
        jsonwebtoken::encode(&header, &ApnsClaims { iss: team_id, iat }, &encoding_key).ok()?;
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((cache_key, iat, token.clone()));
    }
    Some(token)
}

fn apns_payload(kind: &str) -> serde_json::Value {
    json!({
        "aps": {
            "alert": {
                "title": CONTENT_FREE_TITLE,
                "body": match kind {
                    "test" => "This is a test Ohiyo notification.",
                    "call" => CALL_BODY,
                    _ => CONTENT_FREE_BODY,
                }
            },
            "sound": "default",
            "thread-id": "ohiyo"
        },
        "kind": kind
    })
}

#[derive(Deserialize)]
struct FcmServiceAccount {
    project_id: String,
    client_email: String,
    private_key: String,
    #[serde(default)]
    token_uri: Option<String>,
}

#[derive(Serialize)]
struct FcmClaims<'a> {
    iss: &'a str,
    scope: &'a str,
    aud: &'a str,
    iat: i64,
    exp: i64,
}

async fn send_fcm(http: &Client, job: &DeliveryJob) -> ProviderSendResult {
    let account = match fcm_service_account() {
        Ok(Some(account)) => account,
        Ok(None) => {
            return ProviderSendResult::MissingProvider("FCM service account missing".to_owned())
        }
        Err(_) => {
            return ProviderSendResult::MissingProvider("FCM service account invalid".to_owned())
        }
    };
    let token = match fcm_access_token(http, &account).await {
        Ok(token) => token,
        Err(reason) => return ProviderSendResult::Failed(transient(&reason)),
    };
    let Some(device_token) = job.endpoint.as_deref() else {
        return ProviderSendResult::Failed(permanent("FCM token missing"));
    };
    let url = format!(
        "https://fcm.googleapis.com/v1/projects/{}/messages:send",
        account.project_id
    );
    let payload = fcm_payload(device_token, &job.kind);
    let res = http
        .post(url)
        .bearer_auth(token)
        .json(&payload)
        .send()
        .await;
    let Ok(res) = res else {
        return ProviderSendResult::Failed(transient("FCM request failed"));
    };
    let status = res.status();
    if status.is_success() {
        return ProviderSendResult::Sent;
    }
    let body: serde_json::Value = res.json().await.unwrap_or_else(|_| json!({}));
    let body_text = body.to_string();
    let invalid = body_text.contains("UNREGISTERED")
        || body_text.contains("INVALID_ARGUMENT")
        || body_text.contains("registration-token-not-registered");
    ProviderSendResult::Failed(SendFailure {
        retryable: status.is_server_error() || status.as_u16() == 429,
        invalid_token: invalid,
        reason: if invalid {
            "FCM token invalid"
        } else {
            "FCM delivery failed"
        }
        .to_owned(),
    })
}

fn fcm_service_account() -> Result<Option<FcmServiceAccount>, serde_json::Error> {
    if let Ok(raw) = std::env::var("OHIYO_FCM_SERVICE_ACCOUNT_JSON") {
        if !raw.trim().is_empty() {
            return serde_json::from_str(&raw).map(Some);
        }
    }
    if let Ok(path) = std::env::var("OHIYO_FCM_SERVICE_ACCOUNT_FILE") {
        if !path.trim().is_empty() {
            let raw = std::fs::read_to_string(path).unwrap_or_default();
            if raw.trim().is_empty() {
                return Ok(None);
            }
            return serde_json::from_str(&raw).map(Some);
        }
    }
    Ok(None)
}

/// The RS256 assertion, signed with the service account key, that `token_uri` exchanges
/// for an FCM access token.
fn fcm_assertion(account: &FcmServiceAccount, token_uri: &str, now: i64) -> Result<String, String> {
    let mut header = Header::new(Algorithm::RS256);
    header.typ = Some("JWT".to_owned());
    jsonwebtoken::encode(
        &header,
        &FcmClaims {
            iss: &account.client_email,
            scope: "https://www.googleapis.com/auth/firebase.messaging",
            aud: token_uri,
            iat: now,
            exp: now + 3600,
        },
        &EncodingKey::from_rsa_pem(account.private_key.as_bytes())
            .map_err(|_| "FCM private key invalid".to_owned())?,
    )
    .map_err(|_| "FCM JWT signing failed".to_owned())
}

async fn fcm_access_token(http: &Client, account: &FcmServiceAccount) -> Result<String, String> {
    const FCM_TOKEN_TTL_SECS: i64 = 50 * 60;
    static CACHE: OnceLock<tokio::sync::Mutex<CachedPushToken>> = OnceLock::new();
    let token_uri = account
        .token_uri
        .as_deref()
        .unwrap_or("https://oauth2.googleapis.com/token");
    let cache_key = Sha256::new()
        .chain_update(account.project_id.as_bytes())
        .chain_update(b":")
        .chain_update(account.client_email.as_bytes())
        .chain_update(b":")
        .chain_update(token_uri.as_bytes())
        .finalize()
        .to_vec();
    let cache = CACHE.get_or_init(|| tokio::sync::Mutex::new(None));
    let mut guard = cache.lock().await;
    let now = now_unix();
    if let Some((k, cached_at, token)) = guard.as_ref() {
        if k == &cache_key && now - cached_at < FCM_TOKEN_TTL_SECS {
            return Ok(token.clone());
        }
    }
    let assertion = fcm_assertion(account, token_uri, now)?;
    let res = http
        .post(token_uri)
        .form(&[
            ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
            ("assertion", assertion.as_str()),
        ])
        .send()
        .await
        .map_err(|_| "FCM token request failed".to_owned())?;
    if !res.status().is_success() {
        return Err("FCM token request rejected".to_owned());
    }
    let body: serde_json::Value = res
        .json()
        .await
        .map_err(|_| "FCM token response invalid".to_owned())?;
    let token = body
        .get("access_token")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .ok_or_else(|| "FCM access token missing".to_owned())?;
    *guard = Some((cache_key, now, token.clone()));
    Ok(token)
}

fn fcm_payload(token: &str, kind: &str) -> serde_json::Value {
    json!({
        "message": {
            "token": token,
            "notification": {
                "title": CONTENT_FREE_TITLE,
                "body": match kind {
                    "test" => "This is a test Ohiyo notification.",
                    "call" => CALL_BODY,
                    _ => CONTENT_FREE_BODY,
                }
            },
            "data": { "kind": kind },
            "android": { "priority": "HIGH" },
            "apns": { "payload": apns_payload(kind) }
        }
    })
}

fn transient(reason: &str) -> SendFailure {
    SendFailure {
        retryable: true,
        invalid_token: false,
        reason: reason.to_owned(),
    }
}

fn permanent(reason: &str) -> SendFailure {
    SendFailure {
        retryable: false,
        invalid_token: false,
        reason: reason.to_owned(),
    }
}

async fn mark_delivered(state: &AppState, delivery_id: &str, now: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE push_deliveries
         SET status='delivered', attempts=attempts+1, last_attempt_at=?, dispatched_at=?, last_error=NULL
         WHERE id=?",
    )
    .bind(now)
    .bind(now)
    .bind(delivery_id)
    .execute(&state.db)
    .await?;
    Ok(())
}

async fn mark_retry(
    state: &AppState,
    job: &DeliveryJob,
    now: i64,
    reason: &str,
) -> Result<(), sqlx::Error> {
    let attempts = job.attempts + 1;
    let backoff_secs = retry_delay_secs(attempts);
    sqlx::query(
        "UPDATE push_deliveries
         SET attempts=?, last_attempt_at=?, next_attempt_at=?, last_error=?
         WHERE id=?",
    )
    .bind(attempts)
    .bind(now)
    .bind(now + backoff_secs)
    .bind(sanitize_error(reason))
    .bind(&job.id)
    .execute(&state.db)
    .await?;
    Ok(())
}

async fn mark_skipped(
    state: &AppState,
    id: &str,
    now: i64,
    reason: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE push_deliveries
         SET status='skipped', last_attempt_at=?, next_attempt_at=NULL, last_error=?
         WHERE id=?",
    )
    .bind(now)
    .bind(sanitize_error(reason))
    .bind(id)
    .execute(&state.db)
    .await?;
    Ok(())
}

async fn mark_failed(
    state: &AppState,
    job: &DeliveryJob,
    now: i64,
    reason: &str,
    invalid_token: bool,
    increment_attempt: bool,
) -> Result<(), sqlx::Error> {
    let attempts = if increment_attempt {
        job.attempts + 1
    } else {
        job.attempts
    };
    let reason = if invalid_token {
        "push token invalid or expired"
    } else {
        reason
    };
    sqlx::query(
        "UPDATE push_deliveries
         SET status='failed', attempts=?, last_attempt_at=?, next_attempt_at=NULL, last_error=?
         WHERE id=?",
    )
    .bind(attempts)
    .bind(now)
    .bind(sanitize_error(reason))
    .bind(&job.id)
    .execute(&state.db)
    .await?;
    Ok(())
}

async fn disable_device(state: &AppState, device_id: &str, now: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE push_devices SET enabled=0, updated_at=? WHERE id=?")
        .bind(now)
        .bind(device_id)
        .execute(&state.db)
        .await?;
    Ok(())
}

fn retry_delay_secs(attempts: i64) -> i64 {
    match attempts {
        0 | 1 => 30,
        2 => 120,
        3 => 600,
        _ => 1800,
    }
}

fn sanitize_error(reason: &str) -> String {
    reason.chars().take(160).collect()
}

pub async fn sweep_stale_push_rows(state: &AppState) {
    let cutoff = now_unix() - 30 * 86_400;
    if let Err(e) = sqlx::query(
        "DELETE FROM push_deliveries
         WHERE (status IN ('delivered','failed','skipped') AND created_at < ?)
            OR (status = 'queued' AND created_at < ?)",
    )
    .bind(cutoff)
    .bind(now_unix() - QUEUED_NUDGE_MAX_AGE_SECS)
    .execute(&state.db)
    .await
    {
        tracing::warn!("push delivery GC failed: {e}");
    }
}

pub fn dispatcher_should_run() -> bool {
    dispatch_enabled()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_copy_never_mentions_content_fields() {
        let note = privacy_note();
        assert!(note.contains("content-free"));
        assert!(note.contains("not message text"));
    }

    #[test]
    fn content_free_payload_contains_no_content_identifiers() {
        let payload = content_free_payload("message").to_string();
        assert!(payload.contains("Ohiyo"));
        for forbidden in [
            "message_text",
            "content",
            "channel_id",
            "channel_name",
            "server_name",
            "filename",
            "invite",
            "key",
        ] {
            assert!(
                !payload.to_ascii_lowercase().contains(forbidden),
                "payload should not contain {forbidden}: {payload}"
            );
        }
    }

    #[test]
    fn web_push_keys_accept_browser_base64_and_base64url() {
        assert_eq!(web_push_key("abcd+/=="), "abcd-_");
        assert_eq!(web_push_key("abcd-_"), "abcd-_");
    }

    /// A loopback HTTP server. `/landed` answers 200; any other path redirects to
    /// `/landed`, unless `stall` is set, in which case nothing is ever answered.
    async fn loopback_server(stall: bool) -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if stall {
                        std::future::pending::<()>().await;
                    }
                    let request = String::from_utf8_lossy(&buf[..n]);
                    let response = if request.contains(" /landed ") {
                        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 302 Found\r\nLocation: /landed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    };
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn dispatch_client_does_not_follow_redirects() {
        let addr = loopback_server(false).await;
        let res = dispatch_client()
            .post(format!("http://{addr}/push"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status().as_u16(), 302);
    }

    #[tokio::test]
    async fn dispatch_client_gives_up_on_a_provider_after_ten_seconds() {
        let addr = loopback_server(true).await;
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            dispatch_client().post(format!("http://{addr}/push")).send(),
        )
        .await
        .expect("the client must time out on its own");
        let err = outcome.expect_err("a stalled provider is an error");
        assert!(err.is_timeout(), "{err}");
        assert!(started.elapsed() >= std::time::Duration::from_secs(10));
    }

    // Keys generated for these tests only (`openssl genpkey`, PKCS#8 as Apple and Google
    // issue them). They sign nothing anywhere else.
    const TEST_ONLY_APNS_P8: &str =
        include_str!("../../tests/fixtures/test-only-apns-es256-private.p8");
    const TEST_ONLY_APNS_PUBLIC: &str =
        include_str!("../../tests/fixtures/test-only-apns-es256-public.pem");
    const TEST_ONLY_FCM_PRIVATE: &str =
        include_str!("../../tests/fixtures/test-only-fcm-rs256-private.pem");
    const TEST_ONLY_FCM_PUBLIC: &str =
        include_str!("../../tests/fixtures/test-only-fcm-rs256-public.pem");

    #[test]
    fn web_push_wire_request_preserves_keys_claims_and_encrypted_payload() {
        let (receiver, _) = ece::generate_keypair_and_auth_secret().unwrap();
        let auth = [0xfb; 16];
        let mut job = DeliveryJob {
            id: "test-delivery".into(),
            device_id: None,
            kind: "message".into(),
            attempts: 0,
            platform: Some("web".into()),
            // Include a path and nondefault port to pin the previous audience behavior.
            endpoint: Some("https://fcm.googleapis.com:8443/send/test-subscription".into()),
            p256dh: None,
            auth: None,
            current_session: Some(true),
        };
        let key = PKey::private_key_from_pem(TEST_ONLY_APNS_P8.as_bytes()).unwrap();
        let sec1 = String::from_utf8(key.ec_key().unwrap().private_key_to_pem().unwrap()).unwrap();
        let public = PKey::public_key_from_pem(TEST_ONLY_APNS_PUBLIC.as_bytes()).unwrap();
        let public_ec = public.ec_key().unwrap();
        let expected_public = public_ec
            .public_key()
            .to_bytes(
                public_ec.group(),
                PointConversionForm::UNCOMPRESSED,
                &mut BigNumContext::new().unwrap(),
            )
            .unwrap();
        let http = dispatch_client();
        for (private, encoding) in [
            (TEST_ONLY_APNS_P8, base64::engine::general_purpose::STANDARD),
            (sec1.as_str(), URL_SAFE_NO_PAD),
        ] {
            job.p256dh = Some(encoding.encode(receiver.pub_as_raw().unwrap()));
            job.auth = Some(encoding.encode(auth));
            let before = now_unix();
            let request = web_push_request(&http, &job, private, "mailto:push@example.test")
                .ok()
                .expect("both PEM and browser key formats work")
                .build()
                .unwrap();
            let after = now_unix();
            assert_eq!(request.method(), reqwest::Method::POST);
            assert_eq!(request.url().as_str(), job.endpoint.as_deref().unwrap());
            assert_eq!(request.headers()["TTL"], "86400");
            assert_eq!(request.headers()["Content-Encoding"], "aes128gcm");
            assert_eq!(
                request.headers()[header::CONTENT_TYPE],
                "application/octet-stream"
            );
            let authorization = request.headers()[header::AUTHORIZATION].to_str().unwrap();
            let (jwt, public) = authorization
                .strip_prefix("vapid t=")
                .unwrap()
                .split_once(", k=")
                .unwrap();
            assert_eq!(URL_SAFE_NO_PAD.decode(public).unwrap(), expected_public);
            // Verify AWS-LC's JOSE signature independently with OpenSSL and a separate
            // public-key fixture, not the signer/provider under test.
            let (signed, signature) = jwt.rsplit_once('.').unwrap();
            let signature = URL_SAFE_NO_PAD.decode(signature).unwrap();
            assert_eq!(signature.len(), 64);
            let signature = openssl::ecdsa::EcdsaSig::from_private_components(
                openssl::bn::BigNum::from_slice(&signature[..32]).unwrap(),
                openssl::bn::BigNum::from_slice(&signature[32..]).unwrap(),
            )
            .unwrap();
            assert!(signature
                .verify(&openssl::sha::sha256(signed.as_bytes()), &public_ec)
                .unwrap());
            let (header, claims) = signed.split_once('.').unwrap();
            let header: serde_json::Value =
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).unwrap()).unwrap();
            assert_eq!(header["alg"], "ES256");
            let claims: serde_json::Value =
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).unwrap()).unwrap();
            assert_eq!(claims["aud"], "https://fcm.googleapis.com");
            assert_eq!(claims["sub"], "mailto:push@example.test");
            assert!((before + 43_200..=after + 43_200).contains(&claims["exp"].as_i64().unwrap()));
            let plaintext = ece::decrypt(
                &receiver.raw_components().unwrap(),
                &auth,
                request.body().unwrap().as_bytes().unwrap(),
            )
            .expect("the existing subscription decrypts the binary aes128gcm body");
            let payload: serde_json::Value = serde_json::from_slice(&plaintext).unwrap();
            assert_eq!(
                payload,
                json!({
                    "title": "Ohiyo", "body": "You have new activity.",
                    "tag": "ohiyo-activity", "data": {"kind": "message"},
                })
            );
        }
        for bad_key in ["invalid PEM", TEST_ONLY_FCM_PRIVATE] {
            assert!(matches!(
                web_push_request(&http, &job, bad_key, "mailto:push@example.test"),
                Err(ProviderSendResult::MissingProvider(_))
            ));
        }
        // Invalid subscription crypto must not become a retryable provider outage.
        for bad_auth in ["not base64!", "AQ"] {
            job.auth = Some(bad_auth.into());
            assert!(matches!(
                web_push_request(&http, &job, TEST_ONLY_APNS_P8, "mailto:push@example.test"),
                Err(ProviderSendResult::Failed(SendFailure {
                    retryable: false,
                    invalid_token: false,
                    ..
                }))
            ));
        }
    }

    #[test]
    fn apns_provider_token_is_es256_signed_with_the_p8_key() {
        let jwt = apns_jwt(
            "KEYID12345".to_owned(),
            "TEAMID1234".to_owned(),
            TEST_ONLY_APNS_P8,
            1_700_000_000,
        )
        .expect("a PKCS#8 P-256 key signs");
        let header = jsonwebtoken::decode_header(&jwt).unwrap();
        assert_eq!(header.alg, Algorithm::ES256);
        assert_eq!(header.kid.as_deref(), Some("KEYID12345"));
        let mut validation = jsonwebtoken::Validation::new(Algorithm::ES256);
        validation.validate_exp = false;
        validation.required_spec_claims.clear();
        let public =
            jsonwebtoken::DecodingKey::from_ec_pem(TEST_ONLY_APNS_PUBLIC.as_bytes()).unwrap();
        let claims = jsonwebtoken::decode::<serde_json::Value>(&jwt, &public, &validation)
            .expect("the signature verifies with the matching public key")
            .claims;
        assert_eq!(claims["iss"], "TEAMID1234");
        assert_eq!(claims["iat"], 1_700_000_000);
    }

    #[test]
    fn fcm_assertion_is_rs256_signed_with_the_service_account_key() {
        let account = FcmServiceAccount {
            project_id: "test-project".to_owned(),
            client_email: "push@test-project.iam.gserviceaccount.com".to_owned(),
            private_key: TEST_ONLY_FCM_PRIVATE.to_owned(),
            token_uri: None,
        };
        let token_uri = "https://oauth2.googleapis.com/token";
        let now = now_unix();
        let assertion = fcm_assertion(&account, token_uri, now).expect("a PKCS#8 RSA key signs");
        let header = jsonwebtoken::decode_header(&assertion).unwrap();
        assert_eq!(header.alg, Algorithm::RS256);
        assert_eq!(header.typ.as_deref(), Some("JWT"));
        let mut validation = jsonwebtoken::Validation::new(Algorithm::RS256);
        validation.set_audience(&[token_uri]);
        let public =
            jsonwebtoken::DecodingKey::from_rsa_pem(TEST_ONLY_FCM_PUBLIC.as_bytes()).unwrap();
        let claims = jsonwebtoken::decode::<serde_json::Value>(&assertion, &public, &validation)
            .expect("the signature verifies with the matching public key")
            .claims;
        assert_eq!(claims["iss"], account.client_email);
        assert_eq!(
            claims["scope"],
            "https://www.googleapis.com/auth/firebase.messaging"
        );
        assert_eq!(claims["iat"], now);
        assert_eq!(claims["exp"], now + 3600);
    }

    #[test]
    fn fcm_and_apns_payloads_are_generic() {
        let fcm = fcm_payload("token-redacted", "message").to_string();
        let apns = apns_payload("message").to_string();
        for payload in [fcm, apns] {
            assert!(payload.contains("Ohiyo"));
            assert!(payload.contains("message"));
            assert!(!payload.contains("channel"));
            assert!(!payload.contains("filename"));
            assert!(!payload.contains("invite"));
        }
    }
}
