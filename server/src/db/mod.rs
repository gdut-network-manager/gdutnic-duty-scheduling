use crate::config::{AppConfig, DbBackend};
use crate::error::AppError;
use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions, MySqlRow, MySqlSslMode};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow};
use sqlx::{Column, MySqlPool, Row, SqlitePool, TypeInfo, ValueRef};
use std::collections::HashMap;
use std::str::FromStr;
use std::time::Duration;

#[derive(Clone)]
pub enum DbPool {
    MySql(MySqlPool),
    Sqlite(SqlitePool),
}

/// Bind parameter for backend-agnostic parameterized SQL.
#[derive(Debug, Clone)]
pub enum Val {
    Text(String),
    Int(i64),
    Float(f64),
    Null,
}

impl From<String> for Val {
    fn from(v: String) -> Self {
        Self::Text(v)
    }
}
impl From<&str> for Val {
    fn from(v: &str) -> Self {
        Self::Text(v.to_string())
    }
}
impl From<i64> for Val {
    fn from(v: i64) -> Self {
        Self::Int(v)
    }
}
impl From<i32> for Val {
    fn from(v: i32) -> Self {
        Self::Int(v as i64)
    }
}
impl From<usize> for Val {
    fn from(v: usize) -> Self {
        Self::Int(v as i64)
    }
}
impl From<bool> for Val {
    fn from(v: bool) -> Self {
        Self::Int(if v { 1 } else { 0 })
    }
}
impl From<f64> for Val {
    fn from(v: f64) -> Self {
        Self::Float(v)
    }
}
impl<T: Into<Val>> From<Option<T>> for Val {
    fn from(v: Option<T>) -> Self {
        match v {
            Some(inner) => inner.into(),
            None => Self::Null,
        }
    }
}

/// Lightweight dynamic row representation for compatibility across MySQL & SQLite.
#[derive(Debug, Clone, Default)]
pub struct DbRow(pub HashMap<String, serde_json::Value>);

impl DbRow {
    pub fn get_str(&self, key: &str) -> String {
        match self.0.get(key) {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(serde_json::Value::Number(n)) => n.to_string(),
            _ => String::new(),
        }
    }
    pub fn get_opt_str(&self, key: &str) -> Option<String> {
        match self.0.get(key) {
            Some(serde_json::Value::String(s)) => Some(s.clone()),
            Some(serde_json::Value::Null) | None => None,
            Some(serde_json::Value::Number(n)) => Some(n.to_string()),
            _ => None,
        }
    }
    pub fn get_i64(&self, key: &str) -> i64 {
        match self.0.get(key) {
            Some(serde_json::Value::Number(n)) => n.as_i64().unwrap_or(0),
            Some(serde_json::Value::String(s)) => s.parse().unwrap_or(0),
            Some(serde_json::Value::Bool(b)) => i64::from(*b),
            _ => 0,
        }
    }
    pub fn get_f64(&self, key: &str) -> f64 {
        match self.0.get(key) {
            Some(serde_json::Value::Number(n)) => n.as_f64().unwrap_or(0.0),
            Some(serde_json::Value::String(s)) => s.parse().unwrap_or(0.0),
            _ => 0.0,
        }
    }
    pub fn get_bool(&self, key: &str) -> bool {
        self.get_i64(key) != 0
    }
    pub fn into_json(self) -> serde_json::Value {
        serde_json::Value::Object(self.0.into_iter().collect())
    }
}

