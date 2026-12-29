import { resolve } from 'node:path'
import vue from '@vitejs/plugin-vue'
import { defineConfig } from 'vite'

/** 仅构建 Vue 渲染层；Tauri 负责桌面入口，WebHost 复用同一份 out/renderer。 */
export default defineConfig({
  root: resolve(__dirname, 'src/renderer'),
  plugins: [vue()],
  resolve: {
    alias: {
      '@renderer': resolve(__dirname, 'src/renderer/src'),
      '@shared': resolve(__dirname, 'src/shared')
    }
  },
  clearScreen: false,
  // TAURI_SIGNING_PRIVATE_KEY 等敏感变量不得进入 renderer；TAURI_ENV_* 仅为公开构建元数据。
  envPrefix: ['VITE_', 'TAURI_ENV_'],
  server: {
    host: '127.0.0.1',
    port: 1420,
    strictPort: true,
    watch: {
      ignored: ['**/src-tauri/**']
    }
  },
  build: {
    target: 'es2022',
    outDir: resolve(__dirname, 'out/renderer'),
    emptyOutDir: true
  }
})
