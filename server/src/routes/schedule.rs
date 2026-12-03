use crate::error::{AppError, AppResult};
use crate::permissions;
use crate::routes::helpers::{
    get_client_ip, require_admin_perm, require_member, require_member_perm, resolve_admin,
    resolve_member,
};
use crate::services::{
    checkin_location::Reading, field_duty, member_store, operation_log, overview, schedule, settings, swaps, weekly,
};
use crate::state::AppState;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::HeaderMap;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;

#[derive(Deserialize)]
pub struct DayQuery {
    pub day: Option<String>,
}

pub async fn schedules_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<DayQuery>,
) -> AppResult<Json<Value>> {
    let clock = state.system_clock.load();
    let rules = state.duty_settings.load();
    let day = q
        .day
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| clock.today_str());

    // Admin with `overview` sees all; member sees only their shifts
    if let Some(adm) = resolve_admin(&state, &headers).await? {
        if adm.is_root || adm.permissions.contains("overview") {
            let items = schedule::list_day(&state.db, &day, None, &rules, &clock).await?;
            return Ok(Json(json!({
                "day": day,
                "shifts": items,
                "rules": *rules,
                "clock": clock.public_json(),
            })));
        }
    }
    let mem = resolve_member(&state, &headers)
        .await?
        .ok_or_else(|| AppError::unauthorized("请先登录"))?;
    let items = schedule::list_day(&state.db, &day, Some(&mem.username), &rules, &clock).await?;
    Ok(Json(json!({
        "day": day,
        "shifts": items,
        "rules": *rules,
        "clock": clock.public_json(),
    })))
}

pub async fn special_schedules_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    let ok_admin = match resolve_admin(&state, &headers).await? {
        Some(a) => a.is_root || a.permissions.contains("special"),
        None => false,
    };
    if !ok_admin {
        let m = resolve_member(&state, &headers)
            .await?
            .ok_or_else(|| AppError::unauthorized("请先登录"))?;
        if !m.permissions.contains("duty") {
            return Err(AppError::forbidden("没有访问权限"));
        }
    }
    let clock = state.system_clock.load();
    let rules = state.duty_settings.load();
    let items = schedule::list_special(&state.db, &rules, &clock).await?;
    Ok(Json(json!({ "shifts": items })))
}

pub async fn schedule_check_in(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    peer: ConnectInfo<SocketAddr>,
    Path(shift_id): Path<i64>,
    body: bytes::Bytes,
) -> AppResult<Json<Value>> {
    let mem = require_member_perm(&state, &headers, "duty").await?;
    let ip = get_client_ip(&state, &headers, peer);
    #[derive(Deserialize)]
    #[serde(tag = "method", rename_all = "lowercase", deny_unknown_fields)]
    enum CheckinRequest {
        Ip,
        Location { reading: Reading },
    }
    let request = if body.is_empty() {
        CheckinRequest::Ip
    } else {
        let content_type = headers.get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()).and_then(|v| v.split(';').next());
        if content_type != Some("application/json") {
            return Err(AppError::UnsupportedMediaType("签到数据必须为 JSON".into()));
        }
        serde_json::from_slice(&body).map_err(|_| AppError::bad_request("签到请求格式无效，请重新签到"))?
    };
    let cfg = settings::load_checkin_access(&state.db).await?;
    let method = match request {
        CheckinRequest::Ip if cfg.checkin.is_allowed(&ip) => "ip",
        CheckinRequest::Ip => return Err(AppError::forbidden("当前网络不允许 IP 签到，请连接值班室网络")),
        CheckinRequest::Location { reading } => {
            cfg.location.verify(&reading, chrono::Utc::now().timestamp_millis())?;
            "location"
        }
    };
    let rules = state.duty_settings.load();
    let clock = state.system_clock.load();
    let res = schedule::check_in(&state.db, shift_id, &mem.username, &rules, &clock, method).await?;
    if res["already_checked_in"] == true { return Ok(Json(res)); }
    state.publish_attendance().await;
    let _ = operation_log::record(
        &state.db,
        &mem.username,
        "member",
        "值班签到",
        &format!("班次 #{shift_id} · {}", if method == "ip" { "IP 签到" } else { "定位签到" }),
    )
    .await;
    Ok(Json(res))
}

