<script setup>
import { ref, onUnmounted } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import { isNewer, normalizeVersion } from '../desktop/src/main/version'
import { version } from './package.json'

const checking = ref(false)
const message = ref('')
const available = ref(false)
let request
onUnmounted(() => request?.abort())

async function check() {
  if (checking.value) return
  checking.value = true
  available.value = false
  message.value = ''
  request = new AbortController()
  const timer = setTimeout(() => request.abort(), 12000)
  try {
    const response = await fetch('https://api.github.com/repos/chowyu12/aiclaw/releases/latest', {
      signal: request.signal, cache: 'no-store', credentials: 'omit',
    })
    if (!response.ok) throw new Error('HTTP ' + response.status)
    const release = await response.json()
    if (release.draft || release.prerelease || !/^v?\d+\.\d+\.\d+$/.test(release.tag_name))
      throw new Error('版本信息无效')
    const latest = normalizeVersion(release.tag_name)
    available.value = isNewer(latest, version)
    message.value = available.value ? '发现新版本 v' + latest : '当前已是最新版本'
  } catch (error) {
    message.value = '暂时无法检查更新，请稍后重试'
  } finally {
    clearTimeout(timer)
    checking.value = false
  }
}
async function openRelease() {
  try { await invoke('open_release_page') }
  catch { message.value = '未能打开发布页，请重试' }
}
</script>
<template>
  <small>关于 AIClaw</small>
  <div class="group">
    <div class="row">
      <span>当前版本 <b>v{{ version }}</b></span>
      <button class="accent" :disabled="checking" @click="check">{{ checking ? '检查中…' : '检查更新' }}</button>
    </div>
    <p v-if="message" role="status">{{ message }}</p>
    <button v-if="available" class="solid" @click="openRelease">前往下载</button>
  </div>
</template>