impl DbPool {
    pub async fn connect(cfg: &AppConfig) -> anyhow::Result<Self> {
        match cfg.db_backend {
            DbBackend::MySql => {
                let mut opts = MySqlConnectOptions::new()
                    .host(&cfg.mysql.host)
                    .port(cfg.mysql.port)
                    .database(&cfg.mysql.database)
                    .username(&cfg.mysql.user)
                    .password(&cfg.mysql.password)
                    .charset("utf8mb4");
                if let Some(ca) = &cfg.mysql.ssl_ca {
                    opts = opts
                        .ssl_mode(MySqlSslMode::VerifyCa)
                        .ssl_ca(ca);
                } else {
                    opts = opts.ssl_mode(MySqlSslMode::Preferred);
                }
                let pool = MySqlPoolOptions::new()
                    .max_connections(cfg.mysql.max_connections)
                    .min_connections(cfg.mysql.min_connections)
                    .acquire_timeout(Duration::from_secs(10))
                    .idle_timeout(Duration::from_secs(300))
                    .max_lifetime(Duration::from_secs(1800))
                    .test_before_acquire(false)
                    .connect_with(opts)
                    .await?;
                Ok(Self::MySql(pool))
            }
            DbBackend::Sqlite => {
                let url = format!("sqlite://{}?mode=rwc", cfg.sqlite_path.display());
                let opts = SqliteConnectOptions::from_str(&url)?
                    .create_if_missing(true)
                    .journal_mode(SqliteJournalMode::Wal)
                    .foreign_keys(true)
                    .busy_timeout(Duration::from_secs(10));
                let pool = SqlitePoolOptions::new()
                    .max_connections(8)
                    .min_connections(1)
                    .acquire_timeout(Duration::from_secs(10))
                    .connect_with(opts)
                    .await?;
                Ok(Self::Sqlite(pool))
            }
        }
    }

    pub fn is_mysql(&self) -> bool {
        matches!(self, Self::MySql(_))
    }

    pub fn pool_stats(&self) -> (u32, usize) {
        match self {
            Self::MySql(p) => (p.size(), p.num_idle()),
            Self::Sqlite(p) => (p.size(), p.num_idle()),
        }
    }

    pub async fn health_check(&self) -> Result<(), AppError> {
        match self {
            Self::MySql(p) => {
                sqlx::query("SELECT 1").execute(p).await?;
            }
            Self::Sqlite(p) => {
                sqlx::query("SELECT 1").execute(p).await?;
            }
        }
        Ok(())
    }

    pub async fn fetch_all(&self, sql: &str, params: &[Val]) -> Result<Vec<DbRow>, AppError> {
        match self {
            Self::MySql(p) => {
                let mut q = sqlx::query(sql);
                for v in params {
                    q = bind_mysql(q, v);
                }
                let rows = q.fetch_all(p).await?;
                Ok(rows.into_iter().map(mysql_row_to_map).collect())
            }
            Self::Sqlite(p) => {
                let mut q = sqlx::query(sql);
                for v in params {
                    q = bind_sqlite(q, v);
                }
                let rows = q.fetch_all(p).await?;
                Ok(rows.into_iter().map(sqlite_row_to_map).collect())
            }
        }
    }

    pub async fn fetch_optional(&self, sql: &str, params: &[Val]) -> Result<Option<DbRow>, AppError> {
        match self {
            Self::MySql(p) => {
                let mut q = sqlx::query(sql);
                for v in params {
                    q = bind_mysql(q, v);
                }
                let row = q.fetch_optional(p).await?;
                Ok(row.map(mysql_row_to_map))
            }
            Self::Sqlite(p) => {
                let mut q = sqlx::query(sql);
                for v in params {
                    q = bind_sqlite(q, v);
                }
                let row = q.fetch_optional(p).await?;
                Ok(row.map(sqlite_row_to_map))
            }
        }
    }

    /// Execute a write statement and return (rows_affected, last_insert_id).
    pub async fn execute(&self, sql: &str, params: &[Val]) -> Result<(u64, i64), AppError> {
        match self {
            Self::MySql(p) => {
                let mut q = sqlx::query(sql);
                for v in params {
                    q = bind_mysql(q, v);
                }
                let res = q.execute(p).await?;
                Ok((res.rows_affected(), res.last_insert_id() as i64))
            }
            Self::Sqlite(p) => {
                let mut q = sqlx::query(sql);
                for v in params {
                    q = bind_sqlite(q, v);
                }
                let res = q.execute(p).await?;
                Ok((res.rows_affected(), res.last_insert_rowid()))
            }
        }
    }

