<script setup>
import { onMounted, ref } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import { start, rpc, send } from './kernel.js'

const sessions=ref([]), providers=ref([]), items=ref([]), approvals=ref([])
const current=ref(''), active=ref(false), busy=ref(false), ready=ref(false)
const draft=ref(''), error=ref(''), settings=ref(false)
const endpoint=ref(''), model=ref(''), key=ref(''), provider=ref(0), editing=ref(0)
const files=ref([]),showFiles=ref(false)
let paths
async function action(fn) {
  if (busy.value) return
  busy.value=true; error.value=''
  try { await fn() } catch(e) { error.value=String(e.message || e) }
  finally { busy.value=false }
}
async function refresh(){ sessions.value=(await rpc('session/list')).sessions || [] }
function event(f) {
  const p=f.params || {}
  if(f.method==='host/requestCancelled'){
    approvals.value=approvals.value.filter(x=>x.id!==p.id); return
  }
  if(f.id!=null){
    if(f.method==='approval/request') approvals.value.push(f)
    else send({id:f.id,error:{code:-32601,message:'Unsupported mobile host request'}}).catch(e=>error.value=String(e))
    return
  }
  if(p.sessionId!==current.value) return
  if(f.method==='turn/started') active.value=true
  if(f.method==='turn/completed'){
    active.value=false; if(p.error)error.value=p.error
    refresh().catch(e=>error.value=String(e)); return
  }
  if(f.method==='error')error.value=p.message
  if(p.item){
    const old=items.value.findIndex(x=>x.id===p.item.id)
    if(old<0)items.value.push(p.item)
    else items.value.splice(old,1,p.item)
  }
  if(f.method==='item/delta'){
    const item=items.value.find(x=>x.id===p.itemId)
    if(item)item.text=(item.text || '')+p.delta
  }
}
async function select(id) {
  if(!id){current.value=''; items.value=[];return}
  const session=await rpc('session/resume',{sessionId:id})
  if(session.workspace!==paths.workspace)await rpc('session/configure',{sessionId:id,workspace:paths.workspace})
  current.value=id; active.value=!!session.turnId
  items.value=(await rpc('session/history',{sessionId:id})).items || []
}
onMounted(()=>action(async()=>{
  paths=await start(event); ready.value=true
  providers.value=(await rpc('provider/list')).providers || []
  provider.value=providers.value[0]?.id || 0
  settings.value=!provider.value
  await refresh()
  if(sessions.value.length)await select(sessions.value[0].id)
}))
function editProvider(id){
  editing.value=Number(id)
  const chosen=providers.value.find(p=>p.id===editing.value)
  endpoint.value=chosen?.baseUrl || ''
  model.value=chosen?.models[0]?.split('#')[0] || ''
  key.value=''
}
function toggleSettings(){
  settings.value=!settings.value
  if(settings.value)editProvider(provider.value)
  else key.value=''
}
async function save(){
  if(new URL(endpoint.value).protocol!=='https:')throw Error('请输入 HTTPS 服务地址')
  const fields={name:model.value.trim(),type:'openai-compatible',apiProtocol:'chat-completions',baseUrl:endpoint.value.trim(),models:[model.value.trim()],enabled:true}
  if(key.value)fields.apiKey=key.value
  const saved=editing.value
    ? await rpc('provider/update',{id:editing.value,...fields})
    : await rpc('provider/create',fields)
  key.value=''
  providers.value=(await rpc('provider/list')).providers
  provider.value=saved.id
  settings.value=false
}
async function submit(){
  const text=draft.value.trim()
  if(!text)return
  if(!current.value){
    const p=providers.value.find(p=>p.id===provider.value)
    if(!p)throw Error('请先配置模型')
    const r=await rpc('session/start',{model:{providerId:p.id,model:p.models[0].split('#')[0]},workdir:paths.workspace,protectedPaths:[paths.dataHome],approvalPolicy:'always',enabledBuiltins:['read_file','write_file','edit_file','list_dir','search_files','current_time','read_office','write_docx','edit_docx','write_xlsx','write_pptx']})
    current.value=r.sessionId
    await refresh()
  }
  active.value=true
  try {await rpc('turn/start',{sessionId:current.value,text,requestId:Array.from(crypto.getRandomValues(new Uint8Array(16)),n=>n.toString(16).padStart(2,'0')).join('')});draft.value=''}
  catch(e){active.value=false;throw e}
}
async function importFile(e){
  const f=e.target.files?.[0]; if(!f)return
  if(f.size>8*1024*1024)throw Error('文件大小上限为 8 MiB')
  const encoded=await new Promise((resolve,reject)=>{
    const reader=new FileReader()
    reader.onload=()=>resolve(String(reader.result).split(',')[1])
    reader.onerror=()=>reject(reader.error)
    reader.readAsDataURL(f)
  })
  await invoke('import_file',{name:f.name,encoded})
  draft.value='请阅读并总结 '+f.name
  e.target.value=''
}
async function answer(f,approved){
  await send({id:f.id,result:{approved,scope:'once'}})
  approvals.value=approvals.value.filter(x=>x.id!==f.id)
}
</script>
<template>
<header><strong>AIClaw</strong><div><button :disabled="!ready || busy" @click="action(async()=>{showFiles=!showFiles;if(showFiles)files=await invoke('workspace_files')})">文件</button> <button @click="toggleSettings">模型设置</button></div></header>
<p v-if="error" role="alert">{{error}}</p>
<aside v-if="showFiles"><strong>工作区文件</strong><p v-if="!files.length">还没有文件</p><div v-for="name in files" :key="name">{{name}} <button @click="action(()=>invoke('export_file',{name}))">另存为</button></div></aside>
<form v-if="settings" @submit.prevent="action(save)">
<label v-if="providers.length">模型服务<select :value="editing" @change="editProvider($event.target.value)"><option :value="0">添加服务</option><option v-for="p in providers" :key="p.id" :value="p.id">{{p.name}}</option></select></label>
<label>服务地址<input required type="url" placeholder="https://…/v1" v-model="endpoint"></label>
<label>模型名称<input required v-model="model"></label><label>API Key<input type="password" :placeholder="editing ? '留空保留已保存的 Key' : ''" autocomplete="off" v-model="key"></label>
<button :disabled="!ready || busy">保存模型</button></form>
<nav><select aria-label="会话" :value="current" :disabled="busy || active" @change="action(()=>select($event.target.value))"><option value="">新会话</option><option v-for="s in sessions" :key="s.id" :value="s.id">{{s.title || s.id}}</option></select>
<select v-if="!current" aria-label="模型" v-model="provider"><option v-for="p in providers" :value="p.id">{{p.name}}</option></select></nav>
<section aria-live="polite"><article v-for="i in items.filter(i=>i.text || i.toolName)" :key="i.id"><b>{{i.toolName || i.kind}}</b><div>{{i.text || i.toolResult || i.summary}}</div></article></section>
<aside v-for="f in approvals" :key="f.id"><strong>{{f.params.title}}</strong><pre>{{f.params.detail}}</pre><button @click="action(()=>answer(f,false))">拒绝</button><button @click="action(()=>answer(f,true))">允许一次</button></aside>
<footer><label>导入文件<input type="file" accept="text/*,.md,.json,.csv,.docx,.xlsx,.pptx" @change="e=>action(()=>importFile(e))"></label><textarea v-model="draft" placeholder="给本机 Agent 发消息"></textarea>
<button v-if="active" @click="action(()=>rpc('turn/interrupt',{sessionId:current}))">停止</button><button v-else :disabled="busy || !ready || !provider || !draft.trim()" @click="action(submit)">发送</button></footer>
</template>
<style>
*{box-sizing:border-box}body{margin:0;background:#f8f9fa;color:#172623;font:16px system-ui}main{max-width:52rem;margin:auto;padding:max(env(safe-area-inset-top),1rem) 1rem max(env(safe-area-inset-bottom),1rem)}header,nav{display:flex;align-items:center;justify-content:space-between;gap:.6rem}header strong{font-size:1.5rem}button,select,input,textarea{font:inherit;border:1px solid #bac6c0;border-radius:.5rem;background:white;padding:.65rem;max-width:100%}button{color:#143e32}button:disabled{opacity:.5}nav,form,footer,section{margin-top:1rem}label,textarea{display:block;width:100%;margin:.45rem 0}form input{display:block;width:100%}article,aside{border-radius:.7rem;padding:.8rem;background:white;margin:.5rem 0;white-space:pre-wrap;overflow-wrap:anywhere}article b{font-size:.8rem;color:#40645a}footer{position:sticky;bottom:0;background:#f8f9fa;padding-bottom:env(safe-area-inset-bottom)}textarea{min-height:5rem}p[role=alert]{color:#9b3028}pre{white-space:pre-wrap}
</style>
