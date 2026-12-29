<script setup>
import { t, locale, preference, setPreference } from './locale.js'
import { onMounted, onUnmounted, ref, computed, watch, nextTick } from 'vue'
import { loadDraft, writeDraftPart, appendDraftText, replaceDraft, alreadyImported, forgetImport } from './draft-store.js'
import { pageNumbers, checkImages, withPDF, renderPage, scanLink, sourceLink, scanPrompt } from './scan-pages.js'
import { sourcePage } from './documents.js'
import HistorySearch from './HistorySearch.vue'
import RecoveryCard from './RecoveryCard.vue'
import ToolActivity from './ToolActivity.vue'
import MessageMarkdown from './MessageMarkdown.vue'
import { mobileOutput } from './chat-output.js'
import { availableProvider, channelLabel, mergeModelCatalog, subscriptionDue } from '../desktop/src/renderer/model-choices.ts'
import { channelOptions, parseModelMark, supportsRoleTools } from '../desktop/src/renderer/model-roles.ts'
import { describeModel } from './model-labels.js'
import MediaImage from './MediaImage.vue'
import GeneratedMedia from './GeneratedMedia.vue'
import AgentPreferences from './AgentPreferences.vue'
import { readAttachment, bindDocuments } from './documents.js'
import { stopReading, readAloud } from './speech.js'
import { preparePhoto } from './photo.js'
import UpdateCheck from './UpdateCheck.vue'
import ToolSettings from './ToolSettings.vue'
import ChannelEditor from './ChannelEditor.vue'
import { manualCatalog } from './provider-presets.js'
import { onBackButtonPress } from '@tauri-apps/api/app'
import { invoke } from '@tauri-apps/api/core'
import { start, rpc, send } from './kernel.js'

const sessions = ref([]),
  providers = ref([]),
  items = ref([]),
  approvals = ref([])
const workspace = ref('')
const present = computed(() => mobileOutput(workspace.value, locale.value))
const visibleItems = computed(() => present.value(items.value))
const current = ref(''),
  active = ref(false),
  busy = ref(false),
  ready = ref(false)
const activeTurnId = ref('')
const runtimeStatus = ref(null)
const runtimeOffset = ref(0)
watch(runtimeStatus, (status, _previous, cleanup) => {
  runtimeOffset.value = 0
  if (!status) return
  const received = performance.now()
  const timer = setInterval(() => { runtimeOffset.value = performance.now() - received }, 1000)
  cleanup(() => clearInterval(timer))
})
const runtimeSeconds = ms => Math.floor(ms / 1000).toLocaleString()
const runtimeTokens = count => count.toLocaleString()
const liveContext = computed(() => {
  const status = runtimeStatus.value
  if (!status) return ''
  return status.window
    ? t('上下文约 {percent}%', {percent:Math.min(100, Math.round(status.estimatedTokens / status.window * 100))})
    : t('上下文约 {tokens} Token', {tokens:runtimeTokens(status.estimatedTokens)})
})
const isActiveStep = item => Boolean(activeTurnId.value && item.turnId === activeTurnId.value)
const timingDuration = ms => ms < 1000 ? `${ms} ms` : `${(ms / 1000).toFixed(2)} s`
const draft = ref(''),
  error = ref(''),
  page = ref('chat'),
  panel = ref(''),
  editing = ref(null)
const files = ref([]),
  attachments = ref([]),
  selected = ref(''),
  scroller = ref(null)
const modelId = (p, m) => JSON.stringify([p, m])
const channels = computed(() => providers.value.filter(p => p.enabled && (p.type !== 'chatgpt-plan' || p.apiKeySet)))
const choices = computed(() =>
  channels.value
    .flatMap((p) =>
      p.models.map(entry => {
        const model = describeModel(entry, p.modelRoutes)
        return { ...model, roleTools: availableProvider(p) && supportsRoleTools(p.type), key: modelId(p.id, model.name), provider: p.id, channel: channelLabel(p, providers.value) }
      }),
    ),
)
const chatTitle = computed(() => sessions.value.find(s => s.id === current.value)?.title)
const recentChats = computed(() => sessions.value
  .filter(s => s.id !== current.value && !s.parentId && !s.archivedAt && s.turnCount !== 0)
  .sort((a, b) => (Date.parse(b.updatedAt) || 0) - (Date.parse(a.updatedAt) || 0))
  .slice(0, 3))
const modelQuery = ref('')
const modelTarget = ref('chat')
const modelRole = ref(null)
const modelPickerTitle = computed(() => {
  if (modelTarget.value === 'default') return t('新对话默认模型')
  if (modelTarget.value === 'role') return t(modelRole.value.label)
  return t('切换模型')
})
const activeModelKey = computed(() => {
  if (modelTarget.value === 'default') return defaultChoice.value?.key
  if (modelTarget.value === 'role') return prefs.value.roles[modelRole.value.key] || ''
  return chosen.value?.key
})
const pickerChannels = computed(() => channelOptions(providers.value, modelRole.value?.key,
  modelCandidates.value.map(m => m.provider)))
const visionPicker = computed(() => modelRole.value?.key === 'vision')
const modelCandidates = computed(() =>
  modelTarget.value === 'role'
    ? choices.value.filter(model => model.roleTools && model.supportedRoles.includes(modelRole.value?.key))
    : choices.value)
const pickerChannel = ref(null)
const catalogStatus = ref('')
const pickerProvider = computed(() => pickerChannels.value.find(c => !c.reason && c.provider.id === pickerChannel.value)?.provider)
const manualOnly = computed(() => pickerProvider.value?.googleCloudAuth || manualCatalog(pickerProvider.value?.type))
const visibleModels = computed(() => modelTarget.value === 'chat' ? modelCandidates.value
  : modelCandidates.value.filter(m => m.provider === pickerProvider.value?.id))

async function refreshCatalog() {
  const id = pickerProvider.value?.id
  if (!id || manualOnly.value) return
  await syncCatalog(id, true)
}
async function syncCatalog(id, interactive = false) {
  if (marking.value.has(id)) return
  marking.value.add(id)
  if (interactive) catalogStatus.value = ''
  try {
    const { models, provider } = await rpc('provider/models', { id })
    const merged = mergeModelCatalog(provider.models, models)
    const updated = merged.length === provider.models.length ? provider
      : await rpc('provider/update', { id, models: merged })
    providers.value = providers.value.map(p => p.id === id ? updated : p)
    if (interactive && pickerChannel.value === id) catalogStatus.value = t('已获取 {count} 个模型', { count: models.length })
  } catch (error) {
    if (interactive && pickerChannel.value === id) catalogStatus.value = String(error.message || error)
  } finally {
    marking.value.delete(id)
  }
}

