//! 语音输入（`[voice]`）：按住触发键说话、松开上屏。
//!
//! 离线是缺省线：SenseVoice 模型在本机识别，音频不出机器，模型文件由用户确认后下载
//! （不随包分发）。云端是可选线，缺省关、用用户自己的密钥，M2 接入；两条线手动切换，
//! 不自动回退，免得用户不知道这段录音到底有没有上传。设计见 `docs/design/voice-and-swipe.md`。

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::protocol::{KeyEvent, KeyModifiers};

use super::modifiers::Modifiers;

/// 用哪条识别线。配置里写成 `offline` / `volcengine`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VoiceProvider {
    /// 本机 SenseVoice 离线识别（缺省）：音频不出机器，要先下载模型。
    #[default]
    Offline,

    /// 火山引擎云端识别（M2）：录音上传，用用户自己的密钥。
    Volcengine,
}

impl VoiceProvider {
    /// 配置文件里的写法。
    pub fn key(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::Volcengine => "volcengine",
        }
    }
}

/// 语音触发键：修饰键 + 空格 / 字母 / 数字 / 句号，按住说话、松开上屏。
///
/// 与 [`super::KeyCombo`] 分开是因为它认空格键（缺省 Ctrl + Shift + 空格），而 `KeyCombo`
/// 只认单字符键。Windows 上带 Alt / Win 的组合进不了 TSF 击键 sink（系统菜单 /
/// 系统快捷键先截走），Server 下发前会把这类组合滤掉（见 Windows Server 的
/// `RouterConfig`），实际能用的只有 Ctrl / Shift 的组合。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct VoiceHotkey {
    /// 修饰键，至少一个。
    pub modifiers: Modifiers,

    /// 主键：空格写 `space`，其余是小写字母、数字或 `.`。
    pub key: VoiceKey,
}

/// 语音触发键的主键。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceKey {
    /// 空格键。
    Space,

    /// 字母、数字或句号键（小写）。
    Char(char),
}

impl VoiceHotkey {
    /// 缺省触发键：Ctrl + Shift + 空格。原缺省 Ctrl + 空格真机证实被中文 Windows
    /// 的系统「输入法 / 非输入法切换」截走、进不了击键 sink（2026-12-15），故改此组合；
    /// 用户仍可改 `[voice] hotkey`，右键长按是另一条触发路（下一批）。
    pub const DEFAULT: Self = Self {
        modifiers: Modifiers::SHIFT_CONTROL,
        key: VoiceKey::Space,
    };

    /// 主键对应的虚拟键：空格是 `VK_SPACE`，字母 / 数字就是大写 ASCII，`.` 是 `VK_OEM_PERIOD`。
    pub fn virtual_key(self) -> u32 {
        match self.key {
            VoiceKey::Space => 0x20,
            VoiceKey::Char('.') => 0xBE,
            VoiceKey::Char(key) => key.to_ascii_uppercase() as u32,
        }
    }

    /// 小键盘主键的虚拟键（数字是 `VK_NUMPAD0` 起、句号是 `VK_DECIMAL`）：
    /// 显示写 numN，小键盘按下也要能触发，不能只有主键盘区认。
    /// NumLock 开着时小键盘数字 / 句号报这个；NumLock 关着按住 Shift 也报这个
    /// （Shift 临时反转 NumLock）。
    fn numpad_key(self) -> Option<u32> {
        match self.key {
            VoiceKey::Char(key) if key.is_ascii_digit() => Some(0x60 + u32::from(key as u8 - b'0')),
            VoiceKey::Char('.') => Some(0x6E), // VK_DECIMAL
            _ => None,
        }
    }

