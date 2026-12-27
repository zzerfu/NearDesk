//! macOS 权限检测、可靠窗口拖动、独立权限管理窗口与系统设置下方拖拽浮窗。
//!
//! 非 macOS 平台提供轻量的空实现/兼容回退，保证 Windows / Linux 跨平台编译通过。

use serde::Serialize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "macos")]
use tauri::{Emitter, WebviewUrl, WebviewWindowBuilder};
use tauri::{AppHandle, Manager, WebviewWindow};

pub const HELPER_WINDOW_LABEL: &str = "permission-helper";

#[cfg(target_os = "macos")]
const HELPER_WIDTH: f64 = 472.0;
#[cfg(target_os = "macos")]
const HELPER_HEIGHT: f64 = 152.0;

static HELPER_MANUALLY_MOVED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Serialize)]
pub struct MacosPermissionsStatus {
    pub supported: bool,
    pub screen_recording: bool,
    pub accessibility: bool,
    pub app_path: Option<String>,
    pub app_name: String,
}

/// 解析当前应用的 `.app` 路径（开发环境回退到 `/Applications/NearDesk.app` 或当前可执行文件）。
pub fn resolve_app_bundle_path() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors() {
            if ancestor
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
            {
                return Some(ancestor.to_path_buf());
            }
        }
        #[cfg(target_os = "macos")]
        {
            let installed = PathBuf::from("/Applications/NearDesk.app");
            if installed.exists() {
                return Some(installed);
            }
        }
        return Some(exe);
    }
    None
}

/// 检测辅助功能与合成事件注入权限（非 macOS 平台恒为 true）。
///
/// macOS 上 `CGEventPost` 受 `kTCCServicePostEvent`（`CGPreflightPostEventAccess`）约束，
/// 覆盖安装 ad-hoc 签名的新版本后，可能出现 `AXIsProcessTrusted()` 仍返回 true（旧缓存/条目）
/// 而 `CGPreflightPostEventAccess()` 已为 false 导致「页面显示已授权但实际无法控制」的假阳性。
/// 因此必须两项同时通过才视为真正具备远程控制权限。
pub fn has_accessibility_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        #[link(name = "ApplicationServices", kind = "framework")]
        unsafe extern "C" {
            fn AXIsProcessTrusted() -> u8;
        }
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGPreflightPostEventAccess() -> u8;
        }
        unsafe { AXIsProcessTrusted() != 0 && CGPreflightPostEventAccess() != 0 }
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// 触发 macOS 辅助功能与合成事件权限注册与系统提示（非 macOS 平台恒为 true）。
#[allow(dead_code)]
pub fn request_accessibility_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::c_void;

        #[link(name = "ApplicationServices", kind = "framework")]
        unsafe extern "C" {
            static kAXTrustedCheckOptionPrompt: *const c_void;
            fn AXIsProcessTrustedWithOptions(options: *const c_void) -> u8;
        }

        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGRequestPostEventAccess() -> u8;
        }

        #[link(name = "CoreFoundation", kind = "framework")]
        unsafe extern "C" {
            static kCFBooleanTrue: *const c_void;
            static kCFTypeDictionaryKeyCallBacks: c_void;
            static kCFTypeDictionaryValueCallBacks: c_void;
            fn CFDictionaryCreate(
                allocator: *const c_void,
                keys: *const *const c_void,
                values: *const *const c_void,
                num_values: isize,
                key_callbacks: *const c_void,
                value_callbacks: *const c_void,
            ) -> *const c_void;
            fn CFRelease(cf: *const c_void);
        }

        unsafe {
            let post_ok = CGRequestPostEventAccess() != 0;
            let keys = [kAXTrustedCheckOptionPrompt];
            let values = [kCFBooleanTrue];
            let dict = CFDictionaryCreate(
                std::ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                1,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            if dict.is_null() {
                return has_accessibility_permission();
            }
            let ax_ok = AXIsProcessTrustedWithOptions(dict) != 0;
            CFRelease(dict);
            ax_ok && post_ok
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

pub fn query_macos_permissions() -> MacosPermissionsStatus {
    let app_path = resolve_app_bundle_path();
    let app_name = app_path
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("NearDesk.app")
        .to_string();

    MacosPermissionsStatus {
        supported: cfg!(target_os = "macos"),
        screen_recording: neardesk_capture::has_screen_capture_permission(),
        accessibility: has_accessibility_permission(),
        app_path: app_path.map(|p| p.to_string_lossy().into_owned()),
        app_name,
    }
}

/// 关闭辅助浮窗（主窗口关闭时调用）。
pub fn close_aux_windows(app: &AppHandle) {
    close_permission_drag_helper(app);
}

/// 在系统设置窗口下方弹出可拖动浮窗，方便将 NearDesk.app 直接拖入系统设置列表。
pub fn show_permission_drag_helper(app: &AppHandle, kind: &str) -> Result<(), String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, kind);
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    {
        let normalized_kind = if kind == "accessibility" {
            "accessibility"
        } else {
            "screen"
        };
        HELPER_MANUALLY_MOVED.store(false, Ordering::Release);

        let initial_pos = compute_helper_position(app);

        if let Some(win) = app.get_webview_window(HELPER_WINDOW_LABEL) {
            if let Some((x, y)) = initial_pos {
                let _ = win.set_position(tauri::LogicalPosition::new(x, y));
            }
            let _ = win.show();
            let _ = win.emit("permission-helper-kind", normalized_kind);
        } else {
            let url = format!("permission-helper.html?kind={normalized_kind}");
            let mut builder =
                WebviewWindowBuilder::new(app, HELPER_WINDOW_LABEL, WebviewUrl::App(url.into()))
                    .title("拖拽添加 NearDesk")
                    .inner_size(HELPER_WIDTH, HELPER_HEIGHT)
                    .resizable(false)
                    .decorations(false)
                    .transparent(true)
                    .always_on_top(true)
                    .skip_taskbar(true)
                    .focused(false)
                    .disable_drag_drop_handler()
                    .accept_first_mouse(true)
                    .visible(true);

            if let Some((x, y)) = initial_pos {
                builder = builder.position(x, y);
            } else {
                builder = builder.center();
            }

            let win = builder
                .build()
                .map_err(|err| format!("创建拖拽添加辅助窗口失败：{err}"))?;
            macos_impl::configure_floating_helper_window(app, &win);
        }

        // 系统设置启动并布局窗口需要几百毫秒，这里自动跟随定位到系统设置正下方；
        // 一旦用户手动拖动浮窗则立即停止自动重定位，避免抢控制权。
        let handle = app.clone();
        tauri::async_runtime::spawn(async move {
            for delay_ms in [260u64, 360, 480, 650, 900] {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                if HELPER_MANUALLY_MOVED.load(Ordering::Acquire) {
                    break;
                }
                let Some(win) = handle.get_webview_window(HELPER_WINDOW_LABEL) else {
                    break;
                };
                if let Some((x, y)) = compute_helper_position_from_settings(&handle) {
                    let _ = win.set_position(tauri::LogicalPosition::new(x, y));
                }
            }
        });

        Ok(())
    }
}

