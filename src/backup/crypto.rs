//! Streaming archive envelope, optional PBKDF2 + AES-256-GCM chunk encryption,
//! running SHA-256 hashing, and strict RFC 4648 base64 for BLOB values.

use anyhow::{Context, Result, bail, ensure};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::digest::{Context as DigestContext, SHA256};
use ring::pbkdf2;
use ring::rand::{SystemRandom, generate as random_generate};
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::num::NonZeroU32;
use std::path::Path;

pub const ARCHIVE_MAGIC: &[u8; 8] = b"JMGBAK01";
pub const ARCHIVE_FORMAT_VERSION: u8 = 1;
pub const ENCRYPTION_NONE: u8 = 0;
pub const ENCRYPTION_AES256_GCM: u8 = 1;
pub const HEADER_LEN: usize = 12;
pub const SALT_LEN: usize = 16;
pub const NONCE_LEN: usize = 12;
pub const TAG_LEN: usize = 16;
pub const DEFAULT_PBKDF2_ITERATIONS: u32 = 200_000;
pub const MIN_PBKDF2_ITERATIONS: u32 = 10_000;
pub const MAX_PBKDF2_ITERATIONS: u32 = 2_000_000;
pub const CRYPTO_CHUNK_BYTES: usize = 64 * 1024;
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

pub const TAG_HEADER: u8 = 0x01;
pub const TAG_DB_SCHEMA: u8 = 0x02;
pub const TAG_DB_ROW_BATCH: u8 = 0x03;
pub const TAG_DB_SEQUENCES: u8 = 0x04;
pub const TAG_DB_PART_END: u8 = 0x05;
pub const TAG_EVIDENCE_META: u8 = 0x06;
pub const TAG_EVIDENCE_CHUNK: u8 = 0x07;
pub const TAG_EVIDENCE_END: u8 = 0x08;
pub const TAG_MANIFEST_FOOTER: u8 = 0x09;

pub fn sha256_hex(bytes: &[u8]) -> String {
    digest_to_hex(ring::digest::digest(&SHA256, bytes))
}

pub fn digest_to_hex(digest: ring::digest::Digest) -> String {
    let mut out = String::with_capacity(64);
    for byte in digest.as_ref() {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub fn sha256_file_hex(path: &Path) -> Result<(String, u64)> {
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("failed to open archive {}", path.display()))?;
    let mut ctx = DigestContext::new(&SHA256);
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((digest_to_hex(ctx.finish()), total))
}

/// Inspect the 12-byte archive envelope header without decrypting or reading the whole file.
pub fn peek_archive_encryption(path: &Path) -> Result<bool> {
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("failed to open archive {}", path.display()))?;
    let mut header = [0u8; HEADER_LEN];
    file.read_exact(&mut header)
        .context("archive is truncated or not a jModGuard backup")?;
    ensure!(
        &header[0..8] == ARCHIVE_MAGIC,
        "file is not a jModGuard backup archive (invalid magic header)"
    );
    ensure!(
        header[8] == ARCHIVE_FORMAT_VERSION,
        "unsupported backup archive format version {}",
        header[8]
    );
    match header[9] {
        ENCRYPTION_NONE => Ok(false),
        ENCRYPTION_AES256_GCM => Ok(true),
        mode => bail!("unsupported backup archive encryption mode {mode}"),
    }
}

fn derive_key(password: &[u8], salt: &[u8; SALT_LEN], iterations: u32) -> Result<LessSafeKey> {
    ensure!(!password.is_empty(), "archive password cannot be empty");
    let iters = NonZeroU32::new(iterations).context("invalid KDF iteration count")?;
    let mut raw = [0u8; 32];
    pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, iters, salt, password, &mut raw);
    let unbound = UnboundKey::new(&AES_256_GCM, &raw)
        .map_err(|_| anyhow::anyhow!("failed to initialize AES-256-GCM key"))?;
    // Scrub raw key material from the stack before returning.
    raw.fill(0);
    Ok(LessSafeKey::new(unbound))
}

