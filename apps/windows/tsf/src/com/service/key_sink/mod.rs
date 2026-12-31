//! `ITfKeyEventSink`：所有键先经 `OnTestKeyDown` 判吃不吃（[`TextService_Impl::would_eat`]，与 Router 的分派对齐），
//! 吃的键在 `OnKeyDown` 里转发给 Server 并按结果更新文档；单击中英切换键（`[shortcut] switch_mode`）的判定与保留键命中也在这里。
//! 上下文禁了键盘（密码框，见 [`context`](crate::com::context)）时没在组句的键一律放行。
//! 没在组句的数字在 Test 里先问 Server：Passthrough 不吃（原生投递），避免 `InsertTextAtSelection`
//! 在未设 `KEYBOARD_DISABLED` 的 `IS_NUMERIC_PASSWORD`（绿联等）里光标不前进导致倒序。

use std::time::Instant;

use windows::Win32::Foundation::{FALSE, LPARAM, TRUE, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    VK_BACK, VK_CAPITAL, VK_LSHIFT, VK_RETURN, VK_RSHIFT, VK_SHIFT, VK_SPACE,
};
use windows::Win32::UI::TextServices::{ITfContext, ITfKeyEventSink_Impl};
use windows::Win32::UI::WindowsAndMessaging::GetMessageTime;
use windows::core::{BOOL, GUID, Ref, Result};

use qingjian_platform::protocol::{CaretEdit, KeyEvent, KeyOutcome};
use qingjian_platform::{KeyCombo, VoiceHotkey};

use super::TextService_Impl;
use super::next::Next;
use crate::client::KeyReply;
use crate::com::composition::preedit_string;
use crate::com::key::event::{
    digit_key, is_edit, is_letter, is_mode_letter, is_nav, to_key_event_with_modes,
};
use crate::com::key::inject::{
    caret_by_keys, press_backspace, press_backspace_and_delete, press_delete,
};
use crate::com::key::preserved;
use crate::com::log::{key_label, log};

/// 按下快照发送前复核（B18 / v15 安全回归）：判定拿到
/// 普通等级 / 代次后还要发探针请求、可能重连，这期间
/// 字段可能已切走、私密置真、纪元失效。发送前任一
/// 条件不成立就整记放弃，绝不拿旧快照在失效字段开录
/// 或把文本提交过去。只判状态，不阻塞宿主：复核都是
/// 本地读 + 一次新鲜定级，不等待异步结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VoicePressReject {
    NoContext,
    SharedPrivate,
    KeyboardDisabled,
    KeyboardStateUnknown,
    EpochChanged,
    ContextChanged,
    NotFocused,
    GradeChanged,
}

impl VoicePressReject {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::NoContext => "no-context",
            Self::SharedPrivate => "shared-private",
            Self::KeyboardDisabled => "keyboard-disabled",
            Self::KeyboardStateUnknown => "keyboard-state-unknown",
            Self::EpochChanged => "epoch-changed",
            Self::ContextChanged => "context-changed",
            Self::NotFocused => "not-focused",
            Self::GradeChanged => "grade-or-generation-changed",
        }
    }
}

/// 复核输入全是调用方刚读到的当前状态；`snapshot` 是
/// 判定那一刻的 `(等级, 代次)`，`current` 是发送前
/// 重读的新鲜定级。两者必须完全一致且为确知普通。
#[allow(clippy::too_many_arguments)]
pub(super) fn voice_press_reject(
    snapshot: (qingjian_platform::protocol::FieldGrade, u64),
    current: (qingjian_platform::protocol::FieldGrade, u64),
    has_context: bool,
    shared_private: bool,
    keyboard_disabled: Option<bool>,
    epoch_unchanged: bool,
    context_unchanged: bool,
    focused: bool,
) -> Option<VoicePressReject> {
    use qingjian_platform::protocol::FieldGrade;
    if !has_context {
        return Some(VoicePressReject::NoContext);
    }
    if shared_private {
        return Some(VoicePressReject::SharedPrivate);
    }
    match keyboard_disabled {
        Some(true) => return Some(VoicePressReject::KeyboardDisabled),
        None => return Some(VoicePressReject::KeyboardStateUnknown),
        Some(false) => {}
    }
    if !epoch_unchanged {
        return Some(VoicePressReject::EpochChanged);
    }
    if !context_unchanged {
        return Some(VoicePressReject::ContextChanged);
    }
    if !focused {
        return Some(VoicePressReject::NotFocused);
    }
    if snapshot.0 != FieldGrade::Ordinary || snapshot.1 == 0 || current != snapshot {
        return Some(VoicePressReject::GradeChanged);
    }
    None
}

impl ITfKeyEventSink_Impl for TextService_Impl {
    /// 失焦：把敲了一半的拼音原样落定（对应 macOS 的 `commitComposition`）。切窗口时这条回调不触发，
    /// 靠的是 [`crate::com::focus`]；两条路都汇到 [`TextService_Impl::set_focus`]，落定只有一份。
    fn OnSetFocus(&self, fforeground: BOOL) -> Result<()> {
        self.set_focus(fforeground.as_bool());
        Ok(())
    }

