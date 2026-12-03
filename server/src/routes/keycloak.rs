use crate::auth::session;
use crate::error::{AppError, AppResult};
use crate::permissions;
use crate::routes::helpers::{attach_admin_cookie, attach_session_cookie, load_session_map};
use crate::services::{keycloak, member_store, operation_log};
use crate::state::AppState;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Json;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

pub async fn kc_status(State(state): State<Arc<AppState>>) -> Json<Value> {
    let sso = state.sso_settings.load();
    Json(json!({
        "enabled": sso.is_ready(),
    }))
}

#[derive(Deserialize)]
pub struct StartQuery {
    pub target: Option<String>,
    pub role: Option<String>,
    pub next: Option<String>,
}

pub async fn kc_start(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<StartQuery>,
) -> AppResult<Response> {
    let sso = state.sso_settings.load();
    if !sso.is_ready() {
        return Err(AppError::bad_request("单点登录未启用或配置不完整"));
    }
    let disc = state
        .oidc_cache
        .get_discovery(&state.http_client, &sso.issuer, false)
        .await?;
    let target_val = q.target.as_deref().or(q.role.as_deref()).unwrap_or("member");
    let role = if target_val == "admin" { "admin" } else { "member" };
    let next_path = q.next.unwrap_or_else(|| {
        if role == "admin" {
            format!("/{}", state.admin_path.load())
        } else {
            "/".to_string()
        }
    });

    let (flow_id, state_tok, nonce, verifier) =
        keycloak::create_flow(&state.db, role, &next_path).await?;
    let challenge = keycloak::pkce_challenge(&verifier);

    let enc = |s: &str| utf8_percent_encode(s, NON_ALPHANUMERIC).to_string();
    let auth_url = format!(
        "{}?response_type=code&client_id={}&redirect_uri={}&scope=openid%20profile&state={}&nonce={}&code_challenge={}&code_challenge_method=S256",
        disc.authorization_endpoint,
        enc(&sso.client_id),
        enc(&sso.redirect_uri),
        enc(&state_tok),
        enc(&nonce),
        enc(&challenge),
    );

    let mut sess = load_session_map(&state, &headers);
    sess.insert("keycloak_flow".into(), json!(flow_id));
    let mut resp = Redirect::temporary(&auth_url).into_response();
    attach_session_cookie(&state, resp.headers_mut(), &sess);
    Ok(resp)
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
}

