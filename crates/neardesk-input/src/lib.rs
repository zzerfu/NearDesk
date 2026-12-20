//! 键鼠注入层。
//!
//! 主控端只发送「相对屏幕的比例坐标」，由这里换算成被控端的绝对坐标并注入，
//! 因此两端 DPI / Retina 缩放不一致也不会出现偏移。

pub mod ipc;
pub mod service_client;

pub use ipc::InputServiceStatus;
pub use service_client::{query_service_status, run_elevated_service_action, ServiceAction};

use anyhow::{Context, Result};
#[cfg(not(target_os = "macos"))]
use enigo::Coordinate;
use enigo::{Axis, Button, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use neardesk_protocol::{InputEvent, MouseBtn, ScreenInfo};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

/// 指针坐标系换算。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointerSpace {
    /// 逻辑宽度（用于把 0.0~1.0 的比例还原成真实坐标）。
    pub width: f32,
    pub height: f32,
    /// 显示器在虚拟桌面中的原点，多屏时用于偏移。
    pub origin_x: i32,
    pub origin_y: i32,
}

impl PointerSpace {
    pub fn from_screen(screen: &ScreenInfo) -> Self {
        Self {
            width: pointer_width(screen),
            height: pointer_height(screen),
            origin_x: screen.origin_x,
            origin_y: screen.origin_y,
        }
    }

    pub fn with_origin(mut self, x: i32, y: i32) -> Self {
        self.origin_x = x;
        self.origin_y = y;
        self
    }

    /// 把比例坐标映射成绝对坐标，自动夹到屏幕范围内。
    pub fn map(&self, x_ratio: f64, y_ratio: f64) -> (i32, i32) {
        let x = x_ratio.clamp(0.0, 1.0) * self.width as f64;
        let y = y_ratio.clamp(0.0, 1.0) * self.height as f64;
        // 边界处 -1，避免落在屏幕外一像素导致点击丢失。
        let x = (x.round() as i32).min(self.width as i32 - 1) + self.origin_x;
        let y = (y.round() as i32).min(self.height as i32 - 1) + self.origin_y;
        (x.max(self.origin_x), y.max(self.origin_y))
    }
}

/// macOS 上 enigo / CGEvent 用的是逻辑点，Windows 上是物理像素。
#[cfg(target_os = "macos")]
fn pointer_width(screen: &ScreenInfo) -> f32 {
    screen.logical_width()
}

#[cfg(target_os = "macos")]
fn pointer_height(screen: &ScreenInfo) -> f32 {
    screen.logical_height()
}

#[cfg(not(target_os = "macos"))]
fn pointer_width(screen: &ScreenInfo) -> f32 {
    screen.width as f32
}

#[cfg(not(target_os = "macos"))]
fn pointer_height(screen: &ScreenInfo) -> f32 {
    screen.height as f32
}

/// 键鼠注入器。`enigo` 在 macOS 上是 `Send`，但我们仍然固定在一个线程里使用它。
pub struct InputInjector {
    enigo: Enigo,
    pointer: PointerSpace,
    swap_cmd_ctrl: bool,
    allow_input: bool,
    held_keys: HashSet<Key>,
    held_buttons: [bool; 3],
    #[cfg(target_os = "macos")]
    macos_mouse: macos_mouse::MacosMouseInjector,
}

impl InputInjector {
    pub fn new(screen: &ScreenInfo, swap_cmd_ctrl: bool, allow_input: bool) -> Result<Self> {
        #[cfg(target_os = "macos")]
        if !macos_mouse::has_post_event_permission() {
            anyhow::bail!("未获得 macOS 合成事件注入权限（PostEvent），请确认已在辅助功能中重新授权并重启应用");
        }
        let settings = Settings {
            // 启用 Windows 原生相对位移（MOUSEEVENTF_MOVE，不转成绝对坐标），
            // 确保 3D 游戏通过 Raw Input / DirectInput 读取鼠标视角移动生效；
            // 常规桌面 Coordinate::Abs 路径不受此选项影响。
            windows_subject_to_mouse_speed_and_acceleration_level: true,
            ..Settings::default()
        };
        let enigo = Enigo::new(&settings)
            .map_err(|err| anyhow::anyhow!("初始化输入注入失败：{err}"))
            .context("请确认已授予辅助功能权限")?;
        Ok(Self {
            enigo,
            pointer: PointerSpace::from_screen(screen),
            swap_cmd_ctrl,
            allow_input,
            held_keys: HashSet::new(),
            held_buttons: [false; 3],
            #[cfg(target_os = "macos")]
            macos_mouse: macos_mouse::MacosMouseInjector::new(),
        })
    }

    pub fn pointer(&self) -> PointerSpace {
        self.pointer
    }

    pub fn has_held_inputs(&self) -> bool {
        !self.held_keys.is_empty() || self.held_buttons.iter().any(|&held| held)
    }

    /// 释放所有当前仍处于按下状态的按键与鼠标按钮，防止窗口失焦或断连时卡键。
    ///
    /// 先释放普通键、再释放修饰键（Ctrl / Shift / Alt / Meta），避免在 Windows 上
    /// 先松开 Ctrl 导致尚未抬起的字母键（如 C）在无修饰状态下落入中文输入法。
    pub fn release_all(&mut self) {
        let mut normal_keys = Vec::new();
        let mut modifier_keys = Vec::new();
        for key in self.held_keys.drain() {
            if is_modifier_key(key) {
                modifier_keys.push(key);
            } else {
                normal_keys.push(key);
            }
        }
        for key in normal_keys.into_iter().chain(modifier_keys) {
            let _ = self.enigo.key(key, Direction::Release);
        }
        let buttons = [
            (0usize, MouseBtn::Left, Button::Left),
            (1usize, MouseBtn::Middle, Button::Middle),
            (2usize, MouseBtn::Right, Button::Right),
        ];
        for (idx, proto_btn, btn) in buttons {
            if self.held_buttons[idx] {
                self.held_buttons[idx] = false;
                #[cfg(target_os = "macos")]
                {
                    let _ = btn;
                    let _ = self
                        .macos_mouse
                        .button(proto_btn, false, &self.held_keys);
                }
                #[cfg(not(target_os = "macos"))]
                {
                    let _ = proto_btn;
                    let _ = self.enigo.button(btn, Direction::Release);
                }
            }
        }
    }

