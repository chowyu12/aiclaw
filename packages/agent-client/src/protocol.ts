/**
 * Rust app server JSON-RPC 使用的 TypeScript 类型。
 *
 * 两边手工保持同步。协议是我们自己的，字段不多，暂不引入代码生成——
 * 改一边记得改另一边，方法名与字段名以 Go 侧为准。
 */

/** auto 桌面默认 AI 判断；always 严格；bypass 全部放行。on-write/never 保留协议兼容及渠道限制。 */
export type ApprovalPolicy = "auto" | "on-write" | "always" | "never" | "bypass";

export interface ModelConfig {
 reasoningExplicit?:boolean;
 protocolSource?:string;
 serviceProfile?:string;
 capabilities?:ModelRouteView["capabilities"];
  apiProtocol?: APIProtocol;
  /**
   * 模型服务的 id。填了它，Key 与端点由内核按 id 到模型配置库里查，
   * baseUrl 传什么都会被库里的盖掉；不填则走进程环境变量的 Key 与这里的 baseUrl。
   */
  providerId?: number;
  baseUrl: string;
  model: string;
  reasoningEffort?: string;
  temperature?: number;
  maxTokens?: number;
  /**
   * 模型的上下文窗口（token）。内核据此在撑满之前主动压缩历史。
   * 不填也能跑，代价是只能等上游报「超出上下文」再被动压缩，白花一次请求。
   */
  contextWindow?: number;
}

/**
 * 一个要挂载的 MCP server。
 *
 * 两种传输二选一：填了 url 走 Streamable HTTP（远程），否则把 command
 * 当子进程拉起来走 stdio（本地）。
 */
export interface MCPServerConfig {
 oauth?: boolean;
  /** stdio：可执行文件与参数。 */
  command?: string;
  args?: string[];
  /** stdio：追加到子进程环境的变量。凭据只走这里，不进任何文件。 */
  env?: Record<string, string>;
  /** HTTP：server 地址。填了就走 HTTP，command 被忽略。 */
  url?: string;
  /** HTTP：附加到每条请求的头，鉴权走这里。 */
  headers?: Record<string, string>;
  /** 工具白名单；空表示这个 server 的工具全挂。 */
  enabledTools?: string[];
  /**
   * 这个 server 的工具调用前不再问用户。
   *
   * 只给宿主自己挂上的内置 server 用（比如应用内的搜索引擎）：代码在本仓库里，
   * 副作用是已知的。用户自己配的第三方 MCP server 不给——来源与副作用都未知。
   */
  trusted?: boolean;
}

export type ReasoningSummary = "none" | "auto" | "concise" | "detailed";

export interface SessionStartParams {
  model: ModelConfig;
  reasoningSummary?: ReasoningSummary;
  /**
   * 会话工作区：相对路径的基准，也是「写这里不用问」的范围。
   *
   * 可以为空（用户没设）：那时相对路径按主目录解析，任何写入都要确认。
   * 它不是围墙——读可以在外面，命令也能跑到别处；围墙要沙箱，这一版没有。
   */
  workdir?: string;
  /** 宿主追加的敏感路径，命中即拒绝访问（不是「问一句」）。 */
  protectedPaths?: string[];
  /**
   * 代码模式：把全部工具收进一个 `exec` 工具，模型写 JavaScript 来调用。
   *
   * 默认关。省下的是上下文地板（161 个工具的定义从约 110KB 降到 7.4KB）
   * 与来回次数（十几次查询写成一段循环，中间结果不进上下文）。代价是
   * 模型要会写对代码，小模型在这上面更吃力。
   */
  codeMode?: boolean;
  /**
   * 关掉命令沙箱（macOS）。**默认是开的**，所以这里是「关掉」而不是「启用」：
   * 布尔的零值必须落在安全那一侧——字段缺失、旧存档、忘了传，沙箱都还在。
   */
  disableSandbox?: boolean;
  instructions?: string;
  approvalPolicy?: ApprovalPolicy;
  /** 对话之外的角色模型。没配的角色对应的工具不注册。 */
  roles?: RoleModels;
  /** 对话模型自己看得懂图；false 时用户发的图先由视觉模型转成文字。 */
  modelSeesImages?: boolean;
  mcpServers?: Record<string, MCPServerConfig>;
  enabledBuiltins?: string[];
  /**
   * 是否启用 computer use（截屏 + 鼠标键盘）。默认关。
   * 开了之后模型能看见并操作**整个屏幕**，不只是工作目录。
   */
  enableComputerUse?: boolean;
  /** 浏览器工具：宿主开一个独立窗口，模型按元素编号操作。默认关。 */
  enableBrowser?: boolean;
  /** 挂上邮件工具（邮件插件启用时）。 */
  enableEmail?: boolean;
  /** 挂上定时任务工具。只给用户自己的会话。 */
  enableSchedule?: boolean;
  enableAppConfig?: boolean;
  enableAttachments?: boolean;
  /** 会话一开始的标题；空的话由第一条消息生成。 */
  title?: string;
  /** 界面语言（en / zh-CN），决定模型默认用什么语言回复。 */
  locale?: string;
  /**
   * 技能目录列表。每一项是一个技能自己的目录（里面直接放 SKILL.md），
   * 不是装着若干技能的根目录——技能散在好几个地方且结构各异，
   * 发现逻辑统一放在宿主侧（apps/desktop 的 skill-roots.ts）。
   */
  skillDirs?: string[];
  /**
   * 长期记忆文件。跨会话，每次开会话原样进系统提示词。
   * 与会话上下文是两件事：后者撑满了会被压缩，前者不会。
   */
  memoryFile?: string;
}

