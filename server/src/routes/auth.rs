use crate::auth::security::hash_rate_key;
use crate::auth::session;
use crate::error::{AppError, AppResult};
use crate::permissions;
use crate::routes::helpers::{
    attach_admin_cookie, attach_session_cookie, clear_admin_cookie, get_client_ip,
    load_session_map, require_admin, require_member, resolve_admin, resolve_member,
    verify_login_json_security,
};
use crate::services::{admin_store, member_store, operation_log};
use crate::state::AppState;
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

// ======================== Health & Readiness ========================

pub async fn healthz() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

pub async fn readyz(State(state): State<Arc<AppState>>) -> Response {
    match state.db.health_check().await {
        Ok(()) => (StatusCode::OK, Json(json!({ "status": "ready" }))).into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "unavailable", "detail": "database unavailable" })),
        )
            .into_response(),
    }
}

pub async fn metrics_handler(State(state): State<Arc<AppState>>) -> Response {
    if !state.cfg.metrics_enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (size, idle) = state.db.pool_stats();
    let body = state.metrics.render_prometheus(size, idle);
    (
        StatusCode::OK,
        [(
            http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
        .into_response()
}

// ======================== Member Auth ========================

pub async fn member_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    peer: ConnectInfo<SocketAddr>,
) -> AppResult<Json<Value>> {
    let clock = state.system_clock.load();
    let rules = state.duty_settings.load();
    let ip = get_client_ip(&state, &headers, peer);
    let access = crate::services::settings::load_checkin_access(&state.db).await?.status_json(&ip);
    if let Some(id) = resolve_member(&state, &headers).await? {
        let mut perms: Vec<String> = id.permissions.into_iter().collect();
        perms.sort();
        Ok(Json(json!({
            "logged_in": true,
            "username": id.username,
            "permissions": perms,
            "now": clock.public_json(),
            "rules": *rules,
            "network_access": access,
        })))
    } else {
        Ok(Json(json!({
            "logged_in": false,
            "username": "",
            "permissions": [],
            "now": clock.public_json(),
            "rules": *rules,
            "network_access": access,
        })))
    }
}

pub async fn member_login(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    peer: ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> AppResult<Response> {
    verify_login_json_security(&state, &headers, Some(peer.0), "member", &body)?;
    let username_raw = body
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let password = body.get("password").and_then(Value::as_str).unwrap_or("");
    if username_raw.is_empty() || password.is_empty() {
        return Err(AppError::bad_request("请输入姓名和密码"));
    }

    let ip = get_client_ip(&state, &headers, peer);
    let ip_key = hash_rate_key("member:ip", &ip);
    if state.member_ip_limiter.is_limited(&ip_key) {
        state
            .metrics
            .login_rate_limited_total
            .fetch_add(1, Ordering::Relaxed);
        return Err(AppError::too_many_requests("登录尝试过于频繁，请稍后再试"));
    }

    // Canonical rate-limit key: alias shares bucket with canonical username
    let resolved = member_store::resolve_login_account(&state.db, username_raw).await?;
    let bucket_user = resolved
        .as_ref()
        .map(|a| a.username.as_str())
        .unwrap_or(username_raw);
    let acct_key = hash_rate_key("member:account", bucket_user);
    let acct_limited = state.member_account_limiter.is_limited(&acct_key);

    // Run constant-time PBKDF2 in bounded blocking pool
    let verified =
        member_store::verify_member_login(&state.db, &state.pbkdf2_semaphore, username_raw, password)
            .await?;

    match verified {
        Some((canonical_user, ver)) => {
            state.member_account_limiter.reset(&acct_key);
            let idle_cfg = state.session_idle.load();
            let sid = session::create_session(&state.db, &idle_cfg, "member", &canonical_user, "")
                .await?;
            let _ = operation_log::record(&state.db, &canonical_user, "member", "登录成员端", &ip).await;

            let mut sess = load_session_map(&state, &headers);
            sess.insert("member_username".into(), json!(canonical_user));
            sess.insert("member_version".into(), json!(ver));
            sess.insert("member_sid".into(), json!(sid));

            let mut resp = Json(json!({ "ok": true, "username": canonical_user })).into_response();
            attach_session_cookie(&state, resp.headers_mut(), &sess);
            Ok(resp)
        }
        None => {
            state.member_ip_limiter.record_failure(&ip_key);
            state.member_account_limiter.record_failure(&acct_key);
            if acct_limited || state.member_account_limiter.is_limited(&acct_key) {
                state
                    .metrics
                    .login_rate_limited_total
                    .fetch_add(1, Ordering::Relaxed);
                return Err(AppError::too_many_requests("登录尝试过于频繁，请稍后再试"));
            }
            Err(AppError::unauthorized("姓名或密码不正确"))
        }
    }
}

pub async fn member_logout(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let mut sess = load_session_map(&state, &headers);
    if let Some(sid) = sess.get("member_sid").and_then(Value::as_str).map(String::from) {
        let _ = session::revoke_session(&state.db, &sid).await;
    }
    sess.remove("member_username");
    sess.remove("member_version");
    sess.remove("member_sid");
    let mut resp = Json(json!({ "ok": true })).into_response();
    attach_session_cookie(&state, resp.headers_mut(), &sess);
    Ok(resp)
}

pub async fn member_change_password(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Response> {
    let id = require_member(&state, &headers).await?;
    let old_pw = body.get("old_password").and_then(Value::as_str).unwrap_or("");
    let new_pw = body.get("new_password").and_then(Value::as_str).unwrap_or("");
    let new_ver =
        member_store::change_own_password(&state.db, &id.username, old_pw, new_pw).await?;
    let _ = operation_log::record(&state.db, &id.username, "member", "修改密码", "本人修改密码").await;

    let mut sess = load_session_map(&state, &headers);
    sess.insert("member_version".into(), json!(new_ver));
    let mut resp = Json(json!({ "ok": true })).into_response();
    attach_session_cookie(&state, resp.headers_mut(), &sess);
    Ok(resp)
}

// ======================== Admin Auth ========================

pub async fn admin_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    let has_user = admin_store::has_any_admin(&state.db, &state.root_admin).await?;
    let clock = state.system_clock.load();
    let sess = load_session_map(&state, &headers);
    let gate = sess.get("admin_gate").and_then(Value::as_bool).unwrap_or(false);
    if let Some(id) = resolve_admin(&state, &headers).await? {
        let can_grant = id.is_root || id.permissions.contains("permission_groups");
        let mut perms: Vec<String> = id.permissions.into_iter().collect();
        perms.sort();
        Ok(Json(json!({
            "setup": !has_user,
            "logged_in": true,
            "root": id.is_root,
            "gate": gate,
            "username": id.username,
            "permissions": perms,
            "now": clock.public_json(),
            "can_grant": can_grant,
        })))
    } else {
        Ok(Json(json!({
            "setup": !has_user,
            "logged_in": false,
            "root": false,
            "gate": gate,
            "username": "",
            "permissions": [],
            "now": clock.public_json(),
            "can_grant": false,
        })))
    }
}

pub async fn admin_register(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    peer: ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> AppResult<Response> {
    verify_login_json_security(&state, &headers, Some(peer.0), "admin", &body)?;
    if admin_store::has_any_admin(&state.db, &state.root_admin).await? {
        return Err(AppError::forbidden("管理员已初始化"));
    }
    let username = body.get("username").and_then(Value::as_str);
    let password = body.get("password").and_then(Value::as_str).unwrap_or("");
    let data = state.root_admin.create_if_missing(password, username)?;
    let ver = crate::auth::session_version(&data.password);
    let idle_cfg = state.session_idle.load();
    let sid = session::create_session(&state.db, &idle_cfg, "admin", &data.username, "").await?;
    let _ = operation_log::record(&state.db, &data.username, "admin", "初始化原始管理员", "").await;

    let mut sess = load_session_map(&state, &headers);
    sess.insert("admin_ok".into(), json!(true));
    sess.insert("admin_username".into(), json!(data.username));
    sess.insert("admin_version".into(), json!(ver));
    sess.insert("admin_sid".into(), json!(sid));

    let mut resp = Json(json!({ "ok": true, "username": data.username })).into_response();
    attach_session_cookie(&state, resp.headers_mut(), &sess);
    attach_admin_cookie(&state, resp.headers_mut(), &data.username, &ver, &sid);
    Ok(resp)
}

pub async fn admin_login(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    peer: ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> AppResult<Response> {
    verify_login_json_security(&state, &headers, Some(peer.0), "admin", &body)?;
    let username_raw = body
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let password = body.get("password").and_then(Value::as_str).unwrap_or("");
    if username_raw.is_empty() || password.is_empty() {
        return Err(AppError::bad_request("请输入用户名和密码"));
    }

    let ip = get_client_ip(&state, &headers, peer);
    let ip_key = hash_rate_key("admin:ip", &ip);
    if state.admin_ip_limiter.is_limited(&ip_key) {
        state
            .metrics
            .login_rate_limited_total
            .fetch_add(1, Ordering::Relaxed);
        return Err(AppError::too_many_requests("登录尝试过于频繁，请稍后再试"));
    }
    let acct_key = hash_rate_key("admin:account", username_raw);

    // 1. Check root admin first (offloaded to blocking pool)
    let auth_res = if state.root_admin.is_root(username_raw) {
        let permit = state.pbkdf2_semaphore.try_acquire().map_err(|_| {
            AppError::ServiceUnavailable("当前登录请求过多，请稍后重试".to_string(), Some(1))
        })?;
        let data_opt = state.root_admin.get();
        let u = username_raw.to_string();
        let pw = password.to_string();
        let res = tokio::task::spawn_blocking(move || {
            let stored = data_opt
                .as_ref()
                .map(|d| d.password.as_str())
                .unwrap_or(crate::auth::DUMMY_HASH);
            if crate::auth::verify_password(&pw, stored) {
                data_opt.map(|d| (u, crate::auth::session_version(&d.password)))
            } else {
                None
            }
        })
        .await
        .unwrap_or(None);
        drop(permit);
        res
    } else {
        // 2. Check member_accounts (by username or student_id) with admin permissions
        let m_res = member_store::verify_member_login(
            &state.db,
            &state.pbkdf2_semaphore,
            username_raw,
            password,
        )
        .await?;
        if let Some((canon, ver)) = m_res {
            let perms = permissions::permissions_of(&state.db, &state.root_admin, &canon).await?;
            if permissions::has_admin_access(&perms) {
                Some((canon, ver))
            } else {
                None
            }
        } else {
            None
        }
    };

    match auth_res {
        Some((canon_user, ver)) => {
            state.admin_account_limiter.reset(&acct_key);
            let idle_cfg = state.session_idle.load();
            let sid = session::create_session(&state.db, &idle_cfg, "admin", &canon_user, "").await?;
            let _ = operation_log::record(&state.db, &canon_user, "admin", "登录管理端", &ip).await;

            let mut sess = load_session_map(&state, &headers);
            sess.insert("admin_ok".into(), json!(true));
            sess.insert("admin_username".into(), json!(canon_user));
            sess.insert("admin_version".into(), json!(ver));
            sess.insert("admin_sid".into(), json!(sid));

            let mut resp = Json(json!({ "ok": true, "username": canon_user })).into_response();
            attach_session_cookie(&state, resp.headers_mut(), &sess);
            attach_admin_cookie(&state, resp.headers_mut(), &canon_user, &ver, &sid);
            Ok(resp)
        }
        None => {
            state.admin_ip_limiter.record_failure(&ip_key);
            state.admin_account_limiter.record_failure(&acct_key);
            if state.admin_account_limiter.is_limited(&acct_key) {
                state
                    .metrics
                    .login_rate_limited_total
                    .fetch_add(1, Ordering::Relaxed);
                return Err(AppError::too_many_requests("登录尝试过于频繁，请稍后再试"));
            }
            Err(AppError::unauthorized("姓名或密码不正确"))
        }
    }
}

pub async fn admin_logout(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Response> {
    // Only write operation_log if currently a valid authenticated admin (matches test_reported_security_fixes!)
    if let Some(id) = resolve_admin(&state, &headers).await? {
        let _ = session::revoke_session(&state.db, &id.sid).await;
        let _ = operation_log::record(&state.db, &id.username, "admin", "退出管理端", "").await;
    }
    let mut sess = load_session_map(&state, &headers);
    if let Some(sid) = sess.get("admin_sid").and_then(Value::as_str).map(String::from) {
        let _ = session::revoke_session(&state.db, &sid).await;
    }
    sess.remove("admin_ok");
    sess.remove("admin_username");
    sess.remove("admin_version");
    sess.remove("admin_sid");

    let mut resp = Json(json!({ "ok": true })).into_response();
    attach_session_cookie(&state, resp.headers_mut(), &sess);
    clear_admin_cookie(&state, resp.headers_mut());
    Ok(resp)
}

pub async fn admin_change_password(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Response> {
    let id = require_admin(&state, &headers).await?;
    // Self-only password change (matches test_reported_security_fixes!)
    if let Some(target) = body.get("username").and_then(Value::as_str).map(str::trim) {
        if !target.is_empty() && target != id.username {
            return Err(AppError::forbidden("只能修改本人的密码"));
        }
    }
    let old_pw = body.get("old_password").and_then(Value::as_str).unwrap_or("");
    let new_pw = body.get("new_password").and_then(Value::as_str).unwrap_or("");
    let new_ver = if id.is_root {
        state.root_admin.change_password(Some(old_pw), new_pw)?
    } else {
        member_store::change_own_password(&state.db, &id.username, old_pw, new_pw).await?
    };
    let _ = operation_log::record(&state.db, &id.username, "admin", "修改密码", "本人修改密码").await;

    let mut sess = load_session_map(&state, &headers);
    sess.insert("admin_version".into(), json!(new_ver));
    let mut resp = Json(json!({ "ok": true })).into_response();
    attach_session_cookie(&state, resp.headers_mut(), &sess);
    attach_admin_cookie(&state, resp.headers_mut(), &id.username, &new_ver, &id.sid);
    Ok(resp)
}

pub async fn admin_root_password(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Response> {
    let id = require_admin(&state, &headers).await?;
    if !id.is_root {
        return Err(AppError::forbidden("仅原始管理员可执行此操作"));
    }
    let old_pw = body.get("old_password").and_then(Value::as_str);
    let new_pw = body
        .get("password")
        .or_else(|| body.get("new_password"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let _new_ver = state.root_admin.change_password(old_pw, new_pw)?;
    let _ = operation_log::record(&state.db, &id.username, "admin", "修改原始管理员密码", "").await;

    // Deliberately do NOT update session cookie so root admin must re-login with new password
    Ok(Json(json!({ "ok": true })).into_response())
}

// ======================== Session Idle, Heartbeat & Attendance Live ========================

#[derive(Deserialize)]
pub struct RoleQuery {
    #[serde(default = "default_member_role")]
    pub role: String,
}
fn default_member_role() -> String {
    "member".to_string()
}

pub async fn session_idle(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<RoleQuery>,
) -> AppResult<Json<Value>> {
    let now = session::now_unix_f64();
    let idle_cfg = state.session_idle.load();
    let id = if q.role == "admin" {
        resolve_admin(&state, &headers).await?
    } else {
        resolve_member(&state, &headers).await?
    };
    let Some(auth) = id else {
        return Ok(Json(json!({
            "logged_in": false,
            "server_now": now,
            "expires_at": null,
        })));
    };
    let st = session::get_valid_session(&state.db, &idle_cfg, &auth.sid, auth.role, &auth.username)
        .await?;
    match st {
        Some(s) => Ok(Json(json!({
            "logged_in": true,
            "server_now": now,
            "expires_at": s.expires_at,
        }))),
        None => Ok(Json(json!({
            "logged_in": false,
            "server_now": now,
            "expires_at": null,
        }))),
    }
}

pub async fn session_activity(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<RoleQuery>,
    body: Option<Json<Value>>,
) -> AppResult<Json<Value>> {
    let idle_cfg = state.session_idle.load();
    let auth = if q.role == "admin" {
        require_admin(&state, &headers).await?
    } else {
        require_member(&state, &headers).await?
    };
    let activity_at = body
        .and_then(|Json(v)| v.get("activity_at").and_then(Value::as_f64));
    let expires_at = session::touch_session(
        &state.db,
        &idle_cfg,
        &auth.sid,
        auth.role,
        &auth.username,
        activity_at,
    )
    .await?
    .ok_or_else(|| AppError::unauthorized("会话已失效"))?;
    Ok(Json(json!({
        "ok": true,
        "server_now": session::now_unix_f64(),
        "expires_at": expires_at,
    })))
}

/// Optimized heartbeat: 1 atomic UPDATE instead of 8-9 DB reads + 1 global-locked write!
pub async fn session_heartbeat(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<RoleQuery>,
) -> AppResult<Json<Value>> {
    let idle_cfg = state.session_idle.load();
    let auth = if q.role == "admin" {
        require_admin(&state, &headers).await?
    } else {
        require_member(&state, &headers).await?
    };
    let ok = session::heartbeat_session(&state.db, &idle_cfg, &auth.sid, auth.role, &auth.username)
        .await?;
    if !ok {
        return Err(AppError::unauthorized("会话已超时"));
    }
    Ok(Json(json!({
        "ok": true,
        "timeout_seconds": idle_cfg.response_timeout(auth.role),
    })))
}

#[derive(Deserialize)]
pub struct LiveQuery {
    #[serde(default = "default_member_role")]
    pub role: String,
    #[serde(default)]
    pub after: String,
}

/// Event-driven attendance long-poll using `tokio::sync::watch`:
/// Accepts string `after` (including empty string `""` on initial poll) and returns string `revision`.
pub async fn attendance_live(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<LiveQuery>,
) -> AppResult<Json<Value>> {
    let authorize = |st: Arc<AppState>, hdrs: HeaderMap, role: String| async move {
        if role == "admin" {
            let id = require_admin(&st, &hdrs).await?;
            if !id.is_root && !id.permissions.contains("overview") {
                return Err(AppError::forbidden("没有概览访问权限"));
            }
        } else {
            require_member(&st, &hdrs).await?;
        }
        Ok(())
    };
    authorize(state.clone(), headers.clone(), q.role.clone()).await?;

    let after_num = q.after.trim().parse::<i64>().unwrap_or(-1);
    let current = state.current_attendance_revision();
    if current > after_num {
        return Ok(Json(json!({ "revision": current.to_string() })));
    }

    let _permit = state.long_poll_semaphore.try_acquire().map_err(|_| {
        AppError::ServiceUnavailable("长轮询连接数已达上限".to_string(), Some(2))
    })?;
    state
        .metrics
        .long_poll_active
        .fetch_add(1, Ordering::Relaxed);
    struct LpGuard(Arc<AppState>);
    impl Drop for LpGuard {
        fn drop(&mut self) {
            self.0
                .metrics
                .long_poll_active
                .fetch_sub(1, Ordering::Relaxed);
        }
    }
    let _guard = LpGuard(state.clone());

    let mut rx = state.attendance_rx.clone();
    let _ = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if *rx.borrow_and_update() > after_num {
                break;
            }
            if rx.changed().await.is_err() {
                break;
            }
        }
    })
    .await;

    // Re-authorize after wait so revoked sessions/permissions never receive updates
    authorize(state.clone(), headers, q.role).await?;
    let rev = state.current_attendance_revision();
    Ok(Json(json!({ "revision": rev.to_string() })))
}
