<script setup>
import { ref, onMounted } from 'vue'
import { invoke } from '@tauri-apps/api/core'
const canShare = typeof navigator.share === 'function'
const props = defineProps({ name: String })
defineEmits(['preview'])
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
async function share() {
  try {
    const [head, encoded] = url.value.split(',')
    const file = new File(
      [Uint8Array.from(atob(encoded), (c) => c.charCodeAt(0))],
      props.name.split('/').pop(),
      { type: head.slice(5, -7) },
    )
    if (navigator.canShare?.({ files: [file] }))
      await navigator.share({ files: [file] })
    else await save()
  } catch (e) {
    if (e.name !== 'AbortError') error.value = String(e)
  }
}
onMounted(load)
</script>
<template>
  <button
    v-if="url.startsWith('data:image/')"
    class="photo-open"
    @click="$emit('preview', { type: 'image', url })"
  >
    <img class="chat-photo" :src="url" alt="生成的图片" />
  </button>
  <audio v-else-if="url" :src="url" controls preload="none"></audio>
  <button v-else-if="error" @click="load">
    重新加载 {{ name }} · {{ error }}
  </button>
  <div v-if="url">
    <button @click="save">另存为</button
    ><button v-if="canShare" @click="share">分享</button
    ><small v-if="error">{{ error }}</small>
  </div>
</template>
