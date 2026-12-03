use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

/// Lightweight, lock-free Prometheus metrics collector.
/// Never records sensitive data (passwords, session tokens, student IDs).
#[derive(Default)]
pub struct Metrics {
    pub requests_total: AtomicU64,
    pub requests_errors_4xx: AtomicU64,
    pub requests_errors_5xx: AtomicU64,
    pub in_flight_requests: AtomicI64,
    pub long_poll_active: AtomicI64,
    pub login_rate_limited_total: AtomicU64,
    pub cache_hits_total: AtomicU64,
    pub cache_misses_total: AtomicU64,
    pub db_queries_total: AtomicU64,
    pub db_query_duration_us_total: AtomicU64,
    pub request_duration_us_total: AtomicU64,
    // Histogram buckets for request latency (ms): <=5, <=20, <=50, <=100, <=500, >500
    pub lat_le_5ms: AtomicU64,
    pub lat_le_20ms: AtomicU64,
    pub lat_le_50ms: AtomicU64,
    pub lat_le_100ms: AtomicU64,
    pub lat_le_500ms: AtomicU64,
    pub lat_gt_500ms: AtomicU64,
    pub background_task_runs_total: AtomicU64,
    pub background_task_duration_us_total: AtomicU64,
}

impl Metrics {
    pub fn record_request(&self, status: u16, duration_us: u64) {
        self.requests_total.fetch_add(1, Ordering::Relaxed);
        self.request_duration_us_total
            .fetch_add(duration_us, Ordering::Relaxed);
        if (400..500).contains(&status) {
            self.requests_errors_4xx.fetch_add(1, Ordering::Relaxed);
        } else if status >= 500 {
            self.requests_errors_5xx.fetch_add(1, Ordering::Relaxed);
        }
        let ms = duration_us / 1000;
        if ms <= 5 {
            self.lat_le_5ms.fetch_add(1, Ordering::Relaxed);
        } else if ms <= 20 {
            self.lat_le_20ms.fetch_add(1, Ordering::Relaxed);
        } else if ms <= 50 {
            self.lat_le_50ms.fetch_add(1, Ordering::Relaxed);
        } else if ms <= 100 {
            self.lat_le_100ms.fetch_add(1, Ordering::Relaxed);
        } else if ms <= 500 {
            self.lat_le_500ms.fetch_add(1, Ordering::Relaxed);
        } else {
            self.lat_gt_500ms.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn render_prometheus(&self, db_pool_size: u32, db_pool_idle: usize) -> String {
        let total = self.requests_total.load(Ordering::Relaxed);
        let b5 = self.lat_le_5ms.load(Ordering::Relaxed);
        let b20 = b5 + self.lat_le_20ms.load(Ordering::Relaxed);
        let b50 = b20 + self.lat_le_50ms.load(Ordering::Relaxed);
        let b100 = b50 + self.lat_le_100ms.load(Ordering::Relaxed);
        let b500 = b100 + self.lat_le_500ms.load(Ordering::Relaxed);
        let dur_sec = self.request_duration_us_total.load(Ordering::Relaxed) as f64 / 1_000_000.0;
        let db_dur_sec =
            self.db_query_duration_us_total.load(Ordering::Relaxed) as f64 / 1_000_000.0;
        let bg_dur_sec =
            self.background_task_duration_us_total.load(Ordering::Relaxed) as f64 / 1_000_000.0;

        format!(
            "# HELP gdutnic_http_requests_total Total HTTP requests\n\
             # TYPE gdutnic_http_requests_total counter\n\
             gdutnic_http_requests_total {total}\n\
             # HELP gdutnic_http_errors_total HTTP 4xx and 5xx responses\n\
             # TYPE gdutnic_http_errors_total counter\n\
             gdutnic_http_errors_total{{class=\"4xx\"}} {e4}\n\
             gdutnic_http_errors_total{{class=\"5xx\"}} {e5}\n\
             # HELP gdutnic_http_in_flight_requests Current concurrent HTTP requests\n\
             # TYPE gdutnic_http_in_flight_requests gauge\n\
             gdutnic_http_in_flight_requests {inflight}\n\
             # HELP gdutnic_long_poll_connections Active attendance long-poll connections\n\
             # TYPE gdutnic_long_poll_connections gauge\n\
             gdutnic_long_poll_connections {lp}\n\
             # HELP gdutnic_http_request_duration_seconds HTTP request latency histogram\n\
             # TYPE gdutnic_http_request_duration_seconds histogram\n\
             gdutnic_http_request_duration_seconds_bucket{{le=\"0.005\"}} {b5}\n\
             gdutnic_http_request_duration_seconds_bucket{{le=\"0.02\"}} {b20}\n\
             gdutnic_http_request_duration_seconds_bucket{{le=\"0.05\"}} {b50}\n\
             gdutnic_http_request_duration_seconds_bucket{{le=\"0.1\"}} {b100}\n\
             gdutnic_http_request_duration_seconds_bucket{{le=\"0.5\"}} {b500}\n\
             gdutnic_http_request_duration_seconds_bucket{{le=\"+Inf\"}} {total}\n\
             gdutnic_http_request_duration_seconds_sum {dur_sec:.6}\n\
             gdutnic_http_request_duration_seconds_count {total}\n\
             # HELP gdutnic_db_pool_connections Database pool connections\n\
             # TYPE gdutnic_db_pool_connections gauge\n\
             gdutnic_db_pool_connections{{state=\"total\"}} {db_pool_size}\n\
             gdutnic_db_pool_connections{{state=\"idle\"}} {db_pool_idle}\n\
             # HELP gdutnic_db_queries_total Recorded DB queries\n\
             # TYPE gdutnic_db_queries_total counter\n\
             gdutnic_db_queries_total {dbq}\n\
             gdutnic_db_query_duration_seconds_sum {db_dur_sec:.6}\n\
             # HELP gdutnic_cache_requests_total Config/metadata cache hits and misses\n\
             # TYPE gdutnic_cache_requests_total counter\n\
             gdutnic_cache_requests_total{{result=\"hit\"}} {ch}\n\
             gdutnic_cache_requests_total{{result=\"miss\"}} {cm}\n\
             # HELP gdutnic_login_rate_limited_total Login rate-limit rejections\n\
             # TYPE gdutnic_login_rate_limited_total counter\n\
             gdutnic_login_rate_limited_total {rl}\n\
             # HELP gdutnic_background_tasks_total Background task executions\n\
             # TYPE gdutnic_background_tasks_total counter\n\
             gdutnic_background_tasks_total {bgt}\n\
             gdutnic_background_task_duration_seconds_sum {bg_dur_sec:.6}\n",
            e4 = self.requests_errors_4xx.load(Ordering::Relaxed),
            e5 = self.requests_errors_5xx.load(Ordering::Relaxed),
            inflight = self.in_flight_requests.load(Ordering::Relaxed),
            lp = self.long_poll_active.load(Ordering::Relaxed),
            dbq = self.db_queries_total.load(Ordering::Relaxed),
            ch = self.cache_hits_total.load(Ordering::Relaxed),
            cm = self.cache_misses_total.load(Ordering::Relaxed),
            rl = self.login_rate_limited_total.load(Ordering::Relaxed),
            bgt = self.background_task_runs_total.load(Ordering::Relaxed),
        )
    }
}
