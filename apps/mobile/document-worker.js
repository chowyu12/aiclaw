import { Buffer } from 'buffer'
globalThis.Buffer = Buffer
self.onmessage = async ({ data }) => {
  if (!data?.file) return
  try {
    const { parseDocumentAttachment } = await import(
      '../desktop/src/main/document-parser.ts'
    )
    const bytes = new Uint8Array(await data.file.arrayBuffer())
    self.postMessage({
      result: await parseDocumentAttachment(data.file.name, bytes, data.query),
    })
  } catch (error) {
    self.postMessage({ error: String(error.message || error) })
  }
}
