//! 单文件 HTML 富文本聊天记录导出：内嵌样式、日期分组、气泡布局，图片解密后以 data URI 内嵌。

use crate::media::{decrypt_dat_file, image_ext, mime_for_ext};
use crate::timeutil::fmt_time;
use crate::wechat::{Message, WeChat};
use base64::Engine;

pub struct HtmlChat {
    pub username: String,
    pub display: String,
    pub kind: String,
    pub messages: Vec<Message>,
}

pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

const STYLE: &str = r#"
:root{--bg:#f2f4f8;--card:#ffffff;--text:#16202c;--muted:#7b8794;--line:#e4e9f0;--accent:#2563eb;--self:#dbeafe;--other:#ffffff;--shadow:0 1px 2px rgba(16,24,40,.05),0 4px 14px rgba(16,24,40,.04)}
*{box-sizing:border-box}
html{scroll-behavior:smooth}
body{margin:0;background:linear-gradient(180deg,#eef3fb 0,#f4f6fa 260px,#f4f6fa 100%);color:var(--text);font:15px/1.65 -apple-system,BlinkMacSystemFont,"Segoe UI","PingFang SC","Microsoft YaHei",sans-serif}
.hero{max-width:1000px;margin:0 auto;padding:40px 24px 16px}
.hero h1{margin:0 0 10px;font-size:28px;letter-spacing:.3px}
.hero .meta{color:var(--muted);font-size:13px;line-height:1.9}
.hero .meta b{color:#3b4a5c;font-weight:600}
.nav{display:flex;flex-wrap:wrap;gap:8px;margin-top:18px}
.nav a{padding:6px 14px;border-radius:999px;background:#fff;border:1px solid var(--line);color:#334155;text-decoration:none;font-size:13px;box-shadow:0 1px 2px rgba(16,24,40,.04)}
.nav a:hover{border-color:#93c5fd;color:var(--accent)}
main{max-width:1000px;margin:0 auto;padding:8px 24px 64px}
.chat{background:var(--card);border:1px solid var(--line);border-radius:18px;box-shadow:var(--shadow);padding:22px 22px 14px;margin:18px 0 26px;scroll-margin-top:12px}
.chat-head{display:flex;align-items:center;gap:10px;flex-wrap:wrap;padding-bottom:14px;border-bottom:1px solid var(--line);margin-bottom:10px}
.chat-head h2{margin:0;font-size:19px}
.badge{display:inline-block;padding:2px 9px;border-radius:999px;font-size:12px;background:#eef4ff;color:#1d4ed8;border:1px solid #dbe7ff}
.badge.gray{background:#f1f5f9;color:#475569;border-color:#e2e8f0}
.count{color:var(--muted);font-size:12px;margin-left:auto}
.date-sep{display:flex;justify-content:center;margin:18px 0 8px}
.date-sep span{font-size:12px;color:#64748b;background:#f1f5f9;border-radius:999px;padding:2px 12px}
.msg{display:flex;gap:10px;margin:10px 0;align-items:flex-start}
.msg.self{flex-direction:row-reverse}
.avatar{width:34px;height:34px;border-radius:10px;flex:0 0 34px;display:flex;align-items:center;justify-content:center;color:#fff;font-weight:700;font-size:14px;background:#64748b}
.msg-body{max-width:76%;min-width:0}
.self .msg-body{text-align:right}
.msg-meta{display:flex;gap:8px;align-items:center;font-size:12px;color:var(--muted);margin:0 4px 4px}
.self .msg-meta{flex-direction:row-reverse}
.msg-meta .sender{color:#475569;font-weight:600;max-width:220px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.kind{font-size:11px;color:#64748b;background:#f1f5f9;border-radius:6px;padding:0 6px}
.bubble{display:inline-block;text-align:left;background:var(--other);border:1px solid var(--line);border-radius:4px 16px 16px 16px;padding:9px 13px;white-space:pre-wrap;word-break:break-word;box-shadow:0 1px 2px rgba(16,24,40,.04);max-width:100%}
.self .bubble{background:var(--self);border-color:#bfdbfe;border-radius:16px 4px 16px 16px}
.bubble.image{padding:4px;background:#fff;line-height:0}
.self .bubble.image{background:#fff}
.bubble.image img{max-width:320px;max-height:360px;border-radius:12px;display:block}
.bubble.voice{border-radius:16px;padding:9px 15px;color:#1d4ed8;background:#eff6ff;border-color:#bfdbfe}
.footer{text-align:center;color:#94a3b8;font-size:12px;padding:8px 0 24px}
@media (max-width:640px){.hero{padding:24px 14px 8px}main{padding:4px 10px 40px}.chat{padding:14px 12px 8px;border-radius:14px}.msg-body{max-width:82%}.bubble.image img{max-width:220px}}
@media print{body{background:#fff}.hero{padding-top:0}.chat{box-shadow:none;break-inside:auto}.bubble.image img{max-width:220px}}
"#;

fn avatar_color(name: &str) -> &'static str {
    const COLORS: [&str; 8] = [
        "#3b82f6", "#8b5cf6", "#ec4899", "#f59e0b", "#10b981", "#06b6d4", "#ef4444", "#6366f1",
    ];
    let sum: usize = name.bytes().map(|b| b as usize).sum();
    COLORS[sum % COLORS.len()]
}

fn first_char(name: &str) -> String {
    name.trim()
        .chars()
        .next()
        .map(|c| c.to_string())
        .unwrap_or_else(|| "?".to_string())
}

fn render_message(
    wx: &mut WeChat,
    chat_username: &str,
    m: &Message,
    image_key: Option<&crate::imagekey::ImageKey>,
    img_budget: &mut usize,
) -> String {
    let mut extra_class = String::new();
    let mut html_body = esc(&m.text);
    if m.base_type == 3 {
        if *img_budget > 0 {
            if let Some(path) = wx.media_hint(chat_username, m) {
                let p = std::path::Path::new(&path);
                let ext_lower = p
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                let decoded = if ext_lower == "dat" {
                    image_key.and_then(|key| decrypt_dat_file(p, key).ok())
                } else {
                    std::fs::read(p)
                        .ok()
                        .and_then(|b| image_ext(&b).map(|e| (b, e.to_string())))
                };
                if let Some((bytes, ext)) = decoded {
                    if bytes.len() <= 6 * 1024 * 1024 {
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                        let mime = mime_for_ext(&ext);
                        html_body = format!(
                            "<img src=\"data:{};base64,{}\" alt=\"图片\" loading=\"lazy\">",
                            mime, b64
                        );
                        extra_class = " image".to_string();
                        *img_budget -= 1;
                    }
                }
            }
        }
    } else if m.base_type == 34 {
        extra_class = " voice".to_string();
    }
    let self_cls = if m.is_self { " self" } else { "" };
    let date = fmt_time(m.create_time, "%Y-%m-%d");
    let hm = fmt_time(m.create_time, "%H:%M");
    let sender = if m.sender_label.is_empty() {
        chat_username.to_string()
    } else {
        m.sender_label.clone()
    };
    format!(
        "<div class=\"msg{self_cls}\" data-ts=\"{ts}\" data-date=\"{date}\">\
<div class=\"avatar\" style=\"background:{color}\">{initial}</div>\
<div class=\"msg-body\"><div class=\"msg-meta\"><span class=\"sender\">{sender}</span><span class=\"time\">{hm}</span><span class=\"kind\">{kind}</span></div>\
<div class=\"bubble{class}\">{body}</div></div></div>",
        self_cls = self_cls,
        ts = m.create_time,
        date = esc(&date),
        color = avatar_color(&sender),
        initial = esc(&first_char(&sender)),
        sender = esc(&sender),
        hm = hm,
        kind = esc(&m.kind),
        class = extra_class,
        body = html_body,
    )
}

/// 渲染单文件 HTML（单会话或多会话）；subtitle 由调用方传入已转义的 HTML 片段
pub fn render_html(wx: &mut WeChat, chats: &[HtmlChat], title: &str, subtitle: &str) -> String {
    let has_images = chats
        .iter()
        .any(|c| c.messages.iter().any(|m| m.base_type == 3));
    let image_key = if has_images {
        crate::imagekey::ensure_image_key(&wx.cache.db_dir).ok()
    } else {
        None
    };
    let mut img_budget = 300usize;
    let mut out = String::with_capacity(64 * 1024);
    out.push_str("<!DOCTYPE html>\n<html lang=\"zh-CN\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\n<title>");
    out.push_str(&esc(title));
    out.push_str("</title>\n<style>");
    out.push_str(STYLE);
    out.push_str("</style>\n</head>\n<body>\n<header class=\"hero\"><h1>");
    out.push_str(&esc(title));
    out.push_str("</h1><div class=\"meta\">");
    out.push_str(subtitle);
    out.push_str("</div>");
    if chats.len() > 1 {
        out.push_str("<nav class=\"nav\">");
        for (i, c) in chats.iter().enumerate() {
            out.push_str(&format!(
                "<a href=\"#chat-{i}\">{}（{}）</a>",
                esc(&c.display),
                c.messages.len()
            ));
        }
        out.push_str("</nav>");
    }
    out.push_str("</header>\n<main>\n");
    for (ci, c) in chats.iter().enumerate() {
        out.push_str(&format!(
            "<section class=\"chat\" id=\"chat-{ci}\"><div class=\"chat-head\"><h2>{}</h2><span class=\"badge\">{}</span><span class=\"count\">{} 条消息</span></div>\n",
            esc(&c.display),
            esc(&c.kind),
            c.messages.len()
        ));
        let mut last_date = String::new();
        for m in &c.messages {
            let date = fmt_time(m.create_time, "%Y-%m-%d");
            if date != last_date && !date.is_empty() {
                out.push_str(&format!(
                    "<div class=\"date-sep\"><span>{}</span></div>\n",
                    esc(&date)
                ));
                last_date = date;
            }
            out.push_str(&render_message(
                wx,
                &c.username,
                m,
                image_key.as_ref(),
                &mut img_budget,
            ));
            out.push('\n');
        }
        out.push_str("</section>\n");
    }
    out.push_str("</main>\n<div class=\"footer\">由 wxread 本地离线导出 · 数据未上传网络</div>\n</body>\n</html>\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_escape() {
        assert_eq!(
            esc("<a href=\"x\">&'"),
            "&lt;a href=&quot;x&quot;&gt;&amp;&#39;"
        );
    }
}