/**
 * 恢复会话时用**当前**宿主配置覆盖掉存档的那几项。
 *
 * 存档里的 MCP server、技能是建会话那一刻的，而应用一启动就接着
 * 上次的会话——不覆盖的话，用户后来加的东西永远挂不上，表现是「配了没用」。
 * 工作目录与模型不在里面：换工作目录会让历史里的路径对不上，模型是会话
 * 自己的选择（端点由宿主用 session/configure 另行对齐）。
 *
 * 给了就整份生效（空对象 = 一个 MCP server 都不挂），不做「空的就跳过」。
 */
export interface SessionRefresh {
  recoveryModel?: ModelConfig;
  enabledBuiltins?: string[];
  mcpServers: Record<string, MCPServerConfig>;
  skillDirs: string[];
  memoryFile: string;
  enableComputerUse: boolean;
  /** 浏览器工具：宿主开一个独立窗口，模型按元素编号操作。默认关。 */
  enableBrowser?: boolean;
  /** 挂上邮件工具（邮件插件启用时）。 */
  enableEmail?: boolean;
  enableSchedule?: boolean;
  enableAppConfig?: boolean;
  enableAttachments?: boolean;
  locale?: string;
  disableSandbox: boolean;
  codeMode: boolean;
  approvalPolicy: ApprovalPolicy;
  roles?: RoleModels;
  modelSeesImages?: boolean;
}

/** 试连一个 MCP server 的结果。连不上不算错误，原因在 error 里。 */
/**
 * 一个模型服务：OpenAI 兼容端点 + Key + 模型清单。会话按 id 选。
 * Key 只进库不出库——这里只有 apiKeySet 一位。
 */
export type APIProtocol = "chat-completions" | "responses" | "anthropic-messages" | "gemini";

export interface ModelRouteView {
 evidence?:Record<string,{source:string;url?:string;updatedAt?:number}>;
 apiProtocol: APIProtocol;
 source: string;
 sourceUrl?: string;
 capabilities: {tools?:string;vision?:string;audioInput?:string;reasoning?:string;reasoningEfforts?:string;contextWindow?:number;apiProtocol?:APIProtocol};
}

export interface ProviderView {
 capabilityOverrides?:Record<string,ModelRouteView["capabilities"]>;
 defaultBaseUrl?:string;
 routingMode?: "auto" | "manual";
 serviceProfile?: string;
 modelOverrides?: Record<string, APIProtocol>;
 modelRoutes?: Record<string, ModelRouteView>;
  apiProtocol?: APIProtocol;
  id: number;
  name: string;
  type: string;
  /** 空表示用该类型的默认端点。 */
  baseUrl: string;
  apiKeySet: boolean;
  apiKeyOptional?: boolean;
  googleCloudAuth?: boolean;
  models: string[];
  enabled: boolean;
}

