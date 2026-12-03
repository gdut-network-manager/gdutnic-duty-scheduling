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
    db.upsert_setting("path", &serde_json::to_string(&slug).unwrap_or_else(|_| format!("\"{slug}\""))).await?;
    Ok(slug)
}

pub async fn has_any_admin(db: &DbPool, root_admin: &RootAdminStore) -> AppResult<bool> {
    if root_admin.exists() {
        return Ok(true);
    }
    let row = db.fetch_optional("SELECT username FROM users LIMIT 1", &[]).await?;
    Ok(row.is_some())
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SmtpConfig {
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_smtp_port")]
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub from_addr: String,
    #[serde(default = "default_true")]
    pub use_tls: bool,
    #[serde(default)]
    pub use_ssl: bool,
}

fn default_smtp_port() -> u16 {
    465
}
fn default_true() -> bool {
    true
}

pub async fn load_smtp_config(db: &DbPool) -> AppResult<SmtpConfig> {
    let mut cfg = SmtpConfig {
        port: 465,
        use_tls: true,
        ..Default::default()
    };
    if let Some(raw) = db.get_setting("smtp").await? {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            cfg.host = v.get("host").and_then(Value::as_str).unwrap_or("").trim().to_string();
            cfg.port = v.get("port").and_then(Value::as_u64).unwrap_or(465) as u16;
            cfg.username = v.get("username").and_then(Value::as_str).unwrap_or("").trim().to_string();
            cfg.password = v.get("password").and_then(Value::as_str).unwrap_or("").to_string();
            cfg.from_addr = v
                .get("from_addr")
                .or_else(|| v.get("from"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            cfg.use_tls = v.get("use_tls").and_then(Value::as_bool).unwrap_or(true);
            cfg.use_ssl = v.get("use_ssl").and_then(Value::as_bool).unwrap_or(false);
        }
    } else {
        // Check legacy individual settings keys (`smtp_host`, `smtp_port`, `smtp_user`, `smtp_password`, `smtp_from`)
        if let Some(h) = db.get_setting("smtp_host").await? {
            cfg.host = h.trim_matches('"').trim().to_string();
        }
        if let Some(p) = db.get_setting("smtp_port").await? {
            cfg.port = p.trim_matches('"').parse().unwrap_or(465);
        }
        if let Some(u) = db.get_setting("smtp_user").await? {
            cfg.username = u.trim_matches('"').trim().to_string();
        }
        if let Some(pw) = db.get_setting("smtp_password").await? {
            cfg.password = pw.trim_matches('"').to_string();
        }
        if let Some(f) = db.get_setting("smtp_from").await? {
            cfg.from_addr = f.trim_matches('"').trim().to_string();
        }
    }
    Ok(cfg)
}

pub fn smtp_masked_json(cfg: &SmtpConfig) -> Value {
    let has_pw = !cfg.password.is_empty();
    json!({
        "host": cfg.host,
        "port": cfg.port,
        "username": cfg.username,
        "password": if has_pw { MASKED_PASSWORD } else { "" },
        "has_password": has_pw,
        "from_addr": cfg.from_addr,
        "from": cfg.from_addr,
        "use_tls": cfg.use_tls,
        "use_ssl": cfg.use_ssl,
    })
}

pub async fn save_smtp_config(db: &DbPool, body: &Value) -> AppResult<SmtpConfig> {
    let current = load_smtp_config(db).await?;
    let host = body.get("host").and_then(Value::as_str).unwrap_or(&current.host).trim().to_string();
    let port = body
        .get("port")
        .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
        .unwrap_or(current.port as u64);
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
        Some(p) if p == MASKED_PASSWORD || p == "••••••••" => current.password.clone(),
        Some(p) => p.to_string(),
    };
    let from_addr = body
        .get("from_addr")
        .or_else(|| body.get("from"))
        .and_then(Value::as_str)
        .unwrap_or(&current.from_addr)
        .trim()
        .to_string();
    let use_tls = body.get("use_tls").and_then(Value::as_bool).unwrap_or(current.use_tls);
    let use_ssl = body.get("use_ssl").and_then(Value::as_bool).unwrap_or(current.use_ssl);

    let cfg = SmtpConfig {
        host,
        port: port as u16,
        username,
        password,
        from_addr,
        use_tls,
        use_ssl,
    };
    let raw = serde_json::to_string(&cfg).map_err(|e| AppError::internal(e.to_string()))?;
    db.upsert_setting("smtp", &raw).await?;
    Ok(cfg)
}

// Legacy `users` table CRUD
pub async fn list_legacy_users(db: &DbPool) -> AppResult<Vec<String>> {
    let rows = db.fetch_all("SELECT username FROM users ORDER BY username", &[]).await?;
    Ok(rows.into_iter().map(|r| r.get_str("username")).collect())
}

pub async fn add_legacy_user(db: &DbPool, username: &str, password: &str) -> AppResult<()> {
    let u = username.trim();
    if u.is_empty() || u.chars().count() > 64 {
        return Err(AppError::bad_request("用户名无效"));
    }
    if password.len() < 8 || password.len() > 128 {
        return Err(AppError::bad_request("密码长度需为 8–128 位"));
    }
    let exists = db.fetch_optional("SELECT username FROM users WHERE username=?", &[u.into()]).await?;
    if exists.is_some() {
        return Err(AppError::bad_request("账号已存在"));
    }
    let hashed = hash_password(password, None);
    db.execute("INSERT INTO users(username, password) VALUES(?, ?)", &[u.into(), hashed.into()])
        .await?;
    Ok(())
}

pub async fn update_legacy_user(db: &DbPool, username: &str, password: &str) -> AppResult<()> {
    let u = username.trim();
    if password.len() < 8 || password.len() > 128 {
        return Err(AppError::bad_request("密码长度需为 8–128 位"));
    }
    let hashed = hash_password(password, None);
    let (n, _) = db
        .execute("UPDATE users SET password=? WHERE username=?", &[hashed.into(), u.into()])
        .await?;
    if n == 0 {
        return Err(AppError::not_found("账号不存在"));
    }
    Ok(())
}

pub async fn delete_legacy_user(db: &DbPool, username: &str) -> AppResult<()> {
    let (n, _) = db.execute("DELETE FROM users WHERE username=?", &[username.trim().into()]).await?;
    if n == 0 {
        return Err(AppError::not_found("账号不存在"));
    }
    Ok(())
}
