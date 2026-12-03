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
    #[serde(default = "default_limit")]
    pub limit: i64,
    #[serde(default)]
    pub offset: i64,
}
fn default_limit() -> i64 {
    50
}

pub async fn opinions_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(role): Path<String>,
    Query(q): Query<ListQuery>,
) -> AppResult<Json<Value>> {
    require_opinion_actor(&state, &headers, &role, false).await?;
    Ok(Json(
        opinions::list_opinions(&state.db, q.q.as_deref(), q.limit, q.offset).await?,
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

pub async fn opinion_submit(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((role, ident)): Path<(String, String)>,
    mut multipart: Multipart,
) -> AppResult<Json<Value>> {
    check_opinion_header(&headers)?;
    let actor = require_opinion_actor(&state, &headers, &role, false).await?;
    let can_manage = actor.is_root || actor.permissions.contains("opinion_manage");

    let mut title = String::new();
    let mut description = String::new();
    let mut url_str = String::new();
    let mut image_ids: Vec<String> = Vec::new();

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
            "keep_images" | "existing_images" => {
                if let Ok(txt) = field.text().await {
                    if let Ok(arr) = serde_json::from_str::<Vec<String>>(&txt) {
                        image_ids.extend(arr);
                    } else if !txt.trim().is_empty() {
                        image_ids.push(txt.trim().to_string());
                    }
                }
            }
            "images" | "image" | "files" => {
                if image_ids.len() >= opinions::MAX_IMAGES_PER_RECORD {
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
                    image_ids.push(img_id);
                }
            }
            _ => {}
        }
    }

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
        &image_ids,
    )
    .await?;
    let _ = operation_log::record(&state.db, &actor.username, actor.role, "保存舆情记录", &ident).await;
    Ok(Json(res))
}

pub async fn opinion_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((role, ident)): Path<(String, String)>,
) -> AppResult<Json<Value>> {
    check_opinion_header(&headers)?;
    let actor = require_opinion_actor(&state, &headers, &role, true).await?;
    opinions::delete_opinion(&state.db, &ident).await?;
    let _ = operation_log::record(&state.db, &actor.username, actor.role, "删除舆情记录", &ident).await;
    Ok(Json(json!({ "ok": true })))
}
