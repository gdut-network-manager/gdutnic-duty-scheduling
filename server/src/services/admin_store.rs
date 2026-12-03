use crate::auth::{hash_password, root_admin::RootAdminStore};
use crate::db::DbPool;
use crate::error::{AppError, AppResult};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const MASKED_PASSWORD: &str = "••••••";

pub async fn ensure_admin_path(db: &DbPool) -> AppResult<String> {
    if let Some(raw) = db.get_setting("path").await? {
        let slug = raw.trim().trim_matches('"').to_string();
        if slug.len() == 8 && slug.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()) {
            return Ok(slug);
        }
    }
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::thread_rng();
    let slug: String = (0..8)
        .map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char)
        .collect();
    db.upsert_setting(
        "path",
        &serde_json::to_string(&slug).unwrap_or_else(|_| format!("\"{slug}\"")),
    )
    .await?;
    Ok(slug)
}

pub async fn has_any_admin(db: &DbPool, root_admin: &RootAdminStore) -> AppResult<bool> {
    if root_admin.exists() {
        return Ok(true);
    }
    let row = db.fetch_optional("SELECT username FROM users LIMIT 1", &[]).await?;
    Ok(row.is_some())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmtpConfig {
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_smtp_port")]
    pub port: u16,
    #[serde(default = "default_security")]
    pub security: String, // "ssl" | "starttls" | "none"
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default, alias = "from_addr", alias = "from")]
    pub from_address: String,
    #[serde(default)]
    pub from_name: String,
    #[serde(default)]
    pub enabled: bool,
}

fn default_smtp_port() -> u16 {
    465
}
fn default_security() -> String {
    "ssl".to_string()
}

impl Default for SmtpConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 465,
            security: "ssl".to_string(),
            username: String::new(),
            password: String::new(),
            from_address: String::new(),
            from_name: String::new(),
            enabled: false,
        }
    }
}

