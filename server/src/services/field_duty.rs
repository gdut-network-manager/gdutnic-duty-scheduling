use crate::db::DbPool;
use crate::error::{AppError, AppResult};
use crate::permissions;
use crate::services::settings::SystemClockState;
use chrono::{Datelike, NaiveDate};
use serde_json::{json, Value};
use std::collections::HashMap;

pub fn current_month(clock: &SystemClockState) -> String {
    clock.now_shanghai().format("%Y-%m").to_string()
}

fn status_label(status: i64) -> &'static str {
    match status {
        2 => "已参加外勤",
        1 => "待确认",
        _ => "未参加外勤",
    }
}

fn shift_month(month: &str, delta: i32) -> AppResult<String> {
    let d = NaiveDate::parse_from_str(&format!("{month}-01"), "%Y-%m-%d")
        .map_err(|_| AppError::bad_request("月份格式应为 YYYY-MM"))?;
    let total = d.year() * 12 + (d.month() as i32 - 1) + delta;
    let y = total.div_euclid(12);
    let m = (total.rem_euclid(12) + 1) as u32;
    Ok(format!("{y:04}-{m:02}"))
}

async fn month_span(db: &DbPool, current: &str) -> AppResult<(String, String)> {
    let row = db
        .fetch_optional("SELECT MIN(month) AS first, MAX(month) AS last FROM field_duty", &[])
        .await?;
    let mut first = current.to_string();
    let mut last = current.to_string();
    if let Some(r) = row {
        if let Some(f) = r.get_opt_str("first").filter(|s| !s.is_empty()) {
            if f < first {
                first = f;
            }
        }
        if let Some(l) = r.get_opt_str("last").filter(|s| !s.is_empty()) {
            if l > last {
                last = l;
            }
        }
    }
    Ok((first, last))
}

pub async fn member_status(
    db: &DbPool,
    username: &str,
    clock: &SystemClockState,
) -> AppResult<Value> {
    let month = current_month(clock);
    let row = db
        .fetch_optional(
            "SELECT month, username, registered_at, manual, status FROM field_duty WHERE month=? AND username=?",
            &[month.clone().into(), username.into()],
        )
        .await?;
    Ok(match row {
        Some(r) => {
            let st = r.get_i64("status");
            json!({
                "month": month,
                "status": st,
                "label": status_label(st),
                "registered": st > 0,
                "registered_at": r.get_str("registered_at"),
            })
        }
        None => json!({
            "month": month,
            "status": 0,
            "label": status_label(0),
            "registered": false,
            "registered_at": null,
        }),
    })
}

pub async fn register_member_field(
    db: &DbPool,
    username: &str,
    clock: &SystemClockState,
) -> AppResult<Value> {
    let month = current_month(clock);
    let existing = db
        .fetch_optional(
            "SELECT status, registered_at FROM field_duty WHERE month=? AND username=?",
            &[month.clone().into(), username.into()],
        )
        .await?;
    if let Some(r) = existing {
        let st = r.get_i64("status");
        if st >= 1 {
            return Ok(json!({
                "month": month,
                "status": st,
                "label": status_label(st),
                "registered": true,
                "registered_at": r.get_str("registered_at"),
                "created": false,
            }));
        }
    }
    let now_iso = clock.now_iso();
    let sql = if db.is_mysql() {
        "INSERT INTO field_duty(month, username, registered_at, manual, status) VALUES(?, ?, ?, 0, 1) \
         ON DUPLICATE KEY UPDATE registered_at=VALUES(registered_at), manual=0, status=1"
    } else {
        "INSERT INTO field_duty(month, username, registered_at, manual, status) VALUES(?, ?, ?, 0, 1) \
         ON CONFLICT(month, username) DO UPDATE SET registered_at=excluded.registered_at, manual=0, status=1"
    };
    db.execute(
        sql,
        &[month.clone().into(), username.into(), now_iso.clone().into()],
    )
    .await?;
    Ok(json!({
        "month": month,
        "status": 1,
        "label": status_label(1),
        "registered": true,
        "registered_at": now_iso,
        "created": true,
    }))
}

