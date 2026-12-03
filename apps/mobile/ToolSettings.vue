<script setup>
import { ref } from 'vue'
import { rpc } from './kernel.js'

const props = defineProps({ engine: Object, servers: Array })
const emit = defineEmits(['engine', 'servers', 'back'])
const provider = ref(props.engine?.provider || 'tavily'),
  key = ref(''),
  enabled = ref(props.engine?.enabled ?? true)
const name = ref(''),
  endpoint = ref(''),
  message = ref(''),
  busy = ref(false)
async function run(fn) {
  if (busy.value) return
  busy.value = true
  message.value = ''
  try {
    await fn()
  } catch (e) {
    message.value = e.message || String(e)
  } finally {
    busy.value = false
  }
}
async function saveEngine() {
  const old = props.engine
  if ((!old?.apiKeySet || old.provider !== provider.value) && !key.value.trim())
    throw Error('请填写所选引擎的 API Key')
  const fields = {
    provider: provider.value,
    name: { tavily: 'Tavily', serpapi: 'SerpAPI', 'aliyun-iqs': '阿里云 IQS' }[
      provider.value
    ],
    enabled: enabled.value,
  }
  if (key.value.trim()) fields.apiKey = key.value.trim()
  if (old && old.provider !== fields.provider) fields.baseUrl = ''
  const result = await rpc(old ? 'search/update' : 'search/create', {
    ...fields,
    ...(old ? { id: old.id } : {}),
  })
  key.value = ''
  emit('engine', result)
  message.value = '搜索设置已保存'
}
async function testEngine() {
  const r = await rpc('search/test', { id: props.engine.id, query: 'AIClaw' })
  message.value = '试搜完成 · ' + (r.results?.length || 0) + ' 条结果'
}
async function connect() {
  const id = name.value.trim()
  if (!/^[A-Za-z0-9_-]{1,40}$/.test(id))
    throw Error('服务名称限 1–40 位字母、数字、下划线或短横线')
  if (props.servers.some((s) => s.name === id)) throw Error('服务名称已存在')
  const url = new URL(endpoint.value.trim())
  if (
    url.protocol !== 'https:' ||
    url.username ||
    url.password ||
    url.search ||
    url.hash
  )
    throw Error('请输入不含凭据和查询参数的 HTTPS 地址')
  const r = await rpc('mcp/probe', { server: { url: url.href } })
  if (!r.ok) throw Error(r.error || '无法连接 MCP 服务')
  const tools = (r.tools || []).map((t) => t.name)
  if (!tools.length) throw Error('该服务未提供工具')
  emit('servers', [
    ...props.servers,
    { name: id, url: url.href, tools, enabled: true },
  ])
  name.value = ''
  endpoint.value = ''
  message.value = '已连接 · ' + tools.length + ' 个工具'
}
</script>
<template>
  <header>
    <button :disabled="busy" @click="emit('back')">‹ 设置</button><b>联网工具</b
    ><i />
  </header>
  <div class="page">
    <h1>联网工具</h1>
    <fieldset :disabled="busy">
      <small>联网搜索</small>
      <div class="group">
        <label
          >搜索服务<select v-model="provider">
            <option value="tavily">Tavily</option>
            <option value="serpapi">SerpAPI</option>
            <option value="aliyun-iqs">阿里云 IQS</option>
          </select></label
        >
        <label
          >API Key<input
            type="password"
            autocomplete="off"
            v-model="key"
            :placeholder="
              engine?.apiKeySet && provider === engine.provider
                ? '留空保留现有密钥'
                : '输入搜索服务密钥'
            "
        /></label>
        <label class="row"
          >允许对话联网搜索<input v-model="enabled" type="checkbox"
        /></label>
        <button class="solid" @click="run(saveEngine)">保存搜索设置</button>
        <button v-if="engine?.apiKeySet" @click="run(testEngine)">
          测试已保存的引擎
        </button>
      </div>
      <small>远程 MCP</small>
      <div v-for="s in servers" :key="s.name" class="group">
        <label class="row"
          >{{ s.name
          }}<input
            type="checkbox"
            :checked="s.enabled"
            @change="
              emit(
                'servers',
                servers.map((item) =>
                  item === s ? { ...s, enabled: !s.enabled } : item,
                ),
              )
            "
        /></label>
        <details>
          <summary>{{ s.tools.length }} 个工具</summary>
          <p>{{ s.tools.join(' · ') }}</p>
        </details>
        <button
          @click="
            emit(
              'servers',
              servers.filter((item) => item.name !== s.name),
            )
          "
        >
          移除服务
        </button>
      </div>
      <div class="group">
        <label>服务名称<input v-model="name" placeholder="例如：docs" /></label
        ><label
          >Streamable HTTP 地址<input
            v-model="endpoint"
            type="url"
            placeholder="https://example.com/mcp" /></label
        ><small>支持无需登录的 HTTPS 服务。</small
        ><button class="solid wide" @click="run(connect)">
          连接并添加服务
        </button>
      </div>
    </fieldset>
    <p role="status">{{ busy ? '连接中…' : message }}</p>
  </div>
</template>
