# wxread

> 当前版本：**1.0.0**（Windows x64）｜官网：<https://jianghg01.github.io/wxread/>｜GitHub：<https://github.com/jianghg01/wxread>

本地微信聊天记录阅读器（Rust）：离线解密本机微信 4.x 的 SQLCipher 数据库，核心推荐 **CLI / TUI / MCP**（面向 AI Agent 与脚本操作），同一 `wxread.exe` 内置图形界面与单文件快照，用来查看会话、聊天记录、搜索、统计、导出。

- 下载：官网 <https://jianghg01.github.io/wxread/#/home?to=download>（CLI 版为核心推荐；AI Agent 版附 `SKILL.md` 与 MCP 配置示例；桌面版与单文件 exe 为备用）
- AI Agent 自动安装：<https://jianghg01.github.io/wxread/agent.json>、<https://jianghg01.github.io/wxread/llms.txt>、<https://jianghg01.github.io/wxread/agent/SKILL.md>、<https://jianghg01.github.io/wxread/agent/install.ps1>

## 赞助与支持

全部功能免费：不设付费墙、不卖功能、不接第三方广告 SDK、不收集聊天数据。赞助完全自愿，不影响任何功能，也不提供付费特权。

- 爱发电：<https://afdian.com/a/jianghg01>（按月赞助 ￥10/月，或自选金额）
- 微信赞赏：<https://jianghg01.github.io/wxread/#/home?to=sponsor>（页面内扫码；赞助完全自愿，不影响任何功能）
- 官网赞助入口：<https://jianghg01.github.io/wxread/#/home?to=sponsor>
- 软件内：图形界面侧栏有本地静态“赞助 wxread”入口，默认不发起任何网络请求；只有主动点击安全的 https 链接时，才会通过系统浏览器打开外部页面。
- 配置：软件内置配置为 `sponsor.json`，后端通过 `/api/sponsor` 输出并过滤非 https 链接；官网区块位于 `site/index.html`。
- 非资金支持：在 GitHub 提交 Issue 反馈问题、建议适配的微信版本，或把 wxread 分享给需要本地备份与检索聊天记录的朋友。

