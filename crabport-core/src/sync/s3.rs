//! Minimal, zero-bloat S3-compatible REST client with pure-Rust AWS Signature
//! Version 4 (`AWS4-HMAC-SHA256`).
//!
//! Works with AWS S3, Cloudflare R2, MinIO, Aliyun OSS, Tencent COS, Backblaze
//! B2, and any S3-compatible endpoint supporting `HEAD` / `GET` / `PUT` object
//! operations and `If-Match` conditional writes.

use std::time::Duration;

use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use reqwest::blocking::Client;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, ETAG, HOST, IF_MATCH, LAST_MODIFIED};
use sha2::{Digest, Sha256};

use super::SyncError;

type HmacSha256 = Hmac<Sha256>;

const S3_TIMEOUT: Duration = Duration::from_secs(30);
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Connection parameters for an S3-compatible object store.
#[derive(Clone, Debug)]
pub struct S3Settings {
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub object_key: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub path_style: bool,
}

/// Metadata returned by `HEAD` on the remote snapshot object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteMeta {
    pub etag: String,
    pub content_length: u64,
    pub last_modified: Option<String>,
}

/// Pure-Rust S3 client using CrabPort's shared `reqwest` + `aws-lc-rs` stack.
pub struct S3Client {
    settings: S3Settings,
    http: Client,
}

impl S3Client {
    pub fn new(settings: S3Settings) -> Result<Self, SyncError> {
        validate_settings(&settings)?;
        let http = Client::builder()
            .timeout(S3_TIMEOUT)
            .build()
            .map_err(|e| SyncError::Network(format!("HTTP client init failed: {e}")))?;
        Ok(Self { settings, http })
    }

    /// Test connectivity & credentials by issuing a signed `HEAD` on the object.
    /// Both `200 OK` (snapshot exists) and `404 Not Found` (bucket reachable,
    /// first sync not uploaded yet) are treated as a successful connection.
    pub fn test_connection(&self) -> Result<Option<RemoteMeta>, SyncError> {
        self.head()
    }

    /// Fetch remote object metadata (`None` if object does not exist yet).
    pub fn head(&self) -> Result<Option<RemoteMeta>, SyncError> {
        let now = Utc::now();
        let (url, host, canonical_uri) = self.object_url()?;
        let signed = sign_v4(
            "HEAD",
            &host,
            &canonical_uri,
            EMPTY_SHA256,
            None,
            &self.settings.region,
            &self.settings.access_key_id,
            &self.settings.secret_access_key,
            now,
        );

        let resp = self
            .http
            .head(&url)
            .header(HOST, &host)
            .header("x-amz-date", &signed.amz_date)
            .header("x-amz-content-sha256", EMPTY_SHA256)
            .header(AUTHORIZATION, &signed.authorization)
            .send()
            .map_err(|e| SyncError::Network(e.to_string()))?;

        let status = resp.status();
        if status.as_u16() == 404 {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(map_http_error(status.as_u16(), ""));
        }

        let etag = normalize_etag(
            resp.headers()
                .get(ETAG)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default(),
        );
        let content_length = resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        let last_modified = resp
            .headers()
            .get(LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);

        Ok(Some(RemoteMeta {
            etag,
            content_length,
            last_modified,
        }))
    }

    /// Download the encrypted remote snapshot and its normalized ETag.
    /// Returns `Ok(None)` if the object does not exist (404).
    pub fn get(&self) -> Result<Option<(Vec<u8>, String)>, SyncError> {
        let now = Utc::now();
        let (url, host, canonical_uri) = self.object_url()?;
        let signed = sign_v4(
            "GET",
            &host,
            &canonical_uri,
            EMPTY_SHA256,
            None,
            &self.settings.region,
            &self.settings.access_key_id,
            &self.settings.secret_access_key,
            now,
        );

        let resp = self
            .http
            .get(&url)
            .header(HOST, &host)
            .header("x-amz-date", &signed.amz_date)
            .header("x-amz-content-sha256", EMPTY_SHA256)
            .header(AUTHORIZATION, &signed.authorization)
            .send()
            .map_err(|e| SyncError::Network(e.to_string()))?;

        let status = resp.status();
        if status.as_u16() == 404 {
            return Ok(None);
        }
        if !status.is_success() {
            let body = resp.text().unwrap_or_default();
            return Err(map_http_error(status.as_u16(), &body));
        }

        let etag = normalize_etag(
            resp.headers()
                .get(ETAG)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default(),
        );
        let bytes = resp
            .bytes()
            .map_err(|e| SyncError::Network(format!("failed to read S3 body: {e}")))?
            .to_vec();
        Ok(Some((bytes, etag)))
    }

