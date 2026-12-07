mod common;

use common::TestServer;
use serde_json::{json, Value};

#[tokio::test]
async fn livekit_token_requires_voice_or_dm_channel() {
    std::env::set_var("LIVEKIT_ENABLED", "true");
    std::env::set_var("LIVEKIT_URL", "wss://livekit.example.invalid");
    std::env::set_var("LIVEKIT_API_KEY", "devkey");
    std::env::set_var("LIVEKIT_API_SECRET", "secret_key_for_livekit_testing_12345");

    let srv = TestServer::start().await;
    let alice = srv.register("lkalice", "supersecret123").await;
    let space: Value = srv
        .post_json_auth("/api/v1/servers", &alice.token, json!({ "name": "LK" }))
        .await
        .json()
        .await
        .unwrap();
    let channels = space["channels"].as_array().unwrap();
    let text_id = channels
        .iter()
        .find(|c| c["channel_type"] == "text")
        .unwrap()["id"]
        .as_str()
        .unwrap();
    let voice_id = channels
        .iter()
        .find(|c| c["channel_type"] == "voice")
        .unwrap()["id"]
        .as_str()
        .unwrap();

    let bad = srv
        .post_empty_auth(
            &format!("/api/v1/channels/{text_id}/livekit-token"),
            &alice.token,
        )
        .await;
    assert_eq!(bad.status(), 400);

    let ok = srv
        .post_empty_auth(
            &format!("/api/v1/channels/{voice_id}/livekit-token"),
            &alice.token,
        )
        .await;
    assert_eq!(ok.status(), 200);
    let body: Value = ok.json().await.unwrap();
    assert_eq!(body["room"], voice_id);
    assert!(!body["token"].as_str().unwrap().is_empty());
}
