use crate::db::DbPool;
use super::checkin_location::LocationSettings;
use crate::error::{AppError, AppResult};
use arc_swap::ArcSwap;
use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike, Utc};
use chrono_tz::Asia::Shanghai;
use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::env;
use std::net::IpAddr;
use std::sync::Arc;

// ======================== Duty Settings ========================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DutySettings {
    #[serde(default = "default_early")]
    pub early_minutes: i64,
    #[serde(default = "default_late")]
    pub late_minutes: i64,
    #[serde(default = "default_absent")]
    pub absent_minutes: i64,
}

fn default_early() -> i64 {
    10
}
fn default_late() -> i64 {
    15
}
fn default_absent() -> i64 {
    30
}

impl Default for DutySettings {
    fn default() -> Self {
        Self {
            early_minutes: 10,
            late_minutes: 15,
            absent_minutes: 30,
        }
    }
}

fn parse_json_i64(v: Option<&Value>) -> Option<i64> {
    let val = v?;
    if let Some(i) = val.as_i64() {
        return Some(i);
    }
    if let Some(s) = val.as_str() {
        return s.trim().parse::<i64>().ok();
    }
    None
}

pub async fn load_duty_settings(db: &DbPool) -> DutySettings {
    if let Ok(Some(raw)) = db.get_setting("duty_rules").await {
        if let Ok(s) = serde_json::from_str::<DutySettings>(&raw) {
            return s;
        }
    }
    DutySettings::default()
}

pub async fn save_duty_settings(
    db: &DbPool,
    cache: &ArcSwap<DutySettings>,
    body: &Value,
) -> AppResult<DutySettings> {
    let early = parse_json_i64(body.get("early_minutes"))
        .ok_or_else(|| AppError::bad_request("请填写提前签到分钟数"))?;
    let late = parse_json_i64(body.get("late_minutes"))
        .ok_or_else(|| AppError::bad_request("请填写迟到分钟数"))?;
    let absent = parse_json_i64(body.get("absent_minutes"))
        .ok_or_else(|| AppError::bad_request("请填写旷班分钟数"))?;
    if !(0..=120).contains(&early) || !(0..=240).contains(&late) || !(1..=480).contains(&absent) {
        return Err(AppError::bad_request("分钟数超出合理范围"));
    }
    if absent <= late {
        return Err(AppError::bad_request("旷班分钟数必须大于迟到分钟数"));
    }
    let val = DutySettings {
        early_minutes: early,
        late_minutes: late,
        absent_minutes: absent,
    };
    let raw = serde_json::to_string(&val).map_err(|e| AppError::internal(e.to_string()))?;
    db.upsert_setting("duty_rules", &raw).await?;
    cache.store(Arc::new(val.clone()));
    Ok(val)
}

// ======================== System Clock ========================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemClockState {
    #[serde(default = "default_clock_mode")]
    pub mode: String, // "auto" | "manual"
    #[serde(default)]
    pub offset_seconds: f64,
    #[serde(default)]
    pub manual_set_at: String,
    #[serde(default)]
    pub manual_target: String,
}

fn default_clock_mode() -> String {
    "auto".to_string()
}

impl Default for SystemClockState {
    fn default() -> Self {
        Self {
            mode: "auto".to_string(),
            offset_seconds: 0.0,
            manual_set_at: String::new(),
            manual_target: String::new(),
        }
    }
}

impl SystemClockState {
    pub fn now_shanghai(&self) -> DateTime<chrono_tz::Tz> {
        let real = Utc::now().with_timezone(&Shanghai);
        if self.mode == "manual" {
            let secs = self.offset_seconds.round() as i64;
            real + Duration::seconds(secs)
        } else {
            real
        }
    }

    pub fn today_str(&self) -> String {
        self.now_shanghai().format("%Y-%m-%d").to_string()
    }

