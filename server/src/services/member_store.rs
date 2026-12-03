use crate::auth::{
    hash_password, root_admin::RootAdminStore, session, session_version, verify_password,
    DUMMY_HASH, INITIAL_PASSWORD,
};
use crate::db::{DbPool, DbRow};
use crate::error::{AppError, AppResult};
use crate::permissions::{self, DEFAULT_GROUP};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use tokio::sync::Semaphore;

pub const MAX_CSV_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_CSV_ROWS: usize = 10_000;

#[derive(Debug, Clone)]
pub struct AccountRow {
    pub username: String,
    pub password: String,
    pub student_id: String,
    pub active: bool,
    pub group_id: String,
    pub sso_id: String,
    pub sso_auto_link_blocked: bool,
}

impl AccountRow {
    fn from_db(r: DbRow) -> Self {
        Self {
            username: r.get_str("username"),
            password: r.get_str("password"),
            student_id: r.get_str("student_id"),
            active: r.get_bool("active"),
            group_id: r.get_str("group_id"),
            sso_id: r.get_str("sso_id"),
            sso_auto_link_blocked: r.get_bool("sso_auto_link_blocked"),
        }
    }
}

/// Resolve a login identifier (canonical username OR unique student_id alias).
/// Returns Err if ambiguous; Ok(None) if not found.
pub async fn resolve_login_account(db: &DbPool, ident: &str) -> AppResult<Option<AccountRow>> {
    let trimmed = ident.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let rows = db
        .fetch_all(
            "SELECT username, password, student_id, active, group_id, sso_id, sso_auto_link_blocked \
             FROM member_accounts WHERE username=? OR (student_id<>'' AND student_id=?)",
            &[trimmed.into(), trimmed.into()],
        )
        .await?;
    if rows.is_empty() {
        return Ok(None);
    }
    if rows.len() == 1 {
        return Ok(Some(AccountRow::from_db(rows.into_iter().next().unwrap())));
    }
    // Ambiguous alias: refuse login (matches test_student_id.py invariant)
    Ok(None)
}

/// Constant-time PBKDF2 authentication offloaded to blocking pool with bounded semaphore.
/// Always runs PBKDF2 even if account is missing or inactive (prevents timing/enumeration).
pub async fn verify_member_login(
    db: &DbPool,
    sem: &Semaphore,
    ident: &str,
    password: &str,
) -> AppResult<Option<(String, String)>> {
    let permit = sem.try_acquire().map_err(|_| {
        AppError::ServiceUnavailable("当前登录请求过多，请稍后重试".to_string(), Some(1))
    })?;
    let account = resolve_login_account(db, ident).await?;
    let (stored_hash, is_valid_account, canonical_user) = match &account {
        Some(acc) if acc.active => (acc.password.clone(), true, acc.username.clone()),
        Some(acc) => (acc.password.clone(), false, acc.username.clone()),
        None => (DUMMY_HASH.to_string(), false, String::new()),
    };
    let pw = password.to_string();
    let ok = tokio::task::spawn_blocking(move || verify_password(&pw, &stored_hash))
        .await
        .unwrap_or(false);
    drop(permit);

    if ok && is_valid_account {
        let ver = session_version(&account.unwrap().password);
        Ok(Some((canonical_user, ver)))
    } else {
        Ok(None)
    }
}

pub async fn session_valid(
    db: &DbPool,
    root_admin: &RootAdminStore,
    username: &str,
    version: &str,
) -> AppResult<bool> {
    if username.is_empty() || version.is_empty() {
        return Ok(false);
    }
    if root_admin.is_root(username) {
        return Ok(root_admin.version().as_deref() == Some(version));
    }
    let row = db
        .fetch_optional(
            "SELECT password, active FROM member_accounts WHERE username=?",
            &[username.into()],
        )
        .await?;
    let Some(r) = row else {
        return Ok(false);
    };
    if !r.get_bool("active") {
        return Ok(false);
    }
    Ok(session_version(&r.get_str("password")) == version)
}

