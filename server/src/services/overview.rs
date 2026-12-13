use crate::db::DbPool;
use crate::error::{AppError, AppResult};
use crate::services::schedule::{load_attendance_for_shifts, shift_bounds, AttendanceRec};
use crate::services::settings::{DutySettings, SystemClockState};
use chrono::{DateTime, Datelike, Duration, NaiveDate};
use pinyin::ToPinyin;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

pub const MANUAL_STATUSES: [&str; 3] = ["normal", "late", "absent"];

/// Exact status evaluation matching `server/overview.py`:
/// 1. `status_override` in ('normal', 'late', 'absent') takes precedence.
/// 2. `final_status` in ('normal', 'late', 'absent') takes precedence.
/// 3. Legacy row with `checked_at` set => `"unconfirmed"`, else `"pending"`.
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
    if MANUAL_STATUSES.contains(&status_override) {
        return status_override.to_string();
    }
    if status_override == "on_time" {
        return "normal".to_string();
    }
    if MANUAL_STATUSES.contains(&final_status) {
        return final_status.to_string();
    }
    if final_status == "on_time" {
        return "normal".to_string();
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

pub fn month_bounds(month: &str) -> AppResult<(NaiveDate, NaiveDate)> {
    let first = NaiveDate::parse_from_str(&format!("{month}-01"), "%Y-%m-%d")
        .map_err(|_| AppError::bad_request("月份格式应为 YYYY-MM"))?;
    let next_month = if first.month() == 12 {
        NaiveDate::from_ymd_opt(first.year() + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(first.year(), first.month() + 1, 1)
    }
    .ok_or_else(|| AppError::bad_request("无效月份"))?;
    let last = next_month - Duration::days(1);
    Ok((first, last))
}

pub fn week_monday(anchor: NaiveDate) -> NaiveDate {
    let weekday = anchor.weekday().num_days_from_monday() as i64;
    anchor - Duration::days(weekday)
}

async fn week_span(db: &DbPool, now: DateTime<chrono_tz::Tz>) -> AppResult<(NaiveDate, NaiveDate, NaiveDate)> {
    let current = week_monday(now.date_naive());
    let row = db
        .fetch_optional("SELECT MIN(day) AS first, MAX(day) AS last FROM shifts", &[])
        .await?;
    let mut earliest = current;
    let mut latest = current;
    if let Some(r) = row {
        if let Some(f) = r.get_opt_str("first").and_then(|s| NaiveDate::parse_from_str(&s, "%Y-%m-%d").ok()) {
            let fw = week_monday(f);
            if fw < earliest {
                earliest = fw;
            }
        }
        if let Some(l) = r.get_opt_str("last").and_then(|s| NaiveDate::parse_from_str(&s, "%Y-%m-%d").ok()) {
            let lw = week_monday(l);
            if lw > latest {
                latest = lw;
            }
        }
    }
    Ok((earliest, latest, current))
}

fn build_shift_payload(
    row: &crate::db::DbRow,
    att_list: &[AttendanceRec],
    rules: &DutySettings,
    now: DateTime<chrono_tz::Tz>,
) -> Value {
    let id = row.get_i64("id");
    let s_day = row.get_str("day");
    let s_start = row.get_str("start");
    let s_end = row.get_str("end");

    let mut members = Vec::with_capacity(att_list.len());
    let mut late_names = Vec::new();
    let mut absent_names = Vec::new();

    for m in att_list {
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
        if st == "late" {
            late_names.push(m.name.clone());
        } else if st == "absent" {
            absent_names.push(m.name.clone());
        }
        members.push(json!({
            "name": m.name,
            "checked_at": m.checked_at,
            "checkin_method": m.checkin_method,
            "status": st,
            "status_override": m.status_override,
            "final_status": m.final_status,
        }));
    }

    let phase = match shift_bounds(&s_day, &s_start, &s_end) {
        Ok((st_dt, en_dt)) => {
            if now < st_dt {
                "future"
            } else if now < en_dt {
                "current"
            } else {
                "past"
            }
        }
        Err(_) => "past",
    };

    json!({
        "id": id,
        "day": s_day,
        "start": s_start,
        "end": s_end,
        "location": row.get_str("location"),
        "note": row.get_str("note"),
        "special": row.get_i64("special"),
        "weekly_slot": row.0.get("weekly_slot").cloned().unwrap_or(Value::Null),
        "members": members,
        "late": late_names,
        "absent": absent_names,
        "phase": phase,
    })
}

/// Exact `GET /api/admin/overview` payload matching `web/overview.js`.
pub async fn get_overview(
    db: &DbPool,
    month_opt: Option<&str>,
    week_opt: Option<&str>,
    rules: &DutySettings,
    clock: &SystemClockState,
) -> AppResult<Value> {
    let now = clock.now_shanghai();
    let month_str = month_opt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| now.format("%Y-%m").to_string());
    let (m_first, m_last) = month_bounds(&month_str)?;
    let m_first_s = m_first.format("%Y-%m-%d").to_string();
    let m_last_s = m_last.format("%Y-%m-%d").to_string();

    let week_anchor = match week_opt.map(str::trim).filter(|s| !s.is_empty()) {
        Some(w) => NaiveDate::parse_from_str(w, "%Y-%m-%d")
            .map_err(|_| AppError::bad_request("周日期格式应为 YYYY-MM-DD"))?,
        None => now.date_naive(),
    };
    let w_start = week_monday(week_anchor);
    let w_end = w_start + Duration::days(6);
    let w_start_s = w_start.format("%Y-%m-%d").to_string();
    let w_end_s = w_end.format("%Y-%m-%d").to_string();

    let rows = db
        .fetch_all(
            "SELECT s.id, s.day, s.start, s.end, s.location, s.note, s.special, w.slot AS weekly_slot \
             FROM shifts s LEFT JOIN weekly_instances w ON w.shift_id=s.id \
             WHERE (s.day>=? AND s.day<=?) OR (s.day>=? AND s.day<=?) \
             ORDER BY s.day, s.start, s.id",
            &[
                m_first_s.clone().into(),
                m_last_s.clone().into(),
                w_start_s.clone().into(),
                w_end_s.clone().into(),
            ],
        )
        .await?;
    let ids: Vec<i64> = rows.iter().map(|r| r.get_i64("id")).collect();
    let att_map = load_attendance_for_shifts(db, &ids).await?;

    let mut normal = 0i64;
    let mut late = 0i64;
    let mut absent = 0i64;
    let mut total = 0i64;
    let mut all_items: Vec<Value> = Vec::with_capacity(rows.len());
    let mut live_seen: HashSet<(String, String, String, String)> = HashSet::new();

    for r in &rows {
        let id = r.get_i64("id");
        let empty = Vec::new();
        let att = att_map.get(&id).unwrap_or(&empty);
        let item = build_shift_payload(r, att, rules, now);
        let s_day = r.get_str("day");
        if s_day >= m_first_s && s_day <= m_last_s {
            let started = shift_bounds(&s_day, &r.get_str("start"), &r.get_str("end"))
                .map(|(st, _)| st <= now)
                .unwrap_or(false);
            if let Some(mems) = item.get("members").and_then(Value::as_array) {
                for m in mems {
                    let m_name = m["name"].as_str().unwrap_or("").to_string();
                    let m_chk = m["checked_at"].as_str().unwrap_or("").to_string();
                    live_seen.insert((s_day.clone(), r.get_str("start"), m_name, m_chk));
                    if started {
                        let st = m["status"].as_str().unwrap_or("");
                        match st {
                            "normal" => {
                                total += 1;
                                normal += 1;
                            }
                            "late" => {
                                total += 1;
                                late += 1;
                            }
                            "absent" => {
                                total += 1;
                                absent += 1;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        all_items.push(item);
    }

    // Archived check-ins for the month
    let h_rows = db
        .fetch_all(
            "SELECT day, start, end, name, checked_at, final_status FROM attendance_history WHERE day>=? AND day<=?",
            &[m_first_s.into(), m_last_s.into()],
        )
        .await?;
    for r in h_rows {
        let day = r.get_str("day");
        let start = r.get_str("start");
        let end = r.get_str("end");
        let name = r.get_str("name");
        let checked_at = r.get_str("checked_at");
        if live_seen.contains(&(day.clone(), start.clone(), name, checked_at.clone())) {
            continue;
        }
        let started = shift_bounds(&day, &start, &end)
            .map(|(st, _)| st <= now)
            .unwrap_or(false);
        if !started {
            continue;
        }
        let st = compute_member_status(
            &day,
            &start,
            &end,
            if checked_at.is_empty() { None } else { Some(&checked_at) },
            "",
            &r.get_str("final_status"),
            rules,
            now,
        );
        match st.as_str() {
            "normal" => {
                total += 1;
                normal += 1;
            }
            "late" => {
                total += 1;
                late += 1;
            }
            "absent" => {
                total += 1;
                absent += 1;
            }
            _ => {}
        }
    }

    // Timeline for today (including overnight shifts from yesterday)
    let today_s = now.date_naive().format("%Y-%m-%d").to_string();
    let prev_s = (now.date_naive() - Duration::days(1))
        .format("%Y-%m-%d")
        .to_string();
    let tl_rows = db
        .fetch_all(
            "SELECT id, day, start, end, location, note, special FROM shifts \
             WHERE day=? OR (day=? AND end < start AND end > '00:00') ORDER BY day, start, id",
            &[today_s.clone().into(), prev_s.into()],
        )
        .await?;
    let tl_ids: Vec<i64> = tl_rows.iter().map(|r| r.get_i64("id")).collect();
    let tl_att = load_attendance_for_shifts(db, &tl_ids).await?;
    let empty_att = Vec::new();
    let timeline: Vec<Value> = tl_rows
        .iter()
        .map(|r| {
            let att = tl_att.get(&r.get_i64("id")).unwrap_or(&empty_att);
            build_shift_payload(r, att, rules, now)
        })
        .collect();

    // Build 7-day week structure
    let mut days = Vec::with_capacity(7);
    let mut total_week_shifts = 0usize;
    let mut total_week_people = 0usize;
    let mut total_week_checked = 0usize;
    for offset in 0..7 {
        let d = w_start + Duration::days(offset);
        let d_str = d.format("%Y-%m-%d").to_string();
        let day_shifts: Vec<Value> = all_items
            .iter()
            .filter(|it| it["day"].as_str() == Some(d_str.as_str()))
            .cloned()
            .collect();
        total_week_shifts += day_shifts.len();
        for s in &day_shifts {
            if let Some(mems) = s.get("members").and_then(Value::as_array) {
                total_week_people += mems.len();
                total_week_checked += mems
                    .iter()
                    .filter(|m| !m["checked_at"].is_null() && m["checked_at"].as_str() != Some(""))
                    .count();
            }
        }
        days.push(json!({
            "day": d_str,
            "weekday": d.weekday().num_days_from_monday(),
            "shifts": day_shifts,
        }));
    }

    let (first_w, last_w, current_w) = week_span(db, now).await?;
    let prev_week = if w_start > first_w {
        Some((w_start - Duration::days(7)).format("%Y-%m-%d").to_string())
    } else {
        None
    };
    let next_week = if w_start < last_w {
        Some((w_start + Duration::days(7)).format("%Y-%m-%d").to_string())
    } else {
        None
    };

    let rate = if total > 0 {
        Some(((normal as f64 / total as f64) * 1000.0).round() / 10.0)
    } else {
        None
    };

    Ok(json!({
        "month": m_first.format("%Y-%m").to_string(),
        "today": today_s,
        "rules": rules,
        "stats": {
            "normal": normal,
            "total": total,
            "late": late,
            "absent": absent,
            "rate": rate,
        },
        "timeline": timeline,
        "week": {
            "start": w_start_s,
            "end": w_end_s,
            "days": days,
            "current": current_w.format("%Y-%m-%d").to_string(),
            "first": first_w.format("%Y-%m-%d").to_string(),
            "last": last_w.format("%Y-%m-%d").to_string(),
            "previous": prev_week,
            "next": next_week,
            "shifts": total_week_shifts,
            "people": total_week_people,
            "checked": total_week_checked,
        }
    }))
}

/// Exact `GET /api/admin/anomalies?weeks=2|4` payload matching `web/overview.js`.
pub async fn get_anomalies(
    db: &DbPool,
    weeks_opt: Option<i64>,
    rules: &DutySettings,
    clock: &SystemClockState,
) -> AppResult<Value> {
    let weeks = if weeks_opt == Some(4) { 4 } else { 2 };
    let now = clock.now_shanghai();
    let start_day = (now.date_naive() - Duration::days(weeks * 7 - 1))
        .format("%Y-%m-%d")
        .to_string();
    let end_day = now.date_naive().format("%Y-%m-%d").to_string();

    let mut late_counts: HashMap<String, i64> = HashMap::new();
    let mut absent_counts: HashMap<String, i64> = HashMap::new();
    visit_anomalies(
        db,
        &start_day,
        &end_day,
        rules,
        clock,
        |name, status, _, _| {
            let counts = if status == "late" {
                &mut late_counts
            } else {
                &mut absent_counts
            };
            *counts.entry(name.to_owned()).or_default() += 1;
        },
    )
    .await?;

    Ok(json!({
        "weeks": weeks,
        "start": start_day,
        "end": end_day,
        "late": rank(late_counts),
        "absent": rank(absent_counts),
    }))
}

pub(super) async fn visit_anomalies(
    db: &DbPool,
    start_day: &str,
    end_day: &str,
    rules: &DutySettings,
    clock: &SystemClockState,
    mut record: impl FnMut(&str, &str, &str, &str),
) -> AppResult<()> {
    let now = clock.now_shanghai();
    let mut seen: HashSet<(String, String, String, String)> = HashSet::new();

    let rows = db
        .fetch_all(
            "SELECT id, day, start, end FROM shifts WHERE day>=? AND day<=?",
            &[start_day.into(), end_day.into()],
        )
        .await?;
    let ids: Vec<i64> = rows.iter().map(|r| r.get_i64("id")).collect();
    let att_map = load_attendance_for_shifts(db, &ids).await?;

    for r in rows {
        let day = r.get_str("day");
        let start = r.get_str("start");
        let end = r.get_str("end");
        let started = shift_bounds(&day, &start, &end)
            .map(|(st, _)| st <= now)
            .unwrap_or(false);
        if !started {
            continue;
        }
        if let Some(mems) = att_map.get(&r.get_i64("id")) {
            for m in mems {
                let st = compute_member_status(
                    &day,
                    &start,
                    &end,
                    m.checked_at.as_deref(),
                    &m.status_override,
                    &m.final_status,
                    rules,
                    now,
                );
                seen.insert((
                    day.clone(),
                    start.clone(),
                    m.name.clone(),
                    m.checked_at.clone().unwrap_or_default(),
                ));
                if st == "late" || st == "absent" {
                    record(&m.name, &st, &day, &start);
                }
            }
        }
    }

    let h_rows = db
        .fetch_all(
            "SELECT day, start, end, name, checked_at, final_status FROM attendance_history WHERE day>=? AND day<=?",
            &[start_day.into(), end_day.into()],
        )
        .await?;
    for r in h_rows {
        let day = r.get_str("day");
        let start = r.get_str("start");
        let end = r.get_str("end");
        let name = r.get_str("name");
        let checked_at = r.get_str("checked_at");
        if seen.contains(&(day.clone(), start.clone(), name.clone(), checked_at.clone())) {
            continue;
        }
        let started = shift_bounds(&day, &start, &end)
            .map(|(st, _)| st <= now)
            .unwrap_or(false);
        if !started {
            continue;
        }
        let st = compute_member_status(
            &day,
            &start,
            &end,
            if checked_at.is_empty() {
                None
            } else {
                Some(&checked_at)
            },
            "",
            &r.get_str("final_status"),
            rules,
            now,
        );
        if st == "late" || st == "absent" {
            record(&name, &st, &day, &start);
        }
    }
    Ok(())
}

fn rank(counts: HashMap<String, i64>) -> Vec<Value> {
    let mut items: Vec<(String, String, i64)> = counts
        .into_iter()
        .filter(|(_, c)| *c > 0)
        .map(|(n, c)| {
            let k = pinyin_sort_key(&n);
            (n, k, c)
        })
        .collect();
    items.sort_by(|a, b| {
        b.2.cmp(&a.2)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.0.cmp(&b.0))
    });
    items
        .into_iter()
        .map(|(name, _, count)| json!({ "name": name, "count": count }))
        .collect()
}

/// Exact `GET /api/member/schedule-list` payload matching `web/member-schedules.js`.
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
    let w_start = week_monday(anchor);
    let w_end = w_start + Duration::days(6);
    let w_start_s = w_start.format("%Y-%m-%d").to_string();
    let w_end_s = w_end.format("%Y-%m-%d").to_string();

    let rows = db
        .fetch_all(
            "SELECT s.id, s.day, s.start, s.end, s.location, s.note, s.special, w.slot AS weekly_slot \
             FROM shifts s LEFT JOIN weekly_instances w ON w.shift_id=s.id \
             WHERE s.day>=? AND s.day<=? ORDER BY s.day, s.start, s.id",
            &[w_start_s.clone().into(), w_end_s.clone().into()],
        )
        .await?;
    let ids: Vec<i64> = rows.iter().map(|r| r.get_i64("id")).collect();
    let att = load_attendance_for_shifts(db, &ids).await?;
    let shifts: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let id = r.get_i64("id");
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
                "weekly_slot": r.0.get("weekly_slot").cloned().unwrap_or(Value::Null),
                "members": members,
            })
        })
        .collect();

    let (first_w, last_w, current_w) = week_span(db, now).await?;
    let days: Vec<Value> = (0..7)
        .map(|i| {
            let d = (w_start + Duration::days(i)).format("%Y-%m-%d").to_string();
            let day_shifts: Vec<Value> = shifts
                .iter()
                .filter(|s| s["day"].as_str() == Some(d.as_str()))
                .cloned()
                .collect();
            json!({
                "day": d,
                "weekday": i,
                "shifts": day_shifts,
            })
        })
        .collect();

    Ok(json!({
        "start": w_start_s,
        "end": w_end_s,
        "current": current_w.format("%Y-%m-%d").to_string(),
        "previous": if w_start > first_w { Some((w_start - Duration::days(7)).format("%Y-%m-%d").to_string()) } else { None },
        "next": if w_start < last_w { Some((w_start + Duration::days(7)).format("%Y-%m-%d").to_string()) } else { None },
        "days": days,
    }))
}

pub async fn set_attendance_override(
    db: &DbPool,
    shift_id: i64,
    name: &str,
    status: &str,
) -> AppResult<Value> {
    let normalized = if status == "on_time" { "normal" } else { status };
    if !MANUAL_STATUSES.contains(&normalized) {
        return Err(AppError::bad_request("考勤状态只能设为准时、迟到或旷班"));
    }
    let (n, _) = db
        .execute(
            "UPDATE attendance SET status_override=?, final_status=? WHERE shift_id=? AND name=?",
            &[normalized.into(), normalized.into(), shift_id.into(), name.into()],
        )
        .await?;
    if n == 0 {
        return Err(AppError::not_found("未找到该班次或排班人员"));
    }
    Ok(json!({
        "shift_id": shift_id,
        "name": name,
        "status": normalized,
    }))
}
