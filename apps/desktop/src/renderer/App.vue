<script setup lang="ts">
import { computed, defineAsyncComponent, nextTick, onMounted, onUnmounted, ref, watch } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { sourceLinkClick } from "./source-links";
import { subscriptionDue } from "./model-choices";
import { refreshCatalog } from "./model-refresh";
import { actions, store } from "./store";
import ImageViewer from "./views/ImageViewer.vue";
import ChatView from "./views/ChatView.vue";
import SessionSidebar from "./views/SessionSidebar.vue";
import ActivityRail from "./views/ActivityRail.vue";
import ApprovalDialog from "./views/ApprovalDialog.vue";
import { FONTS, normalizeFont, normalizeFontSize } from "../shared/typography";
import { normalizeTheme } from "../shared/themes";
import { locale, t } from "./i18n";
import { computerActionIsObservation } from "../shared/computer-control";

/** 「配完了」= 选好了默认模型（它所属的模型服务在库里带着端点与 Key）。 */
const SideConversation = defineAsyncComponent(() => import("./views/SideConversation.vue"));
const SessionDetails = defineAsyncComponent(() => import("./views/SessionDetails.vue"));
const WorkspaceFiles = defineAsyncComponent(() => import("./views/WorkspaceFiles.vue"));
const FilePreview = defineAsyncComponent(() => import("./views/FilePreview.vue"));
const SettingsShell = defineAsyncComponent(() => import("./views/SettingsShell.vue"));
watch(() => store.sessionId, () => { actions.closeFileBrowser(); actions.closeFilePreview(); });
watch(() => store.fileBrowser || !!store.filePreview, open => {
  void window.aiclaw.files.previewLayout(open).catch(() => undefined);
});

watch(() => [store.config?.theme, store.config?.font, store.config?.fontSize] as const, ([theme, font, fontSize]) => {
  const root = document.documentElement;
  root.dataset.theme = normalizeTheme(theme);
  root.style.setProperty("--ui-font", FONTS.find(item => item.id === normalizeFont(font))!.family);
  root.style.setProperty("--conversation-font-size", `${normalizeFontSize(fontSize)}px`);
}, { immediate: true });

watch(() => store.fileBrowser, open => { if (open) actions.closeSideSession(); });
watch(() => store.sideSessionId, (_, previous) => {
  if (previous) for (const tab of [...store.filePreviews]) {
    if (tab.sessionId === previous && previous !== store.sessionId) actions.closePreviewTab(tab.request);
  }
});
function openSide(): void {
  if (store.sideSessionId) { actions.closeSideSession(); return; }
  const target = store.sessions.find(session => session.id !== store.sessionId && !session.archivedAt);
  if (target) void actions.openSideSession(target.id);
}
/** 工作区标签只显示最后一段目录名。 */
const workspaceLabel = computed(() => {
  const path = store.sessionInfo?.workspace ?? "";
  if (!path) return t("未设工作区");
  const parts = path.split("/").filter(Boolean);
  return parts[parts.length - 1] ?? path;
});

const sessionTitle = computed(() => store.sessions.find(session => session.id === store.sessionId)?.title || t("新对话"));

const workspaceTitle = computed(() =>
  store.sessionInfo?.workspace
    ? t("会话工作区：{path}", { path: store.sessionInfo.workspace })
    : workspaceLabel.value,
);

const computerActivity = computed(() => {
  const active = store.computer.active;
  if (!active) return null;
  const target = active.displayName || active.app || (active.pid && active.windowId
    ? t("进程 {pid} · 窗口 {window}", { pid: active.pid, window: active.windowId })
    : active.pid ? t("进程 {pid}", { pid: active.pid }) : "");
  const label = active.phase === "awaitingApproval" || active.action === "waiting"
    ? t("桌面操作等待确认")
    : active.phase === "observing" || computerActionIsObservation(active.action)
      ? t("AIClaw 正在观察") : t("AIClaw 正在控制");
  return { label, target };
});

