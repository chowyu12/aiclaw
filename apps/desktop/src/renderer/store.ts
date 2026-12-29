import { readTurnBudget } from "../../../shared/turn-budget";
import { imageDataURL } from "./attachments";
import { forgetDraft } from "./drafts";
import type { ComputerControlState, ComputerControlAction } from "../shared/computer-control";
import type { ConfigurationCard, ConfigurationReply, ConfigurationOutcome } from "../shared/app-config";
import { reactive, readonly } from "vue";
import type { FileChange, PendingSubmission, SessionWork } from "@aiclaw/agent-client";
import { fileLanguage, fileMediaType, type MediaFilePreview, type TextFilePreview } from "../shared/file-preview";
import { describeError } from "./errors";
import { defaultModelChoice, modelChoices, usable, type ModelChoice } from "./model-choices";
import {
  applyAgentEvent,
  ensureLive,
  isChannelSession,
  newLive,
  restoreHistory,
  restoreSessionHistory,
  type LiveSession,
  type TimelineEntry,
} from "./live-sessions";
import type {
  AgentEventPayload,
  AppConfigView,
  ApprovalPayload,
  QuestionAnswer,
  QuestionPayload,
  ChannelBindingView,
  ChannelStatusView,
  EmailTestView,
  McpProbeView,
  McpServerView,
  PluginConfigFieldView,
  PluginContributionsView,
  PluginView,
  ProviderView,
  SearchEngineView,
  SearchHitView,
  SkillView,
  RuntimeStatus,
  SessionGroupsView,
  SessionStartView,
  SessionSummaryView,
  UpdateStatusView,
  UpdatePhase,
} from "../shared/types";
import type { ScheduledTaskInput, ScheduledTaskView } from "../shared/schedule";
import { normalizeLocale } from "../shared/i18n";
import { setLocale, t } from "./i18n";

declare global {
  interface Window {
    aiclaw: import("../preload/index.cts").AiclawApi;
  }
}

const EMPTY_TIMELINE: TimelineEntry[] = [];

export interface FilePreviewState {
  request: number; sessionId: string; path: string; content: string; language: string;
  loading: boolean; error: string; notice?: string; referencePath?: string; change?: FileChange; version?: string;
  media?: MediaFilePreview;
  reading?: { mode: string; layout: string; positions: Record<string, { top: number; left: number }> };
}
let previewRequest = 0;
let checkingPreviews = false;
let sessionRestoreRequest = 0;
let sideRestoreRequest = 0;
const sideReady = new Set<string>();
let computerRevision = 0;
const queueRevisions = new Map<string, number>();
const pendingInitialSends = new Map<string, { stop: boolean }>();

const state = reactive({
  /** 主区显示什么。放在 store 里是因为侧边栏底部的设置要切它，点会话又要切回来。 */
  view: "chat" as "chat" | "providers" | "search" | "plugins" | "connections" | "mcp" | "skills" | "memory" | "settings" | "theme" | "usage" | "schedules" | "archived" | "about",
  runtime: { state: "stopped" } as RuntimeStatus,
  computer: { mode: "ready", active: null, watching: 0 } as ComputerControlState,
  sessionId: "",
  sideSessionId: "",
  sideSessionIds: [] as string[],
  sideLoading: false,
  sideSessionReady: false,
  sideError: "",
  queuedInputs: {} as Record<string, PendingSubmission[]>,
  queuedAutomatic: {} as Record<string, string[]>,
  fileBrowser: false,
  filePreview: null as FilePreviewState | null,
  filePreviews: [] as FilePreviewState[],
  /** 会话启动时挂载的工具与 MCP 状态，展示给用户看「这次能用什么」。 */
  sessionInfo: null as SessionStartView | null,
  sessionLoadError: "",
  /** 当前会话用的模型与模型服务。与配置页的默认值分开：切模型只影响当前会话。 */
  model: "",
  providerId: 0,
  modelChanging: false,
  /**
   * 每个会话自己的时间线与运行状态，按 sessionId 存。
   *
   * 切会话只是换 sessionId，正在后台跑的那一轮照样往它自己的记录里写；
   * 切回去看到的就是它跑到哪儿了。见 live-sessions.ts。
   */
  live: {} as Record<string, LiveSession>,
  /** 当前看着的会话的时间线。空会话给一个稳定的空数组，免得每次读都换引用。 */
  get timeline(): TimelineEntry[] {
    return this.live[this.sessionId]?.timeline ?? EMPTY_TIMELINE;
  },
  /** 当前看着的会话有一轮在跑。 */
  get busy(): boolean {
    return this.live[this.sessionId]?.busy ?? false;
  },
  approvals: [] as ApprovalPayload[],
  /** 归档了的会话（设置 → 已归档）。打开那一页时读。 */
  archived: [] as SessionSummaryView[],
  /** 定时任务。主进程改了会推过来（建、改、删、跑完）。 */
  schedules: [] as ScheduledTaskView[],
  scheduleEditId: "",
  schedulesError: "",
  /** 模型提的、还没回答的问题（ask_user）。按会话显示在对话里。 */
  questions: [] as QuestionPayload[],
  configurations: [] as ConfigurationCard[],
  configurationNotice: null as {sessionId: string; text: string} | null,
  config: null as AppConfigView | null,
  profiles: [] as { id: string; label: string; description: string }[],
  sessions: [] as SessionSummaryView[],
  searchTarget: null as { sessionId: string; itemId: string } | null,
  /** 会话搜索。关键词为空时界面用 sessions，不看这里。 */
  sessionSearch: {
 requestId: "",
    error: "",
    keyword: "",
    results: [] as SessionSummaryView[],
    loading: false,
  },
  groups: { groups: [], assignments: {}, collapsed: {}, seenAt: {} } as SessionGroupsView,
  /** 模型服务清单。由内核从配置库读，所以要运行时起来之后才有。 */
  providers: [] as ProviderView[],
  providersLoading: false,
  providersError: "",
  mcpServers: [] as McpServerView[],
  skills: [] as SkillView[],
  /** 联网搜索引擎。由内核从应用库读。 */
  searchEngines: [] as SearchEngineView[],
  searchLoading: false,
  searchError: "",
  /** 插件清单与它们合起来贡献的东西。由内核从应用库读，要运行时起来之后才有。 */
  plugins: [] as PluginView[],
  pluginsLoading: false,
  pluginsError: "",
  contributions: { mcpServers: {}, skills: [], computerUse: false } as PluginContributionsView,
  /** 每个插件的配置项，点开时才拉。 */
  pluginConfigs: {} as Record<string, PluginConfigFieldView[]>,
  channels: [] as ChannelStatusView[],
  bindings: [] as ChannelBindingView[],
  /** 检查更新的结果。null 表示还没查过。 */
  update: null as UpdateStatusView | null,
  /**
   * 有一次重挂被推迟了：用户在轮次跑着的时候改了 MCP / 技能 / 插件配置。
   * 跑着时不能卸会话（那一轮的事件会没有出口），轮次结束时补上这一次。
   */
  remountPending: false,
  policyChanging: false,
  /** 正在恢复中的会话 id；界面据此显示「载入中」而不是一片空白。 */
  loadingSession: "",
  updating: false,
  /** 正在后台下载新版本。 */
  updateDownloading: false,
  /** 新版本已经下好，重启就能用。 */
  updateReady: false,
  /** 升级包的下载进度，0~100；没有 content-length 时是 -1（只知道在下）。 */
  updateProgress: -1,
  updateReceived: 0,
  updatePhase: "checking" as UpdatePhase,
  error: "",
});

/**
 * 把 Vue 的响应式代理剥成纯对象，再交给 IPC。
 *
 * Electron 的 invoke 走结构化克隆，**克隆不了 Proxy**——会抛
 * 「An object could not be cloned」。reactive() 里读出来的每个对象都是代理，
 * 所以 `[...state.list, newItem]` 这种写法在列表非空时必然失败。
 *
 * 这个 bug 的表现很迷惑：第一条能加进去（那时列表是空的，数组里只有新建的
 * 纯对象），第二条就开始失败。凡是把既有元素原样带过去的写法（展开、filter）
 * 都要先过这里；`.map(x => ({ ...x }))` 因为重建了对象反而是安全的。
 */
/** 插件配置缓存的键：渠道插件按连接分开存。 */
export function pluginConfigKey(uuid: string, connectionId = ""): string {
  return connectionId ? `${uuid}:${connectionId}` : uuid;
}

function plain<T>(value: T): T {
  return JSON.parse(JSON.stringify(value)) as T;
}

/** 侧边栏里那个会话叫什么，给错误条用。 */
function sessionLabel(sessionId: string): string {
  const found = state.sessions.find((session) => session.id === sessionId);
  return found?.title || t("另一个会话");
}

export type { AppConfigView, TimelineEntry, LiveSession };

export const store = readonly(state);

function updateQueue(id: string, pending: PendingSubmission[], automatic: string[] = []): void {
  state.queuedAutomatic[id] = automatic;
  state.queuedInputs[id] = pending.filter(item => item.state === "queued" && item.payload.mode === "queue");
  const ids = new Set(state.queuedInputs[id].map(item => item.requestId));
  for (const entry of state.live[id]?.timeline ?? []) {
    if (entry.kind === "user" && entry.pending && ids.has(entry.requestId ?? "")) {
      entry.queued = true;
      entry.text = state.queuedInputs[id].find(item => item.requestId === entry.requestId)!.payload.text;
    }
  }
}


