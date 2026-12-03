import { definePDFJSModule, getDocumentProxy } from "unpdf";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";

export const archiveOptions = {};
let pdfEngine: Promise<void> | undefined;
export async function openPdf(data: Uint8Array) {
  // Use the Node reader with local CMaps. The serverless default cannot load
  // file:// CMap URLs and can misclassify selectable CJK text as a scan.
  pdfEngine ??= definePDFJSModule(() => import("pdfjs-dist/legacy/build/pdf.mjs"));
  await pdfEngine;
  const root = dirname(createRequire(import.meta.filename).resolve("pdfjs-dist/package.json"));
  const pdfOptions = { useSystemFonts: false, disableFontFace: true, stopAtErrors: true, isEvalSupported: false, useWasm: false, cMapUrl: join(root, "cmaps") + "/", cMapPacked: true, standardFontDataUrl: join(root, "standard_fonts") + "/", verbosity: 0 };
  return getDocumentProxy(new Uint8Array(data), pdfOptions);
}