    /// ISO-8601 timestamp with explicit `+08:00` offset matching Python `now.isoformat(timespec='seconds')`.
    pub fn now_iso(&self) -> String {
        self.now_shanghai().format("%Y-%m-%dT%H:%M:%S+08:00").to_string()
    }

    /// Exact `system_clock.public()` JSON shape expected by `web/schedule.js` and `web/settings.js`.
    pub fn public_json(&self) -> Value {
        let now = self.now_shanghai();
        json!({
            "automatic": self.mode != "manual",
            "current": now.format("%Y-%m-%dT%H:%M:%S+08:00").to_string(),
            "date": now.format("%Y-%m-%d").to_string(),
            "hour": now.hour(),
            "minute": now.minute(),
        })
    }
}

pub async fn load_system_clock(db: &DbPool) -> SystemClockState {
    if let Ok(Some(raw)) = db.get_setting("system_clock").await {
        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
            // Support both Rust format (`mode`) and Python format (`automatic`, `offset`)
            if let Some(auto) = val.get("automatic").and_then(Value::as_bool) {
                if !auto {
                    let offset = val
                        .get("offset")
                        .or_else(|| val.get("offset_seconds"))
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    return SystemClockState {
                        mode: "manual".to_string(),
                        offset_seconds: offset,
                        ..Default::default()
                    };
                }
                return SystemClockState::default();
            }
            if let Ok(st) = serde_json::from_value::<SystemClockState>(val) {
                return st;
            }
        }
    }
    SystemClockState::default()
}

pub async fn save_system_clock(
    db: &DbPool,
    cache: &ArcSwap<SystemClockState>,
    body: &Value,
) -> AppResult<SystemClockState> {
    let automatic = if let Some(a) = body.get("automatic").and_then(Value::as_bool) {
        a
    } else if let Some(m) = body.get("mode").and_then(Value::as_str) {
        m.trim().eq_ignore_ascii_case("auto")
    } else {
        true
    };

    let state = if !automatic {
        let real = Utc::now().with_timezone(&Shanghai);
        let parsed = if let Some(date_s) = body.get("date").and_then(Value::as_str) {
            let d = NaiveDate::parse_from_str(date_s.trim(), "%Y-%m-%d")
                .map_err(|_| AppError::bad_request("日期格式应为 YYYY-MM-DD"))?;
            let h = parse_json_i64(body.get("hour")).unwrap_or(real.hour() as i64);
            let m = parse_json_i64(body.get("minute")).unwrap_or(real.minute() as i64);
            if !(0..=23).contains(&h) || !(0..=59).contains(&m) {
                return Err(AppError::bad_request("时分超出范围"));
            }
            let t = NaiveTime::from_hms_opt(h as u32, m as u32, 0)
                .ok_or_else(|| AppError::bad_request("无效时间"))?;
            Shanghai
                .from_local_datetime(&NaiveDateTime::new(d, t))
                .earliest()
                .ok_or_else(|| AppError::bad_request("无效时间"))?
        } else {
            let raw_time = body
                .get("time")
                .or_else(|| body.get("now"))
                .or_else(|| body.get("manual_time"))
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::bad_request("请填写手动时间"))?
                .trim();
            parse_shanghai_datetime(raw_time)?
        };
        let offset = (parsed.timestamp() - real.timestamp()) as f64;
        SystemClockState {
            mode: "manual".to_string(),
            offset_seconds: offset,
            manual_set_at: real.format("%Y-%m-%dT%H:%M:%S+08:00").to_string(),
            manual_target: parsed.format("%Y-%m-%dT%H:%M:%S+08:00").to_string(),
        }
    } else {
        SystemClockState::default()
    };
    let raw = serde_json::to_string(&state).map_err(|e| AppError::internal(e.to_string()))?;
    db.upsert_setting("system_clock", &raw).await?;
    cache.store(Arc::new(state.clone()));
    Ok(state)
}