    /// Upload `body` to the remote snapshot key. When `if_match` is `Some`,
    /// sends `If-Match: "<etag>"` so concurrent writes from another device
    /// return `SyncError::PreconditionFailed` instead of silently clobbering.
    pub fn put(&self, body: &[u8], if_match: Option<&str>) -> Result<String, SyncError> {
        let now = Utc::now();
        let (url, host, canonical_uri) = self.object_url()?;
        let payload_hash = hex_sha256(body);
        let quoted_if_match = if_match
            .map(normalize_etag)
            .filter(|s| !s.is_empty())
            .map(|e| format!("\"{e}\""));

        let signed = sign_v4(
            "PUT",
            &host,
            &canonical_uri,
            &payload_hash,
            quoted_if_match.as_deref(),
            &self.settings.region,
            &self.settings.access_key_id,
            &self.settings.secret_access_key,
            now,
        );

        let mut req = self
            .http
            .put(&url)
            .header(HOST, &host)
            .header(CONTENT_TYPE, "application/octet-stream")
            .header("x-amz-date", &signed.amz_date)
            .header("x-amz-content-sha256", &payload_hash)
            .header(AUTHORIZATION, &signed.authorization);

        if let Some(ref im) = quoted_if_match {
            req = req.header(IF_MATCH, im);
        }

        let resp = req
            .body(body.to_vec())
            .send()
            .map_err(|e| SyncError::Network(e.to_string()))?;

        let status = resp.status();
        if status.as_u16() == 412 {
            return Err(SyncError::PreconditionFailed);
        }
        if !status.is_success() {
            let text = resp.text().unwrap_or_default();
            return Err(map_http_error(status.as_u16(), &text));
        }

        let etag = normalize_etag(
            resp.headers()
                .get(ETAG)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default(),
        );
        // Some S3 proxies omit ETag on PUT; fall back to a deterministic digest.
        Ok(if etag.is_empty() { payload_hash } else { etag })
    }

    fn object_url(&self) -> Result<(String, String, String), SyncError> {
        build_object_url(
            &self.settings.endpoint,
            &self.settings.bucket,
            &self.settings.object_key,
            self.settings.path_style,
        )
    }
}

fn validate_settings(s: &S3Settings) -> Result<(), SyncError> {
    if s.endpoint.trim().is_empty() {
        return Err(SyncError::Config("S3 endpoint is required".into()));
    }
    if s.bucket.trim().is_empty() {
        return Err(SyncError::Config("S3 bucket is required".into()));
    }
    if s.object_key.trim().is_empty() {
        return Err(SyncError::Config("S3 object key is required".into()));
    }
    if s.access_key_id.trim().is_empty() || s.secret_access_key.trim().is_empty() {
        return Err(SyncError::Config(
            "S3 access key and secret key are required".into(),
        ));
    }
    Ok(())
}

/// Build `(full_url, host_header, canonical_uri)` for either path-style or
/// virtual-hosted-style S3 addressing.
pub(crate) fn build_object_url(
    endpoint: &str,
    bucket: &str,
    object_key: &str,
    path_style: bool,
) -> Result<(String, String, String), SyncError> {
    let ep = endpoint.trim().trim_end_matches('/');
    let (scheme, rest) = if let Some(r) = ep.strip_prefix("https://") {
        ("https", r)
    } else if let Some(r) = ep.strip_prefix("http://") {
        ("http", r)
    } else {
        ("https", ep)
    };
    let (authority, base_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].trim_end_matches('/')),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err(SyncError::Config("invalid S3 endpoint URL".into()));
    }

    let bucket = bucket.trim().trim_matches('/');
    let key = object_key.trim().trim_start_matches('/');
    let encoded_key = encode_s3_path(key);

    if path_style {
        let canonical_uri = if base_path.is_empty() {
            format!("/{}/{}", encode_uri_segment(bucket), encoded_key)
        } else {
            format!(
                "{}/{}/{}",
                base_path,
                encode_uri_segment(bucket),
                encoded_key
            )
        };
        let url = format!("{scheme}://{authority}{canonical_uri}");
        Ok((url, authority.to_string(), canonical_uri))
    } else {
        let host = format!("{bucket}.{authority}");
        let canonical_uri = if base_path.is_empty() {
            format!("/{encoded_key}")
        } else {
            format!("{base_path}/{encoded_key}")
        };
        let url = format!("{scheme}://{host}{canonical_uri}");
        Ok((url, host, canonical_uri))
    }
}