    pub fn apply(&mut self, event: &InputEvent) -> Result<()> {
        if !self.allow_input {
            return Ok(());
        }
        match event {
            InputEvent::MouseMove { x_ratio, y_ratio } => {
                let (x, y) = self.pointer.map(*x_ratio, *y_ratio);
                #[cfg(target_os = "macos")]
                {
                    self.macos_mouse
                        .move_to(x, y, &self.held_buttons, &self.held_keys)?;
                }
                #[cfg(not(target_os = "macos"))]
                {
                    self.enigo.move_mouse(x, y, Coordinate::Abs)?;
                }
            }
            InputEvent::MouseMoveRel { dx, dy } => {
                if *dx != 0 || *dy != 0 {
                    #[cfg(target_os = "macos")]
                    {
                        self.macos_mouse
                            .move_rel(*dx, *dy, &self.held_buttons, &self.held_keys)?;
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        self.enigo.move_mouse(*dx, *dy, Coordinate::Rel)?;
                    }
                }
            }
            InputEvent::MouseButton { button, down } => {
                let (idx, btn) = match button {
                    MouseBtn::Left => (0, Button::Left),
                    MouseBtn::Middle => (1, Button::Middle),
                    MouseBtn::Right => (2, Button::Right),
                };
                self.held_buttons[idx] = *down;
                #[cfg(target_os = "macos")]
                {
                    let _ = btn;
                    self.macos_mouse.button(*button, *down, &self.held_keys)?;
                }
                #[cfg(not(target_os = "macos"))]
                {
                    let direction = if *down {
                        Direction::Press
                    } else {
                        Direction::Release
                    };
                    self.enigo.button(btn, direction)?;
                }
            }
            InputEvent::MouseWheel { delta_x, delta_y } => {
                if *delta_y != 0 {
                    self.enigo.scroll(*delta_y, Axis::Vertical)?;
                }
                if *delta_x != 0 {
                    self.enigo.scroll(*delta_x, Axis::Horizontal)?;
                }
            }
            InputEvent::Key { code, key, down } => {
                if let Some(mapped) = map_key(code, key, self.swap_cmd_ctrl) {
                    #[cfg(target_os = "macos")]
                    if let Key::Unicode(ch) = mapped {
                        // macOS 上 enigo::Key::Unicode 会调用 HIToolbox 的 TISGetInputSourceProperty，
                        // 该 API 内部断言在主线程执行（dispatch_assert_queue(main)），
                        // 在后台输入线程调用会直接触发 EXC_BREAKPOINT (SIGTRAP) 崩溃。
                        // 改为在按下时用线程安全的 CGEventKeyboardSetUnicodeString（enigo.text）注入。
                        if *down {
                            let mut buf = [0u8; 4];
                            self.enigo.text(ch.encode_utf8(&mut buf))?;
                        }
                        return Ok(());
                    }
                    if *down {
                        self.held_keys.insert(mapped);
                    } else {
                        self.held_keys.remove(&mapped);
                    }
                    let direction = if *down {
                        Direction::Press
                    } else {
                        Direction::Release
                    };
                    self.enigo.key(mapped, direction)?;
                }
            }
            InputEvent::Text { content } => {
                self.enigo.text(content)?;
            }
            InputEvent::ReleaseModifiers => {
                self.release_all();
            }
        }
        Ok(())
    }
}

/// 把浏览器 `KeyboardEvent` 的 `code` / `key` 映射成 enigo 按键。
///
/// 物理键位 `code` 优先匹配，确保按下与抬起永远映射到同一个 `Key`（不会因为先松开
/// Shift 导致 `keydown` 发 `'A'` 而 `keyup` 发 `'a'`，也不会因 macOS Option 组合键
/// 产生 `ç` 等变体字符破坏快捷键）。
pub fn map_key(code: &str, key: &str, swap_cmd_ctrl: bool) -> Option<Key> {
    match code {
        "MetaLeft" | "MetaRight" => Some(if swap_cmd_ctrl {
            Key::Control
        } else {
            Key::Meta
        }),
        "ControlLeft" | "ControlRight" => Some(if swap_cmd_ctrl {
            Key::Meta
        } else {
            Key::Control
        }),
        "AltLeft" | "AltRight" => Some(Key::Alt),
        "ShiftLeft" | "ShiftRight" => Some(Key::Shift),
        "CapsLock" => Some(Key::CapsLock),
        "Enter" | "NumpadEnter" => Some(Key::Return),
        "Backspace" => Some(Key::Backspace),
        "Tab" => Some(Key::Tab),
        "Space" => Some(Key::Space),
        "Escape" => Some(Key::Escape),
        "Delete" => Some(Key::Delete),
        // macOS 没有 Insert 键，enigo 在该平台也不提供这个变体。
        #[cfg(not(target_os = "macos"))]
        "Insert" => Some(Key::Insert),
        "Home" => Some(Key::Home),
        "End" => Some(Key::End),
        "PageUp" => Some(Key::PageUp),
        "PageDown" => Some(Key::PageDown),
        "ArrowUp" => Some(Key::UpArrow),
        "ArrowDown" => Some(Key::DownArrow),
        "ArrowLeft" => Some(Key::LeftArrow),
        "ArrowRight" => Some(Key::RightArrow),
        "F1" => Some(Key::F1),
        "F2" => Some(Key::F2),
        "F3" => Some(Key::F3),
        "F4" => Some(Key::F4),
        "F5" => Some(Key::F5),
        "F6" => Some(Key::F6),
        "F7" => Some(Key::F7),
        "F8" => Some(Key::F8),
        "F9" => Some(Key::F9),
        "F10" => Some(Key::F10),
        "F11" => Some(Key::F11),
        "F12" => Some(Key::F12),
        "F13" => Some(Key::F13),
        "F14" => Some(Key::F14),
        "F15" => Some(Key::F15),
        "F16" => Some(Key::F16),
        "F17" => Some(Key::F17),
        "F18" => Some(Key::F18),
        "F19" => Some(Key::F19),
        "F20" => Some(Key::F20),
        "NumpadAdd" => Some(Key::Add),
        "NumpadSubtract" => Some(Key::Subtract),
        "NumpadMultiply" => Some(Key::Multiply),
        "NumpadDivide" => Some(Key::Divide),
        "NumpadDecimal" => Some(Key::Decimal),
        _ => map_physical_char(code).or_else(|| map_fallback_char(key)),
    }
}

