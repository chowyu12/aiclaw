<script setup lang="ts">
import { defineAsyncComponent, onMounted, onBeforeUnmount, ref, watch } from "vue";
import { actions, store } from "../store";
const ThemeView = defineAsyncComponent(() => import("./ThemeView.vue"));
const SettingsView = defineAsyncComponent(() => import("./SettingsView.vue"));
const ProvidersView = defineAsyncComponent(() => import("./ProvidersView.vue"));
const PluginsView = defineAsyncComponent(() => import("./PluginsView.vue"));
const SearchEnginesView = defineAsyncComponent(() => import("./SearchEnginesView.vue"));
const McpView = defineAsyncComponent(() => import("./McpView.vue"));
const MemoryView = defineAsyncComponent(() => import("./MemoryView.vue"));
const SkillsView = defineAsyncComponent(() => import("./SkillsView.vue"));
const UsageView = defineAsyncComponent(() => import("./UsageView.vue"));
const SchedulesView = defineAsyncComponent(() => import("./SchedulesView.vue"));
const AboutView = defineAsyncComponent(() => import("./AboutView.vue"));
const ArchivedView = defineAsyncComponent(() => import("./ArchivedView.vue"));

import { t } from "../i18n";
import { navigationGroups } from "../settings-navigation";

const dialog = ref<HTMLDialogElement>();
const body = ref<HTMLElement>();
function close(): void { actions.setView("chat"); }
onMounted(() => dialog.value?.showModal());
onBeforeUnmount(() => dialog.value?.close());
watch(() => store.view, () => { if (body.value) body.value.scrollTop = 0; });
</script>

<template>
  <dialog ref="dialog" class="settings-dialog" :aria-label="t('设置')" @cancel.prevent="close">
    <div class="settings-layout">
      <nav class="settings-navigation" :aria-label="t('设置')">
        <div class="settings-navigation-title">{{ t("设置") }}</div>
        <div v-for="group in navigationGroups" :key="group.label" class="settings-group">
          <h2 v-if="group.label">{{ group.label }}</h2>
          <button v-for="item in group.items" :key="item.id" type="button"
            :aria-current="store.view === item.id ? 'page' : undefined" @click="actions.setView(item.id)">
            {{ item.label }}
          </button>
        </div>
      </nav>
      <div class="settings-body">
        <header class="settings-dialog-toolbar">
          <button type="button" autofocus class="settings-close" :aria-label="t('关闭')" @click="close">×</button>
        </header>
        <div ref="body" class="settings-content">
          <div v-if="store.error" class="error-bar" role="alert">
            <span>{{ store.error }}</span>
            <button @click="actions.clearError()">{{ t("知道了") }}</button>
          </div>
          <SettingsView v-if="store.view === 'settings'" />
          <ThemeView v-else-if="store.view === 'theme'" />
          <ProvidersView v-else-if="store.view === 'providers'" />
          <SearchEnginesView v-else-if="store.view === 'search'" />
          <PluginsView v-else-if="store.view === 'plugins' || store.view === 'connections'" :key="store.view" :connections-only="store.view === 'connections'" />
          <McpView v-else-if="store.view === 'mcp'" />
          <SkillsView v-else-if="store.view === 'skills'" />
          <MemoryView v-else-if="store.view === 'memory'" />
          <UsageView v-else-if="store.view === 'usage'" />
          <SchedulesView v-else-if="store.view === 'schedules'" />
          <ArchivedView v-else-if="store.view === 'archived'" />
          <AboutView v-else-if="store.view === 'about'" />
        </div>
      </div>
    </div>
  </dialog>
</template>

<style>
.settings-dialog {
  width: min(1060px, calc(100vw - 40px));
  height: min(780px, calc(100vh - 52px));
  max-width: none;
  max-height: none;
  padding: 0;
  border: 1px solid var(--rule);
  border-radius: 19px;
  background: var(--surface);
  color: var(--ink);
  overflow: hidden;
  box-shadow: 0 22px 72px #10152445;
}
.inset-window-controls .settings-dialog { max-height: calc(100vh - 88px); }
.settings-dialog::backdrop { background: #11182766; }
.settings-layout { display: grid; grid-template-columns: clamp(152px, 22%, 218px) minmax(0, 1fr); height: 100%; }
.settings-navigation { overflow: auto; padding: 20px 12px; background: var(--sidebar); border-inline-end: 1px solid var(--rule); }
.settings-navigation-title { padding: 0 10px 12px; font-size: 15px; font-weight: 650; }
.settings-group + .settings-group { margin-top: 17px; }
.settings-group h2 { margin: 0 10px 5px; color: var(--muted); font-size: 11px; font-weight: 550; }
.settings-group button { display: block; width: 100%; padding: 8px 10px; text-align: start; color: var(--ink); border: 0; border-radius: 8px; background: none; font: inherit; cursor: pointer; }
.settings-group button:hover { background: var(--hover); }
.settings-group button[aria-current] { background: var(--accent-soft); color: var(--accent); font-weight: 600; }
.settings-body { display: flex; flex-direction: column; min-width: 0; min-height: 0; }
.settings-dialog-toolbar { display: flex; justify-content: end; padding: 10px 14px 0; }
.settings-close { width: 32px; height: 32px; border: 0; border-radius: 8px; color: var(--muted); background: none; font: 23px/1 system-ui; cursor: pointer; }
.settings-close:hover { color: var(--ink); background: var(--hover); }
.settings-content { flex: 1; min-height: 0; overflow: auto; }
.settings-content .error-bar { display: flex; justify-content: space-between; gap: 12px; padding: 10px 18px; color: var(--danger); }
@media (max-width: 620px) {
  .settings-dialog { width: calc(100vw - 16px); height: calc(100vh - 24px); }
  .settings-layout { grid-template-columns: minmax(105px, 28%) minmax(0, 1fr); }
  .settings-navigation { padding-inline: 6px; }
}

.settings-content .settings-screen {
  min-width: 0;
  padding: 12px clamp(14px, 4vw, 56px) 42px;
  box-sizing: border-box;
}
.settings-screen > section, .settings-screen > .settings-heading {
  max-width: 880px;
  margin-inline: auto;
}
.settings-screen > .settings-heading { margin-bottom: 18px; }
.settings-screen .disclosure-icon { width: 12px; height: 12px; }
.settings-screen button[aria-expanded="true"] > .disclosure-icon { transform: rotate(90deg); }
.settings-screen .card-head .toggle { flex-direction: row; }
.settings-screen .card-head .icon { display: inline-grid; place-items: center; }
.settings-screen .settings-empty-state {
  padding: 16px;
  border: 1px dashed var(--rule-strong);
  border-radius: var(--r-lg);
  background: var(--surface);
}
</style>
