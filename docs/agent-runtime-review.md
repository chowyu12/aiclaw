# AIClaw Agent 架构调整与复测

本轮以 `6d945af` 为代码基线。桌面端、移动端和 CLI 继续调用同一个 Rust Runtime，未改变 JSON-RPC 消息格式。

## 2A 轮次与工具结果

`turn.rs` 从 5,327 行变为 1,466 行，保留轮次编排和共享状态。请求准备、工具注册、模型采样、上下文整理、工具执行、Code Mode、宿主工具、命令、文件、媒体和持久化各有独立模块。直接调用和脚本子调用通过同一个 ToolResult 传递失败状态、结果指纹、用量和预览。非零命令状态计为工具失败，同时保留 stdout 和 stderr 供脚本判断。

## 2B 宿主能力

`Runtime::capabilities()` 根据已注册服务生成能力上限。文件、技能目录、内嵌 Code Mode 和多模态由共享内核提供。浏览器、桌面控制、命令、MCP、定时任务和渠道取决于宿主。没有给 CLI 或移动端新增桌面命令权限。模型目录和执行入口共用能力检查。插件启用状态、审批、工作区和模型能力仍须分别满足。外部会话只保留原来的受限工具。

## 3A 持久化与归档

每批结果和首条待合并序号在同一事务中写入。恢复时按会话及序号将 transcript 尾部接到工作快照。整理、压缩或轮次结束时，更新 sessions.messages 的触发器在同一事务清掉对应游标。历史仍可从 transcript 完整查询。检查点不代表运行中全部消息，读取工作上下文应使用 context::snapshot。

新归档按正文及完整性标记去重。读取仍要求会话内的随机句柄，派生只复制所选历史引用。删除最后一个引用时回收对象。旧内联归档继续可读。旧版程序无法解析新对象引用，测试降级前应备份会话数据库。

| 对比项 | 原逻辑 | 本轮 |
| --- | ---: | ---: |
| 64 批各约 4 KiB，期间无压缩，完整快照写入次数 | 64 | 1 |
| 同一组快照 JSON 累计字节数 | 8,571,149 | 263,735 |
| 相同大输出 4 次，完整派生及首条派生各一次，删除源后保留 5 个句柄 | 5 份正文 | 1 份正文 |

旧快照量按每轮完整序列化相同记录计算，新快照量通过 SQLite 测试触发器记录。约 96.9% 的减少只针对快照 JSON，未计入 transcript、索引、WAL 或文件系统开销。测试还验证了重开、事务回滚、会话隔离、快照替换以及最后引用回收。

## 3B Freefall

简单点击和观察优先直接执行，明确的单应用连续动作优先委托 Brain。解释、否定歧义或跨应用场景保留选择。路由不调用分类模型。已下发而未确认的委托在当前轮次内阻止切换路径重试。直接操作需要同一应用的新观察才能继续。

macOS 桥接层提供控件状态及仅在本机比较的输入、选项和窗口标题摘要。可以在目标末尾使用 `Expected AX: {"kind":"checked","title":"Sync","checked":true}` 指定明确结果。支持开关、选中标签、下拉选择、输入、搜索及窗口出现或消失。控件重名、树截断、状态缺失、结果冲突或原生桥接未提供证据时不走本地成功捷径。私有字段在交给 Brain 和生成模型增量前剔除。原有的截图与操作审批继续生效。

模拟开关用例执行一次点击，两次规划后由本机核验，省下一次独立视觉核验。测试使用模拟模型和桌面帧，无法推算真实任务完成率或线上 Token 降幅。

## 复测命令

在 tools/claw-agent-rs 下执行

```sh
cargo test --locked --lib durable_tail -- --nocapture
cargo test --locked --test tool_turn continuity:: -- --nocapture
cargo test --locked --test tool_turn desktop_task::
cargo test --locked --no-fail-fast
```

在项目根目录执行

```sh
node scripts/build-freefall.mjs --dev
codesign --verify --strict apps/desktop/src-tauri/freefall/libAIClawFreefall.dylib
cargo check --locked --manifest-path apps/desktop/src-tauri/Cargo.toml
cargo check --locked --manifest-path apps/mobile/src-tauri/Cargo.toml
```