export interface ProviderCreateParams {
 routingMode?: "auto" | "manual";
 modelOverrides?: Record<string,APIProtocol>;
  apiProtocol?: APIProtocol;
  name: string;
  type?: string;
  baseUrl?: string;
  apiKey?: string;
  models?: string[];
  enabled?: boolean;
}

/** 没给的字段不动；apiKey 给空串表示清掉。 */
export interface ProviderUpdateParams {
 capabilityOverrides?:Record<string,ModelRouteView["capabilities"]>;
 routingMode?: "auto" | "manual";
 modelOverrides?: Record<string,APIProtocol>;
  apiProtocol?: APIProtocol;
  id: number;
  name?: string;
  type?: string;
  baseUrl?: string;
  apiKey?: string;
  models?: string[];
  enabled?: boolean;
}

// ---------- 模型角色 ----------
//
// 对话之外的那几件事各自交给一个模型：看图、听写、朗读、画图。没有哪个对话
// 模型四样都好，而用户手上往往各有一个便宜的专用模型。

export type ModelRole = "vision" | "stt" | "tts" | "image";

/** 全部角色，界面按它出勾选项。与 Go 侧 KnownRoles 同序。 */
export const MODEL_ROLES: ModelRole[] = ["vision", "stt", "tts", "image"];

/** 某个角色用哪个模型。providerId 为 0 / 缺省表示这个角色没配。 */
export interface RoleModel {
  providerId?: number;
  model?: string;
}

export interface RoleModels {
  vision?: RoleModel;
  stt?: RoleModel;
  tts?: RoleModel;
  image?: RoleModel;
}

// ---------- 搜索引擎 ----------
//
// 联网搜索引擎各带 Key；搜索工具是随内核分发的 MCP server（claw-agent mcp-search），
// 宿主在有启用中的引擎时挂进会话。

/** 按公开能力表（models.dev + LiteLLM）自动标记能力的结果。 */
export interface ProviderAutoMarkResult {
  provider: ProviderView;
  /** 在表里查到的模型数。 */
  matched: number;
  /** 表里没有、要自己勾的模型数。 */
  unmatched: number;
  /** 表里没有、按模型名猜出来的数量。 */
  guessed?: number;
  /** 某份表没拉到时的说明；两份都齐时没有。 */
  note?: string;
}

export interface SearchEngineView {
  id: number;
  /** tavily / serpapi / aliyun-iqs */
  provider: string;
  name: string;
  /** 空表示用该类型的默认端点。 */
  baseUrl: string;
  apiKeySet: boolean;
  enabled: boolean;
}

export interface SearchEngineCreateParams {
  provider: string;
  name?: string;
  baseUrl?: string;
  apiKey?: string;
  enabled?: boolean;
}

/** 没给的字段不动；apiKey 给空串表示清掉。 */
export interface SearchEngineUpdateParams {
  id: number;
  provider?: string;
  name?: string;
  baseUrl?: string;
  apiKey?: string;
  enabled?: boolean;
}

export interface SearchHit {
  title: string;
  url: string;
  snippet: string;
}

export interface SearchEngineTestResult {
  provider: string;
  results: SearchHit[];
}

// ---------- 插件 ----------
//
// 插件是一个带 plugin.json 的目录，声明权限、配置项，以及贡献的技能、MCP server、
// 宿主能力（computer use）与通道（微信、企业微信）。与 Go 侧 protocol 同形。

export interface PluginView {
  uuid: string;
  pluginId?: string;
  name: string;
  description?: string;
  version?: string;
  /** builtin 随应用分发，只能停用不能删；local 是用户从目录装的。 */
  source: "builtin" | "local" | string;
  enabled: boolean;
  skills: number;
  mcp: number;
  tools: number;
  channels: number;
  /** 启用后会拿到的权限名。 */
  permissions: string[];
  /** 还没填的必填配置项；非空时启用会被拒绝。 */
  missingConfig: string[];
  /** 渠道插件的连接（一个微信号、一个企微机器人一个）。别的插件是空的。 */
  connections: ChannelConnectionView[];
}

