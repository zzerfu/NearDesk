//! 跨平台开机自启管理（macOS LaunchAgent / Windows 注册表 Run 项）。

use anyhow::{Context, Result};

/// macOS LaunchAgent 标识与 Windows 启动项名称。
pub const LAUNCH_AGENT_LABEL: &str = "com.zzerfu.neardesk";
pub const WIN_RUN_VALUE_NAME: &str = "NearDesk";
/// Windows 开机自启时附加的命令行标记，用于识别自启场景并延迟初始化图形与网络模块。
pub const AUTOSTART_ARG: &str = "--autostart";

/// 早期版本使用过的 bundle identifier 派生的 LaunchAgent 标识，升级后需要清理，
/// 否则旧 plist 仍会在开机时拉起应用。
pub const LEGACY_LAUNCH_AGENT_LABELS: &[&str] = &["cn.neardesk.app"];

/// 当前平台是否支持开机自启。
pub fn is_supported() -> bool {
    cfg!(any(target_os = "macos", windows))
}

/// 查询当前是否已开启开机自启。
pub fn is_enabled() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::is_enabled()
    }
    #[cfg(windows)]
    {
        windows_impl::is_enabled()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        false
    }
}

/// 启用或禁用当前用户的开机自启。
pub fn set_enabled(enabled: bool) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        macos::set_enabled(enabled)
    }
    #[cfg(windows)]
    {
        windows_impl::set_enabled(enabled)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = enabled;
        Ok(())
    }
}

/// 若当前已启用开机自启，则校验并按最新格式同步启动项（自动修复旧版本写入的 `\\?\` 路径并补齐 `--autostart`）。
pub fn sync_if_enabled() -> Result<()> {
    #[cfg(windows)]
    {
        windows_impl::sync_if_enabled()
    }
    #[cfg(not(windows))]
    {
        Ok(())
    }
}

/// 去除 Windows `Path::canonicalize()` 附加的 `\\?\` / `\\?\UNC\` 扩展路径前缀。
///
/// 将 `\\?\C:\Program Files\...` 直接写入注册表 `Run` 项或传给 WebView2 / Shell 组件
/// 可能导致路径解析异常或应用自启失败。
pub fn strip_windows_verbatim_prefix(path: &str) -> String {
    if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path.to_string()
    }
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// 生成 macOS LaunchAgent `.plist` 配置文本。
pub fn render_launch_agent_plist(label: &str, exe_path: &str) -> String {
    let escaped_label = xml_escape(label);
    let escaped_exe = xml_escape(exe_path);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{escaped_label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{escaped_exe}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <false/>
  <key>ProcessType</key>
  <string>Interactive</string>
</dict>
</plist>
"#
    )
}

/// 生成写入 Windows 注册表 `Run` 值的命令行：
/// 去除 `\\?\` 扩展前缀、用双引号包裹路径以兼容空格，并附带 `--autostart` 标记。
pub fn format_windows_run_command(exe_path: &str) -> String {
    let trimmed = exe_path.trim().trim_matches('"');
    let clean = strip_windows_verbatim_prefix(trimmed);
    format!("\"{clean}\" {AUTOSTART_ARG}")
}