    /// 所有键（含之后被吃掉的）都先经过这里，Shift 单击的判定放在这一层。
    fn OnTestKeyDown(&self, pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        let vk = wparam.0 as u32;
        self.note_key_down(vk, lparam);
        if vk != VK_BACK.0 as u32 && !is_shift(vk) {
            self.shared.disarm_pair_backspace();
        }
        if self.keyboard_disabled(&pic) {
            return Ok(FALSE);
        }
        if self.voice_suppressed(vk, is_extended(lparam)) {
            return Ok(TRUE);
        }
        let event = self.key_event(vk, is_repeat(lparam));
        // 语音触发键（缺省 Ctrl + Shift + 空格）按住说话：吃下，OnKeyDown 报 Server 开录音。
        // 私密框不吃（Server 还会再判一次）；带 Alt / Win 的组合 Server 已滤掉不下发。
        // 扩展键标志区分小键盘键与专用导航键（Ctrl+小键盘1 与 Ctrl+End 同报
        // VK_END，只有后者带标志），见 VoiceHotkey::is_main_key。
        // 热键命中先记下击键上下文再定级：pic 是这一刻的权威字段，
        // 记下的旧上下文（同文档上一个字段）探针缓存不能判它。
        if self
            .voice_hotkey_decision(&pic, &event, is_extended(lparam), "test")
            .is_some()
        {
            return Ok(TRUE);
        }
        if let Some(eat) = self
            .preflight_digit(&pic, event)
            .or_else(|| self.preflight_syllable_jump(&pic, event))
            .or_else(|| self.preflight_passthrough(&pic, event, lparam))
        {
            return Ok(eat.into());
        }
        let eat = self.would_eat(&event);
        // Explorer 改名框无法输入定位（真机 P0）：只记宿主与判定，
        // 不记键内容。eat=true 后无组句/无上屏看 composition 日志，
        // eat=false 说明键原生交回应用、问题在应用侧焦点。
        if crate::com::host_app_name().is_some_and(|name| name.eq_ignore_ascii_case("explorer.exe"))
        {
            log(&format!(
                "explorer key test: eat={eat} composing={} english={} private={}",
                self.shared.composing(),
                self.mode_state.english(),
                self.shared.is_private()
            ));
        }
        // 不吃的键交给应用：用户的动作已经离开这段组句了，
        // 「刚删空」到此作废（issue #932）。不清的话它会一直留着，
        // 下一轮在组句外长按退格时第一记被吃、系统的自动重复被截断，
        // 表现为「只删一个就不动了」。
        if !eat {
            self.shared.set_emptied_backspace(false);
        }
        Ok(eat.into())
    }

    fn OnKeyDown(&self, pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        let vk = wparam.0 as u32;
        self.note_key_down(vk, lparam);
        if self.keyboard_disabled(&pic) {
            return Ok(FALSE);
        }
        if self.voice_suppressed(vk, is_extended(lparam)) {
            return Ok(TRUE);
        }
        let event = self.key_event(vk, is_repeat(lparam));
        if let Some(hotkey) = self.voice_hotkey()
            && hotkey.matches(&event, is_extended(lparam))
            && let Some((grade, generation)) =
                self.voice_hotkey_decision(&pic, &event, is_extended(lparam), "down")
        {
            self.press_voice_key(&pic, hotkey, grade, generation);
            return Ok(TRUE);
        }
        if let Some(next) = self.pending_preflight.borrow_mut().take() {
            return Ok(self.apply_key_outcome(pic, &event, next).into());
        }
        Ok(self.handle_key(pic, event).into())
    }

    fn OnTestKeyUp(&self, _pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        self.last_passthrough_key.set(None);
        self.note_key_up(wparam.0 as u32);
        if self.voice_suppressed(wparam.0 as u32, is_extended(lparam)) {
            return Ok(TRUE);
        }
        // 语音触发键松开（主键或任一修饰键先抬起都算）：吃下，OnKeyUp 报 Server 收尾。
        Ok(self
            .voice_release_key(wparam.0 as u32, is_extended(lparam))
            .into())
    }

    fn OnKeyUp(&self, _pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        self.last_passthrough_key.set(None);
        self.note_key_up(wparam.0 as u32);
        let extended = is_extended(lparam);
        if self.voice_suppressed(wparam.0 as u32, extended) {
            self.voice_suppress.set(None);
            return Ok(TRUE);
        }
        if self.voice_release_key(wparam.0 as u32, extended) {
            // 修饰键先抬起、主键还按着：抑制主键的重复与抬起直到它物理
            // 抬起。抑制认触发键的全部物理报法（小键盘数字键 / 导航键
            // 报法随 NumLock 与修饰键状态变），专用导航键不在内。
            if let Some(hotkey) = self.voice_hotkey_snapshot.get()
                && !hotkey.is_main_key(wparam.0 as u32, extended)
            {
                self.voice_suppress.set(Some(hotkey));
            }
            self.release_voice_key();
            return Ok(TRUE);
        }
        Ok(FALSE)
    }

    /// 保留键命中：切中英由 DLL 处理，翻译、AI 联想与组句期动态快捷键转发给 Server。
    fn OnPreservedKey(&self, pic: Ref<ITfContext>, rguid: *const GUID) -> Result<BOOL> {
        let guid = unsafe { *rguid };
        let jump_letter = preserved::syllable_jump_letter(guid);
        if jump_letter.is_some() {
            if !self.shared.is_private() {
                log("preserved key hit: syllable_jump");
            }
        } else {
            log(&format!("保留键命中 guid={guid:?}"));
        }
        if self.keyboard_disabled(&pic) {
            return Ok(FALSE);
        }
        self.key_tap.cancel();
        if guid == preserved::GUID_PUNCTUATION {
            return Ok(
                (self.punctuation_combo.get().is_some() && self.toggle_punctuation()).into(),
            );
        }
        if guid == preserved::GUID_SWITCH_MODE {
            self.set_english_mode(!self.mode_state.english());
            return Ok(true.into());
        }
        if guid == preserved::GUID_PAIR_BACKSPACE {
            self.shared.disarm_pair_backspace();
            let mut pair = None;
            if !self.shared.composing() && !self.shared.translating() && self.ensure_connected() {
                let event = self.key_event(VK_BACK.0 as u32, false);
                if let Some(Next::Document {
                    consumed: false,
                    commit: None,
                    preedit,
                    caret: Some(CaretEdit::DeletePair { opener, closer }),
                }) = self.query_key(&pic, event)
                    && preedit.is_empty()
                {
                    self.shared.note_passthrough_backspace();
                    pair = Some((opener, closer));
                }
            }
            let Some(pair) = pair else {
                self.shared.clear_pair_insert();
                self.shared.note_injected_backspace();
                self.shared.ignore_shift_events(press_backspace());
                return Ok(TRUE);
            };
            if let Ok(context) = pic.ok() {
                if caret_by_keys(context) && self.shared.take_recent_injected_left() {
                    self.shared.clear_pair_insert();
                    self.shared.note_injected_backspace();
                    self.shared
                        .ignore_shift_events(press_backspace_and_delete());
                    return Ok(TRUE);
                }
                if let Err(error) = crate::com::edit::request_pair_backspace(
                    context,
                    self.client_id.get(),
                    self.shared.clone(),
                    pair,
                ) {
                    log(&format!("request_pair_backspace failed: {error}"));
                    self.shared.clear_pair_insert();
                    self.shared.note_injected_backspace();
                    self.shared.ignore_shift_events(press_backspace());
                }
            } else {
                self.shared.clear_pair_insert();
                self.shared.note_injected_backspace();
                self.shared.ignore_shift_events(press_backspace());
            }
            return Ok(TRUE);
        }
        let composing_active =
            self.shared.composing() && !self.shared.translating() && !self.shared.text_box();
        let combo = if let Some(letter) = jump_letter {
            if composing_active && !self.mode_state.vietnamese() {
                Some(preserved::ctrl_letter_combo(letter))
            } else {
                self.sync_composing_preserved_keys();
                None
            }
        } else if guid == preserved::GUID_SINGLE_CHARS {
            if composing_active && !self.mode_state.vietnamese() {
                self.single_chars_preserved.get()
            } else {
                self.sync_composing_preserved_keys();
                None
            }
        } else if guid == preserved::GUID_NEXT_WORD {
            if composing_active && !self.mode_state.vietnamese() {
                self.next_word_preserved.get()
            } else {
                self.sync_composing_preserved_keys();
                None
            }
        } else if guid == preserved::GUID_TRANSLATE {
            self.translate_combo.get()
        } else if guid == preserved::GUID_TRANSLATE_PANEL && !self.shared.composing() {
            self.translate_panel_combo.get()
        } else if guid == preserved::GUID_PREDICT && self.shared.composing() {
            self.predict_combo.get()
        } else if guid == preserved::GUID_PRONOUNCE && self.shared.composing() {
            // 不在组句时返回 FALSE，把组合照常交还应用；Server 还会再判有没有高亮候选。
            self.pronounce_combo.get()
        } else if guid == preserved::GUID_TRADITIONAL {
            self.traditional_combo.get()
        } else {
            None
        };
        let Some(combo) = combo else {
            return Ok(FALSE);
        };
        let event = preserved::key_event(combo, self.mode_state.english());
        Ok(self.forward_key(pic, event).into())
    }
}

