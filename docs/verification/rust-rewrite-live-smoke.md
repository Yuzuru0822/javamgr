# Rust 重写真 Java / MCP / Web 联合冒烟

## 状态与前置条件

新增入口为 `src-tauri/tests/live_java_smoke.rs` 中的 `real_java_mcp_web_smoke`。这是 Windows 专用、默认 `#[ignore]` 的真实进程测试。普通 `cargo test` 不会执行它；非 Windows 平台不会编译该测试入口。

本次交付只编写测试，并做静态检查与 Java fixture 的 `javac` / `jar` 编译打包确认。**尚未执行 Rust 编译或联合冒烟，不能据此判定 Rust 重写已通过运行验收。** 需先集成真实进程 stdout/stderr 到 AppState 日志链的修复，再按下面命令运行并保存实际输出。

运行环境：

- Windows 10/11，可用的 Rust MSVC、Windows SDK 和项目所需的 Tauri 构建依赖；PowerShell/CIM 进程树枚举正常。
- 一个明确指定的完整 JDK 11+，同时包含 `bin/java.exe`、`bin/javac.exe`、`bin/jar.exe`。测试使用这个 JDK 编译和启动 fixture，不扫描或回退到系统 JDK。
- 当前源码构建的 Vite renderer 目录，内含 `index.html` 及它引用的 `/assets/*.js`、`/assets/*.css`。本测试只读取该目录，不生成假页面。
- 至少两个空闲的本机动态高位 TCP 端口（49152–65535）。测试只监听 `127.0.0.1`，不连接既有 JavaMgr 实例。

## 运行命令

在需要验收的工作树根目录中运行以下 PowerShell 命令。将 JDK 示例路径替换为现场实际路径。前端构建和 Rust 测试应使用同一待验收源码版本。

```powershell
npm ci
npm run build

$env:JAVAMGR_TEST_JDK_HOME = 'D:\java17\jdk-17.0.12'
$env:JAVAMGR_TEST_WEB_ROOT = (Resolve-Path -LiteralPath '.\out\renderer').Path
$env:JAVAMGR_TEST_CHILD = '1'

cargo test --manifest-path src-tauri/Cargo.toml --test live_java_smoke real_java_mcp_web_smoke -- --ignored --exact --nocapture --test-threads=1
```

`JAVAMGR_TEST_JDK_HOME` 和 `JAVAMGR_TEST_WEB_ROOT` 必须同时显式注入为已存在的绝对目录；缺少任一个都直接失败，不会静默跳过。`JAVAMGR_TEST_CHILD=1` 额外启动一个有界子 JVM，验证 restart/stop 的树终止；不设置或设为 `0` 时只测试主 JVM，不应把该次结果写为“子进程树终止通过”。其他取值会失败。

命令应仅执行一个 ignored 用例。验收记录应保留 commit、Windows/JDK/Rust 版本、两个注入路径、是否启用子 JVM、完整测试输出和退出码。如果编译失败，记录为编译失败；如果输出只有 ignored 或在非 Windows 平台没有运行用例，不能记为联合冒烟通过。

## 验证内容