/// Pending queue for peer confirmation — strictly excludes actor self!
pub async fn list_pending(
    db: &DbPool,
    actor: &str,
    clock: &SystemClockState,
) -> AppResult<Value> {
    let month = current_month(clock);
    let rows = db
        .fetch_all(
            "SELECT username, registered_at, status FROM field_duty WHERE month=? AND status=1 AND username<>? ORDER BY registered_at ASC, username ASC",
            &[month.clone().into(), actor.into()],
        )
        .await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "username": r.get_str("username"),
                "registered_at": r.get_str("registered_at"),
                "status": r.get_i64("status"),
            })
        })
        .collect();
    Ok(json!({
        "month": month,
        "items": items,
    }))
}

pub async fn confirm_pending(
    db: &DbPool,
    actor: &str,
    target_username: &str,
    clock: &SystemClockState,
) -> AppResult<Value> {
    let clean_target = target_username.trim();
    if clean_target.is_empty() {
        return Err(AppError::bad_request("用户名不能为空"));
    }
    if clean_target == actor.trim() {
        return Err(AppError::forbidden("不能确认本人的外勤登记"));
    }
    let month = current_month(clock);
    let row = db
        .fetch_optional(
            "SELECT status, registered_at FROM field_duty WHERE month=? AND username=?",
            &[month.clone().into(), clean_target.into()],
        )
        .await?
        .ok_or_else(|| AppError::not_found("未找到该成员的待确认外勤"))?;
    let st = row.get_i64("status");
    let reg_at = row.get_str("registered_at");
    if st == 2 {
        return Ok(json!({
            "month": month,
            "status": 2,
            "label": status_label(2),
            "registered": true,
            "registered_at": reg_at,
        }));
    }
    if st != 1 {
        return Err(AppError::bad_request("该记录不在待确认状态"));
    }
    db.execute(
        "UPDATE field_duty SET status=2 WHERE month=? AND username=? AND status=1",
        &[month.clone().into(), clean_target.into()],
    )
    .await?;
    Ok(json!({
        "month": month,
        "status": 2,
        "label": status_label(2),
        "registered": true,
        "registered_at": reg_at,
    }))
}

pub async fn reject_pending(
    db: &DbPool,
    actor: &str,
    target_username: &str,
    clock: &SystemClockState,
) -> AppResult<Value> {
    let clean_target = target_username.trim();
    if clean_target == actor.trim() {
        return Err(AppError::forbidden("不能操作本人的外勤登记"));
    }
    let month = current_month(clock);
    let row = db
        .fetch_optional(
            "SELECT status FROM field_duty WHERE month=? AND username=?",
            &[month.clone().into(), clean_target.into()],
        )
        .await?
        .ok_or_else(|| AppError::not_found("未找到该成员的待确认外勤"))?;
    if row.get_i64("status") == 2 {
        return Err(AppError::bad_request("已确认的外勤无法退回"));
    }
    db.execute(
        "DELETE FROM field_duty WHERE month=? AND username=? AND status=1",
        &[month.clone().into(), clean_target.into()],
    )
    .await?;
    Ok(json!({
        "month": month,
        "username": clean_target,
        "registered": false,
        "registered_at": null,
        "manual": false,
    }))
}

