<script setup>
import { t } from './locale.js'
import { ref, onMounted } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import MediaImage from './MediaImage.vue'
const canShare = typeof navigator.share === 'function'
const props = defineProps({ name: String })
defineEmits(['preview', 'actions'])
const url = ref(''),
  error = ref('')
async function load() {
  try {
    url.value = await invoke('generated_media', { name: props.name })
    error.value = ''
  } catch (e) {
    error.value = String(e)
  }
}
async function save() {
  try {
    await invoke('export_file', { name: props.name })
  } catch (e) {
    error.value = String(e)
  }
}
onMounted(load)
</script>
<template>
  <MediaImage v-if="url.startsWith('data:image/')" :url="url" :alt="t('生成的图片')"
    @preview="$emit('preview', { type: 'image', url, name })"
    @actions="$emit('actions', { url, name })" />
  <audio v-else-if="url" :src="url" controls preload="none"></audio>
  <button v-else-if="error" @click="load">
    {{ t('重新加载') }} {{ name }} · {{ t(error) }}
  </button>
  <div v-if="url && !url.startsWith('data:image/')">
    <button @click="save">{{ t('另存为') }}</button>
    <button v-if="canShare" @click="$emit('actions', { url, name })">{{ t('更多') }}</button>
    <small v-if="error">{{ t(error) }}</small>
  </div>
</template>
