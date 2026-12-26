//! 可同时启用的额外翻页键；只接受已提供的三组符号，与主翻页键并存。

use serde::{Deserialize, Serialize};

use super::PAGE_KEY_OPTIONS;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<String>", into = "Vec<String>")]
pub struct PageKeys(u8);

/// 缺省额外翻页键：`[ ]`。主翻页键缺省改 `-` `=` 后，老习惯的方括号
/// 靠这一组继续翻页；配置里显式写 `extra_page_keys = []` 的存量用户
/// 不受影响（显式值优先，不会被缺省覆盖）。
/// 位下标与 [`PAGE_KEY_OPTIONS`] 里 `"[]"` 的位置（第 2 项）对应，
/// 重排选项时同步改这里，下面的测试会拦住对不上的情况。
pub const DEFAULT_EXTRA_PAGE_KEYS: PageKeys = PageKeys(1 << 1);

impl PageKeys {
    pub fn contains(self, pair: &str) -> bool {
        PAGE_KEY_OPTIONS
            .iter()
            .position(|value| *value == pair)
            .is_some_and(|index| self.0 & (1 << index) != 0)
    }

    pub fn with(mut self, pair: &str, enabled: bool) -> Self {
        if let Some(index) = PAGE_KEY_OPTIONS.iter().position(|value| *value == pair) {
            if enabled {
                self.0 |= 1 << index;
            } else {
                self.0 &= !(1 << index);
            }
        }
        self
    }

    pub fn step(self, character: char) -> Option<isize> {
        PAGE_KEY_OPTIONS
            .iter()
            .filter(|pair| self.contains(pair))
            .find_map(|pair| {
                let mut chars = pair.chars();
                if chars.next() == Some(character) {
                    Some(-1)
                } else if chars.next() == Some(character) {
                    Some(1)
                } else {
                    None
                }
            })
    }
}

impl TryFrom<Vec<String>> for PageKeys {
    type Error = String;

    fn try_from(values: Vec<String>) -> Result<Self, Self::Error> {
        let mut keys = Self::default();
        for value in values {
            if !PAGE_KEY_OPTIONS.contains(&value.as_str()) {
                return Err(format!("unknown page key pair: {value:?}"));
            }
            keys = keys.with(&value, true);
        }
        Ok(keys)
    }
}

impl From<PageKeys> for Vec<String> {
    fn from(keys: PageKeys) -> Self {
        PAGE_KEY_OPTIONS
            .iter()
            .filter(|pair| keys.contains(pair))
            .map(|pair| (*pair).to_owned())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_extra_is_brackets_only() {
        assert!(DEFAULT_EXTRA_PAGE_KEYS.contains("[]"));
        assert!(!DEFAULT_EXTRA_PAGE_KEYS.contains("-="));
        assert!(!DEFAULT_EXTRA_PAGE_KEYS.contains(",."));
        assert_eq!(DEFAULT_EXTRA_PAGE_KEYS.step('['), Some(-1));
        assert_eq!(DEFAULT_EXTRA_PAGE_KEYS.step(']'), Some(1));
        assert_eq!(DEFAULT_EXTRA_PAGE_KEYS.step('-'), None);
        assert_eq!(DEFAULT_EXTRA_PAGE_KEYS.step('='), None);
        let written: Vec<String> = DEFAULT_EXTRA_PAGE_KEYS.into();
        assert_eq!(written, ["[]"]);
    }
}
