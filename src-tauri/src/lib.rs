//! NearDesk 应用宿主（Windows / macOS 桌面双向端 + Android 纯控制端）。
//!
//! 这里只做三件事：托管 [`Engine`]、把会话事件转发给前端、暴露一组 `invoke` 命令。
//! 真正的远程控制逻辑（握手、推流、注入）都在 `neardesk-*` crates 里；
//! Android 平台仅保留局域网设备发现与文件接收能力，不编译也不启动任何被控端服务。

mod commands;
#[cfg(not(target_os = "android"))]
mod macos_helper;
#[cfg(not(target_os = "android"))]
mod screensaver;
mod settings;

#[cfg(not(target_os = "android"))]
use neardesk_core::net::SessionEvent;
use neardesk_core::{default_download_dir, Engine, FileReceiver};
#[cfg(not(target_os = "android"))]
use screensaver::ScreensaverController;
#[cfg(not(target_os = "android"))]
use settings::Settings;
use std::sync::{Arc, Mutex};
#[cfg(not(target_os = "android"))]
use tauri::Emitter;
use tauri::Manager;

/// Tauri 托管的全局状态。
pub struct AppState {
    pub engine: Arc<Engine>,
    pub viewer_receiver: Mutex<FileReceiver>,
    #[cfg(not(target_os = "android"))]
    pub screensaver: Arc<ScreensaverController>,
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
        .version(Some(app.package_info().version.to_string()))
        .short_version(app.config().bundle.macos.bundle_version.clone())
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
        .items(&[&app_menu, &file_menu, &edit_menu, &view_menu, &window_menu])
        .build()
}

#[cfg(any(windows, test))]
const WEBVIEW2_MPO_SAFE_FLAG: &str = "--disable-direct-composition-video-overlays";

/// 合并 WebView2 附加启动参数：在不覆盖用户自定义参数的前提下禁用 DirectComposition
/// 视频硬件叠加层（MPO），避免 AMD / NVIDIA / Intel 显卡在高刷 HDR 显示器上触发
/// 驱动 0x117 TDR 或闪烁，同时保留 GPU 渲染与 WebCodecs H.264 硬解能力。
#[cfg(any(windows, test))]
fn merge_webview2_browser_args(existing: Option<&str>) -> String {
    let trimmed = existing.unwrap_or("").trim();
    if trimmed.is_empty() {
        return WEBVIEW2_MPO_SAFE_FLAG.to_string();
    }
    if trimmed
        .split_whitespace()
        .any(|arg| arg == WEBVIEW2_MPO_SAFE_FLAG)
    {
        return trimmed.to_string();
    }
    format!("{trimmed} {WEBVIEW2_MPO_SAFE_FLAG}")
}

/// 判断当前进程是否由 Windows 开机自启触发：
/// 命中 `--autostart` 参数，或命中旧版本写入注册表的 `\\?\` 扩展路径形式 `argv[0]`。
#[cfg(any(windows, test))]
fn is_windows_autostart_launch<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    let argv0_is_legacy_verbatim = iter
        .next()
        .is_some_and(|arg0| arg0.as_ref().starts_with(r"\\?\"));
    let has_autostart_flag = iter.any(|arg| arg.as_ref() == neardesk_core::autostart::AUTOSTART_ARG);
    has_autostart_flag || argv0_is_legacy_verbatim
}

/// 计算 Windows 开机自启时创建 WebView2 前需要等待的缓冲毫秒数。
///
/// AMD 显卡驱动（`amdkmdag.sys` / `atieclxx.exe`）与高刷 HDR 显示器在开机或登录后
/// 约 20~35 秒内处于冷初始化阶段，此时立刻拉起 WebView2 D3D11/DirectComposition
/// 极易触发 `0x117 VIDEO_TDR_TIMEOUT_DETECTED` 导致驱动重置与软件启动失败。
#[cfg(any(windows, test))]
fn compute_windows_autostart_delay_ms(uptime_ms: u64) -> u64 {
    const TARGET_BOOT_UPTIME_MS: u64 = 35_000;
    const MIN_DELAY_MS: u64 = 15_000;
    const MAX_DELAY_MS: u64 = 25_000;
    TARGET_BOOT_UPTIME_MS
        .saturating_sub(uptime_ms)
        .clamp(MIN_DELAY_MS, MAX_DELAY_MS)
}

#[cfg(windows)]
fn windows_uptime_ms() -> u64 {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetTickCount64() -> u64;
    }
    unsafe { GetTickCount64() }
}

