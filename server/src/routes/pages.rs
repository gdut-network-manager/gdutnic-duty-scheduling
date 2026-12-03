use crate::auth::random_hex;
use crate::auth::session;
use crate::error::{AppError, AppResult};
use crate::permissions;
use crate::routes::helpers::{
    attach_admin_cookie, attach_session_cookie, get_client_ip, load_session_map, resolve_admin,
    resolve_member,
};
use crate::services::{admin_store, member_store, operation_log};
use crate::state::AppState;
use axum::extract::{ConnectInfo, Form, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use serde::Deserialize;
use serde_json::json;
use std::net::SocketAddr;
use std::sync::Arc;

fn render_member_login(state: &AppState, csrf: &str, error_msg: &str) -> String {
    let err_html = if error_msg.is_empty() {
        String::new()
    } else {
        format!("<div class=\"error-msg\">{error_msg}</div>")
    };
    state
        .templates
        .member_login_html
        .replace("$login_action", "/")
        .replace("$login_csrf", csrf)
        .replace("$login_error", &err_html)
}

fn render_admin_login(
    state: &AppState,
    slug: &str,
    registering: bool,
    csrf: &str,
    error_msg: &str,
) -> String {
    let err_html = if error_msg.is_empty() {
        String::new()
    } else {
        format!("<div class=\"error-msg\">{error_msg}</div>")
    };
    let (title, hint, ph, req_attr, submit) = if registering {
        (
            "初始化原始管理员",
            "首次进入请设置原始管理员名称（留空默认「原始管理员」）与密码",
            "原始管理员（可选）",
            "",
            "创建并登录",
        )
    } else {
        ("管理员登录", "请输入管理员账号与密码", "用户名或编号", "required", "登录")
    };
    state
        .templates
        .admin_login_html
        .replace("$auth_title", title)
        .replace("$auth_hint", hint)
        .replace("$registering", if registering { "true" } else { "false" })
        .replace("$login_action", &format!("/{slug}"))
        .replace("$login_csrf", csrf)
        .replace("$username_placeholder", ph)
        .replace("$username_required", req_attr)
        .replace("$login_error", &err_html)
        .replace("$auth_submit", submit)
}

pub async fn index_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Response> {
    if !admin_store::has_any_admin(&state.db, &state.root_admin).await? {
        let slug = state.admin_path.load();
        return Ok(Redirect::temporary(&format!("/{slug}")).into_response());
    }
    if let Some(member) = resolve_member(&state, &headers).await? {
        return Ok(workspace(&state.templates.index_html, member.permissions.contains("duty")));
    }
    let mut sess = load_session_map(&state, &headers);
    let csrf = random_hex(16);
    sess.insert("login_csrf_member".into(), json!(csrf));
    let html = render_member_login(&state, &csrf, "");
    let mut resp = Html(html).into_response();
    attach_session_cookie(&state, resp.headers_mut(), &sess);
    Ok(resp)
}

#[derive(Deserialize)]
pub struct LoginFormBody {
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub login_csrf: String,
}

pub async fn member_login_form(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    peer: ConnectInfo<SocketAddr>,
    Form(form): Form<LoginFormBody>,
) -> AppResult<Response> {
    let mut sess = load_session_map(&state, &headers);
    let expected = sess
        .get("login_csrf_member")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if expected.is_empty() || form.login_csrf != expected {
        let new_csrf = random_hex(16);
        sess.insert("login_csrf_member".into(), json!(new_csrf));
        let mut resp = (
            StatusCode::FORBIDDEN,
            Html(render_member_login(&state, &new_csrf, "页面已过期，请重试")),
        )
            .into_response();
        attach_session_cookie(&state, resp.headers_mut(), &sess);
        return Ok(resp);
    }

    let verified = member_store::verify_member_login(
        &state.db,
        &state.pbkdf2_semaphore,
        form.username.trim(),
        &form.password,
    )
    .await?;
    match verified {
        Some((canon, ver)) => {
            let idle = state.session_idle.load();
            let sid = session::create_session(&state.db, &idle, "member", &canon, "").await?;
            let ip = get_client_ip(&state, &headers, peer);
            let _ = operation_log::record(&state.db, &canon, "member", "登录成员端", &ip).await;
            sess.insert("member_username".into(), json!(canon));
            sess.insert("member_version".into(), json!(ver));
            sess.insert("member_sid".into(), json!(sid));
            let mut resp = (StatusCode::SEE_OTHER, [(http::header::LOCATION, "/")]).into_response();
            attach_session_cookie(&state, resp.headers_mut(), &sess);
            Ok(resp)
        }
        None => {
            let new_csrf = random_hex(16);
            sess.insert("login_csrf_member".into(), json!(new_csrf));
            let mut resp = (
                StatusCode::UNAUTHORIZED,
                Html(render_member_login(&state, &new_csrf, "姓名或密码不正确")),
            )
                .into_response();
            attach_session_cookie(&state, resp.headers_mut(), &sess);
            Ok(resp)
        }
    }
}

fn workspace(html: &str, allow_location: bool) -> Response {
    let mut response = Html(html.to_owned()).into_response();
    if allow_location {
        response.headers_mut().insert("permissions-policy", axum::http::HeaderValue::from_static("geolocation=(self)"));
    }
    response.headers_mut().insert("cache-control", axum::http::HeaderValue::from_static("private, no-store"));
    response
}

pub async fn admin_page_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(slug): Path<String>,
) -> AppResult<Response> {
    let expected = state.admin_path.load();
    if slug != expected.as_str() {
        return Err(AppError::not_found("Not Found"));
    }
    if let Some(admin) = resolve_admin(&state, &headers).await? {
        return Ok(workspace(&state.templates.admin_html, admin.is_root || admin.permissions.contains("checkin_manage")));
    }
    let registering = !admin_store::has_any_admin(&state.db, &state.root_admin).await?;
    let mut sess = load_session_map(&state, &headers);
    let csrf = random_hex(16);
    sess.insert("login_csrf_admin".into(), json!(csrf));
    sess.insert("admin_gate".into(), json!(true));
    let html = render_admin_login(&state, &slug, registering, &csrf, "");
    let mut resp = Html(html).into_response();
    attach_session_cookie(&state, resp.headers_mut(), &sess);
    Ok(resp)
}

