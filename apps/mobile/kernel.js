import metadata from './package.json'
import { invoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'

let sequence = 0
const pending = new Map()
export async function start(onEvent) {
  await listen('kernel-frame', ({payload}) => {
    const frame = JSON.parse(payload)
    if (frame.method) return onEvent(frame)
    const waiter = pending.get(frame.id)
    if (!waiter) return
    pending.delete(frame.id)
    if (frame.error) waiter.reject(new Error(frame.error.message))
    else {
      try {
        // Apply an ordered snapshot before consuming later kernel notifications.
        waiter.onResult?.(frame.result)
        waiter.resolve(frame.result)
      } catch (error) {
        waiter.reject(error)
      }
    }
  })
  const workspace = await invoke('kernel_start')
  const {dataHome} = await rpc('initialize', {clientName:'aiclaw-mobile',clientVersion:metadata.version,liveTimeline:true})
  return { workspace, dataHome }
}
export function send(frame) {
  return invoke('kernel_send', {frame: JSON.stringify({jsonrpc:'2.0', ...frame})})
}
export function rpc(method, params = {}, onResult) {
  const id = ++sequence
  return new Promise((resolve, reject) => {
    // A dropped start receipt must not leave the composer permanently busy.
    const timer = method === 'turn/start' ? setTimeout(() => {
      if (pending.delete(id)) reject(new Error('turn/start timeout'))
    }, 30000) : undefined
    pending.set(id, {resolve: result => { clearTimeout(timer); resolve(result) },
      reject: error => { clearTimeout(timer); reject(error) }, onResult})
    send({id, method, params}).catch(error => { pending.delete(id); clearTimeout(timer); reject(error) })
  })
}
