//! 运行在当前交互会话（Session N）内的 `NT AUTHORITY\SYSTEM` 输入注入代理。
//!
//! 1. 启用 Per-Monitor V2 DPI 感知。
//! 2. 创建带 SDDL ACL（SYSTEM/Admins 全权，本地交互用户只读写）与
//!    `PIPE_REJECT_REMOTE_CLIENTS` 的 Named Pipe `\\.\pipe\neardesk-input-v1`。
//! 3. 校验每个连入客户端的 `GetNamedPipeClientSessionId` 必须等于自身会话 ID。
//! 4. 所有 `enigo::Enigo` / `SendInput` 调用都在单条专用线程中执行，按需通过
//!    `OpenInputDesktop` + `SetThreadDesktop` 切换到 `Default` 或 `Winlogon`（UAC）桌面。

use super::desktop::{enable_per_monitor_v2_dpi, InputDesktopSwitcher};
use super::{current_session_id, is_running_as_system, last_os_error, to_wide, OwnedHandle};
use anyhow::{Context, Result};
use neardesk_input::ipc::{
    read_frame, write_frame, ServiceRequest, ServiceResponse, IPC_PROTOCOL_VERSION, PIPE_NAME,
};
use neardesk_input::InputInjector;
use neardesk_protocol::{InputEvent, ScreenInfo};
use std::ffi::c_void;
use std::fs::File;
use std::os::windows::io::FromRawHandle;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_FIRST_PIPE_INSTANCE, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, SYNCHRONIZE,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientSessionId,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{OpenEventW, WaitForSingleObject, INFINITE};

const PIPE_BUFFER_BYTES: u32 = 64 * 1024;
const PIPE_MAX_INSTANCES: u32 = 8;
/// SYSTEM (GA)、Administrators (GA)、本地交互式登录用户 (GRGW)。
const PIPE_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)";

enum InjectorCommand {
    Configure {
        client_id: u64,
        screen: ScreenInfo,
        swap_cmd_ctrl: bool,
        allow_input: bool,
        reply: mpsc::Sender<Result<()>>,
    },
    Input {
        client_id: u64,
        event: InputEvent,
    },
    ReleaseAll {
        client_id: u64,
        reply: mpsc::Sender<Result<()>>,
    },
    ClientDisconnected {
        client_id: u64,
    },
    Shutdown,
}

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

fn create_pipe_instance(is_first: bool) -> Result<OwnedHandle> {
    let sddl_wide = to_wide(PIPE_SDDL);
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

    let pipe_wide = to_wide(PIPE_NAME);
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
            PIPE_MAX_INSTANCES,
            PIPE_BUFFER_BYTES,
            PIPE_BUFFER_BYTES,
            0,
            &sa,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(last_os_error()).context("创建 Named Pipe 实例失败");
    }
    Ok(OwnedHandle(handle))
}

