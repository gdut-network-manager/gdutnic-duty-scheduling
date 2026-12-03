pub mod admin;
pub mod auth;
pub mod helpers;
pub mod keycloak;
pub mod opinions;
pub mod pages;
pub mod schedule;

use crate::state::AppState;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{delete, get, post, put};
use axum::Router;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;
use tower_http::services::ServeDir;

pub fn build_router(state: Arc<AppState>) -> Router {
    let static_web = ServeDir::new(&state.cfg.web_dir);
    let static_icon = ServeDir::new(&state.cfg.icon_dir);

    Router::new()
        // Probes & Observability
        .route("/healthz", get(auth::healthz))
        .route("/readyz", get(auth::readyz))
        .route("/metrics", get(auth::metrics_handler))
        // Favicon & Pages
        .route("/favicon.ico", get(pages::favicon))
        .route("/", get(pages::index_get).post(pages::member_login_form))
        .route("/auth/keycloak/bind", get(pages::keycloak_bind_page))
        .route(
            "/workspace/{role}/opinions",
            get(pages::workspace_opinions_redirect),
        )
        // Member Auth & Status
        .route("/api/member/status", get(auth::member_status))
        .route("/api/member/login", post(auth::member_login))
        .route("/api/member/logout", post(auth::member_logout))
        .route("/api/member/password", post(auth::member_change_password))
        // Admin Auth & Status
        .route("/api/admin/status", get(auth::admin_status))
        .route("/api/admin/register", post(auth::admin_register))
        .route("/api/admin/login", post(auth::admin_login))
        .route("/api/admin/logout", post(auth::admin_logout))
        .route("/api/admin/password", post(auth::admin_change_password))
        .route(
            "/api/admin/members/password",
            put(auth::admin_change_password),
        )
        .route("/api/admin/root-password", post(auth::admin_root_password))
        // Session Idle, Activity, Heartbeat & Attendance Live Long-Poll
        .route("/api/session/idle", get(auth::session_idle))
        .route("/api/session/activity", post(auth::session_activity))
        .route("/api/session/heartbeat", post(auth::session_heartbeat))
        .route("/api/attendance/live", get(auth::attendance_live))
        // Schedules & Check-in
        .route("/api/schedules", get(schedule::schedules_get))
        .route("/api/member/schedules", get(schedule::member_schedules_get))
        .route("/api/member/schedule-list", get(schedule::member_schedule_list))
        .route("/api/special-schedules", get(schedule::special_schedules_get))
        .route(
            "/api/schedules/{shift_id}/check-in",
            post(schedule::schedule_check_in),
        )
        .route(
            "/api/admin/schedules",
            post(schedule::schedule_create).delete(schedule::schedules_clear),
        )
        .route(
            "/api/admin/schedules/week",
            get(schedule::schedules_week_get).delete(schedule::schedules_week_clear),
        )
        .route(
            "/api/admin/schedules/{shift_id}",
            put(schedule::schedule_update).delete(schedule::schedule_delete),
        )
        .route(
            "/api/admin/special-schedules",
            post(schedule::special_schedule_create),
        )
        .route(
            "/api/admin/special-schedules/{shift_id}",
            put(schedule::special_schedule_update).delete(schedule::special_schedule_delete),
        )
        .route(
            "/api/admin/attendance-history",
            get(schedule::admin_attendance_history),
        )
        // Overview & Anomalies
        .route("/api/admin/overview", get(schedule::admin_overview))
        .route("/api/admin/anomalies", get(schedule::admin_anomalies))
        .route(
            "/api/admin/overview/attendance",
            put(schedule::admin_set_attendance),
        )
        // Weekly Roster
        .route(
            "/api/admin/weekly-roster",
            get(schedule::weekly_get).put(schedule::weekly_save),
        )
        .route(
            "/api/admin/weekly-roster/publish",
            post(schedule::weekly_publish),
        )
        // Field Duty
        .route(
            "/api/member/field-duty",
            get(schedule::member_field_get).post(schedule::member_field_register),
        )
        .route(
            "/api/member/field-duty/pending",
            get(schedule::member_field_pending),
        )
        .route(
            "/api/member/field-duty/pending/{username}",
            post(schedule::member_field_confirm).delete(schedule::member_field_reject),
        )
        .route(
            "/api/admin/field-duty",
            get(schedule::admin_field_get).put(schedule::admin_field_set),
        )
        .route(
            "/api/admin/field-duty/month",
            get(schedule::admin_field_month_get).delete(schedule::admin_field_month_clear),
        )
        // Swaps
        .route(
            "/api/admin/swaps",
            get(schedule::admin_swaps_list).post(schedule::admin_swap_create),
        )
        .route(
            "/api/admin/swaps/candidates",
            get(schedule::admin_swap_candidates),
        )
        .route(
            "/api/admin/swaps/{swap_id}",
            delete(schedule::admin_swap_delete),
        )
        // Members & Student IDs
        .route(
            "/api/admin/members",
            get(admin::admin_members_list)
                .post(admin::admin_member_add)
                .patch(admin::admin_member_update)
                .delete(admin::admin_member_delete),
        )
        .route(
            "/api/admin/members/permissions",
            put(admin::admin_member_permissions),
        )
        .route(
            "/api/admin/members/student-id",
            put(admin::admin_member_student_id),
        )
        .route("/api/admin/members/sso", delete(admin::admin_member_sso_unlink))
        .route(
            "/api/admin/members/provision",
            post(admin::admin_members_provision),
        )
        .route(
            "/api/admin/members/cleanup",
            post(admin::admin_members_cleanup),
        )
        .route(
            "/api/admin/members/student-ids/export",
            get(admin::export_student_ids),
        )
        .route(
            "/api/admin/members/student-ids/import",
            post(admin::import_student_ids),
        )
        .route(
            "/api/admin/members/student-ids/replace",
            post(admin::replace_student_ids),
        )
        // Permission Groups
        .route(
            "/api/admin/permission-groups",
            get(admin::permission_groups_list).post(admin::permission_group_create),
        )
        .route(
            "/api/admin/permission-groups/{group_id}",
            put(admin::permission_group_update).delete(admin::permission_group_delete),
        )
        // Settings, Rules, Clock, Network, SMTP, SSO, Push, Logs, Data Admin, About
        .route(
            "/api/admin/rules",
            get(admin::admin_rules_get).put(admin::admin_rules_save),
        )
        .route(
            "/api/admin/clock",
            get(admin::admin_clock_get).put(admin::admin_clock_save),
        )
        .route("/api/network-access", get(admin::network_access_status))
        .route(
            "/api/admin/checkin-access",
            get(admin::admin_checkin_access_get).put(admin::admin_checkin_access_save),
        )
        .route(
            "/api/admin/session-timeout",
            get(admin::admin_session_timeout_get).put(admin::admin_session_timeout_save),
        )
        .route(
            "/api/admin/smtp",
            get(admin::admin_smtp_get).post(admin::admin_smtp_save),
        )
        .route("/api/admin/smtp/test", post(admin::admin_smtp_test))
        .route(
            "/api/admin/sso",
            get(admin::admin_sso_get).put(admin::admin_sso_save),
        )
        .route("/api/admin/sso/test", post(admin::admin_sso_test))
        .route(
            "/api/admin/push",
            get(admin::admin_push_get).put(admin::admin_push_save),
        )
        .route(
            "/api/admin/push/preview",
            get(admin::admin_push_preview).post(admin::admin_push_preview),
        )
        .route("/api/admin/logs", get(admin::admin_logs))
        .route("/api/admin/data/tables", get(admin::admin_data_tables))
        .route(
            "/api/admin/data/tables/{name}",
            get(admin::admin_data_preview)
                .put(admin::admin_data_update)
                .delete(admin::admin_data_delete),
        )
        .route(
            "/api/admin/data/tables/{name}/delete-many",
            post(admin::admin_data_delete_many),
        )
        .route(
            "/api/admin/data/tables/{name}/delete-page",
            post(admin::admin_data_delete_page),
        )
        .route("/api/admin/about", get(admin::admin_about))
        // Legacy Admin Users
        .route(
            "/api/admin/users",
            get(admin::admin_users_list)
                .post(admin::admin_users_add)
                .patch(admin::admin_users_update)
                .delete(admin::admin_users_delete),
        )
        // Keycloak OIDC
        .route("/api/auth/keycloak/status", get(keycloak::kc_status))
        .route("/api/auth/keycloak/start", get(keycloak::kc_start))
        .route("/api/auth/keycloak/callback", get(keycloak::kc_callback))
        .route("/api/auth/keycloak/binding", get(keycloak::kc_binding))
        .route("/api/auth/keycloak/verify", post(keycloak::kc_verify))
        .route("/api/auth/keycloak/confirm", post(keycloak::kc_confirm))
        // Opinions (32 MiB multipart body limit for up to 6 × 5 MiB screenshots)
        .route("/api/{role}/opinions", get(opinions::opinions_list))
        .route(
            "/api/{role}/opinions/images/{ident}",
            get(opinions::opinion_image),
        )
        .route(
            "/api/{role}/opinions/{ident}",
            put(opinions::opinion_submit)
                .delete(opinions::opinion_delete)
                .layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        // Static assets
        .nest_service("/static", static_web)
        .nest_service("/icon", static_icon)
        // Dynamic 8-char admin slug (must be registered last!)
        .route("/{slug}", get(pages::admin_page_get).post(pages::admin_login_form))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security_and_telemetry_middleware,
        ))
        .with_state(state)
}

async fn security_and_telemetry_middleware(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    let t0 = Instant::now();
    state
        .metrics
        .in_flight_requests
        .fetch_add(1, Ordering::Relaxed);
    let path = req.uri().path().to_string();

    let mut resp = next.run(req).await;

    let status = resp.status();
    state
        .metrics
        .in_flight_requests
        .fetch_sub(1, Ordering::Relaxed);
    state
        .metrics
        .record_request(status.as_u16(), t0.elapsed().as_micros() as u64);

    let h = resp.headers_mut();
    h.entry("permissions-policy").or_insert(HeaderValue::from_static("geolocation=()"));
    h.insert(
        http::header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        http::header::X_FRAME_OPTIONS,
        HeaderValue::from_static("SAMEORIGIN"),
    );
    h.insert(
        http::header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    if path.starts_with("/static/") || path.starts_with("/icon/") {
        if status == StatusCode::OK {
            h.insert(
                http::header::CACHE_CONTROL,
                HeaderValue::from_static("no-store, no-cache, must-revalidate, max-age=0"),
            );
        }
    }
    resp
}