impl TextService_Impl {
    /// 始终检查上下文有没有禁键盘（密码框）：禁了整键放行、不组句、不记日志。
    /// 若组句态尚未清零时切入了密码框，立即清理本地组句状态并放行，避免按键被拦截或进入日志。
    fn keyboard_disabled(&self, pic: &Ref<ITfContext>) -> bool {
        let Ok(context) = pic.ok() else {
            return false;
        };
        let disabled = crate::com::context::keyboard_disabled(context);
        if disabled {
            if self.shared.composing() {
                self.shared.end_composing();
            }
            self.shared.set_private(true);
            // 私密必须报到 Server：只置本地状态的话，探针同值去重会把
            // 取消信号吞掉，录音在密码框里继续（客户端按已报值去重，
            // 密码框里逐键调用不刷消息；发送失败下一键重试）。
            if let Ok(mut guard) = self.engine.try_borrow_mut()
                && let Some(client) = guard.as_mut()
                && let Err(error) = client.set_private(true)
            {
                log(&format!("报私密状态失败: {error}"));
            }
        }
        disabled
    }

    /// 语音热键这一记吃不吃，并记脱敏诊断事件（B18 链路定位）：
    /// 热键命中时记 grade / generation / 探针结果与原因；缺省组合
    /// 到达但 Server 没下发触发键时也记一条，分清 synthetic 键
    /// 没到 TSF、设置没下发、字段 Unknown 三种断点。不记键内容
    /// 之外的任何用户数据（组合本身是配置，不是输入内容）。
    fn voice_hotkey_decision(
        &self,
        pic: &Ref<ITfContext>,
        event: &KeyEvent,
        extended: bool,
        stage: &str,
    ) -> Option<(qingjian_platform::protocol::FieldGrade, u64)> {
        let Some(hotkey) = self.voice_hotkey() else {
            if is_default_voice_combo(event) {
                log(&format!(
                    "voice hotkey {stage}: default combo reached TSF but no hotkey issued by server (settings not delivered or voice disabled)"
                ));
            }
            return None;
        };
        if !hotkey.matches(event, extended) {
            return None;
        }
        if self.shared.is_private() {
            log(&format!(
                "voice hotkey {stage}: matched but shared private flag set, not eaten"
            ));
            return None;
        }
        let Ok(context) = pic.ok() else {
            log(&format!(
                "voice hotkey {stage}: matched but no context, not eaten"
            ));
            return None;
        };
        self.note_key_context(context);
        let (grade, generation) = self.field_grade();
        let eat = grade == qingjian_platform::protocol::FieldGrade::Ordinary;
        log(&format!(
            "voice hotkey {stage}: matched grade={grade:?} generation={generation} eat={eat} {}",
            crate::com::edit::privacy_probe_diagnostic(context)
        ));
        // 吃下时把定级这一刻的等级 / 代次交给按下原子
        // 携带（v15）：Server 判开录用同一份证据，不靠
        // 上一拍 SyncMode 的已存值（B18 冷点击落后拒绝）。
        eat.then_some((grade, generation))
    }

    /// Server 下发的语音触发键；语音关 / 没配时为 `None`，DLL 不吃这个组合。
    fn voice_hotkey(&self) -> Option<VoiceHotkey> {
        self.input_settings
            .get()
            .and_then(|input| input.voice_hotkey)
    }