/// Windows 启动前环境加固（在创建任何后台线程与 WebView2 之前同步执行）：
/// 1. 将工作目录归一化到可执行文件所在目录（避免开机自启继承 `System32` 工作目录）；
/// 2. 自动修复旧版本写入注册表的 `\\?\` 启动路径并补齐 `--autostart`；
/// 3. 配置 WebView2 禁用 DirectComposition 视频叠加层（MPO），规避 AMD 驱动 0x117 TDR；
/// 4. 若为开机自启，等待显卡驱动、显示器链路与网卡初始化稳定后再创建 WebView2。
#[cfg(windows)]
fn prepare_windows_startup() {
    if let Ok(exe) = std::env::current_exe() {
        let clean = neardesk_core::autostart::strip_windows_verbatim_prefix(&exe.to_string_lossy());
        if let Some(dir) = std::path::Path::new(&clean).parent() {
            let _ = std::env::set_current_dir(dir);
        }
    }

    if let Err(err) = neardesk_core::autostart::sync_if_enabled() {
        tracing::warn!(error = %err, "同步 Windows 开机自启注册表项失败");
    }

    let existing_args = std::env::var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS").ok();
    let merged_args = merge_webview2_browser_args(existing_args.as_deref());
    std::env::set_var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", merged_args);

    let args: Vec<String> = std::env::args().collect();
    if is_windows_autostart_launch(&args) {
        let uptime_ms = windows_uptime_ms();
        let delay_ms = compute_windows_autostart_delay_ms(uptime_ms);
        tracing::info!(
            uptime_ms,
            delay_ms,
            "检测到 Windows 开机自启，等待显卡驱动与系统桌面稳定后再初始化界面"
        );
        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
    }
}

