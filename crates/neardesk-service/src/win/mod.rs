pub mod agent;
pub mod capture;
pub mod desktop;
pub mod scm;
pub mod service;

use anyhow::{Context, Result};
use std::ffi::c_void;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, LocalFree, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    CheckTokenMembership, CreateWellKnownSid, WinLocalSystemSid, PSECURITY_DESCRIPTOR,
    SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows_sys::Win32::System::Pipes::{
    CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;

/// SYSTEM (GA)、Administrators (GA)、本地交互式登录用户 (GRGW)。
pub const LOCAL_USER_PIPE_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)";

struct PipeSecurityDescriptor(PSECURITY_DESCRIPTOR);

impl Drop for PipeSecurityDescriptor {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}

pub fn create_sddl_pipe_instance(
    pipe_name: &str,
    is_first: bool,
    out_buffer_bytes: u32,
    in_buffer_bytes: u32,
    max_instances: u32,
) -> Result<OwnedHandle> {
    let sddl_wide = to_wide(LOCAL_USER_PIPE_SDDL);
    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_wide.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(last_os_error()).context("解析 Named Pipe SDDL 安全描述符失败");
    }
    let _sd_guard = PipeSecurityDescriptor(sd);

    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd,
        bInheritHandle: 0,
    };

    let pipe_wide = to_wide(pipe_name);
    let open_mode = if is_first {
        PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE
    } else {
        PIPE_ACCESS_DUPLEX
    };
    let pipe_mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;

    let handle = unsafe {
        CreateNamedPipeW(
            pipe_wide.as_ptr(),
            open_mode,
            pipe_mode,
            max_instances,
            out_buffer_bytes,
            in_buffer_bytes,
            0,
            &sa,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(last_os_error()).context("创建 Named Pipe 实例失败");
    }
    Ok(OwnedHandle(handle))
}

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
