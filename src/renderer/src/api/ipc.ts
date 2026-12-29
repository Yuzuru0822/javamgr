import { IPC_EVENTS, IPC_REQUESTS } from '@shared/ipc-channels'
import { decodeIpcErrorPayload } from '@shared/ipc-error'
import type { IpcErrorCode } from '@shared/ipc-error'
import type {
  BatchResult,
  BuildOutputEvent,
  BuildState,
  BuildStatusEvent,
  EventLoopMetrics,
  JarScanResult,
  Jdk,
  JdkValidation,
  LogAppendedEvent,
  LogCleanupResult,
  LogCleanupScope,
  LogStorageInfo,
  Maven,
  MavenValidation,
  McpInfo,
  OpResult,
  PortChangedEvent,
  Project,
  ProjectInput,
  ProjectWithRuntime,
  ReadHistoryParams,
  ReadHistoryResult,
  ScanProgressEvent,
  SearchParams,
  SearchResult,
  Settings,
  StatusChangedEvent,
  UpdaterStatus,
  WebInfo
} from '@shared/types'
import type { IpcEventChannel, IpcRequestChannel } from '@shared/ipc-channels'

/**
 * 类型化 IPC 封装：全部请求/事件经此文件，通道名与载荷类型来自 src/shared 单一来源。
 *
 * 桌面传输：Tauri 2 动态导入 core.invoke / event.listen；invoke_channel 接收
 * { channel, payload } 单对象参数，app.pickFile 使用独立原生 pick_file 命令。
 * 旧 preload 的 window.api 仅保留为既有组件测试兼容分支。
 * 浏览器面板：无桌面运行时则回退 HTTP+SSE——POST /web/api/<channel> 与
 * GET /web/events 单 SSE 流，和桌面共用同一组 dispatcher 与事件载荷。
 *
 * 错误协议：桌面直接拒绝的结构化对象与旧 Error.message 包装均在此统一还原为
 * 带 .code 的 Error，store/组件可按 code 分支提示。
 */

// ---------- 传输层（Tauri / 旧 preload 测试兼容 / 浏览器自动选择） ----------

/** 调用时动态判定，确保 Vitest 可在每个用例中独立注入桌面或浏览器环境。 */
function bridge(): NonNullable<typeof window.api> | undefined {
  return typeof window !== 'undefined' ? window.api : undefined
}

function isTauri(): boolean {
  return typeof window !== 'undefined' && window.__TAURI_INTERNALS__ !== undefined
}

async function invoke<T>(channel: IpcRequestChannel, ...args: unknown[]): Promise<T> {
  const b = bridge()
  try {
    if (b) return await b.invoke<T>(channel, ...args)
    if (isTauri()) {
      const { invoke: tauriInvoke } = await import('@tauri-apps/api/core')
      if (channel === IPC_REQUESTS.APP_PICK_FILE) {
        return await tauriInvoke<T>('pick_file', { options: args[0] ?? {} })
      }
      return await tauriInvoke<T>('invoke_channel', {
        channel,
        payload: args[0] ?? {}
      })
    }
  } catch (err) {
    throw normalizeIpcError(err)
  }
  return httpInvoke<T>(channel, args[0])
}

