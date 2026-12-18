//! 输入框：编辑状态与配置之间的换入、存回。

use bamboo_slip::TextEdit;
use qingjian_core::CustomRule;
use qingjian_platform::VoiceHotkey;

use super::Settings;
use crate::i18n::{tr, tr_args};
use crate::message::FieldId;

impl Settings {
    pub(super) fn with_fields(mut self) -> Self {
        for id in FieldId::ALL {
            self.reset_field(id);
        }
        self
    }

    /// 输入框换回配置里的值（密钥框总是空的，不显示已存的密钥）。
    pub(super) fn reset_field(&mut self, id: FieldId) {
        let predict = &self.config.predict;
        let value = match id {
            FieldId::BaseUrl => predict.base_url.clone(),
            FieldId::Model => predict.model.clone(),
            FieldId::ApiKey => String::new(),
            FieldId::HalfWidthSymbols => self.config.general.half_width_symbols.clone(),
            FieldId::FuzzyCustom => self.config.fuzzy.custom.join(" "),
            FieldId::VocabularySearch => String::new(),
            // 屏蔽词输入框每次都是空的，等这一条敲完再提交
            FieldId::BlockedWord => String::new(),
            // 语音触发键显示配置里的写法，没设置（空串禁用）就是空的
            FieldId::VoiceHotkey => self
                .config
                .voice
                .hotkey
                .map(|hotkey| hotkey.key_string())
                .unwrap_or_default(),
            // 云端密钥和云服务页的密钥一样不回显
            FieldId::VoiceApiKey => String::new(),
            FieldId::PhraseCode | FieldId::PhraseWeight | FieldId::PhraseText => return,
        };
        self.fields.insert(id, TextEdit::new(value));
    }

    /// 存一个输入框：没改的不存；清空等于不改，保持半角的符号与自定义模糊音除外（清空就是一个都不要）。
    pub(super) fn commit(&mut self, id: FieldId) {
        let Some(text) = self
            .fields
            .get(&id)
            .map(|edit| edit.text().trim().to_owned())
        else {
            return;
        };
        match id {
            FieldId::BaseUrl | FieldId::Model => {
                let current = match id {
                    FieldId::BaseUrl => &self.config.predict.base_url,
                    _ => &self.config.predict.model,
                };
                if !text.is_empty() && text != *current {
                    self.write("predict", id.key(), text);
                }
            }
            // 只留会转全角的标点，存下来的就是生效的
            FieldId::HalfWidthSymbols => {
                let mut symbols = String::new();
                for c in text.chars() {
                    if qingjian_core::punctuation::converts(c) && !symbols.contains(c) {
                        symbols.push(c);
                    }
                }
                if symbols != self.config.general.half_width_symbols {
                    self.write("general", id.key(), symbols);
                }
            }
            FieldId::FuzzyCustom => self.commit_fuzzy_custom(&text),
            // 屏蔽词输入框：回车把这一条加进去，然后清空等下一句
            FieldId::BlockedWord => self.change_blocked_word(&text, true),
            FieldId::PhraseCode
            | FieldId::PhraseWeight
            | FieldId::PhraseText
            | FieldId::VocabularySearch => return,
            FieldId::ApiKey if text.is_empty() => {}
            // 密码框看不见内容，粘贴多了（带上了终端提示符、命令）用户发现不了
            FieldId::ApiKey if text.chars().any(|c| !c.is_ascii_graphic()) => {
                self.notice = Some(("cloud", tr("cloud.bad_key").to_owned()));
            }
            FieldId::ApiKey => {
                qingjian_platform::logs::secrets::register(&text);
                self.write("predict", id.key(), text);
                self.notice = Some(("cloud", tr("cloud.key_saved").to_owned()));
            }
            FieldId::VoiceHotkey => self.commit_voice_hotkey(&text),
            FieldId::VoiceApiKey if text.is_empty() => {}
            FieldId::VoiceApiKey if text.chars().any(|c| !c.is_ascii_graphic()) => {
                self.notice = Some(("voice-cloud", tr("voice.bad_key").to_owned()));
            }
            FieldId::VoiceApiKey => {
                qingjian_platform::logs::secrets::register(&text);
                // VoiceConfig 还没有 cloud_api_key 字段（M2 接云端时加）：先原样写进
                // [voice]，toml_edit 写的时候保留、重读时忽略，密钥不会丢
                self.write("voice", id.key(), text);
                self.notice = Some(("voice-cloud", tr("voice.key_saved").to_owned()));
            }
        }
        self.reset_field(id);
    }

