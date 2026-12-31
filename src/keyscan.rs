//! 从 Weixin.exe 进程内存中扫描数据库密钥（Windows）

#![cfg(windows)]

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::size_of;

use anyhow::{bail, Result};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Memory::{VirtualQueryEx, MEMORY_BASIC_INFORMATION};
use windows_sys::Win32::System::Threading::OpenProcess;

use crate::crypto::verify_enc_key;
use crate::hexutil::{hex_decode, hex_encode, hex_val};
use crate::keys::DbFile;

const MEM_COMMIT: u32 = 0x1000;
const PROCESS_VM_READ: u32 = 0x0010;
const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
const MAX_REGION: u64 = 500 * 1024 * 1024;
const CHUNK: usize = 8 * 1024 * 1024;
const OVERLAP: usize = 256;

/// 微信 4.1+ 的 WCDB 对内存中 `x'<64hex_key><32hex_salt>'`（99 字节）套的固定 32 字节循环 XOR 掩码。
/// 4.1 之前是明文；4.1+ 需先逐字节 XOR 再按 hex 解码。
const WCDB_CIPHER_XOR_MASK: [u8; 32] = [
    0xd2, 0xc7, 0x44, 0x24, 0x58, 0x02, 0x00, 0x00, 0x00, 0x48, 0x89, 0x44, 0x24, 0x50, 0x48, 0x8b,
    0x45, 0x00, 0x48, 0x84, 0x4c, 0x24, 0x48, 0x48, 0x89, 0x44, 0x25, 0x40, 0x48, 0x58, 0x4c, 0x24,
];
const WCDB_PATTERN_LEN: usize = 99; // x' + 96 hex(key+salt) + '
const XOR_PREFIX_0: u8 = b'x' ^ WCDB_CIPHER_XOR_MASK[0];
const XOR_PREFIX_1: u8 = b'\'' ^ WCDB_CIPHER_XOR_MASK[1];
const XOR_SUFFIX: u8 = b'\'' ^ WCDB_CIPHER_XOR_MASK[(WCDB_PATTERN_LEN - 1) % 32];

fn decode_xor_pattern(window: &[u8]) -> Option<(String, String)> {
    if window.len() < WCDB_PATTERN_LEN {
        return None;
    }
    let mut hex = [0u8; 96];
    for (j, out) in hex.iter_mut().enumerate() {
        let ch = window[2 + j] ^ WCDB_CIPHER_XOR_MASK[(2 + j) % 32];
        if !ch.is_ascii_hexdigit() {
            return None;
        }
        *out = ch.to_ascii_lowercase();
    }
    let key_hex = String::from_utf8_lossy(&hex[..64]).into_owned();
    let salt_hex = String::from_utf8_lossy(&hex[64..96]).into_owned();
    Some((key_hex, salt_hex))
}

fn is_readable(protect: u32) -> bool {
    matches!(
        protect & 0xff,
        0x02 | 0x04 | 0x08 | 0x10 | 0x20 | 0x40 | 0x80
    )
}

/// 列出 Weixin.exe 进程 (pid, 内存KB)，按内存降序
pub(crate) fn list_weixin_pids() -> Vec<(u32, u64)> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = std::process::Command::new("tasklist");
    cmd.args(["/FI", "IMAGENAME eq Weixin.exe", "/FO", "CSV", "/NH"]);
    cmd.creation_flags(CREATE_NO_WINDOW); // 不弹出子进程控制台窗口
    let out = cmd.output();
    let Ok(out) = out else { return Vec::new() };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut pids: Vec<(u32, u64)> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with('"') {
            continue;
        }
        let fields: Vec<&str> = line.trim_matches('"').split("\",\"").collect();
        if fields.len() >= 5 {
            if let Ok(pid) = fields[1].trim().parse::<u32>() {
                let mem = fields[4]
                    .replace(',', "")
                    .replace("K", "")
                    .replace(' ', "")
                    .parse::<u64>()
                    .unwrap_or(0);
                pids.push((pid, mem));
            }
        }
    }
    pids.sort_by_key(|x| std::cmp::Reverse(x.1));
    pids
}

#[allow(dead_code)]
struct Scanner<'a> {
    db_files: &'a [DbFile],
    salt_to_page1: HashMap<String, &'a [u8]>,
    remaining: HashSet<String>,
    key_map: HashMap<String, String>, // salt -> enc_key
    tried: HashSet<String>,           // 试过的 64-hex key
    salt_prefix_bits: [u64; 1024],    // 已知 salt 的 2 字节前缀快速索引
    salt_raw: Vec<(u16, [u8; 16])>,   // 原始 salt 字节（用于内存中 key 与 salt 邻接扫描）
}

