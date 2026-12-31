//! 配置与微信数据目录自动探测

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone)]
pub struct Config {
    pub db_dir: PathBuf,
    pub keys_file: PathBuf,
    pub cache_dir: PathBuf,
    #[allow(dead_code)]
    pub state_dir: PathBuf,
}

#[derive(Serialize, Deserialize, Default)]
struct StateConfig {
    #[serde(default)]
    db_dir: String,
}

pub fn state_dir() -> PathBuf {
    if let Ok(v) = std::env::var("WXREAD_HOME") {
        let v = v.trim();
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".wxread")
}

fn read_db_dir_from_json(path: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(path).ok()?;
    let cfg: StateConfig = serde_json::from_str(&text).ok()?;
    if cfg.db_dir.trim().is_empty() {
        return None;
    }
    let p = PathBuf::from(cfg.db_dir.trim());
    if p.is_dir() {
        Some(p)
    } else {
        None
    }
}

/// 将探测到的 db_storage 路径列表挑出最新的一个（按 message 目录 mtime）
fn pick_best(candidates: Vec<PathBuf>) -> Option<PathBuf> {
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for c in candidates {
        let probe = if c.join("message").is_dir() {
            c.join("message")
        } else {
            c.clone()
        };
        let mt = fs::metadata(&probe)
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        match &best {
            Some((t, _)) if *t >= mt => {}
            _ => best = Some((mt, c)),
        }
    }
    best.map(|(_, p)| p)
}

fn scan_root_for_db_storage(root: &Path, out: &mut Vec<PathBuf>) {
    if !root.is_dir() {
        return;
    }
    // root/xwechat_files/*/db_storage 或 root/*/db_storage
    for sub in ["xwechat_files", ""] {
        let base = if sub.is_empty() {
            root.to_path_buf()
        } else {
            root.join(sub)
        };
        let Ok(rd) = fs::read_dir(&base) else {
            continue;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            let db = p.join("db_storage");
            if db.is_dir() {
                out.push(db);
            }
        }
    }
}

/// 扫描本机所有微信账号的 db_storage 目录（按 message 目录时间从新到旧排序）
pub fn scan_db_dirs() -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();

    if cfg!(windows) {
        // 1) %APPDATA%\Tencent\xwechat\config\*.ini 里存的是数据根目录
        if let Ok(appdata) = std::env::var("APPDATA") {
            let config_dir = PathBuf::from(appdata)
                .join("Tencent")
                .join("xwechat")
                .join("config");
            if let Ok(rd) = fs::read_dir(&config_dir) {
                for ent in rd.flatten() {
                    if ent.path().extension().and_then(|e| e.to_str()) != Some("ini") {
                        continue;
                    }
                    if let Ok(bytes) = fs::read(ent.path()) {
                        let text = String::from_utf8_lossy(&bytes).trim().to_string();
                        if text.is_empty()
                            || text.contains('\n')
                            || text.contains('\r')
                            || text.contains('\0')
                        {
                            continue;
                        }
                        scan_root_for_db_storage(Path::new(&text), &mut candidates);
                    }
                }
            }
        }
        if let Some(home) = dirs::home_dir() {
            scan_root_for_db_storage(&home, &mut candidates);
            if let Some(docs) = dirs::document_dir() {
                scan_root_for_db_storage(&docs, &mut candidates);
            }
        }
    } else if cfg!(target_os = "macos") {
        if let Some(home) = dirs::home_dir() {
            let base =
                home.join("Library/Containers/com.tencent.xinWeChat/Data/Documents/xwechat_files");
            if let Ok(rd) = fs::read_dir(&base) {
                for ent in rd.flatten() {
                    let db = ent.path().join("db_storage");
                    if db.is_dir() {
                        candidates.push(db);
                    }
                }
            }
        }
    } else {
        if let Some(home) = dirs::home_dir() {
            let base = home.join("Documents/xwechat_files");
            if let Ok(rd) = fs::read_dir(&base) {
                for ent in rd.flatten() {
                    let db = ent.path().join("db_storage");
                    if db.is_dir() {
                        candidates.push(db);
                    }
                }
            }
            let old = home.join(".local/share/weixin/data/db_storage");
            if old.is_dir() {
                candidates.push(old);
            }
        }
    }

    // 去重
    let mut uniq: Vec<PathBuf> = Vec::new();
    for c in candidates {
        if !c.join("message").is_dir() {
            continue;
        }
        let key = c.to_string_lossy().to_lowercase();
        if !uniq
            .iter()
            .any(|u| u.to_string_lossy().to_lowercase() == key)
        {
            uniq.push(c);
        }
    }
    uniq.sort_by(|a, b| {
        let ma = fs::metadata(a.join("message"))
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let mb = fs::metadata(b.join("message"))
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        mb.cmp(&ma)
    });
    uniq
}