    /// 触发键按下：先报 Server 开录音（浮窗锚点先用退路，保证录音即时），
    /// 再起只读编辑会话量光标矩形补发锚点让浮窗贴光标，并开轮询等最终文本。
    /// 自动重复不重报；连不上 Server 就不进语音态，键已吃下这一记（免得空格漏进应用）。
    fn press_voice_key(
        &self,
        pic: &Ref<ITfContext>,
        hotkey: VoiceHotkey,
        grade: qingjian_platform::protocol::FieldGrade,
        generation: u64,
    ) {
        if self.voice_key_down.replace(true) {
            return;
        }
        // 快照按下这一刻的触发键：松开只认它，录音中改配置不影响收尾。
        self.voice_hotkey_snapshot.set(Some(hotkey));
        // 快照失效纪元：探针请求 / 重连期间切字段、失焦
        // 都会让纪元变化，发送前复核据此整记放弃。
        let epoch_before = crate::com::field::current_epoch();
        let context = pic.ok().ok().cloned();
        if let Some(context) = &context {
            // 最终文本经轮询交回时要写进这个文档，先记下上下文。
            self.shared.set_last_context(Some(context.clone()));
            // 触发前现查私密（异步探针 + 锚点会话里再查一次）：旧判定
            // 是假但已点进密码 / 无痕框时，探针报 Privacy 让 Server
            // 立刻作废刚开的录音，不留录音、不上屏。
            if let Err(error) = crate::com::edit::request_privacy_probe(
                context,
                self.client_id.get(),
                self.engine.clone(),
                self.shared.clone(),
            ) {
                log(&format!("requesting the privacy probe failed: {error}"));
            }
        }
        if !self.ensure_connected() {
            self.voice_key_down.set(false);
            self.voice_hotkey_snapshot.set(None);
            log("voice key: server not connected, not recording");
            return;
        }
        // 发送前复核（v15 安全回归）：判定后发过探针
        // 请求、可能重连过，期间字段可能已失效 / 切走 /
        // 私密置真。重读当前焦点上下文、共享私密、禁
        // 键盘三态、纪元与新鲜定级，任一与按下快照对
        // 不上就放弃这一记，绝不拿旧 grade/generation
        // 在失效字段开录。复核不等待异步探针，不阻塞
        // 宿主；放弃后松开判定靠 voice_key_down 已清，
        // 不会误发收尾。诊断只记原因分类与等级代次。
        let reject = match &context {
            None => Some(VoicePressReject::NoContext),
            Some(context) => voice_press_reject(
                (grade, generation),
                self.field_grade(),
                true,
                self.shared.is_private(),
                crate::com::context::keyboard_disabled_state(context),
                crate::com::field::epoch_current(epoch_before),
                self.focus_document_context().is_some_and(|current| {
                    crate::com::canonical_id(&current) == crate::com::canonical_id(context)
                }),
                self.context_is_focused(context),
            ),
        };
        if let Some(reject) = reject {
            self.voice_key_down.set(false);
            self.voice_hotkey_snapshot.set(None);
            log(&format!(
                "voice key down aborted before send: reason={} grade={grade:?} generation={generation} epoch={}",
                reject.label(),
                crate::com::field::current_epoch()
            ));
            return;
        }
        // 提示浮窗的退路锚点：组句时量到的候选锚点最准；没组句时 anchor 已被清、
        // Server 的 last_rect 也随候选窗收起而清，都靠不住，退到鼠标位置，
        // 保证浮窗先有地方摆；随后编辑会话量到的光标矩形会补发过来贴准。
        let rect = Some(
            self.shared
                .anchor()
                .unwrap_or_else(crate::com::edit::mouse_screen_rect),
        );
        let sent = self
            .engine
            .borrow_mut()
            .as_mut()
            .map(|client| client.voice_key(true, rect, Some(grade), Some(generation)));
        match sent {
            Some(Ok(())) => {
                self.shared.set_voice_active(true);
                log("voice key down: recording");
                if let Some(context) = &context
                    && let Err(error) = crate::com::edit::request_voice_anchor(
                        context,
                        self.client_id.get(),
                        self.engine.clone(),
                        self.shared.clone(),
                    )
                {
                    log(&format!(
                        "requesting the voice anchor session failed: {error}"
                    ));
                }
            }
            _ => {
                self.voice_key_down.set(false);
                self.voice_hotkey_snapshot.set(None);
                log("voice key down: send failed, disconnecting");
                self.disconnect();
            }
        }
    }

    /// 抬起的这个键算不算松开语音触发键（正按着才算）。
    fn voice_release_key(&self, vk: u32, extended: bool) -> bool {
        // 只认按下时的快照：录音中触发键被热加载改掉，松开判定
        // 拿新键会认不出这记抬起，录音一直开着收不了尾。
        self.voice_key_down.get()
            && self
                .voice_hotkey_snapshot
                .get()
                .is_some_and(|hotkey| hotkey.is_release_key(vk, extended))
    }

    /// 修饰键先松开后主键还按着：这一记是不是要抑制的主键重复 / 抬起。
    /// 按触发键的物理报法认（见 [`VoiceHotkey::is_main_key`]），
    /// 小键盘键抬起能清掉抑制，专用导航键不会被误吃。
    fn voice_suppressed(&self, vk: u32, extended: bool) -> bool {
        self.voice_suppress
            .get()
            .is_some_and(|hotkey| hotkey.is_main_key(vk, extended))
    }

    /// 触发键松开 / 失焦：报 Server 收尾识别。轮询保持开着，最终文本交回后
    /// 由轮询那拍关（`Update.voice_active` 变 false）。
    pub(super) fn release_voice_key(&self) {
        if !self.voice_key_down.replace(false) {
            return;
        }
        self.voice_hotkey_snapshot.set(None);
        let sent = self
            .engine
            .borrow_mut()
            .as_mut()
            .map(|client| client.voice_key(false, None, None, None));
        match sent {
            Some(Ok(())) => log("voice key up: finishing"),
            _ => {
                log("voice key up: send failed, disconnecting");
                self.shared.set_voice_active(false);
                self.disconnect();
            }
        }
    }

    /// `repeat` 是这一记是不是按住不放的自动重复（`lParam` bit 30）。退格用它区分
    /// 「手一直按着」与「手一下一下点」，见 issue #932。
    fn key_event(&self, vk: u32, repeat: bool) -> KeyEvent {
        to_key_event_with_modes(vk, self.mode_state.english(), self.mode_state.vietnamese())
            .with_repeat(repeat)
    }

    fn note_key_down(&self, vk: u32, lparam: LPARAM) {
        let shift = is_shift(vk);
        // 给 Chromium 系应用挪光标时模拟的 Shift（见 `key::inject`）不是用户按的
        if shift && self.shared.take_injected_shift() {
            return;
        }
        if !shift && self.key_tap.take_pending_shift() && self.mode_state.switch_keys().shift {
            self.commit_pending();
            self.mode_state.switch_chinese_foreign();
            self.refresh_mode_indicator();
            self.report_mode();
        }
        self.key_tap
            .key_down(vk, lparam, self.mode_state.tap_keys());
    }