const matchingModelGroups = computed(() => {
  const words = modelQuery.value.toLowerCase().trim().split(/\s+/)
  const groups = new Map()
  for (const model of visibleModels.value) {
    const label = (model.name + ' ' + model.channel + ' ' + model.label).toLowerCase()
    if (!words.every(word => label.includes(word))) continue
    if (!groups.has(model.provider)) groups.set(model.provider, { id:model.provider, channel:model.channel, models:[] })
    groups.get(model.provider).models.push(model)
  }
  return [...groups.values()]
})
function openModels(target = 'chat', role = null) {
  modelTarget.value = target
  modelRole.value = role
  catalogStatus.value = ''
  const active = modelCandidates.value.find(m => m.key === activeModelKey.value)?.provider
  const available = pickerChannels.value.filter(c => !c.reason)
  pickerChannel.value = available.find(c => c.provider.id === active)?.provider.id ?? available[0]?.provider.id ?? null
  modelQuery.value = ''
  panel.value = 'models'
}
function pickModel(model) {
  if (modelTarget.value === 'chat') return action(() => choose(model))
  if (modelTarget.value === 'default') setDefault(model.key)
  else {
    savePrefs({ ...prefs.value, roles: { ...prefs.value.roles, [modelRole.value.key]: model?.key || '' } })
  }
  panel.value = ''
}
function storedModelKey(key) {
  if (!key) return ''
  try {
    const [id, entry] = JSON.parse(key)
    return modelId(id, parseModelMark(entry).name)
  } catch { return key }
}
const savedDefault = ref(storedModelKey(localStorage.getItem('mobile-model')))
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
    locale: locale.value,
    enabledBuiltins,
    roles: Object.fromEntries(Object.entries(prefs.value.roles).flatMap(([role,key])=>{
      const m=choices.value.find(entry=>entry.key===key)
      return m?.roleTools && m.supportedRoles.includes(role) ? [[role,{providerId:m.provider,model:m.name}]] : []
    })),
    modelSeesImages: !!chosen.value?.seesImages,
    skillDirs:prefs.value.skills.filter(s=>s.enabled).map(s=>s.dir),
    enableAttachments:true,enableEmail:true,codeMode:prefs.value.codeMode,
    mcpServers: Object.fromEntries(
      remoteServers.value
        .filter((s) => s.enabled)
        .map(s => [s.name, s.connectionId
          ? { mobileConnection:s.connectionId, mobileRevision:s.revision }
          : { url:s.url }]),
    ),
    approvalPolicy: approval.value ? 'always' : 'on-write',
  }
}
const settingsView = ref(null)
const photos = ref([])
let draftKey, restoring = false
const newId = () => Array.from(crypto.getRandomValues(new Uint8Array(16)), n => n.toString(16).padStart(2,'0')).join('')
function snapshot() {
  return {text:draft.value, photos:[...photos.value], attachments:attachments.value.map(a => ({...a}))}
}
function showDraft(key, data) {
  restoring = true
  draftKey = key
  draft.value = data?.text || ''
  photos.value = data?.photos || []
  attachments.value = data?.attachments || []
  restoring = false
}
function saveError(e) { error.value = t('草稿保存失败') + ' · ' + (e.message || e) }
watch(draft, text => {
  if (!restoring && draftKey !== undefined) writeDraftPart(draftKey, 'text', text).catch(saveError)
}, {flush:'sync'})
watch([photos,attachments], () => {
  if (restoring || draftKey === undefined) return
  const {photos, attachments} = snapshot()
  writeDraftPart(draftKey, 'assets', photos.length || attachments.length ? {photos,attachments} : null).catch(saveError)
}, {deep:true, flush:'sync'})

const pending = ref([]), shared = ref(null), focusedItem = ref('')
const shareBusy = ref(false)
let workSequence = 0
async function updateWork(id) {
  const request = ++workSequence
  if (!id) return
  const work = await rpc('session/work', {sessionId:id})
  if (current.value === id && request === workSequence) pending.value = (work.pending || []).filter(p =>
    !(work.queuedRequestIds || []).includes(p.requestId))
}
async function recover(record, proceed) {
  const id = current.value
  if (proceed && record.state !== 'queued') {
    const suggestion = t('请核对上次执行的结果，只继续尚未完成的步骤。发送或写入操作若无法确认结果，请先询问我。')
    if (!draft.value.includes(suggestion)) appendDraft(suggestion)
    await replaceDraft(id, snapshot())
    await nextTick()
    document.querySelector('.composer textarea')?.focus()
    return
  }
  await rpc('session/recover', {sessionId:id, requestId:record.requestId || '', turnId:record.turnId, action:proceed ? 'resume' : 'dismiss'})
  await updateWork(id)
}
const inbox = (cmd, args) => invoke('plugin:device-permissions|' + cmd, args)
let checkingShare = false
async function checkInbox() {
  if (!ready.value || checkingShare || shared.value) return
  checkingShare = true
  try {
    for (;;) {
      const response = await inbox('inbox')
      if (!response?.manifest) return
      const entry = JSON.parse(response.manifest)
      if (!await alreadyImported(entry.id)) { shared.value = entry; return }
      await inbox('ackshare', {id:entry.id})
      await forgetImport(entry.id)
    }
  } finally { checkingShare = false }
}
async function acceptShare(id) {
  const entry = shared.value
  const base = id === current.value ? snapshot() : await loadDraft(id)
  const next = {text:[base.text,entry.text].filter(Boolean).join('\n'), photos:[...base.photos], attachments:[...base.attachments]}
  for (const [index, meta] of entry.files.entries()) {
    const {encoded} = await inbox('sharedfile', {id:entry.id,index})
    const file = new File([Uint8Array.from(atob(encoded), c => c.charCodeAt(0))], meta.name, {type:meta.type})
    if (file.type.startsWith('image/')) {
      next.photos.push(await preparePhoto(file)); checkImages(next.photos)
    } else {
      if (next.attachments.length >= 32) throw Error(t('每次最多添加 32 个附件'))
      next.attachments.push(await importDocument(file, encoded))
    }
  }
  await replaceDraft(id, next, {shareId:entry.id})
  if (id === current.value) showDraft(id,next)
  shared.value = null
  navigate('chat')
  await select(id)
  await inbox('ackshare', {id:entry.id})
  await forgetImport(entry.id)
  await checkInbox()
}
async function discardShare() {
  await inbox('ackshare', {id:shared.value.id})
  shared.value = null
  await checkInbox()
}
async function handleShare(fn) {
  if (shareBusy.value || !shared.value) return
  shareBusy.value = true
  try {
    await fn()
  } catch (e) {
    error.value = String(e.message || e)
  } finally {
    shareBusy.value = false
  }
}
async function refreshTimeline(id = current.value, selecting = false) {
  if (!id || (!selecting && busy.value)) return
  await rpc('session/snapshot', {sessionId:id}, snapshot => {
    if (current.value !== id) return
    if (!selecting && busy.value) {
      refreshWhenIdle = true
      return
    }
    const liveItems = (snapshot.liveItems || []).map(item => ({...item, turnId:snapshot.turnId}))
    items.value = (snapshot.items || []).concat(liveItems)
    activeTurnId.value = snapshot.turnId || ''
    active.value = !!snapshot.turnId
    const lastReply = liveItems.filter(item => item.kind === 'agentMessage').at(-1)
    latestReply = active.value && lastReply ? {turnId:snapshot.turnId,id:lastReply.id} : null
    approvals.value = snapshot.approvals || []
    for (const request of snapshot.attachmentRequests || []) answerAttachment(request)
    if (stopping.value) void sendStop()
  })
}
let refreshingTimeline = false
let refreshWhenIdle = false
watch(busy, value => {
  if (!value && refreshWhenIdle) void foreground()
})
async function foreground() {
  if (document.visibilityState === 'hidden' || !ready.value || refreshingTimeline) return
  refreshWhenIdle = busy.value
  refreshingTimeline = true
  const report = e => { error.value = String(e.message || e) }
  try {
    await Promise.all([checkInbox().catch(report), updateWork(current.value).catch(report), refreshTimeline().catch(report)])
  } finally {
    refreshingTimeline = false
    if (!busy.value && refreshWhenIdle) void foreground()
  }
}
onMounted(() => { document.addEventListener('visibilitychange', foreground); window.addEventListener('focus', foreground) })
onUnmounted(() => { document.removeEventListener('visibilitychange', foreground); window.removeEventListener('focus', foreground) })

