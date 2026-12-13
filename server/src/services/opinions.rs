use crate::config::{AppConfig, S3Config};
use crate::db::{DbPool, Val};
use crate::error::{AppError, AppResult};
use chrono::Utc;
use chrono_tz::Asia::Shanghai;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;

pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_IMAGES_PER_RECORD: usize = 6;
pub const MAX_PIXELS: u64 = 32_000_000;

pub fn validate_image(bytes: &[u8]) -> AppResult<&'static str> {
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        return Err(AppError::bad_request("单张图片大小需在 5 MiB 以内"));
    }
    let format = image::guess_format(bytes)
        .map_err(|_| AppError::bad_request("仅支持 PNG、JPEG、WebP 静态图片"))?;
    let mime = match format {
        image::ImageFormat::Png => "image/png",
        image::ImageFormat::Jpeg => "image/jpeg",
        image::ImageFormat::WebP => "image/webp",
        _ => return Err(AppError::bad_request("仅支持 PNG、JPEG、WebP 静态图片")),
    };
    let reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    let (w, h) = reader
        .into_dimensions()
        .map_err(|_| AppError::bad_request("图片文件损坏或无法解析"))?;
    if (w as u64) * (h as u64) > MAX_PIXELS {
        return Err(AppError::bad_request("图片分辨率超出 3200 万像素限制"));
    }
    Ok(mime)
}

pub async fn list_opinions(
    db: &DbPool,
    owner_key: &str,
    can_manage: bool,
    q: Option<&str>,
    url_filter: Option<&str>,
    record_filter: Option<&str>,
    limit: i64,
    offset: i64,
) -> AppResult<Value> {
    let limit = limit.clamp(1, 200);
    let offset = offset.max(0);
    let fetch_limit = limit + 1;

    let mut where_parts = Vec::new();
    let mut params: Vec<Val> = Vec::new();
    if let Some(rec_id) = record_filter.map(str::trim).filter(|s| !s.is_empty()) {
        where_parts.push("id = ?".to_string());
        params.push(rec_id.into());
    }
    if let Some(u) = url_filter.map(str::trim).filter(|s| !s.is_empty()) {
        where_parts.push("url = ?".to_string());
        params.push(u.into());
    }
    if let Some(query) = q.map(str::trim).filter(|s| !s.is_empty()) {
        where_parts.push("(title LIKE ? OR description LIKE ?)".to_string());
        let like = format!("%{query}%");
        params.push(like.clone().into());
        params.push(like.into());
    }
    let where_sql = if where_parts.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", where_parts.join(" AND "))
    };
    params.push(fetch_limit.into());
    params.push(offset.into());
    let sql = format!(
        "SELECT id, created_at, author, owner_key, title, description, url, revision \
         FROM opinion_records{where_sql} ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?"
    );
    let mut rows = db.fetch_all(&sql, &params).await?;
    let more = (rows.len() as i64) > limit;
    if more {
        rows.truncate(limit as usize);
    }

    let ids: Vec<String> = rows.iter().map(|r| r.get_str("id")).collect();
    let mut att_map: HashMap<String, Vec<String>> = HashMap::new();
    if !ids.is_empty() {
        let ph = vec!["?"; ids.len()].join(",");
        let sql = format!(
            "SELECT id, record_id FROM opinion_attachments WHERE record_id IN ({ph}) ORDER BY position ASC"
        );
        let a_params: Vec<Val> = ids.iter().map(|s| s.clone().into()).collect();
        for a in db.fetch_all(&sql, &a_params).await? {
            att_map
                .entry(a.get_str("record_id"))
                .or_default()
                .push(a.get_str("id"));
        }
    }

    let records: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let id = r.get_str("id");
            let rec_owner = r.get_str("owner_key");
            let editable = can_manage || rec_owner == owner_key;
            json!({
                "id": id,
                "created_at": r.get_str("created_at"),
                "author": r.get_str("author"),
                "title": r.get_str("title"),
                "description": r.get_str("description"),
                "url": r.get_str("url"),
                "revision": r.get_i64("revision"),
                "editable": editable,
                "images": att_map.get(&id).cloned().unwrap_or_default(),
            })
        })
        .collect();

    Ok(json!({
        "records": records,
        "more": more,
        "manage": can_manage,
    }))
}

