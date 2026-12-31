# JavaMgr Rust Rewrite Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the Electron/Node application backend with a testable Rust/Tauri 2 application while preserving the Vue UI, persisted data, desktop APIs, browser panel and 16 MCP tools.

**Architecture:** A Rust library owns configuration, process, logs, scanners, build and shared application state. A channel dispatcher serves Tauri and Axum Web requests; the same `Arc<AppState>` serves MCP. Tauri is only the desktop adapter.

**Tech Stack:** Rust 1.97, Tokio, Serde, Tauri 2, Axum, Reqwest, encoding_rs, uuid, chrono, Vue 3, TypeScript, Vite, Vitest.

## 集成状态（2026-12-31）

各 Rust 模块及后续修复已集成到 refactor；当前通过项目、真实运行证据和未验收边界以 [集成验证记录](../../verification/2026-12-31-rust-rewrite-integration.md) 为准。下方保留初始实施步骤和历史检查框，不作为实时进度面板。旧 Electron 参考文件和已有工作树继续保留。

## Global Constraints

- Work only in `E:\KimiData\kimi\Workspaces\JavaMgr` on branch `refactor`.
- Preserve camelCase JSON, 39 IPC request channels, 7 events and 16 MCP tool names.
- Preserve `%APPDATA%/javamgr` data layout and `serverInfo.name = "javamgr"`.
- Windows process query failure is `unknown`, never an implied dead process.
- No global mutex may be held across process or filesystem `.await` calls.
- Each project has its own start/stop/restart serialization; restart holds one queue slot.
- MCP and Web bind only to `127.0.0.1`; configured ports never silently drift.
- Use test-first changes and run the module's tests before reporting completion.
- Parallel workers own disjoint files; only the integrator edits `src-tauri/src/lib.rs` and `src-tauri/src/app.rs` during merge.

---

## File Map

- `src-tauri/src/contracts.rs`: all wire/persisted DTOs and enums.
- `src-tauri/src/error.rs`: `AppError`, `AppResult<T>` and error codes.
- `src-tauri/src/events.rs`: `AppEvent`, `EventBus` and channel names.
- `src-tauri/src/config/*`: paths, atomic JSON store and settings validation.
- `src-tauri/src/scanner/*`: JDK, Maven and JAR discovery.
- `src-tauri/src/process/*`: manager, run registry and Windows process operations.
- `src-tauri/src/log/*`: decoder, format, store, tailer, search and manager.
- `src-tauri/src/build/*`: Maven command derivation, streaming runner and snapshots.
- `src-tauri/src/app.rs`: `AppState` construction and shared project service operations.
- `src-tauri/src/commands.rs`: 39-channel dispatcher.
- `src-tauri/src/mcp/*`: JSON-RPC HTTP, tools and stdio bridge.
- `src-tauri/src/web.rs`: static assets, HTTP API and SSE.
- `src-tauri/src/desktop.rs`: Tauri setup, tray, dialogs, updater and shutdown.
- `src/renderer/src/api/ipc.ts`: Tauri versus browser transport selection.
- `vite.config.ts`, `package.json`, `src-tauri/tauri.conf.json`: new build route.

### Task 1: Rust Skeleton and Contracts

**Files:** Create `src-tauri/Cargo.toml`, `src-tauri/src/lib.rs`, `src-tauri/src/error.rs`, `src-tauri/src/events.rs`, `src-tauri/src/contracts.rs`, `src-tauri/tests/contracts.rs`.

**Interfaces:** `AppResult<T> = Result<T, AppError>`; `EventBus::emit(channel: &'static str, payload: impl Serialize)`; Serde DTOs matching `src/shared/types.ts`.

- [ ] Write failing Serde tests asserting `RunStatus::AbnormalExit` serializes as `ABNORMAL_EXIT`, `Project` uses `jarPath`, omitted optional runtime fields are absent, and default settings equal 7777/7790/5/200/10/3/10/7/512.
- [ ] Run `cargo test --manifest-path src-tauri/Cargo.toml --test contracts`; expect unresolved-module failure before implementation.
- [ ] Implement DTOs with `#[serde(rename_all = "camelCase")]`, `skip_serializing_if = "Option::is_none"`, defaults and `AppError { code, message, details }`.
- [ ] Run the same test; expect all contract tests to pass.
- [ ] Run `cargo fmt --manifest-path src-tauri/Cargo.toml -- --check`; expect no diff.