fn spawn_injector_thread() -> Result<(mpsc::Sender<InjectorCommand>, std::thread::JoinHandle<()>)> {
    let (tx, rx) = mpsc::channel::<InjectorCommand>();
    let handle = std::thread::Builder::new()
        .name("neardesk-svc-injector".into())
        .spawn(move || {
            let mut desktop = InputDesktopSwitcher::new();
            let mut active_client_id: Option<u64> = None;
            let mut injector: Option<InputInjector> = None;

            while let Ok(cmd) = rx.recv() {
                match cmd {
                    InjectorCommand::Configure {
                        client_id,
                        screen,
                        swap_cmd_ctrl,
                        allow_input,
                        reply,
                    } => {
                        if let Some(prev) = injector.as_mut() {
                            prev.release_all();
                        }
                        desktop.ensure_input_desktop(true);
                        let res = InputInjector::new(&screen, swap_cmd_ctrl, allow_input).map(
                            |new_inj| {
                                injector = Some(new_inj);
                                active_client_id = Some(client_id);
                            },
                        );
                        let _ = reply.send(res);
                    }
                    InjectorCommand::Input { client_id, event } => {
                        if active_client_id != Some(client_id) {
                            continue;
                        }
                        desktop.ensure_input_desktop(false);
                        if let Some(inj) = injector.as_mut() {
                            if let Err(err) = inj.apply(&event) {
                                desktop.ensure_input_desktop(true);
                                if let Err(retry_err) = inj.apply(&event) {
                                    tracing::warn!(error = %retry_err, "SYSTEM 代理注入输入失败");
                                } else {
                                    tracing::debug!(error = %err, "桌面切换重试后输入注入成功");
                                }
                            }
                        }
                    }
                    InjectorCommand::ReleaseAll { client_id, reply } => {
                        if active_client_id == Some(client_id) {
                            desktop.ensure_input_desktop(false);
                            if let Some(inj) = injector.as_mut() {
                                inj.release_all();
                            }
                        }
                        let _ = reply.send(Ok(()));
                    }
                    InjectorCommand::ClientDisconnected { client_id } => {
                        if active_client_id == Some(client_id) {
                            desktop.ensure_input_desktop(false);
                            if let Some(inj) = injector.as_mut() {
                                inj.release_all();
                            }
                            injector = None;
                            active_client_id = None;
                        }
                    }
                    InjectorCommand::Shutdown => {
                        if let Some(inj) = injector.as_mut() {
                            inj.release_all();
                        }
                        break;
                    }
                }
            }
        })
        .context("启动输入注入工作线程失败")?;
    Ok((tx, handle))
}