fn chunk_nonce(base: &[u8; NONCE_LEN], index: u64) -> Nonce {
    let mut out = *base;
    let idx = index.to_be_bytes();
    for i in 0..8 {
        out[4 + i] ^= idx[i];
    }
    Nonce::assume_unique_for_key(out)
}

fn chunk_aad(header: &[u8; HEADER_LEN], index: u64, is_final: bool) -> [u8; HEADER_LEN + 9] {
    let mut aad = [0u8; HEADER_LEN + 9];
    aad[..HEADER_LEN].copy_from_slice(header);
    aad[HEADER_LEN..HEADER_LEN + 8].copy_from_slice(&index.to_be_bytes());
    aad[HEADER_LEN + 8] = u8::from(is_final);
    aad
}

enum CipherWriter<W: Write> {
    Plain(W),
    Encrypted {
        inner: W,
        header: [u8; HEADER_LEN],
        key: Box<LessSafeKey>,
        base_nonce: [u8; NONCE_LEN],
        chunk_index: u64,
        buf: Vec<u8>,
    },
}

impl<W: Write> CipherWriter<W> {
    fn write_all_inner(&mut self, mut data: &[u8]) -> Result<()> {
        match self {
            Self::Plain(w) => {
                w.write_all(data)?;
                Ok(())
            }
            Self::Encrypted {
                inner,
                header,
                key,
                base_nonce,
                chunk_index,
                buf,
            } => {
                while !data.is_empty() {
                    let take = (CRYPTO_CHUNK_BYTES - buf.len()).min(data.len());
                    buf.extend_from_slice(&data[..take]);
                    data = &data[take..];
                    if buf.len() == CRYPTO_CHUNK_BYTES {
                        flush_encrypted_chunk(
                            inner,
                            header,
                            key,
                            base_nonce,
                            chunk_index,
                            buf,
                            false,
                        )?;
                    }
                }
                Ok(())
            }
        }
    }

    fn finish(self) -> Result<W> {
        match self {
            Self::Plain(mut w) => {
                w.flush()?;
                Ok(w)
            }
            Self::Encrypted {
                mut inner,
                header,
                key,
                base_nonce,
                mut chunk_index,
                mut buf,
            } => {
                if !buf.is_empty() {
                    flush_encrypted_chunk(
                        &mut inner,
                        &header,
                        &key,
                        &base_nonce,
                        &mut chunk_index,
                        &mut buf,
                        false,
                    )?;
                }
                // Write authenticated empty final chunk so truncation is detected.
                flush_encrypted_chunk(
                    &mut inner,
                    &header,
                    &key,
                    &base_nonce,
                    &mut chunk_index,
                    &mut buf,
                    true,
                )?;
                inner.flush()?;
                Ok(inner)
            }
        }
    }
}

fn flush_encrypted_chunk<W: Write>(
    inner: &mut W,
    header: &[u8; HEADER_LEN],
    key: &LessSafeKey,
    base_nonce: &[u8; NONCE_LEN],
    chunk_index: &mut u64,
    buf: &mut Vec<u8>,
    is_final: bool,
) -> Result<()> {
    let plain_len = u32::try_from(buf.len()).context("chunk length overflow")?;
    let nonce = chunk_nonce(base_nonce, *chunk_index);
    let aad = chunk_aad(header, *chunk_index, is_final);
    key.seal_in_place_append_tag(nonce, Aad::from(&aad), buf)
        .map_err(|_| anyhow::anyhow!("archive encryption failed"))?;
    inner.write_all(&plain_len.to_be_bytes())?;
    inner.write_all(buf)?;
    buf.clear();
    *chunk_index = chunk_index
        .checked_add(1)
        .context("archive chunk counter overflow")?;
    Ok(())
}

/// Streaming framed archive writer that tracks whole-content SHA-256 and
/// optionally encrypts all frames with AES-256-GCM.
pub struct ArchiveFrameWriter<W: Write> {
    sink: CipherWriter<W>,
    content_hash: DigestContext,
    content_bytes: u64,
    encrypted: bool,
}