/** 渠道插件的一个连接。 */
export interface ChannelConnectionView {
  uuid: string;
  name: string;
  /** 这个连接还没填的必填配置；非空时它不会启动。 */
  missingConfig: string[];
}

/** 一个配置项。秘密只报 isSet，值永不回传。 */
export interface PluginConfigField {
  key: string;
  type: string;
  description?: string;
  required: boolean;
  secret: boolean;
  isSet: boolean;
  value?: string;
}

/** 启用中的插件合起来贡献给会话的东西，开会话时并进 SessionStartParams。 */
export interface PluginContributions {
  mcpServers: Record<string, MCPServerConfig>;
  mcpConflicts?: string[];
  skills: PluginSkill[];
  computerUse: boolean;
  /** 启用了邮件插件。 */
  email?: boolean;
}

export interface PluginSkill {
  /** 技能目录（里面直接放 SKILL.md）。 */
  dir: string;
  pluginName: string;
  pluginUuid: string;
}

export interface ChannelStatusView {
  pluginUuid: string;
  pluginName: string;
  channelId: string;
  displayName?: string;
  /** 这个实例服务的连接。 */
  connectionId?: string;
  connectionName?: string;
  state: "starting" | "running" | "retrying" | "failed" | "stopped" | string;
  attempts?: number;
  lastError?: string;
}

/** 通道见过的一个外部会话。未授权的也在列表里，等用户放行。 */
export interface ChannelBindingView {
  pluginUuid: string;
  channelId: string;
  /** 从哪个连接进来的。 */
  connectionId: string;
  connectionName?: string;
  externalKey: string;
  displayName?: string;
  sessionId?: string;
  providerId?: number;
  model?: string;
  allowed: boolean;
  approvalPolicy?: "never" | "bypass";
  allowedTools: string[];
  lastMessage?: string;
}

export interface ChannelBindingKey {
  pluginUuid: string;
  channelId: string;
  connectionId: string;
  externalKey: string;
}

export interface ChannelAuthorizeParams extends ChannelBindingKey {
  providerId: number;
  model: string;
  approvalPolicy?: "never" | "bypass";
  allowedTools?: string[];
}

export interface WeChatLoginStartResult {
  token: string;
  /** 二维码，PNG data URI。 */
  image: string;
}

export interface WeChatLoginPollResult {
  status: "wait" | "scaned" | "confirmed" | "expired" | string;
  saved: boolean;
  /** 凭据写进了哪个连接（新建的或原来的）。 */
  connectionId?: string;
}

export interface MCPProbeResult {
  ok: boolean;
  error?: string;
  tools?: MCPToolInfo[];
  durationMs?: number;
}

export interface MCPStartup {
  name: string;
  transport: "stdio" | "http";
  state: "ready" | "cached" | "reused" | "failed";
  durationMs?: number;
  reason?: string;
}

export interface MCPToolInfo {
  name: string;
  description?: string;
  /** 工具自己声明的 readOnlyHint。没声明就是 false——按有副作用处理。 */
  readOnly?: boolean;
}

export interface SessionStartResult {
  turnId?: string;
  reasoningEffort?: string;
  /** 会话用的模型服务 id；0 或缺省表示走环境变量的 Key。 */
  providerId?: number;
  /** 代码模式下被收进 exec 的工具名：tools 里只剩 exec，但这些在脚本里仍能调。 */
  foldedTools?: string[];
  sessionId: string;
  tools: string[];
  mcpStatus?: Record<string, string>;
  mcpStartup?: MCPStartup[];
  /**
   * 会话当前用的模型。恢复旧会话时它可能与宿主配置的默认值不同——
   * 会话记着自己的模型，顶部要显示的是这个。
   */
  model?: string;
  /** 本次会话挂上的技能名。 */
  skills?: string[];
  /** 会话工作区。空串表示没设置。 */
  workspace?: string;
}

export interface SessionSummary {
  id: string;
  title: string;
  createdAt: string;
  updatedAt: string;
  workdir: string;
  turnCount: number;
  model: string;
  /** 搜索命中的那一小段正文。只有 sessionSearch 会给。 */
  snippet?: string;
  matchItemId?: string;
  /** 子 agent 的父会话 id；普通会话没有。 */
  parentId?: string;
  agentStatus?: string;
  /** 归档的时刻（ISO）；没归档的没有。 */
  archivedAt?: string;
}

