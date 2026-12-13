use crate::auth::session::{save_idle_config, SessionIdleConfig};
use crate::config::APP_VERSION;
use crate::error::{AppError, AppResult};
use crate::permissions::{self, DEFAULT_GROUP};
use crate::routes::helpers::{get_client_ip, require_admin, require_admin_perm};
use crate::services::{
    admin_store, data_admin, keycloak, member_store, operation_log, push_reports, settings, weekly,
};
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;

// ======================== Members & Student IDs ========================

pub async fn admin_members_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "members").await?;
    let accounts = member_store::list_accounts(&state.db, &state.root_admin).await?;
    let groups = permissions::list_groups(&state.db).await?;
    let can_grant = adm.is_root || adm.permissions.contains("permission_groups");
    Ok(Json(json!({
        "items": accounts,
        "groups": groups,
        "me": adm.username,
        "can_grant": can_grant,
    })))
}

pub async fn admin_member_add(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "members").await?;
    let can_grant = adm.is_root || adm.permissions.contains("permission_groups");
    if !can_grant && permissions::default_group_is_privileged(&state.db).await? {
        return Err(AppError::forbidden("默认权限组包含管理权限，无权创建账号"));
    }
    let username = body.get("username").and_then(Value::as_str).unwrap_or("");
    let password = body.get("password").and_then(Value::as_str);
    let sid = member_store::validate_student_id(body.get("student_id").unwrap_or(&Value::Null))?;
    let group_id = body.get("group_id").and_then(Value::as_str);
    if group_id.is_some() && !can_grant {
        return Err(AppError::forbidden("无权指定权限组"));
    }
    member_store::create_member(&state.db, &state.root_admin, username, password, &sid, group_id)
        .await?;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "新增成员", username.trim()).await;
    Ok(Json(json!({ "ok": true })))
}

pub async fn admin_member_update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "members").await?;
    let username = body
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if username.is_empty() {
        return Err(AppError::bad_request("缺少用户名"));
    }
    let reset_pw = body
        .get("reset_password")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if reset_pw && username == adm.username {
        return Err(AppError::forbidden("不能重置自己的密码"));
    }
    if !permissions::may_manage_account(&state.db, &state.root_admin, &adm.username, username)
        .await?
    {
        return Err(AppError::forbidden("无权管理该账号"));
    }
    let active = body.get("active").and_then(Value::as_bool);
    member_store::update_member(&state.db, username, active, reset_pw).await?;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "更新成员状态", username).await;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct UsernameQuery {
    pub username: Option<String>,
}

pub async fn admin_member_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<UsernameQuery>,
    body: Option<Json<Value>>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "members").await?;
    let username = q
        .username
        .as_deref()
        .or_else(|| body.as_ref().and_then(|Json(v)| v.get("username").and_then(Value::as_str)))
        .unwrap_or("")
        .trim()
        .to_string();
    if username.is_empty() {
        return Err(AppError::bad_request("缺少用户名"));
    }
    if username == adm.username {
        return Err(AppError::forbidden("不能删除当前登录账号"));
    }
    if !permissions::may_manage_account(&state.db, &state.root_admin, &adm.username, &username)
        .await?
    {
        return Err(AppError::forbidden("无权删除该账号"));
    }
    member_store::delete_member(&state.db, &username).await?;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "删除成员", &username).await;
    Ok(Json(json!({ "ok": true })))
}

pub async fn admin_member_permissions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "members").await?;
    if !adm.is_root && !adm.permissions.contains("permission_groups") {
        return Err(AppError::forbidden("需要权限组管理权限"));
    }
    let username = body
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let group_id = body
        .get("group_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if state.root_admin.is_root(username) {
        return Err(AppError::forbidden("不能修改原始管理员的权限组"));
    }
    member_store::set_member_group(&state.db, username, group_id).await?;
    let perms: Vec<String> = permissions::permissions_of(&state.db, &state.root_admin, username)
        .await?
        .into_iter()
        .collect();
    let _ = operation_log::record(
        &state.db,
        &adm.username,
        "admin",
        "修改成员权限组",
        &format!("{username} -> {group_id}"),
    )
    .await;
    Ok(Json(json!({
        "ok": true,
        "username": username,
        "group_id": group_id,
        "permissions": perms,
    })))
}

