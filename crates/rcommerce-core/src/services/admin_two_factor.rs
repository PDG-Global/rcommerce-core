// Copyright (C) 2026 PDG Global Limited (Hong Kong)
// SPDX-License-Identifier: AGPL-3.0-or-later
//
// This file is part of rCommerce.
//
// rCommerce is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published
// by the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// rCommerce is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with rCommerce.  If not, see <https://www.gnu.org/licenses/>.

//! Two-factor sign-in for admin accounts: TOTP authenticator apps plus
//! single-use recovery codes (migration 032).
//!
//! - **TOTP** (RFC 6238): HMAC-SHA1, 30-second steps, 6 digits. A code is
//!   accepted for the current step and one step either side (clock drift).
//!   Codes are compared in constant time, and every accepted code records its
//!   time step (`admin_two_factor.last_used_step`): a code for that step or
//!   any earlier one is refused, so an observed code cannot be replayed. The
//!   step is recorded by one conditional UPDATE, so two requests racing with
//!   the same code cannot both succeed.
//! - **Secrets at rest** are sealed with AES-256-GCM under the server key
//!   `admin.totp_key` ([`TotpKey`]), a fresh random 96-bit nonce per seal,
//!   stored as `version || nonce || ciphertext || tag`. The customer id is the
//!   associated data, so a sealed secret copied onto another account's row
//!   does not open. Without the key, enrolment and code checks are refused.
//! - **Recovery codes**: ten per enrolment, 10 base32 characters each (50
//!   random bits, shown as `XXXXX-XXXXX`), returned once. Only
//!   SHA-256(customer id || normalised code) is stored, and a code is spent by
//!   one conditional UPDATE, so it works exactly once.
//!
//! Enrolment is two-step: [`begin_enrolment`] stores an unconfirmed secret
//! (replacing any earlier unconfirmed one), and [`confirm_enrolment`] proves
//! the authenticator holds it. A confirmed enrolment can only be removed by an
//! operator ([`reset`], `rcommerce admin reset-2fa`).

use chrono::{DateTime, Utc};
use ring::aead;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::{Error, Result};

/// TOTP time step (seconds)
pub const STEP_SECONDS: i64 = 30;
/// Digits in a TOTP code
pub const DIGITS: u32 = 6;
/// Steps either side of the current one that are still accepted
pub const ALLOWED_DRIFT_STEPS: i64 = 1;
/// Random bytes in a new authenticator secret (160 bits, RFC 4226's
/// recommendation for HMAC-SHA1)
pub const SECRET_BYTES: usize = 20;
/// Recovery codes issued per enrolment
pub const RECOVERY_CODE_COUNT: usize = 10;
/// Characters in a recovery code (without the separator)
pub const RECOVERY_CODE_CHARS: usize = 10;
/// Default `issuer` of the otpauth URI when no store name is configured
pub const DEFAULT_ISSUER: &str = "rCommerce";

/// RFC 4648 base32 alphabet (authenticator secrets and recovery codes)
const BASE32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
/// First byte of a sealed secret: the format (AES-256-GCM, 12-byte nonce)
const SEALED_VERSION: u8 = 1;
const NONCE_BYTES: usize = 12;

// ---------------------------------------------------------------------------
// TOTP
// ---------------------------------------------------------------------------

/// The TOTP time step containing `at`
pub fn time_step(at: DateTime<Utc>) -> i64 {
    at.timestamp().div_euclid(STEP_SECONDS)
}

/// HOTP (RFC 4226) with HMAC-SHA1: the `digits`-digit value for `counter`
pub fn hotp(secret: &[u8], counter: u64, digits: u32) -> u32 {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, secret);
    let tag = ring::hmac::sign(&key, &counter.to_be_bytes());
    let mac = tag.as_ref();
    // Dynamic truncation
    let offset = (mac[mac.len() - 1] & 0x0f) as usize;
    let binary = (u32::from(mac[offset] & 0x7f) << 24)
        | (u32::from(mac[offset + 1]) << 16)
        | (u32::from(mac[offset + 2]) << 8)
        | u32::from(mac[offset + 3]);
    binary % 10u32.pow(digits)
}

/// The 6-digit TOTP code of `secret` for time step `step`
pub fn totp_code(secret: &[u8], step: i64) -> String {
    format!(
        "{:0width$}",
        hotp(secret, step as u64, DIGITS),
        width = DIGITS as usize
    )
}