fn map_physical_char(code: &str) -> Option<Key> {
    #[cfg(target_os = "macos")]
    {
        // macOS 上直接映射 HIToolbox 虚拟键码，避免 enigo::Key::Unicode 每次按键扫描 256 次输入法布局导致延迟。
        let vk = match code {
            "KeyA" => 0x00,
            "KeyS" => 0x01,
            "KeyD" => 0x02,
            "KeyF" => 0x03,
            "KeyH" => 0x04,
            "KeyG" => 0x05,
            "KeyZ" => 0x06,
            "KeyX" => 0x07,
            "KeyC" => 0x08,
            "KeyV" => 0x09,
            "KeyB" => 0x0B,
            "KeyQ" => 0x0C,
            "KeyW" => 0x0D,
            "KeyE" => 0x0E,
            "KeyR" => 0x0F,
            "KeyY" => 0x10,
            "KeyT" => 0x11,
            "Digit1" => 0x12,
            "Digit2" => 0x13,
            "Digit3" => 0x14,
            "Digit4" => 0x15,
            "Digit6" => 0x16,
            "Digit5" => 0x17,
            "Equal" => 0x18,
            "Digit9" => 0x19,
            "Digit7" => 0x1A,
            "Minus" => 0x1B,
            "Digit8" => 0x1C,
            "Digit0" => 0x1D,
            "BracketRight" => 0x1E,
            "KeyO" => 0x1F,
            "KeyU" => 0x20,
            "BracketLeft" => 0x21,
            "KeyI" => 0x22,
            "KeyP" => 0x23,
            "KeyL" => 0x25,
            "KeyJ" => 0x26,
            "Quote" => 0x27,
            "KeyK" => 0x28,
            "Semicolon" => 0x29,
            "Backslash" => 0x2A,
            "Comma" => 0x2B,
            "Slash" => 0x2C,
            "KeyN" => 0x2D,
            "KeyM" => 0x2E,
            "Period" => 0x2F,
            "Backquote" => 0x32,
            "IntlBackslash" => 0x0A,
            "NumpadEqual" => 0x51,
            "IntlYen" => 0x5D,
            "IntlRo" => 0x5E,
            "Numpad0" => return Some(Key::Numpad0),
            "Numpad1" => return Some(Key::Numpad1),
            "Numpad2" => return Some(Key::Numpad2),
            "Numpad3" => return Some(Key::Numpad3),
            "Numpad4" => return Some(Key::Numpad4),
            "Numpad5" => return Some(Key::Numpad5),
            "Numpad6" => return Some(Key::Numpad6),
            "Numpad7" => return Some(Key::Numpad7),
            "Numpad8" => return Some(Key::Numpad8),
            "Numpad9" => return Some(Key::Numpad9),
            _ => return None,
        };
        return Some(Key::Other(vk));
    }

    #[cfg(target_os = "windows")]
    {
        // Windows 上直接映射标准虚拟键码（VK_*），避免 enigo::Key::Unicode 依赖前台窗口
        // 键盘布局调用 VkKeyScanExW 失败后回退成 KEYEVENTF_UNICODE（会无视 Ctrl 并在按下/抬起
        // 两次注入字符，导致 Mac 控 Win 按 Cmd+C 等快捷键时触发中文输入法输入残留字母）。
        let vk: u32 = match code {
            "KeyA" => 0x41,
            "KeyB" => 0x42,
            "KeyC" => 0x43,
            "KeyD" => 0x44,
            "KeyE" => 0x45,
            "KeyF" => 0x46,
            "KeyG" => 0x47,
            "KeyH" => 0x48,
            "KeyI" => 0x49,
            "KeyJ" => 0x4A,
            "KeyK" => 0x4B,
            "KeyL" => 0x4C,
            "KeyM" => 0x4D,
            "KeyN" => 0x4E,
            "KeyO" => 0x4F,
            "KeyP" => 0x50,
            "KeyQ" => 0x51,
            "KeyR" => 0x52,
            "KeyS" => 0x53,
            "KeyT" => 0x54,
            "KeyU" => 0x55,
            "KeyV" => 0x56,
            "KeyW" => 0x57,
            "KeyX" => 0x58,
            "KeyY" => 0x59,
            "KeyZ" => 0x5A,
            "Digit0" => 0x30,
            "Digit1" => 0x31,
            "Digit2" => 0x32,
            "Digit3" => 0x33,
            "Digit4" => 0x34,
            "Digit5" => 0x35,
            "Digit6" => 0x36,
            "Digit7" => 0x37,
            "Digit8" => 0x38,
            "Digit9" => 0x39,
            "Numpad0" => return Some(Key::Numpad0),
            "Numpad1" => return Some(Key::Numpad1),
            "Numpad2" => return Some(Key::Numpad2),
            "Numpad3" => return Some(Key::Numpad3),
            "Numpad4" => return Some(Key::Numpad4),
            "Numpad5" => return Some(Key::Numpad5),
            "Numpad6" => return Some(Key::Numpad6),
            "Numpad7" => return Some(Key::Numpad7),
            "Numpad8" => return Some(Key::Numpad8),
            "Numpad9" => return Some(Key::Numpad9),
            "Minus" => 0xBD,         // VK_OEM_MINUS
            "Equal" => 0xBB,         // VK_OEM_PLUS
            "BracketLeft" => 0xDB,   // VK_OEM_4
            "BracketRight" => 0xDD,  // VK_OEM_6
            "Backslash" => 0xDC,     // VK_OEM_5
            "Semicolon" => 0xBA,     // VK_OEM_1
            "Quote" => 0xDE,         // VK_OEM_7
            "Comma" => 0xBC,         // VK_OEM_COMMA
            "Period" => 0xBE,        // VK_OEM_PERIOD
            "Slash" => 0xBF,         // VK_OEM_2
            "Backquote" => 0xC0,     // VK_OEM_3
            "IntlBackslash" => 0xE2, // VK_OEM_102
            _ => return None,
        };
        return Some(Key::Other(vk));
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let ch = match code {
            "KeyA" => 'a',
            "KeyB" => 'b',
            "KeyC" => 'c',
            "KeyD" => 'd',
            "KeyE" => 'e',
            "KeyF" => 'f',
            "KeyG" => 'g',
            "KeyH" => 'h',
            "KeyI" => 'i',
            "KeyJ" => 'j',
            "KeyK" => 'k',
            "KeyL" => 'l',
            "KeyM" => 'm',
            "KeyN" => 'n',
            "KeyO" => 'o',
            "KeyP" => 'p',
            "KeyQ" => 'q',
            "KeyR" => 'r',
            "KeyS" => 's',
            "KeyT" => 't',
            "KeyU" => 'u',
            "KeyV" => 'v',
            "KeyW" => 'w',
            "KeyX" => 'x',
            "KeyY" => 'y',
            "KeyZ" => 'z',
            "Digit0" | "Numpad0" => '0',
            "Digit1" | "Numpad1" => '1',
            "Digit2" | "Numpad2" => '2',
            "Digit3" | "Numpad3" => '3',
            "Digit4" | "Numpad4" => '4',
            "Digit5" | "Numpad5" => '5',
            "Digit6" | "Numpad6" => '6',
            "Digit7" | "Numpad7" => '7',
            "Digit8" | "Numpad8" => '8',
            "Digit9" | "Numpad9" => '9',
            "Minus" => '-',
            "Equal" => '=',
            "BracketLeft" => '[',
            "BracketRight" => ']',
            "Backslash" => '\\',
            "Semicolon" => ';',
            "Quote" => '\'',
            "Comma" => ',',
            "Period" => '.',
            "Slash" => '/',
            "Backquote" => '`',
            "NumpadEqual" => '=',
            "IntlBackslash" => '\\',
            "IntlYen" => '¥',
            "IntlRo" => '_',
            _ => return None,
        };
        Some(Key::Unicode(ch))
    }
}