#[cfg(windows)]
pub(crate) fn apply_windows_rounded_corners(window: &tauri::WebviewWindow) {
    use windows_sys::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    };
    let Ok(hwnd) = window.hwnd() else {
        return;
    };
    let pref = DWMWCP_ROUND;
    unsafe {
        DwmSetWindowAttribute(
            hwnd.0,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            &pref as *const _ as _,
            std::mem::size_of_val(&pref) as u32,
        );
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    init_tracing();
    #[cfg(windows)]
    prepare_windows_startup();

    let engine = tauri::async_runtime::block_on(Engine::new(neardesk_core::system_name()));
    let engine = Arc::new(engine);
    #[cfg(not(target_os = "android"))]
    let screensaver = ScreensaverController::new(false, 180);

    let builder = tauri::Builder::default().manage(AppState {
        engine: engine.clone(),
        viewer_receiver: Mutex::new(FileReceiver::new(default_download_dir())),
        #[cfg(not(target_os = "android"))]
        screensaver: screensaver.clone(),
    });

    #[cfg(not(target_os = "android"))]
    let builder = builder.on_window_event(|window, event| {
        if window.label() == "main" {
            match event {
                tauri::WindowEvent::Focused(false) => {
                    let app = window.app_handle();
                    macos_helper::release_relative_mouse_mode(app);
                    macos_helper::set_synthetic_copy_guard(app, false);
                }
                tauri::WindowEvent::CloseRequested { .. } | tauri::WindowEvent::Destroyed => {
                    let app = window.app_handle();
                    neardesk_core::capture::restore_host_audio_if_muted();
                    macos_helper::release_relative_mouse_mode(app);
                    macos_helper::set_synthetic_copy_guard(app, false);
                    app.state::<AppState>().screensaver.on_host_stopped(app);
                    macos_helper::close_aux_windows(app);
                }
                _ => {}
            }
        }
    });

    builder
        .setup(move |app| {
            #[cfg(target_os = "macos")]
            {
                let menu = build_macos_menu(app.handle())?;
                app.set_menu(menu)?;
            }
            #[cfg(windows)]
            if let Some(window) = app.get_webview_window("main") {
                apply_windows_rounded_corners(&window);
            }
            let receive_root = commands::default_receive_dir(app.handle());
            if let Ok(mut rx) = app.state::<AppState>().viewer_receiver.lock() {
                rx.set_root(receive_root);
            }

            #[cfg(not(target_os = "android"))]
            {
                let saved = Settings::load(app.handle());
                screensaver.update_config(
                    app.handle(),
                    saved.screensaver_enabled,
                    saved.screensaver_timeout_secs,
                );
                screensaver.start_watchdog(app.handle().clone());

                let handle = app.handle().clone();
                let engine = engine.clone();
                let screensaver_ev = screensaver.clone();
                // 会话事件泵：把 Rust 侧的连接 / 统计 / 错误推给前端，并驱动被控端屏保状态。
                tauri::async_runtime::spawn(async move {
                    while let Some(event) = engine.next_event().await {
                        match &event {
                            SessionEvent::ClientConnected { .. } => {
                                screensaver_ev.on_client_connected();
                            }
                            SessionEvent::ClientDisconnected { .. } => {
                                screensaver_ev.on_client_disconnected(&handle);
                            }
                            _ => {}
                        }
                        let _ = handle.emit("neardesk-session", &event);
                    }
                });
            }

            #[cfg(target_os = "android")]
            let _ = &engine;

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_app_info,
            commands::local_info,
            commands::scan_peers,
            commands::start_host,
            commands::stop_host,
            commands::disconnect_host_client,
            commands::host_status,
            commands::list_displays,
            commands::load_settings,
            commands::save_settings,
            commands::open_system_settings,
            commands::get_macos_permissions,
            commands::reset_macos_permissions,
            commands::show_permission_drag_helper,
            commands::close_permission_drag_helper,
            commands::start_window_drag,
            commands::start_drag_app_bundle,
            commands::set_relative_mouse_mode,
            commands::set_synthetic_copy_guard,
            commands::reveal_app_in_finder,
            commands::relaunch_app,
            commands::broadcast_theme,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_webview2_mpo_safe_flag_without_duplication() {
        assert_eq!(
            merge_webview2_browser_args(None),
            "--disable-direct-composition-video-overlays"
        );
        assert_eq!(
            merge_webview2_browser_args(Some("  ")),
            "--disable-direct-composition-video-overlays"
        );
        assert_eq!(
            merge_webview2_browser_args(Some("--remote-debugging-port=9222")),
            "--remote-debugging-port=9222 --disable-direct-composition-video-overlays"
        );
        assert_eq!(
            merge_webview2_browser_args(Some(
                "--disable-direct-composition-video-overlays --lang=zh-CN"
            )),
            "--disable-direct-composition-video-overlays --lang=zh-CN"
        );
    }

    #[test]
    fn detects_windows_autostart_launch_from_flag_or_legacy_verbatim_path() {
        assert!(is_windows_autostart_launch([
            r"C:\Program Files\NearDesk\NearDesk.exe",
            "--autostart",
        ]));
        assert!(is_windows_autostart_launch([
            r"\\?\C:\Program Files\NearDesk\NearDesk.exe",
        ]));
        assert!(!is_windows_autostart_launch([
            r"C:\Program Files\NearDesk\NearDesk.exe",
        ]));
    }

    #[test]
    fn computes_bounded_windows_autostart_settle_delay() {
        assert_eq!(compute_windows_autostart_delay_ms(5_000), 25_000);
        assert_eq!(compute_windows_autostart_delay_ms(15_000), 20_000);
        assert_eq!(compute_windows_autostart_delay_ms(25_000), 15_000);
        assert_eq!(compute_windows_autostart_delay_ms(120_000), 15_000);
    }
}
