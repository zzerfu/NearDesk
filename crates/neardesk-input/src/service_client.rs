//! Windows 系统服务（`NearDeskInput`）客户端与提权管理接口。
//!
//! 非 Windows 平台提供空实现，保证跨平台 API 对齐且零编译开销。

#[cfg(windows)]
use crate::ipc::{
    read_frame, write_frame, ServiceRequest, ServiceResponse, IPC_PROTOCOL_VERSION, PIPE_NAME,
    SERVICE_NAME,
};
use crate::ipc::InputServiceStatus;
use anyhow::Result;
#[cfg(windows)]
use anyhow::{anyhow, Context};
use anyhow::bail;
#[cfg(windows)]
use neardesk_protocol::{InputEvent, ScreenInfo};
use std::path::PathBuf;

/// 可通过 UAC 提权执行的系统服务管理动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceAction {
    InstallAndStart,
    Start,
    Stop,
    Uninstall,
}

impl ServiceAction {
    #[cfg(windows)]
    fn cli_args(self) -> &'static str {
        match self {
            ServiceAction::InstallAndStart => "install --start",
            ServiceAction::Start => "start",
            ServiceAction::Stop => "stop",
            ServiceAction::Uninstall => "uninstall",
        }
    }

    #[cfg(windows)]
    fn label(self) -> &'static str {
        match self {
            ServiceAction::InstallAndStart => "安装并启动输入服务",
            ServiceAction::Start => "启动输入服务",
            ServiceAction::Stop => "停止输入服务",
            ServiceAction::Uninstall => "卸载输入服务",
        }
    }
}

/// 定位 `neardesk-service.exe`（位于桌面端同目录或 Tauri sidecar 目录）。
pub fn locate_service_binary() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe().ok()?;
        let dir = exe.parent()?;
        let candidates = [
            dir.join("neardesk-service.exe"),
            dir.join("binaries").join("neardesk-service.exe"),
            dir.join("neardesk-service-x86_64-pc-windows-msvc.exe"),
            dir.join("neardesk-service-aarch64-pc-windows-msvc.exe"),
        ];
        candidates.into_iter().find(|path| path.is_file())
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// 查询当前系统输入服务状态。非 Windows 平台返回 `supported = false`。
pub fn query_service_status() -> InputServiceStatus {
    #[cfg(windows)]
    {
        windows_impl::query_service_status()
    }
    #[cfg(not(windows))]
    {
        InputServiceStatus::default()
    }
}

/// 通过 UAC (`ShellExecuteExW("runas")`) 执行服务安装/启动/停止/卸载，并返回最新状态。
pub fn run_elevated_service_action(action: ServiceAction) -> Result<InputServiceStatus> {
    #[cfg(windows)]
    {
        windows_impl::run_elevated_service_action(action)
    }
    #[cfg(not(windows))]
    {
        let _ = action;
        bail!("仅 Windows 平台支持系统输入服务")
    }
}

