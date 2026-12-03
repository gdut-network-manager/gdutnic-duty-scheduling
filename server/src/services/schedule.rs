use crate::db::{DbPool, Val};
use crate::error::{AppError, AppResult};
use crate::services::overview::compute_member_status;
use crate::services::settings::{DutySettings, SystemClockState};
use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
use chrono_tz::Asia::Shanghai;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

pub fn shift_bounds(day: &str, start: &str, end: &str) -> AppResult<(DateTime<chrono_tz::Tz>, DateTime<chrono_tz::Tz>)> {
    let d = NaiveDate::parse_from_str(day, "%Y-%m-%d")
        .map_err(|_| AppError::bad_request("日期格式应为 YYYY-MM-DD"))?;
    let st = NaiveTime::parse_from_str(start, "%H:%M")
        .map_err(|_| AppError::bad_request("时间格式应为 HH:MM"))?;
    let et = NaiveTime::parse_from_str(end, "%H:%M")
        .map_err(|_| AppError::bad_request("时间格式应为 HH:MM"))?;
    let s_dt = Shanghai
        .from_local_datetime(&NaiveDateTime::new(d, st))
        .earliest()
        .ok_or_else(|| AppError::bad_request("无效开始时间"))?;
    let mut e_dt = Shanghai
        .from_local_datetime(&NaiveDateTime::new(d, et))
        .earliest()
        .ok_or_else(|| AppError::bad_request("无效结束时间"))?;
    if e_dt < s_dt {
        e_dt += Duration::days(1);
    }
    Ok((s_dt, e_dt))
}

pub fn validate_shift_body(body: &Value) -> AppResult<(String, String, String, String, String, Vec<String>)> {
    let day = body
        .get("day")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    NaiveDate::parse_from_str(&day, "%Y-%m-%d")
        .map_err(|_| AppError::bad_request("日期格式应为 YYYY-MM-DD"))?;

    let start = body
        .get("start")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let end = body
        .get("end")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if start.len() != 5 || end.len() != 5 {
        return Err(AppError::bad_request("时间格式应为 HH:MM"));
    }
    NaiveTime::parse_from_str(&start, "%H:%M")
        .map_err(|_| AppError::bad_request("时间格式应为 HH:MM"))?;
    NaiveTime::parse_from_str(&end, "%H:%M")
        .map_err(|_| AppError::bad_request("时间格式应为 HH:MM"))?;
    if start == end {
        return Err(AppError::bad_request(
            "开始和结束时间不能相同；结束早于开始时表示次日结束",
        ));
    }

    let location = body
        .get("location")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let note = body
        .get("note")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if location.chars().count() > 120 || note.chars().count() > 500 {
        return Err(AppError::bad_request("地点最多 120 字，备注最多 500 字"));
    }

    let raw_members = body
        .get("members")
        .and_then(Value::as_array)
        .ok_or_else(|| AppError::bad_request("请填写 1–100 位值班人员"))?;
    if raw_members.is_empty() || raw_members.len() > 100 {
        return Err(AppError::bad_request("请填写 1–100 位值班人员"));
    }
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    for m in raw_members {
        let s = m
            .as_str()
            .ok_or_else(|| AppError::bad_request("人员姓名不能为空且不能超过 40 字"))?
            .trim();
        if s.is_empty() || s.chars().count() > 40 {
            return Err(AppError::bad_request("人员姓名不能为空且不能超过 40 字"));
        }
        if seen.insert(s.to_string()) {
            names.push(s.to_string());
        }
    }
    Ok((day, start, end, location, note, names))
}

