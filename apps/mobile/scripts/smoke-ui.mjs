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
const fixture = createServer((req, res) => {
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
  console.log('Mobile UI: channel discovery, model selection and streaming passed')
} finally {
  kernel.stdin.end()
  kernel.kill()
  fixture.closeAllConnections()
  fixture.close()
  window.close()
  await rm(temp,{recursive:true,force:true})
}
