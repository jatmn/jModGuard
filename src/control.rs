//! Private API-to-bot writer link. The API never opens a write connection.
//!
//! The bot listens on a loopback or private address. Each request carries a
//! short-lived HMAC over the nonce, expiry, actor, and operation. The key is
//! the dedicated control secret shared by the bot and the API. It is not a
//! database token.

use anyhow::{Context as _, Result};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv6Addr, SocketAddr, TcpStream};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::db::{ControlOp, ControlReply};

const BODY_LIMIT: usize = 256 * 1024;
const MAC_HEX: usize = 64;
const MIN_SECRET_LEN: usize = 32;
pub const MAX_AGE_MS: i64 = 60_000;
/// One dashboard attempt. Every frame of that attempt uses this same expiry.
pub const CONTROL_REQUEST_LIFETIME_MS: i64 = 15_000;
const OUTCOME_GRACE_MS: i64 = 4_000;
const LOOKUP_POLL: Duration = Duration::from_millis(250);
const _: () = assert!(CONTROL_REQUEST_LIFETIME_MS <= MAX_AGE_MS);
pub(crate) const SKEW_MS: i64 = 5_000;
const _: () = assert!(OUTCOME_GRACE_MS < SKEW_MS);
const SEEN_LIMIT: usize = 4096;
const REQUEST_ID_HEX: usize = 64;

/// HMAC direction for API-to-bot writer frames.
pub const CONTROL_LINK_DIRECTION: &str = "bot-control";
/// HMAC route for API-to-bot writer frames.
pub const CONTROL_LINK_ROUTE: &str = "control-write";

/// Exact status when the API cannot reach the bot writer.
pub const CONTROL_LINK_UNAVAILABLE: &str = "control link unavailable";
/// Exact status when this process does not hold the writer lease.
pub const NOT_THE_WRITER: &str = "not the writer";
/// Exact status while the bot is still applying maintenance recovery.
pub const RECOVERY_IN_PROGRESS: &str = "recovery in progress";
/// The attempt's expiry passed without a stored outcome. Reload before retrying.
pub const OUTCOME_UNKNOWN: &str = "outcome unknown; reload before retrying";

#[derive(Debug)]
pub struct WriterLinkNotReady;

impl std::fmt::Display for WriterLinkNotReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("writer link is unusable")
    }
}

impl std::error::Error for WriterLinkNotReady {}

/// Missing or too-short control secret. The display text is safe to log.
#[derive(Debug)]
pub struct ControlSecretError;

impl std::fmt::Display for ControlSecretError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "JMODGUARD_CONTROL_SECRET must be the same value on the bot and the API and at least 32 bytes. It is separate from both database tokens. Without it the control link stays off.",
        )
    }
}

impl std::error::Error for ControlSecretError {}

#[derive(Clone)]
pub struct WriterLink {
    addr: SocketAddr,
    key: Vec<u8>,
}

impl std::fmt::Debug for WriterLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WriterLink")
    }
}

fn save_request_id(save_id: &str, actor_user_id: i64, op: &ControlOp) -> Result<String> {
    // Asking for more response data must not change the identity of a write.
    let legacy_op = match op {
        ControlOp::AddKnownSpam {
            request,
            target,
            kind,
            value,
            note,
            include_patch: true,
        } => Some(ControlOp::AddKnownSpam {
            request: request.clone(),
            target: target.clone(),
            kind: kind.clone(),
            value: value.clone(),
            note: note.clone(),
            include_patch: false,
        }),
        _ => None,
    };
    let identity = serde_json::to_vec(&(save_id, actor_user_id, legacy_op.as_ref().unwrap_or(op)))?;
    Ok(to_hex(
        ring::digest::digest(&ring::digest::SHA256, &identity).as_ref(),
    ))
}

impl WriterLink {
    pub fn connect(addr: SocketAddr, key: Vec<u8>) -> Result<Self> {
        anyhow::ensure!(!key.is_empty(), "writer link is unusable");
        parse_private_bind(&addr.to_string())?;
        Ok(Self { addr, key })
    }

    /// One short frame to the active signed writer. Older writers reject the
    /// operation without applying it, so existing enrollment stays available.
    pub async fn supports_server_enrollment_removal(&self) -> bool {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // The positive capability reply is the canonical output of write_frame.
        const SUPPORTED: &[u8] = br#"{"status":"unchanged","body":true}"#;
        let response = tokio::time::timeout(Duration::from_millis(500), async {
            let frame = seal_with_request(
                &self.key,
                &ControlOp::ServerEnrollmentRemovalSupport,
                0,
                now_ms().saturating_add(CONTROL_REQUEST_LIFETIME_MS),
                &random_request_id()?,
            )?;
            let mut stream = tokio::net::TcpStream::connect(self.addr).await?;
            stream.write_all(&frame).await?;
            if stream.read_u32().await? as usize != SUPPORTED.len() {
                return Ok(false);
            }
            let mut body = [0; SUPPORTED.len()];
            stream.read_exact(&mut body).await?;
            Ok::<bool, anyhow::Error>(body.as_slice() == SUPPORTED)
        })
        .await;
        matches!(response, Ok(Ok(true)))
    }

