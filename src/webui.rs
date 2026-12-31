//! 图形界面：本机 HTTP 服务 + 内嵌网页 UI，用 Edge 应用窗口（或默认浏览器）打开
//! 只监听 127.0.0.1 随机端口，所有接口都要会话 token；不联网、只读。

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::cache::DbCache;
use crate::config;
use crate::keys;
use crate::timeutil::{fmt_minute, fmt_short, fmt_time, parse_range};
use crate::wechat::WeChat;

const INDEX_HTML: &str = include_str!("webui.html");
const FAVICON: &[u8] = include_bytes!("../assets/wxread.ico");
const SPONSOR_JSON: &str = include_str!("../sponsor.json");

struct AppState {
    wx: Mutex<WeChat>,
    token: String,
    db_dir: Mutex<String>,
    shutdown: AtomicBool,
    last_seen: Mutex<Instant>,
}

fn touch(state: &AppState) {
    if let Ok(mut t) = state.last_seen.lock() {
        *t = Instant::now();
    }
}

struct ApiError {
    code: u16,
    msg: String,
}

impl ApiError {
    fn bad(msg: impl Into<String>) -> Self {
        ApiError {
            code: 400,
            msg: msg.into(),
        }
    }
    fn not_found(msg: impl Into<String>) -> Self {
        ApiError {
            code: 404,
            msg: msg.into(),
        }
    }
    fn internal(msg: impl Into<String>) -> Self {
        ApiError {
            code: 500,
            msg: msg.into(),
        }
    }
}

fn make_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    format!("{:016x}{:08x}", nanos as u64, pid)
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let h = (hex_digit(bytes[i + 1]), hex_digit(bytes[i + 2]));
                if let (Some(a), Some(b)) = h {
                    out.push((a << 4) | b);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        let ok = b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.' | b'~');
        if ok {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn parse_query(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(percent_decode(k), percent_decode(v));
    }
    map
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        _ => "OK",
    }
}

fn send_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    extra_headers: &[(&str, String)],
) {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n",
        status,
        reason(status),
        content_type,
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn send_json(stream: &mut TcpStream, status: u16, v: &Value) {
    let body =
        serde_json::to_vec(v).unwrap_or_else(|_| b"{\"error\":\"serialize failed\"}".to_vec());
    send_response(
        stream,
        status,
        "application/json; charset=utf-8",
        &body,
        &[],
    );
}

fn err_json(msg: &str) -> Value {
    json!({ "error": msg })
}

pub fn launch(
    db_dir_arg: Option<&str>,
    no_open: bool,
    port: u16,
    hide_console: bool,
) -> Result<()> {
    let cfg = config::load(db_dir_arg)?;
    let keys = keys::load_keys_for(&cfg.keys_file, &cfg.state_dir.join("keys.json"));
    if keys.is_empty() && !crate::cache::dir_is_plaintext(&cfg.db_dir) {
        bail!("尚未初始化密钥。请先运行: wxread init");
    }
    let mut wx = WeChat::new(DbCache::new(&cfg.db_dir, &cfg.cache_dir, keys));
    // 启动时先读一遍会话，尽早暴露解密/配置问题
    wx.sessions()
        .context("读取会话失败（请检查微信是否已初始化、数据目录是否正确）")?;
    let db_dir = cfg.db_dir.to_string_lossy().to_string();

    let listener = TcpListener::bind(("127.0.0.1", port))
        .with_context(|| format!("无法监听本机端口 {}", port))?;
    listener.set_nonblocking(true)?;
    let real_port = listener.local_addr()?.port();
    let token = make_token();
    let state = Arc::new(AppState {
        wx: Mutex::new(wx),
        token: token.clone(),
        db_dir: Mutex::new(db_dir),
        shutdown: AtomicBool::new(false),
        last_seen: Mutex::new(Instant::now()),
    });

    let url = format!("http://127.0.0.1:{}/?t={}", real_port, token);
    println!("wxread 图形界面已启动: {}", url);
    println!("（关闭图形窗口后，可在此终端按 Ctrl+C 结束服务）");

    if !no_open {
        match open_browser(&url) {
            Ok(()) => {
                // 双击启动时隐藏随程序弹出的黑框，界面退出/空闲后进程自动结束
                if hide_console {
                    hide_own_console();
                }
            }
            Err(e) => {
                eprintln!(
                    "[!] 自动打开窗口失败: {:#}，请手动在浏览器打开上面的地址",
                    e
                );
            }
        }
    }

    // 非阻塞 accept：支持网页点“退出”、窗口关闭后空闲自动退出
    loop {
        if state.shutdown.load(Ordering::SeqCst) {
            break;
        }
        if let Ok(t) = state.last_seen.lock() {
            if t.elapsed() > Duration::from_secs(600) {
                break;
            }
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let st = state.clone();
                thread::spawn(move || {
                    let _ = handle_connection(stream, &st);
                });
            }
            Err(ref e) if e.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(120));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(120));
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn hide_own_console() {
    use windows_sys::Win32::System::Console::{GetConsoleProcessList, GetConsoleWindow};
    use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};
    unsafe {
        // 只有控制台是本次启动独占的（双击场景）才隐藏；从已有终端里运行时保留终端
        let mut pids = [0u32; 4];
        let n = GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32);
        if n <= 1 {
            let hwnd = GetConsoleWindow();
            if !hwnd.is_null() {
                ShowWindow(hwnd, SW_HIDE);
            }
        }
    }
}

