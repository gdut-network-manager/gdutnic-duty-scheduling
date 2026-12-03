use crate::auth::session;
use crate::services::{operation_log, opinions, push_reports, schedule, swaps};
use crate::state::AppState;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Spawn all background maintenance workers with clean shutdown via `shutdown_rx`.
/// Uses MySQL advisory locks (`GET_LOCK(name, 0)`) so multi-Pod deployments never
/// double-send push emails or contend on cleanup tasks.
pub fn spawn_background_tasks(state: Arc<AppState>, mut shutdown_rx: watch::Receiver<bool>) {
    // 1. Attendance absence finalizer + multi-Pod revision sync (every 30s)
    {
        let st = state.clone();
        let mut rx = shutdown_rx.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        let t0 = Instant::now();
                        if st.db.try_advisory_lock("gdutnic_bg_absences").await {
                            let rules = st.duty_settings.load();
                            let clock = st.system_clock.load();
                            if let Ok(updated) = schedule::finalize_absences(&st.db, &rules, &clock).await {
                                if updated > 0 {
                                    st.publish_attendance().await;
                                }
                            }
                            st.db.release_advisory_lock("gdutnic_bg_absences").await;
                        }
                        // Also sync attendance revision from DB in case another Pod published
                        if let Ok(Some(raw)) = st.db.get_setting("attendance_revision").await {
                            if let Ok(db_rev) = raw.trim().parse::<i64>() {
                                if db_rev > st.current_attendance_revision() {
                                    let _ = st.attendance_tx.send(db_rev);
                                }
                            }
                        }
                        record_bg_metric(&st, t0);
                    }
                    _ = rx.changed() => break,
                }
            }
        });
    }

    // 2. Unresponsive & expired session reaper (every 15s)
    {
        let st = state.clone();
        let mut rx = shutdown_rx.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(15));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        let t0 = Instant::now();
                        if st.db.try_advisory_lock("gdutnic_bg_sessions").await {
                            let idle = st.session_idle.load();
                            let _ = session::reap_unresponsive(&st.db, &idle).await;
                            st.db.release_advisory_lock("gdutnic_bg_sessions").await;
                        }
                        record_bg_metric(&st, t0);
                    }
                    _ = rx.changed() => break,
                }
            }
        });
    }

    // 3. Scheduled email push reports (every 30s, single-leader via MySQL advisory lock)
    {
        let st = state.clone();
        let mut rx = shutdown_rx.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        let t0 = Instant::now();
                        if st.db.try_advisory_lock("gdutnic_bg_push").await {
                            let rules = st.duty_settings.load();
                            let clock = st.system_clock.load();
                            let _ = push_reports::run_due_deliveries(&st.db, &rules, &clock).await;
                            st.db.release_advisory_lock("gdutnic_bg_push").await;
                        }
                        record_bg_metric(&st, t0);
                    }
                    _ = rx.changed() => break,
                }
            }
        });
    }

    // 4. Log rotation, operation_log prune, expired swaps & orphan opinion attachments (every 300s)
    {
        let st = state;
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(300));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        let t0 = Instant::now();
                        if st.db.try_advisory_lock("gdutnic_bg_rotation").await {
                            let _ = operation_log::prune(&st.db).await;
                            let today = st.system_clock.load().today_str();
                            let _ = swaps::cleanup_expired_swaps(&st.db, &today).await;
                            let _ = opinions::cleanup_orphan_attachments(&st.cfg, &st.db, &st.http_client).await;
                            st.db.release_advisory_lock("gdutnic_bg_rotation").await;
                        }
                        record_bg_metric(&st, t0);
                    }
                    _ = shutdown_rx.changed() => break,
                }
            }
        });
    }
}

fn record_bg_metric(state: &AppState, t0: Instant) {
    state
        .metrics
        .background_task_runs_total
        .fetch_add(1, Ordering::Relaxed);
    state
        .metrics
        .background_task_duration_us_total
        .fetch_add(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
}
