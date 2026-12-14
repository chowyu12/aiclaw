<script setup lang="ts">
import SettingsHeading from "./SettingsHeading.vue";
import { computed, nextTick, onMounted, onUnmounted, ref } from "vue";
import ComputerSettings from "./ComputerSettings.vue";
import type { BrowserBridgeView } from "../../shared/types";
import { actions, filterChoices, modelChoices, store } from "../store";
import { describeError } from "../errors";
import { locale, t } from "../i18n";
import { LOCALES } from "../../shared/i18n";
import {
  MODEL_ROLES,
  ROLE_HINTS,
  ROLE_LABELS,
  roleCandidates,
  type ModelRole,
} from "../model-roles";

const modelPickerOpen = ref(false);
const saving = ref(false);
const purgeConfirm = ref(false);

/**
 * 诊断信息：一段能直接复制给别人的文本。
 *
 * 出了研发范围之后，同事报「它不工作」而我们手上什么都没有——版本、平台、
 * 挂载状态、内核最近报了什么，每次都要一问一答。凭据在宿主侧已经抹过，
 * 见 main/diagnostics.ts 的 redact。
 */
const report = ref("");
const reportOpen = ref(false);
const copied = ref(false);
const networkBusy = ref(false);
const exporting = ref(false);
const exportStatus = ref("");
async function exportDiagnostics(): Promise<void> {
  if (exporting.value) return;
  exporting.value = true; exportStatus.value = "";
  try {
    const path = await window.aiclaw.diagnostics.export();
    if (path) exportStatus.value = t("已导出：{path}", { path });
  } catch (error) { exportStatus.value = describeError(error); }
  finally { exporting.value = false; }
}
async function diagnoseNetwork(): Promise<void> {
  if (networkBusy.value) return;
  networkBusy.value = true;
  reportOpen.value = true;
  try { report.value = await window.aiclaw.diagnostics.network(); }
  catch { report.value = t("网络诊断未完成，请确认内核已启动后重试。"); }
  finally { networkBusy.value = false; }
}

async function loadReport(): Promise<void> {
  reportOpen.value = !reportOpen.value;
  if (reportOpen.value) report.value = (await window.aiclaw.diagnostics.read()) as string;
}

async function copyReport(): Promise<void> {
  await navigator.clipboard.writeText(report.value);
  copied.value = true;
  setTimeout(() => (copied.value = false), 1500);
}

// ---------- 用我的浏览器（扩展） ----------

const bridge = ref<BrowserBridgeView | null>(null);
const tokenCopied = ref(false);
const extensionPathCopied = ref(false);
let extensionPathCopyTimer: ReturnType<typeof setTimeout> | undefined;
let stopBridge: (() => void) | null = null;

onMounted(async () => {
  stopBridge = window.aiclaw.on.browserBridge((view) => {
    bridge.value = view as BrowserBridgeView;
  });
  bridge.value = ((await window.aiclaw.browserBridge.status().catch(() => null)) as BrowserBridgeView | null);
});
onUnmounted(() => {
  stopBridge?.();
  clearTimeout(extensionPathCopyTimer);
});

/** Prefer the system default until the user explicitly chooses another supported browser. */
const selectedBrowserId = ref("");
const selectedBrowser = computed(() => {
  const browsers = bridge.value?.browsers ?? [];
  return browsers.find(browser => browser.id === selectedBrowserId.value) ?? browsers.find(browser => browser.isDefault) ?? browsers[0] ?? null;
});
const otherBrowsers = computed(() => (bridge.value?.browsers ?? []).filter(browser => browser.id !== selectedBrowser.value?.id));
const unsupportedDefault = computed(() => bridge.value?.defaultBrowserName && bridge.value.browsers.length > 0 && !bridge.value.browsers.some(browser => browser.isDefault));
const connecting = ref(false);

/**
 * 「连接我的浏览器」：切过去，扩展本来就装着的话它两三秒内自己连上来（或来配对），
 * 那就什么都不用开；没来就在默认浏览器里打开扩展页（上架后是商店页）。
 */
async function connectMyBrowser(): Promise<void> {
  connecting.value = true;
  try {
    await useBackend("extension");
    await new Promise((resolve) => setTimeout(resolve, 2500));
    if (bridge.value?.browser || bridge.value?.pairingCode) return;
    await openInBrowser(selectedBrowser.value?.id ?? "");
  } finally {
    connecting.value = false;
  }
}

async function useBackend(backend: "builtin" | "extension"): Promise<void> {
  await saveField({ browserBackend: backend });
  bridge.value = (await window.aiclaw.browserBridge.status()) as BrowserBridgeView;
}

async function copyToken(): Promise<void> {
  const token = store.config?.browserPairToken ?? "";
  if (!token) return;
  const ok = (await window.aiclaw.clipboard.write(token)) === true;
  tokenCopied.value = ok;
  if (ok) setTimeout(() => (tokenCopied.value = false), 1500);
}

async function repairToken(): Promise<void> {
  try {
    await window.aiclaw.browserBridge.repair();
    await actions.reloadConfig();
  } catch (error) {
    actions.showError(t("重新生成失败：{error}", { error: describeError(error) }));
  }
}

async function openInBrowser(browserId: string): Promise<void> {
  try {
    await window.aiclaw.browserBridge.openPage(browserId);
    selectedBrowserId.value = browserId;
  } catch (error) {
    actions.showError(t("打不开扩展页：{error}", { error: describeError(error) }));
  }
}

async function revealExtension(): Promise<void> {
  try {
    await window.aiclaw.browserBridge.reveal();
  } catch (error) {
    actions.showError(describeError(error));
  }
}

async function copyExtensionPath(): Promise<void> {
  const path = bridge.value?.extensionDir;
  if (!path) return;
  try {
    extensionPathCopied.value = (await window.aiclaw.clipboard.write(path)) === true;
    clearTimeout(extensionPathCopyTimer);
    extensionPathCopyTimer = setTimeout(() => (extensionPathCopied.value = false), 1500);
  } catch (error) {
    extensionPathCopied.value = false;
    actions.showError(t("复制失败：{error}", { error: describeError(error) }));
  }
}