fn is_modifier_key(key: Key) -> bool {
    matches!(key, Key::Control | Key::Shift | Key::Alt | Key::Meta)
}

fn map_fallback_char(key: &str) -> Option<Key> {
    let mut chars = key.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        if !ch.is_control() {
            return Some(Key::Unicode(ch));
        }
    }
    None
}

/// 从输入队列取出下一条待执行事件；连续 `MouseMove` 只保留最后一次坐标，
/// 连续 `MouseMoveRel` 累加相对位移避免丢失视角转动；紧随其后的点击或按键留待下次立即执行。
fn next_coalesced_event(
    rx: &mut tokio::sync::mpsc::Receiver<InputEvent>,
    pending: &mut Option<InputEvent>,
) -> Option<InputEvent> {
    let mut current = pending.take().or_else(|| rx.blocking_recv())?;
    match &mut current {
        InputEvent::MouseMove { .. } => {
            while let Ok(next) = rx.try_recv() {
                if matches!(next, InputEvent::MouseMove { .. }) {
                    current = next;
                } else {
                    *pending = Some(next);
                    break;
                }
            }
        }
        InputEvent::MouseMoveRel { dx, dy } => {
            while let Ok(next) = rx.try_recv() {
                if let InputEvent::MouseMoveRel {
                    dx: next_dx,
                    dy: next_dy,
                } = next
                {
                    *dx = dx.saturating_add(next_dx);
                    *dy = dy.saturating_add(next_dy);
                } else {
                    *pending = Some(next);
                    break;
                }
            }
        }
        _ => {}
    }
    Some(current)
}

/// 注入通道句柄。丢弃它（即关闭发送端）会让注入线程自然退出并释放所有按键。
pub struct InputPump {
    pub tx: tokio::sync::mpsc::Sender<InputEvent>,
}

impl InputPump {
    /// 启动注入线程。任何 `Enigo` 错误都只记录日志，不打断推流。
    ///
    /// `screen` 使用共享锁持有：会话中切换被控显示器时，主流程更新它，
    /// 注入线程在下一次收到事件时自动按新屏幕尺寸/原点重建坐标换算。
    pub fn spawn(screen: Arc<Mutex<ScreenInfo>>, swap_cmd_ctrl: bool, allow_input: bool) -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<InputEvent>(256);
        std::thread::Builder::new()
            .name("neardesk-input".into())
            .spawn(move || {
                if !allow_input {
                    // 只读模式：把事件吞掉，保持通道畅通即可。
                    while rx.blocking_recv().is_some() {}
                    return;
                }
                #[cfg(windows)]
                {
                    run_windows_pump(&mut rx, screen, swap_cmd_ctrl, allow_input);
                }
                #[cfg(not(windows))]
                {
                    run_local_pump(&mut rx, screen, swap_cmd_ctrl, allow_input);
                }
            })
            .expect("创建输入注入线程失败");
        Self { tx }
    }
}