pub async fn admin_login_form(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    peer: ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    Form(form): Form<LoginFormBody>,
) -> AppResult<Response> {
    let expected_slug = state.admin_path.load();
    if slug != expected_slug.as_str() {
        return Err(AppError::not_found("Not Found"));
    }
    let registering = !admin_store::has_any_admin(&state.db, &state.root_admin).await?;
    let mut sess = load_session_map(&state, &headers);
    let expected_csrf = sess
        .get("login_csrf_admin")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if expected_csrf.is_empty() || form.login_csrf != expected_csrf {
        let new_csrf = random_hex(16);
        sess.insert("login_csrf_admin".into(), json!(new_csrf));
        let mut resp = (
            StatusCode::FORBIDDEN,
            Html(render_admin_login(
                &state,
                &slug,
                registering,
                &new_csrf,
                "页面已过期，请重试",
            )),
        )
            .into_response();
        attach_session_cookie(&state, resp.headers_mut(), &sess);
        return Ok(resp);
    }

    let ip = get_client_ip(&state, &headers, peer);
    let idle = state.session_idle.load();

    if registering {
        match state
            .root_admin
            .create_if_missing(&form.password, Some(&form.username))
        {
            Ok(data) => {
                let ver = crate::auth::session_version(&data.password);
                let sid =
                    session::create_session(&state.db, &idle, "admin", &data.username, "").await?;
                let _ = operation_log::record(&state.db, &data.username, "admin", "初始化原始管理员", &ip).await;
                sess.insert("admin_ok".into(), json!(true));
                sess.insert("admin_username".into(), json!(data.username));
                sess.insert("admin_version".into(), json!(ver));
                sess.insert("admin_sid".into(), json!(sid));
                let mut resp = (
                    StatusCode::SEE_OTHER,
                    [(http::header::LOCATION, format!("/{slug}"))],
                )
                    .into_response();
                attach_session_cookie(&state, resp.headers_mut(), &sess);
                attach_admin_cookie(&state, resp.headers_mut(), &data.username, &ver, &sid);
                return Ok(resp);
            }
            Err(e) => {
                let new_csrf = random_hex(16);
                sess.insert("login_csrf_admin".into(), json!(new_csrf));
                let mut resp = (
                    StatusCode::BAD_REQUEST,
                    Html(render_admin_login(
                        &state,
                        &slug,
                        true,
                        &new_csrf,
                        &e.to_string(),
                    )),
                )
                    .into_response();
                attach_session_cookie(&state, resp.headers_mut(), &sess);
                return Ok(resp);
            }
        }
    }

    let uname = form.username.trim();
    let auth_res = if state.root_admin.is_root(uname) {
        state.root_admin.verify(uname, &form.password)
    } else if let Some((canon, ver)) = member_store::verify_member_login(
        &state.db,
        &state.pbkdf2_semaphore,
        uname,
        &form.password,
    )
    .await?
    {
        let perms = permissions::permissions_of(&state.db, &state.root_admin, &canon).await?;
        if permissions::has_admin_access(&perms) {
            Some((canon, ver))
        } else {
            None
        }
    } else {
        None
    };

    match auth_res {
        Some((canon, ver)) => {
            let sid = session::create_session(&state.db, &idle, "admin", &canon, "").await?;
            let _ = operation_log::record(&state.db, &canon, "admin", "登录管理端", &ip).await;
            sess.insert("admin_ok".into(), json!(true));
            sess.insert("admin_username".into(), json!(canon));
            sess.insert("admin_version".into(), json!(ver));
            sess.insert("admin_sid".into(), json!(sid));
            let mut resp = (
                StatusCode::SEE_OTHER,
                [(http::header::LOCATION, format!("/{slug}"))],
            )
                .into_response();
            attach_session_cookie(&state, resp.headers_mut(), &sess);
            attach_admin_cookie(&state, resp.headers_mut(), &canon, &ver, &sid);
            Ok(resp)
        }
        None => {
            let new_csrf = random_hex(16);
            sess.insert("login_csrf_admin".into(), json!(new_csrf));
            let mut resp = (
                StatusCode::UNAUTHORIZED,
                Html(render_admin_login(
                    &state,
                    &slug,
                    false,
                    &new_csrf,
                    "姓名或密码不正确",
                )),
            )
                .into_response();
            attach_session_cookie(&state, resp.headers_mut(), &sess);
            Ok(resp)
        }
    }
}

pub async fn keycloak_bind_page(State(state): State<Arc<AppState>>) -> Html<String> {
    Html(state.templates.keycloak_bind_html.clone())
}

pub async fn workspace_opinions_redirect(
    State(state): State<Arc<AppState>>,
    Path(role): Path<String>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let suffix = match q.get("record").map(String::as_str).filter(|s| !s.is_empty()) {
        Some(rec) => format!("?view=opinions&record={rec}"),
        None => "?view=opinions".to_string(),
    };
    if role == "admin" {
        let slug = state.admin_path.load();
        (StatusCode::FOUND, [(http::header::LOCATION, format!("/{slug}{suffix}"))]).into_response()
    } else {
        (StatusCode::FOUND, [(http::header::LOCATION, format!("/{suffix}"))]).into_response()
    }
}

pub async fn favicon(State(state): State<Arc<AppState>>) -> Response {
    let path = state.cfg.icon_dir.join("gdutnic.png");
    match tokio::fs::read(&path).await {
        Ok(bytes) => (
            StatusCode::OK,
            [(http::header::CONTENT_TYPE, "image/png")],
            bytes,
        )
            .into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}