export interface InitializeResult {
  version: string;
  dataHome: string;
  tools: string[];
}

/** notice 是内核对用户说的话（历史被压缩了、正在重试），不是模型输出也不是错误。 */
export type ItemKind =
  | "userMessage"
  | "agentMessage"
  | "reasoning"
  | "toolCall"
  | "llm"
  | "error"
  | "notice";

/**
 * 改一个已存在会话的模型。
 *
 * 只给模型，不给工作目录和审批策略：那两样变了等于换了会话的安全前提，
 * 而历史还留着——与其悄悄生效，不如让用户另起一个会话。
 */
/**
 * 会话历史还原成的时间线条目。
 *
 * 内核存的是给模型看的消息，这里给的是给人看的条目：一条带 tool_calls 的
 * assistant 消息会拆成「一句话 + 若干个工具步骤」。
 */
export interface SessionHistoryResult {
  items: Item[];
}

/** An app-scoped call to the bundled AIClaw Computer Use service. */
export interface ComputerRequestParams {
  sessionId: string;
  turnId: string;
  action: string;
  arguments: Record<string, unknown>;
  backgroundOnly?: boolean;
}

export interface ComputerResult {
  /** Input was dispatched but post-action observation failed; stop scripted actions. */
  verificationFailed?: boolean;
  /** 给模型看的一句话。 */
  text: string;
  /** Window observation or post-action screenshot, PNG base64. */
  imageBase64?: string;
  /** Screenshot pixel dimensions; the driver handles coordinate mapping. */
  width?: number;
  height?: number;
}

/** 一次浏览器操作：宿主在自带的浏览器窗口里按元素编号做一步。 */
export interface BrowserRequestParams {
  sessionId: string;
  turnId: string;
  action:
    | "navigate"
    | "snapshot"
    | "batch"
    | "wait"
    | "verify"
    | "click"
    | "download"
    | "type"
    | "select"
    | "scroll"
    | "back"
    | "key"
    | "extract"
    | "screenshot"
    | "tabs"
    | "use_tab";
  url?: string;
  index?: number;
  text?: string;
  submit?: boolean;
  value?: string;
  dy?: number;
  keys?: string;
  /** use_tab 的标签页编号，来自 tabs。 */
  tabId?: number;
  steps?: BrowserStep[];
  condition?: BrowserCondition;
}

export interface BrowserStep {
  action: "click" | "type" | "select";
  index: number;
  text?: string;
  value?: string;
}
export interface BrowserCondition {
  kind: "visible" | "enabled" | "text_contains" | "url_contains";
  selector?: string;
  value?: string;
  timeout_ms?: number;
}

export interface BrowserResult {
  failed?: boolean;
  text: string;
  imageBase64?: string;
  width?: number;
  height?: number;
}

export interface SessionConfigureParams {
  approvalPolicy?: ApprovalPolicy;
  sessionId: string;
  model: ModelConfig;
}

export interface TurnStartResult {
  turnId: string;
  /**
   * true 表示输入正在等待：queue 模式等待新轮次，steer 模式加入当前轮次。
   */
  queued?: boolean;
}

/** 一条消息里 @ 引用的另一个会话。 */
export interface ThreadRef {
  id: string;
  title: string;
}

export interface Item {
  content?: { type: string; url: string; hint?: string }[];
  /** Parent exec or nested tool call, when present. */
  parentId?: string;
  requestId?: string;
  id: string;
  kind: ItemKind;
  text?: string;
  /** 用户消息里 @ 引用的会话。 */
  references?: ThreadRef[];
  /** 用户消息带的图片，base64 的 PNG/JPEG。恢复会话时要能重新画出来。 */
  images?: string[];
  toolName?: string;
  /** 这一步产出的文件（相对工作区）：生成的图、合成的语音。 */
  artifacts?: string[];
  sources?: SearchSource[];
  toolArgs?: string;
  toolResult?: string;
  toolFailed?: boolean;
  approvalOutcome?: "declined" | "canceled" | "failed";
  summary?: string;