    pub async fn submit(&self, op: ControlOp, actor_user_id: i64) -> Result<ControlReply> {
        let request_id = random_request_id()?;
        self.submit_request(op, actor_user_id, request_id).await
    }

    /// Browser retries only retrieve the original result. They never enqueue
    /// another write, including after eviction or a writer restart. Hash the
    /// captured operation and actor into the ID so a lookup cannot change scope.
    pub async fn submit_save(
        &self,
        op: ControlOp,
        actor_user_id: i64,
        save_id: &str,
        lookup: bool,
    ) -> Result<ControlReply> {
        anyhow::ensure!(valid_request_id(save_id), "invalid save request ID");
        let request_id = save_request_id(save_id, actor_user_id, &op)?;
        let op = if lookup { ControlOp::LookupResult } else { op };
        let addr = self.addr;
        let key = self.key.clone();
        let expires_ms = now_ms().saturating_add(CONTROL_REQUEST_LIFETIME_MS);
        tokio::task::spawn_blocking(move || {
            let reply = submit_blocking(addr, &key, &op, actor_user_id, expires_ms, &request_id)?;
            if !lookup && matches!(reply, ControlReply::StillWaiting) {
                // A socket timeout alone does not prove admission. Ask the
                // bot's cache before telling the browser its save is pending.
                submit_blocking(
                    addr,
                    &key,
                    &ControlOp::LookupResult,
                    actor_user_id,
                    expires_ms,
                    &request_id,
                )
            } else {
                Ok(reply)
            }
        })
        .await
        .context("write failed")?
    }

    /// One dashboard attempt keeps `request_id` and one expiry. A later attempt
    /// calls [`Self::submit`] and gets a new id.
    pub async fn submit_request(
        &self,
        op: ControlOp,
        actor_user_id: i64,
        request_id: String,
    ) -> Result<ControlReply> {
        let expires_ms = now_ms().saturating_add(CONTROL_REQUEST_LIFETIME_MS);
        let addr = self.addr;
        let key = self.key.clone();
        let id = request_id.clone();
        let first = tokio::task::spawn_blocking(move || {
            submit_blocking(addr, &key, &op, actor_user_id, expires_ms, &id)
        })
        .await
        .context("write failed")??;
        if !matches!(first, ControlReply::StillWaiting) {
            return Ok(first);
        }
        let grace_deadline = expires_ms.saturating_add(OUTCOME_GRACE_MS);
        loop {
            if now_ms() > grace_deadline {
                return Ok(outcome_unknown());
            }
            tokio::time::sleep(LOOKUP_POLL).await;
            if now_ms() > grace_deadline {
                return Ok(outcome_unknown());
            }
            let addr = self.addr;
            let key = self.key.clone();
            let id = request_id.clone();
            let looked_up = tokio::task::spawn_blocking(move || {
                submit_blocking(
                    addr,
                    &key,
                    &ControlOp::LookupResult,
                    actor_user_id,
                    expires_ms,
                    &id,
                )
            })
            .await;
            match looked_up {
                Ok(Ok(ControlReply::StillWaiting)) => {}
                Ok(Ok(done)) => return Ok(done),
                Ok(Err(_)) | Err(_) => {}
            }
        }
    }
}

fn outcome_unknown() -> ControlReply {
    ControlReply::Failed {
        code: None,
        message: OUTCOME_UNKNOWN.to_owned(),
    }
}

pub fn try_writer_link(bind: &str, secret: &str) -> Result<Option<WriterLink>> {
    let key = match load_writer_key(secret) {
        Ok(key) => key,
        Err(_) => return Ok(None),
    };
    let addr = parse_private_bind(bind)?;
    Ok(Some(WriterLink::connect(addr, key)?))
}

/// HMAC key bytes from the dedicated control secret. Database tokens are ignored.
pub fn load_writer_key(secret: &str) -> Result<Vec<u8>, ControlSecretError> {
    if secret.len() < MIN_SECRET_LEN {
        Err(ControlSecretError)
    } else {
        Ok(secret.as_bytes().to_vec())
    }
}

pub fn parse_private_bind(raw: &str) -> Result<SocketAddr> {
    let addr: SocketAddr = raw
        .parse()
        .map_err(|_| anyhow::anyhow!("control bind is not private"))?;
    if !is_private_ip(addr.ip()) {
        anyhow::bail!("control bind is not private");
    }
    Ok(addr)
}

use crate::db::guild_data::DeletionError;

