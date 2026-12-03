use crate::db::{DbPool, Val};
use crate::error::{AppError, AppResult};
use crate::services::schedule::shift_bounds;
use crate::services::settings::SystemClockState;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

fn format_shift_info(r: &crate::db::DbRow) -> Value {
    let day = r.get_str("day");
    let start = r.get_str("start");
    let end = r.get_str("end");
    let note = r.get_str("note");
    let (start_at, end_at) = match shift_bounds(&day, &start, &end) {
        Ok((s, e)) => (
            s.format("%Y-%m-%dT%H:%M:%S+08:00").to_string(),
            e.format("%Y-%m-%dT%H:%M:%S+08:00").to_string(),
        ),
        Err(_) => (String::new(), String::new()),
    };
    let name = if note.is_empty() {
        format!("{start} — {end}")
    } else {
        note.clone()
    };
    json!({
        "id": r.get_i64("id"),
        "day": day,
        "start": start,
        "end": end,
        "note": note,
        "name": name,
        "start_at": start_at,
        "end_at": end_at,
    })
}

/// List swaps matching `web/swaps.js` exact shape (`a: {person, shift}`, `b: {person, shift}`, `deletable`).
pub async fn list_swaps(db: &DbPool, clock: &SystemClockState) -> AppResult<Vec<Value>> {
    let rows = db
        .fetch_all(
            "SELECT id, shift_a, name_a, shift_b, name_b, created_at FROM swaps ORDER BY id ASC",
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
    let sql = format!("SELECT id, day, start, end, note FROM shifts WHERE id IN ({placeholders})");
    let params: Vec<Val> = ids.iter().map(|&i| i.into()).collect();
    let shift_rows = db.fetch_all(&sql, &params).await?;
    let mut shift_map: HashMap<i64, crate::db::DbRow> = HashMap::new();
    for s in shift_rows {
        shift_map.insert(s.get_i64("id"), s);
    }

    let now = clock.now_shanghai();
    let mut out = Vec::new();
    for r in rows {
        let sa = r.get_i64("shift_a");
        let sb = r.get_i64("shift_b");
        let (Some(ra), Some(rb)) = (shift_map.get(&sa), shift_map.get(&sb)) else {
            continue;
        };
        let sa_start = shift_bounds(&ra.get_str("day"), &ra.get_str("start"), &ra.get_str("end"))
            .map(|(s, _)| s)
            .ok();
        let sb_start = shift_bounds(&rb.get_str("day"), &rb.get_str("start"), &rb.get_str("end"))
            .map(|(s, _)| s)
            .ok();
        let deletable = match (sa_start, sb_start) {
            (Some(a), Some(b)) => a > now && b > now,
            _ => false,
        };
        out.push((
            (ra.get_str("day"), ra.get_str("start")),
            json!({
                "id": r.get_i64("id"),
                "created_at": r.get_str("created_at"),
                "deletable": deletable,
                "a": {
                    "person": r.get_str("name_a"),
                    "shift": format_shift_info(ra),
                },
                "b": {
                    "person": r.get_str("name_b"),
                    "shift": format_shift_info(rb),
                },
            }),
        ));
    }
    out.sort_by(|x, y| x.0.cmp(&y.0));
    Ok(out.into_iter().map(|(_, v)| v).collect())
}

/// Candidate shifts for a member: unstarted (`start > now`) & not already in a swap.
pub async fn candidates(
    db: &DbPool,
    name: &str,
    clock: &SystemClockState,
) -> AppResult<Vec<Value>> {
    let now = clock.now_shanghai();
    let today = clock.today_str();
    let rows = db
        .fetch_all(
            "SELECT s.id, s.day, s.start, s.end, s.note \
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
    let mut result = Vec::new();
    for r in rows {
        let sid = r.get_i64("id");
        if busy.contains(&(sid, name.to_string())) {
            continue;
        }
        if let Ok((st, _)) = shift_bounds(&r.get_str("day"), &r.get_str("start"), &r.get_str("end")) {
            if st <= now {
                continue;
            }
        }
        result.push(format_shift_info(&r));
    }
    Ok(result)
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
    let now = clock.now_shanghai();
    let sa_row = db
        .fetch_optional("SELECT day, start, end FROM shifts WHERE id=?", &[shift_a.into()])
        .await?
        .ok_or_else(|| AppError::not_found("甲方班次不存在"))?;
    let sb_row = db
        .fetch_optional("SELECT day, start, end FROM shifts WHERE id=?", &[shift_b.into()])
        .await?
        .ok_or_else(|| AppError::not_found("乙方班次不存在"))?;
    if shift_bounds(&sa_row.get_str("day"), &sa_row.get_str("start"), &sa_row.get_str("end"))?.0 <= now
        || shift_bounds(&sb_row.get_str("day"), &sb_row.get_str("start"), &sb_row.get_str("end"))?.0 <= now
    {
        return Err(AppError::bad_request("已开始的班次不能调换"));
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

    // Store original (shift_a, name_a, shift_b, name_b) matching Python `swap_store.py:75`
    let created_at = clock.now_iso();
    let (_, swap_id) = db
        .execute(
            "INSERT INTO swaps(shift_a, name_a, shift_b, name_b, created_at) VALUES(?,?,?,?,?)",
            &[
                shift_a.into(),
                name_a.into(),
                shift_b.into(),
                name_b.into(),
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

pub async fn delete_swap(db: &DbPool, swap_id: i64, clock: &SystemClockState) -> AppResult<()> {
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

    let now = clock.now_shanghai();
    if let Some(ra) = db
        .fetch_optional("SELECT day, start, end FROM shifts WHERE id=?", &[shift_a.into()])
        .await?
    {
        if shift_bounds(&ra.get_str("day"), &ra.get_str("start"), &ra.get_str("end"))?.0 <= now {
            return Err(AppError::bad_request("班次已开始，无法撤销调班"));
        }
    }
    if let Some(rb) = db
        .fetch_optional("SELECT day, start, end FROM shifts WHERE id=?", &[shift_b.into()])
        .await?
    {
        if shift_bounds(&rb.get_str("day"), &rb.get_str("start"), &rb.get_str("end"))?.0 <= now {
            return Err(AppError::bad_request("班次已开始，无法撤销调班"));
        }
    }

    // Restore: currently shift_a has name_b and shift_b has name_a -> restore to name_a and name_b
    db.execute(
        "UPDATE attendance SET name=? WHERE shift_id=? AND name=?",
        &[name_a.clone().into(), shift_a.into(), name_b.clone().into()],
    )
    .await?;
    db.execute(
        "UPDATE attendance SET name=? WHERE shift_id=? AND name=?",
        &[name_b.into(), shift_b.into(), name_a.into()],
    )
    .await?;
    db.execute("DELETE FROM swaps WHERE id=?", &[swap_id.into()])
        .await?;
    Ok(())
}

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