pub async fn schedule_create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "overview").await?;
    let id = schedule::save_shift(&state.db, &body, None, Some(false)).await?;
    state.publish_attendance().await;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "新增班次", &format!("#{id}")).await;
    Ok(Json(json!({ "ok": true, "id": id })))
}

pub async fn schedule_update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(shift_id): Path<i64>,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "overview").await?;
    schedule::save_shift(&state.db, &body, Some(shift_id), Some(false)).await?;
    state.publish_attendance().await;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "修改班次", &format!("#{shift_id}")).await;
    Ok(Json(json!({ "ok": true, "id": shift_id })))
}

pub async fn schedule_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(shift_id): Path<i64>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "overview").await?;
    schedule::delete_shift(&state.db, shift_id, Some(false)).await?;
    state.publish_attendance().await;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "删除班次", &format!("#{shift_id}")).await;
    Ok(Json(json!({ "ok": true })))
}

pub async fn special_schedule_create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "special").await?;
    let id = schedule::save_shift(&state.db, &body, None, Some(true)).await?;
    state.publish_attendance().await;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "新增特殊排班", &format!("#{id}")).await;
    Ok(Json(json!({ "ok": true, "id": id })))
}

pub async fn special_schedule_update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(shift_id): Path<i64>,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "special").await?;
    schedule::save_shift(&state.db, &body, Some(shift_id), Some(true)).await?;
    state.publish_attendance().await;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "修改特殊排班", &format!("#{shift_id}")).await;
    Ok(Json(json!({ "ok": true, "id": shift_id })))
}

pub async fn special_schedule_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(shift_id): Path<i64>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "special").await?;
    schedule::delete_shift(&state.db, shift_id, Some(true)).await?;
    state.publish_attendance().await;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "删除特殊排班", &format!("#{shift_id}")).await;
    Ok(Json(json!({ "ok": true })))
}

pub async fn schedules_clear(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "weekly").await?;
    let clock = state.system_clock.load();
    let archived = schedule::clear_all_schedules(&state.db, &clock).await?;
    state.publish_attendance().await;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "清除全部排班", &format!("归档 {archived} 条")).await;
    Ok(Json(json!({ "ok": true, "archived": archived })))
}

#[derive(Deserialize)]
pub struct WeekRangeQuery {
    pub start: String,
    pub end: String,
}

pub async fn schedules_week_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<WeekRangeQuery>,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "overview").await?;
    Ok(Json(schedule::week_summary(&state.db, &q.start, &q.end).await?))
}

pub async fn schedules_week_clear(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<WeekRangeQuery>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "overview").await?;
    let clock = state.system_clock.load();
    let res = schedule::clear_week(&state.db, &q.start, &q.end, &clock).await?;
    state.publish_attendance().await;
    let _ = operation_log::record(
        &state.db,
        &adm.username,
        "admin",
        "清除整周排班",
        &format!("{} ~ {}", q.start, q.end),
    )
    .await;
    Ok(Json(res))
}

pub async fn admin_attendance_history(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "overview").await?;
    let items = schedule::attendance_history(&state.db).await?;
    Ok(Json(json!({ "items": items })))
}

// ======================== Overview, Anomalies & Member Schedule List ========================

#[derive(Deserialize)]
pub struct OverviewQuery {
    pub month: Option<String>,
    pub week: Option<String>,
}

pub async fn admin_overview(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<OverviewQuery>,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "overview").await?;
    let rules = state.duty_settings.load();
    let clock = state.system_clock.load();
    Ok(Json(
        overview::get_overview(&state.db, q.month.as_deref(), q.week.as_deref(), &rules, &clock)
            .await?,
    ))
}

pub async fn admin_anomalies(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<OverviewQuery>,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "overview").await?;
    let rules = state.duty_settings.load();
    let clock = state.system_clock.load();
    Ok(Json(
        overview::get_anomalies(&state.db, q.month.as_deref(), &rules, &clock).await?,
    ))
}

