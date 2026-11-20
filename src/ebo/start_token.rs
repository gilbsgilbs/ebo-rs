//! Build the EBO `0x9930` "user auth token" `IOCtrl` payload.
//!
//! The ROLA app authorizes a stream by sending a cloud JWT to the robot inside a
//! 1016-byte payload wrapped with AES-256-CFB. The AES key is a static string
//! from the ROLA app, not a per-device secret, so the wrapping can be reproduced
//! locally: a configured JWT never leaves this machine except as the payload the
//! robot itself expects.
//!
//! This whole message is optional. The firmware validated for this project
//! streams video and audio without it, which is the only configuration that keeps
//! working offline indefinitely — the JWT carries an expiry and there is no local
//! way to refresh it.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use cfb_mode::Encryptor;
use cfb_mode::cipher::KeyIvInit;

/// `userAuthTokenKey`: static string from the ROLA app. Used only to wrap a
/// configured JWT in the optional `0x9930` payload.
const USER_AUTH_TOKEN_KEY: &[u8; 32] = b"1im3otkeBIOcNNKnXaaImkMNODguDg12";

/// Total payload size the firmware expects.
const PAYLOAD_LEN: usize = 1016;
/// Offset of the AES-CFB ciphertext.
const CIPHERTEXT_OFFSET: usize = 41;
/// Offset of the trailing `1u32` marker, which also bounds the ciphertext.
const TRAILER_OFFSET: usize = 1012;
/// Length of the AES-CFB IV at `[25..41]`.
const IV_LEN: u32 = 16;
/// Longest JWT that fits between the IV and the trailer. CFB is a stream mode,
/// so the ciphertext is exactly as long as the token.
const MAX_JWT_LEN: u32 = 971;
const _: () = assert!(
    TRAILER_OFFSET - CIPHERTEXT_OFFSET == 971,
    "MAX_JWT_LEN must match the payload layout"
);
/// The user id field spans `[4..25]`.
const MAX_USER_ID_LEN: usize = 21;

/// The claims this client needs from a JWT.
struct Claims {
    /// `u_id`: the numeric Enabot account id, echoed in the payload header.
    user_id: String,
    /// `exp`: seconds since the Unix epoch, when present.
    expires_at: Option<u64>,
}

