//! Signal Protocol (X3DH) prekey directory — multi-device. Each of a user's devices
//! publishes its own identity key, signed prekey, and one-time prekeys under
//! (user_id, device_id). A sender fetches every device's bundle (`/prekey-bundles`)
//! and fans out an encrypted copy to each. The server holds only PUBLIC keys — it can
//! never read message content. One-time prekeys are single-use (popped on fetch).

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};

use crate::{
    auth::AuthUser,
    gateway::broadcast_to_user,
    types::{now_unix, GatewayEvent},
    AppState,
};

fn ise<E: std::fmt::Display>(e: E) -> (StatusCode, String) {
    crate::api::error::internal(e)
}

/// Most Signal devices one user may register.
pub(crate) const MAX_DEVICES_PER_USER: i64 = 10;
/// One-time prekeys one device may hold. Each start of an encrypted session takes one,
/// and clients top up a few at a time; without a bound, publishing new ids in a loop
/// fills the disk.
const MAX_PREKEYS_PER_DEVICE: i64 = 500;
/// Key publishes per account per minute. A device publishes when it starts and when it
/// tops up its prekeys.
const PUBLISH_KEYS_PER_MIN: usize = 30;

/// Prekey-bundle fetches per minute per caller; over it, 429. A first message to a full
/// 20-member group takes about 21 fetches, so this leaves room for several.
const BUNDLE_FETCHES_PER_CALLER: usize = 120;
/// Bundle fetches per minute per target user, from all callers, that hand out one-time
/// prekeys. Past it, bundles still come back, without a one-time prekey: nobody can
/// drain a user's one-time prekeys, and nobody can block new sessions with them either.
const BUNDLE_FETCHES_PER_TARGET: usize = 60;
const BUNDLE_FETCH_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Deserialize)]
pub struct SignedPreKeyIn {
    pub key_id: i64,
    pub public_key: String,
    pub signature: String,
}

#[derive(Deserialize)]
pub struct OneTimePreKeyIn {
    pub key_id: i64,
    pub public_key: String,
}

#[derive(Deserialize)]
pub struct PublishKeysBody {
    /// This device's stable id (1..2^31). Distinguishes a user's devices.
    pub device_id: i64,
    pub identity_key: String,
    pub registration_id: i64,
    pub signed_prekey: SignedPreKeyIn,
    #[serde(default)]
    pub one_time_prekeys: Vec<OneTimePreKeyIn>,
}

