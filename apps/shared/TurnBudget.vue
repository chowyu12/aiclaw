<script setup lang="ts">
import { ref } from "vue";
import { readTurnBudget, saveTurnBudget, validBudget, type TurnBudget } from "./turn-budget";

defineProps<{ english: boolean }>();
const fields = [
  ["tokens", "Token 上限", "Token limit"],
  ["seconds", "时间上限（秒）", "Time limit (seconds)"],
  ["costUsd", "费用上限（美元）", "Cost limit (USD)"],
  ["usdPerMillion", "每百万 Token 综合单价（美元）", "Blended USD per million tokens"],
] as const;
const draft = ref<TurnBudget>(readTurnBudget());
const failed = ref(false);
function update(key: keyof TurnBudget, input: HTMLInputElement) {
  if (!input.value && !input.validity.badInput) delete draft.value[key];
  else draft.value[key] = input.valueAsNumber;
  if (!validBudget(draft.value)) return;
  try {
    saveTurnBudget(draft.value);
    failed.value = false;
  } catch {
    failed.value = true;
  }
}
</script>

<template>
  <div class="turn-budget">
    <strong>{{ english ? 'Per-message budget' : '单条消息预算' }}</strong>
    <small>{{ english ? 'Leave blank for no limit. Token and estimated cost limits are checked after each model request. A request may exceed the limit.' : '留空不限。每次模型请求结束后核算 Token 和预估费用，最后一次请求可能超出预算。' }}</small>
    <div class="budget-fields">
      <label v-for="[key, zh, en] in fields" :key="key">
        {{ english ? en : zh }}
        <input type="number" min="0" :step="key === 'seconds' || key === 'tokens' ? 1 : 'any'"
          :placeholder="english ? 'Optional' : '可选'" :value="draft[key]"
          @input="update(key, $event.target as HTMLInputElement)" />
      </label>
    </div>
    <small v-if="!validBudget(draft)" role="alert">{{ english ? 'Not saved. Use positive values, whole tokens and seconds (up to a year). Enter or clear both cost fields together.' : '未保存。请填写正数，Token 和秒数须为整数，时间最多一年。费用上限和单价需同时填写或清空。' }}</small>
    <small v-else-if="failed" role="alert">{{ english ? 'Cannot save budget.' : '无法保存预算。' }}</small>
  </div>
</template>

<style scoped>
.turn-budget { display: grid; gap: 10px; font-size: 14px; }
.budget-fields { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(100%, 215px), 1fr)); gap: 12px; }
.budget-fields label { display: grid; gap: 6px; font-size: 13px; }
.budget-fields input { box-sizing: border-box; width: 100%; min-width: 0; padding: 9px 10px; border-radius: 7px; color: inherit; background: transparent; border: 1px solid color-mix(in srgb, currentColor 22%, transparent); }
small { opacity: .8; line-height: 1.6; }
[role=alert] { color: var(--danger, #c44); }
</style>
