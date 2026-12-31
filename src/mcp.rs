//! 本地 MCP（Model Context Protocol）stdio 服务：向 AI Agent 暴露只读工具。
//!
//! 协议：换行分隔的 JSON-RPC 2.0（MCP stdio transport）。
//! 约束：不监听端口、不联网、不写微信原始数据库；所有工具调用复用 wxread 自身的只读命令。

use std::io::{self, BufRead, Write};
use std::process::Command;
use std::time::UNIX_EPOCH;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};

use crate::config;

const PROTOCOL_FALLBACK: &str = "2024-11-05";

pub fn serve(db_dir: Option<String>) -> Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(e) => {
                eprintln!("wxread mcp: 读取 stdin 失败: {}", e);
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                write_msg(
                    &mut out,
                    &json!({"jsonrpc":"2.0","id":Value::Null,"error":{"code":-32700,"message":format!("Parse error: {}", e)}}),
                )?;
                continue;
            }
        };
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or(Value::Null);

        // 通知（无 id）不需要响应
        if id.is_none() {
            if method == "exit" {
                break;
            }
            continue;
        }
        let id = id.unwrap();

        let resp: std::result::Result<Value, (i64, String)> = match method {
            "initialize" => Ok(initialize_result(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": tool_defs()})),
            "tools/call" => Ok(handle_tool_call(&params, db_dir.as_deref())),
            "resources/list" => Ok(json!({"resources": []})),
            "prompts/list" => Ok(json!({"prompts": []})),
            other => Err((-32601, format!("Method not found: {}", other))),
        };

        let msg = match resp {
            Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
            Err((code, message)) => {
                json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
            }
        };
        write_msg(&mut out, &msg)?;
    }
    Ok(())
}

