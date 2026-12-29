//! 编辑会话：TSF 不允许直接改文档，要经 `RequestEditSession` 申请、在回调里拿着 edit cookie 读写。
//! 写组句 / 上屏在 [`update`]，读选区（翻译选中文字）在 [`selection`]，读光标前文与输入框私密判定（本地整句模型 / 密码框）在 [`surrounding`]，候选窗口的定位锚点在 [`anchor`]，语音浮窗贴光标在 [`voice_anchor`]。

mod anchor;
mod selection;
mod surrounding;
mod update;
mod voice_anchor;

pub(crate) use self::anchor::{caret_rect, measured_rect, mouse_screen_rect};
pub(crate) use self::selection::request_selection;
pub(crate) use self::surrounding::{InputContext, input_context};
pub(crate) use self::update::{request_pair_backspace, request_update};
pub(crate) use self::voice_anchor::{
    clear_privacy_probe, note_server_protocol, privacy_probe_diagnostic, privacy_probe_fresh,
    request_privacy_probe, request_voice_anchor,
};