/// Whether `code` has the shape of a TOTP code (exactly 6 ASCII digits)
pub fn is_totp_shaped(code: &str) -> bool {
    code.len() == DIGITS as usize && code.bytes().all(|b| b.is_ascii_digit())
}

/// The time step `code` belongs to, if it is valid for `now_step` ± 1 and
/// later than `last_used_step` (replay protection). Every candidate is
/// computed and compared in constant time; the latest match wins.
pub fn matching_step(
    secret: &[u8],
    code: &str,
    now_step: i64,
    last_used_step: Option<i64>,
) -> Option<i64> {
    let code = code.trim();
    if !is_totp_shaped(code) {
        return None;
    }
    let mut matched = None;
    for step in (now_step - ALLOWED_DRIFT_STEPS)..=(now_step + ALLOWED_DRIFT_STEPS) {
        let candidate = totp_code(secret, step);
        let equal: bool = candidate.as_bytes().ct_eq(code.as_bytes()).into();
        if equal && last_used_step.is_none_or(|last| step > last) {
            matched = Some(step);
        }
    }
    matched
}

/// A fresh random authenticator secret
pub fn generate_secret() -> [u8; SECRET_BYTES] {
    rand::random()
}

/// Base32 (RFC 4648, no padding): the form authenticator apps take
pub fn encode_secret(secret: &[u8]) -> String {
    data_encoding::BASE32_NOPAD.encode(secret)
}

/// Decode a base32 secret as authenticator apps show it (case, spaces and
/// padding tolerated)
pub fn decode_secret(encoded: &str) -> Option<Vec<u8>> {
    let canonical: String = encoded
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '=')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    data_encoding::BASE32_NOPAD
        .decode(canonical.as_bytes())
        .ok()
}

/// Percent-encode everything but RFC 3986 unreserved characters
fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The `otpauth://` URI authenticator apps scan (Key URI Format): label
/// `issuer:account`, with the parameters spelled out even where they are the
/// defaults.
pub fn otpauth_uri(issuer: &str, account: &str, secret: &[u8]) -> String {
    let issuer = percent_encode(issuer);
    format!(
        "otpauth://totp/{issuer}:{account}?secret={secret}&issuer={issuer}\
         &algorithm=SHA1&digits={DIGITS}&period={STEP_SECONDS}",
        account = percent_encode(account),
        secret = encode_secret(secret),
    )
}

// ---------------------------------------------------------------------------
// Secrets at rest
// ---------------------------------------------------------------------------

/// The server key sealing TOTP secrets (`admin.totp_key`, 32 bytes). Its
/// `Debug` never shows the key.
#[derive(Clone)]
pub struct TotpKey([u8; 32]);

impl std::fmt::Debug for TotpKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TotpKey([redacted])")
    }
}

impl TotpKey {
    /// Decode a base64 (standard alphabet, padding optional) 32-byte key.
    /// The error never repeats the input.
    pub fn from_base64(value: &str) -> std::result::Result<Self, String> {
        use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
        use base64::Engine as _;
        let value = value.trim();
        let bytes = STANDARD
            .decode(value)
            .or_else(|_| STANDARD_NO_PAD.decode(value))
            .map_err(|_| "is not valid base64".to_string())?;
        let key: [u8; 32] = bytes
            .try_into()
            .map_err(|b: Vec<u8>| format!("must decode to 32 bytes, not {}", b.len()))?;
        Ok(Self(key))
    }

    fn aead_key(&self) -> aead::LessSafeKey {
        let unbound = aead::UnboundKey::new(&aead::AES_256_GCM, &self.0)
            .expect("a 32-byte key is a valid AES-256 key");
        aead::LessSafeKey::new(unbound)
    }

