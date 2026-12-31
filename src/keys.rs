//! 密钥管理：收集数据库文件、读取/保存密钥、校验与交叉验证

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::crypto::{verify_enc_key, PAGE_SZ};
use crate::hexutil::{hex_decode, hex_encode};

pub type KeyStore = HashMap<String, KeyEntry>;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct KeyEntry {
    pub enc_key: String,
    pub salt: String,
    #[serde(default)]
    pub size_mb: f64,
}

#[derive(Clone, Debug)]
pub struct DbFile {
    /// 相对 db_storage 的路径，统一使用 `/`
    pub rel: String,
    #[allow(dead_code)]
    pub abs: PathBuf,
    pub size: u64,
    pub salt: String,
    pub page1: Vec<u8>,
}

pub fn normalize_rel(rel: &str) -> String {
    rel.replace('\\', "/")
}

fn walk(dir: &Path, base: &Path, out: &mut Vec<DbFile>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for ent in rd.flatten() {
        let p = ent.path();
        if p.is_dir() {
            walk(&p, base, out);
            continue;
        }
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.ends_with(".db") {
            continue;
        }
        let Ok(meta) = p.metadata() else { continue };
        if meta.len() < PAGE_SZ as u64 {
            continue;
        }
        let Ok(mut f) = fs::File::open(&p) else {
            continue;
        };
        let mut page1 = vec![0u8; PAGE_SZ];
        if f.read_exact(&mut page1).is_err() {
            continue;
        }
        let rel = p
            .strip_prefix(base)
            .map(|r| normalize_rel(&r.to_string_lossy()))
            .unwrap_or_else(|_| name.to_string());
        let salt = hex_encode(&page1[..16]);
        out.push(DbFile {
            rel,
            abs: p,
            size: meta.len(),
            salt,
            page1,
        });
    }
}

pub fn collect_db_files(db_dir: &Path) -> Result<Vec<DbFile>> {
    let mut out = Vec::new();
    walk(db_dir, db_dir, &mut out);
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(out)
}

pub fn load_keys(path: &Path) -> KeyStore {
    let mut out: KeyStore = HashMap::new();
    let Ok(text) = fs::read_to_string(path) else {
        return out;
    };
    let Ok(raw) = serde_json::from_str::<KeyStore>(&text) else {
        return out;
    };
    for (rel, entry) in raw {
        let mut e = entry;
        e.enc_key = e.enc_key.trim().to_ascii_lowercase();
        e.salt = e.salt.trim().to_ascii_lowercase();
        out.insert(normalize_rel(&rel), e);
    }
    out
}

/// 读取账号专属密钥文件；若专属文件不存在或为空/损坏（旧版本未按账号拆分），回退到全局 keys.json
pub fn load_keys_for(primary: &Path, legacy: &Path) -> KeyStore {
    if primary.exists() {
        let primary_keys = load_keys(primary);
        if !primary_keys.is_empty() || legacy == primary || !legacy.exists() {
            return primary_keys;
        }
        let legacy_keys = load_keys(legacy);
        if legacy_keys.is_empty() {
            primary_keys
        } else {
            legacy_keys
        }
    } else if legacy != primary && legacy.exists() {
        load_keys(legacy)
    } else {
        KeyStore::new()
    }
}

pub fn save_keys(path: &Path, keys: &KeyStore) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut sorted: Vec<(&String, &KeyEntry)> = keys.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    let map: serde_json::Map<String, serde_json::Value> = sorted
        .into_iter()
        .map(|(k, v)| (k.clone(), serde_json::to_value(v).unwrap()))
        .collect();
    fs::write(path, serde_json::to_string_pretty(&map)?)?;
    Ok(())
}

/// 校验一条密钥是否与某个数据库文件的 salt / page1 匹配
pub fn entry_matches_db(entry: &KeyEntry, db: &DbFile) -> bool {
    if !entry.salt.eq_ignore_ascii_case(&db.salt) {
        return false;
    }
    match hex_decode(&entry.enc_key) {
        Some(key) => verify_enc_key(&key, &db.page1),
        None => false,
    }
}

/// 用现有密钥库判断覆盖情况，返回 (有效密钥数, 仍缺失 salt 集合)
pub fn validate_coverage(keys: &KeyStore, db_files: &[DbFile]) -> (usize, HashSet<String>) {
    let mut ok = 0usize;
    let mut missing: HashSet<String> = HashSet::new();
    for db in db_files {
        let valid = keys
            .get(&db.rel)
            .map(|e| entry_matches_db(e, db))
            .unwrap_or(false);
        if valid {
            ok += 1;
        } else {
            missing.insert(db.salt.clone());
        }
    }
    (ok, missing)
}

/// 把 salt→enc_key 映射合并进 KeyStore（只保留校验通过的）
pub fn merge_salt_keys(
    keys: &mut KeyStore,
    db_files: &[DbFile],
    salt_keys: &HashMap<String, String>,
) -> usize {
    let mut added = 0usize;
    for db in db_files {
        if keys
            .get(&db.rel)
            .map(|e| entry_matches_db(e, db))
            .unwrap_or(false)
        {
            continue;
        }
        if let Some(k) = salt_keys.get(&db.salt) {
            if let Some(kb) = hex_decode(k) {
                if verify_enc_key(&kb, &db.page1) {
                    // 旧条目可能无效（密钥轮换或 salt 变化），直接覆盖而不是 or_insert 保留坏值
                    keys.insert(
                        db.rel.clone(),
                        KeyEntry {
                            enc_key: k.clone(),
                            salt: db.salt.clone(),
                            size_mb: (db.size as f64 / 1024.0 / 1024.0 * 10.0).round() / 10.0,
                        },
                    );
                    added += 1;
                }
            }
        }
    }
    added
}

