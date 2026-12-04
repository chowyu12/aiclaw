<script setup lang="ts">
import { t } from "../i18n";

defineProps<{ workspace: string; model: string }>();
const emit = defineEmits<{ workspace: []; model: [] }>();
</script>
<template>
  <section class="workspace-welcome" :aria-label="t('工作台')">
    <h1>{{ t('今天想完成什么？') }}</h1>
    <div class="welcome-context">
      <button :title="t('选择工作区')" @click="emit('workspace')">
        <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M3 6h6l2 2h10v11H3z"/></svg><span>{{ workspace }}</span>
      </button>
      <button :title="t('选择模型')" @click="emit('model')">
        <svg viewBox="0 0 24 24" aria-hidden="true"><path d="m12 3 8 5v8l-8 5-8-5V8zm-8 5 8 5 8-5m-8 5v8"/></svg><span>{{ model || t('选择模型') }}</span>
      </button>
    </div>
  </section>
</template>
<style scoped>
.workspace-welcome { width:var(--content-width); margin:0 auto 22px; display:flex; align-items:end; flex-wrap:wrap; justify-content:space-between; gap:14px; }
h1 { margin:0; color:var(--ink); font-size:clamp(28px, 3vw, 42px); line-height:1.18; font-weight:680; letter-spacing:-.045em; }
.welcome-context { display:flex; gap:6px; flex-wrap:wrap; min-width:0; max-width:100%; }
.welcome-context button { display:flex; align-items:center; gap:6px; max-width:min(100%, 24ch); padding:6px 10px; border-radius:var(--r-full); border:1px solid var(--rule); color:var(--ink-2); background:var(--surface); font:inherit; font-size:12px; cursor:pointer; }
.welcome-context span { overflow:hidden; text-overflow:ellipsis; white-space:nowrap; }
.welcome-context svg { flex:none; width:14px; height:14px; fill:none; stroke:currentColor; stroke-width:1.6; stroke-linejoin:round; }
.welcome-context button:hover { color:var(--accent); background:var(--accent-soft); }
</style>
