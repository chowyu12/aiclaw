import { EventEmitter } from "node:events";
import { AgentTransport, type TransportOptions } from "./transport.js";
import type {
  AppConfigRequest, AppConfigResult, AttachmentRequest, AttachmentResult,
  ContextStatus, Goal, GoalInput, GoalUpdate, SessionWork, FileChange,
  AgentNotification,
  RoleModels,
  ApprovalRequestParams,
  ComputerRequestParams,
  ComputerResult,
  InitializeResult,
  Item,
  MCPProbeResult,
  MCPServerConfig,
  ChannelAuthorizeParams,
  ChannelBindingKey,
  ChannelBindingView,
  ChannelStatusView,
  PluginConfigField,
  PluginContributions,
  PluginView,
  ProviderAutoMarkResult,
  ProviderCreateParams,
  ProviderUpdateParams,
  ProviderView,
  SearchEngineCreateParams,
  EmailTestResult,
  ThreadRef,
  ScheduleRequestParams,
  ScheduleResult,
  AudioTranscribeParams,
  SearchEngineTestResult,
  SearchEngineUpdateParams,
  SearchEngineView,
  WeChatLoginPollResult,
  WeChatLoginStartResult,
  SessionRefresh,
  SessionStartParams,
  SessionStartResult,
  ModelConfig,
  SessionHistoryResult,
  SessionSummary,
  TurnStartResult,
  BrowserRequestParams,
  BrowserResult,
  ChannelConnectionView,
  UsageSummary,
  UserInputRequestParams,
  UserInputResponse,
} from "./protocol.js";

/** 待宿主决定的审批。id 用于回应。 */
/** 一次待宿主执行的屏幕操作。执行完必须调 respond 或 fail，不能不回。 */
export interface PendingComputerAction {
  request: ComputerRequestParams;
  respond: (result: ComputerResult) => void;
  fail: (message: string) => void;
}

export interface PendingBrowserAction {
  request: BrowserRequestParams;
  respond: (result: BrowserResult) => void;
  fail: (message: string) => void;
}

/** 一个待用户回答的问题（ask_user）。回答或跳过都必须调 respond；宿主撑不住了调 fail。 */
export interface PendingUserInput {
  id: number | string;
  request: UserInputRequestParams;
  respond: (answer: UserInputResponse) => void;
  fail: (message: string) => void;
}

export interface PendingApproval extends ApprovalRequestParams {
  id: number | string;
}

/** 模型要建、列、删定时任务。宿主做完回 respond，做不了回 fail。 */
export interface PendingScheduleAction {
  request: ScheduleRequestParams;
  respond: (result: ScheduleResult) => void;
  fail: (message: string) => void;
}

export interface PendingAppConfigAction {
  request: AppConfigRequest;
  respond: (result: AppConfigResult) => void;
  fail: (message: string) => void;
}

export interface ClientEvents {
  proxyResolve: (action: { url: string; respond: (result: string) => void; fail: (message: string) => void }) => void;
  attachment: (action: { request: AttachmentRequest; respond: (result: AttachmentResult) => void; fail: (message: string) => void }) => void;
  appConfig: (action: PendingAppConfigAction) => void;
  notification: (notification: AgentNotification) => void;
  approval: (request: PendingApproval) => void;
  computer: (action: PendingComputerAction) => void;
  browser: (action: PendingBrowserAction) => void;
  userInput: (question: PendingUserInput) => void;
  schedule: (action: PendingScheduleAction) => void;
  stderr: (chunk: string) => void;
  exit: (code: number | null) => void;
}

export declare interface ClawAgentClient {
  on<E extends keyof ClientEvents>(event: E, listener: ClientEvents[E]): this;
  off<E extends keyof ClientEvents>(event: E, listener: ClientEvents[E]): this;
  emit<E extends keyof ClientEvents>(event: E, ...args: Parameters<ClientEvents[E]>): boolean;
}

/**
 * claw-agent 的类型化客户端。方法名与 Go 侧 protocol 包一致。
 */
export class ClawAgentClient extends EventEmitter {
  private readonly transport: AgentTransport;
  private initialized = false;

