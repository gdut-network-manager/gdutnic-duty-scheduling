use crate::db::{DbPool, Val};
use crate::error::{AppError, AppResult};
use crate::services::settings::SystemClockState;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// List swaps with batch shift lookup (eliminates Python's N+1 `_shift()` queries & removes DELETE from GET!).
pub async fn list_swaps(db: &DbPool) -> AppResult<Vec<Value>> {
    let rows = db
        .fetch_all(
            "SELECT id, shift_a, name_a, shift_b, name_b, created_at FROM swaps ORDER BY id DESC",
            &[],
        )
        .await?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let mut id_set = HashSet::new();
    for r in &rows {
        id_set.insert(r.get_i64("shift_a"));
        id_set.insert(r.get_i64("shift_b"));
    }
    let ids: Vec<i64> = id_set.into_iter().collect();
    let placeholders = vec!["?"; ids.len()].join(",");
    let sql = format!("SELECT id, day, start, end, location FROM shifts WHERE id IN ({placeholders})");
    let params: Vec<Val> = ids.iter().map(|&i| i.into()).collect();
    let shift_rows = db.fetch_all(&sql, &params).await?;
    let mut shift_map: HashMap<i64, Value> = HashMap::new();
    for s in shift_rows {
        let sid = s.get_i64("id");
        shift_map.insert(
            sid,
            json!({
                "id": sid,
                "day": s.get_str("day"),
                "start": s.get_str("start"),
                "end": s.get_str("end"),
                "location": s.get_str("location"),
            }),
        );
    }
    Ok(rows
        .into_iter()
        .map(|r| {
            let sa = r.get_i64("shift_a");
            let sb = r.get_i64("shift_b");
            json!({
                "id": r.get_i64("id"),
                "shift_a": sa,
                "name_a": r.get_str("name_a"),
                "shift_a_info": shift_map.get(&sa).cloned().unwrap_or(Value::Null),
                "shift_b": sb,
                "name_b": r.get_str("name_b"),
                "shift_b_info": shift_map.get(&sb).cloned().unwrap_or(Value::Null),
                "created_at": r.get_str("created_at"),
            })
        })
        .collect())
}

/// Candidate shifts for a member: filtered in SQL by `s.day >= today` and `a.checked_at IS NULL`.
pub async fn candidates(
    db: &DbPool,
    name: &str,
    clock: &SystemClockState,
) -> AppResult<Vec<Value>> {
    let today = clock.today_str();
    let rows = db
        .fetch_all(
            "SELECT s.id, s.day, s.start, s.end, s.location \
             FROM shifts s JOIN attendance a ON a.shift_id=s.id \
             WHERE a.name=? AND a.checked_at IS NULL AND s.day >= ? \
             ORDER BY s.day ASC, s.start ASC, s.id ASC",
            &[name.into(), today.into()],
        )
        .await?;
    let swap_rows = db
        .fetch_all("SELECT shift_a, name_a, shift_b, name_b FROM swaps", &[])
        .await?;
    let mut busy: HashSet<(i64, String)> = HashSet::new();
    for sr in swap_rows {
        busy.insert((sr.get_i64("shift_a"), sr.get_str("name_a")));
        busy.insert((sr.get_i64("shift_b"), sr.get_str("name_b")));
    }
    Ok(rows
        .into_iter()
        .filter(|r| !busy.contains(&(r.get_i64("id"), name.to_string())))
        .map(|r| {
            json!({
                "id": r.get_i64("id"),
                "day": r.get_str("day"),
                "start": r.get_str("start"),
                "end": r.get_str("end"),
                "location": r.get_str("location"),
            })
        })
        .collect())
}

