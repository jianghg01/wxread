# wxread 官网（1.0.0）

- 公开访问：`https://jianghg01.github.io/wxread/`
- GitHub 仓库：`https://github.com/jianghg01/wxread`
- 站点分支：`gh-pages`（仓库根目录即本站全部静态文件）

`wxread` 的静态产品官网：单文件 `index.html`（内联 CSS/JS，无构建步骤、无外部字体与 CDN 请求），hash 路由切换首页、使用文档、更新日志、隐私说明；同时生成 `docs/`、`changelog/`、`privacy/` 三个独立入口页供搜索引擎收录。同一目录同时作为公开下载站与 AI Agent 下载入口。

## 目录

```
site/
├─ index.html                                  官网首页（含全部视图与样式、脚本）
├─ docs/index.html                             使用文档独立页（canonical /docs/）
├─ changelog/index.html                        更新日志独立页（canonical /changelog/）
├─ privacy/index.html                          隐私说明与免责声明独立页（canonical /privacy/）
├─ assets/wxread-256.png                       品牌图标 / favicon
├─ assets/og-wxread.png                        1200×630 社交分享图（OG / Twitter）
├─ sitemap.xml                                 站点地图（4 个可收录页面）
├─ googleab1f55ecab3b76ac.html                 Google Search Console HTML 验证文件
├─ wxread20270101indexnowkey.txt               IndexNow 密钥文件
├─ downloads/
│  ├─ wxread-desktop-1.0.0-windows-x64.zip     桌面版（wxread.exe + README.txt）
│  ├─ wxread-cli-1.0.0-windows-x64.zip         CLI / TUI 版（wxread.exe + README-CLI.md）
│  ├─ wxread-agent-1.0.0-windows-x64.zip       AI Agent 版（wxread.exe + SKILL.md + mcp-config.example.json + README.md）
│  ├─ wxread-1.0.0-windows-x64.exe             单文件 exe（全形态内置）
│  └─ checksums.txt                            全部文件 SHA-256
├─ agent.json                                  机器可读清单（版本、下载地址、SHA-256、MCP 配置、安装脚本）
├─ llms.txt                                    给 AI Agent / LLM 的纯文本说明与下载表
├─ agent/
│  ├─ SKILL.md                                 给 AI Agent 的技能说明
│  └─ install.ps1                              下载 + SHA-256 校验 + 解压安装脚本（UTF-8 BOM，兼容 PS 5.1）
├─ robots.txt
└─ .nojekyll                                   GitHub Pages 跳过 Jekyll
```

## 本地预览

直接双击 `index.html`，或在 `wxread` 目录下执行：

```powershell
python -m http.server 8080 -d site
# 打开 http://127.0.0.1:8080/
```

本地测试安装脚本：

```powershell
python -m http.server 8766 --bind 127.0.0.1 -d site
powershell -ExecutionPolicy Bypass -File .\site\agent\install.ps1 -Edition agent -BaseUrl http://127.0.0.1:8766 -InstallDir D:\temp\wxread-test
```

## 页面结构（hash 路由）

- `#/home`：首页（Hero、功能、界面示意、下载与全部版本、AI Agent 自动下载、赞助与支持、三步上手、兼容与边界、隐私、FAQ）
- `#/home?to=download`：全部版本下载（桌面版 / CLI·TUI 版 / AI Agent 版 / 单文件 exe）
- `#/home?to=agent`：AI Agent 自动下载与接入
- `#/home?to=sponsor`：赞助与支持（全功能免费说明、GitHub Sponsors 暂不可用、爱发电入口、微信赞赏二维码、非资金支持）
- `#/docs`：使用文档（快速开始、命令速查、图形界面、AI Agent 接入、数据与缓存、注意事项）
- `#/changelog`：更新日志与后续版本计划
- `#/privacy`：隐私说明与免责声明

## 搜索引擎收录

- `robots.txt` 放行全站并声明 `Sitemap: https://jianghg01.github.io/wxread/sitemap.xml`。
- `sitemap.xml` 列出首页、`docs/`、`changelog/`、`privacy/` 四个可收录页面；后三个为独立静态入口页，首屏直接呈现对应视图。
- 页面已配置 canonical、robots、OG / Twitter 卡片、JSON-LD（Organization、WebSite、SoftwareApplication、FAQPage、WebPage、BreadcrumbList），以及 Google Search Console 与 Bing Webmaster 的 HTML 验证标记。
- IndexNow 密钥为 `wxread20270101indexnowkey`，密钥文件位于站点根目录；部署后将 URL 列表提交到 `https://api.indexnow.org/indexnow`。
- 百度搜索资源平台需在站长后台添加站点并完成验证后，将验证码补入页面 `<head>` 的 `baidu-site-verification` 标记并提交 sitemap。
- 修改 `index.html` 的头部/页脚后，需同步重新生成 `docs/`、`changelog/`、`privacy/` 三个入口页，确保 canonical、标题、描述与相对路径一致。

## 部署到 GitHub Pages

目标地址：`https://jianghg01.github.io/wxread/`（仓库 `jianghg01/wxread`，分支 `gh-pages`，站点文件放在分支根目录；或 `main` 分支 `/site` 目录）。

1. 仓库 Settings → Pages → Build and deployment：Source 选 **Deploy from a branch**，Branch 选 `gh-pages` / 根目录（或 `main` / `/site`）。
2. `agent.json` 内的绝对地址、`llms.txt`、`index.html` 中的 Agent 提示词、安装脚本默认 `BaseUrl` 均按 `https://jianghg01.github.io/wxread` 编写；绑定自定义域名后需全站同步替换该前缀。
3. 更新版本时同步：`index.html` 版本号/文件大小/SHA-256/更新日志、`agent.json`、`llms.txt`、`downloads/` 文件与 `checksums.txt`、`agent/SKILL.md` 与压缩包内 `SKILL.md`。
4. 发布前验证：
   - 检查 `index.html` 内联 JS 语法（Node）与本地资源/锚点完整性；
   - 本地 HTTP 下首页、文档、下载文件与 agent 文件全部 200；
   - 核对 `agent.json`、`llms.txt`、`checksums.txt` 与页面中的文件名、大小、SHA-256 一致；
   - `install.ps1` 在 Windows PowerShell 5.1 实测下载、校验、解压成功。

## 上线说明

- 商业模式：全功能免费、无第三方广告 SDK、无内购；官网与软件内均已开放爱发电（<https://afdian.com/a/jianghg01>）与微信赞赏二维码（`assets/wxread-wechat-reward-qr.png`），GitHub Sponsors 因地区限制暂不可用。
- 开源许可证：MIT，仓库 `main` 分支根目录 `LICENSE`；官网已补充 MIT 许可证入口。
- 界面展示区为 HTML/CSS 还原的界面示意（虚构示例数据），未使用真实聊天截图。