pub async fn admin_member_student_id(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "members").await?;
    let username = body
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !permissions::may_manage_account(&state.db, &state.root_admin, &adm.username, username)
        .await?
    {
        return Err(AppError::forbidden("无权修改该成员编号"));
    }
    let sid = member_store::validate_student_id(body.get("student_id").unwrap_or(&Value::Null))?;
    member_store::set_member_student_id(&state.db, &state.root_admin, username, &sid).await?;
    let _ = operation_log::record(
        &state.db,
        &adm.username,
        "admin",
        "修改成员编号",
        &format!("{username} -> {sid}"),
    )
    .await;
    Ok(Json(json!({ "ok": true, "username": username, "student_id": sid })))
}

pub async fn admin_member_sso_unlink(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<UsernameQuery>,
    body: Option<Json<Value>>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "members").await?;
    let username = q
        .username
        .as_deref()
        .or_else(|| body.as_ref().and_then(|Json(v)| v.get("username").and_then(Value::as_str)))
        .unwrap_or("")
        .trim()
        .to_string();
    if username.is_empty() {
        return Err(AppError::bad_request("缺少用户名"));
    }
    if !permissions::may_manage_account(&state.db, &state.root_admin, &adm.username, &username)
        .await?
    {
        return Err(AppError::forbidden("无权解绑该账号 SSO"));
    }
    keycloak::unlink_member_sso(&state.db, &username).await?;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "解绑成员 SSO", &username).await;
    Ok(Json(json!({ "ok": true, "username": username })))
}

async fn collect_active_roster_and_shift_names(state: &AppState) -> AppResult<HashSet<String>> {
    let roster = weekly::load_roster(&state.db, &state.cfg.data_dir).await?;
    let mut keep: HashSet<String> = weekly::extract_roster_names(&roster).into_iter().collect();
    let att_rows = state
        .db
        .fetch_all(
            "SELECT DISTINCT a.name FROM attendance a JOIN shifts s ON s.id=a.shift_id",
            &[],
        )
        .await
        .unwrap_or_default();
    for r in att_rows {
        let n = r.get_str("name");
        if !n.is_empty() {
            keep.insert(n);
        }
    }
    Ok(keep)
}

pub async fn admin_members_provision(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    let adm = require_admin(&state, &headers).await?;
    if !adm.is_root
        && !adm.permissions.contains("members")
        && !adm.permissions.contains("weekly")
    {
        return Err(AppError::forbidden("无权补齐成员账号"));
    }
    if !adm.is_root
        && !adm.permissions.contains("permission_groups")
        && permissions::default_group_is_privileged(&state.db).await?
    {
        return Err(AppError::forbidden("默认权限组包含管理权限，无权补齐账号"));
    }
    let names: Vec<String> = collect_active_roster_and_shift_names(&state)
        .await?
        .into_iter()
        .collect();
    let total_names = names.len();
    let created = member_store::create_missing_members(&state.db, &state.root_admin, &names).await?;
    let created_count = created.len();
    let _ = operation_log::record(
        &state.db,
        &adm.username,
        "admin",
        "补齐名单账号",
        &format!("新增 {created_count} 个"),
    )
    .await;
    Ok(Json(json!({
        "created": created_count,
        "existing": total_names.saturating_sub(created_count),
    })))
}