    /// Upsert key-value into `settings` table.
    pub async fn upsert_setting(&self, key: &str, value: &str) -> Result<(), AppError> {
        let sql = if self.is_mysql() {
            "INSERT INTO settings(`key`, value) VALUES(?, ?) ON DUPLICATE KEY UPDATE value=VALUES(value)"
        } else {
            "INSERT INTO settings(key, value) VALUES(?, ?) ON CONFLICT(key) DO UPDATE SET value=excluded.value"
        };
        self.execute(sql, &[key.into(), value.into()]).await?;
        Ok(())
    }

    pub async fn get_setting(&self, key: &str) -> Result<Option<String>, AppError> {
        let sql = if self.is_mysql() {
            "SELECT value FROM settings WHERE `key`=?"
        } else {
            "SELECT value FROM settings WHERE key=?"
        };
        Ok(self.fetch_optional(sql, &[key.into()]).await?.map(|r| r.get_str("value")))
    }

    /// Try acquiring a non-blocking MySQL advisory lock for multi-Pod background task coordination.
    /// In SQLite mode (single process), always returns true.
    pub async fn try_advisory_lock(&self, name: &str) -> bool {
        match self {
            Self::MySql(p) => {
                let row = sqlx::query("SELECT GET_LOCK(?, 0) AS ok")
                    .bind(name)
                    .fetch_optional(p)
                    .await
                    .ok()
                    .flatten();
                row.and_then(|r| r.try_get::<Option<i64>, _>("ok").ok().flatten())
                    .unwrap_or(0)
                    == 1
            }
            Self::Sqlite(_) => true,
        }
    }

    pub async fn release_advisory_lock(&self, name: &str) {
        if let Self::MySql(p) = self {
            let _ = sqlx::query("SELECT RELEASE_LOCK(?)").bind(name).execute(p).await;
        }
    }

    /// Run idempotent schema initialization + tracked performance index migrations.
    pub async fn init_schema(&self, root_dir: &std::path::Path) -> anyhow::Result<()> {
        match self {
            Self::MySql(p) => {
                let schema_path = root_dir.join("sql").join("mysql_schema.sql");
                if schema_path.exists() {
                    let sql_text = std::fs::read_to_string(&schema_path)?;
                    for stmt in sql_text.split(';') {
                        let trimmed = stmt.trim();
                        if !trimmed.is_empty() {
                            sqlx::query(trimmed).execute(p).await?;
                        }
                    }
                }
                // Ensure additive columns from legacy upgrades exist
                self.ensure_mysql_column("keycloak_links", "linked_at", "VARCHAR(40) NOT NULL DEFAULT ''")
                    .await?;
                self.ensure_mysql_column("member_accounts", "student_id", "VARCHAR(64) NOT NULL DEFAULT ''")
                    .await?;
                self.ensure_mysql_column("member_accounts", "group_id", "VARCHAR(64) NOT NULL DEFAULT ''")
                    .await?;
                self.ensure_mysql_column("member_accounts", "sso_id", "VARCHAR(64) NOT NULL DEFAULT ''")
                    .await?;
                self.ensure_mysql_column("member_accounts", "sso_auto_link_blocked", "TINYINT NOT NULL DEFAULT 0")
                    .await?;
                self.ensure_mysql_column("member_accounts", "must_change_password", "TINYINT NOT NULL DEFAULT 0")
                    .await?;
                self.ensure_mysql_column("login_sessions", "last_response", "DOUBLE NOT NULL DEFAULT 0")
                    .await?;
                self.ensure_mysql_column("attendance", "final_status", "VARCHAR(16) NOT NULL DEFAULT ''")
                    .await?;
                self.ensure_mysql_column("attendance_history", "final_status", "VARCHAR(16) NOT NULL DEFAULT ''")
                    .await?;
                for table in ["attendance", "attendance_history"] {
                    self.ensure_mysql_column(table, "checkin_method", "VARCHAR(16) NOT NULL DEFAULT ''").await?;
                }

                // Phase 5 tracked performance indexes (idempotent)
                let indexes = [
                    ("member_accounts", "idx_member_student_id", "(student_id)"),
                    ("login_sessions", "idx_sessions_expires", "(expires_at)"),
                    ("login_sessions", "idx_sessions_kind_user", "(kind, username)"),
                    ("attendance", "idx_attendance_name", "(name)"),
                    ("attendance_history", "idx_att_hist_day", "(day)"),
                    ("shifts", "idx_shifts_special", "(special, day)"),
                    ("push_deliveries", "idx_push_period_end", "(period_end)"),
                    ("keycloak_flows", "idx_kc_flows_expires", "(expires_at)"),
                ];
                for (table, idx, cols) in indexes {
                    self.ensure_mysql_index(table, idx, cols).await?;
                }
            }
            Self::Sqlite(p) => {
                for stmt in SQLITE_SCHEMA.split(';') {
                    let trimmed = stmt.trim();
                    if !trimmed.is_empty() {
                        sqlx::query(trimmed).execute(p).await?;
                    }
                }
                for table in ["attendance", "attendance_history"] {
                    let exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_table_info(?) WHERE name='checkin_method'")
                        .bind(table).fetch_one(p).await?;
                    if exists == 0 {
                        sqlx::query(&format!("ALTER TABLE {table} ADD COLUMN checkin_method TEXT NOT NULL DEFAULT ''")).execute(p).await?;
                    }
                }
            }
        }
        Ok(())
    }