fn snapshot_screen(screen: &Arc<Mutex<ScreenInfo>>) -> ScreenInfo {
    *screen
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(not(windows))]
fn run_local_pump(
    rx: &mut tokio::sync::mpsc::Receiver<InputEvent>,
    shared_screen: Arc<Mutex<ScreenInfo>>,
    swap_cmd_ctrl: bool,
    allow_input: bool,
) {
    let mut screen = snapshot_screen(&shared_screen);
    let mut injector = match InputInjector::new(&screen, swap_cmd_ctrl, allow_input) {
        Ok(injector) => Some(injector),
        Err(err) => {
            tracing::error!(error = %err, "输入注入初始化失败，等待权限就绪后自动恢复");
            None
        }
    };
    let mut last_init_retry = std::time::Instant::now();
    let mut pending: Option<InputEvent> = None;
    while let Some(event) = next_coalesced_event(rx, &mut pending) {
        let latest = snapshot_screen(&shared_screen);
        if latest != screen {
            screen = latest;
            if injector.is_some() {
                match InputInjector::new(&screen, swap_cmd_ctrl, allow_input) {
                    Ok(updated) => injector = Some(updated),
                    Err(err) => tracing::warn!(error = %err, "切换显示器后重建输入注入失败"),
                }
            }
        }
        if injector.is_none() && last_init_retry.elapsed() >= std::time::Duration::from_secs(1) {
            last_init_retry = std::time::Instant::now();
            if let Ok(recovered) = InputInjector::new(&screen, swap_cmd_ctrl, allow_input) {
                tracing::info!("辅助功能权限已就绪，输入注入已自动恢复");
                injector = Some(recovered);
            }
        }
        if let Some(ref mut active) = injector {
            if let Err(err) = active.apply(&event) {
                tracing::warn!(error = %err, "输入事件注入失败");
            }
        }
    }
    if let Some(ref mut active) = injector {
        active.release_all();
    }
}

#[cfg(windows)]
fn try_connect_service_client(
    screen: &ScreenInfo,
    swap_cmd_ctrl: bool,
    allow_input: bool,
) -> Result<service_client::ServiceInputClient> {
    let mut client = service_client::ServiceInputClient::connect(250)?;
    let (version, _session_id, is_system) = client.ping()?;
    if version != ipc::IPC_PROTOCOL_VERSION || !is_system {
        anyhow::bail!("输入服务代理版本或权限不匹配（version={version}, is_system={is_system}）");
    }
    client.configure(*screen, swap_cmd_ctrl, allow_input)?;
    Ok(client)
}

#[cfg(windows)]
fn run_windows_pump(
    rx: &mut tokio::sync::mpsc::Receiver<InputEvent>,
    shared_screen: Arc<Mutex<ScreenInfo>>,
    swap_cmd_ctrl: bool,
    allow_input: bool,
) {
    enum Backend {
        Service(service_client::ServiceInputClient),
        Local(InputInjector),
    }

    let mut screen = snapshot_screen(&shared_screen);
    let mut backend = match try_connect_service_client(&screen, swap_cmd_ctrl, allow_input) {
        Ok(client) => {
            tracing::info!("已连接到 Windows SYSTEM 输入服务代理");
            Backend::Service(client)
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                "未连接到 SYSTEM 输入服务，将回退到进程内注入（管理员权限窗口下可能无效）"
            );
            match InputInjector::new(&screen, swap_cmd_ctrl, allow_input) {
                Ok(injector) => Backend::Local(injector),
                Err(local_err) => {
                    tracing::error!(error = %local_err, "本地输入注入初始化失败，本次会话只读");
                    while rx.blocking_recv().is_some() {}
                    return;
                }
            }
        }
    };

    let mut last_service_retry = std::time::Instant::now();
    let mut pending: Option<InputEvent> = None;

    while let Some(event) = next_coalesced_event(rx, &mut pending) {
        let latest = snapshot_screen(&shared_screen);
        if latest != screen {
            screen = latest;
            match &mut backend {
                Backend::Service(client) => {
                    if let Err(err) = client.configure(screen, swap_cmd_ctrl, allow_input) {
                        tracing::warn!(error = %err, "更新输入服务屏幕配置失败");
                    }
                }
                Backend::Local(injector) => {
                    if let Ok(updated) = InputInjector::new(&screen, swap_cmd_ctrl, allow_input) {
                        *injector = updated;
                    }
                }
            }
        }
        if let Backend::Local(injector) = &backend {
            if !injector.has_held_inputs()
                && last_service_retry.elapsed() >= std::time::Duration::from_secs(1)
            {
                last_service_retry = std::time::Instant::now();
                if let Ok(client) = try_connect_service_client(&screen, swap_cmd_ctrl, allow_input)
                {
                    tracing::info!("已恢复连接到 Windows SYSTEM 输入服务代理");
                    backend = Backend::Service(client);
                }
            }
        }

        match &mut backend {
            Backend::Service(client) => {
                let send_res = match &event {
                    InputEvent::ReleaseModifiers => client.release_all(),
                    other => client.send_input(other),
                };
                if let Err(err) = send_res {
                    tracing::warn!(error = %err, "向 SYSTEM 输入服务发送事件失败，尝试重连");
                    match try_connect_service_client(&screen, swap_cmd_ctrl, allow_input) {
                        Ok(mut reconnected) => {
                            let retry_res = match &event {
                                InputEvent::ReleaseModifiers => reconnected.release_all(),
                                other => reconnected.send_input(other),
                            };
                            if let Err(retry_err) = retry_res {
                                tracing::warn!(error = %retry_err, "重连后发送输入失败，回退到本地注入");
                                if let Ok(mut local) =
                                    InputInjector::new(&screen, swap_cmd_ctrl, allow_input)
                                {
                                    let _ = local.apply(&event);
                                    backend = Backend::Local(local);
                                    last_service_retry = std::time::Instant::now();
                                }
                            } else {
                                backend = Backend::Service(reconnected);
                            }
                        }
                        Err(reconnect_err) => {
                            tracing::warn!(error = %reconnect_err, "重连 SYSTEM 输入服务失败，回退到本地注入");
                            if let Ok(mut local) =
                                InputInjector::new(&screen, swap_cmd_ctrl, allow_input)
                            {
                                let _ = local.apply(&event);
                                backend = Backend::Local(local);
                                last_service_retry = std::time::Instant::now();
                            }
                        }
                    }
                }
            }
            Backend::Local(injector) => {
                if let Err(err) = injector.apply(&event) {
                    tracing::warn!(error = %err, "输入事件注入失败");
                }
            }
        }
    }

    match &mut backend {
        Backend::Service(client) => {
            let _ = client.release_all();
        }
        Backend::Local(injector) => {
            injector.release_all();
        }
    }
}

