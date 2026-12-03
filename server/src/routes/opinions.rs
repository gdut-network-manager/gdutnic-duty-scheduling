use crate::error::{AppError, AppResult};
use crate::routes::helpers::{require_admin, require_member, AuthIdentity};
use crate::services::{operation_log, opinions};
use crate::state::AppState;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

async fn require_opinion_actor(
    state: &AppState,
    headers: &HeaderMap,
    role: &str,
    need_manage: bool,
) -> AppResult<AuthIdentity> {
    let id = if role == "admin" {
        require_admin(state, headers).await?
    } else if role == "member" {
        require_member(state, headers).await?
    } else {
        return Err(AppError::not_found("未知角色"));
    };
    if need_manage {
        if !id.is_root && !id.permissions.contains("opinion_manage") {
            return Err(AppError::forbidden("没有舆情管理权限"));
        }
    } else if !id.is_root
        && !id.permissions.contains("opinions")
        && !id.permissions.contains("opinion_manage")
    {
        return Err(AppError::forbidden("没有舆情登记访问权限"));
    }
    Ok(id)
}

fn check_opinion_header(headers: &HeaderMap) -> AppResult<()> {
    let ok = headers
        .get("x-opinion-request")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim() == "1")
        .unwrap_or(false);
    if !ok {
        return Err(AppError::forbidden("缺少请求安全头 X-Opinion-Request"));
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct ListQuery {
    pub q: Option<String>,
    pub url: Option<String>,
    pub record: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: i64,
    #[serde(default)]
    pub offset: i64,
}
fn default_limit() -> i64 {
    25
}

pub async fn opinions_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(role): Path<String>,
    Query(q): Query<ListQuery>,
) -> AppResult<Json<Value>> {
    let actor = require_opinion_actor(&state, &headers, &role, false).await?;
    let can_manage = actor.is_root || actor.permissions.contains("opinion_manage");
    let owner_key = format!("{}:{}", actor.role, actor.username);
    Ok(Json(
        opinions::list_opinions(
            &state.db,
            &owner_key,
            can_manage,
            q.q.as_deref(),
            q.url.as_deref(),
            q.record.as_deref(),
            q.limit,
            q.offset,
        )
        .await?,
    ))
}

pub async fn opinion_image(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((role, ident)): Path<(String, String)>,
) -> AppResult<Response> {
    require_opinion_actor(&state, &headers, &role, false).await?;
    let (mime, bytes) =
        opinions::read_image(&state.cfg, &state.db, &state.http_client, &ident).await?;
    Ok((
        StatusCode::OK,
        [
            (http::header::CONTENT_TYPE, mime.as_str()),
            (http::header::CACHE_CONTROL, "private, no-store"),
        ],
        bytes,
    )
        .into_response())
}

#[derive(Deserialize)]
pub struct RevisionQuery {
    pub revision: Option<i64>,
}

pub async fn opinion_submit(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((role, ident)): Path<(String, String)>,
    Query(rq): Query<RevisionQuery>,
    mut multipart: Multipart,
) -> AppResult<Json<Value>> {
    check_opinion_header(&headers)?;
    let actor = require_opinion_actor(&state, &headers, &role, false).await?;
    let can_manage = actor.is_root || actor.permissions.contains("opinion_manage");

    // Optimistic concurrency check on revision if provided
    if let Some(expected_rev) = rq.revision {
        let existing = state
            .db
            .fetch_optional(
                "SELECT revision FROM opinion_records WHERE id=?",
                &[ident.clone().into()],
            )
            .await?;
        if expected_rev > 0 {
            let Some(row) = existing else {
                return Err(AppError::not_found("记录不存在或已被删除"));
            };
            if row.get_i64("revision") != expected_rev {
                return Err(AppError::conflict("记录已被他人更新，请刷新后重试"));
            }
        }
    }

    let mut title = String::new();
    let mut description = String::new();
    let mut url_str = String::new();
    let mut keep_ids: Vec<String> = Vec::new();
    let mut staged_ids: Vec<String> = Vec::new();

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|_| AppError::bad_request("表单解析失败"))?
    {
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "title" => title = field.text().await.unwrap_or_default(),
            "description" => description = field.text().await.unwrap_or_default(),
            "url" => url_str = field.text().await.unwrap_or_default(),
            "keep" | "keep_images" | "existing_images" => {
                if let Ok(txt) = field.text().await {
                    if let Ok(arr) = serde_json::from_str::<Vec<String>>(&txt) {
                        keep_ids.extend(arr);
                    } else if !txt.trim().is_empty() {
                        keep_ids.push(txt.trim().to_string());
                    }
                }
            }
            "images" | "image" | "files" => {
                if keep_ids.len() + staged_ids.len() >= opinions::MAX_IMAGES_PER_RECORD {
                    return Err(AppError::bad_request("最多上传 6 张图片"));
                }
                let data = field
                    .bytes()
                    .await
                    .map_err(|_| AppError::PayloadTooLarge("图片读取失败或超出限制".to_string()))?;
                if !data.is_empty() {
                    let (img_id, _, _) = opinions::stage_image(
                        &state.cfg,
                        &state.db,
                        &state.http_client,
                        data.to_vec(),
                    )
                    .await?;
                    staged_ids.push(img_id);
                }
            }
            _ => {}
        }
    }

    // Security: verify all `keep` attachment IDs actually belong to this record
    if !keep_ids.is_empty() {
        let existing_atts = state
            .db
            .fetch_all(
                "SELECT id FROM opinion_attachments WHERE record_id=?",
                &[ident.clone().into()],
            )
            .await?;
        let allowed: std::collections::HashSet<String> =
            existing_atts.into_iter().map(|r| r.get_str("id")).collect();
        if keep_ids.iter().any(|k| !allowed.contains(k)) {
            return Err(AppError::forbidden("包含不属于该记录的附件"));
        }
    }

    let mut all_images = keep_ids;
    all_images.extend(staged_ids);

    let owner_key = format!("{}:{}", actor.role, actor.username);
    let res = opinions::save_opinion(
        &state.db,
        &ident,
        &actor.username,
        &owner_key,
        can_manage,
        &title,
        &description,
        &url_str,
        &all_images,
    )
    .await?;
    let _ = operation_log::record(&state.db, &actor.username, actor.role, "保存舆情记录", &ident).await;
    Ok(Json(res))
}

pub async fn opinion_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((role, ident)): Path<(String, String)>,
    Query(rq): Query<RevisionQuery>,
) -> AppResult<Json<Value>> {
    check_opinion_header(&headers)?;
    let actor = require_opinion_actor(&state, &headers, &role, true).await?;
    if let Some(expected_rev) = rq.revision {
        if let Some(row) = state
            .db
            .fetch_optional(
                "SELECT revision FROM opinion_records WHERE id=?",
                &[ident.clone().into()],
            )
            .await?
        {
            if row.get_i64("revision") != expected_rev {
                return Err(AppError::conflict("记录已被他人更新，请刷新后重试"));
            }
        }
    }
    opinions::delete_opinion(&state.db, &ident).await?;
    let _ = operation_log::record(&state.db, &actor.username, actor.role, "删除舆情记录", &ident).await;
    Ok(Json(json!({ "deleted": true })))
}