    async fn ensure_mysql_column(&self, table: &str, col: &str, def: &str) -> anyhow::Result<()> {
        if let Self::MySql(p) = self {
            let exists: Option<i64> = sqlx::query_scalar(
                "SELECT 1 FROM information_schema.COLUMNS WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME=? AND COLUMN_NAME=?",
            )
            .bind(table)
            .bind(col)
            .fetch_optional(p)
            .await?;
            if exists.is_none() {
                let ddl = format!("ALTER TABLE `{table}` ADD COLUMN `{col}` {def}");
                sqlx::query(&ddl).execute(p).await?;
            }
        }
        Ok(())
    }

    async fn ensure_mysql_index(&self, table: &str, idx: &str, cols: &str) -> anyhow::Result<()> {
        if let Self::MySql(p) = self {
            let exists: Option<i64> = sqlx::query_scalar(
                "SELECT 1 FROM information_schema.STATISTICS WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME=? AND INDEX_NAME=?",
            )
            .bind(table)
            .bind(idx)
            .fetch_optional(p)
            .await?;
            if exists.is_none() {
                let ddl = format!("CREATE INDEX `{idx}` ON `{table}` {cols}");
                let _ = sqlx::query(&ddl).execute(p).await;
            }
        }
        Ok(())
    }
}

fn bind_mysql<'q>(
    q: sqlx::query::Query<'q, sqlx::MySql, sqlx::mysql::MySqlArguments>,
    v: &'q Val,
) -> sqlx::query::Query<'q, sqlx::MySql, sqlx::mysql::MySqlArguments> {
    match v {
        Val::Text(s) => q.bind(s.as_str()),
        Val::Int(i) => q.bind(*i),
        Val::Float(f) => q.bind(*f),
        Val::Null => q.bind(Option::<String>::None),
    }
}

fn bind_sqlite<'q>(
    q: sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>>,
    v: &'q Val,
) -> sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>> {
    match v {
        Val::Text(s) => q.bind(s.as_str()),
        Val::Int(i) => q.bind(*i),
        Val::Float(f) => q.bind(*f),
        Val::Null => q.bind(Option::<String>::None),
    }
}

