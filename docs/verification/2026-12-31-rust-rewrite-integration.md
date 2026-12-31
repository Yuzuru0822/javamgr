# Rust 重写集成验证记录（2026-12-31）

本记录承接本地 `HANDOFF.md`，区分源码修复、测试、真实进程验证与发布验收。本轮源码集成、自动回归、真实 Java 联调和最终 exe 检查已完成；安装与真实升级仍须单独验收。

## 本轮交付

- 集成 `rust-app` 的日志、生命周期和指标修复，移除临时测试 harness；保留集成分支 Cargo 清单及锁文件。
- 编码决定按 run 共享；stdout/stderr 分别保存 BOM、未解码字节、增量解码器和残行。EOF、长行字符边界、路由切换和重置均有回归。
- 日志状态回调携带来源 runId；旧 run 的残行不会提升新 run，文件日志收尾不会递归获取同一操作锁。
- 应用退出先执行进程策略，再在固定两秒窗口内收束本地 reader，最后关闭日志和配置。keep 保留 Java 和注册记录；退出期间拒绝新的启动、重启和构建请求。
- HTTP 保留 `AppError.details`。配置已保存而路由切换失败时，前端采用后端保存的完整配置，保留运行态，并继续显示原错误。
- MCP 在读取正文和调用后端前校验唯一 Host 及可选唯一 Origin，严格匹配实际监听的 `127.0.0.1:<port>` 快照。
- 新增真实 Java/MCP/Web 联合冒烟及最终 exe/stdio 桌面冒烟。全部使用隔离配置和端口，不回收既有管理器。

## 执行证据

| 层级 | 当前结果 | 本地证据 |
| --- | --- | --- |
| Rust 普通测试 | **PASS：295 通过、0 失败、1 ignored** | `.tmp/final-test-20261231.txt` |
| Rust 格式和 Clippy | **PASS：fmt / Clippy 均 exit 0，保留 -D warnings** | `.tmp/final-fmt-20261231.txt`、`.tmp/final-clippy-20261231.txt` |
| 前端类型检查 | 通过，exit 0 | `.tmp/final-frontend-typecheck-20261231.txt` |
| 前端单元测试 | 39 文件、378 项通过 | `.tmp/final-frontend-test-unit-20261231.txt` |
| Vite 构建 | 通过，1666 模块 | `.tmp/final-frontend-build-20261231.txt` |
| Tauri debug exe 构建 | **PASS：最终 Tauri debug exe 构建 exit 0** | `.tmp/final-build-20261231.txt` |
| 真实 Java/MCP/Web | **PASS：显式运行真实用例 1/1，开启子 JVM，含两代运行、树终止与状态一致性** | `.tmp/final-smoke-20261231.txt` |
| 最终 exe/stdio/重载 | **PASS：打包后 exe 的 12 项检查通过** | `.tmp/desktop-postbundle-20261231.json` |
| NSIS debug 测试包及 updater 签名 | **PASS：安装包与 .sig 已生成，exit 0** | `.tmp/final-nsis-20261231.txt` |

上述 `.tmp` 是执行机器上的忽略目录，不随 Git 提交。未运行的项目不计作通过；普通测试中的 ignored 冒烟不计作真实运行验收。

## 独立审查及真实验证发现

| 问题 | 处理 |
| --- | --- |
| 退出时先关闭日志，丢失尚在 pipe 中的输出 | 已修复，双流尾字节、持续输出和有界 reader 收束回归通过 |
| 旧 run 首条残行误提升新 run，file 收尾可能同步锁死 | 已修复，回调携带原 runId，相关回归通过 |
| MCP 未校验 Host/Origin | 已修复；新增五组安全测试在旧实现全部失败，修复后随 MCP 33 项回归通过 |
| Windows 已退出进程仍可 OpenProcess，被误判为存活 | 以 WaitForSingleObject 判断退出；exit 0/259 保留句柄回归通过，进程测试 31/31，真实 restart/stop 通过 |
| Tauri 提前读取未注册状态导致启动 panic | 事件内使用 try_state；最终 exe 的启动、第二实例和正常退出均实测通过 |
| 测试深层 Future 栈占用 | 测试辅助函数装箱；App dispatch 为 20280 字节，辅助 dispatch 为 248 字节；默认栈完整真实场景通过，临时测量用例已移除 |
| 测试假定 port0 总是高位端口 | 改为主动绑定 49152–65535 候选并占位；本机动态分配范围实际从 10000 开始，未改系统网络设置 |

