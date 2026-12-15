//! 前端可见的命令层。所有错误都转成字符串，前端直接展示 `message`。

use crate::macos_helper::{self, MacosPermissionsStatus};
use crate::settings::Settings;
use crate::AppState;
use neardesk_core::input::{
    query_service_status, run_elevated_service_action, InputServiceStatus, ServiceAction,
};
use neardesk_core::protocol::ControlMessage;
use neardesk_core::{
    capture, default_download_dir, ChunkOutcome, HostConfig, HostSnapshot, OfferOutcome, PeerView,
};
use serde::Serialize;
use std::path::PathBuf;
use std::time::Duration;
use tauri::ipc::{InvokeBody, Request};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};

#[derive(Debug, Serialize)]
pub struct AppInfo {
    pub name: String,
    pub os: String,
    pub arch: String,
    pub version: String,
    pub protocol_version: u16,
    pub local_ips: Vec<String>,
    pub hostname: String,
    pub hw_encoder: Option<String>,
    pub screen_capture_granted: bool,
    pub accessibility_granted: bool,
    pub input_service: InputServiceStatus,
    pub default_download_dir: String,
}

#[derive(Debug, Serialize)]
pub struct DisplayDto {
    pub id: u32,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f32,
    pub is_primary: bool,
}

fn to_error(err: anyhow::Error) -> String {
    format!("{err:#}")
}

fn default_receive_dir(app: &AppHandle) -> PathBuf {
    app.path()
        .download_dir()
        .unwrap_or_else(|_| default_download_dir())
        .join("NearDesk")
}

fn resolve_receive_dir(app: &AppHandle, configured: Option<&str>) -> PathBuf {
    match configured.map(str::trim).filter(|s| !s.is_empty()) {
        Some(custom) => PathBuf::from(custom),
        None => {
            let settings = Settings::load(app);
            let saved = settings.download_dir.trim();
            if saved.is_empty() {
                default_receive_dir(app)
            } else {
                PathBuf::from(saved)
            }
        }
    }
}

#[tauri::command]
pub async fn get_app_info(app: AppHandle) -> AppInfo {
    let product = app.package_info().name.clone();
    let version = app.package_info().version.to_string();
    let hw_encoder = tokio::task::spawn_blocking(neardesk_core::codec::detected_h264_backend_name)
        .await
        .ok()
        .flatten()
        .map(str::to_string);
    let input_service = tokio::task::spawn_blocking(query_service_status)
        .await
        .unwrap_or_default();

    AppInfo {
        name: product,
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        version,
        protocol_version: neardesk_core::protocol_version(),
        local_ips: neardesk_core::net::local_ipv4_addresses(),
        hostname: neardesk_core::system_name(),
        hw_encoder,
        screen_capture_granted: capture::has_screen_capture_permission(),
        accessibility_granted: macos_helper::has_accessibility_permission(),
        input_service,
        default_download_dir: default_receive_dir(&app).to_string_lossy().into_owned(),
    }
}

#[tauri::command]
pub async fn local_info(state: State<'_, AppState>) -> Result<PeerView, String> {
    Ok(state.engine.local_info())
}

#[tauri::command]
pub async fn scan_peers(
    state: State<'_, AppState>,
    timeout_ms: Option<u64>,
) -> Result<Vec<PeerView>, String> {
    let timeout = Duration::from_millis(timeout_ms.unwrap_or(1200).clamp(200, 5000));
    state.engine.scan_peers(timeout).await.map_err(to_error)
}

#[tauri::command]
pub async fn start_host(
    app: AppHandle,
    state: State<'_, AppState>,
    mut config: HostConfig,
) -> Result<HostSnapshot, String> {
    if config
        .receive_dir
        .as_deref()
        .map(str::trim)
        .is_none_or(str::is_empty)
    {
        config.receive_dir = Some(
            resolve_receive_dir(&app, None)
                .to_string_lossy()
                .into_owned(),
        );
    }
    state.engine.start_host(config).await.map_err(to_error)
}