async function saveField(patch: Record<string, unknown>): Promise<void> {
  saving.value = true;
  try {
    await actions.saveConfig(patch);
  } catch (error) {
    // 存不下去要说出来。不接住的话它只是一条未处理的 promise 拒绝，
    // 界面上看起来就是「点了没反应」——而那正是这一页最难排查的故障。
    actions.showError(t("保存失败：{error}", { error: describeError(error) }));
  } finally {
    saving.value = false;
  }
}

/**
 * 默认模型从各模型服务的清单里挑，不手打。
 *
 * 手打模型名是这一页最容易出错的一格：名字写错了要等到第一次对话报 404 才知道，
 * 而那时错误来自上游、看起来像服务坏了。清单在「模型服务」页维护。
 */
const allChoices = computed(() => modelChoices(store.providers));
/** 搜索关键词。一个服务能列出上百个模型，翻找不现实。 */
const modelSearch = ref("");
const choices = computed(() => filterChoices(allChoices.value, modelSearch.value));
const searchBox = ref<HTMLInputElement | null>(null);
const currentProvider = computed(() =>
  store.providers.find((item) => item.id === store.config?.providerId),
);

/**
 * 菜单往下还是往上弹。
 *
 * 菜单是绝对定位在按钮下面的，而配置页整页在滚动容器里：页面下半部的选择器
 * （多模态那四个）往下弹会被容器底边裁掉，用户看到的是半截列表。按钮离窗口
 * 底部不够放一份菜单、而上面够的时候，改成往上弹。
 */
const MENU_HEIGHT = 320;
const menuUp = ref(false);
function placeMenu(event: MouseEvent): void {
  const button = (event.currentTarget as HTMLElement | null)?.getBoundingClientRect();
  if (!button) return;
  const below = window.innerHeight - button.bottom;
  menuUp.value = below < MENU_HEIGHT && button.top > below;
}

function openModelPicker(event: MouseEvent): void {
  modelPickerOpen.value = !modelPickerOpen.value;
  if (!modelPickerOpen.value) return;
  placeMenu(event);
  if (store.providers.length === 0 && !store.providersLoading) {
    void actions.loadProviders();
  }
  void nextTick(() => searchBox.value?.select());
}

/**
 * 选默认模型。窗口跟着模型走。
 *
 * 换了模型窗口就不一样了，旧值不能沿用。清单项里有窗口（「模型服务」页按
 * models.dev 标过）就填上——那个数字要去翻文档，没人愿意手抄；没有就清零，
 * 内核退回「等上游报超窗再压缩」。
 */
async function pickModel(choice: { providerId: number; model: string; context: number }): Promise<void> {
  modelPickerOpen.value = false;
  await saveField({
    providerId: choice.providerId,
    model: choice.model,
    contextWindow: choice.context,
  });
}

/**
 * 角色模型：对话之外的四件事各自交给一个模型。
 *
 * 候选来自「模型服务」页勾过对应能力的模型——不在这里列出全部模型让用户猜
 * 哪个能看图：那等于把标记这件事推给每一次选择。
 */
/** 窗口按量级换单位：272000 写成 272K 才读得出大小。 */
function formatWindow(tokens: number): string {
  if (!tokens) return "";
  return tokens >= 1000
    ? t("{n}K 上下文", { n: Math.round(tokens / 1000) })
    : t("{n} 上下文", { n: tokens });
}

const candidates = computed(() =>
  Object.fromEntries(MODEL_ROLES.map((role) => [role, roleCandidates(store.providers, role)])) as
    Record<ModelRole, ReturnType<typeof roleCandidates>>,
);

/** 哪个角色的选择器开着；空串都收着。搜索词共用一个：同一时间只开一个。 */
const rolePickerOpen = ref<ModelRole | "">("");
const roleSearch = ref("");
const roleSearchBox = ref<HTMLInputElement[]>([]);

function openRolePicker(role: ModelRole, event: MouseEvent): void {
  rolePickerOpen.value = rolePickerOpen.value === role ? "" : role;
  roleSearch.value = "";
  if (!rolePickerOpen.value) return;
  placeMenu(event);
  void nextTick(() => roleSearchBox.value[0]?.focus());
}

/** 某个角色过滤后的候选。RoleCandidate 与 ModelChoice 同形，直接复用同一个过滤器。 */
function roleChoices(role: ModelRole) {
  return filterChoices(candidates.value[role], roleSearch.value);
}

/** 当前选中项的显示文字。 */
function rolePicked(role: ModelRole): { model: string; providerName: string } | null {
  const current = store.config?.roles?.[role];
  if (!current?.providerId || !current.model) return null;
  const provider = store.providers.find((item) => item.id === current.providerId);
  return { model: current.model, providerName: provider?.name ?? t("服务 {id}", { id: current.providerId }) };
}

/** `providerId/model`，给选择器当值用。空串表示没配。 */
function roleValue(role: ModelRole): string {
  const current = store.config?.roles?.[role];
  return current?.providerId && current.model ? `${current.providerId}/${current.model}` : "";
}

async function pickRole(role: ModelRole, value: string): Promise<void> {
  rolePickerOpen.value = "";
  const [providerId, ...rest] = value.split("/");
  const next = {
    ...(store.config?.roles ?? {}),
    [role]: value
      ? { providerId: Number(providerId), model: rest.join("/") }
      : { providerId: 0, model: "" },
  };
  await saveField({ roles: next });
}

async function purge(): Promise<void> {
  await window.aiclaw.data.purgeAll();
  purgeConfirm.value = false;
  await actions.bootstrap();
}
</script>