#[cfg(target_os = "macos")]
mod macos_mouse {
    //! macOS 原生 CoreGraphics 鼠标注入。
    //!
    //! 替代 `enigo` 在 macOS 上的鼠标实现：
    //! 1. `enigo` 通过 `NSEvent::pressedMouseButtons()` 判断是否拖拽，但从后台线程经由 `CGEventPost`
    //!    注入的按下事件不会同步反映到 `NSEvent::pressedMouseButtons()`，导致持续发送 `MouseMoved`
    //!    而非 `LeftMouseDragged`，在 macOS 上完全无法拖动窗口或框选文本；
    //! 2. `enigo` 的 `Coordinate::Abs` 增量符号反向（`current - target`）且每次点击都读延迟滞后的
    //!    `NSEvent::mouseLocation()`。
    //! 这里基于显式维护的 `held_buttons` 与精确坐标直接生成 `CGEventCreateMouseEvent` 并投递到
    //! `kCGHIDEventTap`，确保拖动窗口、双击标题栏、修饰键拖拽全部原生生效且零额外延迟。

    use anyhow::{anyhow, Result};
    use enigo::Key;
    use neardesk_protocol::MouseBtn;
    use std::collections::HashSet;
    use std::ffi::c_void;
    use std::time::{Duration, Instant};

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    const K_CG_HID_EVENT_TAP: u32 = 0;
    const K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION: i32 = 0;

    const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
    const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
    const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
    const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
    const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
    const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
    const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
    const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
    const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
    const K_CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;

    const K_CG_MOUSE_BUTTON_LEFT: u32 = 0;
    const K_CG_MOUSE_BUTTON_RIGHT: u32 = 1;
    const K_CG_MOUSE_BUTTON_CENTER: u32 = 2;

    const K_CG_MOUSE_EVENT_NUMBER: u32 = 0;
    const K_CG_MOUSE_EVENT_CLICK_STATE: u32 = 1;
    const K_CG_MOUSE_EVENT_BUTTON_NUMBER: u32 = 3;
    const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
    const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;

    const K_CG_EVENT_FLAG_NON_COALESCED: u64 = 0x0000_0100;
    const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
    const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
    const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
    const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

