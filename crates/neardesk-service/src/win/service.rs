//! Session 0 Windows Service 调度器与会话代理看门狗。
//!
//! 本模块运行在 Session 0（`NT AUTHORITY\SYSTEM`），不直接调用 `SendInput`，
//! 而是把当前活动控制台会话（`WTSGetActiveConsoleSessionId()`）作为目标会话，
//! 复制自身的 SYSTEM Token 并设置 `TokenSessionId`，然后用 `CreateProcessAsUserW`
//! 在 `winsta0\default` 中拉起 `neardesk-service.exe --agent`。

use super::{last_os_error, to_wide, OwnedHandle};
use anyhow::{Context, Result};
use neardesk_input::ipc::SERVICE_NAME;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use windows_sys::Win32::Foundation::{
    ERROR_CALL_NOT_IMPLEMENTED, HANDLE, NO_ERROR, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::{
    DuplicateTokenEx, SecurityImpersonation, TokenPrimary, TokenSessionId, TokenUIAccess,
    TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE,
    TOKEN_QUERY,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows_sys::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
    SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
    SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN,
    SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS,
    SERVICE_STATUS_HANDLE, SERVICE_STOPPED, SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW,
    SERVICE_WIN32_OWN_PROCESS,
};
use windows_sys::Win32::System::SystemServices::MAXIMUM_ALLOWED;
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateProcessAsUserW, GetCurrentProcess, GetCurrentProcessId, OpenProcessToken,
    ResumeThread, SetEvent, TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW,
    CREATE_SUSPENDED, PROCESS_INFORMATION, STARTUPINFOW,
};

const INVALID_SESSION_ID: u32 = u32::MAX;

fn is_interactive_session(id: u32) -> bool {
    id != 0 && id != INVALID_SESSION_ID
}

struct ServiceRuntime {
    status_handle: Mutex<usize>,
    stop_requested: AtomicBool,
    wake_event: Mutex<usize>,
    checkpoint: AtomicU32,
}

static RUNTIME: OnceLock<ServiceRuntime> = OnceLock::new();

fn runtime() -> &'static ServiceRuntime {
    RUNTIME.get_or_init(|| ServiceRuntime {
        status_handle: Mutex::new(0),
        stop_requested: AtomicBool::new(false),
        wake_event: Mutex::new(0),
        checkpoint: AtomicU32::new(1),
    })
}

fn wake_supervisor() {
    let raw = *runtime().wake_event.lock().unwrap_or_else(|p| p.into_inner());
    if raw != 0 {
        unsafe {
            SetEvent(raw as HANDLE);
        }
    }
}

fn report_status(state: u32, exit_code: u32, wait_hint_ms: u32) {
    let raw_handle = *runtime().status_handle.lock().unwrap_or_else(|p| p.into_inner());
    if raw_handle == 0 {
        return;
    }

    let controls_accepted = if state == SERVICE_RUNNING {
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
    } else {
        0
    };
    let check_point = if state == SERVICE_RUNNING || state == SERVICE_STOPPED {
        0
    } else {
        runtime().checkpoint.fetch_add(1, Ordering::Relaxed)
    };

    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: controls_accepted,
        dwWin32ExitCode: exit_code,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: check_point,
        dwWaitHint: wait_hint_ms,
    };
    unsafe {
        SetServiceStatus(raw_handle as SERVICE_STATUS_HANDLE, &status);
    }
}

