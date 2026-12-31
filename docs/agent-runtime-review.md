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

## 5A、5B、5C（基线 3b95eb0）

### 5A 采样与工具批次

流式文本、推理摘要和中断由 SamplingAttempt 处理。工具调用按模型返回顺序进入同一批次，普通刷新和延迟挂载 MCP 共用目录更新逻辑。SampleLog 在继续采样前一次性提交助手消息、配对的工具结果及用量。主动暂停标记为已完成，中断保留待核实状态。主循环文件从 1,438 行降到 1,312 行，部分代码移入 batch.rs 和 sampling.rs。

### 5B 按需展示工具

每次构建目录时按词匹配英文提示，保留连字符和下划线，按类别计算一次预加载条件。明确工具名、目标状态、引用、前一轮 Office 操作和已加载工具仍参与选择。未展示的工具可由 tool_search 或 tool_describe 加载，范围受宿主和权限限制。

### 5C Freefall 由模型选择路径

本节更新 3B 的路由规则。去掉基于引号、否定词、动作数量和连接词的强制分流。宿主提供 Brain 且当前模型可看图时，模型可以在直接观察、单步操作、单应用多步委托之间选择。没有新增分类请求。规划与命令审查复用同一会话的无工具客户端，各自独立构造输入。审批、目标校验、未确认操作防重放和本地 AX 核验仍在执行层。移动端与 CLI 复用主循环、目录和能力检查，未注册桌面宿主时不暴露 Freefall。

### 同输入对比

在独立副本运行同一套 18 项回放。基线通过 16 项，未通过的新断言分别检查三端误加载和多步桌面指令可选路径。新版本全部通过。两版都有 85 次主模型请求，按 AIClaw 本地估算器累计每次请求的 tools 字段。

| 指标 | 3b95eb0 | 优化后 |
| --- | ---: | ---: |
| 全部回放的工具定义估算 Token | 98,328 | 94,988 |
| 三端预加载与查询，12 次请求 | 20,148 | 16,814 |
| Freefall，29 次主请求 | 25,990 | 25,984 |
| 其中明确多步桌面操作，2 次主请求 | 1,312 | 1,792 |
| 主动整理和超窗恢复长任务完成数 | 2/2 | 2/2 |
| 归档派生恢复，前缀和完整会话 | 1/1、4/4 | 1/1、4/4 |
| 同批读文件，先失败后成功，模拟用量 | 16 | 16 |

三端预加载测试包括解释英文标识符、明确生成 report.docx、按需查找写文档工具三类输入。第一类使用 `Explain password validation in a user-agent header.`，桌面、移动、CLI 的首轮工具数分别从 24、16、17 降到 12、11、12。另两类的工具数量和模型请求次数均不变。多步桌面用例为保留直接操作选项多用 480 个估算 Token，整个 Freefall 组基本持平。

在 tools/claw-agent-rs 下运行下列命令。对比时两版使用相同的 tests/tool_turn/continuity.rs 和 tests/tool_turn/desktop_task.rs。在测试副本的 ChatModel::stream_with_runtime 入口记录 `crate::context::estimate_value(&self.body["tools"])`，每次调用计一次，按测试名汇总。正式代码不输出这些计数。

```sh
CARGO_PROFILE_TEST_DEBUG=0 cargo test --offline --locked --test tool_turn -- continuity:: desktop_task:: --test-threads=1 --nocapture
```

回放使用本地模型响应与模拟桌面帧，执行真实的工具调度、文件读写和 SQLite 持久化。工具定义总量下降 3.4%，范围不包括正文、图片、摘要、规划和输出。固定响应无法衡量线上计费或模型自行选路的准确率。
