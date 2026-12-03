<script setup>
import { computed, reactive, ref } from 'vue'
import { rpc } from './kernel.js'

const props = defineProps({ engines: Array, servers: Array })
const emit = defineEmits(['engines', 'servers', 'back'])
const labels = {
  tavily: 'Tavily',
  serpapi: 'SerpAPI',
  'aliyun-iqs': '阿里云 IQS',
}
const sections = [
  { kind: 'search', title: '联网搜索' },
  { kind: 'mcp', title: '远程 MCP' },
]
const current = computed(() =>
  props.engines.find((e) => e.enabled && e.apiKeySet),
)
const form = ref(null),
  saving = ref(false),
  problem = ref(''),
  confirming = ref(false)
const tests = reactive({})
function entries(kind) {
  return kind === 'search' ? props.engines : props.servers
}
function rowKey(kind, item) {
  return kind + ':' + (item.id ?? item.name)
}
function edit(kind, item) {
  problem.value = ''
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
  else emit('back')
}
async function probe(url) {
  const result = await rpc('mcp/probe', { server: { url } })
  if (!result.ok) throw Error(result.error || '连接失败')
  return (result.tools || []).map((t) => t.name)
}
async function test(kind, item) {
  const id = rowKey(kind, item)
  if (tests[id]?.pending) return
  tests[id] = { pending: true }
  try {
    let text
    if (kind === 'search') {
      const result = await rpc('search/test', { id: item.id, query: 'AIClaw' })
      text = '试搜成功 · ' + (result.results?.length || 0) + ' 条结果'
    } else {
      const tools = await probe(item.url)
      emit(
        'servers',
        props.servers.map((s) => (s.name === item.name ? { ...s, tools } : s)),
      )
      text = '连接成功 · ' + tools.length + ' 个工具'
    }
    tests[id] = { text }
  } catch (e) {
    tests[id] = { failed: true, text: '测试失败 · ' + (e.message || String(e)) }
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
          throw Error('请填写所选引擎的 API Key')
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
        throw Error('服务名称限 1–40 位字母、数字、下划线或短横线')
      if (props.servers.some((s) => s.name === name && s.name !== old?.name))
        throw Error('服务名称已存在')
      let url
      try {
        url = new URL(f.url.trim())
      } catch {
        throw Error('请输入完整的 HTTPS 地址')
      }
      if (
        url.protocol !== 'https:' ||
        url.username ||
        url.password ||
        url.search ||
        url.hash
      )
        throw Error('请输入不含凭据和查询参数的 HTTPS 地址')
      const tools = old?.url === url.href ? old.tools : await probe(url.href)
      if (!tools.length && old?.url !== url.href)
        throw Error('该服务未提供工具')
      const saved = { name, url: url.href, enabled: f.enabled, tools }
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
      ‹ {{ form ? '列表' : '设置' }}</button
    ><b>{{
      form
        ? (form.item ? '编辑' : '添加') +
          (form.kind === 'search' ? '搜索引擎' : 'MCP 服务')
        : '联网工具'
    }}</b>
  </header>
  <div v-if="!form" class="page tool-list">
    <section v-for="{ kind, title } in sections" :key="kind">
      <div class="row">
        <h2>{{ title }}</h2>
        <button class="accent" @click="edit(kind)" :aria-label="'添加' + title">
          ＋ 添加
        </button>
      </div>
      <p v-if="!entries(kind).length" class="empty">
        {{ kind === 'search' ? '还没有搜索引擎' : '还没有 MCP 服务' }}
      </p>
      <div
        v-for="item in entries(kind)"
        :key="rowKey(kind, item)"
        class="tool-row"
      >
        <div class="row">
          <button
            class="tool-name"
            :aria-label="'编辑 ' + item.name"
            :disabled="tests[rowKey(kind, item)]?.pending"
            @click="edit(kind, item)"
          >
            <b>{{ item.name }}</b
            ><small>{{
              kind === 'search' ? labels[item.provider] : item.url
            }}</small
            ><small>{{
              kind === 'search' && current?.id === item.id
                ? '对话使用中'
                : item.enabled
                  ? '已启用'
                  : '已停用'
            }}</small>
          </button>
          <button
            class="test-btn"
            :aria-label="'测试 ' + item.name"
            :disabled="tests[rowKey(kind, item)]?.pending"
            @click="test(kind, item)"
          >
            {{ tests[rowKey(kind, item)]?.pending ? '测试中…' : '测试' }}
          </button>
        </div>
        <details v-if="kind === 'mcp' && item.tools.length">
          <summary>{{ item.tools.length }} 个工具</summary>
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
        >对话使用列表中首个已启用且已配置密钥的引擎。</small
      >
    </section>
  </div>
  <form v-else class="page" @submit.prevent="persist()">
    <fieldset :disabled="saving">
      <label
        >配置名称<input
          v-model="form.name"
          :placeholder="
            form.kind === 'search' ? labels[form.provider] : '例如：docs'
          "
      /></label>
      <template v-if="form.kind === 'search'"
        ><label
          >搜索服务<select v-model="form.provider">
            <option
              v-for="(label, value) in labels"
              :value="value"
              :key="value"
            >
              {{ label }}
            </option>
          </select></label
        ><label
          >API Key<input
            v-model="form.key"
            type="password"
            autocomplete="off"
            :placeholder="
              form.item?.apiKeySet && form.item.provider === form.provider
                ? '留空保留现有密钥'
                : '输入搜索服务密钥'
            " /></label
      ></template>
      <template v-else
        ><label
          >Streamable HTTP 地址<input
            v-model="form.url"
            required
            type="url"
            placeholder="https://example.com/mcp" /></label
        ><small>支持无需登录的 HTTPS 服务。</small></template
      >
      <label class="row group"
        >允许对话使用<input type="checkbox" v-model="form.enabled"
      /></label>
      <p v-if="problem" class="failure" role="alert">{{ problem }}</p>
      <button class="solid wide">{{ saving ? '处理中…' : '保存配置' }}</button>
      <template v-if="form.item"
        ><button
          v-if="!confirming"
          type="button"
          class="failure"
          @click="confirming = true"
        >
          删除配置
        </button>
        <div v-else>
          <p>删除「{{ form.item.name }}」？</p>
          <button type="button" @click="confirming = false">取消</button
          ><button type="button" class="failure" @click="persist(true)">
            确认删除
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
.tool-list section + section {
  margin-top: 28px;
}
.tool-list h2 {
  margin: 0;
}
.empty,
.tool-row {
  background: #f5f6fa;
  border-radius: 16px;
  padding: 10px 14px;
  margin: 8px 0;
}
.empty {
  padding: 18px;
  color: #696c7a;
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
  background: #e7e9fb;
  color: #444fa7;
  flex-shrink: 0;
}
.tool-row p,
.tool-row details {
  font-size: 14px;
  margin: 6px 0;
  overflow-wrap: anywhere;
}
.failure {
  color: #a12f26;
}
</style>