    /// Seal `secret` for `customer_id`: `version || nonce || ciphertext || tag`
    pub fn seal(&self, customer_id: Uuid, secret: &[u8]) -> Vec<u8> {
        let nonce_bytes: [u8; NONCE_BYTES] = rand::random();
        let mut in_out = secret.to_vec();
        self.aead_key()
            .seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key(nonce_bytes),
                aead::Aad::from(customer_id.as_bytes()),
                &mut in_out,
            )
            .expect("AES-GCM sealing of a short secret cannot fail");
        let mut sealed = Vec::with_capacity(1 + NONCE_BYTES + in_out.len());
        sealed.push(SEALED_VERSION);
        sealed.extend_from_slice(&nonce_bytes);
        sealed.extend_from_slice(&in_out);
        sealed
    }

    /// Open a value sealed by [`TotpKey::seal`] for the same customer. A wrong
    /// key, another customer's row or any tampering fails.
    pub fn open(&self, customer_id: Uuid, sealed: &[u8]) -> Result<Vec<u8>> {
        let fail =
            || Error::internal("stored two-factor secret cannot be opened with admin.totp_key");
        if sealed.len() < 1 + NONCE_BYTES + aead::AES_256_GCM.tag_len()
            || sealed[0] != SEALED_VERSION
        {
            return Err(fail());
        }
        let nonce: [u8; NONCE_BYTES] = sealed[1..1 + NONCE_BYTES].try_into().map_err(|_| fail())?;
        let mut in_out = sealed[1 + NONCE_BYTES..].to_vec();
        let plain = self
            .aead_key()
            .open_in_place(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(customer_id.as_bytes()),
                &mut in_out,
            )
            .map_err(|_| fail())?;
        Ok(plain.to_vec())
    }
}

// ---------------------------------------------------------------------------
// Recovery codes
// ---------------------------------------------------------------------------

/// A fresh recovery code, `XXXXX-XXXXX` from the base32 alphabet
pub fn generate_recovery_code() -> String {
    let bytes: [u8; RECOVERY_CODE_CHARS] = rand::random();
    let chars: String = bytes
        .iter()
        // 256 is a multiple of 32: masking keeps every character equally likely
        .map(|b| BASE32_ALPHABET[usize::from(b & 31)] as char)
        .collect();
    format!(
        "{}-{}",
        &chars[..RECOVERY_CODE_CHARS / 2],
        &chars[RECOVERY_CODE_CHARS / 2..]
    )
}

/// A typed recovery code in canonical form (separators and spaces dropped,
/// uppercased), or None if it cannot be one
pub fn normalize_recovery_code(code: &str) -> Option<String> {
    let canonical: String = code
        .chars()
        .filter(|c| !matches!(c, '-' | ' ' | '\t'))
        .map(|c| c.to_ascii_uppercase())
        .collect();
    (canonical.len() == RECOVERY_CODE_CHARS
        && canonical.bytes().all(|b| BASE32_ALPHABET.contains(&b)))
    .then_some(canonical)
}

/// What is stored for a recovery code: SHA-256(customer id || canonical code)
pub fn hash_recovery_code(customer_id: Uuid, canonical: &str) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(customer_id.as_bytes());
    hasher.update(canonical.as_bytes());
    hasher.finalize().to_vec()
}

// ---------------------------------------------------------------------------
// Storage
// ---------------------------------------------------------------------------

/// Where an account stands with two-factor sign-in
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TwoFactorStatus {
    /// Nothing enrolled
    None,
    /// Enrolment started but not confirmed: sign-in does not ask for a code
    Unconfirmed,
    /// Confirmed: sign-in asks for a code
    Confirmed,
}

impl TwoFactorStatus {
    pub fn is_confirmed(self) -> bool {
        self == TwoFactorStatus::Confirmed
    }
}

/// The account's two-factor status
pub async fn status(pool: &PgPool, customer_id: Uuid) -> Result<TwoFactorStatus> {
    let confirmed: Option<bool> = sqlx::query_scalar(
        "SELECT confirmed_at IS NOT NULL FROM admin_two_factor WHERE customer_id = $1",
    )
    .bind(customer_id)
    .fetch_optional(pool)
    .await?;
    Ok(match confirmed {
        None => TwoFactorStatus::None,
        Some(false) => TwoFactorStatus::Unconfirmed,
        Some(true) => TwoFactorStatus::Confirmed,
    })
}