pub async fn stage_image(
    cfg: &AppConfig,
    db: &DbPool,
    client: &reqwest::Client,
    bytes: Vec<u8>,
) -> AppResult<(String, String, usize)> {
    let len = bytes.len();
    let bytes_clone = bytes.clone();
    let mime = tokio::task::spawn_blocking(move || validate_image(&bytes_clone))
        .await
        .map_err(|e| AppError::internal(e.to_string()))??;
    let id = crate::auth::random_hex(16);
    let cleanup_after = Utc::now().timestamp() + 3600;

    let (backend, bucket, object_key) = if cfg.upload_opinions_to_s3 {
        let s3 = cfg.opinion_s3.as_ref().ok_or_else(|| AppError::internal("S3 存储未配置"))?;
        let key = format!("{}/{}", s3.prefix.trim_matches('/'), id);
        s3_put_object(client, s3, &key, mime, &bytes).await?;
        ("s3", s3.bucket.clone(), key)
    } else {
        let path = local_attachment_path(cfg, &id);
        if let Some(p) = path.parent() {
            let _ = tokio::fs::create_dir_all(p).await;
        }
        tokio::fs::write(&path, &bytes)
            .await
            .map_err(|e| AppError::internal(format!("写入附件失败: {e}")))?;
        ("local", String::new(), id.clone())
    };

    db.execute(
        "INSERT INTO opinion_attachments(id, record_id, position, backend, bucket, object_key, mime, size, cleanup_after) VALUES(?, NULL, 0, ?, ?, ?, ?, ?, ?)",
        &[
            id.clone().into(),
            backend.into(),
            bucket.into(),
            object_key.into(),
            mime.into(),
            (len as i64).into(),
            cleanup_after.into(),
        ],
    )
    .await?;

    Ok((id, mime.to_string(), len))
}

pub async fn read_image(
    cfg: &AppConfig,
    db: &DbPool,
    client: &reqwest::Client,
    ident: &str,
) -> AppResult<(String, Vec<u8>)> {
    let row = db
        .fetch_optional(
            "SELECT backend, bucket, object_key, mime FROM opinion_attachments WHERE id=? AND record_id IS NOT NULL",
            &[ident.into()],
        )
        .await?
        .ok_or_else(|| AppError::not_found("图片不存在"))?;
    let backend = row.get_str("backend");
    let object_key = row.get_str("object_key");
    let mime = row.get_str("mime");
    if backend == "s3" {
        let s3 = cfg
            .opinion_s3
            .as_ref()
            .ok_or_else(|| AppError::internal("S3 存储未配置"))?;
        let data = s3_get_object(client, s3, &row.get_str("bucket"), &object_key).await?;
        Ok((mime, data))
    } else {
        let path = local_attachment_path(cfg, &object_key);
        let data = tokio::fs::read(&path)
            .await
            .map_err(|_| AppError::not_found("图片文件不存在"))?;
        Ok((mime, data))
    }
}

pub async fn save_opinion(
    db: &DbPool,
    ident: &str,
    author: &str,
    owner_key: &str,
    can_manage: bool,
    title: &str,
    description: &str,
    url_str: &str,
    image_ids: &[String],
) -> AppResult<Value> {
    let title = title.trim();
    if title.is_empty() || title.chars().count() > 250 {
        return Err(AppError::bad_request("标题需为 1–250 字"));
    }
    let existing = db
        .fetch_optional(
            "SELECT id, owner_key, revision FROM opinion_records WHERE id=?",
            &[ident.into()],
        )
        .await?;
    let now = Utc::now()
        .with_timezone(&Shanghai)
        .format("%Y-%m-%dT%H:%M:%S+08:00")
        .to_string();

    let rev = if let Some(ex) = existing {
        if !can_manage && ex.get_str("owner_key") != owner_key {
            return Err(AppError::forbidden("无权修改他人的登记记录"));
        }
        let next_rev = ex.get_i64("revision") + 1;
        db.execute(
            "UPDATE opinion_records SET title=?, description=?, url=?, revision=? WHERE id=?",
            &[
                title.into(),
                description.trim().into(),
                url_str.trim().into(),
                next_rev.into(),
                ident.into(),
            ],
        )
        .await?;
        next_rev
    } else {
        db.execute(
            "INSERT INTO opinion_records(id, created_at, author, owner_key, title, description, url, revision) VALUES(?,?,?,?,?,?,?,1)",
            &[
                ident.into(),
                now.into(),
                author.into(),
                owner_key.into(),
                title.into(),
                description.trim().into(),
                url_str.trim().into(),
            ],
        )
        .await?;
        1
    };

    // Re-link attachments
    let cleanup_after = Utc::now().timestamp() + 3600;
    db.execute(
        "UPDATE opinion_attachments SET record_id=NULL, cleanup_after=? WHERE record_id=?",
        &[cleanup_after.into(), ident.into()],
    )
    .await?;
    for (pos, img_id) in image_ids.iter().take(MAX_IMAGES_PER_RECORD).enumerate() {
        db.execute(
            "UPDATE opinion_attachments SET record_id=?, position=?, cleanup_after=0 WHERE id=?",
            &[ident.into(), (pos as i64).into(), img_id.clone().into()],
        )
        .await?;
    }

    Ok(json!({
        "ok": true,
        "id": ident,
        "revision": rev,
    }))
}

