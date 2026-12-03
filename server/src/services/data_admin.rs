use crate::db::{DbPool, Val};
use crate::error::{AppError, AppResult};
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy)]
pub struct TableSpec {
    pub name: &'static str,
    pub label: &'static str,
    pub pk: &'static [&'static str],
    pub columns: &'static [&'static str],
    pub editable_cols: &'static [&'static str],
    pub redact: &'static [&'static str],
    pub deletable: bool,
    pub order_by: &'static str,
}

pub const TABLES: &[TableSpec] = &[
    TableSpec {
        name: "shifts",
        label: "值班班次",
        pk: &["id"],
        columns: &["id", "day", "start", "end", "location", "note", "special"],
        editable_cols: &["day", "start", "end", "location", "note", "special"],
        redact: &[],
        deletable: true,
        order_by: "id DESC",
    },
    TableSpec {
        name: "attendance",
        label: "班次签到",
        pk: &["shift_id", "name"],
        columns: &["shift_id", "name", "checked_at", "status_override", "final_status"],
        editable_cols: &["checked_at", "status_override", "final_status"],
        redact: &[],
        deletable: true,
        order_by: "shift_id DESC, name ASC",
    },
    TableSpec {
        name: "weekly_instances",
        label: "每周班次实例",
        pk: &["day", "slot"],
        columns: &["day", "slot", "shift_id"],
        editable_cols: &[],
        redact: &[],
        deletable: true,
        order_by: "day DESC, slot ASC",
    },
    TableSpec {
        name: "attendance_history",
        label: "历史考勤归档",
        pk: &["id"],
        columns: &["id", "day", "start", "end", "name", "checked_at", "location", "note", "archived_at", "final_status"],
        editable_cols: &[],
        redact: &[],
        deletable: true,
        order_by: "id DESC",
    },
    TableSpec {
        name: "field_duty",
        label: "外勤记录",
        pk: &["month", "username"],
        columns: &["month", "username", "registered_at", "manual", "status"],
        editable_cols: &["registered_at", "manual", "status"],
        redact: &[],
        deletable: true,
        order_by: "month DESC, username ASC",
    },
    TableSpec {
        name: "swaps",
        label: "调班记录",
        pk: &["id"],
        columns: &["id", "shift_a", "name_a", "shift_b", "name_b", "created_at"],
        editable_cols: &[],
        redact: &[],
        deletable: true,
        order_by: "id DESC",
    },
    TableSpec {
        name: "member_accounts",
        label: "成员账号",
        pk: &["username"],
        columns: &["username", "password", "student_id", "active", "group_id", "sso_id", "sso_auto_link_blocked"],
        editable_cols: &["active"],
        redact: &["password"],
        deletable: true,
        order_by: "username ASC",
    },
    TableSpec {
        name: "permission_groups",
        label: "权限组",
        pk: &["id"],
        columns: &["id", "name", "permissions"],
        editable_cols: &[],
        redact: &[],
        deletable: false,
        order_by: "id ASC",
    },
    TableSpec {
        name: "keycloak_links",
        label: "SSO 绑定",
        pk: &["identity_key"],
        columns: &["identity_key", "issuer", "subject", "username", "account_key", "linked_at"],
        editable_cols: &[],
        redact: &[],
        deletable: false,
        order_by: "username ASC",
    },
    TableSpec {
        name: "login_sessions",
        label: "登录会话",
        pk: &["id"],
        columns: &["id", "kind", "username", "last_activity", "expires_at", "last_response"],
        editable_cols: &[],
        redact: &["id"],
        deletable: false,
        order_by: "expires_at DESC",
    },
    TableSpec {
        name: "push_deliveries",
        label: "推送记录",
        pk: &["id"],
        columns: &["id", "period_end", "recipient", "state", "updated_at", "error"],
        editable_cols: &[],
        redact: &[],
        deletable: false,
        order_by: "updated_at DESC",
    },
    TableSpec {
        name: "operation_log",
        label: "操作日志",
        pk: &["id"],
        columns: &["id", "at", "actor", "role", "action", "detail"],
        editable_cols: &[],
        redact: &[],
        deletable: false,
        order_by: "id DESC",
    },
    TableSpec {
        name: "settings",
        label: "系统配置",
        pk: &["key"],
        columns: &["key", "value"],
        editable_cols: &[],
        redact: &["value"],
        deletable: false,
        order_by: "`key` ASC",
    },
    TableSpec {
        name: "users",
        label: "旧版管理员",
        pk: &["username"],
        columns: &["username", "password"],
        editable_cols: &[],
        redact: &["password"],
        deletable: false,
        order_by: "username ASC",
    },
];