impl<W: Write> ArchiveFrameWriter<W> {
    pub fn new(mut inner: W, password: Option<&str>) -> Result<Self> {
        let encrypted = password.is_some_and(|p| !p.is_empty());
        let mut header = [0u8; HEADER_LEN];
        header[0..8].copy_from_slice(ARCHIVE_MAGIC);
        header[8] = ARCHIVE_FORMAT_VERSION;
        header[9] = if encrypted {
            ENCRYPTION_AES256_GCM
        } else {
            ENCRYPTION_NONE
        };
        inner.write_all(&header)?;

        let sink = if let Some(pass) = password.filter(|p| !p.is_empty()) {
            let rng = SystemRandom::new();
            let salt: [u8; SALT_LEN] = random_generate(&rng)
                .map_err(|_| anyhow::anyhow!("random generator failed"))?
                .expose();
            let base_nonce: [u8; NONCE_LEN] = random_generate(&rng)
                .map_err(|_| anyhow::anyhow!("random generator failed"))?
                .expose();
            let iterations = DEFAULT_PBKDF2_ITERATIONS;
            let key = derive_key(pass.as_bytes(), &salt, iterations)?;
            inner.write_all(&salt)?;
            inner.write_all(&iterations.to_be_bytes())?;
            inner.write_all(&base_nonce)?;
            CipherWriter::Encrypted {
                inner,
                header,
                key: Box::new(key),
                base_nonce,
                chunk_index: 0,
                buf: Vec::with_capacity(CRYPTO_CHUNK_BYTES + TAG_LEN),
            }
        } else {
            CipherWriter::Plain(inner)
        };

        Ok(Self {
            sink,
            content_hash: DigestContext::new(&SHA256),
            content_bytes: 0,
            encrypted,
        })
    }

    pub fn is_encrypted(&self) -> bool {
        self.encrypted
    }

    /// Write one framed record. All records except the final `TAG_MANIFEST_FOOTER`
    /// update the running `content_sha256`.
    pub fn write_frame(&mut self, tag: u8, payload: &[u8], hash_into_content: bool) -> Result<()> {
        ensure!(
            payload.len() <= MAX_FRAME_BYTES,
            "archive frame size {} exceeds limit {}",
            payload.len(),
            MAX_FRAME_BYTES
        );
        let len_be = (payload.len() as u32).to_be_bytes();
        let prefix = [tag, len_be[0], len_be[1], len_be[2], len_be[3]];
        if hash_into_content {
            self.content_hash.update(&prefix);
            self.content_hash.update(payload);
            self.content_bytes = self
                .content_bytes
                .saturating_add(5)
                .saturating_add(payload.len() as u64);
        }
        self.sink.write_all_inner(&prefix)?;
        self.sink.write_all_inner(payload)?;
        Ok(())
    }

    pub fn write_json_frame<T: serde::Serialize>(
        &mut self,
        tag: u8,
        value: &T,
        hash_into_content: bool,
    ) -> Result<Vec<u8>> {
        let bytes = serde_json::to_vec(value)?;
        self.write_frame(tag, &bytes, hash_into_content)?;
        Ok(bytes)
    }

    pub fn current_content_sha256(&self) -> String {
        digest_to_hex(self.content_hash.clone().finish())
    }

    pub fn finish(self) -> Result<W> {
        self.sink.finish()
    }
}

enum CipherReader<R: Read> {
    Plain(R),
    Encrypted {
        inner: R,
        header: [u8; HEADER_LEN],
        key: Box<LessSafeKey>,
        base_nonce: [u8; NONCE_LEN],
        chunk_index: u64,
        buf: Vec<u8>,
        pos: usize,
        eof: bool,
    },
}

