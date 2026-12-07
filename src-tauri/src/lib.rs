//! NearDesk 桌面宿主。
//!
//! 这里只做三件事：托管 [`Engine`]、把会话事件转发给前端、暴露一组 `invoke` 命令。
//! 真正的远程控制逻辑（握手、推流、注入）都在 `neardesk-*` crates 里。

mod commands;
mod settings;

use neardesk_core::Engine;
use std::sync::Arc;
use tauri::Emitter;

/// Tauri 托管的全局状态。
pub struct AppState {
    pub engine: Arc<Engine>,
}

fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,tao=warn,wry=warn,tungstenite=warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    init_tracing();

    let engine = tauri::async_runtime::block_on(Engine::new(neardesk_core::system_name()));
    let engine = Arc::new(engine);

    tauri::Builder::default()
        .manage(AppState {
            engine: engine.clone(),
        })
        .setup(move |app| {
            let handle = app.handle().clone();
            let engine = engine.clone();
            // 会话事件泵：把 Rust 侧的连接 / 统计 / 错误推给前端。
            tauri::async_runtime::spawn(async move {
                while let Some(event) = engine.next_event().await {
                    let _ = handle.emit("neardesk-session", &event);
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_app_info,
            commands::local_info,
            commands::scan_peers,
            commands::start_host,
            commands::stop_host,
            commands::host_status,
            commands::list_displays,
            commands::load_settings,
            commands::save_settings,
            commands::open_system_settings,
        ])
        .run(tauri::generate_context!())
        .expect("NearDesk 启动失败");
}
