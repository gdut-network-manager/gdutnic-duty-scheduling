use ipnet::IpNet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub const APP_VERSION: &str = "V2.2";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbBackend {
    MySql,
    Sqlite,
}

#[derive(Debug, Clone)]
pub struct MySqlConfig {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub user: String,
    pub password: String,
    pub ssl_ca: Option<PathBuf>,
    pub max_connections: u32,
    pub min_connections: u32,
}

#[derive(Debug, Clone)]
pub struct S3Config {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub prefix: String,
    pub access_key: String,
    pub secret_key: String,
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub root_dir: PathBuf,
    pub data_dir: PathBuf,
    pub web_dir: PathBuf,
    pub icon_dir: PathBuf,
    pub description_file: PathBuf,
    pub host: String,
    pub port: u16,
    pub db_backend: DbBackend,
    pub mysql: MySqlConfig,
    pub sqlite_path: PathBuf,
    pub session_secret: String,
    pub session_https_only: bool,
    pub public_base_url: Option<String>,
    pub client_ip_header: String,
    pub trusted_proxies: Vec<IpNet>,
    pub upload_opinions_to_s3: bool,
    pub opinion_s3: Option<S3Config>,
    pub max_pbkdf2_concurrency: usize,
    pub max_long_poll_connections: usize,
    pub metrics_enabled: bool,
}

