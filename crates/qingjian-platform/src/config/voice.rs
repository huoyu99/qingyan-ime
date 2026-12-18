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

    /// 小键盘数字的虚拟键（VK_NUMPAD0 起）：显示写 numN，小键盘
    /// 按下也要能触发，不能只有主键盘数字行认。
    fn numpad_key(self) -> Option<u32> {
        match self.key {
            VoiceKey::Char(key) if key.is_ascii_digit() => Some(0x60 + u32::from(key as u8 - b'0')),
            _ => None,
        }
    }

    /// 按住 Ctrl 时小键盘数字在 Windows 上报的是导航键
    /// （Ctrl+小键盘1 = End、2 = Down、7 = Home……），也要认。
    fn numpad_ctrl_key(self) -> Option<u32> {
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
            _ => None,
        }
    }

    /// 按键是否命中这个组合：虚拟键 + 物理修饰键（不含 Caps / 中英模式两个状态位）。
    pub fn matches(self, event: &KeyEvent) -> bool {
        (event.virtual_key == self.virtual_key()
            || self.numpad_key() == Some(event.virtual_key)
            || (self.modifiers.control && self.numpad_ctrl_key() == Some(event.virtual_key)))
            && event.modifiers.chord() == KeyModifiers::from(self.modifiers)
    }

    /// 抬起这个虚拟键算不算松开触发键：主键抬起算，任一修饰键抬起也算
    /// （先松 Ctrl 再松空格一样是说完了）。左右修饰键都认。
    pub fn is_release_key(self, virtual_key: u32) -> bool {
        if virtual_key == self.virtual_key()
            || self.numpad_key() == Some(virtual_key)
            || (self.modifiers.control && self.numpad_ctrl_key() == Some(virtual_key))
        {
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
        assert!(hotkey.is_release_key(0x20)); // 空格
        assert!(hotkey.is_release_key(0x11)); // Ctrl
        assert!(hotkey.is_release_key(0xA3)); // 右 Ctrl
        assert!(hotkey.is_release_key(0x10)); // Shift 在缺省组合里
        assert!(!hotkey.is_release_key(b'A' as u32));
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
