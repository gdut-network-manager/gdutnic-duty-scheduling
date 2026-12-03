use crate::db::DbPool;
use crate::error::{AppError, AppResult};
use crate::services::admin_store::{load_smtp_config, SmtpConfig};
use crate::services::overview::{get_anomalies, pinyin_sort_key};
use crate::services::settings::{DutySettings, SystemClockState};
use lettre::message::header::ContentType;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use serde_json::{json, Value};
use std::collections::HashMap;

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
    let weeks = match weeks_opt {
        Some(w) if w == 1 || w == 2 || w == 4 => w,
        _ => 1,
    };
    let anomalies = get_anomalies(db, Some(if weeks == 4 { 4 } else { 2 }), rules, clock).await?;
    let start = anomalies["start"].as_str().unwrap_or("");
    let end = anomalies["end"].as_str().unwrap_or("");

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
    let build_section = |arr: &[Value], sk: &mut HashMap<String, String>| -> Vec<Value> {
        arr.iter()
            .map(|item| {
                let name = item["name"].as_str().unwrap_or("").to_string();
                let count = item["count"].as_i64().unwrap_or(0);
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
                    "count": count,
                    "dates": [],
                    "month_late": count,
                    "group": grp,
                })
            })
            .collect()
    };

    let late_raw = anomalies["late"].as_array().cloned().unwrap_or_default();
    let absent_raw = anomalies["absent"].as_array().cloned().unwrap_or_default();
    let late_rows = build_section(&late_raw, &mut sort_keys);
    let absent_rows = build_section(&absent_raw, &mut sort_keys);

    let mut lines = vec![format!("GDUTNIC 考勤情况 · {start} 至 {end}"), String::new()];
    if late_rows.is_empty() && absent_rows.is_empty() {
        lines.push("本期暂无迟到或旷班记录。".to_string());
    } else {
        for item in &late_rows {
            lines.push(format!(
                "- {}：迟到 {} 次",
                item["name"].as_str().unwrap_or(""),
                item["count"].as_i64().unwrap_or(0),
            ));
        }
        for item in &absent_rows {
            lines.push(format!(
                "- {}：旷班 {} 次",
                item["name"].as_str().unwrap_or(""),
                item["count"].as_i64().unwrap_or(0),
            ));
        }
    }

    Ok(json!({
        "start": start,
        "end": end,
        "weeks": weeks,
        "sort_keys": sort_keys,
        "sections": {
            "late": late_rows,
            "absent": absent_rows,
        },
        "subject": format!("考勤情况 · {start} 至 {end}"),
        "text": lines.join("\n"),
    }))
}

/// Async non-blocking SMTP email sender using Lettre + Rustls.
pub async fn send_email(smtp: &SmtpConfig, to: &str, subject: &str, body: &str) -> AppResult<()> {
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
        .subject(subject)
        .header(ContentType::TEXT_PLAIN)
        .body(body.to_string())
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
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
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
    let report = build_report_preview(db, weeks, rules, clock).await?;
    let subject = report["subject"].as_str().unwrap_or("GDUTNIC 考勤汇总");
    let text = report["text"].as_str().unwrap_or("");
    let updated_at = clock.now_iso();
    let mut sent = 0usize;

    for recipient in &recipients {
        let id = crate::auth::random_hex(16);
        let (state, err_msg) = match send_email(&smtp, recipient, subject, text).await {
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