#[cfg(not(windows))]
fn hide_own_console() {}

fn find_edge() -> Option<String> {
    let candidates = [
        std::env::var("ProgramFiles(x86)")
            .ok()
            .map(|p| format!("{}\\Microsoft\\Edge\\Application\\msedge.exe", p)),
        std::env::var("ProgramFiles")
            .ok()
            .map(|p| format!("{}\\Microsoft\\Edge\\Application\\msedge.exe", p)),
        std::env::var("LocalAppData")
            .ok()
            .map(|p| format!("{}\\Microsoft\\Edge\\Application\\msedge.exe", p)),
    ];
    candidates
        .into_iter()
        .flatten()
        .find(|c| std::path::Path::new(c).is_file())
}

fn open_browser(url: &str) -> Result<()> {
    if let Some(edge) = find_edge() {
        let mut cmd = std::process::Command::new(edge);
        cmd.arg(format!("--app={}", url))
            .arg("--window-size=1360,880");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.spawn().context("启动 Edge 应用窗口失败")?;
        return Ok(());
    }
    #[cfg(windows)]
    {
        let mut cmd = std::process::Command::new("cmd");
        cmd.args(["/C", "start", "", url]);
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.spawn().context("调用系统默认浏览器失败")?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .context("调用默认浏览器失败")?;
        Ok(())
    }
}

fn handle_connection(mut stream: TcpStream, state: &Arc<AppState>) -> Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    loop {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 65536 {
            break;
        }
    }
    if buf.is_empty() {
        return Ok(());
    }
    let req = String::from_utf8_lossy(&buf);
    let mut lines = req.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    if method != "GET" {
        send_json(&mut stream, 405, &err_json("只支持 GET"));
        return Ok(());
    }

    let (path, query_str) = target.split_once('?').unwrap_or((target, ""));
    let params = parse_query(query_str);

    // 静态首页（内嵌 token）与 favicon 不需要 token 头
    if path == "/" || path == "/index.html" {
        touch(state);
        let html = INDEX_HTML.replace("__WXREAD_TOKEN__", &state.token);
        send_response(
            &mut stream,
            200,
            "text/html; charset=utf-8",
            html.as_bytes(),
            &[("X-Frame-Options", "DENY".to_string())],
        );
        return Ok(());
    }
    if path == "/favicon.ico" {
        send_response(&mut stream, 200, "image/x-icon", FAVICON, &[]);
        return Ok(());
    }

    // 所有 /api 请求都要携带 token
    let mut token_header = String::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("x-wxread-token") {
                token_header = v.trim().to_string();
                break;
            }
        }
    }
    let token_ok = token_header == state.token
        || (path == "/api/media" && params.get("t").map(|s| s == &state.token).unwrap_or(false));
    if !token_ok {
        send_json(
            &mut stream,
            401,
            &err_json("未授权：请从 wxread 启动的窗口访问"),
        );
        return Ok(());
    }
    touch(state);

    match route(path, &params, state) {
        Ok(RouteOut::Json(v)) => send_json(&mut stream, 200, &v),
        Ok(RouteOut::Raw { content_type, body }) => {
            send_response(
                &mut stream,
                200,
                content_type,
                &body,
                &[("Cache-Control", "no-store".to_string())],
            );
        }
        Ok(RouteOut::File {
            filename,
            content_type,
            body,
        }) => {
            let disp = format!(
                "attachment; filename=\"wxread_export\"; filename*=UTF-8''{}",
                url_encode(&filename)
            );
            send_response(
                &mut stream,
                200,
                content_type,
                &body,
                &[
                    ("Content-Disposition", disp),
                    ("X-Wxread-Filename", url_encode(&filename)),
                ],
            );
        }
        Err(e) => send_json(&mut stream, e.code, &err_json(&e.msg)),
    }
    Ok(())
}

