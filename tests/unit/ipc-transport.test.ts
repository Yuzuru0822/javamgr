// @vitest-environment happy-dom
import { beforeEach, afterEach, describe, expect, it, vi } from 'vitest'
import { ipc, ipcEvents } from '@renderer/api/ipc'
import type { StatusChangedEvent } from '@shared/types'

const tauri = vi.hoisted(() => ({
  invoke: vi.fn(),
  listen: vi.fn()
}))

vi.mock('@tauri-apps/api/core', () => ({ invoke: tauri.invoke }))
vi.mock('@tauri-apps/api/event', () => ({ listen: tauri.listen }))

type EventCallback = (event: { event: string; payload: unknown }) => void

class EventSourceMock {
  static instances: EventSourceMock[] = []
  onmessage: ((event: MessageEvent<string>) => void) | null = null
  readonly close = vi.fn()

  constructor(readonly url: string) {
    EventSourceMock.instances.push(this)
  }

  emit(channel: string, payload: unknown): void {
    this.onmessage?.({ data: JSON.stringify({ channel, payload }) } as MessageEvent<string>)
  }
}

const fetchMock = vi.fn()

function jsonResponse(payload: unknown, status = 200): Response {
  return {
    status,
    json: async () => payload
  } as Response
}

function enterTauri(): void {
  Object.assign(window, { __TAURI_INTERNALS__: {} })
}

beforeEach(() => {
  vi.clearAllMocks()
  delete window.api
  delete window.__TAURI_INTERNALS__
  Object.assign(globalThis, { fetch: fetchMock, EventSource: EventSourceMock })
  fetchMock.mockResolvedValue(jsonResponse({ ok: true, data: null }))
  tauri.listen.mockResolvedValue(vi.fn())
})

afterEach(() => {
  delete window.api
  delete window.__TAURI_INTERNALS__
})

describe('renderer IPC：Tauri 请求传输', () => {
  beforeEach(enterTauri)

  it('invoke_channel 只传一个与旧 window.api.invoke 对齐的 payload，空参数补 {}', async () => {
    tauri.invoke.mockResolvedValue({ ok: true, pid: 42 })

    await expect(ipc.projects.start('p1')).resolves.toEqual({ ok: true, pid: 42 })
    await ipc.settings.get()

    expect(tauri.invoke).toHaveBeenNthCalledWith(1, 'invoke_channel', {
      channel: 'projects:start',
      payload: { id: 'p1' }
    })
    expect(tauri.invoke).toHaveBeenNthCalledWith(2, 'invoke_channel', {
      channel: 'settings:get',
      payload: {}
    })
    expect(fetchMock).not.toHaveBeenCalled()
  })

  it('app.pickFile 使用原生 pick_file 命令和单个 options 参数', async () => {
    tauri.invoke.mockResolvedValue('D:\\demo.jar')
    const options = {
      title: '选择 JAR',
      filters: [{ name: 'JAR', extensions: ['jar'] }]
    }

    await expect(ipc.app.pickFile(options)).resolves.toBe('D:\\demo.jar')

    expect(tauri.invoke).toHaveBeenCalledWith('pick_file', { options })
    expect(tauri.invoke).not.toHaveBeenCalledWith('invoke_channel', {
      channel: 'app:pickFile',
      payload: options
    })
  })

  it('把 Tauri 直接拒绝的结构化对象还原为带 code/details 的 Error', async () => {
    tauri.invoke.mockRejectedValue({
      code: 'VALIDATION_ERROR',
      message: '项目配置无效',
      details: { field: 'jarPath' }
    })

    const rejection = ipc.projects.start('bad')
    await expect(rejection).rejects.toMatchObject({
      name: 'Error',
      code: 'VALIDATION_ERROR',
      message: '项目配置无效',
      details: { field: 'jarPath' }
    })
    await expect(rejection).rejects.toBeInstanceOf(Error)
  })

  it('仍兼容包装在 Error.message 中的结构化错误，非协议错误保持原对象', async () => {
    tauri.invoke.mockRejectedValueOnce(
      new Error('invoke failed: {"code":"NOT_FOUND","message":"项目不存在"}')
    )
    await expect(ipc.projects.stop('missing')).rejects.toMatchObject({
      code: 'NOT_FOUND',
      message: '项目不存在'
    })

    const original = new Error('network unavailable')
    tauri.invoke.mockRejectedValueOnce(original)
    await expect(ipc.projects.stop('p1')).rejects.toBe(original)
  })
})