pub fn find_table(name: &str) -> AppResult<&'static TableSpec> {
    TABLES
        .iter()
        .find(|t| t.name == name)
        .ok_or_else(|| AppError::not_found("不允许访问该数据表"))
}

/// Exact `GET /api/admin/data/tables` shape expected by `web/data-admin.js`.
pub async fn list_tables(db: &DbPool) -> AppResult<Vec<Value>> {
    let mut out = Vec::with_capacity(TABLES.len());
    for t in TABLES {
        let sql = format!("SELECT COUNT(*) AS c FROM {}", t.name);
        let count = db
            .fetch_optional(&sql, &[])
            .await
            .ok()
            .flatten()
            .map(|r| r.get_i64("c"))
            .unwrap_or(0);
        out.push(json!({
            "name": t.name,
            "label": t.label,
            "rows": count,
            "editable": !t.editable_cols.is_empty(),
            "deletable": t.deletable,
        }));
    }
    Ok(out)
}

fn build_search_where(spec: &TableSpec, q: Option<&str>, is_mysql: bool) -> (String, Vec<Val>) {
    let Some(query) = q.map(str::trim).filter(|s| !s.is_empty()) else {
        return (String::new(), Vec::new());
    };
    let like = format!("%{query}%");
    let mut parts = Vec::new();
    let mut params = Vec::new();
    for &c in spec.columns {
        if spec.redact.contains(&c) {
            continue;
        }
        let col_sql = if c == "key" && is_mysql { "`key`" } else { c };
        parts.push(format!("CAST({col_sql} AS CHAR) LIKE ?"));
        params.push(like.clone().into());
    }
    if parts.is_empty() {
        (String::new(), Vec::new())
    } else {
        (format!(" WHERE ({})", parts.join(" OR ")), params)
    }
}

/// Exact `GET /api/admin/data/tables/{name}` shape expected by `web/data-admin.js`.
pub async fn preview_table(
    db: &DbPool,
    name: &str,
    page: i64,
    size: i64,
    q: Option<&str>,
) -> AppResult<Value> {
    let spec = find_table(name)?;
    let page = page.max(1);
    let size = size.clamp(1, 200);
    let offset = (page - 1) * size;

    let (where_sql, search_params) = build_search_where(spec, q, db.is_mysql());
    let count_sql = format!("SELECT COUNT(*) AS c FROM {}{where_sql}", spec.name);
    let total = db
        .fetch_optional(&count_sql, &search_params)
        .await?
        .map(|r| r.get_i64("c"))
        .unwrap_or(0);
    let pages = ((total + size - 1) / size).max(1);

    let col_list = spec
        .columns
        .iter()
        .map(|c| if *c == "key" && db.is_mysql() { "`key`" } else { c })
        .collect::<Vec<_>>()
        .join(", ");
    let order = if spec.name == "settings" && !db.is_mysql() {
        "key ASC"
    } else {
        spec.order_by
    };
    let mut params = search_params;
    params.push(size.into());
    params.push(offset.into());
    let sql = format!(
        "SELECT {col_list} FROM {}{where_sql} ORDER BY {order} LIMIT ? OFFSET ?",
        spec.name
    );
    let rows = db.fetch_all(&sql, &params).await?;

    let items: Vec<Value> = rows
        .into_iter()
        .map(|mut r| {
            for &red in spec.redact {
                if let Some(v) = r.0.get_mut(red) {
                    if !v.is_null() {
                        *v = Value::String("••••••".to_string());
                    }
                }
            }
            let mut obj = r.into_json();
            obj["deletable"] = json!(spec.deletable);
            obj
        })
        .collect();

    let columns_meta: Vec<Value> = spec
        .columns
        .iter()
        .map(|&c| {
            json!({
                "name": c,
                "type": "text",
                "editable": spec.editable_cols.contains(&c),
                "secret": spec.redact.contains(&c),
            })
        })
        .collect();

    Ok(json!({
        "name": spec.name,
        "label": spec.label,
        "page": page,
        "size": size,
        "total": total,
        "pages": pages,
        "pk": spec.pk,
        "deletable": spec.deletable,
        "columns": columns_meta,
        "items": items,
    }))
}