const prefs = ref(JSON.parse(localStorage.getItem('mobile-agent-prefs') || '{"skills":[],"roles":{},"codeMode":false}'))
for (const role of Object.keys(prefs.value.roles)) prefs.value.roles[role] = storedModelKey(prefs.value.roles[role])
function savePrefs(value) {
  localStorage.setItem('mobile-agent-prefs',JSON.stringify(value))
  prefs.value=value
}
const autoRead = ref(localStorage.getItem('mobile-auto-read') === 'on')
const reading=ref(false)
let latestReply
let playTicket=0
function silence() {
  playTicket++
  const stopped = reading.value
    ? Promise.resolve(stopReading()).catch(e=>{error.value=String(e)})
    : undefined
  reading.value=false
  return stopped
}
async function speakReply(id) {
  silence()
  const ticket = playTicket
  await nextTick()
  if (ticket !== playTicket || !autoRead.value) return
  const nodes = scroller.value?.querySelectorAll('.message-markdown')
  const node = Array.from(nodes || []).find(el => el.dataset.itemId === id)
  const text = (node?.innerText || node?.textContent)?.trim()
  if (!text) return
  reading.value = true
  try { await readAloud(text) }
  catch (e) { if (ticket === playTicket) error.value = String(e.message || e) }
  finally { if (ticket === playTicket) reading.value = false }
}
function toggleReading() {
  autoRead.value = !autoRead.value
  localStorage.setItem('mobile-auto-read', autoRead.value ? 'on' : 'off')
  if (!autoRead.value) silence()
  else if (!active.value) {
    const last = items.value.findLast(item => item.kind === 'agentMessage' && item.text)
    if (last) speakReply(last.id)
  }
}
function appendDraft(text) {
  if (text) draft.value = [draft.value.trimEnd(), text].filter(Boolean).join('\n')
}
async function dictate() {
  const destination = draftKey
  const role = prefs.value.roles.stt
  const model = role && choices.value.find(entry => entry.key === role && entry.roleTools && entry.supportedRoles.includes('stt'))
  if (role && !model) throw Error(t('听写模型不可用，请在本机 Agent 设置中重新选择'))
  await silence()
  let text
  if (model) {
    const recording = await invoke('plugin:device-permissions|record', {locale:locale.value})
    if (!recording?.encoded) return
    text = await invoke('transcribe_voice', {
      encoded: recording.encoded,
      providerId: model.provider,
      model: model.name,
    })
  } else {
    const result = await invoke('plugin:device-permissions|dictate', {locale:locale.value})
    text = result?.text
  }
  if (draftKey === destination) {
    appendDraft(text)
    panel.value = ''
  } else if (text && destination !== undefined) {
    await appendDraftText(destination, text)
  }
}
const locationCoordinates = ref(''), locationError = ref('')
let locationRequest = 0
watch(panel, value => {
  if (value !== 'location') locationRequest++
}, { flush: 'sync' })
async function previewLocation() {
  panel.value = 'location'
  locationCoordinates.value = ''
  locationError.value = ''
  const request = ++locationRequest
  try {
    if (!navigator.geolocation) throw Error(t('设备不支持定位'))
    const position = await new Promise((resolve,reject) =>
      navigator.geolocation.getCurrentPosition(resolve, err => reject(Error(
        err.code === 1 ? t('未获得定位权限，可在系统设置中允许') : t('未能获取位置，请确认定位已开启后重试')
      )), {enableHighAccuracy:false,timeout:12000,maximumAge:60000}))
    if (request === locationRequest)
      locationCoordinates.value = position.coords.latitude.toFixed(4) + ', ' + position.coords.longitude.toFixed(4)
  } catch (e) {
    if (request === locationRequest) locationError.value = e.message
  }
}
async function sendLocation() {
  if (!locationCoordinates.value || active.value || !chosen.value) return
  const request = locationRequest
  await startTurn(t('我的位置：') + locationCoordinates.value)
  if (request === locationRequest) panel.value = ''
}
async function capturePhoto(e) {
  const files = Array.from(e.target.files || [])
  e.target.value = ''
  if (!files.length) return
  if (files.length + photos.value.length > 4) throw Error(t('每条消息最多附 4 张图片'))
  const next = [...photos.value]
  for (const file of files) next.push(await preparePhoto(file))
  if(next.reduce((n,image)=>n+Math.floor(image.replace(/=+$/,'').length*3/4),0)>8*1024*1024)throw Error(t('图片总大小超过 8 MiB，请减少图片'))
  photos.value = next
  panel.value = ''
}
const preview = ref(null)
const mediaActions = ref(null)
const canShare = typeof navigator.share === 'function'
async function exportMedia(share = false) {
  const { name, url } = mediaActions.value
  mediaActions.value = null
  if (share && navigator.canShare) {
    const [head, encoded] = url.split(',')
    const file = new File([Uint8Array.from(atob(encoded), c => c.charCodeAt(0))],
      name.split('/').pop(), { type: head.slice(5, -7) })
    if (navigator.canShare({ files: [file] })) {
      try { await navigator.share({ files: [file] }) }
      catch (e) { if (e.name !== 'AbortError') throw e }
      return
    }
  }
  await invoke('export_file', { name })
}
async function openPreviewInBrowser() {
  try { await invoke('plugin:opener|open_url', { url: preview.value.url }) }
  catch { error.value = t('无法打开浏览器'); preview.value = null }
}
function closeOverlay() {
  if (mediaActions.value) { mediaActions.value = null; return true }
  if (preview.value) { preview.value = null; return true }
  if (error.value) {
    error.value = ''
    return true
  }
  if (shared.value) {
    if (!shareBusy.value) shared.value = null
    return true
  }
  if (approvals.value.length) {
    void answer(approvals.value[0], false)
    return true
  }
  if (panel.value) {
    panel.value = ['files', 'location'].includes(panel.value) ? 'tools' : ''
    return true
  }
  return false
}
const dialogSelector = '[role="dialog"][aria-modal="true"]'
const dialogOpeners = new WeakMap()
let topDialog, clickedControl
function rememberClickedControl(event) {
  const control = event.target.closest?.('button, input, a[href], summary')
  clickedControl = control
  setTimeout(() => { if (clickedControl === control) clickedControl = null }, 0)
}
function focusable(dialog) {
  return [...dialog.querySelectorAll('button, input, select, textarea, a[href], summary, iframe, [tabindex]')]
    .filter(el => el.tabIndex >= 0 && !el.matches(':disabled') && !el.closest('[hidden]'))
}
watch([panel, () => approvals.value[0]?.id, shared, preview, mediaActions], () => {
  const previous = topDialog
  topDialog = [...document.querySelectorAll(dialogSelector)].at(-1)
  if (topDialog === previous) return
  const opener = previous && dialogOpeners.get(previous)
  if (!topDialog) {
    if (opener?.isConnected) opener.focus()
    return
  }
  if (!dialogOpeners.has(topDialog)) {
    const focused = clickedControl?.isConnected ? clickedControl : document.activeElement
    dialogOpeners.set(topDialog, previous && !previous.isConnected ? opener : focused)
  }
  if (opener && topDialog.contains(opener)) opener.focus()
  else if (panel.value === 'models' && modelTarget.value !== 'chat') topDialog.focus()
  else (topDialog.querySelector('.model-query') || focusable(topDialog)[0] || topDialog).focus()
}, { flush: 'post' })
function overlayKeys(event) {
  if (event.key === 'Escape' && closeOverlay()) event.preventDefault()
  if (event.key !== 'Tab' || !topDialog) return
  const controls = focusable(topDialog)
  const index = controls.indexOf(document.activeElement)
  if (index < 0 || index === (event.shiftKey ? 0 : controls.length - 1)) {
    event.preventDefault()
    const target = controls.at(event.shiftKey ? -1 : 0) || topDialog
    target.focus()
  }
}
function androidBack() {
  if (closeOverlay()) return
  if (settingsView.value) settingsView.value.back()
  else if (page.value === 'settings') navigate('chat')
  else if (page.value === 'chat') {
    panel.value = ''
    invoke('plugin:device-permissions|minimize').catch(e => { error.value = String(e.message || e) })
  }
}

