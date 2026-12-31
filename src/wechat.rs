//! 微信本地数据读取：联系人、会话、消息、搜索、统计、导出辅助

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::PathBuf;

use anyhow::{anyhow, bail, Result};
use md5::{Digest, Md5};
use rusqlite::types::Value;
use rusqlite::types::ValueRef;
use rusqlite::Connection;

use crate::cache::DbCache;
use crate::config::self_username_candidates;
use crate::format::{appmsg_title, format_body, split_type, type_label_for};
use crate::timeutil::{fmt_minute, fmt_time};

/// 在目录中查找修改时间最接近消息时间的文件（优先原图/完整文件，跳过九分钟内无匹配）
fn read_media_dir(dir: &std::path::Path) -> Vec<(i64, bool, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ent in rd.flatten() {
        let p = ent.path();
        if !p.is_file() {
            continue;
        }
        let mtime = ent
            .metadata()
            .ok()
            .and_then(|md| md.modified().ok())
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let name = ent.file_name().to_string_lossy().to_string();
        let is_thumb = name.contains("_t.");
        out.push((mtime, is_thumb, p));
    }
    out
}

fn nearest_in_entries(entries: &[(i64, bool, PathBuf)], ts: i64) -> Option<PathBuf> {
    let mut best: Option<(i64, bool, &PathBuf)> = None;
    for (mtime, is_thumb, path) in entries {
        let diff = (mtime - ts).abs();
        if diff > 900 {
            continue;
        }
        let better = match best {
            None => true,
            Some((bd, bt, _)) => (bt && !*is_thumb) || (bt == *is_thumb && diff < bd),
        };
        if better {
            best = Some((diff, *is_thumb, path));
        }
    }
    best.map(|b| b.2.clone())
}

fn resource_name_from_packed(packed: &[u8]) -> Option<String> {
    // packed_info 内为 protobuf: field1(0x0a) length=0x20 后跟 32 位资源名
    if let Some(w) = packed
        .windows(34)
        .find(|w| w[0] == 0x0a && w[1] == 0x20 && w[2..].iter().all(|b| b.is_ascii_hexdigit()))
    {
        let s = std::str::from_utf8(&w[2..]).ok()?.to_ascii_lowercase();
        if s.bytes().any(|b| b != b'0') {
            return Some(s);
        }
    }
    // 兜底：扫描连续 32 位十六进制串
    packed.windows(32).find_map(|w| {
        if w.iter().all(|b| b.is_ascii_hexdigit()) {
            let s = std::str::from_utf8(w).ok()?.to_ascii_lowercase();
            if s.bytes().any(|b| b != b'0') {
                Some(s)
            } else {
                None
            }
        } else {
            None
        }
    })
}

