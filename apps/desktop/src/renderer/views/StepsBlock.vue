<script setup lang="ts">
import { computed, reactive } from "vue";
import { actions } from "../store";
import { describeError } from "../errors";
import { locale, t } from "../i18n";
import { turnTiming } from "../turn-timing";
import type { Turn } from "../turns";

/** Expandable technical details shared by activity summaries and the full execution log. */

const props = defineProps<{
  turn: Turn;
  sessionId?: string;
  open: boolean;
  /** 折叠条上的那行字，由 ChatView 按当轮状态算好传进来。 */
  summary: string;
  /** 这一轮正在跑：折叠条点亮。原来靠 summary 以「执行中」开头来判断，翻译之后就不成立了。 */
  live?: boolean;
  /** A sole thinking status uses the parent toggle; details remain available. */
  hideHeader?: boolean;
}>();

defineEmits<{ toggle: [] }>();
const timing = computed(() => turnTiming(props.turn.steps));
const phases = [ ['preparation','请求前准备'], ['waiting','等待模型首字节'], ['model','模型生成'], ['tool','工具执行（含编排）'], ['approval','等待人工确认'], ['save','保存会话'], ['other','其他间隔'] ] as const;

function stepLabel(kind: "llm" | "tool" | "notice"): string {
  // 与旁边的 "llm" 一样用小写短标签；词典里的「工具」是页面标题用的 "Tools"。
  if (kind === "tool") return locale.value === "en" ? "tool" : "工具";
  if (kind === "notice") return t("提示");
  return "llm";
}

/**
 * 产出物（生成的图、合成的语音）的内容，按路径缓存。
 *
 * 展开那一步才去读：一轮里可能生成好几张图，全都预加载会让时间线一次吃下
 * 几十兆 data URL。读失败只在那一条旁边写一句——一张显示不出来的图不该
 * 盖住正在进行的对话。
 */
const media = reactive<Record<string, { dataUrl?: string; kind?: string; error?: string }>>({});

function loadArtifacts(step: { artifacts?: readonly string[] }): void {
  for (const path of step.artifacts ?? []) {
    if (media[path] || !/\.(png|jpe?g|webp|gif|mp3|wav|ogg|m4a|aac|flac)$/i.test(path)) continue;
    media[path] = {};
    void actions
      .readMedia(path, props.sessionId)
      .then((file) => {
        media[path] = { dataUrl: file.dataUrl, kind: file.kind };
      })
      .catch((error) => {
        media[path] = { error: describeError(error) };
      });
  }
}

/** 耗时按量级换单位：毫秒级的东西写成 0.02 s 读不出快慢。 */
function formatDuration(ms: number | undefined): string {
  if (ms === undefined) return "";
  if (ms < 1000) return `${ms} ms`;
  return `${(ms / 1000).toFixed(2)} s`;
}

/** 超过千的 token 数压成 K：8010 看着像个时间戳。 */
function formatTokens(tokens: number | undefined): string {
  if (!tokens) return "";
  return tokens >= 1000 ? `${(tokens / 1000).toFixed(2)}K tokens` : `${tokens} tokens`;
}

