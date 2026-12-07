//! Ohiyo server library.
//!
//! The binary (`main.rs`) is a thin wrapper around this crate: it wires up logging,
//! the database, the background sweep loop, and the network listener. Everything that
//! defines *what the server is* — the module tree, the shared [`AppState`], the
//! security-headers middleware, and the assembled router — lives here so that
//! integration tests in `tests/` can boot the exact same application stack that ships
//! in production (rather than a hand-rolled approximation that could drift).

pub mod api;
pub mod auth;
pub mod billing;
pub mod db;
pub mod gateway;
pub mod import;
pub mod instance_router;
pub mod provision;
pub mod ratelimit;
pub mod search;
pub mod storage;
pub mod tenant_pool;
pub mod types;

use axum::{
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderValue, StatusCode},
    middleware::Next,
    response::Response,
    routing::get,
    Router,
};
use gateway::{PrivacyUsers, SessionMap, TypingCooldowns, VoiceRooms};
use rand::Rng;
use ratelimit::RateLimiter;
use sqlx::SqlitePool;
use tower_http::cors::{Any, CorsLayer};

// ── Shared application state ──────────────────────────────────────────────────

#[derive(Clone)]
pub struct AppState {
    pub db: SqlitePool,
    pub sessions: SessionMap,
    /// Live voice-channel presence: channel_id → (user_id → member).
    pub voice: VoiceRooms,
    /// Per-(user, channel) throttle timestamps for typing pings.
    pub typing_cooldowns: TypingCooldowns,
    /// Sliding-window limiter for auth (brute-force) and message (spam) endpoints.
    pub rate: RateLimiter,
    /// One-time gateway tickets — keeps the long-lived JWT out of the WebSocket URL.
    pub tickets: gateway::WsTickets,
    /// Live rich-presence: user_id → current activity (playing/watching/working).
    pub activities: gateway::Activities,
    /// Connected users currently idle (no input) → drives the idle presence dot.
    pub idle: gateway::IdleSet,
    /// Users in metadata Privacy Mode. While present, peer-visible presence/activity,
    /// typing indicators, and Seen receipts are suppressed for that user.
    pub privacy: PrivacyUsers,
    /// Live watch-party sessions: channel_id → synced video state.
    pub watch: gateway::WatchSessions,
    /// Cloud orchestrator for Instant Servers — fake in tests/dev, Fly Machines in prod.
    pub provisioner: std::sync::Arc<dyn provision::MachineProvisioner>,
    /// Paid Instant Servers (Stripe); `None` unless Stripe is configured at startup, and
    /// then nobody can buy the paid plan.
    pub billing: Option<billing::Billing>,
    /// Serialize control-plane mutations and billing reconciliation in this single
    /// SQLite control-plane process, including their external side effects.
    pub instance_lifecycle: std::sync::Arc<tokio::sync::Mutex<()>>,
    /// Unix timestamp when this process state was built; used for public status uptime.
    pub started_at: i64,
    /// How long a gateway socket may send nothing before it is closed as half-open.
    pub gateway_idle_timeout: std::time::Duration,
    /// Registrations allowed per hour per client address; 0 turns that limit off. Read
    /// once at startup from `OHIYO_REGISTER_LIMIT_PER_HOUR`.
    pub register_limit_per_hour: usize,
    /// Login attempts allowed per minute per username; 0 turns that limit off. Read once
    /// at startup from `OHIYO_LOGIN_LIMIT_PER_USERNAME_PER_MINUTE`.
    pub login_limit_per_username_per_minute: usize,
    /// Cloudflare's TURN relay for calls that can't connect directly; `None` unless both
    /// `CLOUDFLARE_TURN_KEY_ID` and `CLOUDFLARE_TURN_API_TOKEN` are set at startup.
    pub cloudflare_turn: Option<api::ice::CloudflareTurn>,
    /// KLIPY GIF search; `None` (and the app shows no GIFs tab) unless `KLIPY_API_KEY` is set
    /// at startup.
    pub klipy: Option<api::gifs::Klipy>,
    /// Free disk space (bytes) that uploads must leave untouched, so the database on the
    /// same volume always has room to write; 0 turns the guard off. Read once at startup
    /// from `MIN_FREE_DISK_BYTES`.
    pub min_free_disk_bytes: u64,
    /// Encrypts two-factor secrets; `None` when the server has no key to do it with, and
    /// then two-factor sign-in can't be turned on (auth::two_factor).
    pub two_factor: Option<auth::two_factor::SecretBox>,
    /// How long a DM call rings before it counts as missed. Tests shorten it.
    pub call_ring_secs: u64,
    /// Most people in one DM or group-chat call (the voice is peer-to-peer).
    pub dm_call_cap: usize,
    /// DM and group-chat calls in progress: channel_id → session (see api::calls).
    pub calls: api::calls::CallSessions,
    /// Optional, allowlisted Burrow writing pilot. Never used by Ohiyo chat.
    pub burrow: Option<api::burrow::Burrow>,
    /// Optional single-account local ImOrb bridge; separate from writing and chat.
    pub kikka: Option<api::burrow::agent::Kikka>,
    /// Explicit offline travel demo. Never enables a live booking transport.
    pub travel_fixtures: bool,
    pub travel_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
    /// Optional Cloudflare R2 / S3 blob storage backend; `None` stores blobs on local disk.
    pub blob_store: Option<storage::BlobStore>,
    /// Immediate wake signal for the push dispatcher when new deliveries are queued.
    pub push_notify: std::sync::Arc<tokio::sync::Notify>,
    /// Unix timestamp of the last persisted `server_heartbeat` write (throttles idle ticks).
    pub last_heartbeat_write: std::sync::Arc<std::sync::atomic::AtomicI64>,
    /// Per-tenant upload directory override (set for pooled communities; `None` reads `OHIYO_UPLOAD_DIR`).
    pub upload_dir: Option<std::path::PathBuf>,
    /// Lazy LRU SQLite-per-tenant router pool for pooled free-tier communities.
    pub tenant_pool: tenant_pool::TenantPool,
}

