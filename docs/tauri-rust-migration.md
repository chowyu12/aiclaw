# 桌面 Tauri 2 与 Rust 内核迁移

保留桌面 Vue 界面与客户端协议。桌面由 Tauri 2 提供窗口和系统集成，CLI 通过 Rust app server 的 stdio JSON-RPC 调用内核，移动端继续把内核嵌入手机本机。参考 OpenAI Codex 的 app-server、协议、内核和持久化分层，沿用 AIClaw 当前的数据目录、会话和配置协议。

## 功能对照

| 范围 | 迁移状态 | 发布前验证 |
|---|---|---|
| 桌面宿主 | Tauri 迁移构建复用现有 Vue，对接 Rust 会话列表、历史、文本发送和停止，含会话模型切换、推理设置和原生工作区目录选择；其余宿主能力待迁移 | macOS、Windows、Linux 启动，验证窗口、菜单、文件选择和预览、更新、系统通知及权限 |
| 会话与存储 | Rust 可读取现有 SQLite 库的普通和归档会话列表，并支持重命名、归档、恢复会话树、读取历史时间线、新建会话与恢复会话配置 | 比较旧库的普通、归档、派生会话及时间戳，验证更多旧版工具摘要、打开正文、续聊、编辑、恢复、删除、搜索及异常中断后重启 |
| 模型与执行 | Rust stdio 已支持 Chat Completions、Responses、Anthropic Messages 与 Gemini 的流式文本回复、视觉模型图片输入、图片存档和续聊、设备时间、请求去重和按轮次中断，可新增、编辑、删除模型服务，按供应商 ID 读取现有配置及加密凭据。可从这四类端点拉取模型清单，缓存服务明确报告的能力。公共目录自动能力标记、独立视觉模型回退、图片生成、音频和文档、推理状态回传、工具调用与历史、排队转向和重启恢复待迁移 | 各供应商、流式回复、重试、取消、投递去重、上下文压缩、跨天时区和自动化任务 |
| 工具与审批 | 待迁移 | 文件和文档、语音及多模态、浏览器及桌面控制、工作区权限和用户审批、子 Agent、技能及 Code Mode |
| MCP 与渠道 | 待迁移 | MCP 发现、真实连接、认证、会话挂载及测试，搜索服务、邮件和消息渠道配置与执行 |
| 移动与 CLI | 待迁移 | Android、iOS 本机桥接及权限，CLI 交互和非交互模式、结构化输出、打断与恢复 |
| 分发 | 待迁移 | 各平台构建签名、现有安装升级、GitHub Release、OSS 校验清单与官网版本同步 |

## 验证方式

- Rust 内核用 `cargo test --locked --manifest-path tools/claw-agent-rs/Cargo.toml` 验证兼容性。
- 桌面宿主用 `npm run build:renderer:tauri -w @aiclaw/desktop` 生成界面资源，再用 `cargo check --locked --manifest-path apps/desktop/src-tauri/Cargo.toml` 检查 Tauri 工程。
- 迁移过程中用旧内核与 Rust 内核读取同一份测试库，比较 JSON-RPC 结果。添加写入后，用旧版应用产生的测试库副本验证读写、升级和回退。
- 发布验收覆盖现有入口、自动化测试、真实安装包和升级。桌面、移动与 CLI 全部切换后，移除 Go 源码、构建任务及发布依赖。