    /// 小键盘键在 Windows 上报的导航键虚拟键：NumLock 关着时小键盘
    /// 1 就是 End、7 就是 Home、句号就是 Delete；NumLock 开着按住 Ctrl
    /// 也报这一套（Ctrl+小键盘1 = End）。光看虚拟键与专用导航区同码，
    /// 物理区分靠扩展键标志，见 [`Self::is_main_key`]。
    fn numpad_nav_key(self) -> Option<u32> {
        match self.key {
            VoiceKey::Char('0') => Some(0x2D), // Insert
            VoiceKey::Char('1') => Some(0x23), // End
            VoiceKey::Char('2') => Some(0x28), // Down
            VoiceKey::Char('3') => Some(0x22), // PageDown
            VoiceKey::Char('4') => Some(0x25), // Left
            VoiceKey::Char('5') => Some(0x0C), // Clear
            VoiceKey::Char('6') => Some(0x27), // Right
            VoiceKey::Char('7') => Some(0x24), // Home
            VoiceKey::Char('8') => Some(0x26), // Up
            VoiceKey::Char('9') => Some(0x21), // PageUp
            VoiceKey::Char('.') => Some(0x2E), // Delete
            _ => None,
        }
    }

    /// 这个虚拟键是不是触发键的主键的物理按下 / 抬起。`extended` 是
    /// Windows 击键 `lParam` 的扩展键标志（bit 24）：专用导航区的
    /// Insert / Delete / Home / End / PageUp / PageDown / 方向键带这个
    /// 标志，小键盘数字键不带。导航虚拟键只认不带标志的那记——那是
    /// 小键盘键在 NumLock 关 / 按住 Ctrl 时的报法；带标志的是专用
    /// 导航键，用户按 Ctrl+End 是要去文末，不能误开录音（B05）。
    /// 主键盘区与小键盘数字虚拟键本身已能区分物理键，不看标志。
    pub fn is_main_key(self, virtual_key: u32, extended: bool) -> bool {
        virtual_key == self.virtual_key()
            || self.numpad_key() == Some(virtual_key)
            || (!extended && self.numpad_nav_key() == Some(virtual_key))
    }

    /// 按键是否命中这个组合：主键（[`Self::is_main_key`]，含小键盘
    /// 物理区分）+ 物理修饰键（不含 Caps / 中英模式两个状态位）。
    pub fn matches(self, event: &KeyEvent, extended: bool) -> bool {
        self.is_main_key(event.virtual_key, extended)
            && event.modifiers.chord() == KeyModifiers::from(self.modifiers)
    }

    /// 抬起这个键算不算松开触发键：主键抬起算（小键盘抬起时报的
    /// 虚拟键随当时 NumLock / Ctrl 状态在数字键与导航键之间变，
    /// 两种报法都认，专用导航键的抬起不算），任一修饰键抬起也算
    /// （先松 Ctrl 再松空格一样是说完了）。左右修饰键都认。
    pub fn is_release_key(self, virtual_key: u32, extended: bool) -> bool {
        if self.is_main_key(virtual_key, extended) {
            return true;
        }
        // VK_SHIFT / VK_CONTROL / VK_MENU / VK_LWIN 与各自的左右变体。
        (self.modifiers.shift && matches!(virtual_key, 0x10 | 0xA0 | 0xA1))
            || (self.modifiers.control && matches!(virtual_key, 0x11 | 0xA2 | 0xA3))
            || (self.modifiers.option && matches!(virtual_key, 0x12 | 0xA4 | 0xA5))
            || (self.modifiers.command && matches!(virtual_key, 0x5B | 0x5C))
    }

    /// Windows 上能不能用：带 Alt / Win 的组合进不了 TSF 击键 sink。
    pub fn usable_on_windows(self) -> bool {
        !self.modifiers.option && !self.modifiers.command
    }

    /// 配置文件里的写法。
    pub fn key_string(&self) -> String {
        let key = match self.key {
            VoiceKey::Space => "space".to_owned(),
            VoiceKey::Char(key) => key.to_string(),
        };
        format!("{}+{key}", self.modifiers.key())
    }

