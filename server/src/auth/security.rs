use crate::config::AppConfig;
use crate::error::{AppError, AppResult};
use dashmap::DashMap;
use http::HeaderMap;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

const MAX_LIMITER_KEYS: usize = 4096;

/// Bounded, lock-sharded sliding-window rate limiter matching Python's `AttemptLimiter`.
pub struct AttemptLimiter {
    limit: usize,
    window: Duration,
    entries: DashMap<String, VecDeque<Instant>>,
}

impl AttemptLimiter {
    pub fn new(limit: usize, window_secs: u64) -> Self {
        Self {
            limit,
            window: Duration::from_secs(window_secs),
            entries: DashMap::new(),
        }
    }

    pub fn is_limited(&self, key: &str) -> bool {
        let now = Instant::now();
        if let Some(mut entry) = self.entries.get_mut(key) {
            prune(&mut entry, now, self.window);
            entry.len() >= self.limit
        } else {
            false
        }
    }

    pub fn record_failure(&self, key: &str) -> bool {
        let now = Instant::now();
        if self.entries.len() >= MAX_LIMITER_KEYS && !self.entries.contains_key(key) {
            self.evict_stale(now);
        }
        let mut entry = self.entries.entry(key.to_string()).or_default();
        prune(&mut entry, now, self.window);
        entry.push_back(now);
        entry.len() >= self.limit
    }

    pub fn reset(&self, key: &str) {
        self.entries.remove(key);
    }

    fn evict_stale(&self, now: Instant) {
        self.entries.retain(|_, v| {
            prune(v, now, self.window);
            !v.is_empty()
        });
        if self.entries.len() >= MAX_LIMITER_KEYS {
            if let Some(first_key) = self.entries.iter().next().map(|e| e.key().clone()) {
                self.entries.remove(&first_key);
            }
        }
    }
}

fn prune(q: &mut VecDeque<Instant>, now: Instant, window: Duration) {
    while let Some(&front) = q.front() {
        if now.duration_since(front) > window {
            q.pop_front();
        } else {
            break;
        }
    }
}

pub fn hash_rate_key(prefix: &str, raw: &str) -> String {
    let mut h = Sha256::new();
    h.update(raw.as_bytes());
    format!("{prefix}:{}", hex::encode(h.finalize()))
}

/// Extract real client IP respecting `LOGIN_TRUSTED_PROXIES` and `CLIENT_IP_HEADER`.
/// Matches Python's `security.client_ip` semantics exactly:
/// - If peer IP is NOT in `trusted_proxies`, always returns peer IP (ignoring spoofed headers).
/// - If peer IP IS in `trusted_proxies`, reads `CLIENT_IP_HEADER` (must be single valid IP; else `"unknown"`).
pub fn client_ip(cfg: &AppConfig, headers: &HeaderMap, peer: Option<SocketAddr>) -> String {
    let peer_ip = match peer {
        Some(addr) => addr.ip(),
        None => return "unknown".to_string(),
    };
    let is_trusted = cfg.trusted_proxies.iter().any(|net| net.contains(&peer_ip));
    if !is_trusted {
        return peer_ip.to_string();
    }
    let raw = headers
        .get(&cfg.client_ip_header)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    if raw.is_empty() || raw.contains(',') {
        return "unknown".to_string();
    }
    match raw.parse::<IpAddr>() {
        Ok(ip) => ip.to_string(),
        Err(_) => "unknown".to_string(),
    }
}

/// Verify same-origin & Sec-Fetch-Site for browser JSON login requests.
pub fn check_browser_origin(
    cfg: &AppConfig,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
) -> AppResult<()> {
    if let Some(sfs) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        let sfs = sfs.trim().to_lowercase();
        if !sfs.is_empty() && sfs != "same-origin" && sfs != "none" {
            return Err(AppError::forbidden("请求来源不被允许"));
        }
    }
    if let Some(origin) = headers.get(http::header::ORIGIN).and_then(|v| v.to_str().ok()) {
        let origin = origin.trim().trim_end_matches('/');
        if !origin.is_empty() && !origin_matches(cfg, headers, peer, origin) {
            return Err(AppError::forbidden("请求来源不被允许"));
        }
    }
    Ok(())
}

fn origin_matches(
    cfg: &AppConfig,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    origin: &str,
) -> bool {
    if let Some(pub_url) = &cfg.public_base_url {
        if let Ok(u) = url::Url::parse(pub_url) {
            let expected = u.origin().ascii_serialization();
            if origin.eq_ignore_ascii_case(&expected) {
                return true;
            }
        }
    }
    let host = headers
        .get(http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    if host.is_empty() {
        return false;
    }
    let is_trusted = peer
        .map(|a| cfg.trusted_proxies.iter().any(|net| net.contains(&a.ip())))
        .unwrap_or(false);
    let proto = if is_trusted {
        headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(',').next().unwrap_or("http").trim().to_lowercase())
            .filter(|p| p == "http" || p == "https")
            .unwrap_or_else(|| if cfg.session_https_only { "https" } else { "http" }.to_string())
    } else if cfg.session_https_only {
        "https".to_string()
    } else {
        "http".to_string()
    };

    let expected_proto = format!("{proto}://{host}");
    if origin.eq_ignore_ascii_case(&expected_proto) {
        return true;
    }
    // Allow https origin when TLS is offloaded upstream
    if proto == "http" && origin.eq_ignore_ascii_case(&format!("https://{host}")) {
        return true;
    }
    false
}