pub fn close_permission_drag_helper(app: &AppHandle) {
    if let Some(win) = app.get_webview_window(HELPER_WINDOW_LABEL) {
        let _ = win.destroy();
    }
}

pub fn reveal_app_in_finder() -> Result<String, String> {
    let path = resolve_app_bundle_path().ok_or_else(|| "未能定位当前应用路径".to_string())?;
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-R")
            .arg(&path)
            .spawn()
            .map_err(|err| format!("在访达中显示失败：{err}"))?;
        Ok(path.to_string_lossy().into_owned())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(path.to_string_lossy().into_owned())
    }
}

/// 清理 macOS TCC 中绑定旧版签名的失效授权记录（升级新版本后旧勾选失效时一键重置）。
pub fn reset_macos_permissions(
    app: &AppHandle,
    kind: Option<&str>,
) -> Result<MacosPermissionsStatus, String> {
    #[cfg(target_os = "macos")]
    {
        let bundle_id = app.config().identifier.as_str();
        let services: &[&str] = match kind {
            Some("screen") => &["ScreenCapture"],
            Some("accessibility") => &["Accessibility"],
            _ => &["ScreenCapture", "Accessibility"],
        };
        for service in services {
            let output = std::process::Command::new("tccutil")
                .args(["reset", service, bundle_id])
                .output()
                .map_err(|err| format!("执行 tccutil 失败：{err}"))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                return Err(if stderr.is_empty() {
                    format!("清理 {service} 旧授权记录失败（退出码 {:?}）", output.status.code())
                } else {
                    format!("清理 {service} 旧授权记录失败：{stderr}")
                });
            }
        }
        // 同步清理 PostEvent（CGEventPost 对应的独立 TCC 条目，部分系统版本可能不单独暴露，忽略失败）。
        if kind != Some("screen") {
            let _ = std::process::Command::new("tccutil")
                .args(["reset", "PostEvent", bundle_id])
                .output();
        }
        let status = query_macos_permissions();
        let _ = app.emit("neardesk-permissions-changed", &status);
        Ok(status)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, kind);
        Ok(query_macos_permissions())
    }
}