impl AppConfig {
    pub fn load() -> anyhow::Result<Self> {
        let root_dir = env::var("APP_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|_| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

        let data_dir = env::var("DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| root_dir.join("data"));

        // Load data/.env as fallback without overriding process env vars
        let env_file = data_dir.join(".env");
        if env_file.exists() {
            let _ = dotenvy::from_path(&env_file);
        }

        let _ = fs::create_dir_all(&data_dir);
        let _ = fs::create_dir_all(data_dir.join("logs"));
        let _ = fs::create_dir_all(data_dir.join("opinion-attachments"));

        let web_dir = env::var("WEB_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| root_dir.join("web"));
        let icon_dir = env::var("ICON_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| root_dir.join("icon"));
        let description_file = root_dir.join("description").join("description.md");

        let host = env::var("HOST").unwrap_or_else(|_| "0.0.0.0".to_string());
        let port = env::var("PORT")
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(50025);

        let db_backend_str = env::var("DB_BACKEND")
            .unwrap_or_else(|_| "mysql".to_string())
            .trim()
            .to_lowercase();
        let db_backend = if db_backend_str == "sqlite" {
            DbBackend::Sqlite
        } else {
            DbBackend::MySql
        };

        let ssl_ca = env::var("MYSQL_SSL_CA")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(|s| {
                let p = PathBuf::from(&s);
                if p.is_absolute() {
                    p
                } else {
                    data_dir.join(p)
                }
            });

        let mysql = MySqlConfig {
            host: env::var("MYSQL_HOST").unwrap_or_else(|_| "127.0.0.1".to_string()),
            port: env::var("MYSQL_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(3306),
            database: env::var("MYSQL_DATABASE")
                .unwrap_or_else(|_| "gdutnic_duty".to_string()),
            user: env::var("MYSQL_USER").unwrap_or_else(|_| "gdutnic".to_string()),
            password: env::var("MYSQL_PASSWORD").unwrap_or_default(),
            ssl_ca,
            max_connections: env::var("DB_MAX_CONNECTIONS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(16),
            min_connections: env::var("DB_MIN_CONNECTIONS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(2),
        };

        let sqlite_path = data_dir.join("app.sqlite");
        let session_secret = load_or_create_session_secret(&data_dir)?;
        let session_https_only = matches!(
            env::var("SESSION_HTTPS_ONLY")
                .unwrap_or_default()
                .trim()
                .to_lowercase()
                .as_str(),
            "1" | "true" | "yes" | "on"
        );

        let public_base_url = env::var("PUBLIC_BASE_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty());

        let client_ip_header = env::var("CLIENT_IP_HEADER")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "X-Real-IP".to_string());

        let trusted_proxies = parse_trusted_proxies(
            &env::var("LOGIN_TRUSTED_PROXIES").unwrap_or_default(),
        );

        let opinion_storage = env::var("OPINION_STORAGE")
            .unwrap_or_else(|_| "local".to_string())
            .trim()
            .to_lowercase();
        anyhow::ensure!(
            matches!(opinion_storage.as_str(), "local" | "s3"),
            "OPINION_STORAGE 必须为 local 或 s3"
        );
        let upload_opinions_to_s3 = opinion_storage == "s3";
        // Keep access to previously uploaded screenshots after switching back to local.
        let has_archive = [
            "OPINION_S3_ENDPOINT",
            "OPINION_S3_BUCKET",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
        ]
        .iter()
        .all(|key| env::var(key).is_ok_and(|v| !v.trim().is_empty()));
        let opinion_s3 = if upload_opinions_to_s3 || has_archive {
            let required = |name: &str| -> anyhow::Result<String> {
                let value = env::var(name).unwrap_or_default();
                anyhow::ensure!(!value.trim().is_empty(), "舆情截图 S3 配置缺少 {name}");
                Ok(value)
            };
            let endpoint = required("OPINION_S3_ENDPOINT")?;
            let url = url::Url::parse(&endpoint)?;
            anyhow::ensure!(
                matches!(url.scheme(), "http" | "https")
                    && url.host().is_some()
                    && url.path() == "/"
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && url.username().is_empty()
                    && url.password().is_none(),
                "OPINION_S3_ENDPOINT 应为不含路径和凭据的 HTTP(S) 服务地址"
            );
            Some(S3Config {
                endpoint,
                bucket: required("OPINION_S3_BUCKET")?,
                region: env::var("OPINION_S3_REGION").unwrap_or_else(|_| "us-east-1".to_string()),
                prefix: env::var("OPINION_S3_PREFIX").unwrap_or_else(|_| "opinion-attachments".to_string()),
                access_key: required("AWS_ACCESS_KEY_ID")?,
                secret_key: required("AWS_SECRET_ACCESS_KEY")?,
            })
        } else {
            None
        };

        let max_pbkdf2_concurrency = env::var("MAX_PBKDF2_CONCURRENCY")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8);

        let max_long_poll_connections = env::var("MAX_LONG_POLL_CONNECTIONS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2048);

        let metrics_enabled = !matches!(
            env::var("METRICS_ENABLED")
                .unwrap_or_else(|_| "1".to_string())
                .trim()
                .to_lowercase()
                .as_str(),
            "0" | "false" | "no" | "off"
        );

        Ok(Self {
            root_dir,
            data_dir,
            web_dir,
            icon_dir,
            description_file,
            host,
            port,
            db_backend,
            mysql,
            sqlite_path,
            session_secret,
            session_https_only,
            public_base_url,
            client_ip_header,
            trusted_proxies,
            upload_opinions_to_s3,
            opinion_s3,
            max_pbkdf2_concurrency,
            max_long_poll_connections,
            metrics_enabled,
        })
    }

    pub fn root_admin_path(&self) -> PathBuf {
        self.data_dir.join("root_admin.json")
    }
}

pub fn parse_trusted_proxies(raw: &str) -> Vec<IpNet> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter_map(|item| {
            if let Ok(net) = item.parse::<IpNet>() {
                Some(net)
            } else if let Ok(ip) = item.parse::<std::net::IpAddr>() {
                Some(IpNet::from(ip))
            } else {
                None
            }
        })
        .collect()
}

fn load_or_create_session_secret(data_dir: &Path) -> anyhow::Result<String> {
    if let Ok(val) = env::var("SESSION_SECRET") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    let path = data_dir.join("session_secret.txt");
    if path.exists() {
        let content = fs::read_to_string(&path)?.trim().to_string();
        if !content.is_empty() {
            return Ok(content);
        }
    }
    let mut bytes = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut bytes);
    let secret = hex::encode(bytes);
    fs::create_dir_all(data_dir)?;
    fs::write(&path, &secret)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(secret)
}

/// Determine optimal Tokio worker thread count respecting Kubernetes cgroup CPU quotas.
pub fn recommended_worker_threads() -> usize {
    if let Ok(val) = env::var("TOKIO_WORKER_THREADS") {
        if let Ok(n) = val.trim().parse::<usize>() {
            if n >= 1 {
                return n.min(32);
            }
        }
    }
    // Check cgroup v2 CPU quota: /sys/fs/cgroup/cpu.max ("<quota> <period>")
    if let Ok(content) = fs::read_to_string("/sys/fs/cgroup/cpu.max") {
        let parts: Vec<&str> = content.split_whitespace().collect();
        if parts.len() == 2 && parts[0] != "max" {
            if let (Ok(quota), Ok(period)) = (parts[0].parse::<f64>(), parts[1].parse::<f64>()) {
                if period > 0.0 && quota > 0.0 {
                    let cpus = (quota / period).ceil() as usize;
                    return cpus.clamp(1, 16);
                }
            }
        }
    }
    // Check cgroup v1 CPU quota
    if let (Ok(q), Ok(p)) = (
        fs::read_to_string("/sys/fs/cgroup/cpu/cpu.cfs_quota_us"),
        fs::read_to_string("/sys/fs/cgroup/cpu/cpu.cfs_period_us"),
    ) {
        if let (Ok(quota), Ok(period)) = (q.trim().parse::<f64>(), p.trim().parse::<f64>()) {
            if quota > 0.0 && period > 0.0 {
                let cpus = (quota / period).ceil() as usize;
                return cpus.clamp(1, 16);
            }
        }
    }
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 8))
        .unwrap_or(2)
}