/// Start (or restart) enrolment: store a new unconfirmed secret, replacing an
/// earlier unconfirmed one, and return it. None: a confirmed enrolment exists
/// (it is only removed by [`reset`]).
pub async fn begin_enrolment(
    pool: &PgPool,
    key: &TotpKey,
    customer_id: Uuid,
) -> Result<Option<[u8; SECRET_BYTES]>> {
    let secret = generate_secret();
    let sealed = key.seal(customer_id, &secret);
    let stored = sqlx::query(
        "INSERT INTO admin_two_factor (customer_id, secret_sealed, enrolled_at) \
         VALUES ($1, $2, NOW()) \
         ON CONFLICT (customer_id) DO UPDATE \
             SET secret_sealed = EXCLUDED.secret_sealed, enrolled_at = NOW(), \
                 last_used_step = NULL \
             WHERE admin_two_factor.confirmed_at IS NULL",
    )
    .bind(customer_id)
    .bind(sealed)
    .execute(pool)
    .await?;
    Ok((stored.rows_affected() == 1).then_some(secret))
}

/// Outcome of [`confirm_enrolment`]
#[derive(Debug, PartialEq, Eq)]
pub enum ConfirmOutcome {
    /// No unconfirmed enrolment (never started, or already confirmed)
    NothingToConfirm,
    /// The code does not match the unconfirmed secret
    WrongCode,
    /// Confirmed; the recovery codes, to be shown exactly once
    Confirmed { recovery_codes: Vec<String> },
}

/// Confirm the unconfirmed enrolment with a code from the authenticator.
/// Inside `tx`: marks it confirmed (recording the code's step, so the same
/// code cannot then sign in) and replaces the recovery codes.
pub async fn confirm_enrolment(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    key: &TotpKey,
    customer_id: Uuid,
    code: &str,
    now: DateTime<Utc>,
) -> Result<ConfirmOutcome> {
    let sealed: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT secret_sealed FROM admin_two_factor \
         WHERE customer_id = $1 AND confirmed_at IS NULL FOR UPDATE",
    )
    .bind(customer_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(sealed) = sealed else {
        return Ok(ConfirmOutcome::NothingToConfirm);
    };
    let secret = key.open(customer_id, &sealed)?;
    let Some(step) = matching_step(&secret, code, time_step(now), None) else {
        return Ok(ConfirmOutcome::WrongCode);
    };
    sqlx::query(
        "UPDATE admin_two_factor SET confirmed_at = NOW(), last_used_step = $2 \
         WHERE customer_id = $1",
    )
    .bind(customer_id)
    .bind(step)
    .execute(&mut **tx)
    .await?;
    let recovery_codes = replace_recovery_codes(tx, customer_id).await?;
    Ok(ConfirmOutcome::Confirmed { recovery_codes })
}

/// Delete the account's recovery codes and store ten new ones; returns them
async fn replace_recovery_codes(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    customer_id: Uuid,
) -> Result<Vec<String>> {
    sqlx::query("DELETE FROM admin_recovery_codes WHERE customer_id = $1")
        .bind(customer_id)
        .execute(&mut **tx)
        .await?;
    let mut codes = Vec::with_capacity(RECOVERY_CODE_COUNT);
    while codes.len() < RECOVERY_CODE_COUNT {
        let code = generate_recovery_code();
        if codes.contains(&code) {
            continue;
        }
        let canonical = normalize_recovery_code(&code).expect("generated codes are canonical");
        sqlx::query(
            "INSERT INTO admin_recovery_codes (id, customer_id, code_hash) VALUES ($1, $2, $3)",
        )
        .bind(Uuid::new_v4())
        .bind(customer_id)
        .bind(hash_recovery_code(customer_id, &canonical))
        .execute(&mut **tx)
        .await?;
        codes.push(code);
    }
    Ok(codes)
}

/// Check a TOTP code against the account's confirmed secret. Accepting it
/// records its step; a code for that step or an earlier one is refused from
/// then on (replay protection), and of two concurrent requests with the same
/// code only one succeeds.
pub async fn verify_totp(
    pool: &PgPool,
    key: &TotpKey,
    customer_id: Uuid,
    code: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    if !is_totp_shaped(code.trim()) {
        return Ok(false);
    }
    let row: Option<(Vec<u8>, Option<i64>)> = sqlx::query_as(
        "SELECT secret_sealed, last_used_step FROM admin_two_factor \
         WHERE customer_id = $1 AND confirmed_at IS NOT NULL",
    )
    .bind(customer_id)
    .fetch_optional(pool)
    .await?;
    let Some((sealed, last_used_step)) = row else {
        return Ok(false);
    };
    let secret = key.open(customer_id, &sealed)?;
    let Some(step) = matching_step(&secret, code, time_step(now), last_used_step) else {
        return Ok(false);
    };
    let recorded = sqlx::query(
        "UPDATE admin_two_factor SET last_used_step = $2 \
         WHERE customer_id = $1 AND confirmed_at IS NOT NULL \
           AND (last_used_step IS NULL OR last_used_step < $2)",
    )
    .bind(customer_id)
    .bind(step)
    .execute(pool)
    .await?;
    Ok(recorded.rows_affected() == 1)
}