<template>
  <!-- config 为 null 只会是 bootstrap 失败。别留白屏——白屏没有任何线索。 -->
  <div class="settings settings-screen" v-if="!store.config">
    <SettingsHeading icon="settings" :title="t('配置')" />
    <section>
      <h2>{{ t("配置未能加载") }}</h2>
      <p class="note warn">
        {{ t("本地配置没读出来，页面暂时不能用。具体原因见页面顶部的错误条；没有错误条的话，重新执行") }}
        <code>make build</code> {{ t("再启动。") }}
      </p>
      <button @click="actions.bootstrap()">{{ t("重试") }}</button>
    </section>
  </div>

  <div class="settings settings-screen" v-else>
    <SettingsHeading icon="settings" :title="t('配置')" />
    <!-- 语言放在最上面：看不懂界面的人第一眼就得找得到它，所以选项用各自的语言写。 -->
    <section class="language-settings">
      <header>
        <!-- 中文界面下带上英文：切错了语言的人也认得出这一节。 -->
        <h2>{{ locale === "en" ? "Language" : "语言 · Language" }}</h2>
        <p class="sub">{{ t("界面语言。切换后立即生效。") }}</p>
      </header>
      <select
        :aria-label="t('语言')"
        :value="store.config.language"
        @change="saveField({ language: ($event.target as HTMLSelectElement).value })"
      >
        <option v-for="item in LOCALES" :key="item.id" :value="item.id">{{ item.label }}</option>
      </select>
    </section>

    <section class="model-settings">
      <header>
        <h2>{{ t("模型") }}</h2>
        <p class="sub">{{ t("设置新会话的默认值。已有会话可单独切换模型。") }}</p>
      </header>

      <p v-if="allChoices.length === 0 && !store.providersLoading" class="note warn">
        {{ t("还没有能用的模型服务。到「模型服务」页添加一个端点、填上 Key、写上模型名，回来再选。") }}
        <button class="link" @click="actions.setView('providers')">{{ t("去添加") }}</button>
      </p>

      <!-- 不用 <label> 包这个选择器。label 会把落在它里面非交互元素上的点击转发给
           第一个可标注的后代——也就是那个 field-button：点遮罩想关掉，转发一次
           又把它打开了，看起来就是「选了关不掉、整页点不动」。 -->
      <div class="field">
        <span class="field-label">{{ t("默认模型") }}</span>
        <div class="picker">
          <button class="field-button" @click="openModelPicker($event)">
            <span v-if="store.config.model" class="picked-name">
              {{ store.config.model }}
              <em v-if="currentProvider"> · {{ currentProvider.name }}</em>
            </span>
            <span v-else class="placeholder">{{ t("从已配置的模型服务里选一个") }}</span>
            <span class="chev">⌄</span>
          </button>

          <div v-if="modelPickerOpen" class="backdrop" @click="modelPickerOpen = false" />
          <div v-if="modelPickerOpen" class="menu" :class="{ up: menuUp }">
            <div class="menu-head">
              <span>{{ t("模型") }}<em v-if="modelSearch"> {{ choices.length }} / {{ allChoices.length }}</em></span>
              <button class="link" @click="actions.loadProviders()">{{ t("刷新") }}</button>
            </div>
            <input
              ref="searchBox"
              v-model="modelSearch"
              class="menu-search"
              :placeholder="t(`搜索模型或服务名`)"
              @keydown.enter="choices[0] && pickModel(choices[0])"
              @keydown.esc="modelPickerOpen = false"
            />
            <p v-if="store.providersLoading" class="menu-note">{{ t("正在读取…") }}</p>
            <p v-else-if="store.providersError" class="menu-note warn">{{ store.providersError }}</p>
            <p v-else-if="allChoices.length === 0" class="menu-note">{{ t("没有能用的模型。") }}</p>
            <p v-else-if="choices.length === 0" class="menu-note">{{ t("没有匹配「{keyword}」的模型。", { keyword: modelSearch }) }}</p>
            <button
              v-for="choice in choices"
              :key="`${choice.providerId}/${choice.model}`"
              class="menu-item"
              :class="{ picked: choice.providerId === store.config.providerId && choice.model === store.config.model }"
              @click="pickModel(choice)"
            >
              <span class="menu-name">{{ choice.model }}</span>
              <span class="menu-note">
                {{ choice.providerName }}<template v-if="choice.context"> · {{ formatWindow(choice.context) }}</template>
              </span>
            </button>
          </div>
        </div>
      </div>

      <label class="field">
        <span>{{ t("推理摘要") }}</span>
        <select
          :value="store.config.reasoningSummary ?? 'none'"
          @change="saveField({ reasoningSummary: ($event.target as HTMLSelectElement).value })"
        >
          <option value="none">{{ t("不请求摘要") }}</option>
          <option value="auto">{{ t("自动摘要") }}</option>
          <option value="concise">{{ t("简短摘要") }}</option>
          <option value="detailed">{{ t("详细摘要") }}</option>
        </select>
        <small class="note">{{ t("适用于支持推理摘要的 Responses 模型，改动在新会话生效。") }}</small>
      </label>
      <div class="pair">
        <label>
          <span>{{ t("推理档位") }}</span>
          <select
            :value="store.config.reasoningEffort"
            @change="saveField({ reasoningEffort: ($event.target as HTMLSelectElement).value })"
          >
            <option value="low">low</option>
            <option value="medium">medium</option>
            <option value="high">high</option>
          </select>
        </label>
        <label>
          <span>{{ t("上下文窗口") }}</span>
          <input
            type="number"
            min="0"
            step="1000"
            :placeholder="t(`选模型时自动填`)"
            :value="store.config.contextWindow || ''"
            @change="
              saveField({ contextWindow: Number(($event.target as HTMLInputElement).value) || 0 })
            "
          />
        </label>
      </div>
      <p class="note">
        {{ t("选择模型时会自动填入已知的窗口大小，用于提前压缩历史。") }}
      </p>
    </section>

    <section class="role-settings">
      <header>
        <h2>{{ t("多模态") }}</h2>
        <p class="sub">
          {{ t("按用途选择模型。可选项来自「模型服务」中已标记的能力。") }}
        </p>
      </header>

      <!-- 与默认模型同一套可搜索的选择器：一个服务标了几十个能看图的模型，
           原生 select 翻不动，也没法搜。 -->
      <div v-for="role in MODEL_ROLES" :key="role" class="field">
        <span class="field-label">{{ ROLE_LABELS[role] }}</span>
        <div class="picker">
          <button
            class="field-button"
            :disabled="candidates[role].length === 0"
            @click="openRolePicker(role, $event)"
          >
            <span v-if="rolePicked(role)" class="picked-name">
              {{ rolePicked(role)!.model }}<em> · {{ rolePicked(role)!.providerName }}</em>
            </span>
            <span v-else class="placeholder">
              {{ candidates[role].length === 0 ? t("没有标记为「{role}」的模型", { role: ROLE_LABELS[role] }) : t("不使用") }}
            </span>
            <span class="chev">⌄</span>
          </button>

          <div v-if="rolePickerOpen === role" class="backdrop" @click="rolePickerOpen = ''" />
          <div v-if="rolePickerOpen === role" class="menu" :class="{ up: menuUp }">
            <div class="menu-head">
              <span>
                {{ ROLE_LABELS[role] }}
                <em v-if="roleSearch"> {{ roleChoices(role).length }} / {{ candidates[role].length }}</em>
              </span>
            </div>
            <input
              ref="roleSearchBox"
              v-model="roleSearch"
              class="menu-search"
              :placeholder="t(`搜索模型或服务名`)"
              @keydown.enter="roleChoices(role)[0] && pickRole(role, `${roleChoices(role)[0]!.providerId}/${roleChoices(role)[0]!.model}`)"
              @keydown.esc="rolePickerOpen = ''"
            />
            <button class="menu-item" :class="{ picked: !roleValue(role) }" @click="pickRole(role, '')">
              <span class="menu-name">{{ t("不使用") }}</span>
            </button>
            <p v-if="roleChoices(role).length === 0" class="menu-note">{{ t("没有匹配「{keyword}」的模型。", { keyword: roleSearch }) }}</p>
            <button
              v-for="item in roleChoices(role)"
              :key="`${item.providerId}/${item.model}`"
              class="menu-item"
              :class="{ picked: roleValue(role) === `${item.providerId}/${item.model}` }"
              @click="pickRole(role, `${item.providerId}/${item.model}`)"
            >
              <span class="menu-name">{{ item.model }}</span>
              <span class="menu-note">
                {{ item.providerName }}<template v-if="item.context"> · {{ formatWindow(item.context) }}</template>
              </span>
            </button>
          </div>
        </div>
        <span class="hint">{{ ROLE_HINTS[role] }}</span>
      </div>

      <p class="note">
        {{ t("听写、朗读和生图在选定模型后可用。") }}
      </p>
    </section>

    <section>
      <header>
        <h2>{{ t("执行") }}</h2>
        <p class="sub">{{ t("Agent 在这台电脑上能碰什么、动手前问不问你。") }}</p>
      </header>
      <p class="note">
        {{ t("工作区是") }}<strong>{{ t("按会话") }}</strong>{{ t("设的，不在这里——在对话页顶部那个「工作区」上点一下就能改，也可以不设。") }}
        {{ t("它决定相对路径按哪儿解析、写哪里不用问你。") }}
      </p>
      <p class="note warn">
        {{ t("本版本没有沙箱：Agent 的命令直接在你的电脑上执行。") }}
        {{ t("危险命令（如") }} <code>rm -rf /</code>{{ t("）硬拒绝；默认档位独立检查命令和外部工具，文件工具读写工作区内外文件不审批；严格档位逐次确认，全部放行不弹操作确认。") }}
        {{ t("读文件不限于工作区，但涉及凭据的目录（") }}<code>~/.ssh</code> {{ t("这些）一律拒绝。") }}
      </p>
      <label>
        <span>{{ t("审批档位") }}</span>
        <select
          :value="store.config.profile"
          @change="saveField({ profile: ($event.target as HTMLSelectElement).value })"
        >
          <option v-for="p in store.profiles" :key="p.id" :value="p.id">
            {{ p.label }}
          </option>
        </select>
      </label>
      <p class="note">
        {{ store.profiles.find((p) => p.id === store.config?.profile)?.description }}
      </p>

      <label class="switch">
        <input
          type="checkbox" role="switch" class="settings-switch"
          :checked="store.config.sandboxCommands"
          @change="
            saveField({ sandboxCommands: ($event.target as HTMLInputElement).checked })
          "
        />
        <span>{{ t("命令沙箱（macOS）") }}</span>
      </label>
      <p class="note">
        {{ t("启用后，常驻 Shell 和自动放行的命令只能写入工作区、已授权目录和临时或缓存目录。凭据目录受保护。") }}
        {{ t("单独确认的一次性命令会直接执行。更改此设置会关闭现有的常驻 Shell。") }}
      </p>

      <label class="switch">
        <input
          type="checkbox" role="switch" class="settings-switch"
          :checked="store.config.codeMode"
          @change="saveField({ codeMode: ($event.target as HTMLInputElement).checked })"
        />
        <span>{{ t("代码模式：工具收进一个") }} <code>exec</code>{{ t("，模型写 JavaScript 调用") }}</span>
      </label>
      <p class="note">
        <strong>{{ t("工具多才划算") }}</strong>{{ t("：只有内置那几个工具时基本打平（exec 的说明本身有固定开销），而 161 个接口的定义原本约 110KB，收进去之后是 7KB 左右，而这部分") }}<strong>{{ t("每次请求都要重发、且不参与上下文压缩") }}</strong>{{ t("。") }}
        {{ t("更大的收益是十几次查询可以写成一段循环，中间结果不再进上下文。") }}
        {{ t("代价是模型得会写对代码——小模型在这上面更吃力，换模型之后值得再试一次。") }}
        {{ t("脚本里的每次工具调用") }}<strong>{{ t("照常走审批") }}</strong>{{ t("，也照常受沙箱限制。") }}
        {{ t("开了之后，对话页顶部「工具」菜单里会显示实际省了多少。") }}
        {{ t("改动下一个会话生效。") }}
      </p>
      <label class="switch">
        <input
          type="checkbox" role="switch" class="settings-switch"
          :checked="store.config.browser"
          @change="saveField({ browser: ($event.target as HTMLInputElement).checked })"
        />
        <span>{{ t("浏览器：模型按元素编号打开网页、点、填、读（开启后可以选用你自己的 Chrome / Edge）") }}</span>
      </label>
      <div v-if="store.config.browser && bridge?.extensionManualSetup" class="field backend">
        <template v-if="store.config.browserBackend === 'extension'">
          <p class="guide-lead">{{ t("连接后，AIClaw 可以打开网页、填写表单和截图。使用 Chrome／Edge 中已有的标签页需要按当前审批策略确认。") }}</p>
          <p v-if="bridge.browser" class="bridge-status ok"><span class="dot" />{{ t("已连接 {browser}", { browser: bridge.browser }) }}</p>
          <p v-if="bridge.error" class="bridge-status bad"><span class="dot" />{{ bridge.error }}</p>
          <div v-if="bridge.pairingCode" class="pairing">
            <span class="pair-code">{{ bridge.pairingCode }}</span>
            <span>{{ t("请在浏览器配对页核对代码后点「允许」。") }}</span>
          </div>
          <div v-if="bridge.extensionDir" class="extension-folder">
            <strong>{{ t("扩展目录") }}</strong>
            <code class="path">{{ bridge.extensionDir }}</code>
            <p>{{ t("在 Chrome／Edge 的扩展管理页打开开发者模式，选择「加载已解压的扩展程序」，再选择此目录。") }}</p>
            <div class="row links">
              <button class="link" @click="copyExtensionPath">{{ extensionPathCopied ? t("已复制") : t("复制目录路径") }}</button>
              <button class="link" @click="revealExtension">{{ t("打开扩展目录") }}</button>
              <button v-for="item in bridge.browsers" :key="item.id" class="link" @click="openInBrowser(item.id)">
                {{ t("在 {name} 中打开扩展页", { name: item.name }) }}
              </button>
            </div>
          </div>
          <div class="row links">
            <button class="link" :disabled="!store.config.browserPairToken" @click="copyToken">{{ tokenCopied ? t("已复制") : t("复制配对码") }}</button>
            <button class="link" @click="repairToken">{{ t("重新生成") }}</button>
            <button class="link" @click="useBackend('builtin')">{{ t("改回 AIClaw 自带窗口") }}</button>
          </div>
        </template>
        <template v-else>
          <p class="guide-lead">{{ t("网页在独立窗口打开。切换到关闭后会关闭这些窗口。") }}</p>
          <button class="link" @click="useBackend('extension')">{{ t("连接我的浏览器") }}</button>
        </template>
      </div>
      <div v-else-if="store.config.browser" class="field backend">
        <p v-if="!bridge?.browser && unsupportedDefault" class="note browser-default-note">{{ t("系统默认浏览器 {name} 暂不支持扩展连接，请选择已支持的浏览器。", { name: bridge?.defaultBrowserName ?? '' }) }}</p>
        <p v-else-if="!bridge?.browser && selectedBrowser?.isDefault" class="note browser-default-note">{{ t("已选择系统默认浏览器：{name}。", { name: selectedBrowser.name }) }}</p>
        <!-- 已连上：一行状态，外加改回去的入口。 -->
        <template v-if="store.config.browserBackend === 'extension' && bridge?.browser">
          <p class="bridge-status ok">
            <span class="dot" />{{ t("在你的 {browser} 里操作：后台标签页、用你已有的登录、不抢鼠标", { browser: bridge.browser }) }}
          </p>
          <div class="row links">
            <button class="link" @click="useBackend('builtin')">{{ t("改回 AIClaw 自带窗口") }}</button>
          </div>
        </template>

        <!-- 自带窗口：一个按钮切过去。 -->
        <template v-else-if="store.config.browserBackend !== 'extension'">
          <p class="guide-lead">
            {{ t("现在用 AIClaw 自带的浏览器窗口（独立的登录，窗口可见）。也可以让它在你自己的浏览器里、用你已有的登录、在后台标签页里操作：") }}
          </p>
          <div class="row">
            <button class="primary" :disabled="connecting" @click="connectMyBrowser()">
              {{
                connecting
                  ? t("正在打开…")
                  : selectedBrowser
                    ? t("连接我的浏览器（{name}）", { name: selectedBrowser.name })
                    : t("连接我的浏览器")
              }}
            </button>
          </div>
        </template>

        <!-- 连接中：按步骤打勾。 -->
        <template v-else>
          <ol class="progress">
            <li :class="bridge?.pairingCode ? 'done' : 'now'">{{ t("安装扩展") }}</li>
            <li :class="bridge?.pairingCode ? 'now' : ''">{{ t("在浏览器里确认配对") }}</li>
            <li>{{ t("连上") }}</li>
          </ol>

          <div v-if="bridge?.pairingCode" class="pairing">
            <span class="pair-code">{{ bridge.pairingCode }}</span>
            <span>{{ t("浏览器里弹出了配对页：核对代码一致，在") }}<strong>{{ t("浏览器里") }}</strong>{{ t("点「允许」。") }}</span>
          </div>
          <template v-else>
            <p v-if="selectedBrowser?.fromStore" class="guide-lead">
              {{ t("在打开的商店页点「获取」，装好后浏览器会自动弹出配对页。") }}
            </p>
            <p v-else-if="selectedBrowser" class="guide-lead">
              {{ t("在 {name} 的扩展页打开「开发者模式」，点「加载已解压的扩展程序」。", { name: selectedBrowser.name }) }}
              {{ t("在目录选择窗口按") }} <kbd>Cmd</kbd>+<kbd>Shift</kbd>+<kbd>G</kbd>
              {{ t("粘贴下方路径，按回车，再点「选择」。") }}
              {{ t("装好后浏览器会自动弹出配对页。") }}
            </p>
            <p v-else class="guide-lead">
              {{ t("没找到 Chrome / Edge。在浏览器的扩展页里打开「开发者模式」，「加载已解压的扩展程序」选这个目录：") }}
            </p>
            <div v-if="!selectedBrowser?.fromStore && bridge?.extensionDir" class="extension-folder">
              <strong>{{ t("扩展目录") }}</strong>
              <code class="path">{{ bridge.extensionDir }}</code>
              <div class="row links">
                <button class="link" aria-live="polite" @click="copyExtensionPath">
                  {{ extensionPathCopied ? t("已复制") : t("复制目录路径") }}
                </button>
                <button class="link" @click="revealExtension">{{ t("在访达中显示扩展目录") }}</button>
              </div>
            </div>
            <div v-if="selectedBrowser" class="row links">
              <button class="link" @click="openInBrowser(selectedBrowser.id)">{{ t("重新打开扩展页") }}</button>
              <button
                v-for="item in otherBrowsers"
                :key="item.id"
                class="link"
                @click="openInBrowser(item.id)"
              >
                {{ t("改用 {name}", { name: item.name }) }}
              </button>
            </div>
          </template>
          <p v-if="bridge?.error" class="bridge-status bad"><span class="dot" />{{ bridge.error }}</p>
          <div class="row links">
            <button class="link" @click="useBackend('builtin')">{{ t("取消，改回自带窗口") }}</button>
          </div>
        </template>

        <details v-if="store.config.browserBackend === 'extension'" class="manual">
          <summary>{{ t("它能做什么、怎么让它停下来") }}</summary>
          <p>
            {{ t("AIClaw 只在它自己开的后台标签页（「AIClaw」标签组）里操作，不切换你正在看的页面；要接管你已经打开的页面，它会先在 AIClaw 里请你确认。") }}
            {{ t("操作期间浏览器顶部会显示「正在调试此浏览器」，点「取消」就能让它立刻停手；空闲一分钟后提示条自己消失。") }}
          </p>
          <p>
            {{ t("配对页没弹出来？点浏览器工具栏上的 AIClaw 图标，把配对码粘进去：") }}
            <span class="row token">
              <button :disabled="!store.config.browserPairToken" @click="copyToken">
                {{ tokenCopied ? t("已复制") : t("复制配对码") }}
              </button>
              <button :disabled="!store.config.browserPairToken" @click="repairToken">{{ t("重新生成") }}</button>
            </span>
            {{ t("配对码等于这个浏览器的钥匙，别发给别人。") }}
          </p>
        </details>
      </div>
      <p class="note">
        {{ t("模型拿到的是页面上可交互元素的") }}<strong>{{ t("编号列表") }}</strong>{{ t("（链接、按钮、输入框），按编号操作，不靠屏幕坐标——比截图便宜、比坐标可靠。") }}
        {{ t("窗口是可见的，登录、验证码你随时能接手，登录态跨会话保留。") }}
        <strong>{{ t("打开网址会请你确认") }}</strong>{{ t("；页面里的点、填、滚不问，严格档位下每一步都问。") }}
        {{ t("网页内容一律当作不可信的外部资料交给模型。") }}
        {{ t("改动下一个会话生效。") }}
      </p>
      <p class="note">
        {{ t("桌面操作的插件开关在「插件」页，系统权限和运行状态可以在下方检查。") }}
        {{ t("需要操作浏览器之外的应用时用它；只是上网的话浏览器工具更省更准。") }}
      </p>

    </section>

    <ComputerSettings />

    <section>
      <header>
        <h2>{{ t("数据") }}</h2>
        <p class="sub">{{ t("会话与执行记录全部留在本机，不回写云端。") }}</p>
      </header>
      <p class="note">{{ t("模型服务那边只能看到发给它的请求。") }}</p>
      <label>
        <span>{{ t("会话保留天数") }}</span>
        <input
          type="number"
          min="0"
          :value="store.config.retentionDays"
          @change="saveField({ retentionDays: Number(($event.target as HTMLInputElement).value) })"
        />
      </label>
      <div v-if="!purgeConfirm">
        <button class="danger" @click="purgeConfirm = true">{{ t("清空全部本地数据") }}</button>
      </div>
      <div v-else class="row">
        <span class="note">{{ t("会话记录、凭据、配置将一并清除，无法恢复。") }}</span>
        <button class="ghost" @click="purgeConfirm = false">{{ t("取消") }}</button>
        <button class="danger" @click="purge()">{{ t("确认清空") }}</button>
      </div>
    </section>

    <section class="diagnostics-settings">
      <header>
        <h2>{{ t("诊断") }}</h2>
        <p class="sub">
          {{ t("版本、平台、挂载结果与内核最近的输出，拼成一段可以直接贴给别人的文本。") }}
          {{ t("凭据已经抹掉，只会显示「已配置 / 未配置」。") }}
        </p>
      </header>
      <label class="switch diagnostics-proxy">
        <input
          type="checkbox" role="switch" class="settings-switch"
          :checked="store.config.systemProxy"
          aria-labelledby="diagnostics-proxy-title"
          aria-describedby="diagnostics-proxy-note"
          @change="saveField({ systemProxy: ($event.target as HTMLInputElement).checked })"
        />
        <span class="diagnostics-proxy-copy">
          <strong id="diagnostics-proxy-title">{{ t("使用系统代理") }}</strong>
          <small id="diagnostics-proxy-note" class="sub">{{ t("重启本地运行时后生效") }}</small>
        </span>
      </label>
      <div class="diagnostics-actions">
        <button class="ghost" :disabled="networkBusy" @click="diagnoseNetwork()">{{ networkBusy ? t("诊断中…") : t("网络专项诊断") }}</button>
        <button class="ghost" :disabled="networkBusy" :aria-expanded="reportOpen" aria-controls="diagnostics-report" @click="loadReport()">
          {{ reportOpen ? t("收起") : t("查看诊断信息") }}
        </button>
        <button class="ghost" :disabled="exporting" @click="exportDiagnostics()">{{ exporting ? t("导出中…") : t("导出诊断 ZIP") }}</button>
      </div>
      <p class="sub">{{ t("网络诊断仅检查已配置模型服务的连接与模型列表，不发送生成请求，不显示凭据或响应正文。") }}</p>
      <p v-if="exportStatus" role="status" class="sub diagnostics-export-status">{{ exportStatus }}</p>
      <div v-show="reportOpen" id="diagnostics-report" class="diagnostics-report">
        <div class="diagnostics-report-actions">
          <button class="ghost" @click="copyReport()">{{ copied ? t("已复制") : t("复制") }}</button>
        </div>
        <pre class="report">{{ report }}</pre>
      </div>
    </section>

    <p class="saving" v-if="saving">{{ t("保存中…") }}</p>
  </div>