struct SignedHeaders {
    amz_date: String,
    authorization: String,
}

#[allow(clippy::too_many_arguments)]
fn sign_v4(
    method: &str,
    host: &str,
    canonical_uri: &str,
    payload_sha256: &str,
    if_match: Option<&str>,
    region: &str,
    access_key: &str,
    secret_key: &str,
    now: DateTime<Utc>,
) -> SignedHeaders {
    let region = if region.trim().is_empty() {
        "us-east-1"
    } else {
        region.trim()
    };
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = now.format("%Y%m%d").to_string();

    // Canonical headers must be sorted by lowercase header name.
    let (canonical_headers, signed_headers) = match if_match {
        Some(im) => (
            format!(
                "host:{host}\nif-match:{im}\nx-amz-content-sha256:{payload_sha256}\nx-amz-date:{amz_date}\n"
            ),
            "host;if-match;x-amz-content-sha256;x-amz-date",
        ),
        None => (
            format!("host:{host}\nx-amz-content-sha256:{payload_sha256}\nx-amz-date:{amz_date}\n"),
            "host;x-amz-content-sha256;x-amz-date",
        ),
    };

    let canonical_request = format!(
        "{method}\n{canonical_uri}\n\n{canonical_headers}\n{signed_headers}\n{payload_sha256}"
    );
    let canonical_request_hash = hex_sha256(canonical_request.as_bytes());
    let credential_scope = format!("{date_stamp}/{region}/s3/aws4_request");
    let string_to_sign =
        format!("AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{canonical_request_hash}");

    let k_date = hmac_sha256(format!("AWS4{secret_key}").as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, b"s3");
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex_encode(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={access_key}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}"
    );

    SignedHeaders {
        amz_date,
        authorization,
    }
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = <HmacSha256 as KeyInit>::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

pub(crate) fn hex_sha256(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    hex_encode(&digest)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn encode_s3_path(path: &str) -> String {
    path.split('/')
        .map(encode_uri_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn encode_uri_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for b in seg.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn normalize_etag(raw: &str) -> String {
    raw.trim()
        .trim_start_matches("W/")
        .trim_matches('"')
        .to_string()
}

fn map_http_error(status: u16, body: &str) -> SyncError {
    match status {
        401 | 403 => SyncError::Auth(format!(
            "S3 authentication failed (HTTP {status}): check access key, secret key, region, and bucket permissions"
        )),
        412 => SyncError::PreconditionFailed,
        _ => {
            let snippet = body.trim();
            let detail = if snippet.len() > 240 {
                &snippet[..240]
            } else {
                snippet
            };
            if detail.is_empty() {
                SyncError::Network(format!("S3 request failed with HTTP {status}"))
            } else {
                SyncError::Network(format!("S3 request failed with HTTP {status}: {detail}"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn builds_path_style_and_virtual_host_urls() {
        let (url, host, uri) = build_object_url(
            "https://127.0.0.1:9000/",
            "my-bucket",
            "crabport/sync snapshot.enc",
            true,
        )
        .unwrap();
        assert_eq!(
            url,
            "https://127.0.0.1:9000/my-bucket/crabport/sync%20snapshot.enc"
        );
        assert_eq!(host, "127.0.0.1:9000");
        assert_eq!(uri, "/my-bucket/crabport/sync%20snapshot.enc");

        let (url2, host2, uri2) = build_object_url(
            "https://oss-cn-hangzhou.aliyuncs.com",
            "crabport-sync",
            "crabport/snapshot.enc",
            false,
        )
        .unwrap();
        assert_eq!(
            url2,
            "https://crabport-sync.oss-cn-hangzhou.aliyuncs.com/crabport/snapshot.enc"
        );
        assert_eq!(host2, "crabport-sync.oss-cn-hangzhou.aliyuncs.com");
        assert_eq!(uri2, "/crabport/snapshot.enc");
    }

    #[test]
    fn sigv4_signature_is_deterministic_and_well_formed() {
        let ts = Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap();
        let signed = sign_v4(
            "GET",
            "examplebucket.s3.amazonaws.com",
            "/test.txt",
            EMPTY_SHA256,
            None,
            "us-east-1",
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            ts,
        );
        assert_eq!(signed.amz_date, "20260115T120000Z");
        assert!(signed.authorization.starts_with(
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20260115/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="
        ));
        let sig_hex = signed.authorization.rsplit("Signature=").next().unwrap();
        assert_eq!(sig_hex.len(), 64);
        assert!(sig_hex.bytes().all(|b| b.is_ascii_hexdigit()));
    }
}