fn parse_shanghai_datetime(raw: &str) -> AppResult<DateTime<chrono_tz::Tz>> {
    let cleaned = raw.replace('T', " ");
    let fmts = ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"];
    for fmt in fmts {
        if let Ok(naive) = NaiveDateTime::parse_from_str(&cleaned, fmt) {
            if let Some(dt) = Shanghai.from_local_datetime(&naive).earliest() {
                return Ok(dt);
            }
        }
    }
    Err(AppError::bad_request("时间格式应为 YYYY-MM-DD HH:MM(:SS)"))
}

// ======================== Checkin Access (Pre-Parsed CIDR Snapshot) ========================

#[derive(Debug, Clone)]
pub enum AccessEntry {
    Localhost,
    Net(IpNet),
}

#[derive(Debug, Clone)]
pub struct ParsedAccessRule {
    pub mode: String,
    pub entries_text: String,
    pub parsed: Vec<AccessEntry>,
}

impl Default for ParsedAccessRule {
    fn default() -> Self {
        Self {
            mode: "exclude".to_string(),
            entries_text: String::new(),
            parsed: Vec::new(),
        }
    }
}

impl ParsedAccessRule {
    pub fn is_allowed(&self, host: &str) -> bool {
        if self.parsed.is_empty() {
            return self.mode == "exclude";
        }
        let Ok(mut ip) = host.trim().parse::<IpAddr>() else {
            return false;
        };
        if let IpAddr::V6(v6) = ip {
            if let Some(v4) = v6.to_ipv4_mapped() {
                ip = IpAddr::V4(v4);
            }
        }
        let matched = self.parsed.iter().any(|entry| match entry {
            AccessEntry::Localhost => ip.is_loopback(),
            AccessEntry::Net(net) => match (ip, net) {
                (IpAddr::V4(a), IpNet::V4(n)) => n.contains(&a),
                (IpAddr::V6(a), IpNet::V6(n)) => n.contains(&a),
                _ => false,
            },
        });
        if self.mode == "allow" {
            matched
        } else {
            !matched
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "mode": self.mode,
            "entries": self.entries_text,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct CheckinAccessConfig {
    pub checkin: ParsedAccessRule,
    pub field: ParsedAccessRule,
    pub location: LocationSettings,
}

impl CheckinAccessConfig {
    pub fn to_json(&self) -> Value {
        json!({
            "checkin": self.checkin.to_json(),
            "field": self.field.to_json(),
            "location": self.location,
        })
    }

    pub fn status_json(&self, host: &str) -> Value {
        json!({
            "ip": host,
            "checkin": self.checkin.is_allowed(host),
            "location": self.location.enabled,
            "field": self.field.is_allowed(host),
        })
    }
}

fn parse_access_rule(label: &str, rule: &Value) -> AppResult<ParsedAccessRule> {
    let mode = rule
        .get("mode")
        .and_then(Value::as_str)
        .filter(|m| *m == "allow" || *m == "exclude")
        .ok_or_else(|| AppError::bad_request(format!("{label}请选择允许或排除")))?
        .to_string();
    let entries = rule.get("entries").and_then(Value::as_str).unwrap_or("");
    if entries.len() > 20000 {
        return Err(AppError::bad_request(format!("{label}地址列表格式错误或过长")));
    }
    let mut lines = Vec::new();
    let mut parsed = Vec::new();
    for (idx, raw_line) in entries.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let (canonical, entry) = if line.eq_ignore_ascii_case("localhost") {
            ("localhost".to_string(), AccessEntry::Localhost)
        } else if let Ok(net) = line.parse::<IpNet>() {
            let trunc = net.trunc();
            (trunc.to_string(), AccessEntry::Net(trunc))
        } else if let Ok(ip) = line.parse::<IpAddr>() {
            let net = IpNet::from(ip);
            (net.to_string(), AccessEntry::Net(net))
        } else {
            return Err(AppError::bad_request(format!(
                "{label}第 {} 行不是有效的 IP 或网段：{line}",
                idx + 1
            )));
        };
        if !lines.contains(&canonical) {
            lines.push(canonical);
            parsed.push(entry);
        }
    }
    Ok(ParsedAccessRule {
        mode,
        entries_text: lines.join("\n"),
        parsed,
    })
}

pub fn normalize_checkin_access(body: &Value) -> AppResult<CheckinAccessConfig> {
    let checkin = parse_access_rule(
        "打卡",
        body.get("checkin")
            .ok_or_else(|| AppError::bad_request("请填写打卡管理设置"))?,
    )?;
    let field = parse_access_rule(
        "外勤",
        body.get("field")
            .ok_or_else(|| AppError::bad_request("请填写打卡管理设置"))?,
    )?;
    let location: LocationSettings = match body.get("location") {
        Some(v) => serde_json::from_value(v.clone()).map_err(|_| AppError::bad_request("定位设置格式无效"))?,
        None => LocationSettings::default(), // Existing IP-only installations.
    };
    location.validate()?;
    if location.enabled && (checkin.mode != "allow" || checkin.parsed.is_empty()) {
        return Err(AppError::bad_request("启用双方式签到需要非空的值班室 IP 允许名单"));
    }
    Ok(CheckinAccessConfig { checkin, field, location })
}

pub async fn load_checkin_access(db: &DbPool) -> AppResult<CheckinAccessConfig> {
    if let Some(raw) = db.get_setting("checkin_access").await? {
        let val = serde_json::from_str(&raw).map_err(|_| AppError::internal("打卡设置读取失败"))?;
        return normalize_checkin_access(&val);
    }
    Ok(CheckinAccessConfig::default())
}

pub async fn save_checkin_access(
    db: &DbPool,
    body: &Value,
) -> AppResult<CheckinAccessConfig> {
    let mut body = body.clone();
    if body.is_object() && body.get("location").is_none() {
        body["location"] = json!(load_checkin_access(db).await?.location);
    }
    let cfg = normalize_checkin_access(&body)?;
    let raw = serde_json::to_string(&cfg.to_json()).map_err(|e| AppError::internal(e.to_string()))?;
    db.upsert_setting("checkin_access", &raw).await?;
    Ok(cfg)
}

// ======================== SSO Settings ========================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SsoSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub issuer: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default = "default_client_type")]
    pub client_type: String, // "public" | "confidential"
    #[serde(default, alias = "secret")]
    pub client_secret: String,
    #[serde(default)]
    pub redirect_uri: String,
    #[serde(default = "default_username_claim", alias = "claim")]
    pub username_claim: String,
}

fn default_client_type() -> String {
    "public".to_string()
}
fn default_username_claim() -> String {
    "preferred_username".to_string()
}

impl Default for SsoSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            issuer: String::new(),
            client_id: String::new(),
            client_type: "public".to_string(),
            client_secret: String::new(),
            redirect_uri: String::new(),
            username_claim: "preferred_username".to_string(),
        }
    }
}