pub async fn list_accounts(db: &DbPool, root_admin: &RootAdminStore) -> AppResult<Vec<Value>> {
    let root_name = root_admin.username();
    let rows = db
        .fetch_all(
            "SELECT m.username, m.student_id, m.active, m.group_id, m.sso_id, m.sso_auto_link_blocked, \
             g.name AS group_name, g.permissions AS group_perms, \
             k.subject AS sso_subject, k.linked_at AS sso_linked_at \
             FROM member_accounts m \
             LEFT JOIN permission_groups g ON g.id = CASE WHEN m.group_id='' THEN 'member' ELSE m.group_id END \
             LEFT JOIN keycloak_links k ON k.username = m.username \
             ORDER BY m.username",
            &[],
        )
        .await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let username = r.get_str("username");
        if username == root_name {
            continue;
        }
        let gid = {
            let g = r.get_str("group_id");
            if g.is_empty() {
                DEFAULT_GROUP.to_string()
            } else {
                g
            }
        };
        let perms = permissions::expand_derived(permissions::decode_perms(&r.get_str("group_perms")));
        let mut perm_list: Vec<String> = perms.iter().cloned().collect();
        perm_list.sort();
        let is_admin = permissions::has_admin_access(&perms);
        let sso_linked = r.get_opt_str("sso_subject").map(|s| !s.is_empty()).unwrap_or(false);
        out.push(json!({
            "username": username,
            "student_id": r.get_str("student_id"),
            "active": r.get_bool("active"),
            "group_id": gid,
            "group_name": r.get_opt_str("group_name").unwrap_or_else(|| "会员".to_string()),
            "permissions": perm_list,
            "is_admin": is_admin,
            "root": false,
            "sso_id": r.get_str("sso_id"),
            "sso_bound": sso_linked,
            "sso_linked": sso_linked,
            "sso_linked_at": r.get_str("sso_linked_at"),
            "sso_auto_link_blocked": r.get_bool("sso_auto_link_blocked"),
        }));
    }
    Ok(out)
}

pub fn validate_student_id(val: &Value) -> AppResult<String> {
    if val.is_null() {
        return Ok(String::new());
    }
    let s = val
        .as_str()
        .ok_or_else(|| AppError::bad_request("编号必须为字符串"))?
        .trim();
    if s.chars().count() > 64 {
        return Err(AppError::bad_request("编号最多 64 个字"));
    }
    if s.chars().any(|c| (c as u32) < 32) {
        return Err(AppError::bad_request("编号不能包含控制字符"));
    }
    Ok(s.to_string())
}

pub async fn check_student_id_available(
    db: &DbPool,
    root_admin: &RootAdminStore,
    student_id: &str,
    for_username: Option<&str>,
) -> AppResult<()> {
    if student_id.is_empty() {
        return Ok(());
    }
    if student_id == "原始管理员" || root_admin.is_root(student_id) {
        return Err(AppError::bad_request("编号不能与原始管理员重名"));
    }
    let user_hit = db
        .fetch_optional(
            "SELECT username FROM member_accounts WHERE username=?",
            &[student_id.into()],
        )
        .await?;
    if let Some(r) = user_hit {
        if for_username != Some(r.get_str("username").as_str()) {
            return Err(AppError::bad_request("编号不能与其他成员用户名相同"));
        }
    }
    let sid_hit = db
        .fetch_optional(
            "SELECT username FROM member_accounts WHERE student_id=?",
            &[student_id.into()],
        )
        .await?;
    if let Some(r) = sid_hit {
        if for_username != Some(r.get_str("username").as_str()) {
            return Err(AppError::bad_request("该编号已被其他成员使用"));
        }
    }
    Ok(())
}

