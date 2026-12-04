<script setup lang="ts">
import { computed } from "vue";
import { actions, store } from "../store";
import { t } from "../i18n";
import SettingsIcon from "./SettingsIcon.vue";

const SHORTCUTS = [
  { view: "providers", label: "模型服务" },
  { view: "skills", label: "技能" },
  { view: "schedules", label: "定时任务" },
] as const;

/** 底部那个更新按钮上写什么；没有新版本时是空串，按钮不显示。 */
const updateLabel = computed(() => {
  const update = store.update;
  if (!update?.hasUpdate) return "";
  if (store.updating || store.updateDownloading) {
    if (store.updatePhase === "checking") return t("检查中…");
    if (store.updatePhase === "verifying") return t("校验中…");
    if (store.updatePhase === "installing") return t("安装中…");
    if (store.updateProgress >= 0) return t("下载 {percent}%", { percent: store.updateProgress });
    return store.updateReceived > 0 ? t("下载 {size} MB", { size: (store.updateReceived / 1048576).toFixed(1) }) : t("连接中…");
  }
  // 就绪后保留图标入口，完整版本和阶段在悬停说明里。
  if (store.updateReady) return t("重启更新");
  return update.canInstall ? t("更新到 {version}", { version: update.latest }) : t("新版 {version}", { version: update.latest });
});

const compactUpdateLabel = computed(() => {
  if ((store.updating || store.updateDownloading) && store.updatePhase === "downloading") {
    if (store.updateProgress >= 0) return `${store.updateProgress}%`;
    if (store.updateReceived > 0) return `${(store.updateReceived / 1048576).toFixed(1)} MB`;
  }
  return store.updating || store.updateDownloading ? updateLabel.value : store.updateReady ? "" : t("更新");
});

/** 悬停时的完整说明：按钮上只放得下几个字。 */
const updateTitle = computed(() => {
  const update = store.update;
  if (!update?.hasUpdate) return "";
  if (store.updating || store.updateDownloading) return t("正在更新到 {version}：{stage}", { version: update.latest, stage: updateLabel.value });
  if (store.updateReady) return t("新版本 {version} 已下载好，点一下替换并重启", { version: update.latest });
  return update.canInstall
    ? t("当前 {current}，新版本 {latest}：{action}", { current: update.current, latest: update.latest, action: update.installLabel ?? "" })
    : t("当前 {current}，新版本 {latest}：打开发布页下载", { current: update.current, latest: update.latest });
});

</script>

<template>
  <nav class="activity-rail" :aria-label="t('应用导航')">
    <button v-for="item in SHORTCUTS" :key="item.view" :data-view="item.view" :aria-label="t(item.label)" :title="t(item.label)" :aria-pressed="store.view === item.view" @click="actions.setView(item.view)">
      <SettingsIcon :name="item.view" /><span>{{ t(item.label) }}</span>
    </button>
    <div class="rail-bottom">
      <button v-if="store.update?.hasUpdate" class="rail-update" :aria-label="updateTitle" :title="updateTitle" :disabled="store.updating || store.updateDownloading" @click="actions.installUpdate()">
        <svg viewBox="0 0 24 24" aria-hidden="true"><path v-if="store.updateReady && !store.updating && !store.updateDownloading" d="M20 7v5h-5M4 17v-5h5M6 7a7 7 0 0 1 12-1l2 3M4 15l2 3a7 7 0 0 0 12-1"/><path v-else d="M12 3v13m-5-5 5 5 5-5M4 17v4h16v-4"/></svg><span v-if="compactUpdateLabel" class="rail-update-label">{{ compactUpdateLabel }}</span>
      </button>
      <button data-view="settings" :aria-label="t('设置')" :title="t('设置')" :aria-pressed="store.view !== 'chat' && !SHORTCUTS.some(item => item.view === store.view)" @click="actions.setView('settings')">
        <SettingsIcon name="settings" />
        <span>{{ t('设置') }}</span>
      </button>
    </div>
  </nav>
</template>

<style scoped>
.activity-rail {
  display: grid;
  flex: none;
  width: 100%;
  padding: 0 8px 8px;
}
.activity-rail::before {
  content: "";
  margin: 0 9px 6px;
  border-top: 1px solid var(--rule-strong);
}
.rail-bottom { display: grid; }
.activity-rail button {
  display: flex;
  align-items: center;
  gap: 9px;
  min-width: 0;
  min-height: 32px;
  padding: 5px 10px;
  border: 0;
  border-radius: var(--r-sm);
  background: transparent;
  color: var(--ink-2);
  font: inherit;
  font-size: 13px;
  text-align: start;
  cursor: pointer;
}
.activity-rail button:hover, .activity-rail button[aria-pressed=true] { background: var(--hover); color: var(--ink); }
.activity-rail button:focus-visible { outline: 2px solid var(--accent); outline-offset: -2px; }
.activity-rail svg {
  width: 16px;
  height: 16px;
  flex: none;
  fill: none;
  stroke: currentColor;
  stroke-width: 1.6;
  stroke-linecap: round;
  stroke-linejoin: round;
}
.activity-rail .settings-icon { color: var(--glyph); }
.activity-rail .rail-update { color: var(--accent); background: var(--accent-soft); }
.activity-rail .rail-update:disabled { opacity: 1; cursor: progress; }
.rail-update-label { min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
</style>