</template>

<style scoped>
.diagnostics-settings .diagnostics-proxy {
  align-items: flex-start;
  gap: 10px;
  padding: 10px 12px;
  border-radius: var(--r-md);
  background: var(--surface-2);
}

.diagnostics-settings .diagnostics-proxy input {
  margin-top: 2px;
}

.diagnostics-proxy-copy {
  display: grid;
  gap: 2px;
  min-width: 0;
}

.diagnostics-proxy-copy strong { font-weight: 600; }

.diagnostics-actions {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
}

.diagnostics-actions button { max-width: 100%; }
.diagnostics-export-status { overflow-wrap: anywhere; }
.diagnostics-report-actions { display: flex; justify-content: flex-end; margin-bottom: 8px; }

.report {
  max-height: 320px;
  margin: 0;
  padding: 12px 14px;
  overflow: auto;
  border: 1px solid var(--rule);
  border-radius: var(--r-md);
  background: var(--surface-2);
  color: var(--ink-2);
  font-family: var(--mono);
  font-size: 11px;
  line-height: 1.6;
  white-space: pre-wrap;
  word-break: break-all;
}

.settings {
  container:settings-form / inline-size;
}

/* 每段一张卡片。原来是几条横线分隔的长表单，扫下来分不出哪几项是一组的。 */
section {
  display: flex;
  flex-direction: column;
  gap: 14px;
  margin: 0 auto 12px;
  padding: 20px 22px;
  border: 1px solid var(--rule);
  border-radius: var(--r-lg);
  background: var(--surface);
  box-shadow: var(--shadow-1);
}

