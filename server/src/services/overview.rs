use crate::db::DbPool;
use crate::error::{AppError, AppResult};
use crate::services::schedule::{load_attendance_for_shifts, shift_bounds};
use crate::services::settings::{DutySettings, SystemClockState};
use chrono::{DateTime, Datelike, Duration, NaiveDate};
use pinyin::ToPinyin;
use serde_json::{json, Value};
use std::collections::HashMap;

/// Exact status evaluation matching `server/overview.py` & `test_recorded_attendance.py`:
/// 1. `status_override` takes precedence if non-empty.
/// 2. `final_status` takes precedence if non-empty (recorded at check-in or finalized absence).
/// 3. Legacy row with `checked_at` set but no `final_status`/`status_override` => `"unconfirmed"`.
/// 4. Unchecked row: if past absent cutoff => `"absent"`, else `"pending"`.
pub fn compute_member_status(
    day: &str,
    start: &str,
    end: &str,
    checked_at: Option<&str>,
    status_override: &str,
    final_status: &str,
    rules: &DutySettings,
    now: DateTime<chrono_tz::Tz>,
) -> String {
    if !status_override.is_empty() {
        return status_override.to_string();
    }
    if !final_status.is_empty() {
        return final_status.to_string();
    }
    if checked_at.map(|s| !s.is_empty()).unwrap_or(false) {
        return "unconfirmed".to_string();
    }
    if let Ok((start_dt, end_dt)) = shift_bounds(day, start, end) {
        let cutoff = (start_dt + Duration::minutes(rules.absent_minutes)).min(end_dt);
        if now >= cutoff {
            return "absent".to_string();
        }
    }
    "pending".to_string()
}

