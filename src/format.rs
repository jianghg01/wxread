//! 消息内容解析与展示格式化（文本/图片/语音/视频/表情/位置/链接文件/引用/通话/系统/撤回）

use roxmltree::{Document, Node};

const XML_PARSE_MAX_LEN: usize = 20000;

pub fn split_type(t: u64) -> (u32, u32) {
    if t > 0xFFFF_FFFF {
        ((t & 0xFFFF_FFFF) as u32, (t >> 32) as u32)
    } else {
        (t as u32, 0)
    }
}

pub fn type_label(base: u32) -> &'static str {
    match base {
        1 => "文本",
        3 => "图片",
        34 => "语音",
        42 => "名片",
        43 => "视频",
        47 => "表情",
        48 => "位置",
        49 => "链接/文件",
        50 => "通话",
        10000 => "系统",
        10002 => "撤回",
        _ => "其他",
    }
}

pub fn type_label_for(t: u64) -> String {
    let (base, _) = split_type(t);
    let l = type_label(base);
    if l == "其他" {
        format!("type={}", t)
    } else {
        l.to_string()
    }
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !in_ws && !out.is_empty() {
                out.push(' ');
            }
            in_ws = true;
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    out.trim().to_string()
}

fn truncate_chars(s: &str, max: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

fn xml_ok(content: &str) -> bool {
    !content.is_empty()
        && content.len() <= XML_PARSE_MAX_LEN
        && !content.contains("<!DOCTYPE")
        && !content.contains("<!ENTITY")
}

fn child_text(node: Node, name: &str) -> Option<String> {
    node.children()
        .find(|n| n.is_element() && n.tag_name().name() == name)
        .and_then(|n| n.text())
        .map(|t| t.trim().to_string())
}

fn desc<'a>(node: Node<'a, 'a>, name: &str) -> Option<Node<'a, 'a>> {
    node.descendants()
        .find(|n| n.is_element() && n.tag_name().name() == name)
}

fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    collapse_ws(&out)
}

fn format_app_msg(content: &str) -> (String, String) {
    let fallback = ("链接/文件".to_string(), "[链接/文件]".to_string());
    if !xml_ok(content) || !content.contains("<appmsg") {
        return fallback;
    }
    let Ok(doc) = Document::parse(content) else {
        return fallback;
    };
    let root = doc.root_element();
    let Some(appmsg) = desc(root, "appmsg") else {
        return fallback;
    };
    let title = child_text(appmsg, "title")
        .map(|t| collapse_ws(&t))
        .unwrap_or_default();
    let app_type: i64 = child_text(appmsg, "type")
        .and_then(|t| t.parse().ok())
        .unwrap_or(0);

    match app_type {
        57 => {
            // 引用消息
            let mut out = if title.is_empty() {
                "[引用消息]".to_string()
            } else {
                title.clone()
            };
            if let Some(refer) = desc(appmsg, "refermsg") {
                let dname = child_text(refer, "displayname").unwrap_or_default();
                let rc = child_text(refer, "content").unwrap_or_default();
                let rc = collapse_ws(&rc);
                if !rc.is_empty() {
                    let rc = truncate_chars(&rc, 160);
                    let prefix = if dname.is_empty() {
                        "回复: ".to_string()
                    } else {
                        format!("回复 {}: ", dname)
                    };
                    out.push_str(&format!("\n  ↳ {}{}", prefix, rc));
                }
            }
            ("引用".to_string(), out)
        }
        6 => {
            let t = if title.is_empty() {
                "[文件]".to_string()
            } else {
                format!("[文件] {}", title)
            };
            ("文件".to_string(), t)
        }
        5 => {
            let t = if title.is_empty() {
                "[链接]".to_string()
            } else {
                format!("[链接] {}", title)
            };
            ("链接".to_string(), t)
        }
        33 | 36 => {
            let t = if title.is_empty() {
                "[小程序]".to_string()
            } else {
                format!("[小程序] {}", title)
            };
            ("小程序".to_string(), t)
        }
        19 => {
            let t = if title.is_empty() {
                "[聊天记录]".to_string()
            } else {
                format!("[聊天记录] {}", title)
            };
            ("聊天记录".to_string(), t)
        }
        51 | 52 => {
            let t = if title.is_empty() {
                "[视频号]".to_string()
            } else {
                format!("[视频号] {}", title)
            };
            ("视频号".to_string(), t)
        }
        _ => {
            let t = if title.is_empty() {
                "[链接/文件]".to_string()
            } else {
                format!("[链接/文件] {}", title)
            };
            ("链接/文件".to_string(), t)
        }
    }
}