/// Preserve only the admission errors the API already exposes as typed failures.
pub fn failure_reply(error: &anyhow::Error) -> ControlReply {
    use crate::bot_actions::RequestKeyError;
    let code = if let Some(error) = error.downcast_ref::<RequestKeyError>() {
        Some(match error {
            RequestKeyError::Expired => "action_request_expired",
            RequestKeyError::Invalid => "action_request_invalid",
            RequestKeyError::EnrollmentChanged => "action_enrollment_changed",
        })
    } else if error.is::<crate::db::EnrollmentChanged>() {
        Some("enrollment_changed")
    } else if error.is::<crate::db::EnrollmentUnverified>() {
        Some("enrollment_unverified")
    } else if let Some(error) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<DeletionError>())
    {
        let (code, message) = match error {
            DeletionError::Invalid => ("deletion_invalid", error.to_string()),
            DeletionError::NotFound => ("deletion_not_found", error.to_string()),
            DeletionError::State => ("deletion_state", error.to_string()),
            DeletionError::Conflict => ("deletion_conflict", error.to_string()),
            // The message carries the existing request ID for the handler.
            DeletionError::Duplicate(id) => ("deletion_duplicate", id.as_str().to_owned()),
        };
        return ControlReply::Failed {
            message,
            code: Some(code.into()),
        };
    } else if error.chain().any(|cause| {
        matches!(
            cause.downcast_ref(),
            Some(crate::tenant::TenantError::Unplaced)
        )
    }) {
        // Owner deletion results name a server that has no guild store yet.
        Some("guild_store_unplaced")
    } else {
        error
            .downcast_ref::<crate::db::ServerAdminError>()
            .map(crate::db::ServerAdminError::code)
    };
    ControlReply::Failed {
        message: public_error(error),
        code: code.map(str::to_owned),
    }
}

/// Older peers omit the code; future codes must remain generic failures.
pub fn failure_error(message: String, code: Option<&str>) -> anyhow::Error {
    use crate::bot_actions::RequestKeyError;
    match code {
        Some("action_request_expired") => RequestKeyError::Expired.into(),
        Some("action_request_invalid") => RequestKeyError::Invalid.into(),
        Some("action_enrollment_changed") => RequestKeyError::EnrollmentChanged.into(),
        Some("enrollment_changed") => crate::db::EnrollmentChanged.into(),
        Some("enrollment_unverified") => crate::db::EnrollmentUnverified.into(),
        Some("deletion_invalid") => DeletionError::Invalid.into(),
        Some("deletion_not_found") => DeletionError::NotFound.into(),
        Some("deletion_state") => DeletionError::State.into(),
        Some("deletion_conflict") => DeletionError::Conflict.into(),
        Some("guild_store_unplaced") => crate::tenant::TenantError::Unplaced.into(),
        Some("deletion_duplicate") => match crate::db::guild_data::CaseId::try_from(message) {
            Ok(id) => DeletionError::Duplicate(id).into(),
            Err(_) => DeletionError::Conflict.into(),
        },
        _ => match code.and_then(crate::db::ServerAdminError::from_code) {
            Some(error) => error.into(),
            None => anyhow::anyhow!(message),
        },
    }
}

pub fn public_error(err: &anyhow::Error) -> String {
    for cause in err.chain() {
        let text = cause.to_string();
        if text.contains(" binding") {
            return "write failed".to_owned();
        }
        if !text.is_empty() && text.len() <= 300 && !text.contains(['/', '\\', '@']) {
            return text;
        }
    }
    "write failed".to_owned()
}

#[derive(Default)]
pub struct NonceWindow {
    order: VecDeque<(String, i64)>,
}

/// Frame admission is separate from logical request admission. An accepted
/// nonce becomes replay-protected until expiry or bounded-window eviction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NonceAdmission {
    Accepted,
    Malformed,
    Expired,
    TooFarAhead,
    Replay,
}

impl NonceWindow {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn accept(&mut self, nonce: &str, expires_ms: i64, now_ms: i64) -> bool {
        self.admit(nonce, expires_ms, now_ms) == NonceAdmission::Accepted
    }

