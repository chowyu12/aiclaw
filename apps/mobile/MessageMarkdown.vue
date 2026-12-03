<script>
import MarkdownIt from 'markdown-it'

const markdown = new MarkdownIt({ html: false, breaks: true, linkify: true })
markdown.renderer.rules.image = (tokens, index) => {
  const token = tokens[index]
  const src = token.attrGet('src') || ''
  const escape = markdown.utils.escapeHtml
  if (!/^https?:\/\//i.test(src)) return escape(token.content)
  return `<button type="button" data-image="${escape(src)}">查看图片 · ${escape(token.content || '图片')}</button>`
}
markdown.validateLink = href => /^https?:\/\//i.test(href)
</script>
<script setup>
import { computed } from 'vue'
const emit = defineEmits(['preview'])
const props = defineProps({ text: { type: String, required: true } })
const html = computed(() => markdown.render(props.text))

function openLink(event) {
  const target = event.target.closest('[data-image], a[href]')
  if (!target) return
  event.preventDefault()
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
.message-markdown blockquote { border-inline-start: 3px solid #cdcbe5; padding-inline-start: .8em; color: #515365; }
.message-markdown code { background: #f2f2f7; border-radius: 4px; padding: .1em .25em; font-size: .9em; }
.message-markdown pre { white-space: pre; overflow-wrap: normal; overflow-x: auto; padding: 12px; background: #f2f2f7; border-radius: 10px; }
.message-markdown pre code { padding: 0; }
.message-markdown table { display: block; overflow-x: auto; border-collapse: collapse; }
.message-markdown :is(td,th) { border: 1px solid #dddde8; padding: .3em .65em; }
.message-markdown a { color: #514da4; text-underline-offset: .15em; }
</style>