const imageViewer = ref<InstanceType<typeof ImageViewer>>();
const configured = computed(() => Boolean(store.config?.providerId && store.config.model));
const detailsWidth = window.matchMedia("(min-width: 1280px)");
const wideEnough = ref(detailsWidth.matches);
const detailsOpen = ref(true);
const detailsToggle = ref<HTMLButtonElement | null>(null);
const detailsAvailable = computed(() => wideEnough.value && !!store.sessionId);
const detailsVisible = computed(() => detailsAvailable.value && detailsOpen.value && !store.fileBrowser && !store.filePreview && !store.sideSessionId);
function toggleDetails(): void {
  if (detailsVisible.value) { detailsOpen.value = false; return; }
  if (!detailsAvailable.value) return;
  actions.closeSideSession();
  actions.closeFileBrowser();
  actions.closeFilePreview();
  detailsOpen.value = true;
}
function closeDetails(): void {
  detailsOpen.value = false;
  void nextTick(() => detailsToggle.value?.focus());
}
function updateDetailsWidth(): void {
  wideEnough.value = detailsWidth.matches;
}
onMounted(() => {
  detailsWidth.addEventListener("change", updateDetailsWidth);
  updateDetailsWidth();
});
onUnmounted(() => detailsWidth.removeEventListener("change", updateDetailsWidth));
// The sources drawer is teleported to body, outside the app root.
if (import.meta.env.MODE === "tauri") {
  const openSource = sourceLinkClick(
    url => invoke<void>("desktop_open_source", { url }),
    () => actions.showError(t("无法打开来源，请检查链接或默认浏览器设置。")),
  );
  onMounted(() => document.addEventListener("click", openSource));
  onUnmounted(() => document.removeEventListener("click", openSource));
}

const sessionsOpen = ref(true);
const hasInsetWindowControls = navigator.userAgent.includes("Macintosh");
function toggleSessions(): void {
  sessionsOpen.value = !sessionsOpen.value;
  if (sessionsOpen.value) void nextTick(() => document.querySelector<HTMLElement>(".sidebar .head .new")?.focus());
}
function closeSessions(): void {
  if (store.view !== "chat" || !sessionsOpen.value) return;
  sessionsOpen.value = false;
  void nextTick(() => document.querySelector<HTMLButtonElement>('.sidebar-toggle')?.focus());
}

const restoringWorkspace = ref(true);
onMounted(async () => {
  try {
    await actions.bootstrap();
    // 运行时总是先拉起来：模型服务的清单在内核那边的库里，配置页要靠它才能读写。
    // 开着应用第一件事总是点那个「启动」按钮，那这个按钮就不该存在——
    // 失败时会退回带重试按钮的提示页，不会卡在一个没有出口的界面上。
    await actions.startRuntime();
    if (store.runtime.state !== "ready") return;
    for (const provider of store.providers) {
      if (subscriptionDue(provider)) {
        // 启动不等待网络，离线时继续使用上次清单。
        void refreshCatalog(provider.id).catch(() => {});
      }
    }
    // 没有能用的模型就落到模型服务页，省得用户在对话页对着一个不能用的输入框。
    if (!(await actions.ensureDefaultModel())) {
      actions.setView(store.providers.length === 0 ? "providers" : "settings");
      return;
    }
    await actions.resumeLatest();
  } finally {
    restoringWorkspace.value = false;
  }
});

// 开应用之后查一次，之后每 6 小时一次。
//
// 不做得更勤：这是内部工具，一天发不了几个版本，而一个总在弹的提示条
// 只会被学会无视。启动那次延后几秒，别和拉起运行时抢网络与注意力。
onMounted(() => {
  const timer = setTimeout(() => void actions.checkUpdate(), 8000);
  const interval = setInterval(() => void actions.checkUpdate(), 6 * 60 * 60 * 1000);
  onUnmounted(() => {
    clearTimeout(timer);
    clearInterval(interval);
  });
});

</script>