enum RouteOut {
    Json(Value),
    Raw {
        content_type: &'static str,
        body: Vec<u8>,
    },
    File {
        filename: String,
        content_type: &'static str,
        body: Vec<u8>,
    },
}

fn route(
    path: &str,
    p: &HashMap<String, String>,
    state: &Arc<AppState>,
) -> std::result::Result<RouteOut, ApiError> {
    let q = |k: &str| -> Option<&str> { p.get(k).map(|s| s.as_str()) };
    let q_usize = |k: &str, def: usize| -> usize {
        p.get(k)
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(def)
    };
    match path {
        "/api/ping" => Ok(RouteOut::Json(json!({"ok": true}))),
        "/api/shutdown" => {
            state.shutdown.store(true, Ordering::SeqCst);
            Ok(RouteOut::Json(json!({"ok": true})))
        }
        "/api/me" => api_me(state),
        "/api/sponsor" => Ok(RouteOut::Json(sanitized_sponsor_config(SPONSOR_JSON))),
        "/api/accounts" => api_accounts(state),
        "/api/switch" => {
            let db = q("db_dir").ok_or_else(|| ApiError::bad("缺少 db_dir 参数"))?;
            api_switch_account(state, db)
        }
        "/api/sessions" => api_sessions(
            state,
            q_usize("limit", 2000),
            q("all").map(|s| s == "1").unwrap_or(false),
        ),
        "/api/history" => {
            let chat = q("chat").ok_or_else(|| ApiError::bad("缺少 chat 参数"))?;
            api_history(
                state,
                chat,
                q_usize("limit", 80),
                q_usize("offset", 0),
                q("start").unwrap_or(""),
                q("end").unwrap_or(""),
                q("type"),
                q("anchor"),
                q("media").map(|s| s == "1").unwrap_or(false),
            )
        }
        "/api/media" => {
            let chat = q("chat").ok_or_else(|| ApiError::bad("缺少 chat 参数"))?;
            let id = q("id")
                .and_then(|s| s.trim().parse::<i64>().ok())
                .ok_or_else(|| ApiError::bad("缺少或无效的 id 参数"))?;
            api_media(state, chat, id)
        }
        "/api/snapshot" => api_snapshot(state, q("media").map(|s| s == "1").unwrap_or(false)),
        "/api/search" => {
            let kw = q("q").unwrap_or("");
            api_search(
                state,
                kw,
                q("chat"),
                q_usize("limit", 80),
                q("start").unwrap_or(""),
                q("end").unwrap_or(""),
                q("type"),
            )
        }
        "/api/stats" => {
            let chat = q("chat").ok_or_else(|| ApiError::bad("缺少 chat 参数"))?;
            api_stats(
                state,
                chat,
                q("start").unwrap_or(""),
                q("end").unwrap_or(""),
            )
        }
        "/api/members" => {
            let group = q("group").ok_or_else(|| ApiError::bad("缺少 group 参数"))?;
            api_members(state, group)
        }
        "/api/unread" => api_unread(state, q_usize("limit", 500)),
        "/api/favorites" => api_favorites(state, q_usize("limit", 200), q("type"), q("query")),
        "/api/contacts" => api_contacts(state, q("query").unwrap_or(""), q_usize("limit", 200)),
        "/api/export" => {
            if let Some(chats_raw) = q("chats") {
                let chats: Vec<String> = chats_raw
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                if chats.is_empty() {
                    return Err(ApiError::bad("请至少选择一个要导出的会话"));
                }
                let kinds_raw = q("kinds");
                let kinds: Vec<String> = kinds_raw
                    .unwrap_or("")
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                if kinds_raw.is_some() && kinds.is_empty() {
                    return Err(ApiError::bad("请至少选择一种消息类型"));
                }
                api_export_bundle(
                    state,
                    &chats,
                    q("format").unwrap_or("md"),
                    q("start").unwrap_or(""),
                    q("end").unwrap_or(""),
                    q_usize("limit", 500),
                    q("media").map(|s| s == "1").unwrap_or(false),
                    &kinds,
                )
            } else {
                let chat = q("chat").ok_or_else(|| ApiError::bad("缺少 chat 或 chats 参数"))?;
                api_export(
                    state,
                    chat,
                    q("format").unwrap_or("md"),
                    q("start").unwrap_or(""),
                    q("end").unwrap_or(""),
                    q_usize("limit", 500),
                    q("media").map(|s| s == "1").unwrap_or(false),
                )
            }
        }
        _ => Err(ApiError::not_found(format!("未知接口: {}", path))),
    }
}