pub async fn admin_members_cleanup(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "members").await?;
    if permissions::default_group_is_privileged(&state.db).await? {
        return Ok(Json(json!({ "deleted": 0, "usernames": [] })));
    }
    let keep = collect_active_roster_and_shift_names(&state).await?;
    let accounts = member_store::list_accounts(&state.db, &state.root_admin).await?;
    let mut removed = Vec::new();
    for a in accounts {
        let u = a["username"].as_str().unwrap_or("");
        let gid = a["group_id"].as_str().unwrap_or(DEFAULT_GROUP);
        let is_adm = a["is_admin"].as_bool().unwrap_or(false);
        if gid == DEFAULT_GROUP && !keep.contains(u) && !is_adm && u != adm.username {
            let _ = member_store::delete_member(&state.db, u).await;
            removed.push(u.to_string());
        }
    }
    let deleted = removed.len();
    let _ = operation_log::record(
        &state.db,
        &adm.username,
        "admin",
        "清理非名单成员",
        &format!("清理 {deleted} 个"),
    )
    .await;
    Ok(Json(json!({ "deleted": deleted, "usernames": removed })))
}

pub async fn export_student_ids(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Response> {
    require_admin_perm(&state, &headers, "members").await?;
    let bytes = member_store::export_student_ids_csv(&state.db, &state.root_admin).await?;
    Ok((
        StatusCode::OK,
        [
            (http::header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (
                http::header::CONTENT_DISPOSITION,
                "attachment; filename=\"member-student-ids.csv\"",
            ),
        ],
        bytes,
    )
        .into_response())
}

pub async fn import_student_ids(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "members").await?;
    let res =
        member_store::import_student_ids_csv(&state.db, &state.root_admin, &adm.username, &body)
            .await?;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "导入学号名单", "").await;
    Ok(Json(res))
}

pub async fn replace_student_ids(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "members").await?;
    let items = body
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| AppError::bad_request("缺少替换列表"))?;
    let mut updated = 0usize;
    let mut skipped = 0usize;
    let mut unmatched = 0usize;
    let mut conflicts = Vec::new();

    for item in items {
        let u = item
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let incoming = member_store::validate_student_id(
            item.get("student_id")
                .or_else(|| item.get("incoming"))
                .unwrap_or(&Value::Null),
        )?;
        let expected_orig = item.get("original_id").and_then(Value::as_str);

        let cur_row = state
            .db
            .fetch_optional(
                "SELECT student_id FROM member_accounts WHERE username=?",
                &[u.into()],
            )
            .await?;
        let Some(row) = cur_row else {
            unmatched += 1;
            continue;
        };
        let cur_sid = row.get_str("student_id");
        if incoming.is_empty() || incoming == cur_sid {
            skipped += 1;
            continue;
        }
        if let Some(exp) = expected_orig {
            if cur_sid != exp {
                conflicts.push(json!({
                    "username": u,
                    "original_id": cur_sid,
                    "student_id": incoming,
                    "reason": "该账号编号已被其他人修改",
                }));
                continue;
            }
        }
        if !permissions::may_manage_account(&state.db, &state.root_admin, &adm.username, u).await? {
            conflicts.push(json!({
                "username": u,
                "original_id": cur_sid,
                "student_id": incoming,
                "reason": "没有修改该账号的权限",
            }));
            continue;
        }
        if let Err(e) =
            member_store::set_member_student_id(&state.db, &state.root_admin, u, &incoming).await
        {
            conflicts.push(json!({
                "username": u,
                "original_id": cur_sid,
                "student_id": incoming,
                "reason": e.to_string(),
            }));
            continue;
        }
        updated += 1;
    }

    let _ = operation_log::record(
        &state.db,
        &adm.username,
        "admin",
        "确认替换学号冲突",
        &format!("更新 {updated} 条"),
    )
    .await;
    Ok(Json(json!({
        "updated": updated,
        "skipped": skipped,
        "unmatched": unmatched,
        "conflicts": conflicts,
    })))
}

// ======================== Permission Groups ========================

pub async fn permission_groups_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "permission_groups").await?;
    let groups = permissions::list_groups(&state.db).await?;
    Ok(Json(json!({
        "items": groups,
        "tree": permissions::permission_tree_json(),
    })))
}