  constructor(options: TransportOptions) {
    super();
    this.transport = new AgentTransport(options);
    this.transport.on("notification", (method, params) => {
      this.emit("notification", { method, params } as AgentNotification);
    });
    this.transport.on("serverRequest", (id, method, params) => {
      if (method === "proxy/resolve") {
        this.emit("proxyResolve", { url: (params as {url: string}).url, respond: result => this.transport.respond(id, result), fail: message => this.transport.respondError(id, {code: -32000, message}) });
        return;
      }
      if (method === "approval/request") {
        this.emit("approval", { id, ...(params as ApprovalRequestParams) });
        return;
      }
      if (method === "computer/request") {
        // 屏幕操作交给宿主做完再回。做不了也要回一个错误——
        // 不回那一轮会一直等到超时。
        this.emit("computer", {
          request: params as ComputerRequestParams,
          respond: (result: ComputerResult) => this.transport.respond(id, result),
          fail: (message: string) =>
            this.transport.respondError(id, { code: -32000, message }),
        });
        return;
      }
      if (method === "browser/request") {
        this.emit("browser", {
          request: params as BrowserRequestParams,
          respond: (result: BrowserResult) => this.transport.respond(id, result),
          fail: (message: string) =>
            this.transport.respondError(id, { code: -32000, message }),
        });
        return;
      }
      if (method === "attachment/request") {
        this.emit("attachment", { request: params as AttachmentRequest, respond: (result: AttachmentResult) => this.transport.respond(id, result), fail: (message: string) => this.transport.respondError(id, { code: -32000, message }) });
        return;
      }
      if (method === "appConfig/request") {
        this.emit("appConfig", {
          request: params as AppConfigRequest,
          respond: (result: AppConfigResult) => this.transport.respond(id, result),
          fail: (message: string) => this.transport.respondError(id, { code: -32000, message }),
        });
        return;
      }
      if (method === "schedule/request") {
        this.emit("schedule", {
          request: params as ScheduleRequestParams,
          respond: (result: ScheduleResult) => this.transport.respond(id, result),
          fail: (message: string) => this.transport.respondError(id, { code: -32000, message }),
        });
        return;
      }
      if (method === "userInput/request") {
        this.emit("userInput", {
          id,
          request: params as UserInputRequestParams,
          respond: (answer: UserInputResponse) => this.transport.respond(id, answer),
          fail: (message: string) => this.transport.respondError(id, { code: -32000, message }),
        });
        return;
      }
      // 没实现的请求必须显式回错，不能不回——不回那一轮会一直等到超时。
      this.transport.respondError(id, { code: -32601, message: `unsupported request ${method}` });
    });
    this.transport.on("stderr", (chunk) => this.emit("stderr", chunk));
    this.transport.on("exit", (code) => {
      this.initialized = false;
      this.emit("exit", code);
    });
  }

  get running(): boolean {
    return this.transport.running;
  }

  async start(): Promise<InitializeResult> {
    this.transport.start();
    const result = await this.transport.request<InitializeResult>("initialize", {
      clientName: "aiclaw",
      clientVersion: "0.1.0",
    });
    this.initialized = true;
    return result;
  }

  async stop(): Promise<void> {
    await this.transport.stop();
  }

  sessionStart(params: SessionStartParams): Promise<SessionStartResult> {
    this.assertReady();
    return this.transport.request<SessionStartResult>("session/start", params);
  }

  /**
   * 恢复会话。refresh 给的是当前配置里「跟着配置走」的那几项——不给的话
   * 内核按存档恢复，用户后来加的 MCP server 与技能不会生效。
   */
  sessionResume(sessionId: string, refresh?: SessionRefresh): Promise<SessionStartResult> {
    this.assertReady();
    return this.transport.request<SessionStartResult>("session/resume", { sessionId, refresh });
  }

  /** 试连一个 MCP server 并列出它的工具。与会话无关，配置页用。 */
  mcpOAuthLogin(input: import("./protocol.js").MCPOAuthInput) { return this.transport.request<import("./protocol.js").MCPOAuthStatus>("mcp/oauth/login", input); }
  mcpOAuthStatus(url: string) { return this.transport.request<import("./protocol.js").MCPOAuthStatus>("mcp/oauth/status", {url}); }
  mcpOAuthLogout(url: string) { return this.transport.request<{disconnected: boolean}>("mcp/oauth/logout", {url}); }

  mcpProbe(server: MCPServerConfig): Promise<MCPProbeResult> {
    this.assertReady();
    return this.transport.request<MCPProbeResult>("mcp/probe", { server });
  }

  /** 界面语言：内核给人看的提示、报错跟着它。启动时由环境变量 AICLAW_LOCALE 带过去，切换时调这个。 */
  async configLocale(locale: string): Promise<void> {
    this.assertReady();
    await this.transport.request("config/locale", { locale });
  }

  // ---------- 模型服务 ----------
  //
  // 都是配置页上的同步操作。Key 从这里进（create / update），但永远不从这里出：
  // 内核只回 apiKeySet。

