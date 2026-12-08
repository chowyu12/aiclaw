// Exercise the built mobile UI in Chromium with its real File, PDF worker and IndexedDB implementations.
const { app, BrowserWindow } = require('electron')
const { createServer } = require('node:http')
const { mkdtempSync, readFileSync, rmSync } = require('node:fs')
const path = require('node:path')
const { tmpdir } = require('node:os')
const dir = mkdtempSync(path.join(tmpdir(), 'aiclaw-mobile-workflows-'))
app.setPath('userData', dir)
const dist = path.resolve(__dirname, '../dist')

function installHost() {
  localStorage.setItem('mobile-language','en')
  let callback
  const sessions = [{id:'a',title:'Field notes'}, {id:'b',title:'Receipts'}]
  const messages = {a:[], b:[{kind:'agentMessage',id:'needle',text:'The invoice total is 81.'}]}
  const records = []
  window.fixture = {records, messages, sessions, started:[], submitted:[], recovered:[], accept:true, share:null, ack:true}
  window.__TAURI_INTERNALS__ = {
    transformCallback(fn) { callback = fn; return 1 },
    async invoke(command,args) {
      if (command === 'plugin:event|listen') return 1
      if (command === 'kernel_start') return '/fixture'
      if (command === 'import_file') return args.name
      if (command.endsWith('|inbox')) return {manifest:fixture.share && JSON.stringify(fixture.share)}
      if (command.endsWith('|sharedfile')) return {encoded:btoa('attachment bytes')}
      if (command.endsWith('|ackshare')) {
        if (!fixture.ack) throw Error('ack interrupted')
        fixture.share = null
        return
      }
      if (command !== 'kernel_send') throw Error(command)
      const frame = JSON.parse(args.frame), p = frame.params
      let result = {}
      switch (frame.method) {
        case 'initialize': result = {dataHome:'/private'}; break
        case 'provider/list': result = {providers:[{id:1,name:'Test',enabled:true,models:['fixture#vision']}]}; break
        case 'session/start':
          fixture.started.push(p)
          sessions.unshift({id:'new',title:'Photo note'}); messages.new=[]; result={sessionId:'new'}; break
        case 'session/list': result = {sessions}; break
        case 'session/search': result = {sessions:[{...sessions[1],snippet:'The invoice total is 81.'}]}; break
        case 'session/resume':
          if (fixture.holdResume)
            await new Promise(resolve => { fixture.finishResume = resolve })
          result = {sessionId:p.sessionId,workspace:'/fixture',providerId:1,model:'fixture'}
          break
        case 'session/work': result = {pending:records}; break
        case 'session/snapshot': result = {items:messages[p.sessionId] || []}; break
        case 'session/recover': fixture.recovered.push(p); records.splice(0); break
        case 'turn/start':
          fixture.submitted.push(p)
          if (!fixture.accept) throw Error('Dispatch rejected')
          for (const item of [{kind:'userMessage',id:'asked',requestId:p.requestId,text:p.text,images:p.images},
            {kind:'agentMessage',id:'answer',text:'See [page 2](' + p.text.match(/#scan-[a-f0-9]+-2/)?.[0] + ').'}]) {
            messages[p.sessionId].push(item)
            callback({payload:JSON.stringify({method:'item/completed',params:{sessionId:p.sessionId,item}})})
          }
          callback({payload:JSON.stringify({method:'turn/completed',params:{sessionId:p.sessionId}})})
          break
      }
      callback({payload:JSON.stringify({id:frame.id,result})})
    },
  }
  window.waitFor = async fn => {
    const until = performance.now()+8000
    do {
      const value = fn()
      if (value) return value
      await new Promise(resolve => setTimeout(resolve,20))
    } while (performance.now() < until)
    throw Error('Timed out: '+fn+' / '+document.body.innerText.slice(-800))
  }
  window.input = (el,text) => { el.value=text; el.dispatchEvent(new Event('input',{bubbles:true})) }
  window.button = text => [...document.querySelectorAll('button')].find(el => el.textContent.trim()===text)
  window.click = async text => (await waitFor(()=>{const el=button(text);return el && !el.disabled && el})).click()
  window.composer = () => document.querySelector('.composer textarea')
  window.ready = () => waitFor(()=>composer() && !composer().readOnly)
  window.drawer = () => document.querySelector('[aria-controls="mobile-sidebar"]').click()
}
function twoPagePDF() {
  // Two image-only pages, with no searchable text layer.
  const objects = ['<< /Type /Catalog /Pages 2 0 R >>','<< /Type /Pages /Kids [3 0 R 6 0 R] /Count 2 >>']
  for (const color of ['FF0000>','0000FF>']) {
    const page = objects.length + 1, draw = 'q 64 0 0 64 0 0 cm /Scan Do Q'
    objects.push('<< /Type /Page /Parent 2 0 R /MediaBox [0 0 64 64] /Resources << /XObject << /Scan '+(page+2)+' 0 R >> >> /Contents '+(page+1)+' 0 R >>',
      '<< /Length '+draw.length+' >>\nstream\n'+draw+'\nendstream',
      '<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /ASCIIHexDecode /Length '+color.length+' >>\nstream\n'+color+'\nendstream')
  }
  let pdf = '%PDF-1.4\n'
  const offsets = ['0000000000 65535 f ']
  objects.forEach((obj,i) => { offsets.push(String(pdf.length).padStart(10,'0')+' 00000 n '); pdf += (i+1)+' 0 obj\n'+obj+'\nendobj\n' })
  return pdf+'xref\n0 '+offsets.length+'\n'+offsets.join('\n')+'\ntrailer\n<< /Size '+offsets.length+' /Root 1 0 R >>\nstartxref\n'+pdf.length+'\n%%EOF'
}
const server = createServer((req,res) => {
  const file = path.resolve(dist,'.'+new URL(req.url,'http://localhost').pathname)
  if (file !== dist && !file.startsWith(dist+path.sep)) { res.writeHead(404).end(); return }
  try {
    const html = file === dist
    res.setHeader('Content-Type', html?'text/html; charset=utf-8':file.endsWith('.css')?'text/css':'text/javascript')
    res.end(html?readFileSync(path.join(dist,'index.html'),'utf8').replace('<head>', '<head><script>('+installHost+')();</script>'):readFileSync(file))
  } catch { res.writeHead(404).end() }
})
async function run() {
  await app.whenReady()
  await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve))
  const win = new BrowserWindow({show:false,webPreferences:{backgroundThrottling:false}})
  const site = 'http://127.0.0.1:'+server.address().port
  const runPage = (fn,arg) => win.webContents.executeJavaScript('('+fn+')('+JSON.stringify(arg)+')')
  await win.loadURL(site)
  await runPage(async pdf => {
    await ready()
    input(composer(),'Question about the blue page')
    document.querySelector('.composer-add').click()
    const fileInput = await waitFor(()=>document.querySelector('input[accept*=".pdf"]'))
    const dt = new DataTransfer()
    dt.items.add(new File([pdf],'scan.pdf',{type:'application/pdf'}))
    fileInput.files = dt.files; fileInput.dispatchEvent(new Event('change',{bubbles:true}))
    const pages = await waitFor(()=>document.querySelector('.scan-picker input'))
    input(pages,'2')
    drawer(); await click('Receipts'); await ready()
    if (composer().value || document.querySelector('.composer-attachment')) throw Error('Draft leaked to another chat')
    drawer(); await click('Field notes'); await ready()
    await waitFor(()=>composer().value.startsWith('Question') && document.querySelector('.scan-picker input')?.value==='2')
  }, twoPagePDF())
  await win.loadURL(site)
  await runPage(async () => {
    await ready()
    if (!composer().value.startsWith('Question') || document.querySelector('.scan-picker input').value!=='2') throw Error('Draft lost after reload')
    const pages = document.querySelector('.scan-picker input')
    input(pages,'3')
    document.querySelector('.composer-send').click()
    await waitFor(()=>document.body.textContent.includes('valid page numbers'))
    if (fixture.submitted.length) throw Error('Invalid PDF selection reached the model')
    input(pages,'2')
    fixture.holdResume=true
    document.querySelector('.composer-send').click()
    await waitFor(()=>fixture.finishResume && document.querySelector('.composer-stop'))
    document.querySelector('.composer-stop').click()
    fixture.holdResume=false
    fixture.finishResume()
    await ready()
    if (fixture.submitted.length || !composer().value || !document.querySelector('.scan-picker'))
      throw Error('Stopping during preparation must keep the draft and skip model dispatch')
    fixture.accept=false
    document.querySelector('.composer-send').click()
    await waitFor(()=>document.body.textContent.includes('Dispatch rejected'))
    await ready()
    if (!composer().value || !document.querySelector('.scan-picker')) throw Error('Failed send cleared draft')
    fixture.accept=true
    document.querySelector('.composer-send').click()
    const citation = await waitFor(()=>document.querySelector('.message-markdown a[data-source]'))
    await ready()
    if (composer().value || fixture.submitted.at(-1).images.length!==1) throw Error('Wrong dispatch or pending draft')
    citation.click()
    const image = await waitFor(()=>document.querySelector('.chat-preview > img'))
    await image.decode()
    const canvas = document.createElement('canvas'); canvas.width=canvas.height=1
    const ctx = canvas.getContext('2d')
    ctx.drawImage(image,0,0,1,1)
    const [r,,b]=ctx.getImageData(0,0,1,1).data
    if (document.querySelector('article.mine')?.innerText.includes('#scan-')) throw Error('Internal source address visible in message')
    if (b!==255 || r!==0) throw Error('Citation opened the wrong PDF page')
    document.querySelector('.chat-preview button').click()
    drawer()
    const search = await waitFor(()=>document.querySelector('#mobile-sidebar input[type=search]'))
    input(search,'invoice')
    const hit = await waitFor(()=>document.querySelector('#mobile-sidebar nav button small'))
    hit.parentElement.click()
    await waitFor(()=>document.querySelector('.search-hit')?.innerText.includes('81'))
    await ready()
    fixture.share={id:'13597733-5f24-4001-88a0-4c69689ad0d1',text:'https://example.test/source',files:[{name:'shared.txt',type:'text/plain'}]}
    fixture.ack=false
    window.dispatchEvent(new Event('focus'))
    const share = await waitFor(()=>document.querySelector('[aria-label="Add shared items to a draft"]'))
    ;[...share.querySelectorAll('button')].find(el=>el.textContent==='Receipts').click()
    await waitFor(()=>document.body.textContent.includes('ack interrupted'))
    fixture.ack=true
    window.dispatchEvent(new Event('focus'))
    await waitFor(()=>!fixture.share)
    if (composer().value!=='https://example.test/source' || !document.querySelector('.composer-attachment')?.textContent.includes('shared.txt') || fixture.submitted.length!==2) throw Error('Share did not import exactly once as a draft')
    fixture.records.push({state:'uncertain',requestId:'mail',turnId:'t',payload:{text:'Send invoice'}})
    window.dispatchEvent(new Event('focus'))
    await click('Write a follow-up')
    await ready()
    if (!composer().value.includes('Review the previous results') || fixture.recovered.length || fixture.submitted.length!==2) throw Error('Uncertain execution replayed')
    await click('Dismiss')
    await waitFor(()=>!fixture.records.length)
    fixture.records.push({state:'queued',requestId:'untouched',payload:{text:'Read invoice'}})
    window.dispatchEvent(new Event('focus'))
    await click('Continue')
    await waitFor(()=>fixture.recovered.at(-1).action==='resume')
    await ready()
    drawer()
    await click('Settings')
    ;(await waitFor(()=>[...document.querySelectorAll('button')].find(el=>el.textContent.includes('Multimodal models, email and skills')))).click()
    const summary = await waitFor(()=>[...document.querySelectorAll('label')].find(el=>el.textContent.includes('Reasoning summary'))?.querySelector('select'))
    if (summary.value !== 'none') throw Error('Unexpected default reasoning summary')
    summary.value = 'concise'
    summary.dispatchEvent(new Event('change',{bubbles:true}))
    await click('‹ Settings')
    await click('‹ Chat')
    await ready()
    drawer()
    ;(await waitFor(()=>document.querySelector('.sidebar-new'))).click()
    await waitFor(()=>localStorage.getItem('mobile-last-chat')==='' && !composer().readOnly)
    input(composer(),'Compare these two photos')
    document.querySelector('.composer-add').click()
    const picker = await waitFor(()=>document.querySelector('input[accept="image/*"][multiple]'))
    const dt = new DataTransfer()
    for (const color of ['red','blue']) {
      const canvas = document.createElement('canvas'); canvas.width=canvas.height=4
      const ctx = canvas.getContext('2d'); ctx.fillStyle=color; ctx.fillRect(0,0,4,4)
      dt.items.add(new File([await new Promise(r=>canvas.toBlob(r))],color+'.png',{type:'image/png'}))
    }
    picker.files=dt.files; picker.dispatchEvent(new Event('change',{bubbles:true}))
    await waitFor(()=>document.querySelectorAll('.photo-thumb').length===2)
    await ready()
  })
  await win.loadURL(site)
  await runPage(async () => {
    await ready()
    if (document.querySelectorAll('.photo-thumb').length!==2 || !composer().value.includes('two photos')) throw Error('New chat draft after restart: '+JSON.stringify([composer().value,document.querySelectorAll('.photo-thumb').length,localStorage.getItem('mobile-last-chat')]))
    document.querySelector('.composer-send').click()
    const citation = await waitFor(()=>document.querySelector('.message-markdown a[data-source]'))
    await ready()
    if (fixture.started[0]?.reasoningSummary !== 'concise') throw Error('Saved reasoning summary did not reach the new Agent session')
    citation.click()
    const image = await waitFor(()=>document.querySelector('.chat-preview > img'))
    await image.decode()
    if (image.src.split(',')[1] !== fixture.submitted[0].images[1]) throw Error('Photo citation does not match the second photo')
  })
  win.destroy()
}
run().then(()=>console.log('Mobile workflows passed draft switching/restart, failed and successful sends, scanned PDF and multiphoto page citations, history search, share redelivery, recovery, and reasoning summary preferences.'))
  .catch(error=>{console.error(error);process.exitCode=1})
  .finally(()=>{server.close();app.quit()})
app.on('quit',()=>rmSync(dir,{force:true,recursive:true}))