fn lock_wx<'a>(state: &'a Arc<AppState>) -> std::sync::MutexGuard<'a, WeChat> {
    state.wx.lock().unwrap_or_else(|e| e.into_inner())
}

fn friendly_chat_name(username: &str, display: String) -> String {
    if username == "brandsessionholder" && (display.is_empty() || display == username) {
        "服务号".to_string()
    } else {
        display
    }
}

fn map_anyhow(e: anyhow::Error) -> ApiError {
    let msg = format!("{:#}", e);
    if msg.contains("找不到") || msg.contains("没有可导出") {
        ApiError::not_found(msg)
    } else if msg.contains("时间格式无效")
        || msg.contains("不能晚于")
        || msg.contains("未知消息类型")
        || msg.contains("未知收藏类型")
        || msg.contains("未知导出格式")
        || msg.contains("请至少")
    {
        ApiError::bad(msg)
    } else {
        ApiError::internal(msg)
    }
}

fn safe_sponsor_url(v: Option<&Value>) -> Option<String> {
    let raw = v?.as_str()?.trim();
    if raw.starts_with("https://")
        && raw.len() > "https://".len()
        && !raw.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        Some(raw.to_string())
    } else {
        None
    }
}

/// 读取内置赞助配置，只保留字段完整且为 HTTPS 的外部链接，避免错误配置把界面带到非预期地址。
fn sanitized_sponsor_config(raw: &str) -> Value {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return json!({ "enabled": false });
    };
    let text = |key: &str| -> String {
        v.get(key)
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let mut channels = Vec::new();
    if let Some(arr) = v.get("channels").and_then(|x| x.as_array()) {
        for ch in arr {
            let label = ch
                .get("label")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim();
            let hint = ch.get("hint").and_then(|x| x.as_str()).unwrap_or("").trim();
            let Some(url) = safe_sponsor_url(ch.get("url")) else {
                continue;
            };
            if label.is_empty() {
                continue;
            }
            channels.push(json!({ "label": label, "url": url, "hint": hint }));
        }
    }
    json!({
        "enabled": v.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false),
        "title": text("title"),
        "summary": text("summary"),
        "note": text("note"),
        "website_url": safe_sponsor_url(v.get("website_url")).unwrap_or_default(),
        "channels": channels,
    })
}

fn api_me(state: &Arc<AppState>) -> std::result::Result<RouteOut, ApiError> {
    let mut wx = lock_wx(state);
    let _ = wx.ensure_contacts();
    let (self_user, self_name) = (
        wx.self_username.clone(),
        wx.display_or_username(&wx.self_username),
    );
    let db_dir = state.db_dir.lock().map(|g| g.clone()).unwrap_or_default();
    Ok(RouteOut::Json(json!({
        "self_username": self_user,
        "self_name": self_name,
        "db_dir": db_dir,
        "version": env!("CARGO_PKG_VERSION"),
    })))
}

fn api_accounts(state: &Arc<AppState>) -> std::result::Result<RouteOut, ApiError> {
    let cur = state.db_dir.lock().map(|g| g.clone()).unwrap_or_default();
    let cur_norm = cur.replace('/', "\\").to_lowercase();
    let mut items: Vec<(bool, Value)> = Vec::new();
    for db_dir in config::scan_db_dirs() {
        let Ok(cfg) = config::load_for_dir(&db_dir) else {
            continue;
        };
        let ks = keys::load_keys_for(&cfg.keys_file, &cfg.state_dir.join("keys.json"));
        let keys_ready = !ks.is_empty() || crate::cache::dir_is_plaintext(&cfg.db_dir);
        let account = cfg
            .db_dir
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let ts = std::fs::metadata(cfg.db_dir.join("message"))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let path = cfg.db_dir.to_string_lossy().to_string();
        let is_current = path.replace('/', "\\").to_lowercase() == cur_norm;
        items.push((
            is_current,
            json!({
                "account": account,
                "path": path,
                "keys_ready": keys_ready,
                "current": is_current,
                "last_active": if ts > 0 { fmt_time(ts, "%Y-%m-%d %H:%M") } else { String::new() },
            }),
        ));
    }
    // 当前账号排在最前
    items.sort_by_key(|(is_cur, _)| if *is_cur { 0 } else { 1 });
    let accounts: Vec<Value> = items.into_iter().map(|(_, v)| v).collect();
    Ok(RouteOut::Json(
        json!({"current": cur, "accounts": accounts}),
    ))
}