impl SsoSettings {
    pub fn from_env() -> Self {
        let secret = env::var("KEYCLOAK_CLIENT_SECRET")
            .unwrap_or_default()
            .trim()
            .to_string();
        let client_type = if secret.is_empty() {
            "public"
        } else {
            "confidential"
        }
        .to_string();
        Self {
            enabled: matches!(
                env::var("KEYCLOAK_ENABLED")
                    .unwrap_or_default()
                    .trim()
                    .to_lowercase()
                    .as_str(),
                "1" | "true" | "yes" | "on"
            ),
            issuer: env::var("KEYCLOAK_ISSUER")
                .unwrap_or_default()
                .trim()
                .trim_end_matches('/')
                .to_string(),
            client_id: env::var("KEYCLOAK_CLIENT_ID")
                .unwrap_or_default()
                .trim()
                .to_string(),
            client_type,
            client_secret: secret,
            redirect_uri: env::var("KEYCLOAK_REDIRECT_URI")
                .unwrap_or_default()
                .trim()
                .to_string(),
            username_claim: env::var("KEYCLOAK_USERNAME_CLAIM")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(default_username_claim),
        }
    }

    pub fn is_ready(&self) -> bool {
        self.enabled
            && !self.issuer.is_empty()
            && !self.client_id.is_empty()
            && !self.redirect_uri.is_empty()
    }