pub async fn delete_opinion(db: &DbPool, ident: &str) -> AppResult<()> {
    let exists = db
        .fetch_optional("SELECT id FROM opinion_records WHERE id=?", &[ident.into()])
        .await?;
    if exists.is_none() {
        return Err(AppError::not_found("记录不存在"));
    }
    let cleanup_after = Utc::now().timestamp();
    db.execute(
        "UPDATE opinion_attachments SET record_id=NULL, cleanup_after=? WHERE record_id=?",
        &[cleanup_after.into(), ident.into()],
    )
    .await?;
    db.execute("DELETE FROM opinion_records WHERE id=?", &[ident.into()])
        .await?;
    Ok(())
}

pub async fn cleanup_orphan_attachments(
    cfg: &AppConfig,
    db: &DbPool,
    client: &reqwest::Client,
) -> AppResult<usize> {
    let now = Utc::now().timestamp();
    let rows = db
        .fetch_all(
            "SELECT id, backend, bucket, object_key FROM opinion_attachments WHERE record_id IS NULL AND cleanup_after <= ? ORDER BY cleanup_after LIMIT 50",
            &[now.into()],
        )
        .await?;
    let mut cleaned = 0usize;
    for r in rows {
        let id = r.get_str("id");
        let backend = r.get_str("backend");
        let key = r.get_str("object_key");
        let removed = if backend == "s3" {
            match &cfg.opinion_s3 {
                Some(s3) => s3_delete_object(client, s3, &r.get_str("bucket"), &key)
                    .await
                    .is_ok(),
                None => false,
            }
        } else {
            match tokio::fs::remove_file(local_attachment_path(cfg, &key)).await {
                Ok(()) => true,
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
            }
        };
        if !removed {
            db.execute(
                "UPDATE opinion_attachments SET cleanup_after=? WHERE id=? AND record_id IS NULL",
                &[(now + 300).into(), id.into()],
            )
            .await?;
            continue;
        }
        db.execute(
            "DELETE FROM opinion_attachments WHERE id=? AND record_id IS NULL",
            &[id.into()],
        )
        .await?;
        cleaned += 1;
    }
    Ok(cleaned)
}

fn local_attachment_path(cfg: &AppConfig, key: &str) -> PathBuf {
    let safe: String = key
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    cfg.data_dir.join("opinion-attachments").join(safe)
}

// ======================== Lightweight AWS SigV4 over shared reqwest::Client ========================

type HmacSha256 = Hmac<Sha256>;

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC key");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex::encode(h.finalize())
}

