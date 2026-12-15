//! SYSTEM 安全桌面（UAC `Winlogon` / 锁屏）抓屏 Named Pipe 服务端。
//!
//! 当用户点击以管理员身份运行、触发 Windows UAC 安全桌面切换时，普通用户权限的
//! `neardesk-app.exe` 无法再通过 DXGI 或 GDI 读取 `Winlogon` 桌面画面。
//! 本模块在已经运行于交互会话内的 `NT AUTHORITY\SYSTEM` 代理中提供 `neardesk-capture-v1`
//! 管道：每次请求前在无窗口专用线程上调用 `OpenInputDesktop` + `SetThreadDesktop` 切入当前
//! 活跃输入桌面，抓取含鼠标指针的 `BGRA8` 帧并回传。

use super::desktop::InputDesktopSwitcher;
use super::{create_sddl_pipe_instance, last_os_error, OwnedHandle};
use anyhow::{bail, Context, Result};
use std::ffi::c_void;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::windows::io::FromRawHandle;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use windows_sys::Win32::Foundation::{ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_CONNECTED};
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject, SetBrushOrgEx, SetStretchBltMode, StretchBlt, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, HALFTONE, HBITMAP, HDC, HGDIOBJ, SRCCOPY,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, DisconnectNamedPipe, GetNamedPipeClientSessionId,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DrawIconEx, GetCursorInfo, GetIconInfo, CURSORINFO, CURSOR_SHOWING, DI_NORMAL, ICONINFO,
};

pub const CAPTURE_PIPE_NAME: &str = r"\\.\pipe\neardesk-capture-v1";
const CAPTURE_MAGIC: u32 = 0x4E44_4331; // "NDC1"
const MAX_CAPTURE_BYTES: usize = 3840 * 2160 * 4;
const PIPE_OUT_BUFFER_BYTES: u32 = 256 * 1024;
const PIPE_IN_BUFFER_BYTES: u32 = 4096;
const PIPE_MAX_INSTANCES: u32 = 4;

struct ScreenDcGuard(HDC);

impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                ReleaseDC(null_mut(), self.0);
            }
        }
    }
}

struct MemDcGuard(HDC);

impl Drop for MemDcGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                DeleteDC(self.0);
            }
        }
    }
}

struct BitmapGuard(HBITMAP);

impl Drop for BitmapGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                DeleteObject(self.0.cast::<c_void>());
            }
        }
    }
}

struct SelectedObjGuard {
    dc: HDC,
    prev: HGDIOBJ,
}

impl Drop for SelectedObjGuard {
    fn drop(&mut self) {
        if !self.dc.is_null() && !self.prev.is_null() {
            unsafe {
                SelectObject(self.dc, self.prev);
            }
        }
    }
}

struct IconInfoGuard(ICONINFO);

impl Drop for IconInfoGuard {
    fn drop(&mut self) {
        unsafe {
            if !self.0.hbmMask.is_null() {
                DeleteObject(self.0.hbmMask.cast::<c_void>());
            }
            if !self.0.hbmColor.is_null() {
                DeleteObject(self.0.hbmColor.cast::<c_void>());
            }
        }
    }
}

fn scaled_even_dimensions(src_w: u32, src_h: u32, max_width: u32) -> (u32, u32) {
    let cap_w = max_width.clamp(320, 3840);
    let (raw_w, raw_h) = if src_w > cap_w {
        let scaled_h = ((u64::from(src_h) * u64::from(cap_w)) / u64::from(src_w)) as u32;
        (cap_w, scaled_h.max(2))
    } else {
        (src_w, src_h)
    };
    let even_w = (raw_w & !1).max(2);
    let even_h = (raw_h & !1).max(2);
    (even_w, even_h)
}

fn draw_cursor_on_dc(
    mem_dc: HDC,
    origin_x: i32,
    origin_y: i32,
    src_w: u32,
    src_h: u32,
    out_w: u32,
    out_h: u32,
) {
    let mut ci: CURSORINFO = unsafe { std::mem::zeroed() };
    ci.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
    if unsafe { GetCursorInfo(&mut ci) } == 0
        || (ci.flags & CURSOR_SHOWING) == 0
        || ci.hCursor.is_null()
    {
        return;
    }

    let mut ii: ICONINFO = unsafe { std::mem::zeroed() };
    if unsafe { GetIconInfo(ci.hCursor, &mut ii) } == 0 {
        return;
    }
    let _icon_guard = IconInfoGuard(ii);

    let rel_x = f64::from(ci.ptScreenPos.x - origin_x - ii.xHotspot as i32);
    let rel_y = f64::from(ci.ptScreenPos.y - origin_y - ii.yHotspot as i32);
    let scale_x = f64::from(out_w) / f64::from(src_w.max(1));
    let scale_y = f64::from(out_h) / f64::from(src_h.max(1));
    let draw_x = (rel_x * scale_x).round() as i32;
    let draw_y = (rel_y * scale_y).round() as i32;

    if draw_x < -128 || draw_y < -128 || draw_x > out_w as i32 + 128 || draw_y > out_h as i32 + 128
    {
        return;
    }

    unsafe {
        let _ = DrawIconEx(
            mem_dc,
            draw_x,
            draw_y,
            ci.hCursor,
            0,
            0,
            0,
            null_mut(),
            DI_NORMAL,
        );
    }
}