    /// Exact shape expected by `web/sso-settings.js` (`claim`, `client_type`, `has_secret`).
    pub fn masked_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "issuer": self.issuer,
            "client_id": self.client_id,
            "client_type": self.client_type,
            "redirect_uri": self.redirect_uri,
            "claim": self.username_claim,
            "has_secret": !self.client_secret.is_empty(),
        })
    }
}

pub async fn load_sso_settings(db: &DbPool) -> SsoSettings {
    let env_fb = SsoSettings::from_env();
    if let Ok(Some(raw)) = db.get_setting("sso").await {
        if let Ok(mut saved) = serde_json::from_str::<SsoSettings>(&raw) {
            if saved.issuer.is_empty() {
                saved.issuer = env_fb.issuer;
            }
            if saved.client_id.is_empty() {
                saved.client_id = env_fb.client_id;
            }
            if saved.client_secret.is_empty() {
                saved.client_secret = env_fb.client_secret;
            }
            if saved.redirect_uri.is_empty() {
                saved.redirect_uri = env_fb.redirect_uri;
            }
            if saved.username_claim.is_empty() {
                saved.username_claim = env_fb.username_claim;
            }
            if saved.client_type.is_empty() {
                saved.client_type = if saved.client_secret.is_empty() {
                    "public".to_string()
                } else {
                    "confidential".to_string()
                };
            }
            return saved;
        }
    }
    env_fb
}

pub async fn save_sso_settings(
    db: &DbPool,
    cache: &ArcSwap<SsoSettings>,
    body: &Value,
) -> AppResult<SsoSettings> {
    let current = cache.load();
    let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    let issuer = body
        .get("issuer")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .trim_end_matches('/')
        .to_string();
    let client_id = body
        .get("client_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let client_type = body
        .get("client_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| *s == "public" || *s == "confidential")
        .unwrap_or(current.client_type.as_str())
        .to_string();
    let clear_secret = body
        .get("clear_secret")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let raw_secret = body
        .get("secret")
        .or_else(|| body.get("client_secret"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let client_secret = if clear_secret || client_type == "public" {
        String::new()
    } else if raw_secret.is_empty()
        || raw_secret == "••••••"
        || raw_secret == "••••••••"
        || raw_secret == "********"
    {
        current.client_secret.clone()
    } else {
        raw_secret.to_string()
    };
    let redirect_uri = body
        .get("redirect_uri")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let username_claim = body
        .get("claim")
        .or_else(|| body.get("username_claim"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("preferred_username")
        .to_string();

    if enabled {
        if issuer.is_empty() || client_id.is_empty() || redirect_uri.is_empty() {
            return Err(AppError::bad_request("启用 SSO 需要填写 Issuer、Client ID 和回调地址"));
        }
        if client_type == "confidential" && client_secret.is_empty() {
            return Err(AppError::bad_request("机密客户端必须填写 Client Secret"));
        }
    }

    let val = SsoSettings {
        enabled,
        issuer,
        client_id,
        client_type,
        client_secret,
        redirect_uri,
        username_claim,
    };
    let raw = serde_json::to_string(&val).map_err(|e| AppError::internal(e.to_string()))?;
    db.upsert_setting("sso", &raw).await?;
    let _ = db.execute("DELETE FROM keycloak_flows", &[]).await;
    cache.store(Arc::new(val.clone()));
    Ok(val)
}
