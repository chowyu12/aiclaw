<script setup lang="ts">
import { computed, onUnmounted, ref, watch } from "vue";
import { highlightCode } from "../code-highlight";
import { t } from "../i18n";
import CommandAction from "./CommandAction.vue";

const props = defineProps<{code: string; language: string; runnable: boolean; sessionId?: string; runKey: string}>();
const output = ref<HTMLElement>();
const copied = ref<"" | "ok" | "failed">("");
const diagramSvg = ref("");
const diagramError = ref("");
let diagramRender = 0;
let mermaidModule: typeof import("mermaid") | undefined;
let vizModule: typeof import("@viz-js/viz") | undefined;
let plantumlModule: typeof import("plantuml-rs/web") | undefined;
let vegaModule: typeof import("vega") | undefined;
let vegaLiteModule: typeof import("vega-lite") | undefined;
let reset: ReturnType<typeof setTimeout> | undefined;
const language = computed(() => props.language.toLowerCase() || (props.runnable ? "bash" : ""));
const diagramLanguages = new Set(["mermaid", "mmd", "plantuml", "puml", "dot", "graphviz", "vega-lite", "vegalite", "vl"]);
const isDiagram = computed(() => diagramLanguages.has(language.value));
const label = computed(() => ({sh: "Bash", bash: "Bash", zsh: "Zsh", shell: "Shell", console: "Terminal", terminal: "Terminal", powershell: "PowerShell", pwsh: "PowerShell", cmd: "CMD", python: "Python", py: "Python", javascript: "JavaScript", js: "JavaScript", typescript: "TypeScript", ts: "TypeScript", json: "JSON", html: "HTML", css: "CSS", sql: "SQL", go: "Go", mermaid: "Mermaid", mmd: "Mermaid", plantuml: "PlantUML", puml: "PlantUML", dot: "Graphviz", graphviz: "Graphviz", "vega-lite": "Vega-Lite", vegalite: "Vega-Lite", vl: "Vega-Lite"})[language.value] ?? (props.language || t("代码")));
const highlighted = computed(() => highlightCode(props.code, language.value));

async function renderDiagram(): Promise<void> {
  const serial = ++diagramRender;
  diagramSvg.value = "";
  diagramError.value = "";
  if (!isDiagram.value || !props.code.trim()) return;
  try {
    let svg: string;
    if (["mermaid", "mmd"].includes(language.value)) {
      mermaidModule ??= await import("mermaid");
      if (serial !== diagramRender) return;
      const dark = document.documentElement.dataset.theme === "dark" || document.documentElement.dataset.theme === "modern";
      mermaidModule.default.initialize({
        startOnLoad: false,
        securityLevel: "strict",
        theme: dark ? "dark" : "default",
        flowchart: { useMaxWidth: true },
      });
      svg = (await mermaidModule.default.render(`aiclaw-mermaid-${serial}`, props.code)).svg;
    } else if (["dot", "graphviz"].includes(language.value)) {
      vizModule ??= await import("@viz-js/viz");
      const viz = await vizModule.instance();
      svg = viz.renderString(props.code, { format: "svg" });
    } else if (["plantuml", "puml"].includes(language.value)) {
      plantumlModule ??= await import("plantuml-rs/web");
      await plantumlModule.default();
      const source = /@start\w+/i.test(props.code) ? props.code : `@startuml\n${props.code}\n@enduml`;
      svg = plantumlModule.render(source);
    } else {
      vegaModule ??= await import("vega");
      vegaLiteModule ??= await import("vega-lite");
      const spec = JSON.parse(props.code) as import("vega-lite").TopLevelSpec;
      if (containsRemoteUrl(spec)) throw new Error("Vega-Lite 仅支持内嵌数据");
      const compiled = vegaLiteModule.compile(spec).spec;
      const view = new vegaModule.View(vegaModule.parse(compiled), { renderer: "svg" }).initialize();
      try { svg = await view.toSVG(); } finally { view.finalize(); }
    }
    if (serial === diagramRender) diagramSvg.value = svg;
  } catch {
    if (serial === diagramRender) diagramError.value = t("图表语法无法渲染，已保留原始代码");
  }
}

function containsRemoteUrl(value: unknown): boolean {
  if (Array.isArray(value)) return value.some(containsRemoteUrl);
  if (!value || typeof value !== "object") return false;
  return Object.entries(value).some(([key, child]) => key === "url" || containsRemoteUrl(child));
}
watch([() => props.code, () => props.language], renderDiagram, { immediate: true });
async function copy(): Promise<void> {
  try { copied.value = await window.aiclaw.clipboard.write(props.code) ? "ok" : "failed"; }
  catch { copied.value = "failed"; }
  clearTimeout(reset);
  reset = setTimeout(() => { copied.value = ""; }, 2000);
}
onUnmounted(() => clearTimeout(reset));
</script>

