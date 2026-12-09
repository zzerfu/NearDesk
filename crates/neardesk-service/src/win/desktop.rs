//! Windows 桌面（Desktop）切换与 Per-Monitor V2 DPI 感知配置。
//!
//! 1. `enigo` 通过 `GetSystemMetrics` 获取虚拟桌面尺寸；只有启用 Per-Monitor V2 DPI 感知，
//!    服务代理看到的屏幕坐标才与物理像素 1:1 对齐。
//! 2. 弹出 UAC 提权对话框或切到锁屏界面时，输入桌面会从 `Default` 切换到 `Winlogon`；
//!    注入线程通过 `OpenInputDesktop` + `SetThreadDesktop` 动态跟随当前输入桌面。

use super::last_os_error;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::time::{Duration, Instant};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop, HDESK, UOI_NAME,
};
use windows_sys::Win32::System::SystemServices::MAXIMUM_ALLOWED;
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SetProcessDPIAware;

/// READOBJECTS | CREATEWINDOW | CREATEMENU | HOOKCONTROL | JOURNALRECORD | JOURNALPLAYBACK | ENUMERATE | WRITEOBJECTS | SWITCHDESKTOP
const DESKTOP_SWITCH_RIGHTS: u32 = 0x01FF;

pub fn enable_per_monitor_v2_dpi() {
    let ok = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    if ok == 0 {
        unsafe {
            SetProcessDPIAware();
        }
    }
}

pub struct InputDesktopSwitcher {
    current: HDESK,
    current_name: String,
    last_checked: Instant,
}

impl InputDesktopSwitcher {
    pub fn new() -> Self {
        Self {
            current: null_mut(),
            current_name: String::new(),
            last_checked: Instant::now() - Duration::from_secs(10),
        }
    }

    /// 节流检查当前输入桌面；若名称与线程当前桌面不同（如切到 UAC `Winlogon`），立即切换。
    pub fn ensure_input_desktop(&mut self, force: bool) {
        if !force && self.last_checked.elapsed() < Duration::from_millis(30) {
            return;
        }
        self.last_checked = Instant::now();

        let mut desktop = unsafe { OpenInputDesktop(0, 0, DESKTOP_SWITCH_RIGHTS) };
        if desktop.is_null() {
            desktop = unsafe { OpenInputDesktop(0, 0, MAXIMUM_ALLOWED) };
        }
        if desktop.is_null() {
            tracing::warn!(error = %last_os_error(), "OpenInputDesktop 失败");
            return;
        }

        let name = read_desktop_name(desktop);
        if !name.is_empty() && name == self.current_name && !self.current.is_null() {
            unsafe {
                CloseDesktop(desktop);
            }
            return;
        }

        if unsafe { SetThreadDesktop(desktop) } != 0 {
            if !self.current.is_null() {
                unsafe {
                    CloseDesktop(self.current);
                }
            }
            self.current = desktop;
            tracing::info!(desktop = %name, "线程已切换到当前输入桌面");
            self.current_name = name;
        } else {
            tracing::warn!(
                desktop = %name,
                error = %last_os_error(),
                "SetThreadDesktop 切换桌面失败"
            );
            unsafe {
                CloseDesktop(desktop);
            }
        }
    }
}

impl Drop for InputDesktopSwitcher {
    fn drop(&mut self) {
        if !self.current.is_null() {
            unsafe {
                CloseDesktop(self.current);
            }
            self.current = null_mut();
        }
    }
}

fn read_desktop_name(desktop: HDESK) -> String {
    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    let ok = unsafe {
        GetUserObjectInformationW(
            desktop.cast::<c_void>(),
            UOI_NAME as i32,
            buf.as_mut_ptr().cast::<c_void>(),
            (buf.len() * std::mem::size_of::<u16>()) as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return String::new();
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}
