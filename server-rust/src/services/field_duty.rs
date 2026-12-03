use crate::db::DbPool;
use crate::error::{AppError, AppResult};
use crate::permissions;
use crate::services::overview::pinyin_sort_key;
use crate::services::settings::SystemClockState;
use serde_json::{json, Value};
use std::collections::HashMap;

pub fn current_month(clock: &SystemClockState) -> String {
    clock.now_shanghai().format("%Y-%m").to_string()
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
        Some(r) => json!({
            "month": month,
            "registered": r.get_i64("status") > 0,
            "status": r.get_i64("status"),
            "registered_at": r.get_str("registered_at"),
            "manual": r.get_bool("manual"),
        }),
        None => json!({
            "month": month,
            "registered": false,
            "status": 0,
            "registered_at": null,
            "manual": false,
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
                "ok": true,
                "month": month,
                "status": st,
                "registered_at": r.get_str("registered_at"),
                "already_registered": true,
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
        "ok": true,
        "month": month,
        "status": 1,
        "registered_at": now_iso,
        "already_registered": false,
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

/// Peer confirmation: strictly denies self-approval (including whitespace variants)!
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
    if st == 2 {
        return Ok(json!({
            "ok": true,
            "month": month,
            "username": clean_target,
            "status": 2,
            "already_confirmed": true,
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
        "ok": true,
        "month": month,
        "username": clean_target,
        "status": 2,
        "already_confirmed": false,
    }))
}

/// Reject pending field duty (`status=1 -> delete`). Cannot undo confirmed (`status=2`).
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
        "ok": true,
        "month": month,
        "username": clean_target,
    }))
}

/// Admin monthly field-duty board — single JOIN eliminates the Python N+1 `_eligible_accounts()` loop!
pub async fn admin_board(
    db: &DbPool,
    month_opt: Option<&str>,
    clock: &SystemClockState,
) -> AppResult<Value> {
    let month = month_opt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| current_month(clock));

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
    let mut fd_map: HashMap<String, (String, bool, i64)> = HashMap::new();
    for r in fd_rows {
        let u = r.get_str("username");
        if !eligible.contains(&u) {
            eligible.push(u.clone());
        }
        fd_map.insert(u, (r.get_str("registered_at"), r.get_bool("manual"), r.get_i64("status")));
    }

    eligible.sort_by(|a, b| pinyin_sort_key(a).cmp(&pinyin_sort_key(b)).then_with(|| a.cmp(b)));

    let mut confirmed = 0i64;
    let mut pending = 0i64;
    let mut unregistered = 0i64;
    let mut items = Vec::with_capacity(eligible.len());

    for u in eligible {
        let (reg_at, manual, status) = fd_map
            .get(&u)
            .cloned()
            .unwrap_or_else(|| (String::new(), false, 0));
        match status {
            2 => confirmed += 1,
            1 => pending += 1,
            _ => unregistered += 1,
        }
        items.push(json!({
            "username": u,
            "status": status,
            "registered_at": if reg_at.is_empty() { Value::Null } else { Value::String(reg_at) },
            "manual": manual,
        }));
    }

    Ok(json!({
        "month": month,
        "summary": {
            "total": confirmed + pending + unregistered,
            "confirmed": confirmed,
            "pending": pending,
            "unregistered": unregistered,
        },
        "items": items,
    }))
}

pub async fn admin_set_status(
    db: &DbPool,
    month: &str,
    username: &str,
    status: i64,
    clock: &SystemClockState,
) -> AppResult<()> {
    if !(0..=2).contains(&status) {
        return Err(AppError::bad_request("状态必须为 0、1 或 2"));
    }
    if status == 0 {
        db.execute(
            "DELETE FROM field_duty WHERE month=? AND username=?",
            &[month.into(), username.into()],
        )
        .await?;
    } else {
        let now_iso = clock.now_iso();
        let sql = if db.is_mysql() {
            "INSERT INTO field_duty(month, username, registered_at, manual, status) VALUES(?, ?, ?, 1, ?) \
             ON DUPLICATE KEY UPDATE manual=1, status=VALUES(status)"
        } else {
            "INSERT INTO field_duty(month, username, registered_at, manual, status) VALUES(?, ?, ?, 1, ?) \
             ON CONFLICT(month, username) DO UPDATE SET manual=1, status=excluded.status"
        };
        db.execute(
            sql,
            &[month.into(), username.into(), now_iso.into(), status.into()],
        )
        .await?;
    }
    Ok(())
}

pub async fn admin_clear_month(db: &DbPool, month: &str) -> AppResult<u64> {
    let (n, _) = db
        .execute("DELETE FROM field_duty WHERE month=?", &[month.into()])
        .await?;
    Ok(n)
}
