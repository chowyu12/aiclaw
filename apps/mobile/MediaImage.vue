<script setup>
import { onUnmounted } from 'vue'
defineProps({ url: String, alt: String })
const emit = defineEmits(['preview', 'actions'])
let timer, origin, held = false
function cancel() {
  clearTimeout(timer)
  origin = null
}
function actions() {
  cancel()
  if (!held) emit('actions')
  held = true
}
function down(e) {
  cancel()
  held = false
  if (e.button !== 0 || !e.isPrimary) return
  origin = [e.clientX, e.clientY]
  timer = setTimeout(actions, 500)
}
function move(e) {
  if (origin && Math.hypot(e.clientX - origin[0], e.clientY - origin[1]) > 10) cancel()
}
function click() {
  if (!held) emit('preview')
  held = false
}
onUnmounted(cancel)
</script>
<template>
  <button class="photo-open" :aria-label="alt" @click="click"
    @pointerdown="down" @pointermove="move" @pointerup="cancel" @pointercancel="cancel" @pointerleave="cancel"
    @contextmenu.prevent="actions" @keydown.shift.f10.prevent="held = false; actions()">
    <img class="chat-photo" :src="url" :alt="alt" draggable="false" />
  </button>
</template>