pub async fn member_schedule_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<OverviewQuery>,
) -> AppResult<Json<Value>> {
    require_member_perm(&state, &headers, "schedule_list").await?;
    let clock = state.system_clock.load();
    Ok(Json(
        overview::member_schedule_list(&state.db, q.week.as_deref(), &clock).await?,
    ))
}

pub async fn admin_set_attendance(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "attendance_edit").await?;
    let shift_id = body
        .get("shift_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| AppError::bad_request("缺少 shift_id"))?;
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let status = body
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    overview::set_attendance_override(&state.db, shift_id, name, status).await?;
    state.publish_attendance().await;
    let _ = operation_log::record(
        &state.db,
        &adm.username,
        "admin",
        "修改考勤状态",
        &format!("班次 #{shift_id} {name} -> {status}"),
    )
    .await;
    Ok(Json(json!({ "ok": true })))
}

// ======================== Weekly Roster ========================

pub async fn weekly_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "weekly").await?;
    Ok(Json(weekly::load_roster(&state.db, &state.cfg.data_dir).await?))
}

pub async fn weekly_save(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "weekly").await?;
    let saved = weekly::save_roster(&state.db, &body).await?;
    let names = weekly::extract_roster_names(&saved);
    if !names.is_empty() {
        // Security invariant (test_reported_security_fixes): refuse auto-provisioning if default group is privileged and actor lacks permission_groups
        if !adm.is_root
            && !adm.permissions.contains("permission_groups")
            && permissions::default_group_is_privileged(&state.db).await?
        {
            return Err(AppError::forbidden(
                "默认权限组包含管理权限，无权自动创建成员账号",
            ));
        }
        let _ = member_store::create_missing_members(&state.db, &state.root_admin, &names).await?;
    }
    let _ = operation_log::record(&state.db, &adm.username, "admin", "保存每周排班模板", "").await;
    Ok(Json(json!({ "ok": true, "roster": saved })))
}

pub async fn weekly_publish(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "weekly").await?;
    let start = body.get("start").and_then(Value::as_str).unwrap_or("");
    let end = body.get("end").and_then(Value::as_str).unwrap_or("");
    let res = weekly::publish_range(&state.db, &state.cfg.data_dir, start, end).await?;
    state.publish_attendance().await;
    let _ = operation_log::record(
        &state.db,
        &adm.username,
        "admin",
        "生成排班",
        &format!("{start} ~ {end}"),
    )
    .await;
    Ok(Json(res))
}

// ======================== Field Duty ========================

pub async fn member_field_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    peer: ConnectInfo<SocketAddr>,
) -> AppResult<Json<Value>> {
    let mem = require_member(&state, &headers).await?;
    let clock = state.system_clock.load();
    let mut val = field_duty::member_status(&state.db, &mem.username, &clock).await?;
    let ip = get_client_ip(&state, &headers, peer);
    val["network"] = settings::load_checkin_access(&state.db).await?.status_json(&ip);
    Ok(Json(val))
}

pub async fn member_field_register(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    peer: ConnectInfo<SocketAddr>,
) -> AppResult<Json<Value>> {
    let mem = require_member_perm(&state, &headers, "member_field").await?;
    let ip = get_client_ip(&state, &headers, peer);
    if !settings::load_checkin_access(&state.db).await?.field.is_allowed(&ip) {
        return Err(AppError::forbidden("当前网络不允许外勤登记"));
    }
    let clock = state.system_clock.load();
    let res = field_duty::register_member_field(&state.db, &mem.username, &clock).await?;
    let _ = operation_log::record(&state.db, &mem.username, "member", "登记外勤", &ip).await;
    Ok(Json(res))
}

pub async fn member_field_pending(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    let mem = require_member_perm(&state, &headers, "field_confirm").await?;
    let clock = state.system_clock.load();
    Ok(Json(
        field_duty::list_pending(&state.db, &mem.username, &clock).await?,
    ))
}

