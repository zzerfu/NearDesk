pub mod agent;
pub mod desktop;
pub mod scm;
pub mod service;

use anyhow::{Context, Result};
use std::ffi::c_void;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::{
    CheckTokenMembership, CreateWellKnownSid, WinLocalSystemSid, SECURITY_MAX_SID_SIZE,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;

/// 自动释放 Win32 `HANDLE` 的 RAII 包装。
pub struct OwnedHandle(pub HANDLE);

unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    pub fn as_raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

pub fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn last_os_error() -> std::io::Error {
    std::io::Error::from_raw_os_error(unsafe { GetLastError() } as i32)
}

pub fn current_session_id() -> Result<u32> {
    let mut session_id = 0u32;
    let ok = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session_id) };
    if ok == 0 {
        return Err(last_os_error()).context("ProcessIdToSessionId 调用失败");
    }
    Ok(session_id)
}

pub fn is_running_as_system() -> bool {
    let mut sid_buf = [0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut sid_size = sid_buf.len() as u32;
    let ok = unsafe {
        CreateWellKnownSid(
            WinLocalSystemSid,
            null_mut(),
            sid_buf.as_mut_ptr().cast::<c_void>(),
            &mut sid_size,
        )
    };
    if ok == 0 {
        return false;
    }
    let mut is_member = 0i32;
    let checked = unsafe {
        CheckTokenMembership(
            null_mut(),
            sid_buf.as_mut_ptr().cast::<c_void>(),
            &mut is_member,
        )
    };
    checked != 0 && is_member != 0
}
