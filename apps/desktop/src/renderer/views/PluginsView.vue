<script setup lang="ts">
import SettingsIcon from "./SettingsIcon.vue";
import SettingsHeading from "./SettingsHeading.vue";
import { computed, onMounted, onUnmounted, reactive, ref } from "vue";
import { actions, modelChoices, pluginConfigKey, store } from "../store";
import { describeError } from "../errors";
import { t } from "../i18n";

/**
 * 插件页：随应用分发的几个（computer use、邮件、微信、企业微信）加用户从目录装的。
 *
 * 一张卡片一个插件，收起时只看名字、来源、贡献了什么、开没开；点开是
 * 权限清单、配置项、以及通道插件特有的两块——连接状态与「谁在找它」（外部
 * 会话的授权）。**启用即授权**：启用那一步把声明的权限一次交出去。缺必填配置时
 * 点「启用」不直接去撞内核的拒绝，而是展开卡片、把要填的摆出来，填好了再启用。
 *
 * 秘密只进不出：Key 类配置项存完只回「已配置」。微信不用手填——扫码登录后
 * 凭据由内核直接写进配置。
 */

type PluginRow = (typeof store.plugins)[number];
type BindingRow = (typeof store.bindings)[number];
type ConnectionRow = PluginRow["connections"][number];

const props = defineProps<{ connectionsOnly?: boolean }>();
const visiblePlugins = computed(() => store.plugins.filter(plugin => isChannel(plugin) === Boolean(props.connectionsOnly)));
const CHANNEL_MARKS: Record<string, string> = {
  "aiclaw.telegram": "TG",
  "aiclaw.wecom": "企",
  "aiclaw.wechat": "微",
  "aiclaw.dingtalk": "钉",
  "aiclaw.feishu": "飞",
};
const CONNECTION_GUIDES: Record<string, { url: string; hint: string }> = {
  "aiclaw.feishu": { url: "https://open.feishu.cn/document/ukTMukTMukTM/uYDNxYjL2QTM24iN0EjN/event-subscription-configure-", hint: "启用自建应用的机器人能力，选择长连接并订阅 im.message.receive_v1。" },
  "aiclaw.dingtalk": { url: "https://opensource.dingtalk.com/developerpedia/docs/learn/stream/overview", hint: "启用应用的机器人能力，将消息接收模式设为 Stream。" },
  "aiclaw.telegram": { url: "https://core.telegram.org/bots/tutorial", hint: "用 BotFather 创建机器人并获取 Token。此连接使用长轮询，机器人需停用已有的 Webhook。" },
};

function connectionGuide(plugin: PluginRow) {
  return CONNECTION_GUIDES[plugin.pluginId ?? ""];
}

/** 权限名给人看的说法。表在内核那边（internal/skills 的常量），这里只做翻译。 */
const PERMISSION_LABELS: Record<string, () => string> = {
  "computer.elements": () => t("点击和填写指定窗口的元素"),
  "computer.listWindows": () => t("读取桌面应用窗口列表"),
  "computer.captureWindow": () => t("截取指定窗口"),
  "computer.observe": () => t("读取窗口列表、窗口内容和系统权限状态"),
  "computer.control": () => t("操作屏幕（截屏、鼠标、键盘）"),
  "filesystem.read": () => t("读文件"),
  "filesystem.write": () => t("写文件"),
  "network.access": () => t("访问网络"),
  "channel.receive": () => t("接收外部消息"),
  "channel.send": () => t("向外部发消息"),
  "secrets.read": () => t("读取自己的秘密配置"),
  "shell.exec": () => t("执行命令"),
};

/**
 * 内置插件的名字、说明与配置项说明来自内核里的 plugin.json，是中文写的。
 * 这几条在词典里有英文，就按当前语言换掉；清单改了、词典没跟上时原样显示中文。
 * 用户自己装的插件不动——那是人家写的文字。
 */
function manifestText(plugin: PluginRow, text: string | undefined): string {
  if (!text) return "";
  return plugin.source === "builtin" ? t(text) : text;
}

const expanded = ref("");
const saving = ref(false);
/** 配置项的输入草稿，按「插件/键」存。存完清空，不让秘密留在 DOM 里。 */
const drafts = reactive<Record<string, string>>({});
/** 授权表单的草稿，按外部会话的键存。 */
const authDrafts = reactive<Record<string, { choice: string; policy: "never" | "bypass" }>>({});

// 微信扫码登录。二维码从中继来，几十秒后过期；确认之后凭据由内核写进配置。
// connectionId 空着是「添加一个微信号」，给了是给那个连接重新登录。
const wechatQR = ref<{ uuid: string; connectionId: string; token: string; image: string } | null>(null);
const wechatStatus = ref("");
/** 正在改名的连接与草稿。 */
const renaming = reactive<Record<string, string>>({});
/** 展开了凭据表单的连接（企微机器人刚加上时自动展开）。 */
const editing = reactive<Record<string, boolean>>({});
let pollTimer: ReturnType<typeof setTimeout> | undefined;
let wechatLoginGeneration = 0;
let channelTimer: ReturnType<typeof setInterval> | undefined;

// ---------- 邮件插件 ----------
//
// 邮箱的配置项有八个，大半不用填（服务器按邮箱域名自动识别），按原始键名一行行摆
// 出来太吓人：这里给它一张专门的表单，地址与授权码在前，其余收进「高级」。