    fn note_key_up(&self, vk: u32) {
        if vk == u32::from(VK_CAPITAL.0) {
            self.mode_state.notify();
        }
        if is_shift(vk) && self.shared.take_injected_shift() {
            return;
        }
        if self.key_tap.key_up(vk, self.mode_state.tap_keys()) {
            if is_shift(vk) {
                if !self.mode_state.third_enabled() {
                    if self.mode_state.switch_keys().shift {
                        self.set_english_mode(!self.mode_state.english());
                    }
                } else if self.key_tap.double_shift(true) {
                    self.commit_pending();
                    self.mode_state.switch_foreign();
                    self.refresh_mode_indicator();
                    self.report_mode();
                }
            } else if self.mode_state.third_enabled() {
                self.commit_pending();
                self.mode_state.switch_chinese_foreign();
                self.refresh_mode_indicator();
                self.report_mode();
            } else {
                self.set_english_mode(!self.mode_state.english());
            }
        }
    }

    /// 轮询取走超过 400 ms、没有第二下的 Shift；只有配置勾了单击 Shift 才切模式。
    pub(super) fn resolve_pending_shift(&self) {
        if !self.key_tap.resolve_shift() {
            return;
        }
        if !self.mode_state.switch_keys().shift {
            return;
        }
        self.commit_pending();
        self.mode_state.switch_chinese_foreign();
        self.refresh_mode_indicator();
        self.report_mode();
    }

    /// 这个键吃不吃，与 Router 的分派对齐；`OnTestKeyDown` 用，无副作用。判定见 [`eats_key`]。
    ///
    /// 带 Ctrl/Alt/Win 只有组句中的「修饰键 + 数字」送 Server（译词 / 删候选）、组句中的 AI / 单字 / 按词跳组合键、
    /// 面板翻译框里的 Ctrl+A 送 Server（全选）、组句中的发音快捷键（`[shortcut] pronounce`）送 Server，
    /// 其余归应用（翻译选中文字走保留键）；
    /// 字母只有「中文模式、没在组句、按住 Shift 的大写」归应用（`[general] shift_letter = "compose"` 时也吃，
    /// 让它起一段组句），其中 V / U / I 仍送 Server：双拼下是表达式 / 问字入口；
    /// 组句中功能键 / 方向键 / 可打印字符都吃；没在组句时数字 / 标点也先「测吃」送去转全角（中英各有一份开关），
    /// Server 不转的回 Passthrough 再放行；`?` 是问字前缀。
    /// 没在组句的数字另走 [`Self::preflight_digit`]：Passthrough 时 Test 就不吃。
    fn would_eat(&self, event: &KeyEvent) -> bool {
        if self.shared.text_box() && is_select_all(event) {
            return true;
        }
        let input = self.input_settings.get().unwrap_or_default();
        eats_key(
            event,
            self.shared.composing(),
            self.shared.translating(),
            input.shift_letter_compose,
            input.english_candidates,
        ) || pronounce_key(event, self.shared.composing(), input.pronounce)
            || zhuyin_punctuation_key(event, input.zhuyin)
            || guard_backspace(event, self.shared.emptied_backspace())
            || (self.shared.composing()
                && [input.predict, input.single_chars, input.next_word]
                    .into_iter()
                    .flatten()
                    .any(|combo| combo.matches(event)))
    }

    /// 没在组句的数字：在 Test 里先问 Server。
    ///
    /// - Passthrough（且无待上屏 / 组句）：返回 `Some(false)`——不吃，键原生进应用（绿联
    ///   `IS_NUMERIC_PASSWORD` 等未设 `KEYBOARD_DISABLED` 的框里，`InsertTextAtSelection` 光标不跟会倒序）；
    /// - Consumed（注音音节键等）：缓存结果并返回 `Some(true)`，`OnKeyDown` 再应用；
    /// - 不是这类键：返回 `None`，走普通 `would_eat`。
    fn preflight_digit(&self, pic: &Ref<ITfContext>, event: KeyEvent) -> Option<bool> {
        if self.shared.composing() || self.shared.translating() {
            return None;
        }
        if event.modifiers.has_command_key() {
            return None;
        }
        if !event.character.is_some_and(|c| c.is_ascii_digit()) {
            return None;
        }
        self.pending_preflight.borrow_mut().take();
        if !self.ensure_connected() {
            // 与 eats_without_server 一致：断连时数字原样交给应用
            return Some(false);
        }
        let Some(next) = self.query_key(pic, event) else {
            return Some(false);
        };
        if digit_passthrough_native(&next) {
            log("digit passthrough: releasing key to app in OnTestKeyDown");
            return Some(false);
        }
        *self.pending_preflight.borrow_mut() = Some(next);
        Some(true)
    }

    /// 组句外紧随上屏的空格 / 回车 / 退格 / Shift 大写：在 Test 阶段先通知 Server 同步上文，
    /// Server 回纯 Passthrough 时不吃键，应用仍收原生按键（不破坏 WinForms / 记事本 / 终端手感）；
    /// Server 若因自动空格补出了 `" C"`，缓存结果并在 `OnKeyDown` 写入。
    fn preflight_passthrough(
        &self,
        pic: &Ref<ITfContext>,
        event: KeyEvent,
        lparam: LPARAM,
    ) -> Option<bool> {
        if self.shared.composing()
            || self.shared.translating()
            || !self.shared.has_recent_commits()
            || self.would_eat(&event)
            || !should_preflight_passthrough(&event)
        {
            return None;
        }
        if event.virtual_key == VK_BACK.0 as u32 && self.shared.take_injected_backspace() {
            return Some(false);
        }
        let stamp = (event.virtual_key, lparam.0, unsafe { GetMessageTime() });
        if self.last_passthrough_key.get() == Some(stamp) {
            return Some(false);
        }
        self.pending_preflight.borrow_mut().take();
        if !self.ensure_connected() {
            return Some(false);
        }
        let Some(next) = self.query_key(pic, event) else {
            return Some(false);
        };
        self.last_passthrough_key.set(Some(stamp));
        if event.virtual_key == VK_BACK.0 as u32 {
            self.shared.note_passthrough_backspace();
        } else {
            self.shared.clear_recent_commits();
        }
        if let Next::Document {
            consumed: false,
            commit: None,
            preedit,
            caret: Some(CaretEdit::DeletePair { opener, closer }),
        } = &next
            && preedit.is_empty()
        {
            self.shared.set_emptied_backspace(false);
            self.handle_pair_backspace(pic, *opener, *closer);
            return Some(false);
        }
        if digit_passthrough_native(&next) {
            self.shared.set_emptied_backspace(false);
            return Some(false);
        }
        *self.pending_preflight.borrow_mut() = Some(next);
        Some(true)
    }

