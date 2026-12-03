use crate::auth::root_admin::RootAdminStore;
use crate::auth::security::AttemptLimiter;
use crate::auth::session::{load_idle_config, SessionIdleConfig};
use crate::config::AppConfig;
use crate::db::DbPool;
use crate::services::keycloak::OidcCache;
use crate::services::settings::{
    load_checkin_access, load_duty_settings, load_sso_settings, load_system_clock,
    CheckinAccessConfig, DutySettings, SsoSettings, SystemClockState,
};
use crate::services::wiki::WikiCache;
use crate::telemetry::Metrics;
use arc_swap::ArcSwap;
use std::fs;
use std::sync::Arc;
use tokio::sync::{watch, Semaphore};

/// Pre-loaded HTML templates cached in memory to avoid per-request disk reads.
pub struct HtmlTemplates {
    pub index_html: String,
    pub admin_html: String,
    pub member_login_html: String,
    pub admin_login_html: String,
    pub keycloak_bind_html: String,
}

impl HtmlTemplates {
    pub fn load(web_dir: &std::path::Path) -> Self {
        let opinions = fs::read_to_string(web_dir.join("opinions.html")).unwrap_or_default();
        let index_raw = fs::read_to_string(web_dir.join("index.html")).unwrap_or_default();
        let admin_raw = fs::read_to_string(web_dir.join("admin.html")).unwrap_or_default();
        Self {
            index_html: index_raw.replace("<!-- opinions-page -->", &opinions),
            admin_html: admin_raw.replace("<!-- opinions-page -->", &opinions),
            member_login_html: fs::read_to_string(web_dir.join("member-login.html"))
                .unwrap_or_default(),
            admin_login_html: fs::read_to_string(web_dir.join("admin-login.html"))
                .unwrap_or_default(),
            keycloak_bind_html: fs::read_to_string(web_dir.join("keycloak-bind.html"))
                .unwrap_or_default(),
        }
    }
}

pub struct AppState {
    pub cfg: AppConfig,
    pub db: DbPool,
    pub root_admin: RootAdminStore,
    pub duty_settings: ArcSwap<DutySettings>,
    pub system_clock: ArcSwap<SystemClockState>,
    pub checkin_access: ArcSwap<CheckinAccessConfig>,
    pub sso_settings: ArcSwap<SsoSettings>,
    pub session_idle: ArcSwap<SessionIdleConfig>,
    pub admin_path: ArcSwap<String>,
    pub templates: HtmlTemplates,
    pub wiki: WikiCache,
    pub oidc_cache: OidcCache,
    pub http_client: reqwest::Client,
    pub pbkdf2_semaphore: Arc<Semaphore>,
    pub long_poll_semaphore: Arc<Semaphore>,
    pub attendance_tx: watch::Sender<i64>,
    pub attendance_rx: watch::Receiver<i64>,
    // 4 rate limiters matching Python's security policy
    pub member_account_limiter: AttemptLimiter,
    pub member_ip_limiter: AttemptLimiter,
    pub admin_account_limiter: AttemptLimiter,
    pub admin_ip_limiter: AttemptLimiter,
    pub metrics: Metrics,
}

impl AppState {
    pub async fn init(cfg: AppConfig, db: DbPool) -> anyhow::Result<Arc<Self>> {
        let root_admin = RootAdminStore::new(cfg.root_admin_path());
        crate::permissions::ensure_defaults(&db).await?;

        let duty = load_duty_settings(&db).await;
        let clock = load_system_clock(&db).await;
        let checkin = load_checkin_access(&db).await;
        let sso = load_sso_settings(&db).await;
        let idle = load_idle_config(&db).await;
        let admin_slug = crate::services::admin_store::ensure_admin_path(&db).await?;

        let initial_rev = db
            .get_setting("attendance_revision")
            .await
            .ok()
            .flatten()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(1);
        let (attendance_tx, attendance_rx) = watch::channel(initial_rev);

        let templates = HtmlTemplates::load(&cfg.web_dir);
        let wiki = WikiCache::new(cfg.description_file.clone());
        let http_client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .pool_max_idle_per_host(16)
            .build()?;

        let max_pbkdf2 = cfg.max_pbkdf2_concurrency;
        let max_lp = cfg.max_long_poll_connections;

        Ok(Arc::new(Self {
            cfg,
            db,
            root_admin,
            duty_settings: ArcSwap::from_pointee(duty),
            system_clock: ArcSwap::from_pointee(clock),
            checkin_access: ArcSwap::from_pointee(checkin),
            sso_settings: ArcSwap::from_pointee(sso),
            session_idle: ArcSwap::from_pointee(idle),
            admin_path: ArcSwap::from_pointee(admin_slug),
            templates,
            wiki,
            oidc_cache: OidcCache::default(),
            http_client,
            pbkdf2_semaphore: Arc::new(Semaphore::new(max_pbkdf2)),
            long_poll_semaphore: Arc::new(Semaphore::new(max_lp)),
            attendance_tx,
            attendance_rx,
            // Match Python limits: 5/15m per account, 20/15m per IP
            member_account_limiter: AttemptLimiter::new(5, 900),
            member_ip_limiter: AttemptLimiter::new(20, 900),
            admin_account_limiter: AttemptLimiter::new(5, 900),
            admin_ip_limiter: AttemptLimiter::new(20, 900),
            metrics: Metrics::default(),
        }))
    }

    pub fn current_attendance_revision(&self) -> i64 {
        *self.attendance_rx.borrow()
    }

    /// Atomically advance attendance revision in DB and notify all sleeping long-poll waiters.
    pub async fn publish_attendance(&self) -> i64 {
        let next = self.current_attendance_revision() + 1;
        let _ = self
            .db
            .upsert_setting("attendance_revision", &next.to_string())
            .await;
        let _ = self.attendance_tx.send(next);
        next
    }
}
