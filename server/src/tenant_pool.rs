//! Pooled SQLite-per-tenant host router for free-tier Instant Servers.
//!
//! Instead of booting one always-on 512 MiB Fly Machine and 3 GiB volume per free
//! community, pooled communities each receive an isolated SQLite database and upload
//! directory under `OHIYO_TENANT_DATA_DIR/<instance_id>/`, loaded lazily on request
//! into an LRU-bounded pool of Axum routers (`OHIYO_TENANT_POOL_MAX`, default 64).

use axum::{
    extract::Request,
    http::StatusCode,
    response::{IntoResponse, Response},
    Router,
};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::{
    collections::HashMap, future::poll_fn, path::PathBuf, str::FromStr, sync::Arc, time::Instant,
};
use tokio::sync::Mutex;
use tower_service::Service;

pub const POOLED_MACHINE_PREFIX: &str = "pooled:";
pub const POOLED_VOLUME_PREFIX: &str = "pooled-vol:";

const DEFAULT_POOL_MAX: usize = 64;

#[derive(Clone)]
struct CachedTenant {
    router: Router,
    last_used: Instant,
}

#[derive(Clone)]
pub struct TenantPool {
    base_dir: PathBuf,
    max_open: usize,
    tenants: Arc<Mutex<HashMap<String, CachedTenant>>>,
}

impl TenantPool {
    pub fn from_env() -> Self {
        let base_dir = std::env::var("OHIYO_TENANT_DATA_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("ohiyo-tenants"));
        let max_open = std::env::var("OHIYO_TENANT_POOL_MAX")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_POOL_MAX);
        Self::with_dir_and_cap(base_dir, max_open)
    }

    pub fn with_dir_and_cap(base_dir: impl Into<PathBuf>, max_open: usize) -> Self {
        Self {
            base_dir: base_dir.into(),
            max_open: max_open.max(1),
            tenants: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn valid_instance_id(id: &str) -> bool {
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    }

    async fn get_or_open(&self, instance_id: &str) -> Result<Router, (StatusCode, String)> {
        if !Self::valid_instance_id(instance_id) {
            return Err((StatusCode::BAD_REQUEST, "invalid instance id".into()));
        }
        {
            let mut map = self.tenants.lock().await;
            if let Some(entry) = map.get_mut(instance_id) {
                entry.last_used = Instant::now();
                return Ok(entry.router.clone());
            }
        }

        let tenant_dir = self.base_dir.join(instance_id);
        let uploads_dir = tenant_dir.join("uploads");
        tokio::fs::create_dir_all(&uploads_dir)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

        let db_path = tenant_dir.join("ohiyo.db");
        let db_url = format!("sqlite:{}", db_path.display());
        let opts = SqliteConnectOptions::from_str(&db_url)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
            .busy_timeout(std::time::Duration::from_secs(10));

        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(opts)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

        let mut state = crate::build_state(pool);
        state.upload_dir = Some(uploads_dir);
        let router = crate::build_tenant_router(state);

        let mut map = self.tenants.lock().await;
        if let Some(existing) = map.get_mut(instance_id) {
            existing.last_used = Instant::now();
            return Ok(existing.router.clone());
        }
        if map.len() >= self.max_open {
            if let Some(lru_key) = map
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
            {
                map.remove(&lru_key);
            }
        }
        map.insert(
            instance_id.to_owned(),
            CachedTenant {
                router: router.clone(),
                last_used: Instant::now(),
            },
        );
        Ok(router)
    }

    pub async fn dispatch(&self, instance_id: &str, req: Request) -> Response {
        let mut router = match self.get_or_open(instance_id).await {
            Ok(r) => r,
            Err(err) => return err.into_response(),
        };
        if let Err(err) = poll_fn(|cx| Service::<Request>::poll_ready(&mut router, cx)).await {
            match err {}
        }
        match Service::<Request>::call(&mut router, req).await {
            Ok(resp) => resp,
            Err(err) => match err {},
        }
    }

    pub async fn evict(&self, instance_id: &str) {
        self.tenants.lock().await.remove(instance_id);
    }

    pub async fn evict_and_delete(&self, instance_id: &str) {
        self.evict(instance_id).await;
        if Self::valid_instance_id(instance_id) {
            let tenant_dir = self.base_dir.join(instance_id);
            if let Err(e) = tokio::fs::remove_dir_all(&tenant_dir).await {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(
                        "failed to remove pooled tenant directory {}: {e}",
                        tenant_dir.display()
                    );
                }
            }
        }
    }

    pub async fn len(&self) -> usize {
        self.tenants.lock().await.len()
    }

    pub async fn is_empty(&self) -> bool {
        self.tenants.lock().await.is_empty()
    }
}