pub async fn member_field_confirm(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(username): Path<String>,
) -> AppResult<Json<Value>> {
    let mem = require_member_perm(&state, &headers, "field_confirm").await?;
    let clock = state.system_clock.load();
    let res = field_duty::confirm_pending(&state.db, &mem.username, &username, &clock).await?;
    let _ = operation_log::record(&state.db, &mem.username, "member", "确认外勤", username.trim()).await;
    Ok(Json(res))
}

pub async fn member_field_reject(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(username): Path<String>,
) -> AppResult<Json<Value>> {
    let mem = require_member_perm(&state, &headers, "field_confirm").await?;
    let clock = state.system_clock.load();
    let res = field_duty::reject_pending(&state.db, &mem.username, &username, &clock).await?;
    let _ = operation_log::record(&state.db, &mem.username, "member", "退回外勤", username.trim()).await;
    Ok(Json(res))
}

pub async fn admin_field_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<OverviewQuery>,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "field").await?;
    let clock = state.system_clock.load();
    Ok(Json(
        field_duty::admin_board(&state.db, q.month.as_deref(), &clock).await?,
    ))
}

pub async fn admin_field_set(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "field").await?;
    let clock = state.system_clock.load();
    let month = body
        .get("month")
        .and_then(Value::as_str)
        .map(String::from)
        .unwrap_or_else(|| field_duty::current_month(&clock));
    let username = body
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let status = body.get("status").and_then(Value::as_i64).unwrap_or(0);
    field_duty::admin_set_status(&state.db, &month, username, status, &clock).await?;
    let _ = operation_log::record(
        &state.db,
        &adm.username,
        "admin",
        "修改外勤状态",
        &format!("{month} {username} -> {status}"),
    )
    .await;
    Ok(Json(json!({ "ok": true })))
}

pub async fn admin_field_month_clear(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<OverviewQuery>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "field").await?;
    let clock = state.system_clock.load();
    let month = q
        .month
        .unwrap_or_else(|| field_duty::current_month(&clock));
    let deleted = field_duty::admin_clear_month(&state.db, &month).await?;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "清除整月外勤", &month).await;
    Ok(Json(json!({ "ok": true, "deleted": deleted })))
}

// ======================== Swaps ========================

pub async fn admin_swaps_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "swap").await?;
    let items = swaps::list_swaps(&state.db).await?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Deserialize)]
pub struct CandidateQuery {
    pub name: String,
}

pub async fn admin_swap_candidates(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<CandidateQuery>,
) -> AppResult<Json<Value>> {
    require_admin_perm(&state, &headers, "swap").await?;
    let clock = state.system_clock.load();
    let items = swaps::candidates(&state.db, q.name.trim(), &clock).await?;
    Ok(Json(json!({ "items": items })))
}

pub async fn admin_swap_create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "swap").await?;
    let shift_a = body.get("shift_a").and_then(Value::as_i64).unwrap_or(0);
    let name_a = body.get("name_a").and_then(Value::as_str).unwrap_or("").trim();
    let shift_b = body.get("shift_b").and_then(Value::as_i64).unwrap_or(0);
    let name_b = body.get("name_b").and_then(Value::as_str).unwrap_or("").trim();
    let clock = state.system_clock.load();
    let id = swaps::create_swap(&state.db, shift_a, name_a, shift_b, name_b, &clock).await?;
    state.publish_attendance().await;
    let _ = operation_log::record(
        &state.db,
        &adm.username,
        "admin",
        "创建调班",
        &format!("{name_a}(#{shift_a}) <-> {name_b}(#{shift_b})"),
    )
    .await;
    Ok(Json(json!({ "ok": true, "id": id })))
}

pub async fn admin_swap_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(swap_id): Path<i64>,
) -> AppResult<Json<Value>> {
    let adm = require_admin_perm(&state, &headers, "swap").await?;
    swaps::delete_swap(&state.db, swap_id).await?;
    state.publish_attendance().await;
    let _ = operation_log::record(&state.db, &adm.username, "admin", "撤销调班", &format!("#{swap_id}")).await;
    Ok(Json(json!({ "ok": true })))
}
