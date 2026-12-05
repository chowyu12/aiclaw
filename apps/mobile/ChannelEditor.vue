<script setup>
import { t } from './locale.js'
import { computed, onUnmounted, ref, watch } from 'vue'
import { describeModel } from './model-labels.js'
import { parseModelMark } from '../desktop/src/renderer/model-roles.ts'
import { rpc } from './kernel.js'
const props = defineProps({ channel: Object })
const emit = defineEmits(['saved', 'back'])
const c = props.channel
const name = ref(c?.name || ''),
  url = ref(c?.baseUrl || ''),
  key = ref('')
const available = ref([...(c?.models || [])]),
  selected = ref([...(c?.models || [])]),
  msg = ref(''),
  busy = ref(false),
  discovering = ref(false),
  manual = ref('')
const routes = ref(c?.modelRoutes || {})
const reported = ref(null)
let mounted = true
onUnmounted(() => { mounted = false })
const modelRows = computed(() => available.value.map(entry => ({ entry, ...describeModel(entry, routes.value) })))
watch([url, key], ([address]) => {
  routes.value = {}
  reported.value = null
  if (!c || address !== c.baseUrl) {
    available.value = []
    selected.value = []
  }
  msg.value = ''
})
function endpoint() {
  const raw = url.value.trim(),
    u = new URL(raw)
  if (u.protocol !== 'https:' || u.username || u.password)
    throw Error(t('请输入 HTTPS 服务地址'))
  if (c && raw !== c.baseUrl && !key.value.trim())
    throw Error(t('更换地址后，请重新填写 API Key'))
  return raw
}
async function run(fn) {
  if (busy.value) return
  busy.value = true
  discovering.value = fn === discover
  msg.value = ''
  try {
    await fn()
  } catch (e) {
    msg.value = e.message || String(e)
  } finally {
    busy.value = false
    discovering.value = false
  }
}
async function discover() {
  const address = endpoint()
  if (!c && !key.value.trim()) throw Error(t('请填写 API Key'))
  const stored = c && !key.value && address === c.baseUrl
  const data = stored
    ? await rpc('provider/models', { id: c.id })
    : await rpc('provider/discover', {
        baseUrl: address,
        apiKey: key.value.trim(),
        apiProtocol: c?.apiProtocol || 'chat-completions',
      })
  if (!mounted) return
  routes.value = {
    ...routes.value,
    ...Object.fromEntries(Object.entries(data.capabilities || {}).map(([name, capabilities]) => [name, { capabilities }])),
    ...data.provider?.modelRoutes,
  }
  const models = new Map((data.models || []).map(entry => [parseModelMark(entry).name, entry]))
  reported.value = new Set(models.keys())
  const kept = new Map(available.value.map(entry => [parseModelMark(entry).name, entry]))
  const enabled = new Set(selected.value.map(entry => parseModelMark(entry).name))
  available.value = [...new Map([...models, ...kept]).values()]
  selected.value = available.value.filter(entry => {
    const { name } = parseModelMark(entry)
    return kept.has(name) ? enabled.has(name) : !c
  })
  msg.value = models.size
    ? t('已连接 · 发现 {count} 个模型', {count:models.size})
    : t('渠道没有返回模型，可手动填写模型 ID')
}
function addManual() {
  const m = manual.value.trim()
  const name = parseModelMark(m).name
  if (!name) return
  const entry = available.value.find(existing => parseModelMark(existing).name === name) || name
  if (!available.value.includes(entry)) available.value.push(entry)
  if (!selected.value.includes(entry)) selected.value.push(entry)
  manual.value = ''
}
async function save() {
  const fields = {
    name: name.value.trim(),
    baseUrl: endpoint(),
    models: selected.value,
  }
  if (!fields.name || !fields.models.length)
    throw Error(t('请填写渠道名称并启用至少一个模型'))
  if (!c && !key.value.trim()) throw Error(t('请填写 API Key'))
  if (key.value.trim()) fields.apiKey = key.value.trim()
  const saved = c
    ? await rpc('provider/update', { id: c.id, ...fields })
    : await rpc('provider/create', {
        ...fields,
        type: 'openai-compatible',
        apiProtocol: 'chat-completions',
        enabled: true,
      })
  key.value = ''
  emit('saved', saved, !!fields.apiKey)
}
function back() {
  if (!busy.value || discovering.value) emit('back')
}
defineExpose({ back })
</script>
<template>
  <header>
    <button :disabled="busy && !discovering" @click="back">{{ t('‹ 设置') }}</button
    ><small>{{ t('渠道管理') }}</small>
  </header>
  <form class="page" @submit.prevent="run(save)">
    <h1>{{ channel ? t('编辑模型渠道') : t('添加模型渠道') }}</h1>
    <fieldset :disabled="busy">
      <label
        >{{ t('渠道名称') }}<input v-model="name" required :placeholder="t('例如：DeepSeek')"
      /></label>
      <label
        >{{ t('服务地址') }}<input
          v-model="url"
          type="url"
          required
          placeholder="https://api.deepseek.com/v1"
      /></label>
      <label
        >API Key<input
          v-model="key"
          type="password"
          autocomplete="off"
          :placeholder="channel ? t('留空保留已保存的密钥') : t('输入渠道密钥')"
      /></label>
      <button type="button" class="solid" @click="run(discover)">
        {{ busy ? t('处理中…') : t('连接并拉取模型') }}
      </button>
      <p role="status">{{ msg }}</p>
      <div v-if="available.length" class="group">
        <small>{{ t('启用的模型') }}</small>
        <label v-for="m in modelRows" class="row channel-model" :key="m.name">
          <span class="model-description">{{ m.name }}<small>{{ m.label }}</small>
            <small v-if="reported && !reported.has(m.name)">{{ t('本次未发现') }}</small>
          </span>
          <input type="checkbox" v-model="selected" :value="m.entry" />
        </label>
      </div>
      <details>
        <summary>{{ t('手动添加模型 ID') }}</summary>
        <label
          >{{ t('模型 ID') }}<input
            v-model="manual"
            @keydown.enter.prevent="addManual" /></label
        ><button type="button" @click="addManual">{{ t('添加到列表') }}</button>
      </details>
      <button class="solid wide" :disabled="!selected.length">{{ t('保存渠道') }}</button>
    </fieldset>
  </form>
</template>
