mod common;

use common::TestServer;
use serde_json::{json, Value};
use server::tenant_pool::{TenantPool, POOLED_MACHINE_PREFIX, POOLED_VOLUME_PREFIX};
use server::types::now_unix;

struct TempDir(std::path::PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn pooled_tenants_isolate_databases_and_survive_lru_eviction() {
    let dir = TempDir(
        std::env::temp_dir().join(format!("ohiyo-tenant-pool-test-{}", uuid::Uuid::new_v4())),
    );
    let pool_dir = dir.0.clone();

    let srv = TestServer::start_with(move |state| {
        // Cap at 1 open tenant router to force eviction on switching communities.
        state.tenant_pool = TenantPool::with_dir_and_cap(pool_dir, 1);
    })
    .await;

    let owner = srv.register("poolowner", "supersecret123").await;
    let now = now_unix();
    for (id, sub) in [("inst-alpha", "alpha"), ("inst-beta", "beta")] {
        sqlx::query(
            "INSERT INTO hosted_instances
             (id, owner_id, name, subdomain, region, tier, status, machine_id, volume_id, created_at, updated_at)
             VALUES (?,?,?,?,?,?,?,?,?,?,?)",
        )
        .bind(id)
        .bind(&owner.id)
        .bind(sub)
        .bind(sub)
        .bind("iad")
        .bind("free")
        .bind("healthy")
        .bind(format!("{POOLED_MACHINE_PREFIX}{id}"))
        .bind(format!("{POOLED_VOLUME_PREFIX}{id}"))
        .bind(now)
        .bind(now)
        .execute(&srv.state.db)
        .await
        .unwrap();
    }

    // Register Alice inside alpha.ohiyo.gg.
    let res = srv
        .client
        .post(srv.url("/api/v1/auth/register"))
        .header(reqwest::header::HOST, "alpha.ohiyo.gg")
        .json(&json!({ "username": "alice", "password": "password123" }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let alice: Value = res.json().await.unwrap();
    let alice_token = alice["token"].as_str().unwrap().to_owned();
    assert_eq!(srv.state.tenant_pool.len().await, 1);

    // Register Bob inside beta.ohiyo.gg — evicts alpha (max_open = 1).
    let res = srv
        .client
        .post(srv.url("/api/v1/auth/register"))
        .header(reqwest::header::HOST, "beta.ohiyo.gg")
        .json(&json!({ "username": "bob", "password": "password123" }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(srv.state.tenant_pool.len().await, 1);

    // Alice's token must NOT authenticate on beta.ohiyo.gg (isolated SQLite DBs).
    let wrong_tenant = srv
        .client
        .get(srv.url("/api/v1/users/@me"))
        .header(reqwest::header::HOST, "beta.ohiyo.gg")
        .bearer_auth(&alice_token)
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_tenant.status(), 401);

    // Switching back to alpha.ohiyo.gg lazily reopens its persisted DB and keeps Alice intact.
    let reopened = srv
        .client
        .get(srv.url("/api/v1/users/@me"))
        .header(reqwest::header::HOST, "alpha.ohiyo.gg")
        .bearer_auth(&alice_token)
        .send()
        .await
        .unwrap();
    assert_eq!(reopened.status(), 200);
    let me: Value = reopened.json().await.unwrap();
    assert_eq!(me["username"], "alice");
}
