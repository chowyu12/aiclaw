<script setup>
import { computed } from 'vue'
import { t } from './locale.js'
import ToolActivity from './ToolActivity.vue'
const props = defineProps({ record:Object, items:Array, disabled:Boolean, running:Boolean })
defineEmits(['continue','dismiss'])
const evidence = computed(() => {
  const index = props.items.findIndex(i => i.kind === 'userMessage' && i.requestId && i.requestId === props.record.requestId)
  if (index < 0) return []
  const end = props.items.findIndex((i,n) => n > index && i.kind === 'userMessage')
  return props.items.slice(index + 1, end < 0 ? undefined : end).filter(i => i.toolName && (i.toolResult || i.artifacts?.length || i.toolFailed))
})
</script>
<template>
  <section class="recovery-card">
    <b>{{ record.state === 'queued' ? t('有一条尚未执行的输入') : t('任务中断，结果待核对') }}</b>
    <p v-if="record.payload?.text && record.requestId">{{ record.payload.text }}</p>
    <details v-if="evidence.length"><summary>{{ t('已记录的步骤与文件') }}</summary>
      <div v-for="i in evidence" :key="i.id"><ToolActivity :steps="[i]"/><small v-for="file in i.artifacts" :key="file">{{ file }}</small></div>
    </details>
    <small v-else-if="record.state !== 'queued'">{{ t('请先核对历史记录和工作区文件，再补充后续指令。') }}</small>
    <button :disabled="disabled || running" @click="$emit('continue')">{{ record.state === 'queued' ? t('继续执行') : t('编写后续指令') }}</button>
    <button :disabled="disabled" @click="$emit('dismiss')">{{ t('忽略') }}</button>
  </section>
</template>