/// POST /signal/keys — publish/refresh this device's identity + signed prekey and add
/// a batch of one-time prekeys (keyed by this user + device).
pub async fn publish_keys(
    auth: AuthUser,
    State(state): State<AppState>,
    Json(b): Json<PublishKeysBody>,
) -> Result<StatusCode, (StatusCode, String)> {
    if b.identity_key.len() > 1000
        || b.signed_prekey.public_key.len() > 1000
        || b.signed_prekey.signature.len() > 1000
    {
        return Err((StatusCode::BAD_REQUEST, "key too large".into()));
    }
    if b.one_time_prekeys.len() > 200 {
        return Err((StatusCode::BAD_REQUEST, "too many one-time prekeys".into()));
    }
    if !state.rate.check(
        &format!("publish-keys:{}", auth.0),
        PUBLISH_KEYS_PER_MIN,
        std::time::Duration::from_secs(60),
    ) {
        return Err((StatusCode::TOO_MANY_REQUESTS, "slow down".into()));
    }

    // Take the write lock up front. This reads before it writes, and a read transaction
    // that later upgrades fails at once (no busy wait) if another write lands in between:
    // a new device's first publish raced its own gateway sign-in and got a 500.
    let mut tx = state.db.begin_with("BEGIN IMMEDIATE").await.map_err(ise)?;

    // Tombstone check: a device_id that has ever been used keeps its identity key pinned
    // even across removal, so delete-then-republish can't swap in a new identity key.
    let tomb: Option<String> = sqlx::query_scalar(
        "SELECT identity_key FROM signal_device_tombstones WHERE user_id = ? AND device_id = ?",
    )
    .bind(&auth.0)
    .bind(b.device_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(ise)?;
    if tomb.is_some_and(|k| k != b.identity_key) {
        return Err((StatusCode::CONFLICT, "conflict".into()));
    }

    // Refreshing an existing device is always allowed, even on an account that registered
    // more than the cap before it existed; a new one only under the cap.
    let existing_device: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM signal_identity WHERE user_id = ? AND device_id = ?")
            .bind(&auth.0)
            .bind(b.device_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(ise)?;
    if existing_device.is_none() {
        let devices: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM signal_identity WHERE user_id = ?")
                .bind(&auth.0)
                .fetch_one(&mut *tx)
                .await
                .map_err(ise)?;
        if devices >= MAX_DEVICES_PER_USER {
            return Err((
                StatusCode::FORBIDDEN,
                "too many devices (max 10) — remove one first".into(),
            ));
        }
    }

    // Atomic identity-key pin. identity_key is NOT in the DO UPDATE SET (a conflicting row
    // keeps its key), and the WHERE makes the update apply only when the incoming key
    // already matches the stored one — a mismatch updates 0 rows, which we reject. Doing
    // it in one statement is race-free, unlike a separate SELECT-then-write.
    let res = sqlx::query(
        "INSERT INTO signal_identity
           (user_id, device_id, identity_key, registration_id, signed_prekey_id, signed_prekey, signed_prekey_sig, updated_at)
         VALUES (?,?,?,?,?,?,?,?)
         ON CONFLICT(user_id, device_id) DO UPDATE SET
           registration_id=excluded.registration_id, signed_prekey_id=excluded.signed_prekey_id,
           signed_prekey=excluded.signed_prekey, signed_prekey_sig=excluded.signed_prekey_sig,
           updated_at=excluded.updated_at
         WHERE signal_identity.identity_key = excluded.identity_key",
    )
    .bind(&auth.0)
    .bind(b.device_id)
    .bind(&b.identity_key)
    .bind(b.registration_id)
    .bind(b.signed_prekey.key_id)
    .bind(&b.signed_prekey.public_key)
    .bind(&b.signed_prekey.signature)
    .bind(now_unix())
    .execute(&mut *tx)
    .await
    .map_err(ise)?;
    if res.rows_affected() == 0 {
        return Err((StatusCode::CONFLICT, "conflict".into())); // identity key is pinned
    }

    // Up to MAX_PREKEYS_PER_DEVICE; past that the rest are not kept.
    let held: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM signal_one_time_prekeys WHERE user_id = ? AND device_id = ?",
    )
    .bind(&auth.0)
    .bind(b.device_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(ise)?;
    let mut room = (MAX_PREKEYS_PER_DEVICE - held).max(0);
    for otk in &b.one_time_prekeys {
        if room == 0 {
            break;
        }
        if otk.public_key.len() > 1000 {
            continue;
        }
        let stored = sqlx::query(
            "INSERT OR IGNORE INTO signal_one_time_prekeys (user_id, device_id, key_id, public_key) VALUES (?,?,?,?)",
        )
        .bind(&auth.0)
        .bind(b.device_id)
        .bind(otk.key_id)
        .bind(&otk.public_key)
        .execute(&mut *tx)
        .await
        .map_err(ise)?
        .rows_affected();
        room -= stored as i64;
    }
    tx.commit().await.map_err(ise)?;
    if existing_device.is_none() {
        // A first publish is a new device on the account. Tell its other sessions now,
        // not when they next happen to read the device list.
        broadcast_to_user(
            &state.sessions,
            &auth.0,
            &GatewayEvent::DeviceAdded {
                device_id: b.device_id,
            },
        );
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
pub struct SignedPreKeyOut {
    pub key_id: i64,
    pub public_key: String,
    pub signature: String,
}

#[derive(Serialize)]
pub struct OneTimePreKeyOut {
    pub key_id: i64,
    pub public_key: String,
}

#[derive(Serialize)]
pub struct PreKeyBundleOut {
    pub device_id: i64,
    pub identity_key: String,
    pub registration_id: i64,
    pub signed_prekey: SignedPreKeyOut,
    /// None when this device has run out of one-time prekeys (X3DH still works, with
    /// slightly weaker first-message secrecy — the client should replenish).
    pub one_time_prekey: Option<OneTimePreKeyOut>,
}

/// GET /users/{user_id}/prekey-bundles — a bundle for EACH of the user's devices,
/// popping one one-time prekey per device (single-use). The sender encrypts a copy
/// for every returned device.
pub async fn get_bundles(
    auth: AuthUser,
    Path(user_id): Path<String>,
    State(state): State<AppState>,
) -> Result<Json<Vec<PreKeyBundleOut>>, (StatusCode, String)> {
    if !state.rate.check(
        &format!("prekey-caller:{}", auth.0),
        BUNDLE_FETCHES_PER_CALLER,
        BUNDLE_FETCH_WINDOW,
    ) {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            "too many key lookups — try again in a minute".into(),
        ));
    }
    // An unknown user has no devices: answer with no bundles, as before, without minting
    // a per-target limiter key for a made-up id.
    let target_exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM users WHERE id = ?")
        .bind(&user_id)
        .fetch_optional(&state.db)
        .await
        .map_err(ise)?;
    if target_exists.is_none() {
        return Ok(Json(Vec::new()));
    }
    let hand_out_one_time_prekeys = state.rate.check(
        &format!("prekey-target:{user_id}"),
        BUNDLE_FETCHES_PER_TARGET,
        BUNDLE_FETCH_WINDOW,
    );
    let devices: Vec<(i64, String, i64, i64, String, String)> = sqlx::query_as(
        "SELECT device_id, identity_key, registration_id, signed_prekey_id, signed_prekey, signed_prekey_sig
         FROM signal_identity WHERE user_id = ?",
    )
    .bind(&user_id)
    .fetch_all(&state.db)
    .await
    .map_err(ise)?;

    let mut out = Vec::with_capacity(devices.len());
    for (device_id, identity_key, registration_id, spk_id, spk, spk_sig) in devices {
        // Pop one one-time prekey for this device in a single statement, so concurrent
        // fetches can never hand out the same key (single-use). Past the target's
        // budget, the bundle goes out without one, as when the device has run out.
        let otk: Option<(i64, String)> = if hand_out_one_time_prekeys {
            sqlx::query_as(
                "DELETE FROM signal_one_time_prekeys
                 WHERE user_id = ? AND device_id = ? AND key_id = (
                   SELECT key_id FROM signal_one_time_prekeys
                   WHERE user_id = ? AND device_id = ? LIMIT 1)
                 RETURNING key_id, public_key",
            )
            .bind(&user_id)
            .bind(device_id)
            .bind(&user_id)
            .bind(device_id)
            .fetch_optional(&state.db)
            .await
            .map_err(ise)?
        } else {
            None
        };
        let one_time_prekey =
            otk.map(|(key_id, public_key)| OneTimePreKeyOut { key_id, public_key });

        out.push(PreKeyBundleOut {
            device_id,
            identity_key,
            registration_id,
            signed_prekey: SignedPreKeyOut {
                key_id: spk_id,
                public_key: spk,
                signature: spk_sig,
            },
            one_time_prekey,
        });
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
pub struct CountQuery {
    pub device_id: i64,
}

/// GET /signal/keys/count?device_id=N — one-time prekeys left for this device, so the
/// client knows when to upload more.
pub async fn prekey_count(
    auth: AuthUser,
    Query(q): Query<CountQuery>,
    State(state): State<AppState>,
) -> Json<serde_json::Value> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM signal_one_time_prekeys WHERE user_id = ? AND device_id = ?",
    )
    .bind(&auth.0)
    .bind(q.device_id)
    .fetch_one(&state.db)
    .await
    .unwrap_or(0);
    Json(serde_json::json!({ "count": n }))
}

#[derive(Serialize)]
pub struct DeviceOut {
    pub device_id: i64,
    pub updated_at: i64,
}

/// GET /users/@me/devices — list this account's registered Signal devices. Read-only;
/// does NOT pop one-time prekeys (unlike get_bundles), so it's safe for display.
pub async fn list_devices(
    auth: AuthUser,
    State(state): State<AppState>,
) -> Result<Json<Vec<DeviceOut>>, (StatusCode, String)> {
    let rows: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT device_id, updated_at FROM signal_identity WHERE user_id = ? ORDER BY device_id",
    )
    .bind(&auth.0)
    .fetch_all(&state.db)
    .await
    .map_err(ise)?;
    Ok(Json(
        rows.into_iter()
            .map(|(device_id, updated_at)| DeviceOut {
                device_id,
                updated_at,
            })
            .collect(),
    ))
}

/// DELETE /users/@me/devices/{device_id} — revoke a device from the directory: drop its
/// identity key + prekeys so no one can start new sessions with it. Tombstones the
/// device's identity key first so it can't be re-published under a different key.
pub async fn remove_device(
    auth: AuthUser,
    Path(device_id): Path<i64>,
    State(state): State<AppState>,
) -> Result<StatusCode, (StatusCode, String)> {
    let mut tx = state.db.begin().await.map_err(ise)?;
    // Remember the device's identity key (so the pin survives removal).
    sqlx::query(
        "INSERT INTO signal_device_tombstones (user_id, device_id, identity_key)
         SELECT user_id, device_id, identity_key FROM signal_identity
           WHERE user_id = ? AND device_id = ?
         ON CONFLICT(user_id, device_id) DO UPDATE SET identity_key = excluded.identity_key",
    )
    .bind(&auth.0)
    .bind(device_id)
    .execute(&mut *tx)
    .await
    .map_err(ise)?;
    sqlx::query("DELETE FROM signal_one_time_prekeys WHERE user_id = ? AND device_id = ?")
        .bind(&auth.0)
        .bind(device_id)
        .execute(&mut *tx)
        .await
        .map_err(ise)?;
    let removed = sqlx::query("DELETE FROM signal_identity WHERE user_id = ? AND device_id = ?")
        .bind(&auth.0)
        .bind(device_id)
        .execute(&mut *tx)
        .await
        .map_err(ise)?
        .rows_affected();
    tx.commit().await.map_err(ise)?;
    if removed > 0 {
        rekey_groups_of(&state, &auth.0).await;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Each member's sender key reached every device of every member, the one just removed
/// included. Move every group the account is in to a new epoch and tell the members, so
/// each rotates its sender key and hands the new one only to the devices that remain.
async fn rekey_groups_of(state: &AppState, user_id: &str) {
    let groups: Vec<String> = match sqlx::query_scalar(
        "SELECT c.id FROM channels c JOIN dm_participants dp ON dp.channel_id = c.id
         WHERE dp.user_id = ? AND c.channel_type = 'group_dm'",
    )
    .bind(user_id)
    .fetch_all(&state.db)
    .await
    {
        Ok(groups) => groups,
        Err(e) => {
            tracing::warn!("couldn't list groups to rekey after a device was removed: {e}");
            return;
        }
    };
    for channel_id in groups {
        match crate::api::users::bump_epoch(state, &channel_id).await {
            Ok(epoch) => crate::api::users::broadcast_members(state, &channel_id, epoch).await,
            Err((_, e)) => tracing::warn!(
                channel_id = %channel_id,
                "couldn't rekey a group after a device was removed: {e}"
            ),
        }
    }
}

#[derive(Serialize)]
pub struct IdentityKeyOut {
    pub device_id: i64,
    pub identity_key: String,
}

/// GET /users/{user_id}/identity-keys — every device's identity key for a user, with NO
/// one-time-prekey consumption (unlike get_bundles). Lets a client compute the FULL
/// multi-device safety number for out-of-band verification (covers devices it hasn't yet
/// messaged). The directory is untrusted — the out-of-band comparison is what detects a
/// server that lies about a user's device set.
pub async fn get_identity_keys(
    _auth: AuthUser,
    Path(user_id): Path<String>,
    State(state): State<AppState>,
) -> Result<Json<Vec<IdentityKeyOut>>, (StatusCode, String)> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT device_id, identity_key FROM signal_identity WHERE user_id = ? ORDER BY device_id",
    )
    .bind(&user_id)
    .fetch_all(&state.db)
    .await
    .map_err(ise)?;
    Ok(Json(
        rows.into_iter()
            .map(|(device_id, identity_key)| IdentityKeyOut {
                device_id,
                identity_key,
            })
            .collect(),
    ))
}
