<script setup lang="ts">
import { computed, nextTick, ref, watch } from "vue";
import { actions, store } from "../store";
import { filterChoices, type ModelChoice } from "../model-choices";
import { channelOptions, type ModelRole } from "../model-roles";
import { refreshCatalog, refreshing } from "../model-refresh";
import { describeError } from "../errors";
import { t } from "../i18n";

const props = defineProps<{
  label: string;
  value?: { providerId?: number; model?: string } | null;
  choices: ModelChoice[];
  modelRole?: ModelRole;
  disabled: boolean;
}>();
const emit = defineEmits<{ pick: [choice: ModelChoice | null] }>();
const optional = computed(() => !!props.modelRole);
const vision = computed(() => props.modelRole === "vision");
const channels = computed(() => channelOptions(store.providers, props.modelRole, props.choices.map(c => c.providerId)));
// 切换渠道仅浏览该渠道的清单，选定模型后才一起保存。
const draft = ref<number>();
const channel = computed(() => {
  const id = draft.value ?? (props.value?.providerId || (!optional.value && props.choices[0]?.providerId));
  return channels.value.find(c => !c.reason && (id ? c.provider.id === id : !optional.value))?.provider;
});
const manual = computed(() => channel.value?.googleCloudAuth ||
  ["azure-foundry-claude", "bedrock", "bedrock-openai"].includes(channel.value?.type ?? ""));
const busy = computed(() => !!channel.value && refreshing.has(channel.value.id));
const selected = computed(() => props.choices.find(c =>
  c.providerId === channel.value?.id && c.providerId === props.value?.providerId && c.model === props.value?.model,
)?.model);
const unavailable = computed(() => optional.value && props.value?.model && !selected.value && !draft.value);
const query = ref("");
const choices = computed(() => filterChoices(props.choices.filter(c => c.providerId === channel.value?.id), query.value));
const open = ref(false);
const up = ref(false);
const search = ref<HTMLInputElement>();
const status = ref("");
const failed = ref(false);
watch(() => props.value?.providerId, () => { draft.value = undefined; });
watch(() => channel.value?.id, () => { status.value = ""; query.value = ""; open.value = false; });

function changeChannel(event: Event) {
  const id = Number((event.target as HTMLSelectElement).value);
  if (!id && optional.value) pick(null);
  else if (channels.value.some(c => c.provider.id === id && !c.reason)) draft.value = id;
}

function show(event: MouseEvent) {
  const rect = (event.currentTarget as HTMLElement).getBoundingClientRect();
  const below = window.innerHeight - rect.bottom;
  up.value = below < 320 && rect.top > below;
  query.value = "";
  open.value = true;
  void nextTick(() => search.value?.focus());
}

function pick(choice: ModelChoice | null) {
  open.value = false;
  draft.value = undefined;
  emit("pick", choice);
}

async function refresh() {
  const id = channel.value?.id;
  if (!id || busy.value || manual.value) return;
  draft.value = id;
  status.value = "";
  failed.value = false;
  try {
    const { count } = await refreshCatalog(id);
    if (id === channel.value?.id) status.value = t("已获取 {count} 个模型", { count });
  } catch (error) {
    if (id !== channel.value?.id) return;
    failed.value = true;
    status.value = describeError(error);
  }
}
</script>

<template>
  <div class="channel-row" role="group" :aria-label="label">
    <div class="channel-control" :class="{ single: !channel }">
      <select class="channel-select" :title="channel?.name" :aria-label="t('渠道')" :value="channel?.id ?? (value?.model || !optional ? '' : 0)"
        :disabled="disabled || (!optional && !channels.length)" @change="changeChannel">
        <option v-if="!channel && (value?.model || !optional)" disabled value="">{{ unavailable ? t("原模型不可用，请重新选择") : t("选择渠道") }}</option>
        <option v-if="optional" value="0">{{ vision ? t("跟随当前对话模型") : t("不使用") }}</option>
        <option v-for="{ provider, label: name, reason } in channels" :key="provider.id" :value="provider.id" :disabled="!!reason">
          {{ reason ? name + ' · ' + t(reason) : name }}
        </option>
      </select>
      <span class="chev" aria-hidden="true">⌄</span>
    </div>
    <div v-if="channel" class="picker">
      <button class="field-button" :disabled="disabled" :aria-expanded="open" @click="show">
        <span v-if="selected" class="picked-name" :title="selected">{{ selected }}</span>
        <span v-else class="placeholder">{{ unavailable ? t("原模型不可用，请重新选择") : t("选择模型") }}</span>
        <span class="chev">⌄</span>
      </button>
      <div v-if="open" class="backdrop" @click="open = false" />
      <div v-if="open" class="menu" :class="{ up }" @keydown.esc.stop="open = false">
        <div class="menu-head">
          <span>{{ label }} · {{ choices.length }}</span>
          <button class="link" @click="actions.loadProviders()">{{ t("重载渠道") }}</button>
        </div>
        <input ref="search" v-model="query" class="menu-search" :placeholder="t('搜索模型')"
          @keydown.enter="!$event.isComposing && choices[0] && pick(choices[0])" />
        <p v-if="store.providersError" class="menu-note warn">{{ store.providersError }}</p>
        <p v-else-if="!choices.length" class="menu-note">{{ query ? t("没有匹配「{keyword}」的模型。", { keyword: query })
          : optional ? t("没有标记为「{role}」的模型", { role: label }) : t("没有能用的模型。") }}</p>
        <button v-for="item in choices" :key="item.model" class="menu-item"
          :class="{ picked: selected === item.model }" @click="pick(item)">
          <span class="menu-name">{{ item.model }}</span>
          <span v-if="item.context" class="menu-note">{{ item.context >= 1000 ? t("{n}K 上下文", { n: Math.round(item.context / 1000) }) : t("{n} 上下文", { n: item.context }) }}</span>
        </button>
      </div>
    </div>
    <button v-if="channel" class="refresh" :disabled="disabled || !channel || busy || manual" :aria-label="t('刷新模型清单')"
      :title="manual ? t('此渠道需手动维护模型清单') : t('刷新模型清单')" @click="refresh">{{ busy ? "…" : "↻" }}</button>
    <small v-if="draft && draft !== value?.providerId && !status && !manual">{{ t("选择模型后保存渠道和模型") }}</small>
    <small v-if="status || manual" role="status" :class="{ warn: failed }">{{ status || t("此渠道需手动维护模型清单") }}</small>
  </div>