/// Optimized read-only day schedule listing (NO write transaction on GET!).
pub async fn list_day(
    db: &DbPool,
    day: &str,
    filter_name: Option<&str>,
    rules: &DutySettings,
    clock: &SystemClockState,
) -> AppResult<Vec<Value>> {
    let d = NaiveDate::parse_from_str(day, "%Y-%m-%d")
        .map_err(|_| AppError::bad_request("日期格式应为 YYYY-MM-DD"))?;
    let prev = (d - Duration::days(1)).format("%Y-%m-%d").to_string();

    let mut sql = "SELECT id, day, start, end, location, note, special FROM shifts WHERE (day=? OR (day=? AND end < start AND end > '00:00'))".to_string();
    let mut params: Vec<Val> = vec![day.into(), prev.into()];
    if let Some(n) = filter_name {
        sql.push_str(" AND EXISTS (SELECT 1 FROM attendance WHERE shift_id=shifts.id AND name=?)");
        params.push(n.into());
    }
    sql.push_str(" ORDER BY day, start, id");

    let rows = db.fetch_all(&sql, &params).await?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let shift_ids: Vec<i64> = rows.iter().map(|r| r.get_i64("id")).collect();
    let grouped = load_attendance_for_shifts(db, &shift_ids).await?;
    let now = clock.now_shanghai();

    let mut result = Vec::with_capacity(rows.len());
    for r in rows {
        let id = r.get_i64("id");
        let s_day = r.get_str("day");
        let s_start = r.get_str("start");
        let s_end = r.get_str("end");
        let members_raw = grouped.get(&id).cloned().unwrap_or_default();
        let members: Vec<Value> = members_raw
            .into_iter()
            .map(|m| {
                let st = compute_member_status(
                    &s_day,
                    &s_start,
                    &s_end,
                    m.checked_at.as_deref(),
                    &m.status_override,
                    &m.final_status,
                    rules,
                    now,
                );
                json!({
                    "name": m.name,
                    "checked_at": m.checked_at,
                    "status": st,
                })
            })
            .collect();
        result.push(json!({
            "id": id,
            "day": s_day,
            "start": s_start,
            "end": s_end,
            "location": r.get_str("location"),
            "note": r.get_str("note"),
            "special": r.get_i64("special"),
            "members": members,
        }));
    }
    Ok(result)
}

#[derive(Debug, Clone)]
pub struct AttendanceRec {
    pub shift_id: i64,
    pub name: String,
    pub checked_at: Option<String>,
    pub checkin_method: String,
    pub status_override: String,
    pub final_status: String,
}

pub async fn load_attendance_for_shifts(
    db: &DbPool,
    shift_ids: &[i64],
) -> AppResult<HashMap<i64, Vec<AttendanceRec>>> {
    let mut grouped: HashMap<i64, Vec<AttendanceRec>> = HashMap::new();
    if shift_ids.is_empty() {
        return Ok(grouped);
    }
    let placeholders = vec!["?"; shift_ids.len()].join(",");
    let sql = format!(
        "SELECT shift_id, name, checked_at, checkin_method, status_override, final_status FROM attendance WHERE shift_id IN ({placeholders}) ORDER BY shift_id, name"
    );
    let params: Vec<Val> = shift_ids.iter().map(|&id| id.into()).collect();
    let rows = db.fetch_all(&sql, &params).await?;
    for r in rows {
        let sid = r.get_i64("shift_id");
        grouped.entry(sid).or_default().push(AttendanceRec {
            shift_id: sid,
            name: r.get_str("name"),
            checked_at: r.get_opt_str("checked_at"),
            checkin_method: r.get_str("checkin_method"),
            status_override: r.get_str("status_override"),
            final_status: r.get_str("final_status"),
        });
    }
    Ok(grouped)
}