    /// 没在组句时按单次退格且刚补完一对空括号：放行原生退格删左半边，同时在防竞态窗口内直接补发 `VK_DELETE`，
    /// 或经异步编辑会话核对光标后正是 `closer`（或读不到后文且在 2s 短窗口内）再删右半边。
    fn handle_pair_backspace(&self, pic: &Ref<ITfContext>, opener: char, closer: char) {
        if let Ok(context) = pic.ok()
            && caret_by_keys(context)
            && self.shared.take_recent_injected_left()
        {
            self.shared.clear_pair_insert();
            self.shared.ignore_shift_events(press_delete());
            return;
        }
        self.update_document(
            pic,
            None,
            String::new(),
            Some(CaretEdit::DeletePair { opener, closer }),
        );
    }

    /// 组句中的纯 `Ctrl + 字母`（按音节首字母跳光标）：在 `OnTestKeyDown` 里先问 Server。
    ///
    /// Windows TSF 一旦在 `OnTestKeyDown` 返回 TRUE 就会把键从应用拦走，就算 `OnKeyDown` 再回 FALSE
    /// 应用也收不到；所以只有 Server 真的命中了音节（`consumed = true`）才吃，未命中时在 Test 阶段直接放行给应用。
    /// 已配置的显式组合键（单字模式、按词跳、发音、按需 AI）与翻译框 `Ctrl + A` 不走这里。
    fn preflight_syllable_jump(&self, pic: &Ref<ITfContext>, event: KeyEvent) -> Option<bool> {
        if !self.shared.composing() || self.shared.translating() || self.shared.text_box() {
            return None;
        }
        let input = self.input_settings.get().unwrap_or_default();
        if !should_preflight_syllable_jump(&event, &input) {
            return None;
        }
        self.pending_preflight.borrow_mut().take();
        if !self.ensure_connected() {
            return Some(false);
        }
        let Some(next) = self.query_key(pic, event) else {
            return Some(false);
        };
        if matches!(
            next,
            Next::Document {
                consumed: false,
                ..
            } | Next::Abort
        ) {
            return Some(false);
        }
        *self.pending_preflight.borrow_mut() = Some(next);
        Some(true)
    }

    /// 不吃的键绝不碰组句（否则光标一移，组句会把拼音重插到别处）。
    fn handle_key(&self, pic: Ref<ITfContext>, event: KeyEvent) -> bool {
        if !self.would_eat(&event) {
            // 不吃：交给应用，同 `OnTestKeyDown` 那条路一样把「刚删空」作废
            self.shared.set_emptied_backspace(false);
            return false;
        }
        self.forward_key(pic, event)
    }

    /// 把按键送给 Server 并按结果更新文档；返回吃不吃。
    fn forward_key(&self, pic: Ref<ITfContext>, event: KeyEvent) -> bool {
        // 没连上 Server（没起、刚重启、转发失败后的退避期）：只在「拉起宽限期」内吃「可能是在打拼音」的键，
        // 别让拼音字母漏进应用；宽限一过（Server 迟迟不来）就全放行——死键盘比漏字母难看，
        // 而且一律吃掉会表现为「按了没反应」（连不上时按 `-`、数字都没反应）。
        if !self.ensure_connected() {
            let grace = match self.launch_grace_until.get() {
                Some(until) if Instant::now() < until => true,
                Some(_) => {
                    if !self.launch_grace_logged.get() {
                        self.launch_grace_logged.set(true);
                        log(
                            "server still not ready after the launch grace period: letters pass through until it connects",
                        );
                    }
                    false
                }
                None => false,
            };
            let eat = eats_without_server(&event, grace);
            if eat {
                log(&format!(
                    "server not connected, key swallowed: {}",
                    key_label(event.virtual_key, event.character)
                ));
            }
            return eat;
        }
        let Some(next) = self.query_key(&pic, event) else {
            return true;
        };
        self.apply_key_outcome(pic, &event, next)
    }

    /// 向 Server 问一次按键，在引擎借用里做完；调用方再按 [`Next`] 更新文档。
    fn query_key(&self, pic: &Ref<ITfContext>, event: KeyEvent) -> Option<Next> {
        if let Ok(context) = pic.ok() {
            self.shared.set_last_context(Some(context.clone()));
        }
        let mut guard = self.engine.borrow_mut();
        let client = guard.as_mut()?;
        // 组句被应用终止过：先让 Server 清掉残留的拼音（文本已在文档里，交出的丢弃）。
        let response = if self.shared.take_server_stale() {
            client.commit().and_then(|_| client.key(event))
        } else {
            client.key(event)
        };
        Some(match response {
            Ok(KeyReply::Result(response)) => {
                // 「只在候选窗口」模式应用里不放行内拼音（那一行由 Server 画在候选窗口顶部）。
                let preedit = if response.frame.preedit_mode.inline() {
                    preedit_string(&response.frame)
                } else {
                    String::new()
                };
                // 这一记退格之后组句是不是空的，决定下一记自动重复要不要吞掉交给 Server 判
                //（issue #932）。
                //
                // 判据必须能跨连续的多记重复保持为真：第一记把组句删空之后，`follow_frame`
                // 已经把 `composing` 设成 false，第二记进来时它不再是「之前在组句」，光看它
                // 会在第二记就把保护清掉。
                //
                // 所以：还是退格、帧仍为空、且（之前在组句 **或** 上一记刚删空）→ 保持为真。
                // 一旦帧非空（组句又有内容）或换成了别的键，就清掉。
                let emptied = event.virtual_key == VK_BACK.0 as u32
                    && response.frame.is_empty()
                    && (self.shared.composing() || self.shared.emptied_backspace());
                self.shared.set_emptied_backspace(emptied);
                self.shared.follow_frame(&response.frame);
                self.shared
                    .candidate_list()
                    .show(&response.frame, pic.ok().ok());
                // 翻译评审的任何键都结束评审（Server 侧已同步结束）。
                self.shared.set_translating(false);
                let consumed = matches!(response.outcome, KeyOutcome::Consumed);
                if !self.shared.is_private() {
                    let m = event.modifiers;
                    log(&format!(
                        "key {} host={} ctrl={} alt={} shift={} caps={} en={} candidates={} preedit_len={} commit_len={} consumed={consumed}",
                        key_label(event.virtual_key, event.character),
                        crate::com::host_app_name().unwrap_or_default(),
                        m.ctrl,
                        m.alt,
                        m.shift,
                        m.caps,
                        m.english_mode,
                        response.frame.candidates.items.len(),
                        preedit.chars().count(),
                        response
                            .commit
                            .as_deref()
                            .map_or(0, |text| text.chars().count()),
                    ));
                }
                Next::Document {
                    commit: response.commit,
                    preedit,
                    consumed,
                    caret: response.caret,
                }
            }
            Ok(KeyReply::NeedSelection { request }) => {
                log(&format!(
                    "translate selection: server asks to read the selection, request={request}"
                ));
                Next::ReadSelection { request }
            }
            Err(error) => {
                log(&format!(
                    "forwarding the key failed, passing it through and reconnecting on the next key: {error}"
                ));
                *guard = None;
                self.last_connect_failure.set(None);
                self.shared.end_composing();
                Next::Abort
            }
        })
    }