fn write_msg(out: &mut impl Write, msg: &Value) -> Result<()> {
    let text = serde_json::to_string(msg)?;
    out.write_all(text.as_bytes())?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

fn initialize_result(params: &Value) -> Value {
    let pv = params
        .get("protocolVersion")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(PROTOCOL_FALLBACK);
    json!({
        "protocolVersion": pv,
        "capabilities": {
            "tools": {"listChanged": false}
        },
        "serverInfo": {
            "name": "wxread",
            "version": env!("CARGO_PKG_VERSION")
        },
        "instructions": "wxread 本地只读微信聊天记录服务。所有数据来自本机，不联网、不修改微信原始数据库、不发送消息。先用 list_sessions 或 search_messages 定位会话，再用 get_history 读取；大结果用 limit/offset 分页。只处理用户本人有权访问的数据。"
    })
}

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

fn p_limit(default: usize, max: usize, desc: &str) -> Value {
    json!({"type": "integer", "minimum": 1, "maximum": max, "default": default, "description": desc})
}
fn p_str(desc: &str) -> Value {
    json!({"type": "string", "description": desc})
}
fn p_bool(desc: &str) -> Value {
    json!({"type": "boolean", "description": desc})
}
fn p_time_range() -> (Value, Value) {
    (
        json!({"type": "string", "description": "起始时间 YYYY-MM-DD [HH:MM[:SS]]，可留空"}),
        json!({"type": "string", "description": "结束时间 YYYY-MM-DD [HH:MM[:SS]]，可留空"}),
    )
}
fn msg_type_prop() -> Value {
    json!({"type": "string", "enum": ["text","image","voice","video","sticker","location","link","file","call","system"], "description": "消息类型过滤，可留空"})
}

fn tool_defs() -> Vec<Value> {
    let (start, end) = p_time_range();
    let p_end = end.clone();
    vec![
        json!({
            "name": "status",
            "description": "查看 wxread 版本、当前微信账号、是否已初始化密钥。无副作用。",
            "inputSchema": schema(json!({}), &[])
        }),
        json!({
            "name": "list_accounts",
            "description": "列出本机检测到的微信账号目录（只读），返回账号、路径、密钥是否就绪。",
            "inputSchema": schema(json!({}), &[])
        }),
        json!({
            "name": "list_sessions",
            "description": "最近会话列表（JSON），含会话名、wxid、未读数和最后一条消息摘要。",
            "inputSchema": schema(json!({
                "limit": p_limit(20, 100, "返回会话数量上限"),
                "all": p_bool("是否包含折叠占位等内部会话，默认 false")
            }), &[])
        }),
        json!({
            "name": "search_messages",
            "description": "全文搜索聊天记录（JSON），只读。结果包含会话、发送者、时间、摘要/匹配内容。",
            "inputSchema": schema(json!({
                "keyword": json!({"type": "string", "minLength": 1, "description": "搜索关键词"}),
                "chat": p_str("可选：限定在某个联系人或群（备注/昵称/wxid/群 id）"),
                "limit": p_limit(20, 100, "返回条数上限"),
                "start": start.clone(),
                "end": p_end.clone(),
                "type": msg_type_prop()
            }), &["keyword"])
        }),
        json!({
            "name": "get_history",
            "description": "读取指定聊天的消息记录（JSON，按时间倒序分页），只读。",
            "inputSchema": schema(json!({
                "chat": p_str("联系人或群：备注/昵称/wxid/群 id"),
                "limit": p_limit(30, 200, "单页条数上限"),
                "offset": json!({"type": "integer", "minimum": 0, "maximum": 5000, "default": 0, "description": "分页偏移"}),
                "start": start.clone(),
                "end": p_end.clone(),
                "type": msg_type_prop(),
                "media": p_bool("是否解析图片/文件/视频/语音的本地路径，默认 false")
            }), &["chat"])
        }),
        json!({
            "name": "get_stats",
            "description": "聊天统计（JSON）：消息数、字数、按发送者/日期分布等，只读。",
            "inputSchema": schema(json!({
                "chat": p_str("联系人或群：备注/昵称/wxid/群 id"),
                "start": start.clone(),
                "end": p_end.clone()
            }), &["chat"])
        }),
        json!({
            "name": "list_members",
            "description": "群成员列表（JSON），只读。",
            "inputSchema": schema(json!({
                "group": p_str("群名称或群 id")
            }), &["group"])
        }),
        json!({
            "name": "list_unread",
            "description": "未读会话列表（JSON），只读。",
            "inputSchema": schema(json!({
                "limit": p_limit(50, 200, "返回会话数量上限")
            }), &[])
        }),
        json!({
            "name": "list_favorites",
            "description": "微信收藏列表（JSON），只读。",
            "inputSchema": schema(json!({
                "limit": p_limit(20, 100, "返回条数上限"),
                "type": json!({"type": "string", "enum": ["text","image","article","card","video"], "description": "收藏类型过滤，可留空"}),
                "query": p_str("关键词搜索收藏内容，可留空")
            }), &[])
        }),
        json!({
            "name": "list_contacts",
            "description": "联系人列表（JSON），可按备注/昵称/微信号搜索，只读。",
            "inputSchema": schema(json!({
                "query": p_str("关键词，可留空"),
                "limit": p_limit(100, 500, "返回条数上限")
            }), &[])
        }),
        json!({
            "name": "export_chat",
            "description": "导出指定聊天记录（md/txt/json/html）。不传 output 时直接返回导出内容；传 output 时写入本机文件并返回路径。单次最多 5000 条。",
            "inputSchema": schema(json!({
                "chat": p_str("联系人或群：备注/昵称/wxid/群 id"),
                "format": json!({"type": "string", "enum": ["md","txt","json","html"], "default": "md", "description": "导出格式"}),
                "limit": p_limit(200, 5000, "导出条数上限"),
                "start": start.clone(),
                "end": p_end.clone(),
                "output": p_str("可选：本机输出文件路径；不传则返回导出内容"),
                "media": p_bool("是否解析附件本地路径，默认 false")
            }), &["chat"])
        }),
        json!({
            "name": "create_snapshot",
            "description": "生成独立快照目录（明文数据库副本，可选复制附件），生成后可脱离原微信数据用 --db-dir 打开。只读取原库，不修改原库。",
            "inputSchema": schema(json!({
                "output": p_str("可选：输出目录；默认 ~/.wxread/snapshots/wxread_snapshot_时间戳"),
                "with_media": p_bool("是否同时复制图片/语音/视频/文件等附件，体积较大，默认 false")
            }), &[])
        }),
    ]
}

fn handle_tool_call(params: &Value, db_dir: Option<&str>) -> Value {
    let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !args.is_object() {
        return tool_error("arguments 必须是对象");
    }
    let res: Result<String> = match name {
        "status" => native_status(db_dir),
        "list_accounts" => native_accounts(db_dir),
        "list_sessions" => (|| {
            let mut a = vec![
                "sessions".to_string(),
                "--json".to_string(),
                "--limit".to_string(),
                arg_usize(&args, "limit", 20, 1, 100)?.to_string(),
            ];
            if arg_bool(&args, "all", false)? {
                a.push("--all".to_string());
            }
            run_json_cli(db_dir, &a)
        })(),
        "search_messages" => (|| {
            let keyword = arg_required_str(&args, "keyword")?;
            let mut a = vec!["search".to_string(), keyword];
            if let Some(chat) = arg_opt_str(&args, "chat")? {
                a.push("--chat".to_string());
                a.push(chat);
            }
            a.push("--limit".to_string());
            a.push(arg_usize(&args, "limit", 20, 1, 100)?.to_string());
            push_range(&mut a, &args)?;
            if let Some(t) = arg_msg_type(&args)? {
                a.push("--type".to_string());
                a.push(t);
            }
            a.push("--json".to_string());
            run_json_cli(db_dir, &a)
        })(),
        "get_history" => (|| {
            let chat = arg_required_str(&args, "chat")?;
            let mut a = vec!["history".to_string(), chat];
            a.push("--limit".to_string());
            a.push(arg_usize(&args, "limit", 30, 1, 200)?.to_string());
            a.push("--offset".to_string());
            a.push(arg_usize(&args, "offset", 0, 0, 5000)?.to_string());
            push_range(&mut a, &args)?;
            if let Some(t) = arg_msg_type(&args)? {
                a.push("--type".to_string());
                a.push(t);
            }
            if arg_bool(&args, "media", false)? {
                a.push("--media".to_string());
            }
            a.push("--json".to_string());
            run_json_cli(db_dir, &a)
        })(),
        "get_stats" => (|| {
            let chat = arg_required_str(&args, "chat")?;
            let mut a = vec!["stats".to_string(), chat];
            push_range(&mut a, &args)?;
            a.push("--json".to_string());
            run_json_cli(db_dir, &a)
        })(),
        "list_members" => (|| {
            let group = arg_required_str(&args, "group")?;
            let a = vec!["members".to_string(), group, "--json".to_string()];
            run_json_cli(db_dir, &a)
        })(),
        "list_unread" => (|| {
            let a = vec![
                "unread".to_string(),
                "--json".to_string(),
                "--limit".to_string(),
                arg_usize(&args, "limit", 50, 1, 200)?.to_string(),
            ];
            run_json_cli(db_dir, &a)
        })(),
        "list_favorites" => (|| {
            let mut a = vec!["favorites".to_string(), "--json".to_string()];
            a.push("--limit".to_string());
            a.push(arg_usize(&args, "limit", 20, 1, 100)?.to_string());
            if let Some(t) = arg_enum(
                &args,
                "type",
                &["text", "image", "article", "card", "video"],
            )? {
                a.push("--type".to_string());
                a.push(t);
            }
            if let Some(q) = arg_opt_str(&args, "query")? {
                a.push("--query".to_string());
                a.push(q);
            }
            run_json_cli(db_dir, &a)
        })(),
        "list_contacts" => (|| {
            let mut a = vec!["contacts".to_string(), "--json".to_string()];
            a.push("--limit".to_string());
            a.push(arg_usize(&args, "limit", 100, 1, 500)?.to_string());
            if let Some(q) = arg_opt_str(&args, "query")? {
                a.push("--query".to_string());
                a.push(q);
            }
            run_json_cli(db_dir, &a)
        })(),
        "export_chat" => (|| {
            let chat = arg_required_str(&args, "chat")?;
            let format = arg_enum(&args, "format", &["md", "txt", "json", "html"])?
                .unwrap_or_else(|| "md".to_string());
            let mut a = vec!["export".to_string(), chat, "--format".to_string(), format];
            a.push("--limit".to_string());
            a.push(arg_usize(&args, "limit", 200, 1, 5000)?.to_string());
            push_range(&mut a, &args)?;
            if arg_bool(&args, "media", false)? {
                a.push("--media".to_string());
            }
            if let Some(out) = arg_opt_str(&args, "output")? {
                a.push("--output".to_string());
                a.push(out);
            }
            let s = run_cli(db_dir, &a)?;
            Ok(s.trim().to_string())
        })(),
        "create_snapshot" => (|| {
            let mut a = vec!["snapshot".to_string()];
            if let Some(out) = arg_opt_str(&args, "output")? {
                a.push("--output".to_string());
                a.push(out);
            }
            if arg_bool(&args, "with_media", false)? {
                a.push("--with-media".to_string());
            }
            let s = run_cli(db_dir, &a)?;
            Ok(s.trim().to_string())
        })(),
        other => Err(anyhow!("未知工具: {}", other)),
    };
    match res {
        Ok(text) => json!({
            "content": [{"type": "text", "text": text}],
            "isError": false
        }),
        Err(e) => tool_error(&format!("{:#}", e)),
    }
}

fn tool_error(text: &str) -> Value {
    json!({
        "content": [{"type": "text", "text": text}],
        "isError": true
    })
}

fn arg_usize(args: &Value, key: &str, default: usize, min: usize, max: usize) -> Result<usize> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| anyhow!("参数 {} 必须是非负整数", key))?
                as usize;
            Ok(n.clamp(min, max))
        }
    }
}

