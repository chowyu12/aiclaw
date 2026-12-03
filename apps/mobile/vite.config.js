import { defineConfig } from 'vite'
import vue from '@vitejs/plugin-vue'
import { fileURLToPath } from 'node:url'
import { createRequire } from 'node:module'
import { dirname, join } from 'node:path'
import { cp } from 'node:fs/promises'

const resolve = createRequire(import.meta.url).resolve
export default defineConfig({
  plugins: [
    vue(),
    {
      name: 'bundle-pdf-character-maps',
      async writeBundle({ dir }) {
        await cp(
          join(dirname(resolve('pdfjs-dist/package.json')), 'cmaps'),
          join(dir, 'cmaps'),
          { recursive: true },
        )
      },
    },
  ],
  worker: { format: 'es' },
  resolve: {
    alias: [
      {
        find: './document-platform.js',
        replacement: fileURLToPath(
          new URL('./document-platform.js', import.meta.url),
        ),
      },
      { find: 'node:path', replacement: resolve('path-browserify') },
      { find: /^buffer$/, replacement: resolve('buffer/') },
    ],
  },
})
