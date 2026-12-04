<script setup lang="ts">
import SettingsHeading from "./SettingsHeading.vue";
import { computed, onMounted, ref, watch } from "vue";
import type { ReleaseHistory, ReleaseNote } from "../../main/release-notes";
import { actions, store } from "../store";
import { renderMarkdown } from "../markdown";
import { t } from "../i18n";

const version = ref("");
const versionError = ref(false);
const releases = ref<ReleaseNote[]>([]);
const loading = ref(true);
const historyStatus = ref<ReleaseHistory["status"]>("ok");
const retryAt = ref(0);
const retryTime = computed(() => retryAt.value ? new Date(retryAt.value).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }) : "");
watch(retryAt, (deadline, _, onCleanup) => {
  if (!deadline) return;
  const timer = setTimeout(() => { retryAt.value = 0; }, Math.max(0, deadline - Date.now()));
  onCleanup(() => clearTimeout(timer));
});
const checking = ref(false);
const updateBusy = computed(() => store.updating || store.updateDownloading);
const updateStage = computed(() => {
  if (store.updatePhase === "checking") return t("检查中…");
  if (store.updatePhase === "verifying") return t("校验中…");
  if (store.updatePhase === "installing") return t("安装中…");
  if (store.updateProgress >= 0) return t("下载 {percent}%", { percent: store.updateProgress });
  return store.updateReceived > 0 ? t("下载 {size} MB", { size: (store.updateReceived / 1048576).toFixed(1) }) : t("连接中…");
});
async function loadReleases(): Promise<void> {
  loading.value = true;
  try {
    const history = await window.aiclaw.update.releases() as ReleaseHistory;
    releases.value = history.notes;
    historyStatus.value = history.status;
    retryAt.value = history.retryAt ?? 0;
  } catch {
    historyStatus.value = "unavailable";
  }
  finally { loading.value = false; }
}
async function checkUpdate(): Promise<void> {
  checking.value = true;
  try { await actions.checkUpdate(); }
  finally { checking.value = false; }
}
onMounted(() => {
  void window.aiclaw.update.version().then(value => { version.value = String(value); }).catch(() => { versionError.value = true; });
  void loadReleases();
});
</script>

<template>
  <div class="about-view settings-screen">
    <SettingsHeading icon="about" :title="t('关于')" />
    <section>
      <div class="version-row">
        <div><span class="label">{{ t("当前版本") }}</span><strong>{{ version || (versionError ? t("版本信息获取失败") : "…") }}</strong></div>
        <div class="update-actions">
          <button v-if="store.update?.hasUpdate" class="install-update" :disabled="updateBusy" @click="actions.installUpdate()">{{ updateBusy ? updateStage : store.updateReady ? t("重启更新") : (store.update.installLabel || t("更新到 {version}", { version: store.update.latest })) }}</button>
          <button class="check-update" :disabled="checking || updateBusy" @click="checkUpdate">{{ checking ? t("正在检查…") : t("检查更新") }}</button>
        </div>
      </div>
      <p v-if="store.update?.error" class="muted">{{ t("暂时无法检查更新") }}：{{ store.update.error }}</p>
      <p v-else-if="store.update?.hasUpdate" class="muted">{{ t("发现新版本 {version}", { version: store.update.latest }) }}</p>
      <p v-else-if="store.update" class="muted">{{ t("当前已是最新版本") }}</p>
      <div v-if="store.update?.hasUpdate && updateBusy" class="update-progress" role="status">
        <span>{{ updateStage }}</span>
        <progress v-if="store.updatePhase === 'downloading'" :value="store.updateProgress >= 0 ? store.updateProgress : undefined" max="100" :aria-label="updateStage"></progress>
      </div>
    </section>
    <section>
      <header><h2>{{ t("更新日志") }}</h2></header>
      <p v-if="loading" class="muted" role="status">{{ t("正在加载更新日志…") }}</p>
      <div v-else-if="historyStatus !== 'ok'" class="release-error" role="status">
        <span>{{ historyStatus === 'limited' ? t("GitHub 请求已达限额") : t("暂时无法加载更新日志") }}</span>
        <span v-if="releases.length">{{ t("正在显示上次读取的日志") }}</span>
        <span v-if="retryTime">{{ t("{time} 后可重试", { time: retryTime }) }}</span>
        <button v-else @click="loadReleases">{{ t("重试") }}</button>
        <a href="https://github.com/chowyu12/aiclaw/releases" target="_blank" rel="noopener noreferrer">{{ t("查看发布页") }}</a>
      </div>
      <p v-else-if="!releases.length" class="muted">{{ t("暂无已发布的更新日志") }}</p>
      <article v-for="release in releases" :key="release.tag" class="release">
        <div class="release-header"><strong>{{ release.tag }}</strong><time :datetime="release.publishedAt">{{ release.publishedAt.slice(0, 10) }}</time><a :href="release.url" target="_blank" rel="noopener noreferrer">{{ t("查看发布页") }}</a></div>
        <div v-if="release.body" class="release-body prose" v-html="renderMarkdown(release.body)"></div>
        <p v-else class="muted">{{ t("暂无更新说明") }}</p>
      </article>
    </section>
  </div>
</template>

<style scoped>
section { display: flex; flex-direction: column; gap: 16px; margin: 0 auto 18px; padding: 20px 22px; border: 1px solid var(--rule); border-radius: var(--r-lg); background: var(--surface); box-shadow: var(--shadow-1); }
h2 { margin: 0; font-size: 15px; }
.version-row, .release-header, .release-error { display: flex; align-items: center; gap: 12px; flex-wrap: wrap; }
.version-row { justify-content: space-between; }
.version-row > div:not(.update-actions) { display: flex; flex-direction: column; gap: 5px; }
.update-actions { display: flex; gap: 8px; flex-wrap: wrap; }
.install-update { color: var(--accent); }
.update-progress { display: flex; flex-direction: column; gap: 8px; color: var(--muted); font-size: 12px; }
.update-progress progress { width: 100%; height: 5px; accent-color: var(--accent); }
.label, .muted, time { color: var(--muted); font-size: 12px; }
.muted { margin: 0; }
button { min-height: 34px; padding: 7px 12px; border: 1px solid var(--rule); border-radius: 8px; background: var(--surface); color: var(--ink); cursor: pointer; font: inherit; font-size: 13px; }
button:hover:not(:disabled) { border-color: var(--accent); }
button:disabled { opacity: .55; cursor: wait; }
button:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
.release + .release { border-top: 1px solid var(--rule); padding-top: 16px; }
.release-header strong { font-size: 14px; }
.release-header a { margin-left: auto; color: var(--accent); font-size: 12px; }
.release-body { font-size: 13px; overflow-wrap: anywhere; }
@media (max-width: 500px) { .about-view { padding: 18px 16px 48px; } section { padding: 18px; } }
</style>
