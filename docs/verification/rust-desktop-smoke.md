# Rust/Tauri 可执行文件桌面与 stdio 冒烟

本脚本验证显式指定的最终 `javamgr.exe`，使用 Node 标准库，不添加依赖，不执行构建。当前已对 NSIS 打包后的 debug exe 完成 12 项检查，全部通过，见[集成验证记录](2026-12-31-rust-rewrite-integration.md)。该结果不替代原生界面、安装后路径或实际升级验收。

## 运行条件

- Windows、Node.js 22 或更新版本、Windows PowerShell，以及可用的 `Get-Process` / `Get-NetTCPConnection`。必须能读取本次进程的映像路径与创建时间。
- 在有交互桌面且已安装 WebView2 Runtime 的用户会话运行。无桌面、窗口创建失败或 `CloseMainWindow()` 返回 false 均记录失败。
- 先完成目标代码和 Vue renderer 构建，再传入准确 exe 路径。脚本不会寻找、替换、重建或启动历史版本。
- `--repo` 下必须有真实 `out/renderer/index.html` 及其编译后的模块 JS。调试 exe 以该目录为静态根；发布 exe 的资源必须与这份 renderer 字节一致。
- 启动前必须没有任何名为 `javamgr.exe` 的进程，包括其它版本或 stdio 桥接。发现已有进程即 `BLOCKED`、退出码 1，不接管、不关闭它们。测试期间避免手动或由自动化启动其它实例。

在仓库根目录运行，例如：

```powershell
node .\scripts\verify-rust-desktop.mjs `
  --exe 'E:\JavaMgr\src-tauri\target\debug\javamgr.exe' `
  --repo 'E:\JavaMgr'
```

可选 `--output` 指定证据 JSON；相对路径相对于调用命令的当前目录。脚本只创建新证据文件，拒绝覆盖现有文件：

```powershell
node .\scripts\verify-rust-desktop.mjs `
  --exe 'E:\JavaMgr\src-tauri\target\release\javamgr.exe' `
  --repo 'E:\JavaMgr' `
  --output 'E:\JavaMgr\.tmp\rust-desktop-evidence-20261231.json'
