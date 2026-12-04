use crate::auth::cookies::{
    build_clear_cookie, build_set_cookie, extract_cookie, sign_admin_cookie, sign_session_cookie,
    verify_admin_cookie, verify_session_cookie, ADMIN_COOKIE, SESSION_COOKIE, SESSION_MAX_AGE_SECS,
};
use crate::auth::security::{check_browser_origin, client_ip};
use crate::auth::session;
use crate::error::{AppError, AppResult};
use crate::permissions;
use crate::services::member_store;
use crate::state::AppState;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, HeaderValue};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::net::SocketAddr;

pub fn load_session_map(state: &AppState, headers: &HeaderMap) -> Map<String, Value> {
    extract_cookie(headers, SESSION_COOKIE)
        .and_then(|c| verify_session_cookie(&state.cfg.session_secret, c, SESSION_MAX_AGE_SECS))
        .unwrap_or_default()
}

pub fn attach_session_cookie(state: &AppState, resp_headers: &mut HeaderMap, data: &Map<String, Value>) {
    let signed = sign_session_cookie(&state.cfg.session_secret, data);
    let val = build_set_cookie(
        SESSION_COOKIE,
        &signed,
        SESSION_MAX_AGE_SECS,
        state.cfg.session_https_only,
    );
    if let Ok(hv) = HeaderValue::from_str(&val) {
        resp_headers.append(http::header::SET_COOKIE, hv);
    }
}

pub fn attach_admin_cookie(
    state: &AppState,
    resp_headers: &mut HeaderMap,
    username: &str,
    version: &str,
    sid: &str,
) {
    let payload = json!({ "u": username, "v": version, "sid": sid });
    let signed = sign_admin_cookie(&state.cfg.session_secret, &payload);
    let val = build_set_cookie(
        ADMIN_COOKIE,
        &signed,
        SESSION_MAX_AGE_SECS,
        state.cfg.session_https_only,
    );
    if let Ok(hv) = HeaderValue::from_str(&val) {
        resp_headers.append(http::header::SET_COOKIE, hv);
    }
}

pub fn clear_admin_cookie(state: &AppState, resp_headers: &mut HeaderMap) {
    let val = build_clear_cookie(ADMIN_COOKIE, state.cfg.session_https_only);
    if let Ok(hv) = HeaderValue::from_str(&val) {
        resp_headers.append(http::header::SET_COOKIE, hv);
    }
}

#[derive(Debug, Clone)]
pub struct AuthIdentity {
    pub username: String,
    pub sid: String,
    pub role: &'static str, // "admin" | "member"
    pub is_root: bool,
    pub permissions: HashSet<String>,
}

/// Resolve authenticated member from `gdutnic_wiki` cookie + server-side lease.
/// Optimized: 2 indexed DB queries (session + member/perms) instead of 8-15 in Python!
pub async fn resolve_member(state: &AppState, headers: &HeaderMap) -> AppResult<Option<AuthIdentity>> {
    let sess = load_session_map(state, headers);
    let username = sess
        .get("member_username")
        .and_then(Value::as_str)
        .unwrap_or("");
    let version = sess
        .get("member_version")
        .and_then(Value::as_str)
        .unwrap_or("");
    let sid = sess
        .get("member_sid")
        .and_then(Value::as_str)
        .unwrap_or("");
    if username.is_empty() || version.is_empty() || sid.is_empty() {
        return Ok(None);
    }
    if state.root_admin.is_root(username) {
        return Ok(None);
    }
    let idle_cfg = state.session_idle.load();
    if session::valid_session_expiry(&state.db, &idle_cfg, sid, "member", username)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    if !member_store::session_valid(&state.db, &state.root_admin, username, version).await? {
        return Ok(None);
    }
    let perms = permissions::permissions_of(&state.db, &state.root_admin, username).await?;
    Ok(Some(AuthIdentity {
        username: username.to_string(),
        sid: sid.to_string(),
        role: "member",
        is_root: false,
        permissions: perms,
    }))
}

