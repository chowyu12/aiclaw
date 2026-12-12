import type { CopilotConnectionRequest } from "../shared/types";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { DEFAULT_CONFIG, normalizeConfig } from "../main/config-defaults";
import { fileLanguage, type TextFilePreview } from "../shared/file-preview";
import type { AgentEventPayload, AppConfigView, ApprovalPayload, HistoryItemView, QuestionAnswer, QuestionPayload, SessionGroupsView, SessionStartView, UsageSummaryView, WorkspaceGitInput, WorkspaceGitView } from "../shared/types";
import type { AiclawApi } from "../preload/index.cts";
import type { ConfigurationCard, ConfigurationOutcome, ConfigurationReply } from "../shared/app-config";
import { describeRule, type ScheduledTaskInput, type ScheduledTaskView } from "../shared/schedule";
import { normalizeProject, type ProjectInput } from "../shared/projects";
import { t } from "./i18n";

type Unsubscribe = () => void;
type EventHandler = (payload: unknown) => void;
type ScheduledTaskData = Omit<ScheduledTaskView, "describe">;

const EVENTS = "aiclaw://agent-event";
const UPDATE_PROGRESS = "aiclaw://update-progress";
const BROWSER_BRIDGE = "aiclaw://browser-bridge";
const COMMAND = "aiclaw://command";
const COMPUTER_STATUS = "aiclaw://computer-status";
const emptyGroups: SessionGroupsView = { groups: [], assignments: {}, collapsed: {}, seenAt: {} };

const rpc = <T>(method: string, params: unknown = {}) =>
  invoke<T>("desktop_rpc", { method, params });

async function readConfig(patch?: Partial<AppConfigView>): Promise<AppConfigView> {
  const { profile, ...values } = await invoke<Partial<AppConfigView>>("desktop_preferences", { patch });
  const config = normalizeConfig({ ...DEFAULT_CONFIG, ...values, profile: profile === "on-write" ? "auto" : profile ?? DEFAULT_CONFIG.profile });
  return profile === "on-write" ? { ...config, profile } : config;
}

function view(info: Partial<SessionStartView> & { sessionId: string }): SessionStartView {
  return { tools: [], mcpStatus: {}, workspace: "", model: "", providerId: 0, ...info };
}

async function history(sessionId: string): Promise<HistoryItemView[]> {
  return (await rpc<{ items: HistoryItemView[] | null }>("session/history", { sessionId })).items ?? [];
}

const readGroups = async (): Promise<SessionGroupsView> => ({
  ...emptyGroups,
  ...await invoke<Partial<SessionGroupsView>>("desktop_groups"),
});

const editGroups = (action: string, params: object = {}) =>
  invoke<SessionGroupsView>("desktop_groups", { request: { ...params, action } });

function noopSubscription(): Unsubscribe {
  return () => undefined;
}

function approvalView(approval: ApprovalPayload): ApprovalPayload {
  return { ...approval, title: t(approval.title) };
}

function scheduleView(task: ScheduledTaskData): ScheduledTaskView {
  return { ...task, describe: describeRule(task.rule) };
}

type NativeConfigurationCard = ConfigurationCard & { categoryLabel: string; operationLabel: string; targetName?: string | null; noteDetails?: string[] };

async function pendingConfigurations(): Promise<ConfigurationCard[]> {
  const cards = await rpc<NativeConfigurationCard[]>("configuration/pending");
  return cards.map(card => ({
    ...card,
    title: [t(card.title), t(card.categoryLabel), t(card.operationLabel), card.targetName].filter(Boolean).join(" · "),
    note: [t(card.note), ...(card.noteDetails ?? [])].join(" · "),
    fields: card.fields.map(field => ({ ...field, label: t(field.label) })),
  }));
}

// This bridge is used only by the Tauri migration build. Calls without a native
// implementation fail locally and never acquire a generic native capability.
function pendingNamespace(name: string, implementation: object = {}): object {
  return new Proxy(implementation, {
    get(target, key, receiver) {
      if (Reflect.has(target, key) || typeof key !== "string" || key === "then") {
        return Reflect.get(target, key, receiver);
      }
      return () => Promise.reject(new Error(`Tauri 桌面端尚未迁移 ${name}.${key}`));
    },
  });
}