pub async fn kc_callback(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> AppResult<Response> {
    if let Some(err) = q.error {
        return Err(AppError::unauthorized(format!("SSO 登录被取消或失败: {err}")));
    }
    let sess = load_session_map(&state, &headers);
    let flow_id = sess
        .get("keycloak_flow")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut flow = keycloak::load_flow(&state.db, flow_id)
        .await?
        .ok_or_else(|| AppError::unauthorized("SSO 登录状态已过期，请重新登录"))?;
    if flow.get("state").and_then(Value::as_str) != q.state.as_deref() {
        return Err(AppError::unauthorized("SSO state 校验失败"));
    }
    let code = q
        .code
        .as_deref()
        .ok_or_else(|| AppError::bad_request("缺少授权码"))?;
    let verifier = flow.get("verifier").and_then(Value::as_str).unwrap_or("");
    let nonce = flow.get("nonce").and_then(Value::as_str).unwrap_or("");

    let sso = state.sso_settings.load();
    let claims = keycloak::exchange_and_verify(
        &state.http_client,
        &state.oidc_cache,
        &sso,
        code,
        verifier,
        nonce,
    )
    .await?;

    let sub = claims
        .get("sub")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::unauthorized("ID Token 缺少 sub"))?;
    let sso_username = claims
        .get(&sso.username_claim)
        .or_else(|| claims.get("preferred_username"))
        .and_then(Value::as_str)
        .unwrap_or(sub)
        .to_string();
    let ikey = keycloak::identity_key(&sso.issuer, sub);

    // Check existing binding
    let link = state
        .db
        .fetch_optional(
            "SELECT username FROM keycloak_links WHERE identity_key=?",
            &[ikey.clone().into()],
        )
        .await?;

    let role = flow.get("role").and_then(Value::as_str).unwrap_or("member");
    let next_path = flow
        .get("next")
        .and_then(Value::as_str)
        .unwrap_or("/")
        .to_string();

    if let Some(row) = link {
        let username = row.get_str("username");
        let acc = member_store::resolve_login_account(&state.db, &username)
            .await?
            .filter(|a| a.active)
            .ok_or_else(|| AppError::forbidden("关联的本地账号不存在或已停用"))?;
        let ver = crate::auth::session_version(&acc.password);
        let idle_cfg = state.session_idle.load();
        if role == "admin" {
            let perms =
                permissions::permissions_of(&state.db, &state.root_admin, &acc.username).await?;
            if !permissions::has_admin_access(&perms) {
                return Err(AppError::forbidden("该账号没有管理端访问权限"));
            }
            let sid =
                session::create_session(&state.db, &idle_cfg, "admin", &acc.username, &ikey)
                    .await?;
            let _ = keycloak::delete_flow(&state.db, flow_id).await;
            let _ = operation_log::record(&state.db, &acc.username, "admin", "SSO 登录管理端", &sso_username).await;
            let mut new_sess = sess.clone();
            new_sess.remove("keycloak_flow");
            new_sess.insert("admin_ok".into(), json!(true));
            new_sess.insert("admin_username".into(), json!(acc.username));
            new_sess.insert("admin_version".into(), json!(ver));
            new_sess.insert("admin_sid".into(), json!(sid));
            let mut resp = Redirect::temporary(&next_path).into_response();
            attach_session_cookie(&state, resp.headers_mut(), &new_sess);
            attach_admin_cookie(&state, resp.headers_mut(), &acc.username, &ver, &sid);
            return Ok(resp);
        } else {
            let sid =
                session::create_session(&state.db, &idle_cfg, "member", &acc.username, &ikey)
                    .await?;
            let _ = keycloak::delete_flow(&state.db, flow_id).await;
            let _ = operation_log::record(&state.db, &acc.username, "member", "SSO 登录成员端", &sso_username).await;
            let mut new_sess = sess.clone();
            new_sess.remove("keycloak_flow");
            new_sess.insert("member_username".into(), json!(acc.username));
            new_sess.insert("member_version".into(), json!(ver));
            new_sess.insert("member_sid".into(), json!(sid));
            let mut resp = Redirect::temporary(&next_path).into_response();
            attach_session_cookie(&state, resp.headers_mut(), &new_sess);
            return Ok(resp);
        }
    }

    // Not bound yet -> redirect to /auth/keycloak/bind
    flow["stage"] = json!("binding");
    flow["issuer"] = json!(sso.issuer);
    flow["subject"] = json!(sub);
    flow["identity_key"] = json!(ikey);
    flow["sso_username"] = json!(sso_username);
    keycloak::update_flow(&state.db, flow_id, &flow).await?;
    Ok(Redirect::temporary("/auth/keycloak/bind").into_response())
}

pub async fn kc_binding(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    let sess = load_session_map(&state, &headers);
    let flow_id = sess
        .get("keycloak_flow")
        .and_then(Value::as_str)
        .unwrap_or("");
    let flow = keycloak::load_flow(&state.db, flow_id)
        .await?
        .ok_or_else(|| AppError::unauthorized("绑定会话已过期"))?;
    Ok(Json(json!({
        "sso_username": flow.get("sso_username").and_then(Value::as_str).unwrap_or(""),
        "csrf_token": flow.get("csrf_token").and_then(Value::as_str).unwrap_or(""),
        "role": flow.get("role").and_then(Value::as_str).unwrap_or("member"),
    })))
}

