//! How long a message's stored text may be.
//!
//! Text people can read is capped at [`MAX_MESSAGE_BYTES`]. An encrypted message can't be
//! held to that: a `sig2.` envelope carries one ciphertext for every device of both people
//! in the DM, base64-encoded twice, and each copy also holds the keys of the message's
//! attachments. Under the plain cap, a 400-character message or a single photo was refused
//! as soon as three devices were involved. So an envelope gets room for the same amount of
//! text and attachments as any other message, for each device it is addressed to, and
//! nothing more. The server still can't read any of it.

use std::{collections::HashMap, time::Duration};

use axum::http::StatusCode;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{de::IgnoredAny, Deserialize};

use super::{messages::MAX_MESSAGE_BYTES, signal::MAX_DEVICES_PER_USER};
use crate::AppState;

/// Room for one attachment's name, type, address and file key inside the ciphertext.
const ATTACHMENT_BYTES: usize = 1024;
/// What the encryption adds to one copy: ratchet header, key exchange, padding and MAC.
const CIPHER_BYTES: usize = 512;
/// One copy's `"<user id>.<device id>":{"t":3,"b":""},`, or a group envelope's other fields.
const ENTRY_BYTES: usize = 512;
/// People in a DM.
const DM_PEOPLE: usize = 2;

/// Envelope bytes over the plain cap one account may send per [`BUDGET_WINDOW`], counted in
/// [`BUDGET_UNIT`]s. The per-message limits alone would let one account write gigabytes an
/// hour. 2 MiB is about 250 long messages a minute between two people with two devices each.
const BUDGET_UNIT: usize = 8 * 1024;
const BUDGET_UNITS: usize = 256;
const BUDGET_WINDOW: Duration = Duration::from_secs(60);

type Refusal = (StatusCode, String);

/// Refuse `content` if it is longer than a message in this channel may be. `attachments` is
/// how many files the message carries.
pub(crate) async fn ensure_fits(
    state: &AppState,
    channel_id: &str,
    user_id: &str,
    content: &str,
    attachments: usize,
) -> Result<(), Refusal> {
    if content.len() <= MAX_MESSAGE_BYTES {
        return Ok(());
    }
    // Before anything is decoded: no envelope is longer than one for every device allowed.
    let most_copies = DM_PEOPLE * MAX_DEVICES_PER_USER as usize;
    if content.len() > envelope_allowance(most_copies, attachments) {
        return Err(too_long());
    }
    let channel_type: Option<String> =
        sqlx::query_scalar("SELECT channel_type FROM channels WHERE id = ?")
            .bind(channel_id)
            .fetch_optional(&state.db)
            .await
            .map_err(crate::api::error::internal)?;
    let copies = match channel_type.as_deref() {
        Some("dm") => {
            let people: Vec<String> =
                sqlx::query_scalar("SELECT user_id FROM dm_participants WHERE channel_id = ?")
                    .bind(channel_id)
                    .fetch_all(&state.db)
                    .await
                    .map_err(crate::api::error::internal)?;
            pairwise_copies(content, &people)
        }
        // One ciphertext that every member can open.
        Some("group_dm") => is_group_envelope(content).then_some(1),
        // Space channels aren't end-to-end encrypted.
        _ => None,
    };
    if copies.is_none_or(|copies| content.len() > envelope_allowance(copies, attachments)) {
        return Err(too_long());
    }
    if !state.rate.check_cost(
        &format!("sealed-bytes:{user_id}"),
        content.len().div_ceil(BUDGET_UNIT),
        BUDGET_UNITS,
        BUDGET_WINDOW,
    ) {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            "you're sending messages too fast".into(),
        ));
    }
    Ok(())
}

fn too_long() -> Refusal {
    (
        StatusCode::BAD_REQUEST,
        "message too long (max 4000 chars)".into(),
    )
}

const fn base64_len(bytes: usize) -> usize {
    bytes.div_ceil(3) * 4
}

/// The longest envelope holding `copies` ciphertexts of a full-length message.
const fn envelope_allowance(copies: usize, attachments: usize) -> usize {
    // With attachments the text travels as JSON (where a line break or a quote takes two
    // bytes) next to their keys, base64-encoded; without them it is encrypted as it is.
    let plaintext = if attachments == 0 {
        MAX_MESSAGE_BYTES
    } else {
        base64_len(2 * MAX_MESSAGE_BYTES + attachments * ATTACHMENT_BYTES)
    };
    let copy = base64_len(plaintext + CIPHER_BYTES) + ENTRY_BYTES;
    "sig2.".len() + base64_len(copies * copy)
}

/// How many devices a `sig2.` envelope is addressed to. None unless it is one, with every
/// copy for a device of someone in `people`, and no more devices than each may have.
fn pairwise_copies(content: &str, people: &[String]) -> Option<usize> {
    #[derive(Deserialize)]
    struct Envelope {
        r: HashMap<String, IgnoredAny>,
    }
    let json = STANDARD.decode(content.strip_prefix("sig2.")?).ok()?;
    let envelope: Envelope = serde_json::from_slice(&json).ok()?;
    let mut devices: HashMap<&str, i64> = HashMap::new();
    for address in envelope.r.keys() {
        let (person, device) = address.rsplit_once('.')?;
        device.parse::<u32>().ok()?;
        if !people.iter().any(|id| id == person) {
            return None;
        }
        let count = devices.entry(person).or_default();
        *count += 1;
        if *count > MAX_DEVICES_PER_USER {
            return None;
        }
    }
    Some(envelope.r.len())
}

/// Whether `content` is a `grp1.` envelope: base64 of JSON with a ciphertext in it.
fn is_group_envelope(content: &str) -> bool {
    #[derive(Deserialize)]
    struct Envelope {
        #[serde(rename = "ct")]
        _ciphertext: String,
    }
    content
        .strip_prefix("grp1.")
        .and_then(|body| STANDARD.decode(body).ok())
        .is_some_and(|json| serde_json::from_slice::<Envelope>(&json).is_ok())
}