    /// 给人看的写法：`⌃⇧Space`。
    pub fn label(&self) -> String {
        let key = match self.key {
            VoiceKey::Space => "Space".to_owned(),
            VoiceKey::Char(key) => key.to_ascii_uppercase().to_string(),
        };
        format!("{}{key}", self.modifiers.label())
    }
}

impl Default for VoiceHotkey {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl FromStr for VoiceHotkey {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (modifiers, key) = text
            .trim()
            .rsplit_once('+')
            .ok_or_else(|| format!("expected modifiers+key, got {text:?}"))?;
        let key = key.trim().to_ascii_lowercase();
        let key = if key == "space" {
            VoiceKey::Space
        } else {
            let mut chars = key.chars();
            let (Some(key), None) = (chars.next(), chars.next()) else {
                return Err(format!("key must be space or a single character: {key:?}"));
            };
            if !key.is_ascii_alphanumeric() && key != '.' {
                return Err(format!(
                    "key must be space, a letter, digit or period: {key:?}"
                ));
            }
            VoiceKey::Char(key)
        };
        Ok(Self {
            modifiers: modifiers.parse()?,
            key,
        })
    }
}

impl TryFrom<String> for VoiceHotkey {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

impl From<VoiceHotkey> for String {
    fn from(hotkey: VoiceHotkey) -> Self {
        hotkey.key_string()
    }
}

impl fmt::Display for VoiceHotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.key_string())
    }
}

/// `[voice] hotkey` 的读写：空串禁用键盘触发，其余沿用 [`VoiceHotkey`] 的写法。
mod optional_hotkey {
    use super::*;

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<VoiceHotkey>, D::Error> {
        let text = String::deserialize(deserializer)?;
        if text.trim().is_empty() {
            Ok(None)
        } else {
            text.parse().map(Some).map_err(serde::de::Error::custom)
        }
    }

    pub(super) fn serialize<S: Serializer>(
        hotkey: &Option<VoiceHotkey>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&hotkey.map(|key| key.key_string()).unwrap_or_default())
    }
}

/// `[voice]` 一节。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceConfig {
    /// 语音输入总开关。关掉后触发键与右键长按都不接管，Server 也不加载模型。
    pub enabled: bool,

    /// 用哪条识别线：`offline` 本机离线（缺省）/ `volcengine` 云端（M2，未接入时触发只报状态）。
    pub provider: VoiceProvider,

    /// 在可编辑输入框里长按鼠标右键说话（下一批接入）；关掉后右键完全恢复系统行为，
    /// Server 不装鼠标钩子。短按右键始终保留上下文菜单。
    pub mouse_trigger: bool,

    /// 按住说话的键盘触发键，缺省 Ctrl + Shift + 空格；空串禁用，只剩右键长按。
    #[serde(with = "optional_hotkey")]
    pub hotkey: Option<VoiceHotkey>,

    /// 离线模型目录覆盖（里面放 `model.int8.onnx` 与 `tokens.txt`）；空为缺省位置
    /// （用户数据目录 `downloads/models/sensevoice/`）。相对路径按 Server 工作目录解，
    /// 建议写绝对路径。
    pub model_dir: String,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            provider: VoiceProvider::Offline,
            mouse_trigger: true,
            hotkey: Some(VoiceHotkey::DEFAULT),
            model_dir: String::new(),
        }
    }
}