/// Exact `GET /api/admin/field-duty` response matching `web/field-admin.js`!
pub async fn admin_board(
    db: &DbPool,
    month_opt: Option<&str>,
    clock: &SystemClockState,
) -> AppResult<Value> {
    let current = current_month(clock);
    let month = month_opt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| current.clone());

    let acct_rows = db
        .fetch_all(
            "SELECT m.username, COALESCE(g.permissions, m.permissions) AS perms \
             FROM member_accounts m \
             LEFT JOIN permission_groups g ON g.id = CASE WHEN m.group_id='' THEN 'member' ELSE m.group_id END \
             WHERE m.active=1",
            &[],
        )
        .await?;
    let mut eligible: Vec<String> = acct_rows
        .into_iter()
        .filter(|r| permissions::decode_perms(&r.get_str("perms")).contains("member_field"))
        .map(|r| r.get_str("username"))
        .collect();

    let fd_rows = db
        .fetch_all(
            "SELECT username, registered_at, manual, status FROM field_duty WHERE month=?",
            &[month.clone().into()],
        )
        .await?;
    let stored = fd_rows.len() as i64;
    let mut pending = 0i64;
    let mut fd_map: HashMap<String, (String, bool, i64)> = HashMap::new();
    for r in fd_rows {
        let st = r.get_i64("status");
        if st == 1 {
            pending += 1;
        }
        fd_map.insert(
            r.get_str("username"),
            (r.get_str("registered_at"), r.get_bool("manual"), st),
        );
    }

    let mut rows_out: Vec<(bool, String, Option<String>, bool)> = Vec::with_capacity(eligible.len());
    let mut registered_count = 0i64;
    for u in eligible.drain(..) {
        let (reg_at, manual, status) = fd_map
            .get(&u)
            .cloned()
            .unwrap_or_else(|| (String::new(), false, 0));
        let is_registered = status == 2;
        if is_registered {
            registered_count += 1;
        }
        let shown_at = if is_registered && !reg_at.is_empty() {
            Some(reg_at)
        } else {
            None
        };
        rows_out.push((is_registered, u, shown_at, manual));
    }
    rows_out.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let total = rows_out.len() as i64;
    let items: Vec<Value> = rows_out
        .into_iter()
        .map(|(registered, username, registered_at, manual)| {
            json!({
                "username": username,
                "registered": registered,
                "registered_at": registered_at,
                "manual": manual,
            })
        })
        .collect();

    let (first, last) = month_span(db, &current).await?;
    let previous = if month > first {
        Some(shift_month(&month, -1)?)
    } else {
        None
    };
    let next = if month < last {
        Some(shift_month(&month, 1)?)
    } else {
        None
    };

    Ok(json!({
        "month": month,
        "registered": registered_count,
        "total": total,
        "stored": stored,
        "pending": pending,
        "current": current,
        "first": first,
        "last": last,
        "previous": previous,
        "next": next,
        "items": items,
    }))
}

pub async fn month_summary(db: &DbPool, month: &str) -> AppResult<Value> {
    let rows = db
        .fetch_all(
            "SELECT status, COUNT(*) AS c FROM field_duty WHERE month=? GROUP BY status",
            &[month.into()],
        )
        .await?;
    let mut pending = 0i64;
    let mut confirmed = 0i64;
    let mut none = 0i64;
    for r in rows {
        match r.get_i64("status") {
            1 => pending = r.get_i64("c"),
            2 => confirmed = r.get_i64("c"),
            _ => none += r.get_i64("c"),
        }
    }
    Ok(json!({
        "month": month,
        "total": pending + confirmed + none,
        "registered": confirmed,
        "pending": pending,
        "confirmed": confirmed,
        "none": none,
    }))
}

pub async fn admin_set_registered(
    db: &DbPool,
    month: &str,
    username: &str,
    registered: bool,
    clock: &SystemClockState,
) -> AppResult<Value> {
    if !registered {
        db.execute(
            "DELETE FROM field_duty WHERE month=? AND username=?",
            &[month.into(), username.into()],
        )
        .await?;
        Ok(json!({
            "month": month,
            "username": username,
            "registered": false,
            "registered_at": null,
            "manual": true,
        }))
    } else {
        let now_iso = clock.now_iso();
        let sql = if db.is_mysql() {
            "INSERT INTO field_duty(month, username, registered_at, manual, status) VALUES(?, ?, ?, 1, 2) \
             ON DUPLICATE KEY UPDATE registered_at=VALUES(registered_at), manual=1, status=2"
        } else {
            "INSERT INTO field_duty(month, username, registered_at, manual, status) VALUES(?, ?, ?, 1, 2) \
             ON CONFLICT(month, username) DO UPDATE SET registered_at=excluded.registered_at, manual=1, status=2"
        };
        db.execute(
            sql,
            &[month.into(), username.into(), now_iso.clone().into()],
        )
        .await?;
        Ok(json!({
            "month": month,
            "username": username,
            "registered": true,
            "registered_at": now_iso,
            "manual": true,
        }))
    }
}

pub async fn admin_clear_month(db: &DbPool, month: &str) -> AppResult<Value> {
    let mut summary = month_summary(db, month).await?;
    let (n, _) = db
        .execute("DELETE FROM field_duty WHERE month=?", &[month.into()])
        .await?;
    summary["deleted"] = json!(n);
    Ok(summary)
}