    /// 存语音触发键：空串禁用键盘触发（只剩鼠标长按）；认得出的按规范写法存；
    /// 认不出的提示一句、不存，输入框换回配置里的值。带 Alt / Win 的组合在
    /// Windows 上进不了击键 sink、实际不会触发，存是存，额外提醒一句。
    fn commit_voice_hotkey(&mut self, text: &str) {
        match parse_voice_hotkey(text) {
            Ok(value) => {
                let current = self
                    .config
                    .voice
                    .hotkey
                    .map(|hotkey| hotkey.key_string())
                    .unwrap_or_default();
                let changed = value != current;
                if changed {
                    self.write("voice", FieldId::VoiceHotkey.key(), value.clone());
                }
                // 只在刚改成这种组合时提醒：换页补存会把每个输入框都 commit 一遍
                if changed
                    && let Ok(hotkey) = value.parse::<VoiceHotkey>()
                    && !hotkey.usable_on_windows()
                {
                    self.notice = Some(("voice", tr("voice.hotkey_alt_win").to_owned()));
                }
            }
            Err(()) => {
                self.notice = Some(("voice", tr("voice.hotkey_bad").to_owned()));
            }
        }
    }

    /// 加一条或删一条屏蔽词：`add` 为真加、为假删。列表变了才写配置。
    ///
    /// 输入框（回车）与列表上的「移除」都走这里，规则只写一份。
    /// 改之前先重读配置：设置开着时候选右键也会往这张表里加词，拿打开时的旧列表整份写回会把它冲掉。
    pub(super) fn change_blocked_word(&mut self, word: &str, add: bool) {
        let word = word.trim();
        if word.is_empty() {
            return;
        }
        self.reload();
        let mut words = self.config.dictionaries.blocked.clone();
        if add {
            if words.iter().any(|w| w == word) {
                return;
            }
            words.push(word.to_owned());
        } else {
            words.retain(|w| w != word);
        }
        self.config.dictionaries.blocked = words.clone();
        self.write_list("dictionaries", "blocked", &words);
    }

    /// 存自定义模糊音：认得出的按规范写法存、去重；删掉的规则从关着的名单里也去掉；认不出的提示一句，不存。
    fn commit_fuzzy_custom(&mut self, text: &str) {
        let (rules, bad) = parse_custom_rules(text);
        let fuzzy = &self.config.fuzzy;
        if rules != fuzzy.custom {
            let off: Vec<String> = fuzzy
                .custom_off
                .iter()
                .filter(|rule| rules.contains(rule))
                .cloned()
                .collect();
            let off_changed = off != fuzzy.custom_off;
            self.write("fuzzy", "custom", toml_edit::Array::from_iter(&rules));
            if off_changed {
                self.write("fuzzy", "custom_off", toml_edit::Array::from_iter(&off));
            }
        }
        if !bad.is_empty() {
            let rules = bad.join(" ");
            self.notice = Some((
                "fuzzy-custom",
                tr_args("input.fuzzy_custom_bad", &[("rules", &rules)]),
            ));
        }
    }
}

/// 语音触发键输入框的校验：空串是禁用（存空串），其余要能解析成
/// [`VoiceHotkey`]，存规范写法（`ctrl+space` 存成 `control+space`）。
fn parse_voice_hotkey(text: &str) -> Result<String, ()> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(String::new());
    }
    text.parse::<VoiceHotkey>()
        .map(|hotkey| hotkey.key_string())
        .map_err(|_| ())
}

/// 输入框里的几条规则：认得出的（规范写法、去重）与认不出的原文。等号两边的空格、全角等号都认，
/// 规则之间空格、逗号、顿号、分号隔开都行。
fn parse_custom_rules(text: &str) -> (Vec<String>, Vec<String>) {
    let mut joined = text.replace('＝', "=");
    while joined.contains(" =") || joined.contains("= ") {
        joined = joined.replace(" =", "=").replace("= ", "=");
    }
    let mut rules = Vec::new();
    let mut bad = Vec::new();
    for item in joined
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | '，' | '、' | ';' | '；'))
        .filter(|item| !item.is_empty())
    {
        match CustomRule::parse(item) {
            Some(rule) if !rules.contains(&rule.text()) => rules.push(rule.text()),
            Some(_) => {}
            None => bad.push(item.to_owned()),
        }
    }
    (rules, bad)
}

#[cfg(test)]
mod tests {
    use super::{parse_custom_rules, parse_voice_hotkey};

    #[test]
    fn custom_rules_are_normalized_and_bad_ones_reported() {
        let (rules, bad) = parse_custom_rules("ian = iang，FA=hua  ian＝iang zh=ang");
        assert_eq!(rules, ["ian=iang", "fa=hua"]);
        assert_eq!(bad, ["zh=ang"]);
    }

    #[test]
    fn voice_hotkey_empty_disables_and_valid_is_canonicalized() {
        assert_eq!(parse_voice_hotkey(""), Ok(String::new()));
        assert_eq!(parse_voice_hotkey("   "), Ok(String::new()));
        assert_eq!(
            parse_voice_hotkey("ctrl+shift+space"),
            Ok("control+shift+space".to_owned())
        );
        assert_eq!(parse_voice_hotkey(" Ctrl+V "), Ok("control+v".to_owned()));
    }

    #[test]
    fn voice_hotkey_rejects_garbage() {
        for text in ["space", "ctrl+enter", "ctrl+-", "hyper+space", "ctrl+"] {
            assert_eq!(parse_voice_hotkey(text), Err(()), "{text}");
        }
    }
}