```

以上为示例路径，不是已运行记录。脚本要求 `--exe` 与 `--repo` 为绝对路径，exe 文件名为 `javamgr.exe`。路径通过 `spawn` 参数传递；PowerShell 的动态请求通过环境变量中的 JSON 传递，不拼接为命令源代码。

## 隔离与操作边界

每次在 `--repo/.tmp/rust-desktop-smoke-*` 创建唯一目录，保留证据供复查；不会自动删除测试目录。若 `.tmp` 被 junction/符号链接重定向，脚本拒绝运行。

- 子进程 `APPDATA`、`LOCALAPPDATA`、`USERPROFILE`、`HOME`、`TEMP`、`TMP` 及 `WEBVIEW2_USER_DATA_FOLDER` 指向该测试目录。Node 和调用者的环境不变。
- 预置 `roaming/javamgr/config/settings.json`，启用 MCP/Web，选择两个 49152–65535 范围内可绑定的 loopback 端口，设定 `closeToTray=false`、`exitPolicy=stopAll`，日志父目录也位于测试目录。
- `projects.json`、`jdks.json`、`mavens.json` 预置为空数组，无 Java 项目、无运行恢复记录。脚本不创建或启动 Java 项目，不调用文件选择、扫描、更新安装或托盘操作。
- 新端口先用独占 TCP socket 预留，在启动/重载前释放。释放与应用绑定之间仍有竞争窗口；发现占用或端口归属异常时失败，不按端口终止进程。
- 应用及 PowerShell 辅助进程均使用 `windowsHide:true`。这会隐藏辅助控制台，不会阻止 Tauri 主窗口创建。

脚本启动的每个 exe 都记录实际 PID；主进程和 stdio 进程核对映像完整路径和创建时间。正常退出使用精确主 PID 的 `CloseMainWindow()`。异常清理先尝试正常关闭主窗口或结束 stdio 输入，再仅对本脚本创建、且重新核对映像与创建时间一致的 exe PID 调用 `Kill()`。不使用名称批量结束、宽泛 `taskkill`、端口杀进程或进程树终止。若无法核实身份则保留进程并将清理记为失败，不以扩大终止范围补救。

## 检查内容

1. 拒绝已有 JavaMgr；核对 renderer 编译文件；记录精确 exe 的 SHA-256；以隔离环境和 `--repo` 为 cwd 启动主实例。
2. 等待 MCP/Web 在隔离端口监听，通过系统连接表确认两个 listener 都属于精确主 PID，且地址为 `127.0.0.1`；读取隔离 `mcp.port` 并与所选端口一致。
3. MCP `initialize` 必须返回 `serverInfo.name=javamgr` 与非空版本；`tools/list` 必须精确匹配当前 16 个工具名。只读取工具清单，不调用 Java 生命周期工具。
4. Web `/` 必须是 HTTP 200、HTML MIME，内容与本次 repo 编译后的 Vue `index.html` 字节一致；从真实 index 提取模块 JS，其 HTTP 200、JavaScript MIME 和字节也必须与真实编译资源一致。索引和资源均记录 SHA-256。
5. 通过真实 Web IPC 验证 `app:getVersion` 与 MCP 版本一致、`projects:list=[]`；读取设置确认隔离端口、`closeToTray=false`、`exitPolicy=stopAll`。
6. 再启动同一 exe，要求第二实例 10 秒内退出且退出码为 0；原始 PID、映像与创建时间不变，并继续提供两个服务和 IPC。
7. 启动同一 exe 的 `--mcp-stdio`，继承同一隔离环境。先发送 initialize ID 101 并等待匹配结果，再发送 tools/list ID 102 并等待匹配结果；收到两条结果后才 `stdin.end()`。要求 EOF 后 5 秒内退出码 0，输出管道随后有界关闭；stdout 必须恰好为这两条按序 JSON-RPC 响应，无其它诊断输出。stderr 单独保存，不能混入 stdout。
8. 选择另外两个高位可用端口，通过旧 Web 服务调用 `settings:set`，要求 5 秒内取得完整 HTTP 成功响应和正确保存值；之后确认主 PID 在两个新端口服务、MCP initialize/tool list 与 Web 页面/IPC 仍正常、新 `mcp.port` 正确、配置已落盘且两个旧端口关闭。证据分别记录请求、响应和重载观察时间。
9. 对精确主 PID 调用 `CloseMainWindow()`，要求 20 秒内正常退出码 0，四个测试端口均关闭，隔离 `mcp.port` 被删除。

常规启动/重载观察窗口为 30 秒，旧端口/退出后端口关闭窗口为 10 秒。单次 HTTP 最长 5 秒，PowerShell 辅助命令最长 10 秒；轮询内部一次系统查询可能使观察窗口最多再延长一个辅助命令的时限。任何超时、未执行的后续检查、异常退出、资源不匹配或清理失败，都不能形成全项 `PASS`。Ctrl+C / SIGTERM 会在有界操作结束后进入同一清理流程。

## 证据与结论

默认证据为测试目录的 `evidence.json`。应用输出分开保存在 `main.stdout.log` / `main.stderr.log`、`second-instance.*.log` 和 `stdio.*.log`。证据包含开始/结束时间、每项状态、实际 PID、创建时间、exe/资源哈希、所选端口、版本、响应 ID、EOF/退出结果、失败原因、清理动作与局限。

- `PASS` / 退出码 0：全部上述观测通过，且清理和输出采集无失败。
- `BLOCKED` / 退出码 1：启动前发现已有 JavaMgr；不会触碰它。
- `FAIL` / 退出码 1：其余异常或任何检查/清理失败。参数、路径或证据文件建立前的失败写 stderr；证据建立后会尽力写入 JSON。不能将语法检查或未执行项解释为运行成功。

检查未覆盖原生文件对话框、托盘点击与菜单行为、真实 Java 启停/恢复、签名安装包安装和真实 updater 下载/安装。Web 静态资源检查证明实际文件可达，不证明 Vue 已在 WebView 内挂载、像素正确或原生 Tauri invoke 实际执行；这里的 IPC 是 Web 适配层的真实请求。设置重载检查证明客户端先收齐响应再验证新宿主，不证明应用内部调度器的严格先后次序。单实例预检查和端口预留不能消除其它程序并发启动造成的竞争。清理范围限定于本脚本跟踪的 exe，不承诺终止任意 WebView2 后代进程。

脚本语法复验：

```powershell
node --check .\scripts\verify-rust-desktop.mjs
git diff --check
```

复验时先完成目标代码构建，再运行本脚本生成新的真实运行证据；脚本本身不执行 Cargo 或应用构建。