#[tauri::command]
pub async fn stop_host(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<HostSnapshot, String> {
    state.screensaver.on_host_stopped(&app);
    Ok(state.engine.stop_host().await)
}

#[tauri::command]
pub async fn disconnect_host_client(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<HostSnapshot, String> {
    state.screensaver.on_client_disconnected(&app);
    state.engine.disconnect_client().await.map_err(to_error)
}

#[tauri::command]
pub async fn host_status(state: State<'_, AppState>) -> Result<HostSnapshot, String> {
    Ok(state.engine.snapshot())
}

#[tauri::command]
pub async fn list_displays(state: State<'_, AppState>) -> Result<Vec<DisplayDto>, String> {
    let displays = state
        .engine
        .list_displays()
        .await
        .map_err(to_error)?
        .into_iter()
        .map(|display: capture::DisplayInfo| DisplayDto {
            id: display.id,
            name: display.name,
            x: display.x,
            y: display.y,
            width: display.width,
            height: display.height,
            scale_factor: display.scale_factor,
            is_primary: display.is_primary,
        })
        .collect();
    Ok(displays)
}

#[tauri::command]
pub fn load_settings(app: AppHandle) -> Settings {
    let mut settings = Settings::load(&app);
    if neardesk_core::autostart::is_supported() {
        settings.launch_on_startup = neardesk_core::autostart::is_enabled();
    }
    settings
}

#[tauri::command]
pub fn save_settings(
    app: AppHandle,
    state: State<'_, AppState>,
    settings: Settings,
) -> Result<(), String> {
    if neardesk_core::autostart::is_supported() {
        neardesk_core::autostart::set_enabled(settings.launch_on_startup).map_err(to_error)?;
    }
    settings.save(&app)?;
    state.screensaver.update_config(
        &app,
        settings.screensaver_enabled,
        settings.screensaver_timeout_secs,
    );
    Ok(())
}

#[tauri::command]
pub async fn get_input_service_status() -> InputServiceStatus {
    tokio::task::spawn_blocking(query_service_status)
        .await
        .unwrap_or_default()
}

#[tauri::command]
pub async fn install_input_service() -> Result<InputServiceStatus, String> {
    tokio::task::spawn_blocking(|| run_elevated_service_action(ServiceAction::InstallAndStart))
        .await
        .map_err(|err| format!("安装输入服务任务失败：{err}"))?
        .map_err(to_error)
}

#[tauri::command]
pub async fn start_input_service() -> Result<InputServiceStatus, String> {
    tokio::task::spawn_blocking(|| run_elevated_service_action(ServiceAction::Start))
        .await
        .map_err(|err| format!("启动输入服务任务失败：{err}"))?
        .map_err(to_error)
}

#[tauri::command]
pub async fn stop_input_service() -> Result<InputServiceStatus, String> {
    tokio::task::spawn_blocking(|| run_elevated_service_action(ServiceAction::Stop))
        .await
        .map_err(|err| format!("停止输入服务任务失败：{err}"))?
        .map_err(to_error)
}

/// 打开系统的隐私设置页面，并在 macOS 上自动于设置窗口下方弹出可拖动浮窗，方便把软件直接拖入列表。
#[tauri::command]
pub async fn open_system_settings(app: AppHandle, kind: String) -> Result<(), String> {
    let target = match (std::env::consts::OS, kind.as_str()) {
        ("macos", "screen") => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
        }
        ("macos", "accessibility") => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
        }
        ("windows", _) => "ms-settings:privacy",
        _ => return Err("当前平台不支持跳转到隐私设置".to_string()),
    };

    #[cfg(target_os = "macos")]
    {
        if kind == "screen" {
            let _ = capture::request_screen_capture_permission();
        } else if kind == "accessibility" {
            let _ = macos_helper::request_accessibility_permission();
        }
        std::process::Command::new("open")
            .arg(target)
            .spawn()
            .map_err(|err| format!("打开系统设置失败：{err}"))?;
        let _ = macos_helper::show_permission_drag_helper(&app, &kind);
        let status = macos_helper::query_macos_permissions();
        let _ = app.emit("neardesk-permissions-changed", &status);
        Ok(())
    }

    #[cfg(windows)]
    {
        let _ = app;
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("cmd")
            .args(["/C", "start", "", target])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map(|_| ())
            .map_err(|err| format!("打开系统设置失败：{err}"))
    }

    #[cfg(all(not(target_os = "macos"), not(windows)))]
    {
        let _ = (app, target);
        Err("当前平台不支持跳转到隐私设置".to_string())
    }
}