function formatTime(ms: number | undefined): string {
  if (!ms) return "";
  const at = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${pad(at.getHours())}:${pad(at.getMinutes())}:${pad(at.getSeconds())}`;
}

/** llm 步骤的第二行：R1 · TTFT 1.8s · 思考 526ms · 2 工具调用 */
function llmSubline(step: Turn["steps"][number]): string {
  const parts: string[] = [];
  if (step.round) parts.push(`R${step.round}`);
  if (step.preparationMs !== undefined) parts.push(t("请求前准备 {time}", { time: formatDuration(step.preparationMs) }));
  if (step.firstByteMs !== undefined) parts.push(t("模型首包 {time}", { time: formatDuration(step.firstByteMs) }));
  else if (step.ttftMs) parts.push(`TTFT ${formatDuration(step.ttftMs)}`);
  if (step.thinkMs) parts.push(t("思考 {time}", { time: formatDuration(step.thinkMs) }));
  if (step.toolCalls) parts.push(t("{n} 工具调用", { n: step.toolCalls }));
  return parts.join(" · ");
}
</script>

<template>
  <div class="steps">
    <button v-if="!hideHeader" class="steps-head" :class="{ live: !!live }" :aria-expanded="open" @click="$emit('toggle')">
      <svg v-if="turn.steps.some(step => step.step === 'tool')" class="activity-icon" viewBox="0 0 16 16" aria-hidden="true">
        <path d="M10 2a4 4 0 0 0-4.7 5L2 10.3a2 2 0 0 0 2.8 2.8L8.2 10A4 4 0 0 0 14 5.4l-2.5 2.1-2.2-2.2L11.4 3A4 4 0 0 0 10 2Z" />
      </svg>
      <span class="steps-summary">{{ summary }}<template v-if="live && turn.steps.at(-1)?.progress"> · {{ turn.steps.at(-1)?.progress }}</template></span>
      <span class="chev" :class="{ open }" aria-hidden="true">›</span>
    </button>

    <div v-if="open" class="steps-body">
      <details v-if="timing.total > 0" class="turn-timing">
        <summary>{{ t('耗时诊断') }} · {{ formatDuration(timing.total) }}</summary>
        <div v-for="[phase,label] in phases" :key="phase"><span>{{ t(label) }}</span><span>{{ formatDuration(timing.totals[phase]) }}</span></div>
        <small>{{ t('按已记录阶段的墙钟时间计算，重叠步骤只计一次。') }}</small>
      </details>
      <details v-for="step in turn.steps" :key="step.id" class="step" :data-history-item="step.callId || step.id" :data-state="step.state" :data-nested="!!step.parentId">
        <summary @click="loadArtifacts(step)">
          <div class="row">
            <span class="dot" :data-state="step.state" aria-hidden="true"><svg v-if="step.state === 'done'" viewBox="0 0 12 12"><path d="m2.5 6 2.3 2.3 4.7-5"/></svg><span v-else-if="step.state === 'failed'">×</span></span>
            <span class="kind" :data-kind="step.step">{{ stepLabel(step.step) }}</span>
            <span v-if="step.seq" class="seq">{{ step.seq }}</span>
            <span class="name">{{ step.title }}<template v-if="step.state === 'running' && step.progress"> · {{ step.progress }}</template></span>
            <span v-if="step.durationMs !== undefined" class="pill">
              {{ formatDuration(step.durationMs) }}
            </span>
            <span v-if="step.startedAt" class="at">{{ formatTime(step.startedAt) }}</span>
            <span v-if="step.tokens" class="at">{{ formatTokens(step.tokens) }}</span>
          </div>
          <!-- 这一行常驻，不藏在展开里：TTFT 与推理耗时正是「这一轮慢在
               哪儿」的答案，要展开才看得到就等于没给。 -->
          <div v-if="step.step === 'llm' && llmSubline(step)" class="subline">
            {{ llmSubline(step) }}
          </div>
        </summary>
        <pre v-if="step.detail" class="step-detail">{{ step.detail }}</pre>
        <div v-for="(content, index) in step.content?.filter(item => item.type === 'image' && item.url.startsWith('data:image/')) ?? []" :key="index" class="artifact">
          <button type="button" class="image-preview" :aria-label="t('查看大图')"><img :src="content.url" :alt="content.hint || 'Tool image'" /></button>
        </div>

        <!-- 产出物：生成的图直接画出来、语音给个播放器。只显示不算完——
             点一下能在访达里打开，用户要的往往是那个文件本身。 -->
        <div v-for="path in step.artifacts ?? []" :key="path" class="artifact">
          <button v-if="media[path]?.kind === 'image'" type="button" class="image-preview" :aria-label="t('查看大图')">
            <img :src="media[path]!.dataUrl" :alt="path" />
          </button>
          <audio v-else-if="media[path]?.kind === 'audio'" :src="media[path]!.dataUrl" controls />
          <p v-else-if="media[path]?.error" class="artifact-note bad">{{ media[path]!.error }}</p>
          <p v-else-if="media[path]" class="artifact-note">{{ t("正在读取…") }}</p>
          <button class="artifact-path" @click="actions.openFile(path)">{{ path }}</button>
        </div>
      </details>
    </div>
  </div>
</template>

<style scoped>
.turn-timing{padding:8px 10px;margin-bottom:8px;border:1px solid var(--rule);border-radius:8px;font-size:12px}.turn-timing>div{display:flex;justify-content:space-between;gap:12px;padding:3px 0}.turn-timing small{color:var(--muted)}
.steps {
  /* 跟着对话正文一起变宽。这个变量定义在 ChatView 的 .chat 上——
     三处各写各的话，窗口一拉大它们就会错开，看着像没对齐。 */
  max-width: var(--content-width, 74ch);
  margin: 0 auto 14px;
  padding: 0;
}

.steps-head {
  display: inline-flex;
  align-items: flex-start;
  gap: 6px;
  min-height: 28px;
  max-width: 100%;
  box-sizing: border-box;
  padding: 4px 6px;
  border: 0;
  border-radius: var(--r-sm);
  background: transparent;
  color: var(--muted);
  font: inherit;
  font-size: 12px;
  line-height: 20px;
  text-align: left;
  cursor: pointer;
}

.steps-summary { min-width: 0; overflow-wrap: anywhere; white-space: pre-line; }

.activity-icon { width: 14px; height: 14px; margin-top: 3px; flex: 0 0 auto; fill: none; stroke: currentColor; stroke-width: 1.1; }

.steps-head:hover {
  background: var(--hover);
  color: var(--ink-2);
}

.steps-head:focus-visible { outline:2px solid var(--accent); outline-offset:2px; }

.chev {
  display: inline-block;
  flex: 0 0 auto;
  transition: transform 0.15s;
  font-size: 13px;
  line-height: 20px;
}

.chev.open {
  transform: rotate(90deg);
}

@media (prefers-reduced-motion: reduce) {
  .chev {
    transition: none;
  }
}

.steps-body {
  margin-top: 6px;
  border: 1px solid var(--rule);
  border-radius: var(--r-md);
  background: var(--surface);
  overflow: hidden;
}

.step {
  font-size: 12px;
}

.step + .step {
  border-top: 1px solid var(--rule);
}

.step summary {
  display: flex;
  flex-direction: column;
  gap: 2px;
  padding: 7px 11px;
  cursor: pointer;
  list-style: none;
}

.step summary .row {
  display: flex;
  align-items: center;
  gap: 8px;
}

.step summary::-webkit-details-marker {
  display: none;
}

.step summary:hover {
  background: var(--hover);
}

.dot {
  width: 6px;
  height: 6px;
  flex: 0 0 6px;
  border-radius: 50%;
  background: var(--muted);
}
.dot > svg, .dot > span { display: none; }

.step[data-state="running"] .dot {
  background: var(--accent);
  animation: pulse 1.1s ease-in-out infinite;
}

.step[data-state="failed"] .dot {
  background: var(--danger);
}

@keyframes pulse {
  50% {
    opacity: 0.25;
  }
}

@media (prefers-reduced-motion: reduce) {
  .step[data-state="running"] .dot {
    animation: none;
  }
}

/* 类型徽标：模型与工具用不同的颜色，扫一眼就能看出这一轮的时间花在哪一类上。 */
.kind {
  flex: 0 0 auto;
  padding: 1px 7px;
  border-radius: var(--r-sm);
  font-family: var(--mono);
  font-size: 10.5px;
  font-weight: 500;
}

.kind[data-kind="llm"] {
  background: var(--accent-soft);
  color: var(--accent);
}

.kind[data-kind="tool"] {
  background: var(--warn-soft);
  color: var(--warn);
}

.kind[data-kind="notice"] {
  background: var(--surface-2);
  color: var(--muted);
}

.seq {
  flex: 0 0 auto;
  color: var(--muted);
  font-variant-numeric: tabular-nums;
  font-size: 11px;
}

.step .name {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-family: var(--mono);
  color: var(--ink-2);
}

.step[data-state="failed"] .name {
  color: var(--danger);
}

.step[data-kind="notice"] .name,
.step .name:only-child {
  font-family: inherit;
}

/* 耗时用药丸标出来：这是这张清单上最常被扫的一列。 */
.pill {
  flex: 0 0 auto;
  padding: 1px 7px;
  border-radius: var(--r-full);
  background: var(--ok-soft);
  color: var(--ok);
  font-variant-numeric: tabular-nums;
  font-size: 10.5px;
}

.at {
  flex: 0 0 auto;
  color: var(--muted);
  font-variant-numeric: tabular-nums;
  font-size: 10.5px;
}

.subline {
  padding-left: 28px;
  color: var(--muted);
  font-size: 11px;
}

.artifact {
  display: flex;
  flex-direction: column;
  gap: 5px;
  align-items: flex-start;
  margin: 8px 0 4px 26px;
}

/* 生成的图按宽度自适应，但不铺满：对话列很宽时一张图占满一屏反而难看。 */
.artifact img {
  max-width: min(420px, 100%);
  max-height: 320px;
  border-radius: var(--r-md);
  border: 1px solid var(--rule);
  cursor: zoom-in;
}

.artifact audio {
  width: min(420px, 100%);
}

.artifact-note {
  margin: 0;
  color: var(--muted);
  font-size: 11.5px;
}

.artifact-note.bad {
  color: var(--danger);
}

.artifact-path {
  padding: 0;
  border: none;
  background: none;
  color: var(--accent);
  font-family: var(--mono);
  font-size: 11px;
  cursor: pointer;
}

.artifact-path:hover {
  text-decoration: underline;
}

.step-detail {
  margin: 0;
  padding: 9px 11px 11px 39px;
  max-height: 260px;
  overflow: auto;
  background: var(--surface-2);
  font-family: var(--mono);
  font-size: 11px;
  line-height: 1.6;
  white-space: pre-wrap;
  word-break: break-word;
}

/* 跑着的那一块把折叠条点亮：它是这一屏里唯一在动的东西。 */
.steps-head.live {
  color: var(--ink-2);
}

.step[data-nested="true"] { margin-inline-start: 14px; }
</style>
