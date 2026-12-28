<script setup>
import { t } from './locale.js'
import { computed, nextTick, onUnmounted, ref, watch } from 'vue'
import { describeModel } from './model-labels.js'
import { parseModelMark } from '../desktop/src/renderer/model-roles.ts'
import { API_MODEL_PROVIDERS, OPENAI_DEFAULT_MODEL } from '../desktop/src/shared/api-model-providers.ts'
import { LOCAL_MODEL_PROVIDERS } from '../desktop/src/shared/local-model-providers.ts'
import { enterprise, manualCatalog } from './provider-presets.js'
import { invoke } from '@tauri-apps/api/core'
import { rpc } from './kernel.js'
const props = defineProps({ channel: Object, hasModels: Boolean })
const emit = defineEmits(['saved', 'back'])
const c = props.channel
const cloudPresets = [{ id: 'chatgpt-plan', label: 'ChatGPT' }, ...API_MODEL_PROVIDERS, ...enterprise]
const customPreset = { id: 'openai-compatible', label: 'OpenAI 兼容服务', baseUrl: '' }
const localPresets = LOCAL_MODEL_PROVIDERS.map(preset => ({
  ...preset, label: preset.name || '自定义本地服务', local: true,
}))
const currentPreset = ref(null)
const providerType = computed(() => c?.type || currentPreset.value?.id)
const local = computed(() => c ? c.apiKeyOptional === true || localPresets.some(p => p.id === c.type) : currentPreset.value?.local)
const name = ref(c?.name || ''),
  url = ref(c?.baseUrl || ''),
  key = ref(''),
  location = ref('')