  /** 这一步在轮次内的序号，从 1 开始。 */
  seq?: number;
  /** 开始时刻，Unix 毫秒。 */
  startedAt?: number;
  /** 耗时，毫秒。完成时才有。 */
  durationMs?: number;

  // ---- 仅 llm 条目 ----
  model?: string;
  /** 本轮的第几次采样。 */
  round?: number;
  /** 首字节时间，毫秒。 */
  ttftMs?: number;
  preparationMs?: number;
  firstByteMs?: number;
  /** 推理耗时，毫秒。 */
  thinkMs?: number;
  /** 这次采样发起了几个工具调用。 */
  toolCalls?: number;
  usage?: { inputTokens: number; outputTokens: number; totalTokens: number };
}

export interface ItemNotification {
  sessionId: string;
  turnId: string;
  item: Item;
}

export interface ItemDeltaNotification {
  sessionId: string;
  turnId: string;
  itemId: string;
  delta: string;
}

export interface Usage {
  inputTokens: number;
  outputTokens: number;
  totalTokens: number;
}

export interface TurnNotification {
  sessionId: string;
  turnId: string;
  usage?: Usage;
  error?: string;
  errorCode?: "api_key_spend_limit_exceeded" | "project_spend_limit_exceeded" | "organization_spend_limit_exceeded";
}

export interface TurnRuntimeStatus {
  sessionId: string;
  turnId: string;
  estimatedTokens: number;
  window: number;
  usage: Usage;
  elapsedMs: number;
  remainingBudget: { tokens?: number | null; timeMs?: number | null; estimatedUsd?: number } | null;
}

export type ApprovalKind = "exec" | "write" | "tool";

export interface ApprovalRequestParams {
  sessionId: string;
  turnId: string;
  kind: ApprovalKind;
  title: string;
  detail: string;
  cwd?: string;
  reason?: string;
  /**
   * 这次审批涉及的目录。非空时界面可以给出「本次会话都允许这个目录」。
   * 给的是目录不是文件——按文件批，下一个文件又要问一次。
   */
  scopePath?: string;
}

/** 服务端通知的判别联合，宿主按 method 分发。 */
export type AgentNotification =
 | { method: "host/requestCancelled"; params: {id: number | string; method: string} }
 | { method: "session/reasoningUpdated"; params: {sessionId: string; reasoningEffort: string} }
 | { method: "session/toolsUpdated"; params: {sessionId: string; tools: string[]; mcpStatus: Record<string,string>; foldedTools: string[]} }
 | { method: "session/workUpdated"; params: {sessionId: string; goal: Goal} }
  | { method: "turn/runtime"; params: TurnRuntimeStatus }
 | { method: "turn/started"; params: TurnNotification }
  | { method: "turn/completed"; params: TurnNotification }
  | { method: "item/started"; params: ItemNotification }
  | { method: "item/progress"; params: Omit<ItemDeltaNotification, "delta"> & { message: string } }
  | { method: "item/delta"; params: ItemDeltaNotification }
  | { method: "item/completed"; params: ItemNotification }
  | { method: "error"; params: { sessionId?: string; message: string } };

// ---------- 向用户提问（ask_user） ----------

export interface UserInputOption {
  label: string;
  /** 选项的补充说明。 */
  description?: string;
}

/** 模型要问用户的一个问题。宿主显示成带选项的卡片。 */
export interface UserInputRequestParams {
  sessionId: string;
  turnId: string;
  question: string;
  options?: UserInputOption[];
  multiSelect?: boolean;
}

/** 用户的回答：选中的选项、自己写的，或者跳过。 */
export interface UserInputResponse {
  selected?: string[];
  text?: string;
  skipped?: boolean;
}

// ---------- 用量（设置 → 用量） ----------

export interface UsageTotals {
  input: number;
  output: number;
  total: number;
  modelCalls: number;
  modelFailed: number;
  toolCalls: number;
  toolFailed: number;
  sessions: number;
}