    /// 按 Server 结果更新文档或交还应用；返回吃不吃。
    fn apply_key_outcome(&self, pic: Ref<ITfContext>, event: &KeyEvent, next: Next) -> bool {
        // OnTestKeyDown 已声明吃的可打印字符，Server 放行时由输入法自己插入：退回应用的话，企业微信 /
        // 微信 / notepad++ 这类自绘输入框会把它丢掉。功能键（无字符）仍交给应用。
        // 数字 Passthrough 已在 [`Self::preflight_digit`] 里 Test 不吃，一般走不到这里；若仍落到
        // 此臂（有待上屏前缀等），无前缀的数字继续交还应用，不经 InsertTextAtSelection。
        let passthrough_char = event.character.filter(|c| !c.is_control());
        // 带 Ctrl / Alt / Win 的组合（翻译保留键）放行时仍交还应用，别把热键的字母插进文档。
        let insertable = !event.modifiers.has_command_key();
        match (next, passthrough_char) {
            (
                Next::Document {
                    consumed: false,
                    commit,
                    preedit,
                    ..
                },
                Some(c),
            ) if insertable && preedit.is_empty() => {
                if passthrough_digit_to_app(c, commit.as_deref()) {
                    return false;
                }
                let mut text = commit.unwrap_or_default();
                text.push(c);
                self.update_document(&pic, Some(text), String::new(), None);
                true
            }
            // 放行的功能键：Server 没动缓冲区，交还应用（应用处理这个键时光标可能会移）。
            (
                Next::Document {
                    consumed: false, ..
                },
                _,
            ) => false,
            (
                Next::Document {
                    commit,
                    preedit,
                    caret,
                    ..
                },
                _,
            ) => {
                self.update_document(&pic, commit, preedit, caret);
                true
            }
            // 读选区是异步的：先吃掉这个键，选区文本在回调里发给 Server。
            (Next::ReadSelection { request }, _) => {
                self.read_selection(pic, request);
                true
            }
            (Next::Abort, _) => false,
        }
    }
}

/// 缺省语音组合 Ctrl+Shift+Space（只用于诊断日志：组合到达
/// TSF 但 Server 没下发触发键时定位设置下发断点）。
fn is_default_voice_combo(event: &KeyEvent) -> bool {
    let m = event.modifiers;
    event.virtual_key == VK_SPACE.0 as u32 && m.ctrl && m.shift && !m.alt && !m.win
}

fn is_shift(vk: u32) -> bool {
    [VK_SHIFT, VK_LSHIFT, VK_RSHIFT]
        .iter()
        .any(|code| vk == u32::from(code.0))
}

/// 配置的发音快捷键吃不吃：只在组句时送 Server 取高亮候选，其余时候照常交给应用。
fn pronounce_key(event: &KeyEvent, composing: bool, combo: Option<KeyCombo>) -> bool {
    composing && combo.is_some_and(|combo| combo.matches(event))
}

/// 大千注音下的 `Ctrl + , . ; / ' -` 标点快捷键：中文模式纯 Ctrl 按下时送 Server 出标点（#397）。
fn zhuyin_punctuation_key(event: &KeyEvent, zhuyin: bool) -> bool {
    let m = event.modifiers;
    zhuyin
        && !m.caps
        && !m.english_mode
        && !m.vietnamese_mode
        && m.ctrl
        && !m.alt
        && !m.win
        && !m.shift
        && matches!(event.virtual_key, 0xBA | 0xBC | 0xBD | 0xBE | 0xBF | 0xDE)
}

/// 这一记退格要不要为了「删空保护」吃下来交给 Server 判。
///
/// 只在**上一记刚把组句删空**（`emptied`）时才吃：那之后的自动重复删的是应用里已上屏的字，
/// 得拦下来（issue #932）。
///
/// 其余时候一概不吃 —— 没在组句时的退格本来就是删应用的字，吃掉了会打断系统的自动重复，
/// 长按只删得掉一个字。
fn guard_backspace(event: &KeyEvent, emptied: bool) -> bool {
    event.virtual_key == VK_BACK.0 as u32 && event.repeat && emptied
}

/// 这一记是不是按住不放的自动重复：`lParam` 的 bit 30 表示「消息发出前这个键已经按着了」。
///
/// `tap.rs` 判 Shift 双击时用的是同一个位。退格靠它区分「手一直按着」和「手一下一下点」，
/// 见 issue #932。手动连按每一记都不带这个位，隔多近都照删。
fn is_repeat(lparam: LPARAM) -> bool {
    (lparam.0 >> 30) & 1 != 0
}

/// 这一记是不是扩展键：`lParam` 的 bit 24（`KF_EXTENDED`）。专用导航区的
/// Insert / Delete / Home / End / PageUp / PageDown / 方向键与右 Ctrl / Alt
/// 带这个标志，小键盘数字键不带——Ctrl+小键盘1 与 Ctrl+End 同报 `VK_END`，
/// 靠它区分（B05）。小键盘回车 / 除号是带标志的例外，但它们不是语音
/// 触发键的主键，不影响判定。
fn is_extended(lparam: LPARAM) -> bool {
    (lparam.0 >> 24) & 1 != 0
}

/// Server 回的数字结果能否在 Test 阶段直接放行（不吃、不 InsertText）。
fn digit_passthrough_native(next: &Next) -> bool {
    matches!(
        next,
        Next::Document {
            consumed: false,
            commit,
            preedit,
            caret: None,
        } if preedit.is_empty() && commit.as_ref().is_none_or(|text| text.is_empty())
    ) || matches!(next, Next::Abort)
}