fn mysql_row_to_map(row: MySqlRow) -> DbRow {
    let mut map = HashMap::with_capacity(row.len());
    for (i, col) in row.columns().iter().enumerate() {
        let name = col.name().to_string();
        let val = if row.try_get_raw(i).map(|r| r.is_null()).unwrap_or(true) {
            serde_json::Value::Null
        } else {
            let tname = col.type_info().name();
            match tname {
                "TINYINT" | "SMALLINT" | "INT" | "BIGINT" | "MEDIUMINT" | "BOOLEAN" => {
                    if let Ok(v) = row.try_get::<i64, _>(i) {
                        serde_json::json!(v)
                    } else if let Ok(v) = row.try_get::<u64, _>(i) {
                        serde_json::json!(v)
                    } else {
                        serde_json::Value::Null
                    }
                }
                "FLOAT" | "DOUBLE" | "DECIMAL" => {
                    if let Ok(v) = row.try_get::<f64, _>(i) {
                        serde_json::json!(v)
                    } else {
                        serde_json::Value::Null
                    }
                }
                _ => {
                    if let Ok(v) = row.try_get::<String, _>(i) {
                        serde_json::Value::String(v)
                    } else if let Ok(v) = row.try_get::<Vec<u8>, _>(i) {
                        serde_json::Value::String(String::from_utf8_lossy(&v).into_owned())
                    } else if let Ok(v) = row.try_get::<i64, _>(i) {
                        serde_json::json!(v)
                    } else if let Ok(v) = row.try_get::<f64, _>(i) {
                        serde_json::json!(v)
                    } else {
                        serde_json::Value::Null
                    }
                }
            }
        };
        map.insert(name, val);
    }
    DbRow(map)
}

fn sqlite_row_to_map(row: SqliteRow) -> DbRow {
    let mut map = HashMap::with_capacity(row.len());
    for (i, col) in row.columns().iter().enumerate() {
        let name = col.name().to_string();
        let val = if row.try_get_raw(i).map(|r| r.is_null()).unwrap_or(true) {
            serde_json::Value::Null
        } else if let Ok(v) = row.try_get::<i64, _>(i) {
            serde_json::json!(v)
        } else if let Ok(v) = row.try_get::<f64, _>(i) {
            serde_json::json!(v)
        } else if let Ok(v) = row.try_get::<String, _>(i) {
            serde_json::Value::String(v)
        } else if let Ok(v) = row.try_get::<Vec<u8>, _>(i) {
            serde_json::Value::String(String::from_utf8_lossy(&v).into_owned())
        } else {
            serde_json::Value::Null
        };
        map.insert(name, val);
    }
    DbRow(map)
}

