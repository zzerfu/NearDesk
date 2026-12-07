//! 前端可见的命令层。所有错误都转成字符串，前端直接展示 `message`。

use crate::settings::Settings;
use crate::AppState;
use neardesk_core::{capture, HostConfig, HostSnapshot, PeerView};
use serde::Serialize;
use std::time::Duration;
use tauri::{AppHandle, State};

#[derive(Debug, Serialize)]
pub struct AppInfo {
    pub name: String,
    pub os: String,
    pub arch: String,
    pub version: String,
    pub protocol_version: u16,
    pub local_ips: Vec<String>,
    pub hostname: String,
}

#[derive(Debug, Serialize)]
pub struct DisplayDto {
    pub id: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f32,
    pub is_primary: bool,
}

fn to_error(err: anyhow::Error) -> String {
    format!("{err:#}")
}

#[tauri::command]
pub fn get_app_info(app: AppHandle) -> AppInfo {
    let product = app.package_info().name.clone();
    AppInfo {
        name: product,
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        version: app.package_info().version.to_string(),
        protocol_version: neardesk_core::protocol_version(),
        local_ips: neardesk_core::net::local_ipv4_addresses(),
        hostname: neardesk_core::system_name(),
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
    state: State<'_, AppState>,
    config: HostConfig,
) -> Result<HostSnapshot, String> {
    state.engine.start_host(config).await.map_err(to_error)
}

#[tauri::command]
pub async fn stop_host(state: State<'_, AppState>) -> Result<HostSnapshot, String> {
    Ok(state.engine.stop_host().await)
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
    Settings::load(&app)
}

#[tauri::command]
pub fn save_settings(app: AppHandle, settings: Settings) -> Result<(), String> {
    settings.save(&app)
}

/// 打开系统的隐私设置页面，省得用户自己在一堆开关里翻。
#[tauri::command]
pub fn open_system_settings(kind: String) -> Result<(), String> {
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

    if std::env::consts::OS == "macos" {
        std::process::Command::new("open")
            .arg(target)
            .spawn()
            .map(|_| ())
            .map_err(|err| format!("打开系统设置失败：{err}"))
    } else {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", target])
            .spawn()
            .map(|_| ())
            .map_err(|err| format!("打开系统设置失败：{err}"))
    }
}