/// Build a fresh [`AppState`] around a database pool, initialising all the in-memory
/// live-presence maps. Shared by `main` and the integration-test harness so both
/// construct state identically.
pub fn build_state(db: SqlitePool) -> AppState {
    // Pick the provisioner: the real Fly Machines client when a token is present,
    // otherwise the in-memory fake (tests + local dev exercise the full flow with zero
    // infra, and never accidentally hit a cloud API).
    let provisioner: std::sync::Arc<dyn provision::MachineProvisioner> =
        if std::env::var("FLY_API_TOKEN").is_ok() {
            std::sync::Arc::new(provision::fly::FlyProvisioner::from_env())
        } else {
            std::sync::Arc::new(provision::fake::FakeProvisioner::default())
        };
    AppState {
        db,
        sessions: gateway::new_session_map(),
        voice: gateway::new_voice_rooms(),
        typing_cooldowns: gateway::new_typing_cooldowns(),
        rate: RateLimiter::new(),
        tickets: gateway::new_ws_tickets(),
        activities: gateway::new_activities(),
        idle: gateway::new_idle_set(),
        privacy: gateway::new_privacy_users(),
        watch: gateway::new_watch_sessions(),
        provisioner,
        billing: billing::Billing::from_env(),
        instance_lifecycle: Default::default(),
        started_at: types::now_unix(),
        gateway_idle_timeout: gateway::IDLE_TIMEOUT,
        register_limit_per_hour: api::auth::register_limit_from_env(),
        login_limit_per_username_per_minute: api::auth::login_limit_from_env(),
        cloudflare_turn: api::ice::CloudflareTurn::from_env(),
        klipy: api::gifs::Klipy::from_env(),
        min_free_disk_bytes: api::files::min_free_disk_from_env(),
        two_factor: auth::two_factor::SecretBox::from_env(),
        call_ring_secs: 40,
        dm_call_cap: 10,
        calls: api::calls::new_call_sessions(),
        burrow: api::burrow::Burrow::from_env(),
        kikka: api::burrow::agent::Kikka::from_env(),
        travel_fixtures: std::env::var("BURROW_TRAVEL_FIXTURES").as_deref() == Ok("1"),
        travel_lock: Default::default(),
        blob_store: storage::BlobStore::from_env(),
        push_notify: std::sync::Arc::new(tokio::sync::Notify::new()),
        last_heartbeat_write: std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0)),
        upload_dir: None,
        tenant_pool: tenant_pool::TenantPool::from_env(),
    }
}

