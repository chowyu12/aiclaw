<script setup>
import { onMounted, onUnmounted, ref, computed, watch, nextTick } from 'vue'
import MessageMarkdown from './MessageMarkdown.vue'
import GeneratedMedia from './GeneratedMedia.vue'
import AgentPreferences from './AgentPreferences.vue'
import { readAttachment, bindDocuments } from './documents.js'
import { stopReading, readAloud } from './speech.js'
import { preparePhoto } from './photo.js'
import UpdateCheck from './UpdateCheck.vue'
import ToolSettings from './ToolSettings.vue'
import ChannelEditor from './ChannelEditor.vue'
import { onBackButtonPress } from '@tauri-apps/api/app'
import { invoke } from '@tauri-apps/api/core'
import { start, rpc, send } from './kernel.js'

const sessions = ref([]),
  providers = ref([]),
  items = ref([]),
  approvals = ref([])
const visibleItems = computed(() => items.value.filter(i =>
  !(i.kind === 'notice' && i.phase === 'save') && (i.text || i.toolName || i.images?.length)
))
const current = ref(''),
  active = ref(false),
  busy = ref(false),
  ready = ref(false)
const draft = ref(''),
  error = ref(''),
  page = ref('chat'),
  panel = ref(''),
  editing = ref(null)
const files = ref([]),
  attachments = ref([]),
  selected = ref(''),
  scroller = ref(null)