export async function installTauriBridge(): Promise<void> {
  const preventWebviewFileNavigation = (event: DragEvent) => {
    if (event.dataTransfer?.types.includes("Files")) event.preventDefault();
  };
  window.addEventListener("dragover", preventWebviewFileNavigation);
  window.addEventListener("drop", preventWebviewFileNavigation);
  const handlers = new Set<EventHandler>();
  const approvalHandlers = new Set<EventHandler>();
  const questionHandlers = new Set<EventHandler>();
  const configurationHandlers = new Set<EventHandler>();
  let configurationRevision = 0;
  async function refreshConfigurations(): Promise<void> {
    const revision = ++configurationRevision;
    const cards = await pendingConfigurations();
    if (revision === configurationRevision) {
      for (const handler of configurationHandlers) handler(cards);
    }
  }
  const scheduleHandlers = new Set<EventHandler>();
  const updateProgressHandlers = new Set<EventHandler>();
  const browserBridgeHandlers = new Set<EventHandler>();
  const commandHandlers = new Set<EventHandler>();
  const computerStatusHandlers = new Set<EventHandler>();
  const unlisten = await listen<AgentEventPayload & { id?: string }>(EVENTS, ({ payload }) => {
    if (payload.method === "computer/status") {
      for (const handler of computerStatusHandlers) handler(payload.params);
      return;
    }
    if (payload.method === "approval/request" && payload.id) {
      const approval = approvalView({ ...(payload.params as Omit<ApprovalPayload, "id">), id: payload.id });
      for (const handler of approvalHandlers) handler(approval);
      return;
    }
    if (payload.method === "userInput/request" && payload.id) {
      const question: QuestionPayload = { ...(payload.params as Omit<QuestionPayload, "id">), id: payload.id };
      for (const handler of questionHandlers) handler(question);
      return;
    }
    if (payload.method === "appConfig/request"
        || (payload.method === "host/requestCancelled"
            && (payload.params as { method?: string }).method === "appConfig/request")) {
      void refreshConfigurations().catch(() => undefined);
      return;
    }
    if (payload.method === "schedule/changed") {
      const tasks = (payload.params as { tasks: ScheduledTaskData[] }).tasks.map(scheduleView);
      for (const handler of scheduleHandlers) handler(tasks);
      return;
    }
    for (const handler of handlers) handler(payload);
  }, { target: "main" });
  const unlistenUpdate = await listen(UPDATE_PROGRESS, ({ payload }) => {
    for (const handler of updateProgressHandlers) handler(payload);
  }, { target: "main" });
  const unlistenBrowser = await listen(BROWSER_BRIDGE, ({ payload }) => {
    for (const handler of browserBridgeHandlers) handler(payload);
  }, { target: "main" });
  const unlistenCommand = await listen(COMMAND, ({ payload }) => {
    for (const handler of commandHandlers) handler(payload);
  }, { target: "main" });
  const unlistenComputerStatus = await listen(COMPUTER_STATUS, ({ payload }) => {
    for (const handler of computerStatusHandlers) handler(payload);
  }, { target: "main" });
  window.addEventListener("pagehide", () => {
    void Promise.allSettled([unlisten, unlistenUpdate, unlistenBrowser, unlistenCommand, unlistenComputerStatus].map(stop => Promise.resolve().then(stop)));
  }, { once: true });

  const namespaces: Partial<Record<keyof AiclawApi, object>> = {
    computer: {
      status: () => invoke("desktop_computer_control", { action: "status" }),
      diagnose: () => invoke("desktop_computer_control", { action: "diagnose" }),
      control: (action: "pause" | "resume" | "stop") => {
        if (action === "resume" && !navigator.userActivation?.isActive) {
          return Promise.reject(new Error("A direct user action is required to resume desktop control"));
        }
        return invoke("desktop_computer_control", { action });
      },
      setupPermissions: () => {
        if (!navigator.userActivation?.isActive) {
          return Promise.reject(new Error("A direct user action is required to open desktop permissions"));
        }
        return invoke("desktop_computer_control", { action: "setup" });
      },
    },
    command: {
      run: (input: { id: string; sessionId: string; command: string }) => {
        if (!navigator.userActivation?.isActive) {
          return Promise.reject(new Error("A direct user action is required to run a command"));
        }
        return invoke<boolean>("desktop_run_command", input);
      },
      stop: (id: string, sessionId: string) => invoke<boolean>("desktop_stop_command", { id, sessionId }),
    },
    config: { read: () => readConfig(), write: readConfig },
    runtime: {
      start: () => rpc("initialize", { clientName: "aiclaw-tauri" }),
      status: async () => ({ state: "ready" }),
    },
    providers: {
      connectCopilot: (params: CopilotConnectionRequest) => rpc("provider/copilot/connect", params),
      disconnectChatgpt: (providerId: number) => rpc<{ revoked: boolean }>("provider/chatgpt/disconnect", { providerId }),
      connectChatgpt: (params: { providerId?: number; model?: string }) => rpc("provider/chatgpt/connect", params),
      list: async () => (await rpc<{ providers: unknown[] }>("provider/list")).providers,
      create: (params: unknown) => rpc("provider/create", params),
      update: (params: unknown) => rpc("provider/update", params),
      remove: (id: number) => rpc("provider/delete", { id }),
      models: async (id: number) => (await rpc<{ models: string[] }>("provider/models", { id })).models,
      autoMark: (id: number) => rpc("provider/autoMark", { id }),
    },
    search: {
      list: async () => (await rpc<{ engines: unknown[] }>("search/list")).engines,
      create: (params: unknown) => rpc("search/create", params),
      update: (params: unknown) => rpc("search/update", params),
      remove: (id: number) => rpc("search/delete", { id }),
      test: (params: unknown) => rpc("search/test", params),
    },
    browserBridge: {
      status: () => invoke("desktop_browser_bridge", { action: "status" }),
      repair: () => invoke("desktop_browser_bridge", { action: "repair" }),
      reveal: () => invoke("desktop_browser_bridge", { action: "reveal" }),
      openPage: (browserId: string) => {
        if (!navigator.userActivation?.isActive) {
          return Promise.reject(new Error(t("请点击按钮打开浏览器扩展页。")));
        }
        return invoke("desktop_open_browser_extensions", { browserId });
      },
    },
    groups: {
      read: readGroups,
      saveProject: (input: ProjectInput) => editGroups("saveProject", normalizeProject(input)),
      create: (name: string) => editGroups("create", { name: name.trim() || t("新分组") }),
      rename: (input: { groupId: string; name: string }) => editGroups("rename", input),
      remove: (groupId: string) => editGroups("remove", { groupId }),
      collapse: (groupId: string, collapsed: boolean) => editGroups("collapse", { groupId, collapsed }),
    },
    dialog: { pickDirectory: () => invoke<string | null>("desktop_pick_directory") },
    voice: {
      permission: async () => typeof navigator.mediaDevices?.getUserMedia === "function" ? "granted" : "denied",
      transcribe: (wav: Uint8Array) => invoke<string>("desktop_transcribe_voice", wav),
    },
    audio: {
      stage: (input: { name: string; data: string }) => invoke<string>("desktop_stage_audio", input),
    },
    files: {
      listAttachments: async (sessionId: string) => {
        type Item = { id: string; name: string; size: number };
        const attachments: Item[] = [];
        let offset: number | undefined = 0;
        while (offset !== undefined) {
          const page: { attachments: Item[]; nextOffset?: number } = await rpc("files/listAttachments", { sessionId, offset });
          attachments.push(...page.attachments);
          offset = page.nextOffset;
        }
        return attachments;
      },
      saveAttachment: (sessionId: string, id: string) => invoke("desktop_save_attachment", { sessionId, id }),
      stageAttachment: (name: string, data: Uint8Array, sessionId: string) =>
        invoke("desktop_stage_attachment", data, {
          headers: {
            "x-aiclaw-filename": new URLSearchParams({ name }).toString(),
            "x-aiclaw-session": sessionId,
          },
        }),
      browse: (sessionId: string, path = "", query = "") => rpc("files/browse", { sessionId, path, query }),
      git: (sessionId: string, request: WorkspaceGitInput) =>
        invoke<WorkspaceGitView>("desktop_workspace_git", { sessionId, request }),
      existingOutputs: (sessionId: string, paths: string[]) => rpc<string[]>("files/existingOutputs", { sessionId, paths }),
      preview: async (path: string, sessionId: string, version?: string) => {
        const preview = await rpc<Omit<TextFilePreview, "language"> | null | false>("files/preview", { sessionId, path, version });
        return preview ? { ...preview, language: fileLanguage(preview.path) ?? "plaintext" } : preview;
      },
      media: (path: string, sessionId?: string) => rpc("files/media", { sessionId, path }),
      open: async (path: string, sessionId?: string) => {
        const result = await invoke<{ ok: boolean; action: string; detail: string }>("desktop_workspace_open", { sessionId: sessionId ?? "", path, reveal: false });
        return result.action === "reveal" ? { ...result, detail: t(result.detail) } : result;
      },
      revealWorkspace: (path: string, sessionId?: string) => invoke("desktop_workspace_open", { sessionId: sessionId ?? "", path, reveal: true }),
      previewLayout: (open: boolean) => invoke<void>("desktop_preview_layout", { open }),
    },
    session: {
      assign: (input: { sessionId: string; groupId: string | null }) => editGroups("assign", input),
      start: async (input?: { workspace?: string; projectId?: string }) => {
        const config = await readConfig();
        return view(await rpc("session/start", {
          workdir: input?.workspace,
          projectId: input?.projectId,
          reasoningSummary: config.reasoningSummary,
          model: { providerId: config.providerId, model: config.model, contextWindow: config.contextWindow, reasoningEffort: config.reasoningEffort },
        }));
      },
      resume: async (sessionId: string, recoveryModel?: { providerId: number; model: string; contextWindow: number; reasoningEffort?: string }) => {
        const info = await rpc<SessionStartView>("session/resume", { sessionId, refresh: recoveryModel ? { recoveryModel } : undefined });
        return { ...view(info), history: await history(sessionId) };
      },
      history,
      list: async () => (await rpc<{ sessions: unknown[] }>("session/list")).sessions,
      search: async (keyword: string, requestId?: string) => (
        await rpc<{ sessions: unknown[] }>("session/search", { keyword, requestId })
      ).sessions,
      cancelSearch: (requestId: string) => rpc("session/search/cancel", { requestId }),
      archived: async () => (await rpc<{ sessions: unknown[] }>("session/listArchived")).sessions,
      rename: (sessionId: string, title: string) => rpc("session/rename", { sessionId, title }),
      archive: async (sessionId: string, archived: boolean) => (
        await rpc<{ sessions: string[] }>("session/archive", { sessionId, archived })
      ).sessions,
      fork: (sessionId: string, itemId?: string) => rpc<{ sessionId: string }>("session/fork", { sessionId, itemId }),
      remove: async (sessionId: string) => (
        await rpc<{ deleted: string[] }>("session/delete", { sessionId })
      ).deleted,
      context: (sessionId: string) => rpc("session/context", { sessionId }),
      work: (sessionId: string) => rpc("session/work", { sessionId }),
      setGoal: (sessionId: string, goal: unknown) => rpc("goal/set", { sessionId, goal }),
      updateGoal: (sessionId: string, update: unknown) => rpc("goal/update", { sessionId, update }),
      editQueued: (sessionId: string, requestId: string, text: string, expectedText: string) =>
        rpc("session/queueEdit", { sessionId, requestId, text, expectedText }),
      recover: (sessionId: string, requestId: string, action: "resume" | "dismiss" | "steer") =>
        rpc("session/recover", { sessionId, requestId, action }),
      changes: (sessionId: string) => rpc("changes/list", { sessionId }),
      undo: (sessionId: string, changeId: string) => rpc("changes/undo", { sessionId, changeId }),
      configure: ({ sessionId, ...model }: { sessionId: string; providerId: number; model: string; contextWindow: number; reasoningEffort?: string }) =>
        rpc("session/configure", { sessionId, model }),
      reasoning: async (sessionId: string, reasoningEffort: string) =>
        (await rpc<{ model: { reasoningEffort: string } }>("session/configure", { sessionId, reasoningEffort })).model.reasoningEffort,
      setWorkspace: async ({ sessionId, workspace }: { sessionId: string; workspace: string }) => {
        let selected = workspace.trim();
        if (!selected) {
          const groups = await readGroups();
          selected = groups.groups.find(group => group.id === groups.assignments[sessionId])?.directories?.[0] ?? "";
        }
        await rpc("session/configure", { sessionId, workspace: selected });
        return selected;
      },
      send: async (input: Record<string, unknown>) => {
        const timeZone = new Intl.DateTimeFormat().resolvedOptions().timeZone;
        const utcOffsetMinutes = -new Date().getTimezoneOffset();
        return (await rpc<{ turnId: string }>("turn/start", { ...input, timeZone, utcOffsetMinutes })).turnId;
      },
      interrupt: (sessionId: string, turnId?: string) => rpc("turn/interrupt", { sessionId, turnId }),
    },
    mcp: {
      read: () => rpc("mcp/read"),
      write: (servers: unknown) => rpc("mcp/write", { servers }),
      probe: (server: { id: string }) => rpc("mcp/probe", { id: server.id }),
      login: (input: unknown) => rpc("mcp/oauth/login", input),
      status: (url: string) => rpc("mcp/oauth/status", { url }),
      logout: (url: string) => rpc("mcp/oauth/logout", { url }),
    },
    profiles: { list: async () => [
      { id: "auto", label: t("默认"), description: t("可直接写入所选工作区。") },
      { id: "on-write", label: t("工作区外确认"), description: t("在工作区外写文件时请你确认。你可以为当前会话授权一个目录。") },
      { id: "always", label: t("严格"), description: t("所有有副作用的操作（含写文件）都先请你确认。") },
      { id: "bypass", label: t("全部放行"), description: t("直接写入所选工作区，无需确认。") },
    ] },
    memory: {
      read: (sessionId = "") => rpc("memory/read", { sessionId }),
      save: (input: unknown) => rpc("memory/save", input),
      importRead: () => invoke("desktop_memory_import"),
    },
    skills: {
      list: (sessionId = "") => rpc("skills/list", { sessionId }),
      toggle: (input: unknown) => rpc("skills/toggle", input),
      remove: (id: string, sessionId = "") => rpc("skills/remove", { id, sessionId }),
      openDir: () => invoke("desktop_open_skills"),
    },
    plugins: {
      list: async () => (await rpc<{ plugins: unknown[] }>("plugin/list")).plugins,
      contributions: () => rpc("plugin/contributions"),
      install: (path: string) => rpc("plugin/install", { path }),
      remove: (uuid: string) => rpc("plugin/delete", { uuid }),
      config: async (uuid: string, connectionId = "") =>
        (await rpc<{ fields: unknown[] }>("plugin/config", { uuid, connectionId })).fields,
      setConfig: (input: unknown) => rpc("plugin/setConfig", input),
      saveEmail: (uuid: string, changes: Record<string, string>) => rpc("plugin/saveEmail", { uuid, changes }),
      toggle: (input: unknown) => rpc("plugin/toggle", input),
      testEmail: (uuid: string) => rpc("plugin/emailTest", { uuid }),
    },
    wechat: {
      loginStart: (input: unknown) => rpc("wechat/loginStart", input),
      loginPoll: (input: unknown) => rpc("wechat/loginPoll", input),
    },
    channels: {
      status: async () => (await rpc<{ channels: unknown[] }>("channel/status")).channels,
      bindings: async () => (await rpc<{ bindings: unknown[] }>("channel/bindings")).bindings,
      authorize: (input: unknown) => rpc("channel/authorize", input),
      revoke: (input: unknown) => rpc("channel/revoke", input),
      createConnection: (pluginUuid: string, name = "") => rpc("channel/connectionCreate", { pluginUuid, name }),
      renameConnection: (uuid: string, name: string) => rpc("channel/connectionRename", { uuid, name }),
      deleteConnection: (uuid: string) => rpc("channel/connectionDelete", { uuid }),
    },
    configuration: {
      pending: pendingConfigurations,
      respond: async (reply: ConfigurationReply) => {
        if (navigator.userActivation && !navigator.userActivation.isActive) {
          throw new Error(t("请在配置卡片上确认或取消"));
        }
        const result = await rpc<ConfigurationOutcome>("configuration/respond", reply);
        await refreshConfigurations().catch(() => undefined);
        return { text: t(result.text) };
      },
    },
    diagnostics: {
      read: () => invoke<string>("desktop_diagnostics", { action: "read" }),
      network: () => invoke<string>("desktop_diagnostics", { action: "network" }),
      export: () => invoke<string | null>("desktop_diagnostics", { action: "export" }),
    },
    approval: {
      pending: async () => (await rpc<{ approvals: ApprovalPayload[] }>("approval/pending")).approvals.map(approvalView),
      respond: async (id: string, approved: boolean, scope?: "once" | "session") =>
        (await rpc<{ accepted: boolean }>("approval/respond", { id, approved, scope })).accepted,
    },
    question: {
      pending: async () => (await rpc<{ questions: QuestionPayload[] }>("question/pending")).questions,
      respond: async (id: string, answer: QuestionAnswer) =>
        (await rpc<{ accepted: boolean }>("question/respond", { id, answer })).accepted,
    },
    schedules: {
      list: async () => (await rpc<ScheduledTaskData[]>("schedule/list")).map(scheduleView),
      save: async (task: ScheduledTaskInput) => scheduleView(await rpc<ScheduledTaskData>("schedule/save", task)),
      remove: (id: string) => rpc<boolean>("schedule/delete", { id }),
      toggle: (id: string, enabled: boolean) => rpc<boolean>("schedule/toggle", { id, enabled }),
      runNow: (id: string) => invoke<string>("desktop_run_schedule", { id }),
    },
    usage: {
      summary: (days: number) => rpc<UsageSummaryView>("usage/summary", { days }),
    },
    clipboard: {
      write: async (text: string) => { await navigator.clipboard.writeText(text); return true; },
    },
    update: {
      version: () => invoke("desktop_update", { action: "version" }),
      check: () => invoke("desktop_update", { action: "check" }),
      releases: () => invoke("desktop_update", { action: "releases" }),
      install: () => invoke("desktop_update", { action: "install" }),
      prepare: () => invoke("desktop_update", { action: "prepare" }),
    },
    on: {
      command: (handler: EventHandler) => {
        commandHandlers.add(handler);
        return () => commandHandlers.delete(handler);
      },
      browserBridge: (handler: EventHandler) => {
        browserBridgeHandlers.add(handler);
        return () => browserBridgeHandlers.delete(handler);
      },
      agentEvent: (handler: EventHandler) => {
        handlers.add(handler);
        return () => handlers.delete(handler);
      },
      computerStatus: (handler: EventHandler) => {
        computerStatusHandlers.add(handler);
        return () => computerStatusHandlers.delete(handler);
      },
      openSession: noopSubscription,
      schedules: (handler: EventHandler) => {
        scheduleHandlers.add(handler);
        return () => scheduleHandlers.delete(handler);
      },
      approval: (handler: EventHandler) => {
        approvalHandlers.add(handler);
        return () => approvalHandlers.delete(handler);
      },
      configuration: (handler: EventHandler) => {
        configurationHandlers.add(handler);
        return () => configurationHandlers.delete(handler);
      },
      question: (handler: EventHandler) => {
        questionHandlers.add(handler);
        return () => questionHandlers.delete(handler);
      },
      updateProgress: (handler: EventHandler) => {
        updateProgressHandlers.add(handler);
        return () => updateProgressHandlers.delete(handler);
      },
      runtimeStatus: noopSubscription, updateCheck: noopSubscription,
    },
  };

  const bridge = new Map<string, object>();
  const adapter = new Proxy({}, {
    get(_target, key) {
      if (typeof key !== "string" || key === "then") return undefined;
      let namespace = bridge.get(key);
      if (!namespace) {
        namespace = pendingNamespace(key, namespaces[key as keyof AiclawApi]);
        bridge.set(key, namespace);
      }
      return namespace;
    },
  });
  Object.defineProperty(window, "aiclaw", { value: adapter });
}