// ── Background tasks ──────────────────────────────────────────────────────────

/// Recover missed billing events and stopped paid machines independently of message GC.
pub fn spawn_billing_reconciler(state: AppState) -> tokio::task::JoinHandle<()> {
    spawn_periodic(std::time::Duration::from_secs(300), move || {
        let state = state.clone();
        async move {
            if let Err((_, error)) = billing::reconcile(&state).await {
                tracing::error!(%error, "billing reconciliation failed");
            }
        }
    })
}

/// How often the background sweeps and the push dispatcher wake up.
pub const BACKGROUND_INTERVAL: std::time::Duration = std::time::Duration::from_secs(20);

/// Run `tick` every `period`, forever. Each tick is wrapped in catch_unwind so a panic
/// is logged and the loop survives to the next tick — a background task that silently
/// dies would let ciphertext, lapsed accounts, and stale codes accumulate forever.
fn spawn_periodic<F, Fut>(period: std::time::Duration, mut tick: F) -> tokio::task::JoinHandle<()>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    use futures_util::FutureExt;
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(period).await;
            if std::panic::AssertUnwindSafe(tick())
                .catch_unwind()
                .await
                .is_err()
            {
                tracing::error!("a background task panicked — continuing the loop");
            }
        }
    })
}

/// Disappearing messages, the dead-man's switch, and link-token GC, every `period`.
pub fn spawn_sweeper(state: AppState, period: std::time::Duration) -> tokio::task::JoinHandle<()> {
    spawn_periodic(period, move || {
        let state = state.clone();
        async move {
            api::messages::sweep_expired(&state).await;
            // Account-level dead-man's switch: wipe data for users gone too long.
            api::users::sweep_deadman(&state).await;
            // Drop expired device-link codes so the table can't grow unbounded.
            api::auth::sweep_link_tokens(&state).await;
            // Push delivery cleanup is safe even when provider dispatch is disabled.
            api::push::sweep_stale_push_rows(&state).await;
            // Webhook accounts left with no webhook and no messages.
            api::webhooks::sweep_orphan_accounts(&state).await;
            // Call logs left ringing or ongoing by a restart.
            api::calls::sweep_stale_logs(&state).await;
            // Event reminders: 15 minutes before and at the start.
            api::events::send_due_reminders(&state, types::now_unix()).await;
            // Prune Burrow rate-limit history older than 24 h.
            api::burrow::sweep_attempts(&state).await;
        }
    })
}

/// Content-free push delivery: wakes immediately when a push is enqueued or every `period`
/// for backoff retries, on its own task so a slow push provider delays only the next
/// dispatch and never the sweeps.
pub fn spawn_push_dispatcher(
    state: AppState,
    period: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    use futures_util::FutureExt;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = state.push_notify.notified() => {}
                _ = tokio::time::sleep(period) => {}
            }
            let tick_state = state.clone();
            let res = std::panic::AssertUnwindSafe(async move {
                if !api::push::dispatcher_should_run() {
                    return;
                }
                match api::push::dispatch_queued(&tick_state, 100).await {
                    Ok(result) if result.attempted > 0 => {
                        tracing::info!(?result, "content-free push dispatch batch complete");
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!("content-free push dispatch failed: {e}"),
                }
            })
            .catch_unwind()
            .await;
            if res.is_err() {
                tracing::error!("push dispatcher panicked — continuing the loop");
            }
        }
    })
}

