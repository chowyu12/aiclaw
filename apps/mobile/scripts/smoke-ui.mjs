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
let updateDone
const updated = new Promise((resolve,reject)=>{updateDone = frame => frame.error ? reject(new Error(frame.error.message)) : resolve()})
createInterface({input:kernel.stdout}).on('line', payload => {
  const frame=JSON.parse(payload)
  if(frame.id===99999) updateDone(frame)
  else receive({payload})
})
window.__TAURI_INTERNALS__ = {
  transformCallback(fn) { receive=fn; return 1 },
  async invoke(command, args) {
    if(command==='plugin:event|listen') return 1
    if(command==='kernel_start') return workspace
    if(command==='kernel_send') { kernel.stdin.write(args.frame+'\n'); return }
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
  await until(()=>doc.querySelector('form button:not(:disabled)'))
  const fields=doc.querySelectorAll('form input')
  input(fields[0],'https://example.test/v1')
  input(fields[1],'fixture-model')
  input(fields[2],'mobile-test')
  doc.querySelector('form').dispatchEvent(new window.Event('submit',{cancelable:true}))
  await until(()=>!doc.querySelector('form'))
  // The actual UI requires HTTPS. Change only the fixture endpoint through
  // the normal provider API so the offline test can run without a CA install.
  const address=fixture.address()
  kernel.stdin.write(JSON.stringify({jsonrpc:'2.0',id:99999,method:'provider/update',params:{id:Number(doc.querySelector('nav select:last-child').value),baseUrl:'http://127.0.0.1:'+address.port}})+'\n')
  await updated
  input(doc.querySelector('textarea'),'Check mobile conversation')
  await until(()=>doc.querySelector('footer button:not(:disabled)'))
  doc.querySelector('footer button').click()
  await until(()=>doc.querySelector('section').textContent.includes('Verified mobile reply'))
  assert.ok(doc.querySelector('nav select').value)
  console.log('Mobile Vue UI: provider setup, session creation, streaming and history rendering passed')
} finally {
  kernel.stdin.end()
  kernel.kill()
  fixture.closeAllConnections()
  fixture.close()
  window.close()
  await rm(temp,{recursive:true,force:true})
}
