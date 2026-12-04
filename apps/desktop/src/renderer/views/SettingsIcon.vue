<script setup lang="ts">
import { settingsIcons } from "./settings-icons";
defineProps<{ name: keyof typeof settingsIcons }>();
</script>

<template>
  <svg class="settings-icon" :data-icon="name" viewBox="0 0 24 24" aria-hidden="true"><path :d="settingsIcons[name]" /></svg>
</template>

<style scoped>
.settings-icon { flex:none; width:16px; height:16px; fill:none; stroke:currentColor; stroke-width:1.8; stroke-linecap:round; stroke-linejoin:round; }
/* Category colors inherit enough of the current theme's ink to stay legible in dark mode. */
.settings-icon { --glyph: var(--accent); }
[data-icon="theme"], [data-icon="skills"] { --glyph: color-mix(in srgb, var(--ink-2) 46%, #a372cd); }
[data-icon="providers"], [data-icon="mcp"], [data-icon="about"] { --glyph: color-mix(in srgb, var(--ink-2) 46%, #578dd5); }
[data-icon="connections"], [data-icon="usage"] { --glyph: color-mix(in srgb, var(--ink-2) 46%, #2ba687); }
[data-icon="memory"], [data-icon="schedules"], [data-icon="archived"] { --glyph: color-mix(in srgb, var(--ink-2) 46%, #c18546); }
</style>
