// Exercise the built Vue UI with the real JSON-RPC kernel and a local model fixture.
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { mkdtemp, mkdir, readFile, readdir, rm } from 'node:fs/promises'
import { createServer } from 'node:http'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { createInterface } from 'node:readline'
import { setTimeout as delay } from 'node:timers/promises'
import { JSDOM } from 'jsdom'

const temp = await mkdtemp(join(tmpdir(), 'aiclaw-mobile-ui-'))
const workspace = join(temp, 'workspace')
await mkdir(workspace)
let searches=0, calls=0
const fixture = createServer(async (req, res) => {
  if(req.method!=='POST'){res.writeHead(405);res.end();return}
  let raw=''
  for await(const chunk of req)raw+=chunk
  const body=JSON.parse(raw)
  if(req.url==='/search'){
    assert.equal(body.api_key,'search-secret')
    assert.equal(body.query,'fixture query')
    searches++
    res.end(JSON.stringify({results:[{title:'Fixture source',url:'https://example.test/article',content:'fixture snippet'}]}))
    return
  }
  if(req.url==='/mcp'){
    if(!body.id){res.writeHead(202);res.end();return}
    const results={initialize:{protocolVersion:'2025-03-26',capabilities:{tools:{}},serverInfo:{name:'fixture',version:'1'}},'tools/list':{tools:[{name:'lookup',description:'Read fixture docs',inputSchema:{type:'object',properties:{}}}]},'tools/call':{content:[{type:'text',text:'fixture MCP result'}]}}
    if(body.method==='tools/call'){assert.equal(body.params.name,'lookup');calls++}
    res.setHeader('Content-Type','application/json')
    res.end(JSON.stringify({jsonrpc:'2.0',id:body.id,result:results[body.method]}));return
  }
  if(raw.includes('Exercise network tools')){
    const defs=body.tools.map(t=>t.function.name)
    assert.ok(defs.includes('web_search'))
    const remote=defs.find(name=>name.endsWith('lookup'))
    assert.ok(remote)
    if(!searches || !calls){
      const name=searches?remote:'web_search'
      const args=searches?{}:{query:'fixture query'}
      res.setHeader('Content-Type','text/event-stream')
      res.end('data: '+JSON.stringify({choices:[{finish_reason:'tool_calls',delta:{tool_calls:[{index:0,id:'call_'+name,type:'function',function:{name,arguments:JSON.stringify(args)}}]}}]})+'\n\ndata: [DONE]\n\n')
      return
    }
    assert.ok(raw.includes('fixture snippet') && raw.includes('fixture MCP result'))
  }
  assert.equal(req.headers.authorization, 'Bearer mobile-test')
  res.writeHead(200, {'Content-Type':'text/event-stream'})
  res.end('data: {"choices":[{"delta":{"content":"Verified mobile reply"}}]}\n\ndata: [DONE]\n\n')
})
await new Promise(resolve => fixture.listen(0, '127.0.0.1', resolve))
const kernel = spawn(process.env.AICLAW_TEST_KERNEL || 'tools/claw-agent/claw-agent', [
  'serve', '--data-home='+join(temp,'private'), '--app-db='+join(temp,'private','aiclaw.db')
], {stdio:['pipe','pipe','inherit']})
const dom = new JSDOM('<main id="app"></main>', {runScripts:'outside-only', url:'https://tauri.localhost'})
const { window } = dom
let receive
createInterface({input:kernel.stdout}).on('line', payload => receive({payload}))
window.__TAURI_INTERNALS__ = {
  transformCallback(fn) { receive=fn; return 1 },
  async invoke(command, args) {
    if(command==='plugin:event|listen') return 1
    if(command==='kernel_start') return workspace
    if(command==='kernel_send') {
      const frame=JSON.parse(args.frame)
      if(frame.method==='provider/discover'){
        assert.equal(frame.params.apiKey,'mobile-test')
        assert.equal(frame.params.baseUrl,'https://example.test/v1')
        receive({payload:JSON.stringify({id:frame.id,result:{models:['fixture-model','second-model']}})})
      } else {
        if(frame.method==='provider/create')frame.params.baseUrl='http://127.0.0.1:'+fixture.address().port
        const local='http://127.0.0.1:'+fixture.address().port
        if(frame.method==='search/create')frame.params.baseUrl=local
        if(frame.method==='mcp/probe')frame.params.server.url=local+'/mcp'
        const mcp=(frame.params?.refresh||frame.params)?.mcpServers?.docs
        if(mcp)mcp.url=local+'/mcp'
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
  const base='apps/mobile/dist/assets'
  const bundle=(await readdir(base)).find(file=>file.endsWith('.js'))
  window.eval(await readFile(join(base,bundle),'utf8'))
  const button=text=>[...doc.querySelectorAll('button')].find(b=>b.textContent.trim()===text)
  await until(()=>button('添加模型渠道')&&!button('添加模型渠道').disabled)
  button('添加模型渠道').click()
  await until(()=>doc.querySelector('form'))
  const fields=doc.querySelectorAll('form input')
  input(fields[0],'Fixture channel')
  input(fields[1],'https://example.test/v1')
  input(fields[2],'mobile-test')
  button('连接并拉取模型').click()
  await until(()=>doc.querySelectorAll('input[type=checkbox]').length===2)
  doc.querySelector('form').dispatchEvent(new window.Event('submit',{cancelable:true}))
  await until(()=>doc.querySelector('select'))
  const picker=doc.querySelector('select')
  picker.selectedIndex=1
  picker.dispatchEvent(new window.Event('change'))
  button('‹ 对话').click()
  await until(()=>doc.querySelector('textarea'))
  assert.ok(button('second-model ⌄'))
  input(doc.querySelector('textarea'),'Check mobile conversation')
  const send=doc.querySelector('[aria-label="发送"]')
  await until(()=>!send.disabled)
  send.click()
  await until(()=>doc.querySelector('section').textContent.includes('Verified mobile reply'))
  await until(()=>!button('停止'))
  doc.querySelector('[aria-label="设置"]').click()
  await until(()=>[...doc.querySelectorAll('button')].some(b=>b.textContent.includes('联网搜索与 MCP')))
  ;[...doc.querySelectorAll('button')].find(b=>b.textContent.includes('联网搜索与 MCP')).click()
  await until(()=>doc.querySelector('input[type=password]'))
  input(doc.querySelector('input[type=password]'),'search-secret')
  button('保存搜索设置').click()
  await until(()=>doc.body.textContent.includes('搜索设置已保存'))
  input(doc.querySelector('input[placeholder="例如：docs"]'),'docs')
  input(doc.querySelector('input[type=url]'),'https://fixture.test/mcp')
  button('连接并添加服务').click()
  await until(()=>doc.body.textContent.includes('已连接 · 1 个工具'))
  button('‹ 设置').click()
  await until(()=>button('‹ 对话'))
  button('‹ 对话').click()
  await until(()=>doc.querySelector('textarea'))
  input(doc.querySelector('textarea'),'Exercise network tools')
  await until(()=>!doc.querySelector('[aria-label="发送"]').disabled)
  doc.querySelector('[aria-label="发送"]').click()
  await until(()=>button('允许一次'))
  button('允许一次').click()
  await until(()=>calls===1 && !button('停止'))
  assert.equal(searches,1)
  assert.equal(doc.querySelector('section').textContent.split('Verified mobile reply').length,3)
  console.log('Mobile UI passed channel discovery, streamed replies, current-session web search and approved remote MCP calls')
} finally {
  kernel.stdin.end()
  kernel.kill()
  fixture.closeAllConnections()
  fixture.close()
  window.close()
  await rm(temp,{recursive:true,force:true})
}