impl<'a> Scanner<'a> {
    fn new(db_files: &'a [DbFile]) -> Self {
        let mut salt_to_page1 = HashMap::new();
        let mut remaining = HashSet::new();
        let mut salt_prefix_bits = [0u64; 1024];
        let mut salt_raw: Vec<(u16, [u8; 16])> = Vec::new();
        for db in db_files {
            salt_to_page1.insert(db.salt.clone(), db.page1.as_slice());
            remaining.insert(db.salt.clone());
            if db.salt.len() == 32 {
                if let Some(bytes) = hex_decode(&db.salt) {
                    if bytes.len() == 16 {
                        let mut arr = [0u8; 16];
                        arr.copy_from_slice(&bytes);
                        let prefix = u16::from_ne_bytes([arr[0], arr[1]]);
                        salt_prefix_bits[(prefix >> 6) as usize] |= 1u64 << (prefix & 63);
                        if !salt_raw.iter().any(|(_, s)| *s == arr) {
                            salt_raw.push((prefix, arr));
                        }
                    }
                }
            }
        }
        Scanner {
            db_files,
            salt_to_page1,
            remaining,
            key_map: HashMap::new(),
            tried: HashSet::new(),
            salt_prefix_bits,
            salt_raw,
        }
    }

    fn try_key(&mut self, key_hex: &str, salt_hint: Option<&str>) {
        if self.remaining.is_empty() || key_hex.len() != 64 {
            return;
        }
        let Some(key) = hex_decode(key_hex) else {
            return;
        };
        match salt_hint {
            Some(salt) => {
                if !self.remaining.contains(salt) {
                    return;
                }
                if let Some(page1) = self.salt_to_page1.get(salt) {
                    if verify_enc_key(&key, page1) {
                        self.remaining.remove(salt);
                        self.key_map.insert(salt.to_string(), key_hex.to_string());
                        self.tried.insert(key_hex.to_string());
                    }
                }
            }
            None => {
                if !self.tried.insert(key_hex.to_string()) {
                    return;
                }
                let salts: Vec<String> = self.remaining.iter().cloned().collect();
                for salt in salts {
                    if let Some(page1) = self.salt_to_page1.get(&salt) {
                        if verify_enc_key(&key, page1) {
                            self.remaining.remove(&salt);
                            self.key_map.insert(salt, key_hex.to_string());
                            break;
                        }
                    }
                }
            }
        }
    }

    /// 扫描一段内存，匹配明文与 4.1+ XOR 混淆的 `x'<64~192位hex>'` 模式，并尝试 salt 邻接的 raw key
    fn scan(&mut self, buf: &[u8]) -> usize {
        let mut matches = 0usize;
        let n = buf.len();
        let mut i = 0usize;
        while i + 2 <= n {
            // 微信 4.1+：99 字节 XOR 混淆的 x'<64hex_key><32hex_salt>'
            if i + WCDB_PATTERN_LEN <= n
                && buf[i] == XOR_PREFIX_0
                && buf[i + 1] == XOR_PREFIX_1
                && buf[i + WCDB_PATTERN_LEN - 1] == XOR_SUFFIX
            {
                if let Some((key_hex, salt_hex)) = decode_xor_pattern(&buf[i..i + WCDB_PATTERN_LEN])
                {
                    matches += 1;
                    self.try_key(&key_hex, Some(&salt_hex));
                    self.try_key(&key_hex, None);
                    i += WCDB_PATTERN_LEN;
                    continue;
                }
            }
            if i + 67 <= n && buf[i] == b'x' && buf[i + 1] == b'\'' {
                let start = i + 2;
                let mut j = start;
                while j < n && j - start < 192 && hex_val(buf[j]).is_some() {
                    j += 1;
                }
                let cnt = j - start;
                if cnt >= 64 && cnt.is_multiple_of(2) && j < n && buf[j] == b'\'' {
                    matches += 1;
                    let hex = String::from_utf8_lossy(&buf[start..j]).to_ascii_lowercase();
                    match cnt {
                        64 => self.try_key(&hex, None),
                        96 => self.try_key(&hex[..64], Some(&hex[64..96])),
                        _ if cnt > 96 => self.try_key(&hex[..64], Some(&hex[cnt - 32..cnt])),
                        _ => {}
                    }
                    i = j + 1;
                    continue;
                }
            }
            i += 1;
        }
        self.scan_salt_adjacent(buf);
        matches
    }

    fn try_raw_key(&mut self, key_bytes: &[u8]) {
        if key_bytes.len() != 32 {
            return;
        }
        let key_hex = hex_encode(key_bytes);
        self.try_key(&key_hex, None);
    }

    /// 在内存中查找已知 DB salt，尝试其紧邻/对齐前后的 32 字节作为 raw key
    fn scan_salt_adjacent(&mut self, buf: &[u8]) {
        if self.salt_raw.is_empty() || buf.len() < 48 {
            return;
        }
        let n = buf.len();
        let mut i = 0usize;
        while i + 16 <= n {
            let prefix = u16::from_ne_bytes([buf[i], buf[i + 1]]);
            if (self.salt_prefix_bits[(prefix >> 6) as usize] & (1u64 << (prefix & 63))) != 0 {
                let slice = &buf[i..i + 16];
                let hit = self
                    .salt_raw
                    .iter()
                    .any(|(p, s)| *p == prefix && &s[..] == slice);
                if hit {
                    for off in [32usize, 40, 48] {
                        if i >= off {
                            self.try_raw_key(&buf[i - off..i - off + 32]);
                        }
                    }
                    for off in [0usize, 8, 16] {
                        let kstart = i + 16 + off;
                        if kstart + 32 <= n {
                            self.try_raw_key(&buf[kstart..kstart + 32]);
                        }
                    }
                }
            }
            i += 1;
        }
    }
}

