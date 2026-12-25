//! Shared exact-image test policy and bounded Discord attachment hashing.
//! No image decoding, arbitrary URL fetch, archive, or punishment API.
use anyhow::{Context, Result, bail, ensure};
use hyper::{Body, Client, body::HttpBody};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub fn parse_hash(raw: &str) -> Option<[u8; 32]> {
    if raw.len() != 64 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut hash = [0; 32];
    for (i, byte) in hash.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&raw[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(hash)
}

pub const TEST_MODE: &str = "exact_image_test";
pub const ENFORCE_MODE: &str = "exact_image";
pub const MODE: &str = TEST_MODE;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub mode: String,
    pub window_secs: u64,
    pub min_channels: usize,
    pub min_attachments: usize,
    #[serde(default, skip_deserializing)]
    pub enforce: bool,
    #[serde(default, skip_deserializing)]
    pub known_bad_hashes: Option<Arc<BTreeSet<Hash>>>,
}
impl Policy {
    pub fn managed_hashes(&self) -> Option<&BTreeSet<Hash>> {
        self.known_bad_hashes
            .as_deref()
            .filter(|hashes| !hashes.is_empty())
    }

    pub fn parse(rule: &crate::types::RuleDef) -> Result<Self> {
        let [mode, window_secs, min_channels, min_attachments] = match &rule.params {
            Value::Object(params) => {
                let field = |name| {
                    params
                        .get(name)
                        .with_context(|| format!("missing image spam parameter `{name}`"))
                };
                let fields = [
                    field("mode")?,
                    field("window_secs")?,
                    field("min_channels")?,
                    field("min_attachments")?,
                ];
                ensure!(params.len() == fields.len(), "unknown image spam parameter");
                fields
            }
            // Preserve the positional form previously accepted by Serde.
            Value::Array(params) => {
                let [mode, window_secs, min_channels, min_attachments] = params.as_slice() else {
                    bail!("image spam parameter array must contain four fields");
                };
                [mode, window_secs, min_channels, min_attachments]
            }
            _ => bail!("image spam parameters must be an object or an array"),
        };
        let mode = mode.as_str().context("image spam mode must be a string")?;
        let window_secs = window_secs
            .as_u64()
            .filter(|value| (1..=600).contains(value))
            .context("image window must be 1–600 seconds")?;
        let min_channels = min_channels
            .as_u64()
            .filter(|value| (2..=10).contains(value))
            .context("image channel threshold must be 2–10")?;
        let min_attachments = min_attachments
            .as_u64()
            .filter(|value| (1..=10).contains(value))
            .context("common distinct images must be 1–10")?;
        let enforce = match mode {
            TEST_MODE => {
                ensure!(
                    rule.dry_run && rule.actions.iter().all(|a| a.action == "log"),
                    "exact-image test mode requires log-only actions"
                );
                false
            }
            ENFORCE_MODE if rule.dry_run => {
                ensure!(
                    rule.actions.iter().all(|a| a.action == "log"),
                    "exact-image test mode cannot configure punitive actions"
                );
                false
            }
            ENFORCE_MODE => {
                crate::custom_rules::validate_spam_enforcement(rule, "image")?;
                true
            }
            _ => bail!("unsupported exact-image mode"),
        };
        Ok(Self {
            mode: mode.to_owned(),
            window_secs,
            min_channels: min_channels as usize,
            min_attachments: min_attachments as usize,
            enforce,
            known_bad_hashes: None,
        })
    }
}

/// Saves cannot set a velocity limit above the retained history. A stored
/// legacy limit is inert, so a save that keeps it unchanged is allowed.
pub fn validate_velocity_limit(
    rule: &mut crate::types::RuleDef,
    stored: Option<serde_json::Value>,
) -> Result<()> {
    let Some(value) = rule.params.get("max_messages") else {
        return Ok(());
    };
    // A browser parses numbers as doubles, so an unchanged legacy value can
    // come back in another JSON form: `1.0` as `1`, a wide integer rounded,
    // even a number above u64::MAX. Equal as JavaScript numbers means
    // unchanged: keep the exact stored value, so its meaning cannot change.
    if let Some(stored) = stored.filter(|stored| {
        stored == value
            || matches!(
                (stored.as_f64(), value.as_f64()),
                (Some(kept), Some(sent)) if kept == sent
            )
    }) {
        rule.params["max_messages"] = stored;
        return Ok(());
    }
    let max = crate::types::AUTOMOD_VELOCITY_MAX_MESSAGES;
    ensure!(
        value.as_u64().is_some_and(|count| count <= max as u64),
        "max_messages must be 0–{max} (a whole number)"
    );
    Ok(())
}