fn format_voip(content: &str) -> String {
    if xml_ok(content) {
        if let Ok(doc) = Document::parse(content) {
            let root = doc.root_element();
            let raw = desc(root, "msg")
                .and_then(|n| n.text())
                .map(|t| t.trim().to_string())
                .unwrap_or_default();
            if raw.is_empty() {
                return "[通话]".to_string();
            }
            if let Some(d) = raw.strip_prefix("Duration:") {
                let d = d.trim();
                return if d.is_empty() {
                    "[通话]".to_string()
                } else {
                    format!("[通话] 通话时长 {}", d)
                };
            }
            let mapped = match raw.as_str() {
                "Canceled" => "已取消",
                "Line busy" => "对方忙线",
                "Call not answered" | "Call wasn't answered" => "未接听",
                other => other,
            };
            return format!("[通话] {}", mapped);
        }
    }
    "[通话]".to_string()
}

fn format_system(content: &str) -> String {
    let c = content.trim();
    if c.is_empty() {
        return "[系统消息]".to_string();
    }
    if c.contains('<') && xml_ok(c) {
        if let Ok(doc) = Document::parse(c) {
            let root = doc.root_element();
            if let Some(n) = desc(root, "content") {
                if let Some(t) = n.text() {
                    let t = t.trim();
                    if !t.is_empty() {
                        return t.to_string();
                    }
                }
            }
            if let Some(n) = desc(root, "replacemsg") {
                if let Some(t) = n.text() {
                    let t = t.trim();
                    if !t.is_empty() {
                        return t.to_string();
                    }
                }
            }
            let parts: Vec<&str> = doc
                .descendants()
                .filter(|n| n.is_text())
                .filter_map(|n| n.text())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect();
            if !parts.is_empty() {
                return parts.join(" ");
            }
        }
        let s = strip_tags(c);
        if !s.is_empty() {
            return s;
        }
    }
    c.to_string()
}

fn attr_of_first(content: &str, elem: &str, attr: &str) -> Option<String> {
    if !xml_ok(content) {
        return None;
    }
    let doc = Document::parse(content).ok()?;
    let n = doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == elem)?;
    n.attribute(attr).map(|s| s.to_string())
}

/// 提取 appmsg 的 title（文件/链接/引用等）
pub fn appmsg_title(content: &str) -> Option<String> {
    if !xml_ok(content) || !content.contains("<appmsg") {
        return None;
    }
    let doc = Document::parse(content).ok()?;
    let appmsg = desc(doc.root_element(), "appmsg")?;
    let title = child_text(appmsg, "title")
        .map(|t| collapse_ws(&t))
        .unwrap_or_default();
    if title.is_empty() {
        None
    } else {
        Some(title)
    }
}

