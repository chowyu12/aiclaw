<script setup>
import { computed, ref, watch } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import { locale, t } from './locale.js'
import { rpc } from './kernel.js'

const props = defineProps({ servers: Array, probe: Function, selected: Object })
const emit = defineEmits(['select', 'toggle'])
const sources = [
  ['featured', '精选'],
  ['registry', 'MCP 官方 Registry'],
  ['modelscope', '魔搭 MCP 广场'],
]
const featured = [
  { id:'microsoft-learn', title:'Microsoft Learn', description:'查询微软官方技术文档和代码示例。', url:'https://learn.microsoft.com/api/mcp' },
  { id:'deepwiki', title:'DeepWiki', description:'查看公开 GitHub 仓库文档并提问。', url:'https://mcp.deepwiki.com/mcp' },
]

const source = ref('featured'), query = ref(''), entries = ref([]), cursor = ref('')
const loading = ref(false), listError = ref('')
let requestVersion = 0
const details = ref(null), detailLoading = ref(false), tools = ref(null), testing = ref(false), detailError = ref('')
const configured = computed(() => props.servers.find(s => s.url === details.value?.url))
const matching = computed(() => {
  if (source.value !== 'featured') return entries.value
  const needle = query.value.trim().toLowerCase()
  return featured.filter(entry => [entry.id,entry.title,t(entry.description)].some(value => value.toLowerCase().includes(needle)))
})
const restriction = computed(() => details.value?.restriction === 'setup'
  ? t('此服务需要凭据或专属连接地址。')
  : t('目录未提供可直接连接的 Streamable HTTP 地址。'))

async function load(next = false) {
  const version = ++requestVersion
  listError.value = ''
  loading.value = true
  try {
    const result = await rpc('mobile/mcp/catalog', {
      source:source.value, query:query.value.trim(), cursor:next ? cursor.value : '', language:locale.value.split('-')[0],
    })
    if (version !== requestVersion) return
    const rows = next ? [...entries.value, ...result.entries] : result.entries
    entries.value = [...new Map(rows.map(entry => [entry.id, entry])).values()]
    cursor.value = result.next || ''
  } catch (e) {
    if (version === requestVersion) listError.value = String(e.message || e)
  } finally {
    if (version === requestVersion) loading.value = false
  }
}

watch([source, query, locale], (_, __, cleanup) => {
  requestVersion++
  entries.value = []
  cursor.value = ''
  listError.value = ''
  loading.value = source.value !== 'featured'
  if (!loading.value) return
  const timer = setTimeout(load, 220)
  cleanup(() => {
    clearTimeout(timer)
    requestVersion++
  })
})

watch(() => props.selected, async (entry, _, cleanup) => {
  details.value = entry
  detailError.value = ''
  detailLoading.value = false
  tools.value = null
  testing.value = false
  if (!entry || source.value !== 'modelscope') return
  let stale = false
  cleanup(() => { stale = true })
  detailLoading.value = true
  try {
    const result = await rpc('mobile/mcp/catalog', {source:'modelscope', id:entry.id, language:locale.value.split('-')[0]})
    if (!stale) details.value = result
  } catch (e) {
    if (!stale) detailError.value = String(e.message || e)
  } finally {
    if (!stale) detailLoading.value = false
  }
})

async function test() {
  const selection = props.selected
  testing.value = true
  detailError.value = ''
  tools.value = null
  try {
    const result = await props.probe(details.value.url)
    if (props.selected === selection) tools.value = result
  } catch (e) {
    if (props.selected === selection) detailError.value = String(e.message || e)
  } finally {
    if (props.selected === selection) testing.value = false
  }
}
async function openListing() {
  try {
    await invoke('plugin:opener|open_url', {url:details.value.pageUrl})
  } catch (e) {
    detailError.value = String(e.message || e)
  }
}
</script>

<template>
  <div v-if="!selected" class="page market-list">
    <div class="row market-sources" role="group" :aria-label="t('目录来源')">
      <button v-for="[id,label] in sources" :key="id" :aria-pressed="source === id" @click="source = id">{{ t(label) }}</button>
    </div>
    <input v-model="query" class="model-query" type="search" maxlength="150" :aria-label="t('搜索 MCP 服务')" :placeholder="t('搜索 MCP 服务')" />
    <p v-if="loading" role="status">{{ t('正在搜索…') }}</p>
    <p v-if="listError" role="alert">{{ t('目录加载失败') }} · {{ listError }} <button @click="load(!!cursor)">{{ t('重试') }}</button></p>
    <p v-else-if="!loading && !matching.length" role="status">{{ t('没有匹配的 MCP 服务') }}</p>
    <button v-for="entry in matching" :key="entry.id" class="market-entry" @click="emit('select',entry)">
      <b>{{ entry.title }}</b>
      <small v-if="entry.description">{{ t(entry.description) }}</small>
      <small v-if="entry.url && servers.some(s => s.url === entry.url && s.enabled)">{{ t('已启用') }}</small>
    </button>
    <button v-if="cursor && !listError" :disabled="loading" @click="load(true)">{{ t('加载更多') }}</button>
  </div>
  <div v-else-if="details" class="page market-detail">
    <h2>{{ details.title }}</h2>
    <p v-if="details.description">{{ t(details.description) }}</p>
    <small>{{ t(sources.find(([id]) => id === source)?.[1]) }}</small>
    <p v-if="detailLoading" role="status">{{ t('加载中…') }}</p>
    <template v-else-if="details.url">
      <p class="market-address">{{ details.url }}</p>
      <p v-if="configured" role="status">{{ configured.enabled ? t('已启用') : t('已停用') }}</p>
      <button :disabled="testing" @click="test">{{ testing ? t('测试中…') : t('测试连接') }}</button>
      <button v-if="configured?.enabled || tools?.length" class="solid" @click="emit('toggle',details,tools)">{{ configured?.enabled ? t('停用') : t('启用') }}</button>
      <div v-if="tools" class="group">
        <p role="status">{{ t('连接成功 · {count} 个工具',{count:tools.length}) }}</p>
        <p v-if="!tools.length">{{ t('该服务未提供工具') }}</p>
        <ul v-else class="market-tools">
          <li v-for="tool in tools" :key="tool.name"><b>{{ tool.name }}</b><small v-if="tool.description">{{ tool.description }}</small></li>
        </ul>
      </div>
      <details v-else-if="configured?.tools?.length">
        <summary>{{ t('{count} 个工具',{count:configured.tools.length}) }}</summary>
        {{ configured.tools.join(' · ') }}
      </details>
    </template>
    <p v-else-if="!detailError">{{ restriction }}</p>
    <p v-if="detailError" role="alert">{{ detailError }}</p>
    <button v-if="details.pageUrl" @click="openListing">{{ t('打开目录详情') }}</button>
  </div>
</template>

<style scoped>
.market-sources { flex-wrap: wrap; justify-content: flex-start; gap: 4px; margin-bottom: 12px; }
.market-sources button[aria-pressed='true'] { background: var(--accent-soft); color: var(--accent); }
.market-entry { display: block; width: 100%; padding: 12px; margin-block: 8px; background: var(--soft); border-radius: 12px; }
.market-entry small, .market-tools small { display: block; }
.market-detail h2 { margin: 0; }
.market-address, .market-entry, .market-tools { overflow-wrap: anywhere; }
.market-tools { padding-inline-start: 20px; }
.market-tools li + li { margin-top: 8px; }
</style>