    pub fn admit(&mut self, nonce: &str, expires_ms: i64, now_ms: i64) -> NonceAdmission {
        if nonce.len() != 32 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
            return NonceAdmission::Malformed;
        }
        if expires_ms < now_ms.saturating_sub(SKEW_MS) {
            return NonceAdmission::Expired;
        }
        if expires_ms > now_ms.saturating_add(MAX_AGE_MS + SKEW_MS) {
            return NonceAdmission::TooFarAhead;
        }
        self.order
            .retain(|(_, exp)| *exp >= now_ms.saturating_sub(SKEW_MS));
        if self.order.iter().any(|(seen, _)| seen == nonce) {
            return NonceAdmission::Replay;
        }
        if self.order.len() == SEEN_LIMIT {
            self.order.pop_front();
        }
        self.order.push_back((nonce.to_owned(), expires_ms));
        NonceAdmission::Accepted
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn submit_blocking(
    addr: SocketAddr,
    key: &[u8],
    op: &ControlOp,
    actor_user_id: i64,
    expires_ms: i64,
    request_id: &str,
) -> Result<ControlReply> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        .map_err(|_| anyhow::anyhow!("waiting"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|_| anyhow::anyhow!("write failed"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|_| anyhow::anyhow!("write failed"))?;
    let frame = seal_with_request(key, op, actor_user_id, expires_ms, request_id)?;
    stream
        .write_all(&frame)
        .map_err(|_| anyhow::anyhow!("waiting"))?;
    let body = match read_frame(&mut stream) {
        Ok(body) => body,
        Err(_) if matches!(op, ControlOp::LookupResult) => anyhow::bail!(OUTCOME_UNKNOWN),
        Err(_) => return Ok(ControlReply::StillWaiting),
    };
    let mut reply = serde_json::from_slice(&body).context("write failed")?;
    // The cached result confirms what committed earlier. Its list patch might
    // have been superseded while the original response was missing.
    if matches!(op, ControlOp::LookupResult)
        && let ControlReply::Saved { body } | ControlReply::Unchanged { body } = &mut reply
        && let Some(fields) = body.as_object_mut()
        && matches!(
            fields
                .get("config_patch")
                .and_then(|patch| patch["kind"].as_str()),
            Some("known_spam" | "known_bad_images")
        )
    {
        fields.remove("config_patch");
    }
    Ok(reply)
}

#[cfg(test)]
pub(crate) fn seal(key: &[u8], op: &ControlOp, actor_user_id: i64) -> Result<Vec<u8>> {
    seal_with_expiry(key, op, actor_user_id, now_ms().saturating_add(MAX_AGE_MS))
}

pub fn seal_with_expiry(
    key: &[u8],
    op: &ControlOp,
    actor_user_id: i64,
    expires_ms: i64,
) -> Result<Vec<u8>> {
    seal_with_request(key, op, actor_user_id, expires_ms, &random_request_id()?)
}

pub fn seal_with_request(
    key: &[u8],
    op: &ControlOp,
    actor_user_id: i64,
    expires_ms: i64,
    request_id: &str,
) -> Result<Vec<u8>> {
    anyhow::ensure!(valid_request_id(request_id), "write failed");
    let wire = Wire {
        direction: Some(CONTROL_LINK_DIRECTION.to_owned()),
        route: Some(CONTROL_LINK_ROUTE.to_owned()),
        nonce: random_nonce()?,
        request_id: request_id.to_owned(),
        expires_ms,
        actor_user_id,
        op: op.clone(),
    };
    let json = serde_json::to_vec(&wire).context("write failed")?;
    anyhow::ensure!(json.len() + MAC_HEX <= BODY_LIMIT, "write failed");
    let mut frame = Vec::with_capacity(4 + MAC_HEX + json.len());
    frame.extend_from_slice(
        &u32::try_from(MAC_HEX + json.len())
            .unwrap_or(0)
            .to_be_bytes(),
    );
    frame.extend_from_slice(mac_hex(key, &json).as_bytes());
    frame.extend_from_slice(&json);
    Ok(frame)
}

pub fn open_frame(
    key: &[u8],
    body: &[u8],
    nonces: &Mutex<NonceWindow>,
) -> Result<(ControlOp, i64, i64, String)> {
    if body.len() < MAC_HEX || body.len() > BODY_LIMIT {
        anyhow::bail!("write failed");
    }
    let (mac, json) = body.split_at(MAC_HEX);
    let mac = std::str::from_utf8(mac).map_err(|_| anyhow::anyhow!("write failed"))?;
    if !verify_mac(key, mac, json) {
        anyhow::bail!("write failed");
    }
    let wire: Wire = serde_json::from_slice(json).map_err(|_| anyhow::anyhow!("write failed"))?;
    // Previous APIs omit both bindings. A present binding requires the full pair.
    if wire.direction.is_some() || wire.route.is_some() {
        if wire.direction.as_deref() != Some(CONTROL_LINK_DIRECTION) {
            anyhow::bail!("write failed: direction binding");
        }
        if wire.route.as_deref() != Some(CONTROL_LINK_ROUTE) {
            anyhow::bail!("write failed: route binding");
        }
    }
    let now = now_ms();
    if wire.expires_ms < now.saturating_sub(SKEW_MS) {
        anyhow::bail!("write failed");
    }
    if !valid_request_id(&wire.request_id) {
        anyhow::bail!("write failed");
    }
    let mut guard = nonces
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !guard.accept(&wire.nonce, wire.expires_ms, now_ms()) {
        anyhow::bail!("write failed");
    }
    Ok((
        wire.op,
        wire.actor_user_id,
        wire.expires_ms,
        wire.request_id,
    ))
}

pub fn read_frame(stream: &mut impl Read) -> Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    stream
        .read_exact(&mut len_buf)
        .map_err(|_| anyhow::anyhow!("waiting"))?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if !(1..=BODY_LIMIT).contains(&len) {
        anyhow::bail!("write failed");
    }
    let mut body = vec![0u8; len];
    stream
        .read_exact(&mut body)
        .map_err(|_| anyhow::anyhow!("waiting"))?;
    Ok(body)
}

pub fn write_frame(stream: &mut impl Write, reply: &ControlReply) -> Result<()> {
    let json = serde_json::to_vec(reply).context("write failed")?;
    anyhow::ensure!(json.len() <= BODY_LIMIT, "write failed");
    let len = u32::try_from(json.len()).unwrap_or(0);
    stream
        .write_all(&len.to_be_bytes())
        .map_err(|_| anyhow::anyhow!("write failed"))?;
    stream
        .write_all(&json)
        .map_err(|_| anyhow::anyhow!("write failed"))?;
    Ok(())
}

/// A new id for one API attempt. Retries of that attempt reuse it.
pub fn random_request_id() -> Result<String> {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("write failed"))?;
    Ok(to_hex(&bytes))
}

