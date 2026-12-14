//! 本地设置持久化：写到系统标准的应用配置目录，退出后仍然生效。

use neardesk_core::codec::VideoCodecPreference;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tauri::{AppHandle, Manager};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub port: u16,
    pub fps: u32,
    pub max_width: u32,
    pub jpeg_quality: u8,
    pub bitrate_kbps: u32,
    pub codec: VideoCodecPreference,
    pub token: String,
    pub swap_cmd_ctrl: bool,
    pub allow_input: bool,
    pub enable_audio: bool,
    pub display_id: Option<u32>,
    /// 自定义文件接收目录；为空表示使用系统「下载/NearDesk」。
    pub download_dir: String,
    /// 启动应用后自动开启被控服务。
    pub auto_start_host: bool,
    /// 开机自动启动 NearDesk。
    pub launch_on_startup: bool,
    /// 界面外观主题（默认跟随系统）。
    pub theme: ThemePreference,
    /// 是否开启被控端自动屏保（被控且超过设定时间无本地键鼠操作后自动开启黑底防烧屏屏保）。
    pub screensaver_enabled: bool,
    /// 被控端自动屏保等待时间（秒）。
    pub screensaver_timeout_secs: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            port: neardesk_core::protocol::CONTROL_PORT,
            fps: 60,
            max_width: 2560,
            jpeg_quality: 78,
            bitrate_kbps: 20_000,
            codec: VideoCodecPreference::Auto,
            token: String::new(),
            swap_cmd_ctrl: true,
            allow_input: true,
            enable_audio: true,
            display_id: None,
            download_dir: String::new(),
            auto_start_host: false,
            launch_on_startup: false,
            theme: ThemePreference::System,
            screensaver_enabled: false,
            screensaver_timeout_secs: 180,
        }
    }
}

impl Settings {
    /// 早期版本的 bundle identifier：升级后 `app_config_dir` 会变化，需要从旧目录迁移一次。
    const LEGACY_IDENTIFIERS: &'static [&'static str] = &["cn.neardesk.app"];

    fn path(app: &AppHandle) -> Result<PathBuf, String> {
        let dir = app
            .path()
            .app_config_dir()
            .map_err(|err| format!("无法定位配置目录：{err}"))?;
        Ok(dir.join("settings.json"))
    }

    /// 旧 bundle identifier 对应的设置文件路径（与当前配置目录同级）。
    fn legacy_paths(app: &AppHandle) -> Vec<PathBuf> {
        let Ok(dir) = app.path().app_config_dir() else {
            return Vec::new();
        };
        let Some(parent) = dir.parent() else {
            return Vec::new();
        };
        Self::LEGACY_IDENTIFIERS
            .iter()
            .map(|id| parent.join(id).join("settings.json"))
            .collect()
    }

    pub fn load(app: &AppHandle) -> Self {
        let Ok(path) = Self::path(app) else {
            return Self::default();
        };
        if let Ok(raw) = std::fs::read_to_string(&path) {
            return serde_json::from_str(&raw).unwrap_or_default();
        }
        // 首次以新 identifier 启动：尝试沿用旧版本的设置，并写入新目录。
        for legacy in Self::legacy_paths(app) {
            let Ok(raw) = std::fs::read_to_string(&legacy) else {
                continue;
            };
            let Ok(settings) = serde_json::from_str::<Self>(&raw) else {
                continue;
            };
            if let Err(err) = settings.save(app) {
                tracing::warn!(error = %err, "迁移旧版本设置失败");
            } else {
                tracing::info!(from = %legacy.display(), "已迁移旧版本的设置");
            }
            return settings;
        }
        Self::default()
    }

    pub fn save(&self, app: &AppHandle) -> Result<(), String> {
        let path = Self::path(app)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| format!("创建配置目录失败：{err}"))?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|err| format!("序列化设置失败：{err}"))?;
        std::fs::write(path, json).map_err(|err| format!("写入设置失败：{err}"))
    }
}