impl<R: Read> CipherReader<R> {
    fn read_more(&mut self) -> Result<usize> {
        let Self::Encrypted {
            inner,
            header,
            key,
            base_nonce,
            chunk_index,
            buf,
            pos,
            eof,
        } = self
        else {
            unreachable!();
        };
        if *eof {
            return Ok(0);
        }
        let mut len_bytes = [0u8; 4];
        inner
            .read_exact(&mut len_bytes)
            .context("encrypted backup archive is truncated")?;
        let plain_len = u32::from_be_bytes(len_bytes) as usize;
        ensure!(
            plain_len <= CRYPTO_CHUNK_BYTES,
            "encrypted archive chunk size {plain_len} exceeds limit"
        );
        let is_final = plain_len == 0;
        let mut cipher = vec![0u8; plain_len + TAG_LEN];
        inner
            .read_exact(&mut cipher)
            .context("encrypted backup archive chunk is truncated")?;
        let nonce = chunk_nonce(base_nonce, *chunk_index);
        let aad = chunk_aad(header, *chunk_index, is_final);
        let plain = key
            .open_in_place(nonce, Aad::from(&aad), &mut cipher)
            .map_err(|_| {
                anyhow::anyhow!(
                    "failed to decrypt backup archive (wrong password or corrupted data)"
                )
            })?;
        *chunk_index = chunk_index
            .checked_add(1)
            .context("archive chunk counter overflow")?;
        buf.clear();
        buf.extend_from_slice(plain);
        *pos = 0;
        if is_final {
            *eof = true;
            // Ensure no trailing unauthenticated garbage follows EOF chunk.
            let mut trailing = [0u8; 1];
            ensure!(
                inner.read(&mut trailing)? == 0,
                "unexpected trailing bytes after encrypted archive end"
            );
            return Ok(0);
        }
        Ok(buf.len())
    }

    fn read_exact_or_eof(&mut self, out: &mut [u8]) -> Result<bool> {
        match self {
            Self::Plain(r) => {
                let mut filled = 0;
                while filled < out.len() {
                    let n = r.read(&mut out[filled..])?;
                    if n == 0 {
                        if filled == 0 {
                            return Ok(false);
                        }
                        bail!("backup archive is truncated");
                    }
                    filled += n;
                }
                Ok(true)
            }
            Self::Encrypted { .. } => {
                let mut filled = 0;
                while filled < out.len() {
                    let avail = match self {
                        Self::Encrypted { buf, pos, .. } => buf.len().saturating_sub(*pos),
                        _ => unreachable!(),
                    };
                    if avail == 0 {
                        let got = self.read_more()?;
                        if got == 0 {
                            if filled == 0 {
                                return Ok(false);
                            }
                            bail!("encrypted backup archive is truncated");
                        }
                    }
                    if let Self::Encrypted { buf, pos, .. } = self {
                        let take = (buf.len() - *pos).min(out.len() - filled);
                        out[filled..filled + take].copy_from_slice(&buf[*pos..*pos + take]);
                        *pos += take;
                        filled += take;
                    }
                }
                Ok(true)
            }
        }
    }
}

/// Streaming framed archive reader with optional AES-256-GCM decryption and
/// running SHA-256 verification.
pub struct ArchiveFrameReader<R: Read> {
    source: CipherReader<R>,
    content_hash: DigestContext,
    encrypted: bool,
}