/// Legacy attachment-count configurations stay inert until explicitly converted.
pub fn validate_rule(id: &str, rule: &crate::types::RuleDef) -> Result<()> {
    match id {
        "mention_spam" | "velocity" => {
            if let Some(value) = rule.params.get("window_secs") {
                ensure!(
                    value.as_u64().is_some_and(|window| (1
                        ..=crate::types::AUTOMOD_WINDOW_MAX_SECS)
                        .contains(&window)),
                    "window_secs must be 1–{} seconds (a whole number)",
                    crate::types::AUTOMOD_WINDOW_MAX_SECS
                );
            }
        }
        "invite" => {
            if let Some(value) = rule.params.get("allowlist_codes") {
                ensure!(
                    value
                        .as_array()
                        .is_some_and(|codes| codes.iter().all(|code| code.is_string())),
                    "allowlist_codes must be an array of strings"
                );
            }
        }
        "attachment_flood" if rule.params.is_array() || rule.params.get("mode").is_some() => {
            Policy::parse(rule)?;
        }
        "repeat_text" => {
            crate::text_spam::Policy::parse(rule)?;
        }
        _ => {}
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub max_authors: usize,
    pub max_authors_per_guild: usize,
    pub max_posts_per_author: usize,
    pub max_files_per_post: usize,
    pub max_file_bytes: u64,
    pub concurrency: usize,
    pub timeout_secs: u64,
    pub requests_per_minute: u64,
    pub requests_per_guild_minute: u64,
    pub requests_per_author_minute: u64,
    pub bytes_per_minute: u64,
    pub comparison_steps: usize,
    pub metadata_bytes: usize,
    pub metadata_bytes_per_guild: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_authors: 512,
            max_authors_per_guild: 64,
            max_posts_per_author: 16,
            max_files_per_post: 10,
            max_file_bytes: 8 * 1024 * 1024,
            concurrency: 2,
            timeout_secs: 10,
            requests_per_minute: 120,
            requests_per_guild_minute: 40,
            requests_per_author_minute: 20,
            bytes_per_minute: 64 * 1024 * 1024,
            comparison_steps: 100_000,
            metadata_bytes: 4 * 1024 * 1024,
            metadata_bytes_per_guild: 1024 * 1024,
        }
    }
}
impl Limits {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=100_000).contains(&self.max_authors),
            "image max_authors must be 1–100000"
        );
        ensure!(
            (1..=self.max_authors).contains(&self.max_authors_per_guild),
            "invalid image guild author limit"
        );
        ensure!(
            (2..=64).contains(&self.max_posts_per_author),
            "image posts per author must be 2–64"
        );
        ensure!(
            (1..=10).contains(&self.max_files_per_post),
            "image files per post must be 1–10"
        );
        ensure!(
            (1..=1024 * 1024 * 1024).contains(&self.max_file_bytes),
            "image file byte limit must be 1–1GiB"
        );
        ensure!(
            (1..=32).contains(&self.concurrency) && (1..=60).contains(&self.timeout_secs),
            "invalid image concurrency/timeout"
        );
        ensure!(
            self.requests_per_minute > 0
                && self.requests_per_guild_minute > 0
                && self.requests_per_author_minute > 0
                && self.bytes_per_minute > 0,
            "image rate budgets must be positive"
        );
        ensure!(
            (4096..=1024 * 1024 * 1024).contains(&self.metadata_bytes)
                && (4096..=self.metadata_bytes).contains(&self.metadata_bytes_per_guild),
            "invalid image metadata byte budgets"
        );
        ensure!(
            (1..=10_000_000).contains(&self.comparison_steps),
            "image comparison steps must be 1–10000000"
        );
        Ok(())
    }
}

#[derive(Clone)]
pub struct Attachment {
    pub id: u64,
    pub size: u64,
    uri: hyper::Uri,
}
impl Attachment {
    pub fn retained_bytes(&self) -> usize {
        self.uri.to_string().len() + 160
    }

