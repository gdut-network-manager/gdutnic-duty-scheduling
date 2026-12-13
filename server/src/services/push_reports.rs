use crate::db::DbPool;
use crate::error::{AppError, AppResult};
use crate::services::admin_store::{load_smtp_config, SmtpConfig};
use crate::services::overview::{pinyin_sort_key, visit_anomalies};
use crate::services::settings::{DutySettings, SystemClockState};
use chrono::{Datelike, Duration};
use lettre::message::{MultiPart, SinglePart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use serde_json::{json, Value};
use std::collections::HashMap;

mod email;

fn default_section() -> Value {
    json!({
        "enabled": true,
        "columns": [
            {"key": "name", "enabled": true},
            {"key": "count", "enabled": true},
            {"key": "dates", "enabled": true},
            {"key": "month_late", "enabled": true},
            {"key": "group", "enabled": true}
        ],
        "sort": {"key": "count", "direction": "desc"}
    })
}

pub fn default_push_config() -> Value {
    json!({
        "enabled": false,
        "recipients": [],
        "weeks": 1,
        "send_time": "09:00",
        "next_run": null,
        "title": "考勤情况 · {开始日期} 至 {结束日期}",
        "opening": "以下是本期值班考勤汇总，请查收。",
        "closing": "如有异议请联系管理员复核。",
        "sections": {
            "late": default_section(),
            "absent": default_section()
        }
    })
}

pub async fn load_push_config(db: &DbPool) -> Value {
    let mut cfg = default_push_config();
    if let Ok(Some(raw)) = db.get_setting("attendance_push").await {
        if let Ok(saved) = serde_json::from_str::<Value>(&raw) {
            if let (Some(dst), Some(src)) = (cfg.as_object_mut(), saved.as_object()) {
                for (k, v) in src {
                    dst.insert(k.clone(), v.clone());
                }
            }
        }
    }
    if !cfg.get("sections").map(|s| s.is_object()).unwrap_or(false) {
        cfg["sections"] = json!({
            "late": default_section(),
            "absent": default_section(),
        });
    }
    cfg
}

pub async fn save_push_config(db: &DbPool, body: &Value) -> AppResult<Value> {
    let mut cfg = load_push_config(db).await;
    if let (Some(dst), Some(src)) = (cfg.as_object_mut(), body.as_object()) {
        for (k, v) in src {
            if k == "recipients" {
                let list: Vec<String> = if let Some(arr) = v.as_array() {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| s.contains('@') && s.len() <= 254)
                        .map(String::from)
                        .collect()
                } else if let Some(s) = v.as_str() {
                    s.split([',', '\n', ';'])
                        .map(str::trim)
                        .filter(|x| x.contains('@') && x.len() <= 254)
                        .map(String::from)
                        .collect()
                } else {
                    Vec::new()
                };
                dst.insert(k.clone(), json!(list));
            } else {
                dst.insert(k.clone(), v.clone());
            }
        }
    }
    let raw = serde_json::to_string(&cfg).map_err(|e| AppError::internal(e.to_string()))?;
    db.upsert_setting("attendance_push", &raw).await?;
    Ok(cfg)
}

pub async fn get_push_status(db: &DbPool, clock: &SystemClockState) -> AppResult<Value> {
    let cfg = load_push_config(db).await;
    let smtp = load_smtp_config(db).await?;
    let rows = db
        .fetch_all(
            "SELECT id, period_end, recipient, state, updated_at, error FROM push_deliveries ORDER BY updated_at DESC LIMIT 20",
            &[],
        )
        .await?;
    let deliveries: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get_str("id"),
                "period_end": r.get_str("period_end"),
                "recipient": r.get_str("recipient"),
                "state": r.get_str("state"),
                "updated_at": r.get_str("updated_at"),
                "error": r.get_str("error"),
            })
        })
        .collect();
    let smtp_ready = smtp.enabled && !smtp.host.is_empty() && !smtp.from_address.is_empty();
    Ok(json!({
        "config": cfg,
        "deliveries": deliveries,
        "preview_now": clock.now_iso(),
        "smtp_ready": smtp_ready,
    }))
}

/// Exact `GET /api/admin/push/preview?weeks=...` payload expected by `web/push.js` & `web/push-layout.js`.
pub async fn build_report_preview(
    db: &DbPool,
    weeks_opt: Option<i64>,
    rules: &DutySettings,
    clock: &SystemClockState,
) -> AppResult<Value> {
    let mut report = report_data(db, weeks_opt, rules, clock).await?;
    let email = email::render(&load_push_config(db).await, &report)?;
    report["subject"] = json!(email.subject);
    report["text"] = json!(email.text);
    Ok(report)
}