pub async fn update_row(db: &DbPool, name: &str, key: &Value, values: &Value) -> AppResult<()> {
    let spec = find_table(name)?;
    if spec.editable_cols.is_empty() {
        return Err(AppError::forbidden("该数据表不允许直接修改"));
    }
    let vals_obj = values
        .as_object()
        .ok_or_else(|| AppError::bad_request("缺少更新字段"))?;
    let mut set_parts = Vec::new();
    let mut params: Vec<Val> = Vec::new();

    for (col, val) in vals_obj {
        if !spec.editable_cols.contains(&col.as_str()) {
            continue;
        }
        let col_sql = if col == "key" && db.is_mysql() {
            "`key`".to_string()
        } else {
            col.clone()
        };
        set_parts.push(format!("{col_sql} = ?"));
        params.push(json_to_val(val));
    }
    if set_parts.is_empty() {
        return Err(AppError::bad_request("没有可更新的字段"));
    }

    let (where_sql, mut key_params) = build_pk_where(spec, key, db.is_mysql())?;
    params.append(&mut key_params);
    let sql = format!(
        "UPDATE {} SET {} WHERE {where_sql}",
        spec.name,
        set_parts.join(", ")
    );
    let (n, _) = db.execute(&sql, &params).await?;
    if n == 0 {
        return Err(AppError::not_found("记录不存在"));
    }
    Ok(())
}

pub async fn delete_row(db: &DbPool, name: &str, key: &Value) -> AppResult<u64> {
    let spec = find_table(name)?;
    if !spec.deletable {
        return Err(AppError::forbidden("该数据表不允许直接删除"));
    }
    let (where_sql, params) = build_pk_where(spec, key, db.is_mysql())?;
    let sql = format!("DELETE FROM {} WHERE {where_sql}", spec.name);
    let (n, _) = db.execute(&sql, &params).await?;
    Ok(n)
}

pub async fn delete_page(
    db: &DbPool,
    name: &str,
    page: i64,
    size: i64,
    q: Option<&str>,
) -> AppResult<u64> {
    let spec = find_table(name)?;
    if !spec.deletable {
        return Err(AppError::forbidden("该数据表不允许直接删除"));
    }
    let preview = preview_table(db, name, page, size, q).await?;
    let items = preview["items"].as_array().cloned().unwrap_or_default();
    let mut deleted = 0u64;
    for row in items {
        let mut key_obj = serde_json::Map::new();
        for &pk in spec.pk {
            if let Some(v) = row.get(pk) {
                key_obj.insert(pk.to_string(), v.clone());
            }
        }
        deleted += delete_row(db, name, &Value::Object(key_obj)).await?;
    }
    Ok(deleted)
}

fn build_pk_where(spec: &TableSpec, key: &Value, is_mysql: bool) -> AppResult<(String, Vec<Val>)> {
    let key_obj = key
        .as_object()
        .ok_or_else(|| AppError::bad_request("缺少主键信息"))?;
    let mut parts = Vec::with_capacity(spec.pk.len());
    let mut params = Vec::with_capacity(spec.pk.len());
    for &pk_col in spec.pk {
        let val = key_obj
            .get(pk_col)
            .ok_or_else(|| AppError::bad_request(format!("缺少主键字段 {pk_col}")))?;
        let col_sql = if pk_col == "key" && is_mysql {
            "`key`"
        } else {
            pk_col
        };
        parts.push(format!("{col_sql} = ?"));
        params.push(json_to_val(val));
    }
    Ok((parts.join(" AND "), params))
}

fn json_to_val(v: &Value) -> Val {
    match v {
        Value::Null => Val::Null,
        Value::Bool(b) => Val::Int(i64::from(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Val::Int(i)
            } else {
                Val::Float(n.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(s) => Val::Text(s.clone()),
        _ => Val::Text(v.to_string()),
    }
}
