use crate::auth::random_hex;
use crate::db::DbPool;
use crate::error::{AppError, AppResult};
use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionIdleConfig {
    #[serde(default = "default_member_minutes")]
    pub member_minutes: i64,
    #[serde(default = "default_admin_minutes")]
    pub admin_minutes: i64,
    #[serde(default = "default_response_seconds")]
    pub member_response_seconds: i64,
    #[serde(default = "default_response_seconds")]
    pub admin_response_seconds: i64,
}

fn default_member_minutes() -> i64 {
    120
}
fn default_admin_minutes() -> i64 {
    30
}
fn default_response_seconds() -> i64 {
    90
}

impl Default for SessionIdleConfig {
    fn default() -> Self {
        Self {
            member_minutes: 120,
            admin_minutes: 30,
            member_response_seconds: 90,
            admin_response_seconds: 90,
        }
    }
}

impl SessionIdleConfig {
    pub fn idle_seconds(&self, kind: &str) -> f64 {
        let mins = if kind == "admin" {
            self.admin_minutes
        } else {
            self.member_minutes
        };
        (mins.clamp(1, 1440) * 60) as f64
    }

    pub fn response_timeout(&self, kind: &str) -> i64 {
        let secs = if kind == "admin" {
            self.admin_response_seconds
        } else {
            self.member_response_seconds
        };
        secs.clamp(30, 3600)
    }
}

#[derive(Debug, Clone)]
pub struct SessionState {
    pub id: String,
    pub kind: String,
    pub username: String,
    pub last_activity: f64,
    pub expires_at: f64,
    pub sso_identity: String,
    pub last_response: f64,
}

pub fn now_unix_f64() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub async fn load_idle_config(db: &DbPool) -> SessionIdleConfig {
    if let Ok(Some(raw)) = db.get_setting("session_idle").await {
        if let Ok(cfg) = serde_json::from_str::<SessionIdleConfig>(&raw) {
            return cfg;
        }
    }
    SessionIdleConfig::default()
}

pub async fn save_idle_config(
    db: &DbPool,
    cache: &ArcSwap<SessionIdleConfig>,
    mut cfg: SessionIdleConfig,
) -> AppResult<SessionIdleConfig> {
    cfg.member_minutes = cfg.member_minutes.clamp(1, 1440);
    cfg.admin_minutes = cfg.admin_minutes.clamp(1, 1440);
    cfg.member_response_seconds = cfg.member_response_seconds.clamp(30, 3600);
    cfg.admin_response_seconds = cfg.admin_response_seconds.clamp(30, 3600);
    let raw = serde_json::to_string(&cfg).map_err(|e| AppError::internal(e.to_string()))?;
    db.upsert_setting("session_idle", &raw).await?;
    cache.store(Arc::new(cfg.clone()));

    let now = now_unix_f64();
    let _ = db
        .execute("DELETE FROM login_sessions WHERE expires_at <= ?", &[now.into()])
        .await;
    let _ = db
        .execute(
            "UPDATE login_sessions SET expires_at = last_activity + ? WHERE kind='member'",
            &[cfg.idle_seconds("member").into()],
        )
        .await;
    let _ = db
        .execute(
            "UPDATE login_sessions SET expires_at = last_activity + ? WHERE kind='admin'",
            &[cfg.idle_seconds("admin").into()],
        )
        .await;
    Ok(cfg)
}

pub async fn create_session(
    db: &DbPool,
    idle_cfg: &SessionIdleConfig,
    kind: &str,
    username: &str,
    sso_identity: &str,
) -> AppResult<String> {
    let sid = random_hex(32);
    let now = now_unix_f64();
    let expires_at = now + idle_cfg.idle_seconds(kind);
    db.execute(
        "INSERT INTO login_sessions(id, kind, username, last_activity, expires_at, sso_identity, last_response) VALUES(?,?,?,?,?,?,?)",
        &[
            sid.clone().into(),
            kind.into(),
            username.into(),
            now.into(),
            expires_at.into(),
            sso_identity.into(),
            now.into(),
        ],
    )
    .await?;
    Ok(sid)
}

