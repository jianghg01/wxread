//! 独立快照归档：把当前微信账号解密后的数据库（可选连同 msg 附件目录）复制到一个可离线打开的目录。
//!
//! 快照目录结构：
//!   <snapshot>/db_storage/...   明文 SQLite 数据库
//!   <snapshot>/msg/...          （仅 --with-media 时）附件原件（图片 .dat / 语音 / 视频 / 文件）
//!   <snapshot>/image_key.json   （可用时）图片解密密钥，便于快照独立预览图片
//!   <snapshot>/manifest.json    快照元信息
//!
//! 打开方式：wxread --db-dir <snapshot>\db_storage sessions / gui

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::wechat::WeChat;

#[derive(Clone, Debug, Serialize)]
pub struct SnapshotInfo {
    pub path: String,
    pub db_files: usize,
    pub media_files: usize,
    pub media_bytes: u64,
    pub with_media: bool,
    pub has_image_key: bool,
    pub created_at: String,
}

#[derive(Serialize)]
struct Manifest {
    format: &'static str,
    created_at: String,
    self_username: String,
    db_files: usize,
    with_media: bool,
    media_files: usize,
    media_bytes: u64,
    has_image_key: bool,
    hint: &'static str,
}

fn copy_file(src: &Path, dst: &Path) -> Result<u64> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(src, dst).with_context(|| format!("复制 {} 失败", src.display()))?;
    Ok(fs::metadata(dst).map(|m| m.len()).unwrap_or(0))
}

fn copy_dir_recursive(src: &Path, dst: &Path, files: &mut usize, bytes: &mut u64) -> Result<()> {
    if !src.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dst)?;
    for ent in fs::read_dir(src)? {
        let ent = ent?;
        let p = ent.path();
        let name = ent.file_name();
        let target = dst.join(&name);
        if p.is_dir() {
            copy_dir_recursive(&p, &target, files, bytes)?;
        } else if p.is_file() {
            let n = copy_file(&p, &target)?;
            *files += 1;
            *bytes += n;
        }
    }
    Ok(())
}

fn pick_output_dir(output: Option<&str>) -> Result<PathBuf> {
    let created_at = chrono::Local::now().format("%Y%m%d_%H%M%S").to_string();
    if let Some(o) = output {
        let p = PathBuf::from(o.trim().trim_matches('"'));
        if p.exists() {
            let empty = p.is_dir()
                && fs::read_dir(&p)
                    .map(|mut r| r.next().is_none())
                    .unwrap_or(false);
            if !empty {
                bail!("输出目录已存在且不为空：{}", p.display());
            }
        }
        return Ok(p);
    }
    let base = crate::config::state_dir().join("snapshots");
    let mut p = base.join(format!("wxread_snapshot_{}", created_at));
    let mut n = 2;
    while p.exists() {
        p = base.join(format!("wxread_snapshot_{}_{}", created_at, n));
        n += 1;
    }
    Ok(p)
}

pub fn create_snapshot(
    wx: &mut WeChat,
    with_media: bool,
    output: Option<&str>,
) -> Result<SnapshotInfo> {
    let out = pick_output_dir(output)?;
    fs::create_dir_all(&out).with_context(|| format!("创建 {} 失败", out.display()))?;
    let db_out = out.join("db_storage");

    let mut rels = wx.cache.rels();
    if rels.is_empty() {
        if let Ok(files) = crate::keys::collect_db_files(&wx.cache.db_dir) {
            rels = files.into_iter().map(|d| d.rel).collect();
            rels.sort();
        }
    }
    if rels.is_empty() {
        bail!("没有可归档的数据库（未找到密钥或目录为空）");
    }
    let mut db_files = 0usize;
    for rel in &rels {
        let Some(src) = wx.cache.get(rel) else {
            continue;
        };
        if !crate::cache::DbCache::is_plaintext_sqlite(&src) {
            continue;
        }
        // 快照里的库不依赖源库的 -wal / -shm
        let dst = db_out.join(rel.replace('\\', "/"));
        copy_file(&src, &dst)?;
        db_files += 1;
    }
    if db_files == 0 {
        let _ = fs::remove_dir_all(&out);
        bail!("没有成功解密的数据库可归档，请检查数据目录与密钥");
    }

    let mut media_files = 0usize;
    let mut media_bytes = 0u64;
    if with_media {
        if let Some(account_dir) = wx.cache.db_dir.parent() {
            let src_msg = account_dir.join("msg");
            if src_msg.is_dir() {
                copy_dir_recursive(
                    &src_msg,
                    &out.join("msg"),
                    &mut media_files,
                    &mut media_bytes,
                )?;
            }
        }
    }

    let mut has_image_key = false;
    if let Ok(k) = crate::imagekey::ensure_image_key(&wx.cache.db_dir) {
        if let Ok(text) = serde_json::to_string_pretty(&k) {
            if fs::write(out.join("image_key.json"), text).is_ok() {
                has_image_key = true;
            }
        }
    }

    let _ = wx.ensure_contacts();
    let self_username = wx.self_username.clone();
    let created = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let manifest = Manifest {
        format: "wxread-snapshot-v1",
        created_at: created.clone(),
        self_username,
        db_files,
        with_media,
        media_files,
        media_bytes,
        has_image_key,
        hint: "wxread --db-dir <快照目录>\\db_storage sessions / gui",
    };
    let mut f = fs::File::create(out.join("manifest.json"))?;
    f.write_all(serde_json::to_string_pretty(&manifest)?.as_bytes())?;

    Ok(SnapshotInfo {
        path: out.to_string_lossy().to_string(),
        db_files,
        media_files,
        media_bytes,
        with_media,
        has_image_key,
        created_at: created,
    })
}