fn valid_request_id(request_id: &str) -> bool {
    request_id.len() == REQUEST_ID_HEX && request_id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn random_nonce_with(err_msg: &'static str) -> Result<String> {
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!(err_msg))?;
    Ok(to_hex(&bytes))
}

fn random_nonce() -> Result<String> {
    random_nonce_with("write failed")
}

pub(crate) fn mac_hex(key: &[u8], payload: &[u8]) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, key);
    to_hex(hmac::sign(&key, payload).as_ref())
}

pub(crate) fn verify_mac(key: &[u8], mac_hex: &str, payload: &[u8]) -> bool {
    let Ok(mac) = from_hex(mac_hex) else {
        return false;
    };
    let key = hmac::Key::new(hmac::HMAC_SHA256, key);
    hmac::verify(&key, payload, &mac).is_ok()
}

pub(crate) fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn from_hex(text: &str) -> Result<Vec<u8>> {
    anyhow::ensure!(text.len().is_multiple_of(2), "write failed");
    let mut out = Vec::with_capacity(text.len() / 2);
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let hi = hex_nibble(bytes[index])?;
        let lo = hex_nibble(bytes[index + 1])?;
        out.push((hi << 4) | lo);
        index += 2;
    }
    Ok(out)
}

fn hex_nibble(byte: u8) -> Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => anyhow::bail!("write failed"),
    }
}

fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
        IpAddr::V6(v6) => v6.is_loopback() || is_unique_local(v6),
    }
}

fn is_unique_local(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xfe00) == 0xfc00
}

// Only an absent field is legacy: an explicit null must not skip binding checks.
fn deserialize_control_binding<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    String::deserialize(deserializer).map(Some)
}

#[derive(Serialize, Deserialize)]
struct Wire {
    #[serde(default, deserialize_with = "deserialize_control_binding")]
    direction: Option<String>,
    #[serde(default, deserialize_with = "deserialize_control_binding")]
    route: Option<String>,
    nonce: String,
    request_id: String,
    expires_ms: i64,
    actor_user_id: i64,
    op: ControlOp,
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::io::ErrorKind;
    use std::net::{Ipv4Addr, SocketAddr};
    use tokio::net::{TcpListener, TcpSocket};

    /// Keep the returned socket alive. Binding without listening reserves the
    /// port against parallel tests while incoming connections are refused.
    pub async fn reserve_refused_endpoint() -> (SocketAddr, TcpSocket) {
        let socket = TcpSocket::new_v4().expect("create IPv4 loopback socket");
        socket
            .bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .expect("bind loopback refused endpoint");
        let addr = socket.local_addr().expect("read bound socket address");
        assert_eq!(
            TcpListener::bind(addr)
                .await
                .expect_err("bound endpoint must reject listener bind")
                .kind(),
            ErrorKind::AddrInUse,
            "the refused endpoint must stay reserved until the request completes"
        );
        (addr, socket)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn removal_support_requires_the_writers_exact_reply() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let mut supported = Vec::new();
        write_frame(
            &mut supported,
            &ControlReply::Unchanged {
                body: serde_json::Value::Bool(true),
            },
        )
        .unwrap();
        let different_order = br#"{"body":true,"status":"unchanged"}"#;
        let mut unexpected = (different_order.len() as u32).to_be_bytes().to_vec();
        unexpected.extend_from_slice(different_order);
        let oversized = (BODY_LIMIT as u32).to_be_bytes().to_vec();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let writer = WriterLink::connect(listener.local_addr().unwrap(), vec![0; 32]).unwrap();
        let peer = tokio::spawn(async move {
            for reply in [supported, unexpected, oversized] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request_len = stream.read_u32().await.unwrap();
                let mut request = vec![0; request_len as usize];
                stream.read_exact(&mut request).await.unwrap();
                stream.write_all(&reply).await.unwrap();
            }
        });