function previewSession(id: string): boolean {
  return id === state.sessionId || (!!id && id === state.sideSessionId);
}

function putFilePreview(preview: FilePreviewState, activate = true, previousRequest = preview.request): void {
  let index = state.filePreviews.findIndex(tab => tab.request === previousRequest);
  if (index < 0) index = state.filePreviews.findIndex(tab => tab.sessionId === preview.sessionId && tab.path === preview.path);
  const wasActive = index >= 0 && state.filePreview?.request === state.filePreviews[index]!.request;
  const duplicateActive = state.filePreviews.some(tab => tab.request === state.filePreview?.request && tab.sessionId === preview.sessionId && tab.path === preview.path);
  if (index >= 0) {
    preview.referencePath ??= state.filePreviews[index]!.referencePath;
    preview.reading ??= state.filePreviews[index]!.reading;
    state.filePreviews[index] = preview;
  } else state.filePreviews.push(preview);
  state.filePreviews = state.filePreviews.filter(tab => tab.request === preview.request || tab.sessionId !== preview.sessionId || tab.path !== preview.path);
  if (activate || wasActive || duplicateActive) state.filePreview = preview;
}

function acceptUpdateStatus(status: UpdateStatusView): void {
  // A temporary check failure must not hide an active download or a ready package.
  if (status.error && state.update?.hasUpdate) return;
  if (state.update?.latest !== status.latest || !status.hasUpdate) state.updateReady = false;
  state.update = status;
  if (status.hasUpdate && status.canInstall && status.autoPrepare !== false) void actions.prepareUpdate();
}

function persistSideSessions(): void {
  try { localStorage.setItem("aiclaw.side-sessions", JSON.stringify({ ids: state.sideSessionIds, active: state.sideSessionId })); } catch { /* Optional layout preference. */ }
}