/// 格式化消息正文：返回 (类型中文, 展示文本)
pub fn format_body(base: u32, sub: u32, content: &str) -> (String, String) {
    let _ = sub;
    match base {
        1 => ("文本".to_string(), content.to_string()),
        3 => ("图片".to_string(), "[图片]".to_string()),
        34 => {
            let label = attr_of_first(content, "voicemsg", "voicelength")
                .and_then(|v| v.parse::<i64>().ok())
                .map(|ms| {
                    let secs = ((ms as f64) / 1000.0).round() as i64;
                    format!("[语音 {}″]", secs.max(1))
                })
                .unwrap_or_else(|| "[语音]".to_string());
            ("语音".to_string(), label)
        }
        42 => {
            let mut label = "[名片]".to_string();
            if xml_ok(content) {
                if let Ok(doc) = Document::parse(content) {
                    if let Some(n) = doc
                        .descendants()
                        .find(|n| n.is_element() && n.tag_name().name() == "msg")
                    {
                        if let Some(nick) = n.attribute("nickname") {
                            if !nick.trim().is_empty() {
                                label = format!("[名片] {}", nick.trim());
                            }
                        }
                    }
                }
            }
            ("名片".to_string(), label)
        }
        43 => {
            let secs = attr_of_first(content, "videomsg", "playlength")
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(0);
            let label = if secs > 0 {
                format!("[视频 {}″]", secs)
            } else {
                "[视频]".to_string()
            };
            ("视频".to_string(), label)
        }
        47 => ("表情".to_string(), "[表情]".to_string()),
        48 => {
            let mut label = "[位置]".to_string();
            if xml_ok(content) {
                if let Ok(doc) = Document::parse(content) {
                    if let Some(n) = doc
                        .descendants()
                        .find(|n| n.is_element() && n.tag_name().name() == "location")
                    {
                        let poiname = n.attribute("poiname").unwrap_or("").trim();
                        let lbl = n.attribute("label").unwrap_or("").trim();
                        let name = if !poiname.is_empty() { poiname } else { lbl };
                        if !name.is_empty() {
                            label = format!("[位置] {}", name);
                        }
                    }
                }
            }
            ("位置".to_string(), label)
        }
        49 => {
            let (kind, text) = format_app_msg(content);
            (kind, text)
        }
        50 => ("通话".to_string(), format_voip(content)),
        10000 => ("系统".to_string(), format_system(content)),
        10002 => {
            let t = format_system(content);
            let t = if t == "[系统消息]" {
                "[撤回一条消息]".to_string()
            } else {
                format!("[撤回] {}", t)
            };
            ("撤回".to_string(), t)
        }
        _ => {
            let label = type_label(base);
            let t = if content.trim().is_empty() {
                format!("[{}]", label)
            } else {
                format!("[{}] {}", label, content.trim())
            };
            (label.to_string(), t)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appmsg_file() {
        let xml = r#"<?xml version="1.0"?><msg><appmsg><title>报价单.xlsx</title><type>6</type></appmsg></msg>"#;
        let (kind, text) = format_body(49, 6, xml);
        assert_eq!(kind, "文件");
        assert_eq!(text, "[文件] 报价单.xlsx");
    }

    #[test]
    fn appmsg_quote() {
        let xml = r#"<?xml version="1.0"?><msg><appmsg><title>收到</title><type>57</type><refermsg><displayname>张三</displayname><content>明天开会</content></refermsg></appmsg></msg>"#;
        let (kind, text) = format_body(49, 57, xml);
        assert_eq!(kind, "引用");
        assert!(text.contains("回复 张三: 明天开会"));
    }

    #[test]
    fn voip_msg() {
        let xml = r#"<voipmsg><VoIPBubbleMsg><msg><![CDATA[Duration: 12]]></msg></VoIPBubbleMsg></voipmsg>"#;
        assert_eq!(format_body(50, 0, xml).1, "[通话] 通话时长 12");
    }

    #[test]
    fn revoke_msg() {
        let xml = r#"<?xml version="1.0"?><sysmsg type="revokemsg"><revokemsg><content>"李四" 撤回了一条消息</content></revokemsg></sysmsg>"#;
        assert_eq!(format_body(10000, 0, xml).1, "\"李四\" 撤回了一条消息");
    }

    #[test]
    fn voice_msg() {
        let xml = r#"<msg><voicemsg voicelength="3934" voiceformat="4"/></msg>"#;
        assert_eq!(format_body(34, 0, xml).1, "[语音 4″]");
    }

    #[test]
    fn split_type_works() {
        assert_eq!(split_type(49), (49, 0));
        assert_eq!(split_type((6u64 << 32) | 49), (49, 6));
    }
}
