//! 微信图片密钥探测与缓存。
//!
//! 微信 4.x 的图片密钥由当前登录配置里的 `cfg_dword` 和本人 `wxid` 派生：
//!   image_aes_key = MD5(decimal(cfg_dword) + wxid) 的前 16 个十六进制字符（即 16 字节 ASCII）
//!   image_xor_key = cfg_dword 的低 8 位
//!
//! cfg_dword 可以在已登录的 Weixin.exe 内存中定位，也可从 `%APPDATA%/Tencent/xwechat/.../kvcomm/key_<dword>_*.statistic`
//! 文件名中读取；密钥必须用当前账号目录下的真实 .dat 文件验证通过后才会写入缓存。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Result};
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};

use crate::media::{decrypt_dat_plain, image_ext};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageKey {
    pub aes_key: String,
    pub xor_key: u8,
    pub cfg_dword: u32,
    #[serde(default)]
    pub wxid: String,
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default)]
    pub account: String,
}

static KEY_MEM: OnceLock<Mutex<HashMap<String, ImageKey>>> = OnceLock::new();
static KEY_FAIL: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
/// 失败只短暂缓存，微信登录恢复或重新配置后无需重启程序即可再次探测
const FAIL_CACHE_TTL: Duration = Duration::from_secs(30);

fn mem_cache() -> &'static Mutex<HashMap<String, ImageKey>> {
    KEY_MEM.get_or_init(|| Mutex::new(HashMap::new()))
}

fn fail_cache() -> &'static Mutex<HashMap<String, Instant>> {
    KEY_FAIL.get_or_init(|| Mutex::new(HashMap::new()))
}