fn current_exe_string() -> Result<String> {
    let exe = std::env::current_exe().context("无法获取当前可执行文件路径")?;
    let resolved = exe.canonicalize().unwrap_or(exe);
    let text = resolved.to_string_lossy().into_owned();
    #[cfg(windows)]
    {
        Ok(strip_windows_verbatim_prefix(&text))
    }
    #[cfg(not(windows))]
    {
        Ok(text)
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::io::ErrorKind;
    use std::path::PathBuf;

    fn plist_path() -> Result<PathBuf> {
        launch_agents_dir().map(|dir| dir.join(format!("{LAUNCH_AGENT_LABEL}.plist")))
    }

    fn launch_agents_dir() -> Result<PathBuf> {
        let home = std::env::var_os("HOME").context("无法定位用户主目录 HOME")?;
        Ok(PathBuf::from(home).join("Library").join("LaunchAgents"))
    }

    /// 清理旧 bundle identifier 留下的 LaunchAgent 配置（忽略不存在的情况）。
    fn remove_legacy_plists() {
        let Ok(dir) = launch_agents_dir() else {
            return;
        };
        for label in LEGACY_LAUNCH_AGENT_LABELS {
            let path = dir.join(format!("{label}.plist"));
            match std::fs::remove_file(&path) {
                Ok(()) => tracing::info!(path = %path.display(), "已清理旧的开机自启配置"),
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "清理旧的开机自启配置失败"
                ),
            }
        }
    }

    pub fn is_enabled() -> bool {
        plist_path().is_ok_and(|path| path.is_file())
    }

    pub fn set_enabled(enabled: bool) -> Result<()> {
        let path = plist_path()?;
        remove_legacy_plists();
        if enabled {
            let exe = current_exe_string()?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("创建 LaunchAgents 目录失败：{}", parent.display()))?;
            }
            let plist = render_launch_agent_plist(LAUNCH_AGENT_LABEL, &exe);
            std::fs::write(&path, plist)
                .with_context(|| format!("写入开机自启配置失败：{}", path.display()))?;
        } else {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("移除开机自启配置失败：{}", path.display()));
                }
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE,
        REG_SZ, REG_VALUE_TYPE,
    };

    const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

    struct RegKey(HKEY);

    impl Drop for RegKey {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    RegCloseKey(self.0);
                }
            }
        }
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn open_run_key(sam: u32) -> Result<RegKey> {
        let subkey = to_wide(RUN_SUBKEY);
        let mut hkey: HKEY = null_mut();
        let status = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, sam, &mut hkey) };
        if status != ERROR_SUCCESS {
            anyhow::bail!("打开注册表开机启动项失败（错误码 {status}）");
        }
        Ok(RegKey(hkey))
    }

    fn create_or_open_run_key(sam: u32) -> Result<RegKey> {
        let subkey = to_wide(RUN_SUBKEY);
        let mut hkey: HKEY = null_mut();
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                null(),
                REG_OPTION_NON_VOLATILE,
                sam,
                null(),
                &mut hkey,
                null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            anyhow::bail!("打开或创建注册表开机启动项失败（错误码 {status}）");
        }
        Ok(RegKey(hkey))
    }

    fn read_run_command() -> Option<String> {
        let key = open_run_key(KEY_READ).ok()?;
        let value_name = to_wide(WIN_RUN_VALUE_NAME);
        let mut value_type: REG_VALUE_TYPE = 0;
        let mut byte_len: u32 = 0;
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                value_name.as_ptr(),
                null(),
                &mut value_type,
                null_mut(),
                &mut byte_len,
            )
        };
        if status != ERROR_SUCCESS || value_type != REG_SZ || byte_len < 2 {
            return None;
        }
        let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
        let mut actual_len = (buf.len() * std::mem::size_of::<u16>()) as u32;
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                value_name.as_ptr(),
                null(),
                &mut value_type,
                buf.as_mut_ptr().cast::<u8>(),
                &mut actual_len,
            )
        };
        if status != ERROR_SUCCESS || value_type != REG_SZ {
            return None;
        }
        let u16_len = ((actual_len as usize) / 2).min(buf.len());
        let slice = &buf[..u16_len];
        let trimmed = match slice.iter().position(|&c| c == 0) {
            Some(nul) => &slice[..nul],
            None => slice,
        };
        let value = String::from_utf16_lossy(trimmed);
        (!value.trim().is_empty()).then_some(value)
    }

    pub fn is_enabled() -> bool {
        read_run_command().is_some()
    }

    pub fn sync_if_enabled() -> Result<()> {
        let Some(existing) = read_run_command() else {
            return Ok(());
        };
        let exe = current_exe_string()?;
        let expected = format_windows_run_command(&exe);
        if existing != expected {
            set_enabled(true)?;
            tracing::info!(
                old = %existing,
                new = %expected,
                "已自动更新 Windows 开机自启注册表项"
            );
        }
        Ok(())
    }

    pub fn set_enabled(enabled: bool) -> Result<()> {
        let value_name = to_wide(WIN_RUN_VALUE_NAME);
        if enabled {
            let key = create_or_open_run_key(KEY_WRITE)?;
            let exe = current_exe_string()?;
            let command = format_windows_run_command(&exe);
            let wide = to_wide(&command);
            let byte_len = (wide.len() * std::mem::size_of::<u16>()) as u32;
            let status = unsafe {
                RegSetValueExW(
                    key.0,
                    value_name.as_ptr(),
                    0,
                    REG_SZ,
                    wide.as_ptr().cast::<u8>(),
                    byte_len,
                )
            };
            if status != ERROR_SUCCESS {
                anyhow::bail!("写入注册表开机启动项失败（错误码 {status}）");
            }
        } else {
            let Ok(key) = open_run_key(KEY_WRITE) else {
                return Ok(());
            };
            let status = unsafe { RegDeleteValueW(key.0, value_name.as_ptr()) };
            if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
                anyhow::bail!("删除注册表开机启动项失败（错误码 {status}）");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_escaped_launch_agent_plist() {
        let plist = render_launch_agent_plist(
            LAUNCH_AGENT_LABEL,
            "/Applications/Near & Desk/Contents/MacOS/NearDesk<1>",
        );
        assert!(plist.contains(&format!("<string>{LAUNCH_AGENT_LABEL}</string>")));
        assert!(plist.contains("Near &amp; Desk"));
        assert!(plist.contains("NearDesk&lt;1&gt;"));
        assert!(plist.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert!(plist.contains("<key>KeepAlive</key>\n  <false/>"));
    }

    #[test]
    fn launch_agent_label_matches_current_bundle_identifier() {
        assert_eq!(LAUNCH_AGENT_LABEL, "com.zzerfu.neardesk");
        assert!(
            !LEGACY_LAUNCH_AGENT_LABELS.contains(&LAUNCH_AGENT_LABEL),
            "旧标识列表不应包含当前标识，否则会误删现用配置"
        );
    }

    #[test]
    fn strips_windows_verbatim_prefixes() {
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\C:\Program Files\NearDesk\NearDesk.exe"),
            r"C:\Program Files\NearDesk\NearDesk.exe"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\UNC\server\share\NearDesk.exe"),
            r"\\server\share\NearDesk.exe"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"C:\NearDesk\NearDesk.exe"),
            r"C:\NearDesk\NearDesk.exe"
        );
    }

    #[test]
    fn formats_windows_run_command_with_quotes_and_autostart_arg() {
        assert_eq!(
            format_windows_run_command(r"C:\Program Files\NearDesk\NearDesk.exe"),
            r#""C:\Program Files\NearDesk\NearDesk.exe" --autostart"#
        );
        assert_eq!(
            format_windows_run_command(r#"  "\\?\D:\NearDesk.exe"  "#),
            r#""D:\NearDesk.exe" --autostart"#
        );
    }
}
