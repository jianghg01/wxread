//! 交互式终端阅读界面（ratatui）：左侧会话列表，右侧消息流，支持过滤/全局搜索/定位

use std::io::stdout;
use std::time::Duration;

use anyhow::Result;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};
use ratatui::{Frame, Terminal};
use unicode_width::UnicodeWidthChar;

use crate::timeutil::{fmt_minute, fmt_short};
use crate::wechat::{ChatItem, Message, SearchHit, WeChat};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Chats,
    Messages,
    SearchResults,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputMode {
    Normal,
    FilterChats,
    SearchAll,
}

pub struct TuiApp {
    wx: WeChat,
    chats: Vec<ChatItem>,
    filtered: Vec<usize>,
    list_state: ListState,
    filter: String,
    input_mode: InputMode,
    input: String,
    focus: Focus,
    current: Option<ChatItem>,
    messages: Vec<Message>,
    has_more: bool,
    scroll: usize, // 距底部的行数
    visible_h: usize,
    pane_w: usize,
    search_hits: Option<Vec<SearchHit>>,
    search_state: ListState,
    status: String,
    highlight: Option<(i64, i64)>,      // (create_time, local_id)
    pending_center: Option<(i64, i64)>, // 等待定位居中
    pending_load: bool,
}

fn truncate_width(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut w = 0usize;
    let mut truncated = false;
    for ch in s.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw > max {
            truncated = true;
            break;
        }
        out.push(ch);
        w += cw;
    }
    if truncated {
        // 末尾补省略号（超宽就回退一个字符）
        while !out.is_empty() && w + 1 > max {
            if let Some(c) = out.pop() {
                w -= UnicodeWidthChar::width(c).unwrap_or(0);
            }
        }
        out.push('…');
    }
    out
}