.language-settings { flex-direction:row; align-items:center; justify-content:space-between; flex-wrap:wrap; gap:10px 20px; }
.language-settings select { width: min(100%, 220px); }
.model-settings, .role-settings { display:grid; grid-template-columns:minmax(0, 1fr); align-items:start; gap:16px 20px; }
.model-settings > header, .role-settings > header, .model-settings > .note, .role-settings > .note { grid-column:1 / -1; }
.role-settings > .note { border-top:1px solid var(--rule); padding-top:10px; }
@container settings-form (min-width: 600px) {
  .role-settings { grid-template-columns:repeat(2, minmax(0, 1fr)); }
}
@container settings-form (min-width: 740px) {
  .model-settings { grid-template-columns:minmax(0, 1.1fr) minmax(0, 1fr); }
}
@container settings-form (max-width: 440px) {
  section { padding:16px; }
  .language-settings { align-items:stretch; flex-direction:column; }
  .language-settings select { width:100%; }
  .model-settings .pair { grid-template-columns:minmax(0, 1fr); }
}

header {
  display: flex;
  flex-direction: column;
  gap: 3px;
}

h2 {
  margin: 0;
  font-size: 14px;
  font-weight: 650;
  letter-spacing: 0.01em;
}

.sub {
  margin: 0;
  color: var(--muted);
  font-size: 12px;
  line-height: 1.6;
}