pub async fn list_special(
    db: &DbPool,
    from_day: Option<&str>,
    filter_name: Option<&str>,
    rules: &DutySettings,
    clock: &SystemClockState,
) -> AppResult<Vec<Value>> {
    let mut sql = "SELECT id, day, start, end, location, note, special FROM shifts WHERE special=1".to_string();
    let mut params: Vec<Val> = Vec::new();
    if let Some(fd) = from_day.map(str::trim).filter(|s| !s.is_empty()) {
        sql.push_str(" AND day>=?");
        params.push(fd.into());
    }
    if let Some(n) = filter_name {
        sql.push_str(" AND EXISTS (SELECT 1 FROM attendance WHERE shift_id=shifts.id AND name=?)");
        params.push(n.into());
    }
    sql.push_str(" ORDER BY day ASC, start ASC, id ASC");
    let rows = db.fetch_all(&sql, &params).await?;
    let ids: Vec<i64> = rows.iter().map(|r| r.get_i64("id")).collect();
    let grouped = load_attendance_for_shifts(db, &ids).await?;
    let now = clock.now_shanghai();
    Ok(rows
        .into_iter()
        .map(|r| {
            let id = r.get_i64("id");
            let s_day = r.get_str("day");
            let s_start = r.get_str("start");
            let s_end = r.get_str("end");
            let members: Vec<Value> = grouped
                .get(&id)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|m| filter_name.map(|fnm| fnm == m.name).unwrap_or(true))
                .map(|m| {
                    let st = compute_member_status(
                        &s_day,
                        &s_start,
                        &s_end,
                        m.checked_at.as_deref(),
                        &m.status_override,
                        &m.final_status,
                        rules,
                        now,
                    );
                    json!({
                        "name": m.name,
                        "checked_at": m.checked_at,
                        "status": st,
                    })
                })
                .collect();
            json!({
                "id": id,
                "day": s_day,
                "start": s_start,
                "end": s_end,
                "location": r.get_str("location"),
                "note": r.get_str("note"),
                "special": 1,
                "members": members,
            })
        })
        .collect())
}

pub async fn save_shift(
    db: &DbPool,
    body: &Value,
    shift_id: Option<i64>,
    expected_special: Option<bool>,
) -> AppResult<i64> {
    let (day, start, end, location, note, names) = validate_shift_body(body)?;
    let mut special = if body.get("special").and_then(Value::as_bool).unwrap_or(false) {
        1i64
    } else {
        0i64
    };

    let sid = match shift_id {
        None => {
            if let Some(exp) = expected_special {
                special = i64::from(exp);
            }
            let (_, id) = db
                .execute(
                    "INSERT INTO shifts(day, start, end, location, note, special) VALUES(?,?,?,?,?,?)",
                    &[
                        day.into(),
                        start.into(),
                        end.into(),
                        location.into(),
                        note.into(),
                        special.into(),
                    ],
                )
                .await?;
            id
        }
        Some(id) => {
            let old = db
                .fetch_optional("SELECT * FROM shifts WHERE id=?", &[id.into()])
                .await?
                .ok_or_else(|| AppError::not_found("班次不存在"))?;
            if let Some(exp) = expected_special {
                if old.get_bool("special") != exp {
                    return Err(AppError::not_found("班次不存在"));
                }
            }
            special = old.get_i64("special");
            let checked = db
                .fetch_all(
                    "SELECT name FROM attendance WHERE shift_id=? AND checked_at IS NOT NULL",
                    &[id.into()],
                )
                .await?;
            if !checked.is_empty() {
                let time_changed = old.get_str("day") != day
                    || old.get_str("start") != start
                    || old.get_str("end") != end;
                let removed_checked = checked
                    .iter()
                    .any(|r| !names.contains(&r.get_str("name")));
                if time_changed || removed_checked {
                    return Err(AppError::bad_request(
                        "已有签到，不能更改日期、时间或移除已签到人员",
                    ));
                }
            }
            db.execute(
                "UPDATE shifts SET day=?, start=?, end=?, location=?, note=?, special=? WHERE id=?",
                &[
                    day.into(),
                    start.into(),
                    end.into(),
                    location.into(),
                    note.into(),
                    special.into(),
                    id.into(),
                ],
            )
            .await?;
            id
        }
    };

    let existing_rows = db
        .fetch_all("SELECT name FROM attendance WHERE shift_id=?", &[sid.into()])
        .await?;
    let existing: HashSet<String> = existing_rows.into_iter().map(|r| r.get_str("name")).collect();
    for old_name in &existing {
        if !names.contains(old_name) {
            db.execute(
                "DELETE FROM attendance WHERE shift_id=? AND name=?",
                &[sid.into(), old_name.clone().into()],
            )
            .await?;
        }
    }
    for person in &names {
        if !existing.contains(person) {
            db.execute(
                "INSERT INTO attendance(shift_id, name, checked_at, status_override, final_status) VALUES(?, ?, NULL, '', '')",
                &[sid.into(), person.clone().into()],
            )
            .await?;
        }
    }
    Ok(sid)
}