fn wrap_text(s: &str, width: usize) -> Vec<String> {
    let width = width.max(4);
    let mut out = Vec::new();
    for raw_line in s.split('\n') {
        let mut cur: Vec<char> = Vec::new();
        let mut w = 0usize;
        for ch in raw_line.chars() {
            if ch == '\r' {
                continue;
            }
            let ch = if ch == '\t' { ' ' } else { ch };
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
            if w + cw > width && !cur.is_empty() {
                out.push(cur.iter().collect::<String>());
                cur.clear();
                w = 0;
            }
            cur.push(ch);
            w += cw;
        }
        out.push(cur.iter().collect::<String>());
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

impl TuiApp {
    fn new(mut wx: WeChat) -> Result<Self> {
        let chats: Vec<ChatItem> = wx
            .sessions()
            .unwrap_or_default()
            .into_iter()
            .filter(|c| !c.username.starts_with("@placeholder"))
            .collect();
        let mut app = TuiApp {
            wx,
            chats,
            filtered: Vec::new(),
            list_state: ListState::default(),
            filter: String::new(),
            input_mode: InputMode::Normal,
            input: String::new(),
            focus: Focus::Chats,
            current: None,
            messages: Vec::new(),
            has_more: false,
            scroll: 0,
            visible_h: 20,
            pane_w: 80,
            search_hits: None,
            search_state: ListState::default(),
            status: String::new(),
            highlight: None,
            pending_center: None,
            pending_load: false,
        };
        app.rebuild_filter();
        if !app.filtered.is_empty() {
            app.list_state.select(Some(0));
            app.select_current_chat();
        } else {
            app.status = "没有会话记录".to_string();
        }
        Ok(app)
    }

    fn rebuild_filter(&mut self) {
        let q = self.filter.to_lowercase();
        self.filtered = self
            .chats
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                q.is_empty()
                    || c.display.to_lowercase().contains(&q)
                    || c.username.to_lowercase().contains(&q)
            })
            .map(|(i, _)| i)
            .collect();
        if self.filtered.is_empty() {
            self.list_state.select(None);
        } else {
            self.list_state.select(Some(0));
        }
    }

    fn reload_chats(&mut self) {
        let selected_username = self.current.as_ref().map(|c| c.username.clone());
        if let Ok(chats) = self.wx.sessions() {
            self.chats = chats
                .into_iter()
                .filter(|c| !c.username.starts_with("@placeholder"))
                .collect();
        }
        let q = self.filter.to_lowercase();
        self.filtered = self
            .chats
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                q.is_empty()
                    || c.display.to_lowercase().contains(&q)
                    || c.username.to_lowercase().contains(&q)
            })
            .map(|(i, _)| i)
            .collect();
        if let Some(u) = selected_username {
            if let Some(pos) = self
                .filtered
                .iter()
                .position(|&i| self.chats[i].username == u)
            {
                self.list_state.select(Some(pos));
                return;
            }
        }
        if self.filtered.is_empty() {
            self.list_state.select(None);
        } else {
            self.list_state.select(Some(0));
        }
        self.select_current_chat();
    }

    fn selected_chat(&self) -> Option<&ChatItem> {
        let sel = self.list_state.selected()?;
        let idx = *self.filtered.get(sel)?;
        self.chats.get(idx)
    }

    fn select_current_chat(&mut self) {
        let Some(chat) = self.selected_chat().cloned() else {
            self.current = None;
            self.messages = Vec::new();
            return;
        };
        self.current = Some(chat.clone());
        self.scroll = 0;
        self.highlight = None;
        self.pending_center = None;
        match self.wx.history(&chat.username, 80, 0, None, None, None) {
            Ok(page) => {
                self.messages = page.messages;
                self.has_more = page.has_more;
            }
            Err(e) => {
                self.messages = Vec::new();
                self.has_more = false;
                self.status = format!("加载失败: {:#}", e);
            }
        }
    }

    fn load_older(&mut self) {
        let Some(chat) = self.current.clone() else {
            return;
        };
        let offset = self.messages.len();
        match self
            .wx
            .history(&chat.username, 80, offset, None, None, None)
        {
            Ok(page) => {
                if page.messages.is_empty() {
                    self.has_more = false;
                    return;
                }
                let mut merged = page.messages;
                merged.extend(std::mem::take(&mut self.messages));
                self.messages = merged;
                self.has_more = page.has_more;
            }
            Err(e) => {
                self.status = format!("加载更早消息失败: {:#}", e);
            }
        }
    }

    fn open_hit(&mut self, hit: SearchHit) {
        // 确保该会话在列表中
        let pos = self
            .filtered
            .iter()
            .position(|&i| self.chats[i].username == hit.username);
        if let Some(p) = pos {
            self.list_state.select(Some(p));
        } else {
            // 不在最近会话里，插入到列表顶部
            let item = ChatItem {
                username: hit.username.clone(),
                display: hit.chat.clone(),
                is_group: hit.is_group,
                unread: 0,
                last_ts: hit.create_time,
                summary: hit.snippet.clone(),
                msg_type: hit.kind.clone(),
                last_sender: hit.sender.clone(),
            };
            self.chats.insert(0, item);
            self.rebuild_filter();
            if let Some(p) = self
                .filtered
                .iter()
                .position(|&i| self.chats[i].username == hit.username)
            {
                self.list_state.select(Some(p));
            }
        }
        self.current = self
            .chats
            .iter()
            .find(|c| c.username == hit.username)
            .cloned();
        // 以命中时间为终点加载 100 条上下文
        match self
            .wx
            .history(&hit.username, 100, 0, None, Some(hit.create_time), None)
        {
            Ok(page) => {
                self.messages = page.messages;
                self.has_more = page.has_more;
                self.highlight = Some((hit.create_time, hit.local_id));
                self.pending_center = Some((hit.create_time, hit.local_id));
                self.focus = Focus::Messages;
                self.status = format!("已定位: {} {}", fmt_minute(hit.create_time), hit.snippet);
            }
            Err(e) => {
                self.status = format!("打开失败: {:#}", e);
            }
        }
        self.search_hits = None;
    }

    fn do_search(&mut self, keyword: &str) {
        match self.wx.search(keyword, None, 100, None, None, None) {
            Ok(hits) => {
                if hits.is_empty() {
                    self.status = format!("未找到包含「{}」的消息", keyword);
                    self.search_hits = None;
                    self.focus = Focus::Chats;
                } else {
                    self.status = format!("找到 {} 条包含「{}」的消息", hits.len(), keyword);
                    self.search_hits = Some(hits);
                    self.search_state.select(Some(0));
                    self.focus = Focus::SearchResults;
                }
            }
            Err(e) => {
                self.status = format!("搜索失败: {:#}", e);
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> bool {
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
        {
            return true;
        }

        // 输入模式
        if self.input_mode != InputMode::Normal {
            match key.code {
                KeyCode::Esc => {
                    if self.input_mode == InputMode::FilterChats {
                        self.filter.clear();
                        self.rebuild_filter();
                        self.select_current_chat();
                    }
                    self.input.clear();
                    self.input_mode = InputMode::Normal;
                    self.status.clear();
                }
                KeyCode::Enter => match self.input_mode {
                    InputMode::FilterChats => {
                        self.filter = self.input.clone();
                        self.rebuild_filter();
                        self.select_current_chat();
                        self.input_mode = InputMode::Normal;
                        self.focus = Focus::Chats;
                        self.input.clear();
                    }
                    InputMode::SearchAll => {
                        let kw = self.input.clone();
                        self.input_mode = InputMode::Normal;
                        self.input.clear();
                        if !kw.trim().is_empty() {
                            self.do_search(kw.trim());
                        }
                    }
                    InputMode::Normal => {}
                },
                KeyCode::Backspace => {
                    self.input.pop();
                    if self.input_mode == InputMode::FilterChats {
                        self.filter = self.input.clone();
                        self.rebuild_filter();
                        self.select_current_chat();
                    }
                }
                KeyCode::Char(c) => {
                    self.input.push(c);
                    if self.input_mode == InputMode::FilterChats {
                        self.filter = self.input.clone();
                        self.rebuild_filter();
                        self.select_current_chat();
                    }
                }
                _ => {}
            }
            return false;
        }

        // 全局输入触发
        match key.code {
            KeyCode::Char('q') | KeyCode::Char('Q') => return true,
            KeyCode::Char('s') if self.focus != Focus::SearchResults => {
                self.input_mode = InputMode::SearchAll;
                self.input.clear();
                self.status = "全局搜索（回车确认 / Esc 取消）".to_string();
                return false;
            }
            _ => {}
        }

        match self.focus {
            Focus::Chats => match key.code {
                KeyCode::Down | KeyCode::Char('j') => {
                    let old = self.list_state.selected();
                    self.list_state.select_next();
                    if self.list_state.selected() != old {
                        self.select_current_chat();
                    }
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    let old = self.list_state.selected();
                    self.list_state.select_previous();
                    if self.list_state.selected() != old {
                        self.select_current_chat();
                    }
                }
                KeyCode::PageDown => {
                    for _ in 0..10 {
                        let old = self.list_state.selected();
                        self.list_state.select_next();
                        if self.list_state.selected() == old {
                            break;
                        }
                    }
                    self.select_current_chat();
                }
                KeyCode::PageUp => {
                    for _ in 0..10 {
                        self.list_state.select_previous();
                    }
                    self.select_current_chat();
                }
                KeyCode::Home => {
                    if !self.filtered.is_empty() {
                        self.list_state.select(Some(0));
                        self.select_current_chat();
                    }
                }
                KeyCode::End => {
                    if !self.filtered.is_empty() {
                        self.list_state.select(Some(self.filtered.len() - 1));
                        self.select_current_chat();
                    }
                }
                KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') | KeyCode::Tab => {
                    if self.current.is_some() {
                        self.focus = Focus::Messages;
                        self.scroll = 0;
                    }
                }
                KeyCode::Char('/') => {
                    self.input_mode = InputMode::FilterChats;
                    self.input = self.filter.clone();
                    self.status = "过滤会话：直接输入，回车确认 / Esc 取消".to_string();
                }
                KeyCode::Char('r') => {
                    self.status = "已刷新".to_string();
                    self.reload_chats();
                    self.select_current_chat();
                }
                _ => {}
            },
            Focus::Messages => match key.code {
                KeyCode::Down | KeyCode::Char('j') => {
                    self.scroll = self.scroll.saturating_sub(1);
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.scroll = self.scroll.saturating_add(1);
                }
                KeyCode::PageDown => {
                    self.scroll = self.scroll.saturating_sub(self.visible_h.max(1));
                }
                KeyCode::PageUp => {
                    self.scroll = self.scroll.saturating_add(self.visible_h.max(1));
                }
                KeyCode::Home | KeyCode::Char('g') => {
                    self.scroll = usize::MAX / 4;
                }
                KeyCode::End | KeyCode::Char('G') => {
                    self.scroll = 0;
                }
                KeyCode::Esc
                | KeyCode::Left
                | KeyCode::Char('h')
                | KeyCode::Backspace
                | KeyCode::Tab => {
                    self.focus = Focus::Chats;
                }
                KeyCode::Char('r') => {
                    self.select_current_chat();
                    self.status = "已刷新当前会话".to_string();
                }
                _ => {}
            },
            Focus::SearchResults => match key.code {
                KeyCode::Down | KeyCode::Char('j') => {
                    self.search_state.select_next();
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.search_state.select_previous();
                }
                KeyCode::Enter => {
                    if let Some(hits) = &self.search_hits {
                        if let Some(sel) = self.search_state.selected() {
                            if let Some(hit) = hits.get(sel).cloned() {
                                self.open_hit(hit);
                            }
                        }
                    }
                }
                KeyCode::Esc | KeyCode::Left | KeyCode::Backspace => {
                    self.search_hits = None;
                    self.focus = Focus::Chats;
                    self.status.clear();
                }
                _ => {}
            },
        }
        false
    }

    fn build_message_lines(&self, width: usize) -> (Vec<Line<'static>>, Vec<(usize, usize)>) {
        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut starts: Vec<(usize, usize)> = Vec::new();
        let w = width.max(10);
        for (idx, msg) in self.messages.iter().enumerate() {
            starts.push((idx, lines.len()));
            let is_hl = self.highlight == Some((msg.create_time, msg.local_id));
            let header_color = if is_hl {
                Color::Yellow
            } else if msg.is_self {
                Color::Green
            } else {
                Color::Cyan
            };
            let mut header_spans = vec![Span::styled(
                if msg.sender_label.is_empty() {
                    "·".to_string()
                } else {
                    msg.sender_label.clone()
                },
                Style::default()
                    .fg(header_color)
                    .add_modifier(Modifier::BOLD),
            )];
            header_spans.push(Span::styled(
                format!("  {}", fmt_short(msg.create_time)),
                Style::default().fg(Color::DarkGray),
            ));
            if is_hl {
                header_spans.push(Span::styled("  ◀ 定位", Style::default().fg(Color::Yellow)));
            }
            lines.push(Line::from(header_spans));
            for l in wrap_text(&msg.text, w) {
                let style = if msg.kind == "文本" {
                    Style::default().fg(Color::White)
                } else {
                    Style::default().fg(Color::Gray)
                };
                lines.push(Line::from(Span::styled(l, style)));
            }
            lines.push(Line::from(""));
        }
        (lines, starts)
    }

    fn draw(&mut self, f: &mut Frame) {
        let area = f.area();
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(0),
                Constraint::Length(1),
            ])
            .split(area);

        // 顶栏
        let title = format!(
            " wxread · 本地微信记录（离线解密）  我: {}  会话: {} ",
            if self.wx.self_username.is_empty() {
                "?"
            } else {
                &self.wx.self_username
            },
            self.chats.len()
        );
        f.render_widget(
            Paragraph::new(title).style(Style::default().bg(Color::DarkGray).fg(Color::White)),
            chunks[0],
        );

        let main = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(32), Constraint::Percentage(68)])
            .split(chunks[1]);

        // 左栏
        let left_w = main[0].width.saturating_sub(2) as usize;
        if let Some(hits) = &self.search_hits {
            let items: Vec<ListItem> = hits
                .iter()
                .map(|h| {
                    let l1 = Line::from(vec![
                        Span::styled(
                            truncate_width(&h.chat, left_w.saturating_sub(14)),
                            Style::default().fg(Color::Yellow),
                        ),
                        Span::raw(" "),
                        Span::styled(
                            fmt_short(h.create_time),
                            Style::default().fg(Color::DarkGray),
                        ),
                    ]);
                    let l2 = Line::from(Span::styled(
                        format!(
                            "{}: {}",
                            if h.sender.is_empty() { "·" } else { &h.sender },
                            h.snippet
                        ),
                        Style::default().fg(Color::Gray),
                    ));
                    ListItem::new(vec![l1, l2])
                })
                .collect();
            let list = List::new(items)
                .block(Block::default().borders(Borders::ALL).title("搜索结果"))
                .highlight_style(Style::default().bg(Color::Blue).fg(Color::White))
                .highlight_symbol("▌");
            f.render_stateful_widget(list, main[0], &mut self.search_state);
        } else {
            let items: Vec<ListItem> = self
                .filtered
                .iter()
                .map(|&i| {
                    let c = &self.chats[i];
                    let mut spans = vec![
                        Span::styled(
                            truncate_width(&c.display, left_w.saturating_sub(16)),
                            Style::default().add_modifier(Modifier::BOLD),
                        ),
                        Span::raw(" "),
                        Span::styled(fmt_short(c.last_ts), Style::default().fg(Color::DarkGray)),
                    ];
                    if c.unread > 0 {
                        spans.push(Span::styled(
                            format!(" [{}]", c.unread),
                            Style::default().fg(Color::Red),
                        ));
                    }
                    let l1 = Line::from(spans);
                    let preview = if c.is_group && !c.last_sender.is_empty() {
                        format!("{}: {}", c.last_sender, c.summary)
                    } else {
                        c.summary.clone()
                    };
                    let l2 = Line::from(Span::styled(
                        truncate_width(&preview.replace('\n', " "), left_w),
                        Style::default().fg(Color::Gray),
                    ));
                    ListItem::new(vec![l1, l2])
                })
                .collect();
            let title = if self.filter.is_empty() {
                "会话".to_string()
            } else {
                format!("会话 /{}", self.filter)
            };
            let border_style = if self.focus == Focus::Chats {
                Style::default().fg(Color::Cyan)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            let list = List::new(items)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title(title)
                        .border_style(border_style),
                )
                .highlight_style(Style::default().bg(Color::Blue).fg(Color::White))
                .highlight_symbol("▌");
            f.render_stateful_widget(list, main[0], &mut self.list_state);
        }

        // 右栏消息
        let inner_w = main[1].width.saturating_sub(2) as usize;
        let inner_h = main[1].height.saturating_sub(2) as usize;
        self.pane_w = inner_w;
        self.visible_h = inner_h.max(1);

        let (mut lines, starts) = self.build_message_lines(inner_w);
        // 定位居中
        if let Some((ts, lid)) = self.pending_center {
            if let Some((midx, _)) = self
                .messages
                .iter()
                .enumerate()
                .find(|(_, m)| m.create_time == ts && m.local_id == lid)
                .map(|(i, m)| (i, m.local_id))
            {
                if let Some((_, start_line)) = starts.iter().find(|(mi, _)| *mi == midx) {
                    let total = lines.len();
                    let max_scroll = total.saturating_sub(self.visible_h);
                    let want_start = start_line.saturating_sub(self.visible_h / 3);
                    self.scroll = max_scroll.saturating_sub(want_start.min(max_scroll));
                }
            }
            self.pending_center = None;
        }

        let total = lines.len();
        let max_scroll = total.saturating_sub(self.visible_h);
        if self.scroll > max_scroll {
            self.scroll = max_scroll;
        }
        if self.has_more
            && self.scroll > 0
            && self.scroll + self.visible_h + 5 >= total
            && total > 0
        {
            self.pending_load = true;
        }
        let start = total.saturating_sub(self.visible_h + self.scroll);
        let visible: Vec<Line> = lines.drain(start..).take(self.visible_h).collect();

        let chat_title = match &self.current {
            Some(c) => format!(
                "{}{}  [{}]",
                c.display,
                if c.is_group { " [群]" } else { "" },
                total
            ),
            None => "（未选择会话）".to_string(),
        };
        let border_style = if self.focus == Focus::Messages {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let para = Paragraph::new(visible).block(
            Block::default()
                .borders(Borders::ALL)
                .title(chat_title)
                .border_style(border_style),
        );
        f.render_widget(para, main[1]);

        // 底栏
        let help = match self.input_mode {
            InputMode::FilterChats => format!("过滤会话: {}▏", self.input),
            InputMode::SearchAll => format!("搜索关键词: {}▏", self.input),
            InputMode::Normal => match self.focus {
                Focus::Chats => {
                    "↑↓ 选会话  Enter 看消息  / 过滤  s 全局搜索  r 刷新  q 退出".to_string()
                }
                Focus::Messages => {
                    "↑↓ 滚动  PgUp/PgDn 翻页  Home/End 顶/底  Esc 返回列表  s 搜索  q 退出"
                        .to_string()
                }
                Focus::SearchResults => "↑↓ 选结果  Enter 打开并定位  Esc 返回  q 退出".to_string(),
            },
        };
        let footer = if !self.status.is_empty() {
            format!(" {}  |  {}", self.status, help)
        } else {
            format!(" {}", help)
        };
        f.render_widget(
            Paragraph::new(footer).style(Style::default().bg(Color::Black).fg(Color::Gray)),
            chunks[2],
        );
    }

    fn run(&mut self, terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>) -> Result<()> {
        loop {
            terminal.draw(|f| self.draw(f))?;
            if self.pending_load {
                self.pending_load = false;
                self.load_older();
                continue;
            }
            if event::poll(Duration::from_millis(200))? {
                if let Event::Key(key) = event::read()? {
                    if key.kind != KeyEventKind::Press {
                        continue;
                    }
                    if self.handle_key(key) {
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

pub fn run_tui(wx: WeChat) -> Result<()> {
    let mut app = TuiApp::new(wx)?;
    enable_raw_mode()?;
    let mut out = stdout();
    execute!(out, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(out);
    let mut terminal = Terminal::new(backend)?;
    let res = app.run(&mut terminal);
    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    /// 用离屏 TestBackend 模拟按键，验证 TUI 绘制与交互不 panic。
    /// 依赖本机微信数据与密钥（~/.wxread/keys.json），默认忽略，手动运行：
    /// cargo test tui_smoke -- --ignored --nocapture
    #[test]
    #[ignore = "需要本机微信数据与密钥"]
    fn tui_smoke_draw_and_keys() {
        let cfg = crate::config::load(None).expect("config");
        let keys = crate::keys::load_keys_for(&cfg.keys_file, &cfg.state_dir.join("keys.json"));
        if keys.is_empty() {
            eprintln!("跳过：没有密钥，请先运行 wxread init");
            return;
        }
        let cache = crate::cache::DbCache::new(&cfg.db_dir, &cfg.cache_dir, keys);
        let mut app = TuiApp::new(WeChat::new(cache)).expect("new");
        let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
        let key = |code: KeyCode| KeyEvent::new(code, KeyModifiers::NONE);

        terminal.draw(|f| app.draw(f)).unwrap();
        // 进入消息区并翻页滚动
        app.handle_key(key(KeyCode::Enter));
        terminal.draw(|f| app.draw(f)).unwrap();
        for _ in 0..3 {
            app.handle_key(key(KeyCode::PageUp));
        }
        terminal.draw(|f| app.draw(f)).unwrap();
        app.handle_key(key(KeyCode::Esc));
        terminal.draw(|f| app.draw(f)).unwrap();
        // 会话过滤
        app.handle_key(key(KeyCode::Char('/')));
        for ch in "保供".chars() {
            app.handle_key(key(KeyCode::Char(ch)));
            terminal.draw(|f| app.draw(f)).unwrap();
        }
        app.handle_key(key(KeyCode::Enter));
        terminal.draw(|f| app.draw(f)).unwrap();
        // 全局搜索
        app.handle_key(key(KeyCode::Char('s')));
        for ch in "压力".chars() {
            app.handle_key(key(KeyCode::Char(ch)));
        }
        terminal.draw(|f| app.draw(f)).unwrap();
        app.handle_key(key(KeyCode::Enter));
        terminal.draw(|f| app.draw(f)).unwrap();
        if app.focus == Focus::SearchResults {
            app.handle_key(key(KeyCode::Down));
            app.handle_key(key(KeyCode::Enter));
            terminal.draw(|f| app.draw(f)).unwrap();
            terminal.draw(|f| app.draw(f)).unwrap();
        }
        // 退出不触发 panic
        let quit = app.handle_key(key(KeyCode::Char('q')));
        assert!(quit);
        assert!(!app.chats.is_empty(), "应加载到会话");
        assert!(
            app.chats
                .iter()
                .all(|c| !c.username.starts_with("@placeholder")),
            "初始列表不应含折叠占位会话"
        );
        eprintln!(
            "TUI smoke ok: chats={} current={:?} messages={} focus={:?}",
            app.chats.len(),
            app.current.as_ref().map(|c| c.display.clone()),
            app.messages.len(),
            matches!(app.focus, Focus::Messages) as u8
        );
    }
}
