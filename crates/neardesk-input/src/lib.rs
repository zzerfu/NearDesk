use anyhow::Result;
use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use neardesk_protocol::{InputEvent, MouseBtn};

pub struct InputInjector {
    enigo: Enigo,
    swap_cmd_ctrl: bool,
}

impl InputInjector {
    pub fn new(swap_cmd_ctrl: bool) -> Result<Self> {
        let enigo = Enigo::new(&Settings::default())?;
        Ok(Self {
            enigo,
            swap_cmd_ctrl,
        })
    }

    pub fn inject(&mut self, event: InputEvent) -> Result<()> {
        let (screen_w, screen_h) = self.enigo.main_display().unwrap_or((1920, 1080));
        match event {
            InputEvent::MouseMove { x_ratio, y_ratio } => {
                let x = (x_ratio.clamp(0.0, 1.0) * screen_w as f64) as i32;
                let y = (y_ratio.clamp(0.0, 1.0) * screen_h as f64) as i32;
                self.enigo.move_mouse(x, y, Coordinate::Abs)?;
            }
            InputEvent::MouseButton { button, down } => {
                let btn = match button {
                    MouseBtn::Left => Button::Left,
                    MouseBtn::Middle => Button::Middle,
                    MouseBtn::Right => Button::Right,
                };
                let dir = if down {
                    Direction::Press
                } else {
                    Direction::Release
                };
                self.enigo.button(btn, dir)?;
            }
            InputEvent::MouseWheel { delta_x, delta_y } => {
                if delta_y != 0 {
                    self.enigo.scroll(delta_y, Axis::Vertical)?;
                }
                if delta_x != 0 {
                    self.enigo.scroll(delta_x, Axis::Horizontal)?;
                }
            }
            InputEvent::Key { code, down } => {
                if let Some(key) = map_web_code(&code, self.swap_cmd_ctrl) {
                    let dir = if down {
                        Direction::Press
                    } else {
                        Direction::Release
                    };
                    self.enigo.key(key, dir)?;
                }
            }
            InputEvent::Text { content } => {
                self.enigo.text(&content)?;
            }
        }
        Ok(())
    }
}

pub fn map_web_code(code: &str, swap_cmd_ctrl: bool) -> Option<Key> {
    match code {
        "MetaLeft" | "MetaRight" => {
            if swap_cmd_ctrl {
                Some(Key::Control)
            } else {
                Some(Key::Meta)
            }
        }
        "ControlLeft" | "ControlRight" => {
            if swap_cmd_ctrl {
                Some(Key::Meta)
            } else {
                Some(Key::Control)
            }
        }
        "AltLeft" | "AltRight" => Some(Key::Alt),
        "ShiftLeft" | "ShiftRight" => Some(Key::Shift),
        "Enter" | "NumpadEnter" => Some(Key::Return),
        "Backspace" => Some(Key::Backspace),
        "Tab" => Some(Key::Tab),
        "Space" => Some(Key::Space),
        "Escape" => Some(Key::Escape),
        "ArrowUp" => Some(Key::UpArrow),
        "ArrowDown" => Some(Key::DownArrow),
        "ArrowLeft" => Some(Key::LeftArrow),
        "ArrowRight" => Some(Key::RightArrow),
        c if c.starts_with("Key") && c.len() == 4 => {
            Some(Key::Unicode(c.chars().nth(3)?.to_ascii_lowercase()))
        }
        d if d.starts_with("Digit") && d.len() == 6 => Some(Key::Unicode(d.chars().nth(5)?)),
        _ => None,
    }
}