export interface UsageSummary {
  /** 统计起点（毫秒）。 */
  since: number;
  totals: UsageTotals;
  days: { day: string; input: number; output: number; modelCalls: number; toolCalls: number }[];
  models: { model: string; input: number; output: number; calls: number; failed: number }[];
  tools: { tool: string; source: string; calls: number; failed: number; avgMs: number }[];
  skills: { skill: string; uses: number }[];
  sessions: { sessionId: string; title: string; total: number; calls: number }[];
  /** 有记录以来最早的一条（毫秒）。0 表示还没有任何记录。 */
  firstAt: number;
}

/** 语音输入：一段录音用听写角色转成文字。与会话无关。 */
export interface AudioTranscribeParams {
  /** base64 */
  audio: string;
  name: string;
  role: RoleModel;
}

/** 「测试邮箱」的结果。连得上时带回实际用的服务器。 */
export interface EmailTestResult {
  ok: boolean;
  error?: string;
  imapHost?: string;
  imapPort?: number;
  smtpHost?: string;
  smtpPort?: number;
}

/** 模型对定时任务的一次操作（schedule/request）。调度器在宿主。 */
export interface ScheduleRequestParams {
 runId?: string;
 result?: string;
 resultKey?: string;
 complete?: boolean;
  sessionId: string;
  action: "list" | "create" | "delete";
  id?: string;
  task?: ScheduleTaskInput;
}

export interface ScheduleTaskInput {
 mode?: "cron" | "followup";
 notificationPolicy?: "changes" | "all";
 stopWhen?: string;
  name: string;
  prompt: string;
  kind: "daily" | "weekdays" | "weekly" | "interval" | "once";
  time?: string;
  days?: number[];
  everyMinutes?: number;
  at?: string;
  workspace?: string;
}

export interface ScheduleResult {
  text: string;
}

export interface PlanStep { text: string; status: "pending" | "in_progress" | "completed" }
export interface Goal {
  objective: string; acceptance: string; status: "active" | "paused" | "blocked" | "complete" | "budget_exhausted";
  steps: PlanStep[]; evidence: string; tokenBudget: number; timeBudgetMs: number;
  usageIncomplete?: boolean; tokensUsed: number; elapsedMs: number; revision: number;
}
export interface GoalInput { objective: string; acceptance: string; steps: PlanStep[]; tokenBudget?: number; timeBudgetMs?: number }
export interface GoalUpdate { status?: Goal["status"]; steps?: PlanStep[]; evidence?: string; tokenBudget?: number; timeBudgetMs?: number }
export interface PendingSubmission {
  requestId: string; turnId: string; state: "queued" | "uncertain"; createdAt: number;
  payload: { text: string; images?: string[]; audioPaths?: string[]; mode?: "queue" | "steer" };
}
export interface SessionWork { goal: Goal | null; pending: PendingSubmission[]; forkSourceId: string; forkItemId: string; queuedRequestIds?: string[] }
export interface FileChange { id: string; path: string; turnId: string; before: string; after: string; existed: boolean; state: "pending" | "applied" | "undoing" | "undone"; createdAt: number; conflict: boolean; binary?: boolean }

export interface MCPOAuthInput { url: string; clientId?: string; clientSecret?: string; scope?: string; redirectPort?: number }
export interface MCPOAuthStatus { state: "connected" | "expired" | "needs_login" | "authorizing"; expiresAt?: number; error?: string; authorizationUrl?: string }

export interface SearchSource { title: string; url: string; snippet: string; }

export interface ContextStatus { apiProtocol?:string; protocolSource?:string; serviceProfile?:string; model: string; window: number; estimatedTokens: number; lastInputTokens: number; hasImages: boolean; compactions: number; records: {at:number;before:number;after:number}[]; }

/** Application configuration is a desktop-only host capability. Values never carry credentials. */
export interface AppConfigRequest {
  sessionId: string;
  turnId?: string;
  action: "list" | "configure";
  category: "email" | "search" | "mcp" | "plugin" | "schedule";
  operation?: string;
  targetId?: string;
  values?: Record<string, unknown>;
}
export interface AppConfigResult { text: string; }

export interface AttachmentRequest { sessionId: string; attachmentId?: string; mode?: "index" | "read"; member?: string; section?: number; offset?: number; limit?: number }
export interface AttachmentResult { text: string }