fn arg_bool(args: &Value, key: &str, default: bool) -> Result<bool> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| anyhow!("参数 {} 必须是布尔值", key)),
    }
}

fn arg_opt_str(args: &Value, key: &str) -> Result<Option<String>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let s = v
                .as_str()
                .ok_or_else(|| anyhow!("参数 {} 必须是字符串", key))?
                .trim()
                .to_string();
            if s.is_empty() {
                Ok(None)
            } else {
                Ok(Some(s))
            }
        }
    }
}

fn arg_required_str(args: &Value, key: &str) -> Result<String> {
    arg_opt_str(args, key)?.ok_or_else(|| anyhow!("缺少必填参数 {}", key))
}

fn arg_enum(args: &Value, key: &str, allowed: &[&str]) -> Result<Option<String>> {
    match arg_opt_str(args, key)? {
        None => Ok(None),
        Some(v) => {
            let lv = v.to_lowercase();
            if allowed.contains(&lv.as_str()) {
                Ok(Some(lv))
            } else {
                bail!("参数 {} 不支持 {}，可选值: {}", key, v, allowed.join("/"))
            }
        }
    }
}

fn arg_msg_type(args: &Value) -> Result<Option<String>> {
    arg_enum(
        args,
        "type",
        &[
            "text", "image", "voice", "video", "sticker", "location", "link", "file", "call",
            "system",
        ],
    )
}