pub async fn permission_group_create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "permission_groups").await?;
    let name = body.get("name").and_then(Value::as_str).unwrap_or("");
    let perms: Vec<String> = body
        .get("permissions")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let grp = permissions::create_group(&state.db, name, &perms).await?;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "新增权限组", &grp.name).await;
    Ok(Json(json!(grp)))
}

pub async fn permission_group_update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(group_id): Path<String>,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "permission_groups").await?;
    let name = body.get("name").and_then(Value::as_str);
    let perms: Option<Vec<String>> = body.get("permissions").and_then(Value::as_array).map(|a| {
        a.iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect()
    });
    let grp = permissions::update_group(&state.db, &group_id, name, perms.as_deref()).await?;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "修改权限组", &grp.name).await;
    Ok(Json(json!(grp)))
}

pub async fn permission_group_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(group_id): Path<String>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "permission_groups").await?;
    permissions::delete_group(&state.db, &group_id).await?;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "删除权限组", &group_id).await;
    Ok(Json(json!({ "ok": true })))
}

// ======================== Settings: Rules, Clock, Checkin-Access, Session-Timeout, SMTP, SSO, Push ========================

pub async fn admin_rules_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "rules").await?;
    let r = state.duty_settings.load();
    Ok(Json(json!(*r)))
}

pub async fn admin_rules_save(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "rules").await?;
    let saved = settings::save_duty_settings(&state.db, &state.duty_settings, &body).await?;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "修改值班规则", "").await;
    Ok(Json(json!(saved)))
}

pub async fn admin_clock_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "clock").await?;
    Ok(Json(state.system_clock.load().public_json()))
}

pub async fn admin_clock_save(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "clock").await?;
    let saved = settings::save_system_clock(&state.db, &state.system_clock, &body).await?;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "修改系统时间", &saved.mode).await;
    Ok(Json(saved.public_json()))
}

pub async fn network_access_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    peer: ConnectInfo<SocketAddr>,
) -> AppResult<Json<Value>> {
    let ip = get_client_ip(&state, &headers, peer);
    Ok(Json(settings::load_checkin_access(&state.db).await?.status_json(&ip)))
}

pub async fn admin_checkin_access_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    peer: ConnectInfo<SocketAddr>,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "checkin_manage").await?;
    let ip = get_client_ip(&state, &headers, peer);
    let cfg = settings::load_checkin_access(&state.db).await?;
    Ok(Json(json!({
        "rules": cfg.to_json(),
        "network_access": cfg.status_json(&ip),
        "amap_picker": std::env::var("AMAP_WEB_KEY").ok().zip(std::env::var("AMAP_JS_CODE").ok())
            .filter(|(key, code)| !key.trim().is_empty() && !code.trim().is_empty())
            .map(|(key, code)| json!({"key": key.trim(), "jscode": code.trim()})),
    })))
}

pub async fn admin_checkin_access_save(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    peer: ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "checkin_manage").await?;
    let saved = settings::save_checkin_access(&state.db, &body).await?;
    let ip = get_client_ip(&state, &headers, peer);
    let _ = operation_log::record(&state.db, &adm.username, "admin", "修改打卡网络设置", "").await;
    Ok(Json(json!({
        "rules": saved.to_json(),
        "network_access": saved.status_json(&ip),
    })))
}

pub async fn admin_session_timeout_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "rules").await?;
    Ok(Json(json!(*state.session_idle.load())))
}

pub async fn admin_session_timeout_save(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<SessionIdleConfig>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "rules").await?;
    let saved = save_idle_config(&state.db, &state.session_idle, body).await?;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "修改会话超时设置", "").await;
    Ok(Json(json!(saved)))
}

pub async fn admin_smtp_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "smtp").await?;
    let cfg = admin_store::load_smtp_config(&state.db).await?;
    Ok(Json(admin_store::smtp_masked_json(&cfg)))
}