#[tauri::command]
pub fn get_macos_permissions(app: AppHandle) -> MacosPermissionsStatus {
    let status = macos_helper::query_macos_permissions();
    let _ = app.emit("neardesk-permissions-changed", &status);
    status
}

#[tauri::command]
pub async fn reset_macos_permissions(
    app: AppHandle,
    kind: Option<String>,
) -> Result<MacosPermissionsStatus, String> {
    tokio::task::spawn_blocking(move || macos_helper::reset_macos_permissions(&app, kind.as_deref()))
        .await
        .map_err(|err| format!("清理旧授权记录任务失败：{err}"))?
}

#[tauri::command]
pub async fn open_permissions_window(app: AppHandle) -> Result<(), String> {
    tokio::task::spawn_blocking(move || macos_helper::open_permissions_window(&app))
        .await
        .map_err(|err| format!("打开系统权限管理窗口任务失败：{err}"))?
}

#[tauri::command]
pub async fn open_settings_window(app: AppHandle) -> Result<(), String> {
    tokio::task::spawn_blocking(move || macos_helper::open_settings_window(&app))
        .await
        .map_err(|err| format!("打开设置窗口任务失败：{err}"))?
}

#[tauri::command]
pub async fn open_transfers_window(app: AppHandle) -> Result<(), String> {
    tokio::task::spawn_blocking(move || macos_helper::open_transfers_window(&app))
        .await
        .map_err(|err| format!("打开文件传输窗口任务失败：{err}"))?
}

#[tauri::command]
pub fn broadcast_settings_saved(app: AppHandle, settings: Settings) {
    let _ = app.emit("neardesk-settings-saved", settings);
}

#[tauri::command]
pub fn broadcast_transfers_event(
    app: AppHandle,
    event_name: String,
    payload: serde_json::Value,
) -> Result<(), String> {
    match event_name.as_str() {
        "neardesk-transfers-request-sync"
        | "neardesk-transfers-sync"
        | "neardesk-transfers-window-batches"
        | "neardesk-transfers-cancel-main"
        | "neardesk-transfers-clear-texts" => {
            let _ = app.emit(&event_name, payload);
            Ok(())
        }
        _ => Err(format!("不支持的跨窗口事件：{event_name}")),
    }
}

#[tauri::command]
pub async fn show_permission_drag_helper(
    app: AppHandle,
    kind: Option<String>,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        macos_helper::show_permission_drag_helper(&app, kind.as_deref().unwrap_or("screen"))
    })
    .await
    .map_err(|err| format!("打开拖拽添加浮窗任务失败：{err}"))?
}

#[tauri::command]
pub async fn close_permission_drag_helper(app: AppHandle) {
    macos_helper::close_permission_drag_helper(&app);
}

#[tauri::command]
pub async fn start_window_drag(window: WebviewWindow) -> Result<(), String> {
    macos_helper::start_window_drag(&window)
}

#[tauri::command]
pub async fn start_drag_app_bundle(window: WebviewWindow) -> Result<(), String> {
    macos_helper::start_drag_app_bundle(&window)
}

#[tauri::command]
pub async fn set_relative_mouse_mode(
    window: WebviewWindow,
    enabled: bool,
    anchor_x: Option<f64>,
    anchor_y: Option<f64>,
) -> Result<bool, String> {
    macos_helper::set_relative_mouse_mode(&window, enabled, anchor_x, anchor_y)
}

#[tauri::command]
pub fn reveal_app_in_finder() -> Result<String, String> {
    macos_helper::reveal_app_in_finder()
}

#[tauri::command]
pub fn relaunch_app(app: AppHandle) {
    app.restart();
}