/// Shortest acceptable production `JWT_SECRET`. Anything weaker is treated as
/// unset — a guessable signing key forges sessions.
const MIN_JWT_SECRET_LEN: usize = 32;

/// Validate runtime configuration before the server accepts any traffic.
///
/// In **release** builds this FAILS FAST on misconfiguration that would otherwise
/// cause a silently broken or insecure production boot — there is no safe default
/// for these. In **debug** builds it backfills convenient localhost defaults so
/// `cargo run` works with zero setup.
///
/// Guards:
/// - `JWT_SECRET` — an ephemeral fallback would log every user out on each restart;
///   a weak one is forgeable. Release requires a strong value.
/// - `PUBLIC_BASE_URL` — it prefixes avatar/banner URLs that are *persisted* to the
///   DB, so an unset value bakes unreachable `http://localhost` links in permanently.
pub fn validate_config() -> anyhow::Result<()> {
    let release = !cfg!(debug_assertions);
    let jwt = std::env::var("JWT_SECRET").ok();
    let base = std::env::var("PUBLIC_BASE_URL").ok();
    let plan = plan_config(jwt.as_deref(), base.as_deref(), release)?;

    if plan.backfill_jwt {
        let generated: String = rand::thread_rng()
            .sample_iter(&rand::distributions::Alphanumeric)
            .take(48)
            .map(char::from)
            .collect();
        std::env::set_var("JWT_SECRET", generated);
        // A key derived from this one would be gone after a restart (auth::two_factor).
        std::env::set_var(auth::two_factor::JWT_GENERATED_ENV, "1");
        tracing::warn!(
            "JWT_SECRET not set — generated an ephemeral dev secret. Set JWT_SECRET \
             for stable sessions across restarts."
        );
    }
    if plan.backfill_base {
        std::env::set_var("PUBLIC_BASE_URL", "http://localhost:3000");
        tracing::warn!("PUBLIC_BASE_URL not set — defaulting to http://localhost:3000 (dev only).");
    }

    // A non-empty CORS_ALLOWED_ORIGINS that parses to ZERO valid origins would
    // silently deny every cross-origin request (including the desktop client) with no
    // diagnostic. Catch that misconfiguration at boot instead of in the field.
    if let Ok(raw) = std::env::var("CORS_ALLOWED_ORIGINS") {
        if !raw.trim().is_empty() && parse_cors_origins(&raw).is_empty() {
            if release {
                anyhow::bail!(
                    "CORS_ALLOWED_ORIGINS is set but no valid origins parsed — fix or \
                     unset it (an empty allowlist blocks every cross-origin request)."
                );
            }
            tracing::warn!(
                "CORS_ALLOWED_ORIGINS set but no valid origins parsed — cross-origin requests will be blocked."
            );
        }
    }
    Ok(())
}

/// What `validate_config` should do for the observed environment. Whether each var
/// needs a dev backfill is decided here, separated from the env side-effects so the
/// security-critical fail-fast logic is unit-testable without mutating global state.
struct ConfigPlan {
    backfill_jwt: bool,
    backfill_base: bool,
}

/// Decide config actions from the observed `JWT_SECRET` / `PUBLIC_BASE_URL` and the
/// build profile. In `release`, anything unsafe is a hard error (no safe default);
/// otherwise the caller backfills a dev default.
fn plan_config(jwt: Option<&str>, base: Option<&str>, release: bool) -> anyhow::Result<ConfigPlan> {
    let jwt_ok = jwt
        .map(|s| s.trim().len() >= MIN_JWT_SECRET_LEN)
        .unwrap_or(false);
    let base_ok = base.map(|s| !s.trim().is_empty()).unwrap_or(false);

    if release {
        if !jwt_ok {
            anyhow::bail!(
                "JWT_SECRET is unset or too weak (need ≥ {MIN_JWT_SECRET_LEN} chars). \
                 Generate one — `openssl rand -base64 48` — and set it before launch. \
                 An ephemeral secret would log every user out on each restart."
            );
        }
        if !base_ok {
            anyhow::bail!(
                "PUBLIC_BASE_URL is required in production (e.g. https://your-app.fly.dev). \
                 It prefixes stored avatar/banner URLs — leaving it unset bakes \
                 unreachable http://localhost links into the database permanently."
            );
        }
    }

    Ok(ConfigPlan {
        backfill_jwt: !jwt_ok,
        backfill_base: !base_ok,
    })
}

