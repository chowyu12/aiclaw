<script setup>
import { t } from './locale.js'
import { computed, reactive, ref } from 'vue'
import { rpc } from './kernel.js'
import MCPMarket from './MCPMarket.vue'

const props = defineProps({ kind: String, engines: Array, servers: Array })
const emit = defineEmits(['engines', 'servers', 'back'])
const labels = {
  tavily: 'Tavily',
  serpapi: 'SerpAPI',
  'aliyun-iqs': '阿里云 IQS',
}
const title = computed(() => props.kind === 'search' ? '联网搜索' : '远程 MCP')
const current = computed(() =>
  props.engines.find((e) => e.enabled && e.apiKeySet),
)
const form = ref(null),
  saving = ref(false),
  problem = ref(''),
  confirming = ref(false)
const tests = reactive({})
const market = ref(false), marketSelection = ref(null)
function entries(kind) {
  return kind === 'search' ? props.engines : props.servers
}
function rowKey(kind, item) {
  return kind + ':' + (item.id ?? item.name)
}
function edit(kind, item) {
  problem.value = ''
  if (kind === 'mcp' && item?.connectionId) {
    marketSelection.value = {id:item.marketEntryId,title:item.title || item.name,source:item.marketSource,
      url:item.publicEndpoint,headers:item.headerHints,pageUrl:item.pageUrl}
    return
  }
  confirming.value = false
  form.value = {
    kind,
    item,
    name: item?.name || '',
    provider: item?.provider || 'tavily',
    key: '',
    url: item?.url || '',
    enabled: item?.enabled ?? (kind === 'mcp' || !current.value),
  }
}
defineExpose({ back })
function back() {
  if (saving.value) return
  if (form.value && confirming.value) confirming.value = false
  else if (form.value) form.value = null
  else if (marketSelection.value) marketSelection.value = null
  else if (market.value) market.value = false
  else emit('back')
}
async function probeTools(url) {
  const result = await rpc('mcp/probe', { server: { url } })
  if (!result.ok) throw Error(result.error || t('连接失败'))
  return result.tools || []
}
async function probe(url) {
  return (await probeTools(url)).map(tool => tool.name)
}
function saveMarket({entry,key,source,connectionId,revision,tools}) {
  const previous = props.servers.find(s => s.marketKey === key || (entry.url && s.url === entry.url))
  const base = entry.id.split('/').at(-1).replace(/[^A-Za-z0-9_-]/g, '-').slice(0,32) || 'mcp'
  let name = previous?.name || base
  for (let suffix = 2; !previous && props.servers.some(s => s.name === name); suffix++) name = base + '-' + suffix
  const saved = {name,title:entry.title,connectionId,revision,marketKey:key,marketEntryId:entry.id,
    marketSource:source,publicEndpoint:entry.url,headerHints:entry.headers,pageUrl:entry.pageUrl,
    enabled:true,tools:tools.map(tool=>tool.name)}
  emit('servers',previous ? props.servers.map(s => s === previous ? saved : s) : [...props.servers,saved])
}
async function changeConnection(item, remove = false) {
  if (saving.value) return
  saving.value = true
  problem.value = ''
  try {
    if (item.connectionId) await rpc(remove ? 'mobile/mcp/delete' : 'mobile/mcp/toggle',
      {id:item.connectionId,enabled:!item.enabled})
    emit('servers',remove ? props.servers.filter(s=>s.name!==item.name) :
      props.servers.map(s=>s.name===item.name ? {...s,enabled:!item.enabled} : s))
    if (remove) marketSelection.value = null
  } catch (e) {
    problem.value = t(String(e.message || e))
  } finally {
    saving.value = false
  }
}
async function test(kind, item) {
  const id = rowKey(kind, item)
  if (tests[id]?.pending) return
  tests[id] = { pending: true }
  try {
    let text
    if (kind === 'search') {
      const result = await rpc('search/test', { id: item.id, query: 'AIClaw' })
      text = t('试搜成功 · {count} 条结果', {count:result.results?.length || 0})
    } else {
      const tools = item.connectionId
        ? (await rpc('mobile/mcp/test',{id:item.connectionId,keepSaved:true})).tools.map(tool=>tool.name)
        : await probe(item.url)
      emit(
        'servers',
        props.servers.map((s) => (s.name === item.name ? { ...s, tools } : s)),
      )
      text = t('连接成功 · {count} 个工具', {count:tools.length})
    }
    tests[id] = { text }
  } catch (e) {
    tests[id] = { failed: true, text: t('测试失败 · ') + (e.message || String(e)) }
  }
}
async function persist(remove = false) {
  if (saving.value) return
  saving.value = true
  problem.value = ''
  const f = form.value,
    old = f.item
  try {
    if (f.kind === 'search') {
      if (remove) {
        await rpc('search/delete', { id: old.id })
        emit(
          'engines',
          props.engines.filter((e) => e.id !== old.id),
        )
      } else {
        const fields = {
          name: f.name.trim() || labels[f.provider],
          provider: f.provider,
          enabled: f.enabled,
        }
        if (f.key.trim()) fields.apiKey = f.key.trim()
        if ((!old?.apiKeySet || old.provider !== f.provider) && !fields.apiKey)
          throw Error(t('请填写所选引擎的 API Key'))
        if (old && old.provider !== f.provider) fields.baseUrl = ''
        const saved = await rpc(old ? 'search/update' : 'search/create', {
          ...fields,
          ...(old ? { id: old.id } : {}),
        })
        emit(
          'engines',
          old
            ? props.engines.map((e) => (e.id === old.id ? saved : e))
            : [...props.engines, saved],
        )
      }
    } else if (remove) {
      emit(
        'servers',
        props.servers.filter((s) => s.name !== old.name),
      )
    } else {
      const name = f.name.trim()
      if (!/^[A-Za-z0-9_-]{1,40}$/.test(name))
        throw Error(t('服务名称限 1–40 位字母、数字、下划线或短横线'))
      if (props.servers.some((s) => s.name === name && s.name !== old?.name))
        throw Error(t('服务名称已存在'))
      let url
      try {
        url = new URL(f.url.trim())
      } catch {
        throw Error(t('请输入完整的 HTTPS 地址'))
      }
      if (
        url.protocol !== 'https:' ||
        url.username ||
        url.password ||
        url.search ||
        url.hash
      )
        throw Error(t('请输入不含凭据和查询参数的 HTTPS 地址'))
      const tools = old?.url === url.href ? old.tools : await probe(url.href)
      if (!tools.length && old?.url !== url.href)
        throw Error(t('该服务未提供工具'))
      const saved = { ...old, name, url: url.href, enabled: f.enabled, tools }
      emit(
        'servers',
        old
          ? props.servers.map((s) => (s.name === old.name ? saved : s))
          : [...props.servers, saved],
      )
    }
    if (old) delete tests[rowKey(f.kind, old)]
    form.value = null
  } catch (e) {
    problem.value = e.message || String(e)
  } finally {
    saving.value = false
  }
}
</script>
<template>
  <header class="tool-header">
    <button :disabled="saving" @click="back">
      ‹ {{ marketSelection && market ? t('MCP 市场') : form || market || marketSelection ? t('列表') : t('设置') }}</button
    ><b>{{
      form
        ? (form.kind === 'search' ? (form.item ? t('编辑搜索引擎') : t('添加搜索引擎')) : (form.item ? t('编辑 MCP 服务') : t('添加 MCP 服务')))
        : marketSelection ? t('连接 MCP') : market ? t('MCP 市场') : t(title)
    }}</b>
  </header>
  <p v-if="problem && !form" class="failure" role="alert">{{ problem }}</p>
  <MCPMarket v-if="market || marketSelection" :servers="servers" :selected="marketSelection" :changing="saving"
    @select="marketSelection = $event" @saved="saveMarket" @saving="saving = $event"
    @toggle="changeConnection" @remove="item=>changeConnection(item,true)" />
  <div v-else-if="!form" class="page tool-list">
    <section>
      <div class="row">
        <button v-if="kind === 'mcp'" class="accent" @click="market = true">{{ t('MCP 市场') }}</button>
        <button class="accent" @click="edit(kind)" :aria-label="t('添加{title}', { title:t(title) })">
          {{ t('＋ 添加') }}
        </button>
      </div>
      <p v-if="!entries(kind).length" class="empty">
        {{ kind === 'search' ? t('还没有搜索引擎') : t('还没有 MCP 服务') }}
      </p>
      <div
        v-for="item in entries(kind)"
        :key="rowKey(kind, item)"
        class="tool-row"
      >
        <div class="row">
          <button
            class="tool-name"
            :aria-label="t('编辑 ') + item.name"
            :disabled="tests[rowKey(kind, item)]?.pending"
            @click="edit(kind, item)"
          >
            <b>{{ item.title || item.name }}</b
            ><small>{{
              kind === 'search' ? t(labels[item.provider]) : item.url || t('已保存连接配置')
            }}</small
            ><small>{{
              kind === 'search' && current?.id === item.id
                ? t('对话使用中')
                : item.enabled
                  ? t('已启用')
                  : t('已停用')
            }}</small>
          </button>
          <button
            class="test-btn"
            :aria-label="t('测试 ') + item.name"
            :disabled="tests[rowKey(kind, item)]?.pending"
            @click="test(kind, item)"
          >
            {{ tests[rowKey(kind, item)]?.pending ? t('测试中…') : t('测试') }}
          </button>
          <button v-if="kind === 'mcp'" :disabled="tests[rowKey(kind, item)]?.pending"
            @click="changeConnection(item)">
            {{ item.enabled ? t('停用') : t('启用') }}
          </button>
        </div>
        <details v-if="kind === 'mcp' && item.tools.length">
          <summary>{{ t('{count} 个工具', {count:item.tools.length}) }}</summary>
          {{ item.tools.join(' · ') }}
        </details>
        <p
          v-if="tests[rowKey(kind, item)]?.text"
          role="status"
          :class="{ failure: tests[rowKey(kind, item)].failed }"
        >
          {{ tests[rowKey(kind, item)].text }}
        </p>
      </div>
      <small v-if="kind === 'search' && engines.length > 1"
        >{{ t('对话使用列表中首个已启用且已配置密钥的引擎。') }}</small
      >
    </section>
  </div>
  <form v-else class="page" @submit.prevent="persist()">
    <fieldset :disabled="saving">
      <label
        >{{ t('配置名称') }}<input
          v-model="form.name"
          :placeholder="
            form.kind === 'search' ? t(labels[form.provider]) : t('例如：docs')
          "
      /></label>
      <template v-if="form.kind === 'search'"
        ><label
          >{{ t('搜索服务') }}<select v-model="form.provider">
            <option
              v-for="(label, value) in labels"
              :value="value"
              :key="value"
            >
              {{ t(label) }}
            </option>
          </select></label
        ><label
          >API Key<input
            v-model="form.key"
            type="password"
            autocomplete="off"
            :placeholder="
              form.item?.apiKeySet && form.item.provider === form.provider
                ? t('留空保留现有密钥')
                : t('输入搜索服务密钥')
            " /></label
      ></template>
      <template v-else
        ><label
          >{{ t('Streamable HTTP 地址') }}<input
            v-model="form.url"
            required
            type="url"
            placeholder="https://example.com/mcp" /></label
        ><small>{{ t('支持无需登录的 HTTPS 服务。') }}</small></template
      >
      <label class="row group"
        >{{ t('允许对话使用') }}<input type="checkbox" v-model="form.enabled"
      /></label>
      <p v-if="problem" class="failure" role="alert">{{ problem }}</p>
      <button class="solid wide">{{ saving ? t('处理中…') : t('保存配置') }}</button>
      <template v-if="form.item"
        ><button
          v-if="!confirming"
          type="button"
          class="failure"
          @click="confirming = true"
        >
          {{ t('删除配置') }}
        </button>
        <div v-else>
          <p>{{ t('删除「{name}」？', {name:form.item.name}) }}</p>
          <button type="button" @click="confirming = false">{{ t('取消') }}</button
          ><button type="button" class="failure" @click="persist(true)">
            {{ t('确认删除') }}
          </button>
        </div></template
      >
    </fieldset>
  </form>
</template>
<style scoped>
.tool-header {
  display: grid;
  grid-template-columns: 1fr auto 1fr;
  flex-shrink: 0;
}
.tool-header button {
  justify-self: start;
}
.empty,
.tool-row {
  background: var(--soft);
  border-radius: 16px;
  padding: 10px 14px;
  margin: 8px 0;
}
.empty {
  padding: 18px;
  color: var(--muted);
}
.tool-name {
  flex: 1;
  min-width: 0;
  padding: 4px 0;
}
.tool-name b,
.tool-name small {
  display: block;
  overflow-wrap: anywhere;
}
.test-btn {
  background: var(--accent-soft);
  color: var(--accent);
  flex-shrink: 0;
}
.tool-row p,
.tool-row details {
  font-size: 14px;
  margin: 6px 0;
  overflow-wrap: anywhere;
}
.failure {
  color: var(--error);
}
</style>