fn push_range(a: &mut Vec<String>, args: &Value) -> Result<()> {
    if let Some(start) = arg_opt_str(args, "start")? {
        a.push("--start".to_string());
        a.push(start);
    }
    if let Some(end) = arg_opt_str(args, "end")? {
        a.push("--end".to_string());
        a.push(end);
    }
    Ok(())
}

fn native_status(db_dir: Option<&str>) -> Result<String> {
    let v = match config::load(db_dir) {
        Ok(cfg) => {
            let keys = crate::keys::load_keys_for(&cfg.keys_file, &cfg.state_dir.join("keys.json"));
            let keys_ready = !keys.is_empty() || crate::cache::dir_is_plaintext(&cfg.db_dir);
            let account = cfg
                .db_dir
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            json!({
                "version": env!("CARGO_PKG_VERSION"),
                "initialized": true,
                "db_dir": cfg.db_dir.to_string_lossy(),
                "account": account,
                "keys_ready": keys_ready,
                "state_dir": config::state_dir().to_string_lossy(),
                "network_access": false,
                "write_to_wechat_data": false,
                "tools": tool_names()
            })
        }
        Err(e) => json!({
            "version": env!("CARGO_PKG_VERSION"),
            "initialized": false,
            "error": format!("{:#}", e),
            "state_dir": config::state_dir().to_string_lossy(),
            "network_access": false,
            "write_to_wechat_data": false,
            "tools": tool_names()
        }),
    };
    Ok(serde_json::to_string(&v)?)
}