fn api_switch_account(
    state: &Arc<AppState>,
    db_dir: &str,
) -> std::result::Result<RouteOut, ApiError> {
    let cfg = config::load_for_dir(std::path::Path::new(db_dir))
        .map_err(|e| ApiError::bad(e.to_string()))?;
    let ks = keys::load_keys_for(&cfg.keys_file, &cfg.state_dir.join("keys.json"));
    if ks.is_empty() && !crate::cache::dir_is_plaintext(&cfg.db_dir) {
        return Err(ApiError::bad(
            "该账号尚未初始化密钥，请先登录该账号微信并运行 wxread init --db-dir ...",
        ));
    }
    let mut wx = WeChat::new(DbCache::new(&cfg.db_dir, &cfg.cache_dir, ks));
    wx.sessions()
        .map_err(|e| ApiError::internal(format!("读取该账号会话失败: {:#}", e)))?;
    let path_str = cfg.db_dir.to_string_lossy().to_string();
    {
        let mut guard = lock_wx(state);
        *guard = wx;
    }
    if let Ok(mut d) = state.db_dir.lock() {
        *d = path_str.clone();
    }
    crate::imagekey::clear_memory_cache();
    let _ = config::save_db_dir(&cfg.db_dir);
    Ok(RouteOut::Json(json!({"ok": true, "db_dir": path_str})))
}

fn api_sessions(
    state: &Arc<AppState>,
    limit: usize,
    all: bool,
) -> std::result::Result<RouteOut, ApiError> {
    let mut wx = lock_wx(state);
    let list = wx.sessions().map_err(map_anyhow)?;
    let arr: Vec<Value> = list
        .into_iter()
        .filter(|c| all || !c.username.starts_with("@placeholder"))
        .take(limit)
        .map(|c| {
            json!({
                "username": c.username,
                "chat": friendly_chat_name(&c.username, c.display.clone()),
                "is_group": c.is_group,
                "unread": c.unread,
                "last_message": c.summary,
                "msg_type": c.msg_type,
                "sender": c.last_sender,
                "timestamp": c.last_ts,
                "time": fmt_short(c.last_ts),
            })
        })
        .collect();
    Ok(RouteOut::Json(Value::Array(arr)))
}

#[allow(clippy::too_many_arguments)]
fn api_history(
    state: &Arc<AppState>,
    chat: &str,
    limit: usize,
    offset: usize,
    start: &str,
    end: &str,
    type_name: Option<&str>,
    anchor: Option<&str>,
    media: bool,
) -> std::result::Result<RouteOut, ApiError> {
    let mut wx = lock_wx(state);
    let username = wx
        .resolve_username(chat)
        .ok_or_else(|| ApiError::not_found(format!("找不到聊天对象: {}", chat)))?;
    let (start_ts0, end_ts0) = parse_range(start, end).map_err(map_anyhow)?;
    let (start_ts, end_ts) = if let Some(a) = anchor.and_then(|s| s.trim().parse::<i64>().ok()) {
        (start_ts0, Some(a))
    } else {
        (start_ts0, end_ts0)
    };
    let type_opt = type_name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let filter = crate::type_filter_from_name(&type_opt).map_err(map_anyhow)?;
    let page = wx
        .history(&username, limit, offset, start_ts, end_ts, filter)
        .map_err(map_anyhow)?;
    let mut messages = page.messages;
    if media {
        for m in &mut messages {
            if let Some(p) = wx.media_hint(&username, m) {
                m.text = format!("{} {}", m.text, p);
            }
        }
    }
    let image_ok = messages.iter().any(|m| m.base_type == 3)
        && crate::imagekey::ensure_image_key(&wx.cache.db_dir).is_ok();
    let voice_ok = messages.iter().any(|m| m.base_type == 34)
        && !wx.message_db_files("message/media_").is_empty();
    let display = friendly_chat_name(&username, wx.chat_display(&username));
    let mut msgs: Vec<Value> = Vec::with_capacity(messages.len());
    for m in &messages {
        let mut att = "";
        if m.base_type == 3 {
            if let Some(p) = wx.media_hint(&username, m) {
                let ext = std::path::Path::new(&p)
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                if matches!(
                    ext.as_str(),
                    "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp"
                ) || (ext == "dat"
                    && (image_ok
                        || !crate::media::dat_requires_image_key(std::path::Path::new(&p))))
                {
                    att = "image";
                }
            }
        } else if m.base_type == 34 && voice_ok {
            att = "voice";
        } else if m.base_type == 43 {
            if let Some(p) = wx.media_hint(&username, m) {
                let ext = std::path::Path::new(&p)
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                if ext == "mp4" {
                    att = "video";
                }
            }
        }
        msgs.push(json!({
            "id": m.local_id,
            "timestamp": m.create_time,
            "time": fmt_minute(m.create_time),
            "sender": m.sender_label,
            "sender_username": m.sender_username,
            "is_self": m.is_self,
            "kind": m.kind,
            "text": m.text,
            "att": att,
        }));
    }
    Ok(RouteOut::Json(json!({
        "chat": display,
        "username": username,
        "is_group": username.contains("@chatroom"),
        "messages": msgs,
        "count": messages.len(),
        "has_more": page.has_more,
        "offset": offset,
        "limit": limit,
    })))
}