pub async fn admin_smtp_save(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "smtp").await?;
    let cfg = admin_store::save_smtp_config(&state.db, &body).await?;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "保存 SMTP 配置", &cfg.host).await;
    Ok(Json(admin_store::smtp_masked_json(&cfg)))
}

pub async fn admin_smtp_test(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "smtp").await?;
    let to = body.get("to").and_then(Value::as_str).unwrap_or("").trim();
    let cfg = admin_store::load_smtp_config(&state.db).await?;
    push_reports::send_email(&cfg, to, "GDUTNIC 排班签到测试邮件", "SMTP 发信配置测试成功。", None).await?;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "发送测试邮件", to).await;
    Ok(Json(json!({ "ok": true, "to": to })))
}

pub async fn admin_sso_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "sso").await?;
    Ok(Json(state.sso_settings.load().masked_json()))
}

pub async fn admin_sso_save(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "sso").await?;
    let saved = settings::save_sso_settings(&state.db, &state.sso_settings, &body).await?;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "修改 SSO 配置", "").await;
    Ok(Json(saved.masked_json()))
}

pub async fn admin_sso_test(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "sso").await?;
    let issuer = body
        .and_then(|Json(v)| v.get("issuer").and_then(Value::as_str).map(String::from))
        .unwrap_or_else(|| state.sso_settings.load().issuer.clone());
    if issuer.trim().is_empty() {
        return Err(AppError::bad_request("请填写 Issuer 地址"));
    }
    let disc = state
        .oidc_cache
        .get_discovery(&state.http_client, &issuer, true)
        .await?;
    Ok(Json(json!({
        "ok": true,
        "message": format!("OIDC 发现成功：{}", disc.issuer),
        "claims": ["preferred_username", "sub", "email", "name"],
        "issuer": disc.issuer,
        "authorization_endpoint": disc.authorization_endpoint,
        "token_endpoint": disc.token_endpoint,
        "jwks_uri": disc.jwks_uri,
    })))
}

pub async fn admin_push_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "push").await?;
    let clock = state.system_clock.load();
    Ok(Json(push_reports::get_push_status(&state.db, &clock).await?))
}

pub async fn admin_push_save(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "push").await?;
    push_reports::save_push_config(&state.db, &body).await?;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "保存消息推送设置", "").await;
    let clock = state.system_clock.load();
    Ok(Json(push_reports::get_push_status(&state.db, &clock).await?))
}

#[derive(Deserialize)]
pub struct PushPreviewQuery {
    pub weeks: Option<i64>,
}

pub async fn admin_push_preview(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<PushPreviewQuery>,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "push").await?;
    let rules = state.duty_settings.load();
    let clock = state.system_clock.load();
    Ok(Json(
        push_reports::build_report_preview(&state.db, q.weeks, &rules, &clock).await?,
    ))
}

// ======================== Logs, Data Admin, Legacy Users & About ========================

#[derive(Deserialize)]
pub struct LogQuery {
    #[serde(default = "default_log_limit")]
    pub limit: i64,
    #[serde(default)]
    pub offset: i64,
    pub actor: Option<String>,
    pub action: Option<String>,
    pub q: Option<String>,
}
fn default_log_limit() -> i64 {
    100
}

pub async fn admin_logs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<LogQuery>,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "logs").await?;
    Ok(Json(
        operation_log::list_entries(
            &state.db,
            q.limit,
            q.offset,
            q.actor.as_deref(),
            q.action.as_deref(),
            q.q.as_deref(),
        )
        .await?,
    ))
}

pub async fn admin_data_tables(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "data").await?;
    let items = data_admin::list_tables(&state.db).await?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Deserialize)]
pub struct DataPreviewQuery {
    #[serde(default = "default_page")]
    pub page: i64,
    pub size: Option<i64>,
    pub page_size: Option<i64>,
    pub q: Option<String>,
}
fn default_page() -> i64 {
    1
}

