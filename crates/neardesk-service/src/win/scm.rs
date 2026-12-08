//! Windows SCM（Service Control Manager）服务安装、更新、启停与卸载。

use super::{last_os_error, to_wide};
use anyhow::{bail, Context, Result};
use neardesk_input::ipc::{SERVICE_DESCRIPTION, SERVICE_DISPLAY_NAME, SERVICE_NAME};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_EXISTS};
use windows_sys::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService, CreateServiceW,
    DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, SC_ACTION,
    SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_ALL_ACCESS, SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO,
    SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION,
    SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONTROL_STOP, SERVICE_DESCRIPTIONW,
    SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW, SERVICE_QUERY_STATUS,
    SERVICE_RUNNING, SERVICE_START, SERVICE_STATUS, SERVICE_STATUS_PROCESS, SERVICE_STOP,
    SERVICE_STOPPED, SERVICE_WIN32_OWN_PROCESS,
};

struct ScHandle(SC_HANDLE);

impl Drop for ScHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseServiceHandle(self.0);
            }
        }
    }
}

fn open_scm(access: u32) -> Result<ScHandle> {
    let scm = unsafe { OpenSCManagerW(null(), null(), access) };
    if scm.is_null() {
        return Err(last_os_error()).context("打开 Windows 服务管理器失败（需要管理员权限）");
    }
    Ok(ScHandle(scm))
}

fn open_service(scm: &ScHandle, access: u32) -> Result<Option<ScHandle>> {
    let name = to_wide(SERVICE_NAME);
    let svc = unsafe { OpenServiceW(scm.0, name.as_ptr(), access) };
    if svc.is_null() {
        let err = last_os_error();
        if err.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) {
            return Ok(None);
        }
        return Err(err).context("打开 NearDeskInput 服务失败");
    }
    Ok(Some(ScHandle(svc)))
}

fn query_state(svc: &ScHandle) -> Result<u32> {
    let mut status = unsafe { std::mem::zeroed::<SERVICE_STATUS_PROCESS>() };
    let mut needed = 0u32;
    let ok = unsafe {
        QueryServiceStatusEx(
            svc.0,
            SC_STATUS_PROCESS_INFO,
            (&mut status as *mut SERVICE_STATUS_PROCESS).cast::<u8>(),
            std::mem::size_of::<SERVICE_STATUS_PROCESS>() as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return Err(last_os_error()).context("查询服务状态失败");
    }
    Ok(status.dwCurrentState)
}

fn wait_for_state(svc: &ScHandle, target: u32, timeout: Duration) -> Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        if query_state(svc)? == target {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

fn configure_metadata_and_recovery(svc: &ScHandle) {
    let mut desc_wide = to_wide(SERVICE_DESCRIPTION);
    let desc = SERVICE_DESCRIPTIONW {
        lpDescription: desc_wide.as_mut_ptr(),
    };
    unsafe {
        ChangeServiceConfig2W(
            svc.0,
            SERVICE_CONFIG_DESCRIPTION,
            (&desc as *const SERVICE_DESCRIPTIONW).cast(),
        );
    }

    let mut actions = [
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 1_000,
        },
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 3_000,
        },
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 5_000,
        },
    ];
    let failure_actions = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: 86_400,
        lpRebootMsg: null_mut(),
        lpCommand: null_mut(),
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
    };
    unsafe {
        ChangeServiceConfig2W(
            svc.0,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            (&failure_actions as *const SERVICE_FAILURE_ACTIONSW).cast(),
        );
    }
}

pub fn install_service(start_after: bool) -> Result<()> {
    let exe = std::env::current_exe().context("无法获取当前可执行文件路径")?;
    let bin_path = format!("\"{}\" --service", exe.display());
    let bin_wide = to_wide(&bin_path);
    let name_wide = to_wide(SERVICE_NAME);
    let display_wide = to_wide(SERVICE_DISPLAY_NAME);

    let scm = open_scm(SC_MANAGER_ALL_ACCESS)?;
    let raw_svc = unsafe {
        CreateServiceW(
            scm.0,
            name_wide.as_ptr(),
            display_wide.as_ptr(),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            bin_wide.as_ptr(),
            null(),
            null_mut(),
            null(),
            null(),
            null(),
        )
    };

    let svc = if raw_svc.is_null() {
        let err = last_os_error();
        if err.raw_os_error() != Some(ERROR_SERVICE_EXISTS as i32) {
            return Err(err).context("注册 Windows 服务失败");
        }
        let existing = open_service(&scm, SERVICE_ALL_ACCESS)?
            .context("服务已存在但无法打开")?;
        if start_after && query_state(&existing).ok() == Some(SERVICE_RUNNING) {
            let _ = stop_service_handle(&existing);
        }
        let changed = unsafe {
            ChangeServiceConfigW(
                existing.0,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                bin_wide.as_ptr(),
                null(),
                null_mut(),
                null(),
                null(),
                null(),
                display_wide.as_ptr(),
            )
        };
        if changed == 0 {
            return Err(last_os_error()).context("更新已存在的服务配置失败");
        }
        existing
    } else {
        ScHandle(raw_svc)
    };

    configure_metadata_and_recovery(&svc);

    if start_after {
        start_service_handle(&svc)?;
    }

    Ok(())
}

fn start_service_handle(svc: &ScHandle) -> Result<()> {
    let state = query_state(svc)?;
    if state == SERVICE_RUNNING {
        return Ok(());
    }
    let ok = unsafe {
        windows_sys::Win32::System::Services::StartServiceW(svc.0, 0, null())
    };
    if ok == 0 {
        return Err(last_os_error()).context("启动 NearDeskInput 服务失败");
    }
    if !wait_for_state(svc, SERVICE_RUNNING, Duration::from_secs(8))? {
        bail!("等待 NearDeskInput 服务进入运行态超时");
    }
    Ok(())
}

fn stop_service_handle(svc: &ScHandle) -> Result<()> {
    let state = query_state(svc)?;
    if state == SERVICE_STOPPED {
        return Ok(());
    }
    let mut status = unsafe { std::mem::zeroed::<SERVICE_STATUS>() };
    let ok = unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut status) };
    if ok == 0 {
        let err = last_os_error();
        if query_state(svc).ok() == Some(SERVICE_STOPPED) {
            return Ok(());
        }
        return Err(err).context("停止 NearDeskInput 服务失败");
    }
    if !wait_for_state(svc, SERVICE_STOPPED, Duration::from_secs(8))? {
        bail!("等待 NearDeskInput 服务停止超时");
    }
    Ok(())
}

pub fn start_service() -> Result<()> {
    let scm = open_scm(SC_MANAGER_CONNECT)?;
    let svc = open_service(&scm, SERVICE_START | SERVICE_QUERY_STATUS)?
        .context("NearDeskInput 服务尚未安装")?;
    start_service_handle(&svc)
}

pub fn stop_service() -> Result<()> {
    let scm = open_scm(SC_MANAGER_CONNECT)?;
    let Some(svc) = open_service(&scm, SERVICE_STOP | SERVICE_QUERY_STATUS)? else {
        return Ok(());
    };
    stop_service_handle(&svc)
}

pub fn uninstall_service() -> Result<()> {
    let scm = open_scm(SC_MANAGER_CONNECT)?;
    let Some(svc) = open_service(&scm, SERVICE_ALL_ACCESS)? else {
        return Ok(());
    };
    let _ = stop_service_handle(&svc);
    let ok = unsafe { DeleteService(svc.0) };
    if ok == 0 {
        return Err(last_os_error()).context("删除 NearDeskInput 服务失败");
    }
    Ok(())
}