- **不联网、不登录、不发送消息**：不实现微信私有协议，不逆向登录流程，只用本机已登录的微信数据文件与数据库密钥离线解密。
- 全部逻辑在本机完成：数据目录与密钥默认存于 `%USERPROFILE%\.wxread\`。
- 程序图标：`assets/wxread.ico`（多尺寸 16–256px）与 `assets/wxread-256.png`，构建时由 `build.rs` 通过 `winresource` 嵌入 exe 与网页 favicon。
- 图形界面左下角“账号”按钮（或点击底部数据路径）会自动扫描本机 `xwechat_files\*\db_storage` 下的全部微信账号，显示最近活跃时间与密钥就绪状态，点击即可切换账号并记住选择，无需命令行 `--db-dir`。

## 它是怎么工作的

1. 微信 4.x 的 `db_storage` 下 `.db` 文件是 SQLCipher 4 加密库（页大小 4096，AES-256-CBC + HMAC-SHA512 校验）。
2. `wxread init` 收集 `db_storage` 内所有 `.db` 的 salt（页 1 前 16 字节），从以下来源拿候选密钥并用 `HMAC-SHA512(page1[16..4032] + LE u32(1)) == page1[4032..4096]` 校验：
   - 已有的 `~/.wxread/keys_<账号>.json`（或旧版全局 `~/.wxread/keys.json`）；
   - `~/.wechat-cli/all_keys.json`（若本机装过 wechat-cli，直接复用其已提取的密钥）；
   - Windows：扫描 `Weixin.exe` 进程内存，兼容明文 `x'<64hex>'`、微信 4.1+ 的 99 字节 32 字节循环 XOR 混淆 `x'<64hex_key><32hex_salt>'`（解混淆后按 hex 解码），以及内存中与已知 DB salt 邻接/对齐的 32 字节 raw key。
3. 访问某个库时，按库缓存在 `~/.wxread/cache/*.db` 明文 SQLite（带 mtime 失效判断，原库更新会重新解密）。
4. 读 `session.db` 的 `SessionTable` 得到会话列表；读 `message_N.db` 的 `Msg_<md5(wxid)>` 表得到消息；`WCDB_CT_message_content=4` 的内容用 zstd 解压；群消息按 `wxid:\n内容` 拆出发送者；`contact.db` 解析备注/昵称。

## 构建

```powershell
cargo build --release
# 产物：target\release\wxread.exe
```

需要 Rust（stable，edition 2021）和 MSVC BuildTools（`rusqlite` bundled 编译 SQLite）。

## 使用

> 直接双击 `wxread.exe` 即可打开图形界面（现代 GUI 窗口，不等同于终端 TUI）；若还没初始化或启动失败，控制台会停住并提示原因。启动成功后会自动隐藏独占弹出的控制台窗口。

首次（需要本机已登录电脑版微信，且至少运行过一次；数据目录自动探测或 `--db-dir` 指定）：

```powershell
wxread init
# 或：wxread init --db-dir "D:\WeChatData\xwechat_files\<账号目录>\db_storage"
```

日常命令：

| 命令 | 作用 |
| --- | --- |
| `wxread` / `wxread gui` | 打开图形界面（默认；`--no-open` 只起本地服务，`--port N` 指定端口） |
| `wxread tui` | 终端交互式阅读：左会话列表、右消息流，支持过滤、全局搜索、命中定位、加载更早消息 |
| `wxread mcp [--db-dir <目录>]` | 启动本地 stdio MCP（Model Context Protocol）服务，向 AI Agent 提供 12 个只读工具；不监听端口、不联网 |
| `wxread sessions [--limit 20] [--all] [--json]` | 最近会话列表（默认过滤 `@placeholder` 折叠项） |
| `wxread history "联系人/备注/昵称/群名/wxid" [--limit 50] [--offset 0] [--start 2026-12-01] [--end 2026-12-31] [--type text|image|voice|video|sticker|location|link|file|call|system] [--media] [--json]` | 单聊/群聊消息记录，按时间升序返回，`--offset` 翻页；`link` 对应基础类型 49 的全部应用消息，`file` 只取其中文件子类型（sub_type=6） |
| `wxread search "关键词" [--chat 对象] [--limit 30] [--start ...] [--end ...] [--type ...] [--json]` | 全局或单会话全文搜索（含 zstd 压缩内容），按时间倒序 |
| `wxread contacts [--query 关键词] [--limit 100] [--json]` | 联系人/群列表 |
| `wxread stats "对象" [--start ...] [--end ...] [--json]` | 消息总数、类型分布、发送者 TOP10、24 小时分布 |
| `wxread export "对象" [--format md|txt|json] [--output 文件] [--start ...] [--end ...] [--limit 500] [--media]` | 导出聊天记录（`--limit 0` 导出全部）；不指定 `--output` 打印到标准输出 |
| `wxread members "群名" [--json]` | 群成员列表（群主排最前，含备注/昵称/wxid） |
| `wxread unread [--limit 50] [--json]` | 未读会话列表 |
| `wxread new-messages [--json]` | 增量新消息：首次返回未读会话并记录状态（`~/.wxread/last_check.json`），之后只返回比上次更新的会话 |
| `wxread favorites [--limit 20] [--type text|image|article|card|video] [--query 关键词] [--json]` | 微信收藏列表与搜索 |
| `wxread clear-cache` | 删除 `~/.wxread/cache` 明文缓存 |

全局参数 `--db-dir <目录>` 可覆盖自动探测的数据目录（例如多账号切换）。

### AI Agent（MCP）与多形态分发

同一个 `wxread.exe` 内置桌面 GUI、CLI、TUI、独立快照与 MCP 服务，官网按使用形态提供三个压缩包与单文件 exe 下载（桌面版、CLI/TUI 版、AI Agent 版、单文件 exe），并提供机器可读清单让 AI Agent 自动下载、校验并接入：

- `wxread.exe mcp`：本地 stdio MCP 服务（换行分隔 JSON-RPC 2.0，无新增依赖），只读工具：`status`、`list_accounts`、`list_sessions`、`search_messages`、`get_history`、`get_stats`、`list_members`、`list_unread`、`list_favorites`、`list_contacts`、`export_chat`、`create_snapshot`。工具内部复用自身 CLI 子命令并捕获输出（CREATE_NO_WINDOW），不会污染协议 stdout。
- MCP 客户端配置：`{"mcpServers":{"wxread":{"command":"C:\\...\\wxread.exe","args":["mcp"]}}}`；`--db-dir` 传给 `wxread.exe --db-dir <目录> mcp` 可固定账号或快照。
- 站点根目录：`site/agent.json`（版本、下载地址、SHA-256、大小、MCP 配置、安装脚本）、`site/llms.txt`、`site/agent/SKILL.md`、`site/agent/install.ps1`（读取清单、下载、SHA-256 校验、解压到 `%LOCALAPPDATA%\wxread`，UTF-8 BOM 兼容 Windows PowerShell 5.1）。
- 源码：`src/mcp.rs`；版本 1.0.0。

### 图形界面功能

- 界面形态：纯 Rust 本机 HTTP 服务（只监听 `127.0.0.1` 随机端口 + 会话 token）+ 内嵌单页前端，用 Edge 的应用窗口（`msedge --app=`）打开，无网络依赖、无额外运行时。
- 左侧：会话列表（头像、最后消息、时间、未读角标）、会话/未读两个标签页、会话类型筛选（全部/群聊/私聊/公众号，可与搜索、未读页叠加）、本地筛选；回车触发全局消息搜索并高亮关键词，点击结果定位到原消息（含系统消息）并高亮。
- 「搜本聊」：只搜索当前会话内的消息，左侧显示范围提示与命中结果，点结果定位后仍保留搜索上下文。
- 右侧消息流：按天分隔、发送者头像/时间/消息类型标签、自己的消息绿色气泡、系统/撤回居中显示；同一人 3 分钟内的连续同类消息自动合并紧凑显示；悬停消息可一键复制正文；正文里的 http(s) 链接可直接点击；上翻后右下角出现「回到最新」悬浮按钮。
- 阅读设置（顶部 `Aa`）：正文字号（小/标准/大/特大）与消息间距（紧凑/舒适/宽松）实时切换；自动记住上次打开的会话与阅读设置。
- 顶部操作：群标题自动显示群成员人数；群成员抽屉（群主标记）、聊天统计（总数/类型分布/活跃发送者 TOP10/24 小时分布）、导出 Markdown / 文本 / JSON。
- 导出弹窗：可选当前会话或多个会话（弹窗内搜索、按群聊/私聊/公众号筛选、全选匹配项/清空/勾选计数），按 13 组消息类型精确筛选（文本、图片、链接、文件、语音、视频、表情、名片/小程序/视频号/引用、位置、通话、系统/撤回、其他），可设起止日期、格式、每会话条数上限（500/2000/全部）与附带图片/视频/语音/文件本地路径；实时摘要，失败给出具体原因；多会话文件名 `聊天记录_多会话N个_YYYYMMDD.ext`，单会话为 `聊天记录_<会话名>_YYYYMMDD.ext`。
- 收藏弹窗：按类型（文本/图片/文章/名片/视频号）筛选 + 关键词搜索。
- 左下角“退出”按钮会干净结束本地服务进程；直接关掉窗口后，服务在 10 分钟无请求后自动退出。`服务号` 聚合入口会给出说明（微信不在该会话保存独立消息）。
- 支持 `?chat=<username>` 直接打开指定会话（本机地址栏使用）。

### TUI 按键

- 会话列表：`↑/↓` 或 `j/k` 选会话，`PgUp/PgDn` 翻 10 个，`Home/End` 首尾，`Enter/→/l/Tab` 进消息区，`/` 输入关键字过滤会话（实时），`s` 全局搜索，`r` 刷新，`q` 退出。
- 消息区：`↑/↓` 或 `j/k` 滚动，`PgUp/PgDn` 整页，`Home/g` 顶部，`End/G` 底部，`Esc/←/h/Backspace/Tab` 回会话列表，`r` 刷新当前会话，`s` 全局搜索；滚到接近顶部自动加载更早的 80 条。
- 搜索结果：`↑/↓` 选结果，`Enter` 打开对应会话并定位（高亮 `◀ 定位`），`Esc` 返回。

### 数据目录

- `%USERPROFILE%\.wxread\config.json`：上次使用的 `db_storage` 目录。
- `%USERPROFILE%\.wxread\keys_<账号>.json`：按账号隔离的已校验密钥（`db 相对路径 -> 32 字节密钥`；不同微信账号密钥不同，互不覆盖）。旧版全局 `keys.json` 保留为兼容回退：账号专属文件不存在时读取它。
- `%USERPROFILE%\.wxread\cache\*.db`：解密后的明文 SQLite 缓存（约等于 message 库大小，建议不使用时 `wxread clear-cache`，或别把该目录分享给他人）。
- `%USERPROFILE%\.wxread\image_keys.json`：图片密钥缓存（按账号目录保存，探测成功后写入；图片密钥由微信配置数字与本人 wxid 派生并用真实 `.dat` 校验）。
- `%USERPROFILE%\.wxread\snapshots\`：图形界面/命令行“快照”生成的独立归档（默认位置）。
- `%USERPROFILE%\.wxread\tools\silkdec.exe`：内置语音 SILK 解码器释放位置（随 exe 内嵌分发）。
- `%USERPROFILE%\.wxread\last_check.json`：`new-messages` 的增量状态（上次各会话的最后消息时间戳；删除可重置）。

## 附件预览、独立快照与 HTML 导出

- **图片解密预览**：图形界面在消息气泡内直接显示图片缩略图，点击进入灯箱放大，Esc/点击遮罩关闭；命令行 `wxread image-key [--code <数字>]` 探测并缓存图片密钥，`wxread media <file.dat> -o out.jpg` 解密单个 `.dat`。
- **语音播放**：语音气泡内嵌播放器，通过 `/api/media` 从 `VoiceInfo` 取 SILK 数据解码为 WAV。
- **独立快照**：`wxread snapshot [--output 目录] [--with-media]` 或界面顶栏“快照”按钮，把明文 SQLite（及可选 `msg/` 附件目录、图片密钥）归档到独立目录；之后用 `wxread --db-dir <快照>\db_storage sessions/gui` 即可不依赖微信密钥离线打开。
- **会话内查找**：顶栏“查找”或 Ctrl+F 打开查找条，输入关键词实时高亮并显示 `当前 / 总数`，Enter/Shift+Enter 或按钮上下跳转，Esc 关闭（范围为当前已加载的消息）。
- **HTML 富文本导出**：导出格式新增 `html`，单文件内嵌样式、日期分组、聊天气泡与多会话顶部导航；图片解密后以 data URI 内嵌（单张上限 6MB、每次最多 300 张，失败降级为文字）。

## 已实现的消息类型渲染

文本（1）、图片（3）、语音（34，显示秒数）、名片（42）、视频（43，显示时长）、表情（47）、位置（48）、应用消息（49：链接 5、文件 6、引用 57 带被引用内容、小程序 33/36、聊天记录 19、视频号 51/52 等）、通话（50，状态文案）、系统消息/撤回（10000/10002，解析 `sysmsg` 的 `revokemsg` 替换文本为 `xxx 撤回了一条消息`）。未知类型显示 `[其他]`，`type_label` 文本为 `type=N`。

## 已知限制

- 仅做离线阅读，不实现微信协议、不登录、不发送、不自动回复。
- Windows 内存密钥扫描支持微信 4.1+（WCDB 对 `x'<64hex_key><32hex_salt>'` 的 32 字节循环 XOR 混淆、salt 邻接 raw key），已在微信 4.1.15.13 上实测当前登录账号 20/20 个库全部命中；微信登录态变更导致密钥轮换时，保持微信运行重新 `wxread init` 即可。
- 图片解密依赖当前登录微信账号：`wxread image-key` 从已登录的 Weixin.exe 内存/kvcomm 取配置数字并用真实 `.dat` 校验；若 wxread 指向的是未登录的旧账号，界面会退回显示 `[图片]`，文字记录与导出不受影响。视频仅支持明文 `.mp4` 在线播放，加密视频显示占位提示。
- 微信 4.x 部分图片解密后是 `wxgf` 私有格式（内嵌 HEVC 码流），`wxread media`/Web UI 会自动调用本机 `ffmpeg` 取首帧转为 JPG（找不到 ffmpeg 时提示安装；可用 `WXREAD_FFMPEG` 指定路径）。
- 语音从 `message/media_*.db` 的 `VoiceInfo` 表读取并按消息 `local_id + create_time` 匹配，用内嵌 `silkdec.exe` 解码为 24kHz WAV；极少数已过期清理的语音会提示不可播放。
- 非 Windows 平台（macOS/Linux）无内存扫描实现，只能导入已有 `keys.json` 或打开明文快照。
- 仅适配微信 4.x 目录结构（`xwechat_files/<账号>/db_storage`、`Msg_<md5>` 表、`Name2Id` 映射）。

## 测试

```powershell
cargo test                          # 22 项通过、1 项需本机数据的冒烟默认忽略：加解密、类型拆分、消息渲染、时间解析、收藏摘要、快照明文历史与本人识别、密钥文件回退、密钥合并、4.1+ XOR 密钥解混淆、附件目录缓存失效、.dat 图片解密、图片密钥派生、HTML 转义、赞助配置过滤
cargo test tui_smoke -- --ignored   # 离屏 TestBackend 模拟按键的 TUI 冒烟（需要本机数据与密钥）
cargo fmt -- --check                # 格式检查
cargo clippy --release --all-targets # 静态检查（0 警告）
```

1.0.0 发布前已在 Windows + 微信 4.1.15.13 环境完成离线实测：`init` 密钥扫描、会话/历史/搜索/统计/导出、TUI、无头图形界面 API、浏览器交互、HTML 导出，以及双账号图片与视频读取、切换账号、明文快照无密钥离线打开。详细兼容范围见 [ROADMAP.md](ROADMAP.md)。

## 许可证

本项目采用 MIT License，详见 [LICENSE](LICENSE)。