pub fn pinyin_sort_key(name: &str) -> String {
    let mut out = String::with_capacity(name.len() * 2);
    for ch in name.chars() {
        if let Some(p) = ch.to_pinyin() {
            out.push_str(p.plain());
        } else {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

pub fn month_bounds(month: &str) -> AppResult<(String, String)> {
    let first = NaiveDate::parse_from_str(&format!("{month}-01"), "%Y-%m-%d")
        .map_err(|_| AppError::bad_request("月份格式应为 YYYY-MM"))?;
    let next_month = if first.month() == 12 {
        NaiveDate::from_ymd_opt(first.year() + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(first.year(), first.month() + 1, 1)
    }
    .ok_or_else(|| AppError::bad_request("无效月份"))?;
    let last = next_month - Duration::days(1);
    Ok((
        first.format("%Y-%m-%d").to_string(),
        last.format("%Y-%m-%d").to_string(),
    ))
}

pub fn week_bounds(anchor: NaiveDate) -> (String, String) {
    let weekday = anchor.weekday().num_days_from_monday() as i64;
    let monday = anchor - Duration::days(weekday);
    let sunday = monday + Duration::days(6);
    (
        monday.format("%Y-%m-%d").to_string(),
        sunday.format("%Y-%m-%d").to_string(),
    )
}

/// Optimized overview endpoint (NO write transaction on GET, single batch attendance load).
pub async fn get_overview(
    db: &DbPool,
    month_opt: Option<&str>,
    week_opt: Option<&str>,
    rules: &DutySettings,
    clock: &SystemClockState,
) -> AppResult<Value> {
    let now = clock.now_shanghai();
    let month = month_opt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| now.format("%Y-%m").to_string());
    let (m_start, m_end) = month_bounds(&month)?;

    let week_anchor = match week_opt.map(str::trim).filter(|s| !s.is_empty()) {
        Some(w) => NaiveDate::parse_from_str(w, "%Y-%m-%d")
            .map_err(|_| AppError::bad_request("周日期格式应为 YYYY-MM-DD"))?,
        None => now.date_naive(),
    };
    let (w_start, w_end) = week_bounds(week_anchor);

    // Fetch week shifts with optional slot info
    let week_rows = db
        .fetch_all(
            "SELECT s.id, s.day, s.start, s.end, s.location, s.note, s.special, wi.slot \
             FROM shifts s LEFT JOIN weekly_instances wi ON wi.shift_id=s.id \
             WHERE s.day>=? AND s.day<=? ORDER BY s.day, s.start, s.id",
            &[w_start.clone().into(), w_end.clone().into()],
        )
        .await?;
    let week_ids: Vec<i64> = week_rows.iter().map(|r| r.get_i64("id")).collect();
    let week_att = load_attendance_for_shifts(db, &week_ids).await?;

    let mut week_shifts = Vec::with_capacity(week_rows.len());
    for r in week_rows {
        let id = r.get_i64("id");
        let s_day = r.get_str("day");
        let s_start = r.get_str("start");
        let s_end = r.get_str("end");
        let members: Vec<Value> = week_att
            .get(&id)
            .cloned()
            .unwrap_or_default()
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
                    "checkin_method": m.checkin_method,
                    "status": st,
                    "status_override": m.status_override,
                })
            })
            .collect();
        week_shifts.push(json!({
            "id": id,
            "day": s_day,
            "start": s_start,
            "end": s_end,
            "location": r.get_str("location"),
            "note": r.get_str("note"),
            "special": r.get_i64("special"),
            "slot": r.0.get("slot").cloned().unwrap_or(Value::Null),
            "weekly_slot": r.0.get("slot"),
            "members": members,
        }));
    }

    // Monthly attendance stats (shifts + attendance_history)
    let mut on_time = 0i64;
    let mut late = 0i64;
    let mut absent = 0i64;
    let mut pending = 0i64;
    let mut unconfirmed = 0i64;

    let m_rows = db
        .fetch_all(
            "SELECT s.day, s.start, s.end, a.checked_at, a.status_override, a.final_status \
             FROM attendance a JOIN shifts s ON s.id=a.shift_id \
             WHERE s.day>=? AND s.day<=?",
            &[m_start.clone().into(), m_end.clone().into()],
        )
        .await?;
    for r in m_rows {
        let st = compute_member_status(
            &r.get_str("day"),
            &r.get_str("start"),
            &r.get_str("end"),
            r.get_opt_str("checked_at").as_deref(),
            &r.get_str("status_override"),
            &r.get_str("final_status"),
            rules,
            now,
        );
        match st.as_str() {
            "on_time" => on_time += 1,
            "late" => late += 1,
            "absent" => absent += 1,
            "unconfirmed" => unconfirmed += 1,
            _ => pending += 1,
        }
    }

    let h_rows = db
        .fetch_all(
            "SELECT final_status, checked_at FROM attendance_history WHERE day>=? AND day<=?",
            &[m_start.clone().into(), m_end.clone().into()],
        )
        .await?;
    for r in h_rows {
        let fs = r.get_str("final_status");
        match fs.as_str() {
            "on_time" => on_time += 1,
            "late" => late += 1,
            "absent" => absent += 1,
            _ => {
                if !r.get_str("checked_at").is_empty() {
                    unconfirmed += 1;
                }
            }
        }
    }

    let total = on_time + late + absent + pending + unconfirmed;
    // Supply the week board used to open individual attendance records in the workspace.
    let monday = week_anchor - Duration::days(i64::from(week_anchor.weekday().num_days_from_monday()));
    let current = week_bounds(now.date_naive()).0;
    let span = db.fetch_optional("SELECT MIN(day) AS first, MAX(day) AS last FROM shifts", &[]).await?;
    let first = span.as_ref().and_then(|r| r.get_opt_str("first")).unwrap_or_else(|| current.clone());
    let last = span.as_ref().and_then(|r| r.get_opt_str("last")).unwrap_or_else(|| current.clone());
    let days: Vec<_> = (0..7).map(|weekday| {
        let day = (monday + Duration::days(weekday)).to_string();
        let shifts: Vec<_> = week_shifts.iter().filter(|s| s["day"] == day).collect();
        json!({"day": day, "weekday": weekday, "shifts": shifts})
    }).collect();
    let today = clock.today_str();
    let timeline = crate::services::schedule::list_day(db, &today, None, rules, clock).await?;
    let members = week_shifts.iter().filter_map(|s| s["members"].as_array()).flatten();
    let decided = on_time + late + absent;
    Ok(json!({
        "month": month,
        "today": today,
        "timeline": timeline,
        "week": {"days": days, "start": w_start, "end": w_end, "current": current,
                 "previous": (first < w_start || current < w_start).then(|| (monday - Duration::weeks(1)).to_string()),
                 "next": (last > w_end || current > w_end).then(|| (monday + Duration::weeks(1)).to_string()),
                 "shifts": week_shifts.len(), "people": members.clone().count(),
                 "checked": members.filter(|m| m["checked_at"].is_string()).count()},
        "week_start": w_start,
        "week_end": w_end,
        "stats": {
            "total": total,
            "on_time": on_time,
            "rate": (decided > 0).then(|| (1000.0 * on_time as f64 / decided as f64).round() / 10.0),
            "late": late,
            "absent": absent,
            "pending": pending,
            "unconfirmed": unconfirmed,
        },
        "shifts": week_shifts,
    }))
}