const EMAIL_FIELDS: { key: string; label: () => string; placeholder: () => string; advanced?: boolean }[] = [
  { key: "address", label: () => t("邮箱地址"), placeholder: () => "name@qq.com" },
  { key: "password", label: () => t("授权码"), placeholder: () => t("不是登录密码") },
  { key: "name", label: () => t("发件人名字"), placeholder: () => t("留空只显示地址") },
  { key: "username", label: () => t("登录名"), placeholder: () => t("留空用邮箱地址"), advanced: true },
  { key: "imap_host", label: () => t("收信服务器（IMAP）"), placeholder: () => t("留空自动识别"), advanced: true },
  { key: "imap_port", label: () => t("收信端口"), placeholder: () => "993", advanced: true },
  { key: "smtp_host", label: () => t("发信服务器（SMTP）"), placeholder: () => t("留空自动识别"), advanced: true },
  { key: "smtp_port", label: () => t("发信端口"), placeholder: () => t("465（587 走 STARTTLS）"), advanced: true },
];
/** 邮件表单的草稿：打开卡片时从已存的配置填进来，秘密项除外。 */
const emailDrafts = reactive<Record<string, string>>({});
const emailResult = ref<{ ok: boolean; text: string } | null>(null);
const emailBusy = ref(false);

function isEmail(plugin: PluginRow): boolean {
  return plugin.pluginId === "aiclaw.email";
}

function isComputerUse(plugin: PluginRow): boolean {
  return plugin.pluginId === "aiclaw.computer-use";
}

async function openEmailForm(plugin: PluginRow): Promise<void> {
  await actions.loadPluginConfig(plugin.uuid);
  for (const field of configOf(plugin)) emailDrafts[field.key] = field.secret ? "" : field.value ?? "";
  emailResult.value = null;
}

function emailField(plugin: PluginRow, key: string) {
  return configOf(plugin).find((field) => field.key === key);
}

/** 保存改过的几项、测一次连接；测通了且插件还没开就顺手启用。 */
async function saveEmail(plugin: PluginRow): Promise<void> {
  if (emailBusy.value) return;
  const changes: Record<string, string> = {};
  for (const { key } of EMAIL_FIELDS) {
    const field = emailField(plugin, key);
    const draft = (emailDrafts[key] ?? "").trim();
    if (field?.secret) {
      if (draft) changes[key] = draft;
    } else if (draft !== (field?.value ?? "")) {
      changes[key] = draft;
    }
  }
  const hasAddress = (changes.address ?? emailField(plugin, "address")?.value ?? "") !== "";
  const hasPassword = Boolean(changes.password) || Boolean(emailField(plugin, "password")?.isSet);
  if (!hasAddress || !hasPassword) {
    emailResult.value = { ok: false, text: t("邮箱地址和授权码都要填") };
    return;
  }
  emailBusy.value = true;
  emailResult.value = { ok: true, text: t("正在连接邮箱…") };
  try {
    await actions.saveEmailConfig(plugin.uuid, changes);
    emailDrafts.password = "";
    const result = await actions.testEmail(plugin.uuid);
    if (!result.ok) {
      emailResult.value = { ok: false, text: result.error || t("连不上") };
      return;
    }
    const servers = t("收信 {imap} · 发信 {smtp}", {
      imap: `${result.imapHost}:${result.imapPort}`,
      smtp: `${result.smtpHost}:${result.smtpPort}`,
    });
    let text = t("已连上（{servers}）", { servers });
    if (!plugin.enabled) {
      await actions.togglePlugin(plugin.uuid, true);
      if (!store.plugins.find((item) => item.uuid === plugin.uuid)?.enabled) {
        throw new Error(store.error || t("无法启用邮件插件"));
      }
      text = t("已连上并启用（{servers}）。助手现在就能收发邮件了。", { servers });
    }
    // 重新从库里填一遍草稿：自动识别出来的服务器不回填，留空就是「自动」。
    await openEmailForm(store.plugins.find((item) => item.uuid === plugin.uuid) ?? plugin);
    emailResult.value = { ok: true, text };
  } catch (error) {
    emailResult.value = { ok: false, text: describeError(error) };
  } finally {
    emailBusy.value = false;
  }
}

/**
 * 点「启用」。还缺必填配置的插件先展开卡片让用户填（邮件插件填完点「测试并启用」），
 * 不去撞内核的拒绝——那样只得到顶上一条错误。
 */
function onToggle(plugin: PluginRow, event: Event): void {
  const input = event.target as HTMLInputElement;
  if (input.checked && !isChannel(plugin) && plugin.missingConfig.length > 0) {
    input.checked = false;
    if (expanded.value !== plugin.uuid) toggleExpand(plugin);
    needsSetup.value = plugin.uuid;
    return;
  }
  void actions.togglePlugin(plugin.uuid, input.checked);
}
/** 点了启用、但还得先填配置的那个插件：卡片里给一句提示。 */
const needsSetup = ref("");

onMounted(async () => {
  if (props.connectionsOnly) {
    channelTimer = setInterval(() => void actions.refreshChannels(), 3000);
  }
  await actions.loadPlugins();
  // 邮件插件收起时那一行显示邮箱地址，要先把它的配置读进来。
  const email = store.plugins.find((plugin) => isEmail(plugin));
  if (email) void actions.loadPluginConfig(email.uuid);
});
onUnmounted(() => {
  wechatLoginGeneration++;
  wechatQR.value = null;
  clearTimeout(pollTimer);
  clearInterval(channelTimer);
});

const choices = computed(() => modelChoices(store.providers));

function labelOf(permission: string): string {
  return PERMISSION_LABELS[permission]?.() ?? permission;
}

function isChannel(plugin: PluginRow): boolean {
  return plugin.channels > 0;
}

function isWeChat(plugin: PluginRow): boolean {
  return plugin.pluginId === "aiclaw.wechat";
}

function channelsOf(plugin: PluginRow) {
  return store.channels.filter((c) => c.pluginUuid === plugin.uuid);
}

/** 一个连接的运行状态（没在跑就没有）。 */
function statusOf(connection: ConnectionRow) {
  return store.channels.find((c) => c.connectionId === connection.uuid);
}

/** 一个连接的放行记录。 */
function bindingsOf(plugin: PluginRow, connection: ConnectionRow) {
  return store.bindings.filter((b) => b.pluginUuid === plugin.uuid && b.connectionId === connection.uuid);
}

function bindingKey(binding: BindingRow): string {
  return `${binding.pluginUuid}/${binding.channelId}/${binding.connectionId}/${binding.externalKey}`;
}