pub async fn delete_shift(
    db: &DbPool,
    shift_id: i64,
    expected_special: Option<bool>,
) -> AppResult<()> {
    let old = db
        .fetch_optional("SELECT * FROM shifts WHERE id=?", &[shift_id.into()])
        .await?
        .ok_or_else(|| AppError::not_found("班次不存在"))?;
    if let Some(exp) = expected_special {
        if old.get_bool("special") != exp {
            return Err(AppError::not_found("班次不存在"));
        }
    }
    db.execute("DELETE FROM shifts WHERE id=?", &[shift_id.into()])
        .await?;
    Ok(())
}

/// Atomic check-in matching `server/schedule_store.py`:
/// - Allows check-in in `[start - early_minutes, end)` (records `'absent'` if `>= start + absent_minutes`).
/// - Chains paired adjacent shift `(0->1)` or `(2->3)` when `partner.start == end` (0-min gap).
pub async fn check_in(
    db: &DbPool,
    shift_id: i64,
    name: &str,
    rules: &DutySettings,
    clock: &SystemClockState,
    method: &str,
) -> AppResult<Value> {
    let shift = db
        .fetch_optional("SELECT * FROM shifts WHERE id=?", &[shift_id.into()])
        .await?
        .ok_or_else(|| AppError::not_found("班次不存在"))?;
    let att = db
        .fetch_optional(
            "SELECT checked_at, status_override, final_status FROM attendance WHERE shift_id=? AND name=?",
            &[shift_id.into(), name.into()],
        )
        .await?
        .ok_or_else(|| AppError::not_found("你不在该班次的值班名单中"))?;

    let now = clock.now_shanghai();
    let s_day = shift.get_str("day");
    let s_start = shift.get_str("start");
    let s_end = shift.get_str("end");
    let (start_dt, end_dt) = shift_bounds(&s_day, &s_start, &s_end)?;
    let earliest = start_dt - Duration::minutes(rules.early_minutes);
    let late_cutoff = start_dt + Duration::minutes(rules.late_minutes);
    let absent_cutoff = start_dt + Duration::minutes(rules.absent_minutes);

    let already_checked_in = att.get_opt_str("checked_at").is_some();
    let (checked_str, status) = if let Some(existing_ts) = att.get_opt_str("checked_at") {
        (existing_ts, att.get_str("final_status"))
    } else {
        if now < earliest {
            return Err(AppError::bad_request("尚未到可签到时间"));
        }
        if now >= end_dt {
            return Err(AppError::bad_request("该班次已结束，无法签到"));
        }
        let st = if now >= absent_cutoff {
            "absent"
        } else if now > late_cutoff {
            "late"
        } else {
            "normal"
        };
        (clock.now_iso(), st.to_string())
    };

    // Consecutive shift pairing: (0->1) and (2->3) with exact 0-min gap (`partner.start == end`)
    let mut partner_to_chain: Vec<(i64, String)> = Vec::new();
    let day_shifts = db
        .fetch_all(
            "SELECT id, day, start, end FROM shifts WHERE day=? ORDER BY start, id",
            &[s_day.into()],
        )
        .await?;
    if let Some(pos) = day_shifts.iter().position(|r| r.get_i64("id") == shift_id) {
        if pos % 2 == 0 {
            if let Some(partner) = day_shifts.get(pos + 1) {
                if let Ok((p_start, _)) = shift_bounds(
                    &partner.get_str("day"),
                    &partner.get_str("start"),
                    &partner.get_str("end"),
                ) {
                    if p_start == end_dt {
                        let pid = partner.get_i64("id");
                        let p_status = if now >= p_start + Duration::minutes(rules.absent_minutes) {
                            "absent"
                        } else if now > p_start + Duration::minutes(rules.late_minutes) {
                            "late"
                        } else {
                            "normal"
                        };
                        partner_to_chain.push((pid, p_status.to_string()));
                    }
                }
            }
        }
    }

    // sqlx transactions are backend-typed. Run the same conditional writes on both.
    macro_rules! write_attendance {
        ($pool:expr) => {{
            let mut tx = $pool.begin().await?;
            let update = "UPDATE attendance SET checked_at=?, final_status=?, checkin_method=? WHERE shift_id=? AND name=? AND checked_at IS NULL";
            let mut already = already_checked_in;
            if !already {
                let won = sqlx::query(update)
                    .bind(&checked_str)
                    .bind(&status)
                    .bind(method)
                    .bind(shift_id)
                    .bind(name)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                if won == 0 {
                    already = true;
                }
            }
            let mut chained = Vec::new();
            for (pid, p_status) in &partner_to_chain {
                if sqlx::query(update)
                    .bind(&checked_str)
                    .bind(p_status)
                    .bind(method)
                    .bind(*pid)
                    .bind(name)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected()
                    > 0
                {
                    chained.push(*pid);
                }
            }
            tx.commit().await?;
            (already, chained)
        }};
    }
    let (already, chained) = match db {
        DbPool::MySql(pool) => write_attendance!(pool),
        DbPool::Sqlite(pool) => write_attendance!(pool),
    };
    Ok(json!({
        "already_checked_in": already,
        "checked_at": checked_str,
        "chained": chained,
        "checkin_method": method,
    }))
}

