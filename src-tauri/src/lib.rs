//! NearDesk 桌面宿主。
//!
//! 这里只做三件事：托管 [`Engine`]、把会话事件转发给前端、暴露一组 `invoke` 命令。
//! 真正的远程控制逻辑（握手、推流、注入）都在 `neardesk-*` crates 里。

mod commands;
mod settings;

use neardesk_core::{default_download_dir, Engine, FileReceiver};
use std::sync::{Arc, Mutex};
use tauri::{Emitter, Manager};

/// Tauri 托管的全局状态。
pub struct AppState {
    pub engine: Arc<Engine>,
    pub viewer_receiver: Mutex<FileReceiver>,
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

/// 构建中文的 macOS 原生菜单。
///
/// Tauri 默认菜单由框架硬编码成英文（About NearDesk / Edit / Window…），
/// 这里用同一批预定义菜单项重建，只替换标题，快捷键与系统行为保持不变。
#[cfg(target_os = "macos")]
fn build_macos_menu<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> tauri::Result<tauri::menu::Menu<R>> {
    use tauri::menu::{AboutMetadataBuilder, MenuBuilder, SubmenuBuilder};

    let about = AboutMetadataBuilder::new()
        .name(Some("NearDesk"))
        .authors(Some(vec!["zzerfu".to_string()]))
        .credits(Some("局域网直连、零云端中转的双向远程控制工具"))
        .copyright(Some("© 2026 zzerfu · MIT License"))
        .build();

    let app_menu = SubmenuBuilder::new(app, "NearDesk")
        .about_with_text("关于 NearDesk", Some(about))
        .separator()
        .services_with_text("服务")
        .separator()
        .hide_with_text("隐藏 NearDesk")
        .hide_others_with_text("隐藏其他")
        .show_all_with_text("显示全部")
        .separator()
        .quit_with_text("退出 NearDesk")
        .build()?;

    let file_menu = SubmenuBuilder::new(app, "文件")
        .close_window_with_text("关闭窗口")
        .build()?;

    let edit_menu = SubmenuBuilder::new(app, "编辑")
        .undo_with_text("撤销")
        .redo_with_text("重做")
        .separator()
        .cut_with_text("剪切")
        .copy_with_text("复制")
        .paste_with_text("粘贴")
        .select_all_with_text("全选")
        .build()?;

    let view_menu = SubmenuBuilder::new(app, "显示")
        .fullscreen_with_text("进入全屏")
        .build()?;

    let window_menu = SubmenuBuilder::new(app, "窗口")
        .minimize_with_text("最小化")
        .maximize_with_text("缩放")
        .separator()
        .bring_all_to_front_with_text("前置全部窗口")
        .build()?;

    MenuBuilder::new(app)
        .items(&[
            &app_menu,
            &file_menu,
            &edit_menu,
            &view_menu,
            &window_menu,
        ])
        .build()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    init_tracing();

    let engine = tauri::async_runtime::block_on(Engine::new(neardesk_core::system_name()));
    let engine = Arc::new(engine);

    tauri::Builder::default()
        .manage(AppState {
            engine: engine.clone(),
            viewer_receiver: Mutex::new(FileReceiver::new(default_download_dir())),
        })
        .setup(move |app| {
            #[cfg(target_os = "macos")]
            {
                let menu = build_macos_menu(app.handle())?;
                app.set_menu(menu)?;
            }
            if let Ok(downloads) = app.path().download_dir() {
                if let Ok(mut rx) = app.state::<AppState>().viewer_receiver.lock() {
                    rx.set_root(downloads.join("NearDesk"));
                }
            }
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
            commands::get_input_service_status,
            commands::install_input_service,
            commands::start_input_service,
            commands::stop_input_service,
            commands::open_receive_dir,
            commands::viewer_file_offer,
            commands::viewer_file_chunk,
            commands::viewer_file_cancel,
            commands::viewer_file_reset,
            commands::host_send_file_control,
            commands::host_send_file_chunk,
        ])
        .run(tauri::generate_context!())
        .expect("NearDesk 启动失败");
}
