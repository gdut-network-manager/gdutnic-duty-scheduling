pub mod cookies;
pub mod root_admin;
pub mod security;
pub mod session;

use hmac::Hmac;
use pbkdf2::pbkdf2;
use rand::RngCore;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

pub const PBKDF2_ITERATIONS: u32 = 180_000;
pub const INITIAL_PASSWORD: &str = "gg2017";
pub const DUMMY_HASH: &str = "00000000000000000000000000000000$0000000000000000000000000000000000000000000000000000000000000000";

/// Hash a password using the exact Python-compatible PBKDF2-HMAC-SHA256 format:
/// `{salt_hex_32}${dk_hex_64}` (180,000 iterations, 16-byte salt, 32-byte derived key).
pub fn hash_password(password: &str, salt_hex: Option<&str>) -> String {
    let salt_bytes: Vec<u8> = match salt_hex.and_then(|s| hex::decode(s).ok()) {
        Some(b) if !b.is_empty() => b,
        _ => {
            let mut b = vec![0u8; 16];
            rand::thread_rng().fill_bytes(&mut b);
            b
        }
    };
    let mut dk = [0u8; 32];
    let _ = pbkdf2::<Hmac<Sha256>>(password.as_bytes(), &salt_bytes, PBKDF2_ITERATIONS, &mut dk);
    format!("{}${}", hex::encode(&salt_bytes), hex::encode(dk))
}

/// Constant-time verification against Python-compatible `{salt_hex}${dk_hex}` stored hash.
pub fn verify_password(password: &str, stored: &str) -> bool {
    let Some((salt_hex, _)) = stored.split_once('$') else {
        return false;
    };
    let Ok(salt_bytes) = hex::decode(salt_hex) else {
        return false;
    };
    let mut dk = [0u8; 32];
    let _ = pbkdf2::<Hmac<Sha256>>(password.as_bytes(), &salt_bytes, PBKDF2_ITERATIONS, &mut dk);
    let candidate = format!("{salt_hex}${}", hex::encode(dk));
    candidate.as_bytes().ct_eq(stored.as_bytes()).into()
}

/// SHA-256 hex digest of the stored password hash, used as session version token.
pub fn session_version(stored_hash: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(stored_hash.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn random_hex(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_hash_matches_python_format() {
        let salt = "0123456789abcdef0123456789abcdef";
        let h = hash_password("gg2017", Some(salt));
        assert_eq!(h.len(), 97);
        assert!(h.starts_with(salt));
        assert_eq!(h.as_bytes()[32], b'$');
        assert!(verify_password("gg2017", &h));
        assert!(!verify_password("wrong", &h));
    }
}