/// 交叉验证：未匹配的 salt 尝试用已找到的密钥
pub fn cross_verify(db_files: &[DbFile], salt_keys: &mut HashMap<String, String>) {
    let known: Vec<String> = salt_keys.values().cloned().collect();
    if known.is_empty() {
        return;
    }
    for db in db_files {
        if salt_keys.contains_key(&db.salt) {
            continue;
        }
        for k in &known {
            if let Some(kb) = hex_decode(k) {
                if verify_enc_key(&kb, &db.page1) {
                    salt_keys.insert(db.salt.clone(), k.clone());
                    break;
                }
            }
        }
    }
}

/// 从 wechat-cli 的 all_keys.json 导入（返回 salt → enc_key）
pub fn import_wechat_cli_keys() -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Some(home) = dirs::home_dir() else {
        return out;
    };
    let ks = load_keys(&home.join(".wechat-cli").join("all_keys.json"));
    for (_rel, e) in ks {
        if !e.salt.is_empty() && !e.enc_key.is_empty() {
            out.insert(e.salt, e.enc_key);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{KEY_SZ, RESERVE_SZ, SALT_SZ};
    use hmac::{Hmac, Mac};
    use sha2::Sha512;

    /// 构造一个 HMAC 校验能通过的假 page1
    fn make_page1(enc_key_hex: &str) -> (String, Vec<u8>) {
        let key = hex_decode(enc_key_hex).unwrap();
        let salt = [0xABu8; SALT_SZ];
        let mut mac_salt = [0u8; SALT_SZ];
        for i in 0..SALT_SZ {
            mac_salt[i] = salt[i] ^ 0x3a;
        }
        let prf = |data: &[u8]| -> [u8; 64] {
            let mut m = <Hmac<Sha512> as Mac>::new_from_slice(&key).unwrap();
            m.update(data);
            let out = m.finalize().into_bytes();
            let mut r = [0u8; 64];
            r.copy_from_slice(&out);
            r
        };
        let mut sb = mac_salt.to_vec();
        sb.extend_from_slice(&1u32.to_be_bytes());
        let u1 = prf(&sb);
        let u2 = prf(&u1);
        let mut mac_key = [0u8; KEY_SZ];
        for i in 0..KEY_SZ {
            mac_key[i] = u1[i] ^ u2[i];
        }
        let mut page = vec![0u8; PAGE_SZ];
        page[..SALT_SZ].copy_from_slice(&salt);
        let mut m = <Hmac<Sha512> as Mac>::new_from_slice(&mac_key).unwrap();
        m.update(&page[SALT_SZ..PAGE_SZ - RESERVE_SZ + 16]);
        m.update(&1u32.to_le_bytes());
        let tag = m.finalize().into_bytes();
        page[PAGE_SZ - 64..].copy_from_slice(&tag);
        (hex_encode(&salt), page)
    }

    #[test]
    fn merge_replaces_invalid_entry() {
        let good_key = "11".repeat(32);
        let (salt, page1) = make_page1(&good_key);
        let db = DbFile {
            rel: "message/message_0.db".to_string(),
            abs: std::path::PathBuf::from("unused"),
            size: PAGE_SZ as u64,
            salt: salt.clone(),
            page1,
        };
        let mut ks: KeyStore = HashMap::new();
        ks.insert(
            db.rel.clone(),
            KeyEntry {
                enc_key: "00".repeat(32),
                salt: "ffff".to_string(),
                size_mb: 0.0,
            },
        );
        let mut salt_keys = HashMap::new();
        salt_keys.insert(salt, good_key.clone());
        assert_eq!(
            merge_salt_keys(&mut ks, std::slice::from_ref(&db), &salt_keys),
            1
        );
        assert!(entry_matches_db(ks.get(&db.rel).unwrap(), &db));
        assert_eq!(ks.get(&db.rel).unwrap().enc_key, good_key);
        // 已有效的不重复计数/覆盖
        assert_eq!(merge_salt_keys(&mut ks, &[db], &salt_keys), 0);
    }

    #[test]
    fn load_keys_for_falls_back_when_primary_empty() {
        let dir = std::env::temp_dir().join(format!("wxread_keys_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let primary = dir.join("keys_new_account.json");
        let legacy = dir.join("keys.json");
        fs::write(&primary, "").unwrap();
        let mut legacy_map: KeyStore = HashMap::new();
        legacy_map.insert(
            "message/message_0.db".to_string(),
            KeyEntry {
                enc_key: "11".repeat(32),
                salt: "ab".repeat(16),
                size_mb: 1.0,
            },
        );
        save_keys(&legacy, &legacy_map).unwrap();
        let loaded = load_keys_for(&primary, &legacy);
        assert_eq!(loaded.len(), 1);
        assert!(loaded.contains_key("message/message_0.db"));
        // 专属文件非空时只读专属文件，不与旧全局文件合并
        let mut primary_map: KeyStore = HashMap::new();
        primary_map.insert(
            "contact/contact.db".to_string(),
            KeyEntry {
                enc_key: "22".repeat(32),
                salt: "cd".repeat(16),
                size_mb: 2.0,
            },
        );
        save_keys(&primary, &primary_map).unwrap();
        let loaded = load_keys_for(&primary, &legacy);
        assert_eq!(loaded.len(), 1);
        assert!(loaded.contains_key("contact/contact.db"));
        assert!(!loaded.contains_key("message/message_0.db"));
        let _ = fs::remove_dir_all(&dir);
    }
}