unsafe extern "system" fn control_handler(
    control: u32,
    _event_type: u32,
    _event_data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            runtime().stop_requested.store(true, Ordering::SeqCst);
            report_status(SERVICE_STOP_PENDING, NO_ERROR, 5_000);
            wake_supervisor();
            NO_ERROR
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            wake_supervisor();
            NO_ERROR
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
    let name_wide = to_wide(SERVICE_NAME);
    let handle = unsafe {
        RegisterServiceCtrlHandlerExW(name_wide.as_ptr(), Some(control_handler), null_mut())
    };
    if handle.is_null() {
        tracing::error!(error = %last_os_error(), "RegisterServiceCtrlHandlerExW 失败");
        return;
    }
    *runtime().status_handle.lock().unwrap_or_else(|p| p.into_inner()) = handle as usize;
    report_status(SERVICE_START_PENDING, NO_ERROR, 3_000);

    let wake = unsafe { CreateEventW(null(), 0, 0, null()) };
    if wake.is_null() {
        tracing::error!(error = %last_os_error(), "创建服务调度唤醒事件失败");
        report_status(SERVICE_STOPPED, 1, 0);
        return;
    }
    let _wake_guard = OwnedHandle(wake);
    *runtime().wake_event.lock().unwrap_or_else(|p| p.into_inner()) = wake as usize;

    report_status(SERVICE_RUNNING, NO_ERROR, 0);
    tracing::info!("NearDeskInput Windows 服务已进入运行态");

    run_supervisor_loop(wake);

    *runtime().wake_event.lock().unwrap_or_else(|p| p.into_inner()) = 0;
    report_status(SERVICE_STOPPED, NO_ERROR, 0);
    tracing::info!("NearDeskInput Windows 服务已停止");
}

pub fn run_service_dispatcher() -> Result<()> {
    let mut name_wide = to_wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name_wide.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: null_mut(),
            lpServiceProc: None,
        },
    ];

    let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
    if ok == 0 {
        return Err(last_os_error()).context("StartServiceCtrlDispatcherW 调用失败");
    }
    Ok(())
}

struct AgentChild {
    session_id: u32,
    process: OwnedHandle,
    stop_event: OwnedHandle,
    _job: Option<OwnedHandle>,
}

impl AgentChild {
    fn is_alive(&self) -> bool {
        unsafe { WaitForSingleObject(self.process.as_raw(), 0) != WAIT_OBJECT_0 }
    }

    fn stop_gracefully(self) {
        unsafe {
            SetEvent(self.stop_event.as_raw());
        }
        let wait = unsafe { WaitForSingleObject(self.process.as_raw(), 1_500) };
        if wait != WAIT_OBJECT_0 {
            tracing::warn!(session = self.session_id, "输入代理退出超时，强制终止");
            unsafe {
                TerminateProcess(self.process.as_raw(), 1);
            }
        }
    }
}