pub fn md5_hex(s: &str) -> String {
    let mut h = Md5::new();
    h.update(s.as_bytes());
    let d = h.finalize();
    d.iter().map(|b| format!("{:02x}", b)).collect()
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct ContactRow {
    pub id: i64,
    pub username: String,
    pub nick_name: String,
    pub remark: String,
    pub alias: String,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct Message {
    pub local_id: i64,
    pub local_type: u64,
    pub base_type: u32,
    pub sub_type: u32,
    pub create_time: i64,
    pub real_sender_id: i64,
    pub sender_username: String,
    pub sender_label: String,
    pub is_self: bool,
    pub kind: String,
    pub text: String,
    pub raw: String,
}

#[derive(Clone, Debug)]
pub struct ChatItem {
    pub username: String,
    pub display: String,
    pub is_group: bool,
    pub unread: i64,
    pub last_ts: i64,
    pub summary: String,
    pub msg_type: String,
    pub last_sender: String,
}

#[derive(Clone, Debug)]
pub struct HistoryPage {
    pub messages: Vec<Message>,
    pub has_more: bool,
}

#[derive(Clone, Debug)]
pub struct SearchHit {
    pub username: String,
    pub chat: String,
    pub create_time: i64,
    pub sender: String,
    pub snippet: String,
    pub local_id: i64,
    pub kind: String,
    pub is_group: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub total: i64,
    pub type_breakdown: Vec<(String, i64)>,
    pub top_senders: Vec<(String, i64)>,
    pub hourly: [i64; 24],
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
struct MsgDb {
    rel: String,
    path: PathBuf,
    tables: HashSet<String>,
}

#[derive(Clone, Debug)]
pub struct ChatTable {
    pub db_idx: usize,
    pub table: String,
    pub max_ct: i64,
}

struct RawRow {
    local_id: i64,
    local_type: i64,
    create_time: i64,
    real_sender_id: i64,
    content: String,
}

#[derive(Clone, Debug)]
pub struct GroupMember {
    pub username: String,
    pub nick_name: String,
    pub remark: String,
    pub display_name: String,
}

#[derive(Clone, Debug)]
pub struct GroupInfo {
    pub group: String,
    pub username: String,
    pub owner: String,
    pub members: Vec<GroupMember>,
}

#[derive(Clone, Debug)]
pub struct FavoriteItem {
    pub id: i64,
    #[allow(dead_code)]
    pub type_code: i64,
    pub type_label: String,
    pub time: i64,
    pub summary: String,
    pub from: String,
    pub source_chat: String,
}

#[derive(Clone, Debug)]
pub struct NewMessages {
    pub first_call: bool,
    pub items: Vec<ChatItem>,
}

pub struct WeChat {
    pub cache: DbCache,
    pub names: HashMap<String, String>,
    pub contacts: Vec<ContactRow>,
    pub self_username: String,
    contacts_loaded: bool,
    dbs: Option<Vec<MsgDb>>,
    table_cache: HashMap<String, Vec<ChatTable>>,
    name2id_cache: HashMap<usize, HashMap<i64, String>>,
    /// 附件目录缓存：导出批量附带媒体路径时避免对同一目录反复 read_dir + stat；
    /// 同时记录目录 mtime，新增/删除附件后自动失效重扫
    media_dir_cache: MediaDirCache,
}

type MediaDirCache = HashMap<PathBuf, (Option<u128>, Vec<(i64, bool, PathBuf)>)>;

fn is_msg_db(rel: &str) -> bool {
    let Some(name) = rel.rsplit('/').next() else {
        return false;
    };
    let Some(rest) = name.strip_prefix("message_") else {
        return false;
    };
    let Some(num) = rest.strip_suffix(".db") else {
        return false;
    };
    !num.is_empty() && num.chars().all(|c| c.is_ascii_digit())
}

fn split_group_prefix(content: &str) -> (Option<String>, String) {
    if let Some(pos) = content.find(":\n") {
        let prefix = &content[..pos];
        if !prefix.is_empty() && prefix.len() <= 64 && !prefix.chars().any(|c| c.is_whitespace()) {
            return (Some(prefix.to_string()), content[pos + 2..].to_string());
        }
    }
    (None, content.to_string())
}

pub fn zstd_decompress(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut dec = ruzstd::StreamingDecoder::new(bytes).ok()?;
    let mut out = Vec::with_capacity(bytes.len().saturating_mul(3).max(1024));
    dec.read_to_end(&mut out).ok()?;
    Some(out)
}

fn decode_content(val: ValueRef, ct: i64) -> String {
    match val {
        ValueRef::Null => String::new(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(b) => String::from_utf8_lossy(b).into_owned(),
        ValueRef::Blob(b) => {
            if ct == 4 {
                if let Some(d) = zstd_decompress(b) {
                    return String::from_utf8_lossy(&d).into_owned();
                }
            }
            String::from_utf8_lossy(b).into_owned()
        }
    }
}

fn decode_session_summary(val: ValueRef) -> String {
    match val {
        ValueRef::Blob(b) => {
            if let Some(d) = zstd_decompress(b) {
                String::from_utf8_lossy(&d).into_owned()
            } else {
                String::from_utf8_lossy(b).into_owned()
            }
        }
        ValueRef::Text(b) => String::from_utf8_lossy(b).into_owned(),
        ValueRef::Integer(i) => i.to_string(),
        _ => String::new(),
    }
}

fn escape_like(kw: &str) -> String {
    let mut out = String::with_capacity(kw.len());
    for ch in kw.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn snippet(text: &str, kw: &str, width: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let chars: Vec<char> = flat.chars().collect();
    if chars.len() <= width {
        return flat;
    }
    let lower: Vec<char> = flat.to_lowercase().chars().collect();
    let kw_chars: Vec<char> = kw.to_lowercase().chars().collect();
    let mut pos = 0usize;
    if !kw_chars.is_empty() && lower.len() == chars.len() {
        'outer: for i in 0..=lower.len().saturating_sub(kw_chars.len()) {
            if lower[i..i + kw_chars.len()] == kw_chars[..] {
                pos = i;
                break 'outer;
            }
        }
    }
    let half = width / 2;
    let start = pos
        .saturating_sub(half)
        .min(chars.len().saturating_sub(width));
    let end = (start + width).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push_str("...");
    }
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push_str("...");
    }
    out
}

fn build_filters(
    start_ts: Option<i64>,
    end_ts: Option<i64>,
    type_filter: Option<(u32, Option<u32>)>,
    keyword_like: Option<&str>,
) -> (String, Vec<Value>) {
    let mut clauses: Vec<String> = Vec::new();
    let mut params: Vec<Value> = Vec::new();
    if let Some(s) = start_ts {
        clauses.push("create_time >= ?".to_string());
        params.push(Value::Integer(s));
    }
    if let Some(e) = end_ts {
        clauses.push("create_time <= ?".to_string());
        params.push(Value::Integer(e));
    }
    if let Some((base, sub)) = type_filter {
        clauses.push("(local_type & 4294967295) = ?".to_string());
        params.push(Value::Integer(base as i64));
        if let Some(s) = sub {
            clauses.push("((local_type >> 32) & 4294967295) = ?".to_string());
            params.push(Value::Integer(s as i64));
        }
    }
    if let Some(pattern) = keyword_like {
        // 压缩内容无法 SQL LIKE，放到后面逐行解压过滤
        clauses.push(
            "(COALESCE(WCDB_CT_message_content, 0) = 4 OR message_content LIKE ? ESCAPE '\\')"
                .to_string(),
        );
        params.push(Value::Text(pattern.to_string()));
    }
    let sql = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };
    (sql, params)
}

impl WeChat {
    pub fn new(cache: DbCache) -> Self {
        WeChat {
            cache,
            names: HashMap::new(),
            contacts: Vec::new(),
            self_username: String::new(),
            contacts_loaded: false,
            dbs: None,
            table_cache: HashMap::new(),
            name2id_cache: HashMap::new(),
            media_dir_cache: HashMap::new(),
        }
    }

    pub fn ensure_contacts(&mut self) -> Result<()> {
        if self.contacts_loaded {
            return Ok(());
        }
        self.contacts_loaded = true;
        if let Some(path) = self.cache.get("contact/contact.db") {
            if let Ok(conn) = Connection::open(&path) {
                if let Ok(mut stmt) =
                    conn.prepare("SELECT id, username, nick_name, remark, alias FROM contact")
                {
                    let rows = stmt.query_map([], |r| {
                        Ok(ContactRow {
                            id: r.get::<_, i64>(0).unwrap_or(0),
                            username: r
                                .get::<_, Option<String>>(1)
                                .unwrap_or(None)
                                .unwrap_or_default(),
                            nick_name: r
                                .get::<_, Option<String>>(2)
                                .unwrap_or(None)
                                .unwrap_or_default(),
                            remark: r
                                .get::<_, Option<String>>(3)
                                .unwrap_or(None)
                                .unwrap_or_default(),
                            alias: r
                                .get::<_, Option<String>>(4)
                                .unwrap_or(None)
                                .unwrap_or_default(),
                        })
                    });
                    if let Ok(rows) = rows {
                        for c in rows.flatten() {
                            if c.username.is_empty() {
                                continue;
                            }
                            let disp = if !c.remark.trim().is_empty() {
                                c.remark.trim().to_string()
                            } else if !c.nick_name.trim().is_empty() {
                                c.nick_name.trim().to_string()
                            } else {
                                c.username.clone()
                            };
                            self.names.insert(c.username.clone(), disp);
                            self.contacts.push(c);
                        }
                    }
                }
            }
        }
        let candidates = self_username_candidates(&self.cache.db_dir);
        self.self_username = candidates
            .iter()
            .find(|c| self.names.contains_key(*c))
            .cloned()
            .unwrap_or_else(|| candidates.first().cloned().unwrap_or_default());
        // 快照目录名不再是真实账号目录，优先读取快照 manifest 中保存的本人 wxid
        if self.self_username.is_empty() || !self.names.contains_key(&self.self_username) {
            let manifest = self.cache.db_dir.parent().map(|p| p.join("manifest.json"));
            if let Some(mp) = manifest {
                if let Ok(text) = std::fs::read_to_string(mp) {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                        if let Some(s) = v
                            .get("self_username")
                            .and_then(|x| x.as_str())
                            .map(|s| s.trim())
                            .filter(|s| !s.is_empty())
                        {
                            self.self_username = s.to_string();
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn display_or_username(&self, username: &str) -> String {
        self.names
            .get(username)
            .cloned()
            .unwrap_or_else(|| username.to_string())
    }

    /// 聊天列表/标题显示名
    pub fn chat_display(&self, username: &str) -> String {
        self.names
            .get(username)
            .cloned()
            .unwrap_or_else(|| username.to_string())
    }

    pub fn resolve_username(&mut self, input: &str) -> Option<String> {
        let s = input.trim();
        if s.is_empty() {
            return None;
        }
        self.ensure_contacts().ok();
        if self.names.contains_key(s) || s.starts_with("wxid_") || s.contains("@chatroom") {
            return Some(s.to_string());
        }
        let lower = s.to_lowercase();
        if let Some((u, _)) = self.names.iter().find(|(_, d)| d.to_lowercase() == lower) {
            return Some(u.clone());
        }
        if let Some((u, _)) = self
            .names
            .iter()
            .find(|(_, d)| d.to_lowercase().contains(&lower))
        {
            return Some(u.clone());
        }
        // 再试试会话里的 username
        if let Ok(sessions) = self.sessions() {
            if let Some(c) = sessions
                .iter()
                .find(|c| c.username.to_lowercase() == lower || c.display.to_lowercase() == lower)
            {
                return Some(c.username.clone());
            }
            if let Some(c) = sessions
                .iter()
                .find(|c| c.display.to_lowercase().contains(&lower))
            {
                return Some(c.username.clone());
            }
        }
        None
    }

    fn ensure_index(&mut self) -> Result<()> {
        if self.dbs.is_some() {
            return Ok(());
        }
        // 加密库走已解密缓存键；明文快照没有密钥，message_db_files 会回退到文件系统扫描
        let mut rels: Vec<String> = self
            .message_db_files("")
            .into_iter()
            .filter(|k| is_msg_db(k))
            .collect();
        rels.sort();
        rels.dedup();
        let mut dbs = Vec::new();
        for rel in rels {
            let Some(path) = self.cache.get(&rel) else {
                continue;
            };
            let conn = Connection::open(&path)?;
            let mut stmt = conn.prepare(
                "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Msg_%'",
            )?;
            let tables: HashSet<String> = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .flatten()
                .collect();
            dbs.push(MsgDb { rel, path, tables });
        }
        if dbs.is_empty() {
            return Err(anyhow!(
                "没有可用的消息数据库（请检查密钥与数据目录后运行 wxread init）"
            ));
        }
        self.dbs = Some(dbs);
        Ok(())
    }

    pub fn chat_tables(&mut self, username: &str) -> Result<Vec<ChatTable>> {
        if let Some(t) = self.table_cache.get(username) {
            return Ok(t.clone());
        }
        self.ensure_index()?;
        let table = format!("Msg_{}", md5_hex(username));
        let mut out: Vec<ChatTable> = Vec::new();
        let dbs = self.dbs.as_ref().unwrap();
        for (i, db) in dbs.iter().enumerate() {
            if !db.tables.contains(&table) {
                continue;
            }
            let max_ct: i64 = Connection::open(&db.path)
                .ok()
                .and_then(|c| {
                    c.query_row(
                        &format!("SELECT COALESCE(MAX(create_time),0) FROM [{}]", table),
                        [],
                        |r| r.get(0),
                    )
                    .ok()
                })
                .unwrap_or(0);
            out.push(ChatTable {
                db_idx: i,
                table: table.clone(),
                max_ct,
            });
        }
        out.sort_by_key(|x| std::cmp::Reverse(x.max_ct));
        self.table_cache.insert(username.to_string(), out.clone());
        Ok(out)
    }

    fn ensure_name2id(&mut self, db_idx: usize) -> Result<()> {
        if self.name2id_cache.contains_key(&db_idx) {
            return Ok(());
        }
        let path = {
            let dbs = self.dbs.as_ref().ok_or_else(|| anyhow!("消息库尚未索引"))?;
            dbs.get(db_idx)
                .ok_or_else(|| anyhow!("db_idx 越界"))?
                .path
                .clone()
        };
        let mut map: HashMap<i64, String> = HashMap::new();
        if let Ok(conn) = Connection::open(&path) {
            if let Ok(mut stmt) = conn.prepare("SELECT rowid, user_name FROM Name2Id") {
                if let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0).unwrap_or(0),
                        r.get::<_, Option<String>>(1)
                            .unwrap_or(None)
                            .unwrap_or_default(),
                    ))
                }) {
                    for (id, u) in rows.flatten() {
                        if !u.is_empty() {
                            map.insert(id, u);
                        }
                    }
                }
            }
        }
        self.name2id_cache.insert(db_idx, map);
        Ok(())
    }

    fn build_message(
        &self,
        chat_username: &str,
        chat_display: &str,
        is_group: bool,
        db_idx: usize,
        raw: RawRow,
    ) -> Message {
        let local_type = raw.local_type as u64;
        let (base, sub) = split_type(local_type);
        let (sender_from_content, text_content) = if is_group {
            split_group_prefix(&raw.content)
        } else {
            (None, raw.content.clone())
        };
        let mut sender_username = self
            .name2id_cache
            .get(&db_idx)
            .and_then(|m| m.get(&raw.real_sender_id))
            .cloned()
            .unwrap_or_default();
        if is_group {
            if let Some(s) = &sender_from_content {
                if !s.is_empty() {
                    sender_username = s.clone();
                }
            }
        }
        let is_self = !sender_username.is_empty() && sender_username == self.self_username;
        let sender_label = if is_self {
            "我".to_string()
        } else if is_group {
            if sender_username.is_empty() {
                String::new()
            } else {
                self.display_or_username(&sender_username)
            }
        } else if sender_username.is_empty() || sender_username == chat_username {
            chat_display.to_string()
        } else {
            self.display_or_username(&sender_username)
        };
        let (kind, text) = format_body(base, sub, &text_content);
        Message {
            local_id: raw.local_id,
            local_type,
            base_type: base,
            sub_type: sub,
            create_time: raw.create_time,
            real_sender_id: raw.real_sender_id,
            sender_username,
            sender_label,
            is_self,
            kind,
            text,
            raw: text_content,
        }
    }

    pub fn sessions(&mut self) -> Result<Vec<ChatItem>> {
        self.ensure_contacts()?;
        let path = self
            .cache
            .get("session/session.db")
            .ok_or_else(|| anyhow!("无法解密 session.db（缺少密钥或文件不存在）"))?;
        let conn = Connection::open(&path)?;
        let mut stmt = conn.prepare(
            "SELECT username, unread_count, summary, last_timestamp, last_msg_type, last_msg_sender, last_sender_display_name FROM SessionTable WHERE last_timestamp > 0 ORDER BY last_timestamp DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            let username = r
                .get::<_, Option<String>>(0)
                .unwrap_or(None)
                .unwrap_or_default();
            let summary_raw = r.get_ref(2)?;
            let mut summary = decode_session_summary(summary_raw);
            // 群聊会话摘要带 “发送者:\n” 前缀；私聊正文自身可能含 “:\n”，不能误裁
            if username.contains("@chatroom") {
                if let Some(pos) = summary.find(":\n") {
                    summary = summary[pos + 2..].to_string();
                }
            }
            Ok((
                username,
                r.get::<_, Option<i64>>(1).unwrap_or(None).unwrap_or(0),
                summary,
                r.get::<_, Option<i64>>(3).unwrap_or(None).unwrap_or(0),
                r.get::<_, Option<i64>>(4).unwrap_or(None).unwrap_or(0),
                r.get::<_, Option<String>>(5)
                    .unwrap_or(None)
                    .unwrap_or_default(),
                r.get::<_, Option<String>>(6)
                    .unwrap_or(None)
                    .unwrap_or_default(),
            ))
        })?;
        let mut out = Vec::new();
        for (username, unread, summary, last_ts, last_type, last_sender, last_sender_name) in
            rows.flatten()
        {
            if username.is_empty() {
                continue;
            }
            let is_group = username.contains("@chatroom");
            let display = self
                .names
                .get(&username)
                .cloned()
                .unwrap_or_else(|| username.clone());
            let msg_type = type_label_for(last_type.max(0) as u64);
            let sender = if is_group && !last_sender.is_empty() {
                // 优先联系人备注/昵称，其次微信给的显示名，最后退回 wxid
                if let Some(n) = self.names.get(&last_sender) {
                    n.clone()
                } else if !last_sender_name.trim().is_empty() {
                    last_sender_name.trim().to_string()
                } else {
                    last_sender
                }
            } else {
                String::new()
            };
            out.push(ChatItem {
                username,
                display,
                is_group,
                unread,
                last_ts,
                summary: summary.chars().take(200).collect(),
                msg_type,
                last_sender: sender,
            });
        }
        Ok(out)
    }

    /// 按会话 + local_id 精确取一条消息（供 GUI 媒体预览接口使用）
    pub fn message_by_local_id(
        &mut self,
        username: &str,
        local_id: i64,
    ) -> Result<Option<Message>> {
        self.ensure_contacts()?;
        let tables = self.chat_tables(username)?;
        if tables.is_empty() {
            return Ok(None);
        }
        let is_group = username.contains("@chatroom");
        let chat_display = self.chat_display(username);
        let mut db_idxs: Vec<usize> = tables.iter().map(|t| t.db_idx).collect();
        db_idxs.sort();
        db_idxs.dedup();
        for i in db_idxs {
            self.ensure_name2id(i)?;
        }
        for ct in &tables {
            let path = {
                let dbs = self.dbs.as_ref().ok_or_else(|| anyhow!("消息库尚未索引"))?;
                dbs.get(ct.db_idx)
                    .ok_or_else(|| anyhow!("db_idx 越界"))?
                    .path
                    .clone()
            };
            let conn = Connection::open(&path)?;
            let sql = format!(
                "SELECT local_id, local_type, create_time, real_sender_id, message_content, WCDB_CT_message_content FROM [{}] WHERE local_id = ?1 LIMIT 1",
                ct.table
            );
            let raw_opt = (|| -> Option<RawRow> {
                let mut stmt = conn.prepare(&sql).ok()?;
                let mut rows = stmt.query(rusqlite::params![local_id]).ok()?;
                let r = rows.next().ok()??;
                let ct_val: i64 = r.get::<_, Option<i64>>(5).unwrap_or(None).unwrap_or(0);
                let content_ref = r.get_ref(4).ok()?;
                let content = decode_content(content_ref, ct_val);
                Some(RawRow {
                    local_id: r.get::<_, Option<i64>>(0).unwrap_or(None).unwrap_or(0),
                    local_type: r.get::<_, Option<i64>>(1).unwrap_or(None).unwrap_or(0),
                    create_time: r.get::<_, Option<i64>>(2).unwrap_or(None).unwrap_or(0),
                    real_sender_id: r.get::<_, Option<i64>>(3).unwrap_or(None).unwrap_or(0),
                    content,
                })
            })();
            if let Some(raw) = raw_opt {
                return Ok(Some(self.build_message(
                    username,
                    &chat_display,
                    is_group,
                    ct.db_idx,
                    raw,
                )));
            }
        }
        Ok(None)
    }

    /// 列出可用的消息库相对路径（按前缀过滤；快照目录下直接扫描文件）
    pub fn message_db_files(&self, prefix: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let cached = self.cache.rels();
        if !cached.is_empty() {
            for r in cached {
                if r.starts_with(prefix) && r.ends_with(".db") {
                    out.push(r);
                }
            }
        } else if let Ok(files) = crate::keys::collect_db_files(&self.cache.db_dir) {
            for d in files {
                if d.rel.starts_with(prefix) && d.rel.ends_with(".db") {
                    out.push(d.rel);
                }
            }
        }
        out.sort();
        out
    }

    /// 从 message/media_*.db 的 VoiceInfo 表读取 SILK 语音数据（明文 SILK v3）。
    /// 语音 XML 不带 svrid，但 VoiceInfo 记录了 chat_name_id + local_id + create_time，可精确定位。
    pub fn voice_data(
        &mut self,
        chat_username: &str,
        local_id: i64,
        create_time: i64,
    ) -> Result<Option<Vec<u8>>> {
        let rels = self.message_db_files("message/media_");
        for rel in rels {
            let Some(path) = self.cache.get(&rel) else {
                continue;
            };
            let Ok(conn) = Connection::open(&path) else {
                continue;
            };
            let mut rowid_opt: Option<i64> = None;
            if let Ok(mut stmt) =
                conn.prepare("SELECT rowid FROM Name2Id WHERE user_name = ?1 LIMIT 1")
            {
                if let Ok(mut rows) = stmt.query(rusqlite::params![chat_username]) {
                    if let Ok(Some(r)) = rows.next() {
                        rowid_opt = r.get::<_, Option<i64>>(0).ok().flatten();
                    }
                }
            }
            let Some(chat_rowid) = rowid_opt else {
                continue;
            };
            let queries = [
                ("SELECT voice_data FROM VoiceInfo WHERE chat_name_id = ?1 AND local_id = ?2 AND create_time = ?3 ORDER BY create_time DESC LIMIT 1", Some((local_id, create_time))),
                ("SELECT voice_data FROM VoiceInfo WHERE chat_name_id = ?1 AND create_time = ?2 ORDER BY create_time DESC LIMIT 1", Some((create_time, 0))),
                ("SELECT voice_data FROM VoiceInfo WHERE chat_name_id = ?1 AND local_id = ?2 ORDER BY create_time DESC LIMIT 1", Some((local_id, 0))),
            ];
            for (idx, (sql, params_opt)) in queries.iter().enumerate() {
                let Ok(mut stmt) = conn.prepare(sql) else {
                    continue;
                };
                let data_res: Option<Vec<u8>> = match (idx, params_opt) {
                    (0, Some((lid, ct))) => stmt
                        .query_row(rusqlite::params![chat_rowid, lid, ct], |r| {
                            r.get::<_, Option<Vec<u8>>>(0)
                        })
                        .ok()
                        .flatten(),
                    (1, Some((ct, _))) => stmt
                        .query_row(rusqlite::params![chat_rowid, ct], |r| {
                            r.get::<_, Option<Vec<u8>>>(0)
                        })
                        .ok()
                        .flatten(),
                    (2, Some((lid, _))) => stmt
                        .query_row(rusqlite::params![chat_rowid, lid], |r| {
                            r.get::<_, Option<Vec<u8>>>(0)
                        })
                        .ok()
                        .flatten(),
                    _ => None,
                };
                if let Some(d) = data_res {
                    if !d.is_empty() {
                        return Ok(Some(d));
                    }
                }
            }
        }
        Ok(None)
    }

    pub fn history(
        &mut self,
        username: &str,
        limit: usize,
        offset: usize,
        start_ts: Option<i64>,
        end_ts: Option<i64>,
        type_filter: Option<(u32, Option<u32>)>,
    ) -> Result<HistoryPage> {
        self.ensure_contacts()?;
        let tables = self.chat_tables(username)?;
        if tables.is_empty() {
            return Ok(HistoryPage {
                messages: Vec::new(),
                has_more: false,
            });
        }
        let offset_limit = offset.saturating_add(limit);
        let fetch_limit = offset_limit.saturating_add(1).max(1);
        let (where_sql, params) = build_filters(start_ts, end_ts, type_filter, None);
        let is_group = username.contains("@chatroom");
        let chat_display = self.chat_display(username);

        let mut db_idxs: Vec<usize> = tables.iter().map(|t| t.db_idx).collect();
        db_idxs.sort();
        db_idxs.dedup();
        for i in db_idxs {
            self.ensure_name2id(i)?;
        }

        let mut collected: Vec<(i64, i64, usize, Message)> = Vec::new();
        for ct in &tables {
            let path = {
                let dbs = self.dbs.as_ref().ok_or_else(|| anyhow!("消息库尚未索引"))?;
                dbs[ct.db_idx].path.clone()
            };
            let conn = Connection::open(&path)?;
            let sql = format!(
                "SELECT local_id, local_type, create_time, real_sender_id, message_content, WCDB_CT_message_content FROM [{}] {} ORDER BY create_time DESC, local_id DESC LIMIT ?",
                ct.table, where_sql
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut qparams: Vec<Value> = params.clone();
            qparams.push(Value::Integer(fetch_limit.min(i64::MAX as usize) as i64));
            let rows = stmt.query_map(rusqlite::params_from_iter(qparams.iter()), |r| {
                let ct_val: i64 = r.get::<_, Option<i64>>(5).unwrap_or(None).unwrap_or(0);
                let content_ref = r.get_ref(4)?;
                let content = decode_content(content_ref, ct_val);
                Ok(RawRow {
                    local_id: r.get::<_, Option<i64>>(0).unwrap_or(None).unwrap_or(0),
                    local_type: r.get::<_, Option<i64>>(1).unwrap_or(None).unwrap_or(0),
                    create_time: r.get::<_, Option<i64>>(2).unwrap_or(None).unwrap_or(0),
                    real_sender_id: r.get::<_, Option<i64>>(3).unwrap_or(None).unwrap_or(0),
                    content,
                })
            })?;
            for raw in rows.flatten() {
                let msg = self.build_message(username, &chat_display, is_group, ct.db_idx, raw);
                collected.push((msg.create_time, msg.local_id, ct.db_idx, msg));
            }
        }
        collected.sort_by_key(|x| std::cmp::Reverse((x.0, x.1, x.2)));
        // 每张表多取了 1 条，合并后仍多出 offset+limit 就说明还有更早的消息
        let has_more = collected.len() > offset_limit;
        let end = offset_limit.min(collected.len());
        let mut page: Vec<Message> = if offset < collected.len() {
            collected.drain(offset..end).map(|x| x.3).collect()
        } else {
            Vec::new()
        };
        page.reverse();
        Ok(HistoryPage {
            messages: page,
            has_more,
        })
    }

    pub fn search(
        &mut self,
        keyword: &str,
        chat: Option<&str>,
        limit: usize,
        start_ts: Option<i64>,
        end_ts: Option<i64>,
        type_filter: Option<(u32, Option<u32>)>,
    ) -> Result<Vec<SearchHit>> {
        let kw = keyword.trim();
        if kw.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_contacts()?;
        self.ensure_index()?;
        let kw_lower = kw.to_lowercase();
        let like = format!("%{}%", escape_like(kw));

        // (db_idx, table, username)
        let mut targets: Vec<(usize, String, String)> = Vec::new();
        if let Some(chat_name) = chat {
            let Some(username) = self.resolve_username(chat_name) else {
                bail!("找不到聊天对象: {}", chat_name);
            };
            let tables = self.chat_tables(&username)?;
            for t in tables {
                targets.push((t.db_idx, t.table, username.clone()));
            }
        } else {
            let dbs_len = self.dbs.as_ref().map(|d| d.len()).unwrap_or(0);
            for i in 0..dbs_len {
                self.ensure_name2id(i)?;
            }
            for i in 0..dbs_len {
                let (path, tables) = {
                    let db = &self.dbs.as_ref().unwrap()[i];
                    (db.path.clone(), db.tables.clone())
                };
                let n2i = self.name2id_cache.get(&i).cloned().unwrap_or_default();
                let mut md5map: HashMap<String, String> = HashMap::new();
                for u in n2i.values() {
                    md5map.entry(md5_hex(u)).or_insert_with(|| u.clone());
                }
                if !self.self_username.is_empty() {
                    md5map
                        .entry(md5_hex(&self.self_username))
                        .or_insert_with(|| self.self_username.clone());
                }
                let _ = path;
                for table in tables {
                    if let Some(hash) = table.strip_prefix("Msg_") {
                        if let Some(u) = md5map.get(hash) {
                            targets.push((i, table, u.clone()));
                        }
                    }
                }
            }
        }

        let (where_base, base_params) = build_filters(start_ts, end_ts, type_filter, Some(&like));
        let mut hits: Vec<(i64, i64, usize, SearchHit)> = Vec::new();
        for (db_idx, table, username) in &targets {
            let path = {
                let dbs = self.dbs.as_ref().unwrap();
                dbs[*db_idx].path.clone()
            };
            let Ok(conn) = Connection::open(&path) else {
                continue;
            };
            let sql = format!(
                "SELECT local_id, local_type, create_time, real_sender_id, message_content, WCDB_CT_message_content FROM [{}] {} ORDER BY create_time DESC, local_id DESC",
                table, where_base
            );
            let Ok(mut stmt) = conn.prepare(&sql) else {
                continue;
            };
            let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(base_params.iter()), |r| {
                let ct_val: i64 = r.get::<_, Option<i64>>(5).unwrap_or(None).unwrap_or(0);
                let content_ref = r.get_ref(4)?;
                let content = decode_content(content_ref, ct_val);
                Ok(RawRow {
                    local_id: r.get::<_, Option<i64>>(0).unwrap_or(None).unwrap_or(0),
                    local_type: r.get::<_, Option<i64>>(1).unwrap_or(None).unwrap_or(0),
                    create_time: r.get::<_, Option<i64>>(2).unwrap_or(None).unwrap_or(0),
                    real_sender_id: r.get::<_, Option<i64>>(3).unwrap_or(None).unwrap_or(0),
                    content,
                })
            }) else {
                continue;
            };
            let is_group = username.contains("@chatroom");
            let chat_display = self.chat_display(username);
            let mut found_here = 0usize;
            for raw in rows.flatten() {
                let msg = self.build_message(username, &chat_display, is_group, *db_idx, raw);
                let text_lower = msg.text.to_lowercase();
                let raw_lower = msg.raw.to_lowercase();
                if text_lower.contains(&kw_lower) || raw_lower.contains(&kw_lower) {
                    found_here += 1;
                    let snippet_src = if text_lower.contains(&kw_lower) {
                        msg.text.clone()
                    } else {
                        msg.raw.clone()
                    };
                    let snip = snippet(&snippet_src, kw, 120);
                    hits.push((
                        msg.create_time,
                        msg.local_id,
                        *db_idx,
                        SearchHit {
                            username: username.clone(),
                            chat: chat_display.clone(),
                            create_time: msg.create_time,
                            sender: msg.sender_label.clone(),
                            snippet: snip,
                            local_id: msg.local_id,
                            kind: msg.kind.clone(),
                            is_group,
                        },
                    ));
                    if found_here >= limit {
                        break;
                    }
                }
            }
        }
        hits.sort_by_key(|x| std::cmp::Reverse((x.0, x.1, x.2)));
        hits.truncate(limit);
        Ok(hits.into_iter().map(|x| x.3).collect())
    }

    pub fn stats(
        &mut self,
        username: &str,
        start_ts: Option<i64>,
        end_ts: Option<i64>,
    ) -> Result<Stats> {
        self.ensure_contacts()?;
        let tables = self.chat_tables(username)?;
        let mut st = Stats::default();
        if tables.is_empty() {
            return Ok(st);
        }
        let mut db_idxs: Vec<usize> = tables.iter().map(|t| t.db_idx).collect();
        db_idxs.sort();
        db_idxs.dedup();
        for i in db_idxs {
            self.ensure_name2id(i)?;
        }
        let (where_sql, params) = build_filters(start_ts, end_ts, None, None);
        let mut type_counts: HashMap<String, i64> = HashMap::new();
        let mut sender_counts: HashMap<String, i64> = HashMap::new();
        for ct in &tables {
            let path = {
                let dbs = self.dbs.as_ref().unwrap();
                dbs[ct.db_idx].path.clone()
            };
            let Ok(conn) = Connection::open(&path) else {
                continue;
            };
            // 类型分布 + 总数
            if let Ok(mut stmt) = conn.prepare(&format!(
                "SELECT (local_type & 4294967295) AS bt, COUNT(*) FROM [{}] {} GROUP BY bt",
                ct.table, where_sql
            )) {
                if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(params.iter()), |r| {
                    Ok((
                        r.get::<_, i64>(0).unwrap_or(0),
                        r.get::<_, i64>(1).unwrap_or(0),
                    ))
                }) {
                    for (bt, cnt) in rows.flatten() {
                        let label = crate::format::type_label(bt as u32).to_string();
                        let label = if label == "其他" {
                            format!("type={}", bt)
                        } else {
                            label
                        };
                        *type_counts.entry(label).or_insert(0) += cnt;
                        st.total += cnt;
                    }
                }
            }
            // 发送者排行
            if let Ok(mut stmt) = conn.prepare(&format!(
                "SELECT real_sender_id, COUNT(*) AS c FROM [{}] {} GROUP BY real_sender_id ORDER BY c DESC LIMIT 20",
                ct.table, where_sql
            )) {
                if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(params.iter()), |r| {
                    Ok((r.get::<_, i64>(0).unwrap_or(0), r.get::<_, i64>(1).unwrap_or(0)))
                }) {
                    for (sid, cnt) in rows.flatten() {
                        let uname = self
                            .name2id_cache
                            .get(&ct.db_idx)
                            .and_then(|m| m.get(&sid))
                            .cloned()
                            .unwrap_or_else(|| sid.to_string());
                        *sender_counts.entry(uname).or_insert(0) += cnt;
                    }
                }
            }
            // 小时分布
            if let Ok(mut stmt) = conn.prepare(&format!(
                "SELECT CAST(strftime('%H', create_time, 'unixepoch', 'localtime') AS INTEGER) AS h, COUNT(*) FROM [{}] {} GROUP BY h",
                ct.table, where_sql
            )) {
                if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(params.iter()), |r| {
                    Ok((r.get::<_, Option<i64>>(0).unwrap_or(None).unwrap_or(-1), r.get::<_, i64>(1).unwrap_or(0)))
                }) {
                    for (h, cnt) in rows.flatten() {
                        if (0..24).contains(&h) {
                            st.hourly[h as usize] += cnt;
                        }
                    }
                }
            };
        }
        let mut tb: Vec<(String, i64)> = type_counts.into_iter().collect();
        tb.sort_by_key(|x| std::cmp::Reverse(x.1));
        st.type_breakdown = tb;
        let mut ts: Vec<(String, i64)> = sender_counts.into_iter().collect();
        ts.sort_by_key(|x| std::cmp::Reverse(x.1));
        ts.truncate(10);
        st.top_senders = ts
            .into_iter()
            .map(|(u, c)| {
                let label = if u == self.self_username {
                    "我".to_string()
                } else if u.chars().all(|ch| ch.is_ascii_digit()) {
                    u
                } else {
                    self.display_or_username(&u)
                };
                (label, c)
            })
            .collect();
        Ok(st)
    }

    /// 读取/复用附件目录索引；目录 mtime 变化时自动重新扫描
    fn media_entries(&mut self, dir: &std::path::Path) -> Option<&[(i64, bool, PathBuf)]> {
        let sig = std::fs::metadata(dir)
            .ok()
            .and_then(|md| md.modified().ok())
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos());
        let stale = match self.media_dir_cache.get(dir) {
            Some((cached_sig, _)) => *cached_sig != sig,
            None => true,
        };
        if stale {
            let entries = read_media_dir(dir);
            self.media_dir_cache
                .insert(dir.to_path_buf(), (sig, entries));
        }
        self.media_dir_cache
            .get(dir)
            .map(|(_, entries)| entries.as_slice())
    }

    /// 从 message_resource.db 的 MessageResourceInfo.packed_info 提取图片/视频资源名（32 位十六进制）
    fn resource_name_for(&mut self, chat_username: &str, msg: &Message) -> Option<String> {
        let p = self.cache.get("message/message_resource.db")?;
        let conn = Connection::open(p).ok()?;
        let local_type = msg.local_type as i64;
        let mut packed: Option<Vec<u8>> = None;
        if let Ok(chat_id) = conn.query_row(
            "SELECT rowid FROM ChatName2Id WHERE user_name = ?1",
            [chat_username],
            |r| r.get::<_, i64>(0),
        ) {
            packed = conn
                .query_row(
                    "SELECT packed_info FROM MessageResourceInfo WHERE chat_id = ?1 AND message_local_id = ?2 AND message_create_time = ?3 AND message_local_type = ?4 ORDER BY message_id DESC LIMIT 1",
                    rusqlite::params![chat_id, msg.local_id, msg.create_time, local_type],
                    |r| r.get::<_, Vec<u8>>(0),
                )
                .ok();
        }
        if packed.is_none() {
            packed = conn
                .query_row(
                    "SELECT packed_info FROM MessageResourceInfo WHERE message_local_id = ?1 AND message_create_time = ?2 AND message_local_type = ?3 ORDER BY message_id DESC LIMIT 1",
                    rusqlite::params![msg.local_id, msg.create_time, local_type],
                    |r| r.get::<_, Vec<u8>>(0),
                )
                .ok();
        }
        let packed = packed?;
        resource_name_from_packed(&packed)
    }

    /// 按资源名在附件目录中定位具体文件（优先完整版，其次缩略图/原图）
    fn find_by_resource_name(dir: &std::path::Path, name: &str) -> Option<PathBuf> {
        for cand in [
            format!("{name}.dat"),
            format!("{name}.mp4"),
            format!("{name}.jpg"),
            format!("{name}.jpeg"),
            format!("{name}.png"),
            format!("{name}.gif"),
            format!("{name}.webp"),
            format!("{name}_h.dat"),
            format!("{name}_t.dat"),
        ] {
            let p = dir.join(cand);
            if p.is_file() {
                return Some(p);
            }
        }
        None
    }

    /// 媒体文件/目录提示（用于 --media 与导出）
    fn nearest_cached(&mut self, dir: &std::path::Path, ts: i64) -> Option<PathBuf> {
        let entries = self.media_entries(dir)?;
        nearest_in_entries(entries, ts)
    }

    /// 视频专用：优先挑选明文 .mp4，避免被同目录的缩略图抢中
    fn nearest_mp4(&mut self, dir: &std::path::Path, ts: i64) -> Option<PathBuf> {
        let entries = self.media_entries(dir)?;
        let mp4s: Vec<(i64, bool, PathBuf)> = entries
            .iter()
            .filter(|(_, _, p)| {
                p.extension()
                    .and_then(|s| s.to_str())
                    .map(|e| e.eq_ignore_ascii_case("mp4"))
                    .unwrap_or(false)
            })
            .cloned()
            .collect();
        if mp4s.is_empty() {
            None
        } else {
            nearest_in_entries(&mp4s, ts)
        }
    }

    pub fn media_hint(&mut self, chat_username: &str, msg: &Message) -> Option<String> {
        let account_dir = self.cache.db_dir.parent()?.to_path_buf();
        let msg_dir = account_dir.join("msg");
        let date = fmt_time(msg.create_time, "%Y-%m");
        match msg.base_type {
            49 => {
                if msg.kind == "文件" {
                    let title = appmsg_title(&msg.raw)?;
                    let dir = msg_dir.join("file").join(&date);
                    let target = dir.join(&title);
                    if target.is_file() {
                        return Some(target.to_string_lossy().to_string());
                    }
                    if let Some(entries) = self.media_entries(&dir) {
                        for (_, _, p) in entries {
                            let name = p.file_name()?.to_string_lossy().to_string();
                            if name.contains(&title) || title.contains(&name) {
                                return Some(p.to_string_lossy().to_string());
                            }
                        }
                    }
                }
                None
            }
            3 | 34 | 43 => {
                let sub = match msg.base_type {
                    3 => "Img",
                    43 => "Video",
                    _ => "Voice",
                };
                let attach = msg_dir
                    .join("attach")
                    .join(md5_hex(chat_username))
                    .join(&date)
                    .join(sub);
                if attach.is_dir() {
                    // 首选精确资源名匹配（避免多张图按修改时间误配到同一文件）
                    if let Some(name) = self.resource_name_for(chat_username, msg) {
                        if let Some(p) = Self::find_by_resource_name(&attach, &name) {
                            return Some(p.to_string_lossy().to_string());
                        }
                    }
                    if msg.base_type == 43 {
                        if let Some(p) = self.nearest_mp4(&attach, msg.create_time) {
                            return Some(p.to_string_lossy().to_string());
                        }
                    }
                    if let Some(p) = self.nearest_cached(&attach, msg.create_time) {
                        return Some(p.to_string_lossy().to_string());
                    }
                    return Some(attach.to_string_lossy().to_string());
                }
                if msg.base_type == 43 {
                    let vd = msg_dir.join("video").join(&date);
                    if vd.is_dir() {
                        // 视频目录同样优先按资源名精确命中 mp4
                        if let Some(name) = self.resource_name_for(chat_username, msg) {
                            if let Some(p) = Self::find_by_resource_name(&vd, &name) {
                                return Some(p.to_string_lossy().to_string());
                            }
                        }
                        if let Some(p) = self.nearest_mp4(&vd, msg.create_time) {
                            return Some(p.to_string_lossy().to_string());
                        }
                        if let Some(p) = self.nearest_cached(&vd, msg.create_time) {
                            return Some(p.to_string_lossy().to_string());
                        }
                        return Some(vd.to_string_lossy().to_string());
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// 分页拉取全部消息（按时间升序）
    pub fn history_all(
        &mut self,
        username: &str,
        start_ts: Option<i64>,
        end_ts: Option<i64>,
        max_messages: usize,
    ) -> Result<Vec<Message>> {
        // 每页内部是按时间升序的，页与页之间是"新→旧"；反转页序后拼起来就是全局升序
        let mut all: Vec<Message> = Vec::new();
        let mut offset = 0usize;
        let page_size = 2000usize;
        let mut chunks: Vec<Vec<Message>> = Vec::new();
        let mut collected = 0usize;
        loop {
            let page = self.history(username, page_size, offset, start_ts, end_ts, None)?;
            let got = page.messages.len();
            collected += got;
            offset += got;
            let has_more = page.has_more;
            chunks.push(page.messages);
            if !has_more || got == 0 || collected >= max_messages {
                break;
            }
        }
        for chunk in chunks.into_iter().rev() {
            all.extend(chunk);
        }
        // 只保留最新的 max_messages 条
        if all.len() > max_messages {
            all = all.split_off(all.len() - max_messages);
        }
        Ok(all)
    }

    /// 把消息整理成一行（用于文本输出）
    pub fn format_line(msg: &Message) -> String {
        let time = fmt_minute(msg.create_time);
        if msg.sender_label.is_empty() {
            format!("[{}] {}", time, msg.text)
        } else {
            format!("[{}] {}: {}", time, msg.sender_label, msg.text)
        }
    }

    /// 群聊成员列表（contact.db 的 chat_room + chatroom_member）
    pub fn group_members(&mut self, group: &str) -> Result<GroupInfo> {
        self.ensure_contacts()?;
        let username = self
            .resolve_username(group)
            .ok_or_else(|| anyhow!("找不到: {}", group))?;
        if !username.contains("@chatroom") {
            bail!("{} 不是一个群聊", group);
        }
        let display = self.chat_display(&username);
        let path = self
            .cache
            .get("contact/contact.db")
            .ok_or_else(|| anyhow!("无法解密 contact.db（缺少密钥或文件不存在）"))?;
        let conn = Connection::open(&path)?;
        let room_id: Option<i64> = conn
            .query_row(
                "SELECT id FROM contact WHERE username = ?1",
                [&username],
                |r| r.get(0),
            )
            .ok();
        let mut owner_raw = String::new();
        let mut members: Vec<GroupMember> = Vec::new();
        if let Some(room_id) = room_id {
            owner_raw = conn
                .query_row(
                    "SELECT owner FROM chat_room WHERE id = ?1",
                    [room_id],
                    |r| r.get::<_, Option<String>>(0),
                )
                .ok()
                .flatten()
                .unwrap_or_default();
            let mut ids: Vec<i64> = Vec::new();
            if let Ok(mut stmt) =
                conn.prepare("SELECT member_id FROM chatroom_member WHERE room_id = ?1")
            {
                if let Ok(rows) = stmt.query_map([room_id], |r| r.get::<_, i64>(0)) {
                    ids = rows.flatten().collect();
                }
            }
            if let Ok(mut stmt) =
                conn.prepare("SELECT username, nick_name, remark FROM contact WHERE id = ?1")
            {
                for id in ids {
                    if let Ok((uname, nick, remark)) = stmt.query_row([id], |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)
                                .unwrap_or(None)
                                .unwrap_or_default(),
                            r.get::<_, Option<String>>(1)
                                .unwrap_or(None)
                                .unwrap_or_default(),
                            r.get::<_, Option<String>>(2)
                                .unwrap_or(None)
                                .unwrap_or_default(),
                        ))
                    }) {
                        let n = nick.trim().to_string();
                        let rm = remark.trim().to_string();
                        let disp = if !rm.is_empty() {
                            rm.clone()
                        } else if !n.is_empty() {
                            n.clone()
                        } else {
                            uname.clone()
                        };
                        members.push(GroupMember {
                            username: uname,
                            nick_name: n,
                            remark: rm,
                            display_name: disp,
                        });
                    }
                }
            }
        }
        let owner_raw_for_sort = owner_raw.clone();
        members.sort_by(|a, b| {
            let ka = (
                a.username != owner_raw_for_sort,
                a.display_name.to_lowercase(),
            );
            let kb = (
                b.username != owner_raw_for_sort,
                b.display_name.to_lowercase(),
            );
            ka.cmp(&kb)
        });
        let owner = if owner_raw.is_empty() {
            String::new()
        } else {
            self.names
                .get(&owner_raw)
                .cloned()
                .unwrap_or_else(|| owner_raw.clone())
        };
        Ok(GroupInfo {
            group: display,
            username,
            owner,
            members,
        })
    }

    /// 收藏列表（favorite.db 的 fav_db_item）
    pub fn favorites(
        &mut self,
        limit: usize,
        type_filter: Option<&str>,
        query: Option<&str>,
    ) -> Result<Vec<FavoriteItem>> {
        self.ensure_contacts()?;
        let type_code = match type_filter.map(|s| s.trim().to_lowercase()).as_deref() {
            None | Some("") => None,
            Some("text") => Some(1),
            Some("image") => Some(2),
            Some("article") => Some(5),
            Some("card") => Some(19),
            Some("video") => Some(20),
            Some(other) => bail!(
                "未知收藏类型: {}（可选: text/image/article/card/video）",
                other
            ),
        };
        let path = self
            .cache
            .get("favorite/favorite.db")
            .ok_or_else(|| anyhow!("无法解密 favorite.db（缺少密钥或文件不存在）"))?;
        let conn = Connection::open(&path)?;
        let mut sql = String::from(
            "SELECT local_id, type, update_time, content, fromusr, realchatname FROM fav_db_item",
        );
        let mut conds: Vec<&str> = Vec::new();
        let mut params: Vec<Value> = Vec::new();
        if let Some(tc) = type_code {
            conds.push("type = ?");
            params.push(Value::Integer(tc));
        }
        if let Some(q) = query.map(str::trim).filter(|q| !q.is_empty()) {
            conds.push("content LIKE ? ESCAPE '\\'");
            params.push(Value::Text(format!("%{}%", escape_like(q))));
        }
        if !conds.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&conds.join(" AND "));
        }
        sql.push_str(" ORDER BY update_time DESC LIMIT ?");
        params.push(Value::Integer(limit as i64));
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |r| {
            Ok((
                r.get::<_, Option<i64>>(0).unwrap_or(None).unwrap_or(0),
                r.get::<_, Option<i64>>(1).unwrap_or(None).unwrap_or(0),
                r.get::<_, Option<i64>>(2).unwrap_or(None).unwrap_or(0),
                decode_content(r.get_ref(3)?, 0),
                r.get::<_, Option<String>>(4)
                    .unwrap_or(None)
                    .unwrap_or_default(),
                r.get::<_, Option<String>>(5)
                    .unwrap_or(None)
                    .unwrap_or_default(),
            ))
        })?;
        let mut out = Vec::new();
        for (local_id, typ, ts, content, fromusr, realchat) in rows.flatten() {
            let from = if fromusr.is_empty() {
                String::new()
            } else {
                self.names.get(&fromusr).cloned().unwrap_or(fromusr)
            };
            let source_chat = if realchat.is_empty() {
                String::new()
            } else {
                self.names.get(&realchat).cloned().unwrap_or(realchat)
            };
            out.push(FavoriteItem {
                id: local_id,
                type_code: typ,
                type_label: fav_type_label(typ),
                time: ts,
                summary: fav_parse_summary(&content, typ),
                from,
                source_chat,
            });
        }
        Ok(out)
    }

    /// 增量新消息：首次返回未读会话并记录状态，之后只返回比上次更新的会话
    pub fn new_messages(&mut self) -> Result<NewMessages> {
        let all: Vec<ChatItem> = self
            .sessions()?
            .into_iter()
            .filter(|c| !c.username.starts_with("@placeholder"))
            .collect();
        let state_dir = crate::config::state_dir();
        let state_path = state_dir.join("last_check.json");
        let prev: HashMap<String, i64> = std::fs::read_to_string(&state_path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let cur: HashMap<String, i64> = all
            .iter()
            .filter(|c| c.last_ts > 0)
            .map(|c| (c.username.clone(), c.last_ts))
            .collect();
        let _ = std::fs::create_dir_all(&state_dir);
        let _ = std::fs::write(&state_path, serde_json::to_string(&cur).unwrap_or_default());
        if prev.is_empty() {
            let items: Vec<ChatItem> = all.into_iter().filter(|c| c.unread > 0).collect();
            return Ok(NewMessages {
                first_call: true,
                items,
            });
        }
        let mut items: Vec<ChatItem> = all
            .into_iter()
            .filter(|c| c.last_ts > *prev.get(&c.username).unwrap_or(&0))
            .collect();
        items.sort_by_key(|c| c.last_ts);
        Ok(NewMessages {
            first_call: false,
            items,
        })
    }
}

