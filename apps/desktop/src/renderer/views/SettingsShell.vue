<script setup lang="ts">
import { defineAsyncComponent } from "vue";
import { store } from "../store";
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

/**
 * 设置几页的路由。
 *
 * 导航在左栏，不在这里——它与会话列表占同一个位置、用同一套样式，
 * 因为对用户来说那就是「这个窗口现在在看什么」的唯一一处开关。
 * 早先在顶部做过一排分栏，结果左右各有一套导航，反而要想一下该点哪边。
 */
</script>

<template>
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
</template>

<style>
.settings-content .settings-screen {
  min-width: 0;
  height: 100%;
  overflow-y: auto;
  padding: 22px clamp(16px, 2.4vw, 32px) 64px;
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
