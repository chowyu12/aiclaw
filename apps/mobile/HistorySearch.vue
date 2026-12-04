<script setup>
import { ref, watch } from 'vue'
import { rpc } from './kernel.js'
import { t } from './locale.js'
defineProps({ sessions:Array, current:String, disabled:Boolean })
defineEmits(['select'])
const query = ref(''), results = ref([]), pending = ref(false), failure = ref('')
watch(query, (value, _, clean) => {
  const keyword = value.trim()
  results.value = []; failure.value = ''; pending.value = !!keyword
  if (!keyword) return
  let stale = false, requestId, finished = false
  const timer = setTimeout(async () => {
    requestId = Array.from(crypto.getRandomValues(new Uint32Array(4))).join('-')
    try {
      const result = await rpc('session/search', {keyword, requestId})
      if (!stale) results.value = result.sessions
    } catch (e) { if (!stale) failure.value = String(e.message || e) }
    finally { finished = true; if (!stale) pending.value = false }
  }, 180)
  clean(() => {
    stale = true
    clearTimeout(timer)
    if (requestId && !finished) rpc('session/search/cancel', {requestId}).catch(console.error)
  })
})
</script>
<template>
  <input v-model="query" class="model-query" type="search" :aria-label="t('搜索历史对话')" :placeholder="t('搜索历史对话')" />
  <nav :aria-label="t('会话列表')">
    <p v-if="failure" role="alert">{{ failure }}</p>
    <small v-else-if="query.trim() && !results.length" role="status">{{ pending ? t('正在搜索…') : t('没有匹配的对话') }}</small>
    <button v-for="s in (query.trim() ? results : sessions)" :key="s.id" :disabled="disabled"
      :aria-current="current === s.id ? 'page' : undefined" @click="$emit('select', s.id, query.trim(), s.matchItemId)">
      <span>{{ s.title || t('未命名会话') }}</span><small v-if="query.trim() && s.snippet">{{ s.snippet }}</small>
    </button>
  </nav>
</template>
