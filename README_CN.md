# AIClaw

[English](README.md) · **简体中文**

AIClaw 的 Rust Agent 可以在 Windows、macOS、Linux、Android 和 iPhone 上本机运行。桌面端和移动端均使用 Tauri 2 并内嵌内核，会话和模型设置保存在当前设备。使用时无需另行部署 AIClaw 服务。

桌面界面支持简体中文与英文，可在「配置」页切换。手机界面当前使用简体中文。

## 桌面端设置

在 **设置 → 模型服务 → 添加连接** 中选择服务，填写连接所需的信息，并决定是否用于新会话。设置以弹窗打开，当前对话会保留。阿里云百炼按量付费和百炼 Token Plan 分别使用各自的端点与 API Key。可以在服务卡片中添加账号可用的模型。

ChatGPT 和 GitHub Copilot 在浏览器中授权。Copilot 需要本机安装兼容的 [GitHub Copilot CLI](https://docs.github.com/en/copilot/how-tos/copilot-cli/install-copilot-cli)。Vertex AI 使用本机的 [Google Cloud 应用默认凭据](https://cloud.google.com/docs/authentication/provide-credentials-adc)。请在渠道中选择账号可用的模型或部署。

桌面端内置 [Freefall v0.5.0](https://github.com/walidboulanouar/freefall/releases/tag/v0.5.0)。随 AIClaw 启动自动加载，在 **插件** 中可查看实时状态。macOS 14 及以上只需给 AIClaw 开启辅助功能和屏幕录制权限。Windows 和 Linux 为实验性支持，Linux 需要 X11，操作限于点击可访问控件。每次读取指定应用或执行后台操作都需确认。单次读取的画面会发送给模型并保存在会话中。使用支持看图的对话模型时，还可以委托 Freefall 在一个应用内完成多步任务。委托中的画面发送给当前模型，不写入会话历史。

## Agent 执行

开启 **Code Mode** 后，模型可以按需搜索工具、读取参数定义和等待脚本完成。桌面与移动端会显示上下文估算、本轮用量、耗时和已配置的任务预算。Agent 可以归档长工具输出或旧工具图片，原始执行记录仍可查看。桌面命令支持按任务指定等待时间。

## 手机本机 Agent

Android 和 iPhone 客户端把 Rust 内核嵌入 App。会话和模型设置保存在手机上，手机直接请求配置的 HTTPS 模型服务，电脑关机也能使用。从 [Releases](https://github.com/chowyu12/aiclaw/releases) 下载 ARM64 APK 或未签名 iPhone IPA。iPhone 需要为设备签名后安装。 手机和桌面客户端检查更新时优先从 [zhouyimo.cn 官网](https://zhouyimo.cn/) 获取版本和安装包，官网不可用时回退到 GitHub Releases。

打开「设置 → 模型渠道 → 添加」，填写渠道名称、兼容 OpenAI 的 HTTPS 服务地址和 Key，连接后从自动拉取的列表中勾选模型。可设置新对话的默认模型，也可在输入框旁切换当前会话的模型。在「＋」里可以拍照或从相册选图，每条消息最多 4 张。可以同时附上多份 PDF、Office 文档、文本或压缩包，每个文件最大 25 MiB。Agent 可以按页、工作表或压缩包成员读取原件，恢复对话后仍可继续提问。扫描 PDF 可以在附件上填写识别页码，每次合计最多发送四页或四张照片；点回答中的页码引用可查看原页。通过聊天界面审批工具操作、停止任务和恢复历史会话。执行时请保持 App 在前台。手机版工具支持文本编辑、Office 文件、目录搜索和本机时间；电脑操作由桌面端提供。

在「设置 → 多模态、邮箱与技能」中选择图片理解、生图、语音转写及合成模型。生成的图片和音频保存在本机工作区，可以在对话中查看或另存。点发送按钮旁的声波按钮可用系统语音朗读或停止最新回复。邮箱支持多个 IMAP/SMTP 账户，分别测试收发连接，然后选择用于对话的账户。发送邮件前会显示确认框。可导入指令型 SKILL.md，按需启停，并开启 Code Mode 让 Agent 在手机内用 JavaScript 组合已启用的工具。

在「设置 → 联网搜索与 MCP」中可配置 Tavily、SerpAPI 或阿里云 IQS，保存并试搜。添加无需登录的 HTTPS Streamable HTTP MCP 服务后可以查看工具清单，按服务启用、停用或移除。配置在下一条消息生效，已有对话同样适用。

每个对话在本机保存文字、照片和文档草稿。从其他 App 分享到 AIClaw 后，打开手机端选择目标对话。侧栏支持搜索历史消息。任务中断后可以核对已记录的步骤和文件，再决定如何继续。

编译 iOS 版时，生成 Tauri 工程后在 `apps/mobile` 执行 `ruby scripts/configure-ios.rb`。安装到真机时，主 App 和分享扩展的签名描述文件都需要包含 `group.com.aiclaw.mobile` App Group。

从源码构建时，先在仓库根目录执行 `npm ci`。[移动端构建流程](.github/workflows/mobile.yml) 包含 [手机客户端](apps/mobile) 的 NDK、Xcode 构建、签名和模拟器验证步骤。

## 许可证

AIClaw 采用 [个人与商业许可协议](LICENSE)（[中文译文](LICENSE_CN.md)）。
**个人非商业用途免费；企业或其他组织使用须取得付费商业授权。**
企业内部使用、评估、员工为公司工作、个人付费接单及其他商业用途均须授权。
商业授权请[联系维护者](https://github.com/chowyu12/aiclaw/issues)，价格与范围单独约定。
模型及外部服务费用另计。本项目采用带用途限制的自定义源码可见许可。

## 能做什么

- **持久任务**：目标、计划与预算控制，跨重启恢复检查，从指定消息分叉会话，以及内置文本文件工具的差异查看与冲突保护撤销。见 [工作流说明](docs/design/workflows.md)。

- **对话与执行**：模型在本机读写文件、执行命令、调用 MCP 工具。桌面提供默认、严格、全部放行三档。
  默认档位使用当前会话模型单独审查命令和外部工具，低风险操作自动执行，其余或审查失败时请你确认；规则已识别的高风险命令直接请你确认，可信只读工具不调用审核模型。文件工具读写工作区内外文件不审批；严格档位写文件仍需确认。
  审核在已支持的百炼/DeepSeek 端点关闭思考，最多等待 8 秒后转人工；界面分别显示审核与人工确认耗时。每次模型检查仍会增加用量与等待时间，未知端点或仅思考模型不强行切换模式。
  旧桌面默认/无人值守配置迁回默认档位，已有渠道授权不自动扩大；危险命令与凭据路径保护仍生效。上下文撑满前主动压缩。
  输入框右下角的话筒可以语音输入，听写成文字后再发。
- **子 agent**（参照 Codex 的 multi_agents_v2）：说「用子 agent 并行做……」，模型把能并行的
  边角活交给子 agent，自己接着做关键路径上的事；子 agent 做完，结果自动交回来汇总。
  子会话缩进挂在父会话下面、默认折叠。见 docs/design/multi-agent.md。
- **权限同步与输出保护**：切换档位需内核确认后界面才更新，收紧权限从当前轮的下一次工具检查生效，包括 Code Mode 批次内的后续调用。
  放宽权限从下一轮生效。渠道授权单独管理。文件工具的凭据路径保护识别文件系统大小写别名。
  命令预览与完整输出保存前会遮蔽已知敏感环境变量、当前模型密钥和 MCP 配置凭据字段的值；
  不保证识别命令中新生成、编码后的未知秘密，也不覆盖其他工具读取的任意文件内容。
- **常用提示词**：在输入框输入 `/presets` 管理 10 个本地位置，用 `/preset1` 至 `/preset10` 或名称搜索插入。
  选择只插入文本、不自动发送，保留后面的草稿；发送沿用正常队列和权限。
- **MCP 动态发现**：收到工具列表变化通知后，在下一次模型请求前刷新普通模式和代码模式的工具清单。
  失败保留旧清单并短暂退避重试。支持 stdio 通知、HTTP 响应中的 SSE 通知，以及服务端声明支持时的
  Streamable HTTP GET 通知通道；不支持旧版 HTTP+SSE 传输。
- **会话引用**（参照 Codex 的 task mentions）：输入框里打 `@` 选一个会话，模型会先用
  `read_thread` 读它再回答。见 docs/design/thread-references.md。
- **会话管理**：分组、折叠、搜索；归档的会话收进「设置 → 已归档」，可以恢复。
- **定时任务**：每天 / 工作日 / 每周几 / 每隔一段时间 / 只跑一次，到点自动开一个会话去做，
  跑完发系统通知；也可以在对话里直接说「每个工作日 9 点帮我汇总邮件」。
- **对话配置应用**：在桌面会话里通过可编辑卡片配置邮件、搜索引擎、MCP、插件和定时任务。
  密钥在卡片中填写，不回传给模型。见下方「通过对话配置 AIClaw」。
- **Office 文件**：读 Word / Excel / PPT（docx、xlsx、pptx），生成 Word、Excel、PPT，
  在 Word 里精确替换文字、改已有 Excel 里的某几张表。
- **模型服务**：多个 OpenAI 兼容端点（OpenAI、通义、Kimi、OpenRouter、Claude / Gemini
  的兼容入口、自建），各带 Key 与模型清单；会话之间随时切换。Key 加密存在本机配置库里
  （AES-256-GCM，密钥在库旁边的 `secret.key`，0600），不经协议帧、不进日志；
  沙箱对库文件与密钥文件一律禁读。
- **插件**：随应用分发——
  - **邮件**：用你的邮箱列信、读信、存附件、发信、回信；发信每次先确认；公司域名的企业邮箱
    按 DNS 自动找到服务器；
  - **computer use**：截屏 + 鼠标键盘，启用即授权；
  - **微信**：扫码登录，可以连多个号；
  - **企业微信**：智能机器人，可以连多个。

  也能从目录装自己的（技能、MCP server）。外部会话发来的消息先记下等你放行，放行后跑在
  默认无人值守的会话里：需要确认的操作不执行；可为单个外部会话选择「全部放行」，
  允许直接写文件、执行命令。旧会话保持无人值守。已配置的内置只读搜索可直接使用。
- **搜索引擎**：Tavily / SerpAPI / 阿里云 IQS，启用后模型多一个 `web_search` 工具。
- **浏览器**：模型拿到页面上可交互元素的编号列表，按编号打开、点、填、选、滚、抽正文、截图
  （browser-use 那套 DOM indexing 的做法，用 Electron 自带的 Chromium，不装 Playwright）。
  可以用应用自带的窗口，也可以装「AIClaw 浏览器助手」扩展，在你自己的 Chrome / Edge 里、
  用你已有的登录、在后台标签页里操作。打开网址要确认。见 docs/design/browser.md。
- **多模态**：对话之外的四件事各交给一个模型——看图（对话模型不认图时替它读）、
  听写、朗读、画图。在「模型服务」页给模型勾上能力，再到「配置」页各选一个；
  没配的角色对应的工具不会出现在会话里。能力可以一键按 [models.dev](https://models.dev)
  自动标记。百炼（DashScope）的兼容模式只有对话，这三件事内核会自动改走它的原生接口
  （画图选 qwen-image / 万相，朗读选 qwen3-tts，听写选 qwen3-asr）。
- **技能**：技能目录是 `~/.agents/skills`（`npx skills add -g` 装的位置，Codex、Cursor 等也读它），
  一并认 Claude Code、Codex、npm 全局包与插件带来的 `SKILL.md`。模型跑的命令用终端里的
  PATH，nvm / Homebrew 装的命令行工具都找得到。
- **用量**：「设置 → 用量」按天看 token、模型调用、工具与技能。

### 通过对话配置 AIClaw

直接描述想改什么，例如：

- 「帮我配置邮箱，测试通过后启用。」
- 「把默认搜索引擎换成 Tavily。」
- 「添加一个 MCP，我把 JSON 填进配置卡片。」
- 「从本地目录安装插件」或「修改这个插件已有连接的配置」。
- 「每天早上 8 点检查公开项目更新」或「把这个任务改到 9 点」。

助手会先检查当前配置，在对话里打开可编辑卡片，等待你确认或取消。保存复用设置页已有的
管理接口，并反馈保存结果及支持的连接测试结果。密码、授权码、API Key、MCP 请求头和
环境变量从卡片直接交给桌面宿主，模型只收到状态；凭据留空表示保留已有值。

此入口仅供交互式桌面主会话使用。插件从本地目录安装；新建渠道连接和微信扫码仍走设置页。
每张 MCP 导入卡片支持一个服务。工具配置在运行中及自动排队的任务结束后重新挂载，或重新
打开会话时更新；定时任务只在应用运行时执行。保存与测试是分开的操作：测试失败可能已经
保存部分设置，之后取消不会撤销此前已保存的改动。

完整操作范围、OAuth 流程与验证边界见[对话配置使用说明](docs/conversation-configuration.md)。

## 安装

**macOS 一条命令**（下载最新 Release、装进「应用程序」、去掉隔离标记、打开）：

```bash
curl -fsSL https://raw.githubusercontent.com/chowyu12/aiclaw/master/scripts/install-mac.sh | bash
```

Apple Silicon 与 Intel 都认；已经手动下好 zip 的话 `install-mac.sh -l` 直接装
`~/Downloads` 里最新的那个。脚本只做四件事：找包 → 退掉正在跑的 → 替换 `.app` →
`xattr -dr com.apple.quarantine`——包未签名，不去这个标记 Gatekeeper 会拒绝打开。

**Windows**：到 [Releases](https://github.com/chowyu12/aiclaw/releases) 下载
`AIClaw-<版本>-win-x64-setup.exe`，按安装向导确认安装。后续安装到同一位置并覆盖升级，
配置、会话和记忆保留在原用户数据目录。仍提供 `AIClaw-<版本>-win-x64.zip` 便携版。
原 ZIP 用户首次使用安装版后从新快捷方式启动；原解压目录不自动删除。

**Linux**：下载 `AIClaw-<版本>-linux-x64.zip`，解压到任意目录运行。

应用内也会检查新版本：macOS 一键替换并重开；Windows 下载并校验安装包，成功启动安装器后退出，
由用户确认覆盖安装（取消时可重新打开旧版本）。只有 ZIP 的旧 Release 仍下载到「下载」目录。
Linux 保持下载 ZIP 的方式。Windows 安装包目前未签名，系统可能提示发布者未知；SHA256 校验不等同于发布者签名。

## 终端 CLI

在 [GitHub Releases](https://github.com/chowyu12/aiclaw/releases) 下载 `AIClaw-CLI-v<版本>-<平台>.zip`。Apple Silicon Mac 选 `darwin-arm64`，Intel Mac 选 `darwin-x64`，Windows 选 `windows-x64`，Linux 选 `linux-x64`。用 `SHA256SUMS.txt` 校验下载包，解压后把 `aiclaw`（Windows 为 `aiclaw.exe`）放到 PATH 中的目录，再运行 `aiclaw --version` 检查安装。从源码构建 Rust CLI 时，先安装 Rust 工具链，再运行 `make build-cli`。产物在 `build/cli/`。

CLI 的供应商、默认模型和会话历史独立于桌面版。先将 API Key 设置到环境变量 `AICLAW_LLM_KEY`，再添加供应商，用返回的供应商 ID 选择模型。

```bash
aiclaw providers add my-provider --base-url https://api.example.com/v1 --models my-model
aiclaw providers list
aiclaw models list
aiclaw models use --provider 1 --model my-model
```

```bash
aiclaw
aiclaw exec "总结当前项目" --json
aiclaw exec --effort high --verbosity low --memory-reads off --web-search off "审查当前变更"
printf '%s\n' '总结当前项目' | aiclaw exec --json -
aiclaw resume --last
aiclaw resume SESSION_ID
aiclaw exec resume SESSION_ID --json "继续总结"
aiclaw exec resume --last --json "继续总结"
aiclaw sessions list
aiclaw sessions search "项目名称"
aiclaw sessions search "项目名称" --open
aiclaw sessions open aiclaw://sessions/SESSION_ID
aiclaw sessions show SESSION_ID
aiclaw config show
```

聊天、`exec` 和恢复会话时都可以临时覆盖参数。用 `--effort` 设置推理强度，`--verbosity` 设置回答详略，`--service-tier` 选择服务等级。Responses 模型支持 `--reasoning-summary auto|concise|detailed|none`。可用选项取决于模型和服务商。
`--memory-reads on|off` 控制是否自动加入长期记忆，`--web-search on|off` 控制已配置的搜索工具。`--approval` 默认是 `always`，可选 `on-write`、`auto`、`never` 和 `bypass`。`never` 拒绝需要审批的操作，`bypass` 跳过审批。详见 `aiclaw --help`。

`--cwd` 可指定新会话的工作目录，或配合 `--last` 查找该目录的最近会话。按 ID 恢复会使用已保存的工作目录和模型。
`sessions search` 支持按标题、目录或 ID 搜索，带 `--open` 可直接选择结果。`sessions open` 接受会话链接或 ID，可查看归档会话和子 Agent，并列出关联会话链接。交互会话中用 `/open ID_OR_LINK` 查看历史。
`exec resume` 接收提示词，也可用 `-` 从标准输入读取。CLI 的配置和会话保存在
`~/.aiclaw/cli`，可用 `--data-home` 建立不同的 CLI 配置目录。单次运行也可用 `--app-db ~/.aiclaw/aiclaw.db` 复用桌面版的供应商，或用 `AICLAW_BASE_URL`、`AICLAW_MODEL` 和 `AICLAW_LLM_KEY` 直接指定模型。
CLI 的 `config.json` 可添加 `mcpServers`，例如 `{"mcpServers":{"local":{"url":"http://localhost:3000/mcp"}}}`。HTTP MCP 启动失败会提示在标准错误流。声明 Tasks 扩展的服务可返回异步任务。CLI 将阶段变化写入标准错误流，JSON 模式下发送 `tool.progress` 事件。普通调用限时 120 秒，异步任务限时 1 小时。中断后会请求远端取消，实际停止取决于服务端。
`exec --json` 的标准输出每行一个 JSON 事件。供应商返回明确的费用上限范围时，错误事件携带 `error_code`。
交互模式支持工具审批，`exec` 遇到需要用户审批或回答时会以错误退出。按 Ctrl+C 可中断当前轮次。

## 目录

```text
apps/desktop/           Tauri 2 桌面宿主与 Vue 界面
apps/mobile/            Tauri 移动端与原生系统功能
apps/browser-extension/ 「AIClaw 浏览器助手」扩展
packages/agent-client/  内核协议的 TypeScript 客户端
tools/claw-agent-rs/    共享 Rust 内核和独立 CLI
scripts/                冒烟测试、打包、图标、一键安装脚本
docs/                   设计文档；docs/agent-loop.md 改循环前必读
```

## 应用托管的 Python 与 Node.js

macOS（Apple Silicon / Intel）、Windows x64、Linux x64 会在后台准备应用自己的 Node.js 24.22.2（含 npm/npx）和 Python 3.12.16。首次准备需要联网访问 nodejs.org 和 python-build-standalone 的公开 GitHub Release；下载固定版本并校验 SHA256，准备完成后可离线复用。

运行时、含 pip 的持久 Python 虚拟环境、npm 全局包及缓存位于 `~/.aiclaw/runtimes`。命令、技能和 stdio MCP 优先使用这套环境，并保留原有 PATH；不会修改系统安装或 shell 配置。准备期间应用仍可使用，未完成时执行相关工具需要已有系统环境。失败每 30 分钟及下次启动时重试，进度写入诊断日志。额外依赖仍需安装，原生扩展可能需要编译器。这套环境不替代下文的源码构建依赖。

## 开发

安装 Rust 1.100.1（CI 使用的版本）、Node 22.12 或更新版本，以及[当前平台的 Tauri 构建依赖](https://v2.tauri.app/start/prerequisites/)。macOS 安装包要求 macOS 13 或更高版本。

```bash
make dev      # 启动 Tauri 桌面应用，支持 Vue 热更新
make build    # 构建当前平台的桌面应用和安装包
make check    # 检查 TypeScript 并测试 Rust 内核和桌面宿主
```

桌面端、移动端和 CLI 共用 Rust 内核。升级测试用已发布的 v3.15.18 安装包验证旧版原位升级和数据保留。

界面文案在源码里用中文原文 `t("新建对话")`，英文放在 `apps/desktop/src/shared/locales/en/`。
`scripts/test-i18n.ts` 会检查每一处 `t("…")` 都有英文。系统提示词和工具说明直接用英文编写。

数据目录：`~/.aiclaw/`（`aiclaw.db` 应用库、`plugins/` 插件、`memory.md` 全局长期记忆）；
技能在 `~/.agents/skills`。系统配置目录下的 `aiclaw/agent-home` 保存桌面会话数据，
`com.aiclaw.desktop/desktop-preferences.json` 保存桌面偏好。
记忆分两层：跟项目无关的进全局 `memory.md`，某个项目的约定与踩过的坑记在
`<工作区>/.aiclaw/memory.md`，跟着仓库走，`remember` 工具有工作区时默认记这里。

## 会话控制与记忆导入

- 点击停止会作废已排队的自动唤醒。稍后到达的子 Agent 结果保留在邮箱中，直到用户明确继续或派发新任务。
- 取消 MCP 调用时，stdio 和 HTTP 传输尽力发送对应请求的 `notifications/cancelled`，其他调用仍可复用连接；远端是否停止工作取决于服务端支持。
- 上游返回 `model_not_found` 错误码时直接停止重试，包括流式错误，并保留原始错误说明。
- 模型服务默认采用自动接入策略：OpenRouter 按网关统一协议调用，OpenAI/Azure 直连依据有来源的模型规则路由，Claude/Gemini 使用原生协议；未知兼容网关沿用 Chat Completions。服务与模型协议覆盖放在高级设置，普通用户无需逐模型配置。已有会话从下一次采样采用最新服务配置，进行中的请求保留原快照。OpenRouter 模型清单中的明确能力元数据会自动缓存，缺失字段保持未知；已知不支持的能力在发请求前提示。原生推理状态仅向同一服务、协议、地址和模型重放。详见[模型服务设计](docs/design/model-services.md)。
- 桌面对话的模型菜单可为当前会话选择推理强度：模型默认、low、medium、high。保存成功并收到内核确认后才更新选项，从下一次模型请求生效，包括执行中轮次的下一次采样。应用默认档位作为偏好，仅在确认模型支持时发送；能力未知或不支持时采用模型默认，保存值不变。会话中手动选择的档位会持久化为显式覆盖，被拒绝时报告错误并保留配置；“模型默认”不发送协议专用推理参数。
- 在「设置 → 记忆」的全局或工作区卡片点击「导入记忆」，选择 UTF-8 文本或 Markdown 文件，勾选条目、检查合并预览后确认保存。只按文本去重，语义冲突需人工检查；保留原记忆，拒绝覆盖并发修改，每份最多 32 KiB。新建或重新打开会话时加载，不自动扫描其他应用的数据目录。

## 打包与发布

本机运行 `make build` 构建当前平台的 Tauri 桌面安装包。在 GitHub Actions 手动运行
**Desktop Release** 时，默认验证 Rust 内核和界面，并构建未签名的桌面测试包。
启用 `tauri_signed_candidate` 可验收签名桌面候选包，同时启用 `tauri_full_candidate`
可验收完整的发布文件。

推送带注释的 `v*` 标签会运行完整验收并发布 macOS arm64/x64、Windows x64 和 Linux x64 的
Tauri 安装包、Rust CLI ZIP、Android APK、未签名的 iOS IPA 和 `SHA256SUMS.txt`。
标签注释作为发布说明。

官网发布任务按 GitHub Release 的 SHA-256 校验文件，将桌面、CLI 和移动端安装包上传至上海 OSS 的 `goaiclaw/releases/<tag>/`。所有文件公开可读并通过校验后才写入该版本的 `manifest.json`。网站同步任务核对这份清单后更新 `/downloads/latest.json` 和首页，桌面与 CLI 包直连 OSS。APK 和 IPA 由 `zhouyimo.cn` 从同地域 OSS 内网流式转发，网站无需保存安装包。可以在 Actions 的 **Publish release to zhouyimo.cn** 中指定已发布的稳定标签重试。

上传使用仓库 Secrets `AICLAW_OSS_ACCESS_KEY_ID`、`AICLAW_OSS_ACCESS_KEY_SECRET`，为发布前缀授予 GetObject、PutObject；若对象默认私有，还需要 PutObjectAcl 以公开已校验的发布文件。网站使用 `scripts/sync-release-mirror.py 下载目录 首页路径` 定时同步公开清单。

如果 OSS 桶已开通传输加速，可以将 GitHub Actions 仓库变量 `AICLAW_OSS_TRANSFER_ACCELERATION` 设为 `true`，让发布任务通过加速域名上传。传输加速单独计费，下载地址和校验流程保持原样。

OSS 清单发布成功后，流水线通过 HTTPS POST 调用 `https://zhouyimo.cn/api/releases/refresh`。请求体为版本标签（例如 `v3.15.10`），请求头为 `Authorization: Bearer <token>`。将官网服务使用的令牌配置在 GitHub Actions 仓库 Secret `AICLAW_RELEASE_API_TOKEN` 中。官网核对 GitHub 和 OSS 清单后更新首页及版本信息，重复请求可安全重试。
在 Windows 上运行 `make build` 可生成 NSIS 安装包并进行原生安装验收。

未选择工作区时，新会话默认使用用户 Home 下的 `aiclaw` 目录（自动创建）。手动选择的工作区优先；将工作区设为空会恢复此默认目录，已有会话保留原工作区。

侧边栏支持独立项目：点击“新建项目”，设置名称及多个工作区目录。项目下可选择新会话的执行目录；未配置目录默认使用 `~/aiclaw`。项目设置不会修改已有会话目录或搬动文件；会话可移入其他项目，移除项目会保留会话和文件。

### 提问与网络诊断

提问卡片支持安全的行内 Markdown，提交时保留原始选项值。问题正文可打开 HTTP(S) 链接，选项不包含可点击链接或文件操作。设置中的「网络专项诊断」仅向已配置的模型服务发送有时限的 `GET /models`，展示实际观察到的 DNS/TCP/TLS 阶段与 HTTP、模型目录结果，不发送生成请求。模型未列出或不支持 `/models` 不代表无法生成；不跟随重定向，报告不包含凭据和响应正文。

冷恢复保留与模型配置匹配的输入用量；旧记录和分叉使用本地估算判断压缩，不把估算冒充上游用量。归档、删除和关闭内核会作废尚未完成的恢复。内核中多个会话追加记忆时串行处理，使用独立临时文件原子替换，并限制读取为 32 KiB。

聊天回复中的命令可点击“运行命令”直接在系统 Shell 执行，使用当前会话工作区，不经过沙箱或额外审批；支持实时输出与停止。输出仅在当前应用进程中保留，不支持交互式输入。