async fn report_data(
    db: &DbPool,
    weeks_opt: Option<i64>,
    rules: &DutySettings,
    clock: &SystemClockState,
) -> AppResult<Value> {
    let weeks = match weeks_opt {
        Some(w) if w == 1 || w == 2 || w == 4 => w,
        _ => 1,
    };
    let today = clock.now_shanghai().date_naive();
    let saturday = today - Duration::days(i64::from(today.weekday().num_days_from_sunday()) + 1);
    let start = (saturday - Duration::days(weeks * 7 - 1)).to_string();
    let end = saturday.to_string();
    let month = saturday.format("%Y-%m-01").to_string();
    let mut late = HashMap::<String, Vec<String>>::new();
    let mut absent = HashMap::<String, Vec<String>>::new();
    let mut monthly = HashMap::<String, usize>::new();
    visit_anomalies(
        db,
        start.as_str().min(&month),
        &end,
        rules,
        clock,
        |name, status, day, time| {
            if status == "late" && day >= month.as_str() {
                *monthly.entry(name.to_owned()).or_default() += 1;
            }
            if day >= start.as_str() {
                let rows = if status == "late" {
                    &mut late
                } else {
                    &mut absent
                };
                rows.entry(name.to_owned())
                    .or_default()
                    .push(format!("{day} {time}"));
            }
        },
    )
    .await?;

    // Map member -> group_name
    let grp_rows = db
        .fetch_all(
            "SELECT m.username, COALESCE(g.name, '会员') AS gname \
             FROM member_accounts m LEFT JOIN permission_groups g ON g.id = CASE WHEN m.group_id='' THEN 'member' ELSE m.group_id END",
            &[],
        )
        .await
        .unwrap_or_default();
    let mut group_map: HashMap<String, String> = HashMap::new();
    for r in grp_rows {
        group_map.insert(r.get_str("username"), r.get_str("gname"));
    }

    let mut sort_keys: HashMap<String, String> = HashMap::new();
    let build_section =
        |arr: HashMap<String, Vec<String>>, sk: &mut HashMap<String, String>| -> Vec<Value> {
            arr.into_iter()
                .map(|(name, mut dates)| {
                    dates.sort();
                    let grp = group_map
                        .get(&name)
                        .cloned()
                        .unwrap_or_else(|| "会员".to_string());
                    sk.entry(name.clone())
                        .or_insert_with(|| pinyin_sort_key(&name));
                    sk.entry(grp.clone())
                        .or_insert_with(|| pinyin_sort_key(&grp));
                    json!({
                        "name": name,
                        "count": dates.len(),
                        "dates": dates,
                        "month_late": monthly.get(&name).copied().unwrap_or_default(),
                        "group": grp,
                    })
                })
                .collect()
        };

    let late_rows = build_section(late, &mut sort_keys);
    let absent_rows = build_section(absent, &mut sort_keys);

    Ok(json!({
        "start": start,
        "end": end,
        "weeks": weeks,
        "sort_keys": sort_keys,
        "sections": {
            "late": late_rows,
            "absent": absent_rows,
        },
    }))
}

/// Async non-blocking SMTP email sender using Lettre + Rustls.
pub async fn send_email(
    smtp: &SmtpConfig,
    to: &str,
    subject: &str,
    body: &str,
    html: Option<&str>,
) -> AppResult<()> {
    if !smtp.enabled {
        return Err(AppError::bad_request("SMTP 发信未启用"));
    }
    if smtp.host.is_empty() || smtp.from_address.is_empty() {
        return Err(AppError::bad_request("请先配置 SMTP 服务器和发件人地址"));
    }
    let from_hdr = if smtp.from_name.is_empty() {
        smtp.from_address.clone()
    } else {
        format!("{} <{}>", smtp.from_name, smtp.from_address)
    };
    let email = Message::builder()
        .from(
            from_hdr
                .parse()
                .map_err(|_| AppError::bad_request("发件人邮箱格式无效"))?,
        )
        .to(to
            .trim()
            .parse()
            .map_err(|_| AppError::bad_request("收件人邮箱格式无效"))?)
        .subject(subject);
    let email = match html {
        Some(html) => email.multipart(MultiPart::alternative_plain_html(
            body.to_owned(),
            html.to_owned(),
        )),
        None => email.singlepart(SinglePart::plain(body.to_owned())),
    }
    .map_err(|e| AppError::internal(format!("构造邮件失败: {e}")))?;

    let mut builder = if smtp.security == "ssl" || smtp.port == 465 {
        AsyncSmtpTransport::<Tokio1Executor>::relay(&smtp.host)
            .map_err(|e| AppError::bad_request(format!("SMTP 连接配置错误: {e}")))?
            .port(smtp.port)
    } else if smtp.security == "starttls" {
        AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&smtp.host)
            .map_err(|e| AppError::bad_request(format!("SMTP STARTTLS 配置错误: {e}")))?
            .port(smtp.port)
    } else {
        AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&smtp.host).port(smtp.port)
    };
    if !smtp.username.is_empty() {
        builder = builder.credentials(Credentials::new(
            smtp.username.clone(),
            smtp.password.clone(),
        ));
    }
    let mailer = builder
        .timeout(Some(std::time::Duration::from_secs(20)))
        .build();
    mailer
        .send(email)
        .await
        .map_err(|e| AppError::bad_request(format!("发送邮件失败: {e}")))?;
    Ok(())
}