label {
  display: flex;
  flex-direction: column;
  gap: 6px;
  font-size: 13px;
}

/* 与 label 同一套外观，但不是 label——见模板里的说明。 */
.field {
  display: flex;
  flex-direction: column;
  gap: 6px;
  font-size: 13px;
}

.field-label,
label > span:first-child {
  color: var(--ink-2);
  font-size: 12px;
  font-weight: 500;
  display: flex;
  align-items: center;
  gap: 8px;
}

.hint {
  color: var(--muted);
  font-size: 11.5px;
  line-height: 1.55;
}

.switch {
  flex-direction: row;
  align-items: center;
  gap: 8px;
  cursor: pointer;
}

.switch > span {
  color: var(--ink);
  font-size: 13px;
}

/* 两个短字段并排，省掉一半纵向滚动。 */
.pair {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 14px;
}

label em {
  font-style: normal;
  font-family: var(--mono);
  font-size: 10px;
  color: var(--ok);
  background: var(--ok-soft);
  border-radius: var(--r-full);
  padding: 1px 7px;
}

.row {
  display: flex;
  align-items: center;
  gap: 10px;
}

/* 按钮不跟着挤：不加这两条，「选择…」会被压成两行竖排。 */
.row button {
  flex: 0 0 auto;
  white-space: nowrap;
}