/// 自动探测微信 4.x 的 db_storage 目录（多个账号时选最近活跃的一个）
pub fn auto_detect_db_dir() -> Option<PathBuf> {
    pick_best(scan_db_dirs())
}

/// 按账号隔离密钥文件：不同微信账号库名相同但密钥不同，不能共用一份 keys.json。
/// 旧版全局 `keys.json` 作为 fallback，保证升级前已提取的账号密钥继续可用。
fn account_keys_file(state: &Path, db_dir: &Path) -> PathBuf {
    if let Some(parent) = db_dir.parent() {
        if parent.starts_with(state.join("snapshots")) {
            return state.join("keys.json");
        }
        if let Some(name) = parent.file_name().and_then(|s| s.to_str()) {
            let clean: String = name
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            if !clean.is_empty() && clean != "xwechat_files" {
                return state.join(format!("keys_{}.json", clean));
            }
        }
    }
    state.join("keys.json")
}

pub fn load(db_dir_override: Option<&str>) -> Result<Config> {
    let state = state_dir();
    let cache_dir = state.join("cache");

    let mut db_dir: Option<PathBuf> = db_dir_override.map(|s| PathBuf::from(s.trim_matches('"')));
    if let Some(p) = &db_dir {
        if !p.is_dir() {
            anyhow::bail!("指定的微信数据目录不存在: {}", p.display());
        }
    }
    if db_dir.is_none() {
        db_dir = read_db_dir_from_json(&state.join("config.json"));
    }
    if db_dir.is_none() {
        if let Some(home) = dirs::home_dir() {
            db_dir = read_db_dir_from_json(&home.join(".wechat-cli").join("config.json"));
        }
    }
    if db_dir.is_none() {
        db_dir = auto_detect_db_dir();
    }
    let mut db_dir = db_dir
        .context("未找到微信数据目录（db_storage）。请用 --db-dir 指定，或运行 wxread init")?;
    // 允许把快照根目录（包含 db_storage/ 与 msg/）直接传给 --db-dir
    if !db_dir.join("message").is_dir() && db_dir.join("db_storage").join("message").is_dir() {
        db_dir = db_dir.join("db_storage");
    }
    let keys_file = account_keys_file(&state, &db_dir);
    Ok(Config {
        db_dir,
        keys_file,
        cache_dir,
        state_dir: state,
    })
}

/// 直接为某个已有的 db_storage 目录构建配置（用于 GUI 切换账号，不写入配置）
pub fn load_for_dir(db_dir: &Path) -> Result<Config> {
    if !db_dir.is_dir() {
        anyhow::bail!("目录不存在: {}", db_dir.display());
    }
    let mut db_dir = db_dir.to_path_buf();
    // 允许传快照根目录（包含 db_storage/ 与 msg/）
    if !db_dir.join("message").is_dir() && db_dir.join("db_storage").join("message").is_dir() {
        db_dir = db_dir.join("db_storage");
    }
    if !db_dir.join("message").is_dir() {
        anyhow::bail!("不是有效的微信 db_storage 目录: {}", db_dir.display());
    }
    let state = state_dir();
    let keys_file = account_keys_file(&state, &db_dir);
    Ok(Config {
        db_dir,
        keys_file,
        cache_dir: state.join("cache"),
        state_dir: state,
    })
}

pub fn save_db_dir(db_dir: &Path) -> Result<()> {
    let state = state_dir();
    fs::create_dir_all(&state)?;
    let cfg = StateConfig {
        db_dir: db_dir.to_string_lossy().to_string(),
    };
    fs::write(
        state.join("config.json"),
        serde_json::to_string_pretty(&cfg)?,
    )?;
    Ok(())
}

/// 从已有 wechat-cli 的配置探测（返回可用的 db_dir）
pub fn wechat_cli_db_dir() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    read_db_dir_from_json(&home.join(".wechat-cli").join("config.json"))
}

/// 微信账号目录名（如 wxid_demo_ab12）→ 自身 username 候选
pub fn self_username_candidates(db_dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let Some(account_dir) = db_dir
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
    else {
        return out;
    };
    // 形如 name_82b1：去掉尾部 _[0-9a-fA-F]{4,}
    if let Some(pos) = account_dir.rfind('_') {
        let suffix = &account_dir[pos + 1..];
        if suffix.len() >= 4 && suffix.chars().all(|c| c.is_ascii_hexdigit()) {
            out.push(account_dir[..pos].to_string());
        }
    }
    out.push(account_dir.to_string());
    out
}