</template>

<style scoped>
.channel-row { display:grid; grid-template-columns:minmax(0, 2fr) minmax(0, 3fr) 38px; gap:8px; }
.channel-row small { grid-column:1/-1; color:var(--muted); overflow-wrap:anywhere; }
.channel-row small.warn { color:var(--danger); }
.refresh { background:var(--surface); border:1px solid var(--rule-strong); border-radius:var(--r-sm); font-size:18px; color:var(--accent); cursor:pointer; }
button:disabled { opacity:.55; cursor:default; }
select, .picker > button { height:38px; min-width:0; }
@container settings-form (max-width: 490px) {
  .channel-row { grid-template-columns:minmax(0, 1fr) 38px; }
  .channel-control { grid-column:1/-1; }
}
.picker {
  position: relative;
}

.channel-select, .field-button {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  width: 100%;
  padding: 7px 10px;
  border: 1px solid var(--rule-strong);
  border-radius: var(--r-sm);
  background: var(--surface);
  color: inherit;
  font-size: 13px;
  text-align: left;
  cursor: pointer;
}

.channel-control { position:relative; min-width:0; }
.channel-control.single { grid-column:1/-1; }
.channel-control .channel-select { appearance:none; padding-right:30px; text-overflow:ellipsis; }
.channel-control .chev { position:absolute; top:50%; right:10px; transform:translateY(-50%); pointer-events:none; }
.channel-select option:disabled { color:var(--muted); }
.field-button:hover {
  border-color: var(--muted);
}

.picked-name, .field-button .placeholder { overflow:hidden; text-overflow:ellipsis; white-space:nowrap; }
.picked-name {
  font-family: var(--mono);
  font-size: 12.5px;
}


.placeholder {
  color: var(--muted);
}

.chev {
  color: var(--muted);
  font-size: 12px;
}

.backdrop {
  position: fixed;
  inset: 0;
  z-index: 10;
}

.menu {
  position: absolute;
  top: calc(100% + 4px);
  left: 0;
  right: 0;
  z-index: 20;
  display: flex;
  flex-direction: column;
  max-height: 300px;
  overflow-y: auto;
  padding: 4px;
  border: 1px solid var(--rule);
  border-radius: var(--r-md);
  background: var(--surface);
  box-shadow: var(--shadow-3);
}
.menu.up {
  top: auto;
  bottom: calc(100% + 4px);
}

.menu-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  padding: 6px 9px 4px;
  color: var(--muted);
  font-size: 11px;
}


/* 搜索框不跟着列表滚：菜单里一滚就找不到输入框在哪儿了。 */
.menu-search {
  position: sticky;
  top: 0;
  z-index: 1;
  width: calc(100% - 8px);
  margin: 0 4px 4px;
  padding: 5px 8px;
  border: 1px solid var(--rule);
  border-radius: var(--r-sm);
  background: var(--surface);
  color: inherit;
  font-size: 12.5px;
}

.link {
  border: none;
  background: none;
  color: var(--accent);
  font-size: 11px;
  cursor: pointer;
  padding: 0;
}

.menu-item {
  display: flex;
  flex-direction: column;
  gap: 1px;
  padding: 7px 9px;
  border: none;
  border-radius: var(--r-sm);
  background: none;
  text-align: left;
  color: inherit;
  cursor: pointer;
}

.menu-item:hover {
  background: var(--hover);
}

.menu-item.picked {
  background: var(--active);
}

.menu-name {
  overflow-wrap: anywhere;
  font-family: var(--mono);
  font-size: 12.5px;
}

.menu-note {
  color: var(--muted);
  font-size: 11px;
  line-height: 1.5;
  margin: 0;
  padding: 0 9px;
}

.menu-item .menu-note {
  padding: 0;
}

.menu-note.warn {
  color: var(--danger);
}
</style>