/// Mark past unchecked attendance rows as `final_status='absent'` (run by background task).
pub async fn finalize_absences(
    db: &DbPool,
    rules: &DutySettings,
    clock: &SystemClockState,
) -> AppResult<u64> {
    let now = clock.now_shanghai();
    let today = now.format("%Y-%m-%d").to_string();
    let rows = db
        .fetch_all(
            "SELECT a.shift_id, a.name, s.day, s.start, s.end \
             FROM attendance a JOIN shifts s ON s.id=a.shift_id \
             WHERE a.checked_at IS NULL AND a.status_override='' AND a.final_status='' AND s.day <= ?",
            &[today.into()],
        )
        .await?;
    let mut updated = 0u64;
    for r in rows {
        if let Ok((start_dt, end_dt)) = shift_bounds(&r.get_str("day"), &r.get_str("start"), &r.get_str("end")) {
            let cutoff = (start_dt + Duration::minutes(rules.absent_minutes)).min(end_dt);
            if now >= cutoff {
                let (n, _) = db
                    .execute(
                        "UPDATE attendance SET final_status='absent' WHERE shift_id=? AND name=? AND checked_at IS NULL AND final_status=''",
                        &[r.get_i64("shift_id").into(), r.get_str("name").into()],
                    )
                    .await?;
                updated += n;
            }
        }
    }
    Ok(updated)
}

pub async fn archive_shifts(
    db: &DbPool,
    where_clause: &str,
    params: &[Val],
    clock: &SystemClockState,
) -> AppResult<u64> {
    let archived_at = clock.now_iso();
    let sql = format!(
        "SELECT s.id, s.day, s.start, s.end, s.location, s.note, a.name, a.checked_at, a.checkin_method, a.status_override, a.final_status \
         FROM shifts s JOIN attendance a ON a.shift_id=s.id \
         WHERE {where_clause} AND (a.checked_at IS NOT NULL OR a.status_override<>'' OR a.final_status<>'')"
    );
    let rows = db.fetch_all(&sql, params).await?;
    let mut count = 0u64;
    for r in rows {
        let final_st = if !r.get_str("status_override").is_empty() {
            r.get_str("status_override")
        } else {
            r.get_str("final_status")
        };
        db.execute(
            "INSERT INTO attendance_history(day, start, end, name, checked_at, location, note, archived_at, final_status, checkin_method) VALUES(?,?,?,?,?,?,?,?,?,?)",
            &[
                r.get_str("day").into(),
                r.get_str("start").into(),
                r.get_str("end").into(),
                r.get_str("name").into(),
                r.get_opt_str("checked_at").unwrap_or_default().into(),
                r.get_str("location").into(),
                r.get_str("note").into(),
                archived_at.clone().into(),
                final_st.into(),
                r.get_str("checkin_method").into(),
            ],
        )
        .await?;
        count += 1;
    }
    Ok(count)
}