unsafe fn read_region(
    h: HANDLE,
    base: u64,
    size: u64,
    scanner: &mut Scanner<'_>,
    scanned: &mut u64,
) {
    let mut buf = vec![0u8; CHUNK + OVERLAP];
    let mut off = 0u64;
    while off < size && !scanner.remaining.is_empty() {
        let want = ((size - off) as usize).min(CHUNK + OVERLAP);
        let mut nread: usize = 0;
        let ok = ReadProcessMemory(
            h,
            (base + off) as *const c_void,
            buf.as_mut_ptr() as *mut c_void,
            want,
            &mut nread,
        );
        if nread > 0 {
            scanner.scan(&buf[..nread]);
            *scanned += nread as u64;
        }
        if ok == 0 && nread == 0 {
            // 该块不可读，跳过
        }
        off += CHUNK as u64;
    }
}

/// 扫描所有 Weixin.exe 进程，返回 salt → enc_key
pub fn scan_process_memory(
    db_files: &[DbFile],
    log: &mut dyn FnMut(&str),
) -> Result<HashMap<String, String>> {
    let pids = list_weixin_pids();
    if pids.is_empty() {
        bail!("未找到运行中的 Weixin.exe。请先登录电脑版微信后再运行 wxread init 提取密钥");
    }
    let mut scanner = Scanner::new(db_files);
    log(&format!("找到 {} 个 Weixin.exe 进程", pids.len()));

    for (pid, mem_kb) in &pids {
        if scanner.remaining.is_empty() {
            break;
        }
        log(&format!("扫描 PID={} ({} MB)", pid, mem_kb / 1024));
        let h = unsafe { OpenProcess(PROCESS_VM_READ | PROCESS_QUERY_INFORMATION, 0, *pid) };
        if h.is_null() {
            log(&format!(
                "  [警告] 无法打开进程 PID={}（可能权限不足），跳过",
                pid
            ));
            continue;
        }
        let mut addr: u64 = 0;
        let mut scanned: u64 = 0;
        let mut regions = 0usize;
        loop {
            let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            let r = unsafe {
                VirtualQueryEx(
                    h,
                    addr as *const c_void,
                    &mut mbi,
                    size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            };
            if r == 0 {
                break;
            }
            let base = mbi.BaseAddress as u64;
            let size = mbi.RegionSize as u64;
            if mbi.State == MEM_COMMIT && is_readable(mbi.Protect) && size > 0 && size <= MAX_REGION
            {
                regions += 1;
                unsafe { read_region(h, base, size, &mut scanner, &mut scanned) };
            }
            let next = base.saturating_add(size);
            if next <= addr {
                break;
            }
            addr = next;
            if addr >= 0x7FFF_FFFF_FFFF {
                break;
            }
            if scanner.remaining.is_empty() {
                break;
            }
        }
        unsafe { CloseHandle(h) };
        log(&format!(
            "  扫描了 {} 个内存区域 / {:.0} MB，已匹配 {}/{} 个库密钥",
            regions,
            scanned as f64 / 1024.0 / 1024.0,
            scanner.key_map.len(),
            scanner.salt_to_page1.len()
        ));
    }

    // 打印命中的摘要
    let mut matched: Vec<&String> = scanner.key_map.keys().collect();
    matched.sort();
    for salt in matched {
        let rels: Vec<&str> = db_files
            .iter()
            .filter(|d| &d.salt == salt)
            .map(|d| d.rel.as_str())
            .collect();
        log(&format!("  命中 salt={} → {}", salt, rels.join(", ")));
    }
    let _ = hex_encode;
    Ok(scanner.key_map)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_xor_obfuscated_key_pattern() {
        let key = "a".repeat(64);
        let salt = "b".repeat(32);
        let plain = format!("x'{}{}'", key, salt);
        let encoded: Vec<u8> = plain
            .bytes()
            .enumerate()
            .map(|(i, b)| b ^ WCDB_CIPHER_XOR_MASK[i % 32])
            .collect();
        assert_eq!(encoded.len(), WCDB_PATTERN_LEN);
        assert_eq!(encoded[0], XOR_PREFIX_0);
        assert_eq!(encoded[1], XOR_PREFIX_1);
        assert_eq!(encoded[WCDB_PATTERN_LEN - 1], XOR_SUFFIX);
        let (k, s) = decode_xor_pattern(&encoded).unwrap();
        assert_eq!(k, key);
        assert_eq!(s, salt);
    }
}