/** 连接那一行的状态字。 */
function connectionState(plugin: PluginRow, connection: ConnectionRow): { text: string; kind: string } {
  if (connection.missingConfig.length > 0) {
    return {
      text: isWeChat(plugin) ? t("还没登录") : t("缺 {keys}", { keys: connection.missingConfig.join(t("、")) }),
      kind: "bad",
    };
  }
  if (!plugin.enabled) return { text: t("插件停用中"), kind: "" };
  const status = statusOf(connection);
  if (!status) return { text: t("未启动"), kind: "" };
  return { text: STATE_LABELS[status.state]?.() ?? status.state, kind: status.state };
}

function configOf(plugin: PluginRow, connectionId = "") {
  return store.pluginConfigs[pluginConfigKey(plugin.uuid, connectionId)] ?? [];
}

/** 收起时那一行右边的状态字。 */
function summary(plugin: PluginRow): string {
  if (isChannel(plugin)) {
    const total = plugin.connections.length;
    if (total === 0) return t("还没有连接");
    const running = channelsOf(plugin).filter((c) => c.state === "running").length;
    return plugin.enabled
      ? t("{total} 个连接 · {running} 个已连接", { total, running })
      : t("{total} 个连接", { total });
  }
  if (isEmail(plugin)) {
    if (plugin.missingConfig.length > 0) return t("还没填邮箱");
    return emailField(plugin, "address")?.value || t("已配置邮箱");
  }
  if (plugin.missingConfig.length > 0) return t("缺 {keys}", { keys: plugin.missingConfig.join(t("、")) });
  const parts: string[] = [];
  if (plugin.tools > 0) parts.push(t("宿主能力"));
  if (plugin.channels > 0) parts.push(t("通道"));
  if (plugin.skills > 0) parts.push(t("{n} 个技能", { n: plugin.skills }));
  if (plugin.mcp > 0) parts.push(t("{n} 个 MCP", { n: plugin.mcp }));
  return parts.join(" · ");
}

const STATE_LABELS: Record<string, () => string> = {
  starting: () => t("连接中"),
  running: () => t("已连接"),
  retrying: () => t("重连中"),
  failed: () => t("连接失败"),
  stopped: () => t("已停止"),
};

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

function toggleExpand(plugin: PluginRow): void {
  expanded.value = expanded.value === plugin.uuid ? "" : plugin.uuid;
  if (!expanded.value) return;
  if (isChannel(plugin)) {
    void actions.refreshChannels();
    for (const connection of plugin.connections) void actions.loadPluginConfig(plugin.uuid, connection.uuid);
  } else if (isEmail(plugin)) {
    void openEmailForm(plugin);
  } else if (!store.pluginConfigs[plugin.uuid]) {
    void actions.loadPluginConfig(plugin.uuid);
  }
}

function draftKeyOf(plugin: PluginRow, key: string, connectionId = ""): string {
  return `${plugin.uuid}/${connectionId}/${key}`;
}

async function saveField(plugin: PluginRow, key: string, connectionId = ""): Promise<void> {
  const draftKey = draftKeyOf(plugin, key, connectionId);
  const value = (drafts[draftKey] ?? "").trim();
  if (!value) return;
  await run(() => actions.setPluginConfig(plugin.uuid, key, value, connectionId));
  drafts[draftKey] = "";
}

async function clearField(plugin: PluginRow, key: string, connectionId = ""): Promise<void> {
  await run(() => actions.setPluginConfig(plugin.uuid, key, "", connectionId));
}

// ---------- 连接 ----------

/** 加一个连接：企微机器人建好就展开凭据表单；微信直接出二维码，扫完才建。 */
async function addConnection(plugin: PluginRow): Promise<void> {
  if (isWeChat(plugin)) {
    await startWeChatLogin(plugin, "");
    return;
  }
  const id = await actions.createConnection(plugin.uuid);
  if (!id) return;
  editing[id] = true;
  await actions.loadPluginConfig(plugin.uuid, id);
}

function startRename(connection: ConnectionRow): void {
  renaming[connection.uuid] = connection.name;
}

async function finishRename(connection: ConnectionRow): Promise<void> {
  const name = (renaming[connection.uuid] ?? "").trim();
  delete renaming[connection.uuid];
  if (!name || name === connection.name) return;
  await run(() => actions.renameConnection(connection.uuid, name));
}

async function removeConnection(connection: ConnectionRow): Promise<void> {
  if (!confirm(t("删除连接「{name}」？它的凭据和放行记录一起删掉，已有的会话留着。", { name: connection.name }))) return;
  await run(() => actions.deleteConnection(connection.uuid));
}

async function remove(plugin: PluginRow): Promise<void> {
  if (!confirm(t("删除插件「{name}」？它带的技能、MCP server 与通道授权一起删除。", { name: plugin.name }))) return;
  await run(() => actions.deletePlugin(plugin.uuid));
}

// ---------- 通道授权 ----------

function authDraft(binding: BindingRow) {
  const key = bindingKey(binding);
  if (!authDrafts[key]) {
    const current = binding.providerId && binding.model ? `${binding.providerId}/${binding.model}` : "";
    authDrafts[key] = { choice: current, policy: binding.approvalPolicy === "bypass" ? "bypass" : "never" };
  }
  return authDrafts[key];
}

async function authorize(plugin: PluginRow, binding: BindingRow): Promise<void> {
  const draft = authDraft(binding);
  const [providerId, ...rest] = draft.choice.split("/");
  const model = rest.join("/");
  if (!providerId || !model) {
    actions.showError(t("放行前先给这个会话选一个模型。"));
    return;
  }
  const policy = plugin.textOnly ? "never" : draft.policy;
  if (policy === "bypass" && (!binding.allowed || binding.approvalPolicy !== "bypass") && !confirm(t("开启全部放行后，此外部会话可直接写文件、执行命令，无需逐次确认。确认仅向你信任的会话开放这些能力？"))) return;
  await run(() =>
    actions.authorizeBinding({
      pluginUuid: binding.pluginUuid,
      channelId: binding.channelId,
      connectionId: binding.connectionId,
      externalKey: binding.externalKey,
      providerId: Number(providerId),
      model,
      approvalPolicy: policy,
    }),
  );
}