fn capture_region_bgra(
    desktop: &mut InputDesktopSwitcher,
    x: i32,
    y: i32,
    src_w: u32,
    src_h: u32,
    max_width: u32,
    out_buf: &mut Vec<u8>,
) -> Result<(u32, u32)> {
    if src_w == 0 || src_h == 0 || src_w > 16_384 || src_h > 16_384 {
        bail!("非法抓屏尺寸：{src_w}x{src_h}");
    }
    desktop.ensure_input_desktop(true);

    let (out_w, out_h) = scaled_even_dimensions(src_w, src_h, max_width);
    let byte_len = (out_w as usize)
        .checked_mul(out_h as usize)
        .and_then(|px| px.checked_mul(4))
        .filter(|&len| len <= MAX_CAPTURE_BYTES)
        .context("抓屏缓冲区超出上限")?;

    let screen_dc = unsafe { GetDC(null_mut()) };
    if screen_dc.is_null() {
        return Err(last_os_error()).context("GetDC(NULL) 失败");
    }
    let _screen_guard = ScreenDcGuard(screen_dc);

    let mem_dc = unsafe { CreateCompatibleDC(screen_dc) };
    if mem_dc.is_null() {
        return Err(last_os_error()).context("CreateCompatibleDC 失败");
    }
    let _mem_guard = MemDcGuard(mem_dc);

    let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: out_w as i32,
        // 负高度表示 top-down DIB，首行即画面最顶部，与 BGRA8 缓冲一致。
        biHeight: -(out_h as i32),
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        ..unsafe { std::mem::zeroed() }
    };

    let mut bits_ptr: *mut c_void = null_mut();
    let dib = unsafe {
        CreateDIBSection(
            screen_dc,
            &bmi,
            DIB_RGB_COLORS,
            &mut bits_ptr,
            null_mut(),
            0,
        )
    };
    if dib.is_null() || bits_ptr.is_null() {
        return Err(last_os_error()).context("CreateDIBSection 失败");
    }
    let _dib_guard = BitmapGuard(dib);

    let prev = unsafe { SelectObject(mem_dc, dib.cast::<c_void>()) };
    if prev.is_null() {
        return Err(last_os_error()).context("SelectObject 失败");
    }
    let _sel_guard = SelectedObjGuard { dc: mem_dc, prev };

    let rop = SRCCOPY | CAPTUREBLT;
    let blt_ok = if out_w == src_w && out_h == src_h {
        unsafe {
            BitBlt(
                mem_dc,
                0,
                0,
                out_w as i32,
                out_h as i32,
                screen_dc,
                x,
                y,
                rop,
            )
        }
    } else {
        unsafe {
            SetStretchBltMode(mem_dc, HALFTONE);
            SetBrushOrgEx(mem_dc, 0, 0, null_mut());
            StretchBlt(
                mem_dc,
                0,
                0,
                out_w as i32,
                out_h as i32,
                screen_dc,
                x,
                y,
                src_w as i32,
                src_h as i32,
                rop,
            )
        }
    };
    if blt_ok == 0 {
        return Err(last_os_error()).context("GDI 安全桌面抓屏失败");
    }

    draw_cursor_on_dc(mem_dc, x, y, src_w, src_h, out_w, out_h);

    out_buf.resize(byte_len, 0);
    let src_slice = unsafe { std::slice::from_raw_parts(bits_ptr.cast::<u8>(), byte_len) };
    out_buf.copy_from_slice(src_slice);
    Ok((out_w, out_h))
}

