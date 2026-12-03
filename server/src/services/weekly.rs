use crate::db::DbPool;
use crate::error::{AppError, AppResult};
use crate::services::schedule::shift_bounds;
use crate::services::settings::SystemClockState;
use chrono::{Datelike, Duration, NaiveDate, NaiveTime};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;

pub const SLOT_COUNT: usize = 4;

fn empty_roster() -> Value {
    let slots: Vec<Value> = (0..SLOT_COUNT)
        .map(|i| {
            json!({
                "label": format!("第{}班", i + 1),
                "start": "",
                "end": "",
                "days": [[], [], [], [], [], [], []],
            })
        })
        .collect();
    json!({
        "location": "",
        "needs_review": true,
        "slots": slots,
    })
}

pub fn normalize_roster(body: &Value) -> AppResult<Value> {
    let obj = body
        .as_object()
        .ok_or_else(|| AppError::bad_request("每周排班数据格式错误"))?;
    let location = obj
        .get("location")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if location.chars().count() > 120 {
        return Err(AppError::bad_request("值班地点最多 120 字"));
    }
    let needs_review = obj
        .get("needs_review")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let raw_slots = obj
        .get("slots")
        .and_then(Value::as_array)
        .ok_or_else(|| AppError::bad_request("排班表缺少班次信息"))?;
    if raw_slots.len() != SLOT_COUNT {
        return Err(AppError::bad_request("每周排班表必须包含 4 个班次"));
    }

    let mut slots = Vec::with_capacity(SLOT_COUNT);
    for (idx, s) in raw_slots.iter().enumerate() {
        let start = s
            .get("start")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let end = s
            .get("end")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        for val in [&start, &end] {
            if !val.is_empty() {
                if val.len() != 5 || NaiveTime::parse_from_str(val, "%H:%M").is_err() {
                    return Err(AppError::bad_request(format!(
                        "第{}班时间格式应为 HH:MM",
                        idx + 1
                    )));
                }
            }
        }
        let raw_days = s
            .get("days")
            .and_then(Value::as_array)
            .ok_or_else(|| AppError::bad_request(format!("第{}班缺少星期人员列表", idx + 1)))?;
        if raw_days.len() != 7 {
            return Err(AppError::bad_request(format!("第{}班必须包含 7 天", idx + 1)));
        }
        let mut days = Vec::with_capacity(7);
        for d in raw_days {
            let arr = d
                .as_array()
                .ok_or_else(|| AppError::bad_request("每日人员必须为数组"))?;
            let mut seen = HashSet::new();
            let mut names = Vec::new();
            for item in arr {
                if let Some(n) = item.as_str().map(str::trim).filter(|x| !x.is_empty()) {
                    if n.chars().count() > 40 {
                        return Err(AppError::bad_request("人员姓名不能超过 40 字"));
                    }
                    if seen.insert(n.to_string()) {
                        names.push(n.to_string());
                    }
                }
            }
            days.push(names);
        }
        slots.push(json!({
            "label": format!("第{}班", idx + 1),
            "start": start,
            "end": end,
            "days": days,
        }));
    }

    Ok(json!({
        "location": location,
        "needs_review": needs_review,
        "slots": slots,
    }))
}

pub async fn load_roster(db: &DbPool, data_dir: &Path) -> AppResult<Value> {
    if let Some(raw) = db.get_setting("weekly_roster").await? {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Ok(norm) = normalize_roster(&v) {
                return Ok(norm);
            }
        }
    }
    let fallback = data_dir.join("weekly_roster.json");
    if fallback.exists() {
        if let Ok(raw) = std::fs::read_to_string(&fallback) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Ok(norm) = normalize_roster(&v) {
                    return Ok(norm);
                }
            }
        }
    }
    Ok(empty_roster())
}

pub async fn save_roster(db: &DbPool, body: &Value) -> AppResult<Value> {
    let norm = normalize_roster(body)?;
    let raw = serde_json::to_string(&norm).map_err(|e| AppError::internal(e.to_string()))?;
    db.upsert_setting("weekly_roster", &raw).await?;
    Ok(norm)
}