async fn s3_signed_request(
    client: &reqwest::Client,
    s3: &S3Config,
    method: reqwest::Method,
    bucket: &str,
    key: &str,
    content_type: Option<&str>,
    body: &[u8],
) -> AppResult<reqwest::Response> {
    let endpoint = s3.endpoint.trim_end_matches('/');
    let path = format!("/{}/{}", bucket.trim_matches('/'), key.trim_start_matches('/'));
    let full_url = format!("{endpoint}{path}");
    let parsed = url::Url::parse(&full_url).map_err(|e| AppError::internal(e.to_string()))?;
    let host = parsed.host_str().unwrap_or("").to_string();
    let host_hdr = match parsed.port() {
        Some(p) => format!("{host}:{p}"),
        None => host,
    };

    let now = Utc::now();
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = now.format("%Y%m%d").to_string();
    let payload_hash = sha256_hex(body);

    let canonical_headers = format!("host:{host_hdr}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n");
    let signed_headers = "host;x-amz-content-sha256;x-amz-date";
    let canonical_request = format!(
        "{}\n{}\n\n{}\n{}\n{}",
        method.as_str(),
        path,
        canonical_headers,
        signed_headers,
        payload_hash
    );
    let scope = format!("{date_stamp}/{}/s3/aws4_request", s3.region);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let k_date = hmac_sha256(format!("AWS4{}", s3.secret_key).as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, s3.region.as_bytes());
    let k_service = hmac_sha256(&k_region, b"s3");
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let sig = hex::encode(hmac_sha256(&k_signing, string_to_sign.as_bytes()));
    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={sig}",
        s3.access_key
    );

    let mut req = client
        .request(method, full_url)
        .header("host", host_hdr)
        .header("x-amz-date", amz_date)
        .header("x-amz-content-sha256", payload_hash)
        .header("authorization", auth);
    if let Some(ct) = content_type {
        req = req.header("content-type", ct);
    }
    if !body.is_empty() {
        req = req.body(body.to_vec());
    }
    req.send()
        .await
        .map_err(|e| AppError::internal(format!("S3 请求失败: {e}")))
}

async fn s3_put_object(
    client: &reqwest::Client,
    s3: &S3Config,
    key: &str,
    mime: &str,
    body: &[u8],
) -> AppResult<()> {
    let resp = s3_signed_request(
        client,
        s3,
        reqwest::Method::PUT,
        &s3.bucket,
        key,
        Some(mime),
        body,
    )
    .await?;
    if !resp.status().is_success() {
        return Err(AppError::internal(format!("S3 上传失败: {}", resp.status())));
    }
    Ok(())
}

async fn s3_get_object(
    client: &reqwest::Client,
    s3: &S3Config,
    bucket: &str,
    key: &str,
) -> AppResult<Vec<u8>> {
    let resp = s3_signed_request(client, s3, reqwest::Method::GET, bucket, key, None, &[]).await?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(AppError::not_found("图片不存在"));
    }
    if !resp.status().is_success() {
        return Err(AppError::internal(format!("S3 读取失败: {}", resp.status())));
    }
    resp.bytes()
        .await
        .map(|b| b.to_vec())
        .map_err(|e| AppError::internal(format!("S3 读取流失败: {e}")))
}

async fn s3_delete_object(client: &reqwest::Client, s3: &S3Config, bucket: &str, key: &str) -> AppResult<()> {
    let resp = s3_signed_request(client, s3, reqwest::Method::DELETE, bucket, key, None, &[]).await?;
    if !resp.status().is_success() {
        return Err(AppError::internal(format!("S3 删除失败: {}", resp.status())));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires OPINION_STORAGE=s3, an isolated DATA_DIR and a disposable private bucket"]
    async fn screenshot_s3_round_trip() -> anyhow::Result<()> {
        let mut cfg = AppConfig::load()?;
        assert!(cfg.upload_opinions_to_s3);
        let db = DbPool::Sqlite(sqlx::SqlitePool::connect("sqlite::memory:").await?);
        db.init_schema(&cfg.root_dir).await?;
        let client = reqwest::Client::new();
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 2).write_to(&mut png, image::ImageFormat::Png)?;
        let bytes = png.into_inner();
        let (id, _, _) = stage_image(&cfg, &db, &client, bytes.clone()).await?;
        save_opinion(&db, "test", "test", "test", true, "test", "", "", &[id.clone()]).await?;
        cfg.upload_opinions_to_s3 = false;
        cfg.opinion_s3.as_mut().unwrap().bucket = "unused-bucket".into();
        assert_eq!(read_image(&cfg, &db, &client, &id).await?.1, bytes);
        delete_opinion(&db, "test").await?;
        let storage = cfg.opinion_s3.take();
        assert_eq!(cleanup_orphan_attachments(&cfg, &db, &client).await?, 0);
        db.execute("UPDATE opinion_attachments SET cleanup_after=0", &[])
            .await?;
        cfg.opinion_s3 = storage;
        assert_eq!(cleanup_orphan_attachments(&cfg, &db, &client).await?, 1);
        Ok(())
    }
}
