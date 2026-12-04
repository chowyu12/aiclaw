<script setup lang="ts">
import SettingsIcon from "./SettingsIcon.vue";
import type { settingsIcons } from "./settings-icons";
defineProps<{ icon: keyof typeof settingsIcons; title: string }>();
</script>

<template>
  <header class="settings-heading">
    <div class="heading-row">
      <div class="heading-title"><SettingsIcon :name="icon" /><h2>{{ title }}</h2></div>
      <div v-if="$slots.actions" class="heading-actions"><slot name="actions" /></div>
    </div>
    <div v-if="$slots.default" class="heading-description"><slot /></div>
  </header>
</template>

<style scoped>
.settings-heading { display:flex; flex-direction:column; align-items:stretch; gap:8px; border-bottom:1px solid var(--rule-strong); padding-bottom:15px; }
.heading-row,.heading-title,.heading-actions { display:flex; align-items:center; }
.heading-row { justify-content:space-between; flex-wrap:wrap; gap:10px 18px; }
.heading-title { gap:10px; min-height:34px; }
.heading-title .settings-icon { width:36px; height:36px; padding:8px; box-sizing:border-box; border-radius:11px; color:var(--glyph); background:color-mix(in srgb, var(--glyph) 12%, transparent); }
.heading-title h2 { margin:0; color:var(--ink); font-size:21px; font-weight:650; line-height:1.25; letter-spacing:-.025em; }
.heading-actions { flex-wrap:wrap; gap:6px; }
.heading-description { color:var(--ink-2); font-size:13px; line-height:1.6; }
.heading-description:empty { display:none; }
</style>