fn api_media(
    state: &Arc<AppState>,
    chat: &str,
    local_id: i64,
) -> std::result::Result<RouteOut, ApiError> {
    let mut wx = lock_wx(state);
    let username = wx
        .resolve_username(chat)
        .ok_or_else(|| ApiError::not_found(format!("找不到聊天对象: {}", chat)))?;
    let msg = wx
        .message_by_local_id(&username, local_id)
        .map_err(map_anyhow)?
        .ok_or_else(|| ApiError::not_found("消息不存在"))?;
    match msg.base_type {
        3 => {
            let path = wx
                .media_hint(&username, &msg)
                .ok_or_else(|| ApiError::not_found("未找到图片缓存文件"))?;
            let p = std::path::Path::new(&path);
            let ext = p
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_lowercase();
            let (bytes, ext_out) = if ext == "dat" {
                let key = crate::imagekey::ensure_image_key(&wx.cache.db_dir).ok();
                crate::media::decrypt_dat_file_with_optional_key(p, key.as_ref())
                    .map_err(|e| ApiError::not_found(e.to_string()))?
            } else {
                let b = std::fs::read(p)
                    .map_err(|e| ApiError::not_found(format!("读取图片失败: {e}")))?;
                let e = crate::media::image_ext(&b)
                    .ok_or_else(|| ApiError::not_found("不是受支持的图片格式"))?;
                (b, e.to_string())
            };
            Ok(RouteOut::Raw {
                content_type: crate::media::mime_for_ext(&ext_out),
                body: bytes,
            })
        }
        34 => {
            let wav = crate::media::voice_wav_for_message(&mut wx, &username, &msg)
                .map_err(map_anyhow)?;
            Ok(RouteOut::Raw {
                content_type: "audio/wav",
                body: wav,
            })
        }
        43 => {
            let path = wx
                .media_hint(&username, &msg)
                .ok_or_else(|| ApiError::not_found("未找到视频缓存文件"))?;
            let p = std::path::Path::new(&path);
            let ext = p
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_lowercase();
            if ext == "mp4" {
                let b = std::fs::read(p)
                    .map_err(|e| ApiError::not_found(format!("读取视频失败: {e}")))?;
                Ok(RouteOut::Raw {
                    content_type: "video/mp4",
                    body: b,
                })
            } else {
                Err(ApiError::not_found("该视频为加密缓存，暂不支持在线播放"))
            }
        }
        _ => Err(ApiError::bad("该消息类型不支持媒体预览")),
    }
}

fn api_snapshot(
    state: &Arc<AppState>,
    with_media: bool,
) -> std::result::Result<RouteOut, ApiError> {
    let mut wx = lock_wx(state);
    let info = crate::snapshot::create_snapshot(&mut wx, with_media, None).map_err(map_anyhow)?;
    Ok(RouteOut::Json(json!({
        "ok": true,
        "path": info.path,
        "db_files": info.db_files,
        "with_media": info.with_media,
        "media_files": info.media_files,
        "media_bytes": info.media_bytes,
        "has_image_key": info.has_image_key,
        "created_at": info.created_at,
    })))
}

fn api_search(
    state: &Arc<AppState>,
    keyword: &str,
    chat: Option<&str>,
    limit: usize,
    start: &str,
    end: &str,
    type_name: Option<&str>,
) -> std::result::Result<RouteOut, ApiError> {
    let mut wx = lock_wx(state);
    let (start_ts, end_ts) = parse_range(start, end).map_err(map_anyhow)?;
    let type_opt = type_name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let filter = crate::type_filter_from_name(&type_opt).map_err(map_anyhow)?;
    let hits = wx
        .search(keyword, chat, limit, start_ts, end_ts, filter)
        .map_err(map_anyhow)?;
    let arr: Vec<Value> = hits
        .iter()
        .map(|h| {
            json!({
                "username": h.username,
                "chat": h.chat,
                "is_group": h.is_group,
                "sender": h.sender,
                "kind": h.kind,
                "snippet": h.snippet,
                "timestamp": h.create_time,
                "time": fmt_short(h.create_time),
                "local_id": h.local_id,
            })
        })
        .collect();
    Ok(RouteOut::Json(Value::Array(arr)))
}

