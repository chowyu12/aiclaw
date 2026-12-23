<script setup>
import { computed } from 'vue'
import { t } from './locale.js'

const props = defineProps({ steps: { type: Array, required: true }, expanded: Boolean })
const names = {
  exec: '处理任务', generate_image: '生成图片', read_file: '读取文件', write_file: '写入文件',
  edit_file: '编辑文件', list_dir: '查看文件夹', search_files: '查找文件', current_time: '查看时间',
  web_search: '搜索网页', read_office: '读取文档', write_docx: '创建文档', edit_docx: '编辑文档',
  write_xlsx: '创建表格', write_pptx: '创建演示文稿', speak: '生成语音', transcribe_audio: '转写音频',
}
const action = computed(() => {
  const specific = [...new Set(props.steps.map(s => s.toolName).filter(name => name !== 'exec'))]
  return specific.length === 1 ? specific[0] : 'exec'
})
const failed = computed(() => props.steps.some(s => s.toolFailed))
</script>
<template>
  <details class="tool-activity" :open="expanded">
    <summary>
      <svg viewBox="0 0 20 20" aria-hidden="true">
        <g v-if="action === 'generate_image'"><rect x="2.5" y="3" width="15" height="14" rx="3"/><circle cx="7" cy="7.5" r="1"/><path d="m4 15 4-4 3 2 3-5 3 4"/></g>
        <g v-else><rect x="2.5" y="3" width="15" height="14" rx="3"/><path d="m6 8 2 2-2 2m4 0h4"/></g>
      </svg>
      {{ t(Object.hasOwn(names, action) ? names[action] : '使用工具') }}
      <span v-if="expanded && steps.at(-1)?.progress">{{ steps.at(-1).progress }}</span>
      <span v-if="failed" class="activity-error">{{ t('未完成') }}</span>
      <i aria-hidden="true"></i>
    </summary>
    <div v-for="step in steps" :key="step.id" class="activity-detail">
      <code>{{ step.toolName }}</code>
      <span v-if="step.toolFailed" class="activity-error">{{ t('未完成') }}</span>
      <pre v-if="step.toolResult || step.text || step.summary">{{ step.toolResult || step.text || step.summary }}</pre>
    </div>
  </details>
</template>
<style scoped>
.tool-activity { font-size: 14px; line-height: 1.45; white-space: normal; }
.tool-activity summary { display: inline-flex; min-height: 48px; align-items: center; gap: 7px; padding: 4px 8px; border-radius: 8px; color: var(--secondary); list-style: none; }
.tool-activity summary::-webkit-details-marker { display: none; }
.tool-activity summary:active { background: var(--soft); }
.tool-activity svg { width: 17px; height: 17px; fill: none; stroke: currentColor; stroke-width: 1.5; stroke-linecap: round; stroke-linejoin: round; }
.tool-activity i { width: 6px; height: 6px; border: solid var(--muted); border-width: 1.5px 1.5px 0 0; transform: rotate(45deg); }
.tool-activity[open] i { transform: rotate(135deg); }
.activity-detail { margin: 4px 8px 8px; padding-inline-start: 10px; border-inline-start: 2px solid var(--border); }
.activity-detail code, .activity-detail pre { font-size: 12px; }
.activity-detail pre { margin: 4px 0; white-space: pre-wrap; overflow-wrap: anywhere; }
.activity-error { color: var(--error); font-size: 12px; }
</style>
