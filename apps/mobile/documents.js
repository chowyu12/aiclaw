import { t } from './locale.js'
// Original files are scoped to their owning conversation, including after restart.
let database
function openDatabase() {
  if (!database)
    database = new Promise((resolve, reject) => {
      const req = indexedDB.open('aiclaw-attachments', 1)
      req.onupgradeneeded = () =>
        req.result
          .createObjectStore('files', { keyPath: ['session', 'id'] })
          .createIndex('session', 'session')
      req.onsuccess = () => resolve(req.result)
      req.onerror = () => {
        database = undefined
        reject(req.error)
      }
    })
  return database
}
export async function bindDocuments(session, documents) {
  if (!documents.length) return
  const db = await openDatabase()
  await new Promise((resolve, reject) => {
    const tx = db.transaction('files', 'readwrite')
    tx.oncomplete = resolve
    tx.onabort = () => reject(tx.error)
    for (const { id, file, name } of documents)
      tx.objectStore('files').put({ session, id, file, name })
  })
}
export async function readAttachment({ sessionId, attachmentId, ...query }, { signal } = {}) {
  const db = await openDatabase()
  if (signal?.aborted) throw signal.reason
  const store = db.transaction('files').objectStore('files')
  const req = attachmentId
    ? store.get([sessionId, attachmentId])
    : store.index('session').openCursor(sessionId)
  if (!attachmentId) {
    const files = []
    const offset = query.offset || 0
    const limit = Math.min(query.limit || 50, 100)
    if (!Number.isInteger(offset) || offset < 0 || offset > 0xffffffff)
      throw Error(t('无效的附件分页位置'))
    let skipped = offset === 0
    await new Promise((resolve, reject) => {
      req.onsuccess = () => {
        if (signal?.aborted) return reject(signal.reason)
        const cursor = req.result
        if (!cursor) return resolve()
        if (!skipped) {
          skipped = true
          cursor.advance(offset)
          return
        }
        const { id, file, name } = cursor.value
        files.push({ id, name: name || file.name, size: file.size })
        if (files.length > limit) return resolve()
        cursor.continue()
      }
      req.onerror = () => reject(req.error)
    })
    const nextOffset = files.length > limit ? offset + limit : undefined
    return { text: JSON.stringify({attachments:files.slice(0, limit),nextOffset}) }
  }
  const entry = await new Promise((resolve, reject) => {
    req.onsuccess = () => resolve(req.result)
    req.onerror = () => reject(req.error)
  })
  if (signal?.aborted) throw signal.reason
  if (!entry) throw Error(t('此会话中找不到附件'))
  return new Promise((resolve, reject) => {
    const worker = new Worker(
      new URL('./document-worker.js', import.meta.url),
      { type: 'module' },
    )
    const finish = (result, error) => {
      clearTimeout(timer)
      signal?.removeEventListener('abort', abort)
      worker.terminate()
      error ? reject(Error(error)) : resolve({ text: JSON.stringify(result) })
    }
    const abort = () => finish(null, signal.reason)
    const timer = setTimeout(() => finish(null, t('文档解析超时')), 45000)
    signal?.addEventListener('abort', abort, { once:true })
    worker.onmessage = ({ data }) => {
      if (data.result || data.error) finish(data.result, data.error)
    }
    worker.onerror = (e) => finish(null, e.message || t('无法解析文档'))
    worker.postMessage({ file: entry.file, query })
  })
}

export async function sourcePage(session, id, number) {
  const db = await openDatabase()
  const entry = await new Promise((resolve, reject) => {
    const req = db.transaction('files').objectStore('files').get([session,id])
    req.onsuccess = () => resolve(req.result)
    req.onerror = () => reject(req.error)
  })
  if (!entry?.file || !/\.pdf$/i.test(entry.file.name)) throw Error(t('此会话中找不到附件'))
  const { withPDF, renderPage } = await import('./scan-pages.js')
  return withPDF(entry.file, pdf => renderPage(pdf, number))
}