pub async fn create_member(
    db: &DbPool,
    root_admin: &RootAdminStore,
    username: &str,
    password: Option<&str>,
    student_id: &str,
    group_id: Option<&str>,
) -> AppResult<()> {
    let clean = username.trim();
    if clean.is_empty() || clean.chars().count() > 64 {
        return Err(AppError::bad_request("用户名需为 1–64 个字"));
    }
    if clean == "原始管理员" || root_admin.is_root(clean) {
        return Err(AppError::bad_request("不能使用保留的管理员名称"));
    }
    let dup = db
        .fetch_optional(
            "SELECT username FROM member_accounts WHERE username=? OR (student_id<>'' AND student_id=?)",
            &[clean.into(), clean.into()],
        )
        .await?;
    if dup.is_some() {
        return Err(AppError::bad_request("账号已存在或与现有编号冲突"));
    }
    check_student_id_available(db, root_admin, student_id, Some(clean)).await?;

    let gid = group_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_GROUP);
    let pw = password
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(INITIAL_PASSWORD)
        .to_string();
    let hashed = tokio::task::spawn_blocking(move || hash_password(&pw, None))
        .await
        .map_err(|e| AppError::internal(e.to_string()))?;

    db.execute(
        "INSERT INTO member_accounts(username, password, student_id, active, permissions, group_id) VALUES(?, ?, ?, 1, '', ?)",
        &[clean.into(), hashed.into(), student_id.into(), gid.into()],
    )
    .await?;
    Ok(())
}

pub async fn create_missing_members(
    db: &DbPool,
    root_admin: &RootAdminStore,
    names: &[String],
) -> AppResult<Vec<String>> {
    let existing_rows = db
        .fetch_all("SELECT username, student_id FROM member_accounts", &[])
        .await?;
    let mut existing: HashSet<String> = HashSet::new();
    for r in existing_rows {
        existing.insert(r.get_str("username"));
        let sid = r.get_str("student_id");
        if !sid.is_empty() {
            existing.insert(sid);
        }
    }
    let root_name = root_admin.username();
    let mut to_create = Vec::new();
    let mut seen = HashSet::new();
    for raw in names {
        let clean = raw.trim();
        if clean.is_empty()
            || clean == root_name
            || clean == "原始管理员"
            || existing.contains(clean)
            || !seen.insert(clean.to_string())
        {
            continue;
        }
        to_create.push(clean.to_string());
    }
    if to_create.is_empty() {
        return Ok(Vec::new());
    }
    // Hash all passwords in blocking pool BEFORE acquiring any DB connection!
    let count = to_create.len();
    let hashes: Vec<String> = tokio::task::spawn_blocking(move || {
        (0..count)
            .map(|_| hash_password(INITIAL_PASSWORD, None))
            .collect()
    })
    .await
    .map_err(|e| AppError::internal(e.to_string()))?;

    let mut created = Vec::new();
    for (name, h) in to_create.into_iter().zip(hashes.into_iter()) {
        let sql = if db.is_mysql() {
            "INSERT INTO member_accounts(username, password, student_id, active, permissions, group_id) VALUES(?, ?, '', 1, '', ?) ON DUPLICATE KEY UPDATE username=username"
        } else {
            "INSERT INTO member_accounts(username, password, student_id, active, permissions, group_id) VALUES(?, ?, '', 1, '', ?) ON CONFLICT(username) DO NOTHING"
        };
        let (aff, _) = db
            .execute(sql, &[name.clone().into(), h.into(), DEFAULT_GROUP.into()])
            .await?;
        if aff > 0 {
            created.push(name);
        }
    }
    Ok(created)
}

pub async fn update_member(
    db: &DbPool,
    username: &str,
    active: Option<bool>,
    reset_password: bool,
) -> AppResult<()> {
    let exists = db
        .fetch_optional(
            "SELECT username FROM member_accounts WHERE username=?",
            &[username.into()],
        )
        .await?;
    if exists.is_none() {
        return Err(AppError::not_found("账号不存在"));
    }
    if let Some(a) = active {
        db.execute(
            "UPDATE member_accounts SET active=? WHERE username=?",
            &[a.into(), username.into()],
        )
        .await?;
        if !a {
            session::revoke_user_sessions(db, username, None).await?;
        }
    }
    if reset_password {
        let hashed = tokio::task::spawn_blocking(|| hash_password(INITIAL_PASSWORD, None))
            .await
            .map_err(|e| AppError::internal(e.to_string()))?;
        db.execute(
            "UPDATE member_accounts SET password=?, must_change_password=0 WHERE username=?",
            &[hashed.into(), username.into()],
        )
        .await?;
        session::revoke_user_sessions(db, username, None).await?;
    }
    Ok(())
}