<template>
  <section class="code-panel" :class="{ runnable }" :data-language="language" :aria-label="label">
    <header class="code-toolbar">
      <span class="code-language"><svg viewBox="0 0 20 20" aria-hidden="true"><path d="m6 6-4 4 4 4m8-8 4 4-4 4m-3-10-2 12" /></svg>{{ label }}</span>
      <span class="code-actions">
        <CommandAction v-if="runnable && sessionId" :command="code" :session-id="sessionId" :run-key="runKey" :output-target="output" />
        <button class="code-copy" type="button" :title="t(copied === 'ok' ? '已复制' : copied === 'failed' ? '复制失败' : '复制代码')" :aria-label="t(copied === 'ok' ? '已复制' : copied === 'failed' ? '复制失败' : '复制代码')" @click="copy">
          <svg v-if="copied === 'ok'" viewBox="0 0 20 20" aria-hidden="true"><path d="m4 10 4 4 8-8" /></svg>
          <svg v-else viewBox="0 0 20 20" aria-hidden="true"><rect x="7" y="6" width="9" height="11" rx="2" /><path d="M12 6V5a2 2 0 0 0-2-2H5a2 2 0 0 0-2 2v7a2 2 0 0 0 2 2h2" /></svg>
        </button>
        <span v-if="copied" class="copy-feedback" role="status">{{ t(copied === 'ok' ? '已复制' : '复制失败') }}</span>
      </span>
    </header>
    <div v-if="diagramSvg" class="diagram-stage" role="img" :aria-label="label" v-html="diagramSvg" />
    <template v-else>
      <p v-if="diagramError" class="diagram-error">{{ diagramError }}</p>
      <pre class="code-source"><code v-html="highlighted" /></pre>
    </template>
    <div ref="output" class="code-terminal" />
  </section>
</template>

<style scoped>
.code-panel { --code-keyword: #8451bc; --code-number: #996515; --code-title: #2869a3; min-width: 0; overflow: hidden; border: 1px solid var(--rule); border-radius: 16px; background: var(--surface-2); color: var(--ink); }
.code-toolbar { display: flex; align-items: center; justify-content: space-between; gap: 12px; min-height: 44px; padding: 6px 14px; font: 12px var(--ui-font); }
.code-language,.code-actions { display: flex; align-items: center; gap: 10px; min-width: 0; }
.code-language { overflow-wrap: anywhere; }
svg { width: 16px; height: 16px; flex: none; fill: none; stroke: currentColor; stroke-width: 1.4; stroke-linecap: round; stroke-linejoin: round; }
.code-copy { display: inline-flex; align-items: center; justify-content: center; flex: none; width: 28px; height: 28px; padding: 0; border: 0; border-radius: 6px; background: transparent; color: var(--ink-2); cursor: pointer; }
.code-copy:hover { background: var(--hover); color: var(--ink); }
.code-copy:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
.copy-feedback { font-size: 11px; color: var(--muted); }
.code-panel pre.code-source { margin: 0; padding: 4px 18px 16px; border: 0; border-radius: 0; background: transparent; overflow-x: auto; tab-size: 4; line-height: 1.65; }
.code-panel .code-source code { padding: 0; border: 0; background: transparent; color: inherit; font: 12px/1.65 var(--mono); white-space: pre; }
.code-terminal:empty { display: none; }
.diagram-stage { overflow: auto; padding: 18px; background: var(--surface-2); }
.diagram-stage :deep(svg) { display: block; max-width: 100%; height: auto; margin: 0 auto; }
.diagram-error { margin: 0; padding: 10px 18px 0; color: var(--danger, #b43c3c); font-size: 12px; }
.code-source :deep(.hljs-keyword),.code-source :deep(.hljs-selector-tag),.code-source :deep(.hljs-built_in) { color: var(--code-keyword); }
.code-source :deep(.hljs-string),.code-source :deep(.hljs-attr) { color: var(--accent); }
.code-source :deep(.hljs-number),.code-source :deep(.hljs-literal) { color: var(--code-number); }
.code-source :deep(.hljs-comment) { color: var(--muted); }
.code-source :deep(.hljs-title) { color: var(--code-title); }
:global(html[data-theme="dark"] .code-panel),:global(html[data-theme="modern"] .code-panel) { --code-keyword: #c7a6ef; --code-number: #dfbd76; --code-title: #84bcec; }
@media (max-width: 640px) { .code-toolbar { padding-inline: 10px; } .code-panel pre.code-source { padding-inline: 12px; } .copy-feedback { display: none; } }
</style>