fn fav_type_label(t: i64) -> String {
    match t {
        1 => "文本".to_string(),
        2 => "图片".to_string(),
        5 => "文章".to_string(),
        19 => "名片".to_string(),
        20 => "视频号".to_string(),
        other => format!("type={}", other),
    }
}

/// 从收藏的 XML 内容提取摘要（对齐 wechat-cli 的规则）
fn fav_parse_summary(content: &str, typ: i64) -> String {
    if content.trim().is_empty() {
        return String::new();
    }
    let Ok(doc) = roxmltree::Document::parse(content) else {
        return if typ == 2 {
            "[图片收藏]".to_string()
        } else {
            String::new()
        };
    };
    let item = if doc.root_element().tag_name().name() == "favitem" {
        Some(doc.root_element())
    } else {
        doc.descendants()
            .find(|n| n.is_element() && n.tag_name().name() == "favitem")
    };
    let Some(item) = item else {
        return String::new();
    };
    let direct = |tag: &str| -> String {
        item.children()
            .find(|c| c.is_element() && c.tag_name().name() == tag)
            .and_then(|n| n.text())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let any = |tag: &str| -> String {
        item.descendants()
            .find(|n| n.is_element() && n.tag_name().name() == tag)
            .and_then(|n| n.text())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    match typ {
        1 => direct("desc"),
        2 => "[图片收藏]".to_string(),
        5 => {
            let title = any("pagetitle");
            let desc = any("pagedesc");
            if desc.is_empty() {
                title
            } else if title.is_empty() {
                desc
            } else {
                format!("{} - {}", title, desc)
            }
        }
        19 => direct("desc"),
        20 => {
            let nickname = any("nickname");
            let desc = any("desc");
            let parts: Vec<&str> = [nickname.as_str(), desc.as_str()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect();
            if parts.is_empty() {
                "[视频号]".to_string()
            } else {
                parts.join(" ")
            }
        }
        _ => {
            let desc = direct("desc");
            if desc.is_empty() {
                "[收藏]".to_string()
            } else {
                desc
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fav_parse_samples() {
        let x = r#"<favitem type="1"><desc>hello&#x0A;world</desc></favitem>"#;
        assert_eq!(fav_parse_summary(x, 1), "hello\nworld");
        let x5 = r#"<favitem type="5"><weburlitem><pagetitle>T</pagetitle><pagedesc>D</pagedesc></weburlitem></favitem>"#;
        assert_eq!(fav_parse_summary(x5, 5), "T - D");
        assert_eq!(fav_parse_summary("<favitem type=\"2\"/>", 2), "[图片收藏]");
        assert_eq!(
            fav_parse_summary(
                "<favitem type=\"20\"><x><nickname>N</nickname><desc>d</desc></x></favitem>",
                20
            ),
            "N d"
        );
        assert_eq!(fav_parse_summary("<bad", 1), "");
        assert_eq!(fav_type_label(18), "type=18");
        assert_eq!(fav_type_label(5), "文章");
    }

    #[test]
    fn media_cache_invalidates_when_new_file_added() {
        use std::fs::{self, File, FileTimes};
        use std::time::{Duration, SystemTime};

        let account =
            std::env::temp_dir().join(format!("wxread_media_test_{}", std::process::id()));
        let db_dir = account.join("db_storage");
        let cache_dir = account.join("cache");
        let _ = fs::remove_dir_all(&account);
        fs::create_dir_all(&db_dir).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();

        let chat = "abc@chatroom";
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let old = now - Duration::from_secs(600);
        let ts_old = old.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        let month = fmt_time(ts_old, "%Y-%m");
        let dir = account
            .join("msg")
            .join("attach")
            .join(md5_hex(chat))
            .join(&month)
            .join("Img");
        fs::create_dir_all(&dir).unwrap();
        let p1 = dir.join("old.jpg");
        File::create(&p1)
            .unwrap()
            .set_times(FileTimes::new().set_modified(old))
            .unwrap();

        let mut wx = WeChat::new(DbCache::new(&db_dir, &cache_dir, HashMap::new()));
        let mk = |ts: i64| Message {
            local_id: 0,
            local_type: 3,
            base_type: 3,
            sub_type: 0,
            create_time: ts,
            real_sender_id: 0,
            sender_username: String::new(),
            sender_label: String::new(),
            is_self: false,
            kind: "图片".to_string(),
            text: "[图片]".to_string(),
            raw: String::new(),
        };
        assert!(wx
            .media_hint(chat, &mk(ts_old))
            .unwrap()
            .ends_with("old.jpg"));

        // 目录缓存命中后再新增附件，目录 mtime 变化应触发重扫，不能把新消息配到旧文件
        std::thread::sleep(Duration::from_millis(30));
        let p2 = dir.join("new.jpg");
        File::create(&p2)
            .unwrap()
            .set_times(FileTimes::new().set_modified(now))
            .unwrap();
        let ts_new = now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        assert!(wx
            .media_hint(chat, &mk(ts_new))
            .unwrap()
            .ends_with("new.jpg"));
        let _ = fs::remove_dir_all(&account);
    }

    #[test]
    fn plaintext_snapshot_reads_history_and_self_from_manifest() {
        use std::fs;
        let account =
            std::env::temp_dir().join(format!("wxread_snapshot_test_{}", std::process::id()));
        let db_dir = account.join("db_storage");
        let cache_dir = account.join("cache");
        let _ = fs::remove_dir_all(&account);
        fs::create_dir_all(db_dir.join("message")).unwrap();
        fs::create_dir_all(db_dir.join("contact")).unwrap();
        fs::create_dir_all(db_dir.join("session")).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(
            account.join("manifest.json"),
            r#"{"self_username":"wxid_me"}"#,
        )
        .unwrap();

        // 明文 contact.db：本人 + 联系人
        let cconn = Connection::open(db_dir.join("contact").join("contact.db")).unwrap();
        cconn
            .execute_batch(
                "CREATE TABLE contact(id INTEGER, username TEXT, nick_name TEXT, remark TEXT, alias TEXT);
                 INSERT INTO contact VALUES(1, 'wxid_me', '我', '', '');
                 INSERT INTO contact VALUES(2, 'bob', 'Bob', '老鲍', 'bob_alias');",
            )
            .unwrap();
        drop(cconn);

        // 明文 message_0.db：Name2Id + 会话消息表
        let bob_table = format!("Msg_{}", md5_hex("bob"));
        let grp_table = format!("Msg_{}", md5_hex("grp@chatroom"));
        let mconn = Connection::open(db_dir.join("message").join("message_0.db")).unwrap();
        mconn
            .execute_batch(&format!(
                "CREATE TABLE Name2Id(user_name TEXT);
                 INSERT INTO Name2Id(rowid, user_name) VALUES(1, 'wxid_me');
                 INSERT INTO Name2Id(rowid, user_name) VALUES(2, 'bob');
                 CREATE TABLE [{bob_table}](
                    local_id INTEGER, local_type INTEGER, create_time INTEGER,
                    real_sender_id INTEGER, message_content TEXT, WCDB_CT_message_content INTEGER);
                 INSERT INTO [{bob_table}] VALUES(1, 1, 1767225600, 1, 'hello snapshot', 0);
                 INSERT INTO [{bob_table}] VALUES(2, 1, 1767225660, 2, 'hi', 0);
                 CREATE TABLE [{grp_table}](
                    local_id INTEGER, local_type INTEGER, create_time INTEGER,
                    real_sender_id INTEGER, message_content TEXT, WCDB_CT_message_content INTEGER);"
            ))
            .unwrap();
        drop(mconn);

        // 明文 session.db：私聊摘要里的 “:\n” 不能被当成群聊前缀裁掉；群聊摘要要裁掉发送者前缀
        let sconn = Connection::open(db_dir.join("session").join("session.db")).unwrap();
        sconn
            .execute_batch(
                "CREATE TABLE SessionTable(
                    username TEXT, unread_count INTEGER, summary TEXT, last_timestamp INTEGER,
                    last_msg_type INTEGER, last_msg_sender TEXT, last_sender_display_name TEXT);
                 INSERT INTO SessionTable VALUES('bob', 1, '备注:\n原文保留', 1767225660, 1, '', '');
                 INSERT INTO SessionTable VALUES('grp@chatroom', 2, 'wxid_alice:\n群消息摘要', 1767225700, 1, 'wxid_alice', 'Alice');",
            )
            .unwrap();
        drop(sconn);

        let mut wx = WeChat::new(DbCache::new(&db_dir, &cache_dir, HashMap::new()));
        let sessions = wx.sessions().expect("快照明文 session.db 应可直接读取");
        let bob_s = sessions.iter().find(|c| c.username == "bob").unwrap();
        assert_eq!(bob_s.summary, "备注:\n原文保留");
        let grp_s = sessions
            .iter()
            .find(|c| c.username == "grp@chatroom")
            .unwrap();
        assert_eq!(grp_s.summary, "群消息摘要");
        assert_eq!(wx.self_username, "wxid_me");

        let page = wx
            .history("bob", 10, 0, None, None, None)
            .expect("快照明文消息库应可建立索引并读取历史");
        assert_eq!(page.messages.len(), 2);
        let first = page.messages.first().unwrap();
        assert_eq!(first.text, "hello snapshot");
        assert!(first.is_self);
        assert_eq!(first.sender_label, "我");

        let _ = fs::remove_dir_all(&account);
    }
}
