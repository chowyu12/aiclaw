<script setup lang="ts">
import SettingsIcon from "./SettingsIcon.vue";
import SettingsHeading from "./SettingsHeading.vue";
import { computed, nextTick, onBeforeUnmount, onMounted, reactive, ref } from "vue";
import type { CopilotConnectionRequest } from "../../shared/types";
import { actions, store } from "../store";
import { describeError } from "../errors";
import { t } from "../i18n";
import { LOCAL_MODEL_PROVIDERS } from "../../shared/local-model-providers";
import {
  MODEL_ROLES,
  ROLE_LABELS,
  formatModelMark,
  parseModelMark,
  type ModelRole,
  markConflict,
} from "../model-roles";

/**
 * 模型服务的管理：一个 OpenAI 兼容端点 + 它的 Key + 模型清单。
 *
 * 数据在内核那边的库里（AIClaw 沿用至今的 aiclaw.db），这一页每次改动都直接
 * 写过去；Key 只往那边送，回来的只有「配了没有」。
 *
 * 与 MCP 页同一套形状：配好的默认收起，点开才是表单。清单里的模型名就是
 * 对话页顶部能选的东西——所以「从端点拉取」是这一页最有用的按钮。
 */

type ProviderRow = (typeof store.providers)[number];

type ProviderPreset = { id: string; label: string; baseUrl: string; protocol?: ProviderRow["apiProtocol"]; googleCloud?: boolean };
const TYPES: ProviderPreset[] = [
  { id: "chatgpt-plan", label: "ChatGPT", baseUrl: "https://api.openai.com/v1", protocol: "responses" },
  { id: "github-copilot", label: "GitHub Copilot", baseUrl: "" },
  { id: "openai", label: "OpenAI", baseUrl: "https://api.openai.com/v1", protocol: "responses" },
  { id: "claude", label: "Anthropic", baseUrl: "https://api.anthropic.com/v1", protocol: "anthropic-messages" },
  { id: "openrouter", label: "OpenRouter", baseUrl: "https://openrouter.ai/api/v1" },
  { id: "gemini", label: "Google Gemini", baseUrl: "https://generativelanguage.googleapis.com/v1beta", protocol: "gemini" },
  { id: "deepseek", label: "DeepSeek", baseUrl: "https://api.deepseek.com/v1" },
  { id: "kimi-global", label: "Moonshot Kimi", baseUrl: "https://api.moonshot.ai/v1" },
  { id: "kimi", label: "Moonshot Kimi (CN)", baseUrl: "https://api.moonshot.cn/v1" },
  { id: "qwen-global", label: "Alibaba Qwen", baseUrl: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1" },
  { id: "qwen", get label() { return t("阿里云百炼"); }, baseUrl: "https://dashscope.aliyuncs.com/compatible-mode/v1" },
  { id: "qwen-token-plan", get label() { return t("百炼 Token Plan"); }, baseUrl: "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1" },
  { id: "zai", label: "Z.ai GLM", baseUrl: "https://api.z.ai/api/paas/v4" },
  { id: "zhipu", label: "Zhipu GLM (CN)", baseUrl: "https://open.bigmodel.cn/api/paas/v4" },
  { id: "minimax", label: "MiniMax", baseUrl: "https://api.minimax.io/v1" },
  { id: "minimax-cn", label: "MiniMax (CN)", baseUrl: "https://api.minimax.cn/v1" },
  { id: "xai", label: "xAI", baseUrl: "https://api.x.ai/v1" },
  { id: "groq", label: "Groq", baseUrl: "https://api.groq.com/openai/v1" },
  { id: "mistral", label: "Mistral", baseUrl: "https://api.mistral.ai/v1" },
  { id: "azure", label: "Azure OpenAI", baseUrl: "", protocol: "responses" },
  { id: "azure-foundry-claude", label: "Azure Foundry Claude", baseUrl: "", protocol: "anthropic-messages" },
  { id: "bedrock", label: "Amazon Bedrock", baseUrl: "https://bedrock-runtime.us-east-1.amazonaws.com/anthropic/v1", protocol: "anthropic-messages" },
  { id: "bedrock-openai", label: "Bedrock (OpenAI API)", baseUrl: "https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1" },
  { id: "vertex", label: "Google Vertex AI", baseUrl: "", protocol: "chat-completions", googleCloud: true },
  { id: "vertex-claude", label: "Vertex AI Claude", baseUrl: "", protocol: "anthropic-messages", googleCloud: true },
  { id: "openai-compatible", get label() { return t("OpenAI 兼容"); }, baseUrl: "" },
];
const connectionPresets = computed<ProviderPreset[]>(() => [
  ...TYPES.filter(preset => preset.id === "chatgpt-plan" ? window.aiclaw?.providers.connectChatgpt : preset.id !== "github-copilot" || window.aiclaw?.providers.connectCopilot),
  ...LOCAL_MODEL_PROVIDERS.map(item => ({ ...item, label: item.name || t("自定义本地服务") })),
]);

const initialModels: Record<string, string> = {
  "chatgpt-plan": "gpt-6.1-sol", openai: "gpt-6.1-sol", claude: "claude-opus-5-5",
  openrouter: "anthropic/claude-opus-5.5", gemini: "gemini-4-neon",
  deepseek: "deepseek-v4-pro", "kimi-global": "kimi-k3.1-pro", kimi: "kimi-k3.1-pro",
  "qwen-global": "qwen3.8-max", qwen: "qwen3.8-max", zai: "glm-5.3", zhipu: "glm-5.3",
  minimax: "MiniMax-M3", "minimax-cn": "MiniMax-M3", xai: "grok-4.7",
  groq: "openai/gpt-oss-120b", mistral: "mistral-large-4",
  bedrock: "global.anthropic.claude-opus-5-5", "bedrock-openai": "openai.gpt-oss-120b-1:0",
  vertex: "google/gemini-4-neon", "vertex-claude": "claude-opus-5-5",
};
const presetLocation: Record<string, "region" | "resource" | "project"> = {
  bedrock: "region", "bedrock-openai": "region", azure: "resource", "azure-foundry-claude": "resource",
  vertex: "project", "vertex-claude": "project",
};
function localPreset(id: string): boolean {
  return LOCAL_MODEL_PROVIDERS.some(preset => preset.id === id);
}
function accountPreset(id: string): boolean {
  return id === "chatgpt-plan" || id === "github-copilot";
}

const PROTOCOLS = [
  {id: "chat-completions", label: "OpenAI Chat Completions"},
  {id: "responses", label: "OpenAI Responses"},
  {id: "anthropic-messages", label: "Claude Messages"},
  {id: "gemini", label: "Gemini Generate Content"},
];
function protocolLabel(protocol?: string): string {
  return PROTOCOLS.find(item => item.id === (protocol || "chat-completions"))?.label ?? protocol ?? "";
}

const expanded = ref(0);
const advanced = reactive<Record<number,boolean>>({});
/** 清单的搜索词与「添加模型」输入框，按服务 id 存。 */
const modelSearch = reactive<Record<number, string>>({});
const modelDrafts = reactive<Record<number, string>>({});

/** 一次最多列几行。一个网关能列出上百个模型，全铺出来那一块比整页还长。 */
const MAX_ROWS = 25;

/**
 * 清单里显示哪几行。
 *
 * 没搜索时**已标能力的排在前面**：回到这一页最常做的事是确认「我标了哪些」，
 * 而那几个往往淹在几百个名字中间。要给新模型标能力就搜它的名字。
 */
function modelRows(provider: ProviderRow): string[] {
  const keyword = (modelSearch[provider.id] ?? "").trim().toLowerCase();
  if (keyword) {
    return provider.models.filter((entry) => entry.toLowerCase().includes(keyword)).slice(0, MAX_ROWS);
  }
  const marked = provider.models.filter((entry) => parseModelMark(entry).roles.length > 0);
  const rest = provider.models.filter((entry) => parseModelMark(entry).roles.length === 0);
  return [...marked, ...rest].slice(0, MAX_ROWS);
}

/** 没列出来的还有多少个。不说的话用户会以为清单只有这些。 */
function hiddenCount(provider: ProviderRow): number {
  return Math.max(0, provider.models.length - modelRows(provider).length);
}

function markedCount(provider: ProviderRow): number {
  return provider.models.filter((entry) => parseModelMark(entry).roles.length > 0).length;
}

async function addModel(provider: ProviderRow): Promise<void> {
  const name = (modelDrafts[provider.id] ?? "").trim();
  if (!name) return;
  // 已经在清单里就不重复加：重名的两行会让勾选改到哪一行都说不清。
  if (!provider.models.some((entry) => parseModelMark(entry).name === name)) {
    await run(async () => {
      await actions.updateProvider({ id: provider.id, models: [...provider.models, name] });
      if (pendingDefault.value === provider.id && (provider.apiKeySet || provider.apiKeyOptional || provider.googleCloudAuth)) {
        await setDefaultProvider(provider.id, name);
      }
    });
  }
  modelDrafts[provider.id] = "";
}

async function removeModel(provider: ProviderRow, entry: string): Promise<void> {
  await run(() =>
    actions.updateProvider({
      id: provider.id,
      models: provider.models.filter((item) => item !== entry),
    }),
  );
}

/**
 * 按公开能力表（models.dev + LiteLLM）自动标记能力。
 *
 * 手动给上百个模型勾能力没人做得完，而没标的模型不会出现在角色候选里——
 * 功能配了等于没配。那份表只用来**加**标记，不会去掉手动勾过的。
 */
async function autoMark(provider: ProviderRow): Promise<void> {
  marking[provider.id] = { loading: true };
  try {
    const result = await actions.autoMarkProvider(provider.id);
    marking[provider.id] = { loading: false, ...result };
  } catch (error) {
    marking[provider.id] = { loading: false, error: describeError(error) };
  }
}

const marking = reactive<
  Record<
    number,
    { loading: boolean; matched?: number; unmatched?: number; guessed?: number; note?: string; error?: string }
  >
>({});
const saving = ref(false);
const adding = ref(false);
const addButton = ref<HTMLButtonElement>();
const firstPreset = ref<HTMLElement>();
const selectedPreset = ref<ProviderPreset>();
const draft = reactive({ name: "", baseUrl: "", apiKey: "", model: "", location: "", useForNew: true,
  protocol: "chat-completions" as ProviderRow["apiProtocol"] });
const pendingDefault = ref<number>();
const creating = ref(false);
const createError = ref("");
const copilotAttempt = ref("");
const copilotCode = ref("");
const copilotAllowPlaintext = ref(false);
const copiedCode = ref(false);

/** 每个服务的 Key 输入框。存完立刻清空，不让凭据留在 DOM 里。 */
const keyDrafts = reactive<Record<number, string>>({});
/** 「从端点拉取」的状态与结果，按服务 id 存。 */
const fetches = reactive<Record<number, { loading: boolean; error?: string; count?: number }>>({});

onMounted(() => {
  if (store.providers.length === 0) void actions.loadProviders();
});

function placeholderFor(type: string, api = "chat-completions"): string {
 if(type === "azure") return "https://your-resource.openai.azure.com/openai/v1";
  if (api === "anthropic-messages") return "https://api.anthropic.com/v1";
  if (api === "gemini") return "https://generativelanguage.googleapis.com/v1beta";
  return TYPES.find((item) => item.id === type)?.baseUrl || "https://example.com/v1";
}

async function run(task: () => Promise<unknown>): Promise<void> {
  saving.value = true;
  try {
    await task();
  } catch (error) {
    actions.showError(describeError(error));
  } finally {
    saving.value = false;
  }
}

function cancelCopilot(): void {
  const attempt = copilotAttempt.value;
  copilotAttempt.value = "";
  copilotCode.value = "";
  copiedCode.value = false;
  if (attempt) void window.aiclaw.providers.connectCopilot?.({ phase: "cancel", attempt }).catch(() => {});
}
onBeforeUnmount(cancelCopilot);

async function openAddDialog(): Promise<void> {
  cancelCopilot();
  adding.value = true;
  selectedPreset.value = undefined;
  draft.apiKey = "";
  createError.value = "";
  await nextTick();
  firstPreset.value?.querySelector("button")?.focus();
}

async function choosePreset(preset: ProviderPreset): Promise<void> {
  selectedPreset.value = preset;
  copilotAllowPlaintext.value = false;
  Object.assign(draft, {
    name: preset.id === "openai-compatible" ? "" : preset.label,
    baseUrl: preset.baseUrl, apiKey: "", model: initialModels[preset.id] ?? "",
    location: presetLocation[preset.id] === "region" ? "us-east-1" : "",
    protocol: preset.protocol || "chat-completions", useForNew: true,
  });
  createError.value = "";
  await nextTick();
  document.querySelector<HTMLElement>(".connection-form input:not([type=checkbox]), .connection-form button[type=submit]")?.focus();
}

function closeAddDialog(): void {
  if (creating.value && !copilotAttempt.value) return;
  cancelCopilot();
  creating.value = false;
  adding.value = false;
  draft.apiKey = "";
  void nextTick(() => addButton.value?.focus());
}

function validKey(type: string, key: string): boolean {
  return !key || (type === "qwen-token-plan" ? key.startsWith("sk-sp-") :
    !["qwen", "qwen-global"].includes(type) || !key.startsWith("sk-sp-"));
}

async function add(): Promise<void> {
  const preset = selectedPreset.value;
  if (!preset || creating.value) return;
  if (!validKey(preset.id, draft.apiKey.trim())) {
    createError.value = t("请使用与所选百炼渠道匹配的 API Key。");
    return;
  }
  const location = draft.location.trim();
  const kind = presetLocation[preset.id];
  const locationPatterns = { project: /^[a-z][a-z0-9-]{4,28}[a-z0-9]$/, region: /^[a-z]{2}(?:-[a-z0-9]+)+-\d{1,2}$/, resource: /^[a-z0-9](?:[a-z0-9-]{0,62}[a-z0-9])?$/ };
  if (kind && !locationPatterns[kind].test(location)) {
    createError.value = t("请输入有效的服务位置。");
    return;
  }
  const vertexBase = `https://aiplatform.googleapis.com/v1/projects/${location}/locations/global`;
  const replica = {
    "vertex": vertexBase + "/endpoints/openapi", "vertex-claude": vertexBase,
    "azure": `https://${location}.openai.azure.com/openai/v1`,
    "azure-foundry-claude": `https://${location}.services.ai.azure.com/anthropic/v1`,
    "bedrock": `https://bedrock-runtime.${location}.amazonaws.com/anthropic/v1`,
    "bedrock-openai": `https://bedrock-runtime.${location}.amazonaws.com/openai/v1`,
  };
  const baseUrl = replica[preset.id as keyof typeof replica] ?? draft.baseUrl.trim();
  creating.value = true;
  createError.value = "";
  try {
    if (preset.id === "github-copilot") {
      const attempt = copilotAttempt.value || crypto.randomUUID();
      const code = copilotCode.value;
      copilotAttempt.value = attempt;
      try {
        if (code) await connectCopilot({ phase: "browser" });
        const result = await connectCopilot(code
          ? { phase: "finish", attempt, allowPlaintext: copilotAllowPlaintext.value }
          : { phase: "begin", attempt });
        if (copilotAttempt.value !== attempt) return;
        if (result.deviceCode) {
          copilotCode.value = result.deviceCode;
          return;
        }
        copilotAttempt.value = "";
        copilotCode.value = "";
        await actions.loadProviders();
        if (result.provider) await completeAdd(result.provider);
      } catch (error) {
        if (copilotAttempt.value !== attempt) return;
        cancelCopilot();
        throw error;
      }
      return;
    }
    const created = preset.id === "chatgpt-plan"
      ? await connectChatgpt({ model: draft.model.trim() })
      : await actions.createProvider({
          type: preset.id,
          name: draft.name.trim(),
          baseUrl,
          apiKey: draft.apiKey.trim() || undefined,
          apiProtocol: draft.protocol,
          models: draft.model.trim() ? [draft.model.trim()] : undefined,
        });
    await completeAdd(created);
  } catch (error) {
    createError.value = describeError(error);
  } finally {
    creating.value = false;
  }
}

async function completeAdd(created: ProviderRow): Promise<void> {
  expanded.value = created.id;
  if (draft.useForNew) {
    const usableModel = created.models[0];
    if ((created.apiKeySet || created.apiKeyOptional || created.googleCloudAuth) && usableModel) {
      await run(() => setDefaultProvider(created.id, usableModel));
    } else {
      pendingDefault.value = created.id;
    }
  }
  draft.apiKey = "";
  adding.value = false;
  await nextTick();
  document.getElementById(`provider-name-${created.id}`)?.focus();
}

async function setDefaultProvider(id: number, entry: string): Promise<void> {
  const model = parseModelMark(entry);
  await actions.saveConfig({ providerId: id, model: model.name, contextWindow: model.context });
  if (pendingDefault.value === id) pendingDefault.value = undefined;
}

async function connectCopilot(params: CopilotConnectionRequest): Promise<{ provider?: ProviderRow; deviceCode?: string }> {
  const connect = window.aiclaw.providers.connectCopilot;
  if (!connect) throw new Error(t("请在 AIClaw 桌面应用中连接 GitHub Copilot。"));
  return (await connect(params) ?? {}) as { provider?: ProviderRow; deviceCode?: string };
}

async function copyCopilotCode(): Promise<void> {
  try {
    await window.aiclaw.clipboard.write(copilotCode.value);
    copiedCode.value = true;
  } catch {
    copiedCode.value = false;
  }
}

async function connectChatgpt(params: { providerId?: number; model?: string }): Promise<ProviderRow> {
  const connect = window.aiclaw.providers.connectChatgpt;
  if (!connect) throw new Error(t("请在 AIClaw 桌面应用中连接 ChatGPT。"));
  const provider = await connect(params) as ProviderRow;
  await actions.loadProviders();
  return provider;
}

async function patch(
  id: number,
  change: { capabilityOverrides?: ProviderRow["capabilityOverrides"]; routingMode?: "auto" | "manual"; modelOverrides?: ProviderRow["modelOverrides"]; apiProtocol?: ProviderRow["apiProtocol"]; name?: string; type?: string; baseUrl?: string; models?: string[]; enabled?: boolean },
): Promise<void> {
  await run(() => actions.updateProvider({ id, ...change }));
}

async function changeProtocol(provider: ProviderRow, event: Event): Promise<void> {
  const select = event.target as HTMLSelectElement;
  const next = select.value as ProviderRow["apiProtocol"];
  select.value = provider.apiProtocol || "chat-completions";
  await patch(provider.id, { apiProtocol: next });
}

async function changeRouting(provider: ProviderRow, event: Event): Promise<void> {
 const select=event.target as HTMLSelectElement;
 const next=select.value as "auto" | "manual";
 select.value=provider.routingMode || "auto";
 await patch(provider.id,{routingMode:next});
}

async function changeModelProtocol(provider: ProviderRow, entry: string, event: Event): Promise<void> {
 const select=event.target as HTMLSelectElement;
 const name=parseModelMark(entry).name;
 const value=select.value as ProviderRow["apiProtocol"];
 select.value=provider.modelOverrides?.[name] || "";
 const overrides={...provider.modelOverrides};
 if(value) overrides[name]=value; else delete overrides[name];
 await patch(provider.id,{modelOverrides:overrides});
}

type ModelCaps = NonNullable<ProviderRow["capabilityOverrides"]>[string];
const capabilityFields = ["tools", "vision", "audioInput", "reasoning"] as const;
function capabilitySource(provider: ProviderRow, entry: string): string {
 const route=provider.modelRoutes?.[parseModelMark(entry).name];
 return Object.entries(route?.evidence ?? {}).map(([field,source]) => `${field}: ${source.source}${source.updatedAt ? " · " + new Date(source.updatedAt).toLocaleDateString() : ""}${source.url ? " · " + source.url : ""}`).join("\n");
}
async function changeCapability(provider: ProviderRow, entry: string, field: keyof ModelCaps, event: Event): Promise<void> {
 const input=event.target as HTMLInputElement;
 const name=parseModelMark(entry).name;
 const prior=provider.capabilityOverrides?.[name] ?? {};
 const value=input.value.trim();
 input.value=String(prior[field] ?? "");
 const caps={...prior};
 if (!value) delete caps[field];
 else if(field === "contextWindow") caps.contextWindow=Number(value);
 else Object.assign(caps,{[field]:value});
 const overrides={...provider.capabilityOverrides};
 if(Object.keys(caps).length) overrides[name]=caps; else delete overrides[name];
 await patch(provider.id,{capabilityOverrides:overrides});
}

async function saveKey(id: number): Promise<void> {
  const key = keyDrafts[id]?.trim();
  if (!key) return;
  const type = store.providers.find(provider => provider.id === id)?.type ?? "";
  if (!validKey(type, key)) {
    actions.showError(t("请使用与所选百炼渠道匹配的 API Key。"));
    return;
  }
  await run(async () => {
    await actions.updateProvider({ id, apiKey: key });
    keyDrafts[id] = "";
    const model = store.providers.find(provider => provider.id === id)?.models[0];
    if (pendingDefault.value === id && model) await setDefaultProvider(id, model);
  });
}

async function disconnectChatgpt(provider: ProviderRow): Promise<void> {
  const disconnect = window.aiclaw.providers.disconnectChatgpt;
  if (!disconnect) throw new Error(t("请在 AIClaw 桌面应用中连接 ChatGPT。"));
  const result = await disconnect(provider.id);
  await actions.loadProviders();
  if (!result.revoked) actions.showError(t("已清除本地 ChatGPT 登录，未能确认服务端撤销。"));
}

async function remove(provider: ProviderRow): Promise<void> {
  if (!confirm(t("删除模型服务「{name}」？用它的会话下次恢复时要重新选模型。", { name: provider.name }))) return;
  await run(async () => {
    if (provider.type === "chatgpt-plan" && provider.apiKeySet) await disconnectChatgpt(provider);
    await actions.deleteProvider(provider.id);
  });
}

function toggleExpand(id: number): void {
  expanded.value = expanded.value === id ? 0 : id;
}

/**
 * 给某个模型加上或去掉一个能力。
 *
 * 能力标记直接写在清单项上（`qwen3-vl#vision`），所以这里改的是清单本身——
 * 不另存一份映射：另存一份就要处理「模型改名了标记还留着」这类不同步。
 */
async function toggleRole(provider: ProviderRow, entry: string, role: ModelRole, on: boolean): Promise<void> {
  const parsed = parseModelMark(entry);
  const roles = on ? [...parsed.roles, role] : parsed.roles.filter((item) => item !== role);
  const next = provider.models.map((item) =>
    item === entry ? formatModelMark({ ...parsed, roles }) : item,
  );
  await run(() => actions.updateProvider({ id: provider.id, models: next }));
}

/**
 * 到端点拉一遍模型名，并进清单。
 *
 * 是「并进」不是「换掉」：用户手写的名字（端点 /models 不一定列全）不该被
 * 一次拉取冲掉。拉到的原样加进来，重复的不加。
 */
async function fetchModels(provider: ProviderRow): Promise<void> {
  fetches[provider.id] = { loading: true };
  try {
    const remote = await actions.fetchProviderModels(provider.id);
    // 按模型名比，不按整条字符串：清单里的 `qwen-image-3.0#image` 与拉回来的
    // `qwen-image-3.0` 是同一个模型，按字符串比会出现两行。
    const merged = [...provider.models];
    const known = new Set(merged.map((entry) => parseModelMark(entry).name.toLowerCase()));
    for (const name of remote) {
      const key = parseModelMark(name).name.toLowerCase();
      if (known.has(key)) continue;
      known.add(key);
      merged.push(name);
    }
    await actions.updateProvider({ id: provider.id, models: merged });
    if (pendingDefault.value === provider.id && merged[0]) await setDefaultProvider(provider.id, merged[0]);
    fetches[provider.id] = { loading: false, count: remote.length };
  } catch (error) {
    fetches[provider.id] = { loading: false, error: describeError(error) };
  }
}

/** 收起时那一行右边的状态字。 */
function summary(provider: ProviderRow): string {
  if (!provider.apiKeySet && !provider.apiKeyOptional && !provider.googleCloudAuth) return t("没配 Key");
  if (provider.models.length === 0) return t("清单为空");
  return t("{n} 个模型", { n: provider.models.length });
}
</script>

<template>
  <div class="page settings-screen">
    <section>
      <SettingsHeading icon="providers" :title="t('模型服务')">
        <template #actions>
          <button v-if="!adding" ref="addButton" class="primary" type="button" :aria-expanded="adding" aria-controls="add-provider-panel"
            :disabled="saving || store.providersLoading" @click="openAddDialog">
            <span aria-hidden="true">+</span> {{ t("添加模型服务") }}
          </button>
          <button class="ghost" type="button" :disabled="saving || store.providersLoading"
            @click="actions.loadProviders()">{{ t("刷新") }}</button>
        </template>
        <p class="sub">
          {{ t("管理模型渠道、连接凭据和对话可选的模型。") }}
        </p>
      </SettingsHeading>
      <section v-if="adding" id="add-provider-panel" class="connection-panel" aria-labelledby="connection-title">
        <header>
          <h3 id="connection-title">{{ selectedPreset ? t("连接 {service}", { service: selectedPreset.label }) : t("添加连接") }}</h3>
          <button type="button" class="ghost" :disabled="creating && !copilotAttempt" @click="closeAddDialog">{{ t("取消") }}</button>
        </header>
        <p v-if="!selectedPreset" class="hint">{{ t("选择你已有账号或准备连接的服务。") }}</p>
        <div v-if="!selectedPreset" ref="firstPreset" class="connection-grid">
          <button v-for="preset in connectionPresets" :key="preset.id" type="button" class="connection-option" @click="choosePreset(preset)">
            <span class="connection-mark" aria-hidden="true">{{ preset.label.slice(0, 1) }}</span>
            <span><strong>{{ preset.label }}</strong><small>{{ preset.id === "github-copilot" ? t("Copilot 订阅，官方 SDK") : preset.id === "chatgpt-plan" ? t("ChatGPT 订阅") : preset.googleCloud ? t("Google Cloud 账号") : preset.id === "qwen-token-plan" ? t("Token Plan 专属 API Key") : localPreset(preset.id) ? t("本地模型") : t("API Key") }}</small></span>
          </button>
        </div>
        <form v-else class="connection-form" @submit.prevent="add">
          <button type="button" class="ghost connection-back" :disabled="creating" @click="openAddDialog">{{ t("选择其他服务") }}</button>
          <label v-if="selectedPreset.id === 'openai-compatible'">{{ t("名称") }}<input v-model.trim="draft.name" required :disabled="creating" /></label>
          <label v-if="selectedPreset.id === 'openai-compatible' || localPreset(selectedPreset.id)">{{ t("基础地址") }}<input v-model="draft.baseUrl" type="url" required :disabled="creating" /></label>
          <label v-if="selectedPreset.id === 'openai-compatible'">{{ t("API 协议") }}
            <select v-model="draft.protocol" :disabled="creating"><option value="chat-completions">{{ t("OpenAI 兼容") }}</option><option value="anthropic-messages">Anthropic</option></select>
          </label>
          <label v-if="presetLocation[selectedPreset.id]">
            {{ presetLocation[selectedPreset.id] === 'project' ? t("Google Cloud 项目 ID") : presetLocation[selectedPreset.id] === 'region' ? t("区域") : t("资源名") }}
            <input v-model.trim="draft.location" required :disabled="creating" />
          </label>
          <label v-if="presetLocation[selectedPreset.id] === 'resource'">{{ t("部署名") }}<input v-model.trim="draft.model" required :disabled="creating" /></label>
          <p v-if="selectedPreset.googleCloud" class="hint">{{ t("请先在本机终端配置 Google Cloud 应用默认凭据。") }} <code>gcloud auth application-default login</code></p>
          <template v-if="selectedPreset.id === 'github-copilot'">
            <p class="hint">{{ t("请先安装 GitHub Copilot CLI。已有登录可直接连接，也可以使用设备码登录。") }}</p>
            <div v-if="copilotCode" class="copilot-device" role="status">
              <span>{{ t("在 GitHub 浏览器页面输入设备码。") }}</span>
              <div><code>{{ copilotCode }}</code><button type="button" class="ghost" @click="copyCopilotCode">{{ copiedCode ? t("已复制") : t("复制设备码") }}</button></div>
              <label class="connection-default"><input v-model="copilotAllowPlaintext" type="checkbox" :disabled="creating" />{{ t("系统密钥库不可用时，允许 Copilot CLI 将凭据以明文保存在本机。") }}</label>
            </div>
          </template>
          <p v-if="selectedPreset.id === 'chatgpt-plan'" class="hint">{{ t("将在浏览器中打开 ChatGPT 登录。") }}</p>
          <label v-if="!selectedPreset.googleCloud && !accountPreset(selectedPreset.id) && !localPreset(selectedPreset.id)">API Key
            <input v-model="draft.apiKey" type="password" autocomplete="new-password" :placeholder="selectedPreset.id === 'qwen-token-plan' ? 'sk-sp-…' : ''" :disabled="creating" />
          </label>
          <label class="connection-default"><input v-model="draft.useForNew" type="checkbox" :disabled="creating" />{{ t("用于新会话") }}</label>
          <p v-if="creating && selectedPreset.id === 'chatgpt-plan'" class="hint" role="status">{{ t("请在打开的浏览器中完成 ChatGPT 授权。") }}</p>
          <p v-if="createError" class="hint bad" role="alert">{{ createError }}</p>
          <footer><button type="submit" class="primary" :disabled="creating">{{ creating ? t("保存中…") : selectedPreset.id === "chatgpt-plan" ? t("使用 ChatGPT 继续") : selectedPreset.id === "github-copilot" ? (copilotCode ? t("打开 GitHub 授权") : t("连接 GitHub Copilot")) : t("添加连接") }}</button></footer>
        </form>
      </section>

      <p v-if="store.providersError" class="note warn">{{ store.providersError }}</p>
      <p v-else-if="store.providers.length === 0 && !store.providersLoading" class="note">
        {{ t("还没有模型服务。添加一个，填上端点与 Key，再写上模型名。") }}
      </p>

      <article
        v-for="provider in store.providers"
        :key="provider.id"
        class="card"
        :class="{ off: !provider.enabled }"
      >
        <div class="card-head">
          <button
            class="disclose"
            :aria-expanded="expanded === provider.id"
            @click="toggleExpand(provider.id)"
          >
            <SettingsIcon class="disclosure-icon" name="chevron" />
            <span class="name">{{ provider.name || t("未命名") }}</span>
            <span class="badge">{{ provider.routingMode === "manual" ? protocolLabel(provider.apiProtocol) : t("自动路由") }}</span>
            <span class="badge">{{ provider.apiKeyOptional ? t("本地模型") : (TYPES.find((item) => item.id === provider.type)?.label ?? provider.type) }}</span>
            <span class="state" :class="{ bad: !provider.apiKeySet && !provider.apiKeyOptional && !provider.googleCloudAuth }">{{ summary(provider) }}</span>
          </button>
          <label class="toggle">
            <input
              type="checkbox"
              :checked="provider.enabled"
              @change="patch(provider.id, { enabled: ($event.target as HTMLInputElement).checked })"
            />
            {{ t("启用") }}
          </label>
          <button class="icon" :aria-label="t('删除')" :title="t(`删除`)" @click="remove(provider)"><SettingsIcon name="trash" /></button>
        </div>

        <template v-if="expanded === provider.id">
          <label>
            <span>{{ t("名字") }}</span>
            <input
              :id="`provider-name-${provider.id}`"
              :value="provider.name"
              :placeholder="t(`给这个服务起个名字`)"
              @change="patch(provider.id, { name: ($event.target as HTMLInputElement).value })"
            />
          </label>

          <button v-if="!provider.googleCloudAuth && !accountPreset(provider.type)" class="ghost small provider-advanced" :aria-expanded="!!advanced[provider.id]" @click="advanced[provider.id] = !advanced[provider.id]">{{ t("高级设置") }}</button>
          <template v-if="advanced[provider.id]">
          <label>
            <span>{{ t("接入策略") }}</span>
            <select class="provider-routing" :value="provider.routingMode || 'auto'" :disabled="saving" @change="changeRouting(provider,$event)">
              <option value="auto">{{ t("自动（推荐）") }}</option>
              <option value="manual">{{ t("手动指定服务协议") }}</option>
            </select>
          </label>
          <label v-if="provider.routingMode === 'manual'">
            <span>{{ t("API 协议") }}</span>
            <select class="provider-protocol" :value="provider.apiProtocol || 'chat-completions'"
              :disabled="saving" @change="changeProtocol(provider, $event)">
              <option v-for="item in PROTOCOLS" :key="item.id" :value="item.id">{{ item.label }}</option>
            </select>
          </label>
          <p class="hint">{{ t("按服务商提供的接口选择协议；切换不会自动修改已有端点、模型或推理强度。") }}</p>
          <p v-if="provider.apiProtocol === 'anthropic-messages'" class="hint">{{ t("Claude 原生协议支持对话、工具和图片理解；画图与语音请选择其他支持的服务。显式推理档位需要模型支持 adaptive thinking。") }}</p>
          <p v-if="provider.apiProtocol === 'gemini'" class="hint">{{ t("Gemini 原生协议使用 /v1beta 基础地址；显式推理档位需要模型支持 thinkingLevel，旧模型可选模型默认。") }}</p>
          </template>
          <p class="hint">{{ t("接入策略") }}：{{ provider.serviceProfile || provider.type }} · {{ t("修改从下一次模型请求生效") }}</p>
          <div class="pair">
            <label>
              <span>{{ t("类型") }}</span>
              <select
                v-if="!provider.apiKeyOptional && !provider.googleCloudAuth && !accountPreset(provider.type)"
                :value="provider.type"
                @change="patch(provider.id, { type: ($event.target as HTMLSelectElement).value })"
              >
                <option v-if="!TYPES.some(kind => kind.id === provider.type)" :value="provider.type">{{ provider.type }}</option>
                <option v-for="kind in TYPES.filter(item => !item.googleCloud && !accountPreset(item.id))" :key="kind.id" :value="kind.id">{{ kind.label }}</option>
              </select>
              <input v-else-if="provider.googleCloudAuth || accountPreset(provider.type)" readonly :value="TYPES.find(kind => kind.id === provider.type)?.label" />
              <input v-else readonly :value="LOCAL_MODEL_PROVIDERS.find((preset) => preset.id === provider.type)?.name || t('自定义本地服务')" />
            </label>
            <label>
              <span>{{ t("端点") }}</span>
              <input
                :value="provider.baseUrl"
                :readonly="provider.type === 'chatgpt-plan'"
                :placeholder="provider.defaultBaseUrl || placeholderFor(provider.type, provider.apiProtocol)"
                @change="patch(provider.id, { baseUrl: ($event.target as HTMLInputElement).value })"
              />
            </label>
          </div>
          <div v-if="provider.type === 'chatgpt-plan'" class="key-row">
            <button class="ghost" type="button" :disabled="saving"
              @click="run(() => connectChatgpt({ providerId: provider.id }))">{{ t("重新连接 ChatGPT") }}</button>
            <button v-if="provider.apiKeySet" class="ghost" type="button" :disabled="saving"
              @click="run(() => disconnectChatgpt(provider))">{{ t("退出 ChatGPT") }}</button>
          </div>
          <button v-else-if="provider.type === 'github-copilot'" type="button" class="ghost" :disabled="saving"
            @click="run(async () => { await connectCopilot({ phase: 'refresh', providerId: provider.id }); await actions.loadProviders(); })">{{ t("刷新 Copilot 账号和模型") }}</button>
          <p v-else-if="provider.googleCloudAuth" class="hint">{{ t("使用本机的 Google Cloud 应用默认凭据。请手动添加项目中可用的模型 ID。") }}</p>
          <p v-else-if="provider.apiKeyOptional" class="hint">{{ t("启动本地模型服务后拉取模型。填写 OpenAI 兼容基础地址，例如 http://127.0.0.1:11434/v1。") }}</p>
          <p v-else class="hint">{{ t("填到") }} <code>/v1</code>{{ t("。留空用该类型的默认端点（OpenAI 兼容类型必须填）。") }}</p>

          <label v-if="!provider.googleCloudAuth && !accountPreset(provider.type)">
            <span>{{ provider.apiKeyOptional ? t("Key（可选）") : "Key" }}<em v-if="provider.apiKeySet">{{ t("已配置") }}</em></span>
            <div class="key-row">
              <input
                v-model="keyDrafts[provider.id]"
                type="password"
                :placeholder="provider.apiKeySet ? t(`留空表示不修改`) : 'sk-…'"
                @keydown.enter="saveKey(provider.id)"
              />
              <button class="ghost" :disabled="!keyDrafts[provider.id]" @click="saveKey(provider.id)">
                {{ t("保存 Key") }}
              </button>
              <button v-if="provider.apiKeyOptional && provider.apiKeySet" class="ghost" :disabled="saving"
                @click="run(() => actions.updateProvider({ id: provider.id, apiKey: '' }))">{{ t("清除 Key") }}</button>
            </div>
          </label>

          <!-- 模型清单与能力标记是同一份数据的两个面，所以是一个列表而不是
               两块：清单里每行就是「这个模型叫什么、它还能做什么」。 -->
          <div class="models">
            <div class="models-head">
              <span class="models-title">
                {{ t("模型清单") }}
                <em>{{ t("{n} 个", { n: provider.models.length }) }}{{ markedCount(provider) ? " · " + t("{n} 个标了能力", { n: markedCount(provider) }) : "" }}</em>
              </span>
              <input
                v-model="modelSearch[provider.id]"
                class="models-search"
                :placeholder="t(`搜索模型`)"
              />
            </div>

            <div class="model-add">
              <input
                v-model="modelDrafts[provider.id]"
                :placeholder="t(`手动添加一个模型名，回车确认`)"
                @keydown.enter="addModel(provider)"
              />
              <button class="ghost small" :disabled="!modelDrafts[provider.id]" @click="addModel(provider)">
                {{ t("添加") }}
              </button>
            </div>

            <p v-if="provider.models.length === 0" class="hint">
              {{ t("还没有模型。从端点拉一遍，或者手动加一个——清单里的模型名就是发给服务的那个名字。") }}
            </p>
            <p v-else-if="modelRows(provider).length === 0" class="hint">
              {{ t("没有匹配「{keyword}」的模型。", { keyword: modelSearch[provider.id] ?? "" }) }}
            </p>

            <div v-for="entry in modelRows(provider)" :key="entry" class="model-row">
              <code class="model-name">{{ parseModelMark(entry).name }}</code>
              <span class="model-route" :title="provider.modelRoutes?.[parseModelMark(entry).name]?.source">
                {{ provider.modelRoutes?.[parseModelMark(entry).name] ? protocolLabel(provider.modelRoutes?.[parseModelMark(entry).name]?.apiProtocol) : t("待解析") }}
              </span>
              <select v-if="advanced[provider.id]" class="model-protocol" :aria-label="t('模型协议覆盖')" :value="provider.modelOverrides?.[parseModelMark(entry).name] || ''" :disabled="saving" @change="changeModelProtocol(provider,entry,$event)">
                <option value="">{{ t("自动（推荐）") }}</option>
                <option v-for="item in PROTOCOLS" :key="item.id" :value="item.id">{{ item.label }}</option>
              </select>
              <label v-for="role in MODEL_ROLES" :key="role" class="cap" :title="ROLE_LABELS[role]">
                <input
                  type="checkbox"
                  :checked="parseModelMark(entry).roles.includes(role)"
                  @change="toggleRole(provider, entry, role, ($event.target as HTMLInputElement).checked)"
                />
                {{ ROLE_LABELS[role] }}
              </label>
              <button class="icon" :title="t(`从清单里移除`)" @click="removeModel(provider, entry)">×</button>
              <details v-if="advanced[provider.id]" class="model-capabilities">
                <summary :title="capabilitySource(provider,entry)">{{ t("能力覆盖与来源") }}</summary>
                <label v-for="field in capabilityFields" :key="field">{{ field }}
                  <select :aria-label="field" :value="provider.capabilityOverrides?.[parseModelMark(entry).name]?.[field] ?? ''" :disabled="saving" @change="changeCapability(provider,entry,field,$event)">
                    <option value="">{{ t("自动（推荐）") }}</option><option value="supported">{{ t("支持") }}</option><option value="unsupported">{{ t("不支持") }}</option>
                  </select>
                </label>
                <label>{{ t("推理强度") }}<input :value="provider.capabilityOverrides?.[parseModelMark(entry).name]?.reasoningEfforts ?? ''" placeholder="low,medium,high" :disabled="saving" @change="changeCapability(provider,entry,'reasoningEfforts',$event)" /></label>
                <label>{{ t("上下文窗口") }}<input type="number" min="1" max="100000000" :value="provider.capabilityOverrides?.[parseModelMark(entry).name]?.contextWindow ?? ''" :disabled="saving" @change="changeCapability(provider,entry,'contextWindow',$event)" /></label>
                <pre>{{ capabilitySource(provider,entry) }}</pre>
              </details>
              <!-- 勾反了当场说：选了这个角色一用就是一个莫名其妙的 400，那时已经离这里很远。 -->
              <span v-if="markConflict(entry)" class="hint bad conflict">{{ markConflict(entry) }}</span>
            </div>

            <p v-if="hiddenCount(provider) > 0" class="hint">
              {{ t("还有 {n} 个没列出来，搜索名字找它们。", { n: hiddenCount(provider) }) }}
            </p>
            <p class="hint">
              {{ t("勾了能力的模型会出现在「配置 → 多模态」对应角色的候选里。不勾不影响它当对话模型用。") }}
            </p>
          </div>

          <div class="fetch">
            <button
              class="ghost small"
              v-if="!provider.googleCloudAuth && !accountPreset(provider.type)"
              :disabled="(!provider.apiKeySet && !provider.apiKeyOptional) || fetches[provider.id]?.loading"
              @click="fetchModels(provider)"
            >
              {{ fetches[provider.id]?.loading ? t("拉取中…") : t("从端点拉取模型名") }}
            </button>
            <button
              v-if="!provider.apiKeyOptional"
              class="ghost small"
              :disabled="provider.models.length === 0 || marking[provider.id]?.loading"
              @click="autoMark(provider)"
            >
              {{ marking[provider.id]?.loading ? t("查询中…") : t("自动标记能力") }}
            </button>
            <span v-if="marking[provider.id]?.error" class="hint bad">{{ marking[provider.id]!.error }}</span>
            <span v-else-if="marking[provider.id]?.matched !== undefined" class="hint">
              {{ t("查到 {n} 个", { n: marking[provider.id]!.matched ?? 0 }) }}<template v-if="marking[provider.id]?.guessed">{{ t("，{n} 个表里没有、按名字猜的", { n: marking[provider.id]!.guessed ?? 0 }) }}</template>{{ t("，另 {n} 个表里没有，要自己勾。", { n: marking[provider.id]!.unmatched ?? 0 }) }}
              <!-- 两份表少拉到一份时说出来：结果不完整，用户该知道再点一次可能更全。 -->
              <template v-if="marking[provider.id]?.note">{{ t("{note}。", { note: marking[provider.id]!.note ?? "" }) }}</template>
            </span>
            <span v-if="fetches[provider.id]?.error" class="hint bad">{{ fetches[provider.id]?.error }}</span>
            <span v-else-if="fetches[provider.id]?.count !== undefined" class="hint">
              {{ t("端点返回 {n} 个，已并进清单。", { n: fetches[provider.id]?.count ?? 0 }) }}
            </span>
            <span v-else-if="!provider.apiKeySet && !provider.apiKeyOptional && !provider.googleCloudAuth" class="hint">{{ t("先保存 Key 才能拉取。") }}</span>
          </div>
        </template>
      </article>

      <p v-if="saving" class="note">{{ t("保存中…") }}</p>
    </section>
  </div>
</template>

<style scoped>
section {
  display: flex;
  flex-direction: column;
  gap: 14px;
  margin: 0 auto;
}

.sub {
  margin: 0;
  color: var(--muted);
  font-size: 12px;
  line-height: 1.7;
}

.connection-panel { margin: 0 0 18px; border: 1px solid var(--rule); border-radius: 14px; padding: 14px; background: var(--surface); }
.connection-panel header, .connection-form footer { display: flex; align-items: center; justify-content: space-between; gap: 10px; }
.connection-panel h3 { margin: 0; font-size: 15px; }
.connection-grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(100%, 188px), 1fr)); gap: 8px; margin-top: 12px; }
.connection-option { display: flex; align-items: center; gap: 9px; padding: 10px; min-height: 64px; border: 1px solid var(--rule); border-radius: 10px; color: var(--ink); background: var(--surface-2); text-align: start; cursor: pointer; font: inherit; }
.connection-option:hover, .connection-option:focus-visible { border-color: var(--accent); background: var(--accent-soft); }
.connection-option strong { display: block; font-size: 13px; line-height: 1.3; overflow-wrap: anywhere; }
.connection-option small { display: block; margin-top: 4px; font-size: 11px; color: var(--muted); }
.connection-mark { display: grid; place-items: center; flex: 0 0 30px; height: 30px; border-radius: 8px; background: var(--accent-soft); color: var(--accent); font-weight: 650; }
.connection-form { display: grid; gap: 12px; margin-top: 12px; }
.connection-form label { display: grid; gap: 5px; }
.connection-form .connection-back { justify-self: start; }
.connection-form .connection-default { display: flex; align-items: center; gap: 8px; }
.connection-form .connection-default input { width: auto; }
.copilot-device { display: grid; gap: 8px; padding: 12px; border-radius: 10px; background: var(--surface-2); }
.copilot-device div { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
.copilot-device code { font-size: 16px; font-weight: 650; letter-spacing: .08em; }
.connection-form footer { justify-content: flex-end; }
.connection-form input { min-width: 0; width: 100%; box-sizing: border-box; }

.card {
  display: flex;
  flex-direction: column;
  gap: 11px;
  padding: 14px 16px;
  border: 1px solid var(--rule);
  border-radius: var(--r-lg);
  background: var(--surface);
  box-shadow: var(--shadow-1);
}

/* 停用的压暗但不隐藏：让用户看得见自己关了什么。 */
.card.off {
  background: var(--surface-2);
}

.card-head {
  display: flex;
  align-items: center;
  gap: 10px;
}

/* 整行都能点开，不只是那个小三角——收起态下这一行就是这张卡片本身。 */
.disclose {
  flex: 1;
  min-width: 0;
  display: flex;
  align-items: baseline;
  gap: 8px;
  padding: 2px 0;
  border: none;
  background: none;
  text-align: left;
  cursor: pointer;
  color: inherit;
}

.name {
  font-size: 13px;
  font-weight: 500;
  white-space: nowrap;
}

.state {
  flex: 1;
  min-width: 0;
  color: var(--muted);
  font-size: 11.5px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.state.bad {
  color: var(--danger);
}

.badge {
  flex: 0 0 auto;
  padding: 2px 8px;
  border-radius: var(--r-full);
  background: var(--surface-2);
  color: var(--muted);
  font-size: 10.5px;
  white-space: nowrap;
}

.toggle {
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  gap: 5px;
  font-size: 12px;
  color: var(--ink-2);
  cursor: pointer;
  white-space: nowrap;
}

.toggle input {
  width: auto;
}

.icon {
  flex: 0 0 auto;
  width: 24px;
  height: 24px;
  border: none;
  border-radius: var(--r-sm);
  background: none;
  color: var(--muted);
  font-size: 15px;
  line-height: 1;
  cursor: pointer;
}

.icon:hover {
  background: var(--danger-soft);
  color: var(--danger);
}

label {
  display: flex;
  flex-direction: column;
  gap: 5px;
  font-size: 13px;
}

label > span {
  display: flex;
  align-items: center;
  gap: 8px;
  color: var(--ink-2);
  font-size: 12px;
  font-weight: 500;
}

label > span em {
  padding: 1px 7px;
  border-radius: var(--r-full);
  background: var(--accent-soft);
  color: var(--accent);
  font-size: 10.5px;
  font-style: normal;
}

.pair {
  display: grid;
  grid-template-columns: 1fr 2fr;
  gap: 10px;
}

.key-row {
  display: flex;
  gap: 8px;
}

.key-row input {
  flex: 1;
}

/* 按钮不跟着输入框挤，否则「保存 Key」会被压成两行竖排。 */
.key-row button {
  flex: 0 0 auto;
  white-space: nowrap;
}

.fetch {
  display: flex;
  align-items: center;
  gap: 10px;
}

.models {
  display: flex;
  flex-direction: column;
  gap: 8px;
  padding: 12px 14px;
  border: 1px solid var(--rule);
  border-radius: var(--r-md);
  background: var(--surface-2);
}

.models-head {
  display: flex;
  align-items: center;
  gap: 10px;
}

.models-title {
  flex: 0 0 auto;
  font-size: 12px;
  font-weight: 600;
  color: var(--ink-2);
}

.models-title em {
  margin-left: 6px;
  color: var(--muted);
  font-style: normal;
  font-weight: 400;
}

.models-search {
  flex: 1;
  min-width: 0;
  padding: 4px 8px;
  border: 1px solid var(--rule);
  border-radius: var(--r-sm);
  background: var(--surface);
  color: inherit;
  font-size: 12px;
}

.model-add {
  display: flex;
  gap: 8px;
}

.model-add input {
  flex: 1;
  min-width: 0;
}

.model-add button {
  flex: 0 0 auto;
  white-space: nowrap;
}

.model-route { color: var(--muted); font-size: 11px; }
.model-protocol { max-width: 180px; }
.model-row {
  display: flex;
  align-items: center;
  gap: 10px;
  flex-wrap: wrap;
  padding: 3px 0;
  border-top: 1px solid var(--rule);
}

.model-name {
  flex: 1 1 160px;
  min-width: 0;
  font-family: var(--mono);
  font-size: 11.5px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.cap {
  display: flex;
  align-items: center;
  gap: 4px;
  font-size: 11.5px;
  color: var(--ink-2);
  white-space: nowrap;
  cursor: pointer;
}

.conflict {
  flex-basis: 100%;
  margin-left: 2px;
}

.cap input {
  width: auto;
}

button.small {
  padding: 3px 10px;
  font-size: 11.5px;
}

.note {
  margin: 0;
  color: var(--muted);
  font-size: 12px;
  line-height: 1.7;
}

.note.warn {
  color: var(--danger);
  background: var(--danger-soft);
  padding: 10px 13px;
  border-radius: var(--r-md);
}

.hint {
  margin: 0;
  color: var(--muted);
  font-size: 11.5px;
  line-height: 1.6;
}

.hint.bad {
  color: var(--danger);
}
</style>

<style scoped>
.model-capabilities { flex-basis: 100%; font-size: 11px; color: var(--muted); }
.model-capabilities label { display: inline-flex; gap: 6px; align-items: center; margin: 8px 12px 0 0; }
.model-capabilities input { width: 150px; }
.model-capabilities pre { white-space: pre-wrap; overflow-wrap: anywhere; font: inherit; }
</style>