| 验证对象 | 真实执行的断言 |
| --- | --- |
| 配置隔离 | 使用 `tempfile::TempDir` 创建全部项目配置、JDK 配置、settings、runs、日志、Java 源码、classes、JAR；仅调用 `AppState::init_with_paths`，不读取 `%APPDATA%` 的实际 JavaMgr 配置 |
| Java 启动 | 由 AppState 的真实 RunSpawner 启动临时 JAR；EventBus 收到对应 PID 的 `RUNNING`；MCP 与 Web 查询同一 AppState 的项目 ID、状态和 PID |
| 双流与编码 | fixture 的 stdout/stderr 在独立线程中显式输出 UTF-8 中文；项目使用默认编码识别；EventBus 和 Web SSE 都必须收到两个流的准确中文与 PID 标记 |
| 工作目录 | fixture 输出真实 `System.getProperty("user.dir")`，规范化后必须等于 JAR 父目录；临时 JAR 路径同时含空格和中文 |
| 持久化与检索 | 两个流的中文标记都必须出现在当前 run 的 UTF-8 磁盘日志、`logs:readHistory` 和 `logs:search` 结果中 |
| 重启隔离 | restart 获得不同 PID 和 runId，旧主 JVM 已死；新 run 的日志、history 不含旧 PID，新 run 运行后旧 run 文件保持不变 |
| 停止一致性 | 经 Web API stop 后主 JVM 的精确句柄确认死亡，`runs.json` 清空；IPC 与 MCP 查询均为 `STOPPED`、保留刚停止的最后 PID 且省略 `uptimeMs`；启用子 JVM 时同时断言 restart/stop 后子 JVM 已死 |
| MCP | HTTP initialize 协议/服务名/版本；tools/list 恰好包含当前契约的 16 个工具；真实 list_projects/get_status 读取上述 AppState |
| Web 静态资源 | GET `/` 返回 HTML，与注入构建目录的 index 字节一致；至少一个生产 JS 引用存在，引用的 JS/CSS 都通过 HTTP 读取并与真实文件字节比较 |
| Web API 与 SSE | API 读同一个项目并执行 stop；SSE 在启动前建立连接，解析完整 JSON frame，核验真实进程状态和双流中文事件 |

测试只执行一个串行场景，依次运行两代主 JVM。启用树终止验证时，每代主 JVM最多派生一个子 JVM，不递归派生。

`status` 决定项目的存活语义。既有契约允许 `STOPPED` 保留最后一次运行的 PID，仅作历史信息，并省略只在 `RUNNING` 时存在的 `uptimeMs`；历史 PID 本身不表示进程仍在运行。测试通过精确进程句柄已死亡和 registry 清空证明停止。

## 隔离、超时和清理

测试在启动 MCP/Web 前先预留两个 loopback 高位端口。预留释放与正式 bind 存在很小的竞争窗口；一旦端口被其他进程抢占，测试失败。MCP 注入 `NeverReclaim`，所有外部进程探测/回收入口均被禁用；不会自动终止任何冲突端口的既有管理器。

每项操作或事件等待限时 12 秒，fixture 的 javac 和 jar 各限时 30 秒；联合场景总限时 100 秒。无论断言 panic 还是场景超时，测试都会尝试关闭 MCP/Web，并在 20 秒预算内调用隔离 AppState 的 `shutdown`，settings 预置为 `exitPolicy=stopAll`。随后仅通过测试启动时保留的 Windows 原生进程句柄终止残留 fixture；句柄指向确切进程，不按进程名批量终止，也不因数字 PID 重用误伤其他进程。清理错误会进入失败输出，不能作为通过处理。

`scripts/fixtures/SmokeStreams.java` 默认运行 60 秒后结束；独立的 daemon 计时线程会调用 `Runtime.halt`，即使写 stdout/stderr 因读取器故障而阻塞，JVM 也会到时退出。允许 `--duration=1..60`；`--spawn-child` 最多派生一个相同 fixture 的 `--child` 模式，子模式禁止再次派生，子 JVM 也有最长 60 秒时限。正常完成时 parent 会清理 child，强制杀死 parent 时 child 自身的时限仍有效。fixture 编译产物只写临时目录，仓库不保存 JAR/classes。

## 本测试未覆盖

- Tauri 桌面窗口、托盘、文件选择器、桌面 IPC 注入、浏览器中的 Vue 交互与实际渲染。
- 安装包、签名、自动更新、安装后资源路径及安装后启动。
- 真实 Maven 工程构建、Maven settings/仓库代理、真实业务服务及其外部依赖。
- Windows 以外的进程行为、长期压力、日志轮转/保留策略、重启后的 PID 重新识别，以及 MCP 全部 16 个工具的业务行为。

Java fixture 编译、测试代码编写、静态检查、Rust 编译、联合测试执行和桌面/安装验收必须分别记录，不能互相替代。
