//! 服务与代理日志初始化。
//!
//! 后台服务 / 会话代理没有控制台，日志写入 `%ProgramData%\NearDesk\service.log`（启动超过 2 MiB 自动截断）。
//! 命令行管理子命令（`install`/`uninstall`/`start`/`stop`/`status`）输出到 stderr。

use std::fs::{self, OpenOptions};
use std::path::PathBuf;
use std::sync::Mutex;
use tracing_subscriber::EnvFilter;

const MAX_LOG_SIZE_BYTES: u64 = 2 * 1024 * 1024;

#[cfg(windows)]
fn service_log_path() -> Option<PathBuf> {
    let base = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    Some(base.join("NearDesk").join("service.log"))
}

#[cfg(not(windows))]
fn service_log_path() -> Option<PathBuf> {
    None
}

pub fn init_logging(to_file: bool) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info"));

    if to_file {
        if let Some(path) = service_log_path() {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Ok(meta) = fs::metadata(&path) {
                if meta.len() > MAX_LOG_SIZE_BYTES {
                    let _ = fs::write(&path, b"");
                }
            }
            if let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) {
                let _ = tracing_subscriber::fmt()
                    .with_env_filter(filter)
                    .with_ansi(false)
                    .with_target(false)
                    .with_writer(Mutex::new(file))
                    .try_init();
                return;
            }
        }
    }

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}