pub async fn admin_data_preview(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<DataPreviewQuery>,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "data").await?;
    let size = q.size.or(q.page_size).unwrap_or(50);
    Ok(Json(
        data_admin::preview_table(&state.db, &name, q.page, size, q.q.as_deref()).await?,
    ))
}

pub async fn admin_data_update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "data").await?;
    let key = body
        .get("keys")
        .or_else(|| body.get("key"))
        .ok_or_else(|| AppError::bad_request("缺少 keys"))?;
    let values = body
        .get("values")
        .ok_or_else(|| AppError::bad_request("缺少 values"))?;
    data_admin::update_row(&state.db, &name, key, values).await?;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "修改数据表记录", &name).await;
    Ok(Json(json!({ "ok": true })))
}

pub async fn admin_data_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "data").await?;
    let key = body
        .get("keys")
        .or_else(|| body.get("key"))
        .unwrap_or(&body);
    let n = data_admin::delete_row(&state.db, &name, key).await?;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "删除数据表记录", &name).await;
    Ok(Json(json!({ "ok": true, "deleted": n })))
}

pub async fn admin_data_delete_many(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "data").await?;
    let keys = body
        .get("keys")
        .and_then(Value::as_array)
        .ok_or_else(|| AppError::bad_request("缺少 keys"))?;
    let mut deleted = 0u64;
    for k in keys {
        deleted += data_admin::delete_row(&state.db, &name, k).await?;
    }
    let _ = operation_log::record(
        &state.db,
        &adm.username,
        "admin",
        "批量删除数据表记录",
        &format!("{name} ({deleted} 条)"),
    )
    .await;
    Ok(Json(json!({ "ok": true, "deleted": deleted })))
}

pub async fn admin_data_delete_page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "data").await?;
    let page = body.get("page").and_then(Value::as_i64).unwrap_or(1);
    let size = body.get("size").and_then(Value::as_i64).unwrap_or(50);
    let q = body.get("q").and_then(Value::as_str);
    let deleted = data_admin::delete_page(&state.db, &name, page, size, q).await?;
    let _ = operation_log::record(
        &state.db,
        &adm.username,
        "admin",
        "清除当前页数据表记录",
        &format!("{name} ({deleted} 条)"),
    )
    .await;
    Ok(Json(json!({ "ok": true, "deleted": deleted })))
}

pub async fn admin_about(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    let adm = require_admin(&state, &headers).await?;
    let guide = state.wiki.for_permissions(&adm.permissions, adm.is_root);
    Ok(Json(json!({
        "version": APP_VERSION,
        "guide": guide,
    })))
}

// Legacy /api/admin/users endpoints
pub async fn admin_users_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "members").await?;
    let users = admin_store::list_legacy_users(&state.db).await?;
    Ok(Json(json!({ "usernames": users })))
}

pub async fn admin_users_add(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "members").await?;
    let u = body.get("username").and_then(Value::as_str).unwrap_or("");
    let p = body.get("password").and_then(Value::as_str).unwrap_or("");
    admin_store::add_legacy_user(&state.db, u, p).await?;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "新增管理员", u).await;
    let users = admin_store::list_legacy_users(&state.db).await?;
    Ok(Json(json!({ "usernames": users })))
}

pub async fn admin_users_update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "members").await?;
    let u = body.get("username").and_then(Value::as_str).unwrap_or("");
    let p = body.get("password").and_then(Value::as_str).unwrap_or("");
    admin_store::update_legacy_user(&state.db, u, p).await?;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "修改管理员密码", u).await;
    let users = admin_store::list_legacy_users(&state.db).await?;
    Ok(Json(json!({ "ok": true, "username": u, "usernames": users })))
}

pub async fn admin_users_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "members").await?;
    let u = body.get("username").and_then(Value::as_str).unwrap_or("");
    admin_store::delete_legacy_user(&state.db, u).await?;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "删除管理员", u).await;
    let users = admin_store::list_legacy_users(&state.db).await?;
    Ok(Json(json!({ "usernames": users })))
}
