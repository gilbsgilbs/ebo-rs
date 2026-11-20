//! Build the EBO `0x9930` "user auth token" `IOCtrl` payload.
//!
//! The ROLA app can send a JWT to the robot inside a 1016-byte payload
//! protected with AES-256-CFB. The AES key is a static string from the ROLA
//! app, not a per-device secret. If the robot accepts the stream without this
//! message (as the validated firmware does), the token can be omitted.

use anyhow::{Result, ensure};
use base64::Engine;
use cfb_mode::Encryptor;
use cfb_mode::cipher::KeyIvInit;

/// `userAuthTokenKey`: static string from the ROLA app. Used only to wrap a
/// configured JWT in the optional 0x9930 payload.
const USER_AUTH_TOKEN_KEY: &[u8; 32] = b"1im3otkeBIOcNNKnXaaImkMNODguDg12";

/// Read the numeric user id from a JWT without verifying its signature.
///
/// Verification is unnecessary here: the token is presented *to* the robot,
/// which is the party that validates it. We only need the `u_id` claim (also
/// used in the 0x9930 header) and the raw token bytes.
///
/// # Errors
/// Returns an error if the token is not a JWT or its `u_id` claim is missing
/// or malformed.
pub fn jwt_user_id(jwt: &str) -> Result<String> {
    let mut parts = jwt.split('.');
    let _header = parts.next();
    let payload = parts.next().ok_or_else(|| anyhow::anyhow!("not a JWT"))?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload))
        .map_err(|e| anyhow::anyhow!("JWT payload base64: {e}"))?;
    let value: serde_json::Value = serde_json::from_slice(&decoded)?;
    let uid = value
        .get("u_id")
        .ok_or_else(|| anyhow::anyhow!("JWT has no u_id claim"))?;
    match uid {
        serde_json::Value::Number(n) => Ok(n.to_string()),
        serde_json::Value::String(s) => Ok(s.clone()),
        _ => anyhow::bail!("JWT u_id is not a string or number"),
    }
}

/// Build the 1016-byte `0x9930` payload around a JWT.
///
/// # Errors
/// Returns an error if the JWT has no usable user id or does not fit in the
/// fixed payload.
///
/// # Panics
/// Panics only if the fixed 1016-byte layout is exceeded, which the preceding
/// length checks prevent.
pub fn build_start_token(jwt: &str, user_id: Option<&str>) -> Result<Vec<u8>> {
    let user_id = match user_id {
        Some(id) => id.to_string(),
        None => jwt_user_id(jwt)?,
    };
    ensure!(
        user_id.len() <= 21,
        "user id is too long for the 0x9930 header"
    );
    ensure!(jwt.len() <= 975, "JWT is too long for the 0x9930 payload");

    let mut iv = [0u8; 16];
    crate::random::fill(&mut iv);
    let mut ciphertext = jwt.as_bytes().to_vec();
    let cipher = Encryptor::<aes::Aes256>::new(USER_AUTH_TOKEN_KEY.into(), (&iv).into());
    cipher.encrypt(&mut ciphertext);

    let body_len = 16 + ciphertext.len();
    let mut out = vec![0u8; 1016];
    out[0..4].copy_from_slice(
        &u32::try_from(body_len)
            .expect("0x9930 payload fits in u32")
            .to_le_bytes(),
    );
    out[4..4 + user_id.len()].copy_from_slice(user_id.as_bytes());
    out[25..41].copy_from_slice(&iv);
    out[41..41 + ciphertext.len()].copy_from_slice(&ciphertext);
    out[1012..1016].copy_from_slice(&1u32.to_le_bytes());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &[u8; 32] = USER_AUTH_TOKEN_KEY;

    #[test]
    fn payload_layout_and_decrypts() {
        // A synthetic JWT with a valid base64url payload.
        let claims =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"u_id":123456,"sn":"x"}"#);
        let jwt = format!("eyJhbGciOiJIUzI1NiJ9.{claims}.sig");
        let p = build_start_token(&jwt, None).unwrap();
        assert_eq!(p.len(), 1016);
        let body_len = u32::from_le_bytes(p[0..4].try_into().unwrap()) as usize;
        assert_eq!(body_len, 16 + jwt.len());
        assert_eq!(&p[4..10], b"123456");
        assert_eq!(&p[1012..1016], &1u32.to_le_bytes());

        let mut plain = p[41..41 + (body_len - 16)].to_vec();
        let iv: [u8; 16] = p[25..41].try_into().unwrap();
        let dec = cfb_mode::Decryptor::<aes::Aes256>::new(KEY.into(), (&iv).into());
        dec.decrypt(&mut plain);
        assert_eq!(plain, jwt.as_bytes());
    }
}