        let supported = writer.supports_server_enrollment_removal().await;
        let unexpected = writer.supports_server_enrollment_removal().await;
        let oversized = writer.supports_server_enrollment_removal().await;
        peer.await.unwrap();
        assert!(supported);
        assert!(!unexpected);
        assert!(!oversized);
    }

    #[test]
    fn known_spam_patch_opt_in_preserves_a_legacy_save_identity() {
        let scope = crate::db::ScopeWire {
            global: true,
            guild_id: 0,
            enrollment_id: String::new(),
            joined_at_ns: 0,
        };
        let mut op = ControlOp::AddKnownSpam {
            request: scope.clone(),
            target: scope,
            kind: "sample".into(),
            value: "sample".into(),
            note: None,
            include_patch: false,
        };
        let save = "1".repeat(64);
        let legacy = serde_json::to_vec(&(&save, 42i64, &op)).unwrap();
        assert!(!String::from_utf8_lossy(&legacy).contains("include_patch"));
        let expected = to_hex(ring::digest::digest(&ring::digest::SHA256, &legacy).as_ref());
        if let ControlOp::AddKnownSpam { include_patch, .. } = &mut op {
            *include_patch = true;
        }
        assert_eq!(save_request_id(&save, 42, &op).unwrap(), expected);
    }

    #[test]
    fn private_bind_rejects_public_addresses() {
        assert!(parse_private_bind("127.0.0.1:9").is_ok());
        assert!(parse_private_bind("10.1.2.3:1").is_ok());
        assert!(parse_private_bind("[::1]:9").is_ok());
        assert!(parse_private_bind("0.0.0.0:9").is_err());
        assert!(parse_private_bind("[::]:9").is_err());
        assert!(parse_private_bind("8.8.8.8:53").is_err());
        assert!(parse_private_bind("192.0.2.1:1").is_err());
    }

    #[test]
    fn replayed_nonce_is_rejected() {
        let mut window = NonceWindow::new();
        let nonce = format!("{:032x}", rand::random::<u128>());
        assert!(window.accept(&nonce, 1_000_060_000, 1_000_000_000));
        assert!(!window.accept(&nonce, 1_000_060_000, 1_000_000_000));
        assert!(!window.accept(&nonce[..5], 1_000_060_000, 1_000_000_000));
        assert!(!window.accept(&nonce, 1, 1_000_000_000));
    }

    #[test]
    fn nonce_replays_respect_original_expiries_in_any_order() {
        let seed = rand::random::<u128>();
        let ids = [seed, seed ^ 1].map(|n| format!("{n:032x}"));
        let now = 1_000_000;
        for first in 0..=2 {
            for second in 0..=2 {
                for elapsed in 0..=3 {
                    let mut window = NonceWindow::new();
                    for (id, offset) in ids.iter().zip([first, second]) {
                        assert_eq!(
                            window.admit(id, now + offset, now),
                            NonceAdmission::Accepted
                        );
                        assert_eq!(
                            window.admit(id, now + MAX_AGE_MS, now),
                            NonceAdmission::Replay
                        );
                    }
                    let later = now + SKEW_MS + elapsed;
                    for (id, offset) in ids.iter().zip([first, second]) {
                        let expected = if elapsed <= offset {
                            NonceAdmission::Replay
                        } else {
                            NonceAdmission::Accepted
                        };
                        assert_eq!(window.admit(id, later, later), expected);
                        assert_eq!(window.admit(id, later, later), NonceAdmission::Replay);
                    }
                }
            }
        }
    }

    #[test]
    fn nonce_capacity_evicts_the_oldest_admission_even_after_a_replay() {
        let seed = rand::random::<u128>();
        let id = |index: usize| format!("{:032x}", seed.wrapping_add(index as u128));
        let mut window = NonceWindow::new();
        let now = 1_000_000;
        for index in 0..SEEN_LIMIT {
            assert!(window.accept(&id(index), now, now));
        }
        // The first replay must leave the oldest entry in the full window.
        for _ in 0..2 {
            assert_eq!(window.admit(&id(0), now, now), NonceAdmission::Replay);
        }
        assert!(window.accept(&id(SEEN_LIMIT), now, now));
        assert!(!window.accept(&id(1), now, now));
        assert!(window.accept(&id(0), now, now));
    }

    fn fixture_secret() -> String {
        "x".repeat(32)
    }

    fn sample_op() -> crate::db::ControlOp {
        crate::db::ControlOp::AbortUpgrade { id: "1".into() }
    }

    #[test]
    fn deletion_errors_keep_their_type_across_the_control_link() {
        let id = crate::db::guild_data::CaseId::new();
        for error in [
            DeletionError::NotFound,
            DeletionError::State,
            DeletionError::Invalid,
            DeletionError::Conflict,
            DeletionError::Duplicate(id.clone()),
        ] {
            let expected = format!("{error:?}");
            let wrapped = anyhow::Error::from(error).context("apply failed");
            let ControlReply::Failed { message, code } = failure_reply(&wrapped) else {
                panic!("expected a failure reply");
            };
            let restored = failure_error(message, code.as_deref());
            let restored = restored
                .downcast_ref::<DeletionError>()
                .expect("typed deletion error");
            assert_eq!(format!("{restored:?}"), expected);
        }
        let wrapped =
            anyhow::Error::from(crate::tenant::TenantError::Unplaced).context("apply failed");
        let ControlReply::Failed { message, code } = failure_reply(&wrapped) else {
            panic!("expected a failure reply");
        };
        assert_eq!(code.as_deref(), Some("guild_store_unplaced"));
        let restored = failure_error(message, code.as_deref());
        assert!(matches!(
            restored.downcast_ref(),
            Some(crate::tenant::TenantError::Unplaced)
        ));
    }

    #[test]
    fn admission_error_codes_survive_context_and_changed_messages() {
        use crate::bot_actions::RequestKeyError;
        #[derive(Deserialize)]
        #[serde(tag = "status", rename_all = "snake_case")]
        enum LegacyReply {
            Failed { message: String },
        }
        let errors: Vec<(anyhow::Error, &str)> = vec![
            (RequestKeyError::Expired.into(), "action_request_expired"),
            (RequestKeyError::Invalid.into(), "action_request_invalid"),
            (
                RequestKeyError::EnrollmentChanged.into(),
                "action_enrollment_changed",
            ),
            (crate::db::EnrollmentChanged.into(), "enrollment_changed"),
            (
                crate::db::EnrollmentUnverified.into(),
                "enrollment_unverified",
            ),
        ];
        for (error, expected_code) in errors {
            let expected = error.to_string();
            let reply = failure_reply(&error.context("admission failed"));
            let encoded = serde_json::to_vec(&reply).unwrap();
            let LegacyReply::Failed { message } = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(message, "admission failed");
            let ControlReply::Failed { code, .. } = serde_json::from_slice(&encoded).unwrap()
            else {
                panic!("expected failure");
            };
            assert_eq!(code.as_deref(), Some(expected_code));
            let restored = failure_error("changed peer wording".into(), code.as_deref());
            assert_eq!(restored.to_string(), expected);
            assert!(
                restored.is::<RequestKeyError>()
                    || restored.is::<crate::db::EnrollmentChanged>()
                    || restored.is::<crate::db::EnrollmentUnverified>()
            );
        }
        let generic = failure_reply(&anyhow::anyhow!("private /database/path"));
        let encoded = serde_json::to_value(generic).unwrap();
        assert_eq!(
            encoded,
            serde_json::json!({"status":"failed", "message":"write failed"})
        );
    }

    #[test]
    fn short_control_replies_round_trip() {
        for reply in [
            ControlReply::Waiting,
            ControlReply::Saved {
                body: serde_json::Value::Null,
            },
        ] {
            let mut buf = Vec::new();
            write_frame(&mut buf, &reply).unwrap();
            assert!(buf.len() < MAC_HEX, "a short reply must still be a frame");
            let body = read_frame(&mut std::io::Cursor::new(&buf)).unwrap();
            let got: ControlReply = serde_json::from_slice(&body).unwrap();
            assert_eq!(got, reply);
        }
    }

    #[test]
    fn truncated_control_frame_is_rejected() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &ControlReply::Waiting).unwrap();
        buf.pop();
        assert!(read_frame(&mut std::io::Cursor::new(buf)).is_err());
    }

    #[test]
    fn forged_control_mac_is_rejected() {
        let key = load_writer_key(&fixture_secret()).unwrap();
        let frame = seal(&key, &sample_op(), 7).unwrap();
        let mut body = frame[4..].to_vec();
        body[0] ^= 0x01;
        let nonces = Mutex::new(NonceWindow::new());
        assert!(open_frame(&key, &body, &nonces).is_err());
        assert!(open_frame(&key, b"short", &Mutex::new(NonceWindow::new())).is_err());
    }

    #[test]
    fn matching_control_secret_seals_and_opens() {
        let key = load_writer_key(&fixture_secret()).unwrap();
        let frame = seal(&key, &sample_op(), 4).unwrap();
        let again = seal(&key, &sample_op(), 4).unwrap();
        let (op, actor, _, request_id) =
            open_frame(&key, &frame[4..], &Mutex::new(NonceWindow::new())).unwrap();
        let (_, _, _, other) =
            open_frame(&key, &again[4..], &Mutex::new(NonceWindow::new())).unwrap();
        assert_eq!(actor, 4);
        assert_ne!(
            request_id, other,
            "two attempts must not share a request id"
        );
        let reused = seal_with_request(
            &key,
            &sample_op(),
            4,
            now_ms().saturating_add(60_000),
            &request_id,
        )
        .unwrap();
        let (_, _, _, replay) =
            open_frame(&key, &reused[4..], &Mutex::new(NonceWindow::new())).unwrap();
        assert_eq!(replay, request_id);
        assert!(matches!(op, crate::db::ControlOp::AbortUpgrade { id } if id == "1"));
    }

    fn resign_control_body(key: &[u8], wire: &serde_json::Value) -> Vec<u8> {
        let json = serde_json::to_vec(wire).unwrap();
        let mut body = mac_hex(key, &json).into_bytes();
        body.extend_from_slice(&json);
        body
    }

    #[test]
    fn previous_format_control_frame_is_accepted() {
        let key = load_writer_key(&fixture_secret()).unwrap();
        let frame = seal(&key, &sample_op(), 7).unwrap();
        let mut wire: serde_json::Value = serde_json::from_slice(&frame[4 + MAC_HEX..]).unwrap();
        let expected_request_id = wire["request_id"].as_str().unwrap().to_owned();
        let expected_expiry = wire["expires_ms"].as_i64().unwrap();
        let fields = wire.as_object_mut().unwrap();
        fields.remove("direction");
        fields.remove("route");
        let body = resign_control_body(&key, &wire);
        assert!(
            crate::read_link::open_read(&key, &body, &Mutex::new(NonceWindow::new())).is_err(),
            "legacy control bodies must not open on the read link"
        );
        let nonces = Mutex::new(NonceWindow::new());
        let (op, actor, expiry, request_id) = open_frame(&key, &body, &nonces).unwrap();
        assert!(matches!(op, crate::db::ControlOp::AbortUpgrade { id } if id == "1"));
        assert_eq!(actor, 7);
        assert_eq!(expiry, expected_expiry);
        assert_eq!(request_id, expected_request_id);
        assert!(
            open_frame(&key, &body, &nonces).is_err(),
            "legacy nonce replay"
        );
    }

    #[test]
    fn control_frame_rejects_partial_or_wrong_bindings() {
        let key = load_writer_key(&fixture_secret()).unwrap();
        let frame = seal(&key, &sample_op(), 7).unwrap();
        let original: serde_json::Value = serde_json::from_slice(&frame[4 + MAC_HEX..]).unwrap();
        for (field, value, expected_error) in [
            ("direction", None, "write failed: direction binding"),
            ("route", None, "write failed: route binding"),
            (
                "direction",
                Some("api-container-read"),
                "write failed: direction binding",
            ),
            (
                "route",
                Some("/private/container-use"),
                "write failed: route binding",
            ),
            ("direction", Some(""), "write failed: direction binding"),
            ("route", Some(""), "write failed: route binding"),
        ] {
            let mut wire = original.clone();
            if let Some(value) = value {
                wire[field] = value.into();
            } else {
                wire.as_object_mut().unwrap().remove(field);
            }
            let body = resign_control_body(&key, &wire);
            let error = open_frame(&key, &body, &Mutex::new(NonceWindow::new())).unwrap_err();
            assert_eq!(
                error.to_string(),
                expected_error,
                "field {field}, value {value:?}"
            );
        }
    }

    #[test]
    fn control_frame_rejects_null_bindings() {
        let key = load_writer_key(&fixture_secret()).unwrap();
        let frame = seal(&key, &sample_op(), 7).unwrap();
        let mut wire: serde_json::Value = serde_json::from_slice(&frame[4 + MAC_HEX..]).unwrap();
        wire["direction"] = serde_json::Value::Null;
        wire["route"] = serde_json::Value::Null;
        let body = resign_control_body(&key, &wire);
        assert!(open_frame(&key, &body, &Mutex::new(NonceWindow::new())).is_err());
    }

    #[test]
    fn mismatched_control_secret_is_rejected() {
        let left = load_writer_key(&fixture_secret()).unwrap();
        let right = load_writer_key(&"y".repeat(32)).unwrap();
        let frame = seal(&left, &sample_op(), 0).unwrap();
        assert!(open_frame(&right, &frame[4..], &Mutex::new(NonceWindow::new())).is_err());
        let text = load_writer_key("short").unwrap_err().to_string();
        assert!(text.contains("JMODGUARD_CONTROL_SECRET"));
        assert!(!text.contains("short"));
        assert!(!text.contains('/'));
    }

    #[test]
    fn different_database_tokens_still_authenticate_when_the_secret_matches() {
        let secret = fixture_secret();
        let token_a = "token-a-not-used-as-the-control-key";
        let token_b = "token-b-not-used-as-the-control-key";
        let left = load_writer_key(&secret).unwrap();
        let right = load_writer_key(&secret).unwrap();
        assert_ne!(left.as_slice(), token_a.as_bytes());
        assert_ne!(right.as_slice(), token_b.as_bytes());
        let frame = seal(&left, &sample_op(), 0).unwrap();
        let (op, actor, _, _) =
            open_frame(&right, &frame[4..], &Mutex::new(NonceWindow::new())).unwrap();
        assert_eq!(actor, 0);
        assert!(matches!(op, crate::db::ControlOp::AbortUpgrade { .. }));
        assert!(
            open_frame(
                token_a.as_bytes(),
                &frame[4..],
                &Mutex::new(NonceWindow::new())
            )
            .is_err()
        );
        assert!(
            open_frame(
                token_b.as_bytes(),
                &frame[4..],
                &Mutex::new(NonceWindow::new())
            )
            .is_err()
        );
    }
}
