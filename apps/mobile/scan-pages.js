import { t, translate } from './locale.js'

export function pageNumbers(value, limit) {
  if (!value?.trim()) return []
  const pages = new Set()
  for (const token of value.trim().split(/[,，\s]+/)) {
    const match = /^(\d+)(?:[-–](\d+))?$/.exec(token)
    const first = Number(match?.[1]), last = Number(match?.[2] ?? first)
    if (!match || first < 1 || last < first || last > limit || last - first >= 4)
      throw Error(t('请选择有效页码，每次最多 4 页'))
    for (let n = first; n <= last; n++) pages.add(n)
  }
  if (pages.size > 4) throw Error(t('请选择有效页码，每次最多 4 页'))
  return [...pages]
}
export async function withPDF(file, use) {
  const { getDocument, GlobalWorkerOptions } = await import('pdfjs-dist/build/pdf.mjs')
  const { default: worker } = await import('pdfjs-dist/build/pdf.worker.min.mjs?url')
  GlobalWorkerOptions.workerSrc = worker
  const loading = getDocument({data: new Uint8Array(await file.arrayBuffer()), isEvalSupported:false,
    cMapUrl:new URL('/cmaps/', location.href).href, cMapPacked:true, useSystemFonts:true,
    wasmUrl:new URL('/wasm/',location.href).href, standardFontDataUrl:new URL('/standard_fonts/',location.href).href})
  try { return await use(await loading.promise) } finally { await loading.destroy() }
}
export async function renderPage(pdf, number) {
  const page = await pdf.getPage(number)
  const natural = page.getViewport({scale:1})
  const viewport = page.getViewport({scale:1600 / Math.max(natural.width, natural.height)})
  const canvas = document.createElement('canvas')
  canvas.width = Math.ceil(viewport.width); canvas.height = Math.ceil(viewport.height)
  try {
    await page.render({canvas, viewport}).promise
    return canvas.toDataURL('image/png').split(',')[1]
  } finally { page.cleanup(); canvas.width = canvas.height = 0 }
}
export function checkImages(images) {
  const sizes = images.map(image => Math.floor(image.replace(/=+$/, '').length * 3 / 4))
  if (sizes.length > 4 || sizes.some(n => n > 4 * 1024 * 1024) || sizes.reduce((a,b) => a+b,0) > 8 * 1024 * 1024)
    throw Error(t('所选页面超过图片限制，请减少页数或缩小图片'))
}
export function sourceLink(id, page) { return '#scan-' + id + '-' + page }
export const scanLink = /^#scan-([a-f0-9]{32})-([1-9]\d{0,5})$/

const guidance = '图片按以下顺序排列。请用 Markdown 链接引用依据的原页，例如 [第 2 页](对应的页链接)。'
export function scanPrompt(labels) { return [t(guidance), ...labels].join('\n') }

// Recover the same source buttons from saved turns, including after switching language.
export function scanMessage(text = '') {
  for (const language of ['zh-CN','en']) {
    const marker = translate(language, guidance) + '\n'
    const at = text.lastIndexOf(marker)
    if (at < 0 || (at > 0 && text[at-1] !== '\n')) continue
    const links = text.slice(at + marker.length).split('\n').map(line => {
      const end = line.lastIndexOf(' ')
      return {label:line.slice(0,end), link:line.slice(end+1)}
    })
    if (links.length <= 4 && links.every(item => item.label && scanLink.test(item.link)))
      return {text:text.slice(0,at).trimEnd(), links}
  }
  return {text,links:[]}
}