pub async fn change_own_password(
    db: &DbPool,
    username: &str,
    old_password: &str,
    new_password: &str,
) -> AppResult<String> {
    if new_password.len() < 6 || new_password.len() > 128 {
        return Err(AppError::bad_request("新密码长度需为 6–128 位"));
    }
    let row = db
        .fetch_optional(
            "SELECT password, active FROM member_accounts WHERE username=?",
            &[username.into()],
        )
        .await?
        .ok_or_else(|| AppError::not_found("账号不存在"))?;
    if !row.get_bool("active") {
        return Err(AppError::forbidden("账号已停用"));
    }
    let stored = row.get_str("password");
    let old_pw = old_password.to_string();
    let new_pw = new_password.to_string();
    let (ok, new_hash) = tokio::task::spawn_blocking(move || {
        let ok = verify_password(&old_pw, &stored);
        let h = if ok {
            hash_password(&new_pw, None)
        } else {
            String::new()
        };
        (ok, h)
    })
    .await
    .map_err(|e| AppError::internal(e.to_string()))?;
    if !ok {
        return Err(AppError::bad_request("原密码不正确"));
    }
    db.execute(
        "UPDATE member_accounts SET password=?, must_change_password=0 WHERE username=?",
        &[new_hash.clone().into(), username.into()],
    )
    .await?;
    Ok(session_version(&new_hash))
}

pub async fn set_member_student_id(
    db: &DbPool,
    root_admin: &RootAdminStore,
    username: &str,
    student_id: &str,
) -> AppResult<()> {
    let exists = db
        .fetch_optional(
            "SELECT username FROM member_accounts WHERE username=?",
            &[username.into()],
        )
        .await?;
    if exists.is_none() {
        return Err(AppError::not_found("账号不存在"));
    }
    check_student_id_available(db, root_admin, student_id, Some(username)).await?;
    db.execute(
        "UPDATE member_accounts SET student_id=? WHERE username=?",
        &[student_id.into(), username.into()],
    )
    .await?;
    Ok(())
}

pub async fn set_member_group(db: &DbPool, username: &str, group_id: &str) -> AppResult<()> {
    let exists = db
        .fetch_optional(
            "SELECT username FROM member_accounts WHERE username=?",
            &[username.into()],
        )
        .await?;
    if exists.is_none() {
        return Err(AppError::not_found("账号不存在"));
    }
    let grp = db
        .fetch_optional(
            "SELECT id FROM permission_groups WHERE id=?",
            &[group_id.into()],
        )
        .await?;
    if grp.is_none() {
        return Err(AppError::bad_request("权限组不存在"));
    }
    db.execute(
        "UPDATE member_accounts SET group_id=? WHERE username=?",
        &[group_id.into(), username.into()],
    )
    .await?;
    Ok(())
}

pub async fn delete_member(db: &DbPool, username: &str) -> AppResult<()> {
    let (n, _) = db
        .execute(
            "DELETE FROM member_accounts WHERE username=?",
            &[username.into()],
        )
        .await?;
    if n == 0 {
        return Err(AppError::not_found("账号不存在"));
    }
    let _ = db
        .execute("DELETE FROM keycloak_links WHERE username=?", &[username.into()])
        .await;
    session::revoke_user_sessions(db, username, None).await?;
    Ok(())
}

pub async fn export_student_ids_csv(db: &DbPool, root_admin: &RootAdminStore) -> AppResult<Vec<u8>> {
    let accounts = list_accounts(db, root_admin).await?;
    let mut wtr = csv::Writer::from_writer(Vec::new());
    wtr.write_record(["用户名", "编号"])
        .map_err(|e| AppError::internal(e.to_string()))?;
    for acc in accounts {
        let u = acc["username"].as_str().unwrap_or("");
        let s = acc["student_id"].as_str().unwrap_or("");
        wtr.write_record([u, s])
            .map_err(|e| AppError::internal(e.to_string()))?;
    }
    let data = wtr.into_inner().map_err(|e| AppError::internal(e.to_string()))?;
    // Prepend UTF-8 BOM for Excel compatibility
    let mut out = Vec::with_capacity(data.len() + 3);
    out.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    out.extend_from_slice(&data);
    Ok(out)
}

