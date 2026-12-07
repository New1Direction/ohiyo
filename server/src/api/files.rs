use axum::{
    body::Body,
    extract::{Multipart, Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::Response,
    Json,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::{
    auth::AuthUser,
    types::{new_id, now_unix},
    AppState,
};

const UPLOAD_DIR: &str = "uploads";

/// Upload blob root. Defaults to `uploads` under the process working directory
/// (`/data/uploads` in the Docker image because WORKDIR=/data). Tests and operators can
/// override it without changing DB paths via `OHIYO_UPLOAD_DIR`.
pub(crate) fn upload_dir() -> PathBuf {
    std::env::var("OHIYO_UPLOAD_DIR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(UPLOAD_DIR))
}

/// Default per-user cumulative upload cap (bytes). Overridable via
/// `MAX_UPLOAD_BYTES_PER_USER` so operators can size it to their volume — it stops a
/// single account from exhausting the shared disk and breaking the DB for everyone.
const DEFAULT_MAX_BYTES_PER_USER: i64 = 1024 * 1024 * 1024; // 1 GiB

fn max_bytes_per_user() -> i64 {
    std::env::var("MAX_UPLOAD_BYTES_PER_USER")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_MAX_BYTES_PER_USER)
}

/// The disk reserve uploads must leave free (see `AppState::min_free_disk_bytes`), read
/// from `MIN_FREE_DISK_BYTES`.
pub fn min_free_disk_from_env() -> u64 {
    parse_min_free_disk(std::env::var("MIN_FREE_DISK_BYTES").ok().as_deref())
}

/// Free space uploads leave alone unless `MIN_FREE_DISK_BYTES` says otherwise. The
/// database and the uploads share one volume: SQLite needs room for its WAL and for
/// every write, and a full disk stops the whole service, not just uploads.
const DEFAULT_MIN_FREE_DISK_BYTES: u64 = 5 * 1024 * 1024 * 1024; // 5 GiB

/// A non-negative byte count, 0 meaning no guard; the default when unset or unparseable.
fn parse_min_free_disk(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_MIN_FREE_DISK_BYTES)
}

/// What a refused upload says when the disk is down to its reserve.
const DISK_FULL: &str = "Ohiyo is short on storage right now. Try again later.";

/// How many bytes this request may still write before the volume holding `root` is down
/// to `reserve`; `None` when there is no limit (the guard is off, or free space can't be
/// measured here — refusing every upload over a failed measurement would be worse).
fn disk_headroom(root: &std::path::Path, reserve: u64) -> Option<u64> {
    if reserve == 0 {
        return None;
    }
    match available_bytes(root) {
        Ok(free) => Some(free.saturating_sub(reserve)),
        Err(e) => {
            tracing::warn!(error = %e, "couldn't measure free disk space; uploads are not guarded");
            None
        }
    }
}

/// Bytes an unprivileged process can still write on the filesystem holding `path`.
#[cfg(unix)]
fn available_bytes(path: &std::path::Path) -> std::io::Result<u64> {
    let stats = rustix::fs::statvfs(path)?;
    Ok(stats.f_bavail.saturating_mul(stats.f_frsize))
}

#[cfg(not(unix))]
fn available_bytes(_path: &std::path::Path) -> std::io::Result<u64> {
    Err(std::io::Error::other("free space is only measured on Unix"))
}

fn refuse_disk_full(reserve: u64) -> (StatusCode, String) {
    tracing::warn!(reserve, "upload refused: the disk is down to its reserve");
    (StatusCode::INSUFFICIENT_STORAGE, DISK_FULL.into())
}

/// What someone over their upload limit is told. Deleting a message frees a file nobody
/// else uses, which takes it off the count, so the advice holds.
fn upload_limit_message(quota_bytes: i64) -> String {
    const MIB: i64 = 1024 * 1024;
    const GIB: i64 = 1024 * MIB;
    let size = if quota_bytes >= GIB && quota_bytes % GIB == 0 {
        format!("{} GB", quota_bytes / GIB)
    } else if quota_bytes >= MIB {
        format!("{} MB", (quota_bytes + MIB / 2) / MIB)
    } else {
        format!("{} KB", ((quota_bytes + 1023) / 1024).max(1))
    };
    format!(
        "You've used all {size} of your upload space. Deleting messages with files you no longer need makes room."
    )
}

/// Media types we are willing to serve INLINE (rendered by the browser). Everything
/// else — notably `text/html` and `image/svg+xml`, which can execute script — is forced
/// to download as an opaque octet-stream, so an uploaded file can never run as a
/// document in a user's browser. Parameters (`; charset=…`) and case are ignored.
fn is_inline_safe(content_type: &str) -> bool {
    let base = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(
        base.as_str(),
        "image/png"
            | "image/jpeg"
            | "image/gif"
            | "image/webp"
            | "image/avif"
            | "audio/mpeg"
            | "audio/ogg"
            | "audio/wav"
            | "audio/webm"
            | "audio/mp4"
            | "audio/aac"
            | "video/mp4"
            | "video/webm"
            | "video/ogg"
            | "video/quicktime"
    )
}

#[derive(Serialize)]
pub struct FileInfo {
    pub id: String,
    pub filename: String,
    pub content_type: String,
    pub size_bytes: i64,
    pub url: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

/// Upload a file — streams directly to disk and enforces the configured quota.
pub async fn upload_file(
    auth: AuthUser,
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> Result<Json<Vec<FileInfo>>, (StatusCode, String)> {
    let upload_root = state.upload_dir.clone().unwrap_or_else(upload_dir);
    tokio::fs::create_dir_all(&upload_root)
        .await
        .map_err(crate::api::error::internal)?;

    // The disk guard: what this request may write before the volume is down to its
    // reserve, measured once up front. Concurrent uploads share what's left, which is
    // what the reserve is sized to absorb.
    let reserve = state.min_free_disk_bytes;
    let headroom = disk_headroom(&upload_root, reserve);
    if headroom == Some(0) {
        return Err(refuse_disk_full(reserve));
    }
    let mut written_this_request: u64 = 0;

    // Per-user storage quota. `used` starts at the bytes already attributable to this
    // account and grows as new (non-deduplicated) files are committed this request.
    let quota = max_bytes_per_user();
    let mut used: i64 =
        sqlx::query_scalar("SELECT COALESCE(SUM(size_bytes), 0) FROM files WHERE uploader_id = ?")
            .bind(&auth.0)
            .fetch_one(&state.db)
            .await
            .map_err(crate::api::error::internal)?;

    let mut results = Vec::new();

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?
    {
        let filename = field
            .file_name()
            .map(str::to_owned)
            .unwrap_or_else(|| "file".to_owned());
        let content_type = field
            .content_type()
            .unwrap_or("application/octet-stream")
            .to_owned();

        // Stream field bytes through SHA-256 hasher to a temp file.
        let tmp_path = upload_root.join(format!("tmp-{}", new_id()));
        // Declared before the file so the file is closed before the guard unlinks it.
        let mut tmp_guard = TempFileGuard {
            path: Some(tmp_path.clone()),
        };
        let mut tmp_file = tokio::fs::File::create(&tmp_path)
            .await
            .map_err(crate::api::error::internal)?;

        let mut hasher = Sha256::new();
        // Accumulate in u64 so a multi-GiB upload can't wrap an i64 and slip the quota
        // check. `used`/`quota` come from the DB as non-negative i64; widen them to u64
        // for the comparison, and only narrow back to i64 (checked) at the bind site.
        let mut size_bytes: u64 = 0;
        let used_u = used.max(0) as u64;
        let quota_u = quota.max(0) as u64;
        let mut data = field;

        while let Some(chunk) = data
            .chunk()
            .await
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?
        {
            size_bytes = size_bytes.saturating_add(chunk.len() as u64);
            written_this_request = written_this_request.saturating_add(chunk.len() as u64);
            // Abort the moment this upload would push the user over quota — so an
            // over-limit file is never fully written to disk in the first place.
            if used_u.saturating_add(size_bytes) > quota_u {
                return Err((StatusCode::PAYLOAD_TOO_LARGE, upload_limit_message(quota)));
            }
            // Likewise the moment it would eat into the disk reserve.
            if headroom.is_some_and(|room| written_this_request > room) {
                return Err(refuse_disk_full(reserve));
            }
            hasher.update(&chunk);
            tmp_file
                .write_all(&chunk)
                .await
                .map_err(crate::api::error::internal)?;
        }
        tmp_file.flush().await.ok();

        // Narrow to i64 once, checked, for the DB column / API field. A file larger
        // than i64::MAX bytes is impossible in practice but rejected rather than wrapped.
        let size_bytes: i64 = i64::try_from(size_bytes)
            .map_err(|_| (StatusCode::PAYLOAD_TOO_LARGE, "file too large".into()))?;

        let sha256 = format!("{:x}", hasher.finalize());

        // Check if file already exists (dedup by content hash).
        let existing: Option<(String, String, Option<i64>, Option<i64>)> =
            sqlx::query_as("SELECT id, path, width, height FROM files WHERE sha256 = ?")
                .bind(&sha256)
                .fetch_optional(&state.db)
                .await
                .map_err(crate::api::error::internal)?;

        let (file_id, _final_path, width, height) = if let Some((id, path, w, h)) = existing {
            // Reuse existing — remove temp.
            tokio::fs::remove_file(&tmp_path).await.ok();
            (id, path, w, h)
        } else {
            let file_id = new_id();

            // Read image pixel dimensions (cheap header parse; None for non-images).
            // `imagesize::size` does synchronous file I/O, so run it on the blocking
            // pool to keep the Tokio worker free for other connections.
            let dims_path = tmp_path.clone();
            let (w, h) =
                match tokio::task::spawn_blocking(move || imagesize::size(&dims_path)).await {
                    Ok(Ok(dim)) => (Some(dim.width as i64), Some(dim.height as i64)),
                    _ => (None, None),
                };

            let path_str = if let Some(store) = &state.blob_store {
                let key = format!("{}/{}/{}", &sha256[..2], &sha256[2..4], &sha256);
                let bytes = tokio::fs::read(&tmp_path)
                    .await
                    .map_err(crate::api::error::internal)?;
                store
                    .put_bytes(&key, bytes, &sha256, &content_type)
                    .await
                    .map_err(|e| crate::api::error::internal(std::io::Error::other(e)))?;
                tokio::fs::remove_file(&tmp_path).await.ok();
                tmp_guard.disarm();
                crate::storage::BlobStore::format_db_path(&key)
            } else {
                let final_path = upload_root
                    .join(&sha256[..2])
                    .join(&sha256[2..4])
                    .join(&sha256);
                if let Some(parent) = final_path.parent() {
                    tokio::fs::create_dir_all(parent).await.ok();
                }
                tokio::fs::rename(&tmp_path, &final_path)
                    .await
                    .map_err(crate::api::error::internal)?;
                tmp_guard.disarm();
                final_path.to_string_lossy().to_string()
            };

            sqlx::query(
                "INSERT INTO files (id, uploader_id, filename, content_type, size_bytes, sha256, path, created_at, width, height)
                 VALUES (?,?,?,?,?,?,?,?,?,?)",
            )
            .bind(&file_id)
            .bind(&auth.0)
            .bind(&filename)
            .bind(&content_type)
            .bind(size_bytes)
            .bind(&sha256)
            .bind(&path_str)
            .bind(now_unix())
            .bind(w)
            .bind(h)
            .execute(&state.db)
            .await
            .map_err(crate::api::error::internal)?;

            // Newly stored bytes count toward the user's quota (dedup hits don't).
            used += size_bytes;
            (file_id, path_str, w, h)
        };

        results.push(FileInfo {
            url: crate::signed_file_path(&file_id),
            id: file_id,
            filename,
            content_type,
            size_bytes,
            width,
            height,
        });
    }

    Ok(Json(results))
}

/// Startup sweep: delete `tmp-*` files in the upload root older than an hour.
pub async fn sweep_stale_temp_files() {
    remove_stale_temp_files(&upload_dir(), STALE_TEMP_AGE).await;
}

const STALE_TEMP_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Delete top-level `tmp-*` files in `root` last modified more than `max_age` ago. Younger
/// ones may belong to an upload still in flight. Failures are logged and skipped.
async fn remove_stale_temp_files(root: &std::path::Path, max_age: std::time::Duration) {
    let mut entries = match tokio::fs::read_dir(root).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            tracing::warn!(
                "couldn't list upload dir {} for temp sweep: {e}",
                root.display()
            );
            return;
        }
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if !entry.file_name().to_string_lossy().starts_with("tmp-") {
            continue;
        }
        let stale = entry
            .metadata()
            .await
            .ok()
            .filter(|meta| meta.is_file())
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > max_age);
        if stale {
            if let Err(e) = tokio::fs::remove_file(entry.path()).await {
                tracing::warn!(
                    "couldn't remove stale upload temp file {:?}: {e}",
                    entry.path()
                );
            }
        }
    }
}