/// Spend a recovery code: true exactly once per issued code. One conditional
/// UPDATE, so two concurrent uses cannot both succeed.
pub async fn use_recovery_code(pool: &PgPool, customer_id: Uuid, code: &str) -> Result<bool> {
    let Some(canonical) = normalize_recovery_code(code) else {
        return Ok(false);
    };
    let spent = sqlx::query(
        "UPDATE admin_recovery_codes SET used_at = NOW() \
         WHERE customer_id = $1 AND code_hash = $2 AND used_at IS NULL \
           AND EXISTS (SELECT 1 FROM admin_two_factor \
                       WHERE customer_id = $1 AND confirmed_at IS NOT NULL)",
    )
    .bind(customer_id)
    .bind(hash_recovery_code(customer_id, &canonical))
    .execute(pool)
    .await?;
    Ok(spent.rows_affected() == 1)
}

/// Recovery codes the account has not used yet
pub async fn unused_recovery_codes(pool: &PgPool, customer_id: Uuid) -> Result<i64> {
    let count = sqlx::query_scalar(
        "SELECT COUNT(*) FROM admin_recovery_codes WHERE customer_id = $1 AND used_at IS NULL",
    )
    .bind(customer_id)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

/// Remove the account's two-factor enrolment and recovery codes inside `tx`;
/// true if an enrolment existed.
pub async fn reset(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    customer_id: Uuid,
) -> Result<bool> {
    sqlx::query("DELETE FROM admin_recovery_codes WHERE customer_id = $1")
        .bind(customer_id)
        .execute(&mut **tx)
        .await?;
    let removed = sqlx::query("DELETE FROM admin_two_factor WHERE customer_id = $1")
        .bind(customer_id)
        .execute(&mut **tx)
        .await?;
    Ok(removed.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// RFC 6238 Appendix B / RFC 4226 Appendix D seed (ASCII "1234567890" x2)
    const RFC_SEED: &[u8] = b"12345678901234567890";

    #[test]
    fn hotp_matches_rfc4226_vectors() {
        let expected = [
            755224, 287082, 359152, 969429, 338314, 254676, 287922, 162583, 399871, 520489,
        ];
        for (counter, want) in expected.iter().enumerate() {
            assert_eq!(
                hotp(RFC_SEED, counter as u64, 6),
                *want,
                "counter {counter}"
            );
        }
    }

    #[test]
    fn totp_matches_rfc6238_sha1_vectors() {
        // (unix time, 8-digit SHA-1 value from RFC 6238 Appendix B)
        let vectors = [
            (59_i64, "94287082"),
            (1_111_111_109, "07081804"),
            (1_111_111_111, "14050471"),
            (1_234_567_890, "89005924"),
            (2_000_000_000, "69279037"),
            (20_000_000_000, "65353130"),
        ];
        for (time, eight) in vectors {
            let at = Utc.timestamp_opt(time, 0).unwrap();
            let step = time_step(at);
            assert_eq!(
                format!("{:08}", hotp(RFC_SEED, step as u64, 8)),
                eight,
                "t={time}"
            );
            // Same truncated value mod 10^6: the 6-digit code is the last six
            assert_eq!(totp_code(RFC_SEED, step), &eight[2..], "t={time}");
        }
    }

    #[test]
    fn codes_are_accepted_one_step_either_side_and_never_replayed() {
        let secret = generate_secret();
        let now = 1_000_000;
        for drift in [-1, 0, 1] {
            let code = totp_code(&secret, now + drift);
            assert_eq!(matching_step(&secret, &code, now, None), Some(now + drift));
        }
        for drift in [-2, 2] {
            let code = totp_code(&secret, now + drift);
            assert_eq!(matching_step(&secret, &code, now, None), None, "{drift}");
        }
        let code = totp_code(&secret, now);
        // Already used this step (or a later one): refused
        assert_eq!(matching_step(&secret, &code, now, Some(now)), None);
        assert_eq!(matching_step(&secret, &code, now, Some(now + 1)), None);
        assert_eq!(matching_step(&secret, &code, now, Some(now - 1)), Some(now));
        // Shape
        assert_eq!(matching_step(&secret, "12345", now, None), None);
        assert_eq!(matching_step(&secret, "1234567", now, None), None);
        assert_eq!(matching_step(&secret, "12a456", now, None), None);
        assert_eq!(
            matching_step(&secret, &format!(" {code} "), now, None),
            Some(now)
        );
    }

    #[test]
    fn sealing_round_trips_and_binds_key_and_account() {
        let key = TotpKey([7u8; 32]);
        let customer = Uuid::new_v4();
        let secret = generate_secret();
        let sealed = key.seal(customer, &secret);
        assert_eq!(sealed.len(), 1 + NONCE_BYTES + SECRET_BYTES + 16);
        assert_eq!(key.open(customer, &sealed).unwrap(), secret);
        // A fresh nonce every time
        assert_ne!(key.seal(customer, &secret), sealed);
        // Another account's row, another key, tampering: all refused
        assert!(key.open(Uuid::new_v4(), &sealed).is_err());
        assert!(TotpKey([8u8; 32]).open(customer, &sealed).is_err());
        let mut tampered = sealed.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(key.open(customer, &tampered).is_err());
        assert!(key.open(customer, &sealed[..10]).is_err());
    }

    #[test]
    fn key_decodes_from_32_byte_base64_and_never_prints() {
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode([42u8; 32]);
        let key = TotpKey::from_base64(&encoded).unwrap();
        assert_eq!(format!("{key:?}"), "TotpKey([redacted])");
        assert!(TotpKey::from_base64(encoded.trim_end_matches('=')).is_ok());
        let short = base64::engine::general_purpose::STANDARD.encode([1u8; 16]);
        let err = TotpKey::from_base64(&short).unwrap_err();
        assert!(err.contains("32 bytes"), "{err}");
        assert!(!err.contains(&short));
        assert!(TotpKey::from_base64("not base64!").is_err());
    }

    #[test]
    fn recovery_codes_have_50_bits_in_two_groups() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            let code = generate_recovery_code();
            assert_eq!(code.len(), RECOVERY_CODE_CHARS + 1);
            let (a, b) = code.split_once('-').unwrap();
            assert_eq!((a.len(), b.len()), (5, 5));
            assert!(code
                .bytes()
                .all(|c| c == b'-' || BASE32_ALPHABET.contains(&c)));
            assert!(seen.insert(code));
        }
        assert_eq!(
            normalize_recovery_code(" abcde-23456 ").as_deref(),
            Some("ABCDE23456")
        );
        assert_eq!(
            normalize_recovery_code("ABCDE 23456").as_deref(),
            Some("ABCDE23456")
        );
        assert_eq!(normalize_recovery_code("ABCDE-2345"), None);
        assert_eq!(normalize_recovery_code("ABCDE-23451"), None); // '1' is not base32
        assert_eq!(normalize_recovery_code("123456"), None);
        let customer = Uuid::new_v4();
        let hash = hash_recovery_code(customer, "ABCDE23456");
        assert_eq!(hash.len(), 32);
        assert_ne!(hash, hash_recovery_code(Uuid::new_v4(), "ABCDE23456"));
    }

    #[test]
    fn secrets_round_trip_through_base32() {
        let secret = generate_secret();
        let encoded = encode_secret(&secret);
        assert_eq!(encoded.len(), 32);
        assert_eq!(decode_secret(&encoded).unwrap(), secret);
        assert_eq!(
            decode_secret(&encoded.to_lowercase().replace("", " ")).unwrap(),
            secret
        );
        assert!(decode_secret("not base32!").is_none());
    }

    #[test]
    fn otpauth_uri_names_issuer_account_and_parameters() {
        let uri = otpauth_uri("My Shop", "owner+a@example.com", b"12345678901234567890");
        assert_eq!(
            uri,
            "otpauth://totp/My%20Shop:owner%2Ba%40example.com\
             ?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=My%20Shop\
             &algorithm=SHA1&digits=6&period=30"
        );
    }
}
