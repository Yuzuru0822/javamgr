/// <reference types="vite/client" />

interface Window {
  /** Tauri 2 桌面运行时标记；浏览器和旧 preload 测试环境均不存在。 */
  __TAURI_INTERNALS__?: Record<string, unknown>
}
