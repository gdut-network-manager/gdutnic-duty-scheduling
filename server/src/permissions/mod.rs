use crate::auth::root_admin::{RootAdminStore, ALL_PERMISSIONS as ROOT_ALL};
use crate::db::DbPool;
use crate::error::{AppError, AppResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;

pub const DEFAULT_GROUP: &str = "member";
pub const DEFAULT_PERMISSIONS: &[&str] = &["duty", "member_field", "field_confirm"];
pub const MEMBER_PERMISSIONS: &[&str] = &[
    "duty",
    "schedule_list",
    "member_field",
    "field_confirm",
    "opinions",
];
pub const DERIVED_SETTINGS: &[&str] = &["rules", "clock", "smtp", "checkin_manage", "sso"];

pub const ALL_PERMISSIONS: &[&str] = &[
    "opinions",
    "opinion_manage",
    "duty",
    "schedule_list",
    "member_field",
    "field_confirm",
    "overview",
    "attendance_edit",
    "weekly",
    "special",
    "swap",
    "permission_groups",
    "members",
    "checkin_manage",
    "field",
    "settings",
    "rules",
    "clock",
    "smtp",
    "sso",
    "push",
    "logs",
    "data",
];

pub fn is_valid_perm(p: &str) -> bool {
    ALL_PERMISSIONS.contains(&p)
}

pub fn is_grantable(p: &str) -> bool {
    p != "settings" && is_valid_perm(p)
}

pub fn is_admin_perm(p: &str) -> bool {
    is_valid_perm(p) && !MEMBER_PERMISSIONS.contains(&p)
}

pub fn clean_perms<I, S>(values: I) -> HashSet<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    values
        .into_iter()
        .map(|s| s.as_ref().trim().to_string())
        .filter(|s| is_grantable(s))
        .collect()
}

pub fn encode_perms(perms: &HashSet<String>) -> String {
    let mut list: Vec<&str> = perms
        .iter()
        .map(String::as_str)
        .filter(|p| is_grantable(p))
        .collect();
    list.sort_unstable();
    list.join(",")
}

pub fn decode_perms(stored: &str) -> HashSet<String> {
    clean_perms(stored.split(','))
}

/// Expand derived permissions (`settings` if any of its children is held; `opinions` if `opinion_manage` is held).
pub fn expand_derived(mut perms: HashSet<String>) -> HashSet<String> {
    if perms.contains("opinion_manage") {
        perms.insert("opinions".to_string());
    }
    if DERIVED_SETTINGS.iter().any(|k| perms.contains(*k)) {
        perms.insert("settings".to_string());
    }
    perms
}

pub fn has_admin_access(perms: &HashSet<String>) -> bool {
    perms.iter().any(|p| is_admin_perm(p))
}