.backend {
  padding: 10px 12px;
  border: 1px solid var(--rule);
  border-radius: var(--r-md);
  gap: 8px;
}

.bridge-status {
  display: flex;
  align-items: center;
  gap: 7px;
  margin: 2px 0 0;
  font-size: 12px;
  color: var(--muted);
}

.bridge-status .dot {
  width: 7px;
  height: 7px;
  border-radius: 50%;
  background: var(--muted);
  flex: 0 0 auto;
}

.bridge-status.ok {
  color: var(--ok);
}

.bridge-status.ok .dot {
  background: var(--ok);
}

.bridge-status.bad {
  color: var(--danger);
}

.bridge-status.bad .dot {
  background: var(--danger);
}

.progress {
  display: flex;
  gap: 18px;
  margin: 0;
  padding: 0;
  list-style: none;
  counter-reset: step;
  font-size: 12.5px;
  color: var(--muted);
}

.progress li {
  display: flex;
  align-items: center;
  gap: 6px;
  counter-increment: step;
}

.progress li::before {
  content: counter(step);
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 18px;
  height: 18px;
  border: 1px solid var(--rule-strong);
  border-radius: 50%;
  font-size: 10.5px;
}

.progress li.now {
  color: var(--ink);
  font-weight: 600;
}

.progress li.now::before {
  border-color: var(--ok);
  color: var(--ok);
}

