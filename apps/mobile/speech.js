import { t, locale } from './locale.js'
import { invoke } from '@tauri-apps/api/core'

const nativeAndroid = () => /Android/i.test(navigator.userAgent)
let generation = 0
export function stopReading() {
  generation++
  if (nativeAndroid()) return invoke('plugin:device-permissions|silence')
  globalThis.speechSynthesis?.cancel()
}
export async function readAloud(text) {
  const ticket = ++generation
  for (const chunk of text.match(
    /[\s\S]{1,1200}(?:[。！？.!?\n]|$)|[\s\S]{1,1200}/gu,
  ) || []) {
    if (ticket !== generation) break
    if (nativeAndroid())
      await invoke('plugin:device-permissions|speak', { text: chunk, locale:locale.value })
    else {
      if (!globalThis.speechSynthesis) throw Error(t('设备未提供语音朗读服务'))
      await new Promise((resolve, reject) => {
        const utterance = new SpeechSynthesisUtterance(chunk)
        utterance.lang = locale.value
        utterance.onend = resolve
        utterance.onerror = (e) =>
          ticket !== generation
            ? resolve()
            : reject(Error(t('朗读失败：') + e.error))
        speechSynthesis.speak(utterance)
      })
    }
  }
}