/// Server 回 Passthrough 的 ASCII 数字：无待上屏前缀时真正交还应用，不走 `InsertTextAtSelection`。
fn passthrough_digit_to_app(c: char, commit: Option<&str>) -> bool {
    c.is_ascii_digit() && commit.is_none_or(|text| text.is_empty())
}

/// 连不上 Server 时这个键吃不吃。`grace_active` 是拉起宽限是否还在（见 [`Self::forward_key`] 的调用处）。
///
/// 只有「中文模式下可能是拼音」的字母要吃掉：漏进应用会变成一串字母，比什么都不出更难看——
/// 但只在宽限期内吃：宽限说明自启拉起已在路上，一两秒内就该恢复。标点 / 数字（会话外本来就走
/// Passthrough 交给应用）与英文模式、Caps 亮着时敲的字母都放行——一律吃掉会表现为「按了没反应」，
/// 而且连日志都不留（这就是「中文模式按 `-` 偶发无反应」的成因：断连到重连成功之间的键全被吞了）。
fn eats_without_server(event: &KeyEvent, grace_active: bool) -> bool {
    grace_active
        && !event.modifiers.has_command_key()
        && is_letter(event.virtual_key)
        && !(event.modifiers.caps || event.modifiers.english_mode)
}

/// Ctrl+A：面板停在翻译框时交给 Server 全选框里的字。
fn is_select_all(event: &KeyEvent) -> bool {
    let modifiers = event.modifiers;
    event.virtual_key == 0x41 && modifiers.ctrl && !modifiers.alt && !modifiers.win
}

/// 组句外需要同步给 Server 以维护上屏上文的直通键：空格、回车、退格与中文模式下的 Shift 大写字母。
fn should_preflight_passthrough(event: &KeyEvent) -> bool {
    if event.modifiers.has_command_key() {
        return false;
    }
    let vk = event.virtual_key;
    if vk == VK_SPACE.0 as u32 || vk == VK_RETURN.0 as u32 || vk == VK_BACK.0 as u32 {
        return true;
    }
    is_letter(vk)
        && !event.modifiers.caps
        && !event.modifiers.english_mode
        && event.character.is_some_and(|c| c.is_ascii_uppercase())
}

/// 这个键是不是组句中要预问 Server 的按音节首字母跳光标键（纯 `Ctrl + 字母`，且不是已配的显式组合键）。
fn should_preflight_syllable_jump(
    event: &KeyEvent,
    input: &qingjian_platform::protocol::InputSettings,
) -> bool {
    if !input.syllable_jump || !is_letter(event.virtual_key) {
        return false;
    }
    let m = event.modifiers;
    if !(m.ctrl && !m.alt && !m.win && !m.shift && !m.vietnamese_mode) {
        return false;
    }
    ![
        input.predict,
        input.single_chars,
        input.next_word,
        input.pronounce,
    ]
    .into_iter()
    .flatten()
    .any(|combo| combo.matches(event))
}

/// 这个键吃不吃（[`TextService_Impl::would_eat`] 的纯逻辑，便于单测）。
///
/// - 翻译评审中一律吃，交给 Server 定接受 / 取消；
/// - 带 Ctrl / Alt / Win：只有组句中的「修饰键 + 数字」（译词 / 删候选）与纯 `Ctrl + ← / → / Backspace`（按音节移/删光标）吃，
///   其余归应用（翻译选中文字走保留键，按音节首字母跳光标走 `preflight_syllable_jump`）；
/// - 没在组句时 Caps 亮着、或英文模式而这个应用不给英文候选（`english_candidates`）：字母归应用。
///   Server 对它们本来就只是原样上屏，吃了反而让应用收不到按键——Photoshop 画布上的 W / H / V 快捷键就这样失灵；
/// - 字母只有「中文模式、没在组句、按住 Shift 的大写」归应用，其中 V / U / I 仍吃：双拼下是表达式 / 问字入口。
///   `[general] shift_letter = "compose"`（Server 经 [`InputSettings`](qingjian_platform::protocol::InputSettings) 下发）时这种大写也吃：送去 Core 起一段组句，
///   `⇧C` 接 `pan` 才能出「C盘」；组句一开始，后面的 Shift 字母本来就被 `composing` 兜住；
/// - 组句中功能键 / 方向键 / 可打印字符都吃；
/// - 没在组句时数字 / 标点也先「测吃」送去转全角（中英各有一份开关），Server 不转的回 Passthrough 再放行；`?` 是问字前缀。
fn eats_key(
    event: &KeyEvent,
    composing: bool,
    translating: bool,
    shift_letter_compose: bool,
    english_candidates: bool,
) -> bool {
    if translating {
        return true;
    }
    let modifiers = event.modifiers;
    if modifiers.has_command_key() {
        if !composing {
            return false;
        }
        if digit_key(event.virtual_key) {
            return true;
        }
        // 纯 Ctrl + ← / → / Backspace：按音节移光标或删前一个音节。
        // 纯 Ctrl + 字母另走 `preflight_syllable_jump`，未匹配到音节时在 Test 阶段直接放行给应用。
        let ctrl_only = modifiers.ctrl
            && !modifiers.alt
            && !modifiers.win
            && !modifiers.shift
            && !modifiers.vietnamese_mode;
        if ctrl_only && matches!(event.virtual_key, 0x08 | 0x25 | 0x27) {
            return true;
        }
        return false;
    }
    let vk = event.virtual_key;
    if is_letter(vk) {
        if modifiers.vietnamese_mode {
            return true;
        }
        if !composing && (modifiers.caps || (modifiers.english_mode && !english_candidates)) {
            return false;
        }
        return modifiers.caps
            || modifiers.english_mode
            || !modifiers.shift
            || composing
            || shift_letter_compose
            || is_mode_letter(vk);
    }
    if composing {
        return is_edit(vk) || is_nav(vk) || event.character.is_some_and(|c| !c.is_control());
    }
    if modifiers.vietnamese_mode {
        return is_edit(vk) || event.character.is_some_and(|c| !c.is_control());
    }
    event
        .character
        .is_some_and(|c| c.is_ascii_punctuation() || c.is_ascii_digit())
}

#[cfg(test)]
mod tests;
