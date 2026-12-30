<script setup lang="ts">
import { computed, ref, onMounted, onUnmounted } from "vue";
import type { ComputerDiagnostics } from "../../shared/computer-control";
import { actions, store } from "../store";
import { describeError } from "../errors";
import { t } from "../i18n";
defineProps<{ compact?: boolean; badge?: boolean }>();
const freefall = import.meta.env.MODE === "tauri";
const diagnostics = ref<ComputerDiagnostics | null>(null);
const checking = ref(false);
const error = ref("");
const connection = computed(() => {
  if (!diagnostics.value) return t("待检查");
  if (diagnostics.value.loaded && !diagnostics.value.available) return t("待授权");
  if (!diagnostics.value.available) return t("不可用");
  return t("已就绪");
});
const mode = computed(() => {
  if (store.computer.mode === "paused") return t("已暂停");
  if (store.computer.mode === "stopped") return t("已停止");
  return freefall ? connection.value : t("可操作");
});
const displayMode = computed(() => freefall && store.computer.mode === 'ready' && !diagnostics.value?.available ? 'unknown' : store.computer.mode);
function permission(value: boolean | null | undefined): string {
  return value === true ? t("已允许") : value === false ? t("未允许") : t("待检查");
}
async function check(setup = false): Promise<void> {
  if (checking.value) return;
  checking.value = true; error.value = "";
  try {
    diagnostics.value = await (setup ? window.aiclaw.computer.setupPermissions() : window.aiclaw.computer.diagnose()) as ComputerDiagnostics;
  } catch (reason) { diagnostics.value = null; error.value = describeError(reason); }
  finally { checking.value = false; }
}
let timer: ReturnType<typeof setInterval> | undefined;
function refresh() {
  if (freefall && !document.hidden) void check();
}
onMounted(() => {
  if (!freefall) return;
  void check();
  timer = setInterval(refresh, 3000);
  window.addEventListener("focus", refresh);
  document.addEventListener("visibilitychange", refresh);
});
onUnmounted(() => {
  clearInterval(timer);
  window.removeEventListener("focus", refresh);
  document.removeEventListener("visibilitychange", refresh);
});
</script>

<template>
  <span v-if="badge" class="computer-mode" :data-mode="displayMode" role="status"><span class="computer-mode-dot" aria-hidden="true"></span>{{ mode }}</span>
  <section v-else class="computer-settings" :class="{ compact }">
    <header class="computer-settings-header">
      <div class="computer-settings-heading">
        <h2>{{ t("桌面控制") }}<span v-if="freefall && !compact"> · Freefall</span></h2>
      </div>
      <span class="computer-mode" :data-mode="displayMode"><span class="computer-mode-dot" aria-hidden="true"></span>{{ mode }}</span>
    </header>
    <div v-if="!compact" class="computer-setting-actions">
      <button v-if="store.computer.mode === 'ready'" @click="actions.controlComputer('pause')">{{ t("暂停桌面操作") }}</button>
      <button v-else @click="actions.controlComputer('resume')">{{ t("恢复桌面操作") }}</button>
      <button v-if="store.computer.mode !== 'stopped'" @click="actions.controlComputer('stop')">{{ t("停止桌面操作") }}</button>
    </div>
    <dl v-if="!freefall || (diagnostics?.platform === 'darwin' && diagnostics.loaded)" class="computer-status-list">
      <div v-if="!freefall"><dt>{{ t("运行状态") }}</dt><dd :data-state="diagnostics ? (diagnostics.available ? 'ok' : 'error') : 'unknown'">{{ connection }}</dd></div>
      <div><dt>{{ t("辅助功能") }}</dt><dd :data-state="diagnostics?.accessibility == null ? 'unknown' : diagnostics.accessibility ? 'ok' : 'error'">{{ permission(diagnostics?.accessibility) }}</dd></div>
      <div><dt>{{ t("屏幕访问") }}</dt><dd :data-state="diagnostics?.screenCapture == null ? 'unknown' : diagnostics.screenCapture ? 'ok' : 'error'">{{ permission(diagnostics?.screenCapture) }}</dd></div>
    </dl>
    <p v-if="diagnostics?.message && !error" class="computer-diagnostic-message" role="status">{{ t(diagnostics.message) }}</p>
    <p v-if="error" class="computer-diagnostic-error" role="alert">{{ error }}</p>
    <div v-if="!freefall || (diagnostics?.platform === 'darwin' && diagnostics.loaded && !diagnostics.available)" class="computer-setting-actions">
      <button v-if="!freefall" :disabled="checking" @click="check()">{{ checking ? t("正在检查…") : t("检查状态") }}</button>
      <button v-if="diagnostics?.platform === 'darwin'" :disabled="checking" @click="check(true)">{{ t("打开授权引导") }}</button>
    </div>
    <p v-if="freefall" class="computer-settings-note">{{ t("请给 AIClaw 授权。单次读取的画面会发送给模型并保存在会话中。委托任务会逐次请求读取和操作批准，画面发送给当前模型，不写入会话历史。") }}</p>
    <p v-else class="computer-settings-note">{{ t("在「插件」中启用桌面操作。系统权限仍需你手动确认。") }}</p>
  </section>
</template>

<style scoped>
.computer-settings.compact { padding: 12px 0 0; gap: 10px; display: flex; flex-direction: column; }
.compact h2 { font-size: 13px; }
.computer-settings { padding: 22px; gap: 18px; }
.computer-settings-header { display: flex; flex-direction: row; align-items: flex-start; justify-content: space-between; gap: 16px; }
.computer-settings-heading { min-width: 0; }
h2 { margin: 0; color: var(--ink); font-size: 15px; font-weight: 650; }
p { margin: 0; color: var(--muted); font-size: 12px; line-height: 1.6; }
.computer-settings-heading p { margin-top: 6px; }
.computer-mode { display: inline-flex; flex: none; align-items: center; gap: 6px; padding: 5px 9px; border: 1px solid var(--rule); border-radius: 999px; background: var(--surface-2); color: var(--ink-2); font-size: 12px; line-height: 1; }
.computer-mode-dot { width: 6px; height: 6px; border-radius: 50%; background: var(--muted); }
.computer-mode[data-mode="ready"] .computer-mode-dot { background: var(--ok); }
.computer-mode[data-mode="stopped"] .computer-mode-dot { background: var(--danger); }
.computer-setting-actions { display: flex; gap: 8px; flex-wrap: wrap; }
button { min-height: 34px; padding: 7px 12px; border: 1px solid var(--rule); border-radius: 8px; background: var(--surface); color: var(--ink); cursor: pointer; font: inherit; font-size: 13px; transition: border-color .15s, background .15s; }
button:disabled { opacity: .55; cursor: default; }
button:hover:not(:disabled) { border-color: var(--accent); background: var(--surface-2); }
button:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
.computer-status-list { display: grid; gap: 0; margin: 0; padding: 2px 12px; border: 1px solid var(--rule); border-radius: 10px; background: var(--surface-2); font-size: 13px; }
.computer-status-list div { display: flex; align-items: center; justify-content: space-between; gap: 12px; min-height: 38px; }
.computer-status-list div + div { border-top: 1px solid var(--rule); }
dt { color: var(--muted); }
dd { margin: 0; color: var(--ink-2); text-align: right; }
dd[data-state="ok"] { color: var(--ok); }
dd[data-state="error"], .computer-diagnostic-error { color: var(--danger, #c43e3e); }
.computer-settings-note { padding-top: 2px; }
@media (max-width: 500px) {
  .computer-settings { padding: 18px; }
  .computer-settings-header { flex-wrap: wrap; }
}
</style>
