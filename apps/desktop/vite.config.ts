import { defineConfig } from "vite";
import vue from "@vitejs/plugin-vue";
import { resolve } from "node:path";

export default defineConfig(({ mode }) => ({
  plugins: [vue()],
  // Electron 用 file:// 加载构建产物，必须相对路径。
  base: "./",
  server: {
    watch: { ignored: ["**/src-tauri/**"] },
  },
  build: {
    outDir: mode === "tauri" ? "dist/renderer-tauri" : "dist/renderer",
    emptyOutDir: true,
    rollupOptions: mode === "tauri" ? {
      input: [
        resolve(import.meta.dirname, "index.html"),
        resolve(import.meta.dirname, "tauri-computer-overlay.html"),
      ],
    } : undefined,
  },
  resolve: {
    alias: {
      "@shared": resolve(import.meta.dirname, "src/shared"),
    },
  },
}));