/// 可靠启动原生窗口拖动。
///
/// 在 macOS 上，`tao` 默认的 `drag_window()` 强依赖 `[NSApp currentEvent]` 非空；
/// 但 WKWebView 的 mousedown → IPC 往往晚于 AppKit 事件分发，导致 `currentEvent`
/// 为 nil 或已被后续事件替换，从而有概率拖不动。这里在必要时合成合法的
/// `LeftMouseDown` 事件交给 `performWindowDragWithEvent:`，彻底消除拖不动的问题。
pub fn start_window_drag(window: &WebviewWindow) -> Result<(), String> {
    if window.label() == HELPER_WINDOW_LABEL {
        HELPER_MANUALLY_MOVED.store(true, Ordering::Release);
    }

    #[cfg(target_os = "macos")]
    {
        macos_impl::start_window_drag_macos(window)
    }
    #[cfg(not(target_os = "macos"))]
    {
        window
            .start_dragging()
            .map_err(|err| format!("拖动窗口失败：{err}"))
    }
}

/// 在 macOS 上启动原生 `NSDraggingSession`，携带 `NearDesk.app` 的文件 URL 与图标，
/// 让用户可以直接从浮窗拖进「系统设置 → 隐私与安全性」列表完成添加。
pub fn start_drag_app_bundle(window: &WebviewWindow) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let path =
            resolve_app_bundle_path().ok_or_else(|| "未找到 NearDesk 应用路径".to_string())?;
        macos_impl::start_app_file_drag_macos(window, path)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = window;
        Err("仅 macOS 支持拖拽应用到系统设置".to_string())
    }
}

/// 切换原生相对鼠标锁定模式（macOS WKWebView 不支持 HTML5 Pointer Lock，
/// 这里通过 `CGAssociateMouseAndMouseCursorPosition(false)` + AppKit 本地 `NSEvent` 监听实现 360° 3D 游戏视角控制）。
///
/// 返回 `true` 表示由原生层接管；非 macOS 返回 `false`，前端改用标准 Web Pointer Lock。
pub fn set_relative_mouse_mode(
    window: &WebviewWindow,
    enabled: bool,
    anchor_x: Option<f64>,
    anchor_y: Option<f64>,
) -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    {
        macos_impl::set_relative_mouse_mode_macos(window, enabled, anchor_x, anchor_y)?;
        Ok(true)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (window, enabled, anchor_x, anchor_y);
        Ok(false)
    }
}

/// 窗口失焦或关闭时安全释放原生相对鼠标锁定，防止光标停留在隐藏/解耦状态。
pub fn release_relative_mouse_mode(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    {
        macos_impl::release_relative_mouse_mode_macos(app);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
    }
}

/// 判断外部进程通过 `CGEventPost` 注入的合成事件是否属于划词软件触发的 `Cmd+C` / `c` 干扰。
///
/// - 物理键盘输入（含虚拟 HID 驱动）的 `source_pid == 0`，永远放行；
/// - 仅拦截外部进程（`source_pid != 0 && source_pid != self_pid`）注入的 `kVK_ANSI_C`（8）
///   及伴随的 `Command` 修饰键变更（54 / 55），避免鼠标拖动或长按时向远端 Windows 误输 `c`，
///   同时不影响剪贴板工具的 `Cmd+V`（keyCode 9）粘贴。
#[cfg(any(target_os = "macos", test))]
fn is_external_synthetic_copy_event(
    source_pid: i64,
    self_pid: i64,
    is_flags_changed: bool,
    key_code: u16,
) -> bool {
    const K_VK_ANSI_C: u16 = 8;
    const K_VK_RIGHT_COMMAND: u16 = 54;
    const K_VK_COMMAND: u16 = 55;

    if source_pid == 0 || source_pid == self_pid {
        return false;
    }
    if is_flags_changed {
        key_code == K_VK_COMMAND || key_code == K_VK_RIGHT_COMMAND
    } else {
        key_code == K_VK_ANSI_C
    }
}

/// 开启或关闭 macOS 远程控制画面的「外部进程合成 `Cmd+C` 拦截守卫」。
///
/// 在 AppKit 事件分发最前端检查 `kCGEventSourceUnixProcessID`，仅在远控画布处于焦点时启用，
/// 从根本上消除 PopClip / Easydict / Bob / 欧路词典等在鼠标拖动、长按或延迟取词时注入的 `Cmd+C`。
pub fn set_synthetic_copy_guard(app: &AppHandle, enabled: bool) {
    #[cfg(target_os = "macos")]
    {
        macos_impl::set_synthetic_copy_guard_macos(app, enabled);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, enabled);
    }
}

