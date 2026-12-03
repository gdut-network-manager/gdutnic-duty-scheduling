//! 100% `itsdangerous==2.2.0`-compatible cookie signing & verification:
//! - `gdutnic_wiki`: Starlette SessionMiddleware (`TimestampSigner`, default salt `itsdangerous.Signer`, standard Base64 JSON)
//! - `gdutnic_admin`: `URLSafeTimedSerializer` (salt `gdutnic-admin`, URL-safe Base64 compact JSON, optional zlib)

use base64::engine::general_purpose::{STANDARD as B64_STD, URL_SAFE_NO_PAD as B64_URL};
use base64::Engine;
use flate2::read::ZlibDecoder;
use hmac::{Hmac, Mac};
use serde_json::{Map, Value};
use sha1::{Digest, Sha1};
use std::io::Read;
use subtle::ConstantTimeEq;

type HmacSha1 = Hmac<Sha1>;

pub const SESSION_COOKIE: &str = "gdutnic_wiki";
pub const ADMIN_COOKIE: &str = "gdutnic_admin";
pub const SESSION_MAX_AGE_SECS: i64 = 4 * 3600; // 14400s

/// `itsdangerous` `django-concat` key derivation: SHA1(salt + "signer" + secret)
fn derive_key(secret: &[u8], salt: &[u8]) -> [u8; 20] {
    let mut h = Sha1::new();
    h.update(salt);
    h.update(b"signer");
    h.update(secret);
    h.finalize().into()
}

fn sign_bytes(secret: &[u8], salt: &[u8], value: &[u8]) -> String {
    let key = derive_key(secret, salt);
    let mut mac = HmacSha1::new_from_slice(&key).expect("HMAC accepts any key size");
    mac.update(value);
    let sig = mac.finalize().into_bytes();
    B64_URL.encode(sig)
}

fn verify_sig(secret: &[u8], salt: &[u8], value: &[u8], sig: &str) -> bool {
    let expected = sign_bytes(secret, salt, value);
    expected.as_bytes().ct_eq(sig.as_bytes()).into()
}

fn encode_timestamp(ts: u64) -> String {
    let bytes = ts.to_be_bytes();
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(7);
    B64_URL.encode(&bytes[start..])
}

fn decode_timestamp(s: &str) -> Option<u64> {
    let raw = B64_URL.decode(s).ok()?;
    if raw.len() > 8 {
        return None;
    }
    let mut buf = [0u8; 8];
    buf[8 - raw.len()..].copy_from_slice(&raw);
    Some(u64::from_be_bytes(buf))
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Sign a Starlette `gdutnic_wiki` session cookie (exact `itsdangerous.TimestampSigner` format).
pub fn sign_session_cookie(secret: &str, data: &Map<String, Value>) -> String {
    let json = serde_json::to_vec(data).unwrap_or_else(|_| b"{}".to_vec());
    let payload_b64 = B64_STD.encode(json);
    let ts_b64 = encode_timestamp(now_unix());
    let value = format!("{payload_b64}.{ts_b64}");
    let sig = sign_bytes(secret.as_bytes(), b"itsdangerous.Signer", value.as_bytes());
    format!("{value}.{sig}")
}

/// Verify and decode a Starlette `gdutnic_wiki` session cookie.
pub fn verify_session_cookie(secret: &str, cookie: &str, max_age: i64) -> Option<Map<String, Value>> {
    let (value, sig) = cookie.rsplit_once('.')?;
    if !verify_sig(secret.as_bytes(), b"itsdangerous.Signer", value.as_bytes(), sig) {
        return None;
    }
    let (payload_b64, ts_b64) = value.rsplit_once('.')?;
    let ts = decode_timestamp(ts_b64)?;
    let now = now_unix();
    if max_age > 0 && now.saturating_sub(ts) > max_age as u64 {
        return None;
    }
    let raw = B64_STD.decode(payload_b64).ok()?;
    serde_json::from_slice(&raw).ok()
}

/// Sign a `gdutnic_admin` cookie (exact `itsdangerous.URLSafeTimedSerializer(salt="gdutnic-admin")`).
pub fn sign_admin_cookie(secret: &str, payload: &Value) -> String {
    let json = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    let payload_b64 = B64_URL.encode(json);
    let ts_b64 = encode_timestamp(now_unix());
    let value = format!("{payload_b64}.{ts_b64}");
    let sig = sign_bytes(secret.as_bytes(), b"gdutnic-admin", value.as_bytes());
    format!("{value}.{sig}")
}

/// Verify and decode a `gdutnic_admin` cookie.
pub fn verify_admin_cookie(secret: &str, cookie: &str, max_age: i64) -> Option<Value> {
    let (value, sig) = cookie.rsplit_once('.')?;
    if !verify_sig(secret.as_bytes(), b"gdutnic-admin", value.as_bytes(), sig) {
        return None;
    }
    let (payload_part, ts_b64) = value.rsplit_once('.')?;
    let ts = decode_timestamp(ts_b64)?;
    let now = now_unix();
    if max_age > 0 && now.saturating_sub(ts) > max_age as u64 {
        return None;
    }
    let (compressed, b64) = if let Some(stripped) = payload_part.strip_prefix('.') {
        (true, stripped)
    } else {
        (false, payload_part)
    };
    let raw = B64_URL.decode(b64).ok()?;
    let bytes = if compressed {
        let mut decoder = ZlibDecoder::new(&raw[..]);
        let mut out = Vec::new();
        decoder.read_to_end(&mut out).ok()?;
        out
    } else {
        raw
    };
    serde_json::from_slice(&bytes).ok()
}

/// Extract a named cookie value from an HTTP `Cookie` header.
pub fn extract_cookie<'a>(headers: &'a http::HeaderMap, name: &str) -> Option<&'a str> {
    for val in headers.get_all(http::header::COOKIE) {
        if let Ok(s) = val.to_str() {
            for part in s.split(';') {
                let part = part.trim();
                if let Some((k, v)) = part.split_once('=') {
                    if k.trim() == name {
                        return Some(v.trim());
                    }
                }
            }
        }
    }
    None
}

/// Build a `Set-Cookie` header value with HttpOnly, SameSite=Lax, Path=/.
pub fn build_set_cookie(name: &str, value: &str, max_age: i64, https_only: bool) -> String {
    let mut s = format!("{name}={value}; Path=/; Max-Age={max_age}; HttpOnly; SameSite=Lax");
    if https_only {
        s.push_str("; Secure");
    }
    s
}

pub fn build_clear_cookie(name: &str, https_only: bool) -> String {
    let mut s = format!("{name}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax");
    if https_only {
        s.push_str("; Secure");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn roundtrip_session_and_admin_cookies() {
        let secret = "test-secret-key-1234";
        let mut m = Map::new();
        m.insert("member_username".into(), json!("张三"));
        let c = sign_session_cookie(secret, &m);
        let decoded = verify_session_cookie(secret, &c, 3600).unwrap();
        assert_eq!(decoded.get("member_username").unwrap(), "张三");

        let admin = json!({"u": "原始管理员", "v": "abc", "sid": "123"});
        let ac = sign_admin_cookie(secret, &admin);
        let adec = verify_admin_cookie(secret, &ac, 3600).unwrap();
        assert_eq!(adec["u"], "原始管理员");
    }
}