pub async fn import_student_ids_csv(
    db: &DbPool,
    root_admin: &RootAdminStore,
    actor: &str,
    raw_bytes: &[u8],
) -> AppResult<Value> {
    if raw_bytes.is_empty() {
        return Err(AppError::bad_request("CSV 文件为空"));
    }
    if raw_bytes.len() > MAX_CSV_BYTES {
        return Err(AppError::PayloadTooLarge("CSV 文件过大".to_string()));
    }
    let text = decode_csv_bytes(raw_bytes)?;
    let mut rdr = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(text.as_bytes());

    let mut rows_parsed = Vec::new();
    for (idx, rec) in rdr.records().enumerate() {
        if idx >= MAX_CSV_ROWS {
            return Err(AppError::bad_request("CSV 行数超出上限"));
        }
        let rec = rec.map_err(|_| AppError::bad_request("CSV 解析失败"))?;
        if rec.len() < 2 {
            continue;
        }
        let u = rec.get(0).unwrap_or("").trim().to_string();
        let s = rec.get(1).unwrap_or("").trim().to_string();
        if idx == 0 && matches!(u.as_str(), "用户名" | "姓名" | "username") && matches!(s.as_str(), "编号" | "学号" | "student_id") {
            continue;
        }
        if u.is_empty() {
            continue;
        }
        rows_parsed.push((u, s));
    }

    let db_rows = db
        .fetch_all("SELECT username, student_id FROM member_accounts", &[])
        .await?;
    let mut existing_map: HashMap<String, String> = HashMap::new();
    for r in db_rows {
        existing_map.insert(r.get_str("username"), r.get_str("student_id"));
    }

    let mut updated = 0usize;
    let mut skipped = 0usize;
    let mut unmatched = 0usize;
    let mut conflicts = Vec::new();

    for (u, s) in rows_parsed {
        let Some(current_sid) = existing_map.get(&u).cloned() else {
            unmatched += 1;
            continue;
        };
        if s.is_empty() || current_sid == s {
            skipped += 1;
            continue;
        }
        if !permissions::may_manage_account(db, root_admin, actor, &u).await? {
            conflicts.push(json!({
                "username": u,
                "original_id": current_sid,
                "student_id": s,
                "reason": "没有修改该账号的权限",
            }));
            continue;
        }
        if !current_sid.is_empty() {
            conflicts.push(json!({
                "username": u,
                "original_id": current_sid,
                "student_id": s,
                "reason": "该账号已有编号",
            }));
            continue;
        }
        if check_student_id_available(db, root_admin, &s, Some(&u))
            .await
            .is_err()
        {
            conflicts.push(json!({
                "username": u,
                "original_id": current_sid,
                "student_id": s,
                "reason": "编号冲突",
            }));
            continue;
        }
        db.execute(
            "UPDATE member_accounts SET student_id=? WHERE username=?",
            &[s.clone().into(), u.clone().into()],
        )
        .await?;
        existing_map.insert(u, s);
        updated += 1;
    }

    Ok(json!({
        "updated": updated,
        "skipped": skipped,
        "unmatched": unmatched,
        "conflicts": conflicts,
    }))
}

fn decode_csv_bytes(bytes: &[u8]) -> AppResult<String> {
    let stripped = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    if let Ok(s) = std::str::from_utf8(stripped) {
        return Ok(s.to_string());
    }
    let (decoded, _, had_errors) = encoding_rs::GB18030.decode(stripped);
    if had_errors {
        return Err(AppError::bad_request("CSV 编码无法识别，请使用 UTF-8 或 GB18030"));
    }
    Ok(decoded.into_owned())
}