pub fn permission_tree_json() -> Value {
    json!([
        {
            "id": "member_area", "label": "成员端", "hint": "成员页面的侧栏入口",
            "children": [
                {
                    "id": "member_overview_group", "label": "概览",
                    "hint": "开放打卡或外勤任一项即展示概览；两项都关闭时隐藏，登录后打开侧栏中的第一个页面",
                    "children": [
                        {"id": "duty", "label": "打卡", "hint": "在概览中完成到岗签到"},
                        {"id": "member_field", "label": "外勤", "hint": "在概览中登记本人的外勤"}
                    ]
                },
                {"id": "schedule_list", "label": "排班列表", "hint": "查看所有人员的已生成排班，不含考勤信息"},
                {"id": "field_confirm", "label": "外勤确认", "hint": "确认或退回待确认的外勤"},
                {"id": "opinions", "label": "舆情登记", "hint": "查看团队台账、新增记录并维护本人登记"}
            ]
        },
        {
            "id": "admin_area", "label": "管理端", "hint": "管理页面的侧栏入口",
            "children": [
                {
                    "id": "overview_group", "label": "概览", "hint": "出勤统计与排班详情",
                    "children": [
                        {"id": "overview", "label": "查看概览", "hint": "出勤统计与排班详情"},
                        {"id": "attendance_edit", "label": "更改考勤状态", "hint": "在概览中把某人的考勤改判为准时、迟到或旷班"}
                    ]
                },
                {"id": "weekly", "label": "每周排班", "hint": "维护模板、生成和清除排班"},
                {"id": "special", "label": "特殊排班", "hint": "新增和管理临时班次"},
                {"id": "swap", "label": "调换值班", "hint": "创建和管理调班"},
                {"id": "field", "label": "外勤管理", "hint": "查看和管理成员的外勤记录"},
                {"id": "opinion_manage", "label": "舆情管理", "hint": "包含登记权限，可编辑及删除团队记录"},
                {"id": "members", "label": "用户管理", "hint": "管理账号、密码与所属权限组"},
                {"id": "permission_groups", "label": "权限组管理", "hint": "创建和管理权限组的访问范围"},
                {"id": "push", "label": "消息推送", "hint": "设置收件邮箱、推送周期和考勤邮件格式"},
                {"id": "logs", "label": "查看日志", "hint": "查看账号操作记录"},
                {"id": "data", "label": "数据管理", "hint": "查看和管理数据表"},
                {
                    "id": "settings_group", "label": "其他设置", "hint": "值班规则、打卡网络、SSO、系统时间与发件邮箱",
                    "children": [
                        {"id": "rules", "label": "值班时间", "hint": "签到窗口与迟到/旷班阈值"},
                        {"id": "clock", "label": "系统时间", "hint": "自动/手动系统时钟"},
                        {"id": "smtp", "label": "SMTP", "hint": "配置发件邮箱服务器"},
                        {"id": "checkin_manage", "label": "打卡设置", "hint": "设置值班室签到范围、打卡和外勤的 IP 规则"},
                        {"id": "sso", "label": "SSO 设置", "hint": "配置 GDUTNIC 单点登录与账号绑定"}
                    ]
                }
            ]
        }
    ])
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionGroup {
    pub id: String,
    pub name: String,
    pub permissions: Vec<String>,
    pub member_count: i64,
    #[serde(rename = "default")]
    pub is_default: bool,
}

/// Ensure default `member` permission group exists (called once at startup, NOT on every GET!).
pub async fn ensure_defaults(db: &DbPool) -> AppResult<()> {
    let exists = db
        .fetch_optional(
            "SELECT id FROM permission_groups WHERE id=?",
            &[DEFAULT_GROUP.into()],
        )
        .await?;
    if exists.is_none() {
        let default_encoded = encode_perms(&clean_perms(DEFAULT_PERMISSIONS.iter().copied()));
        let sql = if db.is_mysql() {
            "INSERT INTO permission_groups(id, name, permissions) VALUES(?, ?, ?) ON DUPLICATE KEY UPDATE id=id"
        } else {
            "INSERT INTO permission_groups(id, name, permissions) VALUES(?, ?, ?) ON CONFLICT(id) DO NOTHING"
        };
        db.execute(
            sql,
            &[DEFAULT_GROUP.into(), "会员".into(), default_encoded.into()],
        )
        .await?;
    }
    Ok(())
}

/// Resolve effective permissions for an account (root admin always gets ALL_PERMISSIONS).
pub async fn permissions_of(
    db: &DbPool,
    root_admin: &RootAdminStore,
    username: &str,
) -> AppResult<HashSet<String>> {
    if root_admin.is_root(username) {
        return Ok(expand_derived(
            ROOT_ALL.iter().map(|s| s.to_string()).collect(),
        ));
    }
    let row = db
        .fetch_optional(
            "SELECT m.active, m.permissions AS m_perms, m.group_id, g.permissions AS g_perms \
             FROM member_accounts m \
             LEFT JOIN permission_groups g ON g.id = CASE WHEN m.group_id='' THEN 'member' ELSE m.group_id END \
             WHERE m.username=?",
            &[username.into()],
        )
        .await?;
    let Some(r) = row else {
        return Ok(HashSet::new());
    };
    if !r.get_bool("active") {
        return Ok(HashSet::new());
    }
    let stored = r
        .get_opt_str("g_perms")
        .unwrap_or_else(|| r.get_str("m_perms"));
    Ok(expand_derived(decode_perms(&stored)))
}

pub async fn has_permission(
    db: &DbPool,
    root_admin: &RootAdminStore,
    username: &str,
    perm: &str,
) -> AppResult<bool> {
    let perms = permissions_of(db, root_admin, username).await?;
    Ok(perms.contains(perm))
}

pub async fn list_groups(db: &DbPool) -> AppResult<Vec<PermissionGroup>> {
    let rows = db
        .fetch_all(
            "SELECT g.id, g.name, g.permissions, \
             (SELECT COUNT(*) FROM member_accounts m WHERE (CASE WHEN m.group_id='' THEN 'member' ELSE m.group_id END) = g.id) AS member_count \
             FROM permission_groups g \
             ORDER BY CASE WHEN g.id='member' THEN 0 ELSE 1 END, g.name, g.id",
            &[],
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let id = r.get_str("id");
            let mut perms: Vec<String> = decode_perms(&r.get_str("permissions")).into_iter().collect();
            perms.sort();
            PermissionGroup {
                is_default: id == DEFAULT_GROUP,
                id,
                name: r.get_str("name"),
                permissions: perms,
                member_count: r.get_i64("member_count"),
            }
        })
        .collect())
}