#[tauri::command]
pub fn broadcast_theme(app: AppHandle, theme: String) {
    let _ = app.emit("neardesk-theme-changed", theme);
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OfferOutcomeDto {
    Accepted,
    Completed { saved_path: String },
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChunkOutcomeDto {
    Progress {
        received_bytes: u64,
        should_ack: bool,
    },
    Completed {
        saved_path: String,
        total_bytes: u64,
    },
}

fn parse_chunk_headers(req: &Request<'_>) -> Result<(u32, u64, bool, Vec<u8>), String> {
    let InvokeBody::Raw(bytes) = req.body() else {
        return Err("期望二进制文件分片载荷".to_string());
    };
    let headers = req.headers();
    let transfer_id: u32 = headers
        .get("x-transfer-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| "缺少或非法请求头 x-transfer-id".to_string())?;
    let offset: u64 = headers
        .get("x-offset")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| "缺少或非法请求头 x-offset".to_string())?;
    let eof = headers
        .get("x-eof")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s == "1" || s.eq_ignore_ascii_case("true"));
    Ok((transfer_id, offset, eof, bytes.clone()))
}

#[tauri::command]
pub fn open_receive_dir(app: AppHandle, path: Option<String>) -> Result<String, String> {
    let dir = resolve_receive_dir(&app, path.as_deref());
    std::fs::create_dir_all(&dir).map_err(|err| format!("创建接收目录失败：{err}"))?;

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&dir)
            .spawn()
            .map_err(|err| format!("打开目录失败：{err}"))?;
    }
    #[cfg(windows)]
    {
        std::process::Command::new("explorer")
            .arg(&dir)
            .spawn()
            .map_err(|err| format!("打开目录失败：{err}"))?;
    }
    #[cfg(all(not(target_os = "macos"), not(windows)))]
    {
        std::process::Command::new("xdg-open")
            .arg(&dir)
            .spawn()
            .map_err(|err| format!("打开目录失败：{err}"))?;
    }

    Ok(dir.to_string_lossy().into_owned())
}

#[tauri::command]
pub fn viewer_file_offer(
    app: AppHandle,
    state: State<'_, AppState>,
    transfer_id: u32,
    path: String,
    size: u64,
    is_dir: bool,
    receive_dir: Option<String>,
) -> Result<OfferOutcomeDto, String> {
    let root = resolve_receive_dir(&app, receive_dir.as_deref());
    let mut rx = state
        .viewer_receiver
        .lock()
        .map_err(|_| "文件接收状态锁异常".to_string())?;
    if rx.root() != root {
        rx.set_root(root);
    }
    match rx
        .offer(transfer_id, &path, size, is_dir)
        .map_err(to_error)?
    {
        OfferOutcome::Accepted => Ok(OfferOutcomeDto::Accepted),
        OfferOutcome::Completed { saved_path } => Ok(OfferOutcomeDto::Completed { saved_path }),
    }
}

#[tauri::command]
pub fn viewer_file_chunk(
    state: State<'_, AppState>,
    req: Request<'_>,
) -> Result<ChunkOutcomeDto, String> {
    let (transfer_id, offset, eof, bytes) = parse_chunk_headers(&req)?;
    let mut rx = state
        .viewer_receiver
        .lock()
        .map_err(|_| "文件接收状态锁异常".to_string())?;
    match rx
        .write_chunk(transfer_id, offset, &bytes, eof)
        .map_err(to_error)?
    {
        ChunkOutcome::Progress {
            received_bytes,
            should_ack,
        } => Ok(ChunkOutcomeDto::Progress {
            received_bytes,
            should_ack,
        }),
        ChunkOutcome::Completed {
            saved_path,
            total_bytes,
        } => Ok(ChunkOutcomeDto::Completed {
            saved_path,
            total_bytes,
        }),
    }
}

#[tauri::command]
pub fn viewer_file_cancel(state: State<'_, AppState>, transfer_id: u32) -> Result<(), String> {
    let mut rx = state
        .viewer_receiver
        .lock()
        .map_err(|_| "文件接收状态锁异常".to_string())?;
    rx.cancel(transfer_id);
    Ok(())
}

#[tauri::command]
pub fn viewer_file_reset(state: State<'_, AppState>) -> Result<(), String> {
    let mut rx = state
        .viewer_receiver
        .lock()
        .map_err(|_| "文件接收状态锁异常".to_string())?;
    rx.clear();
    Ok(())
}

#[tauri::command]
pub async fn host_send_file_control(
    state: State<'_, AppState>,
    message: ControlMessage,
) -> Result<(), String> {
    state.engine.send_control(message).await.map_err(to_error)
}

#[tauri::command]
pub async fn host_send_file_chunk(
    state: State<'_, AppState>,
    req: Request<'_>,
) -> Result<(), String> {
    let (transfer_id, offset, eof, bytes) = parse_chunk_headers(&req)?;
    state
        .engine
        .send_file_chunk(transfer_id, offset, eof, bytes)
        .await
        .map_err(to_error)
}
