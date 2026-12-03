use crate::auth::random_hex;
use crate::db::DbPool;
use crate::error::{AppError, AppResult};
use crate::services::settings::SsoSettings;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::Utc;
use dashmap::DashMap;
use jsonwebtoken::{decode, decode_header, jwk::JwkSet, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

const DISCOVERY_TTL: Duration = Duration::from_secs(600);
const JWKS_TTL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OidcDiscovery {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub jwks_uri: String,
    #[serde(default)]
    pub userinfo_endpoint: Option<String>,
}

/// Bounded TTL cache for OIDC discovery documents & JWKS (eliminates 5 fresh HTTP calls per login!).
#[derive(Default)]
pub struct OidcCache {
    discovery: DashMap<String, (Instant, OidcDiscovery)>,
    jwks: DashMap<String, (Instant, JwkSet)>,
}

impl OidcCache {
    pub async fn get_discovery(
        &self,
        client: &reqwest::Client,
        issuer: &str,
        force_refresh: bool,
    ) -> AppResult<OidcDiscovery> {
        let key = issuer.trim_end_matches('/').to_string();
        if !force_refresh {
            if let Some(entry) = self.discovery.get(&key) {
                if entry.0.elapsed() < DISCOVERY_TTL {
                    return Ok(entry.1.clone());
                }
            }
        }
        let url = format!("{key}/.well-known/openid-configuration");
        let resp = client
            .get(&url)
            .send()
            .await
            .map_err(|e| AppError::bad_request(format!("无法连接 OIDC Discovery: {e}")))?;
        if !resp.status().is_success() {
            return Err(AppError::bad_request(format!(
                "OIDC Discovery 返回 HTTP {}",
                resp.status()
            )));
        }
        let doc: OidcDiscovery = resp
            .json()
            .await
            .map_err(|e| AppError::bad_request(format!("OIDC Discovery 解析失败: {e}")))?;
        if self.discovery.len() < 32 {
            self.discovery.insert(key, (Instant::now(), doc.clone()));
        }
        Ok(doc)
    }

    pub async fn get_jwks(
        &self,
        client: &reqwest::Client,
        jwks_uri: &str,
        force_refresh: bool,
    ) -> AppResult<JwkSet> {
        if !force_refresh {
            if let Some(entry) = self.jwks.get(jwks_uri) {
                if entry.0.elapsed() < JWKS_TTL {
                    return Ok(entry.1.clone());
                }
            }
        }
        let resp = client
            .get(jwks_uri)
            .send()
            .await
            .map_err(|e| AppError::bad_request(format!("获取 JWKS 失败: {e}")))?;
        if !resp.status().is_success() {
            return Err(AppError::bad_request(format!(
                "JWKS 返回 HTTP {}",
                resp.status()
            )));
        }
        let set: JwkSet = resp
            .json()
            .await
            .map_err(|e| AppError::bad_request(format!("JWKS 解析失败: {e}")))?;
        if self.jwks.len() < 32 {
            self.jwks
                .insert(jwks_uri.to_string(), (Instant::now(), set.clone()));
        }
        Ok(set)
    }
}

pub fn pkce_challenge(verifier: &str) -> String {
    let mut h = Sha256::new();
    h.update(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(h.finalize())
}

pub fn identity_key(issuer: &str, subject: &str) -> String {
    let mut h = Sha256::new();
    h.update(issuer.as_bytes());
    h.update(b"\0");
    h.update(subject.as_bytes());
    hex::encode(h.finalize())
}

pub async fn create_flow(
    db: &DbPool,
    role: &str,
    next_path: &str,
) -> AppResult<(String, String, String, String)> {
    let flow_id = random_hex(32);
    let state = random_hex(16);
    let nonce = random_hex(16);
    let verifier = random_hex(32);
    let csrf_token = random_hex(16);
    let expires_at = Utc::now().timestamp() + 600;
    let data = json!({
        "role": role,
        "next": next_path,
        "state": state,
        "nonce": nonce,
        "verifier": verifier,
        "csrf_token": csrf_token,
        "stage": "started",
    });
    let _ = db
        .execute(
            "DELETE FROM keycloak_flows WHERE expires_at <= ?",
            &[Utc::now().timestamp().into()],
        )
        .await;
    db.execute(
        "INSERT INTO keycloak_flows(id, expires_at, data) VALUES(?, ?, ?)",
        &[flow_id.clone().into(), expires_at.into(), data.to_string().into()],
    )
    .await?;
    Ok((flow_id, state, nonce, verifier))
}

pub async fn load_flow(db: &DbPool, flow_id: &str) -> AppResult<Option<Value>> {
    if flow_id.is_empty() {
        return Ok(None);
    }
    let row = db
        .fetch_optional(
            "SELECT expires_at, data FROM keycloak_flows WHERE id=?",
            &[flow_id.into()],
        )
        .await?;
    let Some(r) = row else {
        return Ok(None);
    };
    if r.get_i64("expires_at") <= Utc::now().timestamp() {
        let _ = db
            .execute("DELETE FROM keycloak_flows WHERE id=?", &[flow_id.into()])
            .await;
        return Ok(None);
    }
    Ok(serde_json::from_str(&r.get_str("data")).ok())
}

pub async fn update_flow(db: &DbPool, flow_id: &str, data: &Value) -> AppResult<()> {
    db.execute(
        "UPDATE keycloak_flows SET data=? WHERE id=?",
        &[data.to_string().into(), flow_id.into()],
    )
    .await?;
    Ok(())
}

pub async fn delete_flow(db: &DbPool, flow_id: &str) -> AppResult<()> {
    db.execute("DELETE FROM keycloak_flows WHERE id=?", &[flow_id.into()])
        .await?;
    Ok(())
}

/// Exchange authorization code for tokens and verify ID token signature (with JWKS rotation fallback),
/// issuer, audience, expiry, and nonce.
pub async fn exchange_and_verify(
    client: &reqwest::Client,
    cache: &OidcCache,
    sso: &SsoSettings,
    code: &str,
    verifier: &str,
    expected_nonce: &str,
) -> AppResult<Value> {
    let disc = cache.get_discovery(client, &sso.issuer, false).await?;
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", sso.redirect_uri.as_str()),
        ("client_id", sso.client_id.as_str()),
        ("code_verifier", verifier),
    ];
    if !sso.client_secret.is_empty() {
        form.push(("client_secret", sso.client_secret.as_str()));
    }
    let tok_resp = client
        .post(&disc.token_endpoint)
        .form(&form)
        .send()
        .await
        .map_err(|e| AppError::bad_request(format!("令牌交换失败: {e}")))?;
    if !tok_resp.status().is_success() {
        return Err(AppError::bad_request("SSO 令牌交换失败"));
    }
    let tok_json: Value = tok_resp
        .json()
        .await
        .map_err(|_| AppError::bad_request("SSO 令牌响应解析失败"))?;
    let id_token = tok_json
        .get("id_token")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::bad_request("SSO 响应缺少 id_token"))?;

    let header = decode_header(id_token)
        .map_err(|_| AppError::unauthorized("无效的 ID Token 头"))?;
    let kid = header.kid.as_deref();

    // Try cached JWKS first; if kid not found (key rotation!), force-refresh JWKS once.
    let mut jwks = cache.get_jwks(client, &disc.jwks_uri, false).await?;
    let mut jwk = kid.and_then(|k| jwks.find(k)).cloned();
    if jwk.is_none() && kid.is_some() {
        jwks = cache.get_jwks(client, &disc.jwks_uri, true).await?;
        jwk = kid.and_then(|k| jwks.find(k)).cloned();
    }
    let key_jwk = jwk
        .or_else(|| jwks.keys.first().cloned())
        .ok_or_else(|| AppError::unauthorized("未找到匹配的 JWKS 公钥"))?;
    let decoding_key = DecodingKey::from_jwk(&key_jwk)
        .map_err(|_| AppError::unauthorized("JWKS 公钥格式无效"))?;

    let mut validation = Validation::new(header.alg);
    validation.set_issuer(&[disc.issuer.as_str(), sso.issuer.as_str()]);
    validation.set_audience(&[sso.client_id.as_str()]);
    validation.leeway = 30;

    let token_data = decode::<Value>(id_token, &decoding_key, &validation)
        .map_err(|e| AppError::unauthorized(format!("ID Token 校验失败: {e}")))?;
    let claims = token_data.claims;

    let tok_nonce = claims.get("nonce").and_then(Value::as_str).unwrap_or("");
    if tok_nonce != expected_nonce {
        return Err(AppError::unauthorized("ID Token nonce 不匹配"));
    }

    Ok(claims)
}

pub async fn unlink_member_sso(db: &DbPool, username: &str) -> AppResult<()> {
    db.execute("DELETE FROM keycloak_links WHERE username=?", &[username.into()])
        .await?;
    db.execute(
        "UPDATE member_accounts SET sso_id='', sso_auto_link_blocked=1 WHERE username=?",
        &[username.into()],
    )
    .await?;
    db.execute(
        "DELETE FROM login_sessions WHERE username=?",
        &[username.into()],
    )
    .await?;
    Ok(())
}