#[cfg(target_os = "macos")]
fn clamp_to_monitor_logical(
    app: &AppHandle,
    target_x: f64,
    target_y: f64,
    anchor_cx: f64,
    anchor_cy: f64,
) -> (f64, f64) {
    let monitors = app.available_monitors().unwrap_or_default();
    let chosen = monitors
        .iter()
        .find(|m| {
            let scale = m.scale_factor().max(1.0);
            let mx = f64::from(m.position().x) / scale;
            let my = f64::from(m.position().y) / scale;
            let mw = f64::from(m.size().width) / scale;
            let mh = f64::from(m.size().height) / scale;
            anchor_cx >= mx && anchor_cx <= mx + mw && anchor_cy >= my && anchor_cy <= my + mh
        })
        .or_else(|| monitors.first());

    let Some(monitor) = chosen else {
        return (target_x.max(20.0), target_y.max(40.0));
    };

    let scale = monitor.scale_factor().max(1.0);
    let mx = f64::from(monitor.position().x) / scale;
    let my = f64::from(monitor.position().y) / scale;
    let mw = f64::from(monitor.size().width) / scale;
    let mh = f64::from(monitor.size().height) / scale;

    // 预留顶部菜单栏与底部 Dock 安全边距，避免浮窗被系统遮挡。
    let min_x = mx + 16.0;
    let max_x = (mx + mw - HELPER_WIDTH - 16.0).max(min_x);
    let min_y = my + 36.0;
    let max_y = (my + mh - HELPER_HEIGHT - 84.0).max(min_y);

    (target_x.clamp(min_x, max_x), target_y.clamp(min_y, max_y))
}

#[cfg(target_os = "macos")]
fn compute_helper_position_from_settings(app: &AppHandle) -> Option<(f64, f64)> {
    let (sx, sy, sw, sh) = macos_impl::find_system_settings_window_bounds()?;
    let desired_x = sx + (sw - HELPER_WIDTH) * 0.5;
    let desired_y = sy + sh + 12.0;
    Some(clamp_to_monitor_logical(
        app,
        desired_x,
        desired_y,
        sx + sw * 0.5,
        sy + sh * 0.5,
    ))
}