/// Read the claims from a JWT without verifying its signature.
///
/// Verification is pointless here: the token is presented *to* the robot, which
/// is the party that validates it. This client only needs the `u_id` claim for
/// the payload header and `exp` so an already-dead token fails loudly instead of
/// silently costing the user their video.
fn claims(jwt: &str) -> Result<Claims> {
    let payload = jwt
        .split('.')
        .nth(1)
        .filter(|p| !p.is_empty())
        .context("not a JWT (expected three dot-separated parts)")?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload))
        .context("JWT payload is not base64url")?;
    let value: serde_json::Value =
        serde_json::from_slice(&decoded).context("JWT payload is not JSON")?;

    let user_id = match value.get("u_id") {
        Some(serde_json::Value::Number(n)) => n.to_string(),
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(_) => bail!("JWT `u_id` claim is not a string or number"),
        None => bail!("JWT has no `u_id` claim"),
    };
    Ok(Claims {
        user_id,
        expires_at: value.get("exp").and_then(serde_json::Value::as_u64),
    })
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Build the 1016-byte `0x9930` payload around a JWT.
///
/// Layout:
///
/// | Range | Contents |
/// |-------|----------|
/// | `0..4` | `16 + ciphertext length`, little-endian |
/// | `4..25` | `u_id` as NUL-padded ASCII |
/// | `25..41` | random AES-CFB IV |
/// | `41..1012` | `AES-256-CFB(key, iv, jwt)` |
/// | `1012..1016` | `1u32`, little-endian |
///
/// # Errors
/// Returns an error if the token is not a JWT, has no `u_id` claim, has already
/// expired, or does not fit the fixed payload.
pub fn build_start_token(jwt: &str) -> Result<Vec<u8>> {
    let claims = claims(jwt)?;

    if let Some(exp) = claims.expires_at {
        let now = unix_secs();
        ensure!(
            exp > now,
            "start_token expired {} minutes ago (exp={exp}); the robot will reject it, \
             and there is no local way to refresh a cloud JWT -- remove the setting to \
             connect without 0x9930",
            (now - exp) / 60
        );
    }
    ensure!(
        claims.user_id.len() <= MAX_USER_ID_LEN,
        "JWT `u_id` is {} bytes; the 0x9930 header holds at most {MAX_USER_ID_LEN}",
        claims.user_id.len()
    );
    // Checking the length as part of the conversion keeps the header arithmetic
    // in `u32` with nothing left to go wrong at write time.
    let jwt_len = u32::try_from(jwt.len())
        .ok()
        .filter(|&len| len <= MAX_JWT_LEN)
        .with_context(|| {
            format!(
                "JWT is {} bytes; the 0x9930 payload holds at most {MAX_JWT_LEN}",
                jwt.len()
            )
        })?;

    let mut iv = [0u8; 16];
    crate::random::fill(&mut iv);
    let mut ciphertext = jwt.as_bytes().to_vec();
    Encryptor::<aes::Aes256>::new(USER_AUTH_TOKEN_KEY.into(), (&iv).into())
        .encrypt(&mut ciphertext);

    let mut out = vec![0u8; PAYLOAD_LEN];
    out[0..4].copy_from_slice(&(IV_LEN + jwt_len).to_le_bytes());
    out[4..4 + claims.user_id.len()].copy_from_slice(claims.user_id.as_bytes());
    out[25..CIPHERTEXT_OFFSET].copy_from_slice(&iv);
    out[CIPHERTEXT_OFFSET..CIPHERTEXT_OFFSET + ciphertext.len()].copy_from_slice(&ciphertext);
    out[TRAILER_OFFSET..].copy_from_slice(&1u32.to_le_bytes());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A JWT whose payload is `claims`, with a throwaway header and signature.
    fn jwt_with(claims: &str) -> String {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims);
        format!("eyJhbGciOiJIUzI1NiJ9.{payload}.sig")
    }

    fn decrypt(payload: &[u8]) -> Vec<u8> {
        let body_len = u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
        let iv: [u8; 16] = payload[25..41].try_into().unwrap();
        let mut plain = payload[41..41 + (body_len - 16)].to_vec();
        cfb_mode::Decryptor::<aes::Aes256>::new(USER_AUTH_TOKEN_KEY.into(), (&iv).into())
            .decrypt(&mut plain);
        plain
    }

    #[test]
    fn payload_layout_and_decrypts() {
        let jwt = jwt_with(r#"{"u_id":123456,"sn":"x"}"#);
        let p = build_start_token(&jwt).unwrap();
        assert_eq!(p.len(), PAYLOAD_LEN);
        assert_eq!(
            u32::from_le_bytes(p[0..4].try_into().unwrap()) as usize,
            16 + jwt.len()
        );
        assert_eq!(&p[4..10], b"123456");
        assert_eq!(&p[TRAILER_OFFSET..], &1u32.to_le_bytes());
        assert_eq!(decrypt(&p), jwt.as_bytes());
    }

    #[test]
    fn string_user_id_claim_is_accepted() {
        let p = build_start_token(&jwt_with(r#"{"u_id":"350956"}"#)).unwrap();
        assert_eq!(&p[4..10], b"350956");
    }

    /// The ciphertext must never reach the trailing marker: a token at the limit
    /// has to survive the round trip intact, and one byte more has to be refused
    /// rather than silently truncated.
    #[test]
    fn longest_jwt_is_not_clobbered_by_the_trailer() {
        let claims = r#"{"u_id":1}"#;
        let base = jwt_with(claims);
        let pad = MAX_JWT_LEN as usize - base.len();
        let at_limit = format!("{base}{}", "x".repeat(pad));
        assert_eq!(at_limit.len(), MAX_JWT_LEN as usize);

        let p = build_start_token(&at_limit).unwrap();
        assert_eq!(decrypt(&p), at_limit.as_bytes());
        assert_eq!(&p[TRAILER_OFFSET..], &1u32.to_le_bytes());

        let too_long = format!("{at_limit}x");
        let err = build_start_token(&too_long).unwrap_err().to_string();
        assert!(err.contains("at most"), "unexpected error: {err}");
    }

    #[test]
    fn expired_token_is_rejected() {
        let err = build_start_token(&jwt_with(r#"{"u_id":1,"exp":1000000000}"#))
            .unwrap_err()
            .to_string();
        assert!(err.contains("expired"), "unexpected error: {err}");
    }

    #[test]
    fn future_expiry_is_accepted() {
        let exp = unix_secs() + 3600;
        build_start_token(&jwt_with(&format!(r#"{{"u_id":1,"exp":{exp}}}"#))).unwrap();
    }

    #[test]
    fn missing_user_id_is_rejected() {
        let err = build_start_token(&jwt_with(r#"{"sn":"x"}"#))
            .unwrap_err()
            .to_string();
        assert!(err.contains("u_id"), "unexpected error: {err}");
    }

    #[test]
    fn not_a_jwt_is_rejected() {
        assert!(build_start_token("nonsense").is_err());
        assert!(build_start_token("").is_err());
    }
}
