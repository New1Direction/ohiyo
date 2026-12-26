//! What happens for every message or connection in a space must not be done one person at a
//! time: who may see a channel is read at once, with the same answer as asking for each
//! person; one message queues everyone's phones in one go; and someone who connects is told
//! about everyone who is online, however many that is.

mod common;

use std::collections::HashSet;

use common::{ws::Gateway, AuthOk, TestServer};
use serde_json::{json, Value};
use server::api::roles::{channel_permissions, perm, who_can_view};
use server::types::GatewayEvent;
use sqlx::SqlitePool;

/// More people than a connection's event queue holds.
const CROWD: usize = 700;

/// Add `count` people to the space straight in the database. Returns their ids.
async fn add_members(db: &SqlitePool, server_id: &str, count: usize) -> Vec<String> {
    let mut tx = db.begin().await.unwrap();
    let mut ids = Vec::with_capacity(count);
    for n in 0..count {
        let id = format!("crowd-{n:04}");
        sqlx::query("INSERT INTO users (id, username, display_name, password_hash, created_at) VALUES (?,?,?,'x',1)")
            .bind(&id).bind(&id).bind(&id).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO server_members (server_id, user_id, joined_at) VALUES (?,?,1)")
            .bind(server_id)
            .bind(&id)
            .execute(&mut *tx)
            .await
            .unwrap();
        ids.push(id);
    }
    tx.commit().await.unwrap();
    ids
}

async fn space(srv: &TestServer, owner: &AuthOk) -> (String, String) {
    let server: Value = srv
        .post_json_auth("/api/v1/servers", &owner.token, json!({ "name": "Big" }))
        .await
        .json()
        .await
        .unwrap();
    let text = server["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["channel_type"] == "text")
        .unwrap();
    (
        server["id"].as_str().unwrap().to_owned(),
        text["id"].as_str().unwrap().to_owned(),
    )
}

/// Mark people as connected, without opening a socket for each.
fn put_online(srv: &TestServer, ids: &[String]) {
    let mut sessions = srv.state.sessions.write().unwrap();
    for id in ids {
        let (tx, _) = tokio::sync::broadcast::channel(1);
        sessions.entry(id.clone()).or_default().insert(0, tx);
    }
}

/// Small repeatable pseudo-random numbers.
struct Dice(u64);
impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % sides
    }
    /// VIEW_CHANNEL and SEND_MESSAGES, each now and then.
    fn bits(&mut self) -> i64 {
        [
            0,
            perm::VIEW_CHANNEL,
            perm::SEND_MESSAGES,
            perm::VIEW_CHANNEL | perm::SEND_MESSAGES,
        ][self.roll(4) as usize]
    }
}

#[tokio::test]
async fn asking_who_can_view_at_once_agrees_with_asking_for_each_person() {
    let srv = TestServer::start().await;
    let owner = srv.register("bigowner", "supersecret123").await;
    let (server_id, _) = space(&srv, &owner).await;
    let db = SqlitePool::connect(srv.db_url()).await.unwrap();
    let mut members = add_members(&db, &server_id, 40).await;
    members.push(owner.id.clone());
    let mut dice = Dice(7);

    let mut roles = Vec::new();
    for n in 0..6 {
        let id = format!("role-{n}");
        // One administrator role, and one from before that permission existed.
        let permissions = match n {
            0 => perm::ADMINISTRATOR,
            1 => perm::LEGACY_MANAGE_ALL,
            _ => dice.bits(),
        };
        sqlx::query("INSERT INTO roles (id, server_id, name, color, position, permissions, is_everyone, created_at) VALUES (?,?,?,'#fff',?,?,0,1)")
            .bind(&id).bind(&server_id).bind(&id).bind(n + 1).bind(permissions)
            .execute(&db).await.unwrap();
        roles.push(id);
    }
    for (n, member) in members.iter().enumerate() {
        for (r, role) in roles.iter().enumerate() {
            // The two powerful roles are rare, so most people depend on the rules.
            let holds = if r < 2 {
                n % 13 == r
            } else {
                dice.roll(3) == 0
            };
            if holds {
                sqlx::query(
                    "INSERT INTO member_roles (server_id, user_id, role_id) VALUES (?,?,?)",
                )
                .bind(&server_id)
                .bind(member)
                .bind(role)
                .execute(&db)
                .await
                .unwrap();
            }
        }
    }
    for n in 0..2 {
        sqlx::query("INSERT INTO categories (id, server_id, name, position, created_at) VALUES (?,?,'c',0,1)")
            .bind(format!("cat-{n}")).bind(&server_id).execute(&db).await.unwrap();
    }
    let mut channels = Vec::new();
    for n in 0..12 {
        let id = format!("chan-{n}");
        let category = (n % 3 < 2).then(|| format!("cat-{}", n % 3));
        sqlx::query("INSERT INTO channels (id, server_id, name, channel_type, category_id, created_at) VALUES (?,?,'c','text',?,1)")
            .bind(&id).bind(&server_id).bind(category).execute(&db).await.unwrap();
        // A thread on it, which takes its permissions.
        sqlx::query("INSERT INTO channels (id, server_id, name, channel_type, parent_id, created_at) VALUES (?,?,'t','text',?,1)")
            .bind(format!("thread-{n}")).bind(&server_id).bind(&id).execute(&db).await.unwrap();
        channels.extend([id, format!("thread-{n}")]);
    }
    let scopes = (0..2)
        .map(|n| ("category", format!("cat-{n}")))
        .chain((0..12).map(|n| ("channel", format!("chan-{n}"))));
    for (scope_type, scope_id) in scopes {
        let mut targets = vec![("everyone", None)];
        targets.extend(roles.iter().map(|r| ("role", Some(r.clone()))));
        targets.extend(members.iter().take(6).map(|m| ("member", Some(m.clone()))));
        for (target_type, target_id) in targets {
            if dice.roll(3) != 0 {
                continue;
            }
            sqlx::query("INSERT INTO permission_overwrites (id, server_id, scope_type, scope_id, target_type, target_id, allow_permissions, deny_permissions, source, created_at) VALUES (?,?,?,?,?,?,?,?,'test',1)")
                .bind(uuid::Uuid::new_v4().to_string()).bind(&server_id).bind(scope_type).bind(&scope_id)
                .bind(target_type).bind(target_id).bind(dice.bits()).bind(dice.bits())
                .execute(&db).await.unwrap();
        }
    }

    let mut hidden = 0;
    for channel in &channels {
        let mut one_by_one = Vec::new();
        for member in &members {
            if channel_permissions(&srv.state, channel, member).await & perm::VIEW_CHANNEL != 0 {
                one_by_one.push(member.clone());
            }
        }
        hidden += members.len() - one_by_one.len();
        let at_once = who_can_view(&srv.state, channel, members.clone())
            .await
            .unwrap();
        assert_eq!(at_once, one_by_one, "{channel}");
    }
    let checked = channels.len() * members.len();
    assert!(
        hidden > checked / 5 && hidden < checked * 4 / 5,
        "a fair mix: {hidden} of {checked}"
    );
    assert!(who_can_view(&srv.state, "no-such-channel", members)
        .await
        .unwrap()
        .is_empty());
}

