import { existsSync, readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { describe, expect, it } from 'vitest'
import viteConfig from '../../vite.config'
import tauriConfig from '../../src-tauri/tauri.conf.json'

describe('Task 8 桌面构建配置审查回归', () => {
  it('Vite 不暴露宽泛 TAURI_ 变量，只保留公开构建所需的 TAURI_ENV_*', () => {
    const config = viteConfig as { envPrefix?: string[] }

    expect(config.envPrefix).toEqual(['VITE_', 'TAURI_ENV_'])
    expect(config.envPrefix).not.toContain('TAURI_')
  })

  it('生成签名更新产物，Windows quiet 更新且配置真实 minisign 公钥', () => {
    expect(tauriConfig.bundle.createUpdaterArtifacts).toBe(true)
    expect(tauriConfig.plugins.updater.windows.installMode).toBe('quiet')
    expect(tauriConfig.bundle.windows.nsis.installMode).toBe('currentUser')
    const pubkey = tauriConfig.plugins.updater.pubkey
    expect(pubkey).not.toBe('REPLACE_WITH_MINISIGN_PUBLIC_KEY')
    expect(Buffer.from(pubkey, 'base64').toString('utf8')).toContain('minisign public key')
  })

  it('打包配置引用实际存在的 Windows 图标资源', () => {
    expect(tauriConfig.bundle.icon).toEqual(['icons/icon.ico', 'icons/icon.png'])
    expect(existsSync('src-tauri/icons/icon.ico')).toBe(true)
    expect(existsSync('src-tauri/icons/icon.png')).toBe(true)
  })

  it('把整份 renderer 按 out/renderer 目录映射进打包资源供 WebHost 使用', () => {
    expect(tauriConfig.bundle.resources).toEqual({ '../out/renderer': 'out/renderer' })
  })

  it('生产 setup 注册 updater/native/reloader，invoke_channel 不再截获 updater', () => {
    const source = readFileSync(resolve('src-tauri/src/desktop.rs'), 'utf8')

    expect(source).toContain('state.set_updater(')
    expect(source).toContain('state.set_native_host(')
    expect(source).toContain('state.set_host_reloader(')
    expect(source).not.toMatch(/"updater:(?:check|installNow|getState)"\s*=>/)
  })

  it('导出 AppState 的 McpBackend/WebBackend 组合适配', () => {
    const adapterPath = resolve('src-tauri/src/host_adapters.rs')
    expect(existsSync(adapterPath)).toBe(true)
    if (!existsSync(adapterPath)) return

    const adapters = readFileSync(adapterPath, 'utf8')
    const lib = readFileSync(resolve('src-tauri/src/lib.rs'), 'utf8')
    expect(lib).toContain('pub mod host_adapters;')
    expect(adapters).toContain('impl McpBackend for AppState')
    expect(adapters).toContain('impl WebBackend for AppState')
  })

  it('开发和打包分别解析 Web 根，并显式传入 WebHost.with_root', () => {
    const source = readFileSync(resolve('src-tauri/src/desktop.rs'), 'utf8')

    expect(source).toContain('std::env::current_dir()')
    expect(source).toContain('.resource_dir()')
    expect(source).toContain('.with_root(')
  })

  it('debug 启动前构建 WebHost 所需的 out/renderer', () => {
    expect(tauriConfig.build.beforeDevCommand).toBe('npm run build && npm run dev')
  })
})
