<script setup>
import { t } from './locale.js'
import { ref, onUnmounted } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import { isNewer, normalizeVersion } from '../desktop/src/main/version'
import { version } from './package.json'

const checking = ref(false)
const message = ref(''), detail = ref('')
const available = ref(false)
const releaseTag = ref('')
let request
onUnmounted(() => request?.abort())

async function check() {
  if (checking.value) return
  checking.value = true
  available.value = false
  message.value = ''
  detail.value = ''
  request = new AbortController()
  const controller = request
  let timer
  try {
    let tag
    try {
      tag = await invoke('latest_release_tag')
      if (!/^v?\d+\.\d+\.\d+$/.test(tag)) throw Error(t('发布页版本信息无效'))
    } catch (nativeError) {
      if (controller.signal.aborted) return
      timer = setTimeout(() => controller.abort(), 8000)
      try {
        const response = await fetch('https://aiclaw.homes/downloads/latest.json', {
          signal: controller.signal, credentials: 'omit', cache: 'no-cache',
        })
        if (!response.ok) throw Error('HTTP ' + response.status)
        const release = await response.json()
        if (release.draft || release.prerelease || !/^v\d+\.\d+\.\d+$/.test(release.tag_name))
          throw Error(t('版本信息无效'))
        tag = release.tag_name
      } catch (apiError) {
        throw Error(t('发布页：') + String(nativeError) + t('；备用接口：') +
          (controller.signal.aborted ? t('请求超时') : apiError.message || String(apiError)))
      }
    }
    const latest = normalizeVersion(tag)
    releaseTag.value = 'v'+latest
    available.value = isNewer(latest, version)
    message.value = available.value ? '发现新版本 v' : '当前已是最新版本'
    detail.value = available.value ? latest : ''
  } catch (error) {
    message.value = '暂时无法检查更新。'
    detail.value = error.message
  } finally {
    clearTimeout(timer)
    checking.value = false
  }
}
async function openRelease(backup=false) {
  try { await invoke('open_release_page',{tag:releaseTag.value,backup}) }
  catch { message.value = '未能打开发布页，请重试'; detail.value = '' }
}
</script>
<template>
  <small>{{ t('关于 AIClaw') }}</small>
  <div class="group">
    <div class="row">
      <span>{{ t('当前版本') }} <b>v{{ version }}</b></span>
      <button class="accent" :disabled="checking" @click="check">{{ checking ? t('检查中…') : t('检查更新') }}</button>
    </div>
    <p v-if="message" role="status">{{ t(message) }}{{ detail }}</p>
    <button v-if="available" class="solid" @click="openRelease(false)">{{ t('前往下载') }}</button>
    <button v-if="available" @click="openRelease(true)">{{ t('GitHub 备用下载') }}</button>
  </div>
</template>