pub async fn kc_verify(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let sess = load_session_map(&state, &headers);
    let flow_id = sess
        .get("keycloak_flow")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut flow = keycloak::load_flow(&state.db, flow_id)
        .await?
        .ok_or_else(|| AppError::unauthorized("绑定会话已过期"))?;
    if flow.get("csrf_token").and_then(Value::as_str)
        != body.get("csrf_token").and_then(Value::as_str)
    {
        return Err(AppError::forbidden("CSRF 校验失败"));
    }
    let username = body.get("username").and_then(Value::as_str).unwrap_or("");
    let password = body.get("password").and_then(Value::as_str).unwrap_or("");
    let (canon, ver) = member_store::verify_member_login(
        &state.db,
        &state.pbkdf2_semaphore,
        username,
        password,
    )
    .await?
    .ok_or_else(|| AppError::unauthorized("本地账号或密码不正确"))?;

    let sso_username = flow
        .get("sso_username")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    flow["verified_username"] = json!(canon);
    flow["verified_version"] = json!(ver);
    keycloak::update_flow(&state.db, flow_id, &flow).await?;
    Ok(Json(json!({
        "ok": true,
        "sso_username": sso_username,
        "local_username": canon,
    })))
}

pub async fn kc_confirm(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Response> {
    let mut sess = load_session_map(&state, &headers);
    let flow_id = sess
        .get("keycloak_flow")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let flow = keycloak::load_flow(&state.db, &flow_id)
        .await?
        .ok_or_else(|| AppError::unauthorized("绑定会话已过期"))?;
    if flow.get("csrf_token").and_then(Value::as_str)
        != body.get("csrf_token").and_then(Value::as_str)
    {
        return Err(AppError::forbidden("CSRF 校验失败"));
    }
    let username = flow
        .get("verified_username")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::bad_request("请先验证本地账号"))?;
    let ver = flow
        .get("verified_version")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ikey = flow.get("identity_key").and_then(Value::as_str).unwrap_or("");
    let issuer = flow.get("issuer").and_then(Value::as_str).unwrap_or("");
    let subject = flow.get("subject").and_then(Value::as_str).unwrap_or("");
    let sso_username = flow.get("sso_username").and_then(Value::as_str).unwrap_or("");
    let now_iso = state.system_clock.load().now_iso();

    state
        .db
        .execute(
            "INSERT INTO keycloak_links(identity_key, issuer, subject, username, account_key, linked_at) VALUES(?,?,?,?,?,?)",
            &[
                ikey.into(),
                issuer.into(),
                subject.into(),
                username.into(),
                sso_username.into(),
                now_iso.into(),
            ],
        )
        .await?;
    let _ = state
        .db
        .execute(
            "UPDATE member_accounts SET sso_id=?, sso_auto_link_blocked=0 WHERE username=?",
            &[sso_username.into(), username.into()],
        )
        .await;
    let _ = keycloak::delete_flow(&state.db, &flow_id).await;

    let role = flow.get("role").and_then(Value::as_str).unwrap_or("member");
    let next = flow.get("next").and_then(Value::as_str).unwrap_or("/");
    let idle_cfg = state.session_idle.load();
    let sid = session::create_session(&state.db, &idle_cfg, role, username, ikey).await?;
    let _ = operation_log::record(&state.db, username, role, "绑定 SSO 账号", sso_username).await;

    sess.remove("keycloak_flow");
    let mut resp = (
        StatusCode::OK,
        Json(json!({ "ok": true, "redirect": next })),
    )
        .into_response();
    if role == "admin" {
        sess.insert("admin_ok".into(), json!(true));
        sess.insert("admin_username".into(), json!(username));
        sess.insert("admin_version".into(), json!(ver));
        sess.insert("admin_sid".into(), json!(sid));
        attach_admin_cookie(&state, resp.headers_mut(), username, ver, &sid);
    } else {
        sess.insert("member_username".into(), json!(username));
        sess.insert("member_version".into(), json!(ver));
        sess.insert("member_sid".into(), json!(sid));
    }
    attach_session_cookie(&state, resp.headers_mut(), &sess);
    Ok(resp)
}