const modelId = (p, m) => JSON.stringify([p, m.split('#')[0]])
const choices = computed(() =>
  providers.value
    .filter((p) => p.enabled)
    .flatMap((p) =>
      p.models.map((m) => ({
        key: modelId(p.id, m),
        provider: p.id,
        name: m.split('#')[0],
        channel: p.name,
        vision: p.modelRoutes?.[m.split('#')[0]]?.capabilities?.vision,
        seesImages: (m.split('#')[1]||'').split(',').includes('vision'),
      })),
    ),
)
const modelQuery = ref('')
const matchingModels = computed(() => {
  const words = modelQuery.value.toLowerCase().trim().split(/\s+/)
  return choices.value.filter(m => {
    const label = (m.name + ' ' + m.channel).toLowerCase()
    return words.every(word => label.includes(word))
  })
})
function openModels() {
  modelQuery.value = ''
  panel.value = 'models'
}
const savedDefault = ref(localStorage.getItem('mobile-model') || '')
const approval = ref(localStorage.getItem('mobile-approval') !== 'off')
const defaultChoice = computed(
  () =>
    choices.value.find((m) => m.key === savedDefault.value) || choices.value[0],
)
const chosen = computed(() =>
  choices.value.find((m) => m.key === selected.value),
)
const engines = ref([])
const searchEnabled = computed(() => engines.value.some(e => e.enabled && e.apiKeySet))
const remoteServers = ref(
  JSON.parse(localStorage.getItem('mobile-mcp') || '[]'),
)
function saveServers(servers) {
  localStorage.setItem('mobile-mcp', JSON.stringify(servers))
  remoteServers.value = servers
}
function toolConfig() {
  const enabledBuiltins = [
    'read_file',
    'write_file',
    'edit_file',
    'list_dir',
    'search_files',
    'current_time',
    'read_office',
    'write_docx',
    'edit_docx',
    'write_xlsx',
    'write_pptx',
  ]
  if (searchEnabled.value)
    enabledBuiltins.push('web_search')
  return {
    enabledBuiltins,
    roles: Object.fromEntries(Object.entries(prefs.value.roles).flatMap(([role,key])=>{
      const m=choices.value.find(entry=>entry.key===key)
      return m ? [[role,{providerId:m.provider,model:m.name}]] : []
    })),
    modelSeesImages: !!(chosen.value?.seesImages || chosen.value?.vision==='supported'),
    skillDirs:prefs.value.skills.filter(s=>s.enabled).map(s=>s.dir),
    enableAttachments:true,enableEmail:true,codeMode:prefs.value.codeMode,
    mcpServers: Object.fromEntries(
      remoteServers.value
        .filter((s) => s.enabled)
        .map((s) => [s.name, { url: s.url }]),
    ),
    approvalPolicy: approval.value ? 'always' : 'on-write',
  }
}
const settingsView = ref(null)
const photos = ref([])
const prefs = ref(JSON.parse(localStorage.getItem('mobile-agent-prefs') || '{"skills":[],"roles":{},"codeMode":false}'))
function savePrefs(value) {
  localStorage.setItem('mobile-agent-prefs',JSON.stringify(value))
  prefs.value=value
}
const reading=ref(false)
let playTicket=0
function silence() {
  playTicket++
  if(reading.value) Promise.resolve(stopReading()).catch(e=>{error.value=String(e)})
  reading.value=false
}
async function speakReply() {
  if(reading.value){silence();return}
  const nodes=scroller.value?.querySelectorAll('.message-markdown')
  const node=nodes?.[nodes.length-1]
  const text=(node?.innerText || node?.textContent)?.trim()
  if(!text)return
  const ticket=++playTicket
  reading.value=true
  try {await readAloud(text)} catch(e){if(ticket===playTicket)error.value=String(e.message||e)}
  finally{if(ticket===playTicket)reading.value=false}
}
function appendDraft(text) {
  if (text) draft.value = [draft.value.trimEnd(), text].filter(Boolean).join('\n')
}
async function dictate() {
  silence()
  const result = await invoke('plugin:device-permissions|dictate')
  appendDraft(result.text)
  panel.value = ''
}
async function sendLocation() {
  if (!chosen.value) throw Error('请先选择模型')
  if (!navigator.geolocation) throw Error('设备不支持定位')
  const position = await new Promise((resolve,reject) =>
    navigator.geolocation.getCurrentPosition(resolve, err => reject(Error(
      err.code === 1 ? '未获得定位权限，可在系统设置中允许' : '未能获取位置，请确认定位已开启后重试'
    )), {enableHighAccuracy:false,timeout:12000,maximumAge:60000}))
  await startTurn('我的位置：' + position.coords.latitude.toFixed(4) + ', ' + position.coords.longitude.toFixed(4))
  panel.value = ''
}
async function capturePhoto(e) {
  const files = Array.from(e.target.files || [])
  e.target.value = ''
  if (!files.length) return
  if (files.length + photos.value.length > 4) throw Error('每条消息最多附 4 张图片')
  const next = [...photos.value]
  for (const file of files) next.push(await preparePhoto(file))
  if(next.reduce((n,image)=>n+Math.floor(image.replace(/=+$/,'').length*3/4),0)>8*1024*1024)throw Error('图片总大小超过 8 MiB，请减少图片')
  photos.value = next
  panel.value = ''
}
const preview = ref(null)
async function openPreviewInBrowser() {
  try { await invoke('plugin:opener|open_url', { url: preview.value.url }) }
  catch { error.value = '无法打开浏览器'; preview.value = null }
}
function androidBack() {
  if (preview.value) { preview.value = null; return }
  if (error.value) {
    error.value = ''
    return
  }
  if (approvals.value.length) return
  if (panel.value) {
    panel.value = panel.value === 'files' ? 'tools' : ''
    return
  }
  if (settingsView.value) settingsView.value.back()
  else if (page.value === 'settings') navigate('chat')
  else if (page.value === 'chat') {
    invoke('plugin:device-permissions|minimize').catch(e => { error.value = String(e.message || e) })
  }
}

