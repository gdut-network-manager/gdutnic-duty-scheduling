use crate::db::{DbPool, Val};
use crate::error::AppResult;
use chrono::Utc;
use chrono_tz::Asia::Shanghai;
use serde_json::{json, Value};

const MAX_BYTES: i64 = 10 * 1024 * 1024;
const TARGET_BYTES: i64 = 5 * 1024 * 1024;

pub async fn record(
    db: &DbPool,
    actor: &str,
    role: &str,
    action: &str,
    detail: &str,
) -> AppResult<()> {
    let at = Utc::now()
        .with_timezone(&Shanghai)
        .format("%Y-%m-%dT%H:%M:%S+08:00")
        .to_string();
    db.execute(
        "INSERT INTO operation_log(at, actor, role, action, detail) VALUES(?, ?, ?, ?, ?)",
        &[
            at.into(),
            actor.into(),
            role.into(),
            action.into(),
            detail.into(),
        ],
    )
    .await?;
    Ok(())
}

/// Exact `GET /api/admin/logs` response matching `web/logs.js`:
/// `{ items, has_more, total, actors, stats: { used_bytes, rows, limit_bytes, keep_bytes } }`.
pub async fn list_entries(
    db: &DbPool,
    limit: i64,
    offset: i64,
    actor: Option<&str>,
    action: Option<&str>,
    q: Option<&str>,
) -> AppResult<Value> {
    let limit = limit.clamp(1, 200);
    let offset = offset.max(0);

    let mut where_parts = Vec::new();
    let mut params: Vec<Val> = Vec::new();
    if let Some(a) = actor.map(str::trim).filter(|s| !s.is_empty()) {
        where_parts.push("actor = ?".to_string());
        params.push(a.into());
    }
    if let Some(act) = action.map(str::trim).filter(|s| !s.is_empty()) {
        where_parts.push("action LIKE ?".to_string());
        params.push(format!("%{act}%").into());
    }
    if let Some(query) = q.map(str::trim).filter(|s| !s.is_empty()) {
        where_parts.push("(actor LIKE ? OR action LIKE ? OR detail LIKE ?)".to_string());
        let like = format!("%{query}%");
        params.push(like.clone().into());
        params.push(like.clone().into());
        params.push(like.into());
    }

    let where_sql = if where_parts.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", where_parts.join(" AND "))
    };

    let count_sql = format!("SELECT COUNT(*) AS c FROM operation_log{where_sql}");
    let total = db
        .fetch_optional(&count_sql, &params)
        .await?
        .map(|r| r.get_i64("c"))
        .unwrap_or(0);

    let mut list_params = params.clone();
    list_params.push(limit.into());
    list_params.push(offset.into());
    let list_sql = format!(
        "SELECT id, at, actor, role, action, detail FROM operation_log{where_sql} ORDER BY id DESC LIMIT ? OFFSET ?"
    );
    let rows = db.fetch_all(&list_sql, &list_params).await?;
    let has_more = offset + (rows.len() as i64) < total;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get_i64("id"),
                "at": r.get_str("at"),
                "actor": r.get_str("actor"),
                "role": r.get_str("role"),
                "action": r.get_str("action"),
                "detail": r.get_str("detail"),
            })
        })
        .collect();

    let actor_rows = db
        .fetch_all(
            "SELECT DISTINCT actor FROM operation_log WHERE actor <> '' ORDER BY actor",
            &[],
        )
        .await?;
    let actors: Vec<String> = actor_rows.into_iter().map(|r| r.get_str("actor")).collect();

    let stats_row = db
        .fetch_optional(
            "SELECT COUNT(*) AS c, COALESCE(SUM(LENGTH(at)+LENGTH(actor)+LENGTH(role)+LENGTH(action)+LENGTH(detail)), 0) AS b FROM operation_log",
            &[],
        )
        .await?;
    let total_rows = stats_row.as_ref().map(|r| r.get_i64("c")).unwrap_or(0);
    let used_bytes = stats_row.as_ref().map(|r| r.get_i64("b")).unwrap_or(0);

    Ok(json!({
        "items": items,
        "has_more": has_more,
        "total": total,
        "actors": actors,
        "stats": {
            "rows": total_rows,
            "used_bytes": used_bytes,
            "limit_bytes": MAX_BYTES,
            "keep_bytes": TARGET_BYTES,
        }
    }))
}

pub async fn prune(db: &DbPool) -> AppResult<u64> {
    let row = db
        .fetch_optional(
            "SELECT COALESCE(SUM(LENGTH(at)+LENGTH(actor)+LENGTH(role)+LENGTH(action)+LENGTH(detail)), 0) AS b FROM operation_log",
            &[],
        )
        .await?;
    let mut used = row.map(|r| r.get_i64("b")).unwrap_or(0);
    if used <= MAX_BYTES {
        return Ok(0);
    }
    let mut deleted = 0u64;
    for _ in 0..20 {
        if used <= TARGET_BYTES {
            break;
        }
        let ids = db
            .fetch_all("SELECT id FROM operation_log ORDER BY id ASC LIMIT 500", &[])
            .await?;
        if ids.is_empty() {
            break;
        }
        let max_id = ids.last().map(|r| r.get_i64("id")).unwrap_or(0);
        let (n, _) = db
            .execute("DELETE FROM operation_log WHERE id <= ?", &[max_id.into()])
            .await?;
        deleted += n;
        if n == 0 {
            break;
        }
        let r2 = db
            .fetch_optional(
                "SELECT COALESCE(SUM(LENGTH(at)+LENGTH(actor)+LENGTH(role)+LENGTH(action)+LENGTH(detail)), 0) AS b FROM operation_log",
                &[],
            )
            .await?;
        used = r2.map(|r| r.get_i64("b")).unwrap_or(0);
    }
    Ok(deleted)
}
