//! Optional S3-compatible / Cloudflare R2 blob storage backend.
//!
//! Configured via environment variables:
//! - `OHIYO_STORAGE_BACKEND=r2` (or `s3`)
//! - `R2_ENDPOINT` (e.g. `https://<account>.r2.cloudflarestorage.com`)
//! - `R2_BUCKET`
//! - `R2_ACCESS_KEY_ID`
//! - `R2_SECRET_ACCESS_KEY`
//! - `R2_REGION` (optional, defaults to `auto`)
//!
//! When disabled or incomplete, uploads remain on local disk under `OHIYO_UPLOAD_DIR`.

use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

pub const R2_PATH_PREFIX: &str = "r2:";

#[derive(Clone)]
pub struct BlobStore {
    client: reqwest::Client,
    endpoint: String,
    bucket: String,
    access_key: String,
    secret_key: String,
    region: String,
}

impl std::fmt::Debug for BlobStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlobStore")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("access_key", &"<redacted>")
            .finish()
    }
}

impl BlobStore {
    pub fn from_env() -> Option<Self> {
        let backend = std::env::var("OHIYO_STORAGE_BACKEND").ok()?;
        let backend = backend.trim().to_ascii_lowercase();
        if backend != "r2" && backend != "s3" {
            return None;
        }
        let endpoint = env_non_empty("R2_ENDPOINT")?;
        let bucket = env_non_empty("R2_BUCKET")?;
        let access_key = env_non_empty("R2_ACCESS_KEY_ID")?;
        let secret_key = env_non_empty("R2_SECRET_ACCESS_KEY")?;
        let region = env_non_empty("R2_REGION").unwrap_or_else(|| "auto".to_owned());

        Some(Self {
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(60))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
            endpoint: endpoint.trim_end_matches('/').to_owned(),
            bucket,
            access_key,
            secret_key,
            region,
        })
    }

    pub fn format_db_path(key: &str) -> String {
        format!("{R2_PATH_PREFIX}{key}")
    }

    pub fn parse_db_key(path: &str) -> Option<&str> {
        path.strip_prefix(R2_PATH_PREFIX)
    }

    fn object_url(&self, key: &str) -> Result<(url::Url, String, String), String> {
        let base =
            url::Url::parse(&self.endpoint).map_err(|e| format!("invalid R2_ENDPOINT: {e}"))?;
        let host = match base.port() {
            Some(port) => format!(
                "{}:{port}",
                base.host_str().ok_or("R2_ENDPOINT missing host")?
            ),
            None => base
                .host_str()
                .ok_or("R2_ENDPOINT missing host")?
                .to_owned(),
        };
        let encoded_key: String = key
            .split('/')
            .map(|seg| urlencoding::encode(seg).into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let canonical_uri = format!(
            "{}/{}/{}",
            base.path().trim_end_matches('/'),
            urlencoding::encode(&self.bucket),
            encoded_key
        );
        let full = format!("{}://{}{}", base.scheme(), host, canonical_uri);
        let parsed = url::Url::parse(&full).map_err(|e| format!("invalid R2 URL: {e}"))?;
        Ok((parsed, host, canonical_uri))
    }

    pub async fn put_bytes(
        &self,
        key: &str,
        bytes: Vec<u8>,
        sha256_hex: &str,
        content_type: &str,
    ) -> Result<(), String> {
        let (url, host, canonical_uri) = self.object_url(key)?;
        let now = Utc::now();
        let headers = self.signed_headers(
            "PUT",
            &host,
            &canonical_uri,
            sha256_hex,
            &[("content-type", content_type)],
            now,
        );
        let mut req = self.client.put(url);
        for (k, v) in headers {
            req = req.header(k, v);
        }
        let resp = req
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(bytes)
            .send()
            .await
            .map_err(|e| format!("R2 PUT failed: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("R2 PUT {status}: {text}"));
        }
        Ok(())
    }

    pub async fn get_object(
        &self,
        key: &str,
        range: Option<&str>,
    ) -> Result<reqwest::Response, (StatusCode, String)> {
        let (url, host, canonical_uri) = self
            .object_url(key)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
        let now = Utc::now();
        let mut extra: Vec<(&str, &str)> = Vec::new();
        if let Some(r) = range {
            extra.push(("range", r));
        }
        let headers = self.signed_headers(
            "GET",
            &host,
            &canonical_uri,
            "UNSIGNED-PAYLOAD",
            &extra,
            now,
        );
        let mut req = self.client.get(url);
        for (k, v) in headers {
            req = req.header(k, v);
        }
        if let Some(r) = range {
            req = req.header(reqwest::header::RANGE, r);
        }
        let resp = req.send().await.map_err(|e| {
            tracing::warn!("R2 GET failed for {key}: {e}");
            (StatusCode::BAD_GATEWAY, "storage upstream failed".into())
        })?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err((
                StatusCode::NOT_FOUND,
                "file missing in object storage".into(),
            ));
        }
        if resp.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
            return Err((
                StatusCode::RANGE_NOT_SATISFIABLE,
                "range not satisfiable".into(),
            ));
        }
        if !resp.status().is_success() {
            let status = resp.status();
            tracing::warn!("R2 GET unexpected status {status} for {key}");
            return Err((StatusCode::BAD_GATEWAY, "storage upstream error".into()));
        }
        Ok(resp)
    }

    pub async fn delete_object(&self, key: &str) -> Result<(), String> {
        let (url, host, canonical_uri) = self.object_url(key)?;
        let now = Utc::now();
        let headers = self.signed_headers(
            "DELETE",
            &host,
            &canonical_uri,
            "UNSIGNED-PAYLOAD",
            &[],
            now,
        );
        let mut req = self.client.delete(url);
        for (k, v) in headers {
            req = req.header(k, v);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("R2 DELETE failed: {e}"))?;
        if !resp.status().is_success() && resp.status() != reqwest::StatusCode::NOT_FOUND {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("R2 DELETE {status}: {text}"));
        }
        Ok(())
    }

    fn signed_headers(
        &self,
        method: &str,
        host: &str,
        canonical_uri: &str,
        payload_hash: &str,
        extra_headers: &[(&str, &str)],
        now: DateTime<Utc>,
    ) -> Vec<(&'static str, String)> {
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date_stamp = now.format("%Y%m%d").to_string();

        let mut canonical_list: Vec<(String, String)> = vec![
            ("host".to_owned(), host.trim().to_owned()),
            ("x-amz-content-sha256".to_owned(), payload_hash.to_owned()),
            ("x-amz-date".to_owned(), amz_date.clone()),
        ];
        for (k, v) in extra_headers {
            canonical_list.push((k.to_ascii_lowercase(), v.trim().to_owned()));
        }
        canonical_list.sort_by(|a, b| a.0.cmp(&b.0));

        let canonical_headers: String = canonical_list
            .iter()
            .map(|(k, v)| format!("{k}:{v}\n"))
            .collect();
        let signed_headers: String = canonical_list
            .iter()
            .map(|(k, _)| k.as_str())
            .collect::<Vec<_>>()
            .join(";");

        let canonical_request = format!(
            "{method}\n{canonical_uri}\n\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
        );
        let scope = format!("{date_stamp}/{}/s3/aws4_request", self.region);
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
            hex_sha256(canonical_request.as_bytes())
        );

        let k_date = hmac_sha256(
            format!("AWS4{}", self.secret_key).as_bytes(),
            date_stamp.as_bytes(),
        );
        let k_region = hmac_sha256(&k_date, self.region.as_bytes());
        let k_service = hmac_sha256(&k_region, b"s3");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        let signature = to_hex(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            self.access_key
        );

        vec![
            ("x-amz-date", amz_date),
            ("x-amz-content-sha256", payload_hash.to_owned()),
            ("authorization", authorization),
        ]
    }
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC can take key of any size");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn hex_sha256(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    to_hex(&hasher.finalize())
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn parses_and_formats_r2_paths() {
        let p = BlobStore::format_db_path("ab/cd/abcdef");
        assert_eq!(p, "r2:ab/cd/abcdef");
        assert_eq!(BlobStore::parse_db_key(&p), Some("ab/cd/abcdef"));
        assert_eq!(BlobStore::parse_db_key("uploads/ab/cd/abcdef"), None);
    }

    #[test]
    fn sigv4_signature_is_deterministic() {
        let store = BlobStore {
            client: reqwest::Client::new(),
            endpoint: "https://example.r2.cloudflarestorage.com".into(),
            bucket: "ohiyo-blobs".into(),
            access_key: "AKIAEXAMPLE".into(),
            secret_key: "secretkeyexample".into(),
            region: "auto".into(),
        };
        let dt = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        let h1 = store.signed_headers(
            "PUT",
            "example.r2.cloudflarestorage.com",
            "/ohiyo-blobs/aa/bb/aabb",
            "UNSIGNED-PAYLOAD",
            &[("content-type", "image/png")],
            dt,
        );
        let h2 = store.signed_headers(
            "PUT",
            "example.r2.cloudflarestorage.com",
            "/ohiyo-blobs/aa/bb/aabb",
            "UNSIGNED-PAYLOAD",
            &[("content-type", "image/png")],
            dt,
        );
        assert_eq!(h1, h2);
        let auth = h1
            .iter()
            .find(|(k, _)| *k == "authorization")
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIAEXAMPLE/20260601/auto/s3/aws4_request, SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date, Signature="));
    }
}
