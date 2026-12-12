// Text edits never rewrite the photos and file blobs belonging to a draft.
let opening
function database() {
  if (!opening) opening = new Promise((resolve, reject) => {
    const request = indexedDB.open('aiclaw-mobile-drafts', 1)
    request.onupgradeneeded = () => {
      for (const name of ['text', 'assets', 'imports']) request.result.createObjectStore(name)
    }
    request.onsuccess = () => resolve(request.result)
    request.onerror = () => { opening = null; reject(request.error) }
  })
  return opening
}
async function transaction(stores, mode, run) {
  const db = await database()
  return new Promise((resolve, reject) => {
    const tx = db.transaction(stores, mode)
    const result = run(tx)
    tx.oncomplete = () => resolve(result?.())
    tx.onabort = () => reject(tx.error || Error('Draft transaction aborted'))
  })
}
export function loadDraft(key) {
  return transaction(['text','assets'], 'readonly', tx => {
    const text = tx.objectStore('text').get(key)
    const assets = tx.objectStore('assets').get(key)
    return () => ({text:text.result || '', photos:[], attachments:[], ...assets.result})
  })
}
export function writeDraftPart(key, part, value) {
  return transaction([part], 'readwrite', tx => {
    const store = tx.objectStore(part)
    if (value) store.put(value, key)
    else store.delete(key)
  })
}
export function appendDraftText(key, text) {
  return transaction(['text'], 'readwrite', tx => {
    const store = tx.objectStore('text')
    const request = store.get(key)
    request.onsuccess = () => {
      const joined = [(request.result || '').trimEnd(), text].filter(Boolean).join('\n')
      store.put(joined, key)
    }
  })
}
export function replaceDraft(key, draft, {previous, shareId} = {}) {
  return transaction(['text','assets','imports'], 'readwrite', tx => {
    for (const [part, value] of [['text', draft?.text], ['assets', draft && {photos:draft.photos, attachments:draft.attachments}]]) {
      const store = tx.objectStore(part)
      if (previous !== undefined && previous !== key) store.delete(previous)
      if (value) store.put(value, key)
      else store.delete(key)
    }
    if (shareId) tx.objectStore('imports').put(true, shareId)
  })
}
export function alreadyImported(id) {
  return transaction(['imports'], 'readonly', tx => {
    const request = tx.objectStore('imports').get(id)
    return () => !!request.result
  })
}
export function forgetImport(id) {
  return transaction(['imports'], 'readwrite', tx => { tx.objectStore('imports').delete(id) })
}