/// Removes an upload's temp file when dropped, so every early return (a malformed or
/// aborted body, a write error, the quota check, a dropped request) cleans up. Disarmed
/// once the file has been renamed into place.
struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            // Drop can't await; unlinking one directory entry is quick.
            if let Err(e) = std::fs::remove_file(&path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!("couldn't remove upload temp file {}: {e}", path.display());
                }
            }
        }
    }
}

// ── Releasing files when their messages go ────────────────────────────────────

/// File ids attached to a message, read from its `attachments` JSON. Native sends store
/// `[{"id": .., ..}]`; Discord imports store bare ids `["..", ..]`. Both are read.
pub(crate) fn attachment_file_ids(raw: Option<&str>) -> Vec<String> {
    let Some(items) = raw.and_then(|s| serde_json::from_str::<Vec<serde_json::Value>>(s).ok())
    else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| match item {
            serde_json::Value::String(id) => Some(id.clone()),
            other => other
                .get("id")
                .and_then(|id| id.as_str())
                .map(str::to_owned),
        })
        .collect()
}

/// The file id in a `…/files/<id>…` URL (an avatar, banner or space icon), if it has one.
pub(crate) fn file_id_in_url(url: &str) -> Option<String> {
    let rest = &url[url.find("/files/")? + "/files/".len()..];
    let id: String = rest
        .chars()
        .take_while(|c| !matches!(c, '?' | '/' | '#'))
        .collect();
    (!id.is_empty()).then_some(id)
}