/// The public base URL of this server, used to build absolute `/files/<id>` URLs that
/// are persisted to the DB. `main()` guarantees it via `validate_config` (release
/// fails without it, debug backfills a localhost default), so this does not panic in a
/// normally-started server — and there is deliberately NO silent localhost fallback
/// that could bake dead URLs into the database.
pub fn public_base_url() -> String {
    std::env::var("PUBLIC_BASE_URL")
        .expect("PUBLIC_BASE_URL must be set — start via main(), which guarantees it")
}

// ── Signed file URLs (capability gate) ───────────────────────────────────────
// A `/files/{id}` URL can optionally carry an HMAC capability signature so the
// serve route can refuse to hand out a file unless the URL was emitted by this
// server. The signature is store-time: every URL we persist/emit gets `?s=<sig>`
// appended, but enforcement only happens when `OHIYO_REQUIRE_SIGNED_FILES` is
// truthy. With the flag OFF the param is purely cosmetic and serving is unchanged
// (current behaviour, byte-for-byte). With it ON, only signed URLs validate — see
// the caveat in `serve_file` about avatars/icons stored before the upgrade.

/// Env var that gates signed-file enforcement on `serve_file`. Truthy ("1"/"true",
/// case-insensitive) turns enforcement on; anything else (incl. unset) leaves it off.
const REQUIRE_SIGNED_FILES_ENV: &str = "OHIYO_REQUIRE_SIGNED_FILES";

/// Number of leading hex chars of the HMAC tag used as the file signature. 32 hex
/// chars = 128 bits of the HMAC-SHA256 output — ample to make forgery infeasible
/// without bloating every emitted URL.
const FILE_SIG_HEX_LEN: usize = 32;

