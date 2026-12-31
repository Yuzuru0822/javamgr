// @vitest-environment happy-dom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { createPinia, setActivePinia } from 'pinia'
import { useProjectsStore } from '@renderer/stores/projects'
import type { Project, ProjectWithRuntime } from '@shared/types'

const fetchMock = vi.fn()

function jsonResponse(payload: unknown, status = 200): Response {
  return { status, json: async () => payload } as Response
}

function project(): ProjectWithRuntime {
  return {
    id: 'p1',
    name: '旧项目',
    jarPath: 'D:\\old.jar',
    jdkId: 'jdk-17',
    jvmArgs: [],
    programArgs: [],
    envVars: {},
    logFilePath: 'D:\\old.log',
    encodingOverride: 'gbk',
    mavenId: 'maven-1',
    buildCommand: 'clean package',
    buildDir: 'D:\\old',
    status: 'RUNNING',
    pid: 42,
    startTime: 1_000,
    uptimeMs: 2_000,
    note: '重识别'
  }
}

const updated: Project = {
  id: 'p1',
  name: '已保存项目',
  jarPath: 'D:\\updated.jar',
  jdkId: 'jdk-21',
  jvmArgs: ['-Xmx1g'],
  programArgs: ['--updated'],
  envVars: { MODE: 'updated' }
}

beforeEach(() => {
  delete window.api
  delete window.__TAURI_INTERNALS__
  setActivePinia(createPinia())
  fetchMock.mockReset()
  vi.stubGlobal('fetch', fetchMock)
})

afterEach(() => {
  vi.unstubAllGlobals()
})

describe('renderer/projects store：项目保存错误', () => {
  it('配置已落盘时保留服务器返回配置及运行态，仍向表单报告日志路由失败', async () => {
    const store = useProjectsStore()
    const other = { ...project(), id: 'p2', name: '其他项目' }
    store.projects = [project(), other]
    fetchMock.mockResolvedValueOnce(jsonResponse({
      ok: false,
      code: 'INTERNAL',
      message: '配置已保存，但日志路由切换失败',
      details: { saved: true, updated }
    }, 500))

    await expect(store.update({ ...updated, name: '用户输入项目' })).rejects.toMatchObject({
      code: 'INTERNAL',
      message: '配置已保存，但日志路由切换失败',
      details: { saved: true, updated }
    })

    expect(store.projects[0]).toEqual({
      ...updated,
      status: 'RUNNING',
      pid: 42,
      startTime: 1_000,
      uptimeMs: 2_000,
      exitCode: undefined,
      note: '重识别'
    })
    expect(store.projects[0]?.logFilePath).toBeUndefined()
    expect(store.projects[0]?.mavenId).toBeUndefined()
    expect(store.projects[1]).toEqual(other)
  })

  it.each([
    undefined,
    { saved: false, updated },
    { saved: true, updated: { ...updated, id: 'p2' } },
    { saved: true }
  ])('未确认当前项目已保存时保留旧配置：%j', async (details) => {
    const store = useProjectsStore()
    const original = project()
    store.projects = [original]
    fetchMock.mockResolvedValueOnce(jsonResponse({
      ok: false, code: 'VALIDATION_ERROR', message: '项目配置无效', details
    }, 400))

    await expect(store.update(updated)).rejects.toMatchObject({
      code: 'VALIDATION_ERROR', message: '项目配置无效'
    })
    expect(store.projects).toEqual([original])
  })

  it('正常保存后仍刷新服务器权威运行态', async () => {
    const store = useProjectsStore()
    store.projects = [project()]
    const refreshed: ProjectWithRuntime = { ...updated, status: 'STOPPED', exitCode: 0 }
    fetchMock
      .mockResolvedValueOnce(jsonResponse({ ok: true, data: updated }))
      .mockResolvedValueOnce(jsonResponse({ ok: true, data: [refreshed] }))

    await expect(store.update(updated)).resolves.toBeUndefined()

    expect(store.projects).toEqual([refreshed])
    expect(store.loaded).toBe(true)
  })
})