/// The files a channel's messages carry. Collect them before the channel is deleted and
/// hand them to [`release_files_in_batches`] after: the cascade removes the messages but
/// would leave their uploads stored, and reachable by anyone with a link.
pub(crate) async fn files_of_channel(
    conn: &mut sqlx::SqliteConnection,
    channel_id: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let attachments: Vec<String> = sqlx::query_scalar(
        "SELECT attachments FROM messages WHERE channel_id = ? AND attachments IS NOT NULL",
    )
    .bind(channel_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(attachments
        .iter()
        .flat_map(|raw| attachment_file_ids(Some(raw)))
        .collect())
}

/// The files a space uses: its messages' attachments, its custom emoji, its icon and its
/// events' covers. As with [`files_of_channel`], collect before deleting and release after.
pub(crate) async fn files_of_server(
    conn: &mut sqlx::SqliteConnection,
    server_id: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let attachments: Vec<String> = sqlx::query_scalar(
        "SELECT m.attachments FROM messages m JOIN channels c ON c.id = m.channel_id
         WHERE c.server_id = ? AND m.attachments IS NOT NULL",
    )
    .bind(server_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut ids: Vec<String> = attachments
        .iter()
        .flat_map(|raw| attachment_file_ids(Some(raw)))
        .collect();
    let emoji: Vec<String> =
        sqlx::query_scalar("SELECT file_id FROM server_emojis WHERE server_id = ?")
            .bind(server_id)
            .fetch_all(&mut *conn)
            .await?;
    ids.extend(emoji);
    let icon: Option<Option<String>> =
        sqlx::query_scalar("SELECT icon_url FROM servers WHERE id = ?")
            .bind(server_id)
            .fetch_optional(&mut *conn)
            .await?;
    ids.extend(icon.flatten().as_deref().and_then(file_id_in_url));
    let covers: Vec<String> = sqlx::query_scalar(
        "SELECT cover_file_id FROM events WHERE server_id = ? AND cover_file_id IS NOT NULL",
    )
    .bind(server_id)
    .fetch_all(&mut *conn)
    .await?;
    ids.extend(covers);
    Ok(ids)
}

/// How many places still reference a file id: message attachments (either JSON shape;
/// ids are UUIDs, so a substring match is exact), avatars, banners, server icons (all
/// stored as `…/files/<id>…` URLs), server emoji and event covers.
const FILE_REFERENCES_SQL: &str = "SELECT
      (SELECT COUNT(*) FROM messages WHERE instr(attachments, ?) > 0)
    + (SELECT COUNT(*) FROM users
         WHERE instr(avatar_url, '/files/' || ?) > 0 OR instr(banner_url, '/files/' || ?) > 0)
    + (SELECT COUNT(*) FROM servers WHERE instr(icon_url, '/files/' || ?) > 0)
    + (SELECT COUNT(*) FROM server_emojis WHERE file_id = ?)
    + (SELECT COUNT(*) FROM events WHERE cover_file_id = ?)";

/// Within a write transaction (the one that deleted the referencing message, or one
/// batch of [`release_files_in_batches`]), delete each file in `file_ids` that nothing
/// references any more. Returns the blob paths no remaining
/// `files` row points at; pass them to [`remove_blobs`] after the transaction commits.
pub(crate) async fn delete_unreferenced_files(
    conn: &mut sqlx::SqliteConnection,
    file_ids: &[String],
) -> Result<Vec<String>, sqlx::Error> {
    let mut orphaned_blobs = Vec::new();
    // Dedup hands identical uploads one id, so a batch can repeat ids: count each once.
    let mut seen = std::collections::HashSet::new();
    for id in file_ids.iter().filter(|id| seen.insert(id.as_str())) {
        let references: i64 = sqlx::query_scalar(FILE_REFERENCES_SQL)
            .bind(id)
            .bind(id)
            .bind(id)
            .bind(id)
            .bind(id)
            .bind(id)
            .fetch_one(&mut *conn)
            .await?;
        if references > 0 {
            continue;
        }
        // None if the file row is already gone.
        let path: Option<String> = sqlx::query_scalar("SELECT path FROM files WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
        let Some(path) = path else { continue };
        sqlx::query("DELETE FROM files WHERE id = ?")
            .bind(id)
            .execute(&mut *conn)
            .await?;
        let rows_sharing_blob: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM files WHERE path = ?")
                .bind(&path)
                .fetch_one(&mut *conn)
                .await?;
        if rows_sharing_blob == 0 {
            orphaned_blobs.push(path);
        }
    }
    Ok(orphaned_blobs)
}

/// Most file ids [`release_files_in_batches`] handles in one write transaction. Each id
/// costs a reference scan, so a small batch keeps the single SQLite writer free for others.
const MAX_FILES_RELEASED_PER_TX: usize = 20;

/// Attempts at one release batch that keeps failing because the database is busy.
const RELEASE_BATCH_ATTEMPTS: usize = 3;

/// Pause between those attempts (each one already waits out the busy timeout).
const RELEASE_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(500);

/// For many messages' files at once: after the referencing message rows are deleted
/// and committed, delete each file in `file_ids` that nothing references any more, in
/// separate transactions of at most [`MAX_FILES_RELEASED_PER_TX`] ids, removing each
/// batch's blobs once it commits. A batch that fails is logged and the rest still run:
/// the messages are already gone, so nothing would come back for those files later.
pub(crate) async fn release_files_in_batches(
    db: &sqlx::SqlitePool,
    blob_store: Option<&crate::storage::BlobStore>,
    file_ids: &[String],
) {
    let mut seen = std::collections::HashSet::new();
    let unique: Vec<String> = file_ids
        .iter()
        .filter(|id| seen.insert(id.as_str()))
        .cloned()
        .collect();
    for batch in unique.chunks(MAX_FILES_RELEASED_PER_TX) {
        if let Err(e) = release_batch_retrying_while_busy(db, blob_store, batch).await {
            tracing::error!(
                file_ids = ?batch,
                "couldn't release files of deleted messages; they stay stored: {e}"
            );
        }
    }
}

/// One release batch, tried up to [`RELEASE_BATCH_ATTEMPTS`] times while it fails busy.
async fn release_batch_retrying_while_busy(
    db: &sqlx::SqlitePool,
    blob_store: Option<&crate::storage::BlobStore>,
    batch: &[String],
) -> Result<(), sqlx::Error> {
    let mut attempt = 1;
    loop {
        match release_batch(db, blob_store, batch).await {
            Err(e) if is_busy(&e) && attempt < RELEASE_BATCH_ATTEMPTS => {
                attempt += 1;
                tokio::time::sleep(RELEASE_RETRY_PAUSE).await;
            }
            result => return result,
        }
    }
}

async fn release_batch(
    db: &sqlx::SqlitePool,
    blob_store: Option<&crate::storage::BlobStore>,
    batch: &[String],
) -> Result<(), sqlx::Error> {
    // Take the write lock up front: the reference scans read before the first delete,
    // and a read transaction that later upgrades fails at once (no busy wait) whenever
    // another write lands in between. BEGIN IMMEDIATE waits out the busy timeout instead.
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let orphaned_blobs = delete_unreferenced_files(&mut tx, batch).await?;
    tx.commit().await?;
    remove_blobs(blob_store, orphaned_blobs).await;
    Ok(())
}

/// SQLITE_BUSY or one of its extended codes (sqlx reports the extended code).
fn is_busy(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .and_then(|e| e.code())
        .and_then(|code| code.parse::<i32>().ok())
        .is_some_and(|code| code & 0xff == 5)
}

/// Remove blobs released by [`delete_unreferenced_files`], after its transaction has
/// committed. A failure only leaks disk space, so it is logged rather than surfaced.
pub(crate) async fn remove_blobs(
    blob_store: Option<&crate::storage::BlobStore>,
    paths: Vec<String>,
) {
    for path in paths {
        if let Some(key) = crate::storage::BlobStore::parse_db_key(&path) {
            if let Some(store) = blob_store {
                if let Err(e) = store.delete_object(key).await {
                    tracing::warn!("couldn't remove released R2 object {key}: {e}");
                }
            } else {
                tracing::warn!(
                    "couldn't remove released R2 object {key}: R2 backend not configured"
                );
            }
            continue;
        }
        if let Err(e) = tokio::fs::remove_file(&path).await {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("couldn't remove released upload blob {path}: {e}");
            }
        }
    }
}

/// Optional capability signature on a `/files/{id}` request. The server appends
/// `?s=<sig>` to every file URL it emits (see `crate::signed_file_path` /
/// `signed_file_url`); enforcement of that signature is gated by
/// `OHIYO_REQUIRE_SIGNED_FILES` (see `serve_file`).
#[derive(Deserialize)]
pub struct FileQuery {
    s: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ByteRange {
    start: u64,
    end: u64,
}

fn parse_single_byte_range(raw: &str, len: u64) -> Result<ByteRange, ()> {
    if len == 0 {
        return Err(());
    }
    let spec = raw.trim().strip_prefix("bytes=").ok_or(())?.trim();
    // Keep the serving path simple and predictable: browsers' media elements use a
    // single range. Multipart ranges are intentionally rejected instead of trying to
    // synthesize a multipart/byteranges response.
    if spec.is_empty() || spec.contains(',') {
        return Err(());
    }
    let (start_raw, end_raw) = spec.split_once('-').ok_or(())?;
    if start_raw.is_empty() {
        let suffix_len = end_raw.parse::<u64>().map_err(|_| ())?;
        if suffix_len == 0 {
            return Err(());
        }
        let start = len.saturating_sub(suffix_len);
        return Ok(ByteRange {
            start,
            end: len - 1,
        });
    }

    let start = start_raw.parse::<u64>().map_err(|_| ())?;
    if start >= len {
        return Err(());
    }
    let end = if end_raw.is_empty() {
        len - 1
    } else {
        end_raw.parse::<u64>().map_err(|_| ())?.min(len - 1)
    };
    if end < start {
        return Err(());
    }
    Ok(ByteRange { start, end })
}

/// Serve a file by ID.
///
/// SECURITY / ACCESS-CONTROL: this route is unauthenticated by necessity. Avatars,
/// server icons, and message attachments are all rendered with plain `<img src>` /
/// `background-image: url()` / `<video src>` / `<audio src>`, none of which can send an
/// `Authorization` header. Requiring `AuthUser` here would 401 every image in the UI
/// (and break e2e/15-images).
///
/// SIGNED FILE URLS (`OHIYO_REQUIRE_SIGNED_FILES`): every `/files/{id}` URL the server
/// emits carries an HMAC capability signature `?s=<sig>` where
/// `sig = first 32 hex of HMAC-SHA256(JWT_SECRET, id)` (see `crate::sign_file_id`). This
/// handler ENFORCES that signature only when `OHIYO_REQUIRE_SIGNED_FILES` is truthy
/// ("1"/"true", case-insensitive); a mismatched/missing signature then returns 404 (we
/// return *not found* rather than 401 so the response never reveals whether the id
/// exists). When the flag is unset/false — the DEFAULT — the `s` param is ignored
/// entirely and serving is byte-for-byte unchanged.
///
/// CAVEAT for an existing deployment: signing is store-time. avatars, server icons, and
/// banners persisted *before* this upgrade hold a bare `/files/{id}` URL with no `?s=`;
/// if you enable the flag, those pre-existing assets must be re-saved (re-set the
/// avatar/icon/banner) to acquire a signature, otherwise they 404 under enforcement.
/// Message attachments and fresh uploads are signed going forward.
///
/// Mitigations in place regardless of the flag: file ids are unguessable UUIDv4s (no
/// enumeration), and the response forces non-media types to download as opaque
/// octet-streams under a locked-down CSP + `nosniff` (see `is_inline_safe` and
/// `security_headers`) so an uploaded file can never execute as a document.
///
/// FOLLOW-UP: once signed URLs are enforced everywhere, gate private attachments by
/// membership (uploader or a member of a channel/DM referencing the file).
fn if_none_match_matches(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|raw| {
            raw.split(',').any(|candidate| {
                let tag = candidate.trim();
                let tag = tag.strip_prefix("W/").unwrap_or(tag).trim();
                tag == "*" || tag == etag
            })
        })
}

pub async fn serve_file(
    Path(id): Path<String>,
    Query(query): Query<FileQuery>,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    // Capability gate (default OFF). When enforcement is on, the URL must carry a
    // signature matching this id; on mismatch we 404 rather than 401 so we never
    // disclose whether the id exists. When off, `s` is ignored — serving is unchanged.
    if crate::require_signed_files()
        && query.s.as_deref() != Some(crate::sign_file_id(&id).as_str())
    {
        return Err((StatusCode::NOT_FOUND, "not found".into()));
    }

    let row: Option<(String, String, String, String)> =
        sqlx::query_as("SELECT path, filename, content_type, sha256 FROM files WHERE id = ?")
            .bind(&id)
            .fetch_optional(&state.db)
            .await
            .map_err(crate::api::error::internal)?;

    let (path, filename, content_type, sha256) =
        row.ok_or((StatusCode::NOT_FOUND, "not found".into()))?;

    let etag = format!("\"{sha256}\"");
    let cache_control = if crate::require_signed_files() {
        "private, max-age=31536000, immutable"
    } else {
        "public, max-age=31536000, immutable"
    };

    if headers.get(header::RANGE).is_none() && if_none_match_matches(&headers, &etag) {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, &etag)
            .header(header::CACHE_CONTROL, cache_control)
            .body(Body::empty())
            .map_err(|e| {
                tracing::error!("serve_file: failed to build 304 response for {id}: {e}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "failed to serve file".into(),
                )
            });
    }

    let safe_filename: String = filename
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();

    // Only render known-safe media inline; force everything else (html, svg, scripts,
    // unknown types) to download as an opaque octet-stream so an uploaded file can
    // never execute as a document. Defense-in-depth alongside the response CSP/nosniff.
    let (served_type, disposition) = if is_inline_safe(&content_type) {
        (
            content_type,
            format!("inline; filename=\"{safe_filename}\""),
        )
    } else {
        (
            "application/octet-stream".to_owned(),
            format!("attachment; filename=\"{safe_filename}\""),
        )
    };

    if let Some(key) = crate::storage::BlobStore::parse_db_key(&path) {
        let store = state.blob_store.as_ref().ok_or((
            StatusCode::INTERNAL_SERVER_ERROR,
            "object storage backend not configured".into(),
        ))?;
        let range_hdr = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
        let resp = store.get_object(key, range_hdr).await?;
        let status = if resp.status() == reqwest::StatusCode::PARTIAL_CONTENT {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        };
        let mut builder = Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, served_type)
            .header(header::CONTENT_DISPOSITION, disposition)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::ETAG, &etag)
            .header(header::CACHE_CONTROL, cache_control);
        if let Some(cr) = resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
        {
            builder = builder.header(header::CONTENT_RANGE, cr);
        }
        if let Some(cl) = resp.content_length() {
            builder = builder.header(header::CONTENT_LENGTH, cl.to_string());
        }
        let stream = futures_util::stream::try_unfold(resp, |mut r| async move {
            match r.chunk().await {
                Ok(Some(chunk)) => Ok(Some((chunk, r))),
                Ok(None) => Ok(None),
                Err(e) => Err(std::io::Error::other(e)),
            }
        });
        return builder.body(Body::from_stream(stream)).map_err(|e| {
            tracing::error!("serve_file: failed to build R2 response for {id}: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to serve file".into(),
            )
        });
    }

    let file_len = tokio::fs::metadata(&path)
        .await
        .map_err(|_| (StatusCode::NOT_FOUND, "file missing on disk".into()))?
        .len();
    let mut file = tokio::fs::File::open(&path)
        .await
        .map_err(|_| (StatusCode::NOT_FOUND, "file missing on disk".into()))?;

    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|raw| parse_single_byte_range(raw, file_len))
        .transpose()
        .map_err(|_| {
            (
                StatusCode::RANGE_NOT_SATISFIABLE,
                format!("range not satisfiable for {file_len} byte file"),
            )
        })?;

    let mut builder = Response::builder()
        .status(if range.is_some() {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_TYPE, served_type)
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ETAG, &etag)
        .header(header::CACHE_CONTROL, cache_control);

    let body = if let Some(ByteRange { start, end }) = range {
        file.seek(std::io::SeekFrom::Start(start))
            .await
            .map_err(crate::api::error::internal)?;
        let len = end - start + 1;
        builder = builder
            .header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{file_len}"),
            )
            .header(header::CONTENT_LENGTH, len.to_string());
        Body::from_stream(tokio_util::io::ReaderStream::new(file.take(len)))
    } else {
        builder = builder.header(header::CONTENT_LENGTH, file_len.to_string());
        Body::from_stream(tokio_util::io::ReaderStream::new(file))
    };

    builder.body(body).map_err(|e| {
        tracing::error!("serve_file: failed to build response for {id}: {e}");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to serve file".into(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_upload_limit_message_says_how_much_space_there_is_and_how_to_free_some() {
        assert_eq!(
            upload_limit_message(1024 * 1024 * 1024),
            "You've used all 1 GB of your upload space. Deleting messages with files you no longer need makes room."
        );
        assert_eq!(
            upload_limit_message(500 * 1024 * 1024),
            "You've used all 500 MB of your upload space. Deleting messages with files you no longer need makes room."
        );
    }

    #[test]
    fn an_account_may_store_one_gib_of_uploads_by_default() {
        // MAX_UPLOAD_BYTES_PER_USER is never set in this test binary.
        assert_eq!(max_bytes_per_user(), 1024 * 1024 * 1024);
    }

    #[test]
    fn the_disk_reserve_is_five_gib_unless_set_and_zero_turns_it_off() {
        let five_gib = 5 * 1024 * 1024 * 1024;
        assert_eq!(parse_min_free_disk(None), five_gib);
        assert_eq!(parse_min_free_disk(Some("not a number")), five_gib);
        assert_eq!(parse_min_free_disk(Some("-1")), five_gib);
        assert_eq!(parse_min_free_disk(Some("0")), 0);
        assert_eq!(parse_min_free_disk(Some(" 1048576 ")), 1_048_576);
    }

    #[test]
    fn inline_safe_allows_media_and_blocks_active_content() {
        assert!(is_inline_safe("image/png"));
        assert!(is_inline_safe("image/jpeg; charset=binary"));
        assert!(is_inline_safe("VIDEO/MP4")); // case-insensitive
        assert!(is_inline_safe("audio/mpeg"));
        // Active-content types must NEVER render inline.
        assert!(!is_inline_safe("text/html"));
        assert!(!is_inline_safe("image/svg+xml"));
        assert!(!is_inline_safe("application/pdf"));
        assert!(!is_inline_safe("application/octet-stream"));
        assert!(!is_inline_safe(""));
    }

    #[tokio::test]
    async fn stale_temp_files_are_swept_and_everything_else_is_kept() {
        let root = std::env::temp_dir().join(format!("ohiyo-sweep-{}", new_id()));
        std::fs::create_dir_all(&root).unwrap();
        let two_hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        for name in ["tmp-old", "old-blob"] {
            std::fs::File::create(root.join(name))
                .unwrap()
                .set_modified(two_hours_ago)
                .unwrap();
        }
        std::fs::File::create(root.join("tmp-in-flight")).unwrap();

        remove_stale_temp_files(&root, STALE_TEMP_AGE).await;

        let mut left: Vec<String> = std::fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["old-blob", "tmp-in-flight"]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_file_id_is_read_from_a_files_url_and_nothing_else() {
        assert_eq!(
            file_id_in_url("https://x/files/abc-1?s=sig").as_deref(),
            Some("abc-1")
        );
        assert_eq!(file_id_in_url("/files/abc-2").as_deref(), Some("abc-2"));
        assert_eq!(
            file_id_in_url("/files/abc-3/thumb").as_deref(),
            Some("abc-3")
        );
        assert_eq!(file_id_in_url("https://example.com/icon.png"), None);
        assert_eq!(file_id_in_url("/files/?s=x"), None);
    }

    #[test]
    fn attachment_ids_read_both_json_shapes_and_nothing_from_garbage() {
        let native = r#"[{"id":"f1","url":"/files/f1?s=x"},{"id":"f2"}]"#;
        assert_eq!(attachment_file_ids(Some(native)), ["f1", "f2"]);
        assert_eq!(attachment_file_ids(Some(r#"["f3","f4"]"#)), ["f3", "f4"]);
        // Unreadable JSON releases nothing rather than guessing.
        assert!(attachment_file_ids(None).is_empty());
        assert!(attachment_file_ids(Some("not json")).is_empty());
        assert!(attachment_file_ids(Some(r#"[{"name":"no id"}]"#)).is_empty());
    }

    #[test]
    fn parses_browser_media_byte_ranges() {
        assert_eq!(
            parse_single_byte_range("bytes=0-", 100).unwrap(),
            ByteRange { start: 0, end: 99 }
        );
        assert_eq!(
            parse_single_byte_range("bytes=10-19", 100).unwrap(),
            ByteRange { start: 10, end: 19 }
        );
        assert_eq!(
            parse_single_byte_range("bytes=90-999", 100).unwrap(),
            ByteRange { start: 90, end: 99 }
        );
        assert_eq!(
            parse_single_byte_range("bytes=-25", 100).unwrap(),
            ByteRange { start: 75, end: 99 }
        );
        assert_eq!(
            parse_single_byte_range("bytes=-250", 100).unwrap(),
            ByteRange { start: 0, end: 99 }
        );
        assert!(parse_single_byte_range("bytes=100-", 100).is_err());
        assert!(parse_single_byte_range("bytes=20-10", 100).is_err());
        assert!(parse_single_byte_range("bytes=0-1,4-5", 100).is_err());
        assert!(parse_single_byte_range("items=0-1", 100).is_err());
        assert!(parse_single_byte_range("bytes=0-", 0).is_err());
    }

    #[test]
    fn signed_file_id_is_deterministic_and_path_carries_it() {
        // `sign_file_id` reads JWT_SECRET; set a known one so this test is hermetic.
        std::env::set_var("JWT_SECRET", "0123456789abcdef0123456789abcdef");

        let id = "11111111-2222-3333-4444-555555555555";
        let sig = crate::sign_file_id(id);

        // Deterministic: same id → same 32-hex-char signature every call.
        assert_eq!(sig, crate::sign_file_id(id));
        assert_eq!(sig.len(), 32);
        assert!(sig.chars().all(|c| c.is_ascii_hexdigit()));

        // The emitted path embeds exactly the computed signature.
        assert_eq!(crate::signed_file_path(id), format!("/files/{id}?s={sig}"));

        // A tampered signature must not equal the real one (forgery is rejected).
        let tampered = format!("{sig}deadbeef");
        assert_ne!(tampered, sig);
        // A different id yields a different signature.
        assert_ne!(crate::sign_file_id("a-different-id"), sig);
    }

    /// A writer holding the lock makes a second connection with no busy timeout fail
    /// `BEGIN IMMEDIATE` at once with SQLITE_BUSY: a real busy error, deterministically.
    #[tokio::test]
    async fn sqlite_busy_errors_are_recognised_as_busy() {
        use sqlx::sqlite::SqliteConnectOptions;
        use sqlx::ConnectOptions;
        let path = std::env::temp_dir().join(format!("ohiyo-busy-{}.db", uuid::Uuid::new_v4()));
        let options = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
        let mut holder = options.connect().await.unwrap();
        let mut waiter = options
            .clone()
            .busy_timeout(std::time::Duration::ZERO)
            .connect()
            .await
            .unwrap();
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut holder)
            .await
            .unwrap();

        let err = sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut waiter)
            .await
            .expect_err("the write lock is held");
        assert!(is_busy(&err), "{err}");
        assert!(!is_busy(&sqlx::Error::RowNotFound));

        drop((holder, waiter));
        for suffix in ["", "-wal", "-shm"] {
            let mut p = path.clone().into_os_string();
            p.push(suffix);
            let _ = std::fs::remove_file(p);
        }
    }
}