  async providerList(): Promise<ProviderView[]> {
    this.assertReady();
    const result = await this.transport.request<{ providers: ProviderView[] }>("provider/list", {});
    return result.providers ?? [];
  }

  providerCreate(params: ProviderCreateParams): Promise<ProviderView> {
    this.assertReady();
    return this.transport.request<ProviderView>("provider/create", params);
  }

  providerUpdate(params: ProviderUpdateParams): Promise<ProviderView> {
    this.assertReady();
    return this.transport.request<ProviderView>("provider/update", params);
  }

  providerDelete(id: number): Promise<unknown> {
    this.assertReady();
    return this.transport.request("provider/delete", { id });
  }

  /** 到该服务的端点拉一遍模型名。不落库，由界面决定要不要写进清单。 */
  async providerModels(id: number): Promise<string[]> {
    this.assertReady();
    const result = await this.transport.request<{ models: string[] }>("provider/models", { id });
    return result.models ?? [];
  }

  /** 按 models.dev 给这个服务的模型补上能力标记。只加不减。 */
  providerAutoMark(id: number): Promise<ProviderAutoMarkResult> {
    this.assertReady();
    return this.transport.request<ProviderAutoMarkResult>("provider/autoMark", { id });
  }

  // ---------- 搜索引擎 ----------

  async searchList(): Promise<SearchEngineView[]> {
    this.assertReady();
    const result = await this.transport.request<{ engines: SearchEngineView[] }>("search/list", {});
    return result.engines ?? [];
  }

  searchCreate(params: SearchEngineCreateParams): Promise<SearchEngineView> {
    this.assertReady();
    return this.transport.request<SearchEngineView>("search/create", params);
  }

  searchUpdate(params: SearchEngineUpdateParams): Promise<SearchEngineView> {
    this.assertReady();
    return this.transport.request<SearchEngineView>("search/update", params);
  }

  searchDelete(id: number): Promise<unknown> {
    this.assertReady();
    return this.transport.request("search/delete", { id });
  }

  /** 用一个引擎真搜一次，配置页的「试一下」。 */
  searchTest(id: number, query: string): Promise<SearchEngineTestResult> {
    this.assertReady();
    return this.transport.request<SearchEngineTestResult>("search/test", { id, query });
  }

  // ---------- 插件与通道 ----------
  //
  // 插件的记录与配置在内核那边的应用库里；秘密从这里进（setConfig），
  // 永远不从这里出。

  async pluginList(): Promise<PluginView[]> {
    this.assertReady();
    const result = await this.transport.request<{ plugins: PluginView[] }>("plugin/list", {});
    return result.plugins ?? [];
  }

  /** 从一个目录装插件。装好是停用的。 */
  pluginInstall(path: string): Promise<PluginView> {
    this.assertReady();
    return this.transport.request<PluginView>("plugin/install", { path });
  }

  pluginToggle(uuid: string, enabled: boolean): Promise<unknown> {
    this.assertReady();
    return this.transport.request("plugin/toggle", { uuid, enabled });
  }

  pluginDelete(uuid: string): Promise<unknown> {
    this.assertReady();
    return this.transport.request("plugin/delete", { uuid });
  }

  /** 插件（或它的某个连接）的配置。渠道插件必须给 connectionId。 */
  async pluginConfig(uuid: string, connectionId = ""): Promise<PluginConfigField[]> {
    this.assertReady();
    const result = await this.transport.request<{ fields: PluginConfigField[] }>("plugin/config", {
      uuid,
      connectionId: connectionId || undefined,
    });
    return result.fields ?? [];
  }

  /** 空串表示清掉这一项。渠道插件必须给 connectionId：改完只重启那一个连接。 */
  pluginSetConfig(uuid: string, key: string, value: string, connectionId = ""): Promise<unknown> {
    this.assertReady();
    return this.transport.request("plugin/setConfig", { uuid, key, value, connectionId: connectionId || undefined });
  }

  /** 给渠道插件加一个连接（一个企微机器人、一个微信号）。名字空着就自动编号。 */
  connectionCreate(pluginUuid: string, name = ""): Promise<ChannelConnectionView> {
    this.assertReady();
    return this.transport.request<ChannelConnectionView>("channel/connectionCreate", { pluginUuid, name });
  }

  connectionRename(uuid: string, name: string): Promise<unknown> {
    this.assertReady();
    return this.transport.request("channel/connectionRename", { uuid, name });
  }

  /** 删掉一个连接：停掉它、删掉它的凭据与放行记录。会话本身留着。 */
  connectionDelete(uuid: string): Promise<unknown> {
    this.assertReady();
    return this.transport.request("channel/connectionDelete", { uuid });
  }

