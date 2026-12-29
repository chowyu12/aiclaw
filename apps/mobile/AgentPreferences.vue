<script setup>
import TurnBudget from '../shared/TurnBudget.vue'
import { t, locale } from './locale.js'
import { ref, onMounted } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import { rpc } from './kernel.js'
const props = defineProps({ choices: Array, settings: Object })
const emit = defineEmits(['update', 'back', 'pick-role'])
const set = (key, value) => emit('update', { ...props.settings, [key]: value })
function roleLabel(key) {
  const model = props.choices.find(m => m.roleTools && m.key === props.settings.roles[key])
  return model ? model.name + ' · ' + model.channel : t('未指定')
}

const roles = {
  vision: '图片理解',
  image: '图片生成',
  tts: '生成语音',
  stt: '转写音频',
}
const accounts = ref([]),
  selected = ref(''),
  form = ref(null),
  busy = ref(false),
  error = ref(''),
  tests = ref({})
function back() {
  if (form.value) form.value = null
  else emit('back')
}
defineExpose({ back })
async function run(fn) {
  if (busy.value) return
  busy.value = true
  error.value = ''
  try {
    await fn()
  } catch (e) {
    error.value = String(e.message || e)
  } finally {
    busy.value = false
  }
}
async function mail(method, params = {}) {
  const state = await rpc('mobile/mail/' + method, params)
  accounts.value = state.accounts || []
  selected.value = state.selected
}
onMounted(() => run(() => mail('list')))
async function install(e) {
  const f = e.target.files?.[0]
  e.target.value = ''
  if (!f) return
  if (f.size > 256 * 1024) throw Error(t('技能超过 256 KiB'))
  const text = await f.text()
  const name = text.match(/^name:\s*(.+)$/m)?.[1]?.trim() || f.name
  if (props.settings.skills.some((s) => s.name === name))
    throw Error(t('已导入同名技能'))
  const dir = await invoke('import_skill', { text })
  set('skills', [...props.settings.skills, { name, dir, enabled: true }])
}
function toggle(skill) {
  set(
    'skills',
    props.settings.skills.map((s) =>
      s.dir === skill.dir ? { ...s, enabled: !s.enabled } : s,
    ),
  )
}
async function test(a) {
  tests.value[a.Address] = await rpc('mobile/mail/test', { Address: a.Address })
}
function testSummary({imap, smtp}) {
  const status = value => value.ok ? t('正常') : value.error
  return t('收信：{imap} · 发信：{smtp}', {imap:status(imap), smtp:status(smtp)})
}
</script>
<template>
  <header>
    <button @click="back">{{ t('‹ 设置') }}</button><b>{{ t('本机 Agent') }}</b><i />
  </header>
  <div class="page">
    <div class="group">
      <label>
        {{ t('推理摘要') }}
        <select :value="settings.reasoningSummary || 'none'" @change="set('reasoningSummary', $event.target.value)">
          <option value="none">{{ t('不请求摘要') }}</option>
          <option value="auto">{{ t('自动摘要') }}</option>
          <option value="concise">{{ t('简短摘要') }}</option>
          <option value="detailed">{{ t('详细摘要') }}</option>
        </select>
      </label>
      <small>{{ t('适用于支持推理摘要的 Responses 模型，改动在新会话生效。') }}</small>
    </div>
    <div class="group"><TurnBudget :english="locale === 'en'" /></div>
    <small>{{ t('多模态模型') }}</small>
    <div class="group">
      <button v-for="(label, key) in roles" :key="key" type="button" class="settings-model-trigger"
        :aria-label="t(label)" aria-haspopup="dialog" @click="emit('pick-role', {key, label})">
        <span><b>{{ t(label) }}</b><small>{{ roleLabel(key) }}</small></span>
        <span aria-hidden="true">›</span>
      </button>
    </div>
    <small>{{ t('工具执行') }}</small>
    <div class="group">
      <label class="row"
        >Code Mode<input
          type="checkbox"
          :checked="settings.codeMode"
          @change="set('codeMode', $event.target.checked)"
      /></label>
    </div>
    <small>{{ t('本地技能') }}</small>
    <div class="group">
      <label v-for="s in settings.skills" class="row" :key="s.dir"
        >{{ s.name
        }}<input type="checkbox" :checked="s.enabled" @change="toggle(s)"
      /></label>
      <label
        >{{ t('导入指令技能 SKILL.md') }}<input
          type="file"
          accept=".md"
          :disabled="busy"
          @change="(e) => run(() => install(e))"
      /></label>
    </div>
    <small>{{ t('邮箱连接') }}</small>
    <div class="group">
      <div v-for="a in accounts" :key="a.Address">
        <b>{{ a.Address }}</b>
        <div class="row">
          <button
            :disabled="busy || selected === a.Address"
            @click="run(() => mail('select', { Address: a.Address }))"
          >
            {{ selected === a.Address ? t('对话使用中') : t('用于对话') }}</button
          ><button :disabled="busy" @click="run(() => test(a))">{{ t('测试') }}</button
          ><button @click="form = { ...a, existing: true }">{{ t('编辑') }}</button>
        </div>
        <small v-if="tests[a.Address]">{{ testSummary(tests[a.Address]) }}</small>
      </div>
      <button @click="form = { Address: '', Password: '' }">{{ t('＋ 添加邮箱') }}</button>
      <form
        v-if="form"
        @submit.prevent="
          run(async () => {
            await mail('save', form)
            form = null
          })
        "
      >
        <label
          >{{ t('邮箱地址') }}<input
            type="email"
            v-model="form.Address"
            required
            :readonly="form.existing"
        /></label>
        <label
          >{{ t('授权码') }}<input
            type="password"
            v-model="form.Password"
            autocomplete="new-password"
            :required="!form.existing"
            :placeholder="t('编辑时留空保留')"
        /></label>
        <details>
          <summary>{{ t('服务器和登录名') }}</summary>
          <label>{{ t('登录名') }}<input v-model="form.Username" /></label
          ><label>{{ t('IMAP 服务器') }}<input v-model="form.IMAPHost" /></label
          ><label
            >{{ t('IMAP 端口') }}<input
              type="number"
              min="1"
              max="65535"
              v-model.number="form.IMAPPort" /></label
          ><label>{{ t('SMTP 服务器') }}<input v-model="form.SMTPHost" /></label
          ><label
            >{{ t('SMTP 端口') }}<input
              type="number"
              min="1"
              max="65535"
              v-model.number="form.SMTPPort"
          /></label>
        </details>
        <button class="solid" :disabled="busy">{{ t('保存') }}</button
        ><button type="button" @click="form = null">{{ t('取消') }}</button>
        <button
          v-if="form.existing"
          type="button"
          :disabled="busy"
          @click="
            run(async () => {
              await mail('delete', { Address: form.Address })
              form = null
            })
          "
        >
          {{ t('移除连接') }}
        </button>
      </form>
    </div>
    <p role="status">{{ busy ? t('处理中…') : error }}</p>
  </div>
</template>