pub async fn clear_all_schedules(db: &DbPool, clock: &SystemClockState) -> AppResult<(u64, u64)> {
    let archived = archive_shifts(db, "1=1", &[], clock).await?;
    let (deleted, _) = db.execute("DELETE FROM shifts", &[]).await?;
    let _ = db.execute("DELETE FROM weekly_instances", &[]).await;
    Ok((deleted, archived))
}

pub fn parse_week_start_end(start_str: &str) -> AppResult<(String, String)> {
    let d = NaiveDate::parse_from_str(start_str.trim(), "%Y-%m-%d")
        .map_err(|_| AppError::bad_request("日期格式应为 YYYY-MM-DD"))?;
    let end = d + Duration::days(6);
    Ok((d.format("%Y-%m-%d").to_string(), end.format("%Y-%m-%d").to_string()))
}

pub async fn week_summary(db: &DbPool, start_day: &str) -> AppResult<Value> {
    let (w_start, w_end) = parse_week_start_end(start_day)?;
    let s_count = db
        .fetch_optional(
            "SELECT COUNT(*) AS c FROM shifts WHERE day>=? AND day<=?",
            &[w_start.clone().into(), w_end.clone().into()],
        )
        .await?
        .map(|r| r.get_i64("c"))
        .unwrap_or(0);
    let p_count = db
        .fetch_optional(
            "SELECT COUNT(*) AS c FROM attendance a JOIN shifts s ON s.id=a.shift_id WHERE s.day>=? AND s.day<=?",
            &[w_start.clone().into(), w_end.clone().into()],
        )
        .await?
        .map(|r| r.get_i64("c"))
        .unwrap_or(0);
    let c_count = db
        .fetch_optional(
            "SELECT COUNT(*) AS c FROM attendance a JOIN shifts s ON s.id=a.shift_id WHERE s.day>=? AND s.day<=? AND a.checked_at IS NOT NULL",
            &[w_start.clone().into(), w_end.clone().into()],
        )
        .await?
        .map(|r| r.get_i64("c"))
        .unwrap_or(0);
    Ok(json!({
        "week_start": w_start,
        "week_end": w_end,
        "shifts": s_count,
        "people": p_count,
        "checked": c_count,
    }))
}

pub async fn clear_week(db: &DbPool, start_day: &str, clock: &SystemClockState) -> AppResult<Value> {
    let (w_start, w_end) = parse_week_start_end(start_day)?;
    let archived = archive_shifts(
        db,
        "s.day>=? AND s.day<=?",
        &[w_start.clone().into(), w_end.clone().into()],
        clock,
    )
    .await?;
    let _ = db
        .execute(
            "DELETE FROM weekly_instances WHERE day>=? AND day<=?",
            &[w_start.clone().into(), w_end.clone().into()],
        )
        .await;
    let (deleted, _) = db
        .execute(
            "DELETE FROM shifts WHERE day>=? AND day<=?",
            &[w_start.clone().into(), w_end.clone().into()],
        )
        .await?;
    Ok(json!({
        "week_start": w_start,
        "week_end": w_end,
        "deleted": deleted,
        "archived": archived,
    }))
}

pub async fn attendance_history(db: &DbPool) -> AppResult<Vec<Value>> {
    let rows = db
        .fetch_all(
            "SELECT id, day, start, end, name, checked_at, checkin_method, location, note, archived_at, final_status FROM attendance_history ORDER BY day DESC, start DESC, id DESC",
            &[],
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get_i64("id"),
                "day": r.get_str("day"),
                "start": r.get_str("start"),
                "end": r.get_str("end"),
                "name": r.get_str("name"),
                "checked_at": r.get_str("checked_at"),
                "checkin_method": r.get_str("checkin_method"),
                "location": r.get_str("location"),
                "note": r.get_str("note"),
                "archived_at": r.get_str("archived_at"),
                "final_status": r.get_str("final_status"),
            })
        })
        .collect())
}
