# javamgr — Windows Java 进程管理器（Rust + Tauri 2 + 内嵌 MCP）

取代「CD 到目录 → 开 CMD → `java -jar`」的手工流程：注册预构建 jar，红绿灯启停，Agent 可通过 MCP 全管控。

当前运行架构：Rust 负责配置、进程、日志、扫描、构建、MCP、WebHost 和桌面系统集成；Tauri 2 负责 Windows 桌面壳；Vue 3 负责控制台界面。Electron/Node 不再参与应用运行。

## 功能

- **项目面板**：卡片/分页列表双视图；按名称、状态、运行时间、PID 排序；单项与批量启动、重启、停止。
- **Maven 管理**：自动探测或手动注册 Maven；配置 `settings.xml` 与本地仓库；项目可绑定构建命令。
- **扫描导入**：递归收集 jar，批量命名、指派 JDK 并纳管，自动标注已纳管文件。
- **日志**：实时滚动、级别/关键字过滤、上下文检索；支持 logback 文件 tail 与 stdout 捕获，GBK/UTF-8 自动识别；stdout 日志轮转、保留天数和全局容量治理。
- **浏览器面板**：本机访问 `http://127.0.0.1:7790`，与桌面窗口共用同一 Rust 服务和 Vue UI。
- **自动更新**：使用 Tauri 签名更新包与 GitHub Releases；更新流程与 Java 进程退出策略协调。
- **退出连续性**：`keep` 模式保留 Java 进程并在重启后按 PID + 启动时间重识别；`stopAll` 模式退出时终止进程树。

## 安装