describe('renderer IPC：Tauri 事件传输', () => {
  beforeEach(enterTauri)

  it('listen 保留原通道并解包 payload，返回值同步取消订阅', async () => {
    const unlisten = vi.fn()
    let callback: EventCallback | undefined
    tauri.listen.mockImplementation(async (_channel: string, cb: EventCallback) => {
      callback = cb
      return unlisten
    })
    const listener = vi.fn()

    const off = ipcEvents.statusChanged(listener)
    await vi.waitFor(() => expect(callback).toBeDefined())

    const payload: StatusChangedEvent = { projectId: 'p1', status: 'RUNNING', pid: 42 }
    callback!({ event: 'proc:statusChanged', payload })
    expect(listener).toHaveBeenCalledWith(payload)
    expect(tauri.listen).toHaveBeenCalledWith('proc:statusChanged', expect.any(Function))

    off()
    expect(unlisten).toHaveBeenCalledOnce()
  })

  it('订阅尚未完成时取消，会在 listen 返回后立即清理', async () => {
    let resolveListen!: (unlisten: () => void) => void
    const pending = new Promise<() => void>((resolve) => {
      resolveListen = resolve
    })
    tauri.listen.mockReturnValue(pending)
    const unlisten = vi.fn()

    const off = ipcEvents.logAppended(vi.fn())
    off()
    expect(unlisten).not.toHaveBeenCalled()

    resolveListen(unlisten)
    await vi.waitFor(() => expect(unlisten).toHaveBeenCalledOnce())
  })
})

describe('renderer IPC：浏览器 HTTP+SSE 保持兼容', () => {
  it.each([
    { details: { saved: true, updated: { id: 'p1', name: '已保存项目' } } },
    { details: [{ field: 'jarPath', message: '路径无效' }] },
    { details: null }
  ])('保留 HTTP 结构化错误详情：%j', async ({ details }) => {
    fetchMock.mockResolvedValueOnce(
      jsonResponse({ ok: false, code: 'INTERNAL', message: '配置已保存，但日志路由切换失败', details }, 500)
    )

    const rejection = ipc.projects.stop('p1')
    await expect(rejection).rejects.toMatchObject({
      code: 'INTERNAL',
      message: '配置已保存，但日志路由切换失败',
      details
    })
    await expect(rejection).rejects.toBeInstanceOf(Error)
  })

  it('无 Tauri/preload 时仍 POST 单对象 body，并还原 HTTP 结构化错误', async () => {
    fetchMock.mockResolvedValueOnce(jsonResponse({ ok: true, data: { ok: true, pid: 7 } }))
    await expect(ipc.projects.stop('p1')).resolves.toEqual({ ok: true, pid: 7 })
    expect(fetchMock).toHaveBeenCalledWith('/web/api/projects:stop', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ id: 'p1' })
    })
    expect(tauri.invoke).not.toHaveBeenCalled()

    fetchMock.mockResolvedValueOnce(
      jsonResponse({ ok: false, code: 'CONFLICT', message: '项目正在运行' }, 409)
    )
    await expect(ipc.projects.remove('p1', false)).rejects.toMatchObject({
      code: 'CONFLICT',
      message: '项目正在运行'
    })
  })

  it('无 Tauri/preload 时仍经单 SSE 流按 channel 分发', () => {
    const listener = vi.fn()
    const off = ipcEvents.statusChanged(listener)
    const source = EventSourceMock.instances.at(-1)!
    const payload: StatusChangedEvent = { projectId: 'p1', status: 'STOPPED' }

    expect(source.url).toBe('/web/events')
    source.emit('proc:statusChanged', payload)
    expect(listener).toHaveBeenCalledWith(payload)
    expect(tauri.listen).not.toHaveBeenCalled()

    off()
    source.emit('proc:statusChanged', payload)
    expect(listener).toHaveBeenCalledOnce()
  })
})

describe('renderer IPC：旧 preload 传输保持兼容', () => {
  it('仍优先使用 window.api，并保留 Error.message 中的 code/details', async () => {
    const details = { saved: true, updated: { id: 'p1', name: '已保存项目' } }
    const invoke = vi.fn()
      .mockResolvedValueOnce({ ok: true, pid: 7 })
      .mockRejectedValueOnce(new Error(`invoke failed: ${JSON.stringify({
        code: 'INTERNAL', message: '日志路由切换失败', details
      })}`))
    Object.assign(window, { api: { invoke } })
    enterTauri()

    await expect(ipc.projects.start('p1')).resolves.toEqual({ ok: true, pid: 7 })
    expect(invoke).toHaveBeenNthCalledWith(1, 'projects:start', { id: 'p1' })
    await expect(ipc.projects.stop('p1')).rejects.toMatchObject({
      code: 'INTERNAL', message: '日志路由切换失败', details
    })
    expect(tauri.invoke).not.toHaveBeenCalled()
    expect(fetchMock).not.toHaveBeenCalled()
  })
})
