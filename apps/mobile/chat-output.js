import { translate } from './locale.js'
import { scanLink, scanMessage } from './scan-pages.js'
import MarkdownIt from 'markdown-it'

export function mobileOutput(workspace, language) {
  const markdown = new MarkdownIt({ html: false, breaks: true, linkify: true })
  const web = /^https?:\/\//i
  const root = workspace?.replace(/^\/data\/data\//, '/data/user/0/')
  const mediaFile = /\.(png|jpe?g|webp|gif|mp3|wav|m4a|ogg|opus|webm|flac|aac)$/i
  const inlineImage = /^data:image\/(?:png|jpeg|gif|webp);base64,/i
  function localFile(href, encoded = true) {
    let name
    try { name = encoded ? decodeURIComponent(href) : href } catch { return '' }
    // Android exposes the owner profile's app data under either spelling.
    name = name.replace(/^\/data\/data\//, '/data/user/0/')
    if (root && name.startsWith(root + '/')) name = name.slice(root.length + 1)
    name = name.replace(/^\.\//, '')
    if (/[\\:\x00-\x1f]/.test(name)) return ''
    if (name.split('/').some(part => !part || part.startsWith('.'))) return ''
    return /\.[\w-]+$/.test(name) ? name : ''
  }
  markdown.validateLink = href => scanLink.test(href) || web.test(href) || !!localFile(href)
  const escape = markdown.utils.escapeHtml
  markdown.renderer.rules.image = (tokens, index, options, env) => {
    const token = tokens[index], src = token.attrGet('src')
    const file = localFile(src)
    if (mediaFile.test(file)) {
      env.media.add(file)
      return ''
    }
    if (!web.test(src)) return escape(token.content)
    return `<button type="button" data-image="${escape(src)}">${escape(translate(language, '查看图片'))} · ${escape(token.content || translate(language, '图片'))}</button>`
  }
  markdown.renderer.rules.link_open = (tokens, index, options, env, renderer) => {
    const token = tokens[index], file = localFile(token.attrGet('href'))
    if (scanLink.test(token.attrGet('href'))) token.attrSet('data-source', token.attrGet('href'))
    else if (file) {
      token.attrSet('href', '#')
      token.attrSet('data-file', file)
    }
    return renderer.renderToken(tokens, index, options)
  }
  const cache = new WeakMap()
  return function present(items) {
    const rows = []
    const seen = new Set()
    const scripts = new Map()
    for (const item of items) {
      if (item.kind === 'userMessage') { seen.clear(); scripts.clear() }
      if (item.kind === 'notice' && item.phase === 'save') continue
      const paths = (item.artifacts || []).map(path => localFile(path, false))
      let html = ''
      if (item.kind === 'agentMessage') {
        let result = cache.get(item)
        if (!result || result.text !== item.text) {
          const media = new Set()
          result = { text: item.text, html: markdown.render(item.text || '', { media }), media }
          cache.set(item, result)
        }
        html = result.html
        paths.push(...result.media)
      }
      const media = []
      const images = (item.content || []).filter(block => block.type === "image" && inlineImage.test(block.url))
      for (const name of paths) {
        if (!mediaFile.test(name) || seen.has(name)) continue
        seen.add(name)
        media.push(name)
      }
      if (!item.text && !item.toolName && !item.images?.length && !media.length &&
          !(item.kind === 'llm' && (item.preparationMs != null || item.firstByteMs != null || item.ttftMs > 0))) continue
      if (item.toolName) {
        const previous = rows.at(-1)
        // Older histories may lack a parent ID. Only join adjacent calls with a shared output.
        const parent = item.parentId ? scripts.get(item.parentId) :
          previous?.item.toolName === 'exec' && item.toolName === 'generate_image' &&
          paths.some(name => name && previous.media.includes(name)) ? previous : undefined
        if (parent) {
          parent.steps.push(item)
          parent.media.push(...media)
          parent.images.push(...images)
          if (item.toolName === 'exec') scripts.set(item.id, parent)
          continue
        }
      }
      const row = { item, html, media, images, sourceMessage: item.kind === 'userMessage' ? scanMessage(item.text) : undefined, steps: item.toolName ? [item] : [] }
      if (item.toolName === 'exec') scripts.set(item.id, row)
      rows.push(row)
    }
    return rows
  }
}