    pub fn new(channel: u64, id: u64, size: u64, url: &str, limit: u64) -> Result<Self> {
        ensure!(
            url.len() <= 2048 && size > 0 && size <= limit,
            "unsupported image attachment size or URL"
        );
        let parsed = url::Url::parse(url).map_err(|_| anyhow::anyhow!("invalid attachment URL"))?;
        ensure!(
            parsed.scheme() == "https"
                && parsed.host_str() == Some("cdn.discordapp.com")
                && parsed.username().is_empty()
                && parsed.password().is_none()
                && parsed.port().is_none()
                && parsed.fragment().is_none(),
            "unsupported attachment origin"
        );
        let prefix = format!("/attachments/{channel}/{id}/");
        let tail = parsed.path().strip_prefix(&prefix).unwrap_or_default();
        ensure!(
            !tail.is_empty()
                && !tail.contains('/')
                && !tail.as_bytes().windows(3).any(|part| {
                    part[0] == b'%'
                        && (part.eq_ignore_ascii_case(b"%2f")
                            || part.eq_ignore_ascii_case(b"%5c")
                            || part.eq_ignore_ascii_case(b"%2e"))
                })
                && !tail.contains('\\'),
            "attachment path does not match Discord identifiers"
        );
        let uri = parsed
            .as_str()
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid attachment URI"))?;
        Ok(Self { id, size, uri })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_request_uri_str_for_test(&mut self, uri: &str) {
        self.uri = uri.parse().expect("test uri");
    }
}

pub type Hash = [u8; 32];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeMismatchKind {
    /// The HTTP body ended before Discord's declared size.
    Truncated,
    /// The body exceeded the file cap, or a strict capture required the declared length.
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DownloadError {
    #[error("transport failure")]
    Transport,
    #[error("http status {0}")]
    HttpStatus(u16),
    #[error("content-encoded response")]
    ContentEncoding,
    #[error("download timed out")]
    Timeout,
    #[error("body size mismatch")]
    SizeMismatch {
        declared: u64,
        received: u64,
        kind: SizeMismatchKind,
    },
    /// The next chunk would pass the process byte allowance. `accepted` is the
    /// length already hashed; that chunk is not hashed and is not retained.
    #[error("byte allowance exceeded")]
    ByteAllowance { declared: u64, accepted: u64 },
    #[error("body read failure")]
    BodyRead,
    #[error("capture failure")]
    Capture,
}

impl DownloadError {
    /// A short exact-check body may be fetched once more. Oversized and strict
    /// capture mismatches are not retried.
    pub fn is_retryable_size_mismatch(&self) -> bool {
        matches!(
            self,
            Self::SizeMismatch {
                kind: SizeMismatchKind::Truncated,
                ..
            }
        )
    }
}

pub struct Hasher {
    client: Client<crate::remote_https::HttpsConnector<hyper::client::HttpConnector>>,
}
impl Default for Hasher {
    fn default() -> Self {
        Self {
            client: Client::builder()
                .http1_max_buf_size(8192)
                .retry_canceled_requests(false)
                .pool_max_idle_per_host(2)
                .build(crate::remote_https::https_connector()),
        }
    }
}
impl Hasher {
    async fn get_body(&self, attachment: &Attachment) -> Result<Body, DownloadError> {
        let response = self
            .client
            .get(attachment.uri.clone())
            .await
            .map_err(|_| DownloadError::Transport)?;
        if response.status() != hyper::StatusCode::OK {
            return Err(DownloadError::HttpStatus(response.status().as_u16()));
        }
        if response
            .headers()
            .contains_key(hyper::header::CONTENT_ENCODING)
        {
            return Err(DownloadError::ContentEncoding);
        }
        Ok(response.into_body())
    }

    /// One HTTP GET. A finished body within `max_file_bytes` is hashed even
    /// when Discord declared a smaller size. Before each chunk is hashed,
    /// `admit_bytes` must atomically charge its bytes against the caller's budget.
    /// Charges must survive errors and cancellation. A short body is a retryable
    /// mismatch. Image bytes are not retained; the returned length was hashed.
    pub async fn hash(
        &self,
        attachment: &Attachment,
        timeout: Duration,
        max_file_bytes: u64,
        mut admit_bytes: impl FnMut(u64) -> bool,
    ) -> Result<(Hash, u64), DownloadError> {
        match tokio::time::timeout(timeout, async {
            hash_exact_body(
                self.get_body(attachment).await?,
                attachment.size,
                max_file_bytes,
                &mut admit_bytes,
            )
            .await
        })
        .await
        {
            Ok(Ok(hashed)) => Ok(hashed),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(DownloadError::Timeout),
        }
    }

    /// Stream the attachment to a new local file. The declared length must match
    /// exactly; a mismatch removes the file and stores nothing.
    pub async fn fetch_file(
        &self,
        attachment: &Attachment,
        timeout: Duration,
        dest: &Path,
    ) -> Result<Hash> {
        let dest = dest.to_path_buf();
        match tokio::time::timeout(timeout, async {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&dest)
                .map_err(|_| anyhow::anyhow!("image capture file could not be created"))?;
            match stream_body(
                self.get_body(attachment).await?,
                attachment.size,
                Some(&mut file),
            )
            .await
            {
                Ok(hash) => Ok(hash),
                Err(error) => {
                    let _ = std::fs::remove_file(&dest);
                    Err(download_anyhow(error))
                }
            }
        })
        .await
        {
            Ok(Ok(hash)) => Ok(hash),
            Ok(Err(error)) => {
                let _ = std::fs::remove_file(&dest);
                Err(error)
            }
            Err(_) => {
                let _ = std::fs::remove_file(&dest);
                Err(anyhow::anyhow!("image download timed out"))
            }
        }
    }
}

fn download_anyhow(error: DownloadError) -> anyhow::Error {
    match error {
        DownloadError::Transport => anyhow::anyhow!("image download failed"),
        DownloadError::HttpStatus(_) => anyhow::anyhow!("image download did not return 200"),
        DownloadError::ContentEncoding => anyhow::anyhow!("encoded image response is unsupported"),
        DownloadError::Timeout => anyhow::anyhow!("image download timed out"),
        DownloadError::SizeMismatch { .. } => {
            anyhow::anyhow!("image body length differs from declared size")
        }
        DownloadError::ByteAllowance { .. } => {
            anyhow::anyhow!("image body exceeded the byte allowance")
        }
        DownloadError::BodyRead => anyhow::anyhow!("image body failed"),
        DownloadError::Capture => anyhow::anyhow!("image capture failed"),
    }
}

fn rejected_size(declared: u64, received: u64) -> DownloadError {
    DownloadError::SizeMismatch {
        declared,
        received,
        kind: SizeMismatchKind::Rejected,
    }
}

/// Admit each chunk before hashing it, including on streams that later fail.
/// A completed body within the cap may exceed `declared`; a short body is retryable.
async fn hash_exact_body(
    mut body: Body,
    declared: u64,
    max_file_bytes: u64,
    mut admit_bytes: impl FnMut(u64) -> bool,
) -> Result<(Hash, u64), DownloadError> {
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut received = 0u64;
    while let Some(chunk) = body.data().await {
        let chunk = chunk.map_err(|_| DownloadError::BodyRead)?;
        let next = match received.checked_add(chunk.len() as u64) {
            Some(next) => next,
            None => return Err(rejected_size(declared, received)),
        };
        if next > max_file_bytes {
            return Err(rejected_size(declared, next));
        }
        if !admit_bytes(chunk.len() as u64) {
            return Err(DownloadError::ByteAllowance {
                declared,
                accepted: received,
            });
        }
        received = next;
        hash.update(&chunk);
    }
    if received < declared {
        return Err(DownloadError::SizeMismatch {
            declared,
            received,
            kind: SizeMismatchKind::Truncated,
        });
    }
    if received > declared {
        tracing::warn!(
            declared_size = declared,
            received_size = received,
            "exact image check hashed a completed body that was longer than the declared size"
        );
    }
    Ok((
        hash.finish().as_ref().try_into().expect("SHA256 length"),
        received,
    ))
}

async fn stream_body(
    mut body: Body,
    expected: u64,
    mut dest: Option<&mut std::fs::File>,
) -> Result<Hash, DownloadError> {
    use std::io::Write;
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut bytes = 0u64;
    while let Some(chunk) = body.data().await {
        let chunk = chunk.map_err(|_| DownloadError::BodyRead)?;
        bytes = match bytes.checked_add(chunk.len() as u64) {
            Some(next) => next,
            None => return Err(rejected_size(expected, bytes)),
        };
        if bytes > expected {
            return Err(rejected_size(expected, bytes));
        }
        if let Some(file) = dest.as_mut() {
            file.write_all(&chunk).map_err(|_| DownloadError::Capture)?;
        }
        hash.update(&chunk);
    }
    if bytes != expected {
        return Err(rejected_size(expected, bytes));
    }
    if let Some(file) = dest.as_mut() {
        file.sync_all().map_err(|_| DownloadError::Capture)?;
    }
    Ok(hash.finish().as_ref().try_into().expect("SHA256 length"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_rejects_arbitrary_endpoints_and_mismatched_ids() {
        for url in [
            "http://cdn.discordapp.com/attachments/1/2/a.png",
            "https://example.org/attachments/1/2/a.png",
            "https://cdn.discordapp.com.evil.org/attachments/1/2/a.png",
            "https://x@cdn.discordapp.com/attachments/1/2/a.png",
            "https://cdn.discordapp.com:123/attachments/1/2/a.png",
            "https://cdn.discordapp.com/attachments/2/2/a.png",
            "https://cdn.discordapp.com/attachments/1/2/../a.png",
            "https://cdn.discordapp.com/attachments/1/2/%2f.png",
            "https://cdn.discordapp.com/attachments/1/2/a.png#fragment",
        ] {
            assert!(Attachment::new(1, 2, 3, url, 10).is_err(), "{url}");
        }
        assert!(
            Attachment::new(
                1,
                2,
                3,
                "https://cdn.discordapp.com/attachments/1/2/a.png?ex=abc&is=abc&hm=abc",
                10
            )
            .is_ok()
        );
        assert!(
            Attachment::new(
                1,
                2,
                11,
                "https://cdn.discordapp.com/attachments/1/2/a.png",
                10
            )
            .is_err()
        );
    }
}
