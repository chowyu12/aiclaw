<script setup>
const emit = defineEmits(['preview', 'file', 'source'])
defineProps({ html: String })

function openLink(event) {
  const target = event.target.closest('[data-image], a[href]')
  if (!target) return
  event.preventDefault()
  if (target.dataset.source) return emit('source', target.dataset.source)
  if (target.dataset.file) return emit('file', target.dataset.file)
  const image = target.dataset.image
  emit('preview', { type: image ? 'image' : 'web', url: image || target.href })
}
</script>
<template>
  <div class="message-markdown" @click="openLink" v-html="html"></div>
</template>
<style>
.message-markdown {
  white-space: normal;
  line-height: 1.7;
  min-width: 0;
}
.message-markdown > :first-child { margin-top: 0; }
.message-markdown > :last-child { margin-bottom: 0; }
.message-markdown :is(h1,h2,h3,h4,h5,h6) {
  margin: 1em 0 .35em;
  font-size: 1.08em;
  line-height: 1.45;
  letter-spacing: normal;
}
.message-markdown h1 { font-size: 1.35em; }
.message-markdown h2 { font-size: 1.2em; }
.message-markdown :is(p,ul,ol,pre,blockquote,table) { margin: .55em 0; }
.message-markdown :is(ul,ol) { padding-inline-start: 1.5em; }
.message-markdown li + li { margin-top: .2em; }
.message-markdown blockquote { border-inline-start: 3px solid var(--border); padding-inline-start: .8em; color: var(--secondary); }
.message-markdown code { background: var(--soft); border-radius: 4px; padding: .1em .25em; font-size: .9em; }
.message-markdown pre { white-space: pre; overflow-wrap: normal; overflow-x: auto; padding: 12px; background: var(--soft); border-radius: 10px; }
.message-markdown pre code { padding: 0; }
.message-markdown table { display: block; overflow-x: auto; border-collapse: collapse; }
.message-markdown :is(td,th) { border: 1px solid var(--border); padding: .3em .65em; }
.message-markdown a { color: var(--accent); text-underline-offset: .15em; }
</style>
