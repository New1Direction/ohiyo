//! An encrypted DM is stored as one ciphertext per device, so it is longer than the text it
//! carries. It gets room for a full-length message on every device it is addressed to, and
//! that room can't be used for anything else.

mod common;

use base64::{engine::general_purpose::STANDARD, Engine};
use common::{AuthOk, TestServer};
use serde_json::{json, Map, Value};

/// The bytes the encryption adds to a message, at most (a first message to a device).
const CIPHER: usize = 200;

/// What the client sends for `plaintext` bytes of message to these devices.
fn pairwise(devices: &[String], plaintext: usize) -> String {
    let copy = json!({ "t": 3, "b": STANDARD.encode(vec![7u8; plaintext + CIPHER]) });
    let copies: Map<String, Value> = devices.iter().map(|d| (d.clone(), copy.clone())).collect();
    let json = json!({ "s": 1_234_567, "r": copies }).to_string();
    format!("sig2.{}", STANDARD.encode(json))
}

fn group(plaintext: usize) -> String {
    let json = json!({
        "kid": 1, "it": 0, "ep": 0,
        "ct": STANDARD.encode(vec![7u8; plaintext + 16]),
        "sig": STANDARD.encode([7u8; 64]),
        "iv": STANDARD.encode([7u8; 12]),
    });
    format!("grp1.{}", STANDARD.encode(json.to_string()))
}

fn devices(user: &AuthOk, count: usize) -> Vec<String> {
    (0..count)
        .map(|n| format!("{}.{}", user.id, 1_000_000_000 + n))
        .collect()
}

struct Chat {
    srv: TestServer,
    alice: AuthOk,
    bob: AuthOk,
    dm: String,
}

async fn chat() -> Chat {
    let srv = TestServer::start().await;
    let alice = srv.register("sealedalice", "password123").await;
    let bob = srv.register("sealedbob", "password123").await;
    let dm: Value = srv
        .post_json_auth(
            "/api/v1/users/@me/dms",
            &alice.token,
            json!({ "recipient_id": bob.id }),
        )
        .await
        .json()
        .await
        .unwrap();
    let dm = dm["id"].as_str().expect("a DM").to_owned();
    Chat {
        srv,
        alice,
        bob,
        dm,
    }
}

impl Chat {
    async fn send(&self, channel: &str, content: String) -> reqwest::Response {
        self.srv
            .post_json_auth(
                &format!("/api/v1/channels/{channel}/messages"),
                &self.alice.token,
                json!({ "content": content }),
            )
            .await
    }

    /// Bob's devices and Alice's other ones, `each` per person.
    fn everyone(&self, each: usize) -> Vec<String> {
        [devices(&self.bob, each), devices(&self.alice, each)].concat()
    }
}

#[tokio::test]
async fn a_full_length_encrypted_dm_fits_however_many_devices_get_a_copy() {
    let chat = chat().await;
    for each in [1, 2, 10] {
        let envelope = pairwise(&chat.everyone(each), 4000);
        let res = chat.send(&chat.dm, envelope.clone()).await;
        assert_eq!(res.status(), 200, "{each} devices each");
        let sent: Value = res.json().await.unwrap();
        assert_eq!(sent["content"], envelope, "stored whole");

        let edited = chat
            .srv
            .patch_json_auth(
                &format!(
                    "/api/v1/channels/{}/messages/{}",
                    chat.dm,
                    sent["id"].as_str().unwrap()
                ),
                &chat.alice.token,
                json!({ "content": envelope }),
            )
            .await;
        assert_eq!(edited.status(), 200, "an edit, {each} devices each");
    }
}

#[tokio::test]
async fn a_full_length_encrypted_group_message_fits() {
    let chat = chat().await;
    let made: Value = chat
        .srv
        .post_json_auth(
            "/api/v1/users/@me/group-dms",
            &chat.alice.token,
            json!({ "recipient_ids": [chat.bob.id] }),
        )
        .await
        .json()
        .await
        .unwrap();
    let id = made["id"].as_str().unwrap();
    assert_eq!(chat.send(id, group(4000)).await.status(), 200);
    assert_eq!(chat.send(id, group(8000)).await.status(), 400);
    // A group message is one ciphertext, never one per device.
    let pairwise = pairwise(&chat.everyone(1), 4000);
    assert_eq!(chat.send(id, pairwise).await.status(), 400);
}

#[tokio::test]
async fn the_extra_room_is_only_for_ciphertext_addressed_to_this_dm() {
    let chat = chat().await;
    let carol = chat.srv.register("sealedcarol", "password123").await;
    let space: Value = chat
        .srv
        .post_json_auth(
            "/api/v1/servers",
            &chat.alice.token,
            json!({ "name": "Space" }),
        )
        .await
        .json()
        .await
        .unwrap();
    let general = space["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["channel_type"] == "text")
        .and_then(|c| c["id"].as_str())
        .unwrap();
    let everyone = chat.everyone(2);

    let mut stranger = everyone.clone();
    stranger.extend(devices(&carol, 1));
    let cases = [
        ("text", &chat.dm[..], "a".repeat(4001)),
        (
            "a prefix on text",
            &chat.dm,
            format!("sig2.{}", "A".repeat(8000)),
        ),
        (
            "too long for its devices",
            &chat.dm,
            pairwise(&everyone, 8000),
        ),
        ("someone else's device", &chat.dm, pairwise(&stranger, 4000)),
        (
            "too many devices",
            &chat.dm,
            pairwise(&devices(&chat.bob, 11), 4000),
        ),
        ("a space channel", general, pairwise(&everyone, 4000)),
        ("megabytes", &chat.dm, pairwise(&everyone, 1_000_000)),
    ];
    for (what, channel, content) in cases {
        let res = chat.send(channel, content).await;
        assert_eq!(res.status(), 400, "{what}");
        assert_eq!(
            res.text().await.unwrap(),
            "message too long (max 4000 chars)",
            "{what}"
        );
    }
}

/// Without a budget, thirty of the largest envelopes every ten seconds would fill a disk.
#[tokio::test]
async fn one_account_can_only_send_so_many_bytes_of_long_envelopes() {
    let chat = chat().await;
    let largest = pairwise(&chat.everyone(10), 4000);
    let mut accepted = 0;
    let refused = loop {
        let res = chat.send(&chat.dm, largest.clone()).await;
        if res.status() != 200 {
            break res.status();
        }
        accepted += largest.len();
    };
    assert_eq!(refused, 429);
    assert!(accepted > 1024 * 1024, "room for real use: {accepted}");
    assert!(
        accepted <= 2 * 1024 * 1024,
        "but no more than 2 MiB: {accepted}"
    );
    // Ordinary messages still go through.
    assert_eq!(chat.send(&chat.dm, "hi".into()).await.status(), 200);
}