<template>
  <!-- 按语言设 key：切换语言时整棵树重新挂载一次，纯函数算出来的文案也跟着换。 -->
  <div :key="locale" class="shell" :class="{ 'inset-window-controls': hasInsetWindowControls, 'sidebar-collapsed': !sessionsOpen }">
    <SessionSidebar :inset-controls="hasInsetWindowControls" v-show="sessionsOpen" id="session-sidebar" @keydown.esc="closeSessions"><ActivityRail /></SessionSidebar>

    <main class="pane chat-pane">
      <header class="workspace-toolbar" :data-tauri-drag-region="hasInsetWindowControls ? 'deep' : undefined">
        <button class="sidebar-toggle" :aria-label="t('会话列表')" :title="t('会话列表')" :aria-expanded="sessionsOpen" aria-controls="session-sidebar" @click="toggleSessions">
          <svg viewBox="0 0 24 24" aria-hidden="true"><rect x="3" y="4" width="18" height="16" rx="3"/><path d="M9 4v16"/></svg>
          <span v-if="Object.values(store.live).some(session => session.unread)" class="rail-unread" role="status" :aria-label="t('未读')" :title="t('未读')"></span>
        </button>
        <div v-if="store.timeline.length" class="chat-header" :aria-label="t('对话')">
          <span class="chat-workspace" :title="workspaceTitle">
            <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M3 7V5h6l2 2h10v13H3Z"/></svg>
            <span>{{ workspaceLabel }}</span>
          </span>
          <span class="crumb-divider" aria-hidden="true">/</span>
          <strong class="chat-session-title" :title="sessionTitle">{{ sessionTitle }}</strong>
        </div>
        <span v-else class="workspace-mode">{{ t('工作台') }}</span>
        <div v-if="computerActivity" class="computer-controls">
          <span class="computer-activity" role="status" :title="computerActivity.target">{{ computerActivity.label }}<template v-if="computerActivity.target"> · {{ computerActivity.target }}</template></span>
          <button :title="t('暂停桌面操作')" :aria-label="t('暂停桌面操作')" @click="actions.controlComputer('pause')">
            <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M9 5v14m6-14v14"/></svg>
          </button>
          <button class="computer-stop" @click="actions.controlComputer('stop')">{{ t("停止桌面操作") }}</button>
        </div>
        <button v-else-if="store.computer.mode === 'paused'" class="computer-resume" @click="actions.controlComputer('resume')">{{ t("恢复桌面操作") }}</button>
        <button v-if="!sessionsOpen" class="toolbar-settings" :aria-label="t('设置')" :title="t('设置')" @click="actions.setView('settings')"><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M3 6h18M3 12h18M3 18h18 M8 3v6M16 9v6M10 15v6"/></svg></button>
        <button v-if="store.sessions.some(session => session.id !== store.sessionId && !session.archivedAt)" class="side-toggle" :aria-label="t('并排会话')" :title="t('并排会话')" :aria-pressed="!!store.sideSessionId" @click="openSide"><svg viewBox="0 0 24 24" aria-hidden="true"><rect x="3" y="4" width="18" height="16" rx="3"/><path d="M12 4v16"/></svg></button>
        <button v-if="detailsAvailable" ref="detailsToggle" class="details-toggle" :aria-label="t('会话详情')" :title="t('会话详情')" :aria-expanded="detailsVisible" :aria-controls="detailsVisible ? 'session-details' : undefined" @click="toggleDetails">
          <svg viewBox="0 0 24 24" aria-hidden="true"><rect x="3" y="4" width="18" height="16" rx="3"/><path d="M15 4v16m3-11v1m0 4v1"/></svg>
        </button>
      </header>
      <div v-if="store.error" class="error-bar">
        <span>{{ store.error }}</span>
        <button @click="actions.clearError()">{{ t("知道了") }}</button>
      </div>


      <div class="content" @click="imageViewer?.openFrom($event)">
        <ChatView :restoring-workspace="restoringWorkspace" :configured="configured" :workspace-label="workspaceLabel" />
        <SideConversation v-if="store.sideSessionId" v-show="!store.filePreview" />
        <SessionDetails v-if="detailsAvailable && detailsOpen" v-show="detailsVisible" :key="store.sessionId" :session-id="store.sessionId" @close="closeDetails" />
        <WorkspaceFiles v-if="store.fileBrowser" />
        <FilePreview v-else-if="store.filePreview" :preview="store.filePreview" />
      </div>
      <ImageViewer ref="imageViewer" :key="JSON.stringify([store.sessionId, store.sideSessionId])" />
    </main>

    <SettingsShell v-if="store.view !== 'chat'" />
    <ApprovalDialog
      v-if="store.approvals.length > 0"
      :request="store.approvals[0]!"
      @respond="
        (accept: boolean, scope?: 'once' | 'session') =>
          actions.respondApproval(String(store.approvals[0]!.id), accept, scope)
      "
    />
  </div>