fn spawn_stop_watcher(stop_event_name: &str, shutdown: Arc<AtomicBool>) {
    let event_wide = to_wide(stop_event_name);
    let event: HANDLE = unsafe { OpenEventW(SYNCHRONIZE, 0, event_wide.as_ptr()) };
    if event.is_null() {
        tracing::warn!(
            event = stop_event_name,
            error = %last_os_error(),
            "打开停止通知事件失败，将依赖进程关闭"
        );
        return;
    }
    let event = OwnedHandle(event);
    let _ = std::thread::Builder::new()
        .name("neardesk-svc-stop-watch".into())
        .spawn(move || {
            let wait = unsafe { WaitForSingleObject(event.as_raw(), INFINITE) };
            if wait == WAIT_OBJECT_0 {
                shutdown.store(true, Ordering::SeqCst);
                // 唤醒阻塞在 ConnectNamedPipe 的主循环。
                let pipe_wide = to_wide(PIPE_NAME);
                let dummy = unsafe {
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
                if dummy != INVALID_HANDLE_VALUE {
                    let _ = OwnedHandle(dummy);
                }
            }
        });
}

fn handle_client(
    pipe_handle: OwnedHandle,
    client_id: u64,
    my_session_id: u32,
    is_system: bool,
    tx: mpsc::Sender<InjectorCommand>,
) {
    let mut client_session_id = 0u32;
    let got_sid =
        unsafe { GetNamedPipeClientSessionId(pipe_handle.as_raw(), &mut client_session_id) };
    if got_sid == 0 || client_session_id != my_session_id {
        tracing::warn!(
            expected = my_session_id,
            actual = client_session_id,
            got_sid,
            "拒绝来自不同会话的管道连接"
        );
        unsafe {
            DisconnectNamedPipe(pipe_handle.as_raw());
        }
        return;
    }

    // SAFETY: pipe_handle 已由当前函数独占，转交给 File 读写，并在退出前 DisconnectNamedPipe。
    let raw = pipe_handle.as_raw();
    std::mem::forget(pipe_handle);
    let mut file = unsafe { File::from_raw_handle(raw as *mut c_void) };

    loop {
        let req: Option<ServiceRequest> = match read_frame(&mut file) {
            Ok(req) => req,
            Err(err) => {
                tracing::debug!(client_id, error = %err, "读取客户端 IPC 请求结束");
                break;
            }
        };
        let Some(req) = req else {
            break;
        };

        match req {
            ServiceRequest::Ping => {
                let resp = ServiceResponse::Pong {
                    protocol_version: IPC_PROTOCOL_VERSION,
                    session_id: my_session_id,
                    is_system,
                };
                if write_frame(&mut file, &resp).is_err() {
                    break;
                }
            }
            ServiceRequest::Configure {
                screen,
                swap_cmd_ctrl,
                allow_input,
            } => {
                let (reply_tx, reply_rx) = mpsc::channel();
                if tx
                    .send(InjectorCommand::Configure {
                        client_id,
                        screen,
                        swap_cmd_ctrl,
                        allow_input,
                        reply: reply_tx,
                    })
                    .is_err()
                {
                    break;
                }
                let resp = match reply_rx.recv() {
                    Ok(Ok(())) => ServiceResponse::Ok,
                    Ok(Err(err)) => ServiceResponse::Err {
                        message: format!("{err:#}"),
                    },
                    Err(_) => ServiceResponse::Err {
                        message: "注入线程不可用".to_string(),
                    },
                };
                if write_frame(&mut file, &resp).is_err() {
                    break;
                }
            }
            ServiceRequest::Input { event } => {
                if tx
                    .send(InjectorCommand::Input { client_id, event })
                    .is_err()
                {
                    break;
                }
            }
            ServiceRequest::ReleaseAll => {
                let (reply_tx, reply_rx) = mpsc::channel();
                if tx
                    .send(InjectorCommand::ReleaseAll {
                        client_id,
                        reply: reply_tx,
                    })
                    .is_err()
                {
                    break;
                }
                let resp = match reply_rx.recv() {
                    Ok(Ok(())) => ServiceResponse::Ok,
                    Ok(Err(err)) => ServiceResponse::Err {
                        message: format!("{err:#}"),
                    },
                    Err(_) => ServiceResponse::Err {
                        message: "注入线程不可用".to_string(),
                    },
                };
                if write_frame(&mut file, &resp).is_err() {
                    break;
                }
            }
        }
    }

    let _ = tx.send(InjectorCommand::ClientDisconnected { client_id });
    unsafe {
        DisconnectNamedPipe(raw);
    }
    drop(file);
}

pub fn run_agent(stop_event_name: Option<&str>) -> Result<()> {
    enable_per_monitor_v2_dpi();

    let my_session_id = current_session_id()?;
    let is_system = is_running_as_system();
    tracing::info!(
        session = my_session_id,
        is_system,
        pipe = PIPE_NAME,
        "启动 Windows 输入代理"
    );

    let shutdown = Arc::new(AtomicBool::new(false));
    if let Some(event_name) = stop_event_name {
        spawn_stop_watcher(event_name, shutdown.clone());
    }

    let (tx, injector_join) = spawn_injector_thread()?;
    let next_client_id = AtomicU64::new(1);
    let mut is_first_instance = true;

    while !shutdown.load(Ordering::SeqCst) {
        let pipe = create_pipe_instance(is_first_instance)?;
        is_first_instance = false;

        let connected = unsafe { ConnectNamedPipe(pipe.as_raw(), null_mut()) };
        if connected == 0 {
            let err = last_os_error();
            let raw_err = err.raw_os_error().unwrap_or(0) as u32;
            if raw_err != ERROR_PIPE_CONNECTED {
                if raw_err == ERROR_NO_DATA || raw_err == ERROR_BROKEN_PIPE {
                    continue;
                }
                tracing::warn!(error = %err, "ConnectNamedPipe 失败");
                std::thread::sleep(std::time::Duration::from_millis(100));
                continue;
            }
        }

        if shutdown.load(Ordering::SeqCst) {
            break;
        }

        let client_id = next_client_id.fetch_add(1, Ordering::Relaxed);
        let client_tx = tx.clone();
        let _ = std::thread::Builder::new()
            .name(format!("neardesk-svc-cli-{client_id}"))
            .spawn(move || handle_client(pipe, client_id, my_session_id, is_system, client_tx));
    }

    let _ = tx.send(InjectorCommand::Shutdown);
    let _ = injector_join.join();
    tracing::info!(session = my_session_id, "Windows 输入代理已退出");
    Ok(())
}