const SQLITE_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS users (username TEXT PRIMARY KEY, password TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS member_accounts (
    username TEXT PRIMARY KEY, password TEXT NOT NULL, student_id TEXT NOT NULL DEFAULT '',
    active INTEGER NOT NULL DEFAULT 1, permissions TEXT NOT NULL DEFAULT '',
    group_id TEXT NOT NULL DEFAULT '', sso_id TEXT NOT NULL DEFAULT '',
    sso_auto_link_blocked INTEGER NOT NULL DEFAULT 0, must_change_password INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_member_student_id ON member_accounts(student_id);
CREATE TABLE IF NOT EXISTS login_sessions (
    id TEXT PRIMARY KEY, kind TEXT NOT NULL, username TEXT NOT NULL,
    last_activity REAL NOT NULL, expires_at REAL NOT NULL,
    sso_identity TEXT NOT NULL DEFAULT '', last_response REAL NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_sessions_expires ON login_sessions(expires_at);
CREATE INDEX IF NOT EXISTS idx_sessions_kind_user ON login_sessions(kind, username);
CREATE TABLE IF NOT EXISTS keycloak_links (
    identity_key TEXT PRIMARY KEY, issuer TEXT NOT NULL, subject TEXT NOT NULL,
    username TEXT NOT NULL UNIQUE, account_key TEXT NOT NULL, linked_at TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS keycloak_flows (
    id TEXT PRIMARY KEY, expires_at INTEGER NOT NULL, data TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_kc_flows_expires ON keycloak_flows(expires_at);
CREATE TABLE IF NOT EXISTS shifts (
    id INTEGER PRIMARY KEY AUTOINCREMENT, day TEXT NOT NULL, start TEXT NOT NULL,
    end TEXT NOT NULL, location TEXT NOT NULL DEFAULT '', note TEXT NOT NULL DEFAULT '',
    special INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_shifts_day ON shifts(day, start);
CREATE INDEX IF NOT EXISTS idx_shifts_special ON shifts(special, day);
CREATE TABLE IF NOT EXISTS attendance (
    shift_id INTEGER NOT NULL, name TEXT NOT NULL, checked_at TEXT,
    status_override TEXT NOT NULL DEFAULT '', final_status TEXT NOT NULL DEFAULT '',
    PRIMARY KEY(shift_id, name),
    FOREIGN KEY(shift_id) REFERENCES shifts(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_attendance_name ON attendance(name);
CREATE TABLE IF NOT EXISTS weekly_instances (
    day TEXT NOT NULL, slot INTEGER NOT NULL, shift_id INTEGER NOT NULL UNIQUE,
    PRIMARY KEY(day, slot),
    FOREIGN KEY(shift_id) REFERENCES shifts(id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS field_duty (
    month TEXT NOT NULL, username TEXT NOT NULL, registered_at TEXT NOT NULL,
    manual INTEGER NOT NULL DEFAULT 0, status INTEGER NOT NULL DEFAULT 2,
    PRIMARY KEY(month, username)
);
CREATE TABLE IF NOT EXISTS swaps (
    id INTEGER PRIMARY KEY AUTOINCREMENT, shift_a INTEGER NOT NULL, name_a TEXT NOT NULL,
    shift_b INTEGER NOT NULL, name_b TEXT NOT NULL, created_at TEXT NOT NULL,
    UNIQUE(shift_a, name_a), UNIQUE(shift_b, name_b)
);
CREATE TABLE IF NOT EXISTS attendance_history (
    id INTEGER PRIMARY KEY AUTOINCREMENT, day TEXT NOT NULL, start TEXT NOT NULL,
    end TEXT NOT NULL, name TEXT NOT NULL, checked_at TEXT NOT NULL,
    location TEXT NOT NULL DEFAULT '', note TEXT NOT NULL DEFAULT '',
    archived_at TEXT NOT NULL, final_status TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_att_hist_day ON attendance_history(day);
CREATE TABLE IF NOT EXISTS operation_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT, at TEXT NOT NULL, actor TEXT NOT NULL,
    role TEXT NOT NULL DEFAULT '', action TEXT NOT NULL, detail TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_operation_log_at ON operation_log(at);
CREATE TABLE IF NOT EXISTS permission_groups (
    id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, permissions TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS push_deliveries (
    id TEXT PRIMARY KEY, period_end TEXT NOT NULL, recipient TEXT NOT NULL,
    state TEXT NOT NULL, updated_at TEXT NOT NULL, error TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_push_updated ON push_deliveries(updated_at);
CREATE INDEX IF NOT EXISTS idx_push_period_end ON push_deliveries(period_end);
CREATE TABLE IF NOT EXISTS opinion_records (
    id TEXT PRIMARY KEY, created_at TEXT NOT NULL, author TEXT NOT NULL,
    owner_key TEXT NOT NULL, title TEXT NOT NULL, description TEXT NOT NULL,
    url TEXT NOT NULL, revision INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS opinion_chronology ON opinion_records(created_at, id);
CREATE TABLE IF NOT EXISTS opinion_attachments (
    id TEXT PRIMARY KEY, record_id TEXT REFERENCES opinion_records(id),
    position INTEGER NOT NULL, backend TEXT NOT NULL, bucket TEXT NOT NULL,
    object_key TEXT NOT NULL, mime TEXT NOT NULL, size INTEGER NOT NULL,
    cleanup_after INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS opinion_record_images ON opinion_attachments(record_id, position);
"#;