pub async fn get_anomalies(
    db: &DbPool,
    month_opt: Option<&str>,
    rules: &DutySettings,
    clock: &SystemClockState,
) -> AppResult<Value> {
    let now = clock.now_shanghai();
    let month = month_opt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| now.format("%Y-%m").to_string());
    let (m_start, m_end) = month_bounds(&month)?;

    let mut per_user: HashMap<String, (i64, i64)> = HashMap::new(); // (late, absent)
    let rows = db
        .fetch_all(
            "SELECT a.name, s.day, s.start, s.end, a.checked_at, a.status_override, a.final_status \
             FROM attendance a JOIN shifts s ON s.id=a.shift_id \
             WHERE s.day>=? AND s.day<=?",
            &[m_start.clone().into(), m_end.clone().into()],
        )
        .await?;
    for r in rows {
        let st = compute_member_status(
            &r.get_str("day"),
            &r.get_str("start"),
            &r.get_str("end"),
            r.get_opt_str("checked_at").as_deref(),
            &r.get_str("status_override"),
            &r.get_str("final_status"),
            rules,
            now,
        );
        if st == "late" || st == "absent" {
            let entry = per_user.entry(r.get_str("name")).or_insert((0, 0));
            if st == "late" {
                entry.0 += 1;
            } else {
                entry.1 += 1;
            }
        }
    }

    let h_rows = db
        .fetch_all(
            "SELECT name, final_status FROM attendance_history WHERE day>=? AND day<=? AND final_status IN ('late', 'absent')",
            &[m_start.into(), m_end.into()],
        )
        .await?;
    for r in h_rows {
        let entry = per_user.entry(r.get_str("name")).or_insert((0, 0));
        if r.get_str("final_status") == "late" {
            entry.0 += 1;
        } else {
            entry.1 += 1;
        }
    }

    let mut list: Vec<(String, String, i64, i64)> = per_user
        .into_iter()
        .map(|(name, (l, a))| {
            let key = pinyin_sort_key(&name);
            (name, key, l, a)
        })
        .collect();
    list.sort_by(|a, b| {
        (b.2 + b.3)
            .cmp(&(a.2 + a.3))
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.0.cmp(&b.0))
    });

    let items: Vec<Value> = list
        .into_iter()
        .map(|(name, _, late, absent)| {
            json!({
                "name": name,
                "late": late,
                "absent": absent,
                "total": late + absent,
            })
        })
        .collect();

    Ok(json!({
        "month": month,
        "items": items,
    }))
}

pub async fn member_schedule_list(
    db: &DbPool,
    week_opt: Option<&str>,
    clock: &SystemClockState,
) -> AppResult<Value> {
    let now = clock.now_shanghai();
    let anchor = match week_opt.map(str::trim).filter(|s| !s.is_empty()) {
        Some(w) => NaiveDate::parse_from_str(w, "%Y-%m-%d")
            .map_err(|_| AppError::bad_request("周日期格式应为 YYYY-MM-DD"))?,
        None => now.date_naive(),
    };
    let (w_start, w_end) = week_bounds(anchor);
    let rows = db
        .fetch_all(
            "SELECT s.id, s.day, s.start, s.end, s.location, s.note, s.special, wi.slot \
             FROM shifts s LEFT JOIN weekly_instances wi ON wi.shift_id=s.id \
             WHERE s.day>=? AND s.day<=? ORDER BY s.day, s.start, s.id",
            &[w_start.clone().into(), w_end.clone().into()],
        )
        .await?;
    let ids: Vec<i64> = rows.iter().map(|r| r.get_i64("id")).collect();
    let att = load_attendance_for_shifts(db, &ids).await?;
    let shifts: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let id = r.get_i64("id");
            // Member schedule list omits attendance status/checked_at per privacy requirement
            let members: Vec<String> = att
                .get(&id)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|m| m.name)
                .collect();
            json!({
                "id": id,
                "day": r.get_str("day"),
                "start": r.get_str("start"),
                "end": r.get_str("end"),
                "location": r.get_str("location"),
                "note": r.get_str("note"),
                "special": r.get_i64("special"),
                "slot": r.0.get("slot").cloned().unwrap_or(Value::Null),
                "members": members,
            })
        })
        .collect();
    Ok(json!({
        "week_start": w_start,
        "week_end": w_end,
        "shifts": shifts,
    }))
}

pub async fn set_attendance_override(
    db: &DbPool,
    shift_id: i64,
    name: &str,
    status: &str,
) -> AppResult<()> {
    if !matches!(status, "on_time" | "late" | "absent" | "") {
        return Err(AppError::bad_request("状态必须为 on_time、late、absent 或空"));
    }
    let (n, _) = db
        .execute(
            "UPDATE attendance SET status_override=?, final_status=? WHERE shift_id=? AND name=?",
            &[status.into(), status.into(), shift_id.into(), name.into()],
        )
        .await?;
    if n == 0 {
        return Err(AppError::not_found("考勤记录不存在"));
    }
    Ok(())
}