/// Resolve authenticated admin from `gdutnic_admin` (preferred) or `gdutnic_wiki` cookie + server-side lease.
pub async fn resolve_admin(state: &AppState, headers: &HeaderMap) -> AppResult<Option<AuthIdentity>> {
    let (username, version, sid) = if let Some(raw_admin) = extract_cookie(headers, ADMIN_COOKIE) {
        if let Some(payload) =
            verify_admin_cookie(&state.cfg.session_secret, raw_admin, SESSION_MAX_AGE_SECS)
        {
            (
                payload.get("u").and_then(Value::as_str).unwrap_or("").to_string(),
                payload.get("v").and_then(Value::as_str).unwrap_or("").to_string(),
                payload.get("sid").and_then(Value::as_str).unwrap_or("").to_string(),
            )
        } else {
            (String::new(), String::new(), String::new())
        }
    } else {
        let sess = load_session_map(state, headers);
        if sess.get("admin_ok").and_then(Value::as_bool).unwrap_or(false) {
            (
                sess.get("admin_username").and_then(Value::as_str).unwrap_or("").to_string(),
                sess.get("admin_version").and_then(Value::as_str).unwrap_or("").to_string(),
                sess.get("admin_sid").and_then(Value::as_str).unwrap_or("").to_string(),
            )
        } else {
            (String::new(), String::new(), String::new())
        }
    };

    if username.is_empty() || version.is_empty() || sid.is_empty() {
        return Ok(None);
    }
    let idle_cfg = state.session_idle.load();
    if session::valid_session_expiry(&state.db, &idle_cfg, &sid, "admin", &username)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    if !member_store::session_valid(&state.db, &state.root_admin, &username, &version).await? {
        return Ok(None);
    }
    let is_root = state.root_admin.is_root(&username);
    let perms = permissions::permissions_of(&state.db, &state.root_admin, &username).await?;
    if !is_root && !permissions::has_admin_access(&perms) {
        return Ok(None);
    }
    Ok(Some(AuthIdentity {
        username,
        sid,
        role: "admin",
        is_root,
        permissions: perms,
    }))
}

pub async fn require_member(state: &AppState, headers: &HeaderMap) -> AppResult<AuthIdentity> {
    resolve_member(state, headers)
        .await?
        .ok_or_else(|| AppError::unauthorized("请先登录"))
}

pub async fn require_member_perm(
    state: &AppState,
    headers: &HeaderMap,
    perm: &str,
) -> AppResult<AuthIdentity> {
    let id = require_member(state, headers).await?;
    if !id.permissions.contains(perm) {
        return Err(AppError::forbidden("没有该功能的访问权限"));
    }
    Ok(id)
}

pub async fn require_admin(state: &AppState, headers: &HeaderMap) -> AppResult<AuthIdentity> {
    resolve_admin(state, headers)
        .await?
        .ok_or_else(|| AppError::unauthorized("请先登录管理端"))
}

pub async fn require_admin_perm(
    state: &AppState,
    headers: &HeaderMap,
    perm: &str,
) -> AppResult<AuthIdentity> {
    let id = require_admin(state, headers).await?;
    if !id.is_root && !id.permissions.contains(perm) {
        return Err(AppError::forbidden("没有该管理功能的访问权限"));
    }
    Ok(id)
}

pub fn get_client_ip(
    state: &AppState,
    headers: &HeaderMap,
    peer: ConnectInfo<SocketAddr>,
) -> String {
    client_ip(&state.cfg, headers, Some(peer.0))
}

pub fn verify_login_json_security(
    state: &AppState,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    role: &str,
    body: &Value,
) -> AppResult<()> {
    let ct = headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !ct.to_lowercase().starts_with("application/json") {
        return Err(AppError::UnsupportedMediaType(
            "请求体必须为 application/json".to_string(),
        ));
    }
    check_browser_origin(&state.cfg, headers, peer)?;
    let has_browser_signal = headers.contains_key(http::header::ORIGIN)
        || headers.contains_key("sec-fetch-site")
        || body.get("login_csrf").is_some();
    if has_browser_signal {
        let sess = load_session_map(state, headers);
        let expected = sess
            .get(&format!("login_csrf_{role}"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let provided = body
            .get("login_csrf")
            .and_then(Value::as_str)
            .unwrap_or("");
        if expected.is_empty() || provided != expected {
            return Err(AppError::forbidden("登录校验已过期，请刷新页面重试"));
        }
    }
    Ok(())
}