fn now_ts() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn md5_hex_str(s: &str) -> String {
    let mut h = Md5::new();
    h.update(s.as_bytes());
    let out = h.finalize();
    let mut s = String::with_capacity(32);
    for b in out {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

/// 根据 cfg_dword 与 wxid 派生 AES 密钥字符串（16 个 ASCII 十六进制字符）
pub fn derive_aes_key(cfg_dword: u32, wxid: &str) -> String {
    md5_hex_str(&format!("{}{}", cfg_dword, wxid))[..16].to_string()
}

fn account_root(db_dir: &Path) -> Option<PathBuf> {
    if db_dir.file_name().and_then(|s| s.to_str()) == Some("db_storage") {
        db_dir.parent().map(|p| p.to_path_buf())
    } else {
        db_dir.parent().map(|p| p.to_path_buf())
    }
}

fn account_label(db_dir: &Path) -> String {
    db_dir
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("default")
        .to_string()
}

fn keys_file() -> PathBuf {
    crate::config::state_dir().join("image_keys.json")
}

fn load_disk_map() -> HashMap<String, ImageKey> {
    let p = keys_file();
    let Ok(text) = std::fs::read_to_string(&p) else {
        return HashMap::new();
    };
    serde_json::from_str::<HashMap<String, ImageKey>>(&text).unwrap_or_default()
}

fn save_disk_key(label: &str, key: &ImageKey) {
    let mut map = load_disk_map();
    map.insert(label.to_string(), key.clone());
    let p = keys_file();
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string_pretty(&map) {
        let _ = std::fs::write(p, text);
    }
}

/// 收集可用于验证密钥的 .dat 样本（图片附件目录里的 V2 文件）
fn collect_probes(db_dir: &Path) -> Vec<PathBuf> {
    let Some(root) = account_root(db_dir) else {
        return Vec::new();
    };
    let attach = root.join("msg").join("attach");
    let mut out = Vec::new();
    fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if depth > 5 || out.len() >= 12 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for ent in rd.flatten() {
            if out.len() >= 12 {
                return;
            }
            let p = ent.path();
            if p.is_dir() {
                if p.file_name().and_then(|s| s.to_str()) == Some("Img") || depth < 2 {
                    walk(&p, depth + 1, out);
                }
            } else if p.extension().and_then(|s| s.to_str()) == Some("dat") {
                let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if !name.ends_with("_t.dat") && name.ends_with(".dat") {
                    if let Ok(meta) = std::fs::metadata(&p) {
                        if meta.len() >= 40 && meta.len() <= 4 * 1024 * 1024 {
                            if let Ok(mut f) = std::fs::File::open(&p) {
                                use std::io::Read;
                                let mut head = [0u8; 6];
                                if f.read_exact(&mut head).is_ok() {
                                    // 只有 V2 图片真正依赖 ImageKey；V1/旧版 XOR 不需要密钥即可解密
                                    if &head == b"\x07\x08\x56\x32\x08\x07" {
                                        out.push(p);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    walk(&attach, 0, &mut out);
    out
}

fn key_works_for_probes(key: &ImageKey, probes: &[PathBuf]) -> bool {
    for p in probes.iter().take(3) {
        let Ok(data) = std::fs::read(p) else { continue };
        // 只验证解密本身，不触发 wxgf 的 ffmpeg 转码：没有 ffmpeg 的机器也能正常提取/使用图片密钥
        if let Ok(plain) = decrypt_dat_plain(&data, key) {
            if image_ext(&plain).is_some() || plain.starts_with(b"wxgf") {
                return true;
            }
        }
    }
    false
}

fn username_candidates(db_dir: &Path, extra: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |s: String| {
        let s = s.trim().to_string();
        if !s.is_empty()
            && s.len() <= 64
            && s.chars().all(|c| c.is_ascii() && !c.is_whitespace())
            && !out.contains(&s)
        {
            out.push(s);
        }
    };
    for e in extra {
        push(e.clone());
    }
    for c in crate::config::self_username_candidates(db_dir) {
        push(c);
    }
    if let Some(root) = account_root(db_dir) {
        if let Some(name) = root.file_name().and_then(|s| s.to_str()) {
            push(name.to_string());
        }
    }
    out
}

/// 从 kvcomm 文件名中收集候选 cfg_dword
fn kvcomm_candidates(db_dir: &Path) -> Vec<u32> {
    let mut files: Vec<(u64, u32)> = Vec::new();
    fn scan_dir(dir: &Path, depth: usize, out: &mut Vec<(u64, u32)>) {
        if depth > 4 || out.len() > 200 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_dir() {
                scan_dir(&p, depth + 1, out);
            } else if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                if let Some(rest) = name.strip_prefix("key_") {
                    let num: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                    if !num.is_empty() {
                        if let Ok(v) = num.parse::<u32>() {
                            let mt = std::fs::metadata(&p)
                                .and_then(|m| m.modified())
                                .ok()
                                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                .map(|d| d.as_secs())
                                .unwrap_or(0);
                            out.push((mt, v));
                        }
                    }
                }
            }
        }
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        scan_dir(
            &PathBuf::from(appdata).join("Tencent").join("xwechat"),
            0,
            &mut files,
        );
    }
    if let Some(root) = account_root(db_dir) {
        scan_dir(&root.join("kvcomm"), 0, &mut files);
        scan_dir(&root.join("net").join("kvcomm"), 0, &mut files);
    }
    files.sort_by_key(|x| std::cmp::Reverse(x.0));
    let mut out = Vec::new();
    for (_, v) in files {
        if !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

#[cfg(windows)]
mod memscan {
    use std::ffi::c_void;
    use std::mem::size_of;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, MODULEENTRY32W, TH32CS_SNAPMODULE,
        TH32CS_SNAPMODULE32,
    };
    use windows_sys::Win32::System::Threading::OpenProcess;

    const PROCESS_VM_READ: u32 = 0x0010;
    const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
    const CHUNK: usize = 8 * 1024 * 1024;
    const OVERLAP: usize = 64;

    unsafe fn read_mem(h: HANDLE, addr: usize, buf: &mut [u8]) -> bool {
        let mut got: usize = 0;
        ReadProcessMemory(
            h,
            addr as *const c_void,
            buf.as_mut_ptr() as *mut c_void,
            buf.len(),
            &mut got,
        ) != 0
            && got == buf.len()
    }

    unsafe fn read_u64(h: HANDLE, addr: usize) -> Option<u64> {
        if addr < 0x10000 {
            return None;
        }
        let mut b = [0u8; 8];
        if read_mem(h, addr, &mut b) {
            Some(u64::from_le_bytes(b))
        } else {
            None
        }
    }

    unsafe fn read_u32(h: HANDLE, addr: usize) -> Option<u32> {
        if addr < 0x10000 {
            return None;
        }
        let mut b = [0u8; 4];
        if read_mem(h, addr, &mut b) {
            Some(u32::from_le_bytes(b))
        } else {
            None
        }
    }

    unsafe fn find_module(pid: u32, want: &str) -> Option<(u64, usize)> {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid);
        if snap.is_null() {
            return None;
        }
        let mut me: MODULEENTRY32W = std::mem::zeroed();
        me.dwSize = size_of::<MODULEENTRY32W>() as u32;
        let mut found = None;
        if Module32FirstW(snap, &mut me) != 0 {
            loop {
                let len = me
                    .szModule
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(me.szModule.len());
                let name = String::from_utf16_lossy(&me.szModule[..len]);
                if name.eq_ignore_ascii_case(want) {
                    found = Some((me.modBaseAddr as usize as u64, me.modBaseSize as usize));
                    break;
                }
                if Module32NextW(snap, &mut me) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        found
    }

    unsafe fn parse_cfg_string(h: HANDLE, cfg_addr: u64) -> Option<String> {
        // std::string: inline char[16] at +0, size at +16, cap at +24
        let base = cfg_addr as usize + 0x48;
        let mut raw = [0u8; 32];
        if !read_mem(h, base, &mut raw) {
            return None;
        }
        let len = u64::from_le_bytes(raw[16..24].try_into().ok()?).min(64) as usize;
        let cap = u64::from_le_bytes(raw[24..32].try_into().ok()?);
        if !(3..=64).contains(&len) {
            return None;
        }
        let bytes = if cap <= 15 {
            raw[..len].to_vec()
        } else {
            let ptr = u64::from_le_bytes(raw[0..8].try_into().ok()?) as usize;
            let mut b = vec![0u8; len];
            if !read_mem(h, ptr, &mut b) {
                return None;
            }
            b
        };
        if bytes.iter().all(|c| c.is_ascii_graphic()) {
            Some(String::from_utf8_lossy(&bytes).to_string())
        } else {
            None
        }
    }

    fn scan_module(h: HANDLE, base: u64, size: usize, out: &mut Vec<(u32, String)>) {
        const LANDMARK: &[u8] = b"global_config";
        let mut buf = vec![0u8; CHUNK + OVERLAP];
        let mut off: usize = 0;
        while off < size {
            let take = CHUNK.min(size - off);
            let start = off.saturating_sub(OVERLAP);
            let pre = off - start;
            if pre > 0
                && off >= OVERLAP
                && !(unsafe { read_mem(h, (base as usize) + start, &mut buf[..pre]) })
            {
                off += take;
                continue;
            }
            let ok = unsafe { read_mem(h, (base as usize) + off, &mut buf[pre..pre + take]) };
            if ok {
                let end = pre + take;
                let hay = &buf[..end];
                let mut idx = 0usize;
                while idx + LANDMARK.len() <= hay.len() {
                    let Some(pos) = hay[idx..]
                        .windows(LANDMARK.len())
                        .position(|w| w == LANDMARK)
                    else {
                        break;
                    };
                    let p = idx + pos;
                    idx = p + 1;
                    if p + 28 > hay.len() {
                        continue;
                    }
                    let size_field =
                        u32::from_le_bytes([hay[p + 16], hay[p + 17], hay[p + 18], hay[p + 19]]);
                    let cap_field =
                        u32::from_le_bytes([hay[p + 24], hay[p + 25], hay[p + 26], hay[p + 27]]);
                    if size_field != 13 || (cap_field & 0xF) != 0xF {
                        continue;
                    }
                    let abs_pos = (base as usize) + start + p + 16;
                    for back in [0x130usize, 0x138] {
                        let Some(v18) = (unsafe { read_u64(h, abs_pos.wrapping_sub(back)) }) else {
                            continue;
                        };
                        let Some(cfg) = (unsafe { read_u64(h, (v18 as usize).wrapping_add(0x68)) })
                        else {
                            continue;
                        };
                        let Some(d) = (unsafe { read_u32(h, (cfg as usize).wrapping_add(0x40)) })
                        else {
                            continue;
                        };
                        if d == 0 || d == u32::MAX {
                            continue;
                        }
                        let wxid = unsafe { parse_cfg_string(h, cfg) }.unwrap_or_default();
                        if !out.iter().any(|(x, _)| *x == d) {
                            out.push((d, wxid));
                        }
                    }
                }
            }
            off += take;
        }
    }

    pub fn extract_cfgs() -> Vec<(u32, String)> {
        let mut out = Vec::new();
        for (pid, _mem) in crate::keyscan::list_weixin_pids().into_iter().take(3) {
            unsafe {
                let h = OpenProcess(PROCESS_VM_READ | PROCESS_QUERY_INFORMATION, 0, pid);
                if h.is_null() {
                    continue;
                }
                if let Some((base, size)) = find_module(pid, "Weixin.dll") {
                    scan_module(h, base, size, &mut out);
                }
                CloseHandle(h);
            }
            if !out.is_empty() {
                break;
            }
        }
        out
    }
}

#[cfg(not(windows))]
mod memscan {
    pub fn extract_cfgs() -> Vec<(u32, String)> {
        Vec::new()
    }
}

fn validate_and_save(db_dir: &Path, key: &ImageKey, probes: &[PathBuf]) -> bool {
    if !key_works_for_probes(key, probes) {
        return false;
    }
    let label = account_label(db_dir);
    let mut k = key.clone();
    k.account = label.clone();
    if k.updated_at == 0 {
        k.updated_at = now_ts();
    }
    save_disk_key(&label, &k);
    true
}

/// 主动探测当前配置账号的图片密钥（可选手动传 cfg_dword），并写入缓存
pub fn detect_and_save(db_dir: &Path, manual_code: Option<u32>) -> Result<ImageKey> {
    let probes = collect_probes(db_dir);
    if probes.is_empty() {
        bail!("未找到可验证的图片附件（.dat），请确认微信数据目录包含 msg\\attach\\...\\Img");
    }
    let cfg_from_mem = memscan::extract_cfgs();
    let mut dwords: Vec<u32> = Vec::new();
    let mut extra_wxids: Vec<String> = Vec::new();
    if let Some(c) = manual_code {
        dwords.push(c);
    }
    for (d, w) in &cfg_from_mem {
        if !dwords.contains(d) {
            dwords.push(*d);
        }
        if !w.is_empty() && !extra_wxids.contains(w) {
            extra_wxids.push(w.clone());
        }
    }
    for c in kvcomm_candidates(db_dir) {
        if !dwords.contains(&c) {
            dwords.push(c);
        }
    }
    if dwords.is_empty() {
        bail!("未能从微信进程或 kvcomm 缓存中找到图片配置参数，请确保电脑版微信已登录");
    }
    let wxids = username_candidates(db_dir, &extra_wxids);
    for d in &dwords {
        for w in &wxids {
            let key = ImageKey {
                aes_key: derive_aes_key(*d, w),
                xor_key: (*d & 0xff) as u8,
                cfg_dword: *d,
                wxid: w.clone(),
                updated_at: now_ts(),
                account: account_label(db_dir),
            };
            if validate_and_save(db_dir, &key, &probes) {
                return Ok(key);
            }
        }
    }
    bail!(
        "图片密钥验证未通过：当前配置的账号目录（{}）与已登录微信号不一致，或该账号的图片密钥已失效。请在电脑版微信登录对应账号后重试，或执行 wxread image-key --code <数字>",
        account_label(db_dir)
    )
}

fn load_snapshot_key(db_dir: &Path) -> Option<ImageKey> {
    let root = account_root(db_dir)?;
    let p = root.join("image_key.json");
    let text = std::fs::read_to_string(p).ok()?;
    serde_json::from_str::<ImageKey>(&text).ok()
}

fn load_cached_valid(db_dir: &Path, probes: &[PathBuf]) -> Option<ImageKey> {
    let candidates = [
        load_snapshot_key(db_dir),
        load_disk_map().get(&account_label(db_dir)).cloned(),
    ];
    candidates
        .into_iter()
        .flatten()
        .find(|k| key_works_for_probes(k, probes))
}

/// 获取当前配置账号的图片密钥；优先读缓存/快照内密钥，失效则重新探测。
/// 成功结果进程内长期缓存；失败结果只缓存 30 秒，避免每次请求重复扫描，同时允许登录后自动恢复。
pub fn ensure_image_key(db_dir: &Path) -> Result<ImageKey> {
    let cache_key = db_dir.to_string_lossy().to_lowercase();
    if let Ok(guard) = mem_cache().lock() {
        if let Some(v) = guard.get(&cache_key) {
            return Ok(v.clone());
        }
    }
    if let Ok(guard) = fail_cache().lock() {
        if let Some(t) = guard.get(&cache_key) {
            if t.elapsed() < FAIL_CACHE_TTL {
                return Err(anyhow!(
                    "当前账号图片密钥暂不可用（{} 秒后自动重试）",
                    FAIL_CACHE_TTL.as_secs()
                ));
            }
        }
    }
    let probes = collect_probes(db_dir);
    let mut result: Option<ImageKey> = if probes.is_empty() {
        None
    } else {
        load_cached_valid(db_dir, &probes)
    };
    if result.is_none() && !probes.is_empty() {
        if let Ok(k) = detect_and_save(db_dir, None) {
            result = Some(k);
        }
    }
    match result {
        Some(k) => {
            if let Ok(mut guard) = mem_cache().lock() {
                guard.insert(cache_key.clone(), k.clone());
            }
            if let Ok(mut guard) = fail_cache().lock() {
                guard.remove(&cache_key);
            }
            Ok(k)
        }
        None => {
            if let Ok(mut guard) = fail_cache().lock() {
                guard.insert(cache_key, Instant::now());
            }
            Err(anyhow!(
                "图片预览不可用：当前微信未登录该账号或无法提取图片密钥（聊天记录与导出不受影响）"
            ))
        }
    }
}

/// 清空进程内图片密钥缓存（切换账号或重试时使用）
pub fn clear_memory_cache() {
    if let Ok(mut guard) = mem_cache().lock() {
        guard.clear();
    }
    if let Ok(mut guard) = fail_cache().lock() {
        guard.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::derive_aes_key;

    #[test]
    fn derive_matches_known_account() {
        // 用合成账号验证派生规则：MD5("{dword}{wxid}") 取前 16 位
        assert_eq!(
            derive_aes_key(3409903471, "wxid_demo_account"),
            "7940332ba454fbad"
        );
        assert_eq!((3409903471u32 & 0xff) as u8, 0x6f);
    }
}