/// Deterministic capability signature for a file id: the first
/// [`FILE_SIG_HEX_LEN`] lowercase-hex chars of `HMAC-SHA256(JWT_SECRET, id)`.
/// Keyed by the JWT secret so it rotates with sessions and needs no extra config.
pub fn sign_file_id(id: &str) -> String {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    let secret = crate::auth::jwt_secret();
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
        .expect("HMAC accepts a key of any length");
    mac.update(id.as_bytes());
    let tag = mac.finalize().into_bytes();
    let mut hex = String::with_capacity(FILE_SIG_HEX_LEN);
    for byte in tag.iter().take(FILE_SIG_HEX_LEN / 2) {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// A relative, signed `/files/<id>?s=<sig>` path. Use where the emitted URL is
/// stored/served relative (message attachments, emoji).
pub fn signed_file_path(id: &str) -> String {
    format!("/files/{id}?s={}", sign_file_id(id))
}

/// An absolute, signed `<base>/files/<id>?s=<sig>` URL. Use where the emitted URL
/// is persisted with the public base prefix (avatars, banners, server icons).
pub fn signed_file_url(base: &str, id: &str) -> String {
    format!("{base}/files/{id}?s={}", sign_file_id(id))
}

/// Whether `serve_file` must validate the `?s=` capability signature.
/// True only for `OHIYO_REQUIRE_SIGNED_FILES` set to "1"/"true" (case-insensitive);
/// unset or any other value leaves serving unchanged (default OFF).
pub fn require_signed_files() -> bool {
    std::env::var(REQUIRE_SIGNED_FILES_ENV)
        .map(|v| {
            let v = v.trim().to_ascii_lowercase();
            v == "1" || v == "true"
        })
        .unwrap_or(false)
}

/// Parse a comma-separated `CORS_ALLOWED_ORIGINS` value into header values, dropping
/// blank or syntactically invalid tokens. Shared by `validate_config` (which rejects a
/// value that yields no origins) and `build_app` (which builds the allowlist).
fn parse_cors_origins(raw: &str) -> Vec<HeaderValue> {
    raw.split(',')
        .filter_map(|o| {
            let o = o.trim();
            if o.is_empty() {
                None
            } else {
                o.parse().ok()
            }
        })
        .collect()
}

// ── Security headers ──────────────────────────────────────────────────────────
// Applied to EVERY response (API + the /files upload-serving route). The locked-down
// CSP + nosniff are what matter most on /files: they stop an uploaded HTML/SVG from
// executing script when opened directly. Inline audio/video gets a media-specific CSP
// so direct-opened MP4/MOV/WebM files can use the browser's built-in player. HSTS only
// takes effect over HTTPS (ignored in local http dev). The app document's own
// CSP/permissions are set by whatever serves the SPA — this server is API-only.
async fn security_headers(req: Request, next: Next) -> Response {
    let is_file_route = req.uri().path().starts_with("/files/");
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        "referrer-policy",
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    let is_inline_media = is_file_route
        && h.get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(|ct| {
                let base = ct.split(';').next().unwrap_or("").trim();
                base.starts_with("video/") || base.starts_with("audio/")
            })
            .unwrap_or(false);
    h.insert(
        "content-security-policy",
        if is_inline_media {
            // Direct navigation to a video creates a tiny browser-generated document
            // whose <video src="same file"> is governed by this response CSP. The
            // fully locked-down default-src/sandbox policy blocks that self-load, so
            // allow only same-origin media for known-safe served media types. Active
            // content and unknown files are still served as attachment/octet-stream by
            // api::files and keep the sandboxed default below.
            HeaderValue::from_static(
                "default-src 'none'; media-src 'self'; frame-ancestors 'none'; base-uri 'none'",
            )
        } else {
            HeaderValue::from_static(
                "default-src 'none'; frame-ancestors 'none'; base-uri 'none'; sandbox",
            )
        },
    );
    h.insert(
        "strict-transport-security",
        HeaderValue::from_static("max-age=31536000; includeSubDomains"),
    );
    h.insert(
        "permissions-policy",
        HeaderValue::from_static("camera=(), microphone=(), geolocation=(), payment=()"),
    );
    res
}

/// Readiness probe — actually queries the database, so the platform health check fails
/// (diverting traffic / restarting the machine) when the DB is wedged, not merely when
/// the process is up.
async fn health(State(state): State<AppState>) -> Result<&'static str, StatusCode> {
    match sqlx::query("SELECT 1").execute(&state.db).await {
        Ok(_) => Ok("ok"),
        Err(e) => {
            tracing::error!(error = %e, "health check failed — database unreachable");
            Err(StatusCode::SERVICE_UNAVAILABLE)
        }
    }
}

/// Assemble the tenant-scoped API + gateway + file-serving router without the outermost
/// multi-tenant `instance_router` layer (used both for pooled tenants and inside `build_app`).
pub fn build_tenant_router(state: AppState) -> Router {
    let cors = match std::env::var("CORS_ALLOWED_ORIGINS") {
        Ok(raw) if !raw.trim().is_empty() => CorsLayer::new()
            .allow_origin(parse_cors_origins(&raw))
            .allow_methods(Any)
            .allow_headers(Any),
        _ => CorsLayer::new()
            .allow_origin(Any)
            .allow_methods(Any)
            .allow_headers(Any),
    };

    Router::new()
        .nest("/api/v1", api::router())
        .route("/gateway", get(gateway::ws_handler))
        .route("/files/{id}", get(api::files::serve_file))
        // Readiness probe for the platform load balancer — touches the DB (Fly check).
        .route("/healthz", get(health))
        .with_state(state)
        .layer(axum::middleware::from_fn(security_headers))
        .layer(cors)
        // 16 MiB default for JSON/avatar/emoji; the /upload route overrides to 2 GiB.
        .layer(DefaultBodyLimit::max(16 * 1024 * 1024))
}

/// Assemble the full application router with the production middleware stack
/// (security headers, permissive CORS, 16 MiB default body limit). The returned
/// `Router` still needs connect-info wired in by the caller via
/// `into_make_service_with_connect_info::<SocketAddr>()` so IP-based rate limiting
/// sees the real peer address.
pub fn build_app(state: AppState) -> Router {
    // The Instant-Servers edge router needs the DB + tenant pool; clone state before it's moved in.
    let router_state = state.clone();

    build_tenant_router(state)
        // Outermost: route `<sub>.ohiyo.gg` straight to its provisioned machine via
        // fly-replay or in-process pooled tenant DB, before normal handling.
        .layer(axum::middleware::from_fn_with_state(
            router_state,
            instance_router::instance_router,
        ))
}

#[cfg(test)]
mod config_tests {
    use super::*;

    const STRONG: &str = "0123456789abcdef0123456789abcdef"; // 32 chars
    const URL: &str = "https://example.com";

    #[tokio::test]
    async fn the_registration_limit_is_read_into_state_at_startup() {
        // The only test that touches this variable.
        std::env::set_var("OHIYO_REGISTER_LIMIT_PER_HOUR", "3");
        let pool = SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let state = build_state(pool);
        std::env::remove_var("OHIYO_REGISTER_LIMIT_PER_HOUR");
        assert_eq!(state.register_limit_per_hour, 3);
    }

    #[tokio::test]
    async fn the_login_limit_is_read_into_state_at_startup() {
        // The only test that touches this variable.
        std::env::set_var("OHIYO_LOGIN_LIMIT_PER_USERNAME_PER_MINUTE", "4");
        let pool = SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let state = build_state(pool);
        std::env::remove_var("OHIYO_LOGIN_LIMIT_PER_USERNAME_PER_MINUTE");
        assert_eq!(state.login_limit_per_username_per_minute, 4);
    }

    #[test]
    fn release_rejects_missing_or_weak_jwt_secret() {
        assert!(plan_config(None, Some(URL), true).is_err());
        assert!(plan_config(Some("short"), Some(URL), true).is_err());
        assert!(plan_config(Some("   "), Some(URL), true).is_err());
    }

    #[test]
    fn release_rejects_missing_public_base_url() {
        assert!(plan_config(Some(STRONG), None, true).is_err());
        assert!(plan_config(Some(STRONG), Some("  "), true).is_err());
    }

    #[test]
    fn release_accepts_strong_config_without_backfill() {
        let plan = plan_config(Some(STRONG), Some(URL), true).expect("valid prod config");
        assert!(!plan.backfill_jwt && !plan.backfill_base);
    }

    #[test]
    fn debug_backfills_instead_of_failing() {
        let plan = plan_config(None, None, false).expect("dev never fails");
        assert!(plan.backfill_jwt && plan.backfill_base);
    }

    #[test]
    fn jwt_secret_length_boundary_is_enforced() {
        let len31 = "0123456789abcdef0123456789abcde"; // 31 chars
        let len32 = "0123456789abcdef0123456789abcdef"; // 32 chars
        assert_eq!(len31.len(), 31);
        assert_eq!(len32.len(), 32);
        assert!(
            plan_config(Some(len31), Some(URL), true).is_err(),
            "31 chars is below the minimum and must be rejected"
        );
        assert!(
            plan_config(Some(len32), Some(URL), true).is_ok(),
            "exactly 32 chars must be accepted"
        );
    }

    #[test]
    fn cors_origins_parse_valid_and_drop_garbage() {
        assert!(parse_cors_origins("").is_empty());
        assert!(parse_cors_origins("  ,  ").is_empty());
        assert!(
            parse_cors_origins("\u{0}bad").is_empty(),
            "control characters are not valid header values"
        );
        let ok = parse_cors_origins("tauri://localhost, https://tauri.localhost");
        assert_eq!(ok.len(), 2);
    }
}
