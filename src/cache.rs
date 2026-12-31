//! 解密数据库缓存：按 mtime/大小判断是否过期，变更后重新解密并补 WAL

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::Result;
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};

use crate::crypto::{decrypt_wal, full_decrypt};
use crate::keys::{normalize_rel, KeyStore};

#[derive(Serialize, Deserialize, Clone, Debug)]
struct CacheMeta {
    db_mt: u64,
    db_len: u64,
    wal_mt: u64,
    path: String,
}

pub struct DbCache {
    pub db_dir: PathBuf,
    pub cache_dir: PathBuf,
    keys: KeyStore,
    meta: HashMap<String, CacheMeta>,
    meta_path: PathBuf,
}

fn mtime_nanos(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

impl DbCache {
    pub fn new(db_dir: &Path, cache_dir: &Path, keys: KeyStore) -> Self {
        fs::create_dir_all(cache_dir).ok();
        let meta_path = cache_dir.join("_mtimes.json");
        let mut meta: HashMap<String, CacheMeta> = HashMap::new();
        if let Ok(text) = fs::read_to_string(&meta_path) {
            if let Ok(mut m) = serde_json::from_str::<HashMap<String, CacheMeta>>(&text) {
                // 旧版 meta 以 rel 为键，多账号共享缓存目录时可能串号；只保留新格式（账号目录|rel）
                m.retain(|k, _| k.contains('|'));
                meta = m;
            }
        }
        DbCache {
            db_dir: db_dir.to_path_buf(),
            cache_dir: cache_dir.to_path_buf(),
            keys,
            meta,
            meta_path,
        }
    }

    #[allow(dead_code)]
    pub fn upsert_key(&mut self, rel: &str, entry: crate::keys::KeyEntry) {
        self.keys.insert(normalize_rel(rel), entry);
    }

    fn save_meta(&self) {
        if let Ok(text) = serde_json::to_string(&self.meta) {
            let _ = fs::write(&self.meta_path, text);
        }
    }

    fn source_id(&self) -> String {
        self.db_dir
            .to_string_lossy()
            .replace('\\', "/")
            .to_lowercase()
    }

    fn meta_key(&self, rel: &str) -> String {
        format!("{}|{}", self.source_id(), rel)
    }

    fn cache_path(&self, rel: &str) -> PathBuf {
        let mut h = Md5::new();
        // 缓存目录是多账号共用的，必须把账号数据目录也纳入哈希，避免同名库串号
        h.update(self.source_id().as_bytes());
        h.update([0u8]);
        h.update(rel.as_bytes());
        let digest = h.finalize();
        let hex: String = digest
            .iter()
            .take(6)
            .map(|b| format!("{:02x}", b))
            .collect();
        self.cache_dir.join(format!("{}.db", hex))
    }

    /// 数据库文件是否已经是未加密的明文 SQLite（快照归档或手工导出）
    pub fn is_plaintext_sqlite(path: &Path) -> bool {
        use std::io::Read;
        let Ok(mut f) = fs::File::open(path) else {
            return false;
        };
        let mut head = [0u8; 16];
        f.read_exact(&mut head).is_ok() && &head == b"SQLite format 3\0"
    }

    /// 已缓存的全部库相对路径（用于制作快照）
    pub fn rels(&self) -> Vec<String> {
        let mut v: Vec<String> = self.keys.keys().cloned().collect();
        v.sort();
        v
    }

    /// 获取解密后的数据库文件路径；明文快照直接返回原文件，密钥缺失或文件不存在返回 None
    pub fn get(&mut self, rel: &str) -> Option<PathBuf> {
        let rel = normalize_rel(rel);
        let db_path = self.db_dir.join(&rel);
        if !db_path.is_file() {
            return None;
        }
        if Self::is_plaintext_sqlite(&db_path) {
            return Some(db_path);
        }
        let entry = self.keys.get(&rel)?;
        let db_mt = mtime_nanos(&db_path);
        let db_len = fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);
        let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
        let wal_mt = if wal_path.exists() {
            mtime_nanos(&wal_path)
        } else {
            0
        };

        let mkey = self.meta_key(&rel);
        if let Some(m) = self.meta.get(&mkey) {
            if m.db_mt == db_mt
                && m.db_len == db_len
                && m.wal_mt == wal_mt
                && Path::new(&m.path).exists()
            {
                return Some(PathBuf::from(&m.path));
            }
        }

        // 缓存文件名带 salt 前缀，避免 salt 变化后复用旧缓存
        let salt6: String = entry.salt.chars().take(8).collect();
        let out_path = self
            .cache_path(&rel)
            .with_extension(format!("{}.db", salt6));
        if let Err(e) = full_decrypt(&db_path, &out_path, &entry.enc_key) {
            eprintln!("[wxread] 解密 {} 失败: {:#}", rel, e);
            return None;
        }
        if wal_path.exists() {
            let _ = decrypt_wal(&wal_path, &out_path, &entry.enc_key);
        }
        self.meta.insert(
            mkey,
            CacheMeta {
                db_mt,
                db_len,
                wal_mt,
                path: out_path.to_string_lossy().to_string(),
            },
        );
        self.save_meta();
        Some(out_path)
    }

    #[allow(dead_code)]
    pub fn ensure_cache_dir(&self) -> Result<()> {
        fs::create_dir_all(&self.cache_dir)?;
        Ok(())
    }
}

/// 判断一个数据目录是否为明文 SQLite 快照（无需密钥即可读取）
pub fn dir_is_plaintext(db_dir: &Path) -> bool {
    let msg_dir = db_dir.join("message");
    if let Ok(rd) = fs::read_dir(&msg_dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_file()
                && p.extension().and_then(|s| s.to_str()) == Some("db")
                && DbCache::is_plaintext_sqlite(&p)
            {
                return true;
            }
        }
    }
    let session = db_dir.join("session").join("session.db");
    DbCache::is_plaintext_sqlite(&session)
}

pub fn cache_clear(cache_dir: &Path) {
    if let Ok(rd) = fs::read_dir(cache_dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()) == Some("db")
                || p.file_name().and_then(|s| s.to_str()) == Some("_mtimes.json")
            {
                let _ = fs::remove_file(p);
            }
        }
    }
}