#[cfg(target_os = "macos")]
fn compute_helper_position(app: &AppHandle) -> Option<(f64, f64)> {
    if let Some(pos) = compute_helper_position_from_settings(app) {
        return Some(pos);
    }
    let primary = app.primary_monitor().ok().flatten()?;
    let scale = primary.scale_factor().max(1.0);
    let mx = f64::from(primary.position().x) / scale;
    let my = f64::from(primary.position().y) / scale;
    let mw = f64::from(primary.size().width) / scale;
    let mh = f64::from(primary.size().height) / scale;
    let x = mx + (mw - HELPER_WIDTH) * 0.5;
    let y = my + mh - HELPER_HEIGHT - 96.0;
    Some((x.max(mx + 16.0), y.max(my + 48.0)))
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, ProtocolObject};
    use objc2::{define_class, msg_send, AnyThread, MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSApplication, NSDragOperation, NSDraggingContext, NSDraggingItem, NSDraggingSession,
        NSDraggingSource, NSEvent, NSEventMask, NSEventType, NSPasteboardWriting,
        NSRunningApplication, NSScreen, NSWindow, NSWindowCollectionBehavior, NSWorkspace,
    };
    use objc2_core_foundation::{CFDictionary, CFNumber, CFString, CFType};
    use objc2_core_graphics::{
        kCGNullWindowID, kCGWindowBounds, kCGWindowLayer, kCGWindowOwnerName, kCGWindowOwnerPID,
        CGWindowListCopyWindowInfo, CGWindowListOption,
    };
    use objc2_foundation::{
        NSArray, NSObject, NSObjectProtocol, NSPoint, NSProcessInfo, NSRect, NSSize, NSString,
        NSURL,
    };
    use serde::Serialize;
    use std::cell::{Cell, RefCell};
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::ptr::NonNull;
    use tauri::{AppHandle, Emitter, Manager, WebviewWindow};

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "NearDeskAppDragSource"]
        struct AppDragSource;

        unsafe impl NSObjectProtocol for AppDragSource {}

        unsafe impl NSDraggingSource for AppDragSource {
            #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
            fn dragging_session_source_operation_mask(
                &self,
                _session: &NSDraggingSession,
                _context: NSDraggingContext,
            ) -> NSDragOperation {
                NSDragOperation::Copy | NSDragOperation::Link | NSDragOperation::Generic
            }
        }
    );

    impl AppDragSource {
        fn new(mtm: MainThreadMarker) -> Retained<Self> {
            let this = mtm.alloc::<Self>().set_ivars(());
            unsafe { msg_send![super(this), init] }
        }
    }

    #[derive(Clone, Copy, Serialize)]
    struct RelativeMouseDelta {
        dx: f64,
        dy: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct RawCGPoint {
        x: f64,
        y: f64,
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGMainDisplayID() -> u32;
        fn CGDisplayHideCursor(display: u32) -> i32;
        fn CGDisplayShowCursor(display: u32) -> i32;
        fn CGAssociateMouseAndMouseCursorPosition(connected: i32) -> i32;
        fn CGWarpMouseCursorPosition(new_cursor_position: RawCGPoint) -> i32;
        fn CGEventGetIntegerValueField(event: *mut std::ffi::c_void, field: u32) -> i64;
    }

    const K_CG_EVENT_SOURCE_UNIX_PROCESS_ID: u32 = 41;

    thread_local! {
        static DRAG_SOURCE_KEEPALIVE: RefCell<Option<Retained<AppDragSource>>> = const { RefCell::new(None) };
        static RELATIVE_MOUSE_MONITOR: RefCell<Option<Retained<AnyObject>>> = const { RefCell::new(None) };
        static RELATIVE_MOUSE_ACTIVE: Cell<bool> = const { Cell::new(false) };
        static RELATIVE_CURSOR_HIDDEN: Cell<bool> = const { Cell::new(false) };
        static SYNTHETIC_COPY_MONITOR: RefCell<Option<Retained<AnyObject>>> = const { RefCell::new(None) };
        static SYNTHETIC_COPY_GUARD_ACTIVE: Cell<bool> = const { Cell::new(false) };
    }

    fn cleanup_synthetic_copy_guard_on_main() {
        SYNTHETIC_COPY_GUARD_ACTIVE.set(false);
        SYNTHETIC_COPY_MONITOR.with(|slot| {
            if let Some(monitor) = slot.borrow_mut().take() {
                unsafe {
                    NSEvent::removeMonitor(&monitor);
                }
            }
        });
    }

    pub fn set_synthetic_copy_guard_macos(app: &AppHandle, enabled: bool) {
        let _ = app.run_on_main_thread(move || {
            if !enabled {
                cleanup_synthetic_copy_guard_on_main();
                return;
            }
            if SYNTHETIC_COPY_GUARD_ACTIVE.get() {
                return;
            }
            let self_pid = i64::from(std::process::id());
            let block = RcBlock::new(move |event_ptr: NonNull<NSEvent>| -> *mut NSEvent {
                if !SYNTHETIC_COPY_GUARD_ACTIVE.get() {
                    return event_ptr.as_ptr();
                }
                let event = unsafe { event_ptr.as_ref() };
                let cg_event: *mut std::ffi::c_void = unsafe { msg_send![event, CGEvent] };
                if cg_event.is_null() {
                    return event_ptr.as_ptr();
                }
                let source_pid = unsafe {
                    CGEventGetIntegerValueField(cg_event, K_CG_EVENT_SOURCE_UNIX_PROCESS_ID)
                };
                let ty = event.r#type();
                let is_flags_changed = ty == NSEventType::FlagsChanged;
                let key_code = event.keyCode();
                if super::is_external_synthetic_copy_event(
                    source_pid,
                    self_pid,
                    is_flags_changed,
                    key_code,
                ) {
                    tracing::debug!(
                        source_pid,
                        key_code,
                        is_flags_changed,
                        "已拦截 macOS 外部进程注入的合成 Cmd+C / KeyC 事件"
                    );
                    return std::ptr::null_mut();
                }
                event_ptr.as_ptr()
            });

            let mask =
                NSEventMask::KeyDown | NSEventMask::KeyUp | NSEventMask::FlagsChanged;
            let monitor =
                unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &block) };
            if let Some(monitor) = monitor {
                SYNTHETIC_COPY_MONITOR.with(|slot| {
                    *slot.borrow_mut() = Some(monitor);
                });
                SYNTHETIC_COPY_GUARD_ACTIVE.set(true);
            }
        });
    }

    fn cleanup_relative_mouse_on_main(app: Option<&AppHandle>) {
        let was_active = RELATIVE_MOUSE_ACTIVE.replace(false);
        RELATIVE_MOUSE_MONITOR.with(|slot| {
            if let Some(monitor) = slot.borrow_mut().take() {
                unsafe {
                    NSEvent::removeMonitor(&monitor);
                }
            }
        });
        unsafe {
            let _ = CGAssociateMouseAndMouseCursorPosition(1);
            if RELATIVE_CURSOR_HIDDEN.replace(false) {
                let _ = CGDisplayShowCursor(CGMainDisplayID());
            }
        }
        if was_active {
            if let Some(app) = app {
                if let Some(win) = app.get_webview_window("main") {
                    let _ = win.emit("neardesk-relative-mouse-state", false);
                }
            }
        }
    }

    pub fn release_relative_mouse_mode_macos(app: &AppHandle) {
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            cleanup_relative_mouse_on_main(Some(&handle));
        });
    }

    pub fn set_relative_mouse_mode_macos(
        window: &WebviewWindow,
        enabled: bool,
        anchor_x: Option<f64>,
        anchor_y: Option<f64>,
    ) -> Result<(), String> {
        let win_clone = window.clone();
        window
            .run_on_main_thread(move || {
                if !enabled {
                    cleanup_relative_mouse_on_main(Some(win_clone.app_handle()));
                    return;
                }
                if RELATIVE_MOUSE_ACTIVE.get() {
                    let _ = win_clone.emit("neardesk-relative-mouse-state", true);
                    return;
                }
                let Some(mtm) = MainThreadMarker::new() else {
                    return;
                };
                let Ok(raw) = win_clone.ns_window() else {
                    return;
                };
                if raw.is_null() {
                    return;
                }
                let ns_win = unsafe { &*(raw as *const NSWindow) };
                ns_win.makeKeyAndOrderFront(None);
                ns_win.setAcceptsMouseMovedEvents(true);
                let frame = ns_win.frame();
                let primary_h = NSScreen::screens(mtm)
                    .firstObject()
                    .map(|screen| screen.frame().size.height)
                    .unwrap_or(frame.origin.y + frame.size.height);
                let win_top_quartz = primary_h - (frame.origin.y + frame.size.height);
                let target_x = frame.origin.x + anchor_x.unwrap_or(frame.size.width * 0.5);
                let target_y = win_top_quartz + anchor_y.unwrap_or(frame.size.height * 0.5);

                unsafe {
                    // 先解耦硬件鼠标与光标，再瞬移光标到画面中央，可避免产生虚假跳变 delta 及 250ms 事件抑制。
                    let _ = CGAssociateMouseAndMouseCursorPosition(0);
                    let _ = CGWarpMouseCursorPosition(RawCGPoint {
                        x: target_x,
                        y: target_y,
                    });
                    if !RELATIVE_CURSOR_HIDDEN.replace(true) {
                        let _ = CGDisplayHideCursor(CGMainDisplayID());
                    }
                }

                let emit_win = win_clone.clone();
                let block = RcBlock::new(move |event_ptr: NonNull<NSEvent>| -> *mut NSEvent {
                    if !RELATIVE_MOUSE_ACTIVE.get() {
                        return event_ptr.as_ptr();
                    }
                    let event = unsafe { event_ptr.as_ref() };
                    let dx = event.deltaX();
                    let dy = event.deltaY();
                    if dx != 0.0 || dy != 0.0 {
                        let _ = emit_win.emit("neardesk-relative-mouse", RelativeMouseDelta { dx, dy });
                    }
                    // 消费移动/拖拽事件避免 WKWebView 再触发绝对坐标 mousemove；点击/滚轮/键盘不受影响。
                    std::ptr::null_mut()
                });

                let mask = NSEventMask::MouseMoved
                    | NSEventMask::LeftMouseDragged
                    | NSEventMask::RightMouseDragged
                    | NSEventMask::OtherMouseDragged;
                let monitor =
                    unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &block) };
                if let Some(monitor) = monitor {
                    RELATIVE_MOUSE_MONITOR.with(|slot| {
                        *slot.borrow_mut() = Some(monitor);
                    });
                    RELATIVE_MOUSE_ACTIVE.set(true);
                    let _ = win_clone.emit("neardesk-relative-mouse-state", true);
                } else {
                    cleanup_relative_mouse_on_main(Some(win_clone.app_handle()));
                }
            })
            .map_err(|err| format!("切换 macOS 相对鼠标模式失败：{err}"))
    }

    fn resolve_or_synthesize_mousedown(
        mtm: MainThreadMarker,
        ns_window: &NSWindow,
    ) -> Option<Retained<NSEvent>> {
        let window_number = ns_window.windowNumber();
        let app = NSApplication::sharedApplication(mtm);
        if let Some(current) = app.currentEvent() {
            let ty = current.r#type();
            if (ty == NSEventType::LeftMouseDown || ty == NSEventType::LeftMouseDragged)
                && current.windowNumber() == window_number
            {
                return Some(current);
            }
        }

        let screen_pt = NSEvent::mouseLocation();
        let win_pt = ns_window.convertPointFromScreen(screen_pt);
        let modifiers = NSEvent::modifierFlags_class();
        let timestamp = NSProcessInfo::processInfo().systemUptime();

        NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            NSEventType::LeftMouseDown,
            win_pt,
            modifiers,
            timestamp,
            window_number,
            None,
            0,
            1,
            1.0,
        )
    }

    pub fn configure_floating_helper_window(app: &AppHandle, win: &WebviewWindow) {
        let win_clone = win.clone();
        let _ = app.run_on_main_thread(move || {
            let Ok(raw) = win_clone.ns_window() else {
                return;
            };
            if raw.is_null() {
                return;
            }
            unsafe {
                let ns_win = &*(raw as *const NSWindow);
                // NSFloatingWindowLevel (3) 足够浮在系统设置上方，同时不干扰全屏或屏保。
                ns_win.setLevel(3);
                ns_win.setCollectionBehavior(
                    NSWindowCollectionBehavior::CanJoinAllSpaces
                        | NSWindowCollectionBehavior::Transient,
                );
            }
        });
    }

    pub fn start_window_drag_macos(window: &WebviewWindow) -> Result<(), String> {
        let win_clone = window.clone();
        window
            .run_on_main_thread(move || {
                // 只有在鼠标左键仍然按下时才进入系统拖动循环，避免快速点击后卡住拖动。
                if (NSEvent::pressedMouseButtons() & 1) == 0 {
                    return;
                }
                let Some(mtm) = MainThreadMarker::new() else {
                    return;
                };
                let Ok(raw) = win_clone.ns_window() else {
                    return;
                };
                if raw.is_null() {
                    return;
                }
                let ns_window = unsafe { &*(raw as *const NSWindow) };
                if let Some(event) = resolve_or_synthesize_mousedown(mtm, ns_window) {
                    ns_window.performWindowDragWithEvent(&event);
                }
            })
            .map_err(|err| format!("调度 macOS 窗口拖动失败：{err}"))
    }

    pub fn start_app_file_drag_macos(
        window: &WebviewWindow,
        app_path: PathBuf,
    ) -> Result<(), String> {
        let win_clone = window.clone();
        let path_str = app_path.to_string_lossy().into_owned();
        window
            .run_on_main_thread(move || {
                if (NSEvent::pressedMouseButtons() & 1) == 0 {
                    return;
                }
                let Some(mtm) = MainThreadMarker::new() else {
                    return;
                };
                let Ok(raw) = win_clone.ns_window() else {
                    return;
                };
                if raw.is_null() {
                    return;
                }
                let ns_window = unsafe { &*(raw as *const NSWindow) };
                let Some(content_view) = ns_window.contentView() else {
                    return;
                };
                let Some(event) = resolve_or_synthesize_mousedown(mtm, ns_window) else {
                    return;
                };

                let ns_path = NSString::from_str(&path_str);
                let file_url = NSURL::fileURLWithPath(&ns_path);
                let writer: &ProtocolObject<dyn NSPasteboardWriting> =
                    ProtocolObject::from_ref(&*file_url);
                let drag_item =
                    NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), writer);

                let icon = NSWorkspace::sharedWorkspace().iconForFile(&ns_path);
                icon.setSize(NSSize::new(56.0, 56.0));

                let screen_pt = NSEvent::mouseLocation();
                let win_pt = ns_window.convertPointFromScreen(screen_pt);
                let view_pt = content_view.convertPoint_fromView(win_pt, None);
                let drag_frame = NSRect::new(
                    NSPoint::new(view_pt.x - 28.0, view_pt.y - 28.0),
                    NSSize::new(56.0, 56.0),
                );
                let icon_obj: &AnyObject = &icon;
                unsafe {
                    drag_item.setDraggingFrame_contents(drag_frame, Some(icon_obj));
                }

                let items = NSArray::from_retained_slice(&[drag_item]);
                let source = AppDragSource::new(mtm);
                let source_proto: &ProtocolObject<dyn NSDraggingSource> =
                    ProtocolObject::from_ref(&*source);
                DRAG_SOURCE_KEEPALIVE.with(|slot| {
                    *slot.borrow_mut() = Some(source.clone());
                });

                let _session = content_view.beginDraggingSessionWithItems_event_source(
                    &items,
                    &event,
                    source_proto,
                );
            })
            .map_err(|err| format!("启动 macOS 应用拖拽失败：{err}"))
    }

    fn dict_i64(dict: &CFDictionary, key: &CFString) -> Option<i64> {
        let raw = unsafe { dict.value(key as *const CFString as *const std::ffi::c_void) };
        if raw.is_null() {
            return None;
        }
        let cf_type = unsafe { &*(raw as *const CFType) };
        let num = cf_type.downcast_ref::<CFNumber>()?;
        num.as_i64()
    }

    fn dict_f64(dict: &CFDictionary, key: &CFString) -> Option<f64> {
        let raw = unsafe { dict.value(key as *const CFString as *const std::ffi::c_void) };
        if raw.is_null() {
            return None;
        }
        let cf_type = unsafe { &*(raw as *const CFType) };
        let num = cf_type.downcast_ref::<CFNumber>()?;
        num.as_f64().or_else(|| num.as_i64().map(|v| v as f64))
    }

    fn dict_string(dict: &CFDictionary, key: &CFString) -> Option<String> {
        let raw = unsafe { dict.value(key as *const CFString as *const std::ffi::c_void) };
        if raw.is_null() {
            return None;
        }
        let cf_type = unsafe { &*(raw as *const CFType) };
        let s = cf_type.downcast_ref::<CFString>()?;
        Some(s.to_string())
    }

    fn dict_bounds(dict: &CFDictionary, key: &CFString) -> Option<(f64, f64, f64, f64)> {
        let raw = unsafe { dict.value(key as *const CFString as *const std::ffi::c_void) };
        if raw.is_null() {
            return None;
        }
        let cf_type = unsafe { &*(raw as *const CFType) };
        let bounds = cf_type.downcast_ref::<CFDictionary>()?;
        let kx = CFString::from_static_str("X");
        let ky = CFString::from_static_str("Y");
        let kw = CFString::from_static_str("Width");
        let kh = CFString::from_static_str("Height");
        Some((
            dict_f64(bounds, &kx)?,
            dict_f64(bounds, &ky)?,
            dict_f64(bounds, &kw)?,
            dict_f64(bounds, &kh)?,
        ))
    }

    pub fn find_system_settings_window_bounds() -> Option<(f64, f64, f64, f64)> {
        let bundle_id = NSString::from_str("com.apple.systempreferences");
        let running =
            NSRunningApplication::runningApplicationsWithBundleIdentifier(&bundle_id);
        let mut settings_pids = HashSet::new();
        for app in running.iter() {
            let pid = app.processIdentifier();
            if pid > 0 {
                settings_pids.insert(i64::from(pid));
            }
        }

        let options = CGWindowListOption::OptionOnScreenOnly
            | CGWindowListOption::ExcludeDesktopElements;
        let list = CGWindowListCopyWindowInfo(options, kCGNullWindowID)?;
        let count = list.count();

        let mut best: Option<(f64, (f64, f64, f64, f64))> = None;
        for idx in 0..count {
            let raw = unsafe { list.value_at_index(idx) };
            if raw.is_null() {
                continue;
            }
            let cf_type = unsafe { &*(raw as *const CFType) };
            let Some(dict) = cf_type.downcast_ref::<CFDictionary>() else {
                continue;
            };

            let layer = unsafe { dict_i64(dict, kCGWindowLayer) }.unwrap_or(-1);
            if layer != 0 {
                continue;
            }

            let pid_match = unsafe { dict_i64(dict, kCGWindowOwnerPID) }
                .is_some_and(|pid| settings_pids.contains(&pid));
            let name_match = if !pid_match {
                unsafe { dict_string(dict, kCGWindowOwnerName) }.is_some_and(|name| {
                    matches!(
                        name.as_str(),
                        "System Settings" | "系统设置" | "System Preferences" | "系统偏好设置"
                    )
                })
            } else {
                false
            };

            if !pid_match && !name_match {
                continue;
            }

            let Some((x, y, w, h)) = (unsafe { dict_bounds(dict, kCGWindowBounds) }) else {
                continue;
            };
            if w < 360.0 || h < 260.0 {
                continue;
            }

            let area = w * h;
            if best.is_none_or(|(best_area, _)| area > best_area) {
                best = Some((area, (x, y, w, h)));
            }
        }

        best.map(|(_, rect)| rect)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_only_external_process_synthetic_copy_events() {
        let self_pid = 1234;
        let popclip_pid = 5678;

        // 物理键盘（source_pid == 0）的任何按键（含 c 与 Command）都必须放行
        assert!(!is_external_synthetic_copy_event(0, self_pid, false, 8));
        assert!(!is_external_synthetic_copy_event(0, self_pid, true, 55));
        assert!(!is_external_synthetic_copy_event(0, self_pid, true, 54));

        // 本进程自身事件放行
        assert!(!is_external_synthetic_copy_event(self_pid, self_pid, false, 8));

        // 外部进程注入的 KeyC（8）及伴随 Command（54/55）修饰键变更必须拦截
        assert!(is_external_synthetic_copy_event(popclip_pid, self_pid, false, 8));
        assert!(is_external_synthetic_copy_event(popclip_pid, self_pid, true, 55));
        assert!(is_external_synthetic_copy_event(popclip_pid, self_pid, true, 54));

        // 外部剪贴板工具注入的 Cmd+V（keyCode 9）及其他普通键保持放行
        assert!(!is_external_synthetic_copy_event(popclip_pid, self_pid, false, 9));
        assert!(!is_external_synthetic_copy_event(popclip_pid, self_pid, true, 56));
    }
}
