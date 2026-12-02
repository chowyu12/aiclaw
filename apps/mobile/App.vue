<script setup>
import { onMounted, ref } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import { start, rpc, send } from './kernel.js'

const sessions=ref([]), providers=ref([]), items=ref([]), approvals=ref([])
const current=ref(''), active=ref(false), busy=ref(false), ready=ref(false)
const draft=ref(''), error=ref(''), settings=ref(false)
const endpoint=ref(''), model=ref(''), key=ref(''), provider=ref(0)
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
async function save(){
  if(new URL(endpoint.value).protocol!=='https:')throw Error('请输入 HTTPS 服务地址')
  await rpc('provider/create',{name:model.value.trim(),type:'openai-compatible',baseUrl:endpoint.value.trim(),models:[model.value.trim()],apiKey:key.value,enabled:true})
  key.value=''
  providers.value=(await rpc('provider/list')).providers
  provider.value=providers.value.find(p=>p.baseUrl===endpoint.value.trim() && p.models.includes(model.value.trim()))?.id || providers.value[0].id
  settings.value=false
}
async function submit(){
  const text=draft.value.trim()
  if(!text)return
  if(!current.value){
    const p=providers.value.find(p=>p.id===provider.value)
    if(!p)throw Error('请先配置模型')
    const r=await rpc('session/start',{model:{providerId:p.id,model:p.models[0].split('#')[0]},workdir:paths.workspace,protectedPaths:[paths.dataHome],approvalPolicy:'always',enabledBuiltins:['read_file','write_file','list_dir','current_time']})
    current.value=r.sessionId
    await refresh()
  }
  active.value=true
  try {await rpc('turn/start',{sessionId:current.value,text,requestId:crypto.randomUUID()});draft.value=''}
  catch(e){active.value=false;throw e}
}
async function importFile(e){
  const f=e.target.files?.[0]; if(!f)return
  if(f.size>2*1024*1024)throw Error('请选择小于 2 MiB 的文本文件')
  await invoke('import_text',{name:f.name,text:await f.text()})
  draft.value='请阅读并总结 '+f.name
  e.target.value=''
}
async function answer(f,approved){
  await send({id:f.id,result:{approved,scope:'once'}})
  approvals.value=approvals.value.filter(x=>x.id!==f.id)
}
</script>
<template>
<header><strong>AIClaw</strong><button @click="settings=!settings">模型设置</button></header>
<p v-if="error" role="alert">{{error}}</p>
<form v-if="settings" @submit.prevent="action(save)">
<label>服务地址<input required type="url" placeholder="https://…/v1" v-model="endpoint"></label>
<label>模型名称<input required v-model="model"></label><label>API Key<input type="password" autocomplete="off" v-model="key"></label>
<button :disabled="!ready || busy">保存模型</button></form>
<nav><select aria-label="会话" :value="current" :disabled="busy || active" @change="action(()=>select($event.target.value))"><option value="">新会话</option><option v-for="s in sessions" :key="s.id" :value="s.id">{{s.title || s.id}}</option></select>
<select v-if="!current" aria-label="模型" v-model="provider"><option v-for="p in providers" :value="p.id">{{p.name}}</option></select></nav>
<section aria-live="polite"><article v-for="i in items.filter(i=>i.text || i.toolName)" :key="i.id"><b>{{i.toolName || i.kind}}</b><div>{{i.text || i.toolResult || i.summary}}</div></article></section>
<aside v-for="f in approvals" :key="f.id"><strong>{{f.params.title}}</strong><pre>{{f.params.detail}}</pre><button @click="action(()=>answer(f,false))">拒绝</button><button @click="action(()=>answer(f,true))">允许一次</button></aside>
<footer><label>导入文本<input type="file" accept="text/*,.md,.json,.csv" @change="e=>action(()=>importFile(e))"></label><textarea v-model="draft" placeholder="给本机 Agent 发消息"></textarea>
<button v-if="active" @click="action(()=>rpc('turn/interrupt',{sessionId:current}))">停止</button><button v-else :disabled="busy || !ready || !provider || !draft.trim()" @click="action(submit)">发送</button></footer>
</template>
<style>
*{box-sizing:border-box}body{margin:0;background:#f8f9fa;color:#172623;font:16px system-ui}main{max-width:52rem;margin:auto;padding:max(env(safe-area-inset-top),1rem) 1rem max(env(safe-area-inset-bottom),1rem)}header,nav{display:flex;align-items:center;justify-content:space-between;gap:.6rem}header strong{font-size:1.5rem}button,select,input,textarea{font:inherit;border:1px solid #bac6c0;border-radius:.5rem;background:white;padding:.65rem;max-width:100%}button{color:#143e32}button:disabled{opacity:.5}nav,form,footer,section{margin-top:1rem}label,textarea{display:block;width:100%;margin:.45rem 0}form input{display:block;width:100%}article,aside{border-radius:.7rem;padding:.8rem;background:white;margin:.5rem 0;white-space:pre-wrap;overflow-wrap:anywhere}article b{font-size:.8rem;color:#40645a}footer{position:sticky;bottom:0;background:#f8f9fa;padding-bottom:env(safe-area-inset-bottom)}textarea{min-height:5rem}p[role=alert]{color:#9b3028}pre{white-space:pre-wrap}
</style>