const protocol = ref(c?.apiProtocol || 'chat-completions')
const asDefault = ref(false)
const heading = ref(null)
const cloudLocation = computed(() => !c && currentPreset.value?.location)
const manualOnly = computed(() => manualCatalog(providerType.value))
const showAddress = computed(() => !!c || local.value || currentPreset.value?.id === customPreset.id)
const tokenPlan = computed(() => providerType.value === 'qwen-token-plan')
const effectiveAddress = computed(() => {
  if (!cloudLocation.value) return url.value.trim()
  const input = location.value.trim().toLowerCase()
  if (!input) return ''
  switch (providerType.value) {
    case 'azure': return `https://${input}.openai.azure.com/openai/v1`
    case 'azure-foundry-claude': return `https://${input}.services.ai.azure.com/anthropic/v1`
    case 'bedrock': return `https://bedrock-runtime.${input}.amazonaws.com/anthropic/v1`
    case 'bedrock-openai': return `https://bedrock-runtime.${input}.amazonaws.com/openai/v1`
    default: return ''
  }
})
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
watch([effectiveAddress, key, protocol], ([address]) => {
  routes.value = {}
  reported.value = null
  if (!c || address !== c.baseUrl) {
    available.value = []
    selected.value = []
  }
  msg.value = ''
})
function presetLabel(preset) {
  return ['qwen', 'qwen-token-plan', 'openai-compatible', 'local'].includes(preset.id) ? t(preset.label) : preset.label
}
function endpoint() {
  if (cloudLocation.value) {
    const patterns = { region: /^[a-z]{2}(?:-[a-z0-9]+)+-\d{1,2}$/i, resource: /^[a-z0-9](?:[a-z0-9-]{0,62}[a-z0-9])?$/i }
    if (!patterns[cloudLocation.value].test(location.value.trim()))
      throw Error(t('请输入有效的服务位置'))
  }
  const raw = effectiveAddress.value
  let u
  try { u = new URL(raw) } catch { throw Error(t(local.value ? '请输入有效的服务地址' : '请输入 HTTPS 服务地址')) }
  if ((u.protocol !== 'https:' && !(local.value && u.protocol === 'http:')) || u.username || u.password || u.search || u.hash)
    throw Error(t(local.value ? '请输入有效的服务地址' : '请输入 HTTPS 服务地址'))
  if (c && raw !== c.baseUrl && !key.value.trim() && (!local.value || c.apiKeySet))
    throw Error(t('更换地址后，请重新填写 API Key'))
  return raw
}
function checkedKey() {
  const value = key.value.trim()
  if (!c && !local.value && !value) throw Error(t('请填写 API Key'))
  if (value && ['qwen', 'qwen-global', 'qwen-token-plan'].includes(providerType.value)
    && value.startsWith('sk-sp-') !== tokenPlan.value)
    throw Error(t('请使用与所选百炼渠道匹配的 API Key。'))
  return value
}
function selectProvider(preset) {
  currentPreset.value = preset
  name.value = preset.id === customPreset.id ? '' : presetLabel(preset)
  url.value = preset.local ? '' : preset.baseUrl || ''
  location.value = preset.location === 'region' ? 'us-east-1' : ''
  protocol.value = preset.protocol || 'chat-completions'
  key.value = ''
  available.value = []
  selected.value = []
  manual.value = preset.id === 'openai' ? OPENAI_DEFAULT_MODEL : ''
  msg.value = ''
  asDefault.value = false
  nextTick(() => heading.value?.focus())
}
const addressHint = computed(() => {
  const preset = localPresets.find(item => item.id === providerType.value)
  if (!preset) return 'https://api.deepseek.com/v1'
  return preset.baseUrl.replace('127.0.0.1', '192.168.1.10') || 'http://192.168.1.10:8080/v1'
})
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
  const credential = checkedKey()
  const stored = c && !credential && address === c.baseUrl
  const data = stored
    ? await rpc('provider/models', { id: c.id })
    : await rpc('provider/discover', {
        baseUrl: address,
        type: providerType.value,
        apiKey: credential,
        apiProtocol: protocol.value,
      })
  if (!mounted) return
  routes.value = {
    ...routes.value,
    ...Object.fromEntries(Object.entries(data.capabilities || {}).map(([name, capabilities]) => [name, { capabilities }])),
    ...data.provider?.modelRoutes,
  }
  let models = new Map((data.models || []).map(entry => [parseModelMark(entry).name, entry]))
  // Only prioritize Astra when the account actually lists it.
  if (!c && providerType.value === 'openai' && models.has(OPENAI_DEFAULT_MODEL)) {
    models = new Map([[OPENAI_DEFAULT_MODEL, models.get(OPENAI_DEFAULT_MODEL)], ...models])
  }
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
async function account(disconnect = false) {
  const params = c ? { providerId: c.id, disconnect } : { model: OPENAI_DEFAULT_MODEL }
  const result = await invoke('chatgpt_account', { params })
  const provider = disconnect ? { ...c, apiKeySet: false } : result
  emit('saved', provider, !disconnect, asDefault.value)
}
async function save() {
  const fields = {
    name: name.value.trim(),
    baseUrl: endpoint(),
    models: selected.value,
  }
  if (!fields.name || !fields.models.length)
    throw Error(t('请填写渠道名称并启用至少一个模型'))
  const credential = checkedKey()
  if (credential) fields.apiKey = credential
  const saved = c
    ? await rpc('provider/update', { id: c.id, ...fields })
    : await rpc('provider/create', {
        ...fields,
        type: providerType.value,
        apiProtocol: protocol.value,
        enabled: true,
      })
  key.value = ''
  emit('saved', saved, !!fields.apiKey, asDefault.value)
}
function back() {
  if (busy.value && !discovering.value) return
  if (!c && currentPreset.value && !busy.value) {
    currentPreset.value = null
    key.value = ''
    nextTick(() => heading.value?.focus())
    return
  }
  emit('back')
}
defineExpose({ back })
</script>
<template>
  <header class="settings-topbar">
    <button :disabled="busy && !discovering" @click="back">
      {{ !channel && currentPreset && !discovering ? t('‹ 服务列表') : t('‹ 设置') }}
    </button>
    <h1>{{ t('渠道管理') }}</h1>
  </header>
  <div v-if="!channel && !currentPreset" class="page provider-page">
    <h2 ref="heading" tabindex="-1">{{ t('选择模型服务') }}</h2>
    <section>
      <h3>{{ t('云端服务') }}</h3>
      <div class="provider-options">
        <button v-for="preset in cloudPresets" :key="preset.id" type="button" @click="selectProvider(preset)">
          <span>{{ presetLabel(preset) }}</span>
          <small v-if="preset.id === 'qwen'">{{ t('按量付费') }}</small>
          <small v-else-if="preset.id === 'qwen-token-plan'">{{ t('套餐专属密钥') }}</small>
        </button>
      </div>
    </section>
    <section>
      <h3>{{ t('自定义与局域网') }}</h3>
      <div class="provider-options">
        <button type="button" @click="selectProvider(customPreset)">{{ presetLabel(customPreset) }}</button>
        <button v-for="preset in localPresets" :key="preset.id" type="button" @click="selectProvider(preset)">
          {{ presetLabel(preset) }}
        </button>
      </div>
    </section>
  </div>
  <form v-else-if="providerType === 'chatgpt-plan'" class="page provider-page" @submit.prevent="run(() => account())">
    <h2 ref="heading" tabindex="-1">{{ channel?.name || 'ChatGPT' }}</h2>
    <fieldset :disabled="busy">
      <small>{{ t('在系统浏览器中登录 ChatGPT，授权后自动同步模型。') }}</small>
      <label v-if="!channel && hasModels" class="row provider-default">
        {{ t('将首个启用模型用于新对话') }}<input type="checkbox" v-model="asDefault" />
      </label>
      <button class="solid wide">{{ busy ? t('处理中…') : channel?.apiKeySet ? t('重新连接 ChatGPT') : t('使用 ChatGPT 继续') }}</button>
      <button v-if="channel?.apiKeySet" type="button" @click="run(() => account(true))">{{ t('退出 ChatGPT') }}</button>
      <p v-if="msg" role="status">{{ msg }}</p>
    </fieldset>
  </form>
  <form v-else class="page provider-page" @submit.prevent="run(save)">
    <h2 ref="heading" tabindex="-1">{{ channel ? t('编辑模型渠道') : presetLabel(currentPreset) }}</h2>
    <fieldset :disabled="busy">
      <label v-if="channel || showAddress">
        {{ t('渠道名称') }}<input v-model="name" required :placeholder="t('例如：DeepSeek')" />
      </label>
      <label v-if="showAddress">
        {{ t('服务地址') }}
        <input v-model="url" type="url" required :placeholder="addressHint" autocapitalize="off" spellcheck="false" />
      </label>
      <small v-if="local">{{ t('填写运行模型服务的电脑在局域网中的地址。电脑和手机需要在同一网络。') }}</small>
      <label v-if="cloudLocation">
        {{ cloudLocation === 'region' ? t('AWS 区域') : t('Azure 资源名') }}
        <input v-model.trim="location" required autocapitalize="off" spellcheck="false" />
      </label>
      <label v-if="!channel && currentPreset.id === customPreset.id">
        {{ t('API 协议') }}
        <select v-model="protocol">
          <option value="chat-completions">OpenAI Chat Completions</option>
          <option value="responses">OpenAI Responses</option>
          <option value="anthropic-messages">Anthropic Messages</option>
          <option value="gemini">Google Gemini</option>
        </select>
      </label>
      <label>
        {{ local ? t('API Key（可选）') : 'API Key' }}
        <input v-model="key" type="password" autocomplete="new-password"
          :placeholder="channel?.apiKeySet ? t('留空保留已保存的密钥') : (tokenPlan ? 'sk-sp-…' : local ? '' : t('输入渠道密钥'))" />
      </label>
      <button v-if="!manualOnly" type="button" class="solid" @click="run(discover)">
        {{ discovering ? t('处理中…') : t('连接并拉取模型') }}
      </button>
      <p v-if="msg" role="status">{{ msg }}</p>
      <div v-if="available.length" class="group">
        <small>{{ t('启用的模型') }}</small>
        <label v-for="m in modelRows" class="row channel-model" :key="m.name">
          <span class="model-description">{{ m.name }}<small>{{ m.label }}</small>
            <small v-if="reported && !reported.has(m.name)">{{ t('本次未发现') }}</small>
          </span>
          <input type="checkbox" v-model="selected" :value="m.entry" />
        </label>
      </div>
      <details :open="manualOnly || undefined">
        <summary>{{ t('手动添加模型 ID') }}</summary>
        <label>
          {{ ['azure', 'azure-foundry-claude'].includes(providerType) ? t('部署名称') : t('模型 ID') }}
          <input v-model="manual" autocapitalize="off" spellcheck="false" @keydown.enter.prevent="addManual" />
        </label>
        <button type="button" @click="addManual">{{ t('添加到列表') }}</button>
      </details>
      <label v-if="!channel && hasModels" class="row provider-default">
        {{ t('将首个启用模型用于新对话') }}<input type="checkbox" v-model="asDefault" />
      </label>
      <button class="solid wide" :disabled="!selected.length">{{ t('保存渠道') }}</button>
    </fieldset>
  </form>
</template>

<style scoped>
.provider-page h2 { font-size: 22px; line-height: 1.25; margin: 0 0 16px; }
.provider-page h3 { color: var(--muted); font-size: 14px; margin: 18px 0 8px; }
.provider-options { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(100%, 145px), 1fr)); gap: 8px; }
.provider-options button {
  display: grid;
  align-content: center;
  justify-items: start;
  gap: 3px;
  min-height: 52px;
  padding: 10px 12px;
  text-align: start;
  border: 1px solid var(--border);
  background: var(--surface);
  border-radius: 13px;
  overflow-wrap: anywhere;
}
.provider-options button:active { background: var(--accent-soft); }
.provider-options small { font-size: 12px; }
.provider-default { margin-bottom: 12px; min-height: 44px; }
.provider-default input { flex: none; }
</style>