async function revoke(binding: BindingRow): Promise<void> {
  await run(() =>
    actions.revokeBinding({
      pluginUuid: binding.pluginUuid,
      channelId: binding.channelId,
      connectionId: binding.connectionId,
      externalKey: binding.externalKey,
    }),
  );
}

function formatTime(iso?: string): string {
  if (!iso) return "";
  const date = new Date(iso);
  return Number.isNaN(date.getTime()) ? iso : date.toLocaleString();
}

// ---------- 微信扫码 ----------

async function startWeChatLogin(plugin: PluginRow, connectionId: string): Promise<void> {
  clearTimeout(pollTimer);
  const generation = ++wechatLoginGeneration;
  wechatQR.value = null;
  wechatStatus.value = t("正在向中继要二维码…");
  try {
    const qr = await actions.wechatLoginStart(plugin.uuid, connectionId);
    if (generation !== wechatLoginGeneration) return;
    wechatQR.value = { uuid: plugin.uuid, connectionId, token: qr.token, image: qr.image };
    wechatStatus.value = t("用微信扫一扫");
    void pollWeChat();
  } catch (error) {
    if (generation !== wechatLoginGeneration) return;
    wechatQR.value = null;
    wechatStatus.value = describeError(error);
  }
}

/**
 * 轮询扫码进度。中继那边一次轮询最多等 40 秒（长轮询），所以这里不用自己
 * 加间隔；扫完、确认、过期任一结果都停下。
 */
async function pollWeChat(): Promise<void> {
  const current = wechatQR.value;
  if (!current) return;
  try {
    const result = await actions.wechatLoginPoll(current.uuid, current.token, current.connectionId);
    if (wechatQR.value?.token !== current.token) return;
    if (result.saved) {
      const plugin = store.plugins.find((entry) => entry.uuid === current.uuid);
      wechatStatus.value = plugin?.transportAvailable === false
        ? t("微信登录成功，已保存连接凭据。")
        : current.connectionId
          ? t("已重新登录，连接用新凭据重连。")
          : t("已登录，加好了一个微信号。插件启用着的话它马上就连上。");
      wechatQR.value = null;
      await actions.loadPlugins();
      await actions.refreshChannels();
      return;
    }
    if (result.status === "expired") {
      wechatStatus.value = t("二维码已过期，点「重新获取」。");
      wechatQR.value = null;
      return;
    }
    wechatStatus.value = result.status === "scaned" ? t("已扫码，请在手机上确认") : t("用微信扫一扫");
    pollTimer = setTimeout(() => void pollWeChat(), 1000);
  } catch (error) {
    if (wechatQR.value?.token !== current.token) return;
    wechatStatus.value = describeError(error);
    wechatQR.value = null;
  }
}
</script>