1. 从 [Releases](https://github.com/Yuzuru0822/javamgr/releases/latest) 下载 Windows x64 NSIS 安装包。
2. 双击安装并启动 javamgr。
3. 在「项目面板」新建项目，选择 jar 与 JDK，点击「启动」。

JDK 自动扫描、日志捕获和本机 MCP/Web 服务随应用启动。仅支持 Windows、单用户、本地运行；网络服务只绑定 `127.0.0.1`。

## Agent 接入（MCP）

HTTP（默认契约端口 7777）：

```json
{
  "mcpServers": {
    "javamgr": { "url": "http://127.0.0.1:7777/mcp" }
  }
}
```

stdio（自动发现主实例）：

```json
{
  "mcpServers": {
    "javamgr": { "command": "C:\\path\\to\\javamgr.exe", "args": ["--mcp-stdio"] }
  }
}
```

**16 个工具**：

- 查询：`list_projects` / `get_status` / `list_jdks` / `list_mavens`
- 启停：`start_project` / `stop_project` / `restart_project` / `start_all_projects` / `stop_all_projects`
- 项目管理：`create_project` / `update_project` / `delete_project`
- 日志：`read_logs` / `search_logs`
- 导入：`scan_jars` / `batch_create_projects`

`project` 参数依次按 id、精确名称、忽略大小写完整名称、忽略大小写唯一前缀解析；歧义或未命中返回候选。

### 端口契约

- `settings.mcpPort` 默认 7777，被外部进程占用时显式报错，不静默递增；HTTP MCP 不可用时 GUI 和 stdio 桥接仍可使用。
- 实际端口写入 `%APPDATA%/javamgr/mcp.port`；stdio 先读端口文件，失败时探测 7777–7786。
- Web 默认端口 7790，同样只绑定 loopback，不自动漂移。
- 修改 MCP 端口后，需要同步修改 Agent 侧 URL。

## 数据目录

沿用旧版目录，已有配置可直接接管：

```text
%APPDATA%/javamgr/
  config/projects.json
  config/jdks.json
  config/mavens.json
  config/settings.json
  logs/
  runs.json
  mcp.port
```

配置文件采用临时文件 + 原子替换；损坏文件备份后重建。自定义 stdout 日志父目录时，实际日志位于 `<所选目录>/javamgr-logs`。

## 开发

### 环境

- Windows 10/11 x64
- Node.js 与 npm
- Rust 1.97（仓库含 `rust-toolchain.toml`）
- Visual Studio 2022 C++ 生成工具与 Windows SDK
- 真实 Java 冒烟需要 JDK 11+；测试夹具支持环境变量注入，不绑定固定安装目录

### 常用命令

```bash
npm ci
npm run tauri dev        # 桌面开发模式，自动启动 Vite
npm run dev              # 仅启动 Vue/Vite 渲染层

npm run typecheck        # Vue/TypeScript 类型检查
npm run test:unit        # 前端与共享契约测试
npm run build            # 生成 out/renderer

cargo test --manifest-path src-tauri/Cargo.toml
cargo fmt --manifest-path src-tauri/Cargo.toml -- --check
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
```

真实 Java 联调可使用 `scripts/fixtures/Loggy.java`：

```bash
javac -encoding UTF-8 Loggy.java
jar --create --file=loggy.jar --main-class=Loggy Loggy.class
```

夹具支持 UTF-8/GBK、静默启动、派生子进程、文件轮转和指定退出码，详见 `scripts/fixtures/README.md`。

## 打包与更新签名

```bash
npm run dist
```

产物位于 `src-tauri/target/release/bundle/`。构建已启用 NSIS 和 Tauri updater artifacts。

发布更新前设置签名私钥（私钥不得提交到仓库）：

```powershell
$env:TAURI_SIGNING_PRIVATE_KEY = "C:\secure\javamgr-updater.key"
$env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = "<如创建密钥时设置了密码>"
npm run dist
```

将安装包、签名和 `latest.json` 上传到同一 GitHub Release。Tauri updater 使用签名更新机制，不兼容旧 Electron `latest.yml` / `.blockmap` 差量发布格式。

## 目录速览

```text
src-tauri/
  src/contracts.rs     线协议与持久化 DTO
  src/config/          原子 JSON、单写者配置队列与旧目录接管
  src/process/         每项目操作队列、监督、PID 重识别与 Windows 树终止
  src/log/             编码、tail、轮转、保留清理与检索
  src/scanner/         JDK/Maven/JAR 扫描
  src/build/           Maven 构建执行与输出快照
  src/app.rs           唯一权威 AppState 与共享服务
  src/commands.rs      39 个逻辑 IPC 通道
  src/mcp/             MCP HTTP、16 工具与 stdio 桥接
  src/web.rs           静态面板、HTTP API 与 SSE
  src/desktop.rs       Tauri 单实例、托盘、对话框、更新与退出
src/renderer/          Vue 3 控制台
src/shared/            前端共享 TypeScript 契约
scripts/fixtures/      Loggy.java 测试夹具
```

`src/main/`、`src/preload/` 和旧 Electron 构建配置仅作为迁移参考保留，不进入当前运行或打包路径。

## 进程与日志语义（摘）

- 同一项目 start/stop/restart 严格串行，不同项目可并行；运行中重复 start 幂等。
- 子进程工作目录为 jar 所在目录；环境包含所选 JDK 的 `JAVA_HOME` 与项目变量。
- 首条实时日志触发 RUNNING；无输出满启动宽限时间后兜底转 RUNNING。
- 停止使用有界 Windows 进程树枚举与终止；枚举失败时显式标记 degraded，不把权限/查询超时误判为进程死亡。
- 运行事件携带 runId，迟到的旧日志、轮询和退出事件不能覆盖 restart 后的新 run。
- stdout/file 路由切换与进程结束按残行、批量、writer 关闭顺序收尾；活动 run 不被容量清理强删。

## 已知边界

最新自动验证与本地测试包记录见 [Rust 重写集成验证](docs/verification/2026-12-31-rust-rewrite-integration.md)。

- 重识别进程的 stdout 管道不可重挂；长期服务建议配置文件日志路径。
- 工具离线期间进程死亡的退出码不可知。
- 进程重识别存在轮询周期窗口；元数据不可访问时保守显示未完全验证，而不是误判停止。
- 7777 或 7790 被外部占用时需人工释放或修改配置。
- 日志时间范围检索依赖行首时间戳；无时间戳行归属前一条可解析时间。

- 自动编码使用尾部 4 KiB 检测窗口；GBK 字符后接很长 ASCII 后缀时可能误判，遇到此类日志可显式选择 GBK。
