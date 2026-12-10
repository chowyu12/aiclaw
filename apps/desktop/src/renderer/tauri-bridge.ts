import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { DEFAULT_CONFIG, normalizeConfig } from "../main/config-defaults";
import type { AgentEventPayload, AppConfigView, HistoryItemView, SessionGroupsView, SessionStartView } from "../shared/types";
import type { AiclawApi } from "../preload/index.cts";

type Unsubscribe = () => void;
type EventHandler = (payload: unknown) => void;

const EVENTS = "aiclaw://agent-event";
const emptyGroups: SessionGroupsView = { groups: [], assignments: {}, collapsed: {}, seenAt: {} };

const rpc = <T>(method: string, params: unknown = {}) =>
  invoke<T>("desktop_rpc", { method, params });

async function readConfig(patch?: Partial<AppConfigView>): Promise<AppConfigView> {
  const values = await invoke<Partial<AppConfigView>>("desktop_preferences", { patch });
  return normalizeConfig({ ...DEFAULT_CONFIG, ...values });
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

function noopSubscription(): Unsubscribe {
  return () => undefined;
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
  const handlers = new Set<EventHandler>();
  const unlisten = await listen<AgentEventPayload>(EVENTS, ({ payload }) => {
    for (const handler of handlers) handler(payload);
  }, { target: "main" });
  window.addEventListener("pagehide", () => { void Promise.resolve().then(unlisten).catch(() => undefined); }, { once: true });

  const namespaces: Partial<Record<keyof AiclawApi, object>> = {
    config: { read: () => readConfig(), write: readConfig },
    runtime: {
      start: () => rpc("initialize", { clientName: "aiclaw-tauri" }),
      status: async () => ({ state: "ready" }),
    },
    providers: {
      list: async () => (await rpc<{ providers: unknown[] }>("provider/list")).providers,
      create: (params: unknown) => rpc("provider/create", params),
      update: (params: unknown) => rpc("provider/update", params),
      remove: (id: number) => rpc("provider/delete", { id }),
      models: async (id: number) => (await rpc<{ models: string[] }>("provider/models", { id })).models,
    },
    groups: {
      read: readGroups,
    },
    dialog: { pickDirectory: () => invoke<string | null>("desktop_pick_directory") },
    session: {
      start: async (input?: { workspace?: string }) => {
        const config = await readConfig();
        return view(await rpc("session/start", {
          workdir: input?.workspace,
          model: { providerId: config.providerId, model: config.model, contextWindow: config.contextWindow, reasoningEffort: config.reasoningEffort },
        }));
      },
      resume: async (sessionId: string, recoveryModel?: { providerId: number; model: string; contextWindow: number; reasoningEffort?: string }) => {
        const info = await rpc<SessionStartView>("session/resume", { sessionId, refresh: recoveryModel ? { recoveryModel } : undefined });
        return { ...view(info), history: await history(sessionId) };
      },
      history,
      list: async () => (await rpc<{ sessions: unknown[] }>("session/list")).sessions,
      archived: async () => (await rpc<{ sessions: unknown[] }>("session/listArchived")).sessions,
      rename: (sessionId: string, title: string) => rpc("session/rename", { sessionId, title }),
      archive: async (sessionId: string, archived: boolean) => (
        await rpc<{ sessions: string[] }>("session/archive", { sessionId, archived })
      ).sessions,
      work: (sessionId: string) => rpc("session/work", { sessionId }),
      editQueued: (sessionId: string, requestId: string, text: string, expectedText: string) =>
        rpc("session/queueEdit", { sessionId, requestId, text, expectedText }),
      recover: (sessionId: string, requestId: string, action: "resume" | "dismiss" | "steer") =>
        rpc("session/recover", { sessionId, requestId, action }),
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
        if (Array.isArray(input.attachmentClaims) && input.attachmentClaims.length) {
          throw new Error("Tauri 桌面端尚未迁移文件附件");
        }
        return (await rpc<{ turnId: string }>("turn/start", { ...input, timeZone, utcOffsetMinutes })).turnId;
      },
      interrupt: (sessionId: string, turnId?: string) => rpc("turn/interrupt", { sessionId, turnId }),
    },
    // The Rust text runtime currently mounts no tools that generate these lists.
    mcp: { read: async () => [] },
    profiles: { list: async () => [] },
    skills: { list: async () => [] },
    configuration: { pending: async () => [] },
    approval: { pending: async () => [] },
    question: { pending: async () => [] },
    clipboard: {
      write: async (text: string) => { await navigator.clipboard.writeText(text); return true; },
    },
    on: {
      agentEvent: (handler: EventHandler) => {
        handlers.add(handler);
        return () => handlers.delete(handler);
      },
      computerStatus: noopSubscription, schedules: noopSubscription, openSession: noopSubscription,
      approval: noopSubscription, configuration: noopSubscription, question: noopSubscription,
      runtimeStatus: noopSubscription, updateProgress: noopSubscription, updateCheck: noopSubscription,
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
