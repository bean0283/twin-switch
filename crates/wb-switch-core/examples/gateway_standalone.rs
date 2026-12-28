//! 独立网关进程：不依赖 Tauri GUI，直接跑积分共享网关。
//!
//! 用途：GUI 不可用/未重构建时的临时部署方式；正式部署仍走应用内网关。
//!
//! ```text
//! cargo build -p wb-switch-core --example gateway_standalone --target x86_64-pc-windows-gnu --release
//! gateway_standalone.exe   # 前台运行；Ctrl+C 停止
//! ```

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let port = wb_switch_core::modules::gateway_keys::GATEWAY_PORT;
    println!("[standalone-gateway] 绑定 127.0.0.1:{port}");
    if let Err(e) = wb_switch_core::modules::gateway_server::serve_with_retry(port).await {
        eprintln!("[standalone-gateway] 退出：{e}");
        std::process::exit(1);
    }
}
