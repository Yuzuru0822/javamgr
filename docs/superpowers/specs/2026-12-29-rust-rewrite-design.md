# JavaMgr Rust 重写设计

日期：2026-12-29  
目标分支：`refactor`  
基线：`main` / v0.8.1 (`aed636c`)

## 1. 目标与假设

将 Electron/Node 主进程、preload、业务服务、MCP、WebHost 和 Windows 系统操作重写为 Rust；桌面壳改为 Tauri 2。现有 Vue 3 界面、Pinia 状态和浏览器面板保持可用，前端仅替换桌面传输适配器及构建配置。

兼容目标：

- 保留 39 个逻辑 IPC 通道、7 个事件通道及 camelCase JSON 数据形状。
- 保留 16 个 MCP 工具、工具默认值、文本 JSON 返回、项目名解析和 `serverInfo.name = "javamgr"`。
- 保留 `%APPDATA%/javamgr` 下的配置、运行记录、日志及 `mcp.port` 布局，兼容已有数据。
- 保留项目级操作串行化、启动幂等、原子重启、进程树停止、PID 重识别、退出 keep/stopAll 语义。
- 保留 stdout/file 双日志路由、编码识别、轮转、保留清理、历史读取和上下文搜索。
- 保留 loopback-only MCP 与 Web、Web 的 HTTP API + SSE、固定端口不静默漂移。
- 保留 JDK/Maven/JAR 扫描、Maven 构建、托盘、关闭到托盘及原生文件选择。

自动更新改用 Tauri 签名更新清单和安装包，不承诺兼容 Electron `latest.yml` / `.blockmap` 差量协议。设置页的 Node 事件循环指标改为 Rust 应用运行指标，字段保持不变，后端明确其新含义。

## 2. 方案比较

### 方案 A：Tauri 2 + Rust 核心 + 保留 Vue（采用）

优点：移除 Node/Electron 主进程；业务与系统能力均由 Rust 执行；现有界面和前端测试可复用；同一 Rust 服务可同时承载桌面 IPC、Web 和 MCP。代价是界面仍使用 Web 技术，需要适配 Tauri 事件、更新器及打包。

### 方案 B：原生 Rust GUI（如 egui）全量重写

优点：技术栈最纯粹。代价：所有复杂视图、虚拟日志列表、浏览器面板和组件测试都需重建，重写风险与工期显著高于业务收益，不采用。

### 方案 C：Electron 外壳 + Rust sidecar

优点：桌面适配较少。代价：仍保留 Node/Electron 运行时和跨进程状态同步，不符合“用 Rust 重写”的主要目的，不采用。

## 3. 架构

```text
Vue / Pinia
  ├─ Tauri invoke + events ─────────────┐
  └─ Browser HTTP API + SSE ────────────┤
                                       ▼
                            Rust command dispatcher
                                       │
MCP Streamable HTTP / stdio ───────────┤
                                       ▼
                               Arc<AppState>
       ┌───────────────┬───────────────┼────────────────┐
       ▼               ▼               ▼                ▼
 ProjectService   ProcessManager    LogManager       BuildRunner
       │               │               │                │
 ConfigStore      Windows process   LogStore/Tailer   Maven scanner
 JDK/Maven/JAR     registry/poller   decoder/search    process output
 scanners
```

Rust crate 位于 `src-tauri/`，按 `contracts`、`config`、`scanner`、`process`、`log`、`build`、`services`、`mcp`、`web`、`commands` 和桌面装配模块划分。核心模块不依赖 Tauri；Tauri 只作为桌面适配器。

### 核心边界

- `contracts`：Serde DTO、错误码、运行时状态、配置和协议类型；可选字段默认省略，显式三态更新使用专门补丁类型。
- `config`：旧目录接管、四份 JSON 原子持久化、损坏备份、默认值合并及引用保护。
- `process`：每项目异步队列、run 身份、子进程监督、运行记录、保守探活与 Windows 树终止。不得用一个全局锁跨 await 串行化所有项目。
- `log`：独立编码状态机、stdout/stderr 消费、文件 tail、事务式轮转、保留清理和搜索。process 只通过抽象日志接口连接，避免循环依赖。
- `services`：项目更新/删除等 GUI 与 MCP 共享编排，避免两套业务规则漂移。
- `commands`：逻辑 channel 到服务的单一分发；桌面与 Web 复用同一实现。
- `mcp`：stateless Streamable HTTP、16 工具、端口契约和 stdio 到 HTTP 桥接。
- `web`：静态 Vue 文件、`POST /web/api/<channel>`、`GET /web/events`，保留 Host/Origin、防穿越和请求大小限制。
- 桌面装配：单实例、窗口、托盘、关闭到托盘、退出清理、文件对话框和更新器。

## 4. 数据流与并发

`AppState` 是 GUI、Web、MCP 的唯一权威状态源。配置写操作串行化；同一项目的 start/stop/restart 严格串行，不同项目可并行。每次启动生成 run id，迟到的退出、日志和定时器事件必须核对 run 身份。

事件通过 Tokio broadcast 总线同时投递给 Tauri 和 SSE。协议保持无历史重放；慢消费者不阻塞进程和日志核心。日志实时推送与磁盘写入解耦，关闭时按生产者 flush、批量 flush、writer drain/close 顺序收尾。

`--mcp-stdio` 必须在 GUI 和单实例初始化前分流。stdout 只承载 MCP 协议，诊断写 stderr。

## 5. 错误处理

统一 `AppError { code, message, details? }`，错误码保持 `VALIDATION_ERROR`、`NOT_FOUND`、`CONFLICT`、`NOT_IMPLEMENTED`、`INTERNAL`。Tauri 传输保留结构化错误，Web 保持既有 HTTP 状态映射。MCP 域错误以 `isError` 和文本 JSON 返回，协议错误仍走 JSON-RPC。

文件写入采用临时文件与替换，Windows 共享冲突按既有策略重试。进程查询区分 alive/dead/unknown，权限不足和查询超时不得误判为死亡。清理和退出逐阶段记录错误并继续，不静默吞掉持久化失败。

## 6. 测试与验收

- Rust 单元测试覆盖配置、扫描、编码、日志格式/搜索/轮转/保留、项目解析、进程状态机及 Windows 命令适配。
- Rust 集成测试覆盖统一 dispatcher、MCP initialize/tools/list/tools/call、Web API/SSE 和真实进程；真实 JDK 通过 `JAVAMGR_TEST_JDK_HOME` 注入，不再硬编码。
- 保留并运行现有 Vitest 前端测试，新增 Tauri 传输适配测试。
- 执行 `cargo fmt --check`、`cargo clippy -- -D warnings`、`cargo test`、`npm run typecheck`、`npm run test:unit`、`npm run build`。
- Windows 可用环境下运行打包/启动冒烟：窗口、7790 Web、7777 MCP、stdio 握手、Java 启停和退出策略。

完成标准：发布分支中不再以 Electron/Node 执行主进程业务；Rust 应用可构建，自动化测试通过，上述兼容目标均有实现或明确的平台条件限制。任何无法验证的真实环境行为必须在最终交付中如实列出，不以静态代码代替验证结论。