pub async fn create_swap(
    db: &DbPool,
    shift_a: i64,
    name_a: &str,
    shift_b: i64,
    name_b: &str,
    clock: &SystemClockState,
) -> AppResult<i64> {
    if shift_a == shift_b || name_a == name_b {
        return Err(AppError::bad_request("请选择不同的成员与班次进行调换"));
    }
    let att_a = db
        .fetch_optional(
            "SELECT checked_at FROM attendance WHERE shift_id=? AND name=?",
            &[shift_a.into(), name_a.into()],
        )
        .await?
        .ok_or_else(|| AppError::bad_request("甲方不在指定班次中"))?;
    let att_b = db
        .fetch_optional(
            "SELECT checked_at FROM attendance WHERE shift_id=? AND name=?",
            &[shift_b.into(), name_b.into()],
        )
        .await?
        .ok_or_else(|| AppError::bad_request("乙方不在指定班次中"))?;
    if att_a.get_opt_str("checked_at").is_some() || att_b.get_opt_str("checked_at").is_some() {
        return Err(AppError::bad_request("已有签到的班次不能调换"));
    }
    // Check conflicts
    let dup_a = db
        .fetch_optional(
            "SELECT 1 FROM attendance WHERE shift_id=? AND name=?",
            &[shift_a.into(), name_b.into()],
        )
        .await?;
    let dup_b = db
        .fetch_optional(
            "SELECT 1 FROM attendance WHERE shift_id=? AND name=?",
            &[shift_b.into(), name_a.into()],
        )
        .await?;
    if dup_a.is_some() || dup_b.is_some() {
        return Err(AppError::bad_request("对方已在目标班次中，无法调换"));
    }

    let created_at = clock.now_iso();
    let (_, swap_id) = db
        .execute(
            "INSERT INTO swaps(shift_a, name_a, shift_b, name_b, created_at) VALUES(?,?,?,?,?)",
            &[
                shift_a.into(),
                name_b.into(),
                shift_b.into(),
                name_a.into(),
                created_at.into(),
            ],
        )
        .await?;
    db.execute(
        "UPDATE attendance SET name=? WHERE shift_id=? AND name=?",
        &[name_b.into(), shift_a.into(), name_a.into()],
    )
    .await?;
    db.execute(
        "UPDATE attendance SET name=? WHERE shift_id=? AND name=?",
        &[name_a.into(), shift_b.into(), name_b.into()],
    )
    .await?;
    Ok(swap_id)
}

pub async fn delete_swap(db: &DbPool, swap_id: i64) -> AppResult<()> {
    let row = db
        .fetch_optional(
            "SELECT shift_a, name_a, shift_b, name_b FROM swaps WHERE id=?",
            &[swap_id.into()],
        )
        .await?
        .ok_or_else(|| AppError::not_found("调班记录不存在"))?;
    let shift_a = row.get_i64("shift_a");
    let name_a = row.get_str("name_a");
    let shift_b = row.get_i64("shift_b");
    let name_b = row.get_str("name_b");

    // Restore original assignments if neither has checked in
    let att_a = db
        .fetch_optional(
            "SELECT checked_at FROM attendance WHERE shift_id=? AND name=?",
            &[shift_a.into(), name_a.clone().into()],
        )
        .await?;
    let att_b = db
        .fetch_optional(
            "SELECT checked_at FROM attendance WHERE shift_id=? AND name=?",
            &[shift_b.into(), name_b.clone().into()],
        )
        .await?;
    if att_a.as_ref().and_then(|r| r.get_opt_str("checked_at")).is_some()
        || att_b.as_ref().and_then(|r| r.get_opt_str("checked_at")).is_some()
    {
        return Err(AppError::bad_request("调换后的班次已有签到，无法撤销"));
    }
    if att_a.is_some() && att_b.is_some() {
        db.execute(
            "UPDATE attendance SET name=? WHERE shift_id=? AND name=?",
            &[name_b.clone().into(), shift_a.into(), name_a.clone().into()],
        )
        .await?;
        db.execute(
            "UPDATE attendance SET name=? WHERE shift_id=? AND name=?",
            &[name_a.into(), shift_b.into(), name_b.into()],
        )
        .await?;
    }
    db.execute("DELETE FROM swaps WHERE id=?", &[swap_id.into()])
        .await?;
    Ok(())
}

/// Background cleanup for orphaned/expired swaps.
pub async fn cleanup_expired_swaps(db: &DbPool, today: &str) -> AppResult<u64> {
    let (n, _) = db
        .execute(
            "DELETE FROM swaps WHERE shift_a NOT IN (SELECT id FROM shifts WHERE day >= ?) \
             AND shift_b NOT IN (SELECT id FROM shifts WHERE day >= ?)",
            &[today.into(), today.into()],
        )
        .await?;
    Ok(n)
}