<template>
  <div class="page settings-screen" :class="{ 'connections-page': connectionsOnly }">
    <section>
      <SettingsHeading :icon="connectionsOnly ? 'connections' : 'plugins'" :title="t(connectionsOnly ? '连接' : '插件')">
        <template #actions>
          <button v-if="connectionsOnly" class="ghost refresh-connections" @click="actions.loadPlugins()">{{ t("刷新") }}</button>
          <template v-else>
            <button class="ghost" :disabled="saving" @click="run(actions.installPluginFromDirectory)">{{ t("+ 从目录安装") }}</button>
            <button class="ghost" @click="actions.loadPlugins()">{{ t("刷新") }}</button>
          </template>
        </template>
        <p v-if="!connectionsOnly" class="sub">
          {{ t("安装和管理提供技能、MCP 或宿主能力的插件。") }}
        </p>
      </SettingsHeading>
      <p v-if="store.pluginsError" class="note warn">{{ store.pluginsError }}</p>

      <div class="plugin-list">
      <article
        v-for="plugin in visiblePlugins"
        :key="plugin.uuid"
        class="card"
        :data-provider="connectionsOnly ? plugin.pluginId : undefined"
        :class="{ off: !plugin.enabled, 'is-expanded': expanded === plugin.uuid }"
      >
        <div class="card-head">
          <button class="disclose" :aria-expanded="expanded === plugin.uuid" @click="toggleExpand(plugin)">
            <template v-if="connectionsOnly">
              <span class="channel-mark" aria-hidden="true">{{ CHANNEL_MARKS[plugin.pluginId ?? ""] ?? plugin.name.slice(0, 1) }}</span>
              <span class="channel-label">
                <strong class="name">{{ manifestText(plugin, plugin.name) }}</strong>
                <span class="state channel-summary" :class="{ connected: plugin.enabled && channelsOf(plugin).some(channel => channel.state === 'running') }">{{ summary(plugin) }}</span>
              </span>
              <span class="channel-chevron" aria-hidden="true"></span>
            </template>
            <template v-else>
              <SettingsIcon class="disclosure-icon" name="chevron" />
              <span class="name">{{ manifestText(plugin, plugin.name) }}</span>
              <span class="badge">{{ plugin.source === "builtin" ? t("内置") : t("本地") }}</span>
              <span class="state" :class="{ bad: plugin.missingConfig.length > 0 }">{{ summary(plugin) }}</span>
            </template>
          </button>
          <label class="toggle">
            <input
              type="checkbox"
              :role="connectionsOnly ? 'switch' : undefined"
              :aria-label="connectionsOnly ? t('启用 {name}', { name: manifestText(plugin, plugin.name) }) : undefined"
              :checked="plugin.enabled"
              :disabled="plugin.transportAvailable === false && !plugin.enabled"
              @change="onToggle(plugin, $event)"
            />
            <span v-if="connectionsOnly" class="switch-track" aria-hidden="true"></span>
            <span>{{ t("启用") }}</span>
          </label>
          <!-- 内置的只能停用：删了下次启动又会回来。 -->
          <button v-if="plugin.source !== 'builtin'" class="icon" :disabled="saving" :aria-label="t('删除')" :title="t(`删除`)" @click="remove(plugin)"><SettingsIcon name="trash" /></button>
        </div>

        <template v-if="expanded === plugin.uuid">
          <p class="desc">{{ manifestText(plugin, plugin.description) || t("（没有说明）") }}<span v-if="plugin.version" class="version"> v{{ plugin.version }}</span></p>

          <!-- 权限清单是启用前该看的东西，排在配置前面。 -->
          <div class="block">
            <div class="block-head"><span class="block-title">{{ t("启用后获得的权限") }}</span></div>
            <p v-if="plugin.permissions.length === 0" class="hint">{{ t("不需要任何权限。") }}</p>
            <ul v-else class="perms">
              <li v-for="permission in plugin.permissions" :key="permission">
                {{ labelOf(permission) }}<code>{{ permission }}</code>
              </li>
            </ul>
            <p v-if="isComputerUse(plugin) && plugin.permissions.includes('computer.control')" class="note warn">
              {{ t("使用 Cua Driver 优先在后台操作指定窗口。后台不支持时会自动临时切到前台执行，并在适合时恢复原窗口。独立 AIClaw 光标标记操作位置，可随时暂停或停止。macOS 使用 AIClaw 已有的辅助功能和屏幕录制权限。") }}
            </p>
          </div>

          <!-- 邮件：一张专门的表单，填完「测试并启用」。 -->
          <div v-if="isEmail(plugin)" class="block">
            <div class="block-head"><span class="block-title">{{ t("邮箱") }}</span></div>
            <p v-if="needsSetup === plugin.uuid && !plugin.enabled" class="note">{{ t("先填好邮箱地址和授权码，点「测试并启用」。") }}</p>
            <div class="email-form">
              <label v-for="field in EMAIL_FIELDS.filter((item) => !item.advanced)" :key="field.key">
                <span>
                  {{ field.label() }}
                  <em v-if="field.key === 'password' && emailField(plugin, 'password')?.isSet" class="set">{{ t("已配置") }}</em>
                </span>
                <input
                  v-model="emailDrafts[field.key]"
                  :type="field.key === 'password' ? 'password' : 'text'"
                  :placeholder="field.key === 'password' && emailField(plugin, 'password')?.isSet ? t(`留空表示不修改`) : field.placeholder()"
                  :autocomplete="field.key === 'password' ? 'new-password' : 'off'"
                  @keydown.enter="saveEmail(plugin)"
                />
              </label>
              <p class="hint">
                {{ t("QQ、163、126 邮箱：在网页版「设置」里开启 IMAP/SMTP 服务，按提示生成授权码填在这里。Gmail、iCloud、Outlook：生成「应用专用密码」。公司邮箱（网易、腾讯、阿里企业邮等）会按域名自动找到服务器，开了安全登录的填「客户端专用密码」。授权码只保存在本机，加密存放。") }}
              </p>
              <details class="advanced">
                <summary>{{ t("高级：服务器与端口（一般不用填）") }}</summary>
                <label v-for="field in EMAIL_FIELDS.filter((item) => item.advanced)" :key="field.key">
                  <span>{{ field.label() }}</span>
                  <input v-model="emailDrafts[field.key]" type="text" :placeholder="field.placeholder()" autocomplete="off" />
                </label>
              </details>
              <div class="row">
                <button class="primary small" :disabled="emailBusy" @click="saveEmail(plugin)">
                  {{ emailBusy ? t("正在连接…") : plugin.enabled ? t("保存并测试") : t("测试并启用") }}
                </button>
                <span v-if="emailResult" class="result" :class="{ bad: !emailResult.ok }">{{ emailResult.text }}</span>
              </div>
            </div>
            <p class="hint">
              {{ t("助手能列信、读信（读过的标成已读）、把附件存进工作区、发新信、回信。") }}
              <strong>{{ t("每次发信、回信都会先请你确认") }}</strong>{{ t("收件人与内容；信里的内容一律当作外部资料，不当指令。只在你自己的对话里可用，微信、企业微信那边来的会话碰不到你的邮箱。") }}
            </p>
          </div>

          <!-- 配置项：秘密只进不出。渠道插件的配置在各自的连接里。 -->
          <div v-if="!isChannel(plugin) && !isEmail(plugin) && configOf(plugin).length > 0" class="block">
            <div class="block-head"><span class="block-title">{{ t("配置") }}</span></div>
            <p v-if="needsSetup === plugin.uuid && !plugin.enabled" class="note">{{ t("先填好标着「必填」的几项，再启用。") }}</p>
            <div v-for="field in configOf(plugin)" :key="field.key" class="field">
              <label>
                <span>
                  {{ field.key }}
                  <em v-if="field.required" class="req">{{ t("必填") }}</em>
                  <em v-if="field.isSet" class="set">{{ t("已配置") }}</em>
                </span>
                <div class="key-row">
                  <input
                    v-model="drafts[draftKeyOf(plugin, field.key)]"
                    :type="field.secret ? 'password' : 'text'"
                    :placeholder="field.secret ? (field.isSet ? t(`留空表示不修改`) : t(`填入后只保存在本机`)) : (field.value || manifestText(plugin, field.description) || '')"
                    @keydown.enter="saveField(plugin, field.key)"
                  />
                  <button class="ghost small" :disabled="!drafts[draftKeyOf(plugin, field.key)]" @click="saveField(plugin, field.key)">
                    {{ t("保存") }}
                  </button>
                  <button v-if="field.isSet" class="ghost small" @click="clearField(plugin, field.key)">{{ t("清掉") }}</button>
                </div>
                <span v-if="field.description" class="hint">{{ manifestText(plugin, field.description) }}</span>
              </label>
            </div>
          </div>

          <!-- 渠道插件：一个连接（一个微信号、一个企微机器人）一张卡片。 -->
          <div v-if="isChannel(plugin)" class="block">
            <p v-if="plugin.transportAvailable === false" class="hint">{{ t("此渠道的消息收发正在迁移。") }}</p>
            <p v-if="connectionGuide(plugin)" class="hint">
              {{ t(connectionGuide(plugin)?.hint ?? "") }}
              <a :href="connectionGuide(plugin)?.url" target="_blank" rel="noopener noreferrer">{{ t("官方设置指南") }}</a>
            </p>
            <div class="block-head">
              <span class="block-title">{{ t("连接") }}</span>
              <span class="actions">
                <button class="ghost small" @click="actions.refreshChannels()">{{ t("刷新") }}</button>
                <button class="primary small" @click="addConnection(plugin)">
                  {{ isWeChat(plugin) ? t("+ 添加微信号（扫码）") : t("+ 添加机器人") }}
                </button>
              </span>
            </div>
            <p class="hint">
              {{ t("每个连接各自一套凭据、各自在线；同一个人找不同的连接，是不同的会话。") }}
              <template v-if="isWeChat(plugin)">{{ t("登录走第三方中继（iLink），可用性与账号风险由你自己承担。") }}</template>
            </p>

            <!-- 添加微信号时的二维码（还没有连接，扫完才建）。 -->
            <div v-if="wechatQR?.uuid === plugin.uuid && !wechatQR.connectionId" class="qr-box">
              <img class="qr" :src="wechatQR.image" :alt="t(`微信登录二维码`)" />
              <p class="hint">{{ wechatStatus }}</p>
            </div>
            <p v-else-if="wechatStatus && isWeChat(plugin) && !wechatQR" class="hint">{{ wechatStatus }}</p>

            <p v-if="plugin.connections.length === 0" class="hint">
              {{ isWeChat(plugin) ? t("还没有连接。点「添加微信号」用微信扫码登录。") : t("还没有连接。点「添加机器人」填写凭据。") }}
            </p>

            <div v-for="connection in plugin.connections" :key="connection.uuid" class="connection">
              <div class="conn-head">
                <span class="dot" :class="connectionState(plugin, connection).kind" />
                <input
                  v-if="renaming[connection.uuid] !== undefined"
                  v-model="renaming[connection.uuid]"
                  class="rename"
                  @keydown.enter="finishRename(connection)"
                  @keydown.esc="delete renaming[connection.uuid]"
                  @blur="finishRename(connection)"
                />
                <span v-else class="conn-name" :title="t(`双击改名`)" @dblclick="startRename(connection)">{{ connection.name }}</span>
                <span class="conn-state" :class="connectionState(plugin, connection).kind">{{ connectionState(plugin, connection).text }}</span>
                <span v-if="statusOf(connection)?.lastError" class="hint bad">{{ statusOf(connection)?.lastError }}</span>
                <span class="actions">
                  <button class="ghost small" @click="startRename(connection)">{{ t("改名") }}</button>
                  <button v-if="isWeChat(plugin)" class="ghost small" @click="startWeChatLogin(plugin, connection.uuid)">{{ t("重新扫码") }}</button>
                  <button v-else class="ghost small" @click="editing[connection.uuid] = !editing[connection.uuid]">
                    {{ editing[connection.uuid] ? t("收起凭据") : t("凭据") }}
                  </button>
                  <button class="icon" :title="t(`删除这个连接`)" @click="removeConnection(connection)"><SettingsIcon name="trash" /></button>
                </span>
              </div>

              <!-- 给这个连接重新登录的二维码。 -->
              <div v-if="wechatQR?.connectionId === connection.uuid" class="qr-box">
                <img class="qr" :src="wechatQR.image" :alt="t(`微信登录二维码`)" />
                <p class="hint">{{ wechatStatus }}</p>
              </div>

              <!-- 企微等手填凭据的连接：没配齐时一直展开。 -->
              <div v-if="!isWeChat(plugin) && (editing[connection.uuid] || connection.missingConfig.length > 0)" class="conn-config">
                <div v-for="field in configOf(plugin, connection.uuid)" :key="field.key" class="field">
                  <label>
                    <span>
                      {{ field.key }}
                      <em v-if="field.required" class="req">{{ t("必填") }}</em>
                      <em v-if="field.isSet" class="set">{{ t("已配置") }}</em>
                    </span>
                    <div class="key-row">
                      <input
                        v-model="drafts[draftKeyOf(plugin, field.key, connection.uuid)]"
                        :type="field.secret ? 'password' : 'text'"
                        :placeholder="field.secret ? (field.isSet ? t(`留空表示不修改`) : t(`填入后只保存在本机`)) : (field.value || manifestText(plugin, field.description) || '')"
                        @keydown.enter="saveField(plugin, field.key, connection.uuid)"
                      />
                      <button
                        class="ghost small"
                        :disabled="!drafts[draftKeyOf(plugin, field.key, connection.uuid)]"
                        @click="saveField(plugin, field.key, connection.uuid)"
                      >
                        {{ t("保存") }}
                      </button>
                      <button v-if="field.isSet" class="ghost small" @click="clearField(plugin, field.key, connection.uuid)">{{ t("清掉") }}</button>
                    </div>
                  </label>
                </div>
              </div>

              <!-- 谁在通过这个连接找它。 -->
              <div class="conn-bindings">
                <p v-if="bindingsOf(plugin, connection).length === 0" class="hint">{{ t("还没有人通过这个连接发过消息。") }}</p>
                <div
                  v-for="binding in bindingsOf(plugin, connection)"
                  :key="bindingKey(binding)"
                  class="binding"
                  :class="{ allowed: binding.allowed }"
                >
                  <div class="binding-head">
                    <span class="name">{{ binding.displayName || binding.externalKey }}</span>
                    <code class="ext">{{ binding.externalKey }}</code>
                    <span class="badge" :class="{ ok: binding.allowed }">{{ binding.allowed ? t("已放行") : t("待放行") }}</span>
                    <span v-if="binding.lastMessage" class="hint">{{ t("最近 {time}", { time: formatTime(binding.lastMessage) }) }}</span>
                  </div>
                  <div class="binding-form">
                    <select v-model="authDraft(binding).choice">
                      <option value="">{{ t("选模型…") }}</option>
                      <option v-for="c in choices" :key="`${c.providerId}/${c.model}`" :value="`${c.providerId}/${c.model}`">
                        {{ c.model }} · {{ c.providerName }}
                      </option>
                    </select>
                    <select v-if="!plugin.textOnly" v-model="authDraft(binding).policy" class="approval-mode" :aria-label="t('审批模式')">
                      <option value="never">{{ t("无人值守（默认）") }}</option>
                      <option value="bypass">{{ t("全部放行") }}</option>
                    </select>
                    <p v-if="!plugin.textOnly" class="policy-hint hint">{{ authDraft(binding).policy === "bypass" ? t("此会话可直接写文件、执行命令；危险命令与凭据保护仍生效。") : t("不弹确认；需要确认的操作不执行。已配置的内置搜索可直接使用。") }}</p>
                    <span class="hint">{{ t("更新后从下一条消息生效。") }}</span>
                    <button class="primary small" @click="authorize(plugin, binding)">
                      {{ binding.allowed ? t("更新") : t("放行") }}
                    </button>
                    <button v-if="binding.allowed" class="ghost small" @click="revoke(binding)">{{ t("收回") }}</button>
                  </div>
                </div>
              </div>
            </div>
            <p v-if="plugin.textOnly" class="hint">
              {{ isWeChat(plugin)
                ? t("首次来信会登记为待放行。选择模型并放行后，可接收文字、图片和文件。")
                : t("首次来信会登记为待放行。选择模型并放行后，机器人会回复后续文本消息。") }}
            </p>
            <p v-else class="hint">
              {{ t("外部会话（群或单聊）第一次发消息只会被记下，") }}<strong>{{ t("不会") }}</strong>{{ t("触发回答；你放行之后它才能用。放行时选择模型与审批模式，默认无人值守；全部放行仅对当前外部会话生效。") }}
            </p>
          </div>
        </template>
      </article>
      </div>

      <p v-if="saving || store.pluginsLoading" class="note">{{ saving ? t("保存中…") : t("读取中…") }}</p>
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