pub async fn load_smtp_config(db: &DbPool) -> AppResult<SmtpConfig> {
    if let Some(raw) = db.get_setting("smtp").await? {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            let security = v
                .get("security")
                .and_then(Value::as_str)
                .filter(|s| matches!(*s, "ssl" | "starttls" | "none"))
                .map(String::from)
                .unwrap_or_else(|| {
                    if v.get("use_ssl").and_then(Value::as_bool).unwrap_or(false) {
                        "ssl".to_string()
                    } else if v.get("use_tls").and_then(Value::as_bool).unwrap_or(true) {
                        "starttls".to_string()
                    } else {
                        "none".to_string()
                    }
                });
            let default_port = match security.as_str() {
                "starttls" => 587,
                "none" => 25,
                _ => 465,
            };
            return Ok(SmtpConfig {
                host: v.get("host").and_then(Value::as_str).unwrap_or("").trim().to_string(),
                port: v
                    .get("port")
                    .and_then(|p| p.as_u64().or_else(|| p.as_str().and_then(|s| s.parse().ok())))
                    .unwrap_or(default_port) as u16,
                security,
                username: v
                    .get("username")
                    .or_else(|| v.get("user"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                password: v.get("password").and_then(Value::as_str).unwrap_or("").to_string(),
                from_address: v
                    .get("from_address")
                    .or_else(|| v.get("from_addr"))
                    .or_else(|| v.get("from"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                from_name: v.get("from_name").and_then(Value::as_str).unwrap_or("").trim().to_string(),
                enabled: v.get("enabled").and_then(Value::as_bool).unwrap_or(false),
            });
        }
    }
    Ok(SmtpConfig::default())
}

pub fn smtp_masked_json(cfg: &SmtpConfig) -> Value {
    let has_pw = !cfg.password.is_empty();
    json!({
        "host": cfg.host,
        "port": cfg.port,
        "security": cfg.security,
        "username": cfg.username,
        "password": if has_pw { MASKED_PASSWORD } else { "" },
        "has_password": has_pw,
        "from_address": cfg.from_address,
        "from_name": cfg.from_name,
        "enabled": cfg.enabled,
    })
}

pub async fn save_smtp_config(db: &DbPool, body: &Value) -> AppResult<SmtpConfig> {
    let current = load_smtp_config(db).await?;
    let host = body
        .get("host")
        .and_then(Value::as_str)
        .unwrap_or(&current.host)
        .trim()
        .to_string();
    let security = body
        .get("security")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "ssl" | "starttls" | "none"))
        .unwrap_or(&current.security)
        .to_string();
    let default_port: u64 = match security.as_str() {
        "starttls" => 587,
        "none" => 25,
        _ => 465,
    };
    let port = match body.get("port") {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(default_port),
        Some(Value::String(s)) if !s.trim().is_empty() => s
            .trim()
            .parse::<u64>()
            .map_err(|_| AppError::bad_request("SMTP 端口无效"))?,
        Some(Value::String(_)) => default_port,
        _ => current.port as u64,
    };
    if !(1..=65535).contains(&port) {
        return Err(AppError::bad_request("SMTP 端口无效"));
    }
    let username = body
        .get("username")
        .or_else(|| body.get("user"))
        .and_then(Value::as_str)
        .unwrap_or(&current.username)
        .trim()
        .to_string();
    let raw_pw = body.get("password").and_then(Value::as_str);
    let password = match raw_pw {
        None => current.password.clone(),
        Some(p) if p == MASKED_PASSWORD || p == "••••••••" || p == "********" => {
            current.password.clone()
        }
        Some(p) => p.to_string(),
    };
    let from_address = body
        .get("from_address")
        .or_else(|| body.get("from_addr"))
        .or_else(|| body.get("from"))
        .and_then(Value::as_str)
        .unwrap_or(&current.from_address)
        .trim()
        .to_string();
    let from_name = body
        .get("from_name")
        .and_then(Value::as_str)
        .unwrap_or(&current.from_name)
        .trim()
        .to_string();
    let enabled = body
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(current.enabled);

    if enabled && (host.is_empty() || !from_address.contains('@')) {
        return Err(AppError::bad_request("启用 SMTP 需要填写服务器地址与有效发件邮箱"));
    }

    let cfg = SmtpConfig {
        host,
        port: port as u16,
        security,
        username,
        password,
        from_address,
        from_name,
        enabled,
    };
    let raw = serde_json::to_string(&cfg).map_err(|e| AppError::internal(e.to_string()))?;
    db.upsert_setting("smtp", &raw).await?;
    Ok(cfg)
}

// Legacy `users` table CRUD
pub async fn list_legacy_users(db: &DbPool) -> AppResult<Vec<String>> {
    let rows = db
        .fetch_all("SELECT username FROM users ORDER BY username", &[])
        .await?;
    Ok(rows.into_iter().map(|r| r.get_str("username")).collect())
}

pub async fn add_legacy_user(db: &DbPool, username: &str, password: &str) -> AppResult<()> {
    let u = username.trim();
    if u.is_empty() || u.chars().count() > 64 {
        return Err(AppError::bad_request("用户名无效"));
    }
    if password.len() < 6 || password.len() > 128 {
        return Err(AppError::bad_request("密码长度需为 6–128 位"));
    }
    let exists = db
        .fetch_optional("SELECT username FROM users WHERE username=?", &[u.into()])
        .await?;
    if exists.is_some() {
        return Err(AppError::bad_request("账号已存在"));
    }
    let hashed = hash_password(password, None);
    db.execute(
        "INSERT INTO users(username, password) VALUES(?, ?)",
        &[u.into(), hashed.into()],
    )
    .await?;
    Ok(())
}

pub async fn update_legacy_user(db: &DbPool, username: &str, password: &str) -> AppResult<()> {
    let u = username.trim();
    if password.len() < 6 || password.len() > 128 {
        return Err(AppError::bad_request("密码长度需为 6–128 位"));
    }
    let hashed = hash_password(password, None);
    let (n, _) = db
        .execute(
            "UPDATE users SET password=? WHERE username=?",
            &[hashed.into(), u.into()],
        )
        .await?;
    if n == 0 {
        return Err(AppError::not_found("账号不存在"));
    }
    Ok(())
}

pub async fn delete_legacy_user(db: &DbPool, username: &str) -> AppResult<()> {
    let (n, _) = db
        .execute("DELETE FROM users WHERE username=?", &[username.trim().into()])
        .await?;
    if n == 0 {
        return Err(AppError::not_found("账号不存在"));
    }
    Ok(())
}