fn api_stats(
    state: &Arc<AppState>,
    chat: &str,
    start: &str,
    end: &str,
) -> std::result::Result<RouteOut, ApiError> {
    let mut wx = lock_wx(state);
    let username = wx
        .resolve_username(chat)
        .ok_or_else(|| ApiError::not_found(format!("找不到聊天对象: {}", chat)))?;
    let (start_ts, end_ts) = parse_range(start, end).map_err(map_anyhow)?;
    let display = wx.chat_display(&username);
    let st = wx.stats(&username, start_ts, end_ts).map_err(map_anyhow)?;
    Ok(RouteOut::Json(json!({
        "chat": display,
        "username": username,
        "total": st.total,
        "type_breakdown": st.type_breakdown.iter().map(|(k, v)| json!({"type": k, "count": v})).collect::<Vec<_>>(),
        "top_senders": st.top_senders.iter().map(|(k, v)| json!({"name": k, "count": v})).collect::<Vec<_>>(),
        "hourly": st.hourly,
    })))
}

fn api_members(state: &Arc<AppState>, group: &str) -> std::result::Result<RouteOut, ApiError> {
    let mut wx = lock_wx(state);
    let info = wx.group_members(group).map_err(map_anyhow)?;
    Ok(RouteOut::Json(json!({
        "group": info.group,
        "username": info.username,
        "member_count": info.members.len(),
        "owner": info.owner,
        "members": info.members.iter().map(|m| json!({
            "username": m.username,
            "nick_name": m.nick_name,
            "remark": m.remark,
            "display_name": m.display_name,
        })).collect::<Vec<_>>(),
    })))
}

fn api_unread(state: &Arc<AppState>, limit: usize) -> std::result::Result<RouteOut, ApiError> {
    let mut wx = lock_wx(state);
    let list: Vec<Value> = wx
        .sessions()
        .map_err(map_anyhow)?
        .into_iter()
        .filter(|c| c.unread > 0 && !c.username.starts_with("@placeholder"))
        .take(limit)
        .map(|c| {
            json!({
                "username": c.username,
                "chat": friendly_chat_name(&c.username, c.display.clone()),
                "is_group": c.is_group,
                "unread": c.unread,
                "last_message": c.summary,
                "msg_type": c.msg_type,
                "sender": c.last_sender,
                "timestamp": c.last_ts,
                "time": fmt_short(c.last_ts),
            })
        })
        .collect();
    Ok(RouteOut::Json(
        json!({ "count": list.len(), "sessions": list }),
    ))
}

fn api_favorites(
    state: &Arc<AppState>,
    limit: usize,
    type_name: Option<&str>,
    query: Option<&str>,
) -> std::result::Result<RouteOut, ApiError> {
    let mut wx = lock_wx(state);
    let list = wx.favorites(limit, type_name, query).map_err(map_anyhow)?;
    let arr: Vec<Value> = list
        .iter()
        .map(|f| {
            json!({
                "id": f.id,
                "type": f.type_label,
                "time": fmt_time(f.time, "%Y-%m-%d %H:%M"),
                "summary": f.summary,
                "from": f.from,
                "source_chat": f.source_chat,
            })
        })
        .collect();
    Ok(RouteOut::Json(
        json!({ "count": arr.len(), "favorites": arr }),
    ))
}

fn api_contacts(
    state: &Arc<AppState>,
    query: &str,
    limit: usize,
) -> std::result::Result<RouteOut, ApiError> {
    let mut wx = lock_wx(state);
    wx.ensure_contacts().map_err(map_anyhow)?;
    let q = query.trim().to_lowercase();
    let mut rows: Vec<_> = wx
        .contacts
        .iter()
        .filter(|c| {
            q.is_empty()
                || c.username.to_lowercase().contains(&q)
                || c.nick_name.to_lowercase().contains(&q)
                || c.remark.to_lowercase().contains(&q)
                || c.alias.to_lowercase().contains(&q)
        })
        .collect();
    rows.sort_by(|a, b| {
        let da = if !a.remark.is_empty() {
            &a.remark
        } else {
            &a.nick_name
        };
        let db = if !b.remark.is_empty() {
            &b.remark
        } else {
            &b.nick_name
        };
        da.cmp(db)
    });
    rows.truncate(limit);
    let arr: Vec<Value> = rows
        .iter()
        .map(|c| {
            json!({
                "username": c.username,
                "nick_name": c.nick_name,
                "remark": c.remark,
                "alias": c.alias,
                "is_group": c.username.contains("@chatroom"),
            })
        })
        .collect();
    Ok(RouteOut::Json(Value::Array(arr)))
}

