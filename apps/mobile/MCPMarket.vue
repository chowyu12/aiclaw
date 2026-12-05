<script setup>
import { computed, ref, watch } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import { locale, t } from './locale.js'
import { rpc } from './kernel.js'

const props = defineProps({ servers: Array, selected: Object, changing: Boolean })
const emit = defineEmits(['select', 'saved', 'toggle', 'remove', 'saving'])
const sources = [
  ['featured', '精选', '精选'],
  ['registry', 'MCP 官方 Registry', '官方目录'],
  ['modelscope', '魔搭 MCP 广场', '魔搭广场'],
]
const featured = [
  { id:'microsoft-learn', title:'Microsoft Learn', description:'查询微软官方技术文档和代码示例。', url:'https://learn.microsoft.com/api/mcp' },
  { id:'deepwiki', title:'DeepWiki', description:'查看公开 GitHub 仓库文档并提问。', url:'https://mcp.deepwiki.com/mcp' },
]

const source = ref('featured'), query = ref(''), entries = ref([]), cursor = ref('')
const loading = ref(false), listError = ref('')
let requestVersion = 0
const details = ref(null), detailLoading = ref(false), tools = ref(null), testing = ref(false), detailError = ref('')
const address = ref(''), headerFields = ref([]), editingConnection = ref(false)
const savingConnection = ref(false), confirmingRemove = ref(false)
const connectionSource = computed(() => props.selected?.source || source.value)
const listingKey = computed(() => props.selected ? connectionSource.value + ':' + props.selected.id : '')
const configured = computed(() => props.servers.find(s => s.marketKey === listingKey.value ||
  (details.value?.url && s.url === details.value.url)))
function isEnabled(entry) {
  return props.servers.some(s => s.enabled && (s.marketKey === source.value + ':' + entry.id ||
    (entry.url && s.url === entry.url)))
}
const usesSaved = computed(() => !!configured.value?.connectionId && !editingConnection.value)
const usable = computed(() => usesSaved.value || !!address.value.trim())
const connectionId = ref('')
function resetConnection() {
  address.value = details.value?.url || ''
  headerFields.value = (details.value?.headers || []).map(header => ({...header,value:''}))
  editingConnection.value = false
  connectionId.value = configured.value?.connectionId ||
    Array.from(crypto.getRandomValues(new Uint32Array(4))).join('-')
}
function editConnection() {
  editingConnection.value = true
  tools.value = null
  detailError.value = ''
}
watch([address, headerFields], () => { tools.value = null }, {deep:true,flush:'sync'})
const matching = computed(() => {
  if (source.value !== 'featured') return entries.value
  const needle = query.value.trim().toLowerCase()
  return featured.filter(entry => [entry.id,entry.title,t(entry.description)].some(value => value.toLowerCase().includes(needle)))
})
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
  confirmingRemove.value = false
  details.value = entry
  detailError.value = ''
  detailLoading.value = false
  tools.value = null
  testing.value = false
  if (!entry) return
  resetConnection()
  if (connectionSource.value !== 'modelscope') return
  let stale = false
  cleanup(() => { stale = true })
  detailLoading.value = true
  try {
    const result = await rpc('mobile/mcp/catalog', {source:'modelscope', id:entry.id, language:locale.value.split('-')[0]})
    if (!stale) {
      details.value = result
      resetConnection()
    }
  } catch (e) {
    if (!stale) detailError.value = String(e.message || e)
  } finally {
    if (!stale) detailLoading.value = false
  }
}, { immediate:true })