/// Read events until `count` different people have been announced online.
async fn seen_online(gw: &mut Gateway, count: usize) -> HashSet<String> {
    let mut seen = HashSet::new();
    while seen.len() < count {
        let ev = gw
            .wait_for(|ev| ev["t"] == "PresenceUpdate" && ev["d"]["online"] == true)
            .await;
        let id = ev["d"]["user_id"].as_str().unwrap();
        if id.starts_with("crowd-") {
            seen.insert(id.to_owned());
        }
    }
    seen
}

#[tokio::test]
async fn someone_who_connects_sees_everyone_who_is_online_and_again_after_falling_behind() {
    let srv = TestServer::start().await;
    let owner = srv.register("bigowner", "supersecret123").await;
    let (server_id, _) = space(&srv, &owner).await;
    let db = SqlitePool::connect(srv.db_url()).await.unwrap();
    let crowd = add_members(&db, &server_id, CROWD).await;
    put_online(&srv, &crowd);

    let mut gw = Gateway::connect(&srv, &owner.token).await;
    gw.wait_for(|ev| ev["t"] == "Ready").await;
    seen_online(&mut gw, CROWD).await;

    // Overflow the connection's queue: what it missed may include people coming online.
    let sender = srv.state.sessions.read().unwrap()[&owner.id]
        .values()
        .next()
        .unwrap()
        .clone();
    for i in 0..1500 {
        let _ = sender.send(GatewayEvent::MessageDelete {
            id: format!("gone-{i}"),
            channel_id: "somewhere".into(),
        });
    }
    gw.wait_for(|ev| ev["t"] == "Ready").await;
    seen_online(&mut gw, CROWD).await;
}

#[tokio::test]
async fn one_message_queues_a_push_for_everyone_who_should_get_one() {
    let srv = TestServer::start().await;
    let owner = srv.register("bigowner", "supersecret123").await;
    let (server_id, channel_id) = space(&srv, &owner).await;
    let db = SqlitePool::connect(srv.db_url()).await.unwrap();
    let crowd = add_members(&db, &server_id, CROWD).await;
    for id in &crowd {
        sqlx::query("INSERT INTO push_devices (id, user_id, platform, endpoint, enabled, created_at, updated_at, token_version) VALUES (?,?,'web',?,1,1,1,0)")
            .bind(format!("phone-{id}")).bind(id).bind(format!("https://push.invalid/{id}"))
            .execute(&db).await.unwrap();
    }
    // Four of them shouldn't be woken: here already, blocked the sender, blocked by the
    // sender, and can't see the channel.
    put_online(&srv, &crowd[..1]);
    for (blocker, blocked) in [(&crowd[1], &owner.id), (&owner.id, &crowd[2])] {
        sqlx::query("INSERT INTO user_blocks (blocker_id, blocked_id, created_at) VALUES (?,?,1)")
            .bind(blocker)
            .bind(blocked)
            .execute(&db)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO permission_overwrites (id, server_id, scope_type, scope_id, target_type, target_id, allow_permissions, deny_permissions, source, created_at) VALUES ('hide',?,'channel',?,'member',?,0,?,'test',1)")
        .bind(&server_id).bind(&channel_id).bind(&crowd[3]).bind(perm::VIEW_CHANNEL)
        .execute(&db).await.unwrap();

    // The second message adds nothing: a phone with a nudge waiting needs no other.
    for _ in 0..2 {
        let res = srv
            .post_json_auth(
                &format!("/api/v1/channels/{channel_id}/messages"),
                &owner.token,
                json!({ "content": "hello everyone" }),
            )
            .await;
        assert_eq!(res.status(), 200);
        let queued: Vec<String> = sqlx::query_scalar(
            "SELECT user_id FROM push_deliveries WHERE kind = 'message' ORDER BY user_id",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(queued, crowd[4..]);
    }
}