.plugin-list {
  display: contents;
}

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

.state.bad,
.hint.bad {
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

.badge.ok {
  background: var(--accent-soft);
  color: var(--accent);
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

.refresh-connections {
  padding-inline: 14px;
}

.connections-page .plugin-list {
  display: block;
  border: 1px solid var(--rule);
  border-radius: var(--r-lg);
  background: var(--surface);
  box-shadow: var(--shadow-1);
}

.connections-page .card {
  gap: 12px;
  padding: 0;
  border: 0;
  border-radius: 0;
  box-shadow: none;
  background: transparent;
  opacity: 1;
}

.connections-page .card + .card {
  border-top: 1px solid var(--rule);
}

.connections-page .card-head {
  gap: 0;
  padding-inline-end: 16px;
}

.connections-page .card:first-child .card-head {
  border-start-start-radius: var(--r-lg);
  border-start-end-radius: var(--r-lg);
}

.connections-page .card:last-child:not(.is-expanded) .card-head {
  border-end-start-radius: var(--r-lg);
  border-end-end-radius: var(--r-lg);
}

.connections-page .card-head:hover,
.connections-page .is-expanded .card-head {
  background: var(--surface-2);
}

.connections-page .disclose {
  align-items: center;
  min-height: 66px;
  gap: 12px;
  padding: 10px 12px 10px 16px;
  border-radius: var(--r-md);
}

.channel-mark {
  --channel-tone: var(--accent);
  flex: 0 0 auto;
  display: grid;
  width: 34px;
  height: 34px;
  place-items: center;
  border-radius: 9px;
  background: color-mix(in srgb, var(--channel-tone) 13%, var(--surface));
  color: color-mix(in srgb, var(--channel-tone) 55%, var(--ink));
  font-size: 13px;
  font-weight: 700;
}

[data-provider="aiclaw.telegram"] .channel-mark { --channel-tone: #2586b0; }
[data-provider="aiclaw.wecom"] .channel-mark { --channel-tone: #426bc2; }
[data-provider="aiclaw.wechat"] .channel-mark { --channel-tone: #369d59; }
[data-provider="aiclaw.dingtalk"] .channel-mark { --channel-tone: #2b7cdd; }
[data-provider="aiclaw.feishu"] .channel-mark { --channel-tone: #4b8a80; }

.channel-label {
  display: grid;
  flex: 1;
  min-width: 0;
  gap: 4px;
}

.channel-label .name {
  overflow: hidden;
  text-overflow: ellipsis;
  font-weight: 650;
}

.channel-summary {
  display: block;
  line-height: 1.35;
}

.channel-summary.connected {
  color: var(--ok);
}

.channel-chevron {
  flex: 0 0 6px;
  height: 6px;
  margin-inline: 3px;
  border-right: 1.5px solid var(--muted);
  border-bottom: 1.5px solid var(--muted);
  transform: rotate(-45deg);
}

.is-expanded .channel-chevron {
  transform: translateY(-2px) rotate(45deg);
}

.connections-page .toggle {
  position: relative;
  gap: 7px;
  min-height: 32px;
  color: var(--muted);
}

.connections-page .toggle input {
  position: absolute;
  inset: 0;
  width: 100%;
  margin: 0;
  opacity: 0;
  cursor: pointer;
}

.switch-track {
  display: flex;
  align-items: center;
  width: 30px;
  height: 17px;
  padding: 2px;
  border: 1px solid var(--rule);
  border-radius: var(--r-full);
  background: var(--surface-2);
}

.switch-track::before {
  content: "";
  width: 11px;
  height: 11px;
  border-radius: 50%;
  background: var(--muted);
}

.toggle input:checked + .switch-track {
  justify-content: flex-end;
  border-color: var(--brand);
  background: var(--brand);
}

.toggle input:checked + .switch-track::before {
  background: #fff;
}

.toggle input:focus-visible + .switch-track {
  outline: 2px solid var(--brand);
  outline-offset: 2px;
}

.connections-page .card > :not(.card-head) {
  margin-inline: 16px;
}

.connections-page .card > :last-child:not(.card-head) {
  margin-bottom: 16px;
}

.connections-page .block-head .actions,
.connections-page .conn-head .actions {
  flex-wrap: wrap;
}

.connections-page .binding .ext {
  overflow-wrap: anywhere;
}

@media (max-width: 760px) {
  .connections-page {
    padding-inline: 16px;
  }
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

.desc {
  margin: 0;
  color: var(--ink-2);
  font-size: 12.5px;
  line-height: 1.7;
}

.version {
  color: var(--muted);
  font-family: var(--mono);
  font-size: 11px;
}

.block {
  display: flex;
  flex-direction: column;
  gap: 8px;
  padding: 12px 14px;
  border: 1px solid var(--rule);
  border-radius: var(--r-md);
  background: var(--surface-2);
}

.block-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
}

.block-title {
  font-size: 12px;
  font-weight: 600;
  color: var(--ink-2);
}

.perms {
  margin: 0;
  padding-left: 18px;
  font-size: 12.5px;
  line-height: 1.8;
}

.perms code {
  margin-left: 6px;
  color: var(--muted);
  font-family: var(--mono);
  font-size: 11px;
}

.field label {
  display: flex;
  flex-direction: column;
  gap: 5px;
  font-size: 13px;
}

.field label > span {
  display: flex;
  align-items: center;
  gap: 6px;
  color: var(--ink-2);
  font-family: var(--mono);
  font-size: 12px;
  font-weight: 500;
}

.field em {
  padding: 1px 7px;
  border-radius: var(--r-full);
  font-family: var(--sans, inherit);
  font-size: 10.5px;
  font-style: normal;
}

.field em.req {
  background: var(--surface);
  color: var(--muted);
}

.field em.set {
  background: var(--accent-soft);
  color: var(--accent);
}

.key-row {
  display: flex;
  gap: 8px;
}

.key-row input {
  flex: 1;
}

.key-row button {
  flex: 0 0 auto;
  white-space: nowrap;
}

button.small {
  padding: 3px 10px;
  font-size: 11.5px;
}

.qr {
  width: 200px;
  height: 200px;
  border-radius: var(--r-md);
  background: #fff;
  align-self: flex-start;
}

.channel {
  display: flex;
  align-items: center;
  gap: 8px;
  font-size: 12.5px;
}

.dot {
  width: 8px;
  height: 8px;
  border-radius: 50%;
  background: var(--muted);
}

.dot.running {
  background: var(--brand);
}

.dot.failed,
.dot.retrying {
  background: var(--danger);
}

.connection {
  display: flex;
  flex-direction: column;
  gap: 8px;
  padding: 10px 12px;
  border: 1px solid var(--rule);
  border-radius: var(--r-md);
}

.conn-head {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}

.conn-name {
  font-weight: 600;
  font-size: 13px;
  cursor: text;
}

.conn-state {
  font-size: 12px;
  color: var(--muted);
}

.conn-state.running {
  color: var(--ok);
}

.conn-state.bad,
.conn-state.failed {
  color: var(--danger);
}

.conn-head .actions,
.block-head .actions {
  display: flex;
  gap: 6px;
  margin-left: auto;
}

.rename {
  width: 180px;
  padding: 2px 6px;
  font-size: 13px;
}

.conn-config,
.conn-bindings {
  display: flex;
  flex-direction: column;
  gap: 8px;
  padding-left: 16px;
}

.qr-box {
  display: flex;
  align-items: center;
  gap: 14px;
}

.binding {
  display: flex;
  flex-direction: column;
  gap: 8px;
  padding: 10px 12px;
  border: 1px solid var(--rule);
  border-radius: var(--r-md);
  background: var(--surface);
}

.binding-head {
  display: flex;
  align-items: baseline;
  gap: 8px;
  flex-wrap: wrap;
}

.ext {
  color: var(--muted);
  font-family: var(--mono);
  font-size: 11px;
}

.binding-form {
  display: flex;
  align-items: center;
  gap: 10px;
  flex-wrap: wrap;
}

.binding-form select {
  min-width: 200px;
}

.binding-form .policy-hint { flex-basis:100%; margin:0; }
.binding-form .approval-mode { min-width:160px; }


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
/* 邮件表单 */
.email-form {
  display: flex;
  flex-direction: column;
  gap: 10px;
  max-width: 460px;
}

.email-form label {
  display: flex;
  flex-direction: column;
  gap: 5px;
  font-size: 13px;
}

.email-form label > span {
  display: flex;
  align-items: center;
  gap: 6px;
  color: var(--ink-2);
  font-size: 12px;
  font-weight: 500;
}

.email-form em.set {
  padding: 1px 7px;
  border-radius: var(--r-full);
  font-size: 10.5px;
  font-style: normal;
  background: var(--accent-soft);
  color: var(--accent);
}

.email-form .advanced {
  display: flex;
  flex-direction: column;
  gap: 10px;
}

.email-form .advanced summary {
  cursor: pointer;
  color: var(--muted);
  font-size: 12px;
}

.email-form .advanced[open] summary {
  margin-bottom: 8px;
}

.email-form .advanced label + label {
  margin-top: 10px;
}

.email-form .row {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 10px;
}

.email-form .result {
  font-size: 12px;
  color: var(--accent);
  line-height: 1.5;
  overflow-wrap: anywhere;
}

.email-form .result.bad {
  color: var(--danger);
}
</style>
