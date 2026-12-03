use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::SystemTime;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WikiFeature {
    pub name: String,
    pub level: String,
    pub needs: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WikiPage {
    pub title: String,
    pub location: String,
    pub permission: Option<String>,
    pub features: Vec<WikiFeature>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WikiArea {
    pub title: String,
    pub is_admin: bool,
    pub pages: Vec<WikiPage>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WikiDoc {
    pub available: bool,
    pub areas: Vec<WikiArea>,
    pub overview: Vec<Value>,
}

pub struct WikiCache {
    path: PathBuf,
    cached: Mutex<Option<(Option<SystemTime>, WikiDoc)>>,
}

impl WikiCache {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            cached: Mutex::new(None),
        }
    }

    pub fn load(&self) -> WikiDoc {
        let mtime = fs::metadata(&self.path).ok().and_then(|m| m.modified().ok());
        if let Ok(guard) = self.cached.lock() {
            if let Some((cached_mtime, doc)) = guard.as_ref() {
                if *cached_mtime == mtime {
                    return doc.clone();
                }
            }
        }
        let doc = match fs::read_to_string(&self.path) {
            Ok(text) => parse_markdown(&text),
            Err(_) => WikiDoc {
                available: false,
                areas: Vec::new(),
                overview: Vec::new(),
            },
        };
        if let Ok(mut guard) = self.cached.lock() {
            *guard = Some((mtime, doc.clone()));
        }
        doc
    }

    pub fn for_permissions(&self, perms: &HashSet<String>, is_root: bool) -> Value {
        let doc = self.load();
        if !doc.available {
            return json!({
                "available": false,
                "partial": !is_root,
                "areas": [],
                "overview": [],
            });
        }
        let mut filtered_areas = Vec::new();
        let mut filtered_overview = Vec::new();
        for area in &doc.areas {
            if !area.is_admin || is_root {
                filtered_areas.push(area.clone());
                for p in &area.pages {
                    for f in &p.features {
                        if f.level.contains("核心") {
                            filtered_overview.push(json!({
                                "area": area.title,
                                "page": p.title,
                                "place": if p.location.is_empty() { p.title.clone() } else { p.location.clone() },
                                "name": f.name,
                                "detail": f.detail,
                            }));
                        }
                    }
                }
            } else {
                let pages: Vec<WikiPage> = area
                    .pages
                    .iter()
                    .filter(|p| match &p.permission {
                        Some(req) => perms.contains(req),
                        None => true,
                    })
                    .cloned()
                    .collect();
                if !pages.is_empty() {
                    for p in &pages {
                        for f in &p.features {
                            if f.level.contains("核心") {
                                filtered_overview.push(json!({
                                    "area": area.title,
                                    "page": p.title,
                                    "name": f.name,
                                    "detail": f.detail,
                                }));
                            }
                        }
                    }
                    filtered_areas.push(WikiArea {
                        title: area.title.clone(),
                        is_admin: true,
                        pages,
                        notes: area.notes.clone(),
                    });
                }
            }
        }
        json!({
            "available": true,
            "partial": !is_root,
            "areas": filtered_areas,
            "overview": filtered_overview,
        })
    }
}

fn page_permission_hint(title: &str) -> Option<String> {
    let map = [
        ("概览", "overview"),
        ("每周排班", "weekly"),
        ("特殊排班", "special"),
        ("调换值班", "swap"),
        ("外勤管理", "field"),
        ("舆情管理", "opinion_manage"),
        ("用户管理", "members"),
        ("权限组", "permission_groups"),
        ("消息推送", "push"),
        ("查看日志", "logs"),
        ("数据管理", "data"),
        ("其他设置", "settings"),
        ("值班时间", "rules"),
        ("系统时间", "clock"),
        ("SMTP", "smtp"),
        ("打卡设置", "checkin_manage"),
        ("SSO", "sso"),
    ];
    for (kw, perm) in map {
        if title.contains(kw) {
            return Some(perm.to_string());
        }
    }
    None
}

fn parse_markdown(text: &str) -> WikiDoc {
    let mut areas: Vec<WikiArea> = Vec::new();
    let mut cur_area: Option<WikiArea> = None;
    let mut cur_page: Option<WikiPage> = None;
    let mut skip_section = true;

    let flush_page = |area: &mut Option<WikiArea>, page: &mut Option<WikiPage>| {
        if let (Some(a), Some(p)) = (area.as_mut(), page.take()) {
            a.pages.push(p);
        }
    };
    let flush_area = |areas: &mut Vec<WikiArea>, area: &mut Option<WikiArea>, page: &mut Option<WikiPage>| {
        flush_page(area, page);
        if let Some(a) = area.take() {
            areas.push(a);
        }
    };

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if let Some(h2) = line.strip_prefix("## ") {
            let title = h2.trim();
            if title.contains("功能树") {
                skip_section = true;
                continue;
            }
            skip_section = false;
            flush_area(&mut areas, &mut cur_area, &mut cur_page);
            let is_admin = title.contains("管理端");
            cur_area = Some(WikiArea {
                title: title.to_string(),
                is_admin,
                pages: Vec::new(),
                notes: Vec::new(),
            });
            continue;
        }
        if let Some(h1) = line.strip_prefix("# ") {
            if h1.contains("功能树") {
                skip_section = true;
                continue;
            }
        }
        if skip_section {
            continue;
        }
        if let Some(h3) = line.strip_prefix("### ") {
            flush_page(&mut cur_area, &mut cur_page);
            let title = h3.trim().to_string();
            let permission = if cur_area.as_ref().map(|a| a.is_admin).unwrap_or(false) {
                page_permission_hint(&title)
            } else {
                None
            };
            cur_page = Some(WikiPage {
                title,
                location: String::new(),
                permission,
                features: Vec::new(),
                notes: Vec::new(),
            });
            continue;
        }
        if line.starts_with('|') && line.ends_with('|') {
            let cells: Vec<&str> = line
                .trim_matches('|')
                .split('|')
                .map(str::trim)
                .collect();
            if cells.len() >= 3
                && !cells[0].is_empty()
                && !cells[0].contains("---")
                && cells[0] != "功能"
                && cells[0] != "功能项"
                && cells[0] != "名称"
            {
                if let Some(page) = cur_page.as_mut() {
                    let (name, level, needs, detail) = if cells.len() >= 4 {
                        (cells[0], cells[1], cells[2], cells[3])
                    } else {
                        (cells[0], cells[1], "", cells[2])
                    };
                    page.features.push(WikiFeature {
                        name: name.to_string(),
                        level: level.to_string(),
                        needs: needs.to_string(),
                        detail: detail.to_string(),
                    });
                }
            }
            continue;
        }
        if let Some(bullet) = line.strip_prefix("- ") {
            let b = bullet.trim();
            if let Some(page) = cur_page.as_mut() {
                if let Some(loc) = b.strip_prefix("位置：").or_else(|| b.strip_prefix("入口：")) {
                    page.location = loc.trim().to_string();
                } else {
                    page.notes.push(b.to_string());
                }
            } else if let Some(area) = cur_area.as_mut() {
                area.notes.push(b.to_string());
            }
        }
    }
    flush_area(&mut areas, &mut cur_area, &mut cur_page);

    let mut overview = Vec::new();
    for a in &areas {
        for p in &a.pages {
            for f in &p.features {
                if f.level.contains("核心") {
                    overview.push(json!({
                        "area": a.title,
                        "page": p.title,
                        "name": f.name,
                        "detail": f.detail,
                    }));
                }
            }
        }
    }

    WikiDoc {
        available: true,
        areas,
        overview,
    }
}