### Task 2: Configuration and Scanners

**Files:** Create `src-tauri/src/config/mod.rs`, `paths.rs`, `store.rs`, `src-tauri/src/scanner/mod.rs`, `jdk.rs`, `maven.rs`, `jar.rs` and colocated `#[cfg(test)]` modules.

**Interfaces:** `ConfigStore::init(AppPaths) -> AppResult<Arc<Self>>`; CRUD methods returning cloned DTOs; `scan_jdks`, `validate_jdk_path`, `scan_mavens`, `validate_maven_path`, `scan_jars`.

- [ ] Add failing tests for default file creation, missing settings backfill, corrupt backup, referenced JDK/Maven delete conflict, JAR recursion/sort/truncation, Maven version/settings parsing and JDK release parsing.
- [ ] Run `cargo test --manifest-path src-tauri/Cargo.toml config` and `cargo test --manifest-path src-tauri/Cargo.toml scanner`; expect compile/test failures before implementations.
- [ ] Implement atomic temp+rename persistence with Windows retry, path normalization and scanners without following symlinks.
- [ ] Re-run module tests; expect pass with no machine JDK dependency.
- [ ] Confirm no writes outside injected temporary `AppPaths`.

### Task 3: Process Manager and Windows Operations

**Files:** Create `src-tauri/src/process/mod.rs`, `manager.rs`, `registry.rs`, `windows.rs`, `src-tauri/tests/process_manager.rs`.

**Interfaces:** `ProcessManager::{initialize,start_project,stop_project,restart_project,start_all_projects,stop_all_projects,get_runtime_state,list_runtime_states,kill_all_for_exit}`; `ProcessOps` trait for fake-based tests.

- [ ] Write fake-spawner tests for validation-before-spawn, concurrent start idempotency, JVM argument order, jar-parent cwd, per-project restart ordering, exit-code mapping, stale run events and batch failure isolation.
- [ ] Run `cargo test --manifest-path src-tauri/Cargo.toml --test process_manager`; expect failure before manager implementation.
- [ ] Implement per-project async locks, generation-checked runtime entries, detached Tokio children, grace timer, runs.json registry and conservative process polling.
- [ ] Implement Windows PowerShell CIM tree enumeration/kill with bounded timeout and explicit degraded result; keep non-Windows test fakes independent.
- [ ] Re-run process tests and `cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings`; expect pass.

### Task 4: Logging

**Files:** Create `src-tauri/src/log/mod.rs`, `decoder.rs`, `format.rs`, `store.rs`, `tailer.rs`, `search.rs`, `manager.rs` and tests under `src-tauri/tests/log_*.rs`.

**Interfaces:** `RunDecoder::{push,flush,reset}`; `LogStore::{open_run,read_tail,list_runs,cleanup,get_storage_stats}`; `search_log_files`; `LogManager::{read_history,search,switch_route,shutdown}`.

- [ ] Port failing byte-level fixtures for UTF-8 BOM, UTF-16LE BOM, ASCII-before-GBK, split multi-byte chunks, CRLF and flush idempotency.
- [ ] Add failing format/search fixtures for levels, timestamps, context lines, time inheritance, result limits and scan limits.
- [ ] Add failing filesystem tests for soft size rotation, generation ordering, active-run retention, age/capacity cleanup and cross-rotation tail.
- [ ] Implement decoder, 64 KiB reverse tail, transactional `.rotating`/`.retiring` recovery, retention and search using only Rust filesystem/Tokio APIs.
- [ ] Run `cargo test --manifest-path src-tauri/Cargo.toml --test log_decoder --test log_search --test log_store`; expect pass.

### Task 5: Maven Build Runner

**Files:** Create `src-tauri/src/build/mod.rs`, `runner.rs`, `src-tauri/tests/build_runner.rs`.

**Interfaces:** `BuildRunner::{run,stop,get_state}` and pure `resolve_build_work_dir`, `build_command_line` helpers.

- [ ] Write failing tests for explicit/automatic workdir, default `clean package`, JDK/env precedence, duplicate-run conflict, stdout/stderr line joining, 5000-line cap, cancellation and terminal rerun.
- [ ] Run `cargo test --manifest-path src-tauri/Cargo.toml --test build_runner`; expect failure.
- [ ] Implement hidden `cmd.exe /d /s /c` invocation on Windows, buffered decoding, 100-line/200 ms event batches, per-project child ownership and process-tree cancellation.
- [ ] Re-run build tests; expect pass without requiring a real Maven installation.