pub async fn run_due_deliveries(
    db: &DbPool,
    rules: &DutySettings,
    clock: &SystemClockState,
) -> AppResult<usize> {
    let cfg = load_push_config(db).await;
    if !cfg.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
        return Ok(0);
    }
    let recipients: Vec<String> = cfg
        .get("recipients")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    if recipients.is_empty() {
        return Ok(0);
    }
    let smtp = load_smtp_config(db).await?;
    if !smtp.enabled || smtp.host.is_empty() || smtp.from_address.is_empty() {
        return Ok(0);
    }
    let now = clock.now_shanghai();
    let send_hour: u32 = cfg
        .get("send_time")
        .and_then(Value::as_str)
        .and_then(|s| s.split(':').next())
        .and_then(|h| h.parse().ok())
        .unwrap_or(9);
    if chrono::Timelike::hour(&now) < send_hour {
        return Ok(0);
    }
    let period_end = now.format("%Y-%m-%d").to_string();
    let existing = db
        .fetch_optional(
            "SELECT id FROM push_deliveries WHERE period_end=? AND state='sent' LIMIT 1",
            &[period_end.clone().into()],
        )
        .await?;
    if existing.is_some() {
        return Ok(0);
    }

    let weeks = cfg.get("weeks").and_then(Value::as_i64);
    let report = report_data(db, weeks, rules, clock).await?;
    let email = email::render(&cfg, &report)?;
    let updated_at = clock.now_iso();
    let mut sent = 0usize;

    for recipient in &recipients {
        let id = crate::auth::random_hex(16);
        let (state, err_msg) = match send_email(
            &smtp,
            recipient,
            &email.subject,
            &email.text,
            Some(&email.html),
        )
        .await
        {
            Ok(()) => {
                sent += 1;
                ("sent", String::new())
            }
            Err(e) => ("failed", e.to_string()),
        };
        let _ = db
            .execute(
                "INSERT INTO push_deliveries(id, period_end, recipient, state, updated_at, error) VALUES(?,?,?,?,?,?)",
                &[
                    id.into(),
                    period_end.clone().into(),
                    recipient.clone().into(),
                    state.into(),
                    updated_at.clone().into(),
                    err_msg.into(),
                ],
            )
            .await;
    }
    Ok(sent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn report_distinguishes_complete_week_from_month_to_date() {
        let db = DbPool::Sqlite(sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap());
        db.init_schema(std::path::Path::new(".")).await.unwrap();
        let sunday = chrono::DateTime::parse_from_rfc3339("2026-12-13T12:00:00+08:00").unwrap();
        let clock = SystemClockState {
            mode: "manual".into(),
            offset_seconds: (sunday.timestamp() - chrono::Utc::now().timestamp()) as f64,
            ..Default::default()
        };
        for day in ["2026-12-01", "2026-12-06", "2026-12-12", "2026-12-13"] {
            db.execute(
                "INSERT INTO attendance_history(day,start,end,name,checked_at,archived_at,final_status) VALUES(?,'09:00','10:00','甲','','','late')",
                &[day.into()],
            ).await.unwrap();
        }
        let report = build_report_preview(&db, Some(1), &DutySettings::default(), &clock)
            .await
            .unwrap();
        let row = &report["sections"]["late"][0];
        assert_eq!(row["dates"], json!(["2026-12-06 09:00", "2026-12-12 09:00"]));
        assert_eq!(row["count"], 2);
        assert_eq!(row["month_late"], 3);
    }
}