export const actions = {
  /**
   * 拉起界面需要的全部状态。
   *
   * 整段包在 try 里，是因为这里失败过一次而且**完全看不出来**：preload 没加载成功时
   * window.aiclaw 是 undefined，第一行就抛，config 停在 null，配置页的 v-if 什么都
   * 不渲染——用户看到的是一片空白，没有任何线索。宁可把原因摆在错误条上。
   */
  async bootstrap(): Promise<void> {
    if (!window.aiclaw) {
      // preload 没注入。这是构建问题不是配置问题，说清楚免得用户去翻设置。
      state.error =
        t("本地桥接未加载（preload 注入失败），界面无法读写配置。这是构建问题：重新执行 make build 再启动；仍然如此请带上这条信息找开发。");
      return;
    }
    try {
      state.config = (await window.aiclaw.config.read()) as AppConfigView;
      setLocale(normalizeLocale(state.config.language));
      state.model = state.config.model;
      state.providerId = state.config.providerId;
      const [profiles, groups, mcpServers, skills] = await Promise.all([
        window.aiclaw.profiles.list(), window.aiclaw.groups.read(), window.aiclaw.mcp.read(), window.aiclaw.skills.list(state.sessionId),
      ]);
      state.profiles = profiles as {
        id: string;
        label: string;
        description: string;
      }[];
      state.groups = groups as SessionGroupsView;
      state.mcpServers = mcpServers as McpServerView[];
      state.skills = skills as SkillView[];
    } catch (error) {
      state.error = t("读取本地配置失败：{error}", { error: describeError(error) });
      return;
    }

    window.aiclaw.on.computerStatus(payload => {
      computerRevision++;
      state.computer = payload as ComputerControlState;
    });
    const revision = computerRevision;
    void window.aiclaw.computer.status().then(status => {
      if (revision === computerRevision) state.computer = status as ComputerControlState;
    }).catch(() => undefined);

    const cancelledHostRequests = new Set<string>();
    const completedHostTurns = new Set<string>();
    let hostGeneration = 0;
    window.aiclaw.on.agentEvent((payload) => {
      const event = payload as AgentEventPayload;
      if (event.method === "host/requestCancelled") {
        const id = String((event.params as { id: string | number }).id);
        cancelledHostRequests.add(id);
        state.approvals = state.approvals.filter((approval) => approval.id !== id);
        state.questions = state.questions.filter((question) => question.id !== id);
      }
      if (event.method === "session/reasoningUpdated") {
        const updated = event.params as {sessionId: string; reasoningEffort: string};
        if (updated.sessionId === state.sessionId && state.sessionInfo) state.sessionInfo = {...state.sessionInfo, reasoningEffort: updated.reasoningEffort};
      }
      if (event.method === "session/toolsUpdated") {
        const updated = event.params as {sessionId:string;tools:string[];mcpStatus:Record<string,string>;foldedTools:string[]};
        if (updated.sessionId === state.sessionId && state.sessionInfo) state.sessionInfo = {...state.sessionInfo,tools:updated.tools,mcpStatus:updated.mcpStatus,foldedTools:updated.foldedTools};
      }
      const queued = event.params as { sessionId?: string; pending?: PendingSubmission[]; queuedRequestIds?: string[] };
      if (event.method === "session/queueUpdated" && queued.sessionId) {
        queueRevisions.set(queued.sessionId, (queueRevisions.get(queued.sessionId) ?? 0) + 1);
        updateQueue(queued.sessionId, queued.pending ?? [], queued.queuedRequestIds);
      }
      if (event.method === "session/searchPartial") {
        const partial=event.params as {requestId:string;keyword:string;sessions:SessionSummaryView[]};
        if(state.sessionSearch.loading && partial.requestId===state.sessionSearch.requestId && partial.keyword===state.sessionSearch.keyword){
          const found=new Map(state.sessionSearch.results.map(item=>[item.id,item]));
          for(const item of partial.sessions)found.set(item.id,item);
          state.sessionSearch.results=[...found.values()].slice(0,50);
        }
        return;
      }
      if (event.method === "turn/runtime") return;
      const applied = applyAgentEvent(state.live, payload as AgentEventPayload, state.sessionId, state.view === "chat" ? [state.sessionId, state.sideSessionId] : []);
      // 错误条是全局的：后台那个会话出错也要让人看见，不然它就静静地停了。
      if (applied.error) {
        const label = applied.sessionId === state.sessionId ? "" : t("{label}：", { label: sessionLabel(applied.sessionId) });
        state.error = label + applied.error;
      }
      // 没见过的会话开跑了，侧边栏要立刻有它：微信来一条消息就是一个新会话，
      // 只在轮次结束时刷新的话，它要等答案生成完才出现在列表里。
      if (
        applied.method === "turn/started" &&
        applied.sessionId &&
        !state.sessions.some((session) => session.id === applied.sessionId)
      ) {
        void actions.refreshSessions();
      }
      // 标题与轮次数变了，侧边栏跟一下。
      if (applied.method === "turn/completed") {
        void actions.refreshSessions();
        // 一轮结束（完成、失败、中断），它没回答的问题就作废了：内核那边已经不等了。
        const turnId = (event.params as {turnId?: string}).turnId;
        completedHostTurns.add(`${applied.sessionId}:${turnId}`);
        for (const approval of state.approvals) if (approval.sessionId === applied.sessionId && approval.turnId === turnId) cancelledHostRequests.add(approval.id);
        for (const question of state.questions) if (question.sessionId === applied.sessionId && question.turnId === turnId) cancelledHostRequests.add(question.id);
        state.approvals = state.approvals.filter((approval) => approval.sessionId !== applied.sessionId || approval.turnId !== turnId);
        state.questions = state.questions.filter((question) => question.sessionId !== applied.sessionId || question.turnId !== turnId);
        // 跑着时被推迟的重挂，现在补上（只补当前看着的会话；别的会话点开时自然会重挂）。
        if (state.remountPending && applied.sessionId === state.sessionId && !state.queuedInputs[applied.sessionId]?.length) {
          void actions.remountCurrentSession();
        }
      }
    });
    window.aiclaw.on.schedules((payload) => {
      state.schedules = payload as ScheduledTaskView[];
      state.schedulesError = "";
    });
    // 点了定时任务的系统通知：打开那次运行开的会话。
    window.aiclaw.on.openSession((payload) => {
      void actions.openSession(String(payload));
    });
    void actions.loadSchedules();
    window.aiclaw.on.approval((payload) => {
      const approval = payload as ApprovalPayload;
      if (!state.approvals.some((item) => item.id === approval.id)) state.approvals.push(approval);
    });
    let configurationRevision = 0;
    window.aiclaw.on.configuration((payload) => { configurationRevision++; state.configurations = payload as ConfigurationCard[]; });
    const initialConfigurationRevision = configurationRevision;
    void window.aiclaw.configuration.pending().then(cards => {
      if (configurationRevision === initialConfigurationRevision) state.configurations = cards as ConfigurationCard[];
    }).catch(error => actions.showError(describeError(error)));
    window.aiclaw.on.question((payload) => {
      const question = payload as QuestionPayload;
      if (!completedHostTurns.has(`${question.sessionId}:${question.turnId}`)
        && !cancelledHostRequests.has(question.id)
        && !state.questions.some((item) => item.id === question.id)) state.questions.push(question);
    });
    const pendingHostGeneration = hostGeneration;
    void window.aiclaw.question
      .pending()
      .then((pending) => {
        for (const question of pending as QuestionPayload[]) {
          if (hostGeneration === pendingHostGeneration && !completedHostTurns.has(`${question.sessionId}:${question.turnId}`) && !cancelledHostRequests.has(question.id) && !state.questions.some((item) => item.id === question.id)) state.questions.push(question);
        }
      })
      .catch(() => undefined);
    // 渲染进程是会被重新加载的（休眠后被系统回收，见主进程 render-process-gone）；
    // 那之前弹出、还没回应的审批只推过一次，要主动拉回来，不然那一轮一直卡着。
    void window.aiclaw.approval
      .pending()
      .then((pending) => {
        for (const approval of pending as ApprovalPayload[]) {
          if (hostGeneration === pendingHostGeneration && !completedHostTurns.has(`${approval.sessionId}:${approval.turnId}`) && !cancelledHostRequests.has(approval.id) && !state.approvals.some((item) => item.id === approval.id)) state.approvals.push(approval);
        }
      })
      .catch(() => undefined);
    window.aiclaw.on.runtimeStatus((payload) => {
      state.runtime = payload as RuntimeStatus;
      // 运行时一停，内存里跑着的轮次全没了；不清的话「正在执行」会一直亮着。
      if (state.runtime.state !== "ready") {
        hostGeneration++;
        cancelledHostRequests.clear();
        completedHostTurns.clear();
        sessionRestoreRequest++;
        sideReady.clear();
        ++sideRestoreRequest;
        state.sideSessionId = ""; state.sideLoading = false; state.sideSessionReady = false; state.sideError = "";
        state.loadingSession = "";
        state.sessionInfo = null;
        state.configurations = [];
        state.approvals = [];
        state.questions = [];
        for (const record of Object.values(state.live)) record.busy = false;
      }
      if (state.runtime.state === "failed") {
        state.error = state.runtime.detail ?? t("本地运行时启动失败");
      }
    });
    window.aiclaw.on.updateProgress((payload) => {
      const { received, total, phase } = payload as { received: number; total: number; phase?: UpdatePhase };
      state.updateReceived = received;
      state.updatePhase = phase ?? "downloading";
      state.updateProgress = total > 0 ? Math.round((received / total) * 100) : -1;
    });
    window.aiclaw.on.updateCheck((payload) => {
      acceptUpdateStatus(payload as UpdateStatusView);
    });
  },

  /** 重读配置：主进程自己改了配置（比如重新生成了浏览器配对码）之后调。 */
  async reloadConfig(): Promise<void> {
    state.config = (await window.aiclaw.config.read()) as AppConfigView;
  },

  async saveConfig(patch: Partial<AppConfigView>): Promise<void> {
    // 必须过 plain()：patch 里的嵌套对象（角色模型那一组）常常是从 store 里
    // 读出来再改的，而 store 是 readonly() 包过的——那些值是 Proxy，
    // 结构化克隆克隆不了，IPC 会直接抛。带原始值的 patch 一直没事，
    // 所以这个坑到有嵌套对象的配置项时才露出来。
    if ("profile" in patch && state.policyChanging) throw new Error(t("权限正在更新，请稍后再试"));
    if ("profile" in patch) state.policyChanging = true;
    try { state.config = (await window.aiclaw.config.write(plain(patch))) as AppConfigView; }
    finally { if ("profile" in patch) state.policyChanging = false; }
    setLocale(normalizeLocale(state.config.language));
    // 审批档位的名称与说明是主进程按语言给的，换了语言重新取一次。
    if ("language" in patch) state.profiles = (await window.aiclaw.profiles.list()) as typeof state.profiles;
    // 还没开会话时顶部显示的就是默认模型，跟着配置走。
    if (!state.sessionId) {
      state.model = state.config.model;
      state.providerId = state.config.providerId;
    }
  },

  /**
   * 给当前会话挑一个工作区。取消选择就什么都不做。
   *
   * 工作区是**按会话**的：同一个人上午在改仓库 A、下午在整理一份报告，
   * 那是两个会话、两个地方。早先是一个全局工作目录，所有会话共用
   * ~/Workspace，而用户真正想让 Agent 干活的地方在别处。
   */
  async pickWorkspace(): Promise<void> {
    const dir = (await window.aiclaw.dialog.pickDirectory()) as string | null;
    if (dir) await actions.setWorkspace(dir);
  },

  /** 设置（空串表示清掉）当前会话的工作区。 */
  async setWorkspace(workspace: string): Promise<void> {
    if (!state.sessionId) return;
    try {
      const applied = (await window.aiclaw.session.setWorkspace({
        sessionId: state.sessionId,
        workspace,
      })) as string;
      if (state.sessionInfo) state.sessionInfo = { ...state.sessionInfo, workspace: applied };
      await actions.refreshSessions();
    } catch (error) {
      state.error = describeError(error);
    }
  },

  // ---------- 运行时与会话 ----------

  /**
   * 拉起本地运行时。
   *
   * 不需要先配好模型：模型服务的清单就在内核那边的库里，配置页要靠运行时
   * 才能读写它。所以应用一启动就拉，配没配模型只决定接下来开不开会话。
   */
  async startRuntime(): Promise<void> {
    state.error = "";
    try {
      await window.aiclaw.runtime.start();
      // start() 返回就是起来了。状态推送通常先到，但别赌顺序——App.vue 接下来
      // 就要按这个状态决定开不开会话。
      state.runtime = { state: "ready" };
      const [listed] = await Promise.all([actions.refreshSessions(), actions.loadProviders()]);
      if (listed) await actions.restoreSideSessions();
    } catch (error) {
      state.error = t("启动本地运行时失败：{error}", { error: describeError(error) });
    }
  },

  /**
   * 接着上次的会话；一个都没有时才开新的。
   *
   * 接着上次而不是每次都开新的：每次都开新会话的话，侧边栏会攒出一串
   * 从没说过话的「未命名会话」。真想要新的，左上角就是「新对话」。
   */
  async resumeLatest(): Promise<void> {
    const latest = state.sessions[0];
    if (latest) await actions.openSession(latest.id);
    else await actions.newSession();
  },

  /**
   * 开一个新会话。模型用配置页的默认值——临时换模型不该变成长期设置。
   *
   * 未指定工作区时，宿主默认使用 Home 下的 aiclaw 目录。
   * 传 workspace 是给「从某个会话的工作区接着开一个」用的。
   */
  async newSession(workspace?: string, projectId?: string): Promise<void> {
    sessionRestoreRequest++;
    state.searchTarget = null;
    state.loadingSession = "";
    state.sessionLoadError = "";
    state.view = "chat";
    const info = (await window.aiclaw.session.start({ workspace, projectId })) as SessionStartView;
    state.sessionId = info.sessionId;
    void actions.loadSessionSkills(info.sessionId);
    state.sessionInfo = info;
    state.model = info.model;
    state.providerId = info.providerId;
    state.live[info.sessionId] = newLive();
    state.groups = await window.aiclaw.groups.read() as SessionGroupsView;
    await actions.refreshSessions();
  },

  /** 打开一个已有会话，连同它的历史一起还原。 */
  /**
   * 打开一个已有会话。
   *
   * **先切过去，再等数据。** 恢复要重挂 MCP，而远端 server 的握手可能要几秒；
   * 早先整段 await 完才换界面，那几秒里点了没反应、也没有任何提示，看起来像卡死。
   * 现在立刻切过去显示已有的记录（有活动记录就是它，没有就是空的加一个「载入中」），
   * 历史回来了再填。慢是另一回事，把界面按住是错的。
   */
  async openSession(sessionId: string, itemId?: string): Promise<void> {
    state.searchTarget = itemId ? { sessionId, itemId } : null;
    if (itemId) {
      state.fileBrowser = false;
      state.filePreview = null;
    }
    state.view = "chat";
    ensureLive(state.live, sessionId).unread = false;
    if (sessionId === state.sessionId && (state.loadingSession === sessionId || state.sessionInfo?.sessionId === sessionId)) return;
    const request = ++sessionRestoreRequest;
    state.error = "";
    state.sessionLoadError = "";
    state.sessionId = sessionId;
    state.skills = [];
    // 这个会话还没有任何记录时先建一个空的：界面要有东西可渲染。
    const record = ensureLive(state.live, sessionId);
    const revision = record.revision ?? 0;
    state.sessionInfo = null;
    state.loadingSession = sessionId;
    try {
      const info = (await window.aiclaw.session.resume(sessionId)) as SessionStartView;
      // 等的这几秒里用户可能又切走了；切走了就别把结果盖到别人头上。
      if (state.sessionId !== sessionId || request !== sessionRestoreRequest) return;
      state.sessionInfo = info;
      state.model = info.model;
      state.providerId = info.providerId;
      void actions.refreshQueue(sessionId);
      // Merge events received during the RPC, even if their turn has already finished.
      // An idle session with no new events can use the authoritative snapshot directly.
      restoreSessionHistory(record, info.history ?? [], revision);
      if ((record.revision ?? 0) === revision) { record.turnId = info.turnId; record.busy = !!info.turnId; }
    } catch (error) {
      const reason = describeError(error);
      try {
        const history = await window.aiclaw.session.history(sessionId);
        if (state.sessionId === sessionId && request === sessionRestoreRequest) {
          restoreSessionHistory(record, history, revision);
          state.sessionLoadError = t("当前为只读历史。恢复原服务后重试，或在下方选择其他模型继续：{error}", { error: reason });
        }
      } catch {
        if (state.sessionId === sessionId && request === sessionRestoreRequest) state.sessionLoadError = t("打开会话失败：{error}", { error: reason });
      }
    } finally {
      if (state.loadingSession === sessionId && request === sessionRestoreRequest) {
        state.loadingSession = "";
        void actions.loadSessionSkills(sessionId);
      }
    }
  },

  clearSearchTarget(): void {
    state.searchTarget = null;
  },

  // Closing the pane retains its tabs for the next open/restart.
  closeSideSession(): void {
    ++sideRestoreRequest;
    state.sideSessionId = ""; state.sideLoading = false; state.sideSessionReady = false; state.sideError = "";
    persistSideSessions();
  },

  closeSideTab(sessionId: string): void {
    state.sideSessionIds = state.sideSessionIds.filter(id => id !== sessionId);
    if (state.sideSessionId === sessionId) {
      actions.closeSideSession();
      const next = state.sideSessionIds.at(-1);
      if (next) void actions.openSideSession(next);
    }
    persistSideSessions();
  },

  async restoreSideSessions(): Promise<void> {
    try {
      const saved = JSON.parse(localStorage.getItem("aiclaw.side-sessions") ?? "null");
      if (!saved || !Array.isArray(saved.ids)) return;
      const available = new Set(state.sessions.filter(session => !session.archivedAt).map(session => session.id));
      state.sideSessionIds = [...new Set<string>(saved.ids.filter((id: unknown): id is string => typeof id === "string" && available.has(id)))];
      if (state.sideSessionIds.includes(saved.active)) await actions.openSideSession(saved.active);
      else persistSideSessions();
    } catch { /* Ignore invalid or unavailable storage. */ }
  },

  async openSideSession(sessionId: string): Promise<void> {
    if (!sessionId) return;
    const request = ++sideRestoreRequest;
    if (!state.sideSessionIds.includes(sessionId)) state.sideSessionIds.push(sessionId);
    state.fileBrowser = false; state.filePreview = null;
    state.sideSessionId = sessionId; state.sideError = "";
    persistSideSessions();
    const record = ensureLive(state.live, sessionId); record.unread = false;
    if (sideReady.has(sessionId)) { state.sideLoading = false; state.sideSessionReady = true; return; }
    state.sideLoading = true; state.sideSessionReady = false;
    const revision = record.revision ?? 0;
    try {
      const info = await window.aiclaw.session.resume(sessionId, undefined, false) as SessionStartView;
      if (request !== sideRestoreRequest) return;
      restoreSessionHistory(record, info.history ?? [], revision);
      if ((record.revision ?? 0) === revision) { record.turnId = info.turnId; record.busy = !!info.turnId; }
      sideReady.add(sessionId);
      state.sideSessionReady = true;
      void actions.refreshQueue(sessionId);
    } catch (error) {
      if (request !== sideRestoreRequest) return;
      state.sideError = describeError(error);
      try {
        const history = await window.aiclaw.session.history(sessionId);
        if (request === sideRestoreRequest) restoreSessionHistory(record, history, revision);
      } catch { /* Keep already received live evidence. */ }
    } finally { if (request === sideRestoreRequest) state.sideLoading = false; }
  },

  async refreshSessions(): Promise<boolean> {
    try {
      state.sessions = (await window.aiclaw.session.list()) as SessionSummaryView[];
      state.groups = await window.aiclaw.groups.read() as SessionGroupsView;
      return true;
    } catch {
      // 列表拉不到不该打断正在进行的对话，静默即可——侧边栏空着就空着。
      return false;
    }
  },

  /**
   * 按关键词找会话。标题与正文都找，命中的那一段由内核给出。
   *
   * 每次打字都打一遍内核：这是本机 SQLite 上的一次 LIKE，几百个会话的量级
   * 比在渲染层维护一份全文索引简单得多，也不会和真实数据不同步。
   * 防抖在界面那边做。
   */
  async searchSessions(keyword: string): Promise<void> {
    const previous=state.sessionSearch.requestId;
    const requestId=crypto.randomUUID();
    state.sessionSearch.requestId=requestId;
    state.sessionSearch.keyword=keyword;
    state.sessionSearch.error="";
    state.sessionSearch.results=[];
    if(previous)void window.aiclaw.session.cancelSearch(previous).catch(()=>{});
    state.sessionSearch.loading=!!keyword.trim();
    if(!keyword.trim()){state.sessionSearch.requestId="";return;}
    try {
      const found=await window.aiclaw.session.search(keyword,requestId) as SessionSummaryView[];
      if(state.sessionSearch.requestId===requestId)state.sessionSearch.results=found;
    } catch(error) {
      if(state.sessionSearch.requestId===requestId)state.sessionSearch.error=describeError(error);
    } finally {
      if(state.sessionSearch.requestId===requestId){state.sessionSearch.loading=false;state.sessionSearch.requestId="";}
    }
  },

  /**
   * 归档会话：从侧边栏收起来，设置 → 已归档里能恢复。内核连同它开出的子 agent 一起归档，
   * 还在跑的会先停下。
   */
  async renameSession(sessionId: string, title: string): Promise<void> {
    const result = await window.aiclaw.session.rename(sessionId, title);
    for (const list of [state.sessions, state.archived, state.sessionSearch.results]) {
      const session = list.find(item => item.id === sessionId);
      if (session) session.title = result.title;
    }
    await actions.refreshSessions();
    if (state.sessionSearch.keyword.trim()) await actions.searchSessions(state.sessionSearch.keyword);
  },

  async archiveSession(sessionId: string): Promise<void> {
    const changed = ((await window.aiclaw.session.archive(sessionId, true)) as string[] | undefined) ?? [sessionId];
    state.sideSessionIds = state.sideSessionIds.filter(id => !changed.includes(id));
    for (const id of changed) { delete state.live[id]; sideReady.delete(id); }
    if (changed.includes(state.sideSessionId)) actions.closeSideSession();
    persistSideSessions();
    if (changed.includes(state.sessionId)) {
      state.sessionId = "";
      state.sessionInfo = null;
    }
    await actions.refreshSessions();
  },

  /** 恢复归档的会话（连同子 agent），回到侧边栏原来的分组。 */
  async restoreSession(sessionId: string): Promise<void> {
    await window.aiclaw.session.archive(sessionId, false);
    await Promise.all([actions.refreshSessions(), actions.loadArchived()]);
  },

  async loadArchived(): Promise<void> {
    try {
      state.archived = (await window.aiclaw.session.archived()) as SessionSummaryView[];
    } catch {
      state.archived = [];
    }
  },

  /** 删会话。内核会连同它开出的子 agent 一起删，回来的是删掉的全部 id。 */
  async deleteSession(sessionId: string): Promise<void> {
    const removed = ((await window.aiclaw.session.remove(sessionId)) as string[] | undefined) ?? [sessionId];
    state.sideSessionIds = state.sideSessionIds.filter(id => !removed.includes(id));
    for (const id of removed) { delete state.live[id]; sideReady.delete(id); forgetDraft(id); }
    if (removed.includes(state.sideSessionId)) actions.closeSideSession();
    persistSideSessions();
    if (removed.includes(state.sessionId)) {
      state.sessionId = "";
      state.sessionInfo = null;
    }
    await actions.refreshSessions();
    state.groups = (await window.aiclaw.groups.read()) as SessionGroupsView;
  },

  // ---------- 分组 ----------

  async createGroup(name: string): Promise<void> {
    state.groups = (await window.aiclaw.groups.create(name)) as SessionGroupsView;
  },

  async saveProject(input: import("../shared/projects").ProjectInput): Promise<void> {
    state.groups = await window.aiclaw.groups.saveProject(plain(input)) as SessionGroupsView;
  },

  async renameGroup(groupId: string, name: string): Promise<void> {
    state.groups = (await window.aiclaw.groups.rename({ groupId, name })) as SessionGroupsView;
  },

  /** 删分组不删会话：成员回到「未分组」。 */
  async deleteGroup(groupId: string): Promise<void> {
    state.groups = (await window.aiclaw.groups.remove(groupId)) as SessionGroupsView;
  },

  /** 折叠 / 展开一个分组。主进程同时记下「看过了」，折叠后据此数新消息。 */
  async collapseGroup(groupId: string, collapsed: boolean): Promise<void> {
    state.groups = (await window.aiclaw.groups.collapse(groupId, collapsed)) as SessionGroupsView;
  },

  async assignSession(sessionId: string, groupId: string | null): Promise<void> {
    state.groups = (await window.aiclaw.session.assign({
      sessionId,
      groupId,
    })) as SessionGroupsView;
  },

  // ---------- 自定义 MCP server ----------

  /** 取可变副本：store 是 readonly() 包过的，直接改它的元素会被 DeepReadonly 挡住。 */
  getMcpServers(): McpServerView[] {
    return state.mcpServers.map((server) => ({
      ...server,
      args: server.args ? [...server.args] : undefined,
      env: server.env ? { ...server.env } : undefined,
      headers: server.headers ? { ...server.headers } : undefined,
    }));
  },

  async saveMcpServers(servers: McpServerView[]): Promise<void> {
    state.mcpServers = (await window.aiclaw.mcp.write(plain(servers))) as McpServerView[];
    await actions.remountCurrentSession();
  },

  /**
   * 让当前会话按现在的配置重挂一遍：MCP server、技能、插件、搜索引擎。
   *
   * 不做这一步的话，用户在 MCP 页加了一个 server，回到正在聊的会话里它并不在——
   * 只有开新会话或切到别的会话再切回来才会挂上，而界面上什么都不会说，
   * 用户只会得出「配了没用」。轮次正在跑时不动它：卸掉会让那一轮的事件没有出口。
   */
  async remountCurrentSession(): Promise<void> {
    if (!state.sessionId) return;
    if (state.busy) {
      // 现在不能动，记下来，turn/completed 时补。不记的话用户会得出「配了没用」，
      // 直到切一次会话才生效。
      state.remountPending = true;
      return;
    }
    state.remountPending = false;
    try {
      const info = (await window.aiclaw.session.resume(state.sessionId)) as SessionStartView;
      state.sessionInfo = info;
      state.model = info.model;
      state.providerId = info.providerId;
    } catch (error) {
      state.error = t("重新挂载失败：{error}", { error: describeError(error) });
    }
  },

  /**
   * 打开模型在对话里提到的那个文件。
   *
   * 校验全在主进程：路径按会话工作区解析、必须真的存在、可执行的那几类只
   * 「在访达里显示」、凭据目录直接拒。这里只负责把结果说给用户听——
   * 点了没反应是最糟的，所以拒绝和找不到都要出现在错误条上。
   */
  /**
   * 读一个产出物用于内联显示。路径来自模型输出，校验在主进程。
   *
   * 读失败不进错误条：一张显示不出来的图旁边写一句原因就够了，不该盖住
   * 正在进行的对话。
   */
  async readMedia(path: string, sessionId?: string): Promise<MediaFilePreview> {
    return (await window.aiclaw.files.media(path, sessionId || state.sessionId)) as MediaFilePreview;
  },

  async revealWorkspace(path: string, sessionId?: string): Promise<void> {
    try { await window.aiclaw.files.revealWorkspace(path, sessionId || state.sessionId); }
    catch (error) { state.error = describeError(error); }
  },

  savePreviewReading(request: number, reading: NonNullable<FilePreviewState["reading"]>): void {
    const tab = state.filePreviews.find(tab => tab.request === request);
    if (tab) tab.reading = plain(reading);
  },

  closeFileBrowser(): void { state.fileBrowser = false; },
  closeFilePreview(): void { state.filePreview = null; state.filePreviews = []; },

  activateFilePreview(request: number): void {
    state.fileBrowser = false;
    const preview = state.filePreviews.find(tab => tab.request === request && previewSession(tab.sessionId));
    if (preview) state.filePreview = preview;
  },

  closePreviewTab(request: number): void {
    const index = state.filePreviews.findIndex(tab => tab.request === request);
    if (index < 0) return;
    const active = state.filePreview?.request === request;
    state.filePreviews.splice(index, 1);
    if (active) state.filePreview = state.filePreviews[Math.min(index, state.filePreviews.length - 1)] ?? null;
  },

  previewChange(change: FileChange): void {
    state.fileBrowser = false;
    putFilePreview({ request: ++previewRequest, sessionId: state.sessionId, path: change.path,
      content: change.after, language: fileLanguage(change.path) ?? "plaintext", loading: false, error: "", change: plain(change), reading: { mode: "diff", layout: "split", positions: {} } });
  },

  async compareFilePreview(): Promise<void> {
    const preview = state.filePreview;
    if (!preview || preview.loading || !previewSession(preview.sessionId)) return;
    const request = ++previewRequest;
    putFilePreview({ ...preview, request, loading: true, error: "", notice: "" });
    try {
      const changes = await window.aiclaw.session.changes(preview.sessionId) as FileChange[];
      const tab = state.filePreviews.find(tab => tab.request === request);
      if (!tab || !previewSession(preview.sessionId)) return;
      const change = changes.filter(change => change.path === preview.path).sort((a, b) => b.createdAt - a.createdAt)[0];
      if (change) putFilePreview({ ...tab, content: change.after, language: fileLanguage(change.path) ?? "plaintext", loading: false, change: plain(change), reading: { mode: "diff", layout: tab.reading?.layout ?? "split", positions: {} } }, false);
      else { tab.loading = false; tab.notice = t("暂无改动记录"); }
    } catch (error) {
      const tab = state.filePreviews.find(tab => tab.request === request);
      if (tab && previewSession(preview.sessionId)) { tab.loading = false; tab.error = describeError(error); }
    }
  },

  async refreshFilePreview(): Promise<void> {
    const preview = state.filePreview;
    if (preview && !preview.loading && previewSession(preview.sessionId)) await actions.openFile(preview.path, true, preview.sessionId);
  },

  async checkFilePreviews(): Promise<void> {
    if (checkingPreviews || !state.filePreview || state.view !== "chat") return;
    checkingPreviews = true;
    try {
      await Promise.all(state.filePreviews.map(async tab => {
        if (tab.loading || tab.change || tab.version === undefined || !previewSession(tab.sessionId)) return;
        const current = () => previewSession(tab.sessionId) && state.filePreviews.includes(tab);
        try {
          const result = await window.aiclaw.files.preview(tab.referencePath ?? tab.path, tab.sessionId, tab.version) as TextFilePreview | null | false;
          if (!current() || result === false) return;
          if (result === null) throw new Error(t("这不是一个文件"));
          putFilePreview({ ...tab, ...result, error: "" }, false);
        } catch (error) {
          if (current()) { tab.error = describeError(error); tab.version = ""; }
        }
      }));
    } finally { checkingPreviews = false; }
  },

  async openFile(path: string, refresh = false, targetSessionId?: string): Promise<void> {
    const sessionId = targetSessionId || state.sessionId;
    if (!previewSession(sessionId)) return;
    state.fileBrowser = false;
    const language = fileLanguage(path);
    const mediaType = fileMediaType(path);
    if ((!language && !mediaType) || !sessionId) return actions.openSystemFile(path, sessionId);
    const existing = state.filePreviews.find(tab => tab.sessionId === sessionId && (tab.path === path || tab.referencePath === path));
    if (existing && !refresh) { actions.activateFilePreview(existing.request); return; }
    const request = ++previewRequest;
    putFilePreview({ request, sessionId, path, referencePath: existing?.referencePath ?? path, content: "", language: language ?? "", loading: true, error: "" });
    try {
      const result = mediaType ? { media: await actions.readMedia(path, sessionId) }
        : (await window.aiclaw.files.preview(path, sessionId)) as TextFilePreview | null;
      const tab = state.filePreviews.find(tab => tab.request === request);
      if (!tab || !previewSession(sessionId)) return;
      if (!result) { actions.closePreviewTab(request); await actions.openSystemFile(path, sessionId); return; }
      putFilePreview({ ...tab, ...result, loading: false }, false);
    } catch (error) {
      const tab = state.filePreviews.find(tab => tab.request === request);
      if (tab && previewSession(sessionId)) { tab.error = describeError(error); tab.loading = false; if (!mediaType) tab.version = ""; }
    }
  },

  async openSystemFile(path: string, sessionId?: string): Promise<void> {
    try {
      const result = (await window.aiclaw.files.open(path, sessionId)) as {
        ok: boolean;
        action: string;
        detail: string;
      };
      if (!result.ok) state.error = result.detail;
      else if (result.action === "reveal") state.error = result.detail;
    } catch (error) {
      state.error = describeError(error);
    }
  },

  /**
   * 试连一个 MCP server，列出它的工具。
   *
   * 挂载只发生在开会话时，配置页上原来看不到「通不通」——用户填完地址
   * 只能去开个会话再回来翻状态。这里直接给结论。
   */
  async probeMcp(server: McpServerView): Promise<McpProbeView> {
    return (await window.aiclaw.mcp.probe(plain(server))) as McpProbeView;
  },

  // ---------- 技能 ----------

  /**
   * 重扫技能目录。顺带把当前会话重挂一遍：用户往 ~/.agents/skills 丢了一个新技能
   * 之后点的就是这个刷新，只更新列表不重挂的话，列表里有、会话里没有。
   */
  async loadSessionSkills(sessionId: string): Promise<void> {
    state.skills = [];
    try {
      const skills = await window.aiclaw.skills.list(sessionId) as SkillView[];
      if (state.sessionId === sessionId) state.skills = skills;
    } catch (error) {
      if (state.sessionId === sessionId) state.error = describeError(error);
    }
  },

  async refreshSkills(): Promise<void> {
    state.skills = (await window.aiclaw.skills.list(state.sessionId)) as SkillView[];
    await actions.remountCurrentSession();
  },

  async toggleSkill(id: string, enabled: boolean): Promise<void> {
    state.skills = (await window.aiclaw.skills.toggle({ id, enabled, sessionId: state.sessionId })) as SkillView[];
    await actions.remountCurrentSession();
  },

  async deleteSkill(id: string): Promise<void> {
    // 别处目录里的技能删不了，主进程会抛。把原因摆到错误条上，
    // 而不是让这个按钮看起来点了没反应。
    try {
      state.skills = (await window.aiclaw.skills.remove(id, state.sessionId)) as SkillView[];
    } catch (error) {
      state.error = describeError(error);
    }
  },

  async openSkillsDir(): Promise<void> {
    await window.aiclaw.skills.openDir();
  },

  // ---------- 搜索引擎 ----------

  async loadSearchEngines(): Promise<void> {
    state.searchLoading = true;
    state.searchError = "";
    try {
      state.searchEngines = (await window.aiclaw.search.list()) as SearchEngineView[];
    } catch (error) {
      state.searchError = describeError(error);
    } finally {
      state.searchLoading = false;
    }
  },

  async createSearchEngine(params: {
    provider: string;
    name?: string;
    baseUrl?: string;
    apiKey?: string;
    enabled?: boolean;
  }): Promise<SearchEngineView> {
    const created = (await window.aiclaw.search.create(params)) as SearchEngineView;
    await actions.loadSearchEngines();
    return created;
  },

  /** 没给的字段不动；apiKey 给空串表示清掉。 */
  async updateSearchEngine(params: {
    id: number;
    provider?: string;
    name?: string;
    baseUrl?: string;
    apiKey?: string;
    enabled?: boolean;
  }): Promise<void> {
    const updated = (await window.aiclaw.search.update(params)) as SearchEngineView;
    state.searchEngines = state.searchEngines.map((item) => (item.id === updated.id ? updated : item));
    // 启停或换 Key 会改变要不要挂搜索 server；改名字这类不会，但重挂一次无害。
    await actions.remountCurrentSession();
  },

  async deleteSearchEngine(id: number): Promise<void> {
    await window.aiclaw.search.remove(id);
    state.searchEngines = state.searchEngines.filter((item) => item.id !== id);
    await actions.remountCurrentSession();
  },

  async testSearchEngine(id: number, query: string): Promise<{ provider: string; results: SearchHitView[] }> {
    return (await window.aiclaw.search.test({ id, query })) as { provider: string; results: SearchHitView[] };
  },

  // ---------- 插件与通道 ----------

  /** 插件清单、贡献、通道状态与授权一起刷：插件页要的就是这四样。 */
  async loadPlugins(): Promise<void> {
    state.pluginsLoading = true;
    state.pluginsError = "";
    try {
      state.plugins = (await window.aiclaw.plugins.list()) as PluginView[];
      state.contributions = (await window.aiclaw.plugins.contributions()) as PluginContributionsView;
      state.channels = (await window.aiclaw.channels.status()) as ChannelStatusView[];
      state.bindings = (await window.aiclaw.channels.bindings()) as ChannelBindingView[];
    } catch (error) {
      state.pluginsError = describeError(error);
    } finally {
      state.pluginsLoading = false;
    }
  },

  async installPluginFromDirectory(): Promise<void> {
    const dir = (await window.aiclaw.dialog.pickDirectory()) as string | null;
    if (!dir) return;
    await window.aiclaw.plugins.install(dir);
    await actions.loadPlugins();
  },

  /**
   * 启停一个插件。启用即授权：内核会先检查必填配置齐了没有，缺了就拒绝，
   * 原因摆到错误条上。
   */
  async togglePlugin(uuid: string, enabled: boolean): Promise<void> {
    try {
      await window.aiclaw.plugins.toggle({ uuid, enabled });
    } catch (error) {
      state.error = describeError(error);
    }
    await actions.loadPlugins();
    // 技能页也跟着变：插件带的技能随插件启停出现或消失。
    await actions.refreshSkills();
    await actions.remountCurrentSession();
  },

  async deletePlugin(uuid: string): Promise<void> {
    try {
      await window.aiclaw.plugins.remove(uuid);
    } catch (error) {
      state.error = describeError(error);
    }
    await actions.loadPlugins();
    await actions.refreshSkills();
    await actions.remountCurrentSession();
  },

  /** 插件（或它的某个连接）的配置。缓存键见 pluginConfigKey。 */
  async loadPluginConfig(uuid: string, connectionId = ""): Promise<void> {
    state.pluginConfigs[pluginConfigKey(uuid, connectionId)] = (await window.aiclaw.plugins.config(
      uuid,
      connectionId,
    )) as PluginConfigFieldView[];
  },

  /** 空串表示清掉。存完重拉一遍，秘密只会以 isSet 的形式回来。 */
  async setPluginConfig(uuid: string, key: string, value: string, connectionId = ""): Promise<void> {
    try {
      await window.aiclaw.plugins.setConfig({ uuid, key, value, connectionId });
    } catch (error) {
      state.error = describeError(error);
    }
    await actions.loadPluginConfig(uuid, connectionId);
    await actions.loadPlugins();
    await actions.refreshChannels();
  },

  /**
   * 邮件插件：把表单里改过的几项写进配置。出错直接抛给调用方——表单要把原因摆在
   * 按钮旁边，而不是顶上的错误条。
   */
  async saveEmailConfig(uuid: string, changes: Record<string, string>): Promise<void> {
    try {
      await window.aiclaw.plugins.saveEmail(uuid, changes);
    } finally {
      await actions.loadPluginConfig(uuid);
      await actions.loadPlugins();
    }
  },

  async loadSchedules(): Promise<void> {
    try {
      state.schedules = (await window.aiclaw.schedules.list()) as ScheduledTaskView[];
      state.schedulesError = "";
    } catch (error) {
      state.schedulesError = describeError(error);
    }
  },

  /** 新建或修改定时任务。出错抛给表单，写在保存按钮旁边。 */
  async saveSchedule(input: ScheduledTaskInput): Promise<ScheduledTaskView> {
    const saved = (await window.aiclaw.schedules.save(input)) as ScheduledTaskView;
    await actions.loadSchedules();
    return saved;
  },

  async deleteSchedule(id: string): Promise<void> {
    await window.aiclaw.schedules.remove(id);
    await actions.loadSchedules();
  },

  async toggleSchedule(id: string, enabled: boolean): Promise<void> {
    await window.aiclaw.schedules.toggle(id, enabled);
    await actions.loadSchedules();
  },

  /** 立刻跑一次，返回开出来的会话 id。 */
  async runScheduleNow(id: string): Promise<string> {
    const sessionId = (await window.aiclaw.schedules.runNow(id)) as string;
    await actions.loadSchedules();
    await actions.refreshSessions();
    return sessionId;
  },

  /** 邮件插件：用已存的配置试着登录收信、发信服务器。 */
  async testEmail(uuid: string): Promise<EmailTestView> {
    return (await window.aiclaw.plugins.testEmail(uuid)) as EmailTestView;
  },

  /** 给渠道插件加一个连接（一个企微机器人、一个微信号）。返回新连接的 id。 */
  async createConnection(pluginUuid: string, name = ""): Promise<string> {
    try {
      const created = (await window.aiclaw.channels.createConnection(pluginUuid, name)) as { uuid: string };
      await actions.loadPlugins();
      return created.uuid;
    } catch (error) {
      state.error = describeError(error);
      return "";
    }
  },

  async renameConnection(uuid: string, name: string): Promise<void> {
    try {
      await window.aiclaw.channels.renameConnection(uuid, name);
    } catch (error) {
      state.error = describeError(error);
    }
    await actions.loadPlugins();
    await actions.refreshChannels();
  },

  /** 删掉一个连接：停掉它、删掉它的凭据与放行记录。会话本身留着。 */
  async deleteConnection(uuid: string): Promise<void> {
    try {
      await window.aiclaw.channels.deleteConnection(uuid);
    } catch (error) {
      state.error = describeError(error);
    }
    await actions.loadPlugins();
    await actions.refreshChannels();
  },

  async refreshChannels(): Promise<void> {
    try {
      state.channels = (await window.aiclaw.channels.status()) as ChannelStatusView[];
      state.bindings = (await window.aiclaw.channels.bindings()) as ChannelBindingView[];
    } catch (error) {
      state.pluginsError = describeError(error);
    }
  },

  /**
   * 放行一个外部会话。这是入站消息的同意环节——放行前那边发来的消息只被记下。
   * 模型与审批模式按外部会话选择，不继承桌面全局档位。
   */
  async authorizeBinding(input: {
    pluginUuid: string;
    channelId: string;
    connectionId: string;
    externalKey: string;
    providerId: number;
    model: string;
    approvalPolicy: "never" | "bypass";
  }): Promise<void> {
    try {
      await window.aiclaw.channels.authorize(plain(input));
    } catch (error) {
      state.error = describeError(error);
    }
    await actions.refreshChannels();
  },

  async revokeBinding(key: { pluginUuid: string; channelId: string; connectionId: string; externalKey: string }): Promise<void> {
    try {
      await window.aiclaw.channels.revoke(plain(key));
    } catch (error) {
      state.error = describeError(error);
    }
    await actions.refreshChannels();
  },

  async wechatLoginStart(uuid: string, connectionId: string): Promise<{ token: string; image: string }> {
    return (await window.aiclaw.wechat.loginStart({ uuid, connectionId })) as { token: string; image: string };
  },

  /** connectionId 空着是添加一个微信号；给了是给那个连接重新登录。 */
  async wechatLoginPoll(
    uuid: string,
    token: string,
    connectionId = "",
  ): Promise<{ status: string; saved: boolean; connectionId?: string }> {
    return (await window.aiclaw.wechat.loginPoll({ uuid, token, connectionId })) as {
      status: string;
      saved: boolean;
      connectionId?: string;
    };
  },

  // ---------- 模型 ----------

  // ---------- 检查更新 ----------

  /**
   * 查有没有新版本。
   *
   * 查不到不算错误，不往错误条上报——网络不通、指针文件暂时取不到都很正常，
   * 为这个在界面上摆一条红的，只会把人训练成无视错误条。
   */
  async checkUpdate(): Promise<void> {
    try {
      acceptUpdateStatus((await window.aiclaw.update.check()) as UpdateStatusView);
    } catch {
      return;
    }
  },

  /**
   * 后台把新版本下下来。
   *
   * 失败不报到错误条上：用户没点过任何东西，弹一条他看不懂的错误只是打扰。
   * 点「重启更新」时还会再试一次，那时候失败才该说。
   */
  async prepareUpdate(): Promise<void> {
    if (!state.update?.hasUpdate || !state.update.canInstall || state.updating || state.updateDownloading || state.updateReady) return;
    const requestedVersion = state.update.latest;
    state.updateDownloading = true;
    state.updateProgress = -1;
    state.updateReceived = 0;
    state.updatePhase = "checking";
    try {
      const result = (await window.aiclaw.update.prepare()) as {
        ready: boolean;
        version: string;
      };
      state.updateReady = result.ready && result.version === state.update?.latest;
    } catch {
      state.updateReady = false;
    } finally {
      state.updateDownloading = false;
      if (state.update?.hasUpdate && state.update.latest !== requestedVersion) void actions.prepareUpdate();
    }
  },

  /** 装新版本。脚本会退掉这个应用再打开新的，所以这之后没有下文。 */
  async installUpdate(): Promise<void> {
    if (state.updating) return;
    state.updating = true;
    if (!state.updateDownloading) {
      state.updateProgress = -1;
      state.updateReceived = 0;
      state.updatePhase = "checking";
    }
    try {
      const result = (await window.aiclaw.update.install()) as {
        started: boolean;
        detail: string;
        exitPending?: boolean;
      };
      if (!result.started || result.exitPending === false) {
        state.updating = false;
        if (!result.started) state.error = result.detail;
      }
    } catch (error) {
      state.updating = false;
      state.error = t("升级失败：{error}", { error: describeError(error) });
    }
  },

  // ---------- 模型服务 ----------

  async loadProviders(): Promise<void> {
    state.providersLoading = true;
    state.providersError = "";
    try {
      state.providers = (await window.aiclaw.providers.list()) as ProviderView[];
    } catch (error) {
      // 拉不到清单不影响已经开着的会话，所以只标在用到它的那一块，
      // 不占用顶部的错误条。
      state.providersError = describeError(error);
    } finally {
      state.providersLoading = false;
    }
  },

  async createProvider(params: {
 routingMode?: "auto" | "manual";
 modelOverrides?: ProviderView["modelOverrides"];
    apiProtocol?: ProviderView["apiProtocol"];
    name: string;
    type?: string;
    baseUrl?: string;
    apiKey?: string;
    models?: string[];
    enabled?: boolean;
  }): Promise<ProviderView> {
    const created = (await window.aiclaw.providers.create(params)) as ProviderView;
    await actions.loadProviders();
    return created;
  },

  /** 没给的字段不动；apiKey 给空串表示清掉。 */
  async updateProvider(params: {
 capabilityOverrides?:ProviderView["capabilityOverrides"];
 routingMode?: "auto" | "manual";
 modelOverrides?: ProviderView["modelOverrides"];
    apiProtocol?: ProviderView["apiProtocol"];
    id: number;
    name?: string;
    type?: string;
    baseUrl?: string;
    apiKey?: string;
    models?: string[];
    enabled?: boolean;
  }): Promise<void> {
    const updated = (await window.aiclaw.providers.update(params)) as ProviderView;
    state.providers = state.providers.map((item) => (item.id === updated.id ? updated : item));
  },

  async deleteProvider(id: number): Promise<void> {
    await window.aiclaw.providers.remove(id);
    state.providers = state.providers.filter((item) => item.id !== id);
    // 默认模型指着被删的服务就清掉，别让配置页显示一个已经不存在的名字。
    if (state.config?.providerId === id) await actions.saveConfig({ providerId: 0, model: "" });
  },

  /** 到端点拉模型名。不落库——调用方决定要不要写进清单。 */
  async fetchProviderModels(id: number): Promise<string[]> {
    return (await window.aiclaw.providers.models(id)) as string[];
  },

  /** 按 models.dev 自动标记能力。只加不减，结果直接落库。 */
  async autoMarkProvider(
    id: number,
  ): Promise<{ matched: number; unmatched: number; guessed?: number; note?: string }> {
    const result = (await window.aiclaw.providers.autoMark(id)) as {
      provider: ProviderView;
      matched: number;
      unmatched: number;
      guessed?: number;
      note?: string;
    };
    state.providers = state.providers.map((item) =>
      item.id === result.provider.id ? result.provider : item,
    );
    return { matched: result.matched, unmatched: result.unmatched, guessed: result.guessed, note: result.note };
  },

  /**
   * 没设过默认模型、或设的那个已经不可用时，挑第一个能用的顶上。
   *
   * 配置页上的默认模型可以手动改，但新装的应用不该卡在「没选模型」上：
   * 用户在模型服务页填完端点、Key 与模型名，回到对话页就该能聊。
   * 能用 = 启用了、配了 Key、清单里至少有一个模型。
   */
  async ensureDefaultModel(): Promise<boolean> {
    if (state.providers.length === 0) await actions.loadProviders();
    const choice = defaultModelChoice(state.providers, state.config?.providerId, state.config?.model);
    if (!choice) return false;
    if (state.config?.providerId !== choice.providerId || state.config?.model !== choice.model || state.config?.contextWindow !== choice.context) {
      await actions.saveConfig({ providerId: choice.providerId, model: choice.model, contextWindow: choice.context });
    }
    return true;
  },

  /**
   * 换当前会话的模型（连模型服务一起）。只影响这个会话；新会话仍用配置页的默认值。
   *
   * 上下文窗口一起下发：不同模型窗口能差一个数量级，沿用上一个模型的值
   * 会让内核要么过早压缩、要么撑爆窗口。这里只知道默认模型的窗口，别的传 0。
   */
  async switchModel(providerId: number, modelId: string, contextWindow = 0): Promise<void> {
    if (state.modelChanging || !modelId || (!state.sessionLoadError && modelId === state.model && providerId === state.providerId)) return;
    const previous = { model: state.model, providerId: state.providerId };
    state.model = modelId;
    state.providerId = providerId;
    if (!state.sessionId) return;
    // 窗口优先用清单里记着的；切回默认模型时退回配置里那个（用户可能手填过）。
    // 变量名别叫 window——那会遮蔽全局的 window，而下一行正要用它。
    const isDefault = modelId === state.config?.model && providerId === state.config?.providerId;
    const sessionId = state.sessionId;
    const limit = contextWindow || (isDefault ? (state.config?.contextWindow ?? 0) : 0);
    state.modelChanging = true;
    try {
      if (state.sessionLoadError) {
        const request = ++sessionRestoreRequest;
        const info = await window.aiclaw.session.resume(sessionId, { providerId, model: modelId, contextWindow: limit, reasoningEffort: state.config?.reasoningEffort });
        if (state.sessionId === sessionId && request === sessionRestoreRequest) {
          state.sessionInfo = info;
          state.model = info.model;
          state.providerId = info.providerId;
          state.sessionLoadError = "";
          state.live[sessionId] = { ...newLive(restoreHistory(info.history ?? [])), unread: state.live[sessionId]?.unread };
        }
        await actions.refreshSessions();
        return;
      }
      await window.aiclaw.session.configure({
        sessionId,
        providerId,
        model: modelId,
        contextWindow: limit,
        reasoningEffort: state.sessionInfo?.reasoningEffort ?? state.config?.reasoningEffort,
      });
      if (state.sessionId === sessionId && state.sessionInfo?.sessionId === sessionId) {
        state.model = modelId;
        state.providerId = providerId;
        state.sessionInfo = { ...state.sessionInfo, model: modelId, providerId };
      }
      await actions.refreshSessions();
    } catch (error) {
      // 切失败就把显示切回去，别让界面显示一个内核并没有在用的模型。
      if (state.sessionId === sessionId) {
        state.model = previous.model;
        state.providerId = previous.providerId;
        state.error = t("切换模型失败：{error}", { error: describeError(error) });
      }
    } finally {
      state.modelChanging = false;
    }
  },

  async switchReasoning(effort: string): Promise<void> {
    const sessionId = state.sessionId;
    if (!sessionId || state.modelChanging) return;
    state.modelChanging = true;
    try {
      const applied = await window.aiclaw.session.reasoning(sessionId,effort) as string;
      if (state.sessionId === sessionId && state.sessionInfo) state.sessionInfo = {...state.sessionInfo,reasoningEffort:applied};
    } catch (error) { state.error = t("切换推理强度失败：{error}", {error:describeError(error)}); }
    finally { state.modelChanging = false; }
  },

  // ---------- 对话 ----------

  /**
   * 运行中发送默认等待下一轮；队列上的“立即引导”才会影响当前轮次。
   */
  async send(
    text: string,
    images: string[] = [],
    audio: { name: string; data: string }[] = [],
    references: { id: string; title: string }[] = [],
    targetSessionId = "",
    attachmentClaims: { id: string; claimToken: string }[] = [],
  ): Promise<boolean> {
    if (targetSessionId ? targetSessionId !== state.sideSessionId || !state.sideSessionReady || state.sideLoading : state.policyChanging || state.sessionLoadError || state.loadingSession) return false;
    if (!text.trim() && images.length === 0 && audio.length === 0) return false;
    // 没有会话就先开一个。删掉当前会话之后运行时仍然是 ready，输入框还能打字，
    // 早先这里直接 return——发出去石沉大海，用户看不出发生了什么。
    if (!state.sessionId && !targetSessionId) {
      try {
        await actions.newSession();
      } catch (error) {
        state.error = t("新建会话失败：{error}", { error: describeError(error) });
        return false;
      }
    }
    // 记住发出去的是哪个会话：下面有几次 await，期间用户可能已经切走了。
    const sessionId = targetSessionId || state.sessionId;
    if (isChannelSession(sessionId)) return false;
    const record = ensureLive(state.live, sessionId);
    const optimisticId = `user-${crypto.randomUUID()}`;
    const wasBusy = record.busy;
    const initialSend = { stop: false };
    if (!wasBusy) pendingInitialSends.set(sessionId, initialSend);
    record.timeline.push({
      kind: "user",
      id: optimisticId,
      requestId: optimisticId,
      text,
      images: images.map((data) => imageDataURL(data)),
      // 内核随后会为这条输入发来 userMessage 事件；标记之后由它认领，
      // 不标记的话通道会话与本机发送没法区分，二选一必错一头。
      pending: true,
      queued: wasBusy,
      at: Date.now(),
      references: references.length > 0 ? references : undefined,
    });
    record.busy = true;
    try {
      // 音频先落盘：行协议单帧 16MB 装不下一段录音，所以交给内核的是路径。
      const audioPaths: string[] = [];
      for (const item of audio) {
        if (initialSend.stop) break;
        audioPaths.push((await window.aiclaw.audio.stage(plain(item))) as string);
      }
      if (initialSend.stop) {
        record.timeline = record.timeline.filter(entry => entry.id !== optimisticId);
        if (!wasBusy) record.busy = false;
        return false;
      }
      const sentTurnId = await window.aiclaw.session.send({ budget: readTurnBudget(), sessionId, requestId: optimisticId, text, images, audioPaths, references: plain(references), attachmentClaims: plain(attachmentClaims), mode: "queue" });
      if (initialSend.stop && typeof sentTurnId === "string" && sentTurnId) {
        void window.aiclaw.session.interrupt(sessionId, sentTurnId).catch(error => {
          state.error = describeError(error);
        });
      }
      void actions.refreshQueue(sessionId);
      return true;
    } catch (error) {
      // A lost RPC response may precede even the first live event. Reconcile
      // against the owning session without sending the turn a second time.
      const pending = () => record.timeline.some(entry => entry.kind === "user" && entry.id === optimisticId && entry.pending);
      if (!pending()) return true;
      const revision = record.revision ?? 0;
      await actions.refreshQueue(sessionId);
      if (state.queuedInputs[sessionId]?.some(input => input.requestId === optimisticId)) return true;
      try {
        const info = await window.aiclaw.session.resume(sessionId, undefined, false) as SessionStartView;
        if (info.history?.some(item => item.kind === "userMessage" && item.requestId === optimisticId)) {
          restoreSessionHistory(record, info.history, revision);
          if ((record.revision ?? 0) === revision) {
            record.turnId = info.turnId;
            record.busy = !!info.turnId;
          }
          if (initialSend.stop && info.turnId && !wasBusy) await actions.interrupt(sessionId);
          return true;
        }
      } catch { /* Preserve the original submission error. */ }
      // A userMessage event can confirm delivery before the RPC response is lost.
      const index = record.timeline.findIndex((entry) => entry.id === optimisticId && entry.kind === "user" && entry.pending);
      if (index < 0) return true;
      record.timeline.splice(index, 1);
      // Do not resurrect a preceding turn that completed while this send failed.
      if (!wasBusy) record.busy = false;
      state.error = describeError(error);
      return false;
    } finally {
      if (pendingInitialSends.get(sessionId) === initialSend) pendingInitialSends.delete(sessionId);
    }
  },

  async controlComputer(action: ComputerControlAction): Promise<void> {
    const revision = computerRevision;
    try {
      const status = await window.aiclaw.computer.control(action) as ComputerControlState;
      if (revision === computerRevision) state.computer = status;
    } catch (error) { state.error = describeError(error); }
  },

  async interrupt(sessionId = state.sessionId): Promise<void> {
    const record = state.live[sessionId];
    if (record?.turnId) {
      await window.aiclaw.session.interrupt(sessionId, record.turnId);
    } else if (record?.busy) {
      const initialSend = pendingInitialSends.get(sessionId);
      if (initialSend) initialSend.stop = true;
    }
  },

  async refreshQueue(sessionId = state.sessionId): Promise<void> {
    if (!sessionId) return;
    const revision = (queueRevisions.get(sessionId) ?? 0) + 1;
    queueRevisions.set(sessionId, revision);
    try {
      const work = await window.aiclaw.session.work(sessionId) as SessionWork;
      if (queueRevisions.get(sessionId) === revision) updateQueue(sessionId, work.pending, work.queuedRequestIds);
    } catch { /* The existing work panel reports recovery lookup failures. */ }
  },

  async editQueuedInput(sessionId: string, requestId: string, text: string, expectedText: string): Promise<void> {
    await window.aiclaw.session.editQueued(sessionId, requestId, text, expectedText);
    await actions.refreshQueue(sessionId);
  },

  async queuedInput(requestId: string, action: "steer" | "dismiss"): Promise<void> {
    const id = state.sessionId;
    if (!id) return;
    try {
      await window.aiclaw.session.recover(id, requestId, action);
      if (action === "dismiss") {
        const record = ensureLive(state.live, id);
        record.timeline = record.timeline.filter(entry => !(entry.kind === "user" && entry.queued && entry.requestId === requestId));
      }
      await actions.refreshQueue(id);
    } catch (error) { state.error = describeError(error); }
  },

  dismissConfigurationNotice(): void { state.configurationNotice = null; },

  async respondConfiguration(reply: ConfigurationReply): Promise<ConfigurationOutcome> {
    const sessionId = state.configurations.find(card => card.id === reply.id)?.sessionId ?? state.sessionId;
    const result = await window.aiclaw.configuration.respond(plain(reply)) as ConfigurationOutcome;
    state.configurationNotice = {sessionId, text: result.text};
    if (!reply.cancel) {
      await Promise.all([actions.loadSearchEngines(), actions.loadPlugins(), actions.loadSchedules()]);
      state.mcpServers = await window.aiclaw.mcp.read();
      await actions.remountCurrentSession();
    }
    return result;
  },

  /** 回答（或跳过）模型提的问题。 */
  async answerQuestion(id: string, answer: QuestionAnswer): Promise<void> {
    await window.aiclaw.question.respond(id, plain(answer));
    state.questions = state.questions.filter((question) => question.id !== id);
  },

  async respondApproval(
    id: string,
    approved: boolean,
    scope?: "once" | "session",
  ): Promise<void> {
    await window.aiclaw.approval.respond(id, approved, scope);
    const index = state.approvals.findIndex((a) => a.id === id);
    if (index >= 0) state.approvals.splice(index, 1);
  },

  editScheduleFromDetails(id: string): void {
    state.scheduleEditId = id;
    actions.setView("schedules");
  },

  consumeScheduleEdit(): string {
    const id = state.scheduleEditId;
    state.scheduleEditId = "";
    return id;
  },

  setView(view: "chat" | "providers" | "search" | "plugins" | "connections" | "mcp" | "skills" | "memory" | "settings" | "theme" | "usage" | "schedules" | "archived" | "about"): void {
    state.view = view;
    if (view === "chat") for (const id of [state.sessionId, state.sideSessionId]) { if (state.live[id]) state.live[id]!.unread = false; }
  },

  clearError(): void {
    state.error = "";
  },

  /** 把一条错误放到顶部的错误条上。给那些自己不管错误展示的页面用。 */
  showError(message: string): void {
    state.error = message;
  },
};

export { filterChoices, modelChoices, usable } from "./model-choices";
export type { ModelChoice } from "./model-choices";