let backListener
onMounted(() => {
  window.addEventListener('click', rememberClickedControl, true)
  window.addEventListener('keydown', overlayKeys)
  if (/Android/i.test(navigator.userAgent)) {
    backListener = onBackButtonPress(androidBack)
    backListener.catch(e => { error.value = String(e.message || e) })
  }
})
onUnmounted(() => {
  window.removeEventListener('click', rememberClickedControl, true)
  window.removeEventListener('keydown', overlayKeys)
  silence()
  backListener?.then(listener => listener.unregister()).catch(console.error)
})
watch(locale, value => {
  if (ready.value) rpc('config/locale', { locale: value }).catch(e => { error.value = String(e) })
})
function navigate(to) {
  silence()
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
const marking = ref(new Set())
const markStatus = ref(null)
async function markProvider(id) {
  if (marking.value.has(id)) return
  marking.value.add(id)
  markStatus.value = null
  let endpointError = ''
  try {
    try {
      if (!manualCatalog(providers.value.find(p => p.id === id)?.type)) {
        const { provider } = await rpc('provider/models', { id })
        providers.value = providers.value.map(p => p.id === id ? provider : p)
      }
    } catch (e) {
      endpointError = String(e.message || e)
    }
    if (providers.value.find(p => p.id === id)?.apiKeyOptional) {
      markStatus.value = endpointError ? {failed:true, note:endpointError} : null
      return
    }
    const { provider, matched, guessed, unmatched, note } = await rpc('provider/autoMark', { id })
    providers.value = providers.value.map(p => p.id === id ? provider : p)
    markStatus.value = {name:provider.name, matched, guessed:guessed || 0, unmatched, note:[endpointError, note].filter(Boolean).join(' · ')}
  } catch (e) {
    markStatus.value = {failed:true, note:[endpointError, String(e.message || e)].filter(Boolean).join(' · ')}
  } finally {
    marking.value.delete(id)
  }
}
function saved(c, keyChanged, asDefault) {
  const previous = providers.value.find(p => p.id === c.id)
  providers.value = [...providers.value.filter(p => p.id !== c.id), c]
  if (asDefault && c.models[0]) setDefault(modelId(c.id, parseModelMark(c.models[0]).name))
  if (!current.value) selected.value = defaultChoice.value?.key || ''
  navigate('settings')
  if (c.type === 'chatgpt-plan') {
    if (keyChanged && c.apiKeySet && c.enabled) void syncCatalog(c.id)
    return
  }
  if (keyChanged || !previous || previous.baseUrl !== c.baseUrl || JSON.stringify(previous.models) !== JSON.stringify(c.models))
    void markProvider(c.id)
}
async function openFiles() {
  files.value = await invoke('workspace_files')
  if (panel.value === 'tools') panel.value = 'files'
}
function bottom() {
  nextTick(() => {
    if (scroller.value) scroller.value.scrollTop = scroller.value.scrollHeight
  })
}
// The chat viewport is recreated when returning from settings.
watch(scroller, el => {
  if (el) el.scrollTop = el.scrollHeight
}, { flush: 'post' })
// Check proximity before Vue renders a larger tool result or message.
watch(visibleItems, () => {
  const el = scroller.value
  if (el && el.scrollHeight - el.scrollTop - el.clientHeight < 180) bottom()
})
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
const stopping = ref(null)
const preparingSubmission = ref(null)
let sentStop = null
watch(active, value => { if (!value) stopping.value = null }, { flush: 'sync' })
function stopTurn() {
  if (preparingSubmission.value) {
    preparingSubmission.value.abort()
    preparingSubmission.value = null
    return
  }
  if (!active.value || stopping.value) return
  stopping.value = Symbol()
  void sendStop()
}
async function sendStop() {
  const request = stopping.value
  const turnId = activeTurnId.value
  if (!request || !turnId || sentStop === request) return
  sentStop = request
  try {
    const result = await rpc('turn/interrupt', { sessionId: current.value, turnId })
    if (!result.interrupted && stopping.value === request) {
      stopping.value = null
      await refreshTimeline()
    }
  } catch (e) {
    if (stopping.value !== request) return
    stopping.value = null
    error.value = String(e.message || e)
  }
}
async function refresh() {
  sessions.value = (await rpc('session/list')).sessions || []
}
const attachmentReads = new Map()
function answerAttachment(request) {
  if (attachmentReads.has(request.id)) return
  const controller = new AbortController()
  const { signal } = controller
  attachmentReads.set(request.id, controller)
  readAttachment(request.params, { signal }).then(
    result => !signal.aborted && send({id:request.id,result}),
    reason => !signal.aborted && send({id:request.id,error:{code:-32602,message:String(reason.message || reason)}}),
  ).catch(reason => {
    if (!signal.aborted) error.value = String(reason)
  }).finally(() => attachmentReads.delete(request.id))
}

function event(f) {
  const p = f.params || {}
  if (f.method === 'host/requestCancelled') {
    approvals.value = approvals.value.filter((x) => x.id !== p.id)
    attachmentReads.get(p.id)?.abort()
    return
  }
  if (f.id != null) {
    if (f.method === 'attachment/request') {
      answerAttachment(f)
    } else if (f.method === 'approval/request') {
      if (p.sessionId === current.value && !approvals.value.some(request => request.id === f.id))
        approvals.value.push(f)
    }
    else
      send({
        id: f.id,
        error: { code: -32601, message: 'Unsupported mobile host request' },
      }).catch((e) => (error.value = String(e)))
    return
  }
  if (p.sessionId !== current.value) return
  if (f.method === 'session/queueUpdated' || f.method === 'turn/completed') updateWork(p.sessionId).catch(e => { error.value = String(e) })
  if (f.method === 'turn/runtime') {
    if (p.turnId === activeTurnId.value) runtimeStatus.value = p
    return
  }
  if (f.method === 'turn/started') {
    runtimeStatus.value = null
    activeTurnId.value = p.turnId || ''
    active.value = true
    void sendStop()
  }
  if (f.method === 'turn/completed') {
    activeTurnId.value = ''
    active.value = false
    runtimeStatus.value = null
    approvals.value = approvals.value.filter(request => request.params.turnId !== p.turnId)
    if (p.error) error.value = p.error
    else if (autoRead.value && latestReply && latestReply.turnId === p.turnId)
      speakReply(latestReply.id)
    latestReply = null
    refresh().catch((e) => (error.value = String(e)))
    return
  }
  if (f.method === 'error') error.value = p.message
  if (p.item) {
    if (p.item.kind === 'agentMessage') latestReply = { turnId: p.turnId, id: p.item.id }
    const item = { ...p.item, turnId: p.turnId }
    const old = items.value.findIndex((x) => x.id === p.item.id)
    if (old < 0) items.value.push(item)
    else items.value.splice(old, 1, item)
  }
  if (f.method === 'item/progress') {
    const item = items.value.find(x => x.id === p.itemId && x.turnId === p.turnId)
    if (item) item.progress = p.message
  }
  if (f.method === 'item/delta') {
    const item = items.value.find((x) => x.id === p.itemId)
    if (item) item.text = (item.text || '') + p.delta
  }
}
function restoredModel(session) {
  const models = choices.value.filter(m => m.provider === session.providerId)
  const legacy = session.model?.match(/^(.+)@[1-9]\d*$/)
  return models.find(m => m.name === session.model) || (legacy && models.find(m => m.name === legacy[1]))
}
function configureRestoredModel(session, model) {
  return rpc('session/configure', {
    sessionId: session.sessionId,
    model: { providerId: model.provider, model: model.name, reasoningEffort: session.reasoningEffort },
  })
}
async function select(id, keyword = '', matchItemId) {
  runtimeStatus.value = null
  latestReply = null
  silence()
  panel.value = ''
  const saved = await loadDraft(id)
  focusedItem.value = ''
  if (!id) {
    localStorage.setItem('mobile-last-chat', '')
    showDraft('', saved)
    pending.value = []
    activeTurnId.value = ''
    active.value = false
    current.value = ''
    approvals.value = []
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
  localStorage.setItem('mobile-last-chat', id)
  showDraft(id, saved)
  pending.value = []
  activeTurnId.value = session.turnId || ''
  active.value = !!session.turnId
  const restored = restoredModel(session)
  selected.value = restored?.key || modelId(session.providerId, session.model || '')
  if (!active.value && restored && restored.name !== session.model)
    await configureRestoredModel(session, restored)
  if (!active.value)
    await rpc('session/configure', {
      sessionId: id,
      approvalPolicy: approval.value ? 'always' : 'on-write',
    })
  await refreshTimeline(id, true)
  await updateWork(id)
  if (keyword) {
    const needle = keyword.toLocaleLowerCase()
    const match = (matchItemId && visibleItems.value.find(({item,steps}) => [item,...steps].some(i => i.id === matchItemId || i.callId === matchItemId)))
      || visibleItems.value.find(({item,steps}) => [item,...steps].some(i =>
      [i.text,i.toolResult,i.summary].some(value => value?.toLocaleLowerCase().includes(needle))))
    if (match) {
      focusedItem.value = match.item.id
      await nextTick()
      const node = scroller.value?.querySelector('.search-hit')
      if (node) {
        node.querySelector('details')?.setAttribute('open','')
        node.scrollIntoView?.({block:'center'})
        return
      }
    }
  }
  bottom()
}
onMounted(() =>
  action(async () => {
    paths = await start(event)
    workspace.value = paths.workspace
    await rpc('config/locale', { locale: locale.value })
    ready.value = true
    providers.value = (await rpc('provider/list')).providers || []
    for (const p of providers.value) if (subscriptionDue(p)) void syncCatalog(p.id)
    selected.value = defaultChoice.value?.key || ''
    engines.value = (await rpc('search/list')).engines || []
    await refresh()
    const last = localStorage.getItem('mobile-last-chat')
    await select(last === '' || sessions.value.some(s => s.id === last) ? last : sessions.value[0]?.id || '')
    await checkInbox()
  }),
)
async function submit() {
  const controller = new AbortController()
  preparingSubmission.value = controller
  try {
    await submitDraft(controller.signal)
  } catch (error) {
    if (!controller.signal.aborted) throw error
  } finally {
    preparingSubmission.value = null
  }
}
async function submitDraft(signal) {
  const input = snapshot(), requestId = newId()
  const images = [...input.photos], docs = [...input.attachments], labels = []
  const parts = [input.text.trim(), ...docs.map(a => t('附件：') + a.name)]
  if (images.length > 1 || docs.some(doc => doc.pages?.trim()))
    images.forEach((_, i) => labels.push(t('照片 · 第 {n} 页', {n:i+1}) + ' ' + sourceLink(requestId,i+1)))
  for (const doc of input.attachments.filter(a => a.pages?.trim())) {
    await withPDF(doc.file, async pdf => {
      const pages = pageNumbers(doc.pages,pdf.numPages)
      if (images.length + pages.length > 4) throw Error(t('请选择有效页码，每次最多 4 页'))
      for (const n of pages) {
        if (signal.aborted) return
        images.push(await renderPage(pdf,n))
        labels.push(doc.name + ' · ' + t('第 {n} 页',{n}) + ' ' + sourceLink(doc.id,n))
      }
    })
    if (signal.aborted) return
  }
  if (labels.length) {
    parts.push(scanPrompt(labels))
  }
  checkImages(images)
  const text = parts.filter(Boolean).join('\n')
  if (!text && !images.length) return
  if (!await startTurn(text, images, docs, requestId, signal)) return
  showDraft(current.value,null)
  await replaceDraft(current.value,null)
}
async function startTurn(text, images, documents=[], requestId=newId(), signal) {
  if (signal?.aborted) return false
  silence()
  if (images?.length && !toolConfig().roles.vision) {
    if (chosen.value?.inferredVision)
      throw Error(t('当前模型的识图能力未经确认，请切换视觉模型或指定图片理解模型'))
    if (chosen.value?.vision === 'unsupported')
      throw Error(t('当前模型无法识图，请切换视觉模型或在设置中指定图片理解模型'))
  }
  if (!current.value) {
    const p = chosen.value
    if (!p) throw Error(t('请先配置模型'))
    const r = await rpc('session/start', {
      model: { providerId: p.provider, model: p.name },
      reasoningSummary: prefs.value.reasoningSummary || 'none',
      workdir: paths.workspace,
      protectedPaths: [paths.dataHome],
      ...toolConfig(),
    })
    await replaceDraft(r.sessionId, snapshot(), {previous:''})
    draftKey = r.sessionId
    current.value = r.sessionId
    localStorage.setItem('mobile-last-chat', r.sessionId)
    await refresh()
  } else {
    const session = await rpc('session/resume', {
      sessionId: current.value,
      refresh: toolConfig(),
    })
    const restored = restoredModel(session)
    if (restored && restored.name !== session.model)
      await configureRestoredModel(session, restored)
  }
  if (signal?.aborted) return false
  await bindDocuments(current.value,documents)
  if (signal?.aborted) return false
  preparingSubmission.value = null
  active.value = true
  const id = current.value
  try {
    await rpc('turn/start', {
      sessionId: id,
      text,
      images,
      audioPaths:documents.filter(a=>/^(audio\/)/.test(a.file.type)).map(a=>paths.workspace+'/'+a.name),
      utcOffsetMinutes: -new Date().getTimezoneOffset(),
      timeZone: Intl.DateTimeFormat().resolvedOptions().timeZone,
      requestId,
    }, result => {
      if (current.value === id && active.value && !activeTurnId.value && !result.queued) {
        activeTurnId.value = result.turnId || ''
        void sendStop()
      }
    })
    bottom()
    return true
  } catch (e) {
    if (current.value !== id) throw e
    // The kernel can commit the user item before the bridge loses its reply.
    // Reconcile the ordered snapshot, never resubmit the prompt on foreground.
    const accepted = () => items.value.some(item => item.kind === 'userMessage' && item.requestId === requestId)
    if (accepted()) return true
    try { await refreshTimeline(id, true) } catch { /* Preserve the send error. */ }
    if (current.value !== id) throw e
    if (accepted()) return true
    if (!activeTurnId.value) active.value = false
    throw e
  }
}
async function importFile(e) {
  const files=Array.from(e.target.files||[])
  e.target.value=''
  if(files.length+attachments.value.length>32) throw Error(t('每次最多添加 32 个附件'))
  for(const f of files){
    attachments.value.push(await importDocument(f))
  }
  panel.value = ''
}
async function importDocument(f, encoded) {
  if (!f.size || f.size > 25*1024*1024) throw Error(t('文件应在 1 字节至 25 MiB 之间'))
  if (!encoded) {
    const reader = new FileReader()
    encoded = await new Promise((resolve,reject) => {
      reader.onload = () => resolve(String(reader.result).split(',')[1])
      reader.onerror = () => reject(reader.error)
      reader.readAsDataURL(f)
    })
  }
  const name = await invoke('import_file',{name:f.name, encoded}) || f.name
  return {id:newId(),file:f,name}
}
async function openSource(link) {
  const match = scanLink.exec(link)
  if (!match) return
  const page = Number(match[2])
  const message = items.value.find(i => i.kind === 'userMessage' && i.requestId === match[1])
  const data = message?.images?.[page - 1] || await sourcePage(current.value, match[1], page)
  preview.value = {type:'image',url:'data:image/png;base64,' + data, title:t('第 {n} 页',{n:match[2]})}
}
const answering = ref(false)
async function answer(f, approved) {
  if (answering.value) return
  answering.value = true
  try {
    await send({ id: f.id, result: { approved, scope: 'once' } })
    approvals.value = approvals.value.filter((x) => x.id !== f.id)
  } catch (e) {
    error.value = String(e.message || e)
  } finally {
    answering.value = false
  }
}
</script>
<template>
  <div class="shell">
    <ToolSettings
      ref="settingsView"
      v-if="page === 'search' || page === 'mcp'"
      :key="page"
      :kind="page"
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
      :has-models="choices.length > 0"
      @back="navigate('settings')"
      @saved="saved"
    />
    <AgentPreferences v-else-if="page==='agent'" ref="settingsView" :choices="choices" :settings="prefs" @back="navigate('settings')" @update="savePrefs" @pick-role="role => openModels('role', role)"/>
    <template v-else-if="page === 'settings'">
      <header class="settings-topbar">
        <button @click="navigate('chat')">{{ t('‹ 对话') }}</button><h1>{{ t('设置') }}</h1>
      </header>
      <div class="page settings-page">
        <label class="group row">{{ t('界面语言') }}
          <select :value="preference" :aria-label="t('界面语言')" @change="setPreference($event.target.value)">
            <option value="system">{{ t('跟随系统') }}</option><option value="zh-CN" lang="zh-CN">简体中文</option><option value="en" lang="en">English</option>
          </select>
        </label>
        <section>
          <h2>{{ t('模型与渠道') }}</h2>
          <div class="group">
            <div class="row">
              <b>{{ t('模型渠道') }}</b
              ><button class="accent" @click="edit(null)">{{ t('＋ 添加') }}</button>
            </div>
            <p v-if="!providers.length">{{ t('添加渠道后即可选择对话模型。') }}</p>
            <div v-for="p in providers" :key="p.id" class="row">
              <button :disabled="marking.has(p.id)" @click="edit(p)">{{ p.name }} <small>{{ t('{count} 个模型', {count:p.models.length}) }} ›</small></button>
              <button v-if="!p.apiKeyOptional && p.type !== 'chatgpt-plan'" :disabled="marking.has(p.id)" @click="markProvider(p.id)">{{ marking.has(p.id) ? t('正在识别…') : t('自动识别能力') }}</button>
            </div>
            <small v-if="markStatus" role="status">{{ markStatus.failed ? t('自动识别失败，可重试') : t('{name}：匹配 {matched} 个，按名称推测 {guessed} 个，未匹配 {unmatched} 个', markStatus) }}{{ markStatus.note ? ' · ' + markStatus.note : '' }}</small>
          </div>
        </section>
        <section>
          <h2>{{ t('对话偏好') }}</h2>
          <div class="group">
            <button type="button" class="settings-model-trigger" :aria-label="t('新对话默认模型')" aria-haspopup="dialog"
              @click="openModels('default')">
              <span><b>{{ t('新对话默认模型') }}</b><small>{{ defaultChoice ? `${defaultChoice.name} · ${defaultChoice.channel}` : t('暂无已启用的模型') }}</small></span>
              <span aria-hidden="true">›</span>
            </button>
            <label class="row"
              >{{ t('工作区内写文件也需确认') }}<input
                type="checkbox"
                :checked="approval"
                :disabled="active || busy"
                @change="(e) => action(() => setApproval(e))"
            /></label>
          </div>
        </section>
        <section>
          <h2>{{ t('工具与连接') }}</h2>
          <div class="tool-settings-links">
            <button class="row group wide" @click="navigate('search')">
              {{ t('联网搜索') }}
              <small>{{ t(searchEnabled ? '已启用' : '已停用') }} ›</small>
            </button>
            <button class="row group wide" @click="navigate('mcp')">
              {{ t('远程 MCP') }}
              <small>{{ t('{count} 个服务', {count:remoteServers.filter(s => s.enabled).length}) }} ›</small>
            </button>
          </div>
        </section>
        <section>
          <h2>{{ t('本机 Agent') }}</h2>
          <button class="row group wide" @click="navigate('agent')">{{ t('多模态、邮箱与技能') }} <small>{{ t('当前设备 ›') }}</small></button>
        </section>
        <section class="settings-about"><UpdateCheck /></section>
      </div></template
    >
    <template v-else
      ><header class="chat-topbar">
        <button class="nav-icon" :aria-label="t('会话历史')" aria-controls="mobile-sidebar" :aria-expanded="panel === 'history'" @click="panel = 'history'">
          <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M4 7h16M4 15h11"/></svg>
        </button>
        <div class="chat-heading">
          <strong>AIClaw</strong>
          <span v-if="items.length && chatTitle">{{ chatTitle }}</span>
        </div>
        <button class="read-switch" role="switch" :aria-label="t('自动朗读回复')" :aria-checked="autoRead" @click="toggleReading">
          <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M3 9h4l5-4v14l-5-4H3z"/><path v-if="autoRead" d="M16 8a6 6 0 0 1 0 8m3-11a10 10 0 0 1 0 14"/><path v-else d="m16 10 5 5m0-5-5 5"/></svg>
        </button>
      </header>
      <section ref="scroller" class="thread">
        <div v-if="!items.length" class="welcome">
          <h1>{{ t('今天想聊什么？') }}</h1>
          <div v-if="!choices.length" class="welcome-setup">
            <p>{{ t('先连接一个模型渠道，开始第一次对话。') }}</p>
            <button class="solid" :disabled="!ready" @click="edit(null)">{{ t('添加模型渠道') }}</button>
          </div>
          <section v-if="recentChats.length" class="recent-chats">
            <h2>{{ t('最近对话') }}</h2>
            <button v-for="session in recentChats" :key="session.id" :disabled="active || busy"
              @click="action(() => select(session.id))">
              <span>{{ session.title || t('未命名会话') }}</span><i aria-hidden="true">↗</i>
            </button>
          </section>
          <div v-if="choices.length" class="welcome-actions">
            <button @click="panel = 'tools'">
              <svg viewBox="0 0 24 24" aria-hidden="true"><path d="m8 13 6-6a3 3 0 0 1 4 4l-8 8a5 5 0 0 1-7-7l9-9"/></svg>{{ t('附件与文件') }}
            </button>
            <button :disabled="active || busy" @click="openModels()">
              <svg viewBox="0 0 24 24" aria-hidden="true"><path d="m12 3 8 5v8l-8 5-8-5V8zm-8 5 8 5 8-5m-8 5v8"/></svg>{{ t('切换模型') }}
            </button>
          </div>
        </div>
        <article
          v-for="{ item: i, html, media, images, steps, sourceMessage } in visibleItems"
          :key="i.id"
          :class="{ 'search-hit': focusedItem === i.id, mine: i.kind === 'userMessage', reply: i.kind === 'agentMessage' }"
        >
          <template v-if="i.kind === 'userMessage'"><button v-for="(image, n) in i.images" :key="n" class="photo-open" :aria-label="t('预览照片')" @click="preview = { type: 'image', url: 'data:image/png;base64,' + image }"><img class="chat-photo" :src="'data:image/png;base64,'+image" :alt="t('发送的照片')" /></button></template>
          <template v-if="i.kind === 'agentMessage'"
            ><b class="byline"><img src="./src-tauri/icons/32x32.png" alt="" /> AIClaw</b></template
          >
          <details v-if="i.kind === 'llm' || i.kind === 'reasoning'" class="reasoning-step" :open="isActiveStep(i)">
            <summary>
              {{ i.reasoningSummary ? t('推理摘要') : t('思考过程') }}
              <small v-if="i.thinkMs > 0">
                {{ i.thinkMs < 1000 ? t('少于 1 秒') : t('{count} 秒', {count:Math.round(i.thinkMs / 1000)}) }}
              </small>
            </summary>
            <div v-if="i.preparationMs != null || i.firstByteMs != null || i.ttftMs > 0" class="reasoning-text reasoning-timing">
              <div v-if="i.preparationMs != null">{{ t('请求前准备 {time}', {time:timingDuration(i.preparationMs)}) }}</div>
              <div v-if="i.firstByteMs != null">{{ t('模型首包 {time}', {time:timingDuration(i.firstByteMs)}) }}</div>
              <div v-else-if="i.ttftMs > 0">{{ t('首段输出 {time}', {time:timingDuration(i.ttftMs)}) }}</div>
            </div>
            <div v-if="i.text" class="reasoning-text">{{ i.text }}</div>
          </details>
          <ToolActivity v-else-if="i.toolName" :steps="steps" :expanded="isActiveStep(i)" />
          <MessageMarkdown v-else-if="i.kind === 'agentMessage'" :html="html" @source="link => action(() => openSource(link))" :data-item-id="i.id" @preview="preview = $event" @file="name => action(() => invoke('export_file', { name }))" />
          <div v-else>{{ sourceMessage?.text ?? i.text }}</div>
          <button v-for="source in sourceMessage?.links" :key="source.link" class="page-source"
            @click="action(() => openSource(source.link))">{{ source.label }}</button>
          <MediaImage v-for="(image, index) in images" :key="'tool-image-' + index"
            :url="image.url" :alt="image.hint || t('图片')" @preview="preview = { type: 'image', url: image.url }" />
          <GeneratedMedia v-for="path in media" :name="path" :key="path" @preview="preview=$event" @actions="mediaActions=$event"/>
        </article>
        <RecoveryCard v-for="r in pending" :key="r.requestId || r.turnId" :record="r" :items="items" :disabled="busy" :running="active"
          @continue="action(() => recover(r,true))" @dismiss="action(() => recover(r,false))" />
      </section>
      <footer>
        <div v-if="active && runtimeStatus" class="runtime-meter" :aria-label="t('运行状态')">
          <span>{{ liveContext }}</span>
          <span>{{ t('用时 {seconds} 秒', {seconds:runtimeSeconds(runtimeStatus.elapsedMs + runtimeOffset)}) }}</span>
          <span v-if="runtimeStatus.usage.totalTokens > 0">{{ t('本轮 {tokens} Token', {tokens:runtimeTokens(runtimeStatus.usage.totalTokens)}) }}</span>
          <span v-if="runtimeStatus.remainingBudget?.tokens != null">{{ t('预算剩余 {tokens} Token', {tokens:runtimeTokens(runtimeStatus.remainingBudget.tokens)}) }}</span>
          <span v-if="runtimeStatus.remainingBudget?.timeMs != null">{{ t('预算剩余 {seconds} 秒', {seconds:runtimeSeconds(Math.max(0, runtimeStatus.remainingBudget.timeMs - runtimeOffset))}) }}</span>
          <span v-if="runtimeStatus.remainingBudget?.estimatedUsd != null">{{ t('预估剩余 {usd} 美元', {usd:Number(runtimeStatus.remainingBudget.estimatedUsd.toPrecision(4))}) }}</span>
        </div>
        <div class="composer">
          <button v-for="(photo,index) in photos" :key="index" class="composer-attachment" :disabled="busy" :aria-label="t('移除照片')" @click="photos.splice(index,1)"><img class="photo-thumb" :src="'data:image/png;base64,'+photo" alt=""> {{ t('照片 ×') }}</button>
          <button v-for="a in attachments" :key="a.id" class="composer-attachment" :disabled="busy" @click="attachments.splice(attachments.indexOf(a),1)">{{ a.file.name }} ×</button>
          <label v-for="a in attachments.filter(a => /\.pdf$/i.test(a.file.name))" :key="'scan-'+a.id" class="scan-picker">
            {{ t('扫描识别页') }} · {{ a.file.name }}
            <input v-model="a.pages" :disabled="busy" :placeholder="t('例如 1,3-4（可选）')" />
          </label>
          <div class="composer-field">
            <span aria-hidden="true">{{ draft + ' ' }}</span>
            <textarea :readonly="busy || !ready" v-model="draft" rows="1" :placeholder="t('给 AIClaw 发消息…')" :aria-label="t('消息')"></textarea>
          </div>
          <div class="composer-toolbar">
            <button class="composer-add" :aria-label="t('附件与文件')" @click="panel = 'tools'">
              <span aria-hidden="true">+</span>
            </button>
            <button class="composer-model" :disabled="active || busy" @click="openModels()">
              <span>{{ chosen?.name || t('选择模型') }}</span>
              <i aria-hidden="true"></i>
            </button>
            <button class="voice-input" :aria-label="t('语音输入')" :disabled="busy || active" @click="action(dictate)">
              <span aria-hidden="true"><svg viewBox="0 0 24 24"><rect x="9" y="3" width="6" height="11" rx="3"/><path d="M5.5 11a6.5 6.5 0 0 0 13 0M12 17.5V21"/></svg></span>
            </button>
            <button
              v-if="active || preparingSubmission"
              class="composer-stop"
              :disabled="!!stopping"
              @click="stopTurn"
            >
              {{ stopping ? t('正在停止…') : t('停止') }}</button
            ><button
              v-else
              class="composer-send"
              :aria-label="t('发送')"
              :disabled="
                busy || !ready || !chosen || (!draft.trim() && !attachments.length && !photos.length)
              "
              @click="action(submit)"
            >
              <span aria-hidden="true"><svg viewBox="0 0 24 24"><path d="M12 19V5m-6 6 6-6 6 6"/></svg></span>
            </button>
          </div>
        </div>
      </footer></template
    >
    <div v-if="panel === 'history'" class="veil sidebar-veil" @click.self="panel = ''">
      <aside id="mobile-sidebar" class="mobile-sidebar" role="dialog" aria-modal="true" tabindex="-1" :aria-label="t('会话导航')">
        <div class="sidebar-heading"><strong>AIClaw</strong><button class="nav-icon" :aria-label="t('关闭侧栏')" @click="panel = ''">×</button></div>
        <button class="sidebar-settings" :aria-label="t('设置')" @click="navigate('settings')">
          <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M3 7h4m6 0h8M3 17h9m6 0h3"/><circle cx="10" cy="7" r="3"/><circle cx="15" cy="17" r="3"/></svg>{{ t('设置') }}
        </button>
        <HistorySearch :sessions="sessions" :current="current" :disabled="active || busy" @select="(id,keyword,match) => action(() => select(id,keyword,match))" />
        <button class="sidebar-new" :disabled="active || busy" @click="action(() => select(''))">{{ t('＋ 新对话') }}</button>
      </aside>
    </div>
    <div v-else-if="panel" class="veil" @click.self="panel = ''">
      <aside :key="panel" class="sheet" role="dialog" aria-modal="true" tabindex="-1" aria-labelledby="picker-title" :class="{ 'model-picker': panel === 'models' }">
        <div class="row">
          <h2 id="picker-title">
            {{
              {
                tools: t('附件与文件'),
                files: t('工作区文件'),
                models: modelPickerTitle,
                location: t('位置预览'),
              }[panel]
            }}
          </h2>
          <button :aria-label="t('关闭')" @click="panel = ''">×</button>
        </div>
        <template v-if="panel === 'models'">
          <template v-if="modelTarget !== 'chat'">
            <div class="picker-channel">
              <div class="channel-control">
                <select v-model="pickerChannel" :aria-label="t('渠道')" :disabled="!pickerChannels.length" @change="modelQuery = ''; catalogStatus = ''">
                  <option v-if="!pickerProvider" disabled :value="null">{{ t('选择渠道') }}</option>
                  <option v-for="{provider, label, reason} in pickerChannels" :key="provider.id" :value="provider.id" :disabled="!!reason">
                    {{ reason ? label + ' · ' + t(reason) : label }}
                  </option>
                </select>
                <span aria-hidden="true">⌄</span>
              </div>
              <button class="catalog-refresh" :aria-label="t('刷新模型清单')" :disabled="!pickerProvider || marking.has(pickerChannel) || manualOnly" @click="refreshCatalog">
                {{ marking.has(pickerChannel) ? t('正在识别…') : t('刷新模型清单') }}
              </button>
            </div>
            <small v-if="manualOnly || catalogStatus" class="catalog-status" role="status">{{ manualOnly ? t('此渠道需手动维护模型清单') : catalogStatus }}</small>
          </template>
          <small v-if="visionPicker" class="catalog-status">{{ t('优先使用当前对话模型看图。若它不支持看图，可选择独立模型将图片转成文字。') }}</small>
          <input v-model="modelQuery" class="model-query" type="search"
            :aria-label="t('搜索模型或渠道')" :placeholder="modelTarget === 'chat' ? t('搜索模型或渠道') : t('搜索模型')" autocomplete="off"
            autocapitalize="none" :spellcheck="false" />
          <div class="model-results">
            <button v-if="modelTarget === 'role'" type="button" class="row wide model-option"
              :aria-pressed="activeModelKey === ''" @click="pickModel(null)">
              <b>{{ visionPicker ? t('跟随当前对话模型') : t('未指定') }}</b>
              <span v-if="activeModelKey === ''" class="model-check" aria-hidden="true">✓</span>
            </button>
            <section v-for="group in matchingModelGroups" :key="group.id" class="model-group">
              <h3 v-if="modelTarget === 'chat'">{{ group.channel }}</h3>
              <button v-for="m in group.models" :key="m.key" type="button" class="row wide model-option"
                :aria-pressed="activeModelKey === m.key" @click="pickModel(m)">
                <span class="model-description"><b>{{ m.name }}</b><small>{{ m.label }}</small></span>
                <span v-if="activeModelKey === m.key" class="model-check" aria-hidden="true">✓</span>
              </button>
            </section>
            <p v-if="!matchingModelGroups.length" role="status">{{ visibleModels.length ? t('没有匹配的模型') : modelTarget === 'role' ? t('暂无具备该能力的模型') : t('暂无已启用的模型') }}</p>
          </div>
          <button @click="navigate('settings')">{{ t('管理模型渠道 ›') }}</button>
        </template>
        <div v-if="panel === 'tools'" class="file-actions">
          <label class="file-action">
            <span class="file-icon" aria-hidden="true">
              <svg viewBox="0 0 24 24"><path d="M12 16V4m-5 5 5-5 5 5M4 15v4a1 1 0 0 0 1 1h14a1 1 0 0 0 1-1v-4"/></svg>
            </span>
            <span><b>{{ t('导入文件') }}</b><small>{{ t('文档、音频或压缩包 · 每个最大 25 MiB') }}</small><small>{{ t('「最近」为空时，从侧栏打开下载目录') }}</small></span>
            <i aria-hidden="true"></i>
            <input type="file" :aria-label="t('导入文件')" :disabled="busy"
              multiple accept="text/*,audio/*,.md,.json,.csv,.pdf,.doc,.docx,.xls,.xlsx,.ppt,.pptx,.zip,.7z,.rar,.tar,.gz,.tgz"
              @change="(e) => action(() => importFile(e))" />
          </label>
          <label class="file-action">
            <span class="file-icon" aria-hidden="true"><svg viewBox="0 0 24 24"><path d="M3 7h4l2-3h6l2 3h4v13H3Z"/><circle cx="12" cy="13" r="3.5"/></svg></span>
            <span><b>{{ t('拍照') }}</b><small>{{ t('拍摄后可预览，再发送给支持图片的模型') }}</small></span><i aria-hidden="true"></i>
            <input type="file" accept="image/*" capture="environment" :aria-label="t('拍照')" :disabled="busy || active" @change="e => action(() => capturePhoto(e))" />
          </label>
          <label class="file-action"><span class="file-icon" aria-hidden="true"><svg viewBox="0 0 24 24"><rect x="3" y="4" width="18" height="16" rx="3"/><circle cx="9" cy="9" r="1.5"/><path d="m4 18 5-5 3 3 4-6 5 7"/></svg></span><span><b>{{ t('从相册选择') }}</b><small>{{ t('最多 4 张，可一起提问') }}</small></span>
            <input type="file" multiple accept="image/*" :aria-label="t('从相册选择')" :disabled="busy||active" @change="e=>action(()=>capturePhoto(e))"></label>
          <button class="file-action" :disabled="busy" @click="action(openFiles)">
            <span class="file-icon folder" aria-hidden="true">
              <svg viewBox="0 0 24 24"><path d="M3 8V6a1 1 0 0 1 1-1h5l2 3h9a1 1 0 0 1 1 1v9a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1V8Z"/></svg>
            </span>
            <span><b>{{ t('工作区文件') }}</b><small>{{ t('查看文件或另存到设备') }}</small></span>
            <i aria-hidden="true"></i>
          </button>
          <button class="file-action" :disabled="busy || active || !chosen" @click="previewLocation">
            <span class="file-icon" aria-hidden="true"><svg viewBox="0 0 24 24"><path d="M19 10c0 5-7 11-7 11S5 15 5 10a7 7 0 1 1 14 0Z"/><circle cx="12" cy="10" r="2.5"/></svg></span><span><b>{{ t('发送位置') }}</b><small>{{ t('将当前位置单独发送到对话') }}</small></span><i aria-hidden="true"></i>
          </button>
        </div>
        <template v-if="panel === 'location'">
          <p v-if="locationError" role="alert">{{ locationError }}</p>
          <p v-else-if="locationCoordinates">{{ t('我的位置：') }}{{ locationCoordinates }}</p>
          <p v-else role="status">{{ t('正在获取位置…') }}</p>
          <button v-if="locationError" @click="previewLocation">{{ t('重试') }}</button>
          <button v-if="locationCoordinates" class="solid" :disabled="busy || active || !chosen" @click="action(sendLocation)">{{ t('确认发送位置') }}</button>
          <button @click="panel = 'tools'">{{ t('取消') }}</button>
        </template>
        <template v-if="panel === 'files'">
          <p v-if="!files.length" class="file-empty">{{ t('工作区暂无文件') }}</p>
          <div class="workspace-file" v-for="f in files" :key="f">
            <span>{{ f }}</span>
            <button :disabled="busy" @click="action(() => invoke('export_file', { name: f }))">{{ t('另存为') }}</button>
          </div>
        </template>
      </aside>
    </div>
    <div v-if="approvals.length" class="veil">
      <aside class="sheet" role="dialog" aria-modal="true" tabindex="-1" aria-labelledby="approval-title">
        <b id="approval-title">{{ approvals[0].params.title }}</b>
        <pre>{{ approvals[0].params.detail }}</pre>
        <button :disabled="answering" @click="answer(approvals[0], false)">{{ t('拒绝') }}</button
        ><button
          class="solid"
          :disabled="answering"
          @click="answer(approvals[0], true)"
        >
          {{ t('允许一次') }}
        </button>
      </aside>
    </div>
    <div v-if="error" class="alert" role="alert">
      {{ t(error) }} <button @click="error = ''">{{ t('关闭') }}</button>
    </div>
  </div>
  <div v-if="shared" class="veil">
    <aside class="sheet" role="dialog" aria-modal="true" tabindex="-1" :aria-label="t('将分享添加到草稿')">
      <h2>{{ t('将分享添加到草稿') }}</h2>
      <p>{{ [shared.text, ...shared.files.map(f => f.name)].filter(Boolean).join(' · ').slice(0,180) }}</p>
      <button class="row wide" :disabled="busy || active || shareBusy" @click="action(() => handleShare(() => acceptShare('')))">{{ t('＋ 新对话') }}</button>
      <button v-for="s in sessions.filter(s => !s.archivedAt && !s.parentId)" :key="s.id" class="row wide" :disabled="busy || active || shareBusy" @click="action(() => handleShare(() => acceptShare(s.id)))">{{ s.title || t('未命名会话') }}</button>
      <button :disabled="shareBusy" @click="handleShare(discardShare)">{{ t('忽略') }}</button>
    </aside>
  </div>
  <div v-if="preview" class="preview-backdrop" @click.self="preview = null">
    <section class="chat-preview" role="dialog" aria-modal="true" tabindex="-1" :aria-label="preview.type === 'web' ? t('网页预览') : t('图片预览')">
      <header><strong>{{ preview.title || (preview.type === 'web' ? t('网页预览') : t('图片预览')) }}</strong><button autofocus @click="preview = null">{{ t('关闭') }}</button></header>
      <iframe v-if="preview.type === 'web'" :src="preview.url" sandbox="allow-scripts allow-forms" referrerpolicy="no-referrer" :title="t('网页预览')"></iframe>
      <MediaImage v-else-if="preview.name" :url="preview.url" :alt="t('图片预览')" @actions="mediaActions=preview" />
      <img v-else :src="preview.url" :alt="t('图片预览')" referrerpolicy="no-referrer">
      <button v-if="/^https?:/.test(preview.url)" @click="openPreviewInBrowser">{{ t('在浏览器中打开') }}</button>
    </section>
  </div>
  <div v-if="mediaActions" class="veil media-actions" @click.self="mediaActions=null">
    <aside class="sheet" role="dialog" aria-modal="true" tabindex="-1" :aria-label="t('媒体操作')">
      <button class="row wide" @click="action(() => exportMedia())">{{ t('另存为') }}</button>
      <button v-if="canShare" class="row wide" @click="action(() => exportMedia(true))">{{ t('分享') }}</button>
      <button class="row wide" @click="mediaActions=null">{{ t('取消') }}</button>
    </aside>
  </div>
</template>
<style src="./mobile.css"></style>