  /** 启用中的插件贡献给会话的东西。开会话前拿一次。 */
  pluginContributions(): Promise<PluginContributions> {
    this.assertReady();
    return this.transport.request<PluginContributions>("plugin/contributions", {});
  }

  async channelStatus(): Promise<ChannelStatusView[]> {
    this.assertReady();
    const result = await this.transport.request<{ channels: ChannelStatusView[] }>("channel/status", {});
    return result.channels ?? [];
  }

  async channelBindings(): Promise<ChannelBindingView[]> {
    this.assertReady();
    const result = await this.transport.request<{ bindings: ChannelBindingView[] }>("channel/bindings", {});
    return result.bindings ?? [];
  }

  channelAuthorize(params: ChannelAuthorizeParams): Promise<unknown> {
    this.assertReady();
    return this.transport.request("channel/authorize", params);
  }

  channelRevoke(key: ChannelBindingKey): Promise<unknown> {
    this.assertReady();
    return this.transport.request("channel/revoke", key);
  }

  /**
   * 把角色配置推给内核，给通道会话（微信、企业微信）用。
   *
   * 那些会话是内核自己建的，拿不到这边的配置：不推的话用户发来的图没有视觉模型
   * 转述、语音文件没有听写。启动后与每次保存设置后各推一次。
   */
  /** 最近 days 天的用量汇总（设置 → 用量）。 */
  usageSummary(days: number): Promise<UsageSummary> {
    this.assertReady();
    return this.transport.request("usage/summary", { days }) as Promise<UsageSummary>;
  }

  channelMedia(roles: RoleModels): Promise<unknown> {
    this.assertReady();
    return this.transport.request("channel/media", { roles });
  }

  /** 语音输入：录音（base64）→ 听写角色 → 文字。 */
  async audioTranscribe(params: AudioTranscribeParams): Promise<string> {
    this.assertReady();
    const result = await this.transport.request<{ text: string }>("audio/transcribe", params);
    return result.text ?? "";
  }

  /** 暂存待发送的录音，返回 Rust 桌面内核使用的附件标识。 */
  async audioStage(name: string, data: string): Promise<string> {
    this.assertReady();
    const result = await this.transport.request<{ token: string }>("audio/stage", { name, data });
    return result.token;
  }

  /** 用邮件插件已存的配置试着登录收信、发信服务器。 */
  emailTest(uuid: string): Promise<EmailTestResult> {
    this.assertReady();
    return this.transport.request<EmailTestResult>("plugin/emailTest", { uuid });
  }

  wechatLoginStart(): Promise<WeChatLoginStartResult> {
    this.assertReady();
    return this.transport.request<WeChatLoginStartResult>("wechat/loginStart", {});
  }

  /** connectionId 空着是「添加一个微信号」：登录成功后新建连接（同一个号以前连过就写回原来的）。 */
  wechatLoginPoll(uuid: string, token: string, connectionId = ""): Promise<WeChatLoginPollResult> {
    this.assertReady();
    return this.transport.request<WeChatLoginPollResult>("wechat/loginPoll", {
      uuid,
      token,
      connectionId: connectionId || undefined,
    });
  }

  sessionRename(sessionId: string, title: string): Promise<{ sessionId: string; title: string }> {
    this.assertReady();
    return this.transport.request("session/rename", { sessionId, title });
  }

  async sessionList(): Promise<SessionSummary[]> {
    this.assertReady();
    const result = await this.transport.request<{ sessions: SessionSummary[] }>("session/list", {});
    return result.sessions ?? [];
  }

  /** 按关键词找会话：标题与正文都找。关键词为空等于列全部。 */
  async sessionSearch(keyword: string, requestId?: string): Promise<SessionSummary[]> {
    this.assertReady();
    const result = await this.transport.request<{ sessions: SessionSummary[] }>(
      "session/search",
      { keyword, requestId },
    );
    return result.sessions ?? [];
  }

  async sessionSearchCancel(requestId: string): Promise<void> {
    this.assertReady(); await this.transport.request("session/search/cancel", { requestId });
  }

  /** 归档（或恢复）会话，连同它开出的子 agent。返回涉及的全部 id。 */
  async sessionArchive(sessionId: string, archived: boolean): Promise<string[]> {
    this.assertReady();
    const result = await this.transport.request<{ sessions?: string[] }>("session/archive", { sessionId, archived });
    return result.sessions ?? [sessionId];
  }

  /** 归档了的会话，最近归档的在前。 */
  async sessionArchived(): Promise<SessionSummary[]> {
    this.assertReady();
    const result = await this.transport.request<{ sessions: SessionSummary[] }>("session/listArchived", {});
    return result.sessions ?? [];
  }

