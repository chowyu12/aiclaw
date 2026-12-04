<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { actions, store } from "../store";
import { locale, t } from "../i18n";
import { describeError } from "../errors";
import { activityCalendar, calendarDay, sessionCreationDays } from "../activity-calendar";
import { formatCount } from "../usage-format";
import type { UsageSummaryView } from "../../shared/types";

const recent = computed(() => store.sessions
  .filter(session => session.id !== store.sessionId && !session.archivedAt && !session.parentId && session.turnCount > 0)
  .sort((a, b) => Date.parse(b.updatedAt) - Date.parse(a.updatedAt))
  .slice(0, 3));
const metric = ref<"sessions" | "usage">("sessions");
const usage = ref<UsageSummaryView | null>(null), loading = ref(false), error = ref("");
async function load(): Promise<void> {
  if (loading.value) return;
  loading.value = true; error.value = "";
  try { usage.value = await window.aiclaw.usage.summary(365) as UsageSummaryView; }
  catch (reason) { error.value = describeError(reason); }
  finally { loading.value = false; }
}
watch(metric, value => { if (value === "usage" && !usage.value) void load(); });
const calendar = computed(() => metric.value === "sessions"
  ? activityCalendar(sessionCreationDays(store.sessions))
  : activityCalendar((usage.value?.days ?? []).map(day => ({ day: day.day, value: day.input + day.output })), new Date(), usage.value?.firstAt ? calendarDay(new Date(usage.value.firstAt)) : null));
const summary = computed(() => metric.value === "usage" && (loading.value || !usage.value || !usage.value.firstAt) ? t(loading.value ? "读取中…" : "还没有用量记录") : metric.value === "sessions"
  ? t("当前列表内，近一年创建 {n} 个会话", { n: calendar.value.total })
  : t("近一年已记录 {n} tokens", { n: formatCount(calendar.value.total) }));
function month(date: Date): string { return date.toLocaleDateString(locale.value === "en" ? "en-US" : "zh-CN", { month: "short" }); }
function title(day: string, value: number | null): string {
  if (value === null) return `${day} · ${t('无用量记录')}`;
  return metric.value === "sessions" ? t("{day}：创建 {n} 个会话", { day, n: value }) : `${day} · ${formatCount(value)} tokens`;
}
</script>
<template>
  <div class="home-index">
    <section v-if="recent.length" class="recent-chats">
      <h2>{{ t('最近对话') }}</h2>
      <button v-for="session in recent" :key="session.id" :title="session.title" @click="actions.openSession(session.id)">
        <span>{{ session.title || t('未命名会话') }}</span><i aria-hidden="true">↗</i>
      </button>
    </section>
    <div class="activity-card">
      <div class="activity-heading"><div class="activity-tabs" role="tablist" :aria-label="t('活动记录')"><button role="tab" :aria-selected="metric === 'sessions'" aria-controls="welcome-activity" @click="metric = 'sessions'">{{ t('会话') }}</button><button role="tab" :aria-selected="metric === 'usage'" aria-controls="welcome-activity" @click="metric = 'usage'">{{ t('用量') }}</button></div><span class="activity-total">{{ loading ? t('读取中…') : error && metric === 'usage' ? '—' : summary }}</span></div>
      <div id="welcome-activity" class="activity-calendar" role="tabpanel" :aria-label="summary" :aria-busy="loading" :style="{ '--weeks': calendar.weeks }">
        <div class="calendar-cells" role="img" :aria-label="summary"><span v-for="cell in calendar.cells" :key="cell.day" class="calendar-day" :data-level="cell.value === null ? 'unknown' : cell.level" :class="{ outside: !cell.inRange }" :title="cell.inRange ? title(cell.day, cell.value) : undefined" /></div>
        <div class="calendar-months" aria-hidden="true"><span v-for="label in calendar.months" :key="label.column" :style="{ gridColumn: `${label.column}` }">{{ month(label.date) }}</span></div>
      </div>
      <p v-if="metric === 'usage' && error" class="activity-note bad" role="alert">{{ t('读取用量失败：{error}', { error }) }} <button @click="load">{{ t('重试') }}</button></p>
      <p v-else class="activity-note">{{ metric === 'sessions' ? t('基于当前会话列表的创建时间') : usage?.firstAt ? t('显示已记录的模型 token 用量') : t('还没有用量记录') }}</p>
    </div>
  </div>
</template>
<style scoped>
.home-index { width:var(--content-width); flex:none; display:grid; grid-template-columns:minmax(0, 1fr); align-items:start; gap:24px; margin:30px auto auto; }
.recent-chats { min-width:0; padding-block:4px; }
.activity-card { min-width:0; border:1px solid var(--rule); border-radius:var(--r-lg); padding:14px; }
.recent-chats h2 { margin:0 0 8px; font-size:16px; font-weight:650; }
.recent-chats button { display:flex; width:100%; align-items:center; justify-content:space-between; gap:10px; color:var(--ink-2); background:none; border:0; border-bottom:1px solid var(--rule); padding:10px 2px; font:inherit; font-size:13px; text-align:start; cursor:pointer; }
.recent-chats button:hover { color:var(--accent); }
.recent-chats span { overflow:hidden; text-overflow:ellipsis; white-space:nowrap; }
.recent-chats i { color:var(--muted); font-style:normal; }
.home-index:has(.recent-chats) { grid-template-columns:repeat(auto-fit, minmax(min(100%, 275px), 1fr)); }
.activity-heading { display: flex; align-items: center; justify-content: space-between; gap: 10px; margin-bottom: 15px; }
.activity-tabs { display: flex; gap: 2px; padding: 3px; border-radius: 8px; background: var(--surface-2); flex: none; }
.activity-tabs button { padding: 4px 9px; border-radius: 6px; border: 0; background: none; color: var(--muted); font-size: 12px; cursor: pointer; }
.activity-tabs button[aria-selected=true] { color: var(--ink); background: var(--surface); box-shadow: var(--shadow-1); }
.activity-total { color: var(--muted); font-size: 10px; text-align: right; }
.activity-calendar { min-width: 0; container-type:inline-size; }
@container (max-width: 410px) { .calendar-months span:nth-child(even) { visibility:hidden; } }
.calendar-cells { display: grid; grid-template-rows: repeat(7, auto); grid-auto-flow: column; grid-template-columns: repeat(var(--weeks), minmax(0, 1fr)); gap: 3px; }
.calendar-day { display: block; aspect-ratio: 1; border-radius: 2px; background: var(--hover); }
.calendar-day[data-level='unknown'] { background: var(--hover); opacity: .45; }
.calendar-day[data-level='1'] { background: color-mix(in srgb, var(--ok) 18%, var(--surface)); }
.calendar-day[data-level='2'] { background: color-mix(in srgb, var(--ok) 35%, var(--surface)); }
.calendar-day[data-level='3'] { background: color-mix(in srgb, var(--ok) 58%, var(--surface)); }
.calendar-day[data-level='4'] { background: var(--ok); }
.calendar-day.outside { visibility: hidden; }
.calendar-months { display: grid; grid-template-columns: repeat(var(--weeks), minmax(0, 1fr)); margin-top: 7px; color: var(--muted); font-size: 9px; white-space: nowrap; }
.activity-note { margin: 8px 0 0; color: var(--muted); font-size: 10px; }
.activity-note.bad { color: var(--danger); }
.activity-note button { border: 0; background: transparent; color: inherit; text-decoration: underline; cursor: pointer; }
</style>
