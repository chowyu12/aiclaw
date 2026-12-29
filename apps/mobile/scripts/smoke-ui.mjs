// Exercise the built Vue UI with the real JSON-RPC kernel and a local model fixture.
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { mkdtemp, mkdir, readFile, readdir, rm } from 'node:fs/promises'
import { createServer } from 'node:http'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { createInterface } from 'node:readline'
import { setTimeout as delay } from 'node:timers/promises'
import { JSDOM } from 'jsdom'

const temp = await mkdtemp(join(tmpdir(), 'aiclaw-mobile-ui-'))
const workspace = join(temp, 'workspace')
await mkdir(workspace)
const subscription = { id: 7100, name:'ChatGPT · Fixture', type:'chatgpt-plan', apiKeySet:true, enabled:true, models:['gpt-6.3-astra'] }
let subscriptionPulls = 0
let autoMarkCalls=0, failCatalog=false
const catalogAuth=[]
let resumeStream, dropTimeline = false, droppedDelta = false, resumeCalls = 0
let searches=0, dictations=0, locations=0, sawImage=false
const pixel='iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aHfgAAAAASUVORK5CYII='
const fixture = createServer(async (req, res) => {
  if (req.method === 'GET' && req.url === '/v1/models') {
    assert.equal(req.headers.authorization, undefined)
    res.end(JSON.stringify({data:[{id:'local-fixture:8b'}]}))
    return
  }
  if (req.method === 'GET' && req.url === '/models') {
    catalogAuth.push(req.headers.authorization)
    const tools = req.headers.authorization === 'Bearer rotated-fixture'
    res.end(JSON.stringify({data:[{id:'fixture-model',context_length:32768,supported_parameters:tools ? ['tools'] : []},
      {id:'second-model',context_length:65536}, ...(catalogAuth.length === 3 ? [{id:'fresh-model'}] : [])]}))
    return
  }
  if(req.method!=='POST'){res.writeHead(405);res.end();return}
  let raw=''
  for await(const chunk of req)raw+=chunk
  const body=JSON.parse(raw)
  if (req.url === '/v1/chat/completions') {
    assert.equal(req.headers.authorization, undefined)
    assert.equal(body.model, 'local-fixture:8b')
    res.writeHead(200, {'Content-Type':'text/event-stream'})
    res.end('data: '+JSON.stringify({choices:[{delta:{content:'Verified keyless local reply'}}]})+'\n\ndata: [DONE]\n\n')
    return
  }
  if(req.url==='/search'){
    if (body.query === 'AIClaw') assert.equal(body.api_key, 'backup-secret')
    else {
      assert.equal(body.api_key,'search-secret')
      assert.equal(body.query,'fixture query')
      searches++
    }
    res.end(JSON.stringify({results:[{title:'Fixture source',url:'https://example.test/article',content:'fixture snippet'}]}))
    return
  }
  const deviceDate = new Date(Date.now() + 345 * 60000).toISOString().slice(0,10)
  const clockText = 'Current local time for this request: '+deviceDate
  assert.ok(!body.messages.some(m=>m.role==='system' && m.content.includes('Current local time')))
  const latestUser = body.messages.findLast(m=>m.role==='user')
  const latestText = Array.isArray(latestUser.content) ? latestUser.content.find(part=>part.type==='text').text : latestUser.content
  assert.ok(latestText.includes(clockText) && latestText.includes('UTC+05:45'))
  if (latestText.includes('Foreground stream fixture')) {
    resumeCalls++
    res.writeHead(200, {'Content-Type':'text/event-stream'})
    const chunk = content => 'data: '+JSON.stringify({choices:[{delta:{content}}]})+'\n\n'
    res.write(chunk('Recovered partial'))
    resumeStream = () => res.end(chunk(' with exactly one suffix.')+'data: [DONE]\n\n')
    return
  }
  if(raw.includes('Exercise network tools')){
    const clock = body.messages.find(m=>m.role==='tool' && m.content.includes('UTC+05:45'))
    if (!clock) {
      res.setHeader('Content-Type','text/event-stream')
      const delta = {tool_calls:[{index:0,id:'call_clock',type:'function',function:{name:'current_time',arguments:'{}'}}]}
      res.end('data: '+JSON.stringify({choices:[{finish_reason:'tool_calls',delta}]})+'\n\ndata: [DONE]\n\n')
      return
    }
    assert.ok(clock.content.includes(deviceDate))
    const defs=body.tools.map(t=>t.function.name)
    assert.ok(defs.includes('web_search'))
    if(!searches){
      const name='web_search'
      const args={query:'fixture query'}
      res.setHeader('Content-Type','text/event-stream')
      res.end('data: '+JSON.stringify({choices:[{finish_reason:'tool_calls',delta:{tool_calls:[{index:0,id:'call_'+name,type:'function',function:{name,arguments:JSON.stringify(args)}}]}}]})+'\n\ndata: [DONE]\n\n')
      return
    }
    assert.ok(raw.includes('fixture snippet'))
  }
  if(body.messages.some(m=>Array.isArray(m.content) && m.content.some(part=>part.image_url?.url==='data:image/png;base64,'+pixel)))sawImage=true
  assert.equal(req.headers.authorization, 'Bearer rotated-fixture')
  res.writeHead(200, {'Content-Type':'text/event-stream'})
  res.write('data: '+JSON.stringify({choices:[{delta:{reasoning_content:'Fixture reasoning detail'}}]})+'\n\n')
  for (const content of ['## 信息获取\n\n- **联网', '搜索**：Verified mobile reply\n- <button>文字</button>\n\n[**天气来源**](https://example.test/weather)']) {
    res.write('data: '+JSON.stringify({choices:[{delta:{content}}]})+'\n\n')
  }
  res.end('data: [DONE]\n\n')
})
await new Promise(resolve => fixture.listen(0, '127.0.0.1', resolve))
const local = 'http://127.0.0.1:'+fixture.address().port
const targetDir = process.env.CARGO_TARGET_DIR || 'tools/claw-agent-rs/target'
const kernel = spawn(process.env.AICLAW_TEST_KERNEL || resolve(targetDir, 'debug', process.platform === 'win32'
  ? 'aiclaw-app-server.exe' : 'aiclaw-app-server'), [
  'serve', '--mobile', '--data-home='+join(temp,'private')
], {stdio:['pipe','pipe','inherit']})
const dom = new JSDOM('<main id="app"></main>', {runScripts:'outside-only', url:'https://tauri.localhost'})
const { window } = dom
Object.defineProperty(window.document, 'visibilityState', {value:'visible', configurable:true})
window.indexedDB = (await import('fake-indexeddb')).indexedDB
window.Date.prototype.getTimezoneOffset = () => -345
window.Intl.DateTimeFormat.prototype.resolvedOptions = () => ({timeZone:'Asia/Kathmandu'})
Object.defineProperty(window.navigator, 'language', {value:'zh-CN', configurable:true})
Object.defineProperty(window.navigator, 'userAgent', {value:'Android WebView'})
window.URL.createObjectURL=()=> 'blob:fixture'
window.URL.revokeObjectURL=()=>{}
window.Image=class { naturalWidth=1; naturalHeight=1; async decode(){} }
window.HTMLCanvasElement.prototype.getContext=()=>({drawImage(){}})
window.HTMLCanvasElement.prototype.toDataURL=()=> 'data:image/png;base64,'+pixel
let finishLocation
Object.defineProperty(window.navigator,'geolocation',{value:{getCurrentPosition(success, failure){
  locations++
  if (locations===1) return failure({code:1})
  finishLocation = () => success({coords:{latitude:31.2,longitude:121.5}})
}}})
const openedLinks = []
const spoken = []
let finishSpeech
let minimizeCalls = 0
let nativeTag = ''
let openedRelease = false
let pressBack, receive, sessionId
let interruptedFixture
let inboxFixture, finishListing
let finishCatalog, delayCatalog = false, catalogPulls = 0, stoppedTurn
const approvalResponses = []
const attachmentResponses = new Map()
const exports = [], mediaLoads = []
const callbacks = []
let testId = 1000000
const testRPCs = new Map()
function kernelRPC(method, params) {
  const id = ++testId
  return new Promise((resolve, reject) => {
    testRPCs.set(id, frame => frame.error ? reject(Error(frame.error.message)) : resolve(frame.result))
    kernel.stdin.write(JSON.stringify({jsonrpc:'2.0', id, method, params})+'\n')
  })
}
const frames = createInterface({input:kernel.stdout}).on('line', payload => {
  const frame = JSON.parse(payload)
  if (dropTimeline && (frame.method?.startsWith('item/') || frame.method === 'turn/started')) {
    if (frame.method === 'item/delta' && frame.params.delta === 'Recovered partial') droppedDelta = true
    return
  }
  const consume = testRPCs.get(frame.id)
  if (!consume) {
    // The cloud editor requires HTTPS. Its isolated fixture uses loopback HTTP.
    const result = frame.result
    for (const p of [result, result?.provider, ...(result?.providers || [])]) {
      if (p?.baseUrl === local) p.baseUrl = 'https://example.test/v1'
    }
    return receive({payload:JSON.stringify(frame)})
  }
  testRPCs.delete(frame.id)
  consume(frame)
})
window.__TAURI_INTERNALS__ = {
  transformCallback(fn) { return callbacks.push(fn)-1 },
  async invoke(command, args) {
    if(command==='plugin:event|listen') { receive=callbacks[args.handler]; return 1 }
    if(command==='plugin:app|register_listener'){
      assert.equal(args.event,'back-button')
      pressBack=()=>args.handler.onmessage({canGoBack:false})
      return
    }
    if(command==='plugin:device-permissions|minimize'){ minimizeCalls++; return }
    if(command==='plugin:opener|open_url'){ openedLinks.push(args.url); return }
    if(command==='latest_release_tag'){ if(nativeTag)return nativeTag; throw Error('发布页连接失败') }
    if(command==='open_release_page'){assert.equal(args.tag,'v999.0.0');assert.equal(args.backup,false);openedRelease=true;return}
    if(command==='plugin:device-permissions|dictate'){dictations++;return {text:'语音草稿'}}
    if(command==='plugin:device-permissions|inbox') return {manifest:inboxFixture && JSON.stringify(inboxFixture)}
    if(command==='plugin:device-permissions|ackshare') { inboxFixture = null; return }
    if(command==='generated_media') {
      mediaLoads.push(args.name)
      return 'data:image/png;base64,' + pixel
    }
    if(command==='export_file') { exports.push(args.name); return true }
    if(command==='plugin:device-permissions|speak'){
      spoken.push(args.text)
      return new Promise(resolve => { finishSpeech = resolve })
    }
    if(command==='plugin:device-permissions|silence'){ finishSpeech?.(); finishSpeech=null; return }
    if(command==='workspace_files') {
      if (finishListing === false) return new Promise(resolve => { finishListing = resolve })
      return ['notes.md']
    }
    if(command==='import_file'){
      assert.equal(args.name,'notes.md')
      assert.equal(Buffer.from(args.encoded,'base64').toString(),'hello')
      return
    }
    if (command === 'chatgpt_account') {
      assert.equal(args.params.model, 'gpt-6.3-astra')
      return subscription
    }
    if(command==='kernel_start') return workspace
    if(command==='kernel_send') {
      const frame=JSON.parse(args.frame)
      // The native Tauri transport acknowledges this UI-only setting.
      if (frame.method === 'config/locale') {
        receive({payload:JSON.stringify({jsonrpc:'2.0',id:frame.id,result:{}})})
        return
      }
      if (frame.method === 'turn/interrupt') {
        stoppedTurn = frame.params.turnId
        receive({payload:JSON.stringify({id:frame.id,result:{interrupted:true}})})
        return
      }
      if (frame.method === 'mobile/mcp/catalog') {
        const {source,query,id} = frame.params
        const entries = source === 'registry'
          ? [{id:'dev.fixture/registry-docs',title:'Registry Fixture',url:'https://registry.fixture.test/mcp',headers:[{name:'Authorization',isRequired:true}]}]
          : [{id:'demo/public',title:'ModelScope Fixture'}]
        const result = id ? { ...entries[0], restriction:'unsupported' }
          : {entries:query && !entries[0].title.toLowerCase().includes(query.toLowerCase()) ? [] : entries}
        receive({payload:JSON.stringify({id:frame.id,result})})
        return
      }
      // The Rust MCP suite tests HTTPS connections. Keep this UI fixture offline.
      if (frame.method === 'mcp/probe') {
        assert.equal(frame.params.server.url,'https://fixture.test/mcp')
        const result = {ok:true,tools:[{name:'lookup'}],durationMs:1}
        receive({payload:JSON.stringify({jsonrpc:'2.0',id:frame.id,result})})
        return
      }
      if (['mobile/mcp/test','mobile/mcp/save','mobile/mcp/toggle'].includes(frame.method)) {
        if (frame.params.url === 'https://registry.fixture.test/mcp')
          assert.equal(frame.params.headers.Authorization,'Bearer fixture-secret')
        if (frame.params.url?.startsWith('https://modelscope.fixture.test'))
          assert.equal(frame.params.url,'https://modelscope.fixture.test/mcp?key=private-fixture')
        const result = {revision:1,tools:[{name:'fixture_tool',description:'Fixture tool'}]}
        receive({payload:JSON.stringify({id:frame.id,result})})
        return
      }
      if (String(frame.id).startsWith('approval-fixture-') && !frame.method) {
        approvalResponses.push(frame.result)
        return
      }
      if (String(frame.id).startsWith('attachment-fixture-') && !frame.method) {
        attachmentResponses.set(frame.id, frame)
        return
      }
      if(frame.method==='session/snapshot') sessionId = frame.params.sessionId
      if (frame.method === 'turn/start' && frame.params.text === 'Use the local model') {
        assert.ok(!('budget' in frame.params))
      }
      if(frame.method==='turn/start' && frame.params.text === 'Lost receipt fixture') {
        await kernelRPC(frame.method, frame.params)
        throw Error('lost start acknowledgement')
      }
      if (interruptedFixture && frame.method === 'session/work') {
        receive({payload:JSON.stringify({id:frame.id,result:{pending:[interruptedFixture]}})})
        return
      }
      if (interruptedFixture && frame.method === 'session/recover') {
        assert.equal(frame.params.action, 'dismiss')
        assert.equal(frame.params.requestId, interruptedFixture.requestId)
        interruptedFixture = null
        receive({payload:JSON.stringify({id:frame.id,result:{dismissed:true}})})
        return
      }
      if (frame.method === 'provider/models' && frame.params.id === subscription.id) {
        subscriptionPulls++
        if (subscriptionPulls === 2) {
          receive({payload:JSON.stringify({id:frame.id,error:{code:-32603,message:'offline subscription fixture'}})})
          return
        }
        const models = ['gpt-6.3-astra', 'gpt-6-luna']
        receive({payload:JSON.stringify({id:frame.id,result:{models,provider:{...subscription,models,subscriptionFetchedAt:Date.now()}}})})
        return
      }
      if(frame.method==='provider/models' && delayCatalog){
        delayCatalog = false
        finishCatalog = () => receive({payload:JSON.stringify({id:frame.id,result:{models:[]}})})
      } else if(frame.method==='provider/discover' && frame.params.type === 'openai'){
        assert.equal(frame.params.apiProtocol, 'responses')
        assert.equal(frame.params.baseUrl, 'https://api.openai.com/v1')
        const models = frame.params.apiKey === 'astra-fixture' ? ['other','gpt-6.3-astra'] : ['other']
        receive({payload:JSON.stringify({id:frame.id,result:{models}})})
      } else if(frame.method==='provider/discover' && frame.params.type === 'qwen-token-plan'){
        assert.deepEqual(frame.params, {
          baseUrl:'https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1',
          type:'qwen-token-plan', apiKey:'sk-sp-fixture', apiProtocol:'chat-completions',
        })
        receive({payload:JSON.stringify({id:frame.id,result:{models:['token-fixture']}})})
      } else if(frame.method==='provider/discover' && frame.params.type !== 'ollama'){
        assert.equal(frame.params.apiKey,'mobile-test')
        assert.equal(frame.params.baseUrl,'https://example.test/v1')
        const models = catalogPulls++ ? ['fixture-model'] : ['fixture-model','second-model@65536','legacy-vl#vision']
        receive({payload:JSON.stringify({id:frame.id,result:{models, capabilities:{'fixture-model':{vision:'supported',contextWindow:32768}}}})})
      } else if(frame.method==='provider/autoMark'){
        autoMarkCalls++
        if (failCatalog) {
          receive({payload:JSON.stringify({id:frame.id,error:{code:-1,message:'offline fixture'}})})
          return
        }
        const provider = await kernelRPC('provider/update', {id:frame.params.id, models:['fixture-model#vision@32768','second-model#image@65536','legacy-vl#vision']})
        // Shape returned for a legacy mark after an earlier unsuccessful catalog lookup.
        provider.modelRoutes['legacy-vl'].unverifiedRoles = ['vision']
        provider.baseUrl = 'https://example.test/v1'
        const result = {provider, matched:2, unmatched:0}
        receive({payload:JSON.stringify({id:frame.id,result})})
      } else if(frame.method === 'mobile/mail/list') {
        receive({payload:JSON.stringify({id:frame.id,result:{accounts:[{Address:'fixture@example.test'}]}})})
      } else if(frame.method === 'mobile/mail/test') {
        receive({payload:JSON.stringify({id:frame.id,result:{imap:{ok:true},smtp:{ok:false,error:'535 fixture rejected'}}})})
      } else {
        if((frame.method==='provider/create' || frame.method==='provider/update') && frame.params.type !== 'ollama')frame.params.baseUrl=local
        if(frame.method==='search/create')frame.params.baseUrl=local
        const settings = frame.params?.config || frame.params?.refresh || frame.params
        if(settings?.mcpServers?.docs){
          assert.equal(settings.mcpServers.docs.url,'https://fixture.test/mcp')
          delete settings.mcpServers.docs
        }
        kernel.stdin.write(JSON.stringify(frame)+'\n')
      }
      return
    }
    throw new Error(command)
  },
}
const doc = window.document
async function until(condition){
  const start=Date.now()
  while(!condition()){
    assert.ok(Date.now()-start<20000, 'UI timed out: '+doc.body.textContent)
    await delay(25)
  }
}
function input(el, value){ el.value=value; el.dispatchEvent(new window.Event('input',{bubbles:true})) }
try {
  await assert.rejects(kernelRPC('fixture/unknownMethod', {}), /method/i)
  const insecureMcp = await kernelRPC('mcp/probe', {server:{url:'http://127.0.0.1/mcp'}})
  assert.equal(insecureMcp.ok,false)
  assert.match(insecureMcp.error,/HTTPS/)
  await assert.rejects(kernelRPC('provider/discover', {
    type:'openai-compatible',baseUrl:local+'/v1',apiKey:'fixture',
  }), /HTTPS/)
  const base='apps/mobile/dist/assets'
  const bundle=(await readdir(base)).find(file=>/^index-.+\.js$/.test(file))
  window.eval((await readFile(join(base,bundle),'utf8')).replaceAll('import.meta.url', JSON.stringify('https://tauri.localhost/assets/'+bundle)))
  const button=text=>[...doc.querySelectorAll('button')].find(b=>b.textContent.trim()===text)
  await until(()=>button('添加模型渠道')&&!button('添加模型渠道').disabled)
  button('添加模型渠道').click()
  const service = name => [...doc.querySelectorAll('.provider-options button')].find(b =>
    (b.querySelector('span') || b).textContent.trim() === name)
  await until(()=>service('阿里云百炼') && service('百炼 Token Plan'))
  for (const name of ['GitHub Copilot', 'Google Vertex AI', 'Vertex AI Claude'])
    assert.equal(service(name), undefined)
  service('OpenAI').click()
  await until(()=>doc.querySelector('form input[type=password]'))
  assert.equal(doc.querySelector('form details input').value, 'gpt-6.3-astra')
  for (const [key, expected] of [['astra-fixture',['gpt-6.3-astra','other']], ['limited-fixture',['other']]]) {
    input(doc.querySelector('form input[type=password]'), key)
    await delay(0)
    button('连接并拉取模型').click()
    await until(()=>doc.querySelectorAll('.channel-model').length === expected.length)
    assert.deepEqual([...doc.querySelectorAll('.channel-model input:checked')].map(el=>el.value),expected)
  }
  pressBack()
  await until(()=>service('百炼 Token Plan'))
  service('百炼 Token Plan').click()
  await until(()=>doc.querySelector('form input[type=password]'))
  assert.equal(doc.querySelector('form input[type=url]'), null)
  input(doc.querySelector('form input[type=password]'), 'wrong-plan')
  button('连接并拉取模型').click()
  await until(()=>doc.querySelector('form [role=status]')?.textContent.includes('匹配'))
  input(doc.querySelector('form input[type=password]'), 'sk-sp-fixture')
  button('连接并拉取模型').click()
  await until(()=>doc.querySelector('.channel-model')?.textContent.includes('token-fixture'))
  pressBack()
  await until(()=>service('Azure Foundry Claude'))
  service('Azure Foundry Claude').click()
  await until(()=>doc.querySelector('form details[open]'))
  assert.ok(doc.querySelector('form').textContent.includes('Azure 资源名'))
  assert.ok(doc.querySelector('form').textContent.includes('部署名称'))
  assert.equal(button('连接并拉取模型'), undefined)
  pressBack()
  await until(()=>service('OpenAI 兼容服务'))
  service('OpenAI 兼容服务').click()
  await until(()=>doc.querySelector('form select'))
  const fields=doc.querySelectorAll('form input')
  input(fields[0],'Fixture channel')
  input(fields[1],'https://example.test/v1')
  input(fields[2],'mobile-test')
  button('连接并拉取模型').click()
  await until(()=>doc.querySelectorAll('input[type=checkbox]').length===3)
  const modelRow = name => [...doc.querySelectorAll('.channel-model')].find(row =>
    row.querySelector('.model-description')?.firstChild.textContent.trim() === name)
  const secondRow = () => modelRow('second-model')
  assert.equal(secondRow().querySelectorAll('input').length,1)
  assert.ok(!secondRow().querySelector('button'))
  assert.ok(modelRow('fixture-model').textContent.includes('图片理解'))
  input(doc.querySelector('details input'),'manual-fixture')
  button('添加到列表').click()
  button('连接并拉取模型').click()
  await until(()=>modelRow('manual-fixture')?.textContent.includes('本次未发现'))
  assert.ok(modelRow('manual-fixture').querySelector('input').checked)
  assert.ok(secondRow().querySelector('input').checked)
  modelRow('manual-fixture').querySelector('input').click()
  doc.querySelector('form').dispatchEvent(new window.Event('submit',{cancelable:true}))
  await until(()=>doc.querySelector('[aria-label="新对话默认模型"]'))
  const languagePicker = () => doc.querySelector('select[aria-label="界面语言"], select[aria-label="App language"]')
  function changeLanguage(value) {
    languagePicker().value = value
    languagePicker().dispatchEvent(new window.Event('change', {bubbles:true}))
  }
  changeLanguage('en')
  await until(()=>doc.documentElement.lang === 'en' && doc.querySelector('[aria-label="App language"]'))
  assert.equal(window.localStorage.getItem('mobile-language'), 'en')
  assert.ok(doc.body.textContent.includes('Model providers'))
  assert.ok(doc.body.textContent.includes('Fixture channel'))
  const settingsRow = prefix => [...doc.querySelectorAll('button')].find(b=>b.textContent.trim().startsWith(prefix))
  await until(()=>settingsRow('Fixture channel') && !settingsRow('Fixture channel').disabled)
  settingsRow('Fixture channel').click()
  await until(()=>secondRow())
  delayCatalog = true
  button('Connect and fetch models').click()
  await until(()=>finishCatalog)
  pressBack()
  await until(languagePicker)
  finishCatalog()
  settingsRow('Fixture channel').click()
  await until(()=>secondRow())
  assert.equal(autoMarkCalls,1)
  assert.ok(modelRow('legacy-vl').textContent.includes('Image understanding (inferred)'))
  assert.ok(!secondRow().querySelector('button'))
  assert.ok(secondRow().textContent.includes('Image generation'))
  assert.ok(secondRow().textContent.includes('65,536 context tokens'))
  assert.deepEqual(catalogAuth, ['Bearer mobile-test'])
  failCatalog = true
  input(doc.querySelector('input[type=password]'), 'rotated-fixture')
  await delay(0)
  assert.equal(button('Save provider').disabled, false)
  button('Save provider').click()
  await until(()=>doc.body.textContent.includes('offline fixture'))
  assert.deepEqual(catalogAuth, ['Bearer mobile-test', 'Bearer rotated-fixture'])
  doc.querySelector('button[aria-label="Default model for new chats"]').click()
  await until(()=>doc.querySelector('.model-option'))
  assert.ok(doc.querySelector('.model-option').textContent.includes('Tool calling'))
  assert.match(doc.querySelector('.picker-channel select').textContent, /Fixture channel/)
  doc.querySelector('.catalog-refresh').click()
  await until(()=>doc.querySelector('.model-results').textContent.includes('fresh-model'))
  assert.equal(catalogAuth[2], 'Bearer rotated-fixture')
  assert.equal(doc.querySelectorAll('.model-option[aria-pressed="true"]').length, 1)
  assert.ok(doc.querySelector('.model-results').textContent.includes('legacy-vl'))
  pressBack()
  await until(()=>!doc.querySelector('.model-picker'))
  failCatalog = false
  button('Detect capabilities').click()
  await until(()=> autoMarkCalls === 3 && !settingsRow('Fixture channel').disabled)
  settingsRow('Web search').click()
  await until(()=>doc.querySelector('.tool-header')?.textContent.includes('Web search'))
  assert.ok(!button('MCP marketplace'))
  pressBack()
  await until(languagePicker)
  settingsRow('Multimodal').click()
  await until(()=>doc.body.textContent.includes('Email accounts'))
  assert.ok(doc.body.textContent.includes('Multimodal models'))
  const visionPicker = doc.querySelector('button[aria-label="Image understanding"]')
  visionPicker.click()
  await until(()=>doc.querySelector('.model-query'))
  assert.equal(doc.querySelector('#picker-title').textContent.trim(),'Image understanding')
  assert.ok(doc.querySelector('.model-option[aria-pressed="true"]').textContent.includes('Follow current chat model'))
  const optionsForRole = () => [...doc.querySelectorAll('.model-option b')].map(row=>row.textContent.trim())
  assert.ok(doc.querySelector('.picker-channel select'))
  assert.deepEqual(optionsForRole(), ['Follow current chat model', 'fixture-model'])
  const fixtureVision = [...doc.querySelectorAll('.model-option')].find(row=>row.textContent.includes('fixture-model'))
  fixtureVision.click()
  await until(()=>visionPicker.textContent.includes('fixture-model'))
  visionPicker.click()
  await until(()=>doc.querySelector('.model-option[aria-pressed="true"]')?.textContent.includes('fixture-model'))
  const clearVision = [...doc.querySelectorAll('.model-option')].find(row=>row.textContent.includes('Follow current chat model'))
  clearVision.click()
  await until(()=>visionPicker.textContent.includes('Follow current chat model'))
  assert.equal(JSON.parse(window.localStorage.getItem('mobile-agent-prefs')).roles.vision, '')
  doc.querySelector('button[aria-label="Image generation"]').click()
  await until(()=>doc.querySelector('.model-query'))
  assert.deepEqual(optionsForRole(), ['Unassigned','second-model'])
  pressBack()
  await until(()=>!doc.querySelector('.model-picker'))
  doc.querySelector('button[aria-label="Generate speech"]').click()
  await until(()=>doc.querySelector('.model-results [role=status]'))
  assert.deepEqual(optionsForRole(), ['Unassigned'])
  assert.ok([...doc.querySelector('.picker-channel select').options].some(o=>o.disabled && o.textContent.includes('No models with this capability')))
  assert.ok(doc.querySelector('.catalog-refresh').disabled)
  assert.match(doc.querySelector('.model-results [role=status]').textContent,/No models with this capability/)
  pressBack()
  await until(()=>!doc.querySelector('.model-picker'))
  await until(()=>button('Test') && !button('Test').disabled)
  button('Test').click()
  await until(()=>doc.body.textContent.includes('Incoming: OK · Outgoing: 535 fixture rejected'))
  pressBack()
  await until(languagePicker)
  changeLanguage('zh-CN')
  await until(()=>doc.documentElement.lang === 'zh-CN')
  changeLanguage('system')
  const picker=doc.querySelector('[aria-label="新对话默认模型"]')
  picker.click()
  await until(()=>doc.querySelector('.model-option'))
  assert.equal(doc.querySelector('#picker-title').textContent.trim(),'新对话默认模型')
  assert.ok(doc.querySelector('.model-option[aria-pressed="true"]').textContent.includes('32,768 上下文'))
  input(doc.querySelector('.model-query'),'second-model')
  await until(()=>doc.querySelectorAll('.model-option').length===1)
  doc.querySelector('.model-option').click()
  await until(()=>picker.textContent.includes('second-model') && doc.activeElement===picker)
  pressBack()
  await until(()=>doc.querySelector('textarea'))
  assert.ok(button('second-model'))
  doc.querySelector('[aria-label="附件与文件"]').click()
  await until(()=>doc.querySelector('.file-actions button'))
  doc.querySelector('.file-actions button').click()
  await until(()=>doc.querySelector('.workspace-file')?.textContent.includes('notes.md'))
  pressBack()
  await until(()=>doc.querySelector('input[type=file]'))
  const upload=doc.querySelector('input[type=file]')
  Object.defineProperty(upload,'files',{value:[new window.File(['hello'],'notes.md')]})
  upload.dispatchEvent(new window.Event('change',{bubbles:true}))
  await until(()=>doc.querySelector('.composer-attachment')?.textContent.includes('notes.md'))
  doc.querySelector('.composer-attachment').click()
  assert.equal(dictations+locations,0,'startup and file picking must not request voice or location')
  doc.querySelector('[aria-label="附件与文件"]').click()
  await until(()=>doc.querySelector('.file-actions button'))
  finishListing = false
  doc.querySelector('.file-actions button').click()
  await until(()=>typeof finishListing === 'function')
  receive({payload:JSON.stringify({id:'approval-fixture-busy',method:'approval/request',params:{sessionId:sessionId || '',title:'Fixture approval'}})})
  await until(()=>button('拒绝'))
  button('拒绝').click()
  await until(()=>!button('拒绝'))
  assert.equal(approvalResponses.at(-1).approved,false)
  pressBack()
  await until(()=>!doc.querySelector('.file-actions'))
  finishListing(['notes.md'])
  await delay(0)
  assert.equal(doc.querySelector('.workspace-file'),null,'closed files panel stays closed after the request finishes')
  receive({payload:JSON.stringify({id:'approval-fixture-back',method:'approval/request',params:{sessionId:sessionId || '',title:'Fixture approval'}})})
  await until(()=>button('拒绝'))
  pressBack()
  await until(()=>!button('拒绝'))
  assert.deepEqual(approvalResponses.map(response=>response.approved),[false,false])
  inboxFixture = {id:'fixture-inbox',text:'Shared fixture',files:[]}
  window.dispatchEvent(new window.Event('focus'))
  await until(()=>doc.querySelector('[aria-label="将分享添加到草稿"]'))
  const minimizedBeforeShare = minimizeCalls
  pressBack()
  await until(()=>!doc.querySelector('[aria-label="将分享添加到草稿"]'))
  assert.equal(minimizeCalls,minimizedBeforeShare)
  assert.ok(inboxFixture)
  window.dispatchEvent(new window.Event('focus'))
  await until(()=>button('忽略'))
  button('忽略').click()
  await until(()=>!inboxFixture && !doc.querySelector('[aria-label="将分享添加到草稿"]'))
  async function openTools(){
    doc.querySelector('[aria-label="附件与文件"]').click()
    await until(()=>doc.querySelector('input[capture]'))
  }
  const mic = doc.querySelector('[aria-label="语音输入"]')
  assert.equal(mic.nextElementSibling.getAttribute('aria-label'), '发送')
  mic.click()
  await until(()=>doc.querySelector('textarea').value.includes('语音草稿'))
  assert.equal(locations,0)
  await openTools()
  const locationButton = () => [...doc.querySelectorAll('.file-action')].find(el=>el.textContent.includes('发送位置'))
  locationButton().click()
  await until(()=>doc.body.textContent.includes('未获得定位权限'))
  assert.ok(!doc.querySelector('.message-markdown'))
  pressBack()
  await until(locationButton)
  locationButton().click()
  await until(()=>finishLocation)
  pressBack()
  finishLocation()
  await until(locationButton)
  assert.ok(!button('确认发送位置') && !doc.querySelector('.message-markdown'))
  finishLocation = null
  locationButton().click()
  await until(()=>finishLocation)
  finishLocation()
  await until(()=>button('确认发送位置'))
  assert.ok(!doc.querySelector('.message-markdown'))
  button('确认发送位置').click()
  await until(()=>doc.querySelector('section').textContent.includes('我的位置：31.2000, 121.5000') && doc.querySelector('.message-markdown') && !button('停止'))
  assert.equal(doc.querySelector('textarea').value,'语音草稿')
  await openTools()
  const camera=doc.querySelector('input[capture="environment"]')
  Object.defineProperty(camera,'files',{value:[new window.File(['photo'],'photo.jpg',{type:'image/jpeg'})]})
  camera.dispatchEvent(new window.Event('change',{bubbles:true}))
  await until(()=>doc.querySelector('[aria-label="移除照片"] img'))
  button('second-model').click()
  await until(()=>doc.querySelector('.model-results button'))
  assert.ok(!doc.querySelector('.picker-channel'))
  assert.equal(doc.querySelector('.model-group h3').textContent, 'Fixture channel')
  input(doc.querySelector('.model-query'),'Fixture channel legacy-vl')
  await until(()=>doc.querySelectorAll('.model-option').length===1)
  const selectInPicker = name => [...doc.querySelectorAll('.model-results button')].find(b=>b.textContent.includes(name)).click()
  selectInPicker('legacy-vl')
  await until(()=>button('legacy-vl') && !doc.querySelector('[aria-label="发送"]').disabled)
  doc.querySelector('[aria-label="发送"]').click()
  await until(()=>doc.body.textContent.includes('识图能力未经确认'))
  assert.equal(sawImage,false)
  button('legacy-vl').click()
  await until(()=>doc.querySelector('.model-results button'))
  selectInPicker('second-model')
  await until(()=>button('second-model') && !doc.querySelector('[aria-label="发送"]').disabled)
  doc.querySelector('[aria-label="发送"]').click()
  await until(()=>doc.body.textContent.includes('当前对话模型不能接收图片'))
  assert.equal(sawImage,false)
  button('second-model').click()
  await until(()=>doc.querySelector('.model-results button'))
  selectInPicker('fixture-model')
  await until(()=>button('fixture-model'))
  input(doc.querySelector('textarea'),'Check mobile conversation')
  const send=doc.querySelector('[aria-label="发送"]')
  await until(()=>!send.disabled)
  send.click()
  await until(()=>doc.querySelector('section').textContent.split('Verified mobile reply').length===3)
  await until(()=>!button('停止'))
  assert.ok(sawImage,'photo bytes should reach the vision model')
  button('fixture-model').click()
  await until(()=>doc.querySelector('.model-results button'))
  selectInPicker('second-model')
  await until(()=>button('second-model'))
  button('second-model').click()
  const searchBox = () => doc.querySelector('[aria-label="搜索模型或渠道"]')
  const results = () => [...doc.querySelectorAll('.model-results button')]
  await until(searchBox)
  const modelDialog = searchBox().closest('[role="dialog"]')
  assert.equal(doc.getElementById(modelDialog.getAttribute('aria-labelledby')).textContent.trim(), '切换模型')
  input(searchBox(),'图片生成')
  await until(()=>results().length===1 && results()[0].textContent.includes('second-model'))
  assert.equal(results()[0].getAttribute('aria-pressed'),'true')
  input(searchBox(),'图片理解 fixture-model')
  await until(()=>results().length===1 && results()[0].textContent.includes('fixture-model'))
  input(searchBox(),'missing')
  await until(()=>doc.body.textContent.includes('没有匹配的模型'))
  input(searchBox(),' FIXTURE CHANNEL ')
  await until(()=>results().length===3)
  input(searchBox(),'fixture-MODEL')
  await until(()=>results().length===1)
  results()[0].click()
  await until(()=>button('fixture-model'))
  const modelOpener = button('fixture-model')
  modelOpener.focus()
  modelOpener.click()
  await until(()=>searchBox()?.value==='' && results().length===3)
  assert.equal(results()[0].getAttribute('aria-pressed'),'true')
  assert.equal(doc.activeElement,searchBox())
  const dialogControls = [...searchBox().closest('[role="dialog"]').querySelectorAll('button')]
  dialogControls.at(-1).focus()
  window.dispatchEvent(new window.KeyboardEvent('keydown',{key:'Tab',cancelable:true}))
  assert.equal(doc.activeElement,dialogControls[0])
  pressBack()
  await until(()=>!searchBox())
  assert.equal(doc.activeElement,modelOpener)
  assert.equal(minimizeCalls,0,'closing panels should stay in the app')
  input(doc.querySelector('textarea'),'未发送的草稿')
  pressBack()
  await until(()=>minimizeCalls===1)
  assert.equal(doc.querySelector('textarea').value,'未发送的草稿')
  function touch(type, x, y) {
    const event = new window.Event(type, {bubbles:true, cancelable:true})
    const point = {clientX:x, clientY:y, identifier:1}
    Object.defineProperties(event, {
      touches:{value:type==='touchend' ? [] : [point]},
      changedTouches:{value:[point]},
    })
    doc.querySelector('.thread').dispatchEvent(event)
    return event.defaultPrevented
  }
  touch('touchstart', 12, 200)
  assert.equal(touch('touchmove', 78, 203),false)
  touch('touchend', 102, 218)
  await delay(0)
  assert.equal(doc.querySelector('.mobile-sidebar'), null)
  doc.querySelector('[aria-label="会话历史"]').click()
  await until(()=>button('＋ 新对话'))
  pressBack()
  await until(()=>!button('＋ 新对话'))
  assert.equal(minimizeCalls,1)
  assert.equal(doc.querySelector('textarea').value,'未发送的草稿')
  assert.equal(doc.querySelector('header [aria-label="设置"]'),null)
  doc.querySelector('[aria-label="会话历史"]').click()
  await until(()=>doc.querySelector('.mobile-sidebar [aria-label="设置"]'))
  doc.querySelector('.mobile-sidebar [aria-label="设置"]').click()
  await until(()=>settingsRow('联网搜索') && settingsRow('远程 MCP'))
  const currentVersion=JSON.parse(await readFile('apps/mobile/package.json','utf8')).version
  let updateTag='v'+currentVersion
  window.fetch=async url=>{
    assert.equal(url,'https://zhouyimo.cn/downloads/latest.json')
    if(!updateTag)throw Error('offline')
    return {ok:true,json:async()=>({tag_name:updateTag})}
  }
  button('检查更新').click()
  await until(()=>doc.body.textContent.includes('当前已是最新版本'))
  updateTag=''
  button('检查更新').click()
  await until(()=>doc.body.textContent.includes('暂时无法检查更新'))
  assert.ok(doc.body.textContent.includes('发布页连接失败') && doc.body.textContent.includes('offline'))
  nativeTag='v999.0.0'
  button('检查更新').click()
  await until(()=>doc.body.textContent.includes('发现新版本 v999.0.0'))
  button('前往下载').click()
  await until(()=>openedRelease)
  settingsRow('联网搜索').click()
  const byLabel = name => doc.querySelector('[aria-label="'+name+'"]')
  for (const [name, key] of [['主搜索','search-secret'],['备用搜索','backup-secret']]) {
    await until(()=>byLabel('添加联网搜索'))
    byLabel('添加联网搜索').click()
    await until(()=>doc.querySelector('input[type=password]'))
    input(doc.querySelector('form input'),name)
    input(doc.querySelector('input[type=password]'),key)
    button('保存配置').click()
    await until(()=>byLabel('测试 '+name))
  }
  byLabel('测试 备用搜索').click()
  await until(()=>byLabel('测试 备用搜索').closest('.tool-row').textContent.includes('试搜成功'))
  assert.ok(!byLabel('测试 主搜索').closest('.tool-row').textContent.includes('试搜成功'))
  assert.ok(!button('MCP 市场') && !byLabel('添加远程 MCP'))
  pressBack()
  await until(()=>settingsRow('远程 MCP'))
  settingsRow('远程 MCP').click()
  await until(()=>button('MCP 市场'))
  assert.ok(!byLabel('添加联网搜索') && !byLabel('测试 主搜索'))
  button('MCP 市场').click()
  await until(()=>byLabel('搜索 MCP 服务'))
  const marketEntry = title => [...doc.querySelectorAll('.market-entry')].find(el=>el.querySelector('b').textContent===title)
  assert.ok(marketEntry('Microsoft Learn') && marketEntry('DeepWiki'))
  marketEntry('Microsoft Learn').click()
  await until(()=>button('测试连接'))
  assert.ok(!button('启用'))
  button('测试连接').click()
  await until(()=>button('启用') && doc.querySelector('.market-tools li'))
  button('启用').click()
  await until(()=>button('停用'))
  const installed = () => JSON.parse(window.localStorage.getItem('mobile-mcp') || '[]')
  assert.ok(installed().find(s=>s.name==='microsoft-learn')?.enabled)
  button('停用').click()
  await until(()=>installed().find(s=>s.name==='microsoft-learn')?.enabled===false)
  pressBack()
  await until(()=>byLabel('搜索 MCP 服务'))
  input(byLabel('搜索 MCP 服务'),'No fixture match')
  byLabel('MCP 官方 Registry').click()
  assert.equal(byLabel('MCP 官方 Registry').textContent.trim(),'官方目录')
  await until(()=>doc.querySelector('.market-list [role=status]')?.textContent.includes('没有匹配'))
  assert.equal(byLabel('MCP 官方 Registry').getAttribute('aria-pressed'),'true')
  input(byLabel('搜索 MCP 服务'),'Registry')
  await until(()=>marketEntry('Registry Fixture'))
  marketEntry('Registry Fixture').click()
  await until(()=>button('测试连接'))
  assert.equal(doc.querySelector('.market-address').value,'https://registry.fixture.test/mcp')
  input(doc.querySelector('.market-connection input[type=password]'),'Bearer fixture-secret')
  button('测试连接').click()
  await until(()=>button('启用'))
  button('启用').click()
  await until(()=>button('停用'))
  assert.ok(!JSON.stringify(installed()).includes('fixture-secret'))
  button('停用').click()
  await until(()=>installed().find(s=>s.title==='Registry Fixture')?.enabled===false)
  pressBack()
  await until(()=>byLabel('搜索 MCP 服务'))
  byLabel('魔搭 MCP 广场').click()
  assert.equal(byLabel('魔搭 MCP 广场').textContent.trim(),'魔搭广场')
  input(byLabel('搜索 MCP 服务'),'ModelScope')
  await until(()=>marketEntry('ModelScope Fixture'))
  marketEntry('ModelScope Fixture').click()
  await until(()=>button('测试连接')?.disabled && doc.querySelector('.market-address'))
  input(doc.querySelector('.market-address'),'https://modelscope.fixture.test/mcp?key=private-fixture')
  await until(()=>!button('测试连接').disabled)
  button('测试连接').click()
  await until(()=>button('启用'))
  button('启用').click()
  await until(()=>button('停用'))
  assert.ok(!JSON.stringify(installed()).includes('private-fixture'))
  button('停用').click()
  await until(()=>installed().find(s=>s.title==='ModelScope Fixture')?.enabled===false)
  pressBack()
  await until(()=>byLabel('搜索 MCP 服务'))
  pressBack()
  await until(()=>byLabel('添加远程 MCP'))
  for(const name of ['docs','manual']){
    byLabel('添加远程 MCP').click()
    await until(()=>doc.querySelector('input[type=url]'))
    input(doc.querySelector('form input'),name)
    input(doc.querySelector('input[type=url]'),'https://fixture.test/mcp')
    button('保存配置').click()
    await until(()=>byLabel('测试 '+name))
  }
  byLabel('测试 manual').click()
  await until(()=>byLabel('测试 manual').closest('.tool-row').textContent.includes('连接成功'))
  byLabel('编辑 manual').click()
  await until(()=>button('删除配置'))
  button('删除配置').click()
  await until(()=>button('确认删除'))
  button('确认删除').click()
  await until(()=>byLabel('测试 docs') && !byLabel('测试 manual'))
  byLabel('编辑 docs').click()
  await until(()=>button('删除配置'))
  pressBack()
  await until(()=>byLabel('测试 docs'))
  pressBack()
  await until(()=>button('‹ 对话'))
  Object.defineProperty(window.HTMLElement.prototype, 'scrollHeight', {
    configurable:true,
    get() { return this.matches('.thread') ? 2400 : 0 },
  })
  pressBack()
  await until(()=>doc.querySelector('.thread')?.scrollTop === 2400)
  delete window.HTMLElement.prototype.scrollHeight
  const readSwitch = doc.querySelector('header [role="switch"]')
  assert.equal(readSwitch.getAttribute('aria-checked'),'false')
  readSwitch.click()
  await until(()=>spoken.length===1)
  assert.ok(spoken[0].includes('Verified mobile reply'))
  readSwitch.click()
  await until(()=>!finishSpeech && readSwitch.getAttribute('aria-checked')==='false')
  readSwitch.click()
  await until(()=>spoken.length===2)
  input(doc.querySelector('textarea'),'Exercise network tools')
  await until(()=>!doc.querySelector('[aria-label="发送"]').disabled)
  doc.querySelector('[aria-label="发送"]').click()
  await until(()=>searches===1 && !button('停止'))
  await until(()=>spoken.length===3)
  assert.ok(spoken[2].includes('Verified mobile reply') && !spoken[2].includes('Fixture reasoning detail'))
  assert.equal(window.localStorage.getItem('mobile-auto-read'),'on')
  readSwitch.click()
  await until(()=>!finishSpeech)
  assert.equal(searches,1)
  assert.equal(doc.querySelector('section').textContent.split('Verified mobile reply').length,4)
  assert.ok(sawImage,'photo bytes should reach the model')
  async function checkMarkdown() {
    assert.ok(!doc.querySelector("section").textContent.includes("保存会话"))
    assert.ok(doc.querySelector('.chat-photo')?.src.endsWith(pixel))
    assert.ok(!doc.querySelector('section').textContent.includes('Fixture reasoning detail'))
    const reply=doc.querySelector('.message-markdown')
    assert.ok(!reply.textContent.includes('Fixture reasoning detail'))
    assert.equal(reply.querySelector('h2').textContent,'信息获取')
    assert.equal(reply.querySelector('li strong').textContent,'联网搜索')
    assert.equal(reply.querySelectorAll('li').length,2)
    assert.equal(reply.querySelector('button'),null)
    const linkClick = new window.MouseEvent('click', { bubbles:true, cancelable:true })
    const previous = openedLinks.length
    reply.querySelector('a strong').dispatchEvent(linkClick)
    assert.ok(linkClick.defaultPrevented, 'keep chat in its WebView')
    await until(()=>doc.querySelector('.chat-preview iframe')?.src==='https://example.test/weather')
    assert.equal(openedLinks.length, previous)
    pressBack()
    await until(()=>!doc.querySelector('.chat-preview'))
    doc.querySelector('.photo-open').click()
    await until(()=>doc.querySelector('.chat-preview img')?.src.endsWith(pixel))
    doc.querySelector('.chat-preview header button').click()
    await until(()=>!doc.querySelector('.chat-preview'))
  }
  await checkMarkdown()
  doc.querySelector('[aria-label="会话历史"]').click()
  await until(()=>button('＋ 新对话'))
  button('＋ 新对话').click()
  await until(()=>!doc.querySelector('.message-markdown'))
  await until(()=>doc.querySelector('.welcome h1') && !doc.querySelector('.welcome img') && doc.querySelector('.recent-chats button'))
  doc.querySelector('.recent-chats button').click()
  await until(()=>doc.querySelector('.message-markdown li strong'))
  doc.querySelector('[aria-label="会话历史"]').click()
  await until(()=>button('＋ 新对话'))
  button('＋ 新对话').click()
  await until(()=>doc.querySelector('.welcome h1'))
  doc.querySelector('[aria-label="会话历史"]').click()
  await until(()=>doc.querySelector('.mobile-sidebar nav button'))
  const oldId = (await kernelRPC('session/list', {})).sessions[0].id
  const provider = (await kernelRPC('provider/list', {})).providers[0]
  await kernelRPC('session/configure', {sessionId:oldId,model:{providerId:provider.id,model:'fixture-model@32768'}})
  doc.querySelector('.mobile-sidebar nav button').click()
  await until(()=>doc.querySelector('.message-markdown li strong'))
  assert.ok(button('fixture-model'))
  assert.equal((await kernelRPC('session/resume', {sessionId:oldId})).model, 'fixture-model')
  let searchTarget
  window.HTMLElement.prototype.scrollIntoView = function (options) {
    if (options?.block === 'center') searchTarget = this
  }
  doc.querySelector('[aria-label="会话历史"]').click()
  await until(()=>doc.querySelector('[aria-label="搜索历史对话"]'))
  input(doc.querySelector('[aria-label="搜索历史对话"]'),'Verified mobile reply')
  const hit = () => doc.querySelector('.mobile-sidebar nav button small')?.closest('button')
  await until(hit)
  hit().click()
  await until(()=>searchTarget?.classList.contains('search-hit'))
  delete window.HTMLElement.prototype.scrollIntoView
  await checkMarkdown()
  dropTimeline = true
  input(doc.querySelector('textarea'),'Lost receipt fixture')
  await until(()=>!doc.querySelector('[aria-label="发送"]').disabled)
  doc.querySelector('[aria-label="发送"]').click()
  await until(()=>!doc.querySelector('textarea').value && doc.querySelector('section').textContent.includes('Lost receipt fixture'))
  dropTimeline = false
  window.dispatchEvent(new window.Event('focus'))
  await until(()=>!button('停止'))
  assert.equal(doc.querySelector('section').textContent.match(/Lost receipt fixture/g)?.length,1)
  const spokenBeforeResume = spoken.length
  dropTimeline = true
  input(doc.querySelector('textarea'),'Foreground stream fixture')
  await until(()=>!doc.querySelector('[aria-label="发送"]').disabled)
  doc.querySelector('[aria-label="发送"]').click()
  await until(()=>droppedDelta && resumeStream)
  assert.ok(!doc.querySelector('section').textContent.includes('Recovered partial'))
  dropTimeline = false
  doc.dispatchEvent(new window.Event('visibilitychange'))
  await until(()=>doc.querySelector('section').textContent.includes('Recovered partial'))
  assert.ok(button('停止'), 'a recovered turn must still be stoppable')
  readSwitch.click()
  resumeStream()
  await until(()=>!button('停止'))
  await until(()=>spoken.length === spokenBeforeResume + 1)
  assert.ok(spoken.at(-1).includes('Recovered partial with exactly one suffix.'))
  readSwitch.click()
  await until(()=>!finishSpeech)
  const timeline = doc.querySelector('section').textContent
  assert.equal(timeline.match(/Foreground stream fixture/g)?.length,1)
  assert.equal(timeline.match(/Recovered partial with exactly one suffix\./g)?.length,1)
  assert.equal(resumeCalls,1,'resync must not resubmit the prompt')
  const generated = 'generated/dog.png'
  const emit = (method, params) => receive({payload:JSON.stringify({method,params:{sessionId,...params}})})
  const priorTurn = 'prior-summary-turn'
  emit('turn/started',{turnId:priorTurn})
  emit('item/started',{turnId:priorTurn,item:{kind:'llm',id:'prior-summary'}})
  emit('item/completed',{turnId:priorTurn,item:{kind:'llm',id:'prior-summary',
    reasoningSummary:true,text:'Fixture provider summary',preparationMs:42}})
  emit('turn/completed',{turnId:priorTurn})
  await until(()=>doc.querySelector('.reasoning-step'))
  const earlierReasoning = doc.querySelector('.reasoning-step')
  assert.equal(earlierReasoning.open,false)
  assert.equal(earlierReasoning.querySelector('summary').textContent.trim(),'推理摘要')
  earlierReasoning.querySelector('summary').click()
  assert.ok(earlierReasoning.open)
  assert.equal(earlierReasoning.querySelector('.reasoning-text:not(.reasoning-timing)').textContent,'Fixture provider summary')
  assert.match(earlierReasoning.querySelector('.reasoning-timing').textContent,/请求前准备 \d+(?:\.\d+)? (?:ms|s)/)
  let turnId = 'photo-turn'
  const deliver = item => emit('item/started',{turnId,item})
  emit('turn/started',{turnId})
  deliver({kind:'userMessage', id:'photo-task', text:'画一只小狗'})
  deliver({kind:'llm', id:'photo-think'})
  emit('item/delta',{turnId,itemId:'photo-think',delta:'Fixture image planning'})
  for (const toolName of ['exec','generate_image']) {
    deliver({kind:'tool', id:toolName, toolName, artifacts:[generated]})
  }
  const thumb = () => doc.querySelector('button[aria-label="生成的图片"]')
  await until(()=>thumb()?.querySelector('img'))
  assert.equal(doc.querySelectorAll('img[alt="生成的图片"]').length,1)
  const activity = thumb().closest('article').querySelector('.tool-activity')
  const reasoning = [...doc.querySelectorAll('.reasoning-step')].at(-1)
  assert.equal(activity.querySelector('summary').textContent.trim(),'生成图片')
  emit('item/progress',{turnId,itemId:'generate_image',message:'Rendering 50%'})
  await until(()=>activity.querySelector('summary').textContent.includes('Rendering 50%'))
  emit('item/progress',{turnId,itemId:'generate_image',message:'Rendering 90%'})
  await until(()=>activity.querySelector('summary').textContent.includes('Rendering 90%'))
  assert.ok(!activity.textContent.includes('Rendering 50%'))
  assert.ok(activity.open && reasoning.open, 'current turn details expand during execution')
  assert.ok(earlierReasoning.open, 'new turns preserve manually opened history')
  emit('item/completed',{turnId,item:{kind:'llm', id:'photo-think', text:'Fixture image planning', thinkMs:500}})
  await until(()=>reasoning.querySelector('small'))
  assert.ok(reasoning.open && activity.open, 'completed steps stay expanded until the turn ends')
  emit('turn/completed',{turnId})
  await until(()=>!reasoning.open && !activity.open)
  assert.ok(earlierReasoning.open)
  activity.querySelector('summary').click()
  assert.ok(activity.open, 'finished steps can be reopened')
  assert.deepEqual([...activity.querySelectorAll('code')].map(node=>node.textContent),['exec','generate_image'])
  activity.querySelector('summary').click()
  Object.defineProperty(window.navigator,'language',{value:'en-US',configurable:true})
  window.dispatchEvent(new window.Event('languagechange'))
  await until(()=>activity.querySelector('summary').textContent.trim()==='Generate image')
  Object.defineProperty(window.navigator,'language',{value:'zh-CN',configurable:true})
  window.dispatchEvent(new window.Event('languagechange'))
  await until(()=>activity.querySelector('summary').textContent.trim()==='生成图片')
  deliver({kind:'agentMessage', id:'dog-reply', text:'完成。\n\n![小狗]('+workspace+'/'+generated+')\n\n[笔记]('+workspace+'/notes.md)'})
  const noteLink = () => doc.querySelector('.message-markdown [data-file="notes.md"]')
  await until(noteLink)
  const result = noteLink().closest('article')
  assert.equal(doc.querySelectorAll('img[alt="生成的图片"]').length,1)
  assert.ok(!result.textContent.includes(workspace) && !button('另存为'))
  result.querySelector('a').click()
  await until(()=>exports.includes('notes.md'))
  thumb().click()
  await until(()=>doc.querySelector('.chat-preview img'))
  pressBack()
  await until(()=>!doc.querySelector('.chat-preview'))
  const point = (type,x) => {
    const e = new window.MouseEvent(type,{bubbles:true,button:0,clientX:x})
    Object.defineProperty(e,'isPrimary',{value:true})
    thumb().dispatchEvent(e)
  }
  point('pointerdown',0); point('pointermove',32); point('pointerup',32)
  await delay(550)
  assert.ok(!button('另存为'))
  point('pointerdown',5)
  await until(()=>button('另存为'))
  point('pointerup',5); thumb().click()
  assert.ok(!doc.querySelector('.chat-preview'))
  button('另存为').click()
  await until(()=>exports.includes(generated) && !button('另存为'))
  assert.deepEqual(mediaLoads,[generated])
  deliver({kind:'userMessage', id:'repeat-task', text:'再看看这张图'})
  deliver({kind:'agentMessage', id:'history-image', text:'![小狗](generated/dog.png)'})
  await until(()=>doc.querySelectorAll('img[alt="生成的图片"]').length===2)
  assert.deepEqual(mediaLoads,[generated,generated], 'Markdown-only replies can reuse media in a later turn')
  deliver({kind:'agentMessage', id:'outside-file', text:'[文件](../private/settings.db) 和 `![示例](generated/example.png)`'})
  await until(()=>doc.querySelector('[data-item-id="outside-file"] code'))
  assert.equal(doc.querySelector('[data-item-id="outside-file"] a'),null)
  assert.ok(!mediaLoads.includes('generated/example.png'))
  deliver({kind:'agentMessage', id:'workspace-links', text:'![照片](./photo.PNG) [月报](<'+workspace+'/generated/monthly report.pdf>) ![越界](assets/%2E%2E/private.png)'})
  const nested = () => doc.querySelector('[data-file="generated/monthly report.pdf"]')
  await until(()=>mediaLoads.includes('photo.PNG') && nested())
  nested().click()
  await until(()=>exports.includes('generated/monthly report.pdf'))
  assert.ok(!mediaLoads.some(name=>name.includes('private.png')))
  turnId = 'failed-turn'
  emit('turn/started',{turnId})
  emit('turn/runtime',{turnId,estimatedTokens:250,window:1000,elapsedMs:5000,
    usage:{inputTokens:100,outputTokens:20,totalTokens:120},remainingBudget:{tokens:500,timeMs:7500}})
  await until(()=>doc.querySelector('.runtime-meter')?.textContent.includes('上下文约 25%'))
  assert.match(doc.querySelector('.runtime-meter').textContent,/预算剩余 500 Token/)
  assert.equal(button('停止').disabled,false)

  deliver({kind:'toolCall', id:'script', toolName:'exec'})
  await until(()=>[...doc.querySelectorAll('.tool-activity')].at(-1)?.open)
  const thread = doc.querySelector('.thread')
  Object.defineProperties(thread, {
    clientHeight: {value:400, configurable:true},
    scrollHeight: {get:()=>thread.textContent.includes('scroll fixture') ? 2600 : 1000, configurable:true},
  })
  thread.scrollTop = 600
  emit('item/completed',{turnId,item:{kind:'toolCall', id:'script', toolName:'exec', toolResult:'scroll fixture\n'.repeat(100)}})
  await until(()=>thread.scrollTop === 2600)
  thread.scrollTop = 120
  deliver({kind:'toolCall', id:'lookup', parentId:'script', toolName:'web_search', toolFailed:true, toolResult:'offline'})
  await until(()=>[...doc.querySelectorAll('.tool-activity summary')].some(node=>node.textContent.includes('搜索网页') && node.textContent.includes('未完成')))
  const failedStep = [...doc.querySelectorAll('.tool-activity')].at(-1)
  assert.ok(failedStep.open)
  assert.equal(thread.scrollTop,120,'tool output preserves the position when reading earlier messages')
  interruptedFixture = {requestId:'previous-input',turnId:'previous-turn',state:'uncertain'}
  emit('session/queueUpdated',{})
  await until(()=>button('忽略'))
  assert.equal(button('编写后续指令').disabled,true)
  assert.equal(button('忽略').disabled,false)
  button('忽略').click()
  await until(()=>!doc.querySelector('.recovery-card'))
  assert.ok(button('停止'), 'dismissing an earlier card leaves the current turn running')
  await openTools()
  finishListing = false
  doc.querySelector('.file-actions button').click()
  await until(()=>typeof finishListing === 'function')
  pressBack()
  await until(()=>!doc.querySelector('.file-actions'))
  button('停止').click()
  await until(()=>button('正在停止…')?.disabled)
  assert.equal(stoppedTurn,turnId)
  finishListing(['notes.md'])
  emit('turn/completed',{turnId,error:'fixture stopped'})
  await until(()=>!failedStep.open)
  doc.querySelector('[aria-label="会话历史"]').click()
  await until(()=>doc.querySelector('.sidebar-settings'))
  doc.querySelector('.sidebar-settings').click()
  await until(()=>button('＋ 添加'))
  button('＋ 添加').click()
  await until(()=>service('ChatGPT'))
  service('ChatGPT').click()
  await until(()=>button('使用 ChatGPT 继续'))
  assert.ok(!doc.querySelector('form input[type=password]'))
  button('使用 ChatGPT 继续').click()
  await until(()=>subscriptionPulls === 1 && settingsRow('ChatGPT · Fixture')?.textContent.includes('2 个模型'))
  doc.querySelector('[aria-label="新对话默认模型"]').click()
  await until(()=>doc.querySelector('.picker-channel select'))
  const subscriptionSelect = doc.querySelector('.picker-channel select')
  subscriptionSelect.value = String(subscription.id)
  subscriptionSelect.dispatchEvent(new window.Event('change', {bubbles:true}))
  await until(()=>optionsForRole().includes('gpt-6-luna'))
  doc.querySelector('.catalog-refresh').click()
  await until(()=>doc.querySelector('.catalog-status')?.textContent.includes('offline subscription fixture'))
  assert.deepEqual(optionsForRole(), ['gpt-6.3-astra', 'gpt-6-luna'])
  doc.querySelector('.catalog-refresh').click()
  await until(()=>subscriptionPulls === 3)
  pressBack()
  await until(()=>button('＋ 添加'))
  settingsRow('多模态').click()
  await until(()=>doc.querySelector('button[aria-label="图片理解"]'))
  assert.equal(doc.querySelector('.turn-budget'), null)
  window.localStorage.setItem('aiclaw.turn-budget.v1', '{"tokens":1}')
  doc.querySelector('button[aria-label="图片理解"]').click()
  await until(()=>doc.querySelector('.picker-channel select'))
  const subscriptionVision = [...doc.querySelector('.picker-channel select').options].find(o=>o.value === String(subscription.id))
  assert.ok(subscriptionVision.disabled)
  assert.match(subscriptionVision.textContent, /ChatGPT · Fixture.*订阅仅支持对话内看图/)
  assert.ok(doc.querySelector('.model-option[aria-pressed="true"]').textContent.includes('跟随当前对话模型'))
  pressBack()
  await until(()=>!doc.querySelector('.model-picker'))
  pressBack()
  await until(()=>button('＋ 添加'))
  button('＋ 添加').click()
  await until(()=>service('Ollama'))
  service('Ollama').click()
  await until(()=>doc.querySelector('form input[placeholder*="11434"]'))
  input(doc.querySelector('form input[type=url]'), 'http://127.0.0.1:'+fixture.address().port+'/v1')
  const markCallsBeforeLocal = autoMarkCalls
  const savedBeforeLocal = (await kernelRPC('provider/list', {})).providers.length
  button('连接并拉取模型').click()
  await until(()=>modelRow('local-fixture:8b')?.querySelector('input').checked)
  assert.equal((await kernelRPC('provider/list', {})).providers.length, savedBeforeLocal)
  doc.querySelector('.provider-default input').click()
  button('保存渠道').click()
  await until(()=>doc.querySelector('[aria-label="新对话默认模型"]')?.textContent.includes('local-fixture'))
  assert.ok(window.localStorage.getItem('mobile-model').includes('local-fixture'))
  assert.equal(autoMarkCalls, markCallsBeforeLocal, 'local setup should not fetch an internet catalog')
  doc.querySelector('[aria-label="新对话默认模型"]').click()
  await until(()=>doc.querySelector('.picker-channel select'))
  const channel = doc.querySelector('.picker-channel select')
  assert.ok(channel.options.length >= 2)
  assert.deepEqual(optionsForRole(), ['local-fixture:8b'])
  channel.selectedIndex = [...channel.options].findIndex(o => o.value !== channel.value)
  channel.dispatchEvent(new window.Event('change', {bubbles:true}))
  await until(()=>!optionsForRole().includes('local-fixture:8b'))
  assert.ok(window.localStorage.getItem('mobile-model').includes('local-fixture'))
  pressBack()
  await until(()=>!doc.querySelector('.model-picker'))
  pressBack()
  await until(()=>doc.querySelector('[aria-label="会话历史"]'))
  doc.querySelector('[aria-label="会话历史"]').click()
  await until(()=>button('＋ 新对话'))
  button('＋ 新对话').click()
  await until(()=>button('local-fixture:8b') && doc.querySelector('textarea'))
  input(doc.querySelector('textarea'), 'Use the local model')
  await until(()=>!doc.querySelector('[aria-label="发送"]').disabled)
  doc.querySelector('[aria-label="发送"]').click()
  await until(()=>doc.querySelector('.message-markdown')?.textContent.includes('Verified keyless local reply'))
  const attachmentDb = await new Promise((resolve, reject) => {
    const req = window.indexedDB.open('aiclaw-attachments', 1)
    req.onupgradeneeded = () => req.result.createObjectStore('files', {keyPath:['session','id']})
      .createIndex('session','session')
    req.onsuccess = () => resolve(req.result)
    req.onerror = () => reject(req.error)
  })
  await new Promise((resolve, reject) => {
    const tx = attachmentDb.transaction('files','readwrite')
    tx.oncomplete = resolve
    tx.onabort = () => reject(tx.error)
    for (const [owner,id,name] of [[sessionId,'old-1','first.pdf'],[sessionId,'old-2','second.docx'],
      ['other-chat','other','other.pdf']]) {
      tx.objectStore('files').put({session:owner,id,name,file:{name,size:512}})
    }
  })
  attachmentDb.close()
  const askAttachment = (id, params) => receive({payload:JSON.stringify({
    id,method:'attachment/request',params:{sessionId,...params},
  })})
  askAttachment('attachment-fixture-list',{limit:1})
  await until(()=>attachmentResponses.get('attachment-fixture-list'))
  const firstPage = JSON.parse(attachmentResponses.get('attachment-fixture-list').result.text)
  assert.deepEqual(firstPage,{attachments:[{id:'old-1',name:'first.pdf',size:512}],nextOffset:1})
  askAttachment('attachment-fixture-next',{limit:1,offset:firstPage.nextOffset})
  await until(()=>attachmentResponses.get('attachment-fixture-next'))
  assert.deepEqual(JSON.parse(attachmentResponses.get('attachment-fixture-next').result.text),
    {attachments:[{id:'old-2',name:'second.docx',size:512}]})
  askAttachment('attachment-fixture-hidden',{attachmentId:'other'})
  await until(()=>attachmentResponses.get('attachment-fixture-hidden')?.error)
  const workerRequests = []
  let closedWorkers = 0
  window.Worker = class {
    postMessage(request) { workerRequests.push(request) }
    terminate() { closedWorkers++ }
  }
  const restoredRequest = 'attachment-fixture-canceled'
  askAttachment(restoredRequest,{attachmentId:'old-1',mode:'read',section:2})
  askAttachment(restoredRequest,{attachmentId:'old-1',mode:'read',section:2})
  await until(()=>workerRequests.length === 1)
  assert.equal(workerRequests[0].file.name,'first.pdf')
  assert.equal(workerRequests[0].query.section,2)
  emit('host/requestCancelled',{id:restoredRequest,method:'attachment/request'})
  await until(()=>closedWorkers === 1)
  assert.equal(attachmentResponses.has(restoredRequest),false)
  console.log('Mobile UI passed conversation, model selection, voice, sidebar navigation and generated media checks')
} finally {
  frames.close()
  kernel.stdin.end()
  kernel.kill()
  fixture.closeAllConnections()
  fixture.close()
  window.close()
  await rm(temp,{recursive:true,force:true})
}
