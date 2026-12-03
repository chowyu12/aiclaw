import { getDocumentProxy } from 'unpdf'
import wasmURL from '7z-wasm/7zz.wasm?url'
export const archiveOptions = { locateFile: () => wasmURL }
export function openPdf(bytes) {
  return getDocumentProxy(bytes.slice(), {
    isEvalSupported: false,
    useSystemFonts: true,
    cMapUrl: new URL('/cmaps/', self.location.href).href,
    cMapPacked: true,
  })
}