.progress li.done {
  color: var(--ok);
}

.progress li.done::before {
  content: "✓";
  border-color: var(--ok);
  background: var(--ok);
  color: #fff;
}

.links {
  flex-wrap: wrap;
  gap: 14px;
}

button.primary {
  padding: 6px 16px;
  border: 1px solid var(--ok);
  border-radius: var(--r-md);
  background: var(--ok);
  color: #fff;
  font-size: 12.5px;
  cursor: pointer;
}

button.primary:disabled {
  opacity: 0.6;
  cursor: default;
}

.pairing {
  display: flex;
  align-items: center;
  gap: 12px;
  padding: 10px 12px;
  border-radius: var(--r-md);
  background: var(--ok-soft);
  color: var(--ink);
  font-size: 12.5px;
  line-height: 1.6;
}

.pair-code {
  flex: 0 0 auto;
  font-family: var(--mono);
  font-size: 22px;
  font-weight: 650;
  letter-spacing: 4px;
  color: var(--ok);
}

.guide-lead {
  margin: 0;
  font-size: 12px;
  color: var(--ink-2);
}

.open-buttons {
  flex-wrap: wrap;
}

.manual {
  font-size: 12px;
  color: var(--muted);
}

.manual summary {
  cursor: pointer;
}

.manual p {
  margin: 6px 0 0;
  line-height: 1.8;
}

kbd {
  padding: 0 4px;
  border: 1px solid var(--rule-strong);
  border-radius: 3px;
  font-family: var(--mono);
  font-size: 11px;
}

.steps {
  margin: 0;
  padding-left: 18px;
  font-size: 12px;
  line-height: 1.8;
  color: var(--ink-2);
}

.extension-folder {
  display: grid;
  gap: 6px;
  padding: 8px 10px;
  border: 1px solid var(--rule);
  border-radius: var(--r-md);
  color: var(--ink-2);
  font-size: 12px;
  min-width: 0;
}

.extension-folder .path {
  overflow-wrap: anywhere;
  user-select: text;
}

.token {
  display: inline-flex;
  margin-left: 4px;
}

.steps button {
  font-size: 11.5px;
  padding: 2px 8px;
}

.link {
  border: none;
  background: none;
  padding: 0;
  color: var(--accent, var(--ok));
  cursor: pointer;
  text-decoration: underline;
}

.note {
  font-size: 12px;
  color: var(--muted);
  line-height: 1.7;
  margin: 0;
}

.note.warn {
  color: var(--danger);
  background: var(--danger-soft);
  padding: 10px 13px;
  border-radius: var(--r-md);
}

.saving {
  position: sticky;
  bottom: 0;
  text-align: center;
  font-size: 12px;
  color: var(--muted);
}

/* ---------- 高级 ---------- */

/* ---------- 模型选择器 ---------- */

.picker {
  position: relative;
}

.field-button {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  width: 100%;
  padding: 7px 10px;
  border: 1px solid var(--rule-strong);
  border-radius: var(--r-sm);
  background: var(--surface);
  color: inherit;
  font-size: 13px;
  text-align: left;
  cursor: pointer;
}

.field-button:hover {
  border-color: var(--muted);
}

.picked-name, .field-button .placeholder { overflow:hidden; text-overflow:ellipsis; white-space:nowrap; }
.picked-name {
  font-family: var(--mono);
  font-size: 12.5px;
}

.picked-name em {
  color: var(--muted);
  font-style: normal;
  font-family: inherit;
}

.placeholder {
  color: var(--muted);
}

.chev {
  color: var(--muted);
  font-size: 12px;
}

.backdrop {
  position: fixed;
  inset: 0;
  z-index: 10;
}

.menu {
  position: absolute;
  top: calc(100% + 4px);
  left: 0;
  right: 0;
  z-index: 20;
  display: flex;
  flex-direction: column;
  max-height: 300px;
  overflow-y: auto;
  padding: 4px;
  border: 1px solid var(--rule);
  border-radius: var(--r-md);
  background: var(--surface);
  box-shadow: var(--shadow-3);
}
.menu.up {
  top: auto;
  bottom: calc(100% + 4px);
}

.menu-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  padding: 6px 9px 4px;
  color: var(--muted);
  font-size: 11px;
}

.menu-head em {
  font-style: normal;
}

/* 搜索框不跟着列表滚：菜单里一滚就找不到输入框在哪儿了。 */
.menu-search {
  position: sticky;
  top: 0;
  z-index: 1;
  width: calc(100% - 8px);
  margin: 0 4px 4px;
  padding: 5px 8px;
  border: 1px solid var(--rule);
  border-radius: var(--r-sm);
  background: var(--surface);
  color: inherit;
  font-size: 12.5px;
}

.link {
  border: none;
  background: none;
  color: var(--accent);
  font-size: 11px;
  cursor: pointer;
  padding: 0;
}

.menu-item {
  display: flex;
  flex-direction: column;
  gap: 1px;
  padding: 7px 9px;
  border: none;
  border-radius: var(--r-sm);
  background: none;
  text-align: left;
  color: inherit;
  cursor: pointer;
}

.menu-item:hover {
  background: var(--hover);
}

.menu-item.picked {
  background: var(--active);
}

.menu-name {
  overflow-wrap: anywhere;
  font-family: var(--mono);
  font-size: 12.5px;
}

.menu-note {
  color: var(--muted);
  font-size: 11px;
  line-height: 1.5;
  margin: 0;
  padding: 0 9px;
}

.menu-item .menu-note {
  padding: 0;
}

.menu-note.warn {
  color: var(--danger);
}
</style>