/// Extract unique member names from `roster["slots"][i]["days"][d]`.
pub fn extract_roster_names(roster: &Value) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    if let Some(slots) = roster.get("slots").and_then(Value::as_array) {
        for slot in slots {
            if let Some(days) = slot.get("days").and_then(Value::as_array) {
                for day_list in days {
                    if let Some(members) = day_list.as_array() {
                        for m in members {
                            if let Some(name) = m.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                                if seen.insert(name.to_string()) {
                                    out.push(name.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

/// Publish weekly roster across `[start_date, end_date]` matching `server/weekly_store.py`.
pub async fn publish_range(
    db: &DbPool,
    data_dir: &Path,
    start_opt: Option<&str>,
    end_str: &str,
    clock: &SystemClockState,
) -> AppResult<Value> {
    let today = clock.now_shanghai().date_naive();
    let start_date = match start_opt.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => NaiveDate::parse_from_str(s, "%Y-%m-%d")
            .map_err(|_| AppError::bad_request("开始日期格式应为 YYYY-MM-DD"))?,
        None => today,
    };
    let end_date = NaiveDate::parse_from_str(end_str.trim(), "%Y-%m-%d")
        .map_err(|_| AppError::bad_request("结束日期格式应为 YYYY-MM-DD"))?;

    if start_date < today {
        return Err(AppError::bad_request("开始日期不能早于今天"));
    }
    if end_date < start_date {
        return Err(AppError::bad_request("结束日期不能早于开始日期"));
    }

    let roster = load_roster(db, data_dir).await?;
    if roster
        .get("needs_review")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err(AppError::bad_request("请先核对并保存每周排班表后再生成排班"));
    }

    let location = roster
        .get("location")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let slots = roster
        .get("slots")
        .and_then(Value::as_array)
        .ok_or_else(|| AppError::bad_request("排班模板无效"))?;

    // Validate all 4 slots have valid non-equal times
    for (idx, s) in slots.iter().enumerate() {
        let st = s.get("start").and_then(Value::as_str).unwrap_or("");
        let et = s.get("end").and_then(Value::as_str).unwrap_or("");
        if st.is_empty() || et.is_empty() || st == et {
            return Err(AppError::bad_request(format!(
                "请先完整填写第{}班的开始和结束时间",
                idx + 1
            )));
        }
    }

    let mut created = 0usize;
    let mut skipped = 0usize;
    let mut cur = start_date;

    while cur <= end_date {
        let wd = cur.weekday().num_days_from_monday() as usize; // 0=Mon..6=Sun
        let day_str = cur.format("%Y-%m-%d").to_string();
        let prev_str = (cur - Duration::days(1)).format("%Y-%m-%d").to_string();
        let next_str = (cur + Duration::days(1)).format("%Y-%m-%d").to_string();

        for (slot_idx, slot) in slots.iter().enumerate() {
            let st = slot.get("start").and_then(Value::as_str).unwrap_or("");
            let et = slot.get("end").and_then(Value::as_str).unwrap_or("");
            let label = slot
                .get("label")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| format!("第{}班", slot_idx + 1));
            let members: Vec<String> = slot
                .get("days")
                .and_then(Value::as_array)
                .and_then(|d| d.get(wd))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::trim))
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();

            if members.is_empty() {
                continue;
            }

            let (new_start, new_end) = shift_bounds(&day_str, st, et)?;

            // Collect conflicting shifts: existing weekly_instance for (day, slot) OR any overlapping shift in [day-1, day+1]
            let mut conflict_ids: HashSet<i64> = HashSet::new();
            if let Some(wi) = db
                .fetch_optional(
                    "SELECT shift_id FROM weekly_instances WHERE day=? AND slot=?",
                    &[day_str.clone().into(), (slot_idx as i64).into()],
                )
                .await?
            {
                conflict_ids.insert(wi.get_i64("shift_id"));
            }

            let neighbors = db
                .fetch_all(
                    "SELECT id, day, start, end FROM shifts WHERE day>=? AND day<=?",
                    &[prev_str.clone().into(), next_str.clone().into()],
                )
                .await?;
            for nb in neighbors {
                let nb_id = nb.get_i64("id");
                if let Ok((nb_s, nb_e)) =
                    shift_bounds(&nb.get_str("day"), &nb.get_str("start"), &nb.get_str("end"))
                {
                    if nb_s < new_end && new_start < nb_e {
                        conflict_ids.insert(nb_id);
                    }
                }
            }

            // If any conflicting shift already has check-ins, skip this slot without modifying anything
            let mut has_checkin = false;
            for &cid in &conflict_ids {
                let chk = db
                    .fetch_optional(
                        "SELECT 1 FROM attendance WHERE shift_id=? AND checked_at IS NOT NULL LIMIT 1",
                        &[cid.into()],
                    )
                    .await?;
                if chk.is_some() {
                    has_checkin = true;
                    break;
                }
            }
            if has_checkin {
                skipped += 1;
                continue;
            }

            // Delete conflicting unchecked shifts and insert the new shift
            for &cid in &conflict_ids {
                db.execute("DELETE FROM shifts WHERE id=?", &[cid.into()])
                    .await?;
            }
            let (_, sid) = db
                .execute(
                    "INSERT INTO shifts(day, start, end, location, note, special) VALUES(?, ?, ?, ?, ?, 0)",
                    &[
                        day_str.clone().into(),
                        st.into(),
                        et.into(),
                        location.clone().into(),
                        label.into(),
                    ],
                )
                .await?;
            db.execute(
                "INSERT INTO weekly_instances(day, slot, shift_id) VALUES(?, ?, ?)",
                &[day_str.clone().into(), (slot_idx as i64).into(), sid.into()],
            )
            .await?;
            for m in &members {
                db.execute(
                    "INSERT INTO attendance(shift_id, name, checked_at, status_override, final_status) VALUES(?, ?, NULL, '', '')",
                    &[sid.into(), m.clone().into()],
                )
                .await?;
            }
            created += 1;
        }
        cur += Duration::days(1);
    }

    Ok(json!({
        "created": created,
        "skipped": skipped,
    }))
}