/** 浏览器传输：POST /web/api/<channel>（同源 fetch；结构化错误协议与 Electron 路径同形） */
async function httpInvoke<T>(channel: IpcRequestChannel, body: unknown): Promise<T> {
  const res = await fetch(`/web/api/${channel}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(body ?? {})
  })
  const payload = (await res.json().catch(() => null)) as
    | { ok: true; data: T }
    | { ok: false; code: string; message: string }
    | null
  if (payload === null) {
    throw new Error(`通道 ${channel} 响应非 JSON（HTTP ${res.status}）`)
  }
  if (!payload.ok) {
    const normalized = new Error(payload.message)
    Object.assign(normalized, { code: payload.code })
    throw normalized
  }
  return payload.data
}

/** 浏览器传输：单 SSE 流按 channel 分发（懒建立；Electron 路径直连 ipcRenderer） */
function webSubscribe<T>(channel: IpcEventChannel, listener: (payload: T) => void): () => void {
  const listeners = webEventListeners
  const set = listeners.get(channel) ?? new Set()
  set.add(listener as (payload: unknown) => void)
  listeners.set(channel, set)
  if (!webEventSource) {
    webEventSource = new EventSource('/web/events')
    webEventSource.onmessage = (event: MessageEvent<string>) => {
      try {
        const { channel: ch, payload } = JSON.parse(event.data) as {
          channel: string
          payload: unknown
        }
        for (const l of listeners.get(ch as IpcEventChannel) ?? []) l(payload)
      } catch {
        // 非 JSON 帧忽略（心跳注释不会进入 onmessage）
      }
    }
  }
  return () => {
    set.delete(listener as (payload: unknown) => void)
  }
}

const webEventListeners = new Map<IpcEventChannel, Set<(payload: unknown) => void>>()
let webEventSource: EventSource | null = null

/** Tauri listen 是异步 API；对外仍保持旧的同步取消订阅签名，并覆盖“先取消、后注册完成”竞态。 */
function tauriSubscribe<T>(channel: IpcEventChannel, listener: (payload: T) => void): () => void {
  let cancelled = false
  let unlisten: (() => void) | undefined

  void import('@tauri-apps/api/event')
    .then(({ listen }) =>
      listen<T>(channel, (event) => {
        if (!cancelled) listener(event.payload)
      })
    )
    .then((dispose) => {
      if (cancelled) dispose()
      else unlisten = dispose
    })
    .catch((err: unknown) => {
      console.error(`[ipc] 事件订阅失败：${channel}`, err)
    })

  return () => {
    if (cancelled) return
    cancelled = true
    unlisten?.()
  }
}

function subscribe<T>(channel: IpcEventChannel, listener: (payload: T) => void): () => void {
  const b = bridge()
  if (b) return b.on<T>(channel, listener)
  return isTauri() ? tauriSubscribe(channel, listener) : webSubscribe(channel, listener)
}

/** 从桌面 rejection 还原结构化错误；非协议错误原样抛出。 */
function normalizeIpcError(err: unknown): unknown {
  if (typeof err === 'object' && err !== null) {
    const candidate = err as { code?: unknown; message?: unknown; details?: unknown }
    if (typeof candidate.code === 'string' && typeof candidate.message === 'string') {
      const normalized = new Error(candidate.message)
      Object.assign(normalized, {
        code: candidate.code as IpcErrorCode,
        details: candidate.details
      })
      return normalized
    }
  }

  const message = err instanceof Error ? err.message : String(err)
  const structured = decodeIpcErrorPayload(message)
  if (!structured) return err
  const normalized = new Error(structured.message)
  Object.assign(normalized, { code: structured.code, details: structured.details })
  return normalized
}

export type { IpcErrorCode }

export const ipc = {
  projects: {
    list: (): Promise<ProjectWithRuntime[]> => invoke<ProjectWithRuntime[]>(IPC_REQUESTS.PROJECTS_LIST),
    create: (input: ProjectInput): Promise<Project> =>
      invoke<Project>(IPC_REQUESTS.PROJECTS_CREATE, input),
    /** 扫描导入：递归收集目录下 *.jar（alreadyManaged 按当前纳管标注） */
    scanJars: (rootDir: string): Promise<JarScanResult> =>
      invoke<JarScanResult>(IPC_REQUESTS.PROJECTS_SCAN_JARS, { rootDir }),
    update: (input: ProjectInput & { id: string }): Promise<Project> =>
      invoke<Project>(IPC_REQUESTS.PROJECTS_UPDATE, input),
    remove: (id: string, confirm: boolean): Promise<void> =>
      invoke<void>(IPC_REQUESTS.PROJECTS_DELETE, { id, confirm }),
    start: (id: string): Promise<OpResult> => invoke<OpResult>(IPC_REQUESTS.PROJECTS_START, { id }),
    stop: (id: string): Promise<OpResult> => invoke<OpResult>(IPC_REQUESTS.PROJECTS_STOP, { id }),
    restart: (id: string): Promise<OpResult> =>
      invoke<OpResult>(IPC_REQUESTS.PROJECTS_RESTART, { id }),
    startAll: (): Promise<BatchResult> => invoke<BatchResult>(IPC_REQUESTS.PROJECTS_START_ALL),
    stopAll: (): Promise<BatchResult> => invoke<BatchResult>(IPC_REQUESTS.PROJECTS_STOP_ALL)
  },
  jdk: {
    scan: (): Promise<Jdk[]> => invoke<Jdk[]>(IPC_REQUESTS.JDK_SCAN),
    list: (): Promise<Jdk[]> => invoke<Jdk[]>(IPC_REQUESTS.JDK_LIST),
    /** 即时校验（不入库）：对话框输入路径后反馈版本/发行方或失败原因；add/update 落库时服务端复检 */
    validate: (homePath: string): Promise<JdkValidation> =>
      invoke<JdkValidation>(IPC_REQUESTS.JDK_VALIDATE, { homePath }),
    /** 手动添加：版本/发行方由主进程校验路径后派生；name 可选覆盖展示名 */
    add: (homePath: string, name?: string): Promise<Jdk[]> =>
      invoke<Jdk[]>(IPC_REQUESTS.JDK_ADD, { homePath, ...(name !== undefined ? { name } : {}) }),
    /** 编辑：路径变更时主进程重新校验派生；保留原 id */
    update: (id: string, homePath: string, name?: string): Promise<Jdk[]> =>
      invoke<Jdk[]>(IPC_REQUESTS.JDK_UPDATE, {
        id,
        homePath,
        ...(name !== undefined ? { name } : {})
      }),
    remove: (id: string): Promise<Jdk[]> => invoke<Jdk[]>(IPC_REQUESTS.JDK_REMOVE, { id })
  },
  maven: {
    /** 环境探测（M2_HOME/MAVEN_HOME/PATH）：合并保留手动条目（含自定义 settings/仓库） */
    scan: (): Promise<Maven[]> => invoke<Maven[]>(IPC_REQUESTS.MAVEN_SCAN),
    list: (): Promise<Maven[]> => invoke<Maven[]>(IPC_REQUESTS.MAVEN_LIST),
    /** 即时校验（不入库）：对话框输入路径后反馈版本/settings 解析建议或失败原因 */
    validate: (homePath: string): Promise<MavenValidation> =>
      invoke<MavenValidation>(IPC_REQUESTS.MAVEN_VALIDATE, { homePath }),
    /** 手动添加：版本/名称由主进程校验路径后派生；settings/localRepo 可选 */
    add: (params: {
      homePath: string
      name?: string
      settingsPath?: string
      localRepoPath?: string
    }): Promise<Maven[]> => invoke<Maven[]>(IPC_REQUESTS.MAVEN_ADD, params),
    /** 编辑：路径变更时主进程重新校验派生；settings/localRepo 传 null 显式清除、缺省沿用 */
    update: (params: {
      id: string
      homePath: string
      name?: string
      settingsPath?: string | null
      localRepoPath?: string | null
    }): Promise<Maven[]> => invoke<Maven[]>(IPC_REQUESTS.MAVEN_UPDATE, params),
    remove: (id: string): Promise<Maven[]> => invoke<Maven[]>(IPC_REQUESTS.MAVEN_REMOVE, { id })
  },
  build: {
    /** 启动构建（命令由项目构建配置 + Maven 条目 + 绑定 JDK 派生）；输出经 buildOutput 事件流式推送 */
    run: (projectId: string): Promise<BuildState> =>
      invoke<BuildState>(IPC_REQUESTS.BUILD_RUN, { projectId }),
    /** 取消进行中的构建（杀 mvn 进程树；非进行中时幂等静默） */
    stop: (projectId: string): Promise<void> => invoke<void>(IPC_REQUESTS.BUILD_STOP, { projectId }),
    /** 最近一次构建快照（含输出缓冲；重开对话框恢复用）；从未构建过返回 null */
    getState: (projectId: string): Promise<BuildState | null> =>
      invoke<BuildState | null>(IPC_REQUESTS.BUILD_GET_STATE, { projectId })
  },
  logs: {
    readHistory: (params: ReadHistoryParams): Promise<ReadHistoryResult> =>
      invoke<ReadHistoryResult>(IPC_REQUESTS.LOGS_READ_HISTORY, params),
    search: (params: SearchParams): Promise<SearchResult> =>
      invoke<SearchResult>(IPC_REQUESTS.LOGS_SEARCH, params),
    getStorageInfo: (): Promise<LogStorageInfo> =>
      invoke<LogStorageInfo>(IPC_REQUESTS.LOGS_GET_STORAGE_INFO),
    cleanup: (scope?: LogCleanupScope): Promise<LogCleanupResult> =>
      invoke<LogCleanupResult>(IPC_REQUESTS.LOGS_CLEANUP, {
        ...(scope !== undefined ? { scope } : {})
      })
  },
  settings: {
    get: (): Promise<Settings> => invoke<Settings>(IPC_REQUESTS.SETTINGS_GET),
    /** 局部合并：只传要改的键，主进程合并默认值与现值后返回完整 Settings */
    set: (patch: Partial<Settings>): Promise<Settings> =>
      invoke<Settings>(IPC_REQUESTS.SETTINGS_SET, patch)
  },
  app: {
    getMcpInfo: (): Promise<McpInfo> => invoke<McpInfo>(IPC_REQUESTS.APP_GET_MCP_INFO),
    /** 应用版本号（项目面板页头展示；开发期取 package.json，打包后取安装包版本） */
    getVersion: (): Promise<string> => invoke<string>(IPC_REQUESTS.APP_GET_VERSION),
    /** N-6：主进程事件循环延迟指标（设置页运行状况区块） */
    getEventLoopMetrics: (): Promise<EventLoopMetrics> =>
      invoke<EventLoopMetrics>(IPC_REQUESTS.APP_GET_EVENT_LOOP_METRICS),
    /** 主进程文件/目录选择对话框；取消返回 null（directory=true 选目录，扫描导入用） */
    pickFile: (params?: {
      title?: string
      directory?: boolean
      filters?: Array<{ name: string; extensions: string[] }>
    }): Promise<string | null> => invoke<string | null>(IPC_REQUESTS.APP_PICK_FILE, params ?? {}),
    /** v0.4.0 自动更新：触发检查（后续状态经 updaterStatus 事件推送） */
    checkUpdate: (): Promise<UpdaterStatus> => invoke<UpdaterStatus>(IPC_REQUESTS.UPDATER_CHECK),
    /** 下载完成后立即重启静默安装（主进程随即退出） */
    installUpdateNow: (): Promise<void> => invoke<void>(IPC_REQUESTS.UPDATER_INSTALL_NOW),
    /** 当前更新状态快照（重开设置页恢复下载进度等） */
    getUpdaterState: (): Promise<UpdaterStatus> =>
      invoke<UpdaterStatus>(IPC_REQUESTS.UPDATER_GET_STATE),
    /** v0.5.0 浏览器面板访问信息 */
    getWebInfo: (): Promise<WebInfo> => invoke<WebInfo>(IPC_REQUESTS.WEB_GET_INFO)
  }
} as const

/** 事件订阅：均返回取消订阅函数（组件 onUnmounted 时调用） */
export const ipcEvents = {
  statusChanged: (listener: (payload: StatusChangedEvent) => void): (() => void) =>
    subscribe(IPC_EVENTS.PROC_STATUS_CHANGED, listener),
  logAppended: (listener: (payload: LogAppendedEvent) => void): (() => void) =>
    subscribe(IPC_EVENTS.LOG_APPENDED, listener),
  scanProgress: (listener: (payload: ScanProgressEvent) => void): (() => void) =>
    subscribe(IPC_EVENTS.JDK_SCAN_PROGRESS, listener),
  portChanged: (listener: (payload: PortChangedEvent) => void): (() => void) =>
    subscribe(IPC_EVENTS.MCP_PORT_CHANGED, listener),
  updaterStatus: (listener: (payload: UpdaterStatus) => void): (() => void) =>
    subscribe(IPC_EVENTS.UPDATER_STATUS, listener),
  buildOutput: (listener: (payload: BuildOutputEvent) => void): (() => void) =>
    subscribe(IPC_EVENTS.BUILD_OUTPUT, listener),
  buildStatusChanged: (listener: (payload: BuildStatusEvent) => void): (() => void) =>
    subscribe(IPC_EVENTS.BUILD_STATUS_CHANGED, listener)
} as const