fn tool_names() -> Vec<&'static str> {
    vec![
        "status",
        "list_accounts",
        "list_sessions",
        "search_messages",
        "get_history",
        "get_stats",
        "list_members",
        "list_unread",
        "list_favorites",
        "list_contacts",
        "export_chat",
        "create_snapshot",
    ]
}

fn native_accounts(db_dir: Option<&str>) -> Result<String> {
    let cur = config::load(db_dir)
        .map(|c| c.db_dir.to_string_lossy().to_string())
        .unwrap_or_else(|_| db_dir.unwrap_or("").to_string());
    let cur_norm = cur.replace('/', "\\").to_lowercase();
    let mut items: Vec<(bool, Value)> = Vec::new();
    for dir in config::scan_db_dirs() {
        let Ok(cfg) = config::load_for_dir(&dir) else {
            continue;
        };
        let ks = crate::keys::load_keys_for(&cfg.keys_file, &cfg.state_dir.join("keys.json"));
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
        let is_current = !cur_norm.is_empty() && path.replace('/', "\\").to_lowercase() == cur_norm;
        items.push((
            is_current,
            json!({
                "account": account,
                "path": path,
                "keys_ready": keys_ready,
                "current": is_current,
                "last_active": if ts > 0 { crate::timeutil::fmt_time(ts, "%Y-%m-%d %H:%M") } else { String::new() },
            }),
        ));
    }
    items.sort_by_key(|(is_cur, _)| if *is_cur { 0 } else { 1 });
    let accounts: Vec<Value> = items.into_iter().map(|(_, v)| v).collect();
    let v = json!({"current": cur, "accounts": accounts});
    Ok(serde_json::to_string(&v)?)
}

fn run_cli(db_dir: Option<&str>, args: &[String]) -> Result<String> {
    let exe = std::env::current_exe().context("无法定位 wxread 可执行文件")?;
    let mut cmd = Command::new(exe);
    if let Some(d) = db_dir {
        cmd.arg("--db-dir").arg(d);
    }
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let out = cmd.output().context("启动 wxread 子命令失败")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if err.is_empty() {
            bail!("wxread 子命令失败（退出码 {:?}）", out.status.code());
        }
        bail!("{}", err);
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn run_json_cli(db_dir: Option<&str>, args: &[String]) -> Result<String> {
    let s = run_cli(db_dir, args)?;
    let t = s.trim();
    if t.is_empty() {
        bail!("wxread 未返回数据");
    }
    let v: Value = serde_json::from_str(t).context("wxread 返回的不是有效 JSON")?;
    Ok(serde_json::to_string(&v)?)
}
