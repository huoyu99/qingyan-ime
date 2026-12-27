//! winit 的输入 → 交互层的事件。

use winit::event::MouseScrollDelta;
use winit::keyboard::{Key, KeyCode as PhysicalCode, ModifiersState, NamedKey, PhysicalKey};

use crate::ui::{KeyCode, Modifiers};

/// 滚轮一格滚多远（点）。
const LINE: f32 = 40.0;

/// 字符键按不带修饰键时的字算（⌥1 是 1 不是 ¡，⇧/ 是 / 不是 ?），快捷键才认得出来；打出来的字另走文字输入。
pub(super) fn key_code(key: &Key, physical: PhysicalKey) -> Option<KeyCode> {
    // 小键盘数字 / 句号：NumLock 关或带 Ctrl 时逻辑键报导航键
    // （End / Delete 等），录快捷键认不出；物理键是 NumpadN，按数字 /
    // 句号处理。专用导航区的物理键是 End / Delete 等，不进这一支，
    // 录音触发键时不会把 Ctrl+End 录成 Ctrl+num1（B05）。
    let numpad = match physical {
        PhysicalKey::Code(code) => match code {
            PhysicalCode::Numpad0 => Some('0'),
            PhysicalCode::Numpad1 => Some('1'),
            PhysicalCode::Numpad2 => Some('2'),
            PhysicalCode::Numpad3 => Some('3'),
            PhysicalCode::Numpad4 => Some('4'),
            PhysicalCode::Numpad5 => Some('5'),
            PhysicalCode::Numpad6 => Some('6'),
            PhysicalCode::Numpad7 => Some('7'),
            PhysicalCode::Numpad8 => Some('8'),
            PhysicalCode::Numpad9 => Some('9'),
            PhysicalCode::NumpadDecimal => Some('.'),
            _ => None,
        },
        PhysicalKey::Unidentified(_) => None,
    };
    if let Some(digit) = numpad {
        return Some(KeyCode::Character(digit.to_string()));
    }
    Some(match key {
        Key::Named(NamedKey::Tab) => KeyCode::Tab,
        Key::Named(NamedKey::Enter) => KeyCode::Enter,
        Key::Named(NamedKey::Space) => KeyCode::Space,
        Key::Named(NamedKey::Escape) => KeyCode::Escape,
        Key::Named(NamedKey::ArrowLeft) => KeyCode::ArrowLeft,
        Key::Named(NamedKey::ArrowRight) => KeyCode::ArrowRight,
        Key::Named(NamedKey::ArrowUp) => KeyCode::ArrowUp,
        Key::Named(NamedKey::ArrowDown) => KeyCode::ArrowDown,
        Key::Named(NamedKey::Home) => KeyCode::Home,
        Key::Named(NamedKey::End) => KeyCode::End,
        Key::Named(NamedKey::Backspace) => KeyCode::Backspace,
        Key::Named(NamedKey::Delete) => KeyCode::Delete,
        Key::Character(text) => KeyCode::Character(text.to_string()),
        _ => return None,
    })
}

/// `command` 是 macOS 的 ⌘、其他平台的 Ctrl。
pub(super) fn modifiers(state: ModifiersState) -> Modifiers {
    Modifiers {
        shift: state.shift_key(),
        alt: state.alt_key(),
        command: if cfg!(target_os = "macos") {
            state.super_key()
        } else {
            state.control_key()
        },
        control: state.control_key(),
        logo: state.super_key(),
    }
}

/// 滚动位置的增量（像素）：winit 给的是内容该挪的方向，反过来；行增量按行高换成像素。
pub(super) fn scroll(delta: MouseScrollDelta, scale: f32) -> (f32, f32) {
    let (dx, dy) = match delta {
        MouseScrollDelta::PixelDelta(position) => (position.x as f32, position.y as f32),
        MouseScrollDelta::LineDelta(x, y) => (x * LINE * scale, y * LINE * scale),
    };
    (-dx, -dy)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn character(text: &str) -> Option<KeyCode> {
        Some(KeyCode::Character(text.to_owned()))
    }

    /// B05 录入侧：逻辑键同为导航键时靠物理键区分——小键盘键录成
    /// 数字 / 句号，专用导航键保持导航键（录语音触发键会被拒，
    /// 不会误录成数字组合）。
    #[test]
    fn numpad_keys_record_as_digits_dedicated_nav_keys_do_not() {
        // NumLock 关 / 带 Ctrl：小键盘1 逻辑键是 End，物理键是 Numpad1。
        assert_eq!(
            key_code(
                &Key::Named(NamedKey::End),
                PhysicalKey::Code(PhysicalCode::Numpad1)
            ),
            character("1")
        );
        assert_eq!(
            key_code(
                &Key::Named(NamedKey::Home),
                PhysicalKey::Code(PhysicalCode::Numpad7)
            ),
            character("7")
        );
        assert_eq!(
            key_code(
                &Key::Named(NamedKey::ArrowUp),
                PhysicalKey::Code(PhysicalCode::Numpad8)
            ),
            character("8")
        );
        // 小键盘句号逻辑键是 Delete：录成句号，不当清空触发键的 Delete。
        assert_eq!(
            key_code(
                &Key::Named(NamedKey::Delete),
                PhysicalKey::Code(PhysicalCode::NumpadDecimal)
            ),
            character(".")
        );
        // NumLock 开：小键盘数字逻辑键是字符，照样录成数字。
        assert_eq!(
            key_code(
                &Key::Character("1".into()),
                PhysicalKey::Code(PhysicalCode::Numpad1)
            ),
            character("1")
        );
        // 专用导航区：物理键就是导航键本身，保持导航语义。
        assert_eq!(
            key_code(
                &Key::Named(NamedKey::End),
                PhysicalKey::Code(PhysicalCode::End)
            ),
            Some(KeyCode::End)
        );
        assert_eq!(
            key_code(
                &Key::Named(NamedKey::Home),
                PhysicalKey::Code(PhysicalCode::Home)
            ),
            Some(KeyCode::Home)
        );
        assert_eq!(
            key_code(
                &Key::Named(NamedKey::ArrowUp),
                PhysicalKey::Code(PhysicalCode::ArrowUp)
            ),
            Some(KeyCode::ArrowUp)
        );
        assert_eq!(
            key_code(
                &Key::Named(NamedKey::Delete),
                PhysicalKey::Code(PhysicalCode::Delete)
            ),
            Some(KeyCode::Delete)
        );
    }
}