  /** 删会话，连同它开出的子 agent。返回删掉的全部 id（子的在前）。 */
  async sessionDelete(sessionId: string): Promise<string[]> {
    this.assertReady();
    const result = await this.transport.request<{ deleted?: string[] }>("session/delete", { sessionId });
    return result.deleted ?? [sessionId];
  }

  /** 取会话历史，还原成可直接渲染的时间线条目。 */
  sessionWork(sessionId: string): Promise<SessionWork> { return this.transport.request("session/work", { sessionId }); }
  async networkDiagnostics(providerId: number, model: string): Promise<string> {
    const result = await this.transport.request<{report:string}>("diagnostics/network", {providerId,model});
    return result.report;
  }

  sessionContext(sessionId: string): Promise<ContextStatus> { return this.transport.request("session/context", { sessionId }); }
  goalSet(sessionId: string, goal: GoalInput): Promise<Goal> { return this.transport.request("goal/set", { sessionId, goal }); }
  goalUpdate(sessionId: string, update: GoalUpdate): Promise<Goal> { return this.transport.request("goal/update", { sessionId, update }); }
  sessionFork(sessionId: string, itemId?: string, model?: ModelConfig): Promise<{sessionId: string}> { return this.transport.request("session/fork", { sessionId, itemId, model }); }
  sessionQueueEdit(sessionId: string, requestId: string, text: string, expectedText: string): Promise<unknown> {
    return this.transport.request("session/queueEdit", { sessionId, requestId, text, expectedText });
  }
  sessionRecover(sessionId: string, requestId: string, action: "resume" | "dismiss" | "steer"): Promise<unknown> { return this.transport.request("session/recover", { sessionId, requestId, action }); }
  changesList(sessionId: string): Promise<FileChange[]> { return this.transport.request("changes/list", { sessionId }); }
  changesUndo(sessionId: string, changeId: string): Promise<unknown> { return this.transport.request("changes/undo", { sessionId, changeId }); }

  async sessionHistory(sessionId: string): Promise<Item[]> {
    const result = await this.transport.request<SessionHistoryResult>("session/history", {
      sessionId,
    });
    return result.items ?? [];
  }

  /** 换掉会话正在用的模型。轮次进行中调用是安全的，下一次采样才生效。 */
  /**
   * 改一个已存在会话的模型或工作区。
   *
   * workspace 传 undefined 表示不动它；传空串表示清掉（回到「没设置」）。
   * model.model 为空表示这次只改工作区。
   */
  sessionConfigure(
    sessionId: string,
    model: ModelConfig,
    workspace?: string,
    approvalPolicy?: import("./protocol.js").ApprovalPolicy,
    reasoningEffort?: string,
  ): Promise<{ model: ModelConfig }> {
    return this.transport.request("session/configure", { sessionId, model, workspace, approvalPolicy, reasoningEffort });
  }

  /**
   * 起一轮。images 是随这条消息发给模型的图片，base64 的 PNG/JPEG；
   * Rust 桌面内核的 audioPaths 接收已暂存的音频附件标识，由听写模型转成文字并进消息。
   */
  turnStart(
    sessionId: string,
    text: string,
    images?: string[],
    audioPaths?: string[],
    references?: ThreadRef[],
    requestId?: string,
    idleOnly?: boolean,
    mode?: "queue" | "steer",
    limits: { budget?: Record<string, number>; scheduled?: boolean } = {},
  ): Promise<TurnStartResult> {
    this.assertReady();
    return this.transport.request<{ turnId: string }>("turn/start", {
      sessionId, text, images, audioPaths, references, requestId, idleOnly, mode, ...limits,
      timeZone: Intl.DateTimeFormat().resolvedOptions().timeZone,
      utcOffsetMinutes: -new Date().getTimezoneOffset(),
    });
  }

  turnInterrupt(sessionId: string, turnId?: string): Promise<unknown> {
    this.assertReady();
    return this.transport.request("turn/interrupt", { sessionId, turnId });
  }

  /** 回应一次审批。 */
  /**
   * 回应一次审批。
   *
   * scope 为 "session" 表示「本次会话这个目录都允许」——只有审批请求带了
   * scopePath 时才有意义，内核据此记下授权。不给就是只这一次。
   */
  respondApproval(id: number | string, approved: boolean, scope?: "once" | "session"): void {
    this.transport.respond(id, { approved, scope });
  }

  private assertReady(): void {
    if (!this.initialized) {
      throw new Error("claw-agent 尚未初始化；先调用 start()");
    }
  }
}
