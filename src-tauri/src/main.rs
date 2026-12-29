mod desktop;

use std::sync::Arc;

use tokio::runtime::Runtime;

fn main() {
    let runtime = Arc::new(
        Runtime::new().unwrap_or_else(|error| panic!("failed to create Tokio runtime: {error}")),
    );

    // stdio 桥接必须先于 Tauri Builder、单实例锁、窗口和托盘初始化。
    // stdout 只由 MCP 协议使用，诊断一律写 stderr。
    if std::env::args_os().any(|argument| argument == "--mcp-stdio") {
        if let Err(error) = runtime.block_on(java_mgr::mcp::run_stdio_bridge()) {
            eprintln!("MCP stdio bridge failed: {error}");
            std::process::exit(1);
        }
        return;
    }

    desktop::run(runtime);
}