fn api_export(
    state: &Arc<AppState>,
    chat: &str,
    format: &str,
    start: &str,
    end: &str,
    limit: usize,
    media: bool,
) -> std::result::Result<RouteOut, ApiError> {
    let mut wx = lock_wx(state);
    let (display, content_opt) =
        crate::build_export_content(&mut wx, chat, format, start, end, limit, media)
            .map_err(map_anyhow)?;
    let Some((content, _count)) = content_opt else {
        return Err(ApiError::not_found("该会话没有可导出的消息"));
    };
    let fmt = format.to_lowercase();
    let (ext, ctype) = match fmt.as_str() {
        "md" | "markdown" => ("md", "text/markdown; charset=utf-8"),
        "txt" | "text" => ("txt", "text/plain; charset=utf-8"),
        "json" => ("json", "application/json; charset=utf-8"),
        "html" => ("html", "text/html; charset=utf-8"),
        other => return Err(ApiError::bad(format!("未知导出格式: {}", other))),
    };
    let safe: String = display
        .chars()
        .map(|c| {
            if "\\/:*?\"<>|\r\n\t".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let date = chrono::Local::now().format("%Y%m%d").to_string();
    let filename = format!("聊天记录_{}_{}.{}", safe, date, ext);
    Ok(RouteOut::File {
        filename,
        content_type: ctype,
        body: content.into_bytes(),
    })
}

#[allow(clippy::too_many_arguments)]
fn api_export_bundle(
    state: &Arc<AppState>,
    chats: &[String],
    format: &str,
    start: &str,
    end: &str,
    limit: usize,
    media: bool,
    kinds: &[String],
) -> std::result::Result<RouteOut, ApiError> {
    let mut wx = lock_wx(state);
    let bundle =
        crate::build_export_bundle(&mut wx, chats, format, start, end, limit, media, kinds)
            .map_err(map_anyhow)?;
    let fmt = format.to_lowercase();
    let (ext, ctype) = match fmt.as_str() {
        "md" | "markdown" => ("md", "text/markdown; charset=utf-8"),
        "txt" | "text" => ("txt", "text/plain; charset=utf-8"),
        "json" => ("json", "application/json; charset=utf-8"),
        "html" => ("html", "text/html; charset=utf-8"),
        other => return Err(ApiError::bad(format!("未知导出格式: {}", other))),
    };
    let safe: String = bundle
        .name_hint
        .chars()
        .map(|c| {
            if "\\/:*?\"<>|\r\n\t".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let date = chrono::Local::now().format("%Y%m%d").to_string();
    let filename = format!("聊天记录_{}_{}.{}", safe, date, ext);
    Ok(RouteOut::File {
        filename,
        content_type: ctype,
        body: bundle.content.into_bytes(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sponsor_config_keeps_only_safe_https_channels() {
        let raw = r##"{
            "enabled": true,
            "title": "支持 wxread",
            "summary": "全部功能免费",
            "note": "赞助自愿",
            "website_url": "http://example.com/site",
            "channels": [
                {"label": "官网", "url": "https://example.com/sponsor", "hint": "一次性"},
                {"label": "坏链", "url": "javascript:alert(1)", "hint": "x"},
                {"label": "非 HTTPS", "url": "http://example.com/pay", "hint": "x"},
                {"label": "", "url": "https://example.com/empty", "hint": "x"}
            ]
        }"##;
        let cfg = sanitized_sponsor_config(raw);
        assert_eq!(cfg["enabled"], true);
        assert_eq!(cfg["website_url"], "");
        let channels = cfg["channels"].as_array().unwrap();
        assert_eq!(channels.len(), 1);
        assert_eq!(channels[0]["label"], "官网");
        assert_eq!(channels[0]["url"], "https://example.com/sponsor");
    }

    #[test]
    fn embedded_sponsor_config_is_valid_json() {
        let cfg = sanitized_sponsor_config(SPONSOR_JSON);
        assert!(cfg.get("enabled").and_then(|v| v.as_bool()).is_some());
        assert!(cfg.get("channels").and_then(|v| v.as_array()).is_some());
    }
}