pub async fn create_group(db: &DbPool, name: &str, perms: &[String]) -> AppResult<PermissionGroup> {
    let clean_name = name.trim();
    if clean_name.is_empty() || clean_name.chars().count() > 64 {
        return Err(AppError::bad_request("权限组名称需为 1–64 个字"));
    }
    let dup = db
        .fetch_optional(
            "SELECT id FROM permission_groups WHERE name=?",
            &[clean_name.into()],
        )
        .await?;
    if dup.is_some() {
        return Err(AppError::bad_request("权限组名称已存在"));
    }
    let id = crate::auth::random_hex(16);
    let cleaned = clean_perms(perms.iter().map(String::as_str));
    let encoded = encode_perms(&cleaned);
    db.execute(
        "INSERT INTO permission_groups(id, name, permissions) VALUES(?, ?, ?)",
        &[id.clone().into(), clean_name.into(), encoded.into()],
    )
    .await?;
    let mut sorted: Vec<String> = cleaned.into_iter().collect();
    sorted.sort();
    Ok(PermissionGroup {
        id,
        name: clean_name.to_string(),
        permissions: sorted,
        member_count: 0,
        is_default: false,
    })
}

pub async fn update_group(
    db: &DbPool,
    group_id: &str,
    name: Option<&str>,
    perms: Option<&[String]>,
) -> AppResult<PermissionGroup> {
    let existing = db
        .fetch_optional(
            "SELECT id, name, permissions FROM permission_groups WHERE id=?",
            &[group_id.into()],
        )
        .await?
        .ok_or_else(|| AppError::not_found("权限组不存在"))?;

    let new_name = match name {
        Some(n) => {
            let trimmed = n.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 64 {
                return Err(AppError::bad_request("权限组名称需为 1–64 个字"));
            }
            if trimmed != existing.get_str("name") {
                let dup = db
                    .fetch_optional(
                        "SELECT id FROM permission_groups WHERE name=? AND id<>?",
                        &[trimmed.into(), group_id.into()],
                    )
                    .await?;
                if dup.is_some() {
                    return Err(AppError::bad_request("权限组名称已存在"));
                }
            }
            trimmed.to_string()
        }
        None => existing.get_str("name"),
    };

    let new_perms = match perms {
        Some(p) => clean_perms(p.iter().map(String::as_str)),
        None => decode_perms(&existing.get_str("permissions")),
    };
    let encoded = encode_perms(&new_perms);
    db.execute(
        "UPDATE permission_groups SET name=?, permissions=? WHERE id=?",
        &[new_name.clone().into(), encoded.into(), group_id.into()],
    )
    .await?;
    let count_row = db
        .fetch_optional(
            "SELECT COUNT(*) AS c FROM member_accounts WHERE (CASE WHEN group_id='' THEN 'member' ELSE group_id END)=?",
            &[group_id.into()],
        )
        .await?;
    let mut sorted: Vec<String> = new_perms.into_iter().collect();
    sorted.sort();
    Ok(PermissionGroup {
        id: group_id.to_string(),
        name: new_name,
        permissions: sorted,
        member_count: count_row.map(|r| r.get_i64("c")).unwrap_or(0),
        is_default: group_id == DEFAULT_GROUP,
    })
}

pub async fn delete_group(db: &DbPool, group_id: &str) -> AppResult<()> {
    if group_id == DEFAULT_GROUP {
        return Err(AppError::bad_request("默认权限组不能删除"));
    }
    let exists = db
        .fetch_optional(
            "SELECT id FROM permission_groups WHERE id=?",
            &[group_id.into()],
        )
        .await?;
    if exists.is_none() {
        return Err(AppError::not_found("权限组不存在"));
    }
    db.execute(
        "UPDATE member_accounts SET group_id=? WHERE group_id=?",
        &[DEFAULT_GROUP.into(), group_id.into()],
    )
    .await?;
    db.execute(
        "DELETE FROM permission_groups WHERE id=?",
        &[group_id.into()],
    )
    .await?;
    Ok(())
}

/// Check if the default group (`member`) currently holds any admin/privileged permissions.
pub async fn default_group_is_privileged(db: &DbPool) -> AppResult<bool> {
    let row = db
        .fetch_optional(
            "SELECT permissions FROM permission_groups WHERE id=?",
            &[DEFAULT_GROUP.into()],
        )
        .await?;
    let perms = row
        .map(|r| decode_perms(&r.get_str("permissions")))
        .unwrap_or_default();
    Ok(has_admin_access(&perms))
}

/// Security boundary: an admin without `permission_groups` cannot manage privileged accounts
/// (accounts that hold any admin permission) or root admin.
pub async fn may_manage_account(
    db: &DbPool,
    root_admin: &RootAdminStore,
    actor: &str,
    target: &str,
) -> AppResult<bool> {
    if root_admin.is_root(target) {
        return Ok(false);
    }
    if root_admin.is_root(actor) {
        return Ok(true);
    }
    let actor_perms = permissions_of(db, root_admin, actor).await?;
    if actor_perms.contains("permission_groups") {
        return Ok(true);
    }
    let target_perms = permissions_of(db, root_admin, target).await?;
    Ok(!has_admin_access(&target_perms))
}
