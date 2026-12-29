import { describe, expect, it } from 'vitest'
import viteConfig from '../../vite.config'
import tauriConfig from '../../src-tauri/tauri.conf.json'

describe('Task 8 桌面构建配置审查回归', () => {
  it('Vite 不暴露宽泛 TAURI_ 变量，只保留公开构建所需的 TAURI_ENV_*', () => {
    const config = viteConfig as { envPrefix?: string[] }

    expect(config.envPrefix).toEqual(['VITE_', 'TAURI_ENV_'])
    expect(config.envPrefix).not.toContain('TAURI_')
  })

  it('生成签名更新产物，Windows quiet 更新且保留 NSIS currentUser 与公钥占位', () => {
    expect(tauriConfig.bundle.createUpdaterArtifacts).toBe(true)
    expect(tauriConfig.plugins.updater.windows.installMode).toBe('quiet')
    expect(tauriConfig.bundle.windows.nsis.installMode).toBe('currentUser')
    expect(tauriConfig.plugins.updater.pubkey).toBe('REPLACE_WITH_MINISIGN_PUBLIC_KEY')
  })
})