impl<R: Read> ArchiveFrameReader<R> {
    pub fn open(mut inner: R, password: Option<&str>) -> Result<Self> {
        let mut header = [0u8; HEADER_LEN];
        inner
            .read_exact(&mut header)
            .context("archive is truncated or not a jModGuard backup")?;
        ensure!(
            &header[0..8] == ARCHIVE_MAGIC,
            "file is not a jModGuard backup archive (invalid magic header)"
        );
        ensure!(
            header[8] == ARCHIVE_FORMAT_VERSION,
            "unsupported backup archive format version {}",
            header[8]
        );
        let (source, encrypted) = match header[9] {
            ENCRYPTION_NONE => (CipherReader::Plain(inner), false),
            ENCRYPTION_AES256_GCM => {
                let pass = password
                    .filter(|p| !p.is_empty())
                    .context("archive is encrypted; password is required")?;
                let mut salt_buf = Vec::with_capacity(SALT_LEN);
                inner
                    .by_ref()
                    .take(SALT_LEN as u64)
                    .read_to_end(&mut salt_buf)
                    .context("encrypted archive header is truncated")?;
                let salt: [u8; SALT_LEN] = salt_buf
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("encrypted archive header is truncated"))?;
                let mut iter_bytes = [0u8; 4];
                let mut base_nonce = [0u8; NONCE_LEN];
                inner
                    .read_exact(&mut iter_bytes)
                    .context("encrypted archive header is truncated")?;
                inner
                    .read_exact(&mut base_nonce)
                    .context("encrypted archive header is truncated")?;
                let iterations = u32::from_be_bytes(iter_bytes);
                ensure!(
                    (MIN_PBKDF2_ITERATIONS..=MAX_PBKDF2_ITERATIONS).contains(&iterations),
                    "unsupported archive KDF iteration count {iterations}"
                );
                let key = derive_key(pass.as_bytes(), &salt, iterations)?;
                (
                    CipherReader::Encrypted {
                        inner,
                        header,
                        key: Box::new(key),
                        base_nonce,
                        chunk_index: 0,
                        buf: Vec::new(),
                        pos: 0,
                        eof: false,
                    },
                    true,
                )
            }
            mode => bail!("unsupported backup archive encryption mode {mode}"),
        };
        Ok(Self {
            source,
            content_hash: DigestContext::new(&SHA256),
            encrypted,
        })
    }

    pub fn is_encrypted(&self) -> bool {
        self.encrypted
    }

    /// Read the next frame `(tag, payload)`, or `None` at clean EOF.
    /// Every frame except `TAG_MANIFEST_FOOTER` is hashed into `content_sha256`.
    pub fn next_frame(&mut self) -> Result<Option<(u8, Vec<u8>)>> {
        let mut prefix = [0u8; 5];
        if !self.source.read_exact_or_eof(&mut prefix)? {
            return Ok(None);
        }
        let tag = prefix[0];
        let len = u32::from_be_bytes([prefix[1], prefix[2], prefix[3], prefix[4]]) as usize;
        ensure!(
            len <= MAX_FRAME_BYTES,
            "archive frame size {len} exceeds maximum allowed {MAX_FRAME_BYTES}"
        );
        let mut payload = vec![0u8; len];
        if len > 0 {
            ensure!(
                self.source.read_exact_or_eof(&mut payload)?,
                "archive frame payload is truncated"
            );
        }
        if tag != TAG_MANIFEST_FOOTER {
            self.content_hash.update(&prefix);
            self.content_hash.update(&payload);
        }
        Ok(Some((tag, payload)))
    }

    pub fn current_content_sha256(&self) -> String {
        digest_to_hex(self.content_hash.clone().finish())
    }
}

// ---------------------------------------------------------------------------
// Minimal strict RFC 4648 base64 for BLOB values & chunked transfer
// ---------------------------------------------------------------------------

const B64_ENC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_ENC[((triple >> 18) & 0x3f) as usize] as char);
        out.push(B64_ENC[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_ENC[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_ENC[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn b64_val(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

pub fn base64_decode(input: &str) -> Result<Vec<u8>> {
    let bytes = input.as_bytes();
    ensure!(bytes.len().is_multiple_of(4), "invalid base64 length");
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let (chunks, _) = bytes.as_chunks::<4>();
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = (idx + 1) * 4 == bytes.len();
        let a = b64_val(chunk[0]).context("invalid base64 character")?;
        let b = b64_val(chunk[1]).context("invalid base64 character")?;
        let pad2 = chunk[2] == b'=';
        let pad3 = chunk[3] == b'=';
        if pad2 && !pad3 {
            bail!("invalid base64 padding");
        }
        if (pad2 || pad3) && !is_last {
            bail!("unexpected base64 padding before end");
        }
        let c = if pad2 {
            0
        } else {
            b64_val(chunk[2]).context("invalid base64 character")?
        };
        let d = if pad3 {
            0
        } else {
            b64_val(chunk[3]).context("invalid base64 character")?
        };
        let triple =
            (u32::from(a) << 18) | (u32::from(b) << 12) | (u32::from(c) << 6) | u32::from(d);
        out.push(((triple >> 16) & 0xff) as u8);
        if !pad2 {
            out.push(((triple >> 8) & 0xff) as u8);
        }
        if !pad3 {
            out.push((triple & 0xff) as u8);
        }
    }
    Ok(out)
}