fn create_kill_on_close_job() -> Option<OwnedHandle> {
    let job = unsafe { CreateJobObjectW(null(), null()) };
    if job.is_null() {
        return None;
    }
    let owned = OwnedHandle(job);
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let ok = unsafe {
        SetInformationJobObject(
            owned.as_raw(),
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast::<c_void>(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        None
    } else {
        Some(owned)
    }
}

fn spawn_agent_in_session(session_id: u32, seq: u64) -> Result<AgentChild> {
    let mut current_token: HANDLE = null_mut();
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE
                | TOKEN_QUERY
                | TOKEN_ASSIGN_PRIMARY
                | TOKEN_ADJUST_DEFAULT
                | TOKEN_ADJUST_SESSIONID,
            &mut current_token,
        )
    } == 0
    {
        return Err(last_os_error()).context("OpenProcessToken 失败");
    }
    let current_token = OwnedHandle(current_token);

    let mut target_token: HANDLE = null_mut();
    if unsafe {
        DuplicateTokenEx(
            current_token.as_raw(),
            MAXIMUM_ALLOWED,
            null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut target_token,
        )
    } == 0
    {
        return Err(last_os_error()).context("DuplicateTokenEx 失败");
    }
    let target_token = OwnedHandle(target_token);

    let mut sid = session_id;
    if unsafe {
        windows_sys::Win32::Security::SetTokenInformation(
            target_token.as_raw(),
            TokenSessionId,
            (&mut sid as *mut u32).cast::<c_void>(),
            std::mem::size_of::<u32>() as u32,
        )
    } == 0
    {
        return Err(last_os_error()).context("SetTokenInformation(TokenSessionId) 失败");
    }

    let mut ui_access = 1u32;
    if unsafe {
        windows_sys::Win32::Security::SetTokenInformation(
            target_token.as_raw(),
            TokenUIAccess,
            (&mut ui_access as *mut u32).cast::<c_void>(),
            std::mem::size_of::<u32>() as u32,
        )
    } == 0
    {
        tracing::debug!(
            error = %last_os_error(),
            "SetTokenInformation(TokenUIAccess) 未生效，继续以 SYSTEM Token 启动代理"
        );
    }

    let event_name = format!(
        "Global\\NearDeskInputAgentStop_{}_{}_{}",
        unsafe { GetCurrentProcessId() },
        session_id,
        seq
    );
    let event_wide = to_wide(&event_name);
    let stop_event = unsafe { CreateEventW(null(), 1, 0, event_wide.as_ptr()) };
    if stop_event.is_null() {
        return Err(last_os_error()).context("创建代理停止事件失败");
    }
    let stop_event = OwnedHandle(stop_event);

    let exe = std::env::current_exe().context("获取服务可执行路径失败")?;
    let mut cmd_wide = to_wide(&format!(
        "\"{}\" --agent --stop-event \"{event_name}\"",
        exe.display()
    ));
    let mut desktop_wide = to_wide(r"winsta0\default");

    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    startup.lpDesktop = desktop_wide.as_mut_ptr();

    let mut proc_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let flags = CREATE_NO_WINDOW | CREATE_SUSPENDED;

    let created = unsafe {
        CreateProcessAsUserW(
            target_token.as_raw(),
            null(),
            cmd_wide.as_mut_ptr(),
            null(),
            null(),
            0,
            flags,
            null(),
            null(),
            &startup,
            &mut proc_info,
        )
    };
    if created == 0 {
        return Err(last_os_error()).context("CreateProcessAsUserW 启动会话代理失败");
    }

    let process = OwnedHandle(proc_info.hProcess);
    let thread = OwnedHandle(proc_info.hThread);
    let job = create_kill_on_close_job();
    if let Some(ref job_handle) = job {
        let _ = unsafe { AssignProcessToJobObject(job_handle.as_raw(), process.as_raw()) };
    }
    unsafe {
        ResumeThread(thread.as_raw());
    }

    tracing::info!(
        session = session_id,
        pid = proc_info.dwProcessId,
        "已启动会话级 SYSTEM 输入代理"
    );

    Ok(AgentChild {
        session_id,
        process,
        stop_event,
        _job: job,
    })
}

fn run_supervisor_loop(wake_event: HANDLE) {
    let mut child: Option<AgentChild> = None;
    let mut spawn_seq = 0u64;

    while !runtime().stop_requested.load(Ordering::SeqCst) {
        if let Some(existing) = child.as_ref() {
            if !existing.is_alive() {
                tracing::warn!(session = existing.session_id, "输入代理意外退出，准备重启");
                child = None;
                std::thread::sleep(std::time::Duration::from_secs(1));
                if runtime().stop_requested.load(Ordering::SeqCst) {
                    break;
                }
            }
        }

        let active_session = unsafe { WTSGetActiveConsoleSessionId() };
        let need_respawn = match child.as_ref() {
            Some(existing) if existing.session_id != active_session => true,
            Some(_) => false,
            None => is_interactive_session(active_session),
        };

        if need_respawn {
            if let Some(old) = child.take() {
                tracing::info!(
                    old_session = old.session_id,
                    new_session = active_session,
                    "活动控制台会话切换，重建输入代理"
                );
                old.stop_gracefully();
            }

            if is_interactive_session(active_session)
                && !runtime().stop_requested.load(Ordering::SeqCst)
            {
                spawn_seq = spawn_seq.wrapping_add(1);
                match spawn_agent_in_session(active_session, spawn_seq) {
                    Ok(new_child) => child = Some(new_child),
                    Err(err) => {
                        tracing::error!(
                            session = active_session,
                            error = %err,
                            "拉起会话输入代理失败，2 秒后重试"
                        );
                        unsafe {
                            WaitForSingleObject(wake_event, 2_000);
                        }
                        continue;
                    }
                }
            }
        }

        unsafe {
            WaitForSingleObject(wake_event, 500);
        }
    }

    if let Some(existing) = child.take() {
        existing.stop_gracefully();
    }
}