#[cfg(windows)]
pub use windows_impl::ServiceInputClient;

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::ffi::c_void;
    use std::fs::File;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::ptr::{null, null_mut};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_CANCELLED, ERROR_PIPE_BUSY, GENERIC_READ, GENERIC_WRITE,
        HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
    use windows_sys::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, SC_HANDLE,
        SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO, SERVICE_QUERY_STATUS, SERVICE_RUNNING,
        SERVICE_STATUS_PROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetExitCodeProcess, OpenProcessToken, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    fn to_wide_str(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn to_wide_os(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    /// 连接到当前会话 SYSTEM 输入代理的 Named Pipe 客户端。
    pub struct ServiceInputClient {
        pipe: File,
    }

    impl ServiceInputClient {
        /// 连接 `\\.\pipe\neardesk-input-v1`。
        pub fn connect(timeout_ms: u32) -> Result<Self> {
            let pipe_wide = to_wide_str(PIPE_NAME);
            let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms.max(50)));

            loop {
                let handle = unsafe {
                    CreateFileW(
                        pipe_wide.as_ptr(),
                        GENERIC_READ | GENERIC_WRITE,
                        0,
                        null(),
                        OPEN_EXISTING,
                        FILE_ATTRIBUTE_NORMAL,
                        null_mut(),
                    )
                };

                if handle != INVALID_HANDLE_VALUE {
                    // SAFETY: CreateFileW 返回了独占的合法系统句柄，交由 File 接管生命周期。
                    let file = unsafe { File::from_raw_handle(handle as *mut c_void) };
                    return Ok(Self { pipe: file });
                }

                let err = unsafe { GetLastError() };
                if err == ERROR_PIPE_BUSY {
                    let remaining = deadline
                        .saturating_duration_since(Instant::now())
                        .as_millis()
                        .min(u128::from(u32::MAX)) as u32;
                    if remaining > 0 && unsafe { WaitNamedPipeW(pipe_wide.as_ptr(), remaining) } != 0
                    {
                        continue;
                    }
                }

                bail!(
                    "无法连接系统输入服务管道：{:#}",
                    std::io::Error::from_raw_os_error(err as i32)
                );
            }
        }

        fn roundtrip(&mut self, req: &ServiceRequest) -> Result<ServiceResponse> {
            write_frame(&mut self.pipe, req)?;
            read_frame(&mut self.pipe)?.ok_or_else(|| anyhow!("系统输入服务管道已关闭"))
        }

        pub fn ping(&mut self) -> Result<(u16, u32, bool)> {
            match self.roundtrip(&ServiceRequest::Ping)? {
                ServiceResponse::Pong {
                    protocol_version,
                    session_id,
                    is_system,
                } => Ok((protocol_version, session_id, is_system)),
                ServiceResponse::Err { message } => bail!("输入代理返回错误：{message}"),
                ServiceResponse::Ok => bail!("输入代理返回了意外的 Ping 响应"),
            }
        }

        pub fn configure(
            &mut self,
            screen: ScreenInfo,
            swap_cmd_ctrl: bool,
            allow_input: bool,
        ) -> Result<()> {
            match self.roundtrip(&ServiceRequest::Configure {
                screen,
                swap_cmd_ctrl,
                allow_input,
            })? {
                ServiceResponse::Ok => Ok(()),
                ServiceResponse::Err { message } => bail!("配置输入代理失败：{message}"),
                other => bail!("输入代理返回意外响应：{other:?}"),
            }
        }

        /// 单向发送输入事件（热路径不等待回包，降低控制延迟）。
        pub fn send_input(&mut self, event: &InputEvent) -> Result<()> {
            write_frame(
                &mut self.pipe,
                &ServiceRequest::Input {
                    event: event.clone(),
                },
            )
        }

        pub fn release_all(&mut self) -> Result<()> {
            match self.roundtrip(&ServiceRequest::ReleaseAll)? {
                ServiceResponse::Ok => Ok(()),
                ServiceResponse::Err { message } => bail!("释放按键失败：{message}"),
                other => bail!("输入代理返回意外响应：{other:?}"),
            }
        }
    }

    pub fn is_current_process_elevated() -> bool {
        let mut token: HANDLE = null_mut();
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        if ok == 0 || token.is_null() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut returned = 0u32;
        let info_ok = unsafe {
            GetTokenInformation(
                token,
                TokenElevation,
                (&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>(),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut returned,
            )
        };
        unsafe {
            CloseHandle(token);
        }
        info_ok != 0 && elevation.TokenIsElevated != 0
    }

    fn query_scm_status() -> (bool, bool) {
        let scm: SC_HANDLE = unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT) };
        if scm.is_null() {
            return (false, false);
        }
        let name_wide = to_wide_str(SERVICE_NAME);
        let svc: SC_HANDLE =
            unsafe { OpenServiceW(scm, name_wide.as_ptr(), SERVICE_QUERY_STATUS) };
        if svc.is_null() {
            unsafe {
                CloseServiceHandle(scm);
            }
            return (false, false);
        }

        let mut status = unsafe { std::mem::zeroed::<SERVICE_STATUS_PROCESS>() };
        let mut needed = 0u32;
        let ok = unsafe {
            QueryServiceStatusEx(
                svc,
                SC_STATUS_PROCESS_INFO,
                (&mut status as *mut SERVICE_STATUS_PROCESS).cast::<u8>(),
                std::mem::size_of::<SERVICE_STATUS_PROCESS>() as u32,
                &mut needed,
            )
        };
        unsafe {
            CloseServiceHandle(svc);
            CloseServiceHandle(scm);
        }
        if ok == 0 {
            return (true, false);
        }
        (true, status.dwCurrentState == SERVICE_RUNNING)
    }

    pub fn query_service_status() -> InputServiceStatus {
        let (installed, running) = query_scm_status();
        let process_elevated = is_current_process_elevated();
        let binary_found = locate_service_binary().is_some();

        let agent_ready = match ServiceInputClient::connect(200) {
            Ok(mut client) => match client.ping() {
                Ok((version, _session_id, is_system)) => {
                    version == IPC_PROTOCOL_VERSION && is_system
                }
                Err(_) => false,
            },
            Err(_) => false,
        };

        InputServiceStatus {
            supported: true,
            installed,
            running,
            agent_ready,
            process_elevated,
            binary_found,
        }
    }

    pub fn run_elevated_service_action(action: ServiceAction) -> Result<InputServiceStatus> {
        let binary = locate_service_binary().context(
            "未找到 neardesk-service.exe，请重新安装 NearDesk 或先构建 Windows 服务组件",
        )?;
        let verb = to_wide_str("runas");
        let file = to_wide_os(binary.as_os_str());
        let params = to_wide_str(action.cli_args());
        let work_dir = binary
            .parent()
            .map(|p| to_wide_os(p.as_os_str()));

        let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = params.as_ptr();
        info.lpDirectory = work_dir.as_ref().map_or(null(), |v| v.as_ptr());
        info.nShow = SW_HIDE;

        if unsafe { ShellExecuteExW(&mut info) } == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_CANCELLED {
                bail!("已取消管理员权限授权");
            }
            return Err(std::io::Error::from_raw_os_error(err as i32))
                .with_context(|| format!("{}失败", action.label()));
        }

        if !info.hProcess.is_null() {
            let wait = unsafe { WaitForSingleObject(info.hProcess, 20_000) };
            let mut exit_code = 1u32;
            let got_exit = unsafe { GetExitCodeProcess(info.hProcess, &mut exit_code) };
            unsafe {
                CloseHandle(info.hProcess);
            }
            if wait != WAIT_OBJECT_0 {
                bail!("{}超时，请查看 %ProgramData%\\NearDesk\\service.log", action.label());
            }
            if got_exit == 0 || exit_code != 0 {
                bail!(
                    "{}失败（退出码 {exit_code}），请查看 %ProgramData%\\NearDesk\\service.log",
                    action.label()
                );
            }
        }

        if matches!(action, ServiceAction::InstallAndStart | ServiceAction::Start) {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let status = query_service_status();
                if status.agent_ready || Instant::now() >= deadline {
                    return Ok(status);
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }

        Ok(query_service_status())
    }
}
