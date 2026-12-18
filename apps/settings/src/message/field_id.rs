//! 输入框的编号：编辑状态按它存在 `Settings::fields` 里。

/// 输入框：云服务页的三个，中英文页的保持半角符号，输入页的自定义模糊音，短语编辑卡片里的三个，生词本页的搜索框。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FieldId {
    BaseUrl,
    Model,
    ApiKey,

    /// 中英文页「保持半角的符号」（`[general] half_width_symbols`）。
    HalfWidthSymbols,

    /// 输入页「自定义规则」（`[fuzzy] custom`）：几条 `音=音` 空格隔开。
    FuzzyCustom,
    PhraseCode,
    PhraseWeight,
    PhraseText,
    /// 生词本页的搜索框，不存进配置。
    VocabularySearch,

    /// 词库页「加一条屏蔽词」的输入框：回车加进去、顺手清空，不直接对应某个配置键。
    BlockedWord,

    /// 语音页「键盘触发键」（`[voice] hotkey`）：`control+shift+space` 写法，空串禁用键盘触发。
    VoiceHotkey,

    /// 语音页云端密钥（`[voice] cloud_api_key`）：和云服务页的密钥一样不回显。
    VoiceApiKey,
}

impl FieldId {
    /// 存进配置的那几个（短语的几个随卡片一起存）。
    pub const ALL: [Self; 8] = [
        Self::BaseUrl,
        Self::Model,
        Self::ApiKey,
        Self::HalfWidthSymbols,
        Self::FuzzyCustom,
        Self::BlockedWord,
        Self::VoiceHotkey,
        Self::VoiceApiKey,
    ];

    /// 配置文件里的键（[`Self::HalfWidthSymbols`] 在 `[general]`，[`Self::FuzzyCustom`] 在 `[fuzzy]`，
    /// 语音的两个在 `[voice]`，其余在 `[predict]`）。
    pub fn key(self) -> &'static str {
        match self {
            Self::BaseUrl => "base_url",
            Self::Model => "model",
            Self::ApiKey => "api_key",
            Self::HalfWidthSymbols => "half_width_symbols",
            Self::FuzzyCustom => "custom",
            Self::PhraseCode => "code",
            Self::PhraseWeight => "weight",
            Self::PhraseText => "text",
            Self::VocabularySearch => "vocabulary-search",
            // 屏蔽词输入框不直接对应某个键（提交时整张表一起写）
            Self::BlockedWord => "blocked",
            Self::VoiceHotkey => "hotkey",
            Self::VoiceApiKey => "cloud_api_key",
        }
    }
}