</template>

<style scoped>
.shell {
  position: relative;
  display: flex;
  height: 100vh;
  background: var(--sidebar);
}

/* Keep the sidebar toggle beside the native controls even when the sidebar is hidden. */
.inset-window-controls .workspace-toolbar { user-select:none; }
.inset-window-controls.sidebar-collapsed .workspace-toolbar { padding-left:122px; }
.inset-window-controls .workspace-toolbar .sidebar-toggle {
  position:fixed;
  top:11px;
  left:204px;
  z-index:4;
}
.workspace-toolbar { display:flex; align-items:center; gap:8px; height:46px; flex:none; padding:0 14px; border-bottom:1px solid var(--chrome-rule); color:var(--muted); -webkit-app-region:drag; }
.workspace-toolbar button { position:relative; display:grid; place-items:center; width:28px; height:28px; padding:5px; border:0; border-radius:6px; background:none; color:var(--muted); cursor:pointer; -webkit-app-region:no-drag; }
.workspace-toolbar button:hover { background:var(--hover); color:var(--ink); }
.computer-controls { display:flex; min-width:0; max-width:55%; align-items:center; gap:4px; }
.computer-controls button { flex:none; }
.computer-activity { min-width:0; overflow:hidden; text-overflow:ellipsis; white-space:nowrap; font-size:12px; }
.workspace-toolbar .computer-stop, .workspace-toolbar .computer-resume { width:auto; padding:0 8px; white-space:nowrap; font:inherit; font-size:12px; }
.workspace-toolbar .computer-stop { color:var(--danger, #c43e3e); }
.workspace-toolbar .details-toggle[aria-expanded="true"] { background:var(--accent-soft); color:var(--accent); }
.workspace-toolbar svg { width:16px; height:16px; fill:none; stroke:currentColor; stroke-width:1.4; stroke-linecap:round; }
.workspace-mode, .chat-header { flex:1; min-width:0; font-size:13px; }
.workspace-mode { color:var(--ink-2); font-weight:550; }
.chat-header, .chat-workspace { display:flex; align-items:center; gap:8px; }
.chat-workspace { min-width:0; max-width:38%; font-size:12px; }
.chat-workspace svg { flex:none; }
.crumb-divider { color:var(--rule-strong); }
.chat-session-title, .chat-workspace span { overflow:hidden; white-space:nowrap; text-overflow:ellipsis; }
.chat-session-title { color:var(--ink); font-weight:600; }
.rail-unread { position:absolute; right:1px; top:1px; width:6px; height:6px; border-radius:50%; background:#0878e8; }


.pane {
  display: flex;
  flex-direction: column;
  flex: 1;
  min-width: 0;
  min-height: 0;
  border-inline-start: 1px solid var(--chrome-rule);
  background: var(--surface);
  overflow: hidden;
}

.chat-pane {
  margin: 2px 2px 2px 0;
  border: 0;
  border-radius: var(--r-lg);
  background: var(--ground);
}
.chat-pane > .workspace-toolbar {
  position: relative;
  border-bottom: 0;
  background: var(--ground);
}
.chat-pane > .workspace-toolbar::after {
  content: "";
  position: absolute;
  inset: 100% 0 auto;
  z-index: 1;
  height: 10px;
  background: linear-gradient(var(--ground), transparent);
  pointer-events: none;
}

.content {
  display: flex;
  position: relative;
  flex: 1;
  min-width: 0;
  min-height: 0;
}
.content > :first-child { flex: 1; min-width: 0; }
.content > .file-preview, .content > .workspace-files { flex: none; }







.error-bar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 16px;
  padding: 9px 18px;
  background: var(--danger-soft);
  color: var(--danger);
  font-size: 13px;
}

.error-bar span {
  white-space: pre-wrap;
  overflow-wrap: anywhere;
  max-height: 84px;
  overflow-y: auto;
}

.error-bar button {
  flex-shrink: 0;
  border: 1px solid currentColor;
  background: transparent;
  color: inherit;
  border-radius: 5px;
  padding: 3px 10px;
  cursor: pointer;
  font-size: 12px;
}
</style>
