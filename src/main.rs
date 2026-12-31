//! wxread —— 本地微信聊天记录阅读器（离线解密，不联网、不登录）

mod cache;
mod config;
mod crypto;
mod format;
mod hexutil;
mod html_export;
mod imagekey;
mod keys;
#[cfg(windows)]
mod keyscan;
mod mcp;
mod media;
mod snapshot;
mod timeutil;
mod tui;
mod webui;
mod wechat;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use serde_json::{json, Value};

use crate::cache::DbCache;
use crate::timeutil::{fmt_minute, fmt_short, fmt_time, parse_range};
use crate::wechat::{Message, WeChat};

#[derive(Parser)]
#[command(
    name = "wxread",
    version,
    about = "本地微信聊天记录阅读器：离线解密，图形界面 + 命令行（不联网、不登录）"
)]
struct Cli {
    /// 微信 db_storage 目录（默认自动探测或读取已有配置）
    #[arg(long, global = true)]
    db_dir: Option<String>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// 初始化：探测微信数据目录、收集/提取数据库密钥
    Init {
        /// 强制重新提取密钥（忽略已保存的 keys.json）
        #[arg(long)]
        force: bool,
        /// 从 wechat-cli 的 all_keys.json 导入密钥
        #[arg(long)]
        from_wechat_cli: bool,
    },
    /// 最近会话列表
    Sessions {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// 包含折叠占位等内部会话
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// 查看指定聊天的消息记录
    History {
        /// 联系人备注/昵称/wxid/群 id
        chat: String,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// 起始时间 YYYY-MM-DD [HH:MM[:SS]]
        #[arg(long, default_value = "")]
        start: String,
        /// 结束时间 YYYY-MM-DD [HH:MM[:SS]]
        #[arg(long, default_value = "")]
        end: String,
        /// 类型过滤：text/image/voice/video/sticker/location/link/file/call/system（link 为基础类型 49 全部应用消息，file 仅文件）
        #[arg(long = "type")]
        msg_type: Option<String>,
        /// 解析图片/文件/视频/语音的本地路径
        #[arg(long)]
        media: bool,
        #[arg(long)]
        json: bool,
    },
    /// 全文搜索所有聊天（或指定聊天）
    Search {
        keyword: String,
        #[arg(long)]
        chat: Option<String>,
        #[arg(long, default_value_t = 30)]
        limit: usize,
        #[arg(long, default_value = "")]
        start: String,
        #[arg(long, default_value = "")]
        end: String,
        #[arg(long = "type")]
        msg_type: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// 联系人列表
    Contacts {
        #[arg(long, default_value = "")]
        query: String,
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// 聊天统计
    Stats {
        chat: String,
        #[arg(long, default_value = "")]
        start: String,
        #[arg(long, default_value = "")]
        end: String,
        #[arg(long)]
        json: bool,
    },
    /// 导出聊天记录（markdown / txt / json / html）
    Export {
        chat: String,
        #[arg(long, default_value = "md")]
        format: String,
        #[arg(long, short)]
        output: Option<String>,
        #[arg(long, default_value = "")]
        start: String,
        #[arg(long, default_value = "")]
        end: String,
        #[arg(long, default_value_t = 500)]
        limit: usize,
        #[arg(long)]
        media: bool,
    },
    /// 群成员列表
    Members {
        group: String,
        #[arg(long)]
        json: bool,
    },
    /// 未读会话
    Unread {
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// 自上次调用以来的新消息（首次返回未读会话并记录状态）
    NewMessages {
        #[arg(long)]
        json: bool,
    },
    /// 微信收藏
    Favorites {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// 类型过滤：text/image/article/card/video
        #[arg(long = "type")]
        fav_type: Option<String>,
        /// 关键词搜索收藏内容
        #[arg(long)]
        query: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// 打开图形界面（默认；双击 exe 等价于本命令）
    Gui {
        /// 只启动本地服务，不自动打开窗口（测试/调试用）
        #[arg(long)]
        no_open: bool,
        /// 指定本机端口（默认随机）
        #[arg(long, default_value_t = 0)]
        port: u16,
    },
    /// 终端交互式阅读（会话列表 + 消息流 + 搜索定位）
    Tui,
    /// 清空解密缓存（下次访问重新解密）
    ClearCache,
    /// 探测并保存图片密钥（用于图片/表情解密预览）
    ImageKey {
        /// 手动指定微信配置数字（kvcomm 文件名 key_<数字>_*.statistic 中的数字）
        #[arg(long)]
        code: Option<u32>,
    },
    /// 解密单个图片 .dat 文件
    Media {
        /// .dat 文件路径
        dat: String,
        /// 输出文件路径（默认输出到同目录，扩展名按解密出的图片格式）
        #[arg(long, short)]
        output: Option<String>,
        /// 手动指定微信配置数字
        #[arg(long)]
        code: Option<u32>,
    },
    /// 生成独立快照归档（明文数据库 + 可选附件目录），可脱离原微信数据离线阅读
    Snapshot {
        /// 输出目录（默认 ~/.wxread/snapshots/wxread_snapshot_时间戳）
        #[arg(long, short)]
        output: Option<String>,
        /// 同时复制 msg 附件目录（图片/语音/视频/文件，体积较大）
        #[arg(long)]
        with_media: bool,
    },
    /// 启动 MCP (Model Context Protocol) stdio 服务，向 AI Agent 提供只读工具
    Mcp,
}

fn main() {
    let no_args = std::env::args().len() <= 1;
    let cli = Cli::parse();
    let code = match run(cli) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("错误: {:#}", e);
            // 双击 exe 启动且失败时停住，避免控制台窗口一闪而过看不到原因
            if no_args && std::io::stdin().is_terminal() {
                eprintln!("\n按回车键退出...");
                let mut s = String::new();
                let _ = std::io::stdin().read_line(&mut s);
            }
            1
        }
    };
    std::process::exit(code);
}

fn run(cli: Cli) -> Result<()> {
    let db_dir_arg = cli.db_dir.as_deref();
    let Some(cmd) = cli.cmd else {
        // 无子命令（例如双击 exe）：默认打开图形界面，成功启动后隐藏控制台窗口
        return webui::launch(db_dir_arg, false, 0, true);
    };
    match cmd {
        Cmd::Gui { no_open, port } => webui::launch(db_dir_arg, no_open, port, false),
        Cmd::Init {
            force,
            from_wechat_cli,
        } => run_init(db_dir_arg, force, from_wechat_cli),
        Cmd::ClearCache => {
            let cache_dir = config::state_dir().join("cache");
            cache::cache_clear(&cache_dir);
            println!("已清空解密缓存: {}", cache_dir.display());
            Ok(())
        }
        Cmd::Tui => {
            let wx = open_wechat(db_dir_arg)?;
            tui::run_tui(wx)
        }
        Cmd::Sessions {
            limit,
            all,
            json: as_json,
        } => cmd_sessions(db_dir_arg, limit, all, as_json),
        Cmd::History {
            chat,
            limit,
            offset,
            start,
            end,
            msg_type,
            media,
            json: as_json,
        } => cmd_history(
            db_dir_arg, &chat, limit, offset, &start, &end, msg_type, media, as_json,
        ),
        Cmd::Search {
            keyword,
            chat,
            limit,
            start,
            end,
            msg_type,
            json: as_json,
        } => cmd_search(
            db_dir_arg, &keyword, chat, limit, &start, &end, msg_type, as_json,
        ),
        Cmd::Contacts {
            query,
            limit,
            json: as_json,
        } => cmd_contacts(db_dir_arg, &query, limit, as_json),
        Cmd::Stats {
            chat,
            start,
            end,
            json: as_json,
        } => cmd_stats(db_dir_arg, &chat, &start, &end, as_json),
        Cmd::Export {
            chat,
            format,
            output,
            start,
            end,
            limit,
            media,
        } => cmd_export(
            db_dir_arg, &chat, &format, output, &start, &end, limit, media,
        ),
        Cmd::Members {
            group,
            json: as_json,
        } => cmd_members(db_dir_arg, &group, as_json),
        Cmd::Unread {
            limit,
            json: as_json,
        } => cmd_unread(db_dir_arg, limit, as_json),
        Cmd::NewMessages { json: as_json } => cmd_new_messages(db_dir_arg, as_json),
        Cmd::Favorites {
            limit,
            fav_type,
            query,
            json: as_json,
        } => cmd_favorites(
            db_dir_arg,
            limit,
            fav_type.as_deref(),
            query.as_deref(),
            as_json,
        ),
        Cmd::ImageKey { code } => cmd_image_key(db_dir_arg, code),
        Cmd::Media { dat, output, code } => cmd_media(db_dir_arg, &dat, output.as_deref(), code),
        Cmd::Snapshot { output, with_media } => {
            cmd_snapshot(db_dir_arg, output.as_deref(), with_media)
        }
        Cmd::Mcp => mcp::serve(db_dir_arg.map(|s| s.to_string())),
    }
}

fn open_wechat(db_dir_arg: Option<&str>) -> Result<WeChat> {
    let cfg = config::load(db_dir_arg)?;
    let keys = keys::load_keys_for(&cfg.keys_file, &cfg.state_dir.join("keys.json"));
    if keys.is_empty() && !cache::dir_is_plaintext(&cfg.db_dir) {
        bail!("尚未初始化密钥。请先运行: wxread init");
    }
    let cache = DbCache::new(&cfg.db_dir, &cfg.cache_dir, keys);
    Ok(WeChat::new(cache))
}

fn cmd_image_key(db_dir: Option<&str>, code: Option<u32>) -> Result<()> {
    let cfg = config::load(db_dir)?;
    match imagekey::detect_and_save(&cfg.db_dir, code) {
        Ok(k) => {
            println!(
                "[✓] 图片密钥已提取并保存（账号目录: {}，验证通过）",
                k.account
            );
            println!(
                "    密钥缓存: {}",
                config::state_dir().join("image_keys.json").display()
            );
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn cmd_media(
    db_dir: Option<&str>,
    dat: &str,
    output: Option<&str>,
    code: Option<u32>,
) -> Result<()> {
    let cfg = config::load(db_dir)?;
    let key = match code {
        Some(c) => imagekey::detect_and_save(&cfg.db_dir, Some(c))?,
        None => imagekey::ensure_image_key(&cfg.db_dir)?,
    };
    let src = Path::new(dat);
    let (bytes, ext) = media::decrypt_dat_file(src, &key)?;
    let out = match output {
        Some(o) => PathBuf::from(o),
        None => src.with_extension(&ext),
    };
    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(&out, &bytes)?;
    println!(
        "[✓] 已解密为 {}（{} 字节）: {}",
        ext.to_uppercase(),
        bytes.len(),
        out.display()
    );
    Ok(())
}

fn cmd_snapshot(db_dir: Option<&str>, output: Option<&str>, with_media: bool) -> Result<()> {
    let mut wx = open_wechat(db_dir)?;
    let info = snapshot::create_snapshot(&mut wx, with_media, output)?;
    println!("[✓] 快照已生成: {}", info.path);
    println!(
        "    数据库 {} 个；附件 {} 个（{} 字节）；图片密钥: {}",
        info.db_files,
        info.media_files,
        info.media_bytes,
        if info.has_image_key {
            "已包含"
        } else {
            "无（图片预览不可用，聊天记录不受影响）"
        }
    );
    println!(
        "    打开方式: wxread --db-dir \"{}\\db_storage\" sessions",
        info.path
    );
    println!(
        "              wxread --db-dir \"{}\\db_storage\" gui",
        info.path
    );
    Ok(())
}

// -------------------- init --------------------

fn run_init(db_dir_arg: Option<&str>, force: bool, from_wechat_cli: bool) -> Result<()> {
    let db_dir: PathBuf = if let Some(d) = db_dir_arg {
        let p = PathBuf::from(d.trim().trim_matches('"'));
        // 与 config::load 一致：允许传入包含 db_storage 的账号/快照根目录
        if !p.join("message").is_dir() && p.join("db_storage").join("message").is_dir() {
            p.join("db_storage")
        } else {
            p
        }
    } else if let Some(p) = config::wechat_cli_db_dir() {
        p
    } else if let Some(p) = config::auto_detect_db_dir() {
        p
    } else {
        bail!("未能自动探测到微信数据目录（db_storage）。请用 --db-dir 指定，例如:\n  wxread init --db-dir D:\\WeChatData\\<账号>\\db_storage");
    };
    if !db_dir.is_dir() {
        bail!("数据目录不存在: {}", db_dir.display());
    }
    config::save_db_dir(&db_dir)?;
    println!("[+] 微信数据目录: {}", db_dir.display());

    let db_files = keys::collect_db_files(&db_dir)?;
    if db_files.is_empty() {
        bail!("目录下没有找到 .db 数据库文件: {}", db_dir.display());
    }
    println!("[+] 发现 {} 个数据库文件", db_files.len());

    let cfg = config::load(Some(&db_dir.to_string_lossy()))?;
    let keys_file = cfg.keys_file.clone();
    let mut keystore = if force {
        HashMap::new()
    } else {
        keys::load_keys_for(&keys_file, &cfg.state_dir.join("keys.json"))
    };

    let show_cov = |ks: &HashMap<String, keys::KeyEntry>, label: &str| {
        let (ok, missing) = keys::validate_coverage(ks, &db_files);
        println!(
            "[·] {}: 有效密钥 {}/{}，缺失 {}",
            label,
            ok,
            db_files.len(),
            missing.len()
        );
        (ok, missing)
    };
    let (mut ok_count, mut missing) = show_cov(&keystore, "现有密钥");

    // 1) 导入 wechat-cli 的密钥（如果有；--from-wechat-cli 时即使当前覆盖完整也重新校验导入）
    if !missing.is_empty() || from_wechat_cli {
        let imported = keys::import_wechat_cli_keys();
        if !imported.is_empty() {
            let added = keys::merge_salt_keys(&mut keystore, &db_files, &imported);
            if added > 0 {
                println!("[+] 从 wechat-cli 导入 {} 个可用密钥", added);
            }
        }
        let r = show_cov(&keystore, "导入后");
        ok_count = r.0;
        missing = r.1;
    }

    // 2) 仍缺失的走内存扫描（Windows）
    if !missing.is_empty() {
        #[cfg(windows)]
        {
            println!(
                "[·] 尝试从 Weixin.exe 进程内存提取剩余 {} 个数据库的密钥...",
                missing.len()
            );
            match keyscan::scan_process_memory(&db_files, &mut |s| println!("    {}", s)) {
                Ok(mut salt_keys) => {
                    keys::cross_verify(&db_files, &mut salt_keys);
                    let added = keys::merge_salt_keys(&mut keystore, &db_files, &salt_keys);
                    println!("[+] 内存扫描新增 {} 个密钥", added);
                }
                Err(e) => {
                    println!("[!] 内存扫描失败: {:#}", e);
                    println!(
                        "    提示: 先登录并保持电脑版微信（Weixin.exe）运行，再运行 wxread init"
                    );
                }
            }
        }
        #[cfg(not(windows))]
        {
            println!("[!] 非 Windows 平台无法自动扫描进程内存，请从 wechat-cli 导入密钥或手动提供 keys.json");
        }
        let r = show_cov(&keystore, "最终覆盖");
        ok_count = r.0;
        missing = r.1;
    }

    keys::save_keys(&keys_file, &keystore)?;
    println!("[+] 密钥文件: {}", keys_file.display());

    if !missing.is_empty() {
        println!("[!] 以下数据库仍未拿到密钥（对应功能可能不可用）:");
        for db in &db_files {
            if missing.contains(&db.salt) {
                println!("    - {} (salt={})", db.rel, db.salt);
            }
        }
    }
    if ok_count == 0 {
        bail!("没有提取到任何有效密钥");
    }
    println!(
        "\n[✓] 初始化完成（{}/{} 个数据库可用）",
        ok_count,
        db_files.len()
    );
    println!("常用命令:");
    println!("  wxread tui                 # 终端交互式阅读");
    println!("  wxread sessions            # 最近会话");
    println!("  wxread history \"联系人\"    # 查看聊天记录");
    println!("  wxread search \"关键词\"     # 全局搜索");
    Ok(())
}

// -------------------- 参数小工具 --------------------

pub(crate) fn type_filter_from_name(name: &Option<String>) -> Result<Option<(u32, Option<u32>)>> {
    let Some(n) = name else { return Ok(None) };
    let f = match n.trim().to_lowercase().as_str() {
        "text" => (1, None),
        "image" => (3, None),
        "voice" => (34, None),
        "video" => (43, None),
        "sticker" => (47, None),
        "location" => (48, None),
        "link" => (49, None),
        "file" => (49, Some(6)),
        "call" => (50, None),
        "system" => (10000, None),
        other => bail!("未知消息类型: {}（可选: text/image/voice/video/sticker/location/link/file/call/system）", other),
    };
    Ok(Some(f))
}

// -------------------- sessions --------------------

fn cmd_sessions(db_dir: Option<&str>, limit: usize, all: bool, as_json: bool) -> Result<()> {
    let mut wx = open_wechat(db_dir)?;
    let chats: Vec<_> = wx
        .sessions()?
        .into_iter()
        .filter(|c| all || !c.username.starts_with("@placeholder"))
        .take(limit)
        .collect();

    if as_json {
        let arr: Vec<Value> = chats
            .iter()
            .map(|c| {
                json!({
                    "chat": c.display,
                    "username": c.username,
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
        println!("{}", serde_json::to_string_pretty(&arr)?);
        return Ok(());
    }

    let mut out = String::new();
    out.push_str(&format!("最近 {} 个会话:\n\n", chats.len()));
    for c in &chats {
        let mut line = format!("[{}] {}", fmt_short(c.last_ts), c.display);
        if c.is_group {
            line.push_str(" [群]");
        }
        if c.unread > 0 {
            line.push_str(&format!(" ({}条未读)", c.unread));
        }
        line.push_str(&format!("\n  {}: ", c.msg_type));
        if !c.last_sender.is_empty() {
            line.push_str(&format!("{}: ", c.last_sender));
        }
        let summary = c.summary.replace('\n', " ");
        line.push_str(&summary.chars().take(120).collect::<String>());
        out.push_str(&line);
        out.push_str("\n\n");
    }
    print!("{}", out);
    Ok(())
}

// -------------------- history --------------------

#[allow(clippy::too_many_arguments)]
fn cmd_history(
    db_dir: Option<&str>,
    chat: &str,
    limit: usize,
    offset: usize,
    start: &str,
    end: &str,
    msg_type: Option<String>,
    media: bool,
    as_json: bool,
) -> Result<()> {
    let mut wx = open_wechat(db_dir)?;
    let username = wx
        .resolve_username(chat)
        .ok_or_else(|| anyhow!("找不到聊天对象: {}", chat))?;
    let (start_ts, end_ts) = parse_range(start, end)?;
    let filter = type_filter_from_name(&msg_type)?;
    let display = wx.chat_display(&username);
    let is_group = username.contains("@chatroom");

    let page = wx.history(&username, limit, offset, start_ts, end_ts, filter)?;
    let mut messages = page.messages;
    if media {
        for m in &mut messages {
            if let Some(p) = wx.media_hint(&username, m) {
                m.text = format!("{} {}", m.text, p);
            }
        }
    }

    if as_json {
        let lines: Vec<String> = messages.iter().map(WeChat::format_line).collect();
        let v = json!({
            "chat": display,
            "username": username,
            "is_group": is_group,
            "count": lines.len(),
            "offset": offset,
            "limit": limit,
            "start_time": if start.is_empty() { Value::Null } else { json!(start) },
            "end_time": if end.is_empty() { Value::Null } else { json!(end) },
            "type": msg_type,
            "messages": lines,
            "has_more": page.has_more,
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }

    if messages.is_empty() {
        println!("{} 无消息记录", display);
        return Ok(());
    }
    let mut header = format!(
        "{} 的消息记录（返回 {} 条，offset={}, limit={}）",
        display,
        messages.len(),
        offset,
        limit
    );
    if is_group {
        header.push_str(" [群聊]");
    }
    if !start.is_empty() || !end.is_empty() {
        header.push_str(&format!(
            "\n时间范围: {} ~ {}",
            if start.is_empty() { "最早" } else { start },
            if end.is_empty() { "最新" } else { end }
        ));
    }
    println!("{}:\n", header);
    for m in &messages {
        println!("{}", WeChat::format_line(m));
    }
    Ok(())
}

// -------------------- search --------------------

#[allow(clippy::too_many_arguments)]
fn cmd_search(
    db_dir: Option<&str>,
    keyword: &str,
    chat: Option<String>,
    limit: usize,
    start: &str,
    end: &str,
    msg_type: Option<String>,
    as_json: bool,
) -> Result<()> {
    let mut wx = open_wechat(db_dir)?;
    let (start_ts, end_ts) = parse_range(start, end)?;
    let filter = type_filter_from_name(&msg_type)?;
    let hits = wx.search(keyword, chat.as_deref(), limit, start_ts, end_ts, filter)?;

    if as_json {
        let arr: Vec<Value> = hits
            .iter()
            .map(|h| {
                json!({
                    "chat": h.chat,
                    "username": h.username,
                    "is_group": h.is_group,
                    "sender": h.sender,
                    "kind": h.kind,
                    "message": h.snippet,
                    "timestamp": h.create_time,
                    "time": fmt_short(h.create_time),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&arr)?);
        return Ok(());
    }

    if hits.is_empty() {
        println!("未找到包含「{}」的消息", keyword);
        return Ok(());
    }
    println!("找到 {} 条包含「{}」的消息:\n", hits.len(), keyword);
    for h in &hits {
        let sender = if h.sender.is_empty() {
            String::new()
        } else {
            format!(" {}:", h.sender)
        };
        println!(
            "[{}] [{}]{} {}",
            fmt_minute(h.create_time),
            h.chat,
            sender,
            h.snippet
        );
    }
    Ok(())
}

// -------------------- contacts --------------------

fn cmd_contacts(db_dir: Option<&str>, query: &str, limit: usize, as_json: bool) -> Result<()> {
    let mut wx = open_wechat(db_dir)?;
    wx.ensure_contacts()?;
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

    if as_json {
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
        println!("{}", serde_json::to_string_pretty(&arr)?);
        return Ok(());
    }
    println!("共 {} 位（显示 {} 位）:\n", wx.contacts.len(), rows.len());
    for c in &rows {
        let display = if !c.remark.is_empty() {
            &c.remark
        } else if !c.nick_name.is_empty() {
            &c.nick_name
        } else {
            &c.username
        };
        let mut extra = String::new();
        if !c.nick_name.is_empty() && !c.remark.is_empty() {
            extra.push_str(&format!("  昵称: {}", c.nick_name));
        }
        if !c.alias.is_empty() {
            extra.push_str(&format!("  微信号: {}", c.alias));
        }
        println!("{}  ({}){}", display, c.username, extra);
    }
    Ok(())
}

// -------------------- stats --------------------

fn cmd_stats(
    db_dir: Option<&str>,
    chat: &str,
    start: &str,
    end: &str,
    as_json: bool,
) -> Result<()> {
    let mut wx = open_wechat(db_dir)?;
    let username = wx
        .resolve_username(chat)
        .ok_or_else(|| anyhow!("找不到聊天对象: {}", chat))?;
    let (start_ts, end_ts) = parse_range(start, end)?;
    let display = wx.chat_display(&username);
    let st = wx.stats(&username, start_ts, end_ts)?;

    if as_json {
        let v = json!({
            "chat": display,
            "username": username,
            "total": st.total,
            "type_breakdown": st.type_breakdown.iter().map(|(k, v)| json!({"type": k, "count": v})).collect::<Vec<_>>(),
            "top_senders": st.top_senders.iter().map(|(k, v)| json!({"name": k, "count": v})).collect::<Vec<_>>(),
            "hourly": st.hourly,
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }

    println!("{} 聊天统计（共 {} 条）", display, st.total);
    if !start.is_empty() || !end.is_empty() {
        println!(
            "时间范围: {} ~ {}",
            if start.is_empty() { "最早" } else { start },
            if end.is_empty() { "最新" } else { end }
        );
    }
    println!("\n类型分布:");
    for (k, v) in &st.type_breakdown {
        println!("  {:<8} {}", k, v);
    }
    println!("\n发送者 TOP:");
    for (i, (name, cnt)) in st.top_senders.iter().enumerate() {
        println!("  {}. {:<20} {}", i + 1, name, cnt);
    }
    println!("\n24 小时分布:");
    let max = st.hourly.iter().copied().max().unwrap_or(0).max(1);
    for h in 0..24 {
        let n = st.hourly[h];
        let bar_len = ((n as f64 / max as f64) * 30.0).round() as usize;
        println!("  {:02}时 {:>6} {}", h, n, "█".repeat(bar_len));
    }
    Ok(())
}

// -------------------- export --------------------

#[allow(clippy::too_many_arguments)]
fn cmd_export(
    db_dir: Option<&str>,
    chat: &str,
    fmt: &str,
    output: Option<String>,
    start: &str,
    end: &str,
    limit: usize,
    media: bool,
) -> Result<()> {
    let mut wx = open_wechat(db_dir)?;
    let (display, content_opt) =
        build_export_content(&mut wx, chat, fmt, start, end, limit, media)?;
    let Some((content, count)) = content_opt else {
        println!("{} 无消息记录", display);
        return Ok(());
    };
    match output {
        Some(path) => {
            let p = Path::new(&path);
            if let Some(parent) = p.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            fs::write(p, content.as_bytes()).with_context(|| format!("写入文件失败: {}", path))?;
            println!("已导出到: {}（{} 条消息）", p.display(), count);
        }
        None => {
            print!("{}", content);
            if !content.ends_with('\n') {
                println!();
            }
        }
    }
    Ok(())
}

/// 生成导出内容；返回 (会话显示名, None 表示该范围内没有消息)
pub(crate) fn build_export_content(
    wx: &mut WeChat,
    chat: &str,
    fmt: &str,
    start: &str,
    end: &str,
    limit: usize,
    media: bool,
) -> Result<(String, Option<(String, usize)>)> {
    let username = wx
        .resolve_username(chat)
        .ok_or_else(|| anyhow!("找不到聊天对象: {}", chat))?;
    let (start_ts, end_ts) = parse_range(start, end)?;
    let display = wx.chat_display(&username);
    let is_group = username.contains("@chatroom");

    let max_messages = if limit == 0 { usize::MAX / 4 } else { limit };
    let mut messages = wx.history_all(&username, start_ts, end_ts, max_messages)?;
    if media {
        for m in &mut messages {
            if let Some(p) = wx.media_hint(&username, m) {
                m.text = format!("{} {}", m.text, p);
            }
        }
    }
    if messages.is_empty() {
        return Ok((display, None));
    }

    let now = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
    let chat_type = if is_group { "群聊" } else { "私聊" };
    let time_range = format!(
        "{} ~ {}",
        if start.is_empty() { "最早" } else { start },
        if end.is_empty() { "最新" } else { end }
    );
    let fmt_lower = fmt.to_lowercase();
    let content = match fmt_lower.as_str() {
        "md" | "markdown" => {
            let mut s = format!(
                "# 聊天记录: {}\n\n**时间范围:** {}\n\n**导出时间:** {}\n\n**消息数量:** {}\n\n**类型:** {}\n\n---\n",
                display, time_range, now, messages.len(), chat_type
            );
            for m in &messages {
                s.push_str(&format!("- {}\n", WeChat::format_line(m)));
            }
            s
        }
        "txt" | "text" => {
            let mut s = format!(
                "聊天记录: {}\n类型: {}\n时间范围: {}\n导出时间: {}\n消息数量: {}\n{}\n",
                display,
                chat_type,
                time_range,
                now,
                messages.len(),
                "=".repeat(60)
            );
            for m in &messages {
                s.push_str(&WeChat::format_line(m));
                s.push('\n');
            }
            s
        }
        "json" => {
            let arr: Vec<Value> = messages
                .iter()
                .map(|m| {
                    json!({
                        "time": fmt_minute(m.create_time),
                        "timestamp": m.create_time,
                        "sender": m.sender_label,
                        "kind": m.kind,
                        "text": m.text,
                        "is_self": m.is_self,
                    })
                })
                .collect();
            serde_json::to_string_pretty(&arr)?
        }
        "html" => {
            let chats = vec![html_export::HtmlChat {
                username: username.clone(),
                display: display.clone(),
                kind: chat_type.to_string(),
                messages: messages.clone(),
            }];
            let meta = format!(
                "<b>时间范围</b> {} &nbsp;·&nbsp; <b>导出时间</b> {} &nbsp;·&nbsp; <b>消息数量</b> {} &nbsp;·&nbsp; <b>类型</b> {}",
                html_export::esc(&time_range),
                now,
                messages.len(),
                html_export::esc(chat_type)
            );
            html_export::render_html(wx, &chats, &format!("聊天记录: {}", display), &meta)
        }
        other => bail!("未知导出格式: {}（可选: md / txt / json / html）", other),
    };
    let count = messages.len();
    Ok((display, Some((content, count))))
}

pub(crate) struct ExportBundle {
    pub name_hint: String,
    pub content: String,
}

fn chat_type_label(username: &str) -> &'static str {
    if username.contains("@chatroom") {
        "群聊"
    } else if username.starts_with("gh_") || username == "brandsessionholder" {
        "公众号"
    } else {
        "私聊"
    }
}

/// 展示类型 → 微信消息库的 local_type 基础类型，用于导出时把类型过滤下推到 SQL。
/// 返回 None 的类型（如“其他”）无法用基础类型精确圈定，走全量回退。
fn kind_base_type(kind: &str) -> Option<u32> {
    match kind {
        "文本" => Some(1),
        "图片" => Some(3),
        "语音" => Some(34),
        "名片" => Some(42),
        "视频" => Some(43),
        "表情" => Some(47),
        "位置" => Some(48),
        "通话" => Some(50),
        "系统" => Some(10000),
        "撤回" => Some(10002),
        "链接" | "文件" | "引用" | "小程序" | "视频号" | "聊天记录" | "链接/文件" => {
            Some(49)
        }
        _ => None,
    }
}

fn export_message_json(m: &Message) -> Value {
    json!({
        "time": fmt_minute(m.create_time),
        "timestamp": m.create_time,
        "sender": m.sender_label,
        "kind": m.kind,
        "text": m.text,
        "is_self": m.is_self,
    })
}

/// 多会话 + 多消息类型导出（GUI 使用）；返回文件名提示、正文与统计
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_export_bundle(
    wx: &mut WeChat,
    chats: &[String],
    fmt: &str,
    start: &str,
    end: &str,
    raw_limit: usize,
    media: bool,
    kinds: &[String],
) -> Result<ExportBundle> {
    let fmt_lower = fmt.to_lowercase();
    if !matches!(
        fmt_lower.as_str(),
        "md" | "markdown" | "txt" | "text" | "json" | "html"
    ) {
        bail!("未知导出格式: {}（可选: md / txt / json / html）", fmt);
    }
    if chats.is_empty() {
        bail!("请至少选择一个要导出的会话");
    }
    let (start_ts, end_ts) = parse_range(start, end)?;
    let allowed: Option<HashSet<String>> = if kinds.is_empty() {
        None
    } else {
        Some(
            kinds
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
        )
    };
    if matches!(&allowed, Some(s) if s.is_empty()) {
        bail!("请至少选择一种消息类型");
    }
    let limit = if raw_limit == 0 {
        usize::MAX / 4
    } else {
        raw_limit
    };

    let mut seen: HashSet<String> = HashSet::new();
    let mut entries: Vec<(String, String, &'static str, Vec<Message>)> = Vec::new();
    for raw in chats {
        let Some(username) = wx.resolve_username(raw) else {
            bail!("找不到聊天对象: {}", raw);
        };
        if !seen.insert(username.clone()) {
            continue;
        }
        let display = if username == "brandsessionholder" {
            "服务号".to_string()
        } else {
            wx.chat_display(&username)
        };
        let chat_kind = chat_type_label(&username);
        let mut messages = if let Some(set) = &allowed {
            // 尽量把类型过滤下推到 SQL：只解码命中类型的消息，避免多选大量群聊时逐条解析全量历史
            let mut bases: Vec<u32> = Vec::new();
            let mut pushable = true;
            for k in set {
                match kind_base_type(k) {
                    Some(b) => {
                        if !bases.contains(&b) {
                            bases.push(b);
                        }
                    }
                    None => {
                        pushable = false;
                        break;
                    }
                }
            }
            if pushable {
                let mut acc: Vec<Message> = Vec::new();
                for base in bases {
                    // base=49 是应用消息混合类型（链接/文件/引用/小程序/视频号/聊天记录），
                    // 仅按基础类型截断会误伤更早的精确类型，需取全量后再按 kind 精确过滤。
                    let per_base = if raw_limit == 0 || base == 49 {
                        usize::MAX / 4
                    } else {
                        limit
                    };
                    let page =
                        wx.history(&username, per_base, 0, start_ts, end_ts, Some((base, None)))?;
                    acc.extend(page.messages);
                }
                acc.retain(|m| set.contains(&m.kind));
                acc.sort_by_key(|a| (a.create_time, a.local_id));
                if acc.len() > limit {
                    acc = acc.split_off(acc.len() - limit);
                }
                acc
            } else {
                // 含“其他”等无法按基础类型圈定的类型：取范围内全量后再精确过滤
                let mut all = wx.history_all(&username, start_ts, end_ts, usize::MAX / 4)?;
                all.retain(|m| set.contains(&m.kind));
                if all.len() > limit {
                    all = all.split_off(all.len() - limit);
                }
                all
            }
        } else {
            wx.history_all(&username, start_ts, end_ts, limit)?
        };
        if media {
            for m in &mut messages {
                if let Some(p) = wx.media_hint(&username, m) {
                    m.text = format!("{} {}", m.text, p);
                }
            }
        }
        if !messages.is_empty() {
            entries.push((display, username, chat_kind, messages));
        }
    }
    if entries.is_empty() {
        bail!("所选会话在该范围内没有可导出的消息");
    }

    let total: usize = entries.iter().map(|e| e.3.len()).sum();
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
    let time_range = format!(
        "{} ~ {}",
        if start.is_empty() { "最早" } else { start },
        if end.is_empty() { "最新" } else { end }
    );
    let type_desc = if kinds.is_empty() {
        "全部类型".to_string()
    } else {
        kinds.join("、")
    };
    let limit_desc = if raw_limit == 0 {
        "全部消息".to_string()
    } else {
        format!("最多 {} 条", raw_limit)
    };

    let content = match fmt_lower.as_str() {
        "md" | "markdown" => {
            let mut s = format!(
                "# 聊天记录导出\n\n**会话数量:** {}\n\n**时间范围:** {}\n\n**导出时间:** {}\n\n**消息数量:** {}\n\n**消息类型:** {}\n\n**数量限制:** 每个会话{}\n\n---\n",
                entries.len(), time_range, now, total, type_desc, limit_desc
            );
            for (display, _username, chat_kind, messages) in &entries {
                s.push_str(&format!(
                    "\n## {}\n\n- **会话类型:** {}\n- **消息数量:** {}\n\n",
                    display,
                    chat_kind,
                    messages.len()
                ));
                for m in messages {
                    s.push_str(&format!("- {}\n", WeChat::format_line(m)));
                }
            }
            s
        }
        "txt" | "text" => {
            let mut s = format!(
                "聊天记录导出\n会话数量: {}\n消息类型: {}\n时间范围: {}\n导出时间: {}\n消息数量: {}\n数量限制: 每个会话{}\n{}\n",
                entries.len(),
                type_desc,
                time_range,
                now,
                total,
                limit_desc,
                "=".repeat(60)
            );
            for (display, _username, chat_kind, messages) in &entries {
                s.push_str(&format!(
                    "\n========== {}（{}，{} 条） ==========\n",
                    display,
                    chat_kind,
                    messages.len()
                ));
                for m in messages {
                    s.push_str(&WeChat::format_line(m));
                    s.push('\n');
                }
            }
            s
        }
        "json" => {
            let chats_json: Vec<Value> = entries
                .iter()
                .map(|(display, username, chat_kind, messages)| {
                    json!({
                        "chat": display,
                        "username": username,
                        "type": chat_kind,
                        "count": messages.len(),
                        "messages": messages.iter().map(export_message_json).collect::<Vec<_>>(),
                    })
                })
                .collect();
            let root = json!({
                "exported_at": now,
                "time_range": time_range,
                "message_count": total,
                "types": if kinds.is_empty() { json!("全部类型") } else { json!(kinds) },
                "chats": chats_json,
            });
            serde_json::to_string_pretty(&root)?
        }
        _ => {
            // html
            let chats: Vec<html_export::HtmlChat> = entries
                .iter()
                .map(
                    |(display, username, chat_kind, messages)| html_export::HtmlChat {
                        username: username.clone(),
                        display: display.clone(),
                        kind: chat_kind.to_string(),
                        messages: messages.clone(),
                    },
                )
                .collect();
            let meta = format!(
                "<b>会话数量</b> {} &nbsp;·&nbsp; <b>消息数量</b> {} &nbsp;·&nbsp; <b>时间范围</b> {} &nbsp;·&nbsp; <b>导出时间</b> {} &nbsp;·&nbsp; <b>消息类型</b> {} &nbsp;·&nbsp; <b>数量限制</b> 每个会话{}",
                entries.len(),
                total,
                html_export::esc(&time_range),
                now,
                html_export::esc(&type_desc),
                html_export::esc(&limit_desc)
            );
            html_export::render_html(wx, &chats, "聊天记录导出", &meta)
        }
    };
    let name_hint = if entries.len() == 1 {
        entries[0].0.clone()
    } else {
        format!("多会话{}个", entries.len())
    };
    Ok(ExportBundle { name_hint, content })
}

// -------------------- members --------------------

fn cmd_members(db_dir: Option<&str>, group: &str, as_json: bool) -> Result<()> {
    let mut wx = open_wechat(db_dir)?;
    let info = wx.group_members(group)?;
    if as_json {
        let v = json!({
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
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    let mut header = format!("{} 的群成员（共 {} 人）", info.group, info.members.len());
    if !info.owner.is_empty() {
        header.push_str(&format!("，群主: {}", info.owner));
    }
    println!("{}:\n", header);
    for m in &info.members {
        let mut line = format!("{}  ({})", m.display_name, m.username);
        if !m.remark.is_empty() {
            line.push_str(&format!("  备注: {}", m.remark));
        }
        println!("{}", line);
    }
    Ok(())
}

// -------------------- unread --------------------

fn cmd_unread(db_dir: Option<&str>, limit: usize, as_json: bool) -> Result<()> {
    let mut wx = open_wechat(db_dir)?;
    let list: Vec<_> = wx
        .sessions()?
        .into_iter()
        .filter(|c| c.unread > 0 && !c.username.starts_with("@placeholder"))
        .take(limit)
        .collect();
    if as_json {
        let arr: Vec<Value> = list
            .iter()
            .map(|c| {
                json!({
                    "chat": c.display,
                    "username": c.username,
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
        println!("{}", serde_json::to_string_pretty(&arr)?);
        return Ok(());
    }
    if list.is_empty() {
        println!("没有未读消息");
        return Ok(());
    }
    println!("未读会话（{} 个）：\n", list.len());
    for c in &list {
        let mut entry = format!("[{}] {}", fmt_short(c.last_ts), c.display);
        if c.is_group {
            entry.push_str(" [群]");
        }
        entry.push_str(&format!(" ({}条未读)", c.unread));
        entry.push_str(&format!("\n  {}: ", c.msg_type));
        if !c.last_sender.is_empty() {
            entry.push_str(&format!("{}: ", c.last_sender));
        }
        entry.push_str(&c.summary.replace('\n', " "));
        println!("{}\n", entry);
    }
    Ok(())
}

// -------------------- new-messages --------------------

fn cmd_new_messages(db_dir: Option<&str>, as_json: bool) -> Result<()> {
    let mut wx = open_wechat(db_dir)?;
    let res = wx.new_messages()?;
    if as_json {
        let arr: Vec<Value> = res
            .items
            .iter()
            .map(|c| {
                let tfmt = if res.first_call { "%H:%M" } else { "%H:%M:%S" };
                if res.first_call {
                    json!({
                        "chat": c.display,
                        "username": c.username,
                        "is_group": c.is_group,
                        "unread": c.unread,
                        "last_message": c.summary,
                        "msg_type": c.msg_type,
                        "sender": c.last_sender,
                        "timestamp": c.last_ts,
                        "time": fmt_time(c.last_ts, tfmt),
                    })
                } else {
                    json!({
                        "chat": c.display,
                        "username": c.username,
                        "is_group": c.is_group,
                        "last_message": c.summary,
                        "msg_type": c.msg_type,
                        "sender": c.last_sender,
                        "timestamp": c.last_ts,
                        "time": fmt_time(c.last_ts, tfmt),
                    })
                }
            })
            .collect();
        let v = if res.first_call {
            json!({"first_call": true, "unread_count": res.items.len(), "messages": arr})
        } else {
            json!({"first_call": false, "new_count": res.items.len(), "messages": arr})
        };
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    if res.first_call {
        if res.items.is_empty() {
            println!("当前无未读消息（已记录状态，下次调用将返回新消息）");
            return Ok(());
        }
        println!("当前 {} 个未读会话:\n", res.items.len());
        for c in &res.items {
            let tag = if c.is_group { " [群]" } else { "" };
            println!(
                "[{}] {}{} ({}条未读): {}",
                fmt_time(c.last_ts, "%H:%M"),
                c.display,
                tag,
                c.unread,
                c.summary.replace('\n', " ")
            );
        }
        return Ok(());
    }
    if res.items.is_empty() {
        println!("无新消息");
        return Ok(());
    }
    println!("{} 条新消息:\n", res.items.len());
    for c in &res.items {
        let mut entry = format!("[{}] {}", fmt_time(c.last_ts, "%H:%M:%S"), c.display);
        if c.is_group {
            entry.push_str(" [群]");
        }
        entry.push_str(&format!(": {}", c.msg_type));
        if !c.last_sender.is_empty() {
            entry.push_str(&format!(" ({})", c.last_sender));
        }
        entry.push_str(&format!(" - {}", c.summary.replace('\n', " ")));
        println!("{}", entry);
    }
    Ok(())
}

// -------------------- favorites --------------------

fn cmd_favorites(
    db_dir: Option<&str>,
    limit: usize,
    fav_type: Option<&str>,
    query: Option<&str>,
    as_json: bool,
) -> Result<()> {
    let mut wx = open_wechat(db_dir)?;
    let list = wx.favorites(limit, fav_type, query)?;
    if as_json {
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
        let v = json!({"count": list.len(), "favorites": arr});
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    if list.is_empty() {
        println!("没有找到收藏");
        return Ok(());
    }
    println!("收藏列表（{} 条）:\n", list.len());
    for f in &list {
        let mut entry = format!(
            "[{}] [{}] {}",
            fmt_time(f.time, "%Y-%m-%d %H:%M"),
            f.type_label,
            f.summary
        );
        if !f.from.is_empty() {
            entry.push_str(&format!("\n  来自: {}", f.from));
        }
        if !f.source_chat.is_empty() {
            entry.push_str(&format!("  聊天: {}", f.source_chat));
        }
        println!("{}\n", entry);
    }
    Ok(())
}
