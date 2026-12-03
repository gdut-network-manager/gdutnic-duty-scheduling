use crate::db::DbPool;
use crate::error::{AppError, AppResult};
use crate::services::admin_store::{load_smtp_config, smtp_masked_json, SmtpConfig};
use crate::services::overview::get_anomalies;
use crate::services::settings::{DutySettings, SystemClockState};
use lettre::message::header::ContentType;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PushConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub recipients: Vec<String>,
    #[serde(default = "default_period")]
    pub period: String, // "weekly" | "monthly"
    #[serde(default = "default_hour")]
    pub send_hour: u8,
    #[serde(default = "default_weekday")]
    pub weekday: u8,
    #[serde(default = "default_monthday")]
    pub monthday: u8,
    #[serde(default)]
    pub subject_prefix: String,
}

fn default_period() -> String {
    "weekly".to_string()
}
fn default_hour() -> u8 {
    9
}
fn default_weekday() -> u8 {
    1
}
fn default_monthday() -> u8 {
    1
}

impl Default for PushConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            recipients: Vec::new(),
            period: "weekly".to_string(),
            send_hour: 9,
            weekday: 1,
            monthday: 1,
            subject_prefix: "GDUTNIC 考勤汇总".to_string(),
        }
    }
}

pub async fn load_push_config(db: &DbPool) -> PushConfig {
    if let Ok(Some(raw)) = db.get_setting("attendance_push").await {
        if let Ok(c) = serde_json::from_str::<PushConfig>(&raw) {
            return c;
        }
    }
    PushConfig::default()
}

pub async fn save_push_config(db: &DbPool, body: &Value) -> AppResult<PushConfig> {
    let mut cfg = load_push_config(db).await;
    if let Some(e) = body.get("enabled").and_then(Value::as_bool) {
        cfg.enabled = e;
    }
    if let Some(arr) = body.get("recipients").and_then(Value::as_array) {
        cfg.recipients = arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| s.contains('@') && s.len() <= 254)
            .map(String::from)
            .collect();
    } else if let Some(s) = body.get("recipients").and_then(Value::as_str) {
        cfg.recipients = s
            .split([',', '\n', ';'])
            .map(str::trim)
            .filter(|x| x.contains('@') && x.len() <= 254)
            .map(String::from)
            .collect();
    }
    if let Some(p) = body.get("period").and_then(Value::as_str) {
        if matches!(p, "weekly" | "monthly" | "daily") {
            cfg.period = p.to_string();
        }
    }
    if let Some(h) = body.get("send_hour").and_then(Value::as_u64) {
        cfg.send_hour = (h as u8).min(23);
    }
    if let Some(w) = body.get("weekday").and_then(Value::as_u64) {
        cfg.weekday = (w as u8).clamp(1, 7);
    }
    if let Some(m) = body.get("monthday").and_then(Value::as_u64) {
        cfg.monthday = (m as u8).clamp(1, 28);
    }
    if let Some(sp) = body.get("subject_prefix").and_then(Value::as_str) {
        cfg.subject_prefix = sp.trim().chars().take(80).collect();
    }

    let raw = serde_json::to_string(&cfg).map_err(|e| AppError::internal(e.to_string()))?;
    db.upsert_setting("attendance_push", &raw).await?;
    Ok(cfg)
}

pub async fn get_push_status(db: &DbPool) -> AppResult<Value> {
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
    Ok(json!({
        "config": cfg,
        "smtp_configured": !smtp.host.is_empty() && !smtp.from_addr.is_empty(),
        "smtp": smtp_masked_json(&smtp),
        "deliveries": deliveries,
    }))
}

pub async fn build_report_preview(
    db: &DbPool,
    rules: &DutySettings,
    clock: &SystemClockState,
) -> AppResult<Value> {
    let anomalies = get_anomalies(db, Some(2), rules, clock).await?;
    let start = anomalies["start"].as_str().unwrap_or("");
    let end = anomalies["end"].as_str().unwrap_or("");
    let late = anomalies["late"].as_array().cloned().unwrap_or_default();
    let absent = anomalies["absent"].as_array().cloned().unwrap_or_default();
    let mut lines = vec![format!("GDUTNIC 考勤异常汇总 ({start} 至 {end})"), String::new()];
    if late.is_empty() && absent.is_empty() {
        lines.push("本期暂无迟到或旷班记录。".to_string());
    } else {
        for item in &late {
            lines.push(format!(
                "- {}：迟到 {} 次",
                item["name"].as_str().unwrap_or(""),
                item["count"].as_i64().unwrap_or(0),
            ));
        }
        for item in &absent {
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
        "weeks": anomalies["weeks"],
        "subject": format!("GDUTNIC 考勤汇总 ({start} 至 {end})"),
        "text": lines.join("\n"),
        "late": late,
        "absent": absent,
    }))
}

/// Async non-blocking SMTP email sender using Lettre + Rustls (replaces blocking Python `smtplib`!).
pub async fn send_email(smtp: &SmtpConfig, to: &str, subject: &str, body: &str) -> AppResult<()> {
    if smtp.host.is_empty() || smtp.from_addr.is_empty() {
        return Err(AppError::bad_request("请先配置 SMTP 服务器和发件人地址"));
    }
    let email = Message::builder()
        .from(
            smtp.from_addr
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

    let mut builder = if smtp.use_ssl || smtp.port == 465 {
        AsyncSmtpTransport::<Tokio1Executor>::relay(&smtp.host)
            .map_err(|e| AppError::bad_request(format!("SMTP 连接配置错误: {e}")))?
            .port(smtp.port)
    } else {
        AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&smtp.host)
            .map_err(|e| AppError::bad_request(format!("SMTP STARTTLS 配置错误: {e}")))?
            .port(smtp.port)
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
    if !cfg.enabled || cfg.recipients.is_empty() {
        return Ok(0);
    }
    let smtp = load_smtp_config(db).await?;
    if smtp.host.is_empty() || smtp.from_addr.is_empty() {
        return Ok(0);
    }
    let now = clock.now_shanghai();
    if chrono::Timelike::hour(&now) < cfg.send_hour as u32 {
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

    let report = build_report_preview(db, rules, clock).await?;
    let subject = report["subject"].as_str().unwrap_or("GDUTNIC 考勤汇总");
    let text = report["text"].as_str().unwrap_or("");
    let updated_at = clock.now_iso();
    let mut sent = 0usize;

    for recipient in &cfg.recipients {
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