let backListener
onMounted(() => {
  if (/Android/i.test(navigator.userAgent)) {
    backListener = onBackButtonPress(androidBack)
    backListener.catch(e => { error.value = String(e.message || e) })
  }
})
onUnmounted(() => {
  silence()
  backListener?.then(listener => listener.unregister()).catch(console.error)
})
function navigate(to) {
  page.value = to
  panel.value = ''
  error.value = ''
}
function edit(c) {
  editing.value = c
  navigate('channel')
}
function setDefault(value) {
  savedDefault.value = value
  localStorage.setItem('mobile-model', value)
  if (!current.value) selected.value = value
}
async function choose(m) {
  if (current.value)
    await rpc('session/configure', {
      sessionId: current.value,
      model: { providerId: m.provider, model: m.name },
    })
  selected.value = m.key
  panel.value = ''
}
async function setApproval(e) {
  const on = e.target.checked
  try {
    if (current.value)
      await rpc('session/configure', {
        sessionId: current.value,
        approvalPolicy: on ? 'always' : 'on-write',
      })
  } catch (err) {
    e.target.checked = approval.value
    throw err
  }
  approval.value = on
  localStorage.setItem('mobile-approval', on ? 'on' : 'off')
}
function saved(c) {
  providers.value = [...providers.value.filter((p) => p.id !== c.id), c]
  if (!current.value) selected.value = defaultChoice.value?.key || ''
  navigate('settings')
}
async function openFiles() {
  files.value = await invoke('workspace_files')
  panel.value = 'files'
}
function bottom() {
  nextTick(() => {
    if (scroller.value) scroller.value.scrollTop = scroller.value.scrollHeight
  })
}
watch(
  () => items.value.at(-1)?.text,
  () => {
    const el = scroller.value
    if (el && el.scrollHeight - el.scrollTop - el.clientHeight < 180) bottom()
  },
)
let paths
async function action(fn) {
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
async function refresh() {
  sessions.value = (await rpc('session/list')).sessions || []
}
function event(f) {
  const p = f.params || {}
  if (f.method === 'host/requestCancelled') {
    approvals.value = approvals.value.filter((x) => x.id !== p.id)
    return
  }
  if (f.id != null) {
    if (f.method === 'attachment/request') {
      readAttachment(p).then(result => send({id:f.id,result}), e => send({id:f.id,error:{code:-32602,message:String(e.message||e)}})).catch(e=>{error.value=String(e)})
    } else if (f.method === 'approval/request') approvals.value.push(f)
    else
      send({
        id: f.id,
        error: { code: -32601, message: 'Unsupported mobile host request' },
      }).catch((e) => (error.value = String(e)))
    return
  }
  if (p.sessionId !== current.value) return
  if (f.method === 'turn/started') active.value = true
  if (f.method === 'turn/completed') {
    active.value = false
    if (p.error) error.value = p.error
    refresh().catch((e) => (error.value = String(e)))
    return
  }
  if (f.method === 'error') error.value = p.message
  if (p.item) {
    const old = items.value.findIndex((x) => x.id === p.item.id)
    if (old < 0) items.value.push(p.item)
    else items.value.splice(old, 1, p.item)
  }
  if (f.method === 'item/delta') {
    const item = items.value.find((x) => x.id === p.itemId)
    if (item) item.text = (item.text || '') + p.delta
  }
}
async function select(id) {
  silence()
  panel.value = ''
  attachments.value = []
  photos.value = []
  draft.value = ''
  if (!id) {
    current.value = ''
    items.value = []
    selected.value = defaultChoice.value?.key || ''
    return
  }
  const session = await rpc('session/resume', {
    sessionId: id,
    refresh: toolConfig(),
  })
  if (session.workspace !== paths.workspace)
    await rpc('session/configure', {
      sessionId: id,
      workspace: paths.workspace,
    })
  current.value = id
  active.value = !!session.turnId
  selected.value = modelId(session.providerId, session.model || '')
  if (!active.value)
    await rpc('session/configure', {
      sessionId: id,
      approvalPolicy: approval.value ? 'always' : 'on-write',
    })
  items.value = (await rpc('session/history', { sessionId: id })).items || []
}
onMounted(() =>
  action(async () => {
    paths = await start(event)
    ready.value = true
    providers.value = (await rpc('provider/list')).providers || []
    selected.value = defaultChoice.value?.key || ''
    engines.value = (await rpc('search/list')).engines || []
    await refresh()
    if (sessions.value.length) await select(sessions.value[0].id)
  }),
)
async function submit() {
  const text = [
    draft.value.trim(),
    ...attachments.value.map(a=>'附件：'+a.name),
  ]
    .filter(Boolean)
    .join('\n')
  if (!text && !photos.value.length) return
  await startTurn(text, photos.value, attachments.value)
  draft.value = ''
  attachments.value = []
  photos.value = []
}
async function startTurn(text, images, documents=[]) {
  silence()
  if(images?.length && chosen.value?.vision==='unsupported' && !toolConfig().roles.vision) {
    throw Error('当前模型无法识图，请切换视觉模型或在设置中指定图片理解模型')
  }
  if (!current.value) {
    const p = chosen.value
    if (!p) throw Error('请先配置模型')
    const r = await rpc('session/start', {
      model: { providerId: p.provider, model: p.name },
      workdir: paths.workspace,
      protectedPaths: [paths.dataHome],
      ...toolConfig(),
    })
    current.value = r.sessionId
    await refresh()
  } else {
    await rpc('session/resume', {
      sessionId: current.value,
      refresh: toolConfig(),
    })
  }
  await bindDocuments(current.value,documents)
  active.value = true
  try {
    await rpc('turn/start', {
      sessionId: current.value,
      text,
      images,
      audioPaths:documents.filter(a=>/^(audio\/)/.test(a.file.type)).map(a=>paths.workspace+'/'+a.name),
      utcOffsetMinutes: -new Date().getTimezoneOffset(),
      requestId: Array.from(crypto.getRandomValues(new Uint8Array(16)), (n) =>
        n.toString(16).padStart(2, '0'),
      ).join(''),
    })
    bottom()
  } catch (e) {
    active.value = false
    throw e
  }
}
async function importFile(e) {
  const files=Array.from(e.target.files||[])
  e.target.value=''
  if(files.length+attachments.value.length>32) throw Error('每次最多添加 32 个附件')
  for(const f of files){
    if(!f.size||f.size>25*1024*1024) throw Error('文件应在 1 字节至 25 MiB 之间')
    const id=Array.from(crypto.getRandomValues(new Uint8Array(16)),n=>n.toString(16).padStart(2,'0')).join('')
    const reader=new FileReader()
    const encoded=await new Promise((resolve,reject)=>{
      reader.onload=()=>resolve(String(reader.result).split(',')[1])
      reader.onerror=()=>reject(reader.error)
      reader.readAsDataURL(f)
    })
    const name=await invoke('import_file',{name:f.name,encoded}) || f.name
    attachments.value.push({id,file:f,name})
  }
  panel.value = ''
}
async function answer(f, approved) {
  await send({ id: f.id, result: { approved, scope: 'once' } })
  approvals.value = approvals.value.filter((x) => x.id !== f.id)
}
</script>
<template>
  <div class="shell">
    <ToolSettings
      ref="settingsView"
      v-if="page === 'network'"
      :engines="engines"
      :servers="remoteServers"
      @engines="engines = $event"
      @servers="saveServers"
      @back="navigate('settings')"
    />
    <ChannelEditor
      ref="settingsView"
      v-else-if="page === 'channel'"
      :channel="editing"
      @back="navigate('settings')"
      @saved="saved"
    />
    <AgentPreferences v-else-if="page==='agent'" ref="settingsView" :choices="choices" :settings="prefs" @back="navigate('settings')" @update="savePrefs"/>
    <template v-else-if="page === 'settings'"
      ><header>
        <button @click="navigate('chat')">‹ 对话</button><b>设置</b><i />
      </header>
      <div class="page">
        <h1>设置</h1>
        <small>模型与渠道</small>
        <div class="group">
          <div class="row">
            <b>模型渠道</b
            ><button class="accent" @click="edit(null)">＋ 添加</button>
          </div>
          <p v-if="!providers.length">添加渠道后即可选择对话模型。</p>
          <button
            class="row wide"
            v-for="p in providers"
            :key="p.id"
            @click="edit(p)"
          >
            <span>{{ p.name }}</span
            ><small>{{ p.models.length }} 个模型 ›</small>
          </button>
        </div>
        <small>对话偏好</small>
        <div class="group">
          <label
            >新对话默认模型<select
              v-if="choices.length"
              :value="defaultChoice?.key"
              @change="setDefault($event.target.value)"
            >
              <option v-for="m in choices" :value="m.key" :key="m.key">
                {{ m.channel }} · {{ m.name }}
              </option>
            </select></label
          >
          <label class="row"
            >工作区内写文件也需确认<input
              type="checkbox"
              :checked="approval"
              :disabled="active || busy"
              @change="(e) => action(() => setApproval(e))"
          /></label>
        </div>
        <small>工具与连接</small
        ><button class="row group wide" @click="navigate('network')">
          联网搜索与 MCP
          <small
            >{{ searchEnabled ? '搜索已启用 · ' : ''
            }}{{ remoteServers.filter((s) => s.enabled).length }} 个服务
            ›</small
          >
        </button>
        <small>本机 Agent</small>
        <button class="row group wide" @click="navigate('agent')">多模态、邮箱与技能 <small>当前设备 ›</small></button>
        <UpdateCheck />
      </div></template
    >
    <template v-else
      ><header>
        <button class="icon" aria-label="会话历史" @click="panel = 'history'">
          ☰</button
        ><strong>AIClaw</strong
        ><button class="icon" aria-label="设置" @click="navigate('settings')">
          ⚙
        </button>
      </header>
      <section ref="scroller" class="thread">
        <div v-if="!items.length" class="welcome">
          <img class="mark" src="./src-tauri/icons/64x64.png" alt="AIClaw" />
          <h1>今天想聊什么？</h1>
          <p>
            {{
              choices.length
                ? '写点什么，或带一份文件来。'
                : '先连接一个模型渠道，开始第一次对话。'
            }}
          </p>
          <button
            v-if="!choices.length"
            class="solid"
            :disabled="!ready"
            @click="edit(null)"
          >
            添加模型渠道
          </button>
        </div>
        <article
          v-for="i in visibleItems"
          :key="i.id"
          :class="{ mine: i.kind === 'userMessage' }"
        >
          <template v-if="i.kind === 'userMessage'"><button v-for="(image, n) in i.images" :key="n" class="photo-open" aria-label="预览照片" @click="preview = { type: 'image', url: 'data:image/png;base64,' + image }"><img class="chat-photo" :src="'data:image/png;base64,'+image" alt="发送的照片" /></button></template>
          <template v-if="i.kind === 'agentMessage'"
            ><b class="byline"><img src="./src-tauri/icons/32x32.png" alt="" /> AIClaw</b></template
          >
          <details v-if="i.kind === 'llm' || i.kind === 'reasoning'" class="reasoning-step">
            <summary>
              思考过程
              <small v-if="i.thinkMs > 0">
                {{ i.thinkMs < 1000 ? '少于 1 秒' : Math.round(i.thinkMs / 1000) + ' 秒' }}
              </small>
            </summary>
            <div class="reasoning-text">{{ i.text }}</div>
          </details>
          <details v-else-if="i.toolName">
            <summary>{{ i.toolName }}</summary>
            {{ i.text || i.toolResult || i.summary }}
          </details>
          <MessageMarkdown v-else-if="i.kind === 'agentMessage'" :text="i.text || ''" @preview="preview = $event" />
          <div v-else>{{ i.text }}</div>
          <GeneratedMedia v-for="path in (i.artifacts||[]).filter(p=>/^generated\/.+\.(png|jpe?g|webp|mp3|wav)$/i.test(p))" :name="path" :key="path" @preview="preview=$event"/>
        </article>
      </section>
      <footer>
        <div class="composer">
          <button v-for="(photo,index) in photos" :key="index" class="composer-attachment" aria-label="移除照片" @click="photos.splice(index,1)"><img class="photo-thumb" :src="'data:image/png;base64,'+photo" alt=""> 照片 ×</button>
          <button v-for="a in attachments" :key="a.id" class="composer-attachment" @click="attachments.splice(attachments.indexOf(a),1)">{{ a.file.name }} ×</button>
          <div class="composer-field">
            <span aria-hidden="true">{{ draft + ' ' }}</span>
            <textarea v-model="draft" rows="1" placeholder="给 AIClaw 发消息…" aria-label="消息"></textarea>
          </div>
          <div class="composer-toolbar">
            <button class="composer-add" aria-label="附件与文件" @click="panel = 'tools'">
              <span aria-hidden="true">+</span>
            </button>
            <button class="composer-model" :disabled="active || busy" @click="openModels">
              <span>{{ chosen?.name || '选择模型' }}</span>
              <i aria-hidden="true"></i>
            </button>
            <button class="voice-play" :aria-label="reading?'停止朗读':'朗读最新回复'" :aria-pressed="reading" :disabled="active||!items.some(i=>i.kind==='agentMessage' && i.text)" @click="speakReply">
              <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M4 10v4m4-8v12m4-15v18m4-15v12m4-8v4"/></svg>
            </button>
            <button
              v-if="active"
              class="composer-stop"
              @click="
                action(() => rpc('turn/interrupt', { sessionId: current }))
              "
            >
              停止</button
            ><button
              v-else
              class="composer-send"
              aria-label="发送"
              :disabled="
                busy || !ready || !chosen || (!draft.trim() && !attachments.length && !photos.length)
              "
              @click="action(submit)"
            >
              <span aria-hidden="true">↑</span>
            </button>
          </div>
        </div>
      </footer></template
    >
    <div v-if="panel" class="veil" @click.self="panel = ''">
      <aside class="sheet" :class="{ 'model-picker': panel === 'models' }">
        <div class="row">
          <h2>
            {{
              {
                history: '会话',
                tools: '附件与文件',
                files: '工作区文件',
                models: '切换模型',
              }[panel]
            }}
          </h2>
          <button aria-label="关闭" @click="panel = ''">×</button>
        </div>
        <template v-if="panel === 'history'"
          ><button :disabled="active || busy" @click="action(() => select(''))">
            ＋ 新对话</button
          ><button
            class="row wide"
            v-for="s in sessions"
            :key="s.id"
            :disabled="active || busy"
            @click="action(() => select(s.id))"
          >
            {{ s.title || '未命名会话' }} {{ current === s.id ? '✓' : '' }}
          </button></template
        >
        <template v-if="panel === 'models'">
          <input v-model="modelQuery" class="model-query" type="search"
            aria-label="搜索模型或渠道" placeholder="搜索模型或渠道" autocomplete="off"
            autocapitalize="none" :spellcheck="false" />
          <div class="model-results">
            <button v-for="m in matchingModels" :key="m.key" class="row wide"
              :aria-pressed="chosen?.key === m.key" @click="action(() => choose(m))">
              <span>{{ m.name }}</span>
              <small>{{ m.channel }} {{ chosen?.key === m.key ? '✓' : '' }}</small>
            </button>
            <p v-if="!matchingModels.length" role="status">{{ choices.length ? '没有匹配的模型' : '暂无已启用的模型' }}</p>
          </div>
          <button @click="navigate('settings')">管理模型渠道 ›</button>
        </template>
        <div v-if="panel === 'tools'" class="file-actions">
          <label class="file-action">
            <span class="file-icon" aria-hidden="true">
              <svg viewBox="0 0 24 24"><path d="M12 16V4m-5 5 5-5 5 5M4 15v4a1 1 0 0 0 1 1h14a1 1 0 0 0 1-1v-4"/></svg>
            </span>
            <span><b>导入文件</b><small>文档、音频或压缩包 · 每个最大 25 MiB</small><small>「最近」为空时，从侧栏打开下载目录</small></span>
            <i aria-hidden="true"></i>
            <input type="file" aria-label="导入文件" :disabled="busy"
              multiple accept="text/*,audio/*,.md,.json,.csv,.pdf,.doc,.docx,.xls,.xlsx,.ppt,.pptx,.zip,.7z,.rar,.tar,.gz,.tgz"
              @change="(e) => action(() => importFile(e))" />
          </label>
          <label class="file-action">
            <span class="file-icon" aria-hidden="true"><svg viewBox="0 0 24 24"><path d="M3 7h4l2-3h6l2 3h4v13H3Z"/><circle cx="12" cy="13" r="3.5"/></svg></span>
            <span><b>拍照</b><small>拍摄后可预览，再发送给支持图片的模型</small></span><i aria-hidden="true"></i>
            <input type="file" accept="image/*" capture="environment" aria-label="拍照" :disabled="busy || active" @change="e => action(() => capturePhoto(e))" />
          </label>
          <label class="file-action"><span class="file-icon" aria-hidden="true">▧</span><span><b>从相册选择</b><small>最多 4 张，可一起提问</small></span>
            <input type="file" multiple accept="image/*" aria-label="从相册选择" :disabled="busy||active" @change="e=>action(()=>capturePhoto(e))"></label>
          <button class="file-action" :disabled="busy" @click="action(openFiles)">
            <span class="file-icon folder" aria-hidden="true">
              <svg viewBox="0 0 24 24"><path d="M3 8V6a1 1 0 0 1 1-1h5l2 3h9a1 1 0 0 1 1 1v9a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1V8Z"/></svg>
            </span>
            <span><b>工作区文件</b><small>查看文件或另存到设备</small></span>
            <i aria-hidden="true"></i>
          </button>
          <button class="file-action" :disabled="busy || active" @click="action(dictate)">
            <span class="file-icon" aria-hidden="true">♪</span><span><b>语音输入</b><small>识别为文字后可编辑</small></span><i aria-hidden="true"></i>
          </button>
          <button class="file-action" :disabled="busy || active" @click="action(sendLocation)">
            <span class="file-icon" aria-hidden="true">⌖</span><span><b>发送位置</b><small>将当前位置单独发送到对话</small></span><i aria-hidden="true"></i>
          </button>
        </div>
        <template v-if="panel === 'files'">
          <p v-if="!files.length" class="file-empty">工作区暂无文件</p>
          <div class="workspace-file" v-for="f in files" :key="f">
            <span>{{ f }}</span>
            <button :disabled="busy" @click="action(() => invoke('export_file', { name: f }))">另存为</button>
          </div>
        </template>
      </aside>
    </div>
    <div v-if="approvals.length" class="veil">
      <aside class="sheet">
        <b>{{ approvals[0].params.title }}</b>
        <pre>{{ approvals[0].params.detail }}</pre>
        <button @click="action(() => answer(approvals[0], false))">拒绝</button
        ><button
          class="solid"
          @click="action(() => answer(approvals[0], true))"
        >
          允许一次
        </button>
      </aside>
    </div>
    <div v-if="error" class="alert" role="alert">
      {{ error }} <button @click="error = ''">关闭</button>
    </div>
  </div>
  <div v-if="preview" class="preview-backdrop" @click.self="preview = null">
    <section class="chat-preview" role="dialog" aria-modal="true" :aria-label="preview.type === 'web' ? '网页预览' : '图片预览'" @keydown.esc="preview = null">
      <header><strong>{{ preview.type === 'web' ? '网页预览' : '图片预览' }}</strong><button autofocus @click="preview = null">关闭</button></header>
      <iframe v-if="preview.type === 'web'" :src="preview.url" sandbox="allow-scripts allow-forms" referrerpolicy="no-referrer" title="网页预览"></iframe>
      <img v-else :src="preview.url" alt="图片预览" referrerpolicy="no-referrer">
      <button v-if="/^https?:/.test(preview.url)" @click="openPreviewInBrowser">在浏览器中打开</button>
    </section>
  </div>
</template>
<style src="./mobile.css"></style>