### Task 6: Application State and 39-Channel Dispatcher

**Files:** Create `src-tauri/src/app.rs`, `src-tauri/src/commands.rs`, `src-tauri/tests/commands.rs`.

**Interfaces:** `AppState::dispatch(channel: &str, payload: Value) -> AppResult<Value>`; shared project create/update/delete and resolver methods consumed by MCP.

- [ ] Write table-driven tests containing all 39 channel names and unknown-channel `NOT_IMPLEMENTED` behavior.
- [ ] Add failing tests for strict project input, IPC full replacement versus MCP patch tri-state, running-delete confirmation, settings partial merge and structured error codes.
- [ ] Implement `AppState` with one `Arc<ConfigStore>`, `ProcessManager`, `LogManager`, `BuildRunner`, `EventBus` and status cells; implement every dispatcher arm using these same services.
- [ ] Run `cargo test --manifest-path src-tauri/Cargo.toml --test commands`; expect all channel and error tests to pass.

### Task 7: MCP and Web Adapters

**Files:** Create `src-tauri/src/mcp/mod.rs`, `protocol.rs`, `tools.rs`, `bridge.rs`, `src-tauri/src/web.rs`, `src-tauri/tests/mcp_http.rs`, `src-tauri/tests/web_http.rs`.

**Interfaces:** `McpHost::{start,stop,info}`; `run_stdio_bridge()`; `WebHost::{start,stop,info}`; both consume `Arc<AppState>`.

- [ ] Write HTTP tests for initialize, tools/list exact 16 names, tools/call text JSON, malformed request, POST-only `/mcp`, loopback bind and port-file contents.
- [ ] Write Web tests for static 200/404, traversal rejection, JSON body limit, dispatcher success/error mapping, Host/Origin rejection and SSE `retry: 3000` plus event frames.
- [ ] Implement stateless JSON-RPC over Axum with manually versioned tool schemas, generic stdio-to-HTTP framing, discovery port file then 7777–7786, and no stdout diagnostics.
- [ ] Implement static Web, `/web/api/<channel>` and `/web/events` with 15-second heartbeat and the same `AppState::dispatch`.
- [ ] Run `cargo test --manifest-path src-tauri/Cargo.toml --test mcp_http --test web_http`; expect pass on ephemeral loopback ports.

### Task 8: Tauri Desktop and Frontend Transport

**Files:** Create `src-tauri/src/main.rs`, `desktop.rs`, `tauri.conf.json`, `capabilities/default.json`, `vite.config.ts`; modify `package.json`, `src/renderer/src/api/ipc.ts`, `env.d.ts`, frontend transport tests and `.gitignore`.

**Interfaces:** Tauri commands `invoke_channel(channel, payload)` and `pick_file(options)`; events retain existing names; browser HTTP+SSE remains unchanged.

- [ ] Add failing frontend tests with a mocked `@tauri-apps/api/core.invoke` and `event.listen`, asserting one payload argument and structured error normalization.
- [ ] Implement dynamic Tauri detection/imports in `ipc.ts` while preserving every exported `ipc` and `ipcEvents` signature.
- [ ] Configure Vite renderer-only build and Tauri 2 NSIS bundle, single instance, tray, close-to-tray, native dialogs and signed-updater status adapter.
- [ ] Handle `--mcp-stdio` before GUI setup; route shutdown through log drain and configured keep/stopAll behavior.
- [ ] Run `npm run typecheck` and `npm run test:unit`; expect pass without Electron imports in runtime code.

### Task 9: Integration, Review and Delivery

**Files:** Modify `README.md`, remove obsolete Electron entry/config files only after all replacements build, and add Rust integration/smoke instructions.

- [ ] Run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `npm run typecheck`, `npm run test:unit`, `npm run build`; capture actual results.
- [ ] Build the Tauri application with `npm run tauri build -- --debug` when the Windows compiler/SDK is available; record any environment limitation rather than claiming success.
- [ ] Smoke MCP initialize/tools/list, Web `/` and a real Java start/log/stop cycle when `JAVAMGR_TEST_JDK_HOME` is available.
- [ ] Dispatch independent code-review agents for concurrency/protocol and regression/security; fix actionable findings and re-run affected tests.
- [ ] Review `git diff --check`, `git status`, and final diff; commit all tested changes on `refactor` with a Rust-rewrite commit message.