pub async fn get_valid_session(
    db: &DbPool,
    idle_cfg: &SessionIdleConfig,
    sid: &str,
    kind: &str,
    username: &str,
) -> AppResult<Option<SessionState>> {
    if sid.is_empty() {
        return Ok(None);
    }
    let row = db
        .fetch_optional(
            "SELECT id, kind, username, last_activity, expires_at, sso_identity, last_response FROM login_sessions WHERE id=? AND kind=? AND username=?",
            &[sid.into(), kind.into(), username.into()],
        )
        .await?;
    let Some(r) = row else {
        return Ok(None);
    };
    let now = now_unix_f64();
    let expires_at = r.get_f64("expires_at");
    let last_response = r.get_f64("last_response");
    let resp_timeout = idle_cfg.response_timeout(kind) as f64;
    if expires_at <= now || (last_response > 0.0 && now - last_response > resp_timeout) {
        return Ok(None);
    }
    Ok(Some(SessionState {
        id: r.get_str("id"),
        kind: r.get_str("kind"),
        username: r.get_str("username"),
        last_activity: r.get_f64("last_activity"),
        expires_at,
        sso_identity: r.get_str("sso_identity"),
        last_response,
    }))
}

pub async fn touch_session(
    db: &DbPool,
    idle_cfg: &SessionIdleConfig,
    sid: &str,
    kind: &str,
    username: &str,
    activity_at: Option<f64>,
) -> AppResult<Option<f64>> {
    let now = now_unix_f64();
    let act = activity_at.unwrap_or(now).min(now);
    let expires_at = act + idle_cfg.idle_seconds(kind);
    let (affected, _) = db
        .execute(
            "UPDATE login_sessions SET last_activity=?, expires_at=?, last_response=? WHERE id=? AND kind=? AND username=? AND expires_at > ?",
            &[
                act.into(),
                expires_at.into(),
                now.into(),
                sid.into(),
                kind.into(),
                username.into(),
                now.into(),
            ],
        )
        .await?;
    if affected == 0 {
        Ok(None)
    } else {
        Ok(Some(expires_at))
    }
}

/// Optimized heartbeat: single atomic UPDATE (vs 8-9 DB reads + 1 global-locked write in Python!).
pub async fn heartbeat_session(
    db: &DbPool,
    idle_cfg: &SessionIdleConfig,
    sid: &str,
    kind: &str,
    username: &str,
) -> AppResult<bool> {
    let now = now_unix_f64();
    let resp_cutoff = now - (idle_cfg.response_timeout(kind) as f64);
    let (affected, _) = db
        .execute(
            "UPDATE login_sessions SET last_response=? WHERE id=? AND kind=? AND username=? AND expires_at > ? AND (last_response = 0 OR last_response >= ?)",
            &[
                now.into(),
                sid.into(),
                kind.into(),
                username.into(),
                now.into(),
                resp_cutoff.into(),
            ],
        )
        .await?;
    Ok(affected > 0)
}

pub async fn revoke_session(db: &DbPool, sid: &str) -> AppResult<()> {
    if !sid.is_empty() {
        db.execute("DELETE FROM login_sessions WHERE id=?", &[sid.into()])
            .await?;
    }
    Ok(())
}

pub async fn revoke_user_sessions(db: &DbPool, username: &str, kind: Option<&str>) -> AppResult<()> {
    if let Some(k) = kind {
        db.execute(
            "DELETE FROM login_sessions WHERE username=? AND kind=?",
            &[username.into(), k.into()],
        )
        .await?;
    } else {
        db.execute(
            "DELETE FROM login_sessions WHERE username=?",
            &[username.into()],
        )
        .await?;
    }
    Ok(())
}

pub async fn reap_unresponsive(db: &DbPool, idle_cfg: &SessionIdleConfig) -> AppResult<u64> {
    let now = now_unix_f64();
    let member_cutoff = now - idle_cfg.response_timeout("member") as f64;
    let admin_cutoff = now - idle_cfg.response_timeout("admin") as f64;
    let (a, _) = db
        .execute(
            "DELETE FROM login_sessions WHERE expires_at <= ? OR (kind='member' AND last_response > 0 AND last_response < ?) OR (kind='admin' AND last_response > 0 AND last_response < ?)",
            &[now.into(), member_cutoff.into(), admin_cutoff.into()],
        )
        .await?;
    Ok(a)
}