    const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(500);
    const DOUBLE_CLICK_MAX_DIST: i32 = 6;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceCreate(state_id: i32) -> *mut c_void;
        fn CGEventCreate(source: *mut c_void) -> *mut c_void;
        fn CGEventGetLocation(event: *mut c_void) -> CGPoint;
        fn CGEventCreateMouseEvent(
            source: *mut c_void,
            mouse_type: u32,
            mouse_cursor_position: CGPoint,
            mouse_button: u32,
        ) -> *mut c_void;
        fn CGEventSetIntegerValueField(event: *mut c_void, field: u32, value: i64);
        fn CGEventSetFlags(event: *mut c_void, flags: u64);
        fn CGEventPost(tap: u32, event: *mut c_void);
        fn CGPreflightPostEventAccess() -> u8;
    }

    pub fn has_post_event_permission() -> bool {
        unsafe { CGPreflightPostEventAccess() != 0 }
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
    }

    struct ClickTracker {
        last_down_at: Option<Instant>,
        last_pos: (i32, i32),
        click_count: i64,
        event_number: i64,
    }

    impl ClickTracker {
        fn new() -> Self {
            Self {
                last_down_at: None,
                last_pos: (0, 0),
                click_count: 0,
                event_number: 0,
            }
        }
    }

    pub struct MacosMouseInjector {
        source: *mut c_void,
        cursor: Option<(i32, i32)>,
        next_event_number: i64,
        clicks: [ClickTracker; 3],
    }

    // 仅在单一输入泵线程中使用，遵循 InputInjector 的 Send 约定。
    unsafe impl Send for MacosMouseInjector {}

    impl MacosMouseInjector {
        pub fn new() -> Self {
            let source = unsafe { CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION) };
            Self {
                source,
                cursor: None,
                next_event_number: 1,
                clicks: [
                    ClickTracker::new(),
                    ClickTracker::new(),
                    ClickTracker::new(),
                ],
            }
        }

        fn current_cursor(&mut self) -> (i32, i32) {
            if let Some(pos) = self.cursor {
                return pos;
            }
            let pos = unsafe {
                let ev = CGEventCreate(std::ptr::null_mut());
                if ev.is_null() {
                    (0, 0)
                } else {
                    let pt = CGEventGetLocation(ev);
                    CFRelease(ev.cast());
                    (pt.x.round() as i32, pt.y.round() as i32)
                }
            };
            self.cursor = Some(pos);
            pos
        }

        fn modifier_flags(held_keys: &HashSet<Key>) -> u64 {
            let mut flags = K_CG_EVENT_FLAG_NON_COALESCED;
            if held_keys.contains(&Key::Shift) {
                flags |= K_CG_EVENT_FLAG_MASK_SHIFT;
            }
            if held_keys.contains(&Key::Control) {
                flags |= K_CG_EVENT_FLAG_MASK_CONTROL;
            }
            if held_keys.contains(&Key::Alt) {
                flags |= K_CG_EVENT_FLAG_MASK_ALTERNATE;
            }
            if held_keys.contains(&Key::Meta) {
                flags |= K_CG_EVENT_FLAG_MASK_COMMAND;
            }
            flags
        }

        pub fn move_to(
            &mut self,
            x: i32,
            y: i32,
            held_buttons: &[bool; 3],
            held_keys: &HashSet<Key>,
        ) -> Result<()> {
            let (prev_x, prev_y) = self.current_cursor();
            let dx = i64::from(x - prev_x);
            let dy = i64::from(y - prev_y);
            self.cursor = Some((x, y));
            self.post_motion(x, y, dx, dy, held_buttons, held_keys)
        }

        pub fn move_rel(
            &mut self,
            dx: i32,
            dy: i32,
            held_buttons: &[bool; 3],
            held_keys: &HashSet<Key>,
        ) -> Result<()> {
            let (prev_x, prev_y) = self.current_cursor();
            let x = prev_x.saturating_add(dx);
            let y = prev_y.saturating_add(dy);
            self.cursor = Some((x, y));
            self.post_motion(x, y, i64::from(dx), i64::from(dy), held_buttons, held_keys)
        }

        fn post_motion(
            &self,
            x: i32,
            y: i32,
            dx: i64,
            dy: i64,
            held_buttons: &[bool; 3],
            held_keys: &HashSet<Key>,
        ) -> Result<()> {
            let (event_type, cg_btn, btn_num, event_num) = if held_buttons[0] {
                (
                    K_CG_EVENT_LEFT_MOUSE_DRAGGED,
                    K_CG_MOUSE_BUTTON_LEFT,
                    None,
                    self.clicks[0].event_number,
                )
            } else if held_buttons[2] {
                (
                    K_CG_EVENT_RIGHT_MOUSE_DRAGGED,
                    K_CG_MOUSE_BUTTON_RIGHT,
                    None,
                    self.clicks[2].event_number,
                )
            } else if held_buttons[1] {
                (
                    K_CG_EVENT_OTHER_MOUSE_DRAGGED,
                    K_CG_MOUSE_BUTTON_CENTER,
                    Some(2i64),
                    self.clicks[1].event_number,
                )
            } else {
                (K_CG_EVENT_MOUSE_MOVED, K_CG_MOUSE_BUTTON_LEFT, None, 0)
            };

            let point = CGPoint {
                x: f64::from(x),
                y: f64::from(y),
            };
            unsafe {
                let ev = CGEventCreateMouseEvent(self.source, event_type, point, cg_btn);
                if ev.is_null() {
                    return Err(anyhow!("创建 macOS 鼠标移动事件失败"));
                }
                CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_DELTA_X, dx);
                CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_DELTA_Y, dy);
                if event_num > 0 {
                    CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_NUMBER, event_num);
                }
                if let Some(num) = btn_num {
                    CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_BUTTON_NUMBER, num);
                }
                CGEventSetFlags(ev, Self::modifier_flags(held_keys));
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev.cast());
            }
            Ok(())
        }

        pub fn button(
            &mut self,
            button: MouseBtn,
            down: bool,
            held_keys: &HashSet<Key>,
        ) -> Result<()> {
            let (x, y) = self.current_cursor();
            let (idx, event_type, cg_btn, btn_num) = match (button, down) {
                (MouseBtn::Left, true) => {
                    (0usize, K_CG_EVENT_LEFT_MOUSE_DOWN, K_CG_MOUSE_BUTTON_LEFT, None)
                }
                (MouseBtn::Left, false) => {
                    (0usize, K_CG_EVENT_LEFT_MOUSE_UP, K_CG_MOUSE_BUTTON_LEFT, None)
                }
                (MouseBtn::Middle, true) => (
                    1usize,
                    K_CG_EVENT_OTHER_MOUSE_DOWN,
                    K_CG_MOUSE_BUTTON_CENTER,
                    Some(2i64),
                ),
                (MouseBtn::Middle, false) => (
                    1usize,
                    K_CG_EVENT_OTHER_MOUSE_UP,
                    K_CG_MOUSE_BUTTON_CENTER,
                    Some(2i64),
                ),
                (MouseBtn::Right, true) => (
                    2usize,
                    K_CG_EVENT_RIGHT_MOUSE_DOWN,
                    K_CG_MOUSE_BUTTON_RIGHT,
                    None,
                ),
                (MouseBtn::Right, false) => (
                    2usize,
                    K_CG_EVENT_RIGHT_MOUSE_UP,
                    K_CG_MOUSE_BUTTON_RIGHT,
                    None,
                ),
            };

            let now = Instant::now();
            let (click_count, event_num) = if down {
                let tracker = &mut self.clicks[idx];
                let within_time = tracker
                    .last_down_at
                    .is_some_and(|t| now.duration_since(t) <= DOUBLE_CLICK_WINDOW);
                let within_dist = (x - tracker.last_pos.0).abs() <= DOUBLE_CLICK_MAX_DIST
                    && (y - tracker.last_pos.1).abs() <= DOUBLE_CLICK_MAX_DIST;
                tracker.click_count = if within_time && within_dist {
                    (tracker.click_count + 1).min(3)
                } else {
                    1
                };
                tracker.last_down_at = Some(now);
                tracker.last_pos = (x, y);
                let num = self.next_event_number;
                self.next_event_number = self.next_event_number.wrapping_add(1).max(1);
                tracker.event_number = num;
                (tracker.click_count, num)
            } else {
                let tracker = &self.clicks[idx];
                (tracker.click_count.max(1), tracker.event_number)
            };

            let point = CGPoint {
                x: f64::from(x),
                y: f64::from(y),
            };
            unsafe {
                let ev = CGEventCreateMouseEvent(self.source, event_type, point, cg_btn);
                if ev.is_null() {
                    return Err(anyhow!("创建 macOS 鼠标按键事件失败"));
                }
                CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_CLICK_STATE, click_count);
                if event_num > 0 {
                    CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_NUMBER, event_num);
                }
                if let Some(num) = btn_num {
                    CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_BUTTON_NUMBER, num);
                }
                CGEventSetFlags(ev, Self::modifier_flags(held_keys));
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev.cast());
            }
            Ok(())
        }
    }

    impl Drop for MacosMouseInjector {
        fn drop(&mut self) {
            if !self.source.is_null() {
                unsafe { CFRelease(self.source.cast()) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen() -> ScreenInfo {
        ScreenInfo {
            width: 1512,
            height: 982,
            scale_factor: 1.0,
            origin_x: 0,
            origin_y: 0,
        }
    }

    #[test]
    fn maps_ratio_to_absolute_coordinates() {
        let space = PointerSpace::from_screen(&screen());
        assert_eq!(space.map(0.0, 0.0), (0, 0));
        assert_eq!(space.map(0.5, 0.5), (756, 491));
        // 右上角夹到 width-1，避免越界
        assert_eq!(space.map(1.0, 1.0), (1511, 981));
    }

    #[test]
    fn clamps_out_of_range_ratios() {
        let space = PointerSpace::from_screen(&screen());
        assert_eq!(space.map(-3.0, 9.0), (0, 981));
    }

    #[test]
    fn honors_multi_monitor_origin_from_screen() {
        let mut s = screen();
        s.origin_x = -1512;
        s.origin_y = 120;
        let space = PointerSpace::from_screen(&s);
        assert_eq!(space.map(0.0, 0.0), (-1512, 120));
    }

    #[test]
    fn swaps_command_and_control_when_requested() {
        assert!(matches!(
            map_key("MetaLeft", "Meta", true),
            Some(Key::Control)
        ));
        assert!(matches!(
            map_key("MetaLeft", "Meta", false),
            Some(Key::Meta)
        ));
        assert!(matches!(
            map_key("ControlLeft", "Control", true),
            Some(Key::Meta)
        ));
        assert!(matches!(
            map_key("ControlLeft", "Control", false),
            Some(Key::Control)
        ));
    }

    #[test]
    fn maps_physical_keys_symmetrically_regardless_of_shift_or_option() {
        assert_eq!(map_key("KeyA", "A", true), map_key("KeyA", "a", true));
        #[cfg(target_os = "macos")]
        {
            assert_eq!(map_key("KeyC", "ç", true), Some(Key::Other(0x08)));
            assert_eq!(map_key("Digit1", "!", true), Some(Key::Other(0x12)));
        }
        #[cfg(target_os = "windows")]
        {
            assert_eq!(map_key("KeyC", "ç", true), Some(Key::Other(0x43)));
            assert_eq!(map_key("Digit1", "!", true), Some(Key::Other(0x31)));
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            assert_eq!(map_key("KeyC", "ç", true), Some(Key::Unicode('c')));
            assert_eq!(map_key("Digit1", "!", true), Some(Key::Unicode('1')));
        }
        assert!(matches!(
            map_key("ArrowUp", "ArrowUp", true),
            Some(Key::UpArrow)
        ));
        assert!(matches!(map_key("Enter", "Enter", true), Some(Key::Return)));
    }

    #[test]
    fn coalesces_consecutive_mouse_moves_before_button() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        tx.try_send(InputEvent::MouseMove {
            x_ratio: 0.1,
            y_ratio: 0.1,
        })
        .unwrap();
        tx.try_send(InputEvent::MouseMove {
            x_ratio: 0.2,
            y_ratio: 0.2,
        })
        .unwrap();
        tx.try_send(InputEvent::MouseMove {
            x_ratio: 0.3,
            y_ratio: 0.4,
        })
        .unwrap();
        tx.try_send(InputEvent::MouseButton {
            button: MouseBtn::Left,
            down: true,
        })
        .unwrap();
        drop(tx);

        let mut pending = None;
        let first = next_coalesced_event(&mut rx, &mut pending).unwrap();
        assert_eq!(
            first,
            InputEvent::MouseMove {
                x_ratio: 0.3,
                y_ratio: 0.4
            }
        );
        let second = next_coalesced_event(&mut rx, &mut pending).unwrap();
        assert_eq!(
            second,
            InputEvent::MouseButton {
                button: MouseBtn::Left,
                down: true,
            }
        );
        assert!(next_coalesced_event(&mut rx, &mut pending).is_none());
    }

    #[test]
    fn coalesces_consecutive_relative_mouse_moves_by_summing() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        tx.try_send(InputEvent::MouseMoveRel { dx: 12, dy: -4 })
            .unwrap();
        tx.try_send(InputEvent::MouseMoveRel { dx: -5, dy: 9 })
            .unwrap();
        tx.try_send(InputEvent::MouseButton {
            button: MouseBtn::Left,
            down: true,
        })
        .unwrap();
        drop(tx);

        let mut pending = None;
        let first = next_coalesced_event(&mut rx, &mut pending).unwrap();
        assert_eq!(first, InputEvent::MouseMoveRel { dx: 7, dy: 5 });
        let second = next_coalesced_event(&mut rx, &mut pending).unwrap();
        assert_eq!(
            second,
            InputEvent::MouseButton {
                button: MouseBtn::Left,
                down: true,
            }
        );
        assert!(next_coalesced_event(&mut rx, &mut pending).is_none());
    }

    #[test]
    fn maps_numpad_operators_to_physical_keys() {
        assert_eq!(map_key("NumpadAdd", "+", true), Some(Key::Add));
        assert_eq!(map_key("NumpadSubtract", "-", true), Some(Key::Subtract));
        assert_eq!(map_key("NumpadMultiply", "*", true), Some(Key::Multiply));
        assert_eq!(map_key("NumpadDivide", "/", true), Some(Key::Divide));
        assert_eq!(map_key("NumpadDecimal", ".", true), Some(Key::Decimal));
        #[cfg(target_os = "macos")]
        {
            assert_eq!(map_key("NumpadEqual", "=", true), Some(Key::Other(0x51)));
            assert_eq!(map_key("IntlBackslash", "\\", true), Some(Key::Other(0x0A)));
        }
    }

    #[test]
    fn falls_back_to_unicode_when_code_is_unidentified() {
        assert!(matches!(
            map_key("Unidentified", "中", true),
            Some(Key::Unicode('中'))
        ));
    }

    #[test]
    fn ignores_unknown_keys() {
        assert!(map_key("Unidentified", "Unidentified", true).is_none());
    }
}