fn read_exact_or_eof(file: &mut File, buf: &mut [u8]) -> Result<bool> {
    let mut offset = 0usize;
    while offset < buf.len() {
        match file.read(&mut buf[offset..]) {
            Ok(0) => return Ok(false),
            Ok(n) => offset += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(true)
}

fn handle_capture_client(pipe_handle: OwnedHandle, my_session_id: u32, shutdown: &AtomicBool) {
    let mut client_session_id = 0u32;
    let got_sid =
        unsafe { GetNamedPipeClientSessionId(pipe_handle.as_raw(), &mut client_session_id) };
    if got_sid == 0 || client_session_id != my_session_id {
        tracing::warn!(
            expected = my_session_id,
            actual = client_session_id,
            got_sid,
            "拒绝来自不同会话的抓屏管道连接"
        );
        unsafe {
            DisconnectNamedPipe(pipe_handle.as_raw());
        }
        return;
    }

    let raw = pipe_handle.as_raw();
    std::mem::forget(pipe_handle);
    let mut file = unsafe { File::from_raw_handle(raw.cast::<c_void>()) };
    let mut desktop = InputDesktopSwitcher::new();
    let mut pixel_buf = Vec::new();
    let mut req_buf = [0u8; 24];

    while !shutdown.load(Ordering::Acquire) {
        match read_exact_or_eof(&mut file, &mut req_buf) {
            Ok(true) => {}
            Ok(false) => break,
            Err(err) => {
                tracing::debug!(error = %err, "抓屏管道读取结束");
                break;
            }
        }

        let magic = u32::from_le_bytes([req_buf[0], req_buf[1], req_buf[2], req_buf[3]]);
        if magic != CAPTURE_MAGIC {
            tracing::warn!(magic, "收到无效的安全桌面抓屏魔数，断开管道");
            break;
        }
        let x = i32::from_le_bytes([req_buf[4], req_buf[5], req_buf[6], req_buf[7]]);
        let y = i32::from_le_bytes([req_buf[8], req_buf[9], req_buf[10], req_buf[11]]);
        let width = u32::from_le_bytes([req_buf[12], req_buf[13], req_buf[14], req_buf[15]]);
        let height = u32::from_le_bytes([req_buf[16], req_buf[17], req_buf[18], req_buf[19]]);
        let max_width = u32::from_le_bytes([req_buf[20], req_buf[21], req_buf[22], req_buf[23]]);

        match capture_region_bgra(&mut desktop, x, y, width, height, max_width, &mut pixel_buf) {
            Ok((out_w, out_h)) => {
                let mut hdr = [0u8; 16];
                hdr[0..4].copy_from_slice(&0u32.to_le_bytes());
                hdr[4..8].copy_from_slice(&out_w.to_le_bytes());
                hdr[8..12].copy_from_slice(&out_h.to_le_bytes());
                hdr[12..16].copy_from_slice(&(pixel_buf.len() as u32).to_le_bytes());
                if file.write_all(&hdr).is_err()
                    || file.write_all(&pixel_buf).is_err()
                    || file.flush().is_err()
                {
                    break;
                }
            }
            Err(err) => {
                tracing::debug!(error = %err, "安全桌面单帧抓屏失败");
                let mut hdr = [0u8; 16];
                hdr[0..4].copy_from_slice(&1u32.to_le_bytes());
                if file.write_all(&hdr).is_err() || file.flush().is_err() {
                    break;
                }
            }
        }
    }

    unsafe {
        DisconnectNamedPipe(raw);
    }
    drop(file);
}

pub fn spawn_capture_server(
    my_session_id: u32,
    shutdown: Arc<AtomicBool>,
) -> Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("neardesk-svc-cap".into())
        .spawn(move || {
            let mut is_first = true;
            while !shutdown.load(Ordering::Acquire) {
                let pipe = match create_sddl_pipe_instance(
                    CAPTURE_PIPE_NAME,
                    is_first,
                    PIPE_OUT_BUFFER_BYTES,
                    PIPE_IN_BUFFER_BYTES,
                    PIPE_MAX_INSTANCES,
                ) {
                    Ok(pipe) => {
                        is_first = false;
                        pipe
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "创建安全桌面抓屏管道失败");
                        std::thread::sleep(std::time::Duration::from_millis(250));
                        continue;
                    }
                };

                let connected = unsafe { ConnectNamedPipe(pipe.as_raw(), null_mut()) };
                if connected == 0 {
                    let err = last_os_error();
                    let raw_err = err.raw_os_error().unwrap_or(0) as u32;
                    if raw_err != ERROR_PIPE_CONNECTED {
                        if raw_err == ERROR_NO_DATA || raw_err == ERROR_BROKEN_PIPE {
                            continue;
                        }
                        tracing::warn!(error = %err, "安全桌面抓屏 ConnectNamedPipe 失败");
                        std::thread::sleep(std::time::Duration::from_millis(100));
                        continue;
                    }
                }

                if shutdown.load(Ordering::Acquire) {
                    break;
                }

                let shutdown_ref = shutdown.clone();
                handle_capture_client(pipe, my_session_id, &shutdown_ref);
            }
            tracing::info!(session = my_session_id, "安全桌面抓屏管道服务已退出");
        })
        .context("启动安全桌面抓屏服务线程失败")
}
