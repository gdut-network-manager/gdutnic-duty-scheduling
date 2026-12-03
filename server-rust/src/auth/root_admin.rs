use crate::auth::{hash_password, session_version, verify_password};
use crate::error::{AppError, AppResult};
use arc_swap::ArcSwap;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const DEFAULT_ROOT_USERNAME: &str = "原始管理员";

pub const ALL_PERMISSIONS: &[&str] = &[
    "duty",
    "schedule_list",
    "member_field",
    "field_confirm",
    "opinions",
    "opinion_manage",
    "overview",
    "weekly",
    "special",
    "swap",
    "members",
    "field",
    "settings",
    "logs",
    "data",
    "permission_groups",
    "attendance_edit",
    "rules",
    "clock",
    "smtp",
    "push",
    "sso",
    "checkin_manage",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RootAdminData {
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

/// Lock-free cached access to `data/root_admin.json`.
/// Eliminates repeated disk reads on every authenticated request and member list loop.
pub struct RootAdminStore {
    path: PathBuf,
    cache: ArcSwap<Option<RootAdminData>>,
}

impl RootAdminStore {
    pub fn new(path: PathBuf) -> Self {
        let initial = load_from_disk(&path);
        Self {
            path,
            cache: ArcSwap::from_pointee(initial),
        }
    }

    pub fn reload(&self) {
        let data = load_from_disk(&self.path);
        self.cache.store(Arc::new(data));
    }

    pub fn get(&self) -> Option<RootAdminData> {
        self.cache.load().as_ref().clone()
    }

    pub fn exists(&self) -> bool {
        self.cache.load().is_some()
    }

    pub fn username(&self) -> String {
        self.cache
            .load()
            .as_ref()
            .as_ref()
            .map(|d| d.username.clone())
            .unwrap_or_else(|| DEFAULT_ROOT_USERNAME.to_string())
    }

    pub fn is_root(&self, name: &str) -> bool {
        if name.is_empty() {
            return false;
        }
        name == self.username()
    }

    pub fn clean_username(value: Option<&str>) -> AppResult<String> {
        let name = value.unwrap_or("").trim();
        if name.is_empty() {
            return Ok(DEFAULT_ROOT_USERNAME.to_string());
        }
        if name.chars().count() > 64 {
            return Err(AppError::bad_request("用户名最多 64 个字"));
        }
        if name.chars().any(|c| (c as u32) < 32) {
            return Err(AppError::bad_request("用户名不能包含控制字符"));
        }
        Ok(name.to_string())
    }

    pub fn create_if_missing(
        &self,
        password: &str,
        username: Option<&str>,
    ) -> AppResult<RootAdminData> {
        if let Some(existing) = self.get() {
            return Ok(existing);
        }
        if password.len() < 8 || password.len() > 128 {
            return Err(AppError::bad_request("密码长度需为 8–128 位"));
        }
        let clean = Self::clean_username(username)?;
        let now = Utc::now().to_rfc3339();
        let data = RootAdminData {
            username: clean,
            password: hash_password(password, None),
            created_at: now.clone(),
            updated_at: now,
        };
        write_atomic_0600(&self.path, &data)?;
        self.cache.store(Arc::new(Some(data.clone())));
        Ok(data)
    }

    pub fn verify(&self, username: &str, password: &str) -> Option<(String, String)> {
        let data = self.get()?;
        if username != data.username {
            return None;
        }
        if verify_password(password, &data.password) {
            Some((data.username.clone(), session_version(&data.password)))
        } else {
            None
        }
    }

    pub fn version(&self) -> Option<String> {
        self.get().map(|d| session_version(&d.password))
    }

    pub fn change_password(
        &self,
        old_password: Option<&str>,
        new_password: &str,
    ) -> AppResult<String> {
        let mut data = self
            .get()
            .ok_or_else(|| AppError::bad_request("原始管理员尚未初始化"))?;
        if let Some(old) = old_password {
            if !verify_password(old, &data.password) {
                return Err(AppError::bad_request("原密码不正确"));
            }
        }
        if new_password.len() < 8 || new_password.len() > 128 {
            return Err(AppError::bad_request("密码长度需为 8–128 位"));
        }
        data.password = hash_password(new_password, None);
        data.updated_at = Utc::now().to_rfc3339();
        write_atomic_0600(&self.path, &data)?;
        let ver = session_version(&data.password);
        self.cache.store(Arc::new(Some(data)));
        Ok(ver)
    }
}

fn load_from_disk(path: &Path) -> Option<RootAdminData> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<RootAdminData>(&raw).ok()
}

fn write_atomic_0600(path: &Path, data: &RootAdminData) -> AppResult<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| AppError::internal(e.to_string()))?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_string_pretty(data).map_err(|e| AppError::internal(e.to_string()))?;
    fs::write(&tmp, body).map_err(|e| AppError::internal(e.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, path).map_err(|e| AppError::internal(e.to_string()))?;
    Ok(())
}