impl VoiceConfig {
    /// 生效的键盘触发键：总开关关着、或没配触发键、或组合在 Windows 上进不了击键 sink 时为 `None`。
    pub fn effective_hotkey(&self) -> Option<VoiceHotkey> {
        self.enabled
            .then_some(self.hotkey)
            .flatten()
            .filter(|hotkey| hotkey.usable_on_windows())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_offline_ctrl_shift_space() {
        let config = VoiceConfig::default();
        assert!(config.enabled);
        assert_eq!(config.provider, VoiceProvider::Offline);
        assert!(config.mouse_trigger);
        assert_eq!(config.hotkey, Some(VoiceHotkey::DEFAULT));
        assert_eq!(config.model_dir, "");
        assert_eq!(config.effective_hotkey(), Some(VoiceHotkey::DEFAULT));
    }

    #[test]
    fn hotkey_parses_space_and_chars() {
        for (text, canonical) in [
            ("ctrl+space", "control+space"),
            ("control+space", "control+space"),
            ("ctrl+alt+v", "control+option+v"),
            ("shift+ctrl+.", "control+shift+."),
            ("ctrl+9", "control+9"),
        ] {
            assert_eq!(
                text.parse::<VoiceHotkey>().unwrap().key_string(),
                canonical,
                "{text}"
            );
        }
        assert_eq!(VoiceHotkey::DEFAULT.virtual_key(), 0x20);
        assert_eq!(VoiceHotkey::DEFAULT.label(), "⌃⇧Space");
        assert!("space".parse::<VoiceHotkey>().is_err());
        assert!("ctrl+enter".parse::<VoiceHotkey>().is_err());
        assert!("ctrl+-".parse::<VoiceHotkey>().is_err());
        assert!("hyper+space".parse::<VoiceHotkey>().is_err());
    }

    #[test]
    fn release_key_covers_main_and_modifiers() {
        let hotkey = VoiceHotkey::DEFAULT;
        assert!(hotkey.is_release_key(0x20, false)); // 空格
        assert!(hotkey.is_release_key(0x11, false)); // Ctrl
        assert!(hotkey.is_release_key(0xA3, true)); // 右 Ctrl（扩展键）
        assert!(hotkey.is_release_key(0x10, false)); // Shift 在缺省组合里
        assert!(!hotkey.is_release_key(b'A' as u32, false));
    }

    fn key_event(virtual_key: u32, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(virtual_key, None, modifiers)
    }

    /// B05：小键盘数字与专用导航键物理区分。同一导航虚拟键，
    /// 不带扩展标志的是小键盘键（NumLock 关 / 按住 Ctrl 时的报法），
    /// 带标志的是专用导航区，不能误触发、误松开。
    #[test]
    fn numpad_digit_is_distinguished_from_dedicated_nav_key() {
        // (数字, 小键盘导航报法的虚拟键)：Insert/End/Down/PageDown/Left/
        // Clear/Right/Home/Up/PageUp
        let nav = [0x2D, 0x23, 0x28, 0x22, 0x25, 0x0C, 0x27, 0x24, 0x26, 0x21];
        let ctrl = KeyModifiers {
            ctrl: true,
            ..KeyModifiers::default()
        };
        for (digit, nav_vk) in nav.iter().enumerate() {
            let hotkey: VoiceHotkey = format!("ctrl+{digit}").parse().unwrap();
            // 主键盘数字行、NumLock 开的小键盘、Ctrl / NumLock 关时
            // 小键盘的导航报法（不带扩展标志）：都触发。
            for vk in [0x30 + digit as u32, 0x60 + digit as u32, *nav_vk] {
                assert!(
                    hotkey.matches(&key_event(vk, ctrl), false),
                    "ctrl+{digit} vk={vk:#x}"
                );
                assert!(hotkey.is_main_key(vk, false), "ctrl+{digit} vk={vk:#x}");
                assert!(hotkey.is_release_key(vk, false), "ctrl+{digit} vk={vk:#x}");
            }
            // 专用导航键（带扩展标志）：Ctrl+End / Ctrl+Home 等不触发，
            // 录音中按下 / 抬起它也不算松开触发键。
            assert!(
                !hotkey.matches(&key_event(*nav_vk, ctrl), true),
                "ctrl+{digit} 专用导航键 vk={nav_vk:#x}"
            );
            assert!(!hotkey.is_main_key(*nav_vk, true));
            assert!(!hotkey.is_release_key(*nav_vk, true));
        }
    }

    #[test]
    fn numpad_forms_follow_numlock_and_modifiers() {
        let ctrl = KeyModifiers {
            ctrl: true,
            ..KeyModifiers::default()
        };
        let ctrl_shift = KeyModifiers {
            ctrl: true,
            shift: true,
            ..KeyModifiers::default()
        };
        let shift = KeyModifiers {
            shift: true,
            ..KeyModifiers::default()
        };
        let ctrl1: VoiceHotkey = "ctrl+1".parse().unwrap();
        // NumLock 关着单按小键盘1（End 报法、无修饰键）不触发：组合对不上。
        assert!(!ctrl1.matches(&key_event(0x23, KeyModifiers::default()), false));
        // Ctrl+Shift+小键盘1 无论报数字键还是导航键都触发，专用 End 不触发。
        let ctrl_shift1: VoiceHotkey = "ctrl+shift+1".parse().unwrap();
        assert!(ctrl_shift1.matches(&key_event(0x61, ctrl_shift), false));
        assert!(ctrl_shift1.matches(&key_event(0x23, ctrl_shift), false));
        assert!(!ctrl_shift1.matches(&key_event(0x23, ctrl_shift), true));
        // Shift+小键盘1（NumLock 开、或关着被 Shift 反转）报数字键，触发；
        // Shift+专用 End 不触发。
        let shift1: VoiceHotkey = "shift+1".parse().unwrap();
        assert!(shift1.matches(&key_event(0x61, shift), false));
        assert!(!shift1.matches(&key_event(0x23, shift), true));
        // 修饰键先松开后小键盘1 还按着：重复报法随 NumLock 变
        // （数字键 / 导航键），抑制判定两种都认，专用 End 不认。
        assert!(ctrl1.is_main_key(0x61, false));
        assert!(ctrl1.is_main_key(0x23, false));
        assert!(!ctrl1.is_main_key(0x23, true));
        assert!(ctrl1.matches(&key_event(0x31, ctrl), false)); // 主键盘 1 照常
    }

    #[test]
    fn numpad_period_is_distinguished_from_dedicated_delete() {
        let ctrl = KeyModifiers {
            ctrl: true,
            ..KeyModifiers::default()
        };
        let hotkey: VoiceHotkey = "ctrl+.".parse().unwrap();
        // 主键盘句号、小键盘句号（VK_DECIMAL）、小键盘句号的
        // Delete 报法（不带扩展标志）：都触发。
        for vk in [0xBE, 0x6E, 0x2E] {
            assert!(hotkey.matches(&key_event(vk, ctrl), false), "vk={vk:#x}");
            assert!(hotkey.is_release_key(vk, false), "vk={vk:#x}");
        }
        // 专用 Delete（带扩展标志）不触发、也不算松开。
        assert!(!hotkey.matches(&key_event(0x2E, ctrl), true));
        assert!(!hotkey.is_release_key(0x2E, true));
    }

    #[test]
    fn config_roundtrips_and_empty_hotkey_disables() {
        let config: VoiceConfig = toml::from_str(
            "enabled = true\nprovider = \"offline\"\nmouse_trigger = false\nhotkey = \"\"\nmodel_dir = \"D:/models/sensevoice\"\n",
        )
        .unwrap();
        assert!(!config.mouse_trigger);
        assert_eq!(config.hotkey, None);
        assert_eq!(config.effective_hotkey(), None);
        assert_eq!(config.model_dir, "D:/models/sensevoice");

        let text = toml::to_string(&VoiceConfig::default()).unwrap();
        assert!(text.contains("hotkey = \"control+shift+space\""), "{text}");
        assert_eq!(
            toml::from_str::<VoiceConfig>(&text).unwrap(),
            VoiceConfig::default()
        );
    }

    #[test]
    fn alt_or_win_hotkey_is_not_effective_on_windows() {
        let config: VoiceConfig = toml::from_str("hotkey = \"alt+space\"\n").unwrap();
        assert!(config.hotkey.is_some());
        assert_eq!(config.effective_hotkey(), None);
        let disabled: VoiceConfig = toml::from_str("enabled = false\n").unwrap();
        assert_eq!(disabled.effective_hotkey(), None);
    }
}
