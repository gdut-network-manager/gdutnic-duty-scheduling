use crate::db::DbPool;
use crate::error::{AppError, AppResult};
use chrono::{Datelike, Duration, NaiveDate};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;

pub const DEFAULT_SLOTS: [(&str, &str); 4] = [
    ("08:30", "10:15"),
    ("10:25", "12:00"),
    ("14:30", "16:15"),
    ("16:25", "18:00"),
];

pub async fn load_roster(db: &DbPool, data_dir: &Path) -> AppResult<Value> {
    if let Some(raw) = db.get_setting("weekly_roster").await? {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            return Ok(v);
        }
    }
    let fallback = data_dir.join("weekly_roster.json");
    if fallback.exists() {
        if let Ok(raw) = std::fs::read_to_string(&fallback) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                return Ok(v);
            }
        }
    }
    Ok(json!({
        "slots": DEFAULT_SLOTS.iter().map(|(s, e)| json!({"start": s, "end": e})).collect::<Vec<_>>(),
        "days": {},
    }))
}

pub async fn save_roster(db: &DbPool, body: &Value) -> AppResult<Value> {
    if !body.is_object() {
        return Err(AppError::bad_request("每周排班数据格式错误"));
    }
    let raw = serde_json::to_string(body).map_err(|e| AppError::internal(e.to_string()))?;
    db.upsert_setting("weekly_roster", &raw).await?;
    Ok(body.clone())
}

pub fn extract_roster_names(roster: &Value) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    if let Some(days) = roster.get("days").and_then(Value::as_object) {
        for (_day_k, slots_val) in days {
            if let Some(arr) = slots_val.as_array() {
                for slot in arr {
                    if let Some(members) = slot.as_array() {
                        for m in members {
                            if let Some(name) = m.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                                if seen.insert(name.to_string()) {
                                    out.push(name.to_string());
                                }
                            }
                        }
                    }
                }
            } else if let Some(obj) = slots_val.as_object() {
                for (_sk, members) in obj {
                    if let Some(arr) = members.as_array() {
                        for m in arr {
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

pub async fn publish_range(
    db: &DbPool,
    data_dir: &Path,
    start_str: &str,
    end_str: &str,
) -> AppResult<Value> {
    let start_date = NaiveDate::parse_from_str(start_str, "%Y-%m-%d")
        .map_err(|_| AppError::bad_request("开始日期格式应为 YYYY-MM-DD"))?;
    let end_date = NaiveDate::parse_from_str(end_str, "%Y-%m-%d")
        .map_err(|_| AppError::bad_request("结束日期格式应为 YYYY-MM-DD"))?;
    if end_date < start_date || (end_date - start_date).num_days() > 62 {
        return Err(AppError::bad_request("生成范围需在 1–62 天内"));
    }

    let roster = load_roster(db, data_dir).await?;
    let slots: Vec<(String, String)> = roster
        .get("slots")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|s| {
                    let st = s.get("start").and_then(Value::as_str)?;
                    let et = s.get("end").and_then(Value::as_str)?;
                    Some((st.to_string(), et.to_string()))
                })
                .collect()
        })
        .filter(|v: &Vec<_>| !v.is_empty())
        .unwrap_or_else(|| {
            DEFAULT_SLOTS
                .iter()
                .map(|(s, e)| (s.to_string(), e.to_string()))
                .collect()
        });

    let days_obj = roster.get("days").and_then(Value::as_object);
    let mut created = 0usize;
    let mut updated = 0usize;
    let mut cur = start_date;

    while cur <= end_date {
        let wd = cur.weekday().num_days_from_monday(); // 0=Mon..6=Sun
        let day_str = cur.format("%Y-%m-%d").to_string();
        let wd_keys = [
            wd.to_string(),
            (wd + 1).to_string(),
            ["mon", "tue", "wed", "thu", "fri", "sat", "sun"][wd as usize].to_string(),
        ];
        let day_slots = days_obj.and_then(|d| {
            wd_keys.iter().find_map(|k| d.get(k))
        });

        if let Some(ds) = day_slots {
            for (slot_idx, (st, et)) in slots.iter().enumerate() {
                let members_val = if let Some(arr) = ds.as_array() {
                    arr.get(slot_idx)
                } else if let Some(obj) = ds.as_object() {
                    obj.get(&slot_idx.to_string())
                } else {
                    None
                };
                let members: Vec<String> = members_val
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

                let existing = db
                    .fetch_optional(
                        "SELECT shift_id FROM weekly_instances WHERE day=? AND slot=?",
                        &[day_str.clone().into(), (slot_idx as i64).into()],
                    )
                    .await?;
                if let Some(row) = existing {
                    let sid = row.get_i64("shift_id");
                    let checked = db
                        .fetch_all(
                            "SELECT name FROM attendance WHERE shift_id=? AND checked_at IS NOT NULL",
                            &[sid.into()],
                        )
                        .await?;
                    if checked.is_empty() {
                        db.execute(
                            "UPDATE shifts SET start=?, end=? WHERE id=?",
                            &[st.clone().into(), et.clone().into(), sid.into()],
                        )
                        .await?;
                        db.execute("DELETE FROM attendance WHERE shift_id=?", &[sid.into()])
                            .await?;
                        for m in &members {
                            db.execute(
                                "INSERT INTO attendance(shift_id, name, checked_at, status_override, final_status) VALUES(?, ?, NULL, '', '')",
                                &[sid.into(), m.clone().into()],
                            )
                            .await?;
                        }
                        updated += 1;
                    }
                } else {
                    let (_, sid) = db
                        .execute(
                            "INSERT INTO shifts(day, start, end, location, note, special) VALUES(?, ?, ?, '', '', 0)",
                            &[day_str.clone().into(), st.clone().into(), et.clone().into()],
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
            }
        }
        cur += Duration::days(1);
    }

    Ok(json!({
        "ok": true,
        "created": created,
        "updated": updated,
        "start": start_str,
        "end": end_str,
    }))
}