function connectionInput() {
  if (usesSaved.value) return {id:connectionId.value,keepSaved:true}
  const fields = headerFields.value.filter(field=>field.name.trim() && field.value.trim())
  if (headerFields.value.some(field=>field.isRequired && !field.value.trim()))
    throw Error(t('请填写必需的请求头'))
  if (new Set(fields.map(field=>field.name.trim().toLowerCase())).size !== fields.length)
    throw Error(t('请求头名称不能重复'))
  return {id:connectionId.value,url:address.value.trim(),
    headers:Object.fromEntries(fields.map(field=>[field.name.trim(),field.value.trim()]))}
}
async function connect(save = false) {
  if (testing.value || savingConnection.value) return
  const selection = props.selected
  testing.value = !save
  savingConnection.value = save
  if (save) emit('saving', true)
  detailError.value = ''
  if (!save) tools.value = null
  try {
    const result = await rpc(save ? 'mobile/mcp/save' : 'mobile/mcp/test',connectionInput())
    if (props.selected !== selection) return
    tools.value = result.tools
    if (save) {
      emit('saved',{entry:details.value,key:listingKey.value,source:connectionSource.value,
        connectionId:connectionId.value,revision:result.revision,tools:result.tools})
      editingConnection.value = false
      address.value = details.value.url || ''
      headerFields.value = (details.value.headers || []).map(header=>({...header,value:''}))
      tools.value = result.tools
    }
  } catch (e) {
    const message = String(e.message || e)
    if (props.selected === selection) detailError.value = message.startsWith('MCP connection failed.')
      ? t('连接失败，请检查服务地址、传输方式和凭据。')
      : message
  } finally {
    if (props.selected === selection) {
      testing.value = false
      savingConnection.value = false
    }
    if (save) emit('saving', false)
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
    <div class="market-sources" role="group" :aria-label="t('目录来源')">
      <button v-for="[id,label,shortLabel] in sources" :key="id" :aria-label="t(label)"
        :aria-pressed="source === id" @click="source = id">{{ t(shortLabel) }}</button>
    </div>
    <input v-model="query" class="model-query" type="search" maxlength="150" :aria-label="t('搜索 MCP 服务')" :placeholder="t('搜索 MCP 服务')" />
    <p v-if="loading" role="status">{{ t('正在搜索…') }}</p>
    <p v-if="listError" role="alert">{{ t('目录加载失败') }} · {{ listError }} <button @click="load(!!cursor)">{{ t('重试') }}</button></p>
    <p v-else-if="!loading && !matching.length" role="status">{{ t('没有匹配的 MCP 服务') }}</p>
    <button v-for="entry in matching" :key="entry.id" class="market-entry" @click="emit('select',entry)">
      <b>{{ entry.title }}</b>
      <small v-if="entry.description">{{ t(entry.description) }}</small>
      <small v-if="isEnabled(entry)">{{ t('已启用') }}</small>
    </button>
    <button v-if="cursor && !listError" :disabled="loading" @click="load(true)">{{ t('加载更多') }}</button>
  </div>
  <div v-else-if="details" class="page market-detail">
    <h2>{{ details.title }}</h2>
    <p v-if="details.description">{{ t(details.description) }}</p>
    <small>{{ t(sources.find(([id]) => id === connectionSource)?.[1] || '手动连接') }}</small>
    <p v-if="detailLoading" role="status">{{ t('加载中…') }}</p>
    <template v-else>
      <p v-if="configured" role="status">{{ configured.enabled ? t('已启用') : t('已停用') }}</p>
      <p v-if="connectionSource === 'modelscope' && !details.url">
        {{ t('在魔搭登录并启动托管服务，选择 Streamable HTTP，再粘贴生成的完整连接地址。') }}
      </p>
      <p v-else-if="!details.url">{{ t('从服务商获取 HTTPS Streamable HTTP 地址后填写。') }}</p>
      <div class="group market-connection">
        <div v-if="usesSaved" class="row">
          <span>{{ t('已保存连接配置') }}</span>
          <button :disabled="testing || savingConnection || changing" @click="editConnection">{{ t('修改连接') }}</button>
        </div>
        <fieldset v-else :disabled="testing || savingConnection || changing">
          <label>{{ t('Streamable HTTP 地址') }}
            <input v-model.trim="address" class="market-address" type="url" autocomplete="off" autocapitalize="none" :placeholder="'https://example.com/mcp'" />
          </label>
          <details :open="headerFields.some(field=>field.isRequired)">
            <summary>{{ t('认证请求头') }}</summary>
            <div v-for="(field,index) in headerFields" :key="index">
              <label>{{ t('请求头名称') }}<input v-model.trim="field.name" :readonly="field.isRequired"
                autocomplete="off" autocapitalize="none" placeholder="Authorization" /></label>
              <label>{{ t('请求头值') }}<input v-model="field.value" type="password" autocomplete="off"
                :placeholder="field.name.toLowerCase()==='authorization' ? 'Bearer …' : ''" /></label>
              <small v-if="field.description">{{ field.description }}</small>
              <button v-if="!field.isRequired" @click="headerFields.splice(index,1)">{{ t('移除') }}</button>
            </div>
            <button @click="headerFields.push({name:'',value:''})">{{ t('添加请求头') }}</button>
          </details>
        </fieldset>
        <div class="row">
          <button :disabled="!usable || testing || savingConnection || changing" @click="connect()">{{ testing ? t('测试中…') : t('测试连接') }}</button>
          <button v-if="tools?.length && (!configured?.enabled || editingConnection)" class="solid" :disabled="savingConnection"
            @click="connect(true)">{{ savingConnection ? t('处理中…') : configured?.enabled ? t('保存连接') : t('启用') }}</button>
          <button v-if="configured?.enabled && !editingConnection" :disabled="savingConnection || testing || changing"
            @click="emit('toggle',configured)">{{ t('停用') }}</button>
        </div>
      </div>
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
    <template v-if="configured?.connectionId">
      <button v-if="!confirmingRemove" :disabled="changing || savingConnection" @click="confirmingRemove = true">{{ t('删除配置') }}</button>
      <template v-else>
        <button @click="confirmingRemove = false">{{ t('取消') }}</button>
        <button :disabled="changing || savingConnection" @click="emit('remove',configured)">{{ t('确认删除') }}</button>
      </template>
    </template>
    <p v-if="detailError" role="alert">{{ detailError }}</p>
    <button v-if="details.pageUrl" @click="openListing">{{ t(connectionSource === 'modelscope' ? '前往魔搭配置' : '查看服务商配置说明') }}</button>
  </div>
</template>

<style scoped>
.market-sources {
  display: grid;
  grid-template-columns: repeat(3, minmax(0, 1fr));
  gap: 3px;
  padding: 3px;
  margin-bottom: 12px;
  border: 1px solid var(--border);
  border-radius: 14px;
  background: var(--soft);
}
.market-sources button {
  min-width: 0;
  min-height: 44px;
  padding: 6px 2px;
  border: 1px solid transparent;
  border-radius: 10px;
  color: var(--secondary);
  font-size: 12px;
  font-weight: 600;
  text-align: center;
  overflow-wrap: anywhere;
}
.market-sources button[aria-pressed='true'] {
  border-color: var(--border);
  background: var(--surface);
  color: var(--accent);
}
.market-entry { display: block; width: 100%; padding: 12px; margin-block: 8px; background: var(--soft); border-radius: 12px; }
.market-entry small, .market-tools small { display: block; }
.market-detail h2 { margin: 0; }
.market-entry, .market-tools { overflow-wrap: anywhere; }
.market-connection fieldset { border: 0; padding: 0; margin: 0; min-width: 0; }
.market-tools { padding-inline-start: 20px; }
.market-tools li + li { margin-top: 8px; }
</style>