五项 HIGH 均为 ACCEPTED → FIXED。审查由独立于实现作者的规格验收及代码质量代理完成，覆盖日志代际、并发、退出收尾、协议、错误契约及桌面装配热点，不代表对全分支逐行审计。执行日志由主代理直接运行并核对。

## 已保留的旧版边界

自动编码探测使用尾部 4 KiB 窗口。若 GBK 非 ASCII 字符后接很长的纯 ASCII 后缀，窗口可能丢失判定证据而误判 UTF-8。旧 TypeScript 实现存在同样算法，本轮未扩大该边界；此项标为 MEDIUM / DEFERRED。此类日志可以显式选择 GBK，不能概括为所有自动编码长行均已验证。

keep 后重识别不能重新挂接旧 stdout 管道；工具离线期间的退出码也不可恢复。长期运行服务仍适合配置文件日志。

## 复验入口

```powershell
cargo fmt --manifest-path src-tauri/Cargo.toml -- --check
cargo test --manifest-path src-tauri/Cargo.toml --all-targets -j 1
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -j 1 -- -D warnings
npm run typecheck
npm run test:unit
npm run build

$env:JAVAMGR_TEST_JDK_HOME = '<完整 JDK 绝对目录>'
$env:JAVAMGR_TEST_WEB_ROOT = (Resolve-Path '.\out\renderer').Path
$env:JAVAMGR_TEST_CHILD = '1'
cargo test --manifest-path src-tauri/Cargo.toml --test live_java_smoke -j 1 -- --ignored --nocapture --test-threads=1

npm run tauri -- build --debug --no-bundle
node scripts/verify-rust-desktop.mjs --exe '<最终 javamgr.exe 绝对路径>' --repo '<仓库绝对路径>' --output '<证据 JSON 路径>'
```

原生文件选择器、托盘点击、实际桌面像素渲染、安装后资源路径、真实签名升级和真实 Maven 工程构建需单独验收，不能由 HTTP 或单元测试替代。

参考：[MCP Streamable HTTP 安全要求](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports#security-warning)、[Windows 进程终止与对象状态](https://learn.microsoft.com/en-us/windows/win32/procthread/terminating-a-process)、[WaitForSingleObject](https://learn.microsoft.com/en-us/windows/win32/api/synchapi/nf-synchapi-waitforsingleobject)。

## 定版与本地产物

代码验收基线：`c70738ed8ee5f055a97206b50e5e577150488447`；此后只更新交付文档。环境为 Windows x64、Rust 1.97.0、Java 17.0.12、Node.js 24.13.0。Cargo 清单和锁文件相对 `fed2a87` 无变化。

- `src-tauri/target/debug/javamgr.exe`，打包后通过 12 项检查；SHA-256：`f16bd32d748e33b74321055bcc5290919593ab9a22b157e29adea2830f4b8bc1`。
- `src-tauri/target/debug/bundle/nsis/javamgr_0.8.1_x64-setup.exe`，6,859,932 字节；SHA-256：`8e931fc032e8943a2177e16bacbc7357d26b9f54285f61461b01b4b17c50dbcb`。
- 同目录 `.exe.sig` 为 Tauri updater 签名（436 字节），不等同于 Windows Authenticode 证书签名。

这些是本地 debug 验证产物，未执行安装或发布 GitHub Release。私钥、缓存、target 和测试隔离配置未纳入提交。验证结束已确认无本次遗留 JavaMgr 或 fixture JVM。

桌面 12 项检查覆盖启动前无既有管理器、精确 exe 身份及端口归属、16 工具、真实 Vue index/JS、IPC、第二实例、stdio 顺序响应及 EOF 退出 0、设置响应、端口重载与旧端口关闭、正常退出。APPDATA/LOCALAPPDATA 隔离。证据文件以独占方式创建，复跑需指定新的输出路径。

停止状态遵循既有契约保留历史 PID/startTime，只有 RUNNING 才有 uptime。真实测试验证历史 PID 与刚停止进程一致、IPC/MCP 一致、uptimeMs 字段缺失，同时保留父子进程精确句柄死亡和 registry 清空断言；没有为通过测试修改生产契约。真实场景设置 `JAVAMGR_TEST_CHILD=1`，未提高 RUST_MIN_STACK。

保留原有 Vite CJS、较大 chunk 及 Windows 项目 identifier 的 macOS 命名提示；没有放宽断言或 lint 阈值。Tauri 生命周期依据见 [2.13.1 官方源码](https://docs.rs/tauri/2.13.1/src/tauri/app.rs.html)。